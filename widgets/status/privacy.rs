// Privacy indicator: a small red card in each output's top-right corner while another program
// records the microphone, a camera or the screen (`lib/privacy.rs`), naming the apps. Made on the
// first capture; never takes input.

use std::cell::RefCell;
use std::rc::Rc;

use crate::lib::privacy::{Kind, captures, summary};
use crate::lib::style::*;
use crate::ui::node::{Align, Node, Sides};
use crate::ui::wayland::{Anchor, Layer};
use crate::ui::window::{Spec, Win};

/// Longest card text (app names are cut).
const MAX_CHARS: usize = 48;

thread_local! {
    static WIN: RefCell<Option<Rc<Win>>> = const { RefCell::new(None) };
}

/// The icon for what is captured: the microphone, or the warning sign for video and the screen.
pub fn icon(kind: Kind) -> &'static str {
    match kind {
        Kind::Audio => "mic",
        Kind::Video | Kind::Screen => "warning",
    }
}

fn card() -> Node {
    let base = window();
    let Some((kind, apps)) = summary() else { return Node::vbox(base.inherit(), 0.0, vec![]) };
    let mut s = base.inherit();
    s.margin = Sides::all(SWAY_GAP);
    s.background = Some(red());
    s.padding = Sides::vh(SPACE_S, SPACE_M);
    s.color = light1();
    s.font.size = 16.0;
    s.font.weight = 700;
    let what = match kind {
        Kind::Audio => "mic",
        Kind::Video => "video",
        Kind::Screen => "screen",
    };
    let mut text = if apps.is_empty() { what.to_string() } else { format!("{what}: {apps}") };
    if text.chars().count() > MAX_CHARS {
        text = text.chars().take(MAX_CHARS - 1).chain(['…']).collect();
    }
    let label = Node::label(s.inherit(), text).align(Align::Center, Align::Center);
    Node::hbox(s.clone(), SPACE_S, vec![Node::icon(s.inherit(), icon(kind), 20.0).align(Align::Center, Align::Center), label])
}

/// Shows (making it on first use) or hides the indicator for the current captures.
pub fn update() {
    let on = captures().with(|l| !l.is_empty());
    let w = WIN.with(|w| w.borrow().clone());
    let w = match w {
        Some(w) => w,
        None if !on => return,
        None => {
            let spec = Spec { name: "privacy", anchor: Anchor::Top | Anchor::Right, layer: Layer::Overlay, input: false, per_monitor: true, ..Default::default() };
            let w = Win::new(spec, |_| card());
            WIN.with(|x| *x.borrow_mut() = Some(w.clone()));
            w
        }
    };
    w.show_redraw(on);
}
