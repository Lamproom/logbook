//! Pluggable speech-to-text backend resolution and transcription.

use crate::proc::{self, Sig};
use anyhow::{anyhow, Context, Result};
use logbook_core::config::Config;
use logbook_core::dictation::{clean_whisper_output, one_line};
use logbook_core::paths;
use logbook_core::text::clip;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MIN_HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_HTTP_TIMEOUT: Duration = Duration::from_secs(3600);
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_HTTP_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedStt {
    Cmd(Vec<String>),
    Http {
        url: String,
        api_key_env: Option<String>,
        model: String,
        language: String,
    },
    Voxtype,
    Unavailable(String),
}

impl ResolvedStt {
    /// Short backend kind sent in snapshots (`"cmd"`, `"http"`, `"voxtype"`).
    pub fn kind(&self) -> Option<&'static str> {
        match self {
            ResolvedStt::Cmd(_) => Some("cmd"),
            ResolvedStt::Http { .. } => Some("http"),
            ResolvedStt::Voxtype => Some("voxtype"),
            ResolvedStt::Unavailable(_) => None,
        }
    }

    /// Human-readable label for transcripts, status, and doctor output.
    pub fn label(&self) -> String {
        match self {
            ResolvedStt::Cmd(cmd) => cmd
                .first()
                .map(|p| {
                    Path::new(p)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "cmd".into()),
            ResolvedStt::Http { .. } => "http".into(),
            ResolvedStt::Voxtype => "voxtype".into(),
            ResolvedStt::Unavailable(why) => format!("unavailable ({why})"),
        }
    }
}

fn default_whisper_cmd(cfg: &Config) -> Vec<String> {
    let model = cfg.stt_model_path().display().to_string();
    let lang = cfg.stt.language.trim();
    let lang = if lang.is_empty() { "en" } else { lang };
    vec![
        "whisper-cli".into(),
        "-m".into(),
        model,
        "-l".into(),
        lang.into(),
        "-nt".into(),
        "-np".into(),
        "-f".into(),
    ]
}

fn http_model_name(cfg: &Config) -> String {
    let raw = cfg.stt.model.trim();
    if raw.is_empty()
        || raw == "ggml-base.en.bin"
        || raw.ends_with(".bin")
        || raw.ends_with(".gguf")
    {
        "whisper-1".into()
    } else {
        raw.to_string()
    }
}

fn http_timeout_for_wav(bytes: usize) -> Duration {
    let secs = 120u64.saturating_add(bytes as u64 / 16_000);
    Duration::from_secs(secs).clamp(MIN_HTTP_TIMEOUT, MAX_HTTP_TIMEOUT)
}

fn voxtype_alive() -> bool {
    #[cfg(target_os = "linux")]
    {
        paths::voxtype_dir().is_some_and(|d| logbook_core::voxtype::pid(&d).is_some())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub fn resolve_backend_with(
    cfg: &Config,
    has_bin: impl Fn(&str) -> bool,
    file_exists: impl Fn(&Path) -> bool,
    vox_alive: bool,
) -> ResolvedStt {
    let want = cfg.stt.backend.trim().to_ascii_lowercase();
    let url = cfg
        .stt
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let custom_cmd: Vec<String> = cfg
        .stt
        .command
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();
    let model_path = cfg.stt_model_path();

    let make_http = |url: String| ResolvedStt::Http {
        url,
        api_key_env: cfg
            .stt
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        model: http_model_name(cfg),
        language: cfg.stt.language.trim().to_string(),
    };

    match want.as_str() {
        "voxtype" => {
            if vox_alive || has_bin("voxtype") {
                ResolvedStt::Voxtype
            } else {
                ResolvedStt::Unavailable("voxtype not found".into())
            }
        }
        "http" => match url {
            Some(u) => make_http(u),
            None => ResolvedStt::Unavailable("stt.url is not set".into()),
        },
        "cmd" => {
            if let Some(prog) = custom_cmd.first() {
                if has_bin(prog) {
                    ResolvedStt::Cmd(custom_cmd)
                } else {
                    ResolvedStt::Unavailable(format!("{prog} not found"))
                }
            } else if !has_bin("whisper-cli") {
                ResolvedStt::Unavailable("whisper-cli not found".into())
            } else if !file_exists(&model_path) {
                ResolvedStt::Unavailable(format!(
                    "model not found at {}",
                    paths::tilde(&model_path)
                ))
            } else {
                ResolvedStt::Cmd(default_whisper_cmd(cfg))
            }
        }
        "auto" | "" => {
            if let Some(u) = url {
                make_http(u)
            } else if let Some(prog) = custom_cmd.first() {
                if has_bin(prog) {
                    ResolvedStt::Cmd(custom_cmd)
                } else {
                    ResolvedStt::Unavailable(format!("{prog} not found"))
                }
            } else if has_bin("whisper-cli") && file_exists(&model_path) {
                ResolvedStt::Cmd(default_whisper_cmd(cfg))
            } else if vox_alive || has_bin("voxtype") {
                ResolvedStt::Voxtype
            } else {
                ResolvedStt::Unavailable(
                    "no STT backend available (install whisper-cli + model, set stt.url, or set stt.command)"
                        .into(),
                )
            }
        }
        other => ResolvedStt::Unavailable(format!("unknown stt.backend `{other}`")),
    }
}

pub fn resolve_backend(cfg: &Config) -> ResolvedStt {
    resolve_backend_with(
        cfg,
        |b| paths::which(b).is_some(),
        |p| p.is_file(),
        voxtype_alive(),
    )
}

/// Transcribes a meeting's WAV file with the configured STT backend, a line
/// for each it gave.
pub fn transcribe_wav(cfg: &Config, wav: &Path) -> Result<String> {
    run_backend(cfg, wav, None, |_| {})
}

/// Transcribes a dictation, as one line, with an optional deadline and a
/// callback receiving the spawned child process group id (for cancel and
/// shutdown cleanup).
pub fn transcribe_wav_tracked(
    cfg: &Config,
    wav: &Path,
    timeout: Option<Duration>,
    on_pid: impl FnOnce(Option<i32>),
) -> Result<String> {
    run_backend(cfg, wav, timeout, on_pid).map(|t| one_line(&t))
}

fn run_backend(
    cfg: &Config,
    wav: &Path,
    timeout: Option<Duration>,
    on_pid: impl FnOnce(Option<i32>),
) -> Result<String> {
    match resolve_backend(cfg) {
        ResolvedStt::Cmd(cmd) => run_cmd_tracked(&cmd, wav, timeout, on_pid),
        ResolvedStt::Http {
            url,
            api_key_env,
            model,
            language,
        } => {
            on_pid(None);
            run_http(&url, api_key_env.as_deref(), &model, &language, wav)
        }
        ResolvedStt::Voxtype => run_cmd_tracked(
            &["voxtype".into(), "transcribe".into()],
            wav,
            timeout,
            on_pid,
        ),
        ResolvedStt::Unavailable(why) => {
            on_pid(None);
            Err(anyhow!("no STT backend: {why}"))
        }
    }
}

struct DrainBuf {
    data: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl DrainBuf {
    fn spawn(pipe: Option<impl Read + Send + 'static>) -> Self {
        let data = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let out = data.clone();
        std::thread::spawn(move || {
            if let Some(mut p) = pipe {
                let mut chunk = [0u8; 4096];
                loop {
                    match p.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
                            let room = MAX_OUTPUT_BYTES.saturating_sub(guard.len());
                            if room > 0 {
                                guard.extend_from_slice(&chunk[..n.min(room)]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            let _ = tx.send(());
        });
        Self { data, done: rx }
    }

    fn collect(self, wait: Duration) -> (Vec<u8>, bool) {
        let eof = self.done.recv_timeout(wait).is_ok();
        let bytes = self.data.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (bytes, eof)
    }
}

fn run_cmd_tracked(
    cmd_argv: &[String],
    wav: &Path,
    timeout: Option<Duration>,
    on_pid: impl FnOnce(Option<i32>),
) -> Result<String> {
    let (prog, args) = cmd_argv
        .split_first()
        .ok_or_else(|| anyhow!("stt command is empty"))?;
    let mut cmd = proc::command(prog);
    cmd.args(args)
        .arg(wav)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut owned = proc::spawn(cmd, Sig::Term)?;
    on_pid(Some(owned.pid()));
    let stdout_buf = DrainBuf::spawn(owned.child.stdout.take());
    let stderr_buf = DrainBuf::spawn(owned.child.stderr.take());
    let status = loop {
        if let Some(s) = owned.wait_within(timeout.unwrap_or(Duration::from_secs(3600))) {
            break s;
        }
        if let Some(t) = timeout {
            owned.stop(Sig::Term, Duration::from_secs(2));
            owned.signal(Sig::Kill);
            let _ = stdout_buf.collect(Duration::from_secs(2));
            let _ = stderr_buf.collect(Duration::from_secs(2));
            return Err(anyhow!("{prog} timed out after {} s", t.as_secs()));
        }
    };
    // Tear down any background descendant holding stdout/stderr open.
    owned.signal(Sig::Kill);
    let (stdout, stdout_eof) = stdout_buf.collect(Duration::from_secs(2));
    let (stderr, _) = stderr_buf.collect(Duration::from_secs(2));
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            return Err(anyhow!("{prog} exited with {status} on {}", wav.display()));
        }
        return Err(anyhow!("{prog} exited with {status}: {detail}"));
    }
    if !stdout_eof && stdout.is_empty() {
        return Err(anyhow!(
            "{prog} exited without closing stdout (a descendant may still hold it open)"
        ));
    }
    Ok(clean_whisper_output(&String::from_utf8_lossy(&stdout)))
}

fn make_agent(timeout: Duration) -> ureq::Agent {
    let builder = ureq::Agent::config_builder();
    #[cfg(target_os = "macos")]
    let builder = builder.tls_config(
        ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build(),
    );
    builder
        .timeout_global(Some(timeout))
        .user_agent(concat!("logbook/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn build_multipart(
    boundary: &str,
    filename: &str,
    wav: &mut impl Read,
    wav_len: usize,
    model: &str,
    language: &str,
) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::with_capacity(wav_len + 1024);
    let safe_name = filename.replace(['"', '\r', '\n'], "_");
    body.extend_from_slice(
        format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    wav.read_to_end(&mut body)?;
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\n\
             Content-Disposition: form-data; name=\"model\"\r\n\r\n\
             {model}\r\n"
        )
        .as_bytes(),
    );
    if !language.is_empty() {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"language\"\r\n\r\n\
                 {language}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok(body)
}

/// What a server that answered 200 heard. One that answers JSON says it in
/// `text`; an answer without it is an error some servers send with a 200, and
/// is never what was said. Anything that is not JSON is the text itself.
fn parse_http_transcription(raw: &str) -> Result<String> {
    use serde_json::Value;
    let trimmed = raw.trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(v)) => match v.get("text") {
            Some(Value::String(t)) => Ok(clean_whisper_output(t)),
            _ => {
                let e = v.get("error").or_else(|| v.get("detail"));
                let why = e
                    .and_then(|e| e.get("message").or(Some(e)))
                    .map(|e| e.as_str().map_or_else(|| e.to_string(), String::from));
                Err(match why {
                    Some(w) => anyhow!("STT HTTP endpoint said: {}", clip(&w, 200)),
                    None => anyhow!("STT HTTP endpoint answered without a transcript"),
                })
            }
        },
        Ok(Value::Array(_) | Value::Null) => {
            Err(anyhow!("STT HTTP endpoint answered without a transcript"))
        }
        Ok(Value::String(t)) => Ok(clean_whisper_output(&t)),
        _ => Ok(clean_whisper_output(trimmed)),
    }
}

fn redact(msg: &str, secret: Option<&str>) -> String {
    match secret.filter(|s| !s.is_empty()) {
        Some(s) => msg.replace(s, "[REDACTED]"),
        None => msg.to_string(),
    }
}

fn run_http(
    url: &str,
    api_key_env: Option<&str>,
    model: &str,
    language: &str,
    wav: &Path,
) -> Result<String> {
    let unread = || format!("cannot read {}", wav.display());
    let mut file = std::fs::File::open(wav).with_context(unread)?;
    let wav_len = file.metadata().with_context(unread)?.len() as usize;
    let filename = wav
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "audio.wav".into());
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let boundary = format!("----logbook-{}-{nonce:x}", std::process::id());
    let payload = build_multipart(&boundary, &filename, &mut file, wav_len, model, language)
        .with_context(unread)?;

    let key_owned = match api_key_env {
        Some(var) => {
            let val = std::env::var(var)
                .map_err(|_| anyhow!("STT API key env var `{var}` is not set"))?;
            let trimmed = val.trim().to_string();
            if trimmed.is_empty() {
                return Err(anyhow!("STT API key env var `{var}` is empty"));
            }
            Some(trimmed)
        }
        None => None,
    };
    let key = key_owned.as_deref();

    let agent = make_agent(http_timeout_for_wav(wav_len));
    let mut req = agent.post(url).header(
        "Content-Type",
        &format!("multipart/form-data; boundary={boundary}"),
    );
    if let Some(secret) = key {
        req = req.header("Authorization", &format!("Bearer {secret}"));
    }
    let mut resp = req.send(&payload).map_err(|e| match e {
        ureq::Error::StatusCode(code) => anyhow!("STT HTTP endpoint answered {code}"),
        ureq::Error::Timeout(_) => anyhow!("STT HTTP endpoint timed out"),
        other => anyhow!("{}", redact(&other.to_string(), key)),
    })?;
    let text = resp
        .body_mut()
        .with_config()
        .limit(MAX_HTTP_BYTES)
        .read_to_string()
        .map_err(|e| anyhow!("{}", redact(&e.to_string(), key)))?;
    parse_http_transcription(&text).map_err(|e| anyhow!("{}", redact(&e.to_string(), key)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_backend_precedence() {
        let mut cfg = Config::default();

        // auto prefers http URL if set.
        cfg.stt.url = Some("http://127.0.0.1:8000/v1/audio/transcriptions".into());
        assert!(matches!(
            resolve_backend_with(&cfg, |_| false, |_| false, false),
            ResolvedStt::Http { .. }
        ));

        // auto next prefers custom command.
        cfg.stt.url = None;
        cfg.stt.command = vec!["my-stt".into()];
        assert_eq!(
            resolve_backend_with(&cfg, |b| b == "my-stt", |_| false, false),
            ResolvedStt::Cmd(vec!["my-stt".into()])
        );
        assert!(matches!(
            resolve_backend_with(&cfg, |_| false, |_| false, true),
            ResolvedStt::Unavailable(_)
        ));

        // auto next prefers whisper-cli + existing model over voxtype.
        cfg.stt.command.clear();
        let resolved = resolve_backend_with(&cfg, |b| b == "whisper-cli", |_| true, true);
        match resolved {
            ResolvedStt::Cmd(cmd) => {
                assert_eq!(cmd[0], "whisper-cli");
                assert!(cmd.contains(&"-nt".into()));
                assert!(cmd.contains(&"-np".into()));
                assert_eq!(cmd.last().map(String::as_str), Some("-f"));
            }
            other => panic!("expected Cmd, got {other:?}"),
        }

        // Without model file, falls back to voxtype.
        assert_eq!(
            resolve_backend_with(&cfg, |b| b == "whisper-cli", |_| false, true),
            ResolvedStt::Voxtype
        );
        assert_eq!(
            resolve_backend_with(&cfg, |b| b == "voxtype", |_| false, false),
            ResolvedStt::Voxtype
        );
        assert!(matches!(
            resolve_backend_with(&cfg, |_| false, |_| false, false),
            ResolvedStt::Unavailable(_)
        ));

        // Explicit modes.
        cfg.stt.backend = "http".into();
        assert!(matches!(
            resolve_backend_with(&cfg, |_| true, |_| true, true),
            ResolvedStt::Unavailable(_)
        ));
        cfg.stt.backend = "voxtype".into();
        assert_eq!(
            resolve_backend_with(&cfg, |b| b == "voxtype", |_| false, false),
            ResolvedStt::Voxtype
        );
        cfg.stt.backend = "cmd".into();
        assert!(matches!(
            resolve_backend_with(&cfg, |b| b == "whisper-cli", |_| false, true),
            ResolvedStt::Unavailable(_)
        ));
    }

    #[test]
    fn builds_multipart_and_parses_http_response() {
        let body = build_multipart(
            "bnd",
            "clip.wav",
            &mut &b"RIFFdata"[..],
            8,
            "whisper-1",
            "en",
        )
        .unwrap();
        let s = String::from_utf8_lossy(&body);
        assert!(s.contains("--bnd\r\n"));
        assert!(s.contains("name=\"file\"; filename=\"clip.wav\""));
        assert!(s.contains("Content-Type: audio/wav\r\n\r\nRIFFdata"));
        assert!(s.contains("name=\"model\"\r\n\r\nwhisper-1"));
        assert!(s.contains("name=\"language\"\r\n\r\nen"));
        assert!(s.ends_with("--bnd--\r\n"));

        assert_eq!(
            parse_http_transcription(r#"{"text":"  [BLANK_AUDIO] hello world  "}"#).unwrap(),
            "hello world"
        );
        assert_eq!(
            parse_http_transcription("read_audio_data: 0\nplain response\n").unwrap(),
            "plain response"
        );
        assert_eq!(parse_http_transcription("42").unwrap(), "42");
        // A server's error is not what was said.
        for (raw, said) in [
            (
                r#"{"error":"failed to process audio"}"#,
                "failed to process",
            ),
            (r#"{"error":{"message":"no model"}}"#, "no model"),
            (r#"{"segments":[]}"#, "without a transcript"),
            ("[]", "without a transcript"),
        ] {
            let e = parse_http_transcription(raw).unwrap_err().to_string();
            assert!(e.contains(said), "{raw}: {e}");
        }
    }

    #[test]
    fn http_model_name_and_timeout_and_missing_key() {
        let mut cfg = Config::default();
        assert_eq!(http_model_name(&cfg), "whisper-1");
        cfg.stt.model = "Systran/faster-whisper-base".into();
        assert_eq!(http_model_name(&cfg), "Systran/faster-whisper-base");
        cfg.stt.model = "/models/ggml-small.gguf".into();
        assert_eq!(http_model_name(&cfg), "whisper-1");

        assert_eq!(http_timeout_for_wav(32_000), Duration::from_secs(122));
        assert_eq!(http_timeout_for_wav(28_800_000), Duration::from_secs(1920));
        assert_eq!(http_timeout_for_wav(999_000_000), Duration::from_secs(3600));

        let wav = std::env::temp_dir().join(format!("logbook-stt-nokey-{}", std::process::id()));
        std::fs::write(&wav, b"RIFF").unwrap();
        let err = run_http(
            "http://127.0.0.1:9/v1/audio/transcriptions",
            Some("LOGBOOK_TEST_DEFINITELY_MISSING_KEY"),
            "whisper-1",
            "en",
            &wav,
        )
        .unwrap_err();
        let _ = std::fs::remove_file(&wav);
        assert!(
            err.to_string()
                .contains("LOGBOOK_TEST_DEFINITELY_MISSING_KEY"),
            "{err}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_cmd_keeps_stdout_when_setsid_descendant_holds_pipe() {
        let wav = std::env::temp_dir().join(format!("logbook-stt-setsid-{}", std::process::id()));
        std::fs::write(&wav, b"RIFF").unwrap();

        let t0 = std::time::Instant::now();
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "setsid sleep 6 </dev/null 2>/dev/null & sleep 0.1; echo hello setsid".to_string(),
            "sh".to_string(),
        ];
        let out = run_cmd_tracked(&argv, &wav, Some(Duration::from_secs(10)), |_| {}).unwrap();
        assert_eq!(out, "hello setsid");
        assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());

        let argv_empty = vec![
            "sh".to_string(),
            "-c".to_string(),
            "setsid sleep 6 </dev/null 2>/dev/null & sleep 0.1".to_string(),
            "sh".to_string(),
        ];
        let err =
            run_cmd_tracked(&argv_empty, &wav, Some(Duration::from_secs(10)), |_| {}).unwrap_err();
        assert!(err.to_string().contains("without closing stdout"), "{err}");

        let _ = std::fs::remove_file(&wav);
    }
}
