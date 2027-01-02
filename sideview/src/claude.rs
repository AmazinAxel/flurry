// The `flurry:claude` page: a local chat (claude/index.html) backed by Claude Code in print mode on
// the user's subscription. The page talks to the web process through console messages
// (\u{1}claude:user <parts>, \u{1}claude:stop, \u{1}claude:new, \u{1}claude:fast / full, \u{1}open:<url>),
// and its output lines go back as data: window.__claude([<line as a JSON string>, ...]).
// Claude Code never runs in the web process (a page exploit would hold its credentials): the web
// side's `Link` passes the page's requests as commands over a socket to the broker's `Service`
// (sideview/src/broker.rs, outside the web sandbox), which builds the stream-json input itself
// from validated parts and runs `claude` in a sandbox of its own (package.nix).
// std + libc only: flurry's Cargo.toml also builds it as a test target (CI can't build Servo).
#![cfg_attr(test, allow(dead_code))]

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub const URL: &str = "flurry:claude";

const SYSTEM: &str = r#"Caveman, fewest words, every reply. No articles, "I", filler, hedges, praise. Not: "The sky looks blue because air scatters short wavelengths more." But: "Air scatters blue most."
Think full, talk small: keep cause, caveat, disagreement; wrong premise → say so. Answer first. Default 1 line, cap 3 unless detail asked; asked → full, still terse.
No headers, bold, lists, tables, recap, offers, unless asked. Unsure → say so, never invent.
Code, numbers, names, errors exact, in fenced blocks. Math LaTeX: $...$, $$...$$."#;

/// Private to the user: never a shared directory like /tmp.
fn dir() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|run| std::path::PathBuf::from(run).join("flurry-claude"))
}

/// A JSON string literal as JSON.stringify writes it: no raw control characters or newlines.
fn json_literal(s: &str) -> Option<&str> {
    let mut it = s.strip_prefix('"')?.strip_suffix('"')?.chars();
    while let Some(c) = it.next() {
        match c {
            '"' | '\0'..='\x1f' => return None,
            '\\' => match it.next()? {
                '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => {}
                'u' => {
                    for _ in 0..4 {
                        if !it.next()?.is_ascii_hexdigit() {
                            return None;
                        }
                    }
                }
                _ => return None,
            },
            _ => {}
        }
    }
    Some(s)
}

/// The page's `claude:user` payload: ` img:<type>:<base64>` parts, then an optional
/// ` text:<JSON string>`, as one stream-json user message.
pub fn user_message(mut parts: &str) -> Option<String> {
    let mut content = vec![];
    while let Some(rest) = parts.strip_prefix(" img:") {
        let (part, next) = rest.split_at(rest.find(' ').unwrap_or(rest.len()));
        let (mime, data) = part.split_once(':')?;
        let ok_mime = matches!(mime, "image/png" | "image/jpeg" | "image/gif" | "image/webp");
        let ok_data = !data.is_empty() && data.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=');
        if !ok_mime || !ok_data {
            return None;
        }
        content.push(format!(r#"{{"type":"image","source":{{"type":"base64","media_type":"{mime}","data":"{data}"}}}}"#));
        parts = next;
    }
    if let Some(text) = parts.strip_prefix(" text:") {
        content.push(format!(r#"{{"type":"text","text":{}}}"#, json_literal(text)?));
    } else if !parts.is_empty() {
        return None;
    }
    if content.is_empty() {
        return None;
    }
    Some(format!(r#"{{"type":"user","message":{{"role":"user","content":[{}]}}}}"#, content.join(",")))
}

/// `s` as a JSON (and JS) string literal.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Where `claude` is: $PATH, then the user profiles (the service PATH may lack them).
fn find_bin() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let user = std::env::var("USER").unwrap_or_default();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let profiles =
        [Some(PathBuf::from(format!("/etc/profiles/per-user/{user}/bin"))), home.as_ref().map(|h| h.join(".nix-profile/bin")), home.map(|h| h.join(".local/bin"))];
    std::env::split_paths(&path)
        .chain(profiles.into_iter().flatten())
        .map(|d| d.join("claude"))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// How the broker starts Claude Code: `script <claude> <args...>` (the sandbox launcher), with
/// the seccomp filter for bwrap at fd 4.
pub struct Sandbox {
    pub script: PathBuf,
    pub seccomp: fn() -> std::io::Result<OwnedFd>,
    pub net: fn() -> std::io::Result<Net>,
}

type Start = Box<dyn FnOnce() -> std::io::Result<Box<dyn std::any::Any + Send>>>;

/// The sandbox's network: `enter` runs in the child, `start` here after it; what that gives is
/// kept while Claude Code runs.
pub struct Net {
    pub enter: Box<dyn FnMut() -> std::io::Result<()> + Send + Sync>,
    pub start: Start,
}

type Spawned = ((Child, ChildStdin, ChildStdout), Option<Box<dyn std::any::Any + Send>>);

#[derive(Default)]
pub struct Chat {
    /// None: `claude` runs as is (debug builds' in-process service)
    pub sandbox: Option<Sandbox>,
    proc: Option<(Child, ChildStdin, ChildStdout)>,
    /// its network (`Net::start`)
    net: Option<Box<dyn std::any::Any + Send>>,
    buf: Vec<u8>,
    /// input not yet taken by Claude Code from `sent` on (stdin is nonblocking: a big image must
    /// not stall the panel); emptied once all of it went
    out: Vec<u8>,
    sent: usize,
    /// found once, looked up again only if it stops working
    bin: Option<PathBuf>,
    /// where it runs (and keeps its sessions): `dir()` unless set (tests)
    cwd: Option<PathBuf>,
    stops: u32,
    /// Opus at medium effort; else (the default) Fast: Sonnet at low effort
    full: bool,
}

impl Chat {
    pub fn fd(&self) -> RawFd {
        self.proc.as_ref().map_or(-1, |(_, _, out)| out.as_raw_fd())
    }

    /// Claude Code's stdin while input waits for room in the pipe, else -1 (ignored by poll).
    pub fn write_fd(&self) -> RawFd {
        match &self.proc {
            Some((_, stdin, _)) if !self.out.is_empty() => stdin.as_raw_fd(),
            _ => -1,
        }
    }

    fn spawn(&mut self) -> Option<(Child, ChildStdin, ChildStdout)> {
        let cwd = self.cwd.clone().or_else(dir)?;
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&cwd);
        if self.bin.is_none() {
            self.bin = find_bin();
        }
        let Some((proc, net)) = Self::spawn_bin(self.bin.as_ref()?, &cwd, self.full, self.sandbox.as_ref()) else {
            self.bin = None; // gone since: looked up again next time
            return None;
        };
        self.net = net;
        Some(proc)
    }

    fn spawn_bin(bin: &Path, cwd: &Path, full: bool, sandbox: Option<&Sandbox>) -> Option<Spawned> {
        let mut cmd = match sandbox {
            Some(s) => {
                let mut c = Command::new(&s.script);
                c.arg(bin);
                c
            }
            None => Command::new(bin),
        };
        // at 10 or above: the dup2 onto 4 below can't clobber it
        let filter = match sandbox {
            Some(s) => {
                let fd = (s.seccomp)().ok()?;
                let hi = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
                if hi < 0 {
                    return None;
                }
                Some(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(hi) })
            }
            None => None,
        };
        let filter_fd = filter.as_ref().map_or(-1, |f| f.as_raw_fd());
        let (mut enter, start) = match sandbox {
            Some(s) => (s.net)().ok().map(|n| (Some(n.enter), Some(n.start)))?,
            None => (None, None),
        };
        // dies with the helper, however that goes
        unsafe {
            cmd.pre_exec(move || {
                if let Some(enter) = &mut enter {
                    enter()?;
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if filter_fd >= 0 && libc::dup2(filter_fd, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            // for short questions: no user settings, CLAUDE.md, hooks, claude.ai connectors or default
            // system prompt, so the first turn costs ~650 tokens, not ~38000;
            // sessions are saved under this cwd, so `claude -c` / `-r` there continues them
            .args(["-p", "--tools", "", "--setting-sources", "", "--strict-mcp-config"])
            .args(if full { ["--model", "opus", "--effort", "medium"] } else { ["--model", "sonnet", "--effort", "low"] })
            // summarized thinking for the status line (billed as thinking already is: no extra tokens)
            // no file reads: an "@/path" in a message attaches that file even without tools, and the
            // login is one (the web process, which may be hostile, writes the messages)
            // (transcripts, with what was pasted, kept a week instead of 30 days)
            .args(["--settings", r#"{"showThinkingSummaries":true,"cleanupPeriodDays":7,"permissions":{"deny":["Read"]}}"#])
            .args(["--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--include-partial-messages"])
            .args(["--system-prompt", SYSTEM])
            // the sandbox launcher binds it and starts there too
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let net = match start.map(|start| start()).transpose() {
            Ok(net) => net,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        };
        let (stdin, stdout) = (child.stdin.take()?, child.stdout.take()?);
        for fd in [stdin.as_raw_fd(), stdout.as_raw_fd()] {
            unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK) };
        }
        Some(((child, stdin, stdout), net))
    }

    /// Starts Claude Code ahead of the first message (the launch is most of the first reply's wait).
    pub fn prewarm(&mut self) {
        if self.proc.is_none() {
            self.proc = self.spawn();
        }
    }

    /// Hands queued input to Claude Code as far as the pipe takes it; false once it can't take any
    /// more ever (gone).
    pub fn flush(&mut self) -> bool {
        let Some((_, stdin, _)) = &mut self.proc else { return false };
        while self.sent < self.out.len() {
            match stdin.write(&self.out[self.sent..]) {
                Ok(n) if n > 0 => self.sent += n,
                // the rest on POLLOUT
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                _ => {
                    // nothing left to poll for
                    self.out.clear();
                    self.sent = 0;
                    return false;
                }
            }
        }
        self.out.clear();
        self.out.shrink_to(KEEP);
        self.sent = 0;
        true
    }

    fn write(&mut self, line: &str) -> bool {
        if self.proc.is_none() {
            return false;
        }
        self.out.extend_from_slice(line.as_bytes());
        self.out.push(b'\n');
        self.flush()
    }

    /// One stream-json user message (see `user_message`); the conversation lives in the running
    /// process. One that has died since starts over in a fresh one.
    pub fn send(&mut self, line: &str) -> bool {
        self.prewarm();
        if self.write(line) {
            return true;
        }
        self.reset();
        self.prewarm();
        self.write(line)
    }

    /// Ctrl+C: stops the reply; the conversation stays.
    pub fn interrupt(&mut self) {
        self.stops += 1;
        let line = format!(r#"{{"type":"control_request","request_id":"stop{}","request":{{"subtype":"interrupt"}}}}"#, self.stops);
        self.write(&line);
    }

    /// Ctrl+M on an empty chat: a process of the other mode replaces the running one.
    pub fn set_full(&mut self, full: bool) {
        if self.full != full {
            self.full = full;
            self.reset();
        }
    }

    /// Ctrl+N: the next message starts a fresh process (and conversation).
    pub fn reset(&mut self) {
        if let Some((mut child, _, _)) = self.proc.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.net = None;
        self.buf.clear();
        self.out.clear();
        self.sent = 0;
    }

    /// Complete event lines read so far; an `exit` event once the process is gone.
    pub fn read(&mut self) -> Vec<String> {
        let mut lines = vec![];
        let Some((_, _, out)) = &mut self.proc else { return lines };
        let mut chunk = [0u8; 16384];
        let eof = loop {
            match out.read(&mut chunk) {
                Ok(0) => break true,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break false,
                Err(_) => break true,
            }
        };
        // complete lines only, and one drain for all of them
        let end = self.buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        for line in self.buf[..end].split(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(line);
            let line = line.trim();
            // only what the page renders: text/thinking deltas and the end of a turn
            if line.contains("\"text_delta\"") || line.contains("\"thinking_delta\"") || line.contains("\"type\":\"result\"") {
                lines.push(line.to_string());
            }
        }
        self.buf.drain(..end);
        if eof {
            self.reset();
            lines.push(r#"{"type":"exit"}"#.into());
        }
        lines
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        self.reset();
    }
}

/// A command line from the web process that waits for its newline is never longer: a message of
/// several screenshots in base64 fits.
const MAX_COMMAND: usize = 128 << 20;
/// Read from the web process at a time.
const ROUND: usize = 1 << 20;
/// While this much waits for the web process to read, it gets nothing more done.
const MAX_OUT: usize = 1 << 20;
/// An emptied buffer's room: a pasted image's megabytes aren't held for good.
const KEEP: usize = 64 << 10;
/// What the page shows when there is no Claude Code to talk to.
const NOT_FOUND: &str = r#"{"type":"exit","error":"claude not found"}"#;

/// Bytes waiting for room on a nonblocking socket, from `sent` on; false once it is gone.
fn flush_out(sock: &mut UnixStream, out: &mut Vec<u8>, sent: &mut usize) -> bool {
    while *sent < out.len() {
        match sock.write(&out[*sent..]) {
            Ok(n) if n > 0 => *sent += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return false,
        }
    }
    out.clear();
    out.shrink_to(KEEP);
    *sent = 0;
    true
}

/// Reads what the socket has into `buf`, stopping once it holds more than `max` (the rest stays for
/// the next poll); false at its end (or an error).
fn read_in(sock: &mut UnixStream, buf: &mut Vec<u8>, max: usize) -> bool {
    let mut chunk = [0u8; 65536];
    loop {
        if buf.len() > max {
            return true;
        }
        match sock.read(&mut chunk) {
            Ok(0) => return false,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Complete lines taken out of `buf`.
fn take_lines(buf: &mut Vec<u8>) -> Vec<String> {
    let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let lines = buf[..end].split(|&b| b == b'\n').filter(|l| !l.is_empty()).map(|l| String::from_utf8_lossy(l).into_owned()).collect();
    buf.drain(..end);
    buf.shrink_to(KEEP);
    lines
}

/// The web process's end: the same calls as `Chat`, as commands to the broker (one per line:
/// prewarm, reset, fast, full, stop, user<parts>); Claude Code's lines come back one per line.
pub struct Link {
    sock: Option<UnixStream>,
    buf: Vec<u8>,
    out: Vec<u8>,
    sent: usize,
}

impl Link {
    fn new(sock: UnixStream) -> Self {
        let _ = sock.set_nonblocking(true);
        Self { sock: Some(sock), buf: vec![], out: vec![], sent: 0 }
    }

    /// The broker's socket (FLURRY_CLAUDE_FD, set by the package's launcher). A debug build run on
    /// its own serves itself from a thread instead (unsandboxed: development only); a release
    /// build without the broker has no assistant.
    pub fn open() -> Self {
        let fd = std::env::var("FLURRY_CLAUDE_FD").ok().and_then(|v| v.parse::<RawFd>().ok()).filter(|&fd| fd > 2);
        if let Some(fd) = fd {
            // ours alone from here: no child of a page's process inherits it
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            return Self::new(unsafe { <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(fd) });
        }
        if cfg!(debug_assertions)
            && let Ok((a, b)) = UnixStream::pair()
        {
            std::thread::spawn(move || Service::new(b, Chat::default()).run());
            return Self::new(a);
        }
        Self { sock: None, buf: vec![], out: vec![], sent: 0 }
    }

    pub fn fd(&self) -> RawFd {
        self.sock.as_ref().map_or(-1, |s| s.as_raw_fd())
    }

    /// The socket while commands wait for room, else -1 (ignored by poll).
    pub fn write_fd(&self) -> RawFd {
        if self.out.is_empty() { -1 } else { self.fd() }
    }

    /// False once the broker is gone.
    pub fn flush(&mut self) -> bool {
        let Some(sock) = &mut self.sock else { return false };
        flush_out(sock, &mut self.out, &mut self.sent)
    }

    fn command(&mut self, line: &str) -> bool {
        if self.sock.is_none() {
            return false;
        }
        self.out.extend_from_slice(line.as_bytes());
        self.out.push(b'\n');
        self.flush()
    }

    pub fn prewarm(&mut self) {
        self.command("prewarm");
    }

    pub fn reset(&mut self) {
        self.command("reset");
    }

    pub fn set_full(&mut self, full: bool) {
        self.command(if full { "full" } else { "fast" });
    }

    pub fn interrupt(&mut self) {
        self.command("stop");
    }

    /// The page's `claude:user` payload, checked here too (the broker checks it again and builds
    /// the message); false if it isn't well formed or the broker is gone.
    pub fn send_user(&mut self, parts: &str) -> bool {
        user_message(parts).is_some() && self.command(&format!("user{parts}"))
    }

    /// Claude Code's lines so far; an exit event once the broker is gone.
    pub fn read(&mut self) -> Vec<String> {
        let Some(sock) = &mut self.sock else { return vec![] };
        let open = read_in(sock, &mut self.buf, usize::MAX);
        let mut lines = take_lines(&mut self.buf);
        if !open {
            self.sock = None;
            lines.push(NOT_FOUND.into());
        }
        lines
    }
}

/// The broker's end of a `Link`: runs the commands on its `Chat`, sends Claude Code's lines back.
pub struct Service {
    sock: UnixStream,
    buf: Vec<u8>,
    out: Vec<u8>,
    sent: usize,
    chat: Chat,
    /// bytes of `buf` already known to hold no newline
    scanned: usize,
    /// `buf` starts with a whole command
    whole: bool,
}

impl Service {
    pub fn new(sock: UnixStream, chat: Chat) -> Self {
        let _ = sock.set_nonblocking(true);
        Self { sock, buf: vec![], scanned: 0, whole: false, out: vec![], sent: 0, chat }
    }

    /// What to wait on before the next `step`.
    pub fn poll_fds(&self) -> [libc::pollfd; 3] {
        let ev = if self.whole { 0 } else { libc::POLLIN } | if self.out.is_empty() { 0 } else { libc::POLLOUT };
        [
            libc::pollfd { fd: self.sock.as_raw_fd(), events: ev, revents: 0 },
            libc::pollfd { fd: if self.out.len() < MAX_OUT { self.chat.fd() } else { -1 }, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.chat.write_fd(), events: libc::POLLOUT, revents: 0 },
        ]
    }

    /// `step` has more to do now, whatever comes.
    pub fn pending(&self) -> bool {
        self.whole && self.out.len() < MAX_OUT
    }

    fn run_command(&mut self, line: &str) {
        match line {
            "prewarm" => self.chat.prewarm(),
            "reset" => self.chat.reset(),
            "fast" | "full" => self.chat.set_full(line == "full"),
            "stop" => self.chat.interrupt(),
            _ => {
                // anything else is no command of ours; a malformed message never reaches Claude Code
                let Some(msg) = line.strip_prefix("user").and_then(user_message) else { return };
                if !self.chat.send(&msg) {
                    self.out.extend_from_slice(NOT_FOUND.as_bytes());
                    self.out.push(b'\n');
                }
            }
        }
    }

    /// Sets `whole`, `scanned` at the first command's end. Only what wasn't searched yet: a long
    /// message arriving in pieces isn't rescanned each time.
    fn find_end(&mut self) {
        let end = self.buf[self.scanned..].iter().position(|&b| b == b'\n');
        self.whole = end.is_some();
        self.scanned += end.unwrap_or(self.buf.len() - self.scanned);
    }

    /// Everything that can be done without blocking; false once the web process is gone (or
    /// broke the protocol): the caller drops the service, and Claude Code with it.
    pub fn step(&mut self) -> bool {
        // one command, and a bounded read: a web process flooding us (each command may start a
        // Claude Code) holds up neither the broker's other work nor grows this past the cap
        let max = (self.buf.len() + ROUND).min(MAX_COMMAND);
        let open = self.whole || read_in(&mut self.sock, &mut self.buf, max);
        self.find_end();
        if self.pending() {
            let line: Vec<u8> = self.buf.drain(..=self.scanned).collect();
            self.buf.shrink_to(KEEP);
            self.scanned = 0;
            self.find_end();
            self.run_command(String::from_utf8_lossy(&line[..line.len() - 1]).as_ref());
        } else if !self.whole && self.buf.len() > MAX_COMMAND {
            return false;
        }
        self.chat.flush();
        if self.out.len() < MAX_OUT {
            for line in self.chat.read() {
                self.out.extend_from_slice(line.as_bytes());
                self.out.push(b'\n');
            }
        }
        flush_out(&mut self.sock, &mut self.out, &mut self.sent) && open
    }

    /// The whole service on this thread (debug builds' stand-in for the broker).
    pub fn run(mut self) {
        while self.step() {
            let mut fds = self.poll_fds();
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, if self.pending() { 0 } else { -1 }) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_messages() {
        assert_eq!(
            user_message(r#" text:"hi \"x\"\n""#).as_deref(),
            Some(r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi \"x\"\n"}]}}"#)
        );
        assert!(user_message(" img:image/png:AAAA= text:\"a b\"").unwrap().contains(r#""media_type":"image/png","data":"AAAA=""#));
        assert!(user_message("").is_none());
        assert!(user_message(" text:\"a\nb\"").is_none()); // raw newline
        assert!(user_message(r#" text:"a"}, {"x":"y""#).is_none());
        assert!(user_message(r#" text:"a\""#).is_none());
        assert!(user_message(" img:image/svg+xml:AAAA").is_none());
        assert!(user_message(" img:image/png:AA\"A").is_none());
        assert!(user_message(" foo").is_none());
    }

    #[test]
    fn partial_writes() {
        let mut child = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        let mut chat = Chat::default();
        chat.proc = Some((child, stdin, stdout));
        // more than the pipe takes at once: the rest goes in over several flushes, in order
        let line: String = (0..4_000_000u32).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        assert!(chat.write(&line));
        assert!(chat.write_fd() >= 0);
        let mut got = vec![];
        let mut chunk = [0u8; 65536];
        while got.len() <= line.len() {
            assert!(chat.flush());
            let (_, _, out) = chat.proc.as_mut().unwrap();
            let n = out.read(&mut chunk).unwrap();
            assert!(n > 0);
            got.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(got, format!("{line}\n").into_bytes());
        assert_eq!((chat.write_fd(), chat.out.len(), chat.sent), (-1, 0, 0));
    }

    /// An executable script, written by a child: a test forking meanwhile would hold a copy of our write
    /// end until its exec, starting the script would fail (ETXTBSY), and `Chat` would run the real
    /// `claude` on PATH instead.
    fn script(path: &Path, text: &str) {
        let wrote = Command::new("sh").args(["-c", r#"printf %s "$2" > "$1" && chmod 755 "$1""#, "sh"]).arg(path).arg(text).status();
        assert!(wrote.unwrap().success());
    }

    /// A stand-in for `claude`: a reply line for every input line, its arguments in a file.
    fn fake_claude(dir: &Path) -> PathBuf {
        let bin = dir.join("claude");
        script(&bin, "#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/args\"\nwhile read -r l; do echo '{\"type\":\"result\",\"n\":1}'; echo 'not for the page'; done\n");
        bin
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("flurry-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Reads the link until `n` lines came (or `secs` went).
    fn read_lines(link: &mut Link, n: usize, secs: u64) -> Vec<String> {
        let mut got = vec![];
        let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while got.len() < n && std::time::Instant::now() < end {
            let mut pfd = libc::pollfd { fd: link.fd(), events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut pfd, 1, 100) };
            got.extend(link.read());
        }
        got
    }

    #[test]
    fn link_to_service() {
        let dir = temp_dir("link");
        let (a, b) = UnixStream::pair().unwrap();
        let mut chat = Chat::default();
        chat.bin = Some(fake_claude(&dir));
        chat.cwd = Some(dir.clone());
        let service = std::thread::spawn(move || Service::new(b, chat).run());
        let mut link = Link::new(a);
        // malformed: refused here, and the broker would refuse it too
        assert!(!link.send_user(r#" text:"a"}, {"x":"y""#));
        assert!(link.send_user(r#" text:"hi""#));
        // only what the page renders comes back
        assert_eq!(read_lines(&mut link, 1, 5), [r#"{"type":"result","n":1}"#]);
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert!(args.contains("-p --tools  --setting-sources  --strict-mcp-config"), "{args}");
        assert!(args.contains(r#""deny":["Read"]"#), "{args}");
        assert!(args.contains(r#""cleanupPeriodDays":7"#), "{args}");
        // a raw line the broker can't parse as a command never reaches Claude Code
        link.out.extend_from_slice(b"user text:\"x\"}, {\"type\":\"control_request\"}\n");
        assert!(link.flush());
        assert!(link.send_user(r#" text:"again""#));
        // one reply: for the well-formed message only
        assert_eq!(read_lines(&mut link, 2, 1), [r#"{"type":"result","n":1}"#]);
        drop(link);
        service.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Commands sent faster than they are done, replies left unread: bounded, one command a step,
    /// and every one done in the end.
    #[test]
    fn a_flood_is_paced() {
        let dir = temp_dir("flood");
        let (mut a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        let mut chat = Chat::default();
        chat.bin = Some(fake_claude(&dir));
        chat.cwd = Some(dir.clone());
        let mut service = Service::new(b, chat);
        const N: usize = 60_000;
        let mut flood = "user text:\"x\"\nnonsense\n".repeat(N).into_bytes();
        let (mut got, mut buf, mut most) = (0, [0; 65536], 0);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while got < N && std::time::Instant::now() < end {
            if let Ok(n) = a.write(&flood) {
                flood.drain(..n);
            }
            assert!(service.step());
            most = most.max(service.out.len()).max(service.buf.len());
            // the page reads only once the service stopped for it
            if flood.is_empty() || service.out.len() >= MAX_OUT {
                while let Ok(n) = a.read(&mut buf) {
                    got += buf[..n].iter().filter(|&&b| b == b'\n').count();
                }
            }
        }
        assert_eq!(got, N);
        assert!(most < 2 * MAX_OUT + (1 << 20), "{most}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sandboxed_spawn() {
        let dir = temp_dir("sandbox");
        let bin = fake_claude(&dir);
        // the launcher gets claude's path first, and the filter at fd 4
        let launcher = dir.join("sandbox");
        script(&launcher, "#!/bin/sh\n[ -r /proc/self/fd/4 ] || exit 1\nexec \"$@\"\n");
        fn filter() -> std::io::Result<OwnedFd> {
            let fd = unsafe { libc::memfd_create(c"test".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) }) }
        }
        let net = || Ok(Net { enter: Box::new(|| Ok(())), start: Box::new(|| Ok(Box::new(()))) });
        let sandbox = Sandbox { script: launcher, seccomp: filter, net };
        let ((mut child, mut stdin, mut stdout), _net) = Chat::spawn_bin(&bin, &dir, false, Some(&sandbox)).unwrap();
        unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETFL, 0) };
        unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, 0) };
        stdin.write_all(b"x\n").unwrap();
        drop(stdin);
        let mut out = String::new();
        stdout.read_to_string(&mut out).unwrap();
        assert!(out.starts_with(r#"{"type":"result""#), "{out:?}");
        assert!(child.wait().unwrap().success());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("a\"\\\n\u{1}\u{2028}"), r#""a\"\\\n\u0001\u2028""#);
    }
}
