//! Duplicate finder and merge (dedupe). Finding narrows cheaply before reading: same size, then skip copies
//! that already share their disk blocks (FIEMAP), then the first and last 64 KB, then the full contents.
//! Merging asks the kernel (FIDEDUPERANGE) to point copies at the same blocks; the kernel compares the
//! bytes itself and refuses if they differ, so file contents never change.
use crate::frees::{extent_map, is_compressed, open_file, EXTENT_SHARED};
use crate::tree::{FileId, Tree, DIR, LINKED, SKIPPED};
use rayon::prelude::*;
use rustix::fs::{AtFlags, FileType, StatxFlags, CWD};
use std::collections::HashMap;
use std::hash::Hasher;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub const MIN_SIZE: u64 = 1 << 20;

/// Identical files of `size` bytes. `freed`: the most space merging them has given back so far.
#[derive(Debug, Clone)]
pub struct Group { pub size: u64, pub copies: Vec<Stored>, pub freed: u64 }

/// One copy on disk, and every path that already shares its blocks.
#[derive(Debug, Clone)]
pub struct Stored { pub paths: Vec<PathBuf>, pub on_disk: u64, pub shared: u64 } // shared: also held by a snapshot or another copy

impl Group {
    /// Copies in the order to keep them. Blocks a snapshot holds stay on the drive anyway, so those come first;
    /// then the one with the most paths, to change the fewest files.
    fn ranked(&self) -> Vec<usize> {
        let mut r: Vec<usize> = (0..self.copies.len()).collect();
        r.sort_by_key(|&k| std::cmp::Reverse((self.copies[k].shared, self.copies[k].paths.len())));
        r
    }

    /// The most merging can still give back (less if a snapshot also holds it, or it's compressed).
    pub fn wasted(&self) -> u64 { self.ranked().iter().skip(1).map(|&k| self.copies[k].on_disk).sum() }
}

#[derive(Default)]
pub struct Job { pub cancel: AtomicBool, pub files: AtomicU64, pub hashed: AtomicU64, pub unread: AtomicU64 }

/// On a few threads of its own: each reads one set of files to the end, and a check of what deleting frees shouldn't wait for that.
pub fn find(t: &Tree, root: usize, job: &Job) -> Option<Vec<Group>> {
    rayon::ThreadPoolBuilder::new().num_threads(4).build().expect("threads").install(|| find_here(t, root, job))
}

fn find_here(t: &Tree, root: usize, job: &Job) -> Option<Vec<Group>> {
    let mut files = vec![];
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &t.nodes[i];
        if n.flags & SKIPPED != 0 { continue; }
        if n.flags & DIR != 0 { stack.extend(t.children(i)); } else if n.size >= MIN_SIZE || n.flags & LINKED != 0 { files.push(i); } // the size of a hardlinked file may be at a name that isn't in view
    }
    // 1. Exact length and identity; hardlinks are one file, not copies.
    let stats: Vec<_> = files.par_iter().filter_map(|&i| {
        if job.cancel.load(Relaxed) { return None; }
        job.files.fetch_add(1, Relaxed);
        let p = t.path(i);
        let Ok(st) = rustix::fs::statx(CWD, &p, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE | StatxFlags::SIZE | StatxFlags::INO | StatxFlags::BLOCKS) else {
            job.unread.fetch_add(1, Relaxed);
            return None;
        };
        (FileType::from_raw_mode(st.stx_mode as u32) == FileType::RegularFile && st.stx_blocks * 512 >= MIN_SIZE
            && st.stx_size >= MIN_SIZE) // a file can have space reserved and nothing in it
            .then_some((st.stx_size, (st.stx_dev_major, st.stx_dev_minor, st.stx_ino), p, st.stx_blocks * 512))
    }).collect();
    if job.cancel.load(Relaxed) { return None; }
    // Not by drive: a scan stays on one, but each btrfs subvolume has a device number of its own.
    let mut by_size: HashMap<u64, HashMap<FileId, (PathBuf, u64)>> = HashMap::new();
    for (size, id, p, on_disk) in stats { by_size.entry(size).or_default().entry(id).or_insert((p, on_disk)); }
    let candidates: Vec<(u64, Vec<(PathBuf, u64)>)> = by_size.into_iter().filter(|(_, m)| m.len() > 1)
        .map(|(size, m)| (size, m.into_values().collect())).collect();

    let mut groups: Vec<Group> = candidates.into_par_iter().flat_map_iter(|(size, paths)| {
        // 2. Files with the same block layout are already one copy on disk.
        let mut layouts: HashMap<Blocks, Stored> = HashMap::new();
        for (n, (p, on_disk)) in paths.into_iter().enumerate() {
            let Ok(f) = open_file(&p) else { job.unread.fetch_add(1, Relaxed); continue };
            let (blocks, shared) = layout(&f).unwrap_or_else(|| (vec![(u64::MAX, n as u64, 0)], 0));
            layouts.entry(blocks).or_insert(Stored { paths: vec![], on_disk, shared }).paths.push(p);
        }
        // Sets of copies that may be identical: one set to start, split by content below. Same-size files can
        // hold several sets (the parts of two copies of a split archive).
        let mut sets: Vec<Vec<Stored>> = vec![layouts.into_values().collect()];
        // 3 and 4. Compare contents of one path per copy: head + tail first, then everything.
        for full in [false, true] {
            let mut split: HashMap<(usize, u64), Vec<Stored>> = HashMap::new();
            for (k, set) in sets.into_iter().enumerate().filter(|(_, s)| s.len() > 1) {
                for c in set {
                    if job.cancel.load(Relaxed) { return vec![]; }
                    // Keyed by set too: what the head + tail pass told apart stays apart.
                    match open_file(&c.paths[0]).ok().and_then(|f| hash(f, size, full, job)) {
                        Some(h) => split.entry((k, h)).or_default().push(c),
                        None => { job.unread.fetch_add(1, Relaxed); }
                    }
                }
            }
            sets = split.into_values().collect();
        }
        sets.into_iter().filter(|s| s.len() > 1).map(|copies| Group { size, copies, freed: 0 }).collect()
    }).collect();
    if job.cancel.load(Relaxed) { return None; }
    groups.sort_by_key(|g| std::cmp::Reverse(g.wasted()));
    Some(groups)
}

type Blocks = Vec<(u64, u64, u64)>; // where in the file, where on the drive, length

/// Physical block layout and how much of it is shared, or None if it can't be compared (not mapped, inline, delayed allocation…).
// shortcut: for compressed data btrfs gives where the whole compressed piece starts, not which part of it is
// used, so files made only of different parts of the same pieces would look alike. No tool makes those by itself.
fn layout(fd: &std::fs::File) -> Option<(Blocks, u64)> {
    // Where blocks can't be shared, the map isn't worth comparing, and SMB shares report made-up addresses that make every same-size file look like one copy.
    if !shares_blocks(fd) { return None; }
    let m = extent_map(fd.as_raw_fd()).ok()?;
    const UNCOMPARABLE: u32 = 0x2 | 0x4 | 0x200; // UNKNOWN, DELALLOC, DATA_INLINE
    (!m.is_empty() && m.iter().all(|e| e.flags & UNCOMPARABLE == 0)).then(|| {
        let mut blocks = Blocks::new();
        for e in &m {
            match blocks.last_mut() {
                // Merging cuts a piece in two where one request ends. Both parts of a compressed one have the address of the whole.
                Some(l) if e.logical == l.0 + l.2 && e.physical == if is_compressed(e.flags) { l.1 } else { l.1 + l.2 } => l.2 += e.length,
                _ => blocks.push((e.logical, e.physical, e.length)),
            }
        }
        (blocks, m.iter().filter(|e| e.flags & EXTENT_SHARED != 0).map(|e| e.length).sum())
    })
}

fn hash(mut f: std::fs::File, size: u64, full: bool, job: &Job) -> Option<u64> {
    let mut h = std::hash::DefaultHasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut feed = |f: &mut std::fs::File, mut left: u64| -> Option<()> {
        while left > 0 {
            if job.cancel.load(Relaxed) { return None; }
            let n = f.read(&mut buf[..left.min(1 << 20) as usize]).ok()?;
            if n == 0 { return None; } // shorter than it was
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

/// Make every copy share the blocks of one of them. Goes on past files it can't merge and returns the first
/// problem; what is merged moves to the copy that's kept, so doing it again only does the rest.
pub fn merge(g: &mut Group, cancel: &AtomicBool) -> Option<String> {
    // Merging changes no bytes, but it ties a backup's storage to files outside it: leave groups with a backup alone.
    for p in g.copies.iter().flat_map(|c| &c.paths) { if let Err(e) = crate::backups::check(p) { return Some(e.to_string()); } }
    let size = g.size;
    let open = |p: &PathBuf| {
        let f = open_file(p).map_err(|e| e.to_string())?;
        if f.metadata().is_ok_and(|m| m.len() == size) { Ok(f) } else { Err("changed since it was checked".to_string()) }
    };
    // A file that changed since the search can't be the one to keep: then the next one is tried.
    let mut first = None;
    for keep in g.ranked() {
        let mut problem = None;
        let Some(src) = g.copies[keep].paths.iter().find_map(|p| open(p).map_err(|e| { problem.get_or_insert_with(|| format!("{}: {e}", p.display())); }).ok()) else {
            first = first.or(problem);
            continue;
        };
        let (freed, kept) = (g.freed, g.copies[keep].paths.len());
        for k in 0..g.copies.len() { if k != keep { merge_one(g, keep, k, &src, &open, &mut problem, cancel); } }
        first = first.or(problem);
        if g.copies[keep].paths.len() > kept || g.freed > freed || cancel.load(Relaxed) { break; }
    }
    g.copies.retain(|c| !c.paths.is_empty());
    first
}

/// Make copy `k` share the blocks of `keep`, which is open as `src`.
fn merge_one(g: &mut Group, keep: usize, k: usize, src: &std::fs::File, open: &dyn Fn(&PathBuf) -> Result<std::fs::File, String>, problem: &mut Option<String>, cancel: &AtomicBool) {
    let mut left = vec![];
    for p in std::mem::take(&mut g.copies[k].paths) {
        let mut done = 0;
        let r = if cancel.load(Relaxed) { Err("stopped".into()) } else { open(&p).and_then(|dst| share(src, &dst, g.size, &mut done, cancel)) };
        match r {
            Ok(()) => g.copies[keep].paths.push(p),
            Err(e) => { problem.get_or_insert_with(|| format!("{}: {e}", p.display())); left.push((p, done)); }
        }
    }
    // Its blocks come back once nothing uses them: with one path left, those are the ones that path let go of.
    let on_disk = g.copies[k].on_disk;
    let back = match &left[..] { [] => on_disk, [(_, done)] => (on_disk as u128 * *done as u128 / g.size as u128) as u64, _ => 0 };
    g.freed += back;
    g.copies[k].on_disk -= back;
    g.copies[k].paths = left.into_iter().map(|(p, _)| p).collect();
}

/// `dst` uses `src`'s blocks from here on. `done`: how many bytes do already.
fn share(src: &std::fs::File, dst: &std::fs::File, size: u64, done: &mut u64, cancel: &AtomicBool) -> Result<(), String> {
    let refused = || if shares_blocks(src) { "the filesystem refused (one of them may have copy-on-write turned off)" } else { "this filesystem can't merge files (needs btrfs, XFS or bcachefs)" }.to_string();
    while *done < size {
        if cancel.load(Relaxed) { return Err("stopped".into()); }
        // Read-only is enough when you own the file (kernel 4.19+); contents are never written.
        let mut r = DedupeRange { src_offset: *done, src_length: CHUNK.min(size - *done), dest_count: 1, reserved1: 0, reserved2: 0,
            info: [DedupeInfo { dest_fd: dst.as_raw_fd() as i64, dest_offset: *done, bytes_deduped: 0, status: 0, reserved: 0 }] };
        // SAFETY: the struct matches struct file_dedupe_range with one info entry, and outlives the call.
        if unsafe { libc::ioctl(src.as_raw_fd(), FIDEDUPERANGE as _, &mut r) } < 0 {
            let e = std::io::Error::last_os_error();
            return Err(if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOTTY)) { refused() } else { e.to_string() });
        }
        match r.info[0].status {
            0 => {}
            1 => return Err("no longer identical".into()),
            e if -e == libc::EOPNOTSUPP || -e == libc::EINVAL => return Err(refused()),
            e => return Err(std::io::Error::from_raw_os_error(-e).to_string()),
        }
        if r.info[0].bytes_deduped == 0 { return Err("the kernel merged nothing".into()); }
        *done += r.info[0].bytes_deduped;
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
    let mut g = find(&tree, 0, &Job::default()).unwrap();
    assert_eq!(g.len(), 1, "{g:?}");
    assert_eq!(g[0].copies.len(), 2, "a (+ its clone) and b are two copies; c differs; b-link is b: {g:?}");
    assert!((3 << 20..4 << 20).contains(&g[0].wasted()));
    if cow {
        assert!(g[0].copies.iter().any(|c| c.paths.len() == 2), "a and its reflink clone already share blocks: {g:?}");
        assert_eq!(merge(&mut g[0], &AtomicBool::new(false)), None);
        assert!(g[0].freed >= 3 << 20 && g[0].wasted() == 0 && g[0].copies.len() == 1, "{g:?}");
        assert_eq!(std::fs::read(t.join("b")).unwrap(), data, "contents untouched");
        let again = find(&tree, 0, &Job::default()).unwrap();
        assert!(again.is_empty(), "after merging, nothing is wasted: {again:?}");
    } else {
        // No copy-on-write (ext4, F2FS, FAT...): merging must say so and change nothing.
        let e = merge(&mut g[0], &AtomicBool::new(false)).unwrap();
        assert!(e.contains("can't merge") && g[0].freed == 0 && g[0].copies.len() == 2, "{e}");
        for (n, d) in [("a", &data), ("b", &data), ("c", &differs)] { assert_eq!(&std::fs::read(t.join(n)).unwrap(), d); }
    }
    std::fs::remove_dir_all(&t).unwrap();
}

/// An empty folder on a copy-on-write drive, or None. `vol`: as a btrfs subvolume.
#[cfg(test)]
fn cow_dir(name: &str, vol: bool) -> Option<PathBuf> {
    let t = crate::test_dir(name);
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.parent().unwrap()).unwrap();
    if vol { std::process::Command::new("btrfs").args(["-q", "subvolume", "create"]).arg(&t).stderr(std::process::Stdio::null()).status().ok()?.success().then_some(())?; }
    std::fs::create_dir_all(&t).unwrap();
    let cow = shares_blocks(std::fs::File::open(&t).unwrap());
    if !cow { std::fs::remove_dir_all(&t).unwrap(); }
    cow.then_some(t)
}

#[cfg(test)]
fn put(p: PathBuf, d: &[u8]) { std::fs::write(&p, d).unwrap(); std::fs::File::open(p).unwrap().sync_all().unwrap(); }

#[cfg(test)]
fn noise(n: u32, k: u32) -> Vec<u8> { (0..n).map(|i| (i.wrapping_add(k).wrapping_mul(2654435761) >> 11) as u8).collect() }

#[cfg(test)]
fn found(t: &std::path::Path) -> Vec<Group> { find(&crate::scan::scan(t, &Default::default()).unwrap(), 0, &Job::default()).unwrap() }

#[test]
fn keeps_the_copy_a_snapshot_holds() {
    for snapped in ["a", "b"] { // whichever comes first
        let Some(t) = cow_dir("dupes-snap", true) else { return };
        let snap = crate::test_dir("dupes-snap-old");
        let _ = std::fs::remove_dir_all(&snap);
        put(t.join(snapped), &noise(3 << 20, 0));
        assert!(std::process::Command::new("btrfs").args(["-q", "subvolume", "snapshot"]).args([&t, &snap]).status().unwrap().success());
        put(t.join(if snapped == "a" { "b" } else { "a" }), &noise(3 << 20, 0));
        let mut g = found(&t);
        assert_eq!(merge(&mut g[0], &AtomicBool::new(false)), None);
        assert_eq!(g[0].copies[0].paths[0], t.join(snapped), "the other one's blocks are the ones to let go of");
        for d in [&t, &snap] { std::fs::remove_dir_all(d).unwrap(); }
    }
}

#[test]
fn merged_compressed_files_are_one_copy() {
    let Some(t) = cow_dir("dupes-zstd", false) else { return };
    let _ = std::process::Command::new("btrfs").args(["property", "set"]).arg(&t).args(["compression", "zstd"]).stderr(std::process::Stdio::null()).status();
    // Written a little at a time, so that a compressed piece lies across the end of a merge request.
    for n in ["a", "b"] {
        let mut f = std::fs::File::create(t.join(n)).unwrap();
        for i in 0..200 { std::io::Write::write_all(&mut f, format!("{i:03} text that compresses. ").repeat(4000).as_bytes()).unwrap(); f.sync_all().unwrap(); }
    }
    let mut g = found(&t);
    assert!(g[0].size > CHUNK);
    assert_eq!(merge(&mut g[0], &AtomicBool::new(false)), None);
    assert!(found(&t).is_empty(), "already merged");
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn finds_and_merges_across_subvolumes() {
    let Some(t) = cow_dir("dupes-vol", false) else { return };
    put(t.join("a"), &noise(3 << 20, 0));
    let vol = t.join("vol");
    if std::process::Command::new("btrfs").args(["-q", "subvolume", "create"]).arg(&vol).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success()) {
        put(vol.join("b"), &noise(3 << 20, 0));
        let mut g = found(&t);
        assert_eq!(g.len(), 1);
        assert_eq!(merge(&mut g[0], &AtomicBool::new(false)), None);
        assert!(found(&t).is_empty());
    }
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn one_bad_copy_does_not_stop_the_rest() {
    let Some(t) = cow_dir("dupes-bad", false) else { return };
    let data = noise(3 << 20, 0);
    for n in ["a", "b", "c", "d"] { put(t.join(n), &data); }
    let mut g = found(&t).remove(0);
    // Stopped before it began: everything is still there to do.
    assert!(merge(&mut g, &AtomicBool::new(true)).is_some() && g.copies.len() == 4 && g.freed == 0);
    let (first, bad) = (g.copies[0].paths[0].clone(), g.copies[1].paths[0].clone());
    std::fs::remove_file(&first).unwrap();
    let mut changed = data.clone();
    changed[2 << 20] ^= 1;
    std::fs::write(&bad, &changed).unwrap();
    let e = merge(&mut g, &AtomicBool::new(false)).unwrap();
    assert!(e.contains(first.to_str().unwrap()) || e.contains(bad.to_str().unwrap()), "{e}");
    assert!(g.copies.len() == 3 && (3 << 20..4 << 20).contains(&g.freed), "the two good ones share now: {g:?}");
    // Back as it was: trying again does the rest, and counts only that.
    put(bad.clone(), &data);
    std::fs::remove_file(&bad).unwrap();
    put(bad, &data);
    put(first, &data);
    assert_eq!(merge(&mut g, &AtomicBool::new(false)), None);
    assert!(g.copies.len() == 1 && (9 << 20..10 << 20).contains(&g.freed), "{g:?}");
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn counts_what_is_on_disk_and_what_it_could_not_read() {
    let t = crate::test_dir("dupes-sparse");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("view")).unwrap();
    // 8 MB files with 2 MB in them (written in full on drives that can't leave holes).
    for n in ["view/a", "view/b"] {
        std::fs::write(t.join(n), noise(2 << 20, 0)).unwrap();
        std::fs::File::options().write(true).open(t.join(n)).unwrap().set_len(8 << 20).unwrap();
        std::fs::File::open(t.join(n)).unwrap().sync_all().unwrap();
    }
    use std::os::unix::fs::MetadataExt;
    let on_disk = std::fs::metadata(t.join("view/b")).unwrap().blocks() * 512;
    let g = found(&t);
    assert!(g.len() == 1 && g[0].wasted().abs_diff(on_disk) < 1 << 20, "{on_disk} on disk: {g:?}");
    // Its other name, outside the view, is the one that carries the size.
    let _ = std::fs::remove_file(t.join("view/b"));
    if std::fs::hard_link(t.join("view/a"), t.join("big")).is_ok() {
        std::fs::write(t.join("view/c"), std::fs::read(t.join("big")).unwrap()).unwrap();
        let mut tree = crate::scan::scan(&t, &Default::default()).unwrap();
        for i in 0..tree.nodes.len() { if tree.name(i) == "a" { tree.nodes[i].size = 0; } }
        let v = tree.find(&t.join("view")).unwrap();
        assert_eq!(find(&tree, v, &Job::default()).unwrap().len(), 1);
    }
    std::fs::set_permissions(t.join("view/a"), std::os::unix::fs::PermissionsExt::from_mode(0o0)).unwrap();
    if std::fs::File::open(t.join("view/a")).is_err() && t.join("view/c").exists() {
        let job = Job::default();
        assert!(find(&crate::scan::scan(&t, &Default::default()).unwrap(), 0, &job).unwrap().is_empty());
        assert_eq!(job.unread.into_inner(), 1);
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
        .map(|g| { let mut v: Vec<String> = g.copies.iter().map(|c| c.paths[0].file_name().unwrap().to_string_lossy().into_owned()).collect(); v.sort(); v }).collect();
    g.sort();
    assert_eq!(g, [["a1", "a2"], ["b1", "b2"], ["c1", "c2"]]);
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn reserved_space_is_not_a_copy() {
    let t = crate::test_dir("dupes-reserved");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(&t).unwrap();
    for n in ["a", "b"] { std::fs::write(t.join(n), "").unwrap(); }
    let ok = ["a", "b"].iter().all(|n| std::process::Command::new("fallocate").args(["-n", "-l", "2M"]).arg(t.join(n)).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success()));
    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    if ok { assert!(find(&tree, 0, &Job::default()).unwrap().is_empty(), "two empty files"); }
    std::fs::remove_dir_all(&t).unwrap();
}
