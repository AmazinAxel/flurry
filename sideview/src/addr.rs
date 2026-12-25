// Which addresses are the public internet and which this machine or near it, for the sideview's relay
// (net.rs) and for the links flurry opens (widgets/sideview.rs).
// std + libc only.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub fn check(r: libc::c_int) -> std::io::Result<libc::c_int> {
    if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(r) }
}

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
pub fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => v4_public(ip),
        IpAddr::V6(ip) => {
            let s = ip.segments();
            s[0] & 0xe000 == 0x2000 && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8)) && s[0] != 0x2002 && !(s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}

/// This machine or the link alone: never what a shown page's name may stand for.
pub fn local_only(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.octets()[0] == 0 || ip.is_link_local() || ip.octets()[0] >= 224,
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified() || ip.is_unicast_link_local() || ip.is_multicast(),
    }
}

pub fn ip_of(sa: *const libc::sockaddr) -> Option<IpAddr> {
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
pub fn on_link() -> impl Fn(IpAddr) -> bool {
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

/// Whether a link to this host stays on the public internet, whatever way its address is written.
/// Looks it up: not for the poll loop. (Its answer may differ by the time a browser asks; what it is
/// now is what a page can count on.)
pub fn public_host(host: &str, port: u16) -> bool {
    // (a browser maps other characters to these first)
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':')) {
        return false;
    }
    let Ok(at) = (host, port).to_socket_addrs() else { return false };
    let (near, mut any) = (on_link(), false);
    at.map(|a| a.ip()).all(|ip| {
        any = true;
        public(ip) && !near(ip)
    }) && any
}

/// Appends a netlink attribute.
pub fn attr(m: &mut Vec<u8>, kind: u16, data: &[u8]) {
    m.extend((4 + data.len() as u16).to_ne_bytes());
    m.extend(kind.to_ne_bytes());
    m.extend(data);
    m.resize(m.len().next_multiple_of(4), 0);
}

/// One rtnetlink request; the body of its answer (none: acknowledged).
pub fn netlink(kind: u16, flags: i32, body: &[u8]) -> std::io::Result<Vec<u8>> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn links_to_the_internet_only() {
        for h in ["8.8.8.8", "134744072", "0x08080808", "2606:4700::1111"] {
            // (without a route there, all refused)
            assert!(public_host(h, 443) || on_link()(ip(if h.contains(':') { h } else { "8.8.8.8" })), "{h}");
        }
        for h in [
            "127.0.0.1", "127.1", "2130706433", "0x7f000001", "0177.0.0.1", "0", "::1", "::ffff:127.0.0.1", "localhost", "10.0.0.1", "192.168.1.1", "0300.0250.1.1", "169.254.1.1",
            "100.64.0.1", "fd00::1", "fe80::1", "fe80::1%lo", "%31%32%37.0.0.1", "\u{ff11}27.0.0.1", "", "nowhere.invalid",
        ] {
            assert!(!public_host(h, 443), "{h}");
        }
    }
}
