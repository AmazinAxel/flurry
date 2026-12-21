// flurry-sideview-broker: what stands between the sandboxed web process and the session. The
// package's launcher runs it with the web sandbox's bwrap command line; it
//   - listens on a Wayland socket of its own, the only one inside the web sandbox, and relays each
//     connection to the compositor through wlfilter (privileged globals hidden),
//   - serves the claude page's chat over a socket at the web process's fd 3 (claude.rs `Service`),
//     running Claude Code in a sandbox of its own: the web process never holds its credentials,
//   - hands bwrap its seccomp filter at fd 4,
//   - puts both sandboxes under Landlock (landlock.rs): no abstract sockets or signals outside them
//     (Xwayland's X socket included), TCP connects to the web ports (Claude Code: HTTPS) only,
// and exits with the web process (stopping Claude Code). flurry's stdin/stdout pipes go straight
// to the web process.
//   flurry-sideview-broker --wayland <compositor socket> --listen <proxy socket>
//     [--claude-sandbox <launcher>] -- <bwrap ...>
// std + libc only.

#[cfg_attr(not(test), allow(dead_code))] // the Link side is the web process's (tests: its own attribute)
mod claude;
mod landlock;
mod seccomp;
mod wlfilter;

use std::ffi::OsString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

/// Wayland connections at once: the web process opens one or two; more is no use of ours, and
/// each costs a compositor connection.
const MAX_CONNS: usize = 8;

/// TCP ports the web process may connect to: HTTP, HTTPS, and DNS (glibc's resolver retries a
/// truncated answer over TCP). flurry's package.nix refuses sideview URLs on other ports.
const WEB_PORTS: &[u16] = &[80, 443, 53];
/// Claude Code's: the API over HTTPS, and DNS.
const CLAUDE_PORTS: &[u16] = &[443, 53];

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
    // built here, applied in the child (bwrap and the web process inherit it)
    let web_rules = landlock::for_sandbox("the web process", WEB_PORTS);
    let claude_rules = landlock::for_sandbox("Claude Code", CLAUDE_PORTS);
    let rules = web_rules.as_ref().map_or(-1, |r| r.fd());
    let parent = unsafe { libc::getpid() };
    let mut cmd = Command::new(&a.cmd[0]);
    cmd.args(&a.cmd[1..]);
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            // dup2 clears close-on-exec: the web process's chat socket, bwrap's filter
            if libc::dup2(t, 3) < 0 || libc::dup2(f, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if rules >= 0 {
                landlock::restrict_self(rules)?;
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
    drop((theirs, filter, web_rules));
    // flurry's pipes are the web process's alone from here: its exit is their end
    if let Ok(null) = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null") {
        unsafe {
            libc::dup2(null.as_raw_fd(), 0);
            libc::dup2(null.as_raw_fd(), 1);
        }
    }
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;

    let mut chat = claude::Chat::default();
    let landlock = claude_rules.as_ref().map_or(-1, |r| r.fd());
    chat.sandbox = a.claude_sandbox.map(|script| claude::Sandbox { script, seccomp: tool_filter, landlock });
    let mut service = Some(claude::Service::new(ours, chat));
    let mut conns: Vec<wlfilter::Conn> = vec![];
    loop {
        let mut fds = vec![pollfd(pidfd, libc::POLLIN), pollfd(listener.as_raw_fd(), libc::POLLIN)];
        if let Some(s) = &service {
            fds.extend(s.poll_fds());
        }
        for c in &conns {
            let (cl, sv) = c.interest();
            fds.extend([cl, sv]);
        }
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
        // the web process exited
        if fds[0].revents != 0 {
            break;
        }
        if fds[1].revents != 0 {
            while let Ok((client, _)) = listener.accept() {
                if conns.len() >= MAX_CONNS {
                    continue;
                }
                let Ok(server) = UnixStream::connect(&a.wayland) else { continue };
                if client.set_nonblocking(true).is_ok() && server.set_nonblocking(true).is_ok() {
                    conns.push(wlfilter::Conn::new(client.into(), server.into()));
                }
            }
        }
        // the web process closed its end: Claude Code goes with the service
        if service.as_mut().is_some_and(|s| !s.step()) {
            service = None;
        }
        conns.retain_mut(|c| c.pump());
    }
    drop(service);
    drop(conns);
    drop(claude_rules);
    let _ = std::fs::remove_file(&a.listen);
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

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
