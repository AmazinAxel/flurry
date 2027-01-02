// Focus task: entry dialog, top label with break progress. A task ending in minutes ("Biology 25m") ends by itself.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use crate::lib::backgroundSection::background_section;
use crate::lib::inputControl::{EntryBinding, Opts, input_control};
use crate::lib::process;
use crate::lib::searchDialog::search_entry;
use crate::lib::style::*;
use crate::lib::time;
use crate::ui::entry;
use crate::ui::node::{Node, Sides, Style, TRANSPARENT, levelbar};
use crate::ui::runtime::{self, Timer};
use crate::ui::state::global_state;
use crate::ui::wayland::{Anchor, Layer};
use crate::ui::window::{self, Spec, Win};

/// The wait before a blocked app runs.
const WAIT_MS: u64 = 10_000;
/// How long a blocked app may run, and the warning before it closes.
const RUN_SECS: u64 = 300;
const WARN_SECS: u64 = 15;
/// The longest timed task; more is taken as part of its name.
const MAX_MINUTES: u64 = 600;

thread_local! {
    static BREAK_TIMERS: RefCell<Vec<Timer>> = const { RefCell::new(Vec::new()) };
    static CLOSING_NOTIF: Cell<u32> = const { Cell::new(0) };
    /// the break bar's repaint timer is armed
    static TICKING: Cell<bool> = const { Cell::new(false) };
    /// ends a timed task
    static END: RefCell<Option<time::WallTimer>> = const { RefCell::new(None) };
}

global_state! {
    pub fn focus_text() -> String = String::new();
    /// start of the wait before a blocked app runs
    fn break_start() -> Option<Instant> = None;
    /// when a timed task ends (unix seconds)
    fn ends_at() -> Option<u64> = None;
}
pub fn focus() -> bool {
    !focus_text().peek().is_empty()
}

/// "Biology 25m": the task and its minutes. Only a last word of digits and `m`, so "Chapter 7" stays a name.
fn parse(task: &str) -> (&str, Option<u64>) {
    let (name, last) = task.rsplit_once(char::is_whitespace).unwrap_or(("", task));
    match last.strip_suffix('m').filter(|n| n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()) {
        Some(min @ 1..=MAX_MINUTES) => (name.trim_end(), Some(min)),
        _ => (task, None),
    }
}

fn start(task: &str) {
    let (name, minutes) = parse(task);
    let end = minutes.map(|m| time::now_secs() + m * 60);
    ends_at().set(end);
    if let Some(m) = minutes {
        arm(end.unwrap_or(0), m);
    }
    // the minutes alone name a task without one
    focus_text().set(if name.is_empty() { task } else { name }.to_string());
}

/// On the wall clock: a lid closed past the end finds it over. Early after a clock change: armed again.
fn arm(end: u64, minutes: u64) {
    let t = time::at_wall(end, move || {
        runtime::idle(move || {
            if ends_at().peek() != Some(end) {
                return;
            }
            if time::now_secs() < end {
                return arm(end, minutes);
            }
            stop();
            crate::lib::notifySend::notify_send("Focus", "pause", &format!("{minutes}m"), vec![]);
        });
    });
    END.with(|e| *e.borrow_mut() = t);
}

fn stop() {
    END.with(|e| e.borrow_mut().take());
    ends_at().set(None);
    focus_text().set(String::new());
}

fn end_break() {
    BREAK_TIMERS.with(|t| t.borrow_mut().drain(..).for_each(Timer::cancel));
    break_start().set(None);
}

pub fn cancel_break() {
    if break_start().peek().is_some() {
        end_break();
    }
}

fn active() -> bool {
    BREAK_TIMERS.with(|t| !t.borrow().is_empty())
}

/// The wait shown as a levelbar, then the blocked app runs for at most RUN_SECS.
pub fn start_break(argv: Vec<String>) {
    if active() {
        return;
    }
    break_start().set(Some(Instant::now()));
    let t = runtime::timeout(WAIT_MS, move || {
        end_break();
        runtime::spawn(async move {
            let max = format!("RuntimeMaxSec={RUN_SECS}");
            let mut cmd = vec!["systemd-run", "--user", "--scope", "--collect", "-p", &max, "--"];
            cmd.extend(argv.iter().map(String::as_str));
            let _ = process::status(&cmd).await;
            end_break();
            let id = CLOSING_NOTIF.with(|n| n.replace(0));
            if id != 0 {
                crate::lib::notifd::dismiss(id);
            }
        });
        let t = runtime::timeout((RUN_SECS - WARN_SECS) * 1000, || countdown(WARN_SECS));
        BREAK_TIMERS.with(|x| x.borrow_mut().push(t));
    });
    BREAK_TIMERS.with(|x| x.borrow_mut().push(t));
}

/// The closing warning: a warning icon over the seconds left ("15s", "14s", ...), one card counted down
/// in place each second until the app closes.
fn countdown(left: u64) {
    let text = format!("{left}s");
    match CLOSING_NOTIF.with(Cell::get) {
        0 => CLOSING_NOTIF.with(|n| n.set(crate::lib::notifySend::notify_send("Focus", "warning", &text, vec![]))),
        id => crate::lib::notifd::update_local(id, &text),
    }
    if left > 1 {
        let t = runtime::timeout(1000, move || countdown(left - 1));
        BREAK_TIMERS.with(|x| x.borrow_mut().push(t));
    }
}

pub fn toggle_focus() {
    if active() {
        return;
    }
    if focus() {
        stop();
    } else {
        window::toggle("focusMenu");
    }
}

pub fn focus_menu() {
    let e = entry::new("");
    e.borrow_mut().max_len = Some(60);
    let activate = {
        let e = e.clone();
        Rc::new(move || {
            let text = e.borrow().text.trim().to_string();
            if text.is_empty() {
                return;
            }
            start(&text);
            window::set_visible("focusMenu", false);
        })
    };
    let ec = e.clone();
    input_control(
        "focusMenu",
        move |_| {
            let base = window();
            let header = search_entry(&base, &ec);
            background_section(&base, header, None, 0.0, 400.0)
        },
        Opts { focus: Some("entry"), entries: vec![EntryBinding { id: "entry", entry: e, on_activate: Some(activate), on_key: None }], ..Default::default() },
    );
}

/// The task, and the minutes left of a timed one.
fn task_label(s: Style) -> Node {
    let task = focus_text().peek();
    let Some(end) = ends_at().peek() else { return Node::label(s, task) };
    let left = format!("{}m", end.saturating_sub(time::now_secs()).div_ceil(60));
    let mut dim = s.inherit();
    dim.color = blue3();
    let mut kids = vec![Node::label(dim, left)];
    if parse(&task).1.is_none() {
        kids.insert(0, Node::label(s.inherit(), task));
    }
    Node::hbox(s, SPACE_M, kids)
}

pub fn focus_task() -> Rc<Win> {
    let spec = Spec { name: "focusTask", anchor: Anchor::Top, layer: Layer::Top, per_monitor: true, ..Default::default() };
    let w = Win::new(spec, |_| {
        let base = window();
        let mut l = base.inherit();
        l.margin = Sides::trbl(SWAY_GAP, SPACE_L, SPACE_L, SPACE_L);
        l = l.border(Sides::trbl(0.0, BORDER, BORDER, BORDER), blue3());
        l.font.size = 32.0;
        l.font.weight = 700;
        l.background = Some(dark1());
        let text = Style { padding: Sides::vh(SPACE_S, SPACE_M), ..l.inherit() };
        let start = break_start().peek();
        let progress = start.map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0 / WAIT_MS as f64);
        // the bar overlays the card's bottom edge, so the card keeps its size
        Node::vbox(
            base.inherit(),
            0.0,
            vec![Node::bottom_bar(l, task_label(text), levelbar(&base, progress, blue3(), TRANSPARENT, 6.0).show(start.is_some()))],
        )
    });
    let fw = Rc::downgrade(&w);
    focus_text().subscribe(move || {
        if let Some(w) = fw.upgrade() {
            w.show_redraw(focus());
        }
    });
    grayscale(false);
    // sway stalls on the profile: the task's label goes up (or away) first
    focus_text().subscribe(|| runtime::after_flush(|| grayscale(focus())));
    w.watch(&break_start());
    w.watch(&time::now()); // the minutes left; hidden, it doesn't paint
    // the break bar steps at ~15Hz while it runs, not on every frame
    let fw = Rc::downgrade(&w);
    break_start().subscribe(move || {
        if break_start().peek().is_some() && !TICKING.with(|t| t.replace(true)) {
            tick_bar(fw.clone());
        }
    });
    w
}

/// Grays every output through a sway ICC profile (Vulkan renderer only); off restores sway's
/// default gamma22. Reset at start so a crash mid-focus never leaves the screen gray.
fn grayscale(on: bool) {
    let path = crate::lib::xdg::runtime_dir().map(|d| format!("{d}/flurry-gray.icc"));
    match path {
        Some(p) if on && crate::lib::xdg::write_atomic(&p, &gray_icc(), 0o600).is_ok() => crate::lib::sway::command(&format!("output * color_profile icc {p}")),
        _ => crate::lib::sway::command("output * color_profile gamma22"),
    }
}

/// A v2 display profile whose only output table (B2A0, Lab PCS) maps L* to a neutral gray:
/// 2-point CLUT copying L to all channels, then output curves L -> Y -> gamma 2.2.
/// A matrix/shaper profile can't do this: lcms inverts the matrix, and a gray one is singular.
fn gray_icc() -> Vec<u8> {
    const N: usize = 4096;
    let be32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
    let be16 = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_be_bytes());
    let d50 = [0xF6D6, 0x1_0000, 0xD32D];
    let mut wtpt = b"XYZ \0\0\0\0".to_vec();
    d50.iter().for_each(|&x| be32(&mut wtpt, x));
    let mut lut = b"mft2\0\0\0\0\x03\x03\x02\0".to_vec();
    (0..9).for_each(|i| be32(&mut lut, if i % 4 == 0 { 0x1_0000 } else { 0 }));
    be16(&mut lut, 2);
    be16(&mut lut, N as u16);
    (0..3).for_each(|_| [0, 0xFFFF].iter().for_each(|&x| be16(&mut lut, x)));
    // grid order: L varies slowest, so the first 4 points are L=0
    (0..8).for_each(|i| (0..3).for_each(|_| be16(&mut lut, if i < 4 { 0 } else { 0xFFFF })));
    for _ in 0..3 {
        for t in 0..N {
            // v2 Lab: L 100 is 0xFF00
            let l = t as f64 / (N - 1) as f64 * 65535.0 / 65280.0 * 100.0;
            let y = if l > 8.0 { ((l + 16.0) / 116.0).powi(3) } else { l / 903.3 };
            be16(&mut lut, (y.min(1.0).powf(1.0 / 2.2) * 65535.0).round() as u16);
        }
    }
    let tags = [(b"wtpt", wtpt), (b"B2A0", lut)];
    let mut off = 128 + 4 + 12 * tags.len();
    let mut p = vec![0u8; 128];
    be32(&mut p, tags.len() as u32);
    for (sig, data) in &tags {
        p.extend_from_slice(*sig);
        be32(&mut p, off as u32);
        be32(&mut p, data.len() as u32);
        off += data.len().next_multiple_of(4);
    }
    for (_, data) in &tags {
        p.extend_from_slice(data);
        p.resize(p.len().next_multiple_of(4), 0);
    }
    let len = p.len() as u32;
    p[0..4].copy_from_slice(&len.to_be_bytes());
    p[8..12].copy_from_slice(&0x0210_0000u32.to_be_bytes());
    p[12..24].copy_from_slice(b"mntrRGB Lab ");
    p[36..40].copy_from_slice(b"acsp");
    for (i, x) in d50.iter().enumerate() {
        p[68 + 4 * i..72 + 4 * i].copy_from_slice(&x.to_be_bytes());
    }
    p
}

fn tick_bar(w: std::rc::Weak<Win>) {
    let Some(win) = w.upgrade().filter(|_| break_start().peek().is_some()) else {
        return TICKING.with(|t| t.set(false));
    };
    win.redraw();
    runtime::timeout(66, move || tick_bar(w));
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn minutes() {
        assert_eq!(parse("Biology 25m"), ("Biology", Some(25)));
        assert_eq!(parse("Essay draft  90m"), ("Essay draft", Some(90)));
        assert_eq!(parse("25m"), ("", Some(25)));
        for name in ["Chapter 7", "Write docs", "m", "Exam m", "run 0m", "walk 601m", "x 99999999999999999999m", "5 km", "lab +5m", "é", ""] {
            assert_eq!(parse(name), (name, None));
        }
    }
}
