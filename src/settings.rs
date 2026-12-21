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
    pub show_folders: bool,    // left panel
    pub show_details: bool,    // right panel
    pub updates: Check,        // what to look for at startup
    pub skipped: String,       // a version not to mention again
}

impl Default for Settings {
    fn default() -> Self {
        Settings { theme: ThemeMode::System, scale: 1.0, labels: true, animate: true, binary_units: false, reopen_last: false,
            last_folder: None, confirm_trash: false, show_folders: true, show_details: true, updates: Check::Ask, skipped: String::new() }
    }
}

pub fn path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("bloatmap/settings.conf")
}

pub fn load() -> Settings { parse(&std::fs::read_to_string(path()).unwrap_or_default()) }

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
            "last_folder" => s.last_folder = (!v.is_empty()).then(|| PathBuf::from(v)),
            "confirm_trash" => s.confirm_trash = b(s.confirm_trash),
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
    let last = s.last_folder.as_deref().map_or(String::new(), |p| p.display().to_string());
    format!("theme = {theme}\nscale = {}\nlabels = {}\nanimate = {}\nbinary_units = {}\nreopen_last = {}\nlast_folder = {last}\nconfirm_trash = {}\nshow_folders = {}\nshow_details = {}\nupdates = {updates}\nskipped = {}\n",
        s.scale, s.labels, s.animate, s.binary_units, s.reopen_last, s.confirm_trash, s.show_folders, s.show_details, s.skipped)
}

/// Write atomically (temp file + rename) so a crash mid-save can't leave a half-written file.
pub fn save(s: &Settings) -> std::io::Result<()> { save_to(&path(), s) }

fn save_to(p: &Path, s: &Settings) -> std::io::Result<()> {
    std::fs::create_dir_all(p.parent().unwrap_or(Path::new(".")))?;
    let tmp = p.with_extension("conf.tmp");
    std::fs::write(&tmp, render(s))?;
    std::fs::rename(tmp, p)
}

#[test]
fn settings_round_trip_and_ignore_junk() {
    let s = Settings { theme: ThemeMode::Light, scale: 1.25, labels: false, binary_units: true, reopen_last: true,
        last_folder: Some("/data/my files".into()), confirm_trash: true, show_details: false, updates: Check::Security, skipped: "0.1.0".into(), ..Default::default() };
    let p = std::env::temp_dir().join(format!("bloatmap-settings-{}/bloatmap/settings.conf", std::process::id()));
    save_to(&p, &s).unwrap();
    assert_eq!(parse(&std::fs::read_to_string(&p).unwrap()), s);
    std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).unwrap();
    // Unknown keys, bad values and out-of-range sizes fall back to defaults.
    assert_eq!(parse("theme = purple\nscale = 9\nlabels = maybe\nwhatever = 1\nnot a line"), Settings::default());
}
