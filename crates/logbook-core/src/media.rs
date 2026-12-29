//! Just enough of WAV and MP4 to know how long a recording is, and to cut a
//! meeting chunk at a mark.

use anyhow::{anyhow, Result};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// The format of a PCM WAV file and where its samples are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wav {
    pub rate: u32,
    pub channels: u16,
    pub bits: u16,
    /// Byte offset of the first sample.
    pub data_at: u64,
    /// Bytes of samples. pw-record writes the size when it stops; while it
    /// records (or after a crash) the header says 0 or too much, so this
    /// is taken from the file size instead.
    pub data_len: u64,
    /// The header says how many bytes of samples there are. Other readers
    /// believe the header: to them a file without it is silent.
    pub sized: bool,
}

impl Wav {
    pub fn bytes_per_sec(&self) -> u64 {
        self.rate as u64 * self.channels as u64 * (self.bits as u64 / 8).max(1)
    }

    pub fn block(&self) -> u64 {
        self.channels as u64 * (self.bits as u64 / 8).max(1)
    }

    pub fn secs(&self) -> f64 {
        let bps = self.bytes_per_sec();
        if bps == 0 {
            0.0
        } else {
            self.data_len as f64 / bps as f64
        }
    }
}

/// Reads the header of a RIFF WAV, given the first bytes and the file size.
pub fn parse_wav(head: &[u8], file_len: u64) -> Option<Wav> {
    if head.len() < 12 || &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let u16_at = |i: usize| Some(u16::from_le_bytes(head.get(i..i + 2)?.try_into().ok()?));
    let u32_at = |i: usize| Some(u32::from_le_bytes(head.get(i..i + 4)?.try_into().ok()?));
    let mut at = 12usize;
    let mut fmt: Option<(u16, u32, u16)> = None;
    while at + 8 <= head.len() {
        let id = &head[at..at + 4];
        let size = u32_at(at + 4)? as u64;
        let body = at + 8;
        if id == b"fmt " {
            fmt = Some((u16_at(body + 2)?, u32_at(body + 4)?, u16_at(body + 14)?));
        } else if id == b"data" {
            let (channels, rate, bits) = fmt?;
            let data_at = body as u64;
            let on_disk = file_len.saturating_sub(data_at);
            let sized = size != 0 && size != u32::MAX as u64 && size <= on_disk;
            let data_len = if sized { size } else { on_disk };
            let w = Wav {
                rate,
                channels,
                bits,
                data_at,
                data_len,
                sized,
            };
            let block = w.block();
            return Some(Wav {
                data_len: data_len - data_len % block.max(1),
                ..w
            });
        }
        at = body + size as usize + (size as usize & 1);
    }
    None
}

pub fn read_wav(path: &Path) -> Option<Wav> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut head = vec![0u8; 4096.min(len as usize)];
    f.read_exact(&mut head).ok()?;
    parse_wav(&head, len)
}

/// Returns `(duration_secs, peak_window_rms_0_to_1)` for a 16-bit PCM WAV
/// file, taking the loudest ~200 ms window so brief quiet speech in a longer
/// clip is not drowned out by silence.
pub fn wav_stats(path: &Path) -> Option<(f64, f32)> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut head = vec![0u8; 4096.min(len as usize)];
    f.read_exact(&mut head).ok()?;
    let wav = parse_wav(&head, len)?;
    let secs = wav.secs();
    if wav.data_len == 0 || wav.bits != 16 {
        return Some((secs, 0.0));
    }
    f.seek(SeekFrom::Start(wav.data_at)).ok()?;
    let window_samples = ((wav.rate as u64 * wav.channels.max(1) as u64) / 5).max(1);
    let mut remaining = wav.data_len.min(32 * 1024 * 1024);
    let mut buf = vec![0u8; 16 * 1024];
    let mut win_sum_sq = 0.0f64;
    let mut win_count = 0u64;
    let mut max_rms = 0.0f32;
    let mut leftover: Option<u8> = None;
    let mut push_sample = |pair: [u8; 2]| {
        let s = i16::from_le_bytes(pair) as f64 / 32768.0;
        win_sum_sq += s * s;
        win_count += 1;
        if win_count >= window_samples {
            let rms = (win_sum_sq / win_count as f64).sqrt() as f32;
            if rms > max_rms {
                max_rms = rms;
            }
            win_sum_sq = 0.0;
            win_count = 0;
        }
    };
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = f.read(&mut buf[..want]).ok()?;
        if n == 0 {
            break;
        }
        remaining -= n as u64;
        let mut slice = &buf[..n];
        if let Some(prev) = leftover.take() {
            push_sample([prev, slice[0]]);
            slice = &slice[1..];
        }
        let (pairs, rem) = slice.as_chunks::<2>();
        for &pair in pairs {
            push_sample(pair);
        }
        if let Some(&b) = rem.first() {
            leftover = Some(b);
        }
    }
    if win_count > 0 {
        let rms = (win_sum_sq / win_count as f64).sqrt() as f32;
        if rms > max_rms {
            max_rms = rms;
        }
    }
    Some((secs, max_rms))
}

/// A canonical 44-byte PCM header.
pub fn wav_header(rate: u32, channels: u16, bits: u16, data_len: u32) -> Vec<u8> {
    let block = channels as u32 * (bits as u32 / 8);
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + data_len).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * block).to_le_bytes());
    h.extend_from_slice(&(block as u16).to_le_bytes());
    h.extend_from_slice(&bits.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_len.to_le_bytes());
    h
}

/// Creates a file only the user can read: it holds what was said.
fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Copies `from..to` seconds of a WAV into a new file with a clean header.
pub fn slice_wav(src: &Path, from: f64, to: f64, dst: &Path) -> Result<()> {
    let w = read_wav(src).ok_or_else(|| anyhow!("{} is not a WAV file", src.display()))?;
    let bps = w.bytes_per_sec() as f64;
    let block = w.block();
    let at = |t: f64| {
        let b = (t.max(0.0) * bps) as u64;
        (b - b % block).min(w.data_len)
    };
    let (a, b) = (at(from), at(to));
    let len = b.saturating_sub(a);
    let mut f = std::fs::File::open(src)?;
    f.seek(SeekFrom::Start(w.data_at + a))?;
    let mut out = private_file(dst)?;
    out.write_all(&wav_header(w.rate, w.channels, w.bits, len as u32))?;
    std::io::copy(&mut f.take(len), &mut out)?;
    Ok(())
}

/// Cached WAV header metadata for repeated tail loudness reads on a growing file.
#[derive(Debug, Clone)]
pub struct WavCache {
    path: std::path::PathBuf,
    wav: Wav,
    last_len: u64,
    #[cfg(unix)]
    ino: u64,
}

fn read_tail_bytes(path: &Path, cache: &mut Option<WavCache>, window_secs: f64) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    let len = meta.len();
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    let cached_wav = cache.as_ref().and_then(|c| {
        if c.path != path || len < c.last_len || len < c.wav.data_at {
            return None;
        }
        #[cfg(unix)]
        if c.ino != ino {
            return None;
        }
        if c.wav.sized && len != c.last_len {
            return None;
        }
        let on_disk = len.saturating_sub(c.wav.data_at);
        let raw_len = if c.wav.sized {
            c.wav.data_len.min(on_disk)
        } else {
            on_disk
        };
        let block = c.wav.block().max(1);
        Some(Wav {
            data_len: raw_len - raw_len % block,
            ..c.wav
        })
    });
    let w = match cached_wav {
        Some(w) => {
            if let Some(c) = cache.as_mut() {
                c.last_len = len;
            }
            w
        }
        None => {
            let mut head = vec![0u8; 4096.min(len as usize)];
            f.read_exact(&mut head).ok()?;
            let w = parse_wav(&head, len)?;
            *cache = Some(WavCache {
                path: path.to_path_buf(),
                wav: w,
                last_len: len,
                #[cfg(unix)]
                ino,
            });
            w
        }
    };
    if w.bits != 16 {
        return None;
    }
    let want = ((window_secs * w.bytes_per_sec() as f64) as u64).min(w.data_len);
    let want = want - want % 2;
    if want == 0 {
        return Some(vec![]);
    }
    f.seek(SeekFrom::Start(w.data_at + w.data_len - want))
        .ok()?;
    let mut buf = vec![0u8; want as usize];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// The loudness of the last `secs` of a 16-bit WAV as 0 to 1, reusing a
/// cached header while the same file grows.
pub fn tail_level_cached(path: &Path, cache: &mut Option<WavCache>, secs: f64) -> Option<f64> {
    let buf = read_tail_bytes(path, cache, secs)?;
    if buf.is_empty() {
        return Some(0.0);
    }
    Some(level(&buf))
}

/// The loudness of the last `secs` of a 16-bit WAV as 0 to 1 (RMS against
/// full scale, on a gentle curve so speech fills the meter).
pub fn tail_level(path: &Path, secs: f64) -> Option<f64> {
    tail_level_cached(path, &mut None, secs)
}

/// Multi-bar loudness envelope over the last `window_secs` of a 16-bit WAV,
/// split into `bars` equal buckets (0..1 each), reusing a cached header while
/// the same file grows. Empty when unreadable.
pub fn tail_levels_cached(
    path: &Path,
    cache: &mut Option<WavCache>,
    bars: usize,
    window_secs: f64,
) -> Vec<f64> {
    if bars == 0 {
        return vec![];
    }
    let Some(buf) = read_tail_bytes(path, cache, window_secs) else {
        return vec![];
    };
    if buf.is_empty() {
        return vec![0.0; bars];
    }
    let samples = buf.len() / 2;
    let bucket_samples = (samples / bars).max(1);
    (0..bars)
        .map(|i| {
            let a = (i * bucket_samples).min(samples) * 2;
            let b = if i + 1 == bars {
                samples * 2
            } else {
                ((i + 1) * bucket_samples).min(samples) * 2
            };
            level(&buf[a..b])
        })
        .collect()
}

/// Multi-bar loudness envelope over the last `window_secs` of a 16-bit WAV,
/// split into `bars` equal buckets (0..1 each). Empty when unreadable.
pub fn tail_levels(path: &Path, bars: usize, window_secs: f64) -> Vec<f64> {
    tail_levels_cached(path, &mut None, bars, window_secs)
}

/// RMS of little-endian 16-bit samples, on a curve.
pub fn level(pcm: &[u8]) -> f64 {
    let n = pcm.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let sum: f64 = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            let v = i16::from_le_bytes(*c) as f64 / 32768.0;
            v * v
        })
        .sum();
    let rms = (sum / n as f64).sqrt();
    // -60 dBFS reads as silent, -6 dBFS as full.
    let db = 20.0 * rms.max(1e-9).log10();
    ((db + 60.0) / 54.0).clamp(0.0, 1.0)
}

/// Parses timescale and duration from an `mvhd` box body.
fn parse_mvhd(mvhd: &[u8]) -> Option<f64> {
    let version = *mvhd.first()?;
    let (scale, duration) = if version == 1 {
        let s = u32::from_be_bytes(mvhd.get(20..24)?.try_into().ok()?);
        let d = u64::from_be_bytes(mvhd.get(24..32)?.try_into().ok()?);
        (s, d)
    } else {
        let s = u32::from_be_bytes(mvhd.get(12..16)?.try_into().ok()?);
        let d = u32::from_be_bytes(mvhd.get(16..20)?.try_into().ok()?) as u64;
        (s, d)
    };
    (scale > 0).then_some(duration as f64 / scale as f64)
}

/// The length of an MP4 from its `moov/mvhd` box.
pub fn parse_mp4(data: &[u8]) -> Option<f64> {
    parse_mvhd(find_box(data, &[b"moov", b"mvhd"])?)
}

/// The body of the box at `path`, searching only the top level of each.
fn find_box<'a>(mut data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    for want in path {
        let mut found = None;
        let mut at = 0usize;
        while at + 8 <= data.len() {
            let size32 = u32::from_be_bytes(data[at..at + 4].try_into().ok()?) as u64;
            let kind = &data[at + 4..at + 8];
            let (head, size) = match size32 {
                1 => (
                    16usize,
                    u64::from_be_bytes(data.get(at + 8..at + 16)?.try_into().ok()?),
                ),
                0 => (8usize, (data.len() - at) as u64),
                n => (8usize, n),
            };
            if size < head as u64 {
                return None;
            }
            // A size that runs past the box around it (or past u64) ends there.
            let end = (at as u64).saturating_add(size).min(data.len() as u64) as usize;
            if kind == *want {
                found = Some(&data[at + head..end]);
                break;
            }
            at = end;
        }
        data = found?;
    }
    Some(data)
}

/// Finds the body byte range `(start, end)` of `want` within `[range_start, range_end)`.
fn find_box_in_file(
    f: &mut std::fs::File,
    range_start: u64,
    range_end: u64,
    want: &[u8; 4],
) -> Option<(u64, u64)> {
    let mut at = range_start;
    let mut h = [0u8; 16];
    while at
        .checked_add(8)
        .is_some_and(|head_end| head_end <= range_end)
    {
        let avail = (range_end - at).min(16) as usize;
        f.seek(SeekFrom::Start(at)).ok()?;
        f.read_exact(&mut h[..avail]).ok()?;
        let size32 = u32::from_be_bytes(h[0..4].try_into().ok()?) as u64;
        let (head, size) = match size32 {
            1 => {
                if avail < 16 {
                    return None;
                }
                (16u64, u64::from_be_bytes(h[8..16].try_into().ok()?))
            }
            0 => (8u64, range_end - at),
            s => (8u64, s),
        };
        if size < head {
            return None;
        }
        // Corrupt or hostile: a size past the parent box leaves nothing to read.
        let box_end = at.checked_add(size)?;
        if box_end > range_end {
            return None;
        }
        if &h[4..8] == want {
            return Some((at + head, box_end));
        }
        at = box_end;
    }
    None
}

/// Converts a slurp/lineside region (`X,Y WxH`) into gpu-screen-recorder's
/// `WxH+X+Y` format. Allows negative offsets for multi-monitor layouts and
/// rejects zero dimensions or malformed input.
pub fn slurp_to_gsr_region(geometry: &str) -> Option<String> {
    let mut parts = geometry.split_whitespace();
    let pos = parts.next()?;
    let size = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (x_str, y_str) = pos.split_once(',')?;
    let (w_str, h_str) = size.split_once('x').or_else(|| size.split_once('X'))?;
    let x: i32 = x_str.parse().ok()?;
    let y: i32 = y_str.parse().ok()?;
    let w: u32 = w_str.parse().ok()?;
    let h: u32 = h_str.parse().ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    Some(format!("{w}x{h}+{x}+{y}"))
}

/// Reads an MP4's length without loading the media or the full `moov` box:
/// seeks directly to `moov/mvhd` and reads only its header fields.
pub fn read_mp4(path: &Path) -> Option<f64> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let (moov_start, moov_end) = find_box_in_file(&mut f, 0, len, b"moov")?;
    let (mvhd_start, mvhd_end) = find_box_in_file(&mut f, moov_start, moov_end, b"mvhd")?;
    let mvhd_len = (mvhd_end - mvhd_start).min(32) as usize;
    let mut buf = [0u8; 32];
    f.seek(SeekFrom::Start(mvhd_start)).ok()?;
    f.read_exact(&mut buf[..mvhd_len]).ok()?;
    parse_mvhd(&buf[..mvhd_len])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in a folder of its own, removed by `done`.
    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("logbook-media-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    fn done(p: &std::path::Path) {
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn reads_a_finished_wav() {
        let mut f = wav_header(16000, 1, 16, 64000);
        f.extend(std::iter::repeat_n(0u8, 64000));
        let w = parse_wav(&f, f.len() as u64).unwrap();
        assert_eq!(w.rate, 16000);
        assert_eq!(w.data_at, 44);
        assert_eq!(w.secs(), 2.0);
    }

    #[test]
    fn reads_a_wav_still_being_written() {
        // pw-record leaves the sizes at 0 until it stops.
        let mut f = wav_header(16000, 1, 16, 0);
        f.extend(std::iter::repeat_n(0u8, 32001));
        let w = parse_wav(&f, f.len() as u64).unwrap();
        assert_eq!(w.data_len, 32000);
        assert_eq!(w.secs(), 1.0);
        assert!(!w.sized);
        let mut f = wav_header(16000, 1, 16, 32000);
        f.extend(std::iter::repeat_n(0u8, 32000));
        assert!(parse_wav(&f, f.len() as u64).unwrap().sized);
        assert!(parse_wav(b"RIFF....AVI ", 12).is_none());
    }

    #[test]
    fn slices_at_a_mark() {
        let src = tmp("src.wav");
        let mut f = wav_header(16000, 1, 16, 96000);
        f.extend((0..48000u32).flat_map(|i| (i as i16).to_le_bytes()));
        std::fs::write(&src, &f).unwrap();
        let dst = tmp("cut.wav");
        slice_wav(&src, 1.0, 2.5, &dst).unwrap();
        let w = read_wav(&dst).unwrap();
        assert_eq!(w.secs(), 1.5);
        let bytes = std::fs::read(&dst).unwrap();
        assert_eq!(i16::from_le_bytes([bytes[44], bytes[45]]), 16000);
        slice_wav(&src, 2.5, 99.0, &dst).unwrap();
        assert_eq!(read_wav(&dst).unwrap().secs(), 0.5);
        done(&src);
        done(&dst);
    }

    #[test]
    fn a_chunk_never_closed_slices_into_one_other_readers_can_hear() {
        let src = tmp("open.wav");
        let mut f = wav_header(16000, 1, 16, 0);
        f.extend(std::iter::repeat_n(1u8, 64000));
        std::fs::write(&src, &f).unwrap();
        let w = read_wav(&src).unwrap();
        assert!(!w.sized);
        let dst = tmp("closed.wav");
        slice_wav(&src, 0.0, w.secs(), &dst).unwrap();
        let w = read_wav(&dst).unwrap();
        assert!(w.sized);
        assert_eq!(w.secs(), 2.0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dst).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
        done(&src);
        done(&dst);
    }

    #[test]
    fn levels() {
        assert_eq!(level(&[0, 0, 0, 0]), 0.0);
        let loud: Vec<u8> = (0..1000)
            .flat_map(|i| if i % 2 == 0 { 16000i16 } else { -16000 }.to_le_bytes())
            .collect();
        assert!(level(&loud) > 0.9);
    }

    fn mp4(version: u8, scale: u32, duration: u64) -> Vec<u8> {
        let mut mvhd = vec![version, 0, 0, 0];
        if version == 1 {
            mvhd.extend([0u8; 16]);
            mvhd.extend(scale.to_be_bytes());
            mvhd.extend(duration.to_be_bytes());
        } else {
            mvhd.extend([0u8; 8]);
            mvhd.extend(scale.to_be_bytes());
            mvhd.extend((duration as u32).to_be_bytes());
        }
        mvhd.extend([0u8; 80]);
        let boxed = |kind: &[u8], body: &[u8]| {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend(kind);
            b.extend(body);
            b
        };
        let mut out = boxed(b"ftyp", b"isom\0\0\x02\0");
        out.extend(boxed(b"mdat", &[0u8; 100]));
        out.extend(boxed(b"moov", &boxed(b"mvhd", &mvhd)));
        out
    }

    #[test]
    fn reads_mp4_length() {
        assert_eq!(parse_mp4(&mp4(0, 1000, 134_500)), Some(134.5));
        let p = tmp("cap.mp4");
        std::fs::write(&p, mp4(0, 1000, 134_500)).unwrap();
        assert_eq!(read_mp4(&p), Some(134.5));
        std::fs::write(&p, mp4(1, 90000, 900_000)).unwrap();
        assert_eq!(read_mp4(&p), Some(10.0));
        std::fs::write(&p, b"not a movie").unwrap();
        assert_eq!(read_mp4(&p), None);
        // Sizes that wrap when added to the position.
        for size in [u64::MAX, u64::MAX - 7, u64::MAX - 15] {
            let mut b = vec![0, 0, 0, 16];
            b.extend(b"ftyp\0\0\0\0\0\0\0\0");
            b.extend([0, 0, 0, 1]);
            b.extend(b"free");
            b.extend(size.to_be_bytes());
            std::fs::write(&p, &b).unwrap();
            assert_eq!(read_mp4(&p), None);
            let mut moov = ((b.len() + 8) as u32).to_be_bytes().to_vec();
            moov.extend(b"moov");
            moov.extend(&b);
            assert_eq!(parse_mp4(&moov), None);
        }
        // A moov longer than the file.
        std::fs::write(&p, [&[0, 255, 0, 0][..], b"moov"].concat()).unwrap();
        assert_eq!(read_mp4(&p), None);
        done(&p);
    }

    fn mvhd_body(version: u8, scale: u32, duration: u64) -> Vec<u8> {
        let mut mvhd = vec![version, 0, 0, 0];
        if version == 1 {
            mvhd.extend([0u8; 16]);
            mvhd.extend(scale.to_be_bytes());
            mvhd.extend(duration.to_be_bytes());
        } else {
            mvhd.extend([0u8; 8]);
            mvhd.extend(scale.to_be_bytes());
            mvhd.extend((duration as u32).to_be_bytes());
        }
        mvhd.extend([0u8; 80]);
        mvhd
    }

    fn ext_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = (body.len() + 16) as u64;
        let mut b = vec![0, 0, 0, 1];
        b.extend_from_slice(kind);
        b.extend_from_slice(&size.to_be_bytes());
        b.extend_from_slice(body);
        b
    }

    fn std_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn seeks_mvhd_with_extended_and_truncated_boxes() {
        let p = tmp("seek.mp4");
        // Extended-size moov and mvhd placed after a sibling trak and free box.
        let mut moov_body = std_box(b"trak", &[0u8; 256]);
        moov_body.extend(ext_box(b"mvhd", &mvhd_body(1, 90_000, 1_350_000)));
        let mut data = std_box(b"ftyp", b"isom\0\0\x02\0");
        data.extend(ext_box(b"free", &[0u8; 64]));
        data.extend(ext_box(b"moov", &moov_body));
        std::fs::write(&p, &data).unwrap();
        assert_eq!(read_mp4(&p), Some(15.0));

        // size32 == 0 for both moov and mvhd extends to the enclosing boundary.
        let mut tail_moov = vec![0, 0, 0, 0];
        tail_moov.extend_from_slice(b"moov");
        tail_moov.extend_from_slice(&[0, 0, 0, 0]);
        tail_moov.extend_from_slice(b"mvhd");
        tail_moov.extend_from_slice(&mvhd_body(0, 1000, 42_500));
        std::fs::write(&p, &tail_moov).unwrap();
        assert_eq!(read_mp4(&p), Some(42.5));

        // Truncated mvhd bodies and zero timescale return None.
        for bad_mvhd in [
            vec![0u8; 10],
            vec![1u8; 28],
            mvhd_body(0, 0, 1000),
            mvhd_body(1, 0, 1000),
        ] {
            let b = std_box(b"moov", &std_box(b"mvhd", &bad_mvhd));
            std::fs::write(&p, &b).unwrap();
            assert_eq!(read_mp4(&p), None);
        }

        // Extended-size header with fewer than 16 bytes available.
        let mut short_ext = std_box(b"moov", &[0, 0, 0, 1, b'm', b'v', b'h', b'd', 0, 0]);
        std::fs::write(&p, &short_ext).unwrap();
        assert_eq!(read_mp4(&p), None);

        // Extended size smaller than 16-byte header.
        short_ext = std_box(b"moov", &{
            let mut x = vec![0, 0, 0, 1];
            x.extend_from_slice(b"mvhd");
            x.extend_from_slice(&12u64.to_be_bytes());
            x
        });
        std::fs::write(&p, &short_ext).unwrap();
        assert_eq!(read_mp4(&p), None);

        // mvhd claiming more bytes than its enclosing moov box.
        let mut bad_child = 200u32.to_be_bytes().to_vec();
        bad_child.extend_from_slice(b"mvhd");
        bad_child.extend_from_slice(&mvhd_body(0, 1000, 5000));
        let mut wrapped = ((bad_child.len() - 40 + 8) as u32).to_be_bytes().to_vec();
        wrapped.extend_from_slice(b"moov");
        wrapped.extend_from_slice(&bad_child[..bad_child.len() - 40]);
        std::fs::write(&p, &wrapped).unwrap();
        assert_eq!(read_mp4(&p), None);

        // Sparse file > 4 GiB: extended-size mdat is skipped via seek without reading.
        #[cfg(unix)]
        {
            let ftyp = std_box(b"ftyp", b"isom\0\0\x02\0");
            let mdat_size: u64 = (4u64 << 30) + 1024;
            let moov_at = ftyp.len() as u64 + mdat_size;
            let moov = std_box(b"moov", &std_box(b"mvhd", &mvhd_body(1, 1000, 99_500)));
            let mut f = std::fs::File::create(&p).unwrap();
            f.write_all(&ftyp).unwrap();
            f.write_all(&[0, 0, 0, 1]).unwrap();
            f.write_all(b"mdat").unwrap();
            f.write_all(&mdat_size.to_be_bytes()).unwrap();
            f.seek(SeekFrom::Start(moov_at)).unwrap();
            f.write_all(&moov).unwrap();
            drop(f);
            assert_eq!(read_mp4(&p), Some(99.5));
        }
        done(&p);
    }

    #[test]
    fn tail_level_cache_tracks_growing_and_replaced_wav() {
        let p = tmp("grow.wav");
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&wav_header(16000, 1, 16, 0)).unwrap();
        f.write_all(&vec![0u8; 3200]).unwrap();
        drop(f);

        let mut cache = None;
        let quiet = tail_level_cached(&p, &mut cache, 0.1).unwrap();
        assert_eq!(quiet, 0.0);
        assert!(cache.is_some());

        // Append loud audio without rewriting the header.
        let loud: Vec<u8> = (0..1600)
            .flat_map(|i| if i % 2 == 0 { 16000i16 } else { -16000 }.to_le_bytes())
            .collect();
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&loud).unwrap();
        drop(f);
        let lv = tail_level_cached(&p, &mut cache, 0.1).unwrap();
        assert!(lv > 0.9, "expected loud tail, got {lv}");
        let bars = tail_levels_cached(&p, &mut cache, 5, 0.25);
        assert_eq!(bars.len(), 5);
        assert!(bars[4] > 0.9);

        // Truncate back to silence: cache must invalidate cleanly.
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&wav_header(16000, 1, 16, 0)).unwrap();
        f.write_all(&vec![0u8; 1600]).unwrap();
        drop(f);
        assert_eq!(tail_level_cached(&p, &mut cache, 0.1), Some(0.0));
        done(&p);
    }

    #[test]
    fn converts_slurp_geometry_to_gsr_region() {
        assert_eq!(
            slurp_to_gsr_region("10,20 300x200").as_deref(),
            Some("300x200+10+20")
        );
        assert_eq!(
            slurp_to_gsr_region("  0,0\t1920X1080  ").as_deref(),
            Some("1920x1080+0+0")
        );
        assert_eq!(
            slurp_to_gsr_region("-1920,0 1920x1080").as_deref(),
            Some("1920x1080+-1920+0")
        );
        assert_eq!(slurp_to_gsr_region("10,20 0x200"), None);
        assert_eq!(slurp_to_gsr_region("10,20 300x0"), None);
        assert_eq!(slurp_to_gsr_region("10,20 300x-200"), None);
        assert_eq!(slurp_to_gsr_region("10,20 300x200 extra"), None);
        assert_eq!(slurp_to_gsr_region("10 300x200"), None);
        assert_eq!(slurp_to_gsr_region(""), None);
    }

    #[test]
    fn wav_stats_distinguishes_silence_from_signal() {
        let p = std::env::temp_dir().join(format!("logbook-wstat-{}", std::process::id()));
        let silent = vec![0u8; 16000];
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&wav_header(16000, 1, 16, silent.len() as u32))
            .unwrap();
        f.write_all(&silent).unwrap();
        drop(f);
        let (secs, rms) = wav_stats(&p).unwrap();
        assert!((secs - 0.5).abs() < 0.01, "{secs}");
        assert_eq!(rms, 0.0);

        let loud: Vec<u8> = (0..8000)
            .flat_map(|i| if i % 2 == 0 { 8000i16 } else { -8000 }.to_le_bytes())
            .collect();
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&wav_header(16000, 1, 16, loud.len() as u32))
            .unwrap();
        f.write_all(&loud).unwrap();
        drop(f);
        let (secs, rms) = wav_stats(&p).unwrap();
        assert!((secs - 0.5).abs() < 0.01, "{secs}");
        assert!(rms > 0.2, "{rms}");

        // 5 s of silence + 0.5 s of quiet speech (~-40 dBFS) passes peak-window RMS.
        let mut quiet_clip = vec![0u8; 16000 * 2 * 5];
        quiet_clip.extend((0..8000).flat_map(|_| 328i16.to_le_bytes()));
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&wav_header(16000, 1, 16, quiet_clip.len() as u32))
            .unwrap();
        f.write_all(&quiet_clip).unwrap();
        drop(f);
        let (secs, rms) = wav_stats(&p).unwrap();
        assert!((secs - 5.5).abs() < 0.05, "{secs}");
        assert!(rms > 0.005, "{rms}");
        let _ = std::fs::remove_file(&p);
    }
}
