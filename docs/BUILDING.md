# Building, testing and shipping

ambientWeaver is a Cargo workspace (three crates) plus a SvelteKit frontend. Everything below works
on Linux; the Windows notes are at the end.

## Prerequisites

- **Rust** ≥ 1.90 (`rustup` is the easy path). Edition 2024 alone would allow 1.85, but Tauri 2.12
  and its plugins require 1.90; `rust-version` in `Cargo.toml` says so.
- **Node** ≥ 22.18 and npm: the first release that runs the TypeScript tests without a flag (CI
  uses 24).
- **Linux system packages** (Arch names): `webkit2gtk-4.1`, `gtk3`, `libsoup3`, `librsvg`,
  `alsa-lib`, and `pipewire` (or `libpulse` / `jack` — CPAL picks whichever host is present).

Debian/Ubuntu equivalents: `libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev libasound2-dev
libpipewire-0.3-dev`.

## The loop

```sh
npm install
./start.sh                 # build if sources are newer, then launch the app in the foreground
npm run tauri dev          # or: hot-reload loop (Vite + rebuild on save)
npm run tauri build        # release bundles → target/release/bundle/
```

`./start.sh` embeds the frontend into the binary; a silent terminal means the app is running, not
hanging. `./start.sh -v` streams the build and prints a report, and the quiet log is
`$TMPDIR/ambientweaver-build.log`.

## Headless checks (no GUI)

The fastest proof the audio path works — it names the device, advances the playhead and rises in RMS:

```sh
cargo run -p ambientweaver-audio --bin ambientweaver-cli -- devices
cargo run -p ambientweaver-audio --bin ambientweaver-cli -- tone --seconds 3
```

Play a file, or crossfade two and save the result as a preset:

```sh
cargo run -p ambientweaver-audio --bin ambientweaver-cli -- play forest.ogg --loop --seconds 10
cargo run -p ambientweaver-audio --bin ambientweaver-cli -- \
  crossfade forest.ogg tavern.ogg --duration 5000 --after 2 --seconds 8 --save-preset /tmp/mix.json
```

`ambientweaver-cli --help` has the rest.

Device switching has live tests, ignored by default because they need a sound server with two
sinks. On a PipeWire desktop two virtual ones do:

```sh
pactl load-module module-null-sink sink_name=aw_test_a
pactl load-module module-null-sink sink_name=aw_test_b
cargo test --workspace -- --ignored --test-threads=1
pactl unload-module module-null-sink    # removes both again
```

They move a playing mix between the sinks and check the playhead carries on, and walk the window's
output policy through pin, unplug, replug, restart and reset.

## What "done" means

**On a clean checkout, build the frontend first.** `tauri::generate_context!` embeds `build/` at
compile time and refuses to compile if it is missing, so `cargo test`/`clippy` on a fresh clone fail
with *"the `frontendDist` configuration is set to `\"../build\"` but this path doesn't exist"* until
the frontend has been built once. One `npm run build` is enough, and CI does exactly that.

```sh
npm run build                           # required before any cargo step on a clean clone
cargo test --workspace                  # engine, MCP layer, app
cargo clippy --workspace --all-targets  # no warnings
cargo fmt --all --check
npm run check                           # svelte-check
npm test                                # frontend logic, node --test (nothing to install)
npm run build                           # the frontend bundle
```

Plus one launch through `./start.sh`, and for audio work the `tone` smoke test above. CI runs the
same list before it builds a release (see below), so a tag cannot publish something that does not
pass.

## Layout

| Path | Contents |
|---|---|
| `crates/ambientweaver-audio` | The engine: CPAL output stream, symphonia decoding, lock-free parameters, presets |
| `crates/ambientweaver-audio/src/bin/cli.rs` | `ambientweaver-cli`, the headless harness above |
| `crates/ambientweaver-mcp` | MCP protocol layer (JSON-RPC, tools, resources, path policy) and the `ambientweaver-mcp` stdio bridge |
| `src-tauri` | Thin Tauri command layer over the engine; it translates, it never mixes |
| `src/lib` | Frontend API wrapper, wire types, lane and ladder components |
| `src/routes/+page.svelte` | The mixer page: transport, lanes, crossfade, presets |
| `src/theme.css` | Every colour in the UI, light and dark |

The rules that keep the three layers apart (and the contracts the engine must never break) are in
[`../AGENTS.md`](../AGENTS.md).

## Release builds

```sh
./release.sh                     # build everything, collect it into dist/<version>/
TARGET_GLIBC=2.39 ./release.sh   # same, but refuse artifacts needing a newer glibc
```

`dist/<version>/` ends up with the AppImage, the `.deb`, the `.rpm`, the `ambientweaver-mcp` bridge,
`LICENSE`, `SHA256SUMS.txt` and a `RELEASE.txt` recording the commit, host, toolchain and the glibc
floor it measured. Send the folder, or
`tar -C dist -czf ambientweaver-<version>.tar.gz <version>`.

Bump the version in **all three** files first: `src-tauri/tauri.conf.json` (names the bundles),
`package.json`, and `Cargo.toml`'s `[workspace.package]` (what the window displays). `release.sh`
refuses to build when they disagree, and refuses stale artifacts from an earlier build.

### glibc, and the oldest base that can build this

glibc symbol versions are fixed at build time, so artifacts only run on a distro at least as new as
the build host. `release.sh` measures the floor it produced — the app binary's own, plus the
GTK/WebKit that the AppImage bundles, which is always the higher of the two.

There is a second constraint that sets the *oldest possible* build base: the engine links PipeWire,
and its Rust bindings are generated from the installed PipeWire headers, which must be **≥ 0.3.65**.
That means Debian 12 (0.3.65, glibc 2.36) or newer; Ubuntu 22.04 (0.3.48) does not compile at all —
see the CI section. So the realistic floors are:

| Build base | glibc floor | Note |
|---|---|---|
| Ubuntu 24.04 (what CI uses) | 2.39 | full PipeWire, the default |
| Debian 12 | 2.36 | oldest base that still has the headers |

To build on the older of the two, in a container:

```sh
podman run --rm -v "$PWD:/w" -w /w debian:12 bash -c '
  apt update && apt install -y build-essential curl libwebkit2gtk-4.1-dev libgtk-3-dev \
    librsvg2-dev libasound2-dev libpipewire-0.3-dev patchelf file nodejs npm
  curl -fsSL https://deb.nodesource.com/setup_22.x | bash - && apt install -y nodejs
  ./release.sh'
```

If you ever need to go below glibc 2.36, the way out is to build with the `pipewire` feature off
(`crates/ambientweaver-audio` then reaches the sound server through ALSA alone) rather than to pick an
older base.

### Artifacts

| Artifact | Run it with | Needs |
|---|---|---|
| `…amd64.AppImage` | `chmod +x` then `./…AppImage` | FUSE (`fuse2`), or `--appimage-extract-and-run`; GTK and WebKit are bundled |
| `…amd64.deb` | `sudo apt install ./…deb` | `libwebkit2gtk-4.1-0`, `libgtk-3-0` (pulled automatically) |
| `…x86_64.rpm` | `sudo dnf install ./…rpm` | `webkit2gtk4.1`, `gtk3` |
| `…_windows-x64-portable.zip` | unzip anywhere, run `ambientWeaver.exe` | WebView2 runtime, which Windows 10 (1803+) and 11 already have |
| `…_x64-setup.exe` (NSIS) | run the installer | the same, plus a Start-menu entry and an uninstaller |
| `…_x64_en-US.msi` | `msiexec /i …msi` | machine-wide installs, GPO/enterprise deployment |
| `ambientweaver-mcp` | point a stdio MCP client at it | the app running; not needed for the window |

The portable zip is the Windows download to recommend: no installer, nothing written outside its own
folder, and it carries the `ambientweaver-mcp.exe` bridge beside the app.

All of them need an audio output. The window shows its version in the header — ask for it in every
bug report.

## CI

`.github/workflows/release.yml` runs on a `v*` tag (or by hand). It tests, lints and typechecks, then
builds both platforms and drafts a GitHub release:

```sh
git tag v0.7.2 && git push origin v0.7.2
```

- Linux bundles are built on **ubuntu-24.04**, which is the *oldest* runner that can compile them:
  `libspa-sys` generates its bindings from the installed PipeWire headers, and `libspa` 0.10 needs
  PipeWire ≥ 0.3.65 (`spa_meta_region_is_valid`, `spa_meta_first`, `spa_video_info_raw.flags`).
  ubuntu-22.04 ships 0.3.48 and fails with E0425/E0560/E0609 — no `-dev` package fixes that, so an
  older runner is not an option. The resulting floor is glibc 2.39, the same as a build on this
  machine; for anything older see the container recipe above.
- Windows artifacts come from **windows-latest**: the portable zip, the NSIS `.exe` installer and the
  `.msi`. This is also the only place the Windows-only code (the TCP MCP listener) is compiled.
- Every run tests, lints and typechecks first, so a tag cannot publish something that does not pass.
  The Rust toolchain is pinned (`1.100.1`) because `clippy -D warnings` grades against it — a new
  stable must not turn a green tag red.
- The `release` job only runs when **both** platforms built, checks that the Ubuntu and Windows files
  are actually present, and then publishes a real (not draft) release with everything attached: the
  AppImage/deb/rpm, the Windows portable zip, the NSIS `.exe`, the MSI, and the MCP bridge for each.
  A missing file fails the job instead of shipping half a release.

## Building on Windows

Prerequisites: the Rust MSVC toolchain, Node ≥ 22.18, and the WebView2 runtime (present on Windows 11
and current Windows 10). Then, in PowerShell:

```powershell
npm install
npm run tauri build        # MSI and NSIS installers land in target\release\bundle\
```

- Audio goes out through WASAPI via CPAL, so no extra SDK is needed; the output picker lists whatever
  Windows reports, including VB-CABLE / VoiceMeeter endpoints.
- There is no Unix socket, so the MCP listener binds loopback TCP (`127.0.0.1:7654`,
  `AMBIENTWEAVER_MCP_TCP` to move it) and the bridge connects there. See [`MCP.md`](MCP.md).
- An agent may only load files under `%USERPROFILE%`, widened with `AMBIENTWEAVER_MCP_ROOTS`
  (`;`-separated).
- `start.sh` and `release.sh` are bash helpers for Linux; on Windows use the `npm run tauri` commands
  above, or let CI build both platforms.

## Troubleshooting

| Symptom | Try |
|---|---|
| No window on a Wayland session | `GDK_BACKEND=wayland ./start.sh` |
| Window appears but stays blank or frozen | `WEBKIT_DISABLE_DMABUF_RENDERER=1 ./start.sh` |
| No audio device listed | `cargo run -p ambientweaver-audio --bin ambientweaver-cli -- devices`; check PipeWire/PulseAudio is running |
| Sandboxed or container shell | Point `CARGO_HOME`/npm caches at writable paths, set `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME` when `$HOME` is read-only, and set `XDG_RUNTIME_DIR` (the MCP socket needs a private directory, so `/tmp` is refused) |
| A standalone binary says "Could not connect to localhost" | It was built without the `custom-protocol` feature, so it loads the dev server instead of the embedded frontend — rebuild with `./start.sh` or `npm run tauri build` |
| The MCP client cannot connect | The app must be running; check the listener sentence beside the device name in the header, and [`MCP.md`](MCP.md) |
