// Single-line text entry: caret, selection, word ops, clipboard. Rendering is a Custom node so the
// owning window controls layout and styling.

use std::cell::RefCell;
use std::rc::Rc;

use tiny_skia::{Color, PixmapMut, Rect, Transform};
use xkbcommon::xkb::Keysym;

use super::node::{Kind, Node, Style, fill_rect};
use super::text::{self, Wrap};
use super::wayland::{self, KeyEvent};

#[derive(Default)]
pub struct Entry {
    pub text: String,
    /// caret and selection anchor, byte offsets
    pub cursor: usize,
    pub anchor: usize,
    pub password: bool,
    /// GTK invisible-char; None draws nothing for hidden text (lockscreen invisibleChar=0)
    pub invisible_char: Option<char>,
    pub max_len: Option<usize>,
    pub placeholder: String,
    pub on_change: Option<Rc<dyn Fn(&str)>>,
    /// Horizontal scroll so the caret stays visible
    scroll: f32,
    /// the text area's width when last painted (scroll is settled at build time against it)
    view_w: f32,
}

pub type EntryRef = Rc<RefCell<Entry>>;

pub fn new(placeholder: &str) -> EntryRef {
    let mut e = Entry::default();
    e.placeholder = placeholder.into();
    e.invisible_char = Some('●');
    Rc::new(RefCell::new(e))
}

fn prev_char(s: &str, i: usize) -> usize {
    s[..i].char_indices().next_back().map_or(0, |(j, _)| j)
}
fn next_char(s: &str, i: usize) -> usize {
    s[i..].chars().next().map_or(i, |c| i + c.len_utf8())
}
fn prev_word(s: &str, i: usize) -> usize {
    s[..i].trim_end_matches(|c: char| !c.is_alphanumeric()).trim_end_matches(char::is_alphanumeric).len()
}
fn next_word(s: &str, i: usize) -> usize {
    s.len() - s[i..].trim_start_matches(|c: char| !c.is_alphanumeric()).trim_start_matches(char::is_alphanumeric).len()
}

/// Keeps a secret's pages out of swap (best effort: RLIMIT_MEMLOCK may refuse). Never undone: an
/// munlock would also unlock other secrets sharing the page.
pub fn mlock(p: *const u8, len: usize) {
    if len > 0 {
        unsafe { libc::mlock(p.cast(), len) };
    }
}

/// Zeroes a secret's whole buffer (spare capacity holds deleted bytes too); empties the string.
pub fn wipe(s: &mut String) {
    wipe_bytes(unsafe { s.as_mut_vec() });
}

/// `wipe` for bytes.
pub fn wipe_bytes(v: &mut Vec<u8>) {
    // a memset the compiler may not drop: a copied image is megabytes
    unsafe { libc::explicit_bzero(v.as_mut_ptr().cast(), v.capacity()) };
    v.clear();
}

/// Secret bytes, zeroed on drop. Only passwords and passphrases (`new_locked`: the entry's, PAM's,
/// pinentry's) are also mlocked: clipboard payloads can be large and many, and RLIMIT_MEMLOCK is
/// small (locking them would starve the passwords).
pub struct Secret(Box<[u8]>);

impl Secret {
    /// Takes `v` without leaving a copy: a shrinking `into_boxed_slice` would free the tail unwiped.
    pub fn new(v: Vec<u8>) -> Secret {
        Secret::take(v, false)
    }

    /// `new`, kept out of swap too.
    pub fn new_locked(v: Vec<u8>) -> Secret {
        Secret::take(v, true)
    }

    fn take(mut v: Vec<u8>, lock: bool) -> Secret {
        if v.len() == v.capacity() {
            let b = v.into_boxed_slice();
            if lock {
                mlock(b.as_ptr(), b.len());
            }
            return Secret(b);
        }
        let s = if lock { Secret::locked(v.as_slice().into()) } else { Secret(v.as_slice().into()) };
        wipe_bytes(&mut v);
        s
    }

    fn locked(b: Box<[u8]>) -> Secret {
        mlock(b.as_ptr(), b.len());
        Secret(b)
    }

    /// The bytes as text ("" if they aren't UTF-8; an entry's text always is).
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl std::ops::Deref for Secret {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        unsafe { libc::explicit_bzero(self.0.as_mut_ptr().cast(), self.0.len()) };
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        if self.password {
            wipe(&mut self.text);
        }
    }
}

impl Entry {
    /// Room for `extra` more bytes; a password grows into a fresh buffer and the old one is wiped
    /// (a plain realloc would free it with the secret still in it).
    fn reserve(&mut self, extra: usize) {
        let need = self.text.len() + extra;
        if !self.password || need <= self.text.capacity() {
            return;
        }
        let mut grown = String::with_capacity(need.max(self.text.capacity() * 2).max(64));
        mlock(grown.as_ptr(), grown.capacity());
        grown.push_str(&self.text);
        wipe(&mut self.text);
        self.text = grown;
    }

    pub fn set_text(&mut self, t: &str) {
        if self.password {
            wipe(&mut self.text); // and keep the buffer: no reallocation copies while typing
            self.reserve(t.len());
            self.text.push_str(t);
            mlock(self.text.as_ptr(), self.text.capacity());
        } else {
            self.text = t.into();
        }
        self.cursor = self.text.len();
        self.anchor = self.cursor;
        self.changed();
    }

    /// Takes the text out as a `Secret`: the entry is left empty with its buffer wiped (and its
    /// capacity kept, so typing the next one doesn't reallocate).
    pub fn take_secret(&mut self) -> Secret {
        let s = Secret::locked(self.text.as_bytes().into());
        wipe(&mut self.text);
        (self.cursor, self.anchor) = (0, 0);
        self.changed();
        s
    }

    fn changed(&self) {
        if let Some(f) = &self.on_change {
            f(&self.text);
        }
    }

    fn selection(&self) -> (usize, usize) {
        (self.cursor.min(self.anchor), self.cursor.max(self.anchor))
    }

    fn delete_selection(&mut self) -> bool {
        let (a, b) = self.selection();
        if a == b {
            return false;
        }
        self.text.replace_range(a..b, "");
        self.cursor = a;
        self.anchor = a;
        true
    }

    pub fn insert(&mut self, s: &str) {
        self.delete_selection();
        // sized up front: a growing collect would free secret-holding buffers unwiped
        let mut clean = String::with_capacity(s.len());
        if self.password {
            mlock(clean.as_ptr(), clean.capacity());
        }
        clean.extend(s.chars().filter(|c| !c.is_control()));
        let mut s = clean;
        if let Some(max) = self.max_len {
            let room = max.saturating_sub(self.text.chars().count());
            // in place: a copy would leave the cut part of a secret unwiped
            if let Some((i, _)) = s.char_indices().nth(room) {
                s.truncate(i);
            }
        }
        self.reserve(s.len());
        if self.password {
            mlock(self.text.as_ptr(), self.text.capacity());
        }
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
        self.anchor = self.cursor;
        if self.password {
            wipe(&mut s);
        }
        self.changed();
    }

    fn selected_text(&self) -> String {
        let (a, b) = self.selection();
        self.text[a..b].to_string()
    }

    /// Handles editing keys; returns true when consumed.
    pub fn key(this: &EntryRef, ev: &KeyEvent) -> bool {
        let mut e = this.borrow_mut();
        let sym = ev.sym;
        let moving = |e: &mut Entry, to: usize, shift: bool| {
            e.cursor = to;
            if !shift {
                e.anchor = to;
            }
        };
        if ev.ctrl {
            match ev.lower() {
                Keysym::a => {
                    e.anchor = 0;
                    e.cursor = e.text.len();
                    return true;
                }
                Keysym::c | Keysym::x if !e.password => {
                    let t = e.selected_text();
                    if !t.is_empty() {
                        crate::lib::clipboard::copy(&t);
                        if ev.lower() == Keysym::x {
                            e.delete_selection();
                            e.changed();
                        }
                    }
                    return true;
                }
                Keysym::v => {
                    drop(e);
                    let weak = Rc::downgrade(this);
                    wayland::paste(move |mut s| {
                        if let Some(e) = weak.upgrade() {
                            e.borrow_mut().insert(s.lines().next().unwrap_or(""));
                            // it lands after the key's redraw
                            wayland::redraw_focused();
                        }
                        wipe(&mut s);
                    });
                    return true;
                }
                _ => {}
            }
        }
        match sym {
            Keysym::BackSpace | Keysym::Delete | Keysym::KP_Delete => {
                let mut removed = e.delete_selection();
                let c = e.cursor;
                let back = sym == Keysym::BackSpace;
                let to = match (back, ev.ctrl) {
                    (true, true) => prev_word(&e.text, c),
                    (true, false) => prev_char(&e.text, c),
                    (false, true) => next_word(&e.text, c),
                    (false, false) => next_char(&e.text, c),
                };
                if !removed && to != c {
                    e.text.replace_range(to.min(c)..to.max(c), "");
                    e.cursor = to.min(c);
                    e.anchor = e.cursor;
                    removed = true;
                }
                if removed {
                    e.changed();
                }
                true
            }
            Keysym::Home | Keysym::KP_Home => {
                moving(&mut e, 0, ev.shift);
                true
            }
            Keysym::End | Keysym::KP_End => {
                let end = e.text.len();
                moving(&mut e, end, ev.shift);
                true
            }
            Keysym::Left => {
                let to = if ev.ctrl {
                    prev_word(&e.text, e.cursor)
                } else if !ev.shift && e.cursor != e.anchor {
                    e.selection().0
                } else {
                    prev_char(&e.text, e.cursor)
                };
                moving(&mut e, to, ev.shift);
                true
            }
            Keysym::Right => {
                let to = if ev.ctrl {
                    next_word(&e.text, e.cursor)
                } else if !ev.shift && e.cursor != e.anchor {
                    e.selection().1
                } else {
                    next_char(&e.text, e.cursor)
                };
                moving(&mut e, to, ev.shift);
                true
            }
            _ => match ev.ch {
                Some(c) if !ev.ctrl && !ev.alt => {
                    let mut b = [0; 4];
                    e.insert(c.encode_utf8(&mut b));
                    true
                }
                _ => false,
            },
        }
    }

    fn display(&self) -> String {
        if self.password { self.invisible_char.map(|c| std::iter::repeat_n(c, self.text.chars().count()).collect()).unwrap_or_default() } else { self.text.clone() }
    }

    fn display_index(&self, byte: usize) -> usize {
        if !self.password {
            return byte;
        }
        let chars = self.text[..byte].chars().count();
        chars * self.invisible_char.map_or(0, char::len_utf8)
    }

    /// Scroll that keeps the caret (at `caret_x`) inside a `width` wide area, from the current one,
    /// and no further than shows the end of `text_w` (shrinking text scrolls back).
    fn scroll_for(&self, caret_x: f32, text_w: f32, width: f32) -> f32 {
        let s = if caret_x - self.scroll > width - 1.0 {
            caret_x - width + 1.0
        } else if caret_x < self.scroll {
            caret_x
        } else {
            self.scroll
        };
        s.min((text_w - width + 1.0).max(0.0))
    }
}

pub struct Look {
    pub color: Color,
    pub placeholder: Color,
    pub selection_bg: Color,
    pub selection_fg: Color,
    pub caret: bool,
}

/// The text area as a node (GTK's `text` node inside `entry`), filling its allocation.
pub fn text_node(this: &EntryRef, style: Style, look: Look) -> Node {
    let font = style.font.clone();
    let mut e = this.borrow_mut();
    // measured once per build, for the scroll and the paint below (the key covers what they use)
    let shown = e.display();
    let empty = e.text.is_empty();
    let full = text::layout(&shown, &font, None, Wrap::None, false);
    // prefixes are throwaway, so uncached; the caret mostly sits at the end
    let x_at = |byte: usize| if byte >= shown.len() { full.width() } else { text::width_uncached(&shown[..byte], &font) };
    let (a, b) = e.selection();
    let caret_x = x_at(e.display_index(e.cursor));
    let sel = (a != b && !shown.is_empty()).then(|| if e.cursor == b { (x_at(e.display_index(a)), caret_x) } else { (caret_x, x_at(e.display_index(b))) });
    let text_w = full.width();
    let key = {
        // settled here, not while painting: the key below has to cover it
        if e.view_w > 0.0 {
            e.scroll = e.scroll_for(caret_x, text_w, e.view_w);
        }
        let colors = [look.color, look.placeholder, look.selection_bg, look.selection_fg].map(|c| [c.red(), c.green(), c.blue(), c.alpha()].map(f32::to_bits));
        // what's displayed, never a secret: a password is keyed by its length only
        let text = (!e.password).then_some(e.text.as_str());
        let len = if e.password { e.text.chars().count() } else { 0 };
        Some(super::node::hash(&(text, len, e.cursor, e.anchor, e.password, e.invisible_char, &e.placeholder, e.scroll.to_bits(), look.caret, colors)))
    };
    let blank = if empty { e.placeholder.is_empty() } else { shown.is_empty() };
    let (layout, color) = if empty { (text::layout(&e.placeholder, &font, None, Wrap::None, false), look.placeholder) } else { (full, look.color) };
    drop(e);
    let this = this.clone();
    let shadows = style.text_shadow;
    let height = text::layout("Ag", &font, None, Wrap::None, false).height();
    let paint = Rc::new(move |pm: &mut PixmapMut, r: Rect, ts: Transform| {
        let mut e = this.borrow_mut();
        // the build settles the scroll for this width; a new width keeps the caret visible below
        e.view_w = r.width();
        let x = r.x() - e.scroll_for(caret_x, text_w, r.width());
        drop(e);
        let y = r.y() + ((r.height() - layout.height()) / 2.0).floor();
        let clip = r;
        // paint into a layer bounded horizontally to the text area (vertical slack for descenders)
        let bound = Rect::from_ltrb(r.left(), r.top() - r.height(), r.right(), r.bottom() + r.height()).unwrap_or(r);
        // shadows blur only the glyphs that are shown, so they fade out past the text area's edges
        // and only around them: the text area is mostly empty, and every keystroke re-blurs (a font
        // size of slack covers ink past the advances). Its corner stays on the area's grid of 8 device
        // px, the most a wide blur shrinks by: the same blocks get averaged, so the same pixels come out.
        let m = font.size;
        let step = 8.0 / ts.sx.max(f32::EPSILON);
        let snap = |v: f32, o: f32| o + ((v - o) / step).floor().max(0.0) * step;
        let (il, it) = (snap(x - m, bound.left()), snap(y - m, bound.top()));
        let ink = Rect::from_ltrb(il, it, x + layout.width() + m, y + layout.height() + m).and_then(|i| i.intersect(&bound));
        for (sh, ink) in shadows.iter().filter(|_| !blank).filter_map(|sh| Some((sh, ink?))) {
            let content = super::node::hash(&(layout.content_hash(), (x - r.x()).to_bits(), (y - r.y()).to_bits(), r.width().to_bits(), r.height().to_bits()));
            let area = ink.transform(Transform::from_translate(sh.x, sh.y)).unwrap_or(ink);
            let tint = sh.over(color).color;
            super::node::blurred(pm, area, sh.blur, tint, ts, content, |p, t| {
                if let Some((mut layer, (ox, oy))) = super::node::clip_layer(ink, t) {
                    text::draw(&mut layer.as_mut(), &layout, x, y, Color::BLACK, t.post_translate(-ox, -oy));
                    super::node::blit(p, layer.as_ref(), (ox + sh.x * ts.sx) as i32, (oy + sh.y * ts.sy) as i32, 1.0);
                }
            });
        }
        let Some((mut area, (lx, ly))) = super::node::clip_layer(bound, ts) else { return };
        let outer = pm;
        let pm = &mut area.as_mut();
        let ts = ts.post_translate(-lx, -ly);
        if let Some((sa, sb)) = sel
            && let Some(sel) = Rect::from_xywh(x + sa, y, sb - sa, layout.height()).and_then(|s| s.intersect(&clip))
        {
            fill_rect(pm, sel, look.selection_bg, ts);
        }
        text::draw(pm, &layout, x, y, color, ts);
        if let Some((sa, sb)) = sel {
            // selected glyphs in the selection color, clipped to the selection
            if let Some(sel) = Rect::from_xywh(x + sa, y, sb - sa, layout.height()).and_then(|s| s.intersect(&clip))
                && let Some((mut layer, (ox, oy))) = super::node::clip_layer(sel, ts)
            {
                text::draw(&mut layer.as_mut(), &layout, x, y, look.selection_fg, ts.post_translate(-ox, -oy));
                super::node::blit(pm, layer.as_ref(), ox as i32, oy as i32, 1.0);
            }
        }
        if look.caret && a == b {
            // GTK caret: 1px (aspect 0.04 of the font size, at least 1)
            let w = (font.size * 0.04).max(1.0);
            if let Some(c) = Rect::from_xywh(x + caret_x, y, w, layout.height()) {
                fill_rect(pm, c, look.color, ts);
            }
        }
        super::node::blit(outer, area.as_ref(), lx as i32, ly as i32, 1.0);
    });
    let mut n = Node::new(Kind::Custom { width: 0.0, height, key, paint }, style);
    n.hexpand = true;
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_jumps() {
        let s = "hello big world";
        assert_eq!(prev_word(s, s.len()), 10);
        assert_eq!(prev_word(s, 10), 6);
        assert_eq!(next_word(s, 0), 5);
        assert_eq!(next_word(s, 5), 9);
    }

    #[test]
    fn insert_respects_max_len_and_selection() {
        let mut e = Entry::default();
        e.max_len = Some(5);
        e.insert("abcdefg");
        assert_eq!(e.text, "abcde");
        e.anchor = 1;
        e.cursor = 3;
        e.insert("X");
        assert_eq!(e.text, "aXde");
        assert_eq!(e.cursor, 2);
    }

    #[test]
    fn take_secret_wipes_buffer() {
        let mut e = Entry::default();
        e.password = true;
        e.insert("hunter2");
        let cap = e.text.capacity();
        let s = e.take_secret();
        assert_eq!(s.as_str(), "hunter2");
        assert!(e.text.is_empty() && e.cursor == 0 && e.anchor == 0);
        assert_eq!(e.text.capacity(), cap);
        let v = unsafe { e.text.as_mut_vec() };
        assert!(unsafe { std::slice::from_raw_parts(v.as_ptr(), v.capacity()) }.iter().all(|&b| b == 0));
    }

    #[test]
    fn password_growth_keeps_text() {
        let mut e = Entry::default();
        e.password = true;
        for _ in 0..100 {
            e.insert("ab");
        }
        assert_eq!(e.text.len(), 200);
        assert!(e.text.bytes().all(|b| b == b'a' || b == b'b'));
        let mut s = String::from("secret");
        s.truncate(2);
        wipe(&mut s);
        let v = unsafe { s.as_mut_vec() };
        assert!(unsafe { std::slice::from_raw_parts(v.as_ptr(), v.capacity()) }.iter().all(|&b| b == 0));
    }
}
