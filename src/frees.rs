//! "Frees if deleted": how much of a folder's size deleting it would actually give back.
//! Data shared with a snapshot or a reflink copy stays on disk (the kernel flags those extents SHARED via
//! FIEMAP, no root needed), and a file with hardlinks outside the folder isn't removed at all.
use crate::tree::{FileId, Tree, DIR, INCOMPLETE, SKIPPED, UNREADABLE};
use rayon::prelude::*;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, StatxFlags, CWD};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Frees {
    pub frees: u64,     // certainly freed
    pub shared: u64,    // shared with snapshots or copies: freed only if nothing else uses it
    pub inside: u64,    // of that, what files in the folder share with each other: freed, unless something outside uses it too
    pub linked: u64,    // files with hardlinks outside the folder: not freed
    pub compressed: bool, // some of it is stored compressed, so the drive gives back less than these sizes
    pub inline: u64,    // small files btrfs keeps in its metadata: a snapshot holds on to them, and nothing says so
    pub unchecked: u64, // couldn't open or map (no permission, or the filesystem can't say)
    pub hidden: bool,   // a folder in it couldn't be read, so there's more than all this
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sure { Exact, Partly, Little, Unknown }

impl Frees {
    /// The line for people, and how good the news is.
    pub fn headline(&self) -> (String, Sure) {
        let human = crate::app::human;
        let known = self.shared + self.linked;
        let less = self.compressed || self.inline > 0 && self.inline * 100 >= self.frees;
        let missing = self.hidden || self.unchecked > 0;
        if known == 0 && !missing { return (format!("Deleting frees {}{}", if less { "up to " } else { "" }, human(self.frees)), Sure::Exact); }
        if self.frees + known == 0 { return ("Couldn't check what deleting frees".into(), Sure::Unknown); }
        if known > 0 && self.frees * 100 < self.frees + known {
            if self.inside * 100 >= self.frees + known { return (format!("Deleting frees up to {}", human(self.frees + self.inside)), Sure::Partly); }
            // What couldn't be checked may well be freed.
            if self.hidden || self.unchecked * 100 >= self.frees + known { return ("Couldn't check all of what deleting frees".into(), Sure::Unknown); }
            return ("Deleting frees almost nothing".into(), Sure::Little);
        }
        (format!("Deleting frees {} {}", if less { "around" } else { "at least" }, human(self.frees)), Sure::Partly)
    }
}

/// What `check` found out about one file.
#[derive(Default)]
struct Checked {
    bytes: u64, frees: u64, shared: u64, inline: bool, unchecked: bool,
    link: Option<(FileId, u32)>, // identity and number of names, if it has several
    ranges: Vec<(u64, u64)>,     // its shared blocks: (where on the drive, length)
}

#[derive(Default)]
pub struct Job { pub cancel: AtomicBool, pub files: AtomicU64 }

/// Check every file under node `root`. None if cancelled.
pub fn compute(t: &Tree, root: usize, job: &Job) -> Option<Frees> {
    let mut files = vec![];
    let mut hidden = false;
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &t.nodes[i];
        hidden |= n.flags & (UNREADABLE | INCOMPLETE) != 0;
        if n.flags & SKIPPED != 0 { continue; }
        if n.flags & DIR != 0 { stack.extend(t.children(i)); } else { files.push(i); }
    }
    let compressed = AtomicBool::new(false);
    // On threads of its own: checks stuck on a dead share must not hold up the next ones.
    let per: Vec<_> = rayon::ThreadPoolBuilder::new().num_threads(4).build().expect("threads").install(|| files.par_iter().map(|&i| {
        if job.cancel.load(Relaxed) { return None; }
        job.files.fetch_add(1, Relaxed);
        Some(check(&t.path(i), t.nodes[i].size, &compressed))
    }).collect::<Option<_>>())?;

    let mut out = Frees { compressed: compressed.into_inner(), hidden, ..Default::default() };
    let mut ranges: HashMap<u64, (u32, u64)> = HashMap::new(); // where on the drive: used how often here, length
    let mut add = |c: Checked| {
        if c.unchecked { out.unchecked += c.bytes; return; }
        out.frees += c.frees;
        out.shared += c.shared;
        if c.inline { out.inline += c.bytes; }
        for (at, len) in c.ranges { let e = ranges.entry(at).or_insert((0, len)); e.0 += 1; e.1 = e.1.min(len); }
    };
    let mut links: HashMap<FileId, (u32, u32, Checked)> = HashMap::new(); // names seen here, of how many
    let mut linked = 0;
    for c in per {
        match c.link { Some((id, names)) => links.entry(id).or_insert((0, names, c)).0 += 1, None => add(c) }
    }
    for (seen, names, c) in links.into_values() { if seen >= names { add(c); } else { linked += c.bytes; } }
    // shortcut: only pieces starting at the same place count, so copies stored in different pieces come out too low.
    out.inside = ranges.into_values().filter(|r| r.0 > 1).map(|r| r.1).sum::<u64>().min(out.shared);
    out.linked = linked;
    Some(out)
}

/// One file, of `size` when it was scanned. Sets `compressed` if it is.
fn check(path: &std::path::Path, size: u64, compressed: &AtomicBool) -> Checked {
    let st = match rustix::fs::statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE | StatxFlags::NLINK | StatxFlags::INO | StatxFlags::BLOCKS) {
        Ok(st) => st,
        Err(rustix::io::Errno::NOENT) => return Checked::default(), // gone since: nothing left to free
        Err(_) => return Checked { bytes: size.max(1), unchecked: true, ..Default::default() }, // a share that dropped, say
    };
    let bytes = st.stx_blocks * 512;
    let link = (st.stx_nlink > 1).then_some(((st.stx_dev_major, st.stx_dev_minor, st.stx_ino), st.stx_nlink));
    if FileType::from_raw_mode(st.stx_mode as u32) != FileType::RegularFile || bytes == 0 { return Checked { bytes, frees: bytes, link, ..Default::default() }; }
    let unknown = Checked { bytes, unchecked: true, link, ..Default::default() };
    let Ok(fd) = open_file(path) else { return unknown };
    let fs = rustix::fs::fstatfs(&fd).map_or(0, |s| s.f_type);
    // SMB shares answer with made-up blocks that are never shared, whatever the drive behind them does.
    if matches!(fs, 0xFF53_4D42 | 0xFE53_4D42) { return unknown; }
    match extent_map(fd.as_raw_fd()) {
        Ok(m) => {
            if m.iter().any(|e| is_compressed(e.flags)) { compressed.store(true, Relaxed); }
            let ranges: Vec<_> = m.iter().filter(|e| e.flags & EXTENT_SHARED != 0).map(|e| (e.physical, e.length)).collect();
            let total: u64 = m.iter().map(|e| e.length).sum();
            let s = (bytes as u128 * ranges.iter().map(|r| r.1).sum::<u64>() as u128 / total.max(1) as u128) as u64; // scale to the size the map shows
            Checked { bytes, frees: bytes - s, shared: s, inline: m.iter().any(|e| e.flags & EXTENT_INLINE != 0), link, ranges, ..Default::default() }
        }
        // tmpfs and ramfs keep data in memory and can't share it, they just can't say so.
        Err(_) if matches!(fs, 0x0102_1994 | 0x8584_58f6) => Checked { bytes, frees: bytes, link, ..Default::default() },
        Err(_) => unknown,
    }
}

/// Open for reading, whatever took the file's place meanwhile: a symlink isn't followed, a pipe doesn't wait.
pub fn open_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let f = std::fs::File::from(rustix::fs::open(path, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty())?);
    if f.metadata()?.is_file() { Ok(f) } else { Err(std::io::Error::other("not a file any more")) }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Extent { pub logical: u64, pub physical: u64, pub length: u64, reserved64: [u64; 2], pub flags: u32, reserved: [u32; 3] }
#[repr(C)]
struct Fiemap { start: u64, length: u64, flags: u32, mapped: u32, count: u32, reserved: u32, extents: [Extent; 64] }
const FS_IOC_FIEMAP: u64 = 0xC020_660B; // _IOWR('f', 11, struct fiemap)
const EXTENT_LAST: u32 = 0x1;
const EXTENT_INLINE: u32 = 0x200;
pub const EXTENT_SHARED: u32 = 0x2000;
/// Compressed. (Encrypted files on ext4 are ENCODED too, 0x8, but say so with 0x80 and are stored full size.)
pub fn is_compressed(flags: u32) -> bool { flags & (0x8 | 0x80) == 0x8 }

/// Every extent of an open file.
pub fn extent_map(fd: i32) -> std::io::Result<Vec<Extent>> {
    let (mut out, mut start) = (vec![], 0u64);
    loop {
        // SAFETY: plain-old-data struct, all-zero is valid.
        let mut m: Fiemap = unsafe { std::mem::zeroed() };
        m.start = start;
        m.length = u64::MAX;
        m.count = 64;
        // SAFETY: the kernel writes at most `count` extents into the buffer we own.
        if unsafe { libc::ioctl(fd, FS_IOC_FIEMAP as _, &mut m) } < 0 { return Err(std::io::Error::last_os_error()); }
        if m.mapped == 0 { return Ok(out); }
        let before = start;
        for e in &m.extents[..m.mapped as usize] {
            out.push(*e);
            if e.flags & EXTENT_LAST != 0 { return Ok(out); }
            start = e.logical.saturating_add(e.length);
        }
        if start <= before { return Err(std::io::Error::other("the drive's answer goes in circles")); }
    }
}

#[test]
fn reflinks_and_hardlinks_are_not_counted_as_freed() {
    // Needs a copy-on-write filesystem for the reflink part; target/ sits on the repo's filesystem.
    let t = crate::test_dir("frees-test");
    let _ = std::fs::remove_dir_all(&t);
    let dir = t.join("dir");
    std::fs::create_dir_all(&dir).unwrap();
    let data: Vec<u8> = (0..4u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(dir.join("plain"), &data).unwrap();
    std::fs::write(dir.join("linked"), &data).unwrap();
    std::fs::hard_link(dir.join("linked"), t.join("other-link")).unwrap();
    std::fs::write(dir.join("cloned"), &data).unwrap();
    std::fs::File::open(dir.join("cloned")).unwrap().sync_all().unwrap();
    let cow = std::process::Command::new("cp").arg("--reflink=always").arg(dir.join("cloned")).arg(t.join("copy")).status().unwrap().success();
    for f in ["plain", "linked"] { std::fs::File::open(dir.join(f)).unwrap().sync_all().unwrap(); }

    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    let i = tree.find(&dir).unwrap();
    let r = compute(&tree, i, &Job::default()).unwrap();
    let mb4 = 4u64 << 20;
    assert_eq!(r.unchecked, 0, "{r:?}");
    assert!(r.linked >= mb4, "hardlink outside the folder frees nothing: {r:?}");
    if cow {
        assert!(r.shared >= mb4 && r.frees >= mb4 && r.frees < 2 * mb4, "reflinked file is shared, plain one freed: {r:?}");
    }
    // Deleting the whole test root removes every link and both clones' owner folder: the hardlink is freed.
    let all = compute(&tree, 0, &Job::default()).unwrap();
    assert_eq!(all.linked, 0, "{all:?}");
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn copies_in_the_same_folder_are_freed_together() {
    let t = crate::test_dir("frees-inside");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("dir")).unwrap();
    let data: Vec<u8> = (0..4u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(t.join("dir/a"), &data).unwrap();
    std::fs::File::open(t.join("dir/a")).unwrap().sync_all().unwrap();
    let cp = |to: &str| std::process::Command::new("cp").arg("--reflink=always").arg(t.join("dir/a")).arg(t.join(to)).status().unwrap().success();
    if cp("dir/b") {
        std::fs::hard_link(t.join("dir/b"), t.join("dir/b2")).unwrap(); // one file, not a third copy
        let tree = crate::scan::scan(&t, &Default::default()).unwrap();
        let r = compute(&tree, 0, &Job::default()).unwrap();
        assert!(r.shared >= 8 << 20 && (4 << 20..5 << 20).contains(&r.inside), "{r:?}");
        assert_eq!(r.headline(), (format!("Deleting frees up to {}", crate::app::human(r.frees + r.inside)), Sure::Partly));
        // One with its only twin outside: nothing comes back.
        std::fs::remove_file(t.join("dir/b")).unwrap();
        std::fs::remove_file(t.join("dir/b2")).unwrap();
        assert!(cp("outside"));
        let tree = crate::scan::scan(&t.join("dir"), &Default::default()).unwrap();
        let r = compute(&tree, 0, &Job::default()).unwrap();
        assert_eq!((r.inside, r.headline().1), (0, Sure::Little), "{r:?}");
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn hidden_and_unreadable_files_are_not_almost_nothing() {
    const MB: u64 = 1 << 20;
    let says = |f: Frees| f.headline().1;
    let shared = Frees { shared: 100 * MB, ..Default::default() };
    assert_eq!(says(shared), Sure::Little);
    assert_eq!(says(Frees { unchecked: MB / 2, ..shared }), Sure::Little);
    assert_eq!(says(Frees { unchecked: 50 * MB, ..shared }), Sure::Unknown);
    assert_eq!(says(Frees { hidden: true, ..shared }), Sure::Unknown);
    let plain = Frees { frees: 100 * MB, ..Default::default() };
    assert_eq!(says(plain), Sure::Exact);
    assert!(Frees { hidden: true, ..plain }.headline().0.contains("at least"));
    assert!(Frees { inline: 2 * MB, ..plain }.headline().0.contains("up to") && !Frees { inline: MB / 2, ..plain }.headline().0.contains("up to"));

    // Two names of a file nobody can open (root can: nothing to test there).
    let t = crate::test_dir("frees-hidden");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(t.join("a"), vec![1u8; 1 << 20]).unwrap();
    std::fs::File::open(t.join("a")).unwrap().sync_all().unwrap();
    std::fs::hard_link(t.join("a"), t.join("b")).unwrap();
    std::fs::set_permissions(t.join("a"), std::os::unix::fs::PermissionsExt::from_mode(0o0)).unwrap();
    if std::fs::File::open(t.join("a")).is_err() {
        let r = compute(&crate::scan::scan(&t, &Default::default()).unwrap(), 0, &Job::default()).unwrap();
        assert!((1..2 << 20).contains(&r.unchecked), "counted once: {r:?}");
        std::fs::create_dir(t.join("one")).unwrap();
        std::fs::rename(t.join("b"), t.join("one/b")).unwrap();
        let r = compute(&crate::scan::scan(&t.join("one"), &Default::default()).unwrap(), 0, &Job::default()).unwrap();
        assert!(r.unchecked == 0 && r.linked > 0, "its other name is elsewhere: {r:?}");
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn tmpfs_files_are_fully_freed() {
    let d = std::path::Path::new("/dev/shm");
    if !rustix::fs::statfs(d).is_ok_and(|s| s.f_type == 0x0102_1994) { return; } // no tmpfs here
    let t = d.join(format!("bloatmap-frees-{}", std::process::id()));
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(t.join("f"), vec![7u8; 1 << 20]).unwrap();
    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    let r = compute(&tree, 0, &Job::default()).unwrap();
    std::fs::remove_dir_all(&t).unwrap();
    assert_eq!((r.unchecked, r.frees), (0, 1 << 20), "{r:?}");
}

#[test]
fn what_cannot_be_reached_is_not_nothing() {
    if rustix::process::geteuid().is_root() { return; } // root reaches it
    use std::os::unix::fs::PermissionsExt;
    let t = crate::test_dir("frees-unreachable");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("d")).unwrap();
    std::fs::write(t.join("d/f"), vec![1u8; 1 << 20]).unwrap();
    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    let mode = |m| std::fs::set_permissions(t.join("d"), std::fs::Permissions::from_mode(m)).unwrap();
    mode(0);
    let r = compute(&tree, 0, &Job::default()).unwrap();
    mode(0o700);
    assert_eq!(r.headline().1, Sure::Unknown, "{r:?}");
    std::fs::remove_dir_all(&t).unwrap();
}
