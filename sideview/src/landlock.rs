// Landlock for the sideview's sandboxes (broker.rs). bwrap's --share-net keeps the host's network
// namespace, and abstract Unix sockets are scoped to that namespace only: without this, the web
// process could connect to Xwayland's @/tmp/.X11-unix/X0 (no auth cookie), or any other abstract
// socket of the session, past the Wayland filter. The ruleset built here
//   - scopes abstract Unix sockets and signals to the sandbox (ABI 6, Linux 6.12): no connecting
//     to an abstract socket made outside it, no signalling a process outside it,
//   - lets TCP connect only to the given ports, and bind none (ABI 4, Linux 6.7): localhost and
//     LAN services on other ports (MPD, CUPS, the nix cache, ...) are out of reach.
// The broker builds it before the fork and the child applies it right before exec (no allocation
// there): bwrap and everything it starts inherit it. Without Landlock, or with an older ABI, what
// the kernel has is applied and the rest is logged (the namespaces and seccomp still hold).
// std + libc only: flurry's Cargo.toml tests it with the broker.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

const CREATE_RULESET_VERSION: u32 = 1 << 0;
const RULE_NET_PORT: u32 = 2;
const ACCESS_NET_BIND_TCP: u64 = 1 << 0;
const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C)]
struct NetPortAttr {
    allowed_access: u64,
    port: u64,
}

/// The kernel's Landlock ABI version; 0 without Landlock (not built in, or off at boot).
pub fn abi() -> i32 {
    let v = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<RulesetAttr>(), 0usize, CREATE_RULESET_VERSION) };
    if v < 0 { 0 } else { v as i32 }
}

/// What a ruleset holds, by the ABI it was made for.
#[derive(Debug, PartialEq, Eq)]
pub struct Coverage {
    pub scoped: bool,
    pub tcp: bool,
}

/// A ruleset for a sandbox, ready to apply in a child.
pub struct Ruleset {
    fd: OwnedFd,
    pub coverage: Coverage,
}

impl Ruleset {
    /// Abstract sockets and signals scoped, TCP connect limited to `ports`, as far as the kernel
    /// goes; None if it has none of it (no Landlock, or ABI < 4).
    pub fn new(ports: &[u16]) -> std::io::Result<Option<Ruleset>> {
        Self::for_abi(abi(), ports)
    }

    fn for_abi(abi: i32, ports: &[u16]) -> std::io::Result<Option<Ruleset>> {
        let coverage = Coverage { scoped: abi >= 6, tcp: abi >= 4 };
        if !coverage.tcp && !coverage.scoped {
            return Ok(None);
        }
        // fields the kernel doesn't know must be zero (it reads the struct as far as it knows)
        let attr = RulesetAttr {
            handled_access_fs: 0,
            handled_access_net: if coverage.tcp { ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP } else { 0 },
            scoped: if coverage.scoped { SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL } else { 0 },
        };
        let fd = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr, std::mem::size_of::<RulesetAttr>(), 0u32) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // close-on-exec already (the kernel makes it so); the child applies it before its exec
        let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        if coverage.tcp {
            for &port in ports {
                let rule = NetPortAttr { allowed_access: ACCESS_NET_CONNECT_TCP, port: port as u64 };
                if unsafe { libc::syscall(libc::SYS_landlock_add_rule, fd.as_raw_fd(), RULE_NET_PORT, &rule, 0u32) } < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
        }
        Ok(Some(Ruleset { fd, coverage }))
    }

    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Applies ruleset `fd` to the calling thread (and what it executes). Async-signal-safe: for a
/// child between fork and exec.
pub fn restrict_self(fd: RawFd) -> std::io::Result<()> {
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 || libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The ruleset for `what` (logged when the kernel can't do all of it); None without Landlock.
pub fn for_sandbox(what: &str, ports: &[u16]) -> Option<Ruleset> {
    match Ruleset::new(ports) {
        Ok(Some(r)) => {
            if !r.coverage.scoped {
                eprintln!("flurry-sideview: Landlock ABI {} (< 6): {what} can still reach abstract sockets outside it", abi());
            }
            Some(r)
        }
        Ok(None) => {
            eprintln!("flurry-sideview: no Landlock (ABI {}): {what} keeps the host's abstract sockets and TCP ports", abi());
            None
        }
        Err(e) => {
            eprintln!("flurry-sideview: Landlock ruleset for {what}: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    /// Runs `f` in a forked child under `rules`; its exit code comes back.
    fn under(rules: &Ruleset, f: fn() -> i32) -> i32 {
        let fd = rules.fd();
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                if restrict_self(fd).is_err() {
                    libc::_exit(100);
                }
                libc::_exit(f());
            }
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            assert!(libc::WIFEXITED(status), "child died: {status:#x}");
            libc::WEXITSTATUS(status)
        }
    }

    fn abstract_name(tag: &str) -> String {
        format!("flurry-landlock-test-{tag}-{}", std::process::id())
    }

    fn connect_abstract(name: &str) -> std::io::Result<UnixStream> {
        use std::os::linux::net::SocketAddrExt;
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
        UnixStream::connect_addr(&addr)
    }

    #[test]
    fn older_kernels_get_what_they_have() {
        assert!(Ruleset::for_abi(0, &[443]).unwrap().is_none());
        assert!(Ruleset::for_abi(3, &[443]).unwrap().is_none());
        if abi() >= 4 {
            let r = Ruleset::for_abi(4, &[443]).unwrap().unwrap();
            assert_eq!(r.coverage, Coverage { scoped: false, tcp: true });
        }
    }

    #[test]
    fn scopes_abstract_sockets_and_tcp() {
        if abi() < 6 {
            eprintln!("Landlock ABI {} here: skipped", abi());
            return;
        }
        use std::os::linux::net::SocketAddrExt;
        // the "X server": an abstract socket made outside the sandbox
        let name = abstract_name("x");
        let _x = UnixListener::bind_addr(&std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
        // a TCP service on a port that isn't allowed, one on a port that is
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let allowed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        static PORTS: std::sync::OnceLock<(u16, u16)> = std::sync::OnceLock::new();
        NAME.set(name).unwrap();
        PORTS.set((other.local_addr().unwrap().port(), allowed.local_addr().unwrap().port())).unwrap();
        fn probe() -> i32 {
            let (other, allowed) = *PORTS.get().unwrap();
            if connect_abstract(NAME.get().unwrap()).err().and_then(|e| e.raw_os_error()) != Some(libc::EPERM) {
                return 1;
            }
            if std::net::TcpStream::connect(("127.0.0.1", other)).err().and_then(|e| e.raw_os_error()) != Some(libc::EACCES) {
                return 2;
            }
            if std::net::TcpStream::connect(("127.0.0.1", allowed)).is_err() {
                return 3;
            }
            // no listening on TCP either
            if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
                return 4;
            }
            // path sockets (the filtered Wayland socket) and the sandbox's own abstract sockets work
            let mine = abstract_name("inside");
            let Ok(_l) = UnixListener::bind_addr(&std::os::unix::net::SocketAddr::from_abstract_name(mine.as_bytes()).unwrap()) else { return 5 };
            if connect_abstract(&mine).is_err() {
                return 6;
            }
            // no signals out (the parent is outside the domain)
            if unsafe { libc::kill(libc::getppid(), 0) } != -1 {
                return 7;
            }
            0
        }
        let rules = Ruleset::new(&[PORTS.get().unwrap().1]).unwrap().unwrap();
        assert_eq!(rules.coverage, Coverage { scoped: true, tcp: true });
        // without the ruleset the same probe reaches the abstract socket
        assert!(connect_abstract(NAME.get().unwrap()).is_ok());
        assert_eq!(under(&rules, probe), 0);
    }
}
