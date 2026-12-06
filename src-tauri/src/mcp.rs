//! The agent side of the app: the adapter that serves MCP against the shared engine, and the
//! listener that carries it.
//!
//! Kept out of `lib.rs` because it is a different job from the window's commands and can be tested
//! without a window: [`serve_mcp`] takes any stream that reads and writes, and the client cap is one
//! atomic plus a guard whose `Drop` frees the slot.

use std::sync::Arc;

use std::path::Path;

use ambientweaver_audio::{DeviceInfo, FadeCurve, MixerView, OutputStatus};

use crate::{SharedState, load_into, playlist};

/// Adapts the app's shared engine to the MCP tool surface.
struct AppMixer {
    state: SharedState,
}

impl ambientweaver_mcp::MixerApi for AppMixer {
    fn outputs(&mut self) -> Result<OutputStatus, String> {
        Ok(self.state.output_status())
    }

    fn select_output(
        &mut self,
        device: Option<String>,
    ) -> Result<(OutputStatus, Vec<String>), String> {
        let warnings = self.state.set_output(device)?;
        Ok((self.state.output_status(), warnings))
    }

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

    fn set_playlist(&mut self, slot: usize, folder: Option<String>) -> Result<String, String> {
        let view = playlist::set_folder(&self.state, slot, folder)?;
        Ok(format!(
            "lane {slot} plays {} files from {}",
            view.entries.len(),
            view.folder.unwrap_or_else(|| "nowhere".to_owned())
        ))
    }

    fn play_playlist_entry(&mut self, slot: usize, index: usize) -> Result<String, String> {
        let view = playlist::play_entry(&self.state, slot, index)?;
        Ok(format!(
            "lane {slot} plays entry {} of {}",
            view.index,
            view.entries.len()
        ))
    }

    fn next_clip(&mut self, slot: usize) -> Result<String, String> {
        // Read where the lane is, then decode the next entry outside the lock, then install it.
        let (next, path) = self.state.with_engine(|engine| {
            let view = engine.view();
            let lane = view
                .tracks
                .get(slot)
                .ok_or_else(|| format!("no lane {slot}"))?;
            if lane.playlist_len == 0 {
                return Err(format!("lane {slot} has no playlist"));
            }
            let index = lane.playlist_index + 1;
            if index >= lane.playlist_len {
                return Err(format!("lane {slot} is at its last entry"));
            }
            let (_, entries) = engine.playlist(slot).map_err(|err| err.to_string())?;
            Ok((index, entries[index].clone()))
        })?;
        let audio = ambientweaver_audio::decode_file(&path)
            .map_err(|err| err.to_string())?
            .into();
        self.state.with_engine(|engine| {
            // The decode above takes about a second, and the worker may have advanced the lane in
            // the meantime: installing the index read before it would drag the playlist backwards.
            let now = engine.view().tracks[slot].playlist_index + 1;
            if now != next {
                return Err(
                    "the playlist moved on while this entry was decoding; try again".to_owned(),
                );
            }
            engine
                .advance_to(slot, next, &path, audio)
                .map_err(|err| err.to_string())?;
            // Say what actually happened: with autoplay off the entry is loaded, not playing.
            let playing = engine.view().tracks[slot].playing;
            Ok(match playing {
                true => format!("lane {slot} plays entry {next}"),
                false => format!("lane {slot} loaded entry {next}, paused (autoplay is off)"),
            })
        })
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
pub fn spawn(state: SharedState) {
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

#[cfg(test)]
mod tests {
    use super::{ClientSlot, MAX_MCP_CLIENTS, is_loopback_address};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    #[test]
    fn a_client_slot_is_freed_when_its_thread_ends() {
        // The cap is only correct if the guard is dropped on every path, including a thread that
        // panics: `_slot` in `serve_mcp` is that drop.
        let active = Arc::new(AtomicUsize::new(0));
        active.fetch_add(1, Ordering::Relaxed);
        {
            let _slot = ClientSlot(Arc::clone(&active));
            assert_eq!(active.load(Ordering::Relaxed), 1);
        }
        assert_eq!(active.load(Ordering::Relaxed), 0, "the slot came back");
        assert_eq!(
            MAX_MCP_CLIENTS, 4,
            "documented in docs/MCP.md as four agents"
        );
    }
}
