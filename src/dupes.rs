//! Duplicate finder and merge (dedupe). Finding narrows cheaply before reading: same size, then skip copies
//! that already share their disk blocks (FIEMAP), then the first and last 64 KB, then the full contents.
//! Merging asks the kernel (FIDEDUPERANGE) to point copies at the same blocks; the kernel compares the
//! bytes itself and refuses if they differ, so file contents never change.
use crate::frees::extent_map;
use crate::tree::{Tree, DIR, SKIPPED};
use rayon::prelude::*;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, StatxFlags, CWD};
use std::collections::HashMap;
use std::hash::Hasher;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub const MIN_SIZE: u64 = 1 << 20;

/// Identical files. `copies` lists each separate copy; paths already sharing blocks with it ride along.
#[derive(Debug, Clone)]
pub struct Group { pub size: u64, pub copies: Vec<Vec<PathBuf>> }

impl Group {
    /// Bytes beyond the first copy: the most merging can give back (less if a snapshot also holds them, or they're compressed).
    pub fn wasted(&self) -> u64 { self.size * (self.copies.len() as u64 - 1) }
}

#[derive(Default)]
pub struct Job { pub cancel: AtomicBool, pub files: AtomicU64, pub hashed: AtomicU64 }

pub fn find(t: &Tree, root: usize, job: &Job) -> Option<Vec<Group>> {
    let mut files = vec![];
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &t.nodes[i];
        if n.flags & SKIPPED != 0 { continue; }
        if n.flags & DIR != 0 { stack.extend(t.children(i)); } else if n.size >= MIN_SIZE { files.push(i); }
    }
    // 1. Exact length and identity; hardlinks are one file, not copies.
    let stats: Vec<_> = files.par_iter().filter_map(|&i| {
        if job.cancel.load(Relaxed) { return None; }
        job.files.fetch_add(1, Relaxed);
        let p = t.path(i);
        let st = rustix::fs::statx(CWD, &p, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE | StatxFlags::SIZE | StatxFlags::INO).ok()?;
        (FileType::from_raw_mode(st.stx_mode as u32) == FileType::RegularFile)
            .then_some(((st.stx_dev_major, st.stx_dev_minor, st.stx_size), st.stx_ino, p))
    }).collect();
    if job.cancel.load(Relaxed) { return None; }
    let mut by_size: HashMap<(u32, u32, u64), HashMap<u64, PathBuf>> = HashMap::new();
    for (key, ino, p) in stats { by_size.entry(key).or_default().entry(ino).or_insert(p); }
    let candidates: Vec<(u64, Vec<PathBuf>)> = by_size.into_iter().filter(|(_, m)| m.len() > 1)
        .map(|((_, _, size), m)| (size, m.into_values().collect())).collect();

    let mut groups: Vec<Group> = candidates.into_par_iter().flat_map_iter(|(size, paths)| {
        // 2. Files with the same block layout are already one copy on disk.
        let mut layouts: HashMap<Vec<(u64, u64, u64)>, Vec<PathBuf>> = HashMap::new();
        for (n, p) in paths.into_iter().enumerate() { layouts.entry(layout(&p).unwrap_or_else(|| vec![(u64::MAX, n as u64, 0)])).or_default().push(p); }
        // Sets of copies that may be identical: one set to start, split by content below. Same-size files can
        // hold several sets (the parts of two copies of a split archive).
        let mut sets: Vec<Vec<Vec<PathBuf>>> = vec![layouts.into_values().collect()];
        // 3 and 4. Compare contents of one path per copy: head + tail first, then everything.
        for full in [false, true] {
            let mut split: HashMap<(usize, u64), Vec<Vec<PathBuf>>> = HashMap::new();
            for (k, set) in sets.into_iter().enumerate().filter(|(_, s)| s.len() > 1) {
                for c in set {
                    if job.cancel.load(Relaxed) { return vec![]; }
                    // Keyed by set too: what the head + tail pass told apart stays apart.
                    if let Some(h) = hash(&c[0], size, full, job) { split.entry((k, h)).or_default().push(c); }
                }
            }
            sets = split.into_values().collect();
        }
        sets.into_iter().filter(|s| s.len() > 1).map(|copies| Group { size, copies }).collect()
    }).collect();
    if job.cancel.load(Relaxed) { return None; }
    groups.sort_by_key(|g| std::cmp::Reverse(g.wasted()));
    Some(groups)
}

/// Physical block layout, or None if it can't be compared (not mapped, inline, delayed allocation…).
// shortcut: for compressed data btrfs gives where the whole compressed piece starts, not which part of it is
// used, so files made only of different parts of the same pieces would look alike. No tool makes those by itself.
fn layout(p: &Path) -> Option<Vec<(u64, u64, u64)>> {
    let fd = rustix::fs::open(p, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty()).ok()?;
    // Where blocks can't be shared, the map isn't worth comparing, and SMB shares report made-up addresses that make every same-size file look like one copy.
    if !shares_blocks(&fd) { return None; }
    let m = extent_map(fd.as_raw_fd()).ok()?;
    const UNCOMPARABLE: u32 = 0x2 | 0x4 | 0x200; // UNKNOWN, DELALLOC, DATA_INLINE
    (!m.is_empty() && m.iter().all(|e| e.flags & UNCOMPARABLE == 0)).then(|| m.iter().map(|e| (e.logical, e.physical, e.length)).collect())
}

fn hash(p: &Path, size: u64, full: bool, job: &Job) -> Option<u64> {
    let mut f = std::fs::File::open(p).ok()?;
    let mut h = std::hash::DefaultHasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut feed = |f: &mut std::fs::File, mut left: u64| -> Option<()> {
        while left > 0 {
            if job.cancel.load(Relaxed) { return None; }
            let n = f.read(&mut buf[..left.min(1 << 20) as usize]).ok()?;
            if n == 0 { break; }
            h.write(&buf[..n]);
            job.hashed.fetch_add(n as u64, Relaxed);
            left -= n as u64;
        }
        Some(())
    };
    if full || size <= 128 << 10 {
        feed(&mut f, size)?;
    } else {
        feed(&mut f, 64 << 10)?;
        std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(size - (64 << 10))).ok()?;
        feed(&mut f, 64 << 10)?;
    }
    Some(h.finish())
}

#[repr(C)]
struct DedupeInfo { dest_fd: i64, dest_offset: u64, bytes_deduped: u64, status: i32, reserved: u32 }
#[repr(C)]
struct DedupeRange { src_offset: u64, src_length: u64, dest_count: u16, reserved1: u16, reserved2: u32, info: [DedupeInfo; 1] }
const FIDEDUPERANGE: u64 = 0xC018_9436; // _IOWR(0x94, 54, struct file_dedupe_range)
const CHUNK: u64 = 16 << 20; // btrfs dedupes at most 16 MiB per request

/// The most space a merge can have freed, and what stopped it, if anything did.
pub type Merged = (u64, Option<std::io::Error>);

/// Make every copy share the blocks of the copy with the most paths (fewest files to change).
/// Stops at the first error; what was merged by then stays merged.
pub fn merge(g: &Group) -> Merged {
    let mut total = 0;
    let r = merge_into(g, &mut total);
    (total, r.err())
}

fn merge_into(g: &Group, total: &mut u64) -> std::io::Result<()> {
    // Merging changes no bytes, but it ties a backup's storage to files outside it: leave groups with a backup alone.
    for p in g.copies.iter().flatten() { crate::backups::check(p).map_err(std::io::Error::other)?; }
    let keep = (0..g.copies.len()).max_by_key(|&k| g.copies[k].len()).unwrap_or(0);
    let src = std::fs::File::open(&g.copies[keep][0])?;
    let can_merge = shares_blocks(&src);
    let refused = || std::io::Error::other(if can_merge { "the filesystem refused (one of them may have copy-on-write turned off)" } else { "this filesystem can't merge files (needs btrfs, XFS or bcachefs)" });
    for (_, copy) in g.copies.iter().enumerate().filter(|&(k, _)| k != keep) {
        for p in copy {
            // Read-only is enough when you own the file (kernel 4.19+); contents are never written.
            let dst = std::fs::File::open(p)?;
            let len = dst.metadata()?.len();
            if len != g.size || src.metadata()?.len() != g.size {
                return Err(std::io::Error::other(format!("{} changed since it was checked", p.display())));
            }
            let mut off = 0;
            while off < g.size {
                let mut r = DedupeRange { src_offset: off, src_length: CHUNK.min(g.size - off), dest_count: 1, reserved1: 0, reserved2: 0,
                    info: [DedupeInfo { dest_fd: dst.as_raw_fd() as i64, dest_offset: off, bytes_deduped: 0, status: 0, reserved: 0 }] };
                // SAFETY: the struct matches struct file_dedupe_range with one info entry, and outlives the call.
                if unsafe { libc::ioctl(src.as_raw_fd(), FIDEDUPERANGE as _, &mut r) } < 0 {
                    let e = std::io::Error::last_os_error();
                    return Err(if e.raw_os_error() == Some(libc::EOPNOTSUPP) || e.raw_os_error() == Some(libc::ENOTTY) {
                        refused()
                    } else { e });
                }
                match r.info[0].status {
                    0 => {}
                    1 => return Err(std::io::Error::other(format!("{} is no longer identical", p.display()))),
                    e if -e == libc::EOPNOTSUPP || -e == libc::EINVAL => return Err(refused()),
                    e => return Err(std::io::Error::from_raw_os_error(-e)),
                }
                if r.info[0].bytes_deduped == 0 { return Err(std::io::Error::other("the kernel merged nothing")); }
                off += r.info[0].bytes_deduped;
            }
        }
        *total += g.size; // this copy's blocks are no longer used
    }
    Ok(())
}

/// Only btrfs, XFS and bcachefs can share blocks between files.
fn shares_blocks(fd: impl std::os::fd::AsFd) -> bool {
    rustix::fs::fstatfs(fd).is_ok_and(|s| matches!(s.f_type, 0x9123_683E | 0x5846_5342 | 0xCA45_1A4E))
}

#[test]
fn finds_true_copies_and_merges_them() {
    let t = crate::test_dir("dupes-test");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(&t).unwrap();
    let data: Vec<u8> = (0..3u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
    let mut differs = data.clone();
    differs[3 << 19] ^= 1; // same size, same head and tail: only the full hash can tell
    for (name, d) in [("a", &data), ("b", &data), ("c", &differs)] {
        std::fs::write(t.join(name), d).unwrap();
        std::fs::File::open(t.join(name)).unwrap().sync_all().unwrap();
    }
    std::fs::hard_link(t.join("b"), t.join("b-link")).unwrap(); // the same file: never a copy
    let cow = std::process::Command::new("cp").arg("--reflink=always").arg(t.join("a")).arg(t.join("a-clone")).status().unwrap().success();

    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    let g = find(&tree, 0, &Job::default()).unwrap();
    assert_eq!(g.len(), 1, "{g:?}");
    assert_eq!(g[0].copies.len(), 2, "a (+ its clone) and b are two copies; c differs; b-link is b: {g:?}");
    assert_eq!(g[0].wasted(), 3 << 20);
    if cow {
        assert!(g[0].copies.iter().any(|c| c.len() == 2), "a and its reflink clone already share blocks: {g:?}");
        assert!(matches!(merge(&g[0]), (n, None) if n == 3 << 20));
        assert_eq!(std::fs::read(t.join("b")).unwrap(), data, "contents untouched");
        let again = find(&tree, 0, &Job::default()).unwrap();
        assert!(again.is_empty(), "after merging, nothing is wasted: {again:?}");
    } else {
        // No copy-on-write (ext4, F2FS, FAT...): merging must say so and change nothing.
        let e = merge(&g[0]).1.unwrap().to_string();
        assert!(e.contains("can't merge"), "{e}");
        for (n, d) in [("a", &data), ("b", &data), ("c", &differs)] { assert_eq!(&std::fs::read(t.join(n)).unwrap(), d); }
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn every_set_of_copies_counts() {
    let t = crate::test_dir("dupes-sets");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(&t).unwrap();
    // Three pairs, all the same size. A and B differ only in the middle (the full pass splits them),
    // C already at the start (the head + tail pass does).
    let a: Vec<u8> = (0..2u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
    let (mut b, mut c) = (a.clone(), a.clone());
    b[1 << 20] ^= 1;
    c[0] ^= 1;
    for (n, d) in [("a1", &a), ("a2", &a), ("b1", &b), ("b2", &b), ("c1", &c), ("c2", &c)] { std::fs::write(t.join(n), d).unwrap(); }
    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    let mut g: Vec<Vec<String>> = find(&tree, 0, &Job::default()).unwrap().into_iter()
        .map(|g| { let mut v: Vec<String> = g.copies.iter().map(|c| c[0].file_name().unwrap().to_string_lossy().into_owned()).collect(); v.sort(); v }).collect();
    g.sort();
    assert_eq!(g, [["a1", "a2"], ["b1", "b2"], ["c1", "c2"]]);
    std::fs::remove_dir_all(&t).unwrap();
}
