//! Parallel scanner: openat + getdents64 (into a reused buffer) + statx relative to the directory fd,
//! with folders fanned out over rayon's work-stealing pool.
use crate::tree::*;
use rayon::prelude::*;
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, RawDir, StatxAttributes, StatxFlags};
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
    mnt: Option<u64>, // kernels before 5.8 don't say
    euid: u32,
    autofs: bool, // an automounter's own folder: opening anything in it mounts a share
    progress: &'a Progress,
    hardlinks: Mutex<HashSet<FileId>>,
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
    links: Vec<(usize, FileId, u64)>, // hardlinked entries, and their real size
    denied: bool, // names could be listed, but not looked at (read permission without execute)
    failed: Option<rustix::io::Errno>, // the list of names ended with this error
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
    subvol_info(fd).is_none_or(|i| bytemuck::cast_slice::<u64, u8>(&i)[312..328].iter().any(|&b| b != 0))
}

/// Whether the subvolume `fd` is in came from `btrfs send`: the first of a series isn't a snapshot of anything here.
pub(crate) fn was_received(fd: &OwnedFd) -> bool {
    subvol_info(fd).is_none_or(|i| bytemuck::cast_slice::<u64, u8>(&i)[328..344].iter().any(|&b| b != 0))
}

/// When the btrfs subvolume `fd` is in was made. A snapshot's top folder has the original's dates instead.
pub(crate) fn subvol_made(fd: &OwnedFd) -> Option<i64> { subvol_info(fd).map(|i| i[49] as i64) }

fn subvol_info(fd: &OwnedFd) -> Option<[u64; 63]> {
    // struct btrfs_ioctl_get_subvol_info_args: 504 bytes, parent_uuid at offset 312, received_uuid at 328, otime at 392.
    const SIZE: u64 = 504;
    const IOC: u64 = (2 << 30) | (SIZE << 16) | (0x94 << 8) | 60; // _IOR(0x94, 60, args)
    let mut args = [0u64; 63];
    use rustix::fd::AsRawFd;
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), IOC as _, args.as_mut_ptr()) };
    (r == 0).then_some(args)
}

/// Whether a folder on `dev`, in one on `parent`, is on another mount than the scan's.
/// shortcut: without mount ids (before Linux 5.8), a bind mount and another btrfs drive (inode 256, like a
/// subvolume) aren't told apart.
fn other_mount(mnt: Option<u64>, scan: Option<u64>, ino: u64, dev: (u32, u32), parent: (u32, u32)) -> bool {
    match (mnt, scan) { (Some(a), Some(b)) => a != b, _ => dev != parent && ino != 256 }
}

fn mount_id(st: &rustix::fs::Statx) -> Option<u64> { (st.stx_mask & StatxFlags::MNT_ID.bits() != 0).then_some(st.stx_mnt_id) }

/// Whether both are on the same mount. If that can't be told, yes.
pub fn same_mount(a: &Path, b: &Path) -> bool {
    let at = |p: &Path| rustix::fs::statx(rustix::fs::CWD, p, AtFlags::NO_AUTOMOUNT, MASK).ok().map(|st| (mount_id(&st), st.stx_ino, (st.stx_dev_major, st.stx_dev_minor)));
    match (at(a), at(b)) { (Some((ma, _, da)), Some((mb, ino, db))) => !other_mount(mb, ma, ino, db, da), _ => true }
}

fn scan_dir(fd: &OwnedFd, dev: (u32, u32), ctx: &Ctx) -> DirOut {
    let mut out = DirOut::default();
    let mut pending = vec![];
    let (mut files, mut bytes) = (0u64, 0u64);
    let mut refused = false;
    BUF.with_borrow_mut(|buf| {
        let mut dir = RawDir::new(fd, buf);
        while let Some(e) = dir.next() {
            let e = match e {
                Ok(e) => e,
                Err(rustix::io::Errno::NOENT) => break, // removed meanwhile
                Err(e) => { out.failed = Some(e); break }
            };
            let name = e.file_name().to_bytes();
            if name == b"." || name == b".." { continue; }
            // NO_AUTOMOUNT: looking at a folder must not mount the share behind it, which may be down.
            let st = match rustix::fs::statx(fd, e.file_name(), AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT, MASK) {
                Ok(st) => st,
                Err(rustix::io::Errno::NOENT) => continue, // vanished mid-scan
                Err(err) => {
                    // Someone else's FUSE mount refuses everyone, root too: then it's only this entry we know nothing about.
                    if err == rustix::io::Errno::ACCESS { refused = true; } else { out.flags |= INCOMPLETE; }
                    let flags = if e.file_type() == FileType::Directory { DIR | UNREADABLE } else { 0 };
                    out.entries.push(Entry { name: out.names.len() as u32, name_len: name.len() as u32, size: 0, kind: if flags != 0 { KIND_DIR } else { kind_of(name) }, flags, days: 0, dev, sub: None });
                    out.names.extend_from_slice(name);
                    continue
                }
            };
            let is_dir = FileType::from_raw_mode(st.stx_mode as _) == FileType::Directory;
            let mut flags = if st.stx_uid != ctx.euid { FOREIGN } else { 0 };
            let edev = (st.stx_dev_major, st.stx_dev_minor);
            let mut size = st.stx_blocks * 512;
            let kind = if is_dir { KIND_DIR } else { kind_for(name, size) };
            if is_dir {
                flags |= DIR;
                size = 0; // shortcut: a folder's own metadata blocks aren't counted (tiny; 0 on btrfs)
                if flags & FOREIGN != 0 { flags |= OWN_FOREIGN }
                if other_mount(mount_id(&st), ctx.mnt, st.stx_ino, edev, dev) || ctx.autofs || st.stx_attributes.contains(StatxAttributes::AUTOMOUNT) { flags |= OTHER_FS }
                // btrfs subvolume roots have inode 256 and their own st_dev (same mount, though).
                else if st.stx_ino == 256 && edev != dev { pending.push((out.entries.len(), true)); }
                else { pending.push((out.entries.len(), false)); }
            } else {
                if st.stx_nlink > 1 {
                    let id = (edev.0, edev.1, st.stx_ino);
                    flags |= LINKED;
                    out.links.push((out.entries.len(), id, size));
                    if !ctx.hardlinks.lock().unwrap().insert(id) { size = 0; }
                }
                files += 1;
                bytes += size;
            }
            out.entries.push(Entry {
                name: out.names.len() as u32, name_len: name.len() as u32, size,
                kind, flags, days: if is_dir { 0 } else { crate::tree::days(st.stx_mtime.tv_sec) }, dev: edev, sub: None,
            });
            out.names.extend_from_slice(name);
        }
    });
    // Reading a folder's names takes one permission, looking at what's in it another. "." is in it too.
    out.denied = refused && matches!(rustix::fs::statx(fd, ".", AtFlags::empty(), MASK), Err(rustix::io::Errno::ACCESS));
    if out.failed.is_some() { out.flags |= INCOMPLETE; }
    ctx.progress.files.fetch_add(files, Relaxed);
    ctx.progress.bytes.fetch_add(bytes, Relaxed);

    let results: Vec<_> = pending.into_par_iter().map(|(k, subvol)| {
        if ctx.progress.cancel.load(Relaxed) { return (k, Err(SKIPPED)); } // finishes fast; the app drops the result
        let e = &out.entries[k];
        let name = &out.names[e.name as usize..(e.name + e.name_len) as usize];
        match open_dir(fd, name) {
            Err(rustix::io::Errno::NOENT) => (k, Err(0)), // removed meanwhile
            Err(rustix::io::Errno::ACCESS | rustix::io::Errno::PERM) => (k, Err(UNREADABLE)),
            Err(_) => (k, Err(UNREADABLE | INCOMPLETE)),
            Ok(sub) if subvol && is_snapshot(&sub) => (k, Err(SNAPSHOT)),
            Ok(sub) => { let d = scan_dir(&sub, e.dev, ctx); (k, if d.denied { Err(UNREADABLE) } else { Ok(d) }) }
        }
    }).collect();
    for (k, r) in results {
        let e = &mut out.entries[k];
        match r {
            Ok(sub) => { e.size = sub.size; e.flags |= sub.flags; e.sub = Some(Box::new(sub)); }
            Err(f) => e.flags |= f,
        }
    }
    for (k, ..) in &mut out.links { *k = out.entries[*k].name as usize; } // sorting moves entries, names stay put
    out.entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.size)); // sort here, in parallel, not in flatten
    out.size = out.entries.iter().map(|e| e.size).sum();
    out.nodes = out.entries.len() + out.entries.iter().filter_map(|e| e.sub.as_ref()).map(|d| d.nodes).sum::<usize>();
    out.flags |= if out.entries.iter().any(|e| e.flags & FOREIGN != 0) { FOREIGN } else { 0 };
    out
}

/// On threads of its own: those of a scan that's stuck on a dead share don't come back, and must not take the
/// next one's with them.
pub fn scan(root: &Path, progress: &Progress) -> std::io::Result<Tree> {
    rayon::ThreadPoolBuilder::new().stack_size(crate::DEEP_STACK).build().map_err(std::io::Error::other)?.install(|| scan_here(root, progress))
}

fn scan_here(root: &Path, progress: &Progress) -> std::io::Result<Tree> {
    let fd = rustix::fs::open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    let st = rustix::fs::statx(&fd, "", AtFlags::EMPTY_PATH, MASK)?;
    let euid = rustix::process::geteuid().as_raw();
    let autofs = rustix::fs::fstatfs(&fd).is_ok_and(|s| s.f_type == 0x0187);
    let ctx = Ctx { mnt: mount_id(&st), euid, autofs, progress, hardlinks: Mutex::default() };
    let out = scan_dir(&fd, (st.stx_dev_major, st.stx_dev_minor), &ctx);
    if out.denied { return Err(std::io::ErrorKind::PermissionDenied.into()); }
    if let Some(e) = out.failed { return Err(e.into()); } // half of it, shown as if it were all, would be worse
    let root_flags = DIR | out.flags | if st.stx_uid != euid { FOREIGN | OWN_FOREIGN } else { 0 };
    flatten(root, out, root_flags)
}

/// One file or folder as a tree rooted at itself (for patching the tree after a move or copy).
pub fn scan_item(path: &Path) -> std::io::Result<Tree> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let md = std::fs::symlink_metadata(path)?;
    if md.is_dir() { return scan(path, &Progress::default()); }
    let name = path.file_name().map_or(&[][..], |n| n.as_bytes());
    let linked = md.nlink() > 1;
    let flags = if md.uid() != rustix::process::geteuid().as_raw() { FOREIGN } else { 0 } | if linked { LINKED } else { 0 };
    let id = (rustix::fs::major(md.dev()), rustix::fs::minor(md.dev()), md.ino());
    let node = Node { parent: 0, first: 0, count: 0, size: md.blocks() * 512, name: 0, name_len: 0, kind: kind_for(name, md.blocks() * 512), flags, days: crate::tree::days(md.mtime()) };
    Ok(Tree { root_path: path.to_path_buf(), nodes: vec![node], names: vec![], links: if linked { vec![Link { name: 0, id, size: md.blocks() * 512 }] } else { vec![] } })
}

/// Nested per-folder results -> one arena, children contiguous and sorted largest first.
fn flatten(root: &Path, out: DirOut, root_flags: u8) -> std::io::Result<Tree> {
    let mut t = Tree { root_path: root.to_path_buf(), nodes: Vec::with_capacity(out.nodes + 1), names: Vec::new(), links: vec![] };
    let mut done = Vec::new(); // free the per-folder buffers on another thread, not here
    t.nodes.push(Node { parent: 0, first: 0, count: 0, size: out.size, name: 0, name_len: 0, kind: KIND_DIR, flags: root_flags, days: 0 });
    let mut queue = VecDeque::from([(0usize, out)]);
    while let Some((idx, mut d)) = queue.pop_front() {
        t.nodes[idx].first = t.nodes.len() as u32;
        t.nodes[idx].count = d.entries.len() as u32;
        // Offsets in the folder's own names -> offsets in the tree's.
        let mut links: std::collections::HashMap<usize, (FileId, u64)> = d.links.iter().map(|&(n, id, size)| (n, (id, size))).collect();
        for e in d.entries.iter_mut() {
            if e.flags & LINKED != 0 && let Some((id, size)) = links.remove(&(e.name as usize)) { t.links.push(Link { name: t.names.len() as u32, id, size }); }
            let at = t.nodes.len();
            t.nodes.push(Node { parent: idx as u32, first: 0, count: 0, size: e.size, name: t.names.len() as u32,
                name_len: e.name_len, kind: e.kind, flags: e.flags, days: e.days });
            t.names.extend_from_slice(&d.names[e.name as usize..(e.name + e.name_len) as usize]);
            if let Some(sub) = e.sub.take() { queue.push_back((at, *sub)); }
        }
        done.push(d);
        // Names are found by a 32-bit position: past that, items would get other items' names.
        if t.names.len() > u32::MAX as usize { return Err(std::io::Error::other("more files than bloatmap can show at once, scan a smaller folder")); }
    }
    std::thread::spawn(move || drop(done));
    t.color_folders();
    Ok(t)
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
        assert!((1 << 20..(1 << 20) + 200_000).contains(&total), "hardlink counted once, symlink not followed: {total}");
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

    /// Every folder's size is the sum of what's in it, biggest first, and the total matches a fresh scan.
    fn check(t: &Tree, dir: &Path, what: &str) {
        let mut stack = vec![0];
        while let Some(i) = stack.pop() {
            let sizes: Vec<u64> = t.children(i).map(|k| t.nodes[k].size).collect();
            if t.is_dir(i) { assert_eq!(t.nodes[i].size, sizes.iter().sum::<u64>(), "{what}: {:?}", t.path(i)); }
            assert!(sizes.is_sorted_by(|a, b| a >= b), "{what}: {sizes:?}");
            for k in t.children(i) { assert_eq!(t.nodes[k].parent as usize, i, "{what}"); }
            stack.extend(t.children(i));
        }
        assert_eq!(t.nodes[0].size, scan(dir, &Progress::default()).unwrap().nodes[0].size, "{what}: same as a fresh scan");
    }

    #[test]
    fn hardlinks_count_once_after_changes() {
        let dir = crate::test_dir("links-test");
        let _ = fs::remove_dir_all(&dir);
        for d in ["a/deep", "b", "c"] { fs::create_dir_all(dir.join(d)).unwrap(); }
        let mut n = 0;
        for f in ["a/deep/x", "b/y"] {
            n += 1;
            fs::write(dir.join(f), vec![n; n as usize * 300_000]).unwrap();
            fs::File::open(dir.join(f)).unwrap().sync_all().unwrap(); // btrfs shows no blocks until written out
        }
        fs::hard_link(dir.join("a/deep/x"), dir.join("b/x2")).unwrap();
        fs::hard_link(dir.join("a/deep/x"), dir.join("c/x3")).unwrap();
        fs::hard_link(dir.join("b/y"), dir.join("a/y2")).unwrap();
        let start = scan(&dir, &Progress::default()).unwrap();
        check(&start, &dir, "scan");
        // Rescanning any one folder counts its links by itself.
        for d in ["a", "b", "c", "a/deep"] {
            let mut t = start.clone();
            let i = t.find(&dir.join(d)).unwrap();
            t.splice(i, scan(&dir.join(d), &Progress::default()).unwrap());
            t.settle_links();
            check(&t, &dir, d);
        }
        // Move each name to another folder and back: one of them carries the size, whichever the scan met first.
        let mut t = start;
        for (from, to) in [("a/deep/x", "c/m"), ("c/x3", "a/m"), ("b/x2", "m"), ("a/deep", "b/deep2"), ("b", "c/b")] {
            for (from, to) in [(from, to), (to, from)] {
                let (from, to) = (dir.join(from), dir.join(to));
                fs::rename(&from, &to).unwrap();
                t.remove(t.find(&from).unwrap());
                let p = t.find(to.parent().unwrap()).unwrap();
                t.add_child(p, to.file_name().unwrap().as_encoded_bytes(), scan_item(&to).unwrap());
                t.settle_links();
                check(&t, &dir, &format!("{} -> {}", from.display(), to.display()));
            }
        }
        // Delete names one by one: the data counts until the last one is gone.
        for f in ["a/deep/x", "b/x2", "b/y", "c/x3", "a/y2"] {
            fs::remove_file(dir.join(f)).unwrap();
            t.remove(t.find(&dir.join(f)).unwrap());
            t.settle_links();
            check(&t, &dir, f);
        }
        assert!(t.links.is_empty() && t.nodes[0].size == 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn other_drives_are_recognized() {
        let (a, b) = ((8, 1), (8, 2));
        assert!(other_mount(Some(2), Some(1), 256, a, a) && !other_mount(Some(1), Some(1), 256, b, a), "a bind mount, a subvolume");
        assert!(other_mount(None, None, 1, b, a) && !other_mount(None, None, 9, a, a) && !other_mount(None, None, 256, b, a), "old kernels: by drive");
        assert!(same_mount(Path::new("/proc"), Path::new("/proc/self")) && !same_mount(Path::new("/"), Path::new("/proc")));
    }

    #[test]
    fn a_folder_you_can_list_but_not_enter_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::geteuid().is_root() { return; } // root can always look
        let dir = crate::test_dir("denied-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("shut")).unwrap();
        fs::write(dir.join("shut/f"), "x").unwrap();
        let mode = |m| fs::set_permissions(dir.join("shut"), fs::Permissions::from_mode(m)).unwrap();
        mode(0o444);
        let t = scan(&dir, &Progress::default()).unwrap();
        let alone = scan(&dir.join("shut"), &Progress::default());
        mode(0o755);
        assert!(t.nodes[t.find(&dir.join("shut")).unwrap()].flags & UNREADABLE != 0);
        assert!(alone.is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// The filesystem `path` lives on, from /proc/self/mountinfo: (type, device, notable options).
pub fn fs_info(path: &Path) -> Option<(String, String, String)> {
    let st = rustix::fs::statx(rustix::fs::CWD, path, AtFlags::empty(), StatxFlags::MNT_ID).ok()?;
    let info = std::fs::read("/proc/self/mountinfo").ok()?;
    let info = String::from_utf8_lossy(&info); // one odd mount name mustn't hide all the others
    let line = if st.stx_mask & StatxFlags::MNT_ID.bits() != 0 {
        let id = st.stx_mnt_id.to_string();
        info.lines().find(|l| l.split(' ').next() == Some(&id))?
    } else { mount_above(&info, &std::fs::canonicalize(path).ok()?)? };
    let (_, after) = line.split_once(" - ")?;
    let mut f = after.split(' ');
    let (fstype, source, opts) = (f.next()?, f.next()?, f.next().unwrap_or(""));
    let notable: Vec<&str> = opts.split(',').filter(|o| o.starts_with("compress") || *o == "ro" || o.starts_with("subvol=")).collect();
    Some((fstype.into(), source.into(), notable.join(", ")))
}

/// The line of the mount `real` is on, by its path: before 5.8 the kernel gives no mount ids. The last one on a folder is on top.
fn mount_above<'a>(info: &'a str, real: &Path) -> Option<&'a str> {
    let at = |l: &str| l.split(' ').nth(4).map(|m| crate::ops::unescape_mount(m.as_bytes()));
    info.lines().filter_map(|l| at(l).filter(|m| real.starts_with(m)).map(|m| (m.components().count(), l))).max_by_key(|(n, _)| *n).map(|(_, l)| l)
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
    let info = "1 0 0:1 / / rw - ext4 a rw\n2 1 0:2 / /my\\040nas rw - autofs b rw\n3 2 0:3 / /my\\040nas rw - nfs4 c rw";
    for (p, id) in [("/home/x", "1"), ("/my nas/x", "3"), ("/my nasty", "1")] { assert!(mount_above(info, Path::new(p)).unwrap().starts_with(id), "{p}"); }
}
