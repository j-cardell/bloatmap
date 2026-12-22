//! Backups and snapshots: find out whether a path is inside one, so nothing ever changes them by accident.
//! Checked on the real location (symlinks resolved), for every folder above it, by asking the kernel where
//! it can and by the layouts backup tools leave behind otherwise. Before a folder goes anywhere, everything
//! in it is checked too (`Rules::refusal_below`, called by ops.rs).
//!
//! - `Locked`: a confirmed snapshot or a backup repository. Never changed; there is no override.
//! - `Guarded`: a backup tool's folder made of plain files (Timeshift rsync, Back In Time, rsnapshot).
//!   Read-only until the user unlocks it on purpose, for 10 minutes at most.
//! - `Hint`: only the name suggests a backup. Nothing is locked; the card says so.
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{Error, ErrorKind, Read, Result};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier { Hint, Guarded, Locked }

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub tier: Tier,
    /// The top folder of the backup or snapshot: what an unlock applies to.
    pub root: PathBuf,
    /// For people: "a Snapper snapshot from 12 Dec 2026".
    pub what: String,
}

/// What this computer's own settings say about backups. Read once per question, not once per folder.
pub struct Rules { rsnapshot: Vec<PathBuf>, fstab: Vec<PathBuf> }

impl Rules {
    pub fn read() -> Rules { Rules { rsnapshot: rsnapshot_roots(Path::new("/etc/rsnapshot.conf"), 0), fstab: fstab_mounts() } }

    /// The strongest finding for `path` or any folder above it. An error: there's no telling.
    fn classify(&self, path: &Path) -> Result<Option<Found>> {
        if let Some(Err(e)) = path.parent().map(std::fs::canonicalize) && !absent(&e) { return Err(unsure(path, e)); }
        let real = real_path(path);
        let mut best: Option<Found> = None;
        // A link itself is an ordinary file: what it leads to doesn't matter, and may not answer.
        let link = std::fs::symlink_metadata(&real).is_ok_and(|m| m.is_symlink());
        for a in real.ancestors().skip(link as usize) {
            if let Some(f) = check_one(a, &self.rsnapshot).map_err(|e| unsure(a, e))? && best.as_ref().is_none_or(|b| f.tier > b.tier) { best = Some(f); }
            if best.as_ref().is_some_and(|b| b.tier == Tier::Locked) { return Ok(best); }
        }
        Ok(btrfs_snapshot(&real, &self.fstab).map_err(|e| unsure(&real, e))?.or(best))
    }

    /// Whether the folder `dir` (symlinks resolved) can go along when a folder above it is changed: not if it's a backup.
    /// `names`: what's in it. `subvol`: it's on another btrfs subvolume than its parent.
    pub fn refusal_below(&self, dir: &Path, names: &[OsString], subvol: bool) -> Result<()> {
        const TELLS: [&str; 7] = ["README", "config", "kopia.repository.f", "info.json", "info.xml", "snapshot", "fileinfo.bz2"];
        // Most folders are ruled out by their names alone, without asking the drive again.
        let maybe = names.iter().any(|n| TELLS.iter().any(|t| n == t) || is_rotation(n))
            || dir.file_name().is_some_and(|n| n == "System Volume Information")
            || dir.parent().and_then(Path::file_name).is_some_and(|n| n == "snapshot")
            || self.rsnapshot.iter().any(|r| r == dir);
        let mut f = if maybe { check_one(dir, &self.rsnapshot).map_err(|e| unsure(dir, e))?.filter(|f| f.tier != Tier::Hint) } else { None };
        if f.is_none() && subvol { f = btrfs_snapshot(dir, &self.fstab).map_err(|e| unsure(dir, e))?; }
        let Some(f) = f.filter(|f| refusal(f).is_some()) else { return Ok(()) };
        Err(Error::other(match f.tier {
            Tier::Locked => format!("{} in it is {}. bloatmap never changes those", dir.display(), f.what),
            _ => format!("{} in it is {}, which bloatmap keeps read-only. Go there, right-click it and choose Unlock changes if you really mean to", dir.display(), f.what),
        }))
    }
}

/// For showing. Before changing anything, ask `check`: that one also says no when there's no telling.
pub fn classify(path: &Path) -> Option<Found> { Rules::read().classify(path).ok().flatten() }

/// "It isn't there", as opposed to "can't look".
fn absent(e: &Error) -> bool { matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) || e.raw_os_error() == Some(libc::ELOOP) }

fn unsure(p: &Path, e: Error) -> Error { Error::new(e.kind(), format!("can't tell if {} is a backup, so it stays as it is ({e})", p.display())) }

fn is(p: &Path, what: fn(&std::fs::Metadata) -> bool) -> Result<bool> {
    match std::fs::metadata(p) { Ok(m) => Ok(what(&m)), Err(e) if absent(&e) => Ok(false), Err(e) => Err(e) }
}
fn is_file(p: &Path) -> Result<bool> { is(p, std::fs::Metadata::is_file) }
fn is_dir(p: &Path) -> Result<bool> { is(p, std::fs::Metadata::is_dir) }

/// `path` with the symlinks above it resolved. If it's a symlink itself, it stays one: changing or deleting it
/// does nothing to what it leads to. Folders that don't exist yet are added as they are.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()) };
    for a in dir.ancestors() {
        if let Ok(real) = std::fs::canonicalize(a) { return real.join(dir.strip_prefix(a).expect("an ancestor")).join(name); }
    }
    path.to_path_buf()
}

fn check_one(a: &Path, rsnapshot: &[PathBuf]) -> Result<Option<Found>> {
    let name = a.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let above = |n: usize| a.ancestors().nth(n).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let found = |tier, tool: &str| Ok(Some(Found { tier, root: a.to_path_buf(), what: format!("{tool} from {}", date_in(&name).unwrap_or_else(|| date_of(a))) }));

    // Confirmed snapshots and repositories.
    if above(1) == "snapshot" && above(2) == ".zfs" { return found(Tier::Locked, "a ZFS snapshot"); }
    // The numbered folder, not just the snapshot in it: without its info.xml Snapper loses track of it.
    if above(1) == ".snapshots" && !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) && (is_file(&a.join("info.xml"))? || is_dir(&a.join("snapshot"))?) {
        return found(Tier::Locked, "a Snapper snapshot");
    }
    let config = match is_file(&a.join("config")) {
        // A link to something private. Backup tools make a file, so this one isn't theirs.
        Err(e) if e.kind() == ErrorKind::PermissionDenied && a.join("config").is_symlink() => false,
        r => r?,
    };
    let readme = a.join("README");
    // Without "Backup" from Borg 1.0, and repositories keep the file they were made with.
    match starts_with(&readme, b"This is a Borg Backup repository").and_then(|yes| Ok(yes || starts_with(&readme, b"This is a Borg repository")?)) {
        Ok(true) => return found(Tier::Locked, "a Borg backup repository"),
        Ok(false) => {}
        // Someone's private README, with nothing else of Borg's beside it.
        Err(e) if e.kind() == ErrorKind::PermissionDenied && !config => {}
        Err(e) => return Err(e),
    }
    // Borg 2 says it in its `config` folder. Anyone can have a private folder of that name: not a sign by itself.
    for (f, text) in [("config/config", &b"# This is a Borg Backup repository"[..]), ("config/readme", b"This is a Borg Backup repository")] {
        match starts_with(&a.join(f), text) {
            Ok(true) => return found(Tier::Locked, "a Borg backup repository"),
            Ok(false) => {}
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {}
            Err(e) => return Err(e),
        }
    }
    if config {
        let mut all = true;
        for d in ["keys", "snapshots", "data", "index"] { all = all && is_dir(&a.join(d))?; }
        if all { return found(Tier::Locked, "a restic backup repository"); }
    }
    if is_file(&a.join("kopia.repository.f"))? { return found(Tier::Locked, "a Kopia backup repository"); }
    // Restore points are only at the top of a Windows drive. USB sticks have a folder of this name with next to nothing in it.
    if name == "System Volume Information" && let Some(top) = a.parent() && is_ntfs_top(top)? { return found(Tier::Locked, "Windows restore points"); }

    // Backup tools that keep plain folders.
    // By what's in it too: the drive or folder it's on can be mounted anywhere.
    // shortcut: with only its `localhost` folder mounted somewhere, nothing there tells.
    if is_file(&a.join("info.json"))? && ((above(1) == "snapshots" && above(2).starts_with("timeshift")) || is_dir(&a.join("localhost"))?) { return found(Tier::Guarded, "a Timeshift backup"); }
    if is_file(&a.join("fileinfo.bz2"))? && is_dir(&a.join("backup"))? { return found(Tier::Guarded, "a Back In Time snapshot"); }
    if rsnapshot.iter().any(|r| r == a) || rotates(a)? { return found(Tier::Guarded, "rsnapshot backups"); }

    // Only the name.
    let n = name.to_lowercase();
    if n.starts_with("backup") || n == ".snapshots" || n == "snapshots" || n.starts_with("timeshift") {
        return found(Tier::Hint, "possibly a backup");
    }
    Ok(None)
}

/// Whether `p` is a regular file that begins with `text`. Reads no more than that: it could be anything.
fn starts_with(p: &Path, text: &[u8]) -> Result<bool> {
    let mut b = vec![0; text.len()];
    if !is_file(p)? { return Ok(false); }
    match std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut b)) {
        Ok(()) => Ok(b == text),
        Err(e) if absent(&e) || e.kind() == ErrorKind::UnexpectedEof => Ok(false), // gone since, or shorter
        Err(e) => Err(e),
    }
}

/// The names rsnapshot gives its backups: "daily.0" is the newest, "daily.1" the one before.
const ROTATIONS: [&str; 9] = ["alpha", "beta", "gamma", "delta", "hourly", "daily", "weekly", "monthly", "yearly"];
fn is_rotation(n: &OsStr) -> bool {
    n.to_str().and_then(|n| n.split_once('.')).is_some_and(|(k, n)| ROTATIONS.contains(&k) && n.parse::<u16>().is_ok())
}

/// Whether `dir` holds rsnapshot backups going by the names, for a backup drive this computer's settings don't
/// mention. Two of them at least: a single "daily.0" could be anything.
fn rotates(dir: &Path) -> Result<bool> {
    let has = |k: &str, n: u8| is_dir(&dir.join(format!("{k}.{n}")));
    let mut first = vec![];
    for k in ROTATIONS { if has(k, 0)? { first.push(k); } }
    Ok(match first[..] { [] => false, [k] => has(k, 1)?, _ => true })
}

/// Whether `dir` is where an NTFS drive is mounted.
fn is_ntfs_top(dir: &Path) -> Result<bool> {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    // ntfs, ntfs3, and FUSE, which ntfs-3g uses: that one could be another drive too, so rather locked than not.
    const NTFS: [i64; 3] = [0x5346_544E, 0x7366_746E, 0x6573_5546];
    let mount = |p: &Path| statx(CWD, p, AtFlags::empty(), StatxFlags::MNT_ID).map(|s| s.stx_mnt_id).ok();
    Ok(NTFS.contains(&rustix::fs::statfs(dir)?.f_type) && dir.parent().is_none_or(|p| mount(p) != mount(dir)))
}

/// The btrfs snapshot (a subvolume made from another) that `path` is on. Only the innermost subvolume counts:
/// a /home of its own isn't part of the snapshot the system booted from. And the running system is never a
/// backup, also when it's a writable snapshot after a rollback (openSUSE, a Timeshift restore): that's the
/// subvolume mounted at / or where /etc/fstab says.
fn btrfs_snapshot(path: &Path, fstab: &[PathBuf]) -> Result<Option<Found>> {
    use std::os::unix::fs::MetadataExt;
    const BTRFS: i64 = 0x9123_683E;
    let dev = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.dev()).ok(); // every subvolume has its own
    let mut near = path;
    let on = loop {
        match std::fs::symlink_metadata(near) {
            Ok(m) => break Some(m.dev()),
            Err(e) if absent(&e) => match near.parent() { Some(p) => near = p, None => return Ok(None) },
            Err(e) => return Err(e),
        }
    };
    // From its top folder down. With only a folder of it mounted (a bind mount), that one stands in for the top.
    // `near` is in it even if it was swapped for something else since we asked: never empty.
    let mut chain: Vec<&Path> = near.ancestors().skip(1).take_while(|a| dev(a) == on).collect();
    chain.reverse();
    chain.push(near);
    if rustix::fs::statfs(chain[0])?.f_type != BTRFS { return Ok(None); }
    let open = |p: &Path| { use rustix::fs::{open, Mode, OFlags}; open(p, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(Error::from) };
    let live = |m: &Path| dev(m) == on && open(m).is_ok_and(|fd| !read_only(&fd));
    if live(Path::new("/")) || fstab.iter().any(|m| live(m)) { return Ok(None); }
    // Any folder in it can tell, so if you may enter the top one but not list it, ask the next.
    let mut why = None;
    let Some(fd) = chain.iter().find_map(|p| open(p).map_err(|e| if !absent(&e) { why = Some(e); }).ok()) else {
        return why.map_or(Ok(None), Err); // no error: a single file mounted by itself
    };
    let kind = if crate::scan::is_snapshot(&fd) { "snapshot" }
        else if crate::scan::was_received(&fd) && read_only(&fd) { "backup" } // writable: it was restored, and is in use
        else { return Ok(None) };
    let made = crate::scan::subvol_made(&fd).map_or_else(|| date_of(chain[0]), day);
    Ok(Some(Found { tier: Tier::Locked, root: chain[0].to_path_buf(), what: format!("a btrfs {kind} from {made}") }))
}

fn read_only(fd: &rustix::fd::OwnedFd) -> bool {
    const GETFLAGS: u64 = (2 << 30) | (8 << 16) | (0x94 << 8) | 25; // BTRFS_IOC_SUBVOL_GETFLAGS, _IOR(0x94, 25, u64)
    const RDONLY: u64 = 1 << 1;
    let mut flags = 0u64;
    use rustix::fd::AsRawFd;
    // SAFETY: the ioctl writes one u64 into `flags`.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), GETFLAGS as _, &mut flags) };
    r != 0 || flags & RDONLY != 0 // can't tell: treat as read-only, which keeps it locked
}

/// Snapshot folders named in rsnapshot's settings and the files they include. Fields are separated by tabs.
fn rsnapshot_roots(conf: &Path, depth: u8) -> Vec<PathBuf> {
    let path = |b: &[u8]| PathBuf::from(OsStr::from_bytes(b.trim_ascii()));
    let mut out = vec![];
    for l in std::fs::read(conf).unwrap_or_default().split(|&b| b == b'\n') {
        let mut f = l.split(|&b| b == b'\t').filter(|f| !f.is_empty());
        let (Some(key), Some(value)) = (f.next(), f.next()) else { continue };
        match key.trim_ascii() {
            b"snapshot_root" => out.push(path(value)),
            b"include_conf" if depth < 8 => out.extend(rsnapshot_roots(&path(value), depth + 1)), // a `command` isn't a file: nothing
            _ => {}
        }
    }
    out.into_iter().filter(|p| p.is_absolute()).map(|p| std::fs::canonicalize(&p).unwrap_or(p)).collect()
}

/// Mount points listed in /etc/fstab.
fn fstab_mounts() -> Vec<PathBuf> {
    let text = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
    text.lines().filter(|l| !l.trim_start().starts_with('#')).filter_map(|l| l.split_whitespace().nth(1))
        .map(|m| PathBuf::from(m.replace("\\040", " "))).filter(|p| p.is_absolute()).collect()
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// "12 Dec 2026" from a name like "2026-12-12_10-00-01" or "20261212-100000-123". Backup tools name folders by
/// when the backup ran, while the folder's own dates can be the original's.
fn date_in(name: &str) -> Option<String> {
    let b = name.as_bytes();
    let digits: Vec<u8> = if b.get(4) == Some(&b'-') && b.get(7) == Some(&b'-') { [&b[..4], &b[5..7], b.get(8..10)?].concat() } else { b.get(..8)?.to_vec() };
    let n = std::str::from_utf8(&digits).ok().filter(|d| d.bytes().all(|c| c.is_ascii_digit()))?.parse::<usize>().ok()?;
    let (y, m, d) = (n / 10_000, n / 100 % 100, n % 100);
    ((1990..2200).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d)).then(|| format!("{d} {} {y}", MONTHS[m - 1]))
}

/// "12 Dec 2026": when the folder was created, or last changed if the filesystem doesn't say.
fn date_of(p: &Path) -> String {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    let Ok(st) = statx(CWD, p, AtFlags::empty(), StatxFlags::BTIME | StatxFlags::MTIME) else { return "an unknown date".into() };
    day(if st.stx_mask & StatxFlags::BTIME.bits() != 0 { st.stx_btime.tv_sec } else { st.stx_mtime.tv_sec })
}

fn day(secs: i64) -> String {
    // SAFETY: localtime_r only writes the struct we hand it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&(secs as libc::time_t), &mut tm) };
    format!("{} {} {}", tm.tm_mday, MONTHS[tm.tm_mon.clamp(0, 11) as usize], tm.tm_year + 1900)
}

/// The one guarded backup unlocked right now, and until when.
static UNLOCKED: Mutex<Option<(PathBuf, Instant)>> = Mutex::new(None);
pub const UNLOCK_FOR: Duration = Duration::from_secs(10 * 60);

/// Allow changes inside a guarded backup for a while. Locked ones can't be unlocked.
pub fn unlock(root: &Path) { *UNLOCKED.lock().unwrap() = Some((root.to_path_buf(), Instant::now() + UNLOCK_FOR)); }
/// The unlock given in the window, for the root helper: until when, in Unix time. The time spent on the password counts.
pub fn unlock_until(root: &Path, unix: u64) -> std::result::Result<(), String> {
    let left = (UNIX_EPOCH + Duration::from_secs(unix)).duration_since(SystemTime::now()).ok().filter(|d| !d.is_zero() && *d <= UNLOCK_FOR);
    let left = left.ok_or("the 10 minutes for changing that backup are over. Unlock it again")?;
    *UNLOCKED.lock().unwrap() = Some((root.to_path_buf(), Instant::now() + left));
    Ok(())
}
pub fn lock() { *UNLOCKED.lock().unwrap() = None; }
/// The unlocked backup and the time left, if any.
pub fn unlocked() -> Option<(PathBuf, Duration)> {
    let mut u = UNLOCKED.lock().unwrap();
    match &*u {
        Some((root, until)) if *until > Instant::now() => Some((root.clone(), *until - Instant::now())),
        _ => { *u = None; None }
    }
}

/// Whether bloatmap may change `path`. The reason, for people, when it may not: also when there's no telling.
pub fn check(path: &Path) -> Result<()> { Rules::read().classify(path)?.and_then(|f| refusal(&f)).map_or(Ok(()), |e| Err(Error::other(e))) }

/// Why nothing inside `f` may change right now, or None if it may.
pub fn refusal(f: &Found) -> Option<String> {
    match f.tier {
        Tier::Locked => Some(format!("that's inside {}. It's a backup, so bloatmap won't change anything in it", f.what)),
        Tier::Guarded if unlocked().is_none_or(|(r, _)| r != f.root) =>
            Some(format!("that's inside {}, which bloatmap keeps read-only. Right-click it and choose Unlock changes if you really mean to", f.what)),
        _ => None,
    }
}

/// `classify` on a background thread, for the window. On a network share one lookup can take
/// seconds (a NAS waking a sleeping disk for a file that isn't there), and the window must never
/// wait for that. Operations still call `check` themselves before changing anything.
pub struct Lookup {
    queue: Arc<Queue>, // newest last: what's under the pointer now goes first
    rx: Receiver<(u64, PathBuf, Option<Found>)>,
    round: u64, // goes up with every `clear`: answers to older questions are dropped
    done: HashMap<PathBuf, Option<Found>>,
    pending: HashSet<PathBuf>,
}

/// What's still to look up, with the round it was asked in.
type Queue = (Mutex<Vec<(u64, PathBuf)>>, Condvar);

impl Lookup {
    /// `wake` is called after each answer, so the window can redraw.
    pub fn new(wake: impl Fn() + Send + 'static) -> Lookup {
        let queue: Arc<Queue> = Arc::default();
        let (tx, rx) = channel();
        let q = queue.clone();
        std::thread::spawn(move || loop {
            let (round, p) = {
                let mut v = q.1.wait_while(q.0.lock().unwrap(), |v| v.is_empty()).unwrap();
                v.pop().unwrap()
            };
            let f = classify(&p);
            if tx.send((round, p, f)).is_err() { return; }
            wake();
        });
        Lookup { queue, rx, round: 0, done: HashMap::new(), pending: HashSet::new() }
    }

    /// The answer for `p`: None while it's still being looked up.
    pub fn get(&mut self, p: &Path) -> Option<Option<Found>> {
        for (round, p, f) in self.rx.try_iter() {
            if round != self.round { continue; }
            self.pending.remove(&p);
            if self.done.len() > 5000 { self.done.clear(); } // a long look around; asking again is cheap
            self.done.insert(p, f);
        }
        if let Some(f) = self.done.get(p) { return Some(f.clone()); }
        if self.pending.insert(p.to_path_buf()) {
            let mut v = self.queue.0.lock().unwrap();
            v.push((self.round, p.to_path_buf()));
            if v.len() > 64 { let (_, old) = v.remove(0); self.pending.remove(&old); } // the pointer moved on long ago
            self.queue.1.notify_one();
        }
        None
    }

    /// Forget all answers, the ones on their way too: something was changed or rescanned.
    pub fn clear(&mut self) {
        self.round += 1;
        self.queue.0.lock().unwrap().clear();
        self.pending.clear();
        self.done.clear();
    }
}

#[test]
fn lookup_answers_without_blocking() {
    let mut l = Lookup::new(|| {});
    let t = std::env::temp_dir().join(format!("bloatmap-lookup-{}", std::process::id()));
    std::fs::create_dir_all(t.join("borg/data")).unwrap();
    std::fs::write(t.join("borg/README"), "This is a Borg Backup repository.\n").unwrap();
    let p = t.join("borg/data");
    assert_eq!(l.get(&p), None, "the first ask only queues it");
    let start = Instant::now();
    let got = loop {
        if let Some(f) = l.get(&p) { break f; }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(got.map(|f| f.tier), Some(Tier::Locked));
    // An answer on its way when things change is about how they were: not used.
    let q = t.join("borg/other");
    assert_eq!(l.get(&q), None);
    std::thread::sleep(Duration::from_millis(200));
    l.clear();
    assert_eq!((l.get(&q), l.get(&p)), (None, None), "asked again after a clear");
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn recognizes_backup_layouts() {
    let t = std::env::temp_dir().join(format!("bloatmap-backups-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&t);
    let mk = |p: &str| std::fs::create_dir_all(t.join(p)).unwrap();
    let touch = |p: &str, s: &str| std::fs::write(t.join(p), s).unwrap();
    mk("timeshift/snapshots/2026-12-12_10-00-01/localhost/home"); touch("timeshift/snapshots/2026-12-12_10-00-01/info.json", "{}");
    mk("bit/backintime/host/user/1/20261212-100000-123/backup/etc"); touch("bit/backintime/host/user/1/20261212-100000-123/fileinfo.bz2", "");
    mk(".snapshots/42/snapshot/usr"); touch(".snapshots/42/info.xml", "<snapshot/>");
    mk("borg/data/0"); touch("borg/README", "This is a Borg Backup repository.\nSee https://borgbackup.readthedocs.io/\n"); touch("borg/config", "[repository]\n");
    mk("borg10/data/0"); touch("borg10/README", "This is a Borg repository\n"); touch("borg10/config", "[repository]\n"); // as Borg 1.0 made them
    mk("borg2/config"); mk("borg2/packs"); touch("borg2/config/config", "# This is a Borg Backup repository.\n# See https://borgbackup.readthedocs.io/\n\n[repository]\nversion = 5\n");
    for d in ["keys", "snapshots", "data", "index"] { mk(&format!("restic/{d}")); } touch("restic/config", "x");
    mk("kopia/p0"); touch("kopia/kopia.repository.f", "{}");
    mk("pool/.zfs/snapshot/daily-1/etc");
    mk("rsnap/daily.0/localhost");
    mk("My Backups/old"); mk("plain/docs");
    // rsnapshot's own settings: tabs, a file they include, a path through a symlink, bytes that aren't UTF-8.
    std::os::unix::fs::symlink(t.join("rsnap"), t.join("rs-link")).unwrap();
    std::fs::write(t.join("rs.conf"), [b"# caf\xe9\nno_create_root\t1\ninclude_conf\t", t.join("rs2.conf").as_os_str().as_bytes(), b"\n"].concat()).unwrap();
    touch("rs2.conf", &format!("snapshot_root\t\t{}/\t\n", t.join("rs-link").display()));
    let rules = Rules { rsnapshot: rsnapshot_roots(&t.join("rs.conf"), 0), ..Rules::read() };
    assert_eq!(rules.rsnapshot, [std::fs::canonicalize(t.join("rsnap")).unwrap()]);
    let tier = |p: &str| rules.classify(&t.join(p)).unwrap().map(|f| (f.tier, f.what.split(" from ").next().unwrap().to_string()));
    use Tier::*;
    assert_eq!(tier("timeshift/snapshots/2026-12-12_10-00-01/localhost/home"), Some((Guarded, "a Timeshift backup".into())));
    assert_eq!(tier("bit/backintime/host/user/1/20261212-100000-123/backup/etc"), Some((Guarded, "a Back In Time snapshot".into())));
    assert_eq!(tier(".snapshots/42/snapshot/usr"), Some((Locked, "a Snapper snapshot".into())));
    for p in ["borg/data/0", "borg10/data/0", "borg2/packs"] { assert_eq!(tier(p), Some((Locked, "a Borg backup repository".into())), "{p}"); }
    assert_eq!(tier("restic/data"), Some((Locked, "a restic backup repository".into())));
    assert_eq!(tier("kopia/p0"), Some((Locked, "a Kopia backup repository".into())));
    assert_eq!(tier("pool/.zfs/snapshot/daily-1/etc"), Some((Locked, "a ZFS snapshot".into())));
    assert_eq!(tier("rsnap/daily.0/localhost"), Some((Guarded, "rsnapshot backups".into())));
    assert_eq!(tier("My Backups/old"), None, "only names starting with backup count");
    assert_eq!(tier("plain/docs"), None);
    // A path that doesn't exist yet (a move destination) is judged by its folder; symlinks by where they lead.
    assert_eq!(tier("borg/data/new-file").map(|t| t.0), Some(Locked));
    std::os::unix::fs::symlink(t.join("borg/data"), t.join("plain/sneaky")).unwrap();
    assert_eq!(tier("plain/sneaky"), None, "the link itself is an ordinary file");
    assert_eq!(tier("plain/sneaky/0").map(|t| t.0), Some(Locked), "what's behind it isn't");
    std::os::unix::fs::symlink("/usr/bin", t.join("borg/data/link")).unwrap();
    assert_eq!(tier("borg/data/link").map(|t| t.0), Some(Locked), "a link in a backup is part of it, wherever it leads");
    assert_eq!(tier("borg/data/new/folders/file").map(|t| t.0), Some(Locked), "several folders that don't exist yet");
    // Snapper keeps track of a snapshot in the numbered folder around it.
    for p in [".snapshots/42", ".snapshots/42/info.xml"] { assert_eq!(tier(p).map(|t| t.0), Some(Locked), "{p}"); }
    // A backup drive from another computer: rsnapshot's names, without its settings.
    for d in ["other/daily.0/localhost", "other/daily.1", "one/daily.0"] { mk(d); }
    assert_eq!(tier("other/daily.1/etc"), Some((Guarded, "rsnapshot backups".into())));
    assert_eq!(tier("one/daily.0/etc"), None);
    // Timeshift's folder mounted somewhere else, or just one of its snapshots.
    mk("mounted/2026-12-12_10-00-01/localhost/etc"); touch("mounted/2026-12-12_10-00-01/info.json", "{}");
    assert_eq!(tier("mounted/2026-12-12_10-00-01/localhost/etc"), Some((Guarded, "a Timeshift backup".into())));
    mk("project/src"); touch("project/info.json", "{}");
    assert_eq!(tier("project/src"), None);
    // Windows leaves this on USB sticks; only a Windows drive has restore points in it.
    mk("stick/System Volume Information");
    assert_eq!(tier("stick/System Volume Information/x"), None);
    // Dates: from the name, which is when the backup ran.
    let date = |p: &str| rules.classify(&t.join(p)).unwrap().unwrap().what.split(" from ").nth(1).unwrap().to_string();
    assert_eq!(date("timeshift/snapshots/2026-12-12_10-00-01/x"), "12 Dec 2026");
    assert_eq!(date("bit/backintime/host/user/1/20261212-100000-123/backup"), "12 Dec 2026");
    assert_eq!((date_in("99999999"), date_in("2026-13-01"), date_in("borg")), (None, None, None));
    // Something odd called README is left alone: opening a pipe would wait forever.
    mk("odd");
    rustix::fs::mkfifoat(rustix::fs::CWD, t.join("odd/README"), rustix::fs::Mode::RWXU).unwrap();
    assert_eq!(tier("odd/x"), None);
    // The running system is never mistaken for a backup, even when / or /home is a writable snapshot.
    for p in [PathBuf::from("/"), std::env::temp_dir(), PathBuf::from(std::env::var_os("HOME").unwrap_or_default())] {
        assert!(classify(&p).is_none_or(|f| f.tier != Locked), "{} came out locked: {:?}", p.display(), classify(&p));
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn no_telling_is_no() {
    use std::os::unix::fs::PermissionsExt;
    let t = crate::test_dir("backups-unsure");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("repo/data")).unwrap();
    std::fs::write(t.join("repo/README"), "This is a Borg Backup repository.\n").unwrap();
    std::fs::write(t.join("repo/data/1"), "x").unwrap();
    let private = |on| std::fs::set_permissions(t.join("repo/README"), std::fs::Permissions::from_mode(if on { 0 } else { 0o644 })).unwrap();
    private(true);
    if std::fs::File::open(t.join("repo/README")).is_err() { // root, FAT and some shares can still read it
        assert!(check(&t.join("repo/data/1")).is_ok(), "just a README that isn't yours");
        std::fs::write(t.join("repo/config"), "[repository]\n").unwrap();
        for p in ["repo/data/1", "repo/data", "repo"] {
            let e = check(&t.join(p)).unwrap_err();
            assert!(e.kind() == ErrorKind::PermissionDenied && e.to_string().contains("can't tell if"), "{p}: {e}"); // root may know
        }
        let e = crate::ops::delete(&t).unwrap_err();
        assert!(e.denied && !e.partial && e.msg.contains("can't tell if") && t.join("repo/data/1").exists(), "{}", e.msg);
    }
    private(false);
    // A link into a backup, or to nowhere, is only a link.
    for (l, to) in [("to-repo", t.join("repo")), ("round", t.join("round")), ("nowhere", "/nonexistent/x".into())] {
        if std::os::unix::fs::symlink(&to, t.join(l)).is_ok() { assert!(check(&t.join(l)).is_ok(), "{l}"); }
    }
    std::fs::remove_dir_all(&t).unwrap();
}
