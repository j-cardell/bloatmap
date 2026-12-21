//! Parallel scanner: openat + getdents64 (into a reused buffer) + statx relative to the directory fd,
//! with folders fanned out over rayon's work-stealing pool.
use crate::tree::*;
use rayon::prelude::*;
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, RawDir, StatxFlags};
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::mem::MaybeUninit;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub cancel: AtomicBool,
}

struct Ctx<'a> {
    mnt: u64,
    euid: u32,
    progress: &'a Progress,
    hardlinks: Mutex<HashSet<(u32, u32, u64)>>,
}

struct Entry {
    name: u32,
    name_len: u32,
    size: u64,
    kind: u8,
    flags: u8,
    days: u16,
    dev: (u32, u32),
    sub: Option<Box<DirOut>>,
}

#[derive(Default)]
struct DirOut {
    names: Vec<u8>,
    entries: Vec<Entry>,
    size: u64,
    flags: u8, // FOREIGN if anything inside is foreign
    nodes: usize, // entries in this whole subtree
}

const MASK: StatxFlags = StatxFlags::TYPE.union(StatxFlags::UID).union(StatxFlags::INO).union(StatxFlags::NLINK)
    .union(StatxFlags::BLOCKS).union(StatxFlags::MNT_ID).union(StatxFlags::MTIME);

thread_local! {
    static BUF: RefCell<Vec<MaybeUninit<u8>>> = RefCell::new(vec![MaybeUninit::uninit(); 64 * 1024]);
}

fn open_dir(dirfd: impl AsFd, name: &[u8]) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat(dirfd, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
}

/// btrfs: a subvolume whose parent_uuid is set is a snapshot. Unprivileged since Linux 4.18.
/// If we can't tell, say "snapshot": skipping is safer than double counting or touching it.
pub(crate) fn is_snapshot(fd: &OwnedFd) -> bool {
    // struct btrfs_ioctl_get_subvol_info_args: 504 bytes, parent_uuid at offset 312.
    const SIZE: u64 = 504;
    const IOC: u64 = (2 << 30) | (SIZE << 16) | (0x94 << 8) | 60; // _IOR(0x94, 60, args)
    let mut args = [0u64; 63];
    use rustix::fd::AsRawFd;
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), IOC as _, args.as_mut_ptr()) };
    let bytes: &[u8] = bytemuck::cast_slice(&args);
    r != 0 || bytes[312..328].iter().any(|&b| b != 0)
}

fn scan_dir(fd: &OwnedFd, dev: (u32, u32), ctx: &Ctx) -> DirOut {
    let mut out = DirOut::default();
    let mut pending = vec![];
    let (mut files, mut bytes) = (0u64, 0u64);
    BUF.with_borrow_mut(|buf| {
        let mut dir = RawDir::new(fd, buf);
        while let Some(Ok(e)) = dir.next() {
            let name = e.file_name().to_bytes();
            if name == b"." || name == b".." { continue; }
            let Ok(st) = rustix::fs::statx(fd, e.file_name(), AtFlags::SYMLINK_NOFOLLOW, MASK) else { continue }; // vanished mid-scan
            let is_dir = FileType::from_raw_mode(st.stx_mode as _) == FileType::Directory;
            let mut flags = if st.stx_uid != ctx.euid { FOREIGN } else { 0 };
            let edev = (st.stx_dev_major, st.stx_dev_minor);
            let mut size = st.stx_blocks * 512;
            if is_dir {
                flags |= DIR;
                size = 0; // shortcut: a folder's own metadata blocks aren't counted (tiny; 0 on btrfs)
                if st.stx_mnt_id != ctx.mnt { flags |= OTHER_FS }
                // btrfs subvolume roots have inode 256 and their own st_dev (same mount, though).
                else if st.stx_ino == 256 && edev != dev { pending.push((out.entries.len(), true)); }
                else { pending.push((out.entries.len(), false)); }
            } else {
                if st.stx_nlink > 1 && !ctx.hardlinks.lock().unwrap().insert((edev.0, edev.1, st.stx_ino)) { size = 0; }
                files += 1;
                bytes += size;
            }
            out.entries.push(Entry {
                name: out.names.len() as u32, name_len: name.len() as u32, size,
                kind: if is_dir { KIND_DIR } else { kind_of(name) }, flags, days: if is_dir { 0 } else { crate::tree::days(st.stx_mtime.tv_sec) }, dev: edev, sub: None,
            });
            out.names.extend_from_slice(name);
        }
    });
    ctx.progress.files.fetch_add(files, Relaxed);
    ctx.progress.bytes.fetch_add(bytes, Relaxed);

    let results: Vec<_> = pending.into_par_iter().map(|(k, subvol)| {
        if ctx.progress.cancel.load(Relaxed) { return (k, Err(SKIPPED)); } // finishes fast; the app drops the result
        let e = &out.entries[k];
        let name = &out.names[e.name as usize..(e.name + e.name_len) as usize];
        match open_dir(fd, name) {
            Err(_) => (k, Err(UNREADABLE)),
            Ok(sub) if subvol && is_snapshot(&sub) => (k, Err(SNAPSHOT)),
            Ok(sub) => (k, Ok(scan_dir(&sub, e.dev, ctx))),
        }
    }).collect();
    for (k, r) in results {
        let e = &mut out.entries[k];
        match r {
            Ok(sub) => { e.size = sub.size; e.flags |= sub.flags; e.sub = Some(Box::new(sub)); }
            Err(f) => e.flags |= f,
        }
    }
    out.entries.sort_unstable_by(|a, b| b.size.cmp(&a.size)); // sort here, in parallel, not in flatten
    out.size = out.entries.iter().map(|e| e.size).sum();
    out.nodes = out.entries.len() + out.entries.iter().filter_map(|e| e.sub.as_ref()).map(|d| d.nodes).sum::<usize>();
    out.flags = if out.entries.iter().any(|e| e.flags & FOREIGN != 0) { FOREIGN } else { 0 };
    out
}

pub fn scan(root: &Path, progress: &Progress) -> std::io::Result<Tree> {
    let fd = rustix::fs::open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    let st = rustix::fs::statx(&fd, "", AtFlags::EMPTY_PATH, MASK)?;
    let euid = rustix::process::geteuid().as_raw();
    let ctx = Ctx { mnt: st.stx_mnt_id, euid, progress, hardlinks: Mutex::default() };
    let t0 = std::time::Instant::now();
    let out = scan_dir(&fd, (st.stx_dev_major, st.stx_dev_minor), &ctx);
    if std::env::var_os("BLOATMAP_TIMING").is_some() { eprintln!("walk {:.3}s, {} hardlinked", t0.elapsed().as_secs_f64(), ctx.hardlinks.lock().unwrap().len()); }
    let root_flags = DIR | out.flags | if st.stx_uid != euid { FOREIGN } else { 0 };
    Ok(flatten(root, out, root_flags))
}

/// One file or folder as a tree rooted at itself (for patching the tree after a move or copy).
pub fn scan_item(path: &Path) -> std::io::Result<Tree> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let md = std::fs::symlink_metadata(path)?;
    if md.is_dir() { return scan(path, &Progress::default()); }
    let name = path.file_name().map_or(&[][..], |n| n.as_bytes());
    let flags = if md.uid() != rustix::process::geteuid().as_raw() { FOREIGN } else { 0 };
    let node = Node { parent: 0, first: 0, count: 0, size: md.blocks() * 512, name: 0, name_len: 0, kind: crate::tree::kind_of(name), flags, days: crate::tree::days(md.mtime()) };
    Ok(Tree { root_path: path.to_path_buf(), nodes: vec![node], names: vec![] })
}

/// Nested per-folder results -> one arena, children contiguous and sorted largest first.
fn flatten(root: &Path, out: DirOut, root_flags: u8) -> Tree {
    let mut t = Tree { root_path: root.to_path_buf(), nodes: Vec::with_capacity(out.nodes + 1), names: Vec::new() };
    let mut done = Vec::new(); // free the per-folder buffers on another thread, not here
    t.nodes.push(Node { parent: 0, first: 0, count: 0, size: out.size, name: 0, name_len: 0, kind: KIND_DIR, flags: root_flags, days: 0 });
    let mut queue = VecDeque::from([(0usize, out)]);
    while let Some((idx, mut d)) = queue.pop_front() {
        t.nodes[idx].first = t.nodes.len() as u32;
        t.nodes[idx].count = d.entries.len() as u32;
        for e in d.entries.iter_mut() {
            let at = t.nodes.len();
            t.nodes.push(Node { parent: idx as u32, first: 0, count: 0, size: e.size, name: t.names.len() as u32,
                name_len: e.name_len, kind: e.kind, flags: e.flags, days: e.days });
            t.names.extend_from_slice(&d.names[e.name as usize..(e.name + e.name_len) as usize]);
            if let Some(sub) = e.sub.take() { queue.push_back((at, *sub)); }
        }
        done.push(d);
    }
    std::thread::spawn(move || drop(done));
    // A folder takes the color of its largest child (children come after parents, so walk backwards).
    for i in (0..t.nodes.len()).rev() {
        let n = &t.nodes[i];
        if n.count > 0 && n.flags & SKIPPED == 0 { t.nodes[i].kind = t.nodes[n.first as usize].kind; }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn scans_sizes_hardlinks_and_rescan_splice() {
        let dir = crate::test_dir("scan-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/big.bin"), vec![1u8; 1 << 20]).unwrap();
        fs::write(dir.join("a/b/small.txt"), vec![1u8; 10_000]).unwrap();
        fs::hard_link(dir.join("a/big.bin"), dir.join("link.bin")).unwrap();
        std::os::unix::fs::symlink("/usr", dir.join("sym")).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        fs::File::options().write(true).open(dir.join("a/b/small.txt")).unwrap().set_modified(old).unwrap();

        let t = scan(&dir, &Progress::default()).unwrap();
        let find = |p: &str| t.children(0).chain((1..t.nodes.len()).flat_map(|i| t.children(i))).find(|&i| t.path(i) == dir.join(p)).unwrap();
        assert_eq!(t.nodes[find("a/b/small.txt")].days, 17_361, "last modified day, 14 Jul 2017");
        assert_eq!(t.nodes[find("a/big.bin")].days, crate::tree::today());
        assert_eq!(scan_item(&dir.join("a/b/small.txt")).unwrap().nodes[0].days, 17_361);
        let total = t.nodes[0].size;
        assert!(total >= (1 << 20) && total < (1 << 20) + 200_000, "hardlink counted once, symlink not followed: {total}");
        let a = t.children(0).find(|&i| t.name(i) == "a").unwrap();
        assert_eq!(t.nodes[a].size, t.children(a).map(|k| t.nodes[k].size).sum::<u64>());
        assert_eq!(t.path(a), dir.join("a"));

        fs::write(dir.join("a/b/new.bin"), vec![1u8; 2 << 20]).unwrap();
        let b = t.children(a).find(|&i| t.name(i) == "b").unwrap();
        let mut t2 = t.clone();
        let sub = scan(&t2.path(b), &Progress::default()).unwrap();
        let nb = t2.splice(b, sub);
        assert_eq!(t2.name(nb), "b");
        assert_eq!(t2.path(nb), dir.join("a/b"));
        assert!(t2.nodes[0].size >= total + (2 << 20));
        let a2 = t2.nodes[nb].parent as usize;
        assert_eq!(t2.nodes[a2].size, t2.children(a2).map(|k| t2.nodes[k].size).sum::<u64>());
        assert_eq!(t2.children(a2).next(), Some(nb), "b is now the biggest child of a");
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// The filesystem `path` lives on, from /proc/self/mountinfo: (type, device, notable options).
pub fn fs_info(path: &Path) -> Option<(String, String, String)> {
    let mnt = rustix::fs::statx(rustix::fs::CWD, path, AtFlags::empty(), StatxFlags::MNT_ID).ok()?.stx_mnt_id;
    let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let line = info.lines().find(|l| l.split(' ').next() == Some(&mnt.to_string()))?;
    let (_, after) = line.split_once(" - ")?;
    let mut f = after.split(' ');
    let (fstype, source, opts) = (f.next()?, f.next()?, f.next().unwrap_or(""));
    let notable: Vec<&str> = opts.split(',').filter(|o| o.starts_with("compress") || *o == "ro" || o.starts_with("subvol=")).collect();
    Some((fstype.into(), source.into(), notable.join(", ")))
}

/// Filesystems that live on another machine: every file read is a network round trip.
pub fn is_network(fstype: &str) -> bool {
    matches!(fstype, "nfs" | "nfs4" | "cifs" | "smb3" | "smbfs" | "9p" | "ceph" | "glusterfs" | "davfs" | "afs" | "lustre")
        || ["fuse.sshfs", "fuse.rclone", "fuse.gvfsd-fuse", "fuse.s3fs", "fuse.davfs2"].contains(&fstype)
}

#[test]
fn fs_info_reads_root_mount() {
    assert!(is_network("nfs4") && is_network("fuse.sshfs") && !is_network("btrfs") && !is_network("fuse.ntfs-3g"));
    let (fstype, _, _) = fs_info(Path::new("/")).unwrap();
    assert!(!fstype.is_empty());
}
