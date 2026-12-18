// The faint digit in a row's top left corner saying which key picks it (rows 4-9; the first three need no hint).

use crate::ui::node::{Align, Node, Sides};

/// `row` (0-based index `i` in its list) with its digit over the corner inside its border.
pub fn digit_hint(mut row: Node, i: usize) -> Node {
    if !(3..9).contains(&i) {
        return row;
    }
    let mut s = row.style.inherit();
    s.font.size = 9.0;
    s.font.weight = 600;
    s.color.set_alpha(s.color.alpha() * 0.4);
    s.text_shadow = None;
    s.line_height = None;
    // out of the row's padding, to just inside its border
    let p = &row.style.padding;
    s.margin = Sides::trbl(1.25 - p.top, 0.0, 0.0, 3.0 - p.left);
    let hint = Node::label(s, (i + 1).to_string()).align(Align::Start, Align::Start);
    let kids = std::mem::take(&mut row.children);
    let main = if kids.len() == 1 { kids.into_iter().next().unwrap() } else { Node::hbox(row.style.inherit(), 0.0, kids).expand(true, true) };
    row.children = vec![Node::overlay(row.style.inherit(), vec![main, hint])];
    row
}
