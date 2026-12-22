//! Finding images to show, and decoding them.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};

use crate::pixels;

const EXTENSIONS: &[&str] = &[
    "bmp", "gif", "ico", "jfif", "jpe", "jpeg", "jpg", "pam", "pbm", "pgm", "png", "pnm", "ppm",
    "qoi", "tga", "tif", "tiff", "webp",
];

/// An image to show, with an optional short caption (for example from a
/// `path\tcaption` line on standard input or a control command).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub caption: Option<String>,
}

impl Item {
    pub fn new(path: PathBuf) -> Item {
        Item {
            path,
            caption: None,
        }
    }

    pub fn with_caption(path: PathBuf, caption: Option<String>) -> Item {
        let caption = caption
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        Item { path, caption }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortOrder {
    #[default]
    Default,
    Name,
    Newest,
    Oldest,
}

impl SortOrder {
    pub fn parse(s: &str) -> Option<SortOrder> {
        match s {
            "name" => Some(SortOrder::Name),
            "newest" | "mtime" => Some(SortOrder::Newest),
            "oldest" => Some(SortOrder::Oldest),
            _ => None,
        }
    }

    pub fn cycle(self) -> SortOrder {
        match self {
            SortOrder::Default | SortOrder::Name => SortOrder::Newest,
            SortOrder::Newest => SortOrder::Oldest,
            SortOrder::Oldest => SortOrder::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortOrder::Default | SortOrder::Name => "name",
            SortOrder::Newest => "newest",
            SortOrder::Oldest => "oldest",
        }
    }
}

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Splits a list of paths read from a pipe: one per line, or NUL-separated
/// when it contains a NUL, as `find -print0` and `fd -0` write it.
/// On newline-delimited input, `path\tcaption` attaches a caption unless the
/// whole line itself names an existing file.
pub fn parse_list(bytes: &[u8]) -> Vec<Item> {
    let lines = !bytes.contains(&0);
    bytes
        .split(|&b| b == if lines { b'\n' } else { 0 })
        .map(|entry| match entry.strip_suffix(b"\r") {
            Some(rest) if lines => rest,
            _ => entry,
        })
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            if lines && let Some(tab) = entry.iter().position(|&b| b == b'\t') {
                let whole = PathBuf::from(OsStr::from_bytes(entry));
                if !whole.exists() {
                    let path = PathBuf::from(OsStr::from_bytes(&entry[..tab]));
                    let caption = String::from_utf8_lossy(&entry[tab + 1..]).into_owned();
                    return Item::with_caption(path, Some(caption));
                }
            }
            Item::new(PathBuf::from(OsStr::from_bytes(entry)))
        })
        .collect()
}

/// Builds the list of images to browse and the one to start at. One file
/// opens with the other images in its folder alongside it, like a GUI viewer,
/// unless `as_listed` says the paths are a list to show as it stands.
pub fn collect(
    args: &[Item],
    as_listed: bool,
    sort: SortOrder,
) -> Result<(Vec<Item>, usize), String> {
    let missing = |p: &Path| format!("{}: no such file or directory", p.display());
    if let ([only], false) = (args, as_listed) {
        if only.path.is_dir() {
            let mut list =
                list_dir(&only.path, sort).map_err(|e| format!("{}: {e}", only.path.display()))?;
            if list.is_empty() {
                return Err(format!("{}: no images found", only.path.display()));
            }
            if sort != SortOrder::Default {
                sort_items(&mut list, sort);
            }
            return Ok((list, 0));
        }
        if !only.path.exists() {
            return Err(missing(&only.path));
        }
        let dir = match only.path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if let (Ok(mut list), Some(name)) = (list_dir(dir, sort), only.path.file_name())
            && let Some(i) = list.iter().position(|it| it.path.file_name() == Some(name))
        {
            if only.caption.is_some() {
                list[i].caption = only.caption.clone();
            }
            return Ok((list, i));
        }
        return Ok((vec![only.clone()], 0));
    }

    let mut list = Vec::new();
    for arg in args {
        if arg.path.is_dir() {
            list.extend(
                list_dir(&arg.path, sort).map_err(|e| format!("{}: {e}", arg.path.display()))?,
            );
        } else if arg.path.exists() {
            list.push(arg.clone());
        } else {
            return Err(missing(&arg.path));
        }
    }
    if list.is_empty() {
        return Err("no images found".into());
    }
    if sort != SortOrder::Default {
        sort_items(&mut list, sort);
    }
    Ok((list, 0))
}

pub fn list_dir(dir: &Path, sort: SortOrder) -> io::Result<Vec<Item>> {
    let mut list: Vec<Item> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| is_image(p) && p.is_file())
        .map(Item::new)
        .collect();
    sort_items(
        &mut list,
        if sort == SortOrder::Default {
            SortOrder::Name
        } else {
            sort
        },
    );
    Ok(list)
}

pub fn sort_items(list: &mut [Item], order: SortOrder) {
    let cmp_name = |a: &Item, b: &Item| {
        let (an, bn) = (
            a.path.file_name().unwrap_or_default(),
            b.path.file_name().unwrap_or_default(),
        );
        natural_cmp(&an.to_string_lossy(), &bn.to_string_lossy()).then_with(|| a.path.cmp(&b.path))
    };
    match order {
        SortOrder::Default => {}
        SortOrder::Name => list.sort_by(cmp_name),
        SortOrder::Newest | SortOrder::Oldest => {
            let mtime = |p: &Path| -> SystemTime {
                std::fs::metadata(p)
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH)
            };
            let newest = order == SortOrder::Newest;
            let mut keyed: Vec<(SystemTime, Item)> = list
                .iter()
                .cloned()
                .map(|item| (mtime(&item.path), item))
                .collect();
            keyed.sort_by(|(ta, a), (tb, b)| {
                let ord = if newest { tb.cmp(ta) } else { ta.cmp(tb) };
                ord.then_with(|| cmp_name(a, b))
            });
            for (slot, (_, item)) in list.iter_mut().zip(keyed) {
                *slot = item;
            }
        }
    }
}

/// Short display names for a list of items, adding just enough parent path
/// components to tell duplicate basenames apart (e.g. `before/login.png` and
/// `after/login.png`).
pub fn display_names(items: &[Item]) -> Vec<String> {
    let base = |p: &Path| -> String {
        p.file_name()
            .unwrap_or(p.as_os_str())
            .to_string_lossy()
            .into_owned()
    };
    let mut names: Vec<String> = items.iter().map(|it| base(&it.path)).collect();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        groups.entry(name.clone()).or_default().push(i);
    }
    for indices in groups.into_values() {
        if indices.len() <= 1 {
            continue;
        }
        let parts: Vec<Vec<String>> = indices
            .iter()
            .map(|&i| {
                items[i]
                    .path
                    .components()
                    .filter_map(|c| match c {
                        std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        let max_depth = parts.iter().map(Vec::len).max().unwrap_or(1);
        for depth in 2..=max_depth {
            let candidates: Vec<String> = parts
                .iter()
                .map(|c| {
                    let start = c.len().saturating_sub(depth);
                    c[start..].join("/")
                })
                .collect();
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for s in &candidates {
                *counts.entry(s.as_str()).or_insert(0) += 1;
            }
            for (&idx, cand) in indices.iter().zip(&candidates) {
                names[idx] = cand.clone();
            }
            if counts.values().all(|&n| n == 1) {
                break;
            }
        }
    }
    names
}

/// Compares names the way people count: "img2" before "img10", ignoring case.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let da = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let db = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (na, ra) = a.split_at(da);
                let (nb, rb) = b.split_at(db);
                let trim = |n: &'_ [u8]| -> usize { n.iter().take_while(|&&c| c == b'0').count() };
                let (na, nb) = (&na[trim(na)..], &nb[trim(nb)..]);
                let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
                if ord != Ordering::Equal {
                    return ord;
                }
                (a, b) = (ra, rb);
            }
            (Some(x), Some(y)) => {
                let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                (a, b) = (&a[1..], &b[1..]);
            }
        }
    }
}

/// A file that stops being readable once nobody wants what is in it.
struct Watched<'a> {
    file: File,
    wanted: &'a dyn Fn() -> bool,
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !(self.wanted)() {
            return Err(io::Error::other("no longer wanted"));
        }
        self.file.read(buf)
    }
}

impl Seek for Watched<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

/// Decodes an image, turned upright according to its EXIF orientation.
/// `wanted` is asked each time more of the file is read. Once it says no,
/// decoding fails, so an image nobody is waiting for doesn't hold up the next.
pub fn load(path: &Path, wanted: &dyn Fn() -> bool) -> Result<DynamicImage, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut reader = ImageReader::new(BufReader::new(Watched { file, wanted }));
    // The name says what the file is when its contents can't, as with TGA.
    if let Ok(format) = ImageFormat::from_path(path) {
        reader.set_format(format);
    }
    let mut reader = reader.with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(1 << 30);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    Ok(pixels::orient(img, orientation))
}

/// Checks whether `path` is a static, upright PNG that can be handed straight
/// to a terminal supporting `f=100` without decoding its pixels. Returns
/// `(width, height, byte_len)` on a match.
pub fn png_passthrough(path: &Path, wanted: &dyn Fn() -> bool) -> Option<(u32, u32, u64)> {
    if !wanted() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < 24 {
        return None;
    }
    let mut sig = [0u8; 8];
    file.read_exact(&mut sig).ok()?;
    if sig != *b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut decoder =
        image::codecs::png::PngDecoder::new(BufReader::new(Watched { file, wanted })).ok()?;
    if decoder.is_apng().unwrap_or(true) {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    if orientation != Orientation::NoTransforms {
        return None;
    }
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h, len))
}

/// Reads the raw bytes of `path`, stopping early if `wanted` turns false.
pub fn read_bytes(path: &Path, wanted: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let cap = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
    let mut watched = Watched { file, wanted };
    let mut out = Vec::with_capacity(cap.min(64 << 20));
    watched.read_to_end(&mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

/// Shrinks an image to at most `max_side` pixels across and `max_pixels` in total.
pub fn cap(img: &DynamicImage, max_side: u32, max_pixels: u64) -> Cow<'_, DynamicImage> {
    let (w, h) = (img.width().max(1) as f64, img.height().max(1) as f64);
    let scale = (max_side as f64 / w.max(h)).min((max_pixels as f64 / (w * h)).sqrt());
    if scale >= 1.0 {
        return Cow::Borrowed(img);
    }
    let (nw, nh) = (((w * scale) as u32).max(1), ((h * scale) as u32).max(1));
    Cow::Owned(pixels::resize(img, nw, nh))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut names = vec!["img10.png", "IMG2.png", "img1.png", "a.png", "img02b.png"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec!["a.png", "img1.png", "IMG2.png", "img02b.png", "img10.png"]
        );
    }

    #[test]
    fn decodes_the_common_formats() {
        let dir = std::env::temp_dir().join(format!("qpic-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(6, 4, |x, y| {
            image::Rgb([x as u8 * 40, y as u8 * 60, 128])
        }));
        for ext in ["png", "jpg", "gif", "webp", "bmp", "tiff", "qoi", "tga"] {
            let path = dir.join(format!("sample.{ext}"));
            img.save(&path).unwrap();
            let loaded = load(&path, &|| true).unwrap_or_else(|e| panic!("{ext}: {e}"));
            assert_eq!((loaded.width(), loaded.height()), (6, 4), "{ext}");
            assert!(load(&path, &|| false).is_err(), "{ext}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lists_split_on_lines_or_nuls_and_parse_captions() {
        let items = |bytes: &[u8]| -> Vec<(String, Option<String>)> {
            parse_list(bytes)
                .into_iter()
                .map(|it| (it.path.to_string_lossy().into_owned(), it.caption))
                .collect()
        };
        assert_eq!(
            items(b"b.png\n/tmp/a b.png\tAfter header fix\r\n\nc.png"),
            [
                ("b.png".into(), None),
                ("/tmp/a b.png".into(), Some("After header fix".into())),
                ("c.png".into(), None),
            ]
        );
        assert_eq!(
            items(b"one\nname.png\0b.png\0"),
            [("one\nname.png".into(), None), ("b.png".into(), None)]
        );
        assert!(items(b"\n").is_empty());
    }

    #[test]
    fn a_list_keeps_its_order_and_leaves_out_the_folder() {
        let dir = std::env::temp_dir().join(format!("qpic-list-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for name in ["a.png", "b.png", "c.png", "sub/d.png"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let names = |list: &[Item]| -> Vec<String> {
            list.iter()
                .map(|it| {
                    it.path
                        .strip_prefix(&dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        };

        // As an argument, one file brings its folder along.
        let (list, start) =
            collect(&[Item::new(dir.join("b.png"))], false, SortOrder::Default).unwrap();
        assert_eq!(
            (names(&list), start),
            (vec!["a.png".into(), "b.png".into(), "c.png".into()], 1)
        );

        // As a list, it is the only image.
        let (list, start) =
            collect(&[Item::new(dir.join("b.png"))], true, SortOrder::Default).unwrap();
        assert_eq!((names(&list), start), (vec!["b.png".into()], 0));

        let (list, _) = collect(
            &[
                Item::new(dir.join("c.png")),
                Item::new(dir.join("sub")),
                Item::new(dir.join("a.png")),
            ],
            true,
            SortOrder::Default,
        )
        .unwrap();
        assert_eq!(names(&list), ["c.png", "sub/d.png", "a.png"]);

        assert_eq!(
            collect(&[], true, SortOrder::Default).unwrap_err(),
            "no images found"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn display_names_disambiguate_duplicate_basenames() {
        let items = vec![
            Item::new(PathBuf::from("before/login.png")),
            Item::new(PathBuf::from("after/login.png")),
            Item::new(PathBuf::from("unique.png")),
        ];
        assert_eq!(
            display_names(&items),
            vec!["before/login.png", "after/login.png", "unique.png"]
        );
    }

    #[test]
    fn sort_by_mtime_orders_newest_and_oldest() {
        let dir = std::env::temp_dir().join(format!("qpic-sort-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let base = SystemTime::now();
        File::options()
            .write(true)
            .open(&a)
            .unwrap()
            .set_modified(base)
            .unwrap();
        File::options()
            .write(true)
            .open(&b)
            .unwrap()
            .set_modified(base + std::time::Duration::from_secs(10))
            .unwrap();

        let (newest, _) = collect(&[Item::new(dir.clone())], false, SortOrder::Newest).unwrap();
        assert_eq!(
            newest
                .iter()
                .map(|i| i.path.file_name().unwrap().to_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["b.png", "a.png"]
        );
        let (oldest, _) = collect(&[Item::new(dir.clone())], false, SortOrder::Oldest).unwrap();
        assert_eq!(
            oldest
                .iter()
                .map(|i| i.path.file_name().unwrap().to_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["a.png", "b.png"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_extensions() {
        assert!(is_image(Path::new("a/B.JPG")));
        assert!(!is_image(Path::new("notes.txt")));
        assert!(!is_image(Path::new("png")));
    }

    #[test]
    fn png_passthrough_matches_static_pngs_only() {
        let dir = std::env::temp_dir().join(format!("qpic-png-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img =
            DynamicImage::ImageRgb8(image::RgbImage::from_pixel(12, 8, image::Rgb([1, 2, 3])));
        let png = dir.join("shot.png");
        let jpg = dir.join("shot.jpg");
        img.save(&png).unwrap();
        img.save(&jpg).unwrap();

        let (w, h, len) = png_passthrough(&png, &|| true).expect("png should pass through");
        assert_eq!((w, h), (12, 8));
        assert_eq!(len, std::fs::metadata(&png).unwrap().len());
        assert_eq!(png_passthrough(&png, &|| false), None);
        assert_eq!(png_passthrough(&jpg, &|| true), None);
        assert_eq!(read_bytes(&png, &|| true).unwrap().len() as u64, len);
        assert!(read_bytes(&png, &|| false).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
