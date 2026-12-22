//! The Kitty graphics protocol. qpic uploads each image once, then pans and
//! zooms by moving a placement: a source rectangle the terminal scales into
//! a block of cells. That keeps every frame to a few dozen bytes.

use std::io::Write;
use std::ops::Deref;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::DynamicImage;

use crate::deflate;
use crate::view::Placement;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Base64 inside the escape codes, which works over ssh.
    Direct,
    /// A temporary file the terminal reads and deletes, when it shares our filesystem.
    TempFile,
}

/// An image uploaded to the terminal, at the size it was uploaded at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image {
    pub id: u32,
    pub w: u32,
    pub h: u32,
    /// Original-image rectangle `(x, y, w, h)` covered by this upload.
    /// For a whole-image upload this is `(0, 0, orig_w, orig_h)`.
    pub region: (u32, u32, u32, u32),
}

/// Ends a direct upload early; the terminal discards the incomplete image.
pub const ABORT: &[u8] = b"\x1b_Gm=0,q=2;\x1b\\";

/// A 1×1 black RGB PNG, base64-encoded, for querying `f=100` support.
const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";

fn encode_path(path: &Path) -> String {
    STANDARD.encode(path.as_os_str().as_bytes())
}

/// Asks whether the terminal accepts a one-pixel image, directly or from `file`.
pub fn query(out: &mut Vec<u8>, id: u32, file: Option<&Path>) {
    let _ = match file {
        None => write!(out, "\x1b_Gi={id},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\"),
        Some(p) => write!(
            out,
            "\x1b_Gi={id},s=1,v=1,a=q,t=t,f=24;{}\x1b\\",
            encode_path(p)
        ),
    };
}

/// Asks whether the terminal accepts PNG data (`f=100`) directly.
pub fn query_png(out: &mut Vec<u8>, id: u32) {
    let _ = write!(out, "\x1b_Gi={id},a=q,t=d,f=100;{PNG_1X1_B64}\x1b\\");
}

/// Directories a terminal may accept temporary files from. Terminals check
/// for a temp directory, and they differ in which: on macOS, /tmp is a link to
/// /private/tmp, so some accept only $TMPDIR. qpic asks about each in turn.
pub fn temp_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in [PathBuf::from("/tmp"), std::env::temp_dir()] {
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// A path the protocol allows for temporary files: in a temp directory, with
/// "tty-graphics-protocol" in its name.
pub fn temp_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!(
        "qpic-tty-graphics-protocol-{}-{id}",
        std::process::id()
    ))
}

/// `format` is 24 (RGB), 32 (RGBA), or 100 (PNG).
pub fn transmit_file(out: &mut Vec<u8>, id: u32, format: u32, w: u32, h: u32, path: &Path) {
    let _ = if format == 100 {
        write!(
            out,
            "\x1b_Ga=t,i={id},f=100,t=t,q=1;{}\x1b\\",
            encode_path(path)
        )
    } else {
        write!(
            out,
            "\x1b_Ga=t,i={id},f={format},s={w},v={h},t=t,q=1;{}\x1b\\",
            encode_path(path)
        )
    };
}

/// The bytes of a payload: its own, or a decoded image's as they are, since
/// copying a large photo takes longer than writing it to a file.
pub enum Data {
    Owned(Vec<u8>),
    Shared(Arc<DynamicImage>),
}

impl Deref for Data {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Data::Owned(bytes) => bytes,
            Data::Shared(img) => img.as_bytes(),
        }
    }
}

impl From<Vec<u8>> for Data {
    fn from(bytes: Vec<u8>) -> Data {
        Data::Owned(bytes)
    }
}

impl From<Arc<DynamicImage>> for Data {
    fn from(img: Arc<DynamicImage>) -> Data {
        Data::Shared(img)
    }
}

/// An image's pixels (or PNG bytes), ready to send.
pub struct Payload {
    /// 24 (RGB), 32 (RGBA), or 100 (PNG).
    pub format: u32,
    pub w: u32,
    pub h: u32,
    /// Raw pixels or a PNG file for a temporary file. For a direct upload, a
    /// PNG file or zlib-compressed pixels, not yet in base64.
    pub data: Data,
    pub encoded: bool,
    /// Whether pixels sent directly may go as a PNG, which is smaller.
    png: bool,
}

impl Payload {
    /// `png` says whether the terminal accepts PNG data.
    pub fn new(
        format: u32,
        w: u32,
        h: u32,
        pixels: impl Into<Data>,
        transport: Transport,
        png: bool,
    ) -> Payload {
        let mut image = Payload {
            format,
            w,
            h,
            data: pixels.into(),
            encoded: false,
            png,
        };
        if transport == Transport::Direct {
            image.compress();
        }
        image
    }

    /// Wraps an already-encoded PNG file (`f=100`) without re-compressing it.
    pub fn new_png(w: u32, h: u32, png: Vec<u8>, transport: Transport) -> Payload {
        Payload {
            format: 100,
            w,
            h,
            data: png.into(),
            encoded: transport == Transport::Direct,
            png: true,
        }
    }

    /// Turns raw pixels or PNG bytes into a direct upload, for when a temporary
    /// file fails.
    pub fn encode(&mut self) {
        if self.encoded {
            return;
        }
        if self.format == 100 {
            self.encoded = true;
        } else {
            self.compress();
        }
    }

    /// Turns the raw pixels into what a direct upload carries.
    fn compress(&mut self) {
        if self.png {
            let alpha = self.format == 32;
            self.data = deflate::png(self.w, self.h, alpha, &self.data).into();
            self.format = 100;
        } else {
            self.data = deflate::zlib(&self.data).into();
        }
        self.encoded = true;
    }
}

/// How much of an image's data one escape code of a direct upload carries: 4096
/// bytes once in base64, the most the protocol allows.
pub const CHUNK: usize = 3072;

/// Writes the escape code that carries an encoded image's data from `offset`
/// on, and returns where the next one starts: the data's length once it has
/// all gone. Text may go between the codes, but no other graphics commands.
pub fn direct_chunk(out: &mut Vec<u8>, id: u32, image: &Payload, offset: usize) -> usize {
    let end = (offset + CHUNK).min(image.data.len());
    let more = (end < image.data.len()) as u8;
    let _ = if offset == 0 {
        let Payload { format, w, h, .. } = image;
        if *format == 100 {
            write!(out, "\x1b_Ga=t,i={id},f=100,t=d,q=1,m={more};")
        } else {
            write!(
                out,
                "\x1b_Ga=t,i={id},f={format},s={w},v={h},o=z,t=d,q=1,m={more};"
            )
        }
    } else {
        write!(out, "\x1b_Gm={more},q=1;")
    };
    let start = out.len();
    out.resize(start + (end - offset).div_ceil(3) * 4, 0);
    let _ = STANDARD.encode_slice(&image.data[offset..end], &mut out[start..]);
    out.extend_from_slice(b"\x1b\\");
    end
}

/// Shows `img` according to `pl`, whose source rectangle is in original image
/// pixels. Maps that rectangle into `img.region` and replaces `img`'s previous
/// placement.
pub fn place(out: &mut Vec<u8>, img: &Image, pl: &Placement) {
    let (rx, ry, rw, rh) = img.region;
    let span = |start: f64, len: f64, origin: u32, region_len: u32, size: u32| {
        let scale = size as f64 / region_len.max(1) as f64;
        let rel = start - origin as f64;
        let a = (rel * scale)
            .round()
            .clamp(0.0, size.saturating_sub(1) as f64);
        let b = ((rel + len) * scale).round().clamp(a + 1.0, size as f64);
        (a as u32, (b - a) as u32)
    };
    let (x, w) = span(pl.src_x, pl.src_w, rx, rw, img.w);
    let (y, h) = span(pl.src_y, pl.src_h, ry, rh, img.h);
    let _ = write!(
        out,
        "\x1b[{};{}H\x1b_Ga=p,i={},p=1,x={x},y={y},w={w},h={h},c={},r={},X={},Y={},C=1,q=1\x1b\\",
        pl.row + 1,
        pl.col + 1,
        img.id,
        pl.cols,
        pl.rows,
        pl.x_off,
        pl.y_off,
    );
}

/// Hides an image, keeping its data for later.
pub fn delete_placements(out: &mut Vec<u8>, id: u32) {
    let _ = write!(out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\");
}

/// Hides an image and frees its data.
pub fn free(out: &mut Vec<u8>, id: u32) {
    let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_mark_all_but_the_last_as_continued() {
        let pixels: Vec<u8> = (0..200_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let image = Payload::new(24, 400, 166, pixels.clone(), Transport::Direct, false);
        let (mut chunks, mut offset) = (Vec::new(), 0);
        while offset < image.data.len() {
            let mut chunk = Vec::new();
            offset = direct_chunk(&mut chunk, 5, &image, offset);
            chunks.push(chunk);
        }
        assert!(chunks.len() > 2);
        assert!(chunks[0].starts_with(b"\x1b_Ga=t,i=5,f=24,s=400,v=166,o=z,t=d,q=1,m=1;"));
        assert!(chunks[1].starts_with(b"\x1b_Gm=1,q=1;"));
        assert!(chunks.last().unwrap().starts_with(b"\x1b_Gm=0,q=1;"));
        assert!(chunks.iter().all(|c| c.ends_with(b"\x1b\\")));

        // The chunks carry the pixels, compressed and base64-encoded.
        let text: Vec<u8> = chunks
            .iter()
            .flat_map(|c| {
                let start = c.iter().position(|&b| b == b';').unwrap() + 1;
                c[start..c.len() - 2].to_vec()
            })
            .collect();
        let mut unpacked = Vec::new();
        let compressed = STANDARD.decode(text).unwrap();
        std::io::Read::read_to_end(
            &mut flate2::read::ZlibDecoder::new(&compressed[..]),
            &mut unpacked,
        )
        .unwrap();
        assert_eq!(unpacked, pixels);
    }

    #[test]
    fn a_temporary_file_payload_keeps_the_pixels_until_encoded() {
        let mut image = Payload::new(24, 2, 1, vec![1, 2, 3, 4, 5, 6], Transport::TempFile, false);
        assert_eq!((image.encoded, image.data.len()), (false, 6));
        image.encode();
        assert!(image.encoded);
        let mut chunk = Vec::new();
        assert_eq!(direct_chunk(&mut chunk, 9, &image, 0), image.data.len());
        assert!(chunk.starts_with(b"\x1b_Ga=t,i=9,f=24,s=2,v=1,o=z,t=d,q=1,m=0;"));
    }

    #[test]
    fn pixels_go_directly_as_a_png_where_the_terminal_takes_one() {
        let pixels: Vec<u8> = (0..90 * 60 * 4).map(|i| (i * 7 / 5) as u8).collect();
        let decode = |image: &Payload| {
            assert_eq!((image.format, image.encoded), (100, true));
            let img = image::load_from_memory_with_format(&image.data, image::ImageFormat::Png);
            img.unwrap().into_bytes()
        };
        let rgba = Payload::new(32, 90, 60, pixels.clone(), Transport::Direct, true);
        assert_eq!(decode(&rgba), pixels);
        let rgb = Payload::new(24, 120, 60, pixels.clone(), Transport::Direct, true);
        assert_eq!(decode(&rgb), pixels);
        let mut chunk = Vec::new();
        direct_chunk(&mut chunk, 4, &rgb, 0);
        assert!(chunk.starts_with(b"\x1b_Ga=t,i=4,f=100,t=d,q=1,m="));

        // A temporary file still gets the pixels as they are.
        let mut file = Payload::new(24, 120, 60, pixels.clone(), Transport::TempFile, true);
        assert_eq!((file.format, file.encoded), (24, false));
        assert_eq!(*file.data, pixels);
        file.encode();
        assert_eq!(decode(&file), pixels);
    }

    #[test]
    fn placement_scales_the_source_to_the_uploaded_size() {
        let img = Image {
            id: 9,
            w: 1000,
            h: 500,
            region: (0, 0, 4000, 2000),
        };
        let pl = Placement {
            col: 0,
            row: 2,
            x_off: 0,
            y_off: 4,
            cols: 80,
            rows: 20,
            src_x: 1000.0,
            src_y: 0.0,
            src_w: 2000.0,
            src_h: 1000.0,
        };
        let mut out = Vec::new();
        place(&mut out, &img, &pl);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(
            s,
            "\x1b[3;1H\x1b_Ga=p,i=9,p=1,x=250,y=0,w=500,h=250,c=80,r=20,X=0,Y=4,C=1,q=1\x1b\\"
        );
    }

    #[test]
    fn placement_maps_into_a_cropped_region() {
        let img = Image {
            id: 11,
            w: 1200,
            h: 2000,
            region: (0, 3000, 1200, 2000),
        };
        let pl = Placement {
            col: 0,
            row: 0,
            x_off: 0,
            y_off: 0,
            cols: 100,
            rows: 40,
            src_x: 100.0,
            src_y: 3400.0,
            src_w: 1000.0,
            src_h: 800.0,
        };
        let mut out = Vec::new();
        place(&mut out, &img, &pl);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(
            s,
            "\x1b[1;1H\x1b_Ga=p,i=11,p=1,x=100,y=400,w=1000,h=800,c=100,r=40,X=0,Y=0,C=1,q=1\x1b\\"
        );
    }

    #[test]
    fn png_query_and_payload_use_format_100_without_zlib() {
        let raw_png = STANDARD.decode(PNG_1X1_B64).unwrap();
        let decoded =
            image::load_from_memory_with_format(&raw_png, image::ImageFormat::Png).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1, 1));

        let mut q = Vec::new();
        query_png(&mut q, 3);
        let q = String::from_utf8(q).unwrap();
        assert!(q.starts_with("\x1b_Gi=3,a=q,t=d,f=100;"));
        assert!(q.ends_with("\x1b\\"));

        let direct = Payload::new_png(1, 1, raw_png.clone(), Transport::Direct);
        let mut chunk = Vec::new();
        assert_eq!(direct_chunk(&mut chunk, 7, &direct, 0), direct.data.len());
        let s = String::from_utf8(chunk).unwrap();
        assert!(s.starts_with("\x1b_Ga=t,i=7,f=100,t=d,q=1,m=0;"));
        assert!(!s.contains("o=z"));
        assert!(!s.contains(",s="));

        let mut file_payload = Payload::new_png(1, 1, raw_png.clone(), Transport::TempFile);
        assert_eq!(*file_payload.data, raw_png);
        file_payload.encode();
        assert_eq!(*file_payload.data, *direct.data);

        let mut cmd = Vec::new();
        transmit_file(&mut cmd, 8, 100, 1, 1, Path::new("/tmp/x"));
        let cmd = String::from_utf8(cmd).unwrap();
        assert!(cmd.starts_with("\x1b_Ga=t,i=8,f=100,t=t,q=1;"));
        assert!(!cmd.contains(",s="));
    }
}
