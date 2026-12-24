// i3-ipc over $SWAYSOCK: requests on one kept socket, every subscription on one shared event socket.
// Requests go out at once and never wait: replies come back through the poll loop (sway may be busy
// for a while, say with a mode set). Only the `_now` reads block, at launch, before the loop runs.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;

use crate::lib::json::{self, Json};
use crate::ui::runtime;

const MAGIC: &[u8] = b"i3-ipc";
/// set on event message types
const EVENT: u32 = 0x8000_0000;
const WINDOW: u32 = 3;

fn encode(kind: u32, payload: &str) -> Vec<u8> {
    let mut m = Vec::with_capacity(14 + payload.len());
    m.extend_from_slice(MAGIC);
    m.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    m.extend_from_slice(&kind.to_le_bytes());
    m.extend_from_slice(payload.as_bytes());
    m
}

/// Takes every complete message (type, body) off `buf` in one pass, keeping a partial tail.
fn decode(buf: &mut Vec<u8>) -> Vec<(u32, String)> {
    let mut out = vec![];
    let mut off = 0;
    while let Some(head) = buf.get(off..off + 14) {
        let len = u32::from_le_bytes([head[6], head[7], head[8], head[9]]) as usize;
        let kind = u32::from_le_bytes([head[10], head[11], head[12], head[13]]);
        let Some(body) = buf.get(off + 14..off + 14 + len) else { break };
        out.push((kind, String::from_utf8_lossy(body).into_owned()));
        off += 14 + len;
    }
    buf.drain(..off);
    out
}

fn connect() -> Option<UnixStream> {
    UnixStream::connect(std::env::var_os("SWAYSOCK")?).ok()
}

type ReplyCb = Box<dyn FnOnce(Option<Json>)>;

struct Requests {
    sock: UnixStream,
    /// unsent (a full socket): goes on POLLOUT
    out: Vec<u8>,
    buf: Vec<u8>,
    /// one per request unanswered, in order; None: nobody reads that reply
    waiting: VecDeque<Option<ReplyCb>>,
}

thread_local! {
    static REQUESTS: RefCell<Option<Requests>> = const { RefCell::new(None) };
}

impl Requests {
    fn flush(&mut self) {
        while !self.out.is_empty() {
            match self.sock.write(&self.out) {
                Ok(n) => drop(self.out.drain(..n)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return runtime::poll_out(self.sock.as_raw_fd()),
                // the read side reports the lost connection
                Err(_) => return self.out.clear(),
            }
        }
    }
}

/// Sends a request now; `cb` gets the reply once it comes (None: no sway, or the connection broke).
fn send(kind: u32, payload: &str, cb: Option<ReplyCb>) {
    if REQUESTS.with(|r| r.borrow().is_none()) {
        let Some(sock) = connect().filter(|s| s.set_nonblocking(true).is_ok()) else {
            if let Some(cb) = cb {
                cb(None);
            }
            return;
        };
        adopt(sock);
    }
    REQUESTS.with(|r| {
        if let Some(r) = r.borrow_mut().as_mut() {
            r.out.extend(encode(kind, payload));
            r.waiting.push_back(cb);
            r.flush();
        }
    });
}

fn adopt(sock: UnixStream) {
    runtime::watch(sock.as_raw_fd(), read_replies);
    REQUESTS.with(|r| *r.borrow_mut() = Some(Requests { sock, out: vec![], buf: vec![], waiting: VecDeque::new() }));
}

fn read_replies() {
    let mut chunk = [0u8; 65536];
    let mut open = true;
    let got: Vec<(Option<ReplyCb>, Option<String>)> = REQUESTS.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(r) = slot.as_mut() else { return vec![] };
        r.flush();
        loop {
            match r.sock.read(&mut chunk) {
                Ok(n) if n > 0 => r.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                _ => {
                    open = false;
                    break;
                }
            }
        }
        let mut got: Vec<_> = decode(&mut r.buf).into_iter().map(|(_, body)| (r.waiting.pop_front().flatten(), Some(body))).collect();
        if !open {
            runtime::unwatch(r.sock.as_raw_fd());
            got.extend(r.waiting.drain(..).map(|cb| (cb, None)));
            *slot = None;
        }
        got
    });
    // run outside the borrow: a handler may send
    for (cb, body) in got {
        if let Some(cb) = cb {
            cb(body.and_then(|b| json::parse(&b)));
        }
    }
}

fn request(sock: &mut UnixStream, kind: u32, payload: &str) -> std::io::Result<String> {
    sock.write_all(&encode(kind, payload))?;
    let mut head = [0u8; 14];
    sock.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[6], head[7], head[8], head[9]]) as usize;
    if len > 16 << 20 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "sway reply too large"));
    }
    let mut body = vec![0; len];
    sock.read_exact(&mut body)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Blocking round trip on a socket of its own, 1s at most. Launch only: nothing is on screen and no
/// binding is served yet.
fn read_now(kind: u32) -> Option<Json> {
    let mut sock = connect()?;
    let t = Some(std::time::Duration::from_secs(1));
    sock.set_read_timeout(t).ok()?;
    sock.set_write_timeout(t).ok()?;
    json::parse(&request(&mut sock, kind, "").ok()?)
}

pub fn tree_now() -> Option<Json> {
    read_now(4)
}

pub fn command(cmd: &str) {
    send(0, cmd, None);
}

pub fn outputs(cb: impl FnOnce(Option<Json>) + 'static) {
    send(3, "", Some(Box::new(cb)));
}

pub fn tree(cb: impl FnOnce(Option<Json>) + 'static) {
    send(4, "", Some(Box::new(cb)));
}

pub fn workspaces(cb: impl FnOnce(Option<Json>) + 'static) {
    send(1, "", Some(Box::new(cb)));
}

/// The event type sway numbers `name` with (the low bits of its message type).
fn event_kind(name: &str) -> Option<u32> {
    Some(match name {
        "workspace" => 0,
        "output" => 1,
        "mode" => 2,
        "window" => WINDOW,
        "barconfig_update" => 4,
        "binding" => 5,
        "shutdown" => 6,
        "tick" => 7,
        "bar_state_update" => 0x14,
        "input" => 0x15,
        _ => return None,
    })
}

/// An event's "change" (sway writes it first), read without parsing the rest. A "change" inside a
/// string value is escaped, so the first unescaped one is the event's own.
fn change_of(body: &str) -> Option<&str> {
    let rest = &body[body.find("\"change\"")? + 8..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    rest.split('"').next()
}

type EventCb = Rc<dyn Fn(&Json)>;

struct Events {
    sock: UnixStream,
    buf: Vec<u8>,
    /// event types already subscribed on `sock`
    subscribed: Vec<u32>,
    subs: Vec<(Vec<u32>, EventCb)>,
}

thread_local! {
    static EVENTS: RefCell<Option<Events>> = const { RefCell::new(None) };
}

/// Subscribes to `events`; `cb` gets each event body. All subscribers share one socket and each
/// event is parsed once. Window title changes are dropped unparsed: nothing here uses them, and
/// terminals send one per prompt.
pub fn subscribe(events: &[&str], cb: impl Fn(&Json) + 'static) {
    let kinds: Vec<u32> = events.iter().filter_map(|e| event_kind(e)).collect();
    if kinds.is_empty() {
        return;
    }
    EVENTS.with(|ev| {
        let mut ev = ev.borrow_mut();
        if ev.is_none() {
            let Some(sock) = connect() else { return };
            if sock.set_nonblocking(true).is_err() {
                return;
            }
            runtime::watch(sock.as_raw_fd(), read_events);
            *ev = Some(Events { sock, buf: vec![], subscribed: vec![], subs: vec![] });
        }
        let Some(e) = ev.as_mut() else { return };
        let new: Vec<&str> = events.iter().copied().filter(|n| event_kind(n).is_some_and(|k| !e.subscribed.contains(&k))).collect();
        if !new.is_empty() {
            // its reply comes back among the events (not an event type: skipped)
            let list = format!("[{}]", new.iter().map(|n| json::quote(n)).collect::<Vec<_>>().join(","));
            if (&e.sock).write_all(&encode(2, &list)).is_err() {
                return;
            }
            e.subscribed.extend(new.iter().filter_map(|n| event_kind(n)));
        }
        e.subs.push((kinds, Rc::new(cb)));
    });
}

fn read_events() {
    let mut chunk = [0u8; 65536];
    // None: the socket is gone
    let got = EVENTS.with(|ev| {
        let mut ev = ev.borrow_mut();
        let e = ev.as_mut()?;
        loop {
            match (&e.sock).read(&mut chunk) {
                Ok(n) if n > 0 => e.buf.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                // EOF or a reset socket: poll() would report it forever
                _ => {
                    runtime::unwatch(e.sock.as_raw_fd());
                    *ev = None;
                    return None;
                }
            }
        }
        Some((decode(&mut e.buf), e.subs.clone()))
    });
    let Some((msgs, subs)) = got else { return };
    // run outside the borrow: a handler may subscribe
    for (kind, body) in msgs {
        if kind & EVENT == 0 {
            continue;
        }
        let kind = kind & !EVENT;
        if kind == WINDOW && change_of(&body) == Some("title") {
            continue;
        }
        if !subs.iter().any(|(k, _)| k.contains(&kind)) {
            continue;
        }
        let Some(j) = json::parse(&body) else { continue };
        for (k, cb) in &subs {
            if k.contains(&kind) {
                cb(&j);
            }
        }
    }
}

/// Next/previous workspace from `cur` (the tracked focused one), clamped to 1-9; `take` moves the
/// focused window along.
pub fn step_workspace(cur: i64, forward: bool, take: bool) {
    let t = (cur + if forward { 1 } else { -1 }).clamp(1, 9);
    if t == cur {
        return;
    }
    command(&if take { format!("move container to workspace number {t}, workspace number {t}") } else { format!("workspace number {t}") });
}

thread_local! {
    /// the focused workspace holds windows other than TERMINAL_TILED_WITH: kept current from
    /// events so a keypress needs no tree read
    static TERMINAL_FLOATS: Cell<bool> = const { Cell::new(false) };
    static TERMINAL_QUEUED: Cell<bool> = const { Cell::new(false) };
}

/// Opens the terminal setting, floating when the focused workspace holds other apps; `args`
/// (whitespace-split, no quoting) are appended: the command it runs.
pub fn open_terminal(args: &str) {
    use crate::settings::{TERMINAL, TERMINAL_FLOATING};
    let float = TERMINAL_FLOATS.get();
    let base = if float { TERMINAL_FLOATING } else { TERMINAL };
    let argv: Vec<String> = base.iter().copied().chain(args.split_whitespace()).map(String::from).collect();
    crate::lib::apps::launch(&argv);
}

/// Re-reads the tree (once per burst, on idle) after workspace focus and window
/// open/close/move: what decides whether the terminal floats.
pub fn watch_terminal() {
    if crate::settings::TERMINAL_FLOATING.is_empty() {
        return;
    }
    refresh_terminal();
    subscribe(&["workspace", "window"], |ev| {
        let c = ev.get("change").str();
        let window = ev.get("container").get("id").int().is_some();
        let relevant = if window { matches!(c, Some("new" | "close" | "move")) } else { c == Some("focus") };
        if relevant && !TERMINAL_QUEUED.with(|q| q.replace(true)) {
            runtime::idle(|| {
                TERMINAL_QUEUED.with(|q| q.set(false));
                refresh_terminal();
            });
        }
    });
}

fn refresh_terminal() {
    use crate::settings::TERMINAL_TILED_WITH;
    fn focused_ws(n: &Json) -> Option<&Json> {
        if n.get("type").str() == Some("workspace") {
            return has_focus(n).then_some(n);
        }
        n.get("nodes").arr().iter().find_map(focused_ws)
    }
    fn has_focus(n: &Json) -> bool {
        n.get("focused").bool() == Some(true) || n.get("nodes").arr().iter().chain(n.get("floating_nodes").arr()).any(has_focus)
    }
    fn other(n: &Json) -> bool {
        let (tiled, floating) = (n.get("nodes").arr(), n.get("floating_nodes").arr());
        if tiled.is_empty() && floating.is_empty() {
            let id = n.get("app_id").str().unwrap_or("");
            return n.get("type").str() != Some("workspace") && !TERMINAL_TILED_WITH.iter().any(|p| id.starts_with(p));
        }
        tiled.iter().chain(floating).any(other)
    }
    tree(|t| {
        if let Some(t) = t {
            TERMINAL_FLOATS.set(focused_ws(&t).is_some_and(other));
        }
    });
}

/// The focused one's name in a GET_OUTPUTS reply.
pub fn focused_output(outputs: &Json) -> Option<&str> {
    outputs.arr().iter().find(|o| o.get("focused").bool() == Some(true))?.get("name").str()
}

thread_local! {
    static OUTPUT_QUEUED: Cell<bool> = const { Cell::new(false) };
    /// bumped by every focus event: a reply asked for before one is older than it
    static FOCUS_SEQ: Cell<u64> = const { Cell::new(0) };
}

/// Keeps the toolkit's active output on sway's focused one, where windows that aren't per monitor
/// open: from workspace focus events (each names its output), so a keypress reads nothing. Output
/// changes (one unplugged, focus moving with it) re-read it once per burst.
pub fn track_focused_output() {
    if let Some(name) = read_now(3).as_ref().and_then(focused_output) {
        crate::ui::wayland::set_active_output(name);
    }
    subscribe(&["workspace", "output"], |ev| {
        let change = ev.get("change").str();
        let current = ev.get("current").get("output").str();
        // workspace events carry "current", output events don't
        let stale = current.is_none() || change == Some("move");
        if let (Some("focus"), Some(out)) = (change, current) {
            FOCUS_SEQ.set(FOCUS_SEQ.get() + 1);
            crate::ui::wayland::set_active_output(out);
        } else if stale && !OUTPUT_QUEUED.with(|q| q.replace(true)) {
            runtime::idle(|| {
                OUTPUT_QUEUED.set(false);
                let seq = FOCUS_SEQ.get();
                outputs(move |o| {
                    if let Some(name) = o.as_ref().and_then(focused_output).filter(|_| FOCUS_SEQ.get() == seq) {
                        crate::ui::wayland::set_active_output(name);
                    }
                });
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_roundtrip() {
        let mut buf = encode(4, "{}");
        buf.extend(encode(0x8000_0000, "[1]"));
        buf.extend_from_slice(b"i3-ip");
        assert_eq!(decode(&mut buf), vec![(4, "{}".into()), (0x8000_0000, "[1]".into())]);
        assert_eq!(buf, b"i3-ip");
        assert_eq!(decode(&mut buf), vec![]);
    }

    /// However the stream is cut into reads, the same messages come out; corrupted ones never panic.
    #[test]
    fn framing_survives_any_split_and_corruption() {
        let msgs = [(0x8000_0003, r#"{"change":"title"}"#), (4, ""), (0x8000_0000, "é[1]")];
        let whole: Vec<u8> = msgs.iter().flat_map(|(k, b)| encode(*k, b)).collect();
        let want: Vec<(u32, String)> = msgs.iter().map(|(k, b)| (*k, b.to_string())).collect();
        for step in 1..=whole.len() {
            let (mut buf, mut got) = (vec![], vec![]);
            for c in whole.chunks(step) {
                buf.extend_from_slice(c);
                got.extend(decode(&mut buf));
            }
            assert_eq!(got, want);
            assert!(buf.is_empty());
        }
        for i in 0..whole.len() {
            for v in [0, 1, 0x7f, 0xff, b'"', b'\\'] {
                let mut b = whole.clone();
                b[i] = v;
                for (_, body) in decode(&mut b) {
                    let _ = (change_of(&body), json::parse(&body));
                }
            }
        }
    }

    /// A sway that answers late (or never) holds nothing up; replies find their request in order.
    #[test]
    fn requests_never_wait() {
        let (ours, mut sway) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        adopt(ours);
        let got = Rc::new(RefCell::new(vec![]));
        let (a, b) = (got.clone(), got.clone());
        command("workspace number 2");
        workspaces(move |r| a.borrow_mut().push(r.map(|j| j.arr().len())));
        tree(move |r| b.borrow_mut().push(r.map(|j| j.arr().len())));
        let mut sent = vec![0u8; 256];
        let n = sway.read(&mut sent).unwrap();
        sent.truncate(n);
        assert_eq!(decode(&mut sent), vec![(0, "workspace number 2".into()), (1, String::new()), (4, String::new())]);
        runtime::iterate(false);
        assert!(got.borrow().is_empty());
        sway.write_all(&[encode(0, "[{}]"), encode(1, "[1,2]")].concat()).unwrap();
        runtime::iterate(false);
        assert_eq!(*got.borrow(), [Some(2)]);
        // gone: what it still owed fails (shut down, not dropped: a child another test forks holds a copy)
        sway.shutdown(std::net::Shutdown::Both).unwrap();
        runtime::iterate(false);
        assert_eq!(*got.borrow(), [Some(2), None]);
        assert!(REQUESTS.with(|r| r.borrow().is_none()));
    }

    #[test]
    fn change_read_without_parsing() {
        assert_eq!(change_of(r#"{ "change": "title", "container": { "name": "x" } }"#), Some("title"));
        assert_eq!(change_of(r#"{"change":"new","container":{"name":"\"change\": \"title\""}}"#), Some("new"));
        assert_eq!(change_of(r#"{ "container": {} }"#), None);
    }
}
