// Random wallpaper from settings' WALLPAPER_DIR: an upright JPEG (snowflake's wallpaper-optimize
// makes them so, sized to cover the outputs), decoded at its own size straight into exactly one
// shm buffer. Every monitor's background surface cover-crops it, and BackgroundSection headers and
// the lockscreen draw from the same memory.

use std::cell::Cell;
use std::rc::Rc;

use crate::settings::WALLPAPER_DIR;
use crate::ui::image;
use crate::ui::node::{self, Img, Kind, Look, Node, Sides, Style};
use crate::ui::runtime;
use crate::ui::state::global_state;
use crate::ui::wayland::{Anchor, Layer, ShmImage, ShmPixels};
use crate::ui::window::{Spec, Win};

#[derive(Clone)]
pub struct Wallpaper {
    pub path: String,
    pub shm: Rc<ShmImage>,
}

impl PartialEq for Wallpaper {
    fn eq(&self, o: &Self) -> bool {
        Rc::ptr_eq(&self.shm, &o.shm)
    }
}

thread_local! {
    static LOADING: Cell<bool> = const { Cell::new(false) };
    /// asked for while a decode ran: runs once it lands
    static QUEUED: Cell<bool> = const { Cell::new(false) };
}

global_state! {
    pub fn current() -> Option<Wallpaper> = None;
}

/// JPEGs under `dir`: only regular files (symlinks followed) named like one, so a video or a FIFO
/// is never read.
fn list_files(dir: &str, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = format!("{dir}/{}", e.file_name().to_string_lossy());
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            list_files(&p, out);
        } else if p.rsplit_once('.').is_some_and(|(_, x)| ["jpg", "jpeg"].iter().any(|e| x.eq_ignore_ascii_case(e))) && std::fs::metadata(&p).is_ok_and(|m| m.is_file()) {
            out.push(p);
        }
    }
}

fn wallpaper_dir() -> String {
    if WALLPAPER_DIR.starts_with('/') { WALLPAPER_DIR.to_string() } else { format!("{}/{WALLPAPER_DIR}", crate::lib::xdg::home_dir()) }
}

/// A random file other than `cur`, decoded into shared memory; a few candidates are tried in case
/// one is broken or not optimized. Runs on a worker thread (listing included).
fn load(cur: Option<String>) -> Option<(String, ShmPixels)> {
    let mut files = vec![];
    list_files(&wallpaper_dir(), &mut files);
    files.retain(|f| Some(f) != cur.as_ref());
    for _ in 0..3 {
        if files.is_empty() {
            break;
        }
        let Some(i) = crate::lib::random::below(files.len() as u64).map(|i| i as usize) else { break };
        let path = files.swap_remove(i);
        let decoded = std::fs::read(&path).ok().and_then(|b| image::decode_jpeg_into(&b, image::WALLPAPER_PIXELS, ShmPixels::new));
        if let Some(p) = decoded {
            return Some((path, p));
        }
    }
    None
}

/// Shows another random wallpaper once it's decoded (only one image is ever held). Decodes never
/// block the loop (lock, unlock, startup).
pub fn random_wallpaper() {
    if LOADING.with(|l| l.replace(true)) {
        QUEUED.with(|q| q.set(true));
        return;
    }
    let cur = current().with(|c| c.as_ref().map(|c| c.path.clone()));
    runtime::spawn(async move {
        let loaded = runtime::blocking(move || load(cur)).await.flatten();
        LOADING.with(|l| l.set(false));
        if let Some((path, pixels)) = loaded {
            current().set(Some(Wallpaper { path, shm: ShmImage::from_pixels(pixels) }));
            warm_blurs();
        }
        // queued against what's showing now
        if QUEUED.with(|q| q.replace(false)) {
            random_wallpaper();
        }
    });
}

/// Makes the headers' blurs of the wallpaper up now, on a worker thread: the next window to open
/// finds its own done.
pub fn warm_blurs() {
    runtime::spawn(make_blurs());
}

/// `warm_blurs`, resolving once they are there.
pub async fn make_blurs() {
    let Some(cur) = current().peek() else { return };
    let img = Img::Shm(cur.shm.clone());
    let specs = node::missing_blurs(&img);
    if specs.is_empty() {
        return;
    }
    let (map, w, h) = (cur.shm.mapped(), cur.shm.width, cur.shm.height);
    let blurs = runtime::blocking(move || tiny_skia::PixmapRef::from_bytes((*map).as_ref(), w, h).map(|p| node::render_blurs(&specs, p)));
    // another wallpaper meanwhile: its own are on their way
    if let Some(blurs) = blurs.await.flatten()
        && current().with(|c| c.as_ref() == Some(&cur))
    {
        node::adopt_blurs(&img, blurs);
    }
}

/// The wallpaper behind a BackgroundSection header; until there is one, the tint alone.
pub fn backdrop(style: Style, look: Look) -> Node {
    // only the image Rc: no copy of the path per build
    match current().with(|c| c.as_ref().map(|w| w.shm.clone())) {
        Some(shm) => Node::new(Kind::Backdrop { pixmap: Img::Shm(shm), look }, style),
        None => Node::hbox(Style { background: Some(look.tint), margin: Sides::all(-look.bleed), ..style }, 0.0, vec![]),
    }
}

pub fn wallpaper_window() -> Rc<Win> {
    let spec = Spec { name: "wallpaper", layer: Layer::Background, anchor: Anchor::all(), exclusive: -1, input: false, per_monitor: true, ..Default::default() };
    let w = Win::new(spec, |_| Node::label(Style::default(), ""));
    let apply = |w: &Rc<Win>| {
        if let Some(cur) = current().peek() {
            w.show();
            w.set_image(cur.shm);
        }
    };
    let win = Rc::downgrade(&w);
    current().subscribe(move || {
        if let Some(w) = win.upgrade() {
            apply(&w);
        }
        crate::ui::window::redraw_all(); // headers draw from it
    });
    apply(&w);
    w
}
