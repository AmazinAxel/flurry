// Search entry + result rows dialog, shared by launcher and pass. A lone result runs by itself
// (unless it `waits`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use xkbcommon::xkb::Keysym;

use crate::lib::backgroundSection::background_section;
use crate::lib::inputControl::{EntryBinding, Opts, input_control};
use crate::lib::style::*;
use crate::ui::entry::{self, EntryRef, Look};
use crate::ui::node::{Align, Node, Sides, Style, rgba};
use crate::ui::window::{self, Win};

pub struct SearchSpec<T> {
    pub search: Box<dyn Fn(&str) -> Vec<T>>,
    pub activate: Rc<dyn Fn(&T)>,
    pub shift_activate: Option<Rc<dyn Fn(&T)>>,
    pub row: Box<dyn Fn(&T, &Style) -> Node>,
    pub sensitive: Option<Box<dyn Fn(&T) -> bool>>,
    /// results that wait for Enter even when they are the only one
    pub waits: Option<Box<dyn Fn(&T) -> bool>>,
    pub on_show: Option<Rc<dyn Fn()>>,
}

/// `.searchableDialog entry` inside a BackgroundSection header.
pub fn search_entry(base: &Style, entry: &EntryRef) -> Node {
    let mut s = crate::lib::backgroundSection::header_style(base);
    s.font.size = 24.0;
    s.color = entry_text();
    s.padding = Sides::trbl(0.0, SPACE_M, 0.0, SPACE_L);
    s.min_height = 36.0;
    Node::hbox(s.clone(), 0.0, vec![entry::text_node(entry, s.inherit(), look(&s, true))]).focusable("entry")
}

/// Graphite `entry` (passSave fields, wifi password) with flurry's square corners.
pub fn plain_entry(base: &Style, e: &EntryRef, id: &'static str, icon: &'static str, focused: bool) -> Node {
    plain_entry_bordered(base, e, id, icon, dark4(), focused)
}

/// `plain_entry` with another border color. `icon` (none if "") leads the field in place of a text label.
pub fn plain_entry_bordered(base: &Style, e: &EntryRef, id: &'static str, icon: &'static str, border: tiny_skia::Color, focused: bool) -> Node {
    let mut s = base.inherit();
    s.min_height = 36.0;
    s.padding = Sides::vh(0.0, SPACE_M);
    s.background = Some(glass());
    s = s.border(Sides::all(BORDER), border);
    // Graphite entry text; :focus-within never matches (GTK does not consider layer windows active)
    s.color = entry_text();
    let mut kids = vec![];
    if !icon.is_empty() {
        kids.push(Node::icon(s.inherit(), icon, 16.0).align(Align::Start, Align::Center));
    }
    kids.push(entry::text_node(e, s.inherit(), look(&s, focused)).expand(true, false));
    Node::hbox(s.clone(), SPACE_M, kids).focusable(id).expand(true, false)
}

/// Entry text in the style's color, with the Graphite selection; the caret while typing goes there.
fn look(s: &Style, caret: bool) -> Look {
    Look { color: s.color, placeholder: s.color, selection_bg: crate::ui::node::hex(0xdbdee5), selection_fg: rgba(0, 0, 0, 0.87), caret }
}

/// `.searchableDialog button` row, selected/disabled states.
fn row_style(base: &Style, selected: bool, sensitive: bool) -> Style {
    let mut s = button(base);
    if selected {
        s = focus_outline(s);
    }
    if !sensitive {
        s.opacity = 0.35;
    }
    s
}

thread_local! {
    static RERUN: RefCell<Vec<(&'static str, Rc<dyn Fn()>)>> = const { RefCell::new(Vec::new()) };
}

/// Searches `name`'s text again (its results changed underneath), unless a row other than the top
/// is selected: Enter must not jump to another one.
pub fn rerun(name: &str) {
    if let Some(f) = RERUN.with(|r| r.borrow().iter().find(|(n, _)| *n == name).map(|(_, f)| f.clone())) {
        f();
    }
}

pub fn search_dialog<T: Clone + 'static>(name: &'static str, spec: SearchSpec<T>) -> Rc<Win> {
    let entry = entry::new("");
    let items: Rc<RefCell<Vec<T>>> = Rc::default();
    // index into items; meaningless while they're empty
    let selected: Rc<Cell<usize>> = Rc::default();
    let spec = Rc::new(spec);

    {
        let (entry, selected) = (entry.clone(), selected.clone());
        let f: Rc<dyn Fn()> = Rc::new(move || {
            let (f, text) = {
                let e = entry.borrow();
                (e.on_change.clone(), e.text.clone())
            };
            if let Some(f) = f.filter(|_| selected.get() == 0) {
                f(&text);
            }
        });
        RERUN.with(|r| r.borrow_mut().push((name, f)));
    }

    {
        let (items, selected, spec) = (items.clone(), selected.clone(), spec.clone());
        entry.borrow_mut().on_change = Some(Rc::new(move |text: &str| {
            let list = (spec.search)(text);
            selected.set(0);
            let sensitive = |t: &T| spec.sensitive.as_ref().is_none_or(|f| f(t));
            let lone = list.len() == 1 && sensitive(&list[0]) && !spec.waits.as_ref().is_some_and(|f| f(&list[0]));
            *items.borrow_mut() = list;
            if !lone {
                if let Some(w) = window::get(name) {
                    w.redraw();
                }
                return;
            }
            // a lone result runs without Enter, unpainted: queued ahead of the key's redraw, which then
            // finds the window unmapped. On idle: the entry is borrowed here, and hiding clears it.
            let (items, spec) = (items.clone(), spec.clone());
            crate::ui::runtime::idle(move || {
                // a later key in the same batch may have changed the results (that one redrew)
                let only = items.borrow().first().cloned().filter(|_| items.borrow().len() == 1);
                let shown = window::get(name).is_some_and(|w| w.visible());
                if let Some(t) = only.filter(|t| shown && spec.sensitive.as_ref().is_none_or(|f| f(t))) {
                    (spec.activate)(&t);
                }
            });
        }));
    }

    let build = {
        let (entry, items, selected, spec) = (entry.clone(), items.clone(), selected.clone(), spec.clone());
        move |_: Option<&str>| {
            let base = window();
            let list = items.borrow();
            let sel = selected.get();
            let rows: Vec<Node> = list
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let sensitive = spec.sensitive.as_ref().is_none_or(|f| f(item));
                    let s = row_style(&base, sel == i, sensitive);
                    let inner = (spec.row)(item, &s);
                    crate::lib::digitHint::digit_hint(Node::hbox(s, 0.0, vec![inner]), i)
                })
                .collect();
            let content = Node::vbox(base.inherit(), BORDER, rows).show(!list.is_empty());
            let header = search_entry(&base, &entry);
            background_section(&base, header, Some(content), CARD_HEIGHT, CARD_WIDTH)
        }
    };

    let on_key = {
        let (items, selected, spec) = (items.clone(), selected.clone(), spec.clone());
        Rc::new(move |ev: &crate::ui::wayland::KeyEvent| {
            if let Some(sa) = &spec.shift_activate
                && matches!(ev.sym, Keysym::Return | Keysym::KP_Enter)
                && ev.shift
            {
                let top = items.borrow().get(selected.get()).cloned();
                if let Some(t) = top {
                    sa(&t);
                }
                return true;
            }
            // Shift+digit (or Ctrl+digit) activates that row (Shift+Enter is the shift action); plain digits are typed
            if let Some(d) = ev.digit.filter(|_| (ev.ctrl || ev.shift) && !ev.alt) {
                let i = usize::from(d) - 1;
                let Some(t) = items.borrow().get(i).cloned() else { return true };
                selected.set(i);
                if spec.sensitive.as_ref().is_none_or(|f| f(&t)) {
                    (spec.activate)(&t);
                }
                return true;
            }
            // arrows, or Ctrl+j/k (plain letters go to the search entry)
            let delta = match ev.sym {
                Keysym::Down => 1,
                Keysym::Up => -1,
                Keysym::j if ev.ctrl => 1,
                Keysym::k if ev.ctrl => -1,
                _ => return false,
            };
            let len = items.borrow().len();
            if len > 0 {
                selected.set(crate::lib::wrapFocus::wrap_index(selected.get() as i64, delta, len as i64) as usize);
            }
            true
        })
    };

    let activate = {
        let (items, selected, spec) = (items, selected, spec.clone());
        Rc::new(move || {
            let top = items.borrow().get(selected.get()).cloned();
            // insensitive rows are shown, not activated
            if let Some(t) = top.filter(|t| spec.sensitive.as_ref().is_none_or(|f| f(t))) {
                (spec.activate)(&t);
            }
        })
    };

    input_control(
        name,
        build,
        Opts {
            on_show: spec.on_show.clone(),
            on_key: Some(on_key),
            focus: Some("entry"),
            entries: vec![EntryBinding { id: "entry", entry, on_activate: Some(activate), on_key: None }],
            ..Default::default()
        },
    )
}
