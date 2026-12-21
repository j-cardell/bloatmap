//! "Frees if deleted": how much of a folder's size deleting it would actually give back.
//! Data shared with a snapshot or a reflink copy stays on disk (the kernel flags those extents SHARED via
//! FIEMAP, no root needed), and a file with hardlinks outside the folder isn't removed at all.
use crate::tree::{FileId, Tree, DIR, SKIPPED};
use rayon::prelude::*;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, StatxFlags, CWD};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Frees {
    pub frees: u64,     // certainly freed
    pub shared: u64,    // shared with snapshots or copies: freed only if nothing else uses it
    pub linked: u64,    // files with hardlinks outside the folder: not freed
    pub compressed: bool, // some of it is stored compressed, so the drive gives back less than these sizes
    pub unchecked: u64, // couldn't open or map (no permission, or the filesystem can't say)
}

#[derive(Default)]
pub struct Job { pub cancel: AtomicBool, pub files: AtomicU64 }

/// Check every file under node `root`. None if cancelled.
pub fn compute(t: &Tree, root: usize, job: &Job) -> Option<Frees> {
    let mut files = vec![];
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &t.nodes[i];
        if n.flags & SKIPPED != 0 { continue; }
        if n.flags & DIR != 0 { stack.extend(t.children(i)); } else { files.push(i); }
    }
    // Per file: (bytes, frees, shared, unchecked, hardlink key + link count)
    let compressed = AtomicBool::new(false);
    let per: Vec<_> = files.par_iter().map(|&i| {
        if job.cancel.load(Relaxed) { return None; }
        job.files.fetch_add(1, Relaxed);
        Some(check(&t.path(i), &compressed))
    }).collect::<Option<_>>()?;

    let mut out = Frees { compressed: compressed.into_inner(), ..Default::default() };
    let mut links: HashMap<FileId, (u32, u32, u64, u64, u64)> = HashMap::new(); // seen here, nlink, bytes, frees, shared
    for (bytes, frees, shared, unchecked, link) in per {
        if unchecked { out.unchecked += bytes; continue; }
        match link {
            Some((key, nlink)) => { let e = links.entry(key).or_insert((0, nlink, bytes, frees, shared)); e.0 += 1; }
            None => { out.frees += frees; out.shared += shared; }
        }
    }
    for (seen, nlink, bytes, frees, shared) in links.into_values() {
        if seen >= nlink { out.frees += frees; out.shared += shared; } else { out.linked += bytes; }
    }
    Some(out)
}

/// One file: (bytes on disk, freed, shared, unchecked, hardlink identity). Sets `compressed` if it is.
fn check(path: &std::path::Path, compressed: &AtomicBool) -> (u64, u64, u64, bool, Option<(FileId, u32)>) {
    let Ok(st) = rustix::fs::statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE | StatxFlags::NLINK | StatxFlags::INO | StatxFlags::BLOCKS) else {
        return (0, 0, 0, true, None);
    };
    let bytes = st.stx_blocks * 512;
    let link = (st.stx_nlink > 1).then_some(((st.stx_dev_major, st.stx_dev_minor, st.stx_ino), st.stx_nlink));
    if FileType::from_raw_mode(st.stx_mode as u32) != FileType::RegularFile || bytes == 0 { return (bytes, bytes, 0, false, link); }
    let Ok(fd) = rustix::fs::open(path, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty()) else {
        return (bytes, 0, 0, true, link);
    };
    match extents(fd.as_raw_fd()) {
        Ok((total, shared, packed)) if total > 0 => {
            if packed { compressed.store(true, Relaxed); }
            let s = (bytes as u128 * shared.min(total) as u128 / total as u128) as u64; // scale to the size the map shows
            (bytes, bytes - s, s, false, link)
        }
        Ok(_) => (bytes, bytes, 0, false, link), // data inline in metadata: never shared
        // tmpfs and ramfs keep data in memory and can't share it, they just can't say so.
        Err(_) if rustix::fs::fstatfs(&fd).is_ok_and(|s| matches!(s.f_type, 0x0102_1994 | 0x8584_58f6)) => (bytes, bytes, 0, false, link),
        Err(_) => (bytes, 0, 0, true, link),
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Extent { pub logical: u64, pub physical: u64, pub length: u64, reserved64: [u64; 2], pub flags: u32, reserved: [u32; 3] }
#[repr(C)]
struct Fiemap { start: u64, length: u64, flags: u32, mapped: u32, count: u32, reserved: u32, extents: [Extent; 64] }
const FS_IOC_FIEMAP: u64 = 0xC020_660B; // _IOWR('f', 11, struct fiemap)
const EXTENT_LAST: u32 = 0x1;
const EXTENT_SHARED: u32 = 0x2000;
/// Compressed. (Encrypted files on ext4 are ENCODED too, 0x8, but say so with 0x80 and are stored full size.)
fn is_compressed(flags: u32) -> bool { flags & (0x8 | 0x80) == 0x8 }

/// (mapped bytes, of which shared, any compressed) for an open file.
fn extents(fd: i32) -> std::io::Result<(u64, u64, bool)> {
    let m = extent_map(fd)?;
    Ok((m.iter().map(|e| e.length).sum(), m.iter().filter(|e| e.flags & EXTENT_SHARED != 0).map(|e| e.length).sum(), m.iter().any(|e| is_compressed(e.flags))))
}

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
        for e in &m.extents[..m.mapped as usize] {
            out.push(*e);
            if e.flags & EXTENT_LAST != 0 { return Ok(out); }
            start = e.logical + e.length;
        }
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
