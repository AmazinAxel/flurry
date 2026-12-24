// Workspace flash on workspace change.

use std::cell::Cell;
use std::collections::BTreeSet;

use crate::lib::outTransition::Flash;
use crate::lib::style::*;
use crate::lib::sway;
use std::rc::Rc;

use tiny_skia::{Color, FillRule, Paint, PathBuilder, PixmapMut, Rect, Transform};

use crate::ui::node::{Align, Kind, Node, Sides, Style, hash};
use crate::ui::runtime;
use crate::ui::state::global_state;
use crate::ui::wayland::Anchor;
use crate::ui::window::{Spec, Win};

global_state! {
    pub fn focused() -> i64 = 0;
    fn occupied() -> BTreeSet<i64> = BTreeSet::new();
    fn scratchpad() -> usize = 0;
}

thread_local! {
    /// window size for a scratchpad count: the largest column (focus on one, all occupied)
    static SIZE: Cell<Option<(usize, (f32, f32))>> = const { Cell::new(None) };
    /// queued for the next idle pass: (full GET_WORKSPACES, focus flash with the scratchpad count)
    static QUEUED: Cell<Option<(bool, bool)>> = const { Cell::new(None) };
    /// windows came, went or moved since the last tree read: the next flash reads it first
    static STALE: Cell<bool> = const { Cell::new(false) };
    /// bumped by every focus event: a reply asked for before one is older than it
    static FOCUS_SEQ: Cell<u64> = const { Cell::new(0) };
}

/// Focused from GET_WORKSPACES; occupied (workspaces holding windows, so an empty one visible on
/// another monitor isn't) and the scratchpad count from GET_TREE. Both land later: a flash that is
/// up by then redraws.
fn update() {
    let seq = FOCUS_SEQ.get();
    sway::workspaces(move |list| {
        if let Some(list) = list.filter(|_| FOCUS_SEQ.get() == seq) {
            focused().set(list.arr().iter().find(|w| w.get("focused").bool() == Some(true)).and_then(|w| w.get("num").int()).unwrap_or(0));
        }
    });
    STALE.set(false);
    sway::tree(|tree| {
        if let Some(tree) = tree {
            count_windows(&tree);
        }
    });
}

fn count_windows(tree: &crate::lib::json::Json) {
    let workspaces = || tree.get("nodes").arr().iter().flat_map(|o| o.get("nodes").arr());
    occupied().set(
        workspaces()
            .filter(|w| !w.get("nodes").arr().is_empty() || !w.get("floating_nodes").arr().is_empty())
            .filter_map(|w| w.get("num").int())
            .filter(|n| (1..=9).contains(n))
            .collect(),
    );
    let scratch = workspaces().find(|w| w.get("name").str() == Some("__i3_scratch")).map_or(0, |w| w.get("floating_nodes").arr().len());
    scratchpad().set(scratch);
}

/// Applies what the event says itself (focus, a workspace created or emptied); anything else
/// re-reads the list. Returns whether the list must be re-read.
fn apply_event(ev: &crate::lib::json::Json) -> bool {
    let num = |k: &str| ev.get(k).get("num").int();
    let slot = |k: &str| num(k).filter(|n| (1..=9).contains(n));
    let change = ev.get("change").str();
    match change {
        Some("focus") => {
            FOCUS_SEQ.set(FOCUS_SEQ.get() + 1);
            focused().set(num("current").unwrap_or(0));
            false
        }
        // a new workspace is empty
        Some("init") => false,
        Some("empty") => {
            if let Some(n) = slot("current") {
                occupied().update(|o| o.remove(&n));
            }
            false
        }
        Some("urgent") => false,
        _ => true,
    }
}

fn column(base: &Style, focused: i64, occupied: &BTreeSet<i64>) -> Node {
    let mut col = status_element(base);
    col.padding = Sides::vh(SPACE_S, 0.0);
    col.margin = Sides::trbl(SWAY_GAP, SPACE_L, SPACE_L, SWAY_GAP);
    let mut kids: Vec<Node> = (1..=9)
        .map(|id| {
            let s = Style { margin: Sides::vh(2.0, SPACE_M), ..base.inherit() };
            let color = if focused == id {
                blue2()
            } else if occupied.contains(&id) {
                dark4()
            } else {
                dark2()
            };
            diamond(s, color)
        })
        .collect();
    let count = scratchpad().peek();
    let mut l = base.inherit();
    l.opacity = 0.5;
    l.margin = Sides::vh(SPACE_S, SPACE_M);
    kids.push(Node::label(l, count.to_string()).show(count > 0));
    Node::vbox(col, 0.0, kids)
}

pub fn workspaces() {
    let flash = Flash::new(400, 150.0);
    let f = flash.clone();
    let w = Win::new(Spec { name: "workspaces", anchor: Anchor::Top | Anchor::Left, per_monitor: true, slide: true, ..Default::default() }, move |_| {
        let base = window();
        let focused = focused().peek();
        let n = column(&base, focused, &occupied().peek());
        // the surface keeps its largest size (focus on one, all occupied) and the slide only moves
        // content inside it: resizing the layer per frame or per switch took compositor round trips
        let count = scratchpad().peek();
        let (w, h) = match SIZE.with(Cell::get) {
            Some((c, size)) if c == count => size,
            _ => {
                let full = column(&base, 1, &(1..=9).collect());
                let size = (full.measure_w().1 + full.style.margin.h(), full.measure_h(f32::MAX).1 + full.style.margin.v());
                SIZE.with(|s| s.set(Some((count, size))));
                size
            }
        };
        let n = n.align(Align::Start, Align::Start);
        // SLIDE_RIGHT revealer hiding: content slides left out of the window
        f.set_slide(-(w + SPACE_L), 0.0);
        Node::hbox(base.inherit(), 0.0, vec![n]).size(w, h).align(Align::Start, Align::Start)
    });
    w.watch(&focused());
    w.watch(&occupied());
    w.watch(&scratchpad());
    // a burst of events (a workspace switch sends several) is one read on the next idle pass
    sway::subscribe(&["workspace", "window"], move |ev| {
        // window events carry the container, workspace events don't; windows opening, closing or
        // moving change which workspaces hold any (and the scratchpad)
        let (full, focus) = if ev.get("container").get("id").int().is_some() {
            if matches!(ev.get("change").str(), Some("new" | "move" | "close" | "floating")) {
                STALE.set(true);
            }
            return;
        } else {
            (apply_event(ev), ev.get("change").str() == Some("focus"))
        };
        let queued = QUEUED.with(Cell::get);
        QUEUED.with(|q| q.set(Some(queued.map_or((full, focus), |(a, b)| (a || full, b || focus)))));
        if queued.is_some() {
            return;
        }
        let (flash, w) = (flash.clone(), w.clone());
        runtime::idle(move || {
            let Some((full, focus)) = QUEUED.with(Cell::take) else { return };
            if full || focus && STALE.get() {
                update();
            }
            if focus {
                flash.show(&w);
            }
        });
    });
    update();
}

/// A 34px square tile (about the area of the old 26px square) drawn as a diamond: a square standing on its corner reads the same in a tall
/// narrow column, where a flat one looks stretched
fn diamond(style: Style, color: Color) -> Node {
    const SIZE: f32 = 34.0;
    let key = Some(hash(&[color.red(), color.green(), color.blue(), color.alpha()].map(f32::to_bits)));
    let paint = Rc::new(move |pm: &mut PixmapMut, r: Rect, ts: Transform| {
        let (cx, cy, h) = (r.x() + r.width() / 2.0, r.y() + r.height() / 2.0, r.width().min(r.height()) / 2.0);
        let mut pb = PathBuilder::new();
        pb.move_to(cx, cy - h);
        pb.line_to(cx + h, cy);
        pb.line_to(cx, cy + h);
        pb.line_to(cx - h, cy);
        pb.close();
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            pm.fill_path(&path, &paint, FillRule::Winding, ts, None);
        }
    });
    Node::new(Kind::Custom { width: SIZE, height: SIZE, key, paint }, style)
}
