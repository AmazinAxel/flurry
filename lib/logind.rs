// logind: PrepareForSleep, session Lock and LockedHint, a delay inhibitor fd, power actions, backlight.

use std::cell::{Cell, RefCell};
use std::os::fd::OwnedFd;
use std::rc::Rc;

use crate::lib::dbus::{self, SignalFilter, method};
use crate::ui::runtime::{self, Timer};
use crate::ui::state::global_state;

const NAME: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";

thread_local! {
    static INHIBITOR: RefCell<Option<OwnedFd>> = const { RefCell::new(None) };
    /// the sleep inhibitor is wanted, with this reason
    static SLEEP_WHY: RefCell<Option<String>> = const { RefCell::new(None) };
    /// an Inhibit call is out
    static PENDING: Cell<bool> = const { Cell::new(false) };
    /// bumped when logind leaves: replies to calls made before are void
    static INHIBIT_GEN: Cell<u64> = const { Cell::new(0) };
    static RETAKE: RefCell<Option<Timer>> = const { RefCell::new(None) };
    static RETAKE_MS: Cell<u64> = const { Cell::new(RETAKE_MIN) };
    /// this session's object path, once GetSession answers
    static SESSION_PATH: RefCell<Option<String>> = const { RefCell::new(None) };
    static ON_LOCK: RefCell<Option<Rc<dyn Fn()>>> = RefCell::default();
    /// a handle-lid-switch block inhibitor: the display was turned off on purpose
    static LID: RefCell<Option<OwnedFd>> = const { RefCell::new(None) };
    static LID_WANTED: Cell<bool> = const { Cell::new(false) };
}

global_state! {
    pub fn sleeping() -> bool = false;
}

/// The login session: XDG_SESSION_ID, else (a user service has none) the user's graphical session
/// as logind records it (what sd_uid_get_display reads); "" if neither is known.
pub fn session_id() -> String {
    if let Ok(id) = std::env::var("XDG_SESSION_ID")
        && !id.is_empty()
    {
        return id;
    }
    let state = std::fs::read_to_string(format!("/run/systemd/users/{}", unsafe { libc::getuid() })).unwrap_or_default();
    state.lines().find_map(|l| l.strip_prefix("DISPLAY=")).unwrap_or("").to_string()
}

/// `f` runs on the session's Lock signal (loginctl lock-session, IdleAction=lock). Unlock is
/// deliberately ignored: any process of the user could send it.
pub fn on_lock(f: impl Fn() + 'static) {
    ON_LOCK.with(|l| *l.borrow_mut() = Some(Rc::new(f)));
}

pub fn start() {
    let Some(bus) = dbus::system() else {
        eprintln!("flurry: no system bus: no lock before sleep");
        return;
    };
    bus.subscribe(
        SignalFilter {
            sender: Some(NAME.into()),
            interface: Some(MANAGER.into()),
            member: Some("PrepareForSleep".into()),
            path: Some(PATH.into()),
            ..Default::default()
        },
        |m| {
            if let Ok(s) = m.read1::<bool>() {
                // every PrepareForSleep(true) must reach the lock, even a repeated one
                if s && sleeping().peek() { sleeping().notify() } else { sleeping().set(s) }
            }
        },
    );
    // a restarted logind holds none of our inhibitors: take them again
    let retake = || {
        take_sleep();
        inhibit_lid(LID_WANTED.with(Cell::get));
    };
    bus.watch_name(NAME, retake, logind_gone);
    let id = session_id();
    if id.is_empty() {
        return;
    }
    let b = bus.clone();
    bus.call_cb(method(NAME, PATH, MANAGER, "GetSession").append1(id), move |r| {
        let Some(path) = r.ok().and_then(|m| m.read1::<dbus::Path>().ok()).map(|p| p.to_string()) else { return };
        b.subscribe(
            SignalFilter { sender: Some(NAME.into()), interface: Some(SESSION.into()), member: Some("Lock".into()), path: Some(path.clone()), ..Default::default() },
            |_| {
                if let Some(f) = ON_LOCK.with(|l| l.borrow().clone()) {
                    f();
                }
            },
        );
        SESSION_PATH.with(|s| *s.borrow_mut() = Some(path));
    });
}

fn session_path() -> String {
    SESSION_PATH.with(|s| s.borrow().clone()).unwrap_or_else(|| format!("{PATH}/session/auto"))
}

/// Session.SetLockedHint: what `loginctl show-session` and idle managers see.
pub fn set_locked_hint(locked: bool) {
    if let Some(bus) = dbus::system() {
        bus.send(method(NAME, &session_path(), SESSION, "SetLockedHint").append1(locked));
    }
}

/// Holds a sleep delay inhibitor with `why` until `release_sleep`: taken now, and again (after a
/// backoff) whenever the call fails or logind restarts, so every suspend waits for the lock.
pub fn inhibit_sleep(why: &str) {
    SLEEP_WHY.with(|w| *w.borrow_mut() = Some(why.to_string()));
    take_sleep();
}

fn take_sleep() {
    let Some(why) = SLEEP_WHY.with(|w| w.borrow().clone()) else { return };
    if INHIBITOR.with(|i| i.borrow().is_some()) || PENDING.with(Cell::get) {
        return;
    }
    let Some(bus) = dbus::system() else {
        schedule_retake();
        return;
    };
    PENDING.with(|p| p.set(true));
    let generation = INHIBIT_GEN.with(Cell::get);
    let msg = method(NAME, PATH, MANAGER, "Inhibit").append3("sleep", "flurry", why.as_str()).append1("delay");
    bus.call_cb(msg, move |r| {
        // logind went away meanwhile: that reply is void, a newer call follows its return
        if generation != INHIBIT_GEN.with(Cell::get) {
            return;
        }
        PENDING.with(|p| p.set(false));
        match r.ok().and_then(|m| m.read1::<OwnedFd>().ok()) {
            Some(fd) => {
                RETAKE_MS.with(|m| m.set(RETAKE_MIN));
                // released while the call was pending: the fd drops here
                if SLEEP_WHY.with(|w| w.borrow().is_some()) {
                    INHIBITOR.with(|i| *i.borrow_mut() = Some(fd));
                }
            }
            None => {
                eprintln!("flurry: no sleep inhibitor: retrying");
                schedule_retake();
            }
        }
    });
}

const RETAKE_MIN: u64 = 1000;
const RETAKE_MAX: u64 = 60_000;

/// Deliberate timer (an exception to the event-driven rule): a failed Inhibit call has no event to wait on. Bounded in
/// practice: if the system bus or logind stays broken, the shell exits on bus loss or the system goes down after a few
/// retries, so this never spins for long.
fn schedule_retake() {
    if RETAKE.with(|r| r.borrow().is_some()) {
        return;
    }
    let ms = RETAKE_MS.with(|m| m.replace((m.get() * 2).min(RETAKE_MAX)));
    let t = runtime::timeout(ms, || {
        RETAKE.with(|r| r.borrow_mut().take());
        take_sleep();
    });
    RETAKE.with(|r| *r.borrow_mut() = Some(t));
}

/// logind restarted (or left): its inhibitors went with it
fn logind_gone() {
    INHIBIT_GEN.with(|g| g.set(g.get() + 1));
    PENDING.with(|p| p.set(false));
    INHIBITOR.with(|i| i.borrow_mut().take());
    LID.with(|l| l.borrow_mut().take());
}

/// Lets a pending sleep go: only once the session is locked.
pub fn release_sleep() {
    SLEEP_WHY.with(|w| w.borrow_mut().take());
    INHIBITOR.with(|i| i.borrow_mut().take());
    if let Some(t) = RETAKE.with(|r| r.borrow_mut().take()) {
        t.cancel();
    }
}

/// Holds (or drops) a block on logind's lid action, so closing the lid with the display off doesn't
/// suspend. Dies with the shell: a crash can't leave the lid ignored.
pub fn inhibit_lid(on: bool) {
    LID_WANTED.with(|w| w.set(on));
    if !on {
        LID.with(|l| l.borrow_mut().take());
        return;
    }
    if LID.with(|l| l.borrow().is_some()) {
        return;
    }
    let Some(bus) = dbus::system() else { return };
    let msg = method(NAME, PATH, MANAGER, "Inhibit").append3("handle-lid-switch", "flurry", "display off").append1("block");
    bus.call_cb(msg, |r| {
        if let Some(fd) = r.ok().and_then(|m| m.read1::<OwnedFd>().ok()) {
            // released while the call was pending: the fd drops here
            if LID_WANTED.with(Cell::get) {
                LID.with(|l| *l.borrow_mut() = Some(fd));
            }
        }
    });
}


fn power(action: &str) {
    if let Some(bus) = dbus::system() {
        bus.send(method(NAME, PATH, MANAGER, action).append1(false));
    }
}

pub fn suspend() {
    power("Suspend");
}
pub fn hibernate() {
    power("Hibernate");
}
pub fn poweroff() {
    power("PowerOff");
}
pub fn reboot() {
    power("Reboot");
}

/// logind SetBrightness, then `done(written)` on its reply; false (and `done` never runs) without a bus.
pub fn set_brightness_then(device: &str, value: u32, done: impl FnOnce(bool) + 'static) -> bool {
    let Some(bus) = dbus::system() else { return false };
    bus.call_cb(method(NAME, &session_path(), SESSION, "SetBrightness").append3("backlight", device, value), move |r| done(r.is_ok()));
    true
}
