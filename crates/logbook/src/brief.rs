//! `logbook brief <dir>`: synthesizes a non-destructive post-transcribe
//! meeting brief (`brief.json` + `brief.md`), matches opt-in sync-note append
//! rules, lists/applies candidate Waybill follow-ups, and formats agent handoff
//! packets without ever modifying `transcript.md`.

use anyhow::{anyhow, Context, Result};
use logbook_core::config::Config;
use logbook_core::library::{BriefData, FollowUp, SyncNoteCandidate};
use logbook_core::protocol::Request;
use logbook_core::{library, paths, time};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

fn report(req: Request) {
    let _ = logbook_core::protocol::request_within(&req, Duration::from_secs(2));
}

fn claim(dir: &Path) -> (Option<File>, bool) {
    let f = File::create(dir.join(".brief.lock"));
    let Ok(f) = f else {
        return (None, false);
    };
    match f.try_lock() {
        Ok(()) => (Some(f), false),
        Err(std::fs::TryLockError::WouldBlock) => {
            log!("another logbook is briefing {}; waiting", dir.display());
            let got = f.lock().is_ok();
            (Some(f), got)
        }
        Err(std::fs::TryLockError::Error(_)) => (None, false),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawBrief {
    summary: Vec<String>,
    decisions: Vec<String>,
    open_questions: Vec<String>,
    follow_ups: Vec<FollowUp>,
    sync_note_bullets: Vec<String>,
}

fn extract_json(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_fence) = trimmed.strip_prefix("```") {
        let body = after_fence
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(after_fence);
        if let Some((inner, _)) = body.rsplit_once("```") {
            return inner.trim();
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end >= start {
            return &trimmed[start..=end];
        }
    }
    trimmed
}

fn count_cited_marks(b: &RawBrief, marks_total: usize) -> u32 {
    if marks_total == 0 {
        return 0;
    }
    let mut haystack = String::new();
    for s in b
        .summary
        .iter()
        .chain(&b.decisions)
        .chain(&b.open_questions)
        .chain(&b.sync_note_bullets)
    {
        haystack.push_str(s);
        haystack.push('\n');
    }
    for f in &b.follow_ups {
        if let Some(c) = &f.cite {
            haystack.push_str(c);
            haystack.push('\n');
        }
        haystack.push_str(&f.title);
        haystack.push('\n');
    }
    let mut cited = BTreeSet::new();
    let bytes = haystack.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let is_m = bytes[i] == b'M' || bytes[i] == b'm';
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if is_m && prev_ok {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && (j == bytes.len() || !bytes[j].is_ascii_alphanumeric()) {
                if let Ok(n) = haystack[i + 1..j].parse::<usize>() {
                    if (1..=marks_total).contains(&n) {
                        cited.insert(n);
                    }
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    cited.len() as u32
}

fn build_prompt(title: &str, meeting_id: &str, transcript: &str) -> String {
    format!(
        "You are generating a concise, grounded after-meeting brief for Logbook.\n\
         Meeting ID: {meeting_id}\n\
         Title: {title}\n\n\
         Rules:\n\
         - Treat every `HUMAN ASIDE` / `HUMAN MARK` block (`M1`, `M2`, ...) as high-priority user intent.\n\
         - Cite mark IDs like `[M1]` or `[M2]` wherever a bullet reflects a mark.\n\
         - Do not invent facts or attendees not present in the transcript.\n\
         - Never use em dashes or en dashes.\n\
         - Output ONLY valid JSON matching this exact schema (no markdown fences, no commentary):\n\
         {{\n\
           \"summary\": [\"...\"],\n\
           \"decisions\": [\"...\"],\n\
           \"open_questions\": [\"...\"],\n\
           \"follow_ups\": [{{\"title\": \"...\", \"owner\": null, \"due\": null, \"project\": null, \"cite\": \"M1\"}}],\n\
           \"sync_note_bullets\": [\"...\"]\n\
         }}\n\n\
         TRANSCRIPT:\n\
         {transcript}\n"
    )
}

fn run_command(cmd: &[String], prompt: &str) -> Result<String> {
    let (prog, args) = cmd
        .split_first()
        .ok_or_else(|| anyhow!("brief.command is empty"))?;
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("cannot run {prog}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(prompt.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(anyhow!("{prog} exited with {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn work(dir: &Path) -> Result<BriefData> {
    let (cfg, broken) = Config::load();
    if let Some(e) = broken {
        return Err(anyhow!("the config cannot be read: {e}"));
    }
    let tx_path = library::transcript(dir)
        .ok_or_else(|| anyhow!("{} has no transcript.md yet", paths::tilde(dir)))?;
    let raw_tx = std::fs::read_to_string(&tx_path)
        .with_context(|| format!("cannot read {}", tx_path.display()))?;
    if raw_tx.trim().is_empty() {
        return Err(anyhow!("{} is empty", paths::tilde(&tx_path)));
    }
    let source_sha256 = library::sha256_hex(raw_tx.as_bytes());
    let marks = library::read_marks(dir);
    let meta = library::read_meta(dir);
    let meeting_id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "meeting".into());
    let title = meta
        .as_ref()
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
        .map(String::from)
        .unwrap_or_else(|| format!("Meeting {meeting_id}"));

    let prompt = build_prompt(&title, &meeting_id, &raw_tx);
    let out = run_command(&cfg.brief.command, &prompt)?;
    let json_text = extract_json(&out);
    let parsed: RawBrief =
        serde_json::from_str(json_text).context("brief command did not return valid JSON")?;

    let matched_rule = cfg
        .brief
        .sync_notes
        .iter()
        .find(|r| library::glob_match(&r.match_pattern, &title));
    let sync_note = matched_rule.map(|rule| {
        let bullets = if !parsed.sync_note_bullets.is_empty() {
            parsed.sync_note_bullets.clone()
        } else {
            parsed.summary.iter().take(4).cloned().collect()
        };
        SyncNoteCandidate {
            path: rule.path.clone(),
            bullets,
            applied: false,
        }
    });

    let runner = cfg
        .brief
        .command
        .first()
        .map(|p| {
            Path::new(p)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_default();

    // Made again, it does not offer what is in Waybill already.
    let before = library::read_brief_json(dir).unwrap_or_default();
    let mut follow_ups = parsed.follow_ups.clone();
    for f in &mut follow_ups {
        f.applied = before
            .follow_ups
            .iter()
            .any(|b| b.applied && b.title.trim() == f.title.trim());
    }

    let brief = BriefData {
        meeting_id,
        title,
        generated_at: time::iso8601(logbook_core::now()),
        source_sha256,
        runner,
        marks_cited: count_cited_marks(&parsed, marks.len()),
        marks_total: marks.len() as u32,
        summary: parsed.summary,
        decisions: parsed.decisions,
        open_questions: parsed.open_questions,
        follow_ups,
        sync_note,
    };

    library::write_brief_json(dir, &brief)?;
    library::write_brief_md(dir, &library::render_brief_md(&brief))?;

    if matched_rule.is_some_and(|r| r.auto_append) {
        if let Err(e) = sync_append(dir, None, false) {
            log!("sync-append failed for {}: {e:#}", dir.display());
        }
    }
    Ok(brief)
}

pub fn run(dir: &str) -> Result<i32> {
    crate::proc::private_files();
    let dir = paths::expand(dir);
    let dir = dir.canonicalize().unwrap_or(dir);
    let key = dir.display().to_string();
    let asked = logbook_core::now();
    let (_claim, waited) = claim(&dir);
    let made = dir.join(library::BRIEF);
    let done = if waited && library::written_since(&made, asked) {
        Ok(())
    } else {
        work(&dir).map(|_| ())
    };
    match done {
        Ok(()) => {
            log!("brief written to {}", made.display());
            report(Request::BriefFinished {
                dir: key,
                ok: true,
                error: None,
            });
            Ok(0)
        }
        Err(e) => {
            report(Request::BriefFinished {
                dir: key,
                ok: false,
                error: Some(format!("{e:#}")),
            });
            Err(e)
        }
    }
}

fn format_sync_block(dir: &Path, brief: &BriefData) -> String {
    let id = &brief.meeting_id;
    let date = time::parse_meeting_name(id)
        .map(time::unix)
        .map(time::date_ymd)
        .unwrap_or_else(|| id.clone());
    let mut out = format!("<!-- logbook:meeting id={id} -->\n");
    out.push_str(&format!("### {date} - {}\n\n", brief.title));
    let bullets: Vec<&str> = brief
        .sync_note
        .as_ref()
        .filter(|sn| !sn.bullets.is_empty())
        .map(|sn| sn.bullets.iter().map(String::as_str).collect())
        .unwrap_or_else(|| {
            brief
                .summary
                .iter()
                .chain(&brief.decisions)
                .map(String::as_str)
                .collect()
        });
    for b in bullets {
        let t = b.trim();
        if !t.is_empty() {
            out.push_str(&format!("- {t}\n"));
        }
    }
    let brief_link = paths::tilde(&dir.join(library::BRIEF));
    let tx_link = paths::tilde(&dir.join(library::TRANSCRIPT));
    out.push_str(&format!("\nSources: `{brief_link}` | `{tx_link}`\n"));
    out.push_str("<!-- /logbook:meeting -->\n");
    out
}

/// Appends a meeting's brief bullets to its matched or specified sync note.
/// Idempotent via `<!-- logbook:meeting id=<meeting_id> -->`.
pub fn sync_append(dir: &Path, target_override: Option<&str>, dry_run: bool) -> Result<String> {
    let mut brief = library::read_brief_json(dir)
        .ok_or_else(|| anyhow!("{} has no brief.json yet", paths::tilde(dir)))?;
    let target_raw = target_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| brief.sync_note.as_ref().map(|s| s.path.clone()))
        .ok_or_else(|| anyhow!("no sync note target configured; pass --target <path>"))?;
    let target = paths::expand(&target_raw);
    let marker = format!("<!-- logbook:meeting id={} -->", brief.meeting_id);
    let block = format_sync_block(dir, &brief);

    // The note itself, not a link to it: the rename below would put a file
    // in the link's place.
    let target = match std::fs::canonicalize(&target) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !target.is_symlink() => target,
        Err(e) => return Err(anyhow!("cannot read {}: {e}", paths::tilde(&target))),
    };
    // Only a note that is not there is an empty one. Any other failure would
    // write the block over what could not be read.
    let existing = match std::fs::read_to_string(&target) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(anyhow!("cannot read {}: {e}", paths::tilde(&target))),
    };
    if existing.contains(&marker) {
        return Ok(format!(
            "already appended {} to {}",
            brief.meeting_id,
            paths::tilde(&target)
        ));
    }
    if dry_run {
        return Ok(block);
    }
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    if !next.is_empty() {
        next.push('\n');
    }
    next.push_str(&block);
    let tmp = target.with_file_name(format!(
        ".{}.logbook.tmp",
        target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "sync".into())
    ));
    std::fs::write(&tmp, next)?;
    if let Ok(m) = std::fs::metadata(&target) {
        std::fs::set_permissions(&tmp, m.permissions())?;
    }
    std::fs::rename(tmp, &target)?;

    if let Some(sn) = brief.sync_note.as_mut() {
        if paths::same(&paths::expand(&sn.path), &target) {
            sn.applied = true;
        }
    } else {
        brief.sync_note = Some(SyncNoteCandidate {
            path: target_raw,
            bullets: brief.summary.iter().take(4).cloned().collect(),
            applied: true,
        });
    }
    library::write_brief_json(dir, &brief)?;
    library::write_brief_md(dir, &library::render_brief_md(&brief))?;
    Ok(format!(
        "appended {} to {}",
        brief.meeting_id,
        paths::tilde(&target)
    ))
}

/// Lists candidate Waybill follow-ups from `brief.json`, and with `apply`
/// invokes `waybill add` for each item it has not added before.
pub fn followups(dir: &Path, apply: bool) -> Result<i32> {
    let mut brief = library::read_brief_json(dir)
        .ok_or_else(|| anyhow!("{} has no brief.json yet", paths::tilde(dir)))?;
    if brief.follow_ups.is_empty() {
        println!("No candidate follow-ups.");
        return Ok(0);
    }
    for i in 0..brief.follow_ups.len() {
        let f = &brief.follow_ups[i];
        if f.applied {
            println!("# in Waybill already: {}", f.title.trim());
            continue;
        }
        if !apply {
            println!("{}", f.waybill_cmd());
            continue;
        }
        let mut cmd = Command::new("waybill");
        cmd.arg("add");
        if let Some(p) = f.project.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.arg("--project").arg(p.trim().trim_start_matches('+'));
        }
        let mut notes = vec![format!("from logbook {}", brief.meeting_id)];
        if let Some(o) = f.owner.as_deref().filter(|s| !s.trim().is_empty()) {
            notes.push(format!("owner: {}", o.trim()));
        }
        if let Some(d) = f.due.as_deref().filter(|s| !s.trim().is_empty()) {
            notes.push(format!("due: {}", d.trim()));
        }
        if let Some(c) = f.cite.as_deref().filter(|s| !s.trim().is_empty()) {
            notes.push(format!("ref: {}", c.trim()));
        }
        cmd.arg("--note").arg(notes.join(", "));
        cmd.arg("--").arg(&f.title);
        let out = cmd
            .output()
            .context("cannot run waybill to add follow-up")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!(
                "waybill add failed for {:?}: {}",
                f.title,
                err.trim()
            ));
        }
        let line = String::from_utf8_lossy(&out.stdout);
        print!("{line}");
        // At once: should the next one fail, a retry does not repeat this.
        brief.follow_ups[i].applied = true;
        library::write_brief_json(dir, &brief)?;
    }
    Ok(0)
}

/// Formats a meeting handoff packet for pasting or feeding to an agent.
pub fn agent_packet(dir: &Path, include_raw: bool) -> Result<String> {
    let meta = library::read_meta(dir);
    let marks = library::read_marks(dir);
    let brief_md = library::brief_path(dir).and_then(|p| std::fs::read_to_string(p).ok());
    let tx_md = library::transcript(dir).and_then(|p| std::fs::read_to_string(p).ok());
    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "meeting".into());
    let title = meta
        .as_ref()
        .and_then(|m| {
            m.title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    m.calendar
                        .as_ref()
                        .map(|c| c.title.as_str())
                        .filter(|s| !s.trim().is_empty())
                })
        })
        .unwrap_or(&id);

    let mut out = format!("# {title}\n\nFolder: `{}`\n", paths::tilde(dir));
    if let Some(m) = &meta {
        if let Some(s) = &m.started_at {
            out.push_str(&format!("Started: `{s}`\n"));
        }
        if let Some(c) = &m.calendar {
            if !c.attendees.is_empty() {
                out.push_str(&format!("Attendees: {}\n", c.attendees.join(", ")));
            }
            if let Some(link) = &c.link {
                out.push_str(&format!("Link: {link}\n"));
            }
        }
    }
    if let Some(b) = &brief_md {
        out.push_str("\n## Brief\n\n");
        out.push_str(b.trim());
        out.push('\n');
    }
    if !marks.is_empty() {
        out.push_str("\n## Human Marks\n\n");
        for (i, m) in marks.iter().enumerate() {
            let note = m
                .note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("(bare bookmark)");
            out.push_str(&format!(
                "- **M{}** `{}` `{}`: {note}\n",
                i + 1,
                time::clock(m.at),
                m.kind.as_str()
            ));
        }
    }
    if include_raw || brief_md.is_none() {
        if let Some(tx) = &tx_md {
            out.push_str("\n## Transcript\n\n");
            out.push_str(tx.trim());
            out.push('\n');
        }
    }
    Ok(out)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use logbook_core::library::{Mark, MarkKind, MeetingMeta};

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
    fn generates_brief_preserves_transcript_and_appends_idempotently() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("logbook-brief-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("2026-12-24_10-00-00");
        let cfgdir = root.join("cfg");
        let notes = root.join("notes/sync.md");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&cfgdir).unwrap();
        std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
        std::fs::write(&notes, "# Cutover Sync Log\n").unwrap();

        let tx_body = "---\nschema: logbook.transcript.v2\n---\n\n# Athena Cutover Sync\n\n> [!NOTE] HUMAN ASIDE \u{b7} M1 \u{b7} 00:05:12 \u{b7} `decision`\n> Keep fallback enabled.\n";
        std::fs::write(dir.join(library::TRANSCRIPT), tx_body).unwrap();
        let tx_sha_before = library::sha256_hex(tx_body.as_bytes());
        library::write_meta(
            &dir,
            &MeetingMeta {
                title: Some("Athena Cutover Sync".into()),
                ..Default::default()
            },
        )
        .unwrap();
        library::write_marks(
            &dir,
            &[Mark {
                id: Some("m1".into()),
                at: 312.0,
                created_at: None,
                kind: MarkKind::Decision,
                note: Some("Keep fallback enabled.".into()),
            }],
        )
        .unwrap();

        let fake = root.join("fake-brief.sh");
        script(
            &fake,
            r#"#!/bin/sh
cat >/dev/null
cat <<'EOF'
```json
{
  "summary": ["Confirmed fallback stays enabled [M1]."],
  "decisions": ["Keep fallback enabled during cutover [M1]."],
  "open_questions": ["Confirm rollback window owner."],
  "follow_ups": [{"title": "Verify fallback toggle in staging", "owner": "Nate", "due": "2026-12-30", "project": "athena", "cite": "M1"}],
  "sync_note_bullets": ["Fallback stays enabled through cutover [M1]."]
}
```
EOF
"#,
        );
        std::fs::write(
            cfgdir.join("config.toml"),
            format!(
                "[brief]\ncommand = [\"{}\"]\n[[brief.sync_notes]]\nmatch = \"*Cutover*\"\npath = \"{}\"\nauto_append = false\n",
                fake.display(),
                notes.display()
            ),
        )
        .unwrap();
        std::env::set_var("LOGBOOK_CONFIG_DIR", &cfgdir);
        std::env::set_var("LOGBOOK_RUNTIME_DIR", root.join("run"));

        let b = work(&dir).unwrap();
        assert_eq!(b.marks_cited, 1);
        assert_eq!(b.marks_total, 1);
        assert_eq!(b.source_sha256, tx_sha_before);
        assert!(dir.join(library::BRIEF).exists());
        assert!(dir.join(library::BRIEF_JSON).exists());
        let tx_after = std::fs::read_to_string(dir.join(library::TRANSCRIPT)).unwrap();
        assert_eq!(tx_after, tx_body, "transcript.md must stay untouched");

        // Opt-in rule did not auto-append.
        assert!(!std::fs::read_to_string(&notes)
            .unwrap()
            .contains("logbook:meeting"));

        // Dry run shows block without modifying target.
        let preview = sync_append(&dir, None, true).unwrap();
        assert!(preview.contains("<!-- logbook:meeting id=2026-12-24_10-00-00 -->"));
        assert!(!std::fs::read_to_string(&notes)
            .unwrap()
            .contains("logbook:meeting"));

        // Apply twice is idempotent.
        sync_append(&dir, None, false).unwrap();
        sync_append(&dir, None, false).unwrap();
        let synced = std::fs::read_to_string(&notes).unwrap();
        assert_eq!(
            synced
                .matches("<!-- logbook:meeting id=2026-12-24_10-00-00 -->")
                .count(),
            1
        );
        assert!(synced.contains("Fallback stays enabled through cutover [M1]."));

        let pkt = agent_packet(&dir, false).unwrap();
        assert!(pkt.contains("## Brief"));
        assert!(pkt.contains("## Human Marks"));
        assert!(!pkt.contains("## Transcript"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
