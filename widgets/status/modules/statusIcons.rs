use crate::lib::battery::battery;
use crate::lib::bluetooth::bt;
use crate::lib::streamingMode::streaming_mode;
use crate::lib::style::*;
use crate::lib::{iwd, wired};
use crate::ui::node::{Align, Node, Style, alpha};

/// Icon for the iwd station state.
fn icon_for(state: &str) -> &'static str {
    match state {
        "connected" | "roaming" => "wifi-3",
        _ => "wifi-off",
    }
}

/// Side of every status slot: icons, the battery number, the recording square's box.
const ICON: f32 = 36.0;

fn img(base: &Style, name: &'static str) -> Node {
    let mut s = base.inherit();
    s.color = light1();
    Node::icon(s, name, ICON)
}

/// Battery percentage (green while plugged in), or the full icon from 99%; hidden without a battery.
pub fn battery_percent(base: &Style) -> Node {
    let b = battery().peek();
    let has = b.present;
    let pct = (b.percentage * 100.0).round() as i64;
    if pct >= 99 {
        return img(base, "battery-full").show(has);
    }
    let mut pct_style = base.inherit();
    pct_style.font.family = IOSEVKA;
    pct_style.font.size = 24.0;
    pct_style.font.weight = 700;
    pct_style.color = if b.plugged { green() } else { alpha(blue1(), 0.9) };
    // in an icon-sized slot, so 1 or 2 digits take the full icon's place in the column
    let label = Node::label(pct_style, pct.to_string()).align(Align::Center, Align::Center).expand(true, false);
    Node::hbox(base.inherit(), 0.0, vec![label]).size(ICON, ICON).show(has)
}

/// The privacy indicator's icon (`lib/privacy.rs`), red; hidden while nothing captures.
fn privacy(base: &Style) -> Node {
    let Some((kind, _)) = crate::lib::privacy::summary() else { return Node::hbox(base.inherit(), 0.0, vec![]).show(false) };
    let mut s = base.inherit();
    s.color = red();
    Node::icon(s, crate::widgets::status::privacy::icon(kind), ICON)
}

pub fn status(base: &Style) -> Node {
    // recording: a plain red square in an icon-sized slot
    let mut rec = base.inherit();
    rec.background = Some(red());
    let rec = Node::hbox(rec, 0.0, vec![]).size(18.0, 18.0).align(Align::Center, Align::Center).expand(true, false);

    // one evenly spaced column, centered on the row whatever is shown
    Node::vbox(
        base.inherit(),
        SPACE_M,
        vec![
            Node::hbox(base.inherit(), 0.0, vec![rec]).size(ICON, ICON).show(crate::widgets::record::service::is_rec().peek()),
            battery_percent(base),
            // a wired link carries the traffic over Wi-Fi
            img(base, if wired::online().peek() { wired::WIRED_ICON } else { iwd::state().with(|s| icon_for(s)) }),
            img(base, "bluetooth-on").show(bt().with(|b| b.powered())),
            img(base, "bell-off").show(streaming_mode().peek()),
            // another program records: red, like the recording square
            privacy(base),
        ],
    )
    .align(Align::Center, Align::Center)
}
