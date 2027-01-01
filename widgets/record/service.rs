// gpu-screen-recorder: manual recordings and the always-on replay clipper.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::lib::battery::battery;
use crate::lib::clipboard::copy_uri;
use crate::lib::notifySend::notify_send;
use crate::lib::process::{self, Proc};
use crate::lib::sway;
use crate::lib::time::{format, now_secs};
use crate::ui::runtime;
use crate::ui::state::global_state;
use crate::ui::wayland;

/// A clipper that dies sooner than this after starting is reported instead of restarted.
const MIN_RUN: Duration = Duration::from_secs(60);
/// A ready recorder gone this soon was killed by the start signal: it is launched again.
const EARLY_EXIT: Duration = Duration::from_secs(1);

thread_local! {
    /// the manual recorder and its file, until it exits
    static REC: RefCell<Option<(Proc, String)>> = const { RefCell::new(None) };
    /// a recorder kept ready while the menu is open
    static PREPARED: RefCell<Option<Proc>> = const { RefCell::new(None) };
    /// the replay clipper and the output it records
    static CLIPPER: RefCell<Option<(Proc, String)>> = const { RefCell::new(None) };
}

global_state! {
    pub fn is_rec() -> bool = false;
    pub fn rec_mic() -> bool = false;
}

fn videos() -> String {
    crate::lib::xdg::user_dir("VIDEOS")
}

fn audio_sources() -> &'static str {
    if rec_mic().peek() { "default_output|default_input" } else { "default_output" }
}

/// Whether `pid` is the clipper or the manual recorder, ready or recording.
pub fn is_recorder(pid: u32) -> bool {
    [&CLIPPER, &REC].iter().any(|r| r.with(|r| r.borrow().as_ref().is_some_and(|(p, _)| p.pid() == Some(pid))))
        || PREPARED.with(|r| r.borrow().as_ref().is_some_and(|p| p.pid() == Some(pid)))
}

fn locked() -> bool {
    crate::widgets::lockscreen::lockscreen::locked().peek()
}

fn report(title: &'static str) {
    notify_send("Recorder", "warning", title, vec![]);
}

fn stop_clipper() {
    if let Some((p, _)) = CLIPPER.with(|c| c.borrow_mut().take()) {
        p.signal(libc::SIGINT);
    }
}

/// Runs the clipper on AC power while unlocked and no recording holds the GPU, else stops it;
/// `restart` replaces a running one (new audio sources or output).
fn sync_clipper(restart: bool) {
    let want = !battery().peek().on_battery() && !locked() && REC.with(|r| r.borrow().is_none());
    if restart || !want {
        stop_clipper();
    }
    if !want || CLIPPER.with(|c| c.borrow().is_some()) {
        return;
    }
    let Some(monitor) = wayland::active_output_name() else { return };
    let clips = format!("{}/Clips", videos());
    let started = Instant::now();
    let exit = {
        move |_| {
            // still listed: it died on its own, not stopped by us
            let died = CLIPPER.with(|c| c.borrow_mut().take_if(|(p, _)| p.exited()).is_some());
            if !died {
                return;
            }
            if started.elapsed() >= MIN_RUN {
                sync_clipper(false);
            } else {
                report("Replay clipper stopped");
            }
        }
    };
    let argv = ["gpu-screen-recorder", "-a", audio_sources(), "-q", "medium", "-w", &monitor, "-o", &clips, "-f", "30", "-r", "30", "-c", "mp4", "-v", "no"];
    if let Some(p) = process::spawn_lines(&argv, copy_uri, |_| {}, exit) {
        CLIPPER.with(|c| *c.borrow_mut() = Some((p, monitor)));
    }
}

pub fn start_clipping_service() {
    sync_clipper(false);
}

pub fn start() {
    battery().map(|b| b.on_battery()).subscribe(|| sync_clipper(false));
    crate::widgets::lockscreen::lockscreen::locked().subscribe(|| {
        if locked() {
            drop_prepared();
        }
        sync_clipper(false);
    });
    rec_mic().subscribe(|| {
        sync_clipper(true);
        if drop_prepared() {
            prepare_rec();
        }
    });
    is_rec().subscribe(|| crate::lib::audio::blink_mute_led(is_rec().peek()));
    is_rec().subscribe(crate::lib::privacy::publish);
    // an output change can take the clipper's output away (or bring the first one)
    sway::subscribe(&["output"], |_| {
        sway::outputs(|outs| {
            let Some(outs) = outs else { return };
            // the tracked one may be the output that just went
            if let Some(name) = sway::focused_output(&outs) {
                wayland::set_active_output(name);
            }
            let Some(mon) = CLIPPER.with(|c| c.borrow().as_ref().map(|(_, m)| m.clone())) else { return sync_clipper(false) };
            let active = outs.arr().iter().any(|x| x.get("name").str() == Some(mon.as_str()) && x.get("active").bool() == Some(true));
            if !active {
                sync_clipper(true);
            }
        });
    });
}

/// Starts a recorder. With a `file` it records into it as soon as it is up, which takes over half a
/// second; without one it only gets ready (a 2 s replay buffer that is never saved) and records
/// from SIGRTMIN on, into a file it names on stdout when done.
fn spawn_rec(file: Option<&str>) -> Option<Proc> {
    let monitor = wayland::active_output_name()?;
    let dir = format!("{}/Captures", videos());
    let mut argv = vec!["gpu-screen-recorder", "-a", audio_sources(), "-q", "ultra", "-w", &monitor, "-v", "no"];
    match file {
        Some(f) => argv.extend(["-o", f]),
        None => argv.extend(["-c", "mp4", "-r", "2", "-o", &dir, "-ro", &dir]),
    }
    let ready_only = file.is_none();
    let started = Instant::now();
    let saved = Rc::new(RefCell::new(None::<String>));
    let out = saved.clone();
    let exit = move |_| {
        // died while the menu was open: start_rec launches a new one
        if PREPARED.with(|r| r.borrow_mut().take_if(|p| p.exited())).is_some() {
            return;
        }
        // None: the menu closed without recording
        let Some((_, file)) = REC.with(|r| r.borrow_mut().take_if(|(p, _)| p.exited())) else { return };
        // stop_rec clears is_rec before signalling; still set means it ended on its own
        let stopped = !is_rec().peek();
        let saved = saved.borrow_mut().take();
        // SIGRTMIN kills one launched only milliseconds ago, which doesn't handle it yet
        if ready_only && !stopped && saved.is_none() && started.elapsed() < EARLY_EXIT
            && let Some(p) = spawn_rec(Some(&file))
        {
            REC.with(|r| *r.borrow_mut() = Some((p, file)));
            return;
        }
        is_rec().set(false);
        if let Some(s) = saved.filter(|_| ready_only) {
            let _ = std::fs::rename(s, &file);
        }
        if stopped && std::fs::metadata(&file).is_ok_and(|m| m.len() > 0) {
            copy_uri(&file);
        } else {
            report("Recording failed");
        }
        sync_clipper(false);
    };
    process::spawn_lines(&argv, move |l| *out.borrow_mut() = Some(l.into()), |_| {}, exit)
}

/// Gets a recorder ready while the menu is open, so that recording starts on the keypress.
pub fn prepare_rec() {
    if locked() || REC.with(|r| r.borrow().is_some()) || PREPARED.with(|r| r.borrow().is_some()) {
        return;
    }
    let p = spawn_rec(None);
    PREPARED.with(|r| *r.borrow_mut() = p);
}

/// Stops the ready recorder if it wasn't used; true if there was one.
pub fn drop_prepared() -> bool {
    let p = PREPARED.with(|r| r.borrow_mut().take());
    if let Some(p) = &p {
        p.signal(libc::SIGINT);
    }
    p.is_some()
}

pub fn start_rec() {
    if REC.with(|r| r.borrow().is_some()) {
        return;
    }
    stop_clipper();
    let file = format!("{}/Captures/{}.mp4", videos(), format(now_secs() as i64, "%Y-%m-%d_%H-%M-%S"));
    let prepared = PREPARED.with(|r| r.borrow_mut().take());
    let ready = prepared.is_some();
    match prepared.or_else(|| spawn_rec(Some(&file))) {
        Some(p) => {
            REC.with(|r| *r.borrow_mut() = Some((p, file)));
            is_rec().set(true);
            if ready {
                // after the menu's unmap went out, to keep it out of the video
                runtime::after_flush(|| {
                    REC.with(|r| r.borrow().as_ref().map(|(p, _)| p.signal(libc::SIGRTMIN())));
                });
            }
        }
        None => sync_clipper(false),
    }
}

pub fn save_clip() {
    let saved = CLIPPER.with(|c| c.borrow().as_ref().map(|(p, _)| p.signal(libc::SIGUSR1)).is_some());
    if !saved {
        sync_clipper(false);
    }
}

/// The recorder finalizes the file on SIGINT; its exit copies it and restarts the clipper.
pub fn stop_rec() {
    is_rec().set(false);
    let running = REC.with(|r| r.borrow().as_ref().map(|(p, _)| p.signal(libc::SIGINT)).is_some());
    if !running {
        sync_clipper(false);
    }
}
