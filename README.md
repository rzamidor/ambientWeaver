# ambientWeaver

**A non-destructive ambiance mixer.** Up to sixteen clips play at once and hand over to each
other without a seam — rain into a fireplace, a tavern into a forest — while per-lane nodes duck,
muffle, thin and fade them on cue. A forty-minute session can assemble itself.

Everything runs on your own machine: a Rust audio engine behind a Tauri window, no account, no cloud,
no upload. You can drive it from the window, from a local AI agent, or both at once.

Send the mix to your speakers, or hand it to another program as a **playback device** or a
**microphone** — Kenku FM, Discord, OBS — with no re-encoding on the way (built in on Linux; on Windows
you need a VB-Cable or similar).

![The ambientWeaver window: four lanes with clips, fade ramps and a node ladder](img/ambientWeaver0.9.0.png)

> Status: beta. Engine and window are feature complete and run on Linux; the Windows build compiles in
> CI, runs okay but the testing is limited. Bugs may occur.

**Jump to:** [What it does](#what-it-does) · [Install](#install) · [First run](#first-run) ·
[Agent](#drive-it-from-an-agent) · [Docs](#documentation)

## What it does

- **Lanes, not a playlist.** Up to 16 clips play at once. Drop files onto lanes (or use `📂 Load ▾`).
  Drag a lane by its `⠿` grip to reorder — audio and settings move together, and the clip keeps
  playing from the same sample.
- **Fades that sound like fades.** Every gain change is ramped along a curve you pick: decibel by
  default (−60 dB to unity, which is what a fade actually sounds like), linear, or equal-power — or
  drag the dot on the curve in both axes and draw your own. A fade begins where its lane begins and
  ends where it stops, so a clip brought in at 2:30 fades in *then*.
- **Filters with soft edges.** `muffle` and `thin` each carry their own fade-in and fade-out, drawn on
  the track as the shape they will follow — a wall closing and opening, not a hard switch.
- **Publish the mix.** On Linux the app can hand its output to another program as a playback device
  (`ambientWeaver-mix`) or as a microphone (`ambientWeaver-microphone`) — for Kenku FM, Discord or
  OBS, with no re-encoding in between.
- **Timed nodes per lane.** A lane holds a ladder of `duck`, `muffle`, `thin`, `volume`, `handover`,
  `wait`, `pause`, `start` and `switch to`, chained with `THEN` (when the node above ends) or `AND` (at
  the same moment). Hover any node to be told what it does to the sound.
- **Handovers.** One lane fades into another over N seconds and starts it from its top — an
  equal-power crossfade, never a hard cut.
- **Playlists.** Point a lane at a folder and it plays the files in it, one after another, with an
  `autoplay` switch and a `switch to` node for jumping out of order.
- **Presets.** The whole mix saves to versioned JSON and recalls exactly.
- **Outputs that stay put.** Follow the system default or pin a device; the choice is remembered,
  an unplugged device hands over to the default and takes the mix back when it returns, and a switch
  never interrupts what is playing.
- **Agent-drivable.** An MCP server runs *inside* the app, so a local AI agent drives the same engine
  the window shows — never a second mixer.

## Install

Take the build for your platform from the release assets — Linux gets an AppImage, a `.deb` and an
`.rpm`; Windows gets a portable zip (unzip, run, no installer) plus NSIS/MSI installers — or build it
yourself ([`docs/BUILDING.md`](docs/BUILDING.md)).

```sh
chmod +x ambientWeaver_0.10.0_amd64.AppImage && ./ambientWeaver_0.10.0_amd64.AppImage
sudo apt install ./ambientWeaver_0.10.0_amd64.deb     # Debian / Ubuntu
sudo dnf install ./ambientWeaver-0.10.0-1.x86_64.rpm  # Fedora
```

Needs an audio output (PipeWire, PulseAudio or ALSA). The window shows its version in the header —
please include it in a bug report.

## First run

1. Drop an audio file onto a lane (wav, flac, ogg/vorbis, mp3, m4a/aac).
2. Press ▶ on that lane, or **Start all**.
3. Press **TRACKS +** in the header to add a lane, then drop the next clip on it.
4. To shape it, open a lane's `+` node menu: `muffle for 20 s` darkens it, `handover` fades it into
   another lane, `wait` pushes everything below it later.
5. Every number in the window is a **box slider**: drag it sideways to change it, hold `shift` for a
   tenth of the movement, or double-click it to type an exact value.

Every node, its parameters and the rules the engine enforces: [`docs/USAGE.md`](docs/USAGE.md).

## Drive it from an agent

The app listens on a user-private Unix socket; `ambientweaver-mcp` bridges that to stdio for MCP
clients such as Claude Desktop. Start the app first — the engine, not the bridge, owns the mix.

```json
{
  "mcpServers": {
    "ambientweaver": { "command": "/absolute/path/to/ambientweaver-mcp" }
  }
}
```

Setup, the nineteen tools, the path policy and every environment variable: [`docs/MCP.md`](docs/MCP.md).

## Documentation

| Document | What is in it |
|---|---|
| [`docs/USAGE.md`](docs/USAGE.md) | The window, the lanes, the node ladder, presets, limits |
| [`docs/MCP.md`](docs/MCP.md) | Agent interface: socket, bridge, tools, path policy, env vars |
| [`docs/BUILDING.md`](docs/BUILDING.md) | Prerequisites, dev loop, tests, release builds, CI |
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | What is specced next — theming, rendering, scenes, the bus — and what is out of scope |
| [`AGENTS.md`](AGENTS.md) | Engine contracts and notes for contributors and coding agents |

## Licence

MIT — see [`LICENSE`](LICENSE).
