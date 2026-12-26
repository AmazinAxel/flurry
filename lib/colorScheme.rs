// The portal's color scheme, mirrored into the night light temperature (wl-gammarelay), and the
// theme toggle that sets it.

use crate::lib::dbus::{self, SignalFilter, method, set_prop};
use crate::lib::xdg;
use crate::settings;
use crate::ui::runtime;
use crate::ui::state::global_state;

global_state! {
    pub fn dark() -> bool = true;
}

/// Mirrors dark/light mode into the night light temperature.
fn apply_color_scheme(dark_mode: bool) {
    dark().set(dark_mode);
    if let Some((d, l)) = settings::NIGHT_LIGHT
        && let Some(bus) = dbus::session()
    {
        let k = (if dark_mode { d } else { l }).min(u16::MAX as u32) as u16;
        let mut m = set_prop("rs.wl-gammarelay", "/", "rs.wl.gammarelay", "Temperature", k);
        m.set_auto_start(false);
        bus.send(m);
    }
}

/// Through busctl: the portal refuses callers whose /proc/<pid>/root it can't open, which an undumpable
/// process's (main's prctl) is.
fn read_scheme() {
    const ARGV: [&str; 9] = [
        "busctl",
        "--user",
        "call",
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
        "ReadOne",
        "ss",
        "org.freedesktop.appearance",
    ];
    crate::ui::runtime::spawn(async {
        let out = crate::lib::process::exec(&[&ARGV[..], &["color-scheme"]].concat()).await;
        // no answer (no portal yet) changes nothing: SettingChanged follows
        if let Some(dark_mode) = out.ok().and_then(|o| parse_scheme(&o)) {
            apply_color_scheme(dark_mode);
        }
    });
}

/// busctl's `v u N`: 1 is prefer dark.
fn parse_scheme(out: &str) -> Option<bool> {
    out.strip_prefix("v u ")?.trim().parse::<u32>().ok().map(|v| v == 1)
}

thread_local! {
    /// flurry owns the dim: no read per press, reapplied when wl-gammarelay (re)appears
    static DIMMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LINKS: std::rc::Rc<runtime::Queue> = std::rc::Rc::default();
}

fn apply_dim() {
    let Some(bus) = dbus::session() else { return };
    let mut m = set_prop("rs.wl-gammarelay", "/", "rs.wl.gammarelay", "Brightness", if DIMMED.get() { 0.4 } else { 1.0 });
    m.set_auto_start(false);
    bus.send(m);
}

pub fn dimmed() -> bool {
    DIMMED.get()
}

/// The night dim, below the lowest backlight level: wl-gammarelay's Brightness at 40%.
pub fn set_dim(on: bool) {
    if DIMMED.replace(on) == on {
        return;
    }
    apply_dim();
}

/// GVariant `a{smv}` of string values: dconf's change set for `ca.desrt.dconf.Writer.Change`.
fn dconf_changeset(kv: &[(&str, &str)]) -> Vec<u8> {
    // framing offsets, each in the smallest size that addresses the whole container
    fn frame(body: &mut Vec<u8>, ends: &[usize]) {
        let size = [1usize, 2, 4, 8].into_iter().find(|&s| s == 8 || body.len() + ends.len() * s < (1usize << (8 * s))).unwrap_or(8);
        for &e in ends {
            body.extend_from_slice(&e.to_le_bytes()[..size]);
        }
    }
    let pad = |b: &mut Vec<u8>| b.resize(b.len().next_multiple_of(8), 0);
    let mut out = vec![];
    let mut ends = vec![];
    for (k, v) in kv {
        let mut e = [k.as_bytes(), b"\0"].concat();
        let key_end = e.len();
        pad(&mut e);
        // Just(v): the variant (value, 0, its type) then the maybe's 0
        e.extend_from_slice(v.as_bytes());
        e.extend_from_slice(b"\0\0s\0");
        frame(&mut e, &[key_end]);
        pad(&mut out);
        out.extend_from_slice(&e);
        ends.push(out.len());
    }
    frame(&mut out, &ends);
    out
}

/// `nop flurry theme`: flips dark/light: the GNOME color scheme and GTK theme (dconf), GTK 4's
/// gtk.css symlink, and SIGUSR1 (dark) / SIGUSR2 (light) to the THEME units (foot's convention).
pub fn toggle_theme() {
    let Some((dark_theme, light_theme, dir, units)) = settings::THEME else { return };
    let dark_mode = !dark().peek();
    apply_color_scheme(dark_mode);
    let theme = if dark_mode { dark_theme } else { light_theme };
    if let Some(bus) = dbus::session() {
        const IFACE: &str = "/org/gnome/desktop/interface/";
        let set = dconf_changeset(&[(&format!("{IFACE}color-scheme"), if dark_mode { "prefer-dark" } else { "prefer-light" }), (&format!("{IFACE}gtk-theme"), theme)]);
        bus.send(method("ca.desrt.dconf", "/ca/desrt/dconf/Writer/user", "ca.desrt.dconf.Writer", "Change").append1(set));
        let sig = if dark_mode { libc::SIGUSR1 } else { libc::SIGUSR2 };
        for u in units {
            bus.send(method("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "KillUnit").append3(*u, "main", sig));
        }
    }
    // GTK 4 takes its theme from gtk.css only; swapped in atomically, off the loop (a busy disk), one
    // at a time and for the theme by then
    runtime::spawn(async move {
        let links = LINKS.with(Clone::clone);
        let _turn = links.lock().await;
        let theme = if dark().peek() { dark_theme } else { light_theme };
        runtime::blocking(move || {
            let css = format!("{}/gtk-4.0/gtk.css", xdg::config_dir());
            let tmp = format!("{css}.flurry");
            let _ = std::fs::remove_file(&tmp);
            if let Err(e) = std::os::unix::fs::symlink(format!("{dir}/{theme}/gtk-4.0/gtk.css"), &tmp).and_then(|_| std::fs::rename(&tmp, &css)) {
                eprintln!("flurry: {css}: {e}");
            }
        })
        .await;
    });
}

pub fn start() {
    let Some(bus) = dbus::session() else { return };
    bus.subscribe(
        SignalFilter {
            sender: Some("org.freedesktop.portal.Desktop".into()),
            interface: Some("org.freedesktop.portal.Settings".into()),
            member: Some("SettingChanged".into()),
            arg0: Some("org.freedesktop.appearance".into()),
            ..Default::default()
        },
        |m| {
            if let Ok((_, key, v)) = m.read3::<&str, &str, dbus::Variant<Box<dyn dbus::RefArg>>>()
                && key == "color-scheme"
            {
                apply_color_scheme(v.0.as_u64() == Some(1));
            }
        },
    );
    read_scheme();
    bus.watch_name(
        "rs.wl-gammarelay",
        || {
            apply_color_scheme(dark().peek());
            apply_dim();
        },
        || {},
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn scheme_from_busctl() {
        assert_eq!(super::parse_scheme("v u 1"), Some(true));
        assert_eq!(super::parse_scheme("v u 2"), Some(false));
        assert_eq!(super::parse_scheme(""), None);
    }

    #[test]
    fn dconf_changeset_layout() {
        // a{smv} {"/a": Just(<"b">)}: "/a\0", pad to 8, "b\0\0s\0", key end 3; array end 14
        assert_eq!(super::dconf_changeset(&[("/a", "b")]), b"/a\0\0\0\0\0\0b\0\0s\0\x03\x0e");
        if let Ok(k) = std::env::var("FLURRY_DCONF_TEST") {
            println!("{:?}", super::dconf_changeset(&[(&k, "x"), (&format!("{k}2"), "yy")]));
        }
    }
}
