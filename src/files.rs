//! Finding images to show, and decoding them.

use std::borrow::Cow;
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

/// Looking for this many names one by one takes less time than sorting out
/// the names of the whole list.
const FEW: usize = 8;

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

pub fn is_png(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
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
            let list =
                list_dir(&only.path, sort).map_err(|e| format!("{}: {e}", only.path.display()))?;
            if list.is_empty() {
                return Err(format!("{}: no images found", only.path.display()));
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
        match std::fs::metadata(&arg.path) {
            // Any other order applies to the whole list, below.
            Ok(meta) if meta.is_dir() => list.extend(
                list_dir(&arg.path, SortOrder::Name)
                    .map_err(|e| format!("{}: {e}", arg.path.display()))?,
            ),
            Ok(_) => list.push(arg.clone()),
            Err(_) => return Err(missing(&arg.path)),
        }
    }
    if list.is_empty() {
        return Err("no images found".into());
    }
    sort_items(&mut list, sort);
    Ok((list, 0))
}

/// The images in a folder, sorted by name unless `sort` says otherwise.
pub fn list_dir(dir: &Path, sort: SortOrder) -> io::Result<Vec<Item>> {
    let mut list: Vec<Item> = read_dir(dir)?
        .filter(|(path, regular)| *regular || path.is_file())
        .map(|(path, _)| Item::new(path))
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

/// What a folder lists under an image's name, leaving out hidden files, and
/// whether the listing itself says it is a regular file. If not, it is a
/// link, which may lead to one. Asking about each file instead would make
/// opening a big folder slow, most of all over a network.
pub fn read_dir(dir: &Path) -> io::Result<impl Iterator<Item = (PathBuf, bool)>> {
    Ok(std::fs::read_dir(dir)?.filter_map(|entry| {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if name.as_bytes().starts_with(b".") || !is_image(Path::new(&name)) {
            return None;
        }
        let kind = entry.file_type().ok()?;
        (kind.is_file() || kind.is_symlink()).then(|| (entry.path(), kind.is_file()))
    }))
}

/// Sorts a list. If that moved anything, returns where each image went, by
/// where it was.
pub fn sort_items(list: &mut [Item], order: SortOrder) -> Option<Vec<usize>> {
    if order == SortOrder::Default {
        return None;
    }
    let time = |path: &Path| match order {
        SortOrder::Newest | SortOrder::Oldest => std::fs::metadata(path)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH),
        _ => UNIX_EPOCH,
    };
    let mut keyed: Vec<(SystemTime, Vec<u8>, usize)> = list
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let name = item.path.file_name().unwrap_or_default();
            (time(&item.path), natural_key(name.as_bytes()), i)
        })
        .collect();
    keyed.sort_by(|(ta, a, i), (tb, b, j)| {
        let by_time = match order {
            SortOrder::Newest => tb.cmp(ta),
            _ => ta.cmp(tb),
        };
        by_time
            .then_with(|| a.cmp(b))
            .then_with(|| list[*i].path.cmp(&list[*j].path))
    });
    if keyed.iter().enumerate().all(|(new, k)| new == k.2) {
        return None;
    }
    let mut moved = vec![0; list.len()];
    let sorted: Vec<Item> = keyed
        .iter()
        .enumerate()
        .map(|(new, &(_, _, old))| {
            moved[old] = new;
            std::mem::replace(&mut list[old], Item::new(PathBuf::new()))
        })
        .collect();
    for (slot, item) in list.iter_mut().zip(sorted) {
        *slot = item;
    }
    Some(moved)
}

/// Where each path is in a list, first come first.
pub fn places(items: &[Item]) -> HashMap<PathBuf, usize> {
    let mut places = HashMap::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        places.entry(item.path.clone()).or_insert(i);
    }
    places
}

/// Short display names for a list of items, adding just enough parent path
/// components to tell duplicate basenames apart (e.g. `before/login.png` and
/// `after/login.png`).
pub fn display_names(items: &[Item]) -> Vec<String> {
    let mut names: Vec<String> = items.iter().map(base_name).collect();
    // Most names are the only one of their kind and need nothing more.
    let mut first: HashMap<&str, usize> = HashMap::with_capacity(names.len());
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        let first = *first.entry(name).or_insert(i);
        if first != i {
            groups.entry(first).or_insert_with(|| vec![first]).push(i);
        }
    }
    for indices in groups.into_values() {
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

/// Brings the display names up to date after images were added at the end.
/// Usually their names are new, and the others can stay as they are.
pub fn extend_names(names: &mut Vec<String>, items: &[Item]) {
    let known = names.len();
    let mut clash = items.len() - known > FEW;
    for item in items[known..].iter().take(FEW) {
        let base = base_name(item);
        // A name that is taken already may have its folder in front.
        clash |= names.iter().any(|name| {
            name.strip_suffix(&base)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
        });
        names.push(base);
    }
    if clash {
        *names = display_names(items);
    }
}

fn base_name(item: &Item) -> String {
    let path = &item.path;
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// A key that sorts names the way people count, "img2" before "img10", and
/// ignores case. A number becomes its length and then its digits, so a longer
/// one comes later. Comparing keys is much faster than comparing names.
fn natural_key(mut name: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(name.len() + 8);
    while let Some(&c) = name.first() {
        if !c.is_ascii_digit() {
            key.push(c.to_ascii_lowercase());
            name = &name[1..];
            continue;
        }
        let end = name.iter().position(|c| !c.is_ascii_digit());
        let (number, rest) = name.split_at(end.unwrap_or(name.len()));
        let zeros = number.iter().take_while(|&&c| c == b'0').count();
        let digits = &number[zeros..];
        // The zero keeps a number's place among other characters. No file
        // name is long enough for its digits not to be counted in a byte.
        key.extend([b'0', digits.len().min(255) as u8]);
        key.extend_from_slice(digits);
        name = rest;
    }
    key
}

/// A file as it was when its image was decoded.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    pub path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

impl Source {
    pub fn of(path: &Path) -> Source {
        let meta = std::fs::metadata(path).ok();
        Source {
            path: path.to_path_buf(),
            modified: meta.as_ref().and_then(|m| m.modified().ok()),
            len: meta.map_or(0, |m| m.len()),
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
    use std::cmp::Ordering;

    use super::*;

    fn natural_cmp(a: &str, b: &str) -> Ordering {
        natural_key(a.as_bytes()).cmp(&natural_key(b.as_bytes()))
    }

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
    fn natural_order_takes_numbers_of_any_length_as_a_whole() {
        let sorted = [
            "",
            "-9",
            "2",
            "010",
            "10b",
            "11",
            "12345678901234567890",
            "_1",
            "a",
            "a-1",
            "A1b",
            "a01c",
            "a1é",
            "a2",
            "a2b1",
            "a2b10",
            "ab",
            "é",
        ];
        let mut names = sorted.to_vec();
        names.reverse();
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, sorted);
        assert_eq!(natural_cmp("Img007.png", "img7.PNG"), Ordering::Equal);
    }

    #[test]
    fn a_folder_lists_files_and_links_to_files_only() {
        let dir = std::env::temp_dir().join(format!("qpic-kinds-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder.png")).unwrap();
        for name in ["b.png", "a.PNG", ".hidden.png", "notes.txt"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        for (target, link) in [
            ("b.png", "link.png"),
            ("missing.png", "dangling.png"),
            ("folder.png", "link to folder.png"),
            ("b.png", "no image by its name"),
        ] {
            std::os::unix::fs::symlink(target, dir.join(link)).unwrap();
        }

        let names: Vec<_> = list_dir(&dir, SortOrder::Default)
            .unwrap()
            .into_iter()
            .map(|it| it.path.file_name().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["a.PNG", "b.png", "link.png"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sorting_tells_where_each_image_went() {
        let list = |names: &[&str]| -> Vec<Item> {
            names.iter().map(|n| Item::new(PathBuf::from(n))).collect()
        };
        let mut items = list(&["c.png", "a.png", "b.png"]);
        assert_eq!(sort_items(&mut items, SortOrder::Default), None);
        assert_eq!(sort_items(&mut items, SortOrder::Name), Some(vec![2, 0, 1]));
        assert_eq!(items, list(&["a.png", "b.png", "c.png"]));
        assert_eq!(sort_items(&mut items, SortOrder::Name), None);
        // Files that can't be asked for a time are in order of their names.
        assert_eq!(sort_items(&mut items, SortOrder::Newest), None);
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
    fn names_added_to_a_list_come_out_as_if_named_together() {
        let paths = [
            "x/a.png",
            "x/b.png",
            "y/c.png",
            "y/a.png",
            "z/d.png",
            "z/a.png",
            "x/y/a.png",
            "a.png",
            "x/aa.png",
        ];
        let items: Vec<Item> = paths
            .iter()
            .map(|p| Item::new(PathBuf::from(p)))
            .chain((0..FEW + 1).map(|i| Item::new(PathBuf::from(format!("many/{i}.png")))))
            .collect();
        for start in 0..items.len() {
            for end in start..=items.len() {
                let mut names = display_names(&items[..start]);
                extend_names(&mut names, &items[..end]);
                assert_eq!(names, display_names(&items[..end]), "{start} to {end}");
            }
        }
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
