//! Native dictation history (JSONL) and transcript output cleanup.

use crate::model::{Dictated, History};
use crate::time;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

/// One dictation entry stored in `~/.local/share/logbook/dictation-history.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DictationEntry {
    pub id: String,
    pub started_at: String,
    pub duration_secs: f64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Builds a sortable dictation entry id from local start time and sequence.
pub fn make_id(started: f64, seq: u64) -> String {
    let l = time::local(started);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{seq:04}",
        l.year, l.month, l.day, l.hour, l.min, l.sec
    )
}

/// Appends one entry as a JSON line, creating parent directories and restricting
/// history files to owner read/write on Unix. Refuses symlinks and prepends a
/// newline if a prior torn write left the file without one.
pub fn append_entry(path: &Path, entry: &DictationEntry) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};

    let _g = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let needs_newline = match f.metadata().ok().map(|m| m.len()) {
        Some(len) if len > 0 => {
            if f.seek(SeekFrom::End(-1)).is_ok() {
                let mut last = [0u8; 1];
                f.read_exact(&mut last).is_ok() && last[0] != b'\n'
            } else {
                false
            }
        }
        _ => false,
    };
    let mut line = String::new();
    if needs_newline {
        line.push('\n');
    }
    line.push_str(&serde_json::to_string(entry)?);
    line.push('\n');
    let _ = f.seek(SeekFrom::End(0));
    f.write_all(line.as_bytes())?;
    Ok(())
}

/// Every line of the history that says something, oldest first, one at a
/// time: the file grows for as long as it is kept.
fn lines(path: &Path) -> impl Iterator<Item = String> {
    use std::io::BufRead;
    std::fs::File::open(path)
        .ok()
        .into_iter()
        .flat_map(|f| {
            std::io::BufReader::new(f)
                .split(b'\n')
                .map_while(|l| l.ok())
        })
        // A line that is no text is one broken line, not the end of the file.
        .map(|l| String::from_utf8_lossy(&l).into_owned())
        .filter(|l| !l.trim().is_empty())
}

/// Loads native dictation history as `model::History`, newest first, capped at
/// `limit.max(1)`. A missing file yields an empty known native history. Only
/// the newest are held or parsed.
pub fn load_history(
    path: &Path,
    enabled: bool,
    paused: bool,
    limit: usize,
    retention_days: u32,
) -> History {
    let take = limit.max(1);
    let mut newest = std::collections::VecDeque::new();
    let mut count = 0u32;
    for l in lines(path).filter(|l| serde_json::from_str::<serde::de::IgnoredAny>(l).is_ok()) {
        count = count.saturating_add(1);
        if newest.len() == take {
            newest.pop_front();
        }
        newest.push_back(l);
    }
    let entries = newest
        .iter()
        .rev()
        .filter_map(|l| serde_json::from_str::<DictationEntry>(l).ok())
        .map(|e| Dictated {
            id: e.id,
            started: time::rfc3339(&e.started_at).unwrap_or(0.0),
            length: e.duration_secs,
            text: e.text,
            corrected: false,
            app: e.app.filter(|a| !a.trim().is_empty()),
            outcome: e.outcome,
            error: e.error,
        })
        .collect();
    History {
        known: true,
        native: true,
        enabled,
        paused,
        retention_days,
        count,
        entries,
    }
}

/// Finds an entry by exact id, the newest when there are several.
pub fn find_entry(path: &Path, id: &str) -> Option<DictationEntry> {
    lines(path)
        .filter(|l| l.contains(id))
        .filter_map(|l| serde_json::from_str::<DictationEntry>(&l).ok())
        .filter(|e| e.id == id)
        .last()
}

/// Held while the history file is written, so no dictation is added to a file
/// that is being replaced.
static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Drops the dictations from before `cutoff` (Unix seconds). They are in the
/// order they were made, so a file whose first is newer is left alone, and
/// one whose time cannot be read is kept.
pub fn prune(path: &Path, cutoff: f64) -> std::io::Result<()> {
    use std::io::BufRead;
    let old = |l: &[u8]| {
        serde_json::from_slice::<DictationEntry>(l)
            .ok()
            .and_then(|e| time::rfc3339(&e.started_at))
            .is_some_and(|t| t < cutoff)
    };
    let _g = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    if !lines(path).next().is_some_and(|l| old(l.as_bytes())) {
        return Ok(());
    }
    let tmp = path.with_extension("jsonl.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut out = std::io::BufWriter::new(opts.open(&tmp)?);
    // Read as it is, and an error stops this before the file is replaced.
    for l in std::io::BufReader::new(std::fs::File::open(path)?).split(b'\n') {
        let l = l?;
        if !l.is_empty() && !old(&l) {
            out.write_all(&l)?;
            out.write_all(b"\n")?;
        }
    }
    out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    std::fs::rename(tmp, path)
}

const NOISE_TOKENS: &[&str] = &[
    "[blank_audio]",
    "[silence]",
    "[ silence ]",
    "(blank audio)",
    "(silence)",
    "[music]",
    "[applause]",
    "[laughter]",
    "(music)",
    "(applause)",
    "(laughter)",
    "(no speech)",
];

fn is_preamble_line(line: &str) -> bool {
    line.starts_with("read_audio_data:")
        || line.starts_with("Loading audio file:")
        || line.starts_with("Audio format:")
        || (line.starts_with("Processing ") && line.contains(" samples (") && line.ends_with("..."))
}

fn is_noise_only_paren_line(line: &str) -> bool {
    let trimmed = line.trim();
    let wrapped_paren = trimmed.starts_with('(')
        && trimmed.ends_with(')')
        && trimmed.len() >= 2
        && !trimmed[1..trimmed.len() - 1].contains(')');
    let wrapped_bracket = trimmed.starts_with('[')
        && trimmed.ends_with(']')
        && trimmed.len() >= 2
        && !trimmed[1..trimmed.len() - 1].contains(']');
    wrapped_paren || wrapped_bracket
}

fn strip_token_ci(input: &str, token: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let tlen = token.len();
    if lower.len() < tlen {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while cursor <= input.len() {
        if let Some(rel) = lower[cursor..].find(token) {
            let start = cursor + rel;
            let end = start + tlen;
            if input.is_char_boundary(start) && input.is_char_boundary(end) {
                out.push_str(&input[cursor..start]);
                cursor = end;
                continue;
            }
        }
        out.push_str(&input[cursor..]);
        break;
    }
    out
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What was dictated, as the one line it is typed as.
pub fn one_line(text: &str) -> String {
    collapse_spaces(text)
}

/// Cleans stdout from `whisper-cli` (and compatible CLI engines) by dropping
/// diagnostic preamble lines and conservative silence/noise markers. A line it
/// printed stays a line: a transcript makes each a paragraph.
pub fn clean_whisper_output(raw: &str) -> String {
    let mut kept = vec![];
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || is_preamble_line(trimmed) || is_noise_only_paren_line(trimmed) {
            continue;
        }
        let mut line = trimmed.to_string();
        for tok in NOISE_TOKENS {
            line = strip_token_ci(&line, tok);
        }
        let line = collapse_spaces(&line);
        if line.is_empty() || is_noise_only_paren_line(&line) {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_whisper_preamble_and_noise_markers() {
        let raw = "\
read_audio_data: loaded 32000 samples
Loading audio file: \"/tmp/test.wav\"
Audio format: 16000 Hz, 1 channel(s), Int
Processing 32000 samples (2.00s)...
[BLANK_AUDIO]
(eerie music)
Hello,   [silence]  world. [MUSIC]
(blank audio)
  How are you? (applause)
(laughter)
(inaudible)
";
        assert_eq!(clean_whisper_output(raw), "Hello, world.\nHow are you?");
        assert_eq!(
            one_line(&clean_whisper_output(raw)),
            "Hello, world. How are you?"
        );
        assert_eq!(clean_whisper_output("[BLANK_AUDIO]\n(silence)\n"), "");
        assert_eq!(
            clean_whisper_output("read_audio_data: 0\n(background music)\n"),
            ""
        );
        assert_eq!(clean_whisper_output("(buzzing)\n"), "");
        assert_eq!(clean_whisper_output("[clicking]\n"), "");
        // Normal parenthesized speech is preserved.
        assert_eq!(
            clean_whisper_output("We met (virtually) yesterday."),
            "We met (virtually) yesterday."
        );
    }

    #[test]
    fn pruning_drops_the_old_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("logbook-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("h.jsonl");
        let line = |id: &str, at: &str| {
            format!(
                r#"{{"id":"{id}","started_at":"{at}","duration_secs":1.0,"text":"t","outcome":"delivered"}}"#
            )
        };
        let mut body = line("a", "2026-11-01T10:00:00Z").into_bytes();
        body.extend(b"\n\xff broken\n");
        body.extend(line("b", "2026-11-20T10:00:00Z").into_bytes());
        body.push(b'\n');
        std::fs::write(&file, &body).unwrap();
        let day = |d: &str| time::rfc3339(&format!("2026-{d}T00:00:00Z")).unwrap();

        prune(&file, day("10-01")).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), body);
        prune(&file, day("11-10")).unwrap();
        let left = std::fs::read(&file).unwrap();
        assert!(left.starts_with(b"\xff broken\n"));
        let h = load_history(&file, true, false, 9, 30);
        assert_eq!((h.count, h.entries[0].id.as_str()), (1, "b"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jsonl_history_roundtrips_newest_first() {
        let root = std::env::temp_dir().join(format!("logbook-dict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = root.join("nested").join("dictation-history.jsonl");

        // Missing file returns known empty native history.
        let empty = load_history(&file, true, false, 10, 0);
        assert!(empty.known && empty.native && empty.enabled && !empty.paused);
        assert_eq!(empty.count, 0);
        assert!(empty.entries.is_empty());

        let e1 = DictationEntry {
            id: make_id(1_795_446_902.0, 1),
            started_at: "2026-11-23T15:15:02Z".into(),
            duration_secs: 2.5,
            text: "first line".into(),
            app: Some("kitty".into()),
            outcome: "delivered".into(),
            error: None,
        };
        let e2 = DictationEntry {
            id: make_id(1_795_446_910.0, 2),
            started_at: "2026-11-23T15:15:10Z".into(),
            duration_secs: 1.2,
            text: "second line".into(),
            app: Some("firefox".into()),
            outcome: "delivered".into(),
            error: None,
        };
        append_entry(&file, &e1).unwrap();
        // Malformed line in between should be skipped.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(f, "{{not json").unwrap();
        drop(f);
        append_entry(&file, &e2).unwrap();

        let h = load_history(&file, true, false, 1, 0);
        assert!(h.known && h.native);
        assert_eq!(h.count, 2);
        assert_eq!(h.entries.len(), 1);
        assert_eq!(h.entries[0].id, e2.id);
        assert_eq!(h.entries[0].text, "second line");
        assert_eq!(h.entries[0].app.as_deref(), Some("firefox"));
        assert!((h.entries[0].length - 1.2).abs() < 1e-9);
        assert_eq!(find_entry(&file, &e1.id), Some(e1));
        assert_eq!(find_entry(&file, "missing"), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
