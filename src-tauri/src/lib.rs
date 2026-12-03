//! Thin Tauri layer: every command validates its inputs, touches the engine's atomics, and
//! returns a snapshot. The audio engine stays the single source of truth — the frontend holds
//! no authoritative mixer state.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ambientweaver_audio::{
    DeviceInfo, Engine, EngineConfig, FadeCurve, MAX_SESSION_BYTES, MAX_TRACKS, MarkerSpec,
    MixerView, Preset, TrackAudio, decode_file, output_devices,
};
use serde::Serialize;
use tauri::State;

/// Shared with the Tauri command handlers and the MCP listener thread.
type SharedState = Arc<AppState>;

struct AppState {
    /// The engine and the reason it is missing, behind one lock so a re-open cannot race.
    audio: Mutex<Audio>,
    /// Output device the user picked; `None` follows the system default.
    device: Mutex<Option<String>>,
    /// One sentence about the MCP listener: where it listens, or why it does not.
    mcp: Mutex<String>,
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
            device: Mutex::new(None),
            mcp: Mutex::new("not started".to_owned()),
        };
        if let Err(err) = state.reopen() {
            eprintln!("ambientWeaver: audio unavailable: {err}");
        }
        state
    }

    /// (Re)build the output stream. Used at startup and by the UI's retry after a device error,
    /// so a dead device no longer requires restarting the app.
    fn reopen(&self) -> Result<(), String> {
        // Drop the current stream first: several backends refuse a second stream on a device that
        // is still open (CPAL reports DeviceBusy), which would make the retry its own failure.
        // It is dropped outside the lock so a poll or an MCP call does not wait for the teardown.
        let previous = {
            let mut guard = self
                .audio
                .lock()
                .map_err(|_| "audio engine lock poisoned".to_owned())?;
            guard.error = None;
            guard.engine.take()
        };
        drop(previous);

        let engine = Engine::new(EngineConfig {
            device: self.device().ok().flatten(),
            // 512 frames ≈ 10 ms at 48 kHz, inside the plan's 256–512 frame target.
            buffer_frames: Some(512),
        });
        let mut guard = self
            .audio
            .lock()
            .map_err(|_| "audio engine lock poisoned".to_owned())?;
        match engine {
            Ok(engine) => {
                *guard = Audio {
                    engine: Some(engine),
                    error: None,
                };
                Ok(())
            }
            Err(err) => {
                let message = err.to_string();
                guard.error = Some(message.clone());
                Err(message)
            }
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

    /// The output device the user picked, or `None` for the system default.
    fn device(&self) -> Result<Option<String>, String> {
        self.device
            .lock()
            .map(|device| device.clone())
            .map_err(|_| "device lock poisoned".to_owned())
    }

    /// Point the engine at another output device and rebuild the stream.
    ///
    /// A rebuild replaces the engine, so the mix is snapshotted first and put back afterwards:
    /// switching output must not mean dropping files on five lanes by hand. Lanes that never had a
    /// file (a test tone) cannot come back, and say so in the warnings.
    fn set_device(&self, device: Option<String>) -> Result<(), String> {
        let mix = self.with_engine(|engine| Ok(engine.preset())).ok();
        {
            let mut guard = self
                .device
                .lock()
                .map_err(|_| "device lock poisoned".to_owned())?;
            *guard = device;
        }
        self.reopen()?;
        if let Some(mix) = mix {
            let warnings = self
                .with_engine(|engine| engine.apply_preset(&mix).map_err(|err| err.to_string()))?;
            for warning in warnings {
                eprintln!("ambientWeaver: restoring the mix after a device change: {warning}");
            }
        }
        Ok(())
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
                running: guard.engine.is_some(),
                error: guard.error.clone(),
                device: guard
                    .engine
                    .as_ref()
                    .map(|engine| engine.device_info().clone()),
                mcp: self.mcp(),
            },
            Err(_) => AudioStatus {
                version: env!("CARGO_PKG_VERSION"),
                running: false,
                error: Some("audio engine lock poisoned".to_owned()),
                device: None,
                mcp: self.mcp(),
            },
        }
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

#[tauri::command]
fn audio_status(state: State<'_, SharedState>) -> Result<AudioStatus, String> {
    Ok(state.status())
}

/// Rebuild the output stream, e.g. after the device was unplugged or the sound server restarted.
/// Off the main thread: opening a device can block while the audio server wakes up.
#[tauri::command(async)]
fn reopen_audio(state: State<'_, SharedState>) -> Result<(), String> {
    state.reopen()
}

/// Output devices the window can offer, as the backend names them.
#[tauri::command(async)]
fn list_output_devices() -> Result<Vec<String>, String> {
    output_devices().map_err(|err| err.to_string())
}

/// Switch output device (null = the system default) and rebuild the stream around it.
///
/// Off the main thread: it opens a device, and it re-decodes the files the mix referenced.
#[tauri::command(async)]
fn select_output_device(
    state: State<'_, SharedState>,
    device: Option<String>,
) -> Result<(), String> {
    state.set_device(device)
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

/// Adapts the app's shared engine to the MCP tool surface.
struct AppMixer {
    state: SharedState,
}

impl ambientweaver_mcp::MixerApi for AppMixer {
    fn device_info(&mut self) -> Result<DeviceInfo, String> {
        self.state
            .with_engine(|engine| Ok(engine.device_info().clone()))
    }

    fn view(&mut self) -> MixerView {
        match self.state.with_engine(|engine| Ok(engine.view())) {
            Ok(view) => view,
            // No engine (no audio device): report an empty mixer rather than failing the
            // resource read; mutations still surface the real error.
            Err(_) => MixerView {
                max_tracks: ambientweaver_audio::MAX_TRACKS,
                playing: false,
                stream_errors: 0,
                master_gain_db: ambientweaver_audio::MIN_GAIN_DB,
                master_meter: 0.0,
                tracks: Vec::new(),
            },
        }
    }

    fn set_master_gain(&mut self, db: f32) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine.set_master_gain_db(db);
            Ok(())
        })
    }

    fn set_playing(&mut self, playing: bool) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine.set_playing(playing);
            Ok(())
        })
    }

    fn set_track_gain(&mut self, slot: usize, db: f32) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .set_track_gain_db(slot, db)
                .map_err(|err| err.to_string())
        })
    }

    fn set_track_loop(&mut self, slot: usize, enabled: bool) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .set_track_loop(slot, enabled)
                .map_err(|err| err.to_string())
        })
    }

    fn set_track_silenced(&mut self, slot: usize, silenced: bool) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .set_track_silenced(slot, silenced)
                .map_err(|err| err.to_string())
        })
    }

    fn set_track_curve(&mut self, slot: usize, curve: FadeCurve) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .set_track_curve(slot, curve)
                .map_err(|err| err.to_string())
        })
    }

    fn set_track_ramp_ms(&mut self, slot: usize, ramp_ms: f32) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .set_track_ramp_ms(slot, ramp_ms)
                .map_err(|err| err.to_string())
        })
    }

    fn fade_in(&mut self, slot: usize) -> Result<(), String> {
        self.state
            .with_engine(|engine| engine.fade_in(slot).map_err(|err| err.to_string()))
    }

    fn fade_out(&mut self, slot: usize) -> Result<(), String> {
        self.state
            .with_engine(|engine| engine.fade_out(slot).map_err(|err| err.to_string()))
    }

    fn fade_in_over(&mut self, slot: usize, duration_ms: f32) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .fade_in_over(slot, duration_ms)
                .map_err(|err| err.to_string())
        })
    }

    fn fade_out_over(&mut self, slot: usize, duration_ms: f32) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .fade_out_over(slot, duration_ms)
                .map_err(|err| err.to_string())
        })
    }

    fn crossfade(&mut self, from: usize, to: usize, duration_ms: f32) -> Result<(), String> {
        self.state.with_engine(|engine| {
            engine
                .crossfade(from, to, duration_ms)
                .map_err(|err| err.to_string())
        })
    }

    fn restart(&mut self, slot: usize) -> Result<(), String> {
        self.state
            .with_engine(|engine| engine.restart_track(slot).map_err(|err| err.to_string()))
    }

    fn load_file(&mut self, slot: usize, path: &Path) -> Result<(), String> {
        load_into(&self.state, slot, path)
    }

    fn clear_track(&mut self, slot: usize) -> Result<(), String> {
        self.state
            .with_engine(|engine| engine.clear_track(slot).map_err(|err| err.to_string()))
    }

    fn swap_tracks(&mut self, a: usize, b: usize) -> Result<(), String> {
        self.state
            .with_engine(|engine| engine.swap_tracks(a, b).map_err(|err| err.to_string()))
    }
}

/// Serve MCP over a user-private socket, so an agent and the window drive one engine.
///
/// Set `AMBIENTWEAVER_MCP=0` to disable. Paths an agent may load are restricted to `$HOME` plus
/// `AMBIENTWEAVER_MCP_ROOTS`.
fn spawn_mcp_server(state: SharedState) {
    if std::env::var("AMBIENTWEAVER_MCP").as_deref() == Ok("0") {
        state.set_mcp("off (AMBIENTWEAVER_MCP=0)");
        return;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let Some(path) = ambientweaver_mcp::default_socket_path() else {
            state.set_mcp("off: no socket path on this platform");
            return;
        };
        let Some(parent) = path.parent() else { return };
        // A socket in a shared directory can be replaced by another local user before a client
        // connects, so refuse anything but a directory private to this user.
        let private = std::fs::metadata(parent)
            .map(|meta| meta.permissions().mode() & 0o077 == 0)
            .unwrap_or(false);
        if !private {
            state.set_mcp(format!(
                "off: {} is not private to this user (set AMBIENTWEAVER_MCP_SOCKET)",
                parent.display()
            ));
            return;
        }
        // A socket left behind by a crashed run would block binding.
        let _ = std::fs::remove_file(&path);
        let listener = match std::os::unix::net::UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(err) => {
                state.set_mcp(format!("off: cannot listen on {}: {err}", path.display()));
                return;
            }
        };
        if let Err(err) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            // Without this chmod any local user could drive the mixer, so do not listen at all.
            state.set_mcp(format!("off: cannot restrict {}: {err}", path.display()));
            let _ = std::fs::remove_file(&path);
            return;
        }
        eprintln!("ambientweaver-mcp: listening on {}", path.display());
        state.set_mcp(format!("listening on {}", path.display()));
        // The accept loop never returns, and the window is created after this function, so it
        // must own a thread rather than blocking the main one.
        std::thread::Builder::new()
            .name("ambientweaver-mcp-listener".to_owned())
            .spawn(move || serve_mcp(listener.incoming(), state))
            .ok();
    }

    #[cfg(not(unix))]
    {
        let address =
            std::env::var("AMBIENTWEAVER_MCP_TCP").unwrap_or_else(|_| "127.0.0.1:7654".to_owned());
        // Nothing authenticates this listener, so it only ever listens on loopback. An operator
        // asking for 0.0.0.0 would hand the mixer (and file loading under the allowed roots) to
        // the whole network.
        if !is_loopback_address(&address) {
            state.set_mcp(format!(
                "off: {address} is not a loopback address (the listener has no authentication)"
            ));
            return;
        }
        match std::net::TcpListener::bind(&address) {
            Ok(listener) => {
                eprintln!("ambientweaver-mcp: listening on tcp {address}");
                state.set_mcp(format!("listening on tcp {address}"));
                std::thread::Builder::new()
                    .name("ambientweaver-mcp-listener".to_owned())
                    .spawn(move || serve_mcp(listener.incoming(), state))
                    .ok();
            }
            Err(err) => state.set_mcp(format!("off: cannot listen on {address}: {err}")),
        }
    }
}

/// Whether an MCP TCP address is safe to bind: loopback only, because the listener has no
/// authentication. An unparseable address is refused as well.
#[cfg(any(not(unix), test))]
fn is_loopback_address(address: &str) -> bool {
    address
        .parse::<std::net::SocketAddr>()
        .map(|socket| socket.ip().is_loopback())
        .unwrap_or(false)
}

/// At most this many agents at once; each connection costs a thread.
const MAX_MCP_CLIENTS: usize = 4;

/// The local stream the MCP server can serve: a socket file on Unix, loopback TCP elsewhere.
trait LocalStream: std::io::Read + std::io::Write + Sized + Send + 'static {
    fn duplicate(&self) -> std::io::Result<Self>;
}

#[cfg(unix)]
impl LocalStream for std::os::unix::net::UnixStream {
    fn duplicate(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}

#[cfg(not(unix))]
impl LocalStream for std::net::TcpStream {
    fn duplicate(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}

fn serve_mcp<S: LocalStream>(
    connections: impl Iterator<Item = std::io::Result<S>>,
    state: SharedState,
) {
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    for stream in connections {
        let Ok(stream) = stream else { continue };
        if active.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= MAX_MCP_CLIENTS {
            active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            eprintln!("ambientweaver-mcp: refusing an extra client (max {MAX_MCP_CLIENTS})");
            continue;
        }
        let client = ClientSlot(Arc::clone(&active));
        let state = Arc::clone(&state);
        // The guard is dropped when the thread ends (or when spawn fails), freeing the slot.
        std::thread::Builder::new()
            .name("ambientweaver-mcp-client".to_owned())
            .spawn(move || {
                let _slot = client;
                let Ok(writer) = stream.duplicate() else {
                    return;
                };
                let reader = std::io::BufReader::new(stream);
                let mut handler = ambientweaver_mcp::Handler::new(
                    Box::new(AppMixer { state }),
                    ambientweaver_mcp::PathPolicy::from_env(),
                );
                if let Err(err) = ambientweaver_mcp::serve(&mut handler, reader, writer) {
                    eprintln!("ambientweaver-mcp: client disconnected: {err}");
                }
            })
            .ok();
    }
}

/// Frees a client slot when its thread ends.
struct ClientSlot(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let started = std::time::Instant::now();
    let state: SharedState = Arc::new(AppState::open());
    eprintln!(
        "ambientWeaver: audio engine ready after {} ms",
        started.elapsed().as_millis()
    );

    spawn_mcp_server(Arc::clone(&state));

    // Startup markers: if the window never appears, these say which stage stalled.
    let window_stage = started;
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .setup(move |_| {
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
            list_output_devices,
            select_output_device,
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
            clear_track,
            swap_tracks,
            save_preset,
            load_preset,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::is_loopback_address;

    #[test]
    fn the_mcp_listener_only_accepts_loopback_addresses() {
        // Nothing authenticates the TCP listener, so anything reachable from the network is a hole.
        assert!(is_loopback_address("127.0.0.1:7654"));
        assert!(is_loopback_address("[::1]:7654"));
        for unsafe_address in [
            "0.0.0.0:7654",
            "[::]:7654",
            "192.168.1.10:7654",
            "example.com:7654",
            "not an address",
            "",
        ] {
            assert!(
                !is_loopback_address(unsafe_address),
                "{unsafe_address} must be refused"
            );
        }
    }
}
