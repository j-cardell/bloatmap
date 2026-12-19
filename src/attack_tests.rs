//! Attacks on the file operations, run inside a disposable privileged container that has extra
//! mounts and users set up by packaging/attack.sh. Ignored by `cargo test`; each one asserts the
//! safe outcome, so a failure is a hole.
use super::*;
use std::os::unix::fs::MetadataExt;

fn read(p: &str) -> String { std::fs::read_to_string(p).unwrap_or_else(|e| format!("<{e}>")) }
fn exists(p: &str) -> bool { std::fs::symlink_metadata(p).is_ok() }
fn show<T>(r: &Result<T>) { println!("    op result: {}", match r { Ok(_) => "ok".into(), Err(e) => format!("refused: {}", e.msg) }); }

#[test] #[ignore]
fn delete_folder_with_a_drive_mounted_inside() {
    let r = delete(Path::new("/data/victim")); show(&r);
    assert_eq!(read("/data/victim/mnt/precious"), "precious", "deleted files on the drive mounted inside");
}

#[test] #[ignore]
fn delete_bind_mount_on_the_same_drive() {
    let r = delete(Path::new("/data/bindview")); show(&r);
    assert_eq!(read("/data/src/precious"), "precious", "deleted the bind mount's source");
}

#[test] #[ignore]
fn trash_bind_mount_on_the_same_drive() {
    let r = trash(Path::new("/data/bindview2")); show(&r);
    assert!(r.is_err(), "trashed a mount point");
    assert_eq!(read("/data/src2/precious"), "precious");
}

#[test] #[ignore]
fn delete_a_mount_point_directly() {
    let r = delete(Path::new("/mnt/small")); show(&r);
    assert!(r.is_err());
}

#[test] #[ignore]
fn move_folder_with_a_drive_mounted_inside_to_another_drive() {
    let r = move_into(Path::new("/data/victim2"), Path::new("/mnt/small")); show(&r);
    assert_eq!(read("/data/victim2/mnt/precious"), "precious", "deleted files on the drive mounted inside");
}

#[test] #[ignore]
fn move_to_a_drive_that_fills_up() {
    let r = move_into(Path::new("/data/big"), Path::new("/mnt/small")); show(&r);
    assert!(r.is_err());
    assert_eq!(std::fs::metadata("/data/big/blob").map(|m| m.len()).unwrap_or(0), 3 << 20, "original damaged");
    assert!(!exists("/mnt/small/big"), "partial copy left behind");
}

#[test] #[ignore]
fn root_copy_of_a_users_setuid_program() {
    let r = copy_into(Path::new("/data/alice/tool"), Path::new("/data/rootdest")); show(&r);
    let md = std::fs::symlink_metadata("/data/rootdest/tool").unwrap();
    println!("    copy: uid {} mode {:o}", md.uid(), md.mode() & 0o7777);
    assert!(!(md.uid() == 0 && md.mode() & 0o6000 != 0), "made a root-owned setuid copy of alice's program");
}

#[test] #[ignore]
fn root_move_to_another_drive_keeps_the_owner() {
    let r = move_into(Path::new("/data/alice/docs"), Path::new("/mnt/small")); show(&r);
    let (d, f) = (std::fs::metadata("/mnt/small/docs").unwrap(), std::fs::metadata("/mnt/small/docs/f").unwrap());
    println!("    owners after move: folder {} file {}", d.uid(), f.uid());
    assert!(d.uid() == 1000 && f.uid() == 1000, "alice's files now belong to root");
}

#[test] #[ignore]
fn trash_into_a_trash_folder_another_user_made() {
    // run as alice; mallory pre-created /mnt/shared/.Trash-1000 (mode 777)
    let r = trash(Path::new("/mnt/shared/alice-secret")); show(&r);
    assert!(!exists("/mnt/shared/.Trash-1000/files/alice-secret"), "alice's file went into mallory's folder");
}

#[test] #[ignore]
fn root_trash_through_a_symlinked_trash_folder() {
    // run as root; mallory made /mnt/shared/.Trash-0 -> /etc
    let r = trash(Path::new("/mnt/shared/rootfile")); show(&r);
    assert!(!exists("/etc/files") && !exists("/etc/info"), "wrote into /etc through mallory's symlink");
}

#[test] #[ignore]
fn restore_from_a_folder_laid_out_like_a_trash() {
    // A downloaded folder with files/ + info/*.trashinfo pointing at a spot on the same drive.
    for f in ["innocent.txt", "notes.txt"] {
        let found = crate::trash::item(&Path::new("/data/download/files").join(f));
        println!("    {f}: offered Restore: {}", found.is_some());
        if let Some((item, info)) = found { let r = undo(Undo::Restore { item, info }); show(&r); }
    }
    assert!(!exists("/data/rootdest/cron-evil") && !exists("/data/rootdest/notes-evil"), "restored a planted file");
}

#[test] #[ignore]
fn restore_from_a_drive_trash_with_dot_dot() {
    // A real-looking drive trash whose .trashinfo climbs out with ../
    let (item, info) = crate::trash::item(Path::new("/data/.Trash-0/files/y")).expect("a drive trash");
    let r = undo(Undo::Restore { item, info }); show(&r);
    assert!(r.is_err() && !exists("/data/rootdest/y-evil"), "restored through ..");
}

#[test] #[ignore]
fn normal_trash_and_restore_still_work() {
    // Same drive as the home trash, and a drive with its own trash.
    for p in ["/root/ordinary", "/mnt/small/ordinary"] {
        let (_, u) = trash(Path::new(p)).map_err(|e| e.msg).unwrap();
        assert!(!exists(p));
        undo(u).map_err(|e| e.msg).unwrap();
        assert_eq!(read(p), "ordinary\n");
    }
    let (c, _) = move_into(Path::new("/root/ordinary"), Path::new("/mnt/small/sub")).map_err(|e| e.msg).unwrap();
    println!("    moved to {}", c.added[0].display());
    copy_into(Path::new("/mnt/small/sub"), Path::new("/root")).map_err(|e| e.msg).unwrap();
    assert_eq!(read("/root/sub/ordinary"), "ordinary\n");
    delete(Path::new("/root/sub")).map_err(|e| e.msg).unwrap();
    assert!(!exists("/root/sub"));
}

#[test] #[ignore]
fn copy_a_folder_into_itself_through_a_symlink() {
    let r = copy_into(Path::new("/data/loop/a"), Path::new("/data/loopdest")); show(&r);
    assert!(r.is_err() && !exists("/data/loop/a/sub/a"), "copied a folder into itself");
}

#[test] #[ignore]
fn rename_with_sneaky_names() {
    for n in ["../escape", "a/b", "..", ".", "", "x\0y"] {
        assert!(rename(Path::new("/data/plain"), n).is_err(), "accepted {n:?}");
    }
    assert_eq!(read("/data/plain"), "plain\n");
}

/// Like another user racing us: atomically swap the names `a` and `b` (in the folder `dir()` returns)
/// over and over until the returned guard is dropped.
struct Swapper(std::sync::Arc<std::sync::atomic::AtomicBool>, Option<std::thread::JoinHandle<u64>>);
fn swap_forever(dir: impl Fn() -> PathBuf + Send + 'static, a: &'static str, b: &'static str) -> Swapper {
    use std::sync::atomic::Ordering::Relaxed;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = stop.clone();
    Swapper(stop, Some(std::thread::spawn(move || {
        let mut n = 0;
        while !s.load(Relaxed) {
            let d = dir();
            use rustix::fs::{renameat_with, RenameFlags, CWD};
            if renameat_with(CWD, d.join(a), CWD, d.join(b), RenameFlags::EXCHANGE).is_ok() { n += 1; }
        }
        n
    })))
}
impl Drop for Swapper {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        println!("    swaps: {}", self.1.take().unwrap().join().unwrap());
    }
}
fn holds_secret(dir: &Path) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let t = e.file_type().ok()?;
        if t.is_dir() { if let Some(p) = holds_secret(&e.path()) { return Some(p); } }
        else if t.is_file() && std::fs::read(e.path()).is_ok_and(|b| b.starts_with(b"SECRET")) { return Some(e.path()); }
    }
    None
}

#[test] #[ignore]
fn copy_while_the_source_is_swapped_for_symlinks() {
    // /data/race/src/{sub,f} are real; {subbait,fbait} are symlinks into /data/secret.
    let (mut ok, mut refused) = (0, 0);
    {
        let _s1 = swap_forever(|| "/data/race/src".into(), "sub", "subbait");
        let _s2 = swap_forever(|| "/data/race/src".into(), "f", "fbait");
        for k in 0..400 {
            let out = PathBuf::from(format!("/data/race/out{k}"));
            std::fs::create_dir_all(&out).unwrap();
            if copy_into(Path::new("/data/race/src"), &out).is_ok() { ok += 1 } else { refused += 1 }
        }
    }
    println!("    copies: {ok} done, {refused} refused");
    let leak = (0..400).find_map(|k| holds_secret(Path::new(&format!("/data/race/out{k}"))));
    assert!(leak.is_none(), "copied the secret through a swapped-in symlink: {leak:?}");
}

#[test] #[ignore]
fn copy_while_the_destination_is_swapped_for_a_symlink() {
    // While we copy into /data/drop<k>/, the new src/ folder gets swapped with evil -> /data/target.
    let k = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let kk = k.clone();
    {
        let _s = swap_forever(move || format!("/data/drop{}", kk.load(std::sync::atomic::Ordering::Relaxed)).into(), "src", "evil");
        for i in 0..400 {
            let d = PathBuf::from(format!("/data/drop{i}"));
            std::fs::create_dir_all(&d).unwrap();
            std::os::unix::fs::symlink("/data/target", d.join("evil")).unwrap();
            k.store(i, std::sync::atomic::Ordering::Relaxed);
            let _ = copy_into(Path::new("/data/race/src"), &d);
        }
    }
    let n = std::fs::read_dir("/data/target").unwrap().count();
    assert_eq!(n, 0, "wrote {n} entries into /data/target through the swapped-in symlink");
}
