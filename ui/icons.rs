// flurry's own symbolic icons, filled with the current color like GTK recolors symbolic SVGs.
// Straight edges and square corners only: every icon is rectangles, polygons and 2-unit strokes
// (square caps, mitered joins) on a 16-unit grid, drawn at a whole number of device pixels per unit
// on a whole pixel, so every unit is the same width and horizontal and vertical edges stay crisp.

use std::cell::RefCell;
use std::f32::consts::{FRAC_1_SQRT_2 as S, SQRT_2 as R2};

use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, PixmapMut, Point, Transform};

const GRID: f32 = 16.0;
/// Opacity of the unlit parts (signal bands, volume waves), as Adwaita dims them.
const DIM: f32 = 0.35;
/// tan 22.5deg: half a regular octagon's side over its inradius.
const T: f32 = R2 - 1.0;

/// One piece of a shape, in grid units. A shape is its fills united, minus its cuts.
#[derive(Clone, Copy)]
enum Part {
    /// Filled rectangle x, y, w, h.
    R(i8, i8, i8, i8),
    /// Rectangle cut out.
    H(i8, i8, i8, i8),
    /// Filled polygon.
    P(&'static [(i8, i8)]),
    /// Filled polygon off the grid: 45deg edges placed for exact thicknesses and gaps (its horizontal
    /// and vertical edges still sit on whole units).
    Pf(&'static [(f32, f32)]),
    /// Convex polygon erased from the whole shape, off the grid: the "off" slash's gap, which reaches past the fills.
    E(&'static [(f32, f32)]),
    /// Line from one point to another, 2 thick with square caps, off the grid.
    L((f32, f32), (f32, f32)),
    /// A fan's band (see `Fan`).
    B(Fan),
    /// A fan's band cut out.
    C(Fan),
    /// A 2x2 square turned 45deg, centered on x, y.
    D(f32, f32),
}
use Part::*;

/// The part of a regular octagon ring around `apex` between the 45deg rays either side of its axis,
/// up (or right), from inradius `r0` (0: a wedge from the apex) to `r1`: exactly as thick across its
/// 45deg faces as across its flat one.
#[derive(Clone, Copy)]
struct Fan {
    apex: (f32, f32),
    right: bool,
    r0: f32,
    r1: f32,
}

struct Shape {
    alpha: f32,
    parts: &'static [Part],
}

const fn lit(parts: &'static [Part]) -> Shape {
    Shape { alpha: 1.0, parts }
}

const fn dim(parts: &'static [Part]) -> Shape {
    Shape { alpha: DIM, parts }
}

const fn fan(apex: (f32, f32), right: bool, r0: f32, r1: f32) -> Fan {
    Fan { apex, right, r0, r1 }
}

const fn band(apex: (f32, f32), right: bool, r0: f32, r1: f32) -> Part {
    B(fan(apex, right, r0, r1))
}

// Wi-Fi: a dot and two bands fanning up from (8, 14), whole radii, so the flats are on whole units.
const WIFI: (f32, f32) = (8.0, 14.0);
const DOT: Part = band(WIFI, false, 0.0, 3.0);
const BAND1: Part = band(WIFI, false, 5.0, 7.0);
const BAND2: Part = band(WIFI, false, 9.0, 11.0);
const VPN: (f32, f32) = (WIFI.0, WIFI.1 - 2.0);

// "off" icons: a slash corner to corner, with a gap 2 wide cut around it and its caps. Wi-Fi's band ends
// and right faces run along it, so it sits where the gap leaves those ends exactly 2 thick and takes the
// middle band's right face whole: SLASH_OFF (x - y) up-right of the center line, no slivers anywhere.
// Its ends stop where their square caps' outer corners touch the 14x14 box (y 1 at the top, x 15 at the
// bottom).
const SLASH_OFF: f32 = 5.0 * R2 - 6.0;
const SLASH_A: (f32, f32) = (1.0 + R2 + SLASH_OFF, 1.0 + R2);
const SLASH_B: (f32, f32) = (15.0 - R2, 15.0 - R2 - SLASH_OFF);
const SLASH: Shape = lit(&[L(SLASH_A, SLASH_B)]);
const SLASH_GAP: Part = E(&[(SLASH_A.0 - 6.0 * S, SLASH_A.1), (SLASH_A.0, SLASH_A.1 - 6.0 * S), (SLASH_B.0 + 6.0 * S, SLASH_B.1), (SLASH_B.0, SLASH_B.1 + 6.0 * S)]);

// Volume: speaker and two bands fanning right, the first band's ends 2 in front of the mouth (x 6) and
// its flat at x 9: the apex sits where both hold, so every flat is on a whole unit.
const SPEAKER: Part = P(&[(1, 5), (3, 5), (6, 2), (6, 14), (3, 11), (1, 11)]);
const VOLUME: (f32, f32) = (7.0 - R2, 8.0);
const WAVE1: Part = band(VOLUME, true, 2.0 + R2, 4.0 + R2);
const WAVE2: Part = band(VOLUME, true, 6.0 + R2, 8.0 + R2);

// Bluetooth rune, solid: a 2 wide stem from y 1 to 15 (flat ends), two arrowheads off its top and
// bottom right corners whose inner faces are the 2 thick crossing bars, and the bars' tails, ending
// square where their outer corners are as far left (8 - 4.71) as the arrowhead tips are right. Hollow
// arrowheads could only have 0.9 wide holes. All 45deg, crossing at (8, 8).
const RUNE: [Part; 4] = [
    // upper arrowhead and the stem above the crossing
    Pf(&[(7.0, 1.0), (9.0, 1.0), (12.0 + S, 4.0 + S), (7.0, 9.0 + R2)]),
    // lower arrowhead and the stem below it
    Pf(&[(7.0, 7.0 - R2), (12.0 + S, 12.0 - S), (9.0, 15.0), (7.0, 15.0)]),
    // upper left tail, of the bar into the lower arrowhead
    Pf(&[(4.0 - S, 4.0 + S), (4.0 + S, 4.0 - S), (8.0 + S, 8.0 - S), (8.0 - S, 8.0 + S)]),
    // lower left tail, of the bar into the upper arrowhead
    Pf(&[(4.0 - S, 12.0 - S), (8.0 - S, 8.0 - S), (8.0 + S, 8.0 + S), (4.0 + S, 12.0 + S)]),
];
// connected: a dot each side of the crossing, 2 from the bars either side of it: full diamonds
// (2x2 turned 45deg, like the diagonal brightness rays), so their tips sit 7.07 out: 0.07 past the box
const BT_DOTS: [Part; 2] = [D(8.0 - 4.0 * R2, 8.0), D(8.0 + 4.0 * R2, 8.0)];

// Brightness: an octagon core (6 across its flats) and eight 2x2 rays (the diagonal ones turned 45deg).
// The straight rays are 2 from the core; the diagonal ones sit RAY_D out along both axes, where each is
// exactly 2 from the straight rays beside it (any closer and those gaps shrink to 1.98), and the core's
// 45deg faces sit 0.05 further out than a regular octagon's, so they are 2 from the diagonal rays too.
// The levels light the straight rays, then the diagonal ones.
/// Solves |(7, 3) - (8 - d + sqrt2, 8 - d)| = 2: (6 + sqrt2 + sqrt(8 sqrt2 - 10)) / 2.
const RAY_D: f32 = 4.280_192_4;
/// Half the core's flat faces: where its 45deg faces, RAY_D sqrt2 - 3 from the center, meet them.
const SUN_C: f32 = 2.0 * RAY_D - 3.0 * R2 - 3.0;
const SUN: Part = Pf(&[
    (8.0 - SUN_C, 5.0),
    (8.0 + SUN_C, 5.0),
    (11.0, 8.0 - SUN_C),
    (11.0, 8.0 + SUN_C),
    (8.0 + SUN_C, 11.0),
    (8.0 - SUN_C, 11.0),
    (5.0, 8.0 + SUN_C),
    (5.0, 8.0 - SUN_C),
]);
const RAYS: [Part; 8] = [
    R(7, 1, 2, 2),
    R(7, 13, 2, 2),
    R(1, 7, 2, 2),
    R(13, 7, 2, 2),
    D(8.0 - RAY_D, 8.0 - RAY_D),
    D(8.0 + RAY_D, 8.0 - RAY_D),
    D(8.0 - RAY_D, 8.0 + RAY_D),
    D(8.0 + RAY_D, 8.0 + RAY_D),
];

// Refresh: a 12x10 loop in two halves, each ending in a 6 tall arrowhead (2 past the band each side)
// whose tip meets the loop's side above the other half, whose end is sliced at 45deg, 2 under it.
const REFRESH: [Part; 2] = [
    Pf(&[(2.0, 12.0 - 2.0 * R2), (2.0, 3.0), (11.0, 3.0), (11.0, 1.0), (14.0, 4.0), (11.0, 7.0), (11.0, 5.0), (4.0, 5.0), (4.0, 10.0 - 2.0 * R2)]),
    Pf(&[(14.0, 4.0 + 2.0 * R2), (14.0, 13.0), (5.0, 13.0), (5.0, 15.0), (2.0, 12.0), (5.0, 9.0), (5.0, 11.0), (12.0, 11.0), (12.0, 6.0 + 2.0 * R2)]),
];

// Muted: an X starting where the first band's ends do, 2 in front of the mouth.
const MUTE_X: [Part; 2] = [L((8.0 + R2, 6.0), (12.0 + R2, 10.0)), L((8.0 + R2, 10.0), (12.0 + R2, 6.0))];

const MIC: [Part; 6] = [R(6, 1, 4, 6), R(2, 5, 2, 4), R(12, 5, 2, 4), R(2, 9, 12, 2), R(7, 11, 2, 2), R(4, 13, 8, 2)];
// 14 wide at the flare: narrower, the slash's gap would leave its upper right corner under 2 thick
const BELL: [Part; 3] = [R(7, 1, 2, 2), P(&[(4, 3), (12, 3), (13, 9), (15, 11), (1, 11), (3, 9)]), R(6, 13, 4, 2)];

// Design rules, in grid units (the full spec, for drawing new icons: ui/ICONS.md):
// - content fits 14x14 at (1, 1), centered on (8, 8); only the Wi-Fi and volume
//   fans and the Bluetooth dots (2 from the crossing's bars puts their tips 0.07 out) use the full 16
// - one style: solid silhouettes with 2 wide cutouts, plus 2 thick lines for glyphs that have no
//   silhouette (Wi-Fi, waves, the rune's tails, refresh, slash, shackle, headphone band)
// - lines, bands and rays are exactly 2 thick, across 45deg edges too; every part is exactly 2 from its
//   nearest neighbor and never closer to any; no part, fragment, hole or slit is narrower than 2
//   (`exact_widths_and_gaps` measures the geometry; `no_slivers_or_tight_gaps`, `nearest_gaps_are_exactly_2`
//   and `sizes` every rendered icon)
// - upright objects (battery, mouse, phone, speaker, play, pause) are 10x14, the wide keyboard 14x10,
//   lock, mic and refresh 12x14
// - horizontal and vertical edges sit on whole units; 45deg edges sit wherever those 2s put them
// - diagonals run at 45deg (frozen exceptions: play, the bell's upper sides); corners are square,
//   chamfered (never rounded) where a curve would be
// - leveled icons (Wi-Fi, volume, brightness) light parts in order and DIM the rest; "off" is SLASH
//   over a SLASH_GAP cut
// Octagon of flat distance 7 around (8, 8), the 14x14 circle (warning's): corners 7 tan 22.5deg either side of each flat's middle.
const OCT_C: f32 = 7.0 * T;
const OCTAGON: Part = Pf(&[
    (8.0 - OCT_C, 1.0),
    (8.0 + OCT_C, 1.0),
    (15.0, 8.0 - OCT_C),
    (15.0, 8.0 + OCT_C),
    (8.0 + OCT_C, 15.0),
    (8.0 - OCT_C, 15.0),
    (1.0, 8.0 + OCT_C),
    (1.0, 8.0 - OCT_C),
]);

const ICON_COUNT: usize = 37;
/// Sorted by name: looked up with a binary search.
static ICONS: [(&str, &[Shape]); ICON_COUNT] = [
    // solid: a level block inside the 2 thick frame would leave only 1 unit gaps
    ("battery-full", &[lit(&[R(6, 1, 4, 2), R(3, 3, 10, 12)])]),
    // battery-full with a 2 wide "!" cut out: a 2x4 bar over a 2x2 dot, 2 apart and 2 from the top and bottom
    ("battery-warning", &[lit(&[R(6, 1, 4, 2), R(3, 3, 10, 12), H(7, 5, 2, 4), H(7, 11, 2, 2)])]),
    ("bell-off", &[lit(&[BELL[0], BELL[1], BELL[2], SLASH_GAP]), SLASH]),
    ("bluetooth", &[lit(&RUNE)]),
    ("bluetooth-on", &[lit(&[RUNE[0], RUNE[1], RUNE[2], RUNE[3], BT_DOTS[0], BT_DOTS[1]])]),
    ("brightness-dim", &[dim(&[SUN, RAYS[0], RAYS[1], RAYS[2], RAYS[3], RAYS[4], RAYS[5], RAYS[6], RAYS[7]])]),
    ("brightness-high", &[lit(&[SUN, RAYS[0], RAYS[1], RAYS[2], RAYS[3], RAYS[4], RAYS[5], RAYS[6], RAYS[7]])]),
    ("brightness-low", &[lit(&[SUN]), dim(&RAYS)]),
    ("brightness-medium", &[lit(&[SUN, RAYS[0], RAYS[1], RAYS[2], RAYS[3]]), dim(&[RAYS[4], RAYS[5], RAYS[6], RAYS[7]])]),
    // 14x14: a solid 10x10 sheet, 2 in front of the corner of the one behind it (8 long arms: 10 would be too heavy)
    ("copy", &[lit(&[R(1, 1, 8, 2), R(1, 1, 2, 8), R(5, 5, 10, 10)])]),
    // one band, 2 thick, square outside, widening inward along a 45deg step into flat 4 wide cups
    ("headphones", &[lit(&[P(&[(1, 15), (1, 1), (15, 1), (15, 15), (11, 15), (11, 9), (13, 7), (13, 3), (3, 3), (3, 7), (5, 9), (5, 15)])])]),
    // 14x10, like the upright objects turned: three 2x2 keys over a 6 wide space bar, 2 from each other and the frame
    ("keyboard", &[lit(&[R(1, 3, 14, 10), H(3, 5, 2, 2), H(7, 5, 2, 2), H(11, 5, 2, 2), H(5, 9, 6, 2)])]),
    // 12x14: a centered 2x4 keyhole slot, 2 under the shackle's opening and 2 above the bottom
    // 14x10: two links, C and reversed C (square corners, like the other solids), 2 apart, a
    // bar through both openings, 2 from their arms and walls
    (
        "link",
        &[lit(&[
            P(&[(1, 3), (7, 3), (7, 5), (3, 5), (3, 11), (7, 11), (7, 13), (1, 13)]),
            P(&[(15, 3), (9, 3), (9, 5), (13, 5), (13, 11), (9, 11), (9, 13), (15, 13)]),
            R(5, 7, 6, 2),
        ])],
    ),
    ("lock", &[lit(&[R(4, 1, 8, 2), R(4, 1, 2, 6), R(10, 1, 2, 6), R(2, 7, 12, 8), H(7, 9, 2, 4)])]),
    ("mic", &[lit(&MIC)]),
    ("mic-off", &[lit(&[MIC[0], MIC[1], MIC[2], MIC[3], MIC[4], MIC[5], SLASH_GAP]), SLASH]),
    ("mouse", &[lit(&[R(3, 1, 10, 14), H(7, 1, 2, 5), H(3, 6, 10, 2)])]),
    ("pause", &[lit(&[R(3, 1, 4, 14), R(9, 1, 4, 14)])]),
    // 12x14: a 6x6 head 2 over shoulders chamfered 45deg into a 12 wide body
    ("person", &[lit(&[R(5, 1, 6, 6), P(&[(2, 15), (2, 11), (4, 9), (12, 9), (14, 11), (14, 15)])])]),
    // a 10x14 slab, as wide as the other upright objects, with a 4x2 earpiece cut out
    ("phone", &[lit(&[R(3, 1, 10, 14), H(6, 3, 4, 2)])]),
    ("play", &[lit(&[P(&[(4, 1), (14, 8), (4, 15)])])]),
    // the record dot as a full 14x14 diamond
    ("record", &[lit(&[P(&[(8, 1), (15, 8), (8, 15), (1, 8)])])]),
    ("refresh", &[lit(&REFRESH)]),
    // a 10x14 cabinet, walls 2: a 2x2 tweeter over a 6x6 woofer ring (2 thick, around a 2x2 cone), 2 apart
    ("speaker", &[lit(&[R(3, 1, 10, 14), H(7, 3, 2, 2), H(5, 7, 6, 6)]), lit(&[R(7, 9, 2, 2)])]),
    // amazinaxel.com's: a 6 wide handle on a 14 wide lid, 2 over a U body 10 wide (2 thick walls)
    ("trash", &[lit(&[R(5, 1, 6, 2), R(1, 3, 14, 2), P(&[(3, 7), (5, 7), (5, 13), (11, 13), (11, 7), (13, 7), (13, 15), (3, 15)])])]),
    ("volume-high", &[lit(&[SPEAKER, WAVE1, WAVE2])]),
    ("volume-low", &[lit(&[SPEAKER]), dim(&[WAVE1, WAVE2])]),
    ("volume-medium", &[lit(&[SPEAKER, WAVE1]), dim(&[WAVE2])]),
    ("volume-muted", &[lit(&[SPEAKER, MUTE_X[0], MUTE_X[1]])]),
    // a 14x14 shield (sides 7 tall, then 45deg into a square point) with Wi-Fi's dot and first band cut out,
    // 2 up: as low as whole unit flats go (their ends 2.12 from the taper)
    ("vpn", &[lit(&[P(&[(1, 1), (15, 1), (15, 8), (8, 15), (1, 8)]), C(fan(VPN, false, 0.0, 3.0)), C(fan(VPN, false, 5.0, 7.0))])]),
    // the 14x14 octagon (a stop sign) with battery-warning's 2 wide "!": a 2x6 bar 2 under the top, a 2x2 dot 2
    // under it and 2 over the bottom
    ("warning", &[lit(&[OCTAGON, H(7, 3, 2, 6), H(7, 11, 2, 2)])]),
    ("wifi-0", &[dim(&[DOT, BAND1, BAND2])]),
    ("wifi-1", &[lit(&[DOT]), dim(&[BAND1, BAND2])]),
    ("wifi-2", &[lit(&[DOT, BAND1]), dim(&[BAND2])]),
    ("wifi-3", &[lit(&[DOT, BAND1, BAND2])]),
    ("wifi-off", &[lit(&[DOT, BAND1, BAND2, SLASH_GAP]), SLASH]),
    ("wired", &[lit(&[R(5, 1, 6, 4), R(7, 5, 2, 2), R(3, 7, 10, 2), R(3, 9, 2, 2), R(11, 9, 2, 2), R(1, 11, 6, 4), R(9, 11, 6, 4)])]),
];

fn index(name: &str) -> Option<usize> {
    ICONS.binary_search_by(|(n, _)| n.cmp(&name)).ok()
}

/// A shape as one path in grid units: fills wound clockwise so overlaps unite, cuts counterclockwise so
/// they subtract (nonzero rule; a cut lies within one fill), each split into its parts outside every edge
/// of the erased gaps (`E`), which overlap and so unite again.
fn path(s: &Shape) -> Path {
    let gaps: Vec<Vec<Point>> = s.parts.iter().filter(|p| matches!(p, E(_))).map(part).collect();
    let mut pb = PathBuilder::new();
    for c in s.parts.iter().filter(|p| !matches!(p, E(_))).map(part) {
        let pieces = gaps.iter().fold(vec![c], |cs, g| cs.iter().flat_map(|c| g.iter().zip(g.iter().cycle().skip(1)).map(|(a, b)| outside(c, *a, *b))).collect());
        for c in pieces.iter().filter(|c| c.len() > 2) {
            pb.move_to(c[0].x, c[0].y);
            c[1..].iter().for_each(|q| pb.line_to(q.x, q.y));
            pb.close();
        }
    }
    pb.finish().expect("icon shape")
}

/// The part of contour `c` outside the clockwise edge a -> b (Sutherland-Hodgman). Several pieces come
/// out joined along the edge, which cancels under the nonzero rule.
fn outside(c: &[Point], a: Point, b: Point) -> Vec<Point> {
    let side = |p: &Point| (b.y - a.y) * (p.x - a.x) - (b.x - a.x) * (p.y - a.y);
    let mut out = Vec::new();
    for (p, q) in c.iter().zip(c.iter().cycle().skip(1)) {
        let (sp, sq) = (side(p), side(q));
        if sp >= 0.0 {
            out.push(*p);
        }
        if (sp >= 0.0) != (sq >= 0.0) {
            let t = sp / (sp - sq);
            out.push(Point::from_xy(p.x + (q.x - p.x) * t, p.y + (q.y - p.y) * t));
        }
    }
    out
}

fn pt(&(x, y): &(f32, f32)) -> Point {
    Point::from_xy(x, y)
}

/// A fan band's outer edge and inner edge (a single point for a wedge), each from end to end.
fn fan_edges(f: &Fan) -> (Vec<Point>, Vec<Point>) {
    let edge = |r: f32| -> Vec<(f32, f32)> {
        if r == 0.0 {
            return vec![(0.0, 0.0)];
        }
        // the ends are the 45deg faces' midpoints, on the rays; up is -y
        let (e, c) = (r * S, -r * S);
        vec![(-e, c), (-r * T, -r), (r * T, -r), (e, c)]
    };
    let (ax, ay) = f.apex;
    let place = |v: Vec<(f32, f32)>| v.into_iter().map(|(x, y)| if f.right { Point::from_xy(ax - y, ay + x) } else { Point::from_xy(ax + x, ay + y) }).collect();
    (place(edge(f.r1)), place(edge(f.r0)))
}

/// A part's contour in grid units, wound for `path`.
fn part(p: &Part) -> Vec<Point> {
    let rect = |x: i8, y: i8, w: i8, h: i8| [(x, y), (x + w, y), (x + w, y + h), (x, y + h)].map(|(x, y)| Point::from_xy(x.into(), y.into())).to_vec();
    let band = |f: &Fan| {
        let (mut c, inner) = fan_edges(f);
        c.extend(inner.into_iter().rev());
        c
    };
    let (mut c, cut) = match p {
        R(x, y, w, h) => (rect(*x, *y, *w, *h), false),
        H(x, y, w, h) => (rect(*x, *y, *w, *h), true),
        P(p) => (p.iter().map(|&(x, y)| Point::from_xy(x.into(), y.into())).collect(), false),
        Pf(p) => (p.iter().map(pt).collect(), false),
        E(p) => (p.iter().map(pt).collect(), false),
        B(f) => (band(f), false),
        C(f) => (band(f), true),
        D(x, y) => ([(*x, y - R2), (x + R2, *y), (*x, y + R2), (x - R2, *y)].iter().map(pt).collect(), false),
        // 2 thick, square caps: the ends pushed out 1 along the line, the sides 1 either side of it
        L(a, b) => {
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let l = dx.hypot(dy);
            let (dx, dy) = (dx / l, dy / l);
            (
                [(a.0 - dx - dy, a.1 - dy + dx), (b.0 + dx - dy, b.1 + dy + dx), (b.0 + dx + dy, b.1 + dy - dx), (a.0 - dx + dy, a.1 - dy - dx)].iter().map(pt).collect(),
                false,
            )
        }
    };
    // y points down: a positive shoelace area is clockwise on screen
    let area: f32 = c.iter().zip(c.iter().cycle().skip(1)).map(|(a, b)| a.x * b.y - b.x * a.y).sum();
    if (area < 0.0) != cut {
        c.reverse();
    }
    c
}

/// Rendered icons by (icon, pixels per unit, color): each draws on a whole pixel, so a cached one is
/// exactly what drawing it again would give.
type Cache = crate::ui::fxhash::FxHashMap<(usize, u32, [u8; 4]), Pixmap>;

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

/// Draws icon `name` scaled to `size` px at (x, y). Unknown names draw nothing.
pub fn draw(pm: &mut PixmapMut, name: &str, size: f32, x: f32, y: f32, color: Color, ts: Transform) {
    let Some(i) = index(name) else { return };
    let t = grid_transform(size, x, y, ts);
    let c = color.to_color_u8();
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        // a handful of sizes and colors in use: only a leak would reach this
        if cache.len() >= 256 {
            cache.clear();
        }
        let icon = cache.entry((i, t.sx.to_bits(), [c.red(), c.green(), c.blue(), c.alpha()])).or_insert_with(|| render(i, t.sx, color));
        crate::ui::node::blit(pm, icon.as_ref(), t.tx as i32, t.ty as i32, 1.0);
    });
}

/// Icon `i` at `k` pixels per unit, on its own 16 unit canvas.
fn render(i: usize, k: f32, color: Color) -> Pixmap {
    let n = (GRID * k).ceil() as u32;
    let mut pix = Pixmap::new(n, n).expect("icon size");
    for s in ICONS[i].1 {
        let mut paint = Paint::default();
        let mut c = color;
        c.apply_opacity(s.alpha);
        paint.set_color(c);
        pix.fill_path(&path(s), &paint, FillRule::Winding, Transform::from_scale(k, k), None);
    }
    pix
}

/// Pixels per grid unit for an icon box `dev` device px wide: whole (every edge on a pixel) or else
/// half pixels (every even unit on one) when that keeps it within 6% of the box, else exact: an
/// icon keeps the size it is laid out at beside text and bars at every scale (whole units only left
/// a 24px icon at 16px at scale 1, and at 32px at 1.5).
fn grid_scale(dev: f32) -> f32 {
    let exact = dev / GRID;
    [exact.floor(), (exact * 2.0).floor() / 2.0].into_iter().find(|&k| k > 0.0 && k >= exact * 0.94).unwrap_or(exact)
}

/// Grid units to device pixels for an icon box of `size` at (x, y) (`grid_scale`), centered on a
/// whole pixel.
fn grid_transform(size: f32, x: f32, y: f32, ts: Transform) -> Transform {
    // the surface transform only scales and translates
    let dev = size * ts.sx;
    let k = grid_scale(dev);
    let mut o = Point::from_xy(x, y);
    ts.map_point(&mut o);
    let pad = (dev - GRID * k) / 2.0;
    Transform::from_row(k, 0.0, 0.0, k, (o.x + pad).round(), (o.y + pad).round())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_keep_their_size_at_every_scale() {
        // whole pixels per unit where that stays close, half pixels next, exact otherwise
        assert_eq!(grid_scale(16.0), 1.0);
        assert_eq!(grid_scale(24.0), 1.5, "24px at scale 1: not 16px");
        assert_eq!(grid_scale(32.0), 2.0);
        assert_eq!(grid_scale(36.0), 2.25, "24px at 1.5: not 32px");
        assert_eq!(grid_scale(42.0), 2.5);
        assert_eq!(grid_scale(48.0), 3.0);
        assert_eq!(grid_scale(72.0), 4.5, "48px at 1.5: half pixels, full size");
        assert_eq!(grid_scale(8.0), 0.5);
        for dev in [12.0, 20.0, 24.0, 28.0, 36.0, 42.0, 54.0, 63.0, 96.0] {
            let k = grid_scale(dev);
            assert!(k * GRID <= dev && k * GRID >= dev * 0.94, "{dev}px drawn at {}", k * GRID);
        }
    }

    #[test]
    fn table_is_sorted_for_binary_search() {
        assert!(ICONS.windows(2).all(|w| w[0].0 < w[1].0));
        for (i, (n, _)) in ICONS.iter().enumerate() {
            assert_eq!(index(n), Some(i));
        }
    }

    fn seg_dist(p: Point, a: Point, b: Point) -> f32 {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        (p.x - a.x - t * dx).hypot(p.y - a.y - t * dy)
    }

    /// Shortest distance between two sets of polylines (closed: each contour's last point joins its first).
    fn dist(a: &[Vec<Point>], b: &[Vec<Point>], closed: bool) -> f32 {
        let one_way = |a: &[Vec<Point>], b: &[Vec<Point>]| {
            let mut d = f32::MAX;
            for c in b {
                let n = if closed { c.len() } else { c.len().saturating_sub(1) };
                for i in 0..n {
                    let (s, e) = (c[i], c[(i + 1) % c.len()]);
                    for &p in a.iter().flatten() {
                        d = d.min(seg_dist(p, s, e));
                    }
                }
            }
            d
        };
        one_way(a, b).min(one_way(b, a))
    }

    /// Width of a convex contour: its narrowest extent across one of its edges.
    fn width(c: &[Point]) -> f32 {
        (0..c.len())
            .map(|i| {
                let (a, b) = (c[i], c[(i + 1) % c.len()]);
                let len = (b.x - a.x).hypot(b.y - a.y);
                c.iter().map(|p| ((b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x)).abs() / len).fold(0.0, f32::max)
            })
            .fold(f32::MAX, f32::min)
    }

    fn close(what: &str, got: f32) {
        assert!((got - 2.0).abs() < 1e-4, "{what}: {got}, not 2");
    }

    /// Every band, ray and dot exactly 2 thick, across 45deg edges too, and every neighbor exactly 2 apart.
    #[test]
    fn exact_widths_and_gaps() {
        let c = |p: &Part| vec![part(p)];
        for (name, p) in [("BAND1", BAND1), ("BAND2", BAND2), ("WAVE1", WAVE1), ("WAVE2", WAVE2)] {
            let B(f) = p else { unreachable!() };
            let (outer, inner) = fan_edges(&f);
            close(name, dist(&[outer], &[inner], false));
        }
        for (i, p) in RAYS.iter().chain(&BT_DOTS).chain(&RUNE[2..]).enumerate() {
            close(&format!("ray/dot/tail {i}"), width(&c(p)[0]));
        }
        let gaps = [
            ("DOT-BAND1", DOT, BAND1),
            ("BAND1-BAND2", BAND1, BAND2),
            ("SPEAKER-WAVE1", SPEAKER, WAVE1),
            ("WAVE1-WAVE2", WAVE1, WAVE2),
            ("SPEAKER-X", SPEAKER, MUTE_X[0]),
            ("SPEAKER-X", SPEAKER, MUTE_X[1]),
            ("refresh halves", REFRESH[0], REFRESH[1]),
        ];
        for (name, a, b) in gaps {
            close(name, dist(&c(&a), &c(&b), true));
        }
        for (i, r) in RAYS.iter().enumerate() {
            let d = dist(&c(&SUN), &c(r), true);
            close(&format!("SUN-ray {i}"), d);
        }
        // each diagonal ray exactly 2 from the straight rays either side
        for (d, s) in [(4, 0), (4, 2), (5, 0), (5, 3), (6, 1), (6, 2), (7, 1), (7, 3)] {
            close(&format!("ray {d}-ray {s}"), dist(&c(&RAYS[d]), &c(&RAYS[s]), true));
        }
        close("SLASH-SLASH_GAP", dist(&c(&SLASH.parts[0]), &c(&SLASH_GAP), true));
        let rune: Vec<Vec<Point>> = RUNE.iter().map(part).collect();
        for (i, dot) in BT_DOTS.iter().enumerate() {
            close(&format!("RUNE-dot {i}"), dist(&rune, &c(dot), true));
        }
    }

    /// 4-connected components of `mask` (n x n), as pixel indices.
    fn components(mask: &[bool], n: usize) -> Vec<Vec<usize>> {
        let mut seen = vec![false; mask.len()];
        let mut out = Vec::new();
        for start in 0..mask.len() {
            if !mask[start] || seen[start] {
                continue;
            }
            seen[start] = true;
            let (mut comp, mut stack) = (Vec::new(), vec![start]);
            while let Some(i) = stack.pop() {
                comp.push(i);
                let (x, y) = (i % n, i / n);
                let next = [(x > 0).then(|| i - 1), (x + 1 < n).then(|| i + 1), (y > 0).then(|| i - n), (y + 1 < n).then(|| i + n)];
                for j in next.into_iter().flatten() {
                    if mask[j] && !seen[j] {
                        seen[j] = true;
                        stack.push(j);
                    }
                }
            }
            out.push(comp);
        }
        out
    }

    /// Euclidean distance (pixels) from every pixel to the nearest `target` one (Felzenszwalb and Huttenlocher).
    fn edt(target: &[bool], n: usize) -> Vec<f32> {
        const INF: f32 = 1e12;
        let pass = |f: &[f32]| -> Vec<f32> {
            let (mut v, mut z, mut d) = (vec![0usize; n], vec![0f32; n + 1], vec![0f32; n]);
            let mut k = 0;
            z[0] = -INF;
            z[1] = INF;
            for q in 1..n {
                loop {
                    let p = v[k];
                    let s = ((f[q] + (q * q) as f32) - (f[p] + (p * p) as f32)) / (2.0 * (q as f32 - p as f32));
                    if s <= z[k] && k > 0 {
                        k -= 1;
                        continue;
                    }
                    if s <= z[k] {
                        v[0] = q;
                        z[1] = INF;
                        break;
                    }
                    k += 1;
                    v[k] = q;
                    z[k] = s;
                    z[k + 1] = INF;
                    break;
                }
            }
            k = 0;
            for (q, out) in d.iter_mut().enumerate() {
                while z[k + 1] < q as f32 {
                    k += 1;
                }
                let p = v[k];
                *out = (q as f32 - p as f32).powi(2) + f[p];
            }
            d
        };
        let mut g: Vec<f32> = target.iter().map(|&t| if t { 0.0 } else { INF }).collect();
        for x in 0..n {
            let col: Vec<f32> = (0..n).map(|y| g[y * n + x]).collect();
            for (y, v) in pass(&col).into_iter().enumerate() {
                g[y * n + x] = v;
            }
        }
        for y in 0..n {
            let row = pass(&g[y * n..(y + 1) * n]);
            g[y * n..(y + 1) * n].copy_from_slice(&row);
        }
        g.into_iter().map(f32::sqrt).collect()
    }

    /// Every icon rendered at 16px per unit: no part (or what a cut leaves of one) and no hole is
    /// narrower than 2, and no two parts are closer than 2, within a pixel of anti-aliasing.
    #[test]
    fn no_slivers_or_tight_gaps() {
        const K: usize = 16;
        const N: usize = 16 * K;
        const TOL: f32 = 1.5;
        let mut bad = Vec::new();
        for (name, _) in ICONS.iter() {
            let mut pm = Pixmap::new(N as u32, N as u32).unwrap();
            draw(&mut pm.as_mut(), name, N as f32, 0.0, 0.0, Color::BLACK, Transform::identity());
            // half covered, dim parts included
            let inside: Vec<bool> = pm.pixels().iter().map(|p| p.alpha() as f32 >= 255.0 * DIM / 2.0).collect();
            let parts = components(&inside, N);
            let outside: Vec<bool> = inside.iter().map(|b| !b).collect();
            let edge = |i: &usize| i.is_multiple_of(N) || i / N == 0 || i % N == N - 1 || i / N == N - 1;
            let holes: Vec<Vec<usize>> = components(&outside, N).into_iter().filter(|c| !c.iter().any(edge)).collect();
            for (what, comps) in [("part", &parts), ("hole", &holes)] {
                for c in comps.iter() {
                    let mut target = vec![true; N * N];
                    c.iter().for_each(|&i| target[i] = false);
                    let d = edt(&target, N);
                    let r = c.iter().map(|&i| d[i]).fold(0.0, f32::max);
                    // r is a radius plus half a pixel
                    if r + TOL < K as f32 {
                        let (x, y) = (c.iter().map(|i| i % N).min().unwrap() / K, c.iter().map(|i| i / N).min().unwrap() / K);
                        bad.push(format!("{name}: a {what} at ({x}, {y}) only {:.2} wide", 2.0 * r / K as f32));
                    }
                }
            }
            for (i, a) in parts.iter().enumerate() {
                let mut target = vec![false; N * N];
                a.iter().for_each(|&j| target[j] = true);
                let d = edt(&target, N);
                for b in &parts[i + 1..] {
                    // centers of the facing pixels: the gap plus one pixel
                    let m = b.iter().map(|&j| d[j]).fold(f32::MAX, f32::min) - 1.0;
                    if m + TOL < 2.0 * K as f32 {
                        bad.push(format!("{name}: two parts {:.2} apart", m / K as f32));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Every icon rendered at 16px per unit, as a mask of its half covered pixels (dim parts included).
    fn mask(name: &str, n: usize) -> Vec<bool> {
        let mut pm = Pixmap::new(n as u32, n as u32).unwrap();
        draw(&mut pm.as_mut(), name, n as f32, 0.0, 0.0, Color::BLACK, Transform::identity());
        pm.pixels().iter().map(|p| p.alpha() as f32 >= 255.0 * DIM / 2.0).collect()
    }

    /// Every part's nearest neighbor is exactly 2 away, and so is every hole's (another hole, or the
    /// outside, across the wall between them), within a pixel of anti-aliasing.
    #[test]
    fn nearest_gaps_are_exactly_2() {
        const K: usize = 16;
        const N: usize = 16 * K;
        const TOL: f32 = 1.5;
        let mut bad = Vec::new();
        for (name, _) in ICONS.iter() {
            let inside = mask(name, N);
            let outside: Vec<bool> = inside.iter().map(|b| !b).collect();
            let parts = components(&inside, N);
            let edge = |i: &usize| i.is_multiple_of(N) || i / N == 0 || i % N == N - 1 || i / N == N - 1;
            let holes: Vec<Vec<usize>> = components(&outside, N).into_iter().filter(|c| !c.iter().any(edge)).collect();
            // a part's neighbors are the other parts; a hole's are all the other outside pixels
            let groups: [(&str, &Vec<Vec<usize>>, &Vec<bool>); 2] = [("part", &parts, &inside), ("hole", &holes, &outside)];
            for (what, comps, pool) in groups {
                if what == "part" && comps.len() < 2 {
                    continue;
                }
                for c in comps.iter() {
                    let mut target = pool.clone();
                    c.iter().for_each(|&i| target[i] = false);
                    let d = edt(&target, N);
                    // centers of the facing pixels: the gap plus one pixel
                    let m = (c.iter().map(|&i| d[i]).fold(f32::MAX, f32::min) - 1.0) / K as f32;
                    if (m - 2.0).abs() > TOL / K as f32 {
                        let (x, y) = (c.iter().map(|i| i % N).min().unwrap() / K, c.iter().map(|i| i / N).min().unwrap() / K);
                        bad.push(format!("{name}: the {what} at ({x}, {y}) is {m:.2} from its nearest neighbor"));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Ink bounds per icon, as the design rules size them: inside the 14x14 box (the Wi-Fi and volume fans
    /// and the Bluetooth dots may use the full 16), upright objects exactly 10x14, the keyboard 14x10. The
    /// table (with ink coverage, in square units): `cargo test sizes -- --nocapture`.
    #[test]
    fn sizes() {
        const UPRIGHT: [&str; 7] = ["battery-full", "battery-warning", "mouse", "pause", "phone", "play", "speaker"];
        let mut bad = Vec::new();
        const K: usize = 16;
        const N: usize = 16 * K;
        for (name, _) in ICONS.iter() {
            let m = mask(name, N);
            let on: Vec<usize> = (0..N * N).filter(|&i| m[i]).collect();
            let (x0, x1) = (on.iter().map(|i| i % N).min().unwrap(), on.iter().map(|i| i % N).max().unwrap() + 1);
            let (y0, y1) = (on.iter().map(|i| i / N).min().unwrap(), on.iter().map(|i| i / N).max().unwrap() + 1);
            let u = |p: usize| p as f32 / K as f32;
            let cover = on.len() as f32 / (K * K) as f32;
            println!("{name:18} x {:5.2}..{:5.2}  y {:5.2}..{:5.2}  {:5.2}x{:5.2}  ink {cover:6.2}", u(x0), u(x1), u(y0), u(y1), u(x1 - x0), u(y1 - y0));
            // within a pixel of anti-aliasing
            let (w, h, near) = (u(x1 - x0), u(y1 - y0), |a: f32, b: f32| (a - b).abs() <= 1.0 / K as f32);
            let fan = name.starts_with("wifi") || name.starts_with("volume") || *name == "bluetooth-on";
            let inside = fan || (u(x0) >= 1.0 - 1.0 / K as f32 && u(y0) >= 1.0 - 1.0 / K as f32 && u(x1) <= 15.0 + 1.0 / K as f32 && u(y1) <= 15.0 + 1.0 / K as f32);
            let sized = if UPRIGHT.contains(name) {
                near(w, 10.0) && near(h, 14.0)
            } else if ["keyboard", "link"].contains(name) {
                near(w, 14.0) && near(h, 10.0)
            } else {
                true
            };
            if !inside || !sized {
                bad.push(format!("{name}: {w:.2}x{h:.2} at ({:.2}, {:.2})", u(x0), u(y0)));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Every icon at 64px (32 at scale 2, the largest flurry draws) over its name, in Nord colors:
    /// `FLURRY_ICON_SHEET=sheet.png cargo test sheet -- --ignored`.
    #[test]
    #[ignore = "writes a PNG to $FLURRY_ICON_SHEET"]
    fn sheet() {
        use crate::lib::style::IOSEVKA;
        use crate::ui::text::{self, Font, Wrap};
        let out = std::env::var("FLURRY_ICON_SHEET").expect("FLURRY_ICON_SHEET");
        const SIZE: u32 = 64;
        const COLS: u32 = 6;
        const CELL_W: u32 = 192;
        const CELL_H: u32 = 136;
        const GAP: u32 = 16;
        // Polar Night background and cells, Frost icons, Snow Storm names
        let bg = Color::from_rgba8(0x2e, 0x34, 0x40, 0xff);
        let cell = Color::from_rgba8(0x3b, 0x42, 0x52, 0xff);
        let ink = Color::from_rgba8(0x88, 0xc0, 0xd0, 0xff);
        let label = Color::from_rgba8(0xd8, 0xde, 0xe9, 0xff);
        let rows = ICON_COUNT.div_ceil(COLS as usize) as u32;
        let mut sheet = Pixmap::new(GAP + COLS * (CELL_W + GAP), GAP + rows * (CELL_H + GAP)).unwrap();
        sheet.fill(bg);
        let font = Font { family: IOSEVKA, weight: 400, size: 16.0 };
        let mut paint = Paint::default();
        paint.set_color(cell);
        for (i, (name, _)) in ICONS.iter().enumerate() {
            let (x, y) = (GAP + (i as u32 % COLS) * (CELL_W + GAP), GAP + (i as u32 / COLS) * (CELL_H + GAP));
            let r = tiny_skia::Rect::from_xywh(x as f32, y as f32, CELL_W as f32, CELL_H as f32).unwrap();
            sheet.fill_rect(r, &paint, Transform::identity(), None);
            draw(&mut sheet.as_mut(), name, SIZE as f32, (x + (CELL_W - SIZE) / 2) as f32, (y + GAP) as f32, ink, Transform::identity());
            let l = text::layout(name, &font, None, Wrap::None, false);
            let lx = x as f32 + ((CELL_W as f32 - l.width()) / 2.0).round();
            text::draw(&mut sheet.as_mut(), &l, lx, (y + GAP + SIZE + GAP) as f32, label, Transform::identity());
        }
        let png = crate::ui::image::encode_png::<4>(sheet.width(), sheet.height(), |y, row| {
            let n = row.len();
            row.copy_from_slice(&sheet.data()[y as usize * n..(y as usize + 1) * n]);
        });
        std::fs::write(&out, png).unwrap();
    }
}
