mod actions;
mod app;
mod backups;
mod collections;
mod dupes;
mod frees;
mod layout;
mod ops;
mod render;
mod scan;
mod settings;
mod theme;
mod trash;
mod tree;
mod updates;

use std::path::PathBuf;

/// Where tests that care about the filesystem make their files: `$BM_TESTDIR` (fs-matrix.sh points it at
/// each filesystem in turn), or `target/` on the repo's drive.
#[cfg(test)]
pub fn test_dir(name: &str) -> PathBuf {
    std::env::var_os("BM_TESTDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join(format!("{name}-{}", std::process::id()))
}

/// Scanning and copying recurse once per folder level, so a very deep tree needs a deep stack. 64 MiB
/// (reserved, only touched as it's used) covers ~40k levels of scanning; shortcut: deeper than that still
/// overflows, but no real filesystem is.
pub const DEEP_STACK: usize = 64 << 20;

/// They also keep a folder or three open per level, and the usual limit is 1024 open files. Returns the limit
/// there was, which the programs we start get back: some can't deal with a higher one.
pub fn raise_open_files() -> rustix::process::Rlimit {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    let was = getrlimit(Resource::Nofile);
    let _ = setrlimit(Resource::Nofile, Rlimit { current: was.maximum, ..was });
    was
}

/// Your home folder with links on the way resolved (`/home` -> `/var/home`), so that paths in it are the ones a
/// scan finds. None without a usable $HOME.
pub fn home() -> Option<&'static std::path::Path> {
    static HOME: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let h = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute())?;
        let p = h.clone();
        Some(app::within(move || std::fs::canonicalize(p)).and_then(Result::ok).unwrap_or(h))
    }).as_deref()
}

fn main() -> eframe::Result {
    let _ = actions::OPEN_FILES.set(raise_open_files());
    // An AppImage runtime sets these. Keep the file's path for root mode, and don't pass
    // them on to the file manager, terminal and other programs we start.
    // Only if it's ours: a program started from some other AppImage inherits that one's, and root would run it.
    let unpacked = std::env::current_exe().ok().and_then(|exe| unpacked_in(std::env::var_os("APPDIR")?.into(), &exe));
    if unpacked.is_some() && let Some(a) = std::env::var_os("APPIMAGE") { let _ = actions::APPIMAGE.set(a); }
    let extracted = unpacked.filter(|d| own_extraction(d));
    for k in ["APPIMAGE", "APPDIR", "ARGV0", "OWD", "APPIMAGE_EXTRACT_AND_RUN"] {
        // SAFETY: first thing in main, before any other thread exists.
        unsafe { std::env::remove_var(k) }
    }
    let _ = rayon::ThreadPoolBuilder::new().stack_size(DEEP_STACK).build_global(); // they scan sibling folders in parallel
    // `bloatmap --as-root delete PATH` and friends: one operation, run by pkexec after a password (actions::as_root).
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    let network = args.first().is_some_and(|a| a == ops::NETWORK_FLAG);
    if network { args.remove(0); ops::NETWORK_CHANGES.store(true, std::sync::atomic::Ordering::Relaxed); }
    if let Some(list) = ops::AsRoot::parse_all(&args) {
        let r = std::thread::Builder::new().stack_size(DEEP_STACK).spawn(move || {
            actions::tell(actions::STARTED);
            ops::AsRoot::run_all(&list, || actions::tell(actions::DONE))
        }).unwrap().join().unwrap();
        if let Some(d) = &extracted { let _ = std::fs::remove_dir_all(d); }
        if let Err(e) = r { eprintln!("{}", e.msg); std::process::exit(if e.partial { 3 } else { 2 }); }
        return Ok(());
    }
    // Never on to the window: it would open as root, on a folder called --as-root.
    if network || args.first().is_some_and(|a| a == "--as-root") { eprintln!("--as-root: not a list of operations"); std::process::exit(2); }
    let arg = std::env::args_os().nth(1).map(PathBuf::from);
    let last = settings::load();
    let last = last.last_folder.filter(|p| {
        let p = p.clone();
        last.reopen_last && app::within(move || p.is_dir()) != Some(false) // not answering: open the window, where the scan can be cancelled
    });
    let root = arg.or(last).or_else(|| home().map(PathBuf::from)).unwrap_or_else(|| "/".into());
    // Headless timing: `bloatmap --bench PATH` scans and prints, no window.
    if root.as_os_str() == "--bench" {
        let path = std::env::args_os().nth(2).map(PathBuf::from).expect("--bench PATH");
        let t = std::time::Instant::now();
        let tree = std::thread::Builder::new().stack_size(DEEP_STACK).spawn(move || scan::scan(&path, &scan::Progress::default()))
            .unwrap().join().unwrap().expect("scan");
        println!("{} nodes, {} bytes in {:.3}s", tree.nodes.len(), tree.nodes[0].size, t.elapsed().as_secs_f64());
        let t = std::time::Instant::now();
        let l = layout::compute(&tree, [1600.0, 1000.0], [0.0, 0.0, 1600.0, 1000.0], [1.6, 1.4], 0);
        let t2 = std::time::Instant::now();
        for c in collections::classify(&tree, &collections::Places::new(&tree, &collections::homes())) {
            println!("{}: {} items, {} bytes ({:.3}s)", c.name, c.roots.len(), c.size, t2.elapsed().as_secs_f64());
            let mut r = c.roots.clone();
            r.sort_by_key(|&i| std::cmp::Reverse(tree.nodes[i].size));
            for &i in r.iter().take(12) { println!("   {:>8.1} GB  {}", tree.nodes[i].size as f64 / 1e9, tree.path(i).display()); }
        }
        let c = collections::classify(&tree, &collections::Places::new(&tree, &collections::homes()));
        let t3 = std::time::Instant::now();
        let sub = tree.subset(&c[0].roots);
        let t4 = std::time::Instant::now();
        let v = tree.filtered(|n| n.kind == 0);
        println!("video filter: {} nodes, {} bytes in {:.3}s", v.nodes.len(), v.nodes[0].size, t4.elapsed().as_secs_f64());
        println!("games subset: {} nodes in {:.3}s", sub.nodes.len(), t3.elapsed().as_secs_f64());
        println!("layout {:.3}s, {} instances ({} MB)", t.elapsed().as_secs_f64(), l.instances.len(), (l.instances.len() * std::mem::size_of::<render::Instance>()) >> 20);
        return Ok(());
    }

    // Not answering, or not there: still a full path, because root starts in another folder.
    let r = root.clone();
    let root = app::within(move || std::fs::canonicalize(r)).and_then(Result::ok)
        .unwrap_or_else(|| std::path::absolute(&root).unwrap_or(root));

    // In the taskbar and Alt+Tab too, the root window mustn't look like yours.
    let title = if rustix::process::geteuid().is_root() { "bloatmap (ROOT)" } else { "bloatmap" };
    let opts = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default().with_inner_size([1600.0, 1000.0]).with_title(title).with_app_id("bloatmap")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/bloatmap.png")).expect("icon")),
        ..Default::default()
    };
    let r = eframe::run_native("bloatmap", opts, Box::new(move |cc| Ok(Box::new(app::App::new(cc, root)))));
    if let Some(d) = extracted { let _ = std::fs::remove_dir_all(d); }
    r
}

/// The AppImage runtime's extract-and-run mode (used for root, and where FUSE is missing) unpacks to
/// $TMPDIR/appimage_extracted_<hash> and never removes it; as root that leaves a root-owned copy in /tmp.
/// `dir` is the AppImage folder we're running from, so it's ours to delete.
fn own_extraction(dir: &std::path::Path) -> bool {
    dir.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b"appimage_extracted_"))
}

/// The folder an AppImage runtime says it unpacked or mounted itself in (`$APPDIR`), if `exe` is in there.
fn unpacked_in(appdir: PathBuf, exe: &std::path::Path) -> Option<PathBuf> {
    std::fs::canonicalize(appdir).ok().filter(|d| d.parent().is_some() && exe.starts_with(d))
}

#[test]
fn another_programs_appimage_is_not_ours() {
    let t = test_dir("appdir");
    std::fs::create_dir_all(t.join("other")).unwrap();
    let t = std::fs::canonicalize(t).unwrap();
    assert_eq!(unpacked_in(t.join("other/.."), &t.join("usr/bin/bloatmap")), Some(t.clone()));
    assert_eq!(unpacked_in(t.join("other"), &t.join("usr/bin/bloatmap")), None, "inherited from another AppImage");
    assert_eq!(unpacked_in(t.join("gone"), &t.join("gone/bloatmap")), None);
    assert_eq!(unpacked_in("/".into(), &t.join("bloatmap")), None);
    std::fs::remove_dir_all(&t).unwrap();
}
