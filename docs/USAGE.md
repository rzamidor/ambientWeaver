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

### If it crackles

Crackle, clicks and dropouts are a **buffer** problem, not a loudness one — a hot level sounds squashed
or dull (the master stage bends peaks over 0.8), and a clip that does not fit is refused with a message
rather than degraded.

The app asks the device for a block of audio — **512 frames (~11 ms) on Linux, 1024 (~21 ms) on
Windows**, where the sound path goes through WASAPI's own 10 ms period and usually a virtual cable on
top. If it still crackles, try **2048**. The value is read at startup, so quit the app fully before
changing it.

**Linux**

```sh
AMBIENTWEAVER_BUFFER_FRAMES=1024 ./ambientWeaver_0.10.0_amd64.AppImage  # AppImage, from its folder
AMBIENTWEAVER_BUFFER_FRAMES=1024 ambientweaver                         # .deb / .rpm install
AMBIENTWEAVER_BUFFER_FRAMES=1024 ./start.sh                            # from source
```

For the applications-menu entry, copy it into your own folder and add the setting once — deleting the
copy undoes it:

```sh
mkdir -p ~/.local/share/applications
cp /usr/share/applications/ambientWeaver.desktop ~/.local/share/applications/
sed -i 's|^Exec=ambientweaver|Exec=env AMBIENTWEAVER_BUFFER_FRAMES=1024 ambientweaver|' \
  ~/.local/share/applications/ambientWeaver.desktop
```

**Windows** — in the folder holding the app:

```powershell
$env:AMBIENTWEAVER_BUFFER_FRAMES = 1024; .\ambientweaver.exe   # PowerShell
```

```bat
set AMBIENTWEAVER_BUFFER_FRAMES=1024 && ambientweaver.exe      :: cmd
```

To keep it, run `setx AMBIENTWEAVER_BUFFER_FRAMES 1024` once and sign out and back in, so the
Start-menu shortcut and a double-click both use it.

**Check it worked.** The line under the header in the window ends with the block size —
`(512 frames)` on Linux, `(1024 frames)` on Windows, or whatever you asked for; started from a terminal
it also prints `… audio engine ready after 22 ms (48000 Hz, 2 ch, 1024 frames)`. Seeing the old number
means the app was not fully closed first.

**If that is not enough**, put the device at **48 000 Hz** (on Windows both sides of the cable), turn
off *Audio enhancements* on it, and set Windows **Sound → Communications → Do nothing**. Anything from
64 to 8192 is accepted and clamped, so a typo cannot hurt.

**Why not always the bigger block?** A block is a delay between the app and the device, and it adds up
with everything else in the chain (the cable's own buffer, Discord's jitter buffer). For ambience that
cost is inaudible — but if you expose the mix as a **microphone** with your own voice mixed in, that
voice is being monitored, and there every millisecond is felt twice: once on the way in, once on the
way out. So the app asks for the smallest block its platform can live with, and the setting exists for
the machines where that is not enough.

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

- **Fade in / out** — drag the handles at either end of the waveform, or drag the two fade fields
  (see **Numbers** below). The fade times are properties of the clip: they are heard on every pass,
  loop or not. A fade may not exceed the clip, and `fade in + fade out` may not exceed its length —
  the two can never swap places, so a fade-in always ends before its fade-out begins. A clip shorter
  than the default 2 s + 3 s gets its fades scaled down to half its length when it loads, so short
  sounds play at full level instead of fading in and out at once.
- **Where the fades happen** — the fade-in is measured from **where the lane starts playing**, not
  from the top of its clip: a lane whose ladder opens with `start at 1:00` fades in at 1:00, and the
  ramp is **drawn there too** (its handles travel with it, so you drag the ramp where you hear it).
  The fade-out ends **where the lane stops** — at a `pause at` node when the ladder has one, otherwise
  at the end of the clip — and is drawn ending there as well.
- **Curve** — three symbols beside the fade fields, each drawn as the curve it applies: **decibel**
  (the default, −60 dB to unity), **linear**, and **equal-power** (the one that keeps two sounds at
  the same loudness while they cross). The box next to them shows the curve you are using with a dot
  on it: drag that dot and you bend the curve yourself, in **both** directions — up for a faster
  rise, down for a slower one, sideways to shift where the bend happens — the curve passes exactly
  through the dot, wherever you put it. Hand-drawn curves light **none** of the three symbols, even
  when the shape happens to look like one of them: what runs is yours, and a highlighted button would
  claim otherwise. The dot's number (`custom 73`) is stored with the lane and travels in presets.
- **Seek** — click or drag anywhere on the waveform, or type a position as `min:ss` (`1:30`,
  `1:02:03`, or plain seconds) in the field next to the lane name.
- **Time under the pointer** — rest the pointer on a waveform and a small `min:ss` box follows it, so
  a node or a fade can be placed where you mean.
- **Numbers** — every level, fade length and depth is a small box you can work in three ways: drag
  it sideways to change it, hold **shift** while dragging for a tenth of the movement, or
  **double-click** it to type an exact value. The bar behind the number is the slider. Dragging back
  to where you pressed returns the number you started from, so a wrong nudge costs nothing.
- **Load a file** — drop it on a lane, double-click an empty lane, or use `📂 Load ▾`.
- **Restart** — rewinds the lane and fades it back in from silence.

## Publishing the mix: as an output, or as a microphone

Two switches in the transport bar hand the mix to another program — Kenku FM, Discord, OBS, a DAW.
Both are **Linux only** (PipeWire or PulseAudio). On Windows and macOS they appear greyed out with a
note: the same job is done by a virtual cable driver such as VB-Cable.

- **Expose as output** — creates a playback device called `ambientWeaver-mix` and plays the mix into
  it instead of your speakers, so another program can record from it. Your speakers go quiet while
  this is on; the device you were using before is put back when you switch it off. Nothing is
  remembered between runs: a device that only exists while the app runs should not be the saved
  choice.
- **Expose as microphone** — publishes `ambientWeaver-microphone` as a capture device. It carries
  whatever plays in `ambientWeaver-mix`, so this alone gives you silence until the mix is playing
  into that device — which is what the first switch does. It exists on its own so that another
  program can play into the virtual device and be heard as a microphone.

Once the microphone is on, two things appear beside the switches:

- **a microphone picker** — `— none, mix only —` by default. Pick one of your real microphones and it
  is played into `ambientWeaver-microphone` together with the ambience, so whoever listens hears you
  and the mix in one device. Monitors are never offered (a sink's own loopback would howl) and
  neither is the app's own device. The list starts on your system's default input, and the choice
  lasts for the session, like the switches themselves.
- **the name to pick** in Kenku FM or Discord, e.g. `→ ambientWeaver-microphone`.

Hover either switch or the picker for the same explanation, or for the reason it is unavailable. The
voice has no fader of its own yet: its level is the microphone's own, so use your mixer (or
`pavucontrol`, under Recording) until it earns one.

One caveat that bites people: **do not monitor the combined device to the speakers.** A microphone
that carries the mix, played back through your speakers, will hear them and howl. Use headphones.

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
between rows a rung that says how the next node follows the one above. Hover any kind in the menu, or
any node on a row, and a line says what it does to the sound.

- **`THEN`** — when the node above *ends*.
- **`AND`** — at the same moment as the node above *starts*.

Only the **top row owns a time** (typed, or dragged onto the waveform). Every row below shows when it
will land, read-only, and the rung decides which of the two meanings applies. So
`start at 1:30 THEN muffle for 20 s THEN pause at 3:00` plays a lane only from 1:30, muffles it as it
comes in, and fades it out at 3:00.

Placing a node has three routes:

| To do this | Do that |
|---|---|
| Add a node | `+` → pick a kind; it joins the bottom of the ladder, anchored at the playhead |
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
| `muffle` | Closes a low-pass for N s — distant, through a wall | for, intensity, in, out |
| `thin` | Opens a high-pass for N s — the muffle's mirror; both together make a band | for, depth, in, out |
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

**A `wait` is a buffer on its own lane.** It stops the track for that long — it does **not** mute it.
The difference matters: a hold lane is not playing at all (its playhead is still), whereas silencing a
lane keeps it running silently (that is what the lane's `🔇 Silence` button does). A wait high in the
ladder is therefore the lane's *entry buffer*: how long it waits before it starts.

- **It never starts its own lane.** Pressing ▶ on the lane, or anything else beginning to play, leaves
  a lane with an entry buffer exactly where it is. Only a handover — or the lane's own ▶ — brings it in.
- **It only affects the lane it sits on.** A wait on track 2 delays track 2; track 1 keeps playing
  until its handover point as though the wait were not there.
- **It is a buffer, not an extra delay on a time point.** A `start at 2:30` with a `wait 5 s` starts at
  2:30, and in either order — `start` then `wait`, or `wait` then `start` — it is the same ladder.
  The later of the two gates wins: a handover at 2:25 starts it at 2:30, one at 2:00 also starts it at
  2:30 (never before its own time point), and one at 2:30 with the hold takes it to 2:35.
- **Several waits up there add up**, and a `start at`/`pause at` between them does not break the run.
- **Below an audible node it is spacing**, not an entry buffer: `muffle THEN wait 20 s` delays the
  nodes under it and has nothing to do with a handover.

The two sections — `muffle` and `thin` — have **their own edges**: `in` and `out` are how long the
filter takes to arrive and to leave. On the track the section is drawn as a shaded band with the
shape itself outlined over it — up across the fade-in, flat while it is closed, down across the
fade-out — so the two fields are visible at a glance. `0` keeps the built-in edge, which is what a
preset written before these fields existed carries, so nothing saved earlier changes.

Every duration, depth and level on a node row is a **box slider**: drag sideways, hold `shift` for a
tenth of the movement, double-click to type. Nothing in the ladder needs the old up/down steppers.

## Diagnostics

`diagnostics` beside the version in the header opens a small panel with everything a bug report
needs, and a `copy` button that puts it on the clipboard:

```
ambientWeaver 0.10.0 (linux/x86_64, glibc 2.39)
device      Ryzen HD Audio · 48000 Hz · 2 ch · 512 frames
errors      0 stream errors
mcp         listening on /run/user/1000/ambientweaver-mcp-1000.sock
env         AMBIENTWEAVER_MCP=(unset)
env         AMBIENTWEAVER_BUFFER_FRAMES=(unset)
path        config=/home/you/.config/dev.ambientweaver.app/settings.json
path        socket=/run/user/1000/ambientweaver-mcp-1000.sock
```

Only what is *set* is worth reading: `(unset)` means the app used its default. The same lines appear
in the terminal the app was started from, but a tester usually cannot see that window — which is what
this panel is for.

## Update check

When the window opens, ambientWeaver asks GitHub **once** whether a newer release exists. If one does,
a red **update available!** appears beside the version in the header; clicking it opens that release's
page in your browser. Nothing is downloaded and nothing is installed — the app only tells you.

- It sends one request to the public releases API and nothing else: no identifiers, no version, no
  usage data, and no request at all after the first for that launch.
- If the answer does not come — offline, a proxy, GitHub down, or the rate limit — the badge simply
  does not appear. There is no dialog and nothing is retried.
- Pre-releases are not announced to a stable build, and a build made from source that is already
  ahead of the last release stays quiet.
- It never delays startup: the window is usable while the answer is still on its way.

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

- A single clip that would decode to more than **2 GB** is refused before it is decoded, from the size
  its container declares. The message says so in the same terms: *"clip decodes to more than the 2048
  MB a session may hold (about 93 minutes of 48 kHz stereo); pick a shorter one."*
- The whole session is held to the same **2 GB** of decoded audio; a load that would cross it is
  refused with the numbers, and clearing a lane frees its share.
- A clip whose format declares nothing is refused as soon as decoding crosses the budget, so a
  malformed header cannot make the app eat all the memory first.

**Why 2 GB, and why that is not "2 GB of files".** A clip is decoded once, in full, into plain
samples that sit in memory for as long as the lane holds it — that is what lets a seek, a loop, a
handover or a lane drag happen instantly, and why the audio thread never waits for a disk. The cost is
per *second of audio*, never per byte of file:

| Clip | On disk | In memory |
|---|---|---|
| 1 minute, 48 kHz stereo | 1 MB (mp3) – 11 MB (wav) | **22 MB** |
| 10 minutes, 48 kHz stereo | 14 MB (mp3) – 115 MB (wav) | **220 MB** |
| 1 hour, 48 kHz stereo | 55 MB (mp3) – 690 MB (wav) | **1.3 GB** |
| ~93 minutes, 48 kHz stereo | — | **2 GB (the cap)** |

So the budget is about **ninety minutes of stereo audio across the whole session**, however it is
divided: one long bed, or eight ten-minute clips (1.8 GB), or sixteen clips of five minutes each. A
lane playing a **playlist** also keeps its next clip decoded ahead of time, so that one counts against
the budget as well.
2 GB is the size that fits a long session with room to spare on a normal machine — a laptop that also
runs a browser, Discord and the game — without ever risking the app being killed for taking all the
memory. Typical ambience beds are minutes long, so a full 16-lane mix normally needs a few hundred
megabytes at most.

If you do hit the cap, a smaller **file** will not help: trim the clip, shorten it in an audio editor,
or use fewer lanes. Compressing it harder (mp3 instead of wav) makes the file smaller and the memory
exactly the same.
