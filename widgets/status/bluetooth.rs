// Bluetooth device menu.

use std::cell::Cell;

use xkbcommon::xkb::Keysym;

use crate::lib::bluetooth::{self as bt, Device, bt as bt_state};
use crate::lib::deviceMenu::{DeviceMenu, FocusMemory, Trailing, aside_row, device_menu, device_row};
use crate::lib::json;
use crate::lib::menuState::{building, current, focus_menu};
use crate::ui::node::{Node, Style};
use crate::ui::runtime::{self, Timer};
use crate::ui::state::global_state;
use crate::ui::wayland::KeyEvent;
use crate::widgets::status::quicksettings::sound::{stop_pending, switch_to_bluetooth_sink};

/// A scan started from the menu stops after this long.
const SCAN_MS: u64 = 60_000;

thread_local! {
    static SCAN_TIMER: Cell<Option<Timer>> = const { Cell::new(None) };
    static FOCUSED: FocusMemory = const { FocusMemory::new("bt:") };
    static SAVES: std::rc::Rc<runtime::Queue> = std::rc::Rc::default();
}

fn order_path() -> String {
    format!("{}/flurry/bluetooth-order.json", crate::lib::xdg::state_dir())
}

fn load_order() -> Vec<String> {
    std::fs::read_to_string(order_path())
        .ok()
        .and_then(|t| json::parse(&t))
        .map(|j| j.arr().iter().filter_map(|v| v.str().map(String::from)).collect())
        .unwrap_or_default()
}

fn save_order(addresses: &[String]) {
    let prev = order().peek();
    let next: Vec<String> = addresses.iter().cloned().chain(prev.into_iter().filter(|a| !addresses.contains(a))).collect();
    order().set(next);
    // written (and synced) off the loop, one at a time: each the order by then
    runtime::spawn(async {
        let saves = SAVES.with(Clone::clone);
        let _turn = saves.lock().await;
        let text = format!("[{}]", order().peek().iter().map(|a| json::quote(a)).collect::<Vec<_>>().join(","));
        runtime::blocking(move || {
            let path = order_path();
            if let Some(dir) = std::path::Path::new(&path).parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = crate::lib::xdg::write_atomic(&path, text.as_bytes(), 0o600);
        })
        .await;
    });
}

global_state! {
    pub fn order() -> Vec<String> = load_order();
    pub fn sticky() -> Vec<String> = vec![];
}

fn name_substitute(n: &str) -> String {
    crate::settings::BLUETOOTH_NAMES.iter().find(|(k, _)| *k == n).map_or_else(|| n.to_string(), |(_, v)| v.to_string())
}

fn is_known(d: &Device) -> bool {
    d.paired || d.trusted
}

fn has_name(d: &Device) -> bool {
    !d.alias.is_empty() && d.alias.replace('-', ":") != d.address
}

/// Named devices that are known, connected, found by a scan or just used; and any device
/// asking to pair, so its request can be answered.
fn listed(d: &Device) -> bool {
    let (discovering, asking) = bt_state().with(|b| (b.discovering(), b.pairing.as_ref().is_some_and(|p| p.device == d.path)));
    asking || has_name(d) && (is_known(d) || d.connected || discovering || sticky().with(|s| s.contains(&d.address)))
}

/// Known devices in the saved order first, then the rest in discovery order.
fn visible_devices() -> Vec<Device> {
    if building() != Some("bluetooth") {
        return vec![];
    }
    let ord = order().peek();
    let rank = |d: &Device| if is_known(d) { ord.iter().position(|a| *a == d.address).unwrap_or(ord.len()) } else { usize::MAX };
    let mut list = bt_state().with(|b| b.devices.clone());
    list.sort_by_key(rank);
    list
}

/// Rows the menu opens with.
pub fn row_count() -> usize {
    bt_state().with(|b| if b.powered() { b.devices.iter().filter(|d| listed(d)).count() } else { 0 })
}

fn first_listed() -> Option<Device> {
    visible_devices().into_iter().find(listed)
}

fn focus_device() -> Option<Device> {
    let f = FOCUSED.with(FocusMemory::last);
    f.and_then(|p| bt_state().with(|b| b.devices.iter().find(|d| d.path == p).cloned())).filter(listed).or_else(first_listed)
}

fn row_id(d: &Device) -> String {
    FOCUSED.with(|f| f.row_id(&d.path))
}

fn known_devices() -> Vec<Device> {
    visible_devices().into_iter().filter(|d| is_known(d) && listed(d)).collect()
}

fn move_device(d: &Device, delta: i64) -> bool {
    let mut list = known_devices();
    let Some(i) = list.iter().position(|x| x.path == d.path) else { return false };
    let j = i as i64 + delta;
    if j < 0 || j >= list.len() as i64 {
        return false;
    }
    list.swap(i, j as usize);
    save_order(&list.iter().map(|d| d.address.clone()).collect::<Vec<_>>());
    true
}

pub fn focus_target() -> Option<String> {
    if !bt_state().with(|b| b.powered()) {
        return None;
    }
    focus_device().map(|d| row_id(&d))
}

/// A confirmation nobody can answer (menu closed) is rejected.
fn reject_unseen() {
    if current().peek() != Some("bluetooth") && bt_state().with(|b| b.pairing.as_ref().is_some_and(|p| p.confirm)) {
        bt::answer(false);
    }
}

pub fn start() {
    current().subscribe(|| {
        if current().peek() == Some("bluetooth") {
            return;
        }
        reject_unseen();
        if bt_state().with(|b| b.discovering()) {
            bt::set_discovery(false);
        }
        if !sticky().with(Vec::is_empty) {
            sticky().set(vec![]);
        }
    });
    bt_state().subscribe(reject_unseen);
    // power and connected/connecting changes move focus back onto the focused device
    let links = bt_state().map(|b| (b.powered(), b.devices.iter().map(|d| (d.path.clone(), d.connected, d.connecting)).collect::<Vec<_>>()));
    // powering on starts at the first row
    let was_on = Cell::new(bt_state().with(|b| b.powered()));
    links.subscribe(move || {
        let on = bt_state().with(|b| b.powered());
        if !was_on.replace(on) && on {
            FOCUSED.with(FocusMemory::forget);
        }
        focus_menu("bluetooth", focus_target);
    });
}

fn icon(d: &Device) -> &'static str {
    // BlueZ's freedesktop icon names
    match d.icon.as_str() {
        "audio-headphones" | "audio-headset" => "headphones",
        "audio-card" => "speaker",
        "input-keyboard" => "keyboard",
        "input-mouse" => "mouse",
        "phone" => "phone",
        _ => "bluetooth",
    }
}

pub fn menu(base: &Style, focus: Option<&str>) -> Node {
    let b = bt_state().peek();
    let rows: Vec<Node> = visible_devices()
        .iter()
        .filter(|d| listed(d))
        .enumerate()
        .map(|(i, d)| {
            let id = row_id(d);
            let s = aside_row(base, d.connected && !d.connecting, d.connecting, focus == Some(id.as_str()));
            // a pairing code takes the battery's place (an authorization has no code: nothing);
            // gone once the device is paired, unless it still waits for an answer
            let pairing = b.pairing.as_ref().filter(|p| p.device == d.path && (!d.paired || p.confirm));
            let trailing = match pairing {
                Some(p) if !p.code.is_empty() => Trailing::Label(p.code.clone()),
                _ if d.connected && d.battery >= 0.0 => Trailing::Label(format!("{}%", (d.battery * 100.0).round() as i64)),
                _ => Trailing::None,
            };
            crate::lib::digitHint::digit_hint(device_row(s, id, Some(icon(d)), name_substitute(&d.alias), trailing), i)
        })
        .collect();
    device_menu(DeviceMenu { base, powered: b.powered(), power_icon: "bluetooth", scanning: b.discovering(), focus, rows, left: None })
}

fn device_by_id(id: &str) -> Option<Device> {
    let path = FOCUSED.with(|f| f.key(id).map(String::from))?;
    bt_state().with(|b| b.devices.iter().find(|d| d.path == path).cloned())
}

pub fn on_focus(id: &str) {
    FOCUSED.with(|f| f.on_focus(id));
}

/// The device whose pairing waits for Enter.
fn confirming(d: &Device) -> bool {
    bt_state().with(|b| b.pairing.as_ref().is_some_and(|p| p.confirm && p.device == d.path))
}

fn connect_and_switch(d: Device) {
    let addr = d.address.clone();
    // only audio devices get a sink to wait for
    let audio = d.icon.starts_with("audio-");
    bt::connect(&d.path, move |ok| {
        if ok && audio {
            switch_to_bluetooth_sink(&addr);
        }
    });
}

/// q: power on or off.
pub fn toggle_power() {
    bt::toggle_power();
}

/// r: stops a running scan, else scans for SCAN_MS.
pub fn scan() {
    if bt_state().with(|b| b.adapter().is_none()) {
        return;
    }
    let old = SCAN_TIMER.with(|t| t.take());
    if let Some(old) = old {
        old.cancel();
    }
    if bt_state().with(|b| b.discovering()) {
        bt::set_discovery(false);
        return;
    }
    bt::set_discovery(true);
    let timer = runtime::timeout(SCAN_MS, || {
        SCAN_TIMER.with(|t| t.set(None));
        if bt_state().with(|b| b.discovering()) {
            bt::set_discovery(false);
        }
    });
    SCAN_TIMER.with(|t| t.set(Some(timer)));
}

/// The id of row `i` (0-based; none while powered off), for the digit keys.
pub fn nth_row(i: usize) -> Option<String> {
    if !bt_state().with(|b| b.powered()) {
        return None;
    }
    visible_devices().iter().filter(|d| listed(d)).nth(i).map(row_id)
}

/// Enter (or its digit) on a device row.
pub fn activate(id: &str) -> bool {
    let Some(d) = device_by_id(id) else { return false };
    if confirming(&d) {
        bt::answer(true);
        return true;
    }
    if d.pairing {
        return true;
    }
    if d.connected || d.connecting {
        bt::disconnect(&d.path);
        stop_pending();
        return true;
    }
    sticky().update(|s| {
        let new = !s.contains(&d.address);
        if new {
            s.push(d.address.clone());
        }
        new
    });
    if bt_state().with(|b| b.discovering()) {
        bt::set_discovery(false);
    }
    if d.paired {
        bt::trust(&d.path);
        connect_and_switch(d);
        return true;
    }
    let path = d.path.clone();
    bt::pair(&path, move |ok| {
        if !ok {
            return sticky().update(|s| {
                let n = s.len();
                s.retain(|a| *a != d.address);
                s.len() != n
            });
        }
        bt::trust(&d.path);
        save_order(&known_devices().iter().map(|d| d.address.clone()).collect::<Vec<_>>());
        connect_and_switch(d);
    });
    true
}

/// Backspace forgets a known device; Shift+Up/Down (k/j) reorders known devices.
pub fn key(id: &str, ev: &KeyEvent) -> bool {
    let Some(d) = device_by_id(id) else { return false };
    if ev.sym == Keysym::BackSpace && confirming(&d) {
        bt::answer(false);
        return true;
    }
    if ev.sym == Keysym::BackSpace {
        if is_known(&d) && !bt_state().with(|b| b.discovering()) {
            bt::remove(&d.adapter, &d.path);
        }
        return true;
    }
    let delta = match ev.lower() {
        Keysym::Up | Keysym::k => -1,
        Keysym::Down | Keysym::j => 1,
        _ => return false,
    };
    if !ev.shift {
        return false;
    }
    if move_device(&d, delta)
        && let Some(w) = crate::ui::window::get("menu")
    {
        w.grab_focus(id);
    }
    true
}
