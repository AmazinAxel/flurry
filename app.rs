#![allow(non_snake_case, special_module_name)]
#![allow(clippy::type_complexity, clippy::module_inception)]

mod lib;
mod settings;
mod ui;
mod widgets;

use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use lib::{mediaPlayer, menuState, streamingMode::streaming_mode, xdg};
use ui::{runtime, window};
use widgets::{clipboard, focus, lockscreen::lockscreen, notifications::notifications as notifs, record::service, sideview, status};

/// Requests from sway keybinds (`nop flurry <cmd> [arg]`).
fn request(cmd: &str, arg: Option<&str>) {
    // locked: nothing may open behind (or over) the lock screen
    if (lockscreen::locked().peek() || ui::wayland::is_locking()) && !matches!(cmd, "lock" | "media" | "mpris" | "brightness" | "volume" | "dim") {
        return;
    }
    match cmd {
        "toggle" => {
            if let Some(w) = arg {
                window::toggle(w);
            }
        }
        "hideNotif" => notifs::clear_oldest_notification(),
        "randomWallpaper" => lib::wallpaper::random_wallpaper(),
        "lock" => lockscreen::lock_screen(),
        "invokeOldestNotif" => notifs::invoke_oldest_notification(arg.and_then(|a| a.parse().ok()).unwrap_or(0)),
        "toggleSideviewSize" => sideview::toggle_sideview_size(),
        "sideview" => sideview::show_page(arg.unwrap_or("")),
        "closeSideview" => sideview::close_sideview(),
        "hideSideview" => sideview::hide_sideview(),
        "toggleSideview" => sideview::toggle_sideview(),
        "toggleSideviewFocus" => sideview::toggle_sideview_focus(),
        "record" => {
            if service::is_rec().peek() {
                service::stop_rec();
            } else {
                window::toggle("recordMenu");
            }
        }
        "media" => match arg.unwrap_or("") {
            "next" => mediaPlayer::upd_track(true),
            "prev" => mediaPlayer::upd_track(false),
            "toggle" => mediaPlayer::play_pause(),
            "nextPlaylist" => mediaPlayer::chng_playlist(true),
            "prevPlaylist" => mediaPlayer::chng_playlist(false),
            "volUp" => mediaPlayer::step_volume(true),
            "volDown" => mediaPlayer::step_volume(false),
            _ => {}
        },
        "brightness" => lib::brightness::step(arg == Some("up")),
        "volume" => {
            let delta = match arg {
                Some("up") => Some(lib::audio::VOLUME_STEP),
                Some("down") => Some(-lib::audio::VOLUME_STEP),
                Some("mute") => None,
                _ => return,
            };
            if !lib::audio::step_volume(delta) {
                widgets::osd::osd::show_volume();
            }
        }
        "dim" => lib::colorScheme::toggle_dim(),
        "theme" => lib::colorScheme::toggle_theme(),
        "screenshot" => widgets::screenshot::screenshot(false),
        "colorPicker" => widgets::screenshot::screenshot(true),
        "terminal" => lib::sway::open_terminal(arg.unwrap_or("")),
        // + | - | move+ | move-
        "workspace" => {
            let a = arg.unwrap_or("");
            lib::sway::step_workspace(widgets::workspaces::focused().peek(), a.ends_with('+'), a.starts_with("move"));
        }
        "mpris" => match arg {
            Some("toggle") => status::modules::mpris::control("PlayPause"),
            Some("next") => status::modules::mpris::control("Next"),
            Some("prev") => status::modules::mpris::control("Previous"),
            _ => {}
        },
        "toggleStatus" => menuState::toggle_menu("status"),
        "toggleCalendar" => menuState::toggle_menu("calendar"),
        "toggleBluetooth" => menuState::toggle_menu("bluetooth"),
        "toggleWifi" => menuState::toggle_menu("wifi"),
        "closeMenu" => menuState::close_menu(),
        "toggleStreamingMode" => streaming_mode().set(!streaming_mode().peek()),
        "toggleFocus" => focus::toggle_focus(),
        "cancelBreak" => focus::cancel_break(),
        _ => {}
    }
}

/// Exits if another shell already holds the lock (held for life).
fn single_instance() {
    let Some(dir) = xdg::runtime_dir() else {
        eprintln!("flurry: no XDG_RUNTIME_DIR: no single-instance guard");
        return;
    };
    let lock = std::fs::OpenOptions::new().write(true).create(true).mode(0o600).open(format!("{dir}/flurry.lock"));
    match lock {
        Ok(f) if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 => std::mem::forget(f),
        // the only exit 0 (RestartPreventExitStatus=0): nothing is locked or locking yet here
        Ok(_) => std::process::exit(0),
        Err(e) => eprintln!("flurry: lock file: {e}"),
    }
}

/// Sway keybinds `nop flurry <cmd> [arg]` arrive as binding events: no process per keypress.
fn serve_bindings() {
    lib::sway::subscribe(&["binding"], |e| {
        if let Some(line) = e.get("binding").get("command").str().and_then(parse_request) {
            request(line.0, line.1);
        }
    });
}

/// `nop flurry sideview plan b`: the command, then everything after it as one argument.
fn parse_request(line: &str) -> Option<(&str, Option<&str>)> {
    let rest = line.trim().strip_prefix("nop")?.trim_start().strip_prefix("flurry ")?.trim();
    Some(match rest.split_once(' ') {
        Some((cmd, arg)) => (cmd, Some(arg.trim())),
        None => (rest, None),
    })
}

fn main() {
    // passwords and passphrases pass through here: no core dumps, no same-user ptrace/proc/mem
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    // gpg-agent runs this binary as pinentry-flurry: forward to the running shell, no Wayland
    if std::env::args_os().next().is_some_and(|a| a.to_string_lossy().ends_with("pinentry-flurry")) {
        widgets::pinentry::client();
    }
    // weekday and month names (strftime) in the user's language: libc starts in the C locale
    unsafe {
        libc::setlocale(libc::LC_TIME, c"".as_ptr());
    }
    // big temporaries (paint layers, decodes) straight from/back to the kernel: glibc's adaptive
    // threshold otherwise moves them onto the heap after the first free, where they stay resident
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20); // blur buffers are ~3MB per card header
    }
    single_instance();
    if !ui::wayland::connect() {
        eprintln!("flurry: cannot connect to the Wayland display");
        std::process::exit(1);
    }

    // first frame: wallpaper
    lib::time::start();
    lib::wallpaper::random_wallpaper();
    lib::wallpaper::wallpaper_window();
    focus::focus_menu();
    sideview::sideview();
    clipboard::clipboard::clipboard();
    clipboard::compress::compress_window();
    clipboard::compress::compress_progress();
    clipboard::compress::expire_outputs(); // left by an earlier run
    widgets::record::record::record_menu();
    focus::focus_task();
    widgets::osd::osd::osd();
    widgets::powermenu::powermenu::powermenu();
    lib::menuWindow::menu_window();
    widgets::workspaces::workspaces();
    notifs::notifications();
    widgets::launcher::launcher::launcher();
    widgets::pass::pass::pass();
    widgets::pass::passSave::pass_save();
    widgets::pinentry::pinentry();
    // before the bindings: the first request already opens on the focused output
    lib::sway::track_focused_output();
    serve_bindings();

    // services once the first frame has gone out: it never waits on them
    let start = || {
        lib::logind::start();
        lockscreen::start();
        if lockscreen::was_locked() {
            lockscreen::relock(); // restarted while locked: lock again, retrying until it holds
        }
        lib::notifd::start();
        lib::battery::start();
        lib::bluetooth::start();
        lib::audio::start();
        lib::iwd::start();
        lib::wired::start();
        status::quicksettings::sound::start();
        status::bluetooth::start();
        status::network::start();
        status::modules::mpris::start();
        lib::sway::watch_terminal();
        lib::brightness::monitor();
        service::start();
        lib::apps::reload();
        lib::reminders::start();
        service::start_clipping_service();
        lib::warm::start();
        unsafe { libc::malloc_trim(0) };
    };
    match window::get("wallpaper") {
        Some(w) => w.after_commit(start),
        None => runtime::idle(start),
    }
    runtime::run();
}

#[cfg(test)]
mod tests {
    use super::parse_request;

    #[test]
    fn request_splits_at_first_space() {
        assert_eq!(parse_request("nop flurry launcher"), Some(("launcher", None)));
        assert_eq!(parse_request("nop  flurry sideview  plan b "), Some(("sideview", Some("plan b"))));
        assert_eq!(parse_request("nop other launcher"), None);
        assert_eq!(parse_request("exec flurry launcher"), None);
    }
}
