//! Restore from the desktop trash (freedesktop.org Trash spec): `<trash>/files/<name>` holds the item,
//! `<trash>/info/<name>.trashinfo` holds `Path=<original, percent-encoded>`. Trash dirs are
//! `~/.local/share/Trash`, `<topdir>/.Trash-<uid>` and `<topdir>/.Trash/<uid>`; the last two may store
//! paths relative to `<topdir>`.
use std::io::{Error, ErrorKind, Result};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// If `path` is in a trash, the trashed top-level item that contains it and that item's .trashinfo file.
pub fn item(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut a = path;
    while let Some(files) = a.parent() {
        let trash = files.parent()?;
        if files.file_name()? == "files" {
            let info = trash.join("info").join(format!("{}.trashinfo", a.file_name()?.to_string_lossy()));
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
    if p.is_absolute() { return Ok(p); }
    // Relative paths are relative to the top of the drive the trash lives on.
    let trash = info.parent().and_then(Path::parent).ok_or_else(|| Error::new(ErrorKind::InvalidData, "bad trash layout"))?;
    let top = if trash.parent().and_then(Path::file_name).is_some_and(|n| n == ".Trash") { trash.parent().and_then(Path::parent) } else { trash.parent() };
    Ok(top.ok_or_else(|| Error::new(ErrorKind::InvalidData, "bad trash layout"))?.join(p))
}

/// Move a trashed item back to where it was deleted from. Never overwrites: if something is already
/// there, nothing moves. Returns the restored path.
pub fn restore(item: &Path, info: &Path) -> Result<PathBuf> {
    let dest = original(info)?;
    if let Some(parent) = dest.parent() { std::fs::create_dir_all(parent)?; }
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, item, CWD, &dest, RenameFlags::NOREPLACE).map_err(|e| {
        if e == rustix::io::Errno::EXIST { Error::new(ErrorKind::AlreadyExists, format!("{} already exists", dest.display())) } else { e.into() }
    })?;
    std::fs::remove_file(info)?; // the item is back; a leftover .trashinfo would only show a ghost entry
    Ok(dest)
}

fn percent_decode(s: &[u8]) -> Vec<u8> {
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
    let (it, info) = item(&trash.join("files/my dir/ü.txt")).unwrap();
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
    let (it, info) = item(&trash.join("files/a.txt")).unwrap();
    assert_eq!(original(&info).unwrap(), t.join("docs/a.txt"));
    assert_eq!(restore(&it, &info).unwrap_err().kind(), ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read_to_string(t.join("docs/a.txt")).unwrap(), "keep me");
    assert!(it.exists() && info.exists());

    assert!(item(&t.join("docs/a.txt")).is_none());
    std::fs::remove_dir_all(&t).unwrap();
}
