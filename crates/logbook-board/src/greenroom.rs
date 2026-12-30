//! The green room: a small window to look at yourself in before a call. The
//! camera, the mic's level, mute, the key lights, and Join.
//!
//! It is a process of its own (`logbook-board --greenroom`), beside the
//! resident drawer, and holds the camera only while it is open. Every way
//! out (Join, Esc, closing the window, SIGTERM) ends ffmpeg and waits until
//! it is reaped first, so the call finds the camera free.

use crate::feed::Feed;
use crate::meter::Meter;
use bar_anchor::boot;
use bar_anchor::keys::{self, NavKeys, Press};
use bar_anchor::kit;
use bar_anchor::widgets::{label, wrapped, Header, Notice, Status, Tone};
use gtk::prelude::*;
use gtk::{gdk, glib};
use logbook_core::config::Config;
use logbook_core::greenroom::{self as core, Lights, Opts};
use logbook_core::{paths, timetable};
use std::cell::{Cell, RefCell};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// The picture's size, in and out of ffmpeg.
const WIDTH: i32 = 640;
const HEIGHT: i32 = 360;
/// A tenth of a second of 16 kHz mono 16-bit samples: one bar of the meter.
const LEVEL_BYTES: usize = 3200;
/// How long the camera may take to let go before Join gives up on it.
const LET_GO: Duration = Duration::from_secs(3);
/// After ffmpeg is gone: a USB camera needs a moment between two streams.
const SETTLE: Duration = Duration::from_millis(250);
/// A camera that opened and shows nothing this long is worth a word.
const NO_PICTURE: Duration = Duration::from_secs(6);
/// The mic and the lights may change elsewhere while the window is open.
const LOOK_AGAIN: Duration = Duration::from_secs(3);
/// How long an opener has to fail before it is taken to have worked: a
/// browser hands the link over and exits, or stays.
const OPENER_GRACE: Duration = Duration::from_millis(400);

const CSS: &str = include_str!("style.css");

enum Msg {
    CameraEnded(String),
    Level(f64),
    MicEnded(String),
    /// What Points and Coupler say; `None` when there is nothing to toggle.
    Controls {
        muted: Option<bool>,
        lights: Option<Lights>,
    },
    Problem(String),
    /// Whether the camera let go, before the link is opened.
    LetGo(bool),
    Opened(Result<(), String>),
}

/// What the controls' thread is asked to do.
enum Ask {
    Mute(bool),
    Lights(bool),
}

struct Room {
    app: gtk::Application,
    window: gtk::ApplicationWindow,
    header: Header,
    notice: Notice,
    picture: gtk::Picture,
    /// Over the picture, while there is none.
    says: gtk::Label,
    meter: Meter,
    mute: gtk::Button,
    lights: gtk::Button,
    join: gtk::Button,
    muted: Cell<Option<bool>>,
    lit: Cell<Option<Lights>>,
    /// The camera first: it is what the call waits for.
    feeds: RefCell<Vec<Arc<Feed>>>,
    seen: Cell<bool>,
    joining: Cell<bool>,
    url: Option<String>,
    tx: async_channel::Sender<Msg>,
    ask: mpsc::Sender<Ask>,
}

fn camera_command(device: &Path) -> Command {
    let mut c = Command::new("ffmpeg");
    c.args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(["-fflags", "nobuffer", "-f", "v4l2", "-i"])
        .arg(device)
        // Mirrored, as every call app shows you to yourself.
        .args(["-an", "-vf"])
        .arg(format!(
            "fps=15,scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=decrease:flags=fast_bilinear,\
             pad={WIDTH}:{HEIGHT}:(ow-iw)/2:(oh-ih)/2,hflip"
        ))
        .args(["-pix_fmt", "rgb24", "-f", "rawvideo"])
        .args(["-flush_packets", "1", "pipe:1"]);
    c
}

/// The default input's samples. A level meter, and marked as one: the lamp
/// (and any mic watch) skips `stream.monitor` streams.
fn mic_command() -> Command {
    let mut c = Command::new("pw-record");
    c.args(["--rate", "16000", "--channels", "1", "--format", "s16"])
        .args(["--raw", "--latency", "50ms", "--properties"])
        .arg(r#"{ "stream.monitor": true, "media.name": "Green room level" }"#)
        .arg("-");
    c
}

/// One green room at a time: a second would find the camera busy, and it is
/// the one that knows the meeting. The older one is asked to close. The lock
/// lasts as long as the file is open.
fn claim() -> Option<std::fs::File> {
    let dir = paths::runtime_dir();
    std::fs::create_dir_all(&dir).ok()?;
    if paths::runtime_dir_problem(&dir).is_some() {
        return None;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(paths::greenroom_lock())
        .ok()?;
    let until = Instant::now() + LET_GO;
    let mut asked = None;
    while f.try_lock().is_err() {
        if Instant::now() > until {
            return None;
        }
        let mut pid = String::new();
        let _ = f.rewind();
        let _ = f.read_to_string(&mut pid);
        let pid = pid.trim().parse::<i32>().ok().filter(|p| *p > 1);
        // The holder's own, unless it has not written it yet: then it may
        // be anyone's by now, the resident drawer's too.
        let ours = |p: i32| {
            std::fs::read(format!("/proc/{p}/cmdline"))
                .is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == b"--greenroom"))
        };
        if let Some(p) = pid.filter(|p| asked != Some(*p) && ours(*p)) {
            // SAFETY: a plain signal.
            unsafe {
                libc::kill(p, libc::SIGTERM);
            }
            asked = Some(p);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let _ = f.set_len(0);
    let _ = f.rewind();
    let _ = write!(f, "{}", std::process::id());
    Some(f)
}

pub fn main(args: &[String]) -> glib::ExitCode {
    let opts = match Opts::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("logbook-board: {e}");
            return glib::ExitCode::FAILURE;
        }
    };
    let _lock = claim();
    let app = boot::application("io.github.nathanielinman.Logbook.GreenRoom");
    boot::on_activate_once(&app, move |app| open(app, opts));
    app.run_with_args::<&str>(&[])
}

fn open(app: &gtk::Application, opts: Opts) {
    let (cfg, problem) = Config::load();
    let (tx, rx) = async_channel::unbounded::<Msg>();
    // The window takes the newest picture and older ones are dropped, so
    // what it shows never falls behind.
    let (frames_tx, frames) = async_channel::bounded::<Vec<u8>>(1);
    let (ask, asks) = mpsc::channel();
    let room = Room::new(app, &cfg, &opts, tx.clone(), ask);
    if let Some(p) = problem {
        room.fail(&format!("Config problem, so it was not read: {p}"));
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || controls(&asks, &tx));
    }

    let device = opts
        .device
        .or_else(|| Some(cfg.greenroom.device.trim().to_string()).filter(|d| !d.is_empty()))
        .map(PathBuf::from)
        .or_else(core::find_camera);
    match device {
        None => room.no_picture("No camera found."),
        Some(d) => {
            let ended = tx.clone();
            room.feeds.borrow_mut().push(Arc::new(Feed::start(
                camera_command(&d),
                (WIDTH * HEIGHT * 3) as usize,
                move |f| {
                    let _ = frames_tx.force_send(f);
                },
                move |said| {
                    let _ = ended.send_blocking(Msg::CameraEnded(said));
                },
            )));
            let w = Rc::downgrade(&room);
            glib::timeout_add_local_once(NO_PICTURE, move || {
                if let Some(r) = w.upgrade().filter(|r| !r.seen.get()) {
                    r.no_picture("The camera is open and sends no picture.");
                }
            });
        }
    }
    let (level, ended) = (tx.clone(), tx);
    room.feeds.borrow_mut().push(Arc::new(Feed::start(
        mic_command(),
        LEVEL_BYTES,
        move |pcm| {
            let _ = level.send_blocking(Msg::Level(logbook_core::media::level(&pcm)));
        },
        move |said| {
            let _ = ended.send_blocking(Msg::MicEnded(said));
        },
    )));

    boot::on_terminate({
        let room = room.clone();
        move || room.leave()
    });
    let w = Rc::downgrade(&room);
    glib::spawn_future_local(async move {
        while let Ok(f) = frames.recv().await {
            let Some(r) = w.upgrade() else { return };
            r.show(f);
        }
    });
    room.window.present();
    boot::run_loop(rx, (), move |m| room.handle(m));
}

/// Asks Points and Coupler, and does what the buttons say, off the main
/// thread. What they say comes back after each, and every few seconds.
fn controls(asks: &mpsc::Receiver<Ask>, tx: &async_channel::Sender<Msg>) {
    let (points, coupler) = (paths::which("points"), paths::which("coupler"));
    let read = |program: &Option<PathBuf>, args: &[&str]| {
        let out = Command::new(program.as_ref()?)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let act = |program: &Option<PathBuf>, args: &[&str]| {
        let Some(p) = program else { return };
        let done = Command::new(p).args(args).stdin(Stdio::null()).output();
        let said = match done {
            Ok(o) if o.status.success() => return,
            Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
            Err(e) => format!("cannot run {}: {e}", p.display()),
        };
        let _ = tx.send_blocking(Msg::Problem(said));
    };
    loop {
        let now = Msg::Controls {
            muted: read(&points, &["ls", "--json"]).and_then(|s| core::mic_muted(&s)),
            lights: read(&coupler, &["status", "--json"]).and_then(|s| core::lights(&s)),
        };
        if tx.send_blocking(now).is_err() {
            return;
        }
        let word = |on| if on { "on" } else { "off" };
        match asks.recv_timeout(LOOK_AGAIN) {
            Ok(Ask::Mute(on)) => act(&points, &["mute", word(on), "--input", "--quiet"]),
            Ok(Ask::Lights(on)) => act(&coupler, &["light", word(on)]),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Opens the call. Timetable does it when the link is in its agenda, with
/// the browser profile and the workspace meetings go to; else the desktop's
/// own opener. The link is one argument, never a shell's.
fn open_link(url: &str) -> Result<(), String> {
    if timetable::join(url) {
        return Ok(());
    }
    let mut c = Command::new("xdg-open");
    c.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe. The browser it may become stays
    // when this window's process ends.
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = c.spawn().map_err(|e| format!("cannot run xdg-open: {e}"))?;
    let until = Instant::now() + OPENER_GRACE;
    while Instant::now() < until {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(s)) => return Err(format!("xdg-open did not open the link: {s}")),
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    Ok(())
}

fn action(text: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::with_label(text);
    b.set_tooltip_text(Some(tip));
    b.set_focus_on_click(false);
    b
}

impl Room {
    fn new(
        app: &gtk::Application,
        cfg: &Config,
        opts: &Opts,
        tx: async_channel::Sender<Msg>,
        ask: mpsc::Sender<Ask>,
    ) -> Rc<Room> {
        let header = Header::new("GREEN ROOM");
        header.set_sub(opts.meeting.as_deref().unwrap_or("Before the call"));
        header.sub.set_tooltip_text(opts.meeting.as_deref());
        let notice = Notice::new();

        let picture = gtk::Picture::new();
        picture.set_content_fit(gtk::ContentFit::Contain);
        let says = wrapped("Opening the camera\u{2026}", &["dim"], None);
        says.set_justify(gtk::Justification::Center);
        says.set_halign(gtk::Align::Center);
        says.set_valign(gtk::Align::Center);
        let view = gtk::Overlay::new();
        view.add_css_class("camera");
        view.set_overflow(gtk::Overflow::Hidden);
        // An overlay's size is its child's, so the first picture does not
        // resize the window.
        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.set_size_request(WIDTH * 2 / 3, HEIGHT * 2 / 3);
        view.set_child(Some(&frame));
        view.add_overlay(&picture);
        view.add_overlay(&says);

        let meter = Meter::new();
        meter.area.remove_css_class("stop");
        meter.area.add_css_class("go");
        meter.area.set_hexpand(true);
        let level = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        level.append(&label("MIC", &["t-label"]));
        level.append(&meter.area);

        let mute = action("Mute", "Mute or unmute the mic (m)");
        let lights = action("Lights on", "Turn the key lights on or off (l)");
        let join = action("Join call", "Let go of the camera and open the call (j)");
        join.add_css_class("primary");
        join.set_visible(opts.join_url.is_some());
        let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        btns.add_css_class("actions");
        for b in [&join, &mute, &lights] {
            btns.append(b);
        }
        // Until Points and Coupler have answered.
        header.set_tone(Status::Idle, "checking");
        mute.set_sensitive(false);
        lights.set_sensitive(false);

        let mut hints = vec![("m", "mute"), ("l", "lights")];
        if opts.join_url.is_some() {
            hints.insert(0, ("j", "join"));
        }
        hints.push(("Esc", "close"));

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 12);
        panel.add_css_class("panel");
        panel.add_css_class("greenroom");
        panel.append(&header.root);
        panel.append(notice.widget());
        panel.append(&view);
        panel.append(&level);
        panel.append(&btns);
        panel.append(&kit::footer_hints(&hints));

        // Not resizable: tiling compositors float a window of one size.
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Green room")
            .resizable(false)
            .decorated(false)
            .child(&panel)
            .build();
        bar_anchor::look::install(&window, "logbook", CSS, Some(paths::style_file()));
        bar_anchor::look::set_font(cfg.theme.font.as_deref());

        let room = Rc::new(Room {
            app: app.clone(),
            window,
            header,
            notice,
            picture,
            says,
            meter,
            mute,
            lights,
            join,
            muted: Cell::new(None),
            lit: Cell::new(None),
            feeds: RefCell::new(vec![]),
            seen: Cell::new(false),
            joining: Cell::new(false),
            url: opts.join_url.clone(),
            tx,
            ask,
        });
        room.connect();
        room
    }

    fn connect(self: &Rc<Self>) {
        let bind = |b: &gtk::Button, f: fn(&Rc<Room>)| {
            let w = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(r) = w.upgrade() {
                    f(&r);
                }
            });
        };
        bind(&self.mute, |r| r.toggle_mute());
        bind(&self.lights, |r| r.toggle_lights());
        bind(&self.join, |r| r.join());
        let w = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(r) = w.upgrade() {
                r.leave();
            }
            glib::Propagation::Proceed
        });
        let w = Rc::downgrade(self);
        keys::attach(&self.window, move |p| match w.upgrade() {
            Some(r) => r.key(p),
            None => glib::Propagation::Proceed,
        });
    }

    fn key(self: &Rc<Self>, p: Press) -> glib::Propagation {
        if p.nav(NavKeys::default()) == Some(keys::Nav::Close) {
            self.leave();
            return glib::Propagation::Stop;
        }
        match p.letter() {
            Some('m') => self.toggle_mute(),
            Some('l') => self.toggle_lights(),
            Some('j') => self.join(),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn toggle_mute(&self) {
        if let Some(m) = self.muted.get() {
            self.notice.set_standing(None);
            let _ = self.ask.send(Ask::Mute(!m));
        }
    }

    fn toggle_lights(&self) {
        if let Some(l) = self.lit.get().filter(|l| l.reachable > 0) {
            self.notice.set_standing(None);
            let _ = self.ask.send(Ask::Lights(!l.on));
        }
    }

    fn fail(&self, text: &str) {
        self.notice.set_standing(Some((text, Tone::Error)));
        self.fit();
    }

    /// A window of one size keeps the one it opened with: has it measured
    /// again after something came or went.
    fn fit(&self) {
        self.window.set_default_size(-1, -1);
        self.window.queue_resize();
    }

    fn no_picture(&self, why: &str) {
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.says.set_text(why);
        self.says.set_visible(true);
    }

    fn show(&self, frame: Vec<u8>) {
        // One already on its way when the camera was let go.
        if self.joining.get() {
            return;
        }
        let texture = gdk::MemoryTexture::new(
            WIDTH,
            HEIGHT,
            gdk::MemoryFormat::R8g8b8,
            &glib::Bytes::from_owned(frame),
            WIDTH as usize * 3,
        );
        self.picture.set_paintable(Some(&texture));
        self.seen.set(true);
        self.says.set_visible(false);
    }

    fn handle(self: &Rc<Self>, m: Msg) {
        match m {
            Msg::CameraEnded(said) => {
                self.seen.set(true);
                self.no_picture(&core::camera_problem(&said));
            }
            Msg::Level(v) => self.meter.push(v),
            Msg::MicEnded(said) => {
                self.meter.clear();
                let last = said.lines().rev().map(str::trim).find(|l| !l.is_empty());
                let last = last.unwrap_or("pw-record ended");
                self.fail(&format!("No mic level: {last}"));
            }
            Msg::Controls { muted, lights } => self.set_controls(muted, lights),
            Msg::Problem(e) => self.fail(&e),
            Msg::LetGo(true) => {
                self.feeds.borrow_mut().clear();
                // Gone before the call's window comes, which takes the focus.
                self.window.set_visible(false);
                let (tx, url) = (self.tx.clone(), self.url.clone().unwrap_or_default());
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(Msg::Opened(open_link(&url)));
                });
            }
            Msg::LetGo(false) => {
                self.joining.set(false);
                self.join.set_sensitive(true);
                self.no_picture("");
                self.fail("The camera has not let go yet. Join again to try once more.");
            }
            Msg::Opened(Ok(())) => self.leave(),
            Msg::Opened(Err(e)) => {
                self.joining.set(false);
                self.join.set_sensitive(true);
                self.no_picture("The camera is off.");
                self.fail(&e);
                self.window.present();
            }
        }
    }

    fn set_controls(&self, muted: Option<bool>, lights: Option<Lights>) {
        self.muted.set(muted);
        self.lit.set(lights);
        self.mute.set_visible(muted.is_some());
        self.mute.set_sensitive(true);
        self.mute.set_label(if muted == Some(true) {
            "Unmute"
        } else {
            "Mute"
        });
        match muted {
            Some(true) => self.header.set_tone(Status::Stop, "muted"),
            Some(false) => self.header.set_tone(Status::Go, "mic on"),
            None => self.header.set_tone(Status::Idle, ""),
        }
        self.lights.set_visible(lights.is_some());
        let l = lights.unwrap_or_default();
        self.lights.set_sensitive(l.reachable > 0);
        self.lights.set_label(if l.reachable == 0 {
            "Lights unreachable"
        } else if l.on {
            "Lights off"
        } else {
            "Lights on"
        });
        self.fit();
    }

    /// Lets go of the camera, waits until it has, then opens the call.
    fn join(self: &Rc<Self>) {
        if self.url.is_none() || self.joining.replace(true) {
            return;
        }
        self.seen.set(true);
        self.join.set_sensitive(false);
        self.notice.set_standing(None);
        self.no_picture("Joining\u{2026}");
        let (tx, feeds) = (self.tx.clone(), self.feeds.borrow().clone());
        std::thread::spawn(move || {
            let gone = let_go(&feeds, LET_GO);
            if gone {
                std::thread::sleep(SETTLE);
            }
            let _ = tx.send_blocking(Msg::LetGo(gone));
        });
    }

    /// Ends the children, then the program.
    fn leave(&self) {
        let_go(&self.feeds.borrow(), LET_GO);
        self.app.quit();
    }
}

/// Stops every feed, together rather than one after the other. True once
/// none is left.
fn let_go(feeds: &[Arc<Feed>], most: Duration) -> bool {
    for f in feeds {
        f.stop(Duration::ZERO);
    }
    let until = Instant::now() + most;
    feeds
        .iter()
        .all(|f| f.stop(until.saturating_duration_since(Instant::now())))
}
