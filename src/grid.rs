//! Contact-sheet thumbnail grid: layout math, hit testing, and row compositing.
//!
//! Each visible grid row is composited into a single strip image whose height
//! leaves a dedicated terminal text row underneath for crisp captions and
//! selection highlighting, so moving the cursor never re-uploads any image.

use std::collections::{HashMap, HashSet};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};

use image::{DynamicImage, Rgb, RgbImage};

use crate::files::{self, Source};
use crate::loader::{GridRowRequest, JOIN_CHECK};
use crate::pixels;
use crate::view::Grid;

/// Canvas background behind tile cards.
const BG: Rgb<u8> = Rgb([18, 19, 22]);
/// Card background behind a fitted thumbnail.
const CARD: Rgb<u8> = Rgb([30, 32, 38]);
/// Subtle 1px card border so dark and white screenshots stand out cleanly.
const BORDER: Rgb<u8> = Rgb([56, 60, 70]);
/// Placeholder card tint for images that failed to decode.
const FAILED: Rgb<u8> = Rgb([72, 32, 36]);

/// Maximum pixel dimensions of one composited row strip so uploads stay tiny.
const MAX_STRIP_W: u32 = 2400;
const MAX_STRIP_H: u32 = 800;
/// How much memory thumbnails may take: more than a hundred large ones.
const TILES_BYTES: usize = 64 << 20;
/// The most images to decode at once.
const MAX_WORKERS: usize = 6;

/// Grid geometry fitted into the image area of the terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub area: Grid,
    pub count: usize,
    pub cols: usize,
    pub visible_rows: usize,
    pub total_rows: usize,
    pub tile_cols: u32,
    pub tile_rows: u32,
    /// Terminal rows occupied by the thumbnail image inside each tile.
    /// The row immediately below is reserved for the text label.
    pub img_rows: u32,
    /// Left and top offsets in cells to center the grid in `area`.
    pub margin_col: u32,
    pub margin_row: u32,
}

/// Everything the background loader needs to composite one grid row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowSpec {
    pub grid_cols: usize,
    pub strip_w: u32,
    pub strip_h: u32,
}

impl Layout {
    pub fn compute(area: Grid, count: usize) -> Layout {
        let max_cols = (area.cols / 14).max(1) as usize;
        let cols = if count <= 1 {
            1
        } else if count <= 4 {
            2.min(max_cols)
        } else if count <= 9 {
            3.min(max_cols)
        } else {
            ((area.cols / 28).clamp(2, 5) as usize)
                .min(max_cols)
                .min(count)
        };
        let total_rows = if count == 0 { 0 } else { count.div_ceil(cols) };
        let tile_cols = (area.cols / cols as u32).max(1);

        // Aim for ~16:10 image area inside each tile, plus 1 row for the label.
        let ideal_img_rows = ((tile_cols as f64 * area.cw * 0.62) / area.ch.max(1.0))
            .round()
            .max(3.0) as u32;
        let ideal_tile_rows = (ideal_img_rows + 1).clamp(5, area.rows.max(2));
        let max_vis_rows = (area.rows / 5).max(1) as usize;
        let fit_rows = (area.rows / ideal_tile_rows).clamp(1, 4) as usize;
        let visible_rows = fit_rows.min(max_vis_rows).min(total_rows.max(1)).max(1);

        let tile_rows = (area.rows / visible_rows as u32).max(2);
        let img_rows = tile_rows.saturating_sub(1).max(1);
        let used_cols = cols as u32 * tile_cols;
        let used_rows = visible_rows as u32 * tile_rows;
        let margin_col = area.cols.saturating_sub(used_cols) / 2;
        let margin_row = area.rows.saturating_sub(used_rows) / 2;

        Layout {
            area,
            count,
            cols,
            visible_rows,
            total_rows,
            tile_cols,
            tile_rows,
            img_rows,
            margin_col,
            margin_row,
        }
    }

    pub fn strip_cols(&self) -> u32 {
        self.cols as u32 * self.tile_cols
    }

    pub fn row_spec(&self) -> RowSpec {
        let scale = if self.area.cw < 14.0 { 2.0 } else { 1.0 };
        let raw_w = (self.strip_cols() as f64 * self.area.cw * scale).round();
        let raw_h = (self.img_rows as f64 * self.area.ch * scale).round();
        let cap = (MAX_STRIP_W as f64 / raw_w.max(1.0))
            .min(MAX_STRIP_H as f64 / raw_h.max(1.0))
            .min(1.0);
        RowSpec {
            grid_cols: self.cols,
            strip_w: (raw_w * cap).round().max(1.0) as u32,
            strip_h: (raw_h * cap).round().max(1.0) as u32,
        }
    }

    /// 0-based `(col, row)` cell origin for visible row `vis_row`'s graphic strip.
    pub fn strip_origin(&self, vis_row: usize) -> (u32, u32) {
        (
            self.margin_col,
            self.margin_row + vis_row as u32 * self.tile_rows,
        )
    }

    /// 1-based `(term_row, term_col, width)` for the label underneath tile
    /// `(vis_row, col)`.
    pub fn label_cell(&self, vis_row: usize, col: usize) -> (u32, u32, u32) {
        let term_row = self.margin_row + vis_row as u32 * self.tile_rows + self.img_rows + 1;
        let term_col = self.margin_col + col as u32 * self.tile_cols + 1;
        (term_row, term_col, self.tile_cols)
    }

    /// Adjusts `scroll_row` minimally so `index` is within the visible window.
    pub fn ensure_visible(&self, index: usize, scroll_row: usize) -> usize {
        if self.count == 0 || self.cols == 0 {
            return 0;
        }
        let row = index / self.cols;
        let max_scroll = self.total_rows.saturating_sub(self.visible_rows);
        let mut s = scroll_row.min(max_scroll);
        if row < s {
            s = row;
        } else if row >= s + self.visible_rows {
            s = row + 1 - self.visible_rows;
        }
        s.min(max_scroll)
    }

    /// Returns the image index under 0-based terminal pixel `(px, py)` inside
    /// the image area, if any.
    pub fn hit_px(&self, scroll_row: usize, px: f64, py: f64) -> Option<usize> {
        let cell_col = (px / self.area.cw.max(1.0)).floor() as i64;
        let cell_row = (py / self.area.ch.max(1.0)).floor() as i64;
        if cell_col < self.margin_col as i64 || cell_row < self.margin_row as i64 {
            return None;
        }
        let rel_col = (cell_col - self.margin_col as i64) as u32;
        let rel_row = (cell_row - self.margin_row as i64) as u32;
        let col = (rel_col / self.tile_cols.max(1)) as usize;
        let vis_row = (rel_row / self.tile_rows.max(1)) as usize;
        if col >= self.cols || vis_row >= self.visible_rows {
            return None;
        }
        let idx = (scroll_row + vis_row) * self.cols + col;
        (idx < self.count).then_some(idx)
    }
}

impl RowSpec {
    fn slot_w(&self) -> u32 {
        (self.strip_w / self.grid_cols.max(1) as u32).max(1)
    }

    /// The padding around a tile's card, and the card's size.
    fn card(&self) -> (u32, u32, u32, u32) {
        let (slot_w, slot_h) = (self.slot_w(), self.strip_h.max(1));
        let pad_x = (slot_w / 24).clamp(2, 10);
        let pad_y = (slot_h / 20).clamp(2, 8);
        let card_w = slot_w.saturating_sub(pad_x * 2).max(1);
        let card_h = slot_h.saturating_sub(pad_y * 2).max(1);
        (pad_x, pad_y, card_w, card_h)
    }

    /// The largest a thumbnail can be inside its card.
    fn thumb(&self) -> (u32, u32) {
        let (_, _, card_w, card_h) = self.card();
        (
            card_w.saturating_sub(4).max(1),
            card_h.saturating_sub(4).max(1),
        )
    }
}

/// Thumbnails by the file they are of and the size they had to fit, so that a
/// row is only ever composited anew, not decoded, when it scrolls back into
/// view, one image joins it, or the order changes.
#[derive(Default)]
pub struct Tiles {
    held: Mutex<TilesHeld>,
    /// Signalled when a thread finishes or gives up on a tile.
    changed: Condvar,
}

/// A thumbnail's file and the size it has to fit in.
type TileKey = (Source, u32, u32);

#[derive(Default)]
struct TilesHeld {
    /// Those being decoded, for others to wait for instead of doing the same.
    busy: HashSet<TileKey>,
    /// Each with the time it was last used, as counted by `clock`.
    tiles: HashMap<TileKey, (u64, Arc<RgbImage>)>,
    clock: u64,
    bytes: usize,
}

impl TilesHeld {
    fn get(&mut self, key: &TileKey) -> Option<Arc<RgbImage>> {
        self.clock += 1;
        let (used, tile) = self.tiles.get_mut(key)?;
        *used = self.clock;
        Some(tile.clone())
    }
}

impl Tiles {
    fn held(&self) -> MutexGuard<'_, TilesHeld> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Frees them all.
    pub fn clear(&self) {
        let mut held = self.held();
        held.tiles.clear();
        held.bytes = 0;
    }

    fn put(&self, key: TileKey, tile: Arc<RgbImage>) {
        let mut held = self.held();
        held.clock += 1;
        let now = held.clock;
        held.bytes += tile.as_raw().len();
        if let Some((_, old)) = held.tiles.insert(key, (now, tile)) {
            held.bytes -= old.as_raw().len();
        }
        while held.bytes > TILES_BYTES {
            let oldest = held.tiles.iter().min_by_key(|(_, (used, _))| *used);
            let Some(key) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            if let Some((_, old)) = held.tiles.remove(&key) {
                held.bytes -= old.as_raw().len();
            }
        }
    }

    /// The thumbnail of `path` that fits `spec`'s tiles, decoded if need be.
    /// `None` if it can't be opened, or isn't wanted any more.
    fn load(
        &self,
        path: &Path,
        spec: RowSpec,
        wanted: &(dyn Fn() -> bool + Sync),
    ) -> Option<Arc<RgbImage>> {
        let (w, h) = spec.thumb();
        let key = (Source::of(path), w, h);
        let mut held = self.held();
        loop {
            if let Some(tile) = held.get(&key) {
                return Some(tile);
            }
            if held.busy.insert(key.clone()) {
                break;
            }
            if !wanted() {
                return None;
            }
            // Another thread is at it.
            held = match self.changed.wait_timeout(held, JOIN_CHECK) {
                Ok((held, _)) => held,
                Err(e) => e.into_inner().0,
            };
        }
        drop(held);

        // A decoder that panics on a strange file costs only its tile.
        let tile = panic::catch_unwind(AssertUnwindSafe(|| {
            let img = files::load(path, wanted).ok()?;
            if !wanted() {
                return None;
            }
            Some(composite_over_card(pixels::resize(&img, w, h)))
        }));
        let tile = tile.ok().flatten().map(Arc::new);
        if let Some(tile) = &tile {
            self.put(key.clone(), tile.clone());
        }
        self.held().busy.remove(&key);
        self.changed.notify_all();
        tile
    }

    /// Has the thumbnails of `paths` decoded.
    pub fn prepare(&self, paths: &[PathBuf], spec: RowSpec, ahead: Ahead) {
        let at = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            // Half the cores: whatever is asked for meanwhile goes first.
            for _ in 0..workers(paths.len()).div_ceil(2) {
                let _ = std::thread::Builder::new()
                    .name(crate::loader::THREAD.into())
                    .spawn_scoped(scope, || {
                        while (ahead.start)()
                            && let Some(path) = paths.get(at.fetch_add(1, Ordering::Relaxed))
                        {
                            self.load(path, spec, ahead.finish);
                        }
                    });
            }
        });
    }
}

/// Until when to go on with thumbnails nobody has asked for yet.
#[derive(Clone, Copy)]
pub struct Ahead<'a> {
    /// Whether to start on another.
    pub start: &'a (dyn Fn() -> bool + Sync),
    /// Whether to finish one that was started.
    pub finish: &'a (dyn Fn() -> bool + Sync),
}

/// How many threads to decode `tiles` images on. Each may hold a large image.
fn workers(tiles: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    tiles.min(cores.clamp(1, MAX_WORKERS))
}

/// Decodes and composites up to `spec.grid_cols` images into one row strip, and
/// hands it to `done` unless `wanted` turned false first. Threads with none of
/// the row's images left to do go `ahead` with those of the next rows.
pub fn compose_row(
    req: &GridRowRequest,
    tiles: &Tiles,
    wanted: &(dyn Fn() -> bool + Sync),
    ahead: Ahead,
    done: impl FnOnce(RgbImage),
) {
    let spec = req.spec;
    let row = &req.paths[..req.paths.len().min(spec.grid_cols)];
    let at = AtomicUsize::new(0);
    let (sender, thumbs) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..workers(row.len() + req.next.len()).max(1) {
            let sender = sender.clone();
            let at = &at;
            let spawned = std::thread::Builder::new()
                .name(crate::loader::THREAD.into())
                .spawn_scoped(scope, move || {
                    while wanted() {
                        let i = at.fetch_add(1, Ordering::Relaxed);
                        if let Some(path) = row.get(i) {
                            let _ = sender.send((i, tiles.load(path, spec, wanted)));
                        } else if let Some(path) = req.next.get(i - row.len())
                            && (ahead.start)()
                        {
                            tiles.load(path, spec, ahead.finish);
                        } else {
                            break;
                        }
                    }
                });
            if spawned.is_err() {
                break;
            }
        }
        drop(sender);

        let mut strip = RgbImage::from_pixel(spec.strip_w, spec.strip_h, BG);
        let (pad_x, pad_y, card_w, card_h) = spec.card();
        for (col, thumb) in thumbs.iter().take(row.len()) {
            let x0 = col as u32 * spec.slot_w() + pad_x;
            let fill = if thumb.is_some() { CARD } else { FAILED };
            fill_rect(&mut strip, x0, pad_y, card_w, card_h, fill, BORDER);
            if let Some(t) = thumb {
                let ox = x0 + (card_w.saturating_sub(t.width())) / 2;
                let oy = pad_y + (card_h.saturating_sub(t.height())) / 2;
                blit(&mut strip, &t, ox, oy);
            }
        }
        if wanted() {
            done(strip);
        }
    });
}

/// Blends an image (including any transparency) onto the tile card color.
fn composite_over_card(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.into_rgb8();
    }
    let rgba = img.into_rgba8();
    let mut out = RgbImage::new(rgba.width(), rgba.height());
    let pixels = out.as_chunks_mut::<3>().0.iter_mut();
    for (dst, src) in pixels.zip(rgba.as_chunks::<4>().0) {
        let a = src[3] as u16;
        for c in 0..3 {
            let sum = src[c] as u16 * a + CARD.0[c] as u16 * (255 - a);
            dst[c] = ((sum + 127) / 255) as u8;
        }
    }
    out
}

fn fill_rect(dst: &mut RgbImage, x0: u32, y0: u32, w: u32, h: u32, fill: Rgb<u8>, border: Rgb<u8>) {
    let (dw, dh) = dst.dimensions();
    let x1 = (x0 + w).min(dw) as usize;
    let y1 = (y0 + h).min(dh);
    let x0 = (x0 as usize).min(x1);
    for y in y0..y1 {
        let row = y as usize * dw as usize;
        match &mut dst.as_chunks_mut::<3>().0[row + x0..row + x1] {
            [left, inner @ .., right] if y != y0 && y + 1 != y1 => {
                inner.fill(fill.0);
                (*left, *right) = (border.0, border.0);
            }
            edge => edge.fill(border.0),
        }
    }
}

fn blit(dst: &mut RgbImage, src: &RgbImage, ox: u32, oy: u32) {
    let (stride, from) = (dst.width() as usize * 3, src.width() as usize * 3);
    let start = (ox as usize * 3).min(stride);
    let len = from.min(stride - start);
    if len == 0 {
        return;
    }
    let rows = dst.chunks_exact_mut(stride).skip(oy as usize);
    for (dst, src) in rows.zip(src.chunks_exact(from)) {
        dst[start..start + len].copy_from_slice(&src[..len]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kitty::Transport;

    const AREA: Grid = Grid {
        cols: 120,
        rows: 39,
        cw: 10.0,
        ch: 20.0,
    };

    #[test]
    fn layout_adapts_columns_and_hit_testing_matches_tiles() {
        let l = Layout::compute(AREA, 12);
        assert_eq!(l.cols, 4);
        assert_eq!(l.total_rows, 3);
        assert!(l.visible_rows >= 2);
        assert!(l.margin_col + l.strip_cols() <= AREA.cols);
        assert!(l.margin_row + l.visible_rows as u32 * l.tile_rows <= AREA.rows);

        // Clicking inside tile (vis_row=0, col=2) hits index 2.
        let (tr, tc, _) = l.label_cell(0, 2);
        let px = (tc as f64 - 0.5) * AREA.cw;
        let py = (tr as f64 - 0.5) * AREA.ch;
        assert_eq!(l.hit_px(0, px, py), Some(2));
        // With scroll_row = 1, the same cell hits row 1, col 2 = index 6.
        assert_eq!(l.hit_px(1, px, py), Some(6));
    }

    #[test]
    fn ensure_visible_scrolls_minimally() {
        let l = Layout::compute(AREA, 30);
        let vis = l.visible_rows;
        assert_eq!(l.ensure_visible(0, 0), 0);
        assert_eq!(l.ensure_visible(vis * l.cols, 0), 1);
        assert_eq!(l.ensure_visible(0, 3), 0);
    }

    #[test]
    fn transparency_blends_into_the_card() {
        let rgba = |px| image::RgbaImage::from_pixel(5, 3, image::Rgba(px));
        for a in 0..=255 {
            let blended = composite_over_card(rgba([200, 7, 255, a]).into());
            assert_eq!(blended.dimensions(), (5, 3));
            for (c, &fg) in [200u32, 7, 255].iter().enumerate() {
                let sum = fg * a as u32 + CARD.0[c] as u32 * (255 - a as u32);
                assert_eq!(blended.get_pixel(4, 2).0[c] as u32, (sum + 127) / 255);
            }
        }
        let gray = image::GrayImage::from_pixel(5, 3, image::Luma([9]));
        assert_eq!(
            *composite_over_card(gray.into()).get_pixel(4, 2),
            Rgb([9; 3])
        );
    }

    #[test]
    fn cards_and_thumbnails_are_cut_off_at_the_edges() {
        let [fill, border, picture] = [1, 2, 3].map(|v| Rgb([v; 3]));
        let src = RgbImage::from_fn(4, 3, |x, y| Rgb([picture.0[0], x as u8, y as u8]));
        for (x0, y0) in [(0, 0), (2, 1), (7, 5), (9, 7), (10, 8), (30, 30)] {
            for (w, h) in [(0, 0), (1, 1), (1, 4), (5, 1), (2, 2), (6, 5)] {
                let mut card = RgbImage::from_pixel(10, 8, BG);
                fill_rect(&mut card, x0, y0, w, h, fill, border);
                let (x1, y1) = ((x0 + w).min(10), (y0 + h).min(8));
                for (x, y, px) in card.enumerate_pixels() {
                    let want = if x < x0 || y < y0 || x >= x1 || y >= y1 {
                        BG
                    } else if x == x0 || y == y0 || x + 1 == x1 || y + 1 == y1 {
                        border
                    } else {
                        fill
                    };
                    assert_eq!(*px, want, "({x}, {y}) of {w}×{h} at ({x0}, {y0})");
                }
            }
            let mut strip = RgbImage::from_pixel(10, 8, BG);
            blit(&mut strip, &src, x0, y0);
            for (x, y, px) in strip.enumerate_pixels() {
                let inside = x >= x0 && y >= y0 && x < x0 + 4 && y < y0 + 3;
                let want = if inside {
                    *src.get_pixel(x - x0, y - y0)
                } else {
                    BG
                };
                assert_eq!(*px, want, "({x}, {y}) at ({x0}, {y0})");
            }
        }
    }

    #[test]
    fn thumbnails_least_recently_used_go_first() {
        let tiles = Tiles::default();
        let key = |n: u32| (Source::of(Path::new("none")), n, n);
        // Each takes a quarter of the room there is.
        let tile = || Arc::new(RgbImage::new(TILES_BYTES as u32 / 4 / 3 / 1024, 1024));
        for n in 0..4 {
            tiles.put(key(n), tile());
        }
        assert!(tiles.held().get(&key(0)).is_some());
        tiles.put(key(4), tile());
        assert!(tiles.held().get(&key(0)).is_some());
        assert!(tiles.held().get(&key(1)).is_none());
        assert!(tiles.held().bytes <= TILES_BYTES);
    }

    #[test]
    fn compose_row_blits_images_and_marks_broken_files() {
        let dir = std::env::temp_dir().join(format!("qpic-grid-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("ok.png");
        RgbImage::from_pixel(40, 30, Rgb([200, 50, 50]))
            .save(&good)
            .unwrap();
        let bad = dir.join("bad.png");
        std::fs::write(&bad, b"not an image").unwrap();

        let l = Layout::compute(AREA, 2);
        let spec = l.row_spec();
        let req = GridRowRequest {
            serial: 1,
            row: 0,
            paths: vec![good.clone(), bad],
            next: Vec::new(),
            spec,
            transport: Transport::Direct,
            png: false,
            blocks: false,
        };
        let tiles = Tiles::default();
        let compose = |wanted: bool| {
            let mut strip = None;
            let ahead = Ahead {
                start: &|| true,
                finish: &|| true,
            };
            compose_row(&req, &tiles, &|| wanted, ahead, |s| strip = Some(s));
            strip
        };
        assert!(compose(false).is_none());
        let strip = compose(true).unwrap();
        assert_eq!(strip.dimensions(), (spec.strip_w, spec.strip_h));
        // Center of slot 0 should be close to red; center of slot 1 is the FAILED tint.
        let slot_w = spec.strip_w / spec.grid_cols as u32;
        let p0 = *strip.get_pixel(slot_w / 2, spec.strip_h / 2);
        let p1 = *strip.get_pixel(slot_w + slot_w / 2, spec.strip_h / 2);
        assert!(p0.0[0] > 150 && p0.0[1] < 100, "unexpected slot 0: {p0:?}");
        assert_eq!(p1, FAILED);

        // The thumbnail is used again, but not for a file that changed since.
        assert_eq!(tiles.held().tiles.len(), 1);
        assert_eq!(compose(true).unwrap(), strip);
        assert_eq!(tiles.held().tiles.len(), 1);
        RgbImage::from_pixel(41, 30, Rgb([50, 200, 50]))
            .save(&good)
            .unwrap();
        let changed = compose(true).unwrap();
        assert!(changed.get_pixel(slot_w / 2, spec.strip_h / 2).0[1] > 150);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
