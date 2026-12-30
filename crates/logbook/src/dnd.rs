//! Do not disturb, through whichever notification daemon runs: Telegraph,
//! else swaync. Elsewhere than Linux, Logbook leaves the system's focus modes
//! alone.

use crate::proc;
use logbook_core::paths;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dnd {
    Telegraph,
    Swaync,
}

impl Dnd {
    pub fn name(self) -> &'static str {
        match self {
            Dnd::Telegraph => "Telegraph",
            Dnd::Swaync => "swaync",
        }
    }

    /// The one that answers, and whether it is on already.
    pub fn find() -> Option<(Dnd, bool)> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        [Dnd::Telegraph, Dnd::Swaync]
            .into_iter()
            .find_map(|b| b.is_on().map(|on| (b, on)))
    }

    /// Whether it is on; `None` when its daemon does not answer.
    pub fn is_on(self) -> Option<bool> {
        match self {
            Dnd::Telegraph => ask("telegraph", &["dnd"]),
            Dnd::Swaync => ask("swaync-client", &["-D", "-sw"]),
        }
    }

    /// Turns it on or off. False when it did not say that it did.
    pub fn set(self, on: bool) -> bool {
        let said = match self {
            Dnd::Telegraph => ask("telegraph", &["dnd", if on { "on" } else { "off" }]),
            Dnd::Swaync => ask("swaync-client", &[if on { "-dn" } else { "-df" }, "-sw"]),
        };
        said == Some(on)
    }
}

fn ask(program: &str, args: &[&str]) -> Option<bool> {
    paths::which(program)?;
    parse(&proc::output(program, args, WAIT)?)
}

/// swaync says `true`, Telegraph `on` or `do not disturb is on`.
fn parse(out: &str) -> Option<bool> {
    match out.split_whitespace().last()? {
        "true" | "on" => Some(true),
        "false" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_what_each_daemon_says() {
        assert_eq!(super::parse("true\n"), Some(true));
        assert_eq!(super::parse("off\n"), Some(false));
        assert_eq!(super::parse("do not disturb is on\n"), Some(true));
        assert_eq!(super::parse(""), None);
        assert_eq!(super::parse("no daemon"), None);
    }
}
