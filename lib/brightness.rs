// Backlight via sysfs (no udev): written directly when the file is writable (a udev rule), else
// through logind. The level asked for shows at once; the write (a panel can take milliseconds over
// it) runs on a worker thread.

use std::cell::Cell;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use crate::lib::colorScheme::{dimmed, set_dim};
use crate::ui::runtime;
use crate::ui::state::global_state;

const DIR: &str = "/sys/class/backlight";

thread_local! {
    /// firmware > platform > raw, as the kernel's sysfs-class-backlight ABI doc tells userspace; then by name
    static SCREEN: String = {
        let rank = |n: &str| match std::fs::read_to_string(format!("{DIR}/{n}/type")).as_deref().map(str::trim) {
            Ok("firmware") => 0,
            Ok("platform") => 1,
            Ok("raw") => 2,
            _ => 3,
        };
        let names = std::fs::read_dir(DIR).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()).unwrap_or_default();
        names.into_iter().min_by_key(|n| (rank(n), n.clone())).unwrap_or_default()
    };
    static MAX: u32 = read(&format!("{DIR}/{}/max_brightness", screen()));
}

fn read(p: &str) -> u32 {
    std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

pub fn screen() -> String {
    SCREEN.with(Clone::clone)
}
fn max() -> u32 {
    MAX.with(|m| *m)
}
fn path() -> String {
    format!("{DIR}/{}/brightness", screen())
}

pub fn available() -> bool {
    !screen().is_empty()
}

global_state! {
    pub fn brightness() -> f64 = read(&path()) as f64 / max().max(1) as f64;
}

/// Leveled like `Sink::volume_icon`: nothing lit (night dim), the core, then the straight rays, then all of them.
pub fn icon(level: f64) -> &'static str {
    if dimmed() {
        "brightness-dim"
    } else if level <= 0.33 {
        "brightness-low"
    } else if level <= 0.66 {
        "brightness-medium"
    } else {
        "brightness-high"
    }
}

fn next(req: u32, max: u32, up: bool) -> u32 {
    let delta = (max as f64 * 0.15).round().max(1.0) as u32;
    if up { req.saturating_add(delta).min(max) } else { req.saturating_sub(delta) }
}

/// Writes `v`, stepping on `up` until the panel's actual level moves (amdgpu maps a range of low
/// requests to one floor level) or the end is reached; None: not writable. Blocks: workers only.
fn write(dir: &str, max: u32, mut v: u32, up: bool) -> Option<u32> {
    let actual = || read(&format!("{dir}/actual_brightness"));
    let start = actual();
    loop {
        std::fs::write(format!("{dir}/brightness"), v.to_string()).ok()?;
        let on = next(v, max, up);
        if on == v || actual() != start {
            return Some(v);
        }
        v = on;
    }
}

thread_local! {
    /// a write is running, and where the presses since add up to: (level, direction)
    static WRITING: Cell<bool> = const { Cell::new(false) };
    static WANTED: Cell<Option<(u32, bool)>> = const { Cell::new(None) };
}

fn show(v: u32) {
    let v = v as f64 / max().max(1) as f64;
    // the OSD shows even at an end, where nothing changes
    if brightness().peek() == v { brightness().notify() } else { brightness().set(v) }
}

/// Brightness keys: 15% up or down from the level shown, with the night dim as one more level below
/// 0 (the only one without a backlight). Presses during a write add up and go out as one when it ends.
pub fn step(up: bool) {
    let max = max();
    // the level shown is the one requested: amdgpu's actual floor sits a few % above a request of 0
    let req = (brightness().peek() * max as f64).round() as u32;
    if (up && dimmed()) || (!up && req == 0) {
        set_dim(!up);
        return show(req);
    }
    if max == 0 {
        return;
    }
    let v = next(req, max, up);
    show(v);
    if v != req {
        WANTED.set(Some((v, up)));
        send();
    }
}

fn send() {
    if WRITING.get() {
        return;
    }
    let Some((v, up)) = WANTED.take() else { return };
    WRITING.set(true);
    runtime::spawn(async move {
        let (dir, max) = (format!("{DIR}/{}", screen()), max());
        let mut got = runtime::blocking(move || write(&dir, max, v, up)).await.flatten();
        if got.is_none() {
            got = through_logind(v, up).await;
        }
        WRITING.set(false);
        if WANTED.get().is_some() {
            return send();
        }
        // where it ended: further along (a floor stepped over), or not moved at all (refused)
        let at = got.unwrap_or_else(|| read(&path())) as f64 / max as f64;
        brightness().set(at);
    });
}

/// `write` over logind; None when it refuses (or there is no bus).
async fn through_logind(mut v: u32, up: bool) -> Option<u32> {
    let actual = || read(&format!("{DIR}/{}/actual_brightness", screen()));
    let start = actual();
    loop {
        let (tx, rx) = runtime::oneshot();
        if !crate::lib::logind::set_brightness_then(&screen(), v, move |ok| tx.send(ok)) || rx.await != Some(true) {
            return None;
        }
        let on = next(v, max(), up);
        if on == v || actual() != start || WANTED.get().is_some() {
            return Some(v);
        }
        v = on;
    }
}

/// The backlight core sysfs_notify()s actual_brightness on every change (keys, logind, other tools),
/// so this wakes only for brightness changes, not for every kernel uevent; shown is the requested
/// level, as the keys set it.
pub fn monitor() {
    let Ok(file) = std::fs::File::open(format!("{DIR}/{}/actual_brightness", screen())) else { return };
    // reading re-arms the notification; None once it fails (device gone)
    let fd = file.as_raw_fd();
    let rearm = move || {
        let mut b = [0u8; 16];
        file.read_at(&mut b, 0).ok()
    };
    if rearm().is_none() {
        return;
    }
    runtime::watch_pri(fd, move || {
        if rearm().is_none() {
            // an unread sysfs notification would wake poll() forever
            runtime::unwatch(fd);
            return;
        }
        // our own write: what it asks for shows already
        if !WRITING.get() {
            brightness().set(read(&path()) as f64 / max().max(1) as f64);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_past_a_floor() {
        let dir = std::env::temp_dir().join(format!("flurry-backlight-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        // a panel whose actual level never moves: on to the end
        std::fs::write(dir.join("actual_brightness"), "7").unwrap();
        assert_eq!(write(d, 100, 85, true), Some(100));
        assert_eq!(read(&format!("{d}/brightness")), 100);
        assert_eq!(write(d, 100, 20, false), Some(0));
        assert_eq!(write("/nonexistent", 100, 20, false), None);
        assert_eq!((next(90, 100, true), next(10, 100, false), next(3, 5, true)), (100, 0, 4));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
