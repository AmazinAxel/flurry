// Named windows (toggled by name), per-monitor instances, focus chains with GTK-like arrow
// navigation, and redraw-on-state-change wiring.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use tiny_skia::Rect;

use super::node::Node;
use super::state::State;
use super::wayland::{self, Anchor, KeyEvent, Keymode, Layer, PointerEvent, Surface};
use wayland_client::Proxy;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_output::WlOutput;

#[derive(Clone)]
pub struct Spec {
    pub name: &'static str,
    pub layer: Layer,
    pub anchor: Anchor,
    pub keymode: Keymode,
    pub exclusive: i32,
    /// rgba dim behind content
    pub dim: Option<[f32; 4]>,
    pub input: bool,
    pub per_monitor: bool,
    /// content in a subsurface the compositor moves: `Win::slide` animates without repainting.
    /// Such windows flash often, so their surfaces stay mapped while hidden (`Surface::park`) and
    /// exist from the start on every wanted output: a show is one commit, no configure round trip
    pub slide: bool,
    pub width: u32,
    pub height: u32,
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            name: "",
            layer: Layer::Overlay,
            anchor: Anchor::empty(),
            keymode: Keymode::None,
            exclusive: 0,
            dim: None,
            input: true,
            per_monitor: false,
            slide: false,
            width: 0,
            height: 0,
        }
    }
}

/// Builds the window's tree; gets the focused node's id.
pub type Build = Rc<dyn Fn(Option<&str>) -> Node>;
pub type KeyHandler = Rc<dyn Fn(&KeyEvent)>;

pub struct Win {
    pub spec: RefCell<Spec>,
    build: Build,
    /// keyed by output (None: a window that isn't per monitor, opened before any output was active)
    surfaces: RefCell<Vec<(Option<ObjectId>, Rc<Surface>)>>,
    pub focus: RefCell<Option<String>>,
    /// id'd nodes of the last render: id, rect, focusable
    rects: RefCell<Vec<(String, Rect, bool)>>,
    key: RefCell<Option<KeyHandler>>,
    pointer: RefCell<Option<Rc<dyn Fn(PointerEvent)>>>,
    on_show: RefCell<Vec<Rc<dyn Fn()>>>,
    pub visibility: State<bool>,
    image: RefCell<Option<Rc<wayland::ShmImage>>>,
    /// frees the surfaces of a window hidden for a while
    reap: Cell<Option<super::runtime::Timer>>,
}

/// Hidden this long, a window's surfaces and buffers are freed (showing it again then builds a
/// first frame, as at startup).
const REAP_MS: u64 = 60_000;

thread_local! {
    static WINDOWS: RefCell<HashMap<&'static str, Rc<Win>>> = RefCell::default();
    /// the output of the surface whose tree is being built (None: the compositor picks)
    static BUILDING_OUTPUT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Another client mapped a surface on the same layer (the sideview): the surfaces hidden dim windows
/// keep would stack under it, so they go, and the next show stacks (and dims) above it.
pub fn drop_hidden_dims() {
    let hidden: Vec<Rc<Win>> = WINDOWS.with(|w| w.borrow().values().filter(|w| !w.visible() && w.spec.borrow().dim.is_some()).cloned().collect());
    for w in hidden {
        if let Some(t) = w.reap.take() {
            t.cancel();
        }
        drop(w.surfaces.take());
    }
}

/// While a window builds: the name of the output its surface is on.
pub fn building_output() -> Option<String> {
    BUILDING_OUTPUT.with(|b| b.borrow().clone())
}

pub fn get(name: &str) -> Option<Rc<Win>> {
    WINDOWS.with(|w| w.borrow().get(name).cloned())
}

pub fn toggle(name: &str) {
    if let Some(w) = get(name) {
        w.set_visible(!w.visible());
    }
}

/// Redraws every shown window (state they all read, like the wallpaper, changed).
pub fn redraw_all() {
    let all: Vec<Rc<Win>> = WINDOWS.with(|w| w.borrow().values().filter(|w| w.visible()).cloned().collect());
    for w in all {
        w.redraw();
    }
}

pub fn set_visible(name: &str, v: bool) {
    if let Some(w) = get(name) {
        w.set_visible(v);
    }
}

impl Win {
    pub fn new(spec: Spec, build: impl Fn(Option<&str>) -> Node + 'static) -> Rc<Win> {
        let w = Rc::new(Win {
            spec: RefCell::new(spec.clone()),
            build: Rc::new(build),
            surfaces: RefCell::default(),
            focus: RefCell::default(),
            rects: RefCell::default(),
            key: RefCell::default(),
            pointer: RefCell::default(),
            on_show: RefCell::default(),
            visibility: State::new(false),
            image: RefCell::default(),
            reap: Cell::new(None),
        });
        if spec.per_monitor {
            let weak = Rc::downgrade(&w);
            wayland::on_outputs(move || {
                if let Some(w) = weak.upgrade() {
                    w.sync_outputs();
                }
            });
        }
        WINDOWS.with(|m| m.borrow_mut().insert(spec.name, w.clone()));
        // slide windows are made parked up front: even the first show is one commit
        if spec.slide {
            w.sync_outputs();
        }
        w
    }

    pub fn visible(&self) -> bool {
        self.visibility.peek()
    }

    pub fn set_visible(self: &Rc<Self>, v: bool) {
        if self.visible() == v {
            return;
        }
        // first, so everything below (and anything it calls back into) sees the new state
        self.visibility.set(v);
        if let Some(t) = self.reap.take() {
            t.cancel();
        }
        if v {
            let on_show = self.on_show.borrow().clone();
            for f in on_show {
                f();
            }
            // kept from the last show: back up with their last frame, repainting only what changed;
            // one kept on another output than the active one goes (the window opens where the user is)
            let wanted = self.wanted();
            self.surfaces.borrow_mut().retain(|(k, s)| s.alive() && wanted.iter().any(|(w, _)| w == k));
            for s in self.surfaces() {
                if s.parked() { s.unpark() } else { s.remap() }
            }
            self.sync_outputs();
        } else {
            for s in self.surfaces() {
                if self.spec.borrow().slide { s.park() } else { s.unmap() }
            }
            // parked surfaces stay: freeing them would bring back the map round trip on the next show
            if self.spec.borrow().slide {
                return;
            }
            let weak = Rc::downgrade(self);
            self.reap.set(Some(super::runtime::timeout(REAP_MS, move || {
                if let Some(w) = weak.upgrade() {
                    w.reap.set(None);
                    if !w.visible() {
                        let gone = w.surfaces.take();
                        drop(gone);
                        // the last hidden window gone and nothing modal (keys, a dim) up, only the bar: the
                        // caches go too (never while another hidden window could reopen on them)
                        let busy = |w: &Win| {
                            if w.visible() {
                                w.spec.borrow().keymode != Keymode::None || w.spec.borrow().dim.is_some()
                            } else {
                                !w.spec.borrow().slide && !w.surfaces.borrow().is_empty()
                            }
                        };
                        if !WINDOWS.with(|ws| ws.borrow().values().any(|w| busy(w))) {
                            super::node::trim_caches();
                        }
                    }
                }
            })));
        }
    }

    /// Lays a hidden dialog out as its next show will on each output: its text is shaped and its
    /// wallpaper blurs noted (`wallpaper::warm_blurs` makes them). `paint`: glyphs and shadows too.
    pub fn rehearse(&self, paint: bool) {
        if self.visible() {
            return;
        }
        for o in wayland::outputs() {
            wayland::rehearse(&mut (self.build)(None), &o, paint);
        }
    }

    /// The surfaces, collected: what's called on them may call back into the window.
    fn surfaces(&self) -> Vec<Rc<Surface>> {
        self.surfaces.borrow().iter().map(|(_, s)| s.clone()).collect()
    }

    pub fn show(self: &Rc<Self>) {
        self.set_visible(true);
    }
    pub fn hide(self: &Rc<Self>) {
        self.set_visible(false);
    }

    pub fn on_show(&self, f: impl Fn() + 'static) {
        self.on_show.borrow_mut().push(Rc::new(f));
    }
    pub fn on_key(&self, f: impl Fn(&KeyEvent) + 'static) {
        *self.key.borrow_mut() = Some(Rc::new(f));
    }
    pub fn on_pointer(&self, f: impl Fn(PointerEvent) + 'static) {
        *self.pointer.borrow_mut() = Some(Rc::new(f));
    }

    /// The outputs the window shows on: every one when per monitor, else the active (focused) one
    /// (None: the compositor picks, while no output is known to be active).
    fn wanted(&self) -> Vec<(Option<ObjectId>, Option<WlOutput>)> {
        if self.spec.borrow().per_monitor {
            wayland::outputs().into_iter().map(|o| (Some(o.wl.id()), Some(o.wl))).collect()
        } else {
            match wayland::active_output() {
                Some(o) => vec![(Some(o.wl.id()), Some(o.wl))],
                None => vec![(None, None)],
            }
        }
    }

    /// The window's surfaces matched to the outputs it wants. Shown: new ones map. Hidden: only a
    /// slide window keeps (and makes) any, parked, so a monitor plugged in meanwhile shows it with
    /// one commit too.
    fn sync_outputs(self: &Rc<Self>) {
        let spec = self.spec.borrow().clone();
        if !self.visible() && !spec.slide {
            return;
        }
        let wanted = self.wanted();
        self.surfaces.borrow_mut().retain(|(k, s)| s.alive() && wanted.iter().any(|(w, _)| w == k));
        for (key, output) in wanted {
            if self.surfaces.borrow().iter().any(|(k, _)| *k == key) {
                continue;
            }
            let surface = Rc::new(self.create(&spec, output.as_ref()));
            if !self.visible() {
                surface.park();
            }
            self.surfaces.borrow_mut().push((key, surface));
        }
    }

    fn create(self: &Rc<Self>, spec: &Spec, output: Option<&WlOutput>) -> Surface {
        let weak = Rc::downgrade(self);
        let name = output.and_then(|o| wayland::outputs().into_iter().find(|x| x.wl == *o)).map(|o| o.name);
        let build: wayland::BuildFn = Rc::new(move || {
            let Some(win) = weak.upgrade() else { return Node::label(Default::default(), "") };
            // cloned, not borrowed: the build may grab focus
            let focus = win.focus.borrow().clone();
            BUILDING_OUTPUT.with(|b| b.replace(name.clone()));
            let node = (win.build)(focus.as_deref());
            BUILDING_OUTPUT.with(|b| b.replace(None));
            node
        });
        let s = Surface::layer(spec, output, build);
        if let Some(img) = self.image.borrow().clone() {
            s.set_image(img);
        }
        if !spec.per_monitor {
            // closed by the compositor: hidden, so the next show maps a new one (per-monitor
            // surfaces follow their outputs instead)
            let weak = Rc::downgrade(self);
            s.on_closed(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_visible(false);
                }
            });
        }
        let weak = Rc::downgrade(self);
        s.on_key(move |ev| {
            if let Some(w) = weak.upgrade() {
                let h = w.key.borrow().clone();
                if let Some(h) = h {
                    h(ev);
                }
            }
        });
        let weak = Rc::downgrade(self);
        s.on_pointer(move |ev| {
            if let Some(w) = weak.upgrade() {
                let h = w.pointer.borrow().clone();
                if let Some(h) = h {
                    h(ev);
                }
            }
        });
        let weak = Rc::downgrade(self);
        s.after_render(move |node| {
            if let Some(w) = weak.upgrade() {
                let mut rects = w.rects.take();
                rects.clear();
                collect(node, &mut rects);
                *w.rects.borrow_mut() = rects;
            }
        });
        s
    }

    /// The surface whose commits `after_commit`/`on_commit` wait on: none while hidden (no frame
    /// is coming).
    fn committing(&self) -> Option<Rc<Surface>> {
        if !self.visible() {
            return None;
        }
        self.surfaces.borrow().iter().map(|(_, s)| s).find(|s| s.alive()).cloned()
    }

    /// Runs `f` once the first surface's next frame has gone out (right away when not shown).
    pub fn after_commit(&self, f: impl FnOnce() + 'static) {
        match self.committing() {
            Some(s) => s.after_commit(f),
            None => super::runtime::idle(f),
        }
    }

    /// Runs `f` right after the first surface's next commit, ahead of the flush.
    pub fn on_commit(&self, f: impl FnOnce() + 'static) {
        match self.committing() {
            Some(s) => s.on_commit(f),
            None => super::runtime::idle(f),
        }
    }

    /// Surfaces stay undrawn until `release`.
    pub fn hold(&self) {
        self.surfaces.borrow().iter().for_each(|(_, s)| s.hold());
    }
    pub fn release(&self) {
        self.surfaces().iter().for_each(|s| s.release());
    }

    /// Moves every surface's content by `o` logical px with its next render (`redraw_now` after it).
    pub fn set_offset_on_render(&self, o: (i32, i32)) {
        for s in self.surfaces() {
            s.set_offset_on_render(o);
        }
    }

    /// Slides every surface's content by the offsets `step` returns, frame by frame, without
    /// repainting, until it returns None; `done` runs once the content has left a surface.
    pub fn slide(&self, step: impl Fn() -> Option<(i32, i32)> + 'static, done: impl Fn() + 'static) {
        let step: wayland::SlideStep = Rc::new(step);
        let done: Rc<dyn Fn()> = Rc::new(done);
        for s in self.surfaces() {
            s.slide(step.clone(), done.clone());
        }
    }

    /// `set_visible`, redrawing a window that stays shown: showing builds a fresh tree itself, so a
    /// redraw on top would throw that one away and build again, and a hidden one has nothing to draw.
    pub fn show_redraw(self: &Rc<Self>, v: bool) {
        if self.visible() != v {
            self.set_visible(v);
        } else if v {
            self.redraw();
        }
    }

    pub fn redraw(&self) {
        for (_, s) in self.surfaces.borrow().iter() {
            s.redraw();
        }
    }

    /// Whether every surface holds the prepared frame `key`.
    pub fn is_ready(&self, key: u64) -> bool {
        self.surfaces.borrow().iter().all(|(_, s)| s.is_ready(key))
    }

    /// Paints one surface's missing frame `key` ahead (what the window builds now), hidden or
    /// not; false when none was missing.
    pub fn prepare(&self, key: u64) -> bool {
        let missing = self.surfaces().into_iter().find(|s| !s.is_ready(key));
        if let Some(s) = &missing {
            s.prepare(key);
        }
        // one that can't be prepared now isn't tried forever
        missing.is_some_and(|s| s.is_ready(key))
    }

    pub fn keep_ready(&self, keys: &[u64]) {
        self.surfaces.borrow().iter().for_each(|(_, s)| s.keep_ready(keys));
    }

    /// The next render puts up the prepared frame `key`.
    pub fn arm(&self, key: u64) {
        self.surfaces.borrow().iter().for_each(|(_, s)| s.arm(key));
    }

    pub fn render_now(&self) {
        self.surfaces().iter().for_each(|s| s.render_now());
    }

    pub fn redraw_now(&self) {
        for (_, s) in self.surfaces.borrow().iter() {
            s.redraw_now();
        }
    }

    /// Redraws whenever `state` changes.
    pub fn watch<T: Clone + PartialEq + 'static>(self: &Rc<Self>, state: &State<T>) {
        let weak = Rc::downgrade(self);
        state.subscribe(move || {
            if let Some(w) = weak.upgrade()
                && w.visible()
            {
                w.redraw();
            }
        });
    }

    pub fn set_keymode(&self, k: Keymode) {
        self.spec.borrow_mut().keymode = k;
        for (_, s) in self.surfaces.borrow().iter() {
            s.set_keymode(k);
        }
    }

    pub fn grab_focus(&self, id: &str) {
        *self.focus.borrow_mut() = Some(id.to_string());
        self.redraw();
    }

    pub fn focused(&self) -> Option<String> {
        self.focus.borrow().clone()
    }

    pub fn focusables(&self) -> Vec<(String, Rect)> {
        self.rects.borrow().iter().filter(|r| r.2).map(|(id, r, _)| (id.clone(), *r)).collect()
    }

    /// GTK child_focus with a direction: nearest focusable that way; returns false at the edge.
    pub fn child_focus(&self, dir: Dir) -> bool {
        let list = self.focusables();
        // nothing focused, or the focused node gone from the tree: start at the first
        let Some(&(_, cr)) = self.focused().and_then(|cur| list.iter().find(|(id, _)| *id == cur)) else {
            if let Some((id, _)) = list.first() {
                self.grab_focus(&id.clone());
                return true;
            }
            return false;
        };
        match pick(&list, cr, dir) {
            Some(id) => {
                self.grab_focus(&id);
                true
            }
            None => false,
        }
    }

    /// Arrow navigation with wrap-around.
    pub fn wrap_focus(&self, dir: Dir) {
        if self.child_focus(dir) {
            return;
        }
        // at the edge: the farthest focusable the other way
        let list = self.focusables();
        let Some(cur) = self.focused() else { return };
        let Some(mut at) = list.iter().find(|(id, _)| *id == cur).map(|&(_, r)| r) else { return };
        let mut far = None;
        for _ in 0..list.len() {
            let Some(id) = pick(&list, at, dir.opposite()) else { break };
            at = list.iter().find(|(i, _)| *i == id).map_or(at, |&(_, r)| r);
            far = Some(id);
        }
        if let Some(id) = far {
            self.grab_focus(&id);
        }
    }

    /// Tab / Shift+Tab: next or previous focusable in tree order, wrapping around (GTK focus chain).
    pub fn focus_step(&self, forward: bool) -> bool {
        let list = self.focusables();
        if list.is_empty() {
            return false;
        }
        let cur = self.focused().and_then(|f| list.iter().position(|(id, _)| *id == f));
        let n = list.len();
        let next = match (cur, forward) {
            (None, true) => 0,
            (None, false) => n - 1,
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
        };
        self.grab_focus(&list[next].0.clone());
        true
    }

    /// Layout rect of node `id` from the last render.
    pub fn rect_of(&self, id: &str) -> Option<Rect> {
        self.rects.borrow().iter().find(|(i, _, _)| i == id).map(|(_, r, _)| *r)
    }

    /// Shows a shared image on every surface (wallpaper) instead of a rendered tree.
    pub fn set_image(&self, img: Rc<wayland::ShmImage>) {
        *self.image.borrow_mut() = Some(img.clone());
        for s in self.surfaces() {
            s.set_image(img.clone());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

impl Dir {
    pub fn opposite(self) -> Dir {
        match self {
            Dir::Up => Dir::Down,
            Dir::Down => Dir::Up,
            Dir::Left => Dir::Right,
            Dir::Right => Dir::Left,
        }
    }
}

/// All id'd nodes with their rects and whether they're focusable, in tree order (scrolled-out rows
/// included, so they stay navigable).
fn collect(n: &Node, rects: &mut Vec<(String, Rect, bool)>) {
    if !n.visible {
        return;
    }
    if let Some(id) = &n.id {
        rects.push((id.clone(), n.rect, n.focusable));
    }
    for c in &n.children {
        collect(c, rects);
    }
}

/// GTK's directional focus: candidates entirely past the current widget in `dir`, preferring those
/// overlapping it on the other axis, then the closest.
fn pick(list: &[(String, Rect)], cur: Rect, dir: Dir) -> Option<String> {
    let (cx, cy) = (cur.x() + cur.width() / 2.0, cur.y() + cur.height() / 2.0);
    list.iter()
        .filter(|(_, r)| match dir {
            Dir::Up => r.bottom() <= cur.top() + 0.5,
            Dir::Down => r.top() >= cur.bottom() - 0.5,
            Dir::Left => r.right() <= cur.left() + 0.5,
            Dir::Right => r.left() >= cur.right() - 0.5,
        })
        .map(|(id, r)| {
            let (x, y) = (r.x() + r.width() / 2.0, r.y() + r.height() / 2.0);
            let (main, cross, overlap) = match dir {
                Dir::Up | Dir::Down => ((y - cy).abs(), (x - cx).abs(), r.left() < cur.right() && r.right() > cur.left()),
                Dir::Left | Dir::Right => ((x - cx).abs(), (y - cy).abs(), r.top() < cur.bottom() && r.bottom() > cur.top()),
            };
            (id, (!overlap, main, cross))
        })
        .min_by(|a, b| a.1.0.cmp(&b.1.0).then(a.1.1.total_cmp(&b.1.1)).then(a.1.2.total_cmp(&b.1.2)))
        .map(|(id, _)| id.clone())
}
