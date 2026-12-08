// style.css + the Graphite-Dark-nord rules that reach flurry's widgets, resolved to values.

use tiny_skia::Color;

use crate::ui::node::{Shadow, Sides, Style, alpha, hex, rgba, shadow};
use crate::ui::text::Font;

pub fn dark1() -> Color {
    hex(0x2e3440)
}
pub fn dark2() -> Color {
    hex(0x3b4252)
}
pub fn dark4() -> Color {
    hex(0x4c566a)
}
pub fn light1() -> Color {
    hex(0xeceff4)
}
pub fn light3() -> Color {
    hex(0xd8dee9)
}
pub fn red() -> Color {
    hex(0xbf616a)
}
pub fn orange() -> Color {
    hex(0xd08770)
}
pub fn yellow() -> Color {
    hex(0xebcb8b)
}
pub fn green() -> Color {
    hex(0xa3be8c)
}
pub fn purple() -> Color {
    hex(0xb48ead)
}
pub fn blue1() -> Color {
    hex(0xb5d2d9)
}
pub fn blue2() -> Color {
    hex(0x81a1c1)
}
pub fn blue3() -> Color {
    hex(0x5e81ac)
}
pub fn blue4() -> Color {
    hex(0x8fbcbb)
}
/// White at 70%: every text entry's text and placeholder (Graphite entry, cabin.css `input`)
pub fn entry_text() -> Color {
    rgba(255, 255, 255, 0.7)
}
/// White at 4%: button and entry fill (cabin.css --glass)
pub fn glass() -> Color {
    rgba(255, 255, 255, 0.04)
}
/// White at 11% (0x1c): the faint ring of anything over an image (cabin.css --edge). Plain widgets use dark4
pub fn edge() -> Color {
    rgba(255, 255, 255, 0x1c as f32 / 255.0)
}
/// dark1 at 60% over a wallpaper (cabin.css --tint): light text keeps WCAG contrast on any image
/// (3:1 big, 4.5:1 body). Wallpaper headers and the lockscreen panel
pub fn tint() -> Color {
    alpha(dark1(), 0.6)
}

/// Every border's width.
pub const BORDER: f32 = 3.0;
/// Spacing scale: between items, inside controls, inside cards and around them.
pub const SPACE_S: f32 = 4.0;
pub const SPACE_M: f32 = 8.0;
pub const SPACE_L: f32 = 16.0;
/// Gap of the windows sway tiles: edge-anchored widgets line up with them.
pub const SWAY_GAP: f32 = 5.0;
/// The centered cards (launcher, clipboard, status menus): width, and the height they center in,
/// so they share a top edge.
pub const CARD_WIDTH: f32 = 500.0;
pub const CARD_HEIGHT: f32 = 700.0;
/// The sideview panel's width, and its wide size (`toggleSideviewSize`).
pub const SIDEVIEW_WIDTH: u32 = 400;
pub const SIDEVIEW_WIDE: u32 = 700;
/// Blur of every bloom.
pub const BLOOM: f32 = 8.0;

/// `c` a sixth of the way to white: a border that reads against its own fill.
pub fn lighter(c: Color) -> Color {
    let up = |v: f32| v + (1.0 - v) / 6.0;
    Color::from_rgba(up(c.red()), up(c.green()), up(c.blue()), c.alpha()).unwrap_or(c)
}

/// A glyph's glow, in whatever color it is drawn.
pub fn own_bloom() -> Shadow {
    Shadow { own_color: true, ..glow(BLOOM, alpha(light1(), 0.6)) }
}

pub fn glow(blur: f32, c: Color) -> Shadow {
    shadow(0.0, 0.0, blur, c)
}

pub fn font(family: &'static str, size: f32) -> Font {
    Font { family, weight: 400, size }
}

pub const SORA: &str = "Sora";
pub const IOSEVKA: &str = "Iosevka Nerd Font Mono";

/// `window`: Sora 16px, @light1, text/icon bloom.
pub fn window() -> Style {
    Style { color: light1(), font: font(SORA, 16.0), text_shadow: Some(own_bloom()), icon_shadow: Some(own_bloom()), ..Style::default() }
}

/// `.statusElement`
pub fn status_element(base: &Style) -> Style {
    Style { background: Some(dark1()), margin: Sides::all(SPACE_L), ..base.inherit() }.border(Sides::all(BORDER), blue3())
}

/// `.widgetBackground`
pub fn widget_background(base: &Style) -> Style {
    Style { background: Some(dark1()), padding: Sides::all(SPACE_L), ..base.inherit() }.border(Sides::all(BORDER), blue3())
}

/// Graphite `button` (border from style.css, square corners from `* { border-radius: 0 }`)
pub fn button(base: &Style) -> Style {
    let mut s = Style {
        background: Some(glass()),
        padding: Sides::all(SPACE_M),
        min_height: 16.0, // a 16px icon's button comes out square
        min_width: 16.0,
        ..base.inherit()
    }
    .border(Sides::all(BORDER), dark4());
    s.font.weight = 500;
    s
}

/// Frosted look for anything over the tinted wallpaper (menu buttons, calendar): white text on
/// translucent black, faint edge() border; blue marks the active/selected item.
pub fn frosted(mut s: Style) -> Style {
    s.background = Some(alpha(dark1(), 0.6));
    s.color = light1();
    s.border_color = [edge(); 4];
    s
}

/// `button.active, .button.selected, list row:selected, ...`
pub fn button_active(mut s: Style) -> Style {
    s.background = Some(blue3());
    s.border_color = [blue3(); 4];
    s
}

/// `button:focus` outline
pub fn focus_outline(mut s: Style) -> Style {
    s.outline = Some((BORDER, 0.0, blue2()));
    s
}
