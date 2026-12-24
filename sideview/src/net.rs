// The sandboxes' network: a namespace of their own in which every address is local (`enter`), so
// each connection and name lookup ends at the broker's sockets there, and a relay on its own thread
// (`Relay`) that makes the real ones, to public addresses only: no localhost, LAN, mesh or
// link-local, whatever name or address was asked for (what is checked is the address connected to).
// The one exception is a page flurry itself shows (`Control::allow`), by exact host name and port
// (`stand_in`; the relay can't tell which page asks, so every page can reach it by that name).
// Transparent rather than an HTTP proxy: Servo's WebSockets ignore its proxy settings.
// TCP to PORTS (and a shown page's) only: no UDP but the lookups.
// std + libc only.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::mem::{size_of, size_of_val, zeroed};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use crate::wlfilter::{recv_one, send};

const PORTS: [u16; 4] = [80, 443, 8080, 8443];
/// Sockets made for ports only a shown page uses (a namespace's can only be made inside it).
const SPARE: usize = 8;
const MAX_CONNS: usize = 256;
/// (a page of a hundred hosts asks for two families each at once)
const MAX_LOOKUPS: usize = 256;
/// Names whose addresses are remembered, and addresses each.
const MAX_NAMES: usize = 512;
const MAX_ADDRS: usize = 16;
const CHUNK: usize = 64 << 10;
/// Unanswered SYNs before the next address: about 15 s.
const SYN_RETRIES: i32 = 3;

const A: u16 = 1;
const AAAA: u16 = 28;

fn check(r: libc::c_int) -> std::io::Result<libc::c_int> {
    if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(r) }
}

// --- addresses

const RTM_F_FIB_MATCH: u32 = 0x2000;

fn v4_public(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !matches!(
        (a, b, c),
        (0 | 10 | 127 | 224.., _, _)
            | (100, 64..=127, _)
            | (169, 254, _)
            | (172, 16..=31, _)
            | (192, 0, 0 | 2)
            | (192, 88, 99)
            | (192, 168, _)
            | (198, 18 | 19, _)
            | (198, 51, 100)
            | (203, 0, 113)
    )
}

/// An address on the public internet. IPv6: global unicast only (so no ULA, link-local, multicast
/// or NAT64), without the ranges that carry an IPv4 address (6to4, Teredo) or are reserved.
fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => v4_public(ip),
        IpAddr::V6(ip) => {
            let s = ip.segments();
            s[0] & 0xe000 == 0x2000 && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8)) && s[0] != 0x2002 && !(s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}

/// This machine or the link alone: never what a shown page's name may stand for.
fn local_only(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.octets()[0] == 0 || ip.is_link_local() || ip.octets()[0] >= 224,
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified() || ip.is_unicast_link_local() || ip.is_multicast(),
    }
}

fn ip_of(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    unsafe {
        match (*sa).sa_family as i32 {
            libc::AF_INET => Some(IpAddr::V4(u32::from_be((*sa.cast::<libc::sockaddr_in>()).sin_addr.s_addr).into())),
            libc::AF_INET6 => Some(IpAddr::V6((*sa.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr.into())),
            _ => None,
        }
    }
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(ip) => (u32::from(ip) as u128) << 96,
        IpAddr::V6(ip) => ip.into(),
    }
}

/// `ip` in the network `addr`/`mask`; one wider than /8 says nothing about who is near.
fn in_network(ip: IpAddr, addr: IpAddr, mask: IpAddr) -> bool {
    let mask = bits(mask);
    ip.is_ipv4() == addr.is_ipv4() && mask.leading_ones() >= 8 && bits(ip) & mask == bits(addr) & mask
}

/// Whether an address is this machine's own or on a network it is attached to right now: public
/// addresses too (IPv6 gives every LAN device one).
fn on_link() -> impl Fn(IpAddr) -> bool {
    let (mut nets, mut tunnels) = (vec![], vec![]);
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    let known = unsafe { libc::getifaddrs(&mut list) } == 0;
    let mut at = list;
    while !at.is_null() {
        let i = unsafe { &*at };
        nets.extend(ip_of(i.ifa_addr).zip(ip_of(i.ifa_netmask)));
        if i.ifa_flags & libc::IFF_POINTOPOINT as u32 != 0 {
            tunnels.push(unsafe { libc::if_nametoindex(i.ifa_name) });
        }
        at = i.ifa_next;
    }
    if known {
        unsafe { libc::freeifaddrs(list) };
    }
    move |ip| {
        let ip = ip.to_canonical();
        // unknown: refused. (a tunnel's routes never name a router: its far end is no neighbor)
        !known || nets.iter().any(|&(addr, mask)| addr == ip || in_network(ip, addr, mask)) || direct_link(ip).map_or(true, |link| link.is_some_and(|l| !tunnels.contains(&l)))
    }
}

/// The link the kernel would look for `ip` on itself, not through a router. The addresses alone
/// don't tell: DHCPv6 gives a /128, and only a route says that its network is on the link.
fn direct_link(ip: IpAddr) -> std::io::Result<Option<u32>> {
    let (family, addr) = match ip {
        IpAddr::V4(ip) => (libc::AF_INET, ip.octets().to_vec()),
        IpAddr::V6(ip) => (libc::AF_INET6, ip.octets().to_vec()),
    };
    // rtmsg, as in `own_every_address`; the flag: the route itself, with its prefix
    let mut m = vec![family as u8, addr.len() as u8 * 8, 0, 0, 0, 0, 0, 0];
    m.extend(RTM_F_FIB_MATCH.to_ne_bytes());
    attr(&mut m, libc::RTA_DST, &addr);
    Ok(route_link(&netlink(libc::RTM_GETROUTE, 0, &m)?))
}

/// `direct_link`'s answer in a route message; one wider than /8 is the internet, whoever is asked.
fn route_link(m: &[u8]) -> Option<u32> {
    let (prefix, kind) = (*m.get(1)?, *m.get(7)?);
    let (mut at, mut link, mut router) = (12, None, false);
    while let Some(h) = m.get(at..at + 4) {
        let (len, kind) = (u16::from_ne_bytes([h[0], h[1]]) as usize, u16::from_ne_bytes([h[2], h[3]]));
        let Some(data) = m.get(at + 4..at + len.max(4)) else { break };
        match kind {
            libc::RTA_OIF => link = data.try_into().ok().map(u32::from_ne_bytes),
            libc::RTA_GATEWAY | libc::RTA_VIA => router = true,
            _ => {}
        }
        at += len.max(4).next_multiple_of(4);
    }
    link.filter(|_| kind != libc::RTN_UNICAST || (!router && prefix >= 8))
}

/// A shown page's URL as the (host, port) it may reach.
pub fn page_host(url: &str) -> Option<(String, u16)> {
    let (default, rest) = url.strip_prefix("https://").map(|r| (443, r)).or_else(|| url.strip_prefix("http://").map(|r| (80, r)))?;
    let auth = rest.split(['/', '?', '#', '\\']).next()?;
    let auth = auth.rsplit('@').next()?;
    let (host, port) = match auth.strip_prefix('[') {
        Some(v6) => {
            let (h, p) = v6.split_once(']')?;
            (h, p.strip_prefix(':').unwrap_or(""))
        }
        None => auth.split_once(':').unwrap_or((auth, "")),
    };
    let port = if port.is_empty() { default } else { port.parse().ok()? };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty() && !host.contains(char::is_whitespace)).then_some((host, port))
}

// --- DNS

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

/// The end of the (possibly compressed) name at `at`.
fn skip_name(b: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *b.get(at)? {
            0 => return Some(at + 1),
            n if n & 0xc0 == 0xc0 => return Some(at + 2),
            n if n < 64 => at += 1 + n as usize,
            _ => return None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Question {
    /// lowercase, dotted
    name: String,
    kind: u16,
    /// name, type and class as asked
    raw: Vec<u8>,
}

/// The one question of a query or answer.
fn question(b: &[u8]) -> Option<Question> {
    if u16_at(b, 4)? != 1 {
        return None;
    }
    let (mut at, mut name) = (12, String::new());
    loop {
        let n = *b.get(at)? as usize;
        at += 1;
        if n == 0 {
            break;
        }
        let label = b.get(at..at + n).filter(|l| n < 64 && l.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))?;
        if !name.is_empty() {
            name.push('.');
        }
        name.extend(label.iter().map(|c| c.to_ascii_lowercase() as char));
        at += n;
    }
    let (kind, class) = (u16_at(b, at)?, u16_at(b, at + 2)?);
    (!name.is_empty() && name.len() <= 253 && class == 1).then(|| Question { name, kind, raw: b[12..at + 4].to_vec() })
}

/// The query sent on: ours whole but for the question (its own id, room for a large answer).
fn query(id: u16, q: &Question) -> Vec<u8> {
    let mut m = id.to_be_bytes().to_vec();
    m.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 1]); // recursion; 1 question, 1 additional (EDNS)
    m.extend(&q.raw);
    m.extend([0, 0, 41, 0x04, 0xd0, 0, 0, 0, 0, 0, 0]); // OPT: 1232 bytes
    m
}

/// (rcode, lowest ttl, addresses of the asked type) of the answer to `q`; None if it isn't one.
fn answer(b: &[u8], id: u16, q: &Question) -> Option<(u8, u32, Vec<IpAddr>)> {
    let asked = question(b)?;
    if u16_at(b, 0)? != id || b[2] & 0x80 == 0 || (&asked.name, asked.kind) != (&q.name, q.kind) {
        return None;
    }
    let (mut at, mut ttl, mut ips) = (12 + q.raw.len(), 300, vec![]);
    for _ in 0..u16_at(b, 6)? {
        // cut short: what came whole counts
        let Some(h) = skip_name(b, at) else { break };
        let (Some(kind), Some(len)) = (u16_at(b, h), u16_at(b, h + 8)) else { break };
        let Some(data) = b.get(h + 10..h + 10 + len as usize) else { break };
        let ip = match (kind, len) {
            (A, 4) => Some(IpAddr::from(<[u8; 4]>::try_from(data).ok()?)),
            (AAAA, 16) => Some(IpAddr::from(<[u8; 16]>::try_from(data).ok()?)),
            _ => None,
        };
        if let Some(ip) = ip.filter(|_| kind == q.kind && ips.len() < MAX_ADDRS) {
            ttl = ttl.min(u32::from_be_bytes(b[h + 4..h + 8].try_into().ok()?));
            ips.push(ip);
        }
        at = h + 10 + len as usize;
    }
    Some((b[3] & 15, ttl, ips))
}

/// The answer given in the sandbox.
fn reply(id: u16, q: &Question, rcode: u8, ttl: u32, ips: &[IpAddr]) -> Vec<u8> {
    let mut m = id.to_be_bytes().to_vec();
    m.extend([0x81, 0x80 | rcode, 0, 1, 0, ips.len() as u8, 0, 0, 0, 0]);
    m.extend(&q.raw);
    for ip in ips {
        m.extend([0xc0, 12]);
        m.extend(q.kind.to_be_bytes());
        m.extend([0, 1]);
        m.extend(ttl.to_be_bytes());
        match ip {
            IpAddr::V4(ip) => m.extend([&[0, 4][..], &ip.octets()].concat()),
            IpAddr::V6(ip) => m.extend([&[0, 16][..], &ip.octets()].concat()),
        }
    }
    m
}

/// resolv.conf's servers (as they are now: a laptop's change).
fn nameservers(conf: &str) -> Vec<IpAddr> {
    let mut v: Vec<IpAddr> = conf
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some("nameserver")).then(|| w.next()?.split('%').next()?.parse().ok())?
        })
        .collect();
    if v.is_empty() {
        v.push(Ipv4Addr::LOCALHOST.into());
    }
    v
}

/// The host has a route to the IPv6 internet (else its addresses would only be dead ends).
fn has_v6() -> bool {
    UdpSocket::bind("[::]:0").is_ok_and(|s| s.connect("[2001:4860:4860::8888]:53").is_ok())
}

/// A host flurry shows pages of.
struct Page {
    host: String,
    ports: Vec<u16>,
    /// its addresses that aren't public
    private: Vec<IpAddr>,
}

/// The stand-in for page host `i`'s private addresses: what the sandbox connects to. So the host
/// is reached by its name alone: not by its address, nor by another name pointing there.
fn stand_in(i: usize, v4: bool) -> IpAddr {
    let i = i as u16 + 1;
    if v4 { Ipv4Addr::new(198, 19, (i >> 8) as u8, i as u8).into() } else { Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, i).into() }
}

/// Names lately looked up, with their addresses, and the hosts of the pages flurry shows.
#[derive(Default)]
struct Names {
    known: VecDeque<(String, Vec<IpAddr>)>,
    pages: Vec<Page>,
}

impl Names {
    fn show(&mut self, host: &str, port: u16) {
        let i = self.pages.iter().position(|p| p.host == host).unwrap_or_else(|| {
            self.pages.push(Page { host: host.into(), ports: vec![], private: vec![] });
            self.pages.len() - 1
        });
        if !self.pages[i].ports.contains(&port) {
            self.pages[i].ports.push(port);
        }
    }

    /// Takes in what `name` resolved to; what the sandbox is told.
    fn learn(&mut self, name: &str, kind: u16, mut ips: Vec<IpAddr>, near: impl Fn(IpAddr) -> bool) -> Vec<IpAddr> {
        if let Some((i, p)) = self.pages.iter_mut().enumerate().find(|(_, p)| p.host == name) {
            p.private.retain(|ip| ip.is_ipv4() != (kind == A));
            // (never this machine or link-local: "localhost" in a URL needs no lookup)
            let private: Vec<IpAddr> = ips.iter().copied().filter(|&ip| !local_only(ip) && (!public(ip) || near(ip))).collect();
            if !private.is_empty() {
                p.private.extend(private);
                return vec![stand_in(i, kind == A)];
            }
        }
        ips.retain(|&ip| public(ip));
        let old = self.known.iter().position(|(n, _)| n == name).and_then(|i| self.known.remove(i));
        let mut all = old.map_or(vec![], |(_, v)| v);
        all.retain(|ip| ip.is_ipv4() != (kind == A));
        all.extend(&ips);
        if self.known.len() >= MAX_NAMES {
            self.known.pop_front();
        }
        self.known.push_back((name.into(), all));
        ips
    }

    /// Where a connection to `ip` may go: a shown page's host, or on the internet there, then the
    /// other addresses of its name (the client thinks it is connected, so it can't try them
    /// itself) if it is only one name's.
    fn candidates(&self, ip: IpAddr, port: u16, near: impl Fn(IpAddr) -> bool) -> Vec<SocketAddr> {
        let at = |ip: IpAddr| SocketAddr::new(ip, port);
        for (i, p) in self.pages.iter().enumerate().filter(|(_, p)| p.ports.contains(&port)) {
            if ip == stand_in(i, true) || ip == stand_in(i, false) {
                return p.private.iter().take(4).map(|&ip| at(ip)).collect();
            }
            // its URL names the address itself
            if p.host.parse().is_ok_and(|h: IpAddr| h.to_canonical() == ip) || (p.host == "localhost" && ip.is_loopback()) {
                return vec![at(ip)];
            }
        }
        let mut ips = vec![ip];
        let mut names = self.known.iter().filter(|(_, v)| v.contains(&ip));
        if let (Some((_, all)), None) = (names.next(), names.next()) {
            // the other family first: `Conn` tries the two at once
            let (same, other): (Vec<IpAddr>, Vec<IpAddr>) = all.iter().copied().filter(|a| *a != ip).partition(|a| a.is_ipv4() == ip.is_ipv4());
            ips.extend(other.into_iter().take(2).chain(same).take(3));
        }
        ips.into_iter().filter(|&ip| public(ip) && !near(ip)).map(at).collect()
    }
}

// --- the namespace

/// Appends a netlink attribute.
fn attr(m: &mut Vec<u8>, kind: u16, data: &[u8]) {
    m.extend((4 + data.len() as u16).to_ne_bytes());
    m.extend(kind.to_ne_bytes());
    m.extend(data);
    m.resize(m.len().next_multiple_of(4), 0);
}

/// One rtnetlink request; the body of its answer (none: acknowledged).
fn netlink(kind: u16, flags: i32, body: &[u8]) -> std::io::Result<Vec<u8>> {
    unsafe {
        let s = OwnedFd::from_raw_fd(check(libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE))?);
        let mut m = (16 + body.len() as u32).to_ne_bytes().to_vec();
        m.extend(kind.to_ne_bytes());
        m.extend(((libc::NLM_F_REQUEST | flags) as u16).to_ne_bytes());
        m.extend([0; 8]); // seq, pid
        m.extend(body);
        check(libc::send(s.as_raw_fd(), m.as_ptr().cast(), m.len(), 0) as i32)?;
        let mut b = [0u8; 2048];
        let n = check(libc::recv(s.as_raw_fd(), b.as_mut_ptr().cast(), b.len(), 0) as i32)? as usize;
        let (Some(head), Some(body)) = (b[..n].get(..16), b[..n].get(16..)) else { return Err(ErrorKind::InvalidData.into()) };
        if u16::from_ne_bytes([head[4], head[5]]) != libc::NLMSG_ERROR as u16 {
            return Ok(body.to_vec());
        }
        match body.get(..4).map(|e| i32::from_ne_bytes(e.try_into().unwrap())) {
            Some(0) => Ok(vec![]),
            Some(e) => Err(std::io::Error::from_raw_os_error(-e)),
            None => Err(ErrorKind::InvalidData.into()),
        }
    }
}

/// Every address of a family is this namespace's, and it has one that isn't loopback (resolvers
/// skip a family without).
fn own_every_address(family: i32, addr: &[u8]) -> std::io::Result<()> {
    let make = libc::NLM_F_ACK | libc::NLM_F_CREATE;
    let lo = 1u32.to_ne_bytes();
    // ifaddrmsg: family, prefix length, flags, scope, index
    let mut m = vec![family as u8, addr.len() as u8 * 8, 0, 0];
    m.extend(lo);
    attr(&mut m, libc::IFA_LOCAL, addr);
    attr(&mut m, libc::IFA_ADDRESS, addr);
    netlink(libc::RTM_NEWADDR, make, &m)?;
    // rtmsg: family, dst/src length, tos, table, protocol, scope, type, flags
    let mut m = vec![family as u8, 0, 0, 0, libc::RT_TABLE_LOCAL, libc::RTPROT_BOOT, libc::RT_SCOPE_HOST, libc::RTN_LOCAL, 0, 0, 0, 0];
    attr(&mut m, libc::RTA_OIF, &lo);
    netlink(libc::RTM_NEWROUTE, make, &m).map(drop)
}

fn set(fd: RawFd, level: i32, opt: i32, value: i32) {
    unsafe { libc::setsockopt(fd, level, opt, (&raw const value).cast(), size_of::<i32>() as u32) };
}

fn socket(family: i32, kind: i32) -> std::io::Result<OwnedFd> {
    let fd = check(unsafe { libc::socket(family, kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) })?;
    if family == libc::AF_INET6 {
        set(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 0);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// In the child, before it runs the sandbox: moves it into a network namespace of its own (under a
/// user namespace of its own, whose rights over it end with the exec) and hands the relay its
/// sockets there: one for the lookups, the rest for connections.
pub fn enter(relay: RawFd) -> std::io::Result<()> {
    unsafe {
        let (uid, gid) = (libc::getuid(), libc::getgid());
        check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET))?;
        std::fs::write("/proc/self/setgroups", "deny")?;
        std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
        std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))?;
        let s = socket(libc::AF_INET, libc::SOCK_DGRAM)?;
        let mut req: libc::ifreq = zeroed();
        (req.ifr_name[0], req.ifr_name[1]) = (b'l' as _, b'o' as _);
        req.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as _;
        check(libc::ioctl(s.as_raw_fd(), libc::SIOCSIFFLAGS as _, &req))?;
    }
    own_every_address(libc::AF_INET, &[198, 18, 0, 1])?;
    let v6 = own_every_address(libc::AF_INET6, &"2001:db8::1".parse::<Ipv6Addr>().unwrap().octets()).is_ok();
    let family = if v6 { libc::AF_INET6 } else { libc::AF_INET };
    let mut socks = vec![socket(family, libc::SOCK_DGRAM)?];
    for _ in 0..PORTS.len() + SPARE {
        socks.push(socket(family, libc::SOCK_STREAM)?);
    }
    let raw: Vec<RawFd> = socks.iter().map(|s| s.as_raw_fd()).collect();
    send(relay, &[v6 as u8], &raw)?;
    Ok(())
}

// --- the relay

fn bind(fd: &OwnedFd, v6: bool, port: u16) -> std::io::Result<()> {
    let (sa, len) = raw_addr(if v6 { SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port) } else { SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port) });
    check(unsafe { libc::bind(fd.as_raw_fd(), (&raw const sa).cast(), len) }).map(drop)
}

fn raw_addr(a: SocketAddr) -> (libc::sockaddr_storage, u32) {
    let mut sa: libc::sockaddr_storage = unsafe { zeroed() };
    let len = match a {
        SocketAddr::V4(a) => {
            let s = unsafe { &mut *(&raw mut sa).cast::<libc::sockaddr_in>() };
            s.sin_family = libc::AF_INET as _;
            s.sin_port = a.port().to_be();
            s.sin_addr.s_addr = u32::from(*a.ip()).to_be();
            size_of::<libc::sockaddr_in>()
        }
        SocketAddr::V6(a) => {
            let s = unsafe { &mut *(&raw mut sa).cast::<libc::sockaddr_in6>() };
            s.sin6_family = libc::AF_INET6 as _;
            s.sin6_port = a.port().to_be();
            s.sin6_addr.s6_addr = a.ip().octets();
            size_of::<libc::sockaddr_in6>()
        }
    };
    (sa, len as u32)
}

/// The broker's hold on a relay: pages to allow go through it, and the relay ends with it.
pub struct Control(UnixStream);

impl Control {
    /// flurry shows this page: its host is reachable (on its port) wherever it is.
    pub fn allow(&mut self, url: &str) {
        if let Some((host, port)) = page_host(url) {
            let _ = self.0.write_all(format!("{host} {port}\n").as_bytes());
        }
    }
}

/// The two ends to make before a fork: `enter`'s, and the one `start` takes once it ran.
pub fn pair() -> std::io::Result<(UnixStream, UnixStream)> {
    UnixStream::pair()
}

/// Runs the relay for the namespace whose sockets `enter` left at `ours`.
pub fn start(ours: &UnixStream) -> std::io::Result<Control> {
    let (mut flag, mut fds) = (vec![], VecDeque::new());
    recv_one(ours.as_raw_fd(), &mut flag, &mut fds)?;
    if fds.len() != 1 + PORTS.len() + SPARE {
        return Err(ErrorKind::InvalidData.into());
    }
    let v6 = flag == [1];
    let dns = fds.pop_front().unwrap();
    bind(&dns, v6, 53)?;
    if v6 {
        set(dns.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO, 1);
    } else {
        set(dns.as_raw_fd(), libc::IPPROTO_IP, libc::IP_PKTINFO, 1);
    }
    let (control, theirs) = UnixStream::pair()?;
    theirs.set_nonblocking(true)?;
    let mut relay = Relay { control: theirs, line: vec![], v6, dns, spare: fds.into(), listeners: vec![], names: Names::default(), lookups: VecDeque::new(), conns: vec![], reserve: None, chunk: vec![0; CHUNK] };
    for port in PORTS {
        relay.listen(port)?;
    }
    std::thread::Builder::new().name("net".into()).spawn(move || while relay.step() {})?;
    Ok(Control(control))
}

/// Who in the sandbox asked, and its query's id.
struct Asker {
    id: u16,
    addr: libc::sockaddr_storage,
    len: u32,
    /// the IP_PKTINFO / IPV6_PKTINFO message received: sent back, the answer comes from the
    /// address that was asked
    info: [u64; 8],
    info_len: usize,
}

/// A lookup sent on.
struct Lookup {
    sock: UdpSocket,
    id: u16,
    q: Question,
    /// the resolv.conf server asked (a repeat asks the next)
    server: usize,
    asker: Asker,
}

/// Sends a query to `server`; the socket its answer comes to.
fn ask(server: IpAddr, query: &[u8]) -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind(if server.is_ipv4() { SocketAddr::from(([0; 4], 0)) } else { SocketAddr::from(([0; 16], 0)) })?;
    s.set_nonblocking(true)?;
    s.connect((server, 53))?;
    s.send(query)?;
    Ok(s)
}

/// One direction of a connection.
#[derive(Default)]
struct Half {
    /// read but not yet taken by the other side, from `at` on: nothing more is read meanwhile
    buf: Vec<u8>,
    at: usize,
    /// ended, and the end passed on
    done: bool,
}

/// The side of a `Half` that broke.
enum Broken {
    From,
    To,
}

impl Half {
    /// Moves what it can, and with `end` the end too.
    fn pump(&mut self, from: RawFd, to: RawFd, end: bool, chunk: &mut [u8]) -> Result<(), Broken> {
        // a few rounds, so one fast download doesn't hold up the rest
        for _ in 0..4 {
            while self.writes() {
                match write(to, &self.buf[self.at..]) {
                    Ok(Some(n)) => self.at += n,
                    Ok(None) => return Ok(()),
                    Err(_) => return Err(Broken::To),
                }
            }
            (self.buf, self.at) = (vec![], 0);
            if self.done {
                return Ok(());
            }
            let n = unsafe { libc::recv(from, chunk.as_mut_ptr().cast(), chunk.len(), 0) };
            match n {
                0 => {
                    self.done = true;
                    if end {
                        unsafe { libc::shutdown(to, libc::SHUT_WR) };
                    }
                }
                1.. => match write(to, &chunk[..n as usize]) {
                    Ok(sent) => self.buf.extend_from_slice(&chunk[sent.unwrap_or(0)..n as usize]),
                    Err(_) => return Err(Broken::To),
                },
                _ => match std::io::Error::last_os_error().kind() {
                    ErrorKind::WouldBlock => return Ok(()),
                    ErrorKind::Interrupted => {}
                    _ => return Err(Broken::From),
                },
            }
        }
        Ok(())
    }

    fn reads(&self) -> bool {
        !self.done && !self.writes()
    }

    fn writes(&self) -> bool {
        self.at < self.buf.len()
    }
}

fn write(fd: RawFd, b: &[u8]) -> std::io::Result<Option<usize>> {
    let n = unsafe { libc::send(fd, b.as_ptr().cast(), b.len(), libc::MSG_NOSIGNAL) };
    if n >= 0 {
        return Ok(Some(n as usize));
    }
    let e = std::io::Error::last_os_error();
    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) { Ok(None) } else { Err(e) }
}

struct Conn {
    client: OwnedFd,
    /// the server; while connecting, the one or two addresses being tried
    server: Vec<OwnedFd>,
    connecting: bool,
    /// addresses still to try
    rest: Vec<SocketAddr>,
    up: Half,
    down: Half,
    /// the server takes no more: what it said last still goes to the client, then a reset
    cut: bool,
}

impl Conn {
    fn new(client: OwnedFd, mut to: Vec<SocketAddr>) -> Option<Self> {
        // both families at once, the first to answer wins: the client, connected to us already,
        // can't do its own happy eyeballs, and a dead IPv6 path would cost it seconds
        let both = to.len() > 1 && to[0].is_ipv4() != to[1].is_ipv4();
        to.reverse();
        let server: Vec<_> = (0..1 + both as usize).filter_map(|_| Self::connect(&mut to)).collect();
        if server.is_empty() {
            reset(&client);
            return None;
        }
        set(client.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_NODELAY, 1);
        Some(Self { client, server, connecting: true, rest: to, up: Half::default(), down: Half::default(), cut: false })
    }

    fn connect(rest: &mut Vec<SocketAddr>) -> Option<OwnedFd> {
        while let Some(a) = rest.pop() {
            let Ok(s) = socket(if a.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 }, libc::SOCK_STREAM) else { continue };
            set(s.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_NODELAY, 1);
            set(s.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_SYNCNT, SYN_RETRIES);
            let (sa, len) = raw_addr(a);
            let r = unsafe { libc::connect(s.as_raw_fd(), (&raw const sa).cast(), len) };
            if r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EINPROGRESS) {
                return Some(s);
            }
        }
        None
    }

    /// What to wait on, as wlfilter's `interest`: no fd where there is nothing to do.
    fn interest(&self) -> [libc::pollfd; 3] {
        let pfd = |fd: Option<&OwnedFd>, events: i16| libc::pollfd { fd: fd.filter(|_| events != 0).map_or(-1, |f| f.as_raw_fd()), events, revents: 0 };
        let ev = |r: bool, w: bool| if r { libc::POLLIN } else { 0 } | if w { libc::POLLOUT } else { 0 };
        if self.connecting {
            return [pfd(Some(&self.client), libc::POLLRDHUP), pfd(self.server.first(), libc::POLLOUT), pfd(self.server.get(1), libc::POLLOUT)];
        }
        [pfd(Some(&self.client), ev(self.up.reads(), self.down.writes())), pfd(self.server.first(), ev(self.down.reads(), self.up.writes())), pfd(None, 0)]
    }

    /// The client is done with it, the server isn't: over, but for a client that only ended its
    /// request (HTTP's never do).
    fn left(&self) -> bool {
        self.up.done && !self.cut
    }

    /// False once it is over; `ready`: `interest` after the wait.
    fn step(&mut self, ready: &[libc::pollfd], chunk: &mut [u8]) -> bool {
        if self.connecting {
            // the client gave up
            if ready[0].revents != 0 {
                return self.reset();
            }
            let mut i = 0;
            for r in &ready[1..] {
                if r.revents == 0 {
                    i += 1;
                    continue;
                }
                let (mut e, mut len) = (0i32, size_of::<i32>() as u32);
                unsafe { libc::getsockopt(self.server[i].as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut e).cast(), &mut len) };
                if e == 0 {
                    self.server.swap(0, i);
                    self.server.truncate(1);
                    self.connecting = false;
                    break;
                }
                self.server.remove(i);
                self.server.extend(Self::connect(&mut self.rest));
            }
            if self.server.is_empty() {
                return self.reset();
            }
            if self.connecting {
                return true;
            }
        }
        let (c, s) = (self.client.as_raw_fd(), self.server[0].as_raw_fd());
        match self.up.pump(c, s, true, chunk) {
            Ok(()) => {}
            // it may have answered before it closed
            Err(Broken::To) => (self.up, self.cut) = (Half { done: true, ..Half::default() }, true),
            Err(Broken::From) => return self.reset(),
        }
        if self.down.pump(s, c, !self.cut, chunk).is_err() || (self.cut && self.down.done) {
            return self.reset();
        }
        !(self.up.done && self.down.done)
    }

    /// Ends it with a reset, not an end the client could take for the whole answer.
    fn reset(&self) -> bool {
        reset(&self.client);
        false
    }
}

fn reset(client: &OwnedFd) {
    let l = libc::linger { l_onoff: 1, l_linger: 0 };
    unsafe { libc::setsockopt(client.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, (&raw const l).cast(), size_of_val(&l) as u32) };
}

struct Relay {
    control: UnixStream,
    line: Vec<u8>,
    /// the namespace's sockets are IPv6 ones (which take IPv4 too)
    v6: bool,
    dns: OwnedFd,
    spare: Vec<OwnedFd>,
    listeners: Vec<(u16, OwnedFd)>,
    names: Names,
    lookups: VecDeque<Lookup>,
    conns: Vec<Conn>,
    /// given up to take (and refuse) a connection when out of descriptors: one left waiting would
    /// wake us forever
    reserve: Option<OwnedFd>,
    chunk: Vec<u8>,
}

impl Relay {
    fn listen(&mut self, port: u16) -> std::io::Result<()> {
        if self.listeners.iter().any(|(p, _)| *p == port) {
            return Ok(());
        }
        let s = self.spare.pop().ok_or(ErrorKind::QuotaExceeded)?;
        bind(&s, self.v6, port)?;
        check(unsafe { libc::listen(s.as_raw_fd(), 128) })?;
        self.listeners.push((port, s));
        Ok(())
    }

    /// One wait and what came of it; false once the broker let go.
    fn step(&mut self) -> bool {
        let pfd = |fd: RawFd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let accepting = self.conns.len() < MAX_CONNS || self.conns.iter().any(Conn::left);
        if self.reserve.is_none() {
            self.reserve = self.dns.try_clone().ok();
        }
        let mut fds = vec![pfd(self.control.as_raw_fd()), pfd(self.dns.as_raw_fd())];
        fds.extend(self.listeners.iter().map(|(_, l)| pfd(if accepting { l.as_raw_fd() } else { -1 })));
        let lookups_at = fds.len();
        fds.extend(self.lookups.iter().map(|l| pfd(l.sock.as_raw_fd())));
        let conns_at = fds.len();
        fds.extend(self.conns.iter().flat_map(Conn::interest));
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            return std::io::Error::last_os_error().kind() == ErrorKind::Interrupted;
        }
        // first: what flurry shows is allowed before the page asks for it
        if fds[0].revents != 0 && !self.commands() {
            return false;
        }
        let mut ready = fds[conns_at..].chunks(3);
        let chunk = &mut self.chunk;
        self.conns.retain_mut(|c| ready.next().is_none_or(|r| r.iter().all(|f| f.revents == 0) || c.step(r, chunk)));
        let mut answered = fds[lookups_at..conns_at].iter().map(|f| f.revents != 0);
        for l in std::mem::take(&mut self.lookups) {
            if !answered.next().unwrap_or(false) || !self.answered(&l) {
                self.lookups.push_back(l);
            }
        }
        if fds[1].revents != 0 {
            self.queries();
        }
        for (i, f) in fds[2..lookups_at].iter().enumerate() {
            if f.revents != 0 {
                self.accept(i);
            }
        }
        true
    }

    fn commands(&mut self) -> bool {
        let mut b = [0u8; 1024];
        match self.control.read(&mut b) {
            Ok(0) => return false,
            Ok(n) => self.line.extend_from_slice(&b[..n]),
            Err(e) => return matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
        }
        while let Some(end) = self.line.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.line.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            if let Some((host, Ok(port))) = line.trim().split_once(' ').map(|(h, p)| (h.to_string(), p.parse())) {
                if let Err(e) = self.listen(port) {
                    eprintln!("flurry-sideview: port {port}: {e}");
                }
                self.names.show(&host, port);
            }
        }
        true
    }

    fn accept(&mut self, listener: usize) {
        let (port, l) = &self.listeners[listener];
        // the links as they are now, looked at once if at all
        let near = std::cell::LazyCell::new(on_link);
        loop {
            let left = if self.conns.len() < MAX_CONNS { None } else { self.conns.iter().position(Conn::left) };
            if self.conns.len() >= MAX_CONNS && left.is_none() {
                return;
            }
            let mut sa: libc::sockaddr_storage = unsafe { zeroed() };
            let mut len = size_of_val(&sa) as u32;
            let fd = unsafe { libc::accept4(l.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) };
            if fd < 0 {
                if matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) && self.reserve.take().is_some() {
                    let fd = unsafe { libc::accept4(l.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) };
                    if fd >= 0 {
                        reset(&unsafe { OwnedFd::from_raw_fd(fd) });
                    }
                }
                return;
            }
            let client = unsafe { OwnedFd::from_raw_fd(fd) };
            // full: the longest left alone by its client makes room (a server that never ends its
            // side would hold it for good)
            if let Some(i) = left {
                self.conns.remove(i);
            }
            // its own address: where the client meant to go
            unsafe { libc::getsockname(fd, (&raw mut sa).cast(), &mut len) };
            let to = ip_of((&raw const sa).cast()).map_or(vec![], |ip| self.names.candidates(ip.to_canonical(), *port, |ip| std::cell::LazyCell::force(&near)(ip)));
            if to.is_empty() {
                reset(&client);
                continue;
            }
            self.conns.extend(Conn::new(client, to));
        }
    }

    /// The sandbox's lookups: each sent on from a socket of its own (a random port and id).
    fn queries(&mut self) {
        // a round's worth
        for _ in 0..MAX_LOOKUPS {
            let mut b = [0u8; 512];
            let mut client: libc::sockaddr_storage = unsafe { zeroed() };
            let mut info = [0u64; 8];
            let mut iov = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: b.len() };
            let mut m: libc::msghdr = unsafe { zeroed() };
            (m.msg_name, m.msg_namelen, m.msg_iov, m.msg_iovlen) = ((&raw mut client).cast(), size_of_val(&client) as u32, &mut iov, 1);
            (m.msg_control, m.msg_controllen) = (info.as_mut_ptr().cast(), size_of_val(&info) as _);
            let n = unsafe { libc::recvmsg(self.dns.as_raw_fd(), &mut m, 0) };
            if n < 0 {
                return;
            }
            let b = &b[..n as usize];
            let Some(q) = question(b).filter(|_| b[2] & 0xf8 == 0) else { continue };
            let asker = Asker { id: u16::from_be_bytes([b[0], b[1]]), addr: client, len: m.msg_namelen, info, info_len: m.msg_controllen as usize };
            if !matches!(q.kind, A | AAAA) || (q.kind == AAAA && !has_v6()) {
                self.tell(&asker, &q, 0, 0, &[]);
                continue;
            }
            // asked again: no answer came, so the next server's turn
            let again = self.lookups.iter().position(|o| o.q == q && o.asker.id == asker.id).and_then(|i| self.lookups.remove(i));
            let first = again.map_or(0, |o| o.server + 1);
            let servers = nameservers(&std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default());
            let mut id = [0u8; 2];
            unsafe { libc::getrandom(id.as_mut_ptr().cast(), 2, 0) };
            let id = u16::from_ne_bytes(id);
            // (one that can't be asked at all, as off its network, is passed over)
            let sent = (first..first + servers.len()).find_map(|i| Some((i, ask(servers[i % servers.len()], &query(id, &q)).ok()?)));
            let Some((server, sock)) = sent else {
                self.tell(&asker, &q, 2, 0, &[]);
                continue;
            };
            if self.lookups.len() >= MAX_LOOKUPS {
                self.lookups.pop_front();
            }
            self.lookups.push_back(Lookup { sock, id, q, server, asker });
        }
    }

    /// Passes a server's answer on, without the addresses that wouldn't be connected to; false if
    /// this wasn't it.
    fn answered(&mut self, l: &Lookup) -> bool {
        let mut b = [0u8; 1500];
        let (rcode, ttl, ips) = match l.sock.recv(&mut b) {
            Ok(n) => match answer(&b[..n], l.id, &l.q) {
                Some(a) => a,
                None => return false,
            },
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => return false,
            Err(_) => (2, 0, vec![]), // refused
        };
        let ips = self.names.learn(&l.q.name, l.q.kind, ips, |ip| on_link()(ip));
        self.tell(&l.asker, &l.q, rcode, ttl, &ips);
        true
    }

    fn tell(&self, to: &Asker, q: &Question, rcode: u8, ttl: u32, ips: &[IpAddr]) {
        let b = reply(to.id, q, rcode, ttl, ips);
        let mut iov = libc::iovec { iov_base: b.as_ptr() as *mut _, iov_len: b.len() };
        let mut m: libc::msghdr = unsafe { zeroed() };
        (m.msg_name, m.msg_namelen, m.msg_iov, m.msg_iovlen) = ((&raw const to.addr) as *mut _, to.len, &mut iov, 1);
        (m.msg_control, m.msg_controllen) = (to.info.as_ptr() as *mut _, to.info_len as _);
        unsafe { libc::sendmsg(self.dns.as_raw_fd(), &m, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn only_public_addresses() {
        for a in ["1.1.1.1", "100.63.0.1", "100.128.0.1", "172.15.0.1", "172.32.0.1", "192.0.1.1", "198.17.0.1", "223.255.255.1", "2606:4700::1111", "::ffff:1.1.1.1", "2a00:1450::1"] {
            assert!(public(ip(a)), "{a}");
        }
        for a in [
            "0.0.0.0", "10.77.1.5", "100.64.0.1", "100.127.255.255", "127.0.0.1", "127.9.9.9", "169.254.169.254", "172.16.0.1", "172.31.0.1", "192.168.1.1", "198.18.0.1", "198.19.0.1",
            "224.0.0.251", "255.255.255.255", "::", "::1", "fe80::1", "fc00::1", "fdff::1", "ff02::1", "::ffff:127.0.0.1", "::ffff:10.0.0.1", "::7f00:1", "64:ff9b::7f00:1", "64:ff9b:1::1",
            "2002:7f00:1::", "2001:0:1::1", "2001:db8::1", "3fff::1",
        ] {
            assert!(!public(ip(a)), "{a}");
        }
        assert!(on_link()(ip("127.0.0.1")));
        // rtmsg (the prefix second, the type eighth), then its attributes
        let route = |prefix: u8, kind: u8, attrs: &[(u16, u32)]| {
            let mut m = vec![10, prefix, 0, 0, 0, 0, 0, kind, 0, 0, 0, 0];
            attrs.iter().for_each(|(k, v)| attr(&mut m, *k, &v.to_ne_bytes()));
            m
        };
        let (link, router) = ((libc::RTA_OIF, 3), (libc::RTA_GATEWAY, 9));
        // a network on the link, one behind a router, the internet through a tunnel, this machine
        assert_eq!(route_link(&route(64, libc::RTN_UNICAST, &[link])), Some(3));
        assert_eq!(route_link(&route(48, libc::RTN_UNICAST, &[router, link])), None);
        assert_eq!(route_link(&route(1, libc::RTN_UNICAST, &[link])), None);
        assert_eq!(route_link(&route(0, libc::RTN_LOCAL, &[link])), Some(3));
        let whole = route(64, libc::RTN_UNICAST, &[link]);
        assert!((0..whole.len()).all(|i| route_link(&whole[..i]).is_none_or(|l| l == 3)));
        assert_eq!(direct_link(ip("127.0.0.1")).unwrap(), Some(1));
        assert!(in_network(ip("2a00:1:2:3::9"), ip("2a00:1:2:3::1"), ip("ffff:ffff:ffff:ffff::")));
        assert!(!in_network(ip("2a00:1:2:4::9"), ip("2a00:1:2:3::1"), ip("ffff:ffff:ffff:ffff::")));
        assert!(!in_network(ip("8.8.8.8"), ip("10.0.0.1"), ip("0.0.0.0")));
    }

    #[test]
    fn page_hosts() {
        for (url, want) in [
            ("http://plan.example.com/", Some(("plan.example.com", 80))),
            ("https://A.example:8443?x", Some(("a.example", 8443))),
            ("http://u:p@h.example.:3000/a@b", Some(("h.example", 3000))),
            ("http://[fd00::1]:81/", Some(("fd00::1", 81))),
            ("http://10.0.0.1", Some(("10.0.0.1", 80))),
            ("flurry:claude", None),
            ("http://h:99999/", None),
            ("http:///x", None),
        ] {
            assert_eq!(page_host(url), want.map(|(h, p)| (h.to_string(), p)), "{url}");
        }
    }

    #[test]
    fn page_hosts_by_name_only() {
        let far = |_| false;
        let (plan, stand) = (ip("10.77.1.5"), ip("198.19.0.1"));
        let mut n = Names::default();
        // before it is shown, a private address is no answer
        assert!(n.learn("plan.example", A, vec![plan], far).is_empty());
        n.show("plan.example", 80);
        assert_eq!(n.learn("plan.example", A, vec![plan], far), [stand]);
        assert_eq!(n.candidates(stand, 80, far), [SocketAddr::new(plan, 80)]);
        // its other ports, its address, another name for either: nowhere
        assert!(n.candidates(stand, 443, far).is_empty());
        assert!(n.candidates(plan, 80, far).is_empty());
        assert!(n.learn("evil.example", A, vec![plan, stand], far).is_empty());
        // its name can't be turned on this machine
        assert!(n.learn("plan.example", A, vec![ip("127.0.0.1"), ip("169.254.1.1")], far).is_empty());
        assert!(n.candidates(stand, 80, far).is_empty());
        // public names: the other addresses follow, never a private or near one
        let (a, b) = (ip("1.1.1.1"), ip("1.0.0.1"));
        assert_eq!(n.learn("one.example", A, vec![a, plan, b], far), [a, b]);
        assert_eq!(n.candidates(b, 443, far), [SocketAddr::new(b, 443), SocketAddr::new(a, 443)]);
        assert_eq!(n.candidates(a, 443, |i| i == a), [SocketAddr::new(b, 443)]);
        for i in 0..2 * MAX_NAMES {
            n.learn(&format!("n{i}"), A, vec![a], far);
        }
        assert_eq!(n.known.len(), MAX_NAMES);
        // pages by address, or this machine by name
        n.show("127.0.0.1", 3000);
        assert_eq!(n.candidates(ip("127.0.0.1"), 3000, far).len(), 1);
        assert!(n.candidates(ip("127.0.0.1"), 80, far).is_empty());
    }

    fn asked(name: &str, kind: u16) -> Vec<u8> {
        let mut m = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in name.split('.') {
            m.push(l.len() as u8);
            m.extend(l.as_bytes());
        }
        m.push(0);
        m.extend(kind.to_be_bytes());
        m.extend([0, 1]);
        m
    }

    #[test]
    fn dns_messages() {
        let q = question(&asked("WWW.Example.com", A)).unwrap();
        assert_eq!((q.name.as_str(), q.kind), ("www.example.com", A));
        let sent = query(7, &q);
        assert_eq!(question(&sent).unwrap(), q);
        let ips = [ip("1.2.3.4"), ip("10.0.0.1")];
        let whole = reply(7, &q, 0, 60, &ips);
        assert_eq!(answer(&whole, 7, &q), Some((0, 60, ips.to_vec())));
        // another id, a query, another name: not the answer
        assert_eq!(answer(&whole, 8, &q), None);
        assert_eq!(answer(&sent, 7, &q), None);
        assert_eq!(answer(&whole, 7, &question(&asked("x.example.com", A)).unwrap()), None);
        // cut anywhere: no panic, only whole records
        for i in 0..whole.len() {
            let _ = question(&whole[..i]);
            if let Some((_, _, v)) = answer(&whole[..i], 7, &q) {
                assert!(v.len() < 2);
            }
        }
        // hostile names: a pointer (loop), a long label, odd bytes, none
        for name in [&[0xc0u8, 12][..], &[64; 70], &[3, b'a', b' ', b'b', 0], &[3, b'a', b'.', b'b', 0], &[0]] {
            let mut m = asked("a", A)[..12].to_vec();
            m.extend(name);
            m.extend([0, 1, 0, 1]);
            assert_eq!(question(&m), None, "{name:?}");
        }
        assert_eq!(nameservers("# x\nnameserver 127.0.0.53\nnameserver fe80::1%wlan0\noptions edns0\n"), [ip("127.0.0.53"), ip("fe80::1")]);
        assert_eq!(nameservers(""), [ip("127.0.0.1")]);
    }

    /// Answers with bytes changed at random: never a panic, nor more than was asked for.
    #[test]
    fn hostile_answers() {
        let q = question(&asked("a.example", AAAA)).unwrap();
        let good = reply(7, &q, 0, 60, &[ip("2606:4700::1"), ip("::1"), ip("fe80::1")]);
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as usize % n
        };
        for _ in 0..200_000 {
            let mut m = good.clone();
            for _ in 0..1 + random(4) {
                let at = random(m.len());
                m[at] = random(256) as u8;
            }
            m.truncate(1 + random(2 * m.len()));
            let _ = question(&m);
            if let Some((rcode, ttl, ips)) = answer(&m, 7, &q) {
                assert!(rcode < 16 && ttl <= 300 && ips.len() <= 3);
                let told = reply(1, &q, rcode, ttl, &ips);
                assert_eq!(answer(&told, 1, &q), Some((rcode, ttl, ips)));
            }
        }
        // more records than are kept: a reply still counts them right
        let many: Vec<IpAddr> = (0..40).map(|i| Ipv6Addr::from(0x2606 << 112 | i).into()).collect();
        assert_eq!(answer(&reply(7, &q, 0, 9, &many), 7, &q).unwrap().2, many[..MAX_ADDRS]);
    }

    /// curl in the namespace, inside bwrap where it can run: (exit code, output). First, more
    /// connections to the first URL are opened and left than the relay keeps.
    fn curl(theirs: &UnixStream, ours: &UnixStream, pages: &[String], urls: &[&str]) -> Option<Vec<(i32, String)>> {
        let fd = theirs.as_raw_fd();
        let script = "h=${1#http://}; for i in {1..300}; do sleep 0.5 <>/dev/tcp/${h%:*}/${h##*:} & done; wait; for u; do o=$(curl -sS -m 8 \"$u\" 2>&1); echo \"$? $o\"; done";
        let mut c = Command::new("bwrap");
        c.args(["--unshare-all", "--share-net", "--unshare-user", "--disable-userns", "--die-with-parent", "--dev-bind", "/", "/", "--proc", "/proc", "--tmpfs", "/run/nscd", "--", "bash", "-c", "read -r _; ".to_string().as_str()]);
        let mut args: Vec<String> = c.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        *args.last_mut().unwrap() = format!("read -r _; {script}");
        let mut c = Command::new("bwrap");
        c.args(args).arg("sh").args(urls).stdin(Stdio::piped()).stdout(Stdio::piped());
        unsafe { c.pre_exec(move || enter(fd)) };
        let mut child = c.spawn().ok()?;
        let mut control = start(ours).ok()?;
        for p in pages {
            control.allow(p);
        }
        child.stdin.take()?.write_all(b"\n").ok()?;
        let out = child.wait_with_output().ok()?;
        let v: Vec<_> = String::from_utf8_lossy(&out.stdout).lines().map(|l| l.split_once(' ').unwrap_or((l, ""))).map(|(c, o)| (c.parse().unwrap_or(-1), o.to_string())).collect();
        (v.len() == urls.len()).then_some(v)
    }

    /// The real thing where it can run (bwrap needs unprivileged user namespaces; curl).
    #[test]
    fn sandbox_reaches_only_the_page() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut s = s;
                    if s.read(&mut [0; 4096]).is_ok_and(|n| n == 0) {
                        // nothing asked: its side stays open for good
                        std::mem::forget(s);
                        return;
                    }
                    let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\nreached\n");
                });
            }
        });
        let url = |h: &str| format!("http://{h}:{port}/");
        let (page, other) = (url("127.0.0.1"), url("127.0.0.2"));
        let page = page.trim_end_matches('/').to_string();
        let urls = [&page, &other, "http://127.0.0.1:80/", "http://10.77.1.5/", "http://192.168.1.1/", "http://[::1]:443/", "http://[fd00::1]/", "http://198.19.0.1/", "http://127.0.0.1:631/"];
        let (ours, theirs) = pair().unwrap();
        let Some(got) = curl(&theirs, &ours, std::slice::from_ref(&page), &urls) else { return eprintln!("skipped: bwrap or curl can't run here") };
        assert_eq!(got[0], (0, "reached".into()));
        for (u, r) in urls.iter().zip(&got).skip(1) {
            assert!(r.0 != 0 && !r.1.contains("reached"), "{u}: {r:?}");
        }
    }

    /// The sandbox can't see the host's abstract sockets (Xwayland's, no cookie asked): they belong
    /// to its network namespace. (EEXIST: it could.)
    #[test]
    fn no_abstract_sockets() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener};
        let name = format!("/tmp/.X11-unix/X{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(&name).unwrap();
        let _host = UnixListener::bind_addr(&addr).unwrap();
        assert!(UnixStream::connect_addr(&addr).is_ok());
        let run = |f: Box<dyn Fn(RawFd) -> std::io::Result<()> + Send + Sync>| {
            let (_ours, theirs) = pair().unwrap();
            let mut c = Command::new("true");
            unsafe { c.pre_exec(move || f(theirs.as_raw_fd())) };
            c.status().map(drop)
        };
        if run(Box::new(enter)).is_err() {
            return eprintln!("skipped: no user namespaces here");
        }
        run(Box::new(move |fd| {
            enter(fd)?;
            match UnixStream::connect_addr(&addr) {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
                _ => return Err(ErrorKind::AlreadyExists.into()),
            }
            // its own work: Servo's processes talk over some
            let _own = UnixListener::bind_addr(&addr)?;
            UnixStream::connect_addr(&addr).map(drop)
        }))
        .unwrap();
    }

    /// A connected pair on loopback.
    fn tcp() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }

    /// A connection being relayed, its ends as (client, server) see them.
    fn relayed() -> (TcpStream, TcpStream, Conn) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let (client, ours) = tcp();
        ours.set_nonblocking(true).unwrap();
        let mut c = Conn::new(ours.into(), vec![l.local_addr().unwrap()]).unwrap();
        let server = l.accept().unwrap().0;
        assert!(run(&mut c, 50));
        (client, server, c)
    }

    /// Relays until nothing happened for `ms`; false once it is over.
    fn run(c: &mut Conn, ms: i32) -> bool {
        let mut chunk = vec![0; CHUNK];
        loop {
            let mut fds = c.interest();
            if unsafe { libc::poll(fds.as_mut_ptr(), 3, ms) } == 0 {
                return true;
            }
            if !c.step(&fds, &mut chunk) {
                return false;
            }
        }
    }

    /// Whatever the size, the end arrives with nothing cut off (and nobody waits for it for good).
    #[test]
    fn the_end_is_passed_on() {
        for size in [0, 1, CHUNK, 2 * CHUNK, 3 * CHUNK, 4 * CHUNK, 9 * CHUNK + 7] {
            let (mut client, mut server, mut c) = relayed();
            for s in [&client, &server] {
                set(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, 4 << 20);
            }
            set(c.server[0].as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, 4 << 20);
            let t = std::thread::spawn(move || {
                server.write_all(&vec![7; size]).unwrap();
                server.shutdown(std::net::Shutdown::Write).unwrap();
                server
            });
            let server = t.join().unwrap();
            let r = std::thread::spawn(move || {
                client.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut got = vec![];
                client.read_to_end(&mut got).map(|_| got.len()).map_err(|e| e.kind())
            });
            run(&mut c, 200);
            assert_eq!(r.join().unwrap(), Ok(size));
            drop(server);
        }
    }

    /// The other family is tried at once: a dead address costs nothing where another answers.
    #[test]
    fn both_families_are_tried() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let good = l.local_addr().unwrap();
        // a listener whose queue is full drops SYNs, as a black hole
        let full = socket(libc::AF_INET6, libc::SOCK_STREAM).unwrap();
        bind(&full, true, 0).unwrap();
        check(unsafe { libc::listen(full.as_raw_fd(), 0) }).unwrap();
        let mut sa: libc::sockaddr_storage = unsafe { zeroed() };
        let mut len = size_of_val(&sa) as u32;
        unsafe { libc::getsockname(full.as_raw_fd(), (&raw mut sa).cast(), &mut len) };
        let port = u16::from_be(unsafe { (*(&raw const sa).cast::<libc::sockaddr_in6>()).sin6_port });
        let dead = SocketAddr::new(ip("::1"), port);
        let _fill: Vec<_> = (0..4).filter_map(|_| Conn::connect(&mut vec![dead])).collect();
        let (mut client, ours) = tcp();
        ours.set_nonblocking(true).unwrap();
        let mut c = Conn::new(ours.into(), vec![dead, good]).unwrap();
        assert_eq!(c.server.len(), 2);
        assert!(run(&mut c, 50) && !c.connecting);
        client.write_all(b"hi").unwrap();
        assert!(run(&mut c, 50));
        let mut b = [0; 2];
        l.accept().unwrap().0.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"hi");
        // refused one after the other: a reset; a client that gave up: over, whatever the server
        let (_client, ours) = tcp();
        let nobody = SocketAddr::new(ip("127.0.0.1"), 1);
        assert!(Conn::new(ours.into(), vec![nobody, nobody]).is_none_or(|mut c| !run(&mut c, 500)));
        let (client, ours) = tcp();
        let mut c = Conn::new(ours.into(), vec![dead]).unwrap();
        assert!(run(&mut c, 50) && c.connecting);
        drop(client);
        assert!(!run(&mut c, 50));
    }

    /// A server that answers without reading the whole request, then resets: its answer arrives,
    /// and the end is a reset, not a clean one.
    #[test]
    fn an_early_answer_arrives() {
        let (mut client, mut server, mut c) = relayed();
        client.write_all(b"POST").unwrap();
        assert!(run(&mut c, 50));
        server.write_all(b"413").unwrap();
        drop(server); // unread bytes: a reset
        client.write_all(b"more").unwrap();
        assert!(!run(&mut c, 50));
        drop(c);
        let mut b = [0; 8];
        assert_eq!(client.read(&mut b).unwrap(), 3);
        assert!(client.read(&mut b).is_err());
    }
}
