//! Native Linux audio capture through a PipeWire stream (`pipewire::stream::StreamRc`).
//!
//! One dedicated thread per chunk owns its `MainLoopRc`, connects to PipeWire,
//! writes 16 kHz mono 16-bit PCM directly into the private chunk WAV file, and
//! finalizes the WAV header when stopped or disconnected. Unlike spawning
//! `pw-record`, meeting and dictation capture need no external helper binary.

use crate::capture::Recorder;
use anyhow::{anyhow, Context, Result};
use logbook_core::{media, pcm};
use pipewire as pw;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::param::format::{MediaSubtype, MediaType};
use pw::spa::param::{format_utils, ParamType};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Value};
use pw::spa::utils::result::AsyncSeq;
use pw::spa::utils::{Direction, SpaTypes};
use pw::stream::{StreamFlags, StreamRc, StreamState};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Cursor, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long connecting to PipeWire may take before giving up.
const OPEN_WAIT: Duration = Duration::from_secs(10);
/// Flush roughly every 0.1 s (16 kHz mono S16LE = 32000 bytes/s) so the live
/// meter and `audio_secs` marks stay current without flushing every quantum.
const FLUSH_EVERY_BYTES: usize = 3200;

struct PwRecorder {
    stop_tx: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
    why: Arc<Mutex<Option<String>>>,
}

impl PwRecorder {
    fn abandon(mut self) {
        let _ = self.stop_tx.send(());
        self.thread = None;
    }
}

impl Recorder for PwRecorder {
    fn pid(&self) -> Option<i32> {
        None
    }

    fn ended(&mut self) -> Option<String> {
        if self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return None;
        }
        Some(
            self.why
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| "the PipeWire stream closed".into()),
        )
    }

    fn stop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    fn name(&self) -> &'static str {
        "PipeWire stream"
    }
}

impl Drop for PwRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts capturing from PipeWire `source` (empty is the default input) into
/// `path`. Connects off the daemon's state lock.
pub fn start(source: &str, path: &Path) -> Result<Box<dyn Recorder>> {
    crate::pw::init();
    let source = source.trim().to_string();
    let path = path.to_path_buf();
    let (stop_tx, stop_rx) = pw::channel::channel::<()>();
    let (ready_tx, ready_rx) = channel::<Result<()>>();
    let why = Arc::new(Mutex::new(None));
    let thread = {
        let why = why.clone();
        std::thread::Builder::new()
            .name("logbook-pw-cap".into())
            .spawn(move || run(&source, &path, stop_rx, ready_tx, why))?
    };
    let rec = PwRecorder {
        stop_tx,
        thread: Some(thread),
        why,
    };
    match ready_rx.recv_timeout(OPEN_WAIT) {
        Ok(Ok(())) => Ok(Box::new(rec)),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            rec.abandon();
            Err(anyhow!("PipeWire stream did not open"))
        }
    }
}

/// Serializes an `EnumFormat` SPA POD asking for 16 kHz mono S16LE audio.
fn build_format_pod() -> Vec<u8> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(pcm::RATE);
    info.set_channels(1);
    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serialize AudioInfoRaw POD")
        .0
        .into_inner()
}

/// Slices valid audio bytes from a PipeWire buffer plane using `offset` and
/// `size`, clamping against bounds and preventing integer overflow.
fn slice_buffer_bytes(raw: &[u8], offset: u32, size: u32) -> &[u8] {
    let start = (offset as usize).min(raw.len());
    let end = start.saturating_add(size as usize).min(raw.len());
    &raw[start..end]
}

struct FormatState {
    format: AudioFormat,
    resampler: Option<pcm::Mono16k>,
}

impl Default for FormatState {
    fn default() -> Self {
        Self {
            format: AudioFormat::S16LE,
            resampler: None,
        }
    }
}

/// Converts raw PipeWire sample bytes to 16 kHz mono S16LE bytes. Uses a direct
/// passthrough when PipeWire already negotiated 16 kHz mono S16LE, and falls
/// back to [`pcm::Mono16k`] otherwise.
fn convert_samples(raw: &[u8], fmt: &mut FormatState) -> Vec<u8> {
    if fmt.resampler.is_none() && fmt.format == AudioFormat::S16LE {
        let len = raw.len() - (raw.len() % 2);
        return raw[..len].to_vec();
    }
    let Some(resampler) = fmt.resampler.as_mut() else {
        return Vec::new();
    };
    let floats: Vec<f32> = match fmt.format {
        AudioFormat::S16LE => raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| i16::from_le_bytes(b) as f32 / 32768.0)
            .collect(),
        AudioFormat::F32LE => raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| f32::from_le_bytes(b))
            .collect(),
        AudioFormat::S32LE => raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| i32::from_le_bytes(b) as f32 / 2_147_483_648.0)
            .collect(),
        _ => return Vec::new(),
    };
    if floats.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(floats.len());
    resampler.push(&floats, &mut out);
    pcm::le_bytes(&out)
}

/// Creates a private (`0600`) WAV file whose sizes stay zero until closed.
fn create_wav(path: &Path) -> Result<BufWriter<File>> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true).mode(0o600);
    let file = opts
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writer.write_all(&media::wav_header(pcm::RATE, 1, 16, 0))?;
    writer.flush()?;
    Ok(writer)
}

/// Writes final RIFF/data sizes into the WAV header and syncs to disk.
fn finish_wav(writer: &mut BufWriter<File>, written: u64) -> std::io::Result<()> {
    writer.flush()?;
    let data_len = u32::try_from(written).unwrap_or(0);
    let file = writer.get_mut();
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&media::wav_header(pcm::RATE, 1, 16, data_len))?;
    file.sync_all()
}

struct SharedLoopState {
    ready: Option<Sender<Result<()>>>,
    sync_seq: Option<AsyncSeq>,
    stopping: bool,
    saw_connected: bool,
    failed: Option<String>,
    writer: BufWriter<File>,
    written: u64,
    unflushed: usize,
    fmt: FormatState,
}

impl SharedLoopState {
    fn fail_ready(&mut self, msg: String) {
        if let Some(tx) = self.ready.take() {
            let _ = tx.send(Err(anyhow!(msg.clone())));
        }
        if self.failed.is_none() {
            self.failed = Some(msg);
        }
    }

    fn finish_ready_ok(&mut self) {
        if let Some(tx) = self.ready.take() {
            let _ = tx.send(Ok(()));
        }
    }
}

fn run(
    source: &str,
    path: &Path,
    stop_rx: pw::channel::Receiver<()>,
    ready_tx: Sender<Result<()>>,
    why: Arc<Mutex<Option<String>>>,
) {
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(e) => {
            let msg = format!("cannot start PipeWire loop: {e}");
            let _ = ready_tx.send(Err(anyhow!(msg.clone())));
            *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(e) => {
            let msg = format!("cannot create PipeWire context: {e}");
            let _ = ready_tx.send(Err(anyhow!(msg.clone())));
            *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(e) => {
            // Return before creating the WAV file so a failed connect leaves
            // no orphan chunk on disk.
            let msg = format!("cannot connect to PipeWire: {e}");
            let _ = ready_tx.send(Err(anyhow!(msg.clone())));
            *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            return;
        }
    };

    let writer = match create_wav(path) {
        Ok(w) => w,
        Err(e) => {
            let msg = format!("{e:#}");
            let _ = ready_tx.send(Err(e));
            *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            return;
        }
    };

    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::APP_NAME => "Logbook",
        *pw::keys::NODE_NAME => "logbook-capture",
    };
    if !source.is_empty() {
        props.insert("target.object", source);
    }

    let stream = match StreamRc::new(core.clone(), "logbook-capture", props) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("cannot create PipeWire capture stream: {e}");
            let _ = ready_tx.send(Err(anyhow!(msg.clone())));
            *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            let _ = std::fs::remove_file(path);
            return;
        }
    };

    let shared = Rc::new(RefCell::new(SharedLoopState {
        ready: Some(ready_tx),
        sync_seq: None,
        stopping: false,
        saw_connected: false,
        failed: None,
        writer,
        written: 0,
        unflushed: 0,
        fmt: FormatState::default(),
    }));

    let stop_attached = stop_rx.attach(mainloop.loop_(), {
        let ml = mainloop.downgrade();
        let st_weak = stream.downgrade();
        let shared = shared.clone();
        move |_| {
            shared.borrow_mut().stopping = true;
            if let Some(s) = st_weak.upgrade() {
                let _ = s.disconnect();
            }
            if let Some(ml) = ml.upgrade() {
                ml.quit();
            }
        }
    });

    let core_listener = core
        .add_listener_local()
        .done({
            let shared = shared.clone();
            move |id, seq| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                let mut st = shared.borrow_mut();
                if st.sync_seq == Some(seq) {
                    st.sync_seq = None;
                    st.finish_ready_ok();
                }
            }
        })
        .error({
            let ml = mainloop.downgrade();
            let shared = shared.clone();
            move |id, _seq, _res, message| {
                if id == pw::core::PW_ID_CORE {
                    shared
                        .borrow_mut()
                        .fail_ready(format!("PipeWire: {message}"));
                    if let Some(ml) = ml.upgrade() {
                        ml.quit();
                    }
                }
            }
        })
        .register();

    let stream_listener = match stream
        .add_local_listener::<()>()
        .state_changed({
            let ml = mainloop.downgrade();
            let shared = shared.clone();
            move |_stream, _ud, _old, new| match new {
                StreamState::Error(msg) => {
                    shared
                        .borrow_mut()
                        .fail_ready(format!("PipeWire stream error: {msg}"));
                    if let Some(ml) = ml.upgrade() {
                        ml.quit();
                    }
                }
                StreamState::Paused | StreamState::Streaming => {
                    shared.borrow_mut().saw_connected = true;
                }
                StreamState::Unconnected => {
                    let should_quit = {
                        let mut st = shared.borrow_mut();
                        if st.saw_connected && !st.stopping {
                            if st.failed.is_none() {
                                st.failed = Some("PipeWire stream disconnected".into());
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if should_quit {
                        if let Some(ml) = ml.upgrade() {
                            ml.quit();
                        }
                    }
                }
                StreamState::Connecting => {}
            }
        })
        .param_changed({
            let shared = shared.clone();
            move |_stream, _ud, id, param| {
                let Some(param) = param else {
                    return;
                };
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                    return;
                };
                if media_type != MediaType::Audio || media_subtype != MediaSubtype::Raw {
                    return;
                }
                let mut info = AudioInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }
                let mut st = shared.borrow_mut();
                let format = info.format();
                let rate = info.rate();
                let channels = info.channels();
                if format == AudioFormat::S16LE && rate == pcm::RATE && channels == 1 {
                    st.fmt = FormatState {
                        format,
                        resampler: None,
                    };
                } else {
                    st.fmt = FormatState {
                        format,
                        resampler: Some(pcm::Mono16k::new(rate, channels.max(1) as u16)),
                    };
                }
            }
        })
        .process({
            let ml = mainloop.downgrade();
            let shared = shared.clone();
            let path = path.to_path_buf();
            move |stream, _ud| {
                while let Some(mut buffer) = stream.dequeue_buffer() {
                    let datas = buffer.datas_mut();
                    let Some(data) = datas.first_mut() else {
                        continue;
                    };
                    let offset = data.chunk().offset();
                    let size = data.chunk().size();
                    let Some(raw) = data.data() else {
                        continue;
                    };
                    let slice = slice_buffer_bytes(raw, offset, size);
                    if slice.is_empty() {
                        continue;
                    }
                    let mut st = shared.borrow_mut();
                    let bytes = convert_samples(slice, &mut st.fmt);
                    if bytes.is_empty() {
                        continue;
                    }
                    if let Err(e) = st.writer.write_all(&bytes) {
                        st.failed = Some(format!("writing {}: {e}", path.display()));
                        drop(st);
                        if let Some(ml) = ml.upgrade() {
                            ml.quit();
                        }
                        return;
                    }
                    st.written += bytes.len() as u64;
                    st.unflushed += bytes.len();
                    if st.unflushed >= FLUSH_EVERY_BYTES {
                        if let Err(e) = st.writer.flush() {
                            st.failed = Some(format!("flushing {}: {e}", path.display()));
                            drop(st);
                            if let Some(ml) = ml.upgrade() {
                                ml.quit();
                            }
                            return;
                        }
                        st.unflushed = 0;
                    }
                }
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let msg = format!("cannot attach PipeWire stream listener: {e}");
            shared.borrow_mut().fail_ready(msg.clone());
            *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            drop(core_listener);
            drop(stop_attached);
            drop(stream);
            drop(core);
            drop(context);
            drop(mainloop);
            let _ = std::fs::remove_file(path);
            return;
        }
    };

    let pod_bytes = build_format_pod();
    let Some(pod) = Pod::from_bytes(&pod_bytes) else {
        let msg = "cannot build PipeWire audio format pod".to_string();
        shared.borrow_mut().fail_ready(msg.clone());
        *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
        drop(stream_listener);
        drop(core_listener);
        drop(stop_attached);
        drop(stream);
        drop(core);
        drop(context);
        drop(mainloop);
        let _ = std::fs::remove_file(path);
        return;
    };
    let mut params = [pod];
    // Omit RT_PROCESS so `process` runs on this thread instead of the graph's
    // realtime thread, keeping disk writes off the audio clock.
    if let Err(e) = stream.connect(
        Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let msg = format!("cannot connect PipeWire stream: {e}");
        shared.borrow_mut().fail_ready(msg.clone());
        *why.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
        drop(stream_listener);
        drop(core_listener);
        drop(stop_attached);
        drop(stream);
        drop(core);
        drop(context);
        drop(mainloop);
        let _ = std::fs::remove_file(path);
        return;
    }

    match core.sync(0) {
        Ok(seq) => shared.borrow_mut().sync_seq = Some(seq),
        Err(_) => shared.borrow_mut().finish_ready_ok(),
    }

    mainloop.run();

    // Unregister hooks before destroying PipeWire objects.
    drop(stream_listener);
    drop(core_listener);
    drop(stop_attached);
    drop(stream);
    drop(core);
    drop(context);
    drop(mainloop);

    let mut st = shared.borrow_mut();
    let written = st.written;
    if let Err(e) = finish_wav(&mut st.writer, written) {
        if st.failed.is_none() {
            st.failed = Some(format!("closing {}: {e}", path.display()));
        }
    }
    if let Some(tx) = st.ready.take() {
        let msg = st
            .failed
            .clone()
            .unwrap_or_else(|| "PipeWire stream closed before opening".into());
        let _ = tx.send(Err(anyhow!(msg)));
    }
    if !st.stopping {
        *why.lock().unwrap_or_else(|e| e.into_inner()) = st.failed.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn build_format_pod_roundtrips() {
        let bytes = build_format_pod();
        let pod = Pod::from_bytes(&bytes).expect("valid pod");
        let (media_type, media_subtype) = format_utils::parse_format(pod).unwrap();
        assert_eq!(media_type, MediaType::Audio);
        assert_eq!(media_subtype, MediaSubtype::Raw);
        let mut info = AudioInfoRaw::new();
        info.parse(pod).unwrap();
        assert_eq!(info.format(), AudioFormat::S16LE);
        assert_eq!(info.rate(), pcm::RATE);
        assert_eq!(info.channels(), 1);
    }

    #[test]
    fn slice_buffer_bytes_respects_offset_and_bounds() {
        let buf = [1u8, 2, 3, 4, 5, 6];
        assert_eq!(slice_buffer_bytes(&buf, 0, 4), &[1, 2, 3, 4]);
        assert_eq!(slice_buffer_bytes(&buf, 2, 3), &[3, 4, 5]);
        assert_eq!(slice_buffer_bytes(&buf, 4, 100), &[5, 6]);
        assert_eq!(slice_buffer_bytes(&buf, 10, 4), &[] as &[u8]);
        assert_eq!(slice_buffer_bytes(&buf, u32::MAX, u32::MAX), &[] as &[u8]);
    }

    #[test]
    fn convert_samples_fast_and_resampled() {
        // S16LE 16 kHz mono passthrough trims trailing odd byte.
        let mut fmt = FormatState::default();
        assert_eq!(
            convert_samples(&[1, 2, 3, 4, 5], &mut fmt),
            vec![1, 2, 3, 4]
        );

        // S16LE 48 kHz stereo -> 16 kHz mono averages 6 samples per output.
        let mut fmt = FormatState {
            format: AudioFormat::S16LE,
            resampler: Some(pcm::Mono16k::new(48_000, 2)),
        };
        let s16: Vec<u8> = std::iter::repeat_n(16_384i16, 48_000 * 2)
            .flat_map(i16::to_le_bytes)
            .collect();
        let out = convert_samples(&s16, &mut fmt);
        assert!((out.len() / 2) as i64 >= 15_999 && (out.len() / 2) as i64 <= 16_001);
        let sample = i16::from_le_bytes([out[out.len() / 2], out[out.len() / 2 + 1]]);
        assert!((sample - 16_384).abs() <= 2, "{sample}");

        // F32LE 48 kHz stereo -> 16 kHz mono.
        let mut fmt = FormatState {
            format: AudioFormat::F32LE,
            resampler: Some(pcm::Mono16k::new(48_000, 2)),
        };
        let f32s: Vec<u8> = std::iter::repeat_n(0.25f32, 48_000 * 2)
            .flat_map(f32::to_le_bytes)
            .collect();
        let out = convert_samples(&f32s, &mut fmt);
        let sample = i16::from_le_bytes([out[out.len() / 2], out[out.len() / 2 + 1]]);
        assert!((sample - 8_192).abs() <= 2, "{sample}");

        // S32LE 48 kHz mono -> 16 kHz mono.
        let mut fmt = FormatState {
            format: AudioFormat::S32LE,
            resampler: Some(pcm::Mono16k::new(48_000, 1)),
        };
        let s32: Vec<u8> = std::iter::repeat_n(536_870_912i32, 48_000)
            .flat_map(i32::to_le_bytes)
            .collect();
        let out = convert_samples(&s32, &mut fmt);
        let sample = i16::from_le_bytes([out[out.len() / 2], out[out.len() / 2 + 1]]);
        assert!((sample - 8_192).abs() <= 2, "{sample}");
    }

    #[test]
    fn wav_header_is_private_and_finalizes() {
        let dir = std::env::temp_dir().join(format!("logbook-pwcap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chunk-001-100000.wav");
        let mut w = create_wav(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");

        let data = vec![0u8; 32_000];
        w.write_all(&data).unwrap();
        w.flush().unwrap();
        let mid = media::read_wav(&path).unwrap();
        assert!(!mid.sized);
        assert!((mid.secs() - 1.0).abs() < 0.01);

        finish_wav(&mut w, data.len() as u64).unwrap();
        drop(w);
        let done = media::read_wav(&path).unwrap();
        assert!(done.sized);
        assert!((done.secs() - 1.0).abs() < 0.01);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_without_pipewire_fails_cleanly_without_leaving_file() {
        let _g = crate::TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("PIPEWIRE_REMOTE");
        std::env::set_var("PIPEWIRE_REMOTE", "/nonexistent/pipewire");
        let dir = std::env::temp_dir().join(format!("logbook-pwcap-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chunk-001-100000.wav");
        let res = start("", &path);
        match prev {
            Some(v) => std::env::set_var("PIPEWIRE_REMOTE", v),
            None => std::env::remove_var("PIPEWIRE_REMOTE"),
        }
        assert!(res.is_err());
        assert!(!path.exists(), "failed connect should leave no WAV file");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
