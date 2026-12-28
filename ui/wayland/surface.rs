// Layer and lock surfaces: sizing from content, damage-tracked repaints into shm double buffers,
// single-pixel dim and shared-image backdrops.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;

use tiny_skia::{Color, PixmapMut, Transform};
use wayland_client::protocol::{wl_buffer, wl_callback, wl_output, wl_subsurface, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, backend::ObjectId};
use wayland_protocols::ext::session_lock::v1::client::ext_session_lock_surface_v1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1;
use wayland_protocols::wp::viewporter::client::wp_viewport;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

use super::shm::{Buffer, ShmImage, new_buffer};
use super::{Anchor, Ctx, Ev, KeyEvent, Keymode, PointerEvent, SCALE_ONE, SURFACES, Wl, ctx, push, runtime, surface};
use crate::ui::node::{Item, Items, Node, ScrollItem};
use crate::ui::window::Spec;

thread_local! {
    /// pixels of one damage rect, reused by every surface's partial repaints
    static SCRATCH: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

pub(super) enum Role {
    Layer(zwlr_layer_surface_v1::ZwlrLayerSurfaceV1),
    Lock(ext_session_lock_surface_v1::ExtSessionLockSurfaceV1),
    None,
}

pub type BuildFn = Rc<dyn Fn() -> Node>;

/// The smallest logical length that is a whole number of buffer pixels at `scale` (120ths): 2 at
/// 1.5, 4 at 1.25. Sizes and subsurface offsets in multiples of it map 1:1 onto output pixels, so
/// the compositor never resamples (blurs) a fractionally scaled buffer.
pub(super) fn snap_step(scale: u32) -> u32 {
    fn gcd(a: u32, b: u32) -> u32 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let scale = scale.max(1);
    SCALE_ONE / gcd(scale, SCALE_ONE)
}

/// `v` rounded up to a multiple of `step`.
fn snap_up(v: u32, step: u32) -> u32 {
    v.div_ceil(step) * step
}

/// Buffer px for `logical` px at `scale` (120ths), rounded halfway away from zero as the protocol says.
fn to_px(logical: u32, scale: u32) -> Option<u32> {
    let px = (logical as u64 * scale as u64 + SCALE_ONE as u64 / 2) / SCALE_ONE as u64;
    u32::try_from(px.max(1)).ok()
}

/// What `node`, laid out in a `w`x`h` surface, paints: x, y, w, h in logical px, on whole buffer
/// pixels (the step), so the subsurface lands on output pixels, unresampled.
fn content_box(node: &Node, (w, h): (u32, u32), scale: u32) -> (f32, f32, u32, u32) {
    let step = snap_step(scale) as f32;
    let bounds = node.paint_bounds();
    let x0 = ((bounds.left() / step).floor() * step).max(0.0);
    let y0 = ((bounds.top() / step).floor() * step).max(0.0);
    let x1 = ((bounds.right() / step).ceil() * step).min(w as f32).max(x0 + 1.0);
    let y1 = ((bounds.bottom() / step).ceil() * step).min(h as f32).max(y0 + 1.0);
    (x0, y0, (x1 - x0).max(1.0) as u32, (y1 - y0).max(1.0) as u32)
}

/// The buffer size for a `content_box` and what maps the layout onto it.
fn content_transform((x, y, w, h): (f32, f32, u32, u32), scale: u32) -> Option<(u32, u32, Transform)> {
    let (pw, ph) = (to_px(w, scale)?, to_px(h, scale)?);
    Some((pw, ph, Transform::from_scale(pw as f32 / w as f32, ph as f32 / h as f32).pre_translate(-x, -y)))
}

/// Lays `node` out as a window's content filling `output` and notes the backdrops it would paint; with
/// `paint`, paints it too (into nothing), which leaves its glyphs and shadows cached.
pub fn rehearse(node: &mut Node, output: &super::Output, paint: bool) {
    let (size, scale) = (output.logical_size(), output.scale120());
    node.allocate(0.0, 0.0, size.0 as f32, size.1 as f32);
    let Some((pw, ph, ts)) = content_transform(content_box(node, size, scale), scale) else { return };
    if !paint {
        node.note_backdrops(ts);
    } else if let Some(mut pm) = tiny_skia::Pixmap::new(pw, ph) {
        node.paint(&mut pm.as_mut(), ts);
    }
}

/// A subsurface with an empty input region (input goes to the parent), stacked above earlier ones.
pub(super) fn subsurface(c: &Ctx, parent: &wl_surface::WlSurface) -> (wl_surface::WlSurface, wl_subsurface::WlSubsurface) {
    let wl = c.compositor.create_surface(&c.qh, ());
    let sub = c.subcompositor.get_subsurface(&wl, parent, &c.qh, ());
    sub.set_desync();
    no_input(c, &wl);
    (wl, sub)
}

/// A solid rectangle over its surface: a single-pixel buffer the viewport stretches, so moving or
/// resizing it paints nothing (the screenshot selection).
struct Solid {
    wl: wl_surface::WlSurface,
    sub: wl_subsurface::WlSubsurface,
    viewport: wp_viewport::WpViewport,
    buffer: wl_buffer::WlBuffer,
    /// x, y, w, h shown (None: hidden)
    at: Cell<Option<(i32, i32, i32, i32)>>,
}

impl Solid {
    fn new(c: &Ctx, parent: &wl_surface::WlSurface, [r, g, b, a]: [f32; 4]) -> Solid {
        let (wl, sub) = subsurface(c, parent);
        // synced: every rect moves in the parent's commit, all in one frame
        sub.set_sync();
        let premul = |v: f32| (v * a * u32::MAX as f32) as u32;
        let buffer = c.single_pixel.create_u32_rgba_buffer(premul(r), premul(g), premul(b), (a * u32::MAX as f32) as u32, &c.qh, ());
        Solid { viewport: c.viewporter.get_viewport(&wl, &c.qh, ()), wl, sub, buffer, at: Cell::new(None) }
    }

    /// True when the parent needs a commit.
    fn show(&self, r: Option<(i32, i32, i32, i32)>) -> bool {
        let r = r.filter(|r| r.2 > 0 && r.3 > 0);
        let old = self.at.replace(r);
        if old == r {
            return false;
        }
        match r {
            None => self.wl.attach(None, 0, 0),
            Some((x, y, w, h)) => {
                if old.is_none_or(|o| (o.0, o.1) != (x, y)) {
                    self.sub.set_position(x, y);
                }
                if old.is_some_and(|o| (o.2, o.3) == (w, h)) {
                    return true; // moved only: parent state
                }
                self.viewport.set_destination(w, h);
                if old.is_none() {
                    self.wl.attach(Some(&self.buffer), 0, 0);
                    self.wl.damage_buffer(0, 0, 1, 1);
                }
            }
        }
        self.wl.commit();
        true
    }

    fn destroy(&self) {
        self.viewport.destroy();
        self.sub.destroy();
        self.wl.destroy();
        self.buffer.destroy();
    }
}

fn no_input(c: &Ctx, wl: &wl_surface::WlSurface) {
    let region = c.compositor.create_region(&c.qh, ());
    wl.set_input_region(Some(&region));
    region.destroy();
}

/// The content subsurface over a backdrop on the main surface, which the viewport stretches.
pub(super) struct Content {
    pub(super) wl: wl_surface::WlSurface,
    pub(super) sub: wl_subsurface::WlSubsurface,
    pub(super) viewport: wp_viewport::WpViewport,
    /// on the subsurface: maps the content buffer (scale x size) onto its logical size
    draw: wp_viewport::WpViewport,
    /// where the content sits unmoved (logical x, y, w, h) and its buffer's size in px
    rect: Cell<(i32, i32, u32, u32)>,
    px: Cell<(u32, u32)>,
    /// placement last sent (position, size, source crop): unchanged sends nothing
    placed: Cell<Option<Placed>>,
}

/// Subsurface position, viewport destination, and source crop bits (None: the whole buffer).
type Placed = ((i32, i32), (i32, i32), Option<[u64; 4]>);

/// A slide step: the content's offset, or None when the slide is over.
pub type SlideStep = Rc<dyn Fn() -> Option<(i32, i32)>>;

impl Content {
    pub(super) fn new(c: &Ctx, parent: &wl_surface::WlSurface) -> Content {
        let (wl, sub) = subsurface(c, parent);
        let draw = c.viewporter.get_viewport(&wl, &c.qh, ());
        Content { wl, sub, viewport: c.viewporter.get_viewport(parent, &c.qh, ()), draw, rect: Cell::new((0, 0, 1, 1)), px: Cell::new((1, 1)), placed: Cell::new(None) }
    }
}

/// A frame painted ahead of its show (`Surface::prepare`), valid at this surface size and scale.
struct Ready {
    key: u64,
    size: (u32, u32),
    scale: u32,
    /// the content's rect (logical)
    rect: (i32, i32, u32, u32),
    items: Items,
    buf: Buffer,
}

pub struct Inner {
    pub(super) wl: wl_surface::WlSurface,
    role: RefCell<Role>,
    spec_anchor: Anchor,
    content: Option<Content>,
    dim: Option<[f32; 4]>,
    size: Cell<(u32, u32)>,
    fixed: (u32, u32),
    exclusive: i32,
    /// in 120ths (180: 1.5)
    pub(super) scale: Cell<u32>,
    /// the compositor's preferred fractional scale for this surface (None: integer scales only)
    frac: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    /// logical size the drawn buffer's viewport was last given (None: not set, or the image's)
    drawn: Cell<Option<(u32, u32)>>,
    configured: Cell<bool>,
    buffers: RefCell<Vec<Buffer>>,
    ready: RefCell<Vec<Ready>>,
    /// the prepared frame the next render puts up instead of painting
    armed: Cell<Option<u64>>,
    frame_pending: Cell<bool>,
    redraw_queued: Cell<bool>,
    /// mapped again after `unmap`: the next frame must attach a buffer even if nothing changed
    remapped: Cell<bool>,
    /// hidden but kept mapped (`park`): content detached, nothing drawn until `unpark`
    parked: Cell<bool>,
    /// takes pointer input when shown (`Spec::input`)
    input: bool,
    /// unmaps whose sync hasn't come back: configures before then are for the old mapping
    stale: Cell<u32>,
    build: BuildFn,
    pub(super) on_key: RefCell<Option<Rc<dyn Fn(&KeyEvent)>>>,
    pub(super) on_pointer: RefCell<Option<Rc<dyn Fn(PointerEvent)>>>,
    /// the compositor closed it (its output went away)
    pub(super) on_closed: RefCell<Option<Box<dyn FnOnce()>>>,
    after_render: RefCell<Option<Rc<dyn Fn(&Node)>>>,
    /// run once the next frame is committed and flushed
    committed: RefCell<Vec<Box<dyn FnOnce()>>>,
    /// run right after the next frame's commit, so what they commit goes out in the same flush
    on_commit: RefCell<Vec<Box<dyn FnOnce()>>>,
    /// configured but not drawing until released (a backdrop waiting for what goes over it)
    held: Cell<bool>,
    image: RefCell<Option<Rc<ShmImage>>>,
    img_viewport: RefCell<Option<wp_viewport::WpViewport>>,
    dim_buffer: RefCell<Option<wl_buffer::WlBuffer>>,
    /// what the main surface shows under the content: (image id or 0 for dim, w, h)
    backdrop_key: Cell<Option<(u64, u32, u32)>>,
    gradient: Option<Gradient>,
    damage: RefCell<Damage>,
    /// the output a lock surface is on: it dies with it
    pub(super) output: Option<wl_output::WlOutput>,
    /// the tree the initial commit was sized from: the configure's render paints it
    prebuilt: RefCell<Option<Node>>,
    /// the layer size last asked for (0: stretched/fixed axis); asked again only when it changes
    requested: Cell<Option<(u32, u32)>>,
    /// gets every motion (crosshair cursor), not only scrolls
    pub(super) track_pointer: Cell<bool>,
    solids: RefCell<Vec<Solid>>,
    /// the content moved by this much (logical px) without a repaint: the compositor shifts the
    /// committed buffer (slide animations)
    offset: Cell<(i32, i32)>,
    /// a running slide: its step, and what runs once the content has left the surface
    slide: RefCell<Option<(SlideStep, Rc<dyn Fn()>)>>,
    /// the backdrop buffer last attached: re-attached to keep frame callbacks coming when a slide
    /// step moves nothing
    backdrop_buf: RefCell<Option<wl_buffer::WlBuffer>>,
}

/// Where content at logical `rect` (its buffer `px` big) shows when moved by `offset` inside a
/// `size` surface: the visible part's position and size, and the buffer crop showing it (None: all
/// of it). Never past the surface, the crop never past the buffer (a protocol error).
fn placement((x, y, bw, bh): (i32, i32, u32, u32), (pw, ph): (u32, u32), (dx, dy): (i32, i32), (w, h): (u32, u32)) -> (i32, i32, i32, i32, Option<[f64; 4]>) {
    let (x0, y0) = (x + dx, y + dy);
    let (vx0, vy0) = (x0.clamp(0, (w as i32 - 1).max(0)), y0.clamp(0, (h as i32 - 1).max(0)));
    let vx1 = (x0 + bw as i32).min(w as i32).max(vx0 + 1);
    let vy1 = (y0 + bh as i32).min(h as i32).max(vy0 + 1);
    let (vw, vh) = (vx1 - vx0, vy1 - vy0);
    let src = (vx0 != x0 || vy0 != y0 || vw != bw as i32 || vh != bh as i32).then(|| {
        let (kx, ky) = (pw as f64 / bw as f64, ph as f64 / bh as f64);
        let sx = ((vx0 - x0) as f64 * kx).clamp(0.0, pw as f64 - 1.0);
        let sy = ((vy0 - y0) as f64 * ky).clamp(0.0, ph as f64 - 1.0);
        [sx, sy, (vw as f64 * kx).clamp(1.0, pw as f64 - sx), (vh as f64 * ky).clamp(1.0, ph as f64 - sy)]
    });
    (vx0, vy0, vw, vh, src)
}

/// Buffer pixel rect: x, y, w, h.
type PxRect = (u32, u32, u32, u32);

/// What the last frames painted and where they differed, so a frame repaints only what changed.
#[derive(Default)]
struct Damage {
    items: Vec<Item>,
    scrolls: Vec<ScrollItem>,
    size: (u32, u32),
    frame: u64,
    /// recent frames' damage (None: everything), newest last
    history: std::collections::VecDeque<(u64, Option<Vec<PxRect>>)>,
}

/// A scrolled region (buffer px) whose pixels move `dy` px down instead of being repainted.
#[derive(Clone, Copy, Debug)]
struct Shift {
    region: PxRect,
    dy: i32,
}

/// How a frame differs from the last one: regions to move, then rects to repaint.
#[derive(Debug)]
struct Plan {
    shifts: Vec<Shift>,
    paint: Vec<PxRect>,
}

impl Plan {
    /// Every pixel that changes on screen.
    fn changed(&self) -> Vec<PxRect> {
        merge(self.paint.iter().copied().chain(self.shifts.iter().map(|s| s.region)).collect())
    }
}

/// `r` grown by `pad` in whole buffer px, inside the buffer.
fn px_rect(r: tiny_skia::Rect, pad: f32, size: (u32, u32)) -> Option<PxRect> {
    let x0 = (r.left() - pad).floor().max(0.0) as u32;
    let y0 = (r.top() - pad).floor().max(0.0) as u32;
    let x1 = ((r.right() + pad).ceil().max(0.0) as u32).min(size.0);
    let y1 = ((r.bottom() + pad).ceil().max(0.0) as u32).min(size.1);
    (x1 > x0 && y1 > y0).then(|| (x0, y0, x1 - x0, y1 - y0))
}

fn intersect(a: PxRect, b: PxRect) -> Option<PxRect> {
    let (x0, y0) = (a.0.max(b.0), a.1.max(b.1));
    let (x1, y1) = ((a.0 + a.2).min(b.0 + b.2), (a.1 + a.3).min(b.1 + b.3));
    (x1 > x0 && y1 > y0).then(|| (x0, y0, x1 - x0, y1 - y0))
}

fn moved(r: tiny_skia::Rect, dy: f32) -> tiny_skia::Rect {
    tiny_skia::Rect::from_ltrb(r.left(), r.top() + dy, r.right(), r.bottom() + dy).unwrap_or(r)
}

/// Copies rect `r` of a `pw`-wide frame.
fn copy_rect(src: &[u8], dst: &mut [u8], pw: u32, (x, y, w, h): PxRect) {
    let n = w as usize * 4;
    for row in y..y + h {
        let at = (row as usize * pw as usize + x as usize) * 4;
        dst[at..at + n].copy_from_slice(&src[at..at + n]);
    }
}

/// Moves the pixels of `s.region` down by `s.dy` (up if negative) within it.
fn shift(px: &mut [u8], pw: u32, s: &Shift) {
    let (x, y, w, h) = s.region;
    let n = w as usize * 4;
    let at = |row: u32| (row as usize * pw as usize + x as usize) * 4;
    let d = s.dy.unsigned_abs();
    if s.dy > 0 {
        for row in (y + d..y + h).rev() {
            px.copy_within(at(row - d)..at(row - d) + n, at(row));
        }
    } else {
        for row in y..y + h - d {
            px.copy_within(at(row + d)..at(row + d) + n, at(row));
        }
    }
}

/// Brings `dst`, holding frame `held`, up to the last frame (copied from `newest`, the buffer
/// holding that, else repainted) and moves its scrolled regions; returns the rects left to paint
/// (None: all of it).
fn prepare(plan: Plan, damage: &Damage, held: u64, newest: Option<&[u8]>, dst: &mut [u8], pw: u32) -> Option<Vec<PxRect>> {
    let Plan { mut shifts, mut paint } = plan;
    if held != damage.frame {
        let stale = damage.since(held);
        match newest {
            Some(src) => match stale {
                Some(rects) => rects.into_iter().for_each(|r| copy_rect(src, dst, pw, r)),
                None => dst.copy_from_slice(&src[..dst.len()]),
            },
            None => {
                // stale pixels must not be moved: the scrolled regions get repainted too
                paint.extend(stale?);
                paint.extend(shifts.drain(..).map(|s| s.region));
                paint = merge(paint);
            }
        }
    }
    shifts.iter().for_each(|s| shift(dst, pw, s));
    Some(paint)
}

impl Damage {
    /// How `items` paints differently from the last frame (None: everything). A scroll that only
    /// moved by whole pixels gets its pixels moved: just what it brings in, and whatever changed
    /// besides, is repainted.
    fn plan(&self, items: &Items, size: (u32, u32), scale: f32) -> Option<Plan> {
        if self.frame == 0 || self.size != size {
            return None;
        }
        // antialiasing and glyph overhang reach slightly past the boxes
        let pad = (2.0 * scale).ceil();
        let bits = |r: tiny_skia::Rect| [r.left(), r.top(), r.right(), r.bottom()].map(f32::to_bits);
        let mut shifts: Vec<(u32, Shift)> = vec![];
        for (i, (new, old)) in items.scrolls.iter().zip(&self.scrolls).enumerate() {
            let dy = new.offset - old.offset;
            if new.nested || old.nested || dy == 0.0 || dy.fract() != 0.0 || bits(new.clip) != bits(old.clip) {
                continue;
            }
            // the rows its content layer covers (see Node::paint), the columns either frame's content reached
            let x0 = new.left.min(old.left).floor().max(0.0) as u32;
            let x1 = (new.right.max(old.right).ceil().max(0.0) as u32).min(size.0);
            let y0 = new.clip.top().round().max(0.0) as u32;
            let y1 = (new.clip.bottom().round().max(0.0) as u32).min(size.1);
            if x1 <= x0 || y1 <= y0 || dy.abs() as u32 >= y1 - y0 {
                continue;
            }
            let region = (x0, y0, x1 - x0, y1 - y0);
            if shifts.iter().all(|(_, s)| intersect(s.region, region).is_none()) {
                shifts.push((i as u32 + 1, Shift { region, dy: dy as i32 }));
            }
        }
        let shift_of = |scroll: u32| shifts.iter().find(|(k, _)| scroll != 0 && *k == scroll).map(|(_, s)| *s);
        // in a moving scroll an item is matched where it lands (old ones moved along), by its
        // unclipped rect (its clipped part changes, the moved pixels carry that); elsewhere as painted
        let q = |v: f32| (v * 64.0).round() as i32;
        let key = |it: &Item, dy: f32| match shift_of(it.scroll) {
            Some(_) => (it.scroll, [q(it.full.left()), q(it.full.top() + dy), q(it.full.right()), q(it.full.bottom() + dy)].map(|v| v as u32), [0; 4], it.hash),
            None => (0, bits(it.rect), bits(it.full), it.hash),
        };
        let old_dy = |it: &Item| shift_of(it.scroll).map_or(0.0, |s| s.dy as f32);
        let old: crate::ui::fxhash::FxHashSet<_> = self.items.iter().map(|it| key(it, old_dy(it))).collect();
        let new: crate::ui::fxhash::FxHashSet<_> = items.list.iter().map(|it| key(it, 0.0)).collect();
        let mut rects: Vec<PxRect> = items.list.iter().filter(|it| !old.contains(&key(it, 0.0))).filter_map(|it| px_rect(it.rect, pad, size)).collect();
        for it in self.items.iter().filter(|it| !new.contains(&key(it, old_dy(it)))) {
            rects.extend(match shift_of(it.scroll) {
                Some(s) => px_rect(moved(it.rect, s.dy as f32), pad, size).and_then(|r| intersect(r, s.region)),
                None => px_rect(it.rect, pad, size),
            });
        }
        for (k, s) in &shifts {
            let (x, y, w, h) = s.region;
            let d = s.dy.unsigned_abs();
            // the rows moved in from outside the region
            rects.push(if s.dy > 0 { (x, y, w, d) } else { (x, y + h - d, w, d) });
            // whatever else paints there moved along: only plain boxes look the same a step away
            let (top, bottom) = (y as f32, (y + h) as f32);
            for it in items.list.iter().chain(&self.items).filter(|it| it.scroll != *k) {
                if it.flat.is_some_and(|(a, b)| a <= top && bottom <= b) {
                    continue;
                }
                for r in [it.rect, moved(it.rect, s.dy as f32)] {
                    rects.extend(px_rect(r, pad, size).and_then(|r| intersect(r, s.region)));
                }
            }
        }
        Some(Plan { shifts: shifts.into_iter().map(|(_, s)| s).collect(), paint: merge(rects) })
    }

    /// Damage of every frame after `held` (None: unknown, repaint everything).
    fn since(&self, held: u64) -> Option<Vec<PxRect>> {
        if held == 0 {
            return None;
        }
        let mut out = vec![];
        let mut next = held + 1;
        for (n, d) in &self.history {
            if *n < next {
                continue;
            }
            if *n != next {
                return None;
            }
            out.extend(d.as_ref()?);
            next += 1;
        }
        (next == self.frame + 1).then_some(out)
    }

    fn commit(&mut self, number: u64, items: Items, size: (u32, u32), changed: Option<Vec<PxRect>>) {
        self.frame = number;
        self.items = items.list;
        self.scrolls = items.scrolls;
        self.size = size;
        self.history.push_back((number, changed));
        while self.history.len() > 4 {
            self.history.pop_front();
        }
    }
}

/// Overlapping rects merged; past a handful, one bounding rect (each is a full tree walk).
fn merge(mut rects: Vec<PxRect>) -> Vec<PxRect> {
    let union = |a: PxRect, b: PxRect| {
        let (x0, y0) = (a.0.min(b.0), a.1.min(b.1));
        let (x1, y1) = ((a.0 + a.2).max(b.0 + b.2), (a.1 + a.3).max(b.1 + b.3));
        (x0, y0, x1 - x0, y1 - y0)
    };
    let overlap = |a: PxRect, b: PxRect| a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3;
    let mut i = 0;
    while i < rects.len() {
        let mut j = i + 1;
        let mut grew = false;
        while j < rects.len() {
            if overlap(rects[i], rects[j]) {
                rects[i] = union(rects[i], rects.swap_remove(j));
                grew = true;
            } else {
                j += 1;
            }
        }
        if !grew {
            i += 1;
        }
    }
    if rects.len() > 4 {
        return vec![rects[1..].iter().fold(rects[0], |a, &b| union(a, b))];
    }
    rects
}

/// A full-size vertical gradient as a 1px-wide buffer stretched by the viewport (lockscreen cover).
pub(super) struct Gradient {
    wl: wl_surface::WlSurface,
    sub: wl_subsurface::WlSubsurface,
    viewport: wp_viewport::WpViewport,
    colors: (Color, Color),
    buffer: RefCell<Option<Buffer>>,
    /// (w, h, scale) last committed: unchanged needs no commit
    shown: Cell<Option<(u32, u32, u32)>>,
}

impl Gradient {
    pub(super) fn new(c: &Ctx, parent: &wl_surface::WlSurface, colors: (Color, Color)) -> Gradient {
        let (wl, sub) = subsurface(c, parent);
        Gradient { viewport: c.viewporter.get_viewport(&wl, &c.qh, ()), wl, sub, colors, buffer: RefCell::default(), shown: Cell::new(None) }
    }

    fn update(&self, w: u32, h: u32, scale: u32) {
        if self.shown.get() == Some((w, h, scale)) {
            return;
        }
        let Some(bh) = to_px(h, scale) else { return };
        if self.buffer.borrow().as_ref().map(|b| b.size) != Some((1, bh)) {
            let Some(b) = new_buffer(1, bh) else { return };
            let dst = unsafe { std::slice::from_raw_parts_mut(b.ptr, b.len) };
            let Some(mut pm) = PixmapMut::from_bytes(dst, 1, bh) else { return };
            let stops = vec![tiny_skia::GradientStop::new(0.0, self.colors.0), tiny_skia::GradientStop::new(1.0, self.colors.1)];
            if let Some(shader) = tiny_skia::LinearGradient::new((0.0, 0.0).into(), (0.0, bh as f32).into(), stops, tiny_skia::SpreadMode::Pad, Transform::identity())
                && let Some(r) = tiny_skia::Rect::from_xywh(0.0, 0.0, 1.0, bh as f32)
            {
                pm.fill_rect(r, &tiny_skia::Paint { shader, anti_alias: false, ..Default::default() }, Transform::identity(), None);
            }
            self.wl.attach(Some(&b.wl), 0, 0);
            self.wl.damage_buffer(0, 0, 1, bh as i32);
            *self.buffer.borrow_mut() = Some(b);
        }
        self.viewport.set_destination(w as i32, h as i32);
        self.wl.commit();
        self.shown.set(Some((w, h, scale)));
    }

    fn destroy(&self) {
        self.viewport.destroy();
        self.sub.destroy();
        self.wl.destroy();
        self.buffer.borrow_mut().take();
    }
}

pub struct Surface(Rc<Inner>);

impl Surface {
    /// A layer surface for `spec` (`per_monitor` is the window's business) on `output`.
    pub fn layer(spec: &Spec, output: Option<&wl_output::WlOutput>, build: BuildFn) -> Surface {
        let s = ctx(|c| {
            let wl = c.compositor.create_surface(&c.qh, ());
            let layer = c.layer_shell.get_layer_surface(&wl, output, spec.layer, spec.name.into(), &c.qh, wl.id());
            layer.set_anchor(spec.anchor);
            layer.set_keyboard_interactivity(spec.keymode);
            layer.set_exclusive_zone(spec.exclusive.min(0));
            layer.set_size(spec.width, spec.height);
            // sliding content lives in a subsurface the compositor moves (over a transparent backdrop)
            let dim = spec.dim.or(spec.slide.then_some([0.0; 4]));
            let content = dim.map(|_| Content::new(c, &wl));
            if !spec.input {
                no_input(c, &wl);
            }
            // the output's exact scale from the start: no first frame at a guessed scale, redrawn once the
            // compositor says otherwise
            let scale = output.and_then(|o| c.outputs.iter().find(|x| x.wl == *o)).or(c.outputs.first()).map_or(SCALE_ONE, |o| o.scale120());
            let mut s = Inner::new(c, wl, Role::Layer(layer), scale, build);
            s.spec_anchor = spec.anchor;
            s.content = content;
            s.dim = dim;
            s.size = Cell::new((spec.width.max(1), spec.height.max(1)));
            s.fixed = (spec.width, spec.height);
            s.exclusive = spec.exclusive;
            s.input = spec.input;
            s
        });
        let s = Surface::register(s);
        // initial commit: size from content first, so the configure already has the right size
        s.0.apply_content_size();
        s.0.wl.commit();
        s
    }

    pub(super) fn register(s: Inner) -> Surface {
        let s = Rc::new(s);
        SURFACES.with(|m| m.borrow_mut().insert(s.wl.id(), Rc::downgrade(&s)));
        Surface(s)
    }

    pub fn on_key(&self, f: impl Fn(&KeyEvent) + 'static) {
        *self.0.on_key.borrow_mut() = Some(Rc::new(f));
    }
    pub fn on_pointer(&self, f: impl Fn(PointerEvent) + 'static) {
        *self.0.on_pointer.borrow_mut() = Some(Rc::new(f));
    }
    /// Motion events too, under a crosshair cursor (region selection).
    pub fn track_pointer(&self) {
        self.0.track_pointer.set(true);
    }
    /// Solid rects (color, logical x/y/w/h or None: hidden) over the surface, stacked in order; a
    /// slot keeps the color it was first given. Applied in one commit, nothing repainted.
    pub fn set_rects(&self, rects: &[([f32; 4], Option<(i32, i32, i32, i32)>)]) {
        let s = &self.0;
        if !s.alive() {
            return;
        }
        let mut solids = s.solids.borrow_mut();
        ctx(|c| {
            for (color, _) in &rects[solids.len().min(rects.len())..] {
                solids.push(Solid::new(c, &s.wl, *color));
            }
        });
        let mut changed = false;
        for (sol, (_, r)) in solids.iter().zip(rects) {
            changed |= sol.show(*r);
        }
        // before the first configure the image's commit carries them
        if changed && s.configured.get() {
            s.wl.commit();
        }
    }
    /// Moves the content by (dx, dy) logical px, committed by the next render rather than now: the frame up is stale, so moving
    /// it back into view first would show the old content for a frame.
    pub fn set_offset_on_render(&self, o: (i32, i32)) {
        self.0.end_slide();
        self.0.offset.set(o);
    }
    /// Steps `step` on every frame, moving the content to the offset it returns (no repaint), until
    /// it returns None; `done` runs instead once an offset would put the content wholly outside
    /// the surface.
    pub fn slide(&self, step: SlideStep, done: Rc<dyn Fn()>) {
        let s = &self.0;
        let Some(c) = &s.content else { return };
        // position and crop in one frame: the content's commits wait for the main surface's
        c.sub.set_sync();
        *s.slide.borrow_mut() = Some((step, done));
        if !s.frame_pending.get() {
            s.step_slide();
        }
    }
    /// Size in surface (logical) pixels, as last configured (0 before that).
    pub fn size(&self) -> (u32, u32) {
        if self.0.configured.get() { self.0.size.get() } else { (0, 0) }
    }
    /// Called with the laid-out tree after every render (focus/scroll bookkeeping).
    pub fn after_render(&self, f: impl Fn(&Node) + 'static) {
        *self.0.after_render.borrow_mut() = Some(Rc::new(f));
    }
    /// Hides the surface but keeps it, its newest buffer and that frame's damage state, so showing
    /// it again repaints only what changed meanwhile (usually nothing).
    pub fn unmap(&self) {
        let s = &self.0;
        if !matches!(*s.role.borrow(), Role::Layer(_)) {
            return;
        }
        s.wl.attach(None, 0, 0);
        s.wl.commit();
        s.stale.set(s.stale.get() + 1);
        ctx(|c| c.conn.display().sync(&c.qh, Unmapped(s.wl.id())));
        s.configured.set(false);
        s.stop_drawing();
        s.held.set(false);
        s.backdrop_key.set(None);
        s.parked.set(false);
    }

    /// Maps an `unmap`ped surface again: initial commit, then the configure renders.
    pub fn remap(&self) {
        let s = &self.0;
        s.remapped.set(true);
        s.apply_content_size();
        s.wl.commit();
    }

    /// Hides a content surface but keeps it mapped: the content's buffer detached, the transparent
    /// backdrop left up with no input. Showing it again is then one commit, with no configure
    /// round trip, so it lands with the compositor's own next frame. Anything without content is
    /// `unmap`ped. One not configured yet (made ahead of a show) acks its configure but draws
    /// nothing, so its first show maps it with one commit too.
    pub fn park(&self) {
        let s = &self.0;
        if s.parked.get() || !matches!(*s.role.borrow(), Role::Layer(_)) {
            return;
        }
        let Some(c) = &s.content else { return self.unmap() };
        s.stop_drawing();
        s.parked.set(true);
        s.prebuilt.take();
        // the kept frame goes back up on unpark even if nothing changed
        s.remapped.set(true);
        c.wl.attach(None, 0, 0);
        c.wl.commit();
        ctx(|cx| no_input(cx, &s.wl));
        s.wl.commit();
    }

    pub fn parked(&self) -> bool {
        self.0.parked.get()
    }

    /// Shows a `park`ed surface again: rendered now, the input region going up with the frame's
    /// main-surface commit (a remapped render always makes one).
    pub fn unpark(&self) {
        let s = &self.0;
        if !s.parked.replace(false) {
            return;
        }
        if s.input {
            s.wl.set_input_region(None);
        }
        s.render();
    }

    /// Runs `f` once if the compositor closes the surface (its output went away).
    pub fn on_closed(&self, f: impl FnOnce() + 'static) {
        *self.0.on_closed.borrow_mut() = Some(Box::new(f));
    }

    pub fn alive(&self) -> bool {
        self.0.alive()
    }

    /// Runs `f` once this surface's next frame has been committed and sent.
    pub fn after_commit(&self, f: impl FnOnce() + 'static) {
        self.0.committed.borrow_mut().push(Box::new(f));
    }
    /// Runs `f` right after this surface's next frame is committed, ahead of the flush.
    pub fn on_commit(&self, f: impl FnOnce() + 'static) {
        self.0.on_commit.borrow_mut().push(Box::new(f));
    }
    /// Keeps the surface from drawing until `release`.
    pub fn hold(&self) {
        self.0.held.set(true);
    }
    pub fn release(&self) {
        if self.0.held.replace(false) {
            self.0.render();
        }
    }
    /// Rebuilds and repaints on the next idle pass (coalesced).
    pub fn redraw(&self) {
        self.0.queue_redraw();
    }
    /// Drops the prepared frames whose key isn't in `keys`.
    pub fn keep_ready(&self, keys: &[u64]) {
        self.0.ready.borrow_mut().retain(|r| keys.contains(&r.key));
    }
    /// Whether the frame `key` is prepared for the surface as it is now.
    pub fn is_ready(&self, key: u64) -> bool {
        self.0.ready.borrow().iter().any(|r| r.key == key && self.0.fits(r))
    }
    /// Paints what the window builds now into a buffer kept as `key`, committing nothing.
    pub fn prepare(&self, key: u64) {
        self.0.prepare(key);
    }
    /// The next render puts up the prepared frame `key` (if there), repainting nothing.
    pub fn arm(&self, key: u64) {
        self.0.armed.set(Some(key));
    }
    /// Renders at once, not after a frame in flight.
    pub fn render_now(&self) {
        self.0.frame_pending.set(false);
        self.0.render();
    }
    /// `redraw` that doesn't wait out a frame in flight: what's on screen is already wrong.
    pub fn redraw_now(&self) {
        if self.0.frame_pending.replace(false) {
            // a redraw waiting on that frame has no idle pass queued
            self.0.redraw_queued.set(false);
        }
        self.redraw();
    }
    pub fn set_keymode(&self, k: Keymode) {
        if let Role::Layer(l) = &*self.0.role.borrow() {
            l.set_keyboard_interactivity(k);
            // unmapped: a commit here would be an initial commit and map it; the remap's commit applies it
            if self.0.configured.get() {
                self.0.wl.commit();
            }
        }
    }
    /// Shows a shared image (wallpaper) cover-cropped to the surface, without copying it.
    pub fn set_image(&self, img: Rc<ShmImage>) {
        *self.0.image.borrow_mut() = Some(img);
        self.0.render();
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // the owning handle: unmap now even if a handler still holds the inner state
        self.0.destroy_role();
    }
}

impl Inner {
    /// An unconfigured surface with `role` and everything else at its default.
    pub(super) fn new(c: &Ctx, wl: wl_surface::WlSurface, role: Role, scale: u32, build: BuildFn) -> Inner {
        let frac = c.fractional.as_ref().map(|m| m.get_fractional_scale(&wl, &c.qh, wl.id()));
        Inner {
            frac,
            drawn: Cell::new(None),
            wl,
            role: RefCell::new(role),
            spec_anchor: Anchor::all(),
            content: None,
            dim: None,
            size: Cell::new((1, 1)),
            fixed: (0, 0),
            exclusive: 0,
            scale: Cell::new(scale),
            configured: Cell::new(false),
            buffers: RefCell::default(),
            ready: RefCell::default(),
            armed: Cell::new(None),
            frame_pending: Cell::new(false),
            redraw_queued: Cell::new(false),
            remapped: Cell::new(false),
            parked: Cell::new(false),
            input: true,
            stale: Cell::new(0),
            build,
            on_key: RefCell::default(),
            on_pointer: RefCell::default(),
            on_closed: RefCell::default(),
            after_render: RefCell::default(),
            committed: RefCell::default(),
            on_commit: RefCell::default(),
            held: Cell::new(false),
            image: RefCell::default(),
            img_viewport: RefCell::default(),
            dim_buffer: RefCell::default(),
            backdrop_key: Cell::new(None),
            gradient: None,
            damage: RefCell::default(),
            output: None,
            prebuilt: RefCell::default(),
            requested: Cell::new(None),
            track_pointer: Cell::new(false),
            solids: RefCell::default(),
            offset: Cell::new((0, 0)),
            slide: RefCell::default(),
            backdrop_buf: RefCell::default(),
        }
    }

    /// Lock-surface parts `Inner::new` leaves out.
    pub(super) fn with_lock(mut self, content: Content, gradient: Gradient, image: Option<Rc<ShmImage>>, output: wl_output::WlOutput) -> Inner {
        self.content = Some(content);
        self.gradient = Some(gradient);
        self.image = RefCell::new(image);
        self.output = Some(output);
        self
    }

    pub(super) fn is_lock(&self) -> bool {
        matches!(*self.role.borrow(), Role::Lock(_))
    }

    pub(super) fn configure(self: &Rc<Self>, w: u32, h: u32) {
        // queued in the batch an unmap ran in: for the old mapping, and rendering it would commit a
        // buffer to an unmapped layer surface (a protocol error)
        if self.stale.get() > 0 {
            return;
        }
        // sway re-sends unchanged configures to every layer when one maps: nothing to redraw
        let shown = self.configured.replace(true) && (!self.buffers.borrow().is_empty() || self.shows_image());
        let unchanged = w == 0 || h == 0 || self.size.get() == (w, h);
        if w > 0 && h > 0 {
            self.size.set((w, h));
        }
        if shown && unchanged {
            return;
        }
        self.render();
    }

    pub(super) fn destroy_role(&self) {
        // never strand work waiting on a frame this surface won't commit now
        for f in self.committed.take().into_iter().chain(self.on_commit.take()) {
            runtime::idle(f);
        }
        let role = std::mem::replace(&mut *self.role.borrow_mut(), Role::None);
        match role {
            Role::Layer(l) => l.destroy(),
            Role::Lock(l) => l.destroy(),
            Role::None => return,
        }
        if let Some(f) = &self.frac {
            f.destroy();
        }
        if let Some(c) = &self.content {
            c.draw.destroy();
            c.viewport.destroy();
            c.sub.destroy();
            c.wl.destroy();
        }
        if let Some(g) = &self.gradient {
            g.destroy();
        }
        for s in self.solids.take() {
            s.destroy();
        }
        if let Some(b) = self.dim_buffer.borrow_mut().take() {
            b.destroy();
        }
        if let Some(v) = self.img_viewport.borrow_mut().take() {
            v.destroy();
        }
        self.buffers.borrow_mut().clear();
        self.ready.borrow_mut().clear();
        // a handler may keep the inner state alive: the image goes now
        self.image.take();
        self.wl.destroy();
        SURFACES.with(|m| m.borrow_mut().remove(&self.wl.id()));
    }

    fn alive(&self) -> bool {
        !matches!(*self.role.borrow(), Role::None)
    }

    pub(super) fn queue_redraw(self: &Rc<Self>) {
        // state changed: a tree built before is stale
        self.prebuilt.take();
        if self.redraw_queued.replace(true) {
            return;
        }
        let s = self.clone();
        runtime::idle(move || {
            s.redraw_queued.set(false);
            s.render();
        });
    }

    /// An image surface (wallpaper): shown without buffers of its own.
    fn shows_image(&self) -> bool {
        self.content.is_none() && self.image.borrow().is_some()
    }

    /// Asks for the layer size the content's natural size gives its non-stretched axes (GTK layer
    /// windows do the same), from a fresh build kept for the render.
    fn apply_content_size(&self) {
        let node = (self.build)();
        if let Some(want) = self.content_size(&node) {
            self.request_size(want);
        }
        // a re-show's configure paints this tree instead of building another
        *self.prebuilt.borrow_mut() = Some(node);
    }

    /// The layer size `node` wants (0 on stretched axes); None when nothing is from content.
    fn content_size(&self, node: &Node) -> Option<(u32, u32)> {
        if !matches!(*self.role.borrow(), Role::Layer(_)) {
            return None;
        }
        let a = self.spec_anchor;
        let stretch_w = a.contains(Anchor::Left) && a.contains(Anchor::Right);
        let stretch_h = a.contains(Anchor::Top) && a.contains(Anchor::Bottom);
        if (stretch_w || self.fixed.0 > 0) && (stretch_h || self.fixed.1 > 0) {
            return None;
        }
        let step = snap_step(self.scale.get());
        let (_, nw) = node.measure_w();
        let nw = nw + node.style.margin.h();
        let w = if stretch_w {
            0
        } else if self.fixed.0 > 0 {
            self.fixed.0
        } else {
            snap_up(nw.ceil().max(1.0) as u32, step)
        };
        let width_for_h = if stretch_w { self.size.get().0 as f32 } else { w as f32 };
        let (_, nh) = node.measure_h(width_for_h - node.style.margin.h());
        let nh = nh + node.style.margin.v();
        let h = if stretch_h {
            0
        } else if self.fixed.1 > 0 {
            self.fixed.1
        } else {
            snap_up(nh.ceil().max(1.0) as u32, step)
        };
        Some((w, h))
    }

    fn request_size(&self, (w, h): (u32, u32)) {
        let Role::Layer(layer) = &*self.role.borrow() else { return };
        layer.set_size(w, h);
        if self.exclusive > 0 {
            let a = self.spec_anchor;
            let zone = if a.contains(Anchor::Left) ^ a.contains(Anchor::Right) { w } else { h };
            layer.set_exclusive_zone(zone as i32);
        }
        let (old_w, old_h) = self.size.get();
        self.size.set((if w == 0 { old_w } else { w }, if h == 0 { old_h } else { h }));
        self.requested.set(Some((w, h)));
    }

    pub(super) fn render(self: &Rc<Self>) {
        if self.parked.get() {
            return;
        }
        if !self.alive() || !self.configured.get() || self.held.get() {
            return;
        }
        if self.frame_pending.get() {
            // a frame is in flight; the frame callback re-renders
            self.redraw_queued.set(true);
            return;
        }
        if let Some(key) = self.armed.take()
            && self.commit_ready(key)
        {
            return;
        }
        if self.content.is_none()
            && let Some(img) = self.image.borrow().clone()
        {
            self.attach_image(&img);
            return;
        }
        let before = self.size.get();
        // one build per render: the same tree sizes the layer and gets painted
        let mut node = self.prebuilt.take().unwrap_or_else(|| (self.build)());
        // asked once per change: a compositor that configures another size gets painted at that
        // size rather than asked again forever
        if let Some(want) = self.content_size(&node)
            && self.requested.get() != Some(want)
        {
            self.request_size(want);
            if self.size.get() != before {
                // wait for the configure with the new size (which then always renders)
                self.configured.set(false);
                self.wl.commit();
                return;
            }
        }
        let (w, h) = self.size.get();
        let scale = self.scale.get().max(1);
        node.allocate(0.0, 0.0, w as f32, h as f32);

        // main-surface state (backdrop, subsurface position) that needs a commit even with no new frame
        let mut parent_changed = false;
        let (target, ox, oy, bw, bh) = if let Some(c) = &self.content {
            // backdrop on the main surface, content in a subsurface clipped to what it paints
            parent_changed = self.attach_backdrop(c, w, h);
            if let Some(g) = &self.gradient {
                g.update(w, h, scale);
            }
            let (x, y, bw, bh) = content_box(&node, (w, h), scale);
            (c.wl.clone(), x, y, bw, bh)
        } else {
            (self.wl.clone(), 0.0, 0.0, w, h)
        };

        // the buffer at the exact (possibly fractional) scale, mapped back onto the logical size by
        // the viewport: never rendered at the next integer scale and downsampled by the compositor
        let Some((pw, ph, ts)) = content_transform((ox, oy, bw, bh), scale) else { return };
        // content placement (subsurface position, viewport crop): its own state goes up with the
        // content's commit below, or alone if no frame does
        let mut content_changed = false;
        if let Some(c) = &self.content {
            c.rect.set((ox as i32, oy as i32, bw, bh));
            c.px.set((pw, ph));
            if self.place_content(c) {
                parent_changed = true;
                content_changed = true;
            }
        }
        let mut items = Items::default();
        node.paint_items(ts, &mut items);
        let plan = self.damage.borrow().plan(&items, (pw, ph), ts.sx);
        let changed = plan.as_ref().map(Plan::changed);
        if let Some(cb) = self.after_render.borrow().clone() {
            cb(&node);
        }
        // cleared only once a frame goes up: a failed render must still re-attach next time
        let remapped = self.remapped.get();
        let changed = match changed {
            // shown again unchanged: the kept frame goes straight back up, nothing repainted
            Some(r) if r.is_empty() && remapped => Some(r),
            // nothing to show
            Some(r) if r.is_empty() => {
                if content_changed {
                    target.commit();
                }
                if parent_changed {
                    self.wl.commit();
                }
                return;
            }
            c => c,
        };
        let mut damage = self.damage.borrow_mut();
        let number = damage.frame + 1;
        let Some(buf) = self.take_buffer(pw, ph, number) else { return };
        self.remapped.set(false);
        // ABGR8888 is tiny-skia's premultiplied RGBA byte order: paint straight into the shm buffer
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.0, buf.1) };
        // the buffer holds frame buf.3: brought up to the last frame (copied from the buffer holding
        // that, else repainted), scrolled regions moved, then what changed painted
        let newest = self.buffers.borrow().iter().find(|b| b.frame.get() == damage.frame && b.size == (pw, ph) && b.ptr != buf.0).map(|b| (b.ptr, b.len));
        // a different mapping, only read: the compositor may still be reading it too
        let newest = newest.map(|(ptr, len)| unsafe { std::slice::from_raw_parts(ptr as *const u8, len) });
        let repaint = plan.and_then(|plan| prepare(plan, &damage, buf.3, newest, dst, pw));
        // painting nearly all of it piecewise costs more (and a scratch that big) than painting it all
        let area = |r: &Vec<PxRect>| r.iter().map(|&(_, _, w, h)| w as u64 * h as u64).sum::<u64>();
        let repaint = repaint.filter(|r| area(r) * 10 <= pw as u64 * ph as u64 * 9);
        match &repaint {
            None => {
                let Some(mut pm) = PixmapMut::from_bytes(dst, pw, ph) else {
                    // never attached: drop it rather than leave it busy with a frame it doesn't hold
                    self.buffers.borrow_mut().retain(|b| b.wl != buf.2);
                    self.remapped.set(remapped);
                    return;
                };
                // a new buffer's memfd pages read as zeros: clearing would only fault them all in
                if buf.3 != 0 {
                    pm.fill(Color::TRANSPARENT);
                }
                node.paint(&mut pm, ts);
            }
            Some(rects) => {
                let mut scratch = SCRATCH.take();
                for &(x, y, w, h) in rects {
                    let row = (w * 4) as usize;
                    scratch.clear();
                    scratch.resize(row * h as usize, 0);
                    let Some(mut layer) = PixmapMut::from_bytes(&mut scratch, w, h) else { continue };
                    node.paint(&mut layer, ts.post_translate(-(x as f32), -(y as f32)));
                    for (i, src) in scratch.chunks_exact(row).enumerate() {
                        let at = ((y as usize + i) * pw as usize + x as usize) * 4;
                        dst[at..at + row].copy_from_slice(src);
                    }
                }
                if scratch.capacity() > 1 << 20 {
                    scratch = Vec::new();
                }
                SCRATCH.set(scratch);
            }
        }
        if self.content.is_none() && self.drawn.replace(Some((bw, bh))) != Some((bw, bh)) {
            let v = self.main_viewport();
            v.set_source(-1.0, -1.0, -1.0, -1.0);
            v.set_destination(bw as i32, bh as i32);
        }
        target.attach(Some(&buf.2), 0, 0);
        match &changed {
            Some(rects) if !remapped => rects.iter().for_each(|&(x, y, w, h)| target.damage_buffer(x as i32, y as i32, w as i32, h as i32)),
            _ => target.damage_buffer(0, 0, pw as i32, ph as i32),
        }
        damage.commit(number, items, (pw, ph), changed);
        drop(damage);
        self.request_frame(&target);
        target.commit();
        if target != self.wl {
            self.wl.commit();
        }
        self.run_committed();
    }

    fn fits(&self, r: &Ready) -> bool {
        self.configured.get() && r.size == self.size.get() && r.scale == self.scale.get().max(1)
    }

    fn prepare(&self, key: u64) {
        if !self.alive() || !self.configured.get() || self.content.is_none() {
            return;
        }
        let mut node = (self.build)();
        // it would resize the layer: left to the render
        if self.content_size(&node).is_some_and(|want| self.requested.get() != Some(want)) {
            return;
        }
        let (size, scale) = (self.size.get(), self.scale.get().max(1));
        node.allocate(0.0, 0.0, size.0 as f32, size.1 as f32);
        let (x, y, bw, bh) = content_box(&node, size, scale);
        let Some((pw, ph, ts)) = content_transform((x, y, bw, bh), scale) else { return };
        let Some(buf) = new_buffer(pw, ph) else { return };
        let mut items = Items::default();
        node.paint_items(ts, &mut items);
        // not shared with the compositor until attached
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.ptr, buf.len) };
        let Some(mut pm) = PixmapMut::from_bytes(dst, pw, ph) else { return };
        node.paint(&mut pm, ts);
        let mut ready = self.ready.borrow_mut();
        ready.retain(|r| r.key != key);
        ready.push(Ready { key, size, scale, rect: (x as i32, y as i32, bw, bh), items, buf });
    }

    /// Puts a prepared frame up; false when there is none for the surface as it is now.
    fn commit_ready(self: &Rc<Self>, key: u64) -> bool {
        let Some(c) = &self.content else { return false };
        let found = self.ready.borrow().iter().position(|r| r.key == key && self.fits(r));
        let Some(i) = found else { return false };
        let Ready { size: (w, h), rect, items, buf, .. } = self.ready.borrow_mut().swap_remove(i);
        self.attach_backdrop(c, w, h);
        c.rect.set(rect);
        c.px.set(buf.size);
        self.place_content(c);
        let mut damage = self.damage.borrow_mut();
        let number = damage.frame + 1;
        buf.busy.store(true, Relaxed);
        buf.frame.set(number);
        c.wl.attach(Some(&buf.wl), 0, 0);
        c.wl.damage_buffer(0, 0, buf.size.0 as i32, buf.size.1 as i32);
        damage.commit(number, items, buf.size, None);
        drop(damage);
        let mut bufs = self.buffers.borrow_mut();
        // each prepared frame brings a buffer: the ones done with go
        bufs.retain(|b| b.busy.load(Relaxed));
        bufs.push(buf);
        drop(bufs);
        self.remapped.set(false);
        self.request_frame(&c.wl);
        c.wl.commit();
        self.wl.commit();
        self.run_committed();
        true
    }

    /// What waited on the frame just committed.
    fn run_committed(&self) {
        for f in self.on_commit.take() {
            f();
        }
        for f in self.committed.take() {
            runtime::after_flush(f);
        }
    }

    /// Places the content subsurface at its rect moved by the offset, cropped (viewport source) to
    /// the surface so a slide never shows past it (onto a neighboring output). True when anything
    /// changed: the content's state goes up with its commit, the position with the main surface's.
    fn place_content(&self, c: &Content) -> bool {
        let (vx0, vy0, vw, vh, src) = placement(c.rect.get(), c.px.get(), self.offset.get(), self.size.get());
        let key = ((vx0, vy0), (vw, vh), src.map(|v| v.map(f64::to_bits)));
        let old = c.placed.replace(Some(key));
        if old == Some(key) {
            return false;
        }
        if old.is_none_or(|o| o.0 != key.0) {
            c.sub.set_position(vx0, vy0);
        }
        match src {
            Some([sx, sy, sw, sh]) => c.draw.set_source(sx, sy, sw, sh),
            None => c.draw.set_source(-1.0, -1.0, -1.0, -1.0),
        }
        c.draw.set_destination(vw, vh);
        true
    }

    /// Whether offset `o` leaves any of the content inside the surface.
    fn offset_visible(&self, (dx, dy): (i32, i32)) -> bool {
        let Some(c) = &self.content else { return false };
        let (x, y, bw, bh) = c.rect.get();
        let (w, h) = self.size.get();
        let (x0, y0) = (x + dx, y + dy);
        x0 < w as i32 && y0 < h as i32 && x0 + bw as i32 > 0 && y0 + bh as i32 > 0
    }

    /// Hidden (unmapped or parked): no frame or slide in flight, the offset back to rest, and only
    /// the newest buffer kept (busy ones until the compositor lets go), with its damage state.
    fn stop_drawing(&self) {
        self.frame_pending.set(false);
        self.redraw_queued.set(false);
        self.end_slide();
        self.offset.set((0, 0));
        let newest = self.damage.borrow().frame;
        self.buffers.borrow_mut().retain(|b| b.frame.get() == newest || b.busy.load(Relaxed));
    }

    fn end_slide(&self) {
        if self.slide.take().is_some()
            && let Some(c) = &self.content
        {
            c.sub.set_desync();
        }
    }

    /// One slide frame: the step's offset applied, and the next frame asked for.
    fn step_slide(self: &Rc<Self>) {
        let Some((step, done)) = self.slide.borrow().clone() else { return };
        // the step may hide the window
        let next = step();
        if !self.alive() || !self.configured.get() || self.slide.borrow().is_none() {
            return;
        }
        let Some(o) = next else { return self.end_slide() };
        if !self.offset_visible(o) {
            self.end_slide();
            return done();
        }
        self.offset.set(o);
        let moved = self.content.as_ref().is_some_and(|c| self.place_content(c));
        if moved {
            if let Some(c) = &self.content {
                c.wl.commit();
            }
        } else if let Some(b) = self.backdrop_buf.borrow().as_ref() {
            // nothing moved this frame (eased steps under a pixel): a 1px no-op damage on the
            // backdrop still brings the next frame callback
            self.wl.attach(Some(b), 0, 0);
            self.wl.damage_buffer(0, 0, 1, 1);
        }
        if !self.frame_pending.get() {
            self.request_frame(&self.wl.clone());
        }
        self.wl.commit();
    }

    /// Main surface under the content subsurface: the image cover-cropped if set, else the dim color,
    /// both stretched by the viewport (no full-size buffer of our own).
    /// True when it changed anything (the main surface then needs a commit).
    fn attach_backdrop(&self, c: &Content, w: u32, h: u32) -> bool {
        let img = self.image.borrow().clone();
        let key = (img.as_ref().map_or(0, |i| i.id), w, h);
        if self.backdrop_key.replace(Some(key)) == Some(key) {
            return false;
        }
        let v = &c.viewport;
        v.set_destination(w as i32, h as i32);
        match img {
            Some(img) => {
                let (sx, sy, sw, sh) = crate::ui::image::cover(img.width as f32, img.height as f32, w as f32, h as f32);
                v.set_source(sx as f64, sy as f64, sw as f64, sh as f64);
                self.wl.attach(Some(&img.buffer), 0, 0);
                *self.backdrop_buf.borrow_mut() = Some(img.buffer.clone());
            }
            None => {
                let [r, g, b, a] = self.dim.unwrap_or([0.0, 0.0, 0.0, 1.0]);
                let conv = |v: f32| (v * a * u32::MAX as f32) as u32;
                // created once and kept: a buffer destroyed before the commit would unmap the dim
                let mut dim = self.dim_buffer.borrow_mut();
                if dim.is_none() {
                    *dim = Some(ctx(|c| c.single_pixel.create_u32_rgba_buffer(conv(r), conv(g), conv(b), (a * u32::MAX as f32) as u32, &c.qh, ())));
                }
                v.set_source(-1.0, -1.0, -1.0, -1.0);
                self.wl.attach(dim.as_ref(), 0, 0);
                self.backdrop_buf.borrow_mut().clone_from(&dim);
            }
        }
        self.wl.damage(0, 0, i32::MAX, i32::MAX);
        true
    }

    fn request_frame(self: &Rc<Self>, target: &wl_surface::WlSurface) {
        self.frame_pending.set(true);
        ctx(|c| target.frame(&c.qh, self.wl.id()));
    }

    /// A free buffer for frame `number`, and the frame it held (0: none). The newest is reused first.
    fn take_buffer(&self, w: u32, h: u32, number: u64) -> Option<(*mut u8, usize, wl_buffer::WlBuffer, u64)> {
        let mut bufs = self.buffers.borrow_mut();
        bufs.retain(|b| b.size == (w, h) || b.busy.load(Relaxed));
        if let Some(b) = bufs.iter().filter(|b| !b.busy.load(Relaxed) && b.size == (w, h)).max_by_key(|b| b.frame.get()) {
            b.busy.store(true, Relaxed);
            return Some((b.ptr, b.len, b.wl.clone(), b.frame.replace(number)));
        }
        let b = new_buffer(w, h)?;
        b.busy.store(true, Relaxed);
        b.frame.set(number);
        let out = (b.ptr, b.len, b.wl.clone(), 0);
        bufs.push(b);
        Some(out)
    }

    /// The main surface's viewport (a shown image's crop, or the drawn buffer's size).
    fn main_viewport(&self) -> wp_viewport::WpViewport {
        self.img_viewport.borrow_mut().get_or_insert_with(|| ctx(|c| c.viewporter.get_viewport(&self.wl, &c.qh, ()))).clone()
    }

    fn attach_image(self: &Rc<Self>, img: &ShmImage) {
        let (w, h) = self.size.get();
        self.drawn.set(None);
        let v = self.main_viewport();
        let (sx, sy, sw, sh) = crate::ui::image::cover(img.width as f32, img.height as f32, w as f32, h as f32);
        v.set_source(sx as f64, sy as f64, sw as f64, sh as f64);
        v.set_destination(w as i32, h as i32);
        self.wl.attach(Some(&img.buffer), 0, 0);
        self.wl.damage_buffer(0, 0, img.width as i32, img.height as i32);
        self.wl.commit();
        self.run_committed();
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ObjectId> for Wl {
    fn event(_: &mut Self, l: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ev: zwlr_layer_surface_v1::Event, id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let Some(s) = surface(id) else { return };
        let id = id.clone();
        match ev {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                if s.stale.get() > 0 {
                    return; // sent before an unmap: its serial is void now, acking it is a protocol error
                }
                l.ack_configure(serial);
                push(Ev::Configure(id, width, height));
            }
            zwlr_layer_surface_v1::Event::Closed => push(Ev::Closed(id)),
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Wl {
    fn event(_: &mut Self, s: &wl_surface::WlSurface, ev: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        // the fractional scale, when the compositor has it, is exact: this one is it rounded up
        if let wl_surface::Event::PreferredBufferScale { factor } = ev
            && factor > 0
            && ctx(|c| c.fractional.is_none())
        {
            push(Ev::PreferredScale(s.id(), factor as u32 * SCALE_ONE));
        }
    }
}

/// The surface an unmap's sync belongs to.
pub struct Unmapped(ObjectId);

impl Dispatch<wl_callback::WlCallback, Unmapped> for Wl {
    fn event(_: &mut Self, _: &wl_callback::WlCallback, ev: wl_callback::Event, u: &Unmapped, _: &Connection, _: &QueueHandle<Self>) {
        if let (wl_callback::Event::Done { .. }, Some(s)) = (ev, surface(&u.0)) {
            s.stale.set(s.stale.get().saturating_sub(1));
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ObjectId> for Wl {
    fn event(_: &mut Self, _: &wl_callback::WlCallback, ev: wl_callback::Event, id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        if let (wl_callback::Event::Done { .. }, Some(s)) = (ev, surface(id)) {
            s.frame_pending.set(false);
            let queued = s.redraw_queued.replace(false);
            let sliding = s.slide.borrow().is_some();
            if queued || sliding {
                runtime::idle(move || {
                    if queued {
                        s.render();
                    }
                    // after the render: its commit carries the step's position too
                    if sliding {
                        s.step_slide();
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::node::{Node, Sides, Style, shadow};

    fn tree(sel: usize, center: Option<usize>, text: &str) -> Node {
        let rows = (0..12)
            .map(|i| {
                let mut s = Style { padding: Sides::all(8.0), margin: Sides::trbl(0.0, 0.0, 8.0, 0.0), ..Default::default() };
                s.background = Some(Color::from_rgba8(40, 40, 60, 255));
                s.box_shadow = Some(shadow(0.0, 2.0, 6.0, Color::from_rgba8(0, 0, 0, 120)));
                if i == sel {
                    s.translate_y = -2.0;
                    s.outline = Some((2.0, 1.0, Color::from_rgba8(100, 150, 255, 255)));
                }
                Node::vbox(s, 0.0, vec![Node::label(Style::default(), format!("row {i} {text}"))])
            })
            .collect();
        let list = Node::vbox(Style::default(), 0.0, rows);
        let sc = Node::scroll(Style::default(), 300.0, center, list);
        Node::vbox(
            Style { padding: Sides::all(16.0), background: Some(Color::from_rgba8(20, 20, 30, 230)), ..Default::default() },
            0.0,
            vec![Node::label(Style::default(), "header"), sc],
        )
    }

    fn full(n: &mut Node, ts: Transform, w: u32, h: u32) -> tiny_skia::Pixmap {
        n.allocate(0.0, 0.0, w as f32 / 2.0, h as f32 / 2.0);
        let mut p = tiny_skia::Pixmap::new(w, h).unwrap();
        n.paint(&mut p.as_mut(), ts);
        p
    }

    #[test]
    fn partial_repaint_matches_full() {
        let (w, h) = (500, 800);
        let ts = Transform::from_scale(2.0, 2.0);
        // selection moves, scrolls (centered, then clamped at the ends), text changes
        let frames = [
            (0, None, "a"),
            (1, None, "a"),
            (1, None, "b"),
            (5, Some(5), "b"),
            (5, Some(5), "b"),
            (2, Some(5), "c"),
            (6, Some(6), "c"),
            (7, Some(7), "c"),
            (8, Some(8), "c"),
            (11, Some(11), "c"),
            (4, Some(4), "c"),
            (3, Some(3), "d"),
            (0, Some(0), "d"),
        ];
        let mut damage = Damage::default();
        // double buffered like the surface: each frame paints the buffer not shown
        let mut bufs: [(tiny_skia::Pixmap, u64); 2] = std::array::from_fn(|_| (tiny_skia::Pixmap::new(w, h).unwrap(), 0));
        let mut shifted = 0;
        for (n, &(sel, center, text)) in frames.iter().enumerate() {
            let mut node = tree(sel, center, text);
            let want = full(&mut node, ts, w, h);
            let mut items = Items::default();
            node.paint_items(ts, &mut items);
            let plan = damage.plan(&items, (w, h), 2.0);
            let changed = plan.as_ref().map(Plan::changed);
            if n == 4 {
                assert_eq!(changed.as_deref(), Some(&[][..]), "unchanged frame has no damage");
            }
            shifted += plan.as_ref().map_or(0, |p| p.shifts.len());
            let [a, b] = &mut bufs;
            let ((got, held), newest) = if n % 2 == 0 { (a, &*b) } else { (b, &*a) };
            let newest = (newest.1 == damage.frame).then(|| newest.0.data());
            let repaint = plan.and_then(|p| prepare(p, &damage, *held, newest, got.data_mut(), w));
            match &repaint {
                None => *got = want.clone(),
                Some(rects) => {
                    for &(x, y, rw, rh) in rects {
                        let mut layer = tiny_skia::Pixmap::new(rw, rh).unwrap();
                        node.paint(&mut layer.as_mut(), ts.post_translate(-(x as f32), -(y as f32)));
                        let row = (rw * 4) as usize;
                        for (i, src) in layer.data().chunks_exact(row).enumerate() {
                            let at = ((y as usize + i) * w as usize + x as usize) * 4;
                            got.data_mut()[at..at + row].copy_from_slice(src);
                        }
                    }
                }
            }
            if let Some(i) = got.data().iter().zip(want.data()).position(|(a, b)| a != b) {
                panic!(
                    "frame {n} differs at px {} ({}, {}) got {:?} want {:?} (repaint {repaint:?})",
                    i / 4,
                    (i / 4) % w as usize,
                    (i / 4) / w as usize,
                    &got.data()[i / 4 * 4..i / 4 * 4 + 4],
                    &want.data()[i / 4 * 4..i / 4 * 4 + 4]
                );
            }
            *held = n as u64 + 1;
            damage.commit(n as u64 + 1, items, (w, h), changed);
        }
        assert!(shifted >= 4, "scrolling moves pixels ({shifted} shifts)");
    }

    #[test]
    fn slides_stay_inside_surface_and_buffer() {
        // the OSD at 1.5: 478x63 content at (4, 5) in a 486x73 surface, sliding down out of it
        let (rect, px, size) = ((4, 5, 478, 63), (717, 95), (486, 73));
        assert_eq!(placement(rect, px, (0, 0), size), (4, 5, 478, 63, None), "unmoved: the whole buffer");
        for dy in 0..=80 {
            let (x, y, w, h, src) = placement(rect, px, (0, dy), size);
            assert!(x >= 0 && y >= 0 && x + w <= 486 && y + h <= 73, "dy {dy}: shown past the surface");
            if let Some([sx, sy, sw, sh]) = src {
                assert!(sx >= 0.0 && sy >= 0.0 && sx + sw <= 717.0 && sy + sh <= 95.0, "dy {dy}: crop past the buffer");
                // the crop keeps the content's scale: no stretching while it slides
                assert!((sh / h as f64 - 95.0 / 63.0).abs() < 0.02 || h == 1, "dy {dy}: stretched");
            }
        }
        // workspaces sliding left: the crop starts where the surface edge cuts it
        let (x, _, w, _, src) = placement((0, 0, 40, 300), (60, 450), (-10, 0), (40, 300));
        assert_eq!((x, w), (0, 30));
        assert_eq!(src.map(|s| s[0]), Some(15.0));
    }

    #[test]
    fn scroll_centers_row_within_content() {
        let row_top = |center: usize, row: usize| {
            let rows = (0..10).map(|_| Node::vbox(Style { min_height: 50.0, ..Default::default() }, 0.0, vec![])).collect();
            let mut n = Node::scroll(Style::default(), 200.0, Some(center), Node::vbox(Style::default(), 0.0, rows));
            n.allocate(0.0, 0.0, 100.0, 200.0);
            n.children[0].children[row].rect.top()
        };
        assert_eq!(row_top(0, 0), 0.0, "first row: pinned to the top");
        assert_eq!(row_top(5, 5), 75.0, "middle row: centered");
        assert_eq!(row_top(9, 9), 150.0, "last row: pinned to the bottom, fully visible");
    }
}
