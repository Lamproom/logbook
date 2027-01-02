//! Command-line entry points.

use anyhow::{anyhow, Result};
use logbook_core::config::Config;
use logbook_core::library::MarkKind;
use logbook_core::model::{BriefState, Dictation, JobState, Kind, Snapshot, Transcript};
use logbook_core::protocol::{Request, SubKind, What};
use logbook_core::{library, now, paths, time, yard};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

const HELP: &str = "\
logbook: an On Air lamp for waybar and Gantry, with meetings, screen captures,
dictation, agent-ready transcripts, and post-transcribe briefs behind it

Usage:
  logbook toggle [--center]           open or close the drawer from the clicked icon
  logbook show [--center] | hide      open or close the drawer
  logbook toggle meeting|screen       start or stop a recording (screen asks
                                      Lineside, else slurp, for a region)
  logbook start meeting|screen        start a recording
  logbook stop [meeting|screen]       stop one recording, or everything
  logbook mark [--kind K] [--at S] [NOTE...]
                                      mark this moment with an optional tag and aside
  logbook mark --prompt [--center]    open the anchored quick-note popover
  logbook frame [recording|latest] [--at MM:SS] [--json]
                                      grab a frame from a screen capture to Lineside
  logbook greenroom [--meeting TITLE] [--join-url URL] [--device PATH]
                                      check your camera, mic and lights before a
                                      call; Join lets the camera go first
  logbook dictate [toggle|start|stop|cancel|status]
                                      dictate via the configured STT backend
  logbook dictate history [--json]    what was dictated lately
  logbook queue <dir>                 queue a meeting folder for a transcript
  logbook transcribe <dir>            transcribe a meeting folder now
  logbook brief [dir|latest]          generate brief.md + brief.json (preserves raw)
  logbook queue-brief <dir>           queue a meeting folder for a brief
  logbook show [dir|latest] [--json|--raw|--brief|--marks|--for-agent]
                                      inspect a meeting's artifacts
  logbook copy [dir|latest] [--brief|--for-agent|--path]
                                      copy transcript, brief, agent packet, or path
  logbook followups [dir|latest] [--apply]
                                      list (or add to Waybill) candidate follow-ups
  logbook sync-append [dir|latest] [--target PATH] [--dry-run]
                                      idempotently append brief bullets to a sync note
  logbook meta [dir|latest] --title T set or override a meeting's title
  logbook list [--json]               recent recordings
  logbook bar                         the waybar/Gantry module (prints JSON lines)
  logbook status [--json]             what is recording and who has the mic
  logbook doctor [--json]             check the setup
  logbook restart                     restart the daemon and the drawer (an
                                      upgrade needs it), unless one records
  logbook setup [--systemd]           add transcribe + brief tasks to Switchyard,
                                      and with --systemd a user service
  logbook daemon                      run the daemon in the foreground
  logbook --version

Config: ~/.config/logbook/config.toml
";

/// How a transcript runs without Switchyard.
const DIRECT: &str = if cfg!(windows) {
    "at below normal priority"
} else {
    "under lowprio"
};

/// The drawer and the Linux desktop's helpers (systemd, do not disturb, waybar,
/// compositor IPC) are Linux only for now.
const LINUX: bool = cfg!(target_os = "linux");

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// The boolean flags a command takes.
fn flags(command: &str) -> &'static [&'static str] {
    match command {
        "toggle" | "show" => &[
            "--center",
            "--json",
            "--raw",
            "--brief",
            "--marks",
            "--for-agent",
        ],
        "mark" => &["--prompt", "--center"],
        "frame" => &["--json"],
        "copy" => &["--brief", "--for-agent", "--path"],
        "followups" => &["--apply"],
        "sync-append" => &["--dry-run"],
        "list" | "ls" | "status" | "doctor" | "dictate" => &["--json"],
        "setup" => &["--systemd"],
        _ => &[],
    }
}

/// Flags that consume the next argument (or accept `--flag=value`).
fn value_flags(command: &str) -> &'static [&'static str] {
    match command {
        "mark" => &["--kind", "--at"],
        "frame" => &["--at"],
        "sync-append" => &["--target"],
        "meta" => &["--title"],
        _ => &[],
    }
}

type ParsedOpts<'a> = (Vec<&'a str>, Vec<(&'static str, String)>);

/// Parses value-taking flags cleanly alongside boolean flags and positional words.
fn parse_opts<'a>(
    command: &str,
    args: &'a [String],
    allow_arbitrary_words: bool,
) -> Result<ParsedOpts<'a>> {
    let bools = flags(command);
    let vals = value_flags(command);
    let mut pos = vec![];
    let mut kv = vec![];
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            for rest in &args[i + 1..] {
                pos.push(rest.as_str());
            }
            break;
        }
        if let Some(vf) = vals.iter().copied().find(|v| *v == a) {
            let Some(next) = args.get(i + 1) else {
                return Err(anyhow!("`{vf}` needs a value"));
            };
            kv.push((vf, next.clone()));
            i += 2;
            continue;
        }
        if let Some((k, v)) = a.split_once('=') {
            if let Some(vf) = vals.iter().copied().find(|name| *name == k) {
                kv.push((vf, v.to_string()));
                i += 1;
                continue;
            }
        }
        if a.starts_with('-') {
            if bools.contains(&a) {
                i += 1;
                continue;
            }
            if !allow_arbitrary_words {
                return Err(anyhow!("`logbook {command}` does not take `{a}`"));
            }
        }
        pos.push(a);
        i += 1;
    }
    Ok((pos, kv))
}

fn opt_value(kv: &[(&str, String)], key: &str) -> Option<String> {
    kv.iter()
        .rev()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.clone())
}

#[cfg(test)]
fn words<'a>(command: &str, args: &'a [String]) -> Result<Vec<&'a str>> {
    Ok(parse_opts(command, args, false)?.0)
}

pub fn run(args: &[String]) -> Result<i32> {
    let rest = args.get(1..).unwrap_or(&[]);
    let first = args.first().map(String::as_str);
    let what = |wlist: &[&str]| -> Result<Option<What>> {
        match wlist.first() {
            None => Ok(None),
            Some(w) => What::parse(w)
                .map(Some)
                .ok_or_else(|| anyhow!("`{w}` is not meeting or screen")),
        }
    };
    match first {
        None | Some("help" | "-h" | "--help") => {
            print!("{HELP}");
            Ok(0)
        }
        Some("-V" | "--version" | "version") => {
            println!("logbook {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some("daemon") => crate::daemon::run(),
        Some("bar") => bar(),
        Some("toggle") => {
            let (wlist, _) = parse_opts("toggle", rest, false)?;
            match what(&wlist)? {
                Some(w) => toggle_recording(w),
                None => open(true, rest),
            }
        }
        Some("show") => {
            let (wlist, _) = parse_opts("show", rest, false)?;
            let inspect = flag(rest, "--json")
                || flag(rest, "--raw")
                || flag(rest, "--brief")
                || flag(rest, "--marks")
                || flag(rest, "--for-agent")
                || !wlist.is_empty();
            if inspect {
                show_meeting(wlist.first().copied(), rest)
            } else {
                open(false, rest)
            }
        }
        Some("hide") => {
            let _ = logbook_core::protocol::request_if_running(
                &Request::Hide,
                Duration::from_secs(15),
            )?;
            Ok(0)
        }
        Some("start") => {
            let (wlist, _) = parse_opts("start", rest, false)?;
            match what(&wlist)? {
                Some(w) => start(w),
                None => Err(anyhow!("usage: logbook start meeting|screen")),
            }
        }
        Some("stop") => {
            let (wlist, _) = parse_opts("stop", rest, false)?;
            match logbook_core::protocol::request_if_running(
                &Request::Stop {
                    what: what(&wlist)?,
                },
                Duration::from_secs(15),
            )? {
                Some(r) => match r.error {
                    Some(e) => Err(anyhow!(e)),
                    None => {
                        if let Some(m) = r.message.filter(|m| !m.is_empty()) {
                            println!("{m}");
                        }
                        Ok(0)
                    }
                },
                None => {
                    println!("nothing is recording");
                    Ok(0)
                }
            }
        }
        Some("mark") => {
            let (wlist, kv) = parse_opts("mark", rest, true)?;
            if flag(rest, "--prompt") {
                if !LINUX {
                    return Err(anyhow!(
                        "the quick-note popover is not on this platform yet"
                    ));
                }
                let (cfg, _) = Config::load();
                let anchor = anchor(&cfg.bar.namespace, flag(rest, "--center"));
                return say_ensuring(Request::PromptMark { anchor });
            }
            let kind = match opt_value(&kv, "--kind") {
                Some(s) => Some(MarkKind::parse(&s).ok_or_else(|| {
                    anyhow!("unknown mark kind `{s}` (mark, decision, action, question, quote)")
                })?),
                None => None,
            };
            let at = match opt_value(&kv, "--at") {
                Some(s) => Some(
                    s.parse::<f64>()
                        .map_err(|_| anyhow!("`--at` expects seconds, got `{s}`"))?,
                ),
                None => None,
            };
            let joined = wlist.join(" ");
            let note = (!joined.trim().is_empty()).then(|| joined.trim().to_string());
            say_ensuring(Request::Mark { note, kind, at })
        }
        Some("greenroom") => greenroom(rest),
        Some("frame") => frame(rest),
        Some("dictate") => {
            let (wlist, _) = parse_opts("dictate", rest, false)?;
            let action = wlist.first().copied().unwrap_or("toggle");
            match action {
                "toggle" => say_ensuring(Request::DictateToggle),
                "start" => say_ensuring(Request::DictateStart),
                "stop" => say_ensuring(Request::DictateStop),
                "cancel" => say_ensuring(Request::DictateCancel),
                "status" => {
                    let s = snapshot_ensuring()?;
                    println!("{}", s.dictation.as_str());
                    Ok(0)
                }
                "history" => dictate_history(flag(rest, "--json")),
                other => Err(anyhow!(
                    "unknown dictate action `{other}` (use toggle, start, stop, cancel, status, or history)"
                )),
            }
        }
        Some("queue") => {
            let (wlist, _) = parse_opts("queue", rest, false)?;
            let dir = wlist
                .first()
                .ok_or_else(|| anyhow!("usage: logbook queue <dir>"))?;
            let dir = paths::expand(dir);
            let dir = dir.canonicalize().unwrap_or(dir);
            say_ensuring(Request::Queue {
                dir: dir.display().to_string(),
            })
        }
        Some("transcribe") => {
            let (wlist, _) = parse_opts("transcribe", rest, false)?;
            let dir = wlist
                .first()
                .ok_or_else(|| anyhow!("usage: logbook transcribe <dir>"))?;
            crate::transcribe::run(dir)
        }
        Some("brief") => {
            let (wlist, _) = parse_opts("brief", rest, false)?;
            let dir = resolve_meeting(wlist.first().copied(), false)?;
            crate::brief::run(&dir.display().to_string())
        }
        Some("queue-brief") => {
            let (wlist, _) = parse_opts("queue-brief", rest, false)?;
            let dir = wlist
                .first()
                .ok_or_else(|| anyhow!("usage: logbook queue-brief <dir>"))?;
            let dir = paths::expand(dir);
            let dir = dir.canonicalize().unwrap_or(dir);
            say_ensuring(Request::QueueBrief {
                dir: dir.display().to_string(),
            })
        }
        Some("followups") => {
            let (wlist, _) = parse_opts("followups", rest, false)?;
            let dir = resolve_meeting(wlist.first().copied(), true)?;
            crate::brief::followups(&dir, flag(rest, "--apply"))
        }
        Some("sync-append") => {
            let (wlist, kv) = parse_opts("sync-append", rest, false)?;
            let dir = resolve_meeting(wlist.first().copied(), true)?;
            let target = opt_value(&kv, "--target");
            let msg = crate::brief::sync_append(&dir, target.as_deref(), flag(rest, "--dry-run"))?;
            print!("{msg}");
            if !msg.ends_with('\n') {
                println!();
            }
            Ok(0)
        }
        Some("meta") => {
            let (wlist, kv) = parse_opts("meta", rest, false)?;
            let title = opt_value(&kv, "--title")
                .ok_or_else(|| anyhow!("usage: logbook meta [dir|latest] --title <TITLE>"))?;
            let dir = match wlist.first().copied() {
                None => None,
                // The daemon has a working folder of its own.
                Some(d) => Some(resolve_meeting(Some(d), false)?.display().to_string()),
            };
            say_ensuring(Request::SetTitle { dir, title })
        }
        Some("list" | "ls") => {
            let _ = parse_opts("list", rest, false)?;
            list(flag(rest, "--json"))
        }
        Some("copy") => {
            let (wlist, _) = parse_opts("copy", rest, false)?;
            copy(wlist.first().copied(), rest)
        }
        Some("status") => {
            let _ = parse_opts("status", rest, false)?;
            status(flag(rest, "--json"))
        }
        Some("doctor") => {
            let _ = parse_opts("doctor", rest, false)?;
            doctor(flag(rest, "--json"))
        }
        Some("restart") => {
            let _ = parse_opts("restart", rest, false)?;
            restart()
        }
        Some("setup") => {
            let _ = parse_opts("setup", rest, false)?;
            setup(flag(rest, "--systemd"))
        }
        Some(other) => Err(anyhow!("unknown command `{other}` (try `logbook --help`)")),
    }
}

fn request_ensuring(req: &Request) -> Result<logbook_core::protocol::Reply> {
    match logbook_core::protocol::request_if_running(req, Duration::from_secs(15))? {
        Some(r) => Ok(r),
        None => {
            ensure_daemon()?;
            logbook_core::protocol::request(req)
        }
    }
}

fn send_ensuring(req: &Request) -> Result<Option<String>> {
    let r = request_ensuring(req)?;
    match r.error {
        Some(e) => Err(anyhow!(e)),
        None => Ok(r.message),
    }
}

/// Sends a request (starting the daemon only if unreachable) and prints what it said.
fn say_ensuring(req: Request) -> Result<i32> {
    if let Some(m) = send_ensuring(&req)? {
        if !m.is_empty() {
            println!("{m}");
        }
    }
    Ok(0)
}

fn snapshot_ensuring() -> Result<Snapshot> {
    request_ensuring(&Request::Snapshot)?
        .snapshot
        .map(|s| *s)
        .ok_or_else(|| anyhow!("the daemon did not answer"))
}

/// Resolves `dir`, `"latest"`, or `None` to a meeting folder.
fn resolve_meeting(dir: Option<&str>, prefer_brief: bool) -> Result<PathBuf> {
    match dir {
        Some(d) if d != "latest" => {
            let p = paths::expand(d);
            Ok(p.canonicalize().unwrap_or(p))
        }
        _ => {
            let recs = recordings();
            let chosen = if prefer_brief {
                recs.iter()
                    .find(|r| r.kind == Kind::Meeting && r.brief_path.is_some())
                    .or_else(|| {
                        recs.iter()
                            .find(|r| r.kind == Kind::Meeting && r.transcript_path.is_some())
                    })
            } else {
                recs.iter()
                    .find(|r| r.kind == Kind::Meeting && r.transcript_path.is_some())
                    .or_else(|| recs.iter().find(|r| r.kind == Kind::Meeting))
            };
            let Some(r) = chosen else {
                return Err(anyhow!("no meeting recordings found"));
            };
            Ok(PathBuf::from(&r.path))
        }
    }
}

fn resolve_screen(arg: Option<&str>) -> Result<PathBuf> {
    match arg {
        None | Some("latest") => {
            let recs = recordings();
            let Some(r) = recs.iter().find(|r| r.kind == Kind::Screen) else {
                return Err(anyhow!("no screen recordings found"));
            };
            Ok(PathBuf::from(&r.path))
        }
        Some(s) => {
            let p = paths::expand(s);
            if p.is_file() {
                return Ok(p.canonicalize().unwrap_or(p));
            }
            let (cfg, _) = Config::load();
            let in_dir = cfg.screen_dir().join(s);
            if in_dir.is_file() {
                return Ok(in_dir.canonicalize().unwrap_or(in_dir));
            }
            Err(anyhow!("screen recording not found: {s}"))
        }
    }
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn create_private_temp_png() -> Result<TempFile> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = paths::runtime_dir();
    if let Some(p) = paths::runtime_dir_problem(&dir) {
        return Err(anyhow!("{p}"));
    }
    std::fs::create_dir_all(&dir)?;
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("frame-{pid}-{seq}.png"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(_) => return Ok(TempFile(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow!("cannot create {}: {e}", path.display())),
        }
    }
    Err(anyhow!("cannot allocate a temporary frame file"))
}

fn frame(args: &[String]) -> Result<i32> {
    let (wlist, kv) = parse_opts("frame", args, false)?;
    if wlist.len() > 1 {
        return Err(anyhow!(
            "usage: logbook frame [recording|latest] [--at MM:SS] [--json]"
        ));
    }
    let video = resolve_screen(wlist.first().copied())?;
    let secs = match opt_value(&kv, "--at") {
        Some(raw) => time::parse_timestamp(&raw)
            .ok_or_else(|| anyhow!("invalid `--at` timestamp `{raw}` (use MM:SS or seconds)"))?,
        None => 0.0,
    };
    let file_name = video
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(dur) = logbook_core::media::read_mp4(&video).filter(|d| *d > 0.0) {
        if secs > dur + 0.5 {
            return Err(anyhow!(
                "timestamp {} is past the end of {} ({})",
                time::frame_clock(secs),
                file_name,
                time::length(dur)
            ));
        }
    }
    if paths::which("ffmpeg").is_none() {
        return Err(anyhow!("ffmpeg is not installed"));
    }
    if paths::which("lineside").is_none() {
        return Err(anyhow!("lineside is not installed"));
    }
    let tmp = create_private_temp_png()?;
    let secs_arg = time::format_source_secs(secs);
    let ff = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-y",
            "-loglevel",
            "error",
            "-ss",
            &secs_arg,
            "-i",
        ])
        .arg(&video)
        .args(["-frames:v", "1"])
        .arg(&tmp.0)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| anyhow!("cannot run ffmpeg: {e}"))?;
    if !ff.status.success() {
        let err = String::from_utf8_lossy(&ff.stderr);
        let msg = err.trim();
        return Err(if msg.is_empty() {
            anyhow!("ffmpeg exited with {}", ff.status)
        } else {
            anyhow!("ffmpeg: {msg}")
        });
    }
    if !std::fs::metadata(&tmp.0).is_ok_and(|m| m.len() > 0) {
        return Err(anyhow!("no frame at {}", time::frame_clock(secs)));
    }
    let stem = video
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name.clone());
    let at_label = time::frame_clock(secs);
    let what = format!("{stem} at {at_label}");
    let clean_file = file_name.replace(['\r', '\n', '\0'], "");
    let from = format!("logbook:{clean_file}@{secs_arg}");
    let mut cmd = std::process::Command::new("lineside");
    cmd.arg("add")
        .arg(&tmp.0)
        .args(["--app", "logbook", "--what", &what, "--from", &from])
        .stdin(std::process::Stdio::null());
    if flag(args, "--json") {
        cmd.arg("--json");
    }
    let out = cmd
        .output()
        .map_err(|e| anyhow!("cannot run lineside: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.trim();
        return Err(if msg.is_empty() {
            anyhow!("lineside add exited with {}", out.status)
        } else {
            anyhow!("lineside: {msg}")
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    Ok(0)
}

fn show_meeting(dir: Option<&str>, args: &[String]) -> Result<i32> {
    let path = resolve_meeting(dir, flag(args, "--brief"))?;
    if flag(args, "--json") {
        let meta = library::read_meta(&path);
        let marks = library::read_marks(&path);
        let brief = library::read_brief_json(&path);
        let tx_path = library::transcript(&path);
        let brief_path = library::brief_path(&path);
        let payload = serde_json::json!({
            "dir": path.display().to_string(),
            "meta": meta,
            "marks": marks,
            "transcript_path": tx_path.map(|p| p.display().to_string()),
            "brief_path": brief_path.map(|p| p.display().to_string()),
            "brief": brief,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }
    if flag(args, "--marks") {
        let marks = library::read_marks(&path);
        if marks.is_empty() {
            println!("No marks.");
            return Ok(0);
        }
        for (i, m) in marks.iter().enumerate() {
            let note = m.note.as_deref().unwrap_or("(bare bookmark)");
            println!(
                "M{}  {}  {:<9} {}",
                i + 1,
                time::clock(m.at),
                m.kind.as_str(),
                note
            );
        }
        return Ok(0);
    }
    if flag(args, "--for-agent") {
        print!(
            "{}",
            crate::brief::agent_packet(&path, flag(args, "--raw"))?
        );
        return Ok(0);
    }
    if flag(args, "--brief") {
        let bp = library::brief_path(&path)
            .ok_or_else(|| anyhow!("{} has no brief.md yet", paths::tilde(&path)))?;
        print!("{}", std::fs::read_to_string(bp)?);
        return Ok(0);
    }
    if flag(args, "--raw") {
        let tp = library::transcript(&path)
            .ok_or_else(|| anyhow!("{} has no transcript.md yet", paths::tilde(&path)))?;
        print!("{}", std::fs::read_to_string(tp)?);
        return Ok(0);
    }
    if let Some(bp) = library::brief_path(&path) {
        print!("{}", std::fs::read_to_string(bp)?);
        return Ok(0);
    }
    let tp = library::transcript(&path)
        .ok_or_else(|| anyhow!("{} has no transcript or brief yet", paths::tilde(&path)))?;
    print!("{}", std::fs::read_to_string(tp)?);
    Ok(0)
}

/// The user service `logbook setup --systemd` installs.
const SERVICE: &str = "logbook.service";

/// Whether the user service is installed.
#[cfg(target_os = "linux")]
fn service_installed() -> bool {
    bar_anchor::setup::installed(SERVICE).is_some()
}

#[cfg(not(target_os = "linux"))]
fn service_installed() -> bool {
    false
}

/// Asks the daemon to end and waits until it has let go of its lock. Its
/// socket goes before that, while it still ends its children and gives back
/// do not disturb, and a daemon started then would find the lock held.
#[cfg(unix)]
fn end_daemon(pid: i32) -> Result<()> {
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    for _ in 0..400 {
        // Free, or a bar has started the next one already.
        if logbook_core::transport::lock_is_free() || daemon_pid().is_some_and(|p| p != pid) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!("the daemon (pid {pid}) does not end"))
}

/// Ends the running daemon and starts the installed one. The drawer is the
/// daemon's child and goes with it.
fn restart() -> Result<i32> {
    if !cfg!(unix) {
        return Err(anyhow!(
            "restart is not on this platform yet; end the logbook process and run any command"
        ));
    }
    if let Some(s) = snapshot() {
        let busy = s.meeting.is_some()
            || s.screen.is_some()
            || !s.saving.is_empty()
            || matches!(s.dictation, Dictation::Recording | Dictation::Transcribing);
        if busy {
            return Err(anyhow!(
                "Logbook is recording or saving; stop that first, then restart"
            ));
        }
    }
    #[cfg(unix)]
    if let Some(pid) = daemon_pid() {
        // The unit's daemon, not one a bar or a shell started.
        let of_unit = std::process::Command::new("systemctl")
            .args(["--user", "show", "-p", "MainPID", "--value", SERVICE])
            .stderr(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == pid.to_string());
        if of_unit {
            let done = std::process::Command::new("systemctl")
                .args(["--user", "restart", SERVICE])
                .status()?;
            if !done.success() {
                return Err(anyhow!("systemctl could not restart {SERVICE}"));
            }
        } else {
            end_daemon(pid)?;
        }
    }
    ensure_daemon()?;
    println!("restarted");
    Ok(0)
}

/// Starts the daemon when it is not running, through systemd when the user
/// service is installed, and waits for its socket.
fn ensure_daemon() -> Result<()> {
    if logbook_core::transport::daemon_alive() {
        return Ok(());
    }
    if LINUX && service_installed() {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "start", "--no-block", SERVICE])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(50));
            if logbook_core::transport::daemon_alive() {
                return Ok(());
            }
        }
    }
    let exe = paths::exe()?;
    let log = paths::daemon_log();
    std::fs::create_dir_all(paths::state_dir())?;
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own session, so restarting the bar does not take the daemon
        // (and a recording) with it.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
        };
        // No console of its own and none shared with this one, so closing
        // the terminal does not take the daemon (and a recording) with it.
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()?;
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(50));
        if logbook_core::transport::daemon_alive() {
            std::thread::spawn(move || child.wait());
            return Ok(());
        }
        if let Ok(Some(_)) = child.try_wait() {
            continue;
        }
    }
    Err(anyhow!("the daemon did not start; see {}", log.display()))
}

fn anchor(namespace: &str, center: bool) -> Option<bar_anchor::Anchor> {
    let hint = logbook_core::waybar::load_layout()
        .unwrap_or_default()
        .hint();
    bar_anchor::anchor(namespace, hint, center)
}

fn open(toggle: bool, args: &[String]) -> Result<i32> {
    if !LINUX {
        return Err(anyhow!(
            "the drawer is not on this platform yet; `logbook status` shows the same"
        ));
    }
    let (cfg, _) = Config::load();
    // Ask the compositor first: the cursor is still on the icon.
    let anchor = anchor(&cfg.bar.namespace, flag(args, "--center"));
    send_ensuring(&if toggle {
        Request::Toggle { anchor }
    } else {
        Request::Show { anchor }
    })?;
    Ok(0)
}

/// Becomes the green room's window, a drawer program of its own beside the
/// resident drawer: it holds the camera, and its end lets go of it.
#[cfg(target_os = "linux")]
fn greenroom(args: &[String]) -> Result<i32> {
    use std::os::unix::process::CommandExt;
    // Said here, where a shell shows it, before a window opens.
    logbook_core::greenroom::Opts::parse(args).map_err(|e| anyhow!(e))?;
    let bin = board_beside_us().unwrap_or_else(|| "logbook-board".into());
    // A session of its own, so what started it (the drawer, a bar) can end
    // without it. A shell's job leads its group and keeps its terminal.
    unsafe {
        libc::setsid();
    }
    let e = std::process::Command::new(&bin)
        .arg("--greenroom")
        .args(args)
        .exec();
    Err(anyhow!("cannot run {}: {e}", bin.display()))
}

#[cfg(not(target_os = "linux"))]
fn greenroom(_args: &[String]) -> Result<i32> {
    Err(anyhow!("the green room is not on this platform yet"))
}

/// The drawer's program, when it is installed beside this one.
fn board_beside_us() -> Option<PathBuf> {
    paths::exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("logbook-board")))
        .filter(|p| p.exists())
}

/// Chooses the region picker honoring `screen.picker` (`auto`, `lineside`, or
/// `slurp`).
pub(crate) fn resolve_picker(
    configured: &str,
    has_lineside: bool,
    has_slurp: bool,
) -> Result<&'static str> {
    match configured.trim().to_ascii_lowercase().as_str() {
        "auto" | "" => {
            if has_lineside {
                Ok("lineside")
            } else if has_slurp {
                Ok("slurp")
            } else {
                Err(anyhow!(
                    "no region picker found (install lineside or slurp)"
                ))
            }
        }
        "lineside" => {
            if has_lineside {
                Ok("lineside")
            } else {
                Err(anyhow!("lineside is not installed"))
            }
        }
        "slurp" => {
            if has_slurp {
                Ok("slurp")
            } else {
                Err(anyhow!("slurp is not installed"))
            }
        }
        other => Err(anyhow!(
            "unknown screen.picker `{other}` (use auto, lineside, or slurp)"
        )),
    }
}

/// Asks for a region honoring `screen.picker`. Both `lineside pick` and
/// `slurp` print `X,Y WxH`. `None` when the user cancelled.
fn region(picker: &str) -> Result<Option<String>> {
    let chosen = resolve_picker(
        picker,
        paths::which("lineside").is_some(),
        paths::which("slurp").is_some(),
    )?;
    if chosen == "lineside" {
        let out = std::process::Command::new("lineside")
            .args([
                "pick",
                "--prompt",
                "Logbook records this part of the screen",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| anyhow!("cannot run lineside: {e}"))?;
        // A cancelled pick exits 1 and says nothing.
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            if said.trim().is_empty() {
                return Ok(None);
            }
            return Err(anyhow!("{}", said.trim()));
        }
        let g = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok((!g.is_empty()).then_some(g));
    }
    let out = std::process::Command::new("slurp")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| anyhow!("cannot run slurp: {e}"))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        // Escape; anything else is worth saying.
        if said.trim().is_empty() || said.to_lowercase().contains("cancel") {
            return Ok(None);
        }
        return Err(anyhow!("slurp: {}", said.trim()));
    }
    let g = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((!g.is_empty()).then_some(g))
}

fn start_known(w: What, known_snap: Option<&Snapshot>) -> Result<i32> {
    let geometry = match w {
        What::Meeting => None,
        What::Screen if !LINUX => None,
        What::Screen => {
            let owned_snap;
            let s = match known_snap {
                Some(s) => s,
                None => {
                    owned_snap = snapshot_ensuring()?;
                    &owned_snap
                }
            };
            if s.screen.is_some() {
                println!("already recording the screen");
                return Ok(0);
            }
            let (cfg, _) = Config::load();
            match region(&cfg.screen.picker) {
                Ok(Some(g)) => Some(g),
                Ok(None) => return Ok(0),
                Err(e) => {
                    // A key bind has no terminal to say it in.
                    crate::notify::send_blocking(
                        "Recording did not start",
                        &format!("{e:#}"),
                        "dialog-error",
                    );
                    return Err(e);
                }
            }
        }
    };
    say_ensuring(Request::Start { what: w, geometry })
}

fn start(w: What) -> Result<i32> {
    start_known(w, None)
}

fn toggle_recording(w: What) -> Result<i32> {
    let s = snapshot_ensuring()?;
    let on = match w {
        What::Meeting => s.meeting.is_some(),
        What::Screen => s.screen.is_some(),
    };
    if on {
        say_ensuring(Request::Stop { what: Some(w) })
    } else {
        start_known(w, Some(&s))
    }
}

fn bar() -> Result<i32> {
    let offline = serde_json::to_string(&crate::bar::offline())?;
    let mut out = std::io::stdout().lock();
    let mut last = String::new();
    // Starts the daemon when it is missing (first run, a crash, an
    // upgrade), at most every 10 seconds.
    let mut started: Option<std::time::Instant> = None;
    loop {
        match logbook_core::protocol::subscribe_raw(SubKind::Bar) {
            Ok(lines) => {
                for line in lines {
                    let Ok(line) = line else { break };
                    if line != last {
                        writeln!(out, "{line}")?;
                        out.flush()?;
                        last = line;
                    }
                }
            }
            Err(_) if started.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) => {
                started = Some(std::time::Instant::now());
                if let Err(e) = ensure_daemon() {
                    log!("{e:#}");
                }
                continue;
            }
            Err(_) => {}
        }
        if last != offline {
            writeln!(out, "{offline}")?;
            out.flush()?;
            last = offline.clone();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn snapshot() -> Option<Snapshot> {
    logbook_core::protocol::request(&Request::Snapshot)
        .ok()?
        .snapshot
        .map(|s| *s)
}

/// The recordings, from the daemon or, without one, from disk.
fn recordings() -> Vec<logbook_core::model::Recording> {
    if let Some(s) = snapshot() {
        return s.recordings;
    }
    let (cfg, _) = Config::load();
    library::scan(
        &cfg.meeting_dir(),
        &cfg.screen_dir(),
        cfg.drawer.recent.max(1),
        &[],
    )
}

fn transcript_word(t: Transcript) -> &'static str {
    match t {
        Transcript::None => "",
        Transcript::Missing => "no transcript",
        Transcript::Queued => "transcript queued",
        Transcript::Running => "transcribing",
        Transcript::Failed => "transcript failed",
        Transcript::Ready => "transcript ready",
    }
}

fn brief_word(b: BriefState) -> &'static str {
    match b {
        BriefState::None => "",
        BriefState::Queued => "brief queued",
        BriefState::Running => "briefing",
        BriefState::Failed => "brief failed",
        BriefState::Ready => "brief ready",
    }
}

fn list(json: bool) -> Result<i32> {
    let list = recordings();
    if json {
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(0);
    }
    if list.is_empty() {
        println!("No recordings yet.");
        return Ok(0);
    }
    let t = now();
    for r in &list {
        let kind = match r.kind {
            Kind::Meeting => "meeting",
            Kind::Screen => "screen ",
        };
        let mut extra = vec![time::length(r.length)];
        if r.marks > 0 {
            extra.push(format!(
                "{} mark{}",
                r.marks,
                if r.marks == 1 { "" } else { "s" }
            ));
        }
        let w = transcript_word(r.transcript);
        if !w.is_empty() {
            extra.push(w.into());
        }
        let bw = brief_word(r.brief);
        if !bw.is_empty() {
            extra.push(bw.into());
        }
        if let Some(title) = &r.title {
            extra.insert(0, title.clone());
        }
        println!(
            "{kind}  {:<18} {:<44} {}",
            time::when(r.started, t),
            extra.join(" \u{b7} "),
            paths::tilde(Path::new(&r.path))
        );
    }
    Ok(0)
}

fn copy(dir: Option<&str>, args: &[String]) -> Result<i32> {
    let want_brief = flag(args, "--brief");
    let want_agent = flag(args, "--for-agent");
    let want_path = flag(args, "--path");
    let meeting_dir = resolve_meeting(dir, want_brief)?;
    if want_path {
        let target = if want_brief {
            library::brief_path(&meeting_dir)
                .ok_or_else(|| anyhow!("{} has no brief.md yet", paths::tilde(&meeting_dir)))?
        } else {
            library::transcript(&meeting_dir)
                .ok_or_else(|| anyhow!("{} has no transcript yet", paths::tilde(&meeting_dir)))?
        };
        let text = target.display().to_string();
        to_clipboard(text.as_bytes())?;
        println!("copied path {text}");
        return Ok(0);
    }
    if want_agent {
        let packet = crate::brief::agent_packet(&meeting_dir, false)?;
        to_clipboard(packet.as_bytes())?;
        println!("copied agent packet for {}", paths::tilde(&meeting_dir));
        return Ok(0);
    }
    let path = if want_brief {
        library::brief_path(&meeting_dir)
            .ok_or_else(|| anyhow!("{} has no brief.md yet", paths::tilde(&meeting_dir)))?
    } else {
        library::transcript(&meeting_dir)
            .ok_or_else(|| anyhow!("{} has no transcript yet", paths::tilde(&meeting_dir)))?
    };
    let text = std::fs::read(&path)?;
    to_clipboard(&text)?;
    println!("copied {}", paths::tilde(&path));
    Ok(0)
}

/// Puts text on the clipboard: prefers the daemon's native Wayland owner on
/// Linux (falling back to `wl-copy` if unreachable), `pbcopy` on macOS, and
/// Win32 clipboard on Windows.
fn to_clipboard(text: &[u8]) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if text.len() <= logbook_core::protocol::MAX_COPY_BYTES {
            if let Ok(s) = std::str::from_utf8(text) {
                let req = Request::CopyText {
                    text: s.to_string(),
                };
                if let Ok(Some(r)) =
                    logbook_core::protocol::request_if_running(&req, Duration::from_secs(3))
                {
                    if r.ok {
                        return Ok(());
                    }
                }
            }
        }
    }
    to_clipboard_tool(text, false)
}

/// Puts text on the clipboard via platform helper (`wl-copy` on Linux,
/// `pbcopy` on macOS). `private` asks clipboard histories not to keep it,
/// where the helper can (wl-copy 2.3).
#[cfg(unix)]
pub(crate) fn to_clipboard_tool(text: &[u8], private: bool) -> Result<()> {
    if private && cfg!(target_os = "linux") && run_copy(text, &["--sensitive"]).is_ok() {
        return Ok(());
    }
    run_copy(text, &[])
}

#[cfg(unix)]
fn run_copy(text: &[u8], args: &[&str]) -> Result<()> {
    let tool = if cfg!(target_os = "macos") {
        "pbcopy"
    } else {
        "wl-copy"
    };
    let mut child = std::process::Command::new(tool)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("cannot run {tool}: {e}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("{tool} has no stdin"))?
        .write_all(text)?;
    let status = child.wait()?;
    if !status.success() {
        return Err(anyhow!("{tool} exited with {status}"));
    }
    Ok(())
}

/// Puts text on the Windows clipboard as Unicode text.
#[cfg(windows)]
pub(crate) fn to_clipboard_tool(text: &[u8], _private: bool) -> Result<()> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = String::from_utf8_lossy(text)
        .replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: the clipboard owns the memory once SetClipboardData succeeds;
    // until then nothing else holds it.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err(anyhow!("cannot open the clipboard"));
        }
        let size = wide.len() * 2;
        let mem = GlobalAlloc(GMEM_MOVEABLE, size);
        let ok = !mem.is_null() && {
            let p = GlobalLock(mem) as *mut u16;
            !p.is_null() && {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                GlobalUnlock(mem);
                EmptyClipboard();
                !SetClipboardData(CF_UNICODETEXT, mem).is_null()
            }
        };
        CloseClipboard();
        if !ok {
            return Err(anyhow!("cannot put the transcript on the clipboard"));
        }
    }
    Ok(())
}

fn dictate_history(json: bool) -> Result<i32> {
    let h = snapshot_ensuring()?.history;
    if json {
        println!("{}", serde_json::to_string_pretty(&h.entries)?);
        return Ok(0);
    }
    if h.entries.is_empty() {
        println!("Nothing dictated is kept.");
    }
    let t = now();
    for e in &h.entries {
        println!(
            "{:<18} {}",
            time::when(e.started, t),
            e.text.replace('\n', " ")
        );
    }
    Ok(0)
}

fn status(json: bool) -> Result<i32> {
    let Some(s) = snapshot() else {
        if json {
            println!("null");
        } else {
            println!(
                "The Logbook daemon is not running (`logbook bar` or `logbook daemon` starts it)."
            );
        }
        return Ok(1);
    };
    if json {
        // What was dictated is private, and nobody who asks for the status
        // expects it in there: `logbook dictate history --json` has it.
        let mut v = serde_json::to_value(&s)?;
        if let Some(h) = v.get_mut("history").and_then(|h| h.as_object_mut()) {
            h.remove("entries");
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    let row = |k: &str, v: &str| println!("{k:<12}{v}");
    row("lamp", s.lamp.as_str());
    match &s.meeting {
        Some(m) => {
            let label = match &m.title {
                Some(t) => format!("{t} \u{b7} "),
                None => String::new(),
            };
            row(
                "meeting",
                &format!(
                    "{label}{} \u{b7} chunk {} \u{b7} {} mark(s) \u{b7} {}",
                    time::clock(s.now - m.started),
                    m.chunk,
                    m.marks.len(),
                    paths::tilde(Path::new(&m.dir))
                ),
            )
        }
        None => row("meeting", "not recording"),
    }
    match &s.screen {
        Some(x) => row(
            "screen",
            &format!(
                "{} \u{b7} {}",
                time::clock(s.now - x.started),
                paths::tilde(Path::new(&x.path))
            ),
        ),
        None => row("screen", "not recording"),
    }
    for x in &s.saving {
        row("saving", &paths::tilde(Path::new(&x.path)));
    }
    let stt_label = s.stt_backend.as_deref().unwrap_or("none");
    row(
        "dictation",
        &match s.dictation {
            Dictation::Stopped if stt_label == "voxtype" => "voxtype is not running".to_string(),
            Dictation::Stopped => "no STT backend available".to_string(),
            Dictation::Idle => format!("ready ({stt_label})"),
            Dictation::Recording => format!("listening ({stt_label})"),
            Dictation::Transcribing => format!("transcribing ({stt_label})"),
        },
    );
    let h = &s.history;
    row(
        "history",
        &if !h.known {
            if stt_label == "voxtype" {
                "unknown (needs voxtype 1.3 or newer)".to_string()
            } else {
                "not loaded yet".to_string()
            }
        } else {
            let kept = match h.count {
                1 => "1 dictation kept".to_string(),
                n => format!("{n} dictations kept"),
            };
            let state = if !h.enabled {
                "off"
            } else if h.paused {
                "paused"
            } else {
                "on"
            };
            let src = if h.native { "native" } else { "voxtype" };
            format!("{state} ({src}) \u{b7} {kept}")
        },
    );
    if s.mic_unwatched {
        row("mic", "not watched (mic.watch is off)");
    } else if !s.mic_known {
        row("mic", &format!("unknown ({})", crate::micwatch::SILENT));
    } else if s.mic.is_empty() {
        row("mic", "closed");
    } else {
        for (i, u) in s.mic.iter().enumerate() {
            let who = if u.ours {
                " (Logbook)"
            } else if u.dictation {
                " (dictation)"
            } else {
                ""
            };
            row(
                if i == 0 { "mic" } else { "" },
                &format!("{}{who} on {}", u.name, u.source),
            );
        }
    }
    for j in &s.jobs {
        let name = Path::new(&j.dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let what = match j.state {
            JobState::Queued => "queued".to_string(),
            JobState::Running => {
                let mut w = format!("running via {}", j.runner.as_deref().unwrap_or("?"));
                if j.total > 0 {
                    w.push_str(&format!(" \u{b7} {}/{}", j.done, j.total));
                }
                if let Some(b) = &j.behind {
                    w.push_str(&format!(" \u{b7} waiting for {b}"));
                }
                w
            }
            JobState::Failed => format!("failed: {}", j.error.as_deref().unwrap_or("?")),
        };
        row("transcript", &format!("{name} {what}"));
    }
    for j in &s.brief_jobs {
        let name = Path::new(&j.dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let what = match j.state {
            JobState::Queued => "queued".to_string(),
            JobState::Running => {
                let mut w = format!("running via {}", j.runner.as_deref().unwrap_or("?"));
                if let Some(b) = &j.behind {
                    w.push_str(&format!(" \u{b7} waiting for {b}"));
                }
                w
            }
            JobState::Failed => format!("failed: {}", j.error.as_deref().unwrap_or("?")),
        };
        row("brief", &format!("{name} {what}"));
    }
    if s.dnd_held {
        row("dnd", "on while recording (Logbook turns it off after)");
    }
    if let Some(p) = &s.problem {
        row("problem", p);
    }
    if let Some(e) = &s.config_error {
        println!("\nconfig: {e}");
    }
    Ok(0)
}

/// One line of `doctor`.
#[derive(serde::Serialize)]
struct Check {
    name: String,
    /// `ok`, `fail` or `info`.
    level: &'static str,
    detail: String,
}

/// What `doctor` found so far.
static CHECKS: std::sync::Mutex<Vec<Check>> = std::sync::Mutex::new(vec![]);

fn check(ok: Option<bool>, what: &str, detail: &str) {
    let level = match ok {
        Some(true) => "ok",
        Some(false) => "fail",
        None => "info",
    };
    CHECKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Check {
            name: what.into(),
            level,
            detail: detail.into(),
        });
}

fn doctor(json: bool) -> Result<i32> {
    let (cfg, err) = Config::load();
    match err {
        Some(e) => {
            check(Some(false), "config", &e);
        }
        None if paths::config_file().exists() => check(
            Some(true),
            "config",
            &paths::config_file().display().to_string(),
        ),
        None => check(None, "config", "no config file, using defaults"),
    }
    match paths::xdg_runtime() {
        Some(d) => check(Some(true), "runtime dir", &d.display().to_string()),
        None if !LINUX => check(
            None,
            "runtime dir",
            &paths::runtime_dir().display().to_string(),
        ),
        None => check(
            Some(false),
            "runtime dir",
            "XDG_RUNTIME_DIR is not set; state would outlive a reboot",
        ),
    }
    if !LINUX {
        for (what, why) in NOT_YET {
            check(None, what, &format!("not on this platform yet; {why}"));
        }
    }
    if LINUX {
        match paths::which("pw-record") {
            Some(_) => check(Some(true), "pw-record", "records meetings"),
            None => check(Some(false), "pw-record", "not found; it records meetings"),
        }
        match crate::screen::resolve(&cfg) {
            Ok(b) => check(Some(true), "screen recorder", b.name()),
            Err(e) => check(Some(false), "screen recorder", &format!("{e:#}")),
        }
        match resolve_picker(
            &cfg.screen.picker,
            paths::which("lineside").is_some(),
            paths::which("slurp").is_some(),
        ) {
            Ok(p) => check(Some(true), "screen picker", p),
            Err(e) => check(Some(false), "screen picker", &format!("{e:#}")),
        }
        match paths::which("ffmpeg") {
            Some(_) => check(
                Some(true),
                "ffmpeg",
                "normalizes capture loudness and grabs frames",
            ),
            None => check(
                None,
                "ffmpeg",
                "not found; loudness pass skipped (optional)",
            ),
        }
        match crate::dnd::Dnd::find() {
            _ if !(cfg.meeting.dnd || cfg.screen.dnd) => {
                check(None, "do not disturb", "turned off in the config")
            }
            Some((via, _)) => check(
                Some(true),
                "do not disturb",
                &format!("{}, while recording", via.name()),
            ),
            None => check(
                None,
                "do not disturb",
                "neither Telegraph nor swaync answers, so notifications show while recording",
            ),
        }
        #[cfg(target_os = "linux")]
        match crate::clipboard::probe() {
            Some(proto) => check(Some(true), "clipboard", &format!("native ({proto})")),
            None if paths::which("wl-copy").is_some() => {
                check(Some(true), "clipboard", "wl-copy fallback")
            }
            None => check(
                None,
                "clipboard",
                "no Wayland data-control protocol or wl-copy (optional)",
            ),
        }
        check(
            None,
            "notifications",
            if paths::which("notify-send").is_some() {
                "native D-Bus org.freedesktop.Notifications (notify-send fallback available)"
            } else {
                "native D-Bus org.freedesktop.Notifications"
            },
        );
    } else if cfg!(target_os = "macos") {
        match paths::which("pbcopy") {
            Some(_) => check(Some(true), "pbcopy", "copies transcripts"),
            None => check(None, "pbcopy", "not found; it copies transcripts"),
        }
        match crate::screen::resolve(&cfg) {
            Ok(b) => check(Some(true), "screen recorder", b.name()),
            Err(e) => check(None, "screen recorder", &format!("{e:#} (optional)")),
        }
    } else {
        match crate::screen::resolve(&cfg) {
            Ok(b) => check(Some(true), "screen recorder", b.name()),
            Err(e) => check(None, "screen recorder", &format!("{e:#} (optional)")),
        }
    }
    let stt = crate::stt::resolve_backend(&cfg);
    match &stt {
        crate::stt::ResolvedStt::Cmd(cmd) => {
            check(Some(true), "stt backend", &cmd.join(" "));
        }
        crate::stt::ResolvedStt::Http {
            url, api_key_env, ..
        } => {
            let no_query = url.split(['?', '#']).next().unwrap_or(url);
            let safe_url = match no_query.split_once("://") {
                Some((scheme, rest)) => match rest.rsplit_once('@') {
                    Some((_, host)) => format!("{scheme}://[REDACTED]@{host}"),
                    None => no_query.to_string(),
                },
                None => no_query.to_string(),
            };
            if let Some(var) = api_key_env {
                let present = std::env::var(var)
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty());
                if present {
                    check(
                        Some(true),
                        "stt backend",
                        &format!("http ({safe_url}, key ${var} set)"),
                    );
                } else {
                    check(
                        Some(false),
                        "stt backend",
                        &format!("http ({safe_url}, env var ${var} is not set in this shell)"),
                    );
                }
            } else {
                check(Some(true), "stt backend", &format!("http ({safe_url})"));
            }
        }
        crate::stt::ResolvedStt::Voxtype => {
            check(Some(true), "stt backend", "voxtype");
        }
        crate::stt::ResolvedStt::Unavailable(why) => {
            check(Some(false), "stt backend", why);
        }
    }
    let use_stt = crate::transcribe::uses_legacy_default_command(&cfg.transcribe.command)
        && !matches!(stt, crate::stt::ResolvedStt::Voxtype);
    if use_stt {
        match &stt {
            crate::stt::ResolvedStt::Unavailable(why) => {
                check(Some(false), "transcriber", why);
            }
            other => {
                check(
                    Some(true),
                    "transcriber",
                    &format!("{} (via stt backend)", other.label()),
                );
            }
        }
    } else {
        match cfg.transcribe.command.first() {
            Some(t) if paths::which(t).is_some() => {
                check(Some(true), "transcriber", &cfg.transcribe.command.join(" "))
            }
            Some(t) => {
                check(Some(false), "transcriber", &format!("{t} not found"));
            }
            None => {
                check(Some(false), "transcriber", "transcribe.command is empty");
            }
        }
    }
    match cfg.brief.command.first() {
        Some(b) if paths::which(b).is_some() => {
            check(
                Some(true),
                "brief runner",
                &format!(
                    "{} ({})",
                    cfg.brief.command.join(" "),
                    if cfg.brief.enabled {
                        "auto"
                    } else {
                        "on demand"
                    }
                ),
            );
        }
        Some(b) if cfg.brief.enabled => {
            check(Some(false), "brief runner", &format!("{b} not found"));
        }
        Some(b) => {
            check(None, "brief runner", &format!("{b} not found (optional)"));
        }
        None => check(None, "brief runner", "brief.command is empty"),
    }
    if cfg.timetable.enabled {
        let tt_alive = paths::timetable_socket().exists();
        check(
            None,
            "timetable",
            if tt_alive {
                "socket found; meeting metadata attaches on start"
            } else {
                "not running; meetings record without calendar metadata"
            },
        );
    }
    if LINUX && matches!(stt, crate::stt::ResolvedStt::Voxtype) {
        match logbook_core::paths::voxtype_dir() {
            Some(d) => {
                let s = logbook_core::voxtype::read(&d);
                check(
                    (s != Dictation::Stopped).then_some(true),
                    "voxtype",
                    if s == Dictation::Stopped {
                        "the daemon is not running; dictation stays dark"
                    } else {
                        "dictation lights the lamp"
                    },
                );
            }
            None => check(None, "voxtype", "no runtime dir to read"),
        }
    }
    match yard::snapshot() {
        Some(s) => {
            let has = s.task(&cfg.transcribe.task).is_some();
            check(
                Some(has || cfg.transcribe.runner == "direct"),
                "switchyard",
                &if has {
                    format!("transcripts queue as task {}", cfg.transcribe.task)
                } else {
                    format!(
                        "running, but has no task {} (run `logbook setup`)",
                        cfg.transcribe.task
                    )
                },
            );
            let has_brief = s.task(&cfg.brief.task).is_some();
            check(
                None,
                "switchyard brief",
                &if has_brief {
                    format!("briefs queue as task {}", cfg.brief.task)
                } else {
                    format!("no task {} (run `logbook setup` to add it)", cfg.brief.task)
                },
            );
        }
        None => check(
            None,
            "switchyard",
            &format!("not running; transcripts run directly {DIRECT}"),
        ),
    }
    let wrap = cfg
        .transcribe
        .wrap
        .first()
        .map(String::as_str)
        .unwrap_or("");
    if !wrap.is_empty() && (LINUX || paths::which(wrap).is_some()) {
        check(
            paths::which(wrap).is_some().then_some(true),
            "wrap",
            &if paths::which(wrap).is_some() {
                format!("direct transcripts run under {wrap}")
            } else {
                format!("{wrap} not found; direct transcripts run under nice 19")
            },
        );
    }
    let alive = logbook_core::transport::daemon_alive();
    check(
        alive.then_some(true),
        "daemon",
        if alive {
            "running"
        } else {
            "not running (`logbook bar` or a command starts it)"
        },
    );
    if let Some(s) = snapshot() {
        check(
            (!s.mic_unwatched).then_some(s.mic_known),
            crate::micwatch::NAME,
            &if s.mic_unwatched {
                "mic.watch is off; the lamp cannot say when an app has the mic".to_string()
            } else if s.mic_known {
                "the lamp sees every app on the mic".to_string()
            } else {
                format!(
                    "{}; only Logbook's own recordings light the lamp",
                    crate::micwatch::SILENT
                )
            },
        );
        if LINUX {
            match &s.default_sink {
                Some(sink) => check(Some(true), "default sink", sink),
                None if paths::which("pactl").is_some() => check(
                    None,
                    "default sink",
                    "not reported yet (pactl fallback available)",
                ),
                None => check(None, "default sink", "not reported yet"),
            }
        }
    }
    if LINUX {
        linux_desktop();
    }
    check(
        None,
        "recordings",
        &format!(
            "meetings in {}, captures in {}",
            paths::tilde(&cfg.meeting_dir()),
            paths::tilde(&cfg.screen_dir())
        ),
    );
    let checks = std::mem::take(&mut *CHECKS.lock().unwrap_or_else(|e| e.into_inner()));
    let ok = checks.iter().all(|c| c.level != "fail");
    if json {
        let all = serde_json::json!({ "ok": ok, "checks": checks });
        println!("{}", serde_json::to_string_pretty(&all)?);
    } else {
        for c in &checks {
            if c.detail.is_empty() {
                println!("{:<4} {}", c.level, c.name);
            } else {
                println!("{:<4} {}: {}", c.level, c.name, c.detail);
            }
        }
    }
    Ok(if ok { 0 } else { 1 })
}

/// What Logbook does only on Linux for now, and what stands in for it.
const NOT_YET: [(&str, &str); 3] = [
    (
        "drawer",
        "`logbook status` and `logbook list` show the same",
    ),
    (
        "do not disturb",
        "Logbook leaves the system's focus modes alone",
    ),
    ("systemd", "`logbook bar` or any command starts the daemon"),
];

/// bar-anchor finds Gantry by its socket, which Windows has none of.
fn gantry_runs() -> bool {
    #[cfg(unix)]
    return bar_anchor::gantry::running();
    #[cfg(not(unix))]
    false
}

/// The Linux desktop's parts: the compositor, the bar and the drawer.
fn linux_desktop() {
    match bar_anchor::compositor() {
        Some(name) => check(
            Some(true),
            "compositor IPC",
            &format!("{name}: the drawer opens from the clicked icon"),
        ),
        None => check(
            None,
            "compositor IPC",
            "not found; the drawer opens centered",
        ),
    }
    match logbook_core::waybar::config_path() {
        // Gantry reads a config of its own, and has Logbook's lamp built in.
        _ if gantry_runs() => check(Some(true), "bar", "Gantry runs"),
        Some(p) => {
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            let has = text.contains("logbook bar");
            check(
                Some(has),
                "waybar config",
                &format!(
                    "{}: {}",
                    paths::tilde(&p),
                    if has {
                        "has `logbook bar`"
                    } else {
                        "no module runs `logbook bar`"
                    }
                ),
            );
        }
        None => check(None, "waybar config", "not found"),
    }
    match board_beside_us() {
        Some(p) => check(Some(true), "drawer", &p.display().to_string()),
        None => check(
            None,
            "drawer",
            "logbook-board not next to logbook; it must be on PATH",
        ),
    }
}

/// The daemon's user service, written by bar-anchor's `setup` like every
/// drawer app's.
#[cfg(target_os = "linux")]
fn service(exe: &Path) -> bar_anchor::setup::Unit {
    use bar_anchor::setup::{self, KillMode, Unit};
    Unit {
        after: vec![setup::SESSION.into(), "pipewire.service".into()],
        kill_note: Some(
            "The daemon stops its recorders on SIGTERM and gives back do not disturb;\n\
             only after that may systemd kill what is left."
                .into(),
        ),
        kill_mode: Some(KillMode::Mixed),
        timeout_stop_sec: Some(20),
        ..Unit::new(
            SERVICE,
            "Logbook: the On Air lamp's daemon (recorders, mic watch, transcripts)",
            setup::command(exe, &["daemon"]),
        )
    }
}

fn setup(systemd: bool) -> Result<i32> {
    if systemd && !LINUX {
        return Err(anyhow!(
            "--systemd is Linux only; `logbook bar` or any command starts the daemon"
        ));
    }
    let (cfg, _) = Config::load();
    let exe = paths::exe()?;
    let exe_s = exe.display().to_string();
    let dir = paths::switchyard_tasks_dir();
    if dir.parent().is_some_and(|p| p.is_dir()) {
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("logbook.toml");
        std::fs::write(
            &file,
            yard::manifest(&cfg.transcribe.task, &cfg.brief.task, &exe_s),
        )?;
        println!("wrote {}", paths::tilde(&file));
        if yard::reload() {
            println!("Switchyard reloaded its tasks");
        }
    } else {
        println!(
            "Switchyard is not set up ({} is missing); transcripts will run {DIRECT}",
            paths::tilde(dir.parent().unwrap_or(&dir))
        );
    }
    #[cfg(target_os = "linux")]
    if systemd {
        use bar_anchor::setup::{self, Start};
        // Written, and systemd reloaded; enabled below.
        for f in setup::install(&[service(&exe)], Start::No)? {
            println!("wrote {}", paths::tilde(&f));
        }
        // A daemon the bar started holds the lock; let systemd take over.
        if logbook_core::transport::daemon_alive()
            && snapshot().is_some_and(|s| s.meeting.is_none() && s.screen.is_none())
        {
            if let Some(pid) = daemon_pid() {
                end_daemon(pid)?;
            }
        }
        let _ = setup::systemctl(&["enable", "--now", SERVICE]);
    }
    Ok(0)
}

/// The pid of the process holding the daemon socket.
#[cfg(all(unix, not(target_os = "linux")))]
fn daemon_pid() -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    let s = logbook_core::transport::connect().ok()?;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    (r == 0 && pid > 0).then_some(pid)
}

/// The pid of the process holding the daemon socket.
#[cfg(target_os = "linux")]
fn daemon_pid() -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    let s = logbook_core::transport::connect().ok()?;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (r == 0 && cred.pid > 0).then_some(cred.pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The unit `logbook setup --systemd` wrote before bar-anchor's `setup`
    /// did; an installed one must not change.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_service_is_the_same_file() {
        let before = "\
[Unit]
Description=Logbook: the On Air lamp's daemon (recorders, mic watch, transcripts)
PartOf=graphical-session.target
After=graphical-session.target pipewire.service

[Service]
ExecStart=/home/u/.local/bin/logbook daemon
# The daemon stops its recorders on SIGTERM and gives back do not disturb;
# only after that may systemd kill what is left.
KillMode=mixed
TimeoutStopSec=20
Restart=on-failure
RestartSec=2

[Install]
WantedBy=graphical-session.target
";
        let unit = service(Path::new("/home/u/.local/bin/logbook"));
        assert_eq!(bar_anchor::setup::render(&unit), before);
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_are_not_words_and_unknown_ones_are_errors() {
        assert_eq!(
            words("toggle", &args(&["--center"])).unwrap(),
            Vec::<&str>::new()
        );
        assert_eq!(
            words("toggle", &args(&["--center", "screen"])).unwrap(),
            ["screen"]
        );
        assert!(words("list", &args(&["--jsn"])).is_err());
        assert!(words("stop", &args(&["--json"])).is_err());

        let mark_args = args(&["--kind", "decision", "--at=42.5", "keep", "fallback"]);
        let (pos, kv) = parse_opts("mark", &mark_args, true).unwrap();
        assert_eq!(pos, ["keep", "fallback"]);
        assert_eq!(opt_value(&kv, "--kind").as_deref(), Some("decision"));
        assert_eq!(opt_value(&kv, "--at").as_deref(), Some("42.5"));

        let frame_args = args(&["latest", "--at", "01:23", "--json"]);
        let (fpos, fkv) = parse_opts("frame", &frame_args, false).unwrap();
        assert_eq!(fpos, ["latest"]);
        assert_eq!(opt_value(&fkv, "--at").as_deref(), Some("01:23"));
        assert!(parse_opts("frame", &args(&["--bogus"]), false).is_err());
    }

    #[test]
    fn resolves_screen_picker_preference() {
        assert_eq!(resolve_picker("auto", true, true).unwrap(), "lineside");
        assert_eq!(resolve_picker("auto", false, true).unwrap(), "slurp");
        assert!(resolve_picker("auto", false, false).is_err());
        assert_eq!(resolve_picker("lineside", true, true).unwrap(), "lineside");
        assert!(resolve_picker("lineside", false, true).is_err());
        assert_eq!(resolve_picker("slurp", true, true).unwrap(), "slurp");
        assert!(resolve_picker("slurp", true, false).is_err());
        assert!(resolve_picker("bogus", true, true).is_err());
    }
}
