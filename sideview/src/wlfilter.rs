// A filtering Wayland proxy for the sideview's web process. The broker (broker.rs) listens on a
// socket that is the only compositor socket inside the web sandbox, and relays each connection to
// the real one, hiding every global that isn't in ALLOWED: a page exploit gets no virtual keyboard
// or pointer, screen capture, clipboard monitoring (data-control), input method, window list,
// gamma or output control. sway's own wp-security-context-v1 can't be used: it hides layer-shell,
// which the panel is.
//
// Only the registry is understood: wl_display.get_registry requests name the registry objects;
// their global events are dropped unless allowed (and their global_remove with them), and a bind
// of any name not announced as allowed ends the connection. Everything else is relayed as is,
// message by message, with its file descriptors. Besides, layer-shell (the web process is the
// panel) is held to the panel's one overlay surface (`Filter`, counted across connections), up only
// while flurry shows the panel (no keyboard, selection or clicks for a hidden one: sway leaves it the
// keyboard on an empty workspace, so its keys and reads of the selection stop here too), its keyboard
// exclusive only while flurry says focused, every surface to the panel's bounds (viewport
// destinations, buffer sizes, subsurface positions; no cursor or drag icon surfaces), and a
// connection's unrelayed bytes and descriptors are capped.
// std + libc only: flurry's Cargo.toml tests it (CI can't build Servo).

use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;

/// What the panel, Servo's GL (Mesa's EGL/Vulkan WSI) and the page clipboard (wl_data_device: with
/// the keyboard only, unlike data-control) use.
pub const ALLOWED: &[&str] = &[
    "wl_compositor",
    "wl_subcompositor",
    "wl_shm",
    "wl_seat",
    "wl_output",
    "wl_data_device_manager",
    "zwlr_layer_shell_v1",
    "wp_viewporter",
    "wp_fractional_scale_manager_v1",
    "wp_single_pixel_buffer_manager_v1",
    "zwp_linux_dmabuf_v1",
    "wl_drm",
    "wp_linux_drm_syncobj_manager_v1",
    "wp_presentation",
    "wp_fifo_manager_v1",
    "wp_commit_timing_manager_v1",
];

/// libwayland reads at most this many fds per receive (MAX_FDS_OUT): never send more at once.
const MAX_FDS_PER_SEND: usize = 28;
/// The kernel's limit per message (SCM_MAX_FD).
const MAX_FDS_RECV: usize = 253;
/// A side isn't read while this much waits to go to the other.
const BACKLOG: usize = 4 << 20;
/// Bytes read per round before they are framed (one recv can bring 64 KiB more).
const MAX_INBUF: usize = 1 << 20;
/// Asked of one recvmsg.
const RECV: usize = 65536;
/// Descriptors waiting to be relayed: far beyond any legitimate client's (each costs one of our
/// fds, and the broker has a limit); more ends the connection.
const MAX_QUEUED_FDS: usize = 512;

const WL_DISPLAY: u32 = 1;
const GET_REGISTRY: u16 = 1;
const BIND: u16 = 0;
const GLOBAL: u16 = 0;
const GLOBAL_REMOVE: u16 = 1;
/// Ids from here on are the compositor's to give out.
const SERVER_IDS: u32 = 0xff00_0000;
const LS_GET_LAYER_SURFACE: u16 = 0;
const LSURF_SET_SIZE: u16 = 0;
const LSURF_SET_ANCHOR: u16 = 1;
const LSURF_SET_EXCLUSIVE_ZONE: u16 = 2;
const LSURF_SET_MARGIN: u16 = 3;
const LSURF_SET_KEYBOARD_INTERACTIVITY: u16 = 4;
const LSURF_SET_EXCLUSIVE_EDGE: u16 = 9;
/// The panel's geometry (main.rs `map`): a right-edge strip, full height minus the margins, at most the wide width
/// (lib/style.rs SIDEVIEW_WIDE). Anything else could cover the screen with a fake prompt while holding the keyboard.
const ANCHOR: u32 = 1 | 2 | 8; // top | bottom | right
const MARGIN: [u32; 4] = [5, 0, 5, 0]; // top, right, bottom, left
const MAX_WIDTH: u32 = 700;
const LSURF_GET_POPUP: u16 = 5;
const LSURF_DESTROY: u16 = 7;
const LSURF_SET_LAYER: u16 = 8;
/// What main.rs asks for: the overlay layer, namespace "sideview".
const LAYER: u32 = 3;
const NAMESPACE: &str = "sideview";
/// keyboard_interactivity values
const KB_NONE: u32 = 0;
const KB_EXCLUSIVE: u32 = 1;
const KB_ON_DEMAND: u32 = 2;
/// main.rs BORDER: the page's subsurface sits this far into the border surface
const BORDER: i32 = 3;
/// The height cap while no output has announced a mode.
const DEFAULT_MAX_HEIGHT: u32 = 4320;

// requests and events of the objects whose geometry is checked
const COMPOSITOR_CREATE_SURFACE: u16 = 0;
const SURFACE_ATTACH: u16 = 1;
const SURFACE_FRAME: u16 = 3;
const SURFACE_COMMIT: u16 = 6;
const SURFACE_SET_BUFFER_TRANSFORM: u16 = 7;
const SURFACE_SET_BUFFER_SCALE: u16 = 8;
const SURFACE_OFFSET: u16 = 10;
const SUBCOMPOSITOR_GET_SUBSURFACE: u16 = 1;
const SUBSURFACE_SET_POSITION: u16 = 1;
const VIEWPORTER_GET_VIEWPORT: u16 = 1;
const VIEWPORT_SET_SOURCE: u16 = 1;
const VIEWPORT_SET_DESTINATION: u16 = 2;
const CALLBACK_DONE: u16 = 0;
const SEAT_GET_POINTER: u16 = 0;
const SEAT_GET_KEYBOARD: u16 = 1;
const KEYBOARD_LEAVE: u16 = 2;
const KEYBOARD_KEY: u16 = 3;
const POINTER_SET_CURSOR: u16 = 0;
const DDM_GET_DATA_DEVICE: u16 = 1;
const DATA_DEVICE_START_DRAG: u16 = 0;
const DATA_DEVICE_DATA_OFFER: u16 = 0;
const DATA_OFFER_RECEIVE: u16 = 1;
const SHM_CREATE_POOL: u16 = 0;
const SHM_POOL_CREATE_BUFFER: u16 = 0;
const DMABUF_CREATE_PARAMS: u16 = 1;
const PARAMS_ADD: u16 = 1;
const PARAMS_CREATE_IMMED: u16 = 3;
const DRM_CREATE_BUFFER: u16 = 1;
const DRM_CREATE_PLANAR_BUFFER: u16 = 2;
const DRM_CREATE_PRIME_BUFFER: u16 = 3;
const SINGLE_PIXEL_CREATE: u16 = 1;
/// wp_linux_drm_syncobj_manager_v1.get_surface, wp_fifo_manager_v1.get_fifo,
/// wp_commit_timing_manager_v1.get_timer: all (new id, surface)
const COMMIT_DELAY_GET: u16 = 1;
/// wp_linux_drm_syncobj_manager_v1's (the others have none)
const IMPORT_TIMELINE: u16 = 2;
const OUTPUT_MODE: u16 = 1;

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Forward,
    /// forwarded, then these messages of ours
    Then(Vec<u8>),
    Drop,
    /// a protocol violation (or a bind of a hidden global): the connection ends
    Kill,
}

fn word(msg: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(msg.get(at..at + 4)?.try_into().ok()?))
}

fn int(msg: &[u8], at: usize) -> Option<i32> {
    word(msg, at).map(|w| w as i32)
}

/// (object, opcode, size) of the message at the start of `buf`; None if its header isn't all in.
fn header(buf: &[u8]) -> Option<(u32, u16, usize)> {
    let (obj, op) = (word(buf, 0)?, word(buf, 4)?);
    Some((obj, (op & 0xffff) as u16, (op >> 16) as usize))
}

/// A whole message from its words.
fn message(obj: u32, op: u16, args: &[u32]) -> Vec<u8> {
    let size = 8 + 4 * args.len();
    let mut m = obj.to_ne_bytes().to_vec();
    m.extend_from_slice(&(((size as u32) << 16) | op as u32).to_ne_bytes());
    for a in args {
        m.extend_from_slice(&a.to_ne_bytes());
    }
    m
}

/// A wl_registry.global event's (name, interface).
fn global(msg: &[u8]) -> Option<(u32, &str)> {
    let name = word(msg, 8)?;
    let len = word(msg, 12)? as usize;
    let bytes = msg.get(16..16 + len)?;
    let (nul, text) = bytes.split_last()?;
    let version_at = 16 + len.div_ceil(4) * 4;
    if *nul != 0 || version_at + 4 > msg.len() {
        return None;
    }
    Some((name, std::str::from_utf8(text).ok()?))
}

/// A string argument at `at`: (text, offset after it).
fn string(msg: &[u8], at: usize) -> Option<(&str, usize)> {
    let len = word(msg, at)? as usize;
    let bytes = msg.get(at + 4..at + 4 + len)?;
    let (nul, text) = bytes.split_last()?;
    if *nul != 0 {
        return None;
    }
    Some((std::str::from_utf8(text).ok()?, at + 4 + len.div_ceil(4) * 4))
}

/// What every connection of one broker shares: the panel's one layer surface is counted across
/// them (a second connection gets no second one), it exists only while flurry shows the panel, and
/// the keyboard is the panel's to hold (exclusive) only while flurry says it is focused (the broker
/// reads both off flurry's lines to the web process, before that gets them: a request made for a
/// show never comes ahead of it).
#[derive(Default)]
pub struct Shared {
    pub visible: Cell<bool>,
    pub focused: Cell<bool>,
    layer_surfaces: Cell<usize>,
}

/// The kinds of object the filter follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Registry,
    LayerShell,
    LayerSurface,
    /// a layer surface already destroyed here (the panel is hidden), which the client still has
    Gone,
    Compositor,
    Surface,
    Subcompositor,
    Subsurface,
    Viewporter,
    Viewport,
    Seat,
    Pointer,
    Keyboard,
    DataDeviceManager,
    DataDevice,
    /// made by the compositor: someone's selection (or drag)
    DataOffer,
    Output,
    Shm,
    ShmPool,
    Dmabuf,
    DmabufParams,
    Drm,
    SinglePixel,
    /// a manager whose objects can hold a surface's commits back
    CommitDelay,
}

/// Whether `op` destroys an object of this kind (every destructor of the protocols followed here: a
/// missed one would leave the kind on an id the client then reuses for something else).
fn destroys(kind: Kind, op: u16) -> bool {
    use Kind::*;
    let destructor = match kind {
        Registry | Drm => return false,
        Surface | Subcompositor | Subsurface | Viewporter | Viewport | Output | Dmabuf | DmabufParams | SinglePixel | CommitDelay | Keyboard => 0,
        LayerShell | Pointer | Shm | ShmPool => 1,
        Compositor | DataDeviceManager | DataDevice | DataOffer => 2,
        Seat => 3,
        LayerSurface | Gone => LSURF_DESTROY,
    };
    op == destructor
}

/// The descriptors a request carries: all that the allowed protocols have.
fn carries(kind: Kind, op: u16) -> usize {
    use Kind::*;
    matches!(
        (kind, op),
        (Shm, SHM_CREATE_POOL) | (DmabufParams, PARAMS_ADD) | (Drm, DRM_CREATE_PRIME_BUFFER) | (CommitDelay, IMPORT_TIMELINE) | (DataOffer, DATA_OFFER_RECEIVE)
    ) as usize
}

fn bound_kind(iface: &str) -> Option<Kind> {
    Some(match iface {
        "zwlr_layer_shell_v1" => Kind::LayerShell,
        "wl_compositor" => Kind::Compositor,
        "wl_subcompositor" => Kind::Subcompositor,
        "wp_viewporter" => Kind::Viewporter,
        "wl_seat" => Kind::Seat,
        "wl_data_device_manager" => Kind::DataDeviceManager,
        "wl_output" => Kind::Output,
        "wl_shm" => Kind::Shm,
        "zwp_linux_dmabuf_v1" => Kind::Dmabuf,
        "wl_drm" => Kind::Drm,
        "wp_single_pixel_buffer_manager_v1" => Kind::SinglePixel,
        "wp_linux_drm_syncobj_manager_v1" | "wp_fifo_manager_v1" | "wp_commit_timing_manager_v1" => Kind::CommitDelay,
        _ => return None,
    })
}

/// What a surface was last given (the state its next commit applies).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attached {
    Null,
    /// a buffer of known size, in buffer px
    Sized(u32, u32),
    /// one from a source the filter doesn't follow
    Unknown,
}

#[derive(Clone, Copy)]
struct SurfaceState {
    buffer: Attached,
    scale: u32,
    transform: u32,
    viewport: Option<u32>,
    /// the viewport's destination, or its source's size (none set: -1)
    dest: Option<(u32, u32)>,
    source: Option<(u32, u32)>,
    /// has been a subsurface, or the parent of one
    child: bool,
    parent: bool,
    /// its commits may wait (explicit sync, fifo, commit timing), for good if the client likes
    delayed: bool,
}

impl Default for SurfaceState {
    fn default() -> Self {
        Self { buffer: Attached::Null, scale: 1, transform: 0, viewport: None, dest: None, source: None, child: false, parent: false, delayed: false }
    }
}

impl SurfaceState {
    /// The surface size (logical px) its next commit gives; None if it can't be known.
    fn size(&self) -> Option<(u32, u32)> {
        if let Some(d) = self.dest.or(self.source) {
            return Some(d);
        }
        match self.buffer {
            Attached::Null => Some((0, 0)),
            Attached::Unknown => None,
            Attached::Sized(w, h) => {
                let (w, h) = if self.transform % 2 == 1 { (h, w) } else { (w, h) };
                Some((w.div_ceil(self.scale), h.div_ceil(self.scale)))
            }
        }
    }
}

struct LayerState {
    id: u32,
    surface: u32,
    /// on screen: a commit gave it a buffer
    mapped: bool,
    /// asked since the focus last went for a keyboard it needs no click for (exclusive, or any when it
    /// maps: sway focuses it then): what the compositor has may still be that, whatever was asked for
    /// since (a request counts from the next commit)
    takes: bool,
}

impl LayerState {
    /// The most it gets of the keyboard without flurry's focus: none before it maps, then on demand
    /// (a click away).
    fn unfocused(&self) -> u32 {
        if self.mapped { KB_ON_DEMAND } else { KB_NONE }
    }
}

/// One connection's view of the registry, and of what bounds the panel on screen: layer-shell
/// (one overlay surface, on main.rs's layer and namespace, counted across connections, only while
/// flurry shows the panel, its keyboard exclusive only while flurry says focused) and every surface's size (no wider than the
/// panel, no taller than the tallest output; subsurfaces at most the border inset in, no cursor
/// or drag icon surfaces: main.rs sets none).
#[derive(Default)]
pub struct Filter {
    shared: Rc<Shared>,
    /// global names announced to the client (allowed ones), with their interfaces
    allowed: HashMap<u32, String>,
    logged: HashSet<String>,
    objects: HashMap<u32, Kind>,
    surfaces: HashMap<u32, SurfaceState>,
    /// viewport -> its surface
    viewports: HashMap<u32, u32>,
    /// wl_buffer -> its size (a new buffer on a reused id replaces it)
    buffers: HashMap<u32, (u32, u32)>,
    /// frame callbacks not answered yet
    frames: HashSet<u32>,
    /// events of ours for the client
    events: Vec<u8>,
    /// (wl_keyboard, key) the client saw pressed and not yet released
    pressed: HashSet<(u32, u32)>,
    /// the longest side of any output mode seen
    tallest: u32,
    layer: Option<LayerState>,
}

impl Drop for Filter {
    fn drop(&mut self) {
        if self.layer.is_some() {
            self.shared.layer_surfaces.set(self.shared.layer_surfaces.get().saturating_sub(1));
        }
    }
}

impl Filter {
    pub fn new(shared: Rc<Shared>) -> Self {
        let mut f = Self::default();
        f.shared = shared;
        f
    }

    fn max_height(&self) -> u32 {
        if self.tallest == 0 { DEFAULT_MAX_HEIGHT } else { self.tallest }
    }

    fn drop_layer(&mut self) {
        if self.layer.take().is_some() {
            self.shared.layer_surfaces.set(self.shared.layer_surfaces.get().saturating_sub(1));
        }
    }

    /// Follows the object the request makes (its new id at `at`); None on a violation: an id still
    /// in use, or the compositor's to give.
    fn track(&mut self, msg: &[u8], at: usize, kind: Kind) -> Option<u32> {
        let id = new_id(msg, at).filter(|&id| id < SERVER_IDS)?;
        match self.objects.entry(id) {
            Entry::Occupied(_) => None,
            Entry::Vacant(e) => {
                e.insert(kind);
                Some(id)
            }
        }
    }

    /// The client's destroy request: the compositor frees the id right then, so it is let go here
    /// and never on delete_id, which comes later: the client may have reused the id by then
    /// (libwayland's server allows it), and the new object would go unwatched.
    fn forget(&mut self, id: u32, kind: Kind) {
        self.objects.remove(&id);
        match kind {
            Kind::Surface => {
                self.surfaces.remove(&id);
            }
            Kind::Viewport => {
                if let Some(s) = self.viewports.remove(&id).and_then(|s| self.surfaces.get_mut(&s)).filter(|s| s.viewport == Some(id)) {
                    (s.viewport, s.dest, s.source) = (None, None, None);
                }
            }
            Kind::LayerSurface => self.drop_layer(),
            _ => {}
        }
    }

    /// Whether `surface`'s next commit keeps it within the panel's bounds.
    fn commit_ok(&self, surface: u32) -> bool {
        let Some(s) = self.surfaces.get(&surface) else { return true };
        matches!(s.size(), Some((w, h)) if w <= MAX_WIDTH && h <= self.max_height())
    }

    /// How many descriptors came with this request (before `request` judges it).
    fn carries(&self, msg: &[u8]) -> usize {
        header(msg).map_or(0, |(obj, op, _)| self.objects.get(&obj).map_or(0, |&k| carries(k, op)))
    }

    /// A whole request from the client (rewritten in place where it is tamed).
    pub fn request(&mut self, msg: &mut [u8]) -> Verdict {
        let Some((obj, op, _)) = header(msg) else { return Verdict::Kill };
        if obj == WL_DISPLAY && op == GET_REGISTRY {
            return if self.track(msg, 8, Kind::Registry).is_some() { Verdict::Forward } else { Verdict::Kill };
        }
        let Some(&kind) = self.objects.get(&obj) else {
            // a buffer's, region's, callback's...: nothing to check
            return Verdict::Forward;
        };
        if kind == Kind::Gone {
            // the client hasn't read the hide yet; its destroy frees the id
            if op == LSURF_GET_POPUP {
                return Verdict::Kill;
            }
            if op == LSURF_DESTROY {
                self.objects.remove(&obj);
            }
            return Verdict::Drop;
        }
        if destroys(kind, op) {
            self.forget(obj, kind);
            return Verdict::Forward;
        }
        match (kind, op) {
            (Kind::Registry, BIND) => {
                // name, interface, version, new id
                let Some(name) = word(msg, 8) else { return Verdict::Kill };
                let Some(iface) = self.allowed.get(&name) else { return Verdict::Kill };
                let Some((asked, at)) = string(msg, 12) else { return Verdict::Kill };
                if asked != iface {
                    return Verdict::Kill;
                }
                if let Some(k) = bound_kind(iface)
                    && self.track(msg, at + 4, k).is_none()
                {
                    return Verdict::Kill;
                }
            }
            // get_layer_surface(new id, surface, output, layer, namespace)
            (Kind::LayerShell, LS_GET_LAYER_SURFACE) => {
                let (Some(surface), Some(layer), Some((ns, _))) = (word(msg, 12), word(msg, 20), string(msg, 24)) else {
                    return Verdict::Kill;
                };
                // a commit that waits would keep the keyboard past `unfocus`: the page's own surface may use
                // them (Mesa does), the panel's never
                if self.surfaces.get(&surface).is_some_and(|s| s.delayed) {
                    return Verdict::Kill;
                }
                if layer != LAYER || ns != NAMESPACE || self.shared.layer_surfaces.get() > 0 {
                    eprintln!("flurry-sideview: the web process asked for a second or foreign layer surface");
                    return Verdict::Kill;
                }
                // made for a show already over: gone again before it can map (dropped instead, its id
                // would be missing at the compositor)
                if !self.shared.visible.get() {
                    let Some(id) = self.track(msg, 8, Kind::Gone) else { return Verdict::Kill };
                    self.answer_frames();
                    return Verdict::Then(message(id, LSURF_DESTROY, &[]));
                }
                let Some(id) = self.track(msg, 8, Kind::LayerSurface) else { return Verdict::Kill };
                self.shared.layer_surfaces.set(self.shared.layer_surfaces.get() + 1);
                self.layer = Some(LayerState { id, surface, mapped: false, takes: false });
            }
            (Kind::LayerShell, _) => return Verdict::Kill,
            (Kind::LayerSurface, op) => match op {
                // set_layer: the panel never moves
                LSURF_GET_POPUP | LSURF_SET_LAYER | LSURF_SET_EXCLUSIVE_EDGE => return Verdict::Kill,
                // set_size(width, height): height 0 = stretch between the anchors
                LSURF_SET_SIZE if !matches!((word(msg, 8), word(msg, 12)), (Some(w), Some(0)) if w <= MAX_WIDTH) => {
                    return Verdict::Kill;
                }
                LSURF_SET_ANCHOR if word(msg, 8) != Some(ANCHOR) => return Verdict::Kill,
                // -1 (ignore others' zones) or a zone no wider than the panel
                LSURF_SET_EXCLUSIVE_ZONE if !matches!(int(msg, 8), Some(z) if z == -1 || (0..=MAX_WIDTH as i32).contains(&z)) => {
                    return Verdict::Kill;
                }
                LSURF_SET_MARGIN if (0..4).any(|i| word(msg, 8 + 4 * i) != Some(MARGIN[i])) => return Verdict::Kill,
                LSURF_SET_KEYBOARD_INTERACTIVITY => {
                    let Some(mut k) = word(msg, 8).filter(|&k| k <= 2) else { return Verdict::Kill };
                    if let Some(l) = self.layer.as_mut().filter(|l| l.id == obj) {
                        if k != KB_NONE && !self.shared.focused.get() {
                            k = l.unfocused();
                            msg[8..12].copy_from_slice(&k.to_ne_bytes());
                        }
                        l.takes |= k == KB_EXCLUSIVE || (k == KB_ON_DEMAND && !l.mapped);
                    }
                }
                _ => {}
            },
            (Kind::Compositor, COMPOSITOR_CREATE_SURFACE) => {
                let Some(id) = self.track(msg, 8, Kind::Surface) else { return Verdict::Kill };
                self.surfaces.insert(id, SurfaceState::default());
            }
            (Kind::Surface, op) => {
                let tallest = self.max_height();
                match op {
                    SURFACE_ATTACH => {
                        // (buffer, x, y): an offset would move the surface off its place
                        let (Some(buffer), Some(0), Some(0)) = (word(msg, 8), word(msg, 12), word(msg, 16)) else { return Verdict::Kill };
                        let attached = match buffer {
                            0 => Attached::Null,
                            b => self.buffers.get(&b).map_or(Attached::Unknown, |&(w, h)| Attached::Sized(w, h)),
                        };
                        if let Some(s) = self.surfaces.get_mut(&obj) {
                            s.buffer = attached;
                        }
                    }
                    SURFACE_FRAME => {
                        let Some(id) = new_id(msg, 8) else { return Verdict::Kill };
                        self.frames.insert(id);
                        if self.objects.values().any(|k| *k == Kind::Gone) {
                            self.answer_frames();
                        }
                    }
                    SURFACE_OFFSET if (word(msg, 8), word(msg, 12)) != (Some(0), Some(0)) => return Verdict::Kill,
                    SURFACE_SET_BUFFER_TRANSFORM => {
                        let Some(t) = word(msg, 8) else { return Verdict::Kill };
                        if let Some(s) = self.surfaces.get_mut(&obj) {
                            s.transform = t;
                        }
                    }
                    SURFACE_SET_BUFFER_SCALE => {
                        let Some(scale) = int(msg, 8).filter(|&s| s >= 1) else { return Verdict::Kill };
                        if let Some(s) = self.surfaces.get_mut(&obj) {
                            s.scale = scale as u32;
                        }
                    }
                    SURFACE_COMMIT if !self.commit_ok(obj) => {
                        let size = self.surfaces.get(&obj).and_then(SurfaceState::size);
                        eprintln!("flurry-sideview: the web process committed a surface of {size:?} (at most {MAX_WIDTH} x {tallest})");
                        return Verdict::Kill;
                    }
                    SURFACE_COMMIT => {
                        let shown = self.surfaces.get(&obj).is_some_and(|s| s.buffer != Attached::Null);
                        let Some(l) = self.layer.as_mut().filter(|l| l.surface == obj && l.mapped != shown) else { return Verdict::Forward };
                        // main.rs destroys the layer surface first; unmapped, it could map (and be focused) again
                        if l.mapped {
                            return Verdict::Kill;
                        }
                        l.mapped = true;
                        if !self.shared.focused.get() {
                            return Verdict::Then([message(l.id, LSURF_SET_KEYBOARD_INTERACTIVITY, &[KB_ON_DEMAND]), message(obj, SURFACE_COMMIT, &[])].concat());
                        }
                    }
                    _ => {}
                }
            }
            (Kind::Subcompositor, SUBCOMPOSITOR_GET_SUBSURFACE) => {
                // (new id, surface, parent): one level only, as nested insets would add up past the strip
                let (Some(surface), Some(parent)) = (word(msg, 12), word(msg, 16)) else { return Verdict::Kill };
                if self.surfaces.get(&surface).is_none_or(|s| s.parent)
                    || self.surfaces.get(&parent).is_none_or(|s| s.child)
                    || self.track(msg, 8, Kind::Subsurface).is_none()
                {
                    return Verdict::Kill;
                }
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.child = true;
                }
                if let Some(s) = self.surfaces.get_mut(&parent) {
                    s.parent = true;
                }
            }
            // the page's subsurface sits the border inset in: anywhere else could reach past the strip
            (Kind::Subsurface, SUBSURFACE_SET_POSITION) => {
                let inset = 0..=BORDER;
                if !matches!((int(msg, 8), int(msg, 12)), (Some(x), Some(y)) if inset.contains(&x) && inset.contains(&y)) {
                    return Verdict::Kill;
                }
            }
            (Kind::CommitDelay, COMMIT_DELAY_GET) => {
                let Some(surface) = word(msg, 12) else { return Verdict::Kill };
                if self.layer.as_ref().is_some_and(|l| l.surface == surface) {
                    return Verdict::Kill;
                }
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.delayed = true;
                }
            }
            (Kind::Viewporter, VIEWPORTER_GET_VIEWPORT) => {
                let (Some(surface), Some(id)) = (word(msg, 12), self.track(msg, 8, Kind::Viewport)) else { return Verdict::Kill };
                self.viewports.insert(id, surface);
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.viewport = Some(id);
                }
            }
            (Kind::Viewport, op) => {
                let surface = self.viewports.get(&obj).copied();
                let tallest = self.max_height();
                let state = surface.and_then(|s| self.surfaces.get_mut(&s)).filter(|s| s.viewport == Some(obj));
                match op {
                    // (x, y, width, height) in 24.8 fixed, all -1 to unset: without a destination,
                    // the surface takes the source's size
                    VIEWPORT_SET_SOURCE => {
                        let (Some(w), Some(h)) = (int(msg, 16), int(msg, 20)) else { return Verdict::Kill };
                        if let Some(s) = state {
                            s.source = (w > 0 && h > 0).then(|| ((w as u32).div_ceil(256), (h as u32).div_ceil(256)));
                        }
                    }
                    VIEWPORT_SET_DESTINATION => {
                        let (Some(w), Some(h)) = (int(msg, 8), int(msg, 12)) else { return Verdict::Kill };
                        let dest = match (w, h) {
                            (-1, -1) => None,
                            (w, h) if w > 0 && h > 0 && w as u32 <= MAX_WIDTH && h as u32 <= tallest => Some((w as u32, h as u32)),
                            _ => {
                                eprintln!("flurry-sideview: the web process asked for a {w} x {h} viewport");
                                return Verdict::Kill;
                            }
                        };
                        if let Some(s) = state {
                            s.dest = dest;
                        }
                    }
                    _ => {}
                }
            }
            (Kind::Seat, SEAT_GET_POINTER) => {
                if self.track(msg, 8, Kind::Pointer).is_none() {
                    return Verdict::Kill;
                }
            }
            // set_cursor(serial, surface, x, y): main.rs only ever hides it (a cursor surface
            // has no size bound: a full-screen one could fake a prompt)
            (Kind::Pointer, POINTER_SET_CURSOR) if word(msg, 12) != Some(0) => return Verdict::Kill,
            (Kind::Seat, SEAT_GET_KEYBOARD) => {
                if self.track(msg, 8, Kind::Keyboard).is_none() {
                    return Verdict::Kill;
                }
            }
            // its pipe closes: a paste that comes to nothing
            (Kind::DataOffer, DATA_OFFER_RECEIVE) if !self.shared.visible.get() => return Verdict::Drop,
            (Kind::DataDeviceManager, DDM_GET_DATA_DEVICE) => {
                if self.track(msg, 8, Kind::DataDevice).is_none() {
                    return Verdict::Kill;
                }
            }
            // start_drag(source, origin, icon, serial): a drag icon is another unbounded surface
            (Kind::DataDevice, DATA_DEVICE_START_DRAG) if word(msg, 16) != Some(0) => return Verdict::Kill,
            (Kind::Shm, SHM_CREATE_POOL) => {
                if self.track(msg, 8, Kind::ShmPool).is_none() {
                    return Verdict::Kill;
                }
            }
            // create_buffer(new id, offset, width, height, stride, format)
            (Kind::ShmPool, SHM_POOL_CREATE_BUFFER) => {
                let (Some(id), Some(w), Some(h)) = (new_id(msg, 8), word(msg, 16), word(msg, 20)) else { return Verdict::Kill };
                self.buffers.insert(id, (w, h));
            }
            (Kind::Dmabuf, DMABUF_CREATE_PARAMS) => {
                if self.track(msg, 8, Kind::DmabufParams).is_none() {
                    return Verdict::Kill;
                }
            }
            // (its plain create gives a buffer of unknown size: fine under a viewport destination)
            (Kind::DmabufParams, PARAMS_CREATE_IMMED) => {
                let (Some(id), Some(w), Some(h)) = (new_id(msg, 8), word(msg, 12), word(msg, 16)) else { return Verdict::Kill };
                self.buffers.insert(id, (w, h));
            }
            // (id, name, width, height, ...); the prime one's fd takes no bytes
            (Kind::Drm, DRM_CREATE_BUFFER | DRM_CREATE_PLANAR_BUFFER) => {
                let (Some(id), Some(w), Some(h)) = (new_id(msg, 8), word(msg, 16), word(msg, 20)) else { return Verdict::Kill };
                self.buffers.insert(id, (w, h));
            }
            (Kind::Drm, DRM_CREATE_PRIME_BUFFER) => {
                let (Some(id), Some(w), Some(h)) = (new_id(msg, 8), word(msg, 12), word(msg, 16)) else { return Verdict::Kill };
                self.buffers.insert(id, (w, h));
            }
            (Kind::SinglePixel, SINGLE_PIXEL_CREATE) => {
                let Some(id) = new_id(msg, 8) else { return Verdict::Kill };
                self.buffers.insert(id, (1, 1));
            }
            _ => {}
        }
        Verdict::Forward
    }

    /// The compositor answers none for a panel it doesn't show, and a buffer swap waits for one: a web
    /// process that doesn't know yet would never get to read the hide. (A second answer is ignored.)
    fn answer_frames(&mut self) {
        let ms = unsafe {
            let mut t: libc::timespec = std::mem::zeroed();
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t);
            (t.tv_sec * 1000 + t.tv_nsec / 1_000_000) as u32
        };
        for id in self.frames.drain() {
            self.events.extend(message(id, CALLBACK_DONE, &[ms]));
        }
    }

    /// flurry hid the panel: its layer surface is destroyed here and now, whatever the client does
    /// (what that still asks of it is dropped).
    pub fn hide(&mut self) -> Option<Vec<u8>> {
        let id = self.layer.as_ref()?.id;
        self.drop_layer();
        self.objects.insert(id, Kind::Gone);
        self.answer_frames();
        Some(message(id, LSURF_DESTROY, &[]))
    }

    /// flurry took the focus away: a layer surface that may still take the keyboard by itself gets
    /// what is left to it and a commit, as if the client had sent them. None: nothing to send; Err:
    /// its pending state wouldn't pass that commit (the connection ends).
    pub fn unfocus(&mut self) -> Result<Option<Vec<u8>>, ()> {
        let Some(l) = self.layer.as_ref().filter(|l| l.takes) else { return Ok(None) };
        let (id, surface, left) = (l.id, l.surface, l.unfocused());
        if !self.commit_ok(surface) {
            return Err(());
        }
        if let Some(l) = self.layer.as_mut() {
            l.takes = false;
        }
        Ok(Some([message(id, LSURF_SET_KEYBOARD_INTERACTIVITY, &[left]), message(surface, SURFACE_COMMIT, &[])].concat()))
    }

    /// A whole event from the compositor.
    pub fn event(&mut self, msg: &[u8]) -> Verdict {
        let Some((obj, op, _)) = header(msg) else { return Verdict::Kill };
        if op == CALLBACK_DONE {
            self.frames.remove(&obj);
        }
        match (self.objects.get(&obj).copied(), op) {
            (Some(Kind::Registry), GLOBAL) => {
                let Some((name, iface)) = global(msg) else { return Verdict::Kill };
                if ALLOWED.contains(&iface) {
                    self.allowed.insert(name, iface.to_string());
                    return Verdict::Forward;
                }
                if self.logged.insert(iface.to_string()) {
                    eprintln!("flurry-sideview: hid {iface} from the web process");
                }
                Verdict::Drop
            }
            (Some(Kind::Registry), GLOBAL_REMOVE) => match word(msg, 8) {
                Some(name) if self.allowed.remove(&name).is_some() => Verdict::Forward,
                Some(_) => Verdict::Drop,
                None => Verdict::Kill,
            },
            (Some(Kind::DataDevice), DATA_DEVICE_DATA_OFFER) => {
                let Some(id) = new_id(msg, 8) else { return Verdict::Kill };
                self.objects.insert(id, Kind::DataOffer);
                Verdict::Forward
            }
            (Some(Kind::Keyboard), KEYBOARD_LEAVE) => {
                self.pressed.retain(|(k, _)| *k != obj);
                Verdict::Forward
            }
            // key(serial, time, key, state): hidden, only the release of one it saw pressed
            (Some(Kind::Keyboard), KEYBOARD_KEY) => {
                let (Some(key), Some(state)) = (word(msg, 16), word(msg, 20)) else { return Verdict::Kill };
                let visible = self.shared.visible.get();
                let seen = if state == 0 { self.pressed.remove(&(obj, key)) } else { visible && self.pressed.insert((obj, key)) };
                if visible || seen { Verdict::Forward } else { Verdict::Drop }
            }
            // mode(flags, width, height, refresh): physical px, at least the logical size
            (Some(Kind::Output), OUTPUT_MODE) => {
                if let (Some(w), Some(h)) = (word(msg, 12), word(msg, 16)) {
                    self.tallest = self.tallest.max(w.max(h));
                }
                Verdict::Forward
            }
            _ => Verdict::Forward,
        }
    }
}

/// A new_id argument (never 0).
fn new_id(msg: &[u8], at: usize) -> Option<u32> {
    word(msg, at).filter(|&id| id != 0)
}

/// Reads what `fd` has (bytes onto `buf`, descriptors onto `fds`); Ok(false) at its end.
fn recv(fd: RawFd, buf: &mut Vec<u8>, fds: &mut VecDeque<OwnedFd>) -> std::io::Result<bool> {
    loop {
        match recv_one(fd, buf, fds)? {
            None => return Ok(true),
            Some(0) => return Ok(false),
            // a round's worth: the rest waits for the next poll, after framing (BACKLOG)
            Some(_) if buf.len() >= MAX_INBUF || fds.len() > MAX_QUEUED_FDS => return Ok(true),
            Some(_) => {}
        }
    }
}

/// One recvmsg: Some(bytes read, 0 at the end), None if there was nothing.
pub fn recv_one(fd: RawFd, buf: &mut Vec<u8>, fds: &mut VecDeque<OwnedFd>) -> std::io::Result<Option<usize>> {
    // straight into the buffer's spare room: nothing zeroed or copied per read
    buf.reserve(RECV);
    // u64s: aligned for cmsghdr
    let mut cmsg = [0u64; (MAX_FDS_RECV * 4 + 64) / 8];
    loop {
        let mut iov = libc::iovec { iov_base: buf.spare_capacity_mut().as_mut_ptr().cast(), iov_len: RECV };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&cmsg) as _;
        let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            return match e.kind() {
                ErrorKind::WouldBlock => Ok(None),
                ErrorKind::Interrupted => continue,
                _ => Err(e),
            };
        }
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let p = libc::CMSG_DATA(c).cast::<RawFd>();
                    for i in 0..len / 4 {
                        fds.push_back(OwnedFd::from_raw_fd(p.add(i).read_unaligned()));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        // descriptors cut off for want of room are already closed: the stream is broken
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(std::io::Error::from(ErrorKind::InvalidData));
        }
        // the kernel wrote n (at most RECV) bytes there
        unsafe { buf.set_len(buf.len() + n as usize) };
        return Ok(Some(n as usize));
    }
}

/// Sends `bytes` (some of them) with `fds`; Ok(None) if the socket is full.
pub fn send(fd: RawFd, bytes: &[u8], fds: &[RawFd]) -> std::io::Result<Option<usize>> {
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut _, iov_len: bytes.len() };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    let mut cmsg = [0u64; (MAX_FDS_PER_SEND * 4 + 64) / 8];
    if !fds.is_empty() {
        let len = std::mem::size_of_val(fds);
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(len as u32) } as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(len as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<RawFd>(), fds.len());
        }
    }
    loop {
        let n = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            ErrorKind::WouldBlock => return Ok(None),
            ErrorKind::Interrupted => {}
            _ => return Err(e),
        }
    }
}

/// Adds whole messages of ours to a direction's `out` and `lens`.
fn push(out: &mut Vec<u8>, lens: &mut VecDeque<usize>, msgs: &[u8]) {
    let mut at = 0;
    while let Some((_, _, size)) = header(&msgs[at..]) {
        lens.push_back(size);
        at += size;
    }
    out.extend_from_slice(msgs);
}

/// One direction of a connection.
#[derive(Default)]
struct Dir {
    /// bytes in, not yet a whole message
    inbuf: Vec<u8>,
    /// whole messages out, with their lengths (the first one's: what is left of it)
    out: Vec<u8>,
    lens: VecDeque<usize>,
    /// received descriptors, in order: each goes out with or before the message that carries it
    fds: VecDeque<OwnedFd>,
    /// descriptors sent on, and those of the messages framed so far: the next one's is theirs apart in `fds`
    sent: usize,
    framed: usize,
    eof: bool,
}

impl Dir {
    /// Moves the whole messages in `inbuf` out, as `judge` says (and how many descriptors one carries:
    /// they go with a dropped one); false on a violation.
    fn frame(&mut self, mut judge: impl FnMut(&mut [u8]) -> (Verdict, usize)) -> bool {
        let mut at = 0;
        while let Some((_, _, size)) = header(&self.inbuf[at..]) {
            if size < 8 || size % 4 != 0 {
                return false;
            }
            if self.inbuf.len() - at < size {
                break;
            }
            let msg = &mut self.inbuf[at..at + size];
            let (verdict, fds) = judge(msg);
            if verdict != Verdict::Drop {
                self.framed += fds;
            }
            match verdict {
                Verdict::Forward => {
                    self.out.extend_from_slice(msg);
                    self.lens.push_back(size);
                }
                Verdict::Then(ours) => {
                    self.out.extend_from_slice(msg);
                    self.lens.push_back(size);
                    push(&mut self.out, &mut self.lens, &ours);
                }
                Verdict::Drop => {
                    for _ in 0..fds {
                        if self.framed.checked_sub(self.sent).and_then(|at| self.fds.remove(at)).is_none() {
                            return false;
                        }
                    }
                }
                Verdict::Kill => return false,
            }
            at += size;
        }
        self.inbuf.drain(..at);
        true
    }

    /// Sends what it can to `fd`; false if `fd` is gone. A message never goes before descriptors
    /// received ahead of it: with more than a send's worth waiting, one message goes per send (a
    /// message carries far fewer than MAX_FDS_PER_SEND).
    fn flush(&mut self, fd: RawFd) -> bool {
        while !self.out.is_empty() {
            let nfds = self.fds.len().min(MAX_FDS_PER_SEND);
            let limit = if self.fds.len() > MAX_FDS_PER_SEND { self.lens[0] } else { self.out.len() };
            let raw: Vec<RawFd> = self.fds.iter().take(nfds).map(|f| f.as_raw_fd()).collect();
            match send(fd, &self.out[..limit], &raw) {
                Ok(Some(n)) => {
                    // sent: our copies close
                    self.fds.drain(..nfds);
                    self.sent += nfds;
                    self.out.drain(..n);
                    let mut left = n;
                    while left > 0 {
                        let first = &mut self.lens[0];
                        if *first <= left {
                            left -= *first;
                            self.lens.pop_front();
                        } else {
                            *first -= left;
                            left = 0;
                        }
                    }
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
        true
    }
}

/// One client connection and its compositor connection.
pub struct Conn {
    client: OwnedFd,
    server: OwnedFd,
    /// client to compositor
    up: Dir,
    /// compositor to client
    down: Dir,
    filter: Filter,
}

impl Conn {
    pub fn new(client: OwnedFd, server: OwnedFd, shared: Rc<Shared>) -> Self {
        Self { client, server, up: Dir::default(), down: Dir::default(), filter: Filter::new(shared) }
    }

    /// flurry hid the panel (`Filter::hide`).
    pub fn hide(&mut self) {
        if let Some(msgs) = self.filter.hide() {
            push(&mut self.up.out, &mut self.up.lens, &msgs);
            self.tell();
        }
    }

    /// The filter's own events go to the client too.
    fn tell(&mut self) {
        push(&mut self.down.out, &mut self.down.lens, &std::mem::take(&mut self.filter.events));
    }

    /// flurry took the focus away (`Filter::unfocus`); false: the connection ends.
    pub fn unfocus(&mut self) -> bool {
        match self.filter.unfocus() {
            Ok(Some(msgs)) => {
                push(&mut self.up.out, &mut self.up.lens, &msgs);
                true
            }
            Ok(None) => true,
            Err(()) => false,
        }
    }

    /// What to wait on: (client events, server events).
    pub fn interest(&self) -> (libc::pollfd, libc::pollfd) {
        // nothing to wait for: no fd at all, as poll reports a hangup whatever is asked (a spin)
        let pfd = |fd: &OwnedFd, events: i16| libc::pollfd { fd: if events == 0 { -1 } else { fd.as_raw_fd() }, events, revents: 0 };
        let ev = |reading: bool, writing: bool| (if reading { libc::POLLIN } else { 0 }) | (if writing { libc::POLLOUT } else { 0 });
        let c = pfd(&self.client, ev(!self.up.eof && self.up.out.len() < BACKLOG, !self.down.out.is_empty()));
        let s = pfd(&self.server, ev(!self.down.eof && self.down.out.len() < BACKLOG, !self.up.out.is_empty()));
        (c, s)
    }

    /// Relays what can be relayed now; false once the connection is over (either side gone and
    /// what it said delivered, an error, or a violation).
    pub fn pump(&mut self) -> bool {
        let filter = &mut self.filter;
        for (dir, from, is_request) in [(&mut self.up, &self.client, true), (&mut self.down, &self.server, false)] {
            if !dir.eof && dir.out.len() < BACKLOG {
                match recv(from.as_raw_fd(), &mut dir.inbuf, &mut dir.fds) {
                    Ok(open) => dir.eof = !open,
                    Err(_) => return false,
                }
                if dir.fds.len() > MAX_QUEUED_FDS {
                    return false;
                }
            }
            let ok = if is_request {
                dir.frame(|m| {
                    let fds = filter.carries(m);
                    (filter.request(m), fds)
                })
            } else {
                dir.frame(|m| (filter.event(m), 0))
            };
            if !ok {
                return false;
            }
        }
        self.tell();
        if !self.up.flush(self.server.as_raw_fd()) || !self.down.flush(self.client.as_raw_fd()) {
            return false;
        }
        // the client gone: what it sent last still reaches the compositor; the compositor gone:
        // the client gets what it said last (a protocol error's message); then the end
        !((self.up.eof && self.up.out.is_empty()) || (self.down.eof && self.down.out.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn msg(obj: u32, op: u16, args: &[u32]) -> Vec<u8> {
        let size = 8 + 4 * args.len();
        let mut m = obj.to_ne_bytes().to_vec();
        m.extend_from_slice(&(((size as u32) << 16) | op as u32).to_ne_bytes());
        for a in args {
            m.extend_from_slice(&a.to_ne_bytes());
        }
        m
    }

    fn string_args(s: &str) -> Vec<u32> {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        let len = b.len() as u32;
        b.resize(b.len().div_ceil(4) * 4, 0);
        std::iter::once(len).chain(b.chunks(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap()))).collect()
    }

    fn global_ev(reg: u32, name: u32, iface: &str) -> Vec<u8> {
        let mut args = vec![name];
        args.extend(string_args(iface));
        args.push(3); // version
        msg(reg, GLOBAL, &args)
    }

    fn bind_req(reg: u32, name: u32, iface: &str, id: u32) -> Vec<u8> {
        let mut args = vec![name];
        args.extend(string_args(iface));
        args.extend([1, id]);
        msg(reg, BIND, &args)
    }

    /// What a broker's connections share while flurry shows the panel.
    fn shown() -> Rc<Shared> {
        let s = Shared::default();
        s.visible.set(true);
        Rc::new(s)
    }

    /// Requests and events at random (over few ids, so they meet): never a panic, bytes in order.
    #[test]
    fn hostile_messages() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 8) as usize % n
        };
        let mut killed = 0;
        for _ in 0..4000 {
            let shared = shown();
            let mut f = Filter::new(shared.clone());
            assert_eq!(f.request(&mut msg(WL_DISPLAY, GET_REGISTRY, &[2])), Verdict::Forward);
            for (i, iface) in ALLOWED.iter().enumerate() {
                assert_eq!(f.event(&global_ev(2, i as u32, iface)), Verdict::Forward);
                assert_eq!(f.request(&mut bind_req(2, i as u32, iface, 3 + i as u32)), Verdict::Forward);
            }
            let mut dir = Dir::default();
            for _ in 0..60 {
                shared.focused.set(random(2) == 0);
                shared.visible.set(random(4) != 0);
                if !shared.visible.get() {
                    f.hide();
                    assert_eq!(shared.layer_surfaces.get(), 0);
                }
                let args: Vec<u32> = (0..random(8)).map(|_| [0, 1, 2, 3, u32::MAX, 0x7fff_ffff, 1 << 31, 20 + random(12) as u32][random(8)]).collect();
                let m = msg(1 + random(32) as u32, random(11) as u16, &args);
                f.event(&m);
                dir.inbuf.extend(&m);
                // cut or changed on the way, now and then
                if random(60) == 0 {
                    let at = random(dir.inbuf.len());
                    dir.inbuf[at] = random(256) as u8;
                }
                if !dir.frame(|m| (f.request(m), 0)) {
                    killed += 1;
                    break;
                }
                assert_eq!(dir.lens.iter().sum::<usize>(), dir.out.len());
            }
            let _ = f.unfocus();
        }
        assert!(killed > 0);
    }

    #[test]
    fn filters_the_registry() {
        let mut f = Filter::new(shown());
        assert_eq!(f.request(&mut msg(WL_DISPLAY, GET_REGISTRY, &[2])), Verdict::Forward);
        assert_eq!(f.event(&global_ev(2, 1, "wl_compositor")), Verdict::Forward);
        assert_eq!(f.event(&global_ev(2, 2, "zwp_virtual_keyboard_manager_v1")), Verdict::Drop);
        assert_eq!(f.event(&global_ev(2, 3, "zwlr_data_control_manager_v1")), Verdict::Drop);
        assert_eq!(f.event(&global_ev(2, 4, "zwlr_screencopy_manager_v1")), Verdict::Drop);
        assert_eq!(f.event(&global_ev(2, 5, "zwlr_layer_shell_v1")), Verdict::Forward);
        // another object's opcode 0 is no global
        assert_eq!(f.event(&msg(9, 0, &[1, 2])), Verdict::Forward);
        assert_eq!(f.request(&mut bind_req(2, 1, "wl_compositor", 10)), Verdict::Forward);
        // a hidden global, whether its name was seen or guessed: the end
        assert_eq!(f.request(&mut bind_req(2, 2, "zwp_virtual_keyboard_manager_v1", 11)), Verdict::Kill);
        assert_eq!(f.request(&mut bind_req(2, 77, "wl_seat", 11)), Verdict::Kill);
        // a removal: forwarded only for what the client saw, which can't be bound after
        assert_eq!(f.event(&msg(2, GLOBAL_REMOVE, &[3])), Verdict::Drop);
        assert_eq!(f.event(&msg(2, GLOBAL_REMOVE, &[5])), Verdict::Forward);
        assert_eq!(f.request(&mut bind_req(2, 5, "zwlr_layer_shell_v1", 12)), Verdict::Kill);
        // a second registry is filtered the same
        assert_eq!(f.request(&mut msg(WL_DISPLAY, GET_REGISTRY, &[20])), Verdict::Forward);
        assert_eq!(f.event(&global_ev(20, 6, "zwlr_virtual_pointer_manager_v1")), Verdict::Drop);
        // malformed globals end it
        let mut bad = global_ev(2, 8, "wl_shm");
        bad.truncate(bad.len() - 4);
        let size = (bad.len() as u32) << 16;
        bad[4..8].copy_from_slice(&size.to_ne_bytes());
        assert_eq!(f.event(&bad), Verdict::Kill);
        assert_eq!(f.event(&msg(2, GLOBAL, &[8, 100, 0])), Verdict::Kill);
    }

    fn get_layer_surface(shell: u32, id: u32, layer: u32, ns: &str) -> Vec<u8> {
        let mut args = vec![id, 20, 0, layer];
        args.extend(string_args(ns));
        msg(shell, LS_GET_LAYER_SURFACE, &args)
    }

    #[test]
    fn one_panel_layer_surface() {
        let setup = || {
            let mut f = Filter::new(shown());
            f.request(&mut msg(WL_DISPLAY, GET_REGISTRY, &[2]));
            f.event(&global_ev(2, 5, "zwlr_layer_shell_v1"));
            assert_eq!(f.request(&mut bind_req(2, 5, "zwlr_layer_shell_v1", 10)), Verdict::Forward);
            f
        };
        let mut f = setup();
        // a bind naming another interface than the global's
        assert_eq!(f.request(&mut bind_req(2, 5, "wl_seat", 11)), Verdict::Kill);
        for (layer, ns) in [(2, "sideview"), (3, "prompt")] {
            assert_eq!(setup().request(&mut get_layer_surface(10, 30, layer, ns)), Verdict::Kill);
        }
        assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
        assert_eq!(f.request(&mut msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[1])), Verdict::Forward);
        assert_eq!(f.request(&mut msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[7])), Verdict::Kill);
        assert_eq!(setup_with_surface(&mut setup()).request(&mut msg(30, LSURF_SET_LAYER, &[0])), Verdict::Kill);
        // a second one while the first lives: the end
        assert_eq!(setup_with_surface(&mut setup()).request(&mut get_layer_surface(10, 31, LAYER, NAMESPACE)), Verdict::Kill);
        // destroyed, a new one is fine (before its delete_id too)
        assert_eq!(f.request(&mut msg(30, 7, &[])), Verdict::Forward);
        assert_eq!(f.request(&mut get_layer_surface(10, 31, LAYER, NAMESPACE)), Verdict::Forward);
        // an id destroyed and reused is no longer the layer shell
        assert_eq!(f.request(&mut msg(10, 1, &[])), Verdict::Forward);
        assert_eq!(f.request(&mut get_layer_surface(10, 32, 0, "x")), Verdict::Forward);

        fn setup_with_surface(f: &mut Filter) -> &mut Filter {
            assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
            f
        }
    }

    #[test]
    fn panel_geometry_only() {
        let with_surface = || {
            let mut f = Filter::new(shown());
            f.request(&mut msg(WL_DISPLAY, GET_REGISTRY, &[2]));
            f.event(&global_ev(2, 5, "zwlr_layer_shell_v1"));
            assert_eq!(f.request(&mut bind_req(2, 5, "zwlr_layer_shell_v1", 10)), Verdict::Forward);
            assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
            f
        };
        let mut f = with_surface();
        // what main.rs sends, at both widths
        for mut m in [
            msg(30, LSURF_SET_ANCHOR, &[ANCHOR]),
            msg(30, LSURF_SET_MARGIN, &MARGIN),
            msg(30, LSURF_SET_SIZE, &[400, 0]),
            msg(30, LSURF_SET_SIZE, &[700, 0]),
            msg(30, LSURF_SET_EXCLUSIVE_ZONE, &[700]),
            msg(30, LSURF_SET_EXCLUSIVE_ZONE, &[-1i32 as u32]),
            msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[1]),
        ] {
            assert_eq!(f.request(&mut m), Verdict::Forward);
        }
        // a full-screen cover, a wider strip, another edge, no margin, a huge zone, an exclusive edge
        for mut m in [
            msg(30, LSURF_SET_ANCHOR, &[1 | 2 | 4 | 8]),
            msg(30, LSURF_SET_SIZE, &[701, 0]),
            msg(30, LSURF_SET_SIZE, &[400, 300]),
            msg(30, LSURF_SET_ANCHOR, &[1 | 2 | 4]),
            msg(30, LSURF_SET_MARGIN, &[0, 0, 0, 0]),
            msg(30, LSURF_SET_EXCLUSIVE_ZONE, &[5000]),
            msg(30, LSURF_SET_EXCLUSIVE_EDGE, &[8]),
        ] {
            assert_eq!(with_surface().request(&mut m), Verdict::Kill);
        }
    }

    /// A filter with every global bound: compositor 3, subcompositor 4, viewporter 5, seat 6,
    /// data device manager 7, shm 8, output 9, layer shell 10, dmabuf 11.
    fn bound(shared: Rc<Shared>) -> Filter {
        let mut f = Filter::new(shared);
        f.request(&mut msg(WL_DISPLAY, GET_REGISTRY, &[2]));
        let ifaces = [
            "wl_compositor",
            "wl_subcompositor",
            "wp_viewporter",
            "wl_seat",
            "wl_data_device_manager",
            "wl_shm",
            "wl_output",
            "zwlr_layer_shell_v1",
            "zwp_linux_dmabuf_v1",
        ];
        for (i, iface) in ifaces.iter().enumerate() {
            let (name, id) = (i as u32 + 1, i as u32 + 3);
            f.event(&global_ev(2, name, iface));
            assert_eq!(f.request(&mut bind_req(2, name, iface, id)), Verdict::Forward);
        }
        f
    }

    #[test]
    fn surface_geometry_is_bounded() {
        let mut f = bound(shown());
        // what main.rs does: border 20 (on the layer surface), content 21 a subsurface BORDER in
        for mut m in [
            msg(3, COMPOSITOR_CREATE_SURFACE, &[20]),
            msg(3, COMPOSITOR_CREATE_SURFACE, &[21]),
            msg(4, SUBCOMPOSITOR_GET_SUBSURFACE, &[22, 21, 20]),
            msg(22, SUBSURFACE_SET_POSITION, &[3, 3]),
            msg(5, VIEWPORTER_GET_VIEWPORT, &[23, 20]),
            msg(5, VIEWPORTER_GET_VIEWPORT, &[24, 21]),
            msg(23, VIEWPORT_SET_DESTINATION, &[700, 1400]),
            msg(24, VIEWPORT_SET_DESTINATION, &[697, 1394]),
            msg(20, SURFACE_SET_BUFFER_SCALE, &[2]),
            msg(20, SURFACE_COMMIT, &[]),
            msg(6, SEAT_GET_POINTER, &[25]),
            msg(25, POINTER_SET_CURSOR, &[1, 0, 0, 0]),
            msg(7, DDM_GET_DATA_DEVICE, &[26, 6]),
            msg(26, DATA_DEVICE_START_DRAG, &[0, 20, 0, 1]),
        ] {
            assert_eq!(f.request(&mut m), Verdict::Forward);
        }
        // with no output mode seen, 4320 tall at most
        assert_eq!(f.request(&mut msg(23, VIEWPORT_SET_DESTINATION, &[700, 4320])), Verdict::Forward);
        for mut m in [
            msg(22, SUBSURFACE_SET_POSITION, &[-500i32 as u32, 0]),
            msg(22, SUBSURFACE_SET_POSITION, &[0, 4]),
            msg(23, VIEWPORT_SET_DESTINATION, &[701, 100]),
            msg(23, VIEWPORT_SET_DESTINATION, &[700, 4321]),
            msg(20, SURFACE_SET_BUFFER_SCALE, &[0]),
            msg(20, SURFACE_SET_BUFFER_SCALE, &[-1i32 as u32]),
            msg(20, SURFACE_OFFSET, &[-10i32 as u32, 0]),
            msg(25, POINTER_SET_CURSOR, &[1, 21, 0, 0]),
            msg(26, DATA_DEVICE_START_DRAG, &[0, 20, 21, 1]),
        ] {
            let mut f = bound(shown());
            for mut setup in [
                msg(3, COMPOSITOR_CREATE_SURFACE, &[20]),
                msg(3, COMPOSITOR_CREATE_SURFACE, &[21]),
                msg(4, SUBCOMPOSITOR_GET_SUBSURFACE, &[22, 21, 20]),
                msg(5, VIEWPORTER_GET_VIEWPORT, &[23, 20]),
                msg(6, SEAT_GET_POINTER, &[25]),
                msg(7, DDM_GET_DATA_DEVICE, &[26, 6]),
            ] {
                f.request(&mut setup);
            }
            assert_eq!(f.request(&mut m), Verdict::Kill, "{m:?}");
        }
        // the tallest output's mode caps the height
        let mut f = bound(shown());
        assert_eq!(f.event(&msg(9, OUTPUT_MODE, &[1, 2560, 1440, 60000])), Verdict::Forward);
        f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
        f.request(&mut msg(5, VIEWPORTER_GET_VIEWPORT, &[23, 20]));
        assert_eq!(f.request(&mut msg(23, VIEWPORT_SET_DESTINATION, &[700, 2560])), Verdict::Forward);
        assert_eq!(f.request(&mut msg(23, VIEWPORT_SET_DESTINATION, &[700, 2561])), Verdict::Kill);
    }

    #[test]
    fn buffers_without_a_viewport_are_bounded() {
        let mut f = bound(shown());
        f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
        f.request(&mut msg(8, SHM_CREATE_POOL, &[30, 1 << 24]));
        f.request(&mut msg(30, SHM_POOL_CREATE_BUFFER, &[31, 0, 1400, 2000, 5600, 0]));
        f.request(&mut msg(30, SHM_POOL_CREATE_BUFFER, &[32, 0, 1402, 2000, 5608, 0]));
        // 1400 px at scale 2 is the panel's 700
        f.request(&mut msg(20, SURFACE_ATTACH, &[31, 0, 0]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Kill);
        f.request(&mut msg(20, SURFACE_SET_BUFFER_SCALE, &[2]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Forward);
        f.request(&mut msg(20, SURFACE_ATTACH, &[32, 0, 0]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Kill);
        // a viewport destination sets the size whatever the buffer
        f.request(&mut msg(5, VIEWPORTER_GET_VIEWPORT, &[23, 20]));
        f.request(&mut msg(23, VIEWPORT_SET_DESTINATION, &[400, 1000]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Forward);
        // gone, the buffer counts again
        f.request(&mut msg(23, 0, &[]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Kill);
        // dmabuf; buffers of unknown size (a plain params create's too) only under a destination
        let mut f = bound(shown());
        f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
        f.request(&mut msg(11, DMABUF_CREATE_PARAMS, &[40]));
        f.request(&mut msg(40, PARAMS_CREATE_IMMED, &[41, 3000, 100, 0, 0]));
        f.request(&mut msg(40, PARAMS_CREATE_IMMED, &[43, 600, 100, 0, 0]));
        f.request(&mut msg(20, SURFACE_ATTACH, &[43, 0, 0]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Forward);
        f.request(&mut msg(20, SURFACE_ATTACH, &[41, 0, 0]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Kill);
        f.request(&mut msg(20, SURFACE_ATTACH, &[99, 0, 0]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Kill);
        assert_eq!(f.request(&mut msg(20, SURFACE_ATTACH, &[0, 5, 0])), Verdict::Kill);
    }

    #[test]
    fn reused_ids_stay_watched() {
        // an untracked object (a region) at 30 destroyed, 30 reused at once: its delete_id, coming
        // after, must not untrack the new layer surface
        let shared = shown();
        let mut f = bound(shared.clone());
        f.request(&mut msg(3, 1, &[30]));
        f.request(&mut msg(30, 0, &[]));
        assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
        assert_eq!(f.event(&msg(WL_DISPLAY, 1, &[30])), Verdict::Forward);
        assert_eq!(shared.layer_surfaces.get(), 1);
        assert_eq!(f.request(&mut msg(30, LSURF_SET_ANCHOR, &[15])), Verdict::Kill);
        // a new object on an id in use, or on the compositor's
        assert_eq!(f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[30])), Verdict::Kill);
        assert_eq!(f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[SERVER_IDS])), Verdict::Kill);
    }

    #[test]
    fn subsurfaces_dont_nest() {
        let mut f = bound(shown());
        for id in 20..=23 {
            f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[id]));
        }
        assert_eq!(f.request(&mut msg(4, SUBCOMPOSITOR_GET_SUBSURFACE, &[30, 21, 20])), Verdict::Forward);
        assert_eq!(f.request(&mut msg(4, SUBCOMPOSITOR_GET_SUBSURFACE, &[31, 22, 20])), Verdict::Forward);
        assert_eq!(f.request(&mut msg(4, SUBCOMPOSITOR_GET_SUBSURFACE, &[32, 23, 21])), Verdict::Kill);
        assert_eq!(f.request(&mut msg(4, SUBCOMPOSITOR_GET_SUBSURFACE, &[32, 20, 23])), Verdict::Kill);
    }

    /// The panel's layer surface 30 on surface 20, asking for `kb`.
    fn panel(f: &mut Filter, kb: u32) -> u32 {
        assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
        keyboard(f, kb)
    }

    /// Asks for `kb` on layer surface 30; what the compositor is asked instead.
    fn keyboard(f: &mut Filter, kb: u32) -> u32 {
        let mut m = msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[kb]);
        assert_eq!(f.request(&mut m), Verdict::Forward);
        word(&m, 8).unwrap()
    }

    /// `kb` for layer surface 30, with surface 20's commit.
    fn given(kb: u32) -> Vec<u8> {
        [msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[kb]), msg(20, SURFACE_COMMIT, &[])].concat()
    }

    /// Gives surface 20 a buffer and commits it: a layer surface maps.
    fn map(f: &mut Filter) -> Verdict {
        f.buffers.insert(40, (400, 1000));
        f.request(&mut msg(20, SURFACE_ATTACH, &[40, 0, 0]));
        f.request(&mut msg(20, SURFACE_COMMIT, &[]))
    }

    #[test]
    fn exclusive_keyboard_only_while_focused() {
        let shared = shown();
        let mut f = bound(shared.clone());
        f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
        // unfocused: sway would focus whatever maps asking for the keyboard, so nothing until then...
        assert_eq!(panel(&mut f, KB_EXCLUSIVE), KB_NONE);
        assert_eq!(keyboard(&mut f, KB_ON_DEMAND), KB_NONE);
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Forward);
        assert_eq!(f.unfocus(), Ok(None));
        // ...and a click away after
        assert_eq!(map(&mut f), Verdict::Then(given(KB_ON_DEMAND)));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Forward);
        assert_eq!(keyboard(&mut f, KB_EXCLUSIVE), KB_ON_DEMAND);
        assert_eq!(keyboard(&mut f, KB_NONE), KB_NONE);
        assert_eq!(f.unfocus(), Ok(None));
        shared.focused.set(true);
        assert_eq!(keyboard(&mut f, KB_EXCLUSIVE), KB_EXCLUSIVE);
        // focus gone while it holds it: the filter takes it back, with a commit
        shared.focused.set(false);
        assert_eq!(f.unfocus(), Ok(Some(given(KB_ON_DEMAND))));
        assert_eq!(f.unfocus(), Ok(None));
        // asked back, but never committed: the compositor still has it exclusive
        shared.focused.set(true);
        keyboard(&mut f, KB_EXCLUSIVE);
        f.request(&mut msg(20, SURFACE_COMMIT, &[]));
        keyboard(&mut f, KB_ON_DEMAND);
        shared.focused.set(false);
        assert_eq!(f.unfocus(), Ok(Some(given(KB_ON_DEMAND))));
        assert_eq!(f.unfocus(), Ok(None));
        // ...unless that commit would show a bad pending state
        shared.focused.set(true);
        keyboard(&mut f, KB_EXCLUSIVE);
        f.request(&mut msg(20, SURFACE_ATTACH, &[99, 0, 0]));
        shared.focused.set(false);
        assert_eq!(f.unfocus(), Err(()));
    }

    #[test]
    fn mapping_never_takes_the_keyboard_unfocused() {
        for kb in [KB_ON_DEMAND, KB_EXCLUSIVE] {
            // asked for while focused, on screen only after
            let shared = shown();
            shared.focused.set(true);
            let mut f = bound(shared.clone());
            f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
            assert_eq!(panel(&mut f, kb), kb);
            shared.focused.set(false);
            assert_eq!(f.unfocus(), Ok(Some(given(KB_NONE))));
            assert_eq!(map(&mut f), Verdict::Then(given(KB_ON_DEMAND)));
            // taken off screen to come back: the end
            f.request(&mut msg(20, SURFACE_ATTACH, &[0, 0, 0]));
            assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Kill);
        }
        // as flurry shows it: focused first, nothing of ours in between
        let shared = shown();
        shared.focused.set(true);
        let mut f = bound(shared);
        f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
        assert_eq!(panel(&mut f, KB_EXCLUSIVE), KB_EXCLUSIVE);
        assert_eq!(map(&mut f), Verdict::Forward);
    }

    #[test]
    fn no_layer_surface_while_hidden() {
        let shared = shown();
        shared.focused.set(true);
        let mut f = bound(shared.clone());
        f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
        panel(&mut f, KB_EXCLUSIVE);
        map(&mut f);
        // hidden: destroyed at once
        shared.visible.set(false);
        assert_eq!(f.hide(), Some(msg(30, LSURF_DESTROY, &[])));
        assert_eq!((f.hide(), f.unfocus(), shared.layer_surfaces.get()), (None, Ok(None), 0));
        // what the web process still asks of it goes nowhere, and its id stays its own until it lets go
        for mut m in [msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[1]), msg(30, LSURF_SET_SIZE, &[400, 0]), msg(30, 6, &[9])] {
            assert_eq!(f.request(&mut m), Verdict::Drop);
        }
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Forward);
        assert_eq!(bound_with_gone().request(&mut msg(30, LSURF_GET_POPUP, &[31])), Verdict::Kill);
        assert_eq!(bound_with_gone().request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[30])), Verdict::Kill);
        assert_eq!(f.request(&mut msg(30, LSURF_DESTROY, &[])), Verdict::Drop);
        // one made meanwhile (a show it read late) never gets to map
        assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Then(msg(30, LSURF_DESTROY, &[])));
        assert_eq!(f.request(&mut msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[2])), Verdict::Drop);
        assert_eq!(shared.layer_surfaces.get(), 0);
        // shown again: that one stays gone, the next is the panel's
        shared.visible.set(true);
        assert_eq!(f.request(&mut msg(30, LSURF_SET_KEYBOARD_INTERACTIVITY, &[2])), Verdict::Drop);
        assert_eq!(f.request(&mut msg(30, LSURF_DESTROY, &[])), Verdict::Drop);
        f.request(&mut msg(20, SURFACE_ATTACH, &[0, 0, 0]));
        assert_eq!(f.request(&mut msg(20, SURFACE_COMMIT, &[])), Verdict::Forward);
        assert_eq!(panel(&mut f, KB_EXCLUSIVE), KB_EXCLUSIVE);
        assert_eq!(map(&mut f), Verdict::Forward);

        fn bound_with_gone() -> Filter {
            let mut f = bound(shown());
            f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE));
            f.hide();
            f
        }
    }

    /// The hide reaches the compositor without the web process.
    #[test]
    fn hide_goes_out_at_once() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into(), shown());
        conn.hide();
        assert_eq!(conn.interest().1.events, libc::POLLIN);
        send(client.as_raw_fd(), &msg(WL_DISPLAY, GET_REGISTRY, &[2]), &[]).unwrap();
        send(server.as_raw_fd(), &global_ev(2, 5, "zwlr_layer_shell_v1"), &[]).unwrap();
        assert!(conn.pump());
        send(client.as_raw_fd(), &[bind_req(2, 5, "zwlr_layer_shell_v1", 10), get_layer_surface(10, 30, LAYER, NAMESPACE)].concat(), &[]).unwrap();
        assert!(conn.pump());
        drain(&server);
        conn.hide();
        assert_eq!(conn.interest().1.events, libc::POLLIN | libc::POLLOUT);
        assert!(conn.pump());
        assert_eq!(drain(&server).0, msg(30, LSURF_DESTROY, &[]));
        assert!(conn.up.lens.is_empty());
    }

    /// A commit held back would leave the keyboard with the panel after `unfocus`'s own commit.
    #[test]
    fn panel_commits_cant_be_held_back() {
        for iface in ["wp_linux_drm_syncobj_manager_v1", "wp_fifo_manager_v1", "wp_commit_timing_manager_v1"] {
            let with_manager = || {
                let mut f = bound(shown());
                f.event(&global_ev(2, 20, iface));
                assert_eq!(f.request(&mut bind_req(2, 20, iface, 19)), Verdict::Forward);
                f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
                f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[21]));
                f
            };
            // the page's own surface may, the panel's not
            let mut f = with_manager();
            assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
            assert_eq!(f.request(&mut msg(19, COMMIT_DELAY_GET, &[31, 21])), Verdict::Forward);
            assert_eq!(f.request(&mut msg(19, COMMIT_DELAY_GET, &[32, 20])), Verdict::Kill, "{iface}");
            // nor one that becomes the panel's afterwards
            let mut f = with_manager();
            assert_eq!(f.request(&mut msg(19, COMMIT_DELAY_GET, &[31, 20])), Verdict::Forward);
            assert_eq!(f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Kill, "{iface}");
        }
    }
    #[test]
    fn one_layer_surface_across_connections() {
        let shared = shown();
        let mut a = bound(shared.clone());
        assert_eq!(a.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
        let mut b = bound(shared.clone());
        assert_eq!(b.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Kill);
        // the first connection gone, its surface with it
        drop(a);
        let mut c = bound(shared.clone());
        assert_eq!(c.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE)), Verdict::Forward);
        assert_eq!(c.request(&mut msg(30, 7, &[])), Verdict::Forward);
        assert_eq!(shared.layer_surfaces.get(), 0);
    }

    #[test]
    fn hides_every_privileged_protocol() {
        for p in [
            "zwp_virtual_keyboard_manager_v1",
            "zwlr_virtual_pointer_manager_v1",
            "zwlr_screencopy_manager_v1",
            "ext_image_copy_capture_manager_v1",
            "ext_output_image_capture_source_manager_v1",
            "zwlr_export_dmabuf_manager_v1",
            "zwlr_data_control_manager_v1",
            "ext_data_control_manager_v1",
            "zwp_primary_selection_device_manager_v1",
            "zwp_input_method_manager_v2",
            "zwp_text_input_manager_v3",
            "zwlr_foreign_toplevel_manager_v1",
            "ext_foreign_toplevel_list_v1",
            "zwlr_gamma_control_manager_v1",
            "ext_session_lock_manager_v1",
            "zwlr_output_manager_v1",
            "zwlr_output_power_manager_v1",
            "zwp_keyboard_shortcuts_inhibit_manager_v1",
            "wp_security_context_manager_v1",
            "xdg_activation_v1",
            "zxdg_output_manager_v1",
        ] {
            assert!(!ALLOWED.contains(&p), "{p}");
        }
    }

    fn memfd() -> OwnedFd {
        let fd = unsafe { libc::memfd_create(c"t".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Everything readable on `s` now: (bytes, descriptor count).
    fn drain(s: &UnixStream) -> (Vec<u8>, usize) {
        let (mut buf, mut fds) = (vec![], VecDeque::new());
        recv(s.as_raw_fd(), &mut buf, &mut fds).unwrap();
        (buf, fds.len())
    }

    /// A web process waiting in a buffer swap when the panel is hidden gets out of it, to read the hide.
    #[test]
    fn frames_are_answered_while_hidden() {
        let answered = |f: &mut Filter| {
            let mut ids = vec![];
            let e = std::mem::take(&mut f.events);
            for m in e.chunks(12) {
                assert_eq!(header(m).map(|(_, op, size)| (op, size)), Some((CALLBACK_DONE, 12)));
                ids.push(word(m, 0).unwrap());
            }
            ids.sort();
            ids
        };
        let shared = shown();
        let mut f = bound(shared.clone());
        f.request(&mut msg(3, COMPOSITOR_CREATE_SURFACE, &[20]));
        panel(&mut f, KB_NONE);
        for id in 50..53 {
            assert_eq!(f.request(&mut msg(20, SURFACE_FRAME, &[id])), Verdict::Forward);
        }
        // the compositor's own answers while shown
        assert_eq!(f.event(&msg(51, CALLBACK_DONE, &[1])), Verdict::Forward);
        assert!(answered(&mut f).is_empty());
        shared.visible.set(false);
        f.hide();
        assert_eq!(answered(&mut f), [50, 52]);
        // whatever it still draws before it lets go, also after a new show
        f.request(&mut msg(20, SURFACE_FRAME, &[53]));
        assert_eq!(answered(&mut f), [53]);
        shared.visible.set(true);
        f.request(&mut msg(20, SURFACE_FRAME, &[54]));
        assert_eq!(answered(&mut f), [54]);
        f.request(&mut msg(30, LSURF_DESTROY, &[]));
        f.request(&mut msg(20, SURFACE_FRAME, &[55]));
        assert!(answered(&mut f).is_empty());
        // one made for a show already over
        shared.visible.set(false);
        f.request(&mut get_layer_surface(10, 30, LAYER, NAMESPACE));
        assert_eq!(answered(&mut f), [55]);
    }

    /// sway leaves the keyboard with the last surface that had it where nothing else takes it.
    #[test]
    fn no_keys_while_hidden() {
        let shared = shown();
        let mut f = bound(shared.clone());
        f.request(&mut msg(6, SEAT_GET_KEYBOARD, &[30]));
        let mut key = |visible: bool, key: u32, state: u32| {
            shared.visible.set(visible);
            f.event(&msg(30, KEYBOARD_KEY, &[1, 2, key, state])) == Verdict::Forward
        };
        assert!(key(true, 16, 1) && key(true, 16, 2) && key(true, 17, 1) && key(true, 17, 0));
        // the shortcut that hid it is still let go of, once; nothing typed after comes through
        assert!(key(false, 16, 0) && !key(false, 16, 0));
        assert!(!key(false, 18, 1) && !key(false, 18, 2) && !key(false, 18, 0) && !key(false, 19, 1));
        assert!(key(true, 19, 0) && key(true, 19, 1));
        // modifiers stay right (a leave forgets what was held)
        assert_eq!(f.event(&msg(30, KEYBOARD_LEAVE, &[1, 20])), Verdict::Forward);
        shared.visible.set(false);
        assert_eq!(f.event(&msg(30, KEYBOARD_KEY, &[1, 2, 19, 0])), Verdict::Drop);
        assert_eq!(f.event(&msg(30, 4, &[1, 0, 0, 0, 0])), Verdict::Forward);
    }

    #[test]
    fn no_paste_while_hidden() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let shared = shown();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into(), shared.clone());
        conn.filter = bound(shared.clone());
        conn.filter.request(&mut msg(7, DDM_GET_DATA_DEVICE, &[26, 6]));
        let offer = SERVER_IDS + 1;
        assert_eq!(conn.filter.event(&msg(26, DATA_DEVICE_DATA_OFFER, &[offer])), Verdict::Forward);
        // a read of the selection between two shm pools, each with its own file
        let files: Vec<OwnedFd> = (0..3).map(|_| memfd()).collect();
        let raw: Vec<RawFd> = files.iter().map(|f| f.as_raw_fd()).collect();
        let inode = |fd: RawFd| {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            unsafe { libc::fstat(fd, &mut st) };
            st.st_ino
        };
        let mut id = 40;
        let mut paste = |visible: bool| {
            shared.visible.set(visible);
            let pools = [msg(8, SHM_CREATE_POOL, &[id, 64]), msg(8, SHM_CREATE_POOL, &[id + 1, 64])];
            id += 2;
            let receive = msg(offer, DATA_OFFER_RECEIVE, &string_args("text/plain"));
            send(client.as_raw_fd(), &[&pools[0][..], &receive, &pools[1]].concat(), &raw).unwrap();
            assert!(conn.pump());
            let (mut buf, mut fds) = (vec![], VecDeque::new());
            recv(server.as_raw_fd(), &mut buf, &mut fds).unwrap();
            let inodes: Vec<u64> = fds.iter().map(|f| inode(f.as_raw_fd())).collect();
            (buf.len() - pools.concat().len(), inodes, receive.len())
        };
        let all: Vec<u64> = raw.iter().map(|&f| inode(f)).collect();
        let (extra, fds, len) = paste(true);
        assert_eq!((extra, fds), (len, all.clone()));
        for _ in 0..2 {
            let (extra, fds, _) = paste(false);
            assert_eq!((extra, fds), (0, vec![all[0], all[2]]));
        }
        assert_eq!(paste(true).1, all);
        // one without its descriptor: the end
        shared.visible.set(false);
        send(client.as_raw_fd(), &msg(offer, DATA_OFFER_RECEIVE, &string_args("x")), &[]).unwrap();
        assert!(!conn.pump());
    }

    #[test]
    fn relays_with_descriptors() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into(), Rc::default());
        // the client asks for the registry and sends a request with an fd, split over two writes
        let get = msg(WL_DISPLAY, GET_REGISTRY, &[2]);
        let with_fd = msg(5, 3, &[64]);
        let fd = memfd();
        let both = [get.clone(), with_fd.clone()].concat();
        send(client.as_raw_fd(), &both[..14], &[fd.as_raw_fd()]).unwrap();
        assert!(conn.pump());
        // the fd went ahead with the whole first message; the split one waits
        assert_eq!(drain(&server), (get.clone(), 1));
        send(client.as_raw_fd(), &both[14..], &[]).unwrap();
        assert!(conn.pump());
        assert_eq!(drain(&server), (with_fd, 0));
        // the compositor's globals come back filtered
        let events = [global_ev(2, 1, "wl_seat"), global_ev(2, 2, "zwlr_screencopy_manager_v1"), msg(7, 0, &[1])].concat();
        send(server.as_raw_fd(), &events, &[]).unwrap();
        assert!(conn.pump());
        assert_eq!(drain(&client).0, [global_ev(2, 1, "wl_seat"), msg(7, 0, &[1])].concat());
        // binding the hidden one ends the connection
        send(client.as_raw_fd(), &bind_req(2, 2, "zwlr_screencopy_manager_v1", 9), &[]).unwrap();
        assert!(!conn.pump());
    }

    #[test]
    fn many_descriptors_never_trail_their_message() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into(), Rc::default());
        // two batches of 28 (two client flushes), one fd per message, read by one pump
        let fds: Vec<OwnedFd> = (0..56).map(|_| memfd()).collect();
        let one = msg(5, 3, &[1]);
        for batch in fds.chunks(28) {
            let raw: Vec<RawFd> = batch.iter().map(|f| f.as_raw_fd()).collect();
            send(client.as_raw_fd(), &one.repeat(28), &raw).unwrap();
        }
        assert!(conn.pump());
        // each receive on the far side: never more than a send's worth, never fewer fds than the
        // messages so far need
        let (mut bytes, mut nfds) = (0, 0);
        loop {
            let (mut b, mut fds) = (vec![], VecDeque::new());
            if recv_one(server.as_raw_fd(), &mut b, &mut fds).unwrap().is_none() {
                break;
            }
            let n = fds.len();
            bytes += b.len();
            nfds += n;
            assert!(n <= MAX_FDS_PER_SEND);
            assert!(nfds >= bytes / one.len(), "{nfds} fds for {} messages", bytes / one.len());
            assert!(conn.pump());
        }
        assert_eq!((bytes, nfds), (56 * one.len(), 56));
    }

    #[test]
    fn delivers_the_last_words() {
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, server) = UnixStream::pair().unwrap();
        let hangup = proxy_s.as_raw_fd();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into(), Rc::default());
        // a protocol error, then the compositor hangs up: the client still reads the error
        let error = msg(WL_DISPLAY, 0, &[3, 1, 0]);
        send(server.as_raw_fd(), &error, &[]).unwrap();
        drop(server);
        // a test forking meanwhile holds a copy of the server end until its exec: wait for the hangup
        let mut p = libc::pollfd { fd: hangup, events: libc::POLLRDHUP, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut p, 1, -1) }, 1);
        assert!(!conn.pump());
        assert_eq!(drain(&client).0, error);
        // a bad size ends it
        let (client, proxy_c) = UnixStream::pair().unwrap();
        let (proxy_s, _server) = UnixStream::pair().unwrap();
        let mut conn = Conn::new(proxy_c.into(), proxy_s.into(), Rc::default());
        send(client.as_raw_fd(), &[1, 0, 0, 0, 0, 0, 6, 0], &[]).unwrap();
        assert!(!conn.pump());
    }
}
