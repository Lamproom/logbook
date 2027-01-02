<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/logbook-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/logbook-light.svg">
    <img alt="Logbook" src="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/logbook-dark.svg" height="64">
  </picture>
</p>

<p align="center">
  <img src="docs/assets/hero.svg" width="100%" alt="A dark desktop under a floating Gantry bar of frosted pills. Meeting notes are open in Neovide, a call in Chrome has the mic, and Logbook's 5-bar VU meter is frost with the word chrome and a pip on the active workspace. A click on the lamp opens the Logbook drawer on its Now tab: the mic is in use and Logbook is not recording, with Record meeting, Record screen and Dictate, then chrome (Google Chrome) on the Shure MV7, then the three most recent recordings. Record meeting puts it on air: the lamp turns red with a running clock, do not disturb turns on, so Telegraph's bell crosses out and Tannoy hides the song, and the drawer shows the meeting with a big red clock, a level meter, a field for a note, Stop, Mark and Note. The clock skips ahead into chunk 2, a click on Mark lists it at 00:24:13, and a click on Stop hands the meeting to its transcript: the lamp turns amber and counts 1/3, 2/3, 3/3 while the drawer shows the pieces running in Switchyard with a progress bar, do not disturb turns off and the song comes back. When the transcript is ready the lamp is frost again, since Chrome still has the mic, and the meeting from 14:07 tops the recent list with its transcript to copy. That is clicked, a click in the notes closes the drawer, and the transcript lands in the notes.">
</p>

<!-- docs -->
<p align="center"><a href="https://lamproom.github.io/logbook/"><b>Docs</b></a>: setup, every command and every config key, on one page.</p>
<!-- /docs -->

<p align="center">
  <b>One On Air lamp in your bar that is always truthful about your mic.</b><br>
  Meetings, screen captures and dictation behind one icon,<br>
  and every meeting turns into a transcript without you opening a terminal.
</p>

<p align="center">
  <a href="https://github.com/Lamproom/logbook/releases/latest"><img src="https://img.shields.io/github/v/release/Lamproom/logbook?color=88c0d0&amp;label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/status-early%20(0.10)-ebcb8b" alt="Early, version 0.10">
  <img src="https://img.shields.io/badge/Arch%20%2B%20Hyprland%20first-Linux%20%C2%B7%20Wayland-a3be8c" alt="Arch and Hyprland first; Linux with Wayland">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-b48ead" alt="MIT license"></a>
</p>

Logbook sits next to [Switchyard](https://github.com/Lamproom/switchyard),
[Roundhouse](https://github.com/Lamproom/roundhouse) and
[Tannoy](https://github.com/Lamproom/tannoy) in my bar. Switchyard
dispatches the work, Roundhouse says whether the machine is fit to run it,
Tannoy says what's playing, and Logbook keeps the record of what was said.

## Why

My meeting recorder didn't stop when I told it to. The stop sent `kill --
-$loop_pid` to a process group that didn't exist, then `pkill -P` killed
only the loop's children. The loop woke up and started the next `pw-record`
chunk while the bar icon had already gone dark. Its pid files lived in
`/tmp`, which on this desktop is on disk and survives a reboot, so a crash
mid-meeting left the red icon lit for good. And every meeting ended the same
way: open a terminal, find the dated folder under `~/Audio/meetings`, run the
transcribe, wait, open the file.

Three scripts (`meeting-record.sh`, `screen-record.sh`, `voxtype-status.sh`)
and three bar icons became one daemon and one lamp:

- **Stop really stops.** The daemon owns every recorder as a child in its own
  process group. Stop ends the whole group, and so does the daemon exiting.
  Kill the daemon with `-9` and the kernel still takes its recorders down.
  Log out or restart it mid-meeting and the transcript still gets made.
  Live state lives in `$XDG_RUNTIME_DIR`, which a reboot clears.
- **The lamp watches PipeWire.** It also lights when Zoom, Chrome or anything
  else has your mic open, and the drawer says who. Streams that record what
  your speakers play don't count; only a microphone does.
- **Transcripts make themselves.** When a meeting stops, its transcript
  queues as a heavy job in Switchyard, so it waits for a running build and
  never fights a Gradle run for RAM. Without Switchyard it runs under
  `lowprio`. The drawer has a Copy button by the time you've refilled your
  coffee.
- **Marks.** A key drops a **mark** into the meeting, and the transcript gets
  a heading right there: `## Mark 2 · 00:31:12`. You can find the decision
  from minute 31 without reading the whole thing.
- **Do not disturb while recording.** Meetings and screen captures turn
  Telegraph's or swaync's do not disturb on (which also hides Tannoy's song
  title) and give it back after, unless it was already on.
- **Your dictation, kept.** Logbook keeps an append-only history of every
  dictation, failed and cancelled ones too. The drawer's Dictations tab lists
  it with Copy and Type it again, and turns history on, pauses and resumes it.
  If you configure `voxtype` as the backend instead, Logbook asks
  `voxtype history` and never touches its files.
- **No polling.** PipeWire's registry, the dictation state file and history
  folder, your config (inotify) and the recorders report their own changes.
  The clock ticks once a second only while something records.
- **Yours alone.** Meetings, captures and transcripts are written readable
  by you and nobody else, and nothing of them goes through `/tmp`.

## The lamp

| Lamp | Means |
|---|---|
| dim mic | nothing is listening |
| dim mic with `?` | Logbook cannot see who has the mic (PipeWire is silent, or `mic.watch` is off) |
| dim mic with `…` | the daemon is not running; the bar starts it |
| mic, with the app's name | another app has the mic open |
| red with a running `00:41:12` | Logbook is recording a meeting or the screen |
| red, `listening` | Logbook is taking dictation |
| amber, `saving` | a screen capture's loudness pass |
| amber, `2/3` or `queued` | a transcript is being made, or waits behind a build |

Click it for the drawer, right-click to stop everything, middle-click to
dictate.

## What's in the drawer

<p align="center">
  <img src="docs/assets/drawer.png" width="410" alt="The Logbook drawer open on its Now tab, on air: a meeting recording from the default input with a red running clock, a level meter, a field for a quick note, two marks with their times, and Stop, Mark and Note buttons. Below it the three most recent recordings: two meetings with buttons to copy the meeting for an agent, its transcript and its brief, and a screen capture with Open and Frame buttons.">
</p>

**Now:** the live recording with its clock, a level meter, Stop and Mark, or
Record meeting, Record screen and Dictate when you're off air. Below that,
any other app on the mic, the transcript being made (with a progress bar and
what it's queued behind) and the three most recent recordings.
**Recordings:** every meeting and capture with its length, Open, Frame (to grab
a timestamp or mark to [Lineside](https://github.com/Lamproom/lineside)), Copy
and Transcribe. **Transcripts:** what's queued, what failed (with Retry) and
every meeting's transcript. **Dictations:** your dictation history, newest
first, with Copy and Type it again (into the window you were in), Pause, and
Search and correct (when using the optional `voxtype` backend). <kbd>1</kbd>-<kbd>4</kbd> and <kbd>Tab</kbd> switch tabs,
<kbd>r</kbd> records a meeting, <kbd>m</kbd> marks, <kbd>n</kbd> marks with a
note, <kbd>s</kbd> records the
screen, <kbd>g</kbd> opens the green room, <kbd>Esc</kbd> closes.

**The green room** (`logbook greenroom`, Linux only) is a small window to check
yourself in before a call: your camera, your mic's level with a mute button,
and your key lights. The camera needs `ffmpeg`. Mute needs
[Points](https://github.com/Lamproom/points) and the lights need
[Coupler](https://github.com/Lamproom/coupler). With `--join-url` it has a Join
button, which lets go of the camera before it opens the call, so the browser
finds it free. [Timetable](https://github.com/Lamproom/timetable) 0.9 has a
button that opens it for your next meeting.

The drawer looks like the other drawers of the suite (bar-anchor's look):
`~/.config/bar-anchor/style.css` restyles all of them, and
`~/.config/logbook/style.css` this one. Edits show at once, without a
restart.

`logbook status` and `logbook list` print the same in a terminal, and both
take `--json`. `logbook doctor` checks the setup.

## Install

**On Arch**, add [Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds#install) to your paru config once, then:

```sh
paru -Sy --pkgbuilds && paru -S lamproom-logbook-bin
logbook setup --systemd
```

After an upgrade, `logbook restart` moves the daemon and the drawer to the new
version. It refuses while something records.

Logbook is at 0.10 and runs on Linux with Wayland and PipeWire; Hyprland gets
the exact-icon anchoring. Grab a tarball from the
[releases](https://github.com/Lamproom/logbook/releases) or build it:

```sh
# Arch: the drawer's libraries, PipeWire's headers, and the recorders
sudo pacman -S --needed gtk4 gtk4-layer-shell pipewire clang \
  whisper-cpp gpu-screen-recorder ffmpeg

git clone https://github.com/Lamproom/logbook
cd logbook
cargo build --release
install -Dm755 target/release/logbook target/release/logbook-board -t ~/.local/bin/
logbook setup --systemd   # the Switchyard task and a user service
logbook doctor
```

Meeting and dictation audio capture natively through PipeWire on Linux (no
`pw-record` needed for recording; the green room's mic level meter still uses
`pw-record`). [swaync](https://github.com/ErikReider/SwayNotificationCenter) is optional.

Screen captures use `gpu-screen-recorder` (default on Linux when installed),
`wf-recorder`, or `ffmpeg`, with region selection via `lineside` or `slurp`
(`[screen].backend` and `[screen].picker`). Speech-to-text for both dictation
and meeting transcripts is configured under `[stt]` (`whisper-cli`, a custom
command, an OpenAI-compatible HTTP endpoint, or optional `voxtype`), with
dictation delivery and history under `[dictate]`. Native dictation history
(`dictation-history.jsonl`) is append-only; remove or trim the file manually
when desired. On Linux, clipboard ownership uses `ext-data-control-v1` (with
`wlr-data-control-v1` fallback), paste uses `zwp-virtual-keyboard-v1` (with
`wtype` fallback), PipeWire metadata supplies the default sink without `pactl`,
and notifications use D-Bus `org.freedesktop.Notifications` (with
`notify-send` fallback).

`logbook setup` writes the transcribe task to Switchyard's `tasks.d` and asks
Switchyard to reload. `--systemd` adds `~/.config/systemd/user/logbook.service`
and starts it; without it, `logbook bar` starts the daemon the first time it
runs.

## Windows and macOS

The daemon, the CLI, meetings with their transcripts, video-only screen
captures, and native dictation run on Windows and macOS too; build it with
`cargo build --release` and run `logbook daemon` (any command starts it). What
each platform does there:

| | Windows | macOS |
|---|---|---|
| Record a meeting | WASAPI, in the daemon | Core Audio, in the daemon |
| Record the screen | `ffmpeg` (`gdigrab`, video only; no system audio capture yet) | `ffmpeg` (`avfoundation` `Capture screen 0:none`, video only; no system audio capture yet) |
| Dictation | `cpal` + `[stt]` (clipboard delivery) | `cpal` + `[stt]` (clipboard delivery) |
| Who has the mic | the microphone privacy records (Windows 10 1903 or newer) | Core Audio's process list (macOS 14 or newer) |
| Transcripts | Switchyard, or directly at below normal priority | Switchyard, or directly under `lowprio` or `nice` |
| Copy | the clipboard | `pbcopy` |
| Notifications | the daemon's log only | Notification Center |
| Drawer, do not disturb, `setup --systemd` | not on this platform yet | not on this platform yet |

`meeting.source` names an input device as the system lists it; empty is
the default input. `voxtype` is Linux only, so configure `[stt]` (`whisper-cli`,
`http`, or `command`) for transcription and dictation. On macOS the program that
starts the daemon (your terminal) asks for microphone access the first time
a meeting records. `logbook status` and `logbook bar` work as on Linux;
`logbook doctor` lists what is not on the platform yet. Both native
backends are built and tested in CI but have not been tried on a real
Windows or Mac desktop yet.

## Put it in your bar

[Gantry](https://github.com/Lamproom/gantry) has Logbook's lamp built in. For
waybar ([packaging/examples](packaging/examples) has these as files):

```jsonc
"custom/logbook": {
  "exec": "~/.local/bin/logbook bar",
  "return-type": "json",
  "on-click": "~/.local/bin/logbook toggle",
  "on-click-right": "~/.local/bin/logbook stop",
  "on-click-middle": "~/.local/bin/logbook dictate",
  "tooltip": true
}
```

Use full paths: a waybar started by systemd usually doesn't have
`~/.local/bin` on its `PATH`. The class is the lamp (`off`, `mic`,
`recording`, `dictating`, `processing`, `transcribing`, `unknown`, `offline`),
plus `problem` when something is wrong:

```css
#custom-logbook { color: @dim; }
#custom-logbook.mic { color: @frost; }
#custom-logbook.recording,
#custom-logbook.dictating { color: @red; }
#custom-logbook.dictating { animation: logbook-pulse 1s ease-in-out infinite alternate; }
#custom-logbook.processing,
#custom-logbook.transcribing { color: @yellow; }
#custom-logbook.problem { border-bottom: 2px solid @red; }
@keyframes logbook-pulse { to { opacity: 0.45; } }
```

## Keys

The CLI is the whole interface, so bind what you like. In Niri:

```kdl
binds {
    Mod+M { spawn "logbook" "toggle" "meeting"; }
    Mod+Shift+M { spawn "logbook" "mark"; }
    Mod+R { spawn "logbook" "toggle" "screen"; }
}
```

In Hyprland:

```ini
bind = SUPER, M, exec, logbook toggle meeting
bind = SUPER SHIFT, M, exec, logbook mark
bind = SUPER, R, exec, logbook toggle screen
```

```
logbook toggle meeting|screen        start or stop (screen asks Lineside, else slurp)
logbook start | stop [what]          stop with no argument stops everything
logbook mark [--kind K] [--at S] [NOTE...]
                                     drop a tagged mark and aside at this moment
logbook mark --prompt                open the anchored quick-note popover
logbook frame [recording|latest] [--at MM:SS] [--json]
                                     grab a frame from a screen capture to Lineside
logbook greenroom [--meeting TITLE] [--join-url URL] [--device PATH]
                                     check camera, mic and lights before a call
logbook dictate [toggle|start|stop|cancel|status]
                                     dictate via the configured STT backend
logbook queue <dir>                  transcribe an old meeting folder
logbook brief [dir|latest]           generate brief.md + brief.json (preserves raw)
logbook queue-brief <dir>            queue a meeting folder for a brief
logbook show [dir|latest] [--json|--raw|--brief|--marks|--for-agent]
logbook copy [dir|latest] [--brief|--for-agent|--path]
logbook followups [dir|latest] [--apply]
logbook sync-append [dir|latest] [--target PATH] [--dry-run]
logbook meta [dir|latest] --title T  override a meeting's title
logbook dictate history [--json]     what was dictated lately
logbook doctor [--json]              check the setup
logbook restart                      restart the daemon and the drawer
```

## Where things go

Meetings go to `~/Audio/meetings/<YYYY-MM-DD_HH-MM-SS>/` as 15 minute
`chunk-NNN-HHMMSS.wav` files (16 kHz mono), with `marks.json`, `meta.json`,
`segments.json`, agent-ready `transcript.md` (`logbook.transcript.v2`), and
optional derived `brief.md` / `brief.json` beside them. That preserves the layout
`meeting-record.sh` used, so old folders list and transcribe too. Screen captures go to
`~/Videos/recording-YYYYmmdd-HHMMSS.mp4`. Both folders, the chunk length,
the input, the transcriber and the icons are in
`~/.config/logbook/config.toml`; [docs/design.md](docs/design.md#config-keys)
lists every key.

## Development

```sh
cargo test --workspace
# A dev daemon that leaves an installed one alone:
export LOGBOOK_RUNTIME_DIR=/tmp/lb/run LOGBOOK_STATE_DIR=/tmp/lb/state LOGBOOK_CONFIG_DIR=/tmp/lb/cfg
cargo run -p logbook -- daemon
# The drawer as a PNG, no compositor needed:
gtk4-broadwayd :7 & GDK_BACKEND=broadway BROADWAY_DISPLAY=:7 cargo run -p logbook-board -- --render out.png 0
```

[docs/design.md](docs/design.md) is the spec and [AGENTS.md](AGENTS.md) the
notes for working on it.

## License

MIT
