// Wi-Fi menu over iwd. The password popover is an inline entry under the row.

use std::cell::RefCell;
use std::cmp::Reverse;

use xkbcommon::xkb::Keysym;

use crate::lib::dbus::{Path, prop_str};
use crate::lib::deviceMenu::{DeviceMenu, FocusMemory, Trailing, aside_row, device_menu, device_row, indicator};
use crate::lib::iwd::{self, DEVICE, KNOWN_NETWORK, NETWORK, STATION};
use crate::lib::menuState::{current, focus_menu};
use crate::lib::menuWindow::watch_in;
use crate::lib::privacy::{Kind, capture, streaming};
use crate::lib::searchDialog::plain_entry;
use crate::lib::style::{SPACE_L, SPACE_S};
use crate::lib::vpn;
use crate::lib::wired::{self, WIRED_ICON};
use crate::ui::entry::{self, Entry, EntryRef, Secret};
use crate::ui::node::{Align, Node, Sides, Style};
use crate::ui::runtime;
use crate::ui::state::global_state;
use crate::ui::wayland::KeyEvent;

const LEVEL_ICONS: [&str; 4] = ["wifi-0", "wifi-1", "wifi-2", "wifi-3"];

#[derive(Clone, PartialEq)]
struct WifiNet {
    ssid: String,
    security: String,
    level: usize,
    known: bool,
}

thread_local! {
    static PENDING: RefCell<String> = const { RefCell::new(String::new()) };
    static FOCUSED: FocusMemory = const { FocusMemory::new("wifi:") };
    /// network path with the open password entry
    static PASSWORD: RefCell<Option<(String, EntryRef)>> = const { RefCell::new(None) };
    /// an unknown open network activated once: the next activation joins it
    static OPEN_ARMED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Redraws the menu window on Wi-Fi changes while the Wi-Fi menu is open.
pub fn watch(w: &std::rc::Rc<crate::ui::window::Win>) {
    const WIFI: &[&str] = &["wifi"];
    watch_in(w, &nets(), WIFI);
    watch_in(w, &connected(), WIFI);
    watch_in(w, &connecting(), WIFI);
    watch_in(w, &show_all(), WIFI);
    watch_in(w, &iwd::scanning(), WIFI);
    watch_in(w, &iwd::powered(), WIFI);
    watch_in(w, &wired::online(), WIFI);
    watch_in(w, &vpn::on(), WIFI);
}

global_state! {
    /// (network path, network) in menu order
    fn nets() -> Vec<(String, WifiNet)> = vec![];
    fn connected() -> String = String::new();
    fn connecting() -> String = String::new();
    /// unknown networks listed too (after a scan); the list itself always holds them all
    fn show_all() -> bool = false;
}

/// The listed networks, in order: known, connected or joining, or any after a scan.
fn shown() -> Vec<(String, WifiNet)> {
    let (all, conn, joining) = (show_all().peek(), connected().peek(), connecting().peek());
    nets().peek().into_iter().filter(|(p, n)| n.known || all || *p == conn || *p == joining).collect()
}

/// Rows the menu opens with.
pub fn row_count() -> usize {
    shown().len()
}

/// Signal is in 100*dBm units from iwd
fn sig_level(mbm: i64) -> usize {
    [-6000, -7500, -8500].iter().position(|t| mbm >= *t).map_or(0, |i| 3 - i)
}

fn row_id(path: &str) -> String {
    FOCUSED.with(|f| f.row_id(path))
}

pub fn focus_target() -> Option<String> {
    if inert() {
        return None;
    }
    if !iwd::powered().peek() {
        return None;
    }
    let list: Vec<String> = shown().into_iter().map(|(p, _)| p).collect();
    for p in [FOCUSED.with(FocusMemory::last), Some(connected().peek())].into_iter().flatten() {
        if list.contains(&p) {
            return Some(row_id(&p));
        }
    }
    list.first().map(|p| row_id(p))
}

/// Rebuilds the list from iwd's caches on the next idle pass.
fn queue_refresh() {
    // kept live while the menu is closed, so it opens on the current list
    runtime::idle_once(refresh);
}

fn clear() {
    nets().set(vec![]);
    connected().set(String::new());
    connecting().set(String::new());
}

/// The list from iwd's cached tree and ordered networks (unknown ones too: the menu filters).
fn refresh() {
    // the open password entry keeps its row where it is
    if PASSWORD.with(|p| p.borrow().is_some()) {
        return;
    }
    let station = iwd::station();
    if !iwd::powered().peek() || station.is_empty() {
        return clear();
    }
    let ordered = iwd::ordered();
    let (current_net, joining, mut next) = iwd::with_objects(|objects| {
        let st = objects.get(&Path::from(station.as_str())).and_then(|i| i.get(STATION));
        let current_net = st.and_then(|p| p.get("ConnectedNetwork")).and_then(|v| v.0.as_str()).unwrap_or("").to_string();
        let state = st.and_then(|p| prop_str(p, "State")).unwrap_or_default();
        let joining = state == "connecting";
        // on its way out: shown as gone already
        let current_net = if state == "disconnecting" { String::new() } else { current_net };
        let mut next = vec![];
        for (path, mbm) in ordered {
            let Some(p) = objects.get(&Path::from(path.as_str())).and_then(|i| i.get(NETWORK)) else { continue };
            let Some(name) = prop_str(p, "Name") else { continue };
            let kn = p.get("KnownNetwork").and_then(|v| v.0.as_str()).unwrap_or("");
            let known = !kn.is_empty() && kn != "/";
            next.push((
                path.clone(),
                WifiNet { ssid: crate::lib::sanitize::sanitize_display(&name), security: prop_str(p, "Type").unwrap_or_default(), level: sig_level(mbm as i64), known },
            ));
        }
        (current_net, joining, next)
    });
    let pending = PENDING.with(|p| p.borrow().clone());
    connected().set(if joining { String::new() } else { current_net.clone() });
    connecting().set(if joining { current_net.clone() } else { pending });
    // current first, then strongest, then by name (case-insensitive first)
    next.sort_by_cached_key(|(p, n)| (*p != current_net, Reverse(n.level), n.ssid.to_lowercase(), n.ssid.clone()));
    let ids = || shown().into_iter().map(|(p, _)| p).collect::<Vec<_>>();
    let before = ids();
    nets().set(next);
    let after = ids();
    if after != before {
        // a focused row that is still listed keeps focus; a forgotten one hands it on
        let in_list = crate::ui::window::get("menu").and_then(|w| w.focused()).is_some_and(|f| f.strip_prefix("wifi:").is_some_and(|p| after.iter().any(|i| i == p)));
        if !in_list {
            focus_menu("wifi", focus_target);
        }
    }
}

/// Powers Wi-Fi on or off (`None` toggles). Shown at once: iwd answers once the radio is there.
async fn set_power(on: Option<bool>) {
    let Some(device) = iwd::device().await else { return };
    let next = on.unwrap_or(!iwd::powered().peek());
    if next == iwd::powered().peek() {
        return;
    }
    let Some(bus) = crate::lib::dbus::system() else { return };
    iwd::powered().set(next);
    if !next {
        clear();
    }
    let refused = bus.call(crate::lib::dbus::set_prop(iwd::IWD, &device, DEVICE, "Powered", next)).await.is_err();
    // on: its networks; refused: what it still is
    if next || refused {
        iwd::refresh().await;
    }
}

/// The menu has nothing to act on: a wired link carries the traffic, or streaming hides it.
fn inert() -> bool {
    streaming().peek() || wired::online().peek()
}

/// q: Wi-Fi on or off.
pub fn toggle_power() {
    if !inert() {
        runtime::spawn(async {
            set_power(None).await;
        });
    }
}

/// r: scans (and lists every network found).
pub fn rescan() {
    if !inert() {
        runtime::spawn(scan());
    }
}

/// The id of row `i` (0-based; never the password entry; none while off or inert), for the digit keys.
pub fn nth_row(i: usize) -> Option<String> {
    if inert() || !iwd::powered().peek() {
        return None;
    }
    shown().get(i).map(|(p, _)| row_id(p))
}

/// A wired link coming online powers Wi-Fi off; it stays off once that goes.
fn on_wired() {
    if !wired::online().peek() {
        return;
    }
    // the menu shows only the wired link now
    if PASSWORD.with(|p| p.borrow_mut().take()).is_some() {
        queue_refresh();
    }
    if crate::settings::WIRED_WIFI_OFF {
        runtime::spawn(async {
            set_power(Some(false)).await;
        });
    }
}

async fn scan() {
    let scanning = iwd::scanning();
    let station = iwd::station();
    if scanning.peek() || station.is_empty() {
        return;
    }
    scanning.set(true);
    show_all().set(true);
    queue_refresh();
    if let Err(e) = iwd::call(&station, STATION, "Scan", |m| m).await
        && !e.contains("Operation already in progress")
    {
        scanning.set(false);
    }
}

/// Connects to `path`; a failure (e.g. a wrong password) is silent: the network just stays unjoined.
fn join(path: &str, passphrase: Option<Secret>) {
    PENDING.with(|p| *p.borrow_mut() = path.to_string());
    connecting().set(path.to_string());
    let path = path.to_string();
    runtime::spawn(async move {
        let _ = iwd::connect(&path, passphrase).await;
        if PENDING.with(|p| *p.borrow() == path) {
            PENDING.with(|p| p.borrow_mut().clear());
        }
        iwd::refresh().await;
    });
}

pub fn start() {
    iwd::on_change(queue_refresh);
    wired::online().subscribe(on_wired);
    // powering on starts at the first row
    iwd::powered().subscribe(|| {
        if iwd::powered().peek() {
            FOCUSED.with(FocusMemory::forget);
            focus_menu("wifi", focus_target);
        }
    });
    current().subscribe(|| {
        iwd::show_networks(current().peek() == Some("wifi"));
        if current().peek() != Some("wifi") {
            show_all().set(false);
            OPEN_ARMED.with(|a| a.borrow_mut().take());
            if PASSWORD.with(|p| p.borrow_mut().take()).is_some() {
                // refreshes skipped while it was open
                queue_refresh();
            }
        } else {
            // the list shows from the cache now; signal levels change without a signal, so
            // iwd's are re-read too and the rows update in place once they land
            queue_refresh();
            runtime::spawn(async {
                iwd::refresh().await;
            });
        }
    });
}

pub fn menu(base: &Style, focus: Option<&str>) -> Node {
    // a wired link carries the traffic: only that is shown, streaming or not
    if wired::online().peek() {
        // the tunnel still runs over it: shown below while up
        let wired = Node::icon(base.inherit(), WIRED_ICON, 48.0).align(Align::Center, Align::Center);
        let tunnel = Node::icon(base.inherit(), "vpn", 48.0).align(Align::Center, Align::Center).show(vpn::on().peek());
        return Node::vbox(base.inherit(), SPACE_L, vec![wired, tunnel]).expand(true, false);
    }
    if streaming().peek() {
        let kind = capture().peek().unwrap_or(Kind::Screen);
        return super::privacy::mark(base, kind, 48.0).align(Align::Center, Align::Center).expand(true, false);
    }
    let on = iwd::powered().peek();
    let (conn, joining) = (connected().peek(), connecting().peek());
    let pw = PASSWORD.with(|p| p.borrow().clone());
    let mut rows = vec![];
    for (i, (path, net)) in shown().into_iter().enumerate() {
        let id = row_id(&path);
        let s = aside_row(base, path == conn && path != joining, path == joining, focus == Some(id.as_str()));
        // unencrypted: anyone nearby reads the traffic, and anyone can name a network the same
        let lock = if net.security != "open" {
            Trailing::Icon("lock")
        } else if OPEN_ARMED.with(|a| a.borrow().as_deref() == Some(path.as_str())) {
            Trailing::Label("open: again to join".into())
        } else {
            Trailing::Label("open".into())
        };
        rows.push(crate::lib::digitHint::digit_hint(device_row(s, id, Some(LEVEL_ICONS[net.level]), net.ssid, lock), i));
        if let Some((p, e)) = &pw
            && *p == path
        {
            let mut entry = plain_entry(base, e, "wifi-password", "lock", focus == Some("wifi-password"));
            entry.style.margin = Sides::all(SPACE_S);
            rows.push(entry);
        }
    }
    let left = vpn::available().then(|| indicator(base, "vpn", vpn::on().peek(), false));
    device_menu(DeviceMenu { base, powered: on, power_icon: "wifi-off", scanning: iwd::scanning().peek(), focus, rows, left })
}

pub fn on_focus(id: &str) {
    FOCUSED.with(|f| f.on_focus(id));
}

fn close_password() {
    PASSWORD.with(|p| p.borrow_mut().take());
    queue_refresh();
}

/// Joins with the open entry's password; false (entry left open) if it is empty.
fn submit() -> bool {
    let Some((path, e)) = PASSWORD.with(|p| p.borrow().clone()) else { return false };
    if e.borrow().text.is_empty() {
        return false;
    }
    // wiped once the agent has handed it over
    let pw = e.borrow_mut().take_secret();
    close_password();
    join(&path, Some(pw));
    true
}

/// Enter on a focused item; returns the id to focus next, if any.
pub fn activate(id: &str) -> Option<Option<String>> {
    if inert() {
        return None;
    }
    match id {
        "wifi-password" => {
            let path = PASSWORD.with(|p| p.borrow().as_ref().map(|(p, _)| p.clone()))?;
            return Some(submit().then(|| row_id(&path)));
        }
        _ => {
            let path = id.strip_prefix("wifi:")?.to_string();
            let armed = OPEN_ARMED.with(|a| a.borrow_mut().take()).is_some_and(|a| a == path);
            if connecting().peek() == path {
                return Some(None);
            }
            let net = nets().with(|l| l.iter().find(|(p, _)| *p == path).map(|(_, n)| n.clone()))?;
            if connected().peek() == path {
                let station = iwd::station();
                if station.is_empty() {
                    return Some(None);
                }
                connected().set(String::new());
                runtime::spawn(async move {
                    let _ = iwd::call(&station, STATION, "Disconnect", |m| m).await;
                    iwd::refresh().await;
                });
            } else if net.security != "open" && net.security != "8021x" && !net.known {
                // (an unknown 802.1X network needs a provisioning file, not a passphrase)
                if PASSWORD.with(|p| p.borrow().as_ref().is_some_and(|(p, _)| *p == path)) {
                    close_password();
                    return Some(None);
                }
                let e = entry::new("");
                e.borrow_mut().password = true;
                PASSWORD.with(|p| *p.borrow_mut() = Some((path, e)));
                return Some(Some("wifi-password".into()));
            } else if net.security == "open" && !net.known && !armed {
                // a first activation only warns (the row says "open")
                OPEN_ARMED.with(|a| *a.borrow_mut() = Some(path));
                nets().notify();
            } else {
                join(&path, None);
            }
        }
    }
    Some(None)
}

/// Forgets a known network (iwd disconnects it first if connected); its row goes once iwd drops it.
fn forget(path: &str) {
    let known = iwd::with_objects(|o| {
        let p = o.get(&Path::from(path)).and_then(|i| i.get(NETWORK))?;
        p.get("KnownNetwork").and_then(|v| v.0.as_str()).filter(|k| !k.is_empty() && *k != "/").map(String::from)
    });
    if let Some(k) = known {
        runtime::spawn(async move {
            let _ = iwd::call(&k, KNOWN_NETWORK, "Forget", |m| m).await;
        });
    }
}

/// Backspace forgets a focused known network; the inline password entry gets the rest (Escape closes it).
pub fn key(id: &str, ev: &KeyEvent) -> bool {
    if inert() {
        return false;
    }
    if let Some(path) = id.strip_prefix("wifi:") {
        if ev.sym != Keysym::BackSpace || ev.ctrl || ev.alt {
            return false;
        }
        forget(path);
        return true;
    }
    if id != "wifi-password" {
        return false;
    }
    if ev.sym == Keysym::Escape {
        let path = PASSWORD.with(|p| p.borrow().as_ref().map(|(p, _)| p.clone()));
        close_password();
        if let (Some(p), Some(w)) = (path, crate::ui::window::get("menu")) {
            w.grab_focus(&row_id(&p));
        }
        return true;
    }
    let Some((_, e)) = PASSWORD.with(|p| p.borrow().clone()) else { return false };
    Entry::key(&e, ev)
}

#[cfg(test)]
mod tests {
    #[test]
    fn signal_levels() {
        assert_eq!(super::sig_level(-4000), 3);
        assert_eq!(super::sig_level(-6000), 3);
        assert_eq!(super::sig_level(-7000), 2);
        assert_eq!(super::sig_level(-7500), 2);
        assert_eq!(super::sig_level(-8000), 1);
        assert_eq!(super::sig_level(-9000), 0);
    }
}
