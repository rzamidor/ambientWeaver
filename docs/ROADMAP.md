# Roadmap

Not promises — a ranked shortlist, kept so the design thinking does not have to be redone.

## Theming: custom themes, desktop colours, per scene (~3.5 days for all three)

The colour surface is already a complete set of variables, which makes this the cheapest big feature on
the list: 53 tokens in `src/theme.css`, of which `readPalette()` in `Waveform.svelte` reads 27 from
`getComputedStyle(document.documentElement)`, and both canvas paint keys watch `themeVersion`. Nothing
in the app hard-codes a colour.

1. **A user `.css` theme** — the file is `:root { --bg: …; --accent: …; }`; anything it omits falls back.
   Themes live in `<config dir>/dev.ambientweaver.app/themes/<name>.css` (the directory the output
   device work already writes `settings.json` to), a command reads the text, the window injects it as
   `<style id="aw-theme">` after `theme.css`, and the choice is stored in `settings.json` beside the
   pinned device. Ship two or three example themes and a Themes section in `USAGE.md`.
2. **Desktop colours** — read three or four colours from GTK (`StyleContext`: window background,
   foreground, accent; GTK3 is already linked through Tauri) and *derive* the app's surfaces from them,
   offered as a mode beside the shipped palettes. A faithful mirror of the GTK theme is deliberately
   out of scope.
3. **Per scene** — a preset gains `theme: Option<String>` (`serde(default)`, so older presets load) and
   recall applies it. Free once (1) exists.

### Pieces

| # | Piece | Touches | Effort |
|---|---|---|---|
| 1 | Theme files | a `themes` command + `settings.json` field, `<style>` injection in `+layout.svelte`, `--font-ui` token (the font is hard-coded on `body` today), example themes, docs | 1–1.5 d |
| 2 | Curated palettes | 4–6 hand-picked light/dark palettes as theme files, plus a picker beside the automatic light/dark | 0.5 d |
| 3 | Desktop colours | GTK colour read + derivation of the surface tokens, as one more mode | ~1 d |
| 4 | Theme per preset | `Preset::theme`, applied on recall | ~2 h |

### What will bite

- **Bump `themeVersion`** whenever a theme is applied. It is what the canvas paint keys and the cached
  layer are keyed on; forget it and the waveform keeps the previous palette until something else
  repaints.
- **Node hues are semantic, not decorative.** The engine's rule is that no two node kinds share a hue;
  a theme that collapses them destroys the ladder's language. Cheap guard: after injecting, compare the
  nine computed `--node-*` values and show a notice if two are equal.
- **Text and node colours must not be animated** per scene — legibility goes first. Fade surfaces and
  accent only, over a second or two.
- **`csp` is `null`** in `tauri.conf.json`. Harmless while themes are local files the user wrote; if
  themes become something people trade, a stylesheet can `url(https://…)` and beacon, so tighten the CSP
  at the same time — or say plainly that a theme file is trusted input, like a preset.

## Render a mix to a file (~2–3 days)

`Mixer::render` already fills blocks with no device involved — the CLI has no `render` subcommand and
the window no button. A `render` command (CLI), a **Render…** control (window) and one MCP tool turn a
forty-minute bed into a WAV someone can actually use in a game, a session or a podcast. It is also the
first thing that gives CI a *golden trace*: render a preset twice, compare the samples, and any DSP
change that alters the sound fails a test — nothing else on this list has that leverage. Needs a WAV
writer (~40 lines; the test support already writes one) and a progress report, because a long render is
minutes of CPU.

## Close the agent loop: presets for agents (~1–2 days)

An agent can build a whole mix with the sixteen tools and has **no way to keep it** — `save_preset` and
`load_preset` exist as window commands but are not on `MixerApi`. Two tools, plus a policy for where
presets may be written (`<config dir>/…/presets/` is the safe answer, rather than widening
`AMBIENTWEAVER_MCP_ROOTS`), make "set up a forest at dusk and save it as dusk" work. Pair it with two or
three example presets in the repo that `USAGE.md` walks through, so a new user has a target instead of a
blank grid.

## Scenes and morphing (~3–4 days)

A scene is a preset plus a theme, and *moving* between two of them is the thing long-form ambience
actually needs (dusk → night). Continuous fields interpolate (gains, fades, marker positions, send
levels); discrete ones cannot, so a node that exists in only one side snaps at the start or the end
rather than being invented halfway. Build it on the same ramped setters the transport already uses, and
let the theme follow with the surface fade described above.

## The first real bus (~5–7 days)

A reverb send is on the node list, but it is really an architecture step: the first time audio goes
somewhere other than lane → master. A lane gains a send level (an atomic, like every other parameter),
the bus gets one preallocated buffer, and the master strip becomes lane sum + bus. Once that exists, pan
and width per lane, and a proper master section, stop being separate features. Build it when the second
thing needs it, not for the first.

## Small wins, a day or less

| Win | Why it pays | Effort |
|---|---|---|
| **Fix the empty-lane hint** | It says *"drop an audio file here or double-click"* and no double-click handler exists anywhere. Add the handler (double-click → the same picker the button opens) rather than the weaker fix of changing the text | 5 min |
| **Keyboard shortcuts** | The window has exactly one global key handler today (Escape while dragging a lane). Space play/pause, ←/→ seek, ↑/↓ gain, `F` fade turns a mouse-only mixer into one you can play | 0.5–1 d |
| **Diagnostics panel** | Version, glibc floor, device, stream errors, the listener sentence and the resolved `AMBIENTWEAVER_*` values in one place with a copy button. All of it is already printed to stderr, which testers cannot read | 0.5 d |
| **CI on pull requests** | A clippy error sat unnoticed in a 2.6k-line PR. The gate already exists in `release.yml`; a `pr.yml` running the same list costs nothing per change | 1 h |
| **A screenshot or GIF in the README** | The single largest factor in whether a GitHub visitor installs. Needs the owner, not the code | 0.5 d, yours |
| **A `silence` node** | `wait` stops a track on schedule; muting one has only the lane button. A section-shaped mute (`silence for 30 s`) is the third member of the transport family and rides the same path `muffle` already uses | 0.5 d |

## Nodes not built yet

A reverb send needs the bus described above. The rest are ranked roughly by how well they fit the
current design (per-lane, section-based, atomics only, nothing allocated in the audio callback):

1. **Stereo width / mono-collapse** — mid/side scale, no filter state. "Crowd behind the players"
   versus "in the room".
2. **Tilt EQ** — one knob from distant/dark to close/bright; the two-way version of muffle and thin.
3. **Slow tremolo / swell** — a periodic gain section, so a static bed breathes.
4. **Delay / echo section** — a per-lane delay line, preallocated with the clip; pairs with muffle
   for tunnels.
5. **Per-lane saturation** — `tanh` drive, level-matched, for fire and crowds.
6. **Reverb send** — the biggest musical win and the biggest change: it needs the first real bus
   (lane → reverb → master), send atomics and buffer budgeting.
7. **Pitch drift (tape wow)** — modulate the playback step. Nearly free, but the linear resampler
   (marked `shortcut:` in the engine) should be replaced first.

## Deliberately out of scope

- **A per-lane gate.** Chatter risk, wants hysteresis, and belongs at a bus.
- **Per-lane look-ahead limiting.** The master stage already soft-knees at 0.8 and bends peaks
  instead of clipping them.

## Platform work

- Windows and macOS builds verified on real hardware (the CI workflow exists; only Linux has been
  exercised).
- Bundles built in a container of the oldest supported distro, so the AppImage stops requiring a
  2024-era webkit (see [`BUILDING.md`](BUILDING.md#glibc-and-the-oldest-base-that-can-build-this)).
