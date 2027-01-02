# Logbook design

Logbook is one lamp in the bar (Gantry or waybar) for everything that listens to the mic: meeting
recordings, screen captures, voxtype dictation, and any other app with a
capture stream open. Behind the lamp sits a drawer with the live recording,
the recordings on disk and their transcripts, and voxtype's history of your
dictation.

It replaces three scripts and three bar icons from my dot-files:
`meeting-record.sh`, `screen-record.sh` and `voxtype-status.sh`.

## Goals

1. **The lamp tells the truth.** It is dark only when nothing has a mic open,
   and shows a question mark when it cannot know.
   A recording that the bar says is stopped is stopped.
2. **Stop really stops.** The daemon owns every recorder it starts and ends
   the whole process group on stop, on its own exit and on its own crash.
3. **No stale state.** Live state sits in `$XDG_RUNTIME_DIR`, which a reboot
   clears. A daemon that finds live state from a crashed daemon cleans it up.
4. **Transcripts arrive on their own.** A stopped meeting queues its
   transcript, which waits its turn behind heavy builds in Switchyard.
5. **No polling.** PipeWire, voxtype's state file, the config file and the
   recorders report their own changes. The clock ticks once a second only
   while something records, and Switchyard is asked only while it holds a
   transcript. (Windows and macOS look at the config file's time every 2
   seconds.) The drawer is sent a snapshot only when something in it changed.
6. **What was said stays private.** The daemon and the transcribe worker run
   with umask 077, so meetings, captures, transcripts and logs are readable
   by the user alone. Nothing of a recording goes in `/tmp`.

## Non-goals

- Editing audio or video. Logbook records, normalizes a capture's loudness,
  and hands files to whatever opens them.
- Its own speech model. STT is pluggable under `[stt]` (`whisper-cli`, a custom
  command, an OpenAI-compatible HTTP `/v1/audio/transcriptions` endpoint, or
  `voxtype`).
- X11 or compositors without wlr-layer-shell. The drawer then opens as a
  plain window; nothing else is tested there.

## Architecture

```
logbook daemon ──owns──> native PipeWire stream (one per 15 minute chunk; LOGBOOK_CAPTURE_CMD for tests)
      │         ──owns──> wf-recorder, ffmpeg (loudness pass)
      │         ──owns──> lowprio logbook transcribe <dir>   (no Switchyard)
      │         ──run───> Switchyard task logbook-transcribe  (with Switchyard)
      │ <─registry── PipeWire (capture streams and their links)
      │ <─inotify─── $XDG_RUNTIME_DIR/voxtype/state, pidfd on voxtype's pid
      │ <─inotify─── $XDG_DATA_HOME/voxtype/history (day files only)
      │ <─inotify─── ~/.config/logbook/config.toml (and what it links to)
      │ ──run───> voxtype history list --json   (short helper, off the lock)
      │
      ├── socket ──> logbook bar        (waybar custom module, JSON lines)
      ├── socket ──> logbook-board      (GTK4 layer-shell drawer)
      └── socket <── logbook CLI, logbook transcribe (progress reports)

logbook greenroom ──becomes──> logbook-board --greenroom (no daemon needed)
                                 ──owns──> ffmpeg (camera), pw-record (level)
                                 ──runs──> points, coupler, xdg-open
                                 ──socket──> Timetable (Join)
```

Crates:

| Crate | What |
|---|---|
| [`bar-anchor`](https://github.com/Lamproom/bar-anchor) | Anchoring and panel placement, shared by the waybar apps and pinned by tag in the root `Cargo.toml`. |
| `logbook-core` | Paths, config, model, socket protocol, recordings on disk, the transcript plan, the 16 kHz resampler, and the WAV, MP4, PipeWire-graph, voxtype and Switchyard parsers. No processes, no PipeWire, no GTK. |
| `logbook` | The daemon, the CLI, the waybar module and the transcribe worker. |
| `logbook-board` | The drawer, and the green room's window. |

## Process ownership

Every child the daemon starts goes through `proc::spawn`:

- **Its own process group** (`setpgid(0, 0)`), so stop signals `-pgid` and
  reaches everything the child started. The old meeting script signalled a
  group that did not exist and left its chunk loop recording.
- **A parent-death signal** (`PR_SET_PDEATHSIG`): SIGINT for recorders, so a
  WAV or MP4 gets closed, SIGTERM for the rest. The kernel sends it when the
  thread that forked the child exits, so every child is forked on one owner
  thread that lives as long as the daemon.
- **A clean signal state.** The daemon blocks SIGTERM, SIGINT and SIGHUP in
  every thread so one thread can `sigwait` for them. A blocked mask survives
  exec, so each child unblocks them and resets their handlers before exec.
  Without that, subprocess recorders ignore the SIGINT that asks them to finish their file.

Stopping a child sends the stop signal to the group, waits (3 seconds for
command recorders, 10 for wf-recorder, which writes the MP4 index on exit), then
SIGKILLs whatever is left in the group.

macOS has process groups but no parent-death signal, so there a child of a
daemon that died is ended by the next daemon from `live.json`. Windows has
neither: each child goes in a job object with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so stop ends the job and so does the
daemon exiting however it exits (the kernel closes its handles). A windowless
child has no signal to catch, so a stop there ends the job at once. A direct
transcript's job runs at below normal priority, the Windows stand-in for
`lowprio` and `nice`.

A recording is over when its recorder has exited. Until then a stopping
meeting stays in the state with `stopping: true`, the lamp stays red and
`live.json` keeps the group. Only then, in one step, is its transcript queued
and saved and the meeting dropped from `live.json`, so one of the two has it
whenever the daemon dies. A chunk's old recorder stays in the list of ours
and in `live.json` until it has closed its file.

On SIGTERM, SIGINT or SIGHUP (on Windows a console close, logoff or
shutdown event) the daemon stops its recorders (and waits up to 12 seconds
for any another thread is starting or stopping), queues the meeting it was
recording, ends loudness passes and removes their half-written copies, gives
back do not disturb, saves the transcript queue, removes `live.json` and the
socket, and exits. It does so whether or not anybody can read its log. A
daemon killed with SIGKILL leaves `live.json` behind; its
recorders still die from the parent-death signal. The next daemon reads
`live.json`, ends any group that is still alive, turns do not disturb off if
the dead daemon had turned it on, and queues the meeting it was recording,
before it removes the file. `live.json` has the start time of each group's
leader (`began`), so a pid the system has given to another program since is
left alone. A recording the crash cut off is a notification and a problem in
the drawer: whoever was in the meeting may think it still records.

Recorders are started off the state lock: opening a device can take seconds
on Windows and macOS. One that has not opened after 10 seconds is left to
itself and closed if it opens after all.

Installing over a running program makes Linux call it
`/path/logbook (deleted)`; the daemon and the bar start what is at the path.
A drawer whose program was replaced quits when its daemon goes, so the next
open starts the new one. `logbook restart` does it all at once: it restarts
the user service when that runs the daemon, else ends the daemon and starts
the installed one. It refuses while anything records, saves or dictates. Every way the drawer leaves (that, SIGTERM or
SIGINT) gives Hyprland's mouse binds back first (`Drawer::quit`).

## Recordings

### Meetings

On Linux, meeting and dictation audio are captured natively in-process through
a PipeWire `StreamRc` (`pwcap.rs`), requesting 16 kHz mono 16-bit PCM (with
`pcm::Mono16k` resampling if the graph negotiates another format) and setting
`target.object` when `meeting.source` is configured. The stream runs on a
dedicated thread without `RT_PROCESS`, so disk writes stay off PipeWire's
realtime clock. Setting `LOGBOOK_CAPTURE_CMD` overrides this with an external
recorder for isolated tests. Audio goes into
`<meeting.dir>/<YYYY-MM-DD_HH-MM-SS>/chunk-NNN-HHMMSS.wav`, a new chunk every
`meeting.chunk` seconds (900). The next chunk starts before the previous one
is stopped, so no audio falls between them. This is the layout
`meeting-record.sh` used, so its folders list and transcribe too.

A capture stream that exits on its own gets replaced by the next chunk. One that
dies within 3 seconds of starting is tried again after 1, 2 and 4 seconds,
with a problem in the drawer, so PipeWire restarting does not end a meeting.
A fourth failure in a row does, with a "Meeting recording failed"
notification. A next chunk that cannot start while the one before still
records ends nothing: the old one records on, and the next is tried after the
same growing waits. A recorder that runs while its chunk has not grown for 5
seconds is a problem and a notification too. A meeting without half a second
of audio is not queued and not called saved.

The input is the one set when the meeting started; a config saved meanwhile
does not move it to another mic. Two meetings never share a folder: when the
second's name is taken, the next one is used.

Windows and macOS record through cpal (WASAPI, Core Audio), behind the same
`Recorder` trait. One
thread per chunk owns the input stream of `meeting.source` (a device name;
empty is the default input), opened only by a meeting start or the next
chunk of one and closed when the chunk stops. The device's own rate and
channels are averaged down to 16 kHz mono 16-bit (`logbook_core::pcm`), so
the chunks match Linux's. The header's sizes are written when the chunk
closes; a daemon that dies mid-chunk leaves them at zero, which the WAV
reader takes as "to the end of the file". An overrun or a default input that
moved loses a moment and goes on. A device that goes away ends the
chunk, and the ticker starts the next one as it does for a dropped PipeWire stream.

**Marks.** `logbook mark [--kind K] [--at S] [NOTE...]` stores seconds of
the meeting's audio so far (plus optional `kind`: `mark`, `decision`, `action`,
`question`, or `quote`, and optional `note`) in the folder's `marks.json`
(`[{"id":"m1","at":1872.4,"created_at":"...","kind":"decision","note":"check KMS"}]`),
so a suspend, a clock step or a gap between recorders does not move it. Older
`{"at": 1872.4}` objects and float arrays continue to load. `logbook mark --prompt`
freezes the current audio offset and asks `logbook-board` to open the anchored
quick-note popover.

**Meeting metadata, transcript v2, and briefs.** When a meeting starts and
`timetable.enabled` is true, Logbook queries Timetable's local socket off the
state lock for the overlapping event and saves `meta.json` (`title`,
`started_at`, `ended_at`, `source`, and `calendar` with provider, uid, start,
end, platform, link, organizer, and attendees). `logbook transcribe` writes
`transcript.md` using schema `logbook.transcript.v2` (YAML frontmatter, a
`## Mark Index` table, and HTML-comment-fenced `HUMAN ASIDE` / `HUMAN MARK`
blocks under `## Raw Transcript`), strips voxtype stdout preamble lines, and
caches raw segment outputs in `segments.json` so editing a mark or title
re-renders `transcript.md` without re-running ASR. Everything that changes
`meta.json` in the daemon reads and writes it under one lock, so a title typed
while Timetable answers is kept. `transcribe.post_command`
optionally runs after `transcript.md` is written, receiving the meeting folder
as its last argument.

`logbook brief <dir>` runs independently of `transcript.md` (preserving the raw
transcript byte-for-byte), invokes `brief.command` with a strict JSON prompt
on stdin, writes `brief.json` and `brief.md` (summary, decisions, open
questions, candidate Waybill follow-ups, and optional sync-note append
candidate matched by `brief.sync_notes` globs), and never runs `waybill add` or
appends to sync notes without explicit opt-in (`followups --apply`,
`sync-append`, or `auto_append = true`). A follow-up added to Waybill is
marked `applied` in `brief.json` at once, and neither a second `--apply` nor a
new brief adds it again. `sync-append` writes through a symlink to the note it
names, keeps the note's mode, and leaves a file it cannot read as text alone.

### Screen

The CLI asks for a region honoring `screen.picker` (`auto`, `lineside`, or
`slurp`; the drawer closes first). `auto` prefers
[Lineside](https://github.com/Lamproom/lineside)'s `lineside pick` when it is on
`PATH`, else `slurp`. Both print `X,Y WxH`. Then the daemon runs the recorder
selected by `screen.backend` (`auto`, `gpu-screen-recorder`, `wf-recorder`, or
`ffmpeg`):

- `gpu-screen-recorder` (preferred on Linux under `auto`): `-w WxH+X+Y` with
  `-a default_output` for `screen.audio = "monitor"`, omitted for `"none"`,
  or `-a device:<name>` otherwise, and `-o <path>`.
- `wf-recorder`: `-y -g <region> [--audio=<source>] -f <path>`.
  `screen.audio = "monitor"` uses the native PipeWire `default.audio.sink`
  monitor, falling back to `pactl get-default-sink` only when metadata has not
  reported a sink and `pactl` is installed.
- `ffmpeg`: cross-platform fallback (`gdigrab` on Windows, `avfoundation` on
  macOS).

Once the recorder has exited the lamp turns amber while `ffmpeg -af loudnorm
-c:v copy` writes a normalized copy, which replaces the capture when it worked.
If `ffmpeg` is not installed, the loudness pass is skipped cleanly and the
capture stays as recorded. ffmpeg gets a minute plus the capture's length; the
capture stays as recorded when it fails. A capture without a playable length
in its MP4 header, or no file, is "Screen recording failed", not a saved one,
and gets no loudness pass. A recorder that ended by itself is said to have. The snapshot lists captures in the
pass as `saving`, and the next capture can record meanwhile.

**Screen marks and frames.** `logbook mark` while a screen capture records
saves a mark to `<stem>.marks.json` beside the capture (seconds since start).
If a meeting and a screen capture record together, a bare `logbook mark`
records the mark in both. `logbook frame [recording|latest] [--at MM:SS]
[--json]` extracts a single PNG frame via `ffmpeg` into a private `0600` file
under `$XDG_RUNTIME_DIR/logbook` (never `/tmp`), hands it to
`lineside add FILE --app logbook --what '<stem> at MM:SS' --from
logbook:<file>@<seconds>`, and deletes the temp PNG on exit. When `--at` is
omitted it defaults to `00:00`. Screen rows in the drawer have a `Frame`
button that opens an inline picker offering the capture's marks, `Start`,
`Mid` (when at least 2 seconds long), and a custom `MM:SS` entry.

### Do not disturb

While a meeting (`meeting.dnd`) or screen capture (`screen.dnd`) records,
Logbook turns do not disturb on, if it was off, and off again when the last
such recording ends. It asks Telegraph (`telegraph dnd`), and swaync
(`swaync-client -D`) when Telegraph does not answer. The one it was turned on
in is remembered, in `live.json` too (`dnd_via`), and is the one it is turned
off in. One that does not answer then is asked again every 10 seconds, 6
times. Do not disturb that was already on is left alone. Without either
nothing happens, and `logbook doctor` says so.

### The library

The recordings list is a scan of `meeting.dir` (folders named by start time
that hold chunks) and `screen.dir` (`recording-YYYYmmdd-HHMMSS.mp4`), newest
first, at most `drawer.recent`; other files there do not count. Lengths come from the WAV headers (or the file size, while
the chunk header size is still zero) and the MP4 `moov/mvhd` box. A
meeting's transcript is `transcript.md`, or the old scripts'
`transcript.txt`. The daemon scans at start, after a recording or transcript
ends, and when the drawer opens.

## Transcripts

A stopped meeting is queued when `meeting.transcribe` is on. The queue lives
in `~/.local/state/logbook/queue.json` and survives a reboot. One transcript
runs at a time. A job whose folder is not there at start (a drive not mounted
yet) is kept as failed, to retry; a queue file that cannot be read is set
aside as `queue.json.bad`. The meeting being recorded cannot be queued.

A job fails only on something that says it failed (`queue.rs`):

- Switchyard answering "already building" (the last transcript's task ends a
  moment after its worker reports, or a worker from before a restart still
  runs) puts the job back, to ask again in 3 seconds. One that does not
  answer is asked again in 30.
- Ten looks in a row without an answer fail the job, and so does a task seen
  idle after it was seen busy, or idle four times, with no transcript written
  since the job was queued. Written means both `transcript.md` and
  `segments.json`: a new title or mark writes the first again from the words
  already there.
- A worker's `finished ok` ends its job whatever the job was thought to be
  doing, and a waiting or failed job whose transcript was written after it
  was queued is dropped on the next scan.

Job folders are compared as places, not strings: a symlinked `meeting.dir`
(or Windows' `\\?\` prefix) is the same meeting.

`transcribe.runner`:

- `auto`: Switchyard when its socket answers and it has the task
  `transcribe.task`, else direct.
- `switchyard`: `{"cmd":"run","id":"logbook-transcribe","params":{"dir":...}}`.
  The task is heavy, so it waits for the main line behind builds and runs
  with Switchyard's memory cap. `logbook setup` writes the task to
  `~/.config/switchyard/tasks.d/logbook.toml`. Its step has the folder in
  single quotes (PowerShell's on Windows), and the daemon escapes a quote in
  the folder's name to match.
- `direct`: `<transcribe.wrap> logbook transcribe <dir>` (`lowprio` by
  default, `nice -n 19` when the wrapper is missing) as an owned child, with
  its output in `~/.local/state/logbook/transcribe.log`.

`logbook transcribe <dir>` is the worker either way:

0. Locks the meeting (`flock` on its folder), so a run from a terminal and
   the queue's never write one transcript together. The one that waited takes
   the other's transcript when there is one.
1. Lists the chunks and their lengths, reads `marks.json`.
2. Plans pieces: each chunk is cut at the marks inside it. A mark within 1.5
   seconds of a chunk's edge moves onto the edge. Marks after the last word
   still get their heading.
3. Runs `transcribe.command` on each piece, reporting `progress` to the
   daemon. A cut piece is `.cut.wav` in the meeting's folder, mode 0600, with
   a clean header, and so is a whole chunk whose recorder never wrote its
   sizes: other WAV readers take that for silence.
4. Writes `transcript.md` (through a temporary file) and reports `finished`.

```markdown
# Meeting · Wed 11 Nov 2026 10:02

52 min · 4 chunks · 2 marks · voxtype

What was said, one paragraph per line the transcriber printed.

## Mark 1 · 00:31:12

What was said after the mark.
```

While Switchyard holds a transcript, the daemon asks its snapshot every 3
seconds for the task's phase and what it waits behind ("det33 build"). A task
that ends without the worker reporting (out of memory, killed) fails the
job with Switchyard's message. A direct run that exits without reporting
fails with its exit status.

## Who has the mic

A PipeWire thread follows the registry: nodes, links and clients. A user of
the mic is a `Stream/Input/Audio` node, or one with no class (a JACK client),
without `stream.monitor = true` (peak meters), linked from an `Audio/Source*` or `Audio/Duplex` node. A stream
linked from a sink's monitor (wf-recorder, a visualizer) is not on the mic,
and neither are the session manager's own (`Stream/Input/Audio/Internal`, an
interface's inputs being split).
Capture streams are bound for their info, which names the process behind a
pipewire-pulse stream (`application.process.binary`, `application.process.id`).
A native client's process is its `pipewire.sec.pid`, which it cannot change.

- A stream whose pid is the daemon itself (native PipeWire capture) or one of
  Logbook's child recorders is **ours**.
- A stream from voxtype (its binary, or its name when it has none) is
  **dictation** while voxtype's state says it listens or types, and for a
  second around that. Held longer, as in voxtype's meeting mode, it is an app
  like any other.
- Everything else is another app, shown by binary (`chrome`, `zoom`).
  `mic.ignore` hides programs by binary or app name.

When PipeWire is not answering, or `mic.watch` is off, the lamp only knows
Logbook's own recordings. It is then `unknown` instead of `off`, and `logbook
status`, the tooltip and the drawer say which of the two it is
(`mic_unwatched` in the snapshot). The thread reconnects
with backoff.

Windows and macOS say which apps hold a microphone, not through which
stream. On Windows the daemon reads the microphone consent store under
`HKCU\Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone`
(what Settings, Privacy, Microphone lists): a record with a start time and a
zero stop time is an app recording now. Desktop programs are named by their
`.exe`, Store apps by their package. `RegNotifyChangeKeyValue` wakes the
watch on a change. On macOS (14 and newer) Core Audio's process objects say
which processes run input; listeners on the process list and on each
process's input flag wake the watch, and a helper inside an app counts as
the app (`Google Chrome Helper` is `Google Chrome`). On both, the daemon
records in its own process, so its own entry is **ours**.

## Dictation

Logbook owns dictation when `[stt].backend` resolves to `cmd` or `http`, and
delegates to `voxtype` when it resolves to `voxtype`.

- `auto`: `http` when `stt.url` is set, else custom `stt.command`, else
  `whisper-cli` on `PATH` with `stt.model` present, else `voxtype` if alive or
  on `PATH`, else unavailable.
- Runtime state is written atomically to `$XDG_RUNTIME_DIR/logbook/dictation-state`
  (`idle`, `recording`, `transcribing`) for key-release wrappers.
- Recording uses `capture::start` (native PipeWire stream on Linux, `cpal` on Windows and
  macOS) capped at `dictate.max_secs`.
- Delivery copies text to the daemon's native Wayland clipboard
  (`ext-data-control-v1`, falling back to `wlr-data-control-v1`, then
  `wl-copy`) and, when `dictate.delivery = "paste"` on Linux, emits a native
  `zwp-virtual-keyboard-v1` paste chord (`Ctrl+Shift+V` for
  `dictate.terminal_classes`, `Ctrl+V` otherwise, falling back to `wtype`).
- Native history appends JSON lines to
  `~/.local/share/logbook/dictation-history.jsonl` (mode `0600`) when
  `dictate.history` is enabled and not paused. Entries older than
  `dictate.retention_days` are dropped from it (0, the default, keeps them).
- What is dictated is offered to the clipboard as a secret
  (`x-kde-passwordManagerHint`), so clipboard histories leave it out. Copying
  an old dictation or a transcript is an ordinary copy.
- An HTTP backend's error is reported as one; it is never typed as if it had
  been said.

Desktop notifications on Linux call `org.freedesktop.Notifications.Notify` over
D-Bus (`zbus`), falling back to `notify-send` only if D-Bus fails.

When `voxtype` is the active backend, Logbook still watches
`$XDG_RUNTIME_DIR/voxtype/state` and `pid` with inotify and pidfd, and reads
history through `voxtype history list --json`.

### History

With Logbook's own dictation the history is the file above. With voxtype it
is voxtype's:

voxtype 1.3 keeps every dictation, failed and cancelled ones too, as one
JSON line in `$XDG_DATA_HOME/voxtype/history/YYYY-MM-DD.jsonl` (gzipped
after a week, pruned after `history.retention_days`). voxtype is the
backend: the daemon reads `voxtype history list --json -n <drawer.recent>`,
never the day files, and the drawer changes history only through
`voxtype history` commands. voxtype's privacy controls (pause, disable) and
its file format stay voxtype's.

The daemon asks again at start, when the drawer opens, on `rescan`, and
when the history folder changes. It watches the folder with inotify for a
day file written (`IN_CLOSE_WRITE`), replaced (a correction or delete
rewrites the whole day through a temporary file) or removed, and waits for
200 ms of quiet before asking. The `.lock` every `voxtype history` command
takes, Logbook's own reads included, is not a change, so a read never wakes
the watch. Until voxtype makes the folder, the nearest folder above it is
watched for it to appear. One read runs at a time, so a slow one never lands
after a newer one.

`history` in the snapshot holds `known` (voxtype answered; false without
voxtype or before 1.3), `enabled`, `paused`, `retention_days`, `count` and
the newest `entries`: `id`, `started`, `length`, `text` (the user's
correction, else what was typed, else what the engine heard, as `voxtype
history copy` picks), `corrected`, `app`, `outcome` and `error`. `logbook
status --json` prints the snapshot without `entries`, since scripts and bug
reports take it; `logbook dictate history [--json]` prints them.

The Dictations tab:

| What | Runs |
|---|---|
| Copy | `voxtype history copy <id>` |
| Type it again | closes the drawer, then `voxtype history paste <id> --delay-ms 350` |
| Turn on, Pause, Resume | `voxtype history enable`, `pause`, `resume`, then `rescan` |
| Search and correct | closes the drawer, then `voxtype history view` |

Turn on, Pause and Resume write voxtype's config, not the day files, so the
drawer asks for a `rescan` when the command ends.

## The bar

`logbook bar` subscribes and prints one JSON line per change:

| Lamp | When | Text | Class |
|---|---|---|---|
| recording | a meeting or screen capture records | `bar.icon_rec` and `hh:mm:ss` | `recording`, then `meeting` and/or `screen` |
| dictating | Logbook or voxtype listens | `bar.icon_dictate listening` | `dictating` |
| processing | a loudness pass, or a dictation being typed | `bar.icon_busy saving` / `typing` | `processing` |
| transcribing | a transcript runs or waits | `bar.icon_busy 2/3` or `queued` | `transcribing` |
| mic | another app has the mic | `bar.icon_mic chrome` | `mic` |
| unknown | who has the mic is not known (above) | `bar.icon_off ?` | `unknown` |
| off | nothing listens | `bar.icon_off` | `off` |

The first row that holds wins. Any lamp but `mic` adds the class `shared`
while another app also has the mic, and any lamp adds `problem` while
something is wrong, which the tooltip then says first. With the daemon gone the
module shows `offline` (`bar.icon_off …`) and starts the daemon again at most
every 10 seconds.

A problem belongs to what it is about: meetings, the screen, dictation or do
not disturb. A new start of one clears its own and no other. Closing the drawer,
which has said them, clears all but a meeting's that still goes on.

## Anchoring and look

As in Roundhouse, Switchyard and Tannoy: `logbook toggle` asks the
compositor (Niri, Hyprland or Sway) for the cursor, monitor and bar edge before it talks to the daemon, and
the drawer springs out of the clicked icon.

The drawer has bar-anchor's look, the one every drawer app shares: its
palette as `@ba_` color tokens and a base stylesheet for the panel, header,
tabs, tiles, rows, buttons, notice and footer. Logbook's own stylesheet adds
only its own widgets (the big clock, the level meter, the progress bar).
`~/.config/bar-anchor/style.css` restyles every drawer, then
`~/.config/logbook/style.css` this one; an edit to either shows in the
open drawer at once. `theme.font` sets the font family; `theme.from` and
`theme.accent` are still read but ignored, since the colors are the
palette's. The lamp's
states take the palette's state classes: `stop` on air and dictating,
`caution` saving and transcribing, `frost` while another app has the mic,
`idle` off, unknown or offline.

## The green room

`logbook greenroom [--meeting <title>] [--join-url <link>] [--device <path>]`
is a small window to check yourself in before a call: the camera's picture,
the mic's level with mute, the key lights, and Join. `g` and the camera button
in the drawer's Mic card open it, and so does Timetable's drawer, with the
meeting's title and link. It is Linux only for now.

The window is a process of its own, not part of the resident drawer, so its
end always lets go of the camera. One is open at a time: it holds a `flock` on
`greenroom.lock` with its pid in it, and a newer one ends the older first.

**The camera.** ffmpeg reads the V4L2 device (`--device`, else
`greenroom.device`, else the first capture node in
`/sys/class/video4linux`) and writes 640x360 frames at 15 a second to a pipe.
A thread starts it, reads it and reaps it. A camera that is missing, busy or
silent is said in the picture's place, and the rest of the window works.

ffmpeg leads its own process group and gets SIGKILL when its thread ends
(`PR_SET_PDEATHSIG`), so it does not outlive a window that crashed. Esc,
closing the window, SIGTERM and Join all kill the group and wait until it is
reaped.

**Join** shows with `--join-url`, which must be an `http` or `https` link with
a host. It stops the camera and the mic, waits until both are reaped (3
seconds at most, then it says so and opens nothing) and 250 ms more, then
opens the link and closes. A link Timetable has on its calendar is joined
through Timetable's daemon, so its `join.workspace`, its `join.opener` and its
joined mark apply. Any other goes to `xdg-open`, as one argument. An error
never quotes the link, which can carry a passcode.

**Mic and lights.** The level is `pw-record`'s, marked `stream.monitor` so
Logbook's own lamp does not count it as an app on the mic. Nothing is written
to disk. Mute asks Points (`points mute --input`) and the lights ask Coupler
(`coupler light on|off`); each button is hidden when its program is not there.
Both are asked again every 3 seconds while the window is open, since they can
change elsewhere.

Keys: `m` mute, `l` lights, `j` join, `Esc` close.

## Paths

| Path | What |
|---|---|
| `$XDG_RUNTIME_DIR/logbook/logbook.sock` | Daemon socket, mode 0600. |
| `$XDG_RUNTIME_DIR/logbook/daemon.lock` | Held by the running daemon. |
| `$XDG_RUNTIME_DIR/logbook/greenroom.lock` | Held by the open green room; has its pid. |
| `$XDG_RUNTIME_DIR/logbook/live.json` | What records now, with process groups. |
| `~/.config/logbook/config.toml`, `style.css` | Config and drawer style. |
| `~/.config/bar-anchor/style.css` | Style for every bar-anchor drawer, under Logbook's own. |
| `~/.local/state/logbook/queue.json` | Transcripts waiting. |
| `~/.local/state/logbook/{daemon,board,transcribe}.log` | Logs. |
| `$XDG_DATA_HOME/voxtype/history/` | voxtype's dictation history: watched, never read or written. |

macOS has no `$XDG_RUNTIME_DIR`; the runtime folder is then
`$TMPDIR/logbook-<uid>`, which is per user and cleared at boot. A runtime
folder that is not a folder of the user's own is refused, by the daemon and
by its clients: without `$XDG_RUNTIME_DIR` Linux has only `/tmp` for it,
where another user could have made it first. Config and
state keep the XDG layout there. On Windows the config is in
`%APPDATA%\logbook`, the state in `%LOCALAPPDATA%\logbook\state` and the
runtime folder in `%LOCALAPPDATA%\logbook\run`, where `logbook.port` takes
the socket's place (see Protocol) and `daemon.lock` is held open with no
sharing instead of `flock`ed.

`LOGBOOK_RUNTIME_DIR`, `LOGBOOK_STATE_DIR`, `LOGBOOK_CONFIG_DIR` and
`LOGBOOK_VOXTYPE_DIR` move them, for development. `XDG_DATA_HOME` moves
voxtype's history and Logbook's watch on it together.

## Protocol

Newline-delimited JSON on the socket, one reply per request, except
`subscribe`, which streams.

Windows has no Unix socket a user alone can open, so there the daemon
listens on a localhost TCP port and writes `<port> <token>` to
`logbook.port`, a random token per daemon. A client's first line is
`AUTH <token>`; the daemon drops a connection whose first line is anything
else, longer than 200 bytes, or 2 seconds late. Switchyard speaks the same way on Windows (`yard.port`), so Logbook
reaches it the same way.

```json
{"cmd":"start","what":"meeting"}
{"cmd":"start","what":"screen","geometry":"10,20 300x200"}
{"cmd":"stop"}
{"cmd":"stop","what":"screen"}
{"cmd":"mark","note":"check KMS","kind":"decision","at":1872.4}
{"cmd":"prompt_mark","anchor":{...}}
{"cmd":"edit_mark","dir":"...","index":1,"note":"updated","kind":"action"}
{"cmd":"set_title","dir":"...","title":"Athena Cutover Sync"}
{"cmd":"queue","dir":"/home/n/Audio/meetings/2026-11-11_10-02-00"}
{"cmd":"forget","dir":"..."}
{"cmd":"queue_brief","dir":"..."}
{"cmd":"forget_brief","dir":"..."}
{"cmd":"rescan"}
{"cmd":"copy_text","text":"..."}
{"cmd":"dictate_start"}
{"cmd":"dictate_stop"}
{"cmd":"dictate_cancel"}
{"cmd":"dictate_toggle"}
{"cmd":"dictate_copy","id":"20261229-040000-0001"}
{"cmd":"dictate_paste","id":"20261229-040000-0001"}
{"cmd":"dictate_toggle_history"}
{"cmd":"snapshot"}
{"cmd":"subscribe","kind":"bar"}
{"cmd":"subscribe","kind":"board"}
{"cmd":"toggle","anchor":{...}}
{"cmd":"show","anchor":{...}}
{"cmd":"hide"}
{"cmd":"board_visible","visible":true}
{"cmd":"progress","dir":"...","done":1,"total":3,"done_secs":900.0,"total_secs":2700.0}
{"cmd":"finished","dir":"...","ok":true}
{"cmd":"brief_finished","dir":"...","ok":true}
```

Replies are `{"ok":true,"message":"..."}` or `{"ok":false,"error":"..."}`.
Board events: `{"event":"snapshot","snapshot":{...}}`, `show`, `toggle`,
`prompt_mark` (`{"event":"prompt_mark","anchor":{...},"at":42.5}`), and
`hide`. A bar line emitted to `subscribe` `kind:"bar"` keeps Waybar's fields
and adds optional Gantry capsule fields while recording or dictating: `elapsed`, `levels`,
`marks` (normalized 0..1 positions), `marks_count`, and `actions`
(`BarAction { id, icon, label, tooltip, cmd, tone }`). A drawer skips an event it does not know (`bar_anchor::link`). When
the connection ends it shows that it is offline and nothing else, and tries
again every 800 ms. It sends `board_visible` when it opens and closes, and
`board_visible` `true` again when the daemon comes back while it is open. The
clocks and the level meter move only while it is open.

A subscriber that hangs up is dropped then, not when something is next sent
to it.

A start that fails is an error reply, the snapshot's `problem` and a
notification, since a key bind has no terminal.

## Config keys

A config that cannot be read or parsed changes nothing: the daemon keeps the
last good one (the defaults, at start) and the drawer shows the error.

```toml
[bar]
icon_off = "󰍬"        # mic closed
icon_mic = "󰍬"        # another app has the mic
icon_rec = "󰑊"        # Logbook records
icon_dictate = "󰍬"
icon_busy = "󰔟"       # saving or transcribing
show_app = true       # name the app holding the mic (24 characters at most)
namespace = "waybar"  # layer-shell namespace of the bar

[meeting]
dir = "~/Audio/meetings"
chunk = 900           # seconds per chunk (10 to 86400)
source = ""           # PipeWire target.object; empty is the default input
dnd = true            # Telegraph's or swaync's do not disturb
transcribe = true     # queue a transcript on stop

[screen]
dir = "~/Videos"
backend = "auto"      # "auto", "gpu-screen-recorder", "wf-recorder", or "ffmpeg"
picker = "auto"       # "auto", "lineside", or "slurp"
audio = "monitor"     # "monitor", "none", or a PipeWire source name
loudnorm = true
dnd = true

[transcribe]
runner = "auto"       # "auto", "switchyard" or "direct"
task = "logbook-transcribe"
command = ["voxtype", "transcribe"]   # legacy default routes through [stt] when non-voxtype
wrap = ["lowprio"]    # what a direct run is wrapped in
post_command = []     # optional hook run after transcript.md is written

[stt]
backend = "auto"      # "auto", "cmd", "http", or "voxtype"
model = "~/.local/share/logbook/models/ggml-base.en.bin"
language = "en"
command = []          # empty uses default whisper-cli invocation
# url = "http://127.0.0.1:8080/v1/audio/transcriptions"
# api_key_env = "STT_API_KEY"

[dictate]
delivery = "paste"    # "paste" or "clipboard"
max_secs = 60
history = true
retention_days = 0    # drop dictations older than this; 0 keeps them all
terminal_classes = ["kitty", "float-term", "foot", "Alacritty", "org.wezfurlong.wezterm", "com.mitchellh.ghostty"]

[timetable]
enabled = true        # attach calendar title/attendees from Timetable on start
match_window_mins = 15

[brief]
enabled = false       # auto-queue brief after transcribe finishes
runner = "auto"       # "auto", "switchyard" or "direct"
task = "logbook-brief"
command = ["claude", "-p", "--model", "sonnet"]
# [[brief.sync_notes]]
# match = "*Cutover*"
# path = "~/Sites/notes/sync.md"
# auto_append = false

[mic]
watch = true
ignore = []           # binaries or app names

[greenroom]
device = ""           # the camera ("/dev/video2"); empty is the first one

[drawer]
width = 440
max_height = 0.8
gap = 8
recent = 30           # recordings and dictations listed

[theme]
# font = "PragmataPro Liga"   # the drawer's font; colors are bar-anchor's
```

## Keyboard (drawer)

| Key | Action |
|---|---|
| 1, 2, 3, 4 | Now, Recordings, Transcripts, Dictations |
| Tab, Shift+Tab | the next and the previous tab |
| r | start or stop a meeting |
| m | quick mark |
| n | focus quick-note entry (or open popover) |
| s | start (via slurp) or stop a screen capture |
| g | open the green room |
| Esc, a click outside | close |

The keys are bar-anchor's, the same in every drawer (`bar_anchor::keys`): they
are taken before a button can, a letter never fires with Ctrl, Alt or Super
held (Ctrl+R is not r), and holding a key acts once, so a held r does not
start and stop a meeting, and a held Tab does not spin through the tabs.

A click anywhere outside the panel, on any monitor, closes the drawer and
still lands where it was aimed (`bar_anchor::outside`). The surface takes the
pointer on the panel only; while the drawer is open Hyprland binds the mouse
buttons to a non-consuming event, which reports presses elsewhere, and closing
gives up the keyboard and the pointer before the close animation. A press on
the bar icon closes the drawer, and the toggle the bar then sends for that
press is dropped. Without Hyprland's Lua config (0.55), or with a touch
screen, the surface takes the pointer everywhere: a click on its own monitor
closes it and is spent.
