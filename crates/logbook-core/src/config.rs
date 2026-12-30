//! `~/.config/logbook/config.toml`. Every key is optional; an empty or
//! missing file gives a working setup.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub bar: BarConfig,
    pub meeting: MeetingConfig,
    pub screen: ScreenConfig,
    pub transcribe: TranscribeConfig,
    pub stt: SttConfig,
    pub dictate: DictateConfig,
    pub brief: BriefConfig,
    pub timetable: TimetableConfig,
    pub mic: MicConfig,
    pub greenroom: GreenroomConfig,
    pub drawer: DrawerConfig,
    pub theme: ThemeConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BarConfig {
    /// The mic glyph while nothing listens.
    pub icon_off: String,
    /// While another app has the mic open.
    pub icon_mic: String,
    /// While Logbook records a meeting or the screen.
    pub icon_rec: String,
    /// While dictating.
    pub icon_dictate: String,
    /// While a screen capture is processed or transcripts are made.
    pub icon_busy: String,
    /// Name the app that has the mic open next to the glyph.
    pub show_app: bool,
    /// The layer-shell namespace of the bar surface, used to find its edge.
    pub namespace: String,
}

impl Default for BarConfig {
    fn default() -> Self {
        BarConfig {
            icon_off: "\u{f036c}".into(),
            icon_mic: "\u{f036c}".into(),
            icon_rec: "\u{f044a}".into(),
            icon_dictate: "\u{f036c}".into(),
            icon_busy: "\u{f051f}".into(),
            show_app: true,
            namespace: "waybar".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MeetingConfig {
    /// One folder per meeting goes here, named by its start time.
    pub dir: String,
    /// Seconds per chunk file, 10 to a day.
    pub chunk: u64,
    /// pw-record's `--target`; empty records the default input.
    pub source: String,
    /// Turn on do not disturb (Telegraph's, else swaync's) while recording,
    /// and restore it after.
    pub dnd: bool,
    /// Queue a transcript when a meeting stops.
    pub transcribe: bool,
}

impl Default for MeetingConfig {
    fn default() -> Self {
        MeetingConfig {
            dir: "~/Audio/meetings".into(),
            chunk: 900,
            source: String::new(),
            dnd: true,
            transcribe: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ScreenConfig {
    /// Captures go here as `recording-YYYYmmdd-HHMMSS.mp4`.
    pub dir: String,
    /// `auto`, `gpu-screen-recorder`, `wf-recorder`, or `ffmpeg`.
    pub backend: String,
    /// `auto`, `lineside`, or `slurp`.
    pub picker: String,
    /// `monitor` records what the default output plays, `none` records no
    /// sound, anything else is a PipeWire source name.
    pub audio: String,
    /// Normalize the loudness after a capture (ffmpeg loudnorm, video
    /// copied as is).
    pub loudnorm: bool,
    pub dnd: bool,
}

impl Default for ScreenConfig {
    fn default() -> Self {
        ScreenConfig {
            dir: "~/Videos".into(),
            backend: "auto".into(),
            picker: "auto".into(),
            audio: "monitor".into(),
            loudnorm: true,
            dnd: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SttConfig {
    /// `auto`, `cmd`, `http`, or `voxtype`.
    pub backend: String,
    /// Local GGML model path used by the default `whisper-cli` command.
    pub model: String,
    /// Spoken language code passed to the backend.
    pub language: String,
    /// Custom command when `backend` resolves to `cmd`; the WAV path is
    /// appended. Empty builds the default `whisper-cli` invocation.
    pub command: Vec<String>,
    /// OpenAI-compatible `/v1/audio/transcriptions` endpoint URL.
    pub url: Option<String>,
    /// Environment variable name holding the Bearer token for `url`.
    pub api_key_env: Option<String>,
}

impl Default for SttConfig {
    fn default() -> Self {
        SttConfig {
            backend: "auto".into(),
            model: "~/.local/share/logbook/models/ggml-base.en.bin".into(),
            language: "en".into(),
            command: vec![],
            url: None,
            api_key_env: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DictateConfig {
    /// `paste` or `clipboard`.
    pub delivery: String,
    /// Safety cap in seconds for one dictation recording.
    pub max_secs: u64,
    /// Record native dictations in `~/.local/share/logbook/dictation-history.jsonl`.
    pub history: bool,
    /// Days native dictations are kept; 0 keeps everything.
    pub retention_days: u32,
    /// Window app IDs that receive `Ctrl+Shift+V` instead of `Ctrl+V`.
    pub terminal_classes: Vec<String>,
}

impl Default for DictateConfig {
    fn default() -> Self {
        DictateConfig {
            delivery: "paste".into(),
            max_secs: 60,
            history: true,
            retention_days: 0,
            terminal_classes: vec![
                "kitty".into(),
                "float-term".into(),
                "foot".into(),
                "Alacritty".into(),
                "org.wezfurlong.wezterm".into(),
                "com.mitchellh.ghostty".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TranscribeConfig {
    /// `auto` queues in Switchyard when it runs and has the task, else runs
    /// under `wrap`; `switchyard` or `direct` force one.
    pub runner: String,
    /// The Switchyard task `logbook setup` installs.
    pub task: String,
    /// The transcriber; the audio file is appended.
    pub command: Vec<String>,
    /// What a direct run is wrapped in, so it never fights a build for the
    /// machine. Empty runs it bare.
    pub wrap: Vec<String>,
    /// Optional hook run after `transcript.md` is written, with the meeting
    /// folder appended as its last argument (e.g. a brief generator).
    pub post_command: Vec<String>,
}

impl Default for TranscribeConfig {
    fn default() -> Self {
        TranscribeConfig {
            runner: "auto".into(),
            task: "logbook-transcribe".into(),
            command: vec!["voxtype".into(), "transcribe".into()],
            wrap: vec!["lowprio".into()],
            post_command: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TimetableConfig {
    /// Query Timetable's local socket when a meeting starts to attach title,
    /// platform, link, and attendees.
    pub enabled: bool,
    /// Match events starting within this many minutes of meeting start.
    pub match_window_mins: u32,
}

impl Default for TimetableConfig {
    fn default() -> Self {
        TimetableConfig {
            enabled: true,
            match_window_mins: 15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SyncNoteRule {
    /// Case-insensitive glob matched against the meeting title.
    #[serde(rename = "match")]
    pub match_pattern: String,
    /// Target Markdown note to preview or append to.
    pub path: String,
    /// Append automatically after briefing (default false: opt-in only).
    pub auto_append: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BriefConfig {
    /// Queue a post-transcribe brief automatically after transcription finishes.
    pub enabled: bool,
    /// `auto` queues in Switchyard when available, else runs directly.
    pub runner: String,
    /// The non-blocking Switchyard task `logbook setup` installs.
    pub task: String,
    /// Command receiving the brief prompt + transcript on stdin and printing
    /// JSON (or fenced JSON) on stdout.
    pub command: Vec<String>,
    /// Rules mapping meeting titles to sync notes.
    pub sync_notes: Vec<SyncNoteRule>,
}

impl Default for BriefConfig {
    fn default() -> Self {
        BriefConfig {
            enabled: false,
            runner: "auto".into(),
            task: "logbook-brief".into(),
            command: vec![
                "claude".into(),
                "-p".into(),
                "--model".into(),
                "sonnet".into(),
            ],
            sync_notes: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MicConfig {
    /// Light the lamp while another app has the mic open.
    pub watch: bool,
    /// Programs (binary or application name, any case) never shown as
    /// holding the mic.
    pub ignore: Vec<String>,
}

impl Default for MicConfig {
    fn default() -> Self {
        MicConfig {
            watch: true,
            ignore: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct GreenroomConfig {
    /// The camera `logbook greenroom` shows (`/dev/video2`); empty is the
    /// first one there is.
    pub device: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DrawerConfig {
    /// Panel width in logical pixels.
    pub width: f64,
    /// Largest height as a fraction of the monitor.
    pub max_height: f64,
    /// Gap between the bar and the panel.
    pub gap: f64,
    /// How many recordings the lists show.
    pub recent: usize,
}

impl Default for DrawerConfig {
    fn default() -> Self {
        DrawerConfig {
            width: 440.0,
            max_height: 0.8,
            gap: 8.0,
            recent: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    /// Ignored. The drawer once took waybar's font and colors (`waybar`);
    /// it now has bar-anchor's look, the same in every drawer. Still read,
    /// so an old config keeps loading.
    pub from: String,
    /// Ignored, as `from`: colors are bar-anchor's palette, and
    /// `~/.config/bar-anchor/style.css` overrides them.
    pub accent: Option<String>,
    /// The drawer's font family; empty keeps bar-anchor's monospace.
    pub font: Option<String>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        ThemeConfig {
            from: "waybar".into(),
            accent: None,
            font: None,
        }
    }
}

impl Config {
    /// Reads the config file. A broken file gives the defaults and the
    /// error, so a program starting up can run and say what is wrong.
    pub fn load() -> (Config, Option<String>) {
        match Config::read() {
            Ok(c) => (c, None),
            Err(e) => (Config::default(), Some(e)),
        }
    }

    /// Reads the config file again for a program that has one already: a
    /// broken file keeps `last`, so a typo saved during a meeting changes
    /// nothing about it.
    pub fn reload(last: &Config) -> (Config, Option<String>) {
        match Config::read() {
            Ok(c) => (c, None),
            Err(e) => (last.clone(), Some(e)),
        }
    }

    /// No file is the defaults; one that cannot be read or parsed is not.
    fn read() -> Result<Config, String> {
        Config::read_from(&crate::paths::config_file())
    }

    fn read_from(path: &std::path::Path) -> Result<Config, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", crate::paths::tilde(path))),
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        toml::from_str::<Config>(text).map_err(|e| {
            format!(
                "{}: {}",
                crate::paths::tilde(&crate::paths::config_file()),
                e
            )
        })
    }

    /// Seconds per chunk, within what a chunk can sensibly be.
    pub fn chunk_secs(&self) -> u64 {
        self.meeting.chunk.clamp(10, 86_400)
    }

    pub fn meeting_dir(&self) -> std::path::PathBuf {
        crate::paths::expand(&self.meeting.dir)
    }

    pub fn screen_dir(&self) -> std::path::PathBuf {
        crate::paths::expand(&self.screen.dir)
    }

    pub fn stt_model_path(&self) -> std::path::PathBuf {
        crate::paths::expand(&self.stt.model)
    }

    /// Whether a mic user is on the ignore list.
    pub fn ignored(&self, binary: &str, app: &str) -> bool {
        self.mic.ignore.iter().any(|i| {
            let i = i.trim();
            !i.is_empty() && (i.eq_ignore_ascii_case(binary) || i.eq_ignore_ascii_case(app))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_the_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn no_file_is_the_defaults_and_an_unreadable_one_is_an_error() {
        let p = std::env::temp_dir().join(format!("logbook-cfg-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert_eq!(Config::read_from(&p).unwrap(), Config::default());
        std::fs::write(&p, b"[meeting]\nsource = \"\xff\"\n").unwrap();
        assert!(Config::read_from(&p).is_err());
        std::fs::write(&p, "[meeting\n").unwrap();
        assert!(Config::read_from(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn reads_keys_and_rejects_typos() {
        let c = Config::parse(
            "[meeting]\nchunk = 600\ndnd = false\n[mic]\nignore = [\"obs\"]\n[transcribe]\nrunner = \"direct\"\n",
        )
        .unwrap();
        assert_eq!(c.meeting.chunk, 600);
        assert!(!c.meeting.dnd);
        assert_eq!(c.transcribe.runner, "direct");
        assert!(c.ignored("OBS", ""));
        assert!(!c.ignored("chrome", "Google Chrome input"));
        assert!(Config::parse("[meeting]\nchunks = 600\n").is_err());
    }

    #[test]
    fn an_old_theme_still_loads() {
        let c = Config::parse(
            "[theme]\nfrom = \"none\"\naccent = \"#88c0d0\"\nfont = \"PragmataPro Liga\"\n",
        )
        .unwrap();
        assert_eq!(c.theme.font.as_deref(), Some("PragmataPro Liga"));
    }

    #[test]
    fn reads_timetable_and_brief_config_and_rejects_typos() {
        let c = Config::parse(
            "[timetable]\nmatch_window_mins = 20\n\
             [brief]\nenabled = true\nrunner = \"direct\"\n\
             [[brief.sync_notes]]\nmatch = \"*Cutover*\"\npath = \"~/Sites/notes/sync.md\"\nauto_append = true\n",
        )
        .unwrap();
        assert!(c.timetable.enabled);
        assert_eq!(c.timetable.match_window_mins, 20);
        assert!(c.brief.enabled);
        assert_eq!(c.brief.runner, "direct");
        assert_eq!(c.brief.sync_notes.len(), 1);
        assert_eq!(c.brief.sync_notes[0].match_pattern, "*Cutover*");
        assert!(c.brief.sync_notes[0].auto_append);
        assert!(Config::parse("[brief]\nenable = true\n").is_err());
    }

    #[test]
    fn reads_screen_stt_and_dictate_config_and_rejects_typos() {
        let def = Config::default();
        assert_eq!(def.screen.backend, "auto");
        assert_eq!(def.screen.picker, "auto");
        assert_eq!(def.stt.backend, "auto");
        assert_eq!(
            def.stt.model,
            "~/.local/share/logbook/models/ggml-base.en.bin"
        );
        assert_eq!(def.stt.language, "en");
        assert!(def.stt.command.is_empty());
        assert_eq!(def.stt.url, None);
        assert_eq!(def.stt.api_key_env, None);
        assert_eq!(def.dictate.delivery, "paste");
        assert_eq!(def.dictate.max_secs, 60);
        assert!(def.dictate.history);
        assert!(def.dictate.terminal_classes.iter().any(|c| c == "kitty"));

        let c = Config::parse(
            "[screen]\nbackend = \"gpu-screen-recorder\"\npicker = \"lineside\"\n\
             [stt]\nbackend = \"http\"\nmodel = \"~/models/custom.bin\"\nlanguage = \"fr\"\n\
             command = [\"whisper-cli\", \"-f\"]\nurl = \"http://localhost:8080/v1/audio/transcriptions\"\n\
             api_key_env = \"STT_KEY\"\n\
             [dictate]\ndelivery = \"clipboard\"\nmax_secs = 120\nhistory = false\n\
             terminal_classes = [\"foot\"]\n",
        )
        .unwrap();
        assert_eq!(c.screen.backend, "gpu-screen-recorder");
        assert_eq!(c.screen.picker, "lineside");
        assert_eq!(c.stt.backend, "http");
        assert_eq!(c.stt.language, "fr");
        assert_eq!(c.stt.command, vec!["whisper-cli", "-f"]);
        assert_eq!(
            c.stt.url.as_deref(),
            Some("http://localhost:8080/v1/audio/transcriptions")
        );
        assert_eq!(c.stt.api_key_env.as_deref(), Some("STT_KEY"));
        assert_eq!(c.dictate.delivery, "clipboard");
        assert_eq!(c.dictate.max_secs, 120);
        assert!(!c.dictate.history);
        assert_eq!(c.dictate.terminal_classes, vec!["foot"]);

        assert!(Config::parse("[stt]\nunknown = 1\n").is_err());
        assert!(Config::parse("[dictate]\nmax = 30\n").is_err());
        assert!(Config::parse("[screen]\nrecorder = \"wf-recorder\"\n").is_err());
    }
}
