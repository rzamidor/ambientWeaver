# Driving ambientWeaver from an agent (MCP)

The MCP server lives **inside the app**, next to the audio engine. An agent and the window therefore
drive one mixer: whatever the agent sets, the window shows, and vice versa. There is no second engine
process to keep in sync.

```
MCP client (Claude Desktop, …)  ──stdio──▶  ambientweaver-mcp  ──socket/TCP──▶  app ──▶  engine
```

- [`ambientweaver-mcp`](../crates/ambientweaver-mcp) is a **stdio ⇄ socket bridge** and nothing else.
- The **app** serves the protocol and implements every call against its engine.

> ### Not HTTP
> The port the app listens on speaks **newline-delimited JSON-RPC**, never HTTP, SSE or
> Streamable-HTTP. An MCP client configured with a **URL** (`http://127.0.0.1:7654`) cannot work and
> will report something like `{"code":-32700,"message":"parse error: expected value at line 1
> column 1"}` — that is the app answering an HTTP request line it cannot parse. Point the client at
> the **`ambientweaver-mcp` executable** (stdio transport) instead, never at an address.

## The lazy way: five minutes, copy and paste

You need three things: the app running, the bridge executable, and one JSON snippet in your client.

**1. Start the app.** Keep it open while the agent is connected — the listener only exists while it
runs. The header shows one line beside the output device: `listening on …` means the agent side is
alive; anything else says why not (and is worth reading before you debug the client).

**2. Find the bridge.**

| You installed… | The bridge is… |
|---|---|
| the Windows portable zip | `ambientweaver-mcp.exe`, beside `ambientWeaver.exe` |
| a Linux release (tarball / `dist/<version>/`) | `ambientweaver-mcp`, beside the AppImage |
| from source | `target/release/ambientweaver-mcp` (`cargo build --release -p ambientweaver-mcp`) |

Unzip or copy it somewhere permanent first — a client that cannot find the file will show you no
tools and no error worth the name.

**3. Paste this into your client's MCP config**, with the real path and **double backslashes** on
Windows:

```json
{
  "mcpServers": {
    "ambientweaver": {
      "command": "C:\\Users\\you\\ambientWeaver\\ambientweaver-mcp.exe"
    }
  }
}
```

```json
{
  "mcpServers": {
    "ambientweaver": {
      "command": "/home/you/ambientWeaver/ambientweaver-mcp"
    }
  }
}
```

Claude Desktop keeps that file at `%APPDATA%\Claude\claude_desktop_config.json` on Windows and
`~/.config/Claude/claude_desktop_config.json` on Linux (macOS:
`~/Library/Application Support/Claude/`); other clients call it `mcp.json`, `cline_mcp_settings.json`
or have a "MCP servers" panel — the JSON shape is the same everywhere. If your client offers only a
**URL** field, it cannot use ambientWeaver at all: it needs to launch a command.

**4. Restart the client** (most read the config only at startup) and ask it something:
*"list the ambientWeaver tracks"*.

**5. It works if** the agent can see tools named `list_tracks`, `load_file`, `set_track_gain`… and
`list_tracks` answers with sixteen lanes. If it shows no tools, see below.

Nothing else to install: no port to forward, no server to start by hand, no credentials.

## If it does not work

| What you see | What it means |
|---|---|
| `-32700 parse error`, `expected value at line 1 column 1` | The client spoke **HTTP** to the JSON-RPC port. Use the executable, not a URL (see *Not HTTP* above). The app log now says so too |
| `cannot reach ambientWeaver at …` from the bridge | The app is not running, or it is not listening — read the listener line in the header |
| Client shows **no tools at all** | Wrong path to the bridge, unzipped into a temp folder, or the client was not restarted |
| Windows: "Windows protected your PC" | The build is unsigned: *More info → Run anyway* |
| Agent says the file is outside the allowed roots | It may only load under your home directory; see *Path policy* below |
| Agent connects but the mix does not change | `set_output`/`load_file` act on lane **indices** from `list_tracks`; a paused lane stays paused by design |

## Connecting (the details)

1. Start the app. Linux: a user-private Unix socket at
   `$XDG_RUNTIME_DIR/ambientweaver-mcp-<uid>.sock`. Windows: loopback TCP on `127.0.0.1:7654`.
2. Launch the bridge from your client (the JSON above). The bridge dials the app for you.

If the app runs somewhere unusual, tell the bridge where to look:

```sh
ambientweaver-mcp --socket /path/to/ambientweaver-mcp-1000.sock   # Linux
ambientweaver-mcp --tcp 127.0.0.1:7654                            # Windows
ambientweaver-mcp --help
```

## Environment

| Variable | Effect |
|---|---|
| `AMBIENTWEAVER_MCP=0` | Disables the in-app listener entirely |
| `AMBIENTWEAVER_MCP_SOCKET` | Moves the socket. Its **directory must be private to you** (mode `0700`) or the app refuses to listen |
| `AMBIENTWEAVER_MCP_TCP` | Where there is no Unix socket (Windows): loopback address, default `127.0.0.1:7654`. A non-loopback address is refused |
| `AMBIENTWEAVER_MCP_ROOTS` | Adds directories an agent may load audio from, `:`-separated (`;` on Windows) |

The app reports one sentence about the listener in `audio_status`, which the window shows beside the
device name — "listening on …", or why not.

## Tools

Nineteen. The lane tools are addressed by **lane index** (0-based, as the window numbers them):

| Tool | Does |
|---|---|
| `list_tracks` | The mix: every lane, transport, gains, marker state |
| `load_file` | Loads an audio file into a lane (path policy below) |
| `clear_track` | Empties a lane |
| `swap_tracks` | Trades two lanes, audio and settings, without interrupting playback |
| `set_playing` | Starts or pauses the whole session |
| `set_master_gain` | Master fader in dB, clamped to −60…+12 |
| `set_track_gain` | One lane's level in dB, always ramped |
| `set_track_loop` / `toggle_loop` | Loop one lane |
| `set_track_curve` | Fade curve: linear, exponential, equal-power, decibel, custom |
| `trigger_fade` | Fades a lane in or out over a given duration |
| `crossfade` | Fades one lane out while another fades in, over one duration |
| `silence_track` | Silences a lane but keeps its playhead moving |
| `restart_track` | Rewinds a lane and fades it back in from silence |
| `set_playlist` | Plays a lane through a folder: its audio files in name order. The first clip is loaded and left paused; `null` goes back to a single file |
| `play_playlist_entry` | Loads one entry now and starts it, skipping the queue |
| `next_clip` | Moves a lane to its next playlist entry — the step it takes on its own when a clip ends |
| `list_outputs` | Output devices with their ids, where the system default points, the saved choice, and where the mix plays now |
| `set_output` | Moves the mix to a device (id, label or name), or `null` / `"default"` to follow the system default and forget the saved choice. Remembered across restarts, so agents should only change it when asked |

A lane with a playlist reports it in `list_tracks` (`playlist: { folder, index, len, autoplay }`), so
an agent can say which card is playing without listing the folder itself.

Two **resources** for clients that read state instead of calling tools:
`ambientweaver://mixer/state` and `ambientweaver://mixer/device`.

Durations are clamped to the engine's limits (crossfades lift to a 100 ms floor, everything is held
under 60 s), and the reply reports what will actually run rather than what was asked for.

## Path policy

Anything that loads a file goes through one check:

- the path is **canonicalised** (so `..` and symlinks cannot escape);
- it must be a **file**;
- it must live under `$HOME` or a root added with `AMBIENTWEAVER_MCP_ROOTS`.

A **folder** (`set_playlist`) goes through the same rule, checked as a directory: an agent cannot point
a lane at a folder outside those roots.

The decoded audio is also held to the session budget described in
[`USAGE.md`](USAGE.md#loaded-audio) — 2 GB, shared by every lane.

## Hardening, and why

The listener is a local bridge with no authentication, so it is fenced instead:

- the socket is created `0600` in a directory only you can enter — if either is not private, the app
  does not listen at all;
- at most 4 clients at once, each on its own thread;
- a message over 1 MiB is refused rather than buffered, so a client that never sends a newline cannot
  grow memory;
- on Windows there is no Unix socket, so it binds loopback TCP only, and an address such as
  `0.0.0.0` is refused — nothing authenticates it. HTTP is not implemented on that port either, and a
  client that opens with an HTTP request line is told exactly that instead of being parsed as JSON.

## A session, start to finish

```text
list_tracks                                  → every lane, empty
load_file  { slot: 0, path: "~/audio/rain.ogg" }
load_file  { slot: 1, path: "~/audio/fire.ogg" }
set_track_gain { slot: 0, gain_db: -6 }
crossfade  { from: 0, to: 1, duration_ms: 20000 }
list_tracks                                  → lane 1 playing, lane 0 faded out
```

Lanes keep playing while silent, so a crossfade leaves the outgoing lane where it was — call
`restart_track` to bring it back from its top.
