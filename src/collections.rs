//! Collections: groups of folders/files that mean something to a person ("games", "caches", …),
//! recognised from well-known layouts. Within a collection matches never nest; one item can be in two
//! collections (a Hugging Face cache is both a cache and AI models).
use crate::tree::*;

pub struct Collection {
    pub name: &'static str,
    pub color: u32,
    pub roots: Vec<usize>,
    pub size: u64,
}

const GAMES: usize = 0;
const MODELS: usize = 1;
const BUILD: usize = 2;
const CACHES: usize = 3;
const VMS: usize = 4;
const TRASH: usize = 5;
// Collections that have a matching file type share its color, so a filter's row, pill and treemap agree.
// The rest use colors no file type uses.
const META: [(&str, u32); 6] = [
    ("Games", KINDS[KIND_GAME as usize].1), ("AI models", KINDS[KIND_MODEL as usize].1), ("Build output", 0xE5534B),
    ("Caches", 0xEDEDED), ("Containers & VMs", KINDS[KIND_VM as usize].1), ("Trash", 0x5C5C5C),
];

const GAME_MARKERS: [&str; 4] = ["steam_appid.txt", "UnityPlayer.dll", "UnityPlayer.so", "GameAssembly.dll"];
const MODEL_EXTS: [&str; 6] = ["safetensors", "gguf", "ckpt", "pt", "pth", "onnx"];
const VM_EXTS: [&str; 5] = ["qcow2", "vdi", "vmdk", "vhd", "vhdx"];
const MODEL_DIRS: [&str; 3] = ["models", "checkpoints", "loras"];
const MIN_BIG: u64 = 50 << 20; // smaller "models" folders/files are usually code, not weights

/// Well-known locations, relative to each home folder: the folder itself is one item.
const HOME_ITEMS: [(usize, &str); 9] = [
    (CACHES, ".cache"), (CACHES, ".npm"), (CACHES, ".cargo/registry"), (CACHES, ".gradle/caches"),
    (VMS, ".local/share/containers"), (VMS, ".local/share/docker"), (VMS, ".local/share/gnome-boxes"),
    (VMS, "VirtualBox VMs"), (TRASH, ".local/share/Trash"),
];
/// Relative to each home folder: every folder inside is one item (launchers' default install folders).
const HOME_LIBRARIES: [(usize, &str); 6] = [
    (GAMES, "Games"),                // Lutris, Heroic and most launchers default here
    (GAMES, "Games/Heroic"),         // Heroic installs…
    (GAMES, "Games/Heroic/Prefixes"), // …and its Wine prefixes
    (GAMES, "GOG Games"),            // minigalaxy
    (GAMES, "legendary"),            // legendary (Epic)
    (GAMES, ".config/itch/apps"),    // itch.io app
];
/// System-wide locations, for scans of /.
const SYSTEM_ITEMS: [(usize, &str); 5] = [
    (VMS, "/var/lib/docker"), (VMS, "/var/lib/containers"), (VMS, "/var/lib/libvirt/images"),
    (CACHES, "/var/cache"), (CACHES, "/var/tmp"),
];
/// Launcher folders that sit inside a games library but aren't games themselves.
const NOT_GAMES: [&str; 3] = ["Heroic", "Prefixes", "tools"];

/// Location rules resolved to node indices for one tree.
pub struct Places { items: std::collections::HashMap<usize, usize>, libraries: std::collections::HashMap<usize, usize> }

impl Places {
    /// `homes`: every user's home folder (see `homes()`); only ones inside the scan matter.
    pub fn new(t: &Tree, homes: &[std::path::PathBuf]) -> Places {
        let (mut items, mut libraries) = (std::collections::HashMap::new(), std::collections::HashMap::new());
        for h in homes {
            for (k, rel) in HOME_ITEMS { if let Some(i) = t.find(&h.join(rel)) { items.insert(i, k); } }
            for (k, rel) in HOME_LIBRARIES { if let Some(i) = t.find(&h.join(rel)) { libraries.insert(i, k); } }
        }
        for (k, p) in SYSTEM_ITEMS { if let Some(i) = t.find(std::path::Path::new(p)) { items.insert(i, k); } }
        Places { items, libraries }
    }
}

/// Home folders of real users (uid ≥ 1000) and root, from /etc/passwd, plus $HOME. Links are resolved, as in the scan.
pub fn homes() -> Vec<std::path::PathBuf> {
    let mut v: Vec<std::path::PathBuf> = crate::home().map(Into::into).into_iter().collect();
    for line in std::fs::read_to_string("/etc/passwd").unwrap_or_default().lines() {
        let f: Vec<&str> = line.split(':').collect();
        if let (Some(uid), Some(home)) = (f.get(2).and_then(|u| u.parse::<u32>().ok()), f.get(5))
            && (uid == 0 || (1000..60000).contains(&uid)) {
            let p = crate::backups::real_path(std::path::Path::new(home)); // leaves the folder itself alone: it could be an automount
            v.push(if p.is_symlink() { std::fs::canonicalize(&p).unwrap_or(p) } else { p });
        }
    }
    v.sort();
    v.dedup();
    v
}

fn eq(a: &[u8], b: &str) -> bool { a.eq_ignore_ascii_case(b.as_bytes()) }
fn has_child(t: &Tree, i: usize, name: &str) -> bool { t.children(i).any(|c| t.name_bytes(c) == name.as_bytes()) }
fn ext_in(name: &[u8], exts: &[&str]) -> bool {
    name.iter().rposition(|&b| b == b'.').is_some_and(|d| exts.iter().any(|e| eq(&name[d + 1..], e)))
}

const GRADLE: [&str; 4] = ["build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts"];

/// A Python venv, and nothing else: `python -m venv .` in a project puts one around your own files.
fn is_venv(t: &Tree, i: usize) -> bool {
    const PARTS: [&str; 13] = ["pyvenv.cfg", "bin", "include", "lib", "lib64", "share", "etc", "man", "Scripts", ".gitignore", ".lock", "CACHEDIR.TAG", "activate"];
    has_child(t, i, "pyvenv.cfg") && t.children(i).all(|c| PARTS.iter().any(|p| t.name_bytes(c) == p.as_bytes()))
}

fn dir_matches(t: &Tree, places: &Places, i: usize, k: usize) -> bool {
    if places.items.get(&i) == Some(&k) { return true; }
    let name = t.name_bytes(i);
    let p = t.nodes[i].parent as usize;
    if places.libraries.get(&p) == Some(&k) && !NOT_GAMES.iter().any(|n| name == n.as_bytes()) { return true; }
    let pn = t.name_bytes(p);
    let gpn = if p == 0 { &[][..] } else { t.name_bytes(t.nodes[p].parent as usize) };
    match k {
        GAMES => (eq(pn, "common") && eq(gpn, "steamapps"))                                    // Steam library, any drive, Flatpak too
            || (eq(pn, "steamapps") && ["compatdata", "shadercache", "workshop"].iter().any(|s| eq(name, s)))
            || GAME_MARKERS.iter().any(|m| has_child(t, i, m)),
        MODELS => ((name.starts_with(b"models--") || name.starts_with(b"datasets--")) && eq(pn, "hub")) // Hugging Face cache
            || (MODEL_DIRS.iter().any(|d| eq(name, d)) && t.nodes[i].size >= MIN_BIG),     // Ollama, LM Studio, ComfyUI…
        BUILD => name == b"node_modules"
            || (name == b"target" && has_child(t, i, "CACHEDIR.TAG"))                          // Rust
            || is_venv(t, i)
            || name == b"__pycache__" || name == b".next"
            || (name == b".gradle" && GRADLE.iter().any(|f| has_child(t, p, f)))               // a project's; ~/.gradle also holds settings and passwords
            || (has_child(t, i, "CMakeCache.txt") && !has_child(t, i, "CMakeLists.txt")),      // not "cmake ." in the source folder
        CACHES => has_child(t, i, "CACHEDIR.TAG") && !has_child(t, i, "pyvenv.cfg"),           // the standard cache marker
        TRASH => name.starts_with(b".Trash-"),                                                 // per-drive trash
        _ => false,
    }
}

fn file_matches(t: &Tree, i: usize, k: usize) -> bool {
    let big = t.nodes[i].size >= MIN_BIG;
    match k {
        MODELS => big && ext_in(t.name_bytes(i), &MODEL_EXTS),
        VMS => big && ext_in(t.name_bytes(i), &VM_EXTS),
        _ => false,
    }
}

/// One walk for all collections. `mask` marks collections an ancestor already matched.
pub fn classify(t: &Tree, places: &Places) -> Vec<Collection> {
    let mut roots: Vec<Vec<usize>> = vec![vec![]; META.len()];
    let all = (1u32 << META.len()) - 1;
    // Nothing inside container storage or the trash counts as anything else; a game's "models" folder
    // holds 3D models, not AI weights; build output and caches claim a folder exclusively (uv venvs carry
    // CACHEDIR.TAG, but they're build output).
    let blocks = |k: usize, mask: u32| {
        let has = |c: usize| mask & 1 << c != 0;
        has(VMS) || has(TRASH) || match k {
            MODELS => has(GAMES),
            BUILD => has(CACHES) || has(GAMES),
            CACHES => has(BUILD) || has(GAMES),
            _ => false,
        }
    };
    let mut stack = vec![(0usize, 0u32)];
    while let Some((i, mut mask)) = stack.pop() {
        if i != 0 {
            for (k, r) in roots.iter_mut().enumerate() {
                if mask & 1 << k == 0 && !blocks(k, mask) && dir_matches(t, places, i, k) { r.push(i); mask |= 1 << k; }
            }
        }
        if mask == all || t.nodes[i].flags & SKIPPED != 0 { continue; }
        for c in t.children(i) {
            if t.is_dir(c) { stack.push((c, mask)); continue; }
            for k in [MODELS, VMS] {
                if mask & 1 << k == 0 && !blocks(k, mask) && file_matches(t, c, k) { roots[k].push(c); }
            }
        }
    }
    META.iter().zip(roots).map(|(&(name, color), roots)| Collection {
        name, color, size: roots.iter().map(|&r| t.nodes[r].size).sum(), roots,
    }).collect()
}

/// Files whose extension says nothing ("Other", or a bare ".bin") get their type from where they live:
/// inside a game they're game data, inside a model folder they're model weights (e.g. Hugging Face blobs).
pub fn retype(t: &mut Tree, cols: &[Collection]) {
    // Container layers and disk images are whole OS trees: everything in them is container/VM data.
    let rules = [(GAMES, KIND_GAME, Some(&[KIND_OTHER][..])), (MODELS, KIND_MODEL, Some(&[KIND_OTHER, KIND_BINARY][..])), (VMS, KIND_VM, None)];
    for (k, to, from) in rules {
        let mut stack = cols[k].roots.clone();
        while let Some(i) = stack.pop() {
            if t.is_dir(i) { stack.extend(t.children(i)); } else if from.is_none_or(|f| f.contains(&t.nodes[i].kind)) { t.nodes[i].kind = to; }
        }
    }
    // Git's object store (packs, loose objects, LFS) is the repository's code and history.
    let mut stack = vec![0usize];
    while let Some(i) = stack.pop() {
        if t.nodes[i].flags & SKIPPED != 0 { continue; }
        if t.name_bytes(i) == b".git" {
            let mut sub = vec![i];
            while let Some(j) = sub.pop() {
                if t.is_dir(j) { sub.extend(t.children(j)); } else if t.nodes[j].kind == KIND_OTHER { t.nodes[j].kind = KIND_CODE; }
            }
            continue;
        }
        stack.extend(t.children(i).filter(|&c| t.is_dir(c)));
    }
    t.color_folders();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_collections() {
        let d = std::env::temp_dir().join(format!("bloatmap-coll-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let big = vec![1u8; (MIN_BIG + 1) as usize];
        for p in ["lib/steamapps/common/Crimson Desert/models", "Games/Heroic/Hades", "Games/Heroic/Prefixes/default",
                  "dev/mygame", ".cache/huggingface/hub/models--org--llm", "dev/app/models", "dl",
                  ".local/state/Heroic/logs", "dev/rs/target", "dev/web/node_modules/x/node_modules", ".local/share/Trash/files"] {
            fs::create_dir_all(d.join(p)).unwrap();
        }
        fs::write(d.join("lib/steamapps/common/Crimson Desert/models/hero.bin"), &big).unwrap(); // 3D models, not AI
        fs::write(d.join("dev/mygame/UnityPlayer.so"), b"x").unwrap();
        fs::write(d.join(".cache/huggingface/hub/models--org--llm/w.bin"), &big).unwrap();
        fs::write(d.join("dev/app/models/user.py"), b"class User: pass").unwrap(); // code, not weights
        fs::write(d.join("dl/sdxl.safetensors"), &big).unwrap();
        fs::write(d.join("dl/win.qcow2"), &big).unwrap();
        fs::write(d.join("dev/rs/target/CACHEDIR.TAG"), b"Signature: 8a477f597d28d172789f06886806bc55").unwrap();

        let t = crate::scan::scan(&d, &crate::scan::Progress::default()).unwrap();
        let c = classify(&t, &Places::new(&t, std::slice::from_ref(&d)));
        let names = |k: usize| { let mut v: Vec<String> = c[k].roots.iter().map(|&r| t.name(r)).collect(); v.sort(); v };
        assert_eq!(names(GAMES), ["Crimson Desert", "Hades", "default", "mygame"]);
        assert_eq!(names(MODELS), ["models--org--llm", "sdxl.safetensors"]);
        assert_eq!(names(BUILD), ["node_modules", "target"], "outermost node_modules only");
        assert_eq!(names(CACHES), [".cache"], "target is build output, not a cache");
        assert_eq!(names(VMS), ["win.qcow2"]);
        assert_eq!(names(TRASH), ["Trash"]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn build_output_never_covers_your_own_files() {
        let d = std::env::temp_dir().join(format!("bloatmap-build-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in [".gradle/gradle.properties", ".gradle/caches/CACHEDIR.TAG", "app/build.gradle.kts", "app/.gradle/8.5/x", // settings vs a project's
                  "c-in/CMakeCache.txt", "c-in/CMakeLists.txt", "c-out/build/CMakeCache.txt", // built in the source folder, and beside it
                  "py-in/pyvenv.cfg", "py-in/bin/python", "py-in/CACHEDIR.TAG", "py-in/main.py", "py-out/.venv/pyvenv.cfg", "py-out/.venv/bin/python"] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), "x").unwrap();
        }
        let t = crate::scan::scan(&d, &crate::scan::Progress::default()).unwrap();
        let c = classify(&t, &Places::new(&t, &[]));
        let paths = |k: usize| { let mut v: Vec<_> = c[k].roots.iter().map(|&r| t.path(r)).collect(); v.sort(); v };
        assert_eq!(paths(BUILD), [d.join("app/.gradle"), d.join("c-out/build"), d.join("py-out/.venv")]);
        assert_eq!(paths(CACHES), [d.join(".gradle/caches")]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn home_rules_follow_the_home_folder_not_the_scan_root() {
        let d = std::env::temp_dir().join(format!("bloatmap-homes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let alice = d.join("home/alice");
        for p in [".cache/pip", "Games/Celeste", "projects/.cache"] { fs::create_dir_all(alice.join(p)).unwrap(); }
        fs::write(alice.join(".cache/pip/x"), b"x").unwrap();
        let t = crate::scan::scan(&d, &crate::scan::Progress::default()).unwrap(); // scan above the home folder
        let c = classify(&t, &Places::new(&t, std::slice::from_ref(&alice)));
        let paths = |k: usize| c[k].roots.iter().map(|&r| t.path(r)).collect::<Vec<_>>();
        assert_eq!(paths(CACHES), [alice.join(".cache")], "~/.cache found from a scan of its grandparent; projects/.cache is not it");
        assert_eq!(paths(GAMES), [alice.join("Games/Celeste")]);
        fs::remove_dir_all(&d).unwrap();
    }
}
