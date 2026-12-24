// MPD client and playlist control. One connection, parked in `idle` between presses: mpd never times
// an idling client out (others it drops after a minute), so a press never reconnects, and `idle`
// brings every change made elsewhere. A press is one write (`noidle`, its commands, a status read,
// `idle` again) that waits for no reply, not even an earlier press's: mpd answers in order. What it
// changes shows at once; the status read behind it corrects that if mpd did something else.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::settings::{MPD_CROSSFADE, PLAYLISTS};
use crate::ui::runtime;
use crate::ui::state::global_state;

/// Something the user asked for.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Press {
    /// next (true) or previous song
    Skip(bool),
    Toggle,
    /// relative, percent
    Volume(i64),
    /// the queue replaced with the current playlist, playing
    Playlist,
}

/// What each reply on the way answers, in the order sent.
enum Wait {
    Greeting,
    /// `idle`: something changed, or a press's `noidle` ended it (one reply either way)
    Idle,
    /// a command; `quiet`: its ACK is expected (skipping while stopped)
    Command { quiet: bool },
    /// the queue being replaced
    Load,
    /// status and song: ends a press (true: already tried on an earlier connection), or follows an event
    Status(Option<(Press, bool)>),
}

const STATUS: &str = "command_list_begin\nstatus\ncurrentsong\ncommand_list_end\n";
const IDLE: &str = "idle player mixer playlist\n";

thread_local! {
    static LINK: RefCell<Option<Link>> = const { RefCell::new(None) };
    static CONNECTING: Cell<bool> = const { Cell::new(false) };
    /// pressed before the connection's first status: run once it's in
    static PRESSED: RefCell<Vec<(Press, bool)>> = const { RefCell::new(Vec::new()) };
    static STARTED: Cell<bool> = const { Cell::new(false) };
    /// songs in the queue, as of the last status
    static LEN: Cell<usize> = const { Cell::new(0) };
    /// a `Load` is unanswered, and the playlist changed again since: loaded once LEN is current
    static LOADING: Cell<bool> = const { Cell::new(false) };
    static AGAIN: Cell<bool> = const { Cell::new(false) };
    static SCROLL: Cell<f64> = const { Cell::new(0.0) };
}

global_state! {
    pub fn is_playing() -> bool = false;
    pub fn playlist_index() -> usize = 0;
    /// Current mpd song as (title, artist).
    pub fn song() -> (String, String) = Default::default();
    /// mpd's volume, 0..1; None without a mixer.
    pub fn volume() -> Option<f64> = None;
}
/// Current playlist as (name, style color name); None when no playlists are configured.
pub fn playlist() -> Option<(&'static str, &'static str)> {
    PLAYLISTS.get(playlist_index().peek()).copied()
}

/// Longest reply taken from a (possibly remote) server.
const MAX_REPLY: usize = 1 << 20;

struct Link {
    /// the TCP or unix socket; UnixStream only for its Read/Write on the fd
    s: UnixStream,
    /// unsent (a full socket): goes on POLLOUT
    out: Vec<u8>,
    inbuf: Vec<u8>,
    /// the reply being read
    lines: Vec<String>,
    /// bytes in `lines`, bounded with `inbuf` by `MAX_REPLY`
    held: usize,
    waiting: VecDeque<Wait>,
    /// the first status is in: presses go straight out
    ready: bool,
}

impl Link {
    fn send(&mut self, text: &str, waits: impl IntoIterator<Item = Wait>) {
        self.out.extend_from_slice(text.as_bytes());
        self.waiting.extend(waits);
        self.flush();
    }

    /// Acks what mpd sends at once: it writes a reply in pieces with Nagle on, so each would wait out
    /// our delayed ack (40ms). The kernel drops the flag again by itself: set around every exchange.
    /// (Fails on a unix socket, which has no acks.)
    fn quick_ack(&self) {
        let on: libc::c_int = 1;
        unsafe { libc::setsockopt(self.s.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_QUICKACK, (&raw const on).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
    }

    fn flush(&mut self) {
        self.quick_ack();
        while !self.out.is_empty() {
            match self.s.write(&self.out) {
                Ok(n) => drop(self.out.drain(..n)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return runtime::poll_out(self.s.as_raw_fd()),
                // the read side reports the lost connection
                Err(_) => return self.out.clear(),
            }
        }
    }

    /// Reads what's there; false once the connection is gone.
    fn fill(&mut self) -> bool {
        self.flush();
        let mut chunk = [0u8; 4096];
        loop {
            match self.s.read(&mut chunk) {
                Ok(0) => return false,
                Ok(n) => {
                    self.inbuf.extend_from_slice(&chunk[..n]);
                    // an endless reply or line: dropped, and before it can hold the loop
                    if self.inbuf.len() + self.held > MAX_REPLY {
                        return false;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    self.quick_ack();
                    return true;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
    }

    /// The next whole reply and what it answers; Err: mpd's ACK (or not an mpd's greeting).
    fn reply(&mut self) -> Option<(Wait, Result<Vec<String>, String>)> {
        loop {
            let end = self.inbuf.iter().position(|&b| b == b'\n')?;
            let line = String::from_utf8_lossy(&self.inbuf[..end]).into_owned();
            self.inbuf.drain(..=end);
            let greeting = matches!(self.waiting.front(), Some(Wait::Greeting));
            if !greeting && line != "OK" && !line.starts_with("ACK") {
                self.held += line.len() + 1;
                self.lines.push(line);
                continue;
            }
            let lines = std::mem::take(&mut self.lines);
            self.held = 0;
            let ok = if greeting { line.starts_with("OK MPD") } else { line == "OK" };
            return Some((self.waiting.pop_front()?, if ok { Ok(lines) } else { Err(line) }));
        }
    }
}

/// MPD_HOST: `[password@]host`, host being a name, an IPv6 address (bracketed or not), a socket path
/// or `@name` (abstract socket).
fn parse_host(h: &str) -> (Option<&str>, &str) {
    match h.split_once('@') {
        Some((pw, host)) if !pw.is_empty() && !host.is_empty() => (Some(pw), host),
        _ => (None, h),
    }
}

/// `"s"` with mpd's escaping.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn field<'a>(lines: &'a [String], k: &str) -> &'a str {
    lines.iter().find_map(|l| l.strip_prefix(k)).unwrap_or_default()
}

/// A remote host that vanishes never closes the socket: keepalive and a user timeout turn that into
/// a read error after ~25s instead of a reply awaited forever. No Nagle: a press right after another
/// isn't held back for the first one's ack.
fn tune(s: &TcpStream) {
    let _ = s.set_nodelay(true);
    let fd = s.as_raw_fd();
    let set = |level, opt, v: libc::c_int| unsafe {
        libc::setsockopt(fd, level, opt, (&raw const v).cast(), size_of::<libc::c_int>() as libc::socklen_t);
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 10);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 5);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3);
    set(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 25_000);
}

/// Connects on a thread (DNS and connect may block); returns the socket and the password if any.
async fn open() -> Option<(OwnedFd, Option<String>)> {
    let env = std::env::var("MPD_HOST").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "127.0.0.1".into());
    let port = std::env::var("MPD_PORT").ok().and_then(|p| p.parse::<u16>().ok()).filter(|p| *p != 0).unwrap_or(6600);
    runtime::blocking(move || {
        let (pw, host) = parse_host(&env);
        let fd: OwnedFd = if host.starts_with('/') {
            UnixStream::connect(host).ok()?.into()
        } else if let Some(name) = host.strip_prefix('@') {
            use std::os::linux::net::SocketAddrExt;
            UnixStream::connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(name).ok()?).ok()?.into()
        } else {
            let addr = if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
            let s = addr.to_socket_addrs().ok()?.find_map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).ok())?;
            tune(&s);
            s.into()
        };
        Some((fd, pw.map(String::from)))
    })
    .await
    .flatten()
}

/// By the first press, not at launch: connecting would socket-activate an unused mpd. Lost (mpd
/// stopped), it comes back with the next press.
fn connect() {
    if CONNECTING.replace(true) {
        return;
    }
    runtime::spawn(async {
        let got = open().await;
        CONNECTING.set(false);
        match got {
            Some((fd, pw)) => attach(fd, pw),
            None => PRESSED.with(|p| p.borrow_mut().clear()),
        }
    });
}

/// Takes the connection over: password, first status and `idle` go out without waiting for the greeting.
fn attach(fd: OwnedFd, pw: Option<String>) {
    let raw: RawFd = fd.as_raw_fd();
    runtime::set_nonblocking(raw, true);
    let mut link = Link { s: UnixStream::from(fd), out: vec![], inbuf: vec![], lines: vec![], held: 0, waiting: VecDeque::from([Wait::Greeting]), ready: false };
    if let Some(pw) = pw {
        link.send(&format!("password {}\n", quote(&pw)), [Wait::Command { quiet: false }]);
    }
    link.send(&format!("{STATUS}{IDLE}"), [Wait::Status(None), Wait::Idle]);
    LINK.with(|l| *l.borrow_mut() = Some(link));
    runtime::watch(raw, read);
}

fn with_link<R>(f: impl FnOnce(&mut Link) -> R) -> Option<R> {
    LINK.with(|l| l.borrow_mut().as_mut().map(f))
}

fn read() {
    let open = with_link(Link::fill) == Some(true);
    // handled without holding LINK: a reply may send
    while let Some((wait, res)) = with_link(Link::reply).flatten() {
        answered(wait, res);
    }
    if !open {
        lost();
    }
}

fn answered(wait: Wait, res: Result<Vec<String>, String>) {
    if let Err(ack) = &res
        && !matches!(wait, Wait::Command { quiet: true })
    {
        eprintln!("flurry: mpd: {ack}");
    }
    match wait {
        Wait::Greeting if res.is_err() => lost(),
        // a press's own status read and `idle` are on their way behind it already
        Wait::Idle => {
            with_link(|l| {
                if l.waiting.is_empty() {
                    l.send(&format!("{STATUS}{IDLE}"), [Wait::Status(None), Wait::Idle]);
                }
            });
        }
        Wait::Load => LOADING.set(false),
        Wait::Status(_) => {
            if let Ok(lines) = res {
                show(&lines);
            }
            with_link(|l| l.ready = true);
            for (p, again) in PRESSED.with(|p| std::mem::take(&mut *p.borrow_mut())) {
                run(p, again);
            }
            if !LOADING.get() && AGAIN.take() {
                run(Press::Playlist, false);
            }
        }
        Wait::Greeting | Wait::Command { .. } => {}
    }
}

/// Publishes a status reply, unless a newer one is on its way: this one predates a press already shown.
fn show(lines: &[String]) {
    LEN.set(field(lines, "playlistlength: ").parse().unwrap_or(0));
    if with_link(|l| l.waiting.iter().any(|w| matches!(w, Wait::Status(_)))) == Some(true) {
        return;
    }
    let file = field(lines, "file: ");
    let title = Some(field(lines, "Title: ")).filter(|t| !t.is_empty()).unwrap_or_else(|| file.rsplit('/').next().unwrap_or_default());
    is_playing().set(field(lines, "state: ") == "play");
    song().set((crate::lib::sanitize::sanitize_display(title), crate::lib::sanitize::sanitize_display(field(lines, "Artist: "))));
    volume().set(field(lines, "volume: ").parse::<f64>().ok().filter(|v| (0.0..=100.0).contains(v)).map(|v| v / 100.0));
}

/// The connection is gone. Presses it left unanswered go again, once, on a new one.
fn lost() {
    let Some(link) = LINK.with(|l| l.borrow_mut().take()) else { return };
    runtime::unwatch(link.s.as_raw_fd());
    LOADING.set(false);
    let mut unanswered: Vec<Press> = link.waiting.iter().filter_map(|w| if let Wait::Status(Some((p, false))) = w { Some(*p) } else { None }).collect();
    if AGAIN.take() {
        unanswered.push(Press::Playlist);
    }
    // whatever was pressed before the first status: this mpd isn't answering
    PRESSED.with(|p| *p.borrow_mut() = unanswered.iter().map(|&p| (p, true)).collect());
    is_playing().set(false);
    song().set(Default::default());
    volume().set(None);
    if !unanswered.is_empty() {
        connect();
    }
}

fn press(p: Press) {
    let ready = with_link(|l| l.ready);
    if ready == Some(true) {
        return run(p, false);
    }
    PRESSED.with(|q| q.borrow_mut().push((p, false)));
    if ready.is_none() {
        connect();
    }
}

/// Appends the current playlist shuffled, then drops the old queue: mpd stops a command list at the
/// first ACK, so a failed add leaves the queue as it was. None without a playlist, or while another
/// one loads (this one follows it, once the queue's new length is known).
fn load(play: bool) -> Option<(String, Wait)> {
    let (name, _) = playlist()?;
    if LOADING.get() {
        AGAIN.set(true);
        return None;
    }
    LOADING.set(true);
    Some((load_list(name, LEN.get(), play), Wait::Load))
}

fn load_list(name: &str, len: usize, play: bool) -> String {
    let drop_old = if len > 0 { format!("delete 0:{len}\n") } else { String::new() };
    let play = if play { "play\n" } else { "" };
    format!("command_list_begin\nadd {}\n{drop_old}shuffle\n{play}command_list_end\n", quote(name))
}

/// Sends `p` and shows what it changes. The first one after launch (but a volume step) also sets
/// crossfade, and replaces the queue with the current (default) playlist so it matches the shown
/// color, unless something is playing (a shell restart must not replace it) or `p` loads its own.
fn run(p: Press, again: bool) {
    let playing = is_playing().peek();
    let mut cmds: Vec<(String, Wait)> = vec![];
    if !matches!(p, Press::Volume(_)) && !STARTED.replace(true) {
        if MPD_CROSSFADE != 0 {
            cmds.push((format!("crossfade {MPD_CROSSFADE}\n"), Wait::Command { quiet: false }));
        }
        if p != Press::Playlist && !playing {
            cmds.extend(load(false));
        }
    }
    let loud = Wait::Command { quiet: false };
    match p {
        // stopped, mpd refuses to skip: `play` alone then starts the queue
        Press::Skip(next) => {
            cmds.push((if next { "next\n" } else { "previous\n" }.into(), Wait::Command { quiet: true }));
            cmds.push(("play\n".into(), loud));
        }
        Press::Toggle => cmds.push((if playing { "pause 1\n" } else { "play\n" }.into(), loud)),
        Press::Volume(n) => cmds.push((format!("volume {n}\n"), loud)),
        Press::Playlist => cmds.extend(load(true)),
    }
    if cmds.is_empty() {
        return;
    }
    let (text, mut waits): (String, Vec<Wait>) = cmds.into_iter().unzip();
    waits.extend([Wait::Status(Some((p, again))), Wait::Idle]);
    with_link(|l| l.send(&format!("noidle\n{text}{STATUS}{IDLE}"), waits));
    match p {
        Press::Toggle => is_playing().set(!playing),
        Press::Volume(n) => volume().set(volume().peek().map(|v| (v + n as f64 / 100.0).clamp(0.0, 1.0))),
        Press::Skip(_) | Press::Playlist => is_playing().set(true),
    }
}

pub fn upd_track(next: bool) {
    press(Press::Skip(next));
}

pub fn play_pause() {
    press(Press::Toggle);
}

pub fn chng_playlist(next: bool) {
    let n = PLAYLISTS.len();
    if n == 0 {
        return;
    }
    let i = playlist_index();
    i.set((i.peek() + if next { 1 } else { n - 1 }) % n);
    press(Press::Playlist);
}

/// Relative mpd volume step in percent (shift+volume keys), same size as the system volume step.
pub fn step_volume(up: bool) {
    press(Press::Volume((crate::lib::audio::VOLUME_STEP * 100.0).round() as i64 * if up { 1 } else { -1 }));
}

/// Quickstatus media block scroll: accumulate and send whole volume steps.
pub fn media_scroll(dy: f64, wheel: bool) {
    let step = crate::lib::scrollStep::scroll_step(dy, wheel, 5.0, 0.6);
    let n = SCROLL.with(|a| {
        let v = a.get() - step;
        let n = v.trunc();
        a.set(v - n);
        n as i64
    });
    if n != 0 {
        press(Press::Volume(n));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpd_host_forms() {
        assert_eq!(parse_host("localhost"), (None, "localhost"));
        assert_eq!(parse_host("pw@[::1]"), (Some("pw"), "[::1]"));
        assert_eq!(parse_host("/run/mpd/socket"), (None, "/run/mpd/socket"));
        assert_eq!(parse_host("@mpd"), (None, "@mpd"));
        assert_eq!(parse_host("pw@@mpd"), (Some("pw"), "@mpd"));
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    fn got(server: &mut UnixStream) -> String {
        let mut buf = [0u8; 4096];
        let n = server.read(&mut buf).unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    fn status(state: &str, title: &str) -> String {
        format!("volume: 50\nplaylistlength: 4\nstate: {state}\nfile: a/{title}.flac\nTitle: {title}\nArtist: x\nOK\n")
    }

    /// A server that answers nothing: presses still go out at once, one write each, and show.
    #[test]
    fn a_press_waits_for_nothing() {
        let (ours, mut server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        STARTED.set(true);
        attach(ours.into(), None);
        assert_eq!(got(&mut server), format!("{STATUS}{IDLE}"));
        server.write_all(format!("OK MPD 0.24.0\n{}", status("play", "one")).as_bytes()).unwrap();
        runtime::iterate(false);
        assert!(is_playing().peek());
        assert_eq!(song().peek().0, "one");

        play_pause();
        assert!(!is_playing().peek(), "shown before any reply");
        assert_eq!(got(&mut server), format!("noidle\npause 1\n{STATUS}{IDLE}"));
        upd_track(true);
        assert_eq!(got(&mut server), format!("noidle\nnext\nplay\n{STATUS}{IDLE}"), "not held back by the unanswered pause");
        step_volume(true);
        assert_eq!(volume().peek(), Some(0.55));
        got(&mut server);

        // the pause's status is older than the skip already shown: not published
        server.write_all(format!("OK\nOK\n{}", status("pause", "one")).as_bytes()).unwrap();
        runtime::iterate(false);
        assert!(is_playing().peek());
        // `idle` fired by itself, its noidle ignored; then the skip (refused: stopped) and the volume step
        server.write_all(format!("changed: player\nOK\nACK [55@0] {{next}} Not playing\nOK\n{}OK\nOK\n{}", status("play", "two"), status("play", "two")).as_bytes()).unwrap();
        runtime::iterate(false);
        assert_eq!((is_playing().peek(), song().peek().0.as_str(), volume().peek()), (true, "two", Some(0.5)));
        assert!(got(&mut server).is_empty(), "already idling");

        // a change made elsewhere: read, and idling again
        server.write_all(b"changed: player\nOK\n").unwrap();
        runtime::iterate(false);
        assert_eq!(got(&mut server), format!("{STATUS}{IDLE}"));
        // shut down, not dropped: a child another test forks holds a copy
        server.shutdown(std::net::Shutdown::Both).unwrap();
        runtime::iterate(false);
        assert_eq!((is_playing().peek(), volume().peek()), (false, None));
        assert!(LINK.with(|l| l.borrow().is_none()) && !CONNECTING.get(), "no press lost: not reconnected");
    }

    /// Against a throwaway mpd with a few songs queued, never the live one
    /// (`MPD_PORT=16600 cargo test live_mpd -- --ignored --nocapture`): how long a press holds the
    /// loop, and how long until mpd confirms it.
    #[test]
    #[ignore = "skips songs on $MPD_PORT's mpd"]
    fn live_mpd() {
        assert!(std::env::var("MPD_PORT").is_ok_and(|p| p != "6600"), "set MPD_PORT to a throwaway mpd");
        let settled = || with_link(|l| l.ready && matches!(l.waiting.front(), Some(Wait::Idle)) && l.waiting.len() == 1) == Some(true);
        let wait = || {
            let end = std::time::Instant::now() + Duration::from_secs(5);
            while !settled() {
                assert!(std::time::Instant::now() < end, "no answer");
                runtime::iterate(false);
            }
        };
        let time = |what: &str, press: &dyn Fn()| {
            let t = std::time::Instant::now();
            press();
            let sent = t.elapsed();
            wait();
            println!("{what}: loop held {sent:?}, confirmed after {:?}, now {:?} playing={}", t.elapsed(), song().peek().0, is_playing().peek());
        };
        time("cold (connects)", &|| upd_track(true));
        let first = song().peek();
        time("next", &|| upd_track(true));
        assert_ne!(song().peek(), first);
        time("prev", &|| upd_track(false));
        assert_eq!(song().peek(), first);
        time("pause", &play_pause);
        assert!(!is_playing().peek());
        time("play", &play_pause);
        assert!(is_playing().peek());
        time("next next prev", &|| [true, true, false].into_iter().for_each(upd_track));
    }

    /// A server that never stops sending is dropped once a reply passes `MAX_REPLY`.
    #[test]
    fn hostile_server_is_bounded() {
        let (ours, mut server) = UnixStream::pair().unwrap();
        attach(ours.into(), None);
        got(&mut server);
        server.write_all(b"OK MPD 0.24.0\n").unwrap();
        std::thread::spawn(move || while server.write_all(b"a: b\n").is_ok() {});
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while LINK.with(|l| l.borrow().is_some()) {
            assert!(std::time::Instant::now() < end, "never dropped");
            runtime::iterate(false);
        }
    }

    #[test]
    fn playlist_replaces_the_queue() {
        assert_eq!(load_list("a", 4, true), "command_list_begin\nadd \"a\"\ndelete 0:4\nshuffle\nplay\ncommand_list_end\n");
        assert_eq!(load_list("a", 0, false), "command_list_begin\nadd \"a\"\nshuffle\ncommand_list_end\n");
    }
}
