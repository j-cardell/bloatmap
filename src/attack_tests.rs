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
