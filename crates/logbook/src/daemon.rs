//! The daemon: owns the recorders, follows PipeWire and voxtype, keeps the
//! transcript queue, serves the socket, feeds the bar module, and starts the
//! drawer the first time it is asked for.
//!
//! Recorders are children in their own process groups (see `proc`), so a
//! stop ends everything they started, and a daemon that dies takes them
//! with it. On Windows and macOS the daemon records meetings itself (see
//! `capture`). What is recording lives in `$XDG_RUNTIME_DIR/logbook/live.json`,
//! which a reboot clears; a daemon that finds one from a crashed daemon ends
//! its groups and finishes its meeting.
//!
//! Nothing here polls for state. The clock ticks once a second only while
//! something records, Switchyard is asked how a transcript is doing only
//! while one is out with it, and the config is watched (on Windows and
//! macOS its time is looked at instead).
//!
//! A recording is over when its recorder is: until then it stays in the
//! state, the lamp and `live.json`, so nothing says the mic is closed while
//! it is open, and a crash while stopping is cleaned up like any other.

use crate::capture::Recorder;
use crate::dnd::Dnd;
use crate::proc::{self, Owned, Sig};
use crate::queue::{Ended, Queue, Saw};
use anyhow::{anyhow, Result};
use logbook_core::config::{Config, TimetableConfig};
use logbook_core::dictation::{self, DictationEntry};
use logbook_core::library::{Mark, MarkKind};
use logbook_core::model::{
    self, BriefState, Dictation, History, Job, JobKind, JobState, Kind, Meeting, MicUser,
    Recording, Screen, ScreenPhase, Snapshot, Transcript,
};
use logbook_core::protocol::{Event, Reply, Request, SubKind, What, MAX_COPY_BYTES};
use logbook_core::transport::{Listener, Stream};
use logbook_core::{library, media, now, paths, time, timetable, yard, Anchor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often the config file is looked at where it is not watched.
const CONFIG_EVERY: Duration = Duration::from_secs(2);
/// How often Switchyard is asked about a transcript it holds.
const YARD_EVERY: Duration = Duration::from_secs(3);
/// How soon a Switchyard that did not answer is asked again.
const YARD_SILENT: f64 = 30.0;
/// A recorder that dies sooner than this after starting has failed.
const QUICK_DEATH: Duration = Duration::from_secs(3);
/// How long to wait before each next try, after a recorder that failed. One
/// more failure than this stops the meeting: PipeWire restarting should not
/// end it, and a mic that is not there should not look recorded for long.
const RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// A recorder whose file has not grown for this long records nothing.
const SILENT: Duration = Duration::from_secs(5);
/// How long voxtype may hold the mic without saying it listens before it
/// counts as an app like any other: it opens the mic just before it says so.
const VOX_GRACE: Duration = Duration::from_secs(1);
/// How often, and how many times, to try to give back do not disturb when
/// the notification daemon does not answer.
const DND_RETRY: Duration = Duration::from_secs(10);
const DND_TRIES: u32 = 6;
/// Less audio than this is no recording.
const HEARD: f64 = 0.5;
/// How long a shutdown waits for recorders other threads are stopping.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(12);

struct MeetingRun {
    info: Meeting,
    /// The input, as it was when the meeting started: a config saved since
    /// does not move a meeting to another mic.
    source: String,
    /// `None` while it is being stopped, and between one that died and the
    /// next.
    rec: Option<Box<dyn Recorder>>,
    /// The recorder's process, until it has ended.
    pid: Option<i32>,
    chunk_started: Instant,
    /// The next chunk's recorder is being started.
    rotating: bool,
    /// Recorders in a row that failed.
    deaths: u32,
    /// Next chunks in a row that did not start while the one before records
    /// on. They end no meeting, but each try waits longer.
    misses: u32,
    /// When to try again after one did.
    retry_at: Option<Instant>,
    /// The problem shown is about this meeting's recorder, and goes when a
    /// recorder works again.
    trouble: bool,
    growth: Growth,
}

/// Whether the chunk being written grows.
struct Growth {
    path: String,
    size: u64,
    since: Instant,
    /// It has not, and the user was told.
    silent: bool,
}

impl Growth {
    fn new(path: &str) -> Growth {
        Growth {
            path: path.into(),
            size: 0,
            since: Instant::now(),
            silent: false,
        }
    }

    /// Takes the chunk's size. True once, when it has not grown for long
    /// enough.
    fn went_silent(&mut self, path: &str, size: u64, now: Instant) -> bool {
        if self.path != path || self.size != size {
            self.path = path.into();
            self.size = size;
            self.since = now;
            self.silent = false;
            return false;
        }
        !std::mem::replace(&mut self.silent, now.duration_since(self.since) >= SILENT)
            && self.silent
    }
}

/// What a problem is about. Each is cleared by its own part of Logbook: a
/// dictation that starts says nothing about a meeting that records nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum About {
    Meeting,
    Screen,
    Dictation,
    Dnd,
}

#[derive(Default)]
struct Problems(BTreeMap<About, String>);

impl Problems {
    fn set(&mut self, about: About, what: impl Into<String>) {
        self.0.insert(about, what.into());
    }

    fn clear(&mut self, about: About) {
        self.0.remove(&about);
    }

    fn get(&self, about: About) -> Option<&String> {
        self.0.get(&about)
    }

    /// All of them in one line.
    fn said(&self) -> Option<String> {
        let all: Vec<&str> = self.0.values().map(String::as_str).collect();
        (!all.is_empty()).then(|| all.join(" \u{b7} "))
    }
}

struct ScreenRun {
    info: Screen,
    /// `None` while it is being stopped.
    rec: Option<Owned>,
    pid: i32,
    backend_name: &'static str,
}

struct DictateRun {
    run_id: u64,
    wav_path: PathBuf,
    started: f64,
    rec: Option<Box<dyn Recorder>>,
    pid: Option<i32>,
    stopping: bool,
    cancelled: bool,
}

struct DictateTranscribe {
    run_id: u64,
    started: f64,
    wav_path: PathBuf,
    stt_pgid: Option<i32>,
    cancel: Arc<AtomicBool>,
    delivering: bool,
}

/// A capture in its loudness pass.
struct SaveRun {
    info: Screen,
    pgid: Option<i32>,
}

/// What `live.json` holds: enough for a new daemon to clean up after a
/// crashed one.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
struct Live {
    meeting: Option<String>,
    meeting_pgid: Option<i32>,
    screen: Option<String>,
    screen_pgid: Option<i32>,
    dictate_pgid: Option<i32>,
    dictate_wav: Option<String>,
    transcribe_pgid: Option<i32>,
    brief_pgid: Option<i32>,
    /// Chunk recorders being stopped, and loudness passes.
    other_pgids: Vec<i32>,
    /// Captures in their loudness pass.
    saving: Vec<String>,
    dnd_held: bool,
    /// Whose do not disturb that is; before 0.9 it was always swaync's.
    dnd_via: Option<Dnd>,
    /// When each group's leader started, so a pid the system gave to another
    /// program since is left alone.
    began: BTreeMap<i32, u64>,
}

impl Live {
    fn pgids(&self) -> Vec<i32> {
        [
            self.meeting_pgid,
            self.screen_pgid,
            self.dictate_pgid,
            self.transcribe_pgid,
            self.brief_pgid,
        ]
        .into_iter()
        .flatten()
        .chain(self.other_pgids.iter().copied())
        .collect()
    }

    /// Whether `pgid` may still be the group this was written about.
    fn ours(&self, pgid: i32) -> bool {
        match (self.began.get(&pgid), proc::started(pgid)) {
            (Some(then), Some(now)) => *then == now,
            _ => true,
        }
    }
}

struct State {
    cfg: Config,
    cfg_error: Option<String>,
    meeting: Option<MeetingRun>,
    /// A meeting's first recorder is being started.
    starting: bool,
    screen: Option<ScreenRun>,
    saving: Vec<SaveRun>,
    /// The last chunks' recorders, while they close their files.
    retiring: Vec<i32>,
    /// Recorders being started or stopped off the lock; a shutdown waits
    /// for them.
    inflight: usize,
    /// The daemon is shutting down: nothing starts any more.
    closing: bool,
    dictation: Dictation,
    vox_dictation: Dictation,
    /// Active native dictation phase (Recording or Transcribing); never
    /// overwritten by `voxwatch`.
    native_dictation: Option<Dictation>,
    dictate_run: Option<DictateRun>,
    dictate_transcribing: Option<DictateTranscribe>,
    dictate_seq: u64,
    dictate_starting: bool,
    stt_backend: Option<String>,
    dictate_history_enabled: bool,
    dictate_history_paused: bool,
    mic: Vec<MicUser>,
    mic_known: bool,
    /// Since when voxtype has had the mic without saying it listens.
    vox_since: Option<Instant>,
    queue: Queue,
    /// A transcript run without Switchyard, and which run it is.
    direct: Option<(u64, Owned)>,
    brief_queue: Queue,
    /// A brief run without Switchyard, and which run it is.
    brief_direct: Option<(u64, Owned)>,
    recordings: Vec<Recording>,
    /// voxtype's dictation history, as it last answered.
    history: History,
    dnd_held: bool,
    /// Whose it is while held.
    dnd_via: Option<Dnd>,
    /// When to try again to give it back, and how often that failed.
    dnd_retry: Option<Instant>,
    dnd_tries: u32,
    problems: Problems,
    snap: Snapshot,
    levels: Vec<f64>,
    bar_line: String,
    bar_seq: u64,
    snap_seq: u64,
    pending: Option<Event>,
    board_started: Option<Instant>,
    visible: bool,
    /// Our recorders' pids, for telling our streams from others'.
    our_pids: Vec<u32>,
    graph: Option<crate::micwatch::Seen>,
}

#[derive(Default)]
struct Outbox {
    boards: Vec<Sub>,
    bars: Vec<Sub>,
    next_id: u64,
    bar_seq: u64,
    snap_seq: u64,
}

/// Somebody who asked to be told.
struct Sub {
    id: u64,
    to: Stream,
}

impl Outbox {
    /// Adds a subscriber, and says which it is for [`Outbox::drop_sub`].
    fn add(&mut self, kind: SubKind, to: Stream) -> u64 {
        self.next_id += 1;
        let sub = Sub {
            id: self.next_id,
            to,
        };
        match kind {
            SubKind::Board => self.boards.push(sub),
            SubKind::Bar => self.bars.push(sub),
        }
        self.next_id
    }

    fn drop_sub(&mut self, id: u64) {
        self.boards.retain(|s| s.id != id);
        self.bars.retain(|s| s.id != id);
    }
}

pub struct Daemon {
    state: Mutex<State>,
    cv: Condvar,
    /// Serializes subscriber writes and keeps broadcasts outside `state`.
    /// Lock order: `outbox` may acquire `state`, never the reverse.
    outbox: Mutex<Outbox>,
    /// Cached WAV header for periodic bar level sampling outside `state`.
    wav_cache: Mutex<Option<logbook_core::media::WavCache>>,
    /// Serializes do not disturb changes, which run outside the state lock.
    dnd: Mutex<()>,
    /// Held from reading a `meta.json` to writing it, so nobody writes back
    /// what somebody else changed meanwhile. Taken before `state`.
    meta: Mutex<()>,
    /// Serializes history reads, so a slow one never lands after a newer
    /// one, and scans of the recordings the same way.
    history_scan: Mutex<()>,
    library_scan: Mutex<library::ScanCache>,
    /// True while voxtype's history inotify watch is active.
    history_watched: AtomicBool,
    /// Held while Switchyard is asked about a transcript or brief.
    looking: Mutex<()>,
    looking_brief: Mutex<()>,
    #[cfg(target_os = "linux")]
    clipboard: crate::clipboard::Clipboard,
}

type Shared = Arc<Daemon>;

impl Daemon {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn send_line(s: &mut Stream, line: &str) -> bool {
    s.write_all(line.as_bytes())
        .and_then(|_| s.write_all(b"\n"))
        .and_then(|_| s.flush())
        .is_ok()
}

fn broadcast(subs: &mut Vec<Sub>, line: &str) -> usize {
    subs.retain_mut(|s| {
        let ok = send_line(&mut s.to, line);
        if !ok {
            // The thread that reads from it has it open too.
            let _ = s.to.shutdown(std::net::Shutdown::Both);
        }
        ok
    });
    subs.len()
}

fn event_line(e: &Event) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

/// When the config file was last changed, where it is not watched.
#[cfg(not(target_os = "linux"))]
fn config_mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(paths::config_file())
        .and_then(|m| m.modified())
        .ok()
}

fn notify(title: &str, body: &str, icon: &str) {
    crate::notify::send(title, body, icon);
}

fn effective_dictation(st: &State) -> Dictation {
    if let Some(active) = st.native_dictation {
        active
    } else if st.stt_backend.as_deref() == Some("voxtype") {
        st.vox_dictation
    } else if st.stt_backend.is_some() {
        Dictation::Idle
    } else {
        Dictation::Stopped
    }
}

fn sync_dictation(st: &mut State) -> bool {
    let next = effective_dictation(st);
    let changed = st.dictation != next;
    st.dictation = next;
    changed
}

fn dictate_history_prefs_file() -> PathBuf {
    paths::state_dir().join("dictate-history.json")
}

fn load_dictate_history_prefs(config_enabled: bool, cfg_had_error: bool) -> (bool, bool) {
    #[derive(Deserialize)]
    struct Prefs {
        config_enabled: bool,
        enabled: bool,
        paused: bool,
    }
    std::fs::read_to_string(dictate_history_prefs_file())
        .ok()
        .and_then(|s| serde_json::from_str::<Prefs>(&s).ok())
        .filter(|p| cfg_had_error || p.config_enabled == config_enabled)
        .map_or((config_enabled, false), |p| (p.enabled, p.paused))
}

fn save_dictate_history_prefs(config_enabled: bool, enabled: bool, paused: bool) {
    let path = dictate_history_prefs_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let body = serde_json::json!({
        "config_enabled": config_enabled,
        "enabled": enabled,
        "paused": paused,
    })
    .to_string();
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Writes the current effective dictation state while the state lock is held,
/// so a late worker can never overwrite a newer `recording` state.
fn write_dictation_state(st: &State) {
    let word = match st.dictation {
        Dictation::Recording => "recording\n",
        Dictation::Transcribing => "transcribing\n",
        Dictation::Idle | Dictation::Stopped => "idle\n",
    };
    let path = paths::dictation_state_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, word).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Puts text on the clipboard. `private` asks clipboard histories not to keep
/// it: what is dictated is on its way to an app, and Logbook has a history of
/// its own that can be paused.
fn deliver_clipboard(d: &Shared, text: &str, private: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        match d.clipboard.set(text.as_bytes().to_vec(), private) {
            Ok(()) => Ok(()),
            Err(e) => {
                if paths::which("wl-copy").is_some() {
                    log!("native clipboard failed ({e}); falling back to wl-copy");
                    return crate::cli::to_clipboard_tool(text.as_bytes(), private);
                }
                Err(anyhow!("clipboard unavailable: {e}"))
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = d;
        crate::cli::to_clipboard_tool(text.as_bytes(), private)
    }
}

// ---------------------------------------------------------------- snapshot

fn transcript_state(jobs: &[Job], r: &Recording) -> Transcript {
    if r.kind != Kind::Meeting {
        return Transcript::None;
    }
    match jobs.iter().find(|j| j.dir == r.path) {
        Some(j) => match j.state {
            JobState::Queued => Transcript::Queued,
            JobState::Running => Transcript::Running,
            JobState::Failed => Transcript::Failed,
        },
        None => r.transcript,
    }
}

fn brief_state(jobs: &[Job], r: &Recording) -> BriefState {
    if r.kind != Kind::Meeting {
        return BriefState::None;
    }
    match jobs.iter().find(|j| j.dir == r.path) {
        Some(j) => match j.state {
            JobState::Queued => BriefState::Queued,
            JobState::Running => BriefState::Running,
            JobState::Failed => BriefState::Failed,
        },
        None => r.brief,
    }
}

fn update_bar_line(st: &mut State) {
    let bar =
        serde_json::to_string(&crate::bar::line(&st.snap, &st.cfg, &st.levels)).unwrap_or_default();
    if bar != st.bar_line {
        st.bar_line = bar;
        st.bar_seq = st.bar_seq.wrapping_add(1);
    }
}

/// Recomputes the snapshot and bar line in memory without disk or socket I/O.
/// Call [`flush`] (or [`flush_levels`]) after dropping the state lock.
fn refresh(st: &mut State) {
    let t = now();
    let mut recordings = st.recordings.clone();
    for r in &mut recordings {
        r.transcript = transcript_state(st.queue.jobs(), r);
        r.brief = brief_state(st.brief_queue.jobs(), r);
    }
    let mut snap = Snapshot {
        version: env!("CARGO_PKG_VERSION").into(),
        now: t,
        lamp: Default::default(),
        meeting: st.meeting.as_ref().map(|m| m.info.clone()),
        screen: st.screen.as_ref().map(|s| s.info.clone()),
        saving: st.saving.iter().map(|s| s.info.clone()).collect(),
        dictation: st.dictation,
        mic: st.mic.clone(),
        mic_known: st.mic_known,
        mic_unwatched: !st.cfg.mic.watch,
        jobs: st.queue.jobs().to_vec(),
        brief_jobs: st.brief_queue.jobs().to_vec(),
        recordings,
        history: st.history.clone(),
        stt_backend: st.stt_backend.clone(),
        default_sink: crate::micwatch::default_sink(),
        dnd_held: st.dnd_held,
        config_error: st.cfg_error.clone(),
        problem: st.problems.said(),
    };
    snap.lamp = model::lamp(&snap);
    if listening_to(st).is_none() {
        st.levels.clear();
    }
    if !st.snap.same_but_for_now(&snap) {
        st.snap_seq = st.snap_seq.wrapping_add(1);
    }
    st.snap = snap;
    update_bar_line(st);
}

/// The file whose sound the bar's meter shows: the meeting's, else the
/// dictation's.
fn listening_to(st: &State) -> Option<String> {
    match (&st.meeting, &st.dictate_run) {
        (Some(m), _) => Some(m.info.chunk_path.clone()),
        (None, Some(r)) => Some(r.wav_path.display().to_string()),
        _ => None,
    }
}

fn flush_inner(d: &Shared, sample_levels: bool) {
    let mut out = d.outbox.lock().unwrap_or_else(|e| e.into_inner());
    let sampled = if sample_levels {
        let (chunk, want_levels) = {
            let st = d.lock();
            (listening_to(&st), !out.bars.is_empty())
        };
        match (chunk, want_levels) {
            (Some(path), true) => {
                let mut cache = d.wav_cache.lock().unwrap_or_else(|e| e.into_inner());
                let lv =
                    logbook_core::media::tail_levels_cached(Path::new(&path), &mut cache, 5, 0.25);
                Some((path, lv))
            }
            (None, _) => {
                *d.wav_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
                None
            }
            _ => None,
        }
    } else {
        None
    };
    let (bar_send, snap_send) = {
        let mut st = d.lock();
        if let Some((path, lv)) = sampled {
            if listening_to(&st).is_some_and(|p| p == path) {
                st.levels = lv;
                update_bar_line(&mut st);
            }
        }
        let bar_send = if st.bar_seq != out.bar_seq && !st.bar_line.is_empty() {
            out.bar_seq = st.bar_seq;
            Some(st.bar_line.clone())
        } else {
            None
        };
        let snap_send = if st.snap_seq != out.snap_seq && !out.boards.is_empty() {
            out.snap_seq = st.snap_seq;
            Some(event_line(&Event::Snapshot {
                snapshot: Box::new(st.snap.clone()),
            }))
        } else {
            None
        };
        (bar_send, snap_send)
    };
    if let Some(bar) = bar_send {
        broadcast(&mut out.bars, &bar);
    }
    if let Some(ev) = snap_send {
        broadcast(&mut out.boards, &ev);
    }
}

fn flush(d: &Shared) {
    flush_inner(d, false);
}

fn flush_levels(d: &Shared) {
    flush_inner(d, true);
}

fn should_rescan_history(watched: bool, known: bool) -> bool {
    !(watched && known)
}

fn write_live(st: &State) {
    let mut other = st.retiring.clone();
    other.extend(st.saving.iter().filter_map(|s| s.pgid));
    if let Some(pgid) = st.dictate_transcribing.as_ref().and_then(|t| t.stt_pgid) {
        other.push(pgid);
    }
    let mut live = Live {
        meeting: st.meeting.as_ref().map(|m| m.info.dir.clone()),
        meeting_pgid: st.meeting.as_ref().and_then(|m| m.pid),
        screen: st.screen.as_ref().map(|s| s.info.path.clone()),
        screen_pgid: st.screen.as_ref().map(|s| s.pid),
        dictate_pgid: st.dictate_run.as_ref().and_then(|r| r.pid),
        dictate_wav: st
            .dictate_run
            .as_ref()
            .map(|r| r.wav_path.display().to_string())
            .or_else(|| {
                st.dictate_transcribing
                    .as_ref()
                    .map(|t| t.wav_path.display().to_string())
            }),
        transcribe_pgid: st.direct.as_ref().map(|(_, r)| r.pid()),
        brief_pgid: st.brief_direct.as_ref().map(|(_, r)| r.pid()),
        other_pgids: other,
        saving: st.saving.iter().map(|s| s.info.path.clone()).collect(),
        dnd_held: st.dnd_held,
        dnd_via: st.dnd_via,
        began: BTreeMap::new(),
    };
    live.began = live
        .pgids()
        .into_iter()
        .filter_map(|p| Some((p, proc::started(p)?)))
        .collect();
    let path = paths::live_file();
    if live == Live::default() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_string(&live).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

fn update_pids(st: &mut State) {
    let mut v: Vec<u32> = st.retiring.iter().map(|p| *p as u32).collect();
    v.extend(
        st.meeting
            .as_ref()
            .and_then(|m| m.pid)
            .into_iter()
            .chain(st.dictate_run.as_ref().and_then(|r| r.pid))
            .chain(st.screen.as_ref().map(|s| s.pid))
            .map(|p| p as u32),
    );
    st.our_pids = v;
    recompute_mic(st);
}

/// Works out who has the mic. A voxtype stream is dictation while voxtype
/// says it listens or types, and for a moment around that; held longer, it
/// is an app on the mic. The ticker comes back when that moment is over.
fn recompute_mic(st: &mut State) {
    // Not asked is as unknown as not answered.
    let Some(g) = st.graph.as_ref().filter(|_| st.cfg.mic.watch) else {
        st.mic.clear();
        st.mic_known = false;
        st.vox_since = None;
        return;
    };
    st.mic_known = true;
    let says = matches!(st.dictation, Dictation::Recording | Dictation::Transcribing);
    let users = |dictating: bool| {
        crate::micwatch::users(g, &st.our_pids, dictating, |b, a| st.cfg.ignored(b, a))
    };
    let mic = users(says);
    if says || !logbook_core::mic::has_voxtype(&mic) {
        st.vox_since = None;
        st.mic = mic;
        return;
    }
    let since = *st.vox_since.get_or_insert_with(Instant::now);
    st.mic = if since.elapsed() < VOX_GRACE {
        users(true)
    } else {
        mic
    };
}

/// When the ticker should work out the mic again.
fn vox_due(st: &State) -> Option<Instant> {
    let shown = st.mic.iter().any(|u| u.dictation);
    st.vox_since.filter(|_| shown).map(|t| t + VOX_GRACE)
}

/// Whether a job's transcript was written after it was queued.
fn made(j: &Job) -> bool {
    library::transcribed_since(Path::new(&j.dir), j.queued_at)
}

/// Whether a job's brief was written after it was queued.
fn brief_made(j: &Job) -> bool {
    library::written_since(&Path::new(&j.dir).join(library::BRIEF), j.queued_at)
}

/// Lists the recordings on disk again, off the lock.
fn rescan(d: &Shared) {
    let d = d.clone();
    std::thread::spawn(move || {
        let mut cache = d.library_scan.lock().unwrap_or_else(|e| e.into_inner());
        let (meetings, screens, limit, skip) = {
            let st = d.lock();
            let mut skip = vec![];
            if let Some(m) = &st.meeting {
                skip.push(m.info.dir.clone());
            }
            if let Some(s) = &st.screen {
                skip.push(s.info.path.clone());
            }
            skip.extend(st.saving.iter().map(|s| s.info.path.clone()));
            (
                st.cfg.meeting_dir(),
                st.cfg.screen_dir(),
                st.cfg.drawer.recent.max(1),
                skip,
            )
        };
        let skip: Vec<&str> = skip.iter().map(String::as_str).collect();
        let list = cache.scan(&meetings, &screens, limit, &skip);
        drop(cache);
        // Jobs whose transcript or brief was made by a worker nobody heard from.
        let (waiting, brief_waiting) = {
            let st = d.lock();
            (st.queue.jobs().to_vec(), st.brief_queue.jobs().to_vec())
        };
        let made: Vec<String> = waiting.into_iter().filter(made).map(|j| j.dir).collect();
        let b_made: Vec<String> = brief_waiting
            .into_iter()
            .filter(brief_made)
            .map(|j| j.dir)
            .collect();
        let mut st = d.lock();
        st.recordings = list;
        if st.queue.settle(|j| made.contains(&j.dir) && self::made(j)) {
            save_queue(&st);
        }
        if st
            .brief_queue
            .settle(|j| b_made.contains(&j.dir) && self::brief_made(j))
        {
            save_brief_queue(&st);
        }
        refresh(&mut st);
        drop(st);
        flush(&d);
    });
}

/// How long `voxtype history list` may take; it reads a week of day files
/// and gunzips older ones only as far as it needs.
const HISTORY_WAIT: Duration = Duration::from_secs(10);

/// Refreshes dictation history off the lock: uses `voxtype history list --json`
/// when the resolved STT backend is voxtype on Linux, otherwise reads Logbook's
/// native JSONL history file on all platforms.
fn rescan_history(d: &Shared) {
    let d = d.clone();
    std::thread::spawn(move || {
        let _g = d.history_scan.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, enabled, paused, limit) = {
            let st = d.lock();
            (
                st.cfg.clone(),
                st.dictate_history_enabled,
                st.dictate_history_paused,
                st.cfg.drawer.recent.max(1),
            )
        };
        let use_voxtype = cfg!(target_os = "linux")
            && matches!(
                crate::stt::resolve_backend(&cfg),
                crate::stt::ResolvedStt::Voxtype
            );
        let history = if use_voxtype {
            let limit_s = limit.to_string();
            let got = proc::output(
                "voxtype",
                &["history", "list", "--json", "-n", &limit_s],
                HISTORY_WAIT,
            )
            .and_then(|out| logbook_core::voxtype::history(&out));
            match got {
                Some(h) => h,
                None if paths::which("voxtype").is_some() => return,
                None => History::default(),
            }
        } else {
            let file = paths::dictation_history_file();
            let days = cfg.dictate.retention_days;
            if days > 0 {
                if let Err(e) = dictation::prune(&file, now() - f64::from(days) * 86_400.0) {
                    log!("cannot drop old dictations: {e}");
                }
            }
            dictation::load_history(&file, enabled, paused, limit, days)
        };
        let mut st = d.lock();
        if st.history != history {
            st.history = history;
            refresh(&mut st);
            drop(st);
            flush(&d);
        }
    });
}

// ---------------------------------------------------------- do not disturb

/// Holds do not disturb on while a recording that wants it runs, and gives
/// it back after. Do not disturb that was already on is left alone.
fn sync_dnd(d: &Shared) {
    let _g = d.dnd.lock().unwrap_or_else(|e| e.into_inner());
    let (want, held, via) = {
        let st = d.lock();
        let want = !st.closing
            && ((st.meeting.is_some() && st.cfg.meeting.dnd)
                || (st.screen.is_some() && st.cfg.screen.dnd));
        (want, st.dnd_held, st.dnd_via)
    };
    if want && !held {
        // On already is not Logbook's to turn off.
        let Some((via, false)) = Dnd::find() else {
            return;
        };
        if via.set(true) {
            let mut st = d.lock();
            st.dnd_held = true;
            st.dnd_via = Some(via);
            st.problems.clear(About::Dnd);
            st.dnd_tries = 0;
            write_live(&st);
            refresh(&mut st);
            drop(st);
            flush(d);
        }
    } else if !want && held {
        let via = via.unwrap_or(Dnd::Swaync);
        let off = via.set(false);
        let mut st = d.lock();
        st.dnd_tries += 1;
        if off || st.dnd_tries >= DND_TRIES {
            st.dnd_held = false;
            st.dnd_via = None;
            if !off {
                let e = format!(
                    "{} does not answer, so do not disturb may still be on",
                    via.name()
                );
                st.problems.set(About::Dnd, e);
            }
        } else {
            st.dnd_retry = Some(Instant::now() + DND_RETRY);
        }
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
        drop(st);
        flush(d);
    }
}

// ------------------------------------------------------------------ meeting

/// A new folder for a meeting starting at `t`, and the time its name says:
/// the next second when this one's is taken (a quick restart, or the hour
/// that comes twice).
fn meeting_folder(parent: &Path, t: f64) -> Result<(PathBuf, f64)> {
    std::fs::create_dir_all(parent)
        .map_err(|e| anyhow!("cannot create {}: {e}", parent.display()))?;
    for i in 0..60 {
        let t = t + f64::from(i);
        let dir = parent.join(time::meeting_name(t));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok((dir, t)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(anyhow!("cannot create {}: {e}", dir.display())),
        }
    }
    Err(anyhow!("cannot name a folder in {}", parent.display()))
}

fn start_meeting(d: &Shared) -> Result<String> {
    let cfg = {
        let mut st = d.lock();
        if st.closing {
            return Err(anyhow!("the daemon is stopping"));
        }
        if let Some(m) = &st.meeting {
            if m.info.stopping {
                return Err(anyhow!("the last meeting is still closing its file"));
            }
            return Ok("already recording a meeting".into());
        }
        if st.starting {
            return Ok("already starting a meeting".into());
        }
        st.starting = true;
        st.inflight += 1;
        st.cfg.clone()
    };
    let source = cfg.meeting.source.clone();
    let opened = meeting_folder(&cfg.meeting_dir(), now()).and_then(|(dir, t)| {
        let chunk = dir.join(time::chunk_name(1, t));
        match crate::capture::start(&source, &chunk) {
            Ok(rec) => Ok((dir, t, chunk, rec)),
            Err(e) => {
                // Only if nothing was written.
                let _ = std::fs::remove_dir(&dir);
                Err(e)
            }
        }
    });
    let started = {
        let mut st = d.lock();
        st.starting = false;
        let r = opened.map(|(dir, t, chunk, rec)| {
            let chunk = chunk.display().to_string();
            let source_label = if source.is_empty() {
                "default input".into()
            } else {
                source.clone()
            };
            st.meeting = Some(MeetingRun {
                info: Meeting {
                    dir: dir.display().to_string(),
                    started: t,
                    chunk: 1,
                    chunk_path: chunk.clone(),
                    marks: vec![],
                    title: None,
                    calendar_summary: None,
                    source: source_label.clone(),
                    stopping: false,
                },
                source,
                pid: rec.pid(),
                rec: Some(rec),
                chunk_started: Instant::now(),
                rotating: false,
                deaths: 0,
                misses: 0,
                retry_at: None,
                trouble: false,
                growth: Growth::new(&chunk),
            });
            st.problems.clear(About::Meeting);
            (dir, t, source_label)
        });
        // A shutdown that began meanwhile waits for this and stops it.
        st.inflight -= 1;
        update_pids(&mut st);
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
        r
    };
    flush(d);
    let (dir, t, source_label) = started?;
    sync_dnd(d);
    let d_meta = d.clone();
    let tt_cfg = cfg.timetable.clone();
    std::thread::spawn(move || lookup_timetable_meta(d_meta, dir, t, tt_cfg, source_label));
    Ok("recording a meeting".into())
}

/// Persists base `meta.json` and, when enabled, matches an overlapping
/// Timetable event over its local socket.
fn lookup_timetable_meta(
    d: Shared,
    dir: PathBuf,
    started: f64,
    tt_cfg: TimetableConfig,
    source_label: String,
) {
    // Asked first: an answer can take seconds, and a title typed or a meeting
    // stopped meanwhile must not be written over.
    let event = tt_cfg
        .enabled
        .then(timetable::snapshot)
        .flatten()
        .and_then(|s| timetable::match_event(&s.events, started, tt_cfg.match_window_mins));
    let _g = d.meta.lock().unwrap_or_else(|e| e.into_inner());
    let mut meta = library::read_meta(&dir).unwrap_or_default();
    if meta.started_at.is_none() {
        meta.started_at = Some(time::iso8601(started));
    }
    if meta.source.is_none() {
        meta.source = Some(source_label);
    }
    let mut summary = None;
    if let Some(ev) = event {
        let cal = timetable::to_calendar_meta(&ev);
        if meta.title.as_deref().is_none_or(|s| s.trim().is_empty()) && !ev.title.trim().is_empty()
        {
            meta.title = Some(ev.title.trim().to_string());
        }
        summary = Some(timetable::summary_line(&ev));
        meta.calendar = Some(cal);
    }
    if let Err(e) = library::write_meta(&dir, &meta) {
        log!("cannot write meta.json for {}: {e}", dir.display());
        return;
    }
    let dir_s = dir.display().to_string();
    let mut st = d.lock();
    if let Some(m) = st.meeting.as_mut().filter(|m| m.info.dir == dir_s) {
        if m.info.title.is_none() {
            m.info.title = meta.title;
        }
        m.info.calendar_summary = summary;
        write_live(&st);
        refresh(&mut st);
        drop(st);
        flush(&d);
    }
}

/// Starts the next chunk, then stops the one before, so no audio falls in
/// between. Off the lock, on a thread of its own: opening a device can take
/// seconds.
fn rotate(d: &Shared, st: &mut State) {
    if st.closing {
        return;
    }
    let Some(m) = st
        .meeting
        .as_mut()
        .filter(|m| !m.rotating && !m.info.stopping)
    else {
        return;
    };
    m.rotating = true;
    m.retry_at = None;
    let n = m.info.chunk + 1;
    let dir = m.info.dir.clone();
    let source = m.source.clone();
    st.inflight += 1;
    let d = d.clone();
    std::thread::spawn(move || {
        let path = Path::new(&dir).join(time::chunk_name(n, now()));
        let next = crate::capture::start(&source, &path);
        let mut old = None;
        let mut unwanted = None;
        {
            let mut guard = d.lock();
            let st = &mut *guard;
            // The meeting cannot go away meanwhile: a stop waits for this.
            if let Some(m) = st.meeting.as_mut() {
                match next {
                    Ok(rec) if m.info.stopping || st.closing => unwanted = Some(rec),
                    Ok(rec) => {
                        let pid = std::mem::replace(&mut m.pid, rec.pid());
                        old = m.rec.replace(rec).map(|r| (r, pid));
                        st.retiring.extend(old.iter().filter_map(|(_, pid)| *pid));
                        m.misses = 0;
                        m.info.chunk = n;
                        m.info.chunk_path = path.display().to_string();
                        m.chunk_started = Instant::now();
                    }
                    Err(e) => {
                        st.problems.set(About::Meeting, format!("{e:#}"));
                        m.trouble = true;
                        // The recorder it was to replace may be fine: then
                        // this is tried again, and ends no meeting.
                        m.misses += 1;
                        if m.rec.is_none() {
                            m.deaths += 1;
                        }
                        m.retry_at = Some(Instant::now() + wait_after(m.deaths.max(m.misses)));
                    }
                }
            }
            if unwanted.is_none() {
                if let Some(m) = st.meeting.as_mut() {
                    m.rotating = false;
                }
            }
            update_pids(st);
            write_live(st);
            refresh(st);
            d.cv.notify_all();
        }
        flush(&d);
        let retired = old.as_ref().and_then(|(_, pid)| *pid);
        if let Some((mut rec, _)) = old {
            rec.stop();
        }
        if let Some(mut rec) = unwanted {
            rec.stop();
        }
        let mut st = d.lock();
        if let Some(m) = st.meeting.as_mut().filter(|m| m.info.dir == dir) {
            m.rotating = false;
        }
        st.retiring.retain(|p| Some(*p) != retired);
        st.inflight -= 1;
        update_pids(&mut st);
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
        drop(st);
        flush(&d);
    });
}

/// How long to wait before the next try after `deaths` failures in a row.
fn wait_after(deaths: u32) -> Duration {
    match deaths {
        0 => Duration::ZERO,
        n => RETRIES[(n as usize - 1).min(RETRIES.len() - 1)],
    }
}

/// How a meeting ended.
struct Stopped {
    dir: String,
    chunks: u32,
    length: f64,
}

/// Stops the meeting's recorder and then, with its file closed, ends the
/// meeting and queues its transcript in one step: whenever the daemon dies,
/// either `live.json` or the queue has the meeting. `None` when none records
/// or another thread is stopping it.
fn end_meeting(d: &Shared) -> Option<Stopped> {
    let (dir, rec) = {
        let mut st = d.lock();
        let m = st.meeting.as_mut().filter(|m| !m.info.stopping)?;
        m.info.stopping = true;
        st.inflight += 1;
        refresh(&mut st);
        // A chunk being started sees the stop and gives its recorder up.
        while st.meeting.as_ref().is_some_and(|m| m.rotating) {
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        let m = st.meeting.as_mut()?;
        (m.info.dir.clone(), m.rec.take())
    };
    flush(d);
    if let Some(mut rec) = rec {
        rec.stop();
    }
    let p = Path::new(&dir);
    {
        let _g = d.meta.lock().unwrap_or_else(|e| e.into_inner());
        let mut meta = library::read_meta(p).unwrap_or_default();
        meta.ended_at = Some(time::iso8601(now()));
        let _ = library::write_meta(p, &meta);
    }
    let (chunks, length) = library::meeting(p)
        .map(|r| (r.chunks, r.length))
        .unwrap_or((0, 0.0));
    let mut st = d.lock();
    if st.cfg.meeting.transcribe && length >= HEARD {
        st.queue.enqueue(&dir, now());
        save_queue(&st);
    }
    st.meeting = None;
    st.inflight -= 1;
    update_pids(&mut st);
    write_live(&st);
    refresh(&mut st);
    d.cv.notify_all();
    drop(st);
    *d.wav_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    flush(d);
    Some(Stopped {
        dir,
        chunks,
        length,
    })
}

/// Stops the meeting, because the user said so or because of `why`.
fn stop_meeting(d: &Shared, why: Option<String>) -> Option<String> {
    {
        let mut st = d.lock();
        // One that is just starting is stopped once it has.
        while st.starting {
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if st.meeting.as_ref()?.info.stopping {
            return Some("the meeting is already stopping".into());
        }
        if let Some(why) = &why {
            st.problems.set(About::Meeting, why.clone());
        }
    }
    let s = end_meeting(d)?;
    sync_dnd(d);
    let body = format!(
        "{} \u{b7} {} chunk{} \u{b7} {}",
        time::length(s.length),
        s.chunks,
        if s.chunks == 1 { "" } else { "s" },
        paths::tilde(Path::new(&s.dir))
    );
    match why {
        None if s.length >= HEARD => notify("Meeting saved", &body, "audio-input-microphone"),
        None => notify(
            "Nothing was recorded",
            &format!(
                "The meeting has no audio \u{b7} {}",
                paths::tilde(Path::new(&s.dir))
            ),
            "dialog-error",
        ),
        Some(why) => notify(
            "Meeting recording failed",
            &format!("{why} \u{b7} kept {body}"),
            "dialog-error",
        ),
    }
    rescan(d);
    pump(d);
    Some("meeting stopped".into())
}

/// Marks this moment (or a frozen `at` offset) in the active meeting and/or
/// screen capture. Meeting offsets are seconds of audio so a suspend or clock
/// step does not move them; screen capture offsets are seconds since start.
fn mark(
    d: &Shared,
    note: Option<String>,
    kind: Option<MarkKind>,
    at_override: Option<f64>,
) -> Result<String> {
    let note = note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let kind = kind.unwrap_or_default();
    let (meeting_dir, screen_only) = {
        let st = d.lock();
        match &st.meeting {
            Some(m) if !m.info.stopping => (Some(m.info.dir.clone()), false),
            _ if st.screen.as_ref().is_some_and(|s| s.rec.is_some()) => (None, true),
            _ => return Err(anyhow!("no meeting or screen capture is recording")),
        }
    };
    let push_mark = |marks: &mut Vec<Mark>, at: f64| -> (usize, String) {
        let next_n = marks.len() + 1;
        let id = format!("m{next_n}");
        marks.push(Mark {
            id: Some(id.clone()),
            at,
            created_at: Some(time::iso8601(now())),
            kind,
            note: note.clone(),
        });
        marks.sort_by(|a, b| a.at.total_cmp(&b.at));
        let n = marks
            .iter()
            .position(|x| x.id.as_deref() == Some(id.as_str()))
            .map(|i| i + 1)
            .unwrap_or(marks.len());
        (n, id)
    };
    if screen_only {
        let mut st = d.lock();
        let Some(s) = st.screen.as_mut().filter(|s| s.rec.is_some()) else {
            return Err(anyhow!("no meeting or screen capture is recording"));
        };
        let at = match at_override {
            Some(t) if t.is_finite() && t >= 0.0 => t,
            _ => (now() - s.info.started).max(0.0),
        };
        let mut marks = s.info.marks.clone();
        let (n, _) = push_mark(&mut marks, at);
        library::write_screen_marks(Path::new(&s.info.path), &marks)?;
        s.info.marks = marks;
        refresh(&mut st);
        drop(st);
        flush(d);
        let mut msg = format!("mark {n} at {}", time::clock(at));
        if kind != MarkKind::Mark {
            msg.push_str(&format!(" [{}]", kind.as_str()));
        }
        if let Some(txt) = note {
            msg.push_str(&format!(": {txt}"));
        }
        return Ok(msg);
    }
    let dir = meeting_dir.unwrap();
    let at = match at_override {
        Some(t) if t.is_finite() && t >= 0.0 => t,
        _ => library::audio_secs(Path::new(&dir)),
    };
    let mut st = d.lock();
    let Some(m) = st
        .meeting
        .as_mut()
        .filter(|m| m.info.dir == dir && !m.info.stopping)
    else {
        return Err(anyhow!("no meeting is recording"));
    };
    let mut marks = m.info.marks.clone();
    let (n, _) = push_mark(&mut marks, at);
    library::write_marks(Path::new(&dir), &marks)?;
    m.info.marks = marks;
    if at_override.is_none() {
        if let Some(s) = st.screen.as_mut().filter(|s| s.rec.is_some()) {
            let sat = (now() - s.info.started).max(0.0);
            let mut smarks = s.info.marks.clone();
            push_mark(&mut smarks, sat);
            match library::write_screen_marks(Path::new(&s.info.path), &smarks) {
                Ok(()) => s.info.marks = smarks,
                Err(e) => log!("cannot write screen marks for {}: {e}", s.info.path),
            }
        }
    }
    refresh(&mut st);
    drop(st);
    flush(d);
    let mut msg = format!("mark {n} at {}", time::clock(at));
    if kind != MarkKind::Mark {
        msg.push_str(&format!(" [{}]", kind.as_str()));
    }
    if let Some(txt) = note {
        msg.push_str(&format!(": {txt}"));
    }
    Ok(msg)
}

/// Freezes the active meeting's audio offset and asks `logbook-board` to open
/// the anchored quick-note popover.
fn prompt_mark(d: &Shared, anchor: Option<Anchor>) -> Result<()> {
    let dir = match &d.lock().meeting {
        Some(m) if !m.info.stopping => m.info.dir.clone(),
        _ => return Err(anyhow!("no meeting is recording")),
    };
    let at = library::audio_secs(Path::new(&dir));
    let st = d.lock();
    if !st
        .meeting
        .as_ref()
        .is_some_and(|m| m.info.dir == dir && !m.info.stopping)
    {
        return Err(anyhow!("no meeting is recording"));
    }
    drop(st);
    to_board(d, Event::PromptMark { anchor, at });
    Ok(())
}

/// Resolves an optional `dir` argument to a meeting folder, defaulting to the
/// active meeting.
fn target_meeting_dir(d: &Shared, dir: Option<String>) -> Result<PathBuf> {
    match dir {
        Some(s) => {
            let p = paths::expand(&s);
            Ok(p.canonicalize().unwrap_or(p))
        }
        None => match &d.lock().meeting {
            Some(m) => Ok(PathBuf::from(&m.info.dir)),
            None => Err(anyhow!("no meeting is recording; pass --dir <folder>")),
        },
    }
}

/// Edits an existing mark (1-based `index`) on the live meeting or on disk,
/// re-rendering `transcript.md` if `segments.json` exists.
fn edit_mark(
    d: &Shared,
    dir: Option<String>,
    index: usize,
    note: Option<String>,
    kind: Option<MarkKind>,
) -> Result<String> {
    if index == 0 {
        return Err(anyhow!("mark index starts at 1"));
    }
    let path = target_meeting_dir(d, dir)?;
    let is_live = d
        .lock()
        .meeting
        .as_ref()
        .is_some_and(|m| paths::same(Path::new(&m.info.dir), &path));
    if is_live {
        let mut st = d.lock();
        let Some(m) = st
            .meeting
            .as_mut()
            .filter(|m| paths::same(Path::new(&m.info.dir), &path))
        else {
            return Err(anyhow!("meeting is no longer recording"));
        };
        let mut marks = m.info.marks.clone();
        let Some(entry) = marks.get_mut(index - 1) else {
            return Err(anyhow!("mark {index} not found ({} total)", marks.len()));
        };
        if let Some(n) = note {
            let t = n.trim().to_string();
            entry.note = (!t.is_empty()).then_some(t);
        }
        if let Some(k) = kind {
            entry.kind = k;
        }
        library::write_marks(&path, &marks)?;
        m.info.marks = marks;
        refresh(&mut st);
        drop(st);
        flush(d);
        return Ok(format!("updated mark {index}"));
    }
    let mut marks = library::read_marks(&path);
    let Some(entry) = marks.get_mut(index - 1) else {
        return Err(anyhow!("mark {index} not found ({} total)", marks.len()));
    };
    if let Some(n) = note {
        let t = n.trim().to_string();
        entry.note = (!t.is_empty()).then_some(t);
    }
    if let Some(k) = kind {
        entry.kind = k;
    }
    library::write_marks(&path, &marks)?;
    let rerendered = crate::transcribe::rerender(&path)?;
    rescan(d);
    if rerendered {
        Ok(format!(
            "updated mark {index} and re-rendered transcript.md"
        ))
    } else {
        Ok(format!("updated mark {index}"))
    }
}

/// Overrides the meeting title in `meta.json` (and active snapshot),
/// re-rendering `transcript.md` if `segments.json` exists.
fn set_title(d: &Shared, dir: Option<String>, title: String) -> Result<String> {
    let clean = title.trim().to_string();
    if clean.is_empty() {
        return Err(anyhow!("title cannot be empty"));
    }
    let path = target_meeting_dir(d, dir)?;
    {
        let _g = d.meta.lock().unwrap_or_else(|e| e.into_inner());
        let mut meta = library::read_meta(&path).unwrap_or_default();
        meta.title = Some(clean.clone());
        library::write_meta(&path, &meta)?;
    }
    let is_live = {
        let mut st = d.lock();
        if let Some(m) = st
            .meeting
            .as_mut()
            .filter(|m| paths::same(Path::new(&m.info.dir), &path))
        {
            m.info.title = Some(clean.clone());
            refresh(&mut st);
            true
        } else {
            false
        }
    };
    if is_live {
        flush(d);
        return Ok(format!("title set to {clean}"));
    }
    let rerendered = crate::transcribe::rerender(&path)?;
    rescan(d);
    if rerendered {
        Ok(format!(
            "title set to {clean} and re-rendered transcript.md"
        ))
    } else {
        Ok(format!("title set to {clean}"))
    }
}

// ------------------------------------------------------------------- screen

fn audio_source(cfg: &Config) -> Option<String> {
    match cfg.screen.audio.trim() {
        "none" | "" => None,
        "monitor" => crate::micwatch::default_sink()
            .or_else(|| {
                paths::which("pactl")?;
                proc::output("pactl", &["get-default-sink"], Duration::from_secs(3))
            })
            .map(|s| format!("{}.monitor", s.trim()))
            .filter(|s| s != ".monitor"),
        other => Some(other.to_string()),
    }
}

fn start_screen(d: &Shared, geometry: Option<String>) -> Result<String> {
    let geometry = geometry
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty());
    let cfg = d.lock().cfg.clone();
    let audio = match crate::screen::resolve(&cfg) {
        Ok(crate::screen::ScreenBackend::GpuScreenRecorder) => None,
        _ => audio_source(&cfg),
    };
    {
        let mut st = d.lock();
        if st.closing {
            return Err(anyhow!("the daemon is stopping"));
        }
        if let Some(s) = &st.screen {
            if s.rec.is_none() {
                return Err(anyhow!("the last capture is still closing its file"));
            }
            return Ok("already recording the screen".into());
        }
        let dir = st.cfg.screen_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow!("cannot create {}: {e}", dir.display()))?;
        let t = now();
        let path = dir.join(time::screen_name(t));
        let (backend, rec) =
            crate::screen::start(&cfg, geometry.as_deref(), audio.as_deref(), &path)?;
        st.screen = Some(ScreenRun {
            info: Screen {
                path: path.display().to_string(),
                started: t,
                phase: ScreenPhase::Recording,
                geometry: geometry.unwrap_or_else(|| "desktop".into()),
                marks: vec![],
                processing_since: None,
            },
            pid: rec.pid(),
            rec: Some(rec),
            backend_name: backend.name(),
        });
        st.problems.clear(About::Screen);
        update_pids(&mut st);
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
    }
    flush(d);
    sync_dnd(d);
    Ok("recording the screen".into())
}

/// Stops the screen recorder and moves the capture on to its loudness pass.
/// `None` when no capture records.
fn end_screen(d: &Shared, grace: Duration) -> Option<Result<(Screen, &'static str), String>> {
    let (mut rec, backend_name) = {
        let mut st = d.lock();
        let s = st.screen.as_mut()?;
        let Some(rec) = s.rec.take() else {
            return Some(Err("the screen capture is already stopping".into()));
        };
        let backend_name = s.backend_name;
        st.inflight += 1;
        (rec, backend_name)
    };
    // Recorders write the MP4 index on SIGINT; give them time.
    rec.stop(Sig::Int, grace);
    drop(rec);
    let mut st = d.lock();
    let ended = st.screen.take().map(|s| {
        let info = Screen {
            phase: ScreenPhase::Processing,
            processing_since: Some(now()),
            ..s.info
        };
        st.saving.push(SaveRun {
            info: info.clone(),
            pgid: None,
        });
        (info, backend_name)
    });
    st.inflight -= 1;
    update_pids(&mut st);
    write_live(&st);
    refresh(&mut st);
    d.cv.notify_all();
    drop(st);
    flush(d);
    ended.map(Ok)
}

/// The length of a capture that can be played. A recorder that failed can
/// leave a file with nothing in it, or one it never finished. A fragmented
/// MP4 says 0 seconds in its header, so one with that and a lot in it plays.
fn plays(path: &Path) -> Option<f64> {
    let full = || std::fs::metadata(path).is_ok_and(|m| m.len() > 64 * 1024);
    media::read_mp4(path).filter(|len| *len > 0.0 || full())
}

/// Stops the screen recorder, then runs the loudness pass (if ffmpeg is
/// installed) with the lamp amber. The next capture can start meanwhile.
/// `died` is a recorder that ended by itself.
fn stop_screen(d: &Shared, died: bool) -> Option<String> {
    let (info, backend_name) = match end_screen(d, Duration::from_secs(10))? {
        Ok(i) => i,
        Err(said) => return Some(said),
    };
    sync_dnd(d);
    let d2 = d.clone();
    std::thread::spawn(move || {
        let path = Path::new(&info.path);
        let failed = if plays(path).is_some() {
            None
        } else if path.exists() {
            Some(format!(
                "{backend_name} left a file that does not play \u{b7} {}",
                paths::tilde(path)
            ))
        } else {
            Some(format!("{backend_name} wrote no file"))
        };
        let loudnorm = d2.lock().cfg.screen.loudnorm;
        if loudnorm && failed.is_none() {
            if paths::which("ffmpeg").is_none() {
                log!(
                    "ffmpeg not found; skipping loudness pass for {}",
                    path.display()
                );
            } else if let Err(e) = normalize(&d2, path) {
                d2.lock()
                    .problems
                    .set(About::Screen, format!("loudness pass: {e:#}"));
            }
        }
        {
            let mut st = d2.lock();
            st.saving.retain(|s| s.info.path != info.path);
            if let Some(e) = &failed {
                st.problems.set(About::Screen, e.clone());
            } else if died {
                let e = format!("{backend_name} stopped by itself; the capture ends there");
                st.problems.set(About::Screen, e);
            }
            write_live(&st);
            refresh(&mut st);
            drop(st);
            flush(&d2);
        }
        match failed {
            Some(e) => notify("Screen recording failed", &e, "dialog-error"),
            None => {
                let len = plays(path).map(time::length).unwrap_or_default();
                let body = format!("{len} \u{b7} {}", paths::tilde(path));
                if died {
                    notify("Screen recording ended early", &body, "dialog-warning");
                } else {
                    notify("Screen recording saved", &body, "video-x-generic");
                }
            }
        }
        rescan(&d2);
    });
    Some("screen recording stopped".into())
}

/// Where the loudness pass writes, beside the capture.
fn normalized(path: &Path) -> PathBuf {
    path.with_extension("normalized.mp4")
}

/// `ffmpeg -af loudnorm -c:v copy`, written beside the capture and moved
/// over it when it worked.
fn normalize(d: &Shared, path: &Path) -> Result<()> {
    let tmp = normalized(path);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-y", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-af", "loudnorm", "-c:v", "copy"])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut job = proc::spawn(cmd, Sig::Term)?;
    {
        let mut st = d.lock();
        if let Some(s) = st
            .saving
            .iter_mut()
            .find(|s| Path::new(&s.info.path) == path)
        {
            s.pgid = Some(job.pid());
        }
        write_live(&st);
    }
    // It runs many times faster than the capture did.
    let length = logbook_core::media::read_mp4(path).unwrap_or(0.0);
    let status = job.wait_within(Duration::from_secs(60 + length.clamp(0.0, 86_400.0) as u64));
    let result = match status {
        Some(s) if s.success() && tmp.exists() => {
            std::fs::rename(&tmp, path)?;
            return Ok(());
        }
        Some(s) => Err(anyhow!("ffmpeg exited with {s}")),
        None => {
            job.stop(Sig::Term, Duration::from_secs(2));
            Err(anyhow!("ffmpeg did not finish; the capture is as recorded"))
        }
    };
    let _ = std::fs::remove_file(&tmp);
    result
}

// ---------------------------------------------------------------- dictation

fn dictation_is_voxtype(cfg: &Config) -> bool {
    cfg!(target_os = "linux")
        && matches!(
            crate::stt::resolve_backend(cfg),
            crate::stt::ResolvedStt::Voxtype
        )
}

fn run_voxtype(args: &[&str]) -> Result<String> {
    let status = proc::command("voxtype")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| anyhow!("cannot run voxtype: {e}"))?;
    if !status.success() {
        return Err(anyhow!("voxtype {} exited with {status}", args.join(" ")));
    }
    Ok(String::new())
}

fn dictate_wav_path(run_id: u64) -> PathBuf {
    paths::runtime_dir().join(format!("dictate-{run_id}.wav"))
}

fn paste_text_for_app(d: &Shared, cfg: &Config, text: &str, app: Option<&str>) -> Result<()> {
    deliver_clipboard(d, text, true)?;
    #[cfg(target_os = "linux")]
    {
        let terminal =
            app.is_some_and(|a| crate::paste::is_terminal_class(a, &cfg.dictate.terminal_classes));
        crate::paste::paste_chord(terminal)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cfg, app);
        Ok(())
    }
}

fn dictate_start(d: &Shared) -> Result<String> {
    let (cfg, run_id, wav_path) = {
        let mut st = d.lock();
        if st.closing {
            return Err(anyhow!("the daemon is stopping"));
        }
        if dictation_is_voxtype(&st.cfg) && st.dictate_run.is_none() {
            drop(st);
            return run_voxtype(&["record", "start"])
                .map(|_| "dictation started".into())
                .map_err(|e| {
                    notify("Dictation", &format!("{e:#}"), "dialog-error");
                    e
                });
        }
        if let crate::stt::ResolvedStt::Unavailable(why) = crate::stt::resolve_backend(&st.cfg) {
            drop(st);
            notify("Dictation", &why, "dialog-error");
            return Err(anyhow!("no STT backend: {why}"));
        }
        if let Some(r) = &st.dictate_run {
            if r.stopping {
                return Err(anyhow!("dictation is still stopping"));
            }
            return Ok("already dictating".into());
        }
        if st.native_dictation == Some(Dictation::Transcribing) {
            let msg = "still transcribing the last dictation";
            notify("Dictation", msg, "dialog-warning");
            return Err(anyhow!(msg));
        }
        if st.dictate_starting {
            return Ok("already starting dictation".into());
        }
        st.dictate_seq = st.dictate_seq.wrapping_add(1);
        let run_id = st.dictate_seq;
        let wav_path = dictate_wav_path(run_id);
        st.dictate_starting = true;
        st.inflight += 1;
        (st.cfg.clone(), run_id, wav_path)
    };
    if let Some(parent) = wav_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let started = now();
    let opened = crate::capture::start(&cfg.meeting.source, &wav_path);
    let ok = match opened {
        Ok(rec) => {
            let mut st = d.lock();
            st.dictate_starting = false;
            st.inflight -= 1;
            let pid = rec.pid();
            st.dictate_run = Some(DictateRun {
                run_id,
                wav_path,
                started,
                rec: Some(rec),
                pid,
                stopping: false,
                cancelled: false,
            });
            st.native_dictation = Some(Dictation::Recording);
            sync_dictation(&mut st);
            st.problems.clear(About::Dictation);
            update_pids(&mut st);
            write_live(&st);
            write_dictation_state(&st);
            refresh(&mut st);
            d.cv.notify_all();
            drop(st);
            flush(d);
            true
        }
        Err(e) => {
            let _ = std::fs::remove_file(&wav_path);
            let mut st = d.lock();
            st.dictate_starting = false;
            st.inflight -= 1;
            st.native_dictation = None;
            sync_dictation(&mut st);
            let msg = format!("dictation did not start: {e:#}");
            st.problems.set(About::Dictation, msg.clone());
            update_pids(&mut st);
            write_live(&st);
            write_dictation_state(&st);
            refresh(&mut st);
            d.cv.notify_all();
            drop(st);
            notify("Dictation", &msg, "dialog-error");
            flush(d);
            return Err(e);
        }
    };
    if ok {
        let cap = Duration::from_secs(cfg.dictate.max_secs.clamp(1, 3600));
        let d_timer = d.clone();
        std::thread::spawn(move || {
            let mut st = d_timer.lock();
            let until = Instant::now() + cap;
            loop {
                let active = st
                    .dictate_run
                    .as_ref()
                    .is_some_and(|r| r.run_id == run_id && !r.stopping);
                if !active || st.closing {
                    return;
                }
                let rem = until.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                st = d_timer
                    .cv
                    .wait_timeout(st, rem)
                    .map(|(g, _)| g)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
            drop(st);
            let _ = dictate_stop_for(&d_timer, Some(run_id));
        });
    }
    Ok("dictating".into())
}

fn dictate_stop(d: &Shared) -> Result<String> {
    dictate_stop_for(d, None)
}

fn dictate_stop_for(d: &Shared, expected_run_id: Option<u64>) -> Result<String> {
    let (run_id, wav_path, started, rec, cfg, save_history) = {
        let mut st = d.lock();
        while st.dictate_starting {
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if st.dictate_run.is_none() {
            if st.native_dictation == Some(Dictation::Transcribing) {
                return Ok("already transcribing".into());
            }
            if expected_run_id.is_none() && dictation_is_voxtype(&st.cfg) {
                drop(st);
                return run_voxtype(&["record", "stop"])
                    .map(|_| "dictation stopped".into())
                    .map_err(|e| {
                        notify("Dictation", &format!("{e:#}"), "dialog-error");
                        e
                    });
            }
            return Ok("not dictating".into());
        }
        let r = st.dictate_run.as_mut().unwrap();
        if let Some(want) = expected_run_id {
            if r.run_id != want {
                return Ok("dictation timer skipped".into());
            }
        }
        if r.stopping {
            return Ok("dictation is already stopping".into());
        }
        r.stopping = true;
        let run_id = r.run_id;
        let wav_path = r.wav_path.clone();
        let started = r.started;
        let rec = r.rec.take();
        st.inflight += 1;
        (
            run_id,
            wav_path,
            started,
            rec,
            st.cfg.clone(),
            st.dictate_history_enabled && !st.dictate_history_paused,
        )
    };
    if let Some(mut rec) = rec {
        rec.stop();
    }
    let elapsed_secs = (now() - started).max(0.0);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled_while_stopping = {
        let mut st = d.lock();
        let cancelled = st.dictate_run.as_ref().is_some_and(|r| r.cancelled) || st.closing;
        if cancelled {
            let closing = st.closing;
            st.dictate_run = None;
            st.native_dictation = None;
            st.inflight -= 1;
            sync_dictation(&mut st);
            update_pids(&mut st);
            write_live(&st);
            write_dictation_state(&st);
            refresh(&mut st);
            d.cv.notify_all();
            Some(closing)
        } else {
            st.dictate_run = None;
            st.native_dictation = Some(Dictation::Transcribing);
            st.dictate_transcribing = Some(DictateTranscribe {
                run_id,
                started,
                wav_path: wav_path.clone(),
                stt_pgid: None,
                cancel: cancel.clone(),
                delivering: false,
            });
            sync_dictation(&mut st);
            st.inflight -= 1;
            update_pids(&mut st);
            write_live(&st);
            write_dictation_state(&st);
            refresh(&mut st);
            d.cv.notify_all();
            None
        }
    };
    if let Some(closing) = cancelled_while_stopping {
        let _ = std::fs::remove_file(&wav_path);
        if save_history && !closing {
            let entry = DictationEntry {
                id: dictation::make_id(started, run_id),
                started_at: time::iso8601(started),
                duration_secs: 0.0,
                text: String::new(),
                app: None,
                outcome: "cancelled".into(),
                error: None,
            };
            let _ = dictation::append_entry(&paths::dictation_history_file(), &entry);
        }
        flush(d);
        if !closing {
            rescan_history(d);
        }
        return Ok("dictation cancelled".into());
    }
    flush(d);

    let d_work = d.clone();
    std::thread::spawn(move || {
        let is_cancelled = |d_ref: &Shared| -> bool {
            if cancel.load(Ordering::Acquire) {
                return true;
            }
            let st = d_ref.lock();
            st.closing
                || st
                    .dictate_transcribing
                    .as_ref()
                    .is_none_or(|t| t.run_id != run_id)
        };
        let finish_cancelled = |d_ref: &Shared| {
            let mut st = d_ref.lock();
            if st
                .dictate_transcribing
                .as_ref()
                .is_some_and(|t| t.run_id == run_id)
            {
                st.dictate_transcribing = None;
                st.native_dictation = None;
                sync_dictation(&mut st);
                write_live(&st);
                write_dictation_state(&st);
                refresh(&mut st);
                d_ref.cv.notify_all();
            }
            drop(st);
            flush(d_ref);
        };

        // Gate out missing, empty, very short, or near-silent clips before
        // calling STT so accidental key taps never paste hallucinated text.
        const MIN_DICTATE_SECS: f64 = 0.35;
        const MIN_DICTATE_RMS: f32 = 0.003;
        let stats = media::wav_stats(&wav_path);
        let duration_secs = stats.map(|(s, _)| s).unwrap_or(0.0);
        let too_quiet = stats.is_none_or(|(s, rms)| s < MIN_DICTATE_SECS || rms < MIN_DICTATE_RMS);

        let stt_result = if too_quiet {
            Ok(String::new())
        } else {
            let stt_timeout = Duration::from_secs(
                60u64
                    .saturating_add((duration_secs.ceil() as u64).saturating_mul(2))
                    .clamp(120, 1800),
            );
            let d_pid = d_work.clone();
            let cancel_pid = cancel.clone();
            crate::stt::transcribe_wav_tracked(&cfg, &wav_path, Some(stt_timeout), move |pgid| {
                let mut st = d_pid.lock();
                let stale = cancel_pid.load(Ordering::Acquire)
                    || st
                        .dictate_transcribing
                        .as_ref()
                        .is_none_or(|t| t.run_id != run_id);
                if stale {
                    drop(st);
                    if let Some(p) = pgid {
                        proc::end_group(p);
                    }
                    return;
                }
                if let Some(t) = st
                    .dictate_transcribing
                    .as_mut()
                    .filter(|t| t.run_id == run_id)
                {
                    t.stt_pgid = pgid;
                    write_live(&st);
                }
            })
        };
        let _ = std::fs::remove_file(&wav_path);

        if is_cancelled(&d_work) {
            finish_cancelled(&d_work);
            return;
        }

        // Re-query focused window right before delivery so switching between
        // a terminal and another app during STT uses the right paste chord.
        #[cfg(target_os = "linux")]
        let app = crate::paste::focused_app();
        #[cfg(not(target_os = "linux"))]
        let app: Option<String> = None;

        let (text, outcome, error) = match stt_result {
            Ok(raw) => {
                let text = raw.trim().to_string();
                if text.is_empty() {
                    if elapsed_secs.max(duration_secs) >= 1.0 {
                        notify("Dictation", "Nothing heard", "dialog-information");
                    }
                    (text, "empty".to_string(), None)
                } else {
                    let claimed = {
                        let mut st = d_work.lock();
                        if cancel.load(Ordering::Acquire) || st.closing {
                            false
                        } else if let Some(t) = st
                            .dictate_transcribing
                            .as_mut()
                            .filter(|t| t.run_id == run_id)
                        {
                            t.delivering = true;
                            true
                        } else {
                            false
                        }
                    };
                    if !claimed {
                        finish_cancelled(&d_work);
                        return;
                    }
                    let delivery = cfg.dictate.delivery.trim().to_ascii_lowercase();
                    if delivery != "paste" && delivery != "clipboard" {
                        log!("unknown dictate.delivery `{delivery}`; falling back to clipboard");
                    }
                    let delivered = if delivery == "paste" {
                        paste_text_for_app(&d_work, &cfg, &text, app.as_deref())
                    } else {
                        deliver_clipboard(&d_work, &text, true)
                    };
                    match delivered {
                        Ok(()) => (text, "delivered".to_string(), None),
                        Err(e) => (text, "output_failed".to_string(), Some(format!("{e:#}"))),
                    }
                }
            }
            Err(e) => (
                String::new(),
                "transcription_failed".to_string(),
                Some(format!("{e:#}")),
            ),
        };

        if save_history {
            let entry = DictationEntry {
                id: dictation::make_id(started, run_id),
                started_at: time::iso8601(started),
                duration_secs,
                text,
                app,
                outcome: outcome.clone(),
                error: error.clone(),
            };
            if let Err(e) = dictation::append_entry(&paths::dictation_history_file(), &entry) {
                log!("cannot save dictation history: {e}");
            }
        }

        let notify_err = error
            .as_deref()
            .filter(|_| outcome == "transcription_failed" || outcome == "output_failed")
            .map(String::from);
        {
            let mut st = d_work.lock();
            if let Some(err) = error {
                if outcome == "transcription_failed" || outcome == "output_failed" {
                    st.problems
                        .set(About::Dictation, format!("dictation: {err}"));
                }
            }
            if st
                .dictate_transcribing
                .as_ref()
                .is_some_and(|t| t.run_id == run_id)
            {
                st.dictate_transcribing = None;
                st.native_dictation = None;
                sync_dictation(&mut st);
                write_live(&st);
                write_dictation_state(&st);
                refresh(&mut st);
                d_work.cv.notify_all();
            }
        }
        if let Some(err) = notify_err {
            notify("Dictation", &err, "dialog-error");
        }
        flush(&d_work);
        rescan_history(&d_work);
    });
    Ok("transcribing dictation".into())
}

fn dictate_cancel(d: &Shared) -> Result<String> {
    enum CancelAction {
        Recording(u64, PathBuf, f64, Option<Box<dyn Recorder>>, bool),
        Transcribing(u64, f64, Option<i32>, PathBuf, bool),
    }
    let action = {
        let mut st = d.lock();
        while st.dictate_starting {
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(r) = st.dictate_run.as_mut() {
            if r.stopping {
                r.cancelled = true;
                return Ok("dictation cancelled".into());
            }
            r.stopping = true;
            let run_id = r.run_id;
            let wav_path = r.wav_path.clone();
            let started = r.started;
            let rec = r.rec.take();
            st.inflight += 1;
            CancelAction::Recording(
                run_id,
                wav_path,
                started,
                rec,
                st.dictate_history_enabled && !st.dictate_history_paused,
            )
        } else if st
            .dictate_transcribing
            .as_ref()
            .is_some_and(|t| t.delivering)
        {
            return Ok("dictation is already delivering".into());
        } else if let Some(mut t) = st.dictate_transcribing.take() {
            t.cancel.store(true, Ordering::Release);
            let pgid = t.stt_pgid.take();
            let wav_path = t.wav_path;
            let run_id = t.run_id;
            let started = t.started;
            let save_history = st.dictate_history_enabled && !st.dictate_history_paused;
            st.native_dictation = None;
            sync_dictation(&mut st);
            write_live(&st);
            write_dictation_state(&st);
            refresh(&mut st);
            d.cv.notify_all();
            CancelAction::Transcribing(run_id, started, pgid, wav_path, save_history)
        } else {
            if dictation_is_voxtype(&st.cfg) {
                drop(st);
                return run_voxtype(&["record", "cancel"])
                    .map(|_| "dictation cancelled".into())
                    .map_err(|e| {
                        notify("Dictation", &format!("{e:#}"), "dialog-error");
                        e
                    });
            }
            return Ok("not dictating".into());
        }
    };
    match action {
        CancelAction::Transcribing(run_id, started, pgid, wav_path, save_history) => {
            if let Some(pgid) = pgid {
                proc::end_group(pgid);
            }
            let _ = std::fs::remove_file(&wav_path);
            if save_history {
                let entry = DictationEntry {
                    id: dictation::make_id(started, run_id),
                    started_at: time::iso8601(started),
                    duration_secs: 0.0,
                    text: String::new(),
                    app: None,
                    outcome: "cancelled".into(),
                    error: None,
                };
                let _ = dictation::append_entry(&paths::dictation_history_file(), &entry);
            }
            flush(d);
            rescan_history(d);
            Ok("dictation cancelled".into())
        }
        CancelAction::Recording(run_id, wav_path, started, rec, save_history) => {
            if let Some(mut rec) = rec {
                rec.stop();
            }
            let duration_secs = media::read_wav(&wav_path).map(|w| w.secs()).unwrap_or(0.0);
            let _ = std::fs::remove_file(&wav_path);
            if save_history {
                let entry = DictationEntry {
                    id: dictation::make_id(started, run_id),
                    started_at: time::iso8601(started),
                    duration_secs,
                    text: String::new(),
                    app: None,
                    outcome: "cancelled".into(),
                    error: None,
                };
                let _ = dictation::append_entry(&paths::dictation_history_file(), &entry);
            }
            {
                let mut st = d.lock();
                st.dictate_run = None;
                st.native_dictation = None;
                sync_dictation(&mut st);
                st.inflight -= 1;
                update_pids(&mut st);
                write_live(&st);
                write_dictation_state(&st);
                refresh(&mut st);
                d.cv.notify_all();
            }
            flush(d);
            rescan_history(d);
            Ok("dictation cancelled".into())
        }
    }
}

fn dictate_toggle(d: &Shared) -> Result<String> {
    let (has_run, is_vox) = {
        let st = d.lock();
        (st.dictate_run.is_some(), dictation_is_voxtype(&st.cfg))
    };
    if has_run {
        dictate_stop(d)
    } else if is_vox {
        run_voxtype(&["record", "toggle"])
            .map(|_| "dictation toggled".into())
            .map_err(|e| {
                notify("Dictation", &format!("{e:#}"), "dialog-error");
                e
            })
    } else {
        dictate_start(d)
    }
}

fn dictate_copy(d: &Shared, id: &str) -> Result<String> {
    let is_vox = dictation_is_voxtype(&d.lock().cfg);
    if is_vox {
        run_voxtype(&["history", "copy", id])?;
        return Ok("copied dictation".into());
    }
    let entry = dictation::find_entry(&paths::dictation_history_file(), id)
        .ok_or_else(|| anyhow!("dictation `{id}` not found"))?;
    if entry.text.is_empty() {
        return Err(anyhow!("dictation `{id}` has no text"));
    }
    deliver_clipboard(d, &entry.text, false)?;
    Ok("copied dictation".into())
}

fn dictate_paste(d: &Shared, id: &str) -> Result<String> {
    let cfg = d.lock().cfg.clone();
    if dictation_is_voxtype(&cfg) {
        run_voxtype(&["history", "paste", id, "--delay-ms", "350"])?;
        return Ok("pasted dictation".into());
    }
    let entry = dictation::find_entry(&paths::dictation_history_file(), id)
        .ok_or_else(|| anyhow!("dictation `{id}` not found"))?;
    if entry.text.is_empty() {
        return Err(anyhow!("dictation `{id}` has no text"));
    }
    #[cfg(target_os = "linux")]
    let app = crate::paste::focused_app();
    #[cfg(not(target_os = "linux"))]
    let app: Option<String> = None;
    paste_text_for_app(d, &cfg, &entry.text, app.as_deref())?;
    Ok("pasted dictation".into())
}

fn dictate_toggle_history(d: &Shared) -> Result<String> {
    let msg = {
        let mut st = d.lock();
        let msg = if !st.dictate_history_enabled {
            st.dictate_history_enabled = true;
            st.dictate_history_paused = false;
            "dictation history enabled"
        } else if st.dictate_history_paused {
            st.dictate_history_paused = false;
            "dictation history resumed"
        } else {
            st.dictate_history_paused = true;
            "dictation history paused"
        };
        save_dictate_history_prefs(
            st.cfg.dictate.history,
            st.dictate_history_enabled,
            st.dictate_history_paused,
        );
        msg
    };
    rescan_history(d);
    Ok(msg.into())
}

fn end_dictate(d: &Shared) {
    let (rec_info, stt_info) = {
        let mut st = d.lock();
        let rec_info = st.dictate_run.as_mut().and_then(|r| {
            if r.stopping {
                None
            } else {
                r.stopping = true;
                Some((r.wav_path.clone(), r.rec.take()))
            }
        });
        if rec_info.is_some() {
            st.inflight += 1;
        }
        let stt_info = st.dictate_transcribing.take().map(|mut t| {
            t.cancel.store(true, Ordering::Release);
            (t.stt_pgid.take(), t.wav_path)
        });
        (rec_info, stt_info)
    };
    if let Some((wav_path, mut rec)) = rec_info {
        if let Some(mut r) = rec.take() {
            r.stop();
        }
        let _ = std::fs::remove_file(&wav_path);
        let mut st = d.lock();
        st.dictate_run = None;
        st.inflight -= 1;
        st.native_dictation = None;
        sync_dictation(&mut st);
        update_pids(&mut st);
        write_live(&st);
        write_dictation_state(&st);
        refresh(&mut st);
        d.cv.notify_all();
    }
    if let Some((pgid, wav_path)) = stt_info {
        if let Some(pgid) = pgid {
            proc::end_group(pgid);
        }
        let _ = std::fs::remove_file(&wav_path);
        let mut st = d.lock();
        st.native_dictation = None;
        sync_dictation(&mut st);
        write_live(&st);
        write_dictation_state(&st);
        refresh(&mut st);
        d.cv.notify_all();
    }
    flush(d);
}

// -------------------------------------------------------------- transcripts

fn save_queue(st: &State) {
    let _ = std::fs::create_dir_all(paths::state_dir());
    let path = paths::queue_file();
    let tmp = path.with_extension("tmp");
    let text = serde_json::to_string_pretty(&st.queue.saved()).unwrap_or_default();
    // Synced, so a power cut right after a meeting does not leave an empty
    // file where the queue was.
    let written = std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|_| f.sync_all()))
        .and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        log!("cannot save the transcript queue: {e}");
    }
}

fn load_queue() -> Queue {
    let path = paths::queue_file();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Queue::default();
    };
    match serde_json::from_str::<Vec<Job>>(&text) {
        Ok(jobs) => {
            let mut q = Queue::load(jobs, |dir| Path::new(dir).is_dir());
            q.settle(made);
            q
        }
        Err(e) => {
            let aside = path.with_extension("json.bad");
            log!(
                "cannot read the transcript queue ({e}); it is now {}",
                aside.display()
            );
            let _ = std::fs::rename(&path, aside);
            Queue::default()
        }
    }
}

fn enqueue(d: &Shared, dir: &str) {
    let meetings = d.lock().cfg.meeting_dir();
    let dir = paths::under(&meetings, Path::new(dir))
        .display()
        .to_string();
    {
        let mut st = d.lock();
        if !st.queue.enqueue(&dir, now()) {
            return;
        }
        save_queue(&st);
        refresh(&mut st);
    }
    flush(d);
    pump(d);
}

/// Starts the next queued transcript when none is running.
fn pump(d: &Shared) {
    let (id, dir, cfg) = {
        let mut st = d.lock();
        if st.closing {
            return;
        }
        let Some((id, dir)) = st.queue.next(now()) else {
            // Something may wait for a time; the ticker comes back then.
            d.cv.notify_all();
            return;
        };
        refresh(&mut st);
        (id, dir, st.cfg.clone())
    };
    flush(d);
    let d = d.clone();
    std::thread::spawn(move || {
        let t = &cfg.transcribe;
        let use_yard = match t.runner.as_str() {
            "direct" => false,
            "switchyard" => true,
            _ => yard::snapshot().is_some_and(|s| s.task(&t.task).is_some()),
        };
        let mut failed = None;
        if use_yard {
            let params = BTreeMap::from([("dir".to_string(), yard::dir_param(&dir))]);
            let run = yard::run(&t.task, &params);
            let mut st = d.lock();
            match run {
                yard::Run::Started => st.queue.began(id, "switchyard"),
                // The last transcript's task ends a moment after its worker
                // reports, or a worker from before a restart still runs.
                yard::Run::Busy(_) => {
                    st.queue
                        .put_back(id, "Switchyard", now() + YARD_EVERY.as_secs_f64())
                }
                yard::Run::Silent => st.queue.put_back(
                    id,
                    "Switchyard, which is not answering",
                    now() + YARD_SILENT,
                ),
                yard::Run::Refused(e) => failed = Some(e),
            }
        } else if let Err(e) = start_direct(&d, id, &dir, &cfg) {
            failed = Some(format!("{e:#}"));
        }
        if let Some(e) = failed {
            let ended = d.lock().queue.end(id, false, Some(e));
            after(&d, ended);
            return;
        }
        {
            let mut st = d.lock();
            refresh(&mut st);
        }
        flush(&d);
        d.cv.notify_all();
    });
}

/// Runs `logbook transcribe <dir>` under `transcribe.wrap` (lowprio), as a
/// child in its own group.
fn start_direct(d: &Shared, id: u64, dir: &str, cfg: &Config) -> Result<()> {
    let exe = paths::exe()?;
    let wrap: Vec<&String> = cfg
        .transcribe
        .wrap
        .iter()
        .filter(|w| !w.trim().is_empty())
        .collect();
    let usable = wrap.first().is_some_and(|w| paths::which(w).is_some());
    let mut cmd = if usable {
        let mut c = Command::new(wrap[0]);
        c.args(&wrap[1..]).arg(&exe);
        c
    } else if cfg!(unix) {
        // No lowprio: nice keeps it behind the desktop at least.
        let mut c = Command::new("nice");
        c.args(["-n", "19"]).arg(&exe);
        c
    } else {
        // Windows: its job runs at below normal priority.
        Command::new(&exe)
    };
    cmd.arg("transcribe").arg(dir).stdin(Stdio::null());
    let _ = std::fs::create_dir_all(paths::state_dir());
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::state_dir().join("transcribe.log"))
    {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f).stderr(f2);
        }
    }
    let owned = proc::spawn_low(cmd, Sig::Term)?;
    let mut st = d.lock();
    if !st.queue.is_out(id) {
        // It was quick, and has reported already.
        drop(st);
        std::thread::spawn(move || owned.reap(Duration::from_secs(5)));
        return Ok(());
    }
    st.queue.began(id, "direct");
    st.direct = Some((id, owned));
    write_live(&st);
    Ok(())
}

/// A worker reported that it is done.
fn finish(d: &Shared, dir: &str, ok: bool, error: Option<String>) {
    let ended = d.lock().queue.report(dir, ok, error);
    if ended.is_none() {
        // A run from a terminal: the list shows its transcript.
        rescan(d);
        return;
    }
    after(d, ended);
}

/// What follows a job that ended, by the worker's report or because its
/// process or Switchyard task did.
fn after(d: &Shared, ended: Option<Ended>) {
    let Some(e) = ended else {
        return;
    };
    let auto_brief = {
        let mut st = d.lock();
        // The worker reports just before it exits.
        if st.direct.as_ref().is_some_and(|(id, _)| Some(*id) == e.run) {
            if let Some((_, o)) = st.direct.take() {
                std::thread::spawn(move || o.reap(Duration::from_secs(5)));
            }
        }
        write_live(&st);
        save_queue(&st);
        refresh(&mut st);
        e.ok && st.cfg.brief.enabled
    };
    flush(d);
    let name = Path::new(&e.dir)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if e.ok {
        notify("Transcript ready", &name, "text-x-generic");
    } else {
        notify("Transcript failed", &name, "dialog-error");
    }
    if auto_brief {
        enqueue_brief(d, &e.dir);
    }
    rescan(d);
    pump(d);
}

/// Checks on a transcript held by Switchyard or run directly.
fn watch_job(d: &Shared) {
    // A slow answer does not pile up questions.
    let Ok(_g) = d.looking.try_lock() else {
        return;
    };
    let (id, job, task) = {
        let mut st = d.lock();
        let Some((id, job)) = st.queue.out().map(|(id, j)| (id, j.clone())) else {
            return;
        };
        // A direct run that ended without reporting.
        if job.runner.as_deref() == Some("direct") {
            let status = st
                .direct
                .as_mut()
                .filter(|(i, _)| *i == id)
                .and_then(|(_, o)| o.try_wait());
            if let Some(s) = status {
                st.direct = None;
                let ended = st.queue.end(
                    id,
                    s.success() && made(&job),
                    Some(format!(
                        "logbook transcribe exited with {s}; see ~/.local/state/logbook/transcribe.log"
                    )),
                );
                drop(st);
                after(d, ended);
            }
            return;
        }
        (id, job, st.cfg.transcribe.task.clone())
    };
    if job.runner.as_deref() != Some("switchyard") {
        return;
    }
    let saw = match yard::snapshot() {
        None => Saw::Nothing("Switchyard stopped before the transcript was done".into()),
        Some(snap) => match snap.task(&task) {
            None => Saw::Nothing(format!("Switchyard has no task {task}")),
            Some(t) if matches!(t.phase.as_str(), "queued" | "waiting" | "building") => {
                Saw::Busy(snap.behind(&task))
            }
            Some(t) => Saw::Idle(t.message.clone()),
        },
    };
    let made = made(&job);
    let ended = {
        let mut st = d.lock();
        let ended = st.queue.look(id, saw, made);
        refresh(&mut st);
        ended
    };
    flush(d);
    after(d, ended);
}

// ------------------------------------------------------------------ briefs

fn save_brief_queue(st: &State) {
    let _ = std::fs::create_dir_all(paths::state_dir());
    let path = paths::brief_queue_file();
    let tmp = path.with_extension("tmp");
    let text = serde_json::to_string_pretty(&st.brief_queue.saved()).unwrap_or_default();
    let written = std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|_| f.sync_all()))
        .and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        log!("cannot save the brief queue: {e}");
    }
}

fn load_brief_queue() -> Queue {
    let path = paths::brief_queue_file();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Queue::empty(JobKind::Brief);
    };
    match serde_json::from_str::<Vec<Job>>(&text) {
        Ok(jobs) => {
            let mut q = Queue::load_kind(JobKind::Brief, jobs, |dir| Path::new(dir).is_dir());
            q.settle(brief_made);
            q
        }
        Err(e) => {
            let aside = path.with_extension("json.bad");
            log!(
                "cannot read the brief queue ({e}); it is now {}",
                aside.display()
            );
            let _ = std::fs::rename(&path, aside);
            Queue::empty(JobKind::Brief)
        }
    }
}

fn enqueue_brief(d: &Shared, dir: &str) {
    let meetings = d.lock().cfg.meeting_dir();
    let dir = paths::under(&meetings, Path::new(dir))
        .display()
        .to_string();
    {
        let mut st = d.lock();
        if !st.brief_queue.enqueue(&dir, now()) {
            return;
        }
        save_brief_queue(&st);
        refresh(&mut st);
    }
    flush(d);
    pump_brief(d);
}

fn pump_brief(d: &Shared) {
    let (id, dir, cfg) = {
        let mut st = d.lock();
        if st.closing {
            return;
        }
        let Some((id, dir)) = st.brief_queue.next(now()) else {
            d.cv.notify_all();
            return;
        };
        refresh(&mut st);
        (id, dir, st.cfg.clone())
    };
    flush(d);
    let d = d.clone();
    std::thread::spawn(move || {
        let b = &cfg.brief;
        let use_yard = match b.runner.as_str() {
            "direct" => false,
            "switchyard" => true,
            _ => yard::snapshot().is_some_and(|s| s.task(&b.task).is_some()),
        };
        let mut failed = None;
        if use_yard {
            let params = BTreeMap::from([("dir".to_string(), yard::dir_param(&dir))]);
            let run = yard::run(&b.task, &params);
            let mut st = d.lock();
            match run {
                yard::Run::Started => st.brief_queue.began(id, "switchyard"),
                yard::Run::Busy(_) => {
                    st.brief_queue
                        .put_back(id, "Switchyard", now() + YARD_EVERY.as_secs_f64())
                }
                yard::Run::Silent => st.brief_queue.put_back(
                    id,
                    "Switchyard, which is not answering",
                    now() + YARD_SILENT,
                ),
                yard::Run::Refused(e) => failed = Some(e),
            }
        } else if let Err(e) = start_brief_direct(&d, id, &dir) {
            failed = Some(format!("{e:#}"));
        }
        if let Some(e) = failed {
            let ended = d.lock().brief_queue.end(id, false, Some(e));
            after_brief(&d, ended);
            return;
        }
        {
            let mut st = d.lock();
            refresh(&mut st);
        }
        flush(&d);
        d.cv.notify_all();
    });
}

fn start_brief_direct(d: &Shared, id: u64, dir: &str) -> Result<()> {
    let exe = paths::exe()?;
    let mut cmd = Command::new(&exe);
    cmd.arg("brief").arg(dir).stdin(Stdio::null());
    let _ = std::fs::create_dir_all(paths::state_dir());
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::brief_log())
    {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f).stderr(f2);
        }
    }
    let owned = proc::spawn_low(cmd, Sig::Term)?;
    let mut st = d.lock();
    if !st.brief_queue.is_out(id) {
        drop(st);
        std::thread::spawn(move || owned.reap(Duration::from_secs(5)));
        return Ok(());
    }
    st.brief_queue.began(id, "direct");
    st.brief_direct = Some((id, owned));
    write_live(&st);
    Ok(())
}

fn finish_brief(d: &Shared, dir: &str, ok: bool, error: Option<String>) {
    let ended = d.lock().brief_queue.report(dir, ok, error);
    if ended.is_none() {
        rescan(d);
        return;
    }
    after_brief(d, ended);
}

fn after_brief(d: &Shared, ended: Option<Ended>) {
    let Some(e) = ended else {
        return;
    };
    {
        let mut st = d.lock();
        if st
            .brief_direct
            .as_ref()
            .is_some_and(|(id, _)| Some(*id) == e.run)
        {
            if let Some((_, o)) = st.brief_direct.take() {
                std::thread::spawn(move || o.reap(Duration::from_secs(5)));
            }
        }
        write_live(&st);
        save_brief_queue(&st);
        refresh(&mut st);
    }
    flush(d);
    let name = Path::new(&e.dir)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if e.ok {
        notify("Meeting brief ready", &name, "text-x-generic");
    } else {
        notify("Meeting brief failed", &name, "dialog-error");
    }
    rescan(d);
    pump_brief(d);
}

fn watch_brief_job(d: &Shared) {
    let Ok(_g) = d.looking_brief.try_lock() else {
        return;
    };
    let (id, job, task) = {
        let mut st = d.lock();
        let Some((id, job)) = st.brief_queue.out().map(|(id, j)| (id, j.clone())) else {
            return;
        };
        if job.runner.as_deref() == Some("direct") {
            let status = st
                .brief_direct
                .as_mut()
                .filter(|(i, _)| *i == id)
                .and_then(|(_, o)| o.try_wait());
            if let Some(s) = status {
                st.brief_direct = None;
                let ended = st.brief_queue.end(
                    id,
                    s.success() && brief_made(&job),
                    Some(format!(
                        "logbook brief exited with {s}; see ~/.local/state/logbook/brief.log"
                    )),
                );
                drop(st);
                after_brief(d, ended);
            }
            return;
        }
        (id, job, st.cfg.brief.task.clone())
    };
    if job.runner.as_deref() != Some("switchyard") {
        return;
    }
    let saw = match yard::snapshot() {
        None => Saw::Nothing("Switchyard stopped before the brief was done".into()),
        Some(snap) => match snap.task(&task) {
            None => Saw::Nothing(format!("Switchyard has no task {task}")),
            Some(t) if matches!(t.phase.as_str(), "queued" | "waiting" | "building") => {
                Saw::Busy(snap.behind(&task))
            }
            Some(t) => Saw::Idle(t.message.clone()),
        },
    };
    let done = brief_made(&job);
    let ended = {
        let mut st = d.lock();
        let ended = st.brief_queue.look(id, saw, done);
        refresh(&mut st);
        ended
    };
    flush(d);
    after_brief(d, ended);
}

/// Takes a config that may have changed. A broken one changes nothing.
fn config_changed(d: &Shared) {
    let last = d.lock().cfg.clone();
    let (cfg, err) = Config::reload(&last);
    let mut st = d.lock();
    if st.cfg == cfg && st.cfg_error == err {
        return;
    }
    let lists = (
        &st.cfg.meeting.dir,
        &st.cfg.screen.dir,
        st.cfg.drawer.recent,
    ) != (&cfg.meeting.dir, &cfg.screen.dir, cfg.drawer.recent);
    let old_backend = st.stt_backend.clone();
    let new_backend = crate::stt::resolve_backend(&cfg).kind().map(String::from);
    let history_changed = st.cfg.dictate.history != cfg.dictate.history;
    let kept_changed = st.cfg.dictate.retention_days != cfg.dictate.retention_days;
    if history_changed {
        st.dictate_history_enabled = cfg.dictate.history;
        st.dictate_history_paused = false;
        save_dictate_history_prefs(cfg.dictate.history, cfg.dictate.history, false);
    }
    st.cfg = cfg;
    st.cfg_error = err;
    st.stt_backend = new_backend.clone();
    sync_dictation(&mut st);
    write_dictation_state(&st);
    recompute_mic(&mut st);
    refresh(&mut st);
    drop(st);
    flush(d);
    if lists {
        rescan(d);
    }
    if old_backend != new_backend || history_changed || kept_changed {
        rescan_history(d);
    }
}

// ------------------------------------------------------------------- ticker

/// What a look at the meeting's recorder calls for.
enum Next {
    Nothing,
    Rotate,
    /// Nothing is being recorded: tell the user.
    Say(String),
    Fail(String),
}

/// Looks at the meeting's recorder: the next chunk, one that died, one that
/// records nothing.
fn look_at_meeting(st: &mut State) -> Next {
    let chunk = Duration::from_secs(st.cfg.chunk_secs());
    let Some(m) = st.meeting.as_mut() else {
        return Next::Nothing;
    };
    if m.info.stopping || m.rotating {
        return Next::Nothing;
    }
    let now = Instant::now();
    if let Some(rec) = m.rec.as_mut() {
        let Some(status) = rec.ended() else {
            if m.trouble
                && m.retry_at.is_none()
                && !m.growth.silent
                && m.chunk_started.elapsed() >= QUICK_DEATH
            {
                // The retry took.
                m.deaths = 0;
                m.trouble = false;
                st.problems.clear(About::Meeting);
            }
            let size = std::fs::metadata(&m.info.chunk_path)
                .map(|f| f.len())
                .unwrap_or(0);
            if m.growth.went_silent(&m.info.chunk_path, size, now) {
                let e = format!("{} is running but records nothing", rec.name());
                m.trouble = true;
                st.problems.set(About::Meeting, e.clone());
                return Next::Say(e);
            }
            let due = m.retry_at.unwrap_or(m.chunk_started + chunk);
            return if now >= due {
                Next::Rotate
            } else {
                Next::Nothing
            };
        };
        let quick = m.chunk_started.elapsed() < QUICK_DEATH;
        m.deaths = if quick { m.deaths + 1 } else { 0 };
        let name = rec.name();
        m.rec = None;
        m.pid = None;
        m.retry_at = Some(now + wait_after(m.deaths));
        if quick {
            m.trouble = true;
            let e = format!("{name} keeps exiting ({status}); trying again");
            st.problems.set(About::Meeting, e);
        }
        if m.deaths as usize > RETRIES.len() {
            return Next::Fail(format!("{name} keeps exiting ({status})"));
        }
        update_pids(st);
        write_live(st);
    } else if m.deaths as usize > RETRIES.len() {
        // The last tries could not even start one.
        return Next::Fail(
            st.problems
                .get(About::Meeting)
                .cloned()
                .unwrap_or_else(|| "the recorder keeps failing".into()),
        );
    }
    let due = st.meeting.as_ref().and_then(|m| m.retry_at);
    if due.is_none_or(|t| now >= t) {
        Next::Rotate
    } else {
        Next::Nothing
    }
}

/// Ticks the clock and rotates chunks while recording, watches the
/// recorders, checks on transcripts, and comes back for whatever waits for a
/// time. With nothing of that, it sleeps.
fn ticker(d: Shared) {
    let mut yard_at = Instant::now();
    #[cfg(not(target_os = "linux"))]
    let mut config = (Instant::now(), config_mtime());
    loop {
        let mut st = d.lock();
        let recording = st.meeting.is_some() || st.screen.is_some() || st.dictate_run.is_some();
        let job = st.queue.running().is_some();
        let brief_job = st.brief_queue.running().is_some();
        let mut wait = Duration::from_secs(3600);
        if recording {
            wait = Duration::from_secs(1);
        }
        if job || brief_job {
            wait = wait.min(YARD_EVERY);
        }
        if !cfg!(target_os = "linux") {
            wait = wait.min(CONFIG_EVERY);
        }
        if let Some(t) = st.queue.waits_until().filter(|_| !st.closing) {
            wait = wait.min(Duration::from_secs_f64((t - now()).clamp(0.0, YARD_SILENT)));
        }
        if let Some(t) = st.brief_queue.waits_until().filter(|_| !st.closing) {
            wait = wait.min(Duration::from_secs_f64((t - now()).clamp(0.0, YARD_SILENT)));
        }
        for t in [vox_due(&st), st.dnd_retry].into_iter().flatten() {
            wait = wait.min(t.saturating_duration_since(Instant::now()));
        }
        st =
            d.cv.wait_timeout(st, wait)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);

        let mut fail_meeting = None;
        let mut say = None;
        match look_at_meeting(&mut st) {
            Next::Nothing => {}
            Next::Say(e) => say = Some(e),
            Next::Rotate => rotate(&d, &mut st),
            Next::Fail(e) => fail_meeting = Some(e),
        }
        // wf-recorder that ended on its own (the output went away).
        let screen_died = st
            .screen
            .as_mut()
            .and_then(|s| s.rec.as_mut())
            .and_then(|r| r.try_wait())
            .is_some();
        let dictate_died = st
            .dictate_run
            .as_mut()
            .filter(|r| !r.stopping)
            .and_then(|r| r.rec.as_mut())
            .and_then(|r| r.ended())
            .map(|status| {
                let wav = st.dictate_run.take().map(|r| r.wav_path);
                st.native_dictation = None;
                sync_dictation(&mut st);
                let msg = format!("dictation recorder exited early ({status})");
                st.problems.set(About::Dictation, msg.clone());
                update_pids(&mut st);
                write_live(&st);
                write_dictation_state(&st);
                (wav, msg)
            });
        if vox_due(&st).is_some_and(|t| Instant::now() >= t) {
            recompute_mic(&mut st);
        }
        let dnd = st.dnd_retry.is_some_and(|t| Instant::now() >= t);
        if dnd {
            st.dnd_retry = None;
        }
        let start_job = st.queue.waits_until().is_some_and(|t| now() >= t);
        let check_job = st.queue.running().is_some() && yard_at.elapsed() >= YARD_EVERY;
        let start_brief = st.brief_queue.waits_until().is_some_and(|t| now() >= t);
        let check_brief = st.brief_queue.running().is_some() && yard_at.elapsed() >= YARD_EVERY;
        let metered = listening_to(&st).is_some();
        refresh(&mut st);
        drop(st);
        if metered {
            flush_levels(&d);
        } else {
            flush(&d);
        }

        if let Some(e) = say {
            notify("Nothing is being recorded", &e, "dialog-error");
        }
        if let Some(e) = fail_meeting {
            stop_meeting(&d, Some(e));
        }
        if screen_died {
            stop_screen(&d, true);
        }
        if let Some((wav, msg)) = dictate_died {
            if let Some(p) = wav {
                let _ = std::fs::remove_file(p);
            }
            notify("Dictation", &msg, "dialog-error");
        }
        if dnd {
            let d = d.clone();
            std::thread::spawn(move || sync_dnd(&d));
        }
        if start_job {
            pump(&d);
        }
        if start_brief {
            pump_brief(&d);
        }
        if check_job || check_brief {
            yard_at = Instant::now();
            if check_job {
                let d = d.clone();
                std::thread::spawn(move || watch_job(&d));
            }
            if check_brief {
                let d = d.clone();
                std::thread::spawn(move || watch_brief_job(&d));
            }
        }
        #[cfg(not(target_os = "linux"))]
        if config.0.elapsed() >= CONFIG_EVERY {
            let m = config_mtime();
            if m != config.1 {
                config_changed(&d);
            }
            config = (Instant::now(), m);
        }
    }
}

// -------------------------------------------------------------------- board

/// The drawer is the Linux layer-shell panel; elsewhere `logbook status`
/// stands in for it.
const DRAWER: bool = cfg!(target_os = "linux");

fn spawn_board() {
    let exe = paths::exe().ok();
    let local = exe
        .as_ref()
        .and_then(|e| e.parent())
        .map(|dir| dir.join("logbook-board"))
        .filter(|p| p.exists());
    let bin = local
        .map(|p| p.into_os_string())
        .unwrap_or_else(|| "logbook-board".into());
    let log = paths::board_log();
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut cmd = proc::command(&bin);
    cmd.stdin(Stdio::null());
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
    {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f).stderr(f2);
        }
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => log!("cannot start {}: {e}", bin.to_string_lossy()),
    }
}

fn to_board(d: &Shared, ev: Event) {
    let mut out = d.outbox.lock().unwrap_or_else(|e| e.into_inner());
    if broadcast(&mut out.boards, &event_line(&ev)) > 0 {
        return;
    }
    let show = match ev {
        Event::Toggle { anchor } | Event::Show { anchor } => Event::Show { anchor },
        other => other,
    };
    if matches!(show, Event::Hide) {
        return;
    }
    if !DRAWER {
        return;
    }
    let should_spawn = {
        let mut st = d.lock();
        st.pending = Some(show);
        if st
            .board_started
            .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
        {
            st.board_started = Some(Instant::now());
            true
        } else {
            false
        }
    };
    drop(out);
    if should_spawn {
        spawn_board();
    }
}

// ------------------------------------------------------------------- socket

fn reply_of(r: Result<String>) -> Reply {
    match r {
        Ok(m) => Reply::msg(m),
        Err(e) => Reply::err(format!("{e:#}")),
    }
}

/// Replies to a start. One that failed also shows in the drawer and as a
/// notification: a key bind has no terminal to say it in.
fn reply_of_start(d: &Shared, about: About, r: Result<String>) -> Reply {
    if let Err(e) = &r {
        let e = format!("{e:#}");
        let mut st = d.lock();
        st.problems.set(about, e.clone());
        refresh(&mut st);
        drop(st);
        flush(d);
        notify("Recording did not start", &e, "dialog-error");
    }
    reply_of(r)
}

fn stop(d: &Shared, what: Option<What>) -> Reply {
    let mut said = vec![];
    if matches!(what, None | Some(What::Meeting)) {
        if let Some(m) = stop_meeting(d, None) {
            said.push(m);
        }
    }
    if matches!(what, None | Some(What::Screen)) {
        if let Some(m) = stop_screen(d, false) {
            said.push(m);
        }
    }
    if said.is_empty() {
        Reply::msg(match what {
            Some(What::Meeting) => "no meeting is recording",
            Some(What::Screen) => "the screen is not recording",
            None => "nothing is recording",
        })
    } else {
        Reply::msg(said.join(", "))
    }
}

fn handle(d: Shared, listener: &Listener, stream: Stream) {
    let read_half = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log!("cannot take a request: {e}");
            return;
        }
    };
    let mut writer = stream;
    let mut reader = BufReader::new(read_half);
    let _ = writer.set_read_timeout(Some(Duration::from_secs(2)));
    if !listener.authorize(&mut reader) {
        return;
    }
    let _ = writer.set_read_timeout(None);
    let mut lines = reader.lines();
    while let Some(line) = lines.next() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::err(format!("bad request: {e}")))
                        .unwrap_or_default(),
                );
                continue;
            }
        };
        let reply = match req {
            Request::Ping => Reply {
                version: Some(env!("CARGO_PKG_VERSION").into()),
                ..Reply::ok()
            },
            Request::Snapshot => {
                let mut st = d.lock();
                refresh(&mut st);
                let snap = st.snap.clone();
                drop(st);
                flush(&d);
                Reply {
                    snapshot: Some(Box::new(snap)),
                    ..Reply::ok()
                }
            }
            Request::Subscribe { kind } => {
                let _ = writer.set_write_timeout(Some(Duration::from_secs(2)));
                let mut out = d.outbox.lock().unwrap_or_else(|e| e.into_inner());
                let ok = match kind {
                    SubKind::Board => {
                        let (snap, pending) = {
                            let mut st = d.lock();
                            out.snap_seq = st.snap_seq;
                            (st.snap.clone(), st.pending.take())
                        };
                        let mut ok = send_line(
                            &mut writer,
                            &event_line(&Event::Snapshot {
                                snapshot: Box::new(snap),
                            }),
                        );
                        if let Some(p) = pending {
                            ok &= send_line(&mut writer, &event_line(&p));
                        }
                        ok
                    }
                    SubKind::Bar => {
                        let line = {
                            let st = d.lock();
                            out.bar_seq = st.bar_seq;
                            st.bar_line.clone()
                        };
                        line.is_empty() || send_line(&mut writer, &line)
                    }
                };
                if !ok {
                    return;
                }
                let id = out.add(kind, writer);
                drop(out);
                // Nothing more is asked here. This ends when the client goes,
                // which is the only way to hear of it while the lamp does not
                // change and nothing is sent.
                while let Some(Ok(_)) = lines.next() {}
                let mut out = d.outbox.lock().unwrap_or_else(|e| e.into_inner());
                out.drop_sub(id);
                return;
            }
            Request::Toggle { .. } | Request::Show { .. } | Request::PromptMark { .. }
                if !DRAWER =>
            {
                Reply::err(
                    "the drawer is not on this platform yet; `logbook status` shows the same",
                )
            }
            Request::Toggle { anchor } => {
                to_board(&d, Event::Toggle { anchor });
                Reply::ok()
            }
            Request::Show { anchor } => {
                to_board(&d, Event::Show { anchor });
                Reply::ok()
            }
            Request::Hide => {
                let mut out = d.outbox.lock().unwrap_or_else(|e| e.into_inner());
                d.lock().pending = None;
                broadcast(&mut out.boards, &event_line(&Event::Hide));
                Reply::ok()
            }
            Request::BoardVisible { visible } => {
                let mut st = d.lock();
                st.visible = visible;
                if !visible {
                    // The drawer has said them. What still goes on is said
                    // on: a meeting's recorder in trouble.
                    let going_on = st.meeting.as_ref().is_some_and(|m| m.trouble);
                    st.problems
                        .0
                        .retain(|about, _| *about == About::Meeting && going_on);
                    refresh(&mut st);
                }
                let need_history = should_rescan_history(
                    d.history_watched.load(Ordering::Acquire),
                    st.history.known,
                );
                drop(st);
                flush(&d);
                if visible {
                    rescan(&d);
                    if need_history {
                        rescan_history(&d);
                    }
                }
                Reply::ok()
            }
            Request::Start { what, geometry } => {
                let (about, r) = match what {
                    What::Meeting => (About::Meeting, start_meeting(&d)),
                    What::Screen => (About::Screen, start_screen(&d, geometry)),
                };
                reply_of_start(&d, about, r)
            }
            Request::Stop { what } => stop(&d, what),
            Request::Mark { note, kind, at } => reply_of(mark(&d, note, kind, at)),
            Request::PromptMark { anchor } => {
                reply_of(prompt_mark(&d, anchor).map(|()| String::new()))
            }
            Request::EditMark {
                dir,
                index,
                note,
                kind,
            } => reply_of(edit_mark(&d, dir, index, note, kind)),
            Request::SetTitle { dir, title } => reply_of(set_title(&d, dir, title)),
            Request::Queue { dir } => {
                let p = paths::expand(&dir);
                let live = d.lock().meeting.as_ref().map(|m| m.info.dir.clone());
                if live.is_some_and(|l| paths::same(Path::new(&l), &p)) {
                    Reply::err("that meeting is still recording; it is queued when it stops")
                } else if library::chunks(&p).is_empty() {
                    Reply::err(format!("{} has no chunk-*.wav files", paths::tilde(&p)))
                } else {
                    enqueue(&d, &p.display().to_string());
                    Reply::msg("queued for a transcript")
                }
            }
            Request::Forget { dir } => {
                let mut st = d.lock();
                let dropped = st.queue.forget(&dir);
                save_queue(&st);
                refresh(&mut st);
                drop(st);
                flush(&d);
                if dropped {
                    Reply::ok()
                } else {
                    Reply::err("nothing to forget (a running transcript cannot be dropped)")
                }
            }
            Request::QueueBrief { dir } => {
                let p = paths::expand(&dir);
                let p = p.canonicalize().unwrap_or(p);
                if library::transcript(&p).is_none() {
                    Reply::err(format!("{} has no transcript.md yet", paths::tilde(&p)))
                } else {
                    enqueue_brief(&d, &p.display().to_string());
                    Reply::msg("queued for a brief")
                }
            }
            Request::ForgetBrief { dir } => {
                let mut st = d.lock();
                let dropped = st.brief_queue.forget(&dir);
                save_brief_queue(&st);
                refresh(&mut st);
                drop(st);
                flush(&d);
                if dropped {
                    Reply::ok()
                } else {
                    Reply::err("nothing to forget (a running brief cannot be dropped)")
                }
            }
            Request::Rescan => {
                {
                    let mut st = d.lock();
                    st.stt_backend = crate::stt::resolve_backend(&st.cfg)
                        .kind()
                        .map(String::from);
                    sync_dictation(&mut st);
                    write_dictation_state(&st);
                    refresh(&mut st);
                }
                rescan(&d);
                rescan_history(&d);
                Reply::ok()
            }
            Request::CopyText { text } => {
                if text.len() > MAX_COPY_BYTES {
                    Reply::err("text is too large to copy")
                } else {
                    reply_of(deliver_clipboard(&d, &text, false).map(|()| "copied".into()))
                }
            }
            Request::DictateStart => reply_of(dictate_start(&d)),
            Request::DictateStop => reply_of(dictate_stop(&d)),
            Request::DictateCancel => reply_of(dictate_cancel(&d)),
            Request::DictateToggle => reply_of(dictate_toggle(&d)),
            Request::DictateCopy { id } => reply_of(dictate_copy(&d, &id)),
            Request::DictatePaste { id } => reply_of(dictate_paste(&d, &id)),
            Request::DictateToggleHistory => reply_of(dictate_toggle_history(&d)),
            Request::Progress {
                dir,
                done,
                total,
                done_secs,
                total_secs,
            } => {
                let mut st = d.lock();
                let changed =
                    st.queue
                        .progress(&dir, (done, total), (done_secs, total_secs), now());
                if changed {
                    refresh(&mut st);
                }
                drop(st);
                if changed {
                    flush(&d);
                }
                Reply::ok()
            }
            Request::Finished { dir, ok, error } => {
                let d2 = d.clone();
                std::thread::spawn(move || finish(&d2, &dir, ok, error));
                Reply::ok()
            }
            Request::BriefFinished { dir, ok, error } => {
                let d2 = d.clone();
                std::thread::spawn(move || finish_brief(&d2, &dir, ok, error));
                Reply::ok()
            }
        };
        if !send_line(
            &mut writer,
            &serde_json::to_string(&reply).unwrap_or_default(),
        ) {
            return;
        }
    }
}

// --------------------------------------------------------------- lifecycle

/// Cleans up after a daemon that crashed: ends its recorders' groups,
/// gives back do not disturb, and queues the meeting it was recording.
fn recover(d: &Shared) {
    let Some(live) = std::fs::read_to_string(paths::live_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Live>(&t).ok())
    else {
        return;
    };
    log!("cleaning up after a daemon that did not stop cleanly");
    for pgid in live.pgids() {
        if live.ours(pgid) {
            proc::end_group(pgid);
        }
    }
    if let Some(wav) = &live.dictate_wav {
        let _ = std::fs::remove_file(wav);
    }
    for path in &live.saving {
        let _ = std::fs::remove_file(normalized(Path::new(path)));
    }
    if live.dnd_held {
        live.dnd_via.unwrap_or(Dnd::Swaync).set(false);
    }
    // Whoever was recording may think it still does.
    let mut lost = vec![];
    if let Some(dir) = &live.meeting {
        let e = "Logbook stopped unexpectedly, and the meeting's recording with it";
        lost.push((About::Meeting, "Meeting recording ended", e, dir.clone()));
    }
    if let Some(path) = &live.screen {
        let e = "Logbook stopped unexpectedly, and the screen capture with it";
        lost.push((About::Screen, "Screen recording ended", e, path.clone()));
    }
    for (about, title, e, path) in lost {
        d.lock().problems.set(about, e);
        let body = format!("{e} \u{b7} {}", paths::tilde(Path::new(&path)));
        std::thread::spawn(move || notify(title, &body, "dialog-error"));
    }
    if let Some(dir) = live.meeting {
        let transcribe = d.lock().cfg.meeting.transcribe;
        if transcribe && library::audio_secs(Path::new(&dir)) >= HEARD {
            enqueue(d, &dir);
        }
    }
    // Last: until the queue has the meeting, this does.
    let _ = std::fs::remove_file(paths::live_file());
}

/// Stops everything on SIGTERM, SIGINT or SIGHUP (on Windows a console
/// close, logoff or shutdown) and exits, so a stopped service or a logout
/// never leaves a recorder running or do not disturb on.
fn shutdown(d: &Shared, sig: i32) -> ! {
    // Whatever goes wrong in here, the daemon does not stay behind deaf to
    // the next signal, still recording.
    let clean = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wind_down(d, sig)));
    std::process::exit(if clean.is_ok() { 0 } else { 1 });
}

fn wind_down(d: &Shared, sig: i32) {
    d.lock().closing = true;
    log!("stopping on signal {sig}");
    // Both at once: systemd gives the whole thing 20 seconds.
    std::thread::scope(|s| {
        s.spawn(|| end_meeting(d));
        s.spawn(|| end_screen(d, Duration::from_secs(5)));
        s.spawn(|| end_dictate(d));
    });
    // Recorders that other threads are starting or stopping.
    let until = Instant::now() + SHUTDOWN_WAIT;
    let mut st = d.lock();
    while st.inflight > 0 && Instant::now() < until {
        st =
            d.cv.wait_timeout(st, Duration::from_millis(200))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
    }
    let late = st.meeting.is_some();
    let late_dictate = st.dictate_run.is_some() || st.dictate_transcribing.is_some();
    let direct = st.direct.take();
    let brief_direct = st.brief_direct.take();
    let saving: Vec<(PathBuf, Option<i32>)> = st
        .saving
        .iter()
        .map(|s| (PathBuf::from(&s.info.path), s.pgid))
        .collect();
    drop(st);
    if late {
        // One that was starting when the signal came.
        end_meeting(d);
    }
    if late_dictate {
        end_dictate(d);
    }
    if let Some((_, mut t)) = direct {
        t.stop(Sig::Term, Duration::from_secs(2));
    }
    if let Some((_, mut b)) = brief_direct {
        b.stop(Sig::Term, Duration::from_secs(2));
    }
    for (path, pgid) in saving {
        if let Some(pgid) = pgid {
            proc::end_group(pgid);
        }
        let _ = std::fs::remove_file(normalized(&path));
    }
    {
        let _g = d.dnd.lock().unwrap_or_else(|e| e.into_inner());
        let (held, via) = {
            let st = d.lock();
            (st.dnd_held, st.dnd_via)
        };
        if held {
            via.unwrap_or(Dnd::Swaync).set(false);
        }
    }
    {
        let st = d.lock();
        save_queue(&st);
        save_brief_queue(&st);
    }
    let _ = std::fs::remove_file(paths::live_file());
    let _ = std::fs::remove_file(paths::socket_path());
}

#[cfg(unix)]
fn block_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

/// Calls [`shutdown`] when the daemon is told to stop: one thread waits
/// for the signals every other thread blocks.
#[cfg(unix)]
fn on_stop(d: &Shared, set: libc::sigset_t) {
    let d = d.clone();
    std::thread::spawn(move || loop {
        let mut sig: libc::c_int = 0;
        if unsafe { libc::sigwait(&set, &mut sig) } == 0 {
            shutdown(&d, sig);
        }
    });
}

/// Windows tells a console program to stop with a control event, on a
/// thread of its own.
#[cfg(windows)]
fn on_stop(d: &Shared) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    static DAEMON: std::sync::OnceLock<Shared> = std::sync::OnceLock::new();
    unsafe extern "system" fn handler(event: u32) -> i32 {
        match DAEMON.get() {
            Some(d) => shutdown(d, event as i32),
            None => 0,
        }
    }
    if DAEMON.set(d.clone()).is_ok() {
        // SAFETY: the handler lives for the whole program.
        unsafe {
            SetConsoleCtrlHandler(Some(handler), 1);
        }
    }
}

pub fn run() -> Result<i32> {
    // Blocked before any thread starts, so only the signal thread takes
    // them. std's process spawn empties the mask in each child.
    #[cfg(unix)]
    let set = block_signals();
    proc::private_files();
    let listener = Arc::new(Listener::bind()?);
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = &cfg_error {
        log!("{e}");
    }
    let queue = load_queue();
    let brief_queue = load_brief_queue();
    let stt_backend = crate::stt::resolve_backend(&cfg).kind().map(String::from);
    let (dictate_history_enabled, dictate_history_paused) =
        load_dictate_history_prefs(cfg.dictate.history, cfg_error.is_some());
    let initial_dictation = if stt_backend.is_some() && stt_backend.as_deref() != Some("voxtype") {
        Dictation::Idle
    } else {
        Dictation::Stopped
    };
    let d: Shared = Arc::new(Daemon {
        state: Mutex::new(State {
            cfg,
            cfg_error,
            meeting: None,
            starting: false,
            screen: None,
            saving: vec![],
            retiring: vec![],
            inflight: 0,
            closing: false,
            dictation: initial_dictation,
            vox_dictation: Dictation::Stopped,
            native_dictation: None,
            dictate_run: None,
            dictate_transcribing: None,
            dictate_seq: 0,
            dictate_starting: false,
            stt_backend: stt_backend.clone(),
            dictate_history_enabled,
            dictate_history_paused,
            mic: vec![],
            mic_known: false,
            vox_since: None,
            queue,
            direct: None,
            brief_queue,
            brief_direct: None,
            recordings: vec![],
            history: History::default(),
            dnd_held: false,
            dnd_via: None,
            dnd_retry: None,
            dnd_tries: 0,
            problems: Problems::default(),
            snap: Snapshot::default(),
            levels: vec![],
            bar_line: String::new(),
            bar_seq: 0,
            snap_seq: 0,
            pending: None,
            board_started: None,
            visible: false,
            our_pids: vec![],
            graph: None,
        }),
        cv: Condvar::new(),
        outbox: Mutex::new(Outbox::default()),
        wav_cache: Mutex::new(None),
        dnd: Mutex::new(()),
        meta: Mutex::new(()),
        history_scan: Mutex::new(()),
        library_scan: Mutex::new(library::ScanCache::default()),
        history_watched: AtomicBool::new(false),
        looking: Mutex::new(()),
        looking_brief: Mutex::new(()),
        #[cfg(target_os = "linux")]
        clipboard: crate::clipboard::Clipboard::start(),
    });
    write_dictation_state(&d.lock());
    #[cfg(unix)]
    on_stop(&d, set);
    #[cfg(windows)]
    on_stop(&d);
    recover(&d);
    {
        let mut st = d.lock();
        refresh(&mut st);
    }
    flush(&d);
    rescan(&d);
    rescan_history(&d);
    {
        let d = d.clone();
        std::thread::Builder::new()
            .name("logbook-mic".into())
            .spawn(move || {
                crate::micwatch::watch(move |g| {
                    let mut st = d.lock();
                    if st.graph == g {
                        return;
                    }
                    st.graph = g;
                    let before = st.mic.clone();
                    let known = st.mic_known;
                    recompute_mic(&mut st);
                    let changed = st.mic != before || st.mic_known != known;
                    if changed {
                        refresh(&mut st);
                    }
                    if vox_due(&st).is_some() {
                        d.cv.notify_all();
                    }
                    drop(st);
                    if changed {
                        flush(&d);
                    }
                })
            })?;
    }
    #[cfg(target_os = "linux")]
    {
        let d = d.clone();
        std::thread::spawn(move || {
            crate::voxwatch::watch(|state| {
                let mut st = d.lock();
                st.vox_dictation = state;
                let changed = sync_dictation(&mut st);
                if changed {
                    write_dictation_state(&st);
                    recompute_mic(&mut st);
                    refresh(&mut st);
                    if vox_due(&st).is_some() {
                        d.cv.notify_all();
                    }
                }
                drop(st);
                if changed {
                    flush(&d);
                }
            })
        });
    }
    #[cfg(target_os = "linux")]
    {
        let d = d.clone();
        std::thread::spawn(move || {
            crate::voxwatch::watch_history(
                |active| d.history_watched.store(active, Ordering::Release),
                || rescan_history(&d),
            )
        });
    }
    #[cfg(target_os = "linux")]
    {
        let d = d.clone();
        std::thread::spawn(move || {
            crate::cfgwatch::watch(&paths::config_file(), || config_changed(&d))
        });
    }
    {
        let d = d.clone();
        std::thread::spawn(move || ticker(d));
    }
    pump(&d);
    pump_brief(&d);
    log!("listening on {}", paths::socket_path().display());
    loop {
        match listener.accept() {
            Ok(stream) => {
                let d = d.clone();
                let l = listener.clone();
                std::thread::spawn(move || handle(d, &l, stream));
            }
            Err(e) => {
                log!("accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_stops_growing_is_noticed_once() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut g = Growth::new("a");
        assert!(!g.went_silent("a", 100, at(1)));
        assert!(!g.went_silent("a", 100, at(3)));
        assert!(g.went_silent("a", 100, at(6)));
        assert!(!g.went_silent("a", 100, at(9)));
        assert!(!g.went_silent("a", 200, at(10)));
        // The next chunk starts over.
        assert!(!g.went_silent("a", 200, at(14)));
        assert!(!g.went_silent("b", 200, at(15)));
        assert!(!g.went_silent("b", 200, at(19)));
        assert!(g.went_silent("b", 200, at(20)));
    }

    #[test]
    fn meetings_in_the_same_second_get_folders_of_their_own() {
        let root = std::env::temp_dir().join(format!("logbook-mf-{}", std::process::id()));
        let (a, _) = meeting_folder(&root, 1_790_000_000.0).unwrap();
        let (b, t) = meeting_folder(&root, 1_790_000_000.0).unwrap();
        assert_ne!(a, b);
        assert_eq!(t, 1_790_000_001.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_crashed_daemons_record_from_before_still_reads() {
        let l: Live =
            serde_json::from_str(r#"{"meeting":"/m","meeting_pgid":7,"dnd_held":true}"#).unwrap();
        assert_eq!(l.meeting_pgid, Some(7));
        assert!(l.dnd_held && l.other_pgids.is_empty());
    }

    #[test]
    fn board_visible_skips_history_only_when_watched_and_known() {
        assert!(!should_rescan_history(true, true));
        assert!(should_rescan_history(true, false));
        assert!(should_rescan_history(false, true));
        assert!(should_rescan_history(false, false));
    }
}
