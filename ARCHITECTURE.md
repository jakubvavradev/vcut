# vcut — architecture

Headless, frame-accurate video engine for AI agents. One small binary, no GUI, no GPU.
Agents discover cuts in three token-cheap steps (inspect → overview → loupe), edit with a
pipe DSL, verify every splice with filmstrips, then export.

## Layout

Single crate, one module per concern. Split into a workspace (`vcut-core` + `vcut-cli`)
only when a second consumer of the core appears.

| file | phase | role |
|---|---|---|
| `src/main.rs` | 1 | CLI dispatch, hand-rolled flags (no clap) |
| `src/media.rs` | 1 | ffprobe/ffmpeg I/O: probe, keyframes, frame-accurate decode, PCM loudness |
| `src/analyze.rs` | 1 | `inspect`: scene cuts, silence/speech map |
| `src/render.rs` | 2 | tiny-skia canvas: `overview` contact sheet, `loupe` strip + waveform, labels |
| `src/dsl.rs` | 3 | lexer + recursive-descent parser → AST, error with line:col and hint |
| `src/timeline.rs` | 3–4 | AST → segment list (source, frame range, ops); executes per-frame compositing, `verify_cuts` |
| `src/fx.rs` | 4 | text/captions, overlays, zoom/Ken Burns, color, blur/pixelate, shapes |
| `src/mcp.rs` | 5 | stdio JSON-RPC 2.0 MCP server over the same functions |
| `SKILL.md` | 5 | `include_str!`-ed, printed by `vcut skill` |

## Dependencies

| crate | why |
|---|---|
| `serde_json` | ffprobe output, CLI JSON, MCP JSON-RPC |
| `tiny-skia` (phase 2) | CPU raster: tiles, shapes, pills, alpha compositing; writes PNG itself (no `image`) |
| `ab_glyph` (phase 2) | glyph rasterizing; embedded Liberation Sans Bold (OFL, 414 KB) + `font:` path option later |

Skipped on purpose: `clap`, `tokio`, `anyhow`, `image`, `symphonia`.

**Media backend = ffmpeg/ffprobe subprocesses**, not `ffmpeg-next`. Linking libav needs dev
headers, pkg-config and clang/bindgen per platform and makes builds non-reproducible; the CLI
is a stable, versioned contract, decodes every container/codec (so symphonia adds nothing), and
keeps the release binary ≈ 0.5 MB. Frames come in as `rawvideo rgb24` on a pipe, final
renders go out as RGBA on stdin to `libx264` with the audio mixed by ffmpeg filters.
Swappable later behind `media.rs` if in-process decoding is ever required.

## Time & frame contract

- Frame `n` ↔ `t = n · den / num` seconds, relative to the video stream's start_time.
- Frame-accurate decode: input `-ss (n − 0.5)/fps` (ffmpeg demuxes from the previous keyframe,
  decodes and discards to the target) + `-fps_mode passthrough` (no dup/drop). Tested mid-GOP
  with B-frames.
- VFR sources are flagged in `inspect` (`warning`); mapping then uses avg fps. Phase 3 can
  conform VFR inputs to CFR on import if that bites.
- Every user-facing time accepts `1.25s`, `300ms`, `75f`; ranges `a..b` are half-open.

## CLI

```
vcut inspect <video>                                   # phase 1 — JSON index
vcut overview <video> [--every 5s | --scenes] [--cols 6] [-o sheet.png]
vcut loupe <video> --at 14.2s [--span 1s] [--step 1] [-o loupe.png]
vcut run "<dsl>" | -f edit.vcut [--draft]
vcut verify "<dsl>" | -f edit.vcut [-o cuts.png]       # 3 frames before + 3 after every splice
vcut mcp                                               # stdio MCP server
vcut skill                                             # prints SKILL.md
```

### `inspect` output (phase 1, single-line JSON)

```json
{"file":"in.mp4","width":1280,"height":720,"fps":59.94,"fps_exact":"60000/1001","frames":7194,
 "duration":120.049,"codec":"h264","keyframes":[1.368,3.37],
 "scenes":[{"frame":1189,"t":19.836,"score":0.39}],
 "audio":{"codec":"aac","rate":48000,"channels":2,"silences":[[1.0,2.5]],"speech":[[0,1.0],[2.5,4.0]]}}
```

## DSL

```ebnf
program  = chain { NEWLINE* "|" chain-tail } ;      (* newlines are whitespace *)
chain    = call { "|" call } ;
call     = ident "(" [ arg { "," arg } ] ")" ;
arg      = [ ident ":" ] value ;
value    = string | time | range | ramp | ident | number | chain ;
time     = number ( "s" | "ms" | "f" ) ;
range    = (number | time) ".." (number | time) ;   (* bare numbers in frame: ranges = frames *)
ramp     = number "->" number ;                     (* animated value over the clip *)
comment  = "#" … end of line ;
```

Semantics: a chain starts with a **source** (`clip`, `image`, `color`), each `| op` wraps
everything built so far in that chain (render tree: Leaf / Concat / Apply), `concat(chain)` appends another chain (a `crossfade(d)` at the start of
its tail makes that join a transition), `export` is terminal. `from:`/`to:` are relative to the
start of the segment the op is applied to. All evaluation is deterministic: same script, same
frames.

| group | ops |
|---|---|
| sources | `clip(path, frame: a..b | t: a..b)`, `image(path, dur:)`, `color(hex, dur:)` |
| timing | `trim`, `speed(x | a->b)`, `fade_in`, `fade_out`, `concat`, `crossfade`, `remove_silence(db:, min:, pad:)` |
| text | `text(str, pos:, font_size:, style: plain|pill_dark|pill_light|box, shadow:, from:, to:)`, `captions(file.srt|json, mode: word|phrase)` |
| visual | `overlay(png, pos:, scale:, opacity:)`, `zoom(s, x:, y:)` (Ken Burns = zoom + pan ramps), `adjust(brightness:, contrast:, saturation:)`, `vignette`, `blur(x,y,w,h)`, `pixelate(x,y,w,h)`, `progress_bar`, `rect` |
| audio | `volume`, `mute`, `music(file, volume:)` |
| output | `export(path, preset: fast|final, draft: bool)` |

## MCP tools (phase 5)

All tools return text JSON; image-producing tools also return the PNG as MCP `image` content.

| tool | input |
|---|---|
| `inspect` | `{path, scene_threshold?, silence_db?, min_silence?}` |
| `overview` | `{path, every?: "5s", scenes?: bool, cols?: int}` |
| `loupe` | `{path, at: "14.2s"|"852f", span?: "1s", step?: int}` |
| `verify_cuts` | `{script}` |
| `run` | `{script, draft?: bool}` |
| `skill` | `{}` — returns SKILL.md |

## Phases

1. ✅ probe, keyframes, frame-accurate decode, `inspect` (scenes + silence)
2. ✅ render.rs: overview sheet (`--every` / `--frames` / `--scenes`), loupe strip with per-tile waveform
3. ✅ dsl.rs parser (line:col errors) + timeline.rs render tree (Leaf / Concat / Apply)
4. ✅ fx.rs effects, text, captions, crossfade, speed ramps, remove_silence, ffmpeg encode, `verify`
5. ✅ mcp.rs (stdio JSON-RPC, inline PNGs), `vcut skill` = SKILL.md

Known ceilings (marked `ponytail:` in code): full-decode inspect, fixed scene threshold,
one seek per overview tile, speed-ramp audio uses average tempo, one ffmpeg input per audio
segment, no SVG overlays (PNG/JPG/WebP via ffmpeg).
