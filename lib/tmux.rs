// tmux sessions, local and on settings::TMUX_HOSTS (over ssh), for the launcher.

use std::cell::RefCell;

use crate::lib::apps::{fuzzy, launch, shell_line};
use crate::lib::process::output;
use crate::settings::{TERMINAL, TMUX_HOSTS};
use crate::ui::runtime;

/// `host`: None is local.
#[derive(Clone)]
pub struct Session {
    pub host: Option<&'static str>,
    pub name: String,
}

thread_local! {
    /// per source (local, then TMUX_HOSTS): its session names, and whether a query is in flight
    static SOURCES: RefCell<Vec<(Vec<String>, bool)>> = RefCell::new(vec![Default::default(); TMUX_HOSTS.len() + 1]);
}

fn host(i: usize) -> Option<&'static str> {
    i.checked_sub(1).map(|h| TMUX_HOSTS[h])
}

/// Re-lists every source not already being queried; `changed` runs when one's list changes.
pub fn refresh(changed: fn()) {
    for i in 0..=TMUX_HOSTS.len() {
        if SOURCES.with(|s| std::mem::replace(&mut s.borrow_mut()[i].1, true)) {
            continue;
        }
        runtime::spawn(async move {
            let out = match host(i) {
                None => output(&["tmux", "list-sessions", "-F", "#{session_name}"], None).await,
                // BatchMode: a key whose passphrase isn't in the agent yet fails instead of prompting
                Some(h) => {
                    let mut argv = vec!["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=3"];
                    // multiplexing private to these queries: the first opens a master lingering 10 minutes,
                    // later ones reuse it (no handshake). Not in ssh config: an interactive ssh riding a
                    // master would lose its tty-only RemoteForwards. -E: the detached master logs nowhere.
                    let path = crate::lib::xdg::runtime_dir().map(|d| format!("ControlPath={d}/flurry-ssh-%C"));
                    if let Some(p) = &path {
                        argv.extend(["-o", "ControlMaster=auto", "-o", p, "-o", "ControlPersist=10m", "-E", "/dev/null"]);
                    }
                    argv.extend([h, "tmux list-sessions -F '#{session_name}'"]);
                    output(&argv, None).await
                }
            };
            // no server, tmux missing, host unreachable: no sessions
            let names: Vec<String> = out.filter(|o| o.code == 0).map(|o| o.stdout.lines().map(Into::into).collect()).unwrap_or_default();
            let diff = SOURCES.with(|s| {
                let s = &mut s.borrow_mut()[i];
                s.1 = false;
                s.0 != names && {
                    s.0 = names;
                    true
                }
            });
            if diff {
                changed();
            }
        });
    }
}

/// Matches scored like apps: the name counts 4x, the host ("tmux" locally) once.
pub fn query(term: &str) -> Vec<(i32, Session)> {
    SOURCES.with(|s| {
        let s = s.borrow();
        let mut hits = Vec::new();
        for (i, (names, _)) in s.iter().enumerate() {
            let host = host(i);
            let h = fuzzy(term, host.unwrap_or("tmux"));
            for n in names {
                let score = fuzzy(term, n) * 4 + h;
                if score > 0 {
                    hits.push((score, Session { host, name: n.clone() }));
                }
            }
        }
        hits
    })
}

/// Opens the terminal setting attached to `s` (`=`: exact name). A remote one runs `ssh -t` there,
/// so a passphrase is asked in the terminal.
pub fn attach(s: &Session) {
    let tmux = ["tmux".into(), "attach".into(), "-t".into(), format!("={}", s.name)];
    let mut argv: Vec<String> = TERMINAL.iter().map(|a| a.to_string()).collect();
    match s.host {
        None => argv.extend(tmux),
        Some(h) => argv.extend(["ssh".into(), "-t".into(), h.into(), shell_line(&tmux)]),
    }
    launch(&argv);
}
