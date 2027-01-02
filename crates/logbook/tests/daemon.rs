//! The daemon itself, with made-up recorders: what is recorded, what the
//! lamp says, and what is left after it stops or dies. No microphone, no
//! PipeWire, no desktop: every tool it runs is a script in a folder of its
//! own, and every folder it uses is too.
#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Writes a WAV header without sizes, then a tenth of a second of silence
/// ten times a second, until SIGINT. `ctl/slow` makes it slow to stop,
/// `ctl/die` makes it fail, `ctl/mute` makes it write nothing.
const PW_RECORD: &str = r#"#!/bin/sh
echo "$@" >> "$CTL/pw-record.log"
[ -e "$CTL/die" ] && exit 1
for out; do :; done
stop=0
trap 'stop=1' INT TERM
printf 'RIFF\000\000\000\000WAVEfmt \020\000\000\000\001\000\001\000\200>\000\000\000}\000\000\002\000\020\000data\000\000\000\000' > "$out"
while [ $stop = 0 ]; do
  if [ -e "$CTL/mute" ]; then
    :
  elif [ -e "$CTL/loud" ]; then
    head -c 3200 /dev/zero | tr '\0' '\020' >> "$out"
  else
    head -c 3200 /dev/zero >> "$out"
  fi
  sleep 0.1
done
[ -e "$CTL/slow" ] && sleep 2
exit 0
"#;

/// Leaves an MP4 of a second (moov, mvhd), or with `ctl/bad-capture` a file that is
/// none.
const CAPTURE: &str = r#"#!/bin/sh
if [ ! -e "$CTL/bad-capture" ]; then
  printf '\000\000\000\164moov\000\000\000\154mvhd'
  printf '\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\144\000\000\000\144'
  printf '%080d' 0
fi
echo capture
"#;

const WF_RECORDER: &str = r#"#!/bin/sh
echo "$@" >> "$CTL/wf-recorder.log"
for out; do :; done
stop=0
trap 'stop=1' INT TERM
while [ $stop = 0 ]; do sleep 0.1; done
capture > "$out"
"#;

const GPU_SCREEN_RECORDER: &str = r#"#!/bin/sh
echo "$@" >> "$CTL/gsr.log"
out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "-o" ]; then out="$arg"; fi
  prev="$arg"
done
stop=0
trap 'stop=1' INT TERM
while [ $stop = 0 ]; do sleep 0.1; done
[ -n "$out" ] && capture > "$out"
exit 0
"#;

/// Takes two seconds over the loudness pass.
const FFMPEG: &str = r#"#!/bin/sh
for out; do :; done
echo part > "$out"
sleep 2
echo normalized > "$out"
"#;

const SWAYNC: &str = r#"#!/bin/sh
case $1 in
  -D) cat "$CTL/dnd" ;;
  -dn) echo true > "$CTL/dnd"; echo true ;;
  -df) [ -e "$CTL/dnd-stuck" ] && exit 1; echo false > "$CTL/dnd"; echo false ;;
esac
"#;

/// Answers only when `ctl/telegraph` is there, and then holds that state.
const TELEGRAPH: &str = r#"#!/bin/sh
[ "$1" = dnd ] && [ -e "$CTL/telegraph" ] || exit 1
if [ -n "$2" ]; then
  echo "$2" > "$CTL/telegraph"
  echo "do not disturb is $2"
else
  cat "$CTL/telegraph"
fi
"#;

const TRANSCRIBER: &str = r#"#!/bin/sh
[ -e "$CTL/transcribe-slow" ] && sleep 2
[ -e "$CTL/transcribe-fail" ] && exit 3
echo "heard $(( ($(stat -c %s "$1") - 44) / 3200 )) tenths"
"#;

const NOTIFY: &str = "#!/bin/sh\nshift 4\necho \"$*\" >> \"$CTL/notify.log\"\n";

/// Puts a program in place through `install`. Were this process to write it,
/// a child another test forks meanwhile would hold it open for writing, and
/// running it would fail with "text file busy".
fn install(from: &Path, to: &Path) {
    let ok = Command::new("install")
        .arg("-m755")
        .args([from, to])
        .status()
        .unwrap()
        .success();
    assert!(ok, "install {}", to.display());
}

/// Installs a script.
fn script(to: &Path, body: &str) {
    let src = to.with_extension("src");
    std::fs::write(&src, body).unwrap();
    install(&src, to);
}

struct Rig {
    root: PathBuf,
    daemon: Option<Child>,
}

static RIGS: AtomicU32 = AtomicU32::new(0);

impl Rig {
    fn new(config: &str) -> Rig {
        // Short: the socket's path must fit in 107 bytes.
        let root = PathBuf::from(format!(
            "/tmp/lbt-{}-{}",
            std::process::id(),
            RIGS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "ctl", "run", "state", "cfg", "home", "yard", "vox"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for (name, body) in [
            ("pw-record", PW_RECORD),
            ("gpu-screen-recorder", GPU_SCREEN_RECORDER),
            ("wf-recorder", WF_RECORDER),
            ("capture", CAPTURE),
            // Never the desktop's own.
            ("telegraph", TELEGRAPH),
            ("ffmpeg", FFMPEG),
            ("swaync-client", SWAYNC),
            ("transcriber", TRANSCRIBER),
            ("notify-send", NOTIFY),
            ("pactl", "#!/bin/sh\necho sink\n"),
            ("voxtype", "#!/bin/sh\nexit 1\n"),
            ("lowprio", "#!/bin/sh\nexec \"$@\"\n"),
            ("logbook-board", "#!/bin/sh\nexit 0\n"),
        ] {
            script(&root.join("bin").join(name), body);
        }
        std::fs::write(root.join("ctl/dnd"), "false\n").unwrap();
        let rig = Rig { root, daemon: None };
        rig.config(config);
        rig
    }

    /// Writes the config: the test's folders, and what it adds under
    /// `[meeting]`.
    fn config(&self, meeting: &str) {
        let r = self.root.display();
        std::fs::write(
            self.root.join("cfg/config.toml"),
            format!(
                "[meeting]\ndir = \"{r}/meetings\"\n{meeting}\n\
                 [screen]\ndir = \"{r}/videos\"\n\
                 [transcribe]\ncommand = [\"{r}/bin/transcriber\"]\nwrap = []\n\
                 [mic]\nwatch = false\n"
            ),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_of(Path::new(env!("CARGO_BIN_EXE_logbook")), args)
    }

    fn command_of(&self, exe: &Path, args: &[&str]) -> Command {
        let r = &self.root;
        let mut c = Command::new(exe);
        c.args(args)
            .env_clear()
            .env("PATH", format!("{}/bin:/usr/bin:/bin", r.display()))
            .env("HOME", r.join("home"))
            .env("CTL", r.join("ctl"))
            .env("XDG_RUNTIME_DIR", r)
            .env("XDG_DATA_HOME", r.join("home/data"))
            .env("XDG_CONFIG_HOME", r.join("home/cfg"))
            .env("LOGBOOK_RUNTIME_DIR", r.join("run"))
            .env("LOGBOOK_STATE_DIR", r.join("state"))
            .env("LOGBOOK_CONFIG_DIR", r.join("cfg"))
            .env("LOGBOOK_VOXTYPE_DIR", r.join("vox"))
            .env("SWITCHYARD_RUNTIME_DIR", r.join("yard"))
            .env("TIMETABLE_RUNTIME_DIR", r.join("tt"))
            .env("LOGBOOK_CAPTURE_CMD", "pw-record")
            .env("PIPEWIRE_REMOTE", "/nonexistent/pipewire")
            .stdin(Stdio::null());
        c
    }

    fn up(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("daemon.log"))
            .unwrap();
        let mut c = self.command(&["daemon"]);
        c.stdout(Stdio::null()).stderr(log);
        self.start(c);
    }

    fn start(&mut self, mut c: Command) {
        self.daemon = Some(c.spawn().unwrap());
        self.until("the daemon answers", |r| {
            r.try_ask(json!({"cmd":"ping"})).is_some()
        });
    }

    fn signal(&self, sig: i32) {
        let pid = self.daemon.as_ref().unwrap().id() as i32;
        assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
    }

    /// Signals the daemon and waits for it to go.
    fn down(&mut self, sig: i32) {
        self.signal(sig);
        let mut c = self.daemon.take().unwrap();
        let t = Instant::now();
        while c.try_wait().unwrap().is_none() {
            assert!(t.elapsed() < Duration::from_secs(15), "the daemon stays");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn try_ask(&self, req: Value) -> Option<Value> {
        let mut s = UnixStream::connect(self.root.join("run/logbook.sock")).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
        s.write_all(format!("{req}\n").as_bytes()).ok()?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).ok()?;
        serde_json::from_str(&line).ok()
    }

    fn ask(&self, req: Value) -> Value {
        self.try_ask(req).expect("the daemon answers")
    }

    fn cmd(&self, cmd: &str, what: &str) -> Value {
        self.ask(json!({"cmd": cmd, "what": what, "geometry": "0,0 10x10"}))
    }

    fn snap(&self) -> Value {
        self.ask(json!({"cmd":"snapshot"}))["snapshot"].clone()
    }

    fn until(&self, what: &str, f: impl Fn(&Rig) -> bool) {
        let t = Instant::now();
        while !f(self) {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "never: {what}\n{:#}\n{}",
                self.try_ask(json!({"cmd":"snapshot"})).unwrap_or_default(),
                std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Starts a meeting and lets it record a while.
    fn meeting(&self) -> PathBuf {
        let r = self.cmd("start", "meeting");
        assert_eq!(r["ok"], true, "{r}");
        let dir = PathBuf::from(self.snap()["meeting"]["dir"].as_str().unwrap());
        self.until("a second of audio", |_| bytes(&dir) > 32_000);
        dir
    }

    fn ctl(&self, name: &str) {
        std::fs::write(self.root.join("ctl").join(name), "").unwrap();
    }

    fn unctl(&self, name: &str) {
        let _ = std::fs::remove_file(self.root.join("ctl").join(name));
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root.join(path)).unwrap_or_default()
    }

    fn queued(&self) -> Vec<String> {
        serde_json::from_str::<Vec<Value>>(&self.read("state/queue.json"))
            .unwrap_or_default()
            .iter()
            .map(|j| j["dir"].as_str().unwrap().to_string())
            .collect()
    }

    /// Recorders of this rig still running.
    fn recorders(&self) -> usize {
        let mine = format!("{}/bin/", self.root.display());
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
            .map(|c| String::from_utf8_lossy(&c).into_owned())
            .filter(|c| c.contains(&mine) && c.contains("-record"))
            .count()
    }

    /// The recording's row in the list.
    fn row(&self, dir: &Path) -> Value {
        self.snap()["recordings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["path"] == dir.to_str().unwrap())
            .cloned()
            .unwrap_or_default()
    }

    fn transcribed(&self, dir: &Path) -> String {
        self.until("the transcript is ready", |r| {
            r.row(dir)["transcript"] == "ready"
        });
        std::fs::read_to_string(dir.join("transcript.md")).unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.daemon.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// Bytes of audio in a meeting's chunks.
fn bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "wav"))
        .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
        .sum()
}

/// Seconds between two looks.
fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[test]
fn a_meeting_records_marks_rotates_stops_and_transcribes() {
    let mut r = Rig::new("chunk = 10");
    r.up();
    let dir = r.meeting();
    assert_eq!(r.snap()["lamp"], "recording");
    assert!(r
        .read("ctl/pw-record.log")
        .contains("--rate 16000 --channels 1 --format s16"));
    // Private: folder, chunk and all.
    for p in [dir.clone(), dir.join("marks.json")] {
        assert_eq!(r.ask(json!({"cmd":"mark"}))["ok"], true);
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{} {mode:o}", p.display());
    }
    r.until("the second chunk", |r| r.snap()["meeting"]["chunk"] == 2);
    r.until("one recorder", |r| r.recorders() == 1);
    let said = r.cmd("stop", "meeting");
    assert_eq!(said["message"], "meeting stopped");
    assert_eq!(r.snap()["meeting"], Value::Null);
    assert_eq!(r.recorders(), 0);
    let md = r.transcribed(&dir);
    assert!(md.contains("2 chunks"), "{md}");
    assert!(md.contains("HUMAN MARK · M1"), "{md}");
    assert!(md.contains("heard"), "{md}");
    assert!(!dir.join(".cut.wav").exists());
    assert!(r.queued().is_empty());
    let notes = r.read("ctl/notify.log");
    assert!(
        notes.contains("Meeting saved") && notes.contains("Transcript ready"),
        "{notes}"
    );
}

#[test]
fn do_not_disturb_is_given_back_even_late() {
    let mut r = Rig::new("");
    r.up();
    r.meeting();
    r.until("dnd on", |r| r.read("ctl/dnd") == "true\n");
    r.ctl("dnd-stuck");
    r.cmd("stop", "meeting");
    nap(500);
    assert_eq!(r.snap()["dnd_held"], true, "it is still on");
    r.unctl("dnd-stuck");
    r.until("dnd off", |r| {
        r.read("ctl/dnd") == "false\n" && r.snap()["dnd_held"] == false
    });
    // On already: not Logbook's to turn off.
    std::fs::write(r.root.join("ctl/dnd"), "true\n").unwrap();
    r.meeting();
    r.cmd("stop", "meeting");
    nap(300);
    assert_eq!(r.read("ctl/dnd"), "true\n");
}

#[test]
fn a_clean_stop_mid_meeting_keeps_the_transcript() {
    for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        let mut r = Rig::new("dnd = false");
        r.up();
        let dir = r.meeting();
        r.down(sig);
        assert_eq!(r.recorders(), 0);
        assert_eq!(r.queued(), [dir.to_str().unwrap()]);
        assert!(!r.root.join("run/live.json").exists());
        r.up();
        r.transcribed(&dir);
    }
}

#[test]
fn a_crash_mid_meeting_keeps_the_transcript() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    r.down(libc::SIGKILL);
    r.until("the recorder is gone", |r| r.recorders() == 0);
    r.up();
    r.transcribed(&dir);
}

#[test]
fn a_signal_while_a_meeting_stops_loses_nothing() {
    let mut r = Rig::new("dnd = false");
    r.ctl("slow");
    r.up();
    let dir = r.meeting();
    let mut stop = r.command(&["stop"]);
    let mut stop = stop
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The lamp stays lit for as long as the recorder runs.
    r.until("stopping", |r| r.snap()["meeting"]["stopping"] == true);
    assert_eq!(r.snap()["lamp"], "recording");
    assert_eq!(r.recorders(), 1);
    assert!(r.read("run/live.json").contains(dir.to_str().unwrap()));
    assert_eq!(r.cmd("start", "meeting")["ok"], false);
    r.down(libc::SIGTERM);
    let _ = stop.wait();
    assert_eq!(r.recorders(), 0);
    assert_eq!(r.queued(), [dir.to_str().unwrap()]);
}

#[test]
fn a_crash_while_a_meeting_stops_loses_nothing() {
    let mut r = Rig::new("dnd = false");
    r.ctl("slow");
    r.up();
    let dir = r.meeting();
    let mut stop = r.command(&["stop"]);
    let mut stop = stop
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    r.until("stopping", |r| r.snap()["meeting"]["stopping"] == true);
    r.down(libc::SIGKILL);
    let _ = stop.wait();
    r.up();
    r.transcribed(&dir);
}

#[test]
fn it_stops_with_nobody_to_tell() {
    let mut r = Rig::new("dnd = false");
    let mut c = r.command(&["daemon"]);
    c.stdout(Stdio::null()).stderr(Stdio::piped());
    r.start(c);
    let dir = r.meeting();
    // Its terminal closed.
    drop(r.daemon.as_mut().unwrap().stderr.take());
    r.down(libc::SIGTERM);
    assert_eq!(r.recorders(), 0);
    assert_eq!(r.queued(), [dir.to_str().unwrap()]);
}

#[test]
fn a_broken_config_changes_nothing_mid_meeting() {
    let mut r = Rig::new("dnd = false\ntranscribe = false\nsource = \"usb_mic\"\nchunk = 10");
    r.up();
    let dir = r.meeting();
    let good = r.read("cfg/config.toml");
    std::fs::write(r.root.join("cfg/config.toml"), "[meeting\n").unwrap();
    r.until("the error shows", |r| r.snap()["config_error"].is_string());
    r.until("the second chunk", |r| r.snap()["meeting"]["chunk"] == 2);
    // The recorder logs its arguments once it runs, a moment after it starts.
    r.until("its recorder runs", |r| {
        r.read("ctl/pw-record.log").lines().count() == 2
    });
    let log = r.read("ctl/pw-record.log");
    assert_eq!(log.matches("--target usb_mic").count(), 2, "{log}");
    r.cmd("stop", "meeting");
    assert!(r.queued().is_empty());
    r.until("it is listed", |r| r.row(&dir)["transcript"] == "missing");
    std::fs::write(r.root.join("cfg/config.toml"), good).unwrap();
    r.until("the error goes", |r| r.snap()["config_error"].is_null());
}

#[test]
fn a_saved_config_does_not_move_a_meeting_to_another_mic() {
    let mut r = Rig::new("dnd = false\nsource = \"usb_mic\"\nchunk = 10");
    r.up();
    r.meeting();
    r.config("dnd = false\nsource = \"webcam\"\nchunk = 10");
    r.until("the second chunk", |r| r.snap()["meeting"]["chunk"] == 2);
    // The recorder logs its arguments once it runs, a moment after it starts.
    r.until("its recorder runs", |r| {
        r.read("ctl/pw-record.log").lines().count() == 2
    });
    let log = r.read("ctl/pw-record.log");
    assert_eq!(log.matches("--target usb_mic").count(), 2, "{log}");
}

#[test]
fn a_recorder_that_comes_back_does_not_end_the_meeting() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    r.ctl("die");
    let pid = r.read("run/live.json");
    let pid: Value = serde_json::from_str(&pid).unwrap();
    unsafe {
        libc::kill(
            -(pid["meeting_pgid"].as_i64().unwrap() as i32),
            libc::SIGKILL,
        )
    };
    r.until("it says so", |r| {
        r.snap()["problem"]
            .as_str()
            .is_some_and(|p| p.contains("keeps exiting"))
    });
    r.unctl("die");
    r.until("it records again", |r| {
        r.recorders() == 1 && r.snap()["problem"].is_null()
    });
    assert_eq!(r.snap()["meeting"]["dir"], dir.to_str().unwrap());
    r.cmd("stop", "meeting");
    r.transcribed(&dir);
}

#[test]
fn a_mic_that_cannot_be_recorded_is_not_a_saved_meeting() {
    let mut r = Rig::new("dnd = false");
    r.ctl("die");
    r.up();
    r.cmd("start", "meeting");
    r.until("it gives up", |r| r.snap()["meeting"].is_null());
    r.until("the notification", |r| {
        r.read("ctl/notify.log")
            .contains("Meeting recording failed")
    });
    let notes = r.read("ctl/notify.log");
    assert!(!notes.contains("Meeting saved"), "{notes}");
    assert!(r.queued().is_empty());
    assert!(r.snap()["problem"].is_string());
}

#[test]
fn a_recorder_that_writes_nothing_is_noticed() {
    let mut r = Rig::new("dnd = false");
    r.ctl("mute");
    r.up();
    r.cmd("start", "meeting");
    r.until("it says so", |r| {
        r.snap()["problem"]
            .as_str()
            .is_some_and(|p| p.contains("records nothing"))
    });
    r.until("the notification", |r| {
        r.read("ctl/notify.log")
            .contains("Nothing is being recorded")
    });
    r.unctl("mute");
    r.until("it is over", |r| r.snap()["problem"].is_null());
}

#[test]
fn a_mark_is_where_the_audio_is() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    // The recorder stands still for three seconds, as in a suspend.
    r.ctl("mute");
    nap(3000);
    r.unctl("mute");
    nap(300);
    r.ask(json!({"cmd":"mark"}));
    nap(2000);
    r.cmd("stop", "meeting");
    let marks: Value = serde_json::from_str(
        &r.read(
            dir.join("marks.json")
                .strip_prefix(&r.root)
                .unwrap()
                .to_str()
                .unwrap(),
        ),
    )
    .unwrap();
    let at = marks[0]["at"].as_f64().unwrap();
    let audio = bytes(&dir) as f64 / 32_000.0;
    assert!(at < audio - 1.0, "mark at {at} of {audio} s");
    let md = r.transcribed(&dir);
    let after = md.split("HUMAN MARK · M1").nth(1).unwrap();
    assert!(after.contains("heard"), "{md}");
}

#[test]
fn a_start_that_fails_says_so_everywhere() {
    let mut r = Rig::new("dnd = false");
    std::fs::write(r.root.join("meetings"), "a file").unwrap();
    r.up();
    let said = r.cmd("start", "meeting");
    assert_eq!(said["ok"], false);
    assert!(r.snap()["problem"].as_str().unwrap().contains("meetings"));
    assert!(r.snap()["meeting"].is_null());
    r.until("the notification", |r| {
        r.read("ctl/notify.log").contains("Recording did not start")
    });
}

#[test]
fn the_meeting_being_recorded_is_not_queued() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    let said = r.ask(json!({"cmd":"queue","dir":dir}));
    assert_eq!(said["ok"], false, "{said}");
    r.cmd("stop", "meeting");
    r.transcribed(&dir);
}

#[test]
fn lineside_picks_the_region_when_it_is_installed() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let lineside = r.root.join("bin/lineside");
    let args = r.root.join("lineside-args");
    script(
        &lineside,
        &format!(
            "#!/bin/sh\necho \"$@\" > {}\necho '10,20 300x200'\n",
            args.display()
        ),
    );
    let code = |r: &Rig| {
        let o = r.command(&["start", "screen"]).output().unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    assert_eq!(code(&r).0, Some(0));
    assert_eq!(r.snap()["screen"]["geometry"], "10,20 300x200");
    let said = std::fs::read_to_string(&args).unwrap();
    assert!(said.starts_with("pick --prompt"), "{said}");
    r.cmd("stop", "screen");
    r.until("the capture is saved", |r| r.snap()["screen"].is_null());
    // A cancelled pick (exit 1, nothing said) records nothing.
    script(&lineside, "#!/bin/sh\nexit 1\n");
    assert_eq!(code(&r), (Some(0), String::new()));
    assert!(r.snap()["screen"].is_null());
    // A picker that broke says so.
    script(
        &lineside,
        "#!/bin/sh\necho 'lineside: the picker did not start' >&2\nexit 1\n",
    );
    let (c, said) = code(&r);
    assert_eq!(c, Some(1));
    assert!(said.contains("picker did not start"), "{said}");
}

#[test]
fn the_next_capture_starts_while_the_last_is_saved() {
    let mut r = Rig::new("dnd = false");
    r.up();
    assert_eq!(r.cmd("start", "screen")["message"], "recording the screen");
    assert_eq!(r.snap()["lamp"], "recording");
    nap(1100);
    r.cmd("stop", "screen");
    assert_eq!(r.snap()["lamp"], "processing");
    assert_eq!(r.cmd("start", "screen")["message"], "recording the screen");
    let s = r.snap();
    assert_eq!(s["lamp"], "recording");
    assert_eq!(s["saving"].as_array().unwrap().len(), 1);
    nap(300);
    r.cmd("stop", "screen");
    r.until("both are saved", |r| {
        r.snap()["saving"].as_array().unwrap().is_empty()
    });
    let files: Vec<String> = std::fs::read_dir(r.root.join("videos"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(files, ["normalized\n", "normalized\n"]);
}

#[test]
fn a_stop_during_the_loudness_pass_keeps_the_capture() {
    let mut r = Rig::new("dnd = false");
    r.up();
    r.cmd("start", "screen");
    nap(300);
    r.cmd("stop", "screen");
    nap(300);
    r.down(libc::SIGTERM);
    let files: Vec<String> = std::fs::read_dir(r.root.join("videos"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("capture\n"), "{files:?}");
}

#[test]
fn a_meeting_folder_through_a_symlink_is_one_meeting() {
    let mut r = Rig::new("dnd = false");
    std::fs::create_dir_all(r.root.join("real")).unwrap();
    std::os::unix::fs::symlink(r.root.join("real"), r.root.join("meetings")).unwrap();
    r.up();
    let dir = r.meeting();
    r.ctl("transcribe-fail");
    r.cmd("stop", "meeting");
    r.until("it failed", |r| r.row(&dir)["transcript"] == "failed");
    let job = r.snap()["jobs"][0].clone();
    assert!(
        job["error"].as_str().unwrap().contains("exit status: 3"),
        "{job}"
    );
    // Queued by its real path, it is the same job.
    r.unctl("transcribe-fail");
    let real = dir.canonicalize().unwrap();
    assert_eq!(r.ask(json!({"cmd":"queue","dir":real}))["ok"], true);
    r.transcribed(&dir);
    assert!(r.snap()["jobs"].as_array().unwrap().is_empty());
}

#[test]
fn a_program_installed_over_still_transcribes() {
    let mut r = Rig::new("dnd = false");
    let exe = r.root.join("bin/logbook");
    install(Path::new(env!("CARGO_BIN_EXE_logbook")), &exe);
    let mut c = r.command_of(&exe, &["daemon"]);
    c.stdout(Stdio::null()).stderr(Stdio::null());
    r.start(c);
    let dir = r.meeting();
    // `install` unlinks the old file.
    std::fs::remove_file(&exe).unwrap();
    install(Path::new(env!("CARGO_BIN_EXE_logbook")), &exe);
    r.cmd("stop", "meeting");
    r.transcribed(&dir);
}

#[test]
fn an_idle_daemon_tells_the_drawer_nothing() {
    let mut r = Rig::new("dnd = false");
    r.up();
    nap(1000);
    let mut s = UnixStream::connect(r.root.join("run/logbook.sock")).unwrap();
    s.write_all(b"{\"cmd\":\"subscribe\",\"kind\":\"board\"}\n")
        .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut lines = BufReader::new(s).lines();
    assert!(lines.next().unwrap().unwrap().contains("snapshot"));
    // Looking again finds only the clock moved.
    for _ in 0..3 {
        r.snap();
        r.ask(json!({"cmd":"rescan"}));
        nap(200);
    }
    assert!(lines.next().unwrap().is_err(), "nothing changed");
}

/// A Switchyard with the transcribe task: it stays busy a moment after the
/// worker is done, as the real one does, and can be told not to answer.
struct Yard {
    busy: Arc<AtomicBool>,
    silent: Arc<AtomicBool>,
    runs: Arc<Mutex<Vec<String>>>,
}

fn yard(r: &Rig) -> Yard {
    let y = Yard {
        busy: Arc::default(),
        silent: Arc::default(),
        runs: Arc::default(),
    };
    let l = UnixListener::bind(r.root.join("yard/yard.sock")).unwrap();
    let (busy, silent, runs) = (y.busy.clone(), y.silent.clone(), y.runs.clone());
    let template: Vec<(String, std::ffi::OsString)> = r
        .command(&[])
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_owned())))
        .collect();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut line = String::new();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            if reader.read_line(&mut line).is_err() || silent.load(Ordering::Relaxed) {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = if req["cmd"] == "snapshot" {
                let phase = if busy.load(Ordering::Relaxed) {
                    "building"
                } else {
                    "ok"
                };
                json!({"ok":true,"snapshot":{"tasks":[
                    {"id":"logbook-transcribe","label":"logbook transcribe","phase":phase}],
                    "mainline":{}}})
            } else if busy.swap(true, Ordering::Relaxed) {
                json!({"ok":true,"message":"logbook transcribe is already building"})
            } else {
                let dir = req["params"]["dir"].as_str().unwrap().to_string();
                runs.lock().unwrap().push(dir.clone());
                let (busy, template) = (busy.clone(), template.clone());
                std::thread::spawn(move || {
                    let _ = Command::new(env!("CARGO_BIN_EXE_logbook"))
                        .args(["transcribe", &dir])
                        .env_clear()
                        .envs(template)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    nap(300);
                    busy.store(false, Ordering::Relaxed);
                });
                json!({"ok":true,"message":"building logbook transcribe"})
            };
            let _ = (&s).write_all(format!("{reply}\n").as_bytes());
        }
    });
    y
}

/// A meeting folder with one closed chunk.
fn old_meeting(r: &Rig, name: &str) -> PathBuf {
    let dir = r.root.join("meetings").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut wav =
        b"RIFF\x24\x7d\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80>\0\0\0}\0\0\x02\0\x10\0data\0}\0\0"
            .to_vec();
    wav.extend([0u8; 32_000]);
    std::fs::write(dir.join("chunk-001-100000.wav"), wav).unwrap();
    dir
}

#[test]
fn switchyard_takes_one_after_another() {
    let mut r = Rig::new("dnd = false");
    let y = yard(&r);
    let dirs = [
        old_meeting(&r, "2026-11-11_10-01-00"),
        old_meeting(&r, "2026-11-11_10-02-00"),
    ];
    r.up();
    for d in &dirs {
        assert_eq!(r.ask(json!({"cmd":"queue","dir":d}))["ok"], true);
    }
    for d in &dirs {
        r.transcribed(d);
    }
    assert!(r.snap()["jobs"].as_array().unwrap().is_empty());
    assert_eq!(y.runs.lock().unwrap().len(), 2);
}

#[test]
fn a_restart_and_a_silent_switchyard_fail_nothing() {
    let mut r = Rig::new("dnd = false");
    r.ctl("transcribe-slow");
    let y = yard(&r);
    let dir = old_meeting(&r, "2026-11-11_10-01-00");
    r.up();
    r.ask(json!({"cmd":"queue","dir":dir}));
    r.until("it runs", |_| y.busy.load(Ordering::Relaxed));
    // The daemon restarts while Switchyard transcribes.
    r.down(libc::SIGTERM);
    r.up();
    nap(200);
    assert_ne!(r.snap()["jobs"][0]["state"], "failed");
    r.transcribed(&dir);
    r.until("the queue is empty", |r| {
        r.snap()["jobs"].as_array().unwrap().is_empty()
    });

    // Switchyard does not answer for a while.
    let next = old_meeting(&r, "2026-11-11_10-02-00");
    r.until("idle", |_| !y.busy.load(Ordering::Relaxed));
    r.ask(json!({"cmd":"queue","dir":next}));
    r.until("it runs", |_| y.busy.load(Ordering::Relaxed));
    y.silent.store(true, Ordering::Relaxed);
    nap(4000);
    y.silent.store(false, Ordering::Relaxed);
    r.transcribed(&next);
    assert!(!r.read("ctl/notify.log").contains("Transcript failed"));
}

#[test]
fn a_transcript_from_a_terminal_beside_the_queues() {
    let mut r = Rig::new("dnd = false");
    r.ctl("transcribe-slow");
    let dir = old_meeting(&r, "2026-11-11_10-01-00");
    r.up();
    r.ask(json!({"cmd":"queue","dir":dir}));
    r.until("it runs", |r| r.snap()["jobs"][0]["runner"] == "direct");
    let out = r
        .command(&["transcribe", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    r.transcribed(&dir);
    assert!(r.snap()["jobs"].as_array().unwrap().is_empty());
    assert!(!r.read("ctl/notify.log").contains("Transcript failed"));
}

#[test]
fn the_cli_says_what_it_does_not_take() {
    let mut r = Rig::new("dnd = false");
    let code = |c: &mut Command| {
        let o = c.output().unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    assert_eq!(code(&mut r.command(&["list", "--jsn"])).0, Some(1));
    // wl-copy that fails copied nothing.
    let dir = old_meeting(&r, "2026-11-11_10-01-00");
    std::fs::write(dir.join("transcript.md"), "# x\n").unwrap();
    let wl = r.root.join("bin/wl-copy");
    script(&wl, "#!/bin/sh\ncat >/dev/null\nexit 1\n");
    let (c, said) = code(&mut r.command(&["copy", dir.to_str().unwrap()]));
    assert_eq!(c, Some(1), "{said}");
    // slurp that broke is not an Escape.
    let slurp = r.root.join("bin/slurp");
    let put = |s: &str| script(&slurp, &format!("#!/bin/sh\necho '{s}' >&2\nexit 1\n"));
    r.up();
    let no_lineside = r.root.join("bin");
    put("selection cancelled");
    assert_eq!(
        code(r.command(&["start", "screen"]).env("PATH", &no_lineside)).0,
        Some(0)
    );
    put("compositor does not support wlr-layer-shell");
    let (c, said) = code(r.command(&["start", "screen"]).env("PATH", &no_lineside));
    assert_eq!(c, Some(1));
    assert!(said.contains("wlr-layer-shell"), "{said}");
    // No window opens: the drawer's program is a stand-in.
    assert_eq!(
        code(&mut r.command(&["toggle", "--center"])),
        (Some(0), String::new())
    );
    // Not watching the mic is a choice; a PipeWire that does not answer, as
    // here, is what doctor calls a failure.
    let o = r.command(&["doctor"]).output().unwrap();
    let said = String::from_utf8_lossy(&o.stdout).into_owned();
    assert_eq!(o.status.code(), Some(0), "{said}");
    let file = r.root.join("cfg/config.toml");
    let cfg = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, cfg.replace("watch = false", "watch = true")).unwrap();
    r.until("it watches", |r| r.snap()["mic_unwatched"] != true);
    let o = r.command(&["doctor"]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn timetable_meta_rich_marks_v2_transcript_and_cli_handoffs() {
    let mut r = Rig::new("dnd = false");
    std::fs::create_dir_all(r.root.join("tt")).unwrap();
    let tt_sock = r.root.join("tt/timetable.sock");
    let listener = UnixListener::bind(&tt_sock).unwrap();
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                let reply = json!({
                    "ok": true,
                    "snapshot": {
                        "events": [{
                            "uid": "cutover-1@example.com",
                            "title": "Athena Cutover Sync",
                            "start": now_s - 120,
                            "end": now_s + 1800,
                            "all_day": false,
                            "location": "",
                            "link": "https://zoom.us/j/12345",
                            "kind": "zoom",
                            "own": false,
                            "away": false,
                            "organizer": { "name": "Nate", "email": "nate@example.com" },
                            "attendees": [
                                { "name": "Nate", "email": "nate@example.com" },
                                { "name": "Alice", "email": "alice@example.com" }
                            ]
                        }]
                    }
                });
                let _ = writeln!(writer, "{reply}");
            }
        }
    });

    r.up();
    assert_eq!(r.ask(json!({"cmd":"start","what":"meeting"}))["ok"], true);
    r.until("timetable title attached", |r| {
        r.snap()["meeting"]["title"] == "Athena Cutover Sync"
    });
    nap(700);
    let m1 = r.ask(json!({"cmd":"mark","kind":"decision","note":"Keep fallback enabled"}));
    assert_eq!(m1["ok"], true, "{m1}");
    let m2 = r.ask(json!({"cmd":"mark","at":0.1,"note":"Pinned note"}));
    assert_eq!(m2["ok"], true, "{m2}");
    let dir = PathBuf::from(r.snap()["meeting"]["dir"].as_str().unwrap());
    assert_eq!(r.ask(json!({"cmd":"stop","what":"meeting"}))["ok"], true);
    r.transcribed(&dir);

    let meta_s = std::fs::read_to_string(dir.join("meta.json")).unwrap();
    assert!(meta_s.contains("Athena Cutover Sync"), "{meta_s}");
    assert!(meta_s.contains("Alice"), "{meta_s}");
    assert!(dir.join("segments.json").exists());

    let tx = std::fs::read_to_string(dir.join("transcript.md")).unwrap();
    assert!(tx.contains("schema: logbook.transcript.v2\n"), "{tx}");
    assert!(tx.contains("title: \"Athena Cutover Sync\"\n"), "{tx}");
    assert!(tx.contains("## Mark Index\n"), "{tx}");
    assert!(tx.contains("Keep fallback enabled"), "{tx}");
    assert!(tx.contains("HUMAN ASIDE"), "{tx}");
    assert!(tx.contains("Pinned note"), "{tx}");

    let show_json = r
        .command(&["show", dir.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(show_json.status.success());
    let parsed: Value = serde_json::from_slice(&show_json.stdout).unwrap();
    assert_eq!(parsed["meta"]["title"], "Athena Cutover Sync");
    assert_eq!(parsed["marks"].as_array().unwrap().len(), 2);

    let agent_out = r
        .command(&["show", dir.to_str().unwrap(), "--for-agent"])
        .output()
        .unwrap();
    assert!(agent_out.status.success());
    let agent_txt = String::from_utf8_lossy(&agent_out.stdout);
    assert!(agent_txt.contains("# Athena Cutover Sync"), "{agent_txt}");
    assert!(agent_txt.contains("Keep fallback enabled"), "{agent_txt}");
}

#[test]
fn brief_pipeline_preserves_raw_transcript_and_sync_appends_idempotently() {
    let mut r = Rig::new("dnd = false");
    let fake_brief = r.root.join("bin/fake-brief");
    script(
        &fake_brief,
        r#"#!/bin/sh
cat >/dev/null
cat <<'EOF'
{"summary":["Fallback confirmed [M1]."],"decisions":["Keep fallback [M1]."],"open_questions":["Rollback owner?"],"follow_ups":[{"title":"Check staging toggle","owner":"Nate","due":"2026-12-30","project":"athena","cite":"M1"}],"sync_note_bullets":["Fallback stays on [M1]."]}
EOF
"#,
    );
    let sync_note = r.root.join("notes/cutover.md");
    std::fs::create_dir_all(sync_note.parent().unwrap()).unwrap();
    std::fs::write(&sync_note, "# Cutover Log\n").unwrap();
    let root_s = r.root.display().to_string();
    std::fs::write(
        r.root.join("cfg/config.toml"),
        format!(
            "[meeting]\ndir = \"{root_s}/meetings\"\ndnd = false\n\
             [screen]\ndir = \"{root_s}/videos\"\n\
             [transcribe]\ncommand = [\"{root_s}/bin/transcriber\"]\nwrap = []\n\
             [brief]\nenabled = true\nrunner = \"direct\"\ncommand = [\"{root_s}/bin/fake-brief\"]\n\
             [[brief.sync_notes]]\nmatch = \"*Cutover*\"\npath = \"{}\"\nauto_append = false\n\
             [mic]\nwatch = false\n",
            sync_note.display()
        ),
    )
    .unwrap();

    let dir = old_meeting(&r, "2026-12-24_10-00-00");
    std::fs::write(dir.join("meta.json"), r#"{"title":"Athena Cutover Sync"}"#).unwrap();
    std::fs::write(
        dir.join("marks.json"),
        r#"[{"id":"m1","at":0.5,"kind":"decision","note":"Keep fallback"}]"#,
    )
    .unwrap();

    r.up();
    assert_eq!(r.ask(json!({"cmd":"queue","dir":dir}))["ok"], true);
    r.transcribed(&dir);
    let tx_before = std::fs::read(dir.join("transcript.md")).unwrap();

    r.until("brief.md created", |_| dir.join("brief.md").exists());
    r.until("brief queue drained", |r| {
        r.snap()
            .get("brief_jobs")
            .and_then(|v| v.as_array())
            .is_none_or(|a| a.is_empty())
    });

    let tx_after = std::fs::read(dir.join("transcript.md")).unwrap();
    assert_eq!(tx_before, tx_after, "raw transcript.md must stay unchanged");
    let brief_md = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert!(brief_md.contains("Fallback confirmed [M1]."), "{brief_md}");
    assert!(brief_md.contains("1/1 marks cited"), "{brief_md}");

    let a1 = r
        .command(&["sync-append", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(a1.status.success());
    let a2 = r
        .command(&["sync-append", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(a2.status.success());
    let synced = std::fs::read_to_string(&sync_note).unwrap();
    assert_eq!(
        synced
            .matches("<!-- logbook:meeting id=2026-12-24_10-00-00 -->")
            .count(),
        1
    );
}

#[test]
fn cli_makes_no_throwaway_socket_connections() {
    let r = Rig::new("");
    let run_dir = r.root.join("run");
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sock = run_dir.join("logbook.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();

    let accepted = Arc::new(AtomicU32::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let acc = accepted.clone();
    let stop = done.clone();
    listener.set_nonblocking(true).unwrap();
    let srv = std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    acc.fetch_add(1, Ordering::AcqRel);
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut line = String::new();
                    if BufReader::new(s.try_clone().unwrap())
                        .read_line(&mut line)
                        .is_ok_and(|n| n > 0)
                    {
                        let reply = if line.contains("\"snapshot\"") {
                            json!({"ok": true, "snapshot": {
                                "version": "0.0.0", "now": 0.0, "lamp": "off",
                                "meeting": null, "screen": null, "saving": [],
                                "dictation": "stopped", "mic": [], "mic_known": true,
                                "jobs": [], "recordings": [], "dnd_held": false,
                                "config_error": null, "problem": null
                            }})
                        } else {
                            json!({"ok": true, "message": "ok"})
                        };
                        let _ = s.write_all(format!("{reply}\n").as_bytes());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    for (args, want) in [
        (&["mark", "hi"][..], 1),
        (&["stop"][..], 1),
        (&["toggle", "meeting"][..], 2),
    ] {
        accepted.store(0, Ordering::Release);
        let out = r.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            accepted.load(Ordering::Acquire),
            want,
            "unexpected connect count for {args:?}"
        );
    }

    done.store(true, Ordering::Release);
    let _ = srv.join();
}

#[test]
fn screen_backends_and_missing_ffmpeg_skip_loudnorm() {
    let mut r = Rig::new("dnd = false");
    r.up();
    assert_eq!(r.cmd("start", "screen")["message"], "recording the screen");
    nap(300);
    r.cmd("stop", "screen");
    r.until("gsr capture saved", |r| {
        r.snap()["saving"].as_array().unwrap().is_empty()
    });
    let gsr_log = r.read("ctl/gsr.log");
    assert!(gsr_log.contains("-w 10x10+0+0"), "{gsr_log}");
    assert!(gsr_log.contains("-a default_output"), "{gsr_log}");
    assert!(gsr_log.contains("-o "), "{gsr_log}");
    assert_eq!(r.snap()["problem"], Value::Null);
    r.down(libc::SIGTERM);

    // Explicit wf-recorder backend and no ffmpeg on PATH: keeps MP4 without error.
    let mut r2 = Rig::new("dnd = false");
    std::fs::remove_file(r2.root.join("bin/ffmpeg")).unwrap();
    let root_s = r2.root.display().to_string();
    std::fs::write(
        r2.root.join("cfg/config.toml"),
        format!(
            "[meeting]\ndir = \"{root_s}/meetings\"\ndnd = false\n\
             [screen]\ndir = \"{root_s}/videos\"\nbackend = \"wf-recorder\"\nloudnorm = true\ndnd = false\n\
             [transcribe]\ncommand = [\"{root_s}/bin/transcriber\"]\nwrap = []\n\
             [mic]\nwatch = false\n"
        ),
    )
    .unwrap();
    let mut c = r2.command(&["daemon"]);
    c.env("PATH", r2.root.join("bin"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    r2.start(c);
    assert_eq!(r2.cmd("start", "screen")["message"], "recording the screen");
    nap(300);
    r2.cmd("stop", "screen");
    r2.until("wf capture saved", |r| {
        r.snap()["saving"].as_array().unwrap().is_empty()
    });
    assert!(r2.read("ctl/wf-recorder.log").contains("-g 0,0 10x10"));
    assert_eq!(r2.snap()["problem"], Value::Null);
    let files: Vec<String> = std::fs::read_dir(r2.root.join("videos"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("capture\n"), "{files:?}");
}

#[test]
fn native_dictation_records_transcribes_cancels_and_toggles_history() {
    let mut r = Rig::new("dnd = false");
    let fake_stt = r.root.join("bin/fake-stt");
    script(
        &fake_stt,
        "#!/bin/sh\necho 'read_audio_data: 32000'\necho '[BLANK_AUDIO] hello native'\n",
    );
    let root_s = r.root.display().to_string();
    std::fs::write(
        r.root.join("cfg/config.toml"),
        format!(
            "[meeting]\ndir = \"{root_s}/meetings\"\ndnd = false\n\
             [screen]\ndir = \"{root_s}/videos\"\n\
             [stt]\nbackend = \"cmd\"\ncommand = [\"{root_s}/bin/fake-stt\"]\n\
             [dictate]\ndelivery = \"clipboard\"\nhistory = true\n\
             [mic]\nwatch = false\n"
        ),
    )
    .unwrap();
    let mut c = r.command(&["daemon"]);
    c.env("LOGBOOK_DATA_DIR", r.root.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    r.start(c);

    // Ensure voxtype being absent does not darken native dictation readiness.
    assert_eq!(r.snap()["dictation"], "idle");
    assert_eq!(r.snap()["stt_backend"], "cmd");
    assert_eq!(r.read("run/dictation-state").trim(), "idle");

    std::fs::write(r.root.join("ctl/loud"), "").unwrap();
    assert_eq!(r.ask(json!({"cmd":"dictate_start"}))["ok"], true);
    assert_eq!(r.snap()["dictation"], "recording");
    assert_eq!(r.snap()["lamp"], "dictating");
    assert_eq!(r.read("run/dictation-state").trim(), "recording");
    nap(600);

    assert_eq!(r.ask(json!({"cmd":"dictate_stop"}))["ok"], true);
    r.until("dictation returns idle", |r| {
        r.snap()["dictation"] == "idle"
    });
    assert_eq!(r.read("run/dictation-state").trim(), "idle");
    r.until("history entry recorded", |r| {
        r.snap()["history"]["entries"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    });
    let entry = r.snap()["history"]["entries"][0].clone();
    assert_eq!(entry["text"], "hello native");
    assert_eq!(r.snap()["history"]["native"], true);
    // In headless tests Wayland clipboard isn't present so delivery reports output_failed
    // while still recording the transcribed text cleanly in history.
    assert!(
        matches!(
            entry["outcome"].as_str(),
            Some("delivered" | "output_failed")
        ),
        "{entry}"
    );

    // Cancel path writes a cancelled entry and leaves state idle.
    assert_eq!(r.ask(json!({"cmd":"dictate_start"}))["ok"], true);
    nap(200);
    assert_eq!(r.ask(json!({"cmd":"dictate_cancel"}))["ok"], true);
    r.until("cancelled entry recorded", |r| {
        r.snap()["history"]["entries"]
            .as_array()
            .is_some_and(|a| a.len() == 2)
    });
    assert_eq!(r.snap()["history"]["entries"][0]["outcome"], "cancelled");

    // Silent clip is gated as empty without invoking STT.
    let _ = std::fs::remove_file(r.root.join("ctl/loud"));
    assert_eq!(r.ask(json!({"cmd":"dictate_start"}))["ok"], true);
    nap(500);
    assert_eq!(r.ask(json!({"cmd":"dictate_stop"}))["ok"], true);
    r.until("silent entry recorded", |r| {
        r.snap()["history"]["entries"]
            .as_array()
            .is_some_and(|a| a.len() == 3)
    });
    assert_eq!(r.snap()["history"]["entries"][0]["outcome"], "empty");
    assert_eq!(r.snap()["history"]["entries"][0]["text"], "");

    // Toggle history pauses then resumes.
    assert_eq!(r.ask(json!({"cmd":"dictate_toggle_history"}))["ok"], true);
    r.until("history paused", |r| r.snap()["history"]["paused"] == true);
    assert_eq!(r.ask(json!({"cmd":"dictate_toggle_history"}))["ok"], true);
    r.until("history resumed", |r| {
        r.snap()["history"]["paused"] == false
    });
}

#[test]
fn doctor_passes_without_legacy_tools() {
    let r = Rig::new("dnd = false");
    let min_bin = r.root.join("min-bin");
    std::fs::create_dir_all(&min_bin).unwrap();
    for tool in ["gpu-screen-recorder", "lineside", "whisper-cli"] {
        script(&min_bin.join(tool), "#!/bin/sh\nexit 0\n");
    }
    let model = r.root.join("model.bin");
    std::fs::write(&model, b"ggml").unwrap();
    let root_s = r.root.display().to_string();
    std::fs::write(
        r.root.join("cfg/config.toml"),
        format!(
            "[meeting]\ndir = \"{root_s}/meetings\"\n\
             [screen]\ndir = \"{root_s}/videos\"\n\
             [stt]\nmodel = \"{}\"\n",
            model.display()
        ),
    )
    .unwrap();
    let out = r
        .command(&["doctor"])
        .env("PATH", &min_bin)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("gpu-screen-recorder"), "{stdout}");
    assert!(stdout.contains("lineside"), "{stdout}");
    assert!(stdout.contains("whisper-cli"), "{stdout}");
}

#[test]
fn dictation_cancel_during_cmd_transcribing_discards_result() {
    let mut r = Rig::new("dnd = false");
    let fake_stt = r.root.join("bin/slow-stt");
    script(&fake_stt, "#!/bin/sh\nsleep 5\necho 'should not deliver'\n");
    let root_s = r.root.display().to_string();
    std::fs::write(
        r.root.join("cfg/config.toml"),
        format!(
            "[meeting]\ndir = \"{root_s}/meetings\"\ndnd = false\n\
             [screen]\ndir = \"{root_s}/videos\"\n\
             [stt]\nbackend = \"cmd\"\ncommand = [\"{root_s}/bin/slow-stt\"]\n\
             [dictate]\ndelivery = \"clipboard\"\nhistory = true\n\
             [mic]\nwatch = false\n"
        ),
    )
    .unwrap();
    let mut c = r.command(&["daemon"]);
    c.env("LOGBOOK_DATA_DIR", r.root.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    r.start(c);

    std::fs::write(r.root.join("ctl/loud"), "").unwrap();
    assert_eq!(r.ask(json!({"cmd":"dictate_start"}))["ok"], true);
    nap(500);
    assert_eq!(r.ask(json!({"cmd":"dictate_stop"}))["ok"], true);
    r.until("dictation transcribing", |r| {
        r.snap()["dictation"] == "transcribing"
    });
    assert_eq!(r.ask(json!({"cmd":"dictate_cancel"}))["ok"], true);
    r.until("dictation cancelled to idle", |r| {
        r.snap()["dictation"] == "idle"
    });
    assert_eq!(r.snap()["problem"], Value::Null);
    r.until("cancelled history entry recorded", |r| {
        r.snap()["history"]["entries"]
            .as_array()
            .is_some_and(|a| a.len() == 1)
    });
    let e = &r.snap()["history"]["entries"][0];
    assert_eq!(e["outcome"], "cancelled", "{e}");
    assert_eq!(e["text"], "", "{e}");
    assert_eq!(r.snap()["problem"], Value::Null);
}

#[test]
fn dictation_cancel_during_http_transcribing_discards_result() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            std::thread::sleep(Duration::from_millis(400));
            let body = r#"{"text":"should not deliver"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let mut r = Rig::new("dnd = false");
    let root_s = r.root.display().to_string();
    std::fs::write(
        r.root.join("cfg/config.toml"),
        format!(
            "[meeting]\ndir = \"{root_s}/meetings\"\ndnd = false\n\
             [screen]\ndir = \"{root_s}/videos\"\n\
             [stt]\nbackend = \"http\"\nurl = \"http://127.0.0.1:{port}/v1/audio/transcriptions\"\n\
             [dictate]\ndelivery = \"clipboard\"\nhistory = true\n\
             [mic]\nwatch = false\n"
        ),
    )
    .unwrap();
    let mut c = r.command(&["daemon"]);
    c.env("LOGBOOK_DATA_DIR", r.root.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    r.start(c);

    std::fs::write(r.root.join("ctl/loud"), "").unwrap();
    assert_eq!(r.ask(json!({"cmd":"dictate_start"}))["ok"], true);
    nap(500);
    assert_eq!(r.ask(json!({"cmd":"dictate_stop"}))["ok"], true);
    r.until("dictation transcribing", |r| {
        r.snap()["dictation"] == "transcribing"
    });
    assert_eq!(r.ask(json!({"cmd":"dictate_cancel"}))["ok"], true);
    r.until("dictation cancelled to idle", |r| {
        r.snap()["dictation"] == "idle"
    });
    let _ = srv.join();
    nap(200);
    assert_eq!(r.snap()["dictation"], "idle");
    assert_eq!(r.snap()["problem"], Value::Null);
    let entries = r.snap()["history"]["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !entries.iter().any(|e| e["text"]
            .as_str()
            .unwrap_or("")
            .contains("should not deliver")),
        "{entries:?}"
    );
    assert!(
        entries.iter().any(|e| e["outcome"] == "cancelled"),
        "{entries:?}"
    );
}

#[test]
fn telegraph_holds_do_not_disturb_when_it_answers() {
    let mut r = Rig::new("");
    std::fs::write(r.root.join("ctl/telegraph"), "off\n").unwrap();
    r.up();
    r.meeting();
    r.until("dnd on", |r| r.read("ctl/telegraph") == "on\n");
    assert_eq!(r.read("ctl/dnd"), "false\n", "swaync is left alone");
    // A crash: the next daemon gives it back to the one it was taken from.
    r.down(libc::SIGKILL);
    r.up();
    r.until("dnd off", |r| r.read("ctl/telegraph") == "off\n");
}

/// Open files of the rig's daemon.
fn fds(r: &Rig) -> usize {
    let pid = r.daemon.as_ref().unwrap().id();
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .count()
}

#[test]
fn a_subscriber_that_left_is_forgotten() {
    let mut r = Rig::new("dnd = false");
    r.up();
    nap(500);
    let before = fds(&r);
    let subs: Vec<UnixStream> = (0..20)
        .map(|_| {
            let mut s = UnixStream::connect(r.root.join("run/logbook.sock")).unwrap();
            s.write_all(b"{\"cmd\":\"subscribe\",\"kind\":\"bar\"}\n")
                .unwrap();
            s
        })
        .collect();
    r.until("they are all in", |r| fds(r) >= before + 20);
    drop(subs);
    // Nothing changed meanwhile, so nothing was sent to find out by.
    r.until("they are all gone", |r| fds(r) <= before + 2);
}

#[test]
fn a_next_chunk_that_does_not_start_is_not_tried_without_pause() {
    let mut r = Rig::new("dnd = false\nchunk = 10");
    // Only the rig's folder is on PATH: a pw-record taken out of it must not
    // be found anywhere else.
    let bin = r.root.join("bin");
    for tool in ["head", "sleep", "tr", "stat", "cat", "nice"] {
        std::os::unix::fs::symlink(Path::new("/usr/bin").join(tool), bin.join(tool)).unwrap();
    }
    let mut c = r.command(&["daemon"]);
    c.env("PATH", &bin)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    r.start(c);
    let dir = r.meeting();
    std::fs::rename(bin.join("pw-record"), bin.join("kept")).unwrap();
    r.until("the next chunk fails", |r| r.snap()["problem"].is_string());
    // Processor time of the daemon and its children, in ticks of 10 ms.
    let pid = r.daemon.as_ref().unwrap().id();
    let ticks = || -> u64 {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let rest = s.rsplit_once(')').unwrap().1;
        rest.split_whitespace()
            .skip(11)
            .take(4)
            .map(|n| n.parse::<u64>().unwrap())
            .sum()
    };
    let t = ticks();
    nap(2000);
    assert!(ticks() - t < 20, "{} ticks in 2 s", ticks() - t);
    // The one before records on, and the next one starts once it can.
    assert_eq!(r.snap()["meeting"]["chunk"], 1);
    std::fs::rename(bin.join("kept"), bin.join("pw-record")).unwrap();
    r.until("the next chunk", |r| r.snap()["meeting"]["chunk"] == 2);
    r.until("nothing is wrong", |r| r.snap()["problem"].is_null());
    r.cmd("stop", "meeting");
    r.transcribed(&dir);
}

#[test]
fn a_capture_that_does_not_play_is_not_a_saved_one() {
    let mut r = Rig::new("dnd = false");
    r.up();
    r.ctl("bad-capture");
    r.cmd("start", "screen");
    nap(300);
    r.cmd("stop", "screen");
    r.until("it says so", |r| {
        r.read("ctl/notify.log").contains("Screen recording failed")
    });
    assert!(!r.read("ctl/notify.log").contains("Screen recording saved"));
    assert!(r.snap()["problem"]
        .as_str()
        .unwrap()
        .contains("does not play"));
    // The drawer said it, and closes.
    r.ask(json!({"cmd":"board_visible","visible":true}));
    assert!(r.snap()["problem"].is_string());
    r.ask(json!({"cmd":"board_visible","visible":false}));
    r.until("it is said", |r| r.snap()["problem"].is_null());
}

#[test]
fn what_is_wrong_with_a_meeting_outlives_a_dictation() {
    let mut r = Rig::new("dnd = false");
    script(&r.root.join("bin/fake-stt"), "#!/bin/sh\necho hello\n");
    let root = r.root.display().to_string();
    let file = r.root.join("cfg/config.toml");
    let cfg = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        format!("{cfg}[stt]\nbackend = \"cmd\"\ncommand = [\"{root}/bin/fake-stt\"]\n"),
    )
    .unwrap();
    r.ctl("mute");
    r.up();
    r.cmd("start", "meeting");
    let wrong = |r: &Rig| {
        r.snap()["problem"]
            .as_str()
            .is_some_and(|p| p.contains("records nothing"))
    };
    r.until("it says so", wrong);
    assert_eq!(r.ask(json!({"cmd":"dictate_start"}))["ok"], true);
    assert!(wrong(&r), "{:#}", r.snap());
    r.ask(json!({"cmd":"dictate_cancel"}));
    r.ask(json!({"cmd":"board_visible","visible":false}));
    assert!(wrong(&r), "it still records nothing");
}

#[test]
fn a_crash_that_ended_a_meeting_is_said() {
    let mut r = Rig::new("dnd = false");
    r.up();
    r.meeting();
    r.down(libc::SIGKILL);
    r.up();
    r.until("the notification", |r| {
        r.read("ctl/notify.log").contains("Meeting recording ended")
    });
    assert!(r.snap()["problem"]
        .as_str()
        .unwrap()
        .contains("stopped unexpectedly"));
}

#[test]
fn status_keeps_dictations_out_and_doctor_speaks_json() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let json = |r: &Rig, args: &[&str]| -> Value {
        let o = r.command(args).output().unwrap();
        serde_json::from_slice(&o.stdout).unwrap()
    };
    let s = json(&r, &["status", "--json"]);
    assert!(s["history"].is_object());
    assert!(s["history"].get("entries").is_none(), "{s}");
    assert_eq!(s["lamp"], "unknown", "nobody watches the mic");
    assert!(json(&r, &["dictate", "history", "--json"]).is_array());
    let d = json(&r, &["doctor", "--json"]);
    assert!(d["ok"].is_boolean());
    assert!(d["checks"][0]["level"].is_string(), "{d}");
}

#[test]
fn restart_waits_for_a_recording_and_then_swaps_the_daemon() {
    let mut r = Rig::new("dnd = false");
    // Not the desktop's units.
    script(&r.root.join("bin/systemctl"), "#!/bin/sh\nexit 1\n");
    r.up();
    r.cmd("start", "screen");
    let o = r.command(&["restart"]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("recording"));
    r.cmd("stop", "screen");
    r.until("it is saved", |r| {
        r.snap()["saving"].as_array().unwrap().is_empty()
    });
    // Reaped here, or the old one would stay as a zombie of this process.
    let mut old = r.daemon.take().unwrap();
    let o = r.command(&["restart"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(old.wait().unwrap().success());
    assert!(r.try_ask(json!({"cmd":"ping"})).is_some());
    // The new one is nobody's child here.
    let live = r.command(&["restart"]).output().unwrap();
    assert!(live.status.success());
    let me = r.root.join("run");
    for p in std::fs::read_dir("/proc").unwrap().flatten() {
        let env = std::fs::read(p.path().join("environ")).unwrap_or_default();
        let ours = String::from_utf8_lossy(&env)
            .split('\0')
            .any(|v| v == format!("LOGBOOK_RUNTIME_DIR={}", me.display()));
        if let (true, Ok(pid)) = (ours, p.file_name().to_string_lossy().parse::<i32>()) {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    r.until("it is gone", |r| r.try_ask(json!({"cmd":"ping"})).is_none());
}

#[test]
fn a_sync_note_keeps_its_symlink_and_a_file_that_is_no_text() {
    let r = Rig::new("dnd = false");
    let dir = old_meeting(&r, "2026-12-24_10-00-00");
    std::fs::write(dir.join("transcript.md"), "# m\n").unwrap();
    std::fs::write(
        dir.join("brief.json"),
        r#"{"meeting_id":"m","title":"T","generated_at":"2026-12-24T10:30:00Z",
            "source_sha256":"0","summary":["One."],
            "sync_note":{"path":"","bullets":["A bullet."]}}"#,
    )
    .unwrap();
    let append = |to: &Path| {
        r.command(&[
            "sync-append",
            dir.to_str().unwrap(),
            "--target",
            to.to_str().unwrap(),
        ])
        .output()
        .unwrap()
    };
    let real = r.root.join("real.md");
    let link = r.root.join("link.md");
    std::fs::write(&real, "# Log\n").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let o = append(&link);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(link.symlink_metadata().unwrap().is_symlink());
    let now = std::fs::read_to_string(&real).unwrap();
    assert!(
        now.starts_with("# Log\n") && now.contains("A bullet."),
        "{now}"
    );

    let latin = r.root.join("latin.md");
    std::fs::write(&latin, b"caf\xe9\n").unwrap();
    assert!(!append(&latin).status.success());
    assert_eq!(std::fs::read(&latin).unwrap(), b"caf\xe9\n");
}

#[test]
fn frame_grabs_png_and_hands_it_to_lineside() {
    let mut r = Rig::new("dnd = false");
    // Override ffmpeg to preserve MP4 bytes on loudnorm and write a PNG on -frames:v.
    script(
        &r.root.join("bin/ffmpeg"),
        r#"#!/bin/sh
echo "$@" >> "$CTL/ffmpeg.log"
is_frame=0
in=""
prev=""
for arg in "$@"; do
  if [ "$arg" = "-frames:v" ]; then is_frame=1; fi
  if [ "$prev" = "-i" ]; then in="$arg"; fi
  prev="$arg"
  out="$arg"
done
if [ "$is_frame" = 1 ]; then
  printf '\211PNG\r\n\032\nfake' > "$out"
else
  cp "$in" "$out"
fi
"#,
    );
    script(
        &r.root.join("bin/lineside"),
        r#"#!/bin/sh
png="$2"
mode="$(stat -c %a "$png")"
echo "mode=$mode path=$png args=$*" >> "$CTL/lineside.log"
echo '{"id":42,"source":"test"}'
"#,
    );
    r.up();
    assert_eq!(r.cmd("start", "screen")["ok"], true);
    nap(250);
    let m = r.ask(json!({"cmd":"mark","note":"slide change"}));
    assert_eq!(m["ok"], true, "{m}");
    let video = PathBuf::from(r.snap()["screen"]["path"].as_str().unwrap());
    assert_eq!(r.snap()["screen"]["marks"].as_array().unwrap().len(), 1);
    r.cmd("stop", "screen");
    r.until("screen capture saved", |r| {
        r.snap()["saving"].as_array().unwrap().is_empty()
    });

    // Sidecar marks file exists beside the capture.
    let stem = video.file_stem().unwrap().to_string_lossy().into_owned();
    let file_name = video.file_name().unwrap().to_string_lossy().into_owned();
    let sidecar = video.with_file_name(format!("{stem}.marks.json"));
    assert!(sidecar.exists(), "expected {}", sidecar.display());
    assert!(r
        .read(&format!("videos/{stem}.marks.json"))
        .contains("slide change"));

    // Invalid and out-of-range timestamps fail cleanly.
    let bad = r
        .command(&["frame", "latest", "--at", "bad"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let past = r
        .command(&["frame", "latest", "--at", "05:00"])
        .output()
        .unwrap();
    assert!(
        !past.status.success(),
        "{}",
        String::from_utf8_lossy(&past.stderr)
    );

    // Valid frame grab writes private PNG under runtime dir and deletes it.
    let ok = r
        .command(&["frame", "latest", "--at", "00:01", "--json"])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8_lossy(&ok.stdout).contains("\"id\":42"));

    let ls_log = r.read("ctl/lineside.log");
    assert!(ls_log.contains("mode=600"), "{ls_log}");
    assert!(
        ls_log.contains(&format!("path={}/run/frame-", r.root.display())),
        "{ls_log}"
    );
    assert!(!ls_log.contains("path=/tmp/frame-"), "{ls_log}");
    assert!(
        ls_log.contains(&format!(
            "--app logbook --what {stem} at 00:01 --from logbook:{file_name}@1 --json"
        )),
        "{ls_log}"
    );

    // Temp PNG is removed after lineside returns.
    let leftover: Vec<_> = std::fs::read_dir(r.root.join("run"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("frame-"))
        .collect();
    assert!(leftover.is_empty(), "{leftover:?}");
}

#[test]
fn native_pipewire_capture_is_default_without_pw_record() {
    let mut r = Rig::new("dnd = false");
    let _ = std::fs::remove_file(r.root.join("bin/pw-record"));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(r.root.join("daemon.log"))
        .unwrap();
    let mut c = r.command(&["daemon"]);
    c.env_remove("LOGBOOK_CAPTURE_CMD")
        .stdout(Stdio::null())
        .stderr(log);
    r.start(c);
    let reply = r.cmd("start", "meeting");
    assert_eq!(reply["ok"], false, "{reply}");
    let err = reply["error"].as_str().unwrap_or("");
    assert!(
        err.to_lowercase().contains("pipewire"),
        "expected PipeWire error, got: {err}"
    );
    assert!(
        !err.contains("pw-record"),
        "unexpected pw-record ref: {err}"
    );
    let meetings = r.root.join("meetings");
    let entries: Vec<_> = std::fs::read_dir(&meetings)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert!(
        entries.is_empty(),
        "failed start should leave no meeting folder: {entries:?}"
    );
}
