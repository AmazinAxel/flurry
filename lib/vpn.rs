// The VPN toggle (settings::VPN): a system unit that holds a link up while it runs, started and
// stopped over systemd's D-Bus API (polkit decides who may). Whether it is on is that link's up flag,
// from the rtnetlink socket `wired` already listens on, so a `networkctl up` from elsewhere shows too.

use crate::lib::dbus::{self, method};
use crate::lib::notifySend::notify_send;
use crate::settings::VPN;
use crate::ui::state::global_state;

global_state! {
    /// The VPN's link is up.
    pub fn on() -> bool = false;
    /// A start or stop is on its way: until the link changes or systemd refuses.
    pub fn busy() -> bool = false;
}

pub fn available() -> bool {
    VPN.is_some()
}

/// A link appeared, changed or went away (`up` false when gone), from `wired`'s rtnetlink socket.
pub fn on_link(name: &str, up: bool) {
    if VPN.is_some_and(|(_, iface)| iface == name) {
        on().set(up);
        busy().set(false);
    }
}

pub fn toggle() {
    let (Some((unit, _)), Some(bus)) = (VPN, dbus::system()) else { return };
    if busy().peek() {
        return;
    }
    // restart, not start: the unit may still be active with its link downed by hand
    let (member, failed) = if on().peek() { ("StopUnit", "Could not disconnect") } else { ("RestartUnit", "Could not connect") };
    let msg = method("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", member).append2(unit, "replace");
    busy().set(true);
    bus.call_cb(msg, move |r| {
        if let Err(e) = r {
            busy().set(false);
            notify_send("VPN", failed, &e, vec![]);
        }
    });
}
