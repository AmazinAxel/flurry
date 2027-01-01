use std::rc::Rc;

use xkbcommon::xkb::Keysym;

use crate::lib::backgroundSection::{HEADER_ICON, background_section, header_style};
use crate::lib::inputControl::{Opts, input_control};
use crate::lib::style::*;
use crate::ui::node::{Align, Node};
use crate::ui::window;
use crate::widgets::record::service::{drop_prepared, prepare_rec, rec_mic, save_clip, start_rec};

fn hide() {
    window::set_visible("recordMenu", false);
}

pub fn record_menu() {
    let w = input_control(
        "recordMenu",
        |_| {
            let base = window();
            let hs = header_style(&base);
            let img = hs.inherit();
            let mic = if rec_mic().peek() { "mic" } else { "mic-off" };
            let header = Node::hbox(hs.inherit(), 0.0, vec![Node::icon(img, mic, HEADER_ICON)]).expand(true, true).align(Align::Center, Align::Center);
            background_section(&base, header, None, 100.0, 350.0)
        },
        Opts {
            actions: vec![
                (
                    Keysym::space,
                    Rc::new(|| {
                        start_rec();
                        hide();
                    }),
                ),
                (
                    Keysym::c,
                    Rc::new(|| {
                        save_clip();
                        hide();
                    }),
                ),
                (Keysym::r, Rc::new(|| rec_mic().set(!rec_mic().peek()))),
            ],
            ..Default::default()
        },
    );
    w.watch(&rec_mic());
    w.visibility.subscribe(|| {
        if window::get("recordMenu").is_some_and(|w| w.visible()) {
            prepare_rec();
        } else {
            drop_prepared();
        }
    });
}
