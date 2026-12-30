//! `logbook transcribe <dir>`: turns a meeting folder into `transcript.md`
//! (schema `logbook.transcript.v2`) plus cached `segments.json` so edited
//! marks or titles can re-render without re-running ASR. Switchyard runs it
//! as a heavy task, or the daemon runs it under `lowprio`; either way it
//! reports its progress to the daemon, and it works the same from a terminal
//! with no daemon at all.

use anyhow::{anyhow, Context, Result};
use logbook_core::config::Config;
use logbook_core::library::{CachedSegment, CachedTranscript, MeetingMeta};
use logbook_core::plan::{self, Part, RenderDoc};
use logbook_core::protocol::Request;
use logbook_core::{library, media, paths, time};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

fn report(req: Request) {
    let _ = logbook_core::protocol::request_within(&req, Duration::from_secs(2));
}

/// True when `cmd` is the legacy default `["voxtype", "transcribe"]`, which
/// routes through `stt::resolve_backend` when another backend is configured.
pub(crate) fn uses_legacy_default_command(cmd: &[String]) -> bool {
    cmd.len() == 2 && cmd[0] == "voxtype" && cmd[1] == "transcribe"
}

/// Runs the transcriber on one file and returns what it printed.
fn transcribe_file(cmd: &[String], file: &Path) -> Result<String> {
    let (prog, args) = cmd
        .split_first()
        .ok_or_else(|| anyhow!("transcribe.command is empty"))?;
    let out = Command::new(prog)
        .args(args)
        .arg(file)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("cannot run {prog}"))?;
    if !out.status.success() {
        return Err(anyhow!(
            "{prog} exited with {} on {}",
            out.status,
            file.display()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The piece cut out for the transcriber. It sits in the meeting's folder,
/// never `/tmp`, so it is as private as the meeting and goes with it, and
/// one a killed worker left is replaced by the next.
const CUT: &str = ".cut.wav";

/// Takes the meeting for this worker alone. Waits for one that has it (a
/// run from a terminal beside the queue's) to finish; `true` means it had
/// to. A folder that cannot be locked (some network drives) is not.
fn claim(dir: &Path) -> (Option<File>, bool) {
    #[cfg(unix)]
    let f = File::open(dir);
    #[cfg(not(unix))]
    let f = File::create(dir.join(".transcribe.lock"));
    let Ok(f) = f else {
        return (None, false);
    };
    match f.try_lock() {
        Ok(()) => (Some(f), false),
        Err(std::fs::TryLockError::WouldBlock) => {
            log!("another logbook is transcribing {}; waiting", dir.display());
            let got = f.lock().is_ok();
            (Some(f), got)
        }
        Err(std::fs::TryLockError::Error(_)) => (None, false),
    }
}

pub fn run(dir: &str) -> Result<i32> {
    crate::proc::private_files();
    let dir = paths::expand(dir);
    let dir = dir.canonicalize().unwrap_or(dir);
    let key = dir.display().to_string();
    let asked = logbook_core::now();
    let (_claim, waited) = claim(&dir);
    // The worker this one waited for may have done the work.
    let made = dir.join(library::TRANSCRIPT);
    let done = if waited && library::transcribed_since(&dir, asked) {
        Ok(made)
    } else {
        work(&dir, &key)
    };
    match done {
        Ok(path) => {
            log!("transcript written to {}", path.display());
            report(Request::Finished {
                dir: key,
                ok: true,
                error: None,
            });
            Ok(0)
        }
        Err(e) => {
            report(Request::Finished {
                dir: key,
                ok: false,
                error: Some(format!("{e:#}")),
            });
            Err(e)
        }
    }
}

fn build_render_doc<'a>(
    dir: &Path,
    meta: Option<&'a MeetingMeta>,
    transcriber: Option<String>,
    chunks_count: u32,
    duration_secs: f64,
    marks_count: usize,
) -> RenderDoc<'a> {
    let meeting_id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "meeting".into());
    let started = time::parse_meeting_name(&meeting_id).map(time::unix);
    let started_at = meta
        .and_then(|m| m.started_at.clone())
        .or_else(|| started.map(time::iso8601));
    let ended_at = meta.and_then(|m| m.ended_at.clone());
    let source = meta.and_then(|m| m.source.clone());
    let label = meta
        .and_then(|m| {
            m.title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    m.calendar
                        .as_ref()
                        .map(|c| c.title.as_str().trim())
                        .filter(|s| !s.is_empty())
                })
        })
        .map(String::from);
    let title = match (label, started) {
        (Some(t), _) => t,
        (None, Some(t)) => format!("Meeting \u{b7} {}", time::long(t)),
        (None, None) => format!("Meeting \u{b7} {meeting_id}"),
    };
    let mut meta_parts = vec![
        time::length(duration_secs),
        format!(
            "{chunks_count} chunk{}",
            if chunks_count == 1 { "" } else { "s" }
        ),
    ];
    if marks_count > 0 {
        meta_parts.push(format!(
            "{marks_count} mark{}",
            if marks_count == 1 { "" } else { "s" }
        ));
    }
    if let Some(tx) = &transcriber {
        meta_parts.push(tx.clone());
    }
    RenderDoc {
        meeting_id,
        title,
        meta_line: meta_parts.join(" \u{b7} "),
        started_at,
        ended_at,
        duration_secs,
        source,
        transcriber,
        chunks: chunks_count,
        meta,
        has_brief: library::brief_path(dir).is_some(),
    }
}

fn write_transcript_atomic(dir: &Path, md: &str) -> Result<PathBuf> {
    let out = dir.join(library::TRANSCRIPT);
    let part = dir.join(".transcript.md.part");
    std::fs::write(&part, md)?;
    std::fs::rename(&part, &out)?;
    Ok(out)
}

/// Re-renders `transcript.md` from cached `segments.json` plus current
/// `marks.json` and `meta.json` without re-running ASR. Returns `Ok(false)`
/// when `segments.json` is absent.
pub fn rerender(dir: &Path) -> Result<bool> {
    let Some(cached) = library::read_segments(dir) else {
        return Ok(false);
    };
    let marks = library::read_marks(dir);
    let meta = library::read_meta(dir);
    let transcriber = (!cached.transcriber.is_empty()).then(|| cached.transcriber.clone());
    let doc = build_render_doc(
        dir,
        meta.as_ref(),
        transcriber,
        cached.chunks,
        cached.duration_secs,
        marks.len(),
    );
    let md = plan::render_from_cached(&doc, &cached, &marks);
    write_transcript_atomic(dir, &md)?;
    Ok(true)
}

fn work(dir: &Path, key: &str) -> Result<PathBuf> {
    // With the defaults it would be another transcriber's transcript.
    let (cfg, broken) = Config::load();
    if let Some(e) = broken {
        return Err(anyhow!("the config cannot be read: {e}"));
    }
    let stt = crate::stt::resolve_backend(&cfg);
    let use_stt = uses_legacy_default_command(&cfg.transcribe.command)
        && !matches!(stt, crate::stt::ResolvedStt::Voxtype);
    let transcribe_seg = |wav: &Path| -> Result<String> {
        if use_stt {
            crate::stt::transcribe_wav(&cfg, wav)
        } else {
            transcribe_file(&cfg.transcribe.command, wav)
        }
    };
    // Chunks whose recorder never closed them (killed, power lost).
    let mut unsized_chunks = vec![];
    let chunks: Vec<(PathBuf, f64)> = library::chunks(dir)
        .into_iter()
        .filter_map(|p| {
            let w = media::read_wav(&p)?;
            if !w.sized {
                unsized_chunks.push(p.clone());
            }
            Some((p, w.secs()))
        })
        .collect();
    if chunks.is_empty() {
        return Err(anyhow!("no chunk-*.wav files in {}", dir.display()));
    }
    let marks = library::read_marks(dir);
    let (segments, trailing) = plan::plan(&chunks, &marks);
    let total = segments.len() as u32;
    let total_secs: f64 = segments.iter().map(|s| s.secs()).sum();
    let mut done_secs = 0.0;
    let tmp = dir.join(CUT);
    let _ = std::fs::remove_file(&tmp);
    let mut parts = vec![];
    let mut cached_segments = vec![];
    for (i, seg) in segments.iter().enumerate() {
        report(Request::Progress {
            dir: key.to_string(),
            done: i as u32,
            total,
            done_secs,
            total_secs,
        });
        let name = seg
            .chunk
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // The log's reader may be gone; the transcript still gets made.
        let _ = writeln!(
            std::io::stdout(),
            "===== {}/{total}: {name} {}-{} =====",
            i + 1,
            time::clock(seg.from),
            time::clock(seg.to)
        );
        let text = if seg.secs() < 0.5 {
            String::new()
        } else if seg.whole && !unsized_chunks.contains(&seg.chunk) {
            transcribe_seg(&seg.chunk)?
        } else {
            media::slice_wav(&seg.chunk, seg.from, seg.to, &tmp)?;
            let r = transcribe_seg(&tmp);
            let _ = std::fs::remove_file(&tmp);
            r?
        };
        done_secs += seg.secs();
        cached_segments.push(CachedSegment {
            at: seg.at,
            end: seg.at + seg.secs(),
            text: text.clone(),
        });
        parts.push(Part {
            at: seg.at,
            marks: seg.marks.clone(),
            text,
        });
    }
    if !trailing.is_empty() {
        parts.push(Part {
            at: total_secs,
            marks: trailing,
            text: String::new(),
        });
    }
    report(Request::Progress {
        dir: key.to_string(),
        done: total,
        total,
        done_secs: total_secs,
        total_secs,
    });

    let transcriber = if use_stt {
        Some(stt.label())
    } else {
        cfg.transcribe.command.first().map(|p| {
            Path::new(p)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
    };
    let cached = CachedTranscript {
        transcriber: transcriber.clone().unwrap_or_default(),
        chunks: chunks.len() as u32,
        duration_secs: total_secs,
        segments: cached_segments,
    };
    library::write_segments(dir, &cached)?;

    let meta = library::read_meta(dir);
    let doc = build_render_doc(
        dir,
        meta.as_ref(),
        transcriber,
        chunks.len() as u32,
        total_secs,
        marks.len(),
    );
    let md = plan::render_v2(&doc, &parts);
    let out = write_transcript_atomic(dir, &md)?;

    if let Some((prog, args)) = cfg.transcribe.post_command.split_first() {
        let status = Command::new(prog)
            .args(args)
            .arg(dir)
            .stdin(Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => log!("post_command {prog} exited with {s}"),
            Err(e) => log!("post_command {prog} failed: {e}"),
        }
    }
    Ok(out)
}

/// The fake transcriber is a POSIX shell script using GNU `stat`.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use logbook_core::library::{Mark, MarkKind};

    /// Put in place by a child: a file this process writes may still be open
    /// for writing in a child another test forks, and then cannot be run.
    fn script(to: &Path, body: &str) {
        let src = to.with_extension("src");
        std::fs::write(&src, body).unwrap();
        let s = Command::new("install")
            .arg("-m755")
            .args([src.as_path(), to])
            .status();
        assert!(s.unwrap().success());
    }

    #[test]
    fn two_workers_on_one_meeting_take_turns() {
        let dir = std::env::temp_dir().join(format!("logbook-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (first, waited) = claim(&dir);
        assert!(first.is_some() && !waited);
        let (tx, rx) = std::sync::mpsc::channel();
        let d = dir.clone();
        std::thread::spawn(move || {
            let (f, waited) = claim(&d);
            let _ = tx.send((f.is_some(), waited));
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(first);
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got, (true, true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcribes_v2_caches_segments_and_rerenders() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("logbook-tx-{}", std::process::id()));
        let dir = root.join("2026-11-11_10-02-00");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = |secs: u32| {
            let mut f = media::wav_header(16000, 1, 16, secs * 32000);
            f.extend(std::iter::repeat_n(0u8, (secs * 32000) as usize));
            f
        };
        std::fs::write(dir.join("chunk-001-100200.wav"), wav(20)).unwrap();
        std::fs::write(dir.join("chunk-002-100220.wav"), wav(10)).unwrap();
        library::write_marks(
            &dir,
            &[Mark {
                id: Some("m1".into()),
                at: 25.0,
                created_at: None,
                kind: MarkKind::Decision,
                note: Some("check KMS".into()),
            }],
        )
        .unwrap();
        library::write_meta(
            &dir,
            &MeetingMeta {
                title: Some("Signet Review".into()),
                source: Some("Shure MV7".into()),
                ..Default::default()
            },
        )
        .unwrap();
        // A transcriber that says how long each piece is and emits voxtype preamble.
        let fake = root.join("fake.sh");
        script(&fake, "#!/bin/sh\nsz=$(stat -c %s \"$1\")\necho \"Loading audio file: \\\"$1\\\"\"\necho \"Audio format: 16000 Hz, 1 channel(s), Int\"\necho \"Processing 100 samples (0.01s)...\"\necho \"[BLANK_AUDIO]\"\necho \"piece of $(( (sz - 44) / 32000 )) seconds\"\n");
        let cfgdir = root.join("cfg");
        std::fs::create_dir_all(&cfgdir).unwrap();
        std::fs::write(
            cfgdir.join("config.toml"),
            format!("[transcribe]\ncommand = [\"{}\"]\n", fake.display()),
        )
        .unwrap();
        std::env::set_var("LOGBOOK_CONFIG_DIR", &cfgdir);
        std::env::set_var("LOGBOOK_RUNTIME_DIR", root.join("run"));
        // A worker that was killed left its cut behind.
        std::fs::write(dir.join(CUT), "old").unwrap();
        let out = work(&dir, "x").unwrap();
        assert!(!dir.join(CUT).exists());
        assert!(dir.join(library::SEGMENTS).exists());
        let md = std::fs::read_to_string(&out).unwrap();
        assert!(md.contains("schema: logbook.transcript.v2\n"), "{md}");
        assert!(md.contains("title: \"Signet Review\"\n"), "{md}");
        assert!(md.contains("# Signet Review\n"), "{md}");
        assert!(
            md.contains("0:30 \u{b7} 2 chunks \u{b7} 1 mark \u{b7} fake.sh"),
            "{md}"
        );
        assert!(md.contains("## Mark Index\n"), "{md}");
        assert!(
            md.contains("| [M1](#mark-1) | `00:00:25` | `decision` | check KMS |"),
            "{md}"
        );
        assert!(
            md.contains(
                "> [!NOTE] HUMAN ASIDE \u{b7} M1 \u{b7} 00:00:25 \u{b7} `decision`\n> check KMS"
            ),
            "{md}"
        );
        assert!(md.contains("piece of 20 seconds"), "{md}");
        assert!(md.contains("piece of 5 seconds"), "{md}");
        assert!(!md.contains("BLANK"));
        assert!(!md.contains("Loading audio file:"));

        // Editing marks and meta re-renders from segments.json without re-running ASR.
        library::write_marks(
            &dir,
            &[Mark {
                id: Some("m1".into()),
                at: 25.0,
                created_at: None,
                kind: MarkKind::Action,
                note: Some("Updated KMS note".into()),
            }],
        )
        .unwrap();
        assert!(rerender(&dir).unwrap());
        let re = std::fs::read_to_string(&out).unwrap();
        assert!(re.contains("Updated KMS note"), "{re}");
        assert!(re.contains("`action`"), "{re}");
        assert!(re.contains("piece of 20 seconds"), "{re}");

        // A chunk whose recorder never wrote its sizes: the transcriber
        // gets a copy that has them, not a file it takes for silence.
        script(&fake, "#!/bin/sh\nset -- $(od -An -tu4 -j40 -N4 \"$1\")\necho \"header says $(( $1 / 32000 )) seconds\"\n");
        let _ = std::fs::remove_file(dir.join(library::MARKS));
        let mut open = wav(7);
        open[40..44].copy_from_slice(&[0; 4]);
        std::fs::write(dir.join("chunk-003-100230.wav"), open).unwrap();
        let md = std::fs::read_to_string(work(&dir, "x").unwrap()).unwrap();
        assert!(md.contains("header says 7 seconds"), "{md}");
        assert!(md.contains("header says 20 seconds"), "{md}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recognizes_legacy_default_command() {
        assert!(uses_legacy_default_command(&[
            "voxtype".into(),
            "transcribe".into()
        ]));
        assert!(!uses_legacy_default_command(&[
            "whisper-cli".into(),
            "-f".into()
        ]));
        assert!(!uses_legacy_default_command(&["voxtype".into()]));
    }
}
