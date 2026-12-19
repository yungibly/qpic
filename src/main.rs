mod app;
mod blocks;
mod files;
mod grid;
mod input;
mod kitty;
mod loader;
mod term;
mod view;

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use app::{DrawMode, Options};
use files::{Item, SortOrder};

const USAGE: &str = "\
qpic: view images in the terminal, zooming and panning with the mouse

Usage: qpic [options] <image|folder>...
       <command> | qpic [options] -

Opening one image lets you browse the other images in its folder.
A - reads paths from standard input, one per line (or path<TAB>caption),
and shows them in that order.

Options:
  -m, --mode <mode>   How to draw: auto, kitty or blocks (default: auto)
  -g, --grid          Start in thumbnail contact-sheet view
      --sort <order>  Sort order: name, newest (mtime), or oldest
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
  r                   Reload current image (or grid thumbnails)
  y                   Copy current image path to clipboard
  s                   Cycle sort order (name, newest, oldest)
  i                   Show or hide the status bar
  ?                   Help
  q                   Quit
";

fn parse_mode(s: &str) -> Option<DrawMode> {
    match s {
        "auto" => Some(DrawMode::Auto),
        "kitty" => Some(DrawMode::Kitty),
        "blocks" => Some(DrawMode::Blocks),
        _ => None,
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut items = Vec::new();
    let mut options = Options::default();
    let mut only_paths = false;
    let mut listed = false;
    while let Some(arg) = args.next() {
        let text = arg.to_str().unwrap_or("");
        if only_paths || !text.starts_with('-') {
            items.push(Item::new(PathBuf::from(arg)));
            continue;
        }
        if text == "-" {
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
    if items.is_empty() && !listed {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }
    let (list, start) = match files::collect(&items, listed, options.sort) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("qpic: {e}");
            return ExitCode::FAILURE;
        }
    };
    match app::run(list, start, options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("qpic: {e}");
            ExitCode::FAILURE
        }
    }
}
