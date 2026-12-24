// iwd over DBus: the station's live state shared by the Wi-Fi menu and the status icon, and a
// passphrase agent so secrets never go through argv. The object tree and the ordered network list
// stay cached, so the menu builds from them without a call; scan results are only re-read while
// the networks are shown.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use crate::lib::dbus::{self, ManagedObjects, Message, PropMap, SignalFilter, method, prop_bool, prop_str};
use crate::ui::entry::Secret;
use crate::ui::runtime;
use crate::ui::state::global_state;

pub const IWD: &str = "net.connman.iwd";
pub const DEVICE: &str = "net.connman.iwd.Device";
pub const STATION: &str = "net.connman.iwd.Station";
pub const NETWORK: &str = "net.connman.iwd.Network";
pub const KNOWN_NETWORK: &str = "net.connman.iwd.KnownNetwork";
const AGENT: &str = "net.connman.iwd.Agent";
const AGENT_PATH: &str = "/org/flurry/IwdAgent";

thread_local! {
    /// first object with a Station interface (its Device shares the path); "" when none
    static STATION_PATH: RefCell<String> = const { RefCell::new(String::new()) };
    static GEN: Cell<u32> = const { Cell::new(0) };
    /// last GetManagedObjects, kept current by PropertiesChanged; empty without iwd
    static OBJECTS: RefCell<ManagedObjects> = RefCell::default();
    /// the station's GetOrderedNetworks: (network path, signal in 100*dBm), best first; empty
    /// without a powered station
    static ORDERED: RefCell<Vec<(String, i16)>> = const { RefCell::new(Vec::new()) };
    /// the network list is on screen: finished scans re-read it
    static SHOWN: Cell<bool> = const { Cell::new(false) };
    /// (network path, passphrase) handed to the agent for the Connect in flight; our copy is wiped,
    /// libdbus's marshalled reply is not (it frees without clearing)
    static SECRET: RefCell<Option<(String, Secret)>> = const { RefCell::new(None) };
}

pub fn station() -> String {
    STATION_PATH.with(|s| s.borrow().clone())
}
global_state! {
    /// Device.Powered of the station's device (false until iwd answers).
    pub fn powered() -> bool = false;
    /// Station.State ("connected", "connecting", ...), "" without a station.
    pub fn state() -> String = String::new();
    pub fn scanning() -> bool = false;
    fn changed_state() -> () = ();
}

/// The cached object tree.
pub fn with_objects<R>(f: impl FnOnce(&ManagedObjects) -> R) -> R {
    OBJECTS.with(|o| f(&o.borrow()))
}
/// The cached ordered networks: (network path, signal in 100*dBm), best first.
pub fn ordered() -> Vec<(String, i16)> {
    ORDERED.with(|o| o.borrow().clone())
}

/// `f` runs after any iwd change (signals, a refresh landing, iwd appearing or vanishing); the
/// caches are current by then.
pub fn on_change(f: impl Fn() + 'static) {
    changed_state().subscribe(f);
}

fn changed() {
    changed_state().notify();
}

/// Whether the network list is on screen; finished scans re-read it only then.
pub fn show_networks(on: bool) {
    SHOWN.with(|s| s.set(on));
}

pub async fn call(path: &str, iface: &str, member: &str, build: impl FnOnce(Message) -> Message) -> Result<Message, String> {
    let bus = dbus::system().ok_or("no system bus")?;
    bus.call(build(method(IWD, path, iface, member))).await
}

fn clear() {
    OBJECTS.with(|o| o.borrow_mut().clear());
    ORDERED.with(|o| o.borrow_mut().clear());
    apply_objects(&ManagedObjects::new());
}

/// Re-reads the object tree, the station's state and its ordered networks into the caches, then
/// runs the on_change listeners; false if it failed or a newer read started (that one notifies).
pub async fn refresh() -> bool {
    let generation = GEN.with(|g| {
        g.set(g.get() + 1);
        g.get()
    });
    let current = || generation == GEN.with(Cell::get);
    let Some(objects) = call("/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", |m| m).await.ok().and_then(|m| m.read1::<ManagedObjects>().ok()) else {
        return false;
    };
    if !current() {
        return false;
    }
    apply_objects(&objects);
    // stored now: PropertiesChanged while the list is read merges into this tree
    OBJECTS.with(|o| *o.borrow_mut() = objects);
    let station = station();
    let ordered = if powered().peek() && !station.is_empty() {
        let Ok(reply) = call(&station, STATION, "GetOrderedNetworks", |m| m).await else { return false };
        let Ok(list) = reply.read1::<Vec<(dbus::Path<'static>, i16)>>() else { return false };
        if !current() {
            return false;
        }
        list.into_iter().map(|(p, s)| (p.to_string(), s)).collect()
    } else {
        vec![]
    };
    ORDERED.with(|o| *o.borrow_mut() = ordered);
    changed();
    true
}

/// Station path, power, state and scanning from a fresh tree.
fn apply_objects(objects: &ManagedObjects) {
    let mut stations: Vec<_> = objects.iter().filter(|(_, i)| i.contains_key(STATION)).collect();
    stations.sort_by(|a, b| a.0.cmp(b.0));
    match stations.first() {
        Some((path, ifaces)) => {
            STATION_PATH.with(|s| *s.borrow_mut() = path.to_string());
            powered().set(ifaces.get(DEVICE).and_then(|p| prop_bool(p, "Powered")).unwrap_or(false));
            let st = &ifaces[STATION];
            state().set(prop_str(st, "State").unwrap_or_default());
            scanning().set(prop_bool(st, "Scanning").unwrap_or(false));
        }
        None => {
            // a powered-off device has no Station interface
            let dev = objects.iter().filter(|(_, i)| i.contains_key(DEVICE)).min_by(|a, b| a.0.cmp(b.0));
            STATION_PATH.with(|s| s.borrow_mut().clear());
            state().set(String::new());
            scanning().set(false);
            powered().set(dev.and_then(|(_, i)| prop_bool(&i[DEVICE], "Powered")).unwrap_or(false));
        }
    }
}

/// Device path for power toggling: the station's, else the first device. Read only when none is
/// cached (iwd hasn't answered yet).
pub async fn device() -> Option<String> {
    let cached = || {
        let s = station();
        if s.is_empty() { with_objects(|o| o.iter().filter(|(_, i)| i.contains_key(DEVICE)).map(|(p, _)| p.to_string()).min()) } else { Some(s) }
    };
    if let Some(d) = cached() {
        return Some(d);
    }
    if refresh().await { cached() } else { None }
}

fn queue_refresh() {
    runtime::idle_once(|| {
        runtime::spawn(async {
            refresh().await;
        });
    });
}

/// `gone`: properties without a value now (ConnectedNetwork after a disconnect).
fn on_properties(path: &str, iface: &str, p: PropMap, gone: &[&str]) {
    if ![STATION, DEVICE, NETWORK].contains(&iface) {
        // e.g. per-BSS objects, updated all through a scan
        return;
    }
    if STATION_PATH.with(|s| *s.borrow() == path) {
        if iface == STATION {
            if let Some(v) = prop_str(&p, "State") {
                state().set(v);
            }
            if let Some(v) = prop_bool(&p, "Scanning") {
                scanning().set(v);
                // a finished scan reorders the networks and updates their signal
                if !v && SHOWN.with(Cell::get) {
                    queue_refresh();
                }
            }
        } else if iface == DEVICE
            && let Some(v) = prop_bool(&p, "Powered")
        {
            powered().set(v);
        }
    } else if iface == DEVICE && prop_bool(&p, "Powered").is_some() {
        // a device without a station powering on
        queue_refresh();
    }
    OBJECTS.with(|o| {
        if let Some(props) = o.borrow_mut().get_mut(&dbus::Path::from(path.to_string())).and_then(|i| i.get_mut(iface)) {
            props.extend(p);
            props.retain(|k, _| !gone.contains(&k.as_str()));
        }
    });
    changed();
}

/// Only these objects appearing or going change what the menu or the icon show.
fn relevant(ifaces: &[String]) -> bool {
    ifaces.iter().any(|i| [STATION, DEVICE, NETWORK, KNOWN_NETWORK].contains(&i.as_str()))
}

fn from_iwd(bus: &dbus::Bus, m: &Message) -> bool {
    bus.owner_of(IWD).is_some_and(|o| m.sender().as_deref() == Some(o.as_str()))
}

fn take_secret() {
    SECRET.with(|s| s.borrow_mut().take());
}

fn export_agent(bus: &Rc<dbus::Bus>) {
    let canceled = |m: &Message| Some(Message::error(m, &"net.connman.iwd.Agent.Error.Canceled".into(), c"canceled"));
    let b = Rc::downgrade(bus);
    bus.export(AGENT, "RequestPassphrase", move |m| {
        let b = b.upgrade()?;
        if !from_iwd(&b, m) || m.path().as_deref() != Some(AGENT_PATH) {
            return canceled(m);
        }
        let net: dbus::Path = m.read1().ok()?;
        let secret = SECRET.with(|s| s.borrow_mut().take_if(|(p, _)| p.as_str() == &*net));
        match secret {
            Some((_, pw)) => Some(m.method_return().append1(pw.as_str())),
            None => canceled(m),
        }
    });
    for member in ["Release", "Cancel"] {
        let b = Rc::downgrade(bus);
        bus.export(AGENT, member, move |m| {
            let b = b.upgrade()?;
            if !from_iwd(&b, m) {
                return canceled(m);
            }
            take_secret();
            Some(m.method_return())
        });
    }
}

fn register_agent(bus: &dbus::Bus) {
    let msg = method(IWD, "/net/connman/iwd", "net.connman.iwd.AgentManager", "RegisterAgent").append1(dbus::Path::from(AGENT_PATH));
    bus.call_cb(msg, |_| {});
}

/// Network.Connect; a `passphrase` answers the agent's request for this network, then is wiped.
/// Err is iwd's error (e.g. a wrong passphrase); None when the attempt was cut short on purpose
/// (another connect or a disconnect aborted it).
pub async fn connect(network: &str, passphrase: Option<Secret>) -> Result<(), Option<String>> {
    take_secret();
    if let Some(pw) = passphrase {
        SECRET.with(|s| *s.borrow_mut() = Some((network.to_string(), pw)));
    }
    let res = call(network, NETWORK, "Connect", |m| m).await;
    // a newer join's secret stays for its own request
    SECRET.with(|s| s.borrow_mut().take_if(|(p, _)| p.as_str() == network));
    match res {
        Ok(_) => Ok(()),
        Err(e) if e.starts_with("net.connman.iwd.Aborted") => Err(None),
        Err(e) => Err(Some(e)),
    }
}

/// Called once at launch; keeps the station state live across iwd restarts.
pub fn start() {
    let Some(bus) = dbus::system() else { return };
    bus.subscribe(SignalFilter::properties_changed(Some(IWD)), |m| {
        if let (Some(path), Ok((iface, changed, gone))) = (m.path(), m.read3::<&str, PropMap, Vec<&str>>()) {
            on_properties(&path, iface, changed, &gone);
        }
    });
    bus.subscribe(SignalFilter { sender: Some(IWD.into()), interface: Some("org.freedesktop.DBus.ObjectManager".into()), ..Default::default() }, |m| {
        let added = m.read2::<dbus::Path, HashMap<String, PropMap>>().ok().map(|(_, i)| i.into_keys().collect::<Vec<_>>());
        let ifaces = added.or_else(|| m.read2::<dbus::Path, Vec<String>>().ok().map(|(_, i)| i)).unwrap_or_default();
        if relevant(&ifaces) {
            queue_refresh();
        }
    });
    export_agent(&bus);
    let b = Rc::downgrade(&bus);
    bus.watch_name(
        IWD,
        move || {
            if let Some(b) = b.upgrade() {
                register_agent(&b);
            }
            queue_refresh();
        },
        || {
            GEN.with(|g| g.set(g.get() + 1));
            take_secret();
            clear();
            changed();
        },
    );
}
