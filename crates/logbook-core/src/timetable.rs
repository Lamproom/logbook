//! Timetable as a sibling: reads its snapshot over the local socket to match
//! a meeting recording against the calendar event running when it started.
//! Only the fields Logbook uses are modeled, so newer Timetable versions parse.

use crate::library::CalendarMeta;
use crate::time;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Attendee {
    pub name: Option<String>,
    pub email: String,
}

impl Attendee {
    /// Human-friendly display label: name when available, else email.
    pub fn display_name(&self) -> String {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.email.trim())
            .to_string()
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct CalEvent {
    pub uid: String,
    pub title: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub location: String,
    pub link: Option<String>,
    pub kind: Option<String>,
    pub own: bool,
    pub away: bool,
    pub organizer: Option<Attendee>,
    pub attendees: Vec<Attendee>,
}

impl CalEvent {
    pub fn is_meeting(&self) -> bool {
        !self.all_day && !self.own && !self.away
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Snapshot {
    pub events: Vec<CalEvent>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
struct Reply {
    ok: bool,
    snapshot: Option<Snapshot>,
}

fn ask(request: &str, timeout: Duration) -> Option<Reply> {
    let path = crate::paths::timetable_socket();
    let mut s = crate::transport::connect_to(&path, Some(timeout)).ok()?;
    s.write_all(request.as_bytes()).ok()?;
    s.write_all(b"\n").ok()?;
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).ok()?;
    serde_json::from_str(&out).ok()
}

/// Fetches Timetable's current snapshot, returning `None` if it is not running
/// or unreachable.
pub fn snapshot() -> Option<Snapshot> {
    ask(r#"{"cmd":"snapshot"}"#, Duration::from_secs(2))?.snapshot
}

/// The event whose meeting `link` is: a recurring one's occurrences share
/// it, so the one running, else the nearest.
fn event_with_link<'a>(events: &'a [CalEvent], link: &str, now: i64) -> Option<&'a CalEvent> {
    events
        .iter()
        .filter(|e| e.link.as_deref() == Some(link))
        .min_by_key(|e| (!(e.start <= now && now < e.end), (e.start - now).abs()))
}

/// Has Timetable join the meeting behind `link`, when it is running and the
/// link is in its agenda: it switches to the meeting workspace, opens the
/// link in the browser profile meetings go to and stops calling for the
/// meeting. False when it did not.
pub fn join(link: &str) -> bool {
    let Some(s) = snapshot() else { return false };
    let Some(e) = event_with_link(&s.events, link, crate::now() as i64) else {
        return false;
    };
    let key = format!("{}@{}", e.uid, e.start);
    let request = serde_json::json!({"cmd": "join", "key": key}).to_string();
    ask(&request, Duration::from_secs(5)).is_some_and(|r| r.ok)
}

/// Matches the calendar meeting active at `at_unix` (Unix seconds).
/// Skips all-day, own-time, and away blocks. Prefers an event running at
/// `at_unix` (closest start), else the nearest event starting within
/// `±window_mins` or ending within `window_mins / 2`.
pub fn match_event(events: &[CalEvent], at_unix: f64, window_mins: u32) -> Option<CalEvent> {
    let t = at_unix.floor() as i64;
    let window = (window_mins as i64) * 60;
    let half = window / 2;

    let running = events
        .iter()
        .filter(|e| e.is_meeting() && e.start <= t && t <= e.end)
        .min_by_key(|e| (t - e.start).abs());
    if let Some(ev) = running {
        return Some(ev.clone());
    }

    events
        .iter()
        .filter(|e| e.is_meeting())
        .filter(|e| (e.start - t).abs() <= window || (e.end <= t && t - e.end <= half))
        .min_by_key(|e| {
            if (e.start - t).abs() <= window {
                (e.start - t).abs()
            } else {
                t - e.end + window
            }
        })
        .cloned()
}

/// Converts a matched Timetable event into persisted `CalendarMeta`.
pub fn to_calendar_meta(ev: &CalEvent) -> CalendarMeta {
    let attendees = ev
        .attendees
        .iter()
        .map(Attendee::display_name)
        .filter(|s| !s.is_empty())
        .collect();
    CalendarMeta {
        provider: "timetable".into(),
        uid: (!ev.uid.is_empty()).then(|| ev.uid.clone()),
        title: ev.title.clone(),
        start: Some(time::iso8601(ev.start as f64)),
        end: Some(time::iso8601(ev.end as f64)),
        platform: ev.kind.clone(),
        link: ev.link.clone(),
        location: (!ev.location.is_empty()).then(|| ev.location.clone()),
        organizer: ev
            .organizer
            .as_ref()
            .map(Attendee::display_name)
            .filter(|s| !s.is_empty()),
        attendees,
    }
}

/// Compact one-line summary for the drawer (`10:00-10:45 · 4 people`).
pub fn summary_line(ev: &CalEvent) -> String {
    let sl = time::local(ev.start as f64);
    let el = time::local(ev.end as f64);
    let range = format!("{:02}:{:02}-{:02}:{:02}", sl.hour, sl.min, el.hour, el.min);
    match ev.attendees.len() {
        0 => range,
        1 => format!("{range} \u{b7} 1 person"),
        n => format!("{range} \u{b7} {n} people"),
    }
}

/// Compact summary from persisted `CalendarMeta`.
pub fn summary_from_meta(cal: &CalendarMeta) -> String {
    let mut parts = vec![];
    if let (Some(s), Some(e)) = (
        cal.start.as_deref().and_then(time::rfc3339),
        cal.end.as_deref().and_then(time::rfc3339),
    ) {
        let sl = time::local(s);
        let el = time::local(e);
        parts.push(format!(
            "{:02}:{:02}-{:02}:{:02}",
            sl.hour, sl.min, el.hour, el.min
        ));
    }
    match cal.attendees.len() {
        0 => {}
        1 => parts.push("1 person".into()),
        n => parts.push(format!("{n} people")),
    }
    parts.join(" \u{b7} ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(uid: &str, title: &str, start: i64, end: i64) -> CalEvent {
        CalEvent {
            uid: uid.into(),
            title: title.into(),
            start,
            end,
            ..Default::default()
        }
    }

    #[test]
    fn matches_running_then_window_and_skips_non_meetings() {
        let base = 1_798_000_000i64;
        let mut own = ev("own", "Focus", base - 60, base + 3600);
        own.own = true;
        let mut away = ev("away", "PTO", base - 60, base + 3600);
        away.away = true;
        let mut all_day = ev("ad", "Holiday", base - 3600, base + 80000);
        all_day.all_day = true;
        let soon = ev("soon", "Standup", base + 600, base + 2400);
        let far = ev("far", "Later", base + 7200, base + 10800);

        let all = vec![own, away, all_day, soon.clone(), far.clone()];
        assert_eq!(
            match_event(&all, base as f64, 15).map(|e| e.uid),
            Some("soon".into())
        );

        let mut running = ev("run", "Sync", base - 300, base + 1500);
        running.attendees = vec![
            Attendee {
                name: Some("Alice".into()),
                email: "alice@example.com".into(),
            },
            Attendee {
                name: None,
                email: "bob@example.com".into(),
            },
        ];
        let mut all2 = all;
        all2.push(running);
        let m = match_event(&all2, base as f64, 15).unwrap();
        assert_eq!(m.uid, "run");
        let meta = to_calendar_meta(&m);
        assert_eq!(meta.attendees, vec!["Alice", "bob@example.com"]);
        assert!(summary_line(&m).contains("2 people"));
    }

    #[test]
    fn a_shared_link_is_the_occurrence_you_are_joining() {
        let zoom = Some("https://zoom.us/j/1".to_string());
        let at = |uid: &str, start: i64| CalEvent {
            link: zoom.clone(),
            ..ev(uid, "Standup", start, start + 1800)
        };
        let other = ev("x", "Other", 86_400, 90_000);
        let all = [at("mon", 0), other, at("tue", 86_400), at("wed", 172_800)];
        let pick = |now| event_with_link(&all, "https://zoom.us/j/1", now).map(|e| &*e.uid);
        assert_eq!(pick(86_100), Some("tue"));
        assert_eq!(pick(87_900), Some("tue"));
        assert!(event_with_link(&all, "https://zoom.us/j/2", 0).is_none());
    }

    #[test]
    fn parses_legacy_snapshot_without_attendees() {
        let raw = r#"{"ok":true,"snapshot":{"events":[{"uid":"u1","title":"Demo","start":100,"end":200,"kind":"zoom"}]}}"#;
        let r: Reply = serde_json::from_str(raw).unwrap();
        let ev = &r.snapshot.unwrap().events[0];
        assert_eq!(ev.title, "Demo");
        assert_eq!(ev.kind.as_deref(), Some("zoom"));
        assert!(ev.attendees.is_empty());
        assert!(ev.organizer.is_none());
    }
}
