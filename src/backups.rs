//! Backups and snapshots: find out whether a path is inside one, so nothing ever changes them by accident.
//! Checked on the real location (symlinks resolved), for every folder above it, by asking the kernel where
//! it can and by the layouts backup tools leave behind otherwise.
//!
//! - `Locked`: a confirmed snapshot or a backup repository. Never changed; there is no override.
//! - `Guarded`: a backup tool's folder made of plain files (Timeshift rsync, Back In Time, rsnapshot).
//!   Read-only until the user unlocks it on purpose, for 10 minutes at most.
//! - `Hint`: only the name suggests a backup. Nothing is locked; the card says so.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

/// The strongest finding for `path` or any folder above it.
pub fn classify(path: &Path) -> Option<Found> { classify_with(path, &rsnapshot_roots(), &fstab_mounts()) }

fn classify_with(path: &Path, rsnapshot: &[PathBuf], fstab: &[PathBuf]) -> Option<Found> {
    let real = real_path(path);
    let mut best: Option<Found> = None;
    for a in real.ancestors() {
        if let Some(f) = check_one(a, rsnapshot, fstab) && best.as_ref().is_none_or(|b| f.tier > b.tier) { best = Some(f); }
        if best.as_ref().is_some_and(|b| b.tier == Tier::Locked) { break; }
    }
    best
}

/// `path` with symlinks resolved; for a path that doesn't exist yet, its parent's.
fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| match (path.parent().and_then(|p| std::fs::canonicalize(p).ok()), path.file_name()) {
        (Some(p), Some(n)) => p.join(n),
        _ => path.to_path_buf(),
    })
}

fn check_one(a: &Path, rsnapshot: &[PathBuf], fstab: &[PathBuf]) -> Option<Found> {
    let name = a.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let parent_name = a.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let found = |tier, tool: &str| Some(Found { tier, root: a.to_path_buf(), what: format!("{tool} from {}", date_of(a)) });

    // Confirmed snapshots and repositories.
    if parent_name == "snapshot" && a.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == ".zfs") {
        return found(Tier::Locked, "a ZFS snapshot");
    }
    if let Some(f) = btrfs_snapshot(a, fstab) { return Some(f); }
    if name == "snapshot" && parent_name.chars().all(|c| c.is_ascii_digit()) && !parent_name.is_empty()
        && a.parent().is_some_and(|p| p.join("info.xml").is_file())
        && a.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == ".snapshots") {
        return found(Tier::Locked, "a Snapper snapshot");
    }
    if std::fs::read(a.join("README")).is_ok_and(|r| r.starts_with(b"This is a Borg Backup repository")) {
        return found(Tier::Locked, "a Borg backup repository");
    }
    if a.join("config").is_file() && ["keys", "snapshots", "data", "index"].iter().all(|d| a.join(d).is_dir()) {
        return found(Tier::Locked, "a restic backup repository");
    }
    if a.join("kopia.repository.f").is_file() { return found(Tier::Locked, "a Kopia backup repository"); }
    if name == "System Volume Information" { return found(Tier::Locked, "Windows restore points"); }

    // Backup tools that keep plain folders.
    if a.join("info.json").is_file() && parent_name == "snapshots"
        && a.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n.to_string_lossy().starts_with("timeshift")) {
        return found(Tier::Guarded, "a Timeshift backup");
    }
    if a.join("fileinfo.bz2").is_file() && a.join("backup").is_dir() { return found(Tier::Guarded, "a Back In Time snapshot"); }
    if rsnapshot.iter().any(|r| r == a) { return found(Tier::Guarded, "rsnapshot backups"); }

    // Only the name.
    let n = name.to_lowercase();
    if n.starts_with("backup") || n == ".snapshots" || n == "snapshots" || n.starts_with("timeshift") {
        return found(Tier::Hint, "possibly a backup");
    }
    None
}

/// A btrfs snapshot (a subvolume with a parent). One exception: a writable snapshot mounted where
/// /etc/fstab says is the running system after a rollback (openSUSE, Timeshift restore), not a backup.
fn btrfs_snapshot(a: &Path, fstab: &[PathBuf]) -> Option<Found> {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    const BTRFS: i64 = 0x9123_683E;
    if !rustix::fs::statfs(a).is_ok_and(|s| s.f_type as i64 == BTRFS) { return None; }
    let st = statx(CWD, a, AtFlags::empty(), StatxFlags::INO | StatxFlags::MNT_ID).ok()?;
    if st.stx_ino != 256 { return None; } // subvolume roots are inode 256
    let fd = rustix::fs::open(a, rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC, rustix::fs::Mode::empty()).ok()?;
    if !crate::scan::is_snapshot(&fd) { return None; }
    let mount_root = a.parent().is_none_or(|p| statx(CWD, p, AtFlags::empty(), StatxFlags::MNT_ID).is_ok_and(|ps| ps.stx_mnt_id != st.stx_mnt_id));
    if mount_root && !read_only(&fd) && fstab.iter().any(|m| m == a) { return None; }
    Some(Found { tier: Tier::Locked, root: a.to_path_buf(), what: format!("a btrfs snapshot from {}", date_of(a)) })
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

/// Snapshot folders named in /etc/rsnapshot.conf.
fn rsnapshot_roots() -> Vec<PathBuf> {
    let text = std::fs::read_to_string("/etc/rsnapshot.conf").unwrap_or_default();
    text.lines().filter_map(|l| l.strip_prefix("snapshot_root")).map(|r| PathBuf::from(r.trim().trim_end_matches('/'))).filter(|p| p.is_absolute()).collect()
}

/// Mount points listed in /etc/fstab.
fn fstab_mounts() -> Vec<PathBuf> {
    let text = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
    text.lines().filter(|l| !l.trim_start().starts_with('#')).filter_map(|l| l.split_whitespace().nth(1)).map(PathBuf::from).collect()
}

/// "12 Dec 2026": when the folder was created, or last changed if the filesystem doesn't say.
fn date_of(p: &Path) -> String {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    let Ok(st) = statx(CWD, p, AtFlags::empty(), StatxFlags::BTIME | StatxFlags::MTIME) else { return "an unknown date".into() };
    let secs = if st.stx_mask & StatxFlags::BTIME.bits() != 0 { st.stx_btime.tv_sec } else { st.stx_mtime.tv_sec };
    // SAFETY: localtime_r only writes the struct we hand it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&(secs as libc::time_t), &mut tm) };
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{} {} {}", tm.tm_mday, MONTHS[tm.tm_mon.clamp(0, 11) as usize], tm.tm_year + 1900)
}

/// The one guarded backup unlocked right now, and until when.
static UNLOCKED: Mutex<Option<(PathBuf, Instant)>> = Mutex::new(None);
pub const UNLOCK_FOR: Duration = Duration::from_secs(10 * 60);

/// Allow changes inside a guarded backup for a while. Locked ones can't be unlocked.
pub fn unlock(root: &Path) { *UNLOCKED.lock().unwrap() = Some((root.to_path_buf(), Instant::now() + UNLOCK_FOR)); }
pub fn lock() { *UNLOCKED.lock().unwrap() = None; }
/// The unlocked backup and the time left, if any.
pub fn unlocked() -> Option<(PathBuf, Duration)> {
    let mut u = UNLOCKED.lock().unwrap();
    match &*u {
        Some((root, until)) if *until > Instant::now() => Some((root.clone(), *until - Instant::now())),
        _ => { *u = None; None }
    }
}

/// Whether bloatmap may change `path`. The reason, for people, when it may not.
pub fn check(path: &Path) -> Result<(), String> { classify(path).and_then(|f| refusal(&f)).map_or(Ok(()), Err) }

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
    queue: Arc<(Mutex<Vec<PathBuf>>, Condvar)>, // newest last: what's under the pointer now goes first
    rx: Receiver<(PathBuf, Option<Found>)>,
    done: HashMap<PathBuf, Option<Found>>,
    pending: HashSet<PathBuf>,
}

impl Lookup {
    /// `wake` is called after each answer, so the window can redraw.
    pub fn new(wake: impl Fn() + Send + 'static) -> Lookup {
        let queue: Arc<(Mutex<Vec<PathBuf>>, Condvar)> = Arc::default();
        let (tx, rx) = channel();
        let q = queue.clone();
        std::thread::spawn(move || loop {
            let p = {
                let mut v = q.1.wait_while(q.0.lock().unwrap(), |v| v.is_empty()).unwrap();
                v.pop().unwrap()
            };
            let f = classify(&p);
            if tx.send((p, f)).is_err() { return; }
            wake();
        });
        Lookup { queue, rx, done: HashMap::new(), pending: HashSet::new() }
    }

    /// The answer for `p`: None while it's still being looked up.
    pub fn get(&mut self, p: &Path) -> Option<Option<Found>> {
        for (p, f) in self.rx.try_iter() { self.pending.remove(&p); self.done.insert(p, f); }
        if let Some(f) = self.done.get(p) { return Some(f.clone()); }
        if self.pending.insert(p.to_path_buf()) {
            let mut v = self.queue.0.lock().unwrap();
            v.push(p.to_path_buf());
            if v.len() > 64 { let old = v.remove(0); self.pending.remove(&old); } // the pointer moved on long ago
            self.queue.1.notify_one();
        }
        None
    }

    /// Forget answers (after a rescan, folders may have changed).
    pub fn clear(&mut self) { self.done.clear(); }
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
    for d in ["keys", "snapshots", "data", "index"] { mk(&format!("restic/{d}")); } touch("restic/config", "x");
    mk("kopia/p0"); touch("kopia/kopia.repository.f", "{}");
    mk("pool/.zfs/snapshot/daily-1/etc");
    mk("rsnap/daily.0/localhost");
    mk("My Backups/old"); mk("plain/docs");
    let rs = [t.join("rsnap")];
    let fstab = fstab_mounts(); // a live system can run from a writable snapshot (after a rollback)
    let tier = |p: &str| classify_with(&t.join(p), &rs, &fstab).map(|f| (f.tier, f.what.split(" from ").next().unwrap().to_string()));
    use Tier::*;
    assert_eq!(tier("timeshift/snapshots/2026-12-12_10-00-01/localhost/home"), Some((Guarded, "a Timeshift backup".into())));
    assert_eq!(tier("bit/backintime/host/user/1/20261212-100000-123/backup/etc"), Some((Guarded, "a Back In Time snapshot".into())));
    assert_eq!(tier(".snapshots/42/snapshot/usr"), Some((Locked, "a Snapper snapshot".into())));
    assert_eq!(tier("borg/data/0"), Some((Locked, "a Borg backup repository".into())));
    assert_eq!(tier("restic/data"), Some((Locked, "a restic backup repository".into())));
    assert_eq!(tier("kopia/p0"), Some((Locked, "a Kopia backup repository".into())));
    assert_eq!(tier("pool/.zfs/snapshot/daily-1/etc"), Some((Locked, "a ZFS snapshot".into())));
    assert_eq!(tier("rsnap/daily.0/localhost"), Some((Guarded, "rsnapshot backups".into())));
    assert_eq!(tier("My Backups/old"), None, "only names starting with backup count");
    assert_eq!(tier("plain/docs"), None);
    // A path that doesn't exist yet (a move destination) is judged by its folder; symlinks by where they lead.
    assert_eq!(tier("borg/data/new-file").map(|t| t.0), Some(Locked));
    std::os::unix::fs::symlink(t.join("borg/data"), t.join("plain/sneaky")).unwrap();
    assert_eq!(tier("plain/sneaky").map(|t| t.0), Some(Locked));
    // The running system is never mistaken for a backup, even when / or /home is a writable snapshot.
    for p in [PathBuf::from("/"), std::env::temp_dir(), PathBuf::from(std::env::var_os("HOME").unwrap_or_default())] {
        assert!(classify(&p).is_none_or(|f| f.tier != Locked), "{} came out locked: {:?}", p.display(), classify(&p));
    }
    std::fs::remove_dir_all(&t).unwrap();
}
