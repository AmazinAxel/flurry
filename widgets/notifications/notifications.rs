// Notification popups.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use crate::lib::notifd::{self, Notification};
use crate::lib::streamingMode::streaming_mode;
use crate::lib::style::*;
use crate::lib::sway;
use crate::ui::node::{Align, Node, Sides, Style};
use crate::ui::state::global_state;
use crate::ui::wayland::{Anchor, Layer};
use crate::ui::window::{self, Spec, Win};
use crate::widgets::focus::{focus, focus_text};
use crate::widgets::status::modules::time::{DIGIT_BEARING, INK, RAISE};

/// shown at once, newest first
const MAX_SHOWN: usize = 10;
/// wrapped lines shown of the summary and the body
const SUMMARY_LINES: usize = 2;
const BODY_LINES: usize = 6;

global_state! {
    fn shown() -> Vec<Notification> = vec![];
}

thread_local! {
    /// usable height per output name: the cards scroll past it instead of outgrowing their output
    static MAX_HEIGHT: RefCell<HashMap<String, f32>> = RefCell::default();
    /// workspaces or outputs changed since MAX_HEIGHT was read
    static HEIGHT_STALE: Cell<bool> = const { Cell::new(true) };
    /// a foot notification was activated; foot marks its window urgent in response
    static AWAIT_URGENT: Cell<bool> = const { Cell::new(false) };
}

/// Dropped for good (settings filters).
fn filtered(n: &Notification) -> bool {
    crate::settings::NOTIFICATION_FILTERS.iter().any(|f| n.body.starts_with(f))
}

/// Hidden while streaming or focusing; flurry's own and critical ones still show.
fn hidden(n: &Notification) -> bool {
    !n.local && !n.critical && (streaming_mode().peek() || focus())
}

/// One arriving while hidden (streaming, focusing) is kept by notifd and shows once that ends.
fn refresh() {
    let list = notifd::newest(|n| !hidden(n), MAX_SHOWN);
    if !list.is_empty() && HEIGHT_STALE.with(|s| s.replace(false)) {
        let _ = read_heights();
    }
    shown().set(list);
}

/// True when they changed.
fn read_heights() -> bool {
    // usable area (bars and gaps excluded) of each output's visible workspace, plus the gap sway takes off
    // either side: the cards reach the bottom of the screen
    let heights = sway::workspaces().map_or_else(HashMap::new, |ws| {
        ws.arr()
            .iter()
            .filter(|w| w.get("visible").bool() == Some(true))
            .filter_map(|w| Some((w.get("output").str()?.to_string(), w.get("rect").get("height").int()? as f32 + 2.0 * SWAY_GAP)))
            .collect()
    });
    MAX_HEIGHT.with(|m| m.replace(heights.clone()) != heights)
}

/// `text` with runs of line breaks (and blank lines) collapsed into one.
fn collapse_lines(text: &str) -> String {
    text.split('\n').map(|l| l.trim_end_matches('\r')).filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n")
}

/// Card width, margins included.
const CARD_W: f32 = 280.0;
/// Icon size on flurry's own cards: 3 px per grid unit, its glyphs 14 units (42 px) tall.
const HERO_ICON: f32 = 48.0;
/// The most text beside it: what the card leaves past its margins, border, padding, the icon and the gap.
/// Set as the text's width, so its lines wrap the same when measured as when drawn.
const HERO_TEXT: f32 = CARD_W - SPACE_L - SWAY_GAP - 2.0 * (BORDER + SPACE_L) - HERO_ICON - SPACE_L;

/// A card flurry sent itself: its icon oversized beside its summary in large type, vertically centered,
/// the pair centered across the card (the icon alone when there's no text).
fn hero(base: &Style, n: &Notification) -> Node {
    let icon = Node::icon(base.inherit(), n.icon, HERO_ICON).align(Align::Center, Align::Center);
    let summary = collapse_lines(&n.summary);
    let mut kids = vec![icon];
    if !summary.trim().is_empty() {
        let mut big = base.inherit();
        // a value (12%, 15s, 1.0GB) in the clock's Iosevka, its ink as tall as the icon's (14 of 16 units), the
        // line box cut to the ink like the clock's rows; a message (an error, in English) in Sora so it wraps by word
        if summary.chars().count() <= 5 {
            let size = HERO_ICON * 14.0 / 16.0 / INK;
            big.font.size = size;
            big.font.family = IOSEVKA;
            big.line_height = Some(INK * size);
            big.margin = Sides::trbl(RAISE * size, -DIGIT_BEARING * size, -RAISE * size, -DIGIT_BEARING * size);
        } else {
            big.font.size = 20.0;
            big.font.family = SORA;
        }
        big.font.weight = 400;
        // as wide as its longest line, up to the room left: short text keeps the pair narrow and centered
        let line = crate::ui::text::layout(&summary, &big.font, None, crate::ui::text::Wrap::None, false).width().ceil();
        kids.push(Node::label(big, summary).wrap(1.0).max_lines(3).xalign(0.0).size(line.min(HERO_TEXT), 0.0).align(Align::Start, Align::Center));
    }
    // extra room over and under, the same both ways
    Node::hbox(Style { padding: Sides::trbl(SPACE_M, 0.0, SPACE_M, 0.0), ..base.inherit() }, SPACE_L, kids).align(Align::Center, Align::Center).expand(true, false)
}

fn item(base: &Style, n: &Notification) -> Node {
    let mut card = status_element(base);
    card.margin = Sides::trbl(SWAY_GAP, SWAY_GAP, 0.0, SPACE_L);
    // not an active widget: gray
    card.border_color = [dark4(); 4];
    card.min_width = 280.0;
    card.max_width = Some(280.0);
    let mut summary = base.inherit();
    summary.font.size = 18.0;
    summary.font.family = SORA;
    summary.font.weight = 700;
    let mut kids = vec![];
    if !n.icon.is_empty() {
        kids.push(hero(base, n));
    } else if !n.summary.trim().is_empty() {
        kids.push(Node::label(summary, collapse_lines(&n.summary)).wrap(30.0).max_lines(SUMMARY_LINES).xalign(0.0).align(Align::Start, Align::Fill));
    }
    if n.icon.is_empty() && !n.body.trim().is_empty() {
        kids.push(Node::label(base.inherit(), collapse_lines(&n.body)).wrap(30.0).max_lines(BODY_LINES).xalign(0.0));
    }
    if !n.actions.is_empty() {
        let s = Style { padding: Sides::trbl(SPACE_M, 0.0, 0.0, 0.0), ..base.inherit() };
        let buttons = n
            .actions
            .iter()
            .map(|(_, label)| {
                let b = button(base);
                Node::hbox(b.clone(), 0.0, vec![Node::label(b.inherit(), label.replace("Activate", "Open")).ellipsize_natural().expand(true, false)]).expand(true, false)
            })
            .collect();
        kids.push(Node::hbox(s, SPACE_S, buttons));
    }
    // less on top: the line box already adds space over the text
    Node::vbox(
        card,
        0.0,
        vec![Node::hbox(
            // buttons sit as far from the bottom as from the sides (and from what's over them, the row's padding)
            Style { padding: Sides::trbl(SPACE_L - SPACE_S, SPACE_L, if n.actions.is_empty() { SPACE_L - SPACE_S } else { SPACE_L }, SPACE_L), ..base.inherit() },
            0.0,
            vec![Node::vbox(base.inherit(), SPACE_S, kids)],
        )],
    )
}

pub fn notifications() {
    let w = Win::new(Spec { name: "notifications", anchor: Anchor::Top | Anchor::Right, layer: Layer::Top, per_monitor: true, ..Default::default() }, |_| {
        let base = window();
        let list = shown().peek();
        let cards = Node::vbox(base.inherit(), 0.0, list.iter().map(|n| item(&base, n)).collect());
        let max = window::building_output().and_then(|o| MAX_HEIGHT.with(|m| m.borrow().get(&o).copied())).unwrap_or(f32::MAX);
        Node::scroll(base.inherit(), max, None, cards).size(200.0, 0.0)
    });
    let ww = w;
    shown().subscribe(move || {
        ww.show_redraw(!shown().with(Vec::is_empty));
    });
    sway::subscribe(&["window"], |ev| match ev.get("change").str() {
        Some("urgent") if ev.get("container").get("urgent").bool() == Some(true) && AWAIT_URGENT.with(|a| a.take()) => {
            if let Some(id) = ev.get("container").get("id").int() {
                sway::command(&format!("[con_id={id}] focus"));
            }
        }
        // foot's window was already focused, so no urgent event is coming
        Some("focus") => AWAIT_URGENT.with(|a| a.set(false)),
        _ => {}
    });
    // read again now when cards are up (a monitor plugged in under them), else when the next one shows
    sway::subscribe(&["workspace", "output"], |_| {
        if shown().with(Vec::is_empty) {
            HEIGHT_STALE.with(|s| s.set(true));
        } else if read_heights()
            && let Some(w) = window::get("notifications")
        {
            w.redraw();
        }
    });
    notifd::on_notified(|id| {
        let Some(n) = notifd::get(id) else { return };
        // dropped unseen: expired, not dismissed by the user
        if filtered(&n) {
            return notifd::resolve(id, notifd::Reason::Expired);
        }
        refresh();
    });
    notifd::on_resolved(|id, _| {
        if shown().with(|l| l.iter().any(|n| n.id == id)) {
            refresh();
        }
    });
    streaming_mode().subscribe(refresh);
    focus_text().subscribe(refresh);
}

/// The oldest card on screen (the list is newest first).
fn oldest() -> Option<Notification> {
    shown().with(|l| l.last().cloned())
}

pub fn clear_oldest_notification() {
    if let Some(n) = oldest() {
        notifd::dismiss(n.id);
    }
}

pub fn invoke_oldest_notification(i: usize) {
    let Some(n) = oldest() else { return };
    let Some((action, _)) = n.actions.get(i).cloned() else { return };
    let app = if n.desktop_entry.is_empty() { &n.app_name } else { &n.desktop_entry };
    let foot = action == "default" && app.starts_with("foot");
    AWAIT_URGENT.with(|a| a.set(foot));
    notifd::invoke(n.id, &action);
    // window app ids are plain names; anything else could inject sway criteria
    if action == "default" && !foot && notifd::safe_app_id(app) {
        sway::command(&format!("[app_id=\"{app}\"] focus"));
    }
}

#[cfg(test)]
mod tests {
    /// flurry's own cards, side by side over the wallpaper's blue:
    /// `FLURRY_CARDS=cards.png cargo test cards -- --ignored`.
    #[test]
    #[ignore = "writes a PNG to $FLURRY_CARDS"]
    fn cards() {
        use crate::lib::notifd;
        use tiny_skia::{Color, Pixmap, Transform};
        let out = std::env::var("FLURRY_CARDS").expect("FLURRY_CARDS");
        let one = |a: (u32, String)| vec![(a.0.to_string(), a.1)];
        let sent = [
            ("Cleanup", "trash", "1.0GB", one((1, "~/Downloads".into()))),
            ("Sync", "refresh", "", one((1, "Sync".into()))),
            ("Battery", "battery-warning", "12%", vec![]),
            ("Battery", "warning", "Sleeping...", vec![]),
            ("Focus", "warning", "15s", vec![]),
            ("VPN", "warning", "Can't connect to VPN", vec![]),
            ("VPN", "warning", "Can't disconnect from VPN", vec![]),
            ("Recorder", "warning", "Recording failed", vec![]),
            ("Recorder", "warning", "Replay clipper stopped", vec![]),
            ("Compress", "warning", "Compression failed", vec![]),
            ("Pass", "warning", "Can't save password", vec![]),
            ("Pass", "warning", "Pass sync failed", vec![]),
            ("Lock", "warning", "Can't lock screen", vec![]),
        ];
        for (app, icon, summary, actions) in sent.iter().rev() {
            notifd::send_local(app, icon, summary, actions, |_| {});
        }
        let base = crate::lib::style::window();
        let mut cards: Vec<_> = notifd::newest(|n| n.local, usize::MAX).iter().map(|n| super::item(&base, n)).collect();
        const COLS: usize = 4;
        let gap = 16.0f32;
        let cw = cards.iter().map(|c| c.outer_w().1).fold(0.0, f32::max);
        let heights: Vec<f32> = cards.iter().map(|c| c.outer_h(cw).1).collect();
        let row_h: Vec<f32> = heights.chunks(COLS).map(|r| r.iter().cloned().fold(0.0, f32::max)).collect();
        let w = (COLS as f32 * (cw + gap) + gap) as u32;
        let h = (row_h.iter().sum::<f32>() + gap * (row_h.len() as f32 + 1.0)) as u32;
        let mut pm = Pixmap::new(w, h).unwrap();
        pm.fill(Color::from_rgba8(0x43, 0x4c, 0x5e, 0xff));
        let mut y = gap;
        for (r, row) in cards.chunks_mut(COLS).enumerate() {
            for (i, c) in row.iter_mut().enumerate() {
                let x = gap + i as f32 * (cw + gap);
                c.allocate(x, y, cw, heights[r * COLS + i]);
                c.paint(&mut pm.as_mut(), Transform::identity());
            }
            y += row_h[r] + gap;
        }
        let png = crate::ui::image::encode_png::<4>(pm.width(), pm.height(), |y, row| {
            let n = row.len();
            row.copy_from_slice(&pm.data()[y as usize * n..(y as usize + 1) * n]);
        });
        std::fs::write(&out, png).unwrap();
    }

    #[test]
    fn line_collapse() {
        assert_eq!(super::collapse_lines("a\n\n\r\n  \nb\r\nc"), "a\nb\nc");
    }
}
