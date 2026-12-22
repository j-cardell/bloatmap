//! Handing things to the desktop (open, reveal in the file manager, terminal here) and running bloatmap
//! as root through pkexec: a whole root instance, or file operations after one password.
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The .AppImage file this copy was started from, if any (set once in main).
pub static APPIMAGE: OnceLock<std::ffi::OsString> = OnceLock::new();

/// Where the AppImage runtime should unpack when pkexec re-runs us as root. Left to itself it uses
/// `/tmp/appimage_extracted_<md5-of-the-release>`, a path every local user can guess and, since the
/// runtime reuses an existing dir and skips same-size files, pre-plant an `AppRun` in — which root would
/// then execute. A directory only this user (and root) can write closes that: XDG_RUNTIME_DIR
/// (/run/user/<uid>, mode 700) if it fits, else a private ~/.cache/bloatmap. Returns the dir to set as
/// TMPDIR; without one we refuse to run as root rather than fall back to /tmp.
fn private_tmpdir() -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    let uid = rustix::process::getuid().as_raw();
    let ours = |p: &Path| std::fs::metadata(p).ok().filter(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0).is_some();
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| ours(d)) { return Ok(d); }
    let none = || std::io::Error::other("no private folder to unpack the AppImage in for root");
    let d = PathBuf::from(std::env::var_os("HOME").ok_or_else(none)?).join(".cache/bloatmap");
    std::fs::create_dir_all(&d)?;
    std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    if ours(&d) { Ok(d) } else { Err(none()) }
}

fn tmpdir_arg() -> std::io::Result<std::ffi::OsString> {
    let mut a = std::ffi::OsString::from("TMPDIR=");
    a.push(private_tmpdir()?);
    Ok(a)
}

/// The limit on open files bloatmap was started with (set once in main, which raises it).
pub static OPEN_FILES: OnceLock<rustix::process::Rlimit> = OnceLock::new();

/// Start `cmd` with the limit on open files we were started with.
fn with_old_limit(mut cmd: Command) -> Command {
    use std::os::unix::process::CommandExt;
    if let Some(l) = OPEN_FILES.get() {
        let l = *l;
        // SAFETY: runs after fork, where only simple system calls are allowed; this is one.
        unsafe { cmd.pre_exec(move || Ok(rustix::process::setrlimit(rustix::process::Resource::Nofile, l)?)); }
    }
    cmd
}

/// When bloatmap runs as root (started by "Rescan as root"), open apps as the real user, never as root.
fn as_user(cmd: Command) -> Command {
    match std::env::var("BLOATMAP_REAL_USER") {
        Ok(user) if rustix::process::geteuid().is_root() => {
            let mut c = Command::new("runuser");
            c.args(["-u", &user, "--"]).arg(cmd.get_program()).args(cmd.get_args());
            if let Some(d) = cmd.get_current_dir() { c.current_dir(d); }
            with_old_limit(c)
        }
        _ => with_old_limit(cmd),
    }
}

/// Run in the background and reap the child so it never lingers as a zombie.
fn spawn(cmd: Command) -> std::io::Result<()> {
    let mut cmd = as_user(cmd);
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || { let _ = child.wait(); });
    Ok(())
}

pub fn open(path: &Path) -> std::io::Result<()> {
    let mut c = Command::new("xdg-open");
    c.arg(path);
    spawn(c)
}

pub fn file_uri(path: &Path) -> String {
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) { s.push(b as char) } else { s.push_str(&format!("%{b:02X}")) }
    }
    s
}

/// Ask the file manager (org.freedesktop.FileManager1) to open the folder with the item selected;
/// if that service isn't there, open the containing folder instead.
pub fn reveal(path: &Path) -> std::io::Result<()> {
    let uri = file_uri(path);
    let parent = path.parent().unwrap_or(path).to_path_buf();
    std::thread::spawn(move || {
        let mut busctl = Command::new("busctl");
        busctl.args(["--user", "call", "org.freedesktop.FileManager1", "/org/freedesktop/FileManager1",
                     "org.freedesktop.FileManager1", "ShowItems", "ass", "1", &uri, ""]);
        let ok = as_user(busctl).status().is_ok_and(|s| s.success());
        if !ok { let mut c = Command::new("xdg-open"); c.arg(&parent); let _ = as_user(c).status(); }
    });
    Ok(())
}

/// Terminals we know how to point at a folder, in fallback order. The flag is used as `{flag}{dir}`;
/// a flag ending in a space is passed as two arguments.
const TERMINALS: &[(&str, &str)] = &[
    ("xdg-terminal-exec", ""), ("ghostty", "--working-directory="), ("kitty", "--directory "),
    ("foot", "--working-directory="), ("alacritty", "--working-directory "), ("wezterm", "start --cwd "),
    ("gnome-terminal", "--working-directory="), ("ptyxis", "--new-window --working-directory="), ("kgx", "--working-directory="),
    ("konsole", "--workdir "), ("xfce4-terminal", "--working-directory="), ("tilix", "--working-directory="),
    ("terminator", "--working-directory="), ("xterm", ""),
];

fn on_path(name: &str) -> bool {
    let p = Path::new(name);
    if p.is_absolute() { return p.exists(); }
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(name).is_file()))
}

pub fn terminal(dir: &Path) -> std::io::Result<()> {
    // $TERMINAL first, then the first known terminal that is installed.
    let term = std::env::var("TERMINAL").ok().filter(|t| !t.is_empty() && on_path(t))
        .or_else(|| TERMINALS.iter().map(|t| t.0).find(|t| on_path(t)).map(String::from))
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no terminal found; set $TERMINAL"))?;
    let name = Path::new(&term).file_name().and_then(|n| n.to_str()).unwrap_or("");
    let flag = TERMINALS.iter().find(|t| t.0 == name).map_or("", |t| t.1);
    let args = |c: &mut Command| {
        c.current_dir(dir); // the folder for terminals with no flag (xterm, xdg-terminal-exec, unknown ones)
        if let Some((words, last)) = flag.rsplit_once(' ') {
            c.args(words.split_whitespace()).arg(if last.is_empty() { dir.as_os_str().to_owned() } else { format!("{last}{}", dir.display()).into() });
        } else if !flag.is_empty() {
            c.arg(format!("{flag}{}", dir.display()));
        }
    };
    if name == "ghostty" {
        // A running single-instance ghostty ignores --working-directory on a plain launch and opens where
        // the focused terminal is; `+new-window` is the supported way. With no instance running, launch one.
        let (term, dir) = (term.clone(), dir.to_path_buf());
        std::thread::spawn(move || {
            let mut nw = Command::new(&term);
            nw.arg("+new-window").arg(format!("--working-directory={}", dir.display())).current_dir(&dir);
            if !as_user(nw).status().is_ok_and(|s| s.success()) {
                let mut c = Command::new(&term);
                c.arg(format!("--working-directory={}", dir.display())).current_dir(&dir);
                let _ = spawn(c);
            }
        });
        return Ok(());
    }
    let mut c = Command::new(&term);
    args(&mut c);
    spawn(c)
}

#[test]
fn uri_escapes_spaces_and_unicode() {
    assert_eq!(file_uri(Path::new("/home/a b/ü#.txt")), "file:///home/a%20b/%C3%BC%23.txt");
}

/// Run file operations as root, in order, after one password (pkexec asks every time: it doesn't
/// remember). Ok(false): the password dialog was dismissed.
pub fn as_root(ops: &[crate::ops::AsRoot]) -> Result<bool, crate::ops::Fail> {
    let fail = |msg: String, partial| crate::ops::Fail { msg, partial, denied: false };
    let mut c = Command::new("pkexec");
    match APPIMAGE.get() {
        Some(a) => {
            c.arg("env").arg(tmpdir_arg().map_err(|e| fail(e.to_string(), false))?);
            c.arg("APPIMAGE_EXTRACT_AND_RUN=1").arg(a);
        }
        None => { c.arg(std::env::current_exe().map_err(|e| fail(e.to_string(), false))?); }
    }
    if let Some((root, left)) = crate::backups::unlocked() {
        let until = (std::time::SystemTime::now() + left).duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        c.args(crate::ops::AsRoot::Unlock(root, until).args());
    }
    let out = c.args(ops.iter().flat_map(|o| o.args())).stdin(Stdio::null()).output().map_err(|e| fail(format!("couldn't start pkexec: {e}"), false))?;
    let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    match out.status.code() {
        Some(0) => Ok(true),
        Some(126 | 127) => Ok(false),
        Some(2) => Err(fail(msg, false)),
        _ => Err(fail(if msg.is_empty() { "the operation as root stopped unexpectedly".into() } else { msg }, true)),
    }
}

/// Start a second bloatmap as root on `path` through pkexec (the desktop's password dialog).
/// pkexec clears the environment, so pass what a Wayland app needs to reach this session.
/// Returns when pkexec exits: Ok(true) if the root instance ran, Ok(false) if authentication was refused.
pub fn relaunch_as_root(path: &Path) -> std::io::Result<bool> {
    // From an AppImage, run the .AppImage file itself: its private mount is unreadable to root.
    let (exe, appimage) = match APPIMAGE.get() {
        Some(a) => (a.into(), true),
        None => (std::env::current_exe()?, false),
    };
    let user = std::env::var("USER").unwrap_or_default();
    let mut c = Command::new("pkexec");
    c.arg("env");
    for k in ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "TERMINAL"] {
        if let Ok(v) = std::env::var(k) { c.arg(format!("{k}={v}")); }
    }
    if appimage {
        c.arg(tmpdir_arg()?);
        c.arg("APPIMAGE_EXTRACT_AND_RUN=1"); // root unpacks it instead of mounting
    }
    c.arg(format!("BLOATMAP_REAL_USER={user}")).arg(exe).arg(path);
    // 126/127: the password dialog was dismissed or authentication failed.
    Ok(!matches!(c.status()?.code(), Some(126 | 127)))
}
