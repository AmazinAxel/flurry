// flurry-sideview-broker: what stands between the sandboxed web process and the session. The
// package's launcher runs it with the web sandbox's bwrap command line; it
//   - listens on a Wayland socket of its own, the only one inside the web sandbox, and relays each
//     connection to the compositor through wlfilter (privileged globals hidden),
//   - serves the claude page's chat over a socket at the web process's fd 3 (claude.rs `Service`),
//     running Claude Code in a sandbox of its own: the web process never holds its credentials,
//   - hands bwrap its seccomp filter at fd 4,
//   - relays flurry's stdin to the web process, reading its "show <page> <url>", "hide" and
//     "focus true|false" lines: the panel's layer surface exists only while flurry shows it, with the
//     keyboard exclusively only while flurry says it is focused (wlfilter `Shared`, `Filter::hide`,
//     `Filter::unfocus`), and a shown page's host is reachable,
//   - puts the web process and Claude Code each in a network namespace whose only way out is a relay
//     to public addresses (net.rs),
// and exits with the web process (stopping Claude Code). flurry's stdout pipe goes straight to the
// web process.
//   flurry-sideview-broker --wayland <compositor socket> --listen <proxy socket>
//     [--claude-sandbox <launcher>] -- <bwrap ...>
// std + libc only.

#[allow(dead_code)] // the links' check is flurry's
mod addr;
#[cfg_attr(not(test), allow(dead_code))] // link.rs's Link is the web process's (tests: its own attribute)
mod claude;
mod net;
mod seccomp;
mod wlfilter;

use std::ffi::OsString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Wayland connections at once: the web process opens one or two; more is no use of ours, and
/// each costs a compositor connection.
const MAX_CONNS: usize = 8;
/// flurry's commands waiting for the web process: stdin isn't read beyond this.
const MAX_RELAY: usize = 1 << 20;
/// A longer command line is none of flurry's: it is relayed, not parsed.
const MAX_LINE: usize = 4096;

/// What flurry's commands mean here.
#[derive(Debug, PartialEq, Eq)]
enum Cmd<'a> {
    Show(&'a str),
    Hide,
    Focus(bool),
}

/// The commands in `bytes` (whole lines, one more partial one kept in `line`), in order.
fn read_lines(line: &mut Vec<u8>, bytes: &[u8], mut run: impl FnMut(Cmd)) {
    for &b in bytes {
        if b != b'\n' {
            if line.len() < MAX_LINE {
                line.push(b);
            }
            continue;
        }
        let text = String::from_utf8_lossy(line);
        let mut words = text.split_whitespace();
        match words.next().filter(|_| line.len() < MAX_LINE) {
            Some("focus") => run(Cmd::Focus(words.next() == Some("true"))),
            Some("hide") => run(Cmd::Hide),
            Some("show") => {
                if let Some(url) = words.nth(1) {
                    run(Cmd::Show(url));
                }
            }
            _ => {}
        }
        line.clear();
    }
}

struct Args {
    wayland: PathBuf,
    listen: PathBuf,
    claude_sandbox: Option<PathBuf>,
    cmd: Vec<OsString>,
}

fn args(mut it: impl Iterator<Item = OsString>) -> Option<Args> {
    let (mut wayland, mut listen, mut claude_sandbox) = (None, None, None);
    loop {
        let a = it.next()?;
        match a.to_str()? {
            "--wayland" => wayland = Some(PathBuf::from(it.next()?)),
            "--listen" => listen = Some(PathBuf::from(it.next()?)),
            "--claude-sandbox" => claude_sandbox = Some(PathBuf::from(it.next()?)),
            "--" => break,
            _ => return None,
        }
    }
    let cmd: Vec<OsString> = it.collect();
    (!cmd.is_empty()).then_some(Args { wayland: wayland?, listen: listen?, claude_sandbox, cmd })
}

/// Our own soft limit on open files as it was: the sandboxes' (select() can't take a higher one).
static FILES: AtomicU64 = AtomicU64::new(0);

/// Sets the soft limit on open files, to the hard one at most; what it was.
fn limit_files(soft: u64) -> u64 {
    let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) };
    let was = l.rlim_cur;
    l.rlim_cur = soft.min(l.rlim_max);
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) };
    was
}

/// In a sandbox's child, before it runs: its network, and its limit on files.
fn enter(relay: RawFd) -> std::io::Result<()> {
    limit_files(FILES.load(Relaxed));
    net::enter(relay)
}

/// Claude Code's network: public addresses only, for as long as the box lives.
fn tool_net() -> std::io::Result<claude::Net> {
    let (ours, theirs) = net::pair()?;
    Ok(claude::Net { enter: Box::new(move || enter(theirs.as_raw_fd())), start: Box::new(move || Ok(Box::new(net::start(&ours)?))) })
}

fn untrusted_filter() -> std::io::Result<OwnedFd> {
    seccomp::memfd(seccomp::Profile::Untrusted)
}

fn tool_filter() -> std::io::Result<OwnedFd> {
    seccomp::memfd(seccomp::Profile::Tool)
}

/// `fd` again at 10 or above (close-on-exec): the child's dup2 onto 3 and 4 can't clobber it.
fn high(fd: &OwnedFd) -> std::io::Result<OwnedFd> {
    let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(n) }) }
}

fn pollfd(fd: i32, events: i16) -> libc::pollfd {
    libc::pollfd { fd, events, revents: 0 }
}

#[cfg_attr(test, allow(dead_code))]
fn main() {
    let Some(a) = args(std::env::args_os().skip(1)) else {
        eprintln!("usage: flurry-sideview-broker --wayland <socket> --listen <socket> [--claude-sandbox <launcher>] -- <command...>");
        std::process::exit(2);
    };
    // two relays' connections and what the web process can queue in descriptors: more than the usual
    // 1024, and running out would starve them all
    FILES.store(limit_files(1 << 16), Relaxed);
    // a dead broker's socket is stale; the directory is the launcher's, 0700
    let _ = std::fs::remove_file(&a.listen);
    let listener = match UnixListener::bind(&a.listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("flurry-sideview-broker: {}: {e}", a.listen.display());
            std::process::exit(1);
        }
    };
    let _ = std::fs::set_permissions(&a.listen, std::fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);

    let (ours, theirs) = UnixStream::pair().expect("socketpair");
    let (theirs, filter) = match (high(&theirs.into()), untrusted_filter().and_then(|f| high(&f))) {
        (Ok(t), Ok(f)) => (t, f),
        _ => {
            eprintln!("flurry-sideview-broker: no sandbox descriptors");
            std::process::exit(1);
        }
    };
    let (t, f) = (theirs.as_raw_fd(), filter.as_raw_fd());
    let parent = unsafe { libc::getpid() };
    // flurry's commands reach the web process through us (read on the way)
    let mut pipe = [0; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        eprintln!("flurry-sideview-broker: no stdin pipe");
        std::process::exit(1);
    }
    let (pipe_r, pipe_w) = unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
    let Ok((net_ours, net_theirs)) = net::pair() else {
        eprintln!("flurry-sideview-broker: no network socket");
        std::process::exit(1);
    };
    let mut cmd = Command::new(&a.cmd[0]);
    cmd.args(&a.cmd[1..]).stdin(Stdio::from(pipe_r));
    unsafe {
        cmd.pre_exec(move || {
            enter(net_theirs.as_raw_fd())?;
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            // dup2 clears close-on-exec: the web process's chat socket, bwrap's filter
            if libc::dup2(t, 3) < 0 || libc::dup2(f, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("flurry-sideview-broker: {}: {e}", a.cmd[0].to_string_lossy());
            let _ = std::fs::remove_file(&a.listen);
            std::process::exit(1);
        }
    };
    drop((theirs, filter));
    let mut network = match net::start(&net_ours) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("flurry-sideview-broker: network: {e}");
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&a.listen);
            std::process::exit(1);
        }
    };
    // flurry's stdout is the web process's alone from here: its exit is the pipe's end
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        unsafe { libc::dup2(null.as_raw_fd(), 1) };
    }
    for fd in [0, pipe_w.as_raw_fd()] {
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK) };
    }
    let mut to_child = Some(pipe_w);
    let mut stdin_open = true;
    let mut relay: Vec<u8> = vec![];
    let mut line: Vec<u8> = vec![];
    let shared: Rc<wlfilter::Shared> = Rc::default();
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;

    let mut chat = claude::Chat::default();
    chat.sandbox = a.claude_sandbox.map(|script| claude::Sandbox { script, seccomp: tool_filter, net: tool_net });
    let mut service = Some(claude::Service::new(ours, chat));
    let mut conns: Vec<wlfilter::Conn> = vec![];
    // a connection that can't be taken for now isn't waited on: it would wake us forever
    let mut stuck = false;
    loop {
        let stdin = if stdin_open && relay.len() < MAX_RELAY { 0 } else { -1 };
        let out = to_child.as_ref().filter(|_| !relay.is_empty()).map_or(-1, |f| f.as_raw_fd());
        let mut fds = vec![pollfd(pidfd, libc::POLLIN), pollfd(if stuck { -1 } else { listener.as_raw_fd() }, libc::POLLIN), pollfd(stdin, libc::POLLIN), pollfd(out, libc::POLLOUT)];
        fds.extend(service.as_ref().map_or([pollfd(-1, 0); 3], |s| s.poll_fds()));
        for c in &conns {
            let (cl, sv) = c.interest();
            fds.extend([cl, sv]);
        }
        let pending = service.as_ref().is_some_and(claude::Service::pending);
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, if pending { 0 } else { -1 }) };
        if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
        // the web process exited
        if fds[0].revents != 0 {
            break;
        }
        // each side only when it has something: a frame's relay doesn't wake the chat, nor the reverse
        let mut ready = fds[7..].chunks(2).map(|c| c.iter().any(|p| p.revents != 0));
        let before = conns.len();
        conns.retain_mut(|c| !ready.next().unwrap_or(false) || c.pump());
        stuck &= conns.len() == before;
        // the web process closed its end: Claude Code goes with the service
        if (pending || fds[4..7].iter().any(|p| p.revents != 0)) && service.as_mut().is_some_and(|s| !s.step()) {
            service = None;
        }
        if fds[1].revents != 0 {
            loop {
                let client = match listener.accept() {
                    Ok((client, _)) => client,
                    Err(e) => {
                        stuck = e.kind() != std::io::ErrorKind::WouldBlock && !conns.is_empty();
                        break;
                    }
                };
                if conns.len() >= MAX_CONNS {
                    continue;
                }
                let Ok(server) = UnixStream::connect(&a.wayland) else { continue };
                if client.set_nonblocking(true).is_ok() && server.set_nonblocking(true).is_ok() {
                    conns.push(wlfilter::Conn::new(client.into(), server.into(), shared.clone()));
                }
            }
        }
        if fds[2].revents != 0 {
            let mut buf = [0u8; 65536];
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 || (n < 0 && !matches!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted)) {
                stdin_open = false;
            } else if n > 0 {
                let bytes = &buf[..n as usize];
                relay.extend_from_slice(bytes);
                // before the web process reads it: what it then asks for finds the panel shown and focused
                read_lines(&mut line, bytes, |cmd| match cmd {
                    Cmd::Show(url) => {
                        shared.visible.set(true);
                        network.allow(url);
                    }
                    Cmd::Hide => {
                        shared.visible.set(false);
                        conns.iter_mut().for_each(wlfilter::Conn::hide);
                    }
                    Cmd::Focus(focused) => {
                        shared.focused.set(focused);
                        if !focused {
                            conns.retain_mut(|c| c.unfocus());
                        }
                    }
                });
            }
        }
        if let Some(w) = to_child.as_ref().filter(|_| !relay.is_empty()) {
            let n = unsafe { libc::write(w.as_raw_fd(), relay.as_ptr().cast(), relay.len()) };
            if n > 0 {
                relay.drain(..n as usize);
            } else if n < 0 && !matches!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) {
                relay.clear();
                to_child = None;
            }
        }
        // flurry's EOF, once relayed, is the web process's
        if !stdin_open && relay.is_empty() {
            to_child = None;
        }
    }
    drop(service);
    drop(conns);
    let _ = std::fs::remove_file(&a.listen);
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_flurrys_lines() {
        let mut line = vec![];
        let mut read = |b: &[u8]| {
            let mut v = vec![];
            read_lines(&mut line, b, |c| v.push(format!("{c:?}")));
            v
        };
        assert_eq!(read(b"focus true ignore\nshow a http://h/\nhide\nshow b\nshow c https://x"), ["Focus(true)", r#"Show("http://h/")"#, "Hide"]);
        assert_eq!(read(b"/y\nwidth 400\nfocus fal"), [r#"Show("https://x/y")"#]);
        assert_eq!(read(b"se ignore\nhide x\nhidden\n"), ["Focus(false)", "Hide"]);
        // the last word counts, a quick hide and show too
        assert_eq!(read(b"hide\nfocus false exclusive\nfocus true ignore\nshow focus true\n"), ["Hide", "Focus(false)", "Focus(true)", r#"Show("true")"#]);
        let long = [b"show a http://h/", &[b'a'; MAX_LINE][..], b"\nhide\n"].concat();
        assert_eq!(read(&long), ["Hide"]);
    }

    #[test]
    fn parses_args() {
        let v = |s: &[&str]| s.iter().map(OsString::from).collect::<Vec<_>>().into_iter();
        let a = args(v(&["--wayland", "/run/w", "--listen", "/run/l", "--claude-sandbox", "/s", "--", "bwrap", "--x"])).unwrap();
        assert_eq!((a.wayland, a.listen, a.claude_sandbox, a.cmd.len()), ("/run/w".into(), "/run/l".into(), Some("/s".into()), 2));
        assert!(args(v(&["--wayland", "/w", "--listen", "/l", "--"])).is_none());
        assert!(args(v(&["--listen", "/l", "--", "x"])).is_none());
        assert!(args(v(&["--wayland", "/w", "--listen", "/l", "--bogus", "--", "x"])).is_none());
    }
}
