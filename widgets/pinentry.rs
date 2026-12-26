// gpg-agent's pinentry: `pinentry-flurry` (this binary under that name) speaks Assuan to the agent
// and hands each GETPIN/CONFIRM to the running shell over a unix socket; the shell asks in a
// dimmed modal. No shell running: the request fails (gpg reports it), nothing falls back to a tty.
//
// Socket protocol, one request per connection: `GETPIN|CONFIRM \t error \t desc \t prompt \n`
// (fields still Assuan percent-escaped), answered by `D<pin>` or `C` (cancelled), then closed.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::rc::Rc;

use crate::lib::backgroundSection::{HEADER_ICON, background_section, header_style};
use crate::lib::inputControl::{EntryBinding, Opts, input_control};
use crate::lib::sanitize::sanitize_display;
use crate::lib::style::*;
use crate::ui::entry::{self, wipe_bytes};
use crate::ui::node::{Align, Node, Style};
use crate::ui::state::global_state;
use crate::ui::{runtime, window};

const NAME: &str = "pinentry";
/// GPG_ERR_SOURCE_PINENTRY << 24 | GPG_ERR_CANCELED
const CANCELLED: &str = "ERR 83886179 Operation cancelled <Pinentry>";

fn socket_path() -> Option<String> {
    crate::lib::xdg::runtime_dir().map(|d| format!("{d}/flurry-pinentry.sock"))
}

/// Assuan `%XX` escapes undone.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What the dialog shows of gpg's description: the quoted key owner's name, else its first line.
fn summary(desc: &str) -> String {
    let d = unescape(desc);
    if let Some((_, rest)) = d.split_once('"')
        && let Some((who, _)) = rest.split_once('"')
    {
        let who = who.trim();
        // the name without its `<email>`, unless the email is all there is
        let name = who.strip_suffix('>').and_then(|w| w.rsplit_once('<')).map_or(who, |(n, _)| n.trim());
        return if name.is_empty() { who } else { name }.to_string();
    }
    d.lines().next().unwrap_or("").trim().trim_end_matches(':').to_string()
}

// ---- shell side ----

struct Pending {
    stream: UnixStream,
    buf: Vec<u8>,
    asked: bool,
    id: u64,
    timer: Option<runtime::Timer>,
}

/// A client must send its request line within this, and the dialog cancels itself after DIALOG_MS.
const REQUEST_MS: u64 = 5_000;
const DIALOG_MS: u64 = 120_000;

thread_local! {
    static NEXT_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn current_id() -> Option<u64> {
    PENDING.with(|p| p.borrow().as_ref().map(|p| p.id))
}

/// Drops the pending connection without an answer (client gone or too slow).
fn drop_pending() {
    let Some(mut p) = PENDING.with(|p| p.borrow_mut().take()) else { return };
    if let Some(t) = p.timer.take() {
        t.cancel();
    }
    runtime::unwatch(p.stream.as_raw_fd());
    wipe_bytes(&mut p.buf);
    window::set_visible(NAME, false);
}

thread_local! {
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
}

global_state! {
    fn who() -> String = String::new();
    /// the agent's retry message (bad passphrase): the lock turns red
    fn error() -> bool = false;
    /// CONFIRM: no field, Enter accepts
    fn confirm() -> bool = false;
}

/// Ends the pending request with `reply` (None: cancelled) and hides the dialog (answered for a
/// password copy, it stays until `release`).
fn finish(reply: Option<&[u8]>) {
    let Some(mut p) = PENDING.with(|p| p.borrow_mut().take()) else { return };
    if let Some(t) = p.timer.take() {
        t.cancel();
    }
    runtime::unwatch(p.stream.as_raw_fd());
    runtime::set_nonblocking(p.stream.as_raw_fd(), false);
    let _ = match reply {
        Some(pin) => p.stream.write_all(b"D").and_then(|_| p.stream.write_all(pin)),
        None => p.stream.write_all(b"C"),
    };
    wipe_bytes(&mut p.buf);
    if reply.is_none() || !crate::widgets::pass::pass::copying() {
        window::set_visible(NAME, false);
    }
}

/// The password copy is over: hides the dialog kept up for it, unless it is asking again.
pub fn release() {
    if current_id().is_none() {
        window::set_visible(NAME, false);
    }
}

/// The lock engaged: an open (or still arriving) request is cancelled to the agent and the dialog
/// hidden, its field cleared with it.
pub fn cancel_open() {
    finish(None);
    release(); // answered but kept up for a password copy
}

fn on_readable() {
    let fd = PENDING.with(|p| p.borrow().as_ref().map(|p| p.stream.as_raw_fd()));
    let Some(fd) = fd else { return };
    let mut chunk = [0u8; 1024];
    let mut gone = false;
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let Some(p) = p.as_mut() else { return };
        loop {
            match p.stream.read(&mut chunk) {
                Ok(0) => {
                    gone = true;
                    break;
                }
                Ok(n) => p.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    gone = true;
                    break;
                }
            }
        }
        gone |= p.buf.len() > 16 * 1024;
    });
    // the agent gave up (timeout, gpg killed): the dialog goes with it
    if gone {
        let _ = fd;
        return drop_pending();
    }
    let req = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        if p.asked || !p.buf.contains(&b'\n') {
            return None;
        }
        p.asked = true;
        if let Some(t) = p.timer.take() {
            t.cancel();
        }
        let id = p.id;
        p.timer = Some(runtime::timeout(DIALOG_MS, move || {
            if current_id() == Some(id) {
                finish(None);
            }
        }));
        let line = String::from_utf8_lossy(&p.buf[..p.buf.iter().position(|&b| b == b'\n')?]).into_owned();
        Some(line)
    });
    let Some(line) = req else { return };
    let mut f = line.split('\t');
    let (kind, err, desc) = (f.next().unwrap_or(""), f.next().unwrap_or(""), f.next().unwrap_or(""));
    // nothing opens over the lock screen
    if crate::widgets::lockscreen::lockscreen::locked().peek() || crate::ui::wayland::is_locking() {
        return finish(None);
    }
    // a crafted description can't disguise what it shows
    who().set(sanitize_display(&summary(desc)));
    error().set(!err.is_empty());
    confirm().set(kind == "CONFIRM");
    window::set_visible(NAME, true);
}

/// The uid at the other end of a unix socket (SO_PEERCRED: the kernel's word, not the peer's).
fn peer_uid(fd: std::os::fd::RawFd) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (r == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(cred.uid)
}

/// Only this user's processes on either end (the runtime dir is 0700 already: a second check that
/// costs one syscall).
fn same_user(fd: std::os::fd::RawFd) -> bool {
    peer_uid(fd) == Some(unsafe { libc::geteuid() })
}

fn accept(listener: &UnixListener) {
    while let Ok((stream, _)) = listener.accept() {
        if !same_user(stream.as_raw_fd()) {
            continue;
        }
        // one at a time (the agent serializes pinentries anyway)
        if PENDING.with(|p| p.borrow().is_some()) {
            let _ = (&stream).write_all(b"C");
            continue;
        }
        runtime::set_nonblocking(stream.as_raw_fd(), true);
        let fd = stream.as_raw_fd();
        let id = NEXT_ID.with(|n| {
            n.set(n.get() + 1);
            n.get()
        });
        let timer = runtime::timeout(REQUEST_MS, move || {
            if current_id() == Some(id) && PENDING.with(|p| p.borrow().as_ref().is_some_and(|p| !p.asked)) {
                drop_pending();
            }
        });
        PENDING.with(|p| *p.borrow_mut() = Some(Pending { stream, buf: Vec::new(), asked: false, id, timer: Some(timer) }));
        runtime::watch(fd, on_readable);
    }
}

pub fn pinentry() {
    let Some(path) = socket_path() else { return };
    // single_instance holds the shell lock: a leftover socket is a dead shell's
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("flurry: pinentry socket: {e}");
            return;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            eprintln!("flurry: pinentry socket chmod: {e}");
            return;
        }
    }
    runtime::set_nonblocking(listener.as_raw_fd(), true);
    let fd = listener.as_raw_fd();
    runtime::watch(fd, move || accept(&listener));

    let pin = entry::new("passphrase");
    pin.borrow_mut().password = true;

    let submit = {
        let pin = pin.clone();
        Rc::new(move || {
            let s = pin.borrow_mut().take_secret();
            finish(Some(if confirm().peek() { &s[..0] } else { &s[..] }));
        })
    };

    let build = {
        move |_focus: Option<&str>| {
            let base = window();
            let fg = if error().peek() { red() } else { light3() }; // wrong passphrase: the lock turns red
            let lock = Style { color: fg, ..header_style(&base) };
            let header = Node::hbox(header_style(&base), 0.0, vec![Node::icon(lock, "lock", HEADER_ICON)]).align(Align::Center, Align::Center);
            let mut label = base.inherit();
            label.color = light3();
            label.margin.top = SPACE_M; // the card's SPACE_M gap above + this = its SPACE_L padding below: the name sits centered
            // no field: keys go to the focused (unshown) entry, so nothing typed is drawn
            let w = who().peek();
            let content = (!w.is_empty()).then(|| Node::label(label, w).ellipsize());
            Node::hbox(base.inherit(), 0.0, vec![background_section(&base, header, content, 300.0, 400.0)]).align(Align::Center, Align::Center)
        }
    };

    let w = input_control(
        NAME,
        build,
        Opts {
            focus: Some("pin"),
            entries: vec![EntryBinding { id: "pin", entry: pin, on_activate: Some(submit.clone()), on_key: None }],
            on_key: Some(Rc::new(move |ev: &crate::ui::wayland::KeyEvent| {
                // CONFIRM has no field to take the Enter
                if confirm().peek() && ev.sym == xkbcommon::xkb::Keysym::Return {
                    submit();
                    return true;
                }
                false
            })),
            ..Default::default()
        },
    );
    // Escape (or another modal taking over) hides it: that's a cancel
    let weak = Rc::downgrade(&w);
    w.visibility.subscribe(move || {
        if weak.upgrade().is_some_and(|w| !w.visible()) {
            finish(None);
        }
    });
    w.watch(&who());
    w.watch(&error());
    w.watch(&confirm());
}

// ---- pinentry-flurry: the agent's side, plain blocking std ----

/// `D` line data: `%`, CR and LF escaped.
fn escape_into(out: &mut Vec<u8>, b: &[u8]) {
    for &c in b {
        match c {
            b'%' => out.extend_from_slice(b"%25"),
            b'\r' => out.extend_from_slice(b"%0D"),
            b'\n' => out.extend_from_slice(b"%0A"),
            _ => out.push(c),
        }
    }
}

/// Asks the shell; Some(bytes after `D`) when answered.
fn ask(kind: &str, err: &str, desc: &str, prompt: &str) -> Option<Vec<u8>> {
    let mut s = UnixStream::connect(socket_path()?).ok()?;
    // a socket squatted by another user gets no passphrase
    if !same_user(s.as_raw_fd()) {
        return None;
    }
    let clean = |v: &str| v.replace('\t', " ");
    s.write_all(format!("{kind}\t{}\t{}\t{}\n", clean(err), clean(desc), clean(prompt)).as_bytes()).ok()?;
    // 4096 up front: a PIN never makes it reallocate (and leave an unwiped copy behind)
    let mut reply = Vec::with_capacity(4096);
    crate::ui::entry::mlock(reply.as_ptr(), reply.capacity());
    // capped at the capacity: a longer reply is cut, never reallocated; a failed read wipes what came
    if std::io::Read::take(&mut s, 4096).read_to_end(&mut reply).is_err() {
        wipe_bytes(&mut reply);
        return None;
    }
    if reply.first() != Some(&b'D') {
        wipe_bytes(&mut reply);
        return None;
    }
    reply.remove(0);
    Some(reply)
}

pub fn client() -> ! {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    let (mut desc, mut prompt, mut err) = (String::new(), String::new(), String::new());
    let _ = writeln!(out, "OK Pleased to meet you");
    let _ = out.flush();
    let mut line = String::new();
    while {
        line.clear();
        stdin.read_line(&mut line).is_ok_and(|n| n > 0)
    } {
        let l = line.trim_end_matches(['\r', '\n']);
        let (cmd, arg) = l.split_once(' ').unwrap_or((l, ""));
        let reply: Vec<u8> = match cmd.to_ascii_uppercase().as_str() {
            "SETDESC" => {
                desc = arg.into();
                b"OK".to_vec()
            }
            "SETPROMPT" => {
                prompt = arg.into();
                b"OK".to_vec()
            }
            "SETERROR" => {
                err = arg.into();
                b"OK".to_vec()
            }
            "RESET" => {
                (desc, prompt, err) = (String::new(), String::new(), String::new());
                b"OK".to_vec()
            }
            "GETINFO" => match arg {
                "flavor" => b"D flurry\nOK".to_vec(),
                "version" => format!("D {}\nOK", env!("CARGO_PKG_VERSION")).into_bytes(),
                "pid" => format!("D {}\nOK", std::process::id()).into_bytes(),
                "ttyinfo" => b"D - - - - 0/0 0\nOK".to_vec(),
                _ => b"OK".to_vec(),
            },
            "GETPIN" => {
                let r = ask("GETPIN", &err, &desc, &prompt);
                err.clear();
                match r {
                    Some(mut pin) => {
                        let mut buf = Vec::with_capacity(pin.len() * 3 + 8);
                        crate::ui::entry::mlock(buf.as_ptr(), buf.capacity());
                        if !pin.is_empty() {
                            buf.extend_from_slice(b"D ");
                            escape_into(&mut buf, &pin);
                            buf.push(b'\n');
                        }
                        buf.extend_from_slice(b"OK");
                        wipe_bytes(&mut pin);
                        buf
                    }
                    None => CANCELLED.as_bytes().to_vec(),
                }
            }
            // --one-button is a plain message: nothing to answer
            "CONFIRM" if arg.contains("--one-button") => b"OK".to_vec(),
            "CONFIRM" => {
                let r = ask("CONFIRM", &err, &desc, &prompt);
                err.clear();
                if r.is_some() { b"OK".to_vec() } else { CANCELLED.as_bytes().to_vec() }
            }
            "BYE" => {
                let _ = writeln!(out, "OK closing connection");
                let _ = out.flush();
                std::process::exit(0);
            }
            // SETTITLE, SETOK, SETCANCEL, SETKEYINFO, SETREPEAT, OPTION, MESSAGE, ...: nothing to show
            _ => b"OK".to_vec(),
        };
        let mut reply = reply;
        reply.push(b'\n');
        let ok = out.write_all(&reply).and_then(|_| out.flush()).is_ok();
        wipe_bytes(&mut reply);
        if !ok {
            break;
        }
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_is_this_user() {
        let (a, b) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(a.as_raw_fd()), Some(unsafe { libc::geteuid() }));
        assert!(same_user(b.as_raw_fd()));
        assert_eq!(peer_uid(-1), None);
    }

    #[test]
    fn summary_picks_the_key_owner() {
        let d = "Please enter the passphrase to unlock the OpenPGP secret key:%0A%22Jane <j@x.org>%22%0A4096-bit RSA key";
        assert_eq!(summary(d), "Jane");
        assert_eq!(summary("Key:%0A%22Jane (Work) <j@x.org>%22"), "Jane (Work)");
        assert_eq!(summary("Key:%0A%22<j@x.org>%22"), "<j@x.org>");
        assert_eq!(summary("Unlock the store:%0Amore"), "Unlock the store");
    }

    #[test]
    fn escapes_data_lines() {
        let mut v = vec![];
        escape_into(&mut v, b"a%b\nc\r");
        assert_eq!(v, b"a%25b%0Ac%0D");
    }
}
