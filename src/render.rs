//! CPU rendering (tiny-skia + ab_glyph): overview contact sheets and loupe filmstrips.
use crate::media::{self, Probe, Res};
use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
use serde_json::{json, Value};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

static FONT: &[u8] = include_bytes!("../assets/LiberationSans-Bold.ttf");
pub const GAP: u32 = 4;
pub const BG: [u8; 4] = [17, 17, 17, 255];
const WAVE_H: u32 = 36;

pub fn font() -> FontRef<'static> {
    FontRef::try_from_slice(FONT).expect("embedded font")
}

/// Copies an RGB24 image into an opaque pixmap at (x, y).
pub fn blit_rgb(pm: &mut Pixmap, rgb: &[u8], w: u32, x: u32, y: u32) {
    let pw = pm.width() as usize;
    let data = pm.data_mut();
    for (row, line) in rgb.chunks_exact(w as usize * 3).enumerate() {
        let start = ((y as usize + row) * pw + x as usize) * 4;
        for (i, px) in line.chunks_exact(3).enumerate() {
            data[start + i * 4..start + i * 4 + 4].copy_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
}

pub fn rect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, c: [u8; 4]) {
    if let Some(r) = Rect::from_xywh(x, y, w, h) {
        let mut p = Paint::default();
        p.set_color_rgba8(c[0], c[1], c[2], c[3]);
        pm.fill_rect(r, &p, Transform::identity(), None);
    }
}

pub fn round_rect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: [u8; 4]) {
    let r = r.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(c[0], c[1], c[2], c[3]));
        p.anti_alias = true;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
}

pub fn text_width(s: &str, px: f32) -> f32 {
    let f = font();
    let sf = f.as_scaled(PxScale::from(px));
    s.chars().map(|c| sf.h_advance(sf.glyph_id(c))).sum()
}

/// Draws anti-aliased text with its top-left at (x, y); returns the advance width.
pub fn text(pm: &mut Pixmap, s: &str, x: f32, y: f32, px: f32, c: [u8; 4]) -> f32 {
    let f = font();
    let sf = f.as_scaled(PxScale::from(px));
    let (pw, ph) = (pm.width() as i32, pm.height() as i32);
    let data = pm.data_mut();
    let mut cx = x;
    let mut prev = None;
    for ch in s.chars() {
        let id = sf.glyph_id(ch);
        if let Some(p) = prev {
            cx += sf.kern(p, id);
        }
        prev = Some(id);
        let g = id.with_scale_and_position(px, point(cx, y + sf.ascent()));
        cx += sf.h_advance(id);
        let Some(o) = f.outline_glyph(g) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, cov| {
            let (gx, gy) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
            if gx < 0 || gy < 0 || gx >= pw || gy >= ph {
                return;
            }
            let a = cov * c[3] as f32 / 255.0;
            let i = ((gy * pw + gx) * 4) as usize;
            for k in 0..3 {
                data[i + k] = (c[k] as f32 * a + data[i + k] as f32 * (1.0 - a)).round() as u8;
            }
            data[i + 3] = (255.0 * a + data[i + 3] as f32 * (1.0 - a)).round() as u8;
        });
    }
    cx - x
}

/// White text on a dark translucent pill.
pub fn label(pm: &mut Pixmap, s: &str, x: f32, y: f32, px: f32) {
    let w = text_width(s, px);
    round_rect(pm, x, y, w + px * 0.8, px * 1.45, px * 0.4, [0, 0, 0, 190]);
    text(pm, s, x + px * 0.4, y + px * 0.2, px, [255, 255, 255, 255]);
}

pub fn fmt_time(t: f64) -> String {
    let ms = (t * 1000.0).round() as u64;
    format!("{}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

/// Tile height for a tile width, keeping the display aspect, rounded to even.
fn tile_h(p: &Probe, w: u32) -> u32 {
    ((w as f64 * p.height as f64 / p.width.max(1) as f64 / 2.0).round() as u32).max(1) * 2
}

fn sheet(cols: u32, rows: u32, cw: u32, ch: u32) -> Res<Pixmap> {
    let mut pm = Pixmap::new(cols * (cw + GAP) + GAP, rows * (ch + GAP) + GAP).ok_or("image too large")?;
    pm.fill(Color::from_rgba8(BG[0], BG[1], BG[2], 255));
    Ok(pm)
}

/// Contact sheet: one tile per frame index with "#frame m:ss.mmm" burned in.
pub fn overview(path: &str, p: &Probe, frames: &[u64], cols: u32, tw: u32, out: &str) -> Res<Value> {
    if frames.is_empty() {
        return Err("overview: no frames selected".into());
    }
    let th = tile_h(p, tw);
    // ponytail: one seeking ffmpeg per tile, 4 at a time; one select= pass if sheets get huge
    let mut tiles: Vec<Option<Vec<u8>>> = Vec::with_capacity(frames.len());
    for batch in frames.chunks(4) {
        let got: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = batch.iter().map(|&f| s.spawn(move || media::frames(path, p, f, 1, tw, th))).collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for r in got {
            tiles.push(r?.into_iter().next());
        }
    }
    let cols = cols.clamp(1, frames.len() as u32);
    let rows = (frames.len() as u32).div_ceil(cols);
    let mut pm = sheet(cols, rows, tw, th)?;
    let px = (tw as f32 / 22.0).clamp(10.0, 16.0);
    for (i, (&f, tile)) in frames.iter().zip(&tiles).enumerate() {
        let (x, y) = (GAP + (i as u32 % cols) * (tw + GAP), GAP + (i as u32 / cols) * (th + GAP));
        match tile {
            Some(rgb) => blit_rgb(&mut pm, rgb, tw, x, y),
            None => {
                text(&mut pm, "past end", x as f32 + 8.0, (y + th / 2) as f32, px, [200, 80, 80, 255]);
            }
        };
        label(&mut pm, &format!("#{f} {}", fmt_time(p.frame_time(f))), x as f32 + 3.0, y as f32 + 3.0, px);
    }
    pm.save_png(out)?;
    Ok(json!({"image": out, "width": pm.width(), "height": pm.height(), "cols": cols, "frames": frames}))
}

pub struct Loupe {
    pub center: u64,
    pub span: u64,
    pub step: u64,
    pub cols: u32,
    pub tile_w: u32,
    pub silence_db: f32,
}

/// Every `step`-th frame in center±span (center always included, red border), each tile
/// with "#frame m:ss.mmm" and the audio waveform of exactly that tile's time slice below it
/// (green = above silence_db, grey = silence).
pub fn loupe(path: &str, p: &Probe, l: &Loupe, out: &str) -> Res<Value> {
    let step = l.step.max(1);
    let first = l.center - (l.center.min(l.span) / step) * step;
    let last = l.center + l.span / step * step;
    let th = tile_h(p, l.tile_w);
    let decoded = media::frames(path, p, first, last - first + 1, l.tile_w, th)?;
    if decoded.is_empty() {
        return Err(format!("loupe: no frames at {first} (past end?)").into());
    }
    let shown: Vec<(u64, &Vec<u8>)> = decoded.iter().enumerate().step_by(step as usize).map(|(i, f)| (first + i as u64, f)).collect();
    let samples = match p.audio {
        Some(_) => media::audio_samples(path, p.frame_time(first), p.frame_time(last + step) - p.frame_time(first))?,
        None => vec![],
    };
    let sps = media::SAMPLE_RATE / p.fps(); // audio samples per video frame
    // waveform scaled to the window's peak (colour still uses absolute dB)
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0).max(1000) as f32;
    let cols = l.cols.clamp(1, shown.len() as u32);
    let rows = (shown.len() as u32).div_ceil(cols);
    let (tw, ch) = (l.tile_w, th + WAVE_H);
    let mut pm = sheet(cols, rows, tw, ch)?;
    let px = (tw as f32 / 15.0).clamp(10.0, 14.0);
    for (i, &(f, rgb)) in shown.iter().enumerate() {
        let (x, y) = (GAP + (i as u32 % cols) * (tw + GAP), GAP + (i as u32 / cols) * (ch + GAP));
        blit_rgb(&mut pm, rgb, tw, x, y);
        label(&mut pm, &format!("#{f} {}", fmt_time(p.frame_time(f))), x as f32 + 2.0, y as f32 + 2.0, px);
        // waveform for [f, f+step) frames
        let (wx, wy) = (x as f32, (y + th) as f32);
        rect(&mut pm, wx, wy, tw as f32, WAVE_H as f32, [28, 28, 28, 255]);
        let a = (((f - first) as f64 * sps) as usize).min(samples.len());
        let b = ((((f - first + step) as f64) * sps) as usize).min(samples.len());
        let seg = &samples[a..b];
        if seg.is_empty() {
            continue;
        }
        let rms = (seg.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum::<f64>() / seg.len() as f64).sqrt();
        let loud = 20.0 * rms.max(1e-5).log10() >= l.silence_db as f64;
        let color = if loud { [80, 220, 120, 255] } else { [110, 110, 110, 255] };
        let mid = wy + WAVE_H as f32 / 2.0;
        rect(&mut pm, wx, mid, tw as f32, 1.0, [60, 60, 60, 255]);
        for c in 0..tw as usize {
            let s = &seg[c * seg.len() / tw as usize..((c + 1) * seg.len() / tw as usize).max(c * seg.len() / tw as usize + 1)];
            let (lo, hi) = s.iter().fold((0i16, 0i16), |(lo, hi), &v| (lo.min(v), hi.max(v)));
            let k = (WAVE_H as f32 / 2.0 - 1.0) / peak;
            let (top, bot) = (mid - hi as f32 * k, mid - lo as f32 * k);
            rect(&mut pm, wx + c as f32, top, 1.0, (bot - top).max(1.0), color);
        }
    }
    // red border around the center frame
    let ci = shown.iter().position(|&(f, _)| f == l.center).unwrap_or(0) as u32;
    let (x, y) = ((GAP + (ci % cols) * (tw + GAP)) as f32, (GAP + (ci / cols) * (ch + GAP)) as f32);
    let red = [255, 50, 50, 255];
    for (rx, ry, rw, rh) in [(x - 2.0, y - 2.0, tw as f32 + 4.0, 3.0), (x - 2.0, y + ch as f32 - 1.0, tw as f32 + 4.0, 3.0),
                              (x - 2.0, y - 2.0, 3.0, ch as f32 + 4.0), (x + tw as f32 - 1.0, y - 2.0, 3.0, ch as f32 + 4.0)] {
        rect(&mut pm, rx, ry, rw, rh, red);
    }
    pm.save_png(out)?;
    let last_shown = shown.last().map(|s| s.0).unwrap_or(first);
    Ok(json!({"image": out, "width": pm.width(), "height": pm.height(), "center": l.center,
              "first": first, "last": last_shown, "step": step, "tiles": shown.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::test_util::*;

    #[test]
    fn loupe_tiles_are_the_right_frames() {
        let f = ramp();
        let p = media::probe(&f).unwrap();
        let out = tmp("loupe.png");
        let l = Loupe { center: 13, span: 4, step: 2, cols: 3, tile_w: 64, silence_db: -40.0 };
        let j = loupe(&f, &p, &l, &out).unwrap();
        assert_eq!((j["first"].as_u64(), j["last"].as_u64(), j["tiles"].as_u64()), (Some(9), Some(17), Some(5)));
        let pm = Pixmap::load_png(&out).unwrap();
        // tile i shows frame 9+2i; sample its bottom-right area (label is top-left)
        for i in 0..5u32 {
            let (x, y) = (GAP + (i % 3) * (64 + GAP) + 56, GAP + (i / 3) * (64 + WAVE_H + GAP) + 56);
            let px = pm.pixel(x, y).unwrap();
            assert_eq!(level(px.red()), 9 + 2 * i as u64, "tile {i}");
        }
        // center (frame 13 = tile 2) has the red border
        let b = pm.pixel(GAP + 2 * (64 + GAP) + 30, GAP - 1).unwrap();
        assert_eq!((b.red(), b.green()), (255, 50));
    }

    #[test]
    fn overview_sheet_with_audio() {
        let f = tsrc();
        let p = media::probe(&f).unwrap();
        let out = tmp("ov.png");
        let j = overview(&f, &p, &[0, 30, 60, 89], 2, 160, &out).unwrap();
        assert_eq!((j["width"].as_u64(), j["height"].as_u64()), (Some(2 * 164 + 4), Some(2 * 94 + 4)));
        // loupe with audio: waveform band must contain green (speech) pixels
        let lo = tmp("loupe2.png");
        loupe(&f, &p, &Loupe { center: 45, span: 3, step: 1, cols: 7, tile_w: 96, silence_db: -40.0 }, &lo).unwrap();
        let pm = Pixmap::load_png(&lo).unwrap();
        let wave_y = GAP + 54 + WAVE_H / 2;
        assert!((0..pm.width()).any(|x| pm.pixel(x, wave_y).map_or(false, |c| c.green() == 220)));
    }

    #[test]
    fn text_draws() {
        let mut pm = Pixmap::new(100, 30).unwrap();
        pm.fill(Color::BLACK);
        let w = text(&mut pm, "#12 0:01.000", 2.0, 2.0, 14.0, [255, 255, 255, 255]);
        assert!(w > 50.0 && w < 100.0);
        assert!(pm.pixels().iter().any(|p| p.red() > 200));
        assert_eq!(fmt_time(75.5), "1:15.500");
    }
}
