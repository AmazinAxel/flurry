// Privacy indicator: a small red card in each output's bottom-right corner (notifications have the
// top one) while something records audio or the screen (`lib/privacy.rs`), marking the strongest. Made on
// the first capture; never takes input.

use std::cell::RefCell;
use std::rc::Rc;

use crate::lib::privacy::{Kind, capture};
use crate::lib::style::*;
use crate::ui::node::{Align, Node, Sides, Style};
use crate::ui::wayland::{Anchor, Layer};
use crate::ui::window::{Spec, Win};

thread_local! {
    static WIN: RefCell<Option<Rc<Win>>> = const { RefCell::new(None) };
}

/// The mark for a kind in `s`'s color, `size` big: an icon, or the recording square (as big as the 14 of 16 units icons draw in).
pub fn mark(s: &Style, kind: Kind, size: f32) -> Node {
    let name = match kind {
        Kind::Audio => "mic",
        Kind::Screen => "copy",
        Kind::Recording => {
            let mut sq = s.inherit();
            sq.background = Some(s.color);
            let sq = Node::hbox(sq, 0.0, vec![]).size(size * 0.875, size * 0.875).align(Align::Center, Align::Center).expand(true, false);
            return Node::hbox(s.inherit(), 0.0, vec![sq]).size(size, size);
        }
    };
    Node::icon(s.inherit(), name, size)
}

fn card() -> Node {
    let mut s = window().inherit();
    s.margin = Sides::all(SWAY_GAP);
    s.background = Some(red());
    s.padding = Sides::all(SPACE_S);
    s.color = light1();
    let icon = capture().peek().map(|k| mark(&s, k, 32.0).align(Align::Center, Align::Center));
    Node::hbox(s, 0.0, icon.into_iter().collect())
}

/// Shows (making it on first use) or hides the indicator for the current capture.
pub fn update() {
    let on = capture().peek().is_some();
    let w = WIN.with(|w| w.borrow().clone());
    let w = match w {
        Some(w) => w,
        None if !on => return,
        None => {
            let spec = Spec { name: "privacy", anchor: Anchor::Bottom | Anchor::Right, layer: Layer::Overlay, input: false, per_monitor: true, ..Default::default() };
            let w = Win::new(spec, |_| card());
            WIN.with(|x| *x.borrow_mut() = Some(w.clone()));
            w
        }
    };
    w.show_redraw(on);
}
