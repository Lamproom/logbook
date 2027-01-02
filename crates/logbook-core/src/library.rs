//! The recordings on disk: a folder per meeting under `meeting.dir`, with
//! its chunks, marks, metadata, cached segments, transcript and optional brief,
//! and a file per screen capture under `screen.dir`. Folders the old
//! `meeting-record.sh` made have the same layout and list the same way.

use crate::model::{BriefState, Kind, Recording, Transcript};
use crate::text::shell_word;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const MARKS: &str = "marks.json";
pub const META: &str = "meta.json";
pub const SEGMENTS: &str = "segments.json";
pub const TRANSCRIPT: &str = "transcript.md";
/// What `meeting-record.sh transcribe` wrote.
pub const OLD_TRANSCRIPT: &str = "transcript.txt";
pub const BRIEF: &str = "brief.md";
pub const BRIEF_JSON: &str = "brief.json";

/// Semantic category for a meeting mark.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum MarkKind {
    #[default]
    Mark,
    Decision,
    Action,
    Question,
    Quote,
}

impl MarkKind {
    pub const ALL: [MarkKind; 5] = [
        MarkKind::Mark,
        MarkKind::Decision,
        MarkKind::Action,
        MarkKind::Question,
        MarkKind::Quote,
    ];

    pub fn is_default(&self) -> bool {
        *self == MarkKind::Mark
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MarkKind::Mark => "mark",
            MarkKind::Decision => "decision",
            MarkKind::Action => "action",
            MarkKind::Question => "question",
            MarkKind::Quote => "quote",
        }
    }

    pub fn parse(s: &str) -> Option<MarkKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mark" | "bookmark" | "m" => Some(MarkKind::Mark),
            "decision" | "dec" | "d" => Some(MarkKind::Decision),
            "action" | "todo" | "act" | "a" => Some(MarkKind::Action),
            "question" | "open" | "q" => Some(MarkKind::Question),
            "quote" => Some(MarkKind::Quote),
            _ => None,
        }
    }

    pub fn next(self) -> MarkKind {
        let i = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> MarkKind {
        let i = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// One mark in `marks.json`. Older files contain only `{"at": 1872.4}` and
/// continue to deserialize unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mark {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Seconds of audio from the start of the meeting.
    pub at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "MarkKind::is_default")]
    pub kind: MarkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Mark {
    pub fn bare(at: f64) -> Mark {
        Mark {
            id: None,
            at,
            created_at: None,
            kind: MarkKind::Mark,
            note: None,
        }
    }

    pub fn is_noted(&self) -> bool {
        self.note.as_deref().is_some_and(|n| !n.trim().is_empty())
    }

    pub fn display_id(&self, number: usize) -> String {
        self.id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("m{number}"))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MarkOrFloat {
    Float(f64),
    Full(Mark),
}

/// Accepts either rich `Mark` objects or legacy `f64` timestamps in JSON.
pub fn deserialize_marks<'de, D>(d: D) -> Result<Vec<Mark>, D::Error>
where
    D: Deserializer<'de>,
{
    let items: Vec<MarkOrFloat> = Vec::deserialize(d)?;
    Ok(items
        .into_iter()
        .map(|it| match it {
            MarkOrFloat::Float(at) => Mark::bare(at),
            MarkOrFloat::Full(m) => m,
        })
        .collect())
}

/// Calendar metadata matched from Timetable when a meeting started.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CalendarMeta {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organizer: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<String>,
}

/// Sidecar `meta.json` persisted beside a meeting's audio chunks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct MeetingMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar: Option<CalendarMeta>,
}

/// One transcribed audio segment cached in `segments.json` so editing mark
/// notes or meeting metadata can re-render `transcript.md` without re-running ASR.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CachedSegment {
    pub at: f64,
    pub end: f64,
    pub text: String,
}

/// Sidecar `segments.json` written by `logbook transcribe`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct CachedTranscript {
    pub transcriber: String,
    pub chunks: u32,
    pub duration_secs: f64,
    pub segments: Vec<CachedSegment>,
}

/// One candidate Waybill follow-up emitted by `logbook brief`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FollowUp {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cite: Option<String>,
    /// `logbook followups --apply` has added it to Waybill.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub applied: bool,
}

impl FollowUp {
    /// Renders a suggested `waybill add` command (never executed
    /// automatically). What was said in a meeting is quoted for the shell it
    /// may be pasted into.
    pub fn waybill_cmd(&self) -> String {
        let mut parts = vec!["waybill add".to_string()];
        if let Some(p) = self.project.as_deref().filter(|s| !s.trim().is_empty()) {
            let proj = p.trim().trim_start_matches('+');
            parts.push(format!("--project {}", shell_word(proj)));
        }
        let mut notes = vec![];
        if let Some(o) = self.owner.as_deref().filter(|s| !s.trim().is_empty()) {
            notes.push(format!("owner: {}", o.trim()));
        }
        if let Some(d) = self.due.as_deref().filter(|s| !s.trim().is_empty()) {
            notes.push(format!("due: {}", d.trim()));
        }
        if let Some(c) = self.cite.as_deref().filter(|s| !s.trim().is_empty()) {
            notes.push(format!("ref: {}", c.trim()));
        }
        if !notes.is_empty() {
            parts.push(format!("--note {}", shell_word(&notes.join(", "))));
        }
        parts.push(format!("-- {}", shell_word(&self.title)));
        parts.join(" ")
    }
}

/// Candidate append to a matching sync note.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SyncNoteCandidate {
    pub path: String,
    #[serde(default)]
    pub bullets: Vec<String>,
    #[serde(default)]
    pub applied: bool,
}

/// Structured output stored in `brief.json` and rendered to `brief.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BriefData {
    pub meeting_id: String,
    pub title: String,
    pub generated_at: String,
    pub source_sha256: String,
    #[serde(default)]
    pub runner: String,
    #[serde(default)]
    pub marks_cited: u32,
    #[serde(default)]
    pub marks_total: u32,
    #[serde(default)]
    pub summary: Vec<String>,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
    #[serde(default)]
    pub follow_ups: Vec<FollowUp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_note: Option<SyncNoteCandidate>,
}

fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(tmp, path)
}

/// The chunk files of a meeting, in order.
pub fn chunks(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<(u32, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let n = crate::time::chunk_number(name.to_str()?)?;
            Some((n, e.path()))
        })
        .collect();
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

fn parse_marks_file(path: &Path) -> Vec<Mark> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let mut json = serde_json::Deserializer::from_str(&text);
    let mut v = deserialize_marks(&mut json).unwrap_or_default();
    v.retain(|m| m.at.is_finite() && m.at >= 0.0);
    v.sort_by(|a, b| a.at.total_cmp(&b.at));
    for (i, m) in v.iter_mut().enumerate() {
        if m.id.as_deref().is_none_or(|s| s.trim().is_empty()) {
            m.id = Some(format!("m{}", i + 1));
        }
    }
    v
}

fn write_marks_file(path: &Path, marks: &[Mark]) -> std::io::Result<()> {
    let normalized: Vec<Mark> = marks
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut out = m.clone();
            if out.id.as_deref().is_none_or(|s| s.trim().is_empty()) {
                out.id = Some(format!("m{}", i + 1));
            }
            if let Some(n) = out.note.as_mut() {
                let t = n.trim().to_string();
                out.note = (!t.is_empty()).then_some(t);
            }
            out
        })
        .collect();
    let body = serde_json::to_string_pretty(&normalized).unwrap_or_else(|_| "[]".into());
    write_atomic(path, &(body + "\n"))
}

pub fn read_marks(dir: &Path) -> Vec<Mark> {
    parse_marks_file(&dir.join(MARKS))
}

pub fn write_marks(dir: &Path, marks: &[Mark]) -> std::io::Result<()> {
    write_marks_file(&dir.join(MARKS), marks)
}

/// Sidecar marks file for a screen capture (`<stem>.marks.json`), keeping
/// multiple captures in `screen.dir` from sharing one `marks.json`.
pub fn screen_marks_path(video: &Path) -> PathBuf {
    match video.file_stem() {
        Some(stem) => {
            let mut name = stem.to_os_string();
            name.push(".marks.json");
            video.with_file_name(name)
        }
        None => video.with_extension("marks.json"),
    }
}

/// Reads marks for a screen capture from `<stem>.marks.json`, falling back to
/// a sibling `marks.json` if present.
pub fn read_screen_marks(video: &Path) -> Vec<Mark> {
    let sidecar = screen_marks_path(video);
    if sidecar.exists() {
        return parse_marks_file(&sidecar);
    }
    let shared = video.with_file_name(MARKS);
    if shared.exists() {
        return parse_marks_file(&shared);
    }
    vec![]
}

pub fn write_screen_marks(video: &Path, marks: &[Mark]) -> std::io::Result<()> {
    write_marks_file(&screen_marks_path(video), marks)
}

pub fn read_meta(dir: &Path) -> Option<MeetingMeta> {
    let text = std::fs::read_to_string(dir.join(META)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_meta(dir: &Path, meta: &MeetingMeta) -> std::io::Result<()> {
    let body = serde_json::to_string_pretty(meta).unwrap_or_else(|_| "{}".into());
    write_atomic(&dir.join(META), &(body + "\n"))
}

pub fn read_segments(dir: &Path) -> Option<CachedTranscript> {
    let text = std::fs::read_to_string(dir.join(SEGMENTS)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_segments(dir: &Path, cached: &CachedTranscript) -> std::io::Result<()> {
    let body = serde_json::to_string_pretty(cached).unwrap_or_else(|_| "{}".into());
    write_atomic(&dir.join(SEGMENTS), &(body + "\n"))
}

pub fn brief_path(dir: &Path) -> Option<PathBuf> {
    let p = dir.join(BRIEF);
    std::fs::metadata(&p)
        .is_ok_and(|m| m.len() > 0)
        .then_some(p)
}

pub fn read_brief_json(dir: &Path) -> Option<BriefData> {
    let text = std::fs::read_to_string(dir.join(BRIEF_JSON)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_brief_json(dir: &Path, brief: &BriefData) -> std::io::Result<()> {
    let body = serde_json::to_string_pretty(brief).unwrap_or_else(|_| "{}".into());
    write_atomic(&dir.join(BRIEF_JSON), &(body + "\n"))
}

pub fn write_brief_md(dir: &Path, md: &str) -> std::io::Result<()> {
    write_atomic(&dir.join(BRIEF), md)
}

/// Renders a derived `brief.md` document without mutating `transcript.md`.
pub fn render_brief_md(b: &BriefData) -> String {
    let mut out = format!(
        "---\nschema: logbook.brief.v1\nmeeting_id: \"{}\"\ntitle: \"{}\"\ngenerated_at: \"{}\"\nsource: transcript.md\nsource_sha256: \"{}\"\nmarks_cited: {}\nmarks_total: {}\n---\n\n# Brief \u{b7} {}\n\n",
        b.meeting_id.replace('"', "\\\""),
        b.title.replace('"', "\\\""),
        b.generated_at,
        b.source_sha256,
        b.marks_cited,
        b.marks_total,
        b.title
    );
    out.push_str(&format!(
        "Derived from `transcript.md` ({}/{} marks cited). Raw transcript is preserved verbatim.\n",
        b.marks_cited, b.marks_total
    ));

    out.push_str("\n## Summary\n\n");
    if b.summary.is_empty() {
        out.push_str("- No summary items generated.\n");
    } else {
        for s in &b.summary {
            out.push_str(&format!("- {}\n", s.trim()));
        }
    }

    out.push_str("\n## Decisions\n\n");
    if b.decisions.is_empty() {
        out.push_str("- None captured.\n");
    } else {
        for d in &b.decisions {
            out.push_str(&format!("- {}\n", d.trim()));
        }
    }

    out.push_str("\n## Open Questions\n\n");
    if b.open_questions.is_empty() {
        out.push_str("- None captured.\n");
    } else {
        for q in &b.open_questions {
            out.push_str(&format!("- {}\n", q.trim()));
        }
    }

    out.push_str("\n## Candidate Follow-ups\n\n");
    if b.follow_ups.is_empty() {
        out.push_str("- None suggested.\n");
    } else {
        for f in &b.follow_ups {
            let mut label = String::new();
            if let Some(o) = f.owner.as_deref().filter(|s| !s.trim().is_empty()) {
                label.push_str(&format!("{}: ", o.trim()));
            }
            label.push_str(f.title.trim());
            if let Some(due) = f.due.as_deref().filter(|s| !s.trim().is_empty()) {
                label.push_str(&format!(" (due {})", due.trim()));
            }
            if let Some(c) = f.cite.as_deref().filter(|s| !s.trim().is_empty()) {
                label.push_str(&format!(" [{}]", c.trim()));
            }
            out.push_str(&format!("- [ ] {label}\n  - `{}`\n", f.waybill_cmd()));
        }
    }

    if let Some(sn) = &b.sync_note {
        out.push_str("\n## Sync Note Append Candidate\n\n");
        let state = if sn.applied {
            "applied"
        } else {
            "opt-in: run `logbook sync-append`"
        };
        out.push_str(&format!("Target: `{}` ({state})\n\n", sn.path));
        for bullet in &sn.bullets {
            out.push_str(&format!("- {}\n", bullet.trim()));
        }
    }
    out
}

/// Pure-Rust SHA-256 returning lowercase hex (avoids an extra crate dependency).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// Case-insensitive glob matching supporting `*` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Seconds of audio in a meeting so far. While it records this is where
/// the audio is, whatever the wall clock did: a suspend, a clock step or a
/// gap between recorders moves the clock and not the audio.
pub fn audio_secs(dir: &Path) -> f64 {
    chunks(dir)
        .iter()
        .filter_map(|c| crate::media::read_wav(c))
        .map(|w| w.secs())
        .sum()
}

/// Whether a file was written after `t`, Unix seconds.
pub fn written_since(path: &Path, t: f64) -> bool {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.len() > 0)
        .and_then(|m| m.modified().ok())
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|d| d.as_secs_f64() > t)
}

/// Whether a worker transcribed the meeting after `t`. An edited title or
/// mark writes `transcript.md` again from the same words, so the words'
/// own file has to be newer too.
pub fn transcribed_since(dir: &Path, t: f64) -> bool {
    written_since(&dir.join(TRANSCRIPT), t) && written_since(&dir.join(SEGMENTS), t)
}

/// The transcript of a meeting, new name first.
pub fn transcript(dir: &Path) -> Option<PathBuf> {
    [TRANSCRIPT, OLD_TRANSCRIPT]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0))
}

/// A meeting folder, or `None` when it is not one.
pub fn meeting(dir: &Path) -> Option<Recording> {
    let (rec, _) = probe_meeting(dir)?;
    Some(rec)
}

const SIDECARS: [&str; 6] = [MARKS, META, BRIEF, BRIEF_JSON, TRANSCRIPT, OLD_TRANSCRIPT];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: (i64, i64),
}

fn stamp_of(meta: &std::fs::Metadata) -> FileStamp {
    FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino: {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        },
        #[cfg(unix)]
        ctime: {
            use std::os::unix::fs::MetadataExt;
            (meta.ctime(), meta.ctime_nsec())
        },
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    std::fs::metadata(path).ok().map(|m| stamp_of(&m))
}

fn sidecar_stamps(dir: &Path) -> [Option<FileStamp>; SIDECARS.len()] {
    std::array::from_fn(|i| file_stamp(&dir.join(SIDECARS[i])))
}

fn probe_meeting(dir: &Path) -> Option<(Recording, Vec<(PathBuf, FileStamp)>)> {
    let name = dir.file_name()?.to_str()?;
    let started = crate::time::unix(crate::time::parse_meeting_name(name)?);
    let files = chunks(dir);
    let mut length = 0.0;
    let mut bytes = 0;
    let mut chunk_stamps = Vec::with_capacity(files.len());
    for c in &files {
        if let Some(w) = crate::media::read_wav(c) {
            length += w.secs();
        }
        if let Some(st) = file_stamp(c) {
            bytes += st.len;
            chunk_stamps.push((c.clone(), st));
        }
    }
    let marks = read_marks(dir);
    let noted_marks = marks.iter().filter(|m| m.is_noted()).count() as u32;
    let t = transcript(dir);
    let bp = brief_path(dir);
    let brief_json = read_brief_json(dir);
    let meta = read_meta(dir);
    let title = meta.and_then(|m| {
        m.title
            .filter(|s| !s.trim().is_empty())
            .or_else(|| m.calendar.map(|c| c.title).filter(|s| !s.trim().is_empty()))
    });
    let rec = Recording {
        kind: Kind::Meeting,
        path: dir.display().to_string(),
        title,
        started,
        length,
        chunks: files.len() as u32,
        marks: marks.len() as u32,
        noted_marks,
        transcript: match (&t, files.is_empty()) {
            (Some(_), _) => Transcript::Ready,
            (None, false) => Transcript::Missing,
            (None, true) => Transcript::None,
        },
        transcript_path: t.map(|p| p.display().to_string()),
        brief: if bp.is_some() {
            BriefState::Ready
        } else {
            BriefState::None
        },
        brief_path: bp.map(|p| p.display().to_string()),
        followups: brief_json
            .as_ref()
            .map(|b| b.follow_ups.len() as u32)
            .unwrap_or(0),
        sync_note_target: brief_json.and_then(|b| b.sync_note).map(|s| s.path),
        bytes,
    };
    Some((rec, chunk_stamps))
}

fn screen_mark_stamps(path: &Path) -> [Option<FileStamp>; 2] {
    [
        file_stamp(&screen_marks_path(path)),
        file_stamp(&path.with_file_name(MARKS)),
    ]
}

fn screen_with_stamp(path: &Path, stamp: Option<FileStamp>) -> Option<Recording> {
    let name = path.file_name()?.to_str()?;
    let started = crate::time::unix(crate::time::parse_screen_name(name)?);
    let bytes = stamp.or_else(|| file_stamp(path))?.len;
    let marks = read_screen_marks(path);
    let noted_marks = marks.iter().filter(|m| m.is_noted()).count() as u32;
    Some(Recording {
        kind: Kind::Screen,
        path: path.display().to_string(),
        started,
        length: crate::media::read_mp4(path).unwrap_or(0.0),
        marks: marks.len() as u32,
        noted_marks,
        bytes,
        ..Default::default()
    })
}

/// A screen capture file, or `None` when it is not one.
pub fn screen(path: &Path) -> Option<Recording> {
    screen_with_stamp(path, None)
}

struct MeetingCache {
    dir_stamp: FileStamp,
    chunks: Vec<(PathBuf, FileStamp)>,
    sidecars: [Option<FileStamp>; SIDECARS.len()],
    rec: Option<Recording>,
}

struct ScreenCache {
    stamp: FileStamp,
    mark_stamps: [Option<FileStamp>; 2],
    rec: Option<Recording>,
}

/// Lazy metadata cache for [`ScanCache::scan`], avoiding WAV/MP4/JSON reads
/// for recordings whose directory, chunk, and sidecar metadata have not changed.
#[derive(Default)]
pub struct ScanCache {
    meetings: HashMap<PathBuf, MeetingCache>,
    screens: HashMap<PathBuf, ScreenCache>,
    #[cfg(test)]
    probes: usize,
}

impl ScanCache {
    fn scan_meeting(&mut self, dir: &Path) -> Option<Recording> {
        let dir_stamp = file_stamp(dir);
        let sidecars = sidecar_stamps(dir);
        if let (Some(ds), Some(cached)) = (dir_stamp, self.meetings.get(dir)) {
            if cached.dir_stamp == ds
                && cached.sidecars == sidecars
                && cached
                    .chunks
                    .iter()
                    .all(|(p, st)| file_stamp(p) == Some(*st))
            {
                return cached.rec.clone();
            }
        }
        #[cfg(test)]
        {
            self.probes += 1;
        }
        let probed = probe_meeting(dir);
        let (rec, chunks) = match probed {
            Some((r, c)) => ((r.chunks > 0).then_some(r), c),
            None => (None, vec![]),
        };
        if let Some(ds) = dir_stamp {
            self.meetings.insert(
                dir.to_path_buf(),
                MeetingCache {
                    dir_stamp: ds,
                    chunks,
                    sidecars,
                    rec: rec.clone(),
                },
            );
        }
        rec
    }

    fn scan_screen(&mut self, path: &Path) -> Option<Recording> {
        let stamp = file_stamp(path)?;
        let mark_stamps = screen_mark_stamps(path);
        if let Some(cached) = self.screens.get(path) {
            if cached.stamp == stamp && cached.mark_stamps == mark_stamps {
                return cached.rec.clone();
            }
        }
        #[cfg(test)]
        {
            self.probes += 1;
        }
        let rec = screen_with_stamp(path, Some(stamp));
        self.screens.insert(
            path.to_path_buf(),
            ScreenCache {
                stamp,
                mark_stamps,
                rec: rec.clone(),
            },
        );
        rec
    }

    /// Every recording under the two folders, newest first, at most `limit`.
    /// `skip` names what is being recorded right now.
    pub fn scan(
        &mut self,
        meetings: &Path,
        screens: &Path,
        limit: usize,
        skip: &[&str],
    ) -> Vec<Recording> {
        if limit == 0 {
            self.meetings.clear();
            self.screens.clear();
            return vec![];
        }
        let mut candidates: Vec<(f64, Kind, PathBuf)> = vec![];
        // Only names that are recordings' count toward the limit: `screen.dir`
        // is usually `~/Videos`, full of other files.
        let mut collect =
            |dir: &Path, want_dir: bool, kind: Kind, parse: fn(&str) -> Option<f64>| {
                let Ok(rd) = std::fs::read_dir(dir) else {
                    return;
                };
                for e in rd.flatten() {
                    let name = e.file_name();
                    let Some(started) = name.to_str().and_then(parse) else {
                        continue;
                    };
                    let path = e.path();
                    // Through symlinks: a recording may be linked in.
                    if path.is_dir() != want_dir {
                        continue;
                    }
                    if skip.contains(&path.to_string_lossy().as_ref()) {
                        continue;
                    }
                    candidates.push((started, kind, path));
                }
            };
        collect(meetings, true, Kind::Meeting, |n| {
            crate::time::parse_meeting_name(n).map(crate::time::unix)
        });
        collect(screens, false, Kind::Screen, |n| {
            crate::time::parse_screen_name(n).map(crate::time::unix)
        });
        // Names carry the start time, so merge and sort before probing files.
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.2.cmp(&a.2)));

        let mut out = Vec::with_capacity(limit.min(candidates.len()));
        let mut seen_meetings = HashSet::new();
        let mut seen_screens = HashSet::new();
        for (_, kind, path) in candidates {
            if out.len() >= limit {
                break;
            }
            let rec = match kind {
                Kind::Meeting => {
                    seen_meetings.insert(path.clone());
                    self.scan_meeting(&path)
                }
                Kind::Screen => {
                    seen_screens.insert(path.clone());
                    self.scan_screen(&path)
                }
            };
            if let Some(r) = rec {
                out.push(r);
            }
        }
        self.meetings.retain(|k, _| seen_meetings.contains(k));
        self.screens.retain(|k, _| seen_screens.contains(k));
        out
    }
}

/// Every recording under the two folders, newest first, at most `limit`.
/// `skip` names what is being recorded right now.
pub fn scan(meetings: &Path, screens: &Path, limit: usize, skip: &[&str]) -> Vec<Recording> {
    ScanCache::default().scan(meetings, screens, limit, skip)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("logbook-lib-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn wav(secs: u32) -> Vec<u8> {
        let mut f = crate::media::wav_header(16000, 1, 16, secs * 32000);
        f.extend(std::iter::repeat_n(0u8, (secs * 32000) as usize));
        f
    }

    #[test]
    fn lists_meetings_and_captures() {
        let root = dir("scan");
        let meetings = root.join("meetings");
        let screens = root.join("videos");
        let m1 = meetings.join("2026-11-10_14-30-00");
        let m2 = meetings.join("2026-11-11_10-02-00");
        for d in [&m1, &m2, &screens] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::create_dir_all(meetings.join("2026-11-11_11-00-00")).unwrap();
        std::fs::write(m1.join("chunk-001-143000.wav"), wav(3)).unwrap();
        std::fs::write(m1.join("transcript.txt"), "hello\n").unwrap();
        std::fs::write(m2.join("chunk-002-101700.wav"), wav(1)).unwrap();
        std::fs::write(m2.join("chunk-001-100200.wav"), wav(2)).unwrap();
        write_marks(
            &m2,
            &[
                Mark::bare(31.5),
                Mark {
                    id: Some("m2".into()),
                    at: 2.0,
                    created_at: None,
                    kind: MarkKind::Decision,
                    note: Some("Ship it".into()),
                },
            ],
        )
        .unwrap();
        std::fs::write(screens.join("recording-20261111-091532.mp4"), b"x").unwrap();
        std::fs::write(screens.join("holiday.mp4"), b"x").unwrap();

        let all = scan(&meetings, &screens, 10, &[]);
        assert_eq!(all.len(), 3, "{all:#?}");
        assert_eq!(all[0].path, m2.display().to_string());
        assert_eq!(all[0].chunks, 2);
        assert_eq!(all[0].length, 3.0);
        assert_eq!(all[0].marks, 2);
        assert_eq!(all[0].noted_marks, 1);
        assert_eq!(all[0].transcript, Transcript::Missing);
        assert_eq!(all[1].kind, Kind::Screen);
        assert_eq!(all[2].transcript, Transcript::Ready);
        assert!(all[2]
            .transcript_path
            .as_deref()
            .unwrap()
            .ends_with("transcript.txt"));

        let marks = read_marks(&m2);
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].at, 2.0);
        assert_eq!(marks[0].kind, MarkKind::Decision);
        assert_eq!(marks[1].at, 31.5);
        assert_eq!(marks[1].kind, MarkKind::Mark);

        let names: Vec<String> = chunks(&m2)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["chunk-001-100200.wav", "chunk-002-101700.wav"]);

        let m2s = m2.display().to_string();
        let skipped = scan(&meetings, &screens, 10, &[m2s.as_str()]);
        assert_eq!(skipped.len(), 2);
        assert_eq!(scan(&meetings, &screens, 1, &[]).len(), 1);

        // Other files do not push recordings off the list, and no name
        // breaks it.
        for i in 0..5 {
            std::fs::write(screens.join(format!("vlog-{i}.mp4")), b"x").unwrap();
            std::fs::create_dir_all(meetings.join(format!("trip-{i}"))).unwrap();
        }
        std::fs::write(screens.join("recording-\u{e9}t\u{e9} 25-finale.mp4"), b"x").unwrap();
        assert_eq!(scan(&meetings, &screens, 3, &[]).len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reads_legacy_marks_json() {
        let root = dir("legacy-marks");
        std::fs::write(root.join(MARKS), r#"[{"at": 42.5}, {"at": 10.0}]"#).unwrap();
        let marks = read_marks(&root);
        assert_eq!(marks.len(), 2);
        assert_eq!((marks[0].at, marks[0].id.as_deref()), (10.0, Some("m1")));
        assert_eq!((marks[1].at, marks[1].id.as_deref()), (42.5, Some("m2")));
        assert_eq!(marks[0].kind, MarkKind::Mark);
        assert_eq!(marks[0].note, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sha256_and_glob_match_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(glob_match("*cutover*", "Athena Cutover Sync"));
        assert!(glob_match("stand?p", "Standup"));
        assert!(!glob_match("*roadmap*", "Athena Cutover Sync"));
    }

    #[test]
    fn scan_cache_skips_unchanged_and_older_entries_and_invalidates_on_change() {
        let root = dir("scan-cache");
        let meetings = root.join("meetings");
        let screens = root.join("videos");
        let m_new = meetings.join("2026-11-12_10-00-00");
        let m_mid = meetings.join("2026-11-11_10-00-00");
        let m_old = meetings.join("2026-11-10_10-00-00");
        let s_old = screens.join("recording-20261109-090000.mp4");
        for d in [&m_new, &m_mid, &m_old, &screens] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(m_new.join("chunk-001-100000.wav"), wav(2)).unwrap();
        std::fs::write(m_mid.join("chunk-001-100000.wav"), wav(3)).unwrap();
        std::fs::write(m_old.join("chunk-001-100000.wav"), wav(4)).unwrap();
        std::fs::write(&s_old, b"old-mp4").unwrap();

        let mut cache = ScanCache::default();
        let first = cache.scan(&meetings, &screens, 2, &[]);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].path, m_new.display().to_string());
        assert_eq!(first[1].path, m_mid.display().to_string());
        // Filename-first limiting only probes the 2 newest meetings, not m_old or s_old.
        assert_eq!(cache.probes, 2);

        // Unchanged second scan reuses cached entries without re-probing.
        let second = cache.scan(&meetings, &screens, 2, &[]);
        assert_eq!(second, first);
        assert_eq!(cache.probes, 2);

        // Atomic metadata update invalidates only the touched meeting.
        write_meta(
            &m_new,
            &MeetingMeta {
                title: Some("Design Review".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let third = cache.scan(&meetings, &screens, 2, &[]);
        assert_eq!(third[0].title.as_deref(), Some("Design Review"));
        assert_eq!(cache.probes, 3);

        // In-place chunk growth invalidates the meeting even if dir entry list is unchanged.
        std::fs::write(m_mid.join("chunk-001-100000.wav"), wav(5)).unwrap();
        let fourth = cache.scan(&meetings, &screens, 2, &[]);
        assert_eq!(fourth[1].length, 5.0);
        assert_eq!(cache.probes, 4);

        // Expanding limit probes older entries, then caches screen captures too.
        let all = cache.scan(&meetings, &screens, 10, &[]);
        assert_eq!(all.len(), 4);
        assert_eq!(cache.probes, 6);
        let all_again = cache.scan(&meetings, &screens, 10, &[]);
        assert_eq!(all_again, all);
        assert_eq!(cache.probes, 6);

        // Modifying a screen capture invalidates only that file.
        std::fs::write(&s_old, b"updated-mp4-bytes").unwrap();
        let after_screen = cache.scan(&meetings, &screens, 10, &[]);
        assert_eq!(after_screen[3].bytes, b"updated-mp4-bytes".len() as u64);
        assert_eq!(cache.probes, 7);

        // Adding sidecar screen marks invalidates the screen entry.
        write_screen_marks(
            &s_old,
            &[Mark {
                id: Some("m1".into()),
                at: 4.5,
                created_at: None,
                kind: MarkKind::Decision,
                note: Some("Look here".into()),
            }],
        )
        .unwrap();
        let after_marks = cache.scan(&meetings, &screens, 10, &[]);
        assert_eq!(after_marks[3].marks, 1);
        assert_eq!(after_marks[3].noted_marks, 1);
        assert_eq!(cache.probes, 8);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn screen_marks_prefer_sidecar_and_fall_back_to_marks_json() {
        let root = dir("screen-marks");
        let video = root.join("recording-20261231-120000.mp4");
        std::fs::write(&video, b"mp4").unwrap();
        assert_eq!(
            screen_marks_path(&video),
            root.join("recording-20261231-120000.marks.json")
        );
        assert!(read_screen_marks(&video).is_empty());

        std::fs::write(root.join(MARKS), r#"[{"at": 9.0}]"#).unwrap();
        let fallback = read_screen_marks(&video);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].at, 9.0);

        write_screen_marks(&video, &[Mark::bare(3.0), Mark::bare(1.0)]).unwrap();
        let sidecar = read_screen_marks(&video);
        assert_eq!(sidecar.len(), 2);
        assert_eq!((sidecar[0].at, sidecar[1].at), (1.0, 3.0));
        let _ = std::fs::remove_dir_all(&root);
    }
}
