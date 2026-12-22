mod app;
mod blocks;
mod ctl;
mod deflate;
mod files;
mod grid;
mod input;
mod kitty;
mod loader;
mod pixels;
mod term;
mod view;
mod watch;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use app::{DrawMode, Options, Outcome, WatchMode};
use ctl::{Command, GridToggle};
use files::{Item, SortOrder};

const USAGE: &str = "\
qpic: view images in the terminal, zooming and panning with the mouse

Usage: qpic [options] <image|folder>...
       <command> | qpic [options] -
       qpic ctl [socket] <command> [args...]

Opening one image lets you browse the other images in its folder.
A - reads paths from standard input, one per line (or path<TAB>caption),
and shows them in that order. Combine - with --watch or --follow to stream
paths live as they are written.

Options:
  -m, --mode <mode>   How to draw: auto, kitty or blocks (default: auto)
  -g, --grid          Start in thumbnail contact-sheet view
      --sort <order>  Sort order: name, newest (mtime), or oldest
  -w, --watch         Watch folders/files for new and updated images
  -F, --follow        Watch and auto-jump to newly added images
      --ctl <socket>  Listen on a Unix socket for live `qpic ctl` commands
      --pick          Picker mode: Enter prints marked (or current) path(s)
      --out <file>    Write picked path(s) to <file> (implies --pick)
  -h, --help          Show this help
  -V, --version       Show the version

In the viewer:
  Scroll wheel        Zoom at the pointer (scroll rows in grid view)
  Drag                Pan
  Double-click        Toggle 100% and fit
  + - 0 1 f           Zoom in, zoom out, fit, actual size, fill the window
  z                   Lock or unlock zoom and pan across images
  Tab                 Toggle thumbnail grid and single-image view
  Arrows, h j k l     Pan or move selection in grid view
  n p Space           Next and previous image
  m                   Mark or unmark the current image
  r                   Reload current image (or grid thumbnails)
  y                   Copy current image path to clipboard
  s                   Cycle sort order (name, newest, oldest)
  i                   Show or hide the status bar
  ?                   Help
  q                   Quit
";

const CTL_USAGE: &str = "\
qpic ctl: send live commands to a running `qpic --ctl <socket>` viewer

Usage: qpic ctl <socket> <command> [args...]
       QPIC_CTL=<socket> qpic ctl <command> [args...]

Commands:
  show [--grid|--single] [--title <text>] <path>...|-
                         Replace the viewer's image list
  add  [--focus] [--title <text>] <path>...|-
                         Append image(s) to the viewer's list
  focus <index|path>     Jump to a 1-based index or matching filename
  grid [on|off|toggle]   Switch between grid and single-image view
  reload                 Reload the current image / rescan watched folders
  status                 Print `<index>/<total>\\t<mode>\\t<path>`
  quit                   Close the viewer
";

fn parse_mode(s: &str) -> Option<DrawMode> {
    match s {
        "auto" => Some(DrawMode::Auto),
        "kitty" => Some(DrawMode::Kitty),
        "blocks" => Some(DrawMode::Blocks),
        _ => None,
    }
}

fn is_ctl_subcommand(s: &str) -> bool {
    matches!(
        s,
        "show" | "add" | "focus" | "grid" | "reload" | "status" | "quit"
    )
}

fn resolve_abs(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn expand_ctl_items(raw: Vec<Item>, title: Option<&str>) -> Result<Vec<Item>, String> {
    let mut out = Vec::new();
    for item in raw {
        let abs = resolve_abs(&item.path);
        let caption = item.caption.or_else(|| title.map(str::to_string));
        if abs.is_dir() {
            for mut found in files::list_dir(&abs, SortOrder::Name)
                .map_err(|e| format!("{}: {e}", abs.display()))?
            {
                if found.caption.is_none() {
                    found.caption = caption.clone();
                }
                out.push(found);
            }
        } else if abs.exists() {
            out.push(Item::with_caption(abs, caption));
        } else {
            return Err(format!("{}: no such file or directory", abs.display()));
        }
    }
    Ok(out)
}

fn run_ctl(args: &mut impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let Some(first) = args.next() else {
        eprint!("{CTL_USAGE}");
        return ExitCode::from(2);
    };
    let first_str = first.to_str().unwrap_or("");
    if matches!(first_str, "-h" | "--help") {
        print!("{CTL_USAGE}");
        return ExitCode::SUCCESS;
    }

    let (socket, subcmd) = if matches!(first_str, "-s" | "--socket") {
        let Some(sock) = args.next() else {
            eprintln!("qpic ctl: --socket needs a path");
            return ExitCode::from(2);
        };
        let Some(sub) = args.next().and_then(|v| v.into_string().ok()) else {
            eprint!("{CTL_USAGE}");
            return ExitCode::from(2);
        };
        (PathBuf::from(sock), sub)
    } else if is_ctl_subcommand(first_str) {
        let Ok(sock) = std::env::var("QPIC_CTL") else {
            eprintln!("qpic ctl: pass a socket path or set QPIC_CTL");
            return ExitCode::from(2);
        };
        (PathBuf::from(sock), first_str.to_string())
    } else {
        let Some(sub) = args.next().and_then(|v| v.into_string().ok()) else {
            eprint!("{CTL_USAGE}");
            return ExitCode::from(2);
        };
        (PathBuf::from(first), sub)
    };

    let cmd = match subcmd.as_str() {
        "show" | "add" => {
            let is_show = subcmd == "show";
            let mut grid: Option<bool> = None;
            let mut focus = false;
            let mut title: Option<String> = None;
            let mut raw_items = Vec::new();
            let mut only_paths = false;
            while let Some(arg) = args.next() {
                let text = arg.to_str().unwrap_or("");
                if only_paths || !text.starts_with('-') {
                    raw_items.push(Item::new(PathBuf::from(arg)));
                    continue;
                }
                if text == "-" {
                    let mut bytes = Vec::new();
                    if let Err(e) = std::io::stdin().lock().read_to_end(&mut bytes) {
                        eprintln!("qpic ctl: can't read standard input: {e}");
                        return ExitCode::FAILURE;
                    }
                    raw_items.extend(
                        files::parse_list(&bytes)
                            .into_iter()
                            .filter(|it| resolve_abs(&it.path).exists()),
                    );
                    continue;
                }
                match text {
                    "--" => only_paths = true,
                    "-g" | "--grid" if is_show => grid = Some(true),
                    "--single" if is_show => grid = Some(false),
                    "--focus" if !is_show => focus = true,
                    "--title" | "--caption" => {
                        let Some(val) = args.next().and_then(|v| v.into_string().ok()) else {
                            eprintln!("qpic ctl: {text} needs a value");
                            return ExitCode::from(2);
                        };
                        title = Some(val);
                    }
                    _ if text.starts_with("--title=") => {
                        title = Some(text["--title=".len()..].to_string());
                    }
                    _ if text.starts_with("--caption=") => {
                        title = Some(text["--caption=".len()..].to_string());
                    }
                    _ => {
                        eprintln!("qpic ctl {subcmd}: unknown option {text}");
                        return ExitCode::from(2);
                    }
                }
            }
            let items = match expand_ctl_items(raw_items, title.as_deref()) {
                Ok(items) => items,
                Err(e) => {
                    eprintln!("qpic ctl: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if is_show {
                Command::Show { items, grid }
            } else {
                Command::Add { items, focus }
            }
        }
        "focus" => {
            let Some(target) = args.next().and_then(|v| v.into_string().ok()) else {
                eprintln!("qpic ctl focus: expected an index or filename");
                return ExitCode::from(2);
            };
            Command::Focus { target }
        }
        "grid" => {
            let mode = match args.next().and_then(|v| v.into_string().ok()).as_deref() {
                None | Some("toggle") => GridToggle::Toggle,
                Some("on") => GridToggle::On,
                Some("off") => GridToggle::Off,
                Some(other) => {
                    eprintln!("qpic ctl grid: expected on, off or toggle, got {other}");
                    return ExitCode::from(2);
                }
            };
            Command::Grid(mode)
        }
        "reload" => Command::Reload,
        "status" => Command::Status,
        "quit" => Command::Quit,
        "-h" | "--help" => {
            print!("{CTL_USAGE}");
            return ExitCode::SUCCESS;
        }
        other => {
            eprintln!("qpic ctl: unknown command {other}\nTry 'qpic ctl --help'.");
            return ExitCode::from(2);
        }
    };

    match ctl::send(&socket, &cmd) {
        Ok(msg) => {
            if !msg.is_empty() {
                println!("{msg}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("qpic ctl: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|a| a.to_str() == Some("ctl")) {
        args.next();
        return run_ctl(&mut args);
    }

    let mut raw_paths = Vec::new();
    let mut options = Options::default();
    let mut only_paths = false;
    let mut listed = false;
    let mut read_stdin = false;
    while let Some(arg) = args.next() {
        let text = arg.to_str().unwrap_or("");
        if only_paths || !text.starts_with('-') {
            raw_paths.push(PathBuf::from(arg));
            continue;
        }
        if text == "-" {
            read_stdin = true;
            listed = true;
            continue;
        }
        match text {
            "-h" | "--help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("qpic {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--" => {
                only_paths = true;
            }
            "-g" | "--grid" => {
                options.grid = true;
            }
            "-w" | "--watch" => {
                if options.watch == WatchMode::Off {
                    options.watch = WatchMode::Watch;
                }
            }
            "-F" | "--follow" => {
                options.watch = WatchMode::Follow;
            }
            "--pick" => {
                options.pick = true;
            }
            "--out" => {
                let Some(val) = args.next() else {
                    eprintln!("qpic: --out needs a file path");
                    return ExitCode::from(2);
                };
                options.out_path = Some(PathBuf::from(val));
                options.pick = true;
            }
            _ if text.starts_with("--out=") => {
                options.out_path = Some(PathBuf::from(&text["--out=".len()..]));
                options.pick = true;
            }
            "--ctl" => {
                let Some(val) = args.next() else {
                    eprintln!("qpic: --ctl needs a socket path");
                    return ExitCode::from(2);
                };
                options.ctl = Some(PathBuf::from(val));
            }
            _ if text.starts_with("--ctl=") => {
                options.ctl = Some(PathBuf::from(&text["--ctl=".len()..]));
            }
            "-m" | "--mode" => {
                let val = args.next().and_then(|v| v.into_string().ok());
                match val.as_deref().and_then(parse_mode) {
                    Some(m) => options.mode = m,
                    None => {
                        eprintln!("qpic: --mode takes auto, kitty or blocks");
                        return ExitCode::from(2);
                    }
                }
            }
            _ if text.starts_with("--mode=") => match parse_mode(&text["--mode=".len()..]) {
                Some(m) => options.mode = m,
                None => {
                    eprintln!("qpic: --mode takes auto, kitty or blocks");
                    return ExitCode::from(2);
                }
            },
            "--sort" => {
                let val = args.next().and_then(|v| v.into_string().ok());
                match val.as_deref().and_then(SortOrder::parse) {
                    Some(s) => options.sort = s,
                    None => {
                        eprintln!("qpic: --sort takes name, newest (mtime) or oldest");
                        return ExitCode::from(2);
                    }
                }
            }
            _ if text.starts_with("--sort=") => match SortOrder::parse(&text["--sort=".len()..]) {
                Some(s) => options.sort = s,
                None => {
                    eprintln!("qpic: --sort takes name, newest (mtime) or oldest");
                    return ExitCode::from(2);
                }
            },
            _ => {
                eprintln!("qpic: unknown option {text}\nTry 'qpic --help'.");
                return ExitCode::from(2);
            }
        }
    }

    let allow_empty = options.watch != WatchMode::Off || options.ctl.is_some();
    if raw_paths.is_empty() && !listed && options.ctl.is_none() {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }

    let mut items: Vec<Item> = raw_paths.iter().cloned().map(Item::new).collect();
    if options.watch != WatchMode::Off {
        for p in &raw_paths {
            if p.is_dir() {
                options.watch_dirs.push(p.clone());
            }
        }
    }

    if read_stdin {
        if options.watch != WatchMode::Off {
            // Live-stream paths from stdin on a background reader thread.
            options.stream_stdin = true;
        } else {
            // The viewer talks to /dev/tty, which leaves standard input free
            // for a list. A path that is gone by now is skipped: whatever
            // wrote the list may have raced a file being deleted.
            let mut bytes = Vec::new();
            if let Err(e) = std::io::stdin().lock().read_to_end(&mut bytes) {
                eprintln!("qpic: can't read standard input: {e}");
                return ExitCode::FAILURE;
            }
            items.extend(
                files::parse_list(&bytes)
                    .into_iter()
                    .filter(|it| it.path.exists()),
            );
        }
    }

    let (list, start) = if items.is_empty() && allow_empty {
        (Vec::new(), 0)
    } else {
        match files::collect(&items, listed, options.sort) {
            Ok(found) => found,
            Err(e) if allow_empty && e.contains("no images found") => (Vec::new(), 0),
            Err(e) => {
                eprintln!("qpic: {e}");
                return ExitCode::FAILURE;
            }
        }
    };

    let out_path = options.out_path.clone();
    match app::run(list, start, options) {
        Ok(Outcome::Ok) => ExitCode::SUCCESS,
        Ok(Outcome::Picked(None)) => ExitCode::FAILURE,
        Ok(Outcome::Picked(Some(picked))) => {
            let mut text = String::new();
            for p in picked {
                text.push_str(&p.to_string_lossy());
                text.push('\n');
            }
            let write_res = match out_path {
                Some(path) => std::fs::write(&path, text.as_bytes())
                    .map_err(|e| format!("{}: {e}", path.display())),
                None => std::io::stdout()
                    .lock()
                    .write_all(text.as_bytes())
                    .map_err(|e| e.to_string()),
            };
            match write_res {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("qpic: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(e) => {
            eprintln!("qpic: {e}");
            ExitCode::FAILURE
        }
    }
}
