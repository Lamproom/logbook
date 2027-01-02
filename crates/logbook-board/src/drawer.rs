//! The drawer: what is recording now (with its clock, level meter, Stop
//! and Mark), who else has the mic, the transcript being made, and the
//! recordings and transcripts on disk, and what voxtype kept of your
//! dictation. Four tabs: Now, Recordings, Transcripts, Dictations.

use crate::meter::Meter;
use bar_anchor::drawer::{self as shell, Close, Opening, Options, Presence, ToggleAction};
use bar_anchor::keys::{self, Nav, NavKeys, Press};
use bar_anchor::kit;
use bar_anchor::widgets::{clear, label, wrapped, Header, Notice, Status, Tabs, Tone};
use bar_anchor::Anchor;
use gtk::prelude::*;
use gtk::{gdk, glib};
use logbook_core::config::Config;
use logbook_core::library::{Mark, MarkKind};
use logbook_core::model::{
    BriefState, Dictated, Dictation, Job, JobState, Kind, Lamp, Recording, Snapshot, Transcript,
};
use logbook_core::protocol::{Event, Request, What};
use logbook_core::time::{clock, length, when};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    /// The link to the daemon is up (again).
    Connected,
    Event(Event),
    /// The daemon went away.
    Disconnected,
    /// Something the user asked for did not work.
    Problem(String),
    /// A short confirmation flashed in the notice strip.
    Notice(String),
    /// The program was replaced and its daemon went away.
    Quit,
    /// The config changed.
    Reload,
    /// Background level sample for the active meeting chunk.
    MeterLevel {
        path: String,
        level: f64,
    },
}

const MIC: &str = "\u{f036c}";
const PEOPLE: &str = "\u{f0849}";
const SCREEN: &str = "\u{f0379}";
const COPY: &str = "\u{f018f}";
const FOLDER: &str = "\u{f0770}";
const STOP: &str = "\u{f04db}";
const FLAG: &str = "\u{f023b}";
const PLAY: &str = "\u{f040a}";
const DOC: &str = "\u{f0219}";
const RETRY: &str = "\u{f0450}";
const CLOSE: &str = "\u{f0156}";
const KEYBOARD: &str = "\u{f030c}";
const PAUSE: &str = "\u{f03e4}";
const RESUME: &str = "\u{f040a}";
const SEARCH: &str = "\u{f0349}";
const NOTE: &str = "\u{f03eb}";
const PLUS: &str = "\u{f0415}";
const SEND: &str = "\u{f048a}";
const CAMERA: &str = "\u{f05a0}";

/// Logbook's own widgets, over bar-anchor's look.
const APP_CSS: &str = include_str!("style.css");

const TABS: [&str; 4] = ["Now", "Recordings", "Transcripts", "Dictations"];

fn button(glyph: &str, text: &str, classes: &[&str]) -> gtk::Button {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    if !glyph.is_empty() {
        row.append(&label(glyph, &["glyph"]));
    }
    row.append(&label(text, &[]));
    let b = gtk::Button::new();
    b.set_child(Some(&row));
    b.set_focus_on_click(false);
    b.set_valign(gtk::Align::Center);
    for c in classes {
        b.add_css_class(c);
    }
    b
}

/// A card's heading, with a word on its right. The one that may run long
/// gives way, so the panel keeps its width: the left one, or a right one
/// with a lot to say (what a transcript waits behind).
fn lab_row(left: &str, right: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let l = label(&left.to_uppercase(), &["t-label"]);
    let r = label(&right.to_uppercase(), &["t-label"]);
    let long = right.chars().count() > 24;
    let gives = if long { &r } else { &l };
    gives.set_hexpand(true);
    gives.set_ellipsize(gtk::pango::EllipsizeMode::End);
    row.append(&l);
    if !right.is_empty() {
        if long {
            r.set_xalign(1.0);
            r.set_tooltip_text(Some(right));
        }
        row.append(&r);
    }
    row
}

/// A card, outlined in its color when it has something to say.
fn card(tone: Option<Status>) -> gtk::Box {
    kit::card(
        tone,
        if tone.is_some() {
            kit::Emphasis::Outline
        } else {
            kit::Emphasis::Quiet
        },
    )
}

/// The `logbook` binary: next to the drawer, else on PATH.
fn logbook_bin() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("logbook")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("logbook"))
}

/// Starts a program and reaps it. The error is worth showing: what the user
/// pressed did nothing.
fn run(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Result<(), String> {
    let name = program.as_ref().to_string_lossy().into_owned();
    let mut c = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {name}: {e}"))?;
    std::thread::spawn(move || {
        let _ = c.wait();
    });
    Ok(())
}

/// Puts a file's text on the clipboard via the daemon, falling back to
/// `wl-copy` only when the daemon cannot handle it.
fn copy_file(path: &str) -> Result<(), String> {
    use std::io::Write;
    let text = std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    if text.len() <= logbook_core::protocol::MAX_COPY_BYTES {
        if let Ok(s) = std::str::from_utf8(&text) {
            if let Ok(r) = logbook_core::protocol::request(&Request::CopyText {
                text: s.to_string(),
            }) {
                if r.ok {
                    return Ok(());
                }
            }
        }
    }
    let mut c = std::process::Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run wl-copy: {e}"))?;
    if let Some(mut i) = c.stdin.take() {
        let _ = i.write_all(&text);
    }
    match c.wait() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("nothing was copied: wl-copy exited with {s}")),
        Err(e) => Err(format!("wl-copy: {e}")),
    }
}

/// What the Now card is built from. A part missing here is a card that
/// keeps saying what was true before.
fn live_sig(s: &Snapshot) -> String {
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{}",
        s.meeting.as_ref().map(|m| {
            (
                &m.dir,
                m.chunk,
                &m.marks,
                &m.title,
                &m.calendar_summary,
                &m.source,
                m.stopping,
            )
        }),
        s.screen.as_ref().map(|x| (&x.path, x.phase, &x.marks)),
        s.saving.iter().map(|x| &x.path).collect::<Vec<_>>(),
        s.dictation,
        s.stt_backend,
        s.dnd_held,
        s.others().next().is_some(),
        s.mic_known,
        s.mic_unwatched
    )
}

/// Runs a `logbook` subcommand and captures stderr on failure.
fn run_logbook_wait(args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new(logbook_bin())
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run logbook: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.trim();
        Err(if msg.is_empty() {
            format!("logbook {} exited with {}", args.join(" "), out.status)
        } else {
            msg.to_string()
        })
    }
}

fn marks_well(marks: &[Mark]) -> gtk::Box {
    let well = gtk::Box::new(gtk::Orientation::Vertical, 3);
    well.add_css_class("marks-well");
    let skip = marks.len().saturating_sub(4);
    for m in marks.iter().skip(skip) {
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        line.append(&label(&clock(m.at), &["mark-ts"]));
        if m.kind != MarkKind::Mark {
            line.append(&label(m.kind.as_str(), &["mark-kind"]));
        }
        let txt = m
            .note
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("(bookmark)");
        let l = label(txt, &["mark-line"]);
        l.set_hexpand(true);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        line.append(&l);
        well.append(&line);
    }
    well
}

/// The header's color for the lamp: on air and dictation are red, saving
/// and transcribing amber, another app on the mic frost.
fn lamp_status(lamp: Lamp) -> Status {
    match lamp {
        Lamp::Recording | Lamp::Dictating => Status::Stop,
        Lamp::Processing | Lamp::Transcribing => Status::Caution,
        Lamp::Mic => Status::Frost,
        Lamp::Off | Lamp::Unknown => Status::Idle,
    }
}

fn file_name(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn plural(n: u32, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// A label that shows the time since `since`, kept current by the tick.
struct Clock {
    label: gtk::Label,
    since: f64,
}

pub struct Board {
    /// The window, the stage that places the panel, its open motion and the
    /// click-outside watch.
    shell: Rc<shell::Drawer>,
    snap: RefCell<Option<Snapshot>>,
    cfg: RefCell<Config>,
    /// The daemon's clock minus ours, so clocks match the bar's.
    skew: Cell<f64>,

    header: Header,
    notice: Notice,
    tabs: Tabs<usize>,
    pages: gtk::Stack,
    mode_stack: gtk::Stack,

    note_time_lbl: gtk::Label,
    note_kind_btn: gtk::Button,
    note_entry: gtk::Entry,
    note_kind: Cell<MarkKind>,
    frozen_at: Cell<Option<f64>>,
    inline_kind: Cell<MarkKind>,
    inline_entry: RefCell<Option<gtk::Entry>>,

    live: gtk::Box,
    others: gtk::Box,
    work: gtk::Box,
    recent: gtk::Box,
    recordings: gtk::Box,
    transcripts: gtk::Box,
    dictations: gtk::Box,
    /// What each part was last built from, so a snapshot that only moves
    /// the clock does not rebuild it.
    sigs: RefCell<[String; 7]>,
    clocks: RefCell<Vec<Clock>>,
    meter: Meter,
    meter_path: RefCell<Option<String>>,
    meter_tx: RefCell<Option<std::sync::mpsc::SyncSender<Option<String>>>>,
    active_tab: Cell<usize>,
    eta: RefCell<Option<(gtk::Label, Job)>>,
    /// What the user last asked for that did not work, until the drawer
    /// closes.
    failed: RefCell<Option<String>>,
    /// A screenshot is being taken: nothing moves.
    still: Cell<bool>,
    app: gtk::Application,
    tx: async_channel::Sender<Msg>,
}

impl Board {
    /// `layer` is false for a plain window (another backend, `--render`);
    /// `--render` also leaves the other drawers alone (`join`).
    pub fn new(
        app: &gtk::Application,
        tx: async_channel::Sender<Msg>,
        layer: bool,
        join: bool,
    ) -> Rc<Board> {
        let (cfg, _) = Config::load();

        let header = Header::new("LOGBOOK");
        header.set_tone(Status::Idle, "off air");
        let notice = Notice::new();
        let items: Vec<(usize, &str)> = TABS.iter().copied().enumerate().collect();
        // Natural widths, scrolling if they ever overflow: four even tabs
        // would widen the panel past `drawer.width`.
        let tabs = Tabs::new(&items, true);
        tabs.select(0);

        // ---- pages
        let live = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let others = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let work = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let recent = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let now_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
        now_page.append(&live);
        now_page.append(&others);
        now_page.append(&work);
        now_page.append(&recent);

        let recordings = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let transcripts = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let dictations = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let scroll = |child: &gtk::Box| {
            let s = gtk::ScrolledWindow::new();
            s.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
            s.set_propagate_natural_height(true);
            s.set_max_content_height(460);
            s.set_child(Some(child));
            s
        };
        let pages = gtk::Stack::new();
        pages.set_vhomogeneous(false);
        pages.set_interpolate_size(true);
        pages.set_transition_type(gtk::StackTransitionType::Crossfade);
        pages.set_transition_duration(140);
        pages.add_named(&scroll(&now_page), Some("0"));
        pages.add_named(&scroll(&recordings), Some("1"));
        pages.add_named(&scroll(&transcripts), Some("2"));
        pages.add_named(&scroll(&dictations), Some("3"));

        let footer = kit::footer_hints(&[
            ("1-4", "tabs"),
            ("r", "meeting"),
            ("s", "screen"),
            ("m", "mark"),
            ("n", "note"),
            ("Esc", "close"),
        ]);

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 12);
        panel.add_css_class("panel");
        panel.append(&header.root);
        panel.append(notice.widget());
        panel.append(tabs.widget());
        panel.append(&pages);
        panel.append(&footer);

        // Anchored quick-note popover sharing the resident layer-shell Drawer.
        let note_panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
        note_panel.add_css_class("panel");
        note_panel.add_css_class("note-popover");
        let note_head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let note_title = label("MARK WITH NOTE", &["t-label"]);
        note_title.set_hexpand(true);
        let note_time_lbl = label("00:00:00", &["mark-ts"]);
        note_head.append(&note_title);
        note_head.append(&note_time_lbl);
        note_panel.append(&note_head);

        let note_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let note_kind_btn = gtk::Button::with_label("mark");
        note_kind_btn.add_css_class("tag-chip");
        note_kind_btn.set_focus_on_click(false);
        note_kind_btn.set_tooltip_text(Some("Cycle mark kind (Tab / Shift+Tab)"));
        let note_entry = gtk::Entry::new();
        note_entry.add_css_class("note-entry");
        note_entry.set_hexpand(true);
        note_entry.set_placeholder_text(Some("Short aside at the frozen timestamp..."));
        let note_save = button(PLUS, "Save", &["primary"]);
        note_row.append(&note_kind_btn);
        note_row.append(&note_entry);
        note_row.append(&note_save);
        note_panel.append(&note_row);

        note_panel.append(&kit::footer_hints(&[
            ("Tab", "tag"),
            ("Enter", "save"),
            ("Esc", "cancel"),
        ]));

        let mode_stack = gtk::Stack::new();
        mode_stack.set_vhomogeneous(false);
        mode_stack.set_transition_type(gtk::StackTransitionType::None);
        mode_stack.add_named(&panel, Some("drawer"));
        mode_stack.add_named(&note_panel, Some("note"));
        mode_stack.set_visible_child_name("drawer");

        let shell = shell::Drawer::new(
            app,
            &mode_stack,
            Options {
                layer,
                plain_size: (cfg.drawer.width as i32 + 80, 760),
                join_drawers: join,
                width: cfg.drawer.width,
                max_height: cfg.drawer.max_height,
                gap: cfg.drawer.gap,
                ..Options::new("logbook", "Logbook")
            },
        );
        bar_anchor::look::install(
            shell.window(),
            "logbook",
            APP_CSS,
            Some(logbook_core::paths::style_file()),
        );
        bar_anchor::look::set_font(cfg.theme.font.as_deref());
        let d = Rc::new(Board {
            shell,
            snap: RefCell::new(None),
            cfg: RefCell::new(cfg),
            skew: Cell::new(0.0),
            header,
            notice,
            tabs,
            pages,
            mode_stack,
            note_time_lbl,
            note_kind_btn,
            note_entry,
            note_kind: Cell::new(MarkKind::Mark),
            frozen_at: Cell::new(None),
            inline_kind: Cell::new(MarkKind::Mark),
            inline_entry: RefCell::new(None),
            live,
            others,
            work,
            recent,
            recordings,
            transcripts,
            dictations,
            sigs: RefCell::new(Default::default()),
            clocks: RefCell::new(vec![]),
            meter: Meter::new(),
            meter_path: RefCell::new(None),
            meter_tx: RefCell::new(None),
            active_tab: Cell::new(0),
            eta: RefCell::new(None),
            failed: RefCell::new(None),
            still: Cell::new(false),
            app: app.clone(),
            tx,
        });
        {
            let w = Rc::downgrade(&d);
            d.note_kind_btn.connect_clicked(move |_| {
                if let Some(b) = w.upgrade() {
                    b.cycle_note_kind(false);
                }
            });
            let w = Rc::downgrade(&d);
            note_save.connect_clicked(move |_| {
                if let Some(b) = w.upgrade() {
                    b.submit_note_popover();
                }
            });
        }
        d.connect();
        d
    }

    pub fn open_flag(&self) -> Arc<AtomicBool> {
        self.shell.open_flag()
    }

    pub fn enable_idle_exit(&self, app: &gtk::Application, timeout: Duration) {
        // The daemon owns recording and respawns the drawer on demand;
        // bar-anchor already blocks exit while the drawer is open.
        self.shell.enable_idle_exit(app, timeout, || true);
    }

    fn connect(self: &Rc<Self>) {
        // The daemon scans for the drawer while it is open, and hears so
        // again when it comes back.
        self.shell.set_presence(Presence::new(|visible| {
            let _ = logbook_core::protocol::request(&Request::BoardVisible { visible });
        }));
        // What went wrong is said until the drawer closes.
        let w = Rc::downgrade(self);
        self.shell.on_close(move |_| {
            if let Some(d) = w.upgrade() {
                d.failed.borrow_mut().take();
                d.clear_meter_cache();
            }
        });
        // Moves the clocks and the level meter between snapshots.
        let w = Rc::downgrade(self);
        self.shell.every(Duration::from_millis(100), move || {
            if let Some(d) = w.upgrade() {
                d.tick();
            }
        });
        let w = Rc::downgrade(self);
        self.tabs.connect_selected(move |i| {
            if let Some(d) = w.upgrade() {
                d.select(i);
            }
        });
        // The shared keyboard: Esc, Tab and 1-4 as in every drawer, and
        // letters that never fire with a modifier held or on a key's repeat.
        let w = Rc::downgrade(self);
        keys::attach(self.shell.window(), move |p| match w.upgrade() {
            Some(d) => d.key(p),
            None => glib::Propagation::Proceed,
        });
    }

    /// Asks the daemon for something, and shows why it did not work.
    fn ask(&self, req: Request) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let said = match logbook_core::protocol::request(&req) {
                Ok(r) => r.error,
                Err(e) => Some(format!("{e:#}")),
            };
            if let Some(e) = said {
                let _ = tx.send_blocking(Msg::Problem(e));
            }
        });
    }

    /// Starts a program, and shows why it did not start.
    fn launch(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) {
        if let Err(e) = run(program, args) {
            let _ = self.tx.send_blocking(Msg::Problem(e));
        }
    }

    /// Copies a transcript (or other file), off the main thread.
    fn copy(&self, path: &str) {
        let (tx, path) = (self.tx.clone(), path.to_string());
        std::thread::spawn(move || {
            if let Err(e) = copy_file(&path) {
                let _ = tx.send_blocking(Msg::Problem(e));
            }
        });
    }

    /// Runs a `logbook` CLI action off the main thread, flashing `ok_msg`
    /// on success or surfacing any error in the notice strip.
    fn run_cli_notice(&self, args: Vec<String>, ok_msg: String) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let msg = match run_logbook_wait(&refs) {
                Ok(()) => Msg::Notice(ok_msg),
                Err(e) => Msg::Problem(e),
            };
            let _ = tx.send_blocking(msg);
        });
    }

    fn run_cli(&self, args: Vec<String>) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            if let Err(e) = run_logbook_wait(&refs) {
                let _ = tx.send_blocking(Msg::Problem(e));
            }
        });
    }

    fn cycle_note_kind(&self, back: bool) {
        let next = if back {
            self.note_kind.get().prev()
        } else {
            self.note_kind.get().next()
        };
        self.note_kind.set(next);
        self.note_kind_btn.set_label(next.as_str());
    }

    fn submit_note_popover(self: &Rc<Self>) {
        let text = self.note_entry.text().trim().to_string();
        let note = (!text.is_empty()).then_some(text);
        let kind = Some(self.note_kind.get());
        let at = self.frozen_at.get();
        self.ask(Request::Mark { note, kind, at });
        self.note_entry.set_text("");
        self.frozen_at.set(None);
        self.hide(Close::Asked);
    }

    fn open_note(self: &Rc<Self>, anchor: Option<Anchor>, at: f64) {
        self.frozen_at.set(Some(at));
        self.note_kind.set(MarkKind::Mark);
        self.note_kind_btn.set_label(MarkKind::Mark.as_str());
        self.note_time_lbl.set_label(&clock(at));
        self.note_entry.set_text("");
        let cfg = self.cfg.borrow().clone();
        self.mode_stack.set_visible_child_name("note");
        self.shell
            .set_geometry(392.0, cfg.drawer.max_height, cfg.drawer.gap);
        self.shell.open(anchor, |_| {});
        self.note_entry.grab_focus();
    }

    /// Runs a `voxtype history` command that changes whether or how history
    /// is kept, then asks the daemon to read voxtype's history again: those
    /// commands write voxtype's config, not the day files the daemon
    /// watches.
    fn history_then_rescan(&self, args: &[&str]) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = std::process::Command::new("voxtype")
                .arg("history")
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let said = match r {
                Ok(s) if s.success() => None,
                Ok(s) => Some(format!("voxtype history {}: {s}", args.join(" "))),
                Err(e) => Some(format!("cannot run voxtype: {e}")),
            };
            if let Some(e) = said {
                let _ = tx.send_blocking(Msg::Problem(e));
            }
            let _ = logbook_core::protocol::request(&Request::Rescan);
        });
    }

    /// Opens on the given tab, waits for the daemon's snapshot and the
    /// open motion, writes the panel to a PNG and quits (`Drawer::shoot`).
    /// A development aid: run it under `GDK_BACKEND=broadway` to see the
    /// drawer without a compositor.
    pub fn shoot(self: &Rc<Self>, path: PathBuf, tab: usize, app: gtk::Application) {
        // Nothing draws a headless display, so its frame clock never ticks
        // and the pages' crossfade would stay at its first frame.
        if let Some(s) = gtk::Settings::default() {
            s.set_gtk_enable_animations(false);
        }
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(600), move || {
            let Some(d) = w.upgrade() else { return };
            d.show(None);
            // Switching pages makes GTK produce the panel's first frame,
            // which a headless display would otherwise never ask for.
            d.select((tab + 1) % TABS.len());
            d.select(tab);
            // The level meter fills for a second, then the clocks and the
            // meter stop: each tick would throw away the frame being taken.
            let w = Rc::downgrade(&d);
            glib::timeout_add_local_once(Duration::from_millis(1000), move || {
                if let Some(d) = w.upgrade() {
                    d.still.set(true);
                }
            });
            d.shell.shoot(path, Duration::from_millis(1200), app);
        });
    }

    /// Leaves, giving the mouse binds back to the compositor first.
    pub fn quit(&self) {
        self.shell.quit(&self.app);
    }

    fn select(self: &Rc<Self>, i: usize) {
        self.active_tab.set(i);
        self.tabs.select(i);
        self.pages.set_visible_child_name(&i.to_string());
        if let Some(s) = self.snap.borrow().clone() {
            self.render_tab(i, &s);
        }
        if i == 0 {
            self.request_meter();
        } else {
            self.clear_meter_cache();
        }
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => self.hide(Close::OtherDrawer),
            // A daemon that came back has not scanned for us yet.
            Msg::Connected => self.shell.reconnected(),
            Msg::Event(Event::Snapshot { snapshot }) => {
                self.skew.set(snapshot.now - logbook_core::now());
                *self.snap.borrow_mut() = Some(*snapshot);
                if self.shell.is_open() {
                    self.render();
                }
            }
            Msg::Disconnected => {
                // Nothing it said still holds: its recorders went with it.
                *self.snap.borrow_mut() = None;
                if self.shell.is_open() {
                    self.render();
                }
            }
            Msg::Problem(e) => {
                *self.failed.borrow_mut() = Some(e);
                if self.shell.is_open() {
                    self.render();
                }
            }
            Msg::Notice(text) => {
                self.notice
                    .flash(&text, Tone::Info, bar_anchor::widgets::FLASH);
            }
            Msg::Quit => self.quit(),
            Msg::Event(Event::Show { anchor }) => self.show(anchor),
            Msg::Event(Event::PromptMark { anchor, at }) => self.open_note(anchor, at),
            Msg::Event(Event::Toggle { anchor }) => match self.shell.toggle(true) {
                ToggleAction::Hide => self.hide(Close::Asked),
                ToggleAction::Open | ToggleAction::Switch => self.show(anchor),
                ToggleAction::Ignore => {}
            },
            Msg::Event(Event::Hide) => self.hide(Close::Asked),
            Msg::Reload => {
                let (cfg, _) = Config::load();
                bar_anchor::look::set_font(cfg.theme.font.as_deref());
                self.shell
                    .set_geometry(cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
                *self.cfg.borrow_mut() = cfg;
                *self.sigs.borrow_mut() = Default::default();
                if self.shell.is_open() {
                    self.render();
                }
            }
            Msg::MeterLevel { path, level } => {
                if self.shell.is_open()
                    && !self.still.get()
                    && self.active_tab.get() == 0
                    && self.meter_path.borrow().as_deref() == Some(path.as_str())
                {
                    self.meter.push(level);
                }
            }
        }
    }

    fn key(self: &Rc<Self>, p: Press) -> glib::Propagation {
        let in_note = self.mode_stack.visible_child_name().as_deref() == Some("note");
        if in_note {
            return match p.key {
                gdk::Key::Escape => {
                    self.hide(Close::Escape);
                    glib::Propagation::Stop
                }
                gdk::Key::Tab => {
                    self.cycle_note_kind(false);
                    glib::Propagation::Stop
                }
                gdk::Key::ISO_Left_Tab => {
                    self.cycle_note_kind(true);
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    self.submit_note_popover();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            };
        }
        if p.in_entry {
            if p.key == gdk::Key::Escape {
                self.hide(Close::Escape);
                return glib::Propagation::Stop;
            }
            return glib::Propagation::Proceed;
        }
        let nav = p.nav(NavKeys {
            tabs: self.tabs.count(),
            ..Default::default()
        });
        if let Some(nav) = nav {
            let tab = match nav {
                Nav::Close => {
                    self.hide(Close::Escape);
                    None
                }
                Nav::Tab(i) => self.tabs.nth(i),
                Nav::NextTab => self.tabs.step(1),
                Nav::PrevTab => self.tabs.step(-1),
                // Nothing to step back from, and no filter.
                Nav::Back | Nav::Filter => return glib::Propagation::Proceed,
            };
            if let Some(t) = tab {
                self.select(t);
            }
            return glib::Propagation::Stop;
        }
        let snap = self.snap.borrow().clone();
        match p.key {
            gdk::Key::r => {
                if snap.as_ref().is_some_and(|s| s.meeting.is_some()) {
                    self.ask(Request::Stop {
                        what: Some(What::Meeting),
                    });
                } else {
                    self.ask(Request::Start {
                        what: What::Meeting,
                        geometry: None,
                    });
                }
            }
            gdk::Key::m => self.ask(Request::Mark {
                note: None,
                kind: None,
                at: None,
            }),
            gdk::Key::n => {
                if snap.as_ref().is_some_and(|s| s.meeting.is_some()) {
                    self.select(0);
                    if let Some(entry) = self.inline_entry.borrow().as_ref() {
                        entry.grab_focus();
                    } else if snap
                        .as_ref()
                        .is_some_and(|s| s.meeting.as_ref().is_some_and(|m| !m.stopping))
                    {
                        self.ask(Request::PromptMark { anchor: None });
                    }
                }
            }
            gdk::Key::g => self.green_room(),
            gdk::Key::s => {
                if snap.as_ref().is_some_and(|s| s.screen.is_some()) {
                    self.ask(Request::Stop {
                        what: Some(What::Screen),
                    });
                } else {
                    self.record_screen();
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn show(self: &Rc<Self>, anchor: Option<Anchor>) {
        let cfg = self.cfg.borrow().clone();
        self.mode_stack.set_visible_child_name("drawer");
        self.shell
            .set_geometry(cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
        self.shell.open(anchor, |opening| {
            if opening == Opening::Fresh {
                self.active_tab.set(0);
                self.tabs.select(0);
                self.pages.set_visible_child_name("0");
            }
            self.render();
        });
    }

    fn hide(self: &Rc<Self>, why: Close) {
        self.shell.close(why);
    }

    /// slurp needs the screen: close first, then let `logbook start
    /// screen` ask for the region.
    fn record_screen(self: &Rc<Self>) {
        self.hide(Close::Asked);
        glib::timeout_add_local_once(Duration::from_millis(350), || {
            // It says itself, in a notification, why it did not start.
            let _ = run(logbook_bin(), &["start", "screen"]);
        });
    }

    fn green_room(self: &Rc<Self>) {
        self.hide(Close::Asked);
        self.launch(logbook_bin(), &["greenroom"]);
    }

    fn dictate(self: &Rc<Self>) {
        self.hide(Close::Asked);
        let is_vox = self
            .snap
            .borrow()
            .as_ref()
            .is_some_and(|s| s.stt_backend.as_deref() == Some("voxtype"));
        if is_vox {
            self.launch("voxtype", &["record", "toggle"]);
        } else {
            self.ask(Request::DictateToggle);
        }
    }

    fn now(&self) -> f64 {
        logbook_core::now() + self.skew.get()
    }

    fn clear_meter_cache(&self) {
        if let Some(tx) = self.meter_tx.borrow().as_ref() {
            let _ = tx.try_send(None);
        }
    }

    fn request_meter(&self) {
        if !self.shell.is_open() || self.still.get() || self.active_tab.get() != 0 {
            return;
        }
        let Some(path) = self.meter_path.borrow().clone() else {
            self.meter.clear();
            self.clear_meter_cache();
            return;
        };
        let mut slot = self.meter_tx.borrow_mut();
        if slot.is_none() {
            let (m_tx, m_rx) = std::sync::mpsc::sync_channel::<Option<String>>(1);
            let out_tx = self.tx.clone();
            if std::thread::Builder::new()
                .name("logbook-meter".into())
                .spawn(move || {
                    let mut cache = None;
                    while let Ok(req) = m_rx.recv() {
                        match req {
                            Some(p) => {
                                let level = logbook_core::media::tail_level_cached(
                                    Path::new(&p),
                                    &mut cache,
                                    0.1,
                                )
                                .unwrap_or(0.0);
                                let _ = out_tx.send_blocking(Msg::MeterLevel { path: p, level });
                            }
                            None => {
                                cache = None;
                            }
                        }
                    }
                })
                .is_ok()
            {
                *slot = Some(m_tx);
            }
        }
        if let Some(tx) = slot.as_ref() {
            let _ = tx.try_send(Some(path));
        }
    }

    fn tick(&self) {
        if self.still.get() {
            return;
        }
        let t = self.now();
        for c in self.clocks.borrow().iter() {
            c.label.set_label(&clock(t - c.since));
        }
        if let Some((l, j)) = self.eta.borrow().as_ref() {
            l.set_label(&match j.eta(t) {
                Some(s) if s >= 60.0 => format!("~{} min left", (s / 60.0).round() as u64),
                Some(_) => "under a minute left".into(),
                None => String::new(),
            });
        }
        self.request_meter();
    }

    fn bind(self: &Rc<Self>, b: &gtk::Button, f: impl Fn(&Rc<Board>) + 'static) {
        let w = Rc::downgrade(self);
        b.connect_clicked(move |_| {
            if let Some(d) = w.upgrade() {
                f(&d);
            }
        });
    }

    fn render(self: &Rc<Self>) {
        let snap = self.snap.borrow().clone();
        let Some(s) = snap else {
            self.render_offline();
            return;
        };
        let said = self
            .failed
            .borrow()
            .clone()
            .or_else(|| {
                s.config_error
                    .as_ref()
                    .map(|e| format!("Config problem, so it was not read: {e}"))
            })
            .or_else(|| s.problem.clone());
        self.notice
            .set_standing(said.as_deref().map(|t| (t, Tone::Error)));
        self.header.set_tone(
            lamp_status(s.lamp),
            match s.lamp {
                Lamp::Recording => "on air",
                Lamp::Dictating => "listening",
                Lamp::Processing => "saving",
                Lamp::Transcribing => "transcribing",
                Lamp::Mic => "mic in use",
                Lamp::Off => "off air",
                Lamp::Unknown if s.mic_unwatched => "mic not watched",
                Lamp::Unknown => "mic unknown",
            },
        );
        let t = self.now();
        let today = s
            .recordings
            .iter()
            .filter(|r| when(r.started, t).starts_with("today"))
            .count() as u32;
        let cfg = self.cfg.borrow().clone();
        self.header.set_sub(&format!(
            "{} today \u{b7} {}",
            plural(today, "recording"),
            logbook_core::paths::tilde(&cfg.meeting_dir())
                .rsplit_once('/')
                .map(|(a, _)| a.to_string())
                .unwrap_or_else(|| "~".into())
        ));

        self.render_tab(self.active_tab.get(), &s);
        self.tick();
    }

    fn render_tab(self: &Rc<Self>, tab: usize, s: &Snapshot) {
        match tab {
            0 => {
                self.render_live(s);
                self.render_others(s);
                self.render_work(s);
                self.render_recent(s);
            }
            1 => self.render_recordings(s),
            2 => self.render_transcripts(s),
            3 => self.render_dictations(s),
            _ => {}
        }
    }

    /// No daemon: nothing records, and nothing here is known.
    fn render_offline(self: &Rc<Self>) {
        self.header.set_sub("waiting for the daemon");
        self.header.set_tone(Status::Idle, "offline");
        self.notice.set_standing(None);
        // Every part is built again from the next snapshot.
        *self.sigs.borrow_mut() = Default::default();
        self.clocks.borrow_mut().clear();
        *self.meter_path.borrow_mut() = None;
        *self.inline_entry.borrow_mut() = None;
        self.clear_meter_cache();
        *self.eta.borrow_mut() = None;
        for b in [
            &self.live,
            &self.others,
            &self.work,
            &self.recent,
            &self.recordings,
            &self.transcripts,
            &self.dictations,
        ] {
            clear(b);
        }
        let c = card(None);
        c.append(&lab_row("Offline", ""));
        let t = wrapped(
            "The Logbook daemon is not running, so nothing is being recorded and who has the mic is unknown.", &[], None);
        c.append(&t);
        self.live.append(&c);
        self.tick();
    }

    fn render_live(self: &Rc<Self>, s: &Snapshot) {
        let sig = live_sig(s);
        if self.sigs.borrow()[0] == sig {
            return;
        }
        self.sigs.borrow_mut()[0] = sig;
        // A new chunk, a mark or a dictation builds the card again, and a
        // note being typed goes on where it was.
        let typed = self.inline_entry.borrow().as_ref().map(|e| {
            let focused = e.state_flags().contains(gtk::StateFlags::FOCUS_WITHIN);
            (e.text(), e.position(), focused)
        });
        clear(&self.live);
        let mut clocks = vec![];
        *self.meter_path.borrow_mut() = None;
        *self.inline_entry.borrow_mut() = None;

        let mut typing = None;
        if let Some(m) = &s.meeting {
            let c = card(Some(Status::Stop));
            let heading = match &m.title {
                Some(t) => format!("{t} \u{b7} chunk {} \u{b7} {}", m.chunk, m.source),
                None => format!("Meeting \u{b7} chunk {} \u{b7} {}", m.chunk, m.source),
            };
            c.append(&lab_row(
                &heading,
                if m.stopping {
                    "stopping"
                } else if s.dnd_held {
                    "dnd on"
                } else {
                    ""
                },
            ));
            if let Some(cal) = &m.calendar_summary {
                let pill_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                pill_row.append(&label(cal, &["cal-pill"]));
                c.append(&pill_row);
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let big = label(&clock(self.now() - m.started), &["big", "stop"]);
            big.set_hexpand(true);
            clocks.push(Clock {
                label: big.clone(),
                since: m.started,
            });
            row.append(&big);
            if let Some(p) = self.meter.area.parent() {
                if let Ok(b) = p.downcast::<gtk::Box>() {
                    b.remove(&self.meter.area);
                }
            }
            row.append(&self.meter.area);
            if !m.stopping {
                *self.meter_path.borrow_mut() = Some(m.chunk_path.clone());
            } else {
                self.meter.clear();
                self.clear_meter_cache();
            }
            c.append(&row);

            if !m.stopping {
                let qrow = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                let tag_btn = gtk::Button::with_label(self.inline_kind.get().as_str());
                tag_btn.add_css_class("tag-chip");
                tag_btn.set_focus_on_click(false);
                tag_btn.set_tooltip_text(Some("Cycle mark kind"));
                let tag_ref = tag_btn.downgrade();
                self.bind(&tag_btn, move |d| {
                    let next = d.inline_kind.get().next();
                    d.inline_kind.set(next);
                    if let Some(btn) = tag_ref.upgrade() {
                        btn.set_label(next.as_str());
                    }
                });
                let entry = gtk::Entry::new();
                entry.add_css_class("note-entry");
                entry.set_hexpand(true);
                entry.set_placeholder_text(Some("Quick note aside (press n)..."));
                let submit_entry: Rc<dyn Fn()> = Rc::new({
                    let w = Rc::downgrade(self);
                    let e_ref = entry.downgrade();
                    move || {
                        let (Some(d), Some(e)) = (w.upgrade(), e_ref.upgrade()) else {
                            return;
                        };
                        let txt = e.text().trim().to_string();
                        let note = (!txt.is_empty()).then_some(txt);
                        let kind = Some(d.inline_kind.get());
                        d.ask(Request::Mark {
                            note,
                            kind,
                            at: None,
                        });
                        e.set_text("");
                    }
                });
                let submit_on_activate = Rc::clone(&submit_entry);
                entry.connect_activate(move |_| submit_on_activate());
                let add = button(PLUS, "", &["flat-chip", "icon"]);
                add.set_tooltip_text(Some("Add mark with note"));
                add.connect_clicked(move |_| submit_entry());
                qrow.append(&tag_btn);
                qrow.append(&entry);
                qrow.append(&add);
                c.append(&qrow);
                typing = typed.map(|t| (entry.clone(), t));
                *self.inline_entry.borrow_mut() = Some(entry);
            }

            if !m.marks.is_empty() {
                c.append(&marks_well(&m.marks));
            }
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("actions");
            let stop = button(STOP, "Stop", &["danger"]);
            self.bind(&stop, |d| {
                d.ask(Request::Stop {
                    what: Some(What::Meeting),
                })
            });
            let mark = button(FLAG, "Mark", &[]);
            mark.set_tooltip_text(Some("Drop a quick mark at this moment (m)"));
            self.bind(&mark, |d| {
                d.ask(Request::Mark {
                    note: None,
                    kind: None,
                    at: None,
                })
            });
            let note = button(NOTE, "Note", &[]);
            note.set_tooltip_text(Some("Open the quick-note popover (n)"));
            self.bind(&note, |d| d.ask(Request::PromptMark { anchor: None }));
            for b in [&stop, &mark, &note] {
                b.set_sensitive(!m.stopping);
                btns.append(b);
            }
            c.append(&btns);
            self.live.append(&c);
            if let Some((entry, (text, at, focused))) = typing {
                entry.set_text(&text);
                if focused {
                    // Focus selects it all; the next key must not replace it.
                    entry.grab_focus_without_selecting();
                }
                entry.set_position(at);
            }
        }
        if let Some(x) = &s.screen {
            let c = card(Some(Status::Stop));
            c.append(&lab_row(
                &format!("Screen \u{b7} {}", x.geometry),
                if s.dnd_held { "dnd on" } else { "" },
            ));
            let big = label(&clock(self.now() - x.started), &["big", "stop"]);
            clocks.push(Clock {
                label: big.clone(),
                since: x.started,
            });
            c.append(&big);
            if !x.marks.is_empty() {
                c.append(&marks_well(&x.marks));
            }
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("actions");
            let stop = button(STOP, "Stop", &["danger"]);
            self.bind(&stop, |d| {
                d.ask(Request::Stop {
                    what: Some(What::Screen),
                })
            });
            let mark = button(FLAG, "Mark", &[]);
            mark.set_tooltip_text(Some("Drop a mark at this moment (m)"));
            self.bind(&mark, |d| {
                d.ask(Request::Mark {
                    note: None,
                    kind: None,
                    at: None,
                })
            });
            btns.append(&stop);
            btns.append(&mark);
            c.append(&btns);
            self.live.append(&c);
        }
        for x in &s.saving {
            let c = card(Some(Status::Caution));
            c.append(&lab_row("Screen \u{b7} saving", "loudness pass"));
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let sp = gtk::Spinner::new();
            sp.start();
            row.append(&sp);
            row.append(&label(&file_name(&x.path), &[]));
            c.append(&row);
            self.live.append(&c);
        }
        if matches!(s.dictation, Dictation::Recording | Dictation::Transcribing) {
            let c = card(Some(Status::Stop));
            let typing = s.dictation == Dictation::Transcribing;
            let is_vox = s.stt_backend.as_deref() == Some("voxtype");
            let heading = if is_vox {
                "Dictation \u{b7} voxtype"
            } else {
                "Dictation"
            };
            c.append(&lab_row(
                heading,
                if typing { "transcribing" } else { "listening" },
            ));
            c.append(&label(
                if typing {
                    "Transcribing what you said\u{2026}"
                } else {
                    "Release the key, or press Stop, to paste it."
                },
                &["dim"],
            ));
            if !typing {
                let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                btns.add_css_class("actions");
                let stop = button(STOP, "Stop", &["danger"]);
                if is_vox {
                    self.bind(&stop, |d| {
                        d.hide(Close::Asked);
                        let w = Rc::downgrade(d);
                        glib::timeout_add_local_once(Duration::from_millis(350), move || {
                            if let Some(d) = w.upgrade() {
                                d.launch("voxtype", &["record", "stop"]);
                            }
                        });
                    });
                } else {
                    self.bind(&stop, |d| {
                        d.hide(Close::Asked);
                        let w = Rc::downgrade(d);
                        glib::timeout_add_local_once(Duration::from_millis(350), move || {
                            if let Some(d) = w.upgrade() {
                                d.ask(Request::DictateStop);
                            }
                        });
                    });
                }
                btns.append(&stop);
                c.append(&btns);
            }
            self.live.append(&c);
        }
        let idle = s.meeting.is_none()
            && s.screen.is_none()
            && !matches!(s.dictation, Dictation::Recording | Dictation::Transcribing);
        if idle {
            let c = card(None);
            let head = lab_row(
                "Mic",
                if s.others().next().is_some() {
                    "in use"
                } else if s.mic_unwatched {
                    "not watched"
                } else if s.mic_known {
                    "closed"
                } else {
                    "unknown"
                },
            );
            // Up here: the buttons below already take the panel's width.
            let green = button(CAMERA, "", &["flat-chip", "icon"]);
            green.set_tooltip_text(Some("Green room: check camera, mic and lights (g)"));
            self.bind(&green, |d| d.green_room());
            head.append(&green);
            c.append(&head);
            let text = if s.others().next().is_some() {
                "Logbook is not recording."
            } else if s.mic_unwatched {
                "Logbook is not recording. It does not watch other apps, because mic.watch is off."
            } else if s.mic_known {
                "Nothing is listening. No app has the mic open."
            } else {
                "Logbook is not recording. (PipeWire is not answering, so other apps are unknown.)"
            };
            let t = wrapped(text, &[], None);
            c.append(&t);
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("actions");
            let meet = button(PEOPLE, "Record meeting", &["primary"]);
            self.bind(&meet, |d| {
                d.ask(Request::Start {
                    what: What::Meeting,
                    geometry: None,
                })
            });
            let screen = button(SCREEN, "Record screen", &[]);
            self.bind(&screen, |d| d.record_screen());
            btns.append(&meet);
            btns.append(&screen);
            if s.dictation != Dictation::Stopped {
                let dict = button(MIC, "Dictate", &[]);
                self.bind(&dict, |d| d.dictate());
                btns.append(&dict);
            }
            c.append(&btns);
            self.live.append(&c);
        }
        *self.clocks.borrow_mut() = clocks;
    }

    fn render_others(&self, s: &Snapshot) {
        let others: Vec<_> = s.others().collect();
        let sig = format!("{others:?}");
        if self.sigs.borrow()[1] == sig {
            return;
        }
        self.sigs.borrow_mut()[1] = sig;
        clear(&self.others);
        self.others.set_visible(!others.is_empty());
        if others.is_empty() {
            return;
        }
        let c = card(None);
        let names: Vec<&str> = others.iter().map(|u| u.name.as_str()).collect();
        c.append(&lab_row("Also using the mic", &names.join(" \u{b7} ")));
        for u in others {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&label(MIC, &["glyph", "frost"]));
            let name = if u.app.is_empty() || u.app.eq_ignore_ascii_case(&u.name) {
                u.name.clone()
            } else {
                format!("{} ({})", u.name, u.app)
            };
            let l = label(&name, &[]);
            l.set_hexpand(true);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&l);
            let src = label(&u.source, &["dim"]);
            src.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&src);
            c.append(&row);
        }
        self.others.append(&c);
    }

    fn render_work(self: &Rc<Self>, s: &Snapshot) {
        let job = s.running_job().cloned();
        let queued = s
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Queued)
            .count();
        let sig = format!("{job:?}|{queued}");
        if self.sigs.borrow()[2] == sig {
            return;
        }
        self.sigs.borrow_mut()[2] = sig;
        clear(&self.work);
        *self.eta.borrow_mut() = None;
        self.work.set_visible(job.is_some());
        let Some(j) = job else {
            return;
        };
        let c = card(Some(Status::Caution));
        let runner = match j.runner.as_deref() {
            Some("switchyard") => "switchyard",
            Some(_) => "lowprio",
            None => "starting",
        };
        let name = s
            .recordings
            .iter()
            .find(|r| r.path == j.dir)
            .map(|r| when(r.started, self.now()))
            .unwrap_or_else(|| file_name(&j.dir));
        c.append(&lab_row(
            &format!("Transcribing \u{b7} meeting {name}"),
            runner,
        ));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let what = if j.total > 0 {
            format!("Piece {} of {}", (j.done + 1).min(j.total), j.total)
        } else {
            "Starting".into()
        };
        let w = label(&what, &[]);
        w.set_hexpand(true);
        row.append(&w);
        let eta = label("", &["caution"]);
        row.append(&eta);
        c.append(&row);
        let bar = gtk::ProgressBar::new();
        bar.set_fraction(j.fraction());
        bar.add_css_class("prog");
        c.append(&bar);
        if let Some(b) = &j.behind {
            c.append(&lab_row("Queued behind", b));
        }
        if queued > 0 {
            c.append(&label(
                &format!("{} more waiting", plural(queued as u32, "meeting")),
                &["dim"],
            ));
        }
        *self.eta.borrow_mut() = Some((eta, j));
        self.work.append(&c);
    }

    /// One recording as a row with its buttons: beside it when there are one
    /// or two, under it when a transcript can go several ways.
    fn row(self: &Rc<Self>, r: &Recording, now: f64) -> gtk::Box {
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 5);
        outer.add_css_class("row");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        outer.append(&row);
        let (glyph, kind) = match r.kind {
            Kind::Meeting => (PEOPLE, "Meeting"),
            Kind::Screen => (SCREEN, "Screen"),
        };
        row.append(&label(glyph, &["glyph", "kind"]));
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        // A long title gives way; the date is always there in full.
        let name = match (&r.kind, &r.title) {
            (Kind::Meeting, Some(t)) => t.as_str(),
            _ => kind,
        };
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = kit::ellipsized(name, &["title"], gtk::pango::EllipsizeMode::End);
        title.set_hexpand(true);
        head.append(&title);
        head.append(&label(&when(r.started, now), &["dim", "small"]));
        text.append(&head);
        let mut sub = vec![length(r.length)];
        match r.kind {
            Kind::Meeting => {
                if r.marks > 0 {
                    if r.noted_marks > 0 {
                        sub.push(format!(
                            "{} ({} noted)",
                            plural(r.marks, "mark"),
                            r.noted_marks
                        ));
                    } else {
                        sub.push(plural(r.marks, "mark"));
                    }
                }
                match r.transcript {
                    // Its buttons say so.
                    Transcript::Ready => {}
                    Transcript::Queued => sub.push("transcript queued".into()),
                    Transcript::Running => sub.push("transcribing".into()),
                    Transcript::Failed => sub.push("transcript failed".into()),
                    Transcript::Missing | Transcript::None => sub.push("no transcript".into()),
                }
                if r.followups > 0 {
                    sub.push(plural(r.followups, "follow-up"));
                }
            }
            Kind::Screen => {
                if r.marks > 0 {
                    sub.push(plural(r.marks, "mark"));
                }
                sub.push(file_name(&r.path));
            }
        }
        let said = sub.join(" \u{b7} ");
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let s = kit::ellipsized(&said, &["dim", "small"], gtk::pango::EllipsizeMode::End);
        s.set_hexpand(true);
        line.append(&s);
        if r.kind == Kind::Meeting {
            let badge = match r.brief {
                BriefState::Queued => Some(("brief queued", Status::Caution)),
                BriefState::Running => Some(("briefing", Status::Caution)),
                BriefState::Failed => Some(("brief failed", Status::Stop)),
                BriefState::Ready | BriefState::None => None,
            };
            if let Some((words, tone)) = badge {
                line.append(&kit::badge(words, Some(tone)));
            }
        }
        text.append(&line);
        row.append(&text);

        let path = r.path.clone();
        let folder = |dir: String| {
            let b = button(FOLDER, "", &["flat-chip", "icon"]);
            b.set_tooltip_text(Some("Open the folder"));
            self.bind(&b, move |d| d.launch("xdg-open", &[&dir]));
            b
        };
        if r.kind == Kind::Screen {
            let chips = kit::WrapBox::new(6, 5);
            chips.add_css_class("chips");
            let b = button(PLAY, "Open", &["flat-chip"]);
            let p = path.clone();
            self.bind(&b, move |d| d.launch("xdg-open", &[&p]));
            chips.append(&b);

            let picker = gtk::Box::new(gtk::Orientation::Vertical, 6);
            picker.add_css_class("marks-well");
            picker.add_css_class("frame-picker");
            picker.set_visible(false);

            let frame_btn = button(CAMERA, "Frame", &["flat-chip"]);
            frame_btn.set_tooltip_text(Some("Grab a frame to Lineside"));
            let picker_ref = picker.downgrade();
            let rec_path = path.clone();
            let rec_len = r.length;
            self.bind(&frame_btn, move |d| {
                let Some(box_w) = picker_ref.upgrade() else {
                    return;
                };
                if box_w.is_visible() {
                    box_w.set_visible(false);
                    return;
                }
                clear(&box_w);
                let marks_wrap = kit::WrapBox::new(6, 5);
                let marks = logbook_core::library::read_screen_marks(Path::new(&rec_path));
                let add_pick = |lbl: &str, tip: &str, at_secs: f64| {
                    let chip = button(CAMERA, lbl, &["flat-chip"]);
                    chip.set_tooltip_text(Some(tip));
                    let p_cli = rec_path.clone();
                    let at_arg = logbook_core::time::format_source_secs(at_secs);
                    let at_lbl = logbook_core::time::frame_clock(at_secs);
                    let hide_ref = box_w.downgrade();
                    d.bind(&chip, move |d| {
                        if let Some(w) = hide_ref.upgrade() {
                            w.set_visible(false);
                        }
                        d.run_cli_notice(
                            vec!["frame".into(), p_cli.clone(), "--at".into(), at_arg.clone()],
                            format!("Frame at {at_lbl} sent to Lineside"),
                        );
                    });
                    marks_wrap.append(&chip);
                };
                for m in &marks {
                    let ts = logbook_core::time::frame_clock(m.at);
                    let lbl = match m.note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(n) => {
                            let short: String = n.chars().take(18).collect();
                            if n.chars().count() > 18 {
                                format!("{ts} {short}...")
                            } else {
                                format!("{ts} {short}")
                            }
                        }
                        None => ts.clone(),
                    };
                    let tip = match m.note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(n) => format!("Grab frame at {ts}: {n}"),
                        None => format!("Grab frame at {ts}"),
                    };
                    add_pick(&lbl, &tip, m.at);
                }
                add_pick("Start", "Grab frame at 00:00", 0.0);
                if rec_len >= 2.0 {
                    let mid = rec_len / 2.0;
                    let mid_lbl = logbook_core::time::frame_clock(mid);
                    add_pick("Mid", &format!("Grab frame at {mid_lbl}"), mid);
                }
                box_w.append(&marks_wrap);

                let crow = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                let entry = gtk::Entry::new();
                entry.add_css_class("note-entry");
                entry.set_width_chars(10);
                entry.set_hexpand(true);
                entry.set_placeholder_text(Some("MM:SS"));
                let submit: Rc<dyn Fn()> = Rc::new({
                    let w = Rc::downgrade(d);
                    let e_ref = entry.downgrade();
                    let hide_ref = box_w.downgrade();
                    let p_cli = rec_path.clone();
                    move || {
                        let (Some(d), Some(e)) = (w.upgrade(), e_ref.upgrade()) else {
                            return;
                        };
                        let raw = e.text().trim().to_string();
                        let at = if raw.is_empty() {
                            "00:00".to_string()
                        } else {
                            raw
                        };
                        if let Some(bw) = hide_ref.upgrade() {
                            bw.set_visible(false);
                        }
                        d.run_cli_notice(
                            vec!["frame".into(), p_cli.clone(), "--at".into(), at.clone()],
                            format!("Frame at {at} sent to Lineside"),
                        );
                    }
                });
                let submit_enter = Rc::clone(&submit);
                entry.connect_activate(move |_| submit_enter());
                let grab = button(CAMERA, "Grab", &["flat-chip"]);
                grab.connect_clicked(move |_| submit());
                crow.append(&entry);
                crow.append(&grab);
                box_w.append(&crow);
                box_w.set_visible(true);
                entry.grab_focus();
            });
            chips.append(&frame_btn);

            let dir = Path::new(&path)
                .parent()
                .map(|d| d.display().to_string())
                .unwrap_or_default();
            chips.append(&folder(dir));
            outer.append(&chips);
            outer.append(&picker);
        } else if r.transcript == Transcript::Ready {
            let chips = kit::WrapBox::new(6, 5);
            chips.add_css_class("chips");
            let chip = |glyph: &str, words: &str, tip: &str| {
                let b = button(glyph, words, &["flat-chip"]);
                b.set_tooltip_text(Some(tip));
                chips.append(&b);
                b
            };
            let b = chip(
                COPY,
                "For agent",
                "Copy the brief, marks and transcript as one packet for an agent",
            );
            let p = path.clone();
            self.bind(&b, move |d| {
                d.run_cli(vec!["copy".into(), p.clone(), "--for-agent".into()])
            });
            if let Some(tp) = r.transcript_path.clone() {
                let b = chip(COPY, "Transcript", "Copy transcript.md");
                self.bind(&b, move |d| d.copy(&tp));
            }
            if let Some(bp) = r.brief_path.clone() {
                let b = chip(COPY, "Brief", "Copy brief.md");
                self.bind(&b, move |d| d.copy(&bp));
            }
            if r.brief_path.is_some() && r.sync_note_target.is_some() {
                let b = chip(SEND, "Sync", "Append the brief's bullets to the sync note");
                let p = path.clone();
                self.bind(&b, move |d| {
                    d.run_cli(vec!["sync-append".into(), p.clone()])
                });
            } else if matches!(r.brief, BriefState::None | BriefState::Failed) {
                let words = if r.brief == BriefState::Failed {
                    "Retry brief"
                } else {
                    "Write brief"
                };
                let b = chip(NOTE, words, "Queue a brief written from the transcript");
                let p = path.clone();
                self.bind(&b, move |d| d.ask(Request::QueueBrief { dir: p.clone() }));
            }
            chips.append(&folder(path));
            outer.append(&chips);
        } else {
            if matches!(r.transcript, Transcript::Missing | Transcript::Failed) {
                let b = button(DOC, "Transcribe", &["flat-chip"]);
                let p = path.clone();
                self.bind(&b, move |d| d.ask(Request::Queue { dir: p.clone() }));
                row.append(&b);
            }
            row.append(&folder(path));
        }
        outer
    }

    fn list_sig(s: &Snapshot, n: usize) -> String {
        let t = logbook_core::now();
        s.recordings
            .iter()
            .take(n)
            .map(|r| {
                format!(
                    "{}:{:?}:{:?}:{:?}:{}:{}:{}:{}:{:?}",
                    r.path,
                    r.title,
                    r.transcript,
                    r.brief,
                    r.marks,
                    r.noted_marks,
                    r.followups,
                    r.length.round(),
                    (r.sync_note_target.as_deref(), when(r.started, t))
                )
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    fn render_recent(self: &Rc<Self>, s: &Snapshot) {
        let sig = Self::list_sig(s, 3);
        if self.sigs.borrow()[3] == sig {
            return;
        }
        self.sigs.borrow_mut()[3] = sig;
        clear(&self.recent);
        self.recent.set_visible(!s.recordings.is_empty());
        if s.recordings.is_empty() {
            return;
        }
        self.recent.append(&lab_row(
            "Recent",
            &format!("{} in all", s.recordings.len()),
        ));
        for r in s.recordings.iter().take(3) {
            self.recent.append(&self.row(r, self.now()));
        }
    }

    fn render_recordings(self: &Rc<Self>, s: &Snapshot) {
        let sig = Self::list_sig(s, usize::MAX);
        if self.sigs.borrow()[4] == sig {
            return;
        }
        self.sigs.borrow_mut()[4] = sig;
        clear(&self.recordings);
        if s.recordings.is_empty() {
            let c = card(None);
            let t = wrapped(
                "No recordings yet. Meetings land in their own folder with 15 minute chunks; screen captures land beside your videos.", &[], None);
            c.append(&t);
            self.recordings.append(&c);
            return;
        }
        let meetings = s
            .recordings
            .iter()
            .filter(|r| r.kind == Kind::Meeting)
            .count();
        self.recordings.append(&lab_row(
            &format!(
                "{} \u{b7} {}",
                plural(meetings as u32, "meeting"),
                plural((s.recordings.len() - meetings) as u32, "capture")
            ),
            "newest first",
        ));
        for r in &s.recordings {
            self.recordings.append(&self.row(r, self.now()));
        }
    }

    fn render_transcripts(self: &Rc<Self>, s: &Snapshot) {
        let sig = format!(
            "{:?}|{:?}|{}",
            s.jobs,
            s.brief_jobs,
            Self::list_sig(s, usize::MAX)
        );
        if self.sigs.borrow()[5] == sig {
            return;
        }
        self.sigs.borrow_mut()[5] = sig;
        clear(&self.transcripts);
        let failed: Vec<&Job> = s
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Failed)
            .collect();
        let waiting: Vec<&Job> = s
            .jobs
            .iter()
            .filter(|j| j.state != JobState::Failed)
            .collect();
        let b_failed: Vec<&Job> = s
            .brief_jobs
            .iter()
            .filter(|j| j.state == JobState::Failed)
            .collect();
        let b_waiting: Vec<&Job> = s
            .brief_jobs
            .iter()
            .filter(|j| j.state != JobState::Failed)
            .collect();
        if !waiting.is_empty() {
            self.transcripts.append(&lab_row(
                "In the works",
                &plural(waiting.len() as u32, "meeting"),
            ));
            for j in waiting {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.add_css_class("row");
                row.append(&label(DOC, &["glyph", "caution"]));
                let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
                text.set_hexpand(true);
                text.append(&label(
                    &format!("Meeting \u{b7} {}", file_name(&j.dir)),
                    &["title"],
                ));
                let what = match (j.state, &j.behind) {
                    (JobState::Running, Some(b)) => format!("queued behind {b}"),
                    (JobState::Running, None) if j.total > 0 => {
                        format!("piece {} of {}", (j.done + 1).min(j.total), j.total)
                    }
                    (JobState::Running, None) => "starting".into(),
                    _ => "queued".into(),
                };
                text.append(&label(&what, &["dim", "small"]));
                row.append(&text);
                if j.state == JobState::Queued {
                    let b = button(CLOSE, "", &["flat-chip", "icon"]);
                    b.set_tooltip_text(Some("Take it off the queue"));
                    let dir = j.dir.clone();
                    self.bind(&b, move |d| d.ask(Request::Forget { dir: dir.clone() }));
                    row.append(&b);
                }
                self.transcripts.append(&row);
            }
        }
        if !failed.is_empty() {
            self.transcripts.append(&lab_row("Failed", ""));
            for j in failed {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.add_css_class("row");
                row.append(&label(DOC, &["glyph", "stop"]));
                let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
                text.set_hexpand(true);
                text.append(&label(
                    &format!("Meeting \u{b7} {}", file_name(&j.dir)),
                    &["title"],
                ));
                let e = wrapped(
                    j.error.as_deref().unwrap_or("failed"),
                    &["dim", "small"],
                    None,
                );
                text.append(&e);
                row.append(&text);
                let b = button(RETRY, "Retry", &["flat-chip"]);
                let dir = j.dir.clone();
                self.bind(&b, move |d| d.ask(Request::Queue { dir: dir.clone() }));
                row.append(&b);
                let b = button(CLOSE, "", &["flat-chip", "icon"]);
                b.set_tooltip_text(Some("Dismiss"));
                let dir = j.dir.clone();
                self.bind(&b, move |d| d.ask(Request::Forget { dir: dir.clone() }));
                row.append(&b);
                self.transcripts.append(&row);
            }
        }
        if !b_waiting.is_empty() {
            self.transcripts.append(&lab_row(
                "Briefs in progress",
                &plural(b_waiting.len() as u32, "meeting"),
            ));
            for j in b_waiting {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.add_css_class("row");
                row.append(&label(NOTE, &["glyph", "caution"]));
                let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
                text.set_hexpand(true);
                text.append(&label(
                    &format!("Brief \u{b7} {}", file_name(&j.dir)),
                    &["title"],
                ));
                let what = match (j.state, &j.behind) {
                    (JobState::Running, Some(b)) => format!("waiting for {b}"),
                    (JobState::Running, None) => "generating brief".into(),
                    _ => "queued".into(),
                };
                text.append(&label(&what, &["dim", "small"]));
                row.append(&text);
                if j.state == JobState::Queued {
                    let b = button(CLOSE, "", &["flat-chip", "icon"]);
                    b.set_tooltip_text(Some("Take brief off the queue"));
                    let dir = j.dir.clone();
                    self.bind(&b, move |d| {
                        d.ask(Request::ForgetBrief { dir: dir.clone() })
                    });
                    row.append(&b);
                }
                self.transcripts.append(&row);
            }
        }
        if !b_failed.is_empty() {
            self.transcripts.append(&lab_row("Failed briefs", ""));
            for j in b_failed {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.add_css_class("row");
                row.append(&label(NOTE, &["glyph", "stop"]));
                let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
                text.set_hexpand(true);
                text.append(&label(
                    &format!("Brief \u{b7} {}", file_name(&j.dir)),
                    &["title"],
                ));
                let e = wrapped(
                    j.error.as_deref().unwrap_or("failed"),
                    &["dim", "small"],
                    None,
                );
                text.append(&e);
                row.append(&text);
                let b = button(RETRY, "Retry brief", &["flat-chip"]);
                let dir = j.dir.clone();
                self.bind(&b, move |d| d.ask(Request::QueueBrief { dir: dir.clone() }));
                row.append(&b);
                let b = button(CLOSE, "", &["flat-chip", "icon"]);
                b.set_tooltip_text(Some("Dismiss"));
                let dir = j.dir.clone();
                self.bind(&b, move |d| {
                    d.ask(Request::ForgetBrief { dir: dir.clone() })
                });
                row.append(&b);
                self.transcripts.append(&row);
            }
        }
        let ready: Vec<&Recording> = s
            .recordings
            .iter()
            .filter(|r| r.kind == Kind::Meeting)
            .filter(|r| matches!(r.transcript, Transcript::Ready | Transcript::Missing))
            .collect();
        if !ready.is_empty() {
            self.transcripts.append(&lab_row(
                "Meetings",
                &format!(
                    "{} ready",
                    ready
                        .iter()
                        .filter(|r| r.transcript == Transcript::Ready)
                        .count()
                ),
            ));
            for r in ready {
                self.transcripts.append(&self.row(r, self.now()));
            }
        }
        if self.transcripts.first_child().is_none() {
            let c = card(None);
            let t = wrapped(
                "No meetings yet. When a meeting stops, its transcript is queued and shows up here.", &[], None);
            c.append(&t);
            self.transcripts.append(&c);
        }
    }

    /// One dictation as a row: what was said, when, how long, where, and
    /// Copy and Paste again.
    fn dictation_row(self: &Rc<Self>, e: &Dictated, now: f64, native: bool) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("row");
        row.append(&label(
            MIC,
            &["glyph", if e.delivered() { "kind" } else { "stop" }],
        ));
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        let said = if e.text.is_empty() {
            label("nothing heard", &["dim"])
        } else {
            let l = wrapped(&e.text, &["title"], Some(2));
            l.set_tooltip_text(Some(&e.text));
            l
        };
        text.append(&said);
        let mut sub = vec![when(e.started, now), length(e.length)];
        if let Some(app) = &e.app {
            sub.push(app.clone());
        }
        if e.corrected {
            sub.push("corrected".into());
        }
        let outcome = logbook_core::voxtype::outcome_words(&e.outcome);
        if !outcome.is_empty() {
            sub.push(outcome.into());
        }
        let sl = label(&sub.join(" \u{b7} "), &["dim", "small"]);
        sl.set_ellipsize(gtk::pango::EllipsizeMode::End);
        if let Some(err) = &e.error {
            sl.set_tooltip_text(Some(err));
        }
        text.append(&sl);
        row.append(&text);
        if !e.text.is_empty() {
            let b = button(COPY, "Copy", &["flat-chip"]);
            let id = e.id.clone();
            if native {
                self.bind(&b, move |d| d.ask(Request::DictateCopy { id: id.clone() }));
            } else {
                self.bind(&b, move |d| d.launch("voxtype", &["history", "copy", &id]));
            }
            row.append(&b);
            let b = button(KEYBOARD, "", &["flat-chip", "icon"]);
            b.set_tooltip_text(Some("Paste it again where you were"));
            let id = e.id.clone();
            if native {
                self.bind(&b, move |d| {
                    d.hide(Close::Asked);
                    let w = Rc::downgrade(d);
                    let id = id.clone();
                    glib::timeout_add_local_once(Duration::from_millis(350), move || {
                        if let Some(d) = w.upgrade() {
                            d.ask(Request::DictatePaste { id });
                        }
                    });
                });
            } else {
                self.bind(&b, move |d| {
                    // The drawer holds the keyboard: close it, and let voxtype
                    // wait for focus to go back before it types.
                    d.hide(Close::Asked);
                    d.launch("voxtype", &["history", "paste", &id, "--delay-ms", "350"]);
                });
            }
            row.append(&b);
        }
        row
    }

    fn render_dictations(self: &Rc<Self>, s: &Snapshot) {
        let h = &s.history;
        let t = logbook_core::now();
        let sig = format!(
            "{}:{}:{}:{}:{}:{}|{}",
            h.known,
            h.native,
            h.enabled,
            h.paused,
            h.count,
            h.retention_days,
            h.entries
                .iter()
                .map(|e| format!("{}:{}:{}:{}", e.id, e.text, e.corrected, when(e.started, t)))
                .collect::<Vec<_>>()
                .join("|")
        );
        if self.sigs.borrow()[6] == sig {
            return;
        }
        self.sigs.borrow_mut()[6] = sig;
        clear(&self.dictations);

        if !h.known {
            let c = card(None);
            let l = wrapped(
                if s.stt_backend.as_deref() == Some("voxtype") {
                    "voxtype is not answering. Dictation history needs voxtype 1.3 or newer."
                } else {
                    "No dictation history yet."
                },
                &[],
                None,
            );
            c.append(&l);
            self.dictations.append(&c);
            return;
        }
        let kept = if h.retention_days == 0 {
            "kept for good".to_string()
        } else {
            format!("kept {} days", h.retention_days)
        };
        if !h.enabled || h.paused {
            let c = card(None);
            c.append(&lab_row(
                "Dictation history",
                if h.enabled { "paused" } else { "off" },
            ));
            let l = wrapped(
                &if h.enabled {
                    "Paused: nothing you dictate is kept until you resume.".to_string()
                } else if h.native {
                    "Logbook is not keeping what you dictate. Turned on, every dictation lands here, failed and cancelled ones too.".to_string()
                } else {
                    format!(
                        "voxtype is not keeping what you dictate. Turned on, every dictation lands here, failed and cancelled ones too, {kept}."
                    )
                },
                &[],
                None,
            );
            c.append(&l);
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("actions");
            let b = if h.enabled {
                let b = button(RESUME, "Resume", &["primary"]);
                if h.native {
                    self.bind(&b, |d| d.ask(Request::DictateToggleHistory));
                } else {
                    self.bind(&b, |d| d.history_then_rescan(&["resume"]));
                }
                b
            } else {
                let b = button(MIC, "Turn on", &["primary"]);
                if h.native {
                    self.bind(&b, |d| d.ask(Request::DictateToggleHistory));
                } else {
                    self.bind(&b, |d| d.history_then_rescan(&["enable"]));
                }
                b
            };
            btns.append(&b);
            c.append(&btns);
            self.dictations.append(&c);
        }

        if h.entries.is_empty() {
            if h.keeping() {
                let c = card(None);
                let l = wrapped(
                    &if h.native {
                        "Nothing dictated yet. Each dictation lands here as Logbook finishes it."
                            .to_string()
                    } else {
                        format!(
                            "Nothing dictated yet. Each dictation lands here as voxtype types it, {kept}."
                        )
                    },
                    &[],
                    None,
                );
                c.append(&l);
                self.dictations.append(&c);
            }
        } else {
            let shown = h.entries.len() as u32;
            let right = if h.count > shown {
                format!("newest {shown}")
            } else {
                "newest first".into()
            };
            self.dictations.append(&lab_row(
                &format!("{} \u{b7} {kept}", plural(h.count.max(shown), "dictation")),
                &right,
            ));
            for e in &h.entries {
                self.dictations
                    .append(&self.dictation_row(e, self.now(), h.native));
            }
        }

        if h.enabled {
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("actions");
            if !h.native {
                let b = button(SEARCH, "Search and correct", &["flat-chip"]);
                b.set_tooltip_text(Some("voxtype's history window"));
                self.bind(&b, |d| {
                    d.hide(Close::Asked);
                    d.launch("voxtype", &["history", "view"]);
                });
                btns.append(&b);
            }
            if !h.paused {
                let b = button(PAUSE, "Pause", &["flat-chip"]);
                b.set_tooltip_text(Some("Keep nothing you dictate until you resume"));
                if h.native {
                    self.bind(&b, |d| d.ask(Request::DictateToggleHistory));
                } else {
                    self.bind(&b, |d| d.history_then_rescan(&["pause"]));
                }
                btns.append(&b);
            }
            if btns.first_child().is_some() {
                self.dictations.append(&btns);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logbook_core::model::{Meeting, MicUser, Screen};

    #[test]
    fn the_now_card_is_rebuilt_for_everything_it_shows() {
        let base = Snapshot {
            mic_known: true,
            ..Default::default()
        };
        let meeting = |m: Meeting| Snapshot {
            meeting: Some(m),
            ..base.clone()
        };
        let all = [
            base.clone(),
            Snapshot {
                mic_known: false,
                ..base.clone()
            },
            Snapshot {
                mic: vec![MicUser {
                    name: "chrome".into(),
                    ..Default::default()
                }],
                ..base.clone()
            },
            Snapshot {
                dictation: Dictation::Recording,
                ..base.clone()
            },
            Snapshot {
                screen: Some(Screen::default()),
                ..base.clone()
            },
            Snapshot {
                saving: vec![Screen::default()],
                ..base.clone()
            },
            meeting(Meeting::default()),
            meeting(Meeting {
                stopping: true,
                ..Default::default()
            }),
            meeting(Meeting {
                marks: vec![Mark::bare(3.0)],
                ..Default::default()
            }),
            meeting(Meeting {
                title: Some("Athena Cutover".into()),
                ..Default::default()
            }),
            meeting(Meeting {
                calendar_summary: Some("10:00-10:45 \u{b7} 4 people".into()),
                ..Default::default()
            }),
            Snapshot {
                screen: Some(Screen {
                    marks: vec![Mark::bare(5.0)],
                    ..Default::default()
                }),
                ..base.clone()
            },
        ];
        let sigs: std::collections::HashSet<String> = all.iter().map(live_sig).collect();
        assert_eq!(sigs.len(), all.len(), "{sigs:#?}");
        // The clock alone does not rebuild it.
        let later = Snapshot {
            now: 9.0,
            ..base.clone()
        };
        assert_eq!(live_sig(&base), live_sig(&later));
    }
}
