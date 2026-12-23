//! Thin Tauri layer: every command validates its inputs, touches the engine's atomics, and
//! returns a snapshot. The audio engine stays the single source of truth — the frontend holds
//! no authoritative mixer state.

mod diagnostics;
mod expose;
mod mcp;
mod output;
mod playlist;
mod update;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use ambientweaver_audio::{
    DeviceInfo, DeviceMonitor, Engine, EngineConfig, FadeCurve, MAX_SESSION_BYTES, MAX_TRACKS,
    MarkerSpec, MixerView, OutputDevices, OutputStatus, PinnedOutput, Preset, TrackAudio,
    decode_file, list_output_devices,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

/// 512 frames ≈ 11 ms at 48 kHz, inside the plan's 256–512 frame target.
const BUFFER_FRAMES: u32 = 512;
/// Windows gets one size more, on purpose.
///
/// Its sound path is WASAPI shared mode, which has a ~10 ms period of its own, and the streaming
/// setup people actually use there is a virtual cable (VB-Cable, VoiceMeeter) that adds its buffering
/// on top. 512 frames is the size that drops out on those; 1024 is the smallest block that did not,
/// and the extra ~11 ms is inaudible for ambience. Linux (PipeWire/ALSA) runs 512 happily, and its
/// mix can end up in a monitored voice path where every millisecond of our own latency is felt.
const WINDOWS_BUFFER_FRAMES: u32 = 1024;
/// Env override for that block size. A virtual cable, a Bluetooth headset or a busy Windows audio
/// service can need a longer block than the device reports as its default; without this the only
/// cure for crackle was a rebuild.
const BUFFER_FRAMES_ENV: &str = "AMBIENTWEAVER_BUFFER_FRAMES";

/// The block size to ask for when the environment says nothing.
fn default_buffer_frames() -> u32 {
    if cfg!(target_os = "windows") {
        WINDOWS_BUFFER_FRAMES
    } else {
        BUFFER_FRAMES
    }
}

/// The block size to open with: the default, unless the environment asks for another within
/// reason. Out of range is clamped rather than refused — a bigger block only costs latency, and a
/// glide that crackles is not worth honouring to the frame.
fn buffer_frames() -> u32 {
    match std::env::var(BUFFER_FRAMES_ENV) {
        Ok(text) => match text.trim().parse::<u32>() {
            Ok(frames) => {
                let clamped = frames.clamp(64, 8192);
                if clamped != frames {
                    eprintln!(
                        "ambientWeaver: {BUFFER_FRAMES_ENV}={frames} is outside 64…8192, using {clamped}"
                    );
                }
                clamped
            }
            Err(_) => {
                let fallback = default_buffer_frames();
                eprintln!(
                    "ambientWeaver: {BUFFER_FRAMES_ENV}={text:?} is not a number, using {fallback}"
                );
                fallback
            }
        },
        Err(_) => default_buffer_frames(),
    }
}
/// Event the window listens to for device changes, so the picker updates without polling.
const OUTPUT_EVENT: &str = "output-changed";
/// Event the window listens to when the update check comes back with good news. The check usually
/// finishes after the window has already drawn, so the badge arrives by event rather than by poll.
const UPDATE_EVENT: &str = "update-available";

/// Shared with the Tauri command handlers and the MCP listener thread.
type SharedState = Arc<AppState>;

struct AppState {
    /// The engine and the reason it is missing, behind one lock so a re-open cannot race.
    audio: Mutex<Audio>,
    /// The output choice and the devices on offer. Always locked *before* `audio` when both are
    /// needed, never while `audio` is held, so a device change and a command cannot deadlock.
    output: Mutex<Outputs>,
    /// One sentence about the MCP listener: where it listens, or why it does not.
    mcp: Mutex<String>,
    /// The two expose switches. Locked *before* `output` when both are needed, never the other way
    /// round, so a switch and a device change cannot deadlock.
    expose: Mutex<Expose>,
    /// The newer release, once the startup check has found one. `None` covers "still checking",
    /// "up to date" and "the check failed" — the window has nothing useful to do with the difference.
    update: Mutex<Option<update::UpdateInfo>>,
    /// The running app, once the window exists, so device changes can be pushed to it.
    app: OnceLock<AppHandle>,
    /// Reports device changes for the life of the app.
    monitor: OnceLock<DeviceMonitor>,
}

#[derive(Default)]
struct Outputs {
    /// The device the user chose, or `None` to follow the system default. Saved between runs.
    pinned: Option<PinnedOutput>,
    /// The latest device report; `None` until the monitor's first one.
    devices: Option<OutputDevices>,
    /// What the stream is open on: `Some(None)` is the system default, `None` is no stream.
    open: Option<Option<String>>,
}

/// What the two expose switches are doing.
struct Expose {
    /// Whether this build and this sound server can do it at all, and why not when they cannot.
    probe: expose::ExposeStatus,
    /// The mix is playing into the virtual device rather than the speakers.
    output: bool,
    /// The device the mix played on before it was sent there, to put back when it is switched off.
    previous_pin: Option<PinnedOutput>,
}

impl Expose {
    fn new() -> Self {
        Self {
            probe: expose::probe(),
            output: false,
            previous_pin: None,
        }
    }
}

#[derive(Default)]
struct Audio {
    /// `None` when the device could not be opened; `error` then says why and the UI shows it.
    engine: Option<Engine>,
    error: Option<String>,
}

impl AppState {
    fn open() -> Self {
        let state = Self {
            audio: Mutex::new(Audio::default()),
            output: Mutex::new(Outputs {
                pinned: output::load_pinned(),
                ..Outputs::default()
            }),
            expose: Mutex::new(Expose::new()),
            update: Mutex::new(None),
            mcp: Mutex::new("not started".to_owned()),
            app: OnceLock::new(),
            monitor: OnceLock::new(),
        };
        if let Err(err) = state.reconcile(true) {
            eprintln!("ambientWeaver: audio unavailable: {err}");
        }
        state
    }

    /// What the expose switches should show right now.
    ///
    /// One `pactl` listing, which is why this rides on `audio_status` (read on mount and on device
    /// changes) and never on the polled view.
    fn expose_status(&self) -> expose::ExposeStatus {
        let Ok(state) = self.expose.lock() else {
            return expose::ExposeStatus::unsupported("the expose state is locked");
        };
        let mut status = expose::status(&state.probe);
        if status.available {
            // A sound server that restarted took the modules with it: reporting the switch as on
            // would be a lie about where the mix is playing.
            status.output = state.output && expose::sink_exists();
        }
        status
    }

    /// Turn one of the two switches on or off. Blocking (`pactl` and a device open), so the command
    /// that calls it is async.
    fn set_exposed(&self, kind: expose::Exposed, on: bool) -> Result<expose::ExposeStatus, String> {
        let mut state = self
            .expose
            .lock()
            .map_err(|_| "expose lock poisoned".to_owned())?;
        if !state.probe.available {
            return Err(state
                .probe
                .reason
                .clone()
                .unwrap_or_else(|| "this build cannot publish audio devices".to_owned()));
        }
        match kind {
            expose::Exposed::Microphone => {
                if on {
                    expose::ensure_microphone()?;
                } else {
                    // The sink stays while the mix is playing into it.
                    expose::remove(true, !state.output)?;
                }
            }
            expose::Exposed::Output => {
                if on {
                    let id = expose::ensure_sink()?;
                    // The new sink is not in the cached device list yet, and `target` would fall
                    // back to the system default for a device it has not seen.
                    let devices = list_output_devices().ok();
                    let mut outputs = self
                        .output
                        .lock()
                        .map_err(|_| "output lock poisoned".to_owned())?;
                    if devices.is_some() {
                        outputs.devices = devices;
                    }
                    if !state.output {
                        state.previous_pin = outputs.pinned.clone();
                    }
                    outputs.pinned = Some(PinnedOutput {
                        id,
                        name: expose::SINK_LABEL.to_owned(),
                    });
                    let moved = self.reconcile_locked(&mut outputs, true);
                    drop(outputs);
                    self.notify_output();
                    moved?;
                    state.output = true;
                } else {
                    let microphone = expose::status(&state.probe).microphone;
                    expose::remove(false, !microphone)?;
                    // Back where the mix was, unless the user has since chosen a device themselves.
                    let previous = state.previous_pin.take();
                    let mut outputs = self
                        .output
                        .lock()
                        .map_err(|_| "output lock poisoned".to_owned())?;
                    outputs.pinned = previous;
                    let moved = self.reconcile_locked(&mut outputs, true);
                    drop(outputs);
                    self.notify_output();
                    moved?;
                    state.output = false;
                }
            }
        }
        let mut status = expose::status(&state.probe);
        status.output = state.output;
        Ok(status)
    }

    /// Choose which microphone is played into the virtual device, or `None` for the mix alone.
    fn set_voice(&self, name: Option<String>) -> Result<expose::ExposeStatus, String> {
        let state = self
            .expose
            .lock()
            .map_err(|_| "expose lock poisoned".to_owned())?;
        if !state.probe.available {
            return Err(state
                .probe
                .reason
                .clone()
                .unwrap_or_else(|| "this build cannot publish audio devices".to_owned()));
        }
        expose::set_mix_source(name.as_deref())?;
        let mut status = expose::status(&state.probe);
        status.output = state.output;
        Ok(status)
    }

    /// Bring the stream in line with the choice and what is connected: the pinned device while it
    /// is there, the system default otherwise. `force` reopens even when nothing changed — the
    /// window's retry after a device error.
    fn reconcile(&self, force: bool) -> Result<Vec<String>, String> {
        let mut outputs = self
            .output
            .lock()
            .map_err(|_| "output lock poisoned".to_owned())?;
        let result = self.reconcile_locked(&mut outputs, force);
        drop(outputs);
        self.notify_output();
        result
    }

    fn reconcile_locked(&self, outputs: &mut Outputs, force: bool) -> Result<Vec<String>, String> {
        let target = output::target(outputs.pinned.as_ref(), outputs.devices.as_ref());
        // A stream that reported its device gone is reopened even when the choice still matches:
        // the sound server restarted under the system default, say. Otherwise "Retry audio"
        // would be the only way back.
        let failing = self
            .audio
            .lock()
            .map(|audio| {
                audio
                    .engine
                    .as_ref()
                    .is_some_and(|engine| engine.stream_errors() > 0)
            })
            .unwrap_or(false);
        if !force && !failing && outputs.open.as_ref() == Some(&target) {
            return Ok(Vec::new());
        }
        match self.open_on(outputs, target.clone()) {
            Err(err) if target.is_some() => {
                // The chosen device is listed but will not open (busy, half-plugged). Keep the
                // choice, play on the default meanwhile; the next device report tries again.
                eprintln!(
                    "ambientWeaver: cannot open {target:?} ({err}); using the system default"
                );
                self.open_on(outputs, None)
            }
            result => result,
        }
    }

    /// Move the mix to `target` (`None` = system default), or start the engine there.
    fn open_on(
        &self,
        outputs: &mut Outputs,
        target: Option<String>,
    ) -> Result<Vec<String>, String> {
        let config = EngineConfig {
            device: target.clone(),
            buffer_frames: Some(buffer_frames()),
        };
        let mut guard = self
            .audio
            .lock()
            .map_err(|_| "audio engine lock poisoned".to_owned())?;
        let result = if guard.engine.is_some() {
            // Never a rebuild: the engine hands its mixer to the new stream, so every lane keeps
            // its audio and playhead.
            guard
                .engine
                .as_mut()
                .map(|engine| engine.switch_output(&config))
                .expect("checked above")
                .map_err(|err| err.to_string())
        } else {
            Engine::new(config)
                .map(|engine| {
                    guard.engine = Some(engine);
                    Vec::new()
                })
                .map_err(|err| err.to_string())
        };
        match &result {
            Ok(warnings) => {
                guard.error = None;
                outputs.open = Some(target);
                for warning in warnings {
                    eprintln!("ambientWeaver: switching output: {warning}");
                }
            }
            Err(err) => {
                guard.error = Some(err.clone());
                outputs.open = None;
            }
        }
        result
    }

    /// Pin a device (by id, label or name) or, with `None`, go back to the system default and
    /// forget the saved choice.
    fn set_output(&self, requested: Option<String>) -> Result<Vec<String>, String> {
        let mut outputs = self
            .output
            .lock()
            .map_err(|_| "output lock poisoned".to_owned())?;
        let pinned = match requested {
            None => None,
            Some(requested) => Some(
                output::resolve(&requested, outputs.devices.as_ref())
                    .ok_or_else(|| format!("no connected output device {requested:?}"))?,
            ),
        };
        let mut warnings = Vec::new();
        if let Err(err) = output::save_pinned(pinned.as_ref()) {
            // The switch still happens; it just will not survive a restart.
            eprintln!("ambientWeaver: {err}");
            warnings.push(err);
        }
        outputs.pinned = pinned;
        let result = self.reconcile_locked(&mut outputs, false);
        drop(outputs);
        self.notify_output();
        result.map(|mut more| {
            warnings.append(&mut more);
            warnings
        })
    }

    /// A new device report from the monitor: follow it, and tell the window.
    fn on_devices(&self, devices: OutputDevices) {
        let Ok(mut outputs) = self.output.lock() else {
            return;
        };
        outputs.devices = Some(devices);
        let result = self.reconcile_locked(&mut outputs, false);
        drop(outputs);
        self.notify_output();
        if let Err(err) = result {
            eprintln!("ambientWeaver: following a device change: {err}");
        }
    }

    fn output_status(&self) -> OutputStatus {
        let Ok(outputs) = self.output.lock() else {
            return OutputStatus::default();
        };
        let pinned_connected = outputs.pinned.as_ref().is_some_and(|pinned| {
            match outputs.devices.as_ref() {
                Some(devices) => devices.contains(&pinned.id),
                // Before the first report, the pin counts as connected if it opened.
                None => outputs.open.as_ref() == Some(&Some(pinned.id.clone())),
            }
        });
        OutputStatus {
            devices: outputs
                .devices
                .as_ref()
                .map(|devices| devices.devices.clone())
                .unwrap_or_default(),
            default_id: outputs
                .devices
                .as_ref()
                .and_then(|devices| devices.default_id.clone()),
            pinned: outputs.pinned.clone(),
            pinned_connected,
            active: outputs.open.clone().flatten(),
            streaming: outputs.open.is_some(),
        }
    }

    fn notify_output(&self) {
        if let Some(app) = self.app.get() {
            let _ = app.emit(OUTPUT_EVENT, self.output_status());
        }
    }

    fn with_engine<T>(
        &self,
        action: impl FnOnce(&mut Engine) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self
            .audio
            .lock()
            .map_err(|_| "audio engine lock poisoned".to_owned())?;
        let Audio { engine, error } = &mut *guard;
        let engine = engine.as_mut().ok_or_else(|| {
            error
                .clone()
                .unwrap_or_else(|| "audio engine is not running".to_owned())
        })?;
        action(engine)
    }

    fn set_mcp(&self, message: impl Into<String>) {
        if let Ok(mut status) = self.mcp.lock() {
            *status = message.into();
        }
    }

    fn mcp(&self) -> String {
        self.mcp
            .lock()
            .map(|status| status.clone())
            .unwrap_or_default()
    }

    fn status(&self) -> AudioStatus {
        match self.audio.lock() {
            Ok(guard) => AudioStatus {
                version: env!("CARGO_PKG_VERSION"),
                running: guard
                    .engine
                    .as_ref()
                    .is_some_and(|engine| engine.is_streaming()),
                error: guard.error.clone(),
                device: guard
                    .engine
                    .as_ref()
                    .map(|engine| engine.device_info().clone()),
                mcp: self.mcp(),
                expose: self.expose_status(),
                update: self.update(),
            },
            Err(_) => AudioStatus {
                version: env!("CARGO_PKG_VERSION"),
                running: false,
                error: Some("audio engine lock poisoned".to_owned()),
                device: None,
                mcp: self.mcp(),
                expose: self.expose_status(),
                update: self.update(),
            },
        }
    }

    /// The bug-report snapshot: what the window's diagnostics panel shows and copies.
    fn diagnostics(&self) -> diagnostics::Diagnostics {
        let status = self.status();
        let device = status.device.clone();
        let env = [
            "AMBIENTWEAVER_MCP",
            "AMBIENTWEAVER_MCP_SOCKET",
            "AMBIENTWEAVER_MCP_TCP",
            "AMBIENTWEAVER_MCP_ROOTS",
            "AMBIENTWEAVER_BUFFER_FRAMES",
            "AMBIENTWEAVER_CONFIG_DIR",
        ]
        .into_iter()
        .map(|name| diagnostics::Setting::of(name, std::env::var(name).ok()))
        .collect();
        let paths = vec![
            diagnostics::Setting::of(
                "config",
                output::settings_path().map(|path| path.display().to_string()),
            ),
            diagnostics::Setting::of(
                "socket",
                ambientweaver_mcp::default_socket_path()
                    .map(|path| path.display().to_string())
                    .or_else(|| std::env::var("AMBIENTWEAVER_MCP_TCP").ok()),
            ),
        ];
        diagnostics::Diagnostics {
            version: env!("CARGO_PKG_VERSION"),
            text: String::new(),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            glibc: diagnostics::glibc_version(),
            device: device.as_ref().map(|info| info.name.clone()),
            sample_rate: device.as_ref().map(|info| info.sample_rate),
            channels: device.as_ref().map(|info| info.channels),
            buffer_frames: device
                .as_ref()
                .and_then(|info| info.buffer_frames.map(|frames| format!("{frames} frames"))),
            stream_errors: self
                .audio
                .lock()
                .ok()
                .and_then(|audio| audio.engine.as_ref().map(|engine| engine.stream_errors()))
                .unwrap_or(0) as u64,
            mcp: status.mcp,
            env,
            paths,
        }
        .into_report()
    }

    /// The newer release found at startup, if any. Never blocks: the answer is already there.
    fn update(&self) -> Option<update::UpdateInfo> {
        self.update.lock().ok().and_then(|found| found.clone())
    }

    /// Run the update check once, on its own thread, and tell the window when it finds something.
    ///
    /// Spawned rather than awaited: startup must never wait on a network, and the answer is a badge
    /// that can appear a moment later. Failure is silence — `update::check` already says so.
    fn spawn_update_check(self: &Arc<Self>) {
        let state = Arc::clone(self);
        std::thread::spawn(move || {
            let Some(found) = update::check(env!("CARGO_PKG_VERSION")) else {
                return;
            };
            if let Ok(mut slot) = state.update.lock() {
                *slot = Some(found.clone());
            }
            // The window may not exist yet; if it does not, it reads the answer with its first
            // `audio_status` instead.
            if let Some(app) = state.app.get() {
                let _ = app.emit(UPDATE_EVENT, found);
            }
        });
    }
}

#[derive(Serialize)]
struct AudioStatus {
    /// The build a beta tester is running, so a bug report can name one version.
    version: &'static str,
    running: bool,
    error: Option<String>,
    device: Option<DeviceInfo>,
    /// What the MCP listener is doing, so the window can explain an agent that cannot connect.
    mcp: String,
    /// The two expose switches: whether this system can publish devices, and which are on.
    expose: expose::ExposeStatus,
    /// A newer release than this build, when the startup check found one.
    update: Option<update::UpdateInfo>,
}

fn with_engine<T>(
    state: &AppState,
    action: impl FnOnce(&mut Engine) -> Result<T, String>,
) -> Result<T, String> {
    state.with_engine(action)
}

fn check_slot(slot: usize) -> Result<(), String> {
    if slot < MAX_TRACKS {
        Ok(())
    } else {
        Err(format!(
            "track slot {slot} is out of range (0..{MAX_TRACKS})"
        ))
    }
}

/// The header's snapshot: build, device, MCP sentence, expose switches, update badge.
///
/// Off the main thread: the expose switches are read from `pactl`, so a sound server that is slow
/// to answer must not freeze the window while the header refreshes.
#[tauri::command(async)]
async fn audio_status(state: State<'_, SharedState>) -> Result<AudioStatus, String> {
    Ok(state.status())
}

/// Reopen the output stream, e.g. after the device failed or the sound server restarted. The mix
/// is handed to the new stream, so nothing on the lanes is lost.
/// Off the main thread: opening a device can block while the audio server wakes up.
#[tauri::command(async)]
fn reopen_audio(state: State<'_, SharedState>) -> Result<(), String> {
    state.reconcile(true).map(|_| ())
}

/// Everything a bug report needs, as one report: build, device, error count, MCP sentence, the
/// `AMBIENTWEAVER_*` settings that are set, and the paths the app resolved.
///
/// Off the main thread: no device is opened, but the expose sentence in the report comes from
/// `pactl`, and a sound server slow to answer must not freeze the window.
#[tauri::command(async)]
async fn diagnostics(state: State<'_, SharedState>) -> Result<diagnostics::Diagnostics, String> {
    // `Result` because an async command cannot take a reference without one; it has no failure of
    // its own to report.
    Ok(state.diagnostics())
}

/// Open the release page in the system browser.
///
/// The URL came from the network, so it is checked again here rather than trusted: it must be a
/// release page of this project, which rules out `file://`, a `--flag` dressed up as a path, and
/// somebody else's site. Nothing else about the badge needs a browser.
#[tauri::command(async)]
fn open_release(url: String) -> Result<(), String> {
    const PREFIX: &str = "https://github.com/rzamidor/ambientWeaver/releases/";
    if !url.starts_with(PREFIX) {
        return Err(format!(
            "refusing to open {url:?}: not a release page of this project"
        ));
    }
    // Each platform's own "open this with the default handler", with the URL as one argument so no
    // shell ever sees it.
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "windows") {
        ("rundll32.exe", vec!["url.dll,FileProtocolHandler", &url])
    } else if cfg!(target_os = "macos") {
        ("open", vec![&url])
    } else {
        ("xdg-open", vec![&url])
    };
    std::process::Command::new(program)
        .args(args)
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("cannot open a browser: {err}"))
}

/// Turn the virtual output device or the virtual microphone on or off.
/// Off the main thread: it runs `pactl` and reopens the output stream on the new device.
#[tauri::command(async)]
fn set_exposed(
    state: State<'_, SharedState>,
    kind: expose::Exposed,
    on: bool,
) -> Result<expose::ExposeStatus, String> {
    state.set_exposed(kind, on)
}

/// Choose the microphone that is mixed into the virtual microphone, or none.
/// Off the main thread: it runs `pactl` twice and may create the virtual device.
#[tauri::command(async)]
fn set_voice(
    state: State<'_, SharedState>,
    source: Option<String>,
) -> Result<expose::ExposeStatus, String> {
    state.set_voice(source)
}

/// The devices on offer, the saved choice, and where the mix is playing.
#[tauri::command(async)]
fn output_status(state: State<'_, SharedState>) -> OutputStatus {
    state.output_status()
}

/// The outcome of a device change: where things stand, and anything worth telling the user (the
/// choice could not be saved, a lane had to be dropped).
#[derive(Serialize)]
struct OutputChange {
    status: OutputStatus,
    warnings: Vec<String>,
}

/// Pin an output device by id (null = follow the system default and forget the saved choice).
///
/// Off the main thread: it opens a device. The mix moves without being rebuilt.
#[tauri::command(async)]
fn select_output_device(
    state: State<'_, SharedState>,
    device: Option<String>,
) -> Result<OutputChange, String> {
    let warnings = state.set_output(device)?;
    Ok(OutputChange {
        status: state.output_status(),
        warnings,
    })
}

#[tauri::command]
fn mixer_view(state: State<'_, SharedState>) -> Result<MixerView, String> {
    with_engine(&state, |engine| Ok(engine.view()))
}

/// Waveform envelope for a lane, fetched once per load rather than polled with the view.
#[tauri::command]
fn track_peaks(state: State<'_, SharedState>, slot: usize) -> Result<Option<Vec<f32>>, String> {
    with_engine(&state, |engine| {
        Ok(engine
            .peaks(slot)
            .map_err(|err| err.to_string())?
            .map(|peaks| peaks.to_vec()))
    })
}

#[tauri::command]
fn set_master_gain(state: State<'_, SharedState>, gain_db: f32) -> Result<(), String> {
    with_engine(&state, |engine| {
        engine.set_master_gain_db(gain_db);
        Ok(())
    })
}

#[tauri::command]
fn set_playing(state: State<'_, SharedState>, playing: bool) -> Result<(), String> {
    with_engine(&state, |engine| {
        engine.set_playing(playing);
        Ok(())
    })
}

/// Shape knob for the custom curve (0 = quick, 0.5 = linear, 1 = slow).
#[tauri::command]
fn set_track_curve_amount(
    state: State<'_, SharedState>,
    slot: usize,
    amount: f32,
) -> Result<(), String> {
    with_engine(&state, |engine| {
        engine
            .set_track_curve_amount(slot, amount)
            .map_err(|err| err.to_string())
    })
}

/// Replace a lane's marker chain (duck, handover, muffle) in one write.
///
/// The chain is where `AND` / `THEN` / `WAIT FOR` live: the engine resolves it into absolute
/// milliseconds here, so the audio thread only ever sees positions.
#[tauri::command]
fn set_track_markers(
    state: State<'_, SharedState>,
    slot: usize,
    markers: Vec<MarkerSpec>,
) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine
            .set_markers(slot, markers)
            .map_err(|err| err.to_string())
    })
}

/// Move a lane's playhead; returns where it actually landed (clamped to the clip).
#[tauri::command]
fn set_track_position(
    state: State<'_, SharedState>,
    slot: usize,
    seconds: f64,
) -> Result<f64, String> {
    with_engine(&state, |engine| {
        engine
            .seek_track(slot, seconds)
            .map_err(|err| err.to_string())
    })
}

/// Start or stop one lane. Loading a file leaves its lane paused.
#[tauri::command]
fn set_track_playing(
    state: State<'_, SharedState>,
    slot: usize,
    playing: bool,
) -> Result<(), String> {
    with_engine(&state, |engine| {
        engine
            .set_track_playing(slot, playing)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn set_track_gain(state: State<'_, SharedState>, slot: usize, gain_db: f32) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine
            .set_track_gain_db(slot, gain_db)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn set_track_curve(
    state: State<'_, SharedState>,
    slot: usize,
    curve: FadeCurve,
) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine
            .set_track_curve(slot, curve)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn set_track_fade_times(
    state: State<'_, SharedState>,
    slot: usize,
    fade_in_ms: f32,
    fade_out_ms: f32,
) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine
            .set_track_fades(slot, fade_in_ms, fade_out_ms)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn set_track_loop(state: State<'_, SharedState>, slot: usize, enabled: bool) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine
            .set_track_loop(slot, enabled)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn set_track_silenced(
    state: State<'_, SharedState>,
    slot: usize,
    silenced: bool,
) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine
            .set_track_silenced(slot, silenced)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn restart_track(state: State<'_, SharedState>, slot: usize) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine.restart_track(slot).map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn crossfade_tracks(
    state: State<'_, SharedState>,
    from: usize,
    to: usize,
    duration_ms: f32,
) -> Result<(), String> {
    check_slot(from)?;
    check_slot(to)?;
    with_engine(&state, |engine| {
        engine
            .crossfade(from, to, duration_ms)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
/// Decode first, then take the engine lock only to install the clip.
///
/// A multi-second decode inside the lock would freeze the meters and stall MCP calls, because
/// both need the same mutex.
fn load_into(state: &AppState, slot: usize, path: &Path) -> Result<(), String> {
    check_slot(slot)?;
    let audio = ambientweaver_audio::decode_file(path)
        .map_err(|err| err.to_string())?
        .into();
    state.with_engine(|engine| {
        engine
            .load_decoded(slot, path, audio)
            .map_err(|err| err.to_string())
    })
}

/// Off the main thread: a long clip takes seconds to decode, and the window must keep painting.
#[tauri::command(async)]
fn load_track(state: State<'_, SharedState>, slot: usize, path: String) -> Result<(), String> {
    load_into(&state, slot, Path::new(&path))
}

/// Point a lane at a folder, or clear it with `null`. Loads the first entry and leaves it paused.
/// Off the main thread: that first entry is a full decode.
#[tauri::command(async)]
fn set_track_playlist(
    state: State<'_, SharedState>,
    slot: usize,
    folder: Option<String>,
) -> Result<playlist::PlaylistView, String> {
    check_slot(slot)?;
    playlist::set_folder(&state, slot, folder)
}

/// The lane's folder, its entries and which one is loaded. Not part of the 10 Hz poll: a folder
/// can hold hundreds of names.
#[tauri::command]
fn track_playlist(
    state: State<'_, SharedState>,
    slot: usize,
) -> Result<playlist::PlaylistView, String> {
    check_slot(slot)?;
    playlist::PlaylistView::of(&state, slot)
}

/// Load one entry of the lane's playlist now.
#[tauri::command(async)]
fn play_track_playlist_entry(
    state: State<'_, SharedState>,
    slot: usize,
    index: usize,
) -> Result<playlist::PlaylistView, String> {
    check_slot(slot)?;
    playlist::play_entry(&state, slot, index)
}

/// Whether an advance starts the clip it loads.
#[tauri::command]
fn set_track_autoplay(
    state: State<'_, SharedState>,
    slot: usize,
    autoplay: bool,
) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine
            .set_autoplay(slot, autoplay)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
fn clear_track(state: State<'_, SharedState>, slot: usize) -> Result<(), String> {
    check_slot(slot)?;
    with_engine(&state, |engine| {
        engine.clear_track(slot).map_err(|err| err.to_string())
    })
}

/// Trade two lanes. No allocation and no decoding, so the main thread is fine here; the audio
/// thread does the move at a block boundary, which is what keeps the music continuous.
#[tauri::command]
fn swap_tracks(state: State<'_, SharedState>, a: usize, b: usize) -> Result<(), String> {
    check_slot(a)?;
    check_slot(b)?;
    with_engine(&state, |engine| {
        engine.swap_tracks(a, b).map_err(|err| err.to_string())
    })
}

/// Off the main thread: it takes the engine lock and writes a file, and a preset saved to a slow
/// folder must not freeze the window or the poll behind it.
#[tauri::command(async)]
fn save_preset(state: State<'_, SharedState>, path: String) -> Result<(), String> {
    with_engine(&state, |engine| {
        engine
            .save_preset(Path::new(&path))
            .map_err(|err| err.to_string())
    })
}

/// Apply a preset; returns the non-fatal problems (e.g. files that no longer exist).
///
/// Everything slow happens *before* the engine lock: reading the file and decoding one clip per
/// lane. The lock is then held only to publish parameters and queue the loads, so the window's poll
/// (a main-thread command) and any agent call never wait for a decode.
#[tauri::command(async)]
fn load_preset(state: State<'_, SharedState>, path: String) -> Result<Vec<String>, String> {
    let json = std::fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let preset: Preset = serde_json::from_str(&json).map_err(|err| err.to_string())?;

    let mut decoded: Vec<(usize, PathBuf, TrackAudio)> = Vec::new();
    let mut decoded_bytes = 0usize;
    for doc in &preset.tracks {
        let Some(file) = &doc.file else { continue };
        let clip = PathBuf::from(file);
        // Missing or unreadable files are left to the engine, which reports them as warnings.
        let Ok(audio) = decode_file(&clip) else {
            continue;
        };
        let audio: TrackAudio = audio.into();
        decoded_bytes += audio.samples.len() * std::mem::size_of::<f32>();
        if decoded_bytes > MAX_SESSION_BYTES {
            // The session budget would refuse the rest anyway; stop spending memory on it.
            break;
        }
        decoded.push((doc.slot, clip, audio));
    }

    with_engine(&state, |engine| {
        engine
            .apply_preset_decoded(&preset, decoded)
            .map_err(|err| err.to_string())
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let started = std::time::Instant::now();
    let state: SharedState = Arc::new(AppState::open());
    // The block size belongs in the line: a bug report about crackle starts with "what did it
    // actually ask the device for", and the window only shows it once the webview is up.
    eprintln!(
        "ambientWeaver: audio engine ready after {} ms ({})",
        started.elapsed().as_millis(),
        state
            .status()
            .device
            .map(|device| format!(
                "{} Hz, {} ch, {} frames",
                device.sample_rate,
                device.channels,
                device
                    .buffer_frames
                    .map_or_else(|| "device default".to_owned(), |frames| frames.to_string())
            ))
            .unwrap_or_else(|| "no output device".to_owned())
    );

    mcp::spawn(Arc::clone(&state));
    playlist::spawn(Arc::clone(&state));
    // One request, on its own thread: never part of the time to a usable window.
    state.spawn_update_check();

    // Startup markers: if the window never appears, these say which stage stalled.
    let window_stage = started;
    let setup_state = Arc::clone(&state);
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .setup(move |app| {
            let _ = setup_state.app.set(app.handle().clone());
            // From here on device changes reach the engine and the window. Started after the
            // window so its first report has somewhere to go.
            let monitor_state = Arc::clone(&setup_state);
            match DeviceMonitor::spawn(move |devices| monitor_state.on_devices(devices)) {
                Ok(monitor) => {
                    let _ = setup_state.monitor.set(monitor);
                }
                Err(err) => eprintln!("ambientWeaver: no device monitor: {err}"),
            }
            eprintln!(
                "ambientWeaver: window ready after {} ms",
                window_stage.elapsed().as_millis()
            );
            Ok(())
        })
        .on_page_load(|_, payload| {
            eprintln!(
                "ambientWeaver: webview {:?} {}",
                payload.event(),
                payload.url()
            )
        })
        .invoke_handler(tauri::generate_handler![
            audio_status,
            reopen_audio,
            output_status,
            select_output_device,
            set_exposed,
            set_voice,
            open_release,
            diagnostics,
            mixer_view,
            track_peaks,
            set_master_gain,
            set_playing,
            set_track_markers,
            set_track_position,
            set_track_playing,
            set_track_gain,
            set_track_curve,
            set_track_curve_amount,
            set_track_fade_times,
            set_track_loop,
            set_track_silenced,
            restart_track,
            crossfade_tracks,
            load_track,
            set_track_playlist,
            track_playlist,
            play_track_playlist_entry,
            set_track_autoplay,
            clear_track,
            swap_tracks,
            save_preset,
            load_preset,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
#[cfg(test)]
mod tests {
    use super::{AppState, BUFFER_FRAMES, WINDOWS_BUFFER_FRAMES, default_buffer_frames};
    use ambientweaver_audio::list_output_devices;

    #[test]
    fn the_diagnostics_panel_reads_the_real_environment() {
        // Assembled from the same code the window calls, with nothing mocked: this is what the
        // copy button puts on the clipboard.
        let state = AppState::open();
        let report = state.diagnostics();
        println!("{}\n---\n{}", report.text, report.lines().len());
        assert!(report.text.starts_with("ambientWeaver "), "{}", report.text);
        assert!(report.text.contains("device "), "{}", report.text);
        assert!(
            report.text.contains("path        config="),
            "{}",
            report.text
        );
        // Six AMBIENTWEAVER_* settings are always listed, set or not.
        assert_eq!(report.env.len(), 6, "{:?}", report.env);
    }

    #[test]
    fn each_platform_gets_the_block_size_it_can_live_with() {
        // Windows pays for its shared-mode period and its virtual cables with one size more; a
        // machine that can do 512 keeps the smaller block, because every millisecond here is
        // latency in a monitored voice path.
        if cfg!(target_os = "windows") {
            assert_eq!(default_buffer_frames(), WINDOWS_BUFFER_FRAMES);
        } else {
            assert_eq!(default_buffer_frames(), BUFFER_FRAMES);
        }
        assert!(default_buffer_frames() >= 64 && default_buffer_frames() <= 8192);
    }

    /// The whole output policy on real streams: pin, unplug, replug, reset.
    ///
    /// Needs a sound server with two or more sinks (see the audio crate's `tests/output_switch.rs`
    /// for two virtual ones). The unplug is simulated by a device report without the pinned sink;
    /// the streams it moves between are real.
    #[test]
    #[ignore = "needs a running sound server with two or more sinks"]
    fn a_pinned_device_hands_over_to_the_default_while_unplugged_and_comes_back() {
        let _env = crate::output::TEST_ENV
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("aw-output-{}", std::process::id()));
        // SAFETY: every test that touches the variable holds `TEST_ENV`.
        unsafe { std::env::set_var("AMBIENTWEAVER_CONFIG_DIR", &dir) };

        let state = AppState::open();
        let listed = list_output_devices().expect("device list");
        assert!(listed.devices.len() >= 2, "needs two sinks");
        state.on_devices(listed.clone());
        let status = state.output_status();
        assert!(status.streaming);
        assert_eq!(status.active, None, "a fresh start follows the default");

        let chosen = listed.devices[1].clone();
        state
            .set_output(Some(chosen.label.clone()))
            .expect("pin by label");
        let status = state.output_status();
        assert_eq!(status.active.as_deref(), Some(chosen.id.as_str()));
        assert!(status.pinned_connected);
        assert!(dir.join("settings.json").exists(), "the choice is saved");

        let mut unplugged = listed.clone();
        unplugged.devices.retain(|device| device.id != chosen.id);
        state.on_devices(unplugged);
        let status = state.output_status();
        assert_eq!(
            status.active, None,
            "plays on the default while the device is gone"
        );
        assert_eq!(
            status.pinned.as_ref().map(|pin| pin.id.as_str()),
            Some(chosen.id.as_str())
        );
        assert!(!status.pinned_connected);

        state.on_devices(listed);
        let status = state.output_status();
        assert_eq!(
            status.active.as_deref(),
            Some(chosen.id.as_str()),
            "and comes back"
        );

        // A restart picks the saved choice up.
        drop(state);
        let restarted = AppState::open();
        assert_eq!(
            restarted.output_status().active.as_deref(),
            Some(chosen.id.as_str())
        );

        restarted.set_output(None).expect("reset");
        let status = restarted.output_status();
        assert_eq!(status.active, None);
        assert_eq!(status.pinned, None);
        assert!(
            !dir.join("settings.json").exists(),
            "the reset forgets the choice"
        );

        let _ = std::fs::remove_dir_all(&dir);
        unsafe { std::env::remove_var("AMBIENTWEAVER_CONFIG_DIR") };
    }
}
