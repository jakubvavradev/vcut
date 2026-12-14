mod analyze;
mod dsl;
mod fx;
mod mcp;
mod media;
mod render;
mod timeline;

use serde_json::Value;
use std::collections::HashMap;

pub const SKILL: &str = include_str!("../SKILL.md");

const HELP: &str = "vcut - headless, frame-accurate video editor for AI agents
Times: 14.2s | 300ms | 852f. Frame n is at t = n / fps (from video start).
Workflow: inspect -> overview -> loupe -> write script -> run --dry-run / verify -> run --draft -> run.

  vcut inspect <video> [--scene-threshold 0.3] [--silence-db -40] [--min-silence 0.3]
      JSON: size, exact fps, frames, keyframes, scene cuts {frame,t,score}, silences/speech [start,end] s.
  vcut overview <video> [--every 5s | --frames 0,120,890 | --scenes] [--cols 5] [--width 320] [-o overview.png]
      Contact sheet with '#frame m:ss.mmm' per tile (default ~30 tiles).
  vcut loupe <video> --at 14.2s [--span 1s] [--step N] [--cols 8] [--width 192] [-o loupe.png]
      Every frame around a time (center red) + per-frame waveform (green sound, grey silence).
  vcut run \"<script>\" | -f edit.vcut [--draft] [--dry-run]
      Render the DSL script to MP4 (--draft = 480p ultrafast; --dry-run = timeline JSON only).
  vcut verify \"<script>\" | -f edit.vcut [-o cuts.png]
      3 frames before + 3 after every splice, one row per cut.
  vcut mcp      stdio MCP server (tools: inspect, overview, loupe, verify_cuts, run, skill)
  vcut skill    print SKILL.md (DSL reference for agents)
";

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

type Flags = HashMap<String, String>;

/// First positional argument + "--key value" / "-o value" flags; `switches` take no value.
fn parse(args: &[String], switches: &[&str]) -> media::Res<(Option<String>, Flags)> {
    let mut pos = None;
    let mut flags = HashMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if switches.contains(&a.as_str()) {
            flags.insert(a.clone(), String::new());
        } else if a.starts_with('-') && a.len() > 1 {
            let v = it.next().ok_or_else(|| format!("{a}: missing value"))?;
            flags.insert(a.clone(), v.clone());
        } else if pos.is_none() {
            pos = Some(a.clone());
        } else {
            return Err(format!("unexpected argument '{a}' (quote the script)").into());
        }
    }
    Ok((pos, flags))
}

fn get<T: std::str::FromStr>(f: &Flags, k: &str, default: T) -> media::Res<T> {
    match f.get(k) {
        Some(v) => v.parse().map_err(|_| format!("{k}: bad value '{v}'").into()),
        None => Ok(default),
    }
}

fn check(f: &Flags, known: &[&str]) -> media::Res<()> {
    match f.keys().find(|k| !known.contains(&k.as_str())) {
        Some(k) => Err(format!("unknown flag {k}").into()),
        None => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn overview_cmd(path: &str, every: Option<&str>, frames: Option<&str>, scenes: bool, thr: f32, cols: u32, width: u32, out: &str) -> media::Res<Value> {
    let p = media::probe(path)?;
    let total = p.frame_count().max(1);
    let list: Vec<u64> = if let Some(list) = frames {
        // bare numbers are frame indices
        list.split(',')
            .map(|s| s.trim())
            .map(|s| p.parse_frame(&if s.ends_with(['f', 's']) { s.to_string() } else { format!("{s}f") }))
            .collect::<media::Res<_>>()?
    } else if scenes {
        std::iter::once(0)
            .chain(analyze::scene_frames(path, p.fps(), thr)?.into_iter().map(|x| x as u64).filter(|&x| x > 0))
            .collect()
    } else {
        let step = match every {
            Some(e) => p.parse_frame(e)?.max(1),
            None => total.div_ceil(30).max(1),
        };
        (0..total).step_by(step as usize).collect()
    };
    render::overview(path, &p, &list, cols, width, out)
}

#[allow(clippy::too_many_arguments)]
pub fn loupe_cmd(path: &str, at: &str, span: Option<&str>, step: Option<u64>, cols: u32, width: u32, silence_db: f32, out: &str) -> media::Res<Value> {
    let p = media::probe(path)?;
    let span = p.parse_frame(span.unwrap_or("1s"))?;
    let l = render::Loupe {
        center: p.parse_frame(at)?,
        span,
        step: step.unwrap_or((2 * span + 1).div_ceil(40)).max(1),
        cols,
        tile_w: width,
        silence_db,
    };
    render::loupe(path, &p, &l, out)
}

fn script(pos: Option<String>, f: &Flags) -> media::Res<String> {
    match (pos, f.get("-f")) {
        (Some(s), None) => Ok(s),
        (None, Some(file)) => std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}").into()),
        _ => Err("give the script as one quoted argument or with -f file.vcut".into()),
    }
}

fn real_main() -> media::Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    let video = |p: Option<String>| p.ok_or("missing <video>");
    let out = match args.first().map(String::as_str) {
        Some("inspect") => {
            let (path, f) = parse(rest, &[])?;
            check(&f, &["--scene-threshold", "--silence-db", "--min-silence"])?;
            let d = analyze::Opts::default();
            let o = analyze::Opts {
                scene_threshold: get(&f, "--scene-threshold", d.scene_threshold)?,
                silence_db: get(&f, "--silence-db", d.silence_db)?,
                min_silence: get(&f, "--min-silence", d.min_silence)?,
            };
            analyze::inspect(&video(path)?, &o)?
        }
        Some("overview") => {
            let (path, f) = parse(rest, &["--scenes"])?;
            check(&f, &["--every", "--frames", "--scenes", "--cols", "--width", "-o", "--scene-threshold"])?;
            overview_cmd(
                &video(path)?,
                f.get("--every").map(String::as_str),
                f.get("--frames").map(String::as_str),
                f.contains_key("--scenes"),
                get(&f, "--scene-threshold", analyze::Opts::default().scene_threshold)?,
                get(&f, "--cols", 5)?,
                get(&f, "--width", 320)?,
                &get(&f, "-o", "overview.png".to_string())?,
            )?
        }
        Some("loupe") => {
            let (path, f) = parse(rest, &[])?;
            check(&f, &["--at", "--span", "--step", "--cols", "--width", "-o", "--silence-db"])?;
            loupe_cmd(
                &video(path)?,
                f.get("--at").ok_or("loupe: --at is required")?,
                f.get("--span").map(String::as_str),
                f.get("--step").map(|s| s.parse()).transpose().map_err(|_| "--step: bad value")?,
                get(&f, "--cols", 8)?,
                get(&f, "--width", 192)?,
                get(&f, "--silence-db", -40.0)?,
                &get(&f, "-o", "loupe.png".to_string())?,
            )?
        }
        Some("run") => {
            let (pos, f) = parse(rest, &["--draft", "--dry-run"])?;
            check(&f, &["--draft", "--dry-run", "-f"])?;
            let p = timeline::plan(&script(pos, &f)?, f.contains_key("--draft"))?;
            if f.contains_key("--dry-run") {
                timeline::summary(&p)
            } else {
                timeline::export(p, true)?
            }
        }
        Some("verify") => {
            let (pos, f) = parse(rest, &[])?;
            check(&f, &["-f", "-o"])?;
            timeline::verify(timeline::plan(&script(pos, &f)?, true)?, &get(&f, "-o", "cuts.png".to_string())?)?
        }
        Some("mcp") => return mcp::serve(),
        Some("skill") => {
            print!("{SKILL}");
            return Ok(());
        }
        None | Some("-h" | "--help" | "help") => {
            print!("{HELP}");
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("vcut {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(c) => return Err(format!("unknown command '{c}'\n\n{HELP}").into()),
    };
    println!("{out}");
    Ok(())
}
