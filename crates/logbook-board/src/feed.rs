//! A program whose output the green room shows as it comes: ffmpeg's frames
//! of the camera, pw-record's samples of the mic. A thread of its own starts
//! it, reads it and reaps it, and [`Feed::stop`] says when it is gone: a
//! reaped child has closed the camera, so the next app can open it.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// How long [`Feed`]'s drop waits. The window is going away: a child the
/// kernel cannot end now gets its parent-death signal in a moment.
const DROP_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct State {
    /// Told to stop: do not start, or end what runs.
    stopping: bool,
    /// The child, which leads its group, until it is about to be reaped.
    group: Option<i32>,
    /// No child is left, and none will start.
    gone: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Feed {
    shared: Arc<Shared>,
}

/// Ends a whole process group, whatever a wrapper script started included.
/// SIGKILL: there is no file to finish, and a program asked nicely may hang
/// on a full pipe with the camera still open.
fn kill(group: i32) {
    // SAFETY: a plain signal, to a group whose leader is not reaped yet.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

impl Feed {
    /// Starts `cmd` and hands `each` its output in pieces of `size` bytes.
    /// `ended` hears why it stopped (its last words, or why it did not
    /// start), but not when it was [`stop`](Feed::stop) that ended it. Both
    /// run on the feed's thread.
    pub fn start(
        mut cmd: Command,
        size: usize,
        mut each: impl FnMut(Vec<u8>) + Send + 'static,
        ended: impl FnOnce(String) + Send + 'static,
    ) -> Feed {
        let shared = Arc::new(Shared::default());
        let ours = shared.clone();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let parent = std::process::id() as i32;
        // SAFETY: only async-signal-safe calls, between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // Sent when the thread that started it ends, and that one
                // stays until the child is reaped.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let spawned = std::thread::Builder::new()
            .name("logbook-feed".into())
            .spawn(move || {
                let said = run(&ours, cmd, size, &mut each);
                let asked = {
                    let mut st = ours.lock();
                    st.gone = true;
                    ours.changed.notify_all();
                    st.stopping
                };
                if !asked {
                    ended(said);
                }
            });
        if spawned.is_err() {
            shared.lock().gone = true;
        }
        Feed { shared }
    }

    /// Ends the child and waits until it is reaped, at most `most`. False
    /// when it is still there: then it may still hold its device.
    pub fn stop(&self, most: Duration) -> bool {
        let mut st = self.shared.lock();
        st.stopping = true;
        if let Some(g) = st.group {
            kill(g);
        }
        let (st, _) = self
            .shared
            .changed
            .wait_timeout_while(st, most, |s| !s.gone)
            .unwrap_or_else(|e| e.into_inner());
        st.gone
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop(DROP_WAIT);
    }
}

/// Runs the child to its end and reaps it. Returns its last words.
fn run(shared: &Shared, mut cmd: Command, size: usize, each: &mut impl FnMut(Vec<u8>)) -> String {
    let mut child: Child = {
        // Started under the lock: a stop comes before it and nothing starts,
        // or after it and finds the group.
        let mut st = shared.lock();
        if st.stopping {
            return String::new();
        }
        match cmd.spawn() {
            Ok(c) => {
                st.group = Some(c.id() as i32);
                c
            }
            Err(e) => {
                let name = cmd.get_program().to_string_lossy().into_owned();
                return format!("cannot run {name}: {e}");
            }
        }
    };
    // Read as it comes: a full pipe would stop the program.
    let words = child.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            let mut kept = vec![];
            let _ = e.by_ref().take(16 * 1024).read_to_end(&mut kept);
            let _ = std::io::copy(&mut e, &mut std::io::sink());
            String::from_utf8_lossy(&kept).into_owned()
        })
    });
    if let Some(mut out) = child.stdout.take() {
        loop {
            let mut piece = vec![0; size];
            // Stopped: what the pipe still holds is not worth the wait.
            if out.read_exact(&mut piece).is_err() || shared.lock().stopping {
                break;
            }
            each(piece);
        }
    }
    let group = child.id() as i32;
    // From here on this thread ends it: once reaped, its number may be
    // another process's.
    shared.lock().group = None;
    kill(group);
    let _ = child.wait();
    words.and_then(|w| w.join().ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    /// What holds `path` open, by looking through /proc.
    fn holders(path: &std::path::Path) -> usize {
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return 0;
        };
        procs
            .flatten()
            .filter_map(|p| std::fs::read_dir(p.path().join("fd")).ok())
            .flat_map(|d| d.flatten())
            .filter(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l == path))
            .count()
    }

    /// Join opens the call once `stop` returns, so by then nothing may have
    /// the camera: not the program, nor what it started, though both ignore
    /// SIGTERM and the program is stuck writing to a pipe nobody reads.
    #[test]
    fn a_stopped_feed_has_let_go_of_its_device() {
        let dev = std::env::temp_dir().join(format!("logbook-feed-{}", std::process::id()));
        std::fs::write(&dev, "").unwrap();
        let (tx, rx) = mpsc::channel();
        let script = format!(
            "trap '' TERM; exec 9<'{}'; sleep 60 & while :; do echo 0123456; done",
            dev.display()
        );
        let feed = Feed::start(
            sh(&script),
            8,
            move |p| {
                let _ = tx.send(p);
                std::thread::sleep(Duration::from_millis(5));
            },
            |_| panic!("a stop is not a failure"),
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap().len(), 8);
        assert!(holders(&dev) >= 2, "the shell and its sleep have it open");
        let t = Instant::now();
        assert!(feed.stop(Duration::from_secs(5)));
        // The program is reaped. What it started was killed with it and
        // takes the kernel a moment, less than Join waits after this.
        while holders(&dev) > 0 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(t.elapsed() < Duration::from_secs(2), "still held");
        // Asked again, and dropped: nothing left to do.
        assert!(feed.stop(Duration::ZERO));
        drop(feed);
        let _ = std::fs::remove_file(&dev);
    }

    #[test]
    fn a_program_that_fails_says_why() {
        let (tx, rx) = mpsc::channel();
        let say = |tx: &mpsc::Sender<String>| {
            let tx = tx.clone();
            move |w| tx.send(w).unwrap()
        };
        let wait = Duration::from_secs(10);
        let _a = Feed::start(sh("echo it is busy >&2; exit 1"), 8, |_| {}, say(&tx));
        assert_eq!(rx.recv_timeout(wait).unwrap().trim(), "it is busy");
        let _b = Feed::start(Command::new("/no/such/ffmpeg"), 8, |_| {}, say(&tx));
        assert!(rx.recv_timeout(wait).unwrap().starts_with("cannot run"));
    }
}
