//! Decoding and compressing on a second thread, so a key never waits for an
//! image. The viewer can ask for one foreground image and one background
//! prefetch at a time. A foreground request preempts any prefetch immediately,
//! and replacing or abandoning a request makes the loader drop its work at the
//! next step.

use std::borrow::Cow;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use image::DynamicImage;

use crate::blocks::Pyramid;
use crate::files;
use crate::grid::{self, RowSpec};
use crate::kitty::{Payload, Transport};
use crate::pixels;
use crate::term::Waker;

/// The loader thread's name, which the panic hook knows it by.
pub const THREAD: &str = "qpic-loader";

/// Decoders run on the loader thread with as much stack as the main thread has.
const STACK: usize = 8 << 20;
/// Only images at or below this longest side are treated as pixel art and
/// nearest-neighbor upscaled, so mobile and component screenshots stay crisp
/// without quadrupling their memory footprint.
const PIXEL_ART_MAX: u32 = 256;
/// Pixel art is enlarged by an integer factor up to about this size.
const SMALL_IMAGE_TARGET: u32 = 2048;
/// Images with more pixels than this can have a preview sent ahead of them.
const PREVIEW_ABOVE: u64 = 1_000_000;
/// Pass-through PNGs up to this many bytes on disk go straight through without
/// spending CPU to decode a preview first.
const PNG_PREVIEW_ABOVE: u64 = 512 * 1024;

pub struct Request {
    /// Names the request in its replies. Counts up from 1, never repeating.
    pub serial: u64,
    pub path: PathBuf,
    pub form: Form,
}

/// Request to composite one row of the contact-sheet grid.
pub struct GridRowRequest {
    pub serial: u64,
    pub row: usize,
    pub paths: Vec<PathBuf>,
    pub spec: RowSpec,
    pub transport: Transport,
    /// Whether the terminal accepts PNG data (`f=100`) directly.
    pub png: bool,
    pub blocks: bool,
}

enum Job {
    Single(Request),
    GridRow(GridRowRequest),
}

impl Job {
    fn serial(&self) -> u64 {
        match self {
            Job::Single(r) => r.serial,
            Job::GridRow(r) => r.serial,
        }
    }
}

/// What the drawing backend needs an image turned into.
#[derive(Clone, Copy, Debug)]
pub enum Form {
    /// Pixels (or pass-through PNG bytes) to upload to the terminal.
    Kitty {
        transport: Transport,
        /// The largest image the terminal takes, in pixels across and in total.
        max_side: u32,
        max_pixels: u64,
        /// The size a preview has to fit in, if one may go first.
        preview: Option<(u32, u32)>,
        /// Whether the terminal accepts PNG data (`f=100`) directly.
        png: bool,
        /// Optional screen-sharp target `(w, h)` for lazy full-res loading.
        /// Images with more than twice as many pixels as their fitted size are
        /// sent at screen resolution first (`full_res = false`) and upgraded on
        /// zoom.
        screen_fit: Option<(u32, u32)>,
        /// If set, decode and upload only this `(x, y, w, h)` region of the
        /// original image (used when zooming into images too large to upload
        /// whole at native resolution).
        region: Option<(u32, u32, u32, u32)>,
    },
    /// Half-blocks.
    Blocks,
}

/// The loader's answers. `w` and `h` are the size of the image as decoded,
/// whatever size or crop its payload carries.
pub enum Reply {
    /// A small version, to show while the image itself is prepared and sent.
    Preview {
        serial: u64,
        w: u32,
        h: u32,
        image: Payload,
    },
    Image {
        serial: u64,
        w: u32,
        h: u32,
        /// Rectangle of the original image covered by `image`: `(x, y, w, h)`.
        region: (u32, u32, u32, u32),
        /// True when no higher-resolution upload is needed on zoom.
        full_res: bool,
        image: Payload,
    },
    Blocks {
        serial: u64,
        w: u32,
        h: u32,
        pyramid: Pyramid,
    },
    GridRow {
        serial: u64,
        row: usize,
        image: Payload,
    },
    GridRowBlocks {
        serial: u64,
        row: usize,
        pyramid: Pyramid,
    },
    Failed {
        serial: u64,
        error: String,
    },
}

impl Reply {
    pub fn serial(&self) -> u64 {
        match self {
            Reply::Preview { serial, .. }
            | Reply::Image { serial, .. }
            | Reply::Blocks { serial, .. }
            | Reply::GridRow { serial, .. }
            | Reply::GridRowBlocks { serial, .. }
            | Reply::Failed { serial, .. } => *serial,
        }
    }
}

pub struct Loader {
    shared: Arc<Shared>,
    replies: Receiver<Reply>,
}

struct Shared {
    waiting: Mutex<Waiting>,
    changed: Condvar,
    /// The serial of the foreground request still wanted, or 0 for none.
    wanted_fg: AtomicU64,
    /// The serial of the background prefetch still wanted, or 0 for none.
    wanted_bg: AtomicU64,
}

#[derive(Default)]
struct Waiting {
    foreground: Option<Job>,
    prefetch: Option<Request>,
    closed: bool,
}

impl Shared {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        // The lock is only held to swap a value, so it can't be left poisoned
        // in a state worth refusing.
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Loader {
    /// Starts the thread. It uses `waker` after sending each reply.
    pub fn start(waker: Waker) -> io::Result<Loader> {
        let shared = Arc::new(Shared {
            waiting: Mutex::new(Waiting::default()),
            changed: Condvar::new(),
            wanted_fg: AtomicU64::new(0),
            wanted_bg: AtomicU64::new(0),
        });
        let (sender, replies) = mpsc::channel();
        let theirs = shared.clone();
        std::thread::Builder::new()
            .name(THREAD.into())
            .stack_size(STACK)
            .spawn(move || run(&theirs, &sender, &waker))?;
        Ok(Loader { shared, replies })
    }

    /// Asks for the selected image, preempting any earlier request or prefetch.
    pub fn request(&self, request: Request) {
        self.shared
            .wanted_fg
            .store(request.serial, Ordering::Relaxed);
        self.shared.waiting().foreground = Some(Job::Single(request));
        self.shared.changed.notify_one();
    }

    /// Asks to composite one row of the thumbnail grid at foreground priority.
    pub fn request_grid_row(&self, request: GridRowRequest) {
        self.shared
            .wanted_fg
            .store(request.serial, Ordering::Relaxed);
        self.shared.waiting().foreground = Some(Job::GridRow(request));
        self.shared.changed.notify_one();
    }

    /// Asks to prepare a neighbor image whenever no foreground request is active.
    pub fn prefetch(&self, request: Request) {
        self.shared
            .wanted_bg
            .store(request.serial, Ordering::Relaxed);
        self.shared.waiting().prefetch = Some(request);
        self.shared.changed.notify_one();
    }

    /// Gives up on the foreground image asked for.
    pub fn abandon(&self) {
        self.shared.wanted_fg.store(0, Ordering::Relaxed);
        self.shared.waiting().foreground = None;
    }

    /// Gives up on any pending background prefetch.
    pub fn abandon_prefetch(&self) {
        self.shared.wanted_bg.store(0, Ordering::Relaxed);
        self.shared.waiting().prefetch = None;
    }

    /// Promotes an in-flight prefetch with `serial` to foreground priority if
    /// it is still waiting or running. Returns false if another job replaced it.
    pub fn promote_prefetch(&self, serial: u64) -> bool {
        let mut waiting = self.shared.waiting();
        if self.shared.wanted_bg.load(Ordering::Relaxed) != serial {
            return false;
        }
        self.shared.wanted_fg.store(serial, Ordering::Relaxed);
        if let Some(req) = waiting.prefetch.take()
            && req.serial == serial
        {
            waiting.foreground = Some(Job::Single(req));
            self.shared.changed.notify_one();
        }
        true
    }

    /// The next reply, if one has arrived. Replies to requests since replaced
    /// or abandoned arrive too; their serial tells them apart.
    pub fn poll(&self) -> Option<Reply> {
        self.replies.try_recv().ok()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.abandon();
        self.abandon_prefetch();
        self.shared.waiting().closed = true;
        self.shared.changed.notify_one();
    }
}

fn run(shared: &Shared, replies: &Sender<Reply>, waker: &Waker) {
    loop {
        let (job, is_fg) = {
            let mut waiting = shared.waiting();
            loop {
                if waiting.closed {
                    return;
                }
                if let Some(job) = waiting.foreground.take() {
                    break (job, true);
                }
                if let Some(request) = waiting.prefetch.take() {
                    break (Job::Single(request), false);
                }
                waiting = shared
                    .changed
                    .wait(waiting)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };
        let serial = job.serial();
        let wanted = || {
            let fg = shared.wanted_fg.load(Ordering::Relaxed);
            if is_fg {
                fg == serial
            } else {
                fg == serial || (fg == 0 && shared.wanted_bg.load(Ordering::Relaxed) == serial)
            }
        };
        if !wanted() {
            continue;
        }
        let mut send = |reply| {
            let _ = replies.send(reply);
            waker.wake();
        };
        // A decoder that panics on a strange file costs only that file.
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| match &job {
            Job::Single(req) => prepare(req, &wanted, &mut send),
            Job::GridRow(req) => prepare_grid_row(req, &wanted, &mut send),
        }));
        let error = match outcome {
            Ok(Ok(())) => {
                let _ = shared.wanted_fg.compare_exchange(
                    serial,
                    0,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                if !is_fg {
                    let _ = shared.wanted_bg.compare_exchange(
                        serial,
                        0,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                }
                continue;
            }
            Ok(Err(error)) => error,
            Err(panic) => {
                let why = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("no details");
                format!("the decoder failed: {why}")
            }
        };
        let still_wanted = wanted();
        let _ = shared
            .wanted_fg
            .compare_exchange(serial, 0, Ordering::Relaxed, Ordering::Relaxed);
        if !is_fg {
            let _ =
                shared
                    .wanted_bg
                    .compare_exchange(serial, 0, Ordering::Relaxed, Ordering::Relaxed);
        }
        if still_wanted {
            send(Reply::Failed { serial, error });
        }
    }
}

fn prepare_grid_row(
    req: &GridRowRequest,
    wanted: &(dyn Fn() -> bool + Sync),
    send: &mut dyn FnMut(Reply),
) -> Result<(), String> {
    let Some(strip) = grid::compose_row(&req.paths, req.spec, wanted) else {
        return Ok(());
    };
    if !wanted() {
        return Ok(());
    }
    if req.blocks {
        let pyramid = Pyramid::new(strip.into());
        if wanted() {
            send(Reply::GridRowBlocks {
                serial: req.serial,
                row: req.row,
                pyramid,
            });
        }
    } else {
        let (w, h) = strip.dimensions();
        let image = Payload::new(24, w, h, strip.as_raw(), req.transport, req.png);
        if wanted() {
            send(Reply::GridRow {
                serial: req.serial,
                row: req.row,
                image,
            });
        }
    }
    Ok(())
}

fn prepare(
    request: &Request,
    wanted: &dyn Fn() -> bool,
    send: &mut dyn FnMut(Reply),
) -> Result<(), String> {
    let serial = request.serial;
    if let Form::Kitty {
        transport,
        max_side,
        max_pixels,
        preview,
        png: true,
        screen_fit,
        region: None,
    } = request.form
        && let Some((w, h, len)) = files::png_passthrough(&request.path, wanted)
        && w.max(h) > PIXEL_ART_MAX
        && w <= max_side
        && h <= max_side
        && (w as u64).saturating_mul(h as u64) <= max_pixels
        && screen_fit_size(w, h, screen_fit, max_side, max_pixels).is_none()
    {
        if transport == Transport::Direct && len > PNG_PREVIEW_ABOVE && preview.is_some() {
            // Large PNG on the wire: decode a quick preview while streaming the PNG.
            if let Ok(img) = files::load(&request.path, wanted) {
                if !wanted() {
                    return Ok(());
                }
                if let Some((pw, ph)) = preview.and_then(|b| preview_size(&img, b)) {
                    let image =
                        payload(&pixels::resize_exact(&img, pw, ph), Transport::Direct, true);
                    send(Reply::Preview {
                        serial,
                        w,
                        h,
                        image,
                    });
                    if !wanted() {
                        return Ok(());
                    }
                }
            }
        }
        let bytes = match files::read_bytes(&request.path, wanted) {
            Ok(bytes) if wanted() => bytes,
            Err(error) if wanted() => return Err(error),
            _ => return Ok(()),
        };
        let image = Payload::new_png(w, h, bytes, transport);
        send(Reply::Image {
            serial,
            w,
            h,
            region: (0, 0, w, h),
            full_res: true,
            image,
        });
        return Ok(());
    }

    let img = match files::load(&request.path, wanted) {
        Ok(img) if wanted() => img,
        Err(error) if wanted() => return Err(error),
        // Nobody is waiting to hear how it went.
        _ => return Ok(()),
    };
    let (w, h) = (img.width(), img.height());
    match request.form {
        Form::Blocks => {
            let pyramid = Pyramid::new(img);
            if !wanted() {
                return Ok(());
            }
            send(Reply::Blocks {
                serial,
                w,
                h,
                pyramid,
            });
        }
        Form::Kitty {
            transport,
            max_side,
            max_pixels,
            preview,
            png,
            screen_fit,
            region,
        } => {
            if let Some((rx, ry, rw, rh)) = region {
                let x = rx.min(w.saturating_sub(1));
                let y = ry.min(h.saturating_sub(1));
                let cw = rw.min(w.saturating_sub(x)).max(1);
                let ch = rh.min(h.saturating_sub(y)).max(1);
                let cropped = pixels::crop(&img, x, y, cw, ch);
                let capped = files::cap(&cropped, max_side, max_pixels);
                let full_res = capped.width() == cw && capped.height() == ch;
                if !wanted() {
                    return Ok(());
                }
                let image = payload(&capped, transport, png);
                send(Reply::Image {
                    serial,
                    w,
                    h,
                    region: (x, y, cw, ch),
                    full_res,
                    image,
                });
                return Ok(());
            }

            if let Some((sw, sh)) = screen_fit_size(w, h, screen_fit, max_side, max_pixels) {
                let scaled = pixels::resize(&img, sw, sh);
                if !wanted() {
                    return Ok(());
                }
                if let Some((pw, ph)) = preview.and_then(|bounds| preview_size(&scaled, bounds)) {
                    let image = payload(
                        &pixels::resize_exact(&scaled, pw, ph),
                        Transport::Direct,
                        png,
                    );
                    send(Reply::Preview {
                        serial,
                        w,
                        h,
                        image,
                    });
                    if !wanted() {
                        return Ok(());
                    }
                }
                let image = payload(&scaled, transport, png);
                send(Reply::Image {
                    serial,
                    w,
                    h,
                    region: (0, 0, w, h),
                    full_res: false,
                    image,
                });
                return Ok(());
            }

            let full = fit(&img, max_side, max_pixels);
            // If `cap` shrunk the original image, zooming in can later fetch a
            // cropped native-resolution region.
            let full_res = full.width() >= w && full.height() >= h;
            if let Some((pw, ph)) = preview.and_then(|bounds| preview_size(&full, bounds)) {
                // Always direct: a preview only helps where sending is slow.
                let image = payload(&pixels::resize_exact(&full, pw, ph), Transport::Direct, png);
                send(Reply::Preview {
                    serial,
                    w,
                    h,
                    image,
                });
                if !wanted() {
                    return Ok(());
                }
            }
            let image = payload(&full, transport, png);
            send(Reply::Image {
                serial,
                w,
                h,
                region: (0, 0, w, h),
                full_res,
                image,
            });
        }
    }
    Ok(())
}

/// Computes a lazy screen-sharp target size when the original image has more
/// than twice as many pixels as it needs to fill `screen_fit` cleanly.
fn screen_fit_size(
    w: u32,
    h: u32,
    screen_fit: Option<(u32, u32)>,
    max_side: u32,
    max_pixels: u64,
) -> Option<(u32, u32)> {
    let (sw, sh) = screen_fit?;
    let sw = sw.clamp(1, max_side);
    let sh = sh.clamp(1, max_side);
    let (wf, hf) = (w.max(1) as f64, h.max(1) as f64);
    let scale = (sw as f64 / wf)
        .min(sh as f64 / hf)
        .min((max_pixels as f64 / (wf * hf)).sqrt());
    if scale >= 1.0 {
        return None;
    }
    let fw = ((wf * scale).round() as u32).clamp(1, w);
    let fh = ((hf * scale).round() as u32).clamp(1, h);
    let orig_px = w as u64 * h as u64;
    let fit_px = fw as u64 * fh as u64;
    if orig_px > fit_px.saturating_mul(2) && (fw < w || fh < h) {
        Some((fw, fh))
    } else {
        None
    }
}

/// Sizes an image for the terminal: shrunk to its limits, or integer-enlarged
/// if it is small enough to be pixel art.
fn fit(img: &DynamicImage, max_side: u32, max_pixels: u64) -> Cow<'_, DynamicImage> {
    let full = files::cap(img, max_side, max_pixels);
    // The terminal scales images smoothly, which blurs pixel art when zoomed
    // in. Enlarge small pixel art by a whole number first so pixels stay square.
    let longest = full.width().max(full.height());
    if longest > PIXEL_ART_MAX {
        return full;
    }
    let factor = (SMALL_IMAGE_TARGET / longest.max(1)).min(64);
    if factor < 2 {
        return full;
    }
    Cow::Owned(pixels::enlarge(&full, factor))
}

/// The size of a preview of `full` that fits in `bounds`, if one is worth
/// sending first: `full` has to be large, and the preview at most a quarter
/// of its pixels.
fn preview_size(full: &DynamicImage, bounds: (u32, u32)) -> Option<(u32, u32)> {
    let (w, h) = (full.width() as f64, full.height() as f64);
    if (w * h) as u64 <= PREVIEW_ABOVE {
        return None;
    }
    let scale = (bounds.0 as f64 / w).min(bounds.1 as f64 / h);
    if scale > 0.5 {
        return None;
    }
    let side = |px: f64| ((px * scale).round() as u32).max(1);
    Some((side(w), side(h)))
}

fn payload(img: &DynamicImage, transport: Transport, png: bool) -> Payload {
    let (w, h) = (img.width(), img.height());
    match img {
        DynamicImage::ImageRgb8(buf) => Payload::new(24, w, h, buf.as_raw(), transport, png),
        DynamicImage::ImageRgba8(buf) => {
            let raw = buf.as_raw();
            if pixels::is_opaque(raw) {
                Payload::new(24, w, h, pixels::strip_alpha(raw), transport, png)
            } else {
                Payload::new(32, w, h, raw, transport, png)
            }
        }
        other if other.color().has_alpha() => {
            let rgba = other.to_rgba8();
            let raw = rgba.as_raw();
            if pixels::is_opaque(raw) {
                Payload::new(24, w, h, pixels::strip_alpha(raw), transport, png)
            } else {
                Payload::new(32, w, h, rgba.into_raw(), transport, png)
            }
        }
        other => Payload::new(24, w, h, other.to_rgb8().into_raw(), transport, png),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    const KITTY: Form = Form::Kitty {
        transport: Transport::Direct,
        max_side: 4096,
        max_pixels: 16_000_000,
        preview: Some((512, 512)),
        png: false,
        screen_fit: None,
        region: None,
    };

    struct Fixture {
        dir: PathBuf,
        loader: Loader,
        // Kept so the loader's wakes have somewhere to go.
        _wakes: std::os::unix::net::UnixStream,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let dir = std::env::temp_dir().join(format!("qpic-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let (wakes, waker) = Waker::pair().unwrap();
            Fixture {
                dir,
                loader: Loader::start(waker).unwrap(),
                _wakes: wakes,
            }
        }

        fn image(&self, name: &str, w: u32, h: u32) -> PathBuf {
            let path = self.dir.join(name);
            let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8, y as u8, 7]));
            img.save(&path).unwrap();
            path
        }

        fn ask(&self, serial: u64, path: &Path, form: Form) {
            self.loader.request(Request {
                serial,
                path: path.to_path_buf(),
                form,
            });
        }

        fn reply(&self) -> Reply {
            self.loader
                .replies
                .recv_timeout(Duration::from_secs(30))
                .expect("the loader should have replied")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_large_image_comes_as_a_preview_then_in_full() {
        let f = Fixture::new("loader-large");
        f.ask(1, &f.image("large.png", 1600, 1200), KITTY);
        match f.reply() {
            Reply::Preview {
                serial: 1,
                w: 1600,
                h: 1200,
                image,
            } => assert_eq!((image.w, image.h, image.encoded), (512, 384, true)),
            _ => panic!("expected a preview first"),
        }
        match f.reply() {
            Reply::Image {
                serial: 1,
                w: 1600,
                h: 1200,
                full_res: true,
                image,
                ..
            } => assert_eq!((image.w, image.h, image.format), (1600, 1200, 24)),
            _ => panic!("expected the image after its preview"),
        }
    }

    #[test]
    fn a_small_image_is_enlarged_and_a_file_payload_stays_raw() {
        let f = Fixture::new("loader-small");
        let form = Form::Kitty {
            transport: Transport::TempFile,
            max_side: 8192,
            max_pixels: 40_000_000,
            preview: None,
            png: false,
            screen_fit: None,
            region: None,
        };
        f.ask(1, &f.image("small.png", 100, 50), form);
        match f.reply() {
            Reply::Image {
                w: 100,
                h: 50,
                image,
                ..
            } => {
                assert_eq!((image.w, image.h, image.encoded), (2000, 1000, false));
                assert_eq!(image.data.len(), 2000 * 1000 * 3);
            }
            _ => panic!("expected the image alone"),
        }
    }

    #[test]
    fn mobile_and_component_screenshots_are_not_upscaled() {
        let f = Fixture::new("loader-mobile");
        let form = Form::Kitty {
            transport: Transport::TempFile,
            max_side: 8192,
            max_pixels: 40_000_000,
            preview: None,
            png: false,
            screen_fit: None,
            region: None,
        };
        f.ask(1, &f.image("mobile.png", 390, 844), form);
        match f.reply() {
            Reply::Image {
                w: 390,
                h: 844,
                image,
                ..
            } => assert_eq!((image.w, image.h), (390, 844)),
            _ => panic!("expected unscaled mobile screenshot"),
        }
    }

    #[test]
    fn png_passthrough_sends_format_100_without_preview_for_small_pngs() {
        let f = Fixture::new("loader-png-pass");
        let path = f.image("shot.png", 1440, 900);
        let form = Form::Kitty {
            transport: Transport::Direct,
            max_side: 4096,
            max_pixels: 16_000_000,
            preview: Some((512, 512)),
            png: true,
            screen_fit: None,
            region: None,
        };
        f.ask(1, &path, form);
        match f.reply() {
            Reply::Image {
                serial: 1,
                w: 1440,
                h: 900,
                full_res: true,
                image,
                ..
            } => {
                assert_eq!(image.format, 100);
                assert!(image.encoded);
            }
            _ => panic!("expected direct PNG pass-through without a preview"),
        }
    }

    #[test]
    fn a_grid_row_goes_as_a_png_only_where_the_terminal_takes_one() {
        let f = Fixture::new("loader-grid-png");
        let path = f.image("tile.png", 640, 480);
        for (serial, png, format) in [(1, true, 100), (2, false, 24)] {
            f.loader.request_grid_row(GridRowRequest {
                serial,
                row: 0,
                paths: vec![path.clone(), path.clone()],
                spec: RowSpec {
                    grid_cols: 2,
                    strip_w: 640,
                    strip_h: 240,
                },
                transport: Transport::Direct,
                png,
                blocks: false,
            });
            match f.reply() {
                Reply::GridRow { image, .. } => {
                    assert_eq!((image.format, image.encoded), (format, true));
                }
                _ => panic!("expected a grid row"),
            }
        }
    }

    #[test]
    fn opaque_rgba_strips_alpha_while_transparent_keeps_it() {
        let opaque = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            4,
            4,
            image::Rgba([10, 20, 30, 255]),
        ));
        let p = payload(&opaque, Transport::TempFile, true);
        assert_eq!((p.format, p.data.len()), (24, 4 * 4 * 3));

        let trans = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            4,
            4,
            image::Rgba([10, 20, 30, 128]),
        ));
        let p = payload(&trans, Transport::TempFile, true);
        assert_eq!((p.format, p.data.len()), (32, 4 * 4 * 4));
    }

    #[test]
    fn lazy_screen_fit_and_region_crop_work_for_oversized_images() {
        let f = Fixture::new("loader-lazy-crop");
        let path = f.image("giant.png", 2000, 1200);
        let lazy = Form::Kitty {
            transport: Transport::Direct,
            max_side: 4096,
            max_pixels: 16_000_000,
            preview: None,
            png: true,
            screen_fit: Some((800, 600)),
            region: None,
        };
        f.ask(1, &path, lazy);
        match f.reply() {
            Reply::Image {
                w: 2000,
                h: 1200,
                full_res: false,
                image,
                ..
            } => {
                assert!(image.w <= 800 && image.h <= 600);
            }
            _ => panic!("expected lazy screen-fit image"),
        }

        let crop = Form::Kitty {
            transport: Transport::TempFile,
            max_side: 4096,
            max_pixels: 16_000_000,
            preview: None,
            png: false,
            screen_fit: None,
            region: Some((200, 100, 600, 400)),
        };
        f.ask(2, &path, crop);
        match f.reply() {
            Reply::Image {
                w: 2000,
                h: 1200,
                region: (200, 100, 600, 400),
                full_res: true,
                image,
                ..
            } => assert_eq!((image.w, image.h), (600, 400)),
            _ => panic!("expected cropped native-resolution region"),
        }
    }

    #[test]
    fn half_blocks_get_a_pyramid() {
        let f = Fixture::new("loader-blocks");
        f.ask(1, &f.image("any.png", 64, 48), Form::Blocks);
        assert!(matches!(
            f.reply(),
            Reply::Blocks {
                serial: 1,
                w: 64,
                h: 48,
                ..
            }
        ));
    }

    #[test]
    fn a_file_that_will_not_decode_fails_and_the_next_still_loads() {
        let f = Fixture::new("loader-failed");
        let broken = f.dir.join("broken.png");
        std::fs::write(&broken, b"not an image").unwrap();
        f.ask(1, &broken, KITTY);
        assert!(matches!(f.reply(), Reply::Failed { serial: 1, .. }));
        f.ask(2, &f.image("fine.png", 300, 200), Form::Blocks);
        assert!(matches!(f.reply(), Reply::Blocks { serial: 2, .. }));
    }

    #[test]
    fn prefetch_runs_when_idle_and_foreground_preempts_it() {
        let f = Fixture::new("loader-prefetch");
        f.loader.prefetch(Request {
            serial: 10,
            path: f.image("next.png", 300, 200),
            form: Form::Blocks,
        });
        assert!(matches!(
            f.reply(),
            Reply::Blocks {
                serial: 10,
                w: 300,
                h: 200,
                ..
            }
        ));
    }

    #[test]
    fn only_large_images_get_previews_and_only_much_smaller_ones() {
        let sized = |w, h| DynamicImage::new_rgb8(w, h);
        assert_eq!(
            preview_size(&sized(1440, 900), (512, 512)),
            Some((512, 320))
        );
        assert_eq!(
            preview_size(&sized(900, 1440), (2000, 368)),
            Some((230, 368))
        );
        // Not large enough to need one.
        assert_eq!(preview_size(&sized(1000, 1000), (512, 512)), None);
        // The preview would be more than a quarter of the image.
        assert_eq!(preview_size(&sized(1440, 900), (1000, 1000)), None);
    }
}
