//! The viewer: probing the terminal, the event loop, and drawing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::blocks::{self, Cell, Pyramid};
use crate::ctl::{self, Command as CtlCommand, GridToggle};
use crate::files::{self, Item, SortOrder};
use crate::grid::{Layout as GridLayout, RowSpec};
use crate::input::{Button, Event, Key, Mouse, MouseKind, Parser};
use crate::kitty::{self, Payload, Transport};
use crate::loader::{Form, GridRowRequest, Loader, Reply, Request, TilesRequest};
use crate::term::{self, Tty, Waker};
use crate::view::{Grid, Mode, Placement, View};
use crate::watch::Watcher;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DrawMode {
    #[default]
    Auto,
    Kitty,
    Blocks,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WatchMode {
    #[default]
    Off,
    Watch,
    Follow,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub mode: DrawMode,
    pub grid: bool,
    pub sort: SortOrder,
    pub watch: WatchMode,
    pub watch_dirs: Vec<PathBuf>,
    pub stream_stdin: bool,
    pub ctl: Option<PathBuf>,
    pub pick: bool,
    pub out_path: Option<PathBuf>,
}

pub enum Outcome {
    Ok,
    /// Selected paths in `--pick` mode (`None` if cancelled).
    Picked(Option<Vec<PathBuf>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewMode {
    Single,
    Grid,
}

/// How long transient status notices (such as "copied path") stay visible.
const NOTICE_TTL: Duration = Duration::from_secs(2);
/// Maximum cached composited grid rows kept in memory / terminal storage.
const MAX_GRID_ROWS: usize = 16;
/// How often `--watch` / `--follow` polls directories and file mtimes.
const WATCH_INTERVAL: Duration = Duration::from_millis(350);
/// Delay before retrying a freshly-modified watched file that failed mid-write.
const WATCH_RETRY_DELAY: Duration = Duration::from_millis(200);
/// A watched file touched this recently may still be being written, without
/// its times showing every change.
const WATCH_FRESH: Duration = Duration::from_secs(3);

const KEY_ZOOM: f64 = 1.25;
const WHEEL_ZOOM: f64 = 1.12;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const ESC_TIMEOUT: Duration = Duration::from_millis(40);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// While keys that switch images come closer together than this, qpic waits
/// for them to stop before it shows or sends anything. Keyboards repeat faster
/// than this, so holding a key down sends only the image it ends on. That image
/// is prepared in the meantime.
const SETTLE: Duration = Duration::from_millis(150);
/// How long input stays quiet before a prefetched image starts uploading in
/// the background, so pre-uploads never compete with rapid browsing or panning.
const PREFETCH_IDLE: Duration = Duration::from_millis(250);
/// How many uncached neighbors ahead to pre-upload into the terminal cache.
const PREFETCH_AHEAD: usize = 2;
/// Wait briefly after a zoom or pan stops before requesting a higher-resolution
/// upgrade or cropped tile.
const ZOOM_UPGRADE_DELAY: Duration = Duration::from_millis(80);
/// How much wider and taller than the window a cropped tile is, so that small
/// pans stay inside it.
const CROP_ROOM: f64 = 2.0;
/// The same for the part that goes first where sending is slow. A little more
/// than what is visible, so that the smallest drag doesn't need another.
const FIRST_CROP_ROOM: f64 = 1.1;
/// How long sending all of an image may take for that to be better than only
/// sending room to pan around what is visible.
const QUICK: Duration = Duration::from_millis(1500);
/// The largest image sent through a temporary file, and directly: (side, pixels).
const FILE_LIMIT: (u32, u64) = (8192, 40_000_000);
const DIRECT_LIMIT: (u32, u64) = (4096, 16_000_000);
/// A preview is at most this many pixels across, and no bigger than the window.
const PREVIEW_SIDE: f64 = 512.0;
/// How many bytes of a direct upload go between updates of its progress.
const PROGRESS_STEP: usize = 256 * 1024;
/// Maximum images kept in the cache; the byte budget normally governs first.
const CACHE_IMAGES: usize = 64;
/// Terminals limit the memory images take, counting four bytes a pixel.
/// Ghostty and Kitty allow 320 MB by default; Rex allows 128 MiB.
const KNOWN_STORAGE: u64 = 300_000_000;
const DEFAULT_STORAGE: u64 = 120 << 20;
const MIN_STORAGE: u64 = 16 << 20;
/// How many times to send the current image again, smaller each time, when
/// the terminal rejects or drops it.
const RETRIES: u8 = 3;
/// How long a temporary file may outlive its freed image before qpic deletes it.
const TEMP_FILE_GRACE: Duration = Duration::from_secs(30);

const HELP: &[(&str, &str)] = &[
    ("Scroll wheel", "Zoom at pointer (scroll in grid)"),
    ("Drag", "Pan"),
    ("Double-click", "Toggle 100% and fit"),
    ("+  -  0  1  f", "Zoom in/out, fit, 100%, fill"),
    ("z", "Lock zoom and pan across images"),
    ("Tab", "Toggle grid and single view"),
    ("Arrows  h j k l", "Pan or move in grid view"),
    ("n  p  Space", "Next, previous image"),
    ("Home  End", "First, last image"),
    ("m", "Mark image (Enter picks in --pick)"),
    ("r", "Reload image or grid"),
    ("y", "Copy image path to clipboard"),
    ("s", "Cycle sort (name, newest, oldest)"),
    ("i", "Show or hide the status bar"),
    ("q  Esc", "Quit (Esc returns to grid)"),
];

#[derive(Default, Debug)]
struct Caps {
    kitty: bool,
    /// Whether the terminal accepts PNG data (`f=100`) directly.
    kitty_png: bool,
    /// A temporary file directory the terminal reads images from, if any.
    temp_dir: Option<PathBuf>,
    sgr_pixels: bool,
    cell_px: Option<(f64, f64)>,
    window_px: Option<(f64, f64)>,
}

enum Backend {
    Kitty {
        transport: Transport,
        /// Whether the terminal accepts `f=100` PNG pass-through.
        png: bool,
        /// Images to hide, keeping their data, once the next frame is drawn.
        hidden: Vec<u32>,
        /// Images to free once the next frame is drawn.
        stale: Vec<u32>,
        /// The placement command last sent, so unchanged frames send nothing.
        last: Vec<u8>,
        /// The image ID last placed on screen, so switching between a cropped
        /// tile and its overview hides the previous one cleanly.
        last_shown_id: Option<u32>,
    },
    Blocks {
        truecolor: bool,
        prev: Vec<Cell>,
    },
}

/// How to make a picture sharp that was sent smaller than it is.
enum ZoomUpgrade {
    /// Go back to the whole image, which is sharp enough again.
    Overview(kitty::Image),
    /// Send the whole image at its own size.
    Whole,
    /// Send this `(x, y, w, h)` part of it, as it is too large to send whole.
    Region((u32, u32, u32, u32)),
}

/// What it takes to show an image again without decoding or uploading it.
enum Held {
    /// In the terminal. `complete` is false while only a preview is there.
    Kitty {
        img: kitty::Image,
        complete: bool,
        /// True when `img` covers the full image at native resolution.
        full_res: bool,
        /// Full-image overview kept alongside a cropped hi-res `img`.
        overview: Option<kitty::Image>,
    },
    Blocks(Pyramid),
}

/// A decoded image, shown now or kept in the cache.
struct Entry {
    index: usize,
    /// The file's modification time when loaded; a changed file is loaded again.
    modified: Option<SystemTime>,
    w: u32,
    h: u32,
    held: Held,
}

impl Entry {
    fn bytes(&self) -> u64 {
        match &self.held {
            Held::Kitty { img, overview, .. } => {
                let main = img.w as u64 * img.h as u64 * 4;
                let ov = overview.map_or(0, |o| o.w as u64 * o.h as u64 * 4);
                main + ov
            }
            Held::Blocks(p) => p.bytes(),
        }
    }

    fn kitty_id(&self) -> Option<u32> {
        match &self.held {
            Held::Kitty { img, .. } => Some(img.id),
            Held::Blocks(_) => None,
        }
    }

    fn has_kitty_id(&self, id: u32) -> bool {
        match &self.held {
            Held::Kitty { img, overview, .. } => {
                img.id == id || overview.is_some_and(|o| o.id == id)
            }
            Held::Blocks(_) => false,
        }
    }

    /// False for a preview, which stands in until the image itself arrives.
    fn complete(&self) -> bool {
        !matches!(
            self.held,
            Held::Kitty {
                complete: false,
                ..
            }
        )
    }
}

/// What is on screen. It stays there while another image loads, so it isn't
/// always the selected one.
enum Picture {
    Empty,
    Ready(Entry),
    Failed { index: usize, error: String },
}

/// The selected image, on its way from the loader to the screen.
struct Loading {
    /// The request's serial; replies to earlier requests are ignored.
    serial: u64,
    index: usize,
    modified: Option<SystemTime>,
    started: Instant,
    /// Whether a preview of it is on screen already.
    previewed: bool,
    /// Whether this load is upgrading an already-shown image on zoom.
    upgrade: bool,
}

/// What an image prepared in the background is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    /// To be in the terminal already when the user goes on to it.
    Neighbor,
    /// To pan the current picture, of which only the visible part is there.
    Surroundings,
}

/// An image being prepared in the background.
struct Prefetching {
    purpose: Purpose,
    serial: u64,
    index: usize,
    modified: Option<SystemTime>,
}

/// A prepared image waiting for idle time before uploading silently.
struct ReadyPrefetch {
    purpose: Purpose,
    index: usize,
    modified: Option<SystemTime>,
    w: u32,
    h: u32,
    region: (u32, u32, u32, u32),
    full_res: bool,
    image: Payload,
}

enum GridRowHeld {
    Kitty(kitty::Image),
    Blocks(Pyramid),
}

impl GridRowHeld {
    fn bytes(&self) -> u64 {
        match self {
            GridRowHeld::Kitty(img) => img.w as u64 * img.h as u64 * 4,
            GridRowHeld::Blocks(p) => p.bytes(),
        }
    }

    fn kitty_id(&self) -> Option<u32> {
        match self {
            GridRowHeld::Kitty(img) => Some(img.id),
            GridRowHeld::Blocks(_) => None,
        }
    }
}

struct GridRowEntry {
    row: usize,
    /// What the strip was made from: it is good for any row that has these
    /// images in this shape.
    paths: Vec<PathBuf>,
    spec: RowSpec,
    mtimes: Vec<Option<SystemTime>>,
    held: GridRowHeld,
}

#[derive(Clone, Copy)]
enum UploadTarget {
    Current {
        preview: bool,
    },
    Prefetch {
        purpose: Purpose,
        index: usize,
        modified: Option<SystemTime>,
    },
    GridRow {
        row: usize,
    },
}

/// A prepared image going to the terminal a piece at a time, so that keys
/// are read in between.
struct Upload {
    id: u32,
    /// The size of the image as decoded; `image` may hold it at another size.
    w: u32,
    h: u32,
    region: (u32, u32, u32, u32),
    full_res: bool,
    image: Payload,
    target: UploadTarget,
    /// How much of an encoded image has been sent.
    offset: usize,
    started: Option<Instant>,
}

impl Upload {
    fn is_prefetch(&self) -> bool {
        matches!(self.target, UploadTarget::Prefetch { .. })
    }

    fn is_preview(&self) -> bool {
        matches!(self.target, UploadTarget::Current { preview: true })
    }
}

pub fn run(items: Vec<Item>, start: usize, options: Options) -> Result<Outcome, String> {
    let tty = Tty::open().map_err(|e| format!("can't use the terminal: {e}"))?;
    term::install_panic_hook();
    let loader = tty
        .waker()
        .and_then(Loader::start)
        .map_err(|e| format!("can't start loading images: {e}"))?;
    let ctl = match options.ctl.clone() {
        Some(sock) => {
            let waker = tty
                .waker()
                .map_err(|e| format!("can't create control waker: {e}"))?;
            Some(
                ctl::Server::bind(sock, waker)
                    .map_err(|e| format!("can't open control socket: {e}"))?,
            )
        }
        None => None,
    };
    let stdin_rx = if options.stream_stdin {
        let waker = tty
            .waker()
            .map_err(|e| format!("can't create stdin waker: {e}"))?;
        Some(spawn_stdin_reader(waker).map_err(|e| format!("can't watch standard input: {e}"))?)
    } else {
        None
    };
    let mode = options.mode;
    let pick = options.pick;
    let mut app = App::new(tty, loader, ctl, stdin_rx, items, start, options);
    let result = app.run(mode);
    app.shutdown();
    result.map_err(|e| e.to_string())?;
    if pick {
        Ok(Outcome::Picked(app.picked))
    } else {
        Ok(Outcome::Ok)
    }
}

fn spawn_stdin_reader(waker: Waker) -> io::Result<Receiver<Item>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("qpic-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            let mut line = Vec::new();
            loop {
                line.clear();
                match lock.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        for item in files::parse_list(&line) {
                            if tx.send(item).is_err() {
                                return;
                            }
                            waker.wake();
                        }
                    }
                }
            }
        })?;
    Ok(rx)
}

struct App {
    tty: Tty,
    parser: Parser,
    /// When the parser was left holding the start of a sequence. If the rest
    /// doesn't follow, it was a key press on its own, such as Esc.
    partial_since: Option<Instant>,
    pending: VecDeque<Event>,
    out: Vec<u8>,
    backend: Backend,
    items: Vec<Item>,
    /// Finds a path in `items`. Made when first needed, and kept up to date
    /// from then on.
    places: Option<HashMap<PathBuf, usize>>,
    /// Short display names for `items`, disambiguating duplicate basenames.
    names: Vec<String>,
    /// Active sort order (for cycling with `s`).
    sort: SortOrder,
    /// The selected image: the one the status bar names.
    index: usize,
    view_mode: ViewMode,
    /// True when the user started in grid mode or opened the current image
    /// from the grid, so `Esc` returns to the grid rather than quitting.
    opened_from_grid: bool,
    grid_layout: GridLayout,
    grid_scroll: usize,
    /// Cached composited grid rows, least recently used first.
    grid_rows: Vec<GridRowEntry>,
    /// Currently placed grid row strips: `grid_row -> (kitty_id, vis_row)`.
    grid_placed: HashMap<usize, (u32, usize)>,
    /// Grid row currently being composited by the loader: `(serial, grid_row)`.
    grid_loading: Option<(u64, usize)>,
    /// The scroll position, layout and number of images that thumbnails were
    /// last prepared around.
    grid_ahead: Option<(usize, GridLayout, usize)>,
    /// The files' modification times when the loader was asked for a row. One
    /// that changes before the row is drawn has to be noticed.
    grid_asked: HashMap<usize, Vec<Option<SystemTime>>>,
    /// Live watch / follow configuration.
    watch: WatchMode,
    watcher: Watcher,
    watch_next: Option<Instant>,
    /// The modification time of the current image's file when it last failed
    /// to load, so that watching doesn't keep trying a broken file.
    watch_failed: Option<(usize, Option<SystemTime>)>,
    /// Retry once if a freshly-written watched image failed mid-save.
    reload_retry: Option<(usize, Instant)>,
    /// Live-streamed items from standard input (`--watch -` / `--follow -`).
    stdin_rx: Option<Receiver<Item>>,
    /// Control socket server (`--ctl <socket>`).
    ctl: Option<ctl::Server>,
    /// Marked image paths (toggled with `m`), preserved across sorts/reloads.
    marks: HashSet<PathBuf>,
    /// How many of `items` are marked.
    marked: usize,
    /// Whether `--pick` / `--out` picker mode is active.
    pick: bool,
    /// Confirmed picked paths when exiting `--pick` mode via `Enter`.
    picked: Option<Vec<PathBuf>>,
    picture: Picture,
    loader: Loader,
    /// The serial of the last request made of the loader.
    serial: u64,
    loading: Option<Loading>,
    /// Until when the selected image is held back, while keys are still
    /// switching images.
    hold_until: Option<Instant>,
    /// What the loader has prepared of it by then.
    held: Vec<Reply>,
    /// When a key last switched images.
    last_move: Option<Instant>,
    /// Direction the user last moved (+1 forward, -1 backward), for prefetching.
    last_dir: i8,
    /// When the user last interacted, so background pre-uploads wait for idle.
    last_input: Instant,
    /// Whether idle prefetching is enabled.
    prefetch_enabled: bool,
    /// An image being prepared in the background.
    prefetching: Option<Prefetching>,
    /// A prepared one ready to upload once input goes idle.
    ready_prefetch: Option<ReadyPrefetch>,
    /// Indices that failed to prefetch, so we don't spin on a broken neighbor.
    prefetch_failed: HashSet<usize>,
    /// Whether the neighbors are all taken care of, so that a drag doesn't look
    /// at their files again for every mouse report.
    prefetch_done: bool,
    /// The part of the current picture last asked for to have room to pan, so
    /// that it is asked for once even if it couldn't be as large as it should.
    surroundings: Option<(u32, u32, u32, u32)>,
    /// Whether room to pan has been sent for the current picture before. Once
    /// that is used up, all of the picture goes next, rather than part after part.
    roamed: bool,
    /// How many times moving the current picture has cut that short. Each time
    /// it starts all over, so it waits for ever longer pauses.
    cut_short: u32,
    /// How many pixels the last part of the current picture had, and how long
    /// they took to send.
    part_took: Option<(u64, Duration)>,
    /// How many pixels of the current picture went out in parts, so that they
    /// don't come to more than sending it once would have.
    parts_sent: u64,
    /// When to check whether zooming/panning needs a higher-resolution load.
    zoom_upgrade_at: Option<Instant>,
    /// Whether switching images keeps the current zoom and pan.
    zoom_locked: bool,
    /// Prepared images on their way to the terminal, the first of them in part.
    uploads: VecDeque<Upload>,
    /// The status bar as last drawn, so that it is only redrawn when it changes.
    last_status: String,
    /// Images viewed earlier, least recently viewed first.
    cache: Vec<Entry>,
    /// How many times the current image was sent again after the terminal lost or refused it.
    retries: u8,
    /// Bytes of terminal image storage qpic lets itself use, cache included.
    budget: u64,
    view: View,
    cols: u32,
    rows: u32,
    cw: f64,
    ch: f64,
    /// Whether the kernel reports the window's pixel size, which beats asking the terminal.
    ioctl_px: bool,
    status: bool,
    help: bool,
    message: Option<String>,
    /// Short-lived confirmation message (e.g. "copied path") with expiry.
    notice: Option<(String, Instant)>,
    drag: Option<(f64, f64)>,
    last_click: Option<(Instant, f64, f64)>,
    sgr_pixels: bool,
    dirty: bool,
    clear: bool,
    resized: bool,
    quit: bool,
    next_id: u32,
    /// Temporary files sent to the terminal, which deletes each one once it reads
    /// it. Some terminals read them lazily, so a file stays even after its image
    /// is freed; the time it was freed lets qpic clean up files left behind.
    temp_files: Vec<(u32, PathBuf, Option<Instant>)>,
    temp_dir: PathBuf,
    log: Option<File>,
}

impl App {
    fn new(
        tty: Tty,
        loader: Loader,
        ctl: Option<ctl::Server>,
        stdin_rx: Option<Receiver<Item>>,
        items: Vec<Item>,
        index: usize,
        options: Options,
    ) -> App {
        let grid = Grid {
            cols: 80,
            rows: 23,
            cw: 10.0,
            ch: 20.0,
        };
        let log = std::env::var_os("QPIC_LOG").and_then(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        });
        let prefetch_enabled = std::env::var("QPIC_PREFETCH").as_deref() != Ok("0");
        let names = files::display_names(&items);
        let grid_layout = GridLayout::compute(grid, items.len());
        let watch_next = (options.watch != WatchMode::Off).then(|| Instant::now() + WATCH_INTERVAL);
        App {
            tty,
            parser: Parser::default(),
            partial_since: None,
            pending: VecDeque::new(),
            out: Vec::new(),
            backend: Backend::Blocks {
                truecolor: true,
                prev: Vec::new(),
            },
            items,
            places: None,
            names,
            sort: options.sort,
            index,
            view_mode: if options.grid {
                ViewMode::Grid
            } else {
                ViewMode::Single
            },
            opened_from_grid: options.grid,
            grid_layout,
            grid_scroll: 0,
            grid_rows: Vec::new(),
            grid_placed: HashMap::new(),
            grid_loading: None,
            grid_ahead: None,
            grid_asked: HashMap::new(),
            watch: options.watch,
            watcher: Watcher::new(options.watch_dirs),
            watch_next,
            watch_failed: None,
            reload_retry: None,
            stdin_rx,
            ctl,
            marks: HashSet::new(),
            marked: 0,
            pick: options.pick,
            picked: None,
            picture: Picture::Empty,
            loader,
            serial: 0,
            loading: None,
            hold_until: None,
            held: Vec::new(),
            last_move: None,
            last_dir: 1,
            last_input: Instant::now(),
            prefetch_enabled,
            prefetching: None,
            ready_prefetch: None,
            prefetch_failed: HashSet::new(),
            prefetch_done: false,
            surroundings: None,
            roamed: false,
            cut_short: 0,
            part_took: None,
            parts_sent: 0,
            zoom_upgrade_at: None,
            zoom_locked: false,
            uploads: VecDeque::new(),
            last_status: String::new(),
            cache: Vec::new(),
            retries: 0,
            budget: storage_budget(),
            view: View::new(1, 1, grid),
            cols: 80,
            rows: 24,
            cw: 10.0,
            ch: 20.0,
            ioctl_px: false,
            status: true,
            help: false,
            message: None,
            notice: None,
            drag: None,
            last_click: None,
            sgr_pixels: false,
            dirty: true,
            clear: true,
            resized: false,
            quit: false,
            next_id: ((std::process::id() & 0x7fff) << 16) + 1,
            temp_files: Vec::new(),
            temp_dir: PathBuf::from("/tmp"),
            log,
        }
    }

    fn log(&self, args: std::fmt::Arguments) {
        if let Some(mut f) = self.log.as_ref() {
            let _ = writeln!(f, "{args}");
        }
    }

    fn alloc_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn run(&mut self, mode: DrawMode) -> io::Result<()> {
        self.tty.write_all(term::ENTER.as_bytes())?;
        // Over ssh the terminal takes a while to answer, long enough to decode
        // the first image. A PNG may well go to a terminal here as it is.
        if self.view_mode == ViewMode::Single
            && let Some(item) = self.items.get(self.index)
            && (!files::is_png(&item.path)
                || mode == DrawMode::Blocks
                || std::env::var_os("SSH_CONNECTION").is_some())
        {
            self.loader.warm(item.path.clone());
        }
        let caps = self.probe()?;
        self.log(format_args!("caps {caps:?} size {:?}", self.tty.size()));

        let use_kitty = match mode {
            DrawMode::Kitty => true,
            DrawMode::Blocks => false,
            DrawMode::Auto => caps.kitty,
        };
        self.backend = if use_kitty {
            let transport = match std::env::var("QPIC_TRANSPORT").as_deref() {
                Ok("direct") => Transport::Direct,
                Ok("file") => Transport::TempFile,
                _ if caps.temp_dir.is_some() && !relays_images() => Transport::TempFile,
                _ => Transport::Direct,
            };
            self.temp_dir = caps
                .temp_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("/tmp"));
            Backend::Kitty {
                transport,
                png: caps.kitty_png,
                hidden: Vec::new(),
                stale: Vec::new(),
                last: Vec::new(),
                last_shown_id: None,
            }
        } else {
            let truecolor = caps.kitty
                || matches!(
                    std::env::var("COLORTERM").as_deref(),
                    Ok("truecolor" | "24bit")
                );
            Backend::Blocks {
                truecolor,
                prev: Vec::new(),
            }
        };

        self.sgr_pixels = caps.sgr_pixels;
        let mut modes = String::from("\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        if caps.sgr_pixels {
            modes.push_str("\x1b[?1016h");
        }
        self.tty.write_all(modes.as_bytes())?;

        let size = self.tty.size();
        if let Some((w, h)) = caps.cell_px {
            (self.cw, self.ch) = (w, h);
        } else if let Some((w, h)) = caps.window_px {
            (self.cw, self.ch) = (w / size.cols.max(1) as f64, h / size.rows.max(1) as f64);
        }
        self.update_size();
        if !self.items.is_empty() {
            if self.view_mode == ViewMode::Grid {
                self.grid_scroll = self.grid_layout.ensure_visible(self.index, 0);
                self.step_grid_load();
            } else {
                self.start_load();
            }
        }
        self.main_loop()
    }

    /// Asks the terminal what it supports. Every terminal answers the device
    /// attributes query last, so its reply ends the wait.
    fn probe(&mut self) -> io::Result<Caps> {
        let direct_id = self.alloc_id();
        let png_id = self.alloc_id();
        let mut q = Vec::new();
        kitty::query(&mut q, direct_id, None);
        kitty::query_png(&mut q, png_id);
        let mut probes = Vec::new();
        for dir in kitty::temp_dirs() {
            let id = self.alloc_id();
            let path = kitty::temp_path(&dir, id);
            if std::fs::write(&path, [0u8; 3]).is_ok() {
                kitty::query(&mut q, id, Some(&path));
                probes.push((id, dir, path));
            }
        }
        q.extend_from_slice(b"\x1b[?1016$p\x1b[16t\x1b[14t\x1b[c");
        self.tty.write_all(&q)?;

        let mut caps = Caps::default();
        let deadline = Instant::now() + PROBE_TIMEOUT;
        'wait: loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.log(format_args!("probe timed out"));
                break;
            }
            let ready = self.tty.wait(Some(left))?;
            if ready.signal {
                // Taking the signal stops it ending every wait from here on.
                if self.tty.take_signals() {
                    self.quit = true;
                    break;
                }
                self.resized = true;
            }
            if !ready.input {
                continue;
            }
            self.read_input()?;
            while let Some(event) = self.parser.next(false) {
                match event {
                    Event::KittyReply { id, ok, .. } if id == direct_id => caps.kitty = ok,
                    Event::KittyReply { id, ok, .. } if id == png_id => caps.kitty_png = ok,
                    Event::KittyReply { id, ok, .. } if probes.iter().any(|p| p.0 == id) => {
                        if ok && caps.temp_dir.is_none() {
                            caps.temp_dir = probes.iter().find(|p| p.0 == id).map(|p| p.1.clone());
                        }
                    }
                    Event::ModeReport { mode: 1016, value } => {
                        caps.sgr_pixels = matches!(value, 1..=3)
                    }
                    Event::CellSize { w, h } if w > 0 && h > 0 => {
                        caps.cell_px = Some((w as f64, h as f64))
                    }
                    Event::WindowPx { w, h } if w > 0 && h > 0 => {
                        caps.window_px = Some((w as f64, h as f64))
                    }
                    Event::DeviceAttrs => break 'wait,
                    other => self.pending.push_back(other),
                }
            }
        }
        for (_, _, path) in probes {
            let _ = std::fs::remove_file(path);
        }
        Ok(caps)
    }

    fn image_grid(&self) -> Grid {
        let rows = self.rows.saturating_sub(self.status as u32).max(1);
        Grid {
            cols: self.cols,
            rows,
            cw: self.cw,
            ch: self.ch,
        }
    }

    fn update_size(&mut self) {
        let size = self.tty.size();
        self.cols = size.cols.max(1);
        self.rows = size.rows.max(1);
        self.ioctl_px = size.width_px > 0 && size.height_px > 0;
        if self.ioctl_px {
            self.cw = size.width_px as f64 / self.cols as f64;
            self.ch = size.height_px as f64 / self.rows as f64;
        } else {
            // Ask; the reply updates the cell size when it arrives.
            self.out.extend_from_slice(b"\x1b[16t");
        }
        self.view.set_grid(self.image_grid());
        let _ = self.refresh_grid(self.items.len());
        self.clear = true;
        self.dirty = true;
    }

    fn read_input(&mut self) -> io::Result<()> {
        let mut buf = [0u8; 65536];
        match self.tty.read(&mut buf) {
            Ok(0) => self.quit = true,
            Ok(n) => self.parser.feed(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    fn main_loop(&mut self) -> io::Result<()> {
        while !self.quit {
            while let Some(event) = self.pending.pop_front() {
                self.handle(event)?;
                if self.quit {
                    return Ok(());
                }
            }
            if self.resized {
                self.resized = false;
                self.last_input = Instant::now();
                self.update_size();
                self.schedule_zoom_upgrade();
            }
            self.take_replies();
            self.take_ctl()?;
            if self.quit {
                return Ok(());
            }
            self.take_streamed_items()?;
            if self.watch_next.is_some_and(|at| at <= Instant::now()) {
                self.watch_next = Some(Instant::now() + WATCH_INTERVAL);
                self.watch_poll()?;
            }
            if let Some((idx, at)) = self.reload_retry
                && at <= Instant::now()
            {
                self.reload_retry = None;
                if idx == self.index
                    && self.view_mode == ViewMode::Single
                    && self.loading.is_none()
                    && !self.items.is_empty()
                {
                    self.start_load_with(false, None, true);
                }
            }
            if self
                .notice
                .as_ref()
                .is_some_and(|(_, until)| *until <= Instant::now())
            {
                self.notice = None;
                self.dirty = true;
            }
            if self.view_mode == ViewMode::Grid {
                self.step_grid_load();
            } else if !self.items.is_empty() {
                if self.hold_until.is_some_and(|at| at <= Instant::now()) {
                    self.hold_until = None;
                    for reply in std::mem::take(&mut self.held) {
                        self.take_loaded(reply);
                    }
                }
                if self.zoom_upgrade_at.is_some_and(|at| at <= Instant::now()) {
                    self.zoom_upgrade_at = None;
                    self.maybe_upgrade_zoom();
                }
                self.step_prefetch();
            }
            // An upload goes a piece per turn of this loop, which looks for
            // input in between without waiting for any.
            let mut sending = self.send_some()?;
            if !sending {
                if self.view_mode == ViewMode::Grid {
                    self.step_grid_load();
                } else if !self.items.is_empty() {
                    self.step_prefetch();
                }
                sending = !self.uploads.is_empty();
            }
            self.draw()?;

            let timeout = if sending {
                Some(Duration::ZERO)
            } else {
                let now = Instant::now();
                let mut soonest: Option<Duration> = None;
                let mut consider = |d: Duration| {
                    soonest = Some(soonest.map_or(d, |cur| cur.min(d)));
                };
                if let Some(at) = self.hold_until {
                    consider(at.saturating_duration_since(now));
                }
                if let Some(at) = self.zoom_upgrade_at {
                    consider(at.saturating_duration_since(now));
                }
                if let Some(at) = self.watch_next {
                    consider(at.saturating_duration_since(now));
                }
                if let Some((_, at)) = self.reload_retry {
                    consider(at.saturating_duration_since(now));
                }
                if let Some((_, until)) = &self.notice {
                    consider(until.saturating_duration_since(now));
                }
                if let Some(since) = self.partial_since {
                    consider(ESC_TIMEOUT.saturating_sub(since.elapsed()));
                }
                if self.view_mode == ViewMode::Single
                    && self.prefetch_enabled
                    && self.ready_prefetch.is_some()
                    && self.zoom_upgrade_at.is_none()
                    && self.loading.is_none()
                    && self.uploads.is_empty()
                {
                    consider(
                        self.prefetch_pause()
                            .saturating_sub(self.last_input.elapsed()),
                    );
                }
                soonest
            };
            let ready = self.tty.wait(timeout)?;
            if ready.signal {
                if self.tty.take_signals() {
                    self.quit = true;
                }
                self.resized = true;
            }
            if ready.input {
                self.read_input()?;
            }
            // The start of a sequence with nothing after it for a while was a
            // key on its own.
            let flush = !ready.input
                && self
                    .partial_since
                    .is_some_and(|since| since.elapsed() >= ESC_TIMEOUT);
            while let Some(event) = self.parser.next(flush) {
                self.pending.push_back(event);
            }
            self.partial_since = match self.partial_since {
                _ if !self.parser.has_pending() => None,
                Some(since) if !ready.input => Some(since),
                _ => Some(Instant::now()),
            };
        }
        Ok(())
    }

    /// Draws what changed. In the middle of an upload the terminal takes text
    /// but no other graphics commands, so a foreground upload keeps going while
    /// the status bar stays current. A background prefetch upload yields at
    /// once so pan, zoom, and UI updates never wait for it.
    fn draw(&mut self) -> io::Result<()> {
        if self.dirty && self.mid_prefetch_upload() {
            self.pause_prefetch_upload()?;
        }
        if self.dirty && !self.mid_upload() {
            return self.render();
        }
        if !self.out.is_empty() {
            self.tty.write_all(&self.out)?;
            self.out.clear();
        }
        if self.dirty {
            self.flash_status()?;
        }
        Ok(())
    }

    fn mid_upload(&self) -> bool {
        self.uploads.front().is_some_and(|up| up.offset > 0)
    }

    fn mid_prefetch_upload(&self) -> bool {
        self.uploads
            .front()
            .is_some_and(|up| up.offset > 0 && up.is_prefetch())
    }

    /// Aborts a background prefetch upload mid-stream and keeps its prepared
    /// payload so it can resume cleanly once input goes idle again.
    fn pause_prefetch_upload(&mut self) -> io::Result<()> {
        let Some(mut up) = self.uploads.pop_front() else {
            return Ok(());
        };
        if !up.is_prefetch() {
            self.uploads.push_front(up);
            return Ok(());
        }
        if up.offset > 0 {
            self.tty.write_all(kitty::ABORT)?;
            self.log(format_args!("paused background prefetch upload"));
            if matches!(
                up.target,
                UploadTarget::Prefetch {
                    purpose: Purpose::Surroundings,
                    ..
                }
            ) {
                self.cut_short += 1;
                let pixels = up.image.w as u64 * up.image.h as u64;
                self.parts_sent += pixels * up.offset as u64 / up.image.data.len() as u64;
                if self.cut_short == 1 {
                    // It may have been more than there is time for.
                    self.surroundings = None;
                    return Ok(());
                }
            }
        }
        if let UploadTarget::Prefetch {
            purpose,
            index,
            modified,
        } = up.target
        {
            up.offset = 0;
            self.ready_prefetch = Some(ReadyPrefetch {
                purpose,
                index,
                modified,
                w: up.w,
                h: up.h,
                region: up.region,
                full_res: up.full_res,
                image: up.image,
            });
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) -> io::Result<()> {
        match event {
            Event::Key(k) => {
                self.last_input = Instant::now();
                self.key(k)?;
            }
            Event::Mouse(m) => {
                self.last_input = Instant::now();
                self.mouse(m)?;
            }
            Event::CellSize { w, h } if w > 0 && h > 0 && !self.ioctl_px => {
                (self.cw, self.ch) = (w as f64, h as f64);
                self.view.set_grid(self.image_grid());
                self.refresh_grid(self.items.len())?;
                self.clear = true;
                self.dirty = true;
            }
            Event::KittyReply {
                ok: false,
                message,
                id,
            } => {
                self.log(format_args!("kitty error for {id}: {message}"));
                let lost = message.starts_with("ENOENT") || message.starts_with("ENOMEM");
                // If the terminal dropped a cached grid row strip, clear it so it reloads.
                if let Some(pos) = self
                    .grid_rows
                    .iter()
                    .position(|r| r.held.kitty_id() == Some(id))
                {
                    let row = self.grid_rows.remove(pos);
                    self.grid_placed.remove(&row.row);
                    if let Backend::Kitty { stale, .. } = &mut self.backend {
                        stale.push(id);
                    }
                    if lost {
                        self.budget = (self.budget / 4 * 3).max(MIN_STORAGE);
                        self.make_room(0);
                    }
                    self.dirty = true;
                    return Ok(());
                }
                // If the terminal dropped a cached/prefetched image, evict it quietly.
                if let Some(pos) = self.cache.iter().position(|e| e.has_kitty_id(id)) {
                    let entry = self.cache.remove(pos);
                    if !lost || self.budget <= MIN_STORAGE {
                        // It would refuse it again.
                        self.prefetch_failed.insert(entry.index);
                    }
                    self.discard(entry);
                    if lost {
                        self.budget = (self.budget / 4 * 3).max(MIN_STORAGE);
                        self.make_room(0);
                    }
                    return Ok(());
                }
                let shown = match &self.picture {
                    Picture::Ready(entry) if entry.has_kitty_id(id) => entry.index,
                    _ => return Ok(()),
                };
                // The terminal dropped the image to make room, or refused it as
                // too big: it allows less than we assumed.
                if lost && (shown != self.index || self.retries < RETRIES) {
                    if let Picture::Ready(entry) =
                        std::mem::replace(&mut self.picture, Picture::Empty)
                    {
                        self.discard(entry);
                    }
                    self.clear = true;
                    self.dirty = true;
                    if shown != self.index {
                        // It was only on screen until the selected image
                        // arrives, which is on its way.
                        return Ok(());
                    }
                    // Send it again, smaller.
                    self.retries += 1;
                    self.budget = (self.budget / 4 * 3).max(MIN_STORAGE);
                    let budget = self.budget;
                    self.log(format_args!("storage budget now {budget} bytes"));
                    self.cancel_load()?;
                    self.make_room(0);
                    self.start_load();
                    return Ok(());
                }
                self.message = Some(format!("terminal: {message}"));
                self.dirty = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn key(&mut self, k: Key) -> io::Result<()> {
        if self.help {
            self.help = false;
            self.clear = true;
            self.dirty = true;
            if !matches!(k, Key::Char('q') | Key::Ctrl('c')) {
                return Ok(());
            }
        }
        if self.view_mode == ViewMode::Grid {
            return self.key_grid(k);
        }
        if self.items.is_empty() {
            match k {
                Key::Char('q') | Key::Ctrl('c') | Key::Esc => self.quit = true,
                Key::Char('?') => {
                    self.help = true;
                    self.clear = true;
                    self.dirty = true;
                }
                Key::Tab => self.enter_grid()?,
                Key::Char('r') => self.rescan()?,
                Key::Char('i') => {
                    self.status = !self.status;
                    self.view.set_grid(self.image_grid());
                    self.clear = true;
                    self.dirty = true;
                }
                _ => {}
            }
            return Ok(());
        }
        let ready = matches!(self.picture, Picture::Ready(_));
        let (cx, cy) = self.view.center();
        let step_x = (self.view.grid.width() / 8.0).max(self.cw);
        let step_y = (self.view.grid.height() / 8.0).max(self.ch);
        let before = (self.view.zoom, self.view.ox, self.view.oy);
        // Left and right pan a picture too wide for the window, unless it is
        // only on screen until the selected image arrives.
        let arrows_switch = self.view.fits_width() || self.shown() != Some(self.index);
        match k {
            Key::Char('q') | Key::Ctrl('c') => self.quit = true,
            Key::Esc => {
                if self.opened_from_grid {
                    self.enter_grid()?;
                } else {
                    self.quit = true;
                }
            }
            Key::Tab => self.enter_grid()?,
            Key::Char('?') => {
                self.help = true;
                self.clear = true;
            }
            Key::Char('+' | '=') => self.view.zoom_at(KEY_ZOOM, cx, cy),
            Key::Char('-' | '_') => self.view.zoom_at(1.0 / KEY_ZOOM, cx, cy),
            Key::Char('0') => self.view.set_mode(Mode::BestFit),
            Key::Char('f') => self.view.set_mode(Mode::Fit),
            Key::Char('1') => self.view.zoom_to(1.0, cx, cy),
            Key::Char('z') => {
                self.zoom_locked = !self.zoom_locked;
                let msg = if self.zoom_locked {
                    "zoom locked"
                } else {
                    "zoom unlocked"
                };
                self.set_notice(msg);
            }
            Key::Char('m') => self.toggle_mark(),
            Key::Char('r') => self.reload()?,
            Key::Char('y') => self.copy_path(),
            Key::Char('s') => self.cycle_sort()?,
            Key::Left if arrows_switch => {
                self.last_dir = -1;
                self.go(self.prev_index())?;
            }
            Key::Right if arrows_switch => {
                self.last_dir = 1;
                self.go(self.next_index())?;
            }
            Key::Left | Key::Char('h') => self.view.pan_by(step_x, 0.0),
            Key::Right | Key::Char('l') => self.view.pan_by(-step_x, 0.0),
            Key::Up | Key::Char('k') => self.view.pan_by(0.0, step_y),
            Key::Down | Key::Char('j') => self.view.pan_by(0.0, -step_y),
            Key::Enter if self.pick => self.confirm_pick(),
            Key::Char('n' | ' ') | Key::PageDown | Key::Enter => {
                self.last_dir = 1;
                self.go(self.next_index())?;
            }
            Key::Char('p') | Key::Backspace | Key::PageUp => {
                self.last_dir = -1;
                self.go(self.prev_index())?;
            }
            Key::Home | Key::Char('g') => self.go(0)?,
            Key::End | Key::Char('G') => self.go(self.items.len() - 1)?,
            Key::Char('i') => {
                self.status = !self.status;
                self.view.set_grid(self.image_grid());
                self.clear = true;
            }
            _ => {}
        }
        if ready && before != (self.view.zoom, self.view.ox, self.view.oy) {
            self.dirty = true;
            self.schedule_zoom_upgrade();
        }
        self.dirty |= self.clear;
        Ok(())
    }

    fn key_grid(&mut self, k: Key) -> io::Result<()> {
        let len = self.items.len();
        if len == 0 {
            match k {
                Key::Char('q') | Key::Ctrl('c') | Key::Esc => self.quit = true,
                Key::Char('?') => {
                    self.help = true;
                    self.clear = true;
                    self.dirty = true;
                }
                Key::Tab => self.exit_grid(false)?,
                Key::Char('r') => self.rescan()?,
                Key::Char('i') => {
                    self.status = !self.status;
                    self.clear = true;
                    self.dirty = true;
                }
                _ => {}
            }
            return Ok(());
        }
        let cols = self.grid_layout.cols.max(1);
        let page = (self.grid_layout.visible_rows * cols).max(1);
        let prev_index = self.index;
        let prev_scroll = self.grid_scroll;
        match k {
            Key::Char('q') | Key::Ctrl('c') | Key::Esc => self.quit = true,
            Key::Char('?') => {
                self.help = true;
                self.clear = true;
            }
            Key::Tab => self.exit_grid(false)?,
            Key::Enter if self.pick => self.confirm_pick(),
            Key::Enter => self.exit_grid(true)?,
            Key::Char('m') => self.toggle_mark(),
            Key::Left | Key::Char('h') => self.index = self.index.saturating_sub(1),
            Key::Right | Key::Char('l') => self.index = (self.index + 1).min(len - 1),
            Key::Up | Key::Char('k') => {
                if self.index >= cols {
                    self.index -= cols;
                }
            }
            Key::Down | Key::Char('j') => {
                if self.index + cols < len {
                    self.index += cols;
                } else {
                    self.index = len - 1;
                }
            }
            Key::Char('n' | ' ') => self.index = self.next_index(),
            Key::Char('p') | Key::Backspace => self.index = self.prev_index(),
            Key::PageDown => self.index = (self.index + page).min(len - 1),
            Key::PageUp => self.index = self.index.saturating_sub(page),
            Key::Home | Key::Char('g') => self.index = 0,
            Key::End | Key::Char('G') => self.index = len - 1,
            Key::Char(c @ '1'..='9') => {
                let offset = (c as usize) - ('1' as usize);
                let target = self.grid_scroll * cols + offset;
                if target < len {
                    self.index = target;
                    self.exit_grid(true)?;
                    return Ok(());
                }
            }
            Key::Char('r') => self.reload()?,
            Key::Char('y') => self.copy_path(),
            Key::Char('s') => self.cycle_sort()?,
            Key::Char('i') => {
                self.status = !self.status;
                self.refresh_grid(self.items.len())?;
                self.clear = true;
            }
            _ => {}
        }
        self.grid_scroll = self
            .grid_layout
            .ensure_visible(self.index, self.grid_scroll);
        if self.grid_scroll != prev_scroll {
            self.clear = true;
            self.dirty = true;
        } else if self.index != prev_index || self.clear {
            self.dirty = true;
        }
        Ok(())
    }

    fn toggle_mark(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let path = self.items[self.index].path.clone();
        if !self.marks.remove(&path) {
            self.marks.insert(path);
        }
        self.count_marks();
        self.dirty = true;
    }

    fn count_marks(&mut self) {
        self.marked = if self.marks.is_empty() {
            0
        } else {
            let marked = |it: &&Item| self.marks.contains(&it.path);
            self.items.iter().filter(marked).count()
        };
    }

    fn confirm_pick(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let marked: Vec<PathBuf> = self
            .items
            .iter()
            .filter(|it| self.marks.contains(&it.path))
            .map(|it| it.path.clone())
            .collect();
        let chosen = if marked.is_empty() {
            vec![self.items[self.index].path.clone()]
        } else {
            marked
        };
        self.picked = Some(chosen);
        self.quit = true;
    }

    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now() + NOTICE_TTL));
        self.dirty = true;
    }

    fn enter_grid(&mut self) -> io::Result<()> {
        if self.view_mode == ViewMode::Grid {
            return Ok(());
        }
        self.cancel_load()?;
        self.zoom_upgrade_at = None;
        self.view_mode = ViewMode::Grid;
        self.refresh_grid(self.items.len())?;
        self.message = None;
        self.clear = true;
        self.dirty = true;
        self.step_grid_load();
        Ok(())
    }

    fn exit_grid(&mut self, from_tile: bool) -> io::Result<()> {
        if self.view_mode == ViewMode::Single {
            return Ok(());
        }
        self.cancel_grid_load()?;
        self.hide_grid_rows();
        self.view_mode = ViewMode::Single;
        if from_tile {
            self.opened_from_grid = true;
        }
        self.clear = true;
        self.dirty = true;
        self.retries = 0;
        if self.items.is_empty() {
            Ok(())
        } else {
            self.select()
        }
    }

    fn reload(&mut self) -> io::Result<()> {
        if self.watch != WatchMode::Off {
            self.rescan()?;
        }
        if self.items.is_empty() {
            return Ok(());
        }
        if self.view_mode == ViewMode::Grid {
            self.cancel_grid_load()?;
            self.clear_grid_cache();
            self.loader.forget_tiles();
            self.clear = true;
            self.dirty = true;
            self.step_grid_load();
            self.set_notice("reloading grid");
            return Ok(());
        }
        self.cancel_load()?;
        self.prefetch_failed.remove(&self.index);
        self.loader.forget_decoded();
        if let Some(pos) = self.cache.iter().position(|e| e.index == self.index) {
            let entry = self.cache.remove(pos);
            self.discard(entry);
        }
        self.retries = 0;
        self.start_load();
        Ok(())
    }

    /// Processes any incoming `qpic ctl` commands from the control socket.
    fn take_ctl(&mut self) -> io::Result<()> {
        let mut incoming = Vec::new();
        if let Some(server) = &self.ctl {
            while let Some(req) = server.poll() {
                incoming.push(req);
            }
        }
        for req in incoming {
            let result = match req.command.clone() {
                CtlCommand::Show { items, grid } => self.replace_items(items, grid),
                CtlCommand::Add { items, focus } => self.append_items(items, focus),
                CtlCommand::Focus { target } => self.focus_target(&target),
                CtlCommand::Grid(mode) => {
                    let target_grid = match mode {
                        GridToggle::On => true,
                        GridToggle::Off => false,
                        GridToggle::Toggle => self.view_mode != ViewMode::Grid,
                    };
                    if target_grid {
                        self.enter_grid()?;
                        Ok("grid".into())
                    } else {
                        self.exit_grid(false)?;
                        Ok("single".into())
                    }
                }
                CtlCommand::Reload => {
                    self.reload()?;
                    Ok("reloaded".into())
                }
                CtlCommand::Status => {
                    let mode = if self.view_mode == ViewMode::Grid {
                        "grid"
                    } else {
                        "single"
                    };
                    let idx = if self.items.is_empty() {
                        0
                    } else {
                        self.index + 1
                    };
                    let path = self
                        .items
                        .get(self.index)
                        .map(|it| it.path.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    Ok(format!("{idx}/{}\t{mode}\t{path}", self.items.len()))
                }
                CtlCommand::Quit => {
                    self.quit = true;
                    Ok("bye".into())
                }
            };
            if self.quit {
                req.respond_and_flush(result);
                break;
            }
            req.respond(result);
        }
        Ok(())
    }

    fn replace_items(&mut self, items: Vec<Item>, grid: Option<bool>) -> Result<String, String> {
        let _ = self.cancel_load();
        let _ = self.cancel_grid_load();
        self.zoom_upgrade_at = None;
        let old = std::mem::replace(&mut self.items, items);
        files::sort_items(&mut self.items, self.sort);
        self.names = files::display_names(&self.items);
        self.count_marks();

        // Images that are in the new list too can be shown without loading.
        let picture = std::mem::replace(&mut self.picture, Picture::Empty);
        self.retire(picture);
        let places = files::places(&self.items);
        self.places = None;
        let _ = self.remap_indices(|i| places.get(&old.get(i)?.path).copied());
        self.places = Some(places);
        self.watcher.forget();

        self.index = 0;
        self.grid_scroll = 0;
        let _ = self.refresh_grid(0);
        self.drop_changed_grid_rows();
        self.message = None;
        if let Some(use_grid) = grid {
            self.view_mode = if use_grid {
                ViewMode::Grid
            } else {
                ViewMode::Single
            };
            if use_grid {
                self.opened_from_grid = true;
            }
        }
        self.clear = true;
        self.dirty = true;
        if !self.items.is_empty() {
            if self.view_mode == ViewMode::Grid {
                self.step_grid_load();
            } else if !self.show_cached() {
                self.start_load();
            }
        }
        Ok(format!("{} images", self.items.len()))
    }

    fn append_items(&mut self, incoming: Vec<Item>, focus: bool) -> Result<String, String> {
        let old_len = self.items.len();
        let mut target: Option<usize> = None;
        let mut recaptioned = false;
        let places = self
            .places
            .get_or_insert_with(|| files::places(&self.items));
        for item in incoming {
            let pos = match places.get(&item.path) {
                Some(&pos) => {
                    if item.caption.is_some() && self.items[pos].caption != item.caption {
                        self.items[pos].caption = item.caption;
                        recaptioned = true;
                    }
                    pos
                }
                None => {
                    let pos = self.items.len();
                    places.insert(item.path.clone(), pos);
                    self.items.push(item);
                    pos
                }
            };
            target.get_or_insert(pos);
        }
        let added = self.items.len() > old_len;
        if !added && !recaptioned && !focus {
            return Ok(format!("{} images", self.items.len()));
        }
        let mut same = old_len;
        if let Some(moved) = files::sort_items(&mut self.items, self.sort) {
            same = unmoved(&moved);
            let _ = self.remap_indices(|i| moved.get(i).copied());
            self.index = moved[self.index];
            target = target.map(|i| moved[i]);
            self.clear = true;
        }
        if same < old_len {
            self.names = files::display_names(&self.items);
        } else {
            files::extend_names(&mut self.names, &self.items);
        }
        self.count_marks();
        // A file caught half written may be whole by now.
        self.prefetch_failed.clear();
        if old_len == 0 {
            self.index = 0;
            self.clear = true;
        } else if focus && let Some(target) = target {
            self.index = target;
        }
        let _ = self.refresh_grid(same);
        if self.watch == WatchMode::Off {
            self.drop_changed_grid_rows();
        }
        // The names in an error message may have got longer or shorter.
        self.clear |= matches!(self.picture, Picture::Failed { .. });
        self.dirty = true;
        if !self.items.is_empty() {
            if self.view_mode == ViewMode::Grid {
                self.step_grid_load();
            } else if old_len == 0 || focus {
                let _ = self.select();
            }
        }
        Ok(format!("{} images", self.items.len()))
    }

    /// Takes the images at the given places, in order, off the list.
    fn remove_items(&mut self, gone: &[usize]) -> io::Result<()> {
        let mut left = 0;
        let mut gone_next = gone.iter().peekable();
        let place: Vec<Option<usize>> = (0..self.items.len())
            .map(|i| {
                if gone_next.next_if_eq(&&i).is_some() {
                    return None;
                }
                left += 1;
                Some(left - 1)
            })
            .collect();
        let mut kept = place.iter().map(Option::is_some);
        self.items.retain(|_| kept.next().unwrap_or(true));
        self.names = files::display_names(&self.items);
        self.count_marks();
        self.remap_indices(|i| *place.get(i)?)?;
        let selected = place[self.index];
        self.index = selected.unwrap_or_else(|| self.index.min(self.items.len().saturating_sub(1)));
        self.refresh_grid(gone.first().copied().unwrap_or(0))?;
        self.clear = true;
        self.dirty = true;
        if self.items.is_empty() {
            self.cancel_load()?;
            self.cancel_grid_load()?;
            self.zoom_upgrade_at = None;
            self.picture = Picture::Empty;
        } else if self.view_mode == ViewMode::Single && selected.is_none() {
            self.select()?;
        }
        Ok(())
    }

    fn focus_target(&mut self, target: &str) -> Result<String, String> {
        if self.items.is_empty() {
            return Err("no images loaded".into());
        }
        let found = if let Ok(n) = target.parse::<usize>()
            && n >= 1
            && n <= self.items.len()
        {
            Some(n - 1)
        } else {
            let target_path = PathBuf::from(target);
            let named = self.items.iter().enumerate().position(|(i, it)| {
                it.path == target_path
                    || self.names.get(i).is_some_and(|n| n == target)
                    || it
                        .path
                        .file_name()
                        .is_some_and(|f| f.to_string_lossy() == target)
            });
            // Otherwise it may be the same file by another path. That takes
            // longer to find out, so one with the same name goes first.
            named.or_else(|| {
                let canon = std::fs::canonicalize(&target_path).ok()?;
                let same = |it: &Item| std::fs::canonicalize(&it.path).is_ok_and(|c| c == canon);
                self.items
                    .iter()
                    .position(|it| it.path.file_name() == canon.file_name() && same(it))
                    .or_else(|| self.items.iter().position(same))
            })
        };
        let Some(idx) = found else {
            return Err(format!("no image matching {target}"));
        };
        self.index = idx;
        if self.view_mode == ViewMode::Grid {
            self.grid_scroll = self
                .grid_layout
                .ensure_visible(self.index, self.grid_scroll);
            self.clear = true;
            self.dirty = true;
            self.step_grid_load();
        } else {
            let _ = self.select();
        }
        Ok(self.file_name(idx).to_string())
    }

    /// Follows every image to its new place after the list changed. `place`
    /// gives it for an old one, or `None` if the image is gone.
    fn remap_indices(&mut self, place: impl Fn(usize) -> Option<usize>) -> io::Result<()> {
        if self.uploads.front().is_some_and(Upload::is_prefetch) {
            self.pause_prefetch_upload()?;
        }
        self.loader.abandon_prefetch();
        self.prefetching = None;
        self.ready_prefetch = None;
        self.prefetch_failed.clear();
        self.prefetch_done = false;
        self.surroundings = None;
        self.watch_failed = None;
        self.reload_retry = self
            .reload_retry
            .and_then(|(index, at)| Some((place(index)?, at)));
        if let Some(loading) = &mut self.loading {
            match place(loading.index) {
                Some(index) => loading.index = index,
                None => {
                    self.cancel_load()?;
                    self.message = None;
                }
            }
        }
        match std::mem::replace(&mut self.picture, Picture::Empty) {
            Picture::Ready(mut entry) => match place(entry.index) {
                Some(index) => {
                    entry.index = index;
                    self.picture = Picture::Ready(entry);
                }
                None => self.discard(entry),
            },
            Picture::Failed { index, error } => {
                if let Some(index) = place(index) {
                    self.picture = Picture::Failed { index, error };
                }
            }
            Picture::Empty => {}
        }
        for mut entry in std::mem::take(&mut self.cache) {
            match place(entry.index) {
                Some(index) => {
                    entry.index = index;
                    self.cache.push(entry);
                }
                None => self.discard(entry),
            }
        }
        if let Some(places) = &mut self.places {
            places.retain(|_, index| match place(*index) {
                Some(new) => {
                    *index = new;
                    true
                }
                None => false,
            });
        }
        Ok(())
    }

    /// Drains any newly streamed paths from live standard input (`--watch -` / `--follow -`).
    fn take_streamed_items(&mut self) -> io::Result<()> {
        let mut arrived = Vec::new();
        if let Some(rx) = &self.stdin_rx {
            while let Ok(item) = rx.try_recv() {
                match std::fs::metadata(&item.path) {
                    Ok(meta) if meta.is_dir() => {
                        if let Ok(list) = files::list_dir(&item.path, self.sort) {
                            arrived.extend(list);
                        }
                    }
                    Ok(_) => arrived.push(item),
                    Err(_) => {}
                }
            }
        }
        if !arrived.is_empty() {
            let follow = self.watch == WatchMode::Follow;
            let _ = self.append_items(arrived, follow);
        }
        Ok(())
    }

    /// Goes through everything in the watched folders again.
    fn rescan(&mut self) -> io::Result<()> {
        self.watcher.forget();
        self.watch_failed = None;
        self.watch_poll()
    }

    /// Polls watched directories for added/removed files and checks existing
    /// files for in-place modifications.
    fn watch_poll(&mut self) -> io::Result<()> {
        // 1. Look for added/removed images in watched directories.
        let changes = self.watcher.look(&self.items, &mut self.places);
        if !changes.gone.is_empty() {
            self.remove_items(&changes.gone)?;
        }
        let added = changes.added;
        if !added.is_empty() {
            // Pick the newest added image when following.
            let mut newest = added.last().unwrap().path.clone();
            let mut newest_time = std::fs::metadata(&newest).and_then(|m| m.modified()).ok();
            for it in &added {
                let t = std::fs::metadata(&it.path).and_then(|m| m.modified()).ok();
                if t > newest_time {
                    newest_time = t;
                    newest = it.path.clone();
                }
            }
            let was_empty = self.items.is_empty();
            let follow = self.watch == WatchMode::Follow;
            let _ = self.append_items(added, false);
            if follow
                && !was_empty
                && let Some(pos) = self.places.as_ref().and_then(|p| p.get(&newest).copied())
            {
                self.index = pos;
                if self.view_mode == ViewMode::Grid {
                    self.grid_scroll = self
                        .grid_layout
                        .ensure_visible(self.index, self.grid_scroll);
                    self.clear = true;
                    self.dirty = true;
                } else {
                    self.select()?;
                }
            }
        }

        if self.items.is_empty() {
            return Ok(());
        }

        // 2. Evict any cached single images whose file changed on disk.
        let mut i = 0;
        while i < self.cache.len() {
            let idx = self.cache[i].index;
            let stale = self.modified(idx) != self.cache[i].modified;
            if stale {
                let entry = self.cache.remove(i);
                self.discard(entry);
            } else {
                i += 1;
            }
        }

        // 3. Reload the currently displayed single image in place if modified.
        if self.view_mode == ViewMode::Single && self.loading.is_none() {
            let meta = std::fs::metadata(&self.items[self.index].path).ok();
            let non_empty = meta.as_ref().is_some_and(|m| m.len() > 0);
            let cur_mod = meta.as_ref().and_then(|m| m.modified().ok());
            let changed = non_empty
                && match &self.picture {
                    Picture::Ready(e) if e.index == self.index => cur_mod != e.modified,
                    Picture::Failed { index, .. } if *index == self.index => cur_mod.is_some(),
                    _ => false,
                };
            // Trying a broken file again only helps if something was done to it
            // since, which may be no more than a change of permissions.
            let hopeless = self.watch_failed == Some((self.index, cur_mod))
                && meta.is_some_and(|m| {
                    let touched = Duration::new(m.ctime().max(0) as u64, m.ctime_nsec() as u32);
                    let age = (SystemTime::UNIX_EPOCH + touched).elapsed();
                    age.is_ok_and(|age| age > WATCH_FRESH)
                });
            if changed && !hopeless {
                self.retries = 0;
                self.start_load_with(false, None, true);
            }
        }

        // 4. Invalidate any cached grid row whose files changed on disk.
        if self.view_mode == ViewMode::Grid && self.drop_changed_grid_rows() {
            self.dirty = true;
            self.step_grid_load();
        }
        Ok(())
    }

    /// Copies the selected image's absolute path to the clipboard using OSC 52.
    fn copy_path(&mut self) {
        let path = &self.items[self.index].path;
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.clone())
        });
        let encoded = STANDARD.encode(abs.as_os_str().as_bytes());
        let _ = write!(self.out, "\x1b]52;c;{encoded}\x1b\\");
        self.set_notice("copied path");
    }

    /// Cycles sort order (name -> newest -> oldest), keeping the current file
    /// selected and remapping cached image indices cleanly.
    fn cycle_sort(&mut self) -> io::Result<()> {
        if self.items.len() <= 1 {
            return Ok(());
        }
        self.sort = self.sort.cycle();
        if let Some(moved) = files::sort_items(&mut self.items, self.sort) {
            self.names = files::display_names(&self.items);
            self.remap_indices(|i| moved.get(i).copied())?;
            self.index = moved[self.index];
            self.refresh_grid(unmoved(&moved))?;
            self.drop_changed_grid_rows();
            if self.view_mode == ViewMode::Grid {
                self.step_grid_load();
            }
            self.clear = true;
        }
        self.set_notice(format!("sorted: {}", self.sort.label()));
        Ok(())
    }

    fn next_index(&self) -> usize {
        if self.items.is_empty() {
            0
        } else {
            (self.index + 1) % self.items.len()
        }
    }

    fn prev_index(&self) -> usize {
        if self.items.is_empty() {
            0
        } else {
            (self.index + self.items.len() - 1) % self.items.len()
        }
    }

    fn go(&mut self, index: usize) -> io::Result<()> {
        if index != self.index {
            self.index = index;
            self.retries = 0;
            self.select()?;
        }
        Ok(())
    }

    /// When an image's file last changed, if the file is still there. An
    /// image in the terminal is only good while this stays the same.
    fn modified(&self, index: usize) -> Option<SystemTime> {
        modified(&self.items[index].path)
    }

    /// The image on screen, which isn't the selected one while that loads.
    fn shown(&self) -> Option<usize> {
        match &self.picture {
            Picture::Ready(entry) => Some(entry.index),
            Picture::Failed { index, .. } => Some(*index),
            Picture::Empty => None,
        }
    }

    /// Whether another navigation key is already sitting in the input queue.
    fn pending_moves(&self) -> bool {
        self.pending.iter().any(|e| {
            matches!(
                e,
                Event::Key(
                    Key::Left
                        | Key::Right
                        | Key::Char('n' | 'p' | ' ' | 'g' | 'G')
                        | Key::PageUp
                        | Key::PageDown
                        | Key::Home
                        | Key::End
                        | Key::Enter
                        | Key::Backspace
                )
            )
        })
    }

    /// Brings the selected image to the screen. One that is cached shows at
    /// once. Any other has to load, and the status bar names it meanwhile.
    /// It goes to the terminal straight away after a single key, but only once
    /// the keys stop when they come quickly, so the images passed over cost
    /// nothing to send.
    fn select(&mut self) -> io::Result<()> {
        self.zoom_upgrade_at = None;
        self.take_replies();
        let now = Instant::now();
        let rapid = self
            .last_move
            .is_some_and(|last| now.duration_since(last) < SETTLE)
            || self.pending_moves();
        self.last_move = Some(now);
        let modified = self.modified(self.index);
        self.prefetch_done = false;
        self.drop_surroundings();
        self.roamed = false;
        self.cut_short = 0;
        self.part_took = None;
        self.parts_sent = 0;
        if self.shown() != Some(self.index) {
            self.loader.forget_decoded();
        }

        // If a background prefetch upload for this exact image is already in
        // flight, promote it instead of aborting and starting over.
        let promote_upload = self.uploads.front().is_some_and(|up| {
            matches!(
                up.target,
                UploadTarget::Prefetch { purpose: Purpose::Neighbor, index, modified: m }
                    if index == self.index && modified.is_some() && m == modified
            )
        });
        if promote_upload {
            if let Some(up) = self.uploads.front_mut() {
                up.target = UploadTarget::Current { preview: false };
            }
            self.loading = Some(Loading {
                serial: 0,
                index: self.index,
                modified,
                started: Instant::now(),
                previewed: false,
                upgrade: false,
            });
            self.message = Some("loading…".into());
            self.dirty = true;
            return Ok(());
        }

        self.cancel_load()?;
        self.message = None;
        self.dirty = true;
        match &self.picture {
            // It never left the screen, and its file is as it was.
            Picture::Ready(entry)
                if entry.index == self.index
                    && entry.complete()
                    && modified.is_some()
                    && entry.modified == modified =>
            {
                self.check_sharpness();
                return Ok(());
            }
            // An error about another image has nothing to say any more.
            Picture::Failed { index, .. } if *index != self.index => {
                self.picture = Picture::Empty;
                self.clear = true;
            }
            _ => {}
        }
        if self.show_cached() {
            return Ok(());
        }
        // If we already decoded this image in the background, queue it at once.
        if self
            .ready_prefetch
            .as_ref()
            .is_some_and(|p| p.index == self.index && modified.is_some() && p.modified == modified)
        {
            let ready = self.ready_prefetch.take().unwrap();
            self.loading = Some(Loading {
                serial: 0,
                index: ready.index,
                modified: ready.modified,
                started: Instant::now(),
                previewed: false,
                upgrade: false,
            });
            self.queue(
                ready.w,
                ready.h,
                ready.region,
                ready.full_res,
                ready.image,
                UploadTarget::Current { preview: false },
            );
            self.message = Some("loading…".into());
            self.dirty = true;
            return Ok(());
        }
        if rapid {
            self.hold_until = Some(now + SETTLE);
        }
        // If the loader is already preparing this exact file, let it go on.
        if let Some(pf) = self.prefetching.take_if(|pf| {
            pf.index == self.index
                && pf.purpose == Purpose::Neighbor
                && modified.is_some()
                && pf.modified == modified
        }) && self.loader.promote_prefetch(pf.serial)
        {
            self.loading = Some(Loading {
                serial: pf.serial,
                index: pf.index,
                modified: pf.modified,
                started: Instant::now(),
                previewed: false,
                upgrade: false,
            });
            self.message = Some("loading…".into());
        } else {
            self.start_load();
        }
        Ok(())
    }

    /// Gives up on having more of the current picture to pan in.
    fn drop_surroundings(&mut self) {
        self.surroundings = None;
        let surrounds = |purpose| purpose == Purpose::Surroundings;
        if self
            .prefetching
            .take_if(|pf| surrounds(pf.purpose))
            .is_some()
        {
            self.loader.abandon_prefetch();
        }
        self.ready_prefetch.take_if(|p| surrounds(p.purpose));
    }

    /// Shows the selected image from the cache, if it is there and its file
    /// hasn't changed since.
    fn show_cached(&mut self) -> bool {
        let index = self.index;
        let Some(pos) = self.cache.iter().position(|e| e.index == index) else {
            return false;
        };
        let entry = self.cache.remove(pos);
        let modified = self.modified(index);
        if modified.is_none() || entry.modified != modified {
            self.discard(entry);
            return false;
        }
        let id = entry.kitty_id();
        self.log(format_args!(
            "cached {} (id {id:?})",
            self.items[index].path.display()
        ));
        self.show(entry);
        self.check_sharpness();
        true
    }

    /// Retina-sharp viewport target for lazy full-res loading over direct
    /// transport: 2× when the terminal reports logical points (`cw < 14`), 1×
    /// when it already reports physical pixels.
    fn screen_fit_target(&self) -> (u32, u32) {
        let g = self.view.grid;
        let scale = if self.cw < 14.0 { 2.0 } else { 1.0 };
        let w = (g.width() * scale).round().max(1.0) as u32;
        let h = (g.height() * scale).round().max(1.0) as u32;
        (w, h)
    }

    fn kitty_limits(&self) -> Option<(Transport, bool, u32, u64)> {
        let Backend::Kitty { transport, png, .. } = self.backend else {
            return None;
        };
        let (max_side, pixels) = if transport == Transport::Direct {
            DIRECT_LIMIT
        } else {
            FILE_LIMIT
        };
        Some((transport, png, max_side, pixels.min(self.budget / 4)))
    }

    /// Asks the loader for the selected image.
    fn start_load(&mut self) {
        self.start_load_with(false, None, false);
    }

    fn start_load_with(
        &mut self,
        force_full: bool,
        region: Option<(u32, u32, u32, u32)>,
        upgrade: bool,
    ) {
        self.zoom_upgrade_at = None;
        let index = self.index;
        let path = self.items[index].path.clone();
        let modified = self.modified(index);
        // A load that was cut short may have left its preview on screen.
        let previewed = upgrade
            || matches!(
                &self.picture,
                Picture::Ready(entry)
                    if !entry.complete() && entry.index == index && entry.modified == modified
            );
        let form = match self.kitty_limits() {
            Some((transport, png, max_side, max_pixels)) => {
                let direct = transport == Transport::Direct;
                let g = self.view.grid;
                let bounds = |px: f64| px.clamp(1.0, PREVIEW_SIDE) as u32;
                let screen_fit =
                    (direct && !force_full && region.is_none()).then(|| self.screen_fit_target());
                Form::Kitty {
                    transport,
                    max_side,
                    max_pixels,
                    // A temporary file arrives whole, with no wait to fill.
                    preview: (direct && !previewed && region.is_none())
                        .then(|| (bounds(g.width()), bounds(g.height()))),
                    png,
                    screen_fit,
                    region,
                }
            }
            None => Form::Blocks,
        };
        self.serial += 1;
        self.loader.request(Request {
            serial: self.serial,
            path,
            form,
        });
        // It made way, and more to pan in depends on what comes now.
        self.drop_surroundings();
        self.prefetching = None;
        self.loading = Some(Loading {
            serial: self.serial,
            index,
            modified,
            started: Instant::now(),
            previewed,
            upgrade,
        });
        let message = if previewed {
            "loading full size…"
        } else {
            "loading…"
        };
        self.message = Some(message.into());
        self.dirty = true;
    }

    fn schedule_zoom_upgrade(&mut self) {
        if self.view_mode != ViewMode::Single {
            return;
        }
        let needs_check = matches!(
            &self.picture,
            Picture::Ready(Entry {
                index,
                held: Held::Kitty {
                    complete: true,
                    full_res: false,
                    ..
                } | Held::Kitty {
                    complete: true,
                    overview: Some(_),
                    ..
                },
                ..
            }) if *index == self.index
        );
        if !needs_check {
            return;
        }
        self.zoom_upgrade_at = Some(Instant::now() + ZOOM_UPGRADE_DELAY);
        // Have its pixels at hand by then, unless its file can go as it is.
        let path = &self.items[self.index].path;
        let decodes = match self.zoom_upgrade() {
            Some(ZoomUpgrade::Whole) => {
                !(files::is_png(path) && matches!(self.backend, Backend::Kitty { png: true, .. }))
            }
            Some(ZoomUpgrade::Region(_)) => true,
            Some(ZoomUpgrade::Overview(_)) | None => false,
        };
        if decodes {
            self.loader.warm(path.clone());
        }
    }

    /// What it would take for the picture to be sharp at this zoom, if it isn't.
    fn zoom_upgrade(&self) -> Option<ZoomUpgrade> {
        let (transport, _, max_side, max_pixels) = self.kitty_limits()?;
        let pl = self.view.placement()?;
        let Picture::Ready(entry) = &self.picture else {
            return None;
        };
        let Held::Kitty {
            img,
            complete: true,
            full_res,
            overview,
        } = entry.held
        else {
            return None;
        };
        if entry.index != self.index {
            return None;
        }
        let img_scale = img.w as f64 / img.region.2.max(1) as f64;
        if let Some(ov) = overview {
            let ov_scale = ov.w as f64 / ov.region.2.max(1) as f64;
            if self.view.zoom <= ov_scale * 1.1 {
                return Some(ZoomUpgrade::Overview(ov));
            }
            // Still zoomed in: check if current crop covers the visible area.
            if covers_placement(img.region, &pl) && (full_res || self.view.zoom <= img_scale * 1.15)
            {
                return None;
            }
        } else if full_res || self.view.zoom <= img_scale * 1.15 {
            return None;
        }

        let (w, h) = (entry.w, entry.h);
        let crop = |room| crop_region(&pl, w, h, max_side, max_pixels, room);
        let pixels = w as u64 * h as u64;
        let fits_whole = w <= max_side && h <= max_side && pixels <= max_pixels;
        let roomy = crop(CROP_ROOM);
        // Where sending is slow, what is visible goes first, and the rest once
        // there is nothing better to do. When moving on time and again leaves
        // no time for that, it goes as soon as that is the cheaper way.
        let all = if fits_whole { pixels } else { area(roomy) };
        let visible = (self.prefetch_enabled && transport == Transport::Direct)
            .then(|| crop(FIRST_CROP_ROOM))
            .filter(|r| {
                (self.parts_sent + area(*r)) * 2 < all || !fits_whole && self.parts_sent == 0
            });
        let region = match visible {
            Some(region) => region,
            None if fits_whole => return Some(ZoomUpgrade::Whole),
            None => roomy,
        };
        // One that the limits keep from covering the window would never show.
        (img.region != region && covers_placement(region, &pl))
            .then_some(ZoomUpgrade::Region(region))
    }

    /// Has the picture sharpened if it was put up with less than its zoom needs.
    fn check_sharpness(&mut self) {
        if self.zoom_upgrade().is_some() {
            self.schedule_zoom_upgrade();
        }
    }

    /// The part of the image to have in the terminal so that the picture can be
    /// panned, when it is zoomed in and only has what is visible.
    fn more_surroundings(&self) -> Option<(u32, u32, u32, u32)> {
        let (transport, _, max_side, max_pixels) = self.kitty_limits()?;
        let pl = self.view.placement()?;
        let Picture::Ready(entry) = &self.picture else {
            return None;
        };
        let Held::Kitty {
            img,
            overview: Some(_),
            ..
        } = entry.held
        else {
            return None;
        };
        if transport != Transport::Direct
            || entry.index != self.index
            || self.loading.is_some()
            || !self.uploads.is_empty()
            || self.zoom_upgrade_at.is_some()
            || !covers_placement(img.region, &pl)
            || has_room(img.region, &pl, entry.w, entry.h)
        {
            return None;
        }
        let (w, h) = (entry.w, entry.h);
        let region = crop_region(&pl, w, h, max_side, max_pixels, CROP_ROOM);
        // With all of it there, no pan needs any more.
        let pixels = w as u64 * h as u64;
        let quick = self.part_took.is_some_and(|(part, took)| {
            took.as_secs_f64() * pixels as f64 / part as f64 <= QUICK.as_secs_f64()
        });
        let whole = (w <= max_side && h <= max_side && pixels <= max_pixels)
            .then_some((0, 0, w, h))
            .filter(|_| {
                pixels <= area(region) * 2 || self.cut_short == 0 && (self.roamed || quick)
            });
        // It is there along with what it replaces for a moment.
        let fits = |r: &(u32, u32, u32, u32)| entry.bytes() + area(*r) * 4 <= self.budget;
        // Another part just as large for getting near the edge of this one would
        // add up. It can wait until the view is past the edge.
        let roomy = area(img.region) as f64 >= pl.src_w * pl.src_h * 1.5;
        let part = (!roomy).then_some(region);
        let region = whole.or(part).filter(fits).or(part.filter(fits))?;
        (self.surroundings != Some(region) && covers_placement(region, &pl)).then_some(region)
    }

    /// Checks whether zooming or panning into a lazy screen-fit or oversized
    /// image warrants loading full resolution or a cropped 1:1 region.
    fn maybe_upgrade_zoom(&mut self) {
        if self.loading.is_some() || !self.uploads.is_empty() {
            return;
        }
        let upgrade = self.zoom_upgrade();
        if matches!(upgrade, Some(ZoomUpgrade::Whole | ZoomUpgrade::Region(_)))
            && !self.current_is_fresh()
        {
            // A part of what the file holds now doesn't go with the rest.
            return self.start_load_with(false, None, true);
        }
        match upgrade {
            // Zoomed back out to where the full overview is already sharp:
            // drop the cropped region and return to the overview.
            Some(ZoomUpgrade::Overview(ov)) => {
                if let Picture::Ready(entry) = &mut self.picture
                    && let Held::Kitty {
                        img,
                        full_res,
                        overview,
                        ..
                    } = &mut entry.held
                {
                    let old_id = img.id;
                    *img = ov;
                    *overview = None;
                    *full_res = false;
                    // That leaves room for more neighbors.
                    self.prefetch_done = false;
                    if let Backend::Kitty { stale, last, .. } = &mut self.backend {
                        stale.push(old_id);
                        last.clear();
                    }
                    self.dirty = true;
                }
            }
            Some(ZoomUpgrade::Whole) => self.start_load_with(true, None, true),
            Some(ZoomUpgrade::Region(region)) => self.start_load_with(true, Some(region), true),
            None => {}
        }
    }

    /// Whether the picture on screen is still what its file holds.
    fn current_is_fresh(&self) -> bool {
        matches!(&self.picture, Picture::Ready(e) if self.modified(e.index) == e.modified)
    }

    /// Drives background prefetching and idle pre-uploads of neighboring images.
    fn step_prefetch(&mut self) {
        if !self.prefetch_enabled {
            return;
        }
        // Panning the picture on screen comes before going on to the next one.
        if self
            .ready_prefetch
            .as_ref()
            .is_some_and(|ready| ready.purpose == Purpose::Neighbor)
            && self.more_surroundings().is_some()
        {
            self.ready_prefetch = None;
            self.prefetch_done = false;
        }
        if self.ready_prefetch.is_some() {
            if self.loading.is_some()
                || self.zoom_upgrade_at.is_some()
                || !self.uploads.is_empty()
                || self.last_input.elapsed() < self.prefetch_pause()
            {
                return;
            }
            self.send_prefetched();
            // Unless there was no use for it any more, that's all for now.
            if !self.uploads.is_empty() {
                return;
            }
        }
        if self.prefetching.is_some() {
            return;
        }
        if let Some(region) = self.more_surroundings() {
            self.surroundings = Some(region);
            if self.current_is_fresh() {
                return self.prepare(Purpose::Surroundings, self.index, Some(region));
            }
        }
        if !self.prefetch_done {
            self.prepare_neighbor();
        }
    }

    /// How long input has to pause for the prepared image to go.
    fn prefetch_pause(&self) -> Duration {
        match &self.ready_prefetch {
            Some(ready) if ready.purpose == Purpose::Surroundings => {
                PREFETCH_IDLE * (1 << self.cut_short.min(4))
            }
            _ => PREFETCH_IDLE,
        }
    }

    /// The memory the selected image takes in the terminal, once the loader has
    /// done its part and has time for others.
    fn selected_bytes(&self) -> Option<u64> {
        if self.loading.is_some() {
            return self
                .uploads
                .iter()
                .find(|up| matches!(up.target, UploadTarget::Current { preview: false }))
                .map(|up| up.image.w as u64 * up.image.h as u64 * 4);
        }
        match &self.picture {
            Picture::Ready(e) if e.index == self.index && e.complete() => Some(e.bytes()),
            _ => None,
        }
    }

    /// Queues the prepared image, if the terminal still has a use for it.
    fn send_prefetched(&mut self) {
        let (Some(current_bytes), Some(ready)) =
            (self.selected_bytes(), self.ready_prefetch.take())
        else {
            return;
        };
        let modified = self.modified(ready.index);
        let still_fresh = modified.is_some() && ready.modified == modified;
        let incoming = ready.image.w as u64 * ready.image.h as u64 * 4;
        let fits = match ready.purpose {
            Purpose::Neighbor => {
                let held = |e: &Entry| e.index == ready.index && e.modified == modified;
                if !still_fresh
                    || !self.neighbors().contains(&ready.index)
                    || self.cache.iter().any(held)
                {
                    self.prefetch_done = false;
                    return;
                }
                // If this one doesn't fit, those after it are for later too.
                let fits = self.neighbor_fits(ready.index, current_bytes + incoming);
                self.prefetch_done = !fits;
                fits
            }
            Purpose::Surroundings => {
                if ready.index != self.index
                    || !self
                        .view
                        .placement()
                        .is_some_and(|pl| covers_placement(ready.region, &pl))
                {
                    self.surroundings = None;
                    return;
                }
                still_fresh && current_bytes + incoming <= self.budget
            }
        };
        if fits {
            self.queue(
                ready.w,
                ready.h,
                ready.region,
                ready.full_res,
                ready.image,
                UploadTarget::Prefetch {
                    purpose: ready.purpose,
                    index: ready.index,
                    modified: ready.modified,
                },
            );
        }
    }

    /// Whether there is room for neighbor `index` next to the other neighbors,
    /// if it and the selected image take `bytes`. Without that, one would push
    /// out another, to be prepared again in turn.
    fn neighbor_fits(&self, index: usize, bytes: u64) -> bool {
        let neighbors = self.neighbors();
        let others = self.cache.iter();
        let others = others.filter(|e| e.index != index && neighbors.contains(&e.index));
        others.map(Entry::bytes).sum::<u64>() + bytes <= self.budget
    }

    /// Asks the loader for the next neighbor the terminal doesn't have.
    fn prepare_neighbor(&mut self) {
        let Some(current_bytes) = self.selected_bytes() else {
            return;
        };
        let Some(target) = self.next_prefetch_candidate(current_bytes) else {
            self.prefetch_done = true;
            return;
        };
        self.prepare(Purpose::Neighbor, target, None);
    }

    /// Asks the loader to prepare an image, or a part of it, in the background.
    fn prepare(&mut self, purpose: Purpose, target: usize, region: Option<(u32, u32, u32, u32)>) {
        let modified = self.modified(target);
        let form = match self.kitty_limits() {
            Some((transport, png, max_side, max_pixels)) => {
                let direct = transport == Transport::Direct;
                Form::Kitty {
                    transport,
                    max_side,
                    max_pixels,
                    preview: None,
                    png,
                    screen_fit: (direct && region.is_none()).then(|| self.screen_fit_target()),
                    region,
                }
            }
            None => Form::Blocks,
        };
        self.serial += 1;
        self.loader.prefetch(Request {
            serial: self.serial,
            path: self.items[target].path.clone(),
            form,
        });
        self.prefetching = Some(Prefetching {
            purpose,
            serial: self.serial,
            index: target,
            modified,
        });
    }

    /// The images likely to be asked for next: ahead in the movement direction,
    /// then one behind.
    fn neighbors(&self) -> Vec<usize> {
        let len = self.items.len();
        let mut neighbors = Vec::with_capacity(PREFETCH_AHEAD + 1);
        for step in 1..=PREFETCH_AHEAD.min(len.saturating_sub(1)) {
            neighbors.push(if self.last_dir >= 0 {
                (self.index + step) % len
            } else {
                (self.index + len - step) % len
            });
        }
        let behind = if self.last_dir >= 0 {
            self.prev_index()
        } else {
            self.next_index()
        };
        if !neighbors.contains(&behind) && behind != self.index {
            neighbors.push(behind);
        }
        neighbors
    }

    fn next_prefetch_candidate(&self, current_bytes: u64) -> Option<usize> {
        let on_its_way = |idx: usize| {
            self.uploads
                .iter()
                .any(|up| matches!(up.target, UploadTarget::Prefetch { index, .. } if index == idx))
        };
        let next = self.neighbors().into_iter().find(|&idx| {
            !self.prefetch_failed.contains(&idx)
                && !on_its_way(idx)
                && !self.cache.iter().any(|e| {
                    e.index == idx && self.modified(idx).is_some_and(|m| e.modified == Some(m))
                })
        })?;
        // It is likely as large as this one.
        self.neighbor_fits(next, current_bytes * 2).then_some(next)
    }

    /// Requests the next uncached visible grid row from the background loader.
    fn step_grid_load(&mut self) {
        // One row can be composited while another is on its way.
        if self.view_mode != ViewMode::Grid
            || self.grid_loading.is_some()
            || self.uploads.len() > 1
            || self.items.is_empty()
        {
            return;
        }
        let start = self.grid_scroll;
        let end = (start + self.grid_layout.visible_rows).min(self.grid_layout.total_rows);
        let mut missing = (start..end).filter(|&row| {
            !self.grid_rows.iter().any(|e| e.row == row)
                && !self
                    .uploads
                    .iter()
                    .any(|up| matches!(up.target, UploadTarget::GridRow { row: r } if r == row))
        });
        let Some(row) = missing.next() else {
            return self.prepare_tiles_nearby();
        };
        let paths = self.row_paths(row);
        let mtimes = paths.iter().map(|path| modified(path)).collect();
        self.grid_asked.insert(row, mtimes);
        let next = missing.flat_map(|row| self.row_paths(row)).collect();
        let (transport, png, blocks) = match self.backend {
            Backend::Kitty { transport, png, .. } => (transport, png, false),
            Backend::Blocks { .. } => (Transport::Direct, false, true),
        };
        self.serial += 1;
        self.loader.request_grid_row(GridRowRequest {
            serial: self.serial,
            row,
            paths,
            next,
            spec: self.grid_layout.row_spec(),
            transport,
            png,
            blocks,
        });
        self.prefetching = None;
        self.grid_ahead = None;
        self.grid_loading = Some((self.serial, row));
    }

    fn row_paths(&self, row: usize) -> Vec<PathBuf> {
        let cols = self.grid_layout.cols.max(1);
        let first = (row * cols).min(self.items.len());
        let last = (first + cols).min(self.items.len());
        self.items[first..last]
            .iter()
            .map(|it| it.path.clone())
            .collect()
    }

    /// With the visible rows done, has the thumbnails of a page below and the
    /// row above decoded, so that scrolling only has to composite them.
    fn prepare_tiles_nearby(&mut self) {
        let around = (self.grid_scroll, self.grid_layout, self.items.len());
        if !self.prefetch_enabled || self.grid_ahead == Some(around) {
            return;
        }
        self.grid_ahead = Some(around);
        let end = self.grid_scroll + self.grid_layout.visible_rows;
        let below = end..(end + self.grid_layout.visible_rows).min(self.grid_layout.total_rows);
        let above = self.grid_scroll.checked_sub(1);
        let paths: Vec<PathBuf> = below
            .chain(above)
            .flat_map(|row| self.row_paths(row))
            .collect();
        if !paths.is_empty() {
            self.serial += 1;
            // It takes the place of any image being prepared.
            self.prefetching = None;
            self.loader.prefetch_tiles(TilesRequest {
                serial: self.serial,
                paths,
                spec: self.grid_layout.row_spec(),
            });
        }
    }

    fn cancel_grid_load(&mut self) -> io::Result<()> {
        if self.grid_loading.take().is_some() {
            self.loader.abandon();
        }
        if self
            .uploads
            .front()
            .is_some_and(|up| matches!(up.target, UploadTarget::GridRow { .. }))
        {
            if self.mid_upload() {
                self.tty.write_all(kitty::ABORT)?;
            }
            self.uploads.clear();
        }
        Ok(())
    }

    fn hide_grid_rows(&mut self) {
        if let Backend::Kitty { hidden, .. } = &mut self.backend {
            for (_, (id, _)) in self.grid_placed.drain() {
                hidden.push(id);
            }
        } else {
            self.grid_placed.clear();
        }
    }

    fn clear_grid_cache(&mut self) {
        self.grid_placed.clear();
        if let Backend::Kitty { stale, .. } = &mut self.backend {
            for entry in self.grid_rows.drain(..) {
                if let Some(id) = entry.held.kitty_id() {
                    stale.push(id);
                }
            }
        } else {
            self.grid_rows.clear();
        }
    }

    /// Lays out the grid again after the window or the list changed, the list
    /// other than in its first `same` images. Strips that still have the right
    /// images in them stay, whichever row they are for now.
    fn refresh_grid(&mut self, same: usize) -> io::Result<()> {
        let layout = GridLayout::compute(self.image_grid(), self.items.len());
        let old = std::mem::replace(&mut self.grid_layout, layout);
        // Other thumbnails may be near by now.
        self.grid_ahead = None;
        let scroll = layout.ensure_visible(self.index, self.grid_scroll);
        let reshaped = layout
            != GridLayout {
                count: layout.count,
                total_rows: layout.total_rows,
                ..old
            };
        if reshaped || scroll != self.grid_scroll {
            self.grid_scroll = scroll;
            self.clear |= self.view_mode == ViewMode::Grid;
        }

        let (cols, spec) = (layout.cols.max(1), layout.row_spec());
        // A strip on its way is for a row by number.
        let still_right = |row: usize| spec == old.row_spec() && (row + 1) * cols <= same;
        let loading = self.grid_loading.map(|(_, row)| row);
        let uploading = self.uploads.iter().filter_map(|up| match up.target {
            UploadTarget::GridRow { row } => Some(row),
            _ => None,
        });
        if !loading.into_iter().chain(uploading).all(still_right) {
            self.cancel_grid_load()?;
        }

        for mut entry in std::mem::take(&mut self.grid_rows) {
            let matches = |tiles: &[Item]| tiles.iter().map(|it| &it.path).eq(&entry.paths);
            let row = if entry.spec != spec {
                None
            } else if self.items.chunks(cols).nth(entry.row).is_some_and(matches) {
                Some(entry.row)
            } else {
                self.items.chunks(cols).position(matches)
            };
            match row {
                Some(row) if !self.grid_rows.iter().any(|e| e.row == row) => {
                    if row != entry.row
                        && let Some((id, _)) = self.grid_placed.remove(&entry.row)
                        && let Backend::Kitty { hidden, .. } = &mut self.backend
                    {
                        hidden.push(id);
                    }
                    entry.row = row;
                    self.grid_rows.push(entry);
                }
                _ => self.free_grid_row(entry),
            }
        }
        Ok(())
    }

    fn free_grid_row(&mut self, entry: GridRowEntry) {
        self.grid_placed.remove(&entry.row);
        if let (Backend::Kitty { stale, .. }, Some(id)) = (&mut self.backend, entry.held.kitty_id())
        {
            stale.push(id);
        }
    }

    /// Drops the strips with an image in them whose file has changed. Returns
    /// whether there were any.
    fn drop_changed_grid_rows(&mut self) -> bool {
        let before = self.grid_rows.len();
        for entry in std::mem::take(&mut self.grid_rows) {
            let modified = entry.paths.iter().map(|path| modified(path));
            if modified.eq(entry.mtimes.iter().copied()) {
                self.grid_rows.push(entry);
            } else {
                self.free_grid_row(entry);
            }
        }
        self.grid_rows.len() < before
    }

    fn cache_grid_row(&mut self, row: usize, held: GridRowHeld) {
        if let Some(pos) = self.grid_rows.iter().position(|e| e.row == row) {
            let old = self.grid_rows.remove(pos);
            if let (Backend::Kitty { stale, .. }, Some(id)) =
                (&mut self.backend, old.held.kitty_id())
            {
                stale.push(id);
            }
            self.grid_placed.remove(&row);
        }
        let cols = self.grid_layout.cols.max(1);
        let first = row * cols;
        let last = (first + cols).min(self.items.len());
        let tiles = self.items[first..last].iter();
        self.grid_rows.push(GridRowEntry {
            row,
            paths: tiles.map(|it| it.path.clone()).collect(),
            mtimes: self.grid_asked.remove(&row).unwrap_or_default(),
            spec: self.grid_layout.row_spec(),
            held,
        });
        while self.grid_rows.len() > MAX_GRID_ROWS {
            let start = self.grid_scroll;
            let end = start + self.grid_layout.visible_rows;
            let evict_pos = self
                .grid_rows
                .iter()
                .position(|e| e.row < start || e.row >= end)
                .unwrap_or(0);
            let old = self.grid_rows.remove(evict_pos);
            self.grid_placed.remove(&old.row);
            if let (Backend::Kitty { stale, .. }, Some(id)) =
                (&mut self.backend, old.held.kitty_id())
            {
                stale.push(id);
            }
        }
        self.make_room(0);
        self.dirty = true;
    }

    /// Stops loading: the loader drops its work, and an upload under way ends
    /// where it is.
    fn cancel_load(&mut self) -> io::Result<()> {
        self.hold_until = None;
        self.held.clear();
        if self.loading.take().is_some() {
            self.loader.abandon();
        }
        if self.mid_upload() {
            self.tty.write_all(kitty::ABORT)?;
            self.log(format_args!("upload interrupted"));
        }
        self.uploads.clear();
        Ok(())
    }

    /// Takes what the loader has prepared for the selected image, grid row, or prefetch.
    fn take_replies(&mut self) {
        while let Some(reply) = self.loader.poll() {
            let serial = reply.serial();
            if self.grid_loading.is_some_and(|(s, _)| s == serial) {
                self.grid_loading = None;
                match reply {
                    Reply::GridRow { row, image, .. } => {
                        let (w, h) = (image.w, image.h);
                        self.queue(
                            w,
                            h,
                            (0, 0, w, h),
                            true,
                            image,
                            UploadTarget::GridRow { row },
                        );
                    }
                    Reply::GridRowBlocks { row, pyramid, .. } => {
                        self.cache_grid_row(row, GridRowHeld::Blocks(pyramid));
                    }
                    _ => {}
                }
                continue;
            }
            if self.loading.as_ref().is_some_and(|l| l.serial == serial) {
                if self.hold_until.is_some() {
                    self.held.push(reply);
                } else {
                    self.take_loaded(reply);
                }
                continue;
            }
            if self
                .prefetching
                .as_ref()
                .is_some_and(|p| p.serial == serial)
            {
                let pf = self.prefetching.take().unwrap();
                match reply {
                    Reply::Image {
                        w,
                        h,
                        region,
                        full_res,
                        image,
                        ..
                    } => {
                        self.ready_prefetch = Some(ReadyPrefetch {
                            purpose: pf.purpose,
                            index: pf.index,
                            modified: pf.modified,
                            w,
                            h,
                            region,
                            full_res,
                            image,
                        });
                    }
                    Reply::Blocks { w, h, pyramid, .. } => {
                        let entry = Entry {
                            index: pf.index,
                            modified: pf.modified,
                            w,
                            h,
                            held: Held::Blocks(pyramid),
                        };
                        let bytes = self.selected_bytes().unwrap_or(0) + entry.bytes();
                        if self.neighbor_fits(entry.index, bytes) {
                            self.cache_prefetched(entry);
                        } else {
                            self.prefetch_done = true;
                        }
                    }
                    Reply::Failed { .. } if pf.purpose == Purpose::Neighbor => {
                        self.prefetch_failed.insert(pf.index);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Takes what the loader has prepared of the selected image.
    fn take_loaded(&mut self, reply: Reply) {
        match reply {
            Reply::Preview { w, h, image, .. } => {
                if self.loading.as_ref().is_some_and(|l| !l.previewed) {
                    self.queue(
                        w,
                        h,
                        (0, 0, w, h),
                        false,
                        image,
                        UploadTarget::Current { preview: true },
                    );
                }
            }
            Reply::Image {
                w,
                h,
                region,
                full_res,
                image,
                ..
            } => self.queue(
                w,
                h,
                region,
                full_res,
                image,
                UploadTarget::Current { preview: false },
            ),
            Reply::Blocks { w, h, pyramid, .. } => self.arrived(w, h, Held::Blocks(pyramid)),
            Reply::Failed { error, .. } => self.failed(error),
            Reply::GridRow { .. } | Reply::GridRowBlocks { .. } => {}
        }
    }

    fn queue(
        &mut self,
        w: u32,
        h: u32,
        region: (u32, u32, u32, u32),
        full_res: bool,
        image: Payload,
        target: UploadTarget,
    ) {
        let id = self.alloc_id();
        self.uploads.push_back(Upload {
            id,
            w,
            h,
            region,
            full_res,
            image,
            target,
            offset: 0,
            started: None,
        });
    }

    /// Sends the next piece of the image being uploaded. Returns whether more
    /// is waiting to go.
    fn send_some(&mut self) -> io::Result<bool> {
        // A row scrolled past before its turn came can wait until it is back.
        while let Some(up) = self.uploads.front()
            && let UploadTarget::GridRow { row } = up.target
            && up.started.is_none()
            && !(self.grid_scroll..self.grid_scroll + self.grid_layout.visible_rows).contains(&row)
        {
            self.uploads.pop_front();
        }
        let Some(mut up) = self.uploads.pop_front() else {
            return Ok(false);
        };
        if up.started.is_none() {
            up.started = Some(Instant::now());
            // The terminal needs the room before the first byte arrives.
            let (w, h) = (up.image.w as u64, up.image.h as u64);
            self.make_room(if up.is_preview() { 0 } else { w * h * 4 });
            self.free_stale_now()?;
            if !up.image.encoded {
                if self.send_file(&up)? {
                    self.sent(up);
                    return Ok(!self.uploads.is_empty());
                }
                up.image.encode();
            }
        }
        let before = up.offset;
        let mut code = Vec::with_capacity(kitty::CHUNK / 3 * 4 + 64);
        up.offset = kitty::direct_chunk(&mut code, up.id, &up.image, up.offset);
        self.tty.write_all(&code)?;
        let total = up.image.data.len();
        if up.offset >= total {
            self.sent(up);
        } else {
            if matches!(up.target, UploadTarget::Current { preview: false })
                && up.offset / PROGRESS_STEP != before / PROGRESS_STEP
            {
                let percent = up.offset * 100 / total;
                self.message = Some(format!("loading full size {percent}%"));
                self.dirty = true;
            }
            self.uploads.push_front(up);
        }
        Ok(!self.uploads.is_empty())
    }

    /// Hands the terminal an image as a temporary file. Returns false if the
    /// file couldn't be written.
    fn send_file(&mut self, up: &Upload) -> io::Result<bool> {
        let path = kitty::temp_path(&self.temp_dir, up.id);
        if let Err(e) = std::fs::write(&path, &*up.image.data) {
            self.log(format_args!("temp file failed, sending directly: {e}"));
            return Ok(false);
        }
        let mut cmd = Vec::new();
        let Payload { format, w, h, .. } = up.image;
        kitty::transmit_file(&mut cmd, up.id, format, w, h, &path);
        self.tty.write_all(&cmd)?;
        self.temp_files.retain(|(_, path, freed)| {
            let read = !path.exists();
            let abandoned = freed.is_some_and(|t| t.elapsed() > TEMP_FILE_GRACE);
            if abandoned && !read {
                let _ = std::fs::remove_file(path);
            }
            !(read || abandoned)
        });
        self.temp_files.push((up.id, path, None));
        Ok(true)
    }

    /// An upload has finished: its image can be shown or cached.
    fn sent(&mut self, up: Upload) {
        let Payload { w, h, format, .. } = up.image;
        let took = up.started.map(|t| t.elapsed()).unwrap_or_default();
        let (id, bytes) = (up.id, up.image.data.len());
        let how = if up.image.encoded {
            "directly"
        } else {
            "as file"
        };
        self.log(format_args!(
            "sent {id} {w}x{h} f={format} {how}, {bytes} bytes in {took:?}"
        ));
        let img = kitty::Image {
            id,
            w,
            h,
            region: up.region,
        };
        let of_current = !matches!(
            up.target,
            UploadTarget::GridRow { .. }
                | UploadTarget::Prefetch {
                    purpose: Purpose::Neighbor,
                    ..
                }
        );
        if of_current && up.region != (0, 0, up.w, up.h) {
            let pixels = w as u64 * h as u64;
            self.part_took = Some((pixels, took));
            self.parts_sent += pixels;
        }
        match up.target {
            UploadTarget::Prefetch {
                purpose,
                index,
                modified,
            } => {
                let entry = Entry {
                    index,
                    modified,
                    w: up.w,
                    h: up.h,
                    held: Held::Kitty {
                        img,
                        complete: true,
                        full_res: up.full_res,
                        overview: None,
                    },
                };
                match purpose {
                    Purpose::Neighbor => self.cache_prefetched(entry),
                    Purpose::Surroundings if index == self.index => {
                        if up.region == (0, 0, up.w, up.h) {
                            self.loader.forget_decoded();
                        }
                        self.roamed = true;
                        self.cut_short = self.cut_short.min(1);
                        self.show(entry);
                    }
                    Purpose::Surroundings => self.discard(entry),
                }
            }
            UploadTarget::GridRow { row } => {
                self.cache_grid_row(row, GridRowHeld::Kitty(img));
            }
            UploadTarget::Current { preview } => {
                self.arrived(
                    up.w,
                    up.h,
                    Held::Kitty {
                        img,
                        complete: !preview,
                        full_res: up.full_res,
                        overview: None,
                    },
                );
            }
        }
    }

    /// Stores a silently prefetched image into the cache without disturbing
    /// what is currently on screen.
    fn cache_prefetched(&mut self, entry: Entry) {
        if entry.index == self.index {
            self.discard(entry);
            return;
        }
        if let Some(pos) = self.cache.iter().position(|e| e.index == entry.index) {
            let old = self.cache.remove(pos);
            self.discard(old);
        }
        self.log(format_args!(
            "prefetched {} (id {:?})",
            self.items[entry.index].path.display(),
            entry.kitty_id()
        ));
        self.cache.push(entry);
        self.make_room(0);
    }

    /// The selected image, or a preview of it, is ready to show.
    fn arrived(&mut self, w: u32, h: u32, held: Held) {
        let (index, modified) = match &self.loading {
            Some(loading) => (loading.index, loading.modified),
            None => (self.index, None),
        };
        let entry = Entry {
            index,
            modified,
            w,
            h,
            held,
        };
        let Some(loading) = &mut self.loading else {
            // Nothing is waiting for it any more, so the terminal needn't keep it.
            return self.discard(entry);
        };
        if entry.complete() {
            let (index, took) = (loading.index, loading.started.elapsed());
            self.loading = None;
            self.message = None;
            self.log(format_args!(
                "loaded {} in {took:?}",
                self.items[index].path.display()
            ));
            // With all of it there, zooming in won't need its pixels again.
            let whole = match entry.held {
                Held::Kitty { img, full_res, .. } => {
                    full_res && img.region == (0, 0, entry.w, entry.h)
                }
                Held::Blocks(_) => true,
            };
            if whole {
                self.loader.forget_decoded();
            }
        } else {
            loading.previewed = true;
            self.message = Some("loading full size…".into());
        }
        self.show(entry);
        // It may have moved out of what was asked for meanwhile.
        self.check_sharpness();
    }

    /// The selected image couldn't be opened.
    fn failed(&mut self, error: String) {
        let Some(loading) = self.loading.take() else {
            return;
        };
        let index = loading.index;
        self.watch_failed = Some((index, loading.modified));
        self.log(format_args!(
            "failed {}: {error}",
            self.items[index].path.display()
        ));
        // A preview may have been on its way when the image itself failed.
        if self.mid_upload() {
            self.out.extend_from_slice(kitty::ABORT);
        }
        self.uploads.clear();
        self.message = None;
        if loading.upgrade {
            // If a watched file was caught mid-write, retry once shortly.
            let fresh = loading
                .modified
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(2));
            if self.watch != WatchMode::Off && fresh && self.reload_retry.is_none() {
                self.reload_retry = Some((index, Instant::now() + WATCH_RETRY_DELAY));
            }
            // Keep the already-shown overview on screen if an upgrade fails.
            self.dirty = true;
            return;
        }
        let old = std::mem::replace(&mut self.picture, Picture::Failed { index, error });
        self.retire(old);
        self.view = View::new(1, 1, self.image_grid());
        self.clear = true;
        self.dirty = true;
    }

    /// Puts an image on screen. The picture it replaces stays in the terminal
    /// for later if it is worth keeping.
    fn show(&mut self, mut entry: Entry) {
        let same_image = matches!(
            &self.picture,
            Picture::Ready(old) if (old.index, old.w, old.h) == (entry.index, entry.w, entry.h)
        );
        if !same_image {
            if self.zoom_locked && matches!(self.picture, Picture::Ready(_)) {
                self.view = View::preserved(entry.w, entry.h, self.image_grid(), &self.view);
            } else {
                self.view = View::new(entry.w, entry.h, self.image_grid());
            }
        }
        let incoming_is_crop = matches!(
            &entry.held,
            Held::Kitty { img, .. } if img.region != (0, 0, entry.w, entry.h)
        );
        let old = std::mem::replace(&mut self.picture, Picture::Empty);
        if same_image && incoming_is_crop {
            // Keep the full-image overview alongside the cropped tile so
            // panning outside the crop falls back without blanking.
            if let Picture::Ready(prev) = old
                && let Held::Kitty {
                    img: prev_img,
                    overview: prev_ov,
                    complete: prev_complete,
                    ..
                } = prev.held
            {
                let kept_ov = prev_ov.or_else(|| {
                    (prev_complete && prev_img.region == (0, 0, prev.w, prev.h)).then_some(prev_img)
                });
                if let Held::Kitty { overview, .. } = &mut entry.held {
                    *overview = kept_ov;
                }
                if let Backend::Kitty { hidden, stale, .. } = &mut self.backend {
                    if let Some(ov) = kept_ov {
                        hidden.push(ov.id);
                    }
                    if kept_ov.map(|o| o.id) != Some(prev_img.id) {
                        stale.push(prev_img.id);
                    }
                }
            }
        } else {
            match old {
                // This is a better or newer version of it.
                Picture::Ready(old) if same_image => self.discard(old),
                old => self.retire(old),
            }
        }
        self.picture = Picture::Ready(entry);
        if let Backend::Kitty { last, .. } = &mut self.backend {
            last.clear();
        }
        self.clear = true;
        self.dirty = true;
    }

    /// Moves a picture that has left the screen into the cache, or frees it
    /// if it was only a preview. Its placement goes with the next frame, so
    /// the screen is never blank in between.
    fn retire(&mut self, old: Picture) {
        let Picture::Ready(mut entry) = old else {
            return;
        };
        if !entry.complete() || self.shown() == Some(entry.index) {
            return self.discard(entry);
        }
        // When caching an image that had a zoomed crop tile active, keep only
        // its full-image overview so the cache stays compact.
        if let Held::Kitty {
            img,
            full_res,
            overview,
            ..
        } = &mut entry.held
            && let Some(ov) = overview.take()
        {
            let crop_id = img.id;
            *img = ov;
            *full_res = false;
            if let Backend::Kitty { stale, .. } = &mut self.backend {
                stale.push(crop_id);
            }
        }
        if let (Backend::Kitty { hidden, .. }, Some(id)) = (&mut self.backend, entry.kitty_id()) {
            hidden.push(id);
        }
        self.cache.push(entry);
        self.make_room(0);
    }

    fn discard(&mut self, entry: Entry) {
        self.prefetch_done = false;
        if let (Backend::Kitty { stale, .. }, Held::Kitty { img, overview, .. }) =
            (&mut self.backend, entry.held)
        {
            stale.push(img.id);
            if let Some(ov) = overview {
                stale.push(ov.id);
            }
        }
    }

    /// Drops the least recently viewed images until `incoming` more bytes fit.
    /// Off-screen grid rows go first, then cached images, and finally a picture
    /// that is only on screen until the selected image arrives.
    fn make_room(&mut self, incoming: u64) {
        loop {
            let (current, passing) = match &self.picture {
                Picture::Ready(entry) => (entry.bytes(), entry.index != self.index),
                _ => (0, false),
            };
            let grid_bytes: u64 = self.grid_rows.iter().map(|r| r.held.bytes()).sum();
            let held: u64 =
                self.cache.iter().map(Entry::bytes).sum::<u64>() + grid_bytes + current + incoming;
            if held <= self.budget && self.cache.len() <= CACHE_IMAGES {
                break;
            }
            if held > self.budget {
                let vis_start = self.grid_scroll;
                let vis_end = vis_start + self.grid_layout.visible_rows;
                if let Some(pos) = self.grid_rows.iter().position(|r| {
                    self.view_mode != ViewMode::Grid || r.row < vis_start || r.row >= vis_end
                }) {
                    let row = self.grid_rows.remove(pos);
                    self.grid_placed.remove(&row.row);
                    if let (Backend::Kitty { stale, .. }, Some(id)) =
                        (&mut self.backend, row.held.kitty_id())
                    {
                        stale.push(id);
                    }
                    continue;
                }
            }
            let entry = if !self.cache.is_empty() {
                // Those likely to be asked for next go last.
                let near = self.neighbors();
                let far = |e: &Entry| !near.contains(&e.index);
                self.cache
                    .remove(self.cache.iter().position(far).unwrap_or(0))
            } else if passing && incoming > 0 {
                let Picture::Ready(entry) = std::mem::replace(&mut self.picture, Picture::Empty)
                else {
                    break;
                };
                self.clear = true;
                self.dirty = true;
                entry
            } else {
                break;
            };
            self.log(format_args!(
                "evicted image {} (id {:?})",
                entry.index,
                entry.kitty_id()
            ));
            self.discard(entry);
        }
    }

    /// Turns a mouse report into screen pixels within the image area.
    fn mouse_px(&self, x: i32, y: i32) -> (f64, f64) {
        let (x, y) = ((x - 1).max(0) as f64, (y - 1).max(0) as f64);
        if self.sgr_pixels {
            (x, y)
        } else {
            ((x + 0.5) * self.cw, (y + 0.5) * self.ch)
        }
    }

    fn mouse(&mut self, m: Mouse) -> io::Result<()> {
        if self.help {
            if matches!(m.kind, MouseKind::Press(_)) {
                self.help = false;
                self.clear = true;
                self.dirty = true;
            }
            return Ok(());
        }
        let (x, y) = self.mouse_px(m.x, m.y);
        if self.view_mode == ViewMode::Grid {
            match m.kind {
                MouseKind::Press(Button::Left) => {
                    if let Some(idx) = self.grid_layout.hit_px(self.grid_scroll, x, y) {
                        self.index = idx;
                        self.exit_grid(true)?;
                    }
                }
                MouseKind::WheelUp => {
                    if self.grid_scroll > 0 {
                        self.grid_scroll -= 1;
                        let cols = self.grid_layout.cols.max(1);
                        let last_vis = ((self.grid_scroll + self.grid_layout.visible_rows) * cols
                            - 1)
                        .min(self.items.len().saturating_sub(1));
                        if self.index > last_vis {
                            self.index = self.index.saturating_sub(cols);
                        }
                        self.clear = true;
                        self.dirty = true;
                    }
                }
                MouseKind::WheelDown => {
                    let max_scroll = self
                        .grid_layout
                        .total_rows
                        .saturating_sub(self.grid_layout.visible_rows);
                    if self.grid_scroll < max_scroll {
                        self.grid_scroll += 1;
                        let cols = self.grid_layout.cols.max(1);
                        let first_vis = self.grid_scroll * cols;
                        if self.index < first_vis {
                            self.index = (self.index + cols).min(self.items.len() - 1);
                        }
                        self.clear = true;
                        self.dirty = true;
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        if !matches!(self.picture, Picture::Ready(_)) {
            return Ok(());
        }
        let before = (self.view.zoom, self.view.ox, self.view.oy);
        let wheel_pan = self.view.grid.width() / 16.0;
        match m.kind {
            MouseKind::Press(b @ (Button::Left | Button::Middle)) => {
                if b == Button::Left {
                    let double = self.last_click.is_some_and(|(t, px, py)| {
                        t.elapsed() < DOUBLE_CLICK
                            && (x - px).abs() <= self.cw * 2.0
                            && (y - py).abs() <= self.ch
                    });
                    if double {
                        self.last_click = None;
                        self.toggle_actual_size(x, y);
                    } else {
                        self.last_click = Some((Instant::now(), x, y));
                    }
                }
                self.drag = Some((x, y));
                self.out.extend_from_slice(b"\x1b]22;grabbing\x1b\\");
            }
            MouseKind::Drag(Button::Left | Button::Middle) => {
                if let Some((px, py)) = self.drag {
                    self.view.pan_by(x - px, y - py);
                }
                self.drag = Some((x, y));
            }
            MouseKind::Release(_) => {
                if self.drag.take().is_some() {
                    self.out.extend_from_slice(b"\x1b]22;default\x1b\\");
                }
            }
            MouseKind::WheelUp if m.shift => self.view.pan_by(wheel_pan, 0.0),
            MouseKind::WheelDown if m.shift => self.view.pan_by(-wheel_pan, 0.0),
            MouseKind::WheelUp => self.view.zoom_at(WHEEL_ZOOM, x, y),
            MouseKind::WheelDown => self.view.zoom_at(1.0 / WHEEL_ZOOM, x, y),
            MouseKind::WheelLeft => self.view.pan_by(wheel_pan, 0.0),
            MouseKind::WheelRight => self.view.pan_by(-wheel_pan, 0.0),
            _ => {}
        }
        if before != (self.view.zoom, self.view.ox, self.view.oy) {
            self.dirty = true;
            self.schedule_zoom_upgrade();
        }
        Ok(())
    }

    /// Double-click: actual size at the pointer, or back to fitting the window.
    fn toggle_actual_size(&mut self, x: f64, y: f64) {
        if (self.view.zoom - 1.0).abs() < 1e-3 {
            let mode = if self.view.fit_zoom() > 1.0 {
                Mode::Fit
            } else {
                Mode::BestFit
            };
            self.view.set_mode(mode);
        } else {
            self.view.zoom_to(1.0, x, y);
        }
    }

    /// Redraws the status bar alone, if it has changed.
    fn flash_status(&mut self) -> io::Result<()> {
        if self.status && self.status_line() != self.last_status {
            let mut out = Vec::new();
            self.draw_status(&mut out);
            self.tty.write_all(&out)?;
        }
        Ok(())
    }

    /// Frees dropped images now, before an upload that needs their room.
    fn free_stale_now(&mut self) -> io::Result<()> {
        let mut out = Vec::new();
        self.free_stale(&mut out);
        self.tty.write_all(&out)
    }

    fn free_stale(&mut self, out: &mut Vec<u8>) {
        if let Backend::Kitty { stale, .. } = &mut self.backend {
            for id in stale.drain(..) {
                kitty::free(out, id);
                if let Some(file) = self.temp_files.iter_mut().find(|(t, ..)| *t == id) {
                    file.2 = Some(Instant::now());
                }
            }
        }
    }

    fn render(&mut self) -> io::Result<()> {
        let mut out = std::mem::take(&mut self.out);
        out.extend_from_slice(b"\x1b[?2026h");
        let clear = std::mem::take(&mut self.clear);
        if clear {
            for row in 1..=self.rows {
                let _ = write!(out, "\x1b[{row};1H\x1b[0m\x1b[2K");
            }
        }
        if self.help {
            self.hide_single_image(&mut out);
            self.hide_grid_rows_now(&mut out);
            self.draw_help(&mut out);
        } else if self.items.is_empty() {
            self.hide_single_image(&mut out);
            self.hide_grid_rows_now(&mut out);
            self.draw_waiting(&mut out);
        } else if self.view_mode == ViewMode::Grid {
            self.hide_single_image(&mut out);
            self.draw_grid(&mut out, clear);
        } else {
            self.hide_grid_rows_now(&mut out);
            self.draw_image(&mut out, clear);
            if let Picture::Failed { index, error } = &self.picture {
                self.draw_error(&mut out, *index, error);
            }
        }
        self.free_stale(&mut out);
        if self.status {
            self.draw_status(&mut out);
        }
        out.extend_from_slice(b"\x1b[?2026l");
        self.tty.write_all(&out)?;
        out.clear();
        self.out = out;
        self.dirty = false;
        Ok(())
    }

    fn hide_single_image(&mut self, out: &mut Vec<u8>) {
        match &mut self.backend {
            Backend::Kitty {
                hidden,
                last,
                last_shown_id,
                ..
            } => {
                if let Some(id) = last_shown_id.take() {
                    hidden.push(id);
                }
                last.clear();
                for id in hidden.drain(..) {
                    kitty::delete_placements(out, id);
                }
            }
            Backend::Blocks { prev, .. } => prev.clear(),
        }
    }

    fn hide_grid_rows_now(&mut self, out: &mut Vec<u8>) {
        if let Backend::Kitty { .. } = &self.backend {
            for (_, (id, _)) in self.grid_placed.drain() {
                kitty::delete_placements(out, id);
            }
        } else {
            self.grid_placed.clear();
        }
    }

    fn draw_grid(&mut self, out: &mut Vec<u8>, clear: bool) {
        let layout = self.grid_layout;
        let vis_start = self.grid_scroll;
        let vis_end = (vis_start + layout.visible_rows).min(layout.total_rows);

        match &mut self.backend {
            Backend::Kitty { hidden, .. } => {
                // Hide any previously placed rows that scrolled off screen.
                let off: Vec<(usize, u32)> = self
                    .grid_placed
                    .iter()
                    .filter(|&(&row, _)| row < vis_start || row >= vis_end)
                    .map(|(&row, &(id, _))| (row, id))
                    .collect();
                for (row, id) in off {
                    self.grid_placed.remove(&row);
                    hidden.push(id);
                }
                for vis_row in 0..layout.visible_rows {
                    let grid_row = vis_start + vis_row;
                    if grid_row >= layout.total_rows {
                        break;
                    }
                    let Some(entry) = self.grid_rows.iter().find(|r| r.row == grid_row) else {
                        continue;
                    };
                    let GridRowHeld::Kitty(img) = entry.held else {
                        continue;
                    };
                    let already = self.grid_placed.get(&grid_row) == Some(&(img.id, vis_row));
                    if !clear && already {
                        continue;
                    }
                    let (col, row) = layout.strip_origin(vis_row);
                    let pl = Placement {
                        col,
                        row,
                        x_off: 0,
                        y_off: 0,
                        cols: layout.strip_cols(),
                        rows: layout.img_rows,
                        src_x: 0.0,
                        src_y: 0.0,
                        src_w: img.w as f64,
                        src_h: img.h as f64,
                    };
                    kitty::place(out, &img, &pl);
                    self.grid_placed.insert(grid_row, (img.id, vis_row));
                }
                let active_ids: HashSet<u32> =
                    self.grid_placed.values().map(|&(id, _)| id).collect();
                for id in hidden.drain(..).filter(|id| !active_ids.contains(id)) {
                    kitty::delete_placements(out, id);
                }
            }
            Backend::Blocks { truecolor, .. } => {
                for vis_row in 0..layout.visible_rows {
                    let grid_row = vis_start + vis_row;
                    if grid_row >= layout.total_rows {
                        break;
                    }
                    let Some(entry) = self.grid_rows.iter().find(|r| r.row == grid_row) else {
                        continue;
                    };
                    let GridRowHeld::Blocks(pyr) = &entry.held else {
                        continue;
                    };
                    let (col_off, row_off) = layout.strip_origin(vis_row);
                    let spec = layout.row_spec();
                    let sub_grid = Grid {
                        cols: layout.strip_cols(),
                        rows: layout.img_rows,
                        cw: self.cw,
                        ch: self.ch,
                    };
                    let mut view = View::new(spec.strip_w, spec.strip_h, sub_grid);
                    view.set_mode(Mode::Fit);
                    let cells = blocks::render(pyr, &view);
                    blocks::encode_rect(out, &cells, sub_grid.cols, col_off, row_off, *truecolor);
                }
            }
        }

        // Draw crisp text labels underneath each tile; pure terminal text so
        // moving selection never needs to re-upload any thumbnail image.
        for vis_row in 0..layout.visible_rows {
            let grid_row = vis_start + vis_row;
            for col in 0..layout.cols {
                let idx = grid_row * layout.cols + col;
                let (term_row, term_col, width) = layout.label_cell(vis_row, col);
                if idx >= self.items.len() {
                    let _ = write!(
                        out,
                        "\x1b[{term_row};{term_col}H\x1b[0m{}",
                        " ".repeat(width as usize)
                    );
                    continue;
                }
                let selected = idx == self.index;
                let marked = self.marks.contains(&self.items[idx].path);
                let label = self.items[idx]
                    .caption
                    .as_deref()
                    .unwrap_or(&self.names[idx]);
                let prefix = match (selected, marked) {
                    (true, true) => "▸★",
                    (true, false) => "▸",
                    (false, true) => " ★",
                    (false, false) => " ",
                };
                let text = format!("{prefix}{} {label}", idx + 1);
                let fitted = fit_cell(&text, width as usize);
                if selected {
                    let _ = write!(out, "\x1b[{term_row};{term_col}H\x1b[0;7m{fitted}\x1b[0m");
                } else {
                    let _ = write!(out, "\x1b[{term_row};{term_col}H\x1b[0m{fitted}");
                }
            }
        }
    }

    fn draw_image(&mut self, out: &mut Vec<u8>, clear: bool) {
        let current = match &self.picture {
            Picture::Ready(entry) if !self.help => Some(&entry.held),
            _ => None,
        };
        let pl = self.view.placement();
        match &mut self.backend {
            Backend::Kitty {
                hidden,
                last,
                last_shown_id,
                ..
            } => {
                let shown = match (current, pl) {
                    (Some(Held::Kitty { img, overview, .. }), Some(pl)) => {
                        if covers_placement(img.region, &pl) {
                            Some(img)
                        } else {
                            overview.as_ref().or(Some(img))
                        }
                    }
                    _ => None,
                };
                if let Some(prev_id) = *last_shown_id
                    && Some(prev_id) != shown.map(|i| i.id)
                {
                    hidden.push(prev_id);
                }
                let mut cmd = Vec::new();
                if let (Some(img), Some(pl)) = (shown, pl) {
                    kitty::place(&mut cmd, img, &pl);
                }
                if cmd.is_empty() {
                    if let (true, Picture::Ready(entry)) =
                        (clear || !last.is_empty(), &self.picture)
                    {
                        hidden.extend(entry.kitty_id());
                    }
                } else if clear || cmd != *last {
                    out.extend_from_slice(&cmd);
                    if let Some(f) = &mut self.log {
                        let _ =
                            writeln!(f, "place {}", String::from_utf8_lossy(&cmd).escape_debug());
                    }
                }
                *last = cmd;
                *last_shown_id = shown.map(|i| i.id);
                // Going back and forth quickly can hide and show an image in one frame.
                for id in hidden
                    .drain(..)
                    .filter(|&id| Some(id) != shown.map(|i| i.id))
                {
                    kitty::delete_placements(out, id);
                }
            }
            Backend::Blocks { truecolor, prev } => {
                if clear || current.is_none() {
                    prev.clear();
                }
                if let Some(Held::Blocks(p)) = current {
                    let cells = blocks::render(p, &self.view);
                    blocks::encode(out, &cells, prev, self.view.grid.cols, *truecolor);
                    *prev = cells;
                }
            }
        }
    }

    fn file_name(&self, index: usize) -> &str {
        self.names
            .get(index)
            .map(String::as_str)
            .unwrap_or_default()
    }

    /// The status bar, which is about the selected image. Its size and zoom
    /// show once it is the one on screen.
    fn status_line(&self) -> String {
        if self.items.is_empty() {
            let mut left = String::from(" waiting…");
            if self.view_mode == ViewMode::Grid {
                left += "   grid";
            }
            match self.watch {
                WatchMode::Follow => left += "   [follow]",
                WatchMode::Watch => left += "   [watch]",
                WatchMode::Off => {}
            }
            if let Some((n, _)) = &self.notice {
                left += "   ";
                left += n;
            }
            return fit_line(&left, "? help ", self.cols as usize);
        }
        let mut left = format!(" {}", self.file_name(self.index));
        if let Some(caption) = self
            .items
            .get(self.index)
            .and_then(|it| it.caption.as_deref())
        {
            left += "  —  ";
            left += caption;
        }
        if self.view_mode == ViewMode::Grid {
            left += &format!("   {}/{}   grid", self.index + 1, self.items.len());
        } else {
            match &self.picture {
                Picture::Ready(e) if e.index == self.index => {
                    left += &format!("   {}×{}   {}", e.w, e.h, zoom_label(self.view.zoom));
                    if self.zoom_locked {
                        left += " [lock]";
                    }
                }
                Picture::Failed { index, .. } if *index == self.index => left += "   can't open",
                _ => {}
            }
            if self.items.len() > 1 {
                left += &format!("   {}/{}", self.index + 1, self.items.len());
            }
        }
        if self.marked > 0 {
            let count = self.marked;
            if self.marks.contains(&self.items[self.index].path) {
                left += &format!("   [★ {count}]");
            } else {
                left += &format!("   ★{count}");
            }
        }
        if self.pick {
            left += "   [pick]";
        }
        match self.watch {
            WatchMode::Follow => left += "   [follow]",
            WatchMode::Watch => left += "   [watch]",
            WatchMode::Off => {}
        }
        if let Some((n, _)) = &self.notice {
            left += "   ";
            left += n;
        } else if let Some(m) = &self.message {
            left += "   ";
            left += m;
        }
        fit_line(&left, "? help ", self.cols as usize)
    }

    fn draw_waiting(&self, out: &mut Vec<u8>) {
        let mut folders = self.watcher.paths();
        let line = match (folders.next(), folders.next()) {
            (Some(only), None) => format!("Waiting for images in {}…", only.display()),
            _ => "Waiting for images…".to_string(),
        };
        self.draw_lines(out, &[line]);
    }

    fn draw_status(&mut self, out: &mut Vec<u8>) {
        let line = self.status_line();
        let _ = write!(out, "\x1b[{};1H\x1b[0;7m{line}\x1b[0m", self.rows);
        self.last_status = line;
    }

    fn draw_lines(&self, out: &mut Vec<u8>, lines: &[String]) {
        let area = self.image_grid();
        let width = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) as u32;
        let top = area.rows.saturating_sub(lines.len() as u32) / 2;
        let left = self.cols.saturating_sub(width) / 2;
        for (i, line) in lines.iter().enumerate() {
            let text: String = line.chars().take(self.cols as usize).collect();
            let _ = write!(out, "\x1b[{};{}H{text}", top + i as u32 + 1, left + 1);
        }
    }

    fn draw_help(&self, out: &mut Vec<u8>) {
        let mut lines = vec!["\x1b[1mqpic\x1b[0m".to_string(), String::new()];
        lines.extend(HELP.iter().map(|(keys, what)| format!("{keys:<18}{what}")));
        lines.extend([
            String::new(),
            "\x1b[2mPress any key to close\x1b[0m".to_string(),
        ]);
        // Escape codes don't take up columns; measure without them.
        let width = HELP
            .iter()
            .map(|(_, w)| 18 + w.chars().count())
            .max()
            .unwrap_or(0) as u32;
        let area = self.image_grid();
        let top = area.rows.saturating_sub(lines.len() as u32) / 2;
        let left = self.cols.saturating_sub(width) / 2;
        for (i, line) in lines.iter().enumerate() {
            let _ = write!(out, "\x1b[{};{}H{line}", top + i as u32 + 1, left + 1);
        }
    }

    fn draw_error(&self, out: &mut Vec<u8>, index: usize, msg: &str) {
        self.draw_lines(
            out,
            &[
                format!("Can't open {}", self.file_name(index)),
                msg.to_string(),
            ],
        );
    }

    fn shutdown(&mut self) {
        let mut out = Vec::new();
        self.loader.abandon();
        self.loader.abandon_prefetch();
        if self.mid_upload() {
            out.extend_from_slice(kitty::ABORT);
        }
        self.uploads.clear();
        if let Picture::Ready(entry) = std::mem::replace(&mut self.picture, Picture::Empty) {
            self.discard(entry);
        }
        for entry in std::mem::take(&mut self.cache) {
            self.discard(entry);
        }
        self.clear_grid_cache();
        self.free_stale(&mut out);
        out.extend_from_slice(term::LEAVE.as_bytes());
        let _ = self.tty.write_all(&out);
        let _ = self.tty.flush();
        for (_, path, _) in self.temp_files.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// How many images at the start of a list stayed put when it was sorted.
fn unmoved(moved: &[usize]) -> usize {
    let mut places = moved.iter().enumerate();
    places
        .position(|(old, &new)| old != new)
        .unwrap_or(moved.len())
}

/// Whether `region` `(x, y, w, h)` covers the entire source rectangle of `pl`.
fn covers_placement(region: (u32, u32, u32, u32), pl: &Placement) -> bool {
    let (rx, ry, rw, rh) = (
        region.0 as f64,
        region.1 as f64,
        region.2 as f64,
        region.3 as f64,
    );
    pl.src_x >= rx - 0.5
        && pl.src_y >= ry - 0.5
        && pl.src_x + pl.src_w <= rx + rw + 0.5
        && pl.src_y + pl.src_h <= ry + rh + 0.5
}

fn area(region: (u32, u32, u32, u32)) -> u64 {
    region.2 as u64 * region.3 as u64
}

/// Whether the window can move by a quarter of its size in every direction
/// without leaving `region`, or as far as the image goes.
fn has_room(region: (u32, u32, u32, u32), pl: &Placement, img_w: u32, img_h: u32) -> bool {
    let room = |start: u32, len: u32, src: f64, src_len: f64, end: u32| {
        let (first, last) = (start as f64, start as f64 + len as f64);
        let step = src_len / 4.0;
        (start == 0 || src - first >= step) && (last >= end as f64 || last - src - src_len >= step)
    };
    room(region.0, region.2, pl.src_x, pl.src_w, img_w)
        && room(region.1, region.3, pl.src_y, pl.src_h, img_h)
}

/// Computes an `(x, y, w, h)` crop around `pl`, `room` times its size, so zooming
/// into an oversized or tall screenshot gets sharp 1:1 pixels while small pans
/// stay within the uploaded tile.
fn crop_region(
    pl: &Placement,
    orig_w: u32,
    orig_h: u32,
    max_side: u32,
    max_pixels: u64,
    room: f64,
) -> (u32, u32, u32, u32) {
    let cx = pl.src_x + pl.src_w / 2.0;
    let cy = pl.src_y + pl.src_h / 2.0;
    // Centering rounds to whole pixels, which mustn't leave an edge out.
    let mut w = ((pl.src_w * room).ceil() + 2.0).clamp(1.0, orig_w as f64);
    let mut h = ((pl.src_h * room).ceil() + 2.0).clamp(1.0, orig_h as f64);
    let limit_side = max_side.max(1) as f64;
    if w > limit_side {
        w = limit_side;
    }
    if h > limit_side {
        h = limit_side;
    }
    let area = w * h;
    if area > max_pixels as f64 && max_pixels > 0 {
        let s = (max_pixels as f64 / area).sqrt();
        w = (w * s)
            .floor()
            .max((pl.src_w.ceil() + 2.0).min(limit_side))
            .max(1.0);
        h = (h * s)
            .floor()
            .max((pl.src_h.ceil() + 2.0).min(limit_side))
            .max(1.0);
    }
    let rw = (w as u32).clamp(1, orig_w.max(1));
    let rh = (h as u32).clamp(1, orig_h.max(1));
    let rx = (cx - rw as f64 / 2.0)
        .round()
        .clamp(0.0, orig_w.saturating_sub(rw) as f64) as u32;
    let ry = (cy - rh as f64 / 2.0)
        .round()
        .clamp(0.0, orig_h.saturating_sub(rh) as f64) as u32;
    (rx, ry, rw, rh)
}

/// How much image memory to assume the terminal allows. Ghostty and Kitty
/// say who they are; anything else gets a size that fits Rex, and qpic shrinks
/// it further if the terminal turns out to allow less.
fn storage_budget() -> u64 {
    let known = terminal_is("ghostty")
        || terminal_is("kitty")
        || std::env::var_os("KITTY_WINDOW_ID").is_some();
    if known {
        KNOWN_STORAGE
    } else {
        DEFAULT_STORAGE
    }
}

/// Whether the terminal says it is `name`, such as "ghostty".
fn terminal_is(name: &str) -> bool {
    let var = |key| std::env::var(key).unwrap_or_default();
    var("TERM_PROGRAM") == name || var("TERM").strip_prefix("xterm-") == Some(name)
}

/// Whether the terminal passes images on to a display that may be on another
/// machine. Rex's server reads a temporary file where qpic runs, then sends
/// its app the pixels uncompressed: 5.8 MB over the network for a 1440×900
/// screenshot that takes 0.3 MB inline.
fn relays_images() -> bool {
    terminal_is("rex")
}

fn zoom_label(zoom: f64) -> String {
    let pct = zoom * 100.0;
    if pct >= 9.95 {
        format!("{pct:.0}%")
    } else {
        format!("{pct:.1}%")
    }
}

/// Puts `right` at the end of a line `width` columns wide, shortening `left` if needed.
fn fit_line(left: &str, right: &str, width: usize) -> String {
    let (lw, rw) = (left.chars().count(), right.chars().count());
    if lw + rw < width {
        return format!("{left}{}{right}", " ".repeat(width - lw - rw));
    }
    let mut s: String = left.chars().take(width.saturating_sub(1)).collect();
    if lw >= width {
        s.push('…');
    }
    let n = s.chars().count();
    s + &" ".repeat(width.saturating_sub(n))
}

/// Fits a single tile label into `width` columns, padding or truncating with `…`.
fn fit_cell(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= width {
        return format!("{text}{}", " ".repeat(width - count));
    }
    let mut s: String = text.chars().take(width.saturating_sub(1)).collect();
    if width > 0 {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_fits_the_width() {
        assert_eq!(fit_line(" a.png", "? help ", 20), " a.png       ? help ");
        assert_eq!(
            fit_line(" a-very-long-name.png", "? help ", 10),
            " a-very-l…"
        );
        assert_eq!(zoom_label(1.0), "100%");
        assert_eq!(zoom_label(0.05), "5.0%");
    }

    #[test]
    fn crop_region_centers_and_covers_placement_within_limits() {
        let pl = Placement {
            col: 0,
            row: 0,
            x_off: 0,
            y_off: 0,
            cols: 120,
            rows: 39,
            src_x: 0.0,
            src_y: 4200.0,
            src_w: 1200.0,
            src_h: 780.0,
        };
        let r = crop_region(&pl, 1200, 10000, 4096, 16_000_000, CROP_ROOM);
        assert!(covers_placement(r, &pl));
        assert_eq!(r.0, 0);
        assert_eq!(r.2, 1200);
        assert!(r.3 <= 4096);
        assert!(r.1 + r.3 <= 10000);
        assert!(has_room(r, &pl, 1200, 10000));

        // Without room, it still covers every last pixel, wherever it is.
        for i in 0..200 {
            let pl = Placement {
                src_x: i as f64 * 1.37,
                src_y: i as f64 * 47.03,
                src_w: 640.0 + i as f64 * 0.51,
                src_h: 333.3 + i as f64 * 0.13,
                ..pl
            };
            let r = crop_region(&pl, 1200, 10000, 4096, 16_000_000, 1.0);
            assert!(covers_placement(r, &pl), "{r:?} for {pl:?}");
            assert!(area(r) < 800 * 400);
            assert!(!has_room(r, &pl, 1200, 10000));
        }
    }
}
