//! The daemon socket: newline-delimited JSON, one request per line. The
//! shapes follow Roundhouse's, Switchyard's and Tannoy's (`{"cmd":"toggle",
//! "anchor":{...}}`, `{"event":"show",...}`), so a sibling can talk to any of
//! them without a shared crate.

use crate::library::MarkKind;
use crate::model::Snapshot;
use crate::Anchor;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SubKind {
    /// Snapshots and show/hide events, for the drawer.
    Board,
    /// Waybar/Gantry JSON lines, already formatted.
    Bar,
}

/// What a start or stop is about.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum What {
    Meeting,
    Screen,
}

impl What {
    pub fn parse(s: &str) -> Option<What> {
        match s {
            "meeting" | "meet" | "m" => Some(What::Meeting),
            "screen" | "s" => Some(What::Screen),
            _ => None,
        }
    }
}

/// Largest text payload accepted by [`Request::CopyText`].
pub const MAX_COPY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Snapshot,
    Subscribe {
        kind: SubKind,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    Hide,
    /// The drawer reports whether it is on screen; the recordings on disk
    /// are listed again when it opens.
    BoardVisible {
        visible: bool,
    },
    /// Starts a recording. A screen capture needs the region, which the
    /// CLI asks slurp for before it sends this.
    Start {
        what: What,
        #[serde(default)]
        geometry: Option<String>,
    },
    /// Stops one recording, or everything Logbook records when `what` is
    /// missing.
    Stop {
        #[serde(default)]
        what: Option<What>,
    },
    /// Marks this moment (or frozen `at` audio seconds) in the active meeting.
    Mark {
        #[serde(default)]
        note: Option<String>,
        #[serde(default)]
        kind: Option<MarkKind>,
        #[serde(default)]
        at: Option<f64>,
    },
    /// Freezes the current audio offset and asks `logbook-board` to open the
    /// anchored quick-note popover.
    PromptMark {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    /// Edits an existing mark's note or kind (1-based `index`) on the active
    /// meeting or `dir`, re-rendering `transcript.md` if `segments.json` exists.
    EditMark {
        #[serde(default)]
        dir: Option<String>,
        index: usize,
        #[serde(default)]
        note: Option<String>,
        #[serde(default)]
        kind: Option<MarkKind>,
    },
    /// Overrides the meeting title in `meta.json` (and active snapshot).
    SetTitle {
        #[serde(default)]
        dir: Option<String>,
        title: String,
    },
    /// Queues a meeting folder for a transcript.
    Queue {
        dir: String,
    },
    /// Drops a failed or queued transcript job.
    Forget {
        dir: String,
    },
    /// Queues a meeting folder for a post-transcribe brief.
    QueueBrief {
        dir: String,
    },
    /// Drops a failed or queued brief job.
    ForgetBrief {
        dir: String,
    },
    /// Lists the recordings on disk and dictation history again.
    Rescan,
    /// Puts UTF-8 text onto the daemon-owned clipboard selection.
    CopyText {
        text: String,
    },
    /// Starts dictation recording.
    DictateStart,
    /// Stops dictation recording and delivers transcribed text.
    DictateStop,
    /// Cancels an active dictation recording without transcribing.
    DictateCancel,
    /// Toggles dictation recording on or off.
    DictateToggle,
    /// Copies one dictation history entry by id.
    DictateCopy {
        id: String,
    },
    /// Copies and pastes one dictation history entry by id.
    DictatePaste {
        id: String,
    },
    /// Toggles native dictation history recording on/paused/resumed.
    DictateToggleHistory,
    /// Sent by `logbook transcribe` as it goes.
    Progress {
        dir: String,
        done: u32,
        total: u32,
        done_secs: f64,
        total_secs: f64,
    },
    /// Sent by `logbook transcribe` when it ends.
    Finished {
        dir: String,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// Sent by `logbook brief` when it ends.
    BriefFinished {
        dir: String,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<Snapshot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl Reply {
    pub fn ok() -> Reply {
        Reply {
            ok: true,
            ..Default::default()
        }
    }

    pub fn msg(m: impl ToString) -> Reply {
        Reply {
            ok: true,
            message: Some(m.to_string()),
            ..Default::default()
        }
    }

    pub fn err(e: impl ToString) -> Reply {
        Reply {
            ok: false,
            error: Some(e.to_string()),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Snapshot {
        snapshot: Box<Snapshot>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    PromptMark {
        #[serde(default)]
        anchor: Option<Anchor>,
        at: f64,
    },
    Hide,
}

/// Optional inline action button exposed to Gantry inside a recording capsule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BarAction {
    pub id: String,
    pub icon: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
}

/// The line a waybar/Gantry `custom` module with `"return-type": "json"` reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BarLine {
    pub text: String,
    pub class: Vec<String>,
    pub alt: String,
    pub tooltip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<BarAction>,
}

fn exchange(mut s: crate::transport::Stream, req: &Request) -> Result<Reply> {
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut reader = BufReader::new(s);
    let mut out = String::new();
    reader.read_line(&mut out)?;
    serde_json::from_str(&out).map_err(|e| anyhow!("bad reply from daemon: {e}"))
}

/// Sends one request and reads one reply, waiting at most `timeout`.
pub fn request_within(req: &Request, timeout: Duration) -> Result<Reply> {
    let s = crate::transport::connect_timeout(Some(timeout))?;
    exchange(s, req)
}

/// Sends one request if the daemon is reachable, waiting at most `timeout`.
/// Returns `Ok(None)` when connecting fails (before sending anything).
pub fn request_if_running(req: &Request, timeout: Duration) -> Result<Option<Reply>> {
    let Some(s) = crate::transport::connect_if_running(Some(timeout))? else {
        return Ok(None);
    };
    exchange(s, req).map(Some)
}

/// Sends one request and reads one reply.
pub fn request(req: &Request) -> Result<Reply> {
    request_within(req, Duration::from_secs(15))
}

/// Subscribes and yields raw lines until the daemon goes away.
pub fn subscribe_raw(kind: SubKind) -> Result<impl Iterator<Item = std::io::Result<String>>> {
    let mut s = crate::transport::connect()?;
    let mut line = serde_json::to_string(&Request::Subscribe { kind })?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    Ok(BufReader::new(s).lines())
}

/// Subscribes and yields parsed events.
pub fn subscribe(kind: SubKind) -> Result<impl Iterator<Item = Result<Event>>> {
    Ok(subscribe_raw(kind)?.map(|l| {
        let l = l?;
        serde_json::from_str::<Event>(&l).map_err(|e| anyhow!("bad event: {e}"))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_shapes() {
        let r: Request = serde_json::from_str(r#"{"cmd":"toggle"}"#).unwrap();
        assert_eq!(r, Request::Toggle { anchor: None });
        let s = serde_json::to_string(&Request::Subscribe { kind: SubKind::Bar }).unwrap();
        assert_eq!(s, r#"{"cmd":"subscribe","kind":"bar"}"#);
        let r: Request = serde_json::from_str(r#"{"cmd":"stop"}"#).unwrap();
        assert_eq!(r, Request::Stop { what: None });
        let r: Request =
            serde_json::from_str(r#"{"cmd":"start","what":"screen","geometry":"10,20 300x200"}"#)
                .unwrap();
        assert_eq!(
            r,
            Request::Start {
                what: What::Screen,
                geometry: Some("10,20 300x200".into())
            }
        );
        // Bare legacy mark still parses cleanly.
        let r: Request = serde_json::from_str(r#"{"cmd":"mark"}"#).unwrap();
        assert_eq!(
            r,
            Request::Mark {
                note: None,
                kind: None,
                at: None
            }
        );
        let r: Request =
            serde_json::from_str(r#"{"cmd":"mark","note":"ship it","kind":"decision","at":125.4}"#)
                .unwrap();
        assert_eq!(
            r,
            Request::Mark {
                note: Some("ship it".into()),
                kind: Some(MarkKind::Decision),
                at: Some(125.4),
            }
        );
        let r: Request =
            serde_json::from_str(r#"{"cmd":"brief_finished","dir":"/m","ok":true}"#).unwrap();
        assert_eq!(
            r,
            Request::BriefFinished {
                dir: "/m".into(),
                ok: true,
                error: None
            }
        );
        let r: Request = serde_json::from_str(
            r#"{"cmd":"show","anchor":{"monitor":"DP-2","edge":"bottom","x":2310,"y":1428,"width":2560,"height":1440,"reserved":[0,0,0,24],"center":false}}"#,
        )
        .unwrap();
        assert!(matches!(r, Request::Show { anchor: Some(_) }));

        let r: Request = serde_json::from_str(r#"{"cmd":"copy_text","text":"hello"}"#).unwrap();
        assert_eq!(
            r,
            Request::CopyText {
                text: "hello".into()
            }
        );
        for (json, want) in [
            (r#"{"cmd":"dictate_start"}"#, Request::DictateStart),
            (r#"{"cmd":"dictate_stop"}"#, Request::DictateStop),
            (r#"{"cmd":"dictate_cancel"}"#, Request::DictateCancel),
            (r#"{"cmd":"dictate_toggle"}"#, Request::DictateToggle),
            (
                r#"{"cmd":"dictate_copy","id":"20261229-040000-0001"}"#,
                Request::DictateCopy {
                    id: "20261229-040000-0001".into(),
                },
            ),
            (
                r#"{"cmd":"dictate_paste","id":"20261229-040000-0001"}"#,
                Request::DictatePaste {
                    id: "20261229-040000-0001".into(),
                },
            ),
            (
                r#"{"cmd":"dictate_toggle_history"}"#,
                Request::DictateToggleHistory,
            ),
        ] {
            assert_eq!(serde_json::from_str::<Request>(json).unwrap(), want);
            assert_eq!(serde_json::to_string(&want).unwrap(), json);
        }
    }

    #[test]
    fn event_and_bar_line_shapes() {
        let e = serde_json::to_string(&Event::Hide).unwrap();
        assert_eq!(e, r#"{"event":"hide"}"#);
        let p = Event::PromptMark {
            anchor: None,
            at: 42.0,
        };
        let s = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), p);
        let b = BarLine {
            text: "R 00:01:02".into(),
            class: vec!["recording".into()],
            alt: "recording".into(),
            tooltip: "x".into(),
            elapsed: Some(62),
            levels: vec![0.2, 0.8],
            marks: vec![0.5],
            marks_count: Some(1),
            actions: vec![BarAction {
                id: "mark".into(),
                icon: "flag".into(),
                label: Some("1".into()),
                tooltip: Some("Quick mark".into()),
                cmd: "logbook mark".into(),
                tone: None,
            }],
        };
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<BarLine>(&json).unwrap(), b);
    }

    #[test]
    fn what_names() {
        assert_eq!(What::parse("meeting"), Some(What::Meeting));
        assert_eq!(What::parse("screen"), Some(What::Screen));
        assert_eq!(What::parse("dictation"), None);
    }
}
