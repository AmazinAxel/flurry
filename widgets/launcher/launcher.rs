use std::rc::Rc;

use crate::lib::apps::{App, exec_argv, fuzzy_query, launch, reload_if_changed};
use crate::lib::searchDialog::{SearchSpec, rerun, search_dialog};
use crate::lib::style::*;
use crate::lib::tmux::{self, Session};
use crate::settings::FOCUS_BLOCKED;
use crate::ui::node::{Align, Node};
use crate::ui::window;
use crate::widgets::focus::{focus, start_break};

#[derive(Clone)]
enum Item {
    App(App),
    Tmux(Session),
}

fn blockable(i: &Item) -> bool {
    let Item::App(a) = i else { return false };
    let name = a.name.to_lowercase();
    FOCUS_BLOCKED.iter().any(|b| name.contains(&b.to_lowercase()))
}

fn launch_item(i: &Item) {
    window::toggle("launcher");
    match i {
        Item::App(a) => launch(&exec_argv(&a.executable)),
        Item::Tmux(s) => tmux::attach(s),
    }
}

fn break_launch(i: &Item) {
    match i {
        Item::App(a) if focus() && blockable(i) => {
            window::toggle("launcher");
            start_break(exec_argv(&a.executable));
        }
        _ => launch_item(i),
    }
}

fn search(text: &str) -> Vec<Item> {
    if text.is_empty() {
        return vec![];
    }
    let mut hits: Vec<(i32, Item)> = fuzzy_query(text, 5).into_iter().map(|(s, a)| (s, Item::App(a))).collect();
    hits.extend(tmux::query(text).into_iter().map(|(s, t)| (s, Item::Tmux(t))));
    hits.sort_by_key(|h| std::cmp::Reverse(h.0)); // stable: apps first on ties
    hits.into_iter().take(5).map(|h| h.1).collect()
}

pub fn launcher() {
    search_dialog("launcher", SearchSpec {
        search: Box::new(search),
        activate: Rc::new(launch_item),
        shift_activate: Some(Rc::new(break_launch)),
        row: Box::new(|i, s| {
            let mut l = s.inherit();
            l.color = light3();
            l.font.weight = 700;
            let text = match i {
                Item::App(a) => a.name.clone(),
                Item::Tmux(t) => format!("{}: {}", t.host.unwrap_or("tmux"), t.name),
            };
            // app icons are not drawn; their 32px slot keeps the row height
            let mut n = Node::label(l, text).xalign(0.0).align(Align::Fill, Align::Center);
            n.style.min_height = 32.0;
            n
        }),
        sensitive: Some(Box::new(|i| !(focus() && blockable(i)))),
        on_show: Some(Rc::new(|| {
            reload_if_changed();
            // after the shown frame is flushed: its spawns never delay it
            crate::ui::runtime::after_flush(|| tmux::refresh(|| rerun("launcher")));
        })),
    });
}
