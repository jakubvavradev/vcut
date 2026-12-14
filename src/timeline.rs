//! Timeline: DSL → render tree → per-frame CPU compositing → ffmpeg encode; verify_cuts.
//!
//! Tree semantics: a chain starts with a source leaf; each `| op` wraps everything built so
//! far (Apply), `concat(chain)` joins the current tree with another one (Concat, optional
//! crossfade overlap). Ops are therefore relative to the start of what they wrap.
use crate::analyze;
use crate::dsl::{self, Call, Unit, Val};
use crate::fx::{self, Args, Ctx, Op, Window};
use crate::media::{self, FrameReader, Probe, Res, AUDIO_WIN};
use crate::render::{self, fmt_time, label, BG, GAP};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use tiny_skia::{Color, FilterQuality, Pixmap, PixmapPaint, Transform};

pub enum Node {
    Leaf(Box<Leaf>),
    Concat { a: Box<Node>, b: Box<Node>, ov: u64, len: u64 },
    Apply { child: Box<Node>, op: Op, win: Window },
}

pub struct Leaf {
    src: Src,
    len: u64,
    speed: (f64, f64),
    reader: Option<FrameReader>,
    cur: Option<(u64, Vec<u8>)>,
}

enum Src {
    Clip { path: String, p: Probe, start: u64, end: u64 },
    Still(Vec<u8>),
}

fn vf(cx: &Ctx) -> String {
    let (w, h) = (cx.w, cx.h);
    if cx.cover {
        format!("scale={w}:{h}:force_original_aspect_ratio=increase:flags=bicubic,crop={w}:{h},setsar=1,format=rgb24")
    } else {
        format!("scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bicubic,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=rgb24")
    }
}

/// Output frames of a clip range played at speed ramp s (average speed sets the length).
fn clip_len(start: u64, end: u64, p: &Probe, s: (f64, f64), cx: &Ctx) -> u64 {
    let src = (end - start) as f64 / p.fps();
    ((src * 2.0 / (s.0 + s.1) * cx.fps()).round() as u64).max(1)
}

fn leaf(src: Src, len: u64, speed: (f64, f64)) -> Node {
    Node::Leaf(Box::new(Leaf { src, len: len.max(1), speed, reader: None, cur: None }))
}

fn concat(a: Node, b: Node, ov_secs: f64, cx: &Ctx) -> Node {
    let ov = cx.frames(ov_secs).min(a.len() - 1).min(b.len() - 1);
    let len = a.len() + b.len() - ov;
    Node::Concat { a: Box::new(a), b: Box::new(b), ov, len }
}

impl Leaf {
    fn frame(&mut self, i: u64, cx: &Ctx) -> Res<Pixmap> {
        let mut pm = Pixmap::new(cx.w, cx.h).ok_or("bad output size")?;
        match &self.src {
            Src::Still(rgb) => render::blit_rgb(&mut pm, rgb, cx.w, 0, 0),
            Src::Clip { path, p, start, end } => {
                // speed ramp a->b over the leaf: src_t = a t + (b-a) t^2 / 2D
                let (a, b) = self.speed;
                let (t, d) = (i as f64 / cx.fps(), self.len as f64 / cx.fps());
                let st = a * t + (b - a) * t * t / (2.0 * d);
                let n = (start + (st * p.fps() + 1e-6) as u64).min(end - 1);
                if !matches!(&self.cur, Some((k, _)) if *k == n) {
                    let reopen = match &self.reader {
                        None => true,
                        Some(r) => n < r.next || n > r.next + 90,
                    };
                    if reopen {
                        self.reader = Some(FrameReader::open(path, p, n, &vf(cx))?);
                    }
                    let r = self.reader.as_mut().unwrap();
                    while r.next <= n {
                        let mut buf = vec![0u8; (cx.w * cx.h * 3) as usize];
                        if !r.read(&mut buf)? {
                            break; // past the real end: hold the last frame
                        }
                        self.cur = Some((r.next - 1, buf));
                    }
                    match &mut self.cur {
                        Some(c) => c.0 = n,
                        None => return Err(format!("{path}: no frame {n} (past end?)").into()),
                    }
                }
                render::blit_rgb(&mut pm, &self.cur.as_ref().unwrap().1, cx.w, 0, 0);
            }
        }
        if i + 1 >= self.len {
            self.reader = None; // free the decoder once the leaf is done
        }
        Ok(pm)
    }
}

impl Node {
    pub fn len(&self) -> u64 {
        match self {
            Node::Leaf(l) => l.len,
            Node::Concat { len, .. } => *len,
            Node::Apply { child, .. } => child.len(),
        }
    }

    /// Frame g (0-based, relative to this node) of the composited output.
    pub fn render(&mut self, g: u64, cx: &Ctx) -> Res<Pixmap> {
        match self {
            Node::Leaf(l) => {
                let i = g.min(l.len - 1);
                l.frame(i, cx)
            }
            Node::Concat { a, b, ov, .. } => {
                let al = a.len();
                let bs = al - *ov;
                if g < bs {
                    a.render(g, cx)
                } else if g >= al {
                    b.render(g - bs, cx)
                } else {
                    let mut x = a.render(g, cx)?;
                    let y = b.render(g - bs, cx)?;
                    fx::blend(&mut x, &y, (g - bs + 1) as f32 / (*ov + 1) as f32);
                    Ok(x)
                }
            }
            Node::Apply { child, op, win } => {
                let mut pm = child.render(g, cx)?;
                op.apply(&mut pm, g as f64 / cx.fps(), win, cx);
                Ok(pm)
            }
        }
    }
}

fn speed(n: &mut Node, s: (f64, f64), cx: &Ctx) -> Result<(), String> {
    match n {
        Node::Leaf(l) => {
            let old = (l.speed.0 + l.speed.1) / 2.0;
            l.speed = s;
            l.len = match &l.src {
                Src::Clip { p, start, end, .. } => clip_len(*start, *end, p, s, cx),
                Src::Still(_) => ((l.len as f64 * old * 2.0 / (s.0 + s.1)).round() as u64).max(1),
            };
            Ok(())
        }
        Node::Concat { a, b, ov, len } => {
            speed(a, s, cx)?;
            speed(b, s, cx)?;
            *ov = (*ov).min(a.len() - 1).min(b.len() - 1);
            *len = a.len() + b.len() - *ov;
            Ok(())
        }
        Node::Apply { .. } => Err("put speed() before effects (right after clip(), remove_silence() or concat())".into()),
    }
}

pub struct Plan {
    pub root: Node,
    pub cx: Ctx,
    pub out: String,
    pub preset: String,
}

const CLIP: &[&str] = &["file", "frame", "t"];

struct Builder {
    cx: Ctx,
    probes: HashMap<String, Probe>,
}

impl Builder {
    fn probe(&mut self, path: &str) -> Res<Probe> {
        if let Some(p) = self.probes.get(path) {
            return Ok(p.clone());
        }
        let p = media::probe(path)?;
        self.probes.insert(path.into(), p.clone());
        Ok(p)
    }

    fn source(&mut self, c: &Call) -> Res<Node> {
        let cx = self.cx;
        match c.name.as_str() {
            "clip" => {
                let a = Args::new(c, CLIP)?;
                let path = a.file("file")?;
                let p = self.probe(&path).map_err(|e| a.err(e))?;
                let total = p.frame_count().max(1);
                let fps = p.fps();
                let to_f = |v: &Val, secs: bool| -> Option<u64> {
                    let Val::Num(x, u) = v else { return None };
                    let f = match u {
                        Unit::F => *x,
                        Unit::S => x * fps,
                        Unit::Ms => x / 1000.0 * fps,
                        Unit::None => if secs { x * fps } else { *x },
                    };
                    (f >= 0.0).then(|| f.round() as u64)
                };
                let (s, e) = match (a.get("frame"), a.get("t")) {
                    (Some(Val::Range(x, y)), None) => (to_f(x, false), to_f(y, false)),
                    (None, Some(Val::Range(x, y))) => (to_f(x, true), to_f(y, true)),
                    (None, None) => (Some(0), Some(total)),
                    _ => return Err(a.err("use frame: 120..450 or t: 4.0s..9.5s (half-open range)")),
                };
                let (start, end) = s.zip(e).ok_or_else(|| a.err("bad range"))?;
                let end = end.min(total);
                if start >= end {
                    return Err(a.err(format!("empty range {start}..{end} (clip has ~{total} frames)")));
                }
                let len = clip_len(start, end, &p, (1.0, 1.0), &cx);
                Ok(leaf(Src::Clip { path, p, start, end }, len, (1.0, 1.0)))
            }
            "image" => {
                let a = Args::new(c, &["file", "dur"])?;
                let rgb = media::decode_still(&a.file("file")?, &vf(&cx), (cx.w * cx.h * 3) as usize).map_err(|e| a.err(e))?;
                Ok(leaf(Src::Still(rgb), cx.frames(a.secs("dur", cx.fps())?.unwrap_or(3.0)), (1.0, 1.0)))
            }
            "color" => {
                let a = Args::new(c, &["color", "dur"])?;
                let col = a.color("color", [0, 0, 0, 255])?;
                let rgb = [col[0], col[1], col[2]].repeat((cx.w * cx.h) as usize);
                Ok(leaf(Src::Still(rgb), cx.frames(a.secs("dur", cx.fps())?.unwrap_or(3.0)), (1.0, 1.0)))
            }
            n => Err(Args::e(c, format!("a chain must start with clip(), image() or color(), not {n}()"))),
        }
    }

    fn chain(&mut self, calls: &[Call]) -> Res<(Node, Option<f64>)> {
        let cx = self.cx;
        let fps = cx.fps();
        let mut node = self.source(&calls[0])?;
        let mut xf = None;
        for c in &calls[1..] {
            match c.name.as_str() {
                "export" => return Err(Args::e(c, "must be the last step of the main chain")),
                "clip" | "image" | "color" => {
                    return Err(Args::e(c, "a source can only start a chain; append it with concat(...)"));
                }
                "crossfade" => xf = Some(Args::new(c, &["d"])?.secs("d", fps)?.unwrap_or(0.5)),
                "concat" => {
                    let mut kw = None;
                    let mut subs = vec![];
                    for a in &c.args {
                        match (&a.key, &a.val) {
                            (None, Val::Chain(ch)) => subs.push(ch),
                            (Some(k), v) if k == "crossfade" => {
                                kw = Some(fx::secs(v, fps).ok_or_else(|| Args::e(c, "crossfade: expected a time like 0.4s"))?)
                            }
                            _ => return Err(Args::e(c, "takes chains: concat(clip(\"b.mp4\") | crossfade(0.4s), ...) [crossfade: 0.4s]")),
                        }
                    }
                    if subs.is_empty() {
                        return Err(Args::e(c, "needs at least one chain"));
                    }
                    for ch in subs {
                        let (sub, x) = self.chain(ch)?;
                        node = concat(node, sub, x.or(kw).unwrap_or(0.0), &cx);
                    }
                }
                "speed" => {
                    let a = Args::new(c, &["x"])?;
                    let s = a.anim("x", 1.0)?;
                    if s.0 <= 0.0 || s.1 <= 0.0 {
                        return Err(a.err("must be > 0"));
                    }
                    speed(&mut node, (s.0, s.1), &cx).map_err(|e| a.err(e))?;
                }
                "remove_silence" => node = self.remove_silence(node, c)?,
                _ => {
                    let (op, from, to, ease) = fx::build(c, &cx)?;
                    let len_s = node.len() as f64 / fps;
                    let win = Window { from: from.unwrap_or(0.0), to: to.unwrap_or(len_s).min(len_s), ease };
                    if win.to <= win.from {
                        return Err(Args::e(c, format!("empty window {:.3}s..{:.3}s (it wraps {len_s:.3}s)", win.from, win.to)));
                    }
                    node = Node::Apply { child: Box::new(node), op, win };
                }
            }
        }
        Ok((node, xf))
    }

    /// Replaces a clip leaf by a concat of its non-silent parts (each padded by `pad`).
    fn remove_silence(&mut self, node: Node, c: &Call) -> Res<Node> {
        let cx = self.cx;
        let a = Args::new(c, &["db", "min", "pad"])?;
        let db = a.num("db", -40.0)? as f32;
        let min = a.secs("min", cx.fps())?.unwrap_or(0.4);
        let pad = a.secs("pad", cx.fps())?.unwrap_or(0.1);
        let Node::Leaf(l) = &node else { return Err(a.err("must directly follow clip(...)")) };
        let Src::Clip { path, p, start, end } = &l.src else { return Err(a.err("needs a clip(...) source")) };
        if p.audio.is_none() {
            return Err(a.err("clip has no audio"));
        }
        let t0 = p.frame_time(*start);
        let levels = media::audio_db(path, Some((t0, p.frame_time(*end) - t0)))?;
        let sil = analyze::silences(&levels, db, (min / AUDIO_WIN).ceil() as usize);
        let mut parts: Vec<(u64, u64)> = vec![];
        for (s, e) in analyze::complement(&sil, levels.len()) {
            let fs = start + ((s as f64 * AUDIO_WIN - pad).max(0.0) * p.fps()).floor() as u64;
            let fe = (start + ((e as f64 * AUDIO_WIN + pad) * p.fps()).ceil() as u64).min(*end);
            match parts.last_mut() {
                Some(l) if fs <= l.1 => l.1 = l.1.max(fe),
                _ if fe > fs => parts.push((fs, fe)),
                _ => {}
            }
        }
        let mut out: Option<Node> = None;
        for (s, e) in parts {
            let n = leaf(Src::Clip { path: path.clone(), p: p.clone(), start: s, end: e }, clip_len(s, e, p, l.speed, &cx), l.speed);
            out = Some(match out {
                None => n,
                Some(prev) => concat(prev, n, 0.0, &cx),
            });
        }
        out.ok_or_else(|| a.err("nothing above the db threshold"))
    }
}

/// Parses and plans a script (no rendering). `draft` forces 480p + preset draft.
pub fn plan(src: &str, draft: bool) -> Res<Plan> {
    let calls = dsl::parse(src)?;
    let last = calls.last().unwrap();
    if last.name != "export" || calls.len() < 2 {
        return Err(format!("the script must be source | ... | export(\"out.mp4\") (last step is {}())", last.name).into());
    }
    let ex = Args::new(last, &["file", "preset", "size", "fps", "fit"])?;
    let out = ex.file("file")?;
    let preset = if draft { "draft".to_string() } else { ex.str("preset")?.unwrap_or_else(|| "fast".into()) };
    if !["draft", "fast", "final"].contains(&preset.as_str()) {
        return Err(ex.err("preset: draft, fast or final"));
    }
    let (mut w, mut h, mut fps) = (1920u32, 1080u32, (30u64, 1u64));
    if calls[0].name == "clip" {
        let p = media::probe(&Args::new(&calls[0], CLIP)?.file("file")?)?;
        (w, h, fps) = (p.width, p.height, (p.fps_num, p.fps_den));
    }
    if let Some(s) = ex.str("size")? {
        (w, h) = s
            .split_once('x')
            .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
            .filter(|&(a, b): &(u32, u32)| a >= 16 && b >= 16 && a <= 8192 && b <= 8192)
            .ok_or_else(|| ex.err("size: use \"1080x1920\""))?;
    }
    if ex.get("fps").is_some() {
        fps = ((ex.num("fps", 30.0)?.clamp(1.0, 240.0) * 1000.0).round() as u64, 1000);
    }
    let full_h = h as f32;
    if preset == "draft" && h > 480 {
        w = (w as f32 * 480.0 / h as f32).round() as u32;
        h = 480;
    }
    let even = |x: u32| (x / 2 * 2).max(2);
    let cover = match ex.str("fit")?.as_deref() {
        None | Some("contain") => false,
        Some("cover") => true,
        Some(f) => return Err(ex.err(format!("fit: '{f}' (contain or cover)"))),
    };
    let cx = Ctx { w: even(w), h: even(h), fps_num: fps.0, fps_den: fps.1, scale: h as f32 / full_h, cover };
    let mut b = Builder { cx, probes: HashMap::new() };
    let (root, xf) = b.chain(&calls[..calls.len() - 1])?;
    if xf.is_some() {
        return Err("crossfade() belongs inside concat(...): concat(clip(\"b.mp4\") | crossfade(0.4s))".into());
    }
    Ok(Plan { root, cx, out, preset })
}

/// Output frame of every join: (first frame of the incoming segment, crossfade frames).
fn splices(n: &Node, off: u64, v: &mut Vec<(u64, u64)>) {
    match n {
        Node::Concat { a, b, ov, .. } => {
            let bs = off + a.len() - ov;
            splices(a, off, v);
            v.push((bs, *ov));
            splices(b, bs, v);
        }
        Node::Apply { child, .. } => splices(child, off, v),
        Node::Leaf(_) => {}
    }
}

fn splice_json(p: &Plan) -> Vec<Value> {
    let mut sp = vec![];
    splices(&p.root, 0, &mut sp);
    sp.iter()
        .enumerate()
        .map(|(i, &(f, ov))| json!({"cut": i + 1, "frame": f, "t": r3(f as f64 / p.cx.fps()), "crossfade": r3(ov as f64 / p.cx.fps())}))
        .collect()
}

fn r3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Timeline facts without rendering (`run --dry-run`).
pub fn summary(p: &Plan) -> Value {
    let len = p.root.len();
    json!({"output": p.out, "preset": p.preset, "width": p.cx.w, "height": p.cx.h,
           "fps": r3(p.cx.fps()), "frames": len, "duration": r3(len as f64 / p.cx.fps()), "splices": splice_json(p)})
}

// ---------- audio: the tree becomes one ffmpeg filter graph ----------

#[derive(Default)]
struct Audio {
    inputs: Vec<String>,
    graph: Vec<String>,
    n_in: usize,
    n_lbl: usize,
}

impl Audio {
    fn input(&mut self, pre: &[String], path: &str) -> usize {
        self.inputs.extend(pre.iter().cloned());
        self.inputs.extend(["-i".to_string(), path.to_string()]);
        self.n_in += 1;
        self.n_in // input 0 is the video pipe
    }
    fn label(&mut self) -> String {
        self.n_lbl += 1;
        format!("a{}", self.n_lbl)
    }

    fn build(&mut self, node: &Node, cx: &Ctx) -> String {
        let out = self.label();
        match node {
            Node::Leaf(l) => {
                let d = l.len as f64 / cx.fps();
                match &l.src {
                    Src::Clip { path, p, start, end } if p.audio.is_some() => {
                        let (t0, sd) = (p.frame_time(*start), (*end - *start) as f64 / p.fps());
                        let i = self.input(&["-ss".into(), format!("{t0:.6}"), "-t".into(), format!("{sd:.6}")], path);
                        // ponytail: speed ramps use their average tempo for audio
                        let mut tempo = String::new();
                        let mut s = (l.speed.0 + l.speed.1) / 2.0;
                        while s < 0.5 {
                            tempo += "atempo=0.5,";
                            s /= 0.5;
                        }
                        if (s - 1.0).abs() > 1e-6 {
                            tempo += &format!("atempo={s:.6},");
                        }
                        self.graph.push(format!(
                            "[{i}:a:0]aresample=48000,aformat=channel_layouts=stereo,asetpts=PTS-STARTPTS,{tempo}apad,atrim=end={d:.6}[{out}]"
                        ));
                    }
                    _ => self.graph.push(format!("anullsrc=r=48000:cl=stereo,atrim=end={d:.6}[{out}]")),
                }
            }
            Node::Concat { a, b, ov, .. } => {
                let (x, y) = (self.build(a, cx), self.build(b, cx));
                self.graph.push(if *ov > 0 {
                    format!("[{x}][{y}]acrossfade=d={:.6}:c1=tri:c2=tri[{out}]", *ov as f64 / cx.fps())
                } else {
                    format!("[{x}][{y}]concat=n=2:v=0:a=1[{out}]")
                });
            }
            Node::Apply { child, op, win } => {
                let c = self.build(child, cx);
                let (f, t) = (win.from, win.to);
                let filter = match op {
                    Op::Fade { out: false, d } => format!("afade=t=in:st={f:.6}:d={d:.6}"),
                    Op::Fade { out: true, d } => format!("afade=t=out:st={:.6}:d={d:.6}", (t - d).max(0.0)),
                    Op::Volume(v) => format!("volume={v}:enable='between(t,{f:.6},{t:.6})'"),
                    Op::Music { path, vol, start, fade } => {
                        let i = self.input(&["-ss".into(), format!("{start:.6}"), "-stream_loop".into(), "-1".into()], path);
                        let m = self.label();
                        let ms = (f * 1000.0).round() as u64;
                        self.graph.push(format!(
                            "[{i}:a:0]aresample=48000,aformat=channel_layouts=stereo,volume={vol},atrim=end={:.6},afade=t=out:st={:.6}:d={fade:.6},adelay={ms}|{ms}[{m}]",
                            t - f, (t - f - fade).max(0.0)
                        ));
                        self.graph.push(format!("[{c}][{m}]amix=inputs=2:duration=first:normalize=0[{out}]"));
                        return out;
                    }
                    _ => "anull".into(),
                };
                self.graph.push(format!("[{c}]{filter}[{out}]"));
            }
        }
        out
    }
}

/// Renders every frame on the CPU and pipes RGBA into ffmpeg (libx264 + AAC).
pub fn export(plan: Plan, progress: bool) -> Res<Value> {
    let summary = summary(&plan);
    let Plan { mut root, cx, out, preset } = plan;
    let len = root.len();
    let mut au = Audio::default();
    let last = au.build(&root, &cx);
    au.graph.push(format!("[{last}]apad[aout]"));
    let (x264, crf) = match preset.as_str() {
        "draft" => ("ultrafast", "30"),
        "final" => ("slow", "18"),
        _ => ("veryfast", "23"),
    };
    let mut child = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-f", "rawvideo", "-pix_fmt", "rgba"])
        .args(["-s", &format!("{}x{}", cx.w, cx.h), "-framerate", &format!("{}/{}", cx.fps_num, cx.fps_den), "-i", "-"])
        .args(&au.inputs)
        .args(["-filter_complex", &au.graph.join(";"), "-map", "0:v", "-map", "[aout]"])
        .args(["-c:v", "libx264", "-preset", x264, "-crf", crf, "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-b:a", "160k", "-shortest", "-movflags", "+faststart", &out])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    let mut stderr = child.stderr.take().unwrap();
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let started = std::time::Instant::now();
    {
        let mut stdin = child.stdin.take().unwrap();
        for g in 0..len {
            let pm = root.render(g, &cx)?;
            if stdin.write_all(pm.data()).is_err() {
                break; // ffmpeg died; its stderr says why
            }
            if progress && g % 30 == 0 {
                eprint!("\rrender {g}/{len}");
            }
        }
    }
    let status = child.wait()?;
    let err = errs.join().unwrap_or_default();
    if progress {
        eprintln!("\rrender {len}/{len}");
    }
    if !status.success() {
        return Err(format!("ffmpeg encode failed: {}", err.trim()).into());
    }
    let mut j = summary;
    j["render_seconds"] = r3(started.elapsed().as_secs_f64()).into();
    Ok(j)
}

/// One row per splice: 3 frames before | red bar | 3 frames after (after a crossfade ends).
pub fn verify(plan: Plan, out: &str) -> Res<Value> {
    let splices_j = splice_json(&plan);
    let Plan { mut root, cx, .. } = plan;
    let len = root.len();
    let mut sp = vec![];
    splices(&root, 0, &mut sp);
    if sp.is_empty() {
        return Ok(json!({"splices": [], "note": "single segment, nothing to verify"}));
    }
    let shown = sp.len().min(24);
    const TW: u32 = 240;
    const CUT: u32 = 14;
    let th = ((TW as f32 * cx.h as f32 / cx.w as f32 / 2.0).round() as u32).max(1) * 2;
    let mut want: BTreeMap<u64, Vec<(u32, u32)>> = BTreeMap::new();
    for (r, &(j, ov)) in sp.iter().take(shown).enumerate() {
        for k in 1..=3u64 {
            if let Some(g) = j.checked_sub(k) {
                want.entry(g).or_default().push((r as u32, 3 - k as u32));
            }
        }
        for k in 0..3u64 {
            if j + ov + k < len {
                want.entry(j + ov + k).or_default().push((r as u32, 3 + k as u32));
            }
        }
    }
    let mut pm = Pixmap::new(6 * (TW + GAP) + GAP + CUT, shown as u32 * (th + GAP) + GAP).ok_or("sheet too large")?;
    pm.fill(Color::from_rgba8(BG[0], BG[1], BG[2], 255));
    let (sx, sy) = (TW as f32 / cx.w as f32, th as f32 / cx.h as f32);
    let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    for (g, spots) in want {
        let f = root.render(g, &cx)?;
        for (r, col) in spots {
            let x = (GAP + col * (TW + GAP) + if col >= 3 { CUT } else { 0 }) as f32;
            let y = (GAP + r * (th + GAP)) as f32;
            pm.draw_pixmap(0, 0, f.as_ref(), &paint, Transform::from_row(sx, 0.0, 0.0, sy, x, y), None);
            label(&mut pm, &format!("#{g} {}", fmt_time(g as f64 / cx.fps())), x + 2.0, y + 2.0, 12.0);
        }
    }
    for (r, &(_, ov)) in sp.iter().take(shown).enumerate() {
        let x = (GAP + 3 * (TW + GAP)) as f32 + (CUT as f32 - 4.0) / 2.0 - GAP as f32 / 2.0;
        let y = (GAP + r as u32 * (th + GAP)) as f32;
        render::rect(&mut pm, x, y, 4.0, th as f32, [255, 50, 50, 255]);
        let tag = if ov > 0 { format!("cut {} · xfade {:.2}s", r + 1, ov as f64 / cx.fps()) } else { format!("cut {}", r + 1) };
        label(&mut pm, &tag, x + 8.0, y + th as f32 - 20.0, 12.0);
    }
    pm.save_png(out)?;
    Ok(json!({"image": out, "splices": splices_j, "shown": shown, "frames": len}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::test_util::*;

    #[test]
    fn speed_maps_frames_exactly() {
        let f = ramp();
        let mut p = plan(&format!("clip(\"{f}\", frame: 5..15) | speed(2) | export(\"x.mp4\")"), false).unwrap();
        assert_eq!(p.root.len(), 5);
        for i in 0..5 {
            let pm = p.root.render(i, &p.cx).unwrap();
            assert_eq!(level(pm.pixel(32, 32).unwrap().red()), 5 + 2 * i, "out frame {i}");
        }
        // random access backwards reopens the decoder
        assert_eq!(level(p.root.render(1, &p.cx).unwrap().pixel(32, 32).unwrap().red()), 7);
    }

    #[test]
    fn full_export_with_every_effect() {
        let f = tsrc();
        let srt = tmp("t.srt");
        std::fs::write(&srt, "1\n00:00:00,100 --> 00:00:01,200\nhello caption world\n").unwrap();
        let logo = tmp("logo.png");
        ff(&["-f", "lavfi", "-i", "color=c=red@0.5:s=40x20,format=rgba", "-frames:v", "1", &logo]);
        let out = tmp("out.mp4");
        let script = format!(r##"
            clip("{f}", frame: 0..45)
              | fade_in(0.2s)
              | text("Key Insight", style: pill_dark, from: 0.1s, to: 1.2s, anim: pop)
              | overlay("{logo}", pos: top_right, scale: 0.15, opacity: 0.8)
              | zoom(1.0 -> 1.15, x: 0.4 -> 0.6, ease: ease_in_out)
              | adjust(brightness: 0.05, contrast: 1.1, saturation: 1.2)
              | vignette(0.4)
              | blur(x: 0.1, y: 0.1, w: 0.2, h: 0.2)
              | pixelate(x: 0.6, y: 0.6, w: 0.2, h: 0.2, size: 8)
              | concat(clip("{f}", frame: 45..90) | rect(x: 0, y: 0.8, w: 1, h: 0.2, radius: 8) | crossfade(0.2s))
              | captions("{srt}", mode: word, style: pill_light)
              | progress_bar(color: "#FFD400")
              | music("{f}", volume: 0.2)
              | fade_out(0.3s)
              | export("{out}", preset: draft)
        "##);
        let p = plan(&script, false).unwrap();
        assert_eq!(p.root.len(), 84); // 45 + 45 - 6 crossfade frames @30fps
        assert_eq!(summary(&p)["splices"][0]["frame"], 39);
        export(p, false).unwrap();
        let j = crate::analyze::inspect(&out, &Default::default()).unwrap();
        assert_eq!(j["frames"], 84, "{j}");
        assert_eq!(j["audio"]["channels"], 2);
        assert!((j["duration"].as_f64().unwrap() - 2.8).abs() < 0.1, "{j}");

        let v = tmp("verify.png");
        let r = verify(plan(&script, true).unwrap(), &v).unwrap();
        assert_eq!(r["splices"].as_array().unwrap().len(), 1);
        assert!(Pixmap::load_png(&v).is_ok());
    }

    #[test]
    fn remove_silence_drops_the_gap() {
        let f = scene(); // tone 0–1 s, silence 1–2.5 s, tone 2.5–4 s @25fps
        let p = plan(&format!("clip(\"{f}\") | remove_silence(pad: 0.1s) | export(\"x.mp4\")"), false).unwrap();
        let s = summary(&p);
        assert_eq!(s["splices"].as_array().unwrap().len(), 1, "{s}");
        let n = p.root.len() as i64;
        assert!((n - 68).abs() <= 3, "{n} frames"); // (1.1 + 1.6) s * 25
    }

    #[test]
    fn helpful_errors() {
        let f = ramp();
        let e = |s: &str| plan(s, false).err().unwrap().to_string();
        assert!(e(&format!("clip(\"{f}\") | txt(\"a\") | export(\"o.mp4\")")).contains("unknown operation 'txt'"));
        assert!(e(&format!("clip(\"{f}\") | text(\"a\", colour: red) | export(\"o.mp4\")")).contains("unknown argument 'colour'"));
        assert!(e(&format!("clip(\"{f}\", frame: 30..40) | export(\"o.mp4\")")).contains("empty range"));
        assert!(e(&format!("clip(\"{f}\")")).contains("must be source | ... | export"));
        assert!(e(&format!("clip(\"{f}\") | text(\"a\") | speed(2) | export(\"o.mp4\")")).contains("before effects"));
    }
}
