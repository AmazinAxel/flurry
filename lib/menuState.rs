// Which centered status menu is open.

use crate::ui::state::global_state;
use crate::ui::window;

global_state! {
    pub fn current() -> Option<&'static str> = None;
}

thread_local! {
    static PREVIEW: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// The menu being built: the open one, or the one `preview` lays out ahead of its show.
pub fn building() -> Option<&'static str> {
    PREVIEW.get().or_else(|| current().peek())
}

/// Runs `f` with `name` as the menu being built.
pub fn preview(name: &'static str, f: impl FnOnce()) {
    PREVIEW.set(Some(name));
    f();
    PREVIEW.set(None);
}

pub fn toggle_menu(name: &'static str) {
    let c = current();
    c.set(if c.peek() == Some(name) { None } else { Some(name) });
}

pub fn close_menu() {
    current().set(None);
}

/// Focuses `target()` in the menu window if `name` is the open menu. Right now, never deferred: the
/// redraw is still queued, so the change and its focus land in one frame.
pub fn focus_menu(name: &'static str, target: impl Fn() -> Option<String>) {
    if current().peek() != Some(name) {
        return;
    }
    if let (Some(id), Some(w)) = (target(), window::get("menu")) {
        w.grab_focus(&id);
    }
}
