// Copying and the clipboard history, in-process over wlr-data-control.
// History: one file per entry (raw bytes, named by content hash) and an index of
// `id\tmime\tlen\tadded\tpreview` lines, newest first, in $XDG_RUNTIME_DIR/flurry/clipboard: a
// tmpfs, so copies (passwords from apps that don't mark them included) never reach the disk, a
// backup or a sync, and go at logout; entries also expire after TTL_SECS, on one wall-clock timer
// set for the oldest entry (none while the history is empty). Hashing and file writes run on
// worker threads, one job at a time; HISTORY itself only changes on the loop.

use std::cell::{Cell, RefCell};
use std::os::unix::fs::DirBuilderExt;
use std::rc::Rc;
use std::sync::Arc;

use crate::lib::time::{WallTimer, at_wall};
use crate::lib::xdg::write_atomic;
use crate::ui::entry::Secret;
use crate::ui::runtime::{blocking, spawn};
use crate::ui::wayland;

const TEXT: [&str; 5] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"];
/// Offered with secrets: clipboard managers (this history too) skip such selections.
const SECRET_HINT: &str = wayland::SECRET_HINT;
/// Entries kept; the oldest go first.
const CAP: usize = 500;
/// Bigger selections aren't recorded.
const MAX_BYTES: usize = 32 << 20;
/// All entry files together (memory: the runtime dir is a tmpfs); the oldest go first past it.
const BUDGET: u64 = 64 << 20;
/// An entry's lifetime, from its last copy.
const TTL_SECS: u64 = 3600;
/// `added` of a pinned entry: it never expires and is never trimmed, only deleted or wiped.
const PINNED: u64 = u64::MAX;

/// One copy of `data`, wiped once the last offer goes.
fn offer(mimes: &[&str], data: Vec<u8>) -> Vec<(String, Arc<wayland::Payload>)> {
    let data = Arc::new(wayland::Payload::new(Secret::new(data)));
    mimes.iter().map(|m| (m.to_string(), data.clone())).collect()
}

/// Selections set here list `wayland::OWN_MIME`: the history records them directly instead of
/// reading them back through a pipe.
fn set(offers: Vec<(String, Arc<wayland::Payload>)>) -> Option<u64> {
    wayland::set_selection(Arc::new(offers))
}

pub fn copy(text: &str) {
    set(offer(&TEXT, text.as_bytes().to_vec()));
    record("text/plain", text.as_bytes().to_vec());
}

pub fn uri(path: &str) -> String {
    let mut s = String::from("file://");
    for b in path.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'/'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
            | b':'
            | b'@' => s.push(b as char),
            _ => s += &format!("%{b:02X}"),
        }
    }
    s
}

pub fn copy_uri(path: &str) {
    let data = uri(path) + "\r\n";
    set(offer(&["text/uri-list"], data.as_bytes().to_vec()));
    record("text/uri-list", data.into_bytes());
}

pub fn copy_login(user: &str, password: &str) {
    record("text/plain", user.as_bytes().to_vec());
    copy_sensitive(password);
}

/// Never stored in the history; cleared once pasted, or after 15s.
pub fn copy_sensitive(text: &str) {
    let mut offers = offer(&TEXT, text.as_bytes().to_vec());
    offers.push((SECRET_HINT.into(), Arc::new(wayland::Payload::new(Secret::new(b"secret".to_vec())))));
    if let Some(token) = set(offers) {
        wayland::clear_after_paste(token, SECRET_HINT);
        let _ = crate::ui::runtime::timeout(15_000, move || wayland::clear_selection(token));
    }
}

pub fn copy_png(png: Vec<u8>) {
    set(offer(&["image/png"], png.clone()));
    record("image/png", png);
}

/// Copies a history entry back as what it was copied as.
pub fn copy_entry(id: u64, mime: &str) {
    let (path, mime) = (entry_file(id, mime), mime.to_string());
    spawn(async move {
        let Some(data) = blocking(move || std::fs::read(path).ok()).await.flatten() else { return };
        set(stored_offer(&mime, data));
        promote(id);
    });
}

/// What an entry stored as `mime` is offered as.
fn stored_offer(mime: &str, data: Vec<u8>) -> Vec<(String, Arc<wayland::Payload>)> {
    let mut mimes = if mime.starts_with("image/") { vec![mime] } else { TEXT.to_vec() };
    if mime == "text/uri-list" {
        mimes.insert(0, mime); // paste the ACTUAL file
    }
    offer(&mimes, data)
}

/// Moves the entry to the top under its own id (older entries' ids aren't the content hash).
fn promote(id: u64) {
    spawn(async move {
        let disk = DISK.with(Clone::clone);
        let _turn = disk.lock().await;
        let index = with_history(|h| {
            let i = h.iter().position(|e| e.id == id)?;
            h[..=i].rotate_right(1);
            // a copy again: its lifetime starts over
            if !h[0].pinned() {
                h[0].added = now();
            }
            Some(format_index(h))
        });
        let Some(index) = index else { return };
        changed();
        write_index(index).await;
    });
}

// ---------------------------------------------------------------- history

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub mime: String,
    /// the entry file's size
    pub len: u64,
    /// when it was last copied (unix seconds): it expires TTL_SECS later; PINNED: never
    pub added: u64,
    /// text: whitespace collapsed, cut at 100 chars; images: WxH
    pub preview: String,
}

impl Entry {
    pub fn pinned(&self) -> bool {
        self.added == PINNED
    }
}

thread_local! {
    /// the focused window's app_id (or X11 class): copies made while it is one of
    /// settings::CLIPBOARD_EXCLUDE aren't recorded (data-control doesn't name a selection's source;
    /// copying takes input, so it is the focused app's)
    static FOCUSED_APP: RefCell<String> = const { RefCell::new(String::new()) };
    /// newest first, read on first use. Entries go past CAP/BUDGET, TTL_SECS after their last copy,
    /// on wipe or at logout (tmpfs); SECRET_HINT selections and excluded apps' are never recorded.
    static HISTORY: RefCell<Option<Vec<Entry>>> = const { RefCell::new(None) };
    /// the index exists but couldn't be read: neither overwritten nor cleaned up after, this run
    static LOAD_FAILED: Cell<bool> = const { Cell::new(false) };
    static ON_CHANGE: RefCell<Option<Rc<dyn Fn()>>> = RefCell::default();
    /// disk jobs (records, wipes, cleanup), one at a time and in order
    static DISK: Rc<crate::ui::runtime::Queue> = Rc::default();
    /// bumped by wipe: a record started before it is dropped
    static WIPES: Cell<u64> = const { Cell::new(0) };
    /// the selection waiting to be recorded: only the latest, however fast they come
    static PENDING: RefCell<Option<(String, Vec<u8>)>> = const { RefCell::new(None) };
    /// a record task is waiting for its disk turn (it takes PENDING then)
    static QUEUED: Cell<bool> = const { Cell::new(false) };
    /// fires when the oldest entry's TTL ends; none while the history is empty
    static EXPIRY: RefCell<Option<WallTimer>> = const { RefCell::new(None) };
}

/// No runtime dir, no history: there is no private tmpfs to keep it in.
fn dir() -> Option<String> {
    crate::lib::xdg::runtime_dir().map(|run| format!("{run}/flurry/clipboard"))
}

/// Where older versions kept the history, on disk: removed on start.
fn old_disk_dir() -> String {
    format!("{}/flurry/clipboard", crate::lib::xdg::cache_dir())
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn index_path() -> Option<String> {
    Some(format!("{}/index", dir()?))
}

/// Images keep an extension so editors and viewers open the file as is.
pub fn entry_file(id: u64, mime: &str) -> String {
    let ext = match mime {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        _ => "",
    };
    format!("{}/{id}{ext}", dir().unwrap_or_default())
}

/// Whether `path` is an entry's own file (image data), not one that was copied.
pub fn is_entry_file(path: &str) -> bool {
    dir().is_some_and(|d| std::path::Path::new(path).parent() == Some(std::path::Path::new(&d)))
}

fn parse_index(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|l| {
            // previews never hold tabs
            let mut p = l.splitn(5, '\t');
            let (id, mime, len, added, preview) = (p.next()?.parse().ok()?, p.next()?.to_string(), p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?);
            Some(Entry { id, mime, len, added, preview: preview.into() })
        })
        .collect()
}

fn format_index(entries: &[Entry]) -> String {
    entries.iter().map(|e| format!("{}\t{}\t{}\t{}\t{}\n", e.id, e.mime, e.len, e.added, e.preview)).collect()
}

fn load() -> Vec<Entry> {
    let Some(index) = index_path() else { return vec![] };
    match std::fs::read(index) {
        Ok(b) => {
            let text = String::from_utf8_lossy(&b);
            let entries = parse_index(&text);
            if entries.len() != text.lines().count() {
                // an unknown line names a file cleanup would delete: leave the history on disk alone
                eprintln!("flurry: clipboard index: unreadable lines: history kept on disk as is");
                LOAD_FAILED.with(|f| f.set(true));
            }
            entries
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => {
            eprintln!("flurry: clipboard index: {e}: history kept on disk as is");
            LOAD_FAILED.with(|f| f.set(true));
            vec![]
        }
    }
}

fn with_history<R>(f: impl FnOnce(&mut Vec<Entry>) -> R) -> R {
    HISTORY.with(|h| f(h.borrow_mut().get_or_insert_with(load)))
}

/// Writes the index off the loop; false if it wasn't written.
async fn write_index(index: String) -> bool {
    if LOAD_FAILED.with(Cell::get) {
        return false;
    }
    let Some(path) = index_path() else { return false };
    blocking(move || write_atomic(&path, index.as_bytes(), 0o600).is_ok()).await.unwrap_or(false)
}

/// FNV-1a 64: stable across builds, so ids (file names) stay valid.
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

pub fn history() -> Vec<Entry> {
    with_history(|h| h.clone())
}

fn changed() {
    arm_expiry();
    if let Some(f) = ON_CHANGE.with(|c| c.borrow().clone()) {
        f();
    }
}

fn preview(mime: &str, data: &[u8]) -> Option<String> {
    if mime.starts_with("image/") {
        return crate::ui::image::dims(data).map(|(w, h)| format!("{w}x{h}"));
    }
    // the index line is shown: hidden characters (bidi overrides, zero-width) dropped like any untrusted text
    let text = crate::lib::sanitize::sanitize_display(&String::from_utf8_lossy(&data[..data.len().min(4096)])).split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(100) {
        Some((i, _)) => Some(format!("{}…", &text[..i])),
        None => (!text.is_empty()).then_some(text),
    }
}

/// Identical content moves to the top instead of repeating.
fn record(mime: &str, data: Vec<u8>) {
    if data.len() > MAX_BYTES || dir().is_none() {
        return;
    }
    PENDING.with(|p| *p.borrow_mut() = Some((mime.to_string(), data)));
    if QUEUED.with(|q| q.replace(true)) {
        return;
    }
    spawn(async move {
        let disk = DISK.with(Clone::clone);
        let _turn = disk.lock().await;
        QUEUED.with(|q| q.set(false));
        // a wipe clears PENDING; one during the work below drops it
        let Some((mime, data)) = PENDING.with(|p| p.borrow_mut().take()) else { return };
        let wipes = WIPES.with(Cell::get);
        // files the history already has needn't be written again
        let known: Vec<(u64, u64)> = with_history(|h| h.iter().map(|e| (e.id, e.len)).collect());
        let entry = blocking(move || {
            let preview = preview(&mime, &data)?;
            let (id, len) = (fnv1a(&data), data.len() as u64);
            let path = entry_file(id, &mime);
            // same id and length: still a collision unless the stored bytes match
            if !known.contains(&(id, len)) || std::fs::read(&path).ok().as_deref() != Some(&data[..]) {
                let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir()?);
                if let Err(e) = write_atomic(&path, &data, 0o600) {
                    eprintln!("flurry: clipboard entry {path}: {e}");
                    return None;
                }
            }
            Some(Entry { id, mime, len, added: now(), preview })
        })
        .await
        .flatten();
        let Some(mut entry) = entry else { return };
        if WIPES.with(Cell::get) != wipes {
            return;
        }
        let update = with_history(|h| {
            // a pinned entry copied again stays pinned
            if h.iter().any(|e| e.id == entry.id && e.pinned()) {
                entry.added = PINNED;
            }
            // a repeat of the newest: only its lifetime starts over (index unchanged otherwise)
            if h.first().is_some_and(|e| (e.id, &e.mime, e.len, &e.preview) == (entry.id, &entry.mime, entry.len, &entry.preview)) {
                h[0].added = entry.added;
                return Some((format_index(h), vec![]));
            }
            // same id: a repeat, or a collision whose file was just replaced
            h.retain(|e| e.id != entry.id);
            h.insert(0, entry);
            let dropped = trim(h);
            Some((format_index(h), dropped))
        });
        let Some((index, dropped)) = update else { return };
        changed();
        write_index_without(index, dropped).await;
    });
}

/// Writes the index, then deletes the files of the entries `gone` from it: files go only once the
/// index no longer names them.
async fn write_index_without(index: String, gone: Vec<Entry>) {
    if write_index(index).await {
        blocking(move || {
            for e in gone {
                let _ = std::fs::remove_file(entry_file(e.id, &e.mime));
            }
        })
        .await;
    }
}

/// The oldest entries past CAP or BUDGET taken out of `h`. Pinned ones count first and stay, as
/// does the newest.
fn trim(h: &mut Vec<Entry>) -> Vec<Entry> {
    let pins = h.iter().filter(|e| e.pinned());
    let (mut count, mut total) = pins.fold((0, 0), |(n, t), e| (n + 1, t + e.len));
    let mut newest = true;
    h.extract_if(.., |e| {
        let first = std::mem::take(&mut newest);
        if e.pinned() {
            return false;
        }
        count += 1;
        total += e.len;
        !first && (count > CAP || total > BUDGET)
    })
    .collect()
}

/// Deletes one entry, pinned or not.
pub fn delete(id: u64) {
    spawn(async move {
        let disk = DISK.with(Clone::clone);
        let _turn = disk.lock().await;
        let update = with_history(|h| {
            let i = h.iter().position(|e| e.id == id)?;
            let gone = h.remove(i);
            Some((format_index(h), vec![gone]))
        });
        let Some((index, gone)) = update else { return };
        changed();
        write_index_without(index, gone).await;
    });
}

/// Pins the entry, or unpins it (its lifetime starts over).
pub fn toggle_pin(id: u64) {
    spawn(async move {
        let disk = DISK.with(Clone::clone);
        let _turn = disk.lock().await;
        let index = with_history(|h| {
            let e = h.iter_mut().find(|e| e.id == id)?;
            e.added = if e.pinned() { now() } else { PINNED };
            Some(format_index(h))
        });
        let Some(index) = index else { return };
        changed();
        write_index(index).await;
    });
}

/// The entries past their TTL taken out of `h` (whatever their order: the clock may have moved).
fn take_expired(h: &mut Vec<Entry>, now: u64) -> Vec<Entry> {
    let cutoff = now.saturating_sub(TTL_SECS);
    h.extract_if(.., |e| e.added <= cutoff).collect()
}

/// When the next entry expires (unix seconds): the oldest one's TTL end, None if none can.
fn next_expiry(h: &[Entry]) -> Option<u64> {
    h.iter().filter(|e| !e.pinned()).map(|e| e.added).min().map(|a| a.saturating_add(TTL_SECS))
}

/// One wall-clock timer for the oldest entry, replacing the last: no wakeups while nothing can
/// expire, and time asleep counts (a clock change runs it early: `expire` finds nothing and sets
/// it again).
fn arm_expiry() {
    let at = with_history(|h| next_expiry(h));
    let timer = at.and_then(|at| at_wall(at, expire));
    EXPIRY.with(|e| *e.borrow_mut() = timer);
}

/// Drops the entries past their TTL (index first, then their files).
fn expire() {
    spawn(async {
        let disk = DISK.with(Clone::clone);
        let _turn = disk.lock().await;
        let update = with_history(|h| {
            let gone = take_expired(h, now());
            (!gone.is_empty()).then(|| (format_index(h), gone))
        });
        // nothing due (the clock was set, or the start): only the timer is set again
        let Some((index, gone)) = update else { return arm_expiry() };
        changed();
        write_index_without(index, gone).await;
    });
}

pub fn wipe() {
    WIPES.with(|w| w.set(w.get() + 1));
    PENDING.with(|p| p.borrow_mut().take());
    with_history(Vec::clear);
    // the files are gone below: the next index may be written again
    LOAD_FAILED.with(|f| f.set(false));
    changed();
    spawn(async {
        let disk = DISK.with(Clone::clone);
        let _turn = disk.lock().await;
        blocking(|| dir().map(std::fs::remove_dir_all)).await;
    });
}

/// Files the index doesn't name (a crash between writes): deleted, off the loop.
fn cleanup() {
    spawn(async {
        let disk = DISK.with(Clone::clone);
        let _turn = disk.lock().await;
        let keep: Vec<String> = with_history(|h| h.iter().map(|e| entry_file(e.id, &e.mime)).collect());
        // an unreadable index names nothing: every file would go
        if LOAD_FAILED.with(Cell::get) {
            return;
        }
        blocking(move || {
            // older versions' history on disk (plaintext copies, kept forever): gone
            let _ = std::fs::remove_dir_all(old_disk_dir());
            let (Some(dir), Some(index)) = (dir(), index_path()) else { return };
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let p = e.path().to_string_lossy().into_owned();
                if p != index && !keep.contains(&p) {
                    let _ = std::fs::remove_file(&p);
                }
            }
        })
        .await;
    });
}

/// Records every new selection from here on (file lists preferred, then text, then images);
/// `on_change` runs whenever the history changes.
pub fn watch(on_change: impl Fn() + 'static) {
    ON_CHANGE.with(|c| *c.borrow_mut() = Some(Rc::new(on_change)));
    cleanup();
    expire();
    track_focused_app();
    wayland::on_selection(|mimes| {
        // cleared, or the app that copied it exited: it stays cleared (password managers clear
        // their copies that way); the history still has it
        let Some(mimes) = mimes else { return };
        let has = |m: &str| mimes.iter().any(|x| x == m);
        // secrets aren't kept; flurry's own copies were recorded already
        if has(SECRET_HINT) || has(wayland::OWN_MIME) || FOCUSED_APP.with(|a| excluded(&a.borrow())) {
            return;
        }
        // file managers offer the paths as text too: keep them as files
        let Some(mime) = ["text/uri-list"].into_iter().chain(TEXT).chain(["image/png", "image/jpeg"]).find(|m| has(m)) else { return };
        let stored = if TEXT.contains(&mime) { "text/plain" } else { mime };
        wayland::read_selection(mime, MAX_BYTES, 5000, move |data| {
            if let Some(d) = data {
                record(stored, d);
            }
        });
    });
}

fn excluded(app: &str) -> bool {
    !app.is_empty() && crate::settings::CLIPBOARD_EXCLUDE.contains(&app)
}

/// A window's app_id, or its X11 class (Xwayland).
fn app_of(node: &crate::lib::json::Json) -> String {
    node.get("app_id").str().or_else(|| node.get("window_properties").get("class").str()).unwrap_or("").to_string()
}

/// FOCUSED_APP from the tree once, then from sway's focus events.
fn track_focused_app() {
    fn focused(n: &crate::lib::json::Json) -> Option<String> {
        if n.get("focused").bool() == Some(true) {
            return Some(app_of(n));
        }
        n.get("nodes").arr().iter().chain(n.get("floating_nodes").arr()).find_map(focused)
    }
    if let Some(app) = crate::lib::sway::tree_now().as_ref().and_then(focused) {
        FOCUSED_APP.with(|a| *a.borrow_mut() = app);
    }
    crate::lib::sway::subscribe(&["window", "workspace"], |ev| {
        if ev.get("change").str() != Some("focus") {
            return;
        }
        let window = ev.get("container");
        let app = if *window != crate::lib::json::Json::Null {
            app_of(window)
        } else if ev.get("current").get("focus").arr().is_empty() {
            String::new() // an empty workspace: no app has the focus
        } else {
            return; // a workspace with windows: its window's own focus event follows
        };
        FOCUSED_APP.with(|a| *a.borrow_mut() = app);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_escapes_like_glib() {
        assert_eq!(uri("/tmp/a b/ü.mp4"), "file:///tmp/a%20b/%C3%BC.mp4");
    }

    #[test]
    fn index_round_trips() {
        let e = vec![
            Entry { id: 7, mime: "text/plain".into(), len: 4, added: 1_800_000_000, preview: "a\u{a0}b".into() },
            Entry { id: 1, mime: "image/png".into(), len: 100, added: 5, preview: "1x1".into() },
        ];
        assert_eq!(parse_index(&format_index(&e)), e);
        // a torn or foreign line is skipped, never a panic
        assert_eq!(parse_index("x\ty\tz\n3\ttext/plain\n4\ttext/plain\tx\ty\n").len(), 0);
        // the older index formats (no sizes, no times) are no longer read
        assert!(parse_index("3\ttext/plain\tdeleted entry\n").is_empty());
        assert!(parse_index("3\ttext/plain\t4\tsome text\n").is_empty());
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(preview("text/plain", b"  second line\n\tthird line ").as_deref(), Some("second line third line"));
        assert_eq!(preview("text/plain", " \n".as_bytes()), None);
        assert_eq!(preview("text/plain", "é".repeat(101).as_bytes()), Some(format!("{}…", "é".repeat(100))));
        let png = [&[0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 13, b'I', b'H', b'D', b'R'][..], &1920u32.to_be_bytes(), &1080u32.to_be_bytes()].concat();
        assert_eq!(preview("image/png", &png).as_deref(), Some("1920x1080"));
        assert_eq!(preview("image/png", b"not an image"), None);
        assert_eq!(entry_file(5, "image/jpeg"), format!("{}/5.jpg", dir().unwrap_or_default()));
    }

    #[test]
    fn entries_expire() {
        let e = |id, added| Entry { id, mime: "text/plain".into(), len: 1, added, preview: "x".into() };
        let now = 10 * TTL_SECS;
        let mut h = vec![e(1, now), e(2, now - TTL_SECS + 1), e(3, now - TTL_SECS), e(4, now + 50), e(5, 0)];
        let gone: Vec<u64> = take_expired(&mut h, now).iter().map(|e| e.id).collect();
        assert_eq!(gone, [3, 5]);
        assert_eq!(h.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2, 4]);
        // the timer waits for the oldest left, exactly when take_expired would take it
        let at = next_expiry(&h).expect("entries left");
        assert_eq!(at, now + 1);
        assert!(take_expired(&mut h.clone(), at - 1).is_empty());
        assert_eq!(take_expired(&mut h, at).iter().map(|e| e.id).collect::<Vec<_>>(), [2]);
        // no history: no timer
        assert_eq!(next_expiry(&[]), None);
        // pinned: never due, no timer of its own, and kept across a restart
        let mut pins = vec![e(6, PINNED)];
        assert!(take_expired(&mut pins, now).is_empty());
        assert_eq!(next_expiry(&pins), None);
        assert!(parse_index(&format_index(&pins))[0].pinned());
    }

    #[test]
    fn trimming_spares_pins_and_the_newest() {
        let e = |id, added, len| Entry { id, mime: "text/plain".into(), len, added, preview: "x".into() };
        let ids = |h: &[Entry]| h.iter().map(|e| e.id).collect::<Vec<_>>();
        let mut h = vec![e(1, 9, BUDGET), e(2, 8, 1), e(3, PINNED, 1), e(4, 7, 1)];
        assert_eq!(ids(&trim(&mut h)), [2, 4]);
        assert_eq!(ids(&h), [1, 3]);
        let mut h: Vec<Entry> = (0..CAP as u64 + 2).map(|i| e(i, if i == CAP as u64 + 1 { PINNED } else { 1 }, 1)).collect();
        assert_eq!(ids(&trim(&mut h)), [CAP as u64 - 1, CAP as u64]);
        assert_eq!(h.len(), CAP);
    }

    #[test]
    fn expiry_is_armed_only_with_entries() {
        let armed = || EXPIRY.with(|e| e.borrow().is_some());
        HISTORY.with(|h| *h.borrow_mut() = Some(vec![Entry { id: 1, mime: "text/plain".into(), len: 1, added: now(), preview: "x".into() }]));
        arm_expiry();
        assert!(armed());
        with_history(Vec::clear);
        arm_expiry();
        assert!(!armed());
    }

    #[test]
    fn history_lives_in_the_runtime_dir() {
        // tmpfs, never $XDG_CACHE_HOME (both set in the dev shell and on the desktop)
        if let (Some(run), Some(d)) = (crate::lib::xdg::runtime_dir(), dir()) {
            assert!(d.starts_with(&run));
            assert_ne!(d, old_disk_dir());
        }
        assert!(excluded("org.keepassxc.KeePassXC"));
        assert!(!excluded(""));
        assert!(!excluded("firefox"));
    }
}
