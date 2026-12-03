# Driving ambientWeaver from an agent (MCP)

The MCP server lives **inside the app**, next to the audio engine. An agent and the window therefore
drive one mixer: whatever the agent sets, the window shows, and vice versa. There is no second engine
process to keep in sync.

```
MCP client (Claude Desktop, …)  ──stdio──▶  ambientweaver-mcp  ──socket──▶  app ──▶  engine
```

- [`ambientweaver-mcp`](../crates/ambientweaver-mcp) is a **stdio ⇄ socket bridge** and nothing else.
- The **app** serves the protocol and implements every call against its engine.

## Connecting

1. Start the app. It listens on a user-private Unix socket:
   `$XDG_RUNTIME_DIR/ambientweaver-mcp-<uid>.sock`.
2. Point an MCP client at the bridge binary.

```json
{
  "mcpServers": {
    "ambientweaver": { "command": "/absolute/path/to/ambientweaver-mcp" }
  }
}
```

Installed from a release tarball, the bridge sits next to the AppImage; built from source it is
`target/release/ambientweaver-mcp` (`cargo build --release -p ambientweaver-mcp --bin ambientweaver-mcp`).

If the app is running somewhere unusual, tell the bridge where the socket is:

```sh
ambientweaver-mcp --socket /path/to/ambientweaver-mcp-1000.sock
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

Sixteen. The lane tools are addressed by **lane index** (0-based, as the window numbers them):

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
| `list_outputs` | Output devices with their ids, where the system default points, the saved choice, and where the mix plays now |
| `set_output` | Moves the mix to a device (id, label or name), or `null` / `"default"` to follow the system default and forget the saved choice. Remembered across restarts, so agents should only change it when asked |

Two **resources** for clients that read state instead of calling tools:
`ambientweaver://mixer/state` and `ambientweaver://mixer/device`.

Durations are clamped to the engine's limits (crossfades lift to a 100 ms floor, everything is held
under 60 s), and the reply reports what will actually run rather than what was asked for.

## Path policy

Anything that loads a file goes through one check:

- the path is **canonicalised** (so `..` and symlinks cannot escape);
- it must be a **file**;
- it must live under `$HOME` or a root added with `AMBIENTWEAVER_MCP_ROOTS`.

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
  `0.0.0.0` is refused — nothing authenticates it.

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
