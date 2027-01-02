//! `logbook`: the Logbook daemon, CLI and waybar module.

/// Says something on stderr. Unlike `eprintln!` it does not panic when
/// nobody can read it (a closed terminal, a full disk under the log): the
/// daemon must still stop its recorders then.
macro_rules! log {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "logbook: {}", format_args!($($t)*));
    }};
}

mod bar;
mod brief;
mod capture;
#[cfg(target_os = "linux")]
mod cfgwatch;
mod cli;
#[cfg(target_os = "linux")]
mod clipboard;
mod daemon;
mod dnd;
#[cfg(target_os = "macos")]
mod macmic;
mod micwatch;
#[cfg(not(target_os = "linux"))]
mod native;
mod notify;
#[cfg(target_os = "linux")]
mod paste;
mod proc;
#[cfg(target_os = "linux")]
mod pw;
#[cfg(target_os = "linux")]
mod pwcap;
mod queue;
mod screen;
mod stt;
mod transcribe;
#[cfg(target_os = "linux")]
mod voxwatch;
#[cfg(windows)]
mod winmic;

/// Held by tests that point `LOGBOOK_CONFIG_DIR` and `LOGBOOK_RUNTIME_DIR` at
/// their own folders: the environment is the whole process's, and cargo runs
/// tests in parallel.
#[cfg(all(test, target_os = "linux"))]
pub(crate) static TEST_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `logbook list | head` should end quietly. The daemon keeps Rust's
    // ignored SIGPIPE: a drawer or bar that goes away must not kill it.
    #[cfg(unix)]
    if !matches!(args.first().map(String::as_str), Some("daemon")) {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let code = match cli::run(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("logbook: {e:#}");
            1
        }
    };
    std::process::exit(code);
}
