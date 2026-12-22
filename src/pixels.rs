//! The loops that run over every pixel of an image, written so the compiler
//! turns them into vector code and split across threads when there is enough
//! to do. They work on 8-bit images, which is all a terminal takes.

use std::ops::{AddAssign, Mul, Sub};
use std::sync::{Mutex, OnceLock};

use image::metadata::Orientation;
use image::{DynamicImage, ImageBuffer, Pixel};

/// Past this many threads they wait for memory more than they get done.
const MAX_THREADS: usize = 8;
/// Every thread should have about this many bytes to go through, or starting
/// it takes longer than it saves.
const BYTES_PER_THREAD: usize = 1 << 20;
/// How many rows a transpose writes at once. Few enough that they all stay in
/// the cache, even when they lie a power of two apart.
const STRIP: usize = 16;

type Buffer<P> = ImageBuffer<P, Vec<u8>>;

/// Runs `$body` with `$buf` as the buffer of an 8-bit image and `$n` as its
/// number of channels, or `$other` for an image of any other kind.
macro_rules! with_channels {
    ($img:expr, |$buf:ident, $n:ident| $body:expr, $other:expr) => {
        match $img {
            DynamicImage::ImageLuma8($buf) => {
                const $n: usize = 1;
                $body
            }
            DynamicImage::ImageLumaA8($buf) => {
                const $n: usize = 2;
                $body
            }
            DynamicImage::ImageRgb8($buf) => {
                const $n: usize = 3;
                $body
            }
            DynamicImage::ImageRgba8($buf) => {
                const $n: usize = 4;
                $body
            }
            _ => $other,
        }
    };
}

/// Fits an image into `w` × `h`, keeping its shape.
pub fn resize(img: &DynamicImage, w: u32, h: u32) -> DynamicImage {
    let (iw, ih) = (img.width() as f64, img.height() as f64);
    let ratio = (w as f64 / iw).min(h as f64 / ih);
    let side = |px: f64| ((px * ratio).round() as u32).max(1);
    resize_exact(img, side(iw), side(ih))
}

/// Resizes an image to `w` × `h`. When it shrinks, each pixel becomes the
/// average of the area it covers.
pub fn resize_exact(img: &DynamicImage, w: u32, h: u32) -> DynamicImage {
    if w == 0 || h == 0 || w > img.width() || h > img.height() {
        return img.thumbnail_exact(w, h);
    }
    with_channels!(
        img,
        |buf, N| {
            let data = shrink::<N>(buf.as_raw(), buf.dimensions(), (w, h));
            same_kind(buf, w, h, data).into()
        },
        resize_exact(&to_8_bit(img), w, h)
    )
}

/// Enlarges an image by a whole number, keeping its pixels square.
pub fn enlarge(img: &DynamicImage, factor: u32) -> DynamicImage {
    let (w, h) = (img.width() * factor, img.height() * factor);
    with_channels!(
        img,
        |buf, N| {
            let factor = factor as usize;
            let (from, to) = (buf.width() as usize * N, w as usize * N);
            let mut out = vec![0; to * h as usize];
            let threads = threads_for(out.len());
            in_bands(&mut out, to * factor, threads, |first, band| {
                let rows = buf.as_raw()[first * from..].chunks_exact(from);
                for (row, out) in rows.zip(band.chunks_exact_mut(to * factor)) {
                    let (top, rest) = out.split_at_mut(to);
                    let pixels = row.as_chunks::<N>().0;
                    for (px, out) in pixels.iter().zip(top.chunks_exact_mut(N * factor)) {
                        out.as_chunks_mut::<N>().0.fill(*px);
                    }
                    for copy in rest.chunks_exact_mut(to) {
                        copy.copy_from_slice(top);
                    }
                }
            });
            same_kind(buf, w, h, out).into()
        },
        enlarge(&to_8_bit(img), factor)
    )
}

/// Cuts out the `w` × `h` pixels at `(x, y)`, which must lie within the image.
pub fn crop(img: &DynamicImage, x: u32, y: u32, w: u32, h: u32) -> DynamicImage {
    with_channels!(
        img,
        |buf, N| {
            let (from, to) = (buf.width() as usize * N, w as usize * N);
            let mut out = vec![0; to * h as usize];
            let threads = threads_for(out.len());
            in_bands(&mut out, to, threads, |first, band| {
                let start = (y as usize + first) * from + x as usize * N;
                let rows = buf.as_raw()[start..].chunks(from);
                for (row, out) in rows.zip(band.chunks_exact_mut(to)) {
                    out.copy_from_slice(&row[..to]);
                }
            });
            same_kind(buf, w, h, out).into()
        },
        img.crop_imm(x, y, w, h)
    )
}

/// Halves an image, rounding its sides up. Each pixel is the average of the
/// four under it, where the edges of an odd side count twice.
pub fn half(img: &DynamicImage) -> DynamicImage {
    with_channels!(
        img,
        |buf, N| {
            let (w, h) = (buf.width().div_ceil(2), buf.height().div_ceil(2));
            let data = half_raw::<N>(buf.as_raw(), buf.width() as usize, h as usize);
            same_kind(buf, w, h, data).into()
        },
        half(&to_8_bit(img))
    )
}

/// Turns an image upright.
pub fn orient(mut img: DynamicImage, orientation: Orientation) -> DynamicImage {
    use Orientation::*;
    // Which way each side of the result runs along the original.
    let (flip_x, flip_y) = match orientation {
        Rotate90 => (false, true),
        Rotate270 => (true, false),
        Rotate90FlipH => (false, false),
        Rotate270FlipH => (true, true),
        _ => {
            img.apply_orientation(orientation);
            return img;
        }
    };
    with_channels!(
        &img,
        |buf, N| {
            let (w, h) = buf.dimensions();
            let data = transpose::<N>(buf.as_raw(), w as usize, h as usize, flip_x, flip_y);
            same_kind(buf, h, w, data).into()
        },
        {
            img.apply_orientation(orientation);
            img
        }
    )
}

/// Whether nothing shows through any of these RGBA pixels.
pub fn is_opaque(rgba: &[u8]) -> bool {
    // Looking at whole pixels, and only stopping between blocks of them, is
    // what lets this use vector registers.
    rgba.as_chunks::<4>().0.chunks(1024).all(|block| {
        let all = block
            .iter()
            .fold(u32::MAX, |all, px| all & u32::from_ne_bytes(*px));
        all.to_ne_bytes()[3] == 255
    })
}

/// Turns RGBA pixels into RGB ones.
pub fn strip_alpha(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = vec![0; rgba.len() / 4 * 3];
    // Four pixels at a time take fewer, larger writes.
    in_bands(&mut rgb, 12, threads_for(rgba.len()), |first, band| {
        let (to, to_rest) = band.as_chunks_mut::<12>();
        let (from, from_rest) = rgba[first * 16..].as_chunks::<16>();
        for (to, p) in to.iter_mut().zip(from) {
            *to = [
                p[0], p[1], p[2], p[4], p[5], p[6], p[8], p[9], p[10], p[12], p[13], p[14],
            ];
        }
        let to_rest = to_rest.as_chunks_mut::<3>().0.iter_mut();
        for (to, p) in to_rest.zip(from_rest.as_chunks::<4>().0) {
            *to = [p[0], p[1], p[2]];
        }
    });
    rgb
}

/// The image with 8 bits to a channel, which most have already.
pub fn into_8_bit(img: DynamicImage) -> DynamicImage {
    if img.color().bytes_per_pixel() == img.color().channel_count() {
        return img;
    }
    to_8_bit(&img)
}

fn to_8_bit(img: &DynamicImage) -> DynamicImage {
    match img {
        DynamicImage::ImageLuma16(_) => img.to_luma8().into(),
        DynamicImage::ImageLumaA16(_) => img.to_luma_alpha8().into(),
        _ if img.color().has_alpha() => img.to_rgba8().into(),
        _ => img.to_rgb8().into(),
    }
}

fn same_kind<P: Pixel<Subpixel = u8>>(_: &Buffer<P>, w: u32, h: u32, data: Vec<u8>) -> Buffer<P> {
    ImageBuffer::from_raw(w, h, data).expect("the data is as long as its size says")
}

/// How many threads going through this many bytes is worth.
fn threads_for(bytes: usize) -> usize {
    // Finding out how many cores there are reads files on Linux.
    static CORES: OnceLock<usize> = OnceLock::new();
    let cores = *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    (bytes / BYTES_PER_THREAD).clamp(1, cores.min(MAX_THREADS))
}

/// Fills `out`, made of rows of `row` bytes, by calling `fill` with bands of
/// it and the number of the first row in each.
fn in_bands(out: &mut [u8], row: usize, threads: usize, fill: impl Fn(usize, &mut [u8]) + Sync) {
    if out.is_empty() {
        return;
    }
    if threads == 1 {
        return fill(0, out);
    }
    // Several bands to a thread, so a slow core doesn't hold up the others.
    let rows = (out.len() / row).div_ceil(threads * 4).max(1);
    let bands = Mutex::new(out.chunks_mut(rows * row).enumerate());
    let work = || {
        loop {
            let next = bands.lock().unwrap().next();
            let Some((i, band)) = next else { break };
            fill(i * rows, band);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            // The others do the share of a thread that won't start.
            let _ = std::thread::Builder::new()
                .name(crate::loader::THREAD.into())
                .spawn_scoped(scope, work);
        }
        work();
    });
}

/// What the rows of an image are added up in, multiplied by their weights.
trait Weight:
    Copy
    + PartialEq
    + From<u8>
    + Into<f32>
    + Mul<Output = Self>
    + Sub<Output = Self>
    + AddAssign
    + Send
    + Sync
{
}

impl Weight for u16 {}
impl Weight for f32 {}

/// How the pixels of a shrunk image divide up one side of the original: pixel
/// `i` covers everything from `cuts[i]` to `cuts[i + 1]`. A cut is a number of
/// whole original pixels, and how much of the next one comes before the cut.
struct Side<W> {
    cuts: Vec<(usize, W)>,
    /// The weight of a pixel that no cut goes through.
    whole: W,
}

impl<W: Weight> Side<W> {
    fn new(from: u32, to: u32, whole: W, part: impl Fn(f64) -> W) -> Side<W> {
        let (from, to) = (from as u64, to as u64);
        let cut = |i| {
            (
                (i * from / to) as usize,
                part((i * from % to) as f64 / to as f64),
            )
        };
        Side {
            cuts: (0..=to).map(cut).collect(),
            whole,
        }
    }

    /// The weights under pixel `i`, added up.
    fn total(&self, i: usize) -> f32 {
        let ((start, before), (end, after)) = (self.cuts[i], self.cuts[i + 1]);
        (end - start) as f32 * self.whole.into() + after.into() - before.into()
    }
}

/// Shrinks the pixels of an image by averaging the area under each new one.
fn shrink<const N: usize>(src: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    let across = Side::new(from.0, to.0, 1.0, |part| part as f32);
    let row = to.0 as usize * N;
    let mut out = vec![0; row * to.1 as usize];
    if from.1 / to.1 < 32 {
        // Weights that add up to 256 keep the sums within 16 bits, which is
        // much faster. Under more rows than this they would get too coarse.
        let whole = (256 * to.1 as u64 / from.1 as u64) as u16;
        let down = Side::new(from.1, to.1, whole, |part| {
            (part * whole as f64).round() as u16
        });
        in_bands(&mut out, row, threads_for(src.len()), |first, band| {
            shrink_rows::<N, u16>(src, &across, &down, first, band)
        });
    } else {
        let down = Side::new(from.1, to.1, 1.0, |part| part as f32);
        in_bands(&mut out, row, threads_for(src.len()), |first, band| {
            shrink_rows::<N, f32>(src, &across, &down, first, band)
        });
    }
    out
}

fn shrink_rows<const N: usize, W: Weight>(
    src: &[u8],
    across: &Side<f32>,
    down: &Side<W>,
    first: usize,
    out: &mut [u8],
) {
    let columns = across.cuts.len() - 1;
    let width = across.cuts[columns].0;
    let stride = width * N;
    // `average` reads and writes four channels at a time, so both rows need
    // room past the last pixel. For the sums the last cut is there as well.
    let mut sums = vec![W::from(0); stride + 4];
    let mut line = vec![0; columns * N + 4];
    for (i, out) in (first..).zip(out.chunks_exact_mut(columns * N)) {
        add_up(
            src,
            stride,
            down.cuts[i],
            down.cuts[i + 1],
            down.whole,
            &mut sums[..stride],
        );
        let area = down.total(i) * (width as f32 / columns as f32);
        average::<N, W>(&sums, across, area, &mut line);
        out.copy_from_slice(&line[..columns * N]);
    }
}

/// Adds up the rows between two cuts, each times its weight.
fn add_up<W: Weight>(
    src: &[u8],
    stride: usize,
    (start, before): (usize, W),
    (end, after): (usize, W),
    whole: W,
    sums: &mut [W],
) {
    let row = |y: usize| &src[y * stride..][..stride];
    sums.fill(W::from(0));
    let mut y = start + 1;
    let first = whole - before;
    // A few rows at a time save going back to `sums` for each.
    if after == W::from(0) {
        add_rows(sums, [row(start)], [first]);
    } else if y == end {
        add_rows(sums, [row(start), row(end)], [first, after]);
    } else {
        add_rows(sums, [row(start), row(y), row(end)], [first, whole, after]);
        y += 1;
    }
    while y + 4 <= end {
        add_rows(
            sums,
            [row(y), row(y + 1), row(y + 2), row(y + 3)],
            [whole; 4],
        );
        y += 4;
    }
    while y < end {
        add_rows(sums, [row(y)], [whole]);
        y += 1;
    }
}

fn add_rows<W: Weight, const R: usize>(sums: &mut [W], rows: [&[u8]; R], weights: [W; R]) {
    let rows = rows.map(|row| &row[..sums.len()]);
    for (x, sum) in sums.iter_mut().enumerate() {
        for (row, weight) in rows.iter().zip(weights) {
            *sum += W::from(row[x]) * weight;
        }
    }
}

/// Turns the sums of the rows under a new row into its pixels. `area` is what
/// the weights under each pixel add up to.
fn average<const N: usize, W: Weight>(sums: &[W], across: &Side<f32>, area: f32, line: &mut [u8]) {
    // Just enough more than the exact scale that halves always round up.
    let scale = (1.0 + 1.0 / (1 << 20) as f32) / area;
    // Four channels fill a vector register, so work on four even when the
    // image has fewer. What the next pixel writes covers up the extra ones.
    let mut left = [0f32; 4];
    let mut start = 0;
    for (i, &(end, before)) in across.cuts[1..].iter().enumerate() {
        let mut sum = left;
        for px in sums[start * N..end * N + 4 - N].windows(4).step_by(N) {
            for c in 0..4 {
                sum[c] += px[c].into();
            }
        }
        // The next pixel starts from the same cut, less what this one took.
        let cut = &sums[end * N..][..4];
        let mut mean = [0u8; 4];
        for c in 0..4 {
            let part = cut[c].into() * before;
            left[c] = -part;
            // Adding 2²³ leaves the rounded number in the low bits.
            mean[c] = ((sum[c] + part) * scale + 8_388_608.0).to_bits() as u8;
        }
        line[i * N..][..4].copy_from_slice(&mean);
        start = end;
    }
}

fn half_raw<const N: usize>(src: &[u8], width: usize, rows: usize) -> Vec<u8> {
    let stride = width * N;
    let row = width.div_ceil(2) * N;
    let mut out = vec![0; row * rows];
    in_bands(&mut out, row, threads_for(src.len()), |first, band| {
        for (y, out) in (first..).zip(band.chunks_exact_mut(row)) {
            let top = &src[2 * y * stride..][..stride];
            let bottom = src
                .get((2 * y + 1) * stride..)
                .filter(|r| !r.is_empty())
                .map_or(top, |r| &r[..stride]);
            let pixels = out.as_chunks_mut::<N>().0.iter_mut();
            for ((out, a), b) in pixels.zip(top.chunks(2 * N)).zip(bottom.chunks(2 * N)) {
                let right = a.len() - N;
                for c in 0..N {
                    let sum = a[c] as u16 + a[right + c] as u16 + b[c] as u16 + b[right + c] as u16;
                    out[c] = ((sum + 2) / 4) as u8;
                }
            }
        }
    });
    out
}

fn transpose<const N: usize>(
    src: &[u8],
    w: usize,
    h: usize,
    flip_x: bool,
    flip_y: bool,
) -> Vec<u8> {
    let mut out = vec![0; src.len()];
    let row = h * N;
    in_bands(&mut out, row, threads_for(src.len()), |first, band| {
        // Going down the original a strip at a time keeps both in the cache.
        for (i, strip) in band.chunks_mut(STRIP * row).enumerate() {
            let rows = strip.len() / row;
            let at = first + i * STRIP;
            let from = if flip_x { w - at - rows } else { at };
            for x in 0..h {
                let y = if flip_y { h - 1 - x } else { x };
                let line = src[(y * w + from) * N..][..rows * N].as_chunks::<N>().0;
                for (k, px) in line.iter().enumerate() {
                    let k = if flip_x { rows - 1 - k } else { k };
                    strip[k * row + x * N..][..N].copy_from_slice(px);
                }
            }
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::imageops::FilterType;

    /// Bytes with no pattern to them, the same on every run.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_u32;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 11) as u8
        };
        (0..len).map(|_| next()).collect()
    }

    /// An image of each 8-bit kind, with `data` giving the bytes for a length.
    fn every_kind(w: u32, h: u32, data: impl Fn(usize) -> Vec<u8>) -> [DynamicImage; 4] {
        let bytes = |n: usize| data(w as usize * h as usize * n);
        [
            image::GrayImage::from_raw(w, h, bytes(1)).unwrap().into(),
            image::GrayAlphaImage::from_raw(w, h, bytes(2))
                .unwrap()
                .into(),
            image::RgbImage::from_raw(w, h, bytes(3)).unwrap().into(),
            image::RgbaImage::from_raw(w, h, bytes(4)).unwrap().into(),
        ]
    }

    /// The average of the area under each new pixel, worked out one at a time.
    fn area_average(img: &DynamicImage, to: (u32, u32)) -> Vec<f64> {
        let n = img.color().channel_count() as usize;
        let (w, h) = (img.width() as usize, img.height() as usize);
        let covers = |i: u32, from: usize, to: u32| -> Vec<(usize, f64)> {
            let edge = |i: u32| i as f64 * from as f64 / to as f64;
            let (a, b) = (edge(i), edge(i + 1));
            (a as usize..from.min(b.ceil() as usize))
                .map(|p| (p, (b.min(p as f64 + 1.0) - a.max(p as f64)) / (b - a)))
                .collect()
        };
        let mut out = Vec::new();
        for y in 0..to.1 {
            let rows = covers(y, h, to.1);
            for x in 0..to.0 {
                let columns = covers(x, w, to.0);
                for c in 0..n {
                    let mut sum = 0.0;
                    for &(sy, wy) in &rows {
                        for &(sx, wx) in &columns {
                            sum += img.as_bytes()[(sy * w + sx) * n + c] as f64 * wy * wx;
                        }
                    }
                    out.push(sum);
                }
            }
        }
        out
    }

    #[test]
    fn shrinking_keeps_one_color_the_same() {
        for value in [0, 1, 127, 128, 254, 255] {
            for img in every_kind(97, 211, |len| vec![value; len]) {
                for (w, h) in [(97, 211), (96, 210), (50, 100), (31, 5), (1, 1)] {
                    let small = resize_exact(&img, w, h);
                    assert_eq!((small.width(), small.height()), (w, h));
                    assert_eq!(small.color(), img.color());
                    assert!(small.as_bytes().iter().all(|&b| b == value));
                }
            }
        }
    }

    #[test]
    fn shrinking_by_a_whole_number_averages_blocks_exactly() {
        let blocks = [
            (1, 1),
            (2, 2),
            (1, 2),
            (2, 1),
            (3, 3),
            (5, 4),
            (6, 31),
            (4, 40),
            (50, 34),
        ];
        for (bw, bh) in blocks {
            let (w, h) = (7usize, 5usize);
            for img in every_kind((w * bw) as u32, (h * bh) as u32, noise) {
                let n = img.color().channel_count() as usize;
                let small = resize_exact(&img, w as u32, h as u32);
                for (i, &got) in small.as_bytes().iter().enumerate() {
                    let (x, y, c) = (i / n % w, i / n / w, i % n);
                    let mut sum = 0;
                    for sy in y * bh..(y + 1) * bh {
                        for sx in x * bw..(x + 1) * bw {
                            sum += img.as_bytes()[(sy * w * bw + sx) * n + c] as usize;
                        }
                    }
                    let count = bw * bh;
                    let want = (sum + count / 2) / count;
                    assert_eq!(got as usize, want, "{bw}×{bh} blocks, {n} channels");
                }
            }
        }
    }

    #[test]
    fn shrinking_by_a_fraction_matches_the_area_under_each_pixel() {
        let sizes = [
            ((97, 61), (96, 60)),
            ((97, 61), (55, 42)),
            ((100, 100), (64, 99)),
            ((123, 457), (17, 60)),
            // More than 32 rows to one, and columns too.
            ((301, 700), (7, 13)),
            ((3, 2000), (2, 19)),
            // One pixel wide or tall.
            ((1, 997), (1, 100)),
            ((997, 1), (100, 1)),
            ((997, 1), (1, 1)),
            ((1, 9973), (1, 2)),
        ];
        for (from, to) in sizes {
            for img in every_kind(from.0, from.1, noise) {
                let small = resize_exact(&img, to.0, to.1);
                assert_eq!((small.width(), small.height()), to);
                for (got, want) in small.as_bytes().iter().zip(area_average(&img, to)) {
                    let off = (*got as f64 - want).abs();
                    assert!(off <= 1.0, "{from:?} to {to:?}: {got} for {want}");
                }
            }
        }
    }

    #[test]
    fn shrinking_deep_color_gives_8_bits() {
        let rgb = DynamicImage::from(image::RgbImage::from_raw(60, 40, noise(7200)).unwrap());
        let want = resize_exact(&rgb, 25, 17);
        let deep = DynamicImage::from(rgb.to_rgb16());
        assert_eq!(resize_exact(&deep, 25, 17), want);
        let deep = DynamicImage::from(rgb.to_rgba32f());
        assert_eq!(resize_exact(&deep, 25, 17), want.to_rgba8().into());
        let gray = DynamicImage::from(rgb.to_luma8());
        let deep = DynamicImage::from(gray.to_luma16());
        assert_eq!(resize_exact(&deep, 25, 17), resize_exact(&gray, 25, 17));
    }

    #[test]
    fn sizes_match_the_image_crate_and_so_does_enlarging() {
        for (w, h) in [(1, 1), (16, 16), (100, 37), (37, 100), (640, 3), (2, 555)] {
            for img in every_kind(w, h, noise) {
                for bounds in [(1, 1), (24, 24), (99, 40), (300, 200), (64, 1000)] {
                    let got = resize(&img, bounds.0, bounds.1);
                    let theirs = img.thumbnail(bounds.0, bounds.1);
                    let size = (theirs.width(), theirs.height());
                    assert_eq!((got.width(), got.height()), size, "{w}×{h} in {bounds:?}");
                    if size.0 > w || size.1 > h {
                        assert_eq!(got, theirs);
                    }
                }
            }
        }
    }

    #[test]
    fn bands_fill_the_same_bytes_on_any_number_of_threads() {
        let (from, to) = ((311, 499), (120, 173));
        let src = noise(311 * 499 * 3);
        let across = Side::new(from.0, to.0, 1.0, |part| part as f32);
        let down = Side::new(from.1, to.1, 88u16, |part| (part * 88.0).round() as u16);
        let shrunk = |threads| {
            let mut out = vec![0; 120 * 173 * 3];
            in_bands(&mut out, 120 * 3, threads, |first, band| {
                shrink_rows::<3, u16>(&src, &across, &down, first, band)
            });
            out
        };
        let alone = shrunk(1);
        assert_eq!(alone, shrink::<3>(&src, from, to));
        for threads in [2, 3, 8, 200] {
            assert!(alone == shrunk(threads), "{threads} threads");
        }
    }

    #[test]
    fn halving_averages_pairs_and_repeats_odd_edges() {
        for (w, h) in [(1, 1), (1, 6), (7, 1), (8, 6), (9, 7), (1201, 803)] {
            for img in every_kind(w, h, noise) {
                let n = img.color().channel_count() as usize;
                let at = |x: u32, y: u32, c: usize| {
                    let (x, y) = (x.min(w - 1) as usize, y.min(h - 1) as usize);
                    img.as_bytes()[(y * w as usize + x) * n + c] as u32
                };
                let got = half(&img);
                let mut want = Vec::new();
                for y in (0..h).step_by(2) {
                    for x in (0..w).step_by(2) {
                        want.extend((0..n).map(|c| {
                            let top = at(x, y, c) + at(x + 1, y, c);
                            let bottom = at(x, y + 1, c) + at(x + 1, y + 1, c);
                            ((top + bottom + 2) / 4) as u8
                        }));
                    }
                }
                assert_eq!((got.width(), got.height()), (w.div_ceil(2), h.div_ceil(2)));
                assert!(got.as_bytes() == want, "{w}×{h}, {n} channels");
            }
        }
    }

    #[test]
    fn enlarging_and_cropping_match_the_image_crate() {
        let enlarged = |img: &DynamicImage, factor| {
            let (w, h) = (img.width() * factor, img.height() * factor);
            assert!(enlarge(img, factor) == img.resize_exact(w, h, FilterType::Nearest));
        };
        for img in every_kind(37, 23, noise) {
            for factor in [1, 2, 7] {
                enlarged(&img, factor);
            }
            for (x, y, w, h) in [(0, 0, 37, 23), (36, 22, 1, 1), (5, 3, 30, 20)] {
                assert_eq!(crop(&img, x, y, w, h), img.crop_imm(x, y, w, h));
            }
        }
        // Large enough to be split up.
        enlarged(&every_kind(37, 23, noise)[2], 40);
        let img = &every_kind(1500, 1000, noise)[2];
        assert!(crop(img, 7, 9, 1400, 990) == img.crop_imm(7, 9, 1400, 990));
    }

    #[test]
    fn turning_upright_matches_the_image_crate() {
        let turned = |img: &DynamicImage| {
            for exif in 1..=8 {
                let orientation = Orientation::from_exif(exif).unwrap();
                let mut theirs = img.clone();
                theirs.apply_orientation(orientation);
                let ours = orient(img.clone(), orientation);
                assert!(ours == theirs, "{:?}, {orientation:?}", img.color());
            }
        };
        for (w, h) in [(1, 5), (37, 23), (16, 48)] {
            every_kind(w, h, noise).iter().for_each(turned);
            turned(&DynamicImage::new_rgb16(w, h));
        }
        // Large enough to be split up.
        turned(&every_kind(1100, 700, noise)[2]);
    }

    #[test]
    fn alpha_is_checked_and_stripped_from_every_pixel() {
        for pixels in [0, 1, 3, 4, 5, 1023, 1025, 600_001] {
            let mut rgba = noise(pixels * 4);
            rgba.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
            assert!(is_opaque(&rgba));
            let mut rgb = rgba.clone();
            let mut i = 0;
            rgb.retain(|_| {
                i += 1;
                i % 4 != 0
            });
            assert!(strip_alpha(&rgba) == rgb, "{pixels} pixels");
            if pixels > 0 {
                *rgba.last_mut().unwrap() = 254;
                assert!(!is_opaque(&rgba));
            }
        }
    }

    #[test]
    fn an_image_with_no_pixels_is_left_alone() {
        let img = DynamicImage::new_rgb8(0, 5);
        assert_eq!((half(&img).width(), half(&img).height()), (0, 3));
        assert!(strip_alpha(&[]).is_empty());
    }
}
