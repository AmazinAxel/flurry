// A filtering Wayland proxy for the sideview's web process. The broker (broker.rs) listens on a
// socket that is the only compositor socket inside the web sandbox, and relays each connection to
// the real one, hiding every global that isn't in ALLOWED: a page exploit gets no virtual keyboard
// or pointer, screen capture, clipboard monitoring (data-control), input method, window list,
// gamma or output control. sway's own wp-security-context-v1 can't be used: it hides layer-shell,
// which the panel is.
//
// Only the registry is understood: wl_display.get_registry requests name the registry objects;
// their global events are dropped unless allowed (and their global_remove with them), and a bind
// of any name not announced as allowed ends the connection. Everything else is relayed as is,
// message by message, with its file descriptors.
// std + libc only: flurry's Cargo.toml tests it (CI can't build Servo).

use std::collections::{HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// What the panel, Servo's GL (Mesa's EGL/Vulkan WSI) and the page clipboard (wl_data_device:
/// focus-gated, unlike data-control) use.
pub const ALLOWED: &[&str] = &[
    "wl_compositor",
    "wl_subcompositor",
    "wl_shm",
    "wl_seat",
    "wl_output",
    "wl_data_device_manager",
    "xdg_wm_base",
    "zwlr_layer_shell_v1",
    "wp_viewporter",
    "wp_fractional_scale_manager_v1",
    "wp_single_pixel_buffer_manager_v1",
    "zwp_linux_dmabuf_v1",
    "wl_drm",
    "wp_linux_drm_syncobj_manager_v1",
    "wp_presentation",
    "wp_fifo_manager_v1",
    "wp_commit_timing_manager_v1",
];

/// libwayland reads at most this many fds per receive (MAX_FDS_OUT): never send more at once.
const MAX_FDS_PER_SEND: usize = 28;
/// The kernel's limit per message (SCM_MAX_FD).
const MAX_FDS_RECV: usize = 253;
/// A side isn't read while this much waits to go to the other.
const BACKLOG: usize = 4 << 20;

const WL_DISPLAY: u32 = 1;
const GET_REGISTRY: u16 = 1;
const BIND: u16 = 0;
const GLOBAL: u16 = 0;
const GLOBAL_REMOVE: u16 = 1;

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Forward,
    Drop,
    /// a protocol violation (or a bind of a hidden global): the connection ends
    Kill,
}

fn word(msg: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(msg.get(at..at + 4)?.try_into().ok()?))
}

/// (object, opcode, size) of the message at the start of `buf`; None if its header isn't all in.
fn header(buf: &[u8]) -> Option<(u32, u16, usize)> {
    let (obj, op) = (word(buf, 0)?, word(buf, 4)?);
    Some((obj, (op & 0xffff) as u16, (op >> 16) as usize))
}

/// A wl_registry.global event's (name, interface).
fn global(msg: &[u8]) -> Option<(u32, &str)> {
    let name = word(msg, 8)?;
    let len = word(msg, 12)? as usize;
    let bytes = msg.get(16..16 + len)?;
    let (nul, text) = bytes.split_last()?;
    let version_at = 16 + len.div_ceil(4) * 4;
    if *nul != 0 || version_at + 4 > msg.len() {
        return None;
    }
    Some((name, std::str::from_utf8(text).ok()?))
}

/// One connection's view of the registry.
#[derive(Default)]
pub struct Filter {
    registries: HashSet<u32>,
    /// global names announced to the client (all allowed ones)
    allowed: HashSet<u32>,
    logged: HashSet<String>,
}

impl Filter {
    /// A whole request from the client.
    pub fn request(&mut self, msg: &[u8]) -> Verdict {
        let Some((obj, op, _)) = header(msg) else { return Verdict::Kill };
        if obj == WL_DISPLAY && op == GET_REGISTRY {
            let Some(id) = word(msg, 8) else { return Verdict::Kill };
            self.registries.insert(id);
        } else if self.registries.contains(&obj) && op == BIND {
            match word(msg, 8) {
                Some(name) if self.allowed.contains(&name) => {}
                _ => return Verdict::Kill,
            }
        }
        Verdict::Forward
    }

    /// A whole event from the compositor.
    pub fn event(&mut self, msg: &[u8]) -> Verdict {
        let Some((obj, op, _)) = header(msg) else { return Verdict::Kill };
        if !self.registries.contains(&obj) {
            return Verdict::Forward;
        }
        match op {
            GLOBAL => {
                let Some((name, iface)) = global(msg) else { return Verdict::Kill };
                if ALLOWED.contains(&iface) {
                    self.allowed.insert(name);
                    return Verdict::Forward;
                }
                if self.logged.insert(iface.to_string()) {
                    eprintln!("flurry-sideview: hid {iface} from the web process");
                }
                Verdict::Drop
            }
            GLOBAL_REMOVE => match word(msg, 8) {
                Some(name) if self.allowed.remove(&name) => Verdict::Forward,
                Some(_) => Verdict::Drop,
                None => Verdict::Kill,
            },
            _ => Verdict::Forward,
        }
    }
}

/// Reads what `fd` has (bytes onto `buf`, descriptors onto `fds`); Ok(false) at its end.
fn recv(fd: RawFd, buf: &mut Vec<u8>, fds: &mut VecDeque<OwnedFd>) -> std::io::Result<bool> {
    loop {
        match recv_one(fd, buf, fds)? {
            None => return Ok(true),
            Some(0) => return Ok(false),
            Some(_) => {}
        }
    }
}

/// One recvmsg: Some(bytes read, 0 at the end), None if there was nothing.
fn recv_one(fd: RawFd, buf: &mut Vec<u8>, fds: &mut VecDeque<OwnedFd>) -> std::io::Result<Option<usize>> {
    let mut data = [0u8; 65536];
    // u64s: aligned for cmsghdr
    let mut cmsg = [0u64; (MAX_FDS_RECV * 4 + 64) / 8];
    loop {
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&cmsg) as _;
        let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            return match e.kind() {
                ErrorKind::WouldBlock => Ok(None),
                ErrorKind::Interrupted => continue,
                _ => Err(e),
            };
        }
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let p = libc::CMSG_DATA(c).cast::<RawFd>();
                    for i in 0..len / 4 {
                        fds.push_back(OwnedFd::from_raw_fd(p.add(i).read_unaligned()));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        // descriptors cut off for want of room are already closed: the stream is broken
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(std::io::Error::from(ErrorKind::InvalidData));
        }
        buf.extend_from_slice(&data[..n as usize]);
        return Ok(Some(n as usize));
    }
}

/// Sends `bytes` (some of them) with `fds`; Ok(None) if the socket is full.
fn send(fd: RawFd, bytes: &[u8], fds: &[RawFd]) -> std::io::Result<Option<usize>> {
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut _, iov_len: bytes.len() };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    let mut cmsg = [0u64; (MAX_FDS_PER_SEND * 4 + 64) / 8];
    if !fds.is_empty() {
        let len = std::mem::size_of_val(fds);
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(len as u32) } as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(len as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<RawFd>(), fds.len());
        }
    }
    loop {
        let n = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            ErrorKind::WouldBlock => return Ok(None),
            ErrorKind::Interrupted => {}
            _ => return Err(e),
        }
    }
}

/// One direction of a connection.
#[derive(Default)]
struct Dir {
    /// bytes in, not yet a whole message
    inbuf: Vec<u8>,
    /// whole messages out, with their lengths (the first one's: what is left of it)
    out: Vec<u8>,
    lens: VecDeque<usize>,
    /// received descriptors, in order: each goes out with or before the message that carries it
    fds: VecDeque<OwnedFd>,
    eof: bool,
}

impl Dir {
    /// Moves the whole messages in `inbuf` out, as `judge` says; false on a violation.
    fn frame(&mut self, mut judge: impl FnMut(&[u8]) -> Verdict) -> bool {
        let mut at = 0;
        while let Some((_, _, size)) = header(&self.inbuf[at..]) {
            if size < 8 || size % 4 != 0 {
                return false;
            }
            if self.inbuf.len() - at < size {
                break;
            }
            let msg = &self.inbuf[at..at + size];
            match judge(msg) {
                Verdict::Forward => {
                    self.out.extend_from_slice(msg);
                    self.lens.push_back(size);
                }
                Verdict::Drop => {}
                Verdict::Kill => return false,
            }
            at += size;
        }
        self.inbuf.drain(..at);
        true
    }

    /// Sends what it can to `fd`; false if `fd` is gone. A message never goes before descriptors
    /// received ahead of it: with more than a send's worth waiting, one message goes per send (a
    /// message carries far fewer than MAX_FDS_PER_SEND).
    fn flush(&mut self, fd: RawFd) -> bool {
        while !self.out.is_empty() {
            let nfds = self.fds.len().min(MAX_FDS_PER_SEND);
            let limit = if self.fds.len() > MAX_FDS_PER_SEND { self.lens[0] } else { self.out.len() };
            let raw: Vec<RawFd> = self.fds.iter().take(nfds).map(|f| f.as_raw_fd()).collect();
            match send(fd, &self.out[..limit], &raw) {
                Ok(Some(n)) => {
                    // sent: our copies close
                    self.fds.drain(..nfds);
                    self.out.drain(..n);
                    let mut left = n;
                    while left > 0 {
                        let first = &mut self.lens[0];
                        if *first <= left {
                            left -= *first;
                            self.lens.pop_front();
                        } else {
                            *first -= left;
                            left = 0;
                        }
                    }
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
        true
    }
}

/// One client connection and its compositor connection.
pub struct Conn {
    client: OwnedFd,
    server: OwnedFd,
    /// client to compositor
    up: Dir,
    /// compositor to client
    down: Dir,
    filter: Filter,
}

impl Conn {
    pub fn new(client: OwnedFd, server: OwnedFd) -> Self {
        Self { client, server, up: Dir::default(), down: Dir::default(), filter: Filter::default() }
    }

    /// What to wait on: (client events, server events).
    pub fn interest(&self) -> (libc::pollfd, libc::pollfd) {
        let ev = |reading: bool, writing: bool| (if reading { libc::POLLIN } else { 0 }) | (if writing { libc::POLLOUT } else { 0 });
        let c = libc::pollfd { fd: self.client.as_raw_fd(), events: ev(!self.up.eof && self.up.out.len() < BACKLOG, !self.down.out.is_empty()), revents: 0 };
        let s = libc::pollfd { fd: self.server.as_raw_fd(), events: ev(!self.down.eof && self.down.out.len() < BACKLOG, !self.up.out.is_empty()), revents: 0 };
        (c, s)
    }

    /// Relays what can be relayed now; false once the connection is over (either side gone and
    /// what it said delivered, an error, or a violation).
    pub fn pump(&mut self) -> bool {
        let filter = &mut self.filter;
        for (dir, from, is_request) in [(&mut self.up, &self.client, true), (&mut self.down, &self.server, false)] {
            if !dir.eof && dir.out.len() < BACKLOG {
                match recv(from.as_raw_fd(), &mut dir.inbuf, &mut dir.fds) {
                    Ok(open) => dir.eof = !open,
                    Err(_) => return false,
                }
            }
            let ok = if is_request { dir.frame(|m| filter.request(m)) } else { dir.frame(|m| filter.event(m)) };
            if !ok {
                return false;
            }
        }
        if !self.up.flush(self.server.as_raw_fd()) || !self.down.flush(self.client.as_raw_fd()) {
            return false;
        }
        // the client gone: what it sent last still reaches the compositor; the compositor gone:
        // the client gets what it said last (a protocol error's message); then the end
        !((self.up.eof && self.up.out.is_empty()) || (self.down.eof && self.down.out.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn msg(obj: u32, op: u16, args: &[u32]) -> Vec<u8> {
        let size = 8 + 4 * args.len();
        let mut m = obj.to_ne_bytes().to_vec();
        m.extend_from_slice(&(((size as u32) << 16) | op as u32).to_ne_bytes());
        for a in args {
            m.extend_from_slice(&a.to_ne_bytes());
        }
        m
    }

    fn string_args(s: &str) -> Vec<u32> {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        let len = b.len() as u32;
        b.resize(b.len().div_ceil(4) * 4, 0);
        std::iter::once(len).chain(b.chunks(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap()))).collect()
    }

    fn global_ev(reg: u32, name: u32, iface: &str) -> Vec<u8> {
        let mut args = vec![name];
        args.extend(string_args(iface));
        args.push(3); // version
        msg(reg, GLOBAL, &args)
    }

    fn bind_req(reg: u32, name: u32, iface: &str, id: u32) -> Vec<u8> {
        let mut args = vec![name];
        args.extend(string_args(iface));
        args.extend([1, id]);
        msg(reg, BIND, &args)
    }

    #[test]
    fn filters_the_registry() {
        let mut f = Filter::default();
        assert_eq!(f.request(&msg(WL_DISPLAY, GET_REGISTRY, &[2])), Verdict::Forward);
        assert_eq!(f.event(&global_ev(2, 1, "wl_compositor")), Verdict::Forward);
        assert_eq!(f.event(&global_ev(2, 2, "zwp_virtual_keyboard_manager_v1")), Verdict::Drop);
        assert_eq!(f.event(&global_ev(2, 3, "zwlr_data_control_manager_v1")), Verdict::Drop);
        assert_eq!(f.event(&global_ev(2, 4, "zwlr_screencopy_manager_v1")), Verdict::Drop);
        assert_eq!(f.event(&global_ev(2, 5, "zwlr_layer_shell_v1")), Verdict::Forward);
        // another object's opcode 0 is no global
        assert_eq!(f.event(&msg(9, 0, &[1, 2])), Verdict::Forward);
        assert_eq!(f.request(&bind_req(2, 1, "wl_compositor", 10)), Verdict::Forward);
        // a hidden global, whether its name was seen or guessed: the end
        assert_eq!(f.request(&bind_req(2, 2, "zwp_virtual_keyboard_manager_v1", 11)), Verdict::Kill);
        assert_eq!(f.request(&bind_req(2, 77, "wl_seat", 11)), Verdict::Kill);
        // a removal: forwarded only for what the client saw, which can't be bound after
        assert_eq!(f.event(&msg(2, GLOBAL_REMOVE, &[3])), Verdict::Drop);
        assert_eq!(f.event(&msg(2, GLOBAL_REMOVE, &[5])), Verdict::Forward);
        assert_eq!(f.request(&bind_req(2, 5, "zwlr_layer_shell_v1", 12)), Verdict::Kill);
        // a second registry is filtered the same
        assert_eq!(f.request(&msg(WL_DISPLAY, GET_REGISTRY, &[20])), Verdict::Forward);
        assert_eq!(f.event(&global_ev(20, 6, "zwlr_virtual_pointer_manager_v1")), Verdict::Drop);
        // malformed globals end it
        let mut bad = global_ev(2, 8, "wl_shm");
        bad.truncate(bad.len() - 4);
        let size = (bad.len() as u32) << 16;
        bad[4..8].copy_from_slice(&size.to_ne_bytes());
        assert_eq!(f.event(&bad), Verdict::Kill);
        assert_eq!(f.event(&msg(2, GLOBAL, &[8, 100, 0])), Verdict::Kill);
    }

    #[test]
    fn hides_every_privileged_protocol() {
        for p in [
            "zwp_virtual_keyboard_manager_v1",
            "zwlr_virtual_pointer_manager_v1",
            "zwlr_screencopy_manager_v1",
            "ext_image_copy_capture_manager_v1",
            "ext_output_image_capture_source_manager_v1",
            "zwlr_export_dmabuf_manager_v1",
            "zwlr_data_control_manager_v1",
            "ext_data_control_manager_v1",
            "zwp_primary_selection_device_manager_v1",
            "zwp_input_method_manager_v2",
            "zwp_text_input_manager_v3",
            "zwlr_foreign_toplevel_manager_v1",
            "ext_foreign_toplevel_list_v1",
            "zwlr_gamma_control_manager_v1",
            "ext_session_lock_manager_v1",
            "zwlr_output_manager_v1",
            "zwlr_output_power_manager_v1",
            "zwp_keyboard_shortcuts_inhibit_manager_v1",
            "wp_security_context_manager_v1",
            "xdg_activation_v1",
            "zxdg_output_manager_v1",
        ] {
            assert!(!ALLOWED.contains(&p), "{p}");
        }
    }

    fn memfd() -> OwnedFd {
        let fd = unsafe { libc::memfd_create(c"t".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Everything readable on `s` now: (bytes, descriptor count).
    fn drain(s: &UnixStream) -> (Vec<u8>, usize) {
        let (mut buf, mut fds) = (vec![], VecDeque::new());
        recv(s.as_raw_fd(), &mut buf, &mut fds).unwrap();
        (buf, fds.len())
    }

    #[test]
    fn relays_with_descriptors() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into());
        // the client asks for the registry and sends a request with an fd, split over two writes
        let get = msg(WL_DISPLAY, GET_REGISTRY, &[2]);
        let with_fd = msg(5, 3, &[64]);
        let fd = memfd();
        let both = [get.clone(), with_fd.clone()].concat();
        send(client.as_raw_fd(), &both[..14], &[fd.as_raw_fd()]).unwrap();
        assert!(conn.pump());
        // the fd went ahead with the whole first message; the split one waits
        assert_eq!(drain(&server), (get.clone(), 1));
        send(client.as_raw_fd(), &both[14..], &[]).unwrap();
        assert!(conn.pump());
        assert_eq!(drain(&server), (with_fd, 0));
        // the compositor's globals come back filtered
        let events = [global_ev(2, 1, "wl_seat"), global_ev(2, 2, "zwlr_screencopy_manager_v1"), msg(7, 0, &[1])].concat();
        send(server.as_raw_fd(), &events, &[]).unwrap();
        assert!(conn.pump());
        assert_eq!(drain(&client).0, [global_ev(2, 1, "wl_seat"), msg(7, 0, &[1])].concat());
        // binding the hidden one ends the connection
        send(client.as_raw_fd(), &bind_req(2, 2, "zwlr_screencopy_manager_v1", 9), &[]).unwrap();
        assert!(!conn.pump());
    }

    #[test]
    fn many_descriptors_never_trail_their_message() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into());
        // two batches of 28 (two client flushes), one fd per message, read by one pump
        let fds: Vec<OwnedFd> = (0..56).map(|_| memfd()).collect();
        let one = msg(5, 3, &[1]);
        for batch in fds.chunks(28) {
            let raw: Vec<RawFd> = batch.iter().map(|f| f.as_raw_fd()).collect();
            send(client.as_raw_fd(), &one.repeat(28), &raw).unwrap();
        }
        assert!(conn.pump());
        // each receive on the far side: never more than a send's worth, never fewer fds than the
        // messages so far need
        let (mut bytes, mut nfds) = (0, 0);
        loop {
            let (mut b, mut fds) = (vec![], VecDeque::new());
            if recv_one(server.as_raw_fd(), &mut b, &mut fds).unwrap().is_none() {
                break;
            }
            let n = fds.len();
            bytes += b.len();
            nfds += n;
            assert!(n <= MAX_FDS_PER_SEND);
            assert!(nfds >= bytes / one.len(), "{nfds} fds for {} messages", bytes / one.len());
            assert!(conn.pump());
        }
        assert_eq!((bytes, nfds), (56 * one.len(), 56));
    }

    #[test]
    fn delivers_the_last_words() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let hangup = proxy_s.as_raw_fd();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into());
        // a protocol error, then the compositor hangs up: the client still reads the error
        let error = msg(WL_DISPLAY, 0, &[3, 1, 0]);
        send(server.as_raw_fd(), &error, &[]).unwrap();
        drop(server);
        // a test forking meanwhile holds a copy of the server end until its exec: wait for the hangup
        let mut p = libc::pollfd { fd: hangup, events: libc::POLLRDHUP, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut p, 1, -1) }, 1);
        assert!(!conn.pump());
        assert_eq!(drain(&client).0, error);
        // a bad size ends it
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, _server) = UnixStream::pair().unwrap();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into());
        send(client.as_raw_fd(), &[1, 0, 0, 0, 0, 0, 6, 0], &[]).unwrap();
        assert!(!conn.pump());
    }
}
