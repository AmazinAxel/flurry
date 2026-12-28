// Widget tree with GTK's box model: margin > border > padding > content, min sizes on the content box,
// halign/valign/expand, boxes with spacing, overlays. Windows rebuild their tree from state on change,
// then lay it out and paint it.

use std::cell::Cell;
use std::rc::Rc;

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Rect, Transform};

use super::icons;
use super::image::blur;
use super::text::{self, Font, Layout, Wrap};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sides {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Sides {
    pub const fn all(v: f32) -> Self {
        Self { top: v, right: v, bottom: v, left: v }
    }
    pub const fn vh(v: f32, h: f32) -> Self {
        Self { top: v, right: h, bottom: v, left: h }
    }
    pub const fn trbl(top: f32, right: f32, bottom: f32, left: f32) -> Self {
        Self { top, right, bottom, left }
    }
    pub fn h(&self) -> f32 {
        self.left + self.right
    }
    pub fn v(&self) -> f32 {
        self.top + self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shadow {
    pub x: f32,
    pub y: f32,
    pub blur: f32,
    pub color: Color,
    /// `color`'s alpha over the color the glyph is drawn in
    pub own_color: bool,
}

impl Shadow {
    pub(crate) fn over(&self, drawn: Color) -> Shadow {
        // `alpha` already multiplies in the drawn color's own alpha
        Shadow { color: if self.own_color { alpha(drawn, self.color.alpha()) } else { self.color }, ..*self }
    }
}

pub fn shadow(x: f32, y: f32, blur: f32, color: Color) -> Shadow {
    Shadow { x, y, blur, color, own_color: false }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Align {
    #[default]
    Fill,
    Start,
    Center,
    End,
}

#[derive(Clone, Debug)]
pub struct Style {
    pub margin: Sides,
    pub padding: Sides,
    pub border: Sides,
    /// top, right, bottom, left
    pub border_color: [Color; 4],
    pub background: Option<Color>,
    pub color: Color,
    pub font: Font,
    pub min_width: f32,
    /// caps the content width (not CSS; GTK has no max-width)
    pub max_width: Option<f32>,
    pub min_height: f32,
    pub opacity: f32,
    pub box_shadow: Option<Shadow>,
    pub outline: Option<(f32, f32, Color)>, // width, offset, color
    pub text_shadow: Option<Shadow>,
    pub icon_shadow: Option<Shadow>,
    pub translate_y: f32,
    /// CSS line-height in px (Pango absolute line height, extra space split above/below)
    pub line_height: Option<f32>,
}

pub const TRANSPARENT: Color = Color::TRANSPARENT;

impl Default for Style {
    fn default() -> Self {
        Self {
            margin: Sides::default(),
            padding: Sides::default(),
            border: Sides::default(),
            border_color: [TRANSPARENT; 4],
            background: None,
            color: Color::WHITE,
            font: Font { family: crate::lib::style::SORA, weight: 400, size: 16.0 },
            min_width: 0.0,
            max_width: None,
            min_height: 0.0,
            opacity: 1.0,
            box_shadow: None,
            outline: None,
            text_shadow: None,
            icon_shadow: None,
            translate_y: 0.0,
            line_height: None,
        }
    }
}

impl Style {
    /// Inheritable properties only (color, font, shadows), the way GTK cascades them to children.
    pub fn inherit(&self) -> Style {
        Style {
            color: self.color,
            font: self.font.clone(),
            text_shadow: self.text_shadow,
            icon_shadow: self.icon_shadow,
            line_height: self.line_height,
            ..Style::default()
        }
    }
    pub fn border(mut self, w: Sides, c: Color) -> Self {
        self.border = w;
        self.border_color = [c; 4];
        self
    }
}

pub struct LabelSpec {
    pub text: String,
    pub xalign: f32,
    pub wrap: bool,
    /// Pango ellipsize END
    pub ellipsize: bool,
    pub max_width_chars: Option<f32>,
    /// line-height multiplier from markup (`<span line_height>`), applied to all lines but the first
    pub line_height: Option<f32>,
    /// wrapped text past this many lines is cut, the last line ellipsized
    pub max_lines: Option<usize>,
}

pub enum Kind {
    Box {
        vertical: bool,
        spacing: f32,
    },
    /// First child is the main child, the rest are overlays positioned by their own align
    Overlay,
    Label(LabelSpec),
    Icon {
        name: &'static str,
        size: f32,
    },
    /// Pre-rendered pixmap (thumbnails), drawn scaled into the content box
    /// `density`: pixmap pixels per logical pixel of its natural size (pre-scaled thumbnails)
    Picture {
        pixmap: Img,
        density: f32,
    },
    /// Image covering the content box, blurred and tinted; no size of its own
    Backdrop {
        pixmap: Img,
        look: Look,
    },
    /// Arbitrary paint into the content box, with a fixed natural size
    /// `key` identifies what `paint` draws (None: repainted every frame)
    Custom {
        width: f32,
        height: f32,
        key: Option<u64>,
        paint: Rc<dyn Fn(&mut PixmapMut, Rect, Transform)>,
    },
    /// Clips its child to `max_height`, keeping the child's `center`th child centered in the view
    /// as far as the content's ends allow
    /// `offset`: how far layout moved the child (logical px, filled in by layout)
    Scroll {
        max_height: f32,
        center: Option<usize>,
        offset: f32,
    },
}

/// One node's own paint, for damage tracking.
#[derive(Clone, Copy)]
pub struct Item {
    /// device rect painted (clipped by its scrolls)
    pub rect: Rect,
    /// the same unclipped
    pub full: Rect,
    /// how it paints; inside a scroll, independent of how far that scrolled
    pub hash: u64,
    /// enclosing outermost scroll, 1-based index into `Items::scrolls` (0: none)
    pub scroll: u32,
    /// see `flat_rows`
    pub flat: Option<(f32, f32)>,
}

/// An outermost scroll as painted: device clip, offset and horizontal extent of its content.
#[derive(Clone, Copy)]
pub struct ScrollItem {
    pub clip: Rect,
    pub offset: f32,
    pub left: f32,
    pub right: f32,
    /// holds another scroll (never shifted)
    pub nested: bool,
}

#[derive(Default)]
pub struct Items {
    pub list: Vec<Item>,
    pub scrolls: Vec<ScrollItem>,
}

pub struct Node {
    pub kind: Kind,
    pub style: Style,
    pub halign: Align,
    pub valign: Align,
    pub hexpand: bool,
    pub vexpand: bool,
    pub width_request: f32,
    pub height_request: f32,
    pub visible: bool,
    pub children: Vec<Node>,
    /// Focus/scroll target name
    pub id: Option<String>,
    pub focusable: bool,
    /// GtkBox homogeneous: every visible child gets the same main-axis size
    pub homogeneous: bool,
    // filled in by layout
    pub rect: Rect,
    /// measure_w, and the last measure_h by width: a tree is immutable once built, and every level of
    /// layout re-measures its subtree
    measured_w: Cell<Option<(f32, f32)>>,
    measured_h: Cell<Option<(u32, (f32, f32))>>,
    expands: Cell<Option<(bool, bool)>>,
    /// painted_bounds once laid out (outer None: not computed since the last allocate)
    bounds: Cell<Option<Option<Rect>>>,
}

impl Node {
    pub fn new(kind: Kind, style: Style) -> Self {
        Self {
            kind,
            style,
            halign: Align::Fill,
            valign: Align::Fill,
            hexpand: false,
            vexpand: false,
            width_request: 0.0,
            height_request: 0.0,
            visible: true,
            children: vec![],
            id: None,
            focusable: false,
            homogeneous: false,
            rect: Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap(),
            measured_w: Cell::new(None),
            measured_h: Cell::new(None),
            expands: Cell::new(None),
            bounds: Cell::new(None),
        }
    }
    pub fn vbox(style: Style, spacing: f32, children: Vec<Node>) -> Self {
        Self { children, ..Self::new(Kind::Box { vertical: true, spacing }, style) }
    }
    pub fn hbox(style: Style, spacing: f32, children: Vec<Node>) -> Self {
        Self { children, ..Self::new(Kind::Box { vertical: false, spacing }, style) }
    }
    pub fn scroll(style: Style, max_height: f32, center: Option<usize>, child: Node) -> Self {
        Self { children: vec![child], ..Self::new(Kind::Scroll { max_height, center, offset: 0.0 }, style) }
    }
    pub fn overlay(style: Style, children: Vec<Node>) -> Self {
        Self { children, ..Self::new(Kind::Overlay, style) }
    }
    /// `content` with `bar` over its bottom edge, inside `style`'s border, so the box keeps its size.
    pub fn bottom_bar(style: Style, content: Node, bar: Node) -> Self {
        Self::overlay(style, vec![content, bar.align(Align::Fill, Align::End)])
    }
    pub fn label(style: Style, text: impl Into<String>) -> Self {
        let spec = LabelSpec { text: text.into(), xalign: 0.5, wrap: false, ellipsize: false, max_width_chars: None, line_height: None, max_lines: None };
        Self::new(Kind::Label(spec), style)
    }
    pub fn icon(style: Style, name: &'static str, size: f32) -> Self {
        Self::new(Kind::Icon { name, size }, style)
    }
    pub fn align(mut self, h: Align, v: Align) -> Self {
        self.halign = h;
        self.valign = v;
        self
    }
    pub fn expand(mut self, h: bool, v: bool) -> Self {
        self.hexpand = h;
        self.vexpand = v;
        self
    }
    pub fn size(mut self, w: f32, h: f32) -> Self {
        self.width_request = w;
        self.height_request = h;
        self
    }
    pub fn show(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
    pub fn xalign(mut self, x: f32) -> Self {
        if let Kind::Label(l) = &mut self.kind {
            l.xalign = x;
        }
        self
    }
    pub fn wrap(mut self, max_chars: f32) -> Self {
        if let Kind::Label(l) = &mut self.kind {
            l.wrap = true;
            l.max_width_chars = Some(max_chars);
        }
        self
    }
    pub fn ellipsize(mut self) -> Self {
        if let Kind::Label(l) = &mut self.kind {
            l.ellipsize = true;
            l.max_width_chars = Some(1.0);
        }
        self
    }
    /// A wrapping label shows at most `n` lines, the last one ellipsized when text is cut.
    pub fn max_lines(mut self, n: usize) -> Self {
        if let Kind::Label(l) = &mut self.kind {
            l.max_lines = Some(n);
        }
        self
    }
    /// Ellipsize END without max-width-chars: natural width is the full text.
    pub fn ellipsize_natural(mut self) -> Self {
        if let Kind::Label(l) = &mut self.kind {
            l.ellipsize = true;
        }
        self
    }
    /// Makes this node a focus target named `id`.
    pub fn focusable(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self.focusable = true;
        self
    }

    /// (hexpand, vexpand), propagated up from visible children like GTK's computed expand.
    fn compute_expand(&self) -> (bool, bool) {
        if let Some(e) = self.expands.get() {
            return e;
        }
        let e = self.children.iter().filter(|c| c.visible).fold((self.hexpand, self.vexpand), |(h, v), c| {
            let (ch, cv) = c.compute_expand();
            (h || ch, v || cv)
        });
        self.expands.set(Some(e));
        e
    }

    fn frame_h(&self) -> f32 {
        self.style.padding.h() + self.style.border.h()
    }
    fn frame_v(&self) -> f32 {
        self.style.padding.v() + self.style.border.v()
    }

    /// Children an overlay is sized by: the main one, and overlaid ones except backdrops.
    fn overlay_sized(&self) -> impl Iterator<Item = &Node> {
        self.children.iter().enumerate().filter(|(i, c)| c.visible && (*i == 0 || !matches!(c.kind, Kind::Backdrop { .. }))).map(|(_, c)| c)
    }

    /// (minimum, natural) border-box width.
    pub fn measure_w(&self) -> (f32, f32) {
        if let Some(m) = self.measured_w.get() {
            return m;
        }
        let m = self.measure_w_uncached();
        self.measured_w.set(Some(m));
        m
    }

    fn measure_w_uncached(&self) -> (f32, f32) {
        let (min, nat) = match &self.kind {
            Kind::Box { vertical, spacing } => {
                let kids = self.children.iter().filter(|c| c.visible).map(|c| c.outer_w());
                if *vertical {
                    kids.fold((0.0f32, 0.0f32), |a, b| (a.0.max(b.0), a.1.max(b.1)))
                } else {
                    let n = self.children.iter().filter(|c| c.visible).count();
                    let gaps = spacing * n.saturating_sub(1) as f32;
                    let (a, b) = if self.homogeneous {
                        // every child gets the largest one's size
                        let (a, b) = kids.fold((0.0f32, 0.0f32), |a, b| (a.0.max(b.0), a.1.max(b.1)));
                        (a * n as f32, b * n as f32)
                    } else {
                        kids.fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1))
                    };
                    (a + gaps, b + gaps)
                }
            }
            // sized by the first child, grown to fit the overlaid ones (backdrops only cover)
            Kind::Overlay => self.overlay_sized().map(|c| c.outer_w()).fold((0.0f32, 0.0f32), |a, b| (a.0.max(b.0), a.1.max(b.1))),
            Kind::Label(l) => {
                let font = &self.style.font;
                // the unwrapped layout only where it is used (a long wrapped text would shape it all)
                let full = || text::layout(&l.text, font, None, Wrap::None, false).width();
                match l.max_width_chars {
                    _ if l.text.is_empty() => (0.0, 0.0),
                    Some(chars) if l.ellipsize => {
                        let dots = text::layout("…", font, None, Wrap::None, false).width();
                        let cap = chars * text::approx_char_width(font);
                        (dots, full().min(cap).max(dots))
                    }
                    None if l.ellipsize => {
                        let dots = text::layout("…", font, None, Wrap::None, false).width();
                        let full = full();
                        (dots.min(full), full)
                    }
                    Some(chars) if l.wrap => {
                        let char_w = text::approx_char_width(font);
                        // GtkLabel: a wrapping label asks for max-width-chars worth of width even for short text;
                        // overlong words break anywhere (Wrap::Word), so its minimum is one char, not the longest
                        // word, which pushed long addresses past a max-width parent
                        (char_w, chars * char_w)
                    }
                    _ => {
                        let full = full();
                        (full, full)
                    }
                }
            }
            Kind::Icon { size, .. } => (*size, *size),
            Kind::Picture { pixmap, density } => (pixmap.width() as f32 / density, pixmap.width() as f32 / density),
            Kind::Backdrop { .. } => (0.0, 0.0),
            Kind::Custom { width, .. } => (*width, *width),
            Kind::Scroll { .. } => self.children.first().map(|c| c.outer_w()).unwrap_or_default(),
        };
        let (min, nat) = (min.max(self.style.min_width), nat.max(self.style.min_width));
        let cap = self.style.max_width.unwrap_or(f32::INFINITY);
        let (min, nat) = (min.min(cap), nat.min(cap));
        // GTK4 size requests cover the CSS margin box
        let req = (self.width_request - self.style.margin.h()).max(0.0);
        ((min + self.frame_h()).max(req), (nat + self.frame_h()).max(req))
    }

    /// (minimum, natural) border-box height for a border-box `width`.
    pub fn measure_h(&self, width: f32) -> (f32, f32) {
        if let Some((w, m)) = self.measured_h.get()
            && w == width.to_bits()
        {
            return m;
        }
        let m = self.measure_h_uncached(width);
        self.measured_h.set(Some((width.to_bits(), m)));
        m
    }

    fn measure_h_uncached(&self, width: f32) -> (f32, f32) {
        let inner_w = (width - self.frame_h()).max(0.0);
        let (min, nat) = match &self.kind {
            Kind::Box { vertical, spacing } => {
                if *vertical {
                    // one pass, no list of the visible children
                    let (n, a, b) = self.children.iter().filter(|c| c.visible).fold((0usize, 0.0, 0.0), |(n, a, b), c| {
                        let h = c.outer_h(inner_w);
                        (n + 1, a + h.0, b + h.1)
                    });
                    let gaps = spacing * n.saturating_sub(1) as f32;
                    (a + gaps, b + gaps)
                } else {
                    let visible: Vec<&Node> = self.children.iter().filter(|c| c.visible).collect();
                    let widths = self.distribute(&visible, inner_w, *spacing, None);
                    visible.iter().zip(widths).map(|(c, w)| c.outer_h(w)).fold((0.0f32, 0.0f32), |a, b| (a.0.max(b.0), a.1.max(b.1)))
                }
            }
            Kind::Overlay => self.overlay_sized().map(|c| c.outer_h(inner_w)).fold((0.0f32, 0.0f32), |a, b| (a.0.max(b.0), a.1.max(b.1))),
            Kind::Label(_) => {
                let l = self.label_layout(inner_w);
                (l.height(), l.height())
            }
            Kind::Icon { size, .. } => (*size, *size),
            Kind::Picture { pixmap, density } => (pixmap.height() as f32 / density, pixmap.height() as f32 / density),
            Kind::Backdrop { .. } => (0.0, 0.0),
            Kind::Custom { height, .. } => (*height, *height),
            Kind::Scroll { max_height, .. } => {
                let (_, nat) = self.children.first().map(|c| c.outer_h(inner_w)).unwrap_or_default();
                let h = nat.min(*max_height);
                (h, h)
            }
        };
        let (min, nat) = (min.max(self.style.min_height), nat.max(self.style.min_height));
        let req = (self.height_request - self.style.margin.v()).max(0.0);
        ((min + self.frame_v()).max(req), (nat + self.frame_v()).max(req))
    }

    pub(crate) fn outer_w(&self) -> (f32, f32) {
        let (a, b) = self.measure_w();
        let m = self.style.margin.h();
        (a + m, b + m)
    }
    pub(crate) fn outer_h(&self, outer_width: f32) -> (f32, f32) {
        let w = (outer_width - self.style.margin.h()).max(0.0);
        let w = match self.halign {
            Align::Fill => w,
            _ => {
                let (min, nat) = self.measure_w();
                nat.min(w).max(min)
            }
        };
        let (a, b) = self.measure_h(w);
        let m = self.style.margin.v();
        (a + m, b + m)
    }

    /// GTK box distribution along the main axis (`vertical`: heights for `width`): everyone gets
    /// its minimum, extra goes to naturals, then to expanders.
    fn distribute(&self, kids: &[&Node], avail: f32, spacing: f32, vertical: Option<f32>) -> Vec<f32> {
        if self.homogeneous && !kids.is_empty() {
            let each = ((avail - spacing * (kids.len() - 1) as f32) / kids.len() as f32).max(0.0);
            return vec![each; kids.len()];
        }
        let sizes: Vec<(f32, f32)> = kids.iter().map(|c| vertical.map_or_else(|| c.outer_w(), |w| c.outer_h(w))).collect();
        let gaps = spacing * kids.len().saturating_sub(1) as f32;
        let mut out: Vec<f32> = sizes.iter().map(|s| s.0).collect();
        let mut extra = (avail - gaps - out.iter().sum::<f32>()).max(0.0);
        // grow towards natural sizes, smallest gap first (gtk_distribute_natural_allocation)
        let mut order: Vec<usize> = (0..kids.len()).collect();
        order.sort_by(|&a, &b| (sizes[a].1 - sizes[a].0).total_cmp(&(sizes[b].1 - sizes[b].0)));
        let mut left = order.len();
        for i in order {
            let share = extra / left as f32;
            let grow = (sizes[i].1 - sizes[i].0).min(share);
            out[i] += grow;
            extra -= grow;
            left -= 1;
        }
        let expanders: Vec<usize> = (0..kids.len()).filter(|&i| if vertical.is_some() { kids[i].compute_expand().1 } else { kids[i].compute_expand().0 }).collect();
        if !expanders.is_empty() {
            let each = (extra / expanders.len() as f32).floor();
            let mut rest = extra - each * expanders.len() as f32;
            for &i in &expanders {
                out[i] += each;
                if rest >= 1.0 {
                    out[i] += 1.0;
                    rest -= 1.0;
                }
            }
            // the sub-pixel remainder too (text widths are fractional): dropping it left the box short of its end
            if let Some(&i) = expanders.last() {
                out[i] += rest;
            }
        }
        out
    }

    fn label_layout(&self, width: f32) -> Rc<Layout> {
        let Kind::Label(l) = &self.kind else { unreachable!() };
        let (max, wrap, ellipsize) = if l.wrap {
            (Some(width.max(1.0)), Wrap::Word, false)
        } else if l.ellipsize {
            (Some(width.max(1.0)), Wrap::None, true)
        } else {
            (None, Wrap::None, false)
        };
        // markup line-height factor: every line shrinks/grows, the difference split above/below
        let max_lines = l.max_lines.filter(|_| l.wrap);
        text::layout_spaced(&l.text, &self.style.font, max, wrap, ellipsize, self.style.line_height, l.line_height, max_lines)
    }

    /// Allocates the margin box `(x, y, w, h)`.
    pub fn allocate(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.bounds.set(None);
        let m = self.style.margin;
        let (mut x, mut y, mut w, mut h) = (x + m.left, y + m.top, (w - m.h()).max(0.0), (h - m.v()).max(0.0));
        let (minw, natw) = self.measure_w();
        if self.halign != Align::Fill {
            let nw = natw.min(w).max(minw);
            x += match self.halign {
                // too big for the space (a card on a short output): overflow past the far edge only, never
                // off the start where its header is
                Align::Center => ((w - nw) / 2.0).floor().max(0.0),
                Align::End => w - nw,
                _ => 0.0,
            };
            w = nw;
        }
        if self.valign != Align::Fill {
            let (minh, nath) = self.measure_h(w);
            let nh = nath.min(h).max(minh);
            y += match self.valign {
                Align::Center => ((h - nh) / 2.0).floor().max(0.0),
                Align::End => h - nh,
                _ => 0.0,
            };
            h = nh;
        }
        self.rect = Rect::from_xywh(x, y, w.max(0.0), h.max(0.0)).unwrap_or(self.rect);
        let b = self.style.border;
        let p = self.style.padding;
        let (cx, cy) = (x + b.left + p.left, y + b.top + p.top);
        let (cw, ch) = ((w - self.frame_h()).max(0.0), (h - self.frame_v()).max(0.0));
        match &self.kind {
            Kind::Box { vertical, spacing } => {
                let spacing = *spacing;
                let vertical = *vertical;
                let idx: Vec<usize> = (0..self.children.len()).filter(|&i| self.children[i].visible).collect();
                let sizes = {
                    let kids: Vec<&Node> = idx.iter().map(|&i| &self.children[i]).collect();
                    self.distribute(&kids, if vertical { ch } else { cw }, spacing, vertical.then_some(cw))
                };
                let mut pos = 0.0;
                for (i, s) in idx.into_iter().zip(sizes) {
                    let c = &mut self.children[i];
                    if vertical {
                        c.allocate(cx, cy + pos, cw, s);
                    } else {
                        c.allocate(cx + pos, cy, s, ch);
                    }
                    pos += s + spacing;
                }
            }
            Kind::Overlay => {
                for c in self.children.iter_mut().filter(|c| c.visible) {
                    c.allocate(cx, cy, cw, ch);
                }
            }
            Kind::Scroll { center, .. } => {
                let center = *center;
                let mut dy = 0.0;
                if let Some(c) = self.children.first_mut() {
                    let (_, nat) = c.outer_h(cw);
                    c.allocate(cx, cy, cw, nat);
                    let row = center.and_then(|i| c.children.get(i)).map(|r| r.rect);
                    if let Some(row) = row {
                        let mid = row.y() + row.height() / 2.0 - cy;
                        dy = -(mid - ch / 2.0).clamp(0.0, (nat - ch).max(0.0)).round();
                        c.shift_y(dy);
                    }
                }
                if let Kind::Scroll { offset, .. } = &mut self.kind {
                    *offset = dy;
                }
            }
            _ => {}
        }
    }

    /// Moves an allocated subtree down by `dy`.
    fn shift_y(&mut self, dy: f32) {
        if dy == 0.0 {
            return;
        }
        self.rect = Rect::from_xywh(self.rect.x(), self.rect.y() + dy, self.rect.width(), self.rect.height()).unwrap_or(self.rect);
        for c in &mut self.children {
            c.shift_y(dy);
        }
    }

    pub fn content_rect(&self) -> Rect {
        let b = self.style.border;
        let p = self.style.padding;
        let r = self.rect;
        Rect::from_xywh(r.x() + b.left + p.left, r.y() + b.top + p.top, (r.width() - self.frame_h()).max(0.0), (r.height() - self.frame_v()).max(0.0)).unwrap_or(r)
    }

    /// Bounding box of everything painted, shadows and outlines included (None: paints nothing).
    pub fn painted_bounds(&self) -> Option<Rect> {
        if !self.visible {
            return None;
        }
        if let Some(b) = self.bounds.get() {
            return b;
        }
        let b = self.painted_bounds_uncached();
        self.bounds.set(Some(b));
        b
    }

    fn painted_bounds_uncached(&self) -> Option<Rect> {
        let s = &self.style;
        let mut out: Option<Rect> = self.self_bounds();
        let mut add = |b: Rect| out = Some(out.map_or(b, |o| union(o, b)));
        for c in &self.children {
            if let Some(b) = c.painted_bounds() {
                let b = b.transform(Transform::from_translate(0.0, s.translate_y)).unwrap_or(b);
                add(match self.kind {
                    Kind::Scroll { .. } => vclip(b, self.content_rect()).unwrap_or(b),
                    _ => b,
                });
            }
        }
        out
    }

    /// What the node itself paints (children excluded), translate_y applied.
    fn self_bounds(&self) -> Option<Rect> {
        let s = &self.style;
        let paints_self = s.background.is_some()
            || s.border.top + s.border.right + s.border.bottom + s.border.left > 0.0
            || s.box_shadow.is_some()
            || s.outline.is_some()
            || !matches!(self.kind, Kind::Box { .. } | Kind::Overlay | Kind::Scroll { .. });
        if !paints_self {
            return None;
        }
        let grow = |r: Rect, d: f32, dx: f32, dy: f32| {
            Rect::from_ltrb(r.left() - d + dx.min(0.0), r.top() - d + dy.min(0.0), r.right() + d + dx.max(0.0), r.bottom() + d + dy.max(0.0)).unwrap_or(r)
        };
        let r = self.rect.transform(Transform::from_translate(0.0, s.translate_y)).unwrap_or(self.rect);
        let mut out = r;
        if let Some(sh) = s.box_shadow {
            out = union(out, grow(r, sh.blur * 1.5, sh.x, sh.y));
        }
        if let Some((w, off, _)) = s.outline {
            out = union(out, grow(r, w + off, 0.0, 0.0));
        }
        for sh in s.text_shadow.iter().chain(&s.icon_shadow) {
            out = union(out, grow(r, sh.blur * 1.5, sh.x, sh.y));
        }
        if let Kind::Backdrop { look, .. } = &self.kind {
            out = union(out, grow(r, look.blurs[0] * 1.5, 0.0, 0.0));
        }
        Some(out)
    }

    /// Everything the tree paints, node by node. Two frames' lists differ exactly where their
    /// pixels can, so the difference is the damage.
    pub fn paint_items(&self, ts: Transform, out: &mut Items) {
        self.items_in(ts, 0, None, 0, 0.0, out);
    }

    /// `scroll`/`dy`: the enclosing outermost scroll (1-based) and its offset, left out of hashes.
    fn items_in(&self, ts: Transform, salt: u64, clip: Option<Rect>, scroll: u32, dy: f32, out: &mut Items) {
        if !self.visible {
            return;
        }
        let s = &self.style;
        let salt = if s.opacity < 1.0 { hash(&(salt, s.opacity.to_bits())) } else { salt };
        if let Some(full) = self.self_bounds().and_then(|b| b.transform(ts))
            && let Some(rect) = clip.map_or(Some(full), |c| vclip(full, c))
        {
            out.list.push(Item { rect, full, hash: self.paint_hash(ts, salt, dy), scroll, flat: self.flat_rows(ts) });
        }
        let ts = ts.pre_translate(0.0, s.translate_y);
        let (clip, scroll, dy) = match self.kind {
            Kind::Scroll { offset, .. } => {
                let Some(c) = self.content_rect().transform(ts).and_then(|c| clip.map_or(Some(c), |o| vclip(c, o))) else { return };
                if scroll == 0 {
                    let kids = self.children.iter().filter_map(Node::painted_bounds).reduce(union).and_then(|k| k.transform(ts));
                    let (left, right) = kids.map_or((0.0, 0.0), |k| (k.left(), k.right()));
                    out.scrolls.push(ScrollItem { clip: c, offset: offset * ts.sy, left, right, nested: false });
                    (Some(c), out.scrolls.len() as u32, offset)
                } else {
                    // a scroll in a scroll: its own offset isn't tracked, so the outer one never shifts pixels
                    out.scrolls[scroll as usize - 1].nested = true;
                    (Some(c), scroll, dy)
                }
            }
            _ => (clip, scroll, dy),
        };
        for c in &self.children {
            c.items_in(ts, salt, clip, scroll, dy, out);
        }
    }

    /// Device rows over which each of its columns is one color: a plain box inside its border
    /// (background, side borders and outline are uniform down a column there).
    fn flat_rows(&self, ts: Transform) -> Option<(f32, f32)> {
        let s = &self.style;
        if !matches!(self.kind, Kind::Box { .. } | Kind::Overlay | Kind::Scroll { .. }) || s.box_shadow.is_some() || ts.kx != 0.0 || ts.ky != 0.0 {
            return None;
        }
        let top = self.rect.top() + s.translate_y + s.border.top;
        let bottom = self.rect.bottom() + s.translate_y - s.border.bottom;
        Some((top * ts.sy + ts.ty, bottom * ts.sy + ts.ty))
    }

    fn paint_hash(&self, ts: Transform, salt: u64, dy: f32) -> u64 {
        use std::hash::{Hash, Hasher};
        thread_local! {
            static CUSTOM: Cell<u64> = const { Cell::new(0) };
        }
        let s = &self.style;
        let mut h = std::hash::DefaultHasher::new();
        let f = |h: &mut std::hash::DefaultHasher, v: &[f32]| v.iter().for_each(|x| x.to_bits().hash(h));
        let col = |h: &mut std::hash::DefaultHasher, c: Color| f(h, &[c.red(), c.green(), c.blue(), c.alpha()]);
        let shadows = |h: &mut std::hash::DefaultHasher, v: &Option<Shadow>| {
            if let Some(sh) = v {
                f(h, &[sh.x, sh.y, sh.blur]);
                col(h, sh.color);
                sh.own_color.hash(h);
            }
            0xff.hash(h);
        };
        salt.hash(&mut h);
        f(&mut h, &[ts.sx, ts.sy, ts.kx, ts.ky, ts.tx, ts.ty, s.translate_y]);
        f(&mut h, &[self.rect.left(), self.rect.top() - dy, self.rect.width(), self.rect.height()]);
        for b in [s.border, s.padding] {
            f(&mut h, &[b.top, b.right, b.bottom, b.left]);
        }
        s.border_color.iter().for_each(|c| col(&mut h, *c));
        match s.background {
            None => 0u8.hash(&mut h),
            Some(c) => col(&mut h, c),
        }
        col(&mut h, s.color);
        shadows(&mut h, &s.box_shadow);
        if let Some((w, off, c)) = s.outline {
            f(&mut h, &[w, off]);
            col(&mut h, c);
        }
        match &self.kind {
            Kind::Label(l) => {
                shadows(&mut h, &s.text_shadow);
                (&l.text, l.wrap, l.ellipsize, l.max_lines, s.font.family, s.font.weight).hash(&mut h);
                f(&mut h, &[l.xalign, l.max_width_chars.unwrap_or(-1.0), l.line_height.unwrap_or(-1.0), s.line_height.unwrap_or(-1.0)]);
                f(&mut h, &[s.font.size]);
            }
            Kind::Icon { name, size } => {
                shadows(&mut h, &s.icon_shadow);
                name.hash(&mut h);
                f(&mut h, &[*size]);
            }
            Kind::Picture { pixmap, .. } => pixmap.key().hash(&mut h),
            Kind::Backdrop { pixmap, look } => {
                pixmap.key().hash(&mut h);
                f(&mut h, &look.blurs);
                f(&mut h, &[look.bleed]);
                col(&mut h, look.tint);
            }
            // arbitrary drawing: always repainted
            Kind::Custom { key: Some(k), .. } => k.hash(&mut h),
            Kind::Custom { key: None, .. } => CUSTOM.with(|c| c.replace(c.get() + 1)).hash(&mut h),
            Kind::Box { .. } | Kind::Overlay | Kind::Scroll { .. } => {}
        }
        h.finish()
    }

    pub fn paint_bounds(&self) -> Rect {
        self.painted_bounds().unwrap_or_else(|| Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap())
    }

    /// Notes the backdrops a paint under `ts` would ask for, painting nothing.
    pub fn note_backdrops(&self, ts: Transform) {
        if !self.visible {
            return;
        }
        let ts = ts.pre_translate(0.0, self.style.translate_y);
        if let Kind::Backdrop { look, .. } = self.kind {
            let spec = BackdropSpec { c: self.content_rect(), ts, look };
            note_backdrop(spec.key(), spec);
        }
        self.children.iter().for_each(|c| c.note_backdrops(ts));
    }

    pub fn paint(&self, pm: &mut PixmapMut, ts: Transform) {
        if !self.visible {
            return;
        }
        // subtrees outside the target (scrolled-out rows, other damage rects) cost nothing
        if let Some(b) = self.painted_bounds().and_then(|b| b.transform(ts))
            && (b.right() < 0.0 || b.bottom() < 0.0 || b.left() > pm.width() as f32 || b.top() > pm.height() as f32)
        {
            return;
        }
        if self.style.opacity < 1.0 {
            // paint the subtree into a layer, then blend it at the given opacity
            // only the part inside the target: a long faded list would otherwise allocate all of it
            let target = Rect::from_xywh(-1.0, -1.0, pm.width() as f32 + 2.0, pm.height() as f32 + 2.0);
            let Some(b) = self.painted_bounds().and_then(|b| b.transform(ts)).and_then(|b| target.and_then(|t| b.intersect(&t))) else { return };
            let (ox, oy) = (b.left().floor() - 1.0, b.top().floor() - 1.0);
            let Some(mut layer) = Pixmap::new((b.width().ceil() + 3.0) as u32, (b.height().ceil() + 3.0) as u32) else { return };
            self.paint_inner(&mut layer.as_mut(), ts.post_translate(-ox, -oy));
            blit(pm, layer.as_ref(), ox as i32, oy as i32, self.style.opacity);
        } else {
            self.paint_inner(pm, ts);
        }
    }

    fn paint_inner(&self, pm: &mut PixmapMut, ts: Transform) {
        let ts = ts.pre_translate(0.0, self.style.translate_y);
        let r = self.rect;
        if let Some(s) = &self.style.box_shadow {
            paint_box_shadow(pm, r, s, ts);
        }
        if let Some(c) = self.style.background {
            fill_rect(pm, r, c, ts);
        }
        paint_border(pm, r, self.style.border, self.style.border_color, ts);

        let c = self.content_rect();
        match &self.kind {
            Kind::Label(l) => {
                let layout = self.label_layout(c.width());
                let x = c.x() + ((c.width() - layout.width()) * l.xalign).max(0.0);
                let y = c.y() + ((c.height() - layout.height()) / 2.0).max(0.0);
                if let Some(s) = self.style.text_shadow {
                    paint_text_shadow(pm, &layout, x, y, &s.over(self.style.color), ts);
                }
                text::draw(pm, &layout, x, y, self.style.color, ts);
            }
            Kind::Icon { name, size } => {
                let x = c.x() + ((c.width() - size) / 2.0).floor();
                let y = c.y() + ((c.height() - size) / 2.0).floor();
                if let Some(s) = self.style.icon_shadow {
                    paint_icon_shadow(pm, name, *size, x, y, &s.over(self.style.color), ts);
                }
                icons::draw(pm, name, *size, x, y, self.style.color, ts);
            }
            Kind::Picture { pixmap, .. } => paint_picture(pm, pixmap, c, ts),
            Kind::Backdrop { pixmap, look } => paint_backdrop(pm, pixmap, &BackdropSpec { c, ts, look: *look }),
            Kind::Custom { paint, .. } => paint(pm, c, ts),
            _ => {}
        }

        let clip = matches!(self.kind, Kind::Scroll { .. });
        if clip {
            // clipped vertically only (the scrolling axis): rows' focus outlines may overhang the sides.
            // Whole rows of the target are contiguous, so they are a pixmap of their own: the
            // children paint straight into it, no layer to allocate and composite.
            if let Some(d) = c.transform(ts) {
                let (w, h) = (pm.width(), pm.height() as f32);
                let (y0, y1) = (d.top().round().clamp(0.0, h) as u32, d.bottom().round().clamp(0.0, h) as u32);
                let rows = &mut pm.data_mut()[(y0 * w * 4) as usize..(y1.max(y0) * w * 4) as usize];
                if let Some(mut view) = PixmapMut::from_bytes(rows, w, y1.saturating_sub(y0)) {
                    for ch in &self.children {
                        ch.paint(&mut view, ts.post_translate(0.0, -(y0 as f32)));
                    }
                }
            }
        } else {
            for ch in &self.children {
                ch.paint(pm, ts);
            }
        }

        if let Some((w, off, color)) = self.style.outline {
            let o = Rect::from_ltrb(r.left() - off - w, r.top() - off - w, r.right() + off + w, r.bottom() + off + w);
            if let Some(o) = o {
                paint_border(pm, o, Sides::all(w), [color; 4], ts);
            }
        }
    }
}

/// `b` limited to `c`'s vertical extent.
fn vclip(b: Rect, c: Rect) -> Option<Rect> {
    Rect::from_ltrb(b.left(), b.top().max(c.top()), b.right(), b.bottom().min(c.bottom()))
}

fn union(a: Rect, b: Rect) -> Rect {
    Rect::from_ltrb(a.left().min(b.left()), a.top().min(b.top()), a.right().max(b.right()), a.bottom().max(b.bottom())).unwrap_or(a)
}

/// A transparent layer covering the pixels a non-antialiased fill of `r` touches, and its device origin.
pub(crate) fn clip_layer(r: Rect, ts: Transform) -> Option<(Pixmap, (f32, f32))> {
    let d = r.transform(ts)?;
    let (x0, y0) = (d.left().round(), d.top().round());
    let layer = Pixmap::new((d.right().round() - x0).max(1.0) as u32, (d.bottom().round() - y0).max(1.0) as u32)?;
    Some((layer, (x0, y0)))
}

pub(crate) fn hash(v: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut s = std::hash::DefaultHasher::new();
    v.hash(&mut s);
    s.finish()
}

pub fn fill_rect(pm: &mut PixmapMut, r: Rect, c: Color, ts: Transform) {
    if ts.kx != 0.0 || ts.ky != 0.0 {
        let mut paint = Paint::default();
        paint.set_color(c);
        paint.anti_alias = false;
        pm.fill_rect(r, &paint, ts, None);
        return;
    }
    // axis-aligned, no antialiasing, edges rounded half up as sway rounds its borders (a 5px gap is 7.5 at 1.5), filled directly
    // (tiny-skia's pipeline costs several times more per pixel for a flat color)
    let Some(d) = r.transform(ts) else { return };
    let (pw, ph) = (pm.width() as i32, pm.height() as i32);
    let x0 = ((d.left() + 0.5).floor() as i32).clamp(0, pw);
    let x1 = ((d.right() + 0.5).floor() as i32).clamp(x0, pw);
    let y0 = ((d.top() + 0.5).floor() as i32).clamp(0, ph);
    let y1 = ((d.bottom() + 0.5).floor() as i32).clamp(y0, ph);
    let p = c.premultiply().to_color_u8();
    let src = [p.red(), p.green(), p.blue(), p.alpha()];
    if src[3] == 0 {
        return;
    }
    let packed = u32::from_le_bytes(src);
    let data = pm.data_mut();
    for y in y0..y1 {
        let row = &mut data[(y * pw + x0) as usize * 4..(y * pw + x1) as usize * 4];
        if src[3] == 255 {
            row.as_chunks_mut::<4>().0.iter_mut().for_each(|px| *px = src);
        } else {
            for px in row.as_chunks_mut::<4>().0 {
                *px = over(u32::from_le_bytes(*px), packed).to_le_bytes();
            }
        }
    }
}

/// GTK levelbar progress (continuous mode): trough with the filled block over it.
pub fn levelbar(base: &Style, value: f64, filled: Color, empty: Color, height: f32) -> Node {
    let paint = Rc::new(move |pm: &mut PixmapMut, r: Rect, ts: Transform| {
        // filled block and the rest of the trough side by side, so no pixel is painted twice
        let w = r.width() * value.clamp(0.0, 1.0) as f32;
        if let Some(f) = Rect::from_xywh(r.x(), r.y(), w, r.height()) {
            fill_rect(pm, f, filled, ts);
        }
        if let Some(e) = Rect::from_xywh(r.x() + w, r.y(), r.width() - w, r.height()) {
            fill_rect(pm, e, empty, ts);
        }
    });
    let key = Some(hash(&(value.to_bits(), [filled, empty].map(|c| [c.red(), c.green(), c.blue(), c.alpha()].map(f32::to_bits)))));
    Node::new(Kind::Custom { width: 0.0, height, key, paint }, base.inherit())
}

fn paint_border(pm: &mut PixmapMut, r: Rect, b: Sides, c: [Color; 4], ts: Transform) {
    let (l, t, rr, bb) = (r.left(), r.top(), r.right(), r.bottom());
    // GTK draws borders as four trapezoids; with square corners and equal colors rects are identical
    let parts = [
        (Rect::from_ltrb(l, t, rr, t + b.top), c[0]),
        (Rect::from_ltrb(rr - b.right, t + b.top, rr, bb - b.bottom), c[1]),
        (Rect::from_ltrb(l, bb - b.bottom, rr, bb), c[2]),
        (Rect::from_ltrb(l, t + b.top, l + b.left, bb - b.bottom), c[3]),
    ];
    for (rect, color) in parts {
        if let Some(rect) = rect
            && rect.width() > 0.0
            && rect.height() > 0.0
        {
            fill_rect(pm, rect, color, ts);
        }
    }
}

/// A finished layer and, per row, its non-transparent span and the longest opaque run in it:
/// compositing skips the clear margins (source-over of nothing keeps the target) and copies the
/// opaque run (source-over of an opaque pixel is that pixel). Shadows are mostly margin; blurred
/// wallpaper is mostly opaque.
struct Layer {
    pix: Pixmap,
    /// per row: left, opaque start, opaque end, right
    rows: Vec<[u32; 4]>,
}

impl Layer {
    fn new(pix: Pixmap) -> Self {
        let w = pix.width() as usize;
        let rows = pix
            .data()
            .chunks_exact(w * 4)
            .map(|row| {
                let px = row.as_chunks::<4>().0;
                let l = px.iter().position(|p| *p != [0; 4]).unwrap_or(w);
                let r = px.iter().rposition(|p| *p != [0; 4]).map_or(l, |i| i + 1);
                let (mut best, mut i) = ((l, l), l);
                while i < r {
                    let Some(s) = px[i..r].iter().position(|p| p[3] == 255).map(|s| i + s) else { break };
                    let run = px[s..r].iter().take_while(|p| p[3] == 255).count();
                    if run > best.1 - best.0 {
                        best = (s, s + run);
                    }
                    i = s + run;
                }
                [l, best.0, best.1, r].map(|v| v as u32)
            })
            .collect();
        Self { pix, rows }
    }

    /// Composited whole, like `blit` (box shadows: `draw_around` skips their cut-out instead).
    fn plain(pix: Pixmap) -> Self {
        let w = pix.width();
        let rows = vec![[0, 0, 0, w]; pix.height() as usize];
        Self { pix, rows }
    }
}

impl std::ops::Deref for Layer {
    type Target = Pixmap;
    fn deref(&self) -> &Pixmap {
        &self.pix
    }
}

/// `layer` composited (source-over) with its top-left at whole pixel (x, y), row by row: blended
/// up to the opaque run, copied across it, blended after it.
fn blit_layer(pm: &mut PixmapMut, layer: &Layer, x: i32, y: i32) {
    let src = layer.pix.as_ref();
    for (row, &[l, ol, or, r]) in layer.rows.iter().enumerate() {
        let (t, [l, ol, or, r]) = (row as i32, [l, ol, or, r].map(|v| v as i32));
        blit_part(pm, src, x, y, (l, t, ol, t + 1), 255);
        copy_part(pm, src, x, y, (ol, t, or, t + 1));
        blit_part(pm, src, x, y, (or, t, r, t + 1), 255);
    }
}

/// The (left, top, right, bottom) part of `src` copied over the target at (x, y).
fn copy_part(pm: &mut PixmapMut, src: tiny_skia::PixmapRef, x: i32, y: i32, (l, t, r, b): (i32, i32, i32, i32)) {
    let (sw, pw, ph) = (src.width() as i32, pm.width() as i32, pm.height() as i32);
    let (l, r) = (l.max(-x), r.min(pw - x));
    let (t, b) = (t.max(-y), b.min(ph - y));
    if l >= r || t >= b {
        return;
    }
    let (s, d) = (src.data(), pm.data_mut());
    for row in t..b {
        let srow = &s[(row * sw + l) as usize * 4..(row * sw + r) as usize * 4];
        d[((row + y) * pw + l + x) as usize * 4..((row + y) * pw + r + x) as usize * 4].copy_from_slice(srow);
    }
}

/// Finished shadow layers by what they depend on, least recently used dropped past a byte budget
/// (changing text like the clock would otherwise grow it forever).
struct LayerCache {
    map: crate::ui::fxhash::FxHashMap<u64, (Rc<Layer>, u64)>,
    bytes: usize,
    tick: u64,
    budget: usize,
}

impl LayerCache {
    fn new(budget: usize) -> Self {
        Self { map: Default::default(), bytes: 0, tick: 0, budget }
    }

    fn get(&mut self, key: u64) -> Option<Rc<Layer>> {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(&key).map(|(p, t)| {
            *t = tick;
            p.clone()
        })
    }

    fn insert(&mut self, key: u64, p: Rc<Layer>) {
        self.bytes += p.data().len();
        self.tick += 1;
        if let Some((old, _)) = self.map.insert(key, (p, self.tick)) {
            self.bytes -= old.data().len();
        }
        while self.bytes > self.budget && self.map.len() > 1 {
            let Some((&k, _)) = self.map.iter().min_by_key(|(_, (_, t))| *t) else { break };
            if let Some((p, _)) = self.map.remove(&k) {
                self.bytes -= p.data().len();
            }
        }
    }
}

const SHADOW_BUDGET: usize = 16 << 20;

thread_local! {
    static SHADOWS: std::cell::RefCell<LayerCache> = std::cell::RefCell::new(LayerCache::new(SHADOW_BUDGET));
}

/// `layer`'s alpha blurred, then tinted `color` (premultiplied).
fn blur_tint(layer: &mut Pixmap, radius: f32, color: Color) {
    let c = color.premultiply().to_color_u8();
    // all four channels per alpha in two multiplies (the same rounding as (c * a + 127) / 255)
    let packed = u32::from_le_bytes([c.red(), c.green(), c.blue(), c.alpha()]);
    super::image::blur_alpha(layer, radius, |al| mul_div255(packed, al as u32).to_le_bytes());
}

/// Renders `draw` into an alpha layer in device space, blurs it, and composites it tinted.
/// `content` identifies what `draw` paints, so identical shadows reuse the blurred layer.
pub(crate) fn blurred(pm: &mut PixmapMut, bounds: Rect, radius: f32, color: Color, ts: Transform, content: u64, draw: impl FnOnce(&mut PixmapMut, Transform)) {
    let scale = (ts.sx * ts.sx + ts.ky * ts.ky).sqrt(); // also right when rotated
    let pad = (radius * scale * 1.5).ceil() + 2.0;
    let dev = bounds.transform(ts).unwrap_or(bounds);
    let (ox, oy) = ((dev.left() - pad).floor(), (dev.top() - pad).floor());
    let (w, h) = ((dev.width() + pad * 2.0).ceil() as u32 + 1, (dev.height() + pad * 2.0).ceil() as u32 + 1);
    let c = color.to_color_u8();
    let key =
        hash(&(content, w, h, (dev.left() - ox).to_bits(), (dev.top() - oy).to_bits(), radius.to_bits(), scale.to_bits(), [c.red(), c.green(), c.blue(), c.alpha()]));
    let layer = match SHADOWS.with(|s| s.borrow_mut().get(key)) {
        Some(l) => l,
        None => {
            let Some(mut layer) = Pixmap::new(w, h) else { return };
            draw(&mut layer.as_mut(), ts.post_translate(-ox, -oy));
            blur_tint(&mut layer, radius * scale, color);
            let layer = Rc::new(Layer::new(layer));
            SHADOWS.with(|s| s.borrow_mut().insert(key, layer.clone()));
            layer
        }
    };
    blit_layer(pm, &layer, ox as i32, oy as i32);
}

fn paint_box_shadow(pm: &mut PixmapMut, r: Rect, s: &Shadow, ts: Transform) {
    let sr = r.transform(Transform::from_translate(s.x, s.y)).unwrap_or(r);
    // drawn into a layer just big enough, then the border box is cut out (shadows are outside only)
    let scale = ts.sx;
    let pad = (s.blur * scale * 1.5).ceil() + 2.0;
    let dev = sr.transform(ts).unwrap_or(sr);
    let (ox, oy) = ((dev.left() - pad).floor(), (dev.top() - pad).floor());
    let (w, h) = ((dev.width() + pad * 2.0).ceil() as u32 + 2, (dev.height() + pad * 2.0).ceil() as u32 + 2);
    let lts = ts.post_translate(-ox, -oy);
    // the finished shadow only depends on its shape in the layer: buttons and rows repeat it
    let hole = r.transform(lts).unwrap_or(r);
    let c = s.color.to_color_u8();
    let key = hash(&(
        w,
        h,
        [(dev.left() - ox), (dev.top() - oy), dev.width(), dev.height(), hole.left(), hole.top(), hole.width(), hole.height(), s.blur, scale].map(f32::to_bits),
        [c.red(), c.green(), c.blue(), c.alpha()],
    ));
    if let Some(l) = SHADOWS.with(|m| m.borrow_mut().get(key)) {
        draw_around(pm, &l, ox, oy, hole);
        return;
    }
    let Some(mut layer) = Pixmap::new(w, h) else { return };
    if s.blur <= 0.0 {
        fill_rect(&mut layer.as_mut(), sr, s.color, lts);
    } else {
        fill_rect(&mut layer.as_mut(), sr, Color::BLACK, lts);
        blur_tint(&mut layer, s.blur * scale, s.color);
    }
    let clear = Paint { blend_mode: tiny_skia::BlendMode::Clear, anti_alias: false, ..Default::default() };
    layer.fill_rect(r, &clear, lts, None);
    draw_around(pm, &layer, ox, oy, hole);
    SHADOWS.with(|m| m.borrow_mut().insert(key, Rc::new(Layer::plain(layer))));
}

/// Composites a box shadow layer except the cut-out border box (transparent): for a window-sized
/// shadow that interior is most of the layer, and compositing it cost as much as the rest.
fn draw_around(pm: &mut PixmapMut, layer: &Pixmap, ox: f32, oy: f32, hole: Rect) {
    let (w, h) = (layer.width() as i32, layer.height() as i32);
    // whole pixels inside the hole: cleared, so skipping them changes nothing
    let (x0, y0) = ((hole.left().ceil() as i32).clamp(0, w), (hole.top().ceil() as i32).clamp(0, h));
    let (x1, y1) = ((hole.right().floor() as i32).clamp(x0, w), (hole.bottom().floor() as i32).clamp(y0, h));
    for part in [(0, 0, w, y0), (0, y1, w, h), (0, y0, x0, y1), (x1, y0, w, y1)] {
        blit_part(pm, layer.as_ref(), ox as i32, oy as i32, part, 255);
    }
}

/// `src` composited (source-over) with its top-left at whole pixel (x, y). tiny-skia's draw_pixmap
/// runs every pixel through its general sampling pipeline (~10x slower than this for an
/// untransformed copy), and these layers are composited on every frame.
pub(crate) fn blit(pm: &mut PixmapMut, src: tiny_skia::PixmapRef, x: i32, y: i32, opacity: f32) {
    let all = (0, 0, src.width() as i32, src.height() as i32);
    blit_part(pm, src, x, y, all, (opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32);
}

/// The (left, top, right, bottom) part of `src`, at `opacity` out of 255.
fn blit_part(pm: &mut PixmapMut, src: tiny_skia::PixmapRef, x: i32, y: i32, (l, t, r, b): (i32, i32, i32, i32), opacity: u32) {
    let (sw, pw, ph) = (src.width() as i32, pm.width() as i32, pm.height() as i32);
    // clipped to the target
    let (l, r) = (l.max(-x), r.min(pw - x));
    let (t, b) = (t.max(-y), b.min(ph - y));
    if l >= r || t >= b {
        return;
    }
    let s = src.data();
    let d = pm.data_mut();
    // branchless per pixel so the loop vectorizes; the opacity test hoisted out of it
    #[inline(always)]
    fn rows(s: &[u8], d: &mut [u8], (sw, pw): (i32, i32), (x, y, l, t, r, b): (i32, i32, i32, i32, i32, i32), f: impl Fn(u32) -> u32) {
        for row in t..b {
            let srow = &s[(row * sw + l) as usize * 4..(row * sw + r) as usize * 4];
            let drow = &mut d[((row + y) * pw + l + x) as usize * 4..((row + y) * pw + r + x) as usize * 4];
            for (sp, dp) in srow.as_chunks::<4>().0.iter().zip(drow.as_chunks_mut::<4>().0) {
                *dp = over(u32::from_le_bytes(*dp), f(u32::from_le_bytes(*sp))).to_le_bytes();
            }
        }
    }
    let geo = (x, y, l, t, r, b);
    if opacity >= 255 {
        rows(s, d, (sw, pw), geo, |p| p);
    } else {
        rows(s, d, (sw, pw), geo, |p| mul_div255(p, opacity));
    }
}

/// Each byte of the packed pixel `p` times `k`/255, rounded (two channels per multiply).
#[inline(always)]
pub(crate) fn mul_div255(p: u32, k: u32) -> u32 {
    let rb = (p & 0x00ff_00ff) * k + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff;
    let ag = ((p >> 8) & 0x00ff_00ff) * k + 0x0080_0080;
    let ag = (ag + ((ag >> 8) & 0x00ff_00ff)) & 0xff00_ff00;
    rb | ag
}

/// Premultiplied source-over of packed RGBA (little-endian: alpha in the top byte).
#[inline(always)]
pub(crate) fn over(dst: u32, src: u32) -> u32 {
    src + mul_div255(dst, 255 - (src >> 24))
}

pub(crate) fn paint_text_shadow(pm: &mut PixmapMut, layout: &Layout, x: f32, y: f32, s: &Shadow, ts: Transform) {
    let bounds = Rect::from_xywh(x + s.x, y + s.y, layout.width().max(1.0), layout.height().max(1.0)).unwrap();
    if s.blur <= 0.0 {
        text::draw(pm, layout, x + s.x, y + s.y, s.color, ts);
        return;
    }
    blurred(pm, bounds, s.blur, s.color, ts, layout.content_hash(), |p, t| text::draw(p, layout, x + s.x, y + s.y, Color::BLACK, t));
}

fn paint_icon_shadow(pm: &mut PixmapMut, name: &str, size: f32, x: f32, y: f32, s: &Shadow, ts: Transform) {
    let bounds = Rect::from_xywh(x + s.x, y + s.y, size, size).unwrap();
    if s.blur <= 0.0 {
        icons::draw(pm, name, size, x + s.x, y + s.y, s.color, ts);
        return;
    }
    blurred(pm, bounds, s.blur, s.color, ts, hash(&(name, size.to_bits())), |p, t| icons::draw(p, name, size, x + s.x, y + s.y, Color::BLACK, t));
}

/// `img` whole in box `c`, centered, never upscaled.
fn paint_picture(pm: &mut PixmapMut, img: &Img, c: Rect, ts: Transform) {
    let pix = img.as_ref();
    let (iw, ih) = (pix.width() as f32, pix.height() as f32);
    let k = (c.width() / iw).min(c.height() / ih).min(1.0);
    let (dx, dy) = (c.x() + (c.width() - iw * k) / 2.0, c.y() + (c.height() - ih * k) / 2.0);
    if ts.kx == 0.0 && ts.ky == 0.0 && (ts.sx * k - 1.0).abs() < 1e-3 && (ts.sy * k - 1.0).abs() < 1e-3 {
        // pre-scaled to device pixels (thumbnails): a plain copy, bicubic would cost ~10x per frame
        return blit(pm, pix, (ts.sx * dx + ts.tx).round() as i32, (ts.sy * dy + ts.ty).round() as i32, 1.0);
    }
    // pattern fill over the visible part of the image, no clip mask
    let Some(area) = Rect::from_xywh(dx, dy, iw * k, ih * k).and_then(|d| d.intersect(&c)) else { return };
    let at = Transform::from_translate(dx, dy).pre_scale(k, k);
    let shader = tiny_skia::Pattern::new(pix, tiny_skia::SpreadMode::Pad, tiny_skia::FilterQuality::Bicubic, 1.0, at);
    pm.fill_rect(area, &Paint { shader, anti_alias: false, ..Default::default() }, ts, None);
}

fn paint_backdrop(pm: &mut PixmapMut, img: &Img, spec: &BackdropSpec) {
    // the result only depends on the image and where it goes, so it is cached
    let key = spec.key();
    note_backdrop(key, *spec);
    // one entry per window header and monitor: a single slot made every window switch re-blur the
    // wallpaper. Only the current image's: a new wallpaper drops the old one's blurs.
    let cached = BLURRED.with(|b| {
        let mut b = b.borrow_mut();
        if b.img != img.key() {
            *b = Blurred { img: img.key(), ..Blurred::default() };
        }
        b.layers.get(key)
    });
    let layer = match cached {
        Some(l) => l,
        None => {
            let mut sources = BLURRED.with(|b| std::mem::take(&mut b.borrow_mut().sources));
            let layer = spec.render(img.as_ref(), &mut sources);
            BLURRED.with(|b| b.borrow_mut().sources = sources);
            let Some(l) = layer.map(Rc::new) else { return };
            BLURRED.with(|b| b.borrow_mut().layers.insert(key, l.clone()));
            l
        }
    };
    let (ox, oy) = spec.origin(spec.look.blurs[0]);
    blit_layer(pm, &layer, ox as i32, oy as i32);
}

/// How a backdrop shows its image: blurred copies stacked (GTK's `filter: blur()` radii, widest
/// first: edges fade out over the radius, past the box), then a tint reaching `bleed` past the box.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Look {
    pub blurs: [f32; 2],
    pub tint: Color,
    pub bleed: f32,
}

/// A backdrop asked for: everything its layer depends on but the image.
#[derive(Clone, Copy)]
pub struct BackdropSpec {
    c: Rect,
    ts: Transform,
    look: Look,
}

impl BackdropSpec {
    /// The box in device px.
    fn device(&self) -> Rect {
        self.c.transform(self.ts).unwrap_or(self.c)
    }

    /// How far a blur reaches past the box, in device px.
    fn pad(&self, radius: f32) -> f32 {
        (radius * self.ts.sx * 1.5).ceil()
    }

    /// Where the copy blurred by `radius` starts, in device px.
    fn origin(&self, radius: f32) -> (f32, f32) {
        let (dev, pad) = (self.device(), self.pad(radius));
        (dev.left().floor() - pad, dev.top().floor() - pad)
    }

    /// The image placement too: the same device rect at another scale shows a different crop.
    fn key(&self) -> u64 {
        let (dev, Look { blurs, tint, bleed }) = (self.device(), self.look);
        let at = [dev.width(), dev.height(), dev.left() - dev.left().floor(), dev.top() - dev.top().floor(), self.ts.sx, self.ts.sy];
        hash(&(at.map(f32::to_bits), blurs.map(f32::to_bits), bleed.to_bits(), [tint.red(), tint.green(), tint.blue(), tint.alpha()].map(f32::to_bits)))
    }

    /// All of it in one layer: painted with one copy, kept once.
    fn render(&self, pix: tiny_skia::PixmapRef, sources: &mut Sources) -> Option<Layer> {
        let Look { blurs: [wide, sharp], tint, bleed } = self.look;
        let mut layer = self.blurred(wide, pix, sources)?;
        let (origin, over) = (self.origin(wide), self.origin(sharp));
        blit(&mut layer.as_mut(), self.blurred(sharp, pix, sources)?.as_ref(), (over.0 - origin.0) as i32, (over.1 - origin.1) as i32, 1.0);
        let c = self.c;
        if let Some(r) = Rect::from_ltrb(c.left() - bleed, c.top() - bleed, c.right() + bleed, c.bottom() + bleed) {
            fill_rect(&mut layer.as_mut(), r, tint, self.ts.post_translate(-origin.0, -origin.1));
        }
        Some(Layer::new(layer))
    }

    fn blurred(&self, radius: f32, pix: tiny_skia::PixmapRef, sources: &mut Sources) -> Option<Pixmap> {
        let (dev, (ox, oy), pad) = (self.device(), self.origin(radius), self.pad(radius));
        let mut layer = Pixmap::new((dev.width() + pad * 2.0).ceil() as u32 + 1, (dev.height() + pad * 2.0).ceil() as u32 + 1)?;
        // cover-fit
        let c = self.c;
        let (sx, sy, sw, sh) = super::image::cover(pix.width() as f32, pix.height() as f32, c.width(), c.height());
        let lts = self.ts.post_translate(-ox, -oy).pre_translate(c.x(), c.y()).pre_scale(c.width() / sw, c.height() / sh).pre_translate(-sx, -sy);
        let radius = radius * self.ts.sx;
        if !cut_from_blurred(&mut layer, pix, sources, lts, dev.transform(Transform::from_translate(-ox, -oy)).unwrap_or(dev), radius) {
            let mut clip = tiny_skia::Mask::new(layer.width(), layer.height())?;
            clip.fill_path(&PathBuilder::from_rect(c), FillRule::Winding, false, self.ts.post_translate(-ox, -oy));
            // about to be blurred: bilinear is indistinguishable and much cheaper than bicubic
            let smooth = PixmapPaint { quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
            layer.draw_pixmap(0, 0, pix, &smooth, lts, Some(&clip));
            blur(&mut layer, radius);
        }
        Some(layer)
    }
}

thread_local! {
    /// the backdrops windows have asked for, least recently used first: a new wallpaper gets them made
    /// ahead (`render_blurs`), so no window's first frame waits on one
    static SPECS: std::cell::RefCell<Vec<(u64, BackdropSpec)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A handful of sizes per output; ones no window has anymore age out.
const MAX_SPECS: usize = 12;

fn note_backdrop(key: u64, spec: BackdropSpec) {
    SPECS.with(|s| {
        let mut s = s.borrow_mut();
        match s.iter().position(|(k, _)| *k == key) {
            Some(i) => s[i..].rotate_left(1),
            None => {
                if s.len() >= MAX_SPECS {
                    s.remove(0);
                }
                s.push((key, spec));
            }
        }
    });
}

/// The noted backdrops `img` has no layer for yet.
pub fn missing_blurs(img: &Img) -> Vec<BackdropSpec> {
    BLURRED.with(|b| {
        let b = b.borrow();
        SPECS.with(|s| s.borrow().iter().filter(|(k, _)| b.img != img.key() || !b.layers.map.contains_key(k)).map(|(_, s)| *s).collect())
    })
}

/// Finished blurs of one image, made on a worker thread.
pub struct Blurs {
    layers: Vec<(u64, Layer)>,
    sources: Sources,
}

/// `specs` of an image: 20-40 ms per size, so off the loop.
pub fn render_blurs(specs: &[BackdropSpec], pix: tiny_skia::PixmapRef) -> Blurs {
    let mut sources = Sources::default();
    let layers: Vec<_> = specs.iter().filter_map(|s| Some((s.key(), s.render(pix, &mut sources)?))).collect();
    sources.trim();
    Blurs { layers, sources }
}

/// Keeps `img`'s finished blurs for the windows to come.
pub fn adopt_blurs(img: &Img, blurs: Blurs) {
    BLURRED.with(|b| {
        let mut b = b.borrow_mut();
        if b.img != img.key() {
            *b = Blurred { img: img.key(), ..Blurred::default() };
        }
        for (key, layer) in blurs.layers {
            b.layers.insert(key, Rc::new(layer));
        }
        if b.sources.sources.is_empty() {
            b.sources = blurs.sources;
        }
    });
}

/// Bytes of finished wallpaper blurs kept (the headers of a few windows on each output).
const BLUR_BUDGET: usize = 32 << 20;

/// The current wallpaper's blurs: finished layers by device rect, and the whole image blurred once
/// per radius (in image pixels) at reduced scale, which every layer is cut from.
struct Blurred {
    img: u64,
    layers: LayerCache,
    sources: Sources,
}

/// The whole image blurred, what the layers are cut from.
#[derive(Default)]
struct Sources {
    /// (radius bucket, blurred image, image px per blurred px x/y)
    sources: Vec<(i32, std::sync::Arc<(Pixmap, f32, f32)>)>,
    /// the image shrunk to (w, h) before blurring: nearby buckets share a shrink factor
    shrunk: Vec<((u32, u32), Pixmap)>,
}

impl Default for Blurred {
    fn default() -> Self {
        Self { img: 0, layers: LayerCache::new(BLUR_BUDGET), sources: Sources::default() }
    }
}

/// Bytes of whole-image blurs and shrinks kept for the current wallpaper, oldest dropped first.
const SOURCE_BUDGET: usize = 32 << 20;
/// Bytes of them kept through `trim_caches`.
const KEPT_SOURCES: usize = 4 << 20;

impl Sources {
    /// Keeps only the newest whole-image blurs, KEPT_SOURCES of them.
    fn trim(&mut self) {
        let mut kept = 0;
        let keep = self.sources.iter().rev().take_while(|s| {
            kept += s.1.0.data().len();
            kept <= KEPT_SOURCES
        });
        let drop = self.sources.len() - keep.count();
        self.sources.drain(..drop);
        self.shrunk.clear();
    }

    fn keep_shrunk(&mut self, size: (u32, u32), p: Pixmap) {
        self.make_room(p.data().len());
        self.shrunk.push((size, p));
    }

    fn keep_source(&mut self, bucket: i32, s: std::sync::Arc<(Pixmap, f32, f32)>) {
        self.make_room(s.0.data().len());
        self.sources.push((bucket, s));
    }

    /// Drops the oldest entries until `incoming` more bytes fit (everything, if it alone is over).
    /// Shrinks go first: losing one costs a downscale, a source a blur.
    fn make_room(&mut self, incoming: usize) {
        let used = |b: &Self| b.sources.iter().map(|s| s.1.0.data().len()).sum::<usize>() + b.shrunk.iter().map(|s| s.1.data().len()).sum::<usize>();
        while used(self) + incoming > SOURCE_BUDGET {
            if !self.shrunk.is_empty() {
                self.shrunk.remove(0);
            } else if !self.sources.is_empty() {
                self.sources.remove(0);
            } else {
                break;
            }
        }
    }
}

thread_local! {
    static BLURRED: std::cell::RefCell<Blurred> = std::cell::RefCell::new(Blurred::default());
}

/// Drops the wallpaper's whole-image blurs but the newest (a few MB at most, for a size not seen
/// before), for when nothing but the bar is on screen. What windows paint with stays: finished blurs,
/// shadows, layouts and glyphs, all bounded, would cost the next one's first frame 5-40 ms.
pub fn trim_caches() {
    BLURRED.with(|b| b.borrow_mut().sources.trim());
}

/// Fills `layer` with `img` (placed by `t`, image -> layer px) clipped to `area` and blurred by
/// `radius` layer px, cut from the image blurred once at reduced scale: blurring commutes with
/// scaling, so a crop of the shared blur scaled up is the crop blurred (the box's fade-out is
/// applied as its own blurred edge profile). False when that wouldn't be cheaper (the caller
/// blurs the layer itself).
fn cut_from_blurred(layer: &mut Pixmap, pix: tiny_skia::PixmapRef, sources: &mut Sources, t: Transform, area: Rect, radius: f32) -> bool {
    use super::image::{blur_profile, downscale};
    if t.kx != 0.0 || t.ky != 0.0 || t.sx <= 0.0 || t.sy <= 0.0 || radius <= 0.0 {
        return false;
    }
    let (iw, ih) = (pix.width(), pix.height());
    // radius in image px, in steps of an eighth of an octave: headers of slightly different sizes share a blur
    let bucket = ((radius / t.sx).log2() * 8.0).round() as i32;
    let r_img = 2f32.powf(bucket as f32 / 8.0);
    // shrunk so the blur is only a few px wide there; never bigger than a couple of layers
    let k = (r_img / 4.0).floor().max(1.0);
    let (bw, bh) = (((iw as f32 / k).ceil() as u32).max(1), ((ih as f32 / k).ceil() as u32).max(1));
    if bw as u64 * bh as u64 > 2 * layer.width() as u64 * layer.height() as u64 {
        return false;
    }
    let found = sources.sources.iter().find(|s| s.0 == bucket).map(|s| s.1.clone());
    let src = match found {
        Some(s) => s,
        None => {
            let cached = sources.shrunk.iter().find(|s| s.0 == (bw, bh)).map(|s| s.1.clone());
            let mut small = match cached {
                Some(s) => s,
                None => {
                    let Some(mut s) = Pixmap::new(bw, bh) else { return false };
                    downscale(pix.data(), iw as usize, ih as usize, s.data_mut(), bw as usize, bh as usize);
                    sources.keep_shrunk((bw, bh), s.clone());
                    s
                }
            };
            let (fx, fy) = (iw as f32 / bw as f32, ih as f32 / bh as f32);
            blur(&mut small, r_img / fx.max(fy));
            let s = std::sync::Arc::new((small, fx, fy));
            sources.keep_source(bucket, s.clone());
            s
        }
    };
    let (small, fx, fy) = (&src.0, src.1, src.2);
    let (lw, lh) = (layer.width() as usize, layer.height() as usize);
    let (sw, sh) = (small.width() as usize, small.height() as usize);
    // the box's own fade-out: its edges blurred along each axis
    let mx = blur_profile(lw, area.left(), area.right(), radius);
    let my = blur_profile(lh, area.top(), area.bottom(), radius);
    // layer px center -> blurred image px center, bilinear taps clamped to the edges
    let tap = |p: usize, s: f32, off: f32, f: f32, n: usize| {
        let v = (((p as f32 + 0.5 - off) / s) / f - 0.5).clamp(0.0, (n - 1) as f32);
        let i = v as usize;
        (i, (i + 1).min(n - 1), v - i as f32)
    };
    let xs: Vec<(usize, usize, f32)> = (0..lw).map(|x| tap(x, t.sx, t.tx, fx, sw)).collect();
    let src = small.data();
    let out = layer.data_mut();
    let mut mixed = vec![0f32; sw * 4];
    // only the columns the box's fade-out reaches (outside them the layer stays clear), branch-free
    let lo = mx.iter().position(|&v| v > 0.0).unwrap_or(lw);
    let hi = mx.iter().rposition(|&v| v > 0.0).map_or(lo, |i| i + 1);
    for (y, &wy) in my.iter().enumerate() {
        if wy <= 0.0 {
            continue;
        }
        let (y0, y1, ty) = tap(y, t.sy, t.ty, fy, sh);
        let (r0, r1) = (&src[y0 * sw * 4..(y0 + 1) * sw * 4], &src[y1 * sw * 4..(y1 + 1) * sw * 4]);
        // the two source rows mixed once (the blurred source is a few times smaller than the layer),
        // then one lerp per channel along x
        mixed.iter_mut().zip(r0.iter().zip(r1)).for_each(|(m, (&a, &b))| *m = a as f32 + (b as f32 - a as f32) * ty);
        let row = &mut out[y * lw * 4..(y + 1) * lw * 4];
        let mixed4 = mixed.as_chunks::<4>().0;
        let cols = row.as_chunks_mut::<4>().0[lo..hi].iter_mut().zip(&mx[lo..hi]).zip(&xs[lo..hi]);
        for ((px, &m), &(a, b, tx)) in cols {
            // w <= 0 rounds to 0, what the clear layer holds
            let (w, pa, pb) = (wy * m, mixed4[a], mixed4[b]);
            for ch in 0..4 {
                px[ch] = ((pa[ch] + (pb[ch] - pa[ch]) * tx) * w + 0.5) as u8;
            }
        }
    }
    true
}

/// rgba from 0-255 channels and 0-1 alpha.
pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a).unwrap_or(TRANSPARENT)
}

pub fn hex(v: u32) -> Color {
    rgba((v >> 16) as u8, (v >> 8) as u8, v as u8, 1.0)
}

pub fn alpha(c: Color, a: f32) -> Color {
    Color::from_rgba(c.red(), c.green(), c.blue(), c.alpha() * a).unwrap_or(TRANSPARENT)
}

/// An owned picture (thumbnails) with an identity that is never reused, unlike its address.
pub struct Pic {
    id: u64,
    pub pix: Pixmap,
}

impl Pic {
    pub fn new(pix: Pixmap) -> Rc<Pic> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Rc::new(Pic { id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), pix })
    }
}

impl std::ops::Deref for Pic {
    type Target = Pixmap;
    fn deref(&self) -> &Pixmap {
        &self.pix
    }
}

/// Picture source: an owned pixmap (thumbnails) or the shared shm wallpaper.
#[derive(Clone)]
pub enum Img {
    Pix(Rc<Pic>),
    Shm(Rc<super::wayland::ShmImage>),
}

impl Img {
    pub fn as_ref(&self) -> tiny_skia::PixmapRef<'_> {
        match self {
            Img::Pix(p) => p.pix.as_ref(),
            Img::Shm(s) => s.pixmap(),
        }
    }
    pub fn width(&self) -> u32 {
        self.as_ref().width()
    }
    pub fn height(&self) -> u32 {
        self.as_ref().height()
    }
    /// Identity for caches and damage: ids are unique per image (a freed image's address is not).
    fn key(&self) -> u64 {
        match self {
            Img::Pix(p) => p.id,
            Img::Shm(s) => s.id | 1 << 63,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Layer, blit, blit_layer, mul_div255, over};
    use tiny_skia::Pixmap;

    #[test]
    fn packed_math_matches_per_channel() {
        for k in 0..=255u32 {
            for v in 0..=255u32 {
                let p = v | (255 - v) << 8 | v << 16 | (255 - v) << 24;
                let want = |c: u32| (c * k + 127) / 255;
                let got = mul_div255(p, k);
                for (i, c) in [v, 255 - v, v, 255 - v].into_iter().enumerate() {
                    assert_eq!((got >> (8 * i)) & 255, want(c));
                }
            }
        }
        // opaque source replaces, transparent keeps
        assert_eq!(over(0x1234_5678, 0xff10_2030), 0xff10_2030);
        assert_eq!(over(0x1234_5678, 0), 0x1234_5678);
    }

    /// Skipping clear pixels and copying opaque runs changes nothing, wherever the layer lands.
    #[test]
    fn layer_blit_matches_blending_every_pixel() {
        let (w, h) = (23u32, 9u32);
        let mut src = Pixmap::new(w, h).unwrap();
        for (i, px) in src.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % w as usize, i / w as usize);
            // clear margins, an opaque middle with a translucent hole, translucent edges
            let a: u8 = match x {
                0..3 => 0,
                3..6 => 90,
                10 if y % 3 == 0 => 128,
                6..18 => 255,
                18..20 => 40,
                _ => 0,
            };
            let c = (i * 37 % 256) as u8;
            *px = [c.min(a), (c / 2).min(a), (255 - c).min(a), a];
        }
        let layer = Layer::new(src.clone());
        let mut base = Pixmap::new(30, 14).unwrap();
        base.data_mut().iter_mut().enumerate().for_each(|(i, v)| *v = (i * 53 % 256) as u8 | 0x80);
        for (x, y) in [(0, 0), (4, 3), (-5, -2), (20, 10), (-30, 0), (12, -8)] {
            let (mut want, mut got) = (base.clone(), base.clone());
            blit(&mut want.as_mut(), src.as_ref(), x, y, 1.0);
            blit_layer(&mut got.as_mut(), &layer, x, y);
            assert!(want.data() == got.data(), "at {x},{y}");
        }
    }

    /// A 5px gap at scale 1.5 ends on the pixel sway's own border does (7.5 rounds up).
    #[test]
    fn half_pixel_edges_round_like_sway() {
        use super::{Color, Rect, Transform, fill_rect};
        let mut pm = Pixmap::new(75, 75).unwrap();
        let r = Rect::from_ltrb(5.0, 5.0, 45.0, 45.0).unwrap();
        fill_rect(&mut pm.as_mut(), r, Color::WHITE, Transform::from_scale(1.5, 1.5));
        let on = |x: u32, y: u32| pm.pixel(x, y).unwrap().alpha() == 255;
        assert!(!on(7, 30) && on(8, 30) && on(67, 30) && !on(68, 30));
        assert!(!on(30, 7) && on(30, 8) && on(30, 67) && !on(30, 68));
    }

    /// A fractional natural width (text) still leaves an expanding child flush with its box's end.
    #[test]
    fn expander_fills_fractional_remainder() {
        use super::{Node, Style};
        let kid = Node::hbox(Style { min_width: 100.4, ..Style::default() }, 0.0, vec![]).expand(true, false);
        let mut row = Node::hbox(Style::default(), 0.0, vec![kid]);
        row.allocate(0.0, 0.0, 300.0, 10.0);
        assert_eq!(row.children[0].rect.right(), 300.0);
    }
}
