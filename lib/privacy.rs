// Privacy indicator: what is being captured right now, from PipeWire's graph (the registry
// `lib/audio.rs` already follows). A capture is a running stream node recording a microphone or
// monitor (Stream/Input/Audio), a microphone's own node (Audio/Source of a device), whoever reads
// it, or a screencast source the portal created (Video/Source without a device). flurry's own manual
// recording is a kind of its own: it reads the screen without PipeWire. Its recorders' desktop audio doesn't
// count (the replay clipper runs all day); their microphone does. Cameras aren't followed: they have
// their own light.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::lib::pipewire::Dict;
use crate::ui::state::global_state;
use crate::widgets::record::service;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    /// a microphone, or a sink's monitor (what is playing)
    Audio,
    /// the screen, shared through the portal
    Screen,
    /// the screen, recorded by flurry (`record`)
    Recording,
}

struct Stream {
    kind: Kind,
    /// desktop audio of a recorder flurry runs
    own: bool,
    running: bool,
}

thread_local! {
    /// recording-class nodes by global id, running or not
    static STREAMS: RefCell<HashMap<u32, Stream>> = RefCell::default();
}

global_state! {
    /// The strongest kind being captured (the last in `Kind`): the only one shown.
    pub fn capture() -> Option<Kind> = None;
    /// The screen is shared or recorded: private things hide themselves (clipboard, networks, notifications).
    pub fn streaming() -> bool = false;
}

const RUNNING: u32 = 3; // PW_NODE_STATE_RUNNING

/// The kind of a node that records, None for anything else.
pub fn classify(props: &Dict) -> Option<Kind> {
    let device = props.get("device.id").is_some() || props.get("device.api").is_some();
    match props.get("media.class")? {
        "Stream/Input/Audio" => Some(Kind::Audio),
        // a microphone's own node: running whenever anyone records from it
        "Audio/Source" if device => Some(Kind::Audio),
        // with a device it is a camera
        "Video/Source" if !device => Some(Kind::Screen),
        _ => None,
    }
}

/// Whether these are the properties of the desktop audio stream of a gpu-screen-recorder flurry runs
/// (`is_recorder` tells its pids). By the name alone any program could hide; the pid is still the
/// client's word (pipewire-pulse passes it on), so this doesn't stop one that forges both.
fn own_monitor(props: &Dict, is_recorder: impl Fn(u32) -> bool) -> bool {
    props.get("node.name") == Some("gsr-default_output")
        && props.get("stream.capture.sink") == Some("true")
        && props.parse("application.process.id").is_some_and(is_recorder)
}

pub fn added(gid: u32, kind: Kind) {
    STREAMS.with(|s| s.borrow_mut().insert(gid, Stream { kind, own: false, running: false }));
}

/// A node's info event: its fields (id, max ports, change mask, port counts, state, error, props).
pub fn info(gid: u32, mut f: crate::lib::pipewire::Fields) {
    let state = f.skip(6).and_then(|f| f.next());
    let Some(crate::lib::pipewire::Pod::Id(state)) = state else { return };
    // the registry's announcement lacks the pid; empty when the properties didn't change
    let props = f.skip(1).and_then(|f| f.dict());
    let own = props.filter(|p| p.get("node.name").is_some()).map(|p| own_monitor(&p, service::is_recorder));
    STREAMS.with(|s| {
        if let Some(st) = s.borrow_mut().get_mut(&gid) {
            st.running = state == RUNNING;
            st.own = own.unwrap_or(st.own);
        }
    });
    publish();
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

/// Works out `capture` and `streaming` again, and shows or hides the card if it changed.
pub fn publish() {
    let node = STREAMS.with(|s| s.borrow().values().filter(|s| s.running && !s.own).map(|s| s.kind).max());
    let now = if service::is_rec().peek() { Some(Kind::Recording) } else { node };
    if capture().peek() != now {
        capture().set(now);
        streaming().set(now.is_some_and(|k| k != Kind::Audio));
        crate::widgets::status::privacy::update();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lib::pipewire::{Fields, W};

    fn with_props<T>(props: &[(&str, &str)], f: impl Fn(&Dict) -> T) -> T {
        let mut w = W::default();
        w.strukt(|w| {
            w.dict(props);
        });
        f(&Fields::new(&w.0).unwrap().dict().unwrap())
    }

    #[test]
    fn cameras_are_not_captures() {
        let kind = |p: &[(&str, &str)]| with_props(p, classify);
        assert_eq!(kind(&[("media.class", "Video/Source"), ("device.api", "v4l2")]), None);
        assert_eq!(kind(&[("media.class", "Stream/Input/Video")]), None);
        assert_eq!(kind(&[("media.class", "Video/Source")]), Some(Kind::Screen));
        assert_eq!(kind(&[("media.class", "Audio/Source"), ("device.id", "4")]), Some(Kind::Audio));
        assert_eq!(kind(&[("media.class", "Audio/Source")]), None);
        assert_eq!(kind(&[("media.class", "Stream/Input/Audio")]), Some(Kind::Audio));
    }

    #[test]
    fn only_our_recorders_desktop_audio_is_ignored() {
        let own = |name, sink, pid| with_props(&[("node.name", name), ("stream.capture.sink", sink), ("application.process.id", pid)], |p| own_monitor(p, |x| x == 42));
        assert!(own("gsr-default_output", "true", "42"));
        assert!(!own("gsr-default_output", "true", "43"));
        assert!(!own("gsr-default_output", "false", "42"));
        assert!(!own("gsr-default_input", "true", "42"));
    }
}
