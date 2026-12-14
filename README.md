# ✂️ vcut

**Frame-accurate video editing for AI agents.** One small Rust binary (~1.6 MB) that lets an agent
*look* at a video cheaply, cut it on exact frames, add text / captions / music / effects, and
*prove* every cut is right — from the CLI or as an MCP server.

Agents can't watch video. `vcut` turns a video into things they can read: a JSON index, one
contact-sheet image, and a "loupe" of every frame around a cut with its waveform.

```
inspect  →  overview  →  loupe  →  script  →  verify  →  run --draft  →  run
 (JSON)     (1 image)   (frames    (pipe       (frames
                         + audio)   DSL)        at each cut)
```

## 🎬 Example

```
clip("talk.mp4", frame: 120..450)
  | remove_silence(db: -40, min: 0.4s, pad: 0.1s)
  | text("Key *insight*", pos: bottom_center, style: pill_dark, from: 0.5s, to: 3s, anim: pop)
  | zoom(1.0 -> 1.15, ease: ease_in_out)
  | concat(clip("talk.mp4", frame: 890..1200) | crossfade(0.4s))
  | captions("talk.srt", mode: word)
  | music("bed.mp3", volume: 0.2)
  | fade_out(0.5s)
  | export("out.mp4", preset: final, size: "1080x1920", fit: cover)
```

```sh
vcut inspect in.mp4                      # fps, frames, keyframes, scene cuts, silences (JSON)
vcut overview in.mp4 --every 5s          # contact sheet, every tile labelled #frame m:ss.mmm
vcut loupe in.mp4 --at 14.2s --span 10f  # every frame around a moment + waveform
vcut run --dry-run -f edit.vcut          # length + list of splices
vcut verify -f edit.vcut -o cuts.png     # 3 frames before | 3 after, for every cut
vcut run --draft -f edit.vcut            # fast 480p preview
vcut run -f edit.vcut                    # final render (H.264 + AAC, faststart)
```

Errors point at the spot and list what's allowed:
`line 1:29 text(): unknown argument 'colour' (takes: text, pos, font_size, color, accent, …)`.

## 🎄 Real example: vcut vs. a hand-written ffmpeg pipeline

A 9:16 Christmas reel (5 phone shots cut to the beat, hook text, CTA on the last shot) was first made
with a custom Python + ffmpeg + HTML-overlay script, then remade with one
[vcut script](examples/christmas-reel.vcut). Left of each pair: old pipeline, right: vcut.

![old pipeline vs vcut, 4 moments](docs/compare.jpg)

| | old Python + ffmpeg pipeline | vcut |
|---|---|---|
| Edit | 72 lines of Python on top of ~220 lines of helpers (ffmpeg, headless-browser text) | [10-line script](examples/christmas-reel.vcut) |
| Cuts | 5 shots, beat-snapped | identical, frame-exact, checked with `vcut verify` |
| Text | Inter Tight Black, emoji | Liberation Sans Bold, no emoji |
| Render (8.3 s, 1080×1920, old laptop CPU) | 100 s | 167 s `final` · 86 s `fast` |

Videos (no sound, the song is copyrighted): [old pipeline](https://github.com/jakubvavradev/vcut/releases/download/v0.1.0/demo-old-pipeline.mp4) · [vcut](https://github.com/jakubvavradev/vcut/releases/download/v0.1.0/demo-vcut.mp4)

The comparison also found and fixed two gaps: phone videos with a rotation flag, and `\n` / `*accent*` in text.

## ✨ What it does

- **Cutting:** frame-exact ranges (`frame: a..b` or `t: 1.2s..4s`), concat, crossfades, `speed(2)` and
  speed ramps `speed(1 -> 3)` with pitch-kept audio, `remove_silence`.
- **Text:** `text` (plain / pill / box, fade / pop / slide, `\n` and `*accent*` words),
  `captions` from SRT / VTT / JSON word timings, phrase or word-highlight mode.
- **Picture:** `overlay` images, `zoom` (Ken Burns), `adjust` (brightness / contrast / saturation),
  `vignette`, `blur` / `pixelate` regions, `rect`, `progress_bar`, fades.
- **Audio:** `volume`, `mute`, `music` (offset into the song, loops, fades out).
- **Formats:** anything ffmpeg reads (phone videos with rotation included), output any size,
  `fit: contain | cover` for 9:16 / 1:1 / 16:9.

Full reference: [`SKILL.md`](SKILL.md) (also printed by `vcut skill`). Design: [`ARCHITECTURE.md`](ARCHITECTURE.md).

## 🤖 Use it from Claude Code (or any MCP client)

```sh
claude mcp add -s user vcut -- vcut mcp          # tools: inspect, overview, loupe, verify_cuts, run, skill
mkdir -p ~/.claude/skills/vcut && vcut skill > ~/.claude/skills/vcut/SKILL.md
```

Images (overview, loupe, verify) come back inline, so the agent sees the frames directly.

## 📦 Install

Needs `ffmpeg` and `ffprobe` on PATH (decoding/encoding runs through them; everything else —
analysis, drawing, text, compositing — is in the binary).

- **Linux x86_64:** download `vcut` from [Releases](https://github.com/jakubvavradev/vcut/releases), `chmod +x`, put it on PATH.
- **From source:** `cargo install --git https://github.com/jakubvavradev/vcut`

## ⚖️ Honest limits

- Rendering is CPU (tiny-skia): fine for shorts, slow for long 4K timelines.
- `inspect` decodes the whole video for scene detection.
- Speed-ramp audio is stretched at the ramp's average tempo.
- No emoji in text (embedded font has none). No SVG overlays.

## License

MIT. Embedded font: Liberation Sans Bold, SIL OFL 1.1 ([`assets/LiberationSans-LICENSE.txt`](assets/LiberationSans-LICENSE.txt)).

---

Made by a student with Claude Code. 👉 **@jakubvavradev** on YouTube · Instagram · X · TikTok · Threads · GitHub
