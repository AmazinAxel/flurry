use std::rc::Rc;

use xkbcommon::xkb::Keysym;

use crate::lib::backgroundSection::{background_section, header_style};
use crate::lib::inputControl::{Opts, input_control};
use crate::lib::style::*;
use crate::ui::node::{Align, Node};
use crate::ui::window;
use crate::widgets::record::service::{rec_mic, rec_quality, save_clip, start_rec};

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
            let mut label = hs.inherit();
            label.font.size = 35.0;
            let mic = if rec_mic().peek() { "mic" } else { "mic-off" };
            let header = Node::hbox(hs.inherit(), SPACE_M, vec![Node::icon(img, mic, 32.0), Node::label(label, rec_quality().peek())])
                .expand(true, true)
                .align(Align::Center, Align::Center);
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
                (Keysym::q, Rc::new(|| rec_quality().set(if rec_quality().peek() == "Medium" { "Ultra" } else { "Medium" }))),
            ],
            ..Default::default()
        },
    );
    w.watch(&rec_mic());
    w.watch(&rec_quality());
}
