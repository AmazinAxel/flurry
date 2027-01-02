// The web process's end of the claude page's chat, and what the broker's end (claude.rs) shares with
// it: the page's messages, and lines over a nonblocking socket. The only file beside main.rs that is
// built with Servo: a change here, unlike one in the broker, compiles all of it again.
// std + libc only.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

pub const URL: &str = "flurry:claude";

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

/// An emptied buffer's room: a pasted image's megabytes aren't held for good.
pub const KEEP: usize = 64 << 10;

/// What the page shows when there is no Claude Code to talk to.
pub const NOT_FOUND: &str = r#"{"type":"exit","error":"claude not found"}"#;

/// Bytes waiting for room on a nonblocking socket, from `sent` on; false once it is gone.
pub fn flush_out(sock: &mut UnixStream, out: &mut Vec<u8>, sent: &mut usize) -> bool {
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
pub fn read_in(sock: &mut UnixStream, buf: &mut Vec<u8>, max: usize) -> bool {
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
pub fn take_lines(buf: &mut Vec<u8>) -> Vec<String> {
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
    pub out: Vec<u8>, // (the broker's tests write what this end never would)
    sent: usize,
}

impl Link {
    pub fn new(sock: UnixStream) -> Self {
        let _ = sock.set_nonblocking(true);
        Self { sock: Some(sock), buf: vec![], out: vec![], sent: 0 }
    }

    /// The broker's socket (FLURRY_CLAUDE_FD, set by the package's launcher). Without one `serve`
    /// takes the other end, on a thread (a debug build run on its own); without that there is no
    /// assistant.
    pub fn open(serve: Option<fn(UnixStream)>) -> Self {
        let fd = std::env::var("FLURRY_CLAUDE_FD").ok().and_then(|v| v.parse::<RawFd>().ok()).filter(|&fd| fd > 2);
        if let Some(fd) = fd {
            // ours alone from here: no child of a page's process inherits it
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            return Self::new(unsafe { <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(fd) });
        }
        if let Some(serve) = serve
            && let Ok((a, b)) = UnixStream::pair()
        {
            std::thread::spawn(move || serve(b));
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
