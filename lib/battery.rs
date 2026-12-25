// The battery, straight from sysfs (/sys/class/power_supply): no UPower. Plugged in or not is the
// charger's own `online`, right at its uevent: the battery's status can trail it by many seconds.
// Plugging in or out and charge state changes arrive as kernel uevents on a netlink socket in the
// poll loop; the level
// itself has no event on most firmware, so while discharging it is read again on a timer that
// shortens as the next warning level nears (at the fastest drain seen); on a charger every
// MIN_WAIT_S for SETTLE_S after a status change, then about once per percent while Charging (at
// the fastest rise seen) and every MAX_WAIT_S otherwise (Full, or held at a charge limit); and on
// waking. Below WARN,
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
/// Re-read bounds, on battery and on a charger.
const MIN_WAIT_S: f64 = 10.0;
const MAX_WAIT_S: f64 = 120.0;
/// On a charger, how long after a status change the battery is still read every MIN_WAIT_S: on
/// plug-in it often reads Not charging or Unknown first and turns Charging with no uevent of its own.
const SETTLE_S: f64 = 60.0;
/// Seconds per percent assumed until a drop is seen: a fast drain, so the first waits run short.
const FAST_DRAIN_S: f64 = 60.0;

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Battery {
    /// 0 to 1
    pub percentage: f64,
    /// the kernel's status: Charging, Discharging, Not charging, Full or Unknown
    pub status: String,
    pub present: bool,
    /// a charger is connected, whatever the battery's status still says
    pub plugged: bool,
}

impl Battery {
    pub fn charging(&self) -> bool {
        self.status == "Charging"
    }
    /// no charger connected
    pub fn on_battery(&self) -> bool {
        self.present && !self.plugged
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
    /// on a charger: the status last read and since when, the last level change while Charging,
    /// and the fastest rise seen (s per %)
    static STATUS: std::cell::RefCell<Option<(Instant, String)>> = const { std::cell::RefCell::new(None) };
    static LAST_RISE: Cell<Option<(Instant, u8)>> = const { Cell::new(None) };
    static RISE_S: Cell<f64> = const { Cell::new(FAST_DRAIN_S) };
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Whether a charger is connected, from each one's (is Mains, online): any online says yes, and all
/// offline says no if one is Mains. Else (USB ports alone may not cover a barrel plug, or no charger
/// is listed at all) the battery's status decides.
fn is_plugged(chargers: &[(bool, bool)], status: &str) -> bool {
    chargers.iter().any(|c| c.1) || (!chargers.iter().any(|c| c.0) && status != "Discharging")
}

/// Every battery (type Battery, present, with a scope other than Device: not a mouse or a headset),
/// combined: the level weighted by each one's full charge, Charging or Discharging if any one is.
/// None: the machine has none, not even one absent or unreadable right now.
fn sample() -> Option<Battery> {
    let mut b = Battery::default();
    let (mut sum, mut weight) = (0.0, 0.0);
    let mut statuses = vec![];
    let mut chargers = vec![];
    let mut any = false;
    for e in std::fs::read_dir(SYS).into_iter().flatten().flatten() {
        let dir = e.path().to_string_lossy().into_owned();
        if read(&format!("{dir}/scope")).as_deref() == Some("Device") {
            continue;
        }
        let kind = read(&format!("{dir}/type"));
        if kind.as_deref() != Some("Battery") {
            // online: 1 at a fixed voltage, 2 at a programmable one
            if let Some(online) = read(&format!("{dir}/online")) {
                chargers.push((kind.as_deref() == Some("Mains"), online != "0"));
            }
            continue;
        }
        any = true;
        if read(&format!("{dir}/present")).as_deref() == Some("0") {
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
        b.plugged = is_plugged(&chargers, &b.status);
    }
    any.then_some(b)
}

thread_local! {
    /// a read is running, and another was asked for since
    static READING: Cell<bool> = const { Cell::new(false) };
    static AGAIN: Cell<bool> = const { Cell::new(false) };
}

/// Reads the battery on a worker thread: the embedded controller behind it can take milliseconds to
/// answer, seconds on some firmware.
fn refresh() {
    if READING.replace(true) {
        return AGAIN.set(true);
    }
    runtime::spawn(async {
        let b = runtime::blocking(sample).await;
        READING.set(false);
        if AGAIN.take() {
            return refresh();
        }
        match b {
            Some(found) => apply(found),
            // the read panicked: tried again later
            None => schedule(Some(MAX_WAIT_S)),
        }
    });
}

/// Publishes the level, warns or clears the warning, and sets the next re-read.
fn apply(found: Option<Battery>) {
    let none = found.is_none();
    let b = found.unwrap_or_default();
    battery().update(|old| {
        let changed = *old != b;
        *old = b.clone();
        changed
    });
    let pct = (b.percentage * 100.0).round() as u8;
    // a charger too weak for the load: still draining once settled, so the warnings stay
    let settled = if b.on_battery() { 0.0 } else { settled_for(&b.status) };
    let draining = b.on_battery() || (b.status == "Discharging" && settled >= SETTLE_S);
    if !draining {
        plugged_in();
        // read again soon for a while after a status change: on plug-in the battery often reads Not
        // charging or Unknown first and turns Charging with no uevent of its own, which once left
        // the bar on the old level for good; then only as often as the level moves
        // (no battery at all, a desktop: one showing up is a uevent)
        if b.charging() {
            track(&LAST_RISE, &RISE_S, pct, true);
        }
        schedule((!none).then(|| charger_wait(&b.status, settled, RISE_S.with(Cell::get))));
        return;
    }
    // the charger's status and rise start over at the next plug-in
    if b.on_battery() {
        STATUS.with(|s| s.borrow_mut().take());
    }
    LAST_RISE.with(|l| l.set(None));
    RISE_S.with(|r| r.set(FAST_DRAIN_S));
    track(&LAST_DROP, &DRAIN_S, pct, false);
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

type Last = std::thread::LocalKey<Cell<Option<(Instant, u8)>>>;
type Rate = std::thread::LocalKey<Cell<f64>>;

/// Keeps the fastest drain (or rise, `up`) seen, from the time between level changes that way.
fn track(last: &'static Last, rate: &'static Rate, pct: u8, up: bool) {
    let now = Instant::now();
    match last.with(Cell::get) {
        Some((at, was)) if (up && pct > was) || (!up && pct < was) => {
            let per = now.duration_since(at).as_secs_f64() / f64::from(was.abs_diff(pct));
            rate.with(|d| d.set(d.get().min(per.max(1.0))));
            last.with(|l| l.set(Some((now, pct))));
        }
        Some(_) => {}
        None => last.with(|l| l.set(Some((now, pct)))),
    }
}

/// Seconds since the status on a charger last changed (0: it just did).
fn settled_for(status: &str) -> f64 {
    STATUS.with(|s| {
        let mut s = s.borrow_mut();
        match &*s {
            Some((at, was)) if was == status => at.elapsed().as_secs_f64(),
            _ => {
                *s = Some((Instant::now(), status.to_string()));
                0.0
            }
        }
    })
}

/// The next re-read on a charger: soon while a status change settles, then once per percent
/// while Charging (at the fastest rise seen), else rarely: Full or held at a charge limit, the
/// level stays put and a change of status or charger comes as a uevent.
fn charger_wait(status: &str, settled_s: f64, rise_s: f64) -> f64 {
    if status == "Full" {
        MAX_WAIT_S
    } else if settled_s < SETTLE_S {
        MIN_WAIT_S
    } else if status == "Charging" {
        rise_s.clamp(MIN_WAIT_S, MAX_WAIT_S)
    } else {
        MAX_WAIT_S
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
                    // the kernel dropped events: one may have been the charger's
                    if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOBUFS) {
                        power = true;
                        continue;
                    }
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
    // at launch the services started next go by it (the clipper: only on a charger)
    apply(sample());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_charger_decides_before_the_battery_does() {
        // the battery's status still trails: plugged in, unplugged
        assert!(is_plugged(&[(true, true), (false, false)], "Discharging"));
        assert!(!is_plugged(&[(true, false), (false, false)], "Charging"));
        // charging over USB-C
        assert!(is_plugged(&[(true, false), (false, true)], "Discharging"));
        // no Mains listed: the status decides
        for chargers in [&[][..], &[(false, false)][..]] {
            assert!(is_plugged(chargers, "Charging"));
            assert!(is_plugged(chargers, "Not charging"));
            assert!(!is_plugged(chargers, "Discharging"));
        }
    }

    #[test]
    fn charger_reads_soon_only_while_settling() {
        // right after a plug-in or a status change: soon, whatever it reads (but Full)
        for status in ["Charging", "Not charging", "Unknown"] {
            assert_eq!(charger_wait(status, 0.0, FAST_DRAIN_S), MIN_WAIT_S);
            assert_eq!(charger_wait(status, SETTLE_S - 1.0, FAST_DRAIN_S), MIN_WAIT_S);
        }
        assert_eq!(charger_wait("Full", 0.0, FAST_DRAIN_S), MAX_WAIT_S);
        // settled: Charging about once per percent, within bounds
        assert_eq!(charger_wait("Charging", SETTLE_S, 45.0), 45.0);
        assert_eq!(charger_wait("Charging", SETTLE_S, 2.0), MIN_WAIT_S);
        assert_eq!(charger_wait("Charging", SETTLE_S, 900.0), MAX_WAIT_S);
        // held at a charge limit, or unknown: the level stays put, uevents bring the rest
        assert_eq!(charger_wait("Not charging", SETTLE_S, FAST_DRAIN_S), MAX_WAIT_S);
        assert_eq!(charger_wait("Unknown", 3600.0, FAST_DRAIN_S), MAX_WAIT_S);
    }

    #[test]
    fn status_change_restarts_the_settle_window() {
        assert_eq!(settled_for("Not charging"), 0.0);
        assert!(settled_for("Not charging") >= 0.0);
        STATUS.with(|s| s.borrow_mut().as_mut().unwrap().0 -= std::time::Duration::from_secs(90));
        assert!(settled_for("Not charging") >= 90.0);
        assert_eq!(settled_for("Charging"), 0.0);
    }

    #[test]
    fn tracks_the_fastest_change_each_way() {
        let now = Instant::now();
        LAST_RISE.with(|l| l.set(Some((now - std::time::Duration::from_secs(80), 50))));
        track(&LAST_RISE, &RISE_S, 52, true);
        assert_eq!(RISE_S.with(Cell::get).round(), 40.0);
        // a drop doesn't count as a rise
        track(&LAST_RISE, &RISE_S, 51, true);
        assert_eq!(LAST_RISE.with(Cell::get).map(|l| l.1), Some(52));
        LAST_DROP.with(|l| l.set(Some((now - std::time::Duration::from_secs(30), 40))));
        track(&LAST_DROP, &DRAIN_S, 39, false);
        assert_eq!(DRAIN_S.with(Cell::get).round(), 30.0);
    }
}
