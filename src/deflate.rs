//! Compresses the images sent inline. The data is deflated in blocks on
//! several threads, and the blocks join into one ordinary zlib stream, either
//! on its own or in a PNG file.

use std::panic::resume_unwind;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use flate2::{Compress, Compression, Crc, FlushCompress};
use zlib_rs::adler32::{adler32, adler32_combine};

use crate::loader;

/// Level 2 takes 10 to 15 percent less time but sends 2 to 9 percent more,
/// which pays only on a very fast connection. Level 4 gains little on this.
const LEVEL: Compression = Compression::new(3);
/// A block can't refer back to the ones before it. At this size that costs
/// about 0.3 percent, and there are enough blocks to share out evenly.
const MAX_BLOCK: usize = 512 * 1024;
/// Smaller images split into one block per thread, down to a size that still
/// takes far longer to compress than a thread takes to start.
const MIN_BLOCK: usize = 128 * 1024;
/// Enough for the largest images to take about a tenth of a second.
const MAX_THREADS: usize = 8;

/// Compresses `data` into a zlib stream.
pub fn zlib(data: &[u8]) -> Vec<u8> {
    zlib_on(threads(), data)
}

fn zlib_on(threads: usize, data: &[u8]) -> Vec<u8> {
    let size = block_size(data.len(), threads);
    // Even no data takes one block, which ends the stream.
    let count = data.len().div_ceil(size).max(1);
    deflate(count, threads, |i, block| {
        let rest = &data[i * size..];
        block.extend_from_slice(&rest[..size.min(rest.len())]);
    })
    .concat()
}

/// Encodes 8-bit RGB pixels, or RGBA if `alpha`, as a PNG file.
pub fn png(w: u32, h: u32, alpha: bool, pixels: &[u8]) -> Vec<u8> {
    png_on(threads(), w, h, alpha, pixels)
}

fn png_on(threads: usize, w: u32, h: u32, alpha: bool, pixels: &[u8]) -> Vec<u8> {
    let stride = (w as usize * if alpha { 4 } else { 3 }).max(1);
    // Whole rows, each preceded by the number of its filter.
    let rows = block_size(pixels.len(), threads).div_ceil(stride);
    let count = pixels.len().div_ceil(rows * stride).max(1);
    let no_row = vec![0; stride];
    let blocks = deflate(count, threads, |i, block| {
        let start = i * rows * stride;
        let mut above = match start.checked_sub(stride) {
            Some(before) => &pixels[before..start],
            None => &no_row,
        };
        for row in pixels[start..].chunks_exact(stride).take(rows) {
            // The Up filter: every byte less the one above it. Paeth comes out
            // one to three percent smaller, but makes the terminal take half as
            // long again to decode the image, which is a net loss.
            block.push(2);
            block.extend(row.iter().zip(above).map(|(a, b)| a.wrapping_sub(*b)));
            above = row;
        }
    });

    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&w.to_be_bytes());
    header.extend_from_slice(&h.to_be_bytes());
    header.extend_from_slice(&[8, if alpha { 6 } else { 2 }, 0, 0, 0]);
    let size: usize = blocks.iter().map(|block| block.len() + 12).sum();
    let mut out = Vec::with_capacity(size + 45);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    chunk(&mut out, b"IHDR", &header);
    for block in &blocks {
        chunk(&mut out, b"IDAT", block);
    }
    chunk(&mut out, b"IEND", b"");
    out
}

/// Adds one chunk to a PNG file.
fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let mut crc = Crc::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

fn threads() -> usize {
    thread::available_parallelism().map_or(1, |n| n.get().min(MAX_THREADS))
}

fn block_size(len: usize, threads: usize) -> usize {
    len.div_ceil(threads).clamp(MIN_BLOCK, MAX_BLOCK)
}

/// Deflates `count` blocks, whose bytes `fill` provides, into the pieces of
/// one zlib stream.
fn deflate(
    count: usize,
    threads: usize,
    fill: impl Fn(usize, &mut Vec<u8>) + Sync,
) -> Vec<Vec<u8>> {
    let next = AtomicUsize::new(0);
    let work = || {
        let (mut done, mut block) = (Vec::new(), Vec::new());
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                return done;
            }
            block.clear();
            fill(i, &mut block);
            let packed = deflate_block(&block, i == 0, i + 1 == count);
            done.push((i, packed, adler32(1, &block), block.len()));
        }
    };
    let mut done = thread::scope(|scope| {
        // This thread works too. If the others can't start, it does it all.
        let others: Vec<_> = (1..threads.min(count))
            .filter_map(|_| {
                let named = thread::Builder::new().name(loader::THREAD.into());
                named.spawn_scoped(scope, work).ok()
            })
            .collect();
        let mut done = work();
        for other in others {
            done.extend(other.join().unwrap_or_else(|panic| resume_unwind(panic)));
        }
        done
    });
    done.sort_unstable_by_key(|(i, ..)| *i);

    let mut sum = 1;
    let mut pieces = Vec::with_capacity(count);
    for (_, packed, block_sum, len) in done {
        sum = adler32_combine(sum, block_sum, len as u64);
        pieces.push(packed);
    }
    if let Some(last) = pieces.last_mut() {
        last.extend_from_slice(&sum.to_be_bytes());
    }
    pieces
}

/// Deflates one block on its own. All but the last end on a whole byte, with
/// more to follow, so that they can be joined.
fn deflate_block(block: &[u8], first: bool, last: bool) -> Vec<u8> {
    // The start of the stream: deflate with a 32 KB window, no dictionary.
    let header: &[u8] = if first { &[0x78, 0x01] } else { &[] };
    // With room for the worst case, one call compresses it all.
    let mut out = vec![0; header.len() + zlib_rs::compress_bound(block.len()) + 16];
    out[..header.len()].copy_from_slice(header);
    let room = &mut out[header.len()..];
    let flush = if last {
        FlushCompress::Finish
    } else {
        FlushCompress::Sync
    };
    let mut deflate = Compress::new(LEVEL, false);
    let result = deflate.compress(block, room, flush);
    let len = deflate.total_out() as usize;
    assert!(
        result.is_ok() && deflate.total_in() == block.len() as u64 && len < room.len(),
        "deflate stopped early: {result:?}"
    );
    out.truncate(header.len() + len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// Bytes that don't compress.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        };
        (0..len).map(|_| next()).collect()
    }

    /// Inflates a zlib stream, which also checks its Adler-32.
    fn inflate(stream: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        let mut decoder = flate2::read::ZlibDecoder::new(stream);
        decoder.read_to_end(&mut data).unwrap();
        assert_eq!(decoder.total_in(), stream.len() as u64);
        data
    }

    #[test]
    fn joined_blocks_inflate_to_the_data_they_came_from() {
        let around = |n: usize| [n - 1, n, n + 1];
        let mut sizes = vec![0, 1, 2, 1000, 2_500_000];
        sizes.extend(around(MIN_BLOCK));
        sizes.extend(around(MAX_BLOCK * 2));
        let noise = noise(2_500_000);
        for size in sizes {
            let mut mixed = vec![7; size];
            mixed[size / 2..].copy_from_slice(&noise[..size - size / 2]);
            for data in [&noise[..size], &vec![0; size], &mixed] {
                for threads in [1, 8] {
                    let stream = zlib_on(threads, data);
                    assert!(
                        inflate(&stream) == *data,
                        "{size} bytes on {threads} threads"
                    );
                }
            }
        }
    }

    #[test]
    fn a_png_decodes_to_the_pixels_it_came_from() {
        for (w, h) in [(1, 1), (1, 9), (7, 1), (3, 50_000), (641, 480), (1201, 800)] {
            for alpha in [false, true] {
                let channels = if alpha { 4 } else { 3 };
                let len = (w * h) as usize * channels;
                // Noise in one half and a gradient in the other.
                let mut pixels = noise(len);
                for (i, p) in pixels[len / 2..].iter_mut().enumerate() {
                    *p = (i / 97) as u8;
                }
                for threads in [1, 8] {
                    let png = png_on(threads, w, h, alpha, &pixels);
                    let format = image::ImageFormat::Png;
                    let img = image::load_from_memory_with_format(&png, format).unwrap();
                    assert_eq!((img.width(), img.height()), (w, h));
                    assert_eq!(img.color().has_alpha(), alpha);
                    assert!(
                        img.as_bytes() == pixels,
                        "{w}x{h}, alpha {alpha}, on {threads} threads"
                    );
                }
            }
        }
    }

    #[test]
    fn png_chunks_have_right_checksums_and_carry_one_stream() {
        let (w, h) = (1200, 800);
        let png = png_on(4, w, h, false, &noise(1200 * 800 * 3));
        let (mut kinds, mut stream, mut rest) = (Vec::new(), Vec::new(), &png[8..]);
        while !rest.is_empty() {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            let (body, after) = rest[4..].split_at(4 + len);
            let mut crc = Crc::new();
            crc.update(body);
            assert_eq!(crc.sum().to_be_bytes(), after[..4]);
            if &body[..4] == b"IDAT" {
                stream.extend_from_slice(&body[4..]);
            }
            kinds.push(body[..4].to_vec());
            rest = &after[4..];
        }
        assert_eq!(kinds.first().unwrap(), b"IHDR");
        assert_eq!(kinds.last().unwrap(), b"IEND");
        assert!(kinds[1..kinds.len() - 1].iter().all(|kind| kind == b"IDAT"));
        assert!(kinds.len() > 4);
        assert_eq!(inflate(&stream).len(), 800 * (1200 * 3 + 1));
    }
}
