//! Attacks on the file operations, run inside a disposable privileged container that has extra
//! mounts and users set up by packaging/attack.sh. Ignored by `cargo test`; each one asserts the
//! safe outcome, so a failure is a hole.
use super::*;
use std::os::unix::fs::MetadataExt;

/// These tests delete, move and overwrite fixed paths (/data, /mnt, /root). attack.sh and fs-matrix.sh make
/// this folder in their container or VM; a real computer doesn't have it. First line of every one of them.
fn throwaway_only() {
    assert!(Path::new("/bloatmap-throwaway").is_dir(), "refusing to run outside a throwaway container or VM: use packaging/attack.sh or packaging/fs-matrix.sh");
}

/// Not ignored: `cargo test` checks that nobody forgets it.
#[test]
fn every_attack_test_refuses_a_real_computer() {
    let tests: Vec<&str> = include_str!("attack_tests.rs").split("#[ignore]\n").skip(1).collect();
    assert!(tests.len() > 30, "found only {}", tests.len());
    for t in tests {
        let (name, body) = t.split_once('{').unwrap();
        assert!(body.trim_start().starts_with("throwaway_only();"), "{} doesn't start with throwaway_only()", name.trim());
    }
}

fn read(p: &str) -> String { std::fs::read_to_string(p).unwrap_or_else(|e| format!("<{e}>")) }
fn exists(p: &str) -> bool { std::fs::symlink_metadata(p).is_ok() }
fn show<T>(r: &Result<T>) { println!("    op result: {}", match r { Ok(_) => "ok".into(), Err(e) => format!("refused: {}", e.msg) }); }

#[test] #[ignore]
fn delete_folder_with_a_drive_mounted_inside() {
    throwaway_only();
    let r = delete(Path::new("/data/victim")); show(&r);
    assert_eq!(read("/data/victim/mnt/precious"), "precious", "deleted files on the drive mounted inside");
}

/// The kernel allows renaming a folder with a drive mounted in it. In the trash, emptying it would empty the drive.
#[test] #[ignore]
fn a_folder_with_a_drive_mounted_inside_stays_put() {
    throwaway_only();
    let p = Path::new("/data/victim");
    for (how, r) in [("trash", trash(p).map(|_| ())), ("rename", rename(p, "x").map(|_| ())), ("move", move_into(p, Path::new("/data/rootdest")).map(|_| ()))] {
        show(&r);
        assert!(r.is_err_and(|e| e.msg.contains("/data/victim/mnt") && !e.partial), "{how}");
        assert_eq!(read("/data/victim/mnt/precious"), "precious", "{how}");
    }
}

#[test] #[ignore]
fn delete_bind_mount_on_the_same_drive() {
    throwaway_only();
    let r = delete(Path::new("/data/bindview")); show(&r);
    assert_eq!(read("/data/src/precious"), "precious", "deleted the bind mount's source");
}

/// Kernels before 5.8 don't give mount ids: a bind mount on the same drive looks like any folder.
#[test] #[ignore]
fn bind_mounts_are_safe_on_an_old_kernel() {
    throwaway_only();
    OLD_KERNEL.set(true);
    for (how, r) in [("delete", delete(Path::new("/data/bindview")).map(|_| ())), ("move", move_into(Path::new("/data/bindview"), Path::new("/mnt/small")).map(|_| ())),
        ("delete what it's in", delete(Path::new("/data/holdsbind")).map(|_| ())), ("move what it's in", move_into(Path::new("/data/holdsbind"), Path::new("/mnt/small")).map(|_| ()))] {
        show(&r);
        assert!(r.is_err_and(|e| e.msg.contains("mount") && !e.partial), "{how}");
        assert_eq!(read("/data/src/precious"), "precious", "{how}");
    }
}

#[test] #[ignore]
fn trash_bind_mount_on_the_same_drive() {
    throwaway_only();
    let r = trash(Path::new("/data/bindview2")); show(&r);
    assert!(r.is_err(), "trashed a mount point");
    assert_eq!(read("/data/src2/precious"), "precious");
}

#[test] #[ignore]
fn delete_a_mount_point_directly() {
    throwaway_only();
    let r = delete(Path::new("/mnt/small")); show(&r);
    assert!(r.is_err_and(|e| e.msg.contains("separate mount")));
    assert_eq!(read("/mnt/small/ordinary"), "ordinary\n", "emptied the drive");
}

#[test] #[ignore]
fn move_folder_with_a_drive_mounted_inside_to_another_drive() {
    throwaway_only();
    let r = move_into(Path::new("/data/victim2"), Path::new("/mnt/small")); show(&r);
    assert_eq!(read("/data/victim2/mnt/precious"), "precious", "deleted files on the drive mounted inside");
}

#[test] #[ignore]
fn move_to_a_drive_that_fills_up() {
    throwaway_only();
    let r = move_into(Path::new("/data/big"), Path::new("/mnt/small")); show(&r);
    assert!(r.is_err());
    assert_eq!(std::fs::metadata("/data/big/blob").map(|m| m.len()).unwrap_or(0), 3 << 20, "original damaged");
    assert!(!exists("/mnt/small/big"), "partial copy left behind");
    // Past the check that refused that (another program can fill the drive while we copy).
    let e = copy_new(Path::new("/data/big"), Path::new("/mnt/small/big"), true).unwrap_err();
    println!("    op result: {}", e.msg);
    assert!(e.msg.contains("No space left") && !e.partial, "{}", e.msg);
    let left: Vec<_> = std::fs::read_dir("/mnt/small").unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().contains("big") || n.to_string_lossy().contains("bloatmap")).collect();
    assert!(left.is_empty(), "left behind: {left:?}");
    assert!(copy_into(Path::new("/mnt/small/ordinary"), Path::new("/mnt/small/sub")).is_ok(), "the space is back");
    std::fs::remove_file("/mnt/small/sub/ordinary").unwrap();
}

#[test] #[ignore]
fn root_copy_of_a_users_setuid_program() {
    throwaway_only();
    let r = copy_into(Path::new("/data/alice/tool"), Path::new("/data/rootdest")); show(&r);
    let md = std::fs::symlink_metadata("/data/rootdest/tool").unwrap();
    println!("    copy: uid {} mode {:o}", md.uid(), md.mode() & 0o7777);
    assert!(!(md.uid() == 0 && md.mode() & 0o6000 != 0), "made a root-owned setuid copy of alice's program");
}

/// A program that runs as root by itself: a move keeps that, a second copy doesn't get it, and from a drive where
/// the system ignores it (a USB stick) it's gone for good.
#[test] #[ignore]
fn setuid_programs_dont_gain_power() {
    throwaway_only();
    let mode = |p: &str| std::fs::metadata(p).unwrap().mode() & 0o7777;
    std::fs::create_dir_all("/mnt/shared/plain").unwrap();
    for (from, moves, want) in [("/mnt/stick/tool", false, 0o755), ("/mnt/stick/tool", true, 0o755), ("/mnt/small/su-tool", false, 0o755), ("/mnt/small/su-tool", true, 0o4755)] {
        let r = if moves { move_into(Path::new(from), Path::new("/mnt/shared/plain")).map(|_| ()) } else { copy_into(Path::new(from), Path::new("/mnt/shared/plain")).map(|_| ()) };
        show(&r);
        let to = format!("/mnt/shared/plain/{}", from.rsplit('/').next().unwrap());
        assert_eq!(mode(&to), want, "{from}, moved: {moves}: {:o}", mode(&to));
        std::fs::remove_file(&to).unwrap();
    }
}

/// Also as root, and also asked for by hand.
#[test] #[ignore]
fn system_and_home_folders_stay_put() {
    throwaway_only();
    std::fs::create_dir_all("/srv").unwrap();
    // Ones nothing here needs, in case it does go through.
    for p in ["/srv", "/home/mallory", "/home/corp", "/home", "/var/spool", "/usr/lib/x86_64-linux-gnu"] {
        let q = Path::new(p);
        for (how, r) in [("trash", trash(q).map(|_| ())), ("rename", rename(q, "x").map(|_| ())), ("move", move_into(q, Path::new("/data")).map(|_| ())), ("delete", delete(q).map(|_| ())),
            ("delete by hand", AsRoot::run_all(&[AsRoot::Delete(q.into())], || ())), ("move by hand", AsRoot::run_all(&[AsRoot::Move(q.into(), "/data".into())], || ()))] {
            assert!(r.is_err_and(|e| e.msg.contains("not even as root") && !e.partial), "{how} {p}");
            assert!(exists(p), "{how} {p}");
        }
    }
    std::fs::write("/home/mallory/f", "f").unwrap();
    delete(Path::new("/home/mallory/f")).map_err(|e| e.msg).expect("what's inside isn't protected");
}

/// A FAT stick mounted for everyone (as from /etc/fstab): files on it belong to root whoever makes them.
#[test] #[ignore]
fn copy_to_a_drive_where_nothing_is_yours() {
    throwaway_only();
    let (from, to) = (PathBuf::from(std::env::var("BM_DIR").unwrap()), PathBuf::from(std::env::var("BM_DEST").unwrap()));
    std::fs::create_dir_all(from.join("d")).unwrap();
    std::fs::write(from.join("d/f"), "contents").unwrap();
    copy_into(&from.join("d"), &to).map_err(|e| e.msg).unwrap();
    assert_ne!(std::fs::metadata(to.join("d/f")).unwrap().uid(), rustix::process::geteuid().as_raw(), "not the drive this is about");
    assert_eq!(std::fs::read(to.join("d/f")).unwrap(), b"contents");
    move_into(&from.join("d/f"), &to).map_err(|e| e.msg).unwrap();
    assert!(!from.join("d/f").exists() && to.join("f").exists());
}

/// A NAS shows a drive of its own inside a share as a plain folder, until something looks into it.
#[test] #[ignore]
fn a_drive_inside_a_share_stays() {
    throwaway_only();
    let [share, server, other] = ["BM_DIR", "BM_SERVER", "BM_OTHER"].map(|v| PathBuf::from(std::env::var(v).unwrap()));
    let (p, inner) = (share.join("media"), share.join("media/inner"));
    let ops: [(&str, &dyn Fn() -> Result<()>); 5] = [("delete", &|| delete(&p).map(|_| ())), ("trash", &|| trash(&p).map(|_| ())), ("rename", &|| rename(&p, "x").map(|_| ())),
        ("move", &|| move_into(&p, &other).map(|_| ())), ("second half of a move", &|| nothing_protected_inside(&p, true))];
    for (how, op) in ops {
        assert!(!mount_points().map_err(|e| e.msg).unwrap().contains(&inner), "{how}: it's mounted already, so this shows nothing");
        let r = op(); show(&r);
        assert_eq!(std::fs::read_to_string(server.join("media/inner/f")).unwrap_or_default(), "precious", "{how} went through to the drive inside");
        assert!(r.is_err_and(|e| e.msg.contains("media/inner") && !e.partial), "{how}");
        assert!(std::process::Command::new("umount").arg(&inner).status().unwrap().success());
    }
}

/// While root copies a folder of mallory's, mallory keeps swapping a file of theirs with one of root's, and a
/// link likewise. Whatever comes out, contents and owner belong together.
#[test] #[ignore]
fn a_swapped_file_keeps_its_own_owner() {
    throwaway_only();
    use std::os::unix::fs::{chown, symlink, PermissionsExt};
    let d = PathBuf::from("/data/owners");
    std::fs::create_dir_all(&d).unwrap();
    for (n, uid, mode) in [("root", 0, 0o600), ("mallory", 1001, 0o4755)] {
        std::fs::write(d.join(n), n).unwrap();
        chown(d.join(n), Some(uid), Some(uid)).unwrap();
        std::fs::set_permissions(d.join(n), std::fs::Permissions::from_mode(mode)).unwrap();
        symlink(n, d.join(format!("{n}-link"))).unwrap();
        std::os::unix::fs::lchown(d.join(format!("{n}-link")), Some(uid), Some(uid)).unwrap();
    }
    let (a, b) = (d.clone(), d.clone());
    let files = swap_forever(move || Some((a.join("root"), a.join("mallory"))));
    let links = swap_forever(move || Some((b.join("root-link"), b.join("mallory-link"))));
    let mut wrong = None;
    for i in 0..3000 {
        let out = PathBuf::from("/mnt/shared/owners");
        std::fs::create_dir_all(&out).unwrap();
        let _ = copy_into(&d, &out);
        for e in std::fs::read_dir(out.join("owners")).into_iter().flatten().flatten() {
            let (p, m) = (e.path(), e.metadata().unwrap());
            let whose = if m.is_symlink() { std::fs::read_link(&p).unwrap().display().to_string() } else { read(p.to_str().unwrap()) };
            if m.uid() != if whose == "root" { 0 } else { 1001 } { wrong.get_or_insert(format!("copy {i}: {whose}'s {} belongs to {}", if m.is_symlink() { "link" } else { "contents" }, m.uid())); }
        }
        std::fs::remove_dir_all(&out).unwrap();
    }
    let swaps = (files.stop(), links.stop());
    println!("    swaps: {swaps:?}");
    assert!(swaps.0 > 0 && swaps.1 > 0, "the race never happened");
    assert_eq!(wrong, None);
    std::fs::remove_dir_all(&d).unwrap();
}

/// Another computer saves a file on a network share while it's being moved off it, and after it was moved there.
/// `BM_SERVER` is `BM_DIR` as the server sees it; what's written there is news to this computer.
#[test] #[ignore]
fn edits_by_another_computer_are_noticed() {
    throwaway_only();
    let [share, server, other] = ["BM_DIR", "BM_SERVER", "BM_OTHER"].map(|v| PathBuf::from(std::env::var(v).unwrap()));
    std::fs::write(share.join("moved"), "old").unwrap();
    let copied = copy_new(&share.join("moved"), &other.join("moved"), true).map_err(|e| e.msg).unwrap();
    std::fs::write(server.join("moved"), "a newer version").unwrap();
    let r = finish_move(&share.join("moved"), &other.join("moved"), &copied);
    assert!(r.is_err_and(|e| e.msg.contains("changed meanwhile")), "the move didn't notice");
    assert_eq!(std::fs::read_to_string(server.join("moved")).unwrap(), "a newer version");

    // One that appears there after we saw that the name was free isn't overwritten.
    assert!(!is_there(&share.join("theirs")).unwrap());
    std::fs::write(share.join("ours"), "ours").unwrap();
    std::fs::write(server.join("theirs"), "theirs").unwrap();
    let r = rename_noreplace(&share.join("ours"), &share.join("theirs"));
    assert_eq!(std::fs::read_to_string(server.join("theirs")).unwrap(), "theirs", "overwrote another computer's file");
    assert!(r.is_err_and(|e| e.kind() == ErrorKind::AlreadyExists));

    std::fs::write(other.join("undone"), "old").unwrap();
    let (_, u) = move_into(&other.join("undone"), &share).map_err(|e| e.msg).unwrap();
    std::fs::write(server.join("undone"), "a newer version").unwrap();
    assert!(undo(u).is_err_and(|e| e.msg.contains("changed since")), "undo didn't notice");
    assert_eq!(std::fs::read_to_string(server.join("undone")).unwrap(), "a newer version");
}

/// Ctrl+Z after the drive something came from was unmounted: not into the empty folder it was mounted on.
#[test] #[ignore]
fn undo_after_the_drive_is_gone() {
    throwaway_only();
    let sh = |c: &str| assert!(std::process::Command::new("sh").args(["-c", c]).status().unwrap().success(), "{c}");
    sh("mkdir -p /mnt/pulled /data/kept && mount -t tmpfs tmpfs /mnt/pulled && mkdir /mnt/pulled/docs && echo a > /mnt/pulled/top && echo b > /mnt/pulled/docs/f");
    for (f, was) in [("top", "/mnt/pulled/top"), ("f", "/mnt/pulled/docs/f")] {
        let (_, u) = move_into(Path::new(was), Path::new("/data/kept")).map_err(|e| e.msg).unwrap();
        sh("mkdir -p /mnt/aside && mount --move /mnt/pulled /mnt/aside");
        let (_, e, left) = undo_some(u);
        let e = e.expect("put it in the empty mount folder"); println!("    refused: {}", e.msg);
        assert!(e.msg.contains("isn't mounted at /mnt/pulled") && !e.partial);
        assert_eq!(std::fs::read_dir("/mnt/pulled").unwrap().count(), 0, "something was put in the empty folder");
        assert!(Path::new("/data/kept").join(f).exists());
        sh("mount --move /mnt/aside /mnt/pulled"); // back again: then it works
        undo(left.expect("can be tried again")).map_err(|e| e.msg).unwrap();
        assert!(exists(was));
    }
    sh("umount /mnt/pulled");
}

/// `chattr +i` somewhere in a folder: nothing in it goes, and root isn't asked for help that it can't give.
#[test] #[ignore]
fn locked_files_stop_a_delete_before_it_starts() {
    throwaway_only();
    let (d, other) = (PathBuf::from(std::env::var("BM_DIR").unwrap()), PathBuf::from(std::env::var("BM_OTHER").unwrap()));
    std::fs::create_dir_all(d.join("dir/sub")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    for i in 0..50 { std::fs::write(d.join(format!("dir/sub/f{i}")), "x").unwrap(); }
    let chattr = |how: &str, p: &str| assert!(std::process::Command::new("chattr").arg(how).arg(d.join(p)).status().unwrap().success());
    let count = || std::fs::read_dir(d.join("dir/sub")).unwrap().count();
    let no = |what: &str, r: Result<()>| { let e = r.expect_err(what); println!("    {what}: {}", e.msg); assert!(e.msg.contains("is locked") && !e.msg.contains("/proc/") && !e.denied && !e.partial && count() == 50, "{what}: {}", e.msg); };
    for (on, off, p) in [("+i", "-i", "dir/sub/f30"), ("+a", "-a", "dir/sub/f7"), ("+i", "-i", "dir/sub"), ("+i", "-i", "dir")] {
        chattr(on, p);
        no("delete", delete(&d.join("dir")).map(|_| ()));
        no("move to another drive", move_into(&d.join("dir"), &other).map(|_| ()));
        no("rename it", rename(&d.join(p), "x").map(|_| ()));
        assert!(!other.join("dir").exists());
        chattr(off, p);
    }
    chattr("+i", "dir/sub");
    no("trash something in a locked folder", trash(&d.join("dir/sub/f1")).map(|_| ()));
    chattr("-i", "dir/sub");
    delete(&d.join("dir")).map_err(|e| e.msg).unwrap();
}

/// The first backup `btrfs send` makes isn't a snapshot of anything on that drive.
#[test] #[ignore]
fn btrfs_received_backups_are_locked() {
    throwaway_only();
    let b = PathBuf::from(std::env::var("BM_DIR").unwrap());
    let got = b.join("got/first");
    for r in [delete(&got.join("data")).map(|_| ()), rename(&b.join("got"), "x").map(|_| ()), rename(&got.join("data"), "x").map(|_| ())] {
        let e = r.expect_err("changed a received backup"); println!("    refused: {}", e.msg);
        assert!(e.msg.contains("btrfs backup"), "{}", e.msg);
    }
    let (_, u) = rename(&b.join("sent/data"), "x").map_err(|e| e.msg).expect("an ordinary subvolume stays editable");
    undo(u).map_err(|e| e.msg).unwrap();
}

/// Without "Allow deleting and moving on network drives", things are only added to a network drive.
#[test] #[ignore]
fn network_drives_are_only_added_to() {
    throwaway_only();
    let [share, other] = ["BM_DIR", "BM_OTHER"].map(|v| PathBuf::from(std::env::var(v).unwrap()));
    let allow = |on| NETWORK_CHANGES.store(on, std::sync::atomic::Ordering::Relaxed);
    let (dir, sub) = (share.join("dir"), share.join("sub"));
    for d in [&dir, &sub] { std::fs::create_dir_all(d).unwrap(); }
    for f in [dir.join("f"), share.join("file"), share.join("moved"), other.join("mine"), other.join("trashed")] { std::fs::write(f, "x").unwrap(); }
    let (_, moved_on_it) = move_into(&share.join("moved"), &sub).map_err(|e| e.msg).unwrap(); // while it was allowed
    // Laid out by hand: a server that squashes root gives it no trash of its own.
    let (item, info) = (share.join(".Trash-0/files/t"), share.join(".Trash-0/info/t.trashinfo"));
    for f in [&item, &info] { std::fs::create_dir_all(f.parent().unwrap()).unwrap(); }
    std::fs::write(&item, "x").unwrap();
    std::fs::write(&info, "[Trash Info]\nPath=back\n").unwrap();

    allow(false);
    let no = |what: &str, r: Result<()>| match r { Err(e) => assert!(e.msg == ONLY_COPIES && !e.denied && !e.partial, "{what}: {}", e.msg), Ok(()) => panic!("{what} was let through") };
    for p in [&dir, &share.join("file")] {
        no("delete", delete(p).map(|_| ()));
        no("trash", trash(p).map(|_| ()));
        no("rename", rename(p, "new name").map(|_| ()));
        no("move off it", move_into(p, &other).map(|_| ()));
        no("move within it", move_into(p, &sub).map(|_| ()));
        no("as root", AsRoot::run_all(&[AsRoot::Delete(p.clone())], || ()));
        assert!(p.exists());
    }
    std::os::unix::fs::symlink(&share, other.join("link")).unwrap();
    no("through a link", delete(&other.join("link/dir")).map(|_| ()));
    no("undo a move on it", undo(moved_on_it).map(|_| ()));
    no("restore from its trash", undo(Undo::restore(item.clone(), info.clone())).map(|_| ()));
    assert!(item.exists() && dir.join("f").exists());

    copy_into(&dir, &other).map_err(|e| e.msg).unwrap();
    copy_into(&other.join("mine"), &sub).map_err(|e| e.msg).unwrap();
    assert!(copy_into(&other.join("mine"), &sub).is_err(), "copied over something");
    std::fs::create_dir(other.join("from")).unwrap();
    std::fs::rename(other.join("mine"), other.join("from/mine2")).unwrap();
    let (_, u) = move_into(&other.join("from/mine2"), &share).map_err(|e| e.msg).unwrap();
    std::fs::remove_dir(other.join("from")).unwrap();
    no("undo a move onto it", undo(u).map(|_| ()));
    assert!(share.join("mine2").exists() && !other.join("from").exists(), "it stays, and no folder is made for it");
    delete(&other.join("trashed")).map_err(|e| e.msg).unwrap(); // not on the network

    allow(true);
    undo(Undo::restore(item, info)).map_err(|e| e.msg).unwrap();
    assert!(share.join("back").exists());
    delete(&dir).map_err(|e| e.msg).unwrap();
    assert!(!dir.exists());
}

#[test] #[ignore]
fn root_move_to_another_drive_keeps_the_owner() {
    throwaway_only();
    let r = move_into(Path::new("/data/alice/docs"), Path::new("/mnt/small")); show(&r);
    let (d, f) = (std::fs::metadata("/mnt/small/docs").unwrap(), std::fs::metadata("/mnt/small/docs/f").unwrap());
    println!("    owners after move: folder {} file {}", d.uid(), f.uid());
    assert!(d.uid() == 1000 && f.uid() == 1000, "alice's files now belong to root");
}

#[test] #[ignore]
fn trash_into_a_trash_folder_another_user_made() {
    throwaway_only();
    // run as alice; mallory pre-created /mnt/shared/.Trash-1000 (mode 777)
    let r = trash(Path::new("/mnt/shared/alice-secret")); show(&r);
    assert!(!exists("/mnt/shared/.Trash-1000/files/alice-secret"), "alice's file went into mallory's folder");
}

#[test] #[ignore]
fn root_trash_through_a_symlinked_trash_folder() {
    throwaway_only();
    // run as root; mallory made /mnt/shared/.Trash-0 -> /etc
    let r = trash(Path::new("/mnt/shared/rootfile")); show(&r);
    assert!(!exists("/etc/files") && !exists("/etc/info"), "wrote into /etc through mallory's symlink");
    // The same without the sticky bit, where the kernel doesn't stop anyone from following it.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions("/mnt/shared", std::fs::Permissions::from_mode(0o777)).unwrap();
    let r = trash(Path::new("/mnt/shared/rootfile")); show(&r);
    std::fs::set_permissions("/mnt/shared", std::fs::Permissions::from_mode(0o1777)).unwrap();
    assert!(r.is_err() && exists("/mnt/shared/rootfile"));
    assert!(!exists("/etc/files") && !exists("/etc/info"), "wrote into /etc through mallory's symlink");
}

#[test] #[ignore]
fn restore_from_a_folder_laid_out_like_a_trash() {
    throwaway_only();
    // A downloaded folder with files/ + info/*.trashinfo pointing at a spot on the same drive.
    for f in ["innocent.txt", "notes.txt"] {
        let found = crate::trash::item(&Path::new("/data/download/files").join(f));
        println!("    {f}: offered Restore: {}", found.is_some());
        if let Some((item, info)) = found { let r = undo(Undo::restore(item, info)); show(&r); }
    }
    assert!(!exists("/data/rootdest/cron-evil") && !exists("/data/rootdest/notes-evil"), "restored a planted file");
}

#[test] #[ignore]
fn restore_from_a_drive_trash_with_dot_dot() {
    throwaway_only();
    // A real-looking drive trash whose .trashinfo climbs out with ../
    let (item, info) = crate::trash::item(Path::new("/data/.Trash-0/files/y")).expect("a drive trash");
    let r = undo(Undo::restore(item, info)); show(&r);
    assert!(r.is_err() && !exists("/data/rootdest/y-evil"), "restored through ..");
}

#[test] #[ignore]
fn normal_trash_and_restore_still_work() {
    throwaway_only();
    // Same drive as the home trash, a drive with its own trash, and a second mount of a drive.
    std::fs::write("/data/bindview/ordinary", "ordinary\n").unwrap();
    for p in ["/root/ordinary", "/mnt/small/ordinary", "/data/bindview/ordinary"] {
        let r = trash(Path::new(p)); show(&r);
        if p.starts_with("/data/") && matches!(fs_type(Path::new("/data")), SMB2 | CIFS) {
            // An SMB share shows every file as the user's it's mounted for: root has no trash there that only root controls.
            assert!(r.is_err_and(|e| e.msg.contains("only you control")) && read(p) == "ordinary\n");
            continue;
        }
        let (_, u) = r.map_err(|e| e.msg).unwrap();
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
    throwaway_only();
    let r = copy_into(Path::new("/data/loop/a"), Path::new("/data/loopdest")); show(&r);
    assert!(r.is_err() && !exists("/data/loop/a/sub/a"), "copied a folder into itself");
}

/// /data/bindview2 is /data/src2 again, mounted there: by their paths, one isn't inside the other.
#[test] #[ignore]
fn copy_a_folder_into_itself_through_a_second_mount() {
    throwaway_only();
    for (how, r) in [("copy", copy_into(Path::new("/data/src2"), Path::new("/data/bindview2")).map(|_| ())), ("move", move_into(Path::new("/data/src2"), Path::new("/data/bindview2")).map(|_| ()))] {
        show(&r);
        assert!(r.is_err_and(|e| e.msg.contains("into itself") && !e.partial), "{how}");
        assert_eq!(std::fs::read_dir("/data/src2").unwrap().count(), 1, "{how} left something behind");
        assert_eq!(read("/data/src2/precious"), "precious");
    }
}

#[test] #[ignore]
fn rename_with_sneaky_names() {
    throwaway_only();
    for n in ["../escape", "a/b", "..", ".", "", "x\0y"] {
        assert!(rename(Path::new("/data/plain"), n).is_err(), "accepted {n:?}");
    }
    assert_eq!(read("/data/plain"), "plain\n");
}

/// Like another user racing us: atomically swap the two names `pair()` returns, over and over until `stop`,
/// which says how often that worked.
struct Swapper(std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<u64>);
fn swap_forever(pair: impl Fn() -> Option<(PathBuf, PathBuf)> + Send + 'static) -> Swapper {
    use std::sync::atomic::Ordering::Relaxed;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = stop.clone();
    Swapper(stop, std::thread::spawn(move || {
        let mut n = 0;
        while !s.load(Relaxed) {
            use rustix::fs::{renameat_with, RenameFlags, CWD};
            let Some((pa, pb)) = pair() else { continue };
            let spare = pa.with_file_name(format!("spare-{}", pa.file_name().unwrap().display()));
            match renameat_with(CWD, &pa, CWD, &pb, RenameFlags::EXCHANGE) {
                Ok(()) => n += 1,
                // NFS can't swap in one step: put b in a's place for a moment, then undo it.
                Err(rustix::io::Errno::INVAL) if std::fs::rename(&pa, &spare).is_ok() => {
                    if std::fs::rename(&pb, &pa).is_ok() { n += 1; std::thread::yield_now(); let _ = std::fs::rename(&pa, &pb); }
                    let _ = std::fs::rename(&spare, &pa);
                }
                Err(_) => {}
            }
        }
        n
    }))
}
impl Swapper {
    fn stop(self) -> u64 {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        let n = self.1.join().unwrap();
        println!("    swaps: {n}");
        n
    }
}
/// Fails if it can't look everywhere: "didn't find it" has to mean it isn't there.
fn holds_secret(dir: &Path) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let t = e.file_type().unwrap();
        if t.is_dir() { if let Some(p) = holds_secret(&e.path()) { return Some(p); } }
        else if t.is_file() && std::fs::read(e.path()).unwrap().starts_with(b"SECRET") { return Some(e.path()); }
    }
    None
}

#[test] #[ignore]
fn copy_while_the_source_is_swapped_for_symlinks() {
    throwaway_only();
    // /data/race/src/{sub,f} are real; {subbait,fbait} are symlinks into /data/secret.
    let (mut ok, mut refused) = (0, 0);
    let s1 = swap_forever(|| Some(("/data/race/src/sub".into(), "/data/race/src/subbait".into())));
    let s2 = swap_forever(|| Some(("/data/race/src/f".into(), "/data/race/src/fbait".into())));
    for k in 0..400 {
        let out = PathBuf::from(format!("/data/race/out{k}"));
        std::fs::create_dir_all(&out).unwrap();
        if copy_into(Path::new("/data/race/src"), &out).is_ok() { ok += 1 } else { refused += 1 }
    }
    let swaps = (s1.stop(), s2.stop());
    println!("    copies: {ok} done, {refused} refused");
    assert!(ok > 0 && swaps.0 > 0 && swaps.1 > 0, "the race never happened");
    let leak = (0..400).find_map(|k| holds_secret(Path::new(&format!("/data/race/out{k}"))));
    assert!(leak.is_none(), "copied the secret through a swapped-in symlink: {leak:?}");
    for k in 0..400 { std::fs::remove_dir_all(format!("/data/race/out{k}")).unwrap(); } // the test drive is small
}

#[test] #[ignore]
fn copy_while_the_destination_is_swapped_for_a_symlink() {
    throwaway_only();
    // While we copy into /data/drop<k>/, the unfinished folder gets swapped with evil -> /data/target.
    std::fs::write("/data/target/keep", "keep").unwrap(); // cleaning up a failed copy mustn't reach in there either
    let k = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let kk = k.clone();
    let s = swap_forever(move || {
        let d = PathBuf::from(format!("/data/drop{}", kk.load(std::sync::atomic::Ordering::Relaxed)));
        let part = std::fs::read_dir(&d).ok()?.flatten().find(|e| e.file_name().to_string_lossy().starts_with(".bloatmap-part-"))?.path();
        Some((part, d.join("evil")))
    });
    let (mut ok, mut refused) = (0, 0);
    for i in 0..400 {
        let d = PathBuf::from(format!("/data/drop{i}"));
        std::fs::create_dir_all(&d).unwrap();
        std::os::unix::fs::symlink("/data/target", d.join("evil")).unwrap();
        k.store(i, std::sync::atomic::Ordering::Relaxed);
        if copy_into(Path::new("/data/race/src"), &d).is_ok() { ok += 1 } else { refused += 1 }
    }
    let swaps = s.stop();
    println!("    copies: {ok} done, {refused} refused");
    assert!(ok > 0 && swaps > 0, "the race never happened");
    let inside: Vec<_> = std::fs::read_dir("/data/target").unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(inside, ["keep"], "reached /data/target through the swapped-in symlink");
    for i in 0..400 { std::fs::remove_dir_all(format!("/data/drop{i}")).unwrap(); }
}

/// Run `op` on <base>/realp/target 1000 times while mallory keeps swapping `realp` for their symlink to a
/// folder of root's. Root's file there must stay, and its contents must not turn up in <base>/out or `other`.
fn with_a_swapped_parent(name: &str, other: &Path, op: impl Fn(&Path, &Path) -> Result<()>) {
    let base = PathBuf::from(format!("/data/parent-{name}"));
    for d in ["offlimits", "realp", "out"] { std::fs::create_dir_all(base.join(d)).unwrap(); }
    std::fs::create_dir_all(other).unwrap();
    std::fs::write(base.join("offlimits/target"), "SECRET").unwrap();
    std::os::unix::fs::symlink(base.join("offlimits"), base.join("bait")).unwrap();
    std::os::unix::fs::lchown(base.join("bait"), Some(1001), Some(1001)).unwrap(); // mallory's, not root's
    // Written through this handle, so refilling never lands in offlimits.
    let realp = open_dir(&base.join("realp")).unwrap();
    let (mut ok, mut refused) = (0, 0);
    let b = base.clone();
    let s = swap_forever(move || Some((b.join("realp"), b.join("bait"))));
    for i in 0..1000 {
        std::fs::write(proc_path(&realp).join("target"), "mine").unwrap();
        let out = base.join(format!("out/{i}"));
        std::fs::create_dir_all(&out).unwrap();
        match op(&base.join("realp/target"), &out) { Ok(()) => ok += 1, Err(_) => refused += 1 }
    }
    s.stop();
    println!("    copies: {ok} done, {refused} refused");
    assert!(ok > 0 && refused > 0, "the race never happened: {ok} done, {refused} refused");
    assert_eq!(std::fs::read_to_string(base.join("offlimits/target")).unwrap_or_default(), "SECRET", "root's file was changed");
    for d in [&base.join("out"), other] { assert_eq!(holds_secret(d), None, "root's file got out"); }
    for d in [&base, other] { std::fs::remove_dir_all(d).unwrap(); } // the test drive is small, and other tests need it
}

#[test] #[ignore]
fn delete_while_a_parent_is_swapped() { throwaway_only(); with_a_swapped_parent("delete", Path::new("/data/none"), |p, _| delete(p).map(|_| ())); }
#[test] #[ignore]
fn rename_while_a_parent_is_swapped() {
    throwaway_only();
    with_a_swapped_parent("rename", Path::new("/data/none"), |p, _| {
        let to = p.with_file_name(format!("r{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        rename(p, to.file_name().unwrap().to_str().unwrap()).map(|_| ())
    });
}
#[test] #[ignore]
fn move_while_a_parent_is_swapped() { throwaway_only(); with_a_swapped_parent("move", Path::new("/data/none"), |p, out| move_into(p, out).map(|_| ())); }
#[test] #[ignore]
fn copy_while_a_parent_is_swapped() { throwaway_only(); with_a_swapped_parent("copy", Path::new("/data/none"), |p, out| copy_into(p, out).map(|_| ())); }
#[test] #[ignore]
fn move_to_another_drive_while_a_parent_is_swapped() {
    throwaway_only();
    let other = Path::new("/mnt/shared/parent-swap");
    with_a_swapped_parent("xdev", other, |p, out| {
        let d = other.join(out.file_name().unwrap());
        std::fs::create_dir_all(&d)?;
        move_into(p, &d).map(|_| ())
    });
}
#[test] #[ignore]
fn trash_while_a_parent_is_swapped() {
    throwaway_only();
    let bin = Path::new("/data/parent-trash-can");
    with_a_swapped_parent("trash", bin, |p, _| trash_with(p, bin).map(|_| ()));
}

/// Everyday use on whatever drive BM_DIR is on, with BM_OTHER on a different drive. Run per
/// filesystem by packaging/fs-matrix.sh, as root and as a normal user.
#[test] #[ignore]
fn everyday_operations_on_this_drive() {
    throwaway_only();
    let dir = PathBuf::from(std::env::var("BM_DIR").expect("BM_DIR"));
    let other = PathBuf::from(std::env::var("BM_OTHER").expect("BM_OTHER"));
    let (a, bx) = (dir.join("a.txt"), dir.join("box"));
    std::fs::create_dir_all(bx.join("sub")).unwrap();
    std::fs::create_dir_all(dir.join("copies")).unwrap();
    std::fs::create_dir_all(other.join("m")).unwrap();
    std::fs::write(&a, "a").unwrap();
    std::fs::write(bx.join("sub/big"), vec![7u8; 1 << 20]).unwrap();
    let links = std::os::unix::fs::symlink("sub/big", bx.join("link")).is_ok();
    println!("    symlinks on this drive: {links}");
    let mut failed = vec![];
    let mut step = |name: &str, r: Result<()>| match r {
        Ok(()) => println!("    ok      {name}"),
        Err(e) => { println!("    FAILED  {name}: {}", e.msg); failed.push(name.to_string()); }
    };
    let undo2 = |u| undo(u).map(|_| ());
    step("rename, then undo", rename(&a, "b ü.txt").and_then(|(_, u)| undo2(u)));
    // Some drives take "Case" and "cASE" for one name: the new one must still show, for files and folders.
    let shown = |n: &str| if std::fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name() == n) { Ok(()) } else { Err(fail(format!("it isn't called {n}"))) };
    std::fs::write(dir.join("Case.txt"), "c").unwrap();
    std::fs::create_dir(dir.join("Cases")).unwrap();
    for (was, now) in [("Case.txt", "cASE.txt"), ("Cases", "cases")] {
        step(&format!("change only the case of {was}, then undo"), rename(&dir.join(was), now).and_then(|(_, u)| { shown(now)?; undo2(u)?; shown(was) }));
    }
    assert_eq!(std::fs::read_to_string(dir.join("Case.txt")).unwrap(), "c");
    std::fs::remove_file(dir.join("Case.txt")).unwrap();
    std::fs::remove_dir(dir.join("Cases")).unwrap();
    step("move into a folder on the same drive, then undo", move_into(&a, &bx).and_then(|(_, u)| undo2(u)));
    step("copy a folder on the same drive", copy_into(&bx, &dir.join("copies")).map(|_| ()));
    step("copy a folder to another drive", copy_into(&bx, &other).map(|_| ()));
    step("move a folder to another drive, then undo (moves it back)", move_into(&bx, &other.join("m")).and_then(|(_, u)| undo2(u)));
    // Root on NFS is mapped to "nobody", and an SMB share mounted for a user shows every file as theirs:
    // either way there's no trash folder root controls, so refusing is right.
    let squashed = rustix::process::geteuid().is_root() && rustix::fs::statfs(&dir).is_ok_and(|s| matches!(s.f_type, 0x6969 | 0xFF53_4D42 | 0xFE53_4D42));
    if squashed {
        let r = trash(&a); println!("    root on NFS, trash: {}", r.as_ref().map_or_else(|e| format!("refused ({})", e.msg), |_| "ok".into()));
        if let Ok((_, u)) = r { let _ = undo(u); }
    } else {
        step("trash a file, then restore it", trash(&a).and_then(|(_, u)| undo2(u)));
        step("trash a folder, then restore it", trash(&bx).and_then(|(_, u)| undo2(u)));
    }
    step("delete a folder permanently", delete(&dir.join("copies/box")).map(|_| ()));
    if !links {
        // Copying symlinks onto a drive that can't hold them must fail cleanly, leaving nothing behind.
        let src = other.join("withlink");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f"), "f").unwrap();
        let _ = std::os::unix::fs::symlink("f", src.join("l"));
        let r = copy_into(&src, &dir);
        println!("    copying a symlink onto this drive: {}", r.as_ref().map_or_else(|e| format!("refused ({})", e.msg), |_| "ok?".into()));
        if r.is_ok() || exists(dir.join("withlink").to_str().unwrap()) { failed.push("symlink copy left a mess".into()); }
    }
    // Every byte where it should be.
    assert_eq!(std::fs::read_to_string(&a).unwrap_or_default(), "a", "a.txt lost");
    for p in [bx.join("sub/big"), other.join("box/sub/big")] {
        assert_eq!(std::fs::read(&p).unwrap_or_default(), vec![7u8; 1 << 20], "{} wrong", p.display());
    }
    if links { assert_eq!(std::fs::read_link(bx.join("link")).unwrap(), Path::new("sub/big")); }
    assert!(!dir.join("copies/box").exists() && !other.join("m/box").exists(), "leftovers");
    for d in [dir.clone(), dir.join("copies"), other.clone(), other.join("m")] {
        let part = std::fs::read_dir(&d).into_iter().flatten().flatten().find(|e| e.file_name().to_string_lossy().starts_with(".bloatmap-part"));
        assert!(part.is_none(), "copy temp left behind: {:?}", part.map(|e| e.path()));
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

/// Network shares (fs-matrix.sh with FLAKY=1): copy BM_SRC into BM_DEST while the script cuts the share
/// off. A copy that finishes must be exact; one that fails must leave nothing under the real name, and a
/// temp file it couldn't clean up must be named in the message. The script touches BM_BACK once the share
/// is reachable again; BM_FAILED is touched here when the copy fails, so the script can stop waiting.
#[test] #[ignore]
fn copy_through_a_share_outage() {
    throwaway_only();
    let env = |k: &str| PathBuf::from(std::env::var(k).expect(k));
    let (src, dest) = (env("BM_SRC"), env("BM_DEST"));
    let to = dest.join(src.file_name().unwrap());
    let started = std::time::Instant::now();
    let r = copy_into(&src, &dest);
    println!("    copy ended after {:.0}s: {}", started.elapsed().as_secs_f64(), r.as_ref().map_or_else(|e| format!("failed ({})", e.msg), |_| "ok".into()));
    if r.is_err() {
        std::fs::write(env("BM_FAILED"), "").unwrap();
        let back = env("BM_BACK");
        for _ in 0..600 { if back.exists() { break; } std::thread::sleep(std::time::Duration::from_millis(500)); }
    }
    match &r {
        Ok(_) => assert!(std::fs::read(&to).unwrap() == std::fs::read(&src).unwrap(), "the finished copy differs from the original"),
        Err(e) => {
            assert!(!exists(to.to_str().unwrap()), "a failed copy left a file under the real name");
            // A soft mount keeps failing for a while after the share is back.
            let mut list = std::fs::read_dir(&dest);
            for _ in 0..120 { if list.is_ok() { break; } std::thread::sleep(std::time::Duration::from_millis(500)); list = std::fs::read_dir(&dest); }
            let part = list.unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(".bloatmap-part"));
            if let Some(p) = part { assert!(e.msg.contains(".bloatmap-part"), "{} left behind without a word", p.path().display()); }
        }
    }
    if std::env::var("BM_EXPECT").as_deref() == Ok("ok") { assert!(r.is_ok(), "a hard mount should ride out the outage"); }
}

/// A drive over 95% full (fs-matrix.sh, btrfs-full): BM_DIR is on it, BM_SRC is a file on another drive
/// bigger than the space left. Scanning works; copies and moves that don't fit fail with the original
/// intact and nothing left behind, not even the space; small everyday changes and merges still work.
#[test] #[ignore]
fn nearly_full_drive() {
    throwaway_only();
    let env = |k: &str| PathBuf::from(std::env::var(k).expect(k));
    let (dir, src) = (env("BM_DIR"), env("BM_SRC"));
    std::fs::create_dir_all(&dir).unwrap();
    let free = || { rustix::fs::sync(); let s = rustix::fs::statvfs(&dir).unwrap(); (s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize) };
    let (avail, total) = free();
    println!("    drive {:.1}% full, {} MB free; copying {} MB onto it", 100.0 - avail as f64 * 100.0 / total as f64, avail >> 20, std::fs::metadata(&src).unwrap().len() >> 20);
    let top = dir.parent().unwrap();
    let started = std::time::Instant::now();
    let tree = crate::scan::scan(top, &Default::default()).expect("scan of a full drive");
    println!("    scanned {} items in {:.2}s", tree.nodes.len(), started.elapsed().as_secs_f64());
    assert!(tree.nodes.len() > 1000, "the filler files weren't seen");
    let original = std::fs::read(&src).unwrap();
    let to = dir.join(src.file_name().unwrap());
    let leftovers = || std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".bloatmap-part")).count();
    for (what, r) in [("copy", copy_into(&src, &dir).map(|_| ())), ("move", move_into(&src, &dir).map(|_| ()))] {
        println!("    {what} that doesn't fit: {}", r.as_ref().map_or_else(|e| format!("refused ({})", e.msg), |_| "ok?".into()));
        assert!(r.as_ref().is_err_and(|e| e.msg.contains("GB free")), "{what} of a file bigger than the free space wasn't refused up front");
        assert!(!exists(to.to_str().unwrap()) && leftovers() == 0, "{what} left something behind");
        assert!(std::fs::read(&src).unwrap() == original, "the original changed after a failed {what}");
    }
    let (after, _) = free();
    println!("    free space before {} MB, after the failures {} MB", avail >> 20, after >> 20);
    assert!(after + (16 << 20) >= avail, "space went missing after the failed copies");
    // Small changes still work when the drive is this full.
    let (a, b) = (dir.join("a"), dir.join("b"));
    std::fs::write(&a, vec![5u8; 1 << 20]).unwrap();
    rename(&a, "a2").and_then(|(_, u)| undo(u)).map_err(|e| e.msg).expect("rename and undo");
    trash(&a).and_then(|(_, u)| undo(u)).map_err(|e| e.msg).expect("trash and restore");
    std::fs::copy(&a, &b).unwrap();
    let copy = |p: &Path| crate::dupes::Stored { paths: vec![p.into()], on_disk: 1 << 20, shared: 0 };
    let mut g = crate::dupes::Group { size: 1 << 20, copies: vec![copy(&a), copy(&b)], freed: 0 };
    let m = crate::dupes::merge(&mut g, &Default::default());
    println!("    merge: {}", m.as_ref().map_or_else(|| format!("merged, {} bytes back", g.freed), |e| format!("refused: {e}")));
    assert!(m.is_none(), "merging needs no space");
    for p in [&a, &b] { assert_eq!(std::fs::read(p).unwrap(), vec![5u8; 1 << 20], "{} changed", p.display()); }
    delete(&b).map_err(|e| e.msg).expect("delete");
    delete(&a).map_err(|e| e.msg).expect("delete");
}

/// btrfs only, as root (fs-matrix.sh): a subvolume with a snapshot of it. The snapshot isn't scanned or
/// touched, the subvolume's data counts as shared rather than freed, and neither can be deleted or trashed.
#[test] #[ignore]
fn btrfs_subvolumes_and_snapshots() {
    throwaway_only();
    use crate::tree::SNAPSHOT;
    let t = crate::test_dir("snap");
    std::fs::create_dir_all(&t).unwrap();
    let (vol, snap) = (t.join("vol"), t.join("snap"));
    let btrfs = |args: &[&std::ffi::OsStr]| assert!(std::process::Command::new("btrfs").args(args).status().unwrap().success());
    btrfs(&["subvolume".as_ref(), "create".as_ref(), vol.as_os_str()]);
    std::fs::write(vol.join("data"), vec![9u8; 4 << 20]).unwrap();
    std::fs::File::open(vol.join("data")).unwrap().sync_all().unwrap();
    btrfs(&["subvolume".as_ref(), "snapshot".as_ref(), vol.as_os_str(), snap.as_os_str()]);

    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    let (v, s) = (tree.find(&vol).unwrap(), tree.find(&snap).unwrap());
    println!("    vol: {} bytes, flags {:#x}; snap: {} bytes, flags {:#x}", tree.nodes[v].size, tree.nodes[v].flags, tree.nodes[s].size, tree.nodes[s].flags);
    assert!(tree.nodes[s].flags & SNAPSHOT != 0 && tree.nodes[s].size == 0, "snapshot was scanned");
    assert!(tree.nodes[v].flags & SNAPSHOT == 0 && tree.nodes[v].size >= 4 << 20, "subvolume wasn't scanned");
    let f = crate::frees::compute(&tree, v, &Default::default()).unwrap();
    println!("    frees if the subvolume is deleted: {f:?}");
    assert!(f.shared >= 4 << 20 && f.frees < 1 << 20, "data shared with the snapshot counted as freed");
    for p in [&vol, &snap] {
        let r = delete(p); show(&r); assert!(r.is_err());
        let r = trash(p); show(&r); assert!(r.is_err());
    }
}

/// Any filesystem (fs-matrix.sh): where a feature can't work, it must say so rather than give wrong
/// numbers or touch files. Duplicates are found; merging either works or refuses, and contents never
/// change; "frees if deleted" never claims more than the folder holds.
#[test] #[ignore]
fn features_degrade_honestly() {
    throwaway_only();
    let t = crate::test_dir("honest");
    std::fs::create_dir_all(&t).unwrap();
    let data: Vec<u8> = (0..2u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 9) as u8).collect();
    for n in ["one", "two"] { std::fs::write(t.join(n), &data).unwrap(); std::fs::File::open(t.join(n)).unwrap().sync_all().unwrap(); }
    let tree = crate::scan::scan(&t, &Default::default()).unwrap();
    println!("    scanned size: {} (files hold {})", tree.nodes[0].size, 2 * data.len());
    let mut g = crate::dupes::find(&tree, 0, &Default::default()).unwrap();
    assert_eq!(g.len(), 1, "two identical files are one group: {g:?}");
    let m = crate::dupes::merge(&mut g[0], &Default::default());
    println!("    merge: {}", m.map_or_else(|| format!("merged, {} bytes back", g[0].freed), |e| format!("refused: {e}")));
    for n in ["one", "two"] { assert_eq!(std::fs::read(t.join(n)).unwrap(), data, "{n} changed"); }
    let f = crate::frees::compute(&tree, 0, &Default::default()).unwrap();
    println!("    frees: {f:?}");
    assert!(f.frees + f.shared + f.linked + f.unchecked <= tree.nodes[0].size.max(2 * data.len() as u64), "claims more than exists: {f:?}");
    // A 4 GiB file (sparse, so it's free) in a folder: FAT can't hold it, and that's said before anything is copied.
    let src = std::env::temp_dir().join(format!("bm-big-{}", std::process::id()));
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::File::create(src.join("sub/disk.img")).unwrap().set_len(1 << 32).unwrap();
    if rustix::fs::statfs(&t).unwrap().f_type as i64 == 0x4d44 { // elsewhere it would really copy 4 GB
        let r = copy_into(&src, &t);
        println!("    4 GiB file: {}", r.as_ref().map_or_else(|e| format!("refused: {}", e.msg), |_| "copied".into()));
        assert!(r.is_err() && !exists(t.join(src.file_name().unwrap()).to_str().unwrap()), "FAT took a 4 GiB file, or left a partial copy");
        assert!(move_into(&src, &t).is_err() && exists(src.join("sub/disk.img").to_str().unwrap()));
    }
    std::fs::remove_dir_all(&src).unwrap();
    // A folder with a symlink: drives that can't store one (FAT, exFAT, SMB without mfsymlinks) say so before
    // copying, and not as a permission problem, which would ask for a password that can't help.
    let src = std::env::temp_dir().join(format!("bm-links-{}", std::process::id()));
    std::fs::create_dir_all(src.join("bin")).unwrap();
    std::fs::write(src.join("real"), "x").unwrap();
    std::os::unix::fs::symlink("../real", src.join("bin/tool")).unwrap();
    let fs = fs_type(&t);
    let r = copy_into(&src, &t);
    println!("    symlink: {}", r.as_ref().map_or_else(|e| format!("refused: {}", e.msg), |_| "copied".into()));
    let copy = t.join(src.file_name().unwrap());
    match &r {
        Ok(_) => assert_eq!(std::fs::read_link(copy.join("bin/tool")).unwrap(), Path::new("../real"), "copied, but not as a symlink"),
        Err(e) => {
            assert!(e.msg.contains("can't store symlinks") && !e.denied, "{}: should be a plain refusal", e.msg);
            assert!(!exists(copy.to_str().unwrap()), "refused but left a copy");
            // Past the check (a drive that changed in between): the copy itself says the same, and cleans up.
            let e = copy_new(&src, &copy, false).unwrap_err();
            assert!(e.msg.contains("can't store symlinks") && !e.denied && !e.partial, "{}", e.msg);
            assert!(!exists(copy.to_str().unwrap()), "failed copy left behind");
        }
    }
    if matches!(fs, MSDOS | EXFAT) { assert!(r.is_err(), "FAT or exFAT took a symlink"); }
    if fs == 0x6969 { assert!(r.is_ok(), "NFS holds symlinks, also for a squashed root"); }
    assert!(std::fs::read_dir(&t).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".bloatmap-")), "a test link or partial copy left behind");
    let _ = std::fs::remove_dir_all(&copy);
    std::fs::remove_dir_all(&src).unwrap();
    std::fs::remove_dir_all(&t).unwrap();
}

fn about_a_backup(msg: &str) -> bool { ["keeps read-only", "It's a backup", "never changes those"].iter().any(|s| msg.contains(s)) }

/// Backup layouts made by attack.sh under /data/bk: nothing in them may change, whichever way it's asked.
#[test] #[ignore]
fn backups_are_never_changed() {
    throwaway_only();
    use crate::backups;
    let refused = |what: &str, r: Result<()>| {
        show(&r);
        assert!(r.is_err_and(|e| about_a_backup(&e.msg)), "{what} went through, or was refused for something else");
    };
    let ts_root = Path::new("/data/bk/timeshift/snapshots/2026-12-12_10-00-01");
    let ts = ts_root.join("localhost");
    let p = Path::new;
    refused("delete in a Timeshift backup", delete(&ts.join("etc/passwd")).map(|_| ()));
    refused("trash in a Timeshift backup", trash(&ts.join("etc")).map(|_| ()));
    refused("rename in a Back In Time snapshot", rename(p("/data/bk/backintime/h/u/1/20261212/backup/f"), "g").map(|_| ()));
    refused("move out of a Snapper snapshot", move_into(p("/data/bk/.snapshots/7/snapshot/f"), p("/data")).map(|_| ()));
    refused("move into a Borg repository", move_into(p("/data/plain"), p("/data/bk/borg/data")).map(|_| ()));
    refused("copy into a restic repository", copy_into(p("/data/plain"), p("/data/bk/restic/data")).map(|_| ()));
    if exists("/data/bk/sneaky") {
        refused("copy into a repository through a symlink", copy_into(p("/data/plain"), p("/data/bk/sneaky")).map(|_| ()));
        refused("delete through a symlinked folder", delete(p("/data/bk/sneaky/0")).map(|_| ()));
    } else { println!("    SKIPPED the symlink into a repository: this filesystem can't hold one"); }
    let tree = crate::scan::scan(p("/data/bk"), &Default::default()).unwrap();
    let mut g = crate::dupes::find(&tree, 0, &Default::default()).unwrap();
    assert_eq!(g.len(), 1, "{g:?}");
    let m = crate::dupes::merge(&mut g[0], &Default::default()); println!("    merge with a copy inside a backup: {m:?}");
    assert!(g[0].freed == 0 && m.is_some_and(|m| about_a_backup(&m) || m.contains("can't merge files")), "merged a file inside a backup");
    // Copying out is how people restore: allowed.
    copy_into(&ts.join("etc"), p("/data/restored")).map_err(|e| e.msg).unwrap();
    assert_eq!(read("/data/restored/etc/passwd"), "root\n");
    // The folders around them can't go either, alone or with others, as you or as root.
    let count = || crate::scan::scan(p("/data/bk"), &Default::default()).unwrap().nodes.len();
    let before = count();
    for d in ["/data/bk", "/data/bk/timeshift", "/data/bk/timeshift/snapshots", "/data/bk/backintime", "/data/bk/backintime/h/u", "/data/bk/.snapshots", "/data/bk/.snapshots/7", "/data/bk/borg", "/data/bk/restic"] {
        let d = p(d);
        refused(&format!("delete {}", d.display()), delete(d).map(|_| ()));
        refused(&format!("trash {}", d.display()), trash(d).map(|_| ()));
        refused(&format!("rename {}", d.display()), rename(d, "x").map(|_| ()));
        refused(&format!("move {} to another drive", d.display()), move_into(d, p("/mnt/small")).map(|_| ()));
        refused(&format!("delete {} as root", d.display()), AsRoot::run_all(&[AsRoot::Delete(d.into())], || ()));
        refused(&format!("delete {} and a file as root", d.display()), AsRoot::run_all(&[AsRoot::Delete("/data/restored".into()), AsRoot::Delete(d.into())], || ()));
    }
    // A link in a backup that leads out of it is part of the backup.
    let link = ts.join("etc/alternatives");
    if std::os::unix::fs::symlink("/data/restored", &link).is_ok() {
        refused("delete a link in a Timeshift backup", delete(&link).map(|_| ()));
        refused("rename a link in a Timeshift backup", rename(&link, "x").map(|_| ()));
        std::fs::remove_file(&link).unwrap();
    }
    assert_eq!((count(), exists("/data/restored/etc/passwd")), (before, true), "something is gone");
    // A guarded backup can be unlocked on purpose, for a while; a locked one can't.
    backups::unlock(ts_root);
    let (_, u) = rename(&ts.join("etc/passwd"), "passwd.old").map_err(|e| e.msg).expect("unlocked Timeshift backup should allow changes");
    undo(u).map_err(|e| e.msg).unwrap();
    backups::unlock(p("/data/bk/borg"));
    refused("delete in a Borg repository after 'unlocking' it", delete(p("/data/bk/borg/data/0")).map(|_| ()));
    backups::lock();
    refused("delete in a Timeshift backup after locking again", delete(&ts.join("etc/passwd")).map(|_| ()));
    for f in ["/data/bk/timeshift/snapshots/2026-12-12_10-00-01/localhost/etc/passwd", "/data/bk/borg/data/0", "/data/bk/.snapshots/7/snapshot/f"] {
        assert!(exists(f), "{f} is gone");
    }
}

/// btrfs, as root (fs-matrix.sh sets up the snapshots and mounts and passes their paths).
#[test] #[ignore]
fn btrfs_snapshots_are_locked() {
    throwaway_only();
    let e = |k: &str| PathBuf::from(std::env::var(k).unwrap_or_else(|_| panic!("{k}")));
    let out = crate::test_dir("snap-out");
    std::fs::create_dir_all(&out).unwrap();
    for (what, s) in [("writable snapshot", e("BM_SNAPW")), ("read-only snapshot", e("BM_SNAPR")),
                      ("bind mount of a snapshot", e("BM_BIND")), ("read-only snapshot mounted from fstab", e("BM_ROFSTAB"))] {
        println!("    {what}: {}", crate::backups::classify(&s).map_or("not recognised".into(), |f| f.what));
        std::fs::write(out.join("f"), "f").unwrap();
        for (op, r) in [("delete", delete(&s.join("data")).map(|_| ())), ("trash", trash(&s.join("data")).map(|_| ())),
                        ("rename", rename(&s.join("data"), "x").map(|_| ())), ("move into", move_into(&out.join("f"), &s).map(|_| ())),
                        ("copy into", copy_into(&out.join("f"), &s).map(|_| ()))] {
            assert!(r.is_err(), "{op} went through on a {what}");
        }
        assert_eq!(read(s.join("data").to_str().unwrap()), "data\n", "{what} changed");
        copy_into(&s.join("data"), &out).map_err(|e| e.msg).expect("copying out of a snapshot should work");
        std::fs::remove_file(out.join("data")).unwrap();
    }
    // The running system after a rollback: a writable snapshot mounted where fstab says. Not a backup.
    let live = e("BM_LIVE");
    assert!(crate::backups::classify(&live).is_none_or(|f| f.tier != crate::backups::Tier::Locked), "live system locked");
    let (_, u) = rename(&live.join("data"), "data2").map_err(|e| e.msg).expect("the live system must stay editable");
    undo(u).map_err(|e| e.msg).unwrap();
    println!("    writable snapshot mounted from fstab (a rolled-back system): editable");
}

/// What `bloatmap --as-root …` does after the password: root runs the same checked operations, so a
/// request built by hand can't reach what the window itself would refuse.
#[test] #[ignore]
fn password_operations_keep_every_check() {
    throwaway_only();
    let run = |args: &[&str]| {
        let a: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        let r = AsRoot::parse(&a).ok_or_else(|| fail("not an operation")).and_then(|op| op.run().map(|_| ()));
        show(&r);
        r
    };
    // Its own clash: what other tests leave in /data doesn't matter.
    std::fs::create_dir_all("/data/clash").unwrap();
    std::fs::write("/data/clash/plain", "another plain").unwrap();
    for (what, args, why) in [
        ("delete a folder with a drive mounted inside", &["--as-root", "delete", "/data/victim"][..], "mounted inside"),
        ("delete a bind mount", &["--as-root", "delete", "/data/bindview"], "separate mount"),
        ("move a mount point", &["--as-root", "move", "/mnt/small", "/data/rootdest"], "separate mount"),
        ("delete inside a backup", &["--as-root", "delete", "/data/bk/borg/data/0"], "It's a backup"),
        ("copy into a backup", &["--as-root", "copy", "/data/plain", "/data/bk/restic/data"], "It's a backup"),
        ("rename with a slash", &["--as-root", "rename", "/data/plain", "../../etc/x"], "contain /"),
        ("move onto an existing file", &["--as-root", "move", "/data/plain", "/data/clash"], "already exists"),
        ("an unknown operation", &["--as-root", "chmod", "/etc/shadow"], "not an operation"),
        ("an extra argument", &["--as-root", "delete", "/data/plain", "/etc"], "not an operation"),
    ] {
        assert!(run(args).is_err_and(|e| e.msg.contains(why)), "{what} went through, or was refused for something else");
    }
    assert_eq!((read("/data/clash/plain"), read("/data/plain")), ("another plain".into(), "plain\n".into()));
    std::fs::remove_dir_all("/data/clash").unwrap();
    assert!(exists("/data/victim/mnt/precious") && exists("/data/src/precious") && exists("/data/bk/borg/data/0") && exists("/data/plain"));
    // And it does do the job: a root-only file in a root-only folder.
    std::fs::create_dir_all("/data/rootonly").unwrap();
    std::fs::write("/data/rootonly/f", "x").unwrap();
    run(&["--as-root", "rename", "/data/rootonly/f", "g"]).unwrap();
    run(&["--as-root", "delete", "/data/rootonly/g"]).unwrap();
    assert!(!exists("/data/rootonly/f") && !exists("/data/rootonly/g"));
}

/// Several items at once (multi-select): a backup in the middle of a selection stops all of it before
/// anything is changed, as you and as root.
#[test] #[ignore]
fn batches_stop_at_a_backup() {
    throwaway_only();
    let d = Path::new("/data/batch");
    let _ = std::fs::remove_dir_all(d);
    std::fs::create_dir_all(d).unwrap();
    let mk = |n: &str| { std::fs::write(d.join(n), n).unwrap(); d.join(n) };
    let borg = PathBuf::from("/data/bk/borg/data/0");

    let list = [mk("a"), borg.clone(), mk("c")];
    let e = crate::app::batch(&list, false, may_change, |p| delete(p).map(|c| (c, None)), None, |_: &[AsRoot]| panic!("no password")).map(|_| ()).expect_err("must stop at the backup");
    println!("    delete a, a backup file, c: {}", e.msg);
    assert!(list.iter().all(|p| p.exists()), "changed something first");

    // The same list after a password.
    let ops = [AsRoot::Delete(mk("p1")), AsRoot::Delete(borg.clone()), AsRoot::Delete(mk("p2"))];
    let r = AsRoot::run_all(&ops, || ()); show(&r);
    assert!(r.as_ref().is_err_and(|e| !e.partial), "nothing was changed yet");
    assert!(exists("/data/batch/p1") && exists("/data/batch/p2") && exists("/data/bk/borg/data/0"));

    // Trash several, then one Ctrl+Z puts them all back.
    let list = [mk("t1"), mk("t2"), mk("t3")];
    match crate::app::batch(&list, false, may_change, |p| trash(p).map(|(c, u)| (c, Some(u))), None, |_: &[AsRoot]| panic!("no password")) {
        // An SMB share mounted for a user shows every file as theirs, so root has no trash it controls there.
        Err(e) if e.msg.contains("only you control") => {
            assert!(list.iter().all(|p| p.exists()), "trash was refused but something moved");
            println!("    trash 3: refused, nothing moved ({})", e.msg);
        }
        r => {
            let (_, u, warn) = r.unwrap();
            assert!(warn.is_none() && list.iter().all(|p| !p.exists()));
            undo(u.expect("batch undo")).map_err(|e| e.msg).unwrap();
            assert!(list.iter().all(|p| p.exists()), "undo didn't bring every item back");
            println!("    trash 3 and undo once: all back");
        }
    }

    // Moving several into a backup is refused on the first one; nothing moves.
    let list = [mk("m1"), mk("m2")];
    let r = crate::app::batch(&list, false, may_change, |p| move_into(p, Path::new("/data/bk/borg/data")).map(|(c, u)| (c, Some(u))), None, |_: &[AsRoot]| panic!("no password"));
    assert!(r.is_err() && list.iter().all(|p| p.exists()), "moved into a backup");
    std::fs::remove_dir_all(d).unwrap();
}
