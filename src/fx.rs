//! Per-frame effects, text and captions (CPU, tiny-skia). An Op is applied to an opaque
//! RGBA frame at node-local time t, only inside its window [from, to).
use crate::dsl::{Call, Unit, Val};
use crate::media::{self, Err, Res};
use crate::render::{rect, round_rect, text, text_width};
use serde_json::Value;
use std::collections::HashMap;
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};

/// Output canvas. `scale` = output height / full-quality height (draft renders shrink pixel sizes).
#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub w: u32,
    pub h: u32,
    pub fps_num: u64,
    pub fps_den: u64,
    pub scale: f32,
    pub cover: bool,
}

impl Ctx {
    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den as f64
    }
    pub fn frames(&self, secs: f64) -> u64 {
        (secs * self.fps()).round().max(0.0) as u64
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Ease {
    Linear,
    In,
    Out,
    InOut,
}

pub fn ease(e: Ease, u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    match e {
        Ease::Linear => u,
        Ease::In => u * u * u,
        Ease::Out => 1.0 - (1.0 - u).powi(3),
        Ease::InOut => if u < 0.5 { 4.0 * u * u * u } else { 1.0 - (-2.0 * u + 2.0).powi(3) / 2.0 },
    }
}

/// A value that is constant (a == b) or ramps a -> b over the op's window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anim(pub f64, pub f64);

impl Anim {
    pub fn at(&self, u: f64) -> f64 {
        self.0 + (self.1 - self.0) * u
    }
}

pub struct Window {
    pub from: f64,
    pub to: f64,
    pub ease: Ease,
}

/// Seconds from a DSL number: bare and `s` = seconds, `ms`, `f` = frames at `fps`.
pub fn secs(v: &Val, fps: f64) -> Option<f64> {
    match v {
        Val::Num(x, u) => Some(match u {
            Unit::None | Unit::S => *x,
            Unit::Ms => x / 1000.0,
            Unit::F => x / fps,
        }),
        _ => None,
    }
}

/// Named view of a call's arguments; positional args map onto `names` in order.
pub struct Args<'a> {
    call: &'a Call,
    map: HashMap<String, &'a Val>,
}

impl<'a> Args<'a> {
    pub fn new(call: &'a Call, names: &[&str]) -> Res<Self> {
        let mut map = HashMap::new();
        let mut pos = 0;
        for a in &call.args {
            let k = match &a.key {
                Some(k) if names.contains(&k.as_str()) => k.clone(),
                Some(k) => return Err(Self::e(call, format!("unknown argument '{k}' (takes: {})", names.join(", ")))),
                None => {
                    let k = names.get(pos).ok_or_else(|| Self::e(call, format!("too many positional arguments (takes: {})", names.join(", "))))?;
                    pos += 1;
                    k.to_string()
                }
            };
            if map.insert(k.clone(), &a.val).is_some() {
                return Err(Self::e(call, format!("'{k}' given twice")));
            }
        }
        Ok(Args { call, map })
    }
    pub fn e(call: &Call, m: impl std::fmt::Display) -> Err {
        format!("line {}:{} {}(): {m}", call.line, call.col, call.name).into()
    }
    pub fn err(&self, m: impl std::fmt::Display) -> Err {
        Self::e(self.call, m)
    }
    pub fn get(&self, k: &str) -> Option<&'a Val> {
        self.map.get(k).copied()
    }
    pub fn str(&self, k: &str) -> Res<Option<String>> {
        match self.get(k) {
            None => Ok(None),
            Some(Val::Str(s) | Val::Ident(s)) => Ok(Some(s.clone())),
            Some(_) => Err(self.err(format!("{k}: expected a string or name"))),
        }
    }
    pub fn file(&self, k: &str) -> Res<String> {
        self.str(k)?.ok_or_else(|| self.err(format!("missing {k}")))
    }
    pub fn num(&self, k: &str, d: f64) -> Res<f64> {
        match self.get(k) {
            None => Ok(d),
            Some(Val::Num(v, Unit::None)) => Ok(*v),
            Some(_) => Err(self.err(format!("{k}: expected a plain number"))),
        }
    }
    pub fn secs(&self, k: &str, fps: f64) -> Res<Option<f64>> {
        match self.get(k) {
            None => Ok(None),
            Some(v) => secs(v, fps).map(Some).ok_or_else(|| self.err(format!("{k}: expected a time like 0.5s, 300ms or 12f"))),
        }
    }
    pub fn anim(&self, k: &str, d: f64) -> Res<Anim> {
        let bad = || self.err(format!("{k}: expected a number or a ramp like 1.0 -> 1.2"));
        match self.get(k) {
            None => Ok(Anim(d, d)),
            Some(Val::Num(v, Unit::None)) => Ok(Anim(*v, *v)),
            Some(Val::Ramp(a, b)) => match (&**a, &**b) {
                (Val::Num(a, Unit::None), Val::Num(b, Unit::None)) => Ok(Anim(*a, *b)),
                _ => Err(bad()),
            },
            Some(_) => Err(bad()),
        }
    }
    fn anim_opt(&self, k: &str) -> Res<Option<Anim>> {
        self.get(k).map(|_| self.anim(k, 0.0)).transpose()
    }
    pub fn color(&self, k: &str, d: [u8; 4]) -> Res<[u8; 4]> {
        match self.str(k)? {
            None => Ok(d),
            Some(s) => parse_color(&s).ok_or_else(|| {
                self.err(format!("{k}: bad color '{s}' (\"#RRGGBB\", \"#RRGGBBAA\", white, black, yellow, red, green, blue)"))
            }),
        }
    }
}

pub fn parse_color(s: &str) -> Option<[u8; 4]> {
    Some(match s {
        "white" => [255, 255, 255, 255],
        "black" => [0, 0, 0, 255],
        "yellow" => [255, 212, 0, 255],
        "red" => [235, 50, 50, 255],
        "green" => [60, 200, 100, 255],
        "blue" => [40, 110, 240, 255],
        _ => {
            let h = s.strip_prefix('#')?;
            let b = |i: usize| u8::from_str_radix(h.get(i..i + 2)?, 16).ok();
            match h.len() {
                6 => [b(0)?, b(2)?, b(4)?, 255],
                8 => [b(0)?, b(2)?, b(4)?, b(6)?],
                _ => return None,
            }
        }
    })
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    Plain,
    PillDark,
    PillLight,
    Box,
}

#[derive(Clone, Copy, Debug)]
pub enum TAnim {
    None,
    Fade,
    Pop,
    Slide,
}

/// Anchor (0/0.5/1 per axis, with safe margins) or explicit normalized center x/y.
pub struct Pos {
    ax: f32,
    ay: f32,
    x: Option<Anim>,
    y: Option<Anim>,
}

impl Pos {
    fn place(&self, ow: f32, oh: f32, fw: f32, fh: f32, u: f64) -> (f32, f32) {
        let (mx, my) = (fw * 0.05, fh * 0.07);
        let x = match self.x {
            Some(a) => a.at(u) as f32 * fw - ow / 2.0,
            None => mx + self.ax * (fw - 2.0 * mx - ow),
        };
        let y = match self.y {
            Some(a) => a.at(u) as f32 * fh - oh / 2.0,
            None => my + self.ay * (fh - 2.0 * my - oh),
        };
        (x, y)
    }
}

fn pos(a: &Args, default: &str) -> Res<Pos> {
    let name = a.str("pos")?.unwrap_or_else(|| default.into());
    let (ax, ay) = match name.as_str() {
        "top_left" => (0.0, 0.0),
        "top_center" | "top" => (0.5, 0.0),
        "top_right" => (1.0, 0.0),
        "center_left" | "left" => (0.0, 0.5),
        "center" => (0.5, 0.5),
        "center_right" | "right" => (1.0, 0.5),
        "bottom_left" => (0.0, 1.0),
        "bottom_center" | "bottom" => (0.5, 1.0),
        "bottom_right" => (1.0, 1.0),
        p => return Err(a.err(format!("pos: unknown '{p}' (top_left, top_center, top_right, center_left, center, center_right, bottom_left, bottom_center, bottom_right; or x:/y: 0..1)"))),
    };
    Ok(Pos { ax, ay, x: a.anim_opt("x")?, y: a.anim_opt("y")? })
}

fn style(a: &Args, d: Style) -> Res<Style> {
    Ok(match a.str("style")?.as_deref() {
        None => d,
        Some("plain") => Style::Plain,
        Some("pill_dark") => Style::PillDark,
        Some("pill_light") => Style::PillLight,
        Some("box") => Style::Box,
        Some(s) => return Err(a.err(format!("style: unknown '{s}' (plain, pill_dark, pill_light, box)"))),
    })
}

pub struct Word {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

pub struct TextOp {
    text: String,
    pos: Pos,
    size: f32,
    color: [u8; 4],
    accent: [u8; 4],
    style: Style,
    anim: TAnim,
}

pub struct CapOp {
    phrases: Vec<Vec<Word>>,
    word_mode: bool,
    pos: Pos,
    size: f32,
    color: [u8; 4],
    highlight: [u8; 4],
    style: Style,
}

pub enum Op {
    Fade { out: bool, d: f64 },
    Text(Box<TextOp>),
    Captions(Box<CapOp>),
    Overlay { img: Pixmap, pos: Pos, opacity: Anim },
    Zoom { s: Anim, x: Anim, y: Anim },
    Adjust { b: Anim, c: Anim, s: Anim },
    Vignette(f32),
    Region { r: [Anim; 4], pixelate: bool, amount: f32 },
    Progress { color: [u8; 4], h: f32, top: bool },
    Shape { r: [Anim; 4], color: [u8; 4], radius: f32 },
    Volume(f64),
    Music { path: String, vol: f64, start: f64, fade: f64 },
}

pub const OPS: &str = "fade_in, fade_out, text, captions, overlay, zoom, adjust, vignette, blur, pixelate, progress_bar, rect, volume, mute, music";

/// Parses an effect call. Returns the op plus its optional window (from, to) and easing.
pub fn build(c: &Call, cx: &Ctx) -> Res<(Op, Option<f64>, Option<f64>, Ease)> {
    let names: &[&str] = match c.name.as_str() {
        "fade_in" | "fade_out" => &["d"],
        "text" => &["text", "pos", "font_size", "color", "accent", "style", "anim", "x", "y"],
        "captions" => &["file", "mode", "pos", "font_size", "color", "highlight", "style", "max_words", "x", "y"],
        "overlay" => &["file", "pos", "scale", "opacity", "x", "y"],
        "zoom" => &["s", "x", "y"],
        "adjust" => &["brightness", "contrast", "saturation"],
        "vignette" => &["strength"],
        "blur" => &["x", "y", "w", "h", "radius"],
        "pixelate" => &["x", "y", "w", "h", "size"],
        "progress_bar" => &["color", "height", "pos"],
        "rect" => &["x", "y", "w", "h", "color", "radius"],
        "volume" => &["level"],
        "mute" => &[],
        "music" => &["file", "volume", "start", "fade"],
        n => {
            return Err(Args::e(c, format!(
                "unknown operation '{n}' (sources: clip, image, color; timing: speed, concat, crossfade, remove_silence; effects: {OPS}; end: export)"
            )))
        }
    };
    let all: Vec<&str> = names.iter().copied().chain(["from", "to", "ease"]).collect();
    let a = Args::new(c, &all)?;
    let fps = cx.fps();
    let ease = match a.str("ease")?.as_deref() {
        None | Some("linear") => Ease::Linear,
        Some("ease_in") => Ease::In,
        Some("ease_out") => Ease::Out,
        Some("ease_in_out") => Ease::InOut,
        Some(e) => return Err(a.err(format!("ease: unknown '{e}' (linear, ease_in, ease_out, ease_in_out)"))),
    };
    let px = |k: &str, d: f32| -> Res<f32> { Ok(match a.get(k) { Some(_) => a.num(k, 0.0)? as f32 * cx.scale, None => d }) };
    let rect4 = |d: [f64; 4]| -> Res<[Anim; 4]> { Ok([a.anim("x", d[0])?, a.anim("y", d[1])?, a.anim("w", d[2])?, a.anim("h", d[3])?]) };
    let op = match c.name.as_str() {
        "fade_in" | "fade_out" => Op::Fade { out: c.name == "fade_out", d: a.secs("d", fps)?.unwrap_or(0.5).max(1e-3) },
        "text" => {
            let st = style(&a, Style::Plain)?;
            let dcol = if st == Style::PillLight { [0, 0, 0, 255] } else { [255, 255, 255, 255] };
            Op::Text(Box::new(TextOp {
                text: a.file("text")?,
                pos: pos(&a, "bottom_center")?,
                size: px("font_size", cx.h as f32 * 0.055)?,
                color: a.color("color", dcol)?,
                accent: a.color("accent", [255, 212, 0, 255])?,
                style: st,
                anim: match a.str("anim")?.as_deref() {
                    None | Some("fade") => TAnim::Fade,
                    Some("none") => TAnim::None,
                    Some("pop") => TAnim::Pop,
                    Some("slide") | Some("slide_up") => TAnim::Slide,
                    Some(x) => return Err(a.err(format!("anim: unknown '{x}' (fade, pop, slide, none)"))),
                },
            }))
        }
        "captions" => {
            let file = a.file("file")?;
            let st = style(&a, Style::Plain)?;
            let dcol = if st == Style::PillLight { [0, 0, 0, 255] } else { [255, 255, 255, 255] };
            Op::Captions(Box::new(CapOp {
                phrases: load_captions(&file, a.num("max_words", 4.0)?.max(1.0) as usize).map_err(|e| a.err(e))?,
                word_mode: match a.str("mode")?.as_deref() {
                    None | Some("word") => true,
                    Some("phrase") => false,
                    Some(m) => return Err(a.err(format!("mode: unknown '{m}' (word, phrase)"))),
                },
                pos: pos(&a, "bottom_center")?,
                size: px("font_size", cx.h as f32 * 0.06)?,
                color: a.color("color", dcol)?,
                highlight: a.color("highlight", [255, 212, 0, 255])?,
                style: st,
            }))
        }
        "overlay" => {
            let file = a.file("file")?;
            let p = media::probe(&file).map_err(|e| a.err(e))?;
            let tw = ((a.num("scale", 0.2)? * cx.w as f64).round() as u32).max(1);
            let th = ((tw as f64 * p.height as f64 / p.width.max(1) as f64).round() as u32).max(1);
            let rgba = media::decode_still(&file, &format!("scale={tw}:{th}:flags=lanczos,format=rgba"), (tw * th * 4) as usize)?;
            Op::Overlay { img: pixmap_rgba(tw, th, &rgba), pos: pos(&a, "top_right")?, opacity: a.anim("opacity", 1.0)? }
        }
        "zoom" => Op::Zoom { s: a.anim("s", 1.0)?, x: a.anim("x", 0.5)?, y: a.anim("y", 0.5)? },
        "adjust" => Op::Adjust { b: a.anim("brightness", 0.0)?, c: a.anim("contrast", 1.0)?, s: a.anim("saturation", 1.0)? },
        "vignette" => Op::Vignette(a.num("strength", 0.5)? as f32),
        "blur" => Op::Region { r: rect4([0.0, 0.0, 1.0, 1.0])?, pixelate: false, amount: px("radius", 12.0 * cx.scale)?.max(1.0) },
        "pixelate" => Op::Region { r: rect4([0.0, 0.0, 1.0, 1.0])?, pixelate: true, amount: px("size", 16.0 * cx.scale)?.max(2.0) },
        "progress_bar" => Op::Progress {
            color: a.color("color", [255, 255, 255, 255])?,
            h: a.num("height", 0.008)? as f32,
            top: match a.str("pos")?.as_deref() {
                None | Some("bottom") => false,
                Some("top") => true,
                Some(p) => return Err(a.err(format!("pos: '{p}' (top or bottom)"))),
            },
        },
        "rect" => Op::Shape { r: rect4([0.0, 0.0, 1.0, 1.0])?, color: a.color("color", [0, 0, 0, 170])?, radius: px("radius", 0.0)? },
        "volume" => Op::Volume(a.num("level", 1.0)?),
        "mute" => Op::Volume(0.0),
        "music" => Op::Music {
            path: a.file("file")?,
            vol: a.num("volume", 0.25)?,
            start: a.secs("start", fps)?.unwrap_or(0.0),
            fade: a.secs("fade", fps)?.unwrap_or(1.0),
        },
        _ => unreachable!(),
    };
    Ok((op, a.secs("from", fps)?, a.secs("to", fps)?, ease))
}

impl Op {
    pub fn apply(&self, pm: &mut Pixmap, t: f64, w: &Window, cx: &Ctx) {
        if t < w.from || t >= w.to {
            return;
        }
        let lin = (t - w.from) / (w.to - w.from).max(1e-9);
        let u = ease(w.ease, lin);
        let (fw, fh) = (pm.width() as f32, pm.height() as f32);
        match self {
            Op::Fade { out, d } => {
                let k = if *out { (w.to - t - 1.0 / cx.fps()) / d } else { (t - w.from) / d };
                if k < 1.0 {
                    mul(pm, k.clamp(0.0, 1.0) as f32);
                }
            }
            Op::Text(o) => {
                let kin = ((t - w.from) / 0.2).clamp(0.0, 1.0);
                let k = kin.min((w.to - t) / 0.2).clamp(0.0, 1.0) as f32;
                let e = ease(Ease::Out, kin) as f32;
                let (alpha, size, dy) = match o.anim {
                    TAnim::None => (1.0, o.size, 0.0),
                    TAnim::Fade => (k, o.size, 0.0),
                    TAnim::Pop => (k, o.size * (0.8 + 0.2 * e), 0.0),
                    TAnim::Slide => (k, o.size, (1.0 - e) * fh * 0.04),
                };
                let words = text_words(&o.text, o.color, o.accent);
                draw_words(pm, &words, size, o.style, &o.pos, u, alpha, dy);
            }
            Op::Captions(o) => {
                let t = t - w.from;
                if let Some(ph) = o.phrases.iter().find(|p| t >= p[0].start && t < p[p.len() - 1].end) {
                    let words: Vec<(String, [u8; 4])> = ph
                        .iter()
                        .map(|wd| (wd.text.clone(), if o.word_mode && t >= wd.start && t < wd.end { o.highlight } else { o.color }))
                        .collect();
                    draw_words(pm, &words, o.size, o.style, &o.pos, u, 1.0, 0.0);
                }
            }
            Op::Overlay { img, pos, opacity } => {
                let (x, y) = pos.place(img.width() as f32, img.height() as f32, fw, fh, u);
                let paint = PixmapPaint { opacity: opacity.at(u).clamp(0.0, 1.0) as f32, ..Default::default() };
                pm.draw_pixmap(x.round() as i32, y.round() as i32, img.as_ref(), &paint, Transform::identity(), None);
            }
            Op::Zoom { s, x, y } => {
                let s = s.at(u).max(1.0) as f32;
                if s - 1.0 < 1e-4 {
                    return;
                }
                let (vw, vh) = (fw / s, fh / s);
                let left = (x.at(u) as f32 * fw - vw / 2.0).clamp(0.0, fw - vw);
                let top = (y.at(u) as f32 * fh - vh / 2.0).clamp(0.0, fh - vh);
                let src = pm.clone();
                let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..Default::default() };
                pm.draw_pixmap(0, 0, src.as_ref(), &paint, Transform::from_row(s, 0.0, 0.0, s, -left * s, -top * s), None);
            }
            Op::Adjust { b, c, s } => adjust(pm, b.at(u) as f32, c.at(u) as f32, s.at(u) as f32),
            Op::Vignette(k) => vignette(pm, *k),
            Op::Region { r, pixelate, amount } => {
                let x0 = (r[0].at(u) as f32 * fw).clamp(0.0, fw) as usize;
                let y0 = (r[1].at(u) as f32 * fh).clamp(0.0, fh) as usize;
                let x1 = ((r[0].at(u) + r[2].at(u)) as f32 * fw).clamp(0.0, fw) as usize;
                let y1 = ((r[1].at(u) + r[3].at(u)) as f32 * fh).clamp(0.0, fh) as usize;
                if x1 > x0 && y1 > y0 {
                    if *pixelate {
                        pixelate_region(pm, x0, y0, x1, y1, *amount as usize);
                    } else {
                        blur_region(pm, x0, y0, x1, y1, *amount as usize);
                    }
                }
            }
            Op::Progress { color, h, top } => {
                let bh = (h * fh).max(2.0);
                rect(pm, 0.0, if *top { 0.0 } else { fh - bh }, fw * lin as f32, bh, *color);
            }
            Op::Shape { r, color, radius } => {
                let v = r.map(|a| a.at(u) as f32);
                round_rect(pm, v[0] * fw, v[1] * fh, v[2] * fw, v[3] * fh, *radius, *color);
            }
            Op::Volume(_) | Op::Music { .. } => {}
        }
    }
}

/// "\n" forces a line break ("\n" marker word), *words* get the accent color.
fn text_words(s: &str, color: [u8; 4], accent: [u8; 4]) -> Vec<(String, [u8; 4])> {
    let mut out = vec![];
    let mut on = false;
    for (i, line) in s.split('\n').enumerate() {
        if i > 0 {
            out.push(("\n".to_string(), color));
        }
        for w in line.split_whitespace() {
            let start = w.starts_with('*');
            let end = w.len() > 1 && w.ends_with('*') || (w == "*" && on);
            if start {
                on = true;
            }
            let t = w.trim_matches('*');
            if !t.is_empty() {
                out.push((t.to_string(), if on { accent } else { color }));
            }
            if end {
                on = false;
            }
        }
    }
    out
}

/// Word-wrapped, centered text block with per-word colors and a style background.
#[allow(clippy::too_many_arguments)]
fn draw_words(pm: &mut Pixmap, words: &[(String, [u8; 4])], size: f32, st: Style, pos: &Pos, u: f64, alpha: f32, dy: f32) {
    if words.is_empty() || alpha <= 0.0 {
        return;
    }
    let (fw, fh) = (pm.width() as f32, pm.height() as f32);
    let space = text_width(" ", size);
    let max_w = fw * 0.86 - size;
    let mut lines: Vec<Vec<(f32, &str, [u8; 4])>> = vec![vec![]];
    let mut lw = vec![0f32];
    for (s, c) in words {
        if s == "\n" {
            lines.push(vec![]);
            lw.push(0.0);
            continue;
        }
        let ww = text_width(s, size);
        if lw[lw.len() - 1] > 0.0 && lw[lw.len() - 1] + space + ww > max_w {
            lines.push(vec![]);
            lw.push(0.0);
        }
        let l = lines.len() - 1;
        let x = if lw[l] > 0.0 { lw[l] + space } else { 0.0 };
        lines[l].push((x, s, *c));
        lw[l] = x + ww;
    }
    let lh = size * 1.22;
    let bw = lw.iter().cloned().fold(0.0, f32::max);
    let bh = lh * lines.len() as f32;
    let (px, py) = if st == Style::Plain { (0.0, 0.0) } else { (size * 0.55, size * 0.25) };
    let (ow, oh) = (bw + 2.0 * px, bh + 2.0 * py);
    let (bx, by) = pos.place(ow, oh, fw, fh, u);
    let by = by + dy;
    let a8 = |v: f32| (v * alpha).round() as u8;
    match st {
        Style::PillDark => round_rect(pm, bx, by, ow, oh, (lh / 2.0 + py).min(oh / 2.0), [0, 0, 0, a8(185.0)]),
        Style::PillLight => round_rect(pm, bx, by, ow, oh, (lh / 2.0 + py).min(oh / 2.0), [255, 255, 255, a8(240.0)]),
        Style::Box => round_rect(pm, bx, by, ow, oh, size * 0.12, [0, 0, 0, a8(255.0)]),
        Style::Plain => {}
    }
    for (i, line) in lines.iter().enumerate() {
        let lx = bx + px + (bw - lw[i]) / 2.0;
        let ly = by + py + i as f32 * lh + (lh - size * 1.1) / 2.0;
        for &(x, s, c) in line {
            if st == Style::Plain {
                // outline: 8 offset copies in black, then the fill
                let o = (size * 0.06).max(1.0);
                for (dx, dy) in [(-1.0, -1.0), (0.0, -1.0), (1.0, -1.0), (-1.0, 0.0), (1.0, 0.0), (-1.0, 1.0), (0.0, 1.0), (1.0, 1.0)] {
                    text(pm, s, lx + x + dx * o, ly + dy * o, size, [0, 0, 0, a8(210.0)]);
                }
            }
            text(pm, s, lx + x, ly, size, [c[0], c[1], c[2], a8(c[3] as f32)]);
        }
    }
}

pub fn pixmap_rgba(w: u32, h: u32, rgba: &[u8]) -> Pixmap {
    let mut pm = Pixmap::new(w, h).expect("non-zero size");
    for (d, s) in pm.data_mut().chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
        let a = s[3] as u32;
        for k in 0..3 {
            d[k] = ((s[k] as u32 * a + 127) / 255) as u8;
        }
        d[3] = s[3];
    }
    pm
}

/// x = x*(1-k) + y*k (crossfade).
pub fn blend(x: &mut Pixmap, y: &Pixmap, k: f32) {
    for (a, b) in x.data_mut().iter_mut().zip(y.data()) {
        *a = (*a as f32 * (1.0 - k) + *b as f32 * k).round() as u8;
    }
}

fn mul(pm: &mut Pixmap, k: f32) {
    for px in pm.data_mut().chunks_exact_mut(4) {
        for v in &mut px[..3] {
            *v = (*v as f32 * k).round() as u8;
        }
    }
}

fn adjust(pm: &mut Pixmap, b: f32, c: f32, s: f32) {
    for px in pm.data_mut().chunks_exact_mut(4) {
        let rgb = [px[0], px[1], px[2]].map(|v| v as f32 / 255.0);
        let l = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
        for (i, v) in rgb.into_iter().enumerate() {
            let v = (l + (v - l) * s - 0.5) * c + 0.5 + b;
            px[i] = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

fn vignette(pm: &mut Pixmap, k: f32) {
    let (w, h) = (pm.width() as usize, pm.height() as usize);
    let data = pm.data_mut();
    for y in 0..h {
        let dy = (y as f32 / h as f32 - 0.5) * 2.0;
        for x in 0..w {
            let dx = (x as f32 / w as f32 - 0.5) * 2.0;
            let r = ((dx * dx + dy * dy) / 2.0).sqrt();
            let t = ((r - 0.4) / 0.6).clamp(0.0, 1.0);
            let f = 1.0 - k * t * t * (3.0 - 2.0 * t);
            let i = (y * w + x) * 4;
            for v in &mut data[i..i + 3] {
                *v = (*v as f32 * f).round() as u8;
            }
        }
    }
}

fn pixelate_region(pm: &mut Pixmap, x0: usize, y0: usize, x1: usize, y1: usize, n: usize) {
    let w = pm.width() as usize;
    let d = pm.data_mut();
    for by in (y0..y1).step_by(n) {
        for bx in (x0..x1).step_by(n) {
            let (ex, ey) = ((bx + n).min(x1), (by + n).min(y1));
            let mut sum = [0u32; 3];
            for y in by..ey {
                for x in bx..ex {
                    for k in 0..3 {
                        sum[k] += d[(y * w + x) * 4 + k] as u32;
                    }
                }
            }
            let cnt = ((ex - bx) * (ey - by)) as u32;
            for y in by..ey {
                for x in bx..ex {
                    for k in 0..3 {
                        d[(y * w + x) * 4 + k] = (sum[k] / cnt) as u8;
                    }
                }
            }
        }
    }
}

/// Two passes of separable box blur ≈ gaussian.
fn blur_region(pm: &mut Pixmap, x0: usize, y0: usize, x1: usize, y1: usize, r: usize) {
    let w = pm.width() as usize;
    let (rw, rh) = (x1 - x0, y1 - y0);
    let d = pm.data_mut();
    let mut v: Vec<f32> = Vec::with_capacity(rw * rh * 3);
    for y in y0..y1 {
        for x in x0..x1 {
            v.extend(d[(y * w + x) * 4..(y * w + x) * 4 + 3].iter().map(|&c| c as f32));
        }
    }
    for _ in 0..2 {
        for y in 0..rh {
            blur1d(&mut v, y * rw * 3, 3, rw, r);
        }
        for x in 0..rw {
            blur1d(&mut v, x * 3, rw * 3, rh, r);
        }
    }
    for y in 0..rh {
        for x in 0..rw {
            for k in 0..3 {
                d[((y0 + y) * w + x0 + x) * 4 + k] = v[(y * rw + x) * 3 + k].round() as u8;
            }
        }
    }
}

fn blur1d(v: &mut [f32], off: usize, stride: usize, n: usize, r: usize) {
    let mut p = vec![0f32; n + 1];
    for c in 0..3 {
        for i in 0..n {
            p[i + 1] = p[i] + v[off + i * stride + c];
        }
        for i in 0..n {
            let (a, b) = (i.saturating_sub(r), (i + r + 1).min(n));
            v[off + i * stride + c] = (p[b] - p[a]) / (b - a) as f32;
        }
    }
}

// ---------- captions ----------

fn srt_time(s: &str) -> Option<f64> {
    let s = s.trim().replace(',', ".");
    let parts: Vec<f64> = s.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    Some(parts.iter().fold(0.0, |acc, p| acc * 60.0 + p))
}

/// Splits a cue into words timed by character length, chunked into phrases of max_words.
fn cue_words(start: f64, end: f64, text: &str, max_words: usize) -> Vec<Vec<Word>> {
    let ws: Vec<&str> = text.split_whitespace().collect();
    let total: f64 = ws.iter().map(|w| w.chars().count() as f64 + 1.0).sum();
    let mut t = start;
    let words: Vec<Word> = ws
        .iter()
        .map(|w| {
            let d = (end - start) * (w.chars().count() as f64 + 1.0) / total;
            t += d;
            Word { start: t - d, end: t, text: w.to_string() }
        })
        .collect();
    let mut out = vec![];
    let mut it = words.into_iter().peekable();
    while it.peek().is_some() {
        out.push(it.by_ref().take(max_words).collect());
    }
    out
}

/// SRT/VTT cues or JSON: [{start,end,text}] cues or [{start,end,word}] word timings
/// (also under a "words"/"segments" key). Returns phrases of timed words.
pub fn load_captions(path: &str, max_words: usize) -> Res<Vec<Vec<Word>>> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut phrases: Vec<Vec<Word>> = vec![];
    if path.ends_with(".json") {
        let v: Value = serde_json::from_str(&s)?;
        let arr = v.as_array().or(v["words"].as_array()).or(v["segments"].as_array()).ok_or("captions json: expected an array")?;
        let num = |o: &Value, k: &str| o[k].as_f64().ok_or_else(|| format!("captions json: item without numeric '{k}'"));
        let mut cur: Vec<Word> = vec![];
        for o in arr {
            let (start, end) = (num(o, "start")?, num(o, "end")?);
            if let Some(w) = o["word"].as_str() {
                let gap = cur.last().is_some_and(|l| start - l.end > 0.6);
                let stop = cur.last().is_some_and(|l| l.text.ends_with(['.', '?', '!']));
                if !cur.is_empty() && (cur.len() >= max_words || gap || stop) {
                    phrases.push(std::mem::take(&mut cur));
                }
                cur.push(Word { start, end, text: w.trim().to_string() });
            } else if let Some(t) = o["text"].as_str() {
                phrases.extend(cue_words(start, end, t, max_words));
            }
        }
        if !cur.is_empty() {
            phrases.push(cur);
        }
    } else {
        for block in s.replace('\r', "").split("\n\n") {
            let lines: Vec<&str> = block.lines().collect();
            let Some(i) = lines.iter().position(|l| l.contains("-->")) else { continue };
            let (a, b) = lines[i].split_once("-->").unwrap();
            let b = b.split_whitespace().next().unwrap_or("");
            let (Some(start), Some(end)) = (srt_time(a), srt_time(b)) else { continue };
            phrases.extend(cue_words(start, end, &lines[i + 1..].join(" "), max_words));
        }
    }
    phrases.retain(|p| !p.is_empty());
    if phrases.is_empty() {
        return Err(format!("{path}: no captions found").into());
    }
    Ok(phrases)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::test_util::tmp;

    #[test]
    fn text_breaks_and_accent() {
        let (w, y) = ([255; 4], [255, 212, 0, 255]);
        let ws = text_words("POV: a\nlike a *Christmas movie*", w, y);
        let got: Vec<(&str, bool)> = ws.iter().map(|(s, c)| (s.as_str(), *c == y)).collect();
        assert_eq!(got, [("POV:", false), ("a", false), ("\n", false), ("like", false), ("a", false), ("Christmas", true), ("movie", true)]);
    }

    #[test]
    fn captions_srt_and_json() {
        let f = tmp("c.srt");
        std::fs::write(&f, "1\n00:00:01,000 --> 00:00:03,000\nhello big world\nagain now\n\n2\n00:00:04,000 --> 00:00:05,000\nbye\n").unwrap();
        let p = load_captions(&f, 3).unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["hello", "big", "world"]);
        assert!((p[0][0].start - 1.0).abs() < 1e-9 && (p[1][1].end - 3.0).abs() < 1e-9);
        let j = tmp("c.json");
        std::fs::write(&j, r#"[{"word":"a","start":0,"end":0.2},{"word":"b.","start":0.2,"end":0.4},{"word":"c","start":0.5,"end":0.7}]"#).unwrap();
        assert_eq!(load_captions(&j, 4).unwrap().len(), 2);
    }

    #[test]
    fn pixel_ops_stay_in_bounds() {
        let mut pm = Pixmap::new(50, 30).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(200, 100, 50, 255));
        blur_region(&mut pm, 0, 0, 50, 30, 40);
        pixelate_region(&mut pm, 45, 25, 50, 30, 16);
        vignette(&mut pm, 0.8);
        adjust(&mut pm, 0.1, 1.2, 0.0);
        let p = pm.pixel(25, 15).unwrap();
        assert_eq!(p.red(), p.green()); // saturation 0 → grey
        assert_eq!(parse_color("#FFD40080"), Some([255, 212, 0, 128]));
        assert_eq!(parse_color("#12"), None);
    }
}
