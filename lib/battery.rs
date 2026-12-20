// The battery, straight from sysfs (/sys/class/power_supply): no UPower. Plugging in or out and
// charge state changes arrive as kernel uevents on a netlink socket in the poll loop; the level
// itself has no event on most firmware, so while discharging it is read again on a timer that
// shortens as the next warning level nears (at the fastest drain seen), every
// MIN_WAIT_S on a charger (MAX_WAIT_S once Full), and on waking. Below WARN,
// CRITICAL and DANGER a warning card shows the level; at DANGER
// the laptop suspends DANGER_WAIT_MS later unless plugged in by then.

use std::cell::Cell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;

use crate::lib::{logind, notifd, notifySend};
use crate::ui::runtime::{self, Timer};
use crate::ui::state::global_state;

const SYS: &str = "/sys/class/power_supply";
/// Warning levels, percent: a card at each (kept up to date below them), suspend at the last.
const WARN: u8 = 20;
const CRITICAL: u8 = 10;
const DANGER: u8 = 3;
const LEVELS: [u8; 3] = [WARN, CRITICAL, DANGER];
/// Time to find a charger between the DANGER card and the suspend.
const DANGER_WAIT_MS: u64 = 10_000;
/// Re-read bounds while discharging; on a charger every MIN_WAIT_S, or MAX_WAIT_S once Full.
const MIN_WAIT_S: f64 = 10.0;
const MAX_WAIT_S: f64 = 120.0;
/// Seconds per percent assumed until a drop is seen: a fast drain, so the first waits run short.
const FAST_DRAIN_S: f64 = 60.0;

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Battery {
    /// 0 to 1
    pub percentage: f64,
    /// the kernel's status: Charging, Discharging, Not charging, Full or Unknown
    pub status: String,
    pub present: bool,
}

impl Battery {
    pub fn charging(&self) -> bool {
        self.status == "Charging"
    }
    /// running on battery: not charging, full or held by a charge limit
    pub fn on_battery(&self) -> bool {
        self.present && self.status == "Discharging"
    }
}

global_state! {
    pub fn battery() -> Battery = Battery::default();
}

thread_local! {
    /// the next re-read
    static NEXT: Cell<Option<Timer>> = const { Cell::new(None) };
    /// the lowest level warned about this discharge (100: none yet)
    static WARNED: Cell<u8> = const { Cell::new(100) };
    /// the warning card up, 0 if none
    static CARD: Cell<u32> = const { Cell::new(0) };
    static SUSPEND: Cell<Option<Timer>> = const { Cell::new(None) };
    /// the "Sleeping..." card before the suspend, 0 if none
    static SLEEP_CARD: Cell<u32> = const { Cell::new(0) };
    /// the last level change while discharging (when, percent), and the fastest drain seen (s per %)
    static LAST_DROP: Cell<Option<(Instant, u8)>> = const { Cell::new(None) };
    static DRAIN_S: Cell<f64> = const { Cell::new(FAST_DRAIN_S) };
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Every battery (type Battery, present, with a scope other than Device: not a mouse or a headset),
/// combined: the level weighted by each one's full charge, Charging or Discharging if any one is.
fn sample() -> Battery {
    let mut b = Battery::default();
    let (mut sum, mut weight) = (0.0, 0.0);
    let mut statuses = vec![];
    for e in std::fs::read_dir(SYS).into_iter().flatten().flatten() {
        let dir = e.path().to_string_lossy().into_owned();
        if read(&format!("{dir}/type")).as_deref() != Some("Battery")
            || read(&format!("{dir}/scope")).as_deref() == Some("Device")
            || read(&format!("{dir}/present")).as_deref() == Some("0")
        {
            continue;
        }
        let Some(cap) = read(&format!("{dir}/capacity")).and_then(|c| c.parse::<f64>().ok()) else { continue };
        let full =
            ["energy_full", "charge_full"].iter().find_map(|f| read(&format!("{dir}/{f}")).and_then(|v| v.parse::<f64>().ok())).filter(|&f| f > 0.0).unwrap_or(1.0);
        sum += cap.clamp(0.0, 100.0) * full;
        weight += full;
        statuses.push(read(&format!("{dir}/status")).unwrap_or_default());
    }
    if weight > 0.0 {
        b.present = true;
        b.percentage = sum / weight / 100.0;
        b.status = ["Charging", "Discharging", "Not charging", "Full"].iter().find(|s| statuses.iter().any(|x| x == *s)).map_or("Unknown", |s| s).to_string();
    }
    b
}

/// Reads the battery, warns or clears the warning, and sets the next re-read.
fn refresh() {
    let b = sample();
    battery().update(|old| {
        let changed = *old != b;
        *old = b.clone();
        changed
    });
    let pct = (b.percentage * 100.0).round() as u8;
    if !b.on_battery() {
        plugged_in();
        // read again soon unless Full: on plug-in the battery often reads Not charging or Unknown first and
        // turns Charging with no uevent of its own, which once left the bar on the old level for good
        schedule(Some(if b.status == "Full" { MAX_WAIT_S } else { MIN_WAIT_S }));
        return;
    }
    track_drain(pct);
    if let Some(&level) = LEVELS.iter().rev().find(|&&l| pct <= l) {
        warn(pct, level);
    }
    // the next level down, or empty: the sooner the closer, at the fastest drain seen
    let next = LEVELS.iter().copied().find(|&l| l < pct).unwrap_or(0);
    let wait = (f64::from(pct - next) * DRAIN_S.with(Cell::get)).clamp(MIN_WAIT_S, MAX_WAIT_S);
    schedule(Some(wait));
}

fn schedule(secs: Option<f64>) {
    let t = secs.map(|s| runtime::timeout((s * 1000.0) as u64, refresh));
    if let Some(old) = NEXT.with(|n| n.replace(t)) {
        old.cancel();
    }
}

/// Keeps the fastest drain seen this discharge, from the time between level changes.
fn track_drain(pct: u8) {
    let now = Instant::now();
    match LAST_DROP.with(Cell::get) {
        Some((at, was)) if pct < was => {
            let per = now.duration_since(at).as_secs_f64() / f64::from(was - pct);
            DRAIN_S.with(|d| d.set(d.get().min(per.max(1.0))));
            LAST_DROP.with(|l| l.set(Some((now, pct))));
        }
        Some(_) => {}
        None => LAST_DROP.with(|l| l.set(Some((now, pct)))),
    }
}

/// The warning card: the battery icon with "!" over the level, one card updated as it drops (again
/// if dismissed, once per level); at DANGER, a warning "Sleeping..." card and the suspend.
fn warn(pct: u8, level: u8) {
    let text = format!("{pct}%");
    let card = CARD.with(Cell::get);
    let up = card != 0 && notifd::get(card).is_some();
    if up {
        notifd::update_local(card, &text);
    }
    if level < WARNED.with(Cell::get) {
        WARNED.with(|w| w.set(level));
        if !up {
            CARD.with(|c| c.set(notifySend::notify_send("Battery", "battery-warning", &text, vec![])));
        }
        if level == DANGER {
            SLEEP_CARD.with(|c| c.set(notifySend::notify_send("Battery", "warning", "Sleeping...", vec![])));
            SUSPEND.with(|s| s.set(Some(runtime::timeout(DANGER_WAIT_MS, logind::suspend))));
        }
    }
}

/// On a charger: the warning and sleeping cards and a pending suspend go, the levels and drain start over.
fn plugged_in() {
    if let Some(t) = SUSPEND.with(Cell::take) {
        t.cancel();
    }
    for card in [CARD.with(|c| c.replace(0)), SLEEP_CARD.with(|c| c.replace(0))] {
        if card != 0 {
            notifd::dismiss(card);
        }
    }
    WARNED.with(|w| w.set(100));
    LAST_DROP.with(|l| l.set(None));
    DRAIN_S.with(|d| d.set(FAST_DRAIN_S));
}

/// The kernel's uevents, filtered to power supplies: a charger in or out, a charge state change.
fn listen() -> Option<OwnedFd> {
    const NETLINK_KOBJECT_UEVENT: i32 = 15;
    // SAFETY: plain socket calls on a fresh fd, owned right away
    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, NETLINK_KOBJECT_UEVENT);
        if fd < 0 {
            return None;
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as u16;
        // group 1: the kernel's own events (udev's re-broadcasts are group 2)
        addr.nl_groups = 1;
        if libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), std::mem::size_of::<libc::sockaddr_nl>() as u32) < 0 {
            return None;
        }
        Some(fd)
    }
}

pub fn start() {
    if let Some(fd) = listen() {
        let raw = fd.as_raw_fd();
        // lives as long as the shell
        std::mem::forget(fd);
        runtime::watch(raw, move || {
            let mut buf = [0u8; 4096];
            let mut power = false;
            loop {
                // SAFETY: reads into a stack buffer of its length
                let n = unsafe { libc::recv(raw, buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n <= 0 {
                    break;
                }
                // "action@devpath\0KEY=value\0...": only power supply events matter
                power |= buf[..n as usize].split(|&c| c == 0).any(|f| f == b"SUBSYSTEM=power_supply");
            }
            if power {
                refresh();
            }
        });
    }
    // the level moves during a suspend with no uevent on waking
    logind::sleeping().subscribe(|| {
        if !logind::sleeping().peek() {
            refresh();
        }
    });
    refresh();
}
