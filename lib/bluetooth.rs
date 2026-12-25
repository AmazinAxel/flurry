// BlueZ object model (the subset flurry uses), kept live from ObjectManager signals.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use crate::lib::dbus::{self, ManagedObjects, Message, PropMap, SignalFilter, method, prop_bool, prop_i64, prop_str, set_prop};
use crate::ui::state::global_state;

const BLUEZ: &str = "org.bluez";

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Device {
    pub path: String,
    pub adapter: String,
    pub address: String,
    pub alias: String,
    pub icon: String,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub connecting: bool,
    /// a Pair call is in flight (a second one is ignored)
    pub pairing: bool,
    /// Battery1.Percentage / 100, -1 when absent
    pub battery: f64,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Adapter {
    pub path: String,
    pub powered: bool,
    pub discovering: bool,
}

/// A pairing code shown in the device's row; `confirm` waits for Enter (accept) or rejection.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Pairing {
    pub device: String,
    /// empty for RequestAuthorization (nothing to compare: the row shows an icon instead)
    pub code: String,
    pub confirm: bool,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Bt {
    pub available: bool,
    pub pairing: Option<Pairing>,
    pub adapters: BTreeMap<String, Adapter>,
    /// insertion order
    pub devices: Vec<Device>,
}

impl Bt {
    pub fn adapter(&self) -> Option<&Adapter> {
        self.adapters.values().next()
    }
    pub fn powered(&self) -> bool {
        self.adapter().is_some_and(|a| a.powered)
    }
    pub fn discovering(&self) -> bool {
        self.adapter().is_some_and(|a| a.discovering)
    }
    /// A pairing or connect from the menu is running for this device.
    fn started(&self, device: &str) -> bool {
        self.devices.iter().any(|d| d.path == device && (d.pairing || d.connecting))
    }
}

thread_local! {
    /// (accept, reject) replies to the agent call awaiting the user's answer
    static PENDING: RefCell<Option<(Message, Message)>> = const { RefCell::new(None) };
    /// Per-device connect attempt counter: a cancelled attempt's late reply is ignored.
    static CONNECTS: RefCell<HashMap<String, u64>> = RefCell::new(HashMap::new());
}

fn next_connect(path: &str) -> u64 {
    CONNECTS.with(|c| {
        let mut c = c.borrow_mut();
        let g = c.entry(path.to_string()).or_default();
        *g += 1;
        *g
    })
}

global_state! {
    pub fn bt() -> Bt = Bt::default();
}

fn set_device(d: &mut Device, p: &PropMap) {
    if let Some(v) = prop_str(p, "Address") {
        d.address = v;
    }
    if let Some(v) = prop_str(p, "Alias") {
        d.alias = crate::lib::sanitize::sanitize_display(&v);
    }
    if let Some(v) = prop_str(p, "Icon") {
        d.icon = v;
    }
    if let Some(v) = p.get("Adapter").and_then(|v| v.0.as_str()) {
        d.adapter = v.into();
    }
    if let Some(v) = prop_bool(p, "Paired") {
        d.paired = v;
    }
    if let Some(v) = prop_bool(p, "Trusted") {
        d.trusted = v;
    }
    if let Some(v) = prop_bool(p, "Connected") {
        d.connected = v;
    }
    if let Some(v) = prop_i64(p, "Percentage") {
        d.battery = v as f64 / 100.0;
    }
}

/// Applies the keys flurry uses; the state only changes (and notifies) when one of them did
/// (discovery floods RSSI updates).
fn apply(path: &str, iface: &str, p: &PropMap) {
    match iface {
        "org.bluez.Adapter1" => {
            let cur = bt().with(|b| b.adapters.get(path).cloned());
            let mut a = cur.clone().unwrap_or_else(|| Adapter { path: path.into(), ..Default::default() });
            a.powered = prop_bool(p, "Powered").unwrap_or(a.powered);
            a.discovering = prop_bool(p, "Discovering").unwrap_or(a.discovering);
            if cur.as_ref() != Some(&a) {
                bt().update(|b| {
                    b.adapters.insert(path.into(), a);
                    true
                });
            }
        }
        "org.bluez.Device1" | "org.bluez.Battery1" => {
            // discovery floods RSSI-only changes: no device clone for those
            const KEYS: [&str; 8] = ["Address", "Alias", "Icon", "Adapter", "Paired", "Trusted", "Connected", "Percentage"];
            if !KEYS.iter().any(|k| p.contains_key(*k)) && bt().with(|b| b.devices.iter().any(|d| d.path == path)) {
                return;
            }
            let cur = bt().with(|b| b.devices.iter().find(|d| d.path == path).cloned());
            let mut d = match &cur {
                Some(d) => d.clone(),
                None if iface == "org.bluez.Device1" => Device { path: path.into(), battery: -1.0, ..Default::default() },
                None => return,
            };
            set_device(&mut d, p);
            if cur.as_ref() == Some(&d) {
                return;
            }
            // paired: the code (or an unanswered confirmation) has nothing left to do
            let now_paired = d.paired && !cur.as_ref().is_some_and(|c| c.paired);
            let clear = now_paired && bt().with(|b| b.pairing.as_ref().is_some_and(|x| x.device == path));
            if clear {
                PENDING.with(|p| p.borrow_mut().take());
            }
            bt().update(|b| {
                match b.devices.iter_mut().find(|x| x.path == path) {
                    Some(slot) => *slot = d,
                    None => b.devices.push(d),
                }
                if clear {
                    b.pairing = None;
                }
                true
            });
        }
        _ => {}
    }
}

/// Device1 before Battery1 so the battery lands on an existing device.
fn apply_all(path: &str, ifaces: &HashMap<String, PropMap>) {
    for want in ["org.bluez.Adapter1", "org.bluez.Device1", "org.bluez.Battery1"] {
        if let Some(p) = ifaces.get(want) {
            apply(path, want, p);
        }
    }
}

fn removed(path: &str, ifaces: &[String]) {
    bt().update(|b| {
        let mut changed = false;
        if ifaces.iter().any(|i| i == "org.bluez.Adapter1") {
            changed |= b.adapters.remove(path).is_some();
        }
        if ifaces.iter().any(|i| i == "org.bluez.Device1") {
            let n = b.devices.len();
            b.devices.retain(|d| d.path != path);
            changed |= b.devices.len() != n;
        }
        if ifaces.iter().any(|i| i == "org.bluez.Battery1")
            && let Some(d) = b.devices.iter_mut().find(|d| d.path == path)
        {
            changed |= std::mem::replace(&mut d.battery, -1.0) != -1.0;
        }
        changed
    });
}

/// Watches org.bluez; the menu only exists once bluez appears.
pub fn start() {
    let Some(bus) = dbus::system() else { return };
    bus.subscribe(
        SignalFilter {
            sender: Some(BLUEZ.into()),
            interface: Some("org.freedesktop.DBus.ObjectManager".into()),
            member: Some("InterfacesAdded".into()),
            ..Default::default()
        },
        |m| {
            if let Ok((path, ifaces)) = m.read2::<dbus::Path<'static>, HashMap<String, PropMap>>() {
                apply_all(&path, &ifaces);
            }
        },
    );
    bus.subscribe(
        SignalFilter {
            sender: Some(BLUEZ.into()),
            interface: Some("org.freedesktop.DBus.ObjectManager".into()),
            member: Some("InterfacesRemoved".into()),
            ..Default::default()
        },
        |m| {
            if let Ok((path, ifaces)) = m.read2::<dbus::Path<'static>, Vec<String>>() {
                removed(&path, &ifaces);
            }
        },
    );
    bus.subscribe(SignalFilter::properties_changed(Some(BLUEZ)), |m| {
        if let (Some(path), Ok((iface, props))) = (m.path(), m.read2::<&str, PropMap>()) {
            apply(&path, iface, &props);
        }
    });
    export_agent(&bus);
    let b2 = bus.clone();
    bus.watch_name(
        BLUEZ,
        move || {
            register_agent(&b2);
            let msg = method(BLUEZ, "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects");
            b2.call_cb(msg, |r| {
                let Some(objs) = r.ok().and_then(|m| m.read1::<ManagedObjects>().ok()) else { return };
                let mut paths: Vec<_> = objs.into_iter().collect();
                paths.sort_by(|a, b| a.0.cmp(&b.0));
                for (path, ifaces) in paths {
                    apply_all(&path, &ifaces);
                }
                bt().update(|b| !std::mem::replace(&mut b.available, true));
            });
        },
        || {
            PENDING.with(|p| p.borrow_mut().take());
            bt().set(Bt::default());
        },
    );
}

fn call(path: &str, iface: &str, member: &str, done: impl FnOnce(bool) + 'static) {
    call_timeout(path, iface, member, dbus::REPLY_TIMEOUT_MS, done);
}

fn call_timeout(path: &str, iface: &str, member: &str, ms: u64, done: impl FnOnce(bool) + 'static) {
    let Some(bus) = dbus::system() else { return done(false) };
    bus.call_cb_timeout(method(BLUEZ, path, iface, member), ms, move |r| done(r.is_ok()));
}

fn set_flag(path: &str, f: impl FnOnce(&mut Device)) {
    bt().update(|b| {
        b.devices.iter_mut().find(|d| d.path == path).is_some_and(|d| {
            let old = d.clone();
            f(d);
            *d != old
        })
    });
}

fn set_adapter(path: &str, f: impl FnOnce(&mut Adapter)) {
    bt().update(|b| {
        b.adapters.get_mut(path).is_some_and(|a| {
            let old = a.clone();
            f(a);
            *a != old
        })
    });
}

pub fn connect(path: &str, done: impl FnOnce(bool) + 'static) {
    let attempt = next_connect(path);
    set_flag(path, |d| d.connecting = true);
    let p = path.to_string();
    call(path, "org.bluez.Device1", "Connect", move |ok| {
        if CONNECTS.with(|c| c.borrow().get(&p) != Some(&attempt)) {
            return;
        }
        set_flag(&p, |d| d.connecting = false);
        done(ok);
    });
}

/// Also aborts a connect in flight (bluez fails it), so the device can retry at once. Shown at once:
/// bluez takes up to seconds over it, and puts it back if it refuses.
pub fn disconnect(path: &str) {
    next_connect(path);
    let was = bt().with(|b| b.devices.iter().any(|d| d.path == path && d.connected));
    set_flag(path, |d| (d.connecting, d.connected) = (false, false));
    let Some(bus) = dbus::system() else { return };
    let p = path.to_string();
    bus.call_cb(method(BLUEZ, path, "org.bluez.Device1", "Disconnect"), move |r| {
        if r.is_err_and(|e| !e.contains("NotConnected")) {
            set_flag(&p, |d| d.connected = was);
        }
    });
}

const PAIR_TIMEOUT_MS: u64 = 120_000;

/// `done` gets whether pairing succeeded; the code shown for it goes either way. Ignored (no `done`)
/// while a Pair call for the device is in flight (bluez refuses a second one anyway).
pub fn pair(path: &str, done: impl FnOnce(bool) + 'static) {
    if bt().with(|b| b.devices.iter().any(|d| d.path == path && d.pairing)) {
        return;
    }
    set_flag(path, |d| d.pairing = true);
    let p = path.to_string();
    // past the usual reply timeout: bluez answers once the user confirms the code
    call_timeout(path, "org.bluez.Device1", "Pair", PAIR_TIMEOUT_MS, move |ok| {
        set_flag(&p, |d| d.pairing = false);
        if bt().with(|b| b.pairing.as_ref().is_some_and(|x| x.device == p)) {
            cancel_pairing();
        }
        done(ok);
    });
}

/// A call whose reply doesn't matter.
fn call_msg(msg: Message) {
    if let Some(bus) = dbus::system() {
        bus.call_cb(msg, |_| {});
    }
}

pub fn trust(path: &str) {
    call_msg(set_prop(BLUEZ, path, "org.bluez.Device1", "Trusted", true));
}

pub fn remove(adapter: &str, device: &str) {
    call_msg(method(BLUEZ, adapter, "org.bluez.Adapter1", "RemoveDevice").append1(dbus::Path::from(device.to_string())));
}

pub fn set_discovery(on: bool) {
    let Some(a) = bt().with(|b| b.adapter().map(|a| a.path.clone())) else { return };
    set_adapter(&a, |x| x.discovering = on);
    let path = a.clone();
    call(&a, "org.bluez.Adapter1", if on { "StartDiscovery" } else { "StopDiscovery" }, move |ok| {
        if !ok {
            set_adapter(&path, |x| x.discovering = !on);
        }
    });
}

pub fn toggle_power() {
    let Some((path, on)) = bt().with(|b| b.adapter().map(|a| (a.path.clone(), a.powered))) else { return };
    let Some(bus) = dbus::system() else { return };
    // the radio takes a while: its target shows now, the old state again if bluez refuses (rfkill)
    set_adapter(&path, |a| a.powered = !on);
    bus.call_cb(set_prop(BLUEZ, &path, "org.bluez.Adapter1", "Powered", !on), move |r| {
        if r.is_err() {
            set_adapter(&path, |a| a.powered = on);
        }
    });
}

// Pairing agent (KeyboardDisplay): codes show in the device's row, so both sides can be compared
// (MITM protection); confirmations wait for Enter in the menu. A device pairing by itself only gets
// those: codes that need no answer here are for what the menu started.

const AGENT: &str = "org.bluez.Agent1";
const AGENT_PATH: &str = "/org/flurry/BluezAgent";

thread_local! {
    /// when the current request was shown: an accept within 500 ms is ignored (a stray Enter)
    static SHOWN: std::cell::Cell<std::time::Instant> = std::cell::Cell::new(std::time::Instant::now());
}

fn show(device: &str, code: String, confirm: bool) {
    SHOWN.with(|s| s.set(std::time::Instant::now()));
    let p = Pairing { device: device.into(), code, confirm };
    bt().update(|b| b.pairing.replace(p) != b.pairing);
}

fn rejected(m: &Message) -> Message {
    Message::error(m, &"org.bluez.Error.Rejected".into(), c"rejected")
}

/// Answers the waiting confirmation, if any; the code stays until pairing ends.
pub fn answer(accept: bool) {
    if accept && SHOWN.with(|s| s.get().elapsed() < std::time::Duration::from_millis(500)) {
        return;
    }
    let Some((yes, no)) = PENDING.with(|p| p.borrow_mut().take()) else { return };
    if let Some(bus) = dbus::system() {
        bus.send(if accept { yes } else { no });
    }
    bt().update(|b| b.pairing.as_mut().is_some_and(|p| std::mem::replace(&mut p.confirm, false)));
}

/// Rejects a waiting confirmation and hides the code.
pub fn cancel_pairing() {
    answer(false);
    bt().update(|b| b.pairing.take().is_some());
}

fn defer(m: &Message, device: &str, code: String) -> Option<Message> {
    answer(false);
    // replies built now: they need the call's serial; set before showing, which may already reject
    PENDING.with(|p| *p.borrow_mut() = Some((m.method_return(), rejected(m))));
    show(device, code, true);
    dbus::deferred()
}

/// Whether the menu asked for this call's device, where the agent answers without the user.
fn expected(member: &str, m: &Message) -> bool {
    !matches!(member, "RequestPinCode" | "DisplayPinCode" | "DisplayPasskey") || m.read1::<dbus::Path>().is_ok_and(|dev| bt().with(|b| b.started(&dev)))
}

fn export_agent(bus: &Rc<dbus::Bus>) {
    // only bluez may drive the agent
    let guard = |bus: &std::rc::Weak<dbus::Bus>, m: &Message| -> bool {
        bus.upgrade().and_then(|b| b.owner_of(BLUEZ)).is_some_and(|o| m.sender().as_deref() == Some(o.as_str())) && m.path().as_deref() == Some(AGENT_PATH)
    };
    let cancel: fn(&Message) -> Option<Message> = |m| {
        cancel_pairing();
        Some(m.method_return())
    };
    let handlers: [(&str, fn(&Message) -> Option<Message>); 9] = [
        ("Release", cancel),
        ("Cancel", cancel),
        ("RequestPinCode", |m| {
            let dev: dbus::Path = m.read1().ok()?;
            let Some(code) = crate::lib::random::below(1_000_000) else { return Some(rejected(m)) };
            let code = format!("{code:06}");
            show(&dev, code.clone(), false);
            Some(m.method_return().append1(code))
        }),
        ("DisplayPinCode", |m| {
            let (dev, code): (dbus::Path, &str) = m.read2().ok()?;
            show(&dev, code.into(), false);
            Some(m.method_return())
        }),
        // the remote shows a passkey to type here: there's no field for it
        ("RequestPasskey", |m| Some(rejected(m))),
        ("DisplayPasskey", |m| {
            let (dev, key): (dbus::Path, u32) = m.read2().ok()?;
            show(&dev, format!("{key:06}"), false);
            Some(m.method_return())
        }),
        ("RequestConfirmation", |m| {
            let (dev, key): (dbus::Path, u32) = m.read2().ok()?;
            defer(m, &dev, format!("{key:06}"))
        }),
        ("RequestAuthorization", |m| {
            let dev: dbus::Path = m.read1().ok()?;
            defer(m, &dev, String::new())
        }),
        ("AuthorizeService", |m| {
            let dev: dbus::Path = m.read1().ok()?;
            let ok = bt().with(|b| b.devices.iter().any(|d| d.path == *dev && d.paired && d.trusted));
            Some(if ok { m.method_return() } else { rejected(m) })
        }),
    ];
    for (member, h) in handlers {
        let weak = Rc::downgrade(bus);
        bus.export(AGENT, member, move |m| if guard(&weak, m) && expected(member, m) { h(m) } else { Some(rejected(m)) });
    }
}

fn register_agent(bus: &dbus::Bus) {
    let path = dbus::Path::from(AGENT_PATH);
    let manager = |member| method(BLUEZ, "/org/bluez", "org.bluez.AgentManager1", member);
    bus.call_cb(manager("RegisterAgent").append2(path.clone(), "KeyboardDisplay"), |_| {});
    bus.call_cb(manager("RequestDefaultAgent").append1(path), |_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_only_for_pairings_from_the_menu() {
        let ask = |member: &str, dev: &str| expected(member, &method(BLUEZ, AGENT_PATH, AGENT, member).append1(dbus::Path::from(dev.to_string())));
        let device = |path: &str| Device { path: path.into(), ..Default::default() };
        bt().set(Bt { devices: vec![device("/a"), Device { pairing: true, ..device("/b") }, Device { connecting: true, ..device("/c") }], ..Default::default() });
        for member in ["RequestPinCode", "DisplayPinCode", "DisplayPasskey"] {
            assert_eq!(["/a", "/b", "/c", "/d"].map(|d| ask(member, d)), [false, true, true, false], "{member}");
            assert!(!expected(member, &method(BLUEZ, AGENT_PATH, AGENT, member)));
        }
        // the user answers these, whoever asks
        assert!(ask("RequestConfirmation", "/a") && ask("RequestAuthorization", "/d") && ask("Cancel", "/a"));
        bt().set(Bt::default());
    }
}
