# bloatmap

A disk usage map for Linux. Point it at a folder and it shows everything as nested blocks sized by how much space they actually take up, colored by file type. Click around, zoom in, and find out where your disk went.

I wanted something that felt instant on a big drive, so speed was the main goal. On my machine it scans a home folder with around 6 million files in under a second (warm cache), and the map stays smooth while you pan and zoom through all of it.

![Overview](docs/overview.png)

## What it does

- **Fast scanning.** Parallel directory reads with `statx`. Stays on one filesystem and skips btrfs snapshots, so you don't get the same files counted ten times.
- **Real sizes.** Sizes are what's allocated on disk, not the apparent file size. Hardlinked files are only counted once. On a drive that compresses (btrfs), files show the size before compression, since reading the compressed one needs root.
- **Treemap you can actually use.** Scroll to zoom, drag to pan, double-click to go into a folder. Hover anything for its full path, size and share of the total.
- **Collections.** It picks out games (Steam, Heroic, Lutris and so on), AI models, build output, caches, containers and VMs, and the trash. Click one to see only that.
- **File type filters.** Images, video, audio, archives, code, documents and more. You can stack them with collections, so "images inside games" is two clicks.
- **What hasn't changed in ages.** Pick "not changed in" 6 months, 1 year, 2 years or 5 years to see only files that old, with how much space each covers. It stacks with collections and file types, so "video not changed in 2 years" is two clicks. Hovering a file shows when it last changed. It goes by when a file was last modified, since many systems never record when a file was opened.
- **Folder tree and go-to box.** A folder list on the left with the same right-click menu and keys as the map; pointing at a row outlines it on the map. A path box (Ctrl+L) with suggestions, and a Places menu for your home folders and the drives mounted under `/run/media`, `/media` and `/mnt`.
- **What deleting would really free.** Right-click anything and it checks whether the space is shared with snapshots, reflinked copies or hardlinks elsewhere. On btrfs that number can be very different from the file size, and for compressed files it says "up to".
- **Duplicate finder.** Finds identical files of 1 MB or more and, on btrfs, XFS or bcachefs, can merge them so they share the same blocks on disk. Nothing gets deleted and every file stays where it is. The kernel checks the contents match before it merges anything.
- **File actions.** Rename, move, copy, move to trash or delete permanently, right from the map. Trash, rename and move can be undone (Ctrl+Z), unless the item was changed or replaced since: then it stays where it is. Copies on btrfs or XFS are reflinks, so they're instant and take no extra space. Moving to another drive copies first and only removes the original once the copy is safely on the drive. If something was added or changed there in the meantime, that stays where it was and the message names it. Copies keep the original's dates, and a copy that won't fit, or has names the other drive can't store, is refused before it starts. The map updates in place, no rescan.
- **Pick several at once.** Tick the boxes in the folder list, or Ctrl+click items there or on the map, or Shift+click a range in the list, then move, copy, trash or delete them together. One question covers all of them, one password covers any that need it, and one Ctrl+Z puts a batch back. If anything in the selection is inside a backup, nothing is changed.
- **Restore from trash.** Items in the trash can be put back where they came from.
- **Open in your file manager or terminal.** Works with most file managers and a long list of terminals (ghostty, kitty, alacritty, foot, wezterm, GNOME Terminal, Konsole, and others). Set `$TERMINAL` if yours isn't picked up.
- **Follows your system theme.** Dark or light from the desktop, plus colors from KDE, GTK (Adwaita, matugen, pywal and similar) or Kvantum. It updates live if your theme changes.
- **Preferences.** Theme (follow the system, dark or light), interface size, GB or GiB, whether it opens your home folder or the last one, folder names on the map, zoom animation, whether to ask before trashing, and whether to allow deleting and moving on network drives. Saved in `~/.config/bloatmap/settings.conf`.
- **Other users' files.** If your own permissions aren't enough to rename, move, copy or delete something, it first asks whether to do it as root, listing everything it would do with full paths, and then for your password (through polkit), for that one action, every time. Those can't be undone with Ctrl+Z, and they can't go to your trash, since root's files don't belong there.
- **Drive aware.** Copying a file of 4 GiB or more to a FAT drive (most USB sticks) is stopped before it starts, with a hint to use exFAT. Network shares (NFS, SMB, sshfs and similar) are marked in Places, and a note says when you're scanning one. Other people may be using the files on a share, and bloatmap can't lock them out, so there it only copies: to and from it, and moving things from your PC onto it, which can't be undone from bloatmap then. Deleting, trashing, renaming and moving what's on it is off until you allow it in Preferences. A folder that your own PC shares with others looks like any local folder, so this doesn't cover it. If a share stops answering, the window doesn't freeze, and a stuck scan can be cancelled.
- **Rescan as root.** If you want to see the whole system, it can relaunch itself as root through your desktop's password prompt. It warns you first, the title says ROOT and the top bar is red, so you always know. In that window it always asks before trashing, and dialogs show full paths. What you trash in that window goes to root's trash, not yours.

![Filtering to games](docs/filter.png)

![Only files not changed in a year](docs/age.png)

![Video not changed in 2 years](docs/age-video.png)

![Right-click menu](docs/menu.png)

![Several items picked in the folder list](docs/select.png)

## What it doesn't do yet

It's Linux only. It uses Linux specific calls for scanning and the btrfs/XFS features, so a Mac or Windows port isn't planned.

## Install

Download the [latest release](https://github.com/j-cardell/bloatmap/releases/latest). It's for x86_64, as an AppImage and as a plain tarball. (On ARM, `packaging/build.sh` should build the same files, but that's untested: nobody working on this has the hardware.) Both work on any glibc distro from about 2018 on: Ubuntu 18.10+, Debian 10+, RHEL/Alma/Rocky 8+, and current Fedora, openSUSE, Arch, Mint and so on.

**AppImage**, one file, nothing to install:

```sh
chmod +x bloatmap-*.AppImage
./bloatmap-*.AppImage
```

It doesn't need the old libfuse2 package. If FUSE isn't available at all (inside some containers, for example), run it with `--appimage-extract-and-run`.

**Tarball**, if you'd rather have a normal binary:

```sh
tar xzf bloatmap-*-linux.tar.gz
cd bloatmap-*/
install -Dm755 bloatmap ~/.local/bin/bloatmap
install -Dm644 bloatmap.desktop ~/.local/share/applications/bloatmap.desktop
install -Dm644 bloatmap.svg ~/.local/share/icons/hicolor/scalable/apps/bloatmap.svg
```

`~/.local/bin` needs to be on your PATH for the menu entry to find it. Use `/usr/local` instead of `~/.local` (with sudo) to install it for every user.

On NixOS, run the AppImage with `appimage-run`. On musl distros like Alpine, build it from source.

## Updates

bloatmap doesn't go online unless you let it. The first time it runs it asks whether to check for new versions at startup, and if you'd rather not, whether to tell you about security fixes only. You can change that in Edit > Preferences, or check yourself with Help > Check for updates.

A check asks GitHub for this project's list of releases (with `curl`) and sends nothing about you or your files. GitHub sees your IP address, like it does when you open the page. bloatmap never downloads or installs anything by itself, and never checks when running as root.

If you keep your AppImages in [Gear Lever](https://github.com/mijorus/gearlever), or use [AppImageUpdate](https://github.com/AppImage/AppImageUpdate), they find new versions of bloatmap and can install them for you.

## Building

You need a recent stable Rust (1.95 or newer) and a GPU that supports Vulkan or OpenGL.

```sh
git clone https://github.com/j-cardell/bloatmap
cd bloatmap
cargo build --release
./target/release/bloatmap            # scans your home folder
./target/release/bloatmap /some/path # or any folder you want
```

Runs on Wayland and X11.

Tests run with `cargo test`. The reflink and merge checks only run when the repo sits on btrfs or XFS, and are skipped elsewhere. The filesystem tests in a VM are described in [vm/README.md](vm/README.md).

## Controls

| | |
|---|---|
| Scroll | Zoom |
| Drag | Pan |
| Double-click | Go into a folder |
| Backspace or mouse back | Up one level |
| Home | Back to the top |
| Right-click | Actions |
| Ctrl+click, or the checkbox in the folder list | Add to the selection, or take out of it |
| Shift+click (folder list) | Select a range |
| Del | Move the item under the pointer to the trash (or the whole selection, if it's part of it) |
| Shift+Del | Delete permanently (asks first) |
| F2 | Rename |
| Ctrl+Z | Undo |
| Ctrl+L | Go to a folder |
| Esc | Clear the selection, then the filter. On the scanning screen, cancel the scan (rescanning one folder has a Cancel button) |
| F5 | Rescan |
| Ctrl+, | Preferences |
| Ctrl+Q | Quit |

Right-click and the Del and F2 keys work the same on the map and in the folder list. Tab reaches the rows of the list too, and Del and F2 then work on that row.

## Safety

bloatmap only reads unless you ask it to do something. Nothing ever overwrites an existing file: if the destination exists, the action stops. A copy is written under a temporary name and only gets its real name once it's complete, so one that fails partway (a full drive, a share that drops out) never leaves a half-written file looking like the real thing. It won't move or delete mount points, bind mounts, btrfs subvolumes or snapshots, and it won't delete, move, rename or trash a folder if another drive is mounted somewhere inside it. On shared drives it only uses a trash folder that belongs to you, and Restore only works from real trash folders. From a drive's own trash it only puts things back on that drive. The folders a system can't do without (`/usr`, `/etc`, `/boot`, `/home` and so on) and home folders themselves are never moved, renamed, trashed or deleted, not even as root. What's inside them can be. In root mode, copies and moves keep the original owner. A copy of a program that runs as its owner (setuid) is an ordinary program, and so is one moved off a drive where the system ignores that, like a USB stick. Permanent delete always asks first, and the trash is the default.

Backups get extra care, since they're what you reach for on your worst day. bloatmap checks the real location of everything it's about to change, through symlinks and every folder above it, and looks through everything in a folder before it moves, renames or deletes it. With several items picked, all of them are checked before the first is changed:

- btrfs snapshots (confirmed by the kernel, also through bind mounts), ZFS snapshots, Snapper snapshots, Borg, restic and Kopia repositories and Windows restore points are never changed. There's no override. You can still look around and copy things out.
- Timeshift (rsync mode), Back In Time and rsnapshot backups are plain folders, so they're read-only by default. If you really need to change one, you can unlock it after a few warnings, for 10 minutes. That goes for a folder that has one in it, too. The top bar stays orange while it's unlocked.
- A folder that only has a backup-sounding name gets a note, and nothing else.

A system booted from a btrfs snapshot after a rollback is still your running system, so it stays editable. Duplicate merging leaves a set of copies alone if any of them is inside a backup. If a read error keeps bloatmap from telling whether something is a backup, it treats it as one and changes nothing.

The duplicate merge only shares blocks between files that the kernel confirms are byte for byte identical, and it never deletes anything. `packaging/attack.sh` tries to break all of this in a throwaway container, and runs on every pull request. `packaging/fs-matrix.sh` boots a throwaway Fedora VM and runs everyday file actions, as root and as a normal user, and the attacks on ext4, XFS, btrfs, F2FS, FAT, exFAT, NTFS, NFS and SMB, plus the normal tests on the ones that are drives of their own and hold links (not FAT, exFAT or the network shares). It also fills a btrfs drive past 95% and runs everything again, and can make the network shares slow and lossy, drop out mid-copy, or stop answering for 45 seconds the way a busy NAS does. [vm/README.md](vm/README.md) covers what you need to run it yourself. If you run it as root you can see and open everything on the system, so be careful what you do with it in that mode.

## Files it keeps, and removing it

bloatmap keeps one file of its own: your preferences, in `~/.config/bloatmap/settings.conf` (or `$XDG_CONFIG_HOME/bloatmap/` if you've set that). There's no database, log or scan history. If your system has no private folder for running programs (`$XDG_RUNTIME_DIR`), it makes an empty `~/.cache/bloatmap` for the AppImage to unpack into while it runs as root.

If you ever used "Rescan as root", the root window keeps its own copy in `/root/.config/bloatmap/`.

To remove it completely:

```sh
rm -rf ~/.config/bloatmap ~/.cache/bloatmap
sudo rm -rf /root/.config/bloatmap   # only if you used root mode
```

Then delete the program itself: the `.AppImage` file, or for the tarball install

```sh
rm ~/.local/bin/bloatmap ~/.local/share/applications/bloatmap.desktop ~/.local/share/icons/hicolor/scalable/apps/bloatmap.svg
```

or the folder you built it in.

Things you moved to the trash with bloatmap go to the normal desktop trash, the same one your file manager uses (`~/.local/share/Trash`, or a `.Trash-1000` style folder at the top of other drives). They belong to you, not to the app, so removing bloatmap leaves them alone. Empty the trash as usual if you want them gone. What you trashed in the root window is in root's trash, `/root/.local/share/Trash` or `.Trash-0` at the top of other drives, and emptying yours doesn't touch it.

## License

MIT. See [LICENSE](LICENSE).

Bundles the Inter font, which is under the SIL Open Font License (see `assets/Inter-OFL.txt`).

## Development

Built with AI assistance. The design, decisions and testing are mine. Every change is tested before it goes in: day to day on my own machine, and anything that moves or deletes files in a throwaway VM, across ten filesystems and network shares, including ones that stall or drop out mid-copy. Found a bug? Open an issue.
