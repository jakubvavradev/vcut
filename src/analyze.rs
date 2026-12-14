//! `vcut inspect`: metadata + keyframes + scene cuts + silence/speech map as compact JSON.
use crate::media::{self, Res, AUDIO_WIN};
use serde_json::{json, Value};

/// Analysis resolution for scene detection.
const SW: u32 = 64;
const SH: u32 = 36;

pub struct Opts {
    pub scene_threshold: f32,
    pub silence_db: f32,
    pub min_silence: f64,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { scene_threshold: 0.3, silence_db: -40.0, min_silence: 0.3 }
    }
}

fn hist(f: &[u8]) -> [f32; 48] {
    let mut h = [0f32; 48];
    for px in f.chunks_exact(3) {
        for c in 0..3 {
            h[c * 16 + (px[c] >> 4) as usize] += 1.0;
        }
    }
    let n = (f.len() / 3) as f32;
    h.map(|x| x / n)
}

/// 0..1: mean of RGB-histogram distance and mean absolute pixel difference.
pub fn frame_diff(a: &[u8], b: &[u8]) -> f32 {
    let (ha, hb) = (hist(a), hist(b));
    let hd = ha.iter().zip(&hb).map(|(x, y)| (x - y).abs()).sum::<f32>() / 6.0;
    let mad = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() as f32 / a.len() as f32 / 255.0;
    (hd + mad) / 2.0
}

/// Frames whose score crosses `thr`; within `gap` frames only the strongest survives.
// ponytail: fixed threshold, add adaptive (rolling median) if flashes/fast pans cause false cuts
pub fn pick_scenes(scores: &[f32], thr: f32, gap: usize) -> Vec<usize> {
    let mut cuts: Vec<usize> = vec![];
    for (i, &s) in scores.iter().enumerate() {
        if s < thr {
            continue;
        }
        match cuts.last_mut() {
            Some(l) if i - *l < gap => {
                if s > scores[*l] {
                    *l = i
                }
            }
            _ => cuts.push(i),
        }
    }
    cuts
}

/// Runs of windows below `thr` dB lasting at least `min` windows, as [start, end) indices.
pub fn silences(db: &[f32], thr: f32, min: usize) -> Vec<(usize, usize)> {
    let mut out = vec![];
    let mut start = None;
    for (i, &d) in db.iter().chain([f32::INFINITY].iter()).enumerate() {
        if d < thr {
            start.get_or_insert(i);
        } else if let Some(s) = start.take() {
            if i - s >= min {
                out.push((s, i))
            }
        }
    }
    out
}

pub fn complement(iv: &[(usize, usize)], total: usize) -> Vec<(usize, usize)> {
    let mut out = vec![];
    let mut pos = 0;
    for &(s, e) in iv {
        if s > pos {
            out.push((pos, s))
        }
        pos = e;
    }
    if pos < total {
        out.push((pos, total))
    }
    out
}

// ponytail: decodes every frame (≈ decode speed of the codec); add a --fast flag with
// -skip_loop_filter all if long-video inspect is too slow
fn video_scores(path: &str) -> Res<Vec<f32>> {
    let mut prev: Option<Vec<u8>> = None;
    let mut scores = vec![];
    media::ffmpeg_stream(
        [
            "-i", path, "-map", "0:v:0", "-fps_mode", "passthrough",
            "-vf", &format!("scale={SW}:{SH}:flags=area,format=rgb24"), "-f", "rawvideo", "-",
        ],
        (SW * SH * 3) as usize,
        |f| {
            scores.push(prev.as_deref().map_or(0.0, |p| frame_diff(p, f)));
            prev = Some(f.to_vec());
        },
    )?;
    Ok(scores)
}

/// Scene-cut frame indices (full decode at 64x36).
pub fn scene_frames(path: &str, fps: f64, thr: f32) -> Res<Vec<usize>> {
    let scores = video_scores(path)?;
    Ok(pick_scenes(&scores, thr, (0.5 * fps).round().max(1.0) as usize))
}

fn r3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

pub fn inspect(path: &str, o: &Opts) -> Res<Value> {
    let p = media::probe(path)?;
    // three ffmpeg/ffprobe passes in parallel: packets, video decode, audio decode
    let (keys, scores, audio) = std::thread::scope(|s| {
        let k = s.spawn(|| media::keyframes(path, p.start));
        let a = p.audio.is_some().then(|| s.spawn(|| media::audio_db(path, None)));
        let v = video_scores(path);
        (k.join().unwrap(), v, a.map(|h| h.join().unwrap()))
    });
    let scores = scores?;
    let gap = (0.5 * p.fps()).round().max(1.0) as usize;
    let secs = |iv: Vec<(usize, usize)>| -> Vec<[f64; 2]> {
        iv.into_iter().map(|(s, e)| [r3(s as f64 * AUDIO_WIN), r3(e as f64 * AUDIO_WIN)]).collect()
    };
    let audio = match (audio, &p.audio) {
        (Some(db), Some((codec, rate, ch))) => {
            let db = db?;
            let sil = silences(&db, o.silence_db, (o.min_silence / AUDIO_WIN).ceil() as usize);
            let speech = complement(&sil, db.len());
            json!({"codec": codec, "rate": rate, "channels": ch, "silences": secs(sil), "speech": secs(speech)})
        }
        _ => Value::Null,
    };
    let mut j = json!({
        "file": path,
        "width": p.width,
        "height": p.height,
        "fps": r3(p.fps()),
        "fps_exact": format!("{}/{}", p.fps_num, p.fps_den),
        "frames": scores.len(),
        "duration": r3(p.duration),
        "codec": p.vcodec,
        "keyframes": keys?.into_iter().map(r3).collect::<Vec<_>>(),
        "scenes": pick_scenes(&scores, o.scene_threshold, gap).into_iter()
            .map(|f| json!({"frame": f, "t": r3(p.frame_time(f as u64)), "score": (scores[f] as f64 * 100.0).round() / 100.0}))
            .collect::<Vec<_>>(),
        "audio": audio,
    });
    if p.vfr {
        j["warning"] = "variable frame rate: frame<->time mapping assumes avg fps".into();
    }
    Ok(j)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::media::test_util::*;

    #[test]
    fn helpers() {
        assert_eq!(pick_scenes(&[0.0, 0.5, 0.9, 0.1, 0.0, 0.0, 0.6], 0.3, 3), vec![2, 6]);
        let db = [-60.0, -60.0, -10.0, -60.0, -60.0, -60.0, -10.0, -60.0];
        assert_eq!(silences(&db, -40.0, 2), vec![(0, 2), (3, 6)]);
        assert_eq!(complement(&[(0, 2), (3, 6)], 8), vec![(2, 3), (6, 8)]);
    }

    #[test]
    fn inspect_scene_and_silence() {
        let f = scene();
        let j = inspect(&f, &Opts::default()).unwrap();
        assert_eq!(j["frames"], 100);
        assert_eq!(j["fps_exact"], "25/1");
        assert_eq!(j["scenes"].as_array().unwrap().len(), 1, "{j}");
        assert_eq!(j["scenes"][0]["frame"], 50);
        assert_eq!(j["keyframes"][0], 0.0);
        let sil = j["audio"]["silences"].as_array().unwrap();
        assert_eq!(sil.len(), 1, "{j}");
        assert!((sil[0][0].as_f64().unwrap() - 1.0).abs() < 0.05, "{j}");
        assert!((sil[0][1].as_f64().unwrap() - 2.5).abs() < 0.05, "{j}");
    }

    #[test]
    fn frame_accurate_seek() {
        let f = ramp();
        let p = media::probe(&f).unwrap();
        for n in [0, 7, 10, 13, 19, 25] {
            let fr = media::frames(&f, &p, n, 1, 8, 8).unwrap();
            assert_eq!(level(fr[0][0]), n, "frame {n}");
        }
        let run: Vec<u64> = media::frames(&f, &p, 12, 3, 8, 8).unwrap().iter().map(|fr| level(fr[0])).collect();
        assert_eq!(run, vec![12, 13, 14]);
    }
}
