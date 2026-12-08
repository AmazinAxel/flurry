// Indicator header (off icon, or left icon + scan) + scrolling device list shared by bluetooth and wifi.

use std::cell::RefCell;

use crate::lib::style::*;
use crate::ui::node::{Align, Node, Sides, Style};

pub struct DeviceMenu<'a> {
    pub base: &'a Style,
    pub powered: bool,
    /// shown large while powered off
    pub power_icon: &'static str,
    pub scanning: bool,
    pub focus: Option<&'a str>,
    pub rows: Vec<Node>,
    /// display-only icon at the header's left (shown while powered)
    pub left: Option<Node>,
}

/// `#asideStatus button` with active / focus states; dimmed only while a connection is in progress.
pub fn aside_button(base: &Style, active: bool, connecting: bool, focused: bool) -> Style {
    let mut s = frosted(button(base));
    s.margin = Sides::all(SPACE_S);
    if active || connecting {
        s = button_active(s);
    }
    if focused {
        s = focus_outline(s);
    }
    if connecting {
        s.opacity = 0.35;
    }
    s
}

/// A list row: one outline width from the next, so a focused row's outline touches its neighbor.
pub fn aside_row(base: &Style, active: bool, connecting: bool, focused: bool) -> Style {
    let mut s = aside_button(base, active, connecting, focused);
    s.margin = Sides::trbl(0.0, SPACE_S, BORDER, SPACE_S);
    s
}

/// What closes a device row: a lock or battery level, a pairing code.
pub enum Trailing {
    None,
    Icon(&'static str),
    Label(String),
}

/// Icon (if any), name and trailing part on one row, focusable as `id`.
pub fn device_row(s: Style, id: String, icon: Option<&'static str>, name: String, trailing: Trailing) -> Node {
    let mut kids: Vec<Node> = icon.map(|i| Node::icon(s.inherit(), i, 16.0)).into_iter().collect();
    kids.push(Node::label(s.inherit(), name).xalign(0.0).expand(true, false).ellipsize());
    match trailing {
        Trailing::None => {}
        Trailing::Icon(i) => kids.push(Node::icon(s.inherit(), i, 16.0)),
        Trailing::Label(t) => kids.push(Node::label(s.inherit(), t).align(Align::End, Align::Fill)),
    }
    Node::hbox(s.clone(), 0.0, vec![Node::hbox(s.inherit(), SPACE_M, kids).expand(true, false).align(Align::Fill, Align::Center)]).expand(true, false).focusable(id)
}

/// The last focused row of a menu, by the key after its id prefix ("wifi:", "bt:").
pub struct FocusMemory {
    prefix: &'static str,
    last: RefCell<Option<String>>,
}

impl FocusMemory {
    pub const fn new(prefix: &'static str) -> Self {
        Self { prefix, last: RefCell::new(None) }
    }
    pub fn row_id(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }
    pub fn key<'a>(&self, id: &'a str) -> Option<&'a str> {
        id.strip_prefix(self.prefix)
    }
    pub fn on_focus(&self, id: &str) {
        if let Some(k) = self.key(id) {
            *self.last.borrow_mut() = Some(k.to_string());
        }
    }
    pub fn forget(&self) {
        *self.last.borrow_mut() = None;
    }
    pub fn last(&self) -> Option<String> {
        self.last.borrow().clone()
    }
}

pub fn separator(base: &Style) -> Node {
    // as wide as a focused button's outline; the buttons above end SPACE_S + BORDER short of this margin too
    let s =
        Style { margin: Sides::trbl(SPACE_M + BORDER, SPACE_S - BORDER, SPACE_M, SPACE_S - BORDER), min_height: BORDER, background: Some(light3()), ..base.inherit() };
    Node::hbox(s, 0.0, vec![])
}

/// A display-only header icon (keys drive it): highlighted while `active`, dimmed while `busy`.
pub fn indicator(base: &Style, icon: &'static str, active: bool, busy: bool) -> Node {
    let s = aside_button(base, active, busy, false);
    Node::hbox(s.clone(), 0.0, vec![Node::icon(s.inherit(), icon, 32.0)])
}

pub fn device_menu(m: DeviceMenu) -> Node {
    let base = m.base;
    let show_list = m.powered && !m.rows.is_empty();
    // nothing is focusable up here: q toggles power, r scans (on bluetooth, r again stops)
    let header = if m.powered {
        let left = m.left.unwrap_or_else(|| Node::hbox(base.inherit(), 0.0, vec![])).expand(true, false).align(Align::Start, Align::Fill);
        Node::hbox(base.inherit(), 0.0, vec![left, indicator(base, "refresh", m.scanning, false)])
    } else {
        let mut off = aside_button(base, false, false, false);
        off.padding = Sides::all(SPACE_L);
        let icon = Node::hbox(off.clone(), 0.0, vec![Node::icon(off.inherit(), m.power_icon, 48.0)]).align(Align::Center, Align::Fill);
        // full width, so the menu is as wide as when powered
        Node::hbox(base.inherit(), 0.0, vec![icon.expand(true, false)])
    };
    let center = m.focus.and_then(|f| m.rows.iter().position(|r| r.id.as_deref() == Some(f)));
    // SPACE_M + SPACE_S from the separator to a focused row's outline, which stays inside the clip
    let list = Node::vbox(Style { padding: Sides::trbl(SPACE_S + BORDER, 0.0, 0.0, 0.0), ..base.inherit() }, 0.0, m.rows);
    let scroll = Node::scroll(base.inherit(), 500.0, center, list).expand(true, true).show(show_list);
    Node::vbox(base.inherit(), 0.0, vec![header, separator(base).show(show_list), scroll]).expand(true, false)
}
