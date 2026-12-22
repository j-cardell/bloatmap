use crate::render::{Draw, Instance};
use crate::scan::{self, Progress};
use crate::tree::*;
use crate::collections::{self, Collection};
use crate::{actions, layout, ops};
use crate::settings::{Settings, ThemeMode};
use crate::updates::{self, Check, Update};
use crate::backups::{self, Found, Tier};
use eframe::egui::{self, Color32, Pos2, Rect};
use eframe::egui_wgpu;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const ANIM: f32 = 0.15;

/// What's on screen. Selected collections are OR'd, selected file types are OR'd, and the two are AND'd:
/// "Images in Games", "Images + Video in Games + Caches". An empty set means no restriction.
#[derive(Clone, Copy, PartialEq, Default, Debug)]
struct Filter { colls: u32, kinds: u32, age: u8 } // age: 0 = any, else 1 + an index into AGES

/// "Not changed in": by last modified time, since many systems (btrfs with noatime) never record opens.
const AGES: [(&str, u16); 4] = [("6 months", 183), ("1 year", 365), ("2 years", 730), ("5 years", 1826)];

impl Filter {
    fn is_all(self) -> bool { self.colls == 0 && self.kinds == 0 && self.age == 0 }
    /// Type and age filters hide files inside folders (collections show whole folders).
    fn hides_files(self) -> bool { self.kinds != 0 || self.age != 0 }
    /// Whether a file passes the type and age parts (collections pick the subtree instead).
    fn keeps(self, n: &Node, today: u16) -> bool {
        (self.kinds == 0 || self.kinds & 1 << n.kind != 0) && (self.age == 0 || n.days <= today.saturating_sub(AGES[self.age as usize - 1].1))
    }
}

/// Map items that can be changed: not the view's own root, not snapshots, other mounts or unreadable folders,
/// and no folder while a type or age filter hides some of its files (moving or deleting it takes those too).
fn editable(t: &Tree, f: Filter, i: usize) -> bool {
    i != 0 && i < t.nodes.len() && t.nodes[i].flags & SKIPPED == 0 && !(f.hides_files() && t.is_dir(i))
}

/// Bytes not changed in each of AGES, over files of the filter's types (any age), reachable from the root.
fn age_totals(t: &Tree, f: Filter, today: u16) -> [u64; AGES.len()] {
    let mut out = [0; AGES.len()];
    let f = Filter { age: 0, ..f };
    let mut stack = vec![0usize];
    while let Some(i) = stack.pop() {
        let n = &t.nodes[i];
        if n.flags & DIR == 0 && f.keeps(n, today) {
            for (k, a) in AGES.iter().enumerate() { if n.days <= today.saturating_sub(a.1) { out[k] += n.size; } }
        }
        if n.flags & SKIPPED == 0 { stack.extend(t.children(i)); }
    }
    out
}

/// "3 years ago", for a file's last change.
fn ago(days: u16, today: u16) -> String {
    match today.saturating_sub(days) {
        0 => "today".into(),
        1 => "yesterday".into(),
        d @ 2..=60 => format!("{d} days ago"),
        d @ 61..=729 => format!("{} months ago", d / 30),
        d => format!("{} years ago", d / 365),
    }
}

/// Bytes per file type over the files reachable from the root.
fn kind_totals(t: &Tree) -> [u64; KINDS.len()] {
    let mut out = [0; KINDS.len()];
    let mut stack = vec![0usize];
    while let Some(i) = stack.pop() {
        let n = &t.nodes[i];
        if n.flags & DIR == 0 { out[n.kind as usize] += n.size; }
        if n.flags & SKIPPED == 0 { stack.extend(t.children(i)); }
    }
    out
}

/// "Frees if deleted" for the node the menu is open on, computed in the background.
struct FreesCheck { key: (u64, usize), job: Arc<crate::frees::Job>, rx: Receiver<Option<crate::frees::Frees>>, result: Option<crate::frees::Frees> }

/// Duplicate finder: a background search over the current view, then a results window with merges.
struct Dupes {
    title: String,
    job: Arc<crate::dupes::Job>,
    rx: Receiver<Option<Vec<crate::dupes::Group>>>,
    groups: Vec<(crate::dupes::Group, MergeState)>,
    done: bool,
    open: bool,
    cancelled: Option<Instant>, // when a search was told to stop
    closed_merging: bool, // the window was closed during a merge
    merging: Option<Receiver<(usize, crate::dupes::Group, Option<String>)>>, // the group afterwards, and what went wrong
}

impl Dupes { fn busy(&self) -> bool { !self.done || self.merging.is_some() } }

#[derive(Clone, PartialEq)]
enum MergeState { Pending, Merging, Merged, Failed(String) }

// `prev_root`: where to go back to if the scan is given up. `cancelled`: when Cancel was pressed.
struct Scan { progress: Arc<Progress>, rx: Receiver<std::io::Result<Tree>>, started: Instant, target: Option<usize>, prev_root: PathBuf, cancelled: Option<Instant> }

pub struct App {
    root: PathBuf,
    scan: Option<Scan>,
    full: Arc<Tree>,             // everything scanned
    tree: Arc<Tree>,             // what's on screen: `full`, or one collection of it
    collections: Vec<Collection>,
    filter: Filter,
    full_kinds: [u64; KINDS.len()], // file-type totals of the whole scan
    view_kinds: [u64; KINDS.len()], // file-type totals inside the selected collections (the clickable list)
    view_ages: [u64; AGES.len()], // bytes not changed in each of AGES, of the selected types, in the selected collections
    tree_version: u64,
    scan_secs: f32,
    // Layout lives on a worker thread; the UI only ever reads finished results.
    layout_tx: Sender<(u64, u64, layout::Layout)>,
    layout_rx: Receiver<(u64, u64, layout::Layout)>,
    layout_version: u64, // tree version the current rects belong to
    layout_seq: u64,     // newest layout request; older results are dropped
    layout_applied: u64,
    layout_view: [f32; 4], // view the current layout was detailed for
    last_view_change: Instant,
    screen: [f32; 2],
    rects: Vec<[f32; 4]>,
    world: [f32; 2],
    drawn: Option<(u64, Arc<Vec<Instance>>)>, // the newest layout's number and blocks
    part: [f32; 4], // the part of the current folder that was on screen, to go back to once the changed tree is laid out
    resize_since: Option<(f32, Instant)>,
    focus: usize,
    view: [f32; 4],
    anim: Option<([f32; 4], [f32; 4], Instant)>,
    menu_target: Option<(usize, u64)>, // node and the tree_version it belongs to: an index from another view is meaningless
    toast: Option<(String, Instant, bool)>, // message, when it appeared, whether it's good news
    failures: Vec<String>, // operations that failed, on screen until dismissed: a long copy can fail while nobody's looking
    update_rx: Option<(Receiver<updates::Answer>, bool)>, // a running check, and whether you asked for it
    update: Option<Update>, // on offer in the strip
    asked_all: bool, // said no to hearing about every version: ask about security ones
    frees: Vec<FreesCheck>,
    dupes: Option<Dupes>,
    theme: crate::theme::Theme,
    theme_rx: Receiver<crate::theme::Theme>,
    pending_zoom: Option<usize>,          // zoom here once the layout has drawn it (it may be too small right now)
    expanded: std::collections::HashSet<usize>, // folders open in the Folders panel (indices of `tree`)
    panel_focus: usize,                   // focus the Folders panel last synced to
    goto: String,                         // the Go to folder box
    goto_list: (String, Vec<String>),     // suggestions for the text they were computed from
    kind_totals: [u64; KINDS.len()],
    skipped: [usize; 4], // snapshots, other drives, no access, read only in part
    hidden: usize, // folders without access in the whole scan, whatever is on screen
    file_count: usize,
    fs_line: String,
    fs_network: bool, // the scanned folder is on a network drive
    places: (Option<Instant>, Vec<(String, PathBuf)>), // the Places menu, looked up again every few seconds
    places_rx: Option<Receiver<Vec<(String, PathBuf)>>>,
    notes: (Sender<String>, Receiver<String>), // what went wrong opening things, from their threads
    row_focus: Option<usize>, // the row in the Folders panel that Tab went to
    is_root: bool,
    confirm_root: bool,
    closing: bool, // you closed the window while something was running: ask
    relaunch: Option<Receiver<std::io::Result<bool>>>,
    op: Option<Op>,
    undo: Vec<(String, ops::Undo)>, // newest last; Ctrl+Z pops
    undo_older: bool, // the last operation can't be undone, so Ctrl+Z would hit one before it: say so first
    undo_new: bool, // whether the last operation put something on it (what root did isn't there)
    ask: Option<Ask>,
    ask_focused: Option<(std::mem::Discriminant<Ask>, bool)>, // the dialog whose text box had its turn
    root_asks: (Sender<actions::RootAsk>, Receiver<actions::RootAsk>), // from the operation's thread, which waits for the answer
    root_ask: Option<actions::RootAsk>, // the one on screen
    settled: Instant, // since when the question on screen has been in front of you (`armed`)
    settings: Settings,
    applied: Settings, // what they were the last time they changed
    saved: Settings, // what's on disk
    windows: [bool; 3], // Preferences, Keyboard shortcuts, About
    focus_goto: bool,
    typing: bool, // a text box or button had the keyboard when the last frame began
    keys: bool,   // this frame's keys are for the map and folder list: no dialog, menu or text box had them
    panel_hover: Option<(usize, Pos2)>, // the row under the pointer in the Folders panel, and where to put its card
    panel_menu: Option<(usize, u64)>, // like `menu_target`, for a row
    panel_menu_open: bool,
    del_lock: Option<Pos2>, // Del just trashed what was here: ignore Del until the pointer moves
    backups: backups::Lookup, // which paths are in backups, looked up off the UI thread
    dest_check: (String, bool, Vec<String>, Option<Instant>), // the Move/Copy box: text, is it a folder, suggestions, when checked
    selected: Vec<usize>, // Ctrl+click picks; indices of `tree`, valid only while tree_version == sel_version
    sel_version: u64,
    sel_anchor: Option<usize>, // last row picked in the Folders panel, for Shift+click ranges
}

/// What stays put when the tree changes under it, as paths: node indices don't survive that.
#[derive(Default)]
struct Kept { focus: Option<PathBuf>, open: Vec<PathBuf>, selected: Vec<PathBuf>, part: [f32; 4] }

impl Kept {
    /// `from` is called `to` now.
    fn renamed(&mut self, from: &Path, to: &Path) {
        for p in self.focus.iter_mut().chain(&mut self.open).chain(&mut self.selected) {
            if let Ok(rest) = p.strip_prefix(from) { *p = if rest.as_os_str().is_empty() { to.into() } else { to.join(rest) }; }
        }
    }
}

const WHOLE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
/// View `v` as a part of rectangle `r`, and that part of another one.
fn part_of(v: [f32; 4], r: [f32; 4]) -> [f32; 4] { [(v[0] - r[0]) / r[2], (v[1] - r[1]) / r[3], v[2] / r[2], v[3] / r[3]] }
fn part_in(p: [f32; 4], r: [f32; 4]) -> [f32; 4] { [r[0] + p[0] * r[2], r[1] + p[1] * r[3], p[2] * r[2], p[3] * r[3]] }

#[test]
fn places_survive_changes() {
    let mut k = Kept { focus: Some("/a/b/c".into()), open: vec!["/a/b".into(), "/a/bc".into()], selected: vec![], part: WHOLE };
    k.renamed(Path::new("/a/b"), Path::new("/a/new"));
    assert_eq!((k.focus, k.open), (Some("/a/new/c".into()), vec!["/a/new".into(), "/a/bc".into()]));
    let (old, new) = ([100.0, 0.0, 200.0, 400.0], [0.0, 50.0, 100.0, 100.0]);
    assert_eq!(part_in(part_of([150.0, 100.0, 100.0, 100.0], old), new), [25.0, 75.0, 50.0, 25.0]);
    assert_eq!(part_in(part_of(old, old), new), new);
}

/// Pick `i`, or not (`None`: the other way round). A picked folder has everything in it: that can't be picked too.
fn pick(t: &Tree, picked: &mut Vec<usize>, i: usize, on: Option<bool>) {
    let has = picked.contains(&i);
    if has && on != Some(true) { return picked.retain(|&p| p != i); }
    if has || on == Some(false) || t.chain(i).iter().any(|a| picked.contains(a)) { return; }
    picked.retain(|&p| !t.chain(p).contains(&i));
    picked.push(i);
}

#[test]
fn a_picked_folder_covers_what_is_in_it() {
    let d = crate::test_dir("picks");
    let _ = std::fs::remove_dir_all(&d);
    for f in ["a/b/x", "a/y", "z"] { std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap(); std::fs::write(d.join(f), "1").unwrap(); }
    let t = scan::scan(&d, &Default::default()).unwrap();
    let [a, b, x, y, z] = ["a", "a/b", "a/b/x", "a/y", "z"].map(|p| t.find(&d.join(p)).unwrap());
    let mut v = vec![];
    for i in [x, y, z] { pick(&t, &mut v, i, None); }
    pick(&t, &mut v, b, None);
    assert_eq!(v, [y, z, b], "x is in b");
    for on in [None, Some(true)] { pick(&t, &mut v, x, on); }
    assert_eq!(v, [y, z, b]);
    pick(&t, &mut v, a, Some(true));
    assert_eq!(v, [z, a]);
    pick(&t, &mut v, a, None);
    assert_eq!(v, [z], "nothing in it turns up by itself");
    std::fs::remove_dir_all(&d).unwrap();
}

/// A file operation running on a worker thread. Its result lists removed paths and scans of added ones.
/// The last `Fail` is set when a batch stopped partway: what got done is applied, then the error is shown.
type OpResult = Result<(Vec<PathBuf>, Vec<(PathBuf, Tree)>, Option<ops::Undo>, Option<ops::Fail>), ops::Fail>;
type Done = ops::Result<(ops::Change, Option<ops::Undo>, Option<ops::Fail>)>;
// `label`: what an undo it returns is listed as (Ctrl+Z puts back what it couldn't undo under the old name).
// `n`: how many items it's about. `root`: how many of them you let it do as root.
struct Op { done: String, fail: String, label: String, n: usize, root: usize, involved: Vec<PathBuf>, rx: Receiver<(OpResult, OwnWork)> }
type OwnWork = Vec<(PathBuf, ops::Seen, ops::Seen)>; // see `ops::own_work`

/// How a key found its item: under the pointer on the map or in the folder list, or named by an open right-click menu.
#[derive(Clone, Copy, PartialEq)]
enum Aim { Map, Row, Menu }

/// A dialog waiting for the user before an operation.
enum Ask { Unlock { root: PathBuf, what: String, step: u8, typed: String }, Trash { paths: Vec<PathBuf> }, Rename { path: PathBuf, name: String }, Move { paths: Vec<PathBuf>, dest: String, copy: bool }, Delete { paths: Vec<PathBuf>, size: u64 }, /// Turn on `network_changes`.
    Network }

/// "Copied 2 items to ~/x" while it's still going: "Copying 2 items to ~/x…".
fn running(done: &str) -> String {
    const VERBS: [(&str, &str); 6] = [("Moved", "Moving"), ("Copied", "Copying"), ("Deleted", "Deleting"),
        ("Renamed", "Renaming"), ("Restored", "Restoring"), ("Undone:", "Undoing:")];
    VERBS.iter().find_map(|(d, r)| done.strip_prefix(d).map(|rest| format!("{r}{rest}…"))).unwrap_or_else(|| format!("{done}…"))
}

/// The work of `App::run_batch`, apart from the window so tests can run it. `as_root` asks for the password.
/// `check`: whether an item may be changed at all. With several, that's asked about each before the first is changed.
// shortcut: when moving, `check` doesn't know about the destination, so a mix can need a second yes and password.
pub(crate) fn batch(paths: &[PathBuf], is_root: bool, check: impl Fn(&Path) -> ops::Result<()>, each: impl Fn(&Path) -> ops::Result<(ops::Change, Option<ops::Undo>)>,
         root: Option<Box<dyn Fn(PathBuf) -> ops::AsRoot + Send>>, as_root: impl Fn(&[ops::AsRoot]) -> (usize, Option<ops::Fail>)) -> Done {
    // Root doesn't know where your trash is, so the notes of what it deletes there are removed here.
    let as_root = |ops: &[ops::AsRoot]| {
        let notes: Vec<_> = ops.iter().map(|op| match op { ops::AsRoot::Delete(p) => crate::trash::item(p).filter(|(item, _)| item == p), _ => None }).collect();
        let r = as_root(ops);
        for (_, info) in notes.iter().take(r.0).flatten() {
            if let Err(e) = std::fs::remove_file(info) && e.kind() != std::io::ErrorKind::NotFound { log(&format!("couldn't remove the trash's note {}: {e}", info.display())); }
        }
        r
    };
    let mut all = ops::Change { removed: vec![], added: vec![] };
    let (mut undos, mut later, mut ok, mut warn) = (vec![], vec![], 0, None);
    let mut begun = vec![]; // items left for root that may be partly done already
    let n = paths.len();
    let name = |p: &Path, e: ops::Fail| if n == 1 { e } else { ops::Fail { msg: format!("“{}”: {}", disp(p), e.msg), ..e } };
    let mut first = vec![]; // what only root can check
    if n > 1 {
        for p in paths { match check(p) { Err(e) if e.denied => first.push(p), r => r.map_err(|e| name(p, e))? } }
    }
    // Those go first: root may find a backup in one, or you may say no, and then nothing else is touched either.
    if !is_root && let Some(op) = &root && !first.is_empty() {
        let ops: Vec<_> = first.iter().map(|p| op(p.to_path_buf())).collect();
        let (k, e) = as_root(&ops);
        for op in &ops[..k] { let c = op.change(); all.removed.extend(c.removed); all.added.extend(c.added); ok += 1; }
        warn = e;
    } else { first.clear(); }
    for p in paths.iter().filter(|p| !first.contains(p)) {
        if warn.is_some() { break; }
        match each(p) {
            Ok((c, u)) => { all.removed.extend(c.removed); all.added.extend(c.added); undos.extend(u); ok += 1; }
            Err(e) if e.denied && !is_root && root.is_some() => { if e.partial { begun.push(p.clone()); } later.push(root.as_ref().unwrap()(p.clone())); }
            Err(e) => { warn = Some(name(p, e)); break; }
        }
    }
    if warn.is_none() && !later.is_empty() {
        let (k, e) = as_root(&later);
        for op in &later[..k] { let c = op.change(); all.removed.extend(c.removed); all.added.extend(c.added); ok += 1; }
        warn = e;
    }
    // Whatever stopped it, root never got to these: they stay half done.
    begun.retain(|p| !all.removed.contains(p));
    if !begun.is_empty() && let Some(e) = &mut warn {
        e.partial = true;
        e.msg += &format!(". Part of {} may already be done with your own permissions", if n == 1 { "it".into() } else { what(&begun) });
    }
    let undo = if undos.len() > 1 { Some(ops::Undo::Batch(undos)) } else { undos.pop() };
    match warn {
        None => Ok((all, undo, None)),
        Some(e) if ok == 0 && !e.partial => Err(e),
        Some(e) if n == 1 => Ok((all, undo, Some(e))),
        Some(e) => Ok((all, undo, Some(ops::Fail { msg: format!("{} ({ok} of {n} done)", e.msg), ..e }))),
    }
}

/// Added to a success message, when `k` of `n` items were done as root.
fn by_root(k: usize, n: usize) -> String {
    match k { 0 => String::new(), k if k == n => " as root".into(), k => format!(" ({k} of {n} as root)") }
}

/// Whether a question's button for going ahead may be clicked yet: not when the question has only just come up, maybe
/// right under the second half of a double click, or under the click that brought the window to the front.
/// `since`: when it was last not in front of you. `fresh`: it's new.
fn armed(ctx: &egui::Context, since: &mut Instant, fresh: bool, wait: Duration) -> bool {
    if fresh || ctx.input(|i| !i.focused || i.events.contains(&egui::Event::WindowFocused(true))) { *since = Instant::now(); }
    let ready = since.elapsed() >= wait;
    if !ready { ctx.request_repaint_after(Duration::from_millis(100)); }
    ready
}

#[test]
fn a_question_that_just_came_up_cant_be_clicked() {
    let long_ago = || Instant::now() - Duration::from_secs(9);
    let ask = |input: egui::RawInput, fresh| {
        let (mut since, mut ready) = (long_ago(), false);
        let _ = egui::Context::default().run_ui(input, |ui| ready = armed(ui.ctx(), &mut since, fresh, Duration::from_secs(1)));
        ready
    };
    assert!(ask(egui::RawInput::default(), false));
    assert!(!ask(egui::RawInput::default(), true), "new");
    assert!(!ask(egui::RawInput { focused: false, ..Default::default() }, false), "behind another window");
    assert!(!ask(egui::RawInput { events: vec![egui::Event::WindowFocused(true)], ..Default::default() }, false), "just brought to the front");
}

/// Whether trashing `n` items is asked about first. In a root window always, whatever root's own preferences say:
/// there it could be part of the system.
fn asks_before_trash(is_root: bool, setting: bool, n: usize) -> bool { is_root || setting || n > 1 }

#[test]
fn a_root_window_always_asks_before_trashing() {
    assert!(asks_before_trash(true, false, 1) && asks_before_trash(false, true, 1) && asks_before_trash(false, false, 2));
    assert!(!asks_before_trash(false, false, 1));
}

/// “name” for one item, "N items" for several.
fn what(paths: &[PathBuf]) -> String { if paths.len() == 1 { format!("“{}”", disp(&paths[0])) } else { format!("{} items", paths.len()) } }

/// A line break in a name mustn't look like another item.
fn one_line(s: String) -> String { s.replace(char::is_control, "\u{FFFD}") }

/// The names in a dialog about several items, so you see what you're about to change. In a root window (`full`)
/// where they are too, also of one: "lib" could be anyone's.
fn name_list(ui: &mut egui::Ui, paths: &[PathBuf], full: bool) {
    if paths.len() < 2 && !full { return; }
    let mut s: Vec<String> = paths.iter().take(6).map(|p| one_line(if full { p.display().to_string() } else { disp(p) })).collect();
    if paths.len() > 6 { s.push(format!("and {} more", paths.len() - 6)); }
    ui.label(egui::RichText::new(s.join("\n")).weak());
}

/// To the console, for when bloatmap was started from a terminal or the desktop keeps a log (journalctl --user).
/// Not eprintln: that would crash the app if nothing is listening.
pub fn log(msg: &str) { use std::io::Write; let _ = writeln!(std::io::stderr(), "{} bloatmap: {msg}", ops::local_time()); }

/// Whether `p` is, or is inside, a copy that never got its real name: the share dropped, or the app was killed.
fn unfinished(p: &Path) -> bool { p.iter().any(|c| c.as_encoded_bytes().starts_with(ops::PART.as_bytes())) }

fn disp(p: &Path) -> String { p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned()) }
fn dir_text(p: &Path) -> String { let s = tilde(p); if s.ends_with('/') { s } else { s + "/" } }

/// Preferences ▸ sizes in GiB (1024) instead of GB (1000). Global because sizes are printed everywhere.
static BINARY_UNITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn human(b: u64) -> String {
    let binary = BINARY_UNITS.load(Relaxed);
    let (base, u) = if binary { (1024f64, ["B", "KiB", "MiB", "GiB", "TiB", "PiB"]) } else { (1000f64, ["B", "KB", "MB", "GB", "TB", "PB"]) };
    let i = ((b.max(1) as f64).ln() / base.ln()) as usize;
    let i = i.min(5);
    if i == 0 { format!("{b} B") } else { format!("{:.1} {}", b as f64 / base.powi(i as i32), u[i]) }
}

const YELLOW: Color32 = Color32::from_rgb(242, 193, 78);
const RED: Color32 = Color32::from_rgb(242, 120, 92);
const GREEN: Color32 = Color32::from_rgb(79, 191, 138);

/// One of those as text: on a light theme they're too pale to read.
fn ink(ctx: &egui::Context, c: Color32) -> Color32 { if ctx.theme() == egui::Theme::Dark { c } else { darker(c) } }
fn darker(c: Color32) -> Color32 { let d = |x: u8| (x as f32 * 0.55) as u8; Color32::from_rgb(d(c.r()), d(c.g()), d(c.b())) }

#[test]
fn warnings_are_readable_on_light_themes() {
    let lum = |c: Color32| { let l = |x: u8| { let x = x as f32 / 255.0; if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) } }; 0.2126 * l(c.r()) + 0.7152 * l(c.g()) + 0.0722 * l(c.b()) };
    let panel = egui::Visuals::light().panel_fill;
    for c in [YELLOW, RED, GREEN, Color32::from_rgb(150, 200, 120)] { assert!((lum(panel) + 0.05) / (lum(darker(c)) + 0.05) >= 4.5, "{c:?}"); }
}

fn color(c: u32) -> Color32 { Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8) }

/// Home, the desktop's standard folders (from user-dirs.dirs, so any language), the whole system,
/// and mounted drives.
fn places() -> Vec<(String, PathBuf)> {
    let home = crate::home().unwrap_or(Path::new("/")).to_path_buf();
    let mut out = vec![("Home".to_string(), home.clone())];
    let conf = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    for line in std::fs::read_to_string(conf.join("user-dirs.dirs")).unwrap_or_default().lines() {
        let Some((key, val)) = line.split_once('=') else { continue };
        let Some(kind) = key.trim().strip_prefix("XDG_").and_then(|k| k.strip_suffix("_DIR")) else { continue };
        let p = PathBuf::from(val.trim().trim_matches('"').replace("$HOME", &home.to_string_lossy()));
        let dir = p.clone(); // on a share that isn't answering, list it anyway: opening it says what's wrong
        if p != home && kind != "TEMPLATES" && kind != "PUBLICSHARE" && is_dir_or_stuck(dir) {
            let label = p.file_name().map_or_else(|| kind.to_string(), |n| n.to_string_lossy().into_owned());
            out.push((label, p));
        }
    }
    out.push(("Whole system  /".into(), "/".into()));
    // An automount (autofs) only shows its real type once mounted, and then it's listed twice: ask fstab, show once.
    let fields = |text: String| text.lines().filter_map(|l| { let mut f = l.split_whitespace().skip(1); Some((f.next()?.replace("\\040", " "), f.next()?.to_string())) }).collect::<Vec<_>>();
    let fstab = fields(std::fs::read_to_string("/etc/fstab").unwrap_or_default());
    let mut seen = std::collections::HashSet::new();
    for (m, fstype) in fields(std::fs::read_to_string("/proc/self/mounts").unwrap_or_default()) {
        if ["/run/media/", "/media/", "/mnt/"].iter().any(|p| m.starts_with(p)) && seen.insert(m.clone()) {
            let fstype = if fstype == "autofs" { fstab.iter().find(|f| f.0 == m).map_or(fstype, |f| f.1.clone()) } else { fstype };
            let kind = if scan::is_network(&fstype) { "Network" } else { "Drive" };
            out.push((format!("{kind}  {}", Path::new(&m).file_name().unwrap_or_default().to_string_lossy()), m.into()));
        }
    }
    out
}

/// Whether it's a folder, or can't be told because its share isn't answering. One check per folder at a time: this
/// is asked again and again.
fn is_dir_or_stuck(dir: PathBuf) -> bool {
    static ASKING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(vec![]);
    let asking = || ASKING.lock().unwrap_or_else(|e| e.into_inner());
    if asking().contains(&dir) { return true; }
    asking().push(dir.clone());
    let (tx, rx) = channel();
    std::thread::spawn(move || { let r = dir.is_dir(); asking().retain(|d| *d != dir); let _ = tx.send(r); });
    rx.recv_timeout(Duration::from_millis(300)).unwrap_or(true)
}

/// The deepest folder whose rectangle holds all of `view`. Looks from `focus` down if that still does:
/// a folder squeezed to nothing beside a huge one is otherwise hard to tell from it.
fn container(t: &Tree, rects: &[[f32; 4]], view: [f32; 4], focus: usize) -> usize {
    // Float slack, so a view fitted to a folder is "inside" it. Per side: views can be 1000 times taller than wide.
    let e = |k: usize| (view[k + 2] * 1e-3).max((view[k] + view[k + 2]) * 4.0 * f32::EPSILON);
    let side = |r: [f32; 4], k: usize| r[k] <= view[k] + e(k) && r[k] + r[k + 2] >= view[k] + view[k + 2] - e(k);
    let holds = |r: [f32; 4]| r[2] > 0.0 && side(r, 0) && side(r, 1);
    let mut i = if focus < rects.len() && holds(rects[focus]) { focus } else { 0 };
    'down: loop {
        for c in t.children(i) {
            if t.is_dir(c) && t.nodes[c].flags & SKIPPED == 0 && holds(rects[c]) { i = c; continue 'down; }
        }
        return i;
    }
}

#[test]
fn container_follows_the_view() {
    let t = crate::test_dir("container");
    let _ = std::fs::remove_dir_all(&t);
    for d in ["a/deep", "b"] { std::fs::create_dir_all(t.join(d)).unwrap(); }
    std::fs::write(t.join("a/deep/f"), vec![0u8; 300_000]).unwrap();
    std::fs::write(t.join("b/g"), vec![0u8; 100_000]).unwrap();
    let tree = scan::scan(&t, &Default::default()).unwrap();
    let l = layout::compute(&tree, [1000.0, 1000.0], [0.0, 0.0, 1000.0, 1000.0], [1.0, 1.0], 0);
    let r = &l.rects;
    let (a, deep) = (tree.find(&t.join("a")).unwrap(), tree.find(&t.join("a/deep")).unwrap());
    assert_eq!(container(&tree, r, [0.0, 0.0, 1000.0, 1000.0], deep), 0, "everything in view: the top folder");
    assert_eq!(container(&tree, r, r[a], 0), deep, "a holds only deep, which fills it");
    let inside = [r[deep][0] + 1.0, r[deep][1] + 1.0, r[deep][2] / 2.0, r[deep][3] / 2.0];
    assert_eq!(container(&tree, r, inside, 0), deep);
    let across = [r[a][0], r[a][1], 1000.0, 1000.0];
    assert_eq!(container(&tree, r, across, a), 0, "spanning a and b: their parent");
    // A sliver, 5000 times taller than wide: the huge folder left of it doesn't hold it.
    let mut thin = r.clone();
    let b = tree.find(&t.join("b")).unwrap();
    (thin[a], thin[deep], thin[b]) = ([0.0, 0.0, 999.8, 1000.0], [0.0, 0.0, 999.8, 1000.0], [999.8, 0.0, 0.2, 1000.0]);
    for focus in [0, b] { assert_eq!(container(&tree, &thin, thin[b], focus), b, "from {focus}"); }
    std::fs::remove_dir_all(&t).unwrap();
}

/// The nearest folder at or above `i` that `ok` accepts, else the top.
fn climb(t: &Tree, mut i: usize, ok: impl Fn(usize) -> bool) -> usize {
    while i != 0 && !ok(i) { i = t.nodes[i].parent as usize; }
    i
}

#[test]
fn an_emptied_folder_hands_over_to_the_one_above() {
    let t = crate::test_dir("emptied");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("a/one")).unwrap();
    std::fs::write(t.join("a/one/f"), vec![0u8; 300_000]).unwrap();
    std::fs::write(t.join("a/big"), vec![0u8; 300_000]).unwrap();
    let mut tree = scan::scan(&t, &Default::default()).unwrap();
    tree.remove(tree.find(&t.join("a/one/f")).unwrap());
    let (a, one) = (tree.find(&t.join("a")).unwrap(), tree.find(&t.join("a/one")).unwrap());
    assert_eq!((has_block(&tree, one), climb(&tree, one, |i| has_block(&tree, i))), (false, a));
    let l = layout::compute(&tree, [1000.0, 1000.0], [0.0, 0.0, 1000.0, 1000.0], [1.0, 1.0], one);
    assert_eq!(climb(&tree, one, |i| area(l.rects[i]) > 0.0), a, "it has no place on the map either");
    std::fs::remove_dir_all(&t).unwrap();
}

/// If `dir` isn't in `t` because it was made after the scan: the nearest folder above it that is. Not for one
/// left out on purpose, like another drive's.
fn new_since(t: &Tree, dir: &Path) -> Option<usize> {
    if t.find(dir).is_some() { return None; }
    dir.ancestors().find_map(|a| t.find(a)).filter(|&i| t.is_dir(i) && t.nodes[i].flags & SKIPPED == 0)
}

#[test]
fn a_folder_made_after_the_scan_is_looked_up_near_it() {
    let t = crate::test_dir("new-since");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("a/one")).unwrap();
    let t = std::fs::canonicalize(&t).unwrap();
    let mut tree = scan::scan(&t, &Progress::default()).unwrap();
    let a = tree.find(&t.join("a"));
    assert_eq!(new_since(&tree, &t.join("a/new/deeper")), a);
    assert_eq!(new_since(&tree, &t.join("new")), Some(0));
    assert_eq!((new_since(&tree, &t.join("a/one")), new_since(&tree, &t), new_since(&tree, Path::new("/elsewhere"))), (None, None, None));
    tree.nodes[a.unwrap()].flags |= SKIPPED;
    assert_eq!(new_since(&tree, &t.join("a/new")), None, "another drive's");
    std::fs::remove_dir_all(&t).unwrap();
}

/// What to scan when asked for `path`. If that's `part` of the map of `top` but has become a symlink or had a drive
/// mounted on it, it isn't part of it any more: then all of `top`. Links on the way to a whole scan are resolved,
/// because what operations change is reported by real path.
fn to_scan(path: PathBuf, top: &Path, part: bool) -> PathBuf {
    if part && !path.is_symlink() && scan::same_mount(top, &path) { return path; }
    let whole = if part { top.into() } else { path };
    std::fs::canonicalize(&whole).unwrap_or(whole)
}

#[test]
fn a_part_that_leads_elsewhere_is_not_scanned_into_the_map() {
    let t = crate::test_dir("to-scan");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("top/a")).unwrap();
    std::fs::create_dir(t.join("other")).unwrap();
    let t = std::fs::canonicalize(&t).unwrap();
    let top = t.join("top");
    assert_eq!(to_scan(top.join("a"), &top, true), top.join("a"));
    std::fs::remove_dir(top.join("a")).unwrap();
    std::os::unix::fs::symlink(t.join("other"), top.join("a")).unwrap();
    assert_eq!(to_scan(top.join("a"), &top, true), top);
    assert_eq!(to_scan(top.join("a"), &top, false), t.join("other"), "opened by itself: where the link leads");
    std::fs::remove_dir_all(&t).unwrap();
}

/// Change the map `full` as an operation changed the disk. Returns the folders to scan again, because something
/// went into one inside them that the map doesn't have.
fn patch(full: &mut Tree, removed: &[PathBuf], added: Vec<(PathBuf, Tree)>) -> Vec<usize> {
    for p in removed { if let Some(i) = full.find(p).filter(|&i| i != 0) { full.remove(i); } }
    let mut dirs = vec![];
    for (p, sub) in added {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { continue };
        dirs.push(dir.to_path_buf());
        // Nothing is ever overwritten, so what the map has there was already gone.
        if let Some(i) = full.find(&p).filter(|&i| i != 0) { full.remove(i); }
        if let Some(d) = full.find(dir).filter(|&d| full.is_dir(d) && full.nodes[d].flags & SKIPPED == 0) {
            full.add_child(d, std::os::unix::ffi::OsStrExt::as_bytes(name), sub);
        }
    }
    full.settle_links();
    // Only now: all of the above moves nodes around.
    let mut missed: Vec<_> = dirs.iter().filter_map(|d| new_since(full, d)).collect();
    missed.sort_unstable();
    missed.dedup();
    missed
}

#[test]
fn patching_the_map_matches_the_disk() {
    let t = crate::test_dir("patch");
    let _ = std::fs::remove_dir_all(&t);
    for d in ["p", "q"] { std::fs::create_dir_all(t.join(d)).unwrap(); }
    let t = std::fs::canonicalize(&t).unwrap();
    let put = |p: &str, kb: usize| { std::fs::write(t.join(p), vec![1u8; kb << 10]).unwrap(); std::fs::File::open(t.join(p)).unwrap().sync_all().unwrap(); };
    let now = || scan::scan(&t, &Default::default()).unwrap();
    let item = |p: &str| (t.join(p), scan::scan_item(&t.join(p)).unwrap());
    put("p/big", 500);
    put("q/big", 400);
    let mut m = now();
    // Something into a new folder in p, then q becomes the bigger one: it's still p that has to be looked at.
    std::fs::create_dir(t.join("p/new")).unwrap();
    put("p/new/f", 8);
    put("q/f2", 200);
    let missed = patch(&mut m, &[], vec![item("p/new/f"), item("q/f2")]);
    assert_eq!(missed.iter().map(|&i| m.path(i)).collect::<Vec<_>>(), [t.join("p")]);
    // The name was free on disk, though the map still had something there.
    let mut m = now();
    std::fs::remove_file(t.join("q/big")).unwrap();
    std::fs::rename(t.join("q/f2"), t.join("q/big")).unwrap();
    patch(&mut m, &[t.join("q/f2")], vec![item("q/big")]);
    assert_eq!(m.nodes[0].size, now().nodes[0].size);
    // Many into one folder: its list isn't copied each time.
    for k in 0..60 { put(&format!("p/{k}"), 4); }
    let before = m.nodes.len();
    patch(&mut m, &[], (0..60).map(|k| item(&format!("p/{k}"))).collect());
    assert!(m.nodes.len() < before + 70, "{before} -> {}", m.nodes.len());
    std::fs::remove_dir_all(&t).unwrap();
}

/// Whether `key` went down with exactly these modifiers. Not `key_pressed`: that counts a held key again and again,
/// and the frame's own modifiers are those at its end, when a quick Shift may be up again.
fn pressed(events: &[egui::Event], key: egui::Key, with: egui::Modifiers) -> bool {
    events.iter().any(|e| matches!(e, egui::Event::Key { key: k, pressed: true, repeat: false, modifiers, .. } if *k == key && modifiers.matches_exact(with)))
}

#[test]
fn keys_count_once_and_only_with_their_modifiers() {
    use egui::{Key, Modifiers};
    let ev = |key, repeat, modifiers| [egui::Event::Key { key, physical_key: None, pressed: true, repeat, modifiers }];
    let ctrl = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
    assert!(pressed(&ev(Key::Z, false, ctrl), Key::Z, Modifiers::COMMAND));
    assert!(!pressed(&ev(Key::Z, true, ctrl), Key::Z, Modifiers::COMMAND), "held");
    assert!(!pressed(&ev(Key::Z, false, ctrl | Modifiers::SHIFT), Key::Z, Modifiers::COMMAND), "redo, elsewhere");
    assert!(pressed(&ev(Key::Delete, false, Modifiers::SHIFT), Key::Delete, Modifiers::SHIFT));
    assert!(!pressed(&ev(Key::Delete, false, Modifiers::SHIFT), Key::Delete, Modifiers::NONE), "not to the trash");
}

/// Whether a node takes up space on the map: an empty folder doesn't.
fn has_block(t: &Tree, i: usize) -> bool { t.nodes[i].size > 0 && t.nodes[i].flags & SKIPPED == 0 }

fn area(r: [f32; 4]) -> f32 { r[2] * r[3] }

const MAX_KIDS: usize = 200;

/// The Folders panel's visible rows: (node, depth). `usize::MAX - folder` stands for "… N more" under that folder.
fn folder_rows(t: &Tree, expanded: &std::collections::HashSet<usize>) -> Vec<(usize, usize)> {
    let mut rows = vec![];
    let mut stack = vec![(0usize, 0usize)];
    while let Some((i, d)) = stack.pop() {
        rows.push((i, d));
        if i >= t.nodes.len() { continue; } // a "… N more" row, not a node
        if t.is_dir(i) && t.nodes[i].flags & SKIPPED == 0 && expanded.contains(&i) {
            let kids: Vec<usize> = t.children(i).filter(|&c| t.nodes[c].size > 0).collect();
            if kids.len() > MAX_KIDS { stack.push((usize::MAX - i, d + 1)); }
            for &c in kids.iter().take(MAX_KIDS).rev() { stack.push((c, d + 1)); }
        }
    }
    rows
}

#[test]
fn folder_rows_with_more_than_200_items() {
    let t = crate::test_dir("folder-rows");
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("big")).unwrap();
    // 4 KB: NTFS keeps tiny files inside its file table, where they take no space and aren't listed.
    for k in 0..250 { std::fs::write(t.join("big").join(k.to_string()), [b'x'; 4096]).unwrap(); }
    let tree = scan::scan(&t, &Default::default()).unwrap();
    let big = tree.find(&t.join("big")).unwrap();
    let rows = folder_rows(&tree, &[0, big].into_iter().collect());
    assert_eq!(rows.len(), 1 + 1 + MAX_KIDS + 1, "root, big, 200 items, then one '… 50 more' row");
    assert_eq!(rows.last().unwrap().0, usize::MAX - big);
    std::fs::remove_dir_all(&t).unwrap();
}

/// `p` with the home folder shown as "~".
fn tilde(p: &Path) -> String {
    match crate::home() {
        Some(h) if p.starts_with(h) => format!("~/{}", p.strip_prefix(h).unwrap().display()).trim_end_matches('/').to_string(),
        _ => p.display().to_string(),
    }
}

fn untilde(s: &str) -> PathBuf {
    let p = match (s.strip_prefix('~'), crate::home()) {
        (Some(rest), Some(h)) => h.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(s),
    };
    std::path::absolute(&p).unwrap_or(p) // as root, a relative path would start from another folder
}

/// Run a filesystem check off the window's thread and wait at most 300 ms. A network share that has
/// gone away can block any call for minutes (forever on a hard mount): then this gives up with None
/// and the stuck thread finishes whenever the share answers.
pub(crate) fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static STUCK: AtomicUsize = AtomicUsize::new(0);
    // shortcut: one count for every share, so a dead one also stops checks elsewhere until it answers; fine for now.
    if STUCK.load(Relaxed) >= 8 { return None; } // don't pile up threads on a share that's gone for good
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    STUCK.fetch_add(1, Relaxed);
    std::thread::spawn(move || { let r = f(); STUCK.fetch_sub(1, Relaxed); let _ = tx.send(r); });
    rx.recv_timeout(Duration::from_millis(300)).ok()
}

/// Up to 8 subfolders completing what was typed ("~/Dow" -> "~/Downloads/").
fn suggest(typed: &str) -> Vec<String> {
    let mut out = matching_dirs(typed);
    out.truncate(8);
    out
}

/// Tab in the Go to box: extend what's typed as far as every match agrees, like a shell.
fn complete(typed: &str) -> Option<String> {
    let m = matching_dirs(typed);
    let first = m.first()?;
    let n = m.iter().map(|s| first.chars().zip(s.chars()).take_while(|(a, b)| a == b).count()).min()?;
    let c: String = first.chars().take(n).collect();
    (c.chars().count() > typed.chars().count()).then_some(c)
}

fn matching_dirs(typed: &str) -> Vec<String> {
    let (dir, prefix) = match typed.rfind('/') { Some(k) => (&typed[..=k], &typed[k + 1..]), None => return vec![] };
    let path = untilde(dir);
    let names = within(move || std::fs::read_dir(path).map(|rd| rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()));
    let Some(Ok(names)) = names else { return vec![] };
    let mut out: Vec<String> = names.into_iter()
        .filter(|n| n.to_lowercase().starts_with(&prefix.to_lowercase()) && (prefix.starts_with('.') || !n.starts_with('.')))
        .map(|n| format!("{dir}{n}/")).collect();
    out.sort();
    out
}

const MERGE_HELP: &str = "Makes the copies share one set of disk blocks. Every file stays where it is with the same contents; nothing is deleted. Needs btrfs, XFS or bcachefs.";

/// After changing the text of a text box from outside: go on typing at its end.
fn caret_to_end(ctx: &egui::Context, id: egui::Id, text: &str) {
    if let Some(mut st) = egui::TextEdit::load_state(ctx, id) {
        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(text.chars().count()))));
        st.store(ctx, id);
    }
}

/// Selected rows in the side panel get a tinted, outlined background in their own color.
fn row_frame(selected: bool, col: u32) -> egui::Frame {
    let f = egui::Frame::NONE.corner_radius(5).inner_margin(egui::Margin::symmetric(4, 1));
    if selected { f.fill(color(col).gamma_multiply(0.22)).stroke(egui::Stroke::new(1.0, color(col).gamma_multiply(0.8))) } else { f }
}

/// Whether a layout made for view `lv` is too coarse or too far away for view `v`.
fn needs_layout(lv: [f32; 4], v: [f32; 4]) -> bool {
    let zoom = (area(lv) / area(v)).sqrt(); // detail goes by area: a view can change in one direction only
    zoom > 1.5 || zoom < 0.6 || v[0] < lv[0] - lv[2] || v[1] < lv[1] - lv[3] || v[0] + v[2] > lv[0] + 2.0 * lv[2] || v[1] + v[3] > lv[1] + 2.0 * lv[3]
}

/// Zooming by hand stops where positions get too coarse for a steady picture (`f32`, see layout.rs).
fn zoom_step(v: [f32; 4], world: [f32; 2], f: f32) -> f32 { f.max((world[0] / v[2]).max(world[1] / v[3]) * 5e-5).min(f.max(1.0)) }

#[test]
fn zooming_is_exact_and_ends() {
    let (a, b) = ([0.0, 0.0, 1600.0, 1000.0], [1599.5, 3.0, 4.8e-5, 1e-3]);
    assert_eq!(ease(a, b, 1.0), b, "a tiny folder: not a view of no width");
    assert!(needs_layout(a, [0.0, 0.0, 1600.0, 300.0]) && !needs_layout(a, [0.0, 0.0, 1600.0, 900.0]), "only the height changed");
    let mut v = a;
    for _ in 0..1000 { let f = zoom_step(v, [1600.0, 1000.0], 0.8); (v[2], v[3]) = (v[2] * f, v[3] * f); }
    assert!((0.07..0.1).contains(&v[2]) && (0.04..0.06).contains(&v[3]), "{v:?}");
    assert_eq!(zoom_step(v, [1600.0, 1000.0], 1.5), 1.5, "out again");
    assert_eq!(zoom_step(b, [1600.0, 1000.0], 0.8), 1.0, "already closer than that, in a tiny folder: no jump");
}

fn ease(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    if t >= 1.0 { return b; } // the sum below can lose a small `b` altogether
    let e = 1.0 - (1.0 - t).powi(3);
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * e)
}

impl App {
    pub fn new(cc: &eframe::CreationContext, root: PathBuf) -> Self {
        // Inter is bundled (SIL OFL, assets/Inter-OFL.txt) so the app looks the same on every distro.
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert("inter".into(), Arc::new(egui::FontData::from_static(include_bytes!("../assets/InterVariable.ttf"))));
        fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().insert(0, "inter".into());
        cc.egui_ctx.set_fonts(fonts);
        let theme = within(crate::theme::detect).unwrap_or_else(crate::theme::from_files); // `watch` asks the desktop again
        crate::theme::apply(&cc.egui_ctx, &theme);
        let theme_rx = crate::theme::watch(cc.egui_ctx.clone(), theme.clone()); // live: matugen, theme switches
        crate::render::init(cc.wgpu_render_state.as_ref().expect("wgpu backend"));
        let (layout_tx, layout_rx) = channel();
        let settings = crate::settings::load();
        let mut app = App {
            root: root.clone(), scan: None, full: Arc::default(), tree: Arc::default(), collections: vec![], filter: Filter::default(), full_kinds: [0; KINDS.len()], view_kinds: [0; KINDS.len()], view_ages: [0; AGES.len()], tree_version: 0, scan_secs: 0.0,
            layout_tx, layout_rx, layout_version: 0, layout_seq: 0, layout_applied: 0,
            layout_view: [0.0; 4], last_view_change: Instant::now(), screen: [1600.0, 1000.0], rects: vec![], world: [1600.0, 1000.0],
            drawn: None, part: WHOLE, resize_since: None, focus: 0, view: [0.0, 0.0, 1600.0, 1000.0], anim: None,
            menu_target: None, toast: None, failures: vec![], update_rx: None, update: None, asked_all: false, frees: vec![], dupes: None, theme, theme_rx, pending_zoom: None, expanded: Default::default(), panel_focus: usize::MAX, goto: String::new(), goto_list: Default::default(), kind_totals: [0; KINDS.len()], skipped: [0; 4], hidden: 0, file_count: 0,
            fs_line: String::new(), fs_network: false, places: (None, vec![]), places_rx: None, notes: channel(), row_focus: None, is_root: rustix::process::geteuid().is_root(), confirm_root: false, closing: false, relaunch: None, op: None, undo: vec![], undo_new: false, undo_older: false, ask: None, ask_focused: None, root_asks: channel(), root_ask: None, settled: Instant::now(), panel_hover: None, panel_menu: None, panel_menu_open: false, del_lock: None, applied: settings.clone(), saved: settings.clone(), settings, windows: [false; 3], focus_goto: false, typing: false, keys: false, backups: { let c = cc.egui_ctx.clone(); backups::Lookup::new(move || c.request_repaint()) }, dest_check: Default::default(),
            selected: vec![], sel_version: 0, sel_anchor: None,
        };
        app.apply_settings(&cc.egui_ctx);
        app.start_scan(root, None);
        if matches!(app.settings.updates, Check::All | Check::Security) { app.check_updates(false); }
        app
    }

    /// Look for a newer version on a thread. Never as root: that window is for one job.
    fn check_updates(&mut self, asked: bool) {
        if self.is_root || self.update_rx.is_some() { return; }
        let (tx, rx) = channel();
        std::thread::spawn(move || { let _ = tx.send(updates::check()); });
        self.update_rx = Some((rx, asked));
    }

    fn poll_updates(&mut self, ctx: &egui::Context) {
        let Some((rx, asked)) = &self.update_rx else { return };
        let asked = *asked;
        let r = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => { ctx.request_repaint_after(Duration::from_millis(200)); return; }
            Err(_) => Err("the check stopped unexpectedly".into()),
        };
        self.update_rx = None;
        match r {
            Ok(Some(u)) if asked || updates::worth_saying(&u, self.settings.updates, &self.settings.skipped) => self.update = Some(u),
            Ok(None) if asked => self.done(format!("bloatmap {} is the newest version", env!("CARGO_PKG_VERSION"))),
            Err(e) => { // being offline at startup is nothing to bother you with
                log(&format!("Couldn't check for updates: {e}"));
                if asked { self.failures.push(format!("{}  Couldn't check for updates: {e}. You can look at {}", &ops::local_time()[11..16], updates::LATEST)); }
            }
            Ok(_) => {}
        }
    }

    /// The strip about updates: the question at first, later a new version.
    fn updates_strip(&mut self, ui: &mut egui::Ui) {
        if self.is_root { return; }
        let ask = self.settings.updates == Check::Ask;
        if !ask && self.update.is_none() { return; }
        egui::Panel::bottom("updates").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| if let Some(u) = &self.update {
                let (text, col) = if u.security { (format!("bloatmap {} is out, with a security fix", u.version), ink(ui.ctx(), YELLOW)) }
                    else { (format!("bloatmap {} is out", u.version), ui.visuals().strong_text_color()) };
                ui.colored_label(col, text);
                let open = ui.button("See what's new").on_hover_text("Opens its download page on GitHub").clicked().then(|| u.page());
                let skip = ui.button("Skip this version").on_hover_text("Don't mention it again. You'll still hear about the next one.").clicked();
                if skip { self.settings.skipped = u.version.clone(); }
                if skip || ui.button("Later").clicked() { self.update = None; }
                if let Some(page) = open { actions::open(Path::new(&page), self.note(ui.ctx())); }
            } else if !self.asked_all {
                ui.strong("Check for new versions when bloatmap starts?");
                ui.label("It asks GitHub for the list of releases, and sends nothing about you or your files.");
                if ui.button("Yes").clicked() { self.settings.updates = Check::All; self.check_updates(false); }
                if ui.button("No").clicked() { self.asked_all = true; }
            } else {
                ui.strong("Only tell you about security fixes?");
                ui.label("It still asks GitHub at startup, but says nothing unless an update fixes a security problem.");
                if ui.button("Yes").clicked() { self.settings.updates = Check::Security; self.check_updates(false); }
                if ui.button("No, never check").clicked() { self.settings.updates = Check::Never; }
            });
            ui.add_space(4.0);
        });
    }

    fn start_scan(&mut self, mut path: PathBuf, mut target: Option<usize>) {
        // Every rescan of a part adds its names, and names past 4 GB would come out as other ones: start over in time.
        if self.full.names.len() > u32::MAX as usize / 2 && target.is_some() { (path, target) = (self.root.clone(), None); }
        self.backups.clear();
        if let Some(s) = &self.scan { s.progress.cancel.store(true, Relaxed); } // this one takes its place
        let progress = Arc::new(Progress::default());
        let (tx, rx) = channel();
        let p = progress.clone();
        // A deep folder tree recurses deep; the default 2 MiB stack would overflow (see main).
        let (top, part) = (self.root.clone(), target.is_some());
        let _ = std::thread::Builder::new().stack_size(crate::DEEP_STACK).spawn(move || { let _ = tx.send(scan::scan(&to_scan(path, &top, part), &p)); });
        self.scan = Some(Scan { progress, rx, started: Instant::now(), target, prev_root: self.root.clone(), cancelled: None });
    }

    /// The filesystem line in the side panel, and the folder to open next time. Only once a scan has
    /// worked: a share that died mid-scan isn't worth reopening at the next launch.
    fn scanned_root(&mut self) {
        let path = self.root.clone();
        self.settings.last_folder = Some(path.clone());
        {
            let p = path.clone();
            let info = within(move || scan::fs_info(&p));
            // Not answering: treat it as a network share, so nothing else waits on it from the window.
            self.fs_network = info.as_ref().is_none_or(|i| i.as_ref().is_some_and(|i| scan::is_network(&i.0)));
            self.fs_line = match info {
                Some(Some((fstype, dev, opts))) if opts.is_empty() => format!("{fstype} · {dev}"),
                Some(Some((fstype, dev, opts))) => format!("{fstype} · {dev} · {opts}"),
                Some(None) => "unknown filesystem".into(),
                None => "filesystem not answering".into(),
            };
        }
    }

    fn finish_scan(&mut self, t: Tree, started: Instant, target: Option<usize>) {
        match target.filter(|&i| self.full.path(i) == t.root_path) { // see `to_scan`
            // `i` indexes `full` (callers map view indices to `full` first). It still does: operations, which
            // move nodes around, and scans never run at the same time (`busy`).
            Some(i) => { let full = Arc::make_mut(&mut self.full); full.splice(i, t); full.settle_links(); }
            None => {
                // Another folder than before: start at its top, not zoomed into the one you came from.
                if self.full.root_path != t.root_path { self.tree = Arc::default(); }
                self.root = t.root_path.clone();
                self.full = Arc::new(t);
                self.scan_secs = started.elapsed().as_secs_f32();
                self.scanned_root();
            }
        }
        self.reclassify();
        self.show(self.filter);
    }

    fn reclassify(&mut self) {
        self.collections = collections::classify(&self.full, &collections::Places::new(&self.full, &collections::homes())); // ~40 ms on 6.5M entries
        collections::retype(Arc::make_mut(&mut self.full), &self.collections);
        self.full_kinds = kind_totals(&self.full);
        self.hidden = self.full.nodes.iter().filter(|n| n.flags & UNREADABLE != 0).count(); // may count some from before a change: it's a hint
    }

    /// Put the whole tree, or one collection of it, on screen.
    fn show(&mut self, filter: Filter) {
        self.show_at(filter, self.kept());
    }

    /// The part of the current folder that's on screen (or soon: it may be on its way there).
    fn part_on_screen(&self) -> [f32; 4] {
        if self.pending_zoom.is_some() { return WHOLE; } // on its way there, and a rescan can finish first
        match self.rects.get(self.focus) {
            Some(&r) if self.layout_version == self.tree_version && area(r) > 0.0 => part_of(self.anim.map_or(self.view, |a| a.1), r),
            _ => self.part,
        }
    }

    fn kept(&self) -> Kept {
        let t = &self.tree;
        let paths = |v: &mut dyn Iterator<Item = &usize>| v.filter(|&&i| i < t.nodes.len()).map(|&i| t.path(i)).collect();
        Kept { part: self.part_on_screen(), focus: (self.focus < t.nodes.len()).then(|| t.path(self.focus)), open: paths(&mut self.expanded.iter()),
            selected: if self.sel_version == self.tree_version { paths(&mut self.selected.iter()) } else { vec![] } }
    }

    /// `show`, keeping the focus (or the nearest folder above it that still exists) and the open folders,
    /// and in the same view the selection too.
    fn show_at(&mut self, filter: Filter, kept: Kept) {
        if self.full.nodes.is_empty() { return; } // nothing scanned yet (the first scan was cancelled): nothing to filter either
        let same_view = self.filter == filter;
        self.filter = filter;
        let base = if filter.colls == 0 { self.full.clone() } else {
            let mut roots: Vec<usize> = (0..self.collections.len()).filter(|&k| filter.colls & 1 << k != 0)
                .flat_map(|k| self.collections[k].roots.iter().copied()).collect();
            // Drop items nested in another selected item (a model cache inside ~/.cache): nothing counts twice.
            let set: std::collections::HashSet<usize> = roots.iter().copied().collect();
            let full = &self.full;
            roots.retain(|&r| { let mut p = r; while p != 0 { p = full.nodes[p].parent as usize; if set.contains(&p) { return false; } } true });
            roots.sort_unstable();
            roots.dedup();
            Arc::new(self.full.subset(&roots)) // ~35 ms for all games
        };
        self.view_kinds = if filter.colls == 0 { self.full_kinds } else { kind_totals(&base) };
        let today = crate::tree::today();
        self.view_ages = age_totals(&base, filter, today);
        self.tree = if !filter.hides_files() { base } else { Arc::new(base.filtered(|n| filter.keeps(n, today))) }; // ~25 ms
        self.tree_version += 1;
        self.pending_zoom = None;
        self.expanded = kept.open.iter().filter_map(|p| self.tree.find(p)).collect();
        // Indices from the previous tree mean nothing in this one.
        self.menu_target = None;
        self.panel_menu = None;
        self.sel_anchor = None;
        self.selected = if same_view { kept.selected.iter().filter_map(|p| self.tree.find(p)).collect() } else { vec![] };
        self.sel_version = self.tree_version;
        let found = kept.focus.as_ref().and_then(|p| p.ancestors().find_map(|a| self.tree.find(a))).unwrap_or(0);
        self.focus = climb(&self.tree, found, |i| has_block(&self.tree, i)); // it may have just been emptied
        // Still in the same place: leave the Folders panel scrolled where it is, else let it find the new one.
        let same_place = same_view && kept.focus.is_some_and(|p| self.tree.path(self.focus) == p);
        self.panel_focus = if same_place { self.focus } else { usize::MAX };
        self.part = if same_place { kept.part } else { WHOLE };
        self.anim = None;
        // Stats over reachable nodes only (a rescan leaves old nodes behind in the arena).
        self.kind_totals = [0; KINDS.len()];
        self.skipped = [0; 4];
        self.file_count = 0;
        let t = &self.tree;
        let mut stack = vec![0usize];
        while let Some(i) = stack.pop() {
            let n = &t.nodes[i];
            if n.flags & SKIPPED != 0 {
                self.skipped[[SNAPSHOT, OTHER_FS, UNREADABLE].iter().position(|f| n.flags & f != 0).unwrap()] += 1;
            } else if n.flags & DIR == 0 {
                self.kind_totals[n.kind as usize] += n.size;
                self.file_count += 1;
            }
            if n.flags & INCOMPLETE != 0 { self.skipped[3] += 1; }
            stack.extend(t.children(i));
        }
        let world = [1000.0 * self.screen[0] / self.screen[1], 1000.0];
        self.request_layout(world, [0.0, 0.0, world[0], world[1]]);
    }

    fn request_layout(&mut self, world: [f32; 2], view: [f32; 4]) {
        let (tree, tx, v) = (self.tree.clone(), self.layout_tx.clone(), self.tree_version);
        self.layout_seq += 1;
        let (seq, ppu) = (self.layout_seq, [self.screen[0] / view[2], self.screen[1] / view[3]]);
        self.layout_view = view;
        let focus = if self.focus < tree.nodes.len() { self.focus } else { 0 };
        std::thread::spawn(move || { let _ = tx.send((seq, v, layout::compute(&tree, world, view, ppu, focus))); });
    }

    /// After moving `from` to `to` on disk, rescan the smallest scanned folder that holds both.
    fn refresh_after_move(&mut self, from: &Path, to: &Path) {
        let mut dir = from.parent().unwrap_or(from).to_path_buf();
        if to.starts_with(&self.root) { while !to.starts_with(&dir) { if !dir.pop() { break; } } }
        match self.full.find(&dir) {
            Some(i) if i != 0 && self.full.is_dir(i) => self.start_scan(dir, Some(i)),
            _ => self.start_scan(self.root.clone(), None),
        }
    }

    /// Push settings into everything that reads them. Cheap; called when they change.
    fn apply_settings(&mut self, ctx: &egui::Context) {
        let t = match self.settings.theme {
            ThemeMode::System => self.theme.clone(),
            ThemeMode::Dark => crate::theme::Theme { dark: true, ..Default::default() },
            ThemeMode::Light => crate::theme::Theme { dark: false, ..Default::default() },
        };
        crate::theme::apply(ctx, &t);
        ctx.set_zoom_factor(self.settings.scale);
        BINARY_UNITS.store(self.settings.binary_units, Relaxed);
        ops::NETWORK_CHANGES.store(self.settings.network_changes, Relaxed);
    }

    /// The File/Edit/View/Tools/Help menus; called inside the top bar's `MenuBar` row.
    fn menus(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        {
            ui.menu_button("File", |ui| {
                if ui.add(egui::Button::new("Open folder…").shortcut_text("Ctrl+L")).clicked() { self.focus_goto = true; ui.close(); }
                if ui.add_enabled(!self.busy(), egui::Button::new("Rescan").shortcut_text("F5")).clicked() { self.start_scan(self.root.clone(), None); ui.close(); }
                if !self.is_root && ui.add_enabled(self.relaunch.is_none(), egui::Button::new("Rescan as root…")).clicked() { self.confirm_root = true; self.settled = Instant::now(); ui.close(); }
                ui.separator();
                if ui.add(egui::Button::new("Quit").shortcut_text("Ctrl+Q")).clicked() { ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
            });
            ui.menu_button("Edit", |ui| {
                let undo = self.undo.last().map(|(l, _)| format!("Undo: {l}"));
                if ui.add_enabled(undo.is_some() && !self.busy(), egui::Button::new(undo.unwrap_or("Undo".into())).shortcut_text("Ctrl+Z")).clicked() { self.undo_last(); ui.close(); }
                ui.separator();
                if ui.add(egui::Button::new("Preferences…").shortcut_text("Ctrl+,")).clicked() { self.windows[0] = true; ui.close(); }
            });
            ui.menu_button("View", |ui| {
                if ui.add_enabled(!self.filter.is_all(), egui::Button::new("Show everything").shortcut_text("Esc")).clicked() { self.focus = 0; self.show(Filter::default()); ui.close(); }
                let ready = self.layout_version == self.tree_version && !self.rects.is_empty();
                if ui.add_enabled(ready && self.focus != 0, egui::Button::new("Up one level").shortcut_text("Backspace")).clicked() {
                    self.zoom_to(self.tree.nodes[self.focus].parent as usize); ui.close();
                }
                if ui.add_enabled(ready, egui::Button::new("Back to the top").shortcut_text("Home")).clicked() { self.zoom_to(0); ui.close(); }
                ui.separator();
                ui.checkbox(&mut self.settings.show_folders, "Folders panel");
                ui.checkbox(&mut self.settings.show_details, "Details panel");
                ui.checkbox(&mut self.settings.labels, "Folder names on the map");
            });
            ui.menu_button("Tools", |ui| {
                let searching = self.dupes.as_ref().is_some_and(Dupes::busy);
                if ui.add_enabled(!searching && !self.tree.nodes.is_empty(), egui::Button::new("Find duplicates")).clicked() { self.find_dupes(); ui.close(); }
                let trash = self.collections.iter().position(|c| c.name == "Trash" && c.size > 0);
                if ui.add_enabled(trash.is_some(), egui::Button::new("Show the trash")).on_disabled_hover_text("Nothing in the trash here").clicked() {
                    self.focus = 0;
                    self.show(Filter { colls: 1 << trash.unwrap(), ..Filter::default() });
                    ui.close();
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.button("Keyboard shortcuts").clicked() { self.windows[1] = true; ui.close(); }
                if ui.button("Report a problem…").clicked() {
                    actions::open(Path::new("https://github.com/j-cardell/bloatmap/issues"), self.note(ui.ctx()));
                    ui.close();
                }
                if !self.is_root && ui.add_enabled(self.update_rx.is_none(), egui::Button::new("Check for updates")).clicked() { self.check_updates(true); ui.close(); }
                ui.separator();
                if ui.button("About bloatmap").clicked() { self.windows[2] = true; ui.close(); }
            });
        }
    }

    fn windows(&mut self, ctx: &egui::Context) {
        let (mut open, mut ask_network) = (self.windows[0], false);
        egui::Window::new("Preferences").open(&mut open).pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center()).collapsible(false).resizable(false).show(ctx, |ui| {
            let s = &mut self.settings;
            egui::Grid::new("prefs").num_columns(2).spacing([18.0, 10.0]).show(ui, |ui| {
                ui.label("Theme");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut s.theme, ThemeMode::System, "Follow the system");
                    ui.selectable_value(&mut s.theme, ThemeMode::Dark, "Dark");
                    ui.selectable_value(&mut s.theme, ThemeMode::Light, "Light");
                });
                ui.end_row();
                ui.label("Interface size");
                ui.add(egui::Slider::new(&mut s.scale, 0.75..=1.75).step_by(0.05).custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                    .custom_parser(|s| s.trim().trim_end_matches('%').trim().parse::<f64>().ok().map(|v| v / 100.0)));
                ui.end_row();
                ui.label("Sizes");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut s.binary_units, false, "1 GB = 1000 MB");
                    ui.selectable_value(&mut s.binary_units, true, "1 GiB = 1024 MiB");
                });
                ui.end_row();
                ui.label("When it opens");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut s.reopen_last, false, "Scan my home folder");
                    ui.selectable_value(&mut s.reopen_last, true, "Scan the last folder");
                });
                ui.end_row();
                ui.label("Map");
                ui.vertical(|ui| {
                    ui.checkbox(&mut s.labels, "Show folder names");
                    ui.checkbox(&mut s.animate, "Animate zooming");
                });
                ui.end_row();
                ui.label("Trash");
                ui.checkbox(&mut s.confirm_trash, "Ask before moving things to the trash");
                ui.end_row();
                ui.label("Network drives");
                let mut on = s.network_changes;
                if ui.checkbox(&mut on, "Allow deleting and moving on network drives").changed() {
                    if on { ask_network = true; } else { s.network_changes = false; } // on: only after a yes to the warning
                }
                ui.end_row();
                ui.label("Updates");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut s.updates, Check::All, "Tell me at startup");
                    ui.selectable_value(&mut s.updates, Check::Security, "Security fixes only");
                    ui.selectable_value(&mut s.updates, Check::Never, "Never check");
                });
                ui.end_row();
            });
            ui.add_space(6.0);
            ui.label(egui::RichText::new(format!("Saved in {}", tilde(&crate::settings::path()))).weak().size(11.5));
        });
        self.windows[0] = open;
        if ask_network { self.ask = Some(Ask::Network); }

        let mut open = self.windows[1];
        egui::Window::new("Keyboard shortcuts").open(&mut open).pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center()).collapsible(false).resizable(false).show(ctx, |ui| {
            egui::Grid::new("keys").num_columns(2).spacing([24.0, 6.0]).striped(true).show(ui, |ui| {
                for (k, what) in [("Scroll", "Zoom"), ("Drag", "Pan"), ("Double-click", "Go into a folder"), ("Backspace or mouse back", "Up one level"),
                    ("Home", "Back to the top"), ("Right-click", "Actions"), ("Del", "Move the item under the pointer to the trash"),
                    ("Shift+Del", "Delete permanently (asks first)"), ("Ctrl+click", "Pick several; keys then act on all of them"), ("Checkbox in the folder list", "Pick several, too"), ("Shift+click", "Pick a range in the folder list"), ("F2", "Rename"), ("Ctrl+Z", "Undo"), ("Ctrl+L", "Go to a folder"),
                    ("Esc", "Close a window, clear the selection, then show everything again"), ("F5", "Rescan"), ("Ctrl+,", "Preferences"), ("Ctrl+Q", "Quit")] {
                    ui.label(egui::RichText::new(k).strong());
                    ui.label(what);
                    ui.end_row();
                }
            });
        });
        self.windows[1] = open;

        let mut open = self.windows[2];
        egui::Window::new("About bloatmap").open(&mut open).pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center()).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.heading(format!("bloatmap {}", env!("CARGO_PKG_VERSION")));
            ui.label("See where your disk space went.");
            ui.add_space(6.0);
            if ui.link("github.com/j-cardell/bloatmap").clicked() { actions::open(Path::new("https://github.com/j-cardell/bloatmap"), self.note(ctx)); }
            ui.label(egui::RichText::new("MIT license. Bundles the Inter font (SIL Open Font License).").weak());
        });
        self.windows[2] = open;
    }

    /// Whether a dialog is waiting for an answer.
    fn asking(&self) -> bool { self.ask.is_some() || self.root_ask.is_some() || self.confirm_root || self.closing }

    fn busy(&self) -> bool { self.scan.is_some() || self.op.is_some() }

    fn editable(&self, i: usize) -> bool { editable(&self.tree, self.filter, i) }

    fn run_op(&mut self, done: String, fail: String, involved: Vec<PathBuf>,
              f: impl FnOnce() -> ops::Result<(ops::Change, Option<ops::Undo>)> + Send + 'static) {
        self.spawn_op(done, fail, involved, move || f().map(|(c, u)| (c, u, None)));
    }

    fn spawn_op(&mut self, done: String, fail: String, involved: Vec<PathBuf>, f: impl FnOnce() -> Done + Send + 'static) {
        if self.busy() { return self.wait(); } // a scan began while a dialog was open
        let (tx, rx) = channel();
        let root = self.full.root_path.clone();
        let (older, on): (Vec<_>, _) = (self.undo.iter().flat_map(|(_, u)| u.folders()).collect(), involved.clone());
        // Copying and scanning go one call deeper per folder.
        let _ = std::thread::Builder::new().stack_size(crate::DEEP_STACK).spawn(move || {
            let (r, work) = ops::own_work(&older, &on, f);
            let r = r.map(|(c, u, warn)| {
                // Scan what appeared inside the scanned folder now, off the UI thread.
                // Not what went to a drive mounted there since: that one isn't on this map.
                let added = c.added.into_iter().map(|p| backups::real_path(&p)).filter(|p| p.starts_with(&root) && *p != root && scan::same_mount(&root, p.parent().unwrap_or(p)))
                    .filter_map(|p| scan::scan_item(&p).ok().map(|t| (p, t))).collect();
                (c.removed.iter().map(|p| backups::real_path(p)).collect(), added, u, warn)
            });
            let _ = tx.send((r, work));
        });
        self.op = Some(Op { label: done.clone(), n: 1, root: 0, done, fail, involved, rx });
    }

    /// `each` on every path in order, stopping at the first failure. Paths your own permissions stop
    /// (nothing changed yet) are done last, all together as root after one password, if `root` is given.
    /// `fail` names the action ("Couldn't delete"); `done` is the success message.
    fn run_batch(&mut self, (done, fail): (String, &str), paths: Vec<PathBuf>, extra: Option<PathBuf>, check: fn(&Path) -> ops::Result<()>,
                 each: impl Fn(&Path) -> ops::Result<(ops::Change, Option<ops::Undo>)> + Send + 'static,
                 root: Option<Box<dyn Fn(PathBuf) -> ops::AsRoot + Send>>) {
        let (n, is_root) = (paths.len(), self.is_root);
        let fail = if n == 1 { format!("{fail} {}", what(&paths)) } else { fail.to_string() };
        let mut involved = paths.clone();
        involved.extend(extra);
        if self.busy() { return self.wait(); }
        let as_root = actions::after_a_yes(self.root_asks.0.clone(), actions::as_root);
        self.spawn_op(done, fail, involved, move || batch(&paths, is_root, check, each, root, as_root));
        if let Some(op) = &mut self.op { op.n = n; }
    }

    /// Patch `full` after an operation instead of rescanning, then rebuild the view where it was. Returns the
    /// folders to scan again (in `full`), because something went into one inside them that the map doesn't have.
    fn apply(&mut self, removed: &[PathBuf], added: Vec<(PathBuf, Tree)>) -> Vec<usize> {
        let mut kept = self.kept();
        if let ([from], [(to, _)]) = (removed, &added[..]) && from.parent() == to.parent() { kept.renamed(from, to); }
        self.tree = Arc::default(); // the view may share `full`: let go so make_mut doesn't copy millions of nodes
        let missed = patch(Arc::make_mut(&mut self.full), removed, added);
        self.reclassify();
        self.show_at(self.filter, kept);
        missed
    }

    fn poll_op(&mut self, ctx: &egui::Context) {
        if let Ok(q) = self.root_asks.1.try_recv() { self.root_ask = Some(q); self.settled = Instant::now(); }
        let Some(op) = &self.op else { return };
        let (r, work) = match op.rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => { ctx.request_repaint_after(Duration::from_millis(50)); return; }
            Err(_) => (Err(ops::Fail { msg: "the operation stopped unexpectedly".into(), partial: true, denied: false }), vec![]),
        };
        let op = self.op.take().unwrap();
        for (_, u) in &mut self.undo { u.catch_up(&work); }
        self.backups.clear(); // what was a backup may have moved, or a folder became one
        match r {
            Ok((removed, added, undo, warn)) => {
                let missed = if removed.is_empty() && added.is_empty() { vec![] } else { self.apply(&removed, added) };
                self.undo_new = undo.is_some();
                // An undo is listed under another name than its own message.
                self.undo_older = undo.is_none() && op.label == op.done;
                if let Some(u) = undo {
                    // What root did, or what never happened, isn't in it.
                    let label = if u.count() < op.n { format!("{} (only {} of {})", op.label, u.count(), op.n) } else { op.label.clone() };
                    self.undo.push((label, u));
                }
                match warn { None => self.done(op.done + &by_root(op.root, op.n)), Some(e) => self.failed(&op, e) }
                match (&missed[..], &self.scan) {
                    ([], _) => {}
                    (&[i], None) if i != 0 => self.start_scan(self.full.path(i), Some(i)),
                    _ => self.start_scan(self.root.clone(), None),
                }
            }
            Err(e) => self.failed(&op, e),
        }
    }

    fn failed(&mut self, op: &Op, e: ops::Fail) {
        let msg = format!("{}: {}", op.fail, e.msg);
        // Saying no or closing the password dialog was your choice: no need to keep that up.
        if e.msg == actions::DISMISSED || e.msg == actions::DECLINED { self.toast(msg); } else { self.report(&msg); }
        // Something changed before it failed: the tree can't be trusted there, so look again.
        // One item (and maybe where it went): just that area. Several, possibly far apart: everything.
        if e.partial && op.involved.len() > 2 { self.start_scan(self.root.clone(), None); }
        else if e.partial { let to = op.involved.last().unwrap().clone(); let to = within({ let to = to.clone(); move || backups::real_path(&to) }).unwrap_or(to); self.refresh_after_move(&op.involved[0], &to); }
    }

    /// Which trash "the trash" is: a root window has root's, not yours.
    fn the_trash(&self) -> &'static str { if self.is_root { "root's trash" } else { "the trash" } }
    fn to_trash(&self) -> &'static str { if self.is_root { "Move to root's trash" } else { "Move to trash" } }

    fn trash_paths(&mut self, mut paths: Vec<PathBuf>) {
        paths.retain(|p| crate::trash::item(p).is_none()); // already there: again would lose where it came from
        if paths.is_empty() { return; }
        // Not retried as root: root's trash is no use to you, and yours can't hold root's files.
        self.run_batch((format!("Moved {} to {}", what(&paths), self.the_trash()), "Couldn't trash"), paths, None, ops::may_change,
            |p| ops::trash(p).map(|(c, u)| (c, Some(u))).map_err(|e| if e.denied {
                let why = if e.msg.starts_with("Permission denied") { "you don't have permission to move it, so it can't go to your trash" } else { &e.msg };
                ops::Fail { msg: format!("{why}. Delete permanently asks for your password instead"), ..e }
            } else { e }), None);
    }

    /// Run `f` as you; if file permissions stop it before anything changed, ask, and then run `op` as root.
    /// Done as root, it can't be undone with Ctrl+Z (that would need the password again).
    fn or_root(&self, op: ops::AsRoot, f: impl FnOnce() -> ops::Result<(ops::Change, Option<ops::Undo>)> + Send + 'static)
        -> impl FnOnce() -> ops::Result<(ops::Change, Option<ops::Undo>)> + Send + 'static {
        let (is_root, as_root) = (self.is_root, actions::after_a_yes(self.root_asks.0.clone(), actions::as_root));
        move || match f() {
            Err(e) if e.denied && !is_root => match as_root(std::slice::from_ref(&op)) {
                (_, None) => Ok((op.change(), None)),
                (_, Some(e)) => Err(e),
            },
            r => r,
        }
    }

    /// Whether `p` is in a backup or snapshot. None until the background lookup answers (the window redraws then).
    fn backup(&mut self, p: &Path) -> Option<Found> {
        if p.as_os_str().is_empty() { return None; } // a collection is things from several places
        self.backups.get(p).flatten()
    }

    /// Things here are only copied, not moved, renamed or deleted: it's a network drive and that isn't allowed there.
    fn only_copies(&self) -> bool { self.fs_network && !self.settings.network_changes }

    /// Why an action in the menu is greyed out.
    fn why_not(&self) -> String {
        if self.only_copies() { let s = ops::ONLY_COPIES; format!("{}{}.", s[..1].to_uppercase(), &s[1..]) } else { "Wait for the current operation to finish.".into() }
    }

    /// Keys act on what's under the pointer: if that's on a network drive or in a locked backup, say so instead.
    /// Not known yet: go ahead, the operation checks again before changing anything.
    fn change_blocked(&mut self, p: &Path) -> bool {
        if self.only_copies() { self.toast(format!("Not changed: {}", ops::ONLY_COPIES)); return true; }
        match self.backup(p).and_then(|f| backups::refusal(&f)) { None => false, Some(e) => { self.toast(format!("Not changed: {e}")); true } }
    }

    /// Paths of these items, or None if any is in a backup that can't be changed (that one says why).
    fn paths_of(&mut self, items: &[usize]) -> Option<Vec<PathBuf>> {
        let paths: Vec<PathBuf> = items.iter().filter(|&&i| self.editable(i)).map(|&i| self.tree.path(i)).collect();
        for p in &paths { if self.change_blocked(p) { return None; } }
        (!paths.is_empty()).then_some(paths)
    }

    fn trash_items(&mut self, items: &[usize], ask: bool) {
        let Some(mut paths) = self.paths_of(items) else { return };
        paths.retain(|p| crate::trash::item(p).is_none()); // already in the trash
        if paths.is_empty() { return self.toast("Already in the trash. Shift+Del deletes it for good".into()); }
        if ask || asks_before_trash(self.is_root, self.settings.confirm_trash, paths.len()) { if self.busy() { return self.wait(); } self.ask = Some(Ask::Trash { paths }); } else { self.trash_paths(paths); }
    }

    fn ask_move(&mut self, items: &[usize], copy: bool) {
        if self.busy() { return self.wait(); }
        // Copying out of a backup is fine, so only moves are stopped here.
        let paths: Vec<PathBuf> = if copy { items.iter().filter(|&&i| i != 0).map(|&i| self.tree.path(i)).collect() } else { match self.paths_of(items) { Some(p) => p, None => return } };
        let Some(first) = paths.first() else { return };
        self.ask = Some(Ask::Move { dest: dir_text(first.parent().unwrap_or(first)), paths, copy });
    }

    /// Selected items still in this view, minus any inside another selected folder (that folder covers them).
    fn selection(&self) -> Vec<usize> {
        if self.sel_version != self.tree_version { return vec![]; }
        self.selected.iter().copied().filter(|&i| self.editable(i)
            && !self.tree.chain(i).iter().any(|&a| a != i && self.selected.contains(&a))).collect()
    }

    fn toggle_select(&mut self, i: usize, on: Option<bool>) {
        if self.sel_version != self.tree_version { self.selected.clear(); self.sel_version = self.tree_version; }
        if !self.editable(i) { return; }
        pick(&self.tree, &mut self.selected, i, on);
    }

    /// The actions that work on several items at once, for the selection.
    fn selection_actions(&mut self, ui: &mut egui::Ui, items: &[usize]) {
        let en = !self.busy();
        let (change, why) = (en && !self.only_copies(), self.why_not());
        let size: u64 = items.iter().map(|&i| self.tree.nodes[i].size).sum();
        ui.label(egui::RichText::new(format!("{} selected  ·  {}", items.len(), human(size))).strong());
        if ui.add_enabled(change, egui::Button::new("Move to…")).on_disabled_hover_text(&why).clicked() { self.ask_move(items, false); ui.close(); }
        if ui.add_enabled(en, egui::Button::new("Copy to…")).clicked() { self.ask_move(items, true); ui.close(); }
        if ui.add_enabled(change, egui::Button::new(self.to_trash()).shortcut_text("Del")).on_disabled_hover_text(&why).clicked() { self.trash_items(items, false); ui.close(); }
        if ui.add_enabled(change, egui::Button::new(egui::RichText::new("Delete permanently…").color(ink(ui.ctx(), RED))).shortcut_text("Shift+Del")).on_disabled_hover_text(&why).clicked() {
            self.ask_delete(items); ui.close();
        }
        if ui.add(egui::Button::new("Clear selection").shortcut_text("Esc")).clicked() { self.unselect(); ui.close(); }
    }

    fn ask_rename(&mut self, i: usize) {
        if !self.editable(i) { return; }
        if self.busy() { return self.wait(); }
        let path = self.tree.path(i);
        if self.change_blocked(&path) { return; }
        self.ask = Some(Ask::Rename { name: disp(&path), path });
    }

    fn ask_delete(&mut self, items: &[usize]) {
        if self.busy() { return self.wait(); }
        let Some(paths) = self.paths_of(items) else { return };
        let size = items.iter().filter(|&&i| self.editable(i)).map(|&i| self.tree.nodes[i].size).sum();
        self.ask = Some(Ask::Delete { paths, size });
    }

    fn confirm(&mut self, ask: Ask) {
        match ask {
            Ask::Unlock { root, what, .. } => {
                backups::unlock(&root);
                self.backups.clear();
                self.toast(format!("Changes unlocked in {what} for 10 minutes. The lock comes back on its own."));
            }
            Ask::Network => self.settings.network_changes = true,
            Ask::Trash { paths } => self.trash_paths(paths),
            Ask::Rename { path, name } => {
                let n = disp(&path);
                let (involved, done) = (vec![path.clone()], format!("Renamed “{n}” to “{name}”"));
                let f = self.or_root(ops::AsRoot::Rename(path.clone(), name.clone()), move || ops::rename(&path, &name).map(|(c, u)| (c, Some(u))));
                self.run_op(done, format!("Couldn't rename “{n}”"), involved, f);
            }
            Ask::Move { paths, dest, copy } => {
                let dir = untilde(dest.trim());
                let done = format!("{} {} to {}", if copy { "Copied" } else { "Moved" }, what(&paths), tilde(&dir));
                // Where the first one lands: with one item, a failed move rescans around both places.
                let to = dir.join(paths[0].file_name().unwrap_or_default());
                let d = dir.clone();
                if copy {
                    self.run_batch((done, "Couldn't copy"), paths, Some(to), |_| Ok(()), move |p| ops::copy_into(p, &dir).map(|c| (c, None)),
                        Some(Box::new(move |p| ops::AsRoot::Copy(p, d.clone()))));
                } else {
                    self.run_batch((done, "Couldn't move"), paths, Some(to), ops::may_change, move |p| ops::move_into(p, &dir).map(|(c, u)| (c, Some(u))),
                        Some(Box::new(move |p| ops::AsRoot::Move(p, d.clone()))));
                }
            }
            Ask::Delete { paths, .. } => {
                self.run_batch((format!("Deleted {}", what(&paths)), "Couldn't delete"), paths, None, ops::may_delete, |p| ops::delete(p).map(|c| (c, None)),
                    Some(Box::new(ops::AsRoot::Delete)));
            }
        }
    }

    /// What closing the window would cut short.
    fn unfinished_work(&self) -> Option<String> {
        self.op.as_ref().map(|op| running(&op.done))
            .or_else(|| self.dupes.as_ref().is_some_and(|d| d.merging.is_some()).then(|| "Merging duplicates…".into()))
    }

    fn ask_closing(&mut self, ctx: &egui::Context) {
        let Some(work) = self.unfinished_work() else { self.closing = false; return };
        // The second time is the button below, or someone who means it.
        if ctx.input(|i| i.viewport().close_requested()) && !self.closing {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.closing = true;
        }
        if !self.closing { return; }
        let resp = egui::Modal::new(egui::Id::unique("closing")).show(ctx, |ui| {
            ui.set_max_width(440.0);
            ui.heading("Quit now?");
            ui.add_space(6.0);
            ui.label(&work);
            ui.label("Quitting leaves it half done. What's being moved or copied stays where it was, or is already complete at the new place. A copy that isn't finished stays behind too, as a hidden “.bloatmap-part” item.");
            if self.op.as_ref().is_some_and(|op| op.root > 0) { ui.label(egui::RichText::new("The part that runs as root goes on by itself.").weak()); }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let stay = ui.button("Keep going").clicked();
                if ui.button(egui::RichText::new("Quit anyway").color(ink(ui.ctx(), RED))).clicked() { ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
                stay
            }).inner
        });
        if resp.inner || resp.should_close() { self.closing = false; }
        self.settled = Instant::now(); // a question under this one only starts to count now
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn undo_last(&mut self) {
        if self.busy() { return self.wait(); }
        let Some((label, u)) = self.undo.pop() else { return self.toast("Nothing to undo".into()) };
        let involved = u.paths();
        // What couldn't be undone goes back on the list, so Ctrl+Z can try again once the way is clear.
        self.spawn_op(format!("Undone: {label}"), "Couldn't undo".into(), involved, move || Ok(match ops::undo_some(u) {
            (c, None, _) => (c, None, None),
            (c, Some(e), None) => (c, None, Some(e)),
            (c, Some(e), left) => (c, left, Some(ops::Fail { msg: format!("{}. Ctrl+Z tries again", e.msg), ..e })),
        }));
        if let Some(op) = &mut self.op { op.label = label; }
    }

    /// Your permissions weren't enough: before the password, say what would be done as root and to what. The
    /// operation's thread waits for the answer.
    fn root_dialog(&mut self, ctx: &egui::Context) {
        if self.closing { return; } // one question at a time
        let ready = armed(ctx, &mut self.settled, false, Duration::from_secs(1));
        let Some((ops, _)) = &self.root_ask else { return };
        let verb = ops[0].say().split(' ').next().unwrap_or_default().to_string();
        let mut answer = None;
        let resp = egui::Modal::new(egui::Id::unique("root-ask")).show(ctx, |ui| {
            ui.set_width(560.0);
            let red = ink(ui.ctx(), RED);
            ui.heading(if ops.len() == 1 { format!("{verb} as root?") } else { format!("{verb} {} items as root?", ops.len()) });
            ui.add_space(6.0);
            ui.label("Your own permissions aren't enough for this. As root, bloatmap would:");
            ui.add_space(4.0);
            egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                const MOST: usize = 500;
                for op in ops.iter().take(MOST) { ui.label(egui::RichText::new(one_line(op.say())).strong()); }
                if ops.len() > MOST { ui.strong(format!("and {} more", ops.len() - MOST)); }
            });
            ui.add_space(4.0);
            ui.colored_label(red, "Root can change system files, and Ctrl+Z can't undo this.");
            ui.label(egui::RichText::new("Your system may ask for your password next.").weak());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() { answer = Some(false); }
                if ui.add_enabled(ready, egui::Button::new(egui::RichText::new(format!("{verb} as root")).color(red))).clicked() { answer = Some(true); }
            });
        });
        if answer.is_none() && resp.should_close() { answer = Some(false); }
        if let Some(yes) = answer && let Some((ops, tx)) = self.root_ask.take() {
            if yes && let Some(op) = &mut self.op { op.root += ops.len(); }
            let _ = tx.send(yes);
        }
    }

    fn ask_dialog(&mut self, ctx: &egui::Context) {
        let was = self.ask_focused.take();
        let Some(mut ask) = self.ask.take() else { return };
        // The text box gets the keyboard once, when its dialog appears: after that Tab must be able to leave it.
        let which = (std::mem::discriminant(&ask), matches!(ask, Ask::Unlock { step: 2.., .. }));
        let first = was != Some(which);
        let ready = armed(ctx, &mut self.settled, first, Duration::from_millis(if matches!(ask, Ask::Network) { 1000 } else { 500 }));
        let (mut keep, mut go, mut to_trash) = (true, false, false);
        let red = ink(ctx, RED);
        let resp = egui::Modal::new(egui::Id::unique("ask")).show(ctx, |ui| {
            ui.set_width(460.0);
            // A question on top of this one gets the keys. Not a held key: it may have been held since before.
            let mut enter = !self.closing && ui.input(|i| pressed(&i.events, egui::Key::Enter, egui::Modifiers::NONE));
            if self.is_root { ui.colored_label(red, egui::RichText::new("AS ROOT").strong()); }
            match &mut ask {
                Ask::Unlock { root, what, step, typed } => {
                    let name = disp(root);
                    let (title, body) = match step {
                        0 => (format!("Unlock changes in {what}?"),
                              "bloatmap keeps backups read-only. Backups are what you reach for on your worst day: if something in here goes, the copy you'd restore from goes with it.".to_string()),
                        1 => ("Before you go on".into(),
                              "Backups like this share most of their data with each other through hardlinks. Deleting here usually frees far less than it looks like, and nothing deleted here can be undone. Future you would like a word.".into()),
                        _ => ("Last chance".into(),
                              format!("Type “{name}” to unlock changes here for 10 minutes. If something goes wrong, this backup can't save you: it's the thing you're changing.")),
                    };
                    ui.heading(title);
                    ui.add_space(6.0);
                    ui.label(body);
                    ui.add_space(8.0);
                    if *step >= 2 {
                        let r = ui.add(egui::TextEdit::singleline(typed).desired_width(f32::INFINITY).hint_text(&name));
                        if first { r.request_focus(); }
                        ui.add_space(8.0);
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Keep it locked").clicked() { keep = false; }
                        if *step < 2 {
                            if ui.button(if *step == 0 { "I understand, continue" } else { "Continue anyway" }).clicked() { *step += 1; }
                        } else if ui.add_enabled(typed.trim() == name, egui::Button::new(egui::RichText::new("Unlock for 10 minutes").color(red))).clicked() {
                            go = true;
                        }
                    });
                }
                Ask::Network => {
                    ui.heading("Allow deleting and moving on network drives?");
                    ui.add_space(6.0);
                    ui.label("Other people or computers may be using these files. bloatmap can't see them or lock them out.");
                    ui.add_space(6.0);
                    for t in ["If someone saves a file in a folder while you're deleting it, their file can be deleted too, and neither of you is told.",
                        "If you move, rename or trash something, it disappears for everyone. Anyone who has a deleted file open may get errors, or lose what they save after that.",
                        "Permanently deleted files can't be brought back."] {
                        ui.horizontal(|ui| { ui.label("•"); ui.add(egui::Label::new(t).wrap()); });
                    }
                    ui.add_space(6.0);
                    ui.label("Turn this on if you're the only one using the drive, or you're sure nobody is using it when you make changes.");
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Applies to every network drive (NFS, SMB, sshfs and similar).").weak());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Keep it off").clicked() { keep = false; }
                        if ui.add_enabled(ready, egui::Button::new(egui::RichText::new("I understand, allow it").color(red))).clicked() { go = true; }
                    });
                }
                Ask::Trash { paths } => {
                    ui.heading(format!("Move {} to {}?", what(paths), self.the_trash()));
                    ui.add_space(6.0);
                    name_list(ui, paths, self.is_root);
                    if paths.len() == 1 && !self.is_root { ui.label(egui::RichText::new("You can turn this question off in Preferences.").weak()); }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() { keep = false; }
                        if ui.add_enabled(ready, egui::Button::new(self.to_trash())).clicked() || (enter && !self.is_root) { go = true; }
                    });
                }
                Ask::Rename { path, name } => {
                    ui.heading(format!("Rename “{}”", disp(path)));
                    ui.add_space(6.0);
                    name_list(ui, std::slice::from_ref(path), self.is_root);
                    let r = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                    if first { r.request_focus(); }
                    let ok = !name.is_empty() && !name.contains('/') && *name != disp(path);
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() { keep = false; }
                        if ui.add_enabled(ok, egui::Button::new("Rename")).clicked() || (enter && ok) { go = true; }
                    });
                }
                Ask::Move { paths, dest, copy } => {
                    ui.heading(format!("{} {} to", if *copy { "Copy" } else { "Move" }, what(paths)));
                    ui.add_space(6.0);
                    name_list(ui, paths, self.is_root);
                    let r = ui.add(egui::TextEdit::singleline(dest).desired_width(f32::INFINITY).hint_text("Folder"));
                    if first { r.request_focus(); }
                    // Once per change of the text, not every frame: on a network share each look can be slow.
                    // Not a folder yet: look again every 2 s, so a share that comes back is noticed without retyping.
                    let stale = !self.dest_check.1 && self.dest_check.3.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
                    if self.dest_check.0 != *dest || stale {
                        let d = untilde(dest.trim());
                        self.dest_check = (dest.clone(), within(move || d.is_dir()).unwrap_or(false), suggest(dest), Some(Instant::now()));
                    }
                    if !self.dest_check.1 { ui.ctx().request_repaint_after(Duration::from_secs(2)); }
                    for s in self.dest_check.2.clone() { if ui.selectable_label(false, &s).clicked() { caret_to_end(ui.ctx(), r.id, &s); r.request_focus(); *dest = s; enter = false; } } // Enter picked it: not "go" yet
                    let ok = self.dest_check.1;
                    let to = untilde(dest.trim());
                    let blocked = paths.iter().find_map(|p| self.backup(&to.join(p.file_name().unwrap_or_default())).and_then(|f| backups::refusal(&f)));
                    if let Some(e) = &blocked { ui.colored_label(red, format!("Can't {} there: {e}.", if *copy { "copy" } else { "move" })); }
                    let there = paths.iter().all(|p| p.parent() == Some(&*to));
                    let ok = ok && blocked.is_none() && !there;
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(if *copy { "On btrfs or XFS, a copy on the same drive is instant and takes no space until one side changes." }
                        else { "Same drive: instant. Another drive: copies everything, then removes the original." }).weak().size(12.0));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() { keep = false; }
                        let mut b = ui.add_enabled(ok, egui::Button::new(if *copy { "Copy here" } else { "Move here" }));
                        if there { b = b.on_disabled_hover_text("Already in this folder. Type or pick another one"); }
                        if b.clicked() || (enter && ok) { go = true; }
                    });
                }
                Ask::Delete { paths, size } => {
                    ui.heading(format!("Delete {} permanently?", what(paths)));
                    ui.add_space(6.0);
                    if let ([p], false) = (&paths[..], self.is_root) { ui.label(format!("{}  ·  {}", human(*size), tilde(p))); } else { ui.label(human(*size)); name_list(ui, paths, self.is_root); }
                    ui.colored_label(red, "This can't be undone.");
                    if self.fs_network { ui.label("This is on a network drive: anything saved in it by others while it's being deleted goes too."); }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() { keep = false; }
                        if paths.iter().any(|p| crate::trash::item(p).is_none()) && ui.add_enabled(ready, egui::Button::new(format!("{} instead", self.to_trash()))).clicked() { to_trash = true; }
                        if ui.add_enabled(ready, egui::Button::new(egui::RichText::new("Delete permanently").color(red))).clicked() { go = true; }
                    });
                }
            }
        });
        if !keep { self.del_lock = None; return; } // Cancel wins: Enter on a focused Cancel button is a click on it, and also "Enter"
        if go { self.confirm(ask); }
        else if to_trash { if let Ask::Delete { paths, .. } = ask { self.trash_paths(paths); } }
        else if !resp.should_close() { self.ask = Some(ask); self.ask_focused = Some(which); }
        else { self.del_lock = None; }
    }

    /// Side panel note while looking inside a backup or snapshot.
    fn backup_banner(&mut self, ui: &mut egui::Ui, f: &Found) {
        let unlocked = backups::unlocked().filter(|(r, _)| *r == f.root);
        let (col, head, body) = match (f.tier, &unlocked) {
            (Tier::Locked, _) => (Color32::from_rgb(91, 141, 239), format!("This is {}.", f.what),
                "It's a backup: bloatmap shows what's in it but won't change anything. You can still copy things out. To restore or remove snapshots, use the tool that made them, so the rest stay consistent.".to_string()),
            (_, None) => (YELLOW, format!("This looks like {}.", f.what),
                "bloatmap is keeping it read-only. Backups are what you reach for on your worst day.".into()),
            (_, Some((_, left))) => (RED, "Changes are unlocked here.".into(),
                format!("For {}:{:02} more. Anything you change here can't be restored from this backup.", left.as_secs() / 60, left.as_secs() % 60)),
        };
        ui.add_space(4.0);
        egui::Frame::NONE.fill(col.gamma_multiply(0.18)).stroke(egui::Stroke::new(1.0, col)).corner_radius(8).inner_margin(8).show(ui, |ui| {
            ui.label(egui::RichText::new(head).strong());
            ui.label(egui::RichText::new(body).size(12.0));
            if f.tier == Tier::Guarded {
                if unlocked.is_some() {
                    if ui.button("Lock again").clicked() { backups::lock(); }
                } else if ui.button("Unlock changes…").clicked() {
                    self.ask = Some(Ask::Unlock { root: f.root.clone(), what: f.what.clone(), step: 0, typed: String::new() });
                }
            }
        });
    }

    /// Menu line: how much deleting `i` would give back, started on first show and cached per view.
    fn frees_line(&mut self, ui: &mut egui::Ui, i: usize) {
        if !self.editable(i) { return; } // can't be deleted from here, or its size here isn't all of it
        // Inside a backup that can't be changed right now, "deleting frees…" is no help.
        if self.backup(&self.tree.path(i)).and_then(|f| backups::refusal(&f)).is_some() { return; }
        let key = (self.tree_version, i);
        if !self.frees.iter().any(|f| f.key == key) {
            if self.frees.len() >= 2 { let old = self.frees.remove(0); old.job.cancel.store(true, Relaxed); }
            let job = Arc::new(crate::frees::Job::default());
            let (tx, rx) = channel();
            let (t, j) = (self.tree.clone(), job.clone());
            std::thread::spawn(move || { let _ = tx.send(crate::frees::compute(&t, i, &j)); });
            self.frees.push(FreesCheck { key, job, rx, result: None });
        }
        let f = self.frees.iter_mut().find(|f| f.key == key).unwrap();
        match f.rx.try_recv() {
            Ok(r) => f.result = r,
            Err(std::sync::mpsc::TryRecvError::Disconnected) if f.result.is_none() => // it died: not known, instead of checking forever
                f.result = Some(crate::frees::Frees { unchecked: self.tree.nodes[i].size.max(1), ..Default::default() }),
            Err(_) => {}
        }
        let weak = |ui: &mut egui::Ui, s: String| { ui.label(egui::RichText::new(s).weak().size(12.0)); };
        match f.result {
            None => {
                weak(ui, format!("Checking what deleting frees… {} files", f.job.files.load(Relaxed)));
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
            Some(r) => {
                use crate::frees::Sure;
                let (head, sure) = r.headline();
                let col = match sure {
                    Sure::Exact => ink(ui.ctx(), GREEN),
                    Sure::Partly => ink(ui.ctx(), Color32::from_rgb(150, 200, 120)),
                    Sure::Little => ink(ui.ctx(), YELLOW),
                    Sure::Unknown => ui.visuals().weak_text_color(),
                };
                ui.label(egui::RichText::new(head).color(col));
                let mut detail = |s: String, why: &str| { ui.label(egui::RichText::new(s).weak().size(12.0)).on_hover_text(why); };
                if r.compressed { detail("compressed on disk".into(), "This drive stores these files compressed, so they take up less than their size, and deleting them gives back less."); }
                if r.shared > 0 { detail(format!("{} shared (snapshot or copy)", human(r.shared)), "Reflink copies and btrfs snapshots point at the same data. It's freed only when nothing else uses it."); }
                if r.inside > 0 { detail(format!("{} of it between files in here", human(r.inside)), "The files that share it are deleted together, so it's freed too, unless a snapshot or a copy elsewhere also uses it."); }
                if r.inline > 0 && r.inline * 100 >= r.frees { detail(format!("{} in tiny files", human(r.inline)), "btrfs keeps these among its own records, and can't say whether a snapshot still holds them."); }
                if r.linked > 0 { detail(format!("{} hardlinked elsewhere", human(r.linked)), "Those files also exist under another name outside this folder, so deleting here frees nothing."); }
                if r.unchecked > 0 { detail(format!("{} couldn't be checked", human(r.unchecked)), "No permission to open these files, or the filesystem can't report sharing."); }
                if r.hidden { detail("some folders in it couldn't be read".into(), "What's in them isn't counted here. Rescan as root to see it."); }
            }
        }
    }

    fn find_dupes(&mut self) {
        let job = Arc::new(crate::dupes::Job::default());
        let (tx, rx) = channel();
        let (t, j) = (self.tree.clone(), job.clone());
        std::thread::spawn(move || { let _ = tx.send(crate::dupes::find(&t, 0, &j)); });
        self.dupes = Some(Dupes { title: format!("Duplicates in {}", self.rel_path(0)), job, rx, groups: vec![], done: false, open: true, merging: None, cancelled: None, closed_merging: false });
    }

    /// The duplicates window: progress while searching, then groups with Merge buttons.
    fn dupes_window(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.dupes else { return };
        if !d.done { match d.rx.try_recv() {
            Ok(Some(g)) => { d.done = true; d.groups = g.into_iter().map(|g| (g, MergeState::Pending)).collect(); }
            Ok(None) => { self.dupes = None; return; }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(_) => { self.dupes = None; return self.report("Couldn't look for duplicates: it stopped unexpectedly"); }
        } }
        if let Some(rx) = &d.merging {
            let ended = loop { match rx.try_recv() {
                Ok((k, g, problem)) => d.groups[k] = (g, match problem {
                    None => MergeState::Merged,
                    Some(_) if d.job.cancel.load(Relaxed) => MergeState::Pending,
                    Some(e) => MergeState::Failed(e),
                }),
                Err(e) => break e == std::sync::mpsc::TryRecvError::Disconnected,
            } };
            if ended {
                d.merging = None;
                let left = if d.job.cancel.load(Relaxed) { MergeState::Pending } else { MergeState::Failed("it stopped unexpectedly".into()) };
                for g in &mut d.groups { if g.1 == MergeState::Merging { g.1 = left.clone(); } }
            }
        }
        let mut open = d.open;
        let mut merge: Vec<usize> = vec![];
        let mut reveal = None;
        egui::Window::new(d.title.clone()).open(&mut open).default_size([620.0, 520.0]).show(ctx, |ui| {
            if !d.done {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Checking {} files · read {}", d.job.files.load(Relaxed), human(d.job.hashed.load(Relaxed))));
                    if ui.button("Cancel").clicked() { d.job.cancel.store(true, Relaxed); }
                });
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            let pending: Vec<usize> = (0..d.groups.len()).filter(|&k| d.groups[k].1 == MergeState::Pending).collect();
            let waste: u64 = pending.iter().map(|&k| d.groups[k].0.wasted()).sum();
            let freed: u64 = d.groups.iter().map(|g| g.0.freed).sum();
            let unread = d.job.unread.load(Relaxed);
            if d.groups.is_empty() { ui.label("No duplicates of 1 MB or more."); }
            if unread > 0 { ui.colored_label(ink(ui.ctx(), YELLOW), format!("{unread} file{} couldn't be read, so copies among them aren't listed", if unread == 1 { "" } else { "s" })); }
            if d.groups.is_empty() { return; }
            ui.horizontal(|ui| {
                let head = match pending.len() {
                    0 if d.merging.is_some() => "Merging…".to_string(),
                    0 => match d.groups.iter().filter(|g| matches!(g.1, MergeState::Failed(..))).count() { 0 => "All merged".to_string(), n => format!("Done, {n} not merged") },
                    1 => format!("1 group · merging frees up to {}", human(waste)),
                    n => format!("{n} groups · merging frees up to {}", human(waste)),
                };
                ui.label(egui::RichText::new(head).strong());
                if freed > 0 { ui.label(egui::RichText::new(format!("· freed up to {}", human(freed))).color(ink(ui.ctx(), GREEN))); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if d.merging.is_some() {
                        if ui.add_enabled(!d.job.cancel.load(Relaxed), egui::Button::new("Cancel")).on_hover_text("What's merged stays merged").clicked() { d.job.cancel.store(true, Relaxed); }
                    } else if ui.add_enabled(!pending.is_empty(), egui::Button::new("Merge all"))
                        .on_hover_text(MERGE_HELP).clicked() { merge = pending.clone(); }
                });
            });
            ui.label(egui::RichText::new("Merging keeps every file where it is. The copies just share one set of blocks on disk. The kernel checks the bytes match first.").weak().size(11.5));
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                let red = ink(ui.ctx(), RED);
                for (k, (g, st)) in d.groups.iter().enumerate().take(500) {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(if g.copies.len() == 1 { format!("1 copy · {}", human(g.size)) } else { format!("{} copies · {} each", g.copies.len(), human(g.size)) }).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match st {
                            MergeState::Pending => { if ui.add_enabled(d.merging.is_none(), egui::Button::new(format!("Merge · frees up to {}", human(g.wasted())))).on_hover_text(MERGE_HELP).clicked() { merge = vec![k]; } }
                            MergeState::Merging => { ui.spinner(); }
                            MergeState::Merged => { ui.colored_label(ink(ui.ctx(), GREEN), format!("Merged · freed up to {}", human(g.freed))); }
                            MergeState::Failed(_) => {
                                if ui.add_enabled(d.merging.is_none(), egui::Button::new("Try again")).clicked() { merge = vec![k]; }
                                ui.colored_label(red, if g.freed > 0 { format!("Partly merged · freed up to {}", human(g.freed)) } else { "Not merged".into() });
                            }
                        });
                    });
                    if let MergeState::Failed(e) = st { ui.colored_label(red, e); } // its own line: it can be long
                    for copy in &g.copies {
                        for (n, p) in copy.paths.iter().enumerate() {
                            let shown = tilde(p);
                            let text = if n == 0 { shown } else { format!("    ↳ {shown}  (already shares blocks)") };
                            if ui.add(egui::Label::new(egui::RichText::new(text).size(12.0)).truncate().sense(egui::Sense::click()))
                                .on_hover_text("Show in file manager").clicked() { reveal = Some(p.clone()); }
                        }
                    }
                    ui.separator();
                }
                if d.groups.len() > 500 { ui.label(format!("…and {} more groups", d.groups.len() - 500)); }
            });
        });
        if d.open && !open { d.closed_merging = d.merging.is_some(); }
        d.open = open;
        if !merge.is_empty() {
            let (tx, rx) = channel();
            let work: Vec<(usize, crate::dupes::Group)> = merge.iter().map(|&k| { d.groups[k].1 = MergeState::Merging; (k, d.groups[k].0.clone()) }).collect();
            d.job.cancel.store(false, Relaxed);
            let job = d.job.clone();
            std::thread::spawn(move || for (k, mut g) in work {
                if job.cancel.load(Relaxed) { break; }
                let problem = crate::dupes::merge(&mut g, &job.cancel);
                let _ = tx.send((k, g, problem));
            });
            d.merging = Some(rx);
        }
        if d.merging.is_some() { ctx.request_repaint_after(Duration::from_millis(100)); }
        // Stuck on a share that's gone: stop waiting for the search, like for a scan. Its threads end when it answers.
        if !d.done && d.job.cancel.load(Relaxed) {
            if d.cancelled.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1) { self.dupes = None; return; }
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        // Closing the window stops what it was doing; that takes a moment.
        let mut stopped = None;
        if !open && d.busy() { d.job.cancel.store(true, Relaxed); } else if !open {
            let freed: u64 = d.groups.iter().map(|g| g.0.freed).sum();
            if d.closed_merging { stopped = Some(format!("Stopped merging duplicates · freed up to {}", human(freed))); }
            self.dupes = None;
        }
        if let Some(s) = stopped { self.toast(s); }
        if let Some(p) = reveal { actions::reveal(&p, self.note(ctx)); }
    }

    /// Places menu and the Go to folder box (Ctrl+L), with folder suggestions as you type.
    fn goto_bar(&mut self, ui: &mut egui::Ui) {
        let mut open = None;
        // Every few seconds at most, not every frame: a desktop folder can sit on a share that has gone away.
        // On a thread, and the next only once that's back.
        if let Some(list) = self.places_rx.as_ref().and_then(|rx| rx.try_recv().ok()) { self.places.1 = list; self.places_rx = None; }
        if self.places_rx.is_none() && self.places.0.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
            let (tx, rx) = channel();
            (self.places.0, self.places_rx) = (Some(Instant::now()), Some(rx));
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || { let _ = tx.send(places()); ctx.request_repaint(); });
        }
        let list = self.places.1.clone();
        ui.menu_button("Places", |ui| {
            for (name, p) in list {
                if ui.button(name).on_hover_text(p.display().to_string()).clicked() { open = Some(p); ui.close(); }
            }
        });
        // lock_focus keeps Tab in the box, to complete what's typed, instead of moving to the next widget.
        let typed = !self.goto.is_empty();
        let edit = egui::TextEdit::singleline(&mut self.goto).hint_text("Go to folder…  Ctrl+L").desired_width(240.0).lock_focus(typed);
        let resp = ui.add(edit);
        if typed && resp.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab))
            && let Some(c) = complete(&self.goto) {
            self.goto = c;
            caret_to_end(ui.ctx(), resp.id, &self.goto);
        }
        if (!self.asking() && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::L))) || std::mem::take(&mut self.focus_goto) {
            resp.request_focus();
            let at = if self.tree.nodes.is_empty() { PathBuf::new() } else { self.tree.path(self.focus) };
            self.goto = dir_text(if at.as_os_str().is_empty() { &self.root } else { &at }); // a collection has no path of its own. Not what was typed before Esc
            // Selected, like a browser's address bar: typing replaces it, an arrow key keeps it to edit.
            let mut st = egui::TextEdit::load_state(ui.ctx(), resp.id).unwrap_or_default();
            st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(self.goto.chars().count()))));
            st.store(ui.ctx(), resp.id);
        }
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.goto.trim().is_empty() {
            open = Some(untilde(self.goto.trim()));
        }
        // A press on the list takes the focus from the box: stay for that frame, or there's nothing left to click.
        if (resp.has_focus() || resp.lost_focus()) && !self.goto.is_empty() {
            if self.goto_list.0 != self.goto { self.goto_list = (self.goto.clone(), suggest(&self.goto)); }
            if !self.goto_list.1.is_empty() {
                egui::Area::new(resp.id.with("suggest")).order(egui::Order::Foreground).fixed_pos(resp.rect.left_bottom() + egui::vec2(0.0, 4.0)).show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_min_width(resp.rect.width());
                        for s in &self.goto_list.1 { if ui.add(egui::Button::new(s).frame(false)).is_pointer_button_down_on() { open = Some(untilde(s)); } }
                    });
                });
            }
        }
        if let Some(p) = open { self.goto.clear(); self.open_path(&p); }
    }

    /// What's under the pointer, next to it.
    fn hover_card(&mut self, ctx: &egui::Context, leaf: usize, dir: usize, mut at: Pos2) {
        let t = self.tree.clone();
        let n = &t.nodes[leaf];
        let mut card = format!("{}\n{}  ·  {}\n{:.1}% of folder  ·  {:.2}% of total", self.rel_path(leaf), human(n.size),
            if n.flags & DIR != 0 { "Folder" } else { KINDS[n.kind as usize].0 },
            100.0 * n.size as f64 / t.nodes[dir].size.max(1) as f64, 100.0 * n.size as f64 / t.nodes[0].size.max(1) as f64);
        if n.flags & DIR == 0 { card += &format!("\nChanged {}", ago(n.days, crate::tree::today())); }
        if n.flags & FOREIGN != 0 && !self.is_root { card += "\nOwned by another user: changes may ask for your password"; }
        if n.flags & INCOMPLETE != 0 { card += "\nCouldn't be read completely: more may be in there"; }
        let path = t.path(leaf);
        if unfinished(&path) { card += "\nUnfinished copy left by bloatmap: safe to delete if no copy is running"; }
        match self.backup(&path) {
            Some(f) if f.tier == Tier::Hint => card += "\nMight be a backup, going by its name",
            Some(f) if f.tier == Tier::Guarded && backups::unlocked().is_some_and(|(r, _)| r == f.root) => card += &format!("\nIn {}: changes unlocked", f.what),
            Some(f) => card += &format!("\nIn {}: read-only in bloatmap", f.what),
            None => {}
        }
                // On top of everything and kept inside the window, so long paths can spill over the side panels.
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("card")));
        let screen = ctx.content_rect();
        // Wrapped: the end of a long path is the name of what Del would act on.
        let galley = painter.layout(card, egui::FontId::proportional(13.0), Color32::WHITE, (screen.width() - 40.0).max(80.0));
        at.x = at.x.min(screen.max.x - galley.size().x - 20.0).max(screen.min.x + 12.0);
        at.y = at.y.min(screen.max.y - galley.size().y - 20.0).max(screen.min.y + 12.0);
        let bg = Rect::from_min_size(at, galley.size()).expand(9.0);
        painter.rect_filled(bg.translate(egui::vec2(0.0, 3.0)), 9.0, Color32::from_black_alpha(90));
        painter.rect_filled(bg, 9.0, Color32::from_rgba_unmultiplied(24, 26, 32, 240));
        painter.rect_filled(Rect::from_min_size(bg.min, egui::vec2(4.0, bg.height())), egui::CornerRadius { nw: 9, sw: 9, ne: 0, se: 0 }, color(KINDS[n.kind as usize].1));
        painter.galley(at, galley, Color32::WHITE);
    }

    /// The right-click menu of an item, or of the selection if it's part of that. `parent`: offer its folder too
    /// (in the Folders panel that has a row of its own).
    fn item_menu(&mut self, ui: &mut egui::Ui, target: usize, parent: bool) {
        let t = self.tree.clone();
        let sel = self.selection();
        ui.set_min_width(220.0);
        if t.chain(target).iter().any(|a| sel.contains(a)) { return self.selection_actions(ui, &sel); }
        let title = |i: usize| if i == 0 { self.rel_path(0) } else { t.name(i) };
        let up = t.nodes[target].parent as usize;
        let (name, up_name) = (title(target), title(up));
        let head = |ui: &mut egui::Ui, name: &str, i: usize| ui.label(egui::RichText::new(format!("{name}  ·  {}", human(t.nodes[i].size))).strong());
        head(ui, &name, target);
        self.frees_line(ui, target);
        ui.separator();
        self.actions_menu(ui, target, true);
        if parent && target != 0 {
            ui.separator();
            ui.menu_button(format!("Folder “{up_name}”"), |ui| {
                head(ui, &up_name, up);
                self.frees_line(ui, up);
                ui.separator();
                self.actions_menu(ui, up, false); // keys act on the item under the pointer, not this folder
            });
        }
    }

    /// Del, Shift+Del and F2 on the item under the pointer. On (or inside) a selected item, the first two act on the whole selection.
    /// Whether one of them was pressed.
    fn item_keys(&mut self, ui: &egui::Ui, h: usize, pos: Pos2, aim: Aim) -> bool {
        let down = |k, m| ui.input(|i| pressed(&i.events, k, m));
        let shift = down(egui::Key::Delete, egui::Modifiers::SHIFT);
        let (del, f2) = (shift || down(egui::Key::Delete, egui::Modifiers::NONE), down(egui::Key::F2, egui::Modifiers::NONE));
        if !del && !f2 { return false; }
        let sel = self.selection();
        let in_sel = self.tree.chain(h).iter().any(|a| sel.contains(a));
        if aim == Aim::Map && !(in_sel && del) && self.tree.chain(self.focus).contains(&h) {
            self.toast("Files too small to draw here. Zoom in, or point at one in the folder list".into());
            return true;
        }
        if !(in_sel && del) && !self.editable(h) {
            self.toast(if h == 0 { "That's the whole view. Pick something in it" }
                else if self.tree.nodes[h].flags & SKIPPED != 0 { "Snapshots, other drives and folders you can't open can't be changed here" }
                else { "Some files in this folder are hidden by the filter. Show everything to change the folder" }.into());
            return true;
        }
        // Picked some, but pointing at another: no telling which is meant. The menu names its item.
        if del && !in_sel && !sel.is_empty() && aim != Aim::Menu {
            self.toast(format!("Nothing changed: {} picked, but not the one under the pointer. Point at a picked one, or press Esc to pick nothing", if sel.len() == 1 { "1 item is".into() } else { format!("{} items are", sel.len()) }));
            return true;
        }
        let items = if in_sel { sel } else { vec![h] };
        // Between the drawn items of a folder it's easy to think you're on a file: ask first.
        let ask = aim == Aim::Map && !in_sel && layout::behind(&self.tree, &self.rects, h);
        if aim == Aim::Menu { self.del_lock = None; } // the menu names its item
        // After a trash the next item slides under the pointer; a second Del waits until the pointer moves.
        if self.del_lock.is_some_and(|l| l.distance(pos) > 4.0) { self.del_lock = None; }
        if del && shift { self.ask_delete(&items); }
        else if del && self.del_lock.is_some() { self.toast("Move the pointer to pick the next item to trash".into()); }
        else if del {
            self.trash_items(&items, ask);
            if self.op.is_some() || self.ask.is_some() { self.del_lock = Some(pos); } // nothing slides if it was refused
        }
        if f2 { self.ask_rename(h); }
        true
    }

    /// Left panel: the current view as a folder tree, biggest first. Click to zoom; follows the map's focus.
    fn folders_panel(&mut self, ui: &mut egui::Ui) {
        if self.tree.nodes.is_empty() || self.layout_version != self.tree_version {
            ui.take_available_space(); // an empty panel would shrink to its smallest, and stay that way
            return;
        }
        let t = self.tree.clone();
        let follow = self.panel_focus != self.focus;
        if follow { self.expanded.extend(t.chain(self.focus)); self.panel_focus = self.focus; }
        self.expanded.insert(0);
        self.selection_bar(ui);
        let rows = folder_rows(&t, &self.expanded);
        let order: Vec<usize> = rows.iter().map(|r| r.0).filter(|&i| i < t.nodes.len()).collect();
        let sel = self.selection();
        let mut pick = None;
        let font = egui::FontId::proportional(13.0);
        let (text, weak, hover) = (ui.visuals().strong_text_color(), ui.visuals().weak_text_color(), ui.visuals().widgets.hovered.weak_bg_fill);
        let any_menu = egui::Popup::is_any_open(ui.ctx()); // another row's: that one stays the item in question
        let (mut toggle, mut go) = (None, None);
        let mut covered: Option<usize> = None; // depth of a selected folder: rows deeper than it are part of it
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (i, d) in rows {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 21.0), egui::Sense::hover());
                // By node and tree version: a menu left open when the tree changes closes, instead of moving to another row.
                let resp = ui.interact(rect, egui::Id::unique(("folder row", self.tree_version, i)), egui::Sense::click());
                let painter = ui.painter_at(rect);
                const BOX: f32 = 17.0; // room for the checkbox
                let x = rect.left() + BOX + 4.0 + d as f32 * 14.0;
                if i > t.nodes.len() {
                    let p = usize::MAX - i;
                    let hidden: u64 = t.children(p).skip(MAX_KIDS).map(|c| t.nodes[c].size).sum();
                    painter.text(egui::pos2(x + 14.0, rect.center().y), egui::Align2::LEFT_CENTER,
                        format!("… {} more · {}", t.children(p).filter(|&c| t.nodes[c].size > 0).count() - MAX_KIDS, human(hidden)), font.clone(), weak);
                    continue;
                }
                let n = &t.nodes[i];
                let col = color(KINDS[n.kind as usize].1);
                if covered.is_some_and(|c| d <= c) { covered = None; }
                let (picked, inside) = (sel.contains(&i), covered.is_some());
                if picked { covered = Some(d); }
                if picked || inside { painter.rect_filled(rect, 4.0, Color32::from_rgba_unmultiplied(242, 193, 78, if picked { 60 } else { 25 })); }
                else if i == self.focus { painter.rect_filled(rect, 4.0, col.gamma_multiply(0.25)); }
                else if resp.hovered() { painter.rect_filled(rect, 4.0, hover); }
                let menu = self.panel_menu_open_on(&resp, i);
                if menu { painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.0, weak), egui::StrokeKind::Inside); }
                else if resp.hovered() && !any_menu { self.panel_hover = Some((i, egui::pos2(rect.right() + 14.0, rect.top()))); }
                // A checkbox where it can be picked: on the row under the pointer, and on all once something is.
                let pickable = self.editable(i) && !inside;
                if picked || (pickable && (resp.hovered() || !sel.is_empty())) {
                    let b = Rect::from_center_size(egui::pos2(rect.left() + BOX / 2.0 + 1.0, rect.center().y), egui::vec2(12.0, 12.0));
                    let yellow = YELLOW;
                    if picked {
                        painter.rect_filled(b, 3.0, yellow);
                        painter.line(vec![b.min + egui::vec2(2.5, 6.0), b.min + egui::vec2(5.0, 8.5), b.min + egui::vec2(9.5, 3.5)], egui::Stroke::new(1.8, Color32::from_rgb(24, 26, 32)));
                    } else { painter.rect_stroke(b, 3.0, egui::Stroke::new(1.2, weak), egui::StrokeKind::Inside); }
                }
                if resp.has_focus() {
                    self.row_focus = Some(i);
                    painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.5, text), egui::StrokeKind::Inside);
                    if resp.gained_focus() { resp.scroll_to_me(None); }
                }
                // Share of the parent, as a thin bar along the bottom.
                let parent = if i == 0 { 0 } else { n.parent as usize };
                let frac = n.size as f32 / t.nodes[parent].size.max(1) as f32;
                painter.rect_filled(Rect::from_min_size(egui::pos2(x, rect.bottom() - 3.0), egui::vec2((rect.right() - x - 4.0) * frac, 2.0)), 1.0, col.gamma_multiply(0.8));
                let openable = t.is_dir(i) && n.count > 0 && n.flags & SKIPPED == 0;
                if openable {
                    let open = self.expanded.contains(&i);
                    let c = egui::pos2(x + 4.0, rect.center().y);
                    let pts = if open { vec![c + egui::vec2(-4.0, -2.0), c + egui::vec2(4.0, -2.0), c + egui::vec2(0.0, 3.0)] }
                        else { vec![c + egui::vec2(-2.0, -4.0), c + egui::vec2(3.0, 0.0), c + egui::vec2(-2.0, 4.0)] };
                    painter.add(egui::Shape::convex_polygon(pts, weak, egui::Stroke::NONE));
                }
                let size = painter.layout_no_wrap(human(n.size), font.clone(), weak);
                let mut job = egui::text::LayoutJob::simple_singleline(if i == 0 { self.rel_path(0) } else { t.name(i).to_string() }, font.clone(),
                    if t.is_dir(i) { text } else { weak });
                job.wrap = egui::text::TextWrapping { max_width: (rect.right() - size.size().x - 12.0 - (x + 14.0)).max(10.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                let name = painter.layout_job(job);
                painter.galley(egui::pos2(x + 14.0, rect.center().y - name.size().y / 2.0), name, text);
                painter.galley(egui::pos2(rect.right() - 6.0 - size.size().x, rect.center().y - size.size().y / 2.0), size, text);
                if follow && i == self.focus { resp.scroll_to_me(Some(egui::Align::Center)); }
                let m = ui.input(|inp| inp.modifiers);
                let on_box = resp.interact_pointer_pos().is_some_and(|p| p.x < rect.left() + BOX);
                if resp.clicked() && (m.command || m.shift || (on_box && pickable)) { pick = Some((i, m.shift)); }
                else if resp.clicked() {
                    let on_arrow = resp.interact_pointer_pos().is_some_and(|p| p.x < x + 12.0);
                    if openable && (on_arrow || i == self.focus) { toggle = Some(i); }
                    if !on_arrow { go = Some(if t.is_dir(i) { i } else { parent }); }
                }
                if resp.double_clicked() && !on_box && !m.command && !m.shift && !t.is_dir(i) { actions::open(&t.path(i), self.note(ui.ctx())); }
            }
        });
        if let Some(i) = toggle && !self.expanded.remove(&i) { self.expanded.insert(i); }
        if let Some((i, range)) = pick {
            let at = |x: usize| order.iter().position(|&o| o == x);
            let anchor = self.sel_anchor.filter(|_| self.sel_version == self.tree_version); // indices from another view mean nothing
            match (range, anchor.and_then(at), at(i)) {
                (true, Some(a), Some(b)) => for &r in &order[a.min(b)..=a.max(b)] { self.toggle_select(r, Some(true)); },
                _ => { self.toggle_select(i, None); self.sel_anchor = Some(i); }
            }
        }
        if let Some(i) = go && i != self.focus { self.expanded.insert(i); self.go_to(i); self.panel_focus = i; }
        if let Some((i, at)) = self.panel_hover { self.hover_card(ui.ctx(), i, t.nodes[i].parent as usize, at); }
    }

    /// Right-click on row `i`: whether its menu is open.
    fn panel_menu_open_on(&mut self, resp: &egui::Response, i: usize) -> bool {
        if resp.secondary_clicked() { self.panel_menu = Some((i, self.tree_version)); }
        if self.panel_menu != Some((i, self.tree_version)) { return false; }
        resp.context_menu(|ui| self.item_menu(ui, i, false));
        let open = resp.context_menu_opened();
        self.panel_menu_open |= open;
        open
    }

    /// Below the list while something is picked: how much, and what to do with it. Stays put while the list scrolls.
    fn selection_bar(&mut self, ui: &mut egui::Ui) {
        let sel = self.selection();
        if sel.is_empty() { return; }
        egui::Panel::bottom("selection").show(ui, |ui| {
            ui.add_space(5.0);
            let size: u64 = sel.iter().map(|&i| self.tree.nodes[i].size).sum();
            let mut names: Vec<String> = sel.iter().take(12).map(|&i| format!("{}  ·  {}", self.rel_path(i), human(self.tree.nodes[i].size))).collect();
            if sel.len() > 12 { names.push(format!("and {} more", sel.len() - 12)); }
            ui.strong(format!("{} selected  ·  {}", sel.len(), human(size))).on_hover_text(names.join("\n"));
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.busy(), egui::Button::new("Trash")).on_hover_text(self.to_trash()).clicked() { self.trash_items(&sel, false); }
                ui.menu_button("More", |ui| self.selection_actions(ui, &sel));
                if ui.button("Clear").clicked() { self.unselect(); }
            });
            ui.add_space(3.0);
        });
    }

    /// For keys and buttons that can't do anything right now.
    fn wait(&mut self) { self.toast(if self.op.is_some() { "Wait for the current operation to finish" } else { "Wait for the scan to finish" }.into()); }
    /// For what opens other programs: that happens off the window's thread, and may fail there.
    fn note(&self, ctx: &egui::Context) -> actions::Report {
        let (tx, ctx) = (self.notes.0.clone(), ctx.clone());
        Box::new(move |msg| { let _ = tx.send(msg); ctx.request_repaint(); })
    }

    fn unselect(&mut self) { self.selected.clear(); self.sel_anchor = None; }

    fn toast(&mut self, msg: String) { self.toast = Some((msg, Instant::now(), false)); }
    fn done(&mut self, msg: String) { self.toast = Some((msg, Instant::now(), true)); }

    /// Zoom to any node, even one too small to be drawn right now: lay out with it as focus, then zoom.
    fn go_to(&mut self, i: usize) {
        if self.layout_version == self.tree_version && self.rects[i][2] * self.rects[i][3] > 0.0 { return self.zoom_to(i); }
        self.focus = i;
        self.pending_zoom = Some(i);
        self.request_layout(self.world, self.view);
    }

    /// Show `path`: zoom to it if it's in the scan, otherwise scan it.
    fn open_path(&mut self, path: &Path) {
        let (p, root) = (path.to_path_buf(), self.full.root_path.clone());
        let (path, same_drive) = match within(move || std::fs::canonicalize(&p).map(|p| { let (dir, same) = (p.is_dir(), scan::same_mount(&root, &p)); (p, dir, same) })) {
            Some(Ok((p, true, same))) => (p, same),
            Some(Ok((p, false, _))) => { self.toast(format!("{} isn't a folder", p.display())); return; }
            Some(Err(e)) => { self.toast(format!("Can't open {}: {e}", path.display())); return; }
            None => { self.toast(format!("{} isn't answering. If it's a network share, it may be down or unreachable.", path.display())); return; }
        };
        // Something may have been mounted there since the scan: that gets a map of its own.
        // During a rescan of one folder the map stays usable. (During a full scan there's no box to type this in.)
        if same_drive && let Some(i) = self.full.find(&path).filter(|&i| self.full.nodes[i].flags & SKIPPED == 0) {
            if !self.filter.is_all() { self.show(Filter::default()); } // the folder may be outside the filter
            self.focus = i;
            self.pending_zoom = Some(i);
            let world = [1000.0 * self.screen[0] / self.screen[1], 1000.0];
            self.request_layout(world, [0.0, 0.0, world[0], world[1]]);
            // Going somewhere means you want it as it is now, not as it was at the last scan.
            if !self.busy() { self.start_scan(path, (i != 0).then_some(i)); }
        } else if self.op.is_some() {
            self.toast("That folder isn't scanned yet. Try again when the running operation is done.".into());
        } else if self.scan.is_none() {
            self.start_scan(path.clone(), None); // before changing root: Cancel goes back to it
            self.root = path;
            self.filter = Filter::default();
            self.focus = 0;
        } else {
            self.wait();
        }
    }

    fn zoom_to(&mut self, idx: usize) {
        if self.layout_version != self.tree_version { return; }
        self.focus = idx;
        self.anim = Some((self.view, self.clamp_view(self.rects[idx]), Instant::now()));
    }

    fn clamp_view(&self, mut v: [f32; 4]) -> [f32; 4] {
        v[2] = v[2].clamp(self.world[0] * 1e-6, self.world[0]);
        v[3] = v[3].clamp(self.world[1] * 1e-6, self.world[1]);
        v[0] = v[0].clamp(0.0, self.world[0] - v[2]);
        v[1] = v[1].clamp(0.0, self.world[1] - v[3]);
        v
    }

    /// "Images + Video in Games + Caches", and the color of its first part. `place`: name the scanned
    /// folder when no collection is picked, so it reads "files in ~/Downloads not changed in 1 year".
    fn filter_label(&self, place: bool) -> (String, u32) {
        let f = self.filter;
        let kinds: Vec<usize> = (0..KINDS.len()).filter(|&k| f.kinds & 1 << k != 0).collect();
        let colls: Vec<usize> = (0..self.collections.len()).filter(|&k| f.colls & 1 << k != 0).collect();
        let join = |v: Vec<&str>| v.join(" + ");
        let k = join(kinds.iter().map(|&k| KINDS[k].0).collect());
        let mut c = join(colls.iter().map(|&k| self.collections[k].name).collect());
        if c.is_empty() && place { c = tilde(&self.full.root_path); }
        let mut label = match (k.is_empty(), c.is_empty()) { (false, false) => format!("{k} in {c}"), (true, _) => c, (_, true) => k };
        if f.age > 0 {
            let age = format!("not changed in {}", AGES[f.age as usize - 1].0);
            label = if label.is_empty() { format!("files {age}") } else if f.kinds == 0 { format!("files in {label} {age}") } else { format!("{label}, {age}") };
        }
        let col = kinds.first().map(|&k| KINDS[k].1).or(colls.first().map(|&k| self.collections[k].color)).unwrap_or(0x8892A6);
        (label, col)
    }


    fn rel_path(&self, i: usize) -> String {
        if i == 0 && !self.filter.is_all() {
            return self.filter_label(true).0;
        }
        tilde(&self.tree.path(i))
    }

    /// The right-click actions for one node.
    fn actions_menu(&mut self, ui: &mut egui::Ui, i: usize, keys: bool) {
        let path = self.tree.path(i);
        let is_dir = self.tree.is_dir(i);
        let dir = if is_dir { path.clone() } else { path.parent().unwrap_or(&path).to_path_buf() };
        let has_path = !path.as_os_str().is_empty(); // a collection is things from several places
        if has_path {
        if ui.button(if is_dir { "Open folder" } else { "Open" }).clicked() { actions::open(&path, self.note(ui.ctx())); ui.close(); }
        if ui.button("Show in file manager").clicked() { actions::reveal(&path, self.note(ui.ctx())); ui.close(); }
        if ui.button("Open terminal here").clicked() { actions::terminal(&dir, self.note(ui.ctx())); ui.close(); }
        if ui.button("Copy path").clicked() { ui.ctx().copy_text(path.display().to_string()); ui.close(); }
        }
        let backup = self.backup(&path);
        let unlocked = |f: &Found| backups::unlocked().is_some_and(|(r, _)| r == f.root);
        let locked = backup.as_ref().is_some_and(|f| f.tier == Tier::Locked || (f.tier == Tier::Guarded && !unlocked(f)));
        if let Some(f) = &backup {
            ui.separator();
            match f.tier {
                Tier::Locked => { ui.label(egui::RichText::new(format!("In {}. It's a backup: bloatmap won't change it. Copying things out still works.", f.what)).weak()); }
                Tier::Guarded if locked => {
                    ui.label(egui::RichText::new(format!("In {}, read-only in bloatmap.", f.what)).weak());
                    if ui.button("Unlock changes here…").clicked() {
                        self.ask = Some(Ask::Unlock { root: f.root.clone(), what: f.what.clone(), step: 0, typed: String::new() });
                        ui.close();
                    }
                }
                Tier::Guarded => { ui.colored_label(ink(ui.ctx(), RED), format!("Changes unlocked in {}", f.what)); }
                Tier::Hint => { ui.label(egui::RichText::new("Might be a backup, going by its name. Take care.").weak()); }
            }
        }
        let part = is_dir && self.filter.hides_files(); // copying takes the hidden files too
        if locked && i != 0 && !part {
            ui.separator();
            if ui.add_enabled(!self.busy(), egui::Button::new("Copy to…")).on_hover_text("Copy it out of the backup: the backup itself isn't changed").clicked() {
                self.ask_move(&[i], true); ui.close();
            }
        }
        if self.editable(i) && !locked {
            ui.separator();
            let en = !self.busy();
            let (change, why) = (en && !self.only_copies(), self.why_not());
            if ui.add_enabled(change, egui::Button::new("Rename…").shortcut_text(if keys { "F2" } else { "" })).on_disabled_hover_text(&why).clicked() { self.ask_rename(i); ui.close(); }
            if ui.add_enabled(change, egui::Button::new("Move to…")).on_disabled_hover_text(&why).clicked() { self.ask_move(&[i], false); ui.close(); }
            if ui.add_enabled(en, egui::Button::new("Copy to…")).clicked() { self.ask_move(&[i], true); ui.close(); }
            if crate::trash::item(&path).is_none() && ui.add_enabled(change, egui::Button::new(self.to_trash()).shortcut_text(if keys { "Del" } else { "" })).on_disabled_hover_text(&why).clicked() { self.trash_items(&[i], false); ui.close(); }
            let foreign = !self.is_root && self.tree.nodes[i].flags & FOREIGN != 0;
            let del = ui.add_enabled(change, egui::Button::new(egui::RichText::new("Delete permanently…").color(ink(ui.ctx(), RED))).shortcut_text(if keys { "Shift+Del" } else { "" }))
                .on_disabled_hover_text(&why);
            let del = if foreign { del.on_hover_text("Something in here belongs to another user, so this will ask for your password") } else { del };
            if del.clicked() { self.ask_delete(&[i]); ui.close(); }
        }
        if i != 0 && part {
            ui.separator();
            ui.label(egui::RichText::new("Filtered view: Show everything to copy, move or delete it").weak());
        }
        if let Some((item, info)) = crate::trash::item(&path) {
            ui.separator();
            let label = if item == path { "Restore to original location".to_string() }
                else { format!("Restore “{}” to original location", item.file_name().unwrap_or_default().to_string_lossy()) };
            let to = crate::trash::original(&info).map_or_else(|e| format!("Unknown: {e}"), |p| p.display().to_string());
            if ui.add_enabled(!self.busy() && !self.only_copies(), egui::Button::new(label)).on_hover_text(format!("Back to {to}")).on_disabled_hover_text(self.why_not()).clicked() {
                ui.close();
                let n = disp(&item);
                self.run_op(format!("Restored “{n}” to {to}"), format!("Couldn't restore “{n}”"), std::iter::once(item.clone()).chain(crate::trash::original(&info).ok()).collect(),
                    move || ops::undo(ops::Undo::restore(item, info)).map(|c| (c, None)));
            }
        }
        if is_dir {
            ui.separator();
            // Not of a snapshot or another drive: that would add it to this one's total. "Go to folder" opens it by itself.
            if has_path && self.tree.nodes[i].flags & (SNAPSHOT | OTHER_FS) == 0
            // shortcut: rescan only from the full view; in a collection view indices don't map to `full`.
                && ui.add_enabled(!self.busy() && self.filter.is_all(), egui::Button::new("Rescan folder")).clicked() {
                if i == 0 { self.start_scan(self.root.clone(), None); } else { self.start_scan(path.clone(), Some(i)); }
                ui.close();
            }
            if ui.button("Zoom into folder").clicked() { self.go_to(i); ui.close(); }
        }
    }

    /// The line at the bottom: what's running and what just happened. Always there and always one line high, so
    /// that a message doesn't push the map around.
    fn status_strip(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status").exact_size(30.0).show(ui, |ui| ui.horizontal_centered(|ui| {
            let running_now = self.op.as_ref().map(|op| running(&op.done));
            if let Some(text) = &running_now { ui.spinner(); ui.label(text); }
            if self.scan.as_ref().is_some_and(|s| s.target.is_some()) {
                ui.spinner();
                ui.label("Rescanning…");
                if ui.button("Cancel").clicked() { self.cancel_scan(); }
            }
            let shown = self.toast.clone().filter(|(msg, t, good)| t.elapsed() < Duration::from_secs(if self.undoable(msg, *good) { 10 } else { 5 }));
            if let Some((msg, _, good)) = shown {
                if self.undoable(&msg, good) && ui.add_enabled(!self.busy(), egui::Button::new("Undo").shortcut_text("Ctrl+Z")).clicked() { self.undo_last(); }
                let col = if good { ink(ui.ctx(), GREEN) } else { ink(ui.ctx(), RED) };
                ui.add(egui::Label::new(egui::RichText::new(&msg).color(col)).truncate()).on_hover_text(msg);
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            } else if !self.busy() {
                ui.label(egui::RichText::new("Scroll to zoom  ·  right-click for actions  ·  Ctrl+click to pick several  ·  all keys: Help > Keyboard shortcuts").weak().size(11.5));
            }
        }));
    }

    /// Whether the message on screen is about the last thing Ctrl+Z would undo.
    fn undoable(&self, msg: &str, good: bool) -> bool { good && self.undo_new && self.undo.last().is_some_and(|(l, _)| l.starts_with(msg)) }

    fn scanning_screen(&mut self, ui: &mut egui::Ui) {
        let mut cancel = false;
        let Some(s) = &self.scan else { return };
        let (files, bytes) = (s.progress.files.load(Relaxed), s.progress.bytes.load(Relaxed));
        let secs = s.started.elapsed().as_secs_f32();
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(ui.visuals().extreme_bg_color)).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.38);
                if self.is_root { ui.colored_label(ink(ui.ctx(), RED), egui::RichText::new("ROOT").size(20.0).strong()); }
                ui.add(egui::Spinner::new().size(28.0));
                ui.add_space(12.0);
                ui.label(egui::RichText::new(format!("Scanning {}", self.root.display())).size(20.0).strong());
                ui.label(egui::RichText::new(format!("{files} files · {} · {secs:.1} s", human(bytes))).size(15.0).weak());
                ui.add_space(8.0);
                if ui.button("Cancel").clicked() || (self.keys && ui.input(|i| i.key_pressed(egui::Key::Escape))) { cancel = true; }
            });
        });
        ui.ctx().request_repaint_after(Duration::from_millis(50));
        if cancel { self.cancel_scan(); }
    }

    /// Back to the map from before the scan. Opening a new folder already reset the filter: show the old map that way.
    fn give_up_scan(&mut self, msg: &str) {
        let Some(s) = self.scan.take() else { return };
        if s.prev_root != self.root && !self.full.nodes.is_empty() { self.show(self.filter); }
        self.root = s.prev_root;
        self.toast(msg.into());
    }

    fn scan_failed(&mut self, why: &str) {
        let Some(s) = &self.scan else { return };
        let dir = s.target.map_or_else(|| self.root.clone(), |i| self.full.path(i));
        self.report(&format!("Couldn't scan {}: {why}", dir.display()));
        self.give_up_scan("Scan failed");
    }

    /// Keep a failure on screen until it's dismissed, and in the log.
    fn report(&mut self, msg: &str) {
        log(msg);
        self.failures.push(format!("{}  {msg}", &ops::local_time()[11..16]));
    }

    fn cancel_scan(&mut self) {
        if let Some(s) = &mut self.scan { s.progress.cancel.store(true, Relaxed); s.cancelled.get_or_insert_with(Instant::now); }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        while let Ok(t) = self.theme_rx.try_recv() { self.theme = t; self.apply_settings(&ctx); }
        // Settled before anything is drawn: the Esc that closes a menu, dialog or text box this frame does nothing else.
        // egui drops the focus before we see that Esc, so what counts is who had it a frame ago.
        let typing = ctx.egui_wants_keyboard_input();
        let was_typing = std::mem::replace(&mut self.typing, typing);
        self.keys = !typing && !was_typing && !self.asking() && !egui::Popup::is_any_open(&ctx);
        while let Ok(m) = self.notes.1.try_recv() { self.toast(m); }
        self.dupes_window(&ctx);
        self.poll_op(&ctx);
        self.poll_updates(&ctx);
        self.ask_dialog(&ctx);
        self.root_dialog(&ctx);
        self.ask_closing(&ctx);
        self.windows(&ctx);
        if self.keys {
            let (quit, prefs, rescan) = ctx.input_mut(|i| (
                i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Q)),
                i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Comma)),
                i.consume_key(egui::Modifiers::NONE, egui::Key::F5)));
            if quit { ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
            if prefs { self.windows[0] = true; }
            if rescan && !self.busy() { self.start_scan(self.root.clone(), None); }
        }
        // Before the other things Esc does (clear the selection or filter, cancel a scan).
        if self.keys && self.windows.contains(&true) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) { self.windows = [false; 3]; }
        if self.settings != self.applied {
            self.apply_settings(&ctx);
            // What couldn't be saved is still different from `saved`, so it goes along with the next change.
            match crate::settings::save(&self.settings, &self.saved) {
                Ok(()) => self.saved = self.settings.clone(),
                Err(e) => self.toast(format!("Couldn't save preferences: {e}")),
            }
            self.applied = self.settings.clone();
        }
        if self.keys && ctx.input(|i| pressed(&i.events, egui::Key::Z, egui::Modifiers::COMMAND)) {
            match self.undo.last() {
                Some((label, _)) if self.undo_older && !self.busy() => { let msg = format!("The last thing can't be undone. Ctrl+Z again undoes: {label}"); self.undo_older = false; self.toast(msg); }
                _ => self.undo_last(),
            }
        }

        if let Some(s) = &self.scan {
            match s.rx.try_recv() {
                // Cancelled: what came back is half a scan, with unreached folders marked as skipped. Keep the old map.
                Ok(_) if s.cancelled.is_some() => self.give_up_scan("Scan cancelled"),
                Ok(Ok(t)) => { let (st, tg) = (s.started, s.target); self.scan = None; self.finish_scan(t, st, tg); }
                Ok(Err(e)) => self.scan_failed(&e.to_string()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.scan_failed("it stopped unexpectedly"),
                // Stuck inside one call to a share that's gone: stop waiting, the thread ends when it answers.
                Err(_) if s.cancelled.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) =>
                    self.give_up_scan("Stopped waiting: the folder isn't answering. If it's on a network share, it may be down."),
                Err(_) if s.target.is_none() => return self.scanning_screen(ui),
                Err(_) => ctx.request_repaint_after(Duration::from_millis(50)),
            }
        }
        // Take the newest finished layout for the current tree; drop stale ones.
        while let Ok((seq, v, l)) = self.layout_rx.try_recv() {
            if seq == self.layout_seq && v == self.tree_version {
                self.layout_applied = seq;
                let refit = l.world != self.world || self.layout_version != v;
                let part = self.part_on_screen();
                self.world = l.world;
                self.rects = l.rects;
                self.drawn = Some((seq, Arc::new(l.instances)));
                self.layout_version = v;
                if refit {
                    let was = self.focus;
                    self.focus = climb(&self.tree, self.focus, |i| area(self.rects[i]) > 0.0);
                    self.view = self.clamp_view(part_in(if self.focus == was { part } else { WHOLE }, self.rects[self.focus]));
                    self.anim = None;
                }
                // Deeper folders may only now have rectangles: let the current folder catch up with a hand-moved view.
                else if self.anim.is_none() && self.pending_zoom.is_none() && self.rects.len() == self.tree.nodes.len() {
                    self.focus = container(&self.tree, &self.rects, self.view, self.focus);
                }
            }
        }
        if let Some(p) = self.pending_zoom && self.layout_version == self.tree_version && self.layout_applied == self.layout_seq {
            self.pending_zoom = None;
            self.zoom_to(climb(&self.tree, p, |i| area(self.rects[i]) > 0.0)); // an empty folder has no place on the map
        }
        if self.layout_applied != self.layout_seq { ctx.request_repaint_after(Duration::from_millis(16)); }
        let ready = self.layout_version == self.tree_version && self.rects.len() == self.tree.nodes.len() && !self.rects.is_empty();

        if let Some((a, b, t)) = self.anim {
            let k = if self.settings.animate { (t.elapsed().as_secs_f32() / ANIM).min(1.0) } else { 1.0 };
            self.view = ease(a, b, k);
            if k >= 1.0 { self.anim = None } else { ctx.request_repaint() }
        }

        // The root instance from "Rescan as root" runs on its own: only a failed start is reported here.
        if let Some(rx) = &self.relaunch {
            match rx.try_recv() {
                Ok(Ok(true)) => { self.relaunch = None; self.toast("The root window is closed. If you changed something there, F5 shows it here".into()); }
                Ok(Ok(false)) => { self.relaunch = None; self.toast("Root scan cancelled".into()); }
                Ok(Err(e)) => { self.relaunch = None; self.report(&format!("Rescan as root: {e}")); }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.relaunch = None; self.report("Rescan as root: it stopped unexpectedly"); }
                Err(_) => ctx.request_repaint_after(Duration::from_millis(250)),
            }
        }
        if self.confirm_root {
            let ready = armed(&ctx, &mut self.settled, false, Duration::from_millis(500));
            let resp = egui::Modal::new(egui::Id::unique("root-confirm")).show(&ctx, |ui| {
                ui.set_max_width(440.0);
                ui.heading("Rescan as root?");
                ui.add_space(6.0);
                let hidden = match self.hidden { 0 => String::new(), 1 => "1 folder is hidden from you now. ".into(), n => format!("{n} folders are hidden from you now. ") };
                ui.label(format!("{hidden}A root copy of bloatmap sees everything."));
                ui.add_space(6.0);
                ui.colored_label(ink(ui.ctx(), RED), "As root, every action works on every file with no password asked, including system files. One wrong click can break your system.");
                ui.add_space(6.0);
                ui.label(egui::RichText::new("It opens in a second window after your password. Apps it opens (file manager, terminal) still run as you.").weak());
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() { self.confirm_root = false; }
                    if ui.add_enabled(ready, egui::Button::new(egui::RichText::new("Rescan as root").color(ink(ui.ctx(), RED)))).clicked() {
                        self.confirm_root = false;
                        let (tx, rx) = channel();
                        let path = self.root.clone(); // not the map's: after a failed first scan that's empty
                        std::thread::spawn(move || { let _ = tx.send(actions::relaunch_as_root(&path)); });
                        self.relaunch = Some(rx);
                    }
                });
            });
            if resp.should_close() { self.confirm_root = false; }
        }

        // Root mode paints the top bar red, so it's obvious at a glance which window can touch system files. An
        // unlocked backup makes it orange: red means root and nothing else.
        let mut bar = egui::Frame::side_top_panel(ui.style());
        let unlocked = backups::unlocked();
        let (fill, dark, light) = if self.is_root { (Color32::from_rgb(150, 32, 32), Color32::from_rgb(80, 19, 19), Color32::from_rgb(180, 60, 60)) }
            else { (Color32::from_rgb(158, 84, 14), Color32::from_rgb(84, 44, 8), Color32::from_rgb(186, 112, 40)) };
        if self.is_root || unlocked.is_some() { bar = bar.fill(fill); }
        if unlocked.is_some() { ui.ctx().request_repaint_after(Duration::from_secs(1)); } // countdown, and the lock coming back
        let esc = self.keys && ui.input(|i| i.key_pressed(egui::Key::Escape));
        let unselect = esc && !self.selection().is_empty();
        if unselect { self.unselect(); }
        let mut clear_filter = esc && !unselect && !self.filter.is_all();
        egui::Panel::top("crumbs").frame(bar).show(ui, |ui| {
            if self.is_root || unlocked.is_some() { // light on dark, whatever the theme
                let v = ui.visuals_mut();
                (v.override_text_color, v.weak_text_color) = (Some(Color32::WHITE), Some(Color32::from_white_alpha(190)));
                v.widgets.active.fg_stroke.color = Color32::WHITE;
                (v.extreme_bg_color, v.window_fill) = (dark, dark);
                for w in [&mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] { w.weak_bg_fill = light; }
            }
            ui.add_space(4.0);
            egui::MenuBar::new().ui(ui, |ui| { // the bar takes the whole row, so the path and Go to box live inside it
                self.menus(ui);
                ui.separator();
                if self.is_root { ui.label(egui::RichText::new("ROOT").strong().color(Color32::WHITE)); ui.separator(); }
                if unlocked.is_some() { ui.label(egui::RichText::new("BACKUP UNLOCKED").strong().color(Color32::WHITE)); ui.separator(); }
                // While filtered, say so loudly, with a one-click way back.
                let active = (!self.filter.is_all()).then(|| self.filter_label(false));
                if let Some((name, col)) = active {
                    let total = self.full.nodes.first().map_or(0, |n| n.size);
                    egui::Frame::NONE.fill(color(col).gamma_multiply(0.3)).stroke(egui::Stroke::new(1.0, color(col)))
                        .corner_radius(11).inner_margin(egui::Margin::symmetric(9, 2)).show(ui, |ui| ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(format!("Showing only {name}")).strong().color(ui.visuals().strong_text_color()));
                            ui.label(egui::RichText::new(format!("{} of {}", human(self.tree.nodes[0].size), human(total))).weak());
                            if ui.small_button("× Show everything").on_hover_text("Esc").clicked() { clear_filter = true; }
                        }));
                    ui.separator();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.goto_bar(ui); // first, so that a long path can't push it out of a narrow window
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        // Too long: its end shows, which is where you are.
                        egui::ScrollArea::horizontal().stick_to_right(true).scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
                            if ready { // breadcrumbs: click any folder on the way back up
                                let chain = self.tree.chain(self.focus);
                                for (k, &i) in chain.iter().enumerate() {
                                    if k > 0 { ui.label(egui::RichText::new("›").weak()); }
                                    let label = if i == 0 { self.rel_path(0) } else { self.tree.name(i) };
                                    if ui.add(egui::Button::new(label).frame(false)).clicked() { self.zoom_to(i); }
                                }
                                let size = egui::RichText::new(human(self.tree.nodes[self.focus].size));
                                ui.label(size.weak());
                            }
                            if self.scan.is_some() { ui.add(egui::Spinner::new()); ui.label(egui::RichText::new("rescanning…").weak()); }
                        });
                    });
                });
            });
            ui.add_space(2.0);
        });
        if clear_filter { self.focus = 0; self.show(Filter::default()); }

        self.status_strip(ui);
        self.updates_strip(ui);
        if !self.failures.is_empty() { egui::Panel::bottom("failures").show(ui, |ui| {
            ui.add_space(4.0);
            egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                let mut dismiss = None;
                for (k, msg) in self.failures.iter().enumerate() {
                    ui.horizontal_top(|ui| {
                        if ui.button("Dismiss").clicked() { dismiss = Some(k); }
                        ui.add(egui::Label::new(egui::RichText::new(msg).color(ink(ui.ctx(), RED))).wrap());
                    });
                }
                if let Some(k) = dismiss { self.failures.remove(k); }
            });
            ui.add_space(4.0);
        }); }
        if self.settings.show_details { egui::Panel::right("side").default_size(280.0).show(ui, |ui| egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(6.0);
            let sel = self.selection();
            if !sel.is_empty() && !self.settings.show_folders { // else it's under the folder list
                egui::Frame::group(ui.style()).show(ui, |ui| self.selection_actions(ui, &sel));
                ui.add_space(6.0);
            }
            let files = self.file_count; // counted once per view change, never per frame
            ui.label(egui::RichText::new(format!("{} · {files} file{} · scanned in {:.2} s", human(self.tree.nodes.first().map_or(0, |n| n.size)), if files == 1 { "" } else { "s" }, self.scan_secs)).weak());
            let [snap, other, unread, part] = self.skipped;
            if part > 0 { ui.colored_label(ink(ui.ctx(), YELLOW), egui::RichText::new(format!("{part} folder{} couldn't be read completely: more may be in there", if part == 1 { "" } else { "s" })).size(11.5)); }
            if snap + other + unread > 0 {
                ui.label(egui::RichText::new(format!("Not scanned: {snap} snapshots · {other} other filesystems · {unread} without access")).weak().size(11.5));
            }
            ui.label(egui::RichText::new(&self.fs_line).weak().size(11.5));
            if self.fs_network {
                ui.colored_label(ink(ui.ctx(), YELLOW), egui::RichText::new("Network drive: scans and changes go over the network, so they can be slow. Sizes are what the server reports.").size(11.5));
                if self.only_copies() { ui.label(egui::RichText::new("Others may be using it, so bloatmap only copies here. You can allow more in Preferences.").weak().size(11.5)); }
            }
            if !self.tree.nodes.is_empty() && let Some(f) = self.backup(&self.tree.path(self.focus)) && f.tier != Tier::Hint {
                self.backup_banner(ui, &f);
            }
            ui.label(egui::RichText::new(match self.settings.theme {
                ThemeMode::System => format!("Theme: {} · {}", if self.theme.source.is_empty() { "default" } else { self.theme.source }, if self.theme.dark { "dark" } else { "light" }),
                ThemeMode::Dark => "Theme: dark (Preferences)".into(),
                ThemeMode::Light => "Theme: light (Preferences)".into(),
            }).weak().size(11.5))
                .on_hover_text("Follows your desktop: the settings portal for dark/light, then KDE, GTK (Adwaita, matugen…) or Kvantum colors. Updates live.");
            if self.is_root {
                ui.colored_label(ink(ui.ctx(), RED), egui::RichText::new("⚠ Running as root: every action works on every file").strong());
            } else if ui.add_enabled(self.relaunch.is_none(), egui::Button::new("Rescan as root…")).clicked() {
                self.confirm_root = true;
                self.settled = Instant::now();
            }
            let searching = self.dupes.as_ref().is_some_and(Dupes::busy);
            if ui.add_enabled(!searching && !self.tree.nodes.is_empty(), egui::Button::new("Find duplicates"))
                .on_hover_text("Look for identical files (1 MB or more) in what's on screen now").clicked() {
                self.find_dupes();
            }
            ui.separator();
            // Collections: click one to show only it; click again (or "Everything") to go back.
            ui.label(egui::RichText::new("SHOW  ·  click several to combine").weak().size(11.0));
            let full_size = self.full.nodes.first().map_or(1, |n| n.size).max(1);
            let mut pick = None;
            // None = the "Everything" row (clears all filters); Some(k) toggles collection k.
            let rows: Vec<(Option<usize>, String, u32, String, u64)> = std::iter::once((None, "Everything".to_string(), 0x8892A6, String::new(), full_size))
                .chain(self.collections.iter().enumerate().filter(|(_, c)| c.size > 0)
                    .map(|(k, c)| (Some(k), c.name.to_string(), c.color, format!("{} items", c.roots.len()), c.size)))
                .collect();
            for (k, name, col, extra, size) in rows {
                let selected = match k { None => self.filter.is_all(), Some(k) => self.filter.colls & 1 << k != 0 };
                let resp = row_frame(selected && k.is_some(), col).show(ui, |ui| ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    ui.painter().rect_filled(r, 3.0, color(col));
                    let mut label = ui.add(egui::Button::selectable(selected, egui::RichText::new(&name).strong()).frame_when_inactive(false));
                    if !extra.is_empty() { label = label.on_hover_text(extra); } // item count on hover keeps rows from colliding
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(format!("{} · {:.1}%", human(size), 100.0 * size as f64 / full_size as f64)).weak());
                    });
                    label
                }).inner).inner;
                if resp.clicked() {
                    pick = Some(match k { None => Filter::default(), Some(k) => Filter { colls: self.filter.colls ^ 1 << k, ..self.filter } });
                }
            }
            ui.separator();
            // File types inside the selected collections (or the whole scan); click to show only those files.
            let header = if self.filter.colls == 0 { "FILE TYPES".to_string() } else {
                let c: Vec<&str> = (0..self.collections.len()).filter(|&k| self.filter.colls & 1 << k != 0).map(|k| self.collections[k].name).collect();
                format!("FILE TYPES IN {}", c.join(" + ").to_uppercase())
            };
            ui.label(egui::RichText::new(header).weak().size(11.0));
            let total: u64 = self.view_kinds.iter().sum::<u64>().max(1);
            let mut order: Vec<usize> = (0..KINDS.len()).filter(|&k| self.view_kinds[k] > 0 || self.filter.kinds & 1 << k != 0).collect();
            order.sort_by_key(|&k| std::cmp::Reverse(self.view_kinds[k]));
            for k in order {
                let frac = self.view_kinds[k] as f32 / total as f32;
                let selected = self.filter.kinds & 1 << k != 0;
                let clicked = row_frame(selected, KINDS[k].1).show(ui, |ui| ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    ui.painter().rect_filled(r, 3.0, color(KINDS[k].1));
                    let b = ui.add(egui::Button::selectable(selected, KINDS[k].0).frame_when_inactive(false));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(format!("{} · {:.1}%", human(self.view_kinds[k]), frac * 100.0)).weak());
                    });
                    b.clicked()
                }).inner).inner;
                if clicked { pick = Some(Filter { kinds: self.filter.kinds ^ 1 << k, ..self.filter }); }
                let (r, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 3.0), egui::Sense::hover());
                ui.painter().rect_filled(r, 1.5, ui.visuals().widgets.inactive.weak_bg_fill);
                ui.painter().rect_filled(Rect::from_min_size(r.min, egui::vec2(r.width() * frac, 3.0)), 1.5, color(KINDS[k].1));
            }
            ui.separator();
            // Old files of the types above, in the collections above; one at a time, click again to turn off.
            ui.label(egui::RichText::new("NOT CHANGED IN").weak().size(11.0));
            let f = self.filter;
            let total: u64 = (0..KINDS.len()).filter(|&k| f.kinds == 0 || f.kinds & 1 << k != 0).map(|k| self.view_kinds[k]).sum::<u64>().max(1);
            for (k, (name, _)) in AGES.iter().enumerate() {
                let on = self.filter.age as usize == k + 1;
                let frac = self.view_ages[k] as f32 / total as f32;
                let clicked = row_frame(on, 0x8892A6).show(ui, |ui| ui.horizontal(|ui| {
                    let b = ui.add(egui::Button::selectable(on, *name).frame_when_inactive(false));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(format!("{} · {:.1}%", human(self.view_ages[k]), frac * 100.0)).weak());
                    });
                    b.clicked()
                }).inner).inner;
                if clicked { pick = Some(Filter { age: if on { 0 } else { k as u8 + 1 }, ..self.filter }); }
            }
            if let Some(k) = pick { self.focus = 0; self.show(k); }
        })); }

        (self.panel_hover, self.panel_menu_open, self.row_focus) = (None, false, None);
        if self.settings.show_folders { egui::Panel::left("folders").default_size(300.0).min_size(220.0).resizable(true).show(ui, |ui| {
            ui.add_space(6.0);
            ui.label(egui::RichText::new("FOLDERS").weak().size(11.0));
            self.folders_panel(ui);
        }); }

        // The margin leaves the panels' edges to the panels: right up against them, the map would take the drags that resize them.
        let frame = egui::Frame::NONE.fill(ui.visuals().extreme_bg_color).inner_margin(egui::Margin::symmetric(4, 0));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            // Re-check: a click in the side or top panel this frame may have swapped the tree under the layout.
            let ready = ready && self.layout_version == self.tree_version && self.rects.len() == self.tree.nodes.len();
            let (rect, resp) = ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());

            // Re-layout (off-thread) when the panel's shape settles, so blocks are never stretched.
            self.screen = [rect.width().max(1.0), rect.height().max(1.0)];
            let aspect = self.screen[0] / self.screen[1];
            let want = [1000.0 * aspect, 1000.0];
            if (aspect - self.world[0] / self.world[1]).abs() > 0.005 && !self.tree.nodes.is_empty() && self.layout_applied == self.layout_seq {
                match self.resize_since {
                    Some((a, t)) if (a - aspect).abs() < 1e-3 => {
                        if t.elapsed() > Duration::from_millis(100) { self.request_layout(want, [0.0, 0.0, want[0], want[1]]); self.resize_since = None; }
                        else { ctx.request_repaint_after(Duration::from_millis(20)); }
                    }
                    _ => { self.resize_since = Some((aspect, Instant::now())); ctx.request_repaint_after(Duration::from_millis(20)); }
                }
            }

            let v = self.view;
            let to_world = |v: [f32; 4], p: Pos2| [v[0] + (p.x - rect.min.x) / rect.width() * v[2], v[1] + (p.y - rect.min.y) / rect.height() * v[3]];
            // A window too narrow for a map has nothing to zoom, and dividing by its size would lose the view for good.
            if let Some(p) = resp.hover_pos() && rect.is_positive() {
                let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
                let f = zoom_step(v, self.world, (-scroll * 0.003).exp() / pinch);
                if (f - 1.0).abs() > 1e-4 {
                    self.anim = None;
                    let w = to_world(v, p);
                    let (nw, nh) = (v[2] * f, v[3] * f);
                    let (fx, fy) = ((p.x - rect.min.x) / rect.width(), (p.y - rect.min.y) / rect.height());
                    self.view = self.clamp_view([w[0] - fx * nw, w[1] - fy * nh, nw, nh]);
                }
            }
            if resp.dragged_by(egui::PointerButton::Primary) && rect.is_positive() {
                self.anim = None;
                let d = resp.drag_delta();
                self.view[0] -= d.x / rect.width() * self.view[2];
                self.view[1] -= d.y / rect.height() * self.view[3];
                self.view = self.clamp_view(self.view);
            }
            if self.view != v {
                self.last_view_change = Instant::now();
                // Scrolled or dragged by hand: the current folder is whatever now holds the whole view,
                // so the path, Backspace and double-click match what's on screen.
                if ready { self.focus = container(&self.tree, &self.rects, self.view, self.focus); }
            }
            // Zoomed or panned away from what the current layout was detailed for: refine once the view settles.
            let lv = self.layout_view;
            let v = self.view;
            if ready && self.layout_applied == self.layout_seq && self.anim.is_none() && needs_layout(lv, v) {
                if self.last_view_change.elapsed() > Duration::from_millis(60) { self.request_layout(self.world, v); }
                else { ctx.request_repaint_after(Duration::from_millis(30)); }
            }
            let to_screen = |r: [f32; 4]| Rect::from_min_size(
                egui::pos2(rect.min.x + (r[0] - v[0]) / v[2] * rect.width(), rect.min.y + (r[1] - v[1]) / v[3] * rect.height()),
                egui::vec2(r[2] / v[2] * rect.width(), r[3] / v[3] * rect.height()));

            let menu_open = resp.context_menu_opened();
            let hovered = if ready && !resp.dragged() { resp.hover_pos().map(|p| layout::hit(&self.tree, &self.rects, to_world(v, p))) } else { None };
            // While the menu is open, keep highlighting what it acts on.
            let menu_target = self.menu_target.filter(|&(_, v)| v == self.tree_version).map(|(i, _)| i);
            let shown = if menu_open { menu_target } else if self.panel_menu_open { self.panel_menu.map(|m| m.0) } else { hovered.or(self.panel_hover.map(|h| h.0)) }.filter(|_| ready);
            let hover_dir = shown.map(|l| if l == 0 { 0 } else { self.tree.nodes[l].parent as usize });
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(rect, Draw {
                view: v, hover: hover_dir.filter(|_| ready).map_or([0.0; 4], |d| self.rects[d]), layout: self.drawn.clone() }));
            if !ready { return; }

            let painter = ui.painter_at(rect);
            let t = self.tree.clone();
            if t.nodes[0].size == 0 {
                painter.text(rect.center(), egui::Align2::CENTER_CENTER, if self.filter.is_all() { "This folder takes no space" } else { "Nothing matches this filter" },
                    egui::FontId::proportional(16.0), ui.visuals().weak_text_color());
            }
            // Folder labels on folders big enough to read; only walk what's on screen.
            // Breadth-first so bigger (outer) folders claim label space first; a label that would
            // overlap one already drawn is skipped, and long names are cut with "…" to fit the block.
            let mut queue = if self.settings.labels { std::collections::VecDeque::from([0usize]) } else { Default::default() };
            let mut taken: Vec<Rect> = vec![];
            while let Some(i) = queue.pop_front() {
                let r = to_screen(self.rects[i]);
                let n = &t.nodes[i];
                if n.count == 0 || n.flags & SKIPPED != 0 || !r.intersects(rect) || r.width() < 70.0 || r.height() < 30.0 || taken.len() > 400 { continue; }
                if i != 0 {
                    // Nested folders that share a corner stack their labels downward (indented one step per
                    // level), so the innermost folder you're looking at is still named, not just its ancestor.
                    let mut pos = r.min.max(rect.min) + egui::vec2(7.0, 5.0);
                    let size = if r.width() > 260.0 { 13.0 } else { 11.5 };
                    let label = |pos: Pos2| {
                        let mut job = egui::text::LayoutJob::default();
                        job.append(&t.name(i), 0.0, egui::TextFormat::simple(egui::FontId::proportional(size), Color32::from_white_alpha(235)));
                        job.append(&format!("  {}", human(n.size)), 0.0, egui::TextFormat::simple(egui::FontId::proportional(size), Color32::from_white_alpha(150)));
                        job.wrap = egui::text::TextWrapping { max_width: (r.max.x.min(rect.max.x) - pos.x - 6.0).max(0.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                        painter.layout_job(job)
                    };
                    for _ in 0..8 {
                        let galley = label(pos);
                        let lr = Rect::from_min_size(pos, galley.size()).expand(2.0);
                        if lr.max.y > r.max.y.min(rect.max.y) - 2.0 || galley.size().x < 24.0 { break; }
                        match taken.iter().filter(|o| o.intersects(lr)).map(|o| o.max.y).reduce(f32::max) {
                            Some(below) => pos = egui::pos2(pos.x + 8.0, below + 3.0), // +3 clears the 2 px padding on both rects
                            None => {
                                taken.push(lr);
                                painter.galley_with_override_text_color(pos + egui::vec2(0.0, 1.0), galley.clone(), Color32::from_black_alpha(220));
                                painter.galley(pos, galley, Color32::WHITE);
                                break;
                            }
                        }
                    }
                }
                // Biggest first: after the first one too small for a label, all are. A folder can hold a million.
                queue.extend(t.children(i).take_while(|&c| to_screen(self.rects[c]).area() >= 70.0 * 30.0));
            }

            for i in self.selection() {
                let r = to_screen(self.rects[i]);
                if r.area() > 0.0 && r.intersects(rect) {
                    painter.rect_filled(r, 1.0, Color32::from_rgba_unmultiplied(242, 193, 78, 50));
                    painter.rect_stroke(r, 1.0, egui::Stroke::new(2.0, YELLOW), egui::StrokeKind::Inside);
                }
            }
            if let (Some(leaf), Some(dir)) = (shown, hover_dir) {
                for (i, round, stroke) in [(dir, 2.0, egui::Stroke::new(1.5, Color32::from_white_alpha(140))), (leaf, 1.0, egui::Stroke::new(2.0, Color32::WHITE))] {
                    let r = to_screen(self.rects[i]);
                    if r.area() > 0.0 { painter.rect_stroke(r, round, stroke, egui::StrokeKind::Inside); } // a row can be too small to be on the map
                }
            }
            if let (Some(leaf), Some(dir), Some(p), false) = (hovered, hover_dir, resp.hover_pos(), menu_open) {
                self.hover_card(ui.ctx(), leaf, dir, p + egui::vec2(16.0, 16.0));
                if resp.double_clicked() && !ui.input(|i| i.modifiers.command) { // that's picking two, fast
                    // Zoom one level below the current focus, toward the pointer.
                    let chain = t.chain(leaf);
                    if let Some(&c) = chain.iter().skip_while(|&&c| c != self.focus).nth(1)
                        && t.nodes[c].count > 0 { self.zoom_to(c); }
                }
            }

            // From the click position: `hovered` is cleared while the press might still become a drag.
            if resp.clicked() && ui.input(|i| i.modifiers.command) && let Some(p) = resp.interact_pointer_pos() {
                let h = layout::hit(&self.tree, &self.rects, to_world(v, p));
                if !t.chain(self.focus).contains(&h) { self.toggle_select(h, None); self.sel_anchor = Some(h); } // that would pick everything on screen
            }
            if !menu_open && !self.panel_menu_open && !self.frees.is_empty() { for f in self.frees.drain(..) { f.job.cancel.store(true, Relaxed); } }
            if resp.secondary_clicked() { self.menu_target = hovered.map(|h| (h, self.tree_version)); }
            if let Some(target) = self.menu_target.filter(|&(_, v)| v == self.tree_version).map(|(i, _)| i) {
                resp.context_menu(|ui| {
                    self.item_menu(ui, target, true);
                });
            }

            let (keys, asking) = (self.keys, self.asking());
            let (back, home) = ui.input(|i| ((keys && i.key_pressed(egui::Key::Backspace)) || (!asking && i.pointer.button_pressed(egui::PointerButton::Extra1)), keys && i.key_pressed(egui::Key::Home)));
            if back && self.focus != 0 { self.zoom_to(t.nodes[self.focus].parent as usize); }
            // A right-click menu open: its shortcuts are for the item it's about, wherever the pointer went since.
            let menu = if menu_open { menu_target } else { self.panel_menu.filter(|_| self.panel_menu_open).map(|m| m.0) };
            let pos = ui.input(|i| i.pointer.latest_pos()).unwrap_or_default();
            if let Some(m) = menu { if !asking && self.item_keys(ui, m, pos, Aim::Menu) { egui::Popup::close_all(&ctx); } }
            else if keys && let Some(h) = hovered { self.item_keys(ui, h, pos, Aim::Map); }
            else if keys && let Some((i, _)) = self.panel_hover { self.item_keys(ui, i, pos, Aim::Row); }
            // A row Tab went to, unless the pointer is on something else.
            else if !asking && !egui::Popup::is_any_open(&ctx) && hovered.is_none()
                && let Some(i) = self.row_focus.filter(|&i| self.panel_hover.is_none_or(|h| h.0 == i)) { self.item_keys(ui, i, pos, Aim::Menu); }
            if home { self.zoom_to(0); }
        });
    }
}

#[test]
fn within_gives_up_on_a_stuck_check() {
    assert_eq!(within(|| 7), Some(7));
    let t = Instant::now();
    assert_eq!(within(|| std::thread::sleep(Duration::from_secs(3))), None);
    assert!(t.elapsed() < Duration::from_secs(1), "waited for the stuck check");
}

#[test]
fn unfinished_copies_are_recognized() {
    for p in ["/mnt/.bloatmap-part-12-0", "/mnt/.bloatmap-part-12-0/sub/f"] { assert!(unfinished(Path::new(p)), "{p}"); }
    for p in ["/mnt/bloatmap-part-12-0", "/mnt/x.bloatmap-part-1", "/mnt/.bloatmap"] { assert!(!unfinished(Path::new(p)), "{p}"); }
}

#[test]
fn running_messages_say_what_is_happening() {
    assert_eq!(running("Copied 2 items to ~/x"), "Copying 2 items to ~/x…");
    assert_eq!(running("Undone: Moved “a” to the trash"), "Undoing: Moved “a” to the trash…");
}

#[test]
fn batch_stops_at_the_first_failure_and_asks_once_for_the_rest() {
    // Pretend operations only: nothing on disk is touched. "x*" fails, "r*" needs root.
    let each = |p: &Path| {
        let n = disp(p);
        if n.starts_with('x') { return Err(ops::Fail { msg: "refused".into(), partial: false, denied: false }); }
        if n.starts_with('r') { return Err(ops::Fail { msg: "permission".into(), partial: false, denied: true }); }
        Ok((ops::Change { removed: vec![p.to_path_buf()], added: vec![] }, Some(ops::Undo::back(p.into(), p.into()))))
    };
    let fine = |_: &Path| Ok(());
    let p = |v: &[&str]| v.iter().map(|s| PathBuf::from(format!("/t/{s}"))).collect::<Vec<_>>();
    let asked = std::cell::Cell::new(0);
    let yes = |ops: &[ops::AsRoot]| { asked.set(asked.get() + 1); assert_eq!(ops.len(), 2, "both root items in one prompt"); (2, None) };
    let no = |_: &[ops::AsRoot]| (0, Some(ops::Fail { msg: actions::DISMISSED.into(), partial: false, denied: false }));
    let root = || Some(Box::new(ops::AsRoot::Delete) as Box<dyn Fn(PathBuf) -> ops::AsRoot + Send>);

    let (c, u, warn) = batch(&p(&["a", "r1", "b", "r2"]), false, fine, each, root(), yes).unwrap();
    assert_eq!((c.removed.len(), asked.get(), warn.is_none()), (4, 1, true));
    assert!(matches!(u, Some(ops::Undo::Batch(ref v)) if v.len() == 2), "undo covers what you did yourself");

    let (c, _, warn) = batch(&p(&["a", "x", "b", "r1"]), false, fine, each, root(), |_: &[ops::AsRoot]| -> (usize, Option<ops::Fail>) { panic!("no password after a failure") }).unwrap();
    let warn = warn.unwrap();
    assert_eq!(c.removed, p(&["a"]), "stops at x: b and r1 untouched");
    assert!(warn.msg.contains("“x”") && warn.msg.contains("1 of 4"), "{}", warn.msg);

    // What may not be changed at all is found before the first item is touched.
    let check = |p: &Path| if disp(p) == "x" { Err(ops::Fail { msg: "a backup".into(), partial: false, denied: false }) } else { Ok(()) };
    let e = batch(&p(&["a", "x"]), false, check, |_: &Path| panic!("changed something first"), root(), yes).err().unwrap();
    assert!(e.msg.contains("“x”") && e.msg.contains("a backup") && !e.partial, "{}", e.msg);

    // What only root can look into goes first: if root finds a backup there, your own items are still untouched.
    let closed = |p: &Path| if disp(p).starts_with('r') { Err(ops::Fail { msg: "permission".into(), partial: false, denied: true }) } else { Ok(()) };
    let backup = |ops: &[ops::AsRoot]| { assert_eq!(ops.len(), 1); (0, Some(ops::Fail { msg: "a backup".into(), partial: false, denied: false })) };
    let e = batch(&p(&["a", "r1", "b"]), false, closed, |_: &Path| panic!("changed something first"), root(), backup).err().unwrap();
    assert!(e.msg == "a backup" && !e.partial, "{}", e.msg);
    let (c, u, warn) = batch(&p(&["a", "r1", "b", "r2"]), false, closed, each, root(), yes).unwrap();
    assert_eq!((c.removed, warn.is_none()), (p(&["r1", "r2", "a", "b"]), true));
    assert!(matches!(u, Some(ops::Undo::Batch(ref v)) if v.len() == 2));

    assert!(batch(&p(&["x", "a"]), false, fine, each, root(), yes).is_err(), "nothing done: a plain error");
    let (c, _, warn) = batch(&p(&["a", "r1", "r2"]), false, fine, each, root(), no).unwrap();
    assert_eq!((c.removed.len(), warn.unwrap().msg.contains("not authenticated")), (1, true), "cancelled password keeps what you did");
    let (_, u, _) = batch(&p(&["a"]), false, fine, each, None, yes).unwrap();
    assert!(matches!(u, Some(ops::Undo::MoveBack { .. })), "one item: a plain undo, not a batch of one");
    assert!(batch(&p(&["r1"]), true, fine, each, root(), yes).is_err(), "already root: no second password");
    // A delete your permissions stopped halfway, then no password: what's gone is gone, so the map must be refreshed.
    let half = |_: &Path| Err(ops::Fail { msg: "permission".into(), partial: true, denied: true });
    let (_, _, warn) = batch(&p(&["r1"]), false, fine, half, root(), no).unwrap();
    assert!(warn.unwrap().partial);
    // The same when it's another item that stops it.
    let half = |p: &Path| if disp(p) == "h" { Err(ops::Fail { msg: "permission".into(), partial: true, denied: true }) } else { each(p) };
    let (_, _, warn) = batch(&p(&["h", "x"]), false, fine, half, root(), no).unwrap();
    let warn = warn.unwrap();
    assert!(warn.partial && warn.msg.contains("“x”") && warn.msg.contains("Part of “h” may already be done"), "{}", warn.msg);
    // Root did one of two: that one is off the map and counted, and what root said is passed on.
    let one = |_: &[ops::AsRoot]| (1, Some(ops::Fail { msg: "“r2”: busy".into(), partial: true, denied: false }));
    let (c, _, warn) = batch(&p(&["a", "r1", "r2"]), false, fine, each, root(), one).unwrap();
    assert_eq!((c.removed, warn.unwrap().msg), (p(&["a", "r1"]), "“r2”: busy (2 of 3 done)".into()));
}

#[test]
fn home_shows_as_tilde() {
    let h = crate::home().unwrap();
    assert_eq!((tilde(h), tilde(&h.join("a/b")), tilde(Path::new("/elsewhere/x"))), ("~".into(), "~/a/b".into(), "/elsewhere/x".into()));
    assert_eq!(untilde(&tilde(&h.join("a b"))), h.join("a b"));
}

#[test]
fn goto_suggests_matching_subfolders() {
    let t = std::env::temp_dir().join(format!("bloatmap-goto-{}", std::process::id()));
    for d in ["Downloads", "Documents", "docs-old", ".hidden", "Music"] { std::fs::create_dir_all(t.join(d)).unwrap(); }
    std::fs::write(t.join("Doc-file"), "").unwrap();
    let base = format!("{}/", t.display());
    assert_eq!(suggest(&format!("{base}do")), [format!("{base}Documents/"), format!("{base}Downloads/"), format!("{base}docs-old/")]);
    assert_eq!(suggest(&format!("{base}.h")), [format!("{base}.hidden/")], "hidden folders only when asked for");
    assert!(suggest(&format!("{base}zz")).is_empty());
    assert_eq!(complete(&format!("{base}Mu")), Some(format!("{base}Music/")), "one match: the whole folder");
    assert_eq!(complete(&format!("{base}Do")), None, "Documents, Downloads and docs-old share nothing more");
    assert_eq!(complete(&format!("{base}Dow")), Some(format!("{base}Downloads/")));
    assert_eq!(complete(&format!("{base}zz")), None);
    assert_eq!(untilde("backup"), std::env::current_dir().unwrap().join("backup"));
    assert_eq!(untilde("~/Downloads"), crate::home().unwrap().join("Downloads"));
    assert_eq!(tilde(&crate::home().unwrap().join("a b")), "~/a b");
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn age_filter() {
    let today = 20_000;
    let file = |kind, days| Node { parent: 0, first: 0, count: 0, size: 10, name: 0, name_len: 0, kind, flags: 0, days };
    let year = Filter { age: 2, ..Filter::default() };
    assert!(year.keeps(&file(0, today - 365), today) && !year.keeps(&file(0, today - 364), today), "a year to the day counts");
    let old_video = Filter { kinds: 1, ..year };
    assert!(old_video.keeps(&file(0, 0), today) && !old_video.keeps(&file(1, 0), today), "types still apply");
    assert!(Filter::default().keeps(&file(3, today), today));
    assert!(!year.is_all());
    assert_eq!((ago(today, today), ago(today - 45, today), ago(today - 400, today), ago(today - 800, today)),
        ("today".into(), "45 days ago".into(), "13 months ago".into(), "2 years ago".into()));
    // Root folder with three files: changed today, 400 days ago, 2000 days ago.
    let mut t = Tree { nodes: vec![Node { first: 1, count: 3, flags: DIR, ..file(KIND_DIR, 0) }], ..Tree::default() };
    t.nodes.extend([file(0, today), file(0, today - 400), file(1, today - 2000)]);
    assert_eq!(age_totals(&t, Filter::default(), today), [20, 20, 10, 10]);
    assert_eq!(age_totals(&t, Filter { kinds: 1, age: 4, ..Filter::default() }, today), [10, 10, 0, 0], "of the chosen types, at every age");
    // A filtered folder shows only some of its files, so it can't be moved or deleted from there; files can.
    t.nodes[1].flags = DIR;
    let year_video = Filter { kinds: 1, ..year };
    for (f, folder) in [(Filter::default(), true), (Filter { colls: 1, ..Filter::default() }, true), (year, false), (year_video, false), (Filter { kinds: 1, ..Filter::default() }, false)] {
        assert_eq!((editable(&t, f, 0), editable(&t, f, 1), editable(&t, f, 2)), (false, folder, true), "{f:?}");
    }
}

#[test]
fn what_root_deletes_from_your_trash_leaves_no_note() {
    let t = crate::test_dir("root-notes");
    let _ = std::fs::remove_dir_all(&t);
    let (item, info) = (t.join(".Trash-1000/files/x"), t.join(".Trash-1000/info/x.trashinfo"));
    for f in [&item, &info] { std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, "1").unwrap(); }
    let denied = |_: &Path| Err(ops::Fail { msg: "no".into(), partial: false, denied: true });
    let go = |ok: usize| batch(std::slice::from_ref(&item), false, |_| Ok(()), denied, Some(Box::new(ops::AsRoot::Delete)), |_| (ok, (ok == 0).then(|| ops::Fail { msg: "no".into(), partial: false, denied: false })));
    assert!(go(0).is_err() && info.exists(), "still there, so is its note");
    assert!(go(1).is_ok() && !info.exists());
    std::fs::remove_dir_all(&t).unwrap();
}
