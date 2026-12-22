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

/// Whose desktop this is, when bloatmap runs as root: programs are opened as that user, never as root.
/// `relaunched`: as "Rescan as root" passed it on; `sudo`: as sudo did.
fn real_user(relaunched: Option<String>, sudo: Option<String>) -> Result<String, String> {
    relaunched.into_iter().chain(sudo).find(|u| !u.is_empty() && u != "root")
        .ok_or_else(|| "bloatmap runs as root here and doesn't know who you are, and it opens nothing as root".into())
}

fn as_user(cmd: Command) -> Result<Command, String> {
    if !rustix::process::geteuid().is_root() { return Ok(with_old_limit(cmd)); }
    let user = real_user(std::env::var("BLOATMAP_REAL_USER").ok(), std::env::var("SUDO_USER").ok())?;
    let mut c = Command::new("runuser");
    c.args(["-u", &user, "--"]).arg(cmd.get_program()).args(cmd.get_args());
    if let Some(d) = cmd.get_current_dir() { c.current_dir(d); }
    Ok(with_old_limit(c))
}

/// Where to say that opening something failed.
pub type Report = Box<dyn FnOnce(String) + Send>;

/// Run a program to its end (some stay for as long as what they opened).
fn run(cmd: Command) -> Result<(), String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let began = std::time::Instant::now();
    let st = as_user(cmd)?.status().map_err(|e| format!("{name}: {e}"))?;
    // Later than that, it's how the program it opened ended, and nobody is waiting for this any more.
    if st.success() || began.elapsed() > std::time::Duration::from_secs(5) { Ok(()) } else { Err(format!("{name} failed ({st})")) }
}

/// Off the window's thread: starting a program in a folder on a dead share waits for the share.
fn in_background(what: String, report: Report, f: impl FnOnce() -> Result<(), String> + Send + 'static) {
    std::thread::spawn(move || if let Err(e) = f() { report(format!("Couldn't open {what}: {e}")); });
}

fn xdg_open(path: &Path) -> Result<(), String> {
    let mut c = Command::new("xdg-open");
    c.arg(path);
    run(c)
}

pub fn open(path: &Path, report: Report) {
    let path = path.to_path_buf();
    in_background(path.display().to_string(), report, move || xdg_open(&path));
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
pub fn reveal(path: &Path, report: Report) {
    let uri = file_uri(path);
    let parent = path.parent().unwrap_or(path).to_path_buf();
    in_background(parent.display().to_string(), report, move || {
        let mut busctl = Command::new("busctl");
        busctl.args(["--user", "call", "org.freedesktop.FileManager1", "/org/freedesktop/FileManager1",
                     "org.freedesktop.FileManager1", "ShowItems", "ass", "1", &uri, ""]);
        run(busctl).or_else(|_| xdg_open(&parent))
    });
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

pub fn terminal(dir: &Path, report: Report) {
    let dir = dir.to_path_buf();
    in_background("a terminal".into(), report, move || {
        // $TERMINAL first, then the first known terminal that is installed.
        let term = std::env::var("TERMINAL").ok().filter(|t| !t.is_empty() && on_path(t))
            .or_else(|| TERMINALS.iter().map(|t| t.0).find(|t| on_path(t)).map(String::from))
            .ok_or("no terminal found; set $TERMINAL")?;
        let name = Path::new(&term).file_name().and_then(|n| n.to_str()).unwrap_or("");
        // A running single-instance ghostty ignores --working-directory on a plain launch and opens where
        // the focused terminal is; `+new-window` is the supported way. With no instance running, launch one.
        if name == "ghostty" {
            let mut c = Command::new(&term);
            c.arg("+new-window").args(terminal_args(name, &dir)).current_dir(&dir);
            if run(c).is_ok() { return Ok(()); }
        }
        let mut c = Command::new(&term);
        c.args(terminal_args(name, &dir)).current_dir(&dir); // the folder for terminals with no flag (xterm, xdg-terminal-exec, unknown ones)
        run(c)
    });
}

fn terminal_args(name: &str, dir: &Path) -> Vec<std::ffi::OsString> {
    let flag = TERMINALS.iter().find(|t| t.0 == name).map_or("", |t| t.1);
    let (words, last) = flag.rsplit_once(' ').unwrap_or(("", flag));
    let mut out: Vec<std::ffi::OsString> = words.split_whitespace().map(Into::into).collect();
    if !flag.is_empty() { let mut a = std::ffi::OsString::from(last); a.push(dir); out.push(a); }
    out
}

#[test]
fn terminals_get_any_folder_name() {
    let dir = Path::new(<std::ffi::OsStr as OsStrExt>::from_bytes(b"/a b/\xff"));
    let args = |n| terminal_args(n, dir).iter().map(|a| a.as_bytes().to_vec()).collect::<Vec<_>>();
    assert_eq!(args("foot"), [b"--working-directory=/a b/\xff".to_vec()]);
    assert_eq!(args("kitty"), [b"--directory".to_vec(), b"/a b/\xff".to_vec()]);
    assert_eq!(args("ptyxis"), [b"--new-window".to_vec(), b"--working-directory=/a b/\xff".to_vec()]);
    assert!(args("xterm").is_empty() && args("something").is_empty());
}

#[test]
fn programs_are_never_opened_as_root() {
    let u = |a: &str, b: &str| real_user(Some(a.into()), Some(b.into()));
    assert_eq!(u("ann", ""), Ok("ann".into()));
    assert_eq!(real_user(None, Some("ann".into())), Ok("ann".into()));
    assert_eq!(u("", "ann"), Ok("ann".into()));
    assert!(u("root", "root").is_err() && real_user(None, None).is_err());
}

#[test]
fn uri_escapes_spaces_and_unicode() {
    assert_eq!(file_uri(Path::new("/home/a b/ü#.txt")), "file:///home/a%20b/%C3%BC%23.txt");
}

/// What the root helper says on stdout: that it's running, and after each operation that worked.
pub const STARTED: &str = "bloatmap: started";
pub const DONE: &str = "bloatmap: done";
pub fn tell(line: &str) { use std::io::Write; let mut o = std::io::stdout(); let _ = writeln!(o, "{line}").and_then(|()| o.flush()); }

/// Why an operation as root didn't happen when the password dialog was closed.
pub const DISMISSED: &str = "not authenticated";
/// And when you said no before that.
pub const DECLINED: &str = "you chose not to do it as root";

/// In full: pkexec would look up a plain `env` in the user's $PATH, and run whatever is found there as root.
const ENV: &str = "/usr/bin/env";

/// `program`, as `env` can start it.
fn for_env(program: &std::ffi::OsStr) -> std::io::Result<std::ffi::OsString> {
    if program.as_bytes().contains(&b'=') { // env would take it for a setting, and run the next argument instead
        return Err(std::io::Error::other("bloatmap can't be started as root from a path with \"=\" in it. Rename or move it"));
    }
    Ok(program.into())
}

/// This program, as `env` starts it from an AppImage.
fn appimage_args(a: &std::ffi::OsStr) -> std::io::Result<[std::ffi::OsString; 3]> {
    let a = for_env(a)?;
    Ok([tmpdir_arg()?, "APPIMAGE_EXTRACT_AND_RUN=1".into(), a])
}

/// `run` (that's `as_root`), but only after a yes. `ask` gets the operations and where to send the answer; if
/// nobody answers, that's a no. bloatmap asks for itself because the password prompt can't say what it's for,
/// and some computers are set up to skip it.
pub fn after_a_yes(ask: std::sync::mpsc::Sender<RootAsk>, run: impl Fn(&[crate::ops::AsRoot]) -> (usize, Option<crate::ops::Fail>))
    -> impl Fn(&[crate::ops::AsRoot]) -> (usize, Option<crate::ops::Fail>) {
    move |ops| {
        let (tx, answer) = std::sync::mpsc::channel();
        let _ = ask.send((ops.to_vec(), tx));
        if answer.recv() == Ok(true) { return run(ops); }
        (0, Some(crate::ops::Fail { msg: DECLINED.into(), partial: false, denied: false }))
    }
}
pub type RootAsk = (Vec<crate::ops::AsRoot>, std::sync::mpsc::Sender<bool>);

#[test]
fn nothing_runs_as_root_without_a_yes() {
    let ops = [crate::ops::AsRoot::Delete("/t/a".into())];
    for (answer, expected) in [(Some(true), 1), (Some(false), 0), (None, 0)] {
        let (tx, asks) = std::sync::mpsc::channel::<RootAsk>();
        let window = std::thread::spawn(move || { let (ops, yes) = asks.recv().unwrap(); if let Some(a) = answer { yes.send(a).unwrap(); } ops.len() });
        let ran = std::cell::Cell::new(0);
        let (n, e) = after_a_yes(tx, |_| { ran.set(ran.get() + 1); (1, None) })(&ops);
        assert_eq!((window.join().unwrap(), n, ran.get()), (1, expected, expected), "{answer:?}");
        assert_eq!(e.map(|e| e.msg), (expected == 0).then(|| DECLINED.to_string()));
    }
    // The window is gone altogether.
    let (tx, asks) = std::sync::mpsc::channel();
    drop(asks);
    assert_eq!(after_a_yes(tx, |_| panic!("ran"))(&ops).0, 0);
}

/// Run file operations as root, in order, after one password (pkexec asks every time: it doesn't
/// remember). How many worked, and why it stopped if that isn't all of them.
pub fn as_root(ops: &[crate::ops::AsRoot]) -> (usize, Option<crate::ops::Fail>) {
    let run = || -> std::io::Result<std::process::Output> {
        let mut c = Command::new("pkexec");
        match APPIMAGE.get() {
            Some(a) => { c.arg(ENV).args(appimage_args(a)?); }
            None => { c.arg(std::env::current_exe()?); }
        }
        if crate::ops::NETWORK_CHANGES.load(std::sync::atomic::Ordering::Relaxed) { c.arg(crate::ops::NETWORK_FLAG); }
        unlock_too(&mut c);
        c.args(ops.iter().flat_map(|o| o.args())).stdin(Stdio::null()).output()
            .map_err(|e| if e.raw_os_error() == Some(libc::E2BIG) { std::io::Error::other("too many items to do as root in one go. Pick fewer, or the folder they're in") }
                else { std::io::Error::new(e.kind(), format!("couldn't start pkexec: {e}")) })
    };
    match run() {
        Ok(out) => outcome(out.status.code(), &out.stdout, &out.stderr, ops.len()),
        Err(e) => (0, Some(crate::ops::Fail { msg: e.to_string(), partial: false, denied: false })),
    }
}

/// What came of `n` operations as root, from the helper's exit code and what it said. If it never said it
/// started, the code is from pkexec or env, and nothing was changed.
fn outcome(code: Option<i32>, stdout: &[u8], stderr: &[u8], n: usize) -> (usize, Option<crate::ops::Fail>) {
    let said = |what: &str| stdout.split(|&b| b == b'\n').filter(|l| *l == what.as_bytes()).count();
    let msg = String::from_utf8_lossy(stderr).trim().to_string();
    let fail = |msg: &str, partial| Some(crate::ops::Fail { msg: msg.into(), partial, denied: false });
    let or = |other: &'static str| if msg.is_empty() { other } else { &msg };
    let finished = said(DONE).min(n);
    match code {
        Some(0) if finished == n => (n, None),
        // It ended well without saying it did what was asked: whatever that was, it wasn't this bloatmap.
        Some(0) => (finished, fail("root didn't say what it did, so it isn't known if anything was changed", true)),
        Some(2) if said(STARTED) > 0 => (finished, fail(or("refused"), false)),
        _ if said(STARTED) > 0 => (finished, fail(or("the operation as root stopped unexpectedly"), true)),
        Some(126) if msg.contains("dismissed") => (0, fail(DISMISSED, false)),
        _ => (0, fail(&format!("couldn't do it as root: {}", or("pkexec stopped unexpectedly").trim_start_matches("Error executing command as another user: ").lines().next().unwrap_or_default()), false)),
    }
}

#[test]
fn only_a_dismissed_password_counts_as_cancelled() {
    let o = |code, stdout: &str, stderr: &str| { let (k, e) = outcome(code, stdout.as_bytes(), stderr.as_bytes(), 3); (k, e.map(|e| (e.msg, e.partial))) };
    let (s, d) = (format!("{STARTED}\n"), format!("{DONE}\n"));
    assert_eq!(o(Some(0), &format!("{s}{d}{d}{d}"), ""), (3, None));
    for silent in ["", &s, "hello\n"] {
        let (k, e) = o(Some(0), silent, "");
        assert!(k == 0 && e.is_some_and(|(_, partial)| partial), "nobody said it was done: {silent:?}");
    }
    assert_eq!(o(Some(126), "", "Error executing command as another user: Request dismissed\n"), (0, Some((DISMISSED.into(), false))));
    let (_, e) = o(Some(127), "", "Error executing command as another user: Not authorized\n\nThis incident has been reported.\n");
    assert_eq!(e, Some(("couldn't do it as root: Not authorized".into(), false)));
    let (_, e) = o(Some(126), "", "env: '/x/bloatmap.AppImage': Permission denied\n");
    assert!(e.is_some_and(|(m, p)| m.contains("Permission denied") && !p), "not the password's fault: say what was");
    // The helper ran: killed (an AppImage makes that 127), or stopped at the third.
    let (k, e) = o(Some(127), &format!("{s}{d}"), "");
    assert!(k == 1 && e.is_some_and(|(_, partial)| partial), "something may have been changed");
    assert_eq!(o(None, &s, "").1.map(|e| e.1), Some(true));
    assert_eq!(o(Some(3), &format!("{s}{d}{d}"), "“c”: no\n"), (2, Some(("“c”: no".into(), true))));
    assert_eq!(o(Some(2), &s, "“a”: no\n"), (0, Some(("“a”: no".into(), false))));
    assert!(appimage_args("/x/a=b.AppImage".as_ref()).unwrap_err().to_string().contains("\"=\""));
}

/// Pass on that a backup is unlocked, and until when.
fn unlock_too(c: &mut Command) {
    if let Some((root, left)) = crate::backups::unlocked() {
        let until = (std::time::SystemTime::now() + left).duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        c.args(crate::ops::AsRoot::Unlock(root, until).args());
    }
}

/// Start a second bloatmap as root on `path` through pkexec (the desktop's password dialog).
/// pkexec clears the environment, so pass what a Wayland app needs to reach this session.
/// Returns when pkexec exits: Ok(true) if the root instance ran, Ok(false) if the password dialog was closed.
pub fn relaunch_as_root(path: &Path) -> std::io::Result<bool> {
    // From an AppImage, run the .AppImage file itself: its private mount is unreadable to root.
    let user = std::env::var("USER").unwrap_or_default();
    let mut c = Command::new("pkexec");
    c.arg(ENV);
    for k in ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "TERMINAL"] {
        if let Ok(v) = std::env::var(k) { c.arg(format!("{k}={v}")); }
    }
    c.arg(format!("BLOATMAP_REAL_USER={user}"));
    match APPIMAGE.get() {
        Some(a) => { c.args(appimage_args(a)?); } // root unpacks it instead of mounting
        None => { c.arg(for_env(std::env::current_exe()?.as_os_str())?); }
    }
    // Its stderr goes straight to ours: through a pipe, whatever it says after this window closes would be lost,
    // and programs it starts would inherit a broken one.
    let status = c.arg(path).status().map_err(|e| std::io::Error::new(e.kind(), format!("couldn't start pkexec: {e}")))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(126) => Ok(false), // shortcut: env also says 126 if root can't run the file; the reason is on the console
        Some(127) => Err(std::io::Error::other("not authorized, or it couldn't be started as root (the console says which)")),
        _ => Err(std::io::Error::other(format!("the root window stopped unexpectedly ({status})"))),
    }
}
