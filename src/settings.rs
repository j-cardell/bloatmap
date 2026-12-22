//! Preferences, kept in `$XDG_CONFIG_HOME/bloatmap/settings.conf` as plain `key = value` lines.
//! Unknown keys and bad values are ignored, so an old or hand-edited file never stops the app.
use crate::updates::Check;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ThemeMode { System, Dark, Light }

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub theme: ThemeMode,
    pub scale: f32,            // interface size, 1.0 = 100%
    pub labels: bool,          // folder names on the map
    pub animate: bool,         // smooth zoom
    pub binary_units: bool,    // GiB (1024) instead of GB (1000)
    pub reopen_last: bool,     // start in the last folder instead of home
    pub last_folder: Option<PathBuf>,
    pub confirm_trash: bool,
    pub network_changes: bool, // delete, move and rename on network drives too
    pub show_folders: bool,    // left panel
    pub show_details: bool,    // right panel
    pub updates: Check,        // what to look for at startup
    pub skipped: String,       // a version not to mention again
}

impl Default for Settings {
    fn default() -> Self {
        Settings { theme: ThemeMode::System, scale: 1.0, labels: true, animate: true, binary_units: false, reopen_last: false,
            last_folder: None, confirm_trash: false, network_changes: false, show_folders: true, show_details: true, updates: Check::Ask, skipped: String::new() }
    }
}

pub fn path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("bloatmap/settings.conf")
}

pub fn load() -> Settings { load_from(&path()).unwrap_or_default() }

fn load_from(p: &Path) -> std::io::Result<Settings> {
    match std::fs::read(p) {
        Ok(b) => Ok(parse(&String::from_utf8_lossy(&b))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(e),
    }
}

fn parse(text: &str) -> Settings {
    let mut s = Settings::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        let b = |d: bool| match v { "true" => true, "false" => false, _ => d };
        match k {
            "theme" => s.theme = match v { "dark" => ThemeMode::Dark, "light" => ThemeMode::Light, _ => ThemeMode::System },
            "scale" => s.scale = v.parse::<f32>().ok().filter(|x| (0.5..=2.0).contains(x)).unwrap_or(1.0),
            "labels" => s.labels = b(s.labels),
            "animate" => s.animate = b(s.animate),
            "binary_units" => s.binary_units = b(s.binary_units),
            "reopen_last" => s.reopen_last = b(s.reopen_last),
            "last_folder" => s.last_folder = (!v.is_empty()).then(|| std::os::unix::ffi::OsStringExt::from_vec(crate::trash::percent_decode(v.as_bytes()))).map(|s: std::ffi::OsString| s.into()),
            "confirm_trash" => s.confirm_trash = b(s.confirm_trash),
            "network_changes" => s.network_changes = b(s.network_changes),
            "show_folders" => s.show_folders = b(s.show_folders),
            "show_details" => s.show_details = b(s.show_details),
            "updates" => s.updates = match v { "all" => Check::All, "security" => Check::Security, "never" => Check::Never, _ => Check::Ask },
            "skipped" => s.skipped = v.to_string(),
            _ => {}
        }
    }
    s
}

fn render(s: &Settings) -> String {
    let theme = match s.theme { ThemeMode::System => "system", ThemeMode::Dark => "dark", ThemeMode::Light => "light" };
    let updates = match s.updates { Check::Ask => "ask", Check::All => "all", Check::Security => "security", Check::Never => "never" };
    let last = s.last_folder.as_deref().map_or(String::new(), |p| crate::actions::file_uri(p)["file://".len()..].to_string()); // any name fits on the line that way
    format!("theme = {theme}\nscale = {}\nlabels = {}\nanimate = {}\nbinary_units = {}\nreopen_last = {}\nlast_folder = {last}\nconfirm_trash = {}\nnetwork_changes = {}\nshow_folders = {}\nshow_details = {}\nupdates = {updates}\nskipped = {}\n",
        s.scale, s.labels, s.animate, s.binary_units, s.reopen_last, s.confirm_trash, s.network_changes, s.show_folders, s.show_details, s.skipped)
}

/// Save what changed in `s` since it was `before`, and leave the rest as it is in the file: another window may
/// have changed that. A file that can't be read isn't replaced.
pub fn save(s: &Settings, before: &Settings) -> std::io::Result<()> { save_to(&path(), s, before) }

fn save_to(p: &Path, s: &Settings, before: &Settings) -> std::io::Result<()> {
    let p = &std::fs::canonicalize(p).unwrap_or_else(|_| p.into()); // it may be a link to where someone keeps their settings
    let (now, new, old) = (render(&load_from(p)?), render(s), render(before));
    let text: String = now.lines().zip(new.lines()).zip(old.lines()).map(|((now, new), old)| format!("{}\n", if new != old { new } else { now })).collect();
    std::fs::create_dir_all(p.parent().unwrap_or(Path::new(".")))?;
    // Written aside and renamed, so a crash can't leave half a file.
    let tmp = p.with_extension(format!("conf.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, p)).inspect_err(|_| { let _ = std::fs::remove_file(&tmp); })
}

#[test]
fn settings_round_trip_and_ignore_junk() {
    let s = Settings { theme: ThemeMode::Light, scale: 1.25, labels: false, binary_units: true, reopen_last: true,
        last_folder: Some("/data/my files".into()), confirm_trash: true, network_changes: true, show_details: false, updates: Check::Security, skipped: "0.1.0".into(), ..Default::default() };
    let p = std::env::temp_dir().join(format!("bloatmap-settings-{}/bloatmap/settings.conf", std::process::id()));
    save_to(&p, &s, &Settings::default()).unwrap();
    assert_eq!(parse(&std::fs::read_to_string(&p).unwrap()), s);
    // Another window, open since before that, changes one thing: only that changes in the file.
    let old = Settings::default();
    save_to(&p, &Settings { animate: false, ..old.clone() }, &old).unwrap();
    assert_eq!(load_from(&p).unwrap(), Settings { animate: false, ..s.clone() });
    // Names that would break a line or aren't text.
    for name in [&b"/x/ end "[..], b"/x/a\ntheme = dark", b"/x/\xff%41"] {
        let f = Settings { last_folder: Some(PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name))), ..Default::default() };
        assert_eq!(parse(&render(&f)), f);
    }
    // One stray byte doesn't reset everything, and a file that can't be read isn't replaced.
    std::fs::write(&p, b"# caf\xe9\nscale = 1.5\n").unwrap();
    assert_eq!(load_from(&p).unwrap().scale, 1.5);
    std::fs::remove_file(&p).unwrap();
    std::os::unix::fs::symlink(&p, &p).unwrap(); // a link to itself: can't be read, even as root
    assert!(save_to(&p, &s, &old).is_err() && p.is_symlink());
    std::fs::remove_file(&p).unwrap();
    // Kept elsewhere, with a link to it.
    let real = p.with_file_name("dotfiles");
    std::fs::write(&real, "scale = 1.5\n").unwrap();
    std::os::unix::fs::symlink(&real, &p).unwrap();
    save_to(&p, &Settings { labels: false, ..old.clone() }, &old).unwrap();
    assert!(p.is_symlink() && std::fs::read_to_string(&real).unwrap().contains("labels = false") && load_from(&p).unwrap().scale == 1.5);
    assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 2, "nothing left behind");
    std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).unwrap();
    // Unknown keys, bad values and out-of-range sizes fall back to defaults.
    assert_eq!(parse("theme = purple\nscale = 9\nlabels = maybe\nwhatever = 1\nnot a line"), Settings::default());
}
