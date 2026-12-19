//! Lightweight Unix-domain socket control plane so scripts and agents can
//! update an already-open `qpic` pane without spawning extra panes.
//!
//! Wire format: one UTF-8 line per request and one UTF-8 line per reply, with
//! fields separated by TAB and `\\`, `\t`, `\n`, `\r` escaped inside fields.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use crate::files::Item;
use crate::term::Waker;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridToggle {
    On,
    Off,
    Toggle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Show {
        items: Vec<Item>,
        grid: Option<bool>,
    },
    Add {
        items: Vec<Item>,
        focus: bool,
    },
    Focus {
        target: String,
    },
    Grid(GridToggle),
    Reload,
    Status,
    Quit,
}

struct Reply {
    result: Result<String, String>,
    done: Option<Sender<()>>,
}

pub struct Incoming {
    pub command: Command,
    reply: Sender<Reply>,
}

impl Incoming {
    pub fn respond(self, result: Result<String, String>) {
        let _ = self.reply.send(Reply { result, done: None });
    }

    /// Sends the reply and waits until the socket thread has flushed it, so
    /// commands like `quit` don't exit the process before the client reads OK.
    pub fn respond_and_flush(self, result: Result<String, String>) {
        let (done_tx, done_rx) = mpsc::channel();
        if self
            .reply
            .send(Reply {
                result,
                done: Some(done_tx),
            })
            .is_ok()
        {
            let _ = done_rx.recv_timeout(Duration::from_millis(500));
        }
    }
}

pub struct Server {
    path: PathBuf,
    rx: Receiver<Incoming>,
}

impl Server {
    /// Binds a Unix socket at `path` and spawns a listener thread that wakes
    /// the viewer whenever a control command arrives.
    pub fn bind(path: PathBuf, waker: Waker) -> io::Result<Server> {
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{}: another qpic is already listening here", path.display()),
                ));
            }
            let _ = std::fs::remove_file(&path);
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&path)?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("qpic-ctl".into())
            .spawn(move || accept_loop(listener, tx, waker))?;
        Ok(Server { path, rx })
    }

    pub fn poll(&self) -> Option<Incoming> {
        self.rx.try_recv().ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn accept_loop(listener: UnixListener, tx: Sender<Incoming>, waker: Waker) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let Ok(mut writer) = stream.try_clone() else {
            continue;
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.is_empty() {
            continue;
        }
        let cmd = match decode_command(line.trim_end_matches(['\r', '\n'])) {
            Ok(cmd) => cmd,
            Err(e) => {
                let _ = writeln!(writer, "ERR\t{}", escape(&e));
                continue;
            }
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx
            .send(Incoming {
                command: cmd,
                reply: reply_tx,
            })
            .is_err()
        {
            break;
        }
        waker.wake();
        let (response, done) = match reply_rx.recv_timeout(IO_TIMEOUT) {
            Ok(Reply {
                result: Ok(msg),
                done,
            }) if msg.is_empty() => ("OK\n".to_string(), done),
            Ok(Reply {
                result: Ok(msg),
                done,
            }) => (format!("OK\t{}\n", escape(&msg)), done),
            Ok(Reply {
                result: Err(err),
                done,
            }) => (format!("ERR\t{}\n", escape(&err)), done),
            Err(_) => ("ERR\tviewer did not reply in time\n".to_string(), None),
        };
        let _ = writer.write_all(response.as_bytes());
        let _ = writer.flush();
        if let Some(done) = done {
            let _ = done.send(());
        }
    }
}

/// Sends a control command to a running `qpic --ctl <socket>` instance.
pub fn send(socket: &Path, command: &Command) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("can't connect to {}: {e}", socket.display()))?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let wire = encode_command(command);
    stream
        .write_all(wire.as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .map_err(|e| format!("can't send command: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("can't read reply: {e}"))?;
    let line = line.trim_end_matches(['\r', '\n']);
    if line == "OK" {
        Ok(String::new())
    } else if let Some(rest) = line.strip_prefix("OK\t") {
        Ok(unescape(rest))
    } else if let Some(rest) = line.strip_prefix("ERR\t") {
        Err(unescape(rest))
    } else {
        Err(format!("unexpected reply from viewer: {line:?}"))
    }
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn encode_items(out: &mut String, items: &[Item]) {
    for item in items {
        out.push('\t');
        out.push_str(&escape(&item.path.to_string_lossy()));
        out.push('\t');
        out.push_str(&escape(item.caption.as_deref().unwrap_or("")));
    }
}

fn decode_items(fields: &[&str]) -> Result<Vec<Item>, String> {
    let (pairs, rem) = fields.as_chunks::<2>();
    if !rem.is_empty() {
        return Err("malformed item list".into());
    }
    let mut items = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let path = PathBuf::from(unescape(pair[0]));
        let cap = unescape(pair[1]);
        items.push(Item::with_caption(path, (!cap.is_empty()).then_some(cap)));
    }
    Ok(items)
}

pub fn encode_command(cmd: &Command) -> String {
    match cmd {
        Command::Show { items, grid } => {
            let g = match grid {
                Some(true) => "grid",
                Some(false) => "single",
                None => "keep",
            };
            let mut s = format!("show\t{g}");
            encode_items(&mut s, items);
            s
        }
        Command::Add { items, focus } => {
            let f = if *focus { "focus" } else { "keep" };
            let mut s = format!("add\t{f}");
            encode_items(&mut s, items);
            s
        }
        Command::Focus { target } => format!("focus\t{}", escape(target)),
        Command::Grid(mode) => {
            let m = match mode {
                GridToggle::On => "on",
                GridToggle::Off => "off",
                GridToggle::Toggle => "toggle",
            };
            format!("grid\t{m}")
        }
        Command::Reload => "reload".into(),
        Command::Status => "status".into(),
        Command::Quit => "quit".into(),
    }
}

pub fn decode_command(line: &str) -> Result<Command, String> {
    let fields: Vec<&str> = line.split('\t').collect();
    match fields.first().copied().unwrap_or("") {
        "show" => {
            let grid = match fields.get(1).copied().unwrap_or("keep") {
                "grid" => Some(true),
                "single" => Some(false),
                "keep" => None,
                other => return Err(format!("unknown show mode {other}")),
            };
            let items = decode_items(fields.get(2..).unwrap_or(&[]))?;
            Ok(Command::Show { items, grid })
        }
        "add" => {
            let focus = match fields.get(1).copied().unwrap_or("keep") {
                "focus" => true,
                "keep" => false,
                other => return Err(format!("unknown add mode {other}")),
            };
            let items = decode_items(fields.get(2..).unwrap_or(&[]))?;
            Ok(Command::Add { items, focus })
        }
        "focus" => {
            let target = fields
                .get(1)
                .map(|s| unescape(s))
                .ok_or_else(|| "focus needs a target".to_string())?;
            Ok(Command::Focus { target })
        }
        "grid" => {
            let mode = match fields.get(1).copied().unwrap_or("toggle") {
                "on" => GridToggle::On,
                "off" => GridToggle::Off,
                "toggle" => GridToggle::Toggle,
                other => return Err(format!("unknown grid mode {other}")),
            };
            Ok(Command::Grid(mode))
        }
        "reload" => Ok(Command::Reload),
        "status" => Ok(Command::Status),
        "quit" => Ok(Command::Quit),
        other => Err(format!("unknown command {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_commands_and_escaping() {
        let cmds = vec![
            Command::Show {
                items: vec![
                    Item::with_caption(
                        PathBuf::from("/tmp/a\tb\\c.png"),
                        Some("Line 1\nLine 2".into()),
                    ),
                    Item::new(PathBuf::from("/tmp/b.png")),
                ],
                grid: Some(true),
            },
            Command::Add {
                items: vec![Item::with_caption(
                    PathBuf::from("/tmp/c.png"),
                    Some("After".into()),
                )],
                focus: true,
            },
            Command::Focus {
                target: "login.png".into(),
            },
            Command::Grid(GridToggle::Toggle),
            Command::Reload,
            Command::Status,
            Command::Quit,
        ];
        for cmd in cmds {
            let wire = encode_command(&cmd);
            assert!(!wire.contains('\n'));
            assert_eq!(decode_command(&wire).unwrap(), cmd);
        }
    }

    #[test]
    fn server_and_client_exchange_commands_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!("qpic-ctl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("qpic.sock");
        let (_wakes, waker) = Waker::pair().unwrap();
        let server = Server::bind(sock.clone(), waker).unwrap();

        let client = std::thread::spawn({
            let sock = sock.clone();
            move || send(&sock, &Command::Status)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let req = loop {
            if let Some(req) = server.poll() {
                break req;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(req.command, Command::Status);
        req.respond(Ok("1/3\tgrid\t/tmp/01.png".into()));
        assert_eq!(client.join().unwrap().unwrap(), "1/3\tgrid\t/tmp/01.png");

        drop(server);
        assert!(!sock.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
