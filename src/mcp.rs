//! Minimal stdio MCP server (JSON-RPC 2.0, one message per line). Tools wrap the CLI commands;
//! image tools return the PNG inline so the agent sees it without another read.
use crate::media::Res;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

const INSTRUCTIONS: &str = "vcut edits video frame-accurately. Workflow: inspect (JSON index: fps, frames, scenes, silences) -> overview (contact sheet) -> loupe (every frame around a candidate cut, with waveform) -> write a DSL script -> run with dry_run, verify_cuts -> run (draft) -> run (final). Call the skill tool once for the full DSL reference.";

fn tools() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let n = |d: &str| json!({"type": "number", "description": d});
    let script = s("vcut DSL script ending in | export(\"out.mp4\")");
    json!([
        {"name": "inspect", "description": "Video index as compact JSON: size, exact fps, frame count, keyframes, scene cuts {frame,t,score}, audio silences/speech [start,end] s.",
         "inputSchema": {"type": "object", "required": ["path"], "properties": {"path": s("video file"), "scene_threshold": n("default 0.3"), "silence_db": n("default -40"), "min_silence": n("seconds, default 0.3")}}},
        {"name": "overview", "description": "Contact sheet PNG of the whole video, '#frame m:ss.mmm' on each tile. Default ~30 evenly spaced tiles.",
         "inputSchema": {"type": "object", "required": ["path"], "properties": {"path": s("video file"), "every": s("spacing like 5s or 120f"), "frames": s("comma list of frame numbers, e.g. scene cuts from inspect"), "scenes": json!({"type": "boolean", "description": "detect scene cuts (full decode, slow)"}), "cols": n("default 5"), "width": n("tile px, default 320"), "out": s("png path (default temp)")}}},
        {"name": "loupe", "description": "Every frame (or every step-th) around a time, center framed red, with that frame's audio waveform (green sound / grey silence). Use to pick exact cut frames.",
         "inputSchema": {"type": "object", "required": ["path", "at"], "properties": {"path": s("video file"), "at": s("14.2s | 300ms | 852f"), "span": s("each side, default 1s"), "step": n("frame step, default auto (<=40 tiles)"), "cols": n("default 8"), "width": n("tile px, default 192"), "out": s("png path")}}},
        {"name": "verify_cuts", "description": "Renders 3 frames before and 3 after every splice of a script (draft quality) in one PNG, so each edit can be checked before export.",
         "inputSchema": {"type": "object", "required": ["script"], "properties": {"script": script.clone(), "out": s("png path")}}},
        {"name": "run", "description": "Plans and renders a DSL script to MP4. dry_run returns length + splice list without rendering; draft renders 480p fast.",
         "inputSchema": {"type": "object", "required": ["script"], "properties": {"script": script, "draft": json!({"type": "boolean"}), "dry_run": json!({"type": "boolean"})}}},
        {"name": "skill", "description": "Full vcut guide: workflow, time units, every DSL operation and argument.", "inputSchema": {"type": "object", "properties": {}}}
    ])
}

fn temp_png(kind: &str) -> String {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("vcut-{kind}-{}-{n}.png", std::process::id())).to_string_lossy().into_owned()
}

fn b64(d: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(d.len() * 4 / 3 + 4);
    for c in d.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

fn call_tool(name: &str, a: &Value) -> Res<Value> {
    let s = |k: &str| a[k].as_str().map(String::from);
    let req = |k: &str| s(k).ok_or_else(|| format!("missing '{k}'"));
    let u = |k: &str, d: u64| a[k].as_u64().unwrap_or(d);
    let out = |kind: &str| s("out").unwrap_or_else(|| temp_png(kind));
    match name {
        "inspect" => {
            let d = crate::analyze::Opts::default();
            let o = crate::analyze::Opts {
                scene_threshold: a["scene_threshold"].as_f64().map_or(d.scene_threshold, |x| x as f32),
                silence_db: a["silence_db"].as_f64().map_or(d.silence_db, |x| x as f32),
                min_silence: a["min_silence"].as_f64().unwrap_or(d.min_silence),
            };
            crate::analyze::inspect(&req("path")?, &o)
        }
        "overview" => {
            let frames = match &a["frames"] {
                Value::Array(v) => Some(v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")),
                Value::String(x) => Some(x.clone()),
                _ => None,
            };
            crate::overview_cmd(&req("path")?, s("every").as_deref(), frames.as_deref(), a["scenes"].as_bool().unwrap_or(false), 0.3,
                                u("cols", 5) as u32, u("width", 320) as u32, &out("overview"))
        }
        "loupe" => crate::loupe_cmd(&req("path")?, &req("at")?, s("span").as_deref(), a["step"].as_u64(),
                                    u("cols", 8) as u32, u("width", 192) as u32, -40.0, &out("loupe")),
        "verify_cuts" => crate::timeline::verify(crate::timeline::plan(&req("script")?, true)?, &out("verify")),
        "run" => {
            let p = crate::timeline::plan(&req("script")?, a["draft"].as_bool().unwrap_or(false))?;
            if a["dry_run"].as_bool().unwrap_or(false) {
                Ok(crate::timeline::summary(&p))
            } else {
                crate::timeline::export(p, false)
            }
        }
        "skill" => Ok(Value::String(crate::SKILL.into())),
        _ => Err(format!("unknown tool '{name}'").into()),
    }
}

fn tool_result(name: &str, args: &Value) -> Value {
    match call_tool(name, args) {
        Ok(Value::String(s)) => json!({"content": [{"type": "text", "text": s}]}),
        Ok(j) => {
            let mut content = vec![json!({"type": "text", "text": j.to_string()})];
            if let Some(png) = j["image"].as_str().and_then(|p| std::fs::read(p).ok()) {
                content.push(json!({"type": "image", "data": b64(&png), "mimeType": "image/png"}));
            }
            json!({"content": content})
        }
        Err(e) => json!({"content": [{"type": "text", "text": e.to_string()}], "isError": true}),
    }
}

/// One JSON-RPC message in, maybe one out (notifications get none).
pub fn handle(req: &Value) -> Option<Value> {
    let id = req.get("id")?.clone();
    let p = &req["params"];
    let result = match req["method"].as_str().unwrap_or("") {
        "initialize" => json!({
            "protocolVersion": p["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "vcut", "version": env!("CARGO_PKG_VERSION")},
            "instructions": INSTRUCTIONS,
        }),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => tool_result(p["name"].as_str().unwrap_or(""), &p["arguments"]),
        "ping" => json!({}),
        m => return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("unknown method {m}")}})),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

pub fn serve() -> Res<()> {
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle(&req),
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}})),
        };
        if let Some(r) = resp {
            writeln!(out, "{r}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol() {
        let init = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        let list = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);
        let bad = handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "run", "arguments": {"script": "clip("}}})).unwrap();
        assert_eq!(bad["result"]["isError"], true);
        assert_eq!(b64(b"Man"), "TWFu");
        assert_eq!(b64(b"Ma"), "TWE=");
    }

    #[test]
    fn loupe_returns_inline_png() {
        let f = crate::media::test_util::tsrc();
        let r = handle(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                               "params": {"name": "loupe", "arguments": {"path": f, "at": "1s", "span": "3f"}}})).unwrap();
        assert_eq!(r["result"]["content"][1]["type"], "image", "{r}");
    }
}
