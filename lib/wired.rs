// Whether a wired link (an Ethernet port or adapter, or USB tethering: a phone showing up as a USB
// network card) carries a default route. Link and route changes arrive on an rtnetlink socket in
// the poll loop (the VPN link's up flag rides along: `vpn::on_link`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::os::fd::RawFd;
use std::path::Path;

use crate::ui::runtime;
use crate::ui::state::global_state;

pub const WIRED_ICON: &str = "wired";

global_state! {
    /// A wired link is up and carries a default route (false while it is still getting an address).
    pub fn online() -> bool = false;
}

const NLM_F_REQUEST: u16 = 1;
const NLM_F_DUMP: u16 = 0x300;
/// on a notification: this route took the place of one with its metric
const NLM_F_REPLACE: u16 = 0x100;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_GETROUTE: u16 = 26;
const RTMGRP_LINK: u32 = 1;
const RTMGRP_IPV4_ROUTE: u32 = 0x40;
const RTMGRP_IPV6_ROUTE: u32 = 0x400;
const IFLA_IFNAME: u16 = 3;
const IFLA_OPERSTATE: u16 = 16;
const IF_OPER_UNKNOWN: u8 = 0;
const IF_OPER_UP: u8 = 6;
const IFF_UP: u32 = 1;
const IFF_LOWER_UP: u32 = 0x10000;
const ARPHRD_ETHER: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_TABLE: u16 = 15;
const RT_TABLE_MAIN: u32 = 254;
const RTN_UNICAST: u8 = 1;
const SEQ_LINKS: u32 = 1;
const SEQ_ROUTES: u32 = 2;

struct Link {
    name: String,
    up: bool,
    /// backed by a device and not wireless (not Wi-Fi, a bridge, veth or tunnel)
    wired: bool,
}

/// A default route: (family, output link, metric, gateway).
type Route = (u8, u32, u32, Vec<u8>);

thread_local! {
    static FD: Cell<RawFd> = const { Cell::new(-1) };
    /// Ethernet-type links by index
    static LINKS: RefCell<HashMap<u32, Link>> = RefCell::default();
    static ROUTES: RefCell<HashSet<Route>> = RefCell::default();
    /// a dump is running: the kernel refuses (EBUSY) another until it is done
    static DUMPING: Cell<bool> = const { Cell::new(false) };
    /// messages were lost during a dump: start over after it
    static AGAIN: Cell<bool> = const { Cell::new(false) };
}

/// Whether `name` is a physical wired link, from sysfs (both are there once the link is announced).
fn is_wired(name: &str) -> bool {
    let base = Path::new("/sys/class/net").join(name);
    base.join("device").exists() && !base.join("wireless").exists() && !base.join("phy80211").exists()
}

fn request(ty: u16, seq: u32, body: &[u8]) {
    let len = 16 + body.len();
    let mut b = Vec::with_capacity(len);
    b.extend((len as u32).to_ne_bytes());
    b.extend(ty.to_ne_bytes());
    b.extend((NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    b.extend(seq.to_ne_bytes());
    b.extend(0u32.to_ne_bytes());
    b.extend(body);
    DUMPING.set(unsafe { libc::send(FD.with(Cell::get), b.as_ptr().cast(), b.len(), 0) } > 0);
}

/// Starts over from a link dump; the route dump follows once it is done (one dump at a time).
fn resync() {
    if DUMPING.get() {
        return AGAIN.set(true);
    }
    LINKS.with(|l| l.borrow_mut().clear());
    ROUTES.with(|r| r.borrow_mut().clear());
    // an ifinfomsg for any family
    request(RTM_GETLINK, SEQ_LINKS, &[0; 16]);
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_ne_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_ne_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// rtattrs: (type, payload).
fn attrs(mut b: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if b.len() < 4 {
            return None;
        }
        let len = u16_at(b, 0) as usize;
        if len < 4 || len > b.len() {
            return None;
        }
        let item = (u16_at(b, 2) & 0x3fff, &b[4..len]);
        b = &b[((len + 3) & !3).min(b.len())..];
        Some(item)
    })
}

fn on_link(ty: u16, body: &[u8]) {
    if body.len() < 16 {
        return;
    }
    let (kind, index, flags) = (u16_at(body, 2), u32_at(body, 4), u32_at(body, 8));
    let mut name = None;
    let mut oper = IF_OPER_UNKNOWN;
    for (t, d) in attrs(&body[16..]) {
        match t {
            IFLA_IFNAME => name = std::ffi::CStr::from_bytes_until_nul(d).ok().map(|s| s.to_string_lossy().into_owned()),
            IFLA_OPERSTATE => oper = d.first().copied().unwrap_or(IF_OPER_UNKNOWN),
            _ => {}
        }
    }
    // any link type: a WireGuard link is not Ethernet
    if let Some(n) = &name {
        crate::lib::vpn::on_link(n, ty == RTM_NEWLINK && flags & IFF_UP != 0);
    }
    let up = ty == RTM_NEWLINK && kind == ARPHRD_ETHER && (oper == IF_OPER_UP || (oper == IF_OPER_UNKNOWN && flags & IFF_LOWER_UP != 0));
    if !up {
        // the kernel flushes IPv4 routes of a downed link without a DELROUTE
        ROUTES.with(|r| r.borrow_mut().retain(|(_, oif, _, _)| *oif != index));
    }
    LINKS.with(|l| {
        let mut l = l.borrow_mut();
        if ty == RTM_DELLINK || kind != ARPHRD_ETHER {
            l.remove(&index);
            return;
        }
        match (l.get_mut(&index), name) {
            (Some(link), None) => link.up = up,
            (Some(link), Some(n)) if n == link.name => link.up = up,
            // new or renamed
            (_, Some(n)) => {
                let wired = is_wired(&n);
                l.insert(index, Link { name: n, up, wired });
            }
            (None, None) => {}
        }
    });
}

fn on_route(ty: u16, replace: bool, body: &[u8]) {
    if body.len() < 12 {
        return;
    }
    let (family, dst_len, mut table, rtype) = (body[0], body[1], body[4] as u32, body[7]);
    let (mut oif, mut metric, mut gateway) = (0, 0, vec![]);
    for (t, d) in attrs(&body[12..]) {
        match t {
            RTA_TABLE if d.len() >= 4 => table = u32_at(d, 0),
            RTA_OIF if d.len() >= 4 => oif = u32_at(d, 0),
            RTA_PRIORITY if d.len() >= 4 => metric = u32_at(d, 0),
            RTA_GATEWAY => gateway = d.to_vec(),
            _ => {}
        }
    }
    if dst_len != 0 || table != RT_TABLE_MAIN || rtype != RTN_UNICAST || oif == 0 {
        return;
    }
    ROUTES.with(|r| {
        let mut r = r.borrow_mut();
        let route = (family, oif, metric, gateway);
        if ty == RTM_NEWROUTE {
            if replace {
                // the replaced one gets no DELROUTE
                r.retain(|(f, _, m, _)| (*f, *m) != (family, metric));
            }
            r.insert(route);
        } else {
            r.remove(&route);
        }
    });
}

fn on_messages(b: &[u8]) {
    let mut off = 0;
    while off + 16 <= b.len() {
        let len = u32_at(b, off) as usize;
        if len < 16 || off + len > b.len() {
            break;
        }
        let (ty, seq, body) = (u16_at(b, off + 4), u32_at(b, off + 8), &b[off + 16..off + len]);
        match ty {
            RTM_NEWLINK | RTM_DELLINK => on_link(ty, body),
            RTM_NEWROUTE | RTM_DELROUTE => on_route(ty, u16_at(b, off + 6) & NLM_F_REPLACE != 0, body),
            NLMSG_DONE | NLMSG_ERROR => {
                DUMPING.set(false);
                if AGAIN.replace(false) {
                    resync();
                } else if seq == SEQ_LINKS {
                    // an rtmsg for any family
                    request(RTM_GETROUTE, SEQ_ROUTES, &[0; 12]);
                }
            }
            _ => {}
        }
        off += (len + 3) & !3;
    }
}

fn read() {
    let fd = FD.with(Cell::get);
    // dump parts are at most 32 KiB
    let mut buf = [0u8; 32768];
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            // the kernel dropped messages: the state is unknown until a fresh dump
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOBUFS) {
                resync();
                continue;
            }
            break;
        }
        on_messages(&buf[..n as usize]);
    }
    let now = LINKS.with(|l| ROUTES.with(|r| r.borrow().iter().any(|(_, oif, _, _)| l.borrow().get(oif).is_some_and(|k| k.up && k.wired))));
    online().set(now);
}

/// Called once at launch.
pub fn start() {
    let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE) };
    if fd < 0 {
        return;
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    addr.nl_groups = RTMGRP_LINK | RTMGRP_IPV4_ROUTE | RTMGRP_IPV6_ROUTE;
    if unsafe { libc::bind(fd, (&raw const addr).cast(), size_of::<libc::sockaddr_nl>() as u32) } < 0 {
        unsafe { libc::close(fd) };
        return;
    }
    FD.with(|f| f.set(fd));
    runtime::watch(fd, read);
    resync();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_route(oif: u32, metric: u32, gateway: [u8; 4]) -> Vec<u8> {
        let mut b = vec![libc::AF_INET as u8, 0, 0, 0, RT_TABLE_MAIN as u8, 0, 0, RTN_UNICAST, 0, 0, 0, 0];
        for (t, d) in [(RTA_OIF, oif.to_ne_bytes()), (RTA_PRIORITY, metric.to_ne_bytes()), (RTA_GATEWAY, gateway)] {
            b.extend(8u16.to_ne_bytes());
            b.extend(t.to_ne_bytes());
            b.extend(d);
        }
        b
    }

    #[test]
    fn replaced_route_is_gone() {
        let n = || ROUTES.with(|r| r.borrow().len());
        on_route(RTM_NEWROUTE, false, &default_route(2, 5, [10, 0, 0, 1]));
        on_route(RTM_NEWROUTE, false, &default_route(2, 6, [10, 0, 0, 1]));
        on_route(RTM_NEWROUTE, true, &default_route(3, 5, [10, 0, 0, 3]));
        assert_eq!(n(), 2);
        on_route(RTM_DELROUTE, false, &default_route(3, 5, [10, 0, 0, 3]));
        on_route(RTM_DELROUTE, false, &default_route(2, 6, [10, 0, 0, 1]));
        assert_eq!(n(), 0);
    }

    /// Messages lost while a dump runs: started over once it is done, not refused by the kernel.
    #[test]
    fn resync_during_a_dump_starts_over() {
        start();
        let fd = FD.with(Cell::get);
        if fd < 0 {
            return eprintln!("skipped: no rtnetlink here");
        }
        runtime::unwatch(fd);
        assert!(DUMPING.get());
        resync();
        assert!(AGAIN.get());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while DUMPING.get() {
            assert!(std::time::Instant::now() < end);
            read();
        }
        assert!(!AGAIN.get());
        // lo is no Ethernet link: a type 772 link is not kept, so compare with sysfs
        let ether = std::fs::read_dir("/sys/class/net").unwrap().flatten().filter(|e| std::fs::read_to_string(e.path().join("type")).is_ok_and(|t| t.trim() == "1"));
        assert_eq!(LINKS.with(|l| l.borrow().len()), ether.count());
    }

    #[test]
    fn survives_malformed_messages() {
        let msg = |ty: u16, body: &[u8]| {
            let mut b = ((16 + body.len()) as u32).to_ne_bytes().to_vec();
            b.extend(ty.to_ne_bytes());
            b.extend([0; 10]);
            b.extend(body);
            b
        };
        let mut link = vec![0u8; 16];
        link[2] = ARPHRD_ETHER as u8;
        link[4] = 7;
        link.extend([8, 0, IFLA_IFNAME as u8, 0, b'e', b't', b'h', 0, 5, 0, IFLA_OPERSTATE as u8, 0, IF_OPER_UP, 0, 0, 0]);
        let whole = [msg(RTM_NEWLINK, &link), msg(RTM_NEWROUTE, &default_route(7, 5, [10, 0, 0, 1])), msg(RTM_DELLINK, &link)].concat();
        (0..whole.len()).for_each(|n| on_messages(&whole[..n]));
        let mut seed = 1u32;
        let mut rand = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize
        };
        for _ in 0..50_000 {
            let mut m = whole.clone();
            for _ in 0..1 + rand() % 4 {
                let i = rand() % m.len();
                m[i] = [0, 1, 3, 0x7f, 0xff, rand() as u8][rand() % 6];
            }
            on_messages(&m);
        }
    }

    #[test]
    fn attrs_stop_at_bad_lengths() {
        for b in [&[0u8, 0, 1, 0][..], &[3, 0, 1, 0], &[255, 255, 1, 0, 9], &[5, 0]] {
            assert_eq!(attrs(b).count(), 0);
        }
        assert_eq!(attrs(&[5, 0, 1, 0, 7]).collect::<Vec<_>>(), [(1, &[7u8][..])]);
        on_link(RTM_NEWLINK, &[0; 15]);
        on_route(RTM_NEWROUTE, false, &[0; 11]);
    }
}
