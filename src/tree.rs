//! The scanned tree: one flat arena. Children of a node are contiguous and sorted by size, largest first.
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use std::path::{Path, PathBuf};

pub const DIR: u8 = 1;
pub const UNREADABLE: u8 = 2; // folder we could not open: shown by name, size unknown
pub const FOREIGN: u8 = 4; // this node, or something inside it, belongs to another user
pub const SNAPSHOT: u8 = 8; // btrfs snapshot: never scanned, never touched
pub const OTHER_FS: u8 = 16; // a different mount: not scanned
pub const LINKED: u8 = 32; // a file with more than one name (hardlinks): see `Tree::links`
pub const OWN_FOREIGN: u8 = 64; // a folder that itself belongs to another user, whatever is in it
pub const INCOMPLETE: u8 = 128; // a folder where reading failed partway: there may be more in it
pub const SKIPPED: u8 = UNREADABLE | SNAPSHOT | OTHER_FS;

#[derive(Clone)]
pub struct Node {
    pub parent: u32,
    pub first: u32,
    pub count: u32,
    pub size: u64, // allocated bytes (st_blocks * 512), hardlinks counted once
    pub name: u32,
    pub name_len: u32,
    pub kind: u8,
    pub flags: u8,
    pub days: u16, // files: last modified, in days since 1970 (fits the padding, so nodes stay 32 bytes)
}
const _: () = assert!(std::mem::size_of::<Node>() == 32);

/// Seconds since 1970 as `Node::days`. Before 1970 counts as 1970; u16 lasts until 2149.
pub fn days(secs: i64) -> u16 { (secs.max(0) / 86_400).min(u16::MAX as i64) as u16 }
pub fn today() -> u16 { days(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)) }

#[derive(Clone, Default)]
pub struct Tree {
    pub root_path: PathBuf,
    pub nodes: Vec<Node>,
    pub names: Vec<u8>,
    /// Every LINKED file, found by its node's `name` offset (indices change when nodes move, those don't).
    /// Only the tree of the whole scan needs it; views leave it empty.
    pub links: Vec<Link>,
}

/// Device (major, minor) and inode: the same for every hardlink of a file.
pub type FileId = (u32, u32, u64);
#[derive(Clone)]
pub struct Link { pub name: u32, pub id: FileId, pub size: u64 }

pub const KINDS: [(&str, u32); 14] = [
    ("Video", 0x5B8DEF), ("Images", 0xF2785C), ("Code", 0x4FBF8A), ("Archives", 0xA77BF3),
    ("Documents", 0xF2C14E), ("Audio", 0x3FB6C6), ("Binaries", 0xE86AA4), ("Other", 0x8892A6),
    ("Game data", 0xC4D85A), ("AI model weights", 0xFF9F43), ("Logs", 0xA0805F), ("Databases", 0x7FA6C9),
    ("Container & VM data", 0x6E8BB0), ("Folder", 0x5A6070),
];
pub const KIND_BINARY: u8 = 6;
pub const KIND_OTHER: u8 = 7;
pub const KIND_GAME: u8 = 8;
pub const KIND_MODEL: u8 = 9;
pub const KIND_LOG: u8 = 10;
pub const KIND_VM: u8 = 12;
pub const KIND_CODE: u8 = 2;
pub const KIND_DIR: u8 = 13;

/// `kind_of`, for names that mean two things: a small `.ts` is TypeScript, a big one is video.
pub fn kind_for(name: &[u8], size: u64) -> u8 {
    let k = kind_of(name);
    if k == 0 && size < 1 << 20 && name.to_ascii_lowercase().ends_with(b".ts") { KIND_CODE } else { k }
}

pub fn kind_of(name: &[u8]) -> u8 {
    let lower = name.to_ascii_lowercase();
    // Rotated logs (app.log.3) and versioned libraries (libfoo.so.1.2) hide their type before the last dot.
    if lower.windows(5).any(|w| w == b".log.") { return KIND_LOG; }
    if lower.windows(4).any(|w| w == b".so.") { return KIND_BINARY; }
    let Some(dot) = lower.iter().rposition(|&b| b == b'.').filter(|&d| d > 0) else { return KIND_OTHER };
    match &lower[dot + 1..] {
        b"mkv" | b"mp4" | b"webm" | b"mov" | b"avi" | b"m4v" | b"ts" | b"m4s" | b"bik" | b"bk2" | b"usm" | b"wmv" | b"flv" => 0,
        b"png" | b"jpg" | b"jpeg" | b"gif" | b"webp" | b"svg" | b"raw" | b"cr2" | b"nef" | b"heic" | b"avif" | b"psd" | b"kra"
        | b"xcf" | b"tif" | b"tiff" | b"bmp" | b"ico" | b"dds" | b"exr" | b"hdr" | b"tga" => 1,
        b"rs" | b"c" | b"h" | b"cpp" | b"hpp" | b"py" | b"js" | b"mjs" | b"cjs" | b"tsx" | b"jsx" | b"go" | b"java" | b"kt" | b"zig"
        | b"lua" | b"sh" | b"toml" | b"json" | b"yaml" | b"yml" | b"html" | b"css" | b"ex" | b"exs" | b"rlib" | b"rmeta" | b"d"
        | b"o" | b"pyc" | b"map" | b"xml" | b"ini" | b"cfg" | b"conf" | b"lock" | b"cs" | b"swift" | b"rb" | b"php" | b"vue" => 2,
        b"zip" | b"gz" | b"xz" | b"zst" | b"bz2" | b"7z" | b"rar" | b"tar" | b"tgz" | b"iso" | b"img" | b"qcow2" | b"vdi" | b"vmdk"
        | b"pack" | b"cab" | b"deb" | b"rpm" | b"appimage" | b"whl" | b"jar" | b"msi" | b"dmg" | b"lz4" => 3,
        b"pdf" | b"txt" | b"md" | b"doc" | b"docx" | b"odt" | b"xls" | b"xlsx" | b"ods" | b"ppt" | b"pptx" | b"epub" | b"csv" | b"rtf" => 4,
        b"mp3" | b"flac" | b"ogg" | b"opus" | b"wav" | b"m4a" | b"aac" | b"wem" | b"bnk" | b"bank" | b"fsb" | b"acb" | b"awb" | b"xwb" => 5,
        b"so" | b"a" | b"exe" | b"dll" | b"bin" | b"wasm" | b"pdb" | b"hsaco" | b"aks2" | b"sys" | b"node" | b"dylib" | b"elf" => 6,
        // Game engine archives and assets (Rockstar, Unreal, Unity, Bethesda, Source, Ren'Py, Arma, Ubisoft, …)
        b"rpf" | b"ucas" | b"utoc" | b"pak" | b"paz" | b"pamt" | b"rpkg" | b"bundle" | b"forge" | b"pbo" | b"assets" | b"ress"
        | b"resource" | b"p4k" | b"rpa" | b"lotpack" | b"vpk" | b"bsa" | b"ba2" | b"esm" | b"esp" | b"upk" | b"uasset" | b"uexp"
        | b"ubulk" | b"umap" | b"cpk" | b"xnb" | b"unity3d" | b"wad" | b"gcf" | b"big" => KIND_GAME,
        b"safetensors" | b"gguf" | b"ggml" | b"ckpt" | b"pt" | b"pth" | b"onnx" | b"tflite" | b"mlmodel" | b"h5" | b"npz" => KIND_MODEL,
        b"log" | b"journal" | b"trace" => KIND_LOG,
        b"db" | b"sqlite" | b"sqlite3" | b"db-wal" | b"db-shm" | b"ldb" | b"mdb" | b"realm" | b"redb" | b"duckdb" => 11,
        _ => KIND_OTHER,
    }
}

impl Tree {
    pub fn children(&self, i: usize) -> std::ops::Range<usize> {
        // An empty tree (nothing scanned yet) has no root either: no children, so `find` finds nothing.
        if self.nodes.is_empty() { return 0..0; }
        let n = &self.nodes[i];
        n.first as usize..(n.first + n.count) as usize
    }

    pub fn name_bytes(&self, i: usize) -> &[u8] {
        let n = &self.nodes[i];
        &self.names[n.name as usize..(n.name + n.name_len) as usize]
    }

    /// Display name. In a subset tree the top items store their full path; show only its last part.
    pub fn name(&self, i: usize) -> String {
        let b = self.name_bytes(i);
        String::from_utf8_lossy(b.rsplit(|&c| c == b'/').find(|s| !s.is_empty()).unwrap_or(b)).into_owned()
    }

    /// A pruned copy holding only files that pass `keep`, with folder sizes recomputed and re-sorted.
    /// Paths are unchanged, so every action still points at the real file.
    pub fn filtered(&self, keep: impl Fn(&Node) -> bool) -> Tree {
        let order = self.top_down();
        let mut size = vec![0u64; self.nodes.len()];
        for &i in order.iter().rev() {
            let (i, n) = (i as usize, &self.nodes[i as usize]);
            if n.flags & DIR == 0 && keep(n) { size[i] = n.size; }
            if i != 0 { size[n.parent as usize] += size[i]; }
        }
        let mut t = Tree { root_path: self.root_path.clone(), names: vec![], links: vec![], nodes: vec![Node { size: size[0], ..self.nodes[0].clone() }] };
        let mut queue = std::collections::VecDeque::from([(0usize, 0usize)]);
        let mut kept = vec![];
        while let Some((ni, oi)) = queue.pop_front() {
            kept.clear();
            kept.extend(self.children(oi).filter(|&c| size[c] > 0));
            kept.sort_by_key(|&c| std::cmp::Reverse(size[c]));
            t.nodes[ni].first = t.nodes.len() as u32;
            t.nodes[ni].count = kept.len() as u32;
            for &c in &kept {
                t.nodes.push(Node { parent: ni as u32, size: size[c], name: t.names.len() as u32, ..self.nodes[c].clone() });
                t.names.extend_from_slice(self.name_bytes(c));
                queue.push_back((t.nodes.len() - 1, c));
            }
        }
        t.color_folders();
        t
    }

    /// Everything that's still in the tree, parents before their children. (Changes leave unreachable nodes in
    /// the arena, and children before their parents.)
    fn top_down(&self) -> Vec<u32> {
        let mut order = Vec::with_capacity(self.nodes.len());
        if !self.nodes.is_empty() { order.push(0u32); }
        let mut k = 0;
        while k < order.len() {
            let i = order[k] as usize;
            if self.nodes[i].flags & SKIPPED == 0 { order.extend(self.children(i).map(|c| c as u32)); }
            k += 1;
        }
        order
    }

    /// A folder takes the color of its largest child (children are sorted largest first).
    pub fn color_folders(&mut self) {
        for i in self.top_down().into_iter().rev() {
            let n = &self.nodes[i as usize];
            if n.count > 0 && n.flags & SKIPPED == 0 { self.nodes[i as usize].kind = self.nodes[n.first as usize].kind; }
        }
    }

    /// A new tree whose root holds copies of the given subtrees, e.g. "all games".
    /// Top items are named by their full path, so `path()` still returns real paths.
    pub fn subset(&self, roots: &[usize]) -> Tree {
        let mut roots = roots.to_vec();
        roots.sort_by_key(|&r| std::cmp::Reverse(self.nodes[r].size));
        let size = roots.iter().map(|&r| self.nodes[r].size).sum();
        let foreign = if roots.iter().any(|&r| self.nodes[r].flags & FOREIGN != 0) { FOREIGN } else { 0 };
        let kind = roots.first().map_or(KIND_DIR, |&r| self.nodes[r].kind);
        let mut t = Tree { root_path: PathBuf::new(), names: vec![], links: vec![],
            nodes: vec![Node { parent: 0, first: 1, count: roots.len() as u32, size, name: 0, name_len: 0, kind, flags: DIR | foreign, days: 0 }] };
        let mut queue = std::collections::VecDeque::new();
        for &r in &roots {
            let full = self.path(r);
            let name = full.as_os_str().as_bytes();
            t.nodes.push(Node { parent: 0, name: t.names.len() as u32, name_len: name.len() as u32, ..self.nodes[r].clone() });
            t.names.extend_from_slice(name);
            queue.push_back((t.nodes.len() - 1, r));
        }
        // Breadth-first copy keeps every node's children contiguous and in the same (sorted) order.
        while let Some((ni, oi)) = queue.pop_front() {
            t.nodes[ni].first = t.nodes.len() as u32;
            for c in self.children(oi) {
                let n = &self.nodes[c];
                t.nodes.push(Node { parent: ni as u32, name: t.names.len() as u32, ..n.clone() });
                t.names.extend_from_slice(self.name_bytes(c));
                queue.push_back((t.nodes.len() - 1, c));
            }
        }
        t
    }

    pub fn is_dir(&self, i: usize) -> bool { self.nodes[i].flags & DIR != 0 }

    pub fn path(&self, mut i: usize) -> PathBuf {
        let mut parts = vec![];
        while i != 0 { parts.push(i); i = self.nodes[i].parent as usize; }
        let mut p = self.root_path.clone();
        for &k in parts.iter().rev() { p.push(OsStr::from_bytes(self.name_bytes(k))); }
        p
    }

    /// Node at an absolute `path`, walking names down from the root (None if it wasn't scanned).
    pub fn find(&self, path: &Path) -> Option<usize> {
        // A subset's top items are named by their full path: start at the one holding `path`.
        let (mut i, rel) = if self.root_path.as_os_str().is_empty() {
            let top = |k| Path::new(OsStr::from_bytes(self.name_bytes(k)));
            let k = self.children(0).find(|&k| path.starts_with(top(k)))?;
            (k, path.strip_prefix(top(k)).ok()?)
        } else {
            (0, path.strip_prefix(&self.root_path).ok()?)
        };
        for c in rel.components() {
            let name = c.as_os_str().as_bytes();
            i = self.children(i).find(|&k| self.name_bytes(k) == name)?;
        }
        Some(i)
    }

    /// Ancestors from the root down to `i`, inclusive.
    pub fn chain(&self, mut i: usize) -> Vec<usize> {
        let mut v = vec![i];
        while i != 0 { i = self.nodes[i].parent as usize; v.push(i); }
        v.reverse();
        v
    }

    /// Replace the children of folder `i` with a freshly scanned `sub` tree (rooted at the same path),
    /// then fix sizes, flags and sort order up the parent chain. Returns the folder's new index.
    // shortcut: the old subtree's nodes stay in the arena unreachable; compact on full rescan if memory matters.
    pub fn splice(&mut self, i: usize, sub: Tree) -> usize {
        const SCANNED: u8 = SKIPPED | FOREIGN | OWN_FOREIGN | INCOMPLETE; // what a scan finds out about a folder
        let base = self.nodes.len() as u32 - 1; // sub index k (k >= 1) lands at base + k
        let name_base = self.names.len() as u32;
        self.names.extend_from_slice(&sub.names);
        self.links.extend(sub.links.into_iter().map(|l| Link { name: l.name + name_base, ..l }));
        let root = &sub.nodes[0];
        let (first, count, size, flags) = (root.first + base, root.count, root.size, root.flags);
        for n in sub.nodes.into_iter().skip(1) {
            let parent = if n.parent == 0 { i as u32 } else { n.parent + base };
            self.nodes.push(Node { parent, first: if n.count > 0 { n.first + base } else { 0 }, name: n.name + name_base, ..n });
        }
        let node = &mut self.nodes[i];
        let delta = size as i128 - node.size as i128;
        node.size = size;
        node.first = first;
        node.count = count;
        node.flags = (node.flags & !SCANNED) | (flags & SCANNED) | DIR;
        self.bubble(i, delta)
    }

    /// Node `i`'s size changed by `delta`: fix sizes, flags and sort order up the parent chain.
    /// Returns `i`'s new index (re-sorting can move it among its siblings).
    fn bubble(&mut self, i: usize, delta: i128) -> usize {
        let (mut c, mut new_i) = (i, i);
        while c != 0 {
            let p = self.nodes[c].parent as usize;
            self.nodes[p].size = (self.nodes[p].size as i128 + delta) as u64;
            let moved_to = self.resort_children(p, c);
            self.fix_dir(p);
            if c == new_i { new_i = moved_to; }
            c = p;
        }
        new_i
    }

    fn fix_dir(&mut self, p: usize) {
        let foreign = self.nodes[p].flags & OWN_FOREIGN != 0 || self.children(p).any(|k| self.nodes[k].flags & FOREIGN != 0);
        self.nodes[p].flags = (self.nodes[p].flags & !FOREIGN) | if foreign { FOREIGN } else { 0 };
        self.nodes[p].kind = if self.nodes[p].count > 0 { self.nodes[self.nodes[p].first as usize].kind } else { KIND_DIR };
    }

    /// Take node `i` out of its folder after it was deleted or moved away. Its nodes stay in the arena,
    /// unreachable (same shortcut as `splice`).
    pub fn remove(&mut self, i: usize) {
        let p = self.nodes[i].parent as usize;
        let delta = -(self.nodes[i].size as i128);
        let last = self.children(p).end - 1;
        self.swap(i, last);
        self.nodes[p].count -= 1;
        self.nodes[p].size = (self.nodes[p].size as i128 + delta) as u64;
        if let Some(&k) = self.children(p).collect::<Vec<_>>().first() { self.resort_children(p, k); }
        self.fix_dir(p);
        self.bubble(p, delta);
    }

    /// Add `sub` (a scan of a new file or folder) as a child of folder `p`, named `name`.
    pub fn add_child(&mut self, p: usize, name: &[u8], sub: Tree) {
        // Children must sit next to each other, so p's current children move to the end of the arena first. After
        // adding a file they're there already: a second one doesn't copy a huge folder again.
        let there = self.children(p);
        let at_end = !there.is_empty() && there.end == self.nodes.len();
        let new_first = if at_end { there.start } else { self.nodes.len() };
        for k in if at_end { 0..0 } else { there } {
            let n = self.nodes[k].clone();
            let at = self.nodes.len() as u32;
            self.adopt(&n, at);
            self.nodes.push(n);
        }
        let child = self.nodes.len();
        let base = child as u32; // sub index k lands at child + k
        let name_at = self.names.len() as u32;
        self.names.extend_from_slice(name);
        let name_base = self.names.len() as u32;
        self.names.extend_from_slice(&sub.names);
        let file = sub.nodes.len() == 1; // then a link is the item itself, named here
        self.links.extend(sub.links.into_iter().map(|l| Link { name: if file { name_at } else { l.name + name_base }, ..l }));
        let mut nodes = sub.nodes.into_iter();
        let root = nodes.next().expect("scan has a root");
        let delta = root.size as i128;
        self.nodes.push(Node { parent: p as u32, first: if root.count > 0 { root.first + base } else { 0 }, name: name_at, name_len: name.len() as u32, ..root });
        for n in nodes {
            self.nodes.push(Node { parent: n.parent + base, first: if n.count > 0 { n.first + base } else { 0 }, name: n.name + name_base, ..n });
        }
        self.nodes[p].first = new_first as u32;
        self.nodes[p].count += 1;
        self.nodes[p].size = (self.nodes[p].size as i128 + delta) as u64;
        self.resort_children(p, child);
        self.fix_dir(p);
        self.bubble(p, delta);
    }

    /// After patching: count each hardlinked file once again, at a name that's still here. The one that
    /// carried the size may be gone, and a new scan of part of the tree counted its links by itself.
    /// Leaves folder colors alone (`color_folders`).
    // shortcut: a file that only got its second name after the full scan isn't in `links`: rescanning just the
    // folder with the new name counts it twice, until everything is scanned again.
    pub fn settle_links(&mut self) {
        use std::collections::{HashMap, HashSet};
        if self.links.is_empty() { return; }
        let of_name: HashMap<u32, usize> = self.links.iter().enumerate().map(|(k, l)| (l.name, k)).collect();
        let mut files: HashMap<FileId, (usize, Vec<usize>)> = HashMap::new(); // newest link seen, nodes
        let mut seen = vec![false; self.links.len()];
        let mut stack = vec![0];
        while let Some(i) = stack.pop() {
            if self.nodes[i].flags & LINKED != 0 && let Some(&k) = of_name.get(&self.nodes[i].name) {
                seen[k] = true;
                let f = files.entry(self.links[k].id).or_default();
                f.0 = f.0.max(k);
                f.1.push(i);
            }
            stack.extend(self.children(i));
        }
        let mut changed = HashSet::new(); // folders, by name offset
        for (newest, nodes) in files.into_values() {
            let keep = nodes.iter().copied().find(|&i| self.nodes[i].size > 0).unwrap_or(nodes[0]);
            for i in nodes {
                let want = if i == keep { self.links[newest].size } else { 0 };
                let delta = want as i128 - self.nodes[i].size as i128;
                if delta == 0 { continue; }
                self.nodes[i].size = want;
                let mut p = i;
                while p != 0 {
                    p = self.nodes[p].parent as usize;
                    self.nodes[p].size = (self.nodes[p].size as i128 + delta) as u64;
                    if p != 0 { changed.insert(self.nodes[p].name); }
                }
                changed.insert(u32::MAX); // the root, which has no name
            }
        }
        // From the top down: sorting a folder moves the folders in it.
        let mut dirs = if changed.contains(&u32::MAX) { vec![0] } else { vec![] };
        while let Some(p) = dirs.pop() {
            self.resort_children(p, 0);
            dirs.extend(self.children(p).filter(|&c| self.is_dir(c) && changed.contains(&self.nodes[c].name)));
        }
        let mut s = seen.into_iter();
        self.links.retain(|_| s.next().unwrap());
    }

    /// `n` is at `at` now: tell its children.
    fn adopt(&mut self, n: &Node, at: u32) {
        for c in &mut self.nodes[n.first as usize..(n.first + n.count) as usize] { c.parent = at; }
    }

    /// Swap two siblings, keeping their children's parent links right.
    fn swap(&mut self, a: usize, b: usize) {
        if a == b { return; }
        self.nodes.swap(a, b);
        for x in [a, b] {
            let n = self.nodes[x].clone();
            self.adopt(&n, x as u32);
        }
    }

    /// Re-sort a node's children by size after one changed, keeping grandchildren's parent links valid.
    /// Returns the new index of child `track`.
    fn resort_children(&mut self, p: usize, track: usize) -> usize {
        let r = self.children(p);
        let mut moved: Vec<(usize, Node)> = self.nodes[r.clone()].iter().cloned().enumerate().map(|(k, n)| (r.start + k, n)).collect();
        moved.sort_by_key(|(_, n)| std::cmp::Reverse(n.size));
        let mut out = track;
        for (k, (old, n)) in moved.into_iter().enumerate() {
            if old == track { out = r.start + k; }
            let at = r.start + k;
            self.adopt(&n, at as u32);
            self.nodes[at] = n;
        }
        out
    }
}

#[test]
fn kinds_from_names() {
    assert_eq!(kind_of(b"debug.log.13"), KIND_LOG);
    assert_eq!(kind_of(b"libMIOpen.so.1.0.70203"), KIND_BINARY);
    assert_eq!(kind_of(b"FactoryGame-Windows.ucas"), KIND_GAME);
    assert_eq!(kind_of(b"model.SafeTensors"), KIND_MODEL);
    assert_eq!(kind_of(b".zcompdump"), KIND_OTHER, "a leading dot is not an extension");
    assert_eq!(kind_of(b"9f86d081884c7d659a2feaa0c55ad015"), KIND_OTHER);
}

#[test]
fn small_ts_files_are_code() {
    assert_eq!((kind_for(b"index.d.ts", 5000), kind_for(b"A.TS", 5000), kind_for(b"tv.ts", 90 << 20)), (KIND_CODE, KIND_CODE, 0));
    assert_eq!(kind_for(b"clip.mp4", 5000), 0);
}

#[test]
fn folders_keep_their_color_and_owner_after_changes() {
    let t = crate::test_dir("recolor");
    let _ = std::fs::remove_dir_all(&t);
    for (f, n) in [("p/c/g/a.bin", 90_000), ("p/c/g/deep/z.bin", 9_000), ("p/x.bin", 50_000)] {
        std::fs::create_dir_all(t.join(f).parent().unwrap()).unwrap();
        std::fs::write(t.join(f), vec![1u8; n]).unwrap();
    }
    let mut tree = crate::scan::scan(&t, &Default::default()).unwrap();
    let at = |tree: &Tree, p: &str| tree.find(&t.join(p)).unwrap();
    let c = at(&tree, "p/c");
    tree.nodes[c].flags |= FOREIGN | OWN_FOREIGN;
    let mut put = |dir: &str, name: &str, n: usize| {
        let p = t.join(dir).join(name);
        std::fs::write(&p, vec![1u8; n]).unwrap();
        let d = at(&tree, dir);
        tree.add_child(d, name.as_bytes(), crate::scan::scan_item(&p).unwrap());
    };
    put("p", "y.bin", 10_000); // moves p's children behind their own children in the arena
    put("p/c/g", "w.bin", 900_000);
    let w = at(&tree, "p/c/g/w.bin");
    tree.nodes[w].kind = KIND_MODEL; // like `collections::retype`
    tree.color_folders();
    for d in ["p/c/g", "p/c", "p"] { assert_eq!(tree.nodes[at(&tree, d)].kind, KIND_MODEL, "{d}"); }
    assert!(tree.nodes[at(&tree, "p/c")].flags & FOREIGN != 0 && tree.nodes[at(&tree, "p")].flags & FOREIGN != 0, "still another user's");
    assert!(tree.nodes[at(&tree, "p/c/g")].flags & FOREIGN == 0);
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn nothing_scanned_finds_nothing() {
    assert_eq!(Tree::default().find(Path::new("/home/a")), None, "after the first scan was cancelled");
}

#[test]
fn remove_and_add_match_a_fresh_scan() {
    let t = std::env::temp_dir().join(format!("bloatmap-patch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&t);
    for (f, n) in [("a/big", 900_000), ("a/x/y", 50_000), ("b/mid", 400_000), ("b/small", 10_000), ("c", 200_000)] {
        std::fs::create_dir_all(t.join(f).parent().unwrap()).unwrap();
        std::fs::write(t.join(f), vec![1u8; n]).unwrap();
    }
    let mut tree = crate::scan::scan(&t, &Default::default()).unwrap();
    // Move a/big into b, then delete c, both on disk and in the tree.
    std::fs::rename(t.join("a/big"), t.join("b/big")).unwrap();
    tree.remove(tree.find(&t.join("a/big")).unwrap());
    let b = tree.find(&t.join("b")).unwrap();
    tree.add_child(b, b"big", crate::scan::scan_item(&t.join("b/big")).unwrap());
    std::fs::remove_file(t.join("c")).unwrap();
    tree.remove(tree.find(&t.join("c")).unwrap());

    let fresh = crate::scan::scan(&t, &Default::default()).unwrap();
    assert_eq!(tree.nodes[0].size, fresh.nodes[0].size);
    for i in 1..fresh.nodes.len() {
        let p = fresh.path(i);
        let k = tree.find(&p).unwrap_or_else(|| panic!("{} missing", p.display()));
        assert_eq!(tree.nodes[k].size, fresh.nodes[i].size, "{}", p.display());
        assert_eq!(tree.nodes[k].count, fresh.nodes[i].count, "{}", p.display());
        let sizes: Vec<u64> = tree.children(k).map(|c| tree.nodes[c].size).collect();
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "children of {} sorted", p.display());
    }
    assert!(tree.find(&t.join("c")).is_none() && tree.find(&t.join("a/big")).is_none());
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn find_in_a_subset() {
    let t = crate::test_dir("subset-find");
    let _ = std::fs::remove_dir_all(&t);
    for f in ["games/a/save", "cache/b/blob", "other/c"] {
        std::fs::create_dir_all(t.join(f).parent().unwrap()).unwrap();
        std::fs::write(t.join(f), vec![1u8; 50_000]).unwrap();
    }
    let full = crate::scan::scan(&t, &Default::default()).unwrap();
    let sub = full.subset(&[full.find(&t.join("games")).unwrap(), full.find(&t.join("cache")).unwrap()]);
    for p in ["games", "games/a/save", "cache/b/blob"] {
        assert_eq!(sub.find(&t.join(p)).map(|i| sub.path(i)), Some(t.join(p)), "{p}");
    }
    assert_eq!(sub.find(&t.join("other/c")), None, "not in the subset");
    let filtered = sub.filtered(|n| n.flags & DIR == 0); // a type filter on a collection keeps the full-path names
    assert_eq!(filtered.find(&t.join("cache/b/blob")).map(|i| filtered.path(i)), Some(t.join("cache/b/blob")));
    std::fs::remove_dir_all(&t).unwrap();
}
