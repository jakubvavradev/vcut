---
name: vcut
description: Frame-accurate headless video editing from the CLI or MCP. Use when asked to cut, trim, join, caption, title, speed up, de-silence, zoom or otherwise edit a video file, or to find exact moments in a video without watching it.
---

# vcut — video editing for agents

Never guess timestamps. Look first, then cut on exact frames, then verify every splice.

## Workflow (token-cheap)
1. `vcut inspect in.mp4` → JSON: `fps_exact`, `frames`, `keyframes`, `scenes` [{frame,t,score}],
   `audio.silences` / `audio.speech` [[start,end] s]. Silences are natural cut points.
2. `vcut overview in.mp4 [-o sheet.png]` → one image of the whole video, every tile labelled
   `#frame m:ss.mmm`. `--frames 0,812,1530` = tiles at scene cuts from inspect; `--every 5s`.
3. `vcut loupe in.mp4 --at 14.2s --span 10f --step 1` → every frame around a moment, center framed
   red, with the audio waveform of each frame below it (green = sound, grey = silence).
   Pick the exact frame where a gesture ends / a word ends. Read the frame number off the label.
4. Write the script (below). `vcut run --dry-run "<script>"` → length + list of splices.
5. `vcut verify "<script>" -o cuts.png` → per splice: 3 frames before | red bar | 3 after. Fix bad cuts.
6. `vcut run --draft "<script>"` (480p, fast) to check timing, then `vcut run "<script>"`.
Long scripts: `-f edit.vcut`. MCP: `vcut mcp` exposes inspect, overview, loupe, verify_cuts, run, skill.

## Time & frames
- `1.5s`, `300ms`, `45f` (frames). Bare numbers are seconds, except in `frame:` ranges (frames).
- Frame n is at t = n / fps (fps from `fps_exact`). Ranges `a..b` are half-open: b is not included.
- `from:` / `to:` on an effect are relative to the start of what the effect wraps (see Semantics).

## Script
```
clip("talk.mp4", frame: 120..450)              # source: clip / image / color
  | remove_silence(db: -40, min: 0.4s, pad: 0.1s)
  | speed(1.15)
  | fade_in(0.3s)
  | text("Key Insight", pos: bottom_center, style: pill_dark, from: 0.5s, to: 3s, anim: pop)
  | overlay("logo.png", pos: top_right, scale: 0.15, opacity: 0.8)
  | zoom(1.0 -> 1.15, ease: ease_in_out)
  | concat(clip("talk.mp4", frame: 890..1200) | crossfade(0.4s))
  | captions("talk.srt", mode: word, style: pill_dark)
  | music("bed.mp3", volume: 0.2)
  | fade_out(0.5s)
  | export("out.mp4", preset: final, size: "1080x1920", fit: cover)
```
Semantics: a chain starts with a source; every `| op` applies to everything built so far in that
chain; `concat(chain, ...)` appends chains (put `| crossfade(d)` inside the appended chain, or
`concat(..., crossfade: 0.4s)`). Ops inside an appended chain affect only that part; ops after the
concat affect the whole timeline. The main chain must end with `export`. `#` starts a comment.
Numbers marked "anim" accept a ramp `a -> b`, animated over the op's from..to with `ease:`.

## Reference
Sources
- `clip(file, frame: a..b | t: a..b)` — whole file if no range. Output size/fps = first clip.
- `image(file, dur: 3s)` (png/jpg/webp…), `color("#RRGGBB", dur: 3s)`

Timing (put right after the source, before effects)
- `speed(x)` or `speed(a -> b)` ramp; audio is time-stretched (pitch kept).
- `remove_silence(db: -40, min: 0.4s, pad: 0.1s)` — directly after clip(); keeps speech parts.
- `concat(chain, ..., crossfade: d)`, `crossfade(d)` (inside the appended chain).

Effects — all also take `from:`, `to:`, `ease: linear|ease_in|ease_out|ease_in_out`
- `fade_in(d)`, `fade_out(d)` — video from/to black and audio.
- `text(text, pos:, font_size: px, color:, accent:, style: plain|pill_dark|pill_light|box, anim: fade|pop|slide|none, x:, y:)`
  `\n` breaks the line, `*words*` are drawn in `accent` (default "#FFD400"). No emoji (font has none).
- `captions(file.srt|.vtt|.json, mode: word|phrase, max_words: 4, style:, pos:, font_size:, color:, highlight: "#FFD400")`
  JSON: [{"word","start","end"}] (word timings) or [{"text","start","end"}]. Times relative to `from`.
- `overlay(file.png, pos:, scale: 0.2 (of width), opacity: anim, x:, y:)`
- `zoom(s: anim ≥1, x: anim 0..1, y: anim 0..1)` — Ken Burns: zoom + pan focus, never shows borders.
- `adjust(brightness: anim -1..1, contrast: anim, saturation: anim)`, `vignette(strength: 0.5)`
- `blur(x:, y:, w:, h:, radius: px)`, `pixelate(x:, y:, w:, h:, size: px)` — region in 0..1 units, anim.
- `rect(x:, y:, w:, h:, color: "#00000099", radius: px)`, `progress_bar(color:, height: 0.008, pos: bottom|top)`
- `volume(level)`, `mute()`, `music(file, volume: 0.25, start: 0s, fade: 1s)` (start = offset into the song;
  loops, fades out over `fade` at the end). Music only: `| mute() | music(song.mp3, volume: 1)`.

Positions: top_left, top_center, top_right, center_left, center, center_right, bottom_left,
bottom_center, bottom_right — or `x:`/`y:` = normalized center (anim). Colors: "#RRGGBB",
"#RRGGBBAA", white, black, yellow, red, green, blue. Pixel sizes refer to the full-size output.

Export: `export(file, preset: draft|fast|final, size: "WxH", fps: 30, fit: contain|cover)`.

## Tips
- Cut at the end of a word: loupe the silence boundary from inspect, choose the first grey frame.
- Avoid cutting mid-blink/gesture: loupe ±10f and pick a still frame.
- Errors name the line:col and the allowed values — fix and rerun.
