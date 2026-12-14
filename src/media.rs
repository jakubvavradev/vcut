//! All media I/O goes through ffmpeg/ffprobe subprocesses (see ARCHITECTURE.md).
use serde_json::Value;
use std::ffi::OsStr;
use std::io::{BufReader, ErrorKind, Read};
use std::process::{Child, ChildStdout, Command, Stdio};

pub type Err = Box<dyn std::error::Error + Send + Sync>;
pub type Res<T> = Result<T, Err>;

/// Length of one audio analysis window in seconds (10 ms).
pub const AUDIO_WIN: f64 = 0.01;
const AUDIO_RATE: usize = 16_000;

#[derive(Debug, Clone)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    pub fps_num: u64,
    pub fps_den: u64,
    pub vfr: bool,
    pub duration: f64,
    /// start_time of the video stream; every vcut timestamp is relative to it
    pub start: f64,
    pub vcodec: String,
    /// (codec, sample_rate, channels)
    pub audio: Option<(String, u64, u64)>,
}

impl Probe {
    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den as f64
    }
    /// Timestamp of frame n (CFR contract: t = n * den / num).
    pub fn frame_time(&self, n: u64) -> f64 {
        n as f64 * self.fps_den as f64 / self.fps_num as f64
    }
    /// "852f" (frame), "14.2s" / "14.2" (seconds), "300ms" → nearest frame index.
    pub fn parse_frame(&self, s: &str) -> Res<u64> {
        let s = s.trim();
        let bad = || format!("bad time '{s}' (use 14.2s, 300ms or 852f)");
        if let Some(f) = s.strip_suffix('f') {
            return Ok(f.parse().map_err(|_| bad())?);
        }
        let secs: f64 = match s.strip_suffix("ms") {
            Some(v) => v.parse::<f64>().map_err(|_| bad())? / 1000.0,
            None => s.strip_suffix('s').unwrap_or(s).parse().map_err(|_| bad())?,
        };
        if secs < 0.0 {
            return Err(bad().into());
        }
        Ok((secs * self.fps()).round() as u64)
    }
    /// Estimated frame count (exact count needs a full decode, see inspect).
    pub fn frame_count(&self) -> u64 {
        (self.duration * self.fps()).floor() as u64
    }
}

fn run<S: AsRef<OsStr>>(cmd: &str, args: impl IntoIterator<Item = S>) -> Res<Vec<u8>> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e} (is ffmpeg installed?)"))?;
    if !out.status.success() {
        return Err(format!("{cmd}: {}", String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(out.stdout)
}

/// Runs ffmpeg and calls `f` for every complete `chunk`-sized block of stdout,
/// so whole videos are analysed in constant memory. Returns the block count.
pub fn ffmpeg_stream<S: AsRef<OsStr>>(
    args: impl IntoIterator<Item = S>,
    chunk: usize,
    mut f: impl FnMut(&[u8]),
) -> Res<u64> {
    let mut child = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg: {e} (is ffmpeg installed?)"))?;
    let mut out = BufReader::with_capacity(1 << 16, child.stdout.take().expect("piped stdout"));
    let mut buf = vec![0u8; chunk];
    let mut n = 0;
    loop {
        match out.read_exact(&mut buf) {
            Ok(()) => {
                f(&buf);
                n += 1;
            }
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
    }
    let o = child.wait_with_output()?;
    if !o.status.success() {
        return Err(format!("ffmpeg: {}", String::from_utf8_lossy(&o.stderr).trim()).into());
    }
    Ok(n)
}

fn rational(s: &str) -> Option<(u64, u64)> {
    let (a, b) = s.split_once('/')?;
    let (a, b) = (a.parse().ok()?, b.parse().ok()?);
    (a > 0 && b > 0).then_some((a, b))
}

fn fnum(v: &Value) -> Option<f64> {
    v.as_str()?.parse().ok()
}

pub fn probe(path: &str) -> Res<Probe> {
    let out = run("ffprobe", ["-v", "error", "-show_streams", "-show_format", "-of", "json", path])?;
    let j: Value = serde_json::from_slice(&out)?;
    let streams = j["streams"].as_array().cloned().unwrap_or_default();
    let v = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .ok_or_else(|| format!("{path}: no video stream"))?;
    let r = v["r_frame_rate"].as_str().and_then(rational);
    let avg = v["avg_frame_rate"].as_str().and_then(rational);
    // avg is computed from duration and is often a noisy fraction (7232000/120653); prefer the
    // nominal r_frame_rate when they agree within 1%, otherwise the stream is VFR
    let close = |(a, b): (u64, u64), (c, d): (u64, u64)| ((a * d) as f64 / (b * c) as f64 - 1.0).abs() < 0.01;
    let vfr = matches!((r, avg), (Some(r), Some(a)) if !close(r, a));
    let (fps_num, fps_den) = if vfr { avg } else { r.or(avg) }.ok_or("unknown frame rate")?;
    // phone video: stored landscape + display matrix; ffmpeg autorotates on decode, so report display size
    let rot = v["side_data_list"].as_array().into_iter().flatten().find_map(|d| d["rotation"].as_f64())
        .or_else(|| fnum(&v["tags"]["rotate"])).unwrap_or(0.0);
    let (sw, sh) = (v["width"].as_u64().unwrap_or(0) as u32, v["height"].as_u64().unwrap_or(0) as u32);
    let (width, height) = if (rot.abs() as i64) % 180 == 90 { (sh, sw) } else { (sw, sh) };
    Ok(Probe {
        width,
        height,
        fps_num,
        fps_den,
        vfr,
        duration: fnum(&j["format"]["duration"]).or(fnum(&v["duration"])).unwrap_or(0.0),
        start: fnum(&v["start_time"]).unwrap_or(0.0),
        vcodec: v["codec_name"].as_str().unwrap_or("?").into(),
        audio: streams.iter().find(|s| s["codec_type"] == "audio").map(|a| {
            (
                a["codec_name"].as_str().unwrap_or("?").to_string(),
                fnum(&a["sample_rate"]).unwrap_or(0.0) as u64,
                a["channels"].as_u64().unwrap_or(0),
            )
        }),
    })
}

/// Keyframe timestamps (relative to video start) from packet flags, no decoding.
pub fn keyframes(path: &str, start: f64) -> Res<Vec<f64>> {
    let out = run("ffprobe", [
        "-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0", path,
    ])?;
    let mut k: Vec<f64> = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| {
            let (t, flags) = l.split_once(',')?;
            // 'D' = discarded by the edit list (pre-roll), never shown
            if flags.starts_with('K') && !flags.contains('D') { t.parse::<f64>().ok() } else { None }
        })
        .map(|t| t - start)
        .collect();
    k.sort_by(f64::total_cmp);
    Ok(k)
}

/// Frame-accurate decode of `count` consecutive frames starting at frame index `start`,
/// scaled to w x h RGB24. Seeks half a frame early with input -ss (ffmpeg demuxes from the
/// previous keyframe, decodes and discards up to the target), so the first returned frame
/// is exactly frame `start` even mid-GOP and with B-frames.
pub fn frames(path: &str, p: &Probe, start: u64, count: u64, w: u32, h: u32) -> Res<Vec<Vec<u8>>> {
    let mut r = FrameReader::open(path, p, start, &format!("scale={w}:{h}:flags=area,format=rgb24"))?;
    let mut v = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let mut b = vec![0u8; (w * h * 3) as usize];
        if !r.read(&mut b)? {
            break;
        }
        v.push(b);
    }
    Ok(v)
}

/// Pull-based sequential decoder starting exactly at frame `start` (see frames()).
/// `vf` must end in a fixed-size rgb24 format; the caller knows the frame byte size.
pub struct FrameReader {
    child: Child,
    out: BufReader<ChildStdout>,
    /// index of the frame the next read() returns
    pub next: u64,
}

impl FrameReader {
    pub fn open(path: &str, p: &Probe, start: u64, vf: &str) -> Res<Self> {
        let t = ((start as f64 - 0.5) * p.fps_den as f64 / p.fps_num as f64).max(0.0);
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-ss", &format!("{t:.6}"), "-i", path, "-map", "0:v:0"])
            .args(["-fps_mode", "passthrough", "-vf", vf, "-f", "rawvideo", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e} (is ffmpeg installed?)"))?;
        let out = BufReader::with_capacity(1 << 20, child.stdout.take().expect("piped stdout"));
        Ok(FrameReader { child, out, next: start })
    }

    /// Fills buf with the next frame; false at end of stream.
    pub fn read(&mut self, buf: &mut [u8]) -> Res<bool> {
        match self.out.read_exact(buf) {
            Ok(()) => {
                self.next += 1;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// First frame of any image/video ffmpeg can read, through filter `vf`, as `bytes` raw bytes.
pub fn decode_still(path: &str, vf: &str, bytes: usize) -> Res<Vec<u8>> {
    let mut out = None;
    ffmpeg_stream(["-i", path, "-frames:v", "1", "-vf", vf, "-f", "rawvideo", "-"], bytes, |b| out = Some(b.to_vec()))?;
    out.ok_or_else(|| format!("{path}: could not decode an image").into())
}

/// Mono 16 kHz samples of the first audio stream for [t0, t0+dur).
pub fn audio_samples(path: &str, t0: f64, dur: f64) -> Res<Vec<i16>> {
    let mut v = Vec::new();
    ffmpeg_stream(
        [
            "-ss", &format!("{t0:.6}"), "-t", &format!("{dur:.6}"), "-i", path, "-map", "0:a:0",
            "-ac", "1", "-ar", &AUDIO_RATE.to_string(), "-f", "s16le", "-",
        ],
        2,
        |b| v.push(i16::from_le_bytes([b[0], b[1]])),
    )?;
    Ok(v)
}

pub const SAMPLE_RATE: f64 = AUDIO_RATE as f64;

/// RMS loudness in dBFS per AUDIO_WIN window of the first audio stream (mono mixdown).
/// `range` = (start, duration) in seconds, None = whole file.
pub fn audio_db(path: &str, range: Option<(f64, f64)>) -> Res<Vec<f32>> {
    let n = (AUDIO_RATE as f64 * AUDIO_WIN) as usize;
    let mut db = Vec::new();
    let mut args: Vec<String> = vec![];
    if let Some((t0, d)) = range {
        args.extend(["-ss".into(), format!("{t0:.6}"), "-t".into(), format!("{d:.6}")]);
    }
    args.extend(["-i", path, "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "s16le", "-"].map(String::from));
    ffmpeg_stream(
        args,
        n * 2,
        |b| {
            let sq: f64 = b
                .chunks_exact(2)
                .map(|c| (i16::from_le_bytes([c[0], c[1]]) as f64 / 32768.0).powi(2))
                .sum();
            db.push((20.0 * (sq / n as f64).sqrt().max(1e-5).log10()) as f32);
        },
    )?;
    Ok(db)
}

#[cfg(test)]
pub(crate) mod test_util {
    pub fn ff(args: &[&str]) {
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "fixture generation failed");
    }

    pub fn tmp(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("vcut-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name).to_string_lossy().into_owned()
    }

/// Generates a fixture once per test process (tests run in parallel).
    fn fixture(name: &str, args: &[&str]) -> String {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let f = tmp(name);
        if !std::path::Path::new(&f).exists() {
            let part = tmp(&format!("part-{name}"));
            let mut a = args.to_vec();
            a.extend(["-f", "mp4", &part]);
            ff(&a);
            std::fs::rename(&part, &f).unwrap();
        }
        f
    }

    /// 26 frames 64x64 @25fps, frame N has luma 16+8N; GOP 10 with B-frames.
    pub fn ramp() -> String {
        fixture("ramp.mp4", &[
            "-f", "lavfi", "-i", "color=c=black:s=64x64:r=25:d=1.04,format=yuv420p,geq=lum='16+8*N':cb=128:cr=128",
            "-c:v", "libx264", "-qp", "0", "-g", "10", "-bf", "2", "-pix_fmt", "yuv420p",
        ])
    }

    /// 4 s @25fps: red 2 s then blue 2 s; audio: tone 0–1 s, silence 1–2.5 s, tone 2.5–4 s.
    pub fn scene() -> String {
        fixture("scene.mp4", &[
            "-f", "lavfi", "-i", "color=c=red:s=128x72:r=25:d=2",
            "-f", "lavfi", "-i", "color=c=blue:s=128x72:r=25:d=2",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=1",
            "-f", "lavfi", "-i", "aevalsrc=exprs=0:s=44100:d=1.5",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=1.5",
            "-filter_complex", "[0][1]concat=n=2:v=1:a=0[v];[2][3][4]concat=n=3:v=0:a=1[a]",
            "-map", "[v]", "-map", "[a]", "-c:v", "libx264", "-g", "25", "-pix_fmt", "yuv420p", "-c:a", "aac",
        ])
    }

    /// 3 s testsrc2 320x180 @30fps + 300 Hz tone.
    pub fn tsrc() -> String {
        fixture("tsrc.mp4", &[
            "-f", "lavfi", "-i", "testsrc2=s=320x180:r=30:d=3", "-f", "lavfi", "-i", "sine=frequency=300:duration=3",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest",
        ])
    }

    /// RGB value → ramp frame index
    pub fn level(px: u8) -> u64 {
        (px as f64 / (8.0 * 255.0 / 219.0)).round() as u64
    }

    #[test]
    fn rotated_reports_display_size() {
        let f = tmp("rot.mp4");
        ff(&["-display_rotation", "90", "-i", &tsrc(), "-c", "copy", &f]);
        let p = crate::media::probe(&f).unwrap();
        assert_eq!((p.width, p.height), (180, 320));
        let fr = crate::media::frames(&f, &p, 0, 1, 180, 320).unwrap();
        assert_eq!(fr[0].len(), 180 * 320 * 3);
    }

    #[test]
    fn parse_frame() {
        let p = crate::media::probe(&ramp()).unwrap();
        assert_eq!(p.parse_frame("12f").unwrap(), 12);
        assert_eq!(p.parse_frame("0.5s").unwrap(), 13);
        assert_eq!(p.parse_frame("0.48").unwrap(), 12);
        assert_eq!(p.parse_frame("40ms").unwrap(), 1);
        assert!(p.parse_frame("abc").is_err());
    }
}
