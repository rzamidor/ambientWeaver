# ambientWeaver — agent notes

Native ambiance mixer: a Rust real-time engine (`crates/ambientweaver-audio`) behind a Tauri v2 +
Svelte 5 shell. The original design plan is gone — it drifted from the engine and was deleted in
0.7.2; its verified version and API facts live in the code and in the vendored crate sources, so check
those instead of trusting any remembered document.
The user-facing manual is split by audience: `README.md` is the GitHub landing page and nothing
else, `docs/USAGE.md` the window and the node ladder, `docs/MCP.md` the agent interface,
`docs/BUILDING.md` the build/test/ship loop, `docs/ROADMAP.md` what is not built. Agent notes live
here — a fact that changes how the code is written belongs in this file, not in a doc.

Names, so nothing stale creeps back: product `ambientWeaver`, slug `ambientweaver` (packages and
`crates/ambientweaver-audio`, `crates/ambientweaver-mcp`; binaries `ambientweaver`,
`ambientweaver-cli`, `ambientweaver-mcp`), env `AMBIENTWEAVER_MCP*`, socket
`ambientweaver-mcp-<uid>.sock`, bundle id `dev.ambientweaver.app`.

## Ownership boundaries

- `crates/ambientweaver-audio` owns audio. It must not depend on Tauri, and no UI code may make an
  audio decision.
- `src-tauri` translates: validate the input, call one engine method, return a snapshot. No mixing
  logic, no decoding.
- `src/` (Svelte 5 runes) holds no authoritative mixer state: every call goes through
  `src/lib/api.ts`, which sends commands and polls `mixer_view` at ~10 fps; output devices are
  pushed instead, as the `output-changed` event.
- `src/lib/types.ts` mirrors the Rust structs field for field (snake_case); renaming on either side
  breaks the other.
- Inside the engine crate: `state.rs` (atomics, constants, `FadeCurve`, preset types), `engine.rs`
  (slots, command ring, scheduling, mixing), `engine/output.rs` (the cpal stream and the mixer
  hand-off), `devices.rs` (device ids, the sink filter, `DeviceMonitor`), `decode.rs` (symphonia),
  `peaks.rs` (waveform envelope), `bin/cli.rs` (headless harness).
- `src-tauri/src/lib.rs` holds `AppState` and every Tauri command the window calls;
  `src-tauri/src/mcp.rs` the agent side — `AppMixer`, the listener and its client cap;
  `src-tauri/src/output.rs` the output policy (pin / follow default / fall back) and its settings
  file; `src-tauri/src/playlist.rs` the worker that keeps a playlist fed; `src-tauri/src/expose.rs`
  the virtual output/microphone modules; `src-tauri/src/update.rs` the one-shot release check;
  `src-tauri/src/diagnostics.rs` the bug-report snapshot; `main.rs` only calls `run()`.

## Engine contracts (do not break these)

1. **The audio callback never allocates, locks or frees.** `Mixer` preallocates slots and scratch,
   reads parameters from atomics, and hands replaced buffers back through the recycle ring. Gain
   shaping (`clip_gain_at`, `duck_gain_at`, `muffle_mix_at`, `thin_mix_at`) is evaluated once at each
   block edge and interpolated across the block: each call is a `FadeCurve::shape` (`powf`/`sin`), and
   per sample that was ~43 ms of CPU per second of audio with sixteen lanes busy. `reclaim()` runs on
   the control thread from `load_audio`, `clear_track` **and** `view()` — draining the recycle ring
   must never depend on the window polling, or a hidden window (or an agent that never lists the mix)
   fills the ring and leaves the audio thread to `drop` the buffer.
2. **Parameters are atomics; buffers are commands.** Gain, ramp, curve and `curve_amount`, fade
   times, loop, silence, per-lane transport, seek generation, handover and duck markers are all
   atomics — the callback writes some of them itself (a handover marks two lanes), so anything new
   here must be atomic. Loading or dropping decoded audio is a `Command` on the `rtrb` ring.
3. **Every gain change is ramped** (`DEFAULT_RAMP_MS` unless the caller set another time), and a
   freshly loaded lane ramps in from silence **and starts paused**: `set_playing(true)` flags every
   lane, so a load that did not clear its own flag would autoplay just because another lane was
   running. Preset recall puts its refilled lanes back on the session clock afterwards.
4. **`set_track_gain_db` resets the ramp to the default first.** A long fade or crossfade leaves its
   duration in `ramp_ms`, and a fader move must stay responsive rather than take that long.
5. **A fade carries its duration; it never edits the lane's saved fade time.** `fade_in`/`fade_out`
   use the configured time, `fade_in_over`/`fade_out_over` take one from the caller.
6. **One transition limit and one crossfade floor.** `MAX_TRANSITION_MS` (60 s) bounds ramps, fade
   times and MCP durations; `MIN_CROSSFADE_MS` (100 ms) lifts a zero-length crossfade, which would be
   a hard cut. The MCP tool applies the same floor so its reply reports what will run.
7. **Envelopes are progress-shaped.** `Envelope` tracks `0..=1` progress, evaluates
   `FadeCurve::shape(t, amount)` per sample and lands exactly on its target; "step = distance / ramp"
   approaches geometrically and makes every duration a lie. Fade-*outs* use the curve **mirrored**
   (`1 − shape(1 − p)`) — subtracting it held near-full level until the last moment and broke
   equal-power crossfades.
8. **Silence keeps the playhead moving; pause freezes it.** A lane that is not playing neither sounds
   nor advances, and a lane ducked past the end of its clip rewinds when the silence lifts, so
   unsilence always produces sound.
9. **A restart is a generation counter** (`request_restart` bumps an `AtomicU32`), not a command: the
   audio thread rewinds and fades in from silence. Fade-in and crossfade are built on it.
10. **A seek is a request, not a write.** `request_seek(frame)` stores a target and bumps its own
    generation; the callback applies it at the top of a block without touching the envelope — a seek
    changes position, not level. Writing `position` from the control thread is overwritten next block.
11. **The master stage soft-limits** above `LIMIT_KNEE` (0.8) and never reaches full scale. Loud or
    numerous lanes must bend, not clip.
12. **Lanes are fixed slots** (`MAX_TRACKS = 16`) validated by `check_slot`; out-of-range slots are
    errors, never panics. Gains clamp to −60…+12 dB through `clamp_gain_db`.
13. **"Loaded" means one thing.** `load_audio` records a `LaneInfo`, so crossfade and presets see a
    lane filled by a test tone exactly as one filled from a file. `clear_track` takes the lane's
    markers, transport and silence with it (`clear_markers`): a band left on an empty lane fires the
    moment that lane is refilled.
14. **Memory is budgeted in bytes, never in minutes** (`MAX_SESSION_BYTES` 2 GiB, about an hour of
    48 kHz stereo; one clip may use the whole budget). `decode_file` refuses a clip whose container
    declares more (`declared_bytes`) before decoding a packet, and `load_audio` re-checks the session.
15. **Presets are versioned**; a mismatch warns and applies anyway. Recall replaces the whole mix,
    including lanes the file does not mention, and unknown curve names fail to deserialize on purpose.
    Marker fields and `curve_amount` are `serde(default)`, so older presets still load.
16. **Clip fades are not triggered fades.** `fade_in_ms`/`fade_out_ms` are position-based clip fades
    applied on every pass (`Slot::clip_gain`); `fade_in`/`fade_out`/`crossfade` move the envelope over
    the lane's duration and remain for agents (`trigger_fade`). The two never overlap on a loaded
    lane: `load_audio` fits them to the clip (`fit_clip_fades`: untouched defaults to half the clip,
    chosen fades only as far as needed) and the setters clamp. Overlapping fades left a short clip
    near −70 dB and drew the window's handles on the wrong ends.
17. **A lane swap is one exchange at a block boundary.** `swap_tracks(a, b)` queues `Command::Swap`
    and the audio thread trades the two `Slot`s **and** their `TrackParams` (`ParamsSnapshot`), so
    the playing clip keeps its buffer, playhead, envelope and settings and the mix stays
    sample-continuous — reordering a lane may never pause, restart or re-fade it. Nothing is
    allocated or freed. Only the control-thread bookkeeping (`lanes`, `peaks`, `decoded_bytes`) is
    swapped by `Engine::swap_tracks`: moving the parameters from there instead would let the
    callback render one block of the old clip at the new gain.
18. **Markers are a chain resolved on the control thread.** A lane holds at most one duck, one
    handover and one muffle (`MarkerKind`), listed in edit order. Each entry carries a
    `MarkerRelation`: `At` (its own `at_ms`), `And` (same start as the one above), `Then` (that one's
    end), or `Wait` (its end + `wait_ms`). `Engine::set_markers` validates, resolves the chain into
    absolute milliseconds and writes the same atomics the callback already reads — `AND`/`THEN`/
    `WAIT` never reach the audio thread, and the DSP is untouched. A kind the chain omits is
    cleared, which is what makes ✕ remove the effect from the sound. Lengths mean "how long the
    effect lasts" per kind (a zero duck length runs to the end of the clip). The chain is what
    presets store (`TrackDoc::markers`); presets from before it are rebuilt from their absolute
    fields by `markers_from_legacy`, so they come back as editable rows. `MarkerKind::Wait` is a
    node, not a relation: it makes no sound, may repeat, and only pushes what is chained after it
    later (`THEN wait 5 s THEN muffle`). The 0.4.0 `MarkerRelation::Wait` still parses, and
    `normalize_markers` rewrites it into a wait node on the way in.
19. **Pause/start ride the session clock; everything else rides clip time.** `MarkerKind::Pause`
    freezes a lane's playhead and `Start` resumes it, so their atomics (`pause_at_ms`,
    `start_at_ms`) are compared against `Mixer::session_s` — elapsed playback, counted in the
    callback while the session runs and reset when it is restarted. Comparing them to the clip
    position would make a start after a pause unreachable, because the playhead it should follow is
    exactly what stopped. The trade-off is deliberate: a lane resumed late has clip time and session
    time out of step, so a node placed by THEN after a pause lands on the clip axis, not the show
    clock. Effects (duck/muffle/handover) stay clip-positioned, which is what the waveform draws,
    so pause/start are typed in the ladder instead of dragged onto the track.
20. **The ladder owns a lane's transport.** Anything that starts *everything* has to leave a lane
    with a `start` node alone, or the node never gets its turn: `set_playing(true)` skips such
    lanes (and lanes whose ladder opens with a `wait`, i.e. an entry hold), preset recall skips
    them, and a handover silences and rewinds the incoming lane but does not start it. A lane that
    holds its entry is started by the handover path, never by the run itself — nothing schedules a
    hold from the top of a run, or the lane would start on its own a hold-length after *anything*
    began playing. Stopping everything still stops everything. Per-lane ▶, `crossfade` and
    `fade_in*` remain explicit user actions and start at once. A node resolved to 0 ms is written
    as 1 ms, because the atomics spell "no node" as 0 — otherwise a muffle or start at 0:00 would
    silently do nothing.
21. **Slots fire their transport nodes once** (`paused_at`/`started_at`), and the volume node
    likewise (`volume_done`); a seek, a lane restart or a session restart re-arms all of them along
    with the clock. Validation refuses what the engine cannot obey: two
    transport moves in one instant (AND joining one transport move to another — `pause AND handover`,
    `start AND handover`; joining a transport move to a *shaping* node is the point of AND, so
    `muffle AND handover` starts the section and the crossfade together), a pause or start on a lane
    that hands over
    (a handover already stops it and starts the other), a pause with no start before it, and a
    second node of a kind that may only appear once (`is_unique`, all but `Wait`).
22. **A pause and a start are moves, not switches.** Each node carries a fade (`pause_fade_ms`,
    `start_fade_ms`, the node's `len_ms`); the callback sets `ramp_ms` to it and, for a pause, walks
    the lane into `pausing` so the envelope falls while the playhead *still advances* — freezing on
    the spot would leave the fade playing one static sample. `pause_freeze_at_s` (session time) ends
    the fade and only then sets `playing = false`. A start is the mirror: playing on, envelope up
    over its own fade.
23. **A `wait` is a buffer on its own lane, not a mute and not an added delay.** It stops the track
    (transport) for its length; silencing is a different thing and belongs to `🔇 Silence`. The
    *leading group* — every `wait`, `start` or `pause` above the first audible node — is the lane's
    entry schedule: `entry_hold` sums its waits (so several stack, and a `start`/`pause` between them
    does not break the run), and a `start` in that group keeps its **own** `at_ms` (below a wait the
    derived time would be the wait's end, which is why the two orders used to disagree). A wait below
    an audible node is spacing for what follows and nothing to do with a handover.
    The handover is the only other way in: it silences the outgoing lane, restarts the incoming one
    and writes `entry_due_ms = max(session_now + hold, start_at)` — two gates, the later wins, so a
    start point is never undercut and a hold is never skipped. The callback's start-node firing is
    skipped while a hold is pending (`holding` in `Mixer::render`). Nothing starts a held lane from
    the top of a run: reading the first node alone, and arming the hold on play-all, were the two bugs
    that made "start at + wait" come in early or not wait at all.
24. **A section has its own edges, and the clip fades are anchored to playback.** `muffle` and `thin`
    carry `fade_in_ms`/`fade_out_ms` (`0` = the built-in `MUFFLE_EDGE_S`, so old presets are
    untouched); `section_edges` bounds each by the section and the callback shapes the blend with
    them, drawn as a gradient band in the window. The **clip** fades are measured from where playback
    actually is: `play_from_s` is stamped when a lane goes from stopped to playing (so a `start at`
    2:30 lane fades in at 2:30, not at 0:00) and `stop_at_s` is the pause node's point when one is
    still ahead, the clip end otherwise (so the fade-out ends at the pause). Both are callback-local
    fields, no atomics.
25. **The thin section is the muffle's mirror.** Same shape (`thin_at_ms`/`thin_len_ms`/
    `thin_amount`), same curve-shaped edges, and implemented as `input − one-pole low-pass` so it
    costs a single state per channel (`thin_coeff` from `THIN_OPEN_HZ`…`THIN_CLOSED_HZ`). Applied
    *after* the muffle in the sample loop, so both over one span read as a band-pass.
26. **A volume node is a scheduled fader move.** It fires once per run like the transport nodes:
    `set_ramp_ms(fade)` then `set_gain_db(db)`, so the lane's own envelope does the move and the
    lane's gain really lands where the node says (the window's fader follows it). Re-armed when the
    session restarts, alongside `paused_at`/`started_at`/`volume_done`.
27. **The muffle is a section, not a transition.** `muffle_at_ms` + `muffle_len_ms` place a one-pole
    low-pass; `muffle_amount` (0…1) picks the cutoff exponentially between `MUFFLE_OPEN_HZ` and
    `MUFFLE_CLOSED_HZ`, and the filtered signal is blended in by the section's own curve-shaped
    edges (`MUFFLE_EDGE_S`), so a band never switches on with a click. Lengths are bounded by
    `MAX_SECTION_MS` (an hour), not `MAX_TRANSITION_MS`: a muffle is not a ramp. Filter state is per
    lane (`MAX_FILTER_CHANNELS`; extra channels pass through dry) and lives on the audio thread —
    which is also why its maths is `f64`: `f32::exp` would raise the glibc floor.

28. **The mixer outlives its stream.** `Engine::switch_output` is the only way to change device or
    reopen one. It raises the stream's release flag; the callback renders one block that fades to
    silence, moves the `Mixer` into a one-slot rtrb ring and writes silence from then on. If the
    callback never runs again, the closure's `Drop` sends it home instead; if neither returns it
    within the timeouts, the engine rebuilds from `preset()` and returns warnings. `Mixer::retarget`
    re-rates it on the control thread (source steps, envelope steps in flight; filter state reset
    when the channel count changes), and the new callback fades in over `HANDOFF_FADE_MS`. Anything
    new in `Mixer` that depends on the device rate or channel count must be updated there. A device
    that fails to open parks the mixer in `Engine::parked`; never drop it.
29. **Devices are ids, never names.** Store and pass cpal's `DeviceId` string (`pipewire:<node.name>`);
    names are labels and repeat. On PipeWire, cpal's output list also holds `sink_default` /
    `output_default` and every app's playback stream (often all named `unknown`); `devices::tidy`
    keeps sinks only (duplex devices, narrowed by the watcher's media classes). The window keys its
    picker by id; a keyed `{#each}` over duplicate names throws in Svelte 5, even in production.
30. **Output policy lives in `src-tauri/src/output.rs`, and the output lock comes first.** Pinned
    and connected → that device; otherwise the system default, keeping the pin. "System default" is
    the reset and deletes `settings.json`. `AppState.output` is locked before `audio` and never while
    `audio` is held.

31. **A playlist is a folder, one clip resident.** A lane holds `Playlist { folder, entries, index,
    autoplay, switched }` on the **control side**; the audio thread still sees exactly one buffer per
    lane. Entries are scanned once by the caller (`audio_files_in`: audio extensions, number-aware
    name order, dotfiles skipped) and handed over with `set_playlist_entries`; an entry is a path — a
    500-track folder costs nothing. `set_playlist_folder` is `#[cfg(test)]`: a second reading of the
    directory is how the clip and the list came to disagree once already.
32. **Nothing decodes under the engine lock.** The playlist worker (`src-tauri/src/playlist.rs`)
    polls `Engine::due_advances()` every 150 ms, decodes the clip **outside** the lock, then installs
    it with `advance_to`. It also preloads the next entry once eight seconds are left, so a boundary
    is a swap rather than a wait — **most urgent lane first**, because every lane in that window is
    inside the same eight seconds and slot order starves the last ones. A preload that does not fit
    the session budget is remembered (`too_big`) rather than retried: re-decoding hundreds of
    megabytes every tick would peg a core and hold every other lane's preload behind it. Both sets
    are pruned against the preloads actually wanted, so neither grows.
33. **An advance is a load that may keep playing.** `load_playlist_entry` erases the lane's chain —
    the ladder describes one clip, and its positions mean nothing on the next one — and the plain
    `load_decoded` pauses the lane. `advance_to` re-asserts playing only when the lane's `autoplay`
    is on; the first clip of a folder always waits for ▶.
34. **Two things ask for an advance, and the clip end loses.** A `switch to` node (a moment: it fires
    once per clip, `switched` is reset by every entry load) names an entry, and the playlist carries
    on from there. Otherwise the clip running out asks for `index + 1`, and the end of the list
    simply stops. `at_clip_end` reads the playhead the callback holds on the last frame.
35. **`switch to` is a control node.** It has no atomics and makes no sound; only the control thread
    reads it. It is unique per lane like the rest, the ladder offers it only on a lane with a folder,
    and its hue is the tenth — no two kinds share one.
36. **A folder is policy-checked like a file.** `PathPolicy::check_folder` canonicalises, insists on a
    directory and confines it to the same roots, so `set_playlist` cannot be used to read the
    filesystem.

## Backends and versions

- CPAL 0.18 with the `pipewire` feature: `default_host()` prefers PipeWire → PulseAudio → ALSA.
  Never assume `/dev/snd` exists; probe with `ambientweaver-cli devices`.
- The PipeWire device watcher uses the `pipewire` crate cpal already builds (0.10). It calls
  `pw::init()` once and never deinits: cpal's own init guard deinits when its count reaches zero
  (between two streams), which must not pull libpipewire out from under the watcher. CPAL has no
  hotplug callback, so without PipeWire the monitor polls every 2 s.
- A default-device stream on PipeWire follows `default.audio.sink` on its own; a pinned one carries
  `target.object` (the node serial, which changes on replug — reopen by id, never by serial).
- CPAL 0.18 API: `build_output_stream(config, cb, err_cb, None)` takes `StreamConfig` **by value**,
  `sample_rate` is a plain `u32`, playback starts with `stream.play()`.
- symphonia 0.6: `Probe::probe(&hint, mss, fmt_opts, meta_opts)`,
  `symphonia::core::formats::probe::Hint`, and `decoded.copy_to_vec_interleaved(&mut samples)` —
  it resizes the destination, so append per packet. symphonia is MPL-2.0; keep it a plain dependency.
- glibc symbol versions are picked per call, and they decide which distros a release runs on:
  `f32::log10` resolves to `log10f@GLIBC_2.43` while `f64::log10` is `GLIBC_2.2.5`, so `state.rs`
  widens to `f64` before taking a log. The floor left over is std's own (`pidfd_getpid`,
  `GLIBC_2.39`). Check with `readelf -V target/release/ambientweaver`, or just read what
  `./release.sh` reports. The AppImage's real floor is higher: it bundles GTK/WebKit from the build
  host, so testers older than that host need the bundle built in a container.

## Running it

- `./start.sh` builds a debug binary with the frontend embedded when sources are newer than the stamp
  `target/debug/.ambientweaver-embedded-frontend`, then execs the app in the foreground (a silent
  terminal is the app running, not a hang). `-v` streams the build and prints a report; the quiet
  build log is `$TMPDIR/ambientweaver-build.log`. `tauri dev` writes the same binary in dev mode, so a
  binary newer than the stamp forces a rebuild.
- `npm run tauri dev` is the hot-reload loop (Vite + rebuild on save).
- `./release.sh` builds the release bundles **and** the `ambientweaver-mcp` bridge (Tauri packages
  only the app), then collects them, `SHA256SUMS.txt` and a `RELEASE.txt` receipt into the
  gitignored `dist/<version>/`. It refuses to build when `src-tauri/tauri.conf.json`,
  `package.json` and `Cargo.toml`'s `[workspace.package]` disagree on the version, and prints the
  glibc floor of each artifact (`TARGET_GLIBC=2.39` makes that a hard gate).
- Sandboxed shells: point `CARGO_HOME`/`npm` caches at writable paths, set `XDG_DATA_HOME`,
  `XDG_CONFIG_HOME`, `XDG_CACHE_HOME` where `$HOME` is not writable, use `GDK_BACKEND=wayland` when
  `DISPLAY` points at a missing X server, and `WEBKIT_DISABLE_DMABUF_RENDERER=1` if the webview is
  blank or frozen.
- Windows: `npm run tauri build` on an MSVC toolchain (the `.ico` and the `windows_subsystem`
  attribute are already in place; cpal's `pipewire` dependency is Linux-target-gated, so the audio
  crate's default feature is inert there). There is no Unix socket, so the MCP listener binds
  `127.0.0.1:7654` (`AMBIENTWEAVER_MCP_TCP`), and `PathPolicy` splits `AMBIENTWEAVER_MCP_ROOTS` with
  `std::env::split_paths`, so `;` on Windows. `.github/workflows/release.yml` builds both platforms
  on a `v*` tag; nothing has been run on Windows here yet, so treat that build as unverified.

## Verified commands

| Task | Command |
|---|---|
| Frontend deps | `npm install` |
| Engine tests | `cargo test -p ambientweaver-audio` |
| MCP tests | `cargo test -p ambientweaver-mcp` |
| App and bridge compile | `cargo build -p ambientweaver -p ambientweaver-mcp` |
| Frontend typecheck / tests / bundle | `npm run check`, `npm test`, `npm run build` |
| Lints and format | `cargo clippy --workspace --all-targets`, `cargo fmt --all --check` |
| List output devices | `cargo run -p ambientweaver-audio --bin ambientweaver-cli -- devices` |
| Audio smoke test | `cargo run -p ambientweaver-audio --bin ambientweaver-cli -- tone --seconds 3` |
| Play a file | `cargo run -p ambientweaver-audio --bin ambientweaver-cli -- play <FILE> --loop --seconds 10 --curve exponential` |
| Crossfade, with preset round trip | `cargo run -p ambientweaver-audio --bin ambientweaver-cli -- crossfade <A> <B> --duration 5000 --after 2 --seconds 8 --save-preset /tmp/mix.json` |
| Desktop app | `./start.sh` or `npm run tauri dev` |
| Release bundles | `npm run tauri build` → `target/release/bundle/{deb,rpm,appimage}`; `./release.sh` collects them for testers |

The headless smoke test is the fastest proof the audio path works: a healthy run names the device,
advances the playhead and rises in RMS. Its `--curve` default is `linear` while the engine and the
window default to `decibel` — pass `--curve decibel` to hear what the app does.

## MCP server

- `crates/ambientweaver-mcp` is protocol only — envelopes (`jsonrpc.rs`), `Handler` (`handler.rs`),
  tools (`tools.rs`), path policy (`paths.rs`) — and reaches audio only through the `MixerApi` trait.
  `testing.rs` is a recording `FakeMixer` behind `cfg(test)`, so protocol tests need no device.
- `load_preset` in `src-tauri` reads and decodes **before** taking the engine lock
  (`Engine::apply_preset_decoded`); the lock only publishes parameters and queues the loads, so a
  recall cannot stall the main-thread `mixer_view` poll. Decoded bytes are counted while decoding and
  stop at `MAX_SESSION_BYTES`, because the engine would refuse the rest anyway.
- The **app** implements `MixerApi` over its shared `Arc<AppState>` and serves the handler from
  `mcp::spawn` in `src-tauri/src/mcp.rs`, so an agent drives the same engine the window does. Never
  add a second engine process for MCP.
- `mcp::spawn` must return: the accept loop owns a thread because the Tauri window is built after it. Running `serve_mcp` inline hangs the app on the "listening" line with no window — which
  only reproduces where the socket can actually bind.
- The `ambientweaver-mcp` binary is a stdio⇄socket bridge and nothing else; it pumps each direction on
  its own thread, because notifications get no answer.
- Tools address lanes by **slot index**, not UUID. Anything that loads a file goes through
  `PathPolicy`: canonicalised and confined to `$HOME` plus `AMBIENTWEAVER_MCP_ROOTS`.
- **Publishing the mix is `src-tauri/src/expose.rs`, never the frontend.** Two independent modules
  owned by the app: a null sink `ambientweaver_mix` (described `ambientWeaver-mix`) and a
  `module-remap-source` of its monitor, `ambientweaver_mic` (`ambientWeaver-microphone`). The
  microphone always needs the sink, so the sink lives while either switch is on, but the mix only
  plays into it while the *output* switch is on: the tick means "the mix is there", not "a module
  exists". The label cannot contain a space — `pactl` parses `*_properties` on whitespace and drops
  the rest, verified — and the engine id comes from `list_output_devices`, never built by hand.
  Platform floor `cfg!(target_os = "linux")`, runtime floor a cached `pactl info` probe; a system
  that cannot do it reports `available: false` plus a `reason` the window shows on a greyed switch,
  and Windows says "use VB-Cable". A sound server restart takes the modules with it, so
  `expose_status` reports `output: false` when the sink is gone rather than lying.
- **The microphone picker mixes at the OS level, by node name.** `parse_sources` reads
  `pactl list sources` block by block, drops anything whose `Monitor of Sink:` is not `n/a` (or whose
  name ends in `.monitor`) and drops `ambientweaver_mic` — a monitor or our own device is a feedback
  loop. The choice is a single `module-loopback source=<node> sink=ambientweaver_mix
  latency_msec=20`, replaced rather than added when it changes: two would double the voice, and the
  stale one would keep a microphone open that the user believes they left. Nothing is persisted —
  the modules die with the sound server, so the switches and the picker are session state. The voice
  has no fader: `module-loopback` has its own volume and the window does not touch it yet.
- **A bug report is one string, assembled in Rust.** `diagnostics.rs` builds the report lines —
  build, target, glibc (via `gnu_get_libc_version`, Linux/glibc only), device, stream errors, the MCP
  sentence, the six `AMBIENTWEAVER_*` settings and the resolved config/socket paths — and
  `into_report()` fills `text`, so the panel renders and the copy button copies the *same* string the
  tests check. It opens no device, but its expose sentence comes from `pactl`, so the command is
  `async` like every other one that waits on the sound server. The window calls it when the panel
  is first opened, never on the 100 ms poll.
- **The update check is one request, on its own thread, and never a promise.** `update::check` runs
  once from `run()` and stores an `UpdateInfo` in `AppState`; `audio_status.update` carries it to the
  window, which also listens for the `update-available` event because the answer usually lands after
  the first paint. `parse_release`/`parse_version` are pure and tested (stable only, strictly newer,
  unparsable tag = silence); the network half is allowed to fail silently — offline, rate limit and a
  GitHub outage all mean "no badge", never a dialog, and nothing is retried or written to disk. The
  badge calls `open_release`, which re-checks the URL starts with our own release-page prefix before
  handing it to the platform opener: what comes back from the network does not get to choose what the
  OS opens. Real download-and-install would be `tauri-plugin-updater` and a signing key — not this.
- `AMBIENTWEAVER_BUFFER_FRAMES` sets the output block size, clamped 64…8192; `default_buffer_frames()`
  is **512 on Linux/macOS and 1024 on Windows** — WASAPI shared mode has a ~10 ms period of its own and
  usually a virtual cable on top, while on Linux the mix can run into a monitored voice path where our
  own latency is felt. It is the first thing to try when a virtual cable or a Bluetooth sink crackles,
  and `audio_status` reports what was asked for.
- Env: `AMBIENTWEAVER_MCP=0` disables the listener, `AMBIENTWEAVER_MCP_SOCKET` moves the socket (its
  directory must be private to the user or the app refuses to listen), `AMBIENTWEAVER_MCP_TCP` sets
  the address where there is no Unix socket, `AMBIENTWEAVER_MCP_ROOTS` widens the roots.
  `is_loopback_address` refuses anything that is not loopback: the listener authenticates nothing, so
  a routable address would hand the mixer to the network.
- Keep the hardening: `MAX_MCP_CLIENTS` concurrent clients, a 1 MiB per-message cap in `serve`
  (`read_message` uses `fill_buf`/`consume`, so an unterminated message is refused rather than
  buffered), and a fatal chmod — no 0600 socket, no listener.
- `serve` answers a connection whose **first line is an HTTP request** with a plain-text hint and
  closes, instead of the `-32700` parse error it used to send: a client configured with a URL is a
  configuration mistake the app can name, and the log line is what the app's owner can read. The sniff
  (`looks_like_http`) is narrow on purpose — a method word followed by a space, so `{"GET": 1}` and
  `GETTING somewhere` still reach the handler.
- `run()` prints startup markers (`audio engine ready` **with the sample rate, channel count and the
  block size it asked for**, `window ready`, `webview Started/Finished` with the page URL), so a
  launch that stalls, loads the wrong URL or crackles is attributable without a debugger. `AppState` keeps one sentence about the listener and reports it in `audio_status`; the
  window shows it beside the device, and the state resource carries `stream_errors`.

## Frontend rules

- Drag-and-drop uses the native webview event (`getCurrentWebview().onDragDropEvent`); while
  `dragDropEnabled` is true in `src-tauri/tauri.conf.json` the webview's own HTML5 events never fire.
  The hovered lane comes from `document.elementFromPoint` (physical pixels ÷ `devicePixelRatio`), so
  lanes keep their `data-slot` attribute. The native dialog needs `dialog:default` in
  `src-tauri/capabilities/default.json`.
- Tauri runs a command on the **main thread** unless it is declared `#[tauri::command(async)]`. Any
  command that decodes, opens a device, writes a file or waits on the audio server must be async — a 25-minute mp3
  is ~45 s of decoding in a debug build, and the window is frozen for all of it otherwise.
- `tauri::generate_context!` embeds `build/` at compile time, so the app crate does not compile at all
  until the frontend has been built once: on a clean checkout run `npm run build` before `cargo test`,
  `cargo clippy` or any launch. CI builds the frontend first for the same reason.
- `src-tauri/Cargo.toml` declares `default = ["custom-protocol"]` and `tauri dev` builds with
  `--no-default-features`. That switch alone decides whether the webview loads the embedded frontend
  (`tauri://localhost`) or the dev server (`http://localhost:1420`); without the feature a standalone
  binary shows "Could not connect to localhost" in the window.
- The view is polled every 100 ms — never while the window is hidden, and never while a poll is
  still in flight, so a slow engine lock cannot make ticks pile up and land in one burst. It must
  stay small: the waveform envelope travels through its own
  `track_peaks` command, never through `TrackView`. `TrackView.load_id` bumps on every load (a path
  alone cannot say "the same file was dropped again"), and `MixerView.max_tracks` is the engine's lane
  count, so the window never hard-codes 16.
- The waveform is two canvases: a cached layer (clip, ramps, marker bands) rebuilt only when its
  inputs change, and the visible one, which blits it and draws handles, markers and playhead per
  poll. Both effects compare keys first, and the paint key includes a **layer version** — without it a
  rebuilt layer of unchanged size never reaches the screen, so paused lanes look frozen.
- Draw ramps with the engine's own maths: `fadeGain` in `src/lib/fade-drag.ts` mirrors
  `FadeCurve::shape`, so the picture cannot drift from the DSP.
- `FadeCurve` has five shapes and **decibel is the default** (`10^((t−1)·3)`); `Custom` is the power
  law `t^p` with `p = 8^(2a − 1)` from the lane's `curve_amount` (`a = 0.5` is a straight line, `a = 0`
  starts fast, `a = 1` eases in). A power law because a point defines one exactly: `p = log(y)/log(x)`,
  so `amountFromDot` in `src/lib/curve.ts` is the inverse of `dotOf` and the dot can be dragged
  anywhere in the box — the knob spans `p ∈ 0.125…8`, which is what leaves only the corners out of
  reach. Three shapes are offered as symbol buttons (decibel, linear, equal-power); `Exponential`
  still deserialises from older presets but has no button.
- The curve picker never re-derives its state from the poll **during** a gesture: `drew` keeps the
  shape on `Custom` while the dot is being dragged, because the engine is a round trip behind.
  Clicking a preset is the one place the dot returns to the middle.
- **Never wrap a button — or a widget whose first control is one — in a `<label>`.** A label runs its
  first labelable descendant's activation behaviour for any click on a part of it that is not itself
  interactive, so the drag surface inside the picker turned every drag into a click on the first
  preset button: the curve snapped back to `decibel` and nothing in the state machine was wrong.
  `tests/labels.test.ts` scans the components and fails on the shape. **Every node kind is visible on the track**:
  sections (muffle, thin), ramps (duck's two, handover) and the volume/pause/start fades are drawn as
  bands from the resolved times, each kind gets its own marker line and grip row (`ROWS` in
  `Waveform.svelte` — ten rows, `HEIGHT` is 88 to fit them — so no two kinds ever overlap), the grip
  is a diamond with a contrasting ring so it reads as a handle over a busy waveform, and a `wait` is
  drawn both as the span it resolves to and as a line at its start — `Engine::view` publishes those
  spans as `TrackView::wait_spans` because waits may repeat and so cannot live in a single pair of
  atomics. `nearestWithin` takes the pointer's row as well as its x: two nodes at the same instant
  (a `muffle AND handover`) share an x, and horizontal distance alone always picked whichever came
  first in the list.
- Pointer-to-clip maths has exactly one implementation: `clipFraction`/`clipMsAt` in
  `src/lib/markers.ts`, used by the waveform's handle drags and by a ladder row dropped on the track,
  so both land in the same millisecond.
- The marker ladder is `src/lib/MarkerLadder.svelte`, and its rules live in `src/lib/markers.ts`
  with `tests/markers.test.ts` — adding, removing, patching, reordering, anchoring on top and the
  landing-time read-out are pure functions there, so the rules are testable without a DOM. A row's
  `⠿` grip is one gesture with two drop targets: another rung re-times the ladder (`moveNode`), the
  lane's waveform places the node (`anchorOnTop`), anywhere else cancels. Its `window` listeners are
  removed in `onDestroy`: a lane can be cleared or swapped mid-drag, and a leftover listener would
  write the old chain to whatever now holds that slot.
- The marker panel is a ladder: one row per node, and between rows a rung that says `THEN` or `AND`.
  Only the **top** row owns a time (typed, or dragged on the waveform); the rows below follow their
  rung and show the resolved time as a read-only readout. `writeMarkers` enforces that invariant —
  top is `At`, everything else is `Then`/`And` — so a ladder can neither start with a dangling rung
  nor grow a second time anchor. Dragging a kind the lane does not have yet puts it on top.
- The marker panel is a chain, not six loose fields: `⌖ Markers` opens it, `+` offers duck/handover/
  muffle, and each row holds its relation (`At`/`And`/`Then`/`Wait`) plus that kind's settings. One
  command (`set_track_markers`) writes the whole chain, so relations and times can never drift.
  Clicking a `+` entry adds the effect; dragging it (or its row chip) onto the track pins it with
  `relation: At`. A tap must add and a drag must place, which is why `dropMarker` ignores a
  pointerup that never left the button.
- Fade handles and fade fields obey one rule: a fade may not exceed the clip, and
  `fade_in + fade_out ≤ duration` — `clampFadePair` in `fade-drag.ts` is the only implementation, and
  it trims the *other* side so the pair can never be swapped (a fade-in ending after a fade-out
  starts is drawn as both handles on the wrong end). A drag is `startDrag(lane fades)` →
  `dragTo(state, fraction)`, so it can never seed itself from the values it overwrites.
- Numbers are edited with `NumberSlider` (`src/lib/slider.ts` holds the maths): drag for whole steps,
  shift-drag for a tenth of them, double-click to type, arrows on the keyboard. It reports through
  `onInput` while moving and `onCommit` at the end, so nothing polls the engine per pointer pixel.
  **Every node field in the ladder is one** — no `<input type="number">` steppers are left there —
  and a node field writes on **commit**, because each write rewrites the whole marker chain.
- The waveform draws the clip fades **where they are heard**: `entryMs` is the ladder's `start at`
  point (0 without one) and `stopMs` the `pause at` point (the clip end without one), so the ramps,
  their handles and `pickHandle`'s hit test all move with the transport nodes. Transport bands were
  always on that axis; the fade ramps now agree with them.
- A node added from the ladder's `+` menu lands at **the lane's playhead** and starts from where the
  lane already is (`LadderContext`: `volume` takes the current gain, `switch to` skips to the next
  entry). Anchored at 0:00 a `handover` handed the mix over the moment it was added.
- Sliders and handles share one echo per lane (`fadeEcho`), so both move at once instead of waiting
  for the poll. The `min:ss` field in the header is the editable control and reveals on hover; the
  readout that follows the pointer (`TIP_DELAY_MS`) is read-only.
- Every colour lives in `src/theme.css` (`--bg`, `--panel`, `--text`, `--accent`, `--band-*`, …) with
  a dark set and a `@media (prefers-color-scheme: light)` set; components use `var(--…)` and never a
  literal. The canvas cannot inherit CSS, so `Waveform.svelte` reads the same variables once per
  theme flip (`readPalette`, keyed on `themeVersion`, which is part of both paint keys). Native
  fields are styled in `theme.css` on purpose: without an explicit background a focused `select` or
  number box paints the platform's white widget, which is what the app looked like before. Each
  marker kind owns one hue (`--node-duck` orange, `--node-handover` yellow, `--node-muffle` blue,
  `--node-pause` red, `--node-start` green, `--node-wait` grey) and no two share one; the waveform
  bands read the same names, so a chip and its band always match.
- A silenced lane is drawn achromatic — waveform, name and meter drain of colour (`.lane.silenced`) —
  while its buttons keep full contrast, because that is where the way back is.
- A lane is reordered by dragging its `⠿` grip: the window listens for `pointermove`/`pointerup`
  while the grip is held, finds the lane under the pointer with `laneAt(…, 1, elementFromPoint)`
  (**scale 1** — pointer events are already CSS pixels, unlike Tauri's physical-pixel drop
  positions), and sends `swap_tracks` on release. Escape cancels, and the listeners come down in
  the same cleanup as the poll interval.
- The visible lane count is window state (`src/lib/lanes.ts`): the engine always has `MAX_TRACKS`
  slots, the floor is the highest lane holding audio (audio can never play with no row to reach it),
  and the count grows when a preset or an agent fills a distant lane. Nothing persists it.
- Tear window listeners down on destroy — a lane can be cleared from under a drag (an agent, a
  preset), and leftover listeners keep writing to that slot.

## Tests and completion criteria

- `npm test` is `node --test tests/*.test.ts`, with the glob spelled out on purpose: a bare directory
  argument is Node-version dependent (Node 26 globs it, Node 24 treats `tests` as a module and dies
  with MODULE_NOT_FOUND — which is how the first CI run failed).
- Pure frontend logic lives in `src/lib/*.ts` and is tested from `tests/*.test.ts` (Node's runner, no
  DOM, no bundler): `drop.ts`, `crossfade.ts`, `lanes.ts`, `fade-drag.ts`, `time.ts`. `meters.ts` is
  one clamp and has no test.
- `tests/commands.test.ts` keeps the window and the Rust command registry honest: every
  `invoke("…")` in `src/lib/api.ts` and every `#[tauri::command]` must appear in
  `generate_handler![…]`, because a missing registration only fails at runtime.
- Done means: `cargo test --workspace`, `cargo clippy --workspace --all-targets` (no warnings),
  `cargo fmt --all --check`, `npm run check`, `npm test`, `npm run build` — plus one launch through
  `./start.sh` and, for audio work, the `ambientweaver-cli tone` smoke test. The launch is the only
  step that needs a display and sound server; everything above runs headless.
- A new mixer operation needs: a state field (atomic) or a command, an engine method, a Tauri command
  (async if it decodes or opens a device), an `api.ts` entry, UI wiring, and a test unless it is pure
  atomic plumbing. To expose it to agents as well, add it to `MixerApi` too — `AppMixer` in
  `src-tauri/src/mcp.rs` and `FakeMixer` in `crates/ambientweaver-mcp/src/testing.rs` then fail to
  compile until both answer it — and map it in `tools.rs`.

## Conventions

- User-facing parameters are in dB; DSP internals are linear.
- Mark deliberate simplifications with a `shortcut:` comment naming the limit (linear resampler,
  bounded recycle ring, preset recall decoding under the engine lock). No silent TODOs.

## Publishing

The published history is **one squashed commit per release**, chosen before the first push: the dev
history (including the pre-rename `veil-*` crates) is deliberately not published. `dist/` is
gitignored and release binaries travel through GitHub Releases, never the repo.
`.github/workflows/release.yml` only runs on a `v*` tag, so the tag push
(`git push origin main v0.7.3`) is what builds the Linux bundles and the Windows zip/installers; the
workflow tests and lints before it builds, and publishes — not drafts — a release.

