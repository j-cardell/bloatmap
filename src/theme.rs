//! Follow the desktop theme. Dark or light comes from the settings portal (every desktop: GNOME, KDE,
//! Hyprland/wlroots via the GTK portal), then GNOME's setting, then GTK's prefer-dark. Colors come from
//! KDE's color scheme on KDE, otherwise the GTK colors file (Adwaita-style themes, matugen, pywal...),
//! then the Kvantum theme. Anything missing falls back to egui's own dark or light look.
use eframe::egui::{self, Color32, Visuals};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Theme {
    pub dark: bool,
    pub bg: Option<Color32>,     // panels
    pub fg: Option<Color32>,     // text
    pub view: Option<Color32>,   // text fields, map background
    pub card: Option<Color32>,   // menus, popups
    pub accent: Option<Color32>, // selection, focus
    pub source: &'static str,    // where the colors came from, for the side panel
}

pub fn detect() -> Theme { detect_in(&config_dir(), on_kde(), true) }

/// Without asking the desktop, which may not answer for a long time.
pub fn from_files() -> Theme { detect_in(&config_dir(), on_kde(), false) }

fn on_kde() -> bool { std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase().contains("kde") }

fn detect_in(conf: &Path, kde: bool, ask: bool) -> Theme {
    let mut t = Theme::default();
    type Reader = fn(&Path) -> Option<Theme>;
    let sources: [(&str, Reader); 3] = [("KDE colors", kde_colors), ("GTK colors", gtk_colors), ("Kvantum", kvantum_colors)];
    let order: &[usize] = if kde { &[0, 1, 2] } else { &[1, 2, 0] };
    for &k in order {
        if let Some(found) = (sources[k].1)(conf) { t = Theme { source: sources[k].0, ..found }; break; }
    }
    if ask { t.accent = portal_accent().or(t.accent).or_else(gnome_accent); }
    // Painted colors decide dark vs light when we have them; otherwise ask the desktop.
    t.dark = match t.bg {
        Some(bg) => luminance(bg) < 0.5,
        None => ask.then(|| portal_scheme().or_else(gnome_scheme)).flatten().or_else(|| gtk_prefers_dark(conf)).unwrap_or(true),
    };
    t
}

/// Re-detect whenever the theme can have changed, and send the new theme. No polling: inotify on the theme
/// folders (tools like matugen rewrite those files) plus the settings portal's change signal (dark/light
/// and accent switches on every desktop).
pub fn watch(ctx: egui::Context, mut last: Theme) -> Receiver<Theme> {
    let (out, rx) = channel();
    let (poke, pokes) = channel::<()>();
    let _ = poke.send(()); // look once now: at startup the desktop may not have answered in time
    let p = poke.clone();
    std::thread::spawn(move || watch_files(&config_dir(), p));
    std::thread::spawn(move || watch_portal(poke));
    std::thread::spawn(move || while pokes.recv().is_ok() {
        std::thread::sleep(Duration::from_millis(150)); // let the writer finish; one re-read per burst
        while pokes.try_recv().is_ok() {}
        let t = detect();
        if t != last { if out.send(t.clone()).is_err() { break; } ctx.request_repaint(); last = t; }
    });
    rx
}

/// Folders whose files hold theme colors. Whole folders, because writers often replace files by renaming.
fn theme_dirs(conf: &Path) -> Vec<PathBuf> {
    let mut v = vec![conf.join("gtk-4.0"), conf.join("gtk-3.0"), conf.join("Kvantum")];
    if let Some(name) = std::fs::read_to_string(conf.join("Kvantum/kvantum.kvconfig")).ok().and_then(|t| ini(&t, "General", "theme")) {
        v.push(conf.join("Kvantum").join(&name));
        v.push(Path::new("/usr/share/Kvantum").join(&name));
    }
    v
}

fn watch_files(conf: &Path, poke: Sender<()>) {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let flags = WatchFlags::CLOSE_WRITE | WatchFlags::MOVED_TO | WatchFlags::MOVED_FROM | WatchFlags::CREATE | WatchFlags::DELETE;
    loop {
        let Ok(fd) = inotify::init(CreateFlags::CLOEXEC) else { return };
        // In ~/.config itself only a few names matter (kdeglobals, or a theme folder appearing).
        let top = inotify::add_watch(&fd, conf, flags).ok();
        for d in theme_dirs(conf) { let _ = inotify::add_watch(&fd, &d, flags); }
        let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
        let mut events = inotify::Reader::new(&fd, &mut buf);
        while let Ok(e) = events.next() {
            let in_top = Some(e.wd()) == top;
            if in_top && !e.file_name().is_some_and(|n| matches!(n.to_bytes(), b"kdeglobals" | b"gtk-4.0" | b"gtk-3.0" | b"Kvantum")) { continue; }
            if poke.send(()).is_err() { return; }
            if in_top || e.file_name().is_some_and(|n| n.to_bytes() == b"kvantum.kvconfig") { break; } // the theme folders may be other ones now: watch again
        }
    }
}

fn watch_portal(poke: Sender<()>) {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    let busctl = ["busctl", "--user", "monitor", "--match", "type='signal',interface='org.freedesktop.portal.Settings',member='SettingChanged'"];
    let gdbus = ["gdbus", "monitor", "--session", "--dest", "org.freedesktop.portal.Desktop", "--object-path", "/org/freedesktop/portal/desktop"];
    for argv in [&busctl[..], &gdbus[..]] {
        let mut c = std::process::Command::new(argv[0]);
        c.args(&argv[1..]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        // SAFETY: prctl is async-signal-safe. The monitor dies with this thread, which lives as long as the app.
        unsafe { c.pre_exec(|| { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM); Ok(()) }); }
        let Ok(mut child) = c.spawn() else { continue };
        let out = child.stdout.take().unwrap();
        // The first line is the tool's own banner; every later line is part of a change signal.
        for _ in std::io::BufReader::new(out).lines().map_while(Result::ok).skip(1) {
            if poke.send(()).is_err() { let _ = child.kill(); return; }
        }
        let _ = child.wait(); // it may not work here: try the other
    }
}

/// egui visuals from the theme.
pub fn apply(ctx: &egui::Context, t: &Theme) {
    let mut v = if t.dark { Visuals::dark() } else { Visuals::light() };
    let bg = t.bg.unwrap_or(v.panel_fill);
    let fg = t.fg.unwrap_or(v.text_color());
    if t.bg.is_some() {
        v.panel_fill = bg;
        v.window_fill = t.card.unwrap_or(bg);
        v.extreme_bg_color = t.view.unwrap_or_else(|| mix(bg, if t.dark { Color32::BLACK } else { Color32::WHITE }, 0.3));
        v.faint_bg_color = mix(bg, fg, 0.04);
        for (w, k) in [(&mut v.widgets.noninteractive, 0.0), (&mut v.widgets.inactive, 0.08), (&mut v.widgets.hovered, 0.14), (&mut v.widgets.active, 0.2), (&mut v.widgets.open, 0.12)] {
            w.bg_fill = mix(bg, fg, k);
            w.weak_bg_fill = mix(bg, fg, k);
        }
        v.widgets.noninteractive.bg_stroke.color = mix(bg, fg, 0.12); // separators
    }
    if t.fg.is_some() { v.override_text_color = Some(fg); }
    if let Some(a) = t.accent {
        v.selection.bg_fill = mix(bg, a, 0.45);
        v.selection.stroke.color = v.strong_text_color(); // text on it: the accent itself is hard to read there
        v.hyperlink_color = a;
        v.widgets.hovered.bg_stroke.color = mix(bg, a, 0.6);
    }
    let theme = if t.dark { egui::Theme::Dark } else { egui::Theme::Light };
    ctx.set_theme(theme);
    ctx.set_visuals_of(theme, v);
}

fn luminance(c: Color32) -> f32 { (0.2126 * c.r() as f32 + 0.7152 * c.g() as f32 + 0.0722 * c.b() as f32) / 255.0 }

fn mix(a: Color32, b: Color32, k: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * k).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
}

/// "#rgb", "#rrggbb", "#aarrggbb" (Kvantum), "rgb(r,g,b)" / "rgba(...)", or "r,g,b" (KDE).
fn parse_color(s: &str) -> Option<Color32> {
    let s = s.trim().trim_end_matches(';').trim();
    if let Some(h) = s.strip_prefix('#') {
        let n = |i: usize, w: usize| u8::from_str_radix(&h.get(i..i + w)?.repeat(if w == 1 { 2 } else { 1 }), 16).ok();
        return match h.len() {
            3 => Some(Color32::from_rgb(n(0, 1)?, n(1, 1)?, n(2, 1)?)),
            6 => Some(Color32::from_rgb(n(0, 2)?, n(2, 2)?, n(4, 2)?)),
            8 => Some(Color32::from_rgb(n(2, 2)?, n(4, 2)?, n(6, 2)?)),
            _ => None,
        };
    }
    let inner = s.strip_prefix("rgba(").or_else(|| s.strip_prefix("rgb(")).map_or(s, |r| r.trim_end_matches(')'));
    let v: Vec<u8> = inner.split(',').take(3).filter_map(|x| x.trim().parse::<f32>().ok()).map(|x| x.round().clamp(0.0, 255.0) as u8).collect();
    (v.len() == 3).then(|| Color32::from_rgb(v[0], v[1], v[2]))
}

/// `@define-color name value;` from GTK 4 (then 3) user CSS: gtk.css and any *colors*.css beside it.
fn gtk_colors(conf: &Path) -> Option<Theme> {
    for dir in ["gtk-4.0", "gtk-3.0"] {
        let d = conf.join(dir);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&d).into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "css") && p.file_name().is_some_and(|n| n.to_string_lossy().contains("color"))).collect();
        files.sort();
        files.insert(0, d.join("gtk.css"));
        let mut defs: std::collections::HashMap<String, String> = Default::default();
        for f in files {
            for line in std::fs::read_to_string(f).unwrap_or_default().lines() {
                if let Some(rest) = line.trim().strip_prefix("@define-color") {
                    let mut it = rest.trim().splitn(2, char::is_whitespace);
                    if let (Some(k), Some(v)) = (it.next(), it.next()) { defs.insert(k.to_string(), v.trim().trim_end_matches(';').trim().to_string()); }
                }
            }
        }
        let get = |names: &[&str]| names.iter().find_map(|n| {
            let mut v = defs.get(*n)?.clone();
            for _ in 0..4 { match v.strip_prefix('@') { Some(r) => v = defs.get(r)?.clone(), None => break } } // @references
            parse_color(if v.starts_with('#') && v.len() == 9 { v.get(..7)? } else { &v }) // CSS has the transparency last
        });
        let bg = get(&["window_bg_color", "theme_bg_color"]);
        if bg.is_some() {
            return Some(Theme {
                bg, fg: get(&["window_fg_color", "theme_fg_color"]), view: get(&["view_bg_color", "theme_base_color"]),
                card: get(&["popover_bg_color"]), accent: get(&["accent_bg_color", "accent_color", "theme_selected_bg_color"]),
                ..Default::default()
            });
        }
    }
    None
}

/// Plain `key=value` lines of an INI section.
fn ini(text: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') { inside = line == format!("[{section}]"); continue; }
        if inside && let Some((k, v)) = line.split_once('=') && k.trim() == key { return Some(v.trim().to_string()); }
    }
    None
}

fn kde_colors(conf: &Path) -> Option<Theme> {
    let text = std::fs::read_to_string(conf.join("kdeglobals")).ok()?;
    let c = |sec: &str, key: &str| ini(&text, sec, key).and_then(|v| parse_color(&v));
    let bg = c("Colors:Window", "BackgroundNormal")?;
    Some(Theme { bg: Some(bg), fg: c("Colors:Window", "ForegroundNormal"), view: c("Colors:View", "BackgroundNormal"),
        card: c("Colors:View", "BackgroundNormal"), accent: c("General", "AccentColor").or_else(|| c("Colors:Selection", "BackgroundNormal")), ..Default::default() })
}

fn kvantum_colors(conf: &Path) -> Option<Theme> {
    let name = ini(&std::fs::read_to_string(conf.join("Kvantum/kvantum.kvconfig")).ok()?, "General", "theme")?;
    let file = [conf.join("Kvantum"), PathBuf::from("/usr/share/Kvantum")].iter()
        .map(|d| d.join(&name).join(format!("{name}.kvconfig"))).find(|p| p.is_file())?;
    let text = std::fs::read_to_string(file).ok()?;
    let c = |key: &str| ini(&text, "GeneralColors", key).and_then(|v| parse_color(&v));
    let bg = c("window.color")?;
    Some(Theme { bg: Some(bg), fg: c("window.text.color").or_else(|| c("text.color")), view: c("base.color"), card: c("base.color"), accent: c("highlight.color"), ..Default::default() })
}

/// Settings portal value; busctl (systemd) or gdbus (GLib), whichever exists.
fn portal(key: &str) -> Option<Vec<f64>> {
    let busctl = std::process::Command::new("busctl").args(["--user", "call", "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings", "ReadOne", "ss", "org.freedesktop.appearance", key]).output();
    let out = match busctl {
        Ok(o) if o.status.success() => o.stdout,
        _ => std::process::Command::new("gdbus").args(["call", "--session", "--dest", "org.freedesktop.portal.Desktop", "--object-path",
            "/org/freedesktop/portal/desktop", "--method", "org.freedesktop.portal.Settings.ReadOne", "org.freedesktop.appearance", key]).output().ok()
            .filter(|o| o.status.success())?.stdout,
    };
    // Both print the type then the numbers ("v u 1", "(<<uint32 1>>,)"); keep the numbers after any type name.
    let text = String::from_utf8_lossy(&out).replace("uint32", " ");
    Some(text.split(|c: char| !(c.is_ascii_digit() || c == '.')).filter_map(|s| s.parse().ok()).collect())
}

fn portal_scheme() -> Option<bool> {
    match portal("color-scheme")?.last()? { x if *x == 1.0 => Some(true), x if *x == 2.0 => Some(false), _ => None }
}

fn portal_accent() -> Option<Color32> {
    let v = portal("accent-color")?;
    let [r, g, b] = v[v.len().checked_sub(3)?..] else { return None };
    ((0.0..=1.0).contains(&r) && (0.0..=1.0).contains(&g) && (0.0..=1.0).contains(&b))
        .then(|| Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8))
}

fn gsettings(key: &str) -> Option<String> {
    // As root it reads root's settings, no use here, and leaves a folder of root's in your runtime folder: then your desktop can't save its own.
    if rustix::process::geteuid().is_root() { return None; }
    let o = std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.interface", key]).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).trim().trim_matches('\'').to_string())
}

fn gnome_scheme() -> Option<bool> {
    match gsettings("color-scheme")?.as_str() { "prefer-dark" => Some(true), "prefer-light" => Some(false), _ => None }
}

/// GNOME 47+ named accents (libadwaita's values). Only used when nothing else names an accent.
fn gnome_accent() -> Option<Color32> {
    let hex = match gsettings("accent-color")?.as_str() {
        "blue" => "#3584e4", "teal" => "#2190a4", "green" => "#3a944a", "yellow" => "#c88800", "orange" => "#ed5b00",
        "red" => "#e62d42", "pink" => "#d56199", "purple" => "#9141ac", "slate" => "#6f8396", _ => return None,
    };
    parse_color(hex)
}

fn gtk_prefers_dark(conf: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(conf.join("gtk-3.0/settings.ini")).ok()?;
    ini(&text, "Settings", "gtk-application-prefer-dark-theme").map(|v| v == "true" || v == "1")
}

#[test]
fn reads_gtk_kde_and_kvantum_colors() {
    assert_eq!(parse_color("#bcc3ff"), Some(Color32::from_rgb(0xbc, 0xc3, 0xff)));
    assert_eq!(parse_color("#fff"), Some(Color32::WHITE));
    assert_eq!(parse_color("#ff2e3440"), Some(Color32::from_rgb(0x2e, 0x34, 0x40)));
    assert_eq!(parse_color("49,54,59"), Some(Color32::from_rgb(49, 54, 59)));
    assert_eq!(parse_color("rgba(10, 20, 30, 0.5)"), Some(Color32::from_rgb(10, 20, 30)));

    let c = std::env::temp_dir().join(format!("bloatmap-theme-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&c);
    // Matugen-style GTK colors file, with an @reference.
    std::fs::create_dir_all(c.join("gtk-4.0")).unwrap();
    std::fs::write(c.join("gtk-4.0/dank-colors.css"), "@define-color accent_bg_color #bcc3ff;\n@define-color window_bg_color #1f1f25;\n@define-color window_fg_color #e4e1e9;\n@define-color card_bg_color rgba(255, 255, 255, 0.08);\n@define-color view_bg_color #11121380;\n").unwrap();
    assert_eq!(gtk_colors(&c).map(|t| (t.card, t.view)), Some((None, Some(Color32::from_rgb(0x11, 0x12, 0x13)))), "a see-through color isn't a solid one");
    std::fs::write(c.join("gtk-4.0/dank-colors.css"), "@define-color accent_bg_color #bcc3ff;\n@define-color window_bg_color #1f1f25;\n@define-color window_fg_color #e4e1e9;\n@define-color popover_bg_color @window_bg_color;\n").unwrap();
    // Kvantum (light) and KDE (light) too: GTK wins off KDE, KDE wins on KDE.
    std::fs::create_dir_all(c.join("Kvantum/Light")).unwrap();
    std::fs::write(c.join("Kvantum/kvantum.kvconfig"), "[General]\ntheme=Light\n").unwrap();
    std::fs::write(c.join("Kvantum/Light/Light.kvconfig"), "[GeneralColors]\nwindow.color=#eff0f1\ntext.color=#232627\nhighlight.color=#3daee9\n").unwrap();
    std::fs::write(c.join("kdeglobals"), "[Colors:Window]\nBackgroundNormal=239,240,241\nForegroundNormal=35,38,39\n[General]\nAccentColor=61,174,233\n").unwrap();

    let g = gtk_colors(&c).unwrap();
    assert_eq!((g.bg, g.card, g.accent), (parse_color("#1f1f25"), parse_color("#1f1f25"), parse_color("#bcc3ff")));
    let k = kde_colors(&c).unwrap();
    assert_eq!((k.bg, k.accent), (Some(Color32::from_rgb(239, 240, 241)), Some(Color32::from_rgb(61, 174, 233))));
    let kv = kvantum_colors(&c).unwrap();
    assert_eq!((kv.bg, kv.fg, kv.accent), (parse_color("#eff0f1"), parse_color("#232627"), parse_color("#3daee9")));

    let off_kde = detect_in(&c, false, false);
    assert_eq!((off_kde.source, off_kde.dark), ("GTK colors", true));
    let on_kde = detect_in(&c, true, false);
    assert_eq!((on_kde.source, on_kde.dark), ("KDE colors", false), "light colors make a light theme");
    std::fs::remove_file(c.join("gtk-4.0/dank-colors.css")).unwrap();
    assert_eq!(detect_in(&c, false, false).source, "Kvantum");
    std::fs::remove_dir_all(&c).unwrap();
}

#[test]
fn file_watch_reacts_to_theme_files_only() {
    let c = std::env::temp_dir().join(format!("bloatmap-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&c);
    std::fs::create_dir_all(c.join("gtk-4.0")).unwrap();
    let (tx, rx) = channel();
    let dir = c.clone();
    std::thread::spawn(move || watch_files(&dir, tx));
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(c.join("unrelated.conf"), "x").unwrap(); // other apps' config in ~/.config: ignored
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    std::fs::write(c.join("gtk-4.0/colors.css.tmp"), "@define-color window_bg_color #111;").unwrap();
    std::fs::rename(c.join("gtk-4.0/colors.css.tmp"), c.join("gtk-4.0/colors.css")).unwrap(); // replace by rename
    assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok(), "theme file change noticed");
    std::fs::create_dir_all(c.join("gtk-3.0")).unwrap(); // a theme folder appearing later is watched too
    while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(c.join("gtk-3.0/gtk.css"), "").unwrap();
    assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok(), "new folder watched");
    std::fs::remove_dir_all(&c).unwrap();
}
