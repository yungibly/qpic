//! Runs the real viewer on a pseudo-terminal, with the test playing the
//! terminal: it answers the startup query, presses keys, and reads what
//! qpic draws and uploads.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine;

const ROWS: u16 = 40;
const COLS: u16 = 120;
/// Far longer than anything here takes, so a slow machine doesn't fail a test.
const PATIENCE: Duration = Duration::from_secs(60);
const RIGHT: &[u8] = b"\x1b[C";
const LEFT: &[u8] = b"\x1b[D";
/// What qpic ends an unfinished upload with.
const ABORT: &[u8] = b"\x1b_Gm=0,q=2;\x1b\\";
/// How qpic leaves the alternate screen on its way out.
const LEAVE: &[u8] = b"\x1b[?1049l";

#[derive(Default)]
struct Seen {
    bytes: Vec<u8>,
    /// Stop reading once this appears, leaving qpic to fill the terminal's
    /// buffer and wait, as it would on a slow connection.
    pause_at: Option<Vec<u8>>,
    paused: bool,
}

struct Shared {
    seen: Mutex<Seen>,
    changed: Condvar,
}

impl Shared {
    /// A test that fails while it holds the lock mustn't take the reader
    /// thread, or its own cleanup, down with it.
    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, seen: MutexGuard<'a, Seen>, left: Duration) -> MutexGuard<'a, Seen> {
        match self.changed.wait_timeout(seen, left) {
            Ok((seen, _)) => seen,
            Err(e) => e.into_inner().0,
        }
    }
}

struct Terminal {
    child: Child,
    keys: File,
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
    dir: PathBuf,
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count()
}

/// The status bar as last drawn. One that has only arrived in part doesn't
/// count: it may be about to say that the image is still loading.
fn status(mut seen: &[u8]) -> String {
    let start = format!("\x1b[{ROWS};1H\x1b[0;7m");
    while let Some(at) = seen
        .windows(start.len())
        .rposition(|w| w == start.as_bytes())
    {
        let rest = &seen[at + start.len()..];
        if let Some(end) = find(rest, b"\x1b[0m") {
            return String::from_utf8_lossy(&rest[..end]).into_owned();
        }
        seen = &seen[..at];
    }
    String::new()
}

/// The size of every image qpic started to upload, in order.
fn uploads(seen: &[u8]) -> Vec<(u32, u32)> {
    let text = String::from_utf8_lossy(seen);
    text.split("\x1b_Ga=t,")
        .skip(1)
        .map(|header| {
            let number = |key: &str| -> u32 {
                let at = header.find(key).unwrap() + key.len();
                let digits: String = header[at..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                digits.parse().unwrap()
            };
            (number(",s="), number(",v="))
        })
        .collect()
}

/// The last image qpic sent inline as PNG data.
fn last_png(seen: &[u8]) -> image::DynamicImage {
    let text = String::from_utf8_lossy(seen);
    let upload = text.rsplit("\x1b_Ga=t,").next().unwrap();
    assert!(upload.contains(",f=100,t=d,"), "not a PNG: {upload:.80}");
    // The first escape code's keys are cut off here. More codes carry the rest.
    let codes = std::iter::once(upload).chain(upload.split("\x1b_Gm=").skip(1));
    let base64: String = codes
        .map(|code| &code[code.find(';').unwrap() + 1..code.find('\x1b').unwrap()])
        .collect();
    let png = base64::engine::general_purpose::STANDARD
        .decode(base64)
        .unwrap();
    image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap()
}

/// The id qpic gave the image it uploaded last.
fn last_upload_id(seen: &[u8]) -> String {
    let text = String::from_utf8_lossy(seen);
    let header = text.rsplit("\x1b_Ga=t,i=").next().unwrap();
    header.chars().take_while(char::is_ascii_digit).collect()
}

/// The id of the image qpic last placed on screen.
fn shown_id(seen: &[u8]) -> String {
    let text = String::from_utf8_lossy(seen);
    let placement = text.rsplit("\x1b_Ga=p,i=").next().unwrap();
    placement.chars().take_while(char::is_ascii_digit).collect()
}

/// Where qpic told the terminal to free an image's data, if it has.
fn freed_at(seen: &[u8], id: &str) -> Option<usize> {
    find(seen, format!("\x1b_Ga=d,d=I,i={id},").as_bytes())
}

/// The temporary file qpic named in its last upload.
fn last_upload_file(seen: &[u8]) -> PathBuf {
    let text = String::from_utf8_lossy(seen);
    let named = text.rsplit(",t=t,q=1;").next().unwrap();
    let encoded = &named[..named.find('\x1b').unwrap()];
    let path = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    PathBuf::from(String::from_utf8(path).unwrap())
}

/// A folder for a test's images, emptied first.
fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qpic-viewer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes `count` plain images named 01.png, 02.png and so on. Image `n` is
/// 1200 + n pixels wide, which tells them apart in what qpic uploads.
fn plain_images(dir: &Path, count: u32) {
    for n in 1..=count {
        let img = image::RgbImage::from_pixel(1200 + n, 800, image::Rgb([n as u8 * 20, 90, 160]));
        img.save(dir.join(format!("{n:02}.png"))).unwrap();
    }
}

/// Writes an image of noise, which doesn't compress: 1300 × 1000 pixels come
/// to about five megabytes on their way to the terminal.
fn noise_image(path: &Path) {
    noise(1300, 1000).save(path).unwrap();
}

fn noise(w: u32, h: u32) -> image::RgbImage {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    image::RgbImage::from_fn(w, h, |_, _| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        image::Rgb([state as u8, (state >> 8) as u8, (state >> 16) as u8])
    })
}

impl Terminal {
    /// Starts qpic with `args` in `dir`, and answers its startup query the
    /// way a terminal without graphics would. `--mode kitty` makes qpic use
    /// graphics all the same, sent inline.
    fn start(dir: PathBuf, args: &[&str], stdin: Option<&[u8]>) -> Terminal {
        Terminal::start_configured(dir, args, stdin, "direct", false, false)
    }

    /// As `start`, with images sent by `transport`: "direct" or "file".
    fn start_with(dir: PathBuf, args: &[&str], stdin: Option<&[u8]>, transport: &str) -> Terminal {
        Terminal::start_configured(dir, args, stdin, transport, false, false)
    }

    /// As `start_with`, with prefetching on.
    fn start_with_prefetch(dir: PathBuf, args: &[&str], transport: &str) -> Terminal {
        Terminal::start_configured(dir, args, None, transport, true, false)
    }

    /// Starts qpic with explicit control over prefetching and whether the
    /// simulated terminal advertises Kitty + `f=100` PNG support.
    fn start_configured(
        dir: PathBuf,
        args: &[&str],
        stdin: Option<&[u8]>,
        transport: &str,
        prefetch: bool,
        reply_png: bool,
    ) -> Terminal {
        let size = libc::winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: COLS * 10,
            ws_ypixel: ROWS * 20,
        };
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills in the two descriptors and reads the size.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &size as *const libc::winsize as *mut libc::winsize,
            )
        };
        assert_eq!(opened, 0, "openpty failed");
        // SAFETY: both descriptors are open and owned by nothing else.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

        let mut command = Command::new(env!("CARGO_BIN_EXE_qpic"));
        command
            .args(args)
            .current_dir(&dir)
            .env_clear()
            .env("TERM", "xterm-256color")
            .env("QPIC_TRANSPORT", transport)
            .stdin(match stdin {
                Some(_) => Stdio::piped(),
                None => Stdio::from(slave.try_clone().unwrap()),
            })
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        if !prefetch {
            command.env("QPIC_PREFETCH", "0");
        }
        // SAFETY: the closure only makes system calls. It gives the child its
        // own session with the pseudo-terminal, now its standard error, as the
        // controlling terminal, which is what /dev/tty then opens.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(2, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        if let Some(list) = stdin {
            child.stdin.take().unwrap().write_all(list).unwrap();
        }

        let shared = Arc::new(Shared {
            seen: Mutex::new(Seen::default()),
            changed: Condvar::new(),
        });
        let keys = File::from(master.try_clone().unwrap());
        let mut output = File::from(master);
        let theirs = shared.clone();
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                {
                    let mut seen = theirs.seen();
                    while seen.paused {
                        seen = theirs.wait(seen, PATIENCE);
                    }
                }
                // Reading fails or returns nothing once qpic has exited.
                let n = match output.read(&mut buf) {
                    Ok(n) if n > 0 => n,
                    _ => break,
                };
                let mut seen = theirs.seen();
                seen.bytes.extend_from_slice(&buf[..n]);
                if let Some(pattern) = &seen.pause_at
                    && find(&seen.bytes, pattern).is_some()
                {
                    seen.pause_at = None;
                    seen.paused = true;
                }
                theirs.changed.notify_all();
            }
        });

        let mut terminal = Terminal {
            child,
            keys,
            shared,
            reader: Some(reader),
            dir,
        };
        terminal.wait_for("the startup query", |seen| find(seen, b"\x1b[c").is_some());
        if reply_png {
            let seen = terminal.seen();
            let text = String::from_utf8_lossy(&seen);
            let mut reply = String::new();
            for part in text.split("\x1b_Gi=").skip(1) {
                let id: String = part.chars().take_while(char::is_ascii_digit).collect();
                if part.contains(",a=q,t=d,f=24;") || part.contains(",a=q,t=d,f=100;") {
                    reply.push_str(&format!("\x1b_Gi={id};OK\x1b\\"));
                }
            }
            reply.push_str("\x1b[?62;c");
            terminal.press(reply.as_bytes());
        } else {
            terminal.press(b"\x1b[?62;c");
        }
        terminal
    }

    fn press(&mut self, keys: &[u8]) {
        self.keys.write_all(keys).unwrap();
    }

    /// Waits until what qpic has written so far satisfies `done`.
    fn wait_for(&self, what: &str, done: impl Fn(&[u8]) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        let mut seen = self.shared.seen();
        while !done(&seen.bytes) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let bytes = seen.bytes.clone();
                drop(seen);
                let tail = bytes.len().saturating_sub(600);
                panic!(
                    "never saw {what}. The status bar was {:?}, and the output ended with {:?}",
                    status(&bytes),
                    String::from_utf8_lossy(&bytes[tail..])
                );
            }
            seen = self.shared.wait(seen, left);
        }
    }

    /// Waits for the status bar to name an image with its size, which it does
    /// once that image is on screen in full.
    fn wait_for_image(&self, name: &str) {
        self.wait_for(&format!("{name} on screen"), |seen| {
            let bar = status(seen);
            bar.contains(name) && bar.contains('×') && !bar.contains("loading")
        });
    }

    fn seen(&self) -> Vec<u8> {
        self.shared.seen().bytes.clone()
    }

    fn pause_at(&self, pattern: &[u8]) {
        self.shared.seen().pause_at = Some(pattern.to_vec());
    }

    fn wait_until_paused(&self) {
        let deadline = Instant::now() + PATIENCE;
        let mut seen = self.shared.seen();
        while !seen.paused {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                drop(seen);
                panic!("the output never reached the pause point");
            }
            seen = self.shared.wait(seen, left);
        }
    }

    fn resume(&self) {
        self.shared.seen().paused = false;
        self.shared.changed.notify_all();
    }

    /// Waits for qpic to exit, and returns how it went and all it wrote.
    fn finish(mut self) -> (ExitStatus, Vec<u8>) {
        let deadline = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "qpic didn't exit");
            std::thread::sleep(Duration::from_millis(5));
        };
        // Closing our end too lets the reader see the end of the output.
        drop(std::mem::replace(
            &mut self.keys,
            File::open("/dev/null").unwrap(),
        ));
        self.reader.take().unwrap().join().unwrap();
        (status, self.seen())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // A test that failed leaves qpic running. Asked to stop, it removes
        // its temporary files, which killing it outright would leave behind.
        // It may be waiting for its output to be read, so that goes on.
        self.resume();
        if matches!(self.child.try_wait(), Ok(None)) {
            // SAFETY: the process is our child, and it hasn't been waited for.
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn keys_in_quick_succession_load_only_the_image_they_end_on() {
    let dir = folder("burst");
    plain_images(&dir, 8);
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);
    term.wait_for_image("01.png");

    // Six presses arrive together, as they do when a key is held down.
    term.press(&RIGHT.repeat(6));
    term.wait_for("the last image named while it loads", |seen| {
        let bar = status(seen);
        bar.contains("07.png") && bar.contains("7/8") && bar.contains("loading")
    });
    term.wait_for_image("07.png");
    assert_eq!(uploads(&term.seen()), [(1201, 800), (1207, 800)]);

    term.press(b"q");
    let (exit, seen) = term.finish();
    assert!(exit.success());
    assert!(seen.ends_with(LEAVE));
}

#[test]
fn keys_one_at_a_time_load_each_image_and_going_back_reuses_it() {
    let dir = folder("steps");
    plain_images(&dir, 4);
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);
    term.wait_for_image("01.png");
    for name in ["02.png", "03.png"] {
        term.press(RIGHT);
        term.wait_for_image(name);
    }
    let three = [(1201, 800), (1202, 800), (1203, 800)];
    assert_eq!(uploads(&term.seen()), three);

    // The terminal still has the second image, so only its placement is sent.
    term.press(LEFT);
    term.wait_for_image("02.png");
    assert_eq!(uploads(&term.seen()), three);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_key_ends_an_upload_under_way() {
    let dir = folder("interrupt");
    noise_image(&dir.join("01.bmp"));
    plain_images(&dir, 2);
    std::fs::remove_file(dir.join("01.png")).unwrap();
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);

    // Stop reading as the full image starts to arrive. qpic fills the
    // terminal's buffer and has to wait, megabytes short of the end.
    let full = b",s=1300,v=1000,";
    term.pause_at(full);
    term.wait_until_paused();
    term.press(RIGHT);
    term.resume();
    term.wait_for_image("02.png");

    let seen = term.seen();
    assert_eq!(uploads(&seen), [(512, 394), (1300, 1000), (1202, 800)]);
    let start = find(&seen, full).unwrap();
    let sent = find(&seen[start..], ABORT).expect("the upload should have been ended early");
    assert!(
        sent < 1_000_000,
        "{sent} bytes of the image went out after its upload began"
    );

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn quitting_ends_an_upload_under_way_and_restores_the_terminal() {
    let dir = folder("quit");
    noise_image(&dir.join("01.bmp"));
    let mut term = Terminal::start(dir, &["--mode", "kitty", "01.bmp"], None);
    term.pause_at(b",s=1300,v=1000,");
    term.wait_until_paused();
    term.press(b"q");
    term.resume();
    let (exit, seen) = term.finish();
    assert!(exit.success());
    assert_eq!(count(&seen, ABORT), 1);
    assert!(seen.ends_with(LEAVE));
}

#[test]
fn a_file_that_is_not_an_image_says_so_and_the_next_one_still_opens() {
    let dir = folder("broken");
    plain_images(&dir, 3);
    std::fs::write(dir.join("02.png"), b"not an image").unwrap();
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);
    term.wait_for_image("01.png");

    term.press(RIGHT);
    term.wait_for("the error", |seen| {
        status(seen).contains("02.png   can't open") && find(seen, b"Can't open 02.png").is_some()
    });
    term.press(RIGHT);
    term.wait_for_image("03.png");
    assert_eq!(uploads(&term.seen()), [(1201, 800), (1203, 800)]);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn half_blocks_load_the_same_way() {
    let dir = folder("blocks");
    plain_images(&dir, 6);
    let mut term = Terminal::start(dir, &["--mode", "blocks", "."], None);
    term.wait_for_image("01.png");
    term.press(&RIGHT.repeat(4));
    term.wait_for_image("05.png");
    term.press(LEFT);
    term.wait_for_image("04.png");
    let seen = term.seen();
    assert!(uploads(&seen).is_empty());
    assert!(find(&seen, "▀".as_bytes()).is_some() || find(&seen, b"\x1b[48;5;").is_some());

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_list_on_standard_input_opens_in_its_order() {
    let dir = folder("list");
    plain_images(&dir, 3);
    let list = b"03.png\ngone.png\n01.png\n";
    let mut term = Terminal::start(dir, &["--mode", "kitty", "-"], Some(list));
    term.wait_for_image("03.png");
    assert!(status(&term.seen()).contains("1/2"));
    term.press(RIGHT);
    term.wait_for_image("01.png");
    assert_eq!(uploads(&term.seen()), [(1203, 800), (1201, 800)]);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn coming_straight_back_to_a_previewed_image_sends_only_the_rest() {
    let dir = folder("back");
    noise_image(&dir.join("01.bmp"));
    plain_images(&dir, 2);
    std::fs::remove_file(dir.join("01.png")).unwrap();
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);
    term.pause_at(b",s=1300,v=1000,");
    term.wait_until_paused();

    // Away and back before the other image has loaded: the preview is still
    // on screen, so only the full image is sent again.
    term.press(&[RIGHT, LEFT].concat());
    term.resume();
    term.wait_for_image("01.bmp");
    let seen = term.seen();
    assert_eq!(uploads(&seen), [(512, 394), (1300, 1000), (1300, 1000)]);
    assert_eq!(count(&seen, ABORT), 1);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn escape_quits_at_rest_and_during_an_upload() {
    let dir = folder("escape-rest");
    plain_images(&dir, 1);
    let mut term = Terminal::start(dir, &["--mode", "kitty", "01.png"], None);
    term.wait_for_image("01.png");
    term.press(b"\x1b");
    let (exit, seen) = term.finish();
    assert!(exit.success());
    assert!(seen.ends_with(LEAVE));

    let dir = folder("escape-upload");
    noise_image(&dir.join("01.bmp"));
    let mut term = Terminal::start(dir, &["--mode", "kitty", "01.bmp"], None);
    term.pause_at(b",s=1300,v=1000,");
    term.wait_until_paused();
    // Esc only counts as a key once nothing has followed it for a moment,
    // and the upload may well finish in that time, so it needn't be cut short.
    term.press(b"\x1b");
    term.resume();
    let (exit, seen) = term.finish();
    assert!(exit.success());
    assert!(seen.ends_with(LEAVE));
}

#[test]
fn a_temporary_file_carries_the_image_when_asked() {
    let dir = folder("file");
    plain_images(&dir, 2);
    let mut term = Terminal::start_with(dir, &["--mode", "kitty", "."], None, "file");
    term.wait_for_image("01.png");
    let seen = term.seen();
    assert_eq!(uploads(&seen), [(1201, 800)]);
    // The file holds the pixels as they are: three bytes each.
    let first = last_upload_file(&seen);
    assert_eq!(std::fs::metadata(&first).unwrap().len(), 1201 * 800 * 3);

    term.press(RIGHT);
    term.wait_for_image("02.png");
    let second = last_upload_file(&term.seen());
    assert_ne!(first, second);
    assert_eq!(std::fs::metadata(&second).unwrap().len(), 1202 * 800 * 3);

    // A terminal deletes each file as it reads it. This one never did, so
    // qpic cleans up after it.
    term.press(b"q");
    assert!(term.finish().0.success());
    assert!(!first.exists() && !second.exists());
}

#[test]
fn an_image_the_terminal_refuses_is_sent_again_and_then_reported() {
    let dir = folder("refused");
    plain_images(&dir, 1);
    let mut term = Terminal::start(dir, &["--mode", "kitty", "01.png"], None);
    term.wait_for_image("01.png");
    let refuse = |term: &mut Terminal| {
        let id = last_upload_id(&term.seen());
        term.press(format!("\x1b_Gi={id};ENOMEM:too big\x1b\\").as_bytes());
    };
    for sent_again in 1..=3 {
        refuse(&mut term);
        term.wait_for("the image sent again", |seen| {
            uploads(seen).len() == sent_again + 1
        });
        term.wait_for_image("01.png");
    }
    // After three tries qpic says what the terminal said.
    refuse(&mut term);
    term.wait_for("the refusal in the status bar", |seen| {
        status(seen).contains("terminal: ENOMEM:too big")
    });
    assert_eq!(uploads(&term.seen()).len(), 4);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_picture_the_terminal_lost_while_another_loads_is_not_sent_again() {
    let dir = folder("lost");
    plain_images(&dir, 1);
    noise_image(&dir.join("02.bmp"));
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);
    term.wait_for_image("01.png");
    let first = last_upload_id(&term.seen());

    // The first picture is still up while the second one's preview arrives.
    term.pause_at(b",s=512,v=394,");
    term.press(RIGHT);
    term.wait_until_paused();
    term.press(format!("\x1b_Gi={first};ENOENT:gone\x1b\\").as_bytes());
    term.resume();
    term.wait_for_image("02.bmp");

    let seen = term.seen();
    assert_eq!(uploads(&seen), [(1201, 800), (512, 394), (1300, 1000)]);
    assert!(freed_at(&seen, &first).is_some());

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_picture_makes_way_early_when_the_terminal_is_short_of_room() {
    let dir = folder("room");
    for n in 1..=2 {
        let img = image::RgbImage::from_pixel(1800 + n, 1300, image::Rgb([40, 90, 30 * n as u8]));
        img.save(dir.join(format!("{n:02}.png"))).unwrap();
    }
    // Temporary files come without previews, so a picture stays on screen
    // right up to the upload that replaces it.
    let mut term = Terminal::start_with(dir, &["--mode", "kitty", "."], None, "file");
    term.wait_for_image("01.png");

    // Each refusal makes qpic assume the terminal has a quarter less room,
    // and it sends an image again up to three times.
    let refuse = |term: &mut Terminal, name: &str| {
        let seen = term.seen();
        let sent = uploads(&seen).len();
        let id = shown_id(&seen);
        term.press(format!("\x1b_Gi={id};ENOMEM:full\x1b\\").as_bytes());
        // The status bar may not have got to say that it is loading, so what
        // counts is that the new one is on screen.
        term.wait_for("the image sent again", |seen| {
            uploads(seen).len() == sent + 1 && shown_id(seen) != id
        });
        term.wait_for_image(name);
    };
    for _ in 0..3 {
        refuse(&mut term, "01.png");
    }
    term.press(RIGHT);
    term.wait_for_image("02.png");
    for _ in 0..3 {
        refuse(&mut term, "02.png");
    }
    // The terminal still has the first image. A seventh refusal there brings
    // the room qpic assumes down to 16 MiB, less than the two images take
    // together.
    let sent = uploads(&term.seen()).len();
    term.press(LEFT);
    term.wait_for_image("01.png");
    assert_eq!(uploads(&term.seen()).len(), sent);
    refuse(&mut term, "01.png");
    let before = term.seen().len();
    let leaving = shown_id(&term.seen());

    // Now the picture on screen has to be freed before the next one is sent,
    // where it would otherwise stay up until that one could be shown.
    term.press(RIGHT);
    term.wait_for_image("02.png");
    let seen = term.seen();
    let arriving = last_upload_id(&seen);
    let freed = freed_at(&seen[before..], &leaving).expect("the old picture should be freed");
    let header = format!("\x1b_Ga=t,i={arriving},");
    let upload = find(&seen[before..], header.as_bytes()).unwrap();
    assert!(freed < upload, "freed at {freed}, upload began at {upload}");

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn an_image_that_changed_while_on_screen_loads_again() {
    let dir = folder("changed");
    plain_images(&dir, 2);
    let mut term = Terminal::start(dir.clone(), &["--mode", "kitty", "."], None);
    term.wait_for_image("01.png");

    // The file is written again, wider, and dated later so that even a
    // coarse clock shows the change.
    let path = dir.join("01.png");
    let img = image::RgbImage::from_pixel(1250, 800, image::Rgb([200, 40, 40]));
    img.save(&path).unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(5);
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(later).unwrap();
    drop(file);

    // Away and straight back: the old picture never leaves the screen.
    term.press(&[RIGHT, LEFT].concat());
    term.wait_for("the image as it is now", |seen| {
        let bar = status(seen);
        bar.contains("01.png   1250×800") && !bar.contains("loading")
    });
    assert_eq!(uploads(&term.seen()), [(1201, 800), (1250, 800)]);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn png_passthrough_sends_format_100_when_terminal_supports_it() {
    let dir = folder("png-pass");
    plain_images(&dir, 1);
    let mut term = Terminal::start_configured(dir, &["."], None, "direct", false, true);
    term.wait_for_image("01.png");
    let seen = term.seen();
    let text = String::from_utf8_lossy(&seen);
    assert!(
        text.contains(",f=100,t=d,q=1,"),
        "expected f=100 PNG upload in {text:?}"
    );
    assert_eq!(count(&seen, b"\x1b_Ga=t,"), 1);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_jpeg_goes_out_as_a_lossless_png_when_the_terminal_takes_one() {
    let dir = folder("jpeg-as-png");
    let path = dir.join("photo.jpg");
    let img = image::RgbImage::from_fn(1101, 801, |x, y| {
        image::Rgb([(x / 4) as u8, (y / 3) as u8, (x * y / 900) as u8])
    });
    img.save(&path).unwrap();
    let pixels = image::open(&path).unwrap();

    let mut term = Terminal::start_configured(dir, &["."], None, "direct", false, true);
    term.wait_for_image("photo.jpg");
    let seen = term.seen();
    assert_eq!(count(&seen, b"\x1b_Ga=t,"), 1);
    let sent = last_png(&seen);
    assert_eq!((sent.width(), sent.height()), (1101, 801));
    assert!(sent == pixels, "the pixels changed on their way");

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_terminal_that_refuses_png_data_gets_compressed_pixels() {
    let dir = folder("jpeg-as-pixels");
    let img = image::RgbImage::from_pixel(1101, 801, image::Rgb([90, 40, 160]));
    img.save(dir.join("photo.jpg")).unwrap();
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);
    term.wait_for_image("photo.jpg");
    let seen = term.seen();
    assert_eq!(uploads(&seen), [(1101, 801)]);
    assert_eq!(count(&seen, b",f=24,s=1101,v=801,o=z,t=d,"), 1);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn idle_prefetch_preuploads_next_image_so_switching_is_instant() {
    let dir = folder("prefetch");
    plain_images(&dir, 3);
    let mut term =
        Terminal::start_configured(dir, &["--mode", "kitty", "."], None, "direct", true, false);
    term.wait_for_image("01.png");
    // While 01.png stays on screen, 02.png uploads silently in the background.
    term.wait_for("02.png prefetched into terminal cache", |seen| {
        uploads(seen).contains(&(1202, 800))
    });
    assert!(status(&term.seen()).contains("01.png"));
    let before = uploads(&term.seen()).len();

    // Switching to 02.png reuses the prefetched upload without sending it again.
    term.press(RIGHT);
    term.wait_for_image("02.png");
    let after = uploads(&term.seen());
    assert_eq!(
        after.iter().filter(|&&d| d == (1202, 800)).count(),
        1,
        "02.png should only have been uploaded once (before={before}, after={after:?})"
    );

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn lazy_screen_fit_upgrades_to_full_resolution_on_zoom() {
    let dir = folder("lazy-zoom");
    let img = image::RgbImage::from_pixel(3600, 2400, image::Rgb([30, 120, 200]));
    img.save(dir.join("big.png")).unwrap();
    let mut term = Terminal::start(dir, &["--mode", "kitty", "big.png"], None);
    term.wait_for_image("big.png");

    // Initial upload is screen-fitted rather than the full 3600×2400.
    let initial = uploads(&term.seen());
    assert!(
        !initial.contains(&(3600, 2400)),
        "expected lazy screen-fit first, got {initial:?}"
    );
    assert!(initial.last().unwrap().0 <= 2400);

    // Zooming to 100% triggers the full-resolution upload.
    term.press(b"1");
    term.wait_for("full resolution upload after zoom", |seen| {
        uploads(seen).contains(&(3600, 2400))
    });
    term.wait_for_image("big.png");

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn oversized_tall_screenshot_loads_cropped_region_on_zoom() {
    let dir = folder("tall-crop");
    let img = image::RgbImage::from_pixel(1200, 5000, image::Rgb([60, 140, 80]));
    img.save(dir.join("tall.png")).unwrap();
    let mut term = Terminal::start(dir, &["--mode", "kitty", "tall.png"], None);
    term.wait_for_image("tall.png");
    let initial = uploads(&term.seen());
    let overview_w = initial.last().unwrap().0;
    assert!(
        overview_w < 1200,
        "expected downscaled overview, got {initial:?}"
    );

    // Zooming to 100% loads a 1:1 native-width cropped tile (1200px wide).
    term.press(b"1");
    term.wait_for("native-width cropped region upload", |seen| {
        uploads(seen).iter().any(|&(w, _)| w == 1200)
    });
    term.wait_for_image("tall.png");

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn zooming_sends_what_is_visible_first_and_room_to_pan_once_idle() {
    let dir = folder("zoom-visible");
    let img = image::RgbImage::from_pixel(1200, 5000, image::Rgb([60, 140, 80]));
    img.save(dir.join("tall.png")).unwrap();
    let mut term = Terminal::start_configured(
        dir,
        &["--mode", "kitty", "tall.png"],
        None,
        "direct",
        true,
        false,
    );
    term.wait_for_image("tall.png");
    term.press(b"1");
    // The window is 1200 × 780 pixels. Those are there first with a little to
    // spare, and then a larger part, all without another key.
    term.wait_for("the visible part, then more of it", |seen| {
        let crops: Vec<u32> = uploads(seen)
            .iter()
            .filter(|&&(w, _)| w == 1200)
            .map(|&(_, h)| h)
            .collect();
        crops.len() == 2 && (800..900).contains(&crops[0]) && crops[1] > 1500
    });
    // The larger part takes the place of the first one.
    term.wait_for("the larger part on screen", |seen| {
        shown_id(seen) == last_upload_id(seen)
    });
    term.wait_for_image("tall.png");

    // There is room to pan now, so that sends nothing.
    let before = uploads(&term.seen()).len();
    let shown = shown_id(&term.seen());
    let placed = count(&term.seen(), b"\x1b_Ga=p,");
    term.press(b"\x1b[B");
    term.wait_for("the picture moved", |seen| {
        count(seen, b"\x1b_Ga=p,") > placed
    });
    assert_eq!(shown_id(&term.seen()), shown);
    assert_eq!(uploads(&term.seen()).len(), before);

    term.press(b"q");
    assert!(term.finish().0.success());
}

/// Writes an image that is large enough to be shown at a lower resolution at
/// first, with enough noise in the middle for sending that to take a moment.
fn wide_image(path: &Path) {
    let mut img = image::RgbImage::from_pixel(3600, 2600, image::Rgb([60, 140, 80]));
    image::imageops::replace(&mut img, &noise(400, 400), 1600, 1100);
    img.save(path).unwrap();
}

#[test]
fn looking_around_a_zoomed_image_costs_little_more_than_sending_it_once() {
    let dir = folder("zoom-around");
    wide_image(&dir.join("wide.bmp"));
    let args = ["--mode", "kitty", "wide.bmp"];
    let mut term = Terminal::start_with_prefetch(dir, &args, "direct");
    term.wait_for_image("wide.bmp");
    let zoomed = uploads(&term.seen()).len();
    term.press(b"1");
    term.wait_for("the visible part", |seen| uploads(seen).len() > zoomed);

    // Moving on every time something new arrives, or after a moment.
    for key in [b"l", b"j", b"h", b"h", b"k", b"k", b"l", b"l"].repeat(3) {
        term.press(key);
        std::thread::sleep(Duration::from_millis(300));
    }
    term.wait_for("all of the image", |seen| {
        uploads(seen).last() == Some(&(3600, 2600)) && !status(seen).contains("loading")
    });
    let seen = term.seen();
    let sent = &uploads(&seen)[zoomed..];
    let pixels: u32 = sent.iter().map(|(w, h)| w * h).sum();
    assert!(pixels <= 3600 * 2600 * 5 / 2, "{sent:?}");

    // After that nothing has to be sent any more.
    let before = uploads(&seen).len();
    let placed = placements(&seen);
    term.press(b"llll");
    term.wait_for("the picture moved", |seen| placements(seen) > placed);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(uploads(&term.seen()).len(), before);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_neighbor_the_terminal_refuses_is_not_sent_again() {
    let dir = folder("prefetch-refused");
    plain_images(&dir, 2);
    let mut term = Terminal::start_with_prefetch(dir, &["--mode", "kitty", "."], "direct");
    term.wait_for("the next image sent ahead", |seen| {
        uploads(seen) == [(1201, 800), (1202, 800)] && status(seen).contains("01.png")
    });
    // Its data is all there before the terminal says anything about it.
    std::thread::sleep(Duration::from_millis(300));
    let id = last_upload_id(&term.seen());
    term.press(format!("\x1b_Gi={id};EBADPNG:bad\x1b\\").as_bytes());
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(uploads(&term.seen()).len(), 2);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_picture_put_up_zoomed_in_gets_sharp_on_its_own() {
    let dir = folder("zoom-returned");
    for n in 1..=2 {
        wide_image(&dir.join(format!("{n:02}.bmp")));
    }
    let mut term = Terminal::start_with_prefetch(dir, &["--mode", "kitty", "."], "direct");
    term.wait_for("the next image sent ahead", |seen| {
        uploads(seen).iter().filter(|&&(w, _)| w > 2000).count() == 2
    });
    std::thread::sleep(Duration::from_millis(300));
    let before = uploads(&term.seen()).len();
    // The next image keeps the zoom, for which what was sent ahead won't do.
    term.press(b"z1n");
    term.wait_for("the visible part of the next image", |seen| {
        status(seen).contains("02.bmp")
            && matches!(
                uploads(seen)[before..],
                [.., (1300..1400, 850..900)] | [.., (3600, 2600)]
            )
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn moving_on_while_the_visible_part_uploads_gets_what_is_visible_then() {
    let dir = folder("zoom-moving");
    wide_image(&dir.join("wide.bmp"));
    let args = ["--mode", "kitty", "wide.bmp"];
    let mut term = Terminal::start_with_prefetch(dir, &args, "direct");
    term.wait_for_image("wide.bmp");

    // It moves out of the part being sent, which is a tenth larger than the
    // window's 1200 × 780 pixels.
    let visible = |&(w, h): &(u32, u32)| (1300..1400).contains(&w) && (850..900).contains(&h);
    term.pause_at(b",s=13");
    term.press(b"1");
    term.wait_until_paused();
    term.press(b"llll");
    term.resume();
    term.wait_for("the part that is visible now, then more of it", |seen| {
        let sent = uploads(seen);
        let parts = sent.iter().filter(|size| visible(size)).count();
        parts == 2 && sent.last().is_some_and(|&(w, _)| w > 1400)
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn zooming_into_a_file_that_has_changed_loads_all_of_it_again() {
    let dir = folder("zoom-changed");
    let path = dir.join("a.bmp");
    let save = |color, age| {
        let img = image::RgbImage::from_pixel(3600, 2600, image::Rgb(color));
        img.save(&path).unwrap();
        let time = std::time::SystemTime::now() - Duration::from_secs(age);
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(time).unwrap();
    };
    save([200, 30, 30], 60);
    let args = ["--mode", "kitty", "a.bmp"];
    let mut term = Terminal::start_with_prefetch(dir.clone(), &args, "direct");
    term.wait_for_image("a.bmp");
    let whole = *uploads(&term.seen()).last().unwrap();
    let before = uploads(&term.seen()).len();

    save([30, 30, 200], 30);
    term.press(b"1");
    term.wait_for("the new picture, then the visible part of it", |seen| {
        matches!(uploads(seen)[before..], [again, (1300..1400, 850..900), ..] if again == whole)
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn neighbors_that_do_not_fit_are_not_sent_in_turns() {
    let dir = folder("prefetch-room");
    // The terminal has room for three of them.
    for n in 1..=5 {
        let img = image::RgbImage::from_pixel(2900 + n, 2900, image::Rgb([n as u8 * 20, 90, 160]));
        img.save(dir.join(format!("{n:02}.bmp"))).unwrap();
    }
    let mut term = Terminal::start_with_prefetch(dir, &["--mode", "kitty", "."], "file");
    let three = [(2901, 2900), (2902, 2900), (2903, 2900)];
    term.wait_for("two neighbors sent ahead", |seen| uploads(seen) == three);
    // Long enough to send several more.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(uploads(&term.seen()), three);

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn prefetching_goes_on_after_a_jump_leaves_a_prepared_neighbor_behind() {
    let dir = folder("prefetch-left");
    plain_images(&dir, 5);
    // This one takes more than the terminal's buffer, so it can be held up.
    let mut last = image::RgbImage::from_pixel(1206, 800, image::Rgb([60, 140, 80]));
    image::imageops::replace(&mut last, &noise(400, 400), 400, 200);
    last.save(dir.join("06.png")).unwrap();
    let mut term = Terminal::start_with_prefetch(dir, &["--mode", "kitty", "."], "direct");
    term.wait_for_image("01.png");
    // By the time of the jump the third image is prepared, but not sent, as
    // that waits for a pause between keys. It is no neighbor of the last one.
    term.press(RIGHT);
    term.wait_for_image("02.png");
    std::thread::sleep(Duration::from_millis(100));
    term.pause_at(b",s=1206,");
    term.press(b"G");
    term.wait_until_paused();
    // The pause has been long enough by the time the image is there.
    std::thread::sleep(Duration::from_millis(400));
    term.resume();
    term.wait_for_image("06.png");
    term.wait_for("the image before it prefetched", |seen| {
        uploads(seen).contains(&(1205, 800))
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn reloading_the_grid_reads_the_files_again() {
    let dir = folder("grid-reload");
    let path = dir.join("a.bmp");
    // A file can change with neither its size nor its time showing it.
    let time = std::time::SystemTime::now() - Duration::from_secs(60);
    let save = |color| {
        let img = image::RgbImage::from_pixel(400, 300, image::Rgb(color));
        img.save(&path).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(time).unwrap();
    };
    save([200, 30, 30]);
    let args = ["--mode", "kitty", "--grid", "."];
    let mut term = Terminal::start_with(dir.clone(), &args, None, "file");
    let shows = |seen: &[u8], rows: usize, color: [u8; 3]| {
        uploads(seen).len() == rows
            && placements(seen) >= rows
            && std::fs::read(last_upload_file(seen))
                .is_ok_and(|strip| strip.as_chunks::<3>().0.contains(&color))
    };
    term.wait_for("the thumbnail", |seen| shows(seen, 1, [200, 30, 30]));

    save([30, 30, 200]);
    term.press(b"r");
    term.wait_for("the new thumbnail", |seen| shows(seen, 2, [30, 30, 200]));

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn prefetching_goes_on_after_a_jump_interrupts_it() {
    let dir = folder("prefetch-jump");
    // Large enough that the jump comes while a neighbor is being prepared.
    for n in 1..=6 {
        let img = image::RgbImage::from_pixel(1500 + n, 1500, image::Rgb([n as u8 * 20, 90, 160]));
        img.save(dir.join(format!("{n:02}.bmp"))).unwrap();
    }
    let mut term = Terminal::start_with_prefetch(dir, &["--mode", "kitty", "."], "file");
    term.wait_for_image("01.bmp");
    term.press(b"G");
    term.wait_for_image("06.bmp");
    // The neighbors of the last image are the first, the second and the fifth.
    term.wait_for("the image before it prefetched", |seen| {
        uploads(seen).contains(&(1505, 1500))
    });
    assert!(status(&term.seen()).contains("06.bmp"));

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn grid_contact_sheet_navigates_opens_and_returns_with_escape() {
    let dir = folder("grid-view");
    plain_images(&dir, 6);
    let mut term = Terminal::start(dir, &["--mode", "kitty", "--grid", "."], None);
    // Six images in a 3×2 grid upload only two row strips, not six full images.
    term.wait_for("both grid rows uploaded", |seen| {
        status(seen).contains("01.png") && status(seen).contains("grid") && uploads(seen).len() >= 2
    });
    let strips = uploads(&term.seen()).len();
    assert_eq!(strips, 2, "expected 2 composited row strips for 6 images");

    // Moving selection inside the grid updates text labels without uploading again.
    term.press(RIGHT);
    term.wait_for("02.png selected in grid", |seen| {
        status(seen).contains("02.png") && status(seen).contains("2/6")
    });
    assert_eq!(uploads(&term.seen()).len(), strips);

    // Enter opens the selected tile in single view, and Esc returns to the grid.
    term.press(b"\r");
    term.wait_for_image("02.png");
    assert!(uploads(&term.seen()).contains(&(1202, 800)));

    term.press(b"\x1b");
    term.wait_for("returned to grid view", |seen| {
        status(seen).contains("02.png") && status(seen).contains("grid")
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn zoom_lock_preserves_zoom_across_images_and_zero_resets() {
    let dir = folder("zoom-lock");
    for n in 1..=2 {
        let img = image::RgbImage::from_pixel(2000, 1200, image::Rgb([n * 40, 80, 120]));
        img.save(dir.join(format!("{n:02}.png"))).unwrap();
    }
    let mut term = Terminal::start(dir, &["--mode", "kitty", "."], None);
    term.wait_for_image("01.png");

    // Jump to 100% zoom and lock it.
    term.press(b"1z");
    term.wait_for("100% zoom locked", |seen| {
        let bar = status(seen);
        bar.contains("01.png") && bar.contains("100%") && bar.contains("[lock]")
    });

    // Next image preserves 100% zoom instead of resetting to fit (~60%).
    term.press(b"n");
    term.wait_for("02.png opened at 100% zoom", |seen| {
        let bar = status(seen);
        bar.contains("02.png")
            && bar.contains("100%")
            && bar.contains("[lock]")
            && !bar.contains("loading")
    });

    // Pressing 0 resets back to fit.
    term.press(b"0");
    term.wait_for("zoom reset to fit", |seen| {
        let bar = status(seen);
        bar.contains("02.png") && bar.contains("60%")
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn yank_copies_path_via_osc52_and_reload_reloads_modified_file() {
    let dir = folder("yank-reload");
    plain_images(&dir, 1);
    let path = dir.join("01.png");
    let mut term = Terminal::start(dir.clone(), &["--mode", "kitty", "01.png"], None);
    term.wait_for_image("01.png");

    term.press(b"y");
    let abs = std::fs::canonicalize(&path).unwrap();
    let expected = format!(
        "\x1b]52;c;{}\x1b\\",
        base64::engine::general_purpose::STANDARD.encode(abs.to_string_lossy().as_bytes())
    );
    term.wait_for("OSC 52 clipboard sequence", |seen| {
        find(seen, expected.as_bytes()).is_some() && status(seen).contains("copied path")
    });

    // Overwrite 01.png with a wider image and press r to reload in place.
    let img = image::RgbImage::from_pixel(1280, 800, image::Rgb([180, 50, 50]));
    img.save(&path).unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(5);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(later)
        .unwrap();
    term.press(b"r");
    term.wait_for("reloaded 1280x800 image", |seen| {
        let bar = status(seen);
        bar.contains("01.png   1280×800") && !bar.contains("loading")
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn captions_and_duplicate_names_show_in_status_bar() {
    let dir = folder("captions");
    std::fs::create_dir_all(dir.join("before")).unwrap();
    std::fs::create_dir_all(dir.join("after")).unwrap();
    let img = image::RgbImage::from_pixel(400, 300, image::Rgb([40, 100, 180]));
    img.save(dir.join("before/login.png")).unwrap();
    img.save(dir.join("after/login.png")).unwrap();

    let list = b"before/login.png\tBefore header fix\nafter/login.png\tAfter header fix\n";
    let mut term = Terminal::start(dir, &["--mode", "kitty", "-"], Some(list));
    term.wait_for("disambiguated name and caption", |seen| {
        let bar = status(seen);
        bar.contains("before/login.png") && bar.contains("Before header fix") && bar.contains('×')
    });

    term.press(RIGHT);
    term.wait_for("second disambiguated name and caption", |seen| {
        let bar = status(seen);
        bar.contains("after/login.png") && bar.contains("After header fix") && bar.contains('×')
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn sort_flag_and_key_reorder_images() {
    let dir = folder("sort");
    plain_images(&dir, 2);
    let base = std::time::SystemTime::now();
    File::options()
        .write(true)
        .open(dir.join("01.png"))
        .unwrap()
        .set_modified(base)
        .unwrap();
    File::options()
        .write(true)
        .open(dir.join("02.png"))
        .unwrap()
        .set_modified(base + Duration::from_secs(10))
        .unwrap();

    let mut term = Terminal::start(dir, &["--mode", "kitty", "--sort", "newest", "."], None);
    term.wait_for_image("02.png");
    assert!(status(&term.seen()).contains("1/2"));

    // Cycling sort moves newest -> oldest while keeping 02.png selected (now 2/2).
    term.press(b"s");
    term.wait_for("re-sorted to oldest", |seen| {
        let bar = status(seen);
        bar.contains("02.png") && bar.contains("2/2") && bar.contains("sorted: oldest")
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn follow_starts_on_empty_dir_picks_up_new_and_modified_images() {
    let dir = folder("follow");
    let mut term = Terminal::start(dir.clone(), &["--mode", "kitty", "--follow", "."], None);
    term.wait_for("waiting screen on empty dir", |seen| {
        status(seen).contains("waiting…") && find(seen, b"Waiting for images").is_some()
    });

    // Drop a first screenshot into the watched folder.
    let first = dir.join("01.png");
    image::RgbImage::from_pixel(600, 400, image::Rgb([30, 90, 160]))
        .save(&first)
        .unwrap();
    term.wait_for("01.png loaded automatically", |seen| {
        let bar = status(seen);
        bar.contains("01.png") && bar.contains("600×400") && !bar.contains("loading")
    });

    // Drop a second newer screenshot; --follow jumps straight to it.
    let second = dir.join("02.png");
    image::RgbImage::from_pixel(700, 400, image::Rgb([160, 60, 40]))
        .save(&second)
        .unwrap();
    let t2 = std::time::SystemTime::now() + Duration::from_secs(5);
    File::options()
        .write(true)
        .open(&second)
        .unwrap()
        .set_modified(t2)
        .unwrap();
    term.wait_for("02.png auto-followed", |seen| {
        let bar = status(seen);
        bar.contains("02.png") && bar.contains("700×400") && bar.contains("2/2")
    });

    // Overwrite 02.png in place with new dimensions; it reloads automatically.
    image::RgbImage::from_pixel(760, 400, image::Rgb([40, 160, 80]))
        .save(&second)
        .unwrap();
    let t3 = std::time::SystemTime::now() + Duration::from_secs(10);
    File::options()
        .write(true)
        .open(&second)
        .unwrap()
        .set_modified(t3)
        .unwrap();
    term.wait_for("02.png reloaded in place", |seen| {
        let bar = status(seen);
        bar.contains("02.png") && bar.contains("760×400") && !bar.contains("loading")
    });

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn ctl_socket_drives_running_viewer_show_add_focus_grid_status_quit() {
    let dir = folder("ctl");
    plain_images(&dir, 3);
    let sock = dir.join("viewer.sock");
    let sock_str = sock.to_string_lossy().into_owned();
    let term = Terminal::start(dir.clone(), &["--mode", "kitty", "--ctl", &sock_str], None);
    term.wait_for("waiting screen with ctl socket ready", |seen| {
        status(seen).contains("waiting…") && sock.exists()
    });

    let ctl = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_qpic"))
            .arg("ctl")
            .arg(&sock)
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "qpic ctl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    assert_eq!(
        ctl(&[
            "show",
            "--grid",
            "--title",
            "First batch",
            "01.png",
            "02.png"
        ]),
        "2 images"
    );
    term.wait_for("grid showing First batch", |seen| {
        let bar = status(seen);
        bar.contains("01.png") && bar.contains("First batch") && bar.contains("grid")
    });

    assert_eq!(
        ctl(&["add", "--focus", "--title", "Added shot", "03.png"]),
        "3 images"
    );
    term.wait_for("focused added shot", |seen| {
        let bar = status(seen);
        bar.contains("03.png") && bar.contains("Added shot") && bar.contains("3/3")
    });

    let st = ctl(&["status"]);
    assert!(
        st.starts_with("3/3\tgrid\t") && st.ends_with("03.png"),
        "status={st:?}"
    );

    assert_eq!(ctl(&["grid", "off"]), "single");
    term.wait_for_image("03.png");

    assert_eq!(ctl(&["focus", "1"]), "01.png");
    term.wait_for_image("01.png");

    assert_eq!(ctl(&["quit"]), "bye");
    let (exit, _) = term.finish();
    assert!(exit.success());
    assert!(!sock.exists());
}

#[test]
fn pick_mode_marks_and_writes_selected_paths_to_out_file_or_cancels() {
    let dir = folder("pick");
    plain_images(&dir, 3);
    let out_file = std::env::temp_dir().join(format!("qpic-picked-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&out_file);
    let out_str = out_file.to_string_lossy().into_owned();
    let mut term = Terminal::start(
        dir,
        &[
            "--mode", "kitty", "--grid", "--pick", "--out", &out_str, ".",
        ],
        None,
    );
    term.wait_for("grid picker ready", |seen| {
        let bar = status(seen);
        bar.contains("01.png") && bar.contains("[pick]") && bar.contains("grid")
    });

    // Mark 01.png, move to 03.png, mark 03.png, confirm with Enter.
    term.press(b"m");
    term.press(RIGHT);
    term.press(RIGHT);
    term.press(b"m");
    term.wait_for("two images marked", |seen| status(seen).contains("[★ 2]"));
    term.press(b"\r");
    let (exit, _) = term.finish();
    assert!(exit.success());

    let picked = std::fs::read_to_string(&out_file).unwrap();
    let _ = std::fs::remove_file(&out_file);
    let lines: Vec<&str> = picked.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].ends_with("01.png"));
    assert!(lines[1].ends_with("03.png"));

    // Cancelling with q exits non-zero and writes no output file.
    let dir2 = folder("pick-cancel");
    plain_images(&dir2, 2);
    let cancel_file =
        std::env::temp_dir().join(format!("qpic-cancelled-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&cancel_file);
    let cancel_str = cancel_file.to_string_lossy().into_owned();
    let mut term = Terminal::start(
        dir2,
        &["--mode", "kitty", "--pick", "--out", &cancel_str, "."],
        None,
    );
    term.wait_for_image("01.png");
    term.press(b"q");
    let (exit, _) = term.finish();
    assert!(!exit.success());
    assert!(!cancel_file.exists());
}

#[test]
fn follow_streams_live_paths_from_stdin() {
    let dir = folder("stream-stdin");
    plain_images(&dir, 2);

    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLS,
        ws_xpixel: COLS * 10,
        ws_ypixel: ROWS * 20,
    };
    let (mut master, mut slave) = (0, 0);
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert_eq!(opened, 0);
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

    let mut command = Command::new(env!("CARGO_BIN_EXE_qpic"));
    command
        .args(["--mode", "kitty", "--follow", "-"])
        .current_dir(&dir)
        .env_clear()
        .env("TERM", "xterm-256color")
        .env("QPIC_TRANSPORT", "direct")
        .env("QPIC_PREFETCH", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(2, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    // Drop `command` now so the parent closes its copy of the PTY slave fd.
    drop(command);
    let mut pipe_in = child.stdin.take().unwrap();

    let shared = Arc::new(Shared {
        seen: Mutex::new(Seen::default()),
        changed: Condvar::new(),
    });
    let keys = File::from(master.try_clone().unwrap());
    let mut output = File::from(master);
    let theirs = shared.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = output.read(&mut buf) {
            if n == 0 {
                break;
            }
            let mut seen = theirs.seen();
            seen.bytes.extend_from_slice(&buf[..n]);
            theirs.changed.notify_all();
        }
    });

    let mut term = Terminal {
        child,
        keys,
        shared,
        reader: Some(reader),
        dir,
    };
    term.wait_for("the startup query", |seen| find(seen, b"\x1b[c").is_some());
    term.press(b"\x1b[?62;c");
    term.wait_for("waiting for streamed stdin", |seen| {
        status(seen).contains("waiting…")
    });

    writeln!(pipe_in, "01.png\tFirst live shot").unwrap();
    pipe_in.flush().unwrap();
    term.wait_for("first streamed shot displayed", |seen| {
        let bar = status(seen);
        bar.contains("01.png") && bar.contains("First live shot") && bar.contains('×')
    });

    writeln!(pipe_in, "02.png\tSecond live shot").unwrap();
    pipe_in.flush().unwrap();
    term.wait_for("second streamed shot followed", |seen| {
        let bar = status(seen);
        bar.contains("02.png") && bar.contains("Second live shot") && bar.contains("2/2")
    });

    drop(pipe_in);
    term.press(b"q");
    assert!(term.finish().0.success());
}

/// Puts an image into a watched folder in one step, so that qpic never sees
/// it half written.
fn drop_image(dir: &Path, name: &str, width: u32) {
    let part = dir.join(format!("{name}.part"));
    image::RgbImage::from_pixel(width, 400, image::Rgb([30, 90, 160]))
        .save_with_format(&part, image::ImageFormat::Png)
        .unwrap();
    std::fs::rename(&part, dir.join(name)).unwrap();
}

#[test]
fn a_file_added_right_after_a_look_at_the_folder_is_still_noticed() {
    let dir = folder("watch-right-after");
    drop_image(&dir, "01.png", 600);
    drop_image(&dir, "02.png", 600);
    let mut term = Terminal::start(dir.clone(), &["--mode", "kitty", "--watch", "."], None);
    term.wait_for("both images", |seen| status(seen).contains("1/2"));

    // Each arrives as soon as qpic shows that it has seen the one before.
    for n in 3..=8 {
        drop_image(&dir, &format!("{n:02}.png"), 600);
        term.wait_for("the image that was added", |seen| {
            status(seen).contains(&format!("1/{n}"))
        });
    }

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn an_empty_file_counts_once_it_is_filled() {
    let dir = folder("watch-empty");
    drop_image(&dir, "01.png", 600);
    drop_image(&dir, "02.png", 600);
    std::fs::write(dir.join("03.png"), b"").unwrap();
    let mut term = Terminal::start(dir.clone(), &["--mode", "kitty", "--watch", "."], None);
    // It is in the list at first, until qpic has had a look at it.
    term.wait_for("the empty file left out", |seen| {
        status(seen).contains("1/2")
    });

    // The folder doesn't change when the file is filled.
    let bytes = std::fs::read(dir.join("02.png")).unwrap();
    std::fs::write(dir.join("03.png"), bytes).unwrap();
    term.wait_for("the file that was filled", |seen| {
        status(seen).contains("1/3")
    });

    term.press(b"\x1b[F");
    term.wait_for_image("03.png");
    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_removed_file_disappears_and_the_next_one_takes_its_place() {
    let dir = folder("watch-removed");
    plain_images(&dir, 4);
    let mut term = Terminal::start(dir.clone(), &["--mode", "kitty", "--watch", "."], None);
    term.wait_for_image("01.png");
    term.press(RIGHT);
    term.wait_for_image("02.png");

    // One before the image on screen changes no more than its place.
    std::fs::remove_file(dir.join("01.png")).unwrap();
    term.wait_for("02.png in first place", |seen| {
        status(seen).contains("02.png") && status(seen).contains("1/3")
    });
    assert_eq!(uploads(&term.seen()), [(1201, 800), (1202, 800)]);

    std::fs::remove_file(dir.join("02.png")).unwrap();
    term.wait_for_image("03.png");
    assert!(status(&term.seen()).contains("1/2"));

    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn removing_an_image_that_is_being_sent_ahead_of_time_is_fine() {
    let dir = folder("watch-removed-prefetch");
    plain_images(&dir, 2);
    noise_image(&dir.join("03.png"));
    let mut term = Terminal::start_configured(
        dir.clone(),
        &["--mode", "kitty", "--watch", "."],
        None,
        "direct",
        true,
        false,
    );
    term.pause_at(b",s=1300,v=1000,");
    term.wait_until_paused();
    std::fs::remove_file(dir.join("03.png")).unwrap();
    // qpic is waiting for its output to be read. By the time this is over it
    // is due to look at the folder, which it then does in mid-upload.
    std::thread::sleep(Duration::from_millis(500));
    term.resume();
    term.wait_for("the image gone", |seen| status(seen).contains("1/2"));

    drop_image(&dir, "04.png", 600);
    term.wait_for("a new image after that", |seen| {
        status(seen).contains("1/3")
    });
    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn a_broken_file_opens_once_it_has_been_replaced() {
    let dir = folder("watch-broken");
    std::fs::write(dir.join("01.png"), b"not an image").unwrap();
    let mut term = Terminal::start(dir.clone(), &["--mode", "kitty", "--watch", "."], None);
    term.wait_for("the error", |seen| status(seen).contains("can't open"));
    drop_image(&dir, "01.png", 600);
    term.wait_for_image("01.png   600×400");
    term.press(b"q");
    assert!(term.finish().0.success());
}

/// How many times qpic has placed an image on screen.
fn placements(seen: &[u8]) -> usize {
    count(seen, b"\x1b_Ga=p,")
}

#[test]
fn an_image_added_to_the_grid_uploads_only_the_row_it_is_in() {
    let dir = folder("grid-follow");
    for n in 1..=10 {
        drop_image(&dir, &format!("{n:02}.png"), 600);
    }
    let mut term = Terminal::start(
        dir.clone(),
        &["--mode", "kitty", "--grid", "--follow", "."],
        None,
    );
    // Ten images are in rows of four.
    term.wait_for("all three rows", |seen| placements(seen) >= 3);
    assert_eq!(uploads(&term.seen()).len(), 3);

    // The third row fills up, and then a fourth one starts.
    for (n, rows) in [(11, 4), (12, 5), (13, 6)] {
        let shown = placements(&term.seen());
        drop_image(&dir, &format!("{n}.png"), 600);
        term.wait_for("the row with the new image", |seen| {
            status(seen).contains(&format!("{n}.png"))
                && uploads(seen).len() >= rows
                && placements(seen) > shown
        });
    }

    term.press(b"q");
    let (exit, seen) = term.finish();
    assert!(exit.success());
    assert_eq!(uploads(&seen).len(), 6);
}

#[test]
fn an_image_that_changes_while_its_row_is_on_its_way_is_drawn_again() {
    let dir = folder("grid-changed-on-its-way");
    noise_image(&dir.join("01.png"));
    let mut term = Terminal::start(
        dir.clone(),
        &["--mode", "kitty", "--grid", "--watch", "."],
        None,
    );
    term.pause_at(b"\x1b_Ga=t,");
    term.wait_until_paused();
    drop_image(&dir, "01.png", 600);
    term.resume();
    term.wait_for("the row with the image as it is now", |seen| {
        uploads(seen).len() == 2
    });
    term.press(b"q");
    assert!(term.finish().0.success());
}

#[test]
fn showing_another_list_keeps_the_images_that_are_in_both() {
    let dir = folder("ctl-again");
    plain_images(&dir, 3);
    let sock = dir.join("viewer.sock");
    let sock_str = sock.to_string_lossy().into_owned();
    let term = Terminal::start(dir.clone(), &["--mode", "kitty", "--ctl", &sock_str], None);
    term.wait_for("the socket", |seen| {
        status(seen).contains("waiting…") && sock.exists()
    });
    let ctl = |args: &[&str]| {
        let sent = Command::new(env!("CARGO_BIN_EXE_qpic"))
            .arg("ctl")
            .arg(&sock)
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(sent.status.success(), "qpic ctl {args:?} failed");
    };

    ctl(&["show", "01.png", "02.png"]);
    term.wait_for_image("01.png");
    ctl(&["show", "02.png", "03.png", "01.png"]);
    term.wait_for_image("02.png");
    ctl(&["show", "01.png"]);
    term.wait_for_image("01.png");
    assert_eq!(uploads(&term.seen()), [(1201, 800), (1202, 800)]);

    // One that has changed since is loaded again.
    drop_image(&dir, "02.png", 600);
    ctl(&["show", "02.png"]);
    term.wait_for_image("02.png   600×400");

    ctl(&["quit"]);
    assert!(term.finish().0.success());
}
