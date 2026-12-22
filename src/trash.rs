//! Restore from the desktop trash (freedesktop.org Trash spec): `<trash>/files/<name>` holds the item,
//! `<trash>/info/<name>.trashinfo` holds `Path=<original, percent-encoded>`. Trash dirs are
//! `~/.local/share/Trash`, `<topdir>/.Trash-<uid>` and `<topdir>/.Trash/<uid>`; the last two may store
//! paths relative to `<topdir>`.
use std::io::{Error, ErrorKind, Result};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// The home trash: `$XDG_DATA_HOME/Trash`, or `~/.local/share/Trash`. Links are resolved, as in the scan's paths.
/// Looked up once: menus ask for every item, every frame.
pub fn home() -> &'static Path {
    static TRASH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    TRASH.get_or_init(|| home_in(std::env::var_os("XDG_DATA_HOME").map(PathBuf::from), crate::home().unwrap_or(Path::new("/"))))
}

fn home_in(data: Option<PathBuf>, home: &Path) -> PathBuf {
    // Empty or relative counts as not set, says the spec.
    let t = data.filter(|d| d.is_absolute()).unwrap_or_else(|| home.join(".local/share")).join("Trash");
    std::fs::canonicalize(&t).unwrap_or_else(|_| crate::backups::real_path(&t))
}

/// A drive's trash: `<top>/.Trash-<uid>` or `<top>/.Trash/<uid>`.
fn is_drive_trash(t: &Path) -> bool {
    t.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".Trash-"))
        || t.parent().and_then(Path::file_name).is_some_and(|n| n == ".Trash")
}

/// If `path` is in a trash, the trashed top-level item that contains it and that item's .trashinfo file.
/// Only real trash locations count: a downloaded folder laid out like one must not offer "Restore".
pub fn item(path: &Path) -> Option<(PathBuf, PathBuf)> { item_in(path, home()) }

pub(crate) fn item_in(path: &Path, home: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut a = path;
    while let Some(files) = a.parent() {
        let trash = files.parent()?;
        if files.file_name()? == "files" && (trash == home || is_drive_trash(trash)) {
            let mut info = a.file_name()?.to_os_string(); // may not be UTF-8
            info.push(".trashinfo");
            let info = trash.join("info").join(info);
            if info.is_file() { return Some((a.to_path_buf(), info)); }
        }
        a = files;
    }
    None
}

/// Where the item was deleted from, read from its .trashinfo.
pub fn original(info: &Path) -> Result<PathBuf> {
    let text = std::fs::read(info)?;
    let raw = text.split(|&b| b == b'\n').find_map(|l| l.strip_prefix(b"Path="))
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "no Path= in .trashinfo"))?;
    let p = PathBuf::from(std::ffi::OsString::from_vec(percent_decode(raw.trim_ascii_end())));
    let bad = |why: &str| Error::new(ErrorKind::InvalidData, format!("won't restore to {}: {why}", p.display()));
    if p.components().any(|c| c == std::path::Component::ParentDir) { return Err(bad("the path contains ..")); }
    let trash = info.parent().and_then(Path::parent).ok_or_else(|| bad("bad trash layout"))?;
    if !is_drive_trash(trash) { return if p.is_absolute() { Ok(p) } else { Err(bad("not an absolute path")) }; }
    // A drive's trash only restores onto that drive: paths are relative to its top, or absolute inside it.
    let top = if trash.parent().and_then(Path::file_name).is_some_and(|n| n == ".Trash") { trash.parent().and_then(Path::parent) } else { trash.parent() };
    let top = top.ok_or_else(|| bad("bad trash layout"))?;
    let p = top.join(&p);
    if p.starts_with(top) { Ok(p) } else { Err(bad("outside the drive this trash belongs to")) }
}

/// Move a trashed item back to where it was deleted from. Never overwrites: if something is already
/// there, nothing moves. Returns the restored path.
pub fn restore(item: &Path, info: &Path) -> crate::ops::Result<PathBuf> {
    use crate::ops::{fits_on, move_path, not_backup, open_dir, pinned, proc_path};
    let dest = original(info)?;
    not_backup(&dest)?;
    // Its folder may be gone too: make what's missing, starting inside the nearest one that's there.
    if let Some(parent) = dest.parent() && let Some(near) = parent.ancestors().find(|a| std::fs::symlink_metadata(a).is_ok()) && near != parent {
        let fd = open_dir(near)?;
        std::fs::create_dir_all(proc_path(&fd).join(parent.strip_prefix(near).expect("an ancestor")))?;
    }
    // Some file managers put things from other drives in the home trash: then it's a move to another drive.
    pinned([item, &dest], |[item, dest]| { not_backup(dest)?; fits_on(item, dest.parent().unwrap(), true)?; move_path(item, dest) })?;
    // The item is back, so this worked even if its .trashinfo can't be removed: that only leaves a ghost entry.
    let _ = std::fs::remove_file(info);
    Ok(dest)
}

pub fn percent_decode(s: &[u8]) -> Vec<u8> {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        match (s[i], s.get(i + 1).copied().and_then(hex), s.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => { out.push(h << 4 | l); i += 3; }
            (b, _, _) => { out.push(b); i += 1; }
        }
    }
    out
}

#[test]
fn restores_home_and_drive_trash_without_overwriting() {
    let t = std::env::temp_dir().join(format!("bloatmap-trash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&t);
    // Home-style trash with an absolute, percent-encoded path; the parent folder no longer exists.
    let trash = t.join("Trash");
    std::fs::create_dir_all(trash.join("files/my dir")).unwrap();
    std::fs::create_dir_all(trash.join("info")).unwrap();
    std::fs::write(trash.join("files/my dir/ü.txt"), "hi").unwrap();
    let dest = t.join("gone/my dir");
    let enc = dest.display().to_string().replace(' ', "%20");
    std::fs::write(trash.join("info/my dir.trashinfo"), format!("[Trash Info]\nPath={enc}\nDeletionDate=2026-12-19T10:00:00\n")).unwrap();
    // Anything inside a trashed folder resolves to the trashed folder itself.
    let (it, info) = item_in(&trash.join("files/my dir/ü.txt"), &trash).unwrap();
    assert_eq!(it, trash.join("files/my dir"));
    assert_eq!(original(&info).unwrap(), dest);
    assert_eq!(restore(&it, &info).unwrap(), dest);
    assert_eq!(std::fs::read_to_string(dest.join("ü.txt")).unwrap(), "hi");
    assert!(!info.exists() && !it.exists());

    // Drive-style trash (<top>/.Trash-1000) with a relative path, and a file already at the destination.
    let trash = t.join(".Trash-1000");
    std::fs::create_dir_all(trash.join("files")).unwrap();
    std::fs::create_dir_all(trash.join("info")).unwrap();
    std::fs::write(trash.join("files/a.txt"), "trashed").unwrap();
    std::fs::write(trash.join("info/a.txt.trashinfo"), "[Trash Info]\nPath=docs/a.txt\n").unwrap();
    std::fs::create_dir_all(t.join("docs")).unwrap();
    std::fs::write(t.join("docs/a.txt"), "keep me").unwrap();
    let (it, info) = item_in(&trash.join("files/a.txt"), Path::new("/nonexistent")).unwrap();
    assert_eq!(original(&info).unwrap(), t.join("docs/a.txt"));
    assert!(restore(&it, &info).unwrap_err().msg.contains("already exists"));
    assert_eq!(std::fs::read_to_string(t.join("docs/a.txt")).unwrap(), "keep me");
    assert!(it.exists() && info.exists());

    // Deleted from a backup, folders and all: it stays in the trash, and nothing is made in the backup on the way.
    std::fs::create_dir_all(t.join("borg/data")).unwrap();
    std::os::unix::fs::symlink(t.join("borg/data"), t.join("link")).unwrap();
    std::fs::write(t.join("borg/README"), "This is a Borg Backup repository.\n").unwrap();
    std::fs::write(&info, "[Trash Info]\nPath=link/0/1/a.txt\n").unwrap();
    assert!(restore(&it, &info).unwrap_err().msg.contains("Borg"));
    assert!(it.exists() && info.exists() && !t.join("borg/data/0").exists());

    assert!(item(&t.join("docs/a.txt")).is_none());

    // Something from another drive that a file manager put in this trash goes back there.
    let other = PathBuf::from(format!("/dev/shm/bloatmap-restore-{}", std::process::id()));
    std::fs::create_dir_all(&other).unwrap();
    if std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(&other).unwrap()) != std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(&t).unwrap()) {
        let trash = t.join("Trash");
        std::fs::write(trash.join("files/far"), "far").unwrap();
        std::fs::write(trash.join("info/far.trashinfo"), format!("[Trash Info]\nPath={}/far\n", other.display())).unwrap();
        let (it, info) = item_in(&trash.join("files/far"), &trash).unwrap();
        assert_eq!(restore(&it, &info).map_err(|e| e.msg).unwrap(), other.join("far"));
        assert_eq!(std::fs::read_to_string(other.join("far")).unwrap(), "far");
        assert!(!it.exists() && !info.exists());
    }
    std::fs::remove_dir_all(&other).unwrap();

    // Where the home trash is: links resolved, also when it isn't there yet; an empty or relative setting doesn't count.
    let t = std::fs::canonicalize(&t).unwrap();
    std::fs::create_dir_all(t.join("disk/share")).unwrap();
    std::fs::create_dir_all(t.join("me/.local")).unwrap();
    std::os::unix::fs::symlink(t.join("disk/share"), t.join("me/.local/share")).unwrap();
    for data in [None, Some(""), Some("rel")] { assert_eq!(home_in(data.map(Into::into), &t.join("me")), t.join("disk/share/Trash"), "{data:?}"); }
    assert_eq!(home_in(Some(t.join("disk")), &t.join("me")), t.join("disk/Trash"));
    std::fs::remove_dir_all(&t).unwrap();
}
