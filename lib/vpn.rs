// The VPN toggle (settings::VPN): a system unit that holds a link up while it runs, started and
// stopped over systemd's D-Bus API (polkit decides who may). Whether it is on is that link's up flag,
// from the rtnetlink socket `wired` already listens on, so a `networkctl up` from elsewhere shows too.
// A toggle shows its target at once; the link's steps on the way (created down, then up) are not
// shown, only where it lands, or the old state back if systemd refuses or the job fails.

use std::cell::Cell;

use crate::lib::dbus::{self, SignalFilter, method};
use crate::lib::notifySend::notify_send;
use crate::settings::VPN;
use crate::ui::state::global_state;

global_state! {
    /// Shown as on: the link is up, or a start is on its way.
    pub fn on() -> bool = false;
}

thread_local! {
    /// The link's actual up flag.
    static LINK: Cell<bool> = const { Cell::new(false) };
    /// A start (true) or stop (false) on its way: until the link lands there or the job ends.
    static PENDING: Cell<Option<bool>> = const { Cell::new(None) };
    static SUBSCRIBED: Cell<bool> = const { Cell::new(false) };
}

pub fn available() -> bool {
    VPN.is_some()
}

/// A link appeared, changed or went away (`up` false when gone), from `wired`'s rtnetlink socket.
pub fn on_link(name: &str, up: bool) {
    if !VPN.is_some_and(|(_, iface)| iface == name) {
        return;
    }
    LINK.set(up);
    match PENDING.get() {
        Some(want) if want != up => {}
        _ => settle(),
    }
}

/// Back to the link's own state.
fn settle() {
    PENDING.set(None);
    on().set(LINK.get());
}

/// systemd's JobRemoved for the unit: a failed job puts the old state back.
fn job_removed(unit: &str, m: &dbus::Message) {
    let Ok((_, _, name, result)) = m.read4::<u32, dbus::Path, &str, &str>() else { return };
    let Some(want) = PENDING.get() else { return };
    if name != unit {
        return;
    }
    if result != "done" {
        settle();
        let failed = if want { "Could not connect" } else { "Could not disconnect" };
        notify_send("VPN", failed, &format!("{unit}: {result}"), vec![]);
    } else if LINK.get() != want {
        // the unit finished without moving the link
        settle();
    }
}

pub fn toggle() {
    let (Some((unit, _)), Some(bus)) = (VPN, dbus::system()) else { return };
    if PENDING.get().is_some() {
        return;
    }
    if !SUBSCRIBED.replace(true) {
        let filter = SignalFilter {
            sender: Some("org.freedesktop.systemd1".into()),
            interface: Some("org.freedesktop.systemd1.Manager".into()),
            member: Some("JobRemoved".into()),
            ..Default::default()
        };
        bus.subscribe(filter, move |m| job_removed(unit, m));
        bus.send(method("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "Subscribe"));
    }
    let want = !on().peek();
    // restart, not start: the unit may still be active with its link downed by hand
    let (member, failed) = if want { ("RestartUnit", "Could not connect") } else { ("StopUnit", "Could not disconnect") };
    let msg = method("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", member).append2(unit, "replace");
    PENDING.set(Some(want));
    on().set(want);
    bus.call_cb(msg, move |r| {
        if let Err(e) = r {
            settle();
            notify_send("VPN", failed, &e, vec![]);
        }
    });
}
