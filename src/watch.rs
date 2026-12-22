//! Watched folders: which images have come and gone. While nothing changes,
//! a folder's own times are enough to know it, however many files it holds.

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::files::{self, Item, SortOrder};

/// A folder can change twice at what its filesystem calls the same time, so
/// it is read again until its times have stood for longer than that lasts.
/// Most filesystems tell times about ten milliseconds apart, but some only
/// two seconds.
const SETTLE: Duration = Duration::from_millis(100);
const COARSE_SETTLE: Duration = Duration::from_secs(3);
/// How often to read a folder whose times haven't changed. A few network
/// filesystems never change them.
const REREAD: Duration = Duration::from_secs(5);

/// A folder's device, inode, and modification and change times.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    folder: (u64, u64),
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(path: &Path) -> Option<Stamp> {
        // Opening the folder makes a network filesystem ask the server, where
        // a stat alone may get a remembered answer.
        let meta = File::open(path).and_then(|dir| dir.metadata()).ok()?;
        Some(Stamp {
            folder: (meta.dev(), meta.ino()),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn settle(&self) -> Duration {
        // A time with nothing below the millisecond came from a coarse clock.
        if self.changed.1 % 1_000_000 == 0 {
            COARSE_SETTLE
        } else {
            SETTLE
        }
    }
}

struct Folder {
    path: PathBuf,
    /// The folder's stamp when last looked at, if there was a folder, and
    /// when it was first seen with that stamp.
    stamp: Option<Stamp>,
    since: Instant,
    /// Whether something has turned up in the folder without the stamp
    /// showing it, so that only reading the folder tells.
    silent: bool,
    /// When the folder was last read.
    read: Option<Instant>,
    /// Files with nothing in them yet, and links that lead to no file. They
    /// can become images without the folder changing.
    unready: Vec<PathBuf>,
}

impl Folder {
    /// Whether, going by its stamp, the folder may have changed since it was
    /// last read.
    fn may_have_changed(&mut self, now: Instant) -> bool {
        let stamp = Stamp::of(&self.path);
        if stamp != self.stamp {
            self.stamp = stamp;
            self.since = now;
        }
        match (stamp, self.read) {
            (Some(stamp), Some(read)) => read < self.since + stamp.settle(),
            _ => true,
        }
    }
}

/// How the folders differ from the list of images.
#[derive(Default)]
pub struct Changes {
    pub added: Vec<Item>,
    /// The places in the list of images that are no longer there.
    pub gone: Vec<usize>,
}

pub struct Watcher {
    folders: Vec<Folder>,
}

impl Watcher {
    pub fn new(paths: Vec<PathBuf>) -> Watcher {
        let folder = |path| Folder {
            path,
            stamp: None,
            since: Instant::now(),
            silent: false,
            read: None,
            unready: Vec::new(),
        };
        Watcher {
            folders: paths.into_iter().map(folder).collect(),
        }
    }

    pub fn paths(&self) -> impl ExactSizeIterator<Item = &Path> {
        self.folders.iter().map(|folder| folder.path.as_path())
    }

    /// Makes the next look go through every file, as the first one does.
    pub fn forget(&mut self) {
        for folder in &mut self.folders {
            folder.read = None;
        }
    }

    /// Compares the folders with the list of images. A file counts once there
    /// is something in it. `places` finds a path in the list, and is only
    /// filled in if it is needed.
    pub fn look(
        &mut self,
        items: &[Item],
        places: &mut Option<HashMap<PathBuf, usize>>,
    ) -> Changes {
        let mut changes = Changes::default();
        let mut found = Vec::new();
        let mut read = Vec::new();
        for folder in &mut self.folders {
            // What changes from here on is for the next look.
            let now = Instant::now();
            let changed = folder.may_have_changed(now);
            let stale = folder.read.is_none_or(|read| now >= read + REREAD);
            if !changed && !stale && !folder.silent {
                changes.added.extend(
                    folder
                        .unready
                        .extract_if(.., |path| is_ready(path))
                        .map(Item::new),
                );
                continue;
            }

            let mut added = Vec::new();
            // The list may start out with files that have nothing in them.
            let first = folder.read.is_none();
            folder.read = Some(now);
            let unready = std::mem::take(&mut folder.unready);
            found.resize(items.len(), false);
            let places = places.get_or_insert_with(|| files::places(items));
            for (path, regular) in files::read_dir(&folder.path).into_iter().flatten() {
                match places.get(&path) {
                    Some(&place) if regular && !first => found[place] = true,
                    _ if !is_ready(&path) => folder.unready.push(path),
                    Some(&place) => found[place] = true,
                    None => added.push(Item::new(path)),
                }
            }
            if !changed && added.iter().any(|it| !unready.contains(&it.path)) {
                // Unless the folder changed just now, its stamp said nothing.
                folder.silent |= Stamp::of(&folder.path) == folder.stamp;
            }
            files::sort_items(&mut added, SortOrder::Name);
            changes.added.append(&mut added);
            read.push(folder.path.as_path());
        }
        if let (false, Some(places)) = (read.is_empty(), places) {
            // The same path can be in the list twice, but is found only once.
            let missing = |&i: &usize| {
                let path = &items[i].path;
                !found[i]
                    && !places.get(path).is_some_and(|&place| found[place])
                    && read.iter().any(|dir| path.parent() == Some(dir))
            };
            changes.gone = (0..items.len()).filter(missing).collect();
        }
        changes
    }
}

fn is_ready(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: PathBuf,
        watcher: Watcher,
        items: Vec<Item>,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let dir = std::env::temp_dir().join(format!("qpic-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Fixture {
                watcher: Watcher::new(vec![dir.clone()]),
                items: Vec::new(),
                dir,
            }
        }

        fn write(&self, name: &str, data: &str) {
            fs::write(self.dir.join(name), data).unwrap();
        }

        /// Looks, brings the list up to date, and returns the names in it.
        fn look(&mut self) -> Vec<String> {
            let changes = self.watcher.look(&self.items, &mut None);
            for &place in changes.gone.iter().rev() {
                self.items.remove(place);
            }
            self.items.extend(changes.added);
            self.items
                .iter()
                .map(|it| it.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        }

        /// Makes the last look one from `ago`, at a folder that had been as it
        /// is now for even longer.
        fn settle(&mut self, ago: Duration) {
            let read = Instant::now().checked_sub(ago).unwrap();
            let folder = &mut self.watcher.folders[0];
            folder.stamp = Stamp::of(&folder.path);
            folder.since = read.checked_sub(COARSE_SETTLE).unwrap();
            folder.read = Some(read);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn images_come_and_go() {
        let mut f = Fixture::new("watch-changes");
        f.write("b.png", "x");
        f.write("a10.png", "x");
        f.write("a9.png", "x");
        f.write("notes.txt", "x");
        assert_eq!(f.look(), ["a9.png", "a10.png", "b.png"]);
        assert_eq!(f.look(), ["a9.png", "a10.png", "b.png"]);

        // A look right after another still sees what came in between.
        f.write("c.png", "x");
        assert_eq!(f.look(), ["a9.png", "a10.png", "b.png", "c.png"]);
        fs::remove_file(f.dir.join("a10.png")).unwrap();
        assert_eq!(f.look(), ["a9.png", "b.png", "c.png"]);

        fs::remove_dir_all(&f.dir).unwrap();
        assert!(f.look().is_empty());
        fs::create_dir(&f.dir).unwrap();
        f.write("d.png", "x");
        assert_eq!(f.look(), ["d.png"]);
    }

    #[test]
    fn a_folder_that_stays_the_same_is_only_read_now_and_then() {
        let mut f = Fixture::new("watch-idle");
        f.write("a.png", "x");
        f.look();
        f.settle(REREAD / 2);
        let read = f.watcher.folders[0].read;
        f.look();
        assert_eq!(f.watcher.folders[0].read, read);

        f.settle(REREAD);
        let read = f.watcher.folders[0].read;
        f.look();
        assert!(f.watcher.folders[0].read > read);
        assert!(!f.watcher.folders[0].silent);
    }

    #[test]
    fn a_folder_is_read_every_time_once_its_times_have_failed_to_tell() {
        let mut f = Fixture::new("watch-silent");
        f.look();
        // As if adding a file hadn't changed the folder's times.
        f.write("a.png", "x");
        f.settle(REREAD / 2);
        assert!(f.look().is_empty());
        f.settle(REREAD);
        assert_eq!(f.look(), ["a.png"]);
        f.write("b.png", "x");
        f.settle(REREAD / 2);
        assert_eq!(f.look(), ["a.png", "b.png"]);
    }

    #[test]
    fn a_file_counts_once_there_is_something_in_it() {
        let mut f = Fixture::new("watch-empty");
        // One was in the list to begin with, and the other came later.
        f.write("first.png", "");
        f.items = files::list_dir(&f.dir, SortOrder::Name).unwrap();
        assert!(f.look().is_empty());
        f.write("second.png", "");
        std::os::unix::fs::symlink("elsewhere", f.dir.join("third.png")).unwrap();
        assert!(f.look().is_empty());

        // Filling a file doesn't change the folder, so it isn't read for this.
        f.settle(REREAD / 2);
        let read = f.watcher.folders[0].read;
        f.write("second.png", "x");
        assert_eq!(f.look(), ["second.png"]);
        f.write("first.png", "x");
        assert_eq!(f.look(), ["second.png", "first.png"]);
        assert_eq!(f.watcher.folders[0].read, read);

        // In truth the folder has only been like this for a moment, and may well
        // change again at what its filesystem calls the same time.
        f.watcher.folders[0].since = Instant::now();
        f.write("elsewhere", "x");
        assert_eq!(f.look(), ["second.png", "first.png", "third.png"]);
        fs::remove_file(f.dir.join("elsewhere")).unwrap();
        assert_eq!(f.look(), ["second.png", "first.png"]);
        assert!(!f.watcher.folders[0].silent);
    }

    #[test]
    fn a_list_with_the_same_image_twice_keeps_both() {
        let mut f = Fixture::new("watch-twice");
        f.write("a.png", "x");
        f.write("b.png", "x");
        f.look();
        f.items.extend(f.items.clone());
        // An image from somewhere else is none of the watcher's business.
        f.items.push(Item::new(PathBuf::from("/nowhere/c.png")));
        f.watcher.forget();
        assert_eq!(f.look(), ["a.png", "b.png", "a.png", "b.png", "c.png"]);
        fs::remove_file(f.dir.join("a.png")).unwrap();
        assert_eq!(f.look(), ["b.png", "b.png", "c.png"]);
    }
}
