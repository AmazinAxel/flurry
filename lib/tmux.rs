// tmux sessions, local and on settings::TMUX_HOSTS (over ssh), for the launcher.

use std::cell::RefCell;
use std::os::unix::fs::FileTypeExt;
use std::rc::Rc;
use std::sync::LazyLock;

use crate::lib::apps::{launch, shell_line, starts_with_ci};
use crate::lib::process::output;
use crate::settings::{TERMINAL, TMUX_HOSTS};
use crate::ui::runtime;

/// `host`: None is local.
#[derive(Clone)]
pub struct Session {
    pub host: Option<&'static str>,
    pub name: Rc<str>,
}

thread_local! {
    /// per source (local, then TMUX_HOSTS): its session names, and whether a query is in flight
    static SOURCES: RefCell<Vec<(Vec<Rc<str>>, bool)>> = RefCell::new(vec![Default::default(); TMUX_HOSTS.len() + 1]);
}

/// The local server's default socket (tmux's own path rule): while it's missing there is no server,
/// and no `tmux` needs to run to say so.
static SOCKET: LazyLock<(String, u32)> = LazyLock::new(|| {
    let dir = std::env::var("TMUX_TMPDIR").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/tmp".into());
    let uid = unsafe { libc::getuid() };
    (format!("{}/tmux-{uid}", dir.trim_end_matches('/')), uid)
});

/// The socket exists, in a dir only we own and can enter (like tmux's own check).
fn server_socket() -> bool {
    use std::os::unix::fs::MetadataExt;
    let (dir, uid) = &*SOCKET;
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == *uid && m.mode() & 0o077 == 0)
        && std::fs::symlink_metadata(format!("{dir}/default")).is_ok_and(|m| m.file_type().is_socket())
}

/// ssh multiplexing private to these queries: the first opens a master lingering a minute, later
/// ones reuse it (no handshake). Not longer: its keepalives hold the Wi-Fi radio awake, and some hosts
/// won't suspend with a login open; the lists stay, so a show after that waits for nothing.
/// Not in ssh config: an interactive ssh riding a master would lose its tty-only RemoteForwards.
/// `-E`: the detached master logs nowhere. No runtime dir: no multiplexing.
static CONTROL_PATH: LazyLock<Option<String>> = LazyLock::new(|| crate::lib::xdg::runtime_dir().map(|d| format!("ControlPath={d}/flurry-ssh-%C")));

fn host(i: usize) -> Option<&'static str> {
    i.checked_sub(1).map(|h| TMUX_HOSTS[h])
}

/// Bounds on what a (remote) host lists.
const MAX_NAME: usize = 256;
const MAX_SESSIONS: usize = 256;

/// None: the host is out of reach (asleep, say).
async fn list(host: Option<&'static str>) -> Option<Vec<Rc<str>>> {
    let out = match host {
        None if !server_socket() => None,
        None => output(&["tmux", "list-sessions", "-F", "#{session_name}"], None).await,
        // BatchMode: a key whose passphrase isn't in the agent yet fails instead of prompting.
        // -P: a tag, so that ssh_config can tell a look from a login (`Match !tagged flurry-list`
        // around what wakes a sleeping host)
        Some(h) => {
            let mut argv = Vec::with_capacity(18);
            argv.extend(["ssh", "-P", "flurry-list", "-o", "BatchMode=yes", "-o", "ConnectTimeout=3"]);
            if let Some(p) = &*CONTROL_PATH {
                argv.extend(["-o", "ControlMaster=auto", "-o", p, "-o", "ControlPersist=1m", "-E", "/dev/null"]);
            }
            argv.extend([h, "tmux list-sessions -F '#{session_name}'"]);
            // 255 is ssh's own: no connection
            Some(output(&argv, None).await.filter(|o| o.code != 255)?)
        }
    };
    // no server, tmux missing: no sessions
    // a remote host names its own sessions: one hiding characters (bidi, zero-width) to pass for
    // another isn't listed
    let shown = |l: &&str| !l.is_empty() && l.len() <= MAX_NAME && !l.chars().any(crate::lib::sanitize::hidden);
    Some(out.filter(|o| o.code == 0).map(|o| o.stdout.lines().filter(shown).take(MAX_SESSIONS).map(Rc::from).collect()).unwrap_or_default())
}

/// Re-lists every source not already being queried; `changed` (non-capturing) runs once on idle
/// after lists changed, however many replies landed in the same loop pass. One out of reach keeps its
/// last list: picking a session there connects, and wakes it where ssh_config says so.
pub fn refresh<F: FnOnce() + Copy + 'static>(changed: F) {
    for i in 0..=TMUX_HOSTS.len() {
        if SOURCES.with(|s| std::mem::replace(&mut s.borrow_mut()[i].1, true)) {
            continue;
        }
        runtime::spawn(async move {
            let names = list(host(i)).await;
            let diff = SOURCES.with(|s| {
                let s = &mut s.borrow_mut()[i];
                s.1 = false;
                names.filter(|n| s.0 != *n).is_some_and(|n| {
                    s.0 = n;
                    true
                })
            });
            if diff {
                runtime::idle_once(changed);
            }
        });
    }
}

/// A session matches by prefix of its name or of its shown "host: name" (local: "tmux: name");
/// a remote one also as "tmux: name", so "tmux" lists every host's sessions.
fn matches(host: Option<&str>, name: &str, term: &str) -> bool {
    starts_with_ci(name, term) || [Some("tmux"), host].into_iter().flatten().any(|w| joined_starts_with_ci(&[w, ": ", name], term))
}

/// `starts_with_ci(&parts.concat(), term)` without building the string (per session, per keystroke).
fn joined_starts_with_ci(parts: &[&str], term: &str) -> bool {
    let mut t = term.as_bytes();
    for p in parts {
        let n = t.len().min(p.len());
        if !p.as_bytes()[..n].eq_ignore_ascii_case(&t[..n]) {
            return false;
        }
        t = &t[n..];
    }
    t.is_empty()
}

/// Hands each session matching `term` to `hit`.
pub fn query(term: &str, mut hit: impl FnMut(Session)) {
    SOURCES.with(|s| {
        for (i, (names, _)) in s.borrow().iter().enumerate().filter(|(_, (n, _))| !n.is_empty()) {
            for n in names.iter().filter(|n| matches(host(i), n, term)) {
                hit(Session { host: host(i), name: n.clone() });
            }
        }
    });
}

/// Opens the terminal setting attached to `s` (`=`: exact name). A remote one runs `ssh -t` there,
/// so a passphrase is asked in the terminal.
pub fn attach(s: &Session) {
    let tmux = ["tmux".into(), "attach".into(), "-t".into(), format!("={}", s.name)];
    let mut argv: Vec<String> = Vec::with_capacity(TERMINAL.len() + 4);
    argv.extend(TERMINAL.iter().map(|a| a.to_string()));
    match s.host {
        None => argv.extend(tmux),
        Some(h) => argv.extend(["ssh".into(), "-t".into(), h.into(), shell_line(&tmux)]),
    }
    launch(&argv);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_shown_name() {
        assert!(matches(None, "work", "WO"));
        assert!(matches(None, "work", "tmux: w"));
        assert!(matches(Some("box"), "work", "box: work"));
        assert!(matches(Some("box"), "work", "tm"));
        assert!(!matches(Some("box"), "work", "box: works"));
        assert!(!matches(None, "work", "box"));
    }
}
