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

fn read_entries(path: &Path) -> Vec<DictationEntry> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return vec![];
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<DictationEntry>(l).ok())
        .collect()
}

/// Loads native dictation history as `model::History`, newest first, capped at
/// `limit.max(1)`. A missing file yields an empty known native history.
pub fn load_history(path: &Path, enabled: bool, paused: bool, limit: usize) -> History {
    let all = read_entries(path);
    let count = u32::try_from(all.len()).unwrap_or(u32::MAX);
    let take = limit.max(1);
    let entries = all
        .into_iter()
        .rev()
        .take(take)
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
        retention_days: 0,
        count,
        entries,
    }
}

/// Finds an entry by exact id, searching newest first.
pub fn find_entry(path: &Path, id: &str) -> Option<DictationEntry> {
    read_entries(path).into_iter().rev().find(|e| e.id == id)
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

/// Cleans stdout from `whisper-cli` (and compatible CLI engines) by dropping
/// diagnostic preamble lines and conservative silence/noise markers.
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
    collapse_spaces(&kept.join(" "))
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
        assert_eq!(clean_whisper_output(raw), "Hello, world. How are you?");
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
    fn jsonl_history_roundtrips_newest_first() {
        let root = std::env::temp_dir().join(format!("logbook-dict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = root.join("nested").join("dictation-history.jsonl");

        // Missing file returns known empty native history.
        let empty = load_history(&file, true, false, 10);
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

        let h = load_history(&file, true, false, 1);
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
