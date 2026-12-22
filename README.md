# qpic

[![CI](https://github.com/yungibly/qpic/actions/workflows/ci.yml/badge.svg)](https://github.com/yungibly/qpic/actions/workflows/ci.yml)

A terminal image viewer that works like a GUI one: scroll to zoom at the pointer, drag to pan, double-click for 100%, and switch to a thumbnail contact sheet when reviewing a batch of images.

```sh
brew install yungibly/tap/qpic
qpic photo.jpg
```

Images are drawn at full resolution in terminals with the Kitty graphics protocol, such as Ghostty, Kitty, and Rex. Other terminals get a lower-resolution version made of colored half-blocks. Both work over ssh.

## Install

`brew install yungibly/tap/qpic` works on macOS (Apple Silicon and Intel) and Linux x86_64. [Release archives](https://github.com/yungibly/qpic/releases) contain the same binaries: extract one and put `qpic` on your PATH. Linux needs glibc 2.35 or newer. There are no Linux ARM or Windows builds yet.

## Opening images

```sh
qpic photo.jpg                      # the other images in its folder are a key away
qpic ~/Pictures                     # every image in a folder
qpic --grid ~/screenshots           # open straight into a thumbnail contact sheet
qpic --sort newest ~/screenshots    # newest files first (alias: --sort mtime)
qpic --follow /tmp/shots            # watch a folder (even empty) and follow new images
qpic a.png b.png c.png              # just these
ls -t *.png | qpic -                # paths from another program, in its order
```

`-` reads paths from standard input, one per line (or `path<TAB>caption` to show a short label in the status bar and contact sheet), so another program can choose what to show. `fd -e png --changed-within 1h . /tmp | qpic -` opens every PNG written under `/tmp` in the last hour. Paths separated by NUL bytes, as `find -print0` writes them, work too, and a path that no longer exists is skipped. Combine `-` with `--watch` or `--follow` to keep streaming new paths live as they are written.

Duplicate basenames such as `before/login.png` and `after/login.png` automatically show enough parent directories to tell them apart.

qpic reads PNG, JPEG, GIF (the first frame), WebP, BMP, TIFF, ICO, QOI, TGA, and PNM, and turns photos upright according to their EXIF orientation.

## Mouse and keys

| Input | Action |
| --- | --- |
| Scroll wheel | Zoom in or out at the pointer (scroll rows in grid view) |
| Drag | Pan |
| Double-click | Toggle 100% and fit |
| `+` `-` | Zoom in, zoom out |
| `0` | Fit large images in the window; small ones stay at 100% |
| `f` | Fill the window, enlarging small images |
| `1` | Actual size |
| `z` | Lock or unlock zoom and pan across image switches |
| `Tab` | Toggle contact-sheet thumbnail grid and single-image view |
| Arrows, `h` `j` `k` `l` | Pan (left/right switch images when width fits) or move in grid view |
| `1`–`9` (in grid) | Open the 1st–9th visible tile |
| `n` `p`, Space, Backspace | Next, previous image |
| Home, End, `g` `G` | First, last image |
| `m` | Mark or unmark the current image |
| `r` | Reload the current image (or grid thumbnails) |
| `y` | Copy the current image's absolute path to the clipboard (OSC 52) |
| `s` | Cycle sort order (`name`, `newest`, `oldest`) |
| `i` | Show or hide the status bar |
| `?` | Help |
| `q`, Esc | Quit (`Esc` returns to the grid if opened from a grid tile) |

`--mode blocks` forces half-blocks; `--mode kitty` forces Kitty graphics when a terminal supports them without saying so.

## Driving qpic from scripts and agents

qpic pairs cleanly with [Rex](https://www.superlogical.com/rex/docs) or any terminal multiplexer for reviewing batches of screenshots produced by coding agents:

- **Watched folder (zero IPC):** open one pane on a folder and drop or overwrite screenshots there:
  ```sh
  rex run --split=right -- qpic --grid --follow /tmp/shots
  ```
- **Live control socket (`--ctl` / `qpic ctl`):** update an already-open viewer pane from anywhere without spawning new panes:
  ```sh
  rex run --split=right -- qpic --ctl /tmp/qpic.sock --grid
  qpic ctl /tmp/qpic.sock show --grid --title "Login flow" shot1.png shot2.png
  qpic ctl /tmp/qpic.sock add --focus --title "After padding fix" shot3.png
  qpic ctl /tmp/qpic.sock status    # prints <index>/<total>\t<mode>\t<path>
  qpic ctl /tmp/qpic.sock quit
  ```
  Set `QPIC_CTL=/tmp/qpic.sock` to omit the socket path from `qpic ctl` commands, or pass `-` to `show`/`add` to pipe `path<TAB>caption` lines.
- **Picker mode (`--pick` / `--out`):** let a user inspect screenshots, mark one or more with `m`, and confirm with `Enter` to write the selected paths to stdout (or `--out <file>` for use with `rex run --wait`); `q`/`Esc` exits non-zero.

## How it draws

With Kitty graphics, qpic sends each image once and then only tells the terminal which part to show and how big, so panning and zooming cost a few bytes a frame even over ssh. When the terminal supports Kitty's native PNG format (`f=100`), upright static PNG screenshots pass straight through without decoding or re-compressing. Otherwise images go through a temporary file when the terminal shares the filesystem, or inline with a quick preview first. Inline images are compressed on several threads, without loss: as PNG if the terminal takes it, which makes photos about 40% smaller, or else as zlib-compressed pixels. Rex gets images inline too: its app can be on another machine, and only inline images reach it compressed.

Images load in the background, so keys never wait for one. Switching images names the new one in the status bar at once, and the picture follows when it has loaded. While more keys follow in quick succession, qpic gets the image they are at ready, but sends only the one they end on. Neighboring images are prepared on a thread of their own and uploaded into the terminal cache once input settles, yielding immediately to pan, zoom, or navigation. Oversized images sent inline load at screen-sharp resolution first. Zooming in sends what is visible at full resolution right away, and then more around it to pan in, up to all of the image, while nothing else is going on.

In grid view, each visible row is composited into a single strip image with terminal text labels underneath, so moving selection costs a few bytes and never re-uploads thumbnails. The next row is composited while one uploads, and the thumbnails of the page below are decoded ahead and kept, so scrolling doesn't have to wait for them.

Images you have viewed stay in the terminal, so going back is instant. Terminals cap the memory their images use: Ghostty and Kitty allow 320 MB, and Rex 128 MiB. qpic stays within the cap, forgetting the least recently viewed images first, and adjusts if a terminal turns out to allow less.

tmux and other multiplexers that don't pass Kitty graphics through get half-blocks.

## Development

Building needs **Rust 1.89 or newer**.

```sh
cargo build --locked --release
cargo test --locked
QPIC_LOG=/tmp/qpic.log target/release/qpic image.png   # log terminal replies and placements
```

`QPIC_TRANSPORT=direct` sends images inline even when a temporary file would work, which is how they travel over ssh. `QPIC_TRANSPORT=file` uses temporary files even where qpic would send inline, such as in Rex. `QPIC_PREFETCH=0` disables idle background prefetching.

The tests in `tests/viewer.rs` run the built viewer on a pseudo-terminal, press keys, and check what it draws and uploads.

- [Release guide](docs/releases.md): CI, archives, and the Homebrew tap.

qpic's code is [MIT licensed](LICENSE); Rust dependencies keep their own notices in release archives.
