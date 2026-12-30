//! The green room: what it was asked for, which camera it shows and what
//! Points, Coupler and ffmpeg say. The window and its children are the
//! drawer program's (`logbook-board --greenroom`).

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// What `logbook greenroom` was given. The command and the window read the
/// same arguments with [`Opts::parse`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Opts {
    pub meeting: Option<String>,
    /// Checked by [`join_url`].
    pub join_url: Option<String>,
    pub device: Option<String>,
}

impl Opts {
    /// Every flag takes a value, `--flag value` or `--flag=value`. The value
    /// is whatever comes next: a meeting's title may start with a dash.
    pub fn parse(args: &[String]) -> Result<Opts, String> {
        let mut out = Opts::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let (name, inline) = match a.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (a.as_str(), None),
            };
            if !matches!(name, "--meeting" | "--join-url" | "--device") {
                return Err(format!("`logbook greenroom` does not take `{name}`"));
            }
            let v = inline
                .or_else(|| it.next().cloned())
                .ok_or_else(|| format!("`{name}` needs a value"))?;
            match name {
                "--meeting" => {
                    out.meeting = Some(v.trim().to_string()).filter(|t| !t.is_empty());
                }
                "--join-url" => out.join_url = Some(join_url(&v)?),
                _ => out.device = Some(v).filter(|d| !d.trim().is_empty()),
            }
        }
        Ok(out)
    }
}

/// A link Join may open: `http://` or `https://`, a host, and nothing a
/// program could read as more than one argument. An opener would run or read
/// other schemes (`file:`, `javascript:`, an app's own). The error never
/// quotes the link: a meeting's carries its password.
pub fn join_url(s: &str) -> Result<String, String> {
    let s = s.trim();
    let rest = ["https://", "http://"].iter().find_map(|p| {
        s.get(..p.len())
            .filter(|h| h.eq_ignore_ascii_case(p))
            .map(|_| &s[p.len()..])
    });
    let Some(rest) = rest else {
        return Err("`--join-url` takes an https:// or http:// link".into());
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    if host.is_empty() || host.starts_with(':') {
        return Err("`--join-url` has no host".into());
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("`--join-url` has a space or a control character in it".into());
    }
    Ok(s.to_string())
}

/// The camera to show when none was named: the lowest-numbered device that
/// is its hardware's first node. A camera's later nodes (`index` above 0)
/// carry metadata, not pictures.
fn first_camera(nodes: impl IntoIterator<Item = (String, u32)>) -> Option<String> {
    nodes
        .into_iter()
        .filter(|(_, index)| *index == 0)
        .filter_map(|(name, _)| Some((name.strip_prefix("video")?.parse::<u32>().ok()?, name)))
        .min()
        .map(|(_, name)| name)
}

/// The first camera Linux lists.
pub fn find_camera() -> Option<PathBuf> {
    let nodes = std::fs::read_dir("/sys/class/video4linux").ok()?;
    let nodes = nodes.flatten().map(|e| {
        let index = std::fs::read_to_string(e.path().join("index"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        (e.file_name().to_string_lossy().into_owned(), index)
    });
    first_camera(nodes).map(|n| Path::new("/dev").join(n))
}

/// Why there is no picture, from what ffmpeg said last.
pub fn camera_problem(stderr: &str) -> String {
    let has = |s: &str| stderr.contains(s);
    if has("Device or resource busy") {
        "The camera is busy: another app is using it.".into()
    } else if has("Permission denied") {
        "The camera may not be opened: permission denied.".into()
    } else if has("No such file or directory") || has("No such device") {
        "The camera is not there (any more).".into()
    } else if has("Inappropriate ioctl") || has("Not a video capture device") {
        "That device is not a camera.".into()
    } else {
        match stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
            Some(l) => format!("The camera stopped: {}", crate::text::clip(l, 160)),
            None => "The camera stopped sending pictures.".into(),
        }
    }
}

/// Whether the default input is muted, from `points ls --json`.
pub fn mic_muted(json: &str) -> Option<bool> {
    #[derive(Deserialize)]
    struct Ls {
        inputs: Vec<Input>,
    }
    #[derive(Deserialize)]
    struct Input {
        #[serde(default)]
        default: bool,
        muted: bool,
    }
    let ls: Ls = serde_json::from_str(json).ok()?;
    ls.inputs.iter().find(|i| i.default).map(|i| i.muted)
}

/// The key lights, from `coupler status --json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct Lights {
    pub configured: u32,
    pub reachable: u32,
    pub on: bool,
}

/// `None` when Coupler has no lights to turn on.
pub fn lights(json: &str) -> Option<Lights> {
    #[derive(Deserialize)]
    struct Status {
        lights: Lights,
    }
    serde_json::from_str::<Status>(json)
        .ok()
        .map(|s| s.lights)
        .filter(|l| l.configured > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Opts, String> {
        Opts::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_title_from_an_invitation_is_never_an_option() {
        let o = parse(&[
            "--meeting",
            "--device=/dev/evil",
            "--join-url=https://zoom.us/j/1?pwd=a=b",
            "--device",
            "/dev/video2",
        ])
        .unwrap();
        assert_eq!(o.meeting.as_deref(), Some("--device=/dev/evil"));
        assert_eq!(o.join_url.as_deref(), Some("https://zoom.us/j/1?pwd=a=b"));
        assert_eq!(o.device.as_deref(), Some("/dev/video2"));
        assert!(parse(&["--meeting"]).is_err());
        assert!(parse(&["--mute"]).is_err());
        assert!(parse(&["extra"]).is_err());
    }

    #[test]
    fn join_opens_web_links_only() {
        for ok in ["https://meet.google.com/abc", "HTTP://example.com"] {
            assert_eq!(join_url(ok).as_deref(), Ok(ok));
        }
        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "zoommtg://zoom.us/join?confno=1",
            "--version",
            "https://",
            "https:///x",
            "https://user@/x",
            "https://example.com/a b",
            "https://example.com/a\nb",
        ] {
            assert!(join_url(bad).is_err(), "{bad:?}");
        }
        let e = join_url("ftp://example.com/?pwd=secret").unwrap_err();
        assert!(!e.contains("secret"));
    }

    #[test]
    fn a_cameras_metadata_node_is_not_a_camera() {
        let pick = |n: &[(&str, u32)]| first_camera(n.iter().map(|(s, i)| (s.to_string(), *i)));
        // One Cam Link 4K, as this kernel lists it.
        assert_eq!(
            pick(&[("video1", 1), ("video0", 0)]).as_deref(),
            Some("video0")
        );
        assert_eq!(
            pick(&[("video10", 0), ("video1", 1), ("video2", 0)]).as_deref(),
            Some("video2")
        );
        assert_eq!(pick(&[("video1", 1)]), None);
    }

    #[test]
    fn reads_points_and_coupler() {
        let ls = r#"{"apps":[],"inputs":[
            {"default":false,"muted":false,"name":"a"},
            {"default":true,"muted":true,"name":"b","volume":0.6}]}"#;
        assert_eq!(mic_muted(ls), Some(true));
        assert_eq!(mic_muted(r#"{"inputs":[]}"#), None);
        let st =
            r#"{"level":"quiet","lights":{"configured":2,"reachable":1,"on":true,"preset":null}}"#;
        assert_eq!(
            lights(st),
            Some(Lights {
                configured: 2,
                reachable: 1,
                on: true
            })
        );
        assert_eq!(lights(r#"{"lights":{"configured":0}}"#), None);
        assert_eq!(lights("no daemon"), None);
    }
}
