# Using ambientWeaver

The window is one mixer: a header with master controls and the output device, then one row per lane.
This page describes what each part does; the engine's internal rules live in
[`AGENTS.md`](../AGENTS.md).

- [Output device](#output-device)
- [Lanes](#lanes)
- [Transport](#transport)
- [Waveform, fades and seeking](#waveform-fades-and-seeking)
- [Playlists: a lane that plays a folder](#playlists-a-lane-that-plays-a-folder)
- [The node ladder](#the-node-ladder)
- [Node reference](#node-reference)
- [Presets](#presets)
- [Look and feel](#look-and-feel)
- [Loaded audio](#loaded-audio)

## Output device

The `out` picker in the header chooses where the mix plays. Its first entry is **System default**,
which names the device the default currently points to (`System default → Easy Effects Sink`) and
follows it when you change the default in your desktop's sound settings. Below it is every device a
mix can go to — on PipeWire, the real sinks only, never other apps' streams.

| To do this | Do that |
|---|---|
| Play on one device | Pick it. The choice is remembered across restarts |
| Go back to following the default | Pick **System default**, or press `↺` next to the picker. This also forgets the saved choice |
| Use a device that is unplugged | Pick it while it is connected; while it is away the mix plays on the default and the picker shows it as `(not connected)`. It moves back by itself when the device returns |

Switching never reloads anything: every lane keeps playing from the same sample, with a 10 ms fade
across the switch. If the device fails, **Retry audio** reopens it the same way.

The choice is kept in `settings.json` in the app's config folder (`~/.config/dev.ambientweaver.app/`
on Linux, `%APPDATA%\dev.ambientweaver.app\` on Windows), not in presets, so a preset still plays on
someone else's machine. `AMBIENTWEAVER_CONFIG_DIR` moves that folder.

If you once moved ambientWeaver to another device in `pavucontrol` (or another mixer), WirePlumber
remembers that route for the app and keeps applying it to **System default** too. Move it back to
the default sink there once and this picker is in charge again.

## Lanes

Up to 16 lanes. Only as many rows as you need are shown — the **TRACKS** `−` / `+` in the header
sets the count (1–16) — so an idle session stays uncluttered. The count grows on its own when a preset
or an agent fills a lane further down, and it refuses to shrink past a lane that still holds audio
(the header says which track to clear).

Don't confuse it with the `+` under a lane: that one adds a **node** to that lane's ladder.

| To do this | Do that |
|---|---|
| Load a clip | Drop a file onto a lane, or press `📂 Load ▾` → `Choose file…` |
| Load several | Drop several files — they fill successive lanes |
| Move a lane | Drag it by the `⠿` grip at its left edge onto another lane |
| Empty a lane | `✕ Clear` on the lane — it also forgets the lane's playlist and its node ladder |
| Rename | The label is the file stem; presets keep it |

Dropping a lane on another **trades places**: audio, gain, curve, fades and the whole node ladder
move together, and the clip keeps playing from the same sample. Tidying the mix after a crossfade
never interrupts what is playing.

Supported formats: wav, flac, ogg/vorbis, mp3, m4a/aac — whatever symphonia decodes.

## Transport

Every lane has its own ▶ / ⏸. **Loading a file never plays it**, so dropping a clip into a live mix
is silent until you say otherwise. **Start all** and **Pause all** move the whole session together.

A lane that is not playing neither sounds nor advances. That rule is what keeps a paused lane paused
when the session moves on around it.

## Waveform, fades and seeking

Each loaded lane draws its clip, with the fade ramps it will actually follow shaded over the audio
and a playhead.

- **Fade in / out** — drag the dots at either end of the waveform, or type exact durations in the two
  fields beside them. The fade times are properties of the clip: they are heard on every pass, loop
  or not. A fade may not exceed the clip, and `fade in + fade out` may not exceed its length. A clip
  shorter than the default 2 s + 3 s gets its fades scaled down to half its length when it loads, so
  short sounds play at full level instead of fading in and out at once.
- **Seek** — click or drag anywhere on the waveform, or type a position as `min:ss` (`1:30`,
  `1:02:03`, or plain seconds) in the field next to the lane name.
- **Time under the pointer** — rest the pointer on a waveform and a small `min:ss` box follows it, so
  a node or a fade can be placed where you mean.
- **Restart** — rewinds the lane and fades it back in from silence.

## Playlists: a lane that plays a folder

A lane can play through a **folder** instead of a single file: press `📂 Load ▾` on the lane and pick
`Play a folder…`. It then plays the audio files inside it in name order, one after another.

- **The first clip waits for ▶.** Pointing a lane at a folder loads entry 1 and stops there, exactly
  as a dropped file does. Once the lane is running, each following clip starts on its own.
- **`autoplay`**, the checkbox in the panel header, is on by default. Unchecked, the playlist still
  moves on when a clip ends — the next track is loaded — but it waits for ▶ instead of starting. The
  lane is silent between tracks until you press it, and the list shows which card is queued.
- **The list** under the lane lists every entry, with the one playing highlighted. Click any entry to
  jump to it and play it now.
- **The end is the end.** The last entry stops rather than looping back.
- **`Loop` repeats the current clip, not the folder.** A looping lane never reaches the end of its
  clip, so the playlist does not advance while it is on — that is the whole meaning of loop.
- **The ladder belongs to one clip.** When the playlist moves to another clip, the lane's nodes are
  erased: their positions describe the clip that just ended. Re-add them per clip, or use `switch to`
  (below) to shape where a jump lands.
- **Paths are ordinary absolute paths**, so a folder on another drive or a UNC share
  (`\\server\share\rain`) works the same as a local one. On Windows the window shows the path without
  the `\\?\` prefix Windows uses internally, and numbered names sort the way Explorer shows them:
  `track 2` before `track 10`.
- **A clip that ends is a swap, not a crossfade.** The old track holds at its end and the new one
  ramps in from silence, so a boundary cannot click — but it may leave a short gap while the next
  clip is decoded. ambientWeaver decodes the next entry ahead of time, so in practice the gap is
  inaudible. To move the mix to another *lane* instead, use `handover`.

## The node ladder

`+` under a lane opens the node menu, and the lane's ladder appears beneath it: one row per node, and
between rows a rung that says how the next node follows the one above.

- **`THEN`** — when the node above *ends*.
- **`AND`** — at the same moment as the node above *starts*.

Only the **top row owns a time** (typed, or dragged onto the waveform). Every row below shows when it
will land, read-only, and the rung decides which of the two meanings applies. So
`start at 1:30 THEN muffle for 20 s THEN pause at 3:00` plays a lane only from 1:30, muffles it as it
comes in, and fades it out at 3:00.

Placing a node has three routes:

| To do this | Do that |
|---|---|
| Add a node | `+` → pick a kind; it joins the bottom of the ladder |
| Place it in time | Drag a row by its `⠿` grip and drop it on the lane's waveform |
| Re-time the ladder | Drag a row by its `⠿` grip onto another rung |
| Move a node already placed | Drag its coloured line on the waveform |
| Re-time the top node | Type in its `min:ss` field |

Every node is visible on the track: sections (muffle, thin, volume, the pause/start fades) as shaded
bands, and each kind's start as its own coloured line with a diamond handle. A `wait` is drawn as the
gap it opens.

`switch to` fires **once per clip**, like every other node, and it is a moment: the clip that starts
there is a new clip, so the whole ladder is erased at that point.

The engine refuses the combinations it cannot obey, and says why:

- two **transport moves** joined with `AND` — `pause AND handover`, `start AND handover`;
- a `pause` or `start` on a lane that also hands over (the handover already stops and starts it);
- a `pause` with no `start` before it, because the lane may already be idle there;
- a second node of a kind that may appear once (everything except `wait`).

`AND` between a shaping node and a transport move is allowed and useful: `muffle` **AND** `handover`
starts the muted section and the crossfade at the same moment.

## Node reference

| Node | What it does | Fields |
|---|---|---|
| `duck` | Goes quiet for N s and comes back, over its own ramp. Length 0 means "quiet until the clip runs out" | for, ramp |
| `muffle` | Closes a low-pass for N s — distant, through a wall | for, intensity |
| `thin` | Opens a high-pass for N s — the muffle's mirror; both together make a band | for, depth |
| `volume` | Moves this lane's gain to a level, over a fade | to dB, over |
| `handover` | Fades this lane into another over N s; the target defaults to the next loaded lane | over, to |
| `wait` | Nothing at all — a gap that pushes everything below it later | for |
| `pause at` | Fades this lane out over N s, then freezes its playhead | over |
| `start at` | Resumes this lane from where it froze, fading back in over N s | over |
| `switch to` | Jumps this lane to a chosen entry of its playlist instead of the next one; the list carries on from there. Only offered on a lane that plays a folder | entry |

Two notes that matter:

**A pause is a fade, not a snap.** The playhead keeps moving while the lane fades and only then holds
— otherwise the fade would play one frozen sample over and over.

**Pause and start ride the session clock; everything else rides clip time.** A frozen lane's own
playhead stops, so clip time cannot carry a `start` node; pause and start are timed from the moment
playback started. The trade-off: a pause/start line is drawn at its own time on the clip axis, which
matches the audible position only while the lane plays from the start.

**A `wait` at the top of the ladder is an entry hold.** A lane that opens with `wait 15 s` does not
take over the instant a handover reaches it: it holds 15 seconds, then starts from its own top. A
handover at 1:30 brings the next clip in at 1:45.

## Presets

The whole mix — master gain, every lane's parameters and node ladder, file paths and labels — saves
to one versioned JSON file and recalls from it. Recall replaces the mix, including lanes the file does
not mention. A preset written by an older version still loads: a version mismatch warns and applies
anyway.

## Look and feel

The window follows the desktop's light/dark preference (`prefers-color-scheme`, which WebKitGTK takes
from the GTK theme), so a dark session gets the dark palette and a light one the light palette. Every
colour — the waveform canvas included — comes from the variables in `src/theme.css`; native controls
(`select`, number boxes, ranges) are styled there too, so no field flashes the platform's white
widget.

## Loaded audio

Audio is decoded fully into memory, which is what keeps the real-time callback free of file I/O.

- A single clip that would decode to more than **2 GB** (about an hour of 48 kHz stereo) is refused
  before it is decoded, from the size its container declares.
- The whole session is held to the same **2 GB** of decoded audio; a load that would cross it is
  refused with the numbers, and clearing a lane frees its share.
- A clip whose format declares nothing is refused as soon as decoding crosses the budget, so a
  malformed header cannot make the app eat all the memory first.
