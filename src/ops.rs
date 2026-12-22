//! Changing files: trash, delete, rename, move, copy. Each op reports what changed on disk as paths
//! (removed, added) so the app can patch its tree in place, and how to undo it where that's possible.
//! Nothing here ever overwrites: an existing destination is an error, not a replacement.
use crate::trash;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::io::{Error, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Change { pub removed: Vec<PathBuf>, pub added: Vec<PathBuf> }

#[derive(Debug)]
pub enum Undo { Restore { item: PathBuf, info: PathBuf, seen: Option<Seen> }, /// `on`: where the drive that `was` is on was mounted.
    MoveBack { now: PathBuf, was: PathBuf, on: Option<PathBuf>, seen: Option<Seen> }, Batch(Vec<Undo>) }

/// How an item looked right after the operation: undo is about that one, not about whatever has its name by then.
/// For a folder that's whether something was added to or taken from its top level. No inode or device number
/// (some shares make those up, mounting again changes them), and times are what the drive makes of them.
#[derive(Clone, Debug)]
pub struct Seen { kind: std::fs::FileType, size: u64, modified: i64 }

impl Seen {
    fn of(p: &Path) -> std::io::Result<Seen> {
        ask_the_drive(rustix::fs::CWD, p)?;
        let m = std::fs::symlink_metadata(p)?;
        Ok(Seen { kind: m.file_type(), size: if m.is_dir() { 0 } else { m.len() }, modified: m.mtime() })
    }
    fn still(&self, now: &Seen) -> bool { (self.kind, self.size) == (now.kind, now.size) && self.modified.abs_diff(now.modified) <= 2 } // FAT counts in twos
}

impl Undo {
    pub fn restore(item: PathBuf, info: PathBuf) -> Undo { Undo::Restore { seen: Seen::of(&item).ok(), item, info } }
    pub fn back(now: PathBuf, was: PathBuf) -> Undo { Undo::MoveBack { seen: Seen::of(&now).ok(), on: mount_of(&crate::backups::real_path(&was)), now, was } }
    pub fn paths(&self) -> Vec<PathBuf> {
        match self {
            Undo::Restore { item, info, .. } => std::iter::once(item.clone()).chain(trash::original(info).ok()).collect(),
            Undo::MoveBack { now, was, .. } => vec![now.clone(), was.clone()],
            Undo::Batch(us) => us.iter().flat_map(Undo::paths).collect(),
        }
    }
    /// The folders it would bring back, and how they looked.
    pub fn folders(&self) -> Vec<(PathBuf, Seen)> {
        match self {
            Undo::Restore { item: p, seen: Some(s), .. } | Undo::MoveBack { now: p, seen: Some(s), .. } if s.kind.is_dir() => vec![(p.clone(), s.clone())],
            Undo::Batch(us) => us.iter().flat_map(Undo::folders).collect(),
            _ => vec![],
        }
    }
    /// Take over what `own_work` found out.
    pub fn catch_up(&mut self, work: &[(PathBuf, Seen, Seen)]) {
        match self {
            Undo::Restore { item: p, seen: Some(s), .. } | Undo::MoveBack { now: p, seen: Some(s), .. } =>
                if let Some((.., after)) = work.iter().find(|(q, before, _)| q == p && s.still(before)) { *s = after.clone(); },
            Undo::Batch(us) => us.iter_mut().for_each(|u| u.catch_up(work)),
            _ => {}
        }
    }
    /// How many items it brings back.
    pub fn count(&self) -> usize { if let Undo::Batch(us) = self { us.len() } else { 1 } }
}

/// Run `f`, an operation of ours on the items `on`. It changes the folders they're in too, and an older undo of
/// such a folder mustn't take that for someone else's doing: returns how those of `older` looked before and after.
/// Not any that had been changed already.
// shortcut: a folder renamed twice is only followed under its newest name; undoing the first rename may then refuse.
pub fn own_work<T>(older: &[(PathBuf, Seen)], on: &[PathBuf], f: impl FnOnce() -> T) -> (T, Vec<(PathBuf, Seen, Seen)>) {
    if older.is_empty() { return (f(), vec![]); }
    let dirs: std::collections::HashSet<&Path> = on.iter().filter_map(|p| p.parent()).collect();
    let dirs: Vec<PathBuf> = dirs.into_iter().filter_map(|d| std::fs::canonicalize(d).ok()).collect();
    // By name first: an older one may be on a share that has stopped answering.
    let ours: Vec<_> = older.iter().filter(|(p, s)| dirs.iter().any(|d| d.file_name() == p.file_name() && *d == crate::backups::real_path(p))
        && Seen::of(p).is_ok_and(|now| s.still(&now))).collect();
    let r = f();
    (r, ours.into_iter().filter_map(|(p, s)| Some((p.clone(), s.clone(), Seen::of(p).ok()?))).collect())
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

// For tests: act like a kernel before 5.8.
#[cfg(test)]
thread_local! { static OLD_KERNEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

/// Device and mount id. A btrfs subvolume changes the device; a bind mount on the same drive only
/// changes the mount id (kernels before 5.8 report 0 for it, so there only the list of mounts tells).
fn where_(p: &Path) -> std::io::Result<(u32, u32, u64)> {
    #[cfg(test)]
    if OLD_KERNEL.get() { return std::fs::symlink_metadata(p).map(|m| (rustix::fs::major(m.dev()), rustix::fs::minor(m.dev()), 0)); }
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    let s = statx(CWD, p, AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT, StatxFlags::MNT_ID)?;
    Ok((s.stx_dev_major, s.stx_dev_minor, if s.stx_mask & StatxFlags::MNT_ID.bits() != 0 { s.stx_mnt_id } else { 0 }))
}

/// Snapshots and backups are never changed (see backups.rs); copying out of them is fine.
pub(crate) fn not_backup(p: &Path) -> Result<()> { Ok(crate::backups::check(p)?) }

/// "Allow deleting and moving on network drives" in Preferences. Tests on network drives have it on.
pub static NETWORK_CHANGES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(cfg!(test));
/// Comes first in the root helper's arguments when that's on.
pub const NETWORK_FLAG: &str = "--network-changes";
pub const ONLY_COPIES: &str = "this is on a network drive, where other people may be using it. bloatmap only copies there unless you allow more in Preferences";

/// Whether `p` may go from where it is: not from a network drive, unless that's allowed. Others may be using
/// it there, and can't be locked out. Putting something new there is fine.
pub(crate) fn may_leave(p: &Path) -> Result<()> {
    if NETWORK_CHANGES.load(std::sync::atomic::Ordering::Relaxed) { return Ok(()); }
    match crate::scan::fs_info(&p.parent().unwrap_or(p).join(".")) {
        Some((fs, ..)) if !crate::scan::is_network(&fs) => Ok(()),
        Some(_) => Err(fail(ONLY_COPIES)),
        None => { std::fs::symlink_metadata(p)?; Err(fail("can't tell if this is on a network drive, so nothing is changed")) }
    }
}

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

/// Folders and files that a Linux system can't run or start without, or that everyone's programs expect. Not
/// complete, and it can't be: it's for the slip that ends everything, like Del on `/usr` in a root window.
const SYSTEM: [&str; 41] = ["/bin", "/boot", "/dev", "/efi", "/etc", "/home", "/lib", "/lib32", "/lib64", "/libx32", "/media", "/mnt", "/nix/store", "/opt",
    "/proc", "/root", "/run", "/sbin", "/srv", "/sys", "/tmp", "/usr/bin", "/usr/include", "/usr/lib", "/usr/lib32", "/usr/lib64", "/usr/lib/modules",
    "/usr/lib/systemd", "/usr/local", "/usr/sbin", "/usr/share", "/var/cache", "/var/lib", "/var/log", "/var/spool", "/var/tmp",
    "/etc/passwd", "/etc/shadow", "/etc/group", "/etc/fstab", "/etc/sudoers"];

/// Why `p` (its real path) stays where it is, whoever asks: it's one of those, a home folder, or it holds one.
fn vital(p: &Path, homes: &[PathBuf]) -> Option<&'static str> {
    // Debian and Ubuntu keep nearly every library in /usr/lib/x86_64-linux-gnu, or the like.
    let libraries = matches!(p.parent().and_then(Path::to_str), Some("/lib" | "/usr/lib")) && p.file_name().is_some_and(|n| n.to_string_lossy().contains("-linux-gnu"));
    if libraries || SYSTEM.iter().any(|s| Path::new(s).starts_with(p)) { return Some("is part of the system"); }
    homes.iter().any(|h| h.starts_with(p)).then_some("is someone's home folder, or has one in it")
}

/// Never moved, renamed or deleted, also not as root. What's inside them is another matter.
fn not_vital(p: &Path) -> Result<()> {
    static HOMES: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    let p = real(p);
    match vital(&p, HOMES.get_or_init(crate::collections::homes)).or_else(|| account_home(&p).then_some("is someone's home folder, or has one in it")) {
        Some(why) => Err(fail(format!("{} {why}. bloatmap never moves, renames or deletes it, not even as root. You can still change what's inside", p.display()))),
        None => Ok(()),
    }
}

/// Whether `p` or a folder right in it (/home/COMPANY/ann) is the home folder of the account that owns it. Company
/// logins aren't in /etc/passwd, so the system is asked.
fn account_home(p: &Path) -> bool {
    let is = |d: &Path| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir() && m.uid() >= 1000 && home_of(m.uid()).is_some_and(|h| h == d));
    is(p) || std::fs::read_dir(p).is_ok_and(|l| l.flatten().any(|e| e.file_type().is_ok_and(|t| t.is_dir()) && is(&e.path())))
}

/// The home folder of account `uid`, with links resolved. Asked once: it can be a question to a server.
fn home_of(uid: u32) -> Option<PathBuf> {
    static KNOWN: std::sync::Mutex<std::collections::BTreeMap<u32, Option<PathBuf>>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
    KNOWN.lock().unwrap().entry(uid).or_insert_with(|| {
        let mut buf = vec![0; 1 << 16];
        let mut found = std::ptr::null_mut();
        // SAFETY: getpwuid_r only writes to these, and the text `found` points to is in `buf`, copied before that goes.
        let home = unsafe {
            let mut pw: libc::passwd = std::mem::zeroed();
            libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut found);
            if found.is_null() || pw.pw_dir.is_null() { return None; }
            std::ffi::CStr::from_ptr(pw.pw_dir).to_bytes().to_vec()
        };
        let home = PathBuf::from(OsString::from_vec(home));
        Some(std::fs::canonicalize(&home).unwrap_or(home))
    }).clone()
}

#[test]
fn system_and_home_folders_stay() {
    assert_eq!(home_of(0).as_deref(), std::fs::canonicalize("/root").ok().as_deref());
    let homes = ["/root", "/home/ann", "/var/home/bob", "/data/people/cy"].map(PathBuf::from);
    for p in ["/usr", "/usr/bin", "/etc", "/etc/passwd", "/lib64", "/home", "/home/ann", "/var", "/var/home", "/var/home/bob", "/data", "/data/people", "/nix", "/boot", "/root", "/usr/lib/x86_64-linux-gnu", "/lib/aarch64-linux-gnu"] {
        assert!(vital(Path::new(p), &homes).is_some(), "{p}");
    }
    for p in ["/usr/share/doc", "/usr/bin/vim", "/opt/game", "/home/ann/x", "/home/old", "/var/cache/pacman", "/etc/passwd-", "/data/x", "/usrlocal", "/swapfile", "/root/x", "/usr/lib/x86_64-linux-gnu/x", "/data/x86_64-linux-gnu"] {
        assert!(vital(Path::new(p), &homes).is_none(), "{p}");
    }
    // The same for every way to do it. Only asked, not tried.
    let home = crate::home().unwrap();
    for p in [Path::new("/usr"), Path::new("/usr/../etc"), Path::new("/bin"), home] {
        let e = may_change(p).unwrap_err();
        assert!(e.msg.contains("not even as root") && !e.denied && !e.partial, "{}: {}", p.display(), e.msg);
    }
}

/// Mount points and btrfs subvolumes/snapshots are never moved or deleted.
fn guard(path: &Path) -> Result<()> {
    let md = std::fs::symlink_metadata(path)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| fail("that's the top of the filesystem"))?;
    // "/.": the folder itself, if `parent` is a link to it
    if md.is_dir() && (where_(&parent.join("."))? != where_(path)? || mount_points()?.contains(&real(path))) {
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
    let through = |p: &Path| fail(format!("{} is another drive or subvolume mounted inside; bloatmap won't move or delete through it", p.display()));
    if emptying && let Some(m) = mounted_in(&named)? { return Err(through(&m)); }
    let mut stack = vec![(top.to_path_buf(), where_(top)?, false)];
    while let Some((d, at, subvol)) = stack.pop() {
        let shown = named.join(d.strip_prefix(top).expect("inside top"));
        let entries = match std::fs::read_dir(&d) {
            Err(e) if e.kind() == ErrorKind::NotFound && d != top => continue, // gone since we listed it
            // Not "nothing there": as root it can be looked into.
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return Err(Fail { denied: true, ..fail(format!("{} can't be read, so there's no telling if a backup is in it", shown.display())) }),
            r => r?,
        };
        // Looking into a folder can mount a drive on it: a NAS shows its other drives as folders until then.
        match where_(&d.join(".")) {
            Ok(w) if w != at => return Err(through(&shown)),
            Err(e) if e.kind() == ErrorKind::NotFound && d != top => continue,
            Err(e) if e.kind() != ErrorKind::PermissionDenied => return Err(e.into()), // no entry: nothing in it can be removed either
            _ => {}
        }
        let mut names = vec![];
        for e in entries {
            let e = e?;
            names.push(e.file_name());
            if !e.file_type()?.is_dir() { continue; } // file_type doesn't follow symlinks
            let p = e.path();
            let w = match where_(&p) { Err(e) if e.kind() == ErrorKind::NotFound => continue, w => w? };
            // A btrfs subvolume may go along when the folder only gets another name or place; a mounted drive never.
            if w.2 != at.2 || (emptying && w != at) { return Err(through(&shown.join(e.file_name()))); }
            stack.push((p, w, w != at));
        }
        rules.refusal_below(&shown, &names, subvol)?;
    }
    // Once more: before 5.8 the kernel gives no mount ids, so one mounted by the looking only shows in the list.
    if let Some(m) = mounted_in(&named)? { return Err(through(&m)); }
    Ok(())
}

/// Whether `p` is locked with `chattr +i` or `+a`: then neither it nor what's right in it can be removed, not even by
/// root. None if its drive doesn't have that.
fn locked(p: &Path) -> std::io::Result<Option<bool>> {
    use rustix::fs::{statx, AtFlags, StatxAttributes, StatxFlags, CWD};
    let s = statx(CWD, p, AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT | AtFlags::STATX_DONT_SYNC, StatxFlags::TYPE)?;
    let lock = StatxAttributes::IMMUTABLE | StatxAttributes::APPEND;
    Ok(s.stx_attributes_mask.intersects(lock).then(|| s.stx_attributes.intersects(lock)))
}

fn not_locked(p: &Path) -> Result<()> {
    if locked(&p.parent().unwrap_or(p).join("."))? == Some(true) { return Err(is_locked(real(p).parent().unwrap_or(p))); }
    if locked(p)? == Some(true) { Err(is_locked(&real(p))) } else { Ok(()) }
}
fn is_locked(p: &Path) -> Fail { fail(format!("{} is locked (chattr +i or +a), so nothing was changed. “sudo chattr -i -a” on it unlocks it", p.display())) }

/// `p`, and everything in it, may be moved or renamed.
fn unprotected(p: &Path) -> Result<()> {
    not_vital(p)?;
    may_leave(p)?;
    not_locked(p)?;
    not_backup(p)?;
    // The kernel lets a folder take the drive mounted in it along: into the trash, where emptying it would empty the drive.
    if let Some(m) = mounted_in(&real(p))? {
        return Err(fail(format!("{} in it is another drive or mount, and that would go along. Unmount it first", m.display())));
    }
    nothing_protected_inside(p, false)
}

/// Everything mounted right now. Not being able to tell is an error, not "nothing".
fn mount_points() -> Result<Vec<PathBuf>> {
    let text = std::fs::read("/proc/self/mountinfo").map_err(|e| fail(format!("can't tell what's mounted where, so nothing is changed ({e})")))?;
    Ok(text.split(|&b| b == b'\n').filter_map(|l| l.split(|&b| b == b' ').nth(4)).map(unescape_mount).collect())
}

/// Where the drive that `real` (a real path) is on is mounted.
fn mount_of(real: &Path) -> Option<PathBuf> {
    mount_points().ok()?.into_iter().filter(|m| real.starts_with(m)).max_by_key(|m| m.components().count())
}

/// Something mounted below `real` (a real path), if there is.
fn mounted_in(real: &Path) -> Result<Option<PathBuf>> { Ok(mount_points()?.into_iter().find(|m| m.starts_with(real) && m != real)) }

/// A path as the kernel writes it in its lists: space, tab, newline and backslash as `\040` and so on.
pub(crate) fn unescape_mount(s: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let code = s.get(i + 1..i + 4).filter(|d| s[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match code {
            Some(d) => { out.push(d.iter().fold(0u8, |n, c| n.wrapping_mul(8).wrapping_add(c - b'0'))); i += 4; }
            None => { out.push(s[i]); i += 1; }
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

/// The same question about a path from the window, before the first of several items is changed.
pub(crate) fn may_change(path: &Path) -> Result<()> { pinned([path], |[p]| unprotected(p)) }

/// And whether it may be deleted, by you: what needs root is known before anything is gone.
pub(crate) fn may_delete(path: &Path) -> Result<()> { pinned([path], |[p]| deletable(p)) }

fn deletable(p: &Path) -> Result<()> {
    not_vital(p)?;
    may_leave(p)?;
    not_backup(p)?;
    guard(p)?;
    nothing_protected_inside(p, true)?;
    // Else your own files in it would be gone by the time a password is asked for, also if you then say no.
    removable(p)
}

/// `p` with its parent folder's symlinks resolved, so "is this inside that" checks can't be fooled.
fn real(p: &Path) -> PathBuf {
    match (p.parent().and_then(|d| std::fs::canonicalize(d).ok()), p.file_name()) {
        (Some(d), Some(n)) => d.join(n),
        _ => p.to_path_buf(),
    }
}

fn disp_name(p: &Path) -> String { p.file_name().unwrap_or_default().to_string_lossy().into_owned() }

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
            // NFS remembers for up to a minute that nothing was there. A current look at the folder ends that.
            ask_the_drive(CWD, &to.parent().unwrap_or(Path::new("/")).join("."))?;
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
pub(crate) fn fits_on(path: &Path, dir: &Path, moving: bool) -> Result<()> {
    #[derive(Default)]
    struct Walk { total: u64, biggest: Option<(u64, PathBuf)>, linked: u64, symlinks: u64, special: Option<PathBuf>, refused: Option<PathBuf> }
    fn walk(p: &Path, w: &mut Walk) {
        let Ok(m) = std::fs::symlink_metadata(p) else { return };
        if w.refused.is_none() && p.file_name().is_some_and(refused_on_fat) { w.refused = Some(p.into()); }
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
    if let Some(p) = w.refused.filter(|_| matches!(to, MSDOS | EXFAT)) {
        return Err(fail(format!("{}: this drive is FAT or exFAT, and names there can't have any of \" * : < > ? | \\ in them", p.display())));
    }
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
/// Names FAT and exFAT refuse.
fn refused_on_fat(name: &OsStr) -> bool { name.as_bytes().iter().any(|b| *b < 0x20 || b"\"*:<>?|\\".contains(b)) }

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
pub(crate) fn move_path(from: &Path, to: &Path) -> Result<()> {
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

/// Whether you can remove `top` and everything in it, asked before the first of it goes.
fn removable(top: &Path) -> Result<()> {
    use rustix::fs::{accessat, Access, AtFlags, CWD};
    use rustix::io::Errno;
    let me = rustix::process::geteuid();
    let no = |p: &Path| Fail { denied: true, ..fail(format!("you don't have permission to remove {}", p.display())) };
    let may_empty = |d: &Path| match accessat(CWD, d, Access::WRITE_OK | Access::EXEC_OK, AtFlags::EACCESS) {
        Ok(()) => Ok(()),
        Err(Errno::ACCESS | Errno::PERM) => Err(no(d)),
        Err(Errno::ROFS) => Err(fail("the drive it's on is read-only: things there can be copied, but not moved or deleted")),
        Err(e) => Err(Error::from(e).into()),
    };
    // In a sticky folder like /tmp, only the owner of a file (or of the folder) may remove it.
    let sticky = |d: &Path| -> std::io::Result<bool> { let m = std::fs::metadata(d)?; Ok(m.mode() & 0o1000 != 0 && m.uid() != me.as_raw()) };
    let parent = top.parent().unwrap_or(Path::new("/"));
    not_locked(top)?; // first: root can't do it either
    may_empty(parent)?;
    let lockable = locked(top)?.is_some();
    if me.is_root() && !lockable { return Ok(()); }
    if !me.is_root() && sticky(parent)? && std::fs::symlink_metadata(top)?.uid() != me.as_raw() { return Err(no(top)); }
    let mut stack = if std::fs::symlink_metadata(top)?.is_dir() { vec![top.to_path_buf()] } else { vec![] };
    while let Some(d) = stack.pop() {
        let gone = |e: &Error| e.kind() == ErrorKind::NotFound; // since we listed it: fine
        let entries = match std::fs::read_dir(&d) { Err(e) if gone(&e) => continue, r => r? };
        let sticky = !me.is_root() && sticky(&d)?;
        for (i, e) in entries.enumerate() {
            let e = e?;
            if lockable { match locked(&e.path()) { Ok(Some(true)) => return Err(is_locked(&real(&e.path()))), Err(e) if gone(&e) => continue, r => { r?; } } }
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

/// Network shares remember how a file looked for up to a minute, and miss what another computer did to it
/// meanwhile. This makes the next look at `p` a current one. Drives in this computer ignore it.
fn ask_the_drive(dir: BorrowedFd, p: impl rustix::path::Arg + Copy) -> rustix::io::Result<()> {
    use rustix::fs::{openat, statx, AtFlags, FileType, Mode, OFlags, StatxFlags};
    // sshfs has a memory of its own, which only opening the file refreshes. Only a plain file: others can react to that.
    if rustix::fs::statat(dir, p, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::RegularFile) {
        let _ = openat(dir, p, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty());
    }
    statx(dir, p, AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT | AtFlags::STATX_FORCE_SYNC, StatxFlags::BASIC_STATS).map(|_| ())
}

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
        Copied::Item(was) => match ask_the_drive(dir, name).and_then(|()| statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)) {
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

/// Tags, access lists (ACLs) and, if the copy kept its owner and stays `privileged`, a program's capabilities. Best effort, like
/// times: FAT, exFAT and most shares can't hold them. Call before setting the mode: a read-only file
/// doesn't take tags. Security labels (SELinux) are left out: they depend on where a file is.
fn copy_xattrs(from: BorrowedFd, to: BorrowedFd, owned: bool, privileged: bool) {
    use rustix::fs::{fgetxattr, flistxattr, fsetxattr, XattrFlags};
    let mut names = vec![0u8; 64 << 10]; // the most the kernel gives, for the list and for one value
    let mut value = names.clone();
    let Ok(n) = flistxattr(from, &mut names[..]) else { return };
    let mut names: Vec<&[u8]> = names[..n].split(|&b| b == 0).filter(|n| {
        n.starts_with(b"user.") || n.starts_with(b"system.posix_acl_") || (owned && (n.starts_with(b"trusted.") || (privileged && *n == b"security.capability")))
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
    let kind = FileType::from_raw_mode(statat(src, sname, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
    // From the opened item only, like its contents: by name, someone could swap in another file between the two
    // looks, and root would give the contents of one the owner of the other.
    let owner = |st: &rustix::fs::Stat| (Some(Uid::from_raw(st.st_uid)), Some(Gid::from_raw(st.st_gid)));
    let changed = || Error::other(format!("{} changed while it was being copied", sname.to_string_lossy()));
    if kind == FileType::Symlink {
        let link = openat(src, sname, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?;
        let st = fstat(&link)?;
        if FileType::from_raw_mode(st.st_mode) != kind { return Err(changed()); }
        let (target, owner) = (rustix::fs::readlinkat(&link, "", Vec::new())?, owner(&st));
        // Not a permission problem: a password wouldn't help, so it mustn't read as one.
        rustix::fs::symlinkat(target.as_c_str(), dst, dname).map_err(Error::from).map_err(|e| if no_symlinks(&e) {
            Error::other(format!("this drive can't store symlinks, like “{}”", sname.to_string_lossy()))
        } else { e })?;
        // Where owners can't be set (root on NFS with root_squash), the link keeps the copier's, like files do.
        if root {
            // Through a handle too: `dst` can be a folder where others may put something else under this name.
            let made = openat(dst, dname, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?;
            if FileType::from_raw_mode(fstat(&made)?.st_mode) != kind { return Err(changed()); }
            match rustix::fs::chownat(&made, "", owner.0, owner.1, AtFlags::EMPTY_PATH) {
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
    let owner = owner(&st);
    if *top == Some((st.st_dev, st.st_ino)) { return Err(Error::other("can't copy a folder into itself")); }
    // As root, copies keep their owner: otherwise a user's setuid program would become a root-owned
    // setuid copy, and a user's files moved across drives would end up belonging to root. Where the
    // owner can't be set (FAT, or root on NFS), the copy keeps the mode minus setuid/setgid.
    let mut mode = Mode::from_raw_mode(st.st_mode & 0o7777);
    // A program that runs as its owner or with extra rights keeps that only where it goes (a move, not one more
    // copy of it), and not from a drive where the system ignores it, like a USB stick: anyone can have put it there.
    let privileged = kind == FileType::Directory
        || (moving && !rustix::fs::fstatvfs(&fd).is_ok_and(|s| s.f_flag.contains(rustix::fs::StatVfsMountFlags::NOSUID)));
    if !privileged { mode = Mode::from_raw_mode(st.st_mode & 0o1777); }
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
    let chmod = |fd: BorrowedFd, mode: Mode| {
        use rustix::io::Errno;
        let r = match fchmod(fd, mode) {
            Err(Errno::PERM) if mode.as_raw_mode() & 0o7000 != 0 => fchmod(fd, Mode::from_raw_mode(mode.as_raw_mode() & 0o777)),
            r => r,
        };
        match r {
            // The drive decides who owns what's made on it and who may use it (a FAT stick mounted for everyone), or it
            // has no modes at all. The copy is made for you alone, so it's never more open than meant.
            Err(Errno::PERM) if fstat(fd)?.st_uid != rustix::process::geteuid().as_raw() => Ok(()),
            Err(Errno::OPNOTSUPP | Errno::NOSYS) => Ok(()),
            r => r,
        }
    };
    if kind == FileType::Directory {
        mkdirat(dst, dname, Mode::RWXU)?; // opened up to the original's mode once filled
        // NOFOLLOW: if someone swapped a symlink in, this fails. Another folder could still be swapped in at the
        // top (nobody else gets into the ones below): with something in it, it isn't ours to fill and give away.
        let out = openat(dst, dname, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(|_| changed())?;
        if top.is_none() {
            for e in Dir::read_from(&out)? { if !matches!(e?.file_name().to_bytes(), b"." | b"..") { return Err(changed()); } }
            let o = fstat(&out)?;
            *top = Some((o.st_dev, o.st_ino));
        }
        let mut items = HashMap::new();
        for e in Dir::read_from(&fd)? {
            let e = e?;
            let n = OsStr::from_bytes(e.file_name().to_bytes());
            if n == "." || n == ".." { continue; }
            let c = copy_at(fd.as_fd(), n, out.as_fd(), n, moving, top)?;
            if moving { items.insert(n.to_os_string(), c); }
        }
        let owned = own(out.as_fd())?; // before the mode: chown clears setuid/setgid
        copy_xattrs(fd.as_fd(), out.as_fd(), owned, privileged);
        chmod(out.as_fd(), mode)?;
        let _ = rustix::fs::futimens(&out, &times(&st)); // last: filling the folder changed its time
        Ok(Copied::Folder(items))
    } else {
        let out = openat(dst, dname, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::RUSR | Mode::WUSR)?;
        let owned = own(out.as_fd())?;
        let (mut src, mut out) = (std::fs::File::from(fd), std::fs::File::from(out));
        if !clone(&src, &out) { std::io::copy(&mut src, &mut out)?; }
        copy_xattrs(src.as_fd(), out.as_fd(), owned, privileged); // after the contents: writing clears capabilities
        chmod(out.as_fd(), mode)?;
        let _ = rustix::fs::futimens(&out, &times(&st));
        // Some shares (sshfs) only say now that they couldn't keep what was written.
        // SAFETY: the handle is ours, and into_raw_fd means nobody else closes it.
        if unsafe { libc::close(std::os::fd::IntoRawFd::into_raw_fd(out)) } != 0 {
            let e = Error::last_os_error();
            if e.kind() != ErrorKind::Interrupted { return Err(e); }
        }
        // As it was before the first byte was read: a change since then shows, also one while copying.
        Ok(Copied::Item(Stamp::of(&st)))
    }
}

pub fn delete(path: &Path) -> Result<Change> {
    let in_trash = trash::item(path).filter(|(item, _)| item == path);
    pinned([path], |[p]| {
        deletable(p)?;
        // Stopped by permissions partway: finishing as root is still what was asked for.
        // A single file is there or gone; of a folder, some may be gone already.
        let is_dir = std::fs::symlink_metadata(p)?.is_dir();
        remove(p).map_err(|e| Fail { partial: is_dir, ..e.into() })
    })?;
    // Deleted from the trash: without its note, file managers would list an item that isn't there.
    if let Some((_, info)) = in_trash && let Err(e) = pinned([&info], |[i]| Ok(std::fs::remove_file(i)?)) {
        crate::app::log(&format!("deleted {}, but not its note in the trash, {}: {}", path.display(), info.display(), e.msg));
    }
    Ok(Change { removed: vec![path.into()], added: vec![] })
}

pub fn rename(path: &Path, new_name: &str) -> Result<(Change, Undo)> {
    if new_name.is_empty() || new_name.contains('/') || new_name == "." || new_name == ".." || new_name.contains('\0') {
        return Err(fail("names can't be empty or contain /"));
    }
    let to = path.with_file_name(new_name);
    pinned([path], |[p]| { unprotected(p)?; move_path(p, &p.with_file_name(new_name)) })?;
    Ok((Change { removed: vec![path.into()], added: vec![to.clone()] }, Undo::back(to, path.into())))
}

/// Make the folders above `dest` that aren't there, starting inside the nearest one that is.
pub(crate) fn make_parents(dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() && let Some(near) = parent.ancestors().find(|a| std::fs::symlink_metadata(a).is_ok()) && near != parent {
        let fd = open_dir(near)?;
        std::fs::create_dir_all(proc_path(&fd).join(parent.strip_prefix(near).expect("an ancestor")))?;
    }
    Ok(())
}

pub fn move_into(path: &Path, dir: &Path) -> Result<(Change, Undo)> {
    let to = dir.join(name_of(path)?);
    pinned([path, &to], |[p, to]| {
        not_backup(to)?;
        unprotected(p)?;
        fits_on(p, to.parent().unwrap(), true)?;
        move_path(p, to)
    })?;
    Ok((Change { removed: vec![path.into()], added: vec![to.clone()] }, Undo::back(to, path.into())))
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
    // What was purged from the trash, removed or changed since doesn't come back: that step is over, or it would block
    // every undo before it for good.
    let gone = |u: &Undo| match u {
        Undo::Restore { item: p, .. } | Undo::MoveBack { now: p, .. } => is_there(p).is_ok_and(|x| !x).then(|| disp_name(p)),
        Undo::Batch(_) => None,
    };
    let no_longer = |names: &[String]| {
        let shown: Vec<_> = names.iter().take(3).map(|n| format!("“{n}”")).collect();
        let more = match names.len() - shown.len() { 0 => String::new(), n => format!(" and {n} more") };
        fail(format!("{}{more} {} there any more, so {} can't be brought back", shown.join(", "), if names.len() == 1 { "isn't" } else { "aren't" }, if names.len() == 1 { "it" } else { "they" }))
    };
    // Another file has the name now, or this one was changed: whoever did that may count on it being there.
    let changed = |u: &Undo| match u {
        Undo::Restore { item: p, seen, .. } | Undo::MoveBack { now: p, seen, .. } =>
            Seen::of(p).is_ok_and(|now| seen.as_ref().is_none_or(|s| !s.still(&now))).then(|| p.display().to_string()),
        Undo::Batch(_) => None,
    };
    let stays = |p: &[String]| fail(format!("changed since, so left where {}: {}{}", if p.len() == 1 { "it is" } else { "they are" },
        p[..p.len().min(3)].join(", "), if p.len() > 3 { format!(" and {} more", p.len() - 3) } else { String::new() }));
    if let Some(n) = gone(&u) { return (Change::default(), Some(no_longer(&[n])), None); }
    if let Some(p) = changed(&u) { return (Change::default(), Some(stays(&[p])), None); }
    let r: Result<Change> = match &u {
        Undo::Restore { item, info, .. } => (|| {
            let dest = trash::restore(item, info)?;
            Ok(Change { removed: vec![item.clone()], added: vec![dest] })
        })(),
        Undo::MoveBack { now, was, on, .. } => (|| {
            may_leave(now)?; // before making folders
            if let Some(m) = on && !mount_points()?.contains(m) {
                return Err(fail(format!("the drive it was on isn't mounted at {} any more, so it stays where it is", m.display())));
            }
            if was.parent().is_some_and(|d| is_there(d).is_ok_and(|x| !x)) { not_backup(was)?; make_parents(was)?; }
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
            let (mut all, mut lost, mut kept) = (Change::default(), vec![], vec![]);
            while let Some(u) = us.pop() {
                if let Some(n) = gone(&u) { lost.push(n); continue; }
                if let Some(p) = changed(&u) { kept.push(p); continue; }
                let (c, e, left) = undo_some(u);
                all.removed.extend(c.removed);
                all.added.extend(c.added);
                if e.is_some() { us.extend(left); return (all, e, (!us.is_empty()).then_some(Undo::Batch(us))); }
            }
            let mut why = vec![];
            if !lost.is_empty() { why.push(no_longer(&lost).msg); }
            if !kept.is_empty() { why.push(stays(&kept).msg); }
            return (all, (!why.is_empty()).then(|| fail(why.join(". Also "))), None);
        }
    };
    match r {
        Ok(c) => (c, None, None),
        Err(e) => { let left = (!e.partial).then_some(u); (Change::default(), Some(e), left) }
    }
}

/// Open `files` and `info` of the trash `dir`, made if they aren't there. Someone else could have made it first
/// on a shared drive, or put a link in its place: each folder is opened without following links and checked,
/// and what's in it is only made and opened through that, so nothing is ever made where a link leads.
fn open_trash(dir: &Path, uid: u32, home: bool) -> Result<(OwnedFd, OwnedFd)> {
    use rustix::fs::{mkdirat, openat, Mode, OFlags};
    use rustix::io::Errno;
    let unusable = |e: Error| if home { e.into() } else { fail(format!("this drive has no trash you can use ({e}); delete permanently instead")) };
    let part = |at: &OwnedFd, name: &OsStr, shown: &Path| -> Result<OwnedFd> {
        let not_ours = || fail(format!("{} isn't a trash folder that only you control; delete permanently instead", shown.display()));
        match mkdirat(at, name, Mode::RWXU) { Ok(()) | Err(Errno::EXIST) => {} Err(e) => return Err(unusable(e.into())) }
        let fd = openat(at, name, OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(|e| if matches!(e, Errno::NOTDIR | Errno::LOOP) { not_ours() } else { unusable(e.into()) })?;
        let it = proc_path(&fd).join(".");
        let open_to_others = || -> std::io::Result<bool> { Ok(std::fs::metadata(&it)?.mode() & 0o022 != 0) };
        if std::fs::metadata(&it)?.uid() != uid && has_owners(&it) { return Err(not_ours()); }
        // Yours, only made too open (a umask of 002, or an older version of bloatmap): that can be put right.
        if open_to_others()? { let _ = std::fs::set_permissions(&it, std::os::unix::fs::PermissionsExt::from_mode(0o700)); }
        if open_to_others()? { return Err(fail(format!("this drive lets everyone change everything, also a trash at {}; delete permanently instead", shown.display()))); }
        Ok(fd)
    };
    let above = dir.parent().unwrap_or(Path::new("/"));
    if home { std::fs::DirBuilder::new().recursive(true).mode(0o700).create(above)?; }
    let fd = part(&open_dir(above)?, &name_of(dir)?, dir)?;
    Ok((part(&fd, "files".as_ref(), &dir.join("files"))?, part(&fd, "info".as_ref(), &dir.join("info"))?))
}

/// Move to the desktop trash (freedesktop.org spec), the same one file managers use.
pub fn trash(path: &Path) -> Result<(Change, Undo)> {
    trash_with(path, trash::home())
}

fn trash_with(path: &Path, home_trash: &Path) -> Result<(Change, Undo)> {
    let path = &std::path::absolute(path)?;
    pinned([path], |[p]| trash_pinned(path, p, home_trash))
}

/// `from` is `path`, pinned.
fn trash_pinned(path: &Path, from: &Path, home_trash: &Path) -> Result<(Change, Undo)> {
    unprotected(from)?;
    guard(from)?;
    let uid = rustix::process::geteuid().as_raw();
    let path_real = real(from);
    if trash::item_in(&path_real, home_trash).is_some() { return Err(fail("it's already in the trash")); }
    // Home trash if it's on the same mount (a rename can't cross from one to another, even of the same drive);
    // otherwise the drive's own trash, which stores paths relative to the drive.
    let at = where_(from)?;
    let same = |d: &Path| where_(&d.join(".")).is_ok_and(|w| w == at);
    let near = home_trash.ancestors().find(|a| std::fs::metadata(a).is_ok());
    let (dir, top) = if near.is_some_and(same) {
        (home_trash.to_path_buf(), None)
    } else {
        let mut top = path_real.parent().unwrap_or(&path_real);
        while let Some(p) = top.parent() && same(p) { top = p; }
        let shared = top.join(".Trash");
        let ok_shared = std::fs::symlink_metadata(&shared).is_ok_and(|m| m.is_dir() && m.mode() & 0o1000 != 0); // must be sticky
        let dir = if ok_shared { shared.join(uid.to_string()) } else { top.join(format!(".Trash-{uid}")) };
        (dir, Some(top.to_path_buf()))
    };
    if dir.starts_with(&path_real) { return Err(fail("the trash itself is in there, so it can't go into it")); }
    if path_real.starts_with(&dir) { return Err(fail("it's already in the trash")); }
    let (files, infos) = open_trash(&dir, uid, top.is_none())?;
    let rel = match &top { Some(t) => path_real.strip_prefix(t).unwrap_or(&path_real), None => &path_real };
    let encoded = &crate::actions::file_uri(rel)["file://".len()..];
    let content = format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", local_time());
    let name = name_of(path)?;
    // Reserve a name by creating its .trashinfo exclusively (as the spec says), then move the item in.
    for k in 1..10_000 {
        let more = if k > 1 { format!(".{k}") } else { String::new() };
        // Room for ".trashinfo": names can be 255 bytes. Restoring uses the full name in there.
        let mut n = shortened(&name, 255 - ".trashinfo".len() - more.len());
        n.push(more);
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
            Ok(()) => return Ok((Change { removed: vec![path.into()], added: vec![item.clone()] }, Undo::restore(item, info))),
            Err(e) => {
                let _ = std::fs::remove_file(&info_at);
                if std::fs::symlink_metadata(&item_at).is_ok() { continue; } // a leftover without an info file: next name
                return Err(e);
            }
        }
    }
    Err(fail("too many items with this name in the trash"))
}

/// The first `max` bytes of a name, not cutting a letter in half.
fn shortened(name: &OsStr, max: usize) -> OsString {
    let b = name.as_bytes();
    let mut end = b.len().min(max);
    while end < b.len() && end > 0 && b[end] & 0xC0 == 0x80 { end -= 1; }
    OsStr::from_bytes(&b[..end]).to_os_string()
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
    let other = Path::new("/dev/shm").join(format!("bloatmap-ops-{}", std::process::id()));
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
    assert!(delete(Path::new("/dev/shm")).unwrap_err().msg.contains("mount"));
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
    /// checked for backups before the first is changed. `done` is called after each one that worked.
    pub fn run_all(list: &[AsRoot], mut done: impl FnMut()) -> Result<()> {
        let mut changed = false;
        let (unlocks, list): (Vec<_>, Vec<_>) = list.iter().partition(|op| matches!(op, AsRoot::Unlock(..)));
        for op in unlocks { let _ = op.run(); } // expired: what's in that backup is refused below, the rest isn't its business
        if list.len() > 1 {
            for op in &list { match op {
                AsRoot::Delete(p) => may_delete(p),
                AsRoot::Rename(p, _) | AsRoot::Move(p, _) => may_change(p),
                _ => Ok(()),
            }.map_err(|e| op.named(e))?; }
        }
        list.iter().try_for_each(|op| {
            op.run().map_err(|e| { let e = Fail { partial: e.partial || changed, ..e }; if list.len() > 1 { op.named(e) } else { e } })?;
            changed = true;
            done();
            Ok(())
        })
    }

    /// What it does, for the question before it. The first word is the verb.
    pub fn say(&self) -> String {
        match self {
            AsRoot::Unlock(p, _) => format!("Unlock {}", p.display()),
            AsRoot::Delete(p) => format!("Delete {}", p.display()),
            AsRoot::Rename(p, n) => format!("Rename {} to “{n}”", p.display()),
            AsRoot::Move(p, d) => format!("Move {} to {}", p.display(), d.display()),
            AsRoot::Copy(p, d) => format!("Copy {} to {}", p.display(), d.display()),
        }
    }

    /// `e`, saying which item it's about.
    fn named(&self, e: Fail) -> Fail {
        let (AsRoot::Unlock(p, _) | AsRoot::Delete(p) | AsRoot::Rename(p, _) | AsRoot::Move(p, _) | AsRoot::Copy(p, _)) = self;
        Fail { msg: format!("“{}”: {}", disp_name(p), e.msg), ..e }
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
    let gone = AsRoot::run_all(&[AsRoot::Unlock("/bk".into(), now - 1), AsRoot::Delete("/bloatmap-nothing/here".into())], || ()).unwrap_err();
    assert!(!gone.msg.contains("10 minutes"), "an unlock that's over is no reason to refuse the rest: {}", gone.msg);
}

/// Backups have a file called `config`. A link of that name to something private is no reason to ask for a password.
#[test]
fn a_private_config_link_is_no_backup() {
    let t = crate::test_dir("config-link");
    let _ = std::fs::remove_dir_all(&t);
    for d in ["closed/in", "x"] { std::fs::create_dir_all(t.join(d)).unwrap(); }
    std::fs::write(t.join("x/file"), "1").unwrap();
    std::os::unix::fs::symlink(std::fs::canonicalize(&t).unwrap().join("closed/in"), t.join("x/config")).unwrap();
    let mode = |m| std::fs::set_permissions(t.join("closed"), std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
    mode(0);
    let r = delete(&t.join("x/file"));
    mode(0o700);
    r.map_err(|e| e.msg).unwrap();
    std::fs::remove_dir_all(&t).unwrap();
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
            ("trash", trash_with(&p, &home_trash).map(|_| ())), ("undo", undo(Undo::back(p.clone(), t.join("x"))).map(|_| ())),
            ("delete as root", AsRoot::run_all(&[AsRoot::Delete(p.clone())], || ())),
            ("several as root", AsRoot::run_all(&[AsRoot::Delete(t.join("to")), AsRoot::Delete(p.clone())], || panic!("changed something first")))] {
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
fn the_trash_takes_what_it_can_and_says_why_not() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let t = crate::test_dir("trash-odd");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("share")).unwrap();
    let t = std::fs::canonicalize(&t).unwrap();
    let bin = t.join("share/Trash");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().mode() & 0o777;
    let put = |n: &OsStr| { let p = t.join(n); std::fs::write(&p, "x").unwrap(); p };
    // Made as open as a umask of 002 leaves it, by hand or by an older version: put right, not refused.
    if has_owners(&t) {
        for d in ["share/Trash", "share/Trash/files", "share/Trash/info"] {
            std::fs::create_dir(t.join(d)).unwrap();
            std::fs::set_permissions(t.join(d), std::fs::Permissions::from_mode(0o775)).unwrap();
        }
        let (_, u) = trash_with(&put("a".as_ref()), &bin).map_err(|e| e.msg).unwrap();
        for d in [&bin, &bin.join("files"), &bin.join("info")] { assert_eq!(mode(d) & 0o022, 0, "{}", d.display()); }
        undo(u).unwrap();
        // New: private from the start.
        std::fs::remove_dir_all(&bin).unwrap();
        trash_with(&put("a".as_ref()), &bin).unwrap();
        assert_eq!((mode(&bin), mode(&bin.join("info"))), (0o700, 0o700));
    }
    // Longer than ".trashinfo" leaves room for, twice, also with letters of several bytes.
    for long in ["n".repeat(251), "ü".repeat(127)] {
        let mut undos = vec![];
        for _ in 0..2 { undos.push(trash_with(&put(long.as_ref()), &bin).map_err(|e| e.msg).unwrap().1); }
        assert!(undo(undos.pop().unwrap()).unwrap().added[0].ends_with(&long), "back under its full name");
    }
    // A name that isn't UTF-8 is found again.
    let odd = OsStr::from_bytes(b"caf\xe9");
    if std::fs::write(t.join(odd), "x").is_ok() {
        let (c, _) = trash_with(&t.join(odd), &bin).unwrap();
        assert!(trash::item_in(&c.added[0], &bin).is_some());
    }
    // Already in there, or the trash is in it.
    let (c, _) = trash_with(&put("b".as_ref()), &bin).unwrap();
    for p in [c.added[0].clone(), bin.join("files"), bin.join("info")] {
        let e = trash_with(&p, &bin).unwrap_err().msg;
        assert!(e.contains("already in the trash"), "{}: {e}", p.display());
    }
    for p in [t.join("share"), bin.clone()] {
        let e = trash_with(&p, &bin).unwrap_err().msg;
        assert!(e.contains("the trash itself is in there"), "{}: {e}", p.display());
    }
    // A link where the trash or a part of it should be: nothing is made behind it.
    std::fs::create_dir(t.join("elsewhere")).unwrap();
    std::fs::create_dir(t.join("bin3")).unwrap();
    if symlink("elsewhere", t.join("bin2")).is_ok() && symlink("../elsewhere", t.join("bin3/files")).is_ok() {
        let f = put("c".as_ref());
        for b in ["bin2", "bin3"] { assert!(trash_with(&f, &t.join(b)).unwrap_err().msg.contains("only you control"), "{b}"); }
        assert!(f.is_file() && std::fs::read_dir(t.join("elsewhere")).unwrap().next().is_none(), "made something behind the link");
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn a_refused_delete_says_whether_something_may_be_gone() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() { return; } // nothing is refused
    let t = crate::test_dir("refused-delete");
    std::fs::create_dir_all(t.join("closed/sub")).unwrap();
    std::fs::write(t.join("closed/f"), "f").unwrap();
    let mode = |m| std::fs::set_permissions(t.join("closed"), std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    if std::fs::write(t.join("closed/probe"), "").is_err() { // else a drive without permissions
        let e = delete(&t.join("closed/f")).unwrap_err();
        assert!(e.denied && !e.partial, "a file is still all there");
        // Your own files next to it, in a folder you may change, aren't gone before the password either.
        std::fs::create_dir(t.join("open")).unwrap();
        std::fs::write(t.join("open/mine"), "m").unwrap();
        for p in [t.join("closed"), t.clone()] {
            let e = delete(&p).unwrap_err();
            assert!(e.denied && !e.partial, "{}: {}", p.display(), e.msg);
        }
        assert!(t.join("closed/f").exists() && t.join("closed/sub").exists() && t.join("open/mine").exists());
    }
    mode(0o755);
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn undo_goes_on_without_what_is_gone() {
    let t = crate::test_dir("undo-gone");
    let _ = std::fs::remove_dir_all(&t);
    let (home_trash, work) = (t.join("Trash"), t.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    let mut us = vec![];
    for n in ["a", "b", "c", "d"] { std::fs::write(work.join(n), n).unwrap(); us.push(trash_with(&work.join(n), &home_trash).unwrap().1); }
    // "b" and "d" were purged from the trash meanwhile.
    for n in ["b", "d"] { std::fs::remove_file(home_trash.join("files").join(n)).unwrap(); }
    let (c, e, left) = undo_some(Undo::Batch(us));
    assert_eq!(c.added, [work.join("c"), work.join("a")]);
    let e = e.unwrap();
    assert!(e.msg.contains("“d”, “b” aren't there any more") && !e.denied, "{}", e.msg);
    assert!(left.is_none(), "nothing to try again");
    // A single one, and a rename whose file was removed.
    let (_, u) = trash_with(&work.join("a"), &home_trash).unwrap();
    std::fs::remove_file(home_trash.join("files/a")).unwrap();
    assert!(matches!(undo_some(u), (_, Some(e), None) if e.msg.contains("isn't there any more")));
    let (_, u) = rename(&work.join("c"), "c2").unwrap();
    std::fs::remove_file(work.join("c2")).unwrap();
    assert!(matches!(undo_some(u), (_, Some(_), None)));
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn mount_points_are_read_like_the_kernel_writes_them() {
    assert_eq!(unescape_mount(br"/mnt/My\040Disk\134x\0a"), Path::new(r"/mnt/My Disk\x\0a"));
    assert!(mount_points().unwrap().iter().any(|m| m == Path::new("/proc")));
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
        let other = Path::new("/dev/shm").join(format!("bloatmap-refused-{}", std::process::id()));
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
    let check = |d: &Path, moved: bool| {
        for (f, n, v) in &kept {
            // One more copy of a program doesn't get what the first was given.
            if *n == "security.capability" && !moved { assert_eq!(get(&d.join(f), n), None, "{}", d.display()); continue; }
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
    check(&t.join("copy/dir"), false);
    let (_, u) = move_into(&dir, &other).unwrap();
    check(&other.join("dir"), true);
    undo(u).unwrap();
    // A shared folder's mode (setgid, sticky) must not stop a copy to a drive that can't hold it.
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o3775)); // FAT refuses: nothing to test from there
    copy_into(&dir, &other).unwrap();
    for d in [&t, &other] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn deleting_from_the_trash_takes_its_note_too() {
    let t = crate::test_dir("trash-note");
    let _ = std::fs::remove_dir_all(&t);
    let trash = t.join(".Trash-1000");
    std::fs::create_dir_all(trash.join("files/d")).unwrap();
    std::fs::create_dir_all(trash.join("info")).unwrap();
    std::fs::write(trash.join("files/d/f"), "x").unwrap();
    let note = trash.join("info/d.trashinfo");
    std::fs::write(&note, "[Trash Info]\nPath=d\n").unwrap();
    delete(&trash.join("files/d/f")).map_err(|e| e.msg).unwrap();
    assert!(note.exists(), "the folder it was in is still there to restore");
    delete(&trash.join("files/d")).map_err(|e| e.msg).unwrap();
    assert!(!note.exists());
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn undo_leaves_what_changed_since() {
    let t = crate::test_dir("undo-changed");
    let _ = std::fs::remove_dir_all(&t);
    let (from, to) = (t.join("from"), t.join("to"));
    for d in [&from, &to] { std::fs::create_dir_all(d).unwrap(); }
    std::fs::create_dir(from.join("dir")).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
    for n in ["edited", "replaced", "same"] { std::fs::write(from.join(n), "first").unwrap(); }
    for n in ["edited", "replaced", "same", "dir"] { std::fs::File::open(from.join(n)).unwrap().set_modified(old).unwrap(); }
    let us: Vec<_> = ["edited", "replaced", "same", "dir"].iter().map(|n| move_into(&from.join(n), &to).unwrap().1).collect();
    std::thread::sleep(std::time::Duration::from_secs(3)); // f2fs dates a moved folder now, and changes within 2 s of that don't show
    std::fs::write(to.join("edited"), "other").unwrap(); // as long as it was
    std::fs::remove_file(to.join("replaced")).unwrap();
    std::fs::write(to.join("replaced"), "a new one").unwrap();
    std::fs::write(to.join("dir/new"), "x").unwrap();
    let (c, e, left) = undo_some(Undo::Batch(us));
    assert_eq!(c.added, [from.join("same")], "what's untouched still comes back");
    let e = e.unwrap();
    assert!(e.msg.contains("changed since, so left where they are") && ["edited", "replaced", "dir"].iter().all(|n| e.msg.contains(n)), "{}", e.msg);
    assert!(left.is_none(), "it would stand in the way of every undo before it");
    assert_eq!(std::fs::read_to_string(to.join("replaced")).unwrap(), "a new one");
    assert!(to.join("edited").exists() && to.join("dir/new").exists());
    // One by itself; and one that only got a new name in between, by an undo of ours.
    let (_, a) = rename(&from.join("same"), "b").unwrap();
    let (_, b) = rename(&from.join("b"), "c").unwrap();
    undo(b).map_err(|e| e.msg).unwrap();
    undo(a).map_err(|e| e.msg).unwrap();
    let (_, u) = rename(&from.join("same"), "b").unwrap();
    std::fs::write(from.join("b"), "longer than before").unwrap();
    assert!(matches!(undo_some(u), (_, Some(e), None) if e.msg.contains("left where it is")));
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn undo_knows_our_own_work_from_that_of_others() {
    let t = crate::test_dir("own-work");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("X")).unwrap();
    let t = std::fs::canonicalize(&t).unwrap();
    for f in ["X/f", "X/g"] { std::fs::write(t.join(f), "1").unwrap(); }
    std::fs::create_dir(t.join("bin")).unwrap();
    let old = |p: &str| std::fs::File::open(t.join(p)).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(86_400)).unwrap();
    old("X");
    let (_, mut a) = rename(&t.join("X"), "Y").unwrap();
    let ((_, b), work) = own_work(&a.folders(), &[t.join("Y/f"), t.join("bin/f")], || move_into(&t.join("Y/f"), &t.join("bin")).unwrap());
    a.catch_up(&work);
    let (_, work) = own_work(&a.folders(), &b.paths(), || undo(b).unwrap());
    a.catch_up(&work);
    undo(a).map_err(|e| e.msg).unwrap();
    // Someone else was there first: our work on top of theirs doesn't hide it.
    old("X");
    let (_, mut a) = rename(&t.join("X"), "Y").unwrap();
    std::fs::write(t.join("Y/theirs"), "1").unwrap();
    let (_, work) = own_work(&a.folders(), &[t.join("Y/f")], || delete(&t.join("Y/f")).unwrap());
    a.catch_up(&work);
    assert!(undo(a).unwrap_err().msg.contains("changed since"));
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn undo_makes_a_folder_that_is_gone() {
    let t = crate::test_dir("undo-gone");
    let _ = std::fs::remove_dir_all(&t);
    for d in ["a/b", "c"] { std::fs::create_dir_all(t.join(d)).unwrap(); }
    std::fs::write(t.join("a/b/f"), "1").unwrap();
    let (_, u) = move_into(&t.join("a/b/f"), &t.join("c")).unwrap();
    delete(&t.join("a")).unwrap();
    undo(u).map_err(|e| e.msg).unwrap();
    assert!(t.join("a/b/f").exists());
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn names_fat_refuses() {
    for n in ["a:b", "what?", "a\\b", "tab\there"] { assert!(refused_on_fat(OsStr::new(n)), "{n}"); }
    for n in ["plain.txt", "ünï (1) [2] + ; = ,", "..."] { assert!(!refused_on_fat(OsStr::new(n)), "{n}"); }
}
