// Privacy indicator: which other programs are capturing right now, from PipeWire's graph (the
// registry `lib/audio.rs` already follows). A capture is a running stream node of a recording
// class: a microphone or monitor (Stream/Input/Audio), a camera or screencast consumer
// (Stream/Input/Video), or a screencast source the portal created (Video/Source without a device);
// or a running device node itself: a microphone (Audio/Source of a device) or camera (Video/Source
// of a device API), whoever reads it. Besides, a camera opened outside PipeWire (V4L2 directly)
// shows through inotify on /dev/video* (`watch_cameras`): open for over a second (WirePlumber's
// probes are shorter). flurry's own captures count too (the replay recorder lights it: intended).

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use crate::lib::pipewire::Dict;
use crate::lib::sanitize::sanitize_display;
use crate::ui::runtime::{self, Timer};
use crate::ui::state::global_state;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    /// a microphone, or a sink's monitor (what is playing)
    Audio,
    /// a camera, or a screencast being read
    Video,
    /// the screen itself, shared through the portal
    Screen,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Capture {
    pub kind: Kind,
    /// the application's name, if it gave one
    pub app: String,
}

struct Stream {
    kind: Kind,
    app: String,
    running: bool,
}

thread_local! {
    /// recording-class nodes by global id, running or not
    static STREAMS: RefCell<HashMap<u32, Stream>> = RefCell::default();
    /// /dev/video* by inotify watch
    static CAMERAS: RefCell<HashMap<i32, Camera>> = RefCell::default();
    static INOTIFY: RefCell<Option<OwnedFd>> = const { RefCell::new(None) };
}

struct Camera {
    name: String,
    /// opens not yet closed
    opens: u32,
    /// runs from the first open until the last close: opening it again can't put lighting off
    timer: Option<Timer>,
    /// open past CAMERA_OPEN
    lit: bool,
}

impl Camera {
    /// Whether this open is the first: the timer starts.
    fn opened(&mut self) -> bool {
        self.opens += 1;
        self.opens == 1
    }

    /// Whether this close was the last one and put the light out.
    fn closed(&mut self) -> bool {
        // an open from before the watch closes unseen-opened: never below 0
        self.opens = self.opens.saturating_sub(1);
        self.opens == 0 && self.clear()
    }

    fn clear(&mut self) -> bool {
        if let Some(t) = self.timer.take() {
            t.cancel();
        }
        std::mem::replace(&mut self.lit, false)
    }
}

/// How long a camera node stays open before it counts (shorter: a probe).
const CAMERA_OPEN: Duration = Duration::from_secs(1);

global_state! {
    /// Running captures, by kind then app (deduplicated).
    pub fn captures() -> Vec<Capture> = vec![];
}

const RUNNING: u32 = 3; // PW_NODE_STATE_RUNNING

/// The kind and app of a node that records, None for anything else (flurry's own included).
pub fn classify(props: &Dict) -> Option<(Kind, String)> {
    let kind = match props.get("media.class")? {
        "Stream/Input/Audio" => Kind::Audio,
        "Stream/Input/Video" => Kind::Video,
        // a microphone's own node: running whenever anyone records from it
        "Audio/Source" if props.get("device.id").is_some() || props.get("device.api").is_some() => Kind::Audio,
        // a camera's own node; a deviceless one is a screencast
        "Video/Source" if props.get("device.api").is_some() => Kind::Video,
        "Video/Source" if props.get("device.id").is_none() => Kind::Screen,
        _ => return None,
    };
    let app = ["application.name", "application.process.binary", "node.description", "node.name"].iter().find_map(|k| props.get(k).filter(|v| !v.is_empty()));
    let app: String = sanitize_display(app.unwrap_or_default()).chars().take(64).collect();
    Some((kind, app))
}

pub fn added(gid: u32, kind: Kind, app: String) {
    STREAMS.with(|s| s.borrow_mut().insert(gid, Stream { kind, app, running: false }));
}

/// A node's info event: its fields (id, max ports, change mask, port counts, state, ...).
pub fn info(gid: u32, mut f: crate::lib::pipewire::Fields) {
    let state = f.skip(6).and_then(|f| f.next());
    let Some(crate::lib::pipewire::Pod::Id(state)) = state else { return };
    let changed = STREAMS.with(|s| {
        let mut s = s.borrow_mut();
        let Some(st) = s.get_mut(&gid) else { return false };
        let running = state == RUNNING;
        std::mem::replace(&mut st.running, running) != running
    });
    if changed {
        publish();
    }
}

pub fn removed(gid: u32) {
    if STREAMS.with(|s| s.borrow_mut().remove(&gid)).is_some_and(|s| s.running) {
        publish();
    }
}

/// The PipeWire connection is gone: nothing is known to capture.
pub fn reset() {
    STREAMS.with(|s| s.borrow_mut().clear());
    publish();
}

fn publish() {
    let mut list: Vec<Capture> = STREAMS.with(|s| s.borrow().values().filter(|s| s.running).map(|s| Capture { kind: s.kind, app: s.app.clone() }).collect());
    CAMERAS.with(|c| list.extend(c.borrow().values().filter(|c| c.lit).map(|c| Capture { kind: Kind::Video, app: c.name.clone() })));
    list.sort_by(|a, b| b.kind.cmp(&a.kind).then_with(|| a.app.cmp(&b.app)));
    list.dedup();
    captures().set(list);
    crate::widgets::status::privacy::update();
}

/// The strongest kind capturing and the apps doing it, for the status icon; None when nothing is.
pub fn summary() -> Option<(Kind, String)> {
    captures().with(|l| {
        let kind = l.first()?.kind;
        // one app may capture several kinds
        let mut apps: Vec<&str> = vec![];
        for c in l.iter().filter(|c| !c.app.is_empty()) {
            if !apps.contains(&c.app.as_str()) {
                apps.push(&c.app);
            }
        }
        Some((kind, apps.join(", ")))
    })
}

fn is_camera(name: &str) -> bool {
    name.strip_prefix("video").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Starts following opens of /dev/video* (and nodes appearing in /dev); once.
pub fn watch_cameras() {
    if INOTIFY.with(|i| i.borrow().is_some()) {
        return;
    }
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return;
    }
    let ino = unsafe { OwnedFd::from_raw_fd(fd) };
    // IN_ATTRIB: a plugged camera is root's until udev hands it to the user, and only then watchable.
    // Opens of /dev's other nodes aren't reported for a directory watch without IN_OPEN
    if unsafe { libc::inotify_add_watch(fd, c"/dev".as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB) } < 0 {
        return;
    }
    INOTIFY.with(|i| *i.borrow_mut() = Some(ino));
    if let Ok(dir) = std::fs::read_dir("/dev") {
        for e in dir.flatten() {
            if let Some(name) = e.file_name().to_str().filter(|n| is_camera(n)) {
                add_camera(fd, name);
            }
        }
    }
    runtime::watch(fd, camera_events);
}

fn add_camera(fd: i32, name: &str) {
    let Ok(path) = std::ffi::CString::new(format!("/dev/{name}")) else { return };
    let wd = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN | libc::IN_CLOSE) };
    if wd >= 0 {
        CAMERAS.with(|c| {
            c.borrow_mut().entry(wd).or_insert(Camera { name: name.to_string(), opens: 0, timer: None, lit: false });
        });
    }
}

fn camera_events() {
    let Some(fd) = INOTIFY.with(|i| i.borrow().as_ref().map(|f| f.as_raw_fd())) else { return };
    // u64s: aligned for inotify_event
    let mut buf = [0u64; 512];
    let head = std::mem::size_of::<libc::inotify_event>();
    let mut changed = false;
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), std::mem::size_of_val(&buf)) };
        if n <= 0 {
            break;
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n as usize) };
        let mut at = 0;
        while at + head <= bytes.len() {
            let ev = unsafe { bytes.as_ptr().add(at).cast::<libc::inotify_event>().read_unaligned() };
            let name_bytes = bytes.get(at + head..at + head + ev.len as usize).unwrap_or_default();
            at += head + ev.len as usize;
            if ev.mask & (libc::IN_CREATE | libc::IN_ATTRIB) != 0 {
                let name = String::from_utf8_lossy(name_bytes.split(|&b| b == 0).next().unwrap_or_default()).into_owned();
                if is_camera(&name) {
                    add_camera(fd, &name);
                }
            } else if ev.mask & libc::IN_IGNORED != 0 {
                changed |= CAMERAS.with(|c| c.borrow_mut().remove(&ev.wd)).is_some_and(|mut c| c.clear());
            } else if ev.mask & libc::IN_OPEN != 0 {
                let wd = ev.wd;
                CAMERAS.with(|c| {
                    if let Some(cam) = c.borrow_mut().get_mut(&wd)
                        && cam.opened()
                    {
                        cam.timer = Some(runtime::timeout(CAMERA_OPEN.as_millis() as u64, move || light(wd)));
                    }
                });
            } else if ev.mask & libc::IN_CLOSE != 0 {
                changed |= CAMERAS.with(|c| c.borrow_mut().get_mut(&ev.wd).is_some_and(Camera::closed));
            }
        }
    }
    if changed {
        publish();
    }
}

/// The camera stayed open for CAMERA_OPEN (its last close cancels this).
fn light(wd: i32) {
    CAMERAS.with(|c| {
        if let Some(cam) = c.borrow_mut().get_mut(&wd) {
            cam.timer = None;
            cam.lit = true;
        }
    });
    publish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_does_not_put_the_light_off() {
        let mut c = Camera { name: "video0".into(), opens: 0, timer: None, lit: false };
        assert!(c.opened());
        c.timer = Some(runtime::timeout(60_000, || {}));
        // a second open and close while the first holds it: the same timer keeps running
        assert!(!c.opened());
        assert!(!c.closed());
        assert!(c.timer.is_some());
        c.timer = None;
        c.lit = true;
        assert!(c.closed());
        assert!(!c.lit);
        // a close of an open from before the watch
        assert!(!c.closed());
        assert!(c.opened());
    }

    #[test]
    fn summary_names_an_app_once() {
        let cap = |kind, app: &str| Capture { kind, app: app.into() };
        captures().set(vec![cap(Kind::Screen, "Firefox"), cap(Kind::Video, "OBS"), cap(Kind::Audio, "Firefox")]);
        assert_eq!(summary(), Some((Kind::Screen, "Firefox, OBS".into())));
    }
}
