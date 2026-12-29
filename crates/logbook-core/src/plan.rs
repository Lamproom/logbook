//! How a meeting becomes `transcript.md`: the chunks are cut at the marks,
//! each piece is transcribed on its own, and each mark becomes an unmistakable
//! human aside block right where it was dropped.

use crate::library::{CachedTranscript, Mark, MeetingMeta};
use std::path::PathBuf;

/// A mark closer than this to a chunk's edge moves onto the edge, so no
/// piece is too short to transcribe.
const SNAP: f64 = 1.5;

/// One piece to transcribe.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub chunk: PathBuf,
    /// Seconds into the chunk.
    pub from: f64,
    pub to: f64,
    /// Seconds into the meeting where it starts.
    pub at: f64,
    /// The marks (1-based number, mark payload) that open it.
    pub marks: Vec<(usize, Mark)>,
    /// The whole chunk: no need to cut a copy.
    pub whole: bool,
}

impl Segment {
    pub fn secs(&self) -> f64 {
        (self.to - self.from).max(0.0)
    }
}

/// The plan for `chunks` (path and length in seconds, in order) and `marks`
/// (audio offsets and optional notes/kinds). Marks past the end come back
/// separately: they open no audio, but still get their aside block.
pub fn plan(chunks: &[(PathBuf, f64)], marks: &[Mark]) -> (Vec<Segment>, Vec<(usize, Mark)>) {
    let mut marks: Vec<(usize, Mark)> = {
        let mut m: Vec<Mark> = marks.iter().filter(|x| x.at.is_finite()).cloned().collect();
        m.sort_by(|a, b| a.at.total_cmp(&b.at));
        m.into_iter()
            .enumerate()
            .map(|(i, mut x)| {
                x.at = x.at.max(0.0);
                if x.id.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    x.id = Some(format!("m{}", i + 1));
                }
                (i + 1, x)
            })
            .collect()
    };
    marks.reverse();
    let mut out = vec![];
    let mut offset = 0.0;
    for (path, len) in chunks {
        let len = len.max(0.0);
        let end = offset + len;
        let mut cuts: Vec<(f64, Vec<(usize, Mark)>)> = vec![(0.0, vec![])];
        while let Some((n, m)) = marks.last() {
            let t = m.at;
            if t >= end - SNAP && t < end && len > 0.0 {
                // Snaps to the end: it opens the next chunk instead.
                break;
            }
            if t >= end {
                break;
            }
            let (n, m) = (*n, marks.pop().unwrap().1);
            let local = (t - offset).max(0.0);
            if local < SNAP {
                cuts[0].1.push((n, m));
            } else if let Some(last) = cuts.last_mut().filter(|c| local - c.0 < SNAP) {
                last.1.push((n, m));
            } else {
                cuts.push((local, vec![(n, m)]));
            }
        }
        for (i, (from, opens)) in cuts.iter().enumerate() {
            let to = cuts.get(i + 1).map(|c| c.0).unwrap_or(len);
            out.push(Segment {
                chunk: path.clone(),
                from: *from,
                to,
                at: offset + from,
                marks: opens.clone(),
                whole: cuts.len() == 1,
            });
        }
        offset = end;
    }
    marks.reverse();
    (out, marks)
}

/// A finished piece: the marks that open it, start offset, and what was said.
pub struct Part {
    pub at: f64,
    pub marks: Vec<(usize, Mark)>,
    pub text: String,
}

/// Metadata supplied to `render_v2` for agent-first YAML frontmatter.
pub struct RenderDoc<'a> {
    pub meeting_id: String,
    pub title: String,
    pub meta_line: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub duration_secs: f64,
    pub source: Option<String>,
    pub transcriber: Option<String>,
    pub chunks: u32,
    pub meta: Option<&'a MeetingMeta>,
    pub has_brief: bool,
}

fn yaml_quote(s: &str) -> String {
    let cleaned = s.replace(['\r', '\n'], " ");
    format!("\"{}\"", cleaned.replace('\\', "\\\\").replace('"', "\\\""))
}

fn format_aside(n: usize, m: &Mark) -> String {
    let id = m.display_id(n);
    let ts = crate::time::clock(m.at);
    let kind = m.kind.as_str();
    let note = m.note.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut out = format!(
        "\n<a id=\"mark-{n}\"></a>\n<!-- logbook:mark id={id} at={ts} secs={:.1} kind={kind} -->\n",
        m.at
    );
    match note {
        Some(text) => {
            out.push_str(&format!(
                "> [!NOTE] HUMAN ASIDE \u{b7} M{n} \u{b7} {ts} \u{b7} `{kind}`\n"
            ));
            for line in text.lines() {
                out.push_str(&format!("> {line}\n"));
            }
        }
        None => {
            out.push_str(&format!("> [!TIP] HUMAN MARK \u{b7} M{n} \u{b7} {ts}\n"));
            out.push_str("> *(Bookmarked live during recording; no note attached.)*\n");
        }
    }
    out.push_str("<!-- /logbook:mark -->\n");
    out
}

fn collect_marks(parts: &[Part]) -> Vec<(usize, &Mark)> {
    let mut all = vec![];
    for p in parts {
        for (n, m) in &p.marks {
            all.push((*n, m));
        }
    }
    all
}

/// Renders an agent-first `transcript.md` (schema `logbook.transcript.v2`).
pub fn render_v2(doc: &RenderDoc<'_>, parts: &[Part]) -> String {
    let all_marks = collect_marks(parts);
    let noted_count = all_marks.iter().filter(|(_, m)| m.is_noted()).count();

    let mut out = String::from("---\n");
    out.push_str("schema: logbook.transcript.v2\n");
    out.push_str(&format!("meeting_id: {}\n", yaml_quote(&doc.meeting_id)));
    out.push_str(&format!("title: {}\n", yaml_quote(&doc.title)));
    if let Some(s) = &doc.started_at {
        out.push_str(&format!("started_at: {}\n", yaml_quote(s)));
    }
    if let Some(e) = &doc.ended_at {
        out.push_str(&format!("ended_at: {}\n", yaml_quote(e)));
    }
    out.push_str(&format!(
        "duration: {}\n",
        yaml_quote(&crate::time::length(doc.duration_secs))
    ));
    out.push_str(&format!(
        "duration_secs: {}\n",
        doc.duration_secs.round() as u64
    ));
    out.push_str(&format!("chunks: {}\n", doc.chunks));
    if let Some(src) = &doc.source {
        out.push_str(&format!("source: {}\n", yaml_quote(src)));
    }
    if let Some(tx) = &doc.transcriber {
        out.push_str(&format!("transcriber: {}\n", yaml_quote(tx)));
    }
    out.push_str(&format!("marks_count: {}\n", all_marks.len()));
    out.push_str(&format!("noted_marks_count: {noted_count}\n"));
    if let Some(cal) = doc.meta.and_then(|m| m.calendar.as_ref()) {
        out.push_str("calendar:\n");
        out.push_str(&format!("  provider: {}\n", yaml_quote(&cal.provider)));
        if let Some(uid) = &cal.uid {
            out.push_str(&format!("  uid: {}\n", yaml_quote(uid)));
        }
        if let Some(plat) = &cal.platform {
            out.push_str(&format!("  platform: {}\n", yaml_quote(plat)));
        }
        if let Some(link) = &cal.link {
            out.push_str(&format!("  link: {}\n", yaml_quote(link)));
        }
        if let Some(org) = &cal.organizer {
            out.push_str(&format!("  organizer: {}\n", yaml_quote(org)));
        }
        if !cal.attendees.is_empty() {
            let list = cal
                .attendees
                .iter()
                .map(|a| yaml_quote(a))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("  attendees: [{list}]\n"));
        }
    }
    out.push_str("artifacts:\n");
    out.push_str("  marks: marks.json\n");
    out.push_str("  meta: meta.json\n");
    out.push_str("  segments: segments.json\n");
    if doc.has_brief {
        out.push_str("  brief: brief.md\n");
    }
    out.push_str("---\n\n");

    out.push_str(&format!("# {}\n\n{}\n", doc.title, doc.meta_line));

    if !all_marks.is_empty() {
        out.push_str("\n## Mark Index\n\n");
        out.push_str("| ID | At | Kind | Note |\n|---|---|---|---|\n");
        for (n, m) in &all_marks {
            let ts = crate::time::clock(m.at);
            let note = m
                .note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.replace('|', "\\|").replace('\n', " "))
                .unwrap_or_else(|| "*(bare bookmark)*".into());
            out.push_str(&format!(
                "| [M{n}](#mark-{n}) | `{ts}` | `{}` | {note} |\n",
                m.kind.as_str()
            ));
        }
    }

    out.push_str("\n## Raw Transcript\n\n");
    out.push_str(
        "<!-- Verbatim ASR output. HUMAN ASIDE blocks are user-authored annotations anchored at their recording timestamp. -->\n",
    );

    let mut prose = String::new();
    let flush = |out: &mut String, prose: &mut String| {
        if !prose.trim().is_empty() {
            out.push('\n');
            out.push_str(prose.trim());
            out.push('\n');
        }
        prose.clear();
    };
    let mut seg_idx = 0usize;
    for p in parts {
        if !p.marks.is_empty() {
            flush(&mut out, &mut prose);
            for (n, m) in &p.marks {
                out.push_str(&format_aside(*n, m));
            }
        }
        let text = tidy(&p.text);
        if !text.is_empty() {
            seg_idx += 1;
            flush(&mut out, &mut prose);
            out.push_str(&format!(
                "\n### [{}] Segment {seg_idx}\n",
                crate::time::clock(p.at)
            ));
            prose.push_str(&text);
        }
    }
    flush(&mut out, &mut prose);
    out
}

/// Re-renders `transcript.md` from cached `segments.json` plus current marks and
/// metadata, without re-running ASR.
pub fn render_from_cached(
    doc: &RenderDoc<'_>,
    cached: &CachedTranscript,
    marks: &[Mark],
) -> String {
    let mut ordered: Vec<(usize, Mark)> = marks
        .iter()
        .filter(|m| m.at.is_finite())
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .enumerate()
        .map(|(i, m)| (i + 1, m))
        .collect();
    ordered.sort_by(|a, b| a.1.at.total_cmp(&b.1.at));
    // Re-number after sorting.
    for (i, (n, m)) in ordered.iter_mut().enumerate() {
        *n = i + 1;
        if m.id.as_deref().is_none_or(|s| s.trim().is_empty()) {
            m.id = Some(format!("m{}", i + 1));
        }
    }
    ordered.reverse();

    let mut parts = vec![];
    for seg in &cached.segments {
        let mut opens = vec![];
        while let Some((_, m)) = ordered.last() {
            if m.at < seg.end - SNAP || (seg.end <= seg.at && m.at <= seg.at) {
                opens.push(ordered.pop().unwrap());
            } else {
                break;
            }
        }
        parts.push(Part {
            at: seg.at,
            marks: opens,
            text: seg.text.clone(),
        });
    }
    ordered.reverse();
    if !ordered.is_empty() {
        parts.push(Part {
            at: cached.duration_secs,
            marks: ordered,
            text: String::new(),
        });
    }
    render_v2(doc, &parts)
}

/// Simple Markdown renderer kept for callers without frontmatter metadata.
pub fn render(title: &str, meta: &str, parts: &[Part]) -> String {
    let mut out = format!("# {title}\n\n{meta}\n");
    let mut prose = String::new();
    let flush = |out: &mut String, prose: &mut String| {
        if !prose.trim().is_empty() {
            out.push('\n');
            out.push_str(prose.trim());
            out.push('\n');
        }
        prose.clear();
    };
    for p in parts {
        if !p.marks.is_empty() {
            flush(&mut out, &mut prose);
            for (n, m) in &p.marks {
                out.push_str(&format_aside(*n, m));
            }
        }
        let text = tidy(&p.text);
        if !text.is_empty() {
            if !prose.is_empty() {
                prose.push_str("\n\n");
            }
            prose.push_str(&text);
        }
    }
    flush(&mut out, &mut prose);
    out
}

/// One paragraph per line the transcriber printed, without its blank lines,
/// voxtype stdout preamble lines, or the `[BLANK_AUDIO]` whisper prints for
/// silence.
pub fn tidy(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|l| {
            !(l.starts_with("read_audio_data:")
                || l.starts_with("Loading audio file:")
                || l.starts_with("Audio format:")
                || (l.starts_with("Processing ") && l.contains(" samples (") && l.ends_with("...")))
        })
        .map(|l| {
            l.replace("[BLANK_AUDIO]", "")
                .replace("[ Silence ]", "")
                .trim()
                .to_string()
        })
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{CachedSegment, CalendarMeta, MarkKind};

    fn c(n: u32, len: f64) -> (PathBuf, f64) {
        (PathBuf::from(format!("chunk-{n:03}.wav")), len)
    }

    fn mk(at: f64, kind: MarkKind, note: Option<&str>) -> Mark {
        Mark {
            id: None,
            at,
            created_at: None,
            kind,
            note: note.map(str::to_string),
        }
    }

    #[test]
    fn no_marks_is_one_piece_per_chunk() {
        let (s, rest) = plan(&[c(1, 900.0), c(2, 300.0)], &[]);
        assert_eq!(s.len(), 2);
        assert!(s.iter().all(|x| x.whole && x.marks.is_empty()));
        assert_eq!(s[1].at, 900.0);
        assert!(rest.is_empty());
    }

    #[test]
    fn marks_cut_the_chunk_they_fall_in() {
        let (s, rest) = plan(
            &[c(1, 900.0), c(2, 900.0)],
            &[
                mk(972.0, MarkKind::Action, Some("send notes")),
                mk(120.0, MarkKind::Decision, Some("keep fallback")),
            ],
        );
        assert_eq!(s.len(), 4);
        assert_eq!((s[0].from, s[0].to), (0.0, 120.0));
        assert!(!s[0].whole);
        assert_eq!(s[1].marks[0].0, 1);
        assert_eq!(s[1].marks[0].1.at, 120.0);
        assert_eq!(s[1].marks[0].1.kind, MarkKind::Decision);
        assert_eq!(s[2].chunk, PathBuf::from("chunk-002.wav"));
        assert_eq!(s[3].marks[0].0, 2);
        assert_eq!(s[3].marks[0].1.at, 972.0);
        assert_eq!(s[3].marks[0].1.kind, MarkKind::Action);
        assert!(rest.is_empty());
    }

    #[test]
    fn marks_near_an_edge_snap_to_it() {
        let (s, _) = plan(
            &[c(1, 900.0), c(2, 900.0)],
            &[
                Mark::bare(0.4),
                Mark::bare(899.5),
                Mark::bare(1000.0),
                Mark::bare(1000.5),
            ],
        );
        assert_eq!(s[0].marks[0].0, 1);
        assert_eq!(s[0].to, 900.0);
        assert_eq!(s[1].marks[0].0, 2);
        assert_eq!(s[1].from, 0.0);
        assert_eq!(s[2].marks.len(), 2);
    }

    #[test]
    fn a_mark_after_the_last_word() {
        let (s, rest) = plan(&[c(1, 60.0)], &[Mark::bare(300.0)]);
        assert_eq!(s.len(), 1);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].0, 1);
        assert_eq!(rest[0].1.at, 300.0);
    }

    #[test]
    fn renders_v2_frontmatter_index_and_human_asides() {
        let meta = MeetingMeta {
            title: Some("Athena Cutover Sync".into()),
            calendar: Some(CalendarMeta {
                provider: "timetable".into(),
                uid: Some("evt-1@example.com".into()),
                platform: Some("zoom".into()),
                attendees: vec!["Alice".into(), "Bob".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let doc = RenderDoc {
            meeting_id: "2026-12-24_10-00-00".into(),
            title: "Athena Cutover Sync".into(),
            meta_line: "42 min \u{b7} 2 chunks \u{b7} 2 marks \u{b7} voxtype".into(),
            started_at: Some("2026-12-24T10:00:00-06:00".into()),
            ended_at: Some("2026-12-24T10:42:00-06:00".into()),
            duration_secs: 2520.0,
            source: Some("Shure MV7+".into()),
            transcriber: Some("voxtype".into()),
            chunks: 2,
            meta: Some(&meta),
            has_brief: true,
        };
        let parts = [
            Part {
                at: 0.0,
                marks: vec![],
                text: "Loading audio file: \"/tmp/chunk.wav\"\nAudio format: 16000 Hz, 1 channel(s), Int\nProcessing 100 samples (0.01s)...\nMorning everyone.\n[BLANK_AUDIO]\nLet's start.\n".into(),
            },
            Part {
                at: 312.0,
                marks: vec![(1, mk(312.0, MarkKind::Decision, Some("Keep fallback")))],
                text: "We keep fallback enabled.".into(),
            },
            Part {
                at: 849.0,
                marks: vec![(2, Mark::bare(849.0))],
                text: String::new(),
            },
        ];
        let md = render_v2(&doc, &parts);
        assert!(md.contains("schema: logbook.transcript.v2\n"), "{md}");
        assert!(md.contains("title: \"Athena Cutover Sync\"\n"), "{md}");
        assert!(md.contains("attendees: [\"Alice\", \"Bob\"]\n"), "{md}");
        assert!(md.contains("brief: brief.md\n"), "{md}");
        assert!(md.contains("## Mark Index\n"), "{md}");
        assert!(
            md.contains("| [M1](#mark-1) | `00:05:12` | `decision` | Keep fallback |"),
            "{md}"
        );
        assert!(
            md.contains("<!-- logbook:mark id=m1 at=00:05:12 secs=312.0 kind=decision -->"),
            "{md}"
        );
        assert!(
            md.contains("> [!NOTE] HUMAN ASIDE \u{b7} M1 \u{b7} 00:05:12 \u{b7} `decision`"),
            "{md}"
        );
        assert!(
            md.contains("> [!TIP] HUMAN MARK \u{b7} M2 \u{b7} 00:14:09"),
            "{md}"
        );
        assert!(!md.contains("BLANK_AUDIO"));
        assert!(!md.contains("Loading audio file:"));
        assert!(!md.contains("Audio format:"));
        assert!(!md.contains("Processing 100 samples"));

        // Re-rendering from cached segments places an edited mark without re-running ASR.
        let cached = CachedTranscript {
            transcriber: "voxtype".into(),
            chunks: 1,
            duration_secs: 900.0,
            segments: vec![
                CachedSegment {
                    at: 0.0,
                    end: 300.0,
                    text: "Opening.".into(),
                },
                CachedSegment {
                    at: 300.0,
                    end: 900.0,
                    text: "Follow up.".into(),
                },
            ],
        };
        let edited = render_from_cached(
            &doc,
            &cached,
            &[mk(312.0, MarkKind::Action, Some("Updated note"))],
        );
        assert!(edited.contains("Updated note"), "{edited}");
        assert!(edited.contains("Opening."), "{edited}");
        assert!(edited.contains("Follow up."), "{edited}");
    }
}
