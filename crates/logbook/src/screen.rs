//! Pluggable screen recorder backend selection and command construction.

use crate::proc::{self, Owned, Sig};
use anyhow::{anyhow, Result};
use logbook_core::config::Config;
use logbook_core::{media, paths};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenBackend {
    GpuScreenRecorder,
    WfRecorder,
    Ffmpeg,
}

impl ScreenBackend {
    pub fn name(self) -> &'static str {
        match self {
            ScreenBackend::GpuScreenRecorder => "gpu-screen-recorder",
            ScreenBackend::WfRecorder => "wf-recorder",
            ScreenBackend::Ffmpeg => "ffmpeg",
        }
    }
}

pub fn resolve_backend(configured: &str, has_bin: impl Fn(&str) -> bool) -> Result<ScreenBackend> {
    let want = configured.trim().to_ascii_lowercase();
    match want.as_str() {
        "auto" | "" => {
            if cfg!(target_os = "linux") {
                if has_bin("gpu-screen-recorder") {
                    Ok(ScreenBackend::GpuScreenRecorder)
                } else if has_bin("wf-recorder") {
                    Ok(ScreenBackend::WfRecorder)
                } else {
                    Err(anyhow!(
                        "no screen recorder found (install gpu-screen-recorder or wf-recorder)"
                    ))
                }
            } else if has_bin("ffmpeg") {
                Ok(ScreenBackend::Ffmpeg)
            } else {
                Err(anyhow!("no screen recorder found (install ffmpeg)"))
            }
        }
        "gpu-screen-recorder" | "gsr" => {
            if has_bin("gpu-screen-recorder") {
                Ok(ScreenBackend::GpuScreenRecorder)
            } else {
                Err(anyhow!("gpu-screen-recorder is not installed"))
            }
        }
        "wf-recorder" => {
            if has_bin("wf-recorder") {
                Ok(ScreenBackend::WfRecorder)
            } else {
                Err(anyhow!("wf-recorder is not installed"))
            }
        }
        "ffmpeg" => {
            if has_bin("ffmpeg") {
                Ok(ScreenBackend::Ffmpeg)
            } else {
                Err(anyhow!("ffmpeg is not installed"))
            }
        }
        other => Err(anyhow!(
            "unknown screen.backend `{other}` (use auto, gpu-screen-recorder, wf-recorder, or ffmpeg)"
        )),
    }
}

pub fn resolve(cfg: &Config) -> Result<ScreenBackend> {
    resolve_backend(&cfg.screen.backend, |b| paths::which(b).is_some())
}

/// Builds `(program, args)` for the resolved screen recorder backend.
///
/// `audio_source` is the resolved PipeWire monitor or device name for
/// `wf-recorder`; `gpu-screen-recorder` maps `cfg.screen.audio` directly
/// (`"monitor"` -> `default_output`, `"none"` -> omitted, other -> `device:<name>`).
pub fn build_args(
    backend: ScreenBackend,
    cfg: &Config,
    geometry: Option<&str>,
    audio_source: Option<&str>,
    path: &Path,
) -> Result<(String, Vec<String>)> {
    let out = path.display().to_string();
    match backend {
        ScreenBackend::GpuScreenRecorder => {
            let geom = geometry
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "a screen recording needs a region (logbook start screen asks lineside or slurp)"
                    )
                })?;
            let region = media::slurp_to_gsr_region(geom)
                .ok_or_else(|| anyhow!("invalid screen region `{geom}`"))?;
            let mut args = vec!["-w".to_string(), region];
            match cfg.screen.audio.trim() {
                "none" | "" => {}
                "monitor" => {
                    args.push("-a".into());
                    args.push("default_output".into());
                }
                other => {
                    args.push("-a".into());
                    args.push(format!("device:{other}"));
                }
            }
            args.push("-o".into());
            args.push(out);
            Ok(("gpu-screen-recorder".into(), args))
        }
        ScreenBackend::WfRecorder => {
            let geom = geometry
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "a screen recording needs a region (logbook start screen asks lineside or slurp)"
                    )
                })?;
            let mut args = vec!["-y".to_string(), "-g".into(), geom.into()];
            if let Some(a) = audio_source.filter(|a| !a.trim().is_empty()) {
                args.push(format!("--audio={a}"));
            }
            args.push("-f".into());
            args.push(out);
            Ok(("wf-recorder".into(), args))
        }
        ScreenBackend::Ffmpeg => build_ffmpeg_args(geometry, &out),
    }
}

fn build_ffmpeg_args(geometry: Option<&str>, out: &str) -> Result<(String, Vec<String>)> {
    if cfg!(windows) {
        let mut args = vec!["-y".to_string(), "-f".into(), "gdigrab".into()];
        if let Some(geom) = geometry.map(str::trim).filter(|g| !g.is_empty()) {
            if let Some((pos, size)) = geom.split_once(' ') {
                if let Some((x, y)) = pos.split_once(',') {
                    args.extend([
                        "-offset_x".into(),
                        x.into(),
                        "-offset_y".into(),
                        y.into(),
                        "-video_size".into(),
                        size.into(),
                    ]);
                }
            }
        }
        args.extend([
            "-i".into(),
            "desktop".into(),
            "-c:v".into(),
            "libx264".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-g".into(),
            "30".into(),
            "-tune".into(),
            "zerolatency".into(),
            "-flush_packets".into(),
            "1".into(),
            "-movflags".into(),
            "+frag_keyframe+empty_moov".into(),
            out.into(),
        ]);
        Ok(("ffmpeg".into(), args))
    } else if cfg!(target_os = "macos") {
        Ok((
            "ffmpeg".into(),
            vec![
                "-y".into(),
                "-f".into(),
                "avfoundation".into(),
                "-i".into(),
                "Capture screen 0:none".into(),
                "-c:v".into(),
                "libx264".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
                out.into(),
            ],
        ))
    } else {
        Err(anyhow!(
            "ffmpeg region capture is not configured on Linux; use gpu-screen-recorder or wf-recorder"
        ))
    }
}

pub fn start(
    cfg: &Config,
    geometry: Option<&str>,
    audio_source: Option<&str>,
    path: &Path,
) -> Result<(ScreenBackend, Owned)> {
    let backend = resolve(cfg)?;
    let (prog, args) = build_args(backend, cfg, geometry, audio_source, path)?;
    let mut cmd = Command::new(&prog);
    let stdin = if cfg!(windows) && backend == ScreenBackend::Ffmpeg {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    cmd.args(&args)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let owned = proc::spawn(cmd, Sig::Int)?;
    Ok((backend, owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_screen_backends() {
        if cfg!(target_os = "linux") {
            assert_eq!(
                resolve_backend("auto", |b| b == "gpu-screen-recorder" || b == "wf-recorder")
                    .unwrap(),
                ScreenBackend::GpuScreenRecorder
            );
            assert_eq!(
                resolve_backend("auto", |b| b == "wf-recorder").unwrap(),
                ScreenBackend::WfRecorder
            );
            assert!(resolve_backend("auto", |_| false).is_err());
        } else {
            assert_eq!(
                resolve_backend("auto", |b| b == "ffmpeg").unwrap(),
                ScreenBackend::Ffmpeg
            );
        }
        assert_eq!(
            resolve_backend("gsr", |b| b == "gpu-screen-recorder").unwrap(),
            ScreenBackend::GpuScreenRecorder
        );
        assert_eq!(
            resolve_backend("wf-recorder", |b| b == "wf-recorder").unwrap(),
            ScreenBackend::WfRecorder
        );
        assert!(resolve_backend("gpu-screen-recorder", |_| false).is_err());
        assert!(resolve_backend("bogus", |_| true).is_err());
    }

    #[test]
    fn builds_gsr_and_wf_recorder_args() {
        let mut cfg = Config::default();
        let out = Path::new("/tmp/cap.mp4");

        let (prog, args) = build_args(
            ScreenBackend::GpuScreenRecorder,
            &cfg,
            Some("10,20 300x200"),
            Some("sink.monitor"),
            out,
        )
        .unwrap();
        assert_eq!(prog, "gpu-screen-recorder");
        assert_eq!(
            args,
            vec![
                "-w",
                "300x200+10+20",
                "-a",
                "default_output",
                "-o",
                "/tmp/cap.mp4"
            ]
        );

        cfg.screen.audio = "none".into();
        let (_, args) = build_args(
            ScreenBackend::GpuScreenRecorder,
            &cfg,
            Some("0,0 1920x1080"),
            None,
            out,
        )
        .unwrap();
        assert_eq!(args, vec!["-w", "1920x1080+0+0", "-o", "/tmp/cap.mp4"]);

        cfg.screen.audio = "my_mic".into();
        let (_, args) = build_args(
            ScreenBackend::GpuScreenRecorder,
            &cfg,
            Some("0,0 1920x1080"),
            Some("my_mic"),
            out,
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "-w",
                "1920x1080+0+0",
                "-a",
                "device:my_mic",
                "-o",
                "/tmp/cap.mp4"
            ]
        );

        assert!(build_args(
            ScreenBackend::GpuScreenRecorder,
            &cfg,
            Some("0,0 0x100"),
            None,
            out
        )
        .is_err());

        let (prog, args) = build_args(
            ScreenBackend::WfRecorder,
            &cfg,
            Some("10,20 300x200"),
            Some("sink.monitor"),
            out,
        )
        .unwrap();
        assert_eq!(prog, "wf-recorder");
        assert_eq!(
            args,
            vec![
                "-y",
                "-g",
                "10,20 300x200",
                "--audio=sink.monitor",
                "-f",
                "/tmp/cap.mp4"
            ]
        );

        let (_, args) = build_args(
            ScreenBackend::WfRecorder,
            &cfg,
            Some("10,20 300x200"),
            None,
            out,
        )
        .unwrap();
        assert_eq!(
            args,
            vec!["-y", "-g", "10,20 300x200", "-f", "/tmp/cap.mp4"]
        );
    }
}
