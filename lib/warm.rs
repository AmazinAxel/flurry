// What a window's first show would otherwise do on the keypress, done ahead of it: fonts opened, text
// shaped, the wallpaper blurred for each dialog's header, glyphs and shadows painted. Fonts and blurs
// run on worker threads; the rest is one dialog per pass of the loop, once after login. Only what
// has a keybind of its own: the other dialogs' blurs are made ahead too once they have been opened.

use crate::lib::menuState::preview;
use crate::lib::{bluetooth, iwd, wallpaper};
use crate::ui::{runtime, text, window};
use crate::widgets::{status, workspaces};

/// Once at launch, after the first frame.
pub fn start() {
    runtime::spawn(async {
        text::warm_fonts().await;
        workspaces::prepare_next();
        // laid out first: the blurs they need are then made off the loop, before any is painted
        for paint in [false, true] {
            for w in ["launcher", "clipboard", "pass", "focusMenu", "recordMenu"].into_iter().filter_map(window::get) {
                runtime::next_pass().await;
                w.rehearse(paint);
            }
            for menu in ["status", "calendar", "bluetooth", "wifi"] {
                runtime::next_pass().await;
                rehearse_menu(menu, paint);
            }
            wallpaper::make_blurs().await;
        }
    });
    // the header behind these grows with their rows, which come in later than this
    thread_local! {
        static ROWS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    }
    let check = || {
        runtime::idle_once(|| {
            let rows = (status::bluetooth::row_count(), status::network::row_count());
            let old = ROWS.replace(rows);
            for (menu, changed) in [("bluetooth", old.0 != rows.0), ("wifi", old.1 != rows.1)] {
                if changed {
                    rehearse_menu(menu, false);
                }
            }
            if old != rows {
                wallpaper::warm_blurs();
            }
        });
    };
    bluetooth::bt().subscribe(check);
    iwd::on_change(check);
}

fn rehearse_menu(name: &'static str, paint: bool) {
    if name == "calendar" {
        status::calendar::reset(); // its month is set as it opens
    }
    if let Some(w) = window::get("menu") {
        preview(name, || w.rehearse(paint));
    }
}
