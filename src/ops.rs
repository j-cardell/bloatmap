//! Changing files: trash, delete, rename, move, copy. Each op reports what changed on disk as paths
//! (removed, added) so the app can patch its tree in place, and how to undo it where that's possible.
//! Nothing here ever overwrites: an existing destination is an error, not a replacement.
use crate::trash;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::io::{Error, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Change { pub removed: Vec<PathBuf>, pub added: Vec<PathBuf> }

#[derive(Debug)]
pub enum Undo { Restore { item: PathBuf, info: PathBuf }, MoveBack { now: PathBuf, was: PathBuf }, Batch(Vec<Undo>) }

impl Undo {
    pub fn paths(&self) -> Vec<PathBuf> {
        match self {
            Undo::Restore { item, .. } => vec![item.clone()],
            Undo::MoveBack { now, was } => vec![now.clone(), was.clone()],
            Undo::Batch(us) => us.iter().flat_map(Undo::paths).collect(),
        }
    }
}

/// `partial`: the op failed after changing something, so the app must rescan instead of trusting its tree.
/// `denied`: refused by file permissions and nothing was changed, so it can be retried as root.
#[derive(Debug)]
pub struct Fail { pub msg: String, pub partial: bool, pub denied: bool }
impl From<Error> for Fail {
    fn from(e: Error) -> Self { Fail { denied: e.kind() == std::io::ErrorKind::PermissionDenied, msg: e.to_string(), partial: false } }
}
fn fail(msg: impl Into<String>) -> Fail { Fail { msg: msg.into(), partial: false, denied: false } }
fn partial(msg: impl Into<String>) -> Fail { Fail { msg: msg.into(), partial: true, denied: false } }
pub type Result<T> = std::result::Result<T, Fail>;

/// Device and mount id. A btrfs subvolume changes the device; a bind mount on the same drive only
/// changes the mount id (kernels before 5.8 report 0 for it, so only the device counts there).
fn where_(p: &Path) -> std::io::Result<(u32, u32, u64)> {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    let s = statx(CWD, p, AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT, StatxFlags::MNT_ID)?;
    Ok((s.stx_dev_major, s.stx_dev_minor, if s.stx_mask & StatxFlags::MNT_ID.bits() != 0 { s.stx_mnt_id } else { 0 }))
}

/// Snapshots and backups are never changed (see backups.rs); copying out of them is fine.
pub(crate) fn not_backup(p: &Path) -> Result<()> { crate::backups::check(p).map_err(fail) }

/// Run `f` on `paths` with each one's parent folder opened first: `f` gets `/proc/self/fd/N/name`, which
/// always leads into that open folder. So the checks and the change are certain to be about the same
/// item, even if someone swaps a folder above it for a symlink in between.
pub(crate) fn pinned<T, const N: usize>(paths: [&Path; N], f: impl FnOnce([&Path; N]) -> Result<T>) -> Result<T> {
    let mut pins = Vec::with_capacity(N);
    for p in paths {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return Err(fail("that's the top of the filesystem")) };
        let fd = open_dir(if dir.as_os_str().is_empty() { Path::new(".") } else { dir })?;
        let at = proc_path(&fd);
        pins.push((fd, at.join(name), at, dir));
    }
    f(std::array::from_fn(|i| pins[i].1.as_path())).map_err(|mut e| {
        for (_, _, at, dir) in &pins { e.msg = e.msg.replace(&format!("{}/", at.display()), &format!("{}/", dir.display().to_string().trim_end_matches('/'))); }
        e
    })
}

pub(crate) fn proc_path(fd: &OwnedFd) -> PathBuf {
    use std::os::fd::AsRawFd;
    format!("/proc/self/fd/{}", fd.as_raw_fd()).into()
}

/// Open a folder to act in. As root, a symlink on the way is only followed if root or the person who gave
/// the password made it (`/home` -> `/var/home` is fine): anyone else could be pointing us at a folder
/// only root can change.
pub(crate) fn open_dir(dir: &Path) -> Result<OwnedFd> {
    let id = |k| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    // One of our own handles (`pinned`) is taken as it is: looking its path up again could lead elsewhere,
    // and in a rootless container `/proc/self` itself is a link that belongs to nobody we trust.
    if !rustix::process::geteuid().is_root() || dir.parent() == Some(Path::new("/proc/self/fd")) {
        use rustix::fs::{open, Mode, OFlags};
        return Ok(open(dir, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(Error::from)?);
    }
    open_dir_trusting(dir, &[Some(0), id("PKEXEC_UID"), id("SUDO_UID")])
}

fn open_dir_trusting(dir: &Path, trusted: &[Option<u32>]) -> Result<OwnedFd> {
    use rustix::fs::{fstat, open, openat, readlinkat, FileType, Mode, OFlags};
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let top = || open("/", flags | OFlags::DIRECTORY, Mode::empty()).map_err(Error::from);
    let parts = |p: &Path| p.components().rev().map(|c| c.as_os_str().to_os_string()).collect::<Vec<_>>();
    let (mut at, mut left, mut links) = (top()?, parts(&std::path::absolute(dir)?), 0);
    while let Some(name) = left.pop() {
        if name == "/" { at = top()?; continue; }
        // DIRECTORY: also mounts an automount folder, like walking into it by path would.
        match openat(&at, &name, flags | OFlags::DIRECTORY, Mode::empty()) {
            Ok(fd) => at = fd,
            Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                let link = openat(&at, &name, flags, Mode::empty()).map_err(Error::from)?;
                let st = fstat(&link).map_err(Error::from)?;
                if FileType::from_raw_mode(st.st_mode) != FileType::Symlink { return Err(Error::from(ErrorKind::NotADirectory).into()); }
                links += 1;
                if links > 40 { return Err(fail("too many symlinks in that path")); }
                if !trusted.contains(&Some(st.st_uid)) {
                    return Err(fail(format!("“{}” in that path is a symlink another user made; bloatmap won't follow it as root", name.to_string_lossy())));
                }
                let target = readlinkat(&link, "", Vec::new()).map_err(Error::from)?;
                left.extend(parts(Path::new(OsStr::from_bytes(target.as_bytes()))));
            }
            Err(e) => return Err(Error::from(e).into()),
        }
    }
    Ok(at)
}

/// Mount points and btrfs subvolumes/snapshots are never moved or deleted.
fn guard(path: &Path) -> Result<()> {
    let md = std::fs::symlink_metadata(path)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| fail("that's the top of the filesystem"))?;
    if md.is_dir() && where_(&parent.join("."))? != where_(path)? { // "/.": the folder itself, if `parent` is a link to it
        return Err(fail("that's a separate mount or btrfs subvolume; bloatmap won't move or delete those"));
    }
    Ok(())
}

/// Look through everything in the folder `top` before it goes anywhere: no backup may go along. With
/// `emptying`, its files are about to be removed one by one, which would also empty any drive or subvolume
/// mounted somewhere inside.
fn nothing_protected_inside(top: &Path, emptying: bool) -> Result<()> {
    if !std::fs::symlink_metadata(top)?.is_dir() { return Ok(()); }
    let (rules, named) = (crate::backups::Rules::read(), real(top)); // backups are recognised by their real path
    let mut stack = vec![(top.to_path_buf(), where_(top)?, false)];
    while let Some((d, at, subvol)) = stack.pop() {
        let shown = named.join(d.strip_prefix(top).expect("inside top"));
        let entries = match std::fs::read_dir(&d) {
            Err(e) if e.kind() == ErrorKind::NotFound && d != top => continue, // gone since we listed it
            // Not "nothing there": as root it can be looked into.
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return Err(Fail { denied: true, ..fail(format!("{} can't be read, so there's no telling if a backup is in it", shown.display())) }),
            r => r?,
        };
        let mut names = vec![];
        for e in entries {
            let e = e?;
            names.push(e.file_name());
            if !e.file_type()?.is_dir() { continue; } // file_type doesn't follow symlinks
            let p = e.path();
            let w = match where_(&p) { Err(e) if e.kind() == ErrorKind::NotFound => continue, w => w? };
            if emptying && w != at { return Err(fail(format!("{} is another drive or subvolume mounted inside; bloatmap won't delete through it", p.display()))); }
            if w.2 == at.2 { stack.push((p, w, w != at)); } // another drive mounted there stays where it is
        }
        if let Some(e) = rules.refusal_below(&shown, &names, subvol) { return Err(fail(e)); }
    }
    Ok(())
}

/// `p`, and everything in it, may be moved or renamed.
fn unprotected(p: &Path) -> Result<()> { not_backup(p)?; nothing_protected_inside(p, false) }

/// The same question about a path from the window, before the first of several items is changed.
pub(crate) fn may_change(path: &Path) -> Result<()> { pinned([path], |[p]| unprotected(p)) }

/// `p` with its parent folder's symlinks resolved, so "is this inside that" checks can't be fooled.
fn real(p: &Path) -> PathBuf {
    match (p.parent().and_then(|d| std::fs::canonicalize(d).ok()), p.file_name()) {
        (Some(d), Some(n)) => d.join(n),
        _ => p.to_path_buf(),
    }
}

fn name_of(path: &Path) -> Result<OsString> { Ok(path.file_name().ok_or_else(|| fail("no file name"))?.to_os_string()) }

/// Whether something has this name. Only "not found" means no: a share that has dropped answers every
/// question with an error.
fn is_there(p: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(p) { Ok(_) => Ok(true), Err(e) if e.kind() == ErrorKind::NotFound => Ok(false), Err(e) => Err(e) }
}

/// The names in the folder of `p` that are its own but for upper and lower case.
fn same_but_case(p: &Path) -> std::io::Result<Vec<OsString>> {
    let low = |n: &OsStr| n.to_string_lossy().to_lowercase();
    let want = low(p.file_name().unwrap_or_default());
    let list = std::fs::read_dir(p.parent().unwrap_or(Path::new("/")))?.map(|e| e.map(|e| e.file_name())).collect::<std::io::Result<Vec<_>>>()?;
    Ok(list.into_iter().filter(|n| low(n) == want).collect())
}

/// Whether `from` and `to` are one file whose name only changes between upper and lower case, on a drive that
/// takes both for the same name (FAT, exFAT, SMB, ext4 with casefold). Then the folder lists only the old one,
/// though the new one is "there" too. Not by inode number: SMB makes those up.
fn only_case_differs(from: &Path, to: &Path) -> bool {
    real(from).parent() == real(to).parent() && from.file_name() != to.file_name()
        && same_but_case(to).is_ok_and(|n| n.len() == 1 && Some(n[0].as_os_str()) == from.file_name())
}

/// Rename through another name: asked directly, those drives say yes and leave the name as it was.
fn change_case(from: &Path, to: &Path) -> Result<()> {
    let mut via = name_of(to)?;
    via.push(format!(".renaming-{}", std::process::id()));
    let via = to.with_file_name(via);
    rename_noreplace(from, &via)?;
    // SMB remembers for a second or so that a name was there. Until then it refuses, or says yes and does
    // nothing. The folder's list knows better.
    let give = |name: &Path| -> std::io::Result<()> {
        for wait in [200, 1100, 1500, 2500, 0] { // asking all the time would keep the old answer alive
            match rename_noreplace(&via, name) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists && same_but_case(name)?.is_empty() => {}
                r => { r?; if !is_there(&via)? { return Ok(()); } }
            }
            std::thread::sleep(std::time::Duration::from_millis(wait));
        }
        Err(Error::other("the drive didn't take the new name"))
    };
    give(to).map_err(|e| match give(from) {
        Ok(()) => e.into(),
        Err(_) => partial(format!("{e}; it's called {} now", via.display())),
    })
}

pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    use rustix::io::Errno;
    let exists = || Error::new(ErrorKind::AlreadyExists, format!("{} already exists", to.display()));
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => Err(exists()),
        // NFS, SMB and some FUSE drives don't support the no-replace flag at all.
        // shortcut: check-then-rename can lose a race with someone creating `to` at that moment; fine for network drives.
        Err(Errno::INVAL) => {
            if is_there(to)? { return Err(exists()); }
            std::fs::rename(from, to).map_err(|e| if e.raw_os_error() == Some(libc::EINVAL) {
                Error::new(ErrorKind::InvalidInput, "that drive doesn't allow this name (FAT and exFAT refuse some characters)")
            } else { e })
        }
        Err(e) => Err(e.into()),
    }
}

/// FAT and exFAT don't store owners: everything belongs to whoever mounted the drive.
const MSDOS: i64 = 0x4d44;
const EXFAT: i64 = 0x2011_BAB0;
const SMB2: i64 = 0xFE53_4D42;
const CIFS: i64 = 0xFF53_4D42;
fn fs_type(p: &Path) -> i64 { rustix::fs::statfs(p).map_or(0, |s| s.f_type) }
fn has_owners(p: &Path) -> bool { !matches!(fs_type(p), MSDOS | EXFAT) }

const EXT4: i64 = 0xEF53; // ext2/3/4 share it

/// Say before copying, not after an hour, when it can't work: sockets, pipes and devices can't be copied,
/// FAT (most USB sticks) can't hold a file of 4 GiB or more, FAT, exFAT and most SMB shares can't hold
/// symlinks, and a copy needs that much free space, unless the drive can share it with the original.
/// Hardlinked files are counted once per name, because the copy makes each one a separate file.
fn fits_on(path: &Path, dir: &Path, moving: bool) -> Result<()> {
    #[derive(Default)]
    struct Walk { total: u64, biggest: Option<(u64, PathBuf)>, linked: u64, symlinks: u64, special: Option<PathBuf> }
    fn walk(p: &Path, w: &mut Walk) {
        let Ok(m) = std::fs::symlink_metadata(p) else { return };
        if m.is_dir() {
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() { walk(&e.path(), w); }
        } else if m.is_file() {
            w.total += m.len(); // apparent size: a sparse file is written out in full
            w.linked += (m.nlink() > 1) as u64;
            if w.biggest.as_ref().is_none_or(|b| m.len() > b.0) { w.biggest = Some((m.len(), p.into())); }
        } else if m.is_symlink() {
            w.symlinks += 1;
        } else { w.special.get_or_insert_with(|| p.into()); }
    }
    let (from, to) = (fs_type(path), fs_type(dir));
    let dev = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.dev()).ok();
    let same = dev(path) == dev(&dir.join("."));
    if moving && same { return Ok(()); } // a rename: nothing is copied
    let mut w = Walk::default();
    walk(path, &mut w);
    if let Some(p) = w.special { return Err(fail(format!("{} is a socket, pipe or device, and those can't be copied", p.display()))); }
    if let Some((len, p)) = w.biggest.as_ref().filter(|b| to == MSDOS && from != MSDOS && b.0 > u32::MAX as u64) {
        return Err(fail(format!(
            "“{}” is {:.1} GB, and this drive is FAT, which can't hold a single file of 4 GiB (4.29 GB) or more. Reformatting the drive as exFAT would fit it",
            p.file_name().unwrap_or_default().to_string_lossy(), *len as f64 / 1e9)));
    }
    if w.symlinks > 0 && !same && !holds_symlinks(dir) {
        return Err(fail(format!("it has {} symlink{}, and this drive can't store symlinks (FAT, exFAT and most SMB shares can't)",
            w.symlinks, if w.symlinks == 1 { "" } else { "s" })));
    }
    // Some drives (FUSE) don't say how big they are. Then the copy has to find out.
    let Some(s) = rustix::fs::statvfs(dir).ok().filter(|s| s.f_blocks > 0) else { return Ok(()) };
    // Root may use ext4's reserved blocks; btrfs's raw free count includes space nobody can use.
    let free = if to == EXT4 && rustix::process::geteuid().is_root() { s.f_bfree } else { s.f_bavail } * s.f_frsize;
    // shortcut: the biggest file speaks for all; if others can't share space, the copy fails when the drive is full and cleans up.
    if w.total <= free || w.biggest.is_some_and(|(_, p)| can_clone(&p, dir)) { return Ok(()); }
    let links = if w.linked > 0 { format!(" That counts {} hardlinked files once per name, since copies of them are separate files.", w.linked) } else { String::new() };
    Err(fail(format!("this needs {:.1} GB and the drive has {:.1} GB free.{links}", w.total as f64 / 1e9, free as f64 / 1e9)))
}

/// Make `out` share its contents with `src` (a reflink): instant, and no extra space. btrfs, XFS and
/// bcachefs can, within one drive.
fn clone(src: &std::fs::File, out: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    const FICLONE: libc::c_ulong = 0x40049409;
    // SAFETY: both fds are open for the duration of the call.
    unsafe { libc::ioctl(out.as_raw_fd(), FICLONE, src.as_raw_fd()) == 0 }
}

/// Whether a copy of `file` in `dir` can share its space, found by making one and removing it. The
/// filesystem type can't tell: ext4 never can, and on btrfs it depends on the file (`chattr +C`).
fn can_clone(file: &Path, dir: &Path) -> bool {
    let Ok(src) = std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file) else { return false };
    let probe = dir.join(format!("{PART}test-{}", std::process::id()));
    let Ok(out) = std::fs::File::options().write(true).create_new(true).open(&probe) else { return false };
    let ok = clone(&src, &out);
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Whether symlinks can be made in `dir`, found by making one and removing it. The filesystem type can't
/// tell: an SMB share holds them or not depending on how it was mounted (mfsymlinks).
fn holds_symlinks(dir: &Path) -> bool {
    let probe = dir.join(format!(".bloatmap-symlink-test-{}", std::process::id()));
    match std::os::unix::fs::symlink(".", &probe) {
        Ok(()) => { let _ = std::fs::remove_file(&probe); true }
        Err(e) => !no_symlinks(&e),
    }
}

/// The errors drives without symlinks give when asked for one: FAT and exFAT EPERM, SMB EOPNOTSUPP.
fn no_symlinks(e: &Error) -> bool { matches!(e.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP)) }

/// Move `from` to the full path `to`. Same filesystem: one atomic rename. Another filesystem: copy
/// everything, then remove what was copied from the original; if the copy fails, the partial copy is
/// removed and the original is untouched.
fn move_path(from: &Path, to: &Path) -> Result<()> {
    guard(from)?;
    if real(to).starts_with(real(from)) { return Err(fail("can't move a folder into itself")); }
    // Once SMB has been asked about the new name, it holds on to it and no longer takes the rename: don't ask.
    if matches!(to.parent().map(fs_type), Some(SMB2 | CIFS)) && only_case_differs(from, to) { return change_case(from, to); }
    match rename_noreplace(from, to) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            nothing_protected_inside(from, true)?;
            removable(from)?;
            let copied = copy_new(from, to, true)?;
            finish_move(from, to, &copied)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists && only_case_differs(from, to) => change_case(from, to),
        r => Ok(r?),
    }
}

/// Whether your permissions let you remove `top` and everything in it, asked before an hour of copying.
fn removable(top: &Path) -> Result<()> {
    use rustix::fs::{accessat, Access, AtFlags, CWD};
    use rustix::io::Errno;
    let me = rustix::process::geteuid();
    let no = |p: &Path| Fail { denied: true, ..fail(format!("you don't have permission to remove {}", p.display())) };
    let may_empty = |d: &Path| match accessat(CWD, d, Access::WRITE_OK | Access::EXEC_OK, AtFlags::EACCESS) {
        Ok(()) => Ok(()),
        Err(Errno::ACCESS | Errno::PERM) => Err(no(d)),
        Err(Errno::ROFS) => Err(fail("the drive it's on is read-only, so it can be copied but not moved")),
        Err(e) => Err(Error::from(e).into()),
    };
    // In a sticky folder like /tmp, only the owner of a file (or of the folder) may remove it.
    let sticky = |d: &Path| -> std::io::Result<bool> { let m = std::fs::metadata(d)?; Ok(m.mode() & 0o1000 != 0 && m.uid() != me.as_raw()) };
    let parent = top.parent().unwrap_or(Path::new("/"));
    may_empty(parent)?;
    if me.is_root() { return Ok(()); }
    if sticky(parent)? && std::fs::symlink_metadata(top)?.uid() != me.as_raw() { return Err(no(top)); }
    let mut stack = if std::fs::symlink_metadata(top)?.is_dir() { vec![top.to_path_buf()] } else { vec![] };
    while let Some(d) = stack.pop() {
        let sticky = sticky(&d)?;
        for (i, e) in std::fs::read_dir(&d)?.enumerate() {
            let e = e?;
            if i == 0 { may_empty(&d)?; } // an empty folder needs no permission of its own
            if sticky && e.metadata()?.uid() != me.as_raw() { return Err(no(&e.path())); }
            if e.file_type()?.is_dir() { stack.push(e.path()); }
        }
    }
    Ok(())
}

/// What a copy took, so that a move removes that from the original and nothing else.
#[derive(Debug)]
enum Copied { Item(Stamp), Folder(HashMap<OsString, Copied>) }

/// How something looked when its copy began. No inode number: FAT and some shares make those up as they go.
#[derive(Debug)]
struct Stamp { dev: u64, size: i64, modified: (i64, i64), changed: (i64, i64), links: u64 }

impl Stamp {
    fn of(st: &rustix::fs::Stat) -> Stamp {
        Stamp { dev: st.st_dev, size: st.st_size, modified: (st.st_mtime as _, st.st_mtime_nsec as _), changed: (st.st_ctime as _, st.st_ctime_nsec as _), links: st.st_nlink as _ }
    }
    fn still(&self, now: &Stamp) -> bool {
        (self.dev, self.size, self.modified) == (now.dev, now.size, now.modified)
            // Removing another name of the same file changes this time too.
            && (self.changed == now.changed || self.links > 1)
    }
}

/// The second half of a move to another drive: the copy is at `to`, now the original goes. Not files that
/// were added or changed since they were copied: those stay, and are named.
fn finish_move(from: &Path, to: &Path, copied: &Copied) -> Result<()> {
    // The copy got its real name after the drive last confirmed it.
    let landed = || -> std::io::Result<()> { Ok(rustix::fs::syncfs(std::fs::File::open(to.parent().unwrap_or(Path::new("/")))?)?) };
    landed().map_err(|e| partial(format!("copied to {}, but the drive didn't confirm it ({e}), so the original is still there too", to.display())))?;
    let mut rest = Rest::default();
    let parent = open_dir(from.parent().unwrap_or(Path::new("/")))?;
    remove_copied(parent.as_fd(), &name_of(from)?, copied, from, &mut rest);
    if let Some((p, e)) = rest.error { return Err(partial(format!("copied to {}, but couldn't remove all of the original: {}: {e}", to.display(), p.display()))); }
    if rest.changed.is_empty() { return Ok(()); }
    let names: Vec<_> = rest.changed.iter().take(3).map(|p| p.display().to_string()).collect();
    let more = match rest.changed.len() - names.len() { 0 => String::new(), n => format!(" and {n} more") };
    Err(partial(format!("copied to {}, but these were added or changed meanwhile, so they're still where they were: {}{more}", to.display(), names.join(", "))))
}

#[derive(Default)]
struct Rest { changed: Vec<PathBuf>, error: Option<(PathBuf, Error)> }

/// Remove `name` in `dir` as far as it's what was copied, through open folder handles. `at`: its path, for messages.
fn remove_copied(dir: BorrowedFd, name: &OsStr, copied: &Copied, at: &Path, rest: &mut Rest) {
    use rustix::fs::{openat, statat, unlinkat, AtFlags, Dir, Mode, OFlags};
    use rustix::io::Errno;
    let check = |r: rustix::io::Result<()>, rest: &mut Rest| match r {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR | Errno::LOOP | Errno::ISDIR) => rest.changed.push(at.into()), // it became something else
        Err(e) => { rest.error.get_or_insert((at.into(), e.into())); }
    };
    match copied {
        Copied::Item(was) => match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            // shortcut: a change in the instant between this look and the removal is missed; Linux has no "remove if unchanged".
            Ok(st) if was.still(&Stamp::of(&st)) => check(unlinkat(dir, name, AtFlags::empty()), rest),
            Ok(_) => rest.changed.push(at.into()),
            Err(e) => check(Err(e), rest),
        },
        Copied::Folder(items) => {
            let fd = match openat(dir, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
                Ok(fd) => fd,
                Err(e) => return check(Err(e), rest),
            };
            let before = rest.changed.len();
            for (n, c) in items { remove_copied(fd.as_fd(), n, c, &at.join(n), rest); }
            for e in Dir::read_from(&fd).into_iter().flatten().flatten() {
                let n = OsStr::from_bytes(e.file_name().to_bytes());
                if n != "." && n != ".." && !items.contains_key(n) { rest.changed.push(at.join(n)); }
            }
            // Plain rmdir: it only takes an empty folder.
            if rest.changed.len() == before && rest.error.is_none() { check(unlinkat(dir, name, AtFlags::REMOVEDIR), rest); }
        }
    }
}

/// Remove a copy that didn't work out. Its folders may already be read-only, like the originals.
fn discard(copy: &Path) -> std::io::Result<()> {
    fn open_up(p: &Path) {
        use rustix::fs::{open, Mode, OFlags};
        let Ok(fd) = open(p, OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) else { return };
        let at = proc_path(&fd);
        let _ = std::fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        for e in std::fs::read_dir(&at).into_iter().flatten().flatten() { if e.file_type().is_ok_and(|t| t.is_dir()) { open_up(&e.path()); } }
    }
    match remove(copy) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => { open_up(copy); remove(copy) }
        r => r,
    }
}

fn remove(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }
}

/// What a copy is called until it's complete.
pub(crate) const PART: &str = ".bloatmap-part-";

/// Copy to a path that must not exist yet; on failure, remove what was created (only that).
/// Copied under a hidden name and renamed once complete, so a crash or a kill never leaves a
/// half-written file under the real name, where it would pass for the finished copy.
/// `moving`: the original goes away after this, so keep its group too (a copy gets the group new files get there).
fn copy_new(from: &Path, to: &Path, moving: bool) -> Result<Copied> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if is_there(to)? { return Err(Error::new(ErrorKind::AlreadyExists, format!("{} already exists", to.display())).into()); }
    let tmp = to.with_file_name(format!("{PART}{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    if is_there(&tmp)? { return Err(fail(format!("{} is in the way", tmp.display()))); }
    copy_all(from, &tmp, moving).and_then(|c| rename_noreplace(&tmp, to).map(|()| c)).map_err(|e| match discard(&tmp) {
        Ok(()) => e.into(),
        Err(_) if is_there(&tmp).is_ok_and(|x| !x) => e.into(),
        Err(r) => partial(format!("{e}; and the partial copy at {} couldn't be removed: {r}", tmp.display())),
    })
}

/// Copy `from` to `to`, which must not exist yet. After the two parent folders are opened, everything
/// goes through open folder handles and never follows a symlink, so nobody can redirect the copy by
/// swapping a folder for a symlink partway through, on either side.
fn copy_all(from: &Path, to: &Path, moving: bool) -> std::io::Result<Copied> {
    use rustix::fs::{open, Mode, OFlags};
    let parent = |p: &Path| p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf();
    let name = |p: &Path| p.file_name().map(|n| n.to_os_string()).ok_or_else(|| Error::other("no file name"));
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let (src, dst) = (open(parent(from), flags, Mode::empty())?, open(parent(to), flags, Mode::empty())?);
    let copied = copy_at(src.as_fd(), &name(from)?, dst.as_fd(), &name(to)?, moving, &mut None)?;
    // Written data can still fail to reach the drive after write() said yes (a share that stalls, a stick
    // pulled out), and closing a file doesn't report it. syncfs reports any such failure on this drive
    // since `dst` was opened, so a copy that didn't really land is never renamed into place as finished.
    rustix::fs::syncfs(&dst)?;
    Ok(copied)
}

/// The original's times, for the copy. Setting them is best effort: FAT rounds to 2 s and some shares
/// refuse, and a lost timestamp isn't worth failing a copy over.
fn times(st: &rustix::fs::Stat) -> rustix::fs::Timestamps {
    let ts = |s: i64, n: i64| rustix::fs::Timespec { tv_sec: s, tv_nsec: n as _ };
    rustix::fs::Timestamps { last_access: ts(st.st_atime as _, st.st_atime_nsec as _), last_modification: ts(st.st_mtime as _, st.st_mtime_nsec as _) }
}

/// Tags, access lists (ACLs) and, if the copy kept its owner, a program's capabilities. Best effort, like
/// times: FAT, exFAT and most shares can't hold them. Call before setting the mode: a read-only file
/// doesn't take tags. Security labels (SELinux) are left out: they depend on where a file is.
fn copy_xattrs(from: BorrowedFd, to: BorrowedFd, owned: bool) {
    use rustix::fs::{fgetxattr, flistxattr, fsetxattr, XattrFlags};
    let mut names = vec![0u8; 64 << 10]; // the most the kernel gives, for the list and for one value
    let mut value = names.clone();
    let Ok(n) = flistxattr(from, &mut names[..]) else { return };
    let mut names: Vec<&[u8]> = names[..n].split(|&b| b == 0).filter(|n| {
        n.starts_with(b"user.") || n.starts_with(b"system.posix_acl_") || (owned && (n.starts_with(b"trusted.") || *n == b"security.capability"))
    }).collect();
    names.sort_by_key(|n| n.starts_with(b"system.")); // last: an access list can take away your own right to write
    for name in names {
        let name = OsStr::from_bytes(name);
        if let Ok(n) = fgetxattr(from, name, &mut value[..]) { let _ = fsetxattr(to, name, &value[..n], XattrFlags::empty()); }
    }
}

/// `top`: the copy's own top folder (drive and inode), once it's made. Coming across it in the original means
/// the copy is being made inside what it copies, through a second mount, and would never end.
// shortcut: hardlinks inside a copied folder become separate files (fits_on counts the space); keep them if people ask.
fn copy_at(src: BorrowedFd, sname: &OsStr, dst: BorrowedFd, dname: &OsStr, moving: bool, top: &mut Option<(u64, u64)>) -> std::io::Result<Copied> {
    use rustix::fs::{fchmod, fchown, fstat, mkdirat, openat, statat, AtFlags, Dir, FileType, Gid, Mode, OFlags, Uid};
    let root = rustix::process::geteuid().is_root();
    let st = statat(src, sname, AtFlags::SYMLINK_NOFOLLOW)?;
    let (kind, owner) = (FileType::from_raw_mode(st.st_mode), (Some(Uid::from_raw(st.st_uid)), Some(Gid::from_raw(st.st_gid))));
    let changed = || Error::other(format!("{} changed while it was being copied", sname.to_string_lossy()));
    if kind == FileType::Symlink {
        let target = rustix::fs::readlinkat(src, sname, Vec::new()).map_err(|_| changed())?;
        // Not a permission problem: a password wouldn't help, so it mustn't read as one.
        rustix::fs::symlinkat(target.as_c_str(), dst, dname).map_err(Error::from).map_err(|e| if no_symlinks(&e) {
            Error::other(format!("this drive can't store symlinks, like “{}”", sname.to_string_lossy()))
        } else { e })?;
        // Where owners can't be set (root on NFS with root_squash), the link keeps the copier's, like files do.
        if root {
            match rustix::fs::chownat(dst, dname, owner.0, owner.1, AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::PERM) | Ok(()) => {}
                Err(e) => return Err(e.into()),
            }
        } else if moving { let _ = rustix::fs::chownat(dst, dname, None, owner.1, AtFlags::SYMLINK_NOFOLLOW); }
        let _ = rustix::fs::utimensat(dst, dname, &times(&st), AtFlags::SYMLINK_NOFOLLOW);
        return Ok(Copied::Item(Stamp::of(&st)));
    }
    if kind != FileType::Directory && kind != FileType::RegularFile {
        return Err(Error::other(format!("can't copy special file {}", sname.to_string_lossy()))); // never opened: devices can react to that
    }
    let fd = openat(src, sname, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).map_err(|e| if e == rustix::io::Errno::LOOP { changed() } else { e.into() })?;
    let st = fstat(&fd)?;
    if FileType::from_raw_mode(st.st_mode) != kind { return Err(changed()); }
    if *top == Some((st.st_dev, st.st_ino)) { return Err(Error::other("can't copy a folder into itself")); }
    // As root, copies keep their owner: otherwise a user's setuid program would become a root-owned
    // setuid copy, and a user's files moved across drives would end up belonging to root. Where the
    // owner can't be set (FAT, or root on NFS), the copy keeps the mode minus setuid/setgid.
    let mut mode = Mode::from_raw_mode(st.st_mode & 0o7777);
    let mut own = |fd: BorrowedFd| {
        let drop = |mode: &mut Mode, bits: u32| *mode = Mode::from_raw_mode(mode.as_raw_mode() & !bits);
        if root {
            return match fchown(fd, owner.0, owner.1) {
                Err(rustix::io::Errno::PERM) => { drop(&mut mode, 0o6000); Ok(false) }
                r => r.map(|()| true),
            };
        }
        // The copy is yours, so someone else's setuid program would now run as you. You can give a file to
        // any group you're in; with another group than the original's, setgid would mean the wrong one.
        if moving { let _ = fchown(fd, None, owner.1); }
        if st.st_uid != rustix::process::geteuid().as_raw() { drop(&mut mode, 0o4000); }
        if fstat(fd)?.st_gid != st.st_gid { drop(&mut mode, 0o2000); }
        Ok(false)
    };
    // FAT and exFAT refuse setuid, setgid and sticky (a shared folder's mode) instead of ignoring them.
    let chmod = |fd: BorrowedFd, mode: Mode| match fchmod(fd, mode) {
        Err(rustix::io::Errno::PERM) if mode.as_raw_mode() & 0o7000 != 0 => fchmod(fd, Mode::from_raw_mode(mode.as_raw_mode() & 0o777)),
        r => r,
    };
    if kind == FileType::Directory {
        mkdirat(dst, dname, Mode::RWXU)?; // opened up to the original's mode once filled
        // NOFOLLOW: if someone swapped a symlink in, this fails. A real folder of theirs could still be
        // swapped in, but nothing is redirected: every name inside is created fresh (EXCL) or fails.
        let out = openat(dst, dname, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(|_| changed())?;
        if top.is_none() { let o = fstat(&out)?; *top = Some((o.st_dev, o.st_ino)); }
        let mut items = HashMap::new();
        for e in Dir::read_from(&fd)? {
            let e = e?;
            let n = OsStr::from_bytes(e.file_name().to_bytes());
            if n == "." || n == ".." { continue; }
            let c = copy_at(fd.as_fd(), n, out.as_fd(), n, moving, top)?;
            if moving { items.insert(n.to_os_string(), c); }
        }
        let owned = own(out.as_fd())?; // before the mode: chown clears setuid/setgid
        copy_xattrs(fd.as_fd(), out.as_fd(), owned);
        chmod(out.as_fd(), mode)?;
        let _ = rustix::fs::futimens(&out, &times(&st)); // last: filling the folder changed its time
        Ok(Copied::Folder(items))
    } else {
        let out = openat(dst, dname, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::RUSR | Mode::WUSR)?;
        let owned = own(out.as_fd())?;
        let (mut src, mut out) = (std::fs::File::from(fd), std::fs::File::from(out));
        if !clone(&src, &out) { std::io::copy(&mut src, &mut out)?; }
        copy_xattrs(src.as_fd(), out.as_fd(), owned); // after the contents: writing clears capabilities
        chmod(out.as_fd(), mode)?;
        let _ = rustix::fs::futimens(&out, &times(&st));
        // As it was before the first byte was read: a change since then shows, also one while copying.
        Ok(Copied::Item(Stamp::of(&st)))
    }
}

pub fn delete(path: &Path) -> Result<Change> {
    pinned([path], |[p]| {
        not_backup(p)?;
        guard(p)?;
        nothing_protected_inside(p, true)?;
        // Stopped by permissions partway: finishing as root is still what was asked for.
        remove(p).map_err(|e| Fail { denied: e.kind() == ErrorKind::PermissionDenied, ..partial(e.to_string()) })
    })?;
    Ok(Change { removed: vec![path.into()], added: vec![] })
}

pub fn rename(path: &Path, new_name: &str) -> Result<(Change, Undo)> {
    if new_name.is_empty() || new_name.contains('/') || new_name == "." || new_name == ".." || new_name.contains('\0') {
        return Err(fail("names can't be empty or contain /"));
    }
    let to = path.with_file_name(new_name);
    pinned([path], |[p]| { unprotected(p)?; move_path(p, &p.with_file_name(new_name)) })?;
    Ok((Change { removed: vec![path.into()], added: vec![to.clone()] }, Undo::MoveBack { now: to, was: path.into() }))
}

pub fn move_into(path: &Path, dir: &Path) -> Result<(Change, Undo)> {
    let to = dir.join(name_of(path)?);
    pinned([path, &to], |[p, to]| {
        not_backup(to)?;
        unprotected(p)?;
        fits_on(p, to.parent().unwrap(), true)?;
        move_path(p, to)
    })?;
    Ok((Change { removed: vec![path.into()], added: vec![to.clone()] }, Undo::MoveBack { now: to, was: path.into() }))
}

pub fn copy_into(path: &Path, dir: &Path) -> Result<Change> {
    let to = dir.join(name_of(path)?);
    pinned([path, &to], |[p, to]| {
        not_backup(to)?; // copying out of a backup is how people restore files: allowed
        if real(to).starts_with(real(p)) { return Err(fail("can't copy a folder into itself")); }
        fits_on(p, to.parent().unwrap(), false)?;
        copy_new(p, to, false).map(|_| ())
    })?;
    Ok(Change { removed: vec![], added: vec![to] })
}

pub fn undo(u: Undo) -> Result<Change> {
    match undo_some(u) {
        (c, None, _) => Ok(c),
        // Anything already put back makes it partial.
        (c, Some(e), _) => Err(Fail { partial: e.partial || !c.removed.is_empty() || !c.added.is_empty(), ..e }),
    }
}

/// Undo newest first, stopping at the first failure. Returns what was undone, why it stopped, and what is
/// still left to undo: the failed step too, unless it changed something itself (then it can't be retried).
pub fn undo_some(u: Undo) -> (Change, Option<Fail>, Option<Undo>) {
    let r: Result<Change> = match &u {
        Undo::Restore { item, info } => (|| {
            let dest = trash::restore(item, info)?;
            Ok(Change { removed: vec![item.clone()], added: vec![dest] })
        })(),
        Undo::MoveBack { now, was } => (|| {
            pinned([now, was], |[now, was]| {
                unprotected(now)?;
                // The same file in the same folder is already checked, and on SMB only asking about the old name
                // makes it look taken.
                if !only_case_differs(now, was) { not_backup(was)?; }
                move_path(now, was)
            })?;
            Ok(Change { removed: vec![now.clone()], added: vec![was.clone()] })
        })(),
        Undo::Batch(_) => {
            let Undo::Batch(mut us) = u else { unreachable!() };
            let mut all = Change::default();
            while let Some(u) = us.pop() {
                let (c, e, left) = undo_some(u);
                all.removed.extend(c.removed);
                all.added.extend(c.added);
                if e.is_some() { us.extend(left); return (all, e, (!us.is_empty()).then_some(Undo::Batch(us))); }
            }
            return (all, None, None);
        }
    };
    match r {
        Ok(c) => (c, None, None),
        Err(e) => { let left = (!e.partial).then_some(u); (Change::default(), Some(e), left) }
    }
}

/// Move to the desktop trash (freedesktop.org spec), the same one file managers use.
pub fn trash(path: &Path) -> Result<(Change, Undo)> {
    trash_with(path, &trash::home())
}

fn trash_with(path: &Path, home_trash: &Path) -> Result<(Change, Undo)> {
    let path = &std::path::absolute(path)?;
    pinned([path], |[p]| trash_pinned(path, p, home_trash))
}

/// `from` is `path`, pinned.
fn trash_pinned(path: &Path, from: &Path, home_trash: &Path) -> Result<(Change, Undo)> {
    unprotected(from)?;
    guard(from)?;
    let dev = std::fs::symlink_metadata(from)?.dev();
    let uid = rustix::process::geteuid().as_raw();
    // Home trash if it's on the same drive; otherwise the drive's own trash, which stores paths relative to the drive.
    let near = home_trash.ancestors().find_map(|a| std::fs::metadata(a).ok()).map(|m| m.dev());
    let (dir, top) = if near == Some(dev) {
        std::fs::create_dir_all(home_trash)?;
        (home_trash.to_path_buf(), None)
    } else {
        let mut top = path.parent().unwrap_or(path);
        while let Some(p) = top.parent() && std::fs::metadata(p).is_ok_and(|m| m.dev() == dev) { top = p; }
        let shared = top.join(".Trash");
        let ok_shared = std::fs::symlink_metadata(&shared).is_ok_and(|m| m.is_dir() && m.mode() & 0o1000 != 0); // must be sticky
        let dir = if ok_shared { shared.join(uid.to_string()) } else { top.join(format!(".Trash-{uid}")) };
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)
            .map_err(|e| fail(format!("this drive has no trash you can use ({e}); delete permanently instead")))?;
        (dir, Some(top.to_path_buf()))
    };
    for d in ["files", "info"] { std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join(d))?; }
    // Someone else could have made the folder first (or a symlink in its place) on a shared drive.
    let (files, infos) = (open_dir(&dir.join("files"))?, open_dir(&dir.join("info"))?);
    for d in [dir.clone(), dir.join("files"), dir.join("info"), proc_path(&files).join("."), proc_path(&infos).join(".")] {
        let m = std::fs::symlink_metadata(&d)?;
        if !m.is_dir() || (m.uid() != uid && has_owners(&d)) || m.mode() & 0o022 != 0 {
            return Err(fail(format!("{} isn't a trash folder that only you control; delete permanently instead", d.display())));
        }
    }
    let rel = match &top { Some(t) => path.strip_prefix(t).unwrap_or(path), None => path };
    let encoded = &crate::actions::file_uri(rel)["file://".len()..];
    let content = format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", local_time());
    let name = name_of(path)?;
    // Reserve a name by creating its .trashinfo exclusively (as the spec says), then move the item in.
    for k in 1..10_000 {
        let mut n = name.clone();
        if k > 1 { n.push(format!(".{k}")); }
        let mut info_name = n.clone();
        info_name.push(".trashinfo");
        let (info, info_at) = (dir.join("info").join(&info_name), proc_path(&infos).join(&info_name));
        let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info_at) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            r => r?,
        };
        use std::io::Write;
        let (item, item_at) = (dir.join("files").join(&n), proc_path(&files).join(&n));
        let moved = f.write_all(content.as_bytes()).map_err(Fail::from).and_then(|_| rename_noreplace(from, &item_at).map_err(Fail::from));
        match moved {
            Ok(()) => return Ok((Change { removed: vec![path.into()], added: vec![item.clone()] }, Undo::Restore { item, info })),
            Err(e) => {
                let _ = std::fs::remove_file(&info_at);
                if std::fs::symlink_metadata(&item_at).is_ok() { continue; } // a leftover without an info file: next name
                return Err(e);
            }
        }
    }
    Err(fail("too many items with this name in the trash"))
}

pub(crate) fn local_time() -> String { // 2026-12-21T16:05:09
    // SAFETY: localtime_r only writes the struct we hand it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as libc::time_t;
    unsafe { libc::localtime_r(&now, &mut tm) };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

#[test]
fn trash_rename_move_copy_and_undo() {
    // On the repo's drive; /tmp (usually tmpfs) stands in for "another drive" when it is one.
    let t = crate::test_dir("ops-test");
    let _ = std::fs::remove_dir_all(&t);
    let (home_trash, work) = (t.join("Trash"), t.join("work"));
    std::fs::create_dir_all(work.join("dir/sub")).unwrap();
    std::fs::write(work.join("a b.txt"), "one").unwrap();
    std::fs::write(work.join("dir/sub/f"), vec![7u8; 300_000]).unwrap();
    std::os::unix::fs::symlink("sub/f", work.join("dir/link")).unwrap();
    // An old date on a file and a folder: copies and moves to another drive keep it.
    // In whole 100 ns: NTFS keeps times no finer than that.
    let old = std::time::UNIX_EPOCH + std::time::Duration::new(1_500_000_000, 123_456_700);
    let set_old = |p: &Path| std::fs::File::open(p).unwrap().set_modified(old).unwrap();
    let mtime = |p: &Path| std::fs::symlink_metadata(p).unwrap().modified().unwrap();
    set_old(&work.join("dir/sub/f"));
    set_old(&work.join("dir/sub"));

    // Trash twice under the same name: second gets ".2"; the info file has the encoded original path.
    let (c, u1) = trash_with(&work.join("a b.txt"), &home_trash).unwrap();
    assert_eq!(c.added, [home_trash.join("files/a b.txt")]);
    let info = std::fs::read_to_string(home_trash.join("info/a b.txt.trashinfo")).unwrap();
    assert!(info.contains(&format!("Path={}/a%20b.txt\n", work.display().to_string().replace(' ', "%20"))), "{info}");
    std::fs::write(work.join("a b.txt"), "two").unwrap();
    let (c, u2) = trash_with(&work.join("a b.txt"), &home_trash).unwrap();
    assert_eq!(c.added, [home_trash.join("files/a b.txt.2")]);
    // Undo the second, then the first can't come back on top of it: nothing is overwritten.
    assert_eq!(undo(u2).unwrap().added, [work.join("a b.txt")]);
    assert!(undo(u1).unwrap_err().msg.contains("already exists"));
    assert_eq!(std::fs::read_to_string(work.join("a b.txt")).unwrap(), "two");

    // Rename refuses bad names and existing ones; undo moves it back.
    assert!(rename(&work.join("a b.txt"), "x/y").is_err());
    assert!(rename(&work.join("a b.txt"), "dir").unwrap_err().msg.contains("already exists"));
    let (_, u) = rename(&work.join("a b.txt"), "c.txt").unwrap();
    undo(u).unwrap();
    assert!(work.join("a b.txt").is_file());

    // Copy a folder (file contents, symlink kept as a link), never into itself, never over something.
    let c = copy_into(&work.join("dir"), &t).unwrap();
    assert_eq!(c.added, [t.join("dir")]);
    assert_eq!(std::fs::read(t.join("dir/sub/f")).unwrap(), vec![7u8; 300_000]);
    assert_eq!(std::fs::read_link(t.join("dir/link")).unwrap(), Path::new("sub/f"));
    assert_eq!((mtime(&t.join("dir/sub/f")), mtime(&t.join("dir/sub"))), (old, old), "copy kept the times");
    assert!(copy_into(&work.join("dir"), &t).unwrap_err().msg.contains("exists"));
    assert!(std::fs::read_dir(&t).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains("bloatmap-part")), "no temp left behind");
    assert!(copy_into(&work.join("dir"), &work.join("dir/sub")).is_err());
    assert!(move_into(&work.join("dir"), &work.join("dir/sub")).is_err());
    assert!(work.join("dir/sub/f").is_file(), "failed ops leave the original alone");

    // Move to another drive and back: copy + remove, both ways.
    let other = std::env::temp_dir().join(format!("bloatmap-ops-{}", std::process::id()));
    std::fs::create_dir_all(&other).unwrap();
    if std::fs::metadata(&other).unwrap().dev() != std::fs::metadata(&work).unwrap().dev() {
        let (c, u) = move_into(&work.join("dir"), &other).unwrap();
        assert_eq!(c.added, [other.join("dir")]);
        assert!(!work.join("dir").exists() && other.join("dir/sub/f").is_file());
        assert_eq!((mtime(&other.join("dir/sub/f")), mtime(&other.join("dir/sub"))), (old, old), "move kept the times");
        undo(u).unwrap();
        assert_eq!(std::fs::read(work.join("dir/sub/f")).unwrap().len(), 300_000);
        assert!(!other.join("dir").exists());
        // A copy that can't fit is refused before anything is written; hardlinks count once per name.
        let big = work.join("big");
        std::fs::create_dir(&big).unwrap();
        // Sparse, so no real space. NTFS doesn't make sparse files: there it would need the space, and fails.
        if std::fs::File::create(big.join("a")).unwrap().set_len(1 << 40).is_ok() {
            std::fs::hard_link(big.join("a"), big.join("b")).unwrap();
            // Only the question: really copying it would fill the drive if the answer is ever wrong.
            for moving in [false, true] {
                let e = match fits_on(&big, &other, moving) { Err(e) => e.msg, Ok(()) => { assert!(can_clone(&big.join("a"), &other)); break; } };
                assert!(e.contains("2199.0 GB") && e.contains("2 hardlinked files"), "{e}");
            }
            // On its own drive a move is a rename, but a copy needs the space too, where it can't be shared.
            fits_on(&big, &work, true).unwrap();
            assert_eq!(fits_on(&big, &work, false).is_ok(), can_clone(&big.join("a"), &work));
            for d in [&other, &work] { assert!(std::fs::read_dir(d).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(PART)), "a test file left behind"); }
        }
    }
    std::fs::remove_dir_all(&other).unwrap();

    // Mount points are refused before anything happens.
    assert!(delete(Path::new("/proc")).unwrap_err().msg.contains("mount"));
    delete(&t).unwrap();
    assert!(!t.exists());
}

/// An operation to run as root (`bloatmap --as-root …` under pkexec) when the user's own permissions aren't enough.
/// Root runs the same checked functions, so mounts, backups and overwrites are refused the same way.
#[derive(Clone, Debug)]
pub enum AsRoot { /// Carry over "Unlock changes" on this backup, until this Unix time; comes before the operations it's for.
    Unlock(PathBuf, u64), Delete(PathBuf), Rename(PathBuf, String), Move(PathBuf, PathBuf), Copy(PathBuf, PathBuf) }

impl AsRoot {
    pub fn args(&self) -> Vec<OsString> {
        let until = if let AsRoot::Unlock(_, t) = self { t.to_string() } else { String::new() };
        let (verb, path, arg): (&str, &Path, Option<&OsStr>) = match self {
            AsRoot::Unlock(p, _) => ("unlock", p, Some(OsStr::new(&until))),
            AsRoot::Delete(p) => ("delete", p, None),
            AsRoot::Rename(p, n) => ("rename", p, Some(OsStr::new(n))),
            AsRoot::Move(p, d) => ("move", p, Some(d.as_os_str())),
            AsRoot::Copy(p, d) => ("copy", p, Some(d.as_os_str())),
        };
        [OsStr::new("--as-root"), OsStr::new(verb), path.as_os_str()].into_iter().chain(arg).map(OsStr::to_os_string).collect()
    }

    /// Parse what `args` made (after the program name).
    pub fn parse(a: &[OsString]) -> Option<AsRoot> {
        let [flag, verb, path, rest @ ..] = a else { return None };
        if flag != "--as-root" { return None; }
        // Root starts in another folder, where a relative path would mean something else.
        let full = |p: &OsString| Some(PathBuf::from(p)).filter(|p| p.is_absolute());
        let path = full(path)?;
        Some(match (verb.to_str()?, rest) {
            ("unlock", [t]) => AsRoot::Unlock(path, t.to_str()?.parse().ok()?),
            ("delete", []) => AsRoot::Delete(path),
            ("rename", [n]) => AsRoot::Rename(path, n.to_str()?.to_string()),
            ("move", [d]) => AsRoot::Move(path, full(d)?),
            ("copy", [d]) => AsRoot::Copy(path, full(d)?),
            _ => return None,
        })
    }

    /// Several operations after one password: `--as-root delete A --as-root move B D …`.
    pub fn parse_all(a: &[OsString]) -> Option<Vec<AsRoot>> {
        let mut out = vec![];
        let mut rest = a;
        while !rest.is_empty() {
            let n = if rest.get(1)? == "delete" { 3 } else { 4 };
            out.push(AsRoot::parse(rest.get(..n)?)?);
            rest = &rest[n..];
        }
        (!out.is_empty()).then_some(out)
    }

    /// In order, stopping at the first failure; any earlier success makes it partial. Several: all of them are
    /// checked for backups before the first is changed.
    pub fn run_all(list: &[AsRoot]) -> Result<()> {
        let mut changed = false;
        let (unlocks, list): (Vec<_>, Vec<_>) = list.iter().partition(|op| matches!(op, AsRoot::Unlock(..)));
        for op in unlocks { op.run()?; }
        if list.len() > 1 {
            for op in &list { if let AsRoot::Delete(p) | AsRoot::Rename(p, _) | AsRoot::Move(p, _) = op { may_change(p)?; } }
        }
        list.iter().try_for_each(|op| {
            op.run().map_err(|e| Fail { partial: e.partial || changed, ..e })?;
            changed = true;
            Ok(())
        })
    }

    pub fn run(&self) -> Result<Change> {
        match self {
            AsRoot::Unlock(p, until) => crate::backups::unlock_until(p, *until).map(|()| Change::default()).map_err(fail),
            AsRoot::Delete(p) => delete(p),
            AsRoot::Rename(p, n) => rename(p, n).map(|r| r.0),
            AsRoot::Move(p, d) => move_into(p, d).map(|r| r.0),
            AsRoot::Copy(p, d) => copy_into(p, d),
        }
    }

    /// What changed, for the window that asked (it can't get root's `Change` back).
    pub fn change(&self) -> Change {
        let to = |p: &Path, d: &Path| d.join(p.file_name().unwrap_or_default());
        match self {
            AsRoot::Unlock(..) => Change::default(),
            AsRoot::Delete(p) => Change { removed: vec![p.clone()], added: vec![] },
            AsRoot::Rename(p, n) => Change { removed: vec![p.clone()], added: vec![p.with_file_name(n)] },
            AsRoot::Move(p, d) => Change { removed: vec![p.clone()], added: vec![to(p, d)] },
            AsRoot::Copy(p, d) => Change { removed: vec![], added: vec![to(p, d)] },
        }
    }
}

#[test]
fn as_root_args_round_trip() {
    for op in [AsRoot::Unlock("/bk".into(), 1_800_000_000), AsRoot::Delete("/a b/c".into()), AsRoot::Rename("/x/--y".into(), "-n".into()), AsRoot::Move("/p".into(), "/d".into()), AsRoot::Copy("/p".into(), "/d".into())] {
        assert_eq!(format!("{:?}", AsRoot::parse(&op.args())), format!("{:?}", Some(op)));
    }
    assert!(AsRoot::parse(&["--as-root".into(), "chmod".into(), "/etc".into()]).is_none());
    for a in [["delete", "x"].as_slice(), &["copy", "/a", "backup"], &["move", "/a", "./b"], &["move", "a", "/b"]] {
        let a: Vec<OsString> = std::iter::once("--as-root").chain(a.iter().copied()).map(Into::into).collect();
        assert!(AsRoot::parse(&a).is_none(), "a relative path means another place as root: {a:?}");
    }
    assert!(AsRoot::parse(&["--as-root".into(), "delete".into(), "/etc".into(), "extra".into()]).is_none());
    let ops = [AsRoot::Delete("/a".into()), AsRoot::Move("/b".into(), "/d".into()), AsRoot::Rename("/c".into(), "--as-root".into())];
    let args: Vec<OsString> = ops.iter().flat_map(AsRoot::args).collect();
    assert_eq!(format!("{:?}", AsRoot::parse_all(&args)), format!("{:?}", Some(ops)));
    assert!(AsRoot::parse_all(&args[..args.len() - 1]).is_none(), "a cut-off list is refused whole");
    assert!(AsRoot::parse_all(&[]).is_none());
    // An unlock is over when it's over, also if the password took that long; and never longer than the window gives.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    for t in [now - 1, now + 700] { assert!(AsRoot::Unlock("/bk".into(), t).run().is_err(), "{t}"); }
}

#[test]
fn a_folder_with_a_backup_in_it_stays() {
    let t = crate::test_dir("holds-backup");
    let _ = std::fs::remove_dir_all(&t);
    let home_trash = t.join("Trash");
    let mk = |p: &str, files: &[(&str, &str)]| {
        std::fs::create_dir_all(t.join(p)).unwrap();
        for (f, s) in files { std::fs::write(t.join(p).join(f), s).unwrap(); }
    };
    mk("borg/a/b/data", &[("0", "chunk")]); mk("borg/a/b", &[("README", "This is a Borg Backup repository.\n")]);
    for d in ["keys", "snapshots", "data", "index"] { mk(&format!("restic/a/{d}"), &[]); }
    mk("restic/a", &[("config", "x")]);
    mk("kopia/a", &[("kopia.repository.f", "{}")]);
    mk("snapper/.snapshots/7/snapshot", &[("f", "f")]);
    mk("timeshift/snapshots/2026-12-12_10-00-01/localhost", &[("f", "f")]); mk("timeshift/snapshots/2026-12-12_10-00-01", &[("info.json", "{}")]);
    mk("bit/a/20261212-100000-123/backup", &[("f", "f")]); mk("bit/a/20261212-100000-123", &[("fileinfo.bz2", "")]);
    mk("rsnapshot/a/daily.0", &[("f", "f")]); mk("rsnapshot/a/daily.1", &[("f", "f")]);
    std::fs::create_dir_all(t.join("to")).unwrap();
    for d in ["borg", "restic", "kopia", "snapper", "timeshift", "bit", "rsnapshot"] {
        let p = t.join(d);
        for (how, r) in [("delete", delete(&p).map(|_| ())), ("rename", rename(&p, "x").map(|_| ())), ("move", move_into(&p, &t.join("to")).map(|_| ())),
            ("trash", trash_with(&p, &home_trash).map(|_| ())), ("undo", undo(Undo::MoveBack { now: p.clone(), was: t.join("x") }).map(|_| ())),
            ("delete as root", AsRoot::run_all(&[AsRoot::Delete(p.clone())])),
            ("several as root", AsRoot::run_all(&[AsRoot::Delete(t.join("to")), AsRoot::Delete(p.clone())]))] {
            let e = r.expect_err(&format!("{how} {d} went through"));
            assert!(e.msg.contains(" in it is ") && !e.partial && !e.denied, "{how} {d}: {}", e.msg);
        }
        assert!(p.is_dir() && t.join("to").is_dir());
    }
    // Unlocked on purpose, a plain-folder backup goes along.
    let ts = std::fs::canonicalize(t.join("timeshift/snapshots/2026-12-12_10-00-01")).unwrap();
    crate::backups::unlock(&ts);
    let (_, u) = rename(&t.join("timeshift"), "timeshift-x").map_err(|e| e.msg).unwrap();
    crate::backups::unlock(&std::fs::canonicalize(t.join("timeshift-x/snapshots/2026-12-12_10-00-01")).unwrap());
    undo(u).map_err(|e| e.msg).unwrap();
    crate::backups::lock();
    // A folder that can't be read might hold one: not "no".
    if !rustix::process::geteuid().is_root() && has_owners(&t) {
        use std::os::unix::fs::PermissionsExt;
        mk("closed/in", &[]);
        std::fs::set_permissions(t.join("closed/in"), std::fs::Permissions::from_mode(0o0)).unwrap();
        let e = rename(&t.join("closed"), "x").unwrap_err();
        assert!(e.denied && e.msg.contains("can't be read"), "{}", e.msg);
        std::fs::set_permissions(t.join("closed/in"), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn a_move_to_another_drive_only_removes_what_it_copied() {
    use std::os::unix::fs::symlink;
    let t = crate::test_dir("move-changed");
    let _ = std::fs::remove_dir_all(&t);
    let (from, to) = (t.join("from"), t.join("to"));
    std::fs::create_dir_all(from.join("sub/deep")).unwrap();
    std::fs::create_dir_all(from.join("done")).unwrap();
    for f in ["same", "edited", "replaced", "gone", "sub/deep/f", "done/f"] { std::fs::write(from.join(f), "old").unwrap(); }
    let links = symlink("same", from.join("link")).is_ok() && symlink("same", from.join("relinked")).is_ok();
    std::fs::hard_link(from.join("done/f"), from.join("done/other-name")).unwrap();
    let names = |d: &Path| { let mut v: Vec<_> = std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect(); v.sort(); v };
    // Between the copy and the removal: what an editor, a download and a cleanup would do.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let copied = copy_new(&from, &to, true).map_err(|e| e.msg).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(from.join("edited"), "new").unwrap(); // the same length
    std::fs::write(from.join("tmp"), "new").unwrap();
    std::fs::rename(from.join("tmp"), from.join("replaced")).unwrap();
    std::fs::remove_file(from.join("gone")).unwrap();
    std::fs::write(from.join("sub/deep/added"), "new").unwrap();
    if links { std::fs::remove_file(from.join("relinked")).unwrap(); symlink("added", from.join("relinked")).unwrap(); }
    let e = finish_move(&from, &to, &copied).unwrap_err();
    assert!(e.partial && !e.denied && e.msg.contains("added or changed meanwhile"), "{}", e.msg);
    for (f, s) in [("edited", "new"), ("replaced", "new"), ("sub/deep/added", "new")] { assert_eq!(std::fs::read_to_string(from.join(f)).unwrap(), s, "{f}"); }
    assert_eq!(names(&from), if links { vec!["edited", "relinked", "replaced", "sub"] } else { vec!["edited", "replaced", "sub"] }, "the rest is gone");
    assert_eq!(names(&from.join("sub/deep")), ["added"]);
    for f in ["same", "edited", "replaced", "gone", "sub/deep/f", "done/f", "done/other-name"] { assert_eq!(std::fs::read_to_string(to.join(f)).unwrap(), "old", "{f}"); }
    // Nothing changed: all of it goes. And a single file saved over meanwhile stays.
    let copied = copy_new(&from, &t.join("to2"), true).map_err(|e| e.msg).unwrap();
    finish_move(&from, &t.join("to2"), &copied).map_err(|e| e.msg).unwrap();
    assert!(!from.exists());
    std::fs::write(&from, "old").unwrap();
    let copied = copy_new(&from, &t.join("to3"), true).map_err(|e| e.msg).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&from, "new").unwrap();
    assert!(finish_move(&from, &t.join("to3"), &copied).unwrap_err().partial);
    assert_eq!(std::fs::read_to_string(&from).unwrap(), "new");
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn what_cant_be_moved_or_copied_is_known_before_copying() {
    use std::os::unix::fs::PermissionsExt;
    let t = crate::test_dir("move-refused");
    let _ = std::fs::remove_dir_all(&t);
    let mode = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    std::fs::create_dir_all(t.join("tree/ro/in")).unwrap();
    std::fs::create_dir_all(t.join("tree/empty")).unwrap();
    for f in ["tree/f", "tree/ro/in/f"] { std::fs::write(t.join(f), "x").unwrap(); }
    removable(&t.join("tree")).map_err(|e| e.msg).unwrap();
    if !rustix::process::geteuid().is_root() && has_owners(&t) {
        mode(&t.join("tree/empty"), 0o555);
        removable(&t.join("tree")).map_err(|e| e.msg).expect("an empty folder needs no permission of its own");
        mode(&t.join("tree/ro/in"), 0o555);
        mode(&t.join("tree/ro"), 0o555);
        // The folder it's in, a folder in it, and someone else's file in a sticky folder.
        for p in ["tree/ro/in/f", "tree/ro/in", "tree"] {
            let e = removable(&t.join(p)).unwrap_err();
            assert!(e.denied && !e.partial && e.msg.contains("permission to remove"), "{p}: {}", e.msg);
        }
        let shared = std::fs::read_dir("/tmp").unwrap().flatten().find(|e| e.metadata().is_ok_and(|m| m.uid() == 0));
        if let Some(e) = shared.filter(|_| std::fs::metadata("/tmp").is_ok_and(|m| m.mode() & 0o1000 != 0 && m.uid() == 0)) {
            assert!(removable(&e.path()).unwrap_err().denied, "{} is root's, in a sticky folder", e.path().display());
        }
        // A move to another drive says so before copying, and can be retried as root.
        let other = std::env::temp_dir().join(format!("bloatmap-refused-{}", std::process::id()));
        std::fs::create_dir_all(&other).unwrap();
        if std::fs::metadata(&other).unwrap().dev() != std::fs::metadata(&t).unwrap().dev() {
            let e = move_into(&t.join("tree"), &other).unwrap_err();
            assert!(e.denied && !e.partial, "{}", e.msg);
            assert!(std::fs::read_dir(&other).unwrap().next().is_none(), "copied it anyway");
        }
        std::fs::remove_dir_all(&other).unwrap();
        // A copy of read-only folders that fails later on can still be cleaned up.
        copy_new(&t.join("tree"), &t.join("copy"), false).map_err(|e| e.msg).unwrap();
        assert!(remove(&t.join("copy")).is_err());
        discard(&t.join("copy")).unwrap();
        assert!(!t.join("copy").exists());
        for p in ["tree/ro", "tree/ro/in"] { mode(&t.join(p), 0o755); }
        // Someone else's setuid program must not become one that runs as you.
        let tool = ["/usr/bin/su", "/bin/su", "/usr/bin/passwd"].iter().map(Path::new).find(|p| std::fs::metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o4004 == 0o4004));
        if let Some(p) = tool {
            copy_into(p, &t).map_err(|e| e.msg).unwrap();
            let m = std::fs::metadata(t.join(p.file_name().unwrap())).unwrap();
            assert_eq!(m.mode() & 0o7000, 0, "{:o}", m.mode());
            assert_ne!(m.mode() & 0o111, 0, "still a program");
        }
    }
    // A pipe somewhere inside is found before anything is copied.
    if rustix::fs::mkfifoat(rustix::fs::CWD, t.join("tree/ro/in/pipe"), rustix::fs::Mode::RWXU).is_ok() {
        std::fs::create_dir(t.join("to")).unwrap();
        let e = copy_into(&t.join("tree"), &t.join("to")).unwrap_err();
        assert!(e.msg.contains("ro/in/pipe is a socket, pipe or device") && !e.denied, "{}", e.msg);
        assert!(std::fs::read_dir(t.join("to")).unwrap().next().is_none());
        move_into(&t.join("tree"), &t.join("to")).map_err(|e| e.msg).expect("on the same drive it's a rename");
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn very_deep_folders_are_copied() {
    crate::raise_open_files();
    let t = crate::test_dir("deep");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("to")).unwrap();
    let deep: PathBuf = std::iter::repeat_n("d", 1200).collect();
    std::fs::create_dir_all(t.join("a").join(&deep)).unwrap();
    std::fs::write(t.join("a").join(&deep).join("f"), "x").unwrap();
    let t2 = t.clone();
    std::thread::Builder::new().stack_size(crate::DEEP_STACK).spawn(move || copy_into(&t2.join("a"), &t2.join("to")).map_err(|e| e.msg).unwrap()).unwrap().join().unwrap();
    assert_eq!(std::fs::read_to_string(t.join("to/a").join(&deep).join("f")).unwrap(), "x");
    std::fs::remove_dir_all(&t).unwrap();
}

#[cfg(test)]
#[path = "attack_tests.rs"]
mod attack;

#[test]
fn undo_keeps_what_it_could_not_do() {
    let t = crate::test_dir("undo-left");
    let _ = std::fs::remove_dir_all(&t);
    let (home_trash, work) = (t.join("Trash"), t.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    for n in ["a", "b"] { std::fs::write(work.join(n), n).unwrap(); }
    let (_, ua) = trash_with(&work.join("a"), &home_trash).unwrap();
    let (_, ub) = trash_with(&work.join("b"), &home_trash).unwrap();
    // Something new sits where "a" was: "b" (newest) comes back, "a" stays on the list.
    std::fs::write(work.join("a"), "new").unwrap();
    let (c, e, left) = undo_some(Undo::Batch(vec![ua, ub]));
    assert_eq!(c.added, [work.join("b")]);
    assert!(e.unwrap().msg.contains("already exists"));
    assert!(matches!(left, Some(Undo::Batch(ref v)) if v.len() == 1), "{left:?}");
    // Once the way is clear, the rest undoes.
    std::fs::rename(work.join("a"), work.join("a-new")).unwrap();
    undo(left.unwrap()).unwrap();
    assert_eq!(std::fs::read_to_string(work.join("a")).unwrap(), "a");
    // A single step that fails without changing anything is kept whole.
    let (_, u) = trash_with(&work.join("a"), &home_trash).unwrap();
    std::fs::write(work.join("a"), "new").unwrap();
    assert!(matches!(undo_some(u), (_, Some(_), Some(Undo::Restore { .. }))));
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn as_root_only_trusted_symlinks_are_followed() {
    let t = crate::test_dir("pins");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("real/in")).unwrap();
    let t = std::fs::canonicalize(&t).unwrap();
    std::os::unix::fs::symlink("real", t.join("rel")).unwrap();
    std::os::unix::fs::symlink(t.join("rel/in"), t.join("abs")).unwrap(); // through the other one
    std::os::unix::fs::symlink("loop", t.join("loop")).unwrap();
    std::fs::write(t.join("file"), "x").unwrap();
    let me = Some(rustix::process::geteuid().as_raw());
    let real = |r: Result<OwnedFd>| std::fs::canonicalize(proc_path(&r.unwrap())).unwrap();
    assert_eq!(real(open_dir_trusting(&t.join("abs"), &[Some(0), me])), t.join("real/in"));
    assert_eq!(real(open_dir_trusting(&t.join("abs/.."), &[Some(0), me])), t.join("real"));
    assert_eq!(real(open_dir_trusting(&t.join("real/in"), &[])), t.join("real/in"), "no symlinks, nobody to trust");
    for p in ["abs", "rel/in"] { assert!(open_dir_trusting(&t.join(p), &[]).unwrap_err().msg.contains("another user"), "{p}"); }
    assert!(open_dir_trusting(&t.join("loop"), &[me]).is_err());
    assert!(open_dir_trusting(&t.join("file"), &[me]).is_err());
    // Messages name the real folder, not the handle.
    let e = pinned([&t.join("file")], |[p]| Err::<(), _>(fail(format!("{} is odd", p.display())))).unwrap_err();
    assert_eq!(e.msg, format!("{} is odd", t.join("file").display()));
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn copies_and_moves_keep_tags_and_access_lists() {
    use rustix::fs::{getxattr, setxattr, XattrFlags};
    use std::os::unix::fs::PermissionsExt;
    let get = |p: &Path, n: &str| { let mut b = vec![0; 4096]; getxattr(p, n, &mut b[..]).ok().map(|k| b[..k].to_vec()) };
    let set = |p: &Path, n: &str, v: &[u8]| setxattr(p, n, v, XattrFlags::empty()).is_ok();
    // An access list: owner rw, user 1 read, group read, others nothing.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [(1u16, 6u16, u32::MAX), (2, 4, 1), (4, 4, u32::MAX), (0x10, 4, u32::MAX), (0x20, 0, u32::MAX)] {
        acl.extend(tag.to_le_bytes()); acl.extend(perm.to_le_bytes()); acl.extend(id.to_le_bytes());
    }
    let mut cap = 0x0200_0001u32.to_le_bytes().to_vec(); // may open raw sockets, like ping
    cap.extend((1u32 << 13).to_le_bytes()); cap.extend([0; 12]);
    let t = crate::test_dir("xattrs");
    let other = std::env::temp_dir().join(format!("bloatmap-xattrs-{}", std::process::id()));
    for d in [&t, &other] { let _ = std::fs::remove_dir_all(d); std::fs::create_dir_all(d).unwrap(); }
    let dir = t.join("dir");
    std::fs::create_dir(&dir).unwrap();
    for f in ["tagged", "listed", "tool"] { std::fs::write(dir.join(f), "x").unwrap(); }
    let all = [("", "user.note", &b"folder"[..]), ("", "system.posix_acl_default", &acl), ("tagged", "user.note", b"hello"), ("listed", "system.posix_acl_access", &acl), ("tool", "security.capability", &cap)];
    let kept: Vec<_> = all.into_iter().filter(|(f, n, v)| set(&dir.join(f), n, v)).collect();
    std::fs::set_permissions(dir.join("tagged"), std::fs::Permissions::from_mode(0o444)).unwrap(); // read-only files too
    let check = |d: &Path| {
        for (f, n, v) in &kept {
            // What this drive can hold, tried on a new file or folder of its own.
            let probe = d.with_file_name("probe");
            if f.is_empty() { std::fs::create_dir(&probe).unwrap() } else { std::fs::write(&probe, "x").unwrap() }
            let holds = set(&probe, n, v);
            remove(&probe).unwrap();
            if holds { assert_eq!(get(&d.join(f), n).as_deref(), Some(*v), "{n} on {f:?} in {}", d.display()); }
        }
        if has_owners(d) { assert!(get(&d.join("tool"), "system.posix_acl_access").is_none(), "the folder's default list isn't applied to files that had none"); }
    };
    std::fs::create_dir(t.join("copy")).unwrap();
    copy_into(&dir, &t.join("copy")).unwrap();
    check(&t.join("copy/dir"));
    let (_, u) = move_into(&dir, &other).unwrap();
    check(&other.join("dir"));
    undo(u).unwrap();
    // A shared folder's mode (setgid, sticky) must not stop a copy to a drive that can't hold it.
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o3775)); // FAT refuses: nothing to test from there
    copy_into(&dir, &other).unwrap();
    for d in [&t, &other] { std::fs::remove_dir_all(d).unwrap(); }
}
