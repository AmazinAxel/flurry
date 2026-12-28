// Video compression to a size target.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use xkbcommon::xkb::Keysym;

use crate::lib::backgroundSection::{background_section, header_style};
use crate::lib::clipboard::copy_uri;
use crate::lib::inputControl::{Opts, input_control};
use std::os::unix::fs::DirBuilderExt;
use std::process::{Command, Stdio};
use std::sync::Arc;

use crate::lib::style::*;
use crate::lib::time::{WallTimer, at_wall, now_secs};
use crate::ui::node::{Align, Node, TRANSPARENT, levelbar};
use crate::ui::runtime;
use crate::ui::state::global_state;
use crate::ui::wayland::Anchor;
use crate::ui::window::{self, Spec, Win};
use crate::widgets::clipboard::clipboard::{MAX_PIXELS, VIDEO_DECODERS, demuxer, high_fd, on_path, read_output, sandbox};

const TARGETS: [u32; 5] = [10, 20, 50, 100, 500]; // MB

thread_local! {
    static SOURCE: RefCell<(String, u64)> = const { RefCell::new((String::new(), 0)) };
    /// the last output: replaced by the next one, so they don't pile up in the cache
    static LAST_OUT: RefCell<Option<String>> = const { RefCell::new(None) };
    /// the running ffmpeg's pidfd: a history wipe (the lock's included) kills it
    static RUNNING: RefCell<Option<Rc<std::os::fd::OwnedFd>>> = const { RefCell::new(None) };
    static OUT_EXPIRY: RefCell<Option<WallTimer>> = const { RefCell::new(None) };
}

const OUT_TTL_SECS: u64 = 24 * 60 * 60;

/// The least time an ffmpeg run gets before it is killed; longer clips get 4x their duration.
const MIN_RUN_MS: u64 = 60_000;

fn kill(pidfd: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    // a pidfd: never another process, even once this one is reaped
    unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pidfd.as_raw_fd(), libc::SIGKILL, std::ptr::null::<libc::siginfo_t>(), 0) };
}

/// The cache dir for outputs, created 0700, and refused unless it is a directory of ours that no
/// one else can enter (a planted one would expose or redirect the output).
fn cache_dir() -> Option<String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = format!("{}/flurry", crate::lib::xdg::cache_dir());
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    if !m.is_dir() || m.uid() != unsafe { libc::getuid() } {
        return None;
    }
    if m.mode() & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    }
    Some(dir)
}

/// Deletes the outputs in `dir` last written by `until` (unix); the oldest remaining one's time.
fn sweep(dir: &str, until: u64) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut oldest = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let path = e.path();
        let Ok(m) = e.metadata() else { continue }; // not followed: a symlink is no file
        if !m.is_file() || path.extension().is_none_or(|x| x != "mp4") {
            continue;
        }
        let t = m.mtime().max(0) as u64;
        if t <= until {
            let _ = std::fs::remove_file(path);
        } else {
            oldest = Some(oldest.map_or(t, |o: u64| o.min(t)));
        }
    }
    oldest
}

/// Outputs older than a day go now, the next one when it gets there (no timer while there are none).
pub fn expire_outputs() {
    let next = cache_dir().and_then(|d| sweep(&d, now_secs().saturating_sub(OUT_TTL_SECS)));
    let timer = next.and_then(|t| at_wall(t + OUT_TTL_SECS, expire_outputs));
    OUT_EXPIRY.with(|e| *e.borrow_mut() = timer);
}

/// ffmpeg's stderr kept for the failure notification: only its end.
const MAX_ERR: usize = 4096;

global_state! {
    fn target() -> usize = 0;
    fn progress() -> f64 = -1.0;
}

/// Audio decoders a compression may use, beside the thumbnails' video ones.
const AUDIO_DECODERS: &str = "aac,mp3,mp3float,opus,libopus,vorbis,flac";

/// The source, opened for the sandbox: no symlink out of the history, no fifo or device to hang on.
fn open_source(src: &str) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(src).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

/// The output, created anew (no symlink or older file followed into), private.
fn create_output(out: &str) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let open = || std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(out);
    open().or_else(|_| std::fs::remove_file(out).and_then(|_| open())).ok()
}

/// Input options: only the fd at 3, the extension's demuxer, the known decoders.
fn input_args(demux: &str) -> Vec<String> {
    let codecs = format!("{VIDEO_DECODERS},{AUDIO_DECODERS}");
    ["-protocol_whitelist", "fd,pipe", "-format_whitelist", demux, "-codec_whitelist", &codecs, "-max_pixels", MAX_PIXELS, "-f", demux, "-fd", "3", "-i", "fd:"]
        .map(String::from)
        .to_vec()
}

/// `exe` in the thumbnails' sandbox, the source at fd 3, the filter at 4, `out` (if any) at 5.
fn sandboxed(exe: &str, source: &std::fs::File, out: Option<&std::fs::File>, args: &[String]) -> Option<(Command, Vec<std::os::fd::OwnedFd>)> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let exe = on_path(exe)?;
    // the probe and the encode share the open file's offset: each starts from the top
    if unsafe { libc::lseek(source.as_raw_fd(), 0, libc::SEEK_SET) } != 0 {
        return None;
    }
    let input = high_fd(source.as_raw_fd())?;
    let filter = crate::lib::seccomp::memfd(crate::lib::seccomp::Profile::Untrusted).ok()?;
    let filter = high_fd(filter.as_raw_fd())?;
    let output = match out {
        Some(o) => Some(high_fd(o.as_raw_fd())?),
        None => None,
    };
    let (i, f, o) = (input.as_raw_fd(), filter.as_raw_fd(), output.as_ref().map(|o| o.as_raw_fd()));
    let mut cmd = sandbox(&exe);
    cmd.args(args);
    let parent = unsafe { libc::getpid() };
    unsafe {
        cmd.pre_exec(move || {
            // the encode must not outlive the shell
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            // dup2 clears close-on-exec: bwrap reads the filter, ffmpeg the files
            if libc::dup2(i, 3) < 0 || libc::dup2(f, 4) < 0 || o.is_some_and(|o| libc::dup2(o, 5) < 0) {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // the high copies (close-on-exec) must stay open until the spawn: dropped after it
    Some((cmd, vec![input, filter].into_iter().chain(output).collect()))
}

/// The source's duration in seconds, from ffprobe in the sandbox.
async fn probe(source: Arc<std::fs::File>, demux: &'static str) -> Result<f64, String> {
    let mut args = vec!["-v".to_string(), "error".into()];
    args.extend(input_args(demux));
    args.extend(["-show_entries", "format=duration", "-of", "csv=p=0"].map(String::from));
    let (cmd, fds) = sandboxed("ffprobe", &source, None, &args).ok_or("no sandbox")?;
    let out = runtime::blocking(move || {
        let r = read_output(cmd, 30_000);
        drop((fds, source));
        r
    })
    .await
    .flatten()
    .ok_or("ffprobe failed")?;
    let d = String::from_utf8_lossy(&out).trim().to_string();
    d.parse().ok().filter(|d: &f64| d.is_finite() && *d > 0.0).ok_or(d)
}

async fn ffmpeg(source: &std::fs::File, out: &std::fs::File, demux: &str, args: Vec<String>, duration_us: f64) -> Result<(), String> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, OwnedFd};
    let mut argv: Vec<String> = ["-nostdin", "-hide_banner", "-v", "error", "-nostats", "-stats_period", "0.1", "-progress", "pipe:1"].map(String::from).to_vec();
    argv.extend(input_args(demux));
    argv.extend(args);
    let (mut cmd, fds) = sandboxed("ffmpeg", source, Some(out), &argv).ok_or("no sandbox")?;
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    drop(fds);
    let mut child = child.map_err(|e| e.to_string())?;
    // killed past its time (a decoder stuck on a crafted file) or by a history wipe
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;
    let pidfd = (pidfd >= 0).then(|| Rc::new(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(pidfd) }));
    let Some(pidfd) = pidfd else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("no pidfd".into());
    };
    RUNNING.with(|r| *r.borrow_mut() = Some(pidfd.clone()));
    let limit = MIN_RUN_MS.max((duration_us / 1000.0 * 4.0).min(u64::MAX as f64 / 2.0) as u64);
    let timer = runtime::timeout(limit, {
        let pidfd = pidfd.clone();
        move || kill(&pidfd)
    });
    let stdout: OwnedFd = child.stdout.take().ok_or("no stdout")?.into();
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let raw = stdout.as_raw_fd();
    runtime::set_nonblocking(raw, true);
    let pending = RefCell::new(Vec::<u8>::new());
    let fd = RefCell::new(Some(stdout));
    runtime::watch(raw, move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let mut p = pending.borrow_mut();
                p.extend_from_slice(&buf[..n as usize]);
                while let Some(nl) = p.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = p.drain(..=nl).collect();
                    if let Some(us) = std::str::from_utf8(&line).ok().and_then(|l| l.trim().strip_prefix("out_time_us=")?.parse::<f64>().ok())
                        && us >= 0.0
                    {
                        progress().set((us / duration_us).min(1.0));
                    }
                }
                if p.len() > 4096 {
                    p.clear();
                }
                continue;
            }
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
                return;
            }
            // EOF or an error: done with it
            runtime::unwatch(raw);
            fd.borrow_mut().take();
            return;
        }
    });
    // stderr's end and the exit status, off the loop
    let (ok, err) = runtime::blocking(move || {
        let mut err = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut chunk) {
            if n == 0 {
                break;
            }
            err.extend_from_slice(&chunk[..n]);
            if err.len() > MAX_ERR {
                err.drain(..err.len() - MAX_ERR);
            }
        }
        (child.wait().is_ok_and(|s| s.success()), String::from_utf8_lossy(&err).trim().to_string())
    })
    .await
    .unwrap_or((false, String::new()));
    timer.cancel();
    RUNNING.with(|r| r.borrow_mut().take_if(|p| Rc::ptr_eq(p, &pidfd)));
    if ok { Ok(()) } else { Err(err) }
}

fn compress() {
    if progress().peek() >= 0.0 {
        return;
    }
    progress().set(0.0);
    window::set_visible("compress", false);
    let limit = TARGETS[target().peek()] as f64;
    let (source, id) = SOURCE.with(|s| s.borrow().clone());
    let file = source.rsplit('/').next().unwrap_or("").to_string();
    let base = match file.rfind('.') {
        Some(i) => file[..i].to_string(),
        None => file,
    };
    // videos are big: the cache, not the size-limited runtime dir
    let Some(dir) = cache_dir() else {
        progress().set(-1.0);
        crate::lib::notifySend::notify_send("Compress", "warning", "Cache directory not private", vec![]);
        return;
    };
    let out = format!("{dir}/{base}_{id}.mp4");
    let old = LAST_OUT.with(|l| l.borrow_mut().replace(out.clone())).filter(|old| *old != source);
    runtime::spawn(async move {
        // unlinking a big file takes a while: never on the loop
        if let Some(old) = old {
            remove(old).await;
        }
        // the history was wiped (the lock does): nothing may be left, nor started
        let wiped = || LAST_OUT.with(|l| l.borrow().as_deref() != Some(out.as_str()));
        let result: Result<(), String> = async {
            let demux = demuxer(&source).ok_or("unknown container")?;
            let src = Arc::new(open_source(&source).ok_or("not a regular file")?);
            let duration = probe(src.clone(), demux).await?;
            if wiped() {
                return Ok(());
            }
            let dst = create_output(&out).ok_or("can't create the output")?;
            let vb = ((limit * 7_600_000.0 / duration - 128_000.0).round() as i64).max(100_000);
            let args = [
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                &vb.to_string(),
                "-maxrate",
                &vb.to_string(),
                "-bufsize",
                &(vb * 2).to_string(),
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                // faststart reopens the output by name: not possible through the fd
                "-f",
                "mp4",
                "-fd",
                "5",
                "fd:",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            ffmpeg(&src, &dst, demux, args, duration * 1e6).await?;
            if wiped() {
                remove(out.clone()).await;
            } else {
                copy_uri(&out);
                expire_outputs(); // arms the timer
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            remove(out.clone()).await; // a partial output
            if !wiped() {
                crate::lib::notifySend::notify_send("Compress", "warning", "Compression failed", vec![]);
            }
        }
        progress().set(-1.0);
    });
}

async fn remove(path: String) {
    runtime::blocking(move || std::fs::remove_file(path)).await;
}

/// A history wipe takes every output (the history pointed at them) too; one still being
/// written is killed and deleted.
pub fn wipe_outputs() {
    if let Some(p) = RUNNING.with(|r| r.borrow_mut().take()) {
        kill(&p);
    }
    LAST_OUT.with(|l| l.borrow_mut().take());
    if let Some(d) = cache_dir() {
        sweep(&d, u64::MAX);
    }
    OUT_EXPIRY.with(|e| e.borrow_mut().take());
}

pub fn open_compress(file: &str, id: u64) {
    if progress().peek() >= 0.0 {
        return;
    }
    SOURCE.with(|s| *s.borrow_mut() = (file.to_string(), id));
    target().set(0);
    window::set_visible("compress", true);
}

pub fn compress_window() {
    let w = input_control(
        "compress",
        |_| {
            let base = window();
            let header = Node::label(header_style(&base), format!("{}MB", TARGETS[target().peek()])).expand(true, true).align(Align::Center, Align::Center);
            background_section(&base, header, None, 100.0, 350.0)
        },
        Opts {
            actions: vec![
                (Keysym::Tab, Rc::new(|| target().set((target().peek() + 1) % TARGETS.len()))),
                (Keysym::ISO_Left_Tab, Rc::new(|| target().set((target().peek() + TARGETS.len() - 1) % TARGETS.len()))),
                (Keysym::Return, Rc::new(compress)),
            ],
            ..Default::default()
        },
    );
    w.watch(&target());
}

pub fn compress_progress() -> Rc<Win> {
    let spec = Spec { name: "compressProgress", anchor: Anchor::Bottom | Anchor::Left | Anchor::Right, input: false, per_monitor: true, ..Default::default() };
    let w = Win::new(spec, |_| {
        let base = window();
        // fills the gap under tiled windows; at the end, as a fractional scale rounds the surface up past it
        levelbar(&base, progress().peek().max(0.0), green(), TRANSPARENT, SWAY_GAP).align(Align::Fill, Align::End)
    });
    let ww = Rc::downgrade(&w);
    let last = Cell::new(false);
    progress().subscribe(move || {
        let Some(w) = ww.upgrade() else { return };
        let p = progress().peek();
        let show = (0.0..0.99).contains(&p);
        if last.replace(show) != show {
            w.set_visible(show);
        } else if w.visible() {
            w.redraw();
        }
    });
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_takes_only_old_outputs() {
        let dir = std::env::temp_dir().join(format!("flurry-sweep-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = |name: &str, t: u64| {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(t)).unwrap();
        };
        for (name, t) in [("old.mp4", 100), ("new.mp4", 300), ("newer.mp4", 400), ("other.txt", 100)] {
            at(name, t);
        }
        let d = dir.to_str().unwrap();
        assert_eq!(sweep(d, 200), Some(300));
        assert!(!dir.join("old.mp4").exists() && dir.join("new.mp4").exists());
        assert_eq!(sweep(d, u64::MAX), None);
        assert!(!dir.join("newer.mp4").exists() && dir.join("other.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The real thing where it can run (bwrap needs unprivileged user namespaces).
    #[test]
    fn sandboxed_compress() {
        let usable = |exe: &str, args: &[&str]| Command::new(exe).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        let (Some(ffmpeg), Some(_)) = (on_path("ffmpeg"), on_path("ffprobe")) else { return eprintln!("skipped: no ffmpeg") };
        if !usable(
            "bwrap",
            &[
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--ro-bind",
                "/nix/store",
                "/nix/store",
                "--ro-bind-try",
                "/usr",
                "/usr",
                "--",
                ffmpeg.to_str().unwrap(),
                "-version",
            ],
        ) {
            return eprintln!("skipped: bwrap can't run here");
        }
        let dir = std::env::temp_dir().join(format!("flurry-compress-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        let src = ["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x90:rate=10", "-f", "lavfi", "-i", "sine", "-t", "1"];
        assert!(usable(ffmpeg.to_str().unwrap(), &[&src[..], &["-c:v", "libx264", "-c:a", "aac", video.to_str().unwrap()]].concat()));
        let source = open_source(video.to_str().unwrap()).expect("source");
        // duration through the sandboxed ffprobe
        let mut args = vec!["-v".to_string(), "error".into()];
        args.extend(input_args("mov"));
        args.extend(["-show_entries", "format=duration", "-of", "csv=p=0"].map(String::from));
        let (cmd, fds) = sandboxed("ffprobe", &source, None, &args).unwrap();
        let d = read_output(cmd, 30_000).expect("ffprobe");
        drop(fds);
        let d: f64 = String::from_utf8_lossy(&d).trim().parse().unwrap();
        assert!((0.9..1.2).contains(&d), "{d}");
        // the encode, written through fd 5
        let out = dir.join("out.mp4");
        let dst = create_output(out.to_str().unwrap()).unwrap();
        let mut argv: Vec<String> = ["-nostdin", "-v", "error", "-progress", "pipe:1"].map(String::from).to_vec();
        argv.extend(input_args("mov"));
        argv.extend(["-map", "0:v:0", "-map", "0:a:0?", "-c:v", "libx264", "-b:v", "200000", "-c:a", "aac", "-f", "mp4", "-fd", "5", "fd:"].map(String::from));
        let (mut cmd, fds) = sandboxed("ffmpeg", &source, Some(&dst), &argv).unwrap();
        let status = cmd.stdout(Stdio::null()).status().unwrap();
        drop(fds);
        assert!(status.success());
        assert!(std::fs::metadata(&out).unwrap().len() > 1000);
        // a symlinked source or output is refused
        let link = dir.join("link.mp4");
        std::os::unix::fs::symlink(&video, &link).unwrap();
        assert!(open_source(link.to_str().unwrap()).is_none());
        // the output replaces a symlink planted at its name, never writing through it
        let target = dir.join("target");
        std::fs::write(&target, b"keep").unwrap();
        let planted = dir.join("planted.mp4");
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        assert!(create_output(planted.to_str().unwrap()).is_some());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(!std::fs::symlink_metadata(&planted).unwrap().file_type().is_symlink());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
