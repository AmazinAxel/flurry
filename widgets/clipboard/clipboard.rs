// Clipboard history dialog.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::rc::Rc;

use tiny_skia::Pixmap;
use xkbcommon::xkb::Keysym;

use crate::lib::apps::launch;
use crate::lib::backgroundSection::background_section;
use crate::lib::clipboard::{Entry, copy_entry, entry_file};
use crate::lib::inputControl::{EntryBinding, Opts, input_control};
use crate::lib::privacy::streaming;
use crate::lib::searchDialog::search_entry;
use crate::lib::style::*;
use crate::ui::entry;
use crate::ui::node::{Align, Kind, Node, Sides, Style, rgba};
use crate::ui::{image, runtime, window};
use crate::widgets::clipboard::compress::{open_compress, wipe_outputs};
use crate::widgets::clipboard::text::copy_file_text;

const MAX_W: f32 = 380.0;
const MAX_H: f32 = 150.0;

/// Thumbnails decoded (newest media first), and kept.
const THUMB_ROWS: usize = 12;

#[derive(Clone)]
enum Thumb {
    Loading,
    Ready(Rc<crate::ui::node::Pic>, f32), // device pixels per logical pixel
    Failed,
}

#[derive(Clone)]
struct Item {
    id: u64,
    content: String,
    path: Option<String>,
    /// content is its WxH
    image: bool,
    video: bool,
    /// text length, when known (a short entry, or its preview whole)
    chars: Option<usize>,
    len: u64,
    mime: String,
    pinned: bool,
    search: String,
}

thread_local! {
    /// only while the dialog is up
    static ITEMS: RefCell<Vec<Item>> = const { RefCell::new(Vec::new()) };
    static THUMBS: RefCell<HashMap<u64, Thumb>> = RefCell::default();
    static QUERY: RefCell<String> = const { RefCell::new(String::new()) };
    static SELECTED: Cell<Option<u64>> = const { Cell::new(None) };
    static PRODUCE: Rc<runtime::Queue> = Rc::default();
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The whole text of a short entry whose preview was cut (at 100 chars).
fn full_text(e: &Entry) -> Option<String> {
    (e.preview.ends_with('…') && e.len <= 4096).then(|| std::fs::read_to_string(entry_file(e.id, &e.mime)).ok()).flatten()
}

fn entry_path(e: &Entry, full: Option<&str>) -> Option<String> {
    if e.mime.starts_with("image/") {
        return Some(entry_file(e.id, &e.mime));
    }
    if e.preview.trim().contains(' ') {
        return None; // not a path
    }
    let single = full.unwrap_or(&e.preview).trim();
    if single.contains(char::is_whitespace) {
        return None;
    }
    let path = match single.strip_prefix("file:") {
        Some(rest) => percent_decode(&format!("/{}", rest.trim_start_matches('/'))),
        None => single.to_string(),
    };
    path.starts_with('/').then_some(path)
}

fn is_video(p: &str) -> bool {
    let l = p.to_lowercase();
    [".mp4", ".mkv", ".webm", ".mov", ".m4v", ".avi"].iter().any(|e| l.ends_with(e))
}

/// Thumbnails are rendered at the largest output scale so they map 1:1 onto device pixels.
fn device_scale() -> f32 {
    crate::ui::wayland::outputs().iter().map(|o| o.scale120()).max().unwrap_or(120).max(120) as f32 / 120.0
}

/// A child's whole stdout, binary-safe; killed past `ms` (blocking: worker threads only).
pub(super) fn read_output(mut cmd: Command, ms: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    let (mut buf, mut chunk) = (Vec::new(), vec![0u8; 1 << 16]);
    // bounded by the deadline: a poll with no time left returns 0
    let finished = loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as i32;
        let mut pfd = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        match unsafe { libc::poll(&mut pfd, 1, left) } {
            0 => break false,
            r if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
            r if r < 0 => break false,
            _ => {}
        }
        match out.read(&mut chunk) {
            Ok(0) => break true,
            Ok(n) if buf.len() + n <= MAX_THUMB_SOURCE => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => break false,
        }
    };
    if !finished {
        let _ = child.kill();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    (finished && ok).then_some(buf)
}

/// The demuxer for a video's extension: ffmpeg never probes the content for another format.
pub(super) fn demuxer(p: &str) -> Option<&'static str> {
    let ext = p.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mp4" | "m4v" | "mov" => "mov",
        "mkv" | "webm" => "matroska",
        "avi" => "avi",
        _ => return None,
    })
}

/// The video decoders a thumbnail may use: no audio, subtitle or rarely used (less audited) ones.
pub(super) const VIDEO_DECODERS: &str = "h264,hevc,vp8,vp9,av1,libdav1d,mpeg4,mpeg2video,mjpeg,prores";

/// The largest frame ffmpeg decodes (8K DCI): a few KB of crafted video can ask for gigabytes.
pub(super) const MAX_PIXELS: &str = "35389440";

/// A program on PATH, resolved: the sandbox has no PATH, only the store.
pub(super) fn on_path(exe: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(exe)).find(|p| p.is_file()).and_then(|p| p.canonicalize().ok())
}

/// `fd` again at 10 or above (close-on-exec), so the child's dup2 onto 3 and 4 can't clobber it.
pub(super) fn high_fd(fd: std::os::fd::RawFd) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let n = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
    (n >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(n) })
}

/// bubblewrap around `exe` (fds 3 and up are passed in by the caller): no network, no files (only
/// the store, read-only), no new namespaces, the seccomp filter at fd 4. Pure, so the tests check
/// the arguments.
pub(super) fn sandbox(exe: &std::path::Path) -> Command {
    let mut cmd = Command::new("bwrap");
    cmd.args(["--unshare-all", "--unshare-user", "--disable-userns", "--die-with-parent", "--new-session", "--clearenv"])
        .args(["--ro-bind", "/nix/store", "/nix/store"])
        // a dev build's ffmpeg from the distribution
        .args(["--ro-bind-try", "/usr", "/usr", "--ro-bind-try", "/lib", "/lib", "--ro-bind-try", "/lib64", "/lib64"])
        .args(["--ro-bind-try", "/etc/ld.so.cache", "/etc/ld.so.cache"])
        .args(["--seccomp", "4", "--"])
        .arg(exe);
    cmd
}

/// The sandboxed ffmpeg reading the file open at fd 3, with only the demuxer and video decoders
/// above.
fn ffmpeg_sandbox(ffmpeg: &std::path::Path, demux: &str, scale: &str) -> Command {
    let mut cmd = sandbox(ffmpeg);
    cmd.args(["-nostdin", "-hide_banner", "-v", "error"])
        // the open file only: a crafted video can't make ffmpeg open paths or URLs
        .args(["-protocol_whitelist", "fd", "-format_whitelist", demux, "-codec_whitelist", VIDEO_DECODERS, "-max_pixels", MAX_PIXELS, "-f", demux])
        // One decoder thread: frame threads hold the first frame back until several are queued
        // (~50ms on one keyframe)
        .args(["-threads", "1", "-skip_frame", "nokey", "-fd", "3", "-i", "fd:", "-map", "0:v:0", "-vf", scale])
        // Raw RGBA (PAM), already at the thumbnail size: no PNG encode and decode in between
        .args(["-frames:v", "1", "-f", "image2pipe", "-c:v", "pam", "-"]);
    cmd
}

/// A video's first keyframe at the thumbnail size, as PAM, from ffmpeg in a sandbox (decoders are
/// where ffmpeg's bugs are, and any copied path gets here). Fails closed: no bwrap, no thumbnail.
fn video_thumb(src: &str, scale: &str) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    let demux = demuxer(src)?;
    // no symlinks out of the history, no fifo or device to hang on
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(src).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let ffmpeg = on_path("ffmpeg")?;
    let input = high_fd(file.as_raw_fd())?;
    let filter = crate::lib::seccomp::memfd(crate::lib::seccomp::Profile::Untrusted).ok()?;
    let filter = high_fd(filter.as_raw_fd())?;
    let (i, f) = (input.as_raw_fd(), filter.as_raw_fd());
    let mut cmd = ffmpeg_sandbox(&ffmpeg, demux, scale);
    unsafe {
        cmd.pre_exec(move || {
            // dup2 clears close-on-exec: bwrap reads the filter, ffmpeg the file
            if libc::dup2(i, 3) < 0 || libc::dup2(f, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    read_output(cmd, 5000)
}

const MAX_THUMB_SOURCE: usize = 64 << 20;

/// A thumbnail's size in device pixels: fits MAX_W x MAX_H logical pixels, never upscaled.
fn thumb_size(w: f32, h: f32, k: f32) -> (u32, u32, f32) {
    let s = (MAX_W * k / w).min(MAX_H * k / h).min(k);
    ((w * s).round().max(1.0) as u32, (h * s).round().max(1.0) as u32, s)
}

/// Decoded straight at the thumbnail size: no full-size intermediate.
fn load_scaled(bytes: &[u8], k: f32) -> Option<Pixmap> {
    let fit = |w: u32, h: u32| {
        let (tw, th, _) = thumb_size(w as f32, h as f32, k);
        (tw, th)
    };
    let size = Cell::new((0, 0));
    let alloc = |w: u32, h: u32| {
        size.set((w, h));
        Some(vec![0u8; w as usize * h as usize * 4])
    };
    let px = image::decode_into(bytes, image::THUMB_PIXELS, fit, alloc)?;
    let (w, h) = size.get();
    Pixmap::from_vec(px, tiny_skia::IntSize::from_wh(w, h)?)
}

/// ffmpeg's PAM: an `ENDHDR`-terminated text header, then opaque RGBA rows (opaque: already
/// premultiplied).
fn parse_pam(mut data: Vec<u8>) -> Option<Pixmap> {
    const END: &[u8] = b"ENDHDR\n";
    let at = data.windows(END.len()).position(|w| w == END)?;
    let header = std::str::from_utf8(&data[..at]).ok()?;
    let field = |k: &str| header.lines().find_map(|l| l.strip_prefix(k)?.trim().parse::<u32>().ok());
    let (w, h) = (field("WIDTH ")?, field("HEIGHT ")?);
    if field("DEPTH ")? != 4 || field("MAXVAL ")? != 255 || (w as u64).saturating_mul(h as u64) > image::THUMB_PIXELS {
        return None;
    }
    data.drain(..at + END.len());
    if data.len() != w as usize * h as usize * 4 || data.as_chunks::<4>().0.iter().any(|p| p[3] != 255) {
        return None;
    }
    Pixmap::from_vec(data, tiny_skia::IntSize::from_wh(w, h)?)
}

/// Thumbnails are produced one at a time (PRODUCE), in memory: nothing lands in the runtime dir.
fn request_thumb(item: &Item) {
    if THUMBS.with(|t| t.borrow().contains_key(&item.id)) {
        return;
    }
    THUMBS.with(|t| t.borrow_mut().insert(item.id, Thumb::Loading));
    let item = item.clone();
    runtime::spawn(async move {
        let produce = PRODUCE.with(Clone::clone);
        let _turn = produce.lock().await;
        let k = device_scale();
        let (id, video, src) = (item.id, item.video, item.path.clone().unwrap_or_default());
        // decoding a screenshot takes tens of ms: off the loop
        let pix = runtime::blocking(move || {
            // regular files only: no fifos or devices to hang on, no symlinks out of the history
            if !std::fs::symlink_metadata(&src).is_ok_and(|m| m.is_file()) {
                return None;
            }
            if video {
                let scale = format!("scale=w={}:h={}:force_original_aspect_ratio=decrease,format=rgba", MAX_W * k, MAX_H * k);
                parse_pam(video_thumb(&src, &scale)?)
            } else {
                load_scaled(&std::fs::read(&src).ok()?, k)
            }
        })
        .await
        .flatten();
        let thumb = pix.map_or(Thumb::Failed, |p| Thumb::Ready(crate::ui::node::Pic::new(p), k));
        // dropped meanwhile (hidden, wipe, stale entry): don't resurrect it
        THUMBS.with(|t| t.borrow_mut().get_mut(&id).map(|t| *t = thumb));
        if let Some(w) = window::get("clipboard") {
            w.redraw();
        }
    });
}

/// Eagerly, as entries land (dialog up or not): the newest media rows get thumbnails, kept in
/// memory across shows; older ones show their description. Thumbnails made at another output
/// scale (e.g. before the outputs were known) are made again.
fn request_thumbs() {
    if streaming().peek() {
        return;
    }
    let k = device_scale();
    THUMBS.with(|t| t.borrow_mut().retain(|_, x| !matches!(x, Thumb::Ready(_, s) if *s != k)));
    for item in media().iter() {
        request_thumb(item);
    }
}

/// The rows that get thumbnails.
fn media() -> Vec<Item> {
    ITEMS.with(|i| i.borrow().iter().filter(|x| x.image || x.video).take(THUMB_ROWS).cloned().collect())
}

fn describe(item: &Item) -> String {
    if item.image {
        format!("Image ({})", item.content)
    } else if item.video {
        format!("Video ({})", item.path.as_deref().unwrap_or("").rsplit('/').next().unwrap_or(""))
    } else if let Some(n) = item.chars {
        format!("Text ({n} chars)")
    } else {
        format!("Text ({} KiB)", item.len.div_ceil(1024))
    }
}

fn item_node(base: &Style, item: &Item, row: &Style) -> Node {
    if streaming().peek() {
        return Node::label(row.inherit(), describe(item)).xalign(0.0).wrap(1.0);
    }
    if item.image || item.video {
        return match THUMBS.with(|t| t.borrow().get(&item.id).cloned()) {
            Some(Thumb::Ready(p, k)) => {
                let (w, h) = (p.pix.width() as f32 / k, p.pix.height() as f32 / k);
                let s = base.inherit();
                let pic = Node::new(Kind::Picture { pixmap: crate::ui::node::Img::Pix(p), density: k }, base.inherit());
                let mut kids = vec![pic];
                if item.video {
                    let ps = Style { background: Some(rgba(0, 0, 0, 0.5)), padding: Sides::all(SPACE_M), color: tiny_skia::Color::WHITE, ..base.inherit() };
                    kids.push(Node::icon(ps, "play", 42.0).align(Align::Center, Align::Center));
                }
                Node::overlay(s, kids).size(w, h).align(Align::Center, Align::Center)
            }
            // the description until the thumbnail lands
            _ => Node::label(row.inherit(), describe(item)).xalign(0.0).wrap(1.0),
        };
    }
    let mut n = Node::label(row.inherit(), item.content.clone()).xalign(0.0);
    if let Kind::Label(l) = &mut n.kind {
        l.wrap = true;
        l.max_width_chars = Some(1.0);
    }
    n
}

/// `f` gets the rows the query lets through (borrowed: nothing is cloned). It must not change
/// ITEMS (no hiding the dialog from inside).
fn with_visible_rows<R>(f: impl FnOnce(&[&Item]) -> R) -> R {
    QUERY.with(|q| {
        let q = q.borrow();
        ITEMS.with(|i| {
            let items = i.borrow();
            let rows: Vec<&Item> = items.iter().filter(|i| q.is_empty() || i.search.contains(q.as_str())).collect();
            f(&rows)
        })
    })
}

fn select_top(keep: bool) {
    let cur = SELECTED.with(Cell::get);
    let top = with_visible_rows(|rows| (!keep || cur.is_none() || !rows.iter().any(|r| Some(r.id) == cur)).then(|| rows.first().map(|r| r.id)));
    if let Some(top) = top {
        SELECTED.with(|s| s.set(top));
    }
}

fn move_selection(delta: i64) {
    let sel = SELECTED.with(Cell::get);
    let next = with_visible_rows(|rows| {
        if rows.is_empty() {
            return None;
        }
        let i = rows.iter().position(|r| Some(r.id) == sel).map_or(-1, |i| i as i64);
        Some(rows[crate::lib::wrapFocus::wrap_index(i, delta, rows.len() as i64) as usize].id)
    });
    if let Some(id) = next {
        SELECTED.with(|s| s.set(Some(id)));
    }
}

fn selected_item() -> Option<Item> {
    let sel = SELECTED.with(Cell::get);
    with_visible_rows(|rows| rows.iter().find(|r| Some(r.id) == sel).or_else(|| rows.first()).map(|r| (*r).clone()))
}

/// The scroll's height; it centers the selected row.
const SCROLL_H: f32 = 460.0;
/// A row is at least its padding and border tall, so only rows this close to the selected one
/// can be on screen; the rest are never laid out (the result looks the same: with REACH rows of
/// at least ROW_MIN on a side, the centering is never clamped on that side).
const ROW_MIN: f32 = 2.0 * (SPACE_M + BORDER);
const REACH: usize = (SCROLL_H / ROW_MIN) as usize + 2;

fn hide() {
    window::set_visible("clipboard", false);
}

fn activate(item: &Item) {
    hide();
    copy_entry(item.id, &item.mime);
}

/// Whether the row needs the disk: a cut short text (its whole text) or a path (whether it exists).
fn needs_disk(e: &Entry) -> bool {
    !e.mime.starts_with("image/") && (e.preview.ends_with('…') && e.len <= 4096 || entry_path(e, None).is_some())
}

/// `disk` false (on the loop): no reads, a cut text counts as its preview and a video path as
/// present; `needs_disk` rows are made again with `disk` on a worker thread.
fn new_item(e: Entry, disk: bool) -> Item {
    let image = e.mime.starts_with("image/");
    let full = if disk { full_text(&e) } else { None };
    let path = entry_path(&e, full.as_deref());
    let video = path.as_deref().is_some_and(|p| is_video(p) && (!disk || std::path::Path::new(p).exists()));
    let chars = match &full {
        Some(t) => Some(t.chars().count()),
        None => (!e.preview.ends_with('…')).then(|| e.preview.chars().count()),
    };
    let search = format!("{}{}", if image { "image " } else { "" }, e.preview.to_lowercase());
    Item { id: e.id, pinned: e.pinned(), content: e.preview, path, image, video, chars, len: e.len, mime: e.mime, search }
}

/// Rebuilt from the history, keeping rows (and thumbnails) of entries still in it. New rows show
/// at once; those that need the disk are corrected once a worker has read it.
fn refresh_items() {
    let disk: Vec<Entry> = ITEMS.with(|i| {
        let mut old: HashMap<u64, Item> = i.take().into_iter().map(|x| (x.id, x)).collect();
        let mut disk = vec![];
        let items: Vec<Item> = crate::lib::clipboard::history()
            .into_iter()
            .map(|e| {
                if let Some(item) = old.remove(&e.id) {
                    return Item { pinned: e.pinned(), ..item };
                }
                if needs_disk(&e) {
                    disk.push(e.clone());
                }
                new_item(e, false)
            })
            .collect();
        *i.borrow_mut() = items;
        disk
    });
    items_changed();
    if disk.is_empty() {
        return;
    }
    runtime::spawn(async move {
        let Some(made) = runtime::blocking(move || disk.into_iter().map(|e| new_item(e, true)).collect::<Vec<_>>()).await else { return };
        // rows gone meanwhile (hidden, wipe) stay gone
        let mut made: HashMap<u64, Item> = made.into_iter().map(|x| (x.id, x)).collect();
        ITEMS.with(|i| {
            for item in i.borrow_mut().iter_mut() {
                if let Some(m) = made.remove(&item.id) {
                    *item = Item { pinned: item.pinned, ..m }; // pinned meanwhile, maybe
                }
            }
        });
        items_changed();
    });
}

fn items_changed() {
    // only the rows that get one keep their thumbnail
    let keep: Vec<u64> = media().iter().map(|x| x.id).collect();
    THUMBS.with(|t| t.borrow_mut().retain(|id, _| keep.contains(id)));
    select_top(true);
    request_thumbs();
    if let Some(w) = window::get("clipboard") {
        w.redraw();
    }
}

fn show_in_file_manager(file: &str) {
    if let Some(bus) = crate::lib::dbus::session() {
        let msg = crate::lib::dbus::method("org.freedesktop.FileManager1", "/org/freedesktop/FileManager1", "org.freedesktop.FileManager1", "ShowItems")
            .append2(vec![crate::lib::clipboard::uri(file)], "");
        bus.send(msg);
    }
}

fn with_file(want: Option<fn(&str) -> bool>, action: impl FnOnce(String, u64) + 'static) {
    let Some(item) = selected_item() else { return };
    let Some(path) = item.path else { return };
    if want.is_some_and(|w| !w(&path)) {
        return;
    }
    runtime::spawn(async move {
        // off the loop: any copied path gets here, one on a dead network mount included
        let p = path.clone();
        let exists = runtime::blocking(move || std::path::Path::new(&p).exists()).await == Some(true);
        if exists && window::get("clipboard").is_some_and(|w| w.visible()) {
            hide();
            action(path, item.id);
        }
    });
}

/// Deletes the selected entry; the one below it (above, at the end) is selected next.
fn delete_selected() {
    let Some(item) = selected_item() else { return };
    let next = with_visible_rows(|rows| {
        let i = rows.iter().position(|r| r.id == item.id)?;
        rows.get(i + 1).or_else(|| rows.get(i.checked_sub(1)?)).map(|r| r.id)
    });
    SELECTED.with(|s| s.set(next));
    crate::lib::clipboard::delete(item.id);
}

/// The link a copied text is: one http(s) URL and nothing else.
fn link(text: &str) -> Option<&str> {
    let t = text.trim();
    let web = ["http://", "https://"].iter().any(|p| t.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p)) && t.len() > p.len());
    (web && !t.contains(|c: char| c.is_whitespace() || c.is_control())).then_some(t)
}

/// Opens the selected entry in the browser if it is a link.
fn open_link() {
    let Some(item) = selected_item().filter(|i| !i.image && i.len <= 8192 && link(i.content.trim_end_matches('…')).is_some()) else { return };
    runtime::spawn(async move {
        // the row's text is cut at 100 chars
        let text = runtime::blocking(move || std::fs::read_to_string(entry_file(item.id, &item.mime)).ok()).await.flatten();
        if let Some(url) = text.as_deref().and_then(link)
            && window::get("clipboard").is_some_and(|w| w.visible())
        {
            hide();
            launch(&with_prefix(crate::settings::BROWSER, url.to_string()));
        }
    });
}

fn is_image(p: &str) -> bool {
    let l = p.to_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif", ".avif", ".bmp", ".svg"].iter().any(|e| l.ends_with(e))
}

/// Copies `src` into `dir` as `name`, or "name (1)" and so on: never over an existing file.
fn save_into(src: &str, dir: &str, name: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    // a copied path can name anything: opening a fifo would hang
    let mut from = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(src)?;
    if !from.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    std::fs::create_dir_all(dir)?;
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    for n in 0..1000 {
        let path = if n == 0 { format!("{dir}/{name}") } else { format!("{dir}/{stem} ({n}).{ext}") };
        let mut to = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        return std::io::copy(&mut from, &mut to).map(|_| ()).inspect_err(|_| {
            let _ = std::fs::remove_file(&path); // a partial copy
        });
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Saves a copied image or video to Downloads: files under their own name, image data by the time.
fn save_media(file: String) {
    let copied = crate::lib::clipboard::is_entry_file(&file);
    let time = crate::lib::time::format(crate::lib::time::now_secs() as i64, "%Y-%m-%d_%H-%M-%S");
    runtime::spawn(async move {
        let saved = runtime::blocking(move || {
            let base = file.rsplit('/').next().unwrap_or("");
            let name = if copied {
                let ext = base.rsplit('.').next().unwrap_or("png");
                format!("{time}.{ext}")
            } else {
                base.to_string()
            };
            save_into(&file, &crate::lib::xdg::user_dir("DOWNLOAD"), &name)
        });
        if !matches!(saved.await, Some(Ok(()))) {
            crate::lib::notifySend::notify_send("Clipboard", "warning", "Can't save file", vec![]);
        }
    });
}

fn with_prefix(prefix: &[&str], file: String) -> Vec<String> {
    prefix.iter().map(|s| s.to_string()).chain([file]).collect()
}

fn wipe() {
    hide();
    wipe_history();
}

/// Clears the whole history (index, entry files, decoded thumbnails) and the last compressed
/// video; for callers outside the dialog (the lockscreen).
pub fn wipe_history() {
    crate::lib::clipboard::wipe();
    THUMBS.with(|t| t.borrow_mut().clear());
    wipe_outputs();
}

pub fn clipboard() {
    let e = entry::new("");
    e.borrow_mut().on_change = Some(Rc::new(|text: &str| {
        QUERY.with(|q| *q.borrow_mut() = text.to_lowercase());
        // one pass: the top row, and whether it's the only one
        let (top, count) = with_visible_rows(|rows| (rows.first().map(|r| r.id), rows.len()));
        if text.is_empty() || count != 1 {
            SELECTED.with(|s| s.set(top));
            if let Some(w) = window::get("clipboard") {
                w.redraw();
            }
            return;
        }
        // a lone match is copied without Enter, unpainted: queued ahead of the key's redraw, which then
        // finds the window unmapped. On idle: the entry is borrowed here, and hiding clears it.
        runtime::idle_once(|| {
            // a later key in the same batch may have changed the query (that one redrew)
            let shown = window::get("clipboard").is_some_and(|w| w.visible());
            let typed = QUERY.with(|q| !q.borrow().is_empty());
            if let Some(item) = with_visible_rows(|rows| (rows.len() == 1).then(|| rows[0].clone())).filter(|_| shown && typed) {
                activate(&item);
            }
        });
    }));
    let ec = e.clone();
    let build = move |_: Option<&str>| {
        let base = window();
        let sel = SELECTED.with(Cell::get);
        let mut center = None;
        let (nodes, count) = with_visible_rows(|rows| {
            let count = rows.len();
            // with no selection the list shows from the top
            let at = rows.iter().position(|r| Some(r.id) == sel).unwrap_or(0);
            let mut nodes = vec![];
            for (i, item) in rows.iter().enumerate().take(at + REACH + 1).skip(at.saturating_sub(REACH)) {
                let selected = Some(item.id) == sel;
                let mut s = base.inherit();
                s.padding = Sides::all(SPACE_M);
                s = s.border(Sides::all(BORDER), if item.pinned { yellow() } else { dark4() });
                s.background = Some(dark2());
                s.margin.bottom = if i + 1 == count { 0.0 } else { BORDER };
                s.color = light1();
                if selected {
                    s = focus_outline(s);
                }
                let inner = item_node(&base, item, &s);
                if selected {
                    center = Some(nodes.len());
                }
                nodes.push(crate::lib::digitHint::digit_hint(Node::vbox(s, 0.0, vec![inner]), i));
            }
            (nodes, count)
        });
        // room for the first and last rows' outline inside the clip; the last row's hangs into the
        // card's padding, so the rows end as far from the border as they do at the sides
        let list = Node::vbox(Style { padding: Sides::trbl(SPACE_M, 0.0, BORDER, 0.0), ..base.inherit() }, 0.0, nodes);
        let scroll = Node::scroll(Style { margin: Sides::trbl(0.0, 0.0, -BORDER, 0.0), ..base.inherit() }, SCROLL_H, center, list).show(count > 0);
        let header = search_entry(&base, &ec);
        background_section(&base, header, Some(scroll), CARD_HEIGHT, CARD_WIDTH)
    };
    let ctrl = |k: Keysym, f: fn()| -> (Keysym, crate::lib::inputControl::Action) { (k, Rc::new(f)) };
    let w = input_control(
        "clipboard",
        build,
        Opts {
            // rows and thumbnails are already made (as entries land): nothing to wait for
            on_show: Some(Rc::new(|| {
                select_top(false);
                request_thumbs();
            })),
            focus: Some("entry"),
            actions: vec![
                ctrl(Keysym::Return, || {
                    if let Some(i) = selected_item() {
                        activate(&i);
                    }
                }),
                ctrl(Keysym::Up, || move_selection(-1)),
                ctrl(Keysym::Down, || move_selection(1)),
            ],
            ctrl_actions: vec![
                ctrl(Keysym::k, || move_selection(-1)),
                ctrl(Keysym::j, || move_selection(1)),
                ctrl(Keysym::c, || {
                    // copy 2nd recent entry
                    if let Some(i) = with_visible_rows(|rows| rows.get(1).map(|r| (*r).clone())) {
                        activate(&i);
                    }
                }),
                ctrl(Keysym::d, delete_selected),
                ctrl(Keysym::e, || with_file(Some(|f| !is_video(f)), |f, _| launch(&with_prefix(&["swappy", "-f"], f)))),
                ctrl(Keysym::g, || with_file(None, |f, _| launch(&with_prefix(crate::settings::IMAGE_VIEWER, f)))),
                ctrl(Keysym::m, || with_file(Some(is_video), |f, id| open_compress(&f, id))),
                ctrl(Keysym::t, || {
                    if let Some(path) = selected_item().filter(|i| i.image).and_then(|i| i.path) {
                        hide();
                        copy_file_text(path);
                    }
                }),
                ctrl(Keysym::n, || with_file(None, |f, _| show_in_file_manager(&f))),
                ctrl(Keysym::o, open_link),
                ctrl(Keysym::p, || with_file(Some(is_video), |f, _| launch(&with_prefix(&["mpv"], f)))),
                ctrl(Keysym::s, || with_file(Some(|f| is_video(f) || is_image(f)), |f, _| save_media(f))),
                ctrl(Keysym::t, || {
                    if let Some(i) = selected_item() {
                        crate::lib::clipboard::toggle_pin(i.id);
                    }
                }),
                ctrl(Keysym::y, || with_file(None, |f, _| crate::lib::clipboard::copy(&f))),
            ],
            on_key: Some(Rc::new(|ev| {
                // Shift+digit (or Ctrl+digit) copies that row, counted from the top whatever is scrolled into view
                if let Some(d) = ev.digit.filter(|_| (ev.ctrl || ev.shift) && !ev.alt) {
                    if let Some(i) = with_visible_rows(|rows| rows.get(usize::from(d) - 1).map(|r| (*r).clone())) {
                        activate(&i);
                    }
                    return true;
                }
                // Shift too: plain Ctrl+W sits next to Ctrl+E (edit), a roll onto it wiped the history
                let hit = ev.ctrl && ev.shift && ev.lower() == Keysym::w;
                if hit {
                    wipe();
                }
                hit
            })),
            entries: vec![EntryBinding { id: "entry", entry: e, on_activate: None, on_key: None }],
        },
    );
    w.watch(&streaming());
    streaming().subscribe(|| {
        request_thumbs(); // rows themselves just redraw (watched above): no refetch gap
    });
    // rows (and thumbnails) follow the history as copies land, so a show only draws
    crate::lib::clipboard::watch(refresh_items);
    // outputs may be unknown this early: thumbnails at the wrong scale are made again on change
    crate::ui::wayland::on_outputs(request_thumbs);
    refresh_items();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_web_links_open() {
        assert_eq!(link(" https://a.example/x?y=1\n"), Some("https://a.example/x?y=1"));
        assert_eq!(link("HTTP://a.example"), Some("HTTP://a.example"));
        for t in ["https://", "see https://a.example", "https://a.example b", "file:///etc/passwd", "javascript:1", "--new-tab", "é", ""] {
            assert_eq!(link(t), None, "{t}");
        }
    }

    #[test]
    fn saving_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("flurry-save-{}", std::process::id()));
        let d = dir.to_str().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let src = format!("{d}/src.png");
        std::fs::write(&src, "new").unwrap();
        let out = format!("{d}/out");
        save_into(&src, &out, "a.png").unwrap();
        std::fs::write(format!("{out}/a.png"), "old").unwrap();
        save_into(&src, &out, "a.png").unwrap();
        assert_eq!(std::fs::read(format!("{out}/a.png")).unwrap(), b"old");
        assert_eq!(std::fs::read(format!("{out}/a (1).png")).unwrap(), b"new");
        assert!(save_into(d, &out, "b.png").is_err()); // not a file
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_entry_paths() {
        let e = |mime: &str, preview: &str| entry_path(&Entry { id: 7, mime: mime.into(), len: 1 << 20, added: 0, preview: preview.into() }, None);
        assert_eq!(e("image/jpeg", "1x1"), Some(entry_file(7, "image/jpeg")));
        assert_eq!(e("text/uri-list", "file:///home/a/x%20y.mp4").as_deref(), Some("/home/a/x y.mp4"));
        assert_eq!(e("text/plain", "/tmp/a b"), None);
        assert_eq!(e("text/plain", "hello"), None);
        assert!(is_video("/a/B.MKV"));
        let pam = |hdr: &str, px: &[u8]| parse_pam([hdr.as_bytes(), px].concat()).map(|p| (p.width(), p.height()));
        assert_eq!(pam("P7\nWIDTH 2\nHEIGHT 1\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n", &[1, 2, 3, 255, 4, 5, 6, 255]), Some((2, 1)));
        assert_eq!(pam("P7\nWIDTH 2\nHEIGHT 1\nDEPTH 4\nMAXVAL 255\nENDHDR\n", &[1, 2, 3, 255]), None);
        assert_eq!(pam("P7\nWIDTH 1\nHEIGHT 1\nDEPTH 3\nMAXVAL 255\nENDHDR\n", &[1, 2, 3]), None);
        // multibyte after a broken escape: kept, never a panic
        assert_eq!(e("text/plain", "file:%aé").as_deref(), Some("/%aé"));
    }

    #[test]
    fn ffmpeg_sandbox_args() {
        assert_eq!(demuxer("/a/B.MP4"), Some("mov"));
        assert_eq!(demuxer("/a/b.webm"), Some("matroska"));
        assert_eq!(demuxer("/a/b.avi"), Some("avi"));
        assert_eq!(demuxer("/a/b.ts"), None);
        let cmd = ffmpeg_sandbox(std::path::Path::new("/nix/store/x/bin/ffmpeg"), "mov", "scale=1:1");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let at = |a: &str| args.iter().position(|x| x == a);
        let sep = at("--").unwrap();
        // bwrap's part: every namespace, nothing writable or shared, the filter
        for flag in ["--unshare-all", "--unshare-user", "--disable-userns", "--die-with-parent", "--new-session", "--clearenv"] {
            assert!(at(flag).is_some_and(|i| i < sep), "{flag}");
        }
        assert!(!args[..sep].iter().any(|a| matches!(a.as_str(), "--bind" | "--bind-try" | "--dev-bind" | "--share-net" | "--proc")));
        assert_eq!(args[at("--seccomp").unwrap() + 1], "4");
        // ffmpeg's: the fd only, one demuxer, video decoders only, the first video stream
        assert_eq!(args[at("-protocol_whitelist").unwrap() + 1], "fd");
        assert_eq!(args[at("-format_whitelist").unwrap() + 1], "mov");
        assert_eq!(args[at("-codec_whitelist").unwrap() + 1], VIDEO_DECODERS);
        assert!(at("-max_pixels").unwrap() < at("-i").unwrap());
        assert_eq!(args[at("-i").unwrap() + 1], "fd:");
        assert_eq!(args[at("-map").unwrap() + 1], "0:v:0");
    }

    /// The real thing where it can run (bwrap needs unprivileged user namespaces).
    #[test]
    fn sandboxed_video_thumb() {
        let usable = |exe: &str, args: &[&str]| Command::new(exe).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        let Some(ffmpeg) = on_path("ffmpeg") else { return eprintln!("skipped: no ffmpeg") };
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
        let dir = std::env::temp_dir().join(format!("flurry-thumb-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        let src = ["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=10", "-f", "lavfi", "-i", "sine", "-t", "1"];
        assert!(usable(ffmpeg.to_str().unwrap(), &[&src[..], &["-c:v", "mpeg4", "-c:a", "aac", video.to_str().unwrap()]].concat()));
        let scale = "scale=w=100:h=100:force_original_aspect_ratio=decrease,format=rgba";
        let pix = parse_pam(video_thumb(video.to_str().unwrap(), scale).expect("thumbnail")).expect("pam");
        assert_eq!((pix.width(), pix.height()), (100, 56));
        // a symlink to it is no file of the history's
        let link = dir.join("link.mp4");
        std::os::unix::fs::symlink(&video, &link).unwrap();
        assert!(video_thumb(link.to_str().unwrap(), scale).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
