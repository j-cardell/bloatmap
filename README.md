# bloatmap

A disk usage map for Linux. Point it at a folder and it shows everything as nested blocks sized by how much space they actually take up, colored by file type. Click around, zoom in, and find out where your disk went.

I wanted something that felt instant on a big drive, so speed was the main goal. On my machine it scans a home folder with around 6 million files in under a second (warm cache), and the map stays smooth while you pan and zoom through all of it.

![Overview](docs/overview.png)

## What it does

- **Fast scanning.** Parallel directory reads with `statx`. Stays on one filesystem and skips btrfs snapshots, so you don't get the same files counted ten times.
- **Real sizes.** Sizes are what's allocated on disk, not the apparent file size. Hardlinked files are only counted once.
- **Treemap you can actually use.** Scroll to zoom, drag to pan, double-click to go into a folder. Hover anything for its full path, size and share of the total.
- **Collections.** It picks out games (Steam, Heroic, Lutris and so on), AI models, build output, caches, containers and VMs, and the trash. Click one to see only that.
- **File type filters.** Images, video, audio, archives, code, documents and more. You can stack them with collections, so "images inside games" is two clicks.
- **Folder tree and go-to box.** A folder panel on the left, a path box (Ctrl+L) with suggestions, and a Places menu for your home folders and mounted drives.
- **What deleting would really free.** Right-click anything and it checks whether the space is shared with snapshots, reflinked copies or hardlinks elsewhere. On btrfs that number can be very different from the file size.
- **Duplicate finder.** Finds identical files and, on btrfs, XFS or bcachefs, can merge them so they share the same blocks on disk. Nothing gets deleted and every file stays where it is. The kernel checks the contents match before it merges anything.
- **Restore from trash.** Items in the trash can be put back where they came from.
- **Open in your file manager or terminal.** Works with most file managers and a long list of terminals (ghostty, kitty, alacritty, foot, wezterm, GNOME Terminal, Konsole, and others). Set `$TERMINAL` if yours isn't picked up.
- **Follows your system theme.** Dark or light from the desktop, plus colors from KDE, GTK (Adwaita, matugen, pywal and similar) or Kvantum. It updates live if your theme changes.
- **Rescan as root.** If you want to see the whole system, it can relaunch itself as root through your desktop's password prompt. It warns you first and the top bar turns red so you always know.

![Filtering to games](docs/filter.png)

![Right-click menu](docs/menu.png)

## What it doesn't do yet

The file actions are not in yet. Right now you can open, reveal, copy the path and restore from trash, but you can't delete, move, rename or copy files from inside the app. That's the next thing I'm working on, and it'll go through the trash with undo by default.

It's Linux only. It uses Linux specific calls for scanning and the btrfs/XFS features, so a Mac or Windows port isn't planned.

## Building

You need a recent stable Rust (1.88 or newer) and a GPU that supports Vulkan or OpenGL.

```sh
git clone https://github.com/j-cardell/bloatmap
cd bloatmap
cargo build --release
./target/release/bloatmap            # scans your home folder
./target/release/bloatmap /some/path # or any folder you want
```

Runs on Wayland and X11.

Tests run with `cargo test`. A couple of them create reflinked copies and merge files, so they expect the repo to be on a copy-on-write filesystem like btrfs or XFS.

## Controls

| | |
|---|---|
| Scroll | Zoom |
| Drag | Pan |
| Double-click | Go into a folder |
| Backspace or mouse back | Up one level |
| Home | Back to the top |
| Right-click | Actions |
| Ctrl+L | Go to a folder |
| Esc | Clear the filter |

## Safety

bloatmap only reads unless you ask it to do something. It never touches btrfs snapshots. The duplicate merge only shares blocks between files that the kernel confirms are byte for byte identical, and it never deletes anything. If you run it as root you can see and open everything on the system, so be careful what you do with it in that mode.

## License

MIT. See [LICENSE](LICENSE).

Bundles the Inter font, which is under the SIL Open Font License (see `assets/Inter-OFL.txt`).

## Development

Built with AI assistance. The design, decisions and testing are mine, and every change was run and checked on real hardware before it went in. Found a bug? Open an issue.
