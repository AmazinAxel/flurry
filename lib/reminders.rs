// The Sync and Cleanup reminders. Sync is woken only by what decides it: a wall-clock timer at the
// moment the next one comes due (a week after the last sync, a day after the last reminder), and
// its own notification closing. Cleanup looks at Downloads once per boot, never again.

use std::cell::{Cell, RefCell};
use std::path::Path;

use crate::lib::{notifd, notifySend, process, time, xdg};
use crate::settings;
use crate::ui::runtime;

const DAY: u64 = 86_400;
const SYNC_EVERY: u64 = 7 * DAY;
/// Downloads past this many bytes get the Cleanup reminder
const DOWNLOADS_MAX: u64 = 100_000_000;

thread_local! {
    /// the Sync reminder last sent (id, unix secs): not again while it's up or for a day after
    static SYNC_NOTE: Cell<Option<(u32, u64)>> = const { Cell::new(None) };
    /// the next deadline
    static NEXT: RefCell<Option<time::WallTimer>> = const { RefCell::new(None) };
}

pub fn start() {
    notifd::on_resolved(|id, _| {
        // ours closed: its day may already be over
        if SYNC_NOTE.with(Cell::get).is_some_and(|(i, _)| i == id) {
            runtime::idle_once(check);
        }
    });
    check();
    check_downloads();
}

/// When the Sync reminder may go out again: now if it never did, a day after it did, not while
/// it's up (its closing checks again).
fn sync_free_at() -> Option<u64> {
    match SYNC_NOTE.with(Cell::get) {
        None => Some(0),
        Some((id, _)) if notifd::get(id).is_some_and(|n| n.app_name == "Sync") => None,
        Some((_, at)) => Some(at + DAY),
    }
}

fn last_sync_path() -> String {
    format!("{}/flurry/lastSync", xdg::state_dir())
}

/// When the Sync reminder is due: a week after the last successful sync (unix ms in the file).
fn sync_due() -> Option<u64> {
    if settings::SYNC_COMMAND.is_empty() {
        return None;
    }
    let last: u64 = std::fs::read_to_string(last_sync_path()).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    Some((last / 1000 + SYNC_EVERY).max(sync_free_at()?))
}

/// Downloads, unless user-dirs points it at $HOME (whose size means nothing here).
fn downloads_dir() -> Option<String> {
    let d = xdg::user_dir("DOWNLOAD");
    (d.trim_end_matches('/') != xdg::home_dir().trim_end_matches('/')).then_some(d)
}

/// Sends the Cleanup reminder if Downloads is over the limit, on the shell's first start of this
/// boot only.
fn check_downloads() {
    let Some(dir) = downloads_dir() else { return };
    runtime::spawn(async move {
        let path = dir.clone();
        let walked = runtime::blocking(move || first_start_of_boot().then(|| size(Path::new(&path)))).await;
        let Some(bytes) = walked.flatten().filter(|&b| b > DOWNLOADS_MAX) else { return };
        let label = tilde(&dir);
        let argv: Vec<String> = settings::FILE_MANAGER.iter().map(|s| s.to_string()).chain([dir]).collect();
        notifySend::notify_send("Cleanup", "trash", &size_text(bytes), vec![(1, label, argv)]);
    });
}

/// Whether Downloads is yet to be checked this boot, marking it checked. The kernel's boot id is
/// kept in the state dir, so neither a restarted shell nor a new login checks again.
fn first_start_of_boot() -> bool {
    let Ok(boot) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") else { return false };
    let path = format!("{}/flurry/downloadsChecked", xdg::state_dir());
    if std::fs::read_to_string(&path).is_ok_and(|s| s == boot) {
        return false;
    }
    if let Some(dir) = Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // unmarked, every restart would check again: rather not at all
    if let Err(e) = xdg::write_atomic(&path, boot.as_bytes(), 0o644) {
        eprintln!("flurry: {path}: {e}");
        return false;
    }
    true
}

/// Sends the Sync reminder if it's due, then sleeps until the next deadline.
fn check() {
    let now = time::now_secs();
    if sync_due().is_some_and(|t| t <= now) {
        send_sync();
    }
    let next = sync_due().filter(|&t| t > now);
    // replaced: the old one (maybe the one firing now) is cancelled
    NEXT.with(|n| *n.borrow_mut() = next.and_then(|t| time::at_wall(t, || runtime::idle_once(check))));
}

fn send_sync() {
    let id = notifd::send_local("Sync", "refresh", "", &[("1".into(), "Sync".into())], |action| {
        if action != "1" {
            return;
        }
        runtime::spawn(async {
            if process::status(settings::SYNC_COMMAND).await != Some(0) {
                return;
            }
            runtime::blocking(|| {
                let path = last_sync_path();
                if let Some(dir) = Path::new(&path).parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Err(e) = xdg::write_atomic(&path, (time::now_secs() * 1000).to_string().as_bytes(), 0o644) {
                    eprintln!("flurry: {path}: {e}");
                }
            })
            .await;
            // the next one is a week out now
            runtime::idle_once(check);
        });
    });
    SYNC_NOTE.with(|n| n.set(Some((id, time::now_secs()))));
}

/// The size of everything under `p` (`du -sb`).
fn size(p: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(p) else { return 0 };
    let mut total = meta.len();
    if meta.is_dir()
        && let Ok(rd) = std::fs::read_dir(p)
    {
        for e in rd.flatten() {
            total += size(&e.path());
        }
    }
    total
}

/// `bytes` in SI units, one decimal under 10 ("1.0GB", "12GB", "340MB"): numbers and unit symbols
/// read the same in any language.
fn size_text(bytes: u64) -> String {
    let units = [("GB", 1e9), ("MB", 1e6), ("kB", 1e3)];
    let b = bytes as f64;
    let (unit, scale) = units.into_iter().find(|&(_, s)| b >= s).unwrap_or(("B", 1.0));
    let v = b / scale;
    if v < 10.0 && scale > 1.0 { format!("{v:.1}{unit}") } else { format!("{v:.0}{unit}") }
}

/// `path` with the home directory shown as ~.
fn tilde(path: &str) -> String {
    let home = xdg::home_dir();
    match path.strip_prefix(home.trim_end_matches('/')) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::size_text;

    #[test]
    fn sizes() {
        assert_eq!(size_text(1_000_000_000), "1.0GB");
        assert_eq!(size_text(12_400_000_000), "12GB");
        assert_eq!(size_text(340_000_000), "340MB");
        assert_eq!(size_text(999), "999B");
    }
}
