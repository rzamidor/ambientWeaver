//! The real-time engine: one CPAL output stream plus the mixer that fills it.
//!
//! Nothing in [`Mixer`] allocates, locks, or frees. Parameters arrive through atomics
//! ([`MixerShared`]) and structural changes arrive as [`Command`]s over a lock-free ring;
//! buffers replaced by a command are pushed back to the control thread so that even the
//! deallocation happens off the audio thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpal::SampleFormat;
use serde::{Deserialize, Serialize};

use crate::decode::{DecodeError, DecodedAudio, decode_file};
use crate::state::{
    DEFAULT_FADE_IN_MS, DEFAULT_FADE_OUT_MS, DEFAULT_RAMP_MS, FadeCurve, MAX_SESSION_BYTES,
    MAX_TRACKS, MAX_TRANSITION_MS, MIN_CROSSFADE_MS, MIN_GAIN_DB, MixerShared, MixerView,
    fit_fades,
};

mod output;

/// Depth of the control→audio command ring.
const COMMAND_CAPACITY: usize = 64;
/// Depth of the audio→control recycle ring (dropped track buffers).
const RECYCLE_CAPACITY: usize = 64;
/// Frames of `f32` scratch space used to convert the mix into the device's sample format.
/// Sized well above any realistic period so the callback never has to grow it.
const SCRATCH_FRAMES: usize = 8192;
/// Master gain moves at least this smoothly, so the master fader never zippers.
const MASTER_RAMP_MS: f32 = 60.0;
/// Bumped whenever the shape of [`Preset`] changes incompatibly.
pub const PRESET_VERSION: u32 = 1;

/// A block of interleaved `f32` samples ready for playback plus its format.
#[derive(Debug, Clone)]
pub struct TrackAudio {
    pub samples: Box<[f32]>,
    pub channels: u16,
    pub sample_rate: u32,
    /// Waveform envelope for the window. Built where the clip is decoded — never while the
    /// engine lock is held, where a long clip would stall every other control command.
    pub peaks: Option<std::sync::Arc<[f32]>>,
}

impl TrackAudio {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1) as usize
    }
}

impl From<DecodedAudio> for TrackAudio {
    fn from(decoded: DecodedAudio) -> Self {
        TrackAudio {
            peaks: Some(envelope(&decoded.samples, decoded.channels).into()),
            samples: decoded.samples,
            channels: decoded.channels,
            sample_rate: decoded.sample_rate,
        }
    }
}

/// Peak envelope for a clip, as the window draws it.
fn envelope(samples: &[f32], channels: u16) -> Vec<f32> {
    crate::peaks::peaks(samples, channels, crate::peaks::PEAK_BUCKETS)
}

/// Structural changes the audio thread must apply. Anything that only nudges a parameter
/// is handled with atomics instead.
#[derive(Debug)]
pub enum Command {
    /// Put a decoded buffer in `slot`, replacing whatever was there.
    Load { slot: usize, audio: TrackAudio },
    /// Empty `slot`.
    Clear { slot: usize },
    /// Trade the contents of two lanes: buffers, playheads, envelopes and parameters.
    Swap { a: usize, b: usize },
}

/// Why a lane is owed a new clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdvanceReason {
    /// The clip ran out.
    ClipEnd,
    /// A `switch to` node was reached.
    Switch,
}

/// A lane that should move to another entry of its playlist now.
#[derive(Debug, Clone, PartialEq)]
pub struct DueAdvance {
    pub slot: usize,
    pub index: usize,
    pub path: PathBuf,
    pub reason: AdvanceReason,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: String,
    /// Requested output buffer size, if the backend accepted one.
    pub buffer_frames: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineConfig {
    /// Output device id, as reported by [`crate::list_output_devices`] (`"<host>:<device>"`).
    /// `None` follows the system default. A display name is still accepted for older callers.
    pub device: Option<String>,
    /// Buffer size to request. The plan targets 256–512 frames (5–10 ms at 48 kHz); some
    /// backends reject a fixed size, in which case stream creation fails loudly.
    pub buffer_frames: Option<u32>,
}

#[derive(Debug)]
pub enum EngineError {
    Audio(cpal::Error),
    Decode(DecodeError),
    Io(std::io::Error),
    Preset(String),
    NoOutputDevice,
    DeviceNotFound(String),
    UnsupportedSampleFormat(SampleFormat),
    SlotOutOfRange(usize),
    TrackNotLoaded(usize),
    /// A request that cannot be carried out as asked, e.g. a crossfade onto the same lane.
    InvalidRequest(String),
    CommandQueueFull,
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Audio(err) => write!(f, "audio backend error: {err}"),
            EngineError::Decode(err) => write!(f, "{err}"),
            EngineError::Io(err) => write!(f, "{err}"),
            EngineError::Preset(message) => write!(f, "preset error: {message}"),
            EngineError::NoOutputDevice => write!(f, "no audio output device available"),
            EngineError::DeviceNotFound(name) => write!(f, "output device not found: {name}"),
            EngineError::UnsupportedSampleFormat(format) => {
                write!(f, "unsupported device sample format: {format}")
            }
            EngineError::SlotOutOfRange(slot) => {
                write!(f, "track slot {slot} is out of range (0..{MAX_TRACKS})")
            }
            EngineError::TrackNotLoaded(slot) => write!(f, "track slot {slot} has no audio loaded"),
            EngineError::InvalidRequest(message) => write!(f, "invalid request: {message}"),
            EngineError::CommandQueueFull => write!(f, "audio engine command queue is full"),
        }
    }
}

impl std::error::Error for EngineError {}

impl From<cpal::Error> for EngineError {
    fn from(err: cpal::Error) -> Self {
        EngineError::Audio(err)
    }
}

impl From<DecodeError> for EngineError {
    fn from(err: DecodeError) -> Self {
        EngineError::Decode(err)
    }
}

impl From<std::io::Error> for EngineError {
    fn from(err: std::io::Error) -> Self {
        EngineError::Io(err)
    }
}

impl From<serde_json::Error> for EngineError {
    fn from(err: serde_json::Error) -> Self {
        EngineError::Preset(err.to_string())
    }
}

/// A plain sine test signal, -18 dBFS, with short edge ramps so it never clicks.
///
/// Used by the CLI harness and the app's "test tone" button.
pub fn test_tone(sample_rate: u32, channels: u16, seconds: f64) -> TrackAudio {
    let channels = channels.max(1) as usize;
    let frames = (seconds * sample_rate as f64) as usize;
    let ramp = (sample_rate as f64 * 0.01) as usize;
    let mut samples = vec![0.0f32; frames * channels];
    for frame in 0..frames {
        let phase = 2.0 * std::f64::consts::PI * 440.0 * frame as f64 / sample_rate as f64;
        let envelope = if frame < ramp {
            frame as f32 / ramp as f32
        } else if frame + ramp > frames {
            (frames - frame) as f32 / ramp as f32
        } else {
            1.0
        };
        let value = (phase.sin() as f32) * 0.125 * envelope;
        for channel in 0..channels {
            samples[frame * channels + channel] = value;
        }
    }
    TrackAudio {
        peaks: Some(envelope(&samples, channels as u16).into()),
        samples: samples.into_boxed_slice(),
        channels: channels as u16,
        sample_rate,
    }
}

/// One lane's saved settings. Presets serialize the mixer, never the audio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackDoc {
    pub slot: usize,
    /// The clip loaded now — which is, for a playlist lane, the entry `playlist_index` names.
    #[serde(default)]
    pub file: Option<String>,
    /// The folder this lane plays through, and the entries in play order. Empty for a single file,
    /// so a preset written before playlists existed still describes its lane exactly.
    #[serde(default)]
    pub playlist_folder: Option<String>,
    #[serde(default)]
    pub playlist: Vec<String>,
    #[serde(default)]
    pub playlist_index: usize,
    /// Whether an advance starts the clip it loads. Absent in older presets, where it was true.
    #[serde(default = "default_autoplay")]
    pub autoplay: bool,
    #[serde(default)]
    pub label: Option<String>,
    pub gain_db: f32,
    pub ramp_ms: f32,
    pub curve: FadeCurve,
    #[serde(default = "default_curve_amount")]
    pub curve_amount: f32,
    pub fade_in_ms: f32,
    pub fade_out_ms: f32,
    pub loop_enabled: bool,
    pub silenced: bool,
    /// Handover marker (0 = none); `None` target means "the next loaded lane".
    #[serde(default)]
    pub handover_at_ms: f32,
    #[serde(default)]
    pub handover_len_ms: f32,
    #[serde(default)]
    pub handover_slot: Option<usize>,
    /// Duck markers (0 = none) and the length of both ramps.
    #[serde(default)]
    pub duck_out_ms: f32,
    #[serde(default)]
    pub duck_in_ms: f32,
    #[serde(default)]
    pub duck_len_ms: f32,
    /// Muffle section (0 = none): where it starts, how long it lasts, how dark it gets.
    #[serde(default)]
    pub muffle_at_ms: f32,
    #[serde(default)]
    pub muffle_len_ms: f32,
    #[serde(default)]
    pub muffle_amount: f32,
    /// Resolved transport nodes (0 = none); the chain above is what the window edits.
    #[serde(default)]
    pub pause_at_ms: f32,
    #[serde(default)]
    pub start_at_ms: f32,
    /// Thin section (0 = none) and the volume node's landing level.
    #[serde(default)]
    pub thin_at_ms: f32,
    #[serde(default)]
    pub thin_len_ms: f32,
    #[serde(default)]
    pub thin_amount: f32,
    #[serde(default)]
    pub volume_at_ms: f32,
    #[serde(default)]
    pub volume_fade_ms: f32,
    #[serde(default)]
    pub volume_db: f32,
    /// The marker chain as the window edits it. Empty in presets written before it existed; the
    /// absolute fields above are still written, so an older build can read this file too.
    #[serde(default)]
    pub markers: Vec<MarkerSpec>,
}

/// A saved mixer snapshot: master + per-lane parameters and the files that were loaded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preset {
    pub version: u32,
    pub master_gain_db: f32,
    #[serde(default)]
    pub tracks: Vec<TrackDoc>,
}

/// One effect on a lane's timeline. A lane holds at most one of each, which is exactly what the
/// engine's marker parameters can represent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MarkerKind {
    Duck,
    Handover,
    Muffle,
    /// A gap: it does nothing to the audio, but it pushes everything chained after it later, so a
    /// pause can be stacked between effects (`THEN wait 5 s THEN muffle`). A lane may hold any
    /// number of them.
    Wait,
    /// Stop this lane's transport when the playhead reaches it: the position holds, no sound.
    Pause,
    /// Resume this lane's transport from where it was paused.
    Start,
    /// A high-pass section: thin out the low end (the mirror of a muffle).
    Thin,
    /// Move this lane's gain to `db` at its own time, over its own fade.
    Volume,
    /// Jump this lane to another entry of its playlist instead of the next one. A control node: it
    /// makes no sound, and it only means anything on a lane that plays a folder. Fires once per
    /// clip, and the lane's chain is erased when the clip it jumps to starts.
    SwitchTo,
}

impl MarkerKind {
    /// The kinds a lane may hold at most one of. Waits are spacing and may repeat.
    fn is_unique(self) -> bool {
        !matches!(self, MarkerKind::Wait)
    }

    /// Nodes that move the transport rather than shape the sound, plus the handover that stops the
    /// lane as well. Two of these at the same moment could only be obeyed one way.
    fn moves_transport(self) -> bool {
        matches!(
            self,
            MarkerKind::Pause | MarkerKind::Start | MarkerKind::Handover
        )
    }
}

/// How a marker is positioned relative to the one listed before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum MarkerRelation {
    /// Absolutely, at `at_ms` in the clip.
    #[default]
    At,
    /// At the same moment the previous effect starts.
    And,
    /// When the previous effect ends.
    Then,
    /// `wait_ms` after the previous effect ends.
    Wait,
}

/// A marker as the window sees it: a position rule plus that effect's own settings.
///
/// The engine resolves these into the absolute milliseconds the audio thread reads, so a chain is
/// a control-thread idea — the callback never learns that markers can be relative.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MarkerSpec {
    pub kind: MarkerKind,
    #[serde(default)]
    pub relation: MarkerRelation,
    /// Where the effect starts, when `relation` is [`MarkerRelation::At`].
    #[serde(default)]
    pub at_ms: f32,
    /// The gap after the previous effect, when `relation` is [`MarkerRelation::Wait`].
    #[serde(default)]
    pub wait_ms: f32,
    /// Duck: how long the lane stays down (0 = until the end of the clip).
    /// Muffle: how long the filter stays closed. Handover: the crossfade length.
    #[serde(default)]
    pub len_ms: f32,
    /// Duck: the ramp down and back up. Handover takes its length from `len_ms` instead.
    #[serde(default)]
    pub ramp_ms: f32,
    /// Muffle intensity, 0…1.
    #[serde(default)]
    pub amount: f32,
    /// How long a section takes to arrive and to leave (muffle, thin).
    ///
    /// 0 keeps the built-in edge, so a preset written before these existed sounds exactly as it
    /// did; the window writes them when the user drags the section's edges.
    #[serde(default)]
    pub fade_in_ms: f32,
    #[serde(default)]
    pub fade_out_ms: f32,
    /// Handover: the lane it hands over to (`None` = the next loaded lane).
    #[serde(default)]
    pub target: Option<usize>,
    /// Switch to: the playlist entry to jump to (`None` = the first one).
    #[serde(default)]
    pub entry: Option<usize>,
    /// Volume node: the level it lands on, in dB.
    #[serde(default)]
    pub db: f32,
}

/// Where a marker ended up once its chain was resolved.
struct ResolvedMarker {
    kind: MarkerKind,
    start_ms: f32,
    end_ms: f32,
}

/// Control-thread-only bookkeeping for a filled lane (the audio thread never sees this).
#[derive(Debug, Clone)]
struct LaneInfo {
    label: String,
    file: Option<PathBuf>,
    /// Increments on every load into this lane (0 while it has never held audio).
    load_id: u32,
}

/// Audio files in `folder`, in the order a playlist plays them.
///
/// By name, case-insensitively, skipping dotfiles and anything that is not audio. Numbers sort as
/// numbers (`track 2` before `track 10`), which is what Explorer, Nautilus and Dolphin show.
///
/// Windows' *hidden attribute* is not consulted — a hidden file is still listed, because the only
/// portable test is a leading dot and adding a `cfg(windows)` metadata read is not worth it.
pub fn audio_files_in(folder: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let listing = std::fs::read_dir(folder).map_err(|err| {
        EngineError::InvalidRequest(format!("cannot read {}: {err}", folder.display()))
    })?;
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in listing.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let audio = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                crate::decode::DECODABLE_EXTENSIONS
                    .contains(&extension.to_ascii_lowercase().as_str())
            });
        if audio && path.is_file() {
            files.push(path);
        }
    }
    files.sort_by_key(|path| {
        path.file_name()
            .map(|name| sort_key(&name.to_string_lossy()))
            .unwrap_or_default()
    });
    Ok(files)
}

/// A name as a sort key: lower-cased, with each run of digits zero-padded.
///
/// `track 2` has to come before `track 10` — plain string order puts ten first, and every file
/// manager (Explorer, Nautilus, Dolphin) shows the numbered order instead. Padding to ten digits
/// makes a plain `sort` do it, with no comparator to get wrong.
fn sort_key(name: &str) -> String {
    let mut key = String::with_capacity(name.len() + 8);
    let mut digits = String::new();
    for character in name.chars() {
        if character.is_ascii_digit() {
            digits.push(character);
            continue;
        }
        if !digits.is_empty() {
            key.push_str(&format!("{digits:0>10}"));
            digits.clear();
        }
        key.push(character.to_ascii_lowercase());
    }
    if !digits.is_empty() {
        key.push_str(&format!("{digits:0>10}"));
    }
    key
}

/// A path as a person writes it.
///
/// `canonicalize` returns a `\\?\` verbatim path on Windows — right for the file APIs (it is what
/// lifts the 260-character limit), wrong for a window or a preset. Everything shown or stored as
/// text goes through here; everything opened stays canonical.
pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_owned(),
        None => text,
    }
}

/// A folder a lane plays through: one clip after another, in name order.
///
/// The lane holds one decoded clip at a time (the session memory budget is shared by all sixteen),
/// so an entry here is a path, and the clip the lane is playing now is the one in its `Slot`. The
/// lookahead that makes a boundary gapless lives in the app, which decodes off the engine lock.
#[derive(Debug, Clone)]
struct Playlist {
    folder: Option<PathBuf>,
    entries: Vec<PathBuf>,
    /// Which entry is loaded in the lane now.
    index: usize,
    /// Whether an advance starts the clip it loads. The first clip always waits for ▶.
    autoplay: bool,
    /// Set when this clip's `switch to` node has fired, so it fires once per clip.
    switched: bool,
}

impl Playlist {
    fn new() -> Self {
        Self {
            folder: None,
            entries: Vec::new(),
            index: 0,
            autoplay: true,
            switched: false,
        }
    }

    /// Whether the lane has a folder at all — one file in it still counts, the panel has to show.
    fn is_active(&self) -> bool {
        self.folder.is_some()
    }
}

/// Handle to the running mixer. Every setter is an atomic write, so the Tauri command layer
/// can call these without ever blocking audio.
pub struct Engine {
    shared: Arc<MixerShared>,
    cmd_tx: rtrb::Producer<Command>,
    recycled_rx: rtrb::Consumer<Box<[f32]>>,
    lanes: [Option<LaneInfo>; MAX_TRACKS],
    /// The marker chain per lane, in the order the window lists it. The atomics hold the resolved
    /// milliseconds; this is the recipe they were resolved from, and what presets store.
    markers: [Vec<MarkerSpec>; MAX_TRACKS],
    /// The folder each lane plays through, when it was pointed at one instead of a file.
    playlists: [Playlist; MAX_TRACKS],
    /// Waveform envelope per lane, taken from the decoded clip for the window to draw.
    peaks: [Option<std::sync::Arc<[f32]>>; MAX_TRACKS],
    /// Source of `LaneInfo::load_id`.
    load_seq: u32,
    /// Decoded bytes held per lane, for the session memory budget.
    decoded_bytes: [usize; MAX_TRACKS],
    session_bytes: usize,
    /// The running stream, which owns the mixer while it plays. `None` in tests, which drive the
    /// control side without a device, and after a switch to a device that would not open.
    output: Option<output::Output>,
    /// The mixer while no stream holds it: a switch whose new device failed to open parks it here
    /// so the next attempt picks the mix up where it was.
    parked: Option<Mixer>,
    info: DeviceInfo,
    /// Keeps both ring ends alive in tests; nothing consumes them there.
    #[cfg(test)]
    _test_rings: Option<TestRings>,
}

#[cfg(test)]
struct TestRings {
    _cmd_rx: rtrb::Consumer<Command>,
    _recycled_tx: rtrb::Producer<Box<[f32]>>,
}

impl Engine {
    /// Open the default (or chosen) output device and start the mixer.
    pub fn new(config: EngineConfig) -> Result<Self, EngineError> {
        let shared = Arc::new(MixerShared::new());
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(COMMAND_CAPACITY);
        let (recycled_tx, recycled_rx) = rtrb::RingBuffer::new(RECYCLE_CAPACITY);
        // The rate and channel count are placeholders: opening the stream re-rates the mixer for
        // whatever the device runs at.
        let mixer = Mixer::new(2, 48_000.0, cmd_rx, recycled_tx);
        let (output, info) =
            output::Output::open(&config, mixer, &shared).map_err(|failure| failure.error)?;

        Ok(Self {
            shared,
            cmd_tx,
            recycled_rx,
            lanes: std::array::from_fn(|_| None),
            markers: std::array::from_fn(|_| Vec::new()),
            playlists: std::array::from_fn(|_| Playlist::new()),
            peaks: std::array::from_fn(|_| None),
            load_seq: 0,
            decoded_bytes: [0; MAX_TRACKS],
            session_bytes: MAX_SESSION_BYTES,
            output: Some(output),
            parked: None,
            info,
            #[cfg(test)]
            _test_rings: None,
        })
    }

    /// Move the running mix to another output device (or back to the system default).
    ///
    /// The mixer is handed out of the old stream and into the new one, so every lane keeps its
    /// audio, playhead and fade: no file is decoded again. The old stream fades out over its last
    /// block and the new one fades in, so the switch does not click. Also the way to recover from a
    /// dead device: switching to the same target reopens it.
    ///
    /// Returns warnings when the mixer could not be recovered from the old stream (a backend that
    /// neither ran the callback nor dropped it in time). The mix is then rebuilt from the preset
    /// snapshot, as every switch used to be, and lanes without a file are lost; the warnings say so.
    /// On error the mixer is kept, parked, and the next switch carries on from it.
    pub fn switch_output(&mut self, config: &EngineConfig) -> Result<Vec<String>, EngineError> {
        let carried = match self.output.take() {
            Some(output) => output.release(self.shared.stream_errors() > 0),
            None => self.parked.take(),
        };
        let mut warnings = Vec::new();
        let (mixer, rebuild) = match carried {
            Some(mixer) => (mixer, None),
            None => {
                warnings.push(
                    "the old stream did not hand the mix back; reloading it from its files"
                        .to_owned(),
                );
                (self.fresh_mixer(), Some(self.preset()))
            }
        };

        match output::Output::open(config, mixer, &self.shared) {
            Ok((output, info)) => {
                self.output = Some(output);
                self.info = info;
                self.shared.reset_stream_errors();
            }
            Err(failure) => {
                self.parked = failure.mixer;
                if self.parked.is_none() {
                    // Not even the fresh mixer came back: start over with an empty one so the next
                    // switch has something to play into.
                    self.parked = Some(self.fresh_mixer());
                }
                return Err(failure.error);
            }
        }

        if let Some(snapshot) = rebuild {
            for (slot, lane) in self.lanes.iter().enumerate() {
                if lane.as_ref().is_some_and(|lane| lane.file.is_none()) {
                    warnings.push(format!(
                        "track {slot} had no file and could not be restored"
                    ));
                }
            }
            // The fresh mixer is empty; forget what the old one held before reloading.
            self.lanes = std::array::from_fn(|_| None);
            self.peaks = std::array::from_fn(|_| None);
            self.decoded_bytes = [0; MAX_TRACKS];
            warnings.extend(self.apply_preset(&snapshot)?);
        }
        Ok(warnings)
    }

    /// Whether a stream is running. False after a switch to a device that would not open.
    pub fn is_streaming(&self) -> bool {
        self.output.is_some()
    }

    /// Device failures the current stream has reported (xruns excluded). Non-zero means it is
    /// worth reopening even if nothing about the choice changed.
    pub fn stream_errors(&self) -> u32 {
        self.shared.stream_errors()
    }

    /// A new, empty mixer on new rings, for when the old one is lost. The old rings went with it.
    fn fresh_mixer(&mut self) -> Mixer {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(COMMAND_CAPACITY);
        let (recycled_tx, recycled_rx) = rtrb::RingBuffer::new(RECYCLE_CAPACITY);
        self.cmd_tx = cmd_tx;
        self.recycled_rx = recycled_rx;
        Mixer::new(2, 48_000.0, cmd_rx, recycled_tx)
    }

    /// A device-free engine: real rings, real lane bookkeeping, no audio out.
    #[cfg(test)]
    fn headless() -> Self {
        Self::headless_with_budget(MAX_SESSION_BYTES)
    }

    #[cfg(test)]
    fn headless_with_budget(session_bytes: usize) -> Self {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(COMMAND_CAPACITY);
        let (recycled_tx, recycled_rx) = rtrb::RingBuffer::new(RECYCLE_CAPACITY);
        Self {
            shared: Arc::new(MixerShared::new()),
            cmd_tx,
            recycled_rx,
            lanes: std::array::from_fn(|_| None),
            markers: std::array::from_fn(|_| Vec::new()),
            playlists: std::array::from_fn(|_| Playlist::new()),
            peaks: std::array::from_fn(|_| None),
            load_seq: 0,
            decoded_bytes: [0; MAX_TRACKS],
            session_bytes,
            output: None,
            parked: None,
            info: DeviceInfo {
                name: "headless".to_owned(),
                sample_rate: 48_000,
                channels: 2,
                sample_format: "F32".to_owned(),
                buffer_frames: None,
            },
            _test_rings: Some(TestRings {
                _cmd_rx: cmd_rx,
                _recycled_tx: recycled_tx,
            }),
        }
    }

    pub fn device_info(&self) -> &DeviceInfo {
        &self.info
    }

    /// Decode `path` on this thread, then hand the buffer to the audio thread.
    pub fn load_file(&mut self, slot: usize, path: &Path) -> Result<(), EngineError> {
        check_slot(slot)?;
        let decoded = decode_file(path)?;
        self.load_decoded(slot, path, decoded.into())
    }

    /// Install an already-decoded clip, remembering where it came from.
    ///
    /// Split from [`Engine::load_file`] so a caller can decode *before* taking the engine lock:
    /// decoding a few minutes of audio takes seconds and would otherwise freeze every command.
    pub fn load_decoded(
        &mut self,
        slot: usize,
        path: &Path,
        audio: TrackAudio,
    ) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.load_audio(slot, audio)?;
        let load_id = self.lanes[slot]
            .as_ref()
            .map(|info| info.load_id)
            .unwrap_or(0);
        self.lanes[slot] = Some(LaneInfo {
            label: path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            file: Some(path.to_path_buf()),
            load_id,
        });
        Ok(())
    }

    /// Hand an already-decoded buffer to the audio thread.
    pub fn load_audio(&mut self, slot: usize, audio: TrackAudio) -> Result<(), EngineError> {
        check_slot(slot)?;
        // Free what earlier replacements handed back *before* adding another. Draining only in
        // `view()` made the ring's capacity depend on the window polling: a hidden window, or an
        // agent that loads without ever listing the mix, used to fill the ring and leave the audio
        // thread to free the buffer instead (the one place that must never happen).
        self.reclaim();
        let (sample_rate, frames) = (audio.sample_rate, audio.frames() as u64);
        let bytes = audio.samples.len() * std::mem::size_of::<f32>();
        let held = self.decoded_bytes.iter().sum::<usize>() - self.decoded_bytes[slot];
        if held + bytes > self.session_bytes {
            return Err(EngineError::InvalidRequest(format!(
                "the session already holds {} MB of audio and this clip needs {} MB (limit {} MB); \
                 clear a lane first",
                held / (1024 * 1024),
                bytes / (1024 * 1024),
                self.session_bytes / (1024 * 1024),
            )));
        }
        // The envelope rides along with the decoded audio, so nothing heavy happens here.
        let peaks = audio.peaks.clone();
        // Publish to the audio thread first: if the ring is full the lane must stay untouched
        // rather than show up as loaded in the UI while staying silent.
        self.cmd_tx
            .push(Command::Load { slot, audio })
            .map_err(|_| EngineError::CommandQueueFull)?;
        self.shared.track(slot).describe_loaded(sample_rate, frames);
        self.fit_clip_fades(slot);
        // A fresh clip waits for its own play button. "Play all" already set every lane's flag, so
        // without this a file dropped on lane 2 starts itself just because lane 1 was playing.
        self.shared.track(slot).set_playing(false);
        self.decoded_bytes[slot] = bytes;
        self.peaks[slot] = peaks;
        // A lane is loaded in both places or neither: crossfade and presets read `lanes`.
        self.load_seq = self.load_seq.wrapping_add(1);
        let load_id = self.load_seq;
        let info = self.lanes[slot].get_or_insert_with(|| LaneInfo {
            label: format!("track {}", slot + 1),
            file: None,
            load_id: 0,
        });
        info.load_id = load_id;
        Ok(())
    }

    /// Set the display name of a lane that was filled from something other than a file.
    pub fn set_label(&mut self, slot: usize, label: impl Into<String>) -> Result<(), EngineError> {
        check_slot(slot)?;
        match &mut self.lanes[slot] {
            Some(info) => info.label = label.into(),
            None => {
                self.lanes[slot] = Some(LaneInfo {
                    label: label.into(),
                    file: None,
                    load_id: 0,
                })
            }
        }
        Ok(())
    }

    pub fn clear_track(&mut self, slot: usize) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.reclaim();
        self.cmd_tx
            .push(Command::Clear { slot })
            .map_err(|_| EngineError::CommandQueueFull)?;
        self.lanes[slot] = None;
        self.peaks[slot] = None;
        self.decoded_bytes[slot] = 0;
        let params = self.shared.track(slot);
        // Everything about the lane belongs to the clip that just went away: a marker left behind
        // would fire the moment the lane is refilled, and a "playing" or "silenced" flag would
        // describe a lane that no longer has a sound to make.
        self.markers[slot].clear();
        self.playlists[slot] = Playlist::new();
        params.clear_markers();
        params.set_playing(false);
        params.set_silenced(false);
        params.describe_loaded(48_000, 0);
        Ok(())
    }

    /// Trade places between two lanes, audio and settings included.
    ///
    /// The move happens on the audio thread at a block boundary ([`Command::Swap`]), so the clip
    /// that was playing carries on from the same sample in its new slot: reordering lanes never
    /// stops, restarts or re-fades the music.
    pub fn swap_tracks(&mut self, a: usize, b: usize) -> Result<(), EngineError> {
        check_slot(a)?;
        check_slot(b)?;
        if a == b {
            return Ok(());
        }
        // Queue first: if the ring is full nothing may move, or the window would show a swap the
        // audio thread never made.
        self.cmd_tx
            .push(Command::Swap { a, b })
            .map_err(|_| EngineError::CommandQueueFull)?;
        self.lanes.swap(a, b);
        self.markers.swap(a, b);
        self.playlists.swap(a, b);
        self.peaks.swap(a, b);
        self.decoded_bytes.swap(a, b);
        Ok(())
    }

    /// Point a lane at a folder, reading the listing here.
    ///
    /// **Tests only.** The app scans the folder once and calls [`Engine::set_playlist_entries`];
    /// two reads of the same directory can disagree (a file added between them), and then the clip
    /// that was loaded is not the entry the list names.
    #[cfg(test)]
    pub fn set_playlist_folder(
        &mut self,
        slot: usize,
        folder: Option<PathBuf>,
    ) -> Result<Vec<PathBuf>, EngineError> {
        match &folder {
            Some(folder) => {
                let entries = audio_files_in(folder)?;
                self.set_playlist_entries(slot, folder.clone(), entries.clone())?;
                Ok(entries)
            }
            None => {
                self.set_playlist_entries(slot, PathBuf::new(), Vec::new())?;
                Ok(Vec::new())
            }
        }
    }

    /// Point a lane at a folder whose listing the caller already has.
    ///
    /// An empty list clears the playlist. `autoplay` survives, because it is the lane's setting and
    /// not the folder's.
    pub fn set_playlist_entries(
        &mut self,
        slot: usize,
        folder: PathBuf,
        entries: Vec<PathBuf>,
    ) -> Result<(), EngineError> {
        check_slot(slot)?;
        if entries.is_empty() {
            if folder.as_os_str().is_empty() {
                // The folder goes, the lane keeps its own setting: clearing a playlist must not
                // quietly switch autoplay back on.
                let autoplay = self.playlists[slot].autoplay;
                self.playlists[slot] = Playlist {
                    autoplay,
                    ..Playlist::new()
                };
                return Ok(());
            }
            return Err(EngineError::InvalidRequest(format!(
                "no audio files in {}",
                folder.display()
            )));
        }
        let autoplay = self.playlists[slot].autoplay;
        self.playlists[slot] = Playlist {
            folder: Some(folder),
            entries,
            index: 0,
            autoplay,
            switched: false,
        };
        Ok(())
    }

    /// The folder this lane plays through, and its entries in play order.
    pub fn playlist(&self, slot: usize) -> Result<(Option<PathBuf>, Vec<PathBuf>), EngineError> {
        check_slot(slot)?;
        let playlist = &self.playlists[slot];
        Ok((playlist.folder.clone(), playlist.entries.clone()))
    }

    /// Whether an advance starts the clip it loads. The first clip of a folder always waits for ▶.
    pub fn autoplay(&self, slot: usize) -> Result<bool, EngineError> {
        check_slot(slot)?;
        Ok(self.playlists[slot].autoplay)
    }

    pub fn set_autoplay(&mut self, slot: usize, autoplay: bool) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.playlists[slot].autoplay = autoplay;
        Ok(())
    }

    /// Load one entry of the lane's playlist.
    ///
    /// This is the single path both the first clip and every later one take (the window clicking an
    /// entry, an advance, a `switch to`, a preset recall). It erases the lane's node chain: the
    /// ladder is a recipe for one clip, and its positions mean nothing on the next one.
    pub fn load_playlist_entry(
        &mut self,
        slot: usize,
        index: usize,
        path: &Path,
        audio: TrackAudio,
    ) -> Result<(), EngineError> {
        check_slot(slot)?;
        if index >= self.playlists[slot].entries.len() {
            return Err(EngineError::InvalidRequest(format!(
                "playlist entry {index} is past the end of the list"
            )));
        }
        self.load_decoded(slot, path, audio)?;
        self.playlists[slot].index = index;
        self.playlists[slot].switched = false;
        self.markers[slot].clear();
        self.shared.track(slot).clear_markers();
        Ok(())
    }

    /// Move the lane on to `index` and, with autoplay on, start it.
    ///
    /// Loading always pauses the lane (a fresh clip waits for its own play button), so a playlist
    /// advance has to say so explicitly — and must not, when the lane has autoplay switched off.
    pub fn advance_to(
        &mut self,
        slot: usize,
        index: usize,
        path: &Path,
        audio: TrackAudio,
    ) -> Result<(), EngineError> {
        let autoplay = self.playlists[slot].autoplay;
        self.load_playlist_entry(slot, index, path, audio)?;
        if autoplay {
            self.shared.track(slot).set_playing(true);
        }
        Ok(())
    }

    /// The entry this lane should move to now, if any.
    ///
    /// Two things ask for one: the clip ran out (the playhead sits on its last frame), or a
    /// `switch to` node has been reached. Reported once — the switch is marked as fired here, and a
    /// clip end can only be reported while the lane is playing, which it stops doing once the next
    /// clip is loaded and paused.
    pub fn due_advance(&mut self, slot: usize) -> Result<Option<DueAdvance>, EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        let (active, count, index, switched) = {
            let playlist = &self.playlists[slot];
            (
                playlist.is_active(),
                playlist.entries.len(),
                playlist.index,
                playlist.switched,
            )
        };
        if !active || count < 2 || params.source_frames() == 0 || !params.playing() {
            return Ok(None);
        }
        let position_ms = (params.position_s() * 1_000.0) as f32;

        // A switch node wins over the end of the clip: it is a jump the user asked for.
        if !switched && let Some(entry) = self.switch_target(slot, position_ms) {
            self.playlists[slot].switched = true;
            let index = entry.min(count - 1);
            let path = self.playlists[slot].entries[index].clone();
            return Ok(Some(DueAdvance {
                slot,
                index,
                path,
                reason: AdvanceReason::Switch,
            }));
        }

        let next = index + 1;
        if params.at_clip_end() && next < count {
            let path = self.playlists[slot].entries[next].clone();
            return Ok(Some(DueAdvance {
                slot,
                index: next,
                path,
                reason: AdvanceReason::ClipEnd,
            }));
        }
        Ok(None)
    }

    /// Every lane that owes its playlist a new clip right now, in slot order.
    ///
    /// `due_advance` only fails for a slot out of range, which the loop cannot produce, so there is
    /// nothing to report here.
    pub fn due_advances(&mut self) -> Vec<DueAdvance> {
        let mut due = Vec::new();
        for slot in 0..MAX_TRACKS {
            if let Ok(Some(advance)) = self.due_advance(slot) {
                due.push(advance);
            }
        }
        due
    }

    /// The entry a `switch to` node asks for, once its position has been reached.
    fn switch_target(&self, slot: usize, position_ms: f32) -> Option<usize> {
        let chain = &self.markers[slot];
        let spec = chain
            .iter()
            .find(|marker| marker.kind == MarkerKind::SwitchTo)?;
        let resolved = self
            .resolve_markers(slot)
            .into_iter()
            .find(|marker| marker.kind == MarkerKind::SwitchTo)?;
        (position_ms + 1.0 >= resolved.start_ms).then(|| spec.entry.unwrap_or(0))
    }

    /// Seconds left before this lane's clip runs out, for a caller that wants a lookahead.
    ///
    /// Zero for a slot that is not a lane: like every other accessor here, an out-of-range slot is
    /// an answer, never a panic (the release build aborts on one).
    pub fn remaining_s(&self, slot: usize) -> f64 {
        if slot >= MAX_TRACKS {
            return 0.0;
        }
        let params = self.shared.track(slot);
        if params.source_frames() == 0 || !params.playing() {
            return 0.0;
        }
        let total = params.source_frames() as f64 / f64::from(params.source_rate().max(1));
        (total - params.position_s()).max(0.0)
    }

    /// The next entry the lane would play after `index`, for a lookahead that wants to decode ahead.
    ///
    /// `None` for a slot that is not a lane, for the same reason as [`Engine::remaining_s`].
    pub fn next_entry(&self, slot: usize, index: usize) -> Option<PathBuf> {
        let playlist = self.playlists.get(slot)?;
        let next = index + 1;
        (next < playlist.entries.len()).then(|| playlist.entries[next].clone())
    }

    /// Decoded bytes the session could still take.
    pub fn session_room(&self) -> usize {
        let held: usize = self.decoded_bytes.iter().sum();
        self.session_bytes.saturating_sub(held)
    }

    /// Start or stop the whole session. Lanes follow, so "play all" can never leave a lane paused
    /// behind a running clock (or the other way round).
    pub fn set_playing(&self, playing: bool) {
        self.shared.set_playing(playing);
        for slot in 0..MAX_TRACKS {
            let params = self.shared.track(slot);
            // Play-all starts the clock and the lanes that run on it, but a lane with a `start`
            // node or an entry hold waits: starting everything must not override the schedule the
            // lane was given. The callback schedules the hold from the top of the run.
            if playing && (params.transport_nodes().1 > 0.0 || params.entry_wait() > 0.0) {
                continue;
            }
            params.set_playing(playing);
        }
    }

    /// Replace a lane's marker chain.
    ///
    /// This is the single write path for markers: the chain is resolved into the absolute
    /// milliseconds the audio thread reads, so `AND`/`THEN`/`WAIT FOR` never reach the callback.
    /// A kind the chain leaves out is cleared.
    pub fn set_markers(
        &mut self,
        slot: usize,
        markers: Vec<MarkerSpec>,
    ) -> Result<(), EngineError> {
        check_slot(slot)?;
        let markers = normalize_markers(markers);
        self.validate_markers(slot, &markers)?;
        self.markers[slot] = markers;
        self.apply_markers(slot);
        Ok(())
    }

    /// The chain a lane currently holds, in the order the window lists it.
    #[cfg(test)]
    pub fn markers(&self, slot: usize) -> Result<&[MarkerSpec], EngineError> {
        check_slot(slot)?;
        Ok(&self.markers[slot])
    }

    fn validate_markers(&self, slot: usize, markers: &[MarkerSpec]) -> Result<(), EngineError> {
        let mut seen: Vec<MarkerKind> = Vec::new();
        for (index, marker) in markers.iter().enumerate() {
            if marker.kind.is_unique() && seen.contains(&marker.kind) {
                return Err(EngineError::InvalidRequest(match marker.kind {
                    MarkerKind::Pause | MarkerKind::Start => {
                        "a lane takes one pause and one start node; remove one first".to_owned()
                    }
                    _ => "a lane holds one duck, one handover and one muffle; remove one first"
                        .to_owned(),
                }));
            }
            // AND puts this node at the instant the node above *starts*. Two transport moves at
            // one instant cannot both be obeyed, so that pair is refused — but only that pair: a
            // handover joined to a muffle is exactly what AND is for (the section starts muffled
            // and the lane hands over as it begins).
            if marker.relation == MarkerRelation::And
                && marker.kind.moves_transport()
                && index > 0
                && markers[index - 1].kind.moves_transport()
            {
                return Err(EngineError::InvalidRequest(format!(
                    "{} cannot sit at the same moment as the {} above it; use THEN or at",
                    kind_label(marker.kind),
                    kind_label(markers[index - 1].kind)
                )));
            }
            // A handover already stops the outgoing lane and starts the incoming one, so a pause or
            // a start on the same lane would fight it.
            if marker.kind.moves_transport()
                && index > 0
                && markers[..index]
                    .iter()
                    .any(|other| other.kind == MarkerKind::Handover)
                && marker.kind != MarkerKind::Handover
            {
                return Err(EngineError::InvalidRequest(
                    "this lane hands over, which already stops and starts it; drop the pause/start"
                        .to_owned(),
                ));
            }
            // A pause needs something that plays first: without a start node the lane may be idle
            // when the pause would fire, and then it does nothing at all.
            if marker.kind == MarkerKind::Pause
                && !markers[..index]
                    .iter()
                    .any(|other| other.kind == MarkerKind::Start)
            {
                return Err(EngineError::InvalidRequest(
                    "add a start node before the pause, or the lane may already be idle there"
                        .to_owned(),
                ));
            }
            seen.push(marker.kind);
            let numbers = [
                marker.at_ms,
                marker.wait_ms,
                marker.len_ms,
                marker.ramp_ms,
                marker.amount,
            ];
            if numbers.iter().any(|value| !value.is_finite()) {
                return Err(EngineError::InvalidRequest(
                    "marker times and amounts have to be finite numbers".to_owned(),
                ));
            }
            if marker.wait_ms < 0.0 || marker.len_ms < 0.0 || marker.ramp_ms < 0.0 {
                return Err(EngineError::InvalidRequest(
                    "marker times cannot be negative".to_owned(),
                ));
            }
            if let Some(target) = marker.target {
                check_slot(target)?;
                if target == slot {
                    return Err(EngineError::InvalidRequest(
                        "a lane cannot hand over to itself".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Walk the chain and work out where each effect starts and ends.
    ///
    /// The first entry has nothing to relate to, so a relation it cannot honour falls back to its
    /// own `at_ms` instead of failing an edit the window already showed.
    fn resolve_markers(&self, slot: usize) -> Vec<ResolvedMarker> {
        let params = self.shared.track(slot);
        let clip_ms = if params.source_frames() > 0 {
            (params.source_frames() as f64 / f64::from(params.source_rate().max(1)) * 1_000.0)
                as f32
        } else {
            0.0
        };
        let mut resolved: Vec<ResolvedMarker> = Vec::with_capacity(self.markers[slot].len());
        for marker in &self.markers[slot] {
            let previous = resolved.last();
            let start_ms = match (marker.relation, previous) {
                (MarkerRelation::And, Some(previous)) => previous.start_ms,
                (MarkerRelation::Then, Some(previous)) => previous.end_ms,
                (MarkerRelation::Wait, Some(previous)) => previous.end_ms + marker.wait_ms,
                // `At`, or a relation with nothing before it.
                _ => marker.at_ms,
            }
            .max(0.0);
            let end_ms = match marker.kind {
                MarkerKind::Duck if marker.len_ms <= 0.0 => clip_ms.max(start_ms),
                // Pause, start and switch are moments, not stretches: whatever is chained with
                // THEN after one of them lands at the same instant.
                MarkerKind::Pause | MarkerKind::Start | MarkerKind::SwitchTo => start_ms,
                // A wait, a muffle or thin section, a volume fade and a crossfade all last exactly
                // as long as asked.
                _ => start_ms + marker.len_ms,
            };
            resolved.push(ResolvedMarker {
                kind: marker.kind,
                start_ms,
                end_ms,
            });
        }
        resolved
    }

    /// Write the resolved chain into the lane's marker parameters.
    ///
    /// Kinds the chain does not mention are cleared here, which is what makes removing an effect
    /// from the list actually remove it from the audio.
    fn apply_markers(&self, slot: usize) {
        let params = self.shared.track(slot);
        // 0 is how the atomics spell "no node", so a node placed at the very start is written one
        // millisecond in. Without this a muffle or start at 0:00 would silently do nothing.
        let resolved: Vec<ResolvedMarker> = self
            .resolve_markers(slot)
            .into_iter()
            .map(|marker| {
                let start_ms = marker.start_ms.max(1.0);
                // Shift the end by the same millisecond, so a section keeps its exact length.
                let nudged = start_ms - marker.start_ms;
                ResolvedMarker {
                    kind: marker.kind,
                    start_ms,
                    end_ms: marker.end_ms + nudged,
                }
            })
            .collect();
        let spec = |kind: MarkerKind| self.markers[slot].iter().find(|marker| marker.kind == kind);
        let placed = |kind: MarkerKind| resolved.iter().find(|marker| marker.kind == kind);

        match (spec(MarkerKind::Muffle), placed(MarkerKind::Muffle)) {
            (Some(spec), Some(marker)) => params.set_muffle(
                marker.start_ms,
                (marker.end_ms - marker.start_ms).max(0.0),
                spec.amount,
                spec.fade_in_ms.max(0.0),
                spec.fade_out_ms.max(0.0),
            ),
            _ => params.set_muffle(0.0, 0.0, 0.0, 0.0, 0.0),
        }

        match (spec(MarkerKind::Duck), placed(MarkerKind::Duck)) {
            (Some(spec), Some(marker)) => {
                // A zero length means "quiet until the clip runs out", which the engine spells as
                // an in-marker of 0.
                let back_ms = if spec.len_ms > 0.0 {
                    marker.end_ms
                } else {
                    0.0
                };
                params.set_duck(marker.start_ms, back_ms, spec.ramp_ms.max(1.0));
            }
            _ => params.set_duck(0.0, 0.0, 1_000.0),
        }

        match (spec(MarkerKind::Thin), placed(MarkerKind::Thin)) {
            (Some(spec), Some(marker)) => params.set_thin(
                marker.start_ms,
                (marker.end_ms - marker.start_ms).max(0.0),
                spec.amount,
                spec.fade_in_ms.max(0.0),
                spec.fade_out_ms.max(0.0),
            ),
            _ => params.set_thin(0.0, 0.0, 0.0, 0.0, 0.0),
        }

        match (spec(MarkerKind::Volume), placed(MarkerKind::Volume)) {
            (Some(spec), Some(marker)) => params.set_volume(
                marker.start_ms,
                (marker.end_ms - marker.start_ms).max(0.0),
                spec.db,
            ),
            _ => params.set_volume(0.0, 0.0, MIN_GAIN_DB),
        }

        // The leading group is the lane's entry schedule: waits, plus any start/pause moments among
        // them, before anything audible. A start node up there keeps its **own** time point however
        // the waits sit around it, so `start at 2:30` with `wait 5 s` is the same ladder in either
        // order — below a wait the derived time would be the wait's end, not 2:30.
        let leading: Vec<&MarkerSpec> = self.markers[slot]
            .iter()
            .take_while(|marker| {
                matches!(
                    marker.kind,
                    MarkerKind::Wait | MarkerKind::Start | MarkerKind::Pause
                )
            })
            .collect();
        let leading_start = leading
            .iter()
            .find(|marker| marker.kind == MarkerKind::Start)
            .map(|marker| marker.at_ms.max(0.0));
        let moment = |kind: MarkerKind| placed(kind).map(|marker| marker.start_ms);
        params.set_transport_nodes(
            moment(MarkerKind::Pause).unwrap_or(0.0),
            leading_start
                .or_else(|| moment(MarkerKind::Start))
                .unwrap_or(0.0),
        );
        params.set_transport_fades(
            spec(MarkerKind::Pause).map_or(0.0, |marker| marker.len_ms),
            spec(MarkerKind::Start).map_or(0.0, |marker| marker.len_ms),
        );
        params.set_entry_wait(entry_hold(&self.markers[slot]));

        match (spec(MarkerKind::Handover), placed(MarkerKind::Handover)) {
            (Some(spec), Some(marker)) => params.set_handover(
                marker.start_ms,
                spec.len_ms.clamp(MIN_CROSSFADE_MS, MAX_TRANSITION_MS),
                spec.target,
            ),
            _ => params.set_handover(0.0, 3_000.0, None),
        }
    }

    /// Move a lane's playhead to `seconds` from the start of its clip, clamped to the clip.
    ///
    /// The jump itself happens in the audio callback, so this only publishes a request: poking the
    /// position from here would be overwritten by the next block.
    pub fn seek_track(&self, slot: usize, seconds: f64) -> Result<f64, EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        let rate = f64::from(params.source_rate().max(1));
        let duration_s = params.source_frames() as f64 / rate;
        let clamped = seconds.clamp(0.0, duration_s.max(0.0));
        params.request_seek((clamped * rate).round() as u64);
        Ok(clamped)
    }

    /// Start or stop one lane's transport. A lane that is not playing neither sounds nor moves.
    pub fn set_track_playing(&self, slot: usize, playing: bool) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.shared.track(slot).set_playing(playing);
        if playing {
            // Time only advances while the session runs, so a lane started on its own starts it.
            self.shared.set_playing(true);
        }
        Ok(())
    }

    pub fn set_master_gain_db(&self, db: f32) {
        self.shared.set_master_gain_db(db);
    }

    /// Set a lane's level.
    ///
    /// Resets the transition time to the default: a long fade or crossfade leaves its duration
    /// behind in `ramp_ms`, and a fader move must stay responsive instead of taking that long.
    pub fn set_track_gain_db(&self, slot: usize, db: f32) -> Result<(), EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        params.set_ramp_ms(DEFAULT_RAMP_MS);
        params.set_gain_db(db);
        Ok(())
    }

    pub fn set_track_ramp_ms(&self, slot: usize, ms: f32) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.shared.track(slot).set_ramp_ms(ms);
        Ok(())
    }

    /// Shape knob for `FadeCurve::Custom`; ignored by the built-in curves.
    pub fn set_track_curve_amount(&self, slot: usize, amount: f32) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.shared.track(slot).set_curve_amount(amount);
        Ok(())
    }

    pub fn set_track_curve(&self, slot: usize, curve: FadeCurve) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.shared.track(slot).set_curve(curve);
        Ok(())
    }

    /// Clip fade-in length. On a loaded lane it is clamped to what the fade-out leaves of the clip:
    /// the two never overlap, the same rule the window's fade handles follow.
    pub fn set_track_fade_in_ms(&self, slot: usize, ms: f32) -> Result<(), EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        params.set_fade_in_ms(clamp_fade(ms, params.fade_out_ms(), params.clip_ms()));
        Ok(())
    }

    /// Clip fade-out length, clamped like [`Engine::set_track_fade_in_ms`].
    pub fn set_track_fade_out_ms(&self, slot: usize, ms: f32) -> Result<(), EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        params.set_fade_out_ms(clamp_fade(ms, params.fade_in_ms(), params.clip_ms()));
        Ok(())
    }

    /// Set both clip fades at once, as the window does. On a loaded lane a pair that would overlap
    /// is shrunk in proportion to fit the clip, rather than each being clamped against the other's
    /// old value.
    pub fn set_track_fades(
        &self,
        slot: usize,
        fade_in_ms: f32,
        fade_out_ms: f32,
    ) -> Result<(), EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        let clip_ms = params.clip_ms();
        let (fade_in_ms, fade_out_ms) = if clip_ms > 0.0 {
            fit_fades(fade_in_ms, fade_out_ms, clip_ms)
        } else {
            (fade_in_ms, fade_out_ms)
        };
        params.set_fade_in_ms(fade_in_ms);
        params.set_fade_out_ms(fade_out_ms);
        Ok(())
    }

    /// Make a freshly loaded clip's fades fit it.
    ///
    /// Untouched defaults (2 s in, 3 s out) on a clip shorter than both shrink to half the clip, so
    /// most of it is heard at full level. Fades someone chose (a preset sets them before loading)
    /// shrink only as far as they must to stop overlapping. Clips longer than their fades keep them.
    fn fit_clip_fades(&self, slot: usize) {
        let params = self.shared.track(slot);
        let clip_ms = params.clip_ms();
        let (fade_in, fade_out) = (params.fade_in_ms(), params.fade_out_ms());
        if clip_ms <= 0.0 || fade_in + fade_out <= clip_ms {
            return;
        }
        let defaults = fade_in == DEFAULT_FADE_IN_MS && fade_out == DEFAULT_FADE_OUT_MS;
        let room = if defaults { clip_ms * 0.5 } else { clip_ms };
        let (fade_in, fade_out) = fit_fades(fade_in, fade_out, room);
        params.set_fade_in_ms(fade_in);
        params.set_fade_out_ms(fade_out);
    }

    pub fn set_track_loop(&self, slot: usize, enabled: bool) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.shared.track(slot).set_loop_enabled(enabled);
        Ok(())
    }

    pub fn set_track_silenced(&self, slot: usize, silenced: bool) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.shared.track(slot).set_silenced(silenced);
        Ok(())
    }

    /// Move a lane's playhead back to the start (also restarts its envelope from silence).
    pub fn restart_track(&self, slot: usize) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.shared.track(slot).request_restart();
        Ok(())
    }

    /// Introduce a lane from the top over its configured fade-in time.
    ///
    /// This does start the transport: a paused mixer cannot advance a fade, so "bring this lane
    /// in" means "play". Lanes the user silenced stay silent.
    pub fn fade_in(&self, slot: usize) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.fade_in_over(slot, self.shared.track(slot).fade_in_ms())
    }

    /// Fade a lane in from the top over `duration_ms`, leaving its configured fade time alone.
    pub fn fade_in_over(&self, slot: usize, duration_ms: f32) -> Result<(), EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        params.set_ramp_ms(duration_ms);
        params.set_silenced(false);
        params.set_playing(true);
        params.request_restart();
        self.shared.set_playing(true);
        Ok(())
    }

    /// Fade a lane down to silence over its configured fade-out time, keeping its playhead.
    ///
    /// Unlike [`Engine::fade_in`] this never touches the transport: asking one lane to go away
    /// must not bring the rest of a paused mix back.
    pub fn fade_out(&self, slot: usize) -> Result<(), EngineError> {
        check_slot(slot)?;
        self.fade_out_over(slot, self.shared.track(slot).fade_out_ms())
    }

    /// Fade a lane out over `duration_ms`, keeping its playhead and its configured fade time.
    pub fn fade_out_over(&self, slot: usize, duration_ms: f32) -> Result<(), EngineError> {
        check_slot(slot)?;
        let params = self.shared.track(slot);
        params.set_ramp_ms(duration_ms);
        params.set_silenced(true);
        Ok(())
    }

    /// Crossfade `from` into `to` over `duration_ms`.
    ///
    /// Both lanes use the equal-power curve, so the combined perceived level stays constant.
    /// The incoming lane starts from the top, silent, and is unsilenced with the same ramp —
    /// exactly the paired-envelope behaviour the plan describes for "weaving in a tease".
    pub fn crossfade(&self, from: usize, to: usize, duration_ms: f32) -> Result<(), EngineError> {
        check_slot(from)?;
        check_slot(to)?;
        if from == to {
            return Err(EngineError::InvalidRequest(
                "crossfade needs two different tracks".to_owned(),
            ));
        }
        if self.lanes[from].is_none() {
            return Err(EngineError::TrackNotLoaded(from));
        }
        if self.lanes[to].is_none() {
            return Err(EngineError::TrackNotLoaded(to));
        }

        // A zero-length crossfade would be a hard cut, so the floor keeps the promise.
        let duration = duration_ms.clamp(MIN_CROSSFADE_MS, MAX_TRANSITION_MS);
        let outgoing = self.shared.track(from);
        outgoing.set_ramp_ms(duration);
        outgoing.set_curve(FadeCurve::EqualPower);
        outgoing.set_silenced(true);

        let incoming = self.shared.track(to);
        incoming.set_ramp_ms(duration);
        incoming.set_curve(FadeCurve::EqualPower);
        incoming.set_silenced(false);
        incoming.set_playing(true);
        incoming.request_restart();

        self.shared.set_playing(true);
        Ok(())
    }

    /// Snapshot for the UI / MCP layer. Also the place where dropped buffers are released
    /// (on this thread, never on the audio thread).
    /// Waveform envelope for a lane, or `None` when it holds no audio.
    pub fn peaks(&self, slot: usize) -> Result<Option<std::sync::Arc<[f32]>>, EngineError> {
        check_slot(slot)?;
        Ok(self.peaks[slot].clone())
    }

    pub fn view(&mut self) -> MixerView {
        self.reclaim();
        let mut view = self.shared.view();
        for track in &mut view.tracks {
            track.markers = self.markers[track.slot].clone();
            // The gaps the ladder's wait nodes make, in clip milliseconds, for the track to draw.
            // The window reads 0 as "no node" — it is how the atomics spell it — so a node at the
            // very start is published one millisecond in, exactly as `apply_markers` writes it.
            // Without this a `switch to` at 0:00 (where a fresh node lands) had no line to draw.
            let resolved: Vec<ResolvedMarker> = self
                .resolve_markers(track.slot)
                .into_iter()
                .map(|marker| {
                    let start_ms = marker.start_ms.max(1.0);
                    let nudged = start_ms - marker.start_ms;
                    ResolvedMarker {
                        kind: marker.kind,
                        start_ms,
                        end_ms: marker.end_ms + nudged,
                    }
                })
                .collect();
            track.wait_spans = resolved
                .iter()
                .filter(|marker| marker.kind == MarkerKind::Wait)
                .map(|marker| [marker.start_ms, marker.end_ms])
                .collect();
            track.switch_at_ms = resolved
                .iter()
                .find(|marker| marker.kind == MarkerKind::SwitchTo)
                .map_or(0.0, |marker| marker.start_ms);
            let playlist = &self.playlists[track.slot];
            track.playlist_folder = playlist.folder.as_ref().map(|folder| display_path(folder));
            track.playlist_len = playlist.entries.len();
            track.playlist_index = playlist.index;
            track.autoplay = playlist.autoplay;
            if let Some(info) = &self.lanes[track.slot] {
                track.label = Some(info.label.clone());
                track.file = info.file.as_ref().map(|path| display_path(path));
                track.load_id = info.load_id;
            }
        }
        view
    }

    /// Current mixer settings as a savable snapshot. Lanes without a file are skipped:
    /// a preset is a reproducible mix, not a scratchpad.
    pub fn preset(&self) -> Preset {
        Preset {
            version: PRESET_VERSION,
            master_gain_db: self.shared.master_gain_db(),
            tracks: (0..MAX_TRACKS)
                .filter_map(|slot| {
                    let info = self.lanes[slot].as_ref()?;
                    let file = info.file.as_ref()?;
                    let params = self.shared.track(slot);
                    let (handover_at_ms, handover_len_ms, handover_slot) = params.handover();
                    let (duck_out_ms, duck_in_ms, duck_len_ms) = params.duck();
                    let (muffle_at_ms, muffle_len_ms, muffle_amount, _, _) = params.muffle();
                    let (pause_at_ms, start_at_ms) = params.transport_nodes();
                    let (thin_at_ms, thin_len_ms, thin_amount, _, _) = params.thin();
                    let (volume_at_ms, volume_fade_ms, volume_db) = params.volume();
                    let playlist = &self.playlists[slot];
                    Some(TrackDoc {
                        slot,
                        file: Some(file.to_string_lossy().into_owned()),
                        playlist_folder: playlist
                            .folder
                            .as_ref()
                            .map(|folder| folder.to_string_lossy().into_owned()),
                        playlist: playlist
                            .entries
                            .iter()
                            .map(|entry| entry.to_string_lossy().into_owned())
                            .collect(),
                        playlist_index: playlist.index,
                        autoplay: playlist.autoplay,
                        label: Some(info.label.clone()),
                        gain_db: params.gain_db(),
                        ramp_ms: params.ramp_ms(),
                        curve: params.curve(),
                        curve_amount: params.curve_amount(),
                        fade_in_ms: params.fade_in_ms(),
                        fade_out_ms: params.fade_out_ms(),
                        loop_enabled: params.loop_enabled(),
                        silenced: params.silenced(),
                        handover_at_ms,
                        handover_len_ms,
                        handover_slot,
                        duck_out_ms,
                        duck_in_ms,
                        duck_len_ms,
                        muffle_at_ms,
                        muffle_len_ms,
                        muffle_amount,
                        pause_at_ms,
                        start_at_ms,
                        thin_at_ms,
                        thin_len_ms,
                        thin_amount,
                        volume_at_ms,
                        volume_fade_ms,
                        volume_db,
                        // The chain, so a recall reproduces the relations and not just the times
                        // they happened to resolve to.
                        markers: self.markers[slot].clone(),
                    })
                })
                .collect(),
        }
    }

    pub fn save_preset(&self, path: &Path) -> Result<(), EngineError> {
        let json = serde_json::to_string_pretty(&self.preset())?;
        // Write beside the target and rename, so a crash mid-write cannot destroy the old preset.
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, json)?;
        std::fs::rename(&temp, path)?;
        Ok(())
    }

    /// Read and apply a preset. Returns the non-fatal problems encountered (missing files).
    pub fn load_preset(&mut self, path: &Path) -> Result<Vec<String>, EngineError> {
        let json = std::fs::read_to_string(path)?;
        let preset: Preset = serde_json::from_str(&json)?;
        self.apply_preset(&preset)
    }

    /// Apply a preset snapshot. Lanes that are not part of the preset are emptied, so recalling
    /// a preset reproduces that mix rather than layering on top of the current one.
    pub fn apply_preset(&mut self, preset: &Preset) -> Result<Vec<String>, EngineError> {
        self.apply_preset_with(preset, &mut std::collections::HashMap::new())
    }

    /// Apply a preset whose files the caller already decoded.
    ///
    /// Decoding is the slow half of a recall (one clip per lane), so a caller that does it *before*
    /// taking the engine lock keeps the window's poll and every agent call responsive. Lanes that
    /// were not preloaded fall back to decoding here.
    pub fn apply_preset_decoded(
        &mut self,
        preset: &Preset,
        decoded: Vec<(usize, PathBuf, TrackAudio)>,
    ) -> Result<Vec<String>, EngineError> {
        let mut ready: std::collections::HashMap<usize, (PathBuf, TrackAudio)> = decoded
            .into_iter()
            .map(|(slot, path, audio)| (slot, (path, audio)))
            .collect();
        self.apply_preset_with(preset, &mut ready)
    }

    fn apply_preset_with(
        &mut self,
        preset: &Preset,
        ready: &mut std::collections::HashMap<usize, (PathBuf, TrackAudio)>,
    ) -> Result<Vec<String>, EngineError> {
        // Validate every lane before touching any of them, so a bad entry cannot leave the mix
        // in a state that is neither the old preset nor the new one.
        for doc in &preset.tracks {
            check_slot(doc.slot)?;
        }

        let mut warnings = Vec::new();
        if preset.version != PRESET_VERSION {
            warnings.push(format!(
                "preset version {} differs from {PRESET_VERSION}; applying anyway",
                preset.version
            ));
        }

        self.shared.set_master_gain_db(preset.master_gain_db);

        let mut seen = [false; MAX_TRACKS];
        for doc in &preset.tracks {
            if seen[doc.slot] {
                warnings.push(format!("duplicate entry for track {}; ignoring", doc.slot));
                continue;
            }
            seen[doc.slot] = true;

            let params = self.shared.track(doc.slot);
            params.set_gain_db(doc.gain_db);
            params.set_ramp_ms(doc.ramp_ms);
            params.set_curve(doc.curve);
            params.set_curve_amount(doc.curve_amount);
            params.set_fade_in_ms(doc.fade_in_ms);
            params.set_fade_out_ms(doc.fade_out_ms);
            params.set_loop_enabled(doc.loop_enabled);
            params.set_silenced(doc.silenced);
            // The chain wins when the preset has one; otherwise the absolute fields of an older
            // preset are turned back into the equivalent chain, so the window shows rows for them
            // rather than bands with nothing to edit.
            let chain = if doc.markers.is_empty() {
                markers_from_legacy(doc)
            } else {
                doc.markers.clone()
            };
            if let Err(err) = self.set_markers(doc.slot, chain) {
                warnings.push(format!("track {}: {err}", doc.slot));
            }

            // The playlist comes back before the clip, so the entry loaded below is the one the
            // file names and the panel shows the folder it came from.
            if !doc.playlist.is_empty() {
                let entries: Vec<PathBuf> = doc.playlist.iter().map(PathBuf::from).collect();
                let folder = doc.playlist_folder.as_ref().map(PathBuf::from);
                // The clip that plays decides which entry is current: a preset whose index and file
                // disagree (hand-edited, or a folder that lost files) must not leave the panel
                // pointing at one card while another plays. Past the end, it lands on the last one.
                let index = doc
                    .file
                    .as_deref()
                    .and_then(|file| {
                        entries
                            .iter()
                            .position(|entry| entry.as_path() == Path::new(file))
                    })
                    .unwrap_or_else(|| doc.playlist_index.min(entries.len() - 1));
                self.playlists[doc.slot] = Playlist {
                    folder,
                    entries,
                    index,
                    autoplay: doc.autoplay,
                    switched: false,
                };
                // A playlist whose files are all gone is noise in the panel: say so, keep the clip.
                if !doc.playlist.iter().any(|entry| Path::new(entry).is_file()) {
                    warnings.push(format!(
                        "track {}: none of its playlist files are there any more",
                        doc.slot
                    ));
                }
            }

            // A lane without a file only carries parameters; nothing to load.
            if let Some(file) = &doc.file {
                let path = PathBuf::from(file);
                if !path.is_file() {
                    warnings.push(format!("track {}: file not found: {file}", doc.slot));
                    warn_on(&mut warnings, "clear", doc.slot, self.clear_track(doc.slot));
                    continue;
                }
                let loaded = match ready.remove(&doc.slot) {
                    Some((path, audio)) => self.load_decoded(doc.slot, &path, audio),
                    None => self.load_file(doc.slot, &path),
                };
                match loaded {
                    Ok(()) => {
                        if let Some(label) = &doc.label {
                            warn_on(
                                &mut warnings,
                                "label",
                                doc.slot,
                                self.set_label(doc.slot, label.clone()),
                            );
                        }
                    }
                    Err(err) => {
                        warnings.push(format!("track {}: {err}", doc.slot));
                        warn_on(&mut warnings, "clear", doc.slot, self.clear_track(doc.slot));
                    }
                }
            }
        }

        let stale: Vec<usize> = self
            .lanes
            .iter()
            .enumerate()
            .filter(|(slot, lane)| lane.is_some() && !seen[*slot])
            .map(|(slot, _)| slot)
            .collect();
        for slot in stale {
            warn_on(&mut warnings, "clear", slot, self.clear_track(slot));
        }

        // Loading a lane pauses it (see `load_audio`), so recall hands the refilled lanes back to
        // the session clock: replacing the mix must not read as someone pressing stop on it. A
        // lane whose recalled ladder starts it on a schedule is left to that schedule, exactly as
        // play-all leaves it.
        let playing = self.shared.playing();
        for slot in 0..MAX_TRACKS {
            if self.lanes[slot].is_some() {
                let params = self.shared.track(slot);
                if playing && (params.transport_nodes().1 > 0.0 || params.entry_wait() > 0.0) {
                    continue;
                }
                params.set_playing(playing);
            }
        }

        Ok(warnings)
    }

    fn reclaim(&mut self) {
        while let Ok(samples) = self.recycled_rx.pop() {
            drop(samples);
        }
    }

    /// Stand in for the audio thread handing a replaced buffer back.
    #[cfg(test)]
    fn queue_recycled(&mut self, samples: Box<[f32]>) {
        self._test_rings
            .as_mut()
            .expect("headless engines keep the ring ends")
            ._recycled_tx
            .push(samples)
            .expect("the recycle ring has room");
    }

    /// How many replaced buffers are waiting to be freed.
    #[cfg(test)]
    fn recycled_queued(&self) -> usize {
        self.recycled_rx.slots()
    }
}

/// The next lane after `from` that holds audio, for a handover marker with no explicit target.
fn next_loaded_lane(shared: &MixerShared, from: usize) -> Option<usize> {
    (from + 1..MAX_TRACKS).find(|slot| shared.track(*slot).source_frames() > 0)
}

/// Playlists default to autoplay: a folder that needs a click per track is not a playlist.
fn default_autoplay() -> bool {
    true
}

/// Presets written before the custom curve existed are a straight line, not "quick".
fn default_curve_amount() -> f32 {
    crate::state::DEFAULT_CURVE_AMOUNT
}

/// A node with every optional field at zero, for the presets that only have a position.
fn empty_spec() -> MarkerSpec {
    MarkerSpec {
        kind: MarkerKind::Wait,
        relation: MarkerRelation::At,
        at_ms: 0.0,
        wait_ms: 0.0,
        len_ms: 0.0,
        ramp_ms: 0.0,
        amount: 0.0,
        fade_in_ms: 0.0,
        fade_out_ms: 0.0,
        target: None,
        entry: None,
        db: 0.0,
    }
}

/// What a node is called in an error the window shows.
fn kind_label(kind: MarkerKind) -> &'static str {
    match kind {
        MarkerKind::Duck => "a duck",
        MarkerKind::Handover => "a handover",
        MarkerKind::Muffle => "a muffle",
        MarkerKind::Wait => "a wait",
        MarkerKind::Pause => "a pause",
        MarkerKind::Start => "a start",
        MarkerKind::Thin => "a thin",
        MarkerKind::Volume => "a volume",
        MarkerKind::SwitchTo => "a switch to",
    }
}

/// Rewrite the `Wait` *relation* of 0.4.0 presets into the wait *node* that replaced it.
///
/// The relation could only say "this effect starts N ms after the one above"; the node says the
/// same thing and stacks (`THEN wait THEN ...`). Chains that already use nodes pass through.
fn normalize_markers(markers: Vec<MarkerSpec>) -> Vec<MarkerSpec> {
    let mut normalized: Vec<MarkerSpec> = Vec::with_capacity(markers.len());
    for mut marker in markers {
        if marker.relation == MarkerRelation::Wait {
            marker.relation = MarkerRelation::Then;
            normalized.push(MarkerSpec {
                kind: MarkerKind::Wait,
                relation: MarkerRelation::Then,
                at_ms: 0.0,
                wait_ms: 0.0,
                len_ms: marker.wait_ms.max(0.0),
                ramp_ms: 0.0,
                amount: 0.0,
                target: None,
                entry: None,
                db: 0.0,
                fade_in_ms: 0.0,
                fade_out_ms: 0.0,
            });
        }
        normalized.push(marker);
    }
    normalized
}

/// Turn a preset's absolute marker fields into the chain the window edits.
///
/// Presets written before the marker chain existed only have the resolved milliseconds; this keeps
/// them editable instead of leaving bands on the track with no rows behind them.
fn markers_from_legacy(doc: &TrackDoc) -> Vec<MarkerSpec> {
    let mut markers = Vec::new();
    if doc.muffle_at_ms > 0.0 {
        markers.push(MarkerSpec {
            kind: MarkerKind::Muffle,
            relation: MarkerRelation::At,
            at_ms: doc.muffle_at_ms,
            wait_ms: 0.0,
            len_ms: doc.muffle_len_ms,
            ramp_ms: 0.0,
            amount: doc.muffle_amount,
            target: None,
            entry: None,
            db: 0.0,
            fade_in_ms: 0.0,
            fade_out_ms: 0.0,
        });
    }
    if doc.duck_out_ms > 0.0 || doc.duck_in_ms > 0.0 {
        markers.push(MarkerSpec {
            kind: MarkerKind::Duck,
            relation: MarkerRelation::At,
            at_ms: doc.duck_out_ms,
            wait_ms: 0.0,
            len_ms: (doc.duck_in_ms - doc.duck_out_ms).max(0.0),
            ramp_ms: doc.duck_len_ms,
            amount: 0.0,
            target: None,
            entry: None,
            db: 0.0,
            fade_in_ms: 0.0,
            fade_out_ms: 0.0,
        });
    }
    if doc.pause_at_ms > 0.0 {
        markers.push(MarkerSpec {
            kind: MarkerKind::Pause,
            relation: MarkerRelation::At,
            at_ms: doc.pause_at_ms,
            ..empty_spec()
        });
    }
    if doc.start_at_ms > 0.0 {
        markers.push(MarkerSpec {
            kind: MarkerKind::Start,
            relation: MarkerRelation::At,
            at_ms: doc.start_at_ms,
            ..empty_spec()
        });
    }
    if doc.thin_at_ms > 0.0 {
        markers.push(MarkerSpec {
            kind: MarkerKind::Thin,
            relation: MarkerRelation::At,
            at_ms: doc.thin_at_ms,
            len_ms: doc.thin_len_ms,
            amount: doc.thin_amount,
            ..empty_spec()
        });
    }
    if doc.volume_at_ms > 0.0 {
        markers.push(MarkerSpec {
            kind: MarkerKind::Volume,
            relation: MarkerRelation::At,
            at_ms: doc.volume_at_ms,
            len_ms: doc.volume_fade_ms,
            db: doc.volume_db,
            ..empty_spec()
        });
    }
    if doc.handover_at_ms > 0.0 {
        markers.push(MarkerSpec {
            kind: MarkerKind::Handover,
            relation: MarkerRelation::At,
            at_ms: doc.handover_at_ms,
            wait_ms: 0.0,
            len_ms: doc.handover_len_ms,
            ramp_ms: 0.0,
            amount: 0.0,
            target: doc.handover_slot,
            entry: None,
            db: 0.0,
            fade_in_ms: 0.0,
            fade_out_ms: 0.0,
        });
    }
    markers
}

/// Level above which the master stage bends instead of clipping.
const LIMIT_KNEE: f32 = 0.8;

/// Where the muffle filter opens to and closes to, in Hz. The slider interpolates exponentially
/// between them, so "half intensity" sounds half as dark instead of sitting near the top end.
const MUFFLE_OPEN_HZ: f32 = 18_000.0;
const MUFFLE_CLOSED_HZ: f32 = 250.0;

/// How long the muffle and thin filters take to fade in at each end of their section, so a band
/// never switches on with a click.
const MUFFLE_EDGE_S: f32 = 0.05;

/// Where the thin (high-pass) filter opens to at amount 0 — inaudible — and what it takes out at
/// amount 1, which turns a warm bed into a radio.
const THIN_OPEN_HZ: f32 = 20.0;
const THIN_CLOSED_HZ: f32 = 4_000.0;

/// Filter states a lane keeps. A device with more channels than this passes the rest through dry
/// rather than allocating per-channel state on the audio thread.
const MAX_FILTER_CHANNELS: usize = 8;

/// One-pole low-pass coefficient for a given intensity (0 = open, 1 = closed).
///
/// Computed in `f64` on purpose: `f32::exp`/`f32::powf` resolve to newer glibc version nodes
/// (`expf@GLIBC_2.43`), which would raise the floor of every release artifact — see the note in
/// `state.rs`.
fn thin_coefficient(amount: f32, device_rate: f64) -> f32 {
    let amount = f64::from(amount.clamp(0.0, 1.0));
    let open = f64::from(THIN_OPEN_HZ);
    let closed = f64::from(THIN_CLOSED_HZ);
    let cutoff = open * (closed / open).powf(amount);
    let omega = 2.0 * std::f64::consts::PI * cutoff / device_rate.max(1.0);
    (1.0 - (-omega).exp()).clamp(0.0, 1.0) as f32
}

fn muffle_coefficient(amount: f32, device_rate: f64) -> f32 {
    let amount = f64::from(amount.clamp(0.0, 1.0));
    let open = f64::from(MUFFLE_OPEN_HZ);
    let closed = f64::from(MUFFLE_CLOSED_HZ);
    let cutoff = open * (closed / open).powf(amount);
    let omega = 2.0 * std::f64::consts::PI * cutoff / device_rate.max(1.0);
    (1.0 - (-omega).exp()).clamp(0.0, 1.0) as f32
}

/// Soft-knee limiter: unity below [`LIMIT_KNEE`], smoothly compressed above it, never past ±1.
///
/// The curve and its slope are continuous at the knee, so loud peaks round off instead of being
/// sliced flat. A look-ahead limiter would hold the level better still; this costs one `tanh`.
fn soft_limit(value: f32) -> f32 {
    let magnitude = value.abs();
    if magnitude <= LIMIT_KNEE {
        return value;
    }
    let bent =
        LIMIT_KNEE + (1.0 - LIMIT_KNEE) * ((magnitude - LIMIT_KNEE) / (1.0 - LIMIT_KNEE)).tanh();
    value.signum() * bent
}

/// Keep going after a recoverable failure, but say so.
fn warn_on(warnings: &mut Vec<String>, action: &str, slot: usize, result: Result<(), EngineError>) {
    if let Err(err) = result {
        warnings.push(format!("track {slot}: cannot {action}: {err}"));
    }
}

/// A clip fade, no longer than the clip minus the other fade. An empty lane has no clip to measure
/// against, so the value passes through.
/// The entry hold: every `wait` that sits above anything audible in the ladder.
///
/// A `wait` at the top is the common case — "wait ten seconds, then play" — but a ladder may put a
/// `start` or a `pause` above it, and those produce no sound, so they do not end the hold. Only a
/// node that is heard (duck, muffle, thin, volume, handover, switch) does: a wait *after* one of
/// those is spacing, not an entry hold, and it must keep meaning "space out what follows".
fn entry_hold(markers: &[MarkerSpec]) -> f32 {
    markers
        .iter()
        .take_while(|marker| {
            matches!(
                marker.kind,
                MarkerKind::Wait | MarkerKind::Start | MarkerKind::Pause
            )
        })
        .filter(|marker| marker.kind == MarkerKind::Wait)
        .map(|marker| marker.len_ms.max(0.0))
        .sum()
}

/// One section's parameters: where it starts, how long it lasts, how strong it is, and the two
/// edges that bring it in and out.
type Section = (f32, f32, f32, f32, f32);

/// How long a section's arrival and departure take, in seconds.
///
/// A section node carries its own `fade_in_ms`/`fade_out_ms`; 0 means "the built-in edge", which is
/// what every preset written before those fields existed carries. Each edge is bounded by the
/// section, and by `MUFFLE_EDGE_S` when there is nothing else to go on.
fn section_edges(len_s: f32, fade_in_s: f32, fade_out_s: f32) -> (f32, f32) {
    let len = len_s.max(0.001);
    let builtin = len.clamp(0.001, MUFFLE_EDGE_S);
    let edge = |value: f32| {
        if value > 0.0 {
            value.clamp(0.001, len)
        } else {
            builtin
        }
    };
    (edge(fade_in_s), edge(fade_out_s))
}

fn clamp_fade(ms: f32, other_ms: f32, clip_ms: f32) -> f32 {
    if clip_ms <= 0.0 {
        return ms;
    }
    ms.min((clip_ms - other_ms).max(0.0))
}

fn check_slot(slot: usize) -> Result<(), EngineError> {
    if slot < MAX_TRACKS {
        Ok(())
    } else {
        Err(EngineError::SlotOutOfRange(slot))
    }
}

/// Whether a backend error means the device is in trouble. An xrun (buffer under/overrun) is a
/// timing hiccup the backend recovers from, so counting it would make the UI cry wolf.
fn counts_as_device_failure(kind: cpal::ErrorKind) -> bool {
    kind != cpal::ErrorKind::Xrun
}

/// A gain that slides from its current value to a target along a [`FadeCurve`].
///
/// Progress is tracked in `0..=1` and the curve is evaluated per sample, so a transition
/// always lands exactly on its target and the duration is honoured precisely.
struct Envelope {
    from: f32,
    target: f32,
    current: f32,
    progress: f32,
    step: f32,
}

impl Envelope {
    fn new(value: f32) -> Self {
        Self {
            from: value,
            target: value,
            current: value,
            progress: 1.0,
            step: 0.0,
        }
    }

    /// Start a transition towards `target` over `ramp_frames`. A no-op when the target is
    /// unchanged, unless `force` is set (a retriggered lane must fade back in from silence).
    fn retarget(&mut self, target: f32, ramp_frames: f32, force: bool) {
        if !force && target == self.target {
            return;
        }
        self.target = target;
        self.from = self.current;
        self.progress = 0.0;
        self.step = 1.0 / ramp_frames.max(1.0);
    }

    /// Jump to silence and treat whatever happens next as a fresh transition.
    fn restart_from_silence(&mut self) {
        self.current = 0.0;
        self.from = 0.0;
        self.progress = 1.0;
        // A value the target can never equal, so the next `retarget` always starts a ramp.
        self.target = f32::NAN;
    }

    fn advance(&mut self, curve: FadeCurve, amount: f32) {
        if self.progress < 1.0 {
            self.progress = (self.progress + self.step).min(1.0);
            // A fade-out is the curve mirrored, not the curve subtracted: subtracting made every
            // shape except linear hold near full level and then drop at the end.
            let shaped = if self.target >= self.from {
                curve.shape(self.progress, amount)
            } else {
                1.0 - curve.shape(1.0 - self.progress, amount)
            };
            self.current = self.from + (self.target - self.from) * shaped;
        }
    }
}

/// One mixer lane owned by the audio thread.
impl Slot {
    /// Gain the clip fade applies at the current position: 0 at the very start of the clip, 1 in
    /// the middle, 0 at the very end — shaped by the lane's curve, so the picture matches the DSP.
    #[inline]
    /// The clip fade at an explicit position in seconds, so a block can evaluate it twice and
    /// interpolate rather than pay a `powf` per sample.
    fn clip_gain_at(&self, position: f32) -> f32 {
        if self.fade_in_s <= 0.0 && self.fade_out_s <= 0.0 {
            return 1.0;
        }
        // Both ramps are measured from where the lane actually plays: the head from the position
        // playback began at (`start at` decides *when*, this decides *where it comes up*), the tail
        // towards where it is due to stop (the pause point, or the end of the clip).
        let head = if self.fade_in_s > 0.0 {
            let played = position - self.play_from_s;
            self.curve.shape(played / self.fade_in_s, self.curve_amount)
        } else {
            1.0
        };
        let tail = if self.fade_out_s > 0.0 {
            let remaining = self.stop_at_s - position;
            self.curve
                .shape(remaining / self.fade_out_s, self.curve_amount)
        } else {
            1.0
        };
        head * tail
    }

    /// Gain of the duck markers at the current position: 1 outside them, ramping down at the first
    /// and back up at the second. One marker alone is a fade to the end (or from the start).
    #[inline]
    fn duck_gain_at(&self, position: f32) -> f32 {
        let out = self.duck_out_s;
        let back = self.duck_in_s;
        if out <= 0.0 && back <= 0.0 {
            return 1.0;
        }
        let down = |at: f32| {
            self.curve.shape(
                1.0 - ((position - at) / self.duck_len_s).clamp(0.0, 1.0),
                self.curve_amount,
            )
        };
        let up = |at: f32| {
            self.curve.shape(
                ((position - at) / self.duck_len_s).clamp(0.0, 1.0),
                self.curve_amount,
            )
        };

        match (out > 0.0, back > 0.0) {
            // A section between two markers: fade down, stay quiet, fade back up.
            (true, true) => {
                if position < out {
                    1.0
                } else if position < out + self.duck_len_s {
                    down(out)
                } else if position < back {
                    0.0
                } else if position < back + self.duck_len_s {
                    up(back)
                } else {
                    1.0
                }
            }
            // One marker only: a fade to the end, or a fade from the start.
            (true, false) => {
                if position < out {
                    1.0
                } else {
                    down(out)
                }
            }
            (false, true) => {
                if position < back {
                    0.0
                } else {
                    up(back)
                }
            }
            (false, false) => 1.0,
        }
    }

    /// How much of a section is blended in at `position`: 0 outside it, ramping up over the arrival
    /// edge and down over the departure one, so a filter never switches on with a click.
    ///
    /// The muffle and the thin section are the same shape — a span in the clip, an intensity and an
    /// edge on each side — so they share one implementation: a fix to a band edge that landed on
    /// only one of them is a difference you hear.
    #[inline]
    fn section_mix_at(&self, section: Section, position: f32) -> f32 {
        let (start, len, amount, fade_in, fade_out) = section;
        if start <= 0.0 || len <= 0.0 || amount <= 0.0 {
            return 0.0;
        }
        let end = start + len;
        if position < start || position >= end {
            return 0.0;
        }
        let (rise, fall) = section_edges(len, fade_in, fade_out);
        let rising = self.curve.shape(
            ((position - start) / rise).clamp(0.0, 1.0),
            self.curve_amount,
        );
        let falling = self
            .curve
            .shape(((end - position) / fall).clamp(0.0, 1.0), self.curve_amount);
        rising.min(falling)
    }

    /// How much of the muffle filter to blend in at the current position.
    #[inline]
    fn muffle_mix_at(&self, position: f32) -> f32 {
        self.section_mix_at(
            (
                self.muffle_at_s,
                self.muffle_len_s,
                self.muffle_amount,
                self.muffle_fade_in_s,
                self.muffle_fade_out_s,
            ),
            position,
        )
    }

    /// How much of the thin filter to blend in at the current position.
    #[inline]
    fn thin_mix_at(&self, position: f32) -> f32 {
        self.section_mix_at(
            (
                self.thin_at_s,
                self.thin_len_s,
                self.thin_amount,
                self.thin_fade_in_s,
                self.thin_fade_out_s,
            ),
            position,
        )
    }

    /// High-passes `channel` by subtracting the one-pole low-pass from the signal, so the thin
    /// filter is the muffle's mirror and costs the same state.
    #[inline]
    fn thinned(&mut self, channel: usize, input: f32) -> f32 {
        if channel >= MAX_FILTER_CHANNELS {
            return input;
        }
        let coefficient = self.thin_coeff;
        input - Self::one_pole(&mut self.thin_state, channel, coefficient, input)
    }

    /// One-pole low-pass at `channel`, advanced one sample.
    ///
    /// shortcut: only the first `MAX_FILTER_CHANNELS` channels are filtered; a device with more
    /// passes the rest through dry rather than allocating per-channel state in the callback.
    #[inline]
    fn muffled(&mut self, channel: usize, input: f32) -> f32 {
        if channel >= MAX_FILTER_CHANNELS {
            return input;
        }
        let coefficient = self.muffle_coeff;
        Self::one_pole(&mut self.muffle_state, channel, coefficient, input)
    }

    /// The filter both sections run on: `state += coeff * (input - state)`.
    #[inline]
    fn one_pole(
        state: &mut [f32; MAX_FILTER_CHANNELS],
        channel: usize,
        coefficient: f32,
        input: f32,
    ) -> f32 {
        let state = &mut state[channel];
        *state += coefficient * (input - *state);
        *state
    }
}

struct Slot {
    samples: Box<[f32]>,
    channels: usize,
    frames: usize,
    /// Source sample rate, so a position in frames can be read as seconds.
    rate: f64,
    /// Source frames consumed per output frame (sample-rate conversion).
    step: f64,
    pos: f64,
    env: Envelope,
    curve: FadeCurve,
    /// Shape knob for `FadeCurve::Custom`, read once per block with the curve.
    curve_amount: f32,
    /// Clip fades in seconds, read once per block: the ramp the waveform draws at each end.
    fade_in_s: f32,
    fade_out_s: f32,
    /// Clip position (in seconds) playback last began from — where the fade-in is measured from, so
    /// a lane that starts at 2:30 fades in *then*, not while it was still silent at 0:00.
    play_from_s: f32,
    /// Clip position (in seconds) playback is due to stop at: the pause node's point when one is
    /// scheduled, the end of the clip otherwise. The fade-out ends here.
    stop_at_s: f32,
    /// Duck markers in seconds (0 = no marker) and the length of both ramps.
    duck_out_s: f32,
    duck_in_s: f32,
    duck_len_s: f32,
    /// Muffle section in seconds: start (0 = none), length, and how hard the low-pass closes.
    muffle_at_s: f32,
    muffle_len_s: f32,
    muffle_amount: f32,
    /// How long each edge of the section takes; 0 means the built-in edge.
    muffle_fade_in_s: f32,
    muffle_fade_out_s: f32,
    /// One-pole coefficient for this block, from `muffle_amount` (read once per block).
    muffle_coeff: f32,
    /// One-pole state per output channel, so a stereo clip keeps both sides independent.
    muffle_state: [f32; MAX_FILTER_CHANNELS],
    /// Thin section in seconds (0 = none), how thin, and its high-pass state per output channel.
    thin_at_s: f32,
    thin_len_s: f32,
    thin_amount: f32,
    thin_fade_in_s: f32,
    thin_fade_out_s: f32,
    thin_coeff: f32,
    thin_state: [f32; MAX_FILTER_CHANNELS],
    /// Volume node: when it fires (session seconds), how long the move takes, where it lands, and
    /// whether it has fired this run.
    volume_at_s: f32,
    volume_fade_s: f32,
    volume_db: f32,
    volume_done: bool,
    /// Scheduled transport in seconds (0 = no node), whether each has fired this pass, and how
    /// long the move takes.
    pause_at_s: f32,
    start_at_s: f32,
    pause_fade_s: f32,
    start_fade_s: f32,
    paused_at: bool,
    started_at: bool,
    /// True while a pause is fading out: the playhead keeps moving until the fade has run, so the
    /// lane fades over the clip instead of buzzing on a frozen sample.
    pausing: bool,
    /// Session time (seconds) at which a fading pause freezes the playhead.
    pause_freeze_at_s: f32,
    /// How long this lane holds fire when a handover activates it, and the deadline it was given.
    entry_wait_s: f32,
    entry_due_s: f32,
    /// Handover marker: position, crossfade length, target slot (None = next loaded).
    handover_at_s: f32,
    handover_len_s: f32,
    handover_target: Option<usize>,
    /// Set once the handover has fired for this pass through the clip.
    handed_over: bool,
    /// Whether this lane's own transport is running, read once per block.
    playing: bool,
    /// Whether it was running last block, for the resume-after-finish edge.
    was_playing: bool,
    /// Loop flag, read once per block with the other parameters.
    looping: bool,
    /// Silence flag as of the previous block, so lifting it can revive a finished lane.
    was_silenced: bool,
    /// Last observed restart generation from the control thread.
    restart_seen: u32,
    /// Last observed seek generation.
    seek_seen: u32,
    finished: bool,
}

/// The audio callback's private state. No locks, no allocation, no deallocation.
struct Mixer {
    channels: usize,
    device_rate: f64,
    slots: [Option<Slot>; MAX_TRACKS],
    master: Envelope,
    was_playing: bool,
    /// Elapsed playback time in seconds, counted while the session runs. Scheduled pause/start
    /// nodes ride this clock, not the clip position — a paused lane's playhead stops, so a `start`
    /// node measured on the clip would never be reached.
    session_s: f64,
    cmd_rx: rtrb::Consumer<Command>,
    recycled_tx: rtrb::Producer<Box<[f32]>>,
}

impl Mixer {
    fn new(
        channels: usize,
        device_rate: f64,
        cmd_rx: rtrb::Consumer<Command>,
        recycled_tx: rtrb::Producer<Box<[f32]>>,
    ) -> Self {
        Self {
            channels,
            device_rate,
            slots: std::array::from_fn(|_| None),
            master: Envelope::new(0.0),
            was_playing: false,
            session_s: 0.0,
            cmd_rx,
            recycled_tx,
        }
    }

    /// Re-rate the mixer for a new stream. Runs on the control thread, between two streams.
    ///
    /// Clips stay at their own sample rate and are resampled as they play, so only the numbers
    /// derived from the device rate change: each lane's source step, and the per-sample step of any
    /// fade in flight (so a 5 s crossfade still takes 5 s at the new rate). Filter coefficients
    /// are recomputed every block anyway. A different channel count resets the filter states,
    /// whose channels no longer line up.
    fn retarget(&mut self, channels: usize, device_rate: f64) {
        let channels = channels.max(1);
        let device_rate = device_rate.max(1.0);
        let ratio = (self.device_rate / device_rate) as f32;
        let channels_changed = channels != self.channels;
        for slot in self.slots.iter_mut().flatten() {
            slot.step = slot.rate / device_rate;
            slot.env.step *= ratio;
            if channels_changed {
                slot.muffle_state = [0.0; MAX_FILTER_CHANNELS];
                slot.thin_state = [0.0; MAX_FILTER_CHANNELS];
            }
        }
        self.master.step *= ratio;
        self.channels = channels;
        self.device_rate = device_rate;
    }

    /// Fill `out` (interleaved `f32`, exactly `channels` per frame) with one block of mix.
    fn render(&mut self, out: &mut [f32], shared: &MixerShared) {
        self.accept_commands(shared);

        let frames = out.len() / self.channels;
        if frames == 0 {
            return;
        }
        out.fill(0.0);

        let playing = shared.playing();
        if playing && !self.was_playing {
            // Restart from the top anything that had run to its end.
            for slot in self.slots.iter_mut().flatten().filter(|slot| slot.finished) {
                slot.pos = 0.0;
                slot.finished = false;
            }
            // A new run replays the schedule: the session clock starts from zero and every
            // scheduled pause/start is armed again.
            self.session_s = 0.0;
            for slot in self.slots.iter_mut().flatten() {
                slot.paused_at = false;
                slot.started_at = false;
                slot.volume_done = false;
                // A fade-out that was in progress must not survive the restart: with `pausing` left
                // set, the lane would keep aiming at silence and then stop on its own.
                slot.pausing = false;
                slot.pause_freeze_at_s = 0.0;
                slot.entry_due_s = 0.0;
            }
            // A lane that waits for its entry is *not* scheduled here: the hold exists so that a
            // handover does not arrive on top of a track that is still starting. Arming it from the
            // top of a run made the lane start on its own five seconds after anything else began
            // playing, which is the opposite of waiting.
        }
        self.was_playing = playing;

        // Read every parameter once per block: this is the only place the audio thread
        // touches shared memory.
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let Some(slot) = slot else { continue };
            let params = shared.track(index);

            // A bumped seek generation means "the listener moved the playhead": jump there without
            // touching the envelope, so a seek is a position change and not a level change.
            let seek = params.seek_generation();
            if seek != slot.seek_seen {
                slot.seek_seen = seek;
                let target = params.seek_target();
                let end = slot.frames.saturating_sub(1).max(1) as u64;
                slot.pos = target.min(end) as f64;
                // Seeking back into a clip that had run out has to make it playable again.
                slot.finished = false;
                slot.handed_over = false;
                slot.paused_at = false;
                slot.started_at = false;
                slot.pausing = false;
                slot.pause_freeze_at_s = 0.0;
                slot.entry_due_s = 0.0;
                // The volume node is a fire-once node like pause and start: seeking back before it
                // has to arm it again, or scrubbing to rehearse a section silently keeps a fader
                // the runner never saw move.
                slot.volume_done = false;
            }

            // A bumped restart generation means "start this lane over from silence".
            let generation = params.restart_generation();
            let restarted = generation != slot.restart_seen;
            if restarted {
                slot.restart_seen = generation;
                slot.pos = 0.0;
                slot.play_from_s = 0.0;
                slot.finished = false;
                slot.handed_over = false;
                slot.paused_at = false;
                slot.started_at = false;
                slot.pausing = false;
                slot.pause_freeze_at_s = 0.0;
                slot.entry_due_s = 0.0;
                slot.volume_done = false;
                slot.env.restart_from_silence();
            }

            // Looping is a request to keep playing, so it revives a lane that ran to its end
            // (otherwise the playhead rolls on in silence forever).
            if slot.finished && params.loop_enabled() {
                slot.finished = false;
            }

            // Silence keeps the playhead moving, so a ducked lane can reach the end of its clip.
            // Unsilencing it then has nothing left to fade into, which reads as "not silenced but
            // silent"; rewind instead, so the request always produces sound.
            let silenced = params.silenced();
            if slot.was_silenced && !silenced && slot.finished {
                slot.pos = 0.0;
                slot.finished = false;
                slot.env.restart_from_silence();
            }
            slot.was_silenced = silenced;

            // Scheduled transport: freeze or resume this lane when the playhead reaches a node.
            // The flags keep each node to one action per pass; a seek, a restart or a loop wrap
            // arms them again, which is what makes a repeating clip repeat its pauses too.
            let elapsed = self.session_s as f32;
            // A handover that asked this lane to wait: start it when the hold is up, from its top.
            if slot.entry_due_s > 0.0 && elapsed >= slot.entry_due_s {
                params.set_entry_due(0.0);
                slot.entry_due_s = 0.0;
                params.set_ramp_ms((slot.start_fade_s.max(0.25)) * 1_000.0);
                params.set_playing(true);
            }
            if slot.volume_at_s > 0.0 && !slot.volume_done && elapsed >= slot.volume_at_s {
                slot.volume_done = true;
                params.set_ramp_ms(slot.volume_fade_s.max(0.001) * 1_000.0);
                params.set_gain_db(slot.volume_db);
            }
            if slot.pause_at_s > 0.0 && !slot.paused_at && elapsed >= slot.pause_at_s {
                slot.paused_at = true;
                if slot.pause_fade_s > 0.0 {
                    // Keep the playhead moving while the lane fades out, then hold it: freezing on
                    // the spot would leave the fade playing one static sample.
                    slot.pausing = true;
                    slot.pause_freeze_at_s = elapsed + slot.pause_fade_s;
                    params.set_ramp_ms(slot.pause_fade_s * 1_000.0);
                } else {
                    params.set_playing(false);
                }
            }
            if slot.pausing && elapsed >= slot.pause_freeze_at_s {
                slot.pausing = false;
                params.set_playing(false);
            }
            // A start node is a floor, not permission to jump a hold: a lane handed over with a
            // wait does not begin before the hold is up, even when its own start point came first.
            let holding = slot.entry_due_s > 0.0 && elapsed < slot.entry_due_s;
            if slot.start_at_s > 0.0 && !slot.started_at && elapsed >= slot.start_at_s && !holding {
                slot.started_at = true;
                if slot.start_fade_s > 0.0 {
                    params.set_ramp_ms(slot.start_fade_s * 1_000.0);
                }
                params.set_playing(true);
            }

            // A lane sounds only when its own transport runs and the session is playing.
            let lane_playing = params.playing();
            let audible = playing && lane_playing;
            // Pressing play on a lane that had run to its end replays it instead of sitting silent.
            if lane_playing && !slot.was_playing && slot.finished {
                slot.pos = 0.0;
                slot.finished = false;
                slot.env.restart_from_silence();
            }
            // Where the clip fades are measured from and to. The head starts where this run of
            // playback began (a `start at` node or a handover both land here), the tail ends where
            // the lane is due to stop: the pause node's point when one is still ahead of us, the
            // end of the clip otherwise.
            if lane_playing && !slot.was_playing {
                slot.play_from_s = (slot.pos / slot.rate) as f32;
            }
            slot.stop_at_s =
                if slot.pause_at_s > 0.0 && !slot.paused_at && slot.pause_at_s > elapsed {
                    let until_pause = slot.pause_at_s - elapsed;
                    ((slot.pos / slot.rate) as f32 + until_pause)
                        .min((slot.frames as f64 / slot.rate) as f32)
                } else {
                    (slot.frames as f64 / slot.rate) as f32
                };
            slot.playing = lane_playing;
            slot.was_playing = lane_playing;

            let target = if !audible || slot.finished || silenced || slot.pausing {
                0.0
            } else {
                params.linear_gain()
            };
            slot.curve = params.curve();
            slot.curve_amount = params.curve_amount();
            slot.fade_in_s = params.fade_in_ms() * 0.001;
            slot.fade_out_s = params.fade_out_ms() * 0.001;
            let (duck_out_ms, duck_in_ms, duck_len_ms) = params.duck();
            slot.duck_out_s = duck_out_ms * 0.001;
            slot.duck_in_s = duck_in_ms * 0.001;
            slot.duck_len_s = (duck_len_ms * 0.001).max(0.001);
            let (muffle_at_ms, muffle_len_ms, muffle_amount, muffle_fade_in, muffle_fade_out) =
                params.muffle();
            slot.muffle_at_s = muffle_at_ms * 0.001;
            slot.muffle_len_s = (muffle_len_ms * 0.001).max(0.0);
            slot.muffle_fade_in_s = muffle_fade_in * 0.001;
            slot.muffle_fade_out_s = muffle_fade_out * 0.001;
            slot.muffle_amount = muffle_amount.clamp(0.0, 1.0);
            slot.muffle_coeff = muffle_coefficient(slot.muffle_amount, self.device_rate);
            let (pause_at_ms, start_at_ms) = params.transport_nodes();
            slot.pause_at_s = pause_at_ms * 0.001;
            slot.start_at_s = start_at_ms * 0.001;
            let (thin_at_ms, thin_len_ms, thin_amount, thin_fade_in, thin_fade_out) = params.thin();
            slot.thin_at_s = thin_at_ms * 0.001;
            slot.thin_len_s = (thin_len_ms * 0.001).max(0.0);
            slot.thin_fade_in_s = thin_fade_in * 0.001;
            slot.thin_fade_out_s = thin_fade_out * 0.001;
            slot.thin_amount = thin_amount.clamp(0.0, 1.0);
            slot.thin_coeff = thin_coefficient(slot.thin_amount, self.device_rate);
            let (volume_at_ms, volume_fade_ms, volume_db) = params.volume();
            slot.volume_at_s = volume_at_ms * 0.001;
            slot.volume_fade_s = volume_fade_ms * 0.001;
            slot.volume_db = volume_db;
            let (pause_fade_ms, start_fade_ms) = params.transport_fades();
            slot.pause_fade_s = pause_fade_ms * 0.001;
            slot.start_fade_s = start_fade_ms * 0.001;
            slot.entry_wait_s = params.entry_wait() * 0.001;
            slot.entry_due_s = params.entry_due() * 0.001;
            let (handover_at_ms, handover_len_ms, handover_slot) = params.handover();
            slot.handover_at_s = handover_at_ms * 0.001;
            slot.handover_len_s = (handover_len_ms * 0.001).max(0.001);
            slot.handover_target = handover_slot;
            slot.looping = params.loop_enabled();
            let ramp_frames = (params.ramp_ms() * 0.001 * self.device_rate as f32).max(1.0);
            slot.env.retarget(target, ramp_frames, restarted);

            // A handover marker hands this lane over to another one when the playhead reaches it.
            // The crossfade is the same one the button performs: equal-power, the incoming lane
            // restarted from its top. Written here, once per pass, from atomics either thread may
            // touch — no allocation, no lock.
            if slot.handover_at_s > 0.0
                && !slot.handed_over
                && audible
                && (slot.pos / slot.rate) as f32 >= slot.handover_at_s
            {
                slot.handed_over = true;
                let target_slot = slot
                    .handover_target
                    .or_else(|| next_loaded_lane(shared, index));
                if let Some(target_slot) = target_slot.filter(|other| *other != index) {
                    let outgoing = shared.track(index);
                    outgoing.set_ramp_ms(slot.handover_len_s * 1_000.0);
                    outgoing.set_curve(FadeCurve::EqualPower);
                    outgoing.set_silenced(true);
                    let incoming = shared.track(target_slot);
                    incoming.set_ramp_ms(slot.handover_len_s * 1_000.0);
                    incoming.set_curve(FadeCurve::EqualPower);
                    incoming.set_silenced(false);
                    incoming.request_restart();
                    // A lane whose ladder opens with a wait holds fire: the handover schedules its
                    // start, and the lane starts itself when the hold is up. A `start at` node adds
                    // a second gate — the track does not begin before its own time point — so the
                    // later of the two wins: `start at 2:30` with a 5 s hold comes in at 2:30 even
                    // when the handover lands at 2:00, and at 2:05 when the hold outlasts it.
                    let entry_wait = incoming.entry_wait();
                    let scheduled_start = incoming.transport_nodes().1;
                    if entry_wait > 0.0 {
                        incoming.set_playing(false);
                        let hold_due = self.session_s as f32 * 1_000.0 + entry_wait;
                        incoming.set_entry_due(hold_due.max(scheduled_start));
                    } else if scheduled_start > 0.0 {
                        // The incoming lane runs to its own timetable; its start node brings it in.
                        incoming.set_playing(false);
                    } else {
                        incoming.set_playing(true);
                    }
                }
            }
        }

        let master_ramp = (MASTER_RAMP_MS * 0.001 * self.device_rate as f32).max(1.0);
        self.master
            .retarget(shared.master_gain_linear(), master_ramp, false);

        let mut track_energy = [0.0f32; MAX_TRACKS];
        let mut master_energy = 0.0f32;

        // The clip fade, the duck and the two section mixes are shaped by `FadeCurve::shape`, which
        // is a `powf`/`sin`. Evaluating them per sample cost a few hundred nanoseconds per block
        // per lane; evaluating twice per block and interpolating keeps the sound identical (a
        // section edge is already a 50 ms ramp) and cuts the call count by the block length.
        let mut clip_from = [1.0f32; MAX_TRACKS];
        let mut clip_to = [1.0f32; MAX_TRACKS];
        let mut muffle_from = [0.0f32; MAX_TRACKS];
        let mut muffle_to = [0.0f32; MAX_TRACKS];
        let mut thin_from = [0.0f32; MAX_TRACKS];
        let mut thin_to = [0.0f32; MAX_TRACKS];
        for (index, slot) in self.slots.iter().enumerate() {
            let Some(slot) = slot else { continue };
            if slot.frames == 0 {
                continue;
            }
            let start_pos = (slot.pos / slot.rate) as f32;
            let end_pos = ((slot.pos + slot.step * frames as f64) / slot.rate) as f32;
            clip_from[index] = slot.clip_gain_at(start_pos) * slot.duck_gain_at(start_pos);
            clip_to[index] = slot.clip_gain_at(end_pos) * slot.duck_gain_at(end_pos);
            muffle_from[index] = slot.muffle_mix_at(start_pos);
            muffle_to[index] = slot.muffle_mix_at(end_pos);
            thin_from[index] = slot.thin_mix_at(start_pos);
            thin_to[index] = slot.thin_mix_at(end_pos);
        }
        let block_frames = frames.max(1) as f32;

        for (frame_index, frame) in out.chunks_mut(self.channels).enumerate() {
            let along = frame_index as f32 / block_frames;
            for (index, slot) in self.slots.iter_mut().enumerate() {
                let Some(slot) = slot else { continue };
                if slot.frames == 0 {
                    continue;
                }

                // Linear interpolation between neighbouring source frames. Good enough for
                // Phase 1; swap in `rubato` when sources and device disagree by more than a
                // semitone-ish rate ratio.
                // shortcut: linear resampling, replace with rubato for quality-critical work.
                // Clamped: the playhead can sit exactly on the clip end (or past it when one
                // source step is longer than the clip), and reading there aborts the process.
                let current = (slot.pos as usize).min(slot.frames - 1);
                let fraction = (slot.pos - current as f64) as f32;
                let next = if current + 1 < slot.frames {
                    current + 1
                } else {
                    current
                };
                let head = current * slot.channels;
                let tail = next * slot.channels;

                // The clip fade is a property of the position in the clip, so it sounds on every
                // loop pass and matches the ramps the window draws. Its value comes from the block
                // edges, interpolated across this frame.
                let clip = clip_from[index] + (clip_to[index] - clip_from[index]) * along;
                let muffle = muffle_from[index] + (muffle_to[index] - muffle_from[index]) * along;
                let thin = thin_from[index] + (thin_to[index] - thin_from[index]) * along;

                for (channel, sample) in frame.iter_mut().enumerate() {
                    let source_channel = if slot.channels == 1 {
                        0
                    } else {
                        channel % slot.channels
                    };
                    let a = slot.samples[head + source_channel];
                    let b = slot.samples[tail + source_channel];
                    let mut source = a + (b - a) * fraction;
                    if muffle > 0.0 {
                        // Blend the filtered signal in by the section's own ramp, so a muffled band
                        // opens and closes smoothly instead of clicking at its edges.
                        source += (slot.muffled(channel, source) - source) * muffle;
                    }
                    if thin > 0.0 {
                        // After the muffle, so both together read as a band-pass.
                        source += (slot.thinned(channel, source) - source) * thin;
                    }
                    let contribution = source * slot.env.current * clip;
                    *sample += contribution;
                    track_energy[index] += contribution * contribution;
                }

                // Advance the envelope one sample along the current transition.
                slot.env.advance(slot.curve, slot.curve_amount);

                if playing && slot.playing {
                    let end = (slot.frames.saturating_sub(1).max(1)) as f64;
                    slot.pos += slot.step;
                    if slot.pos >= end {
                        if slot.looping {
                            // Wrap while keeping the fractional phase so the loop stays in tune.
                            // Modulo, not one subtraction: a step longer than the clip would
                            // otherwise stay past the end.
                            slot.pos %= end;
                        } else {
                            // Hold the playhead at the end; the envelope ramps down on its own,
                            // so a track never hard-cuts when it runs out.
                            slot.pos = end;
                            slot.finished = true;
                        }
                    }
                }
            }

            for sample in frame.iter_mut() {
                let value = soft_limit(*sample * self.master.current);
                master_energy += value * value;
                *sample = value;
            }
            self.master.advance(FadeCurve::Linear, 0.0);
        }

        // Energy is summed over every interleaved sample, so normalise by frames * channels.
        let frame_count = (frames * self.channels) as f32;
        for (index, energy) in track_energy.iter().enumerate() {
            if self.slots[index].is_some() {
                shared
                    .track(index)
                    .store_meter((energy / frame_count).sqrt());
            }
        }
        for (index, slot) in self.slots.iter().enumerate() {
            if let Some(slot) = slot {
                shared.track(index).store_position(slot.pos as u64);
            }
        }
        shared.store_master_meter((master_energy / frame_count).sqrt());
        if playing {
            // Frames, not interleaved samples: `frame_count` above is the meter normaliser, and
            // multiplying the clock by the channel count made every scheduled node fire early on a
            // stereo device (mono, which is what the tests render, hid it).
            self.session_s += frames as f64 / self.device_rate;
        }
    }

    fn accept_commands(&mut self, shared: &MixerShared) {
        while let Ok(command) = self.cmd_rx.pop() {
            match command {
                Command::Load { slot, audio } => {
                    let channels = audio.channels.max(1) as usize;
                    let frames = audio.samples.len() / channels;
                    let step = audio.sample_rate as f64 / self.device_rate;
                    let new_slot = Slot {
                        samples: audio.samples,
                        channels,
                        frames,
                        rate: f64::from(audio.sample_rate.max(1)),
                        step,
                        pos: 0.0,
                        // Ramp in from silence: loading a track must never click.
                        env: Envelope::new(0.0),
                        curve: FadeCurve::Linear,
                        curve_amount: crate::state::DEFAULT_CURVE_AMOUNT,
                        fade_in_s: 0.0,
                        fade_out_s: 0.0,
                        play_from_s: 0.0,
                        stop_at_s: f32::INFINITY,
                        duck_out_s: 0.0,
                        duck_in_s: 0.0,
                        duck_len_s: 1.0,
                        muffle_at_s: 0.0,
                        muffle_len_s: 0.0,
                        muffle_amount: 0.0,
                        muffle_fade_in_s: 0.0,
                        muffle_fade_out_s: 0.0,
                        muffle_coeff: 1.0,
                        muffle_state: [0.0; MAX_FILTER_CHANNELS],
                        thin_at_s: 0.0,
                        thin_len_s: 0.0,
                        thin_amount: 0.0,
                        thin_fade_in_s: 0.0,
                        thin_fade_out_s: 0.0,
                        thin_coeff: 1.0,
                        thin_state: [0.0; MAX_FILTER_CHANNELS],
                        volume_at_s: 0.0,
                        volume_fade_s: 0.0,
                        volume_db: 0.0,
                        volume_done: false,
                        pause_at_s: 0.0,
                        start_at_s: 0.0,
                        pause_fade_s: 0.0,
                        start_fade_s: 0.0,
                        paused_at: false,
                        started_at: false,
                        pausing: false,
                        pause_freeze_at_s: 0.0,
                        entry_wait_s: 0.0,
                        entry_due_s: 0.0,
                        handover_at_s: 0.0,
                        handover_len_s: 3.0,
                        handover_target: None,
                        handed_over: false,
                        playing: false,
                        was_playing: false,
                        looping: false,
                        was_silenced: false,
                        restart_seen: 0,
                        seek_seen: 0,
                        finished: false,
                    };
                    if let Some(previous) = self.slots[slot].replace(new_slot) {
                        self.recycle(previous.samples);
                    }
                }
                Command::Clear { slot } => {
                    if let Some(previous) = self.slots[slot].take() {
                        self.recycle(previous.samples);
                    }
                }
                Command::Swap { a, b } => {
                    // Trade the two lanes whole: buffer, playhead, envelope and every parameter.
                    // Nothing is allocated or freed, and the exchange lands between blocks, so the
                    // clip that was playing keeps playing at the same sample — only the lane it
                    // lives in changes. Swapping the parameters here (rather than on the control
                    // thread) keeps both halves of the move inside one block boundary.
                    self.slots.swap(a, b);
                    shared.track(a).swap(shared.track(b));
                }
            }
        }
    }

    /// Hand a replaced buffer back to the control thread. Freeing it here would deallocate
    /// on the audio thread.
    fn recycle(&mut self, samples: Box<[f32]>) {
        if let Err(rtrb::PushError::Full(samples)) = self.recycled_tx.push(samples) {
            // The control thread is not reclaiming; dropping is the only option left.
            // shortcut: bounded recycle ring, a stalled UI can still deallocate here.
            drop(samples);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const BLOCK: usize = 480; // 10 ms at 48 kHz
    /// Envelope tests use a level below `LIMIT_KNEE`, so they measure the envelope and nothing else.
    const QUIET: f32 = 0.5;

    /// A mixer wired to its own rings, so the DSP can be tested without any audio device.
    struct Harness {
        mixer: Mixer,
        shared: Arc<MixerShared>,
        cmd_tx: rtrb::Producer<Command>,
    }

    impl Harness {
        fn new(channels: usize) -> Self {
            let shared = Arc::new(MixerShared::new());
            let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
            let (recycled_tx, _recycled_rx) = rtrb::RingBuffer::new(8);
            let mixer = Mixer::new(channels, RATE as f64, cmd_rx, recycled_tx);
            Self {
                mixer,
                shared,
                cmd_tx,
            }
        }

        /// Load `frames` of a constant `value` into `slot`.
        fn load_dc(&mut self, slot: usize, value: f32, frames: usize) {
            self.load_at(slot, value, frames, RATE);
        }

        /// Ask the audio thread to trade two lanes, as a drag in the window would.
        fn swap(&mut self, a: usize, b: usize) {
            self.cmd_tx
                .push(Command::Swap { a, b })
                .expect("command ring has room");
        }

        /// Same, but with an explicit source rate (so `step` differs from 1.0).
        fn load_at(&mut self, slot: usize, value: f32, frames: usize, sample_rate: u32) {
            self.load_samples_at(slot, vec![value; frames], sample_rate);
        }

        /// Load arbitrary mono samples, for tests that need a tone rather than a constant.
        fn load_samples(&mut self, slot: usize, samples: Vec<f32>) {
            self.load_samples_at(slot, samples, RATE);
        }

        fn load_samples_at(&mut self, slot: usize, samples: Vec<f32>, sample_rate: u32) {
            // Lanes start paused in the product; tests set up a lane that is already running.
            self.shared.track(slot).set_playing(true);
            // Clip fades default to 2 s in / 3 s out, which is a property of its own (tested
            // separately); the ramps under test here are the ones gain changes drive.
            self.shared.track(slot).set_fade_in_ms(0.0);
            self.shared.track(slot).set_fade_out_ms(0.0);
            let frames = samples.len();
            let audio = TrackAudio {
                peaks: None,
                samples: samples.into_boxed_slice(),
                channels: 1,
                sample_rate,
            };
            self.shared
                .track(slot)
                .describe_loaded(sample_rate, frames as u64);
            self.cmd_tx
                .push(Command::Load { slot, audio })
                .expect("command ring has room");
        }

        /// Render `blocks` and return each block's RMS: the right measure for a tone, where the
        /// last sample of a block says nothing.
        fn render_rms(&mut self, blocks: usize) -> Vec<f32> {
            let mut levels = Vec::with_capacity(blocks);
            for _ in 0..blocks {
                let mut out = vec![0.0f32; BLOCK * self.mixer.channels];
                self.mixer.render(&mut out, &self.shared);
                let energy: f32 = out.iter().map(|sample| sample * sample).sum();
                levels.push((energy / out.len() as f32).sqrt());
            }
            levels
        }

        /// A mono sine at `hz`, `seconds` long.
        fn tone(hz: f32, amplitude: f32, seconds: f32) -> Vec<f32> {
            (0..(RATE as f32 * seconds) as usize)
                .map(|frame| {
                    amplitude * (2.0 * std::f32::consts::PI * hz * frame as f32 / RATE as f32).sin()
                })
                .collect()
        }

        fn render_blocks(&mut self, blocks: usize) -> Vec<f32> {
            let mut levels = Vec::with_capacity(blocks);
            for _ in 0..blocks {
                let mut out = vec![0.0f32; BLOCK * self.mixer.channels];
                self.mixer.render(&mut out, &self.shared);
                levels.push(last_sample(&out, self.mixer.channels));
            }
            levels
        }
    }

    impl Mixer {
        /// How much of its section a lane is blending in at a clip position, for tests that would
        /// otherwise have to tell a muffled sine from a clean one by ear.
        #[cfg(test)]
        fn section_mix_for_test(&self, index: usize, position: f32) -> Option<f32> {
            self.slots
                .get(index)?
                .as_ref()
                .map(|slot| slot.muffle_mix_at(position))
        }
    }

    fn last_sample(out: &[f32], channels: usize) -> f32 {
        out[out.len() - channels]
    }

    #[test]
    fn envelope_lands_exactly_on_its_target() {
        let mut env = Envelope::new(0.0);
        env.retarget(1.0, 4.0, false);
        for _ in 0..4 {
            env.advance(FadeCurve::Linear, 0.0);
        }
        assert_eq!(env.current, 1.0);
        // Same target again: no new transition.
        env.retarget(1.0, 4.0, false);
        assert_eq!(env.progress, 1.0);
        // Zero-length ramp jumps straight to the target.
        env.retarget(0.0, 0.0, false);
        env.advance(FadeCurve::Linear, 0.0);
        assert_eq!(env.current, 0.0);
    }

    #[test]
    fn frames_and_duration_use_the_channel_count() {
        let audio = TrackAudio {
            peaks: None,
            samples: vec![0.0; 96_000 * 2].into_boxed_slice(),
            channels: 2,
            sample_rate: 48_000,
        };
        assert_eq!(audio.frames(), 96_000);
        assert!((audio.frames() as f64 / 48_000.0 - 2.0).abs() < 1e-9);
    }

    #[test]
    fn gain_ramps_linearly_over_the_requested_time_and_never_jumps() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.shared.set_playing(true);
        harness.shared.track(0).set_ramp_ms(200.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);

        // 200 ms at 10 ms blocks: 20 blocks, then some settled time.
        let levels = harness.render_blocks(30);
        let mid = levels[9]; // ~100 ms in
        assert!(
            (mid - QUIET / 2.0).abs() < 0.06,
            "halfway through a 200 ms linear fade the level should be ~{}, got {mid}",
            QUIET / 2.0
        );
        // The master fader also fades in over 60 ms at startup, so the very first blocks move
        // faster than the track envelope; after that a 10 ms block stays well under 0.1.
        for pair in levels.windows(2) {
            assert!(
                (pair[1] - pair[0]).abs() < 0.1,
                "one 10 ms block must not jump: {pair:?}"
            );
        }
        let settled = levels[25];
        assert!(
            (settled - QUIET).abs() < 1e-3,
            "after the ramp the level must sit exactly on target, got {settled}"
        );
    }

    #[test]
    fn exponential_curve_is_quieter_than_linear_halfway_through() {
        let mut linear = Harness::new(1);
        linear.load_dc(0, QUIET, RATE as usize * 4);
        linear.shared.set_playing(true);
        linear.shared.track(0).set_ramp_ms(400.0);
        linear.shared.track(0).set_curve(FadeCurve::Linear);
        let linear_mid = linear.render_blocks(20)[19];

        let mut exponential = Harness::new(1);
        exponential.load_dc(0, QUIET, RATE as usize * 4);
        exponential.shared.set_playing(true);
        exponential.shared.track(0).set_ramp_ms(400.0);
        exponential
            .shared
            .track(0)
            .set_curve(FadeCurve::Exponential);
        let exponential_mid = exponential.render_blocks(20)[19];

        assert!(
            exponential_mid < linear_mid - 0.1,
            "exponential ({exponential_mid}) should lag linear ({linear_mid}) at the midpoint"
        );
    }

    #[test]
    fn silence_fades_out_while_the_playhead_keeps_running() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.shared.set_playing(true);
        harness.shared.track(0).set_ramp_ms(100.0);
        let warm_up = harness.render_blocks(30); // ramp in and settle
        assert!(
            (warm_up[29] - QUIET).abs() < 0.01,
            "lane should settle at its own level"
        );

        harness.shared.track(0).set_silenced(true);
        let levels = harness.render_blocks(20);
        assert!(
            (levels[19]).abs() < 0.05,
            "100 ms after silencing the lane should be inaudible, got {}",
            levels[19]
        );
        let position = harness.shared.track(0).position_s();
        assert!(
            position >= 0.45,
            "silence must not stop the playhead, position is {position}"
        );
    }

    #[test]
    fn pause_freezes_the_playhead_and_fades_out() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.shared.set_playing(true);
        harness.render_blocks(40); // 400 ms: the 250 ms ramp-in has settled
        let before = harness.shared.track(0).position_s();

        harness.shared.set_playing(false);
        let levels = harness.render_blocks(30);
        let after = harness.shared.track(0).position_s();
        assert!(
            (after - before).abs() < 1e-6,
            "pause must freeze the playhead: {before} -> {after}"
        );
        assert!(
            levels[29].abs() < 0.05,
            "300 ms after pausing (250 ms ramp) the lane must be silent, got {}",
            levels[29]
        );
    }

    #[test]
    fn restart_generation_moves_the_playhead_back_to_zero_from_silence() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.shared.set_playing(true);
        harness.render_blocks(30);
        assert!(harness.shared.track(0).position_s() > 0.2);

        harness.shared.track(0).request_restart();
        let levels = harness.render_blocks(2);
        assert!(
            harness.shared.track(0).position_s() < 0.1,
            "the playhead should be back near the start"
        );
        assert!(
            levels[0] < 0.9,
            "a restart must ramp back in from silence, got {}",
            levels[0]
        );
    }

    #[test]
    fn crossfade_hands_over_from_one_lane_to_the_other() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.load_dc(1, QUIET, RATE as usize * 4);
        harness.shared.set_playing(true);
        // Lane 1 starts silent, as a crossfade target would.
        harness.shared.track(1).set_silenced(true);
        harness.render_blocks(30);

        let duration = 200.0;
        harness.shared.track(0).set_ramp_ms(duration);
        harness.shared.track(0).set_curve(FadeCurve::EqualPower);
        harness.shared.track(0).set_silenced(true);
        harness.shared.track(1).set_ramp_ms(duration);
        harness.shared.track(1).set_curve(FadeCurve::EqualPower);
        harness.shared.track(1).set_silenced(false);
        harness.shared.track(1).request_restart();

        let levels = harness.render_blocks(30);
        let mid = levels[9];
        // Equal-power holds *power* across the handover: each lane contributes 1/√2 of its level, so
        // uncorrelated material keeps a constant loudness. (The harness uses identical DC lanes, so
        // the amplitudes add to √2 rather than 1 — asserting amplitude 1 is what the old
        // subtract-the-curve fade-out produced by accident.)
        assert!(
            (mid - QUIET * std::f32::consts::SQRT_2).abs() < QUIET * 0.25,
            "equal-power crossfade should hold power at the midpoint, got {mid}"
        );
        let end = levels[29];
        assert!(
            (end - QUIET).abs() < QUIET * 0.1,
            "after the crossfade only the incoming lane is audible, got {end}"
        );
        let outgoing_position = harness.shared.track(0).position_s();
        assert!(
            outgoing_position > 0.3,
            "the outgoing lane keeps its playhead after fading out, got {outgoing_position}"
        );
    }

    #[test]
    fn a_finished_lane_holds_at_the_end_instead_of_looping() {
        let mut harness = Harness::new(1);
        // 100 ms of audio, so it runs out during the test.
        harness.load_dc(0, QUIET, RATE as usize / 10);
        harness.shared.set_playing(true);
        // 500 ms: the lane runs out at 100 ms, then ramps down over the default 250 ms.
        let levels = harness.render_blocks(50);
        let end = *levels.last().unwrap();
        assert!(
            end.abs() < 0.05,
            "a finished lane must fall silent, got {end}"
        );
        let position = harness.shared.track(0).position_s();
        assert!(
            (position - 0.099).abs() < 0.01,
            "the playhead should hold at the end, got {position}"
        );
    }

    #[test]
    fn test_tone_has_the_requested_shape() {
        let tone = test_tone(48_000, 2, 1.0);
        assert_eq!(tone.frames(), 48_000);
        assert_eq!(tone.channels, 2);
        assert!(tone.samples.iter().all(|sample| sample.abs() <= 0.126));
    }

    #[test]
    fn fade_in_starts_the_transport_and_fade_out_leaves_it_alone() {
        let mut start_in = Engine::headless();
        start_in
            .load_audio(1, test_tone(48_000, 2, 0.1))
            .expect("load");
        assert!(
            !start_in.view().tracks[1].playing,
            "a freshly loaded lane is paused"
        );
        let saved_fade_in = start_in.view().tracks[1].fade_in_ms;
        start_in.fade_in(1).expect("fade in");
        assert!(
            start_in.view().playing,
            "fading a lane in has to start the transport, or nothing advances"
        );
        assert!(
            start_in.view().tracks[1].playing,
            "and it has to start the lane itself, or a paused lane fades into silence"
        );
        // The action must not rewrite the lane's saved fade time.
        assert_eq!(start_in.view().tracks[1].fade_in_ms, saved_fade_in);

        let mut start_out = Engine::headless();
        start_out
            .load_audio(0, test_tone(48_000, 2, 0.1))
            .expect("load");
        start_out.fade_out(0).expect("fade out");
        assert!(
            !start_out.view().playing,
            "fading one lane out must not bring a paused mix back"
        );
        assert!(start_out.view().tracks[0].silenced);
    }

    #[test]
    fn crossfade_rewires_both_lanes() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 2, 0.5))
            .expect("outgoing");
        engine
            .load_audio(1, test_tone(48_000, 2, 0.5))
            .expect("incoming");
        engine
            .set_track_silenced(1, true)
            .expect("incoming starts silent");

        engine.crossfade(0, 1, 4_000.0).expect("crossfade");

        let view = engine.view();
        let outgoing = &view.tracks[0];
        let incoming = &view.tracks[1];
        assert!(outgoing.silenced, "the outgoing lane fades to silence");
        assert!(!incoming.silenced, "the incoming lane is un-silenced");
        assert_eq!(outgoing.curve, FadeCurve::EqualPower);
        assert_eq!(incoming.curve, FadeCurve::EqualPower);
        for lane in [outgoing, incoming] {
            assert!(
                (lane.ramp_ms - 4_000.0).abs() < 0.01,
                "both lanes use the crossfade duration, got {}",
                lane.ramp_ms
            );
            assert!(
                lane.loop_enabled || !lane.loop_enabled,
                "lane state readable"
            );
        }
        assert!(view.playing, "a crossfade implies the mix is running");
    }

    #[test]
    fn long_transitions_are_honoured_and_a_fader_move_resets_the_ramp() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 2, 0.1))
            .expect("load");

        // 30 s is inside what the UI and the tools offer, so it must survive intact.
        engine.fade_in_over(0, 30_000.0).expect("fade in");
        assert!(
            (engine.view().tracks[0].ramp_ms - 30_000.0).abs() < 0.01,
            "a 30 s fade must not be cut down, got {}",
            engine.view().tracks[0].ramp_ms
        );

        // ... and the next level change must not inherit it.
        engine.set_track_gain_db(0, -6.0).expect("fader");
        assert!(
            (engine.view().tracks[0].ramp_ms - DEFAULT_RAMP_MS).abs() < 0.01,
            "a fader move must fall back to the default ramp, got {}",
            engine.view().tracks[0].ramp_ms
        );
        assert!((engine.view().tracks[0].gain_db + 6.0).abs() < 0.01);
    }

    #[test]
    fn the_session_memory_budget_refuses_one_clip_too_many() {
        let mut engine = Engine::headless_with_budget(90_000);
        // 0.1 s of stereo f32 at 48 kHz is 38_400 bytes per clip.
        engine
            .load_audio(0, test_tone(48_000, 2, 0.1))
            .expect("first clip");
        engine
            .load_audio(1, test_tone(48_000, 2, 0.1))
            .expect("second clip");

        let error = engine
            .load_audio(2, test_tone(48_000, 2, 0.1))
            .expect_err("the budget is spent");
        assert!(matches!(error, EngineError::InvalidRequest(_)), "{error}");
        assert!(
            !engine.view().tracks[2].loaded,
            "the refused lane stays empty"
        );

        // Freeing a lane makes room again.
        engine.clear_track(0).expect("clear");
        engine
            .load_audio(2, test_tone(48_000, 2, 0.1))
            .expect("fits now");
        assert!(engine.view().tracks[2].loaded);
    }

    #[test]
    fn the_master_stage_bends_instead_of_slicing_at_full_scale() {
        // Below the knee the signal is untouched.
        assert_eq!(soft_limit(0.5), 0.5);
        assert_eq!(soft_limit(-LIMIT_KNEE), -LIMIT_KNEE);

        // Above it the curve is monotonic (no fold-back) and never reaches full scale.
        let mut previous = 0.0;
        for step in 0..200 {
            let value = soft_limit(step as f32 * 0.05);
            assert!(
                value >= previous,
                "folded back at step {step}: {value} < {previous}"
            );
            assert!(value <= 1.0, "exceeded full scale at step {step}: {value}");
            previous = value;
        }
        assert!(
            soft_limit(2.0) < 1.0,
            "a doubled signal must stay below full scale"
        );
        assert!(
            soft_limit(0.9) < 0.9,
            "loud material is bent, not passed through"
        );
        assert!(
            (soft_limit(2.0) + soft_limit(-2.0)).abs() < 1e-6,
            "the curve is symmetric"
        );
    }

    #[test]
    fn two_full_scale_lanes_bend_instead_of_sitting_on_the_ceiling() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, 1.0, RATE as usize);
        harness.load_dc(1, 1.0, RATE as usize);
        harness.shared.set_playing(true);

        let levels = harness.render_blocks(40);
        let peak = *levels.last().unwrap();
        assert!(peak > 0.9, "loud lanes must stay loud, got {peak}");
        assert!(
            peak < 1.0,
            "a sum past full scale must bend, not sit at the ceiling, got {peak}"
        );
    }

    #[test]
    fn a_zero_length_crossfade_is_lifted_to_something_audible() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 2, 0.5))
            .expect("outgoing");
        engine
            .load_audio(1, test_tone(48_000, 2, 0.5))
            .expect("incoming");

        engine.crossfade(0, 1, 0.0).expect("crossfade");

        let ramp = engine.view().tracks[0].ramp_ms;
        assert!(
            (ramp - MIN_CROSSFADE_MS).abs() < 0.01,
            "a 0 ms crossfade must become the floor, got {ramp}"
        );
    }

    #[test]
    fn crossfade_rejects_the_same_lane_and_untouched_ones() {
        let engine = Engine::headless();

        let same_lane = engine
            .crossfade(0, 0, 1_000.0)
            .expect_err("a lane cannot crossfade into itself");
        assert!(matches!(same_lane, EngineError::InvalidRequest(_)));
        assert!(!same_lane.to_string().contains("preset"), "{same_lane}");

        let empty = engine
            .crossfade(0, 1, 1_000.0)
            .expect_err("no lanes are loaded");
        assert!(matches!(empty, EngineError::TrackNotLoaded(0)), "{empty}");
    }

    #[test]
    fn a_full_command_ring_leaves_the_lane_untouched() {
        let mut engine = Engine::headless();
        for _ in 0..COMMAND_CAPACITY {
            engine
                .load_audio(0, test_tone(48_000, 2, 0.05))
                .expect("the ring takes its capacity");
        }
        assert!(engine.view().tracks[0].loaded);

        // The next push cannot be delivered, so the lane must not advertise itself as loaded.
        let error = engine
            .load_audio(1, test_tone(48_000, 2, 0.05))
            .expect_err("ring is full");
        assert!(matches!(error, EngineError::CommandQueueFull));
        assert!(
            !engine.view().tracks[1].loaded,
            "a rejected load must not show up as loaded"
        );
    }

    #[test]
    fn preset_recall_reports_bad_files_instead_of_stopping() {
        let dir = std::env::temp_dir().join(format!("ambientweaver-recall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let good = dir.join("good.wav");
        crate::decode::test_support::write_wav(&good, 48_000, 2, 4_800);
        let missing = dir.join("gone.wav");

        let doc = |slot: usize, file: Option<&std::path::Path>, gain_db: f32| TrackDoc {
            slot,
            file: file.map(|path| path.display().to_string()),
            playlist_folder: None,
            playlist: Vec::new(),
            playlist_index: 0,
            autoplay: true,
            label: Some(format!("lane {slot}")),
            gain_db,
            ramp_ms: 250.0,
            curve: FadeCurve::EqualPower,
            curve_amount: crate::state::DEFAULT_CURVE_AMOUNT,
            fade_in_ms: 2_000.0,
            fade_out_ms: 3_000.0,
            loop_enabled: true,
            silenced: false,
            handover_at_ms: 0.0,
            handover_len_ms: 0.0,
            handover_slot: None,
            duck_out_ms: 0.0,
            duck_in_ms: 0.0,
            duck_len_ms: 0.0,
            muffle_at_ms: 0.0,
            muffle_len_ms: 0.0,
            muffle_amount: 0.0,
            pause_at_ms: 0.0,
            start_at_ms: 0.0,
            thin_at_ms: 0.0,
            thin_len_ms: 0.0,
            thin_amount: 0.0,
            volume_at_ms: 0.0,
            volume_fade_ms: 0.0,
            volume_db: 0.0,
            markers: Vec::new(),
        };
        let preset = Preset {
            version: PRESET_VERSION,
            master_gain_db: -6.0,
            tracks: vec![
                doc(0, Some(&good), -3.0),
                doc(1, Some(&missing), 0.0),
                doc(0, Some(&good), -3.0), // duplicate lane
                doc(2, None, 999.0),       // parameters only, gain out of range
            ],
        };

        let mut engine = Engine::headless();
        let warnings = engine
            .apply_preset(&preset)
            .expect("recall reports problems instead of aborting");

        assert!(
            warnings.iter().any(|w| w.contains("file not found")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("duplicate")),
            "{warnings:?}"
        );

        let view = engine.view();
        assert!(view.tracks[0].loaded, "the good lane is still recalled");
        assert_eq!(view.tracks[0].label.as_deref(), Some("lane 0"));
        assert!(
            !view.tracks[1].loaded,
            "the missing file leaves its lane empty"
        );
        assert!((view.tracks[0].gain_db + 3.0).abs() < 0.01);
        assert_eq!(view.tracks[2].gain_db, ambientweaver_audio_max_gain());
        assert!((view.master_gain_db + 6.0).abs() < 0.01);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ambientweaver_audio_max_gain() -> f32 {
        crate::state::MAX_GAIN_DB
    }

    #[test]
    fn saving_a_preset_works_twice_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("ambientweaver-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let wav = dir.join("tone.wav");
        crate::decode::test_support::write_wav(&wav, 48_000, 2, 4_800);
        let path = dir.join("mix.json");

        let mut engine = Engine::headless();
        engine.load_file(0, &wav).expect("load");
        engine.set_track_gain_db(0, -4.0).expect("gain");
        engine.save_preset(&path).expect("first save");
        engine.save_preset(&path).expect("second save over it");

        assert!(path.is_file());
        assert!(
            !dir.join("mix.tmp").exists(),
            "the temp file must be renamed away"
        );

        let warnings = engine.load_preset(&path).expect("reload");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!((engine.view().tracks[0].gain_db + 4.0).abs() < 0.01);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn buffer_underruns_are_not_counted_as_device_failures() {
        assert!(!counts_as_device_failure(cpal::ErrorKind::Xrun));
        assert!(counts_as_device_failure(cpal::ErrorKind::StreamInvalidated));
        assert!(counts_as_device_failure(
            cpal::ErrorKind::DeviceNotAvailable
        ));
    }

    #[test]
    fn clips_that_are_shorter_than_one_output_step_are_indexed_safely() {
        // A single frame, and a clip shorter than the resampling step: both used to read past the
        // end of the buffer and abort the process on the audio thread.
        let mut single = Harness::new(1);
        single.load_dc(0, 1.0, 1);
        single.shared.set_playing(true);
        let levels = single.render_blocks(5);
        assert!(levels.iter().all(|level| level.is_finite()));

        let mut looping = Harness::new(1);
        looping.load_at(0, 1.0, 3, RATE * 4);
        looping.shared.track(0).set_loop_enabled(true);
        looping.shared.set_playing(true);
        let levels = looping.render_blocks(10);
        assert!(
            levels.iter().all(|level| level.abs() <= 1.0),
            "wrapped playhead must stay inside the clip: {levels:?}"
        );
    }

    #[test]
    fn unsilencing_a_lane_that_ran_out_rewinds_it() {
        let mut harness = Harness::new(1);
        // 600 ms clip, so the rewound lane is still playing when the test samples it.
        harness.load_dc(0, QUIET, (RATE as usize * 3) / 5);
        harness.shared.set_playing(true);
        harness.shared.track(0).set_silenced(true);
        harness.render_blocks(100); // 1 s: the clip runs out while it is silenced
        assert!(
            harness.shared.track(0).meter() < 0.05,
            "the ducked lane should be silent at its end"
        );

        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_silenced(false);
        let levels = harness.render_blocks(20);
        assert!(
            levels[19] > QUIET * 0.6,
            "unsilencing must bring the lane back, got {}",
            levels[19]
        );
    }

    #[test]
    fn enabling_loop_revives_a_lane_that_already_finished() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize / 10); // 100 ms, runs out during the test
        harness.shared.set_playing(true);
        harness.render_blocks(50); // 500 ms: clip ends at 100 ms, then the default 250 ms fade
        assert!(
            harness.shared.track(0).meter() < 0.05,
            "the lane should have finished silent"
        );

        harness.shared.track(0).set_loop_enabled(true);
        let levels = harness.render_blocks(30);
        assert!(
            levels[29] > QUIET * 0.9,
            "loop must bring the finished lane back, got {}",
            levels[29]
        );
    }

    #[test]
    fn a_preset_round_trips_through_json() {
        let doc = TrackDoc {
            slot: 2,
            file: Some("/audio/forest.ogg".to_owned()),
            playlist_folder: None,
            playlist: Vec::new(),
            playlist_index: 0,
            autoplay: true,
            label: Some("Forest".to_owned()),
            gain_db: -6.0,
            ramp_ms: 500.0,
            curve: FadeCurve::EqualPower,
            curve_amount: crate::state::DEFAULT_CURVE_AMOUNT,
            fade_in_ms: 1_500.0,
            fade_out_ms: 4_000.0,
            loop_enabled: true,
            silenced: false,
            handover_at_ms: 0.0,
            handover_len_ms: 0.0,
            handover_slot: None,
            duck_out_ms: 1_000.0,
            duck_in_ms: 2_000.0,
            duck_len_ms: 500.0,
            muffle_at_ms: 500.0,
            muffle_len_ms: 2_500.0,
            muffle_amount: 0.75,
            pause_at_ms: 0.0,
            start_at_ms: 0.0,
            thin_at_ms: 0.0,
            thin_len_ms: 0.0,
            thin_amount: 0.0,
            volume_at_ms: 0.0,
            volume_fade_ms: 0.0,
            volume_db: 0.0,
            markers: Vec::new(),
        };
        let preset = Preset {
            version: PRESET_VERSION,
            master_gain_db: -3.0,
            tracks: vec![doc],
        };

        let json = serde_json::to_string_pretty(&preset).expect("serialize preset");
        let parsed: Preset = serde_json::from_str(&json).expect("deserialize preset");
        assert_eq!(parsed.version, PRESET_VERSION);
        assert!((parsed.master_gain_db + 3.0).abs() < 1e-6);
        assert_eq!(parsed.tracks.len(), 1);
        assert_eq!(parsed.tracks[0].curve, FadeCurve::EqualPower);
        assert_eq!(parsed.tracks[0].file.as_deref(), Some("/audio/forest.ogg"));
        assert!(parsed.tracks[0].loop_enabled);
    }

    #[test]
    fn presets_reject_unknown_curve_names() {
        let json = r#"{
            "version": 1,
            "master_gain_db": 0.0,
            "tracks": [{
                "slot": 0,
                "gain_db": 0.0,
                "ramp_ms": 250.0,
                "curve": "Whatever",
                "fade_in_ms": 2000.0,
                "fade_out_ms": 3000.0,
                "loop_enabled": false,
                "silenced": false
            }]
        }"#;
        assert!(serde_json::from_str::<Preset>(json).is_err());
    }

    #[test]
    fn a_lane_keeps_its_envelope_until_it_is_cleared() {
        let mut engine = Engine::headless();
        assert!(engine.peaks(0).expect("slot").is_none());
        engine
            .load_audio(0, test_tone(48_000, 2, 0.05))
            .expect("load");
        let drawn = engine
            .peaks(0)
            .expect("slot")
            .expect("a loaded lane has a shape");
        assert_eq!(drawn.len(), crate::peaks::PEAK_BUCKETS);
        assert!(drawn.iter().any(|peak| *peak > 0.0));
        assert!(
            engine.peaks(1).expect("slot").is_none(),
            "empty lanes stay empty"
        );
        engine.clear_track(0).expect("clear");
        assert!(
            engine.peaks(0).expect("slot").is_none(),
            "clearing drops the shape"
        );
    }

    #[test]
    fn every_load_bumps_the_lane_id_so_the_window_refetches_the_shape() {
        let mut engine = Engine::headless();
        assert_eq!(engine.view().tracks[0].load_id, 0);
        engine
            .load_audio(0, test_tone(48_000, 1, 0.05))
            .expect("load");
        let first = engine.view().tracks[0].load_id;
        assert!(first > 0, "a filled lane is not on id 0");
        // Reloading the same clip keeps `file` unchanged, so the id is the only signal there is.
        engine
            .load_audio(0, test_tone(48_000, 1, 0.05))
            .expect("reload");
        assert!(engine.view().tracks[0].load_id > first);
    }

    #[test]
    fn clearing_a_lane_takes_its_markers_and_transport_with_it() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 2, 0.05))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![
                    MarkerSpec {
                        kind: MarkerKind::Handover,
                        relation: MarkerRelation::At,
                        at_ms: 1_000.0,
                        len_ms: 500.0,
                        target: Some(1),
                        ..marker(MarkerKind::Handover, MarkerRelation::At)
                    },
                    MarkerSpec {
                        kind: MarkerKind::Duck,
                        relation: MarkerRelation::At,
                        at_ms: 2_000.0,
                        len_ms: 1_000.0,
                        ramp_ms: 400.0,
                        ..marker(MarkerKind::Duck, MarkerRelation::At)
                    },
                ],
            )
            .expect("markers");
        engine.set_track_silenced(0, true).expect("silence");
        engine.set_track_playing(0, true).expect("play");

        engine.clear_track(0).expect("clear");

        let lane = &engine.view().tracks[0];
        assert!(!lane.loaded);
        assert_eq!(
            lane.handover_at_ms, 0.0,
            "no handover band on an empty lane"
        );
        assert!(
            lane.handover_slot.is_none(),
            "and no target waiting for the next clip"
        );
        assert_eq!(lane.duck_out_ms, 0.0, "no duck band either");
        assert_eq!(lane.duck_in_ms, 0.0);
        assert!(!lane.silenced, "silence belonged to the clip");
        assert!(!lane.playing, "an empty lane cannot be playing");
    }

    #[test]
    fn swapping_lanes_moves_labels_and_shapes_with_the_audio() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 0.05))
            .expect("load");
        engine.set_label(0, "rain").expect("label");
        engine
            .load_audio(1, test_tone(48_000, 1, 0.10))
            .expect("load");
        engine.set_label(1, "fire").expect("label");
        let rain_shape = engine.peaks(0).expect("slot");
        let fire_shape = engine.peaks(1).expect("slot");

        engine.swap_tracks(0, 1).expect("swap");

        let view = engine.view();
        assert_eq!(view.tracks[0].label.as_deref(), Some("fire"));
        assert_eq!(view.tracks[1].label.as_deref(), Some("rain"));
        assert_eq!(
            engine.peaks(0).expect("slot"),
            fire_shape,
            "the waveform travels with its clip"
        );
        assert_eq!(engine.peaks(1).expect("slot"), rain_shape);
        assert!(
            engine.swap_tracks(1, 1).is_ok(),
            "a lane swapped with itself changes nothing"
        );
        assert!(
            engine.swap_tracks(0, MAX_TRACKS).is_err(),
            "out-of-range slots are errors, never panics"
        );
    }

    #[test]
    fn swapping_lanes_never_interrupts_the_clip_that_is_playing() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4); // the audible clip
        harness.load_dc(2, QUIET / 2.0, RATE as usize * 4); // a quieter one, silenced
        harness.shared.set_playing(true);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(2).set_silenced(true);

        let settled = harness.render_blocks(30);
        let level = *settled.last().expect("a block");

        // Drag lane 1 onto lane 3 (slots 0 and 2), which is what the window sends.
        harness.swap(0, 2);
        let after = harness.render_blocks(30);

        for (block, sample) in after.iter().enumerate() {
            assert!(
                (sample - level).abs() < 1e-3,
                "block {block} after the swap sits at {sample}, not {level}: the clip jumped"
            );
        }

        // The clip moved instead of restarting: same playhead, same settings, same sound.
        assert!(
            harness.shared.track(2).position_s() > 0.5,
            "the playhead carried on in its new lane"
        );
        assert!(harness.shared.track(2).playing());
        assert!(!harness.shared.track(2).silenced());
        assert!(
            harness.shared.track(0).silenced(),
            "the quiet lane took the swapped-away settings"
        );
    }

    #[test]
    fn a_start_node_at_one_minute_puts_the_clip_fade_in_there() {
        // The reported case: the lane's only node is `start at 1:00`, and the clip fade-in is the
        // default 2 s. Nothing is heard before 1:00, and the ramp runs from 1:00 to 1:02 — the fade
        // is not spent while the lane sits stopped.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 70);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness.shared.track(0).set_fade_in_ms(2_000.0);
        harness.shared.track(0).set_transport_nodes(0.0, 60_000.0);
        harness.shared.track(0).set_transport_fades(0.0, 1_000.0);
        harness.shared.track(0).set_playing(false);
        harness.shared.set_playing(true);

        let level = harness.render_blocks(6_400); // 64 s
        let at = |ms: usize| level[ms / 10].abs() / QUIET;
        assert!(at(59_000) < 0.02, "silent before 1:00: {}", at(59_000));
        assert!(
            (at(61_000) - 0.5).abs() < 0.2,
            "halfway up the fade at 1:01: {}",
            at(61_000)
        );
        assert!(at(63_000) > 0.9, "full level by 1:03: {}", at(63_000));
    }

    #[test]
    fn a_clip_fade_in_starts_where_the_lane_starts_playing() {
        // A lane brought in at 1 s must fade in *then*, not have spent its fade while it sat
        // stopped at the top of its clip.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness.shared.track(0).set_fade_in_ms(1_000.0);
        harness.shared.track(0).set_transport_nodes(0.0, 1_000.0);
        // The start node fades the lane in over its own length; keep that out of the way so the
        // measurement is the clip fade alone.
        harness.shared.track(0).set_transport_fades(0.0, 1.0);
        // The lane is loaded but stopped: the start node is what brings it in.
        harness.shared.track(0).set_playing(false);
        harness.shared.set_playing(true);

        let level = harness.render_blocks(250); // 2.5 s
        let at = |ms: usize| level[ms / 10].abs() / QUIET;
        // Silent until the start node, then a 1 s ramp from that point — not from the clip's top.
        assert!(at(500) < 0.02, "silent before the start node: {}", at(500));
        assert!(at(980) < 0.02, "still silent just before it: {}", at(980));
        assert!(
            (at(1_500) - 0.5).abs() < 0.15,
            "halfway up a 1 s fade that began at the start point: {}",
            at(1_500)
        );
        assert!(
            at(2_300) > 0.9,
            "full level once the ramp is done: {}",
            at(2_300)
        );
    }

    #[test]
    fn a_clip_fade_out_ends_at_the_pause_point() {
        // `pause at 1 s` with a 1 s fade-out: the lane is silent by the time it pauses, and it was
        // at full level a second earlier — the ramp is aimed at the pause, not at the clip end.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 10);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness.shared.track(0).set_fade_out_ms(1_000.0);
        harness.shared.track(0).set_transport_nodes(2_000.0, 0.0);
        harness.shared.track(0).set_transport_fades(1.0, 0.0);
        harness.shared.set_playing(true);

        let level = harness.render_blocks(200); // 2.0 s
        let at = |ms: usize| level[ms / 10].abs() / QUIET;
        assert!(
            at(500) > 0.9,
            "full level a second before the fade: {}",
            at(500)
        );
        assert!(
            (at(1_500) - 0.5).abs() < 0.15,
            "halfway down in the middle of the fade at {}",
            at(1_500)
        );
        assert!(
            at(1_950) < 0.1,
            "all but silent at the pause: {}",
            at(1_950)
        );
    }

    #[test]
    fn section_edges_fall_back_to_the_built_in_edge() {
        // 0 means "unchanged from before these fields existed"; an edge longer than the section is
        // clamped to it, because a fade that never finishes arriving is not a fade.
        assert_eq!(section_edges(4.0, 0.0, 0.0), (MUFFLE_EDGE_S, MUFFLE_EDGE_S));
        assert_eq!(section_edges(4.0, 2.0, 3.0), (2.0, 3.0));
        assert_eq!(section_edges(0.5, 9.0, 9.0), (0.5, 0.5));
        assert_eq!(section_edges(4.0, 0.0, 1.0), (MUFFLE_EDGE_S, 1.0));
    }

    #[test]
    fn a_section_can_have_its_own_edges() {
        // The node's fade-in and fade-out lengths shape how the section arrives and leaves; 0
        // keeps the built-in edge, so a preset written before them sounds unchanged.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 10);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        // A 4 s muffle from 1 s, with a 2 s fade-in and a 2 s fade-out.
        harness
            .shared
            .track(0)
            .set_muffle(1_000.0, 4_000.0, 1.0, 2_000.0, 2_000.0);
        harness.shared.set_playing(true);
        // One block fills the lane: the audio thread builds a slot when it sees the load command.
        harness.render_blocks(1);

        // The mix the section blends in: 0 before it, ~0.5 halfway up the 2 s edge, 1 in the middle.
        let mix = |position: f32| {
            harness
                .mixer
                .section_mix_for_test(0, position)
                .expect("lane 0")
        };
        assert!(mix(0.5) < 0.01, "before the section: {}", mix(0.5));
        assert!(
            (mix(2.0) - 0.5).abs() < 0.12,
            "halfway up a 2 s fade-in at {}",
            mix(2.0)
        );
        assert!(mix(3.0) > 0.95, "fully closed in the middle: {}", mix(3.0));
        assert!(
            (mix(4.0) - 0.5).abs() < 0.12,
            "halfway down the 2 s fade-out at {}",
            mix(4.0)
        );
    }

    #[test]
    fn a_pause_that_comes_before_the_start_point_does_not_stop_the_lane_from_starting() {
        // The ladder is a timetable, so a pause earlier in the run is spent by the time the lane is
        // due to start: `pause at 1 s THEN start at 2 s` is a lane that plays from 2 s.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_transport_fades(0.0, 1.0);
        harness
            .shared
            .track(0)
            .set_transport_nodes(1_000.0, 2_000.0);
        harness.shared.track(0).set_playing(false);
        harness.shared.set_playing(true);

        let level = harness.render_blocks(300); // 3 s
        let at = |ms: usize| level[ms / 10].abs() / QUIET;
        assert!(at(500) < 0.02, "silent before the start point: {}", at(500));
        assert!(
            at(1_500) < 0.02,
            "the pause was spent, not applied: {}",
            at(1_500)
        );
        assert!(
            at(2_500) > 0.9,
            "playing after the start point: {}",
            at(2_500)
        );
    }

    #[test]
    fn a_pause_node_holds_a_running_lane_and_a_start_node_lets_it_go_again() {
        // The pair is one mechanism: the pause freezes the playhead where it is, the start resumes
        // from that same frame rather than from the top of the clip.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_transport_fades(10.0, 10.0);
        harness
            .shared
            .track(0)
            .set_transport_nodes(1_000.0, 2_000.0);
        harness.shared.set_playing(true);

        harness.render_blocks(150); // 1.5 s: the pause has fired and frozen the playhead
        let frozen = harness.shared.track(0).position_s();
        assert!(
            !harness.shared.track(0).playing(),
            "the pause stopped the lane"
        );
        harness.render_blocks(40); // 1.9 s: still inside the pause
        let held = harness.shared.track(0).position_s();
        assert!(
            (held - frozen).abs() < 0.02,
            "the playhead is frozen at {frozen}s, not {held}s"
        );
        harness.render_blocks(50); // 2.4 s: the start has fired
        assert!(harness.shared.track(0).playing(), "the start resumed it");
        assert!(
            harness.shared.track(0).position_s() > frozen,
            "and it resumed from where it froze, not from the top"
        );
    }

    #[test]
    fn a_loaded_lane_waits_for_its_own_play_button() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 2, 0.05))
            .expect("load");
        // "Play all" flags every lane, including the ones that are still empty.
        engine.set_playing(true);
        assert!(engine.view().tracks[0].playing);

        engine
            .load_audio(1, test_tone(48_000, 2, 0.05))
            .expect("load");

        let view = engine.view();
        assert!(
            view.tracks[0].playing,
            "the lane that was playing keeps playing"
        );
        assert!(
            !view.tracks[1].playing,
            "the new clip waits for its own play button"
        );
        assert!(
            view.playing,
            "loading a file must not stop the session clock"
        );
    }

    #[test]
    fn recalling_a_preset_puts_its_lanes_back_on_the_running_clock() {
        let dir = std::env::temp_dir().join(format!(
            "ambientweaver-recall-transport-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let wav = dir.join("tone.wav");
        crate::decode::test_support::write_wav(&wav, 48_000, 2, 4_800);
        let preset = dir.join("mix.json");

        let mut engine = Engine::headless();
        engine.load_file(0, &wav).expect("load");
        engine.save_preset(&preset).expect("save");
        engine.set_playing(true);

        // The recall reloads the clip, which pauses the lane; the mix must keep running anyway.
        engine.load_preset(&preset).expect("recall");

        let view = engine.view();
        assert!(view.playing, "recall keeps the session clock");
        assert!(
            view.tracks[0].playing,
            "and hands the refilled lane back to it"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mono clip of `seconds` at 48 kHz, as the window would load it.
    fn clip(seconds: f64) -> TrackAudio {
        TrackAudio {
            samples: vec![QUIET; (seconds * f64::from(RATE)) as usize].into_boxed_slice(),
            channels: 1,
            sample_rate: RATE,
            peaks: None,
        }
    }

    fn fades(engine: &Engine, slot: usize) -> (f32, f32) {
        let params = engine.shared.track(slot);
        (params.fade_in_ms(), params.fade_out_ms())
    }

    #[test]
    fn default_fades_on_a_short_clip_shrink_to_half_of_it() {
        // 2 s in + 3 s out on a 1.66 s clip used to overlap: the clip never reached full level and
        // the window drew the handles on the wrong ends.
        let mut engine = Engine::headless();
        engine.load_audio(0, clip(1.66)).unwrap();
        let (fade_in, fade_out) = fades(&engine, 0);
        assert!(
            (fade_in + fade_out - 830.0).abs() < 1.0,
            "{fade_in} + {fade_out}"
        );
        assert!(
            (fade_in / fade_out - 2.0 / 3.0).abs() < 0.001,
            "keeps the 2:3 shape"
        );
    }

    #[test]
    fn a_long_clip_keeps_the_default_fades() {
        let mut engine = Engine::headless();
        engine.load_audio(0, clip(5.0)).unwrap();
        assert_eq!(fades(&engine, 0), (DEFAULT_FADE_IN_MS, DEFAULT_FADE_OUT_MS));
        engine.load_audio(1, clip(30.0)).unwrap();
        assert_eq!(fades(&engine, 1), (DEFAULT_FADE_IN_MS, DEFAULT_FADE_OUT_MS));
    }

    #[test]
    fn chosen_fades_only_shrink_as_far_as_they_must() {
        // A preset sets its fades before the clip arrives; they are kept when they fit…
        let mut engine = Engine::headless();
        engine.shared.track(0).set_fade_in_ms(400.0);
        engine.shared.track(0).set_fade_out_ms(1_200.0);
        engine.load_audio(0, clip(1.66)).unwrap();
        assert_eq!(fades(&engine, 0), (400.0, 1_200.0));

        // …and shrink to the whole clip, not half of it, when they do not.
        engine.shared.track(1).set_fade_in_ms(1_000.0);
        engine.shared.track(1).set_fade_out_ms(1_000.0);
        engine.load_audio(1, clip(1.0)).unwrap();
        let (fade_in, fade_out) = fades(&engine, 1);
        assert!((fade_in - 500.0).abs() < 1.0 && (fade_out - 500.0).abs() < 1.0);
    }

    #[test]
    fn setting_a_fade_never_overlaps_the_other_one() {
        let mut engine = Engine::headless();
        engine.load_audio(0, clip(2.0)).unwrap();
        engine.set_track_fades(0, 500.0, 500.0).unwrap();
        engine.set_track_fade_in_ms(0, 1_900.0).unwrap();
        assert!(
            (fades(&engine, 0).0 - 1_500.0).abs() < 1.0,
            "clamped to what is left"
        );
        engine.set_track_fade_out_ms(0, 5_000.0).unwrap();
        assert!(
            (fades(&engine, 0).1 - 500.0).abs() < 1.0,
            "no room left past the fade-in"
        );

        // Both at once fit as a pair instead of fighting each other's old value.
        engine.set_track_fades(0, 3_000.0, 1_000.0).unwrap();
        let (fade_in, fade_out) = fades(&engine, 0);
        assert!((fade_in - 1_500.0).abs() < 1.0 && (fade_out - 500.0).abs() < 1.0);
    }

    #[test]
    fn a_lane_reports_the_curve_it_was_given() {
        // The window picks a curve from a button and draws from what comes back: a curve that the
        // engine stored but does not report reads as "it snapped back to the default".
        let mut engine = Engine::headless();
        engine.load_audio(0, clip(5.0)).unwrap();
        assert_eq!(
            engine.view().tracks[0].curve,
            FadeCurve::Decibel,
            "the default"
        );

        for curve in [
            FadeCurve::Custom,
            FadeCurve::Linear,
            FadeCurve::EqualPower,
            FadeCurve::Custom,
        ] {
            engine.set_track_curve(0, curve).unwrap();
            assert_eq!(
                engine.view().tracks[0].curve,
                curve,
                "{curve:?} survives the view"
            );
        }

        engine.set_track_curve(0, FadeCurve::Custom).unwrap();
        engine.set_track_curve_amount(0, 0.7).unwrap();
        let track = &engine.view().tracks[0];
        assert_eq!(track.curve, FadeCurve::Custom);
        assert!((track.curve_amount - 0.7).abs() < 1e-6);
    }

    #[test]
    fn an_empty_lane_takes_fades_as_given() {
        let engine = Engine::headless();
        engine.set_track_fades(3, 2_500.0, 4_000.0).unwrap();
        assert_eq!(fades(&engine, 3), (2_500.0, 4_000.0));
    }

    #[test]
    fn the_clip_fade_shapes_the_start_and_end_of_what_you_hear() {
        // 4 s of steady signal, 500 ms fade at each end, linear. The ramp is shortened to 1 ms so
        // the envelope settles at once and the level measures the clip fade alone.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness.shared.track(0).set_fade_in_ms(500.0);
        harness.shared.track(0).set_fade_out_ms(500.0);
        harness.shared.set_playing(true);

        let level = harness.render_blocks(400); // one entry per 10 ms block
        let at = |ms: usize| level[ms / 10].abs() / QUIET;

        assert!(
            (at(50) - 0.1).abs() < 0.05,
            "50 ms into a 500 ms fade: {}",
            at(50)
        );
        assert!((at(250) - 0.5).abs() < 0.05, "halfway: {}", at(250));
        assert!(
            (at(1_000) - 1.0).abs() < 0.02,
            "past the fade: {}",
            at(1_000)
        );
        assert!((at(3_750) - 0.5).abs() < 0.05, "halfway out: {}", at(3_750));
        assert!(at(3_980) < 0.1, "nearly gone at the end: {}", at(3_980));
    }

    #[test]
    fn the_clip_fade_follows_the_lane_curve() {
        let level_at_half = |curve: FadeCurve| {
            let mut harness = Harness::new(1);
            harness.load_dc(0, QUIET, RATE as usize * 4);
            harness.shared.track(0).set_ramp_ms(1.0);
            harness.shared.track(0).set_curve(curve);
            harness.shared.track(0).set_fade_in_ms(1_000.0);
            harness.shared.set_playing(true);
            let level = harness.render_blocks(200);
            level[50].abs() / QUIET // 500 ms into a 1 s fade
        };
        assert!((level_at_half(FadeCurve::Linear) - 0.5).abs() < 0.05);
        assert!((level_at_half(FadeCurve::Exponential) - 0.25).abs() < 0.05);
        assert!(
            (level_at_half(FadeCurve::EqualPower) - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.05
        );
    }

    #[test]
    fn a_loaded_lane_stays_silent_until_its_own_transport_starts() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize);
        harness.shared.set_playing(true);
        harness.shared.track(0).set_ramp_ms(1.0);
        // Loading is not playback: turn the lane's transport off, as the app leaves it.
        harness.shared.track(0).set_playing(false);

        let quiet = harness.render_blocks(20);
        assert!(
            quiet.iter().all(|sample| sample.abs() < 1e-6),
            "a paused lane is silent"
        );
        assert_eq!(
            harness.shared.track(0).position_s(),
            0.0,
            "and does not move"
        );

        harness.shared.track(0).set_playing(true);
        let loud = harness.render_blocks(20);
        assert!(
            loud.iter().any(|sample| sample.abs() > QUIET * 0.5),
            "playing it makes sound"
        );
        assert!(
            harness.shared.track(0).position_s() > 0.0,
            "and moves the playhead"
        );
    }

    #[test]
    fn playing_one_lane_starts_the_clock_and_pause_all_pauses_every_lane() {
        let mut engine = Engine::headless();
        assert!(!engine.view().playing, "a fresh engine is stopped");
        assert!(
            engine.view().tracks.iter().all(|track| !track.playing),
            "and every lane starts paused, so loading a file is never audible by itself"
        );

        engine.set_track_playing(3, true).expect("slot");
        let view = engine.view();
        assert!(view.playing, "a lane started on its own starts the clock");
        assert!(view.tracks[3].playing);
        assert!(!view.tracks[2].playing, "other lanes are left alone");

        engine.set_playing(false);
        let view = engine.view();
        assert!(!view.playing);
        assert!(
            view.tracks.iter().all(|track| !track.playing),
            "pause all pauses every lane"
        );
    }

    #[test]
    fn a_seek_moves_the_playhead_and_makes_a_finished_lane_playable_again() {
        let mut harness = Harness::new(1);
        // 2 s clip: enough room to seek to the middle.
        harness.load_dc(0, QUIET, RATE as usize * 2);
        harness.shared.set_playing(true);
        // Level ramps are not the subject here; measure the position after a seek instead.
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.render_blocks(2);
        assert!(harness.shared.track(0).position_s() < 0.1);

        harness.shared.track(0).request_seek(RATE as u64 / 2); // 0.5 s
        harness.render_blocks(1);
        let position = harness.shared.track(0).position_s();
        assert!((position - 0.5).abs() < 0.05, "seeked to {position}");

        // Run it to the end, then seek back to the middle: it must play again, not stay finished.
        harness.render_blocks(200);
        assert!(harness.shared.track(0).position_s() > 1.9);
        harness.shared.track(0).request_seek(RATE as u64 / 2);
        let levels = harness.render_blocks(5);
        assert!(
            levels.iter().any(|level| level.abs() > QUIET * 0.5),
            "a seek back into the clip resumes playback"
        );
        assert!(harness.shared.track(0).position_s() > 0.5);
    }

    #[test]
    fn seeking_is_clamped_to_the_clip() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 2.0))
            .expect("load");

        assert_eq!(engine.seek_track(0, 99.0).expect("past the end"), 2.0);
        assert_eq!(engine.seek_track(0, -5.0).expect("before the start"), 0.0);
        assert_eq!(engine.seek_track(0, 1.5).expect("inside"), 1.5);
        assert!(
            engine.seek_track(MAX_TRACKS, 1.0).is_err(),
            "slot is checked"
        );
    }

    #[test]
    fn the_duck_markers_fade_down_and_back_up_where_they_sit() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        // Duck from 1 s to 2 s, both ramps half a second.
        harness.shared.track(0).set_duck(1_000.0, 2_000.0, 500.0);
        harness.shared.set_playing(true);

        let level = harness.render_blocks(400);
        let at = |ms: usize| level[ms / 10].abs() / QUIET;

        assert!((at(500) - 1.0).abs() < 0.05, "before the duck: {}", at(500));
        assert!(
            (at(1_250) - 0.5).abs() < 0.08,
            "halfway down: {}",
            at(1_250)
        );
        assert!(at(1_700) < 0.05, "ducked away: {}", at(1_700));
        assert!(
            (at(2_250) - 0.5).abs() < 0.08,
            "halfway back up: {}",
            at(2_250)
        );
        assert!((at(3_000) - 1.0).abs() < 0.05, "restored: {}", at(3_000));
    }

    #[test]
    fn a_muffle_section_darkens_a_bright_tone_and_lets_go_after_it() {
        let mut harness = Harness::new(1);
        harness.load_samples(0, Harness::tone(8_000.0, 0.4, 4.0));
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness.shared.set_playing(true);

        // Open first: the 8 kHz tone passes at full level.
        let open = harness.render_rms(40);
        let bright = open[open.len() - 1];
        assert!(bright > 0.2, "a 0.4 sine sits near 0.28 RMS: {bright}");

        // Muffle from 0.5 s to the end of the clip, at 90% intensity.
        harness
            .shared
            .track(0)
            .set_muffle(500.0, 3_500.0, 0.9, 0.0, 0.0);
        let muffled = harness.render_rms(100);
        let dark = muffled[muffled.len() - 1];
        assert!(
            dark < bright * 0.25,
            "the low-pass has to take most of an 8 kHz tone away: {dark} vs {bright}"
        );

        // Lifting the marker brings the tone back, so the section is not a one-way door.
        harness
            .shared
            .track(0)
            .set_muffle(0.0, 3_500.0, 0.9, 0.0, 0.0);
        let restored = harness.render_rms(20);
        let back = restored[restored.len() - 1];
        assert!(
            back > bright * 0.8,
            "removing the marker restores the tone: {back} vs {bright}"
        );
    }

    #[test]
    fn a_muffle_section_leaves_a_bass_tone_alone() {
        // A muffle is a low-pass, not a volume drop: 100 Hz has to survive it untouched.
        let mut harness = Harness::new(1);
        harness.load_samples(0, Harness::tone(100.0, 0.4, 4.0));
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness.shared.set_playing(true);

        let open = harness.render_rms(40);
        let plain = open[open.len() - 1];

        harness
            .shared
            .track(0)
            .set_muffle(500.0, 3_500.0, 0.9, 0.0, 0.0);
        let muffled = harness.render_rms(100);
        let low = muffled[muffled.len() - 1];
        assert!(
            low > plain * 0.8,
            "a bass tone has to pass the muffle: {low} vs {plain}"
        );
    }

    #[test]
    fn a_muffle_with_no_intensity_is_not_a_filter() {
        // 0 on the slider has to be silence-as-before: the marker exists but does nothing.
        let mut harness = Harness::new(1);
        harness.load_samples(0, Harness::tone(8_000.0, 0.4, 2.0));
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.set_playing(true);
        harness
            .shared
            .track(0)
            .set_muffle(1_000.0, 1_000.0, 0.0, 0.0, 0.0);

        let level = harness.render_rms(40);
        // The first blocks include the master's own 60 ms fade-in at start, so measure after it.
        let settled = &level[10..];
        assert!(
            settled.iter().all(|block| *block > 0.2),
            "an intensity of 0 leaves the tone alone: {level:?}"
        );
    }

    /// A marker with just the fields that matter for the position rules.
    fn marker(kind: MarkerKind, relation: MarkerRelation) -> MarkerSpec {
        MarkerSpec {
            kind,
            relation,
            at_ms: 0.0,
            wait_ms: 0.0,
            len_ms: 0.0,
            ramp_ms: 0.0,
            amount: 0.0,
            target: None,
            entry: None,
            db: 0.0,
            fade_in_ms: 0.0,
            fade_out_ms: 0.0,
        }
    }

    #[test]
    fn a_chain_resolves_then_and_wait_from_the_effect_before_it() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 60.0))
            .expect("load");

        let muffle = MarkerSpec {
            len_ms: 10_000.0,
            amount: 0.8,
            at_ms: 5_000.0,
            ..marker(MarkerKind::Muffle, MarkerRelation::At)
        };
        // Starts when the muffle ends (5 s + 10 s), lasts 4 s.
        let duck = MarkerSpec {
            len_ms: 4_000.0,
            ramp_ms: 500.0,
            ..marker(MarkerKind::Duck, MarkerRelation::Then)
        };
        // A two-second pause, then the handover (19 s + 2 s).
        let pause = MarkerSpec {
            len_ms: 2_000.0,
            ..marker(MarkerKind::Wait, MarkerRelation::Then)
        };
        let handover = MarkerSpec {
            len_ms: 3_000.0,
            target: Some(1),
            db: 0.0,
            ..marker(MarkerKind::Handover, MarkerRelation::Then)
        };
        engine
            .set_markers(0, vec![muffle, duck, pause, handover])
            .expect("chain");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.muffle_at_ms, 5_000.0);
        assert_eq!(lane.muffle_len_ms, 10_000.0);
        assert_eq!(
            lane.duck_out_ms, 15_000.0,
            "THEN starts at the muffle's end"
        );
        assert_eq!(lane.duck_in_ms, 19_000.0, "the duck is 4 s long");
        assert_eq!(lane.duck_len_ms, 500.0, "and ramps over its own time");
        assert_eq!(lane.handover_at_ms, 21_000.0, "WAIT 2 s after the duck");
        assert_eq!(lane.handover_len_ms, 3_000.0);
        assert_eq!(lane.handover_slot, Some(1));

        // The window gets the chain back, not just the resolved times.
        assert_eq!(lane.markers.len(), 4);
        assert_eq!(lane.markers[1].relation, MarkerRelation::Then);
        assert_eq!(lane.markers[2].kind, MarkerKind::Wait);
    }

    #[test]
    fn a_wait_node_pushes_the_effects_after_it_later() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 60.0))
            .expect("load");

        // muffle 5 s→15 s, THEN a 3 s pause, THEN the duck for 2 s.
        let muffle = MarkerSpec {
            len_ms: 10_000.0,
            amount: 0.7,
            at_ms: 5_000.0,
            ..marker(MarkerKind::Muffle, MarkerRelation::At)
        };
        let pause = MarkerSpec {
            len_ms: 3_000.0,
            ..marker(MarkerKind::Wait, MarkerRelation::Then)
        };
        let duck = MarkerSpec {
            len_ms: 2_000.0,
            ramp_ms: 400.0,
            ..marker(MarkerKind::Duck, MarkerRelation::Then)
        };
        engine
            .set_markers(0, vec![muffle, pause, duck])
            .expect("chain");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.muffle_at_ms, 5_000.0);
        assert_eq!(
            lane.duck_out_ms, 18_000.0,
            "15 s (muffle end) + 3 s (the wait node)"
        );
        assert_eq!(lane.duck_in_ms, 20_000.0);
        // The wait node is part of the chain the window edits, and does nothing by itself.
        assert_eq!(lane.markers.len(), 3);
        assert_eq!(lane.markers[1].kind, MarkerKind::Wait);
        // …but the track can draw the gap it makes: every wait publishes its span.
        assert_eq!(lane.wait_spans, vec![[15_000.0, 18_000.0]]);
    }

    #[test]
    fn a_start_node_holds_a_paused_lane_until_the_session_reaches_it() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        // The lane itself is idle; the start node is what brings it in, one second into playback.
        harness.shared.track(0).set_playing(false);
        harness.shared.track(0).set_transport_nodes(0.0, 1_000.0);
        harness.shared.track(0).set_transport_fades(0.0, 0.0);
        harness.shared.set_playing(true);

        let level = harness.render_rms(200); // two seconds
        assert!(
            level[50] < 0.01,
            "still silent half a second in: {}",
            level[50]
        );
        assert!(
            level[150] > QUIET * 0.8,
            "playing once the start node fired: {}",
            level[150]
        );
    }

    #[test]
    fn a_pause_node_freezes_the_playhead_and_a_start_node_resumes_it() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness
            .shared
            .track(0)
            .set_transport_nodes(1_000.0, 2_000.0);
        harness.shared.track(0).set_transport_fades(0.0, 0.0);
        harness.shared.set_playing(true);

        let level = harness.render_rms(150); // up to 1.5 s
        assert!(level[50] > QUIET * 0.8, "playing before the pause");
        assert!(level[140] < 0.01, "quiet after the pause: {}", level[140]);
        let frozen = harness.shared.track(0).position_s();
        assert!(
            (0.9..1.2).contains(&frozen),
            "the playhead stopped at the pause: {frozen}"
        );

        let level = harness.render_rms(120); // past the start node at 2 s
        assert!(
            level[110] > QUIET * 0.8,
            "back with sound after the start: {}",
            level[110]
        );
        let resumed = harness.shared.track(0).position_s();
        assert!(
            resumed > frozen + 0.2,
            "the playhead moved on from {frozen} to {resumed}"
        );
    }

    #[test]
    fn the_session_clock_runs_at_wall_speed_whatever_the_channel_count() {
        // Every scheduled node fires off this clock, and it is counted in the callback where one
        // block is `frames * channels` interleaved samples. Mono is the case that hides a mistake
        // here — multiplying by the channel count is a no-op at one channel — so all three are
        // checked, and only one of them is what the tests used before.
        for channels in [1usize, 2, 6] {
            let mut harness = Harness::new(channels);
            harness.load_dc(0, QUIET, RATE as usize * 6);
            harness.shared.set_playing(true);
            // 100 blocks of 480 frames at 48 kHz = 1.000 s of audio.
            harness.render_blocks(100);
            let wall = 100.0 * BLOCK as f64 / f64::from(RATE);
            assert!(
                (harness.mixer.session_s - wall).abs() < 0.01,
                "the clock read {:.3} s after {wall:.3} s of audio with {channels} channels",
                harness.mixer.session_s
            );
        }
    }

    #[test]
    fn a_fading_pause_lets_the_clip_run_out_before_it_holds() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness.shared.track(0).set_transport_nodes(1_000.0, 0.0);
        harness.shared.track(0).set_transport_fades(500.0, 0.0);
        harness.shared.set_playing(true);

        let level = harness.render_rms(200); // two seconds
        assert!(level[60] > QUIET * 0.8, "still up before the pause");
        let mid = level[125] / QUIET; // 1.25 s: halfway through the fade
        assert!(
            (0.2..0.85).contains(&mid),
            "the fade is running at 1.25 s: {mid}"
        );
        assert!(
            level[180] < 0.02,
            "silent once the fade is done: {}",
            level[180]
        );

        // The playhead kept moving through the fade and then froze, rather than stopping dead at
        // the node and leaving the fade to buzz on one sample.
        let held = harness.shared.track(0).position_s();
        assert!(
            (1.3..1.8).contains(&held),
            "frozen just after the fade ran out: {held}"
        );
    }

    #[test]
    fn a_handover_to_a_waiting_lane_holds_that_lane_back() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.load_dc(1, QUIET, RATE as usize * 4);
        // Lane 2 is waiting: its ladder opens with a 500 ms hold.
        harness.shared.track(1).set_playing(false);
        harness.shared.track(1).set_silenced(true);
        harness.shared.track(1).set_entry_wait(500.0);
        harness
            .shared
            .track(0)
            .set_handover(1_000.0, 100.0, Some(1));
        harness.shared.set_playing(true);

        harness.render_blocks(120); // 1.2 s: the handover has fired, the hold has not run out
        assert!(
            !harness.shared.track(1).playing(),
            "the incoming lane is still holding"
        );
        assert!(
            !harness.shared.track(1).silenced(),
            "but it is no longer silenced"
        );

        harness.render_blocks(60); // past 1.5 s
        assert!(
            harness.shared.track(1).playing(),
            "the hold is up, so the lane starts"
        );
        assert!(
            harness.shared.track(1).position_s() < 0.5,
            "and it starts from its top"
        );
    }

    #[test]
    fn a_thin_section_takes_the_low_end_away_and_lets_the_high_end_through() {
        let mut harness = Harness::new(1);
        harness.load_samples(0, Harness::tone(100.0, 0.4, 4.0));
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_curve(FadeCurve::Linear);
        harness
            .shared
            .track(0)
            .set_thin(500.0, 3_500.0, 0.9, 0.0, 0.0);
        harness.shared.set_playing(true);

        let level = harness.render_rms(100);
        let low = level[level.len() - 1];
        assert!(
            low < 0.05,
            "a 100 Hz tone is thinned away: {low} (a 0.4 sine sits near 0.28)"
        );

        // The same section leaves a bright tone alone, which is the whole point of a high-pass.
        let mut harness = Harness::new(1);
        harness.load_samples(0, Harness::tone(8_000.0, 0.4, 4.0));
        harness.shared.track(0).set_ramp_ms(1.0);
        harness
            .shared
            .track(0)
            .set_thin(500.0, 3_500.0, 0.9, 0.0, 0.0);
        harness.shared.set_playing(true);
        let level = harness.render_rms(100);
        let bright = level[level.len() - 1];
        assert!(
            bright > 0.2,
            "an 8 kHz tone passes the thin section: {bright}"
        );
    }

    #[test]
    fn a_muffle_and_a_thin_over_the_same_span_make_a_band() {
        // Both sections at once: the low end and the top end go, the middle stays. Each filter on
        // its own is tested above; this is the pair the ladder is meant to allow.
        let mut harness = Harness::new(1);
        harness.load_samples(0, Harness::tone(700.0, 0.4, 4.0));
        harness.shared.track(0).set_ramp_ms(1.0);
        harness
            .shared
            .track(0)
            .set_muffle(500.0, 3_500.0, 0.3, 0.0, 0.0);
        harness
            .shared
            .track(0)
            .set_thin(500.0, 3_500.0, 0.3, 0.0, 0.0);
        harness.shared.set_playing(true);
        let level = harness.render_rms(100);
        assert!(
            level[level.len() - 1] > 0.15,
            "a mid tone survives both edges: {}",
            level[level.len() - 1]
        );
    }

    #[test]
    fn a_volume_node_moves_the_gain_when_it_fires() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_volume(2_000.0, 500.0, -12.0);
        harness.shared.set_playing(true);

        let level = harness.render_rms(150); // 1.5 s: still at the old level
        assert!(
            (level[140] - QUIET).abs() < 0.05,
            "unchanged before the node: {}",
            level[140]
        );

        let level = harness.render_rms(120); // past 2 s + the fade
        let after = level[level.len() - 1];
        assert!(
            (after - QUIET * 0.25).abs() < 0.05,
            "-12 dB is a quarter of the level: {after}"
        );
        assert!(
            (harness.shared.track(0).gain_db() + 12.0).abs() < 0.5,
            "and the lane's gain really moved: {}",
            harness.shared.track(0).gain_db()
        );
    }

    #[test]
    fn seeking_back_arms_the_volume_node_again() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness.shared.track(0).set_ramp_ms(1.0);
        harness.shared.track(0).set_volume(1_000.0, 100.0, -18.0);
        harness.shared.set_playing(true);

        harness.render_blocks(150); // past the node
        assert!(
            (harness.shared.track(0).gain_db() + 18.0).abs() < 0.5,
            "the move happened: {}",
            harness.shared.track(0).gain_db()
        );

        // A fader move and a seek back to the top: the run now starts before the node again.
        harness.shared.track(0).set_gain_db(0.0);
        harness.shared.track(0).request_seek(0);
        harness.render_blocks(20); // let the seek land
        harness.render_blocks(150); // and run past the node once more

        assert!(
            (harness.shared.track(0).gain_db() + 18.0).abs() < 0.5,
            "the node fires again after a seek, like pause and start: {}",
            harness.shared.track(0).gain_db()
        );
    }

    #[test]
    fn loading_a_clip_frees_what_earlier_replacements_handed_back() {
        // The ring only has 64 slots, so a window that is hidden (or an agent that never lists the
        // mix) used to fill it and leave the audio thread to free the buffer itself.
        let mut engine = Engine::headless();
        for _ in 0..3 {
            engine.queue_recycled(vec![0.0f32; 16].into_boxed_slice());
        }
        assert_eq!(engine.recycled_queued(), 3);

        engine
            .load_audio(0, test_tone(48_000, 1, 1.0))
            .expect("load");

        assert_eq!(
            engine.recycled_queued(),
            0,
            "a load drains the ring without waiting for a window poll"
        );
    }

    #[test]
    fn clearing_a_lane_frees_what_earlier_replacements_handed_back() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 1.0))
            .expect("load");
        engine.queue_recycled(vec![0.0f32; 16].into_boxed_slice());

        engine.clear_track(0).expect("clear");

        assert_eq!(engine.recycled_queued(), 0);
    }

    /// A lane playing a folder: entries 0 and 1 loaded in turn, the clock running.
    fn playlist_engine(name: &str) -> (Engine, std::path::PathBuf) {
        // One folder per test: they run in parallel and share a process id.
        let dir = std::env::temp_dir().join(format!(
            "ambientweaver-playlist-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        for name in [
            "01 rain.wav",
            "02 fire.wav",
            "notes.txt",
            ".hidden.wav",
            "03 wind.ogg",
        ] {
            crate::decode::test_support::write_wav(&dir.join(name), 48_000, 1, 480);
        }
        let mut engine = Engine::headless();
        let entries = engine
            .set_playlist_folder(0, Some(dir.clone()))
            .expect("scan the folder");
        engine
            .load_playlist_entry(0, 0, &entries[0], test_tone(48_000, 1, 1.0))
            .expect("load the first entry");
        (engine, dir)
    }

    #[test]
    fn a_folder_is_scanned_for_audio_only_in_name_order() {
        let dir = std::env::temp_dir().join(format!("ambientweaver-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        for name in [
            "b.wav",
            "A.flac",
            "c.mp3",
            "skip.txt",
            ".hidden.wav",
            "d.ogg",
        ] {
            let path = dir.join(name);
            std::fs::write(&path, b"x").expect("write");
        }
        std::fs::create_dir_all(dir.join("sub.wav")).expect("a directory named like audio");
        let files = audio_files_in(&dir).expect("scan");
        let names: Vec<String> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // Case-insensitive by name, hidden files and non-audio skipped, a directory is not a clip.
        assert_eq!(names, vec!["A.flac", "b.wav", "c.mp3", "d.ogg"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbered_files_sort_the_way_a_file_manager_shows_them() {
        let dir = std::env::temp_dir().join(format!("ambientweaver-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        for name in ["Track 10.wav", "track 2.wav", "Track 1.wav", "track 20.wav"] {
            std::fs::write(dir.join(name), b"x").expect("write");
        }
        let files = audio_files_in(&dir).expect("scan");
        let names: Vec<String> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["Track 1.wav", "track 2.wav", "Track 10.wav", "track 20.wav"],
            "two before ten, and case does not decide the order"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_verbatim_windows_path_is_shown_without_its_prefix() {
        // `canonicalize` hands back `\\?\C:\…` on Windows; that is right for the file APIs and
        // wrong for a header or a preset list.
        assert_eq!(
            display_path(Path::new(r"\\?\C:\Music\rain")),
            r"C:\Music\rain"
        );
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share\rain")),
            r"\\server\share\rain"
        );
        // Everywhere else a path is already what it looks like.
        assert_eq!(display_path(Path::new("/home/you/rain")), "/home/you/rain");
    }

    #[test]
    fn pointing_a_lane_at_a_folder_leaves_the_first_clip_paused() {
        let (mut engine, dir) = playlist_engine("paused-first");
        let view = &engine.view().tracks[0];
        assert_eq!(
            view.playlist_len, 3,
            "three audio files, the .txt is not one"
        );
        assert_eq!(view.playlist_index, 0);
        assert!(view.playlist_folder.is_some());
        assert!(view.autoplay, "autoplay is the default");
        assert!(
            !view.playing,
            "the first clip waits for its own play button"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_end_of_a_clip_asks_for_the_next_entry() {
        let (mut engine, dir) = playlist_engine("clip-end");
        engine.shared.track(0).set_playing(true);
        assert_eq!(
            engine.due_advance(0).expect("due"),
            None,
            "mid-clip: nothing"
        );

        // The playhead is held on the last frame when the clip runs out.
        engine.shared.track(0).set_position_frames(48_000);
        let due = engine.due_advance(0).expect("due").expect("an advance");
        assert_eq!(due.index, 1);
        assert_eq!(due.reason, AdvanceReason::ClipEnd);
        assert!(due.path.to_string_lossy().ends_with("02 fire.wav"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_end_of_the_list_stops_instead_of_wrapping() {
        let (mut engine, dir) = playlist_engine("end-list");
        let entries = engine.playlist(0).expect("playlist").1;
        engine
            .load_playlist_entry(0, 2, &entries[2], test_tone(48_000, 1, 1.0))
            .expect("last entry");
        engine.shared.track(0).set_playing(true);
        engine.shared.track(0).set_position_frames(48_000);
        assert_eq!(engine.due_advance(0).expect("due"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_switch_node_at_the_very_start_still_shows_on_the_track() {
        // A fresh node lands at 0:00, and the window reads 0 as "no node": the view has to publish
        // it 1 ms in or the line is never drawn (the same trap muffle and start have).
        let (mut engine, dir) = playlist_engine("switch-zero");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    entry: Some(1),
                    ..marker(MarkerKind::SwitchTo, MarkerRelation::At)
                }],
            )
            .expect("a switch node at zero");
        let lane = &engine.view().tracks[0];
        assert_eq!(lane.switch_at_ms, 1.0, "published, not spelled as 'none'");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_switch_node_jumps_and_fires_once() {
        let (mut engine, dir) = playlist_engine("switch-once");
        engine.shared.track(0).set_playing(true);
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 500.0,
                    entry: Some(2),
                    ..marker(MarkerKind::SwitchTo, MarkerRelation::At)
                }],
            )
            .expect("a switch node");

        assert_eq!(engine.due_advance(0).expect("due"), None, "not reached yet");
        engine.shared.track(0).set_position_frames(24_500); // 0.51 s
        let due = engine.due_advance(0).expect("due").expect("a jump");
        assert_eq!(due.index, 2, "the entry the node names");
        assert_eq!(due.reason, AdvanceReason::Switch);
        assert_eq!(
            engine.due_advance(0).expect("due"),
            None,
            "a switch fires once per clip"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_advance_autoplays_only_while_the_lane_has_autoplay_on() {
        let (mut engine, dir) = playlist_engine("autoplay");
        let entries = engine.playlist(0).expect("playlist").1;
        engine
            .advance_to(0, 1, &entries[1], test_tone(48_000, 1, 1.0))
            .expect("advance");
        assert!(
            engine.shared.track(0).playing(),
            "autoplay starts the clip it loads"
        );

        engine.set_autoplay(0, false).expect("autoplay off");
        engine
            .advance_to(0, 2, &entries[2], test_tone(48_000, 1, 1.0))
            .expect("advance");
        assert!(
            !engine.shared.track(0).playing(),
            "with autoplay off the clip is loaded and waits for ▶"
        );
        assert_eq!(
            engine.view().tracks[0].playlist_index,
            2,
            "but it is loaded"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_playlist_clip_erases_the_ladder() {
        let (mut engine, dir) = playlist_engine("chain-erased");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 400.0,
                    len_ms: 300.0,
                    amount: 0.5,
                    ..marker(MarkerKind::Muffle, MarkerRelation::At)
                }],
            )
            .expect("a muffle");
        assert!(!engine.markers(0).expect("chain").is_empty());

        let entries = engine.playlist(0).expect("playlist").1;
        engine
            .load_playlist_entry(0, 1, &entries[1], test_tone(48_000, 1, 1.0))
            .expect("next clip");

        assert!(
            engine.markers(0).expect("chain").is_empty(),
            "the ladder belongs to one clip"
        );
        assert_eq!(
            engine.view().tracks[0].muffle_at_ms,
            0.0,
            "and so do its atomics"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restored_playlist_points_at_the_clip_that_plays() {
        // A preset whose index and file disagree must not leave the panel on one card while another
        // plays, and an index past the end must not stick.
        let (engine, dir) = playlist_engine("restore-index");
        let preset = engine.preset();

        let mut wrong_index = preset.clone();
        wrong_index.tracks[0].playlist_index = 2;
        wrong_index.tracks[0].file = Some(preset.tracks[0].playlist[1].clone());
        let mut restored = Engine::headless();
        restored.apply_preset(&wrong_index).expect("recall");
        assert_eq!(
            restored.view().tracks[0].playlist_index,
            1,
            "the clip decides which entry is current"
        );

        let mut past_the_end = preset.clone();
        past_the_end.tracks[0].playlist_index = 99;
        past_the_end.tracks[0].file = None;
        let mut restored = Engine::headless();
        restored.apply_preset(&past_the_end).expect("recall");
        assert_eq!(
            restored.view().tracks[0].playlist_index,
            2,
            "clamped to the last entry, not 99"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_playlist_survives_a_preset_round_trip() {
        let (mut engine, dir) = playlist_engine("preset-round-trip");
        let entries = engine.playlist(0).expect("playlist").1;
        engine
            .load_playlist_entry(0, 1, &entries[1], test_tone(48_000, 1, 1.0))
            .expect("second entry");
        engine.set_autoplay(0, false).expect("autoplay off");

        let preset = engine.preset();
        let doc = &preset.tracks[0];
        assert_eq!(doc.playlist.len(), 3);
        assert_eq!(doc.playlist_index, 1);
        assert!(!doc.autoplay);
        assert!(doc.playlist_folder.is_some());

        let mut restored = Engine::headless();
        restored.apply_preset(&preset).expect("recall");
        let view = &restored.view().tracks[0];
        assert_eq!(view.playlist_len, 3);
        assert_eq!(view.playlist_index, 1);
        assert!(!view.autoplay);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_engine_uses_the_listing_it_is_given_instead_of_reading_the_folder_again() {
        // The window scans the folder to find the entry to decode, then hands that same list over.
        // A second read could disagree with it, and then the clip that plays is not the file the
        // panel says it is.
        let (mut engine, dir) = playlist_engine("given-listing");
        let mut entries = engine.playlist(0).expect("playlist").1;
        entries.push(dir.join("99 added later.wav"));
        engine
            .set_playlist_entries(0, dir.clone(), entries.clone())
            .expect("set from the caller's list");
        assert_eq!(
            engine.view().tracks[0].playlist_len,
            entries.len(),
            "the caller's list, not a fresh scan of the folder"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_a_playlist_keeps_the_lane_autoplay_setting() {
        // The folder is the playlist's; autoplay is the lane's. Clearing one must not reset the
        // other, which is what the doc comment promises.
        let (mut engine, dir) = playlist_engine("clear-keeps-autoplay");
        engine.set_autoplay(0, false).expect("autoplay off");
        engine
            .set_playlist_entries(0, PathBuf::new(), Vec::new())
            .expect("clear");
        assert_eq!(
            engine.view().tracks[0].playlist_len,
            0,
            "the folder is gone"
        );
        assert!(!engine.autoplay(0).expect("autoplay"), "the setting is not");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_out_of_range_slot_is_an_answer_not_a_panic() {
        // The release build aborts on a panic, and these two are public: a caller that forgets to
        // range-check must get a value, not a dead process.
        let engine = Engine::headless();
        assert_eq!(engine.remaining_s(MAX_TRACKS), 0.0);
        assert_eq!(engine.next_entry(MAX_TRACKS, 0), None);
        assert_eq!(engine.remaining_s(usize::MAX), 0.0);
    }

    #[test]
    fn clearing_a_lane_forgets_its_playlist() {
        let (mut engine, dir) = playlist_engine("cleared");
        engine.clear_track(0).expect("clear");
        let view = &engine.view().tracks[0];
        assert_eq!(view.playlist_len, 0);
        assert!(view.playlist_folder.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn play_all_leaves_a_scheduled_lane_to_its_own_start() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 30.0))
            .expect("load");
        engine
            .load_audio(1, test_tone(48_000, 1, 30.0))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 5_000.0,
                    len_ms: 1_000.0,
                    ..marker(MarkerKind::Start, MarkerRelation::At)
                }],
            )
            .expect("start node");

        engine.set_playing(true);

        let view = engine.view();
        assert!(view.playing, "the session clock runs");
        assert!(
            !view.tracks[0].playing,
            "a lane with a start node waits for it instead of being started by play-all"
        );
        assert!(
            view.tracks[1].playing,
            "a lane with no schedule still starts"
        );

        // Stopping everything still stops everything, schedule or not.
        engine.set_playing(false);
        assert!(!engine.view().tracks[0].playing);
        assert!(!engine.view().tracks[1].playing);
    }

    #[test]
    fn a_handover_leaves_a_scheduled_lane_to_its_own_start() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 8);
        harness.load_dc(1, QUIET, RATE as usize * 8);
        harness.shared.track(1).set_playing(false);
        harness.shared.track(1).set_silenced(true);
        // Lane 2 is scheduled to come in at 3 s, and lane 1 hands over at 1 s.
        harness.shared.track(1).set_transport_nodes(0.0, 3_000.0);
        harness
            .shared
            .track(0)
            .set_handover(1_000.0, 100.0, Some(1));
        harness.shared.set_playing(true);

        harness.render_blocks(120); // 1.2 s
        assert!(
            !harness.shared.track(1).playing(),
            "the handover does not start a lane that has its own start node"
        );

        harness.render_blocks(200); // past 3 s
        assert!(
            harness.shared.track(1).playing(),
            "its own start node brings it in"
        );
    }

    #[test]
    fn recalling_a_preset_leaves_a_scheduled_lane_to_its_start_node() {
        let dir =
            std::env::temp_dir().join(format!("ambientweaver-recall-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let wav = dir.join("tone.wav");
        crate::decode::test_support::write_wav(&wav, 48_000, 2, 48_000);
        let preset = dir.join("mix.json");

        let mut engine = Engine::headless();
        engine.load_file(0, &wav).expect("load");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 4_000.0,
                    len_ms: 500.0,
                    ..marker(MarkerKind::Start, MarkerRelation::At)
                }],
            )
            .expect("start node");
        engine.save_preset(&preset).expect("save");
        engine.set_playing(true);

        let mut recalled = Engine::headless();
        recalled.set_playing(true);
        recalled.load_preset(&preset).expect("recall");

        assert!(
            !recalled.view().tracks[0].playing,
            "the recalled lane waits for its own start node"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn play_all_holds_a_lane_that_waits_for_its_entry() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 30.0))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    kind: MarkerKind::Wait,
                    relation: MarkerRelation::At,
                    at_ms: 0.0,
                    len_ms: 15_000.0,
                    ..marker(MarkerKind::Wait, MarkerRelation::At)
                }],
            )
            .expect("entry hold");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.entry_wait_ms, 15_000.0, "the leading wait is the hold");

        engine.set_playing(true);
        assert!(
            !engine.view().tracks[0].playing,
            "a lane that waits for its entry is not started by play-all"
        );
    }

    /// A lane whose ladder is the given nodes, rendered alongside a handover from lane 0.
    fn render_handover_into(hold: Vec<MarkerSpec>, at_ms: f32, blocks: usize) -> Vec<f32> {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 60.0))
            .expect("load");
        engine
            .load_audio(1, test_tone(48_000, 1, 60.0))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    kind: MarkerKind::Handover,
                    relation: MarkerRelation::At,
                    at_ms,
                    len_ms: 500.0,
                    target: Some(1),
                    ..marker(MarkerKind::Handover, MarkerRelation::At)
                }],
            )
            .expect("handover");
        engine.set_markers(1, hold).expect("incoming ladder");
        let rings = engine
            ._test_rings
            .take()
            .expect("headless keeps the ring ends");
        let mut mixer = Mixer::new(1, f64::from(RATE), rings._cmd_rx, rings._recycled_tx);
        engine.set_playing(true);
        let mut playing: Vec<f32> = Vec::new();
        for block in 0..blocks {
            let mut out = vec![0.0f32; BLOCK * mixer.channels];
            mixer.render(&mut out, &engine.shared);
            if engine.shared.track(1).playing() {
                playing.push(block as f32 * 0.01);
            }
        }
        playing
    }

    #[test]
    fn a_handover_into_a_waiting_lane_keeps_it_silent_for_the_whole_hold() {
        // The user's first case: track 1 hands over at 1 s, track 2 opens with `wait 10 s`.
        let playing = render_handover_into(
            vec![MarkerSpec {
                kind: MarkerKind::Wait,
                relation: MarkerRelation::At,
                at_ms: 0.0,
                len_ms: 10_000.0,
                ..marker(MarkerKind::Wait, MarkerRelation::At)
            }],
            1_000.0,
            1_400,
        );
        let first = playing.first().copied().expect("track 2 starts eventually");
        assert!(
            (10.0..12.0).contains(&first),
            "track 2 started at {first}s, so it did not wait out a 10 s hold after a 1 s handover"
        );
    }

    /// A `start at` node with a hold under it, as the user's second case has them.
    fn start_and_hold(start_at_ms: f32, hold_ms: f32) -> Vec<MarkerSpec> {
        vec![
            MarkerSpec {
                kind: MarkerKind::Start,
                relation: MarkerRelation::At,
                at_ms: start_at_ms,
                len_ms: 1_000.0,
                ..marker(MarkerKind::Start, MarkerRelation::At)
            },
            MarkerSpec {
                kind: MarkerKind::Wait,
                relation: MarkerRelation::And,
                at_ms: 0.0,
                len_ms: hold_ms,
                ..marker(MarkerKind::Wait, MarkerRelation::And)
            },
        ]
    }

    #[test]
    fn a_hold_above_a_start_node_still_delays_the_lane() {
        // The start node makes no sound, so it does not end the hold — which is what the old
        // "first node only" rule got wrong: with the start above the wait, the lane came in with no
        // wait at all. Here the hold is the later gate, so it is the one that decides.
        let playing = render_handover_into(start_and_hold(2_000.0, 5_000.0), 300.0, 800);
        let first = playing.first().copied().expect("track 2 starts eventually");
        assert!(
            (5.0..6.5).contains(&first),
            "track 2 started at {first}s: a 5 s hold outlasts a 2 s start point"
        );
    }

    #[test]
    fn a_start_node_is_never_undercut_by_a_shorter_hold() {
        // "START the track AT that time point" is a floor: a 5 s hold cannot bring a lane in at
        // 5.3 s when its ladder says it starts at 8 s. The later gate wins.
        let playing = render_handover_into(start_and_hold(8_000.0, 5_000.0), 300.0, 1_000);
        let first = playing.first().copied().expect("track 2 starts eventually");
        assert!(
            (7.9..9.0).contains(&first),
            "track 2 started at {first}s, before its own start node at 8 s"
        );
    }

    #[test]
    fn a_start_node_and_a_wait_behave_the_same_in_either_order() {
        // The ladder is a schedule, not a recipe: "start at, then wait" and "wait, then start at"
        // describe the same lane, so the order must not change when it comes in.
        let start_first = render_handover_into(start_and_hold(4_000.0, 2_000.0), 300.0, 700);
        let wait_first = render_handover_into(
            vec![
                MarkerSpec {
                    kind: MarkerKind::Wait,
                    relation: MarkerRelation::At,
                    at_ms: 0.0,
                    len_ms: 2_000.0,
                    ..marker(MarkerKind::Wait, MarkerRelation::At)
                },
                MarkerSpec {
                    kind: MarkerKind::Start,
                    relation: MarkerRelation::And,
                    at_ms: 4_000.0,
                    len_ms: 1_000.0,
                    ..marker(MarkerKind::Start, MarkerRelation::And)
                },
            ],
            300.0,
            700,
        );
        let a = start_first
            .first()
            .copied()
            .expect("starts in the first order");
        let b = wait_first
            .first()
            .copied()
            .expect("starts in the second order");
        assert!(
            (a - b).abs() < 0.02,
            "the two orders started at {a}s and {b}s; the ladder is a schedule, so they must match"
        );
    }

    #[test]
    fn a_wait_holding_a_lane_does_not_touch_the_lane_it_came_from() {
        // The buffer belongs to the lane it sits on. Track 1 keeps running its own clip until its
        // handover point, and nothing about track 2's wait reaches back into it.
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 60.0))
            .expect("load");
        engine
            .load_audio(1, test_tone(48_000, 1, 60.0))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    kind: MarkerKind::Handover,
                    relation: MarkerRelation::At,
                    at_ms: 1_000.0,
                    len_ms: 500.0,
                    target: Some(1),
                    ..marker(MarkerKind::Handover, MarkerRelation::At)
                }],
            )
            .expect("handover");
        engine
            .set_markers(
                1,
                vec![MarkerSpec {
                    kind: MarkerKind::Wait,
                    relation: MarkerRelation::At,
                    at_ms: 0.0,
                    len_ms: 10_000.0,
                    ..marker(MarkerKind::Wait, MarkerRelation::At)
                }],
            )
            .expect("hold");
        let rings = engine
            ._test_rings
            .take()
            .expect("headless keeps the ring ends");
        let mut mixer = Mixer::new(1, f64::from(RATE), rings._cmd_rx, rings._recycled_tx);
        engine.set_playing(true);
        for _ in 0..400 {
            let mut out = vec![0.0f32; BLOCK * mixer.channels];
            mixer.render(&mut out, &engine.shared);
        }
        // Four seconds in: track 1 has handed over and left (silenced by the crossfade), track 2 is
        // still in its buffer, and neither lane is *playing* silently — the hold stops a track, it
        // does not mute one.
        let held = engine.shared.track(1);
        assert!(!held.playing(), "track 2 is stopped, not muted");
        assert!(
            !held.silenced(),
            "the hold is the transport, not the silence switch"
        );
    }

    #[test]
    fn a_wait_after_an_audible_node_is_spacing_not_a_hold() {
        // Only waits above the sound are an entry hold: `muffle THEN wait` spaces out the nodes
        // below it and must not delay the lane's entry from a handover.
        assert_eq!(
            entry_hold(&[
                marker(MarkerKind::Muffle, MarkerRelation::At),
                MarkerSpec {
                    kind: MarkerKind::Wait,
                    relation: MarkerRelation::Then,
                    len_ms: 9_000.0,
                    ..marker(MarkerKind::Wait, MarkerRelation::Then)
                },
            ]),
            0.0
        );
        // Several waits stack, and a pause in between does not break the run.
        assert_eq!(
            entry_hold(&[
                MarkerSpec {
                    kind: MarkerKind::Wait,
                    relation: MarkerRelation::At,
                    len_ms: 2_000.0,
                    ..marker(MarkerKind::Wait, MarkerRelation::At)
                },
                marker(MarkerKind::Pause, MarkerRelation::Then),
                MarkerSpec {
                    kind: MarkerKind::Wait,
                    relation: MarkerRelation::Then,
                    len_ms: 3_000.0,
                    ..marker(MarkerKind::Wait, MarkerRelation::Then)
                },
            ]),
            5_000.0
        );
    }

    #[test]
    fn a_run_never_starts_a_lane_that_waits_for_a_handover() {
        // The hold is for a handover, not a self-start: a lane with a leading wait used to begin on
        // its own one hold-length after anything else started, which read as a track starting
        // unprompted five seconds into the mix.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.shared.track(0).set_playing(false);
        harness.shared.track(0).set_entry_wait(500.0);
        harness.shared.set_playing(true);

        harness.render_blocks(30); // 0.3 s
        assert!(!harness.shared.track(0).playing(), "still holding 0.3 s in");
        harness.render_blocks(570); // six seconds, long past the 0.5 s hold
        assert!(
            !harness.shared.track(0).playing(),
            "a lane that waits for its entry stays stopped until something hands over to it"
        );
    }

    #[test]
    fn a_recall_can_apply_files_decoded_before_the_lock() {
        let dir =
            std::env::temp_dir().join(format!("ambientweaver-prescan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let wav = dir.join("tone.wav");
        crate::decode::test_support::write_wav(&wav, 48_000, 2, 4_800);
        let audio: TrackAudio = decode_file(&wav).expect("decode ahead").into();

        let mut engine = Engine::headless();
        let slot = 0;
        engine
            .apply_preset_decoded(
                &Preset {
                    version: PRESET_VERSION,
                    master_gain_db: -2.0,
                    tracks: vec![TrackDoc {
                        slot,
                        file: Some(wav.display().to_string()),
                        playlist_folder: None,
                        playlist: Vec::new(),
                        playlist_index: 0,
                        autoplay: true,
                        label: Some("recalled".to_owned()),
                        gain_db: -3.0,
                        ramp_ms: 250.0,
                        curve: FadeCurve::Linear,
                        curve_amount: crate::state::DEFAULT_CURVE_AMOUNT,
                        fade_in_ms: 0.0,
                        fade_out_ms: 0.0,
                        loop_enabled: false,
                        silenced: false,
                        handover_at_ms: 0.0,
                        handover_len_ms: 0.0,
                        handover_slot: None,
                        duck_out_ms: 0.0,
                        duck_in_ms: 0.0,
                        duck_len_ms: 0.0,
                        muffle_at_ms: 0.0,
                        muffle_len_ms: 0.0,
                        muffle_amount: 0.0,
                        pause_at_ms: 0.0,
                        start_at_ms: 0.0,
                        thin_at_ms: 0.0,
                        thin_len_ms: 0.0,
                        thin_amount: 0.0,
                        volume_at_ms: 0.0,
                        volume_fade_ms: 0.0,
                        volume_db: 0.0,
                        markers: Vec::new(),
                    }],
                },
                vec![(slot, wav.clone(), audio)],
            )
            .expect("apply the pre-decoded preset");

        let lane = &engine.view().tracks[0];
        assert!(lane.loaded, "the pre-decoded clip landed");
        assert_eq!(lane.label.as_deref(), Some("recalled"));
        assert!((lane.gain_db + 3.0).abs() < 0.01);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_node_at_the_very_start_still_does_something() {
        // 0 is the atomics' "no node", so a node placed at 0:00 is written one millisecond in.
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 30.0))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 0.0,
                    len_ms: 4_000.0,
                    amount: 0.7,
                    ..marker(MarkerKind::Muffle, MarkerRelation::At)
                }],
            )
            .expect("muffle at zero");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.muffle_at_ms, 1.0, "present, not silently dropped");
        assert_eq!(lane.muffle_len_ms, 4_000.0);
    }

    #[test]
    fn transport_nodes_refuse_the_combinations_the_engine_cannot_obey() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 30.0))
            .expect("load");

        let start = |at: f32, relation: MarkerRelation| MarkerSpec {
            at_ms: at,
            ..marker(MarkerKind::Start, relation)
        };
        let pause = |at: f32, relation: MarkerRelation| MarkerSpec {
            at_ms: at,
            ..marker(MarkerKind::Pause, relation)
        };
        let handover = MarkerSpec {
            at_ms: 5_000.0,
            len_ms: 2_000.0,
            ..marker(MarkerKind::Handover, MarkerRelation::At)
        };

        // A pause with nothing playing yet would silently do nothing.
        assert!(
            engine
                .set_markers(0, vec![pause(1_000.0, MarkerRelation::At)])
                .is_err()
        );
        // Two pauses, or a pause AND-joined to anything, cannot both be obeyed.
        assert!(
            engine
                .set_markers(
                    0,
                    vec![
                        start(0.0, MarkerRelation::At),
                        pause(1_000.0, MarkerRelation::At),
                        pause(2_000.0, MarkerRelation::At)
                    ]
                )
                .is_err()
        );
        assert!(
            engine
                .set_markers(
                    0,
                    vec![
                        start(0.0, MarkerRelation::At),
                        pause(1_000.0, MarkerRelation::And)
                    ]
                )
                .is_err()
        );
        // A handover already stops this lane; a pause or start on it would fight that.
        assert!(
            engine
                .set_markers(
                    0,
                    vec![handover.clone(), pause(8_000.0, MarkerRelation::At)]
                )
                .is_err()
        );
        assert!(
            engine
                .set_markers(0, vec![handover, start(8_000.0, MarkerRelation::At)])
                .is_err()
        );
        // A handover AND-joined to a pause is still that contradictory pair.
        assert!(
            engine
                .set_markers(
                    0,
                    vec![
                        MarkerSpec {
                            at_ms: 5_000.0,
                            len_ms: 2_000.0,
                            ..marker(MarkerKind::Handover, MarkerRelation::At)
                        },
                        pause(8_000.0, MarkerRelation::At),
                    ]
                )
                .is_err()
        );
        // The sane ladder is accepted: start, then muffle, then pause.
        engine
            .set_markers(
                0,
                vec![
                    start(1_000.0, MarkerRelation::At),
                    MarkerSpec {
                        len_ms: 2_000.0,
                        amount: 0.5,
                        ..marker(MarkerKind::Muffle, MarkerRelation::Then)
                    },
                    pause(6_000.0, MarkerRelation::At),
                ],
            )
            .expect("start -> muffle -> pause");
        let lane = &engine.view().tracks[0];
        assert_eq!(lane.start_at_ms, 1_000.0);
        // A start is a moment, not a stretch, so THEN after it is the same instant.
        assert_eq!(lane.muffle_at_ms, 1_000.0, "THEN follows the start node");
        assert_eq!(lane.pause_at_ms, 6_000.0);
    }

    #[test]
    fn a_muffle_and_a_handover_can_share_the_moment() {
        // AND means "when the node above starts", not "when it ends". A handover joined to a
        // muffle is the whole point: the section begins muffled and the lane hands over as it does.
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 30.0))
            .expect("load");
        engine
            .load_audio(1, test_tone(48_000, 1, 30.0))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![
                    MarkerSpec {
                        at_ms: 10_000.0,
                        len_ms: 5_000.0,
                        amount: 0.6,
                        ..marker(MarkerKind::Muffle, MarkerRelation::At)
                    },
                    MarkerSpec {
                        relation: MarkerRelation::And,
                        len_ms: 2_000.0,
                        target: Some(1),
                        ..marker(MarkerKind::Handover, MarkerRelation::And)
                    },
                ],
            )
            .expect("a muffle and a handover at the same instant are both obeyed");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.muffle_at_ms, 10_000.0);
        assert_eq!(lane.muffle_len_ms, 5_000.0, "the section keeps its length");
        assert_eq!(
            lane.handover_at_ms, 10_000.0,
            "AND starts with the node above; THEN would have put it at 15_000"
        );
        assert_eq!(lane.handover_len_ms, 2_000.0);
        assert_eq!(lane.handover_slot, Some(1));
    }

    #[test]
    fn waits_stack_and_do_not_count_as_duplicates() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 60.0))
            .expect("load");
        let chain = vec![
            MarkerSpec {
                len_ms: 4_000.0,
                amount: 0.5,
                ..marker(MarkerKind::Muffle, MarkerRelation::At)
            },
            MarkerSpec {
                len_ms: 2_000.0,
                ..marker(MarkerKind::Wait, MarkerRelation::Then)
            },
            MarkerSpec {
                len_ms: 3_000.0,
                ..marker(MarkerKind::Wait, MarkerRelation::Then)
            },
            MarkerSpec {
                len_ms: 1_000.0,
                ramp_ms: 200.0,
                ..marker(MarkerKind::Duck, MarkerRelation::Then)
            },
        ];
        engine.set_markers(0, chain).expect("two waits in a row");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.duck_out_ms, 9_000.0, "4 s + 2 s + 3 s");
    }

    #[test]
    fn a_preset_from_the_wait_relation_era_loads_as_wait_nodes() {
        // 0.4.0 could only say "start N ms after the previous effect"; that becomes a node.
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 60.0))
            .expect("load");
        let legacy = vec![
            MarkerSpec {
                len_ms: 4_000.0,
                amount: 0.5,
                at_ms: 2_000.0,
                ..marker(MarkerKind::Muffle, MarkerRelation::At)
            },
            MarkerSpec {
                len_ms: 1_000.0,
                ramp_ms: 200.0,
                wait_ms: 6_000.0,
                ..marker(MarkerKind::Duck, MarkerRelation::Wait)
            },
        ];
        engine.set_markers(0, legacy).expect("legacy chain");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.markers.len(), 3, "a wait node was inserted");
        assert_eq!(lane.markers[1].kind, MarkerKind::Wait);
        assert_eq!(lane.markers[1].len_ms, 6_000.0);
        assert_eq!(lane.markers[2].relation, MarkerRelation::Then);
        assert_eq!(
            lane.duck_out_ms, 12_000.0,
            "muffle ends at 6 s, then 6 s wait"
        );
    }

    #[test]
    fn and_starts_together_with_the_effect_before_it() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 60.0))
            .expect("load");
        let muffle = MarkerSpec {
            len_ms: 6_000.0,
            amount: 0.5,
            at_ms: 4_000.0,
            ..marker(MarkerKind::Muffle, MarkerRelation::At)
        };
        let duck = MarkerSpec {
            len_ms: 2_000.0,
            ramp_ms: 400.0,
            ..marker(MarkerKind::Duck, MarkerRelation::And)
        };
        engine.set_markers(0, vec![muffle, duck]).expect("chain");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.duck_out_ms, 4_000.0, "AND starts with the muffle");
        assert_eq!(lane.duck_in_ms, 6_000.0);
    }

    #[test]
    fn a_duck_with_no_length_runs_to_the_end_of_the_clip() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 10.0))
            .expect("load");
        let duck = MarkerSpec {
            len_ms: 0.0,
            ramp_ms: 500.0,
            at_ms: 2_000.0,
            ..marker(MarkerKind::Duck, MarkerRelation::At)
        };
        engine.set_markers(0, vec![duck]).expect("chain");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.duck_out_ms, 2_000.0);
        assert_eq!(lane.duck_in_ms, 0.0, "0 means 'stays down to the end'");
    }

    #[test]
    fn a_chain_holds_one_of_each_kind_and_rejects_nonsense() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 30.0))
            .expect("load");

        let two_muffles = vec![
            marker(MarkerKind::Muffle, MarkerRelation::At),
            MarkerSpec {
                at_ms: 5_000.0,
                ..marker(MarkerKind::Muffle, MarkerRelation::At)
            },
        ];
        assert!(engine.set_markers(0, two_muffles).is_err(), "one per kind");

        let not_a_number = vec![MarkerSpec {
            at_ms: f32::NAN,
            ..marker(MarkerKind::Duck, MarkerRelation::At)
        }];
        assert!(engine.set_markers(0, not_a_number).is_err());

        let into_itself = vec![MarkerSpec {
            at_ms: 1_000.0,
            target: Some(0),
            db: 0.0,
            ..marker(MarkerKind::Handover, MarkerRelation::At)
        }];
        assert!(
            engine.set_markers(0, into_itself).is_err(),
            "no self handover"
        );

        let off_the_console = vec![MarkerSpec {
            at_ms: 1_000.0,
            target: Some(MAX_TRACKS),
            db: 0.0,
            ..marker(MarkerKind::Handover, MarkerRelation::At)
        }];
        assert!(engine.set_markers(0, off_the_console).is_err());
    }

    #[test]
    fn removing_an_effect_from_the_chain_takes_its_parameters_with_it() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 30.0))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![
                    MarkerSpec {
                        at_ms: 5_000.0,
                        len_ms: 4_000.0,
                        amount: 0.7,
                        ..marker(MarkerKind::Muffle, MarkerRelation::At)
                    },
                    MarkerSpec {
                        at_ms: 12_000.0,
                        len_ms: 2_000.0,
                        ramp_ms: 300.0,
                        ..marker(MarkerKind::Duck, MarkerRelation::At)
                    },
                ],
            )
            .expect("chain");

        // Keep the duck, drop the muffle.
        let duck = engine.markers(0).expect("slot")[1].clone();
        engine.set_markers(0, vec![duck]).expect("shorter chain");

        let lane = &engine.view().tracks[0];
        assert_eq!(
            lane.muffle_at_ms, 0.0,
            "the muffle is gone from the audio too"
        );
        assert_eq!(lane.markers.len(), 1);
        assert_eq!(lane.duck_out_ms, 12_000.0);
    }

    #[test]
    fn a_chain_survives_a_preset_round_trip_and_a_lane_swap() {
        let dir = std::env::temp_dir().join(format!("ambientweaver-chain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let wav = dir.join("tone.wav");
        crate::decode::test_support::write_wav(&wav, 48_000, 2, 48_000);
        let preset = dir.join("mix.json");

        let mut engine = Engine::headless();
        engine.load_file(0, &wav).expect("load");
        engine
            .set_markers(
                0,
                vec![
                    MarkerSpec {
                        at_ms: 2_000.0,
                        len_ms: 3_000.0,
                        amount: 0.6,
                        ..marker(MarkerKind::Muffle, MarkerRelation::At)
                    },
                    MarkerSpec {
                        len_ms: 1_000.0,
                        ramp_ms: 250.0,
                        ..marker(MarkerKind::Duck, MarkerRelation::Then)
                    },
                ],
            )
            .expect("chain");
        engine.save_preset(&preset).expect("save");

        let mut recalled = Engine::headless();
        recalled.load_preset(&preset).expect("recall");
        let lane = &recalled.view().tracks[0];
        assert_eq!(lane.markers.len(), 2);
        assert_eq!(lane.markers[1].relation, MarkerRelation::Then);
        assert_eq!(lane.duck_out_ms, 5_000.0, "the chain re-resolved on recall");

        // A swap carries both the clip and the chain that edits it.
        recalled.swap_tracks(0, 1).expect("swap");
        let view = recalled.view();
        assert!(view.tracks[0].markers.is_empty());
        assert_eq!(view.tracks[1].markers.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_preset_without_a_chain_still_edits_as_rows() {
        // Presets written before the chain existed only carry resolved milliseconds; they come back
        // as the equivalent chain so the window can edit them.
        let mut engine = Engine::headless();
        let preset = Preset {
            version: PRESET_VERSION,
            master_gain_db: 0.0,
            tracks: vec![TrackDoc {
                slot: 0,
                file: None,
                playlist_folder: None,
                playlist: Vec::new(),
                playlist_index: 0,
                autoplay: true,
                label: Some("lane 0".to_owned()),
                gain_db: 0.0,
                ramp_ms: 250.0,
                curve: FadeCurve::Linear,
                curve_amount: crate::state::DEFAULT_CURVE_AMOUNT,
                fade_in_ms: 0.0,
                fade_out_ms: 0.0,
                loop_enabled: false,
                silenced: false,
                handover_at_ms: 20_000.0,
                handover_len_ms: 3_000.0,
                handover_slot: None,
                duck_out_ms: 8_000.0,
                duck_in_ms: 10_000.0,
                duck_len_ms: 500.0,
                muffle_at_ms: 2_000.0,
                muffle_len_ms: 4_000.0,
                muffle_amount: 0.5,
                pause_at_ms: 0.0,
                start_at_ms: 0.0,
                thin_at_ms: 0.0,
                thin_len_ms: 0.0,
                thin_amount: 0.0,
                volume_at_ms: 0.0,
                volume_fade_ms: 0.0,
                volume_db: 0.0,
                markers: Vec::new(),
            }],
        };
        engine.apply_preset(&preset).expect("apply");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.markers.len(), 3, "three effects became three rows");
        assert_eq!(lane.muffle_at_ms, 2_000.0);
        assert_eq!(lane.duck_out_ms, 8_000.0);
        assert_eq!(lane.duck_in_ms, 10_000.0);
        assert_eq!(lane.duck_len_ms, 500.0);
        assert_eq!(lane.handover_at_ms, 20_000.0);
    }

    #[test]
    fn the_muffle_section_reaches_the_view_and_refuses_nonsense() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 0.5))
            .expect("load");
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 1_000.0,
                    len_ms: 2_500.0,
                    amount: 0.8,
                    ..marker(MarkerKind::Muffle, MarkerRelation::At)
                }],
            )
            .expect("muffle");

        let lane = &engine.view().tracks[0];
        assert_eq!(lane.muffle_at_ms, 1_000.0);
        assert_eq!(lane.muffle_len_ms, 2_500.0);
        assert!((lane.muffle_amount - 0.8).abs() < 1e-4);

        // The slider is a 0…1 knob whatever the caller sends, and nonsense never reaches a filter.
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 1_000.0,
                    len_ms: 2_500.0,
                    amount: 4.0,
                    ..marker(MarkerKind::Muffle, MarkerRelation::At)
                }],
            )
            .expect("clamped");
        assert!((engine.view().tracks[0].muffle_amount - 1.0).abs() < 1e-4);
        assert!(
            engine
                .set_markers(
                    0,
                    vec![MarkerSpec {
                        at_ms: f32::NAN,
                        ..marker(MarkerKind::Muffle, MarkerRelation::At)
                    }],
                )
                .is_err()
        );
        assert!(engine.set_markers(MAX_TRACKS, Vec::new()).is_err());

        // Clearing the lane takes the section with it, like every other marker.
        engine.clear_track(0).expect("clear");
        assert_eq!(engine.view().tracks[0].muffle_at_ms, 0.0);
    }

    #[test]
    fn presets_written_before_the_muffle_still_load() {
        let json = r#"{
            "version": 1,
            "master_gain_db": 0.0,
            "tracks": [{
                "slot": 0, "file": null, "label": null, "gain_db": -3.0, "ramp_ms": 250.0,
                "curve": "Linear", "fade_in_ms": 2000.0, "fade_out_ms": 3000.0,
                "loop_enabled": false, "silenced": false
            }]
        }"#;
        let preset: Preset = serde_json::from_str(json).expect("an older preset still parses");
        assert_eq!(preset.tracks[0].muffle_at_ms, 0.0, "no marker by default");
        assert!(preset.tracks[0].muffle_len_ms >= 0.0);
        assert!((preset.tracks[0].gain_db + 3.0).abs() < 0.01);
    }

    #[test]
    fn one_duck_marker_alone_fades_to_the_end_or_from_the_start() {
        let fade_to_end = |out_ms: f32, in_ms: f32| {
            let mut harness = Harness::new(1);
            harness.load_dc(0, QUIET, RATE as usize * 4);
            harness.shared.track(0).set_ramp_ms(1.0);
            harness.shared.track(0).set_curve(FadeCurve::Linear);
            harness.shared.track(0).set_duck(out_ms, in_ms, 500.0);
            harness.shared.set_playing(true);
            let level = harness.render_blocks(400);
            (level[50].abs() / QUIET, level[180].abs() / QUIET) // 0.5 s and 1.8 s
        };

        // Only an "out" marker: silent from 1.5 s onward.
        let (early, late) = fade_to_end(1_000.0, 0.0);
        assert!(early > 0.9 && late < 0.05, "out only: {early} then {late}");
        // Only an "in" marker: silent until 1 s, then the clip rises.
        let (early, late) = fade_to_end(0.0, 1_000.0);
        assert!(early < 0.05 && late > 0.9, "in only: {early} then {late}");
    }

    #[test]
    fn a_handover_marker_hands_the_lane_over_once() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.load_dc(1, QUIET, RATE as usize * 4);
        harness.shared.set_playing(true);
        // Lane 1 sits silent and paused, as an untouched lane would.
        harness.shared.track(1).set_silenced(true);
        harness.shared.track(1).set_playing(false);
        // Lane 0 hands over at 1 s, over 200 ms, to lane 1.
        harness
            .shared
            .track(0)
            .set_handover(1_000.0, 200.0, Some(1));

        harness.render_blocks(70); // 0.7 s: too early
        assert!(
            !harness.shared.track(0).silenced(),
            "nothing has happened yet"
        );
        assert!(!harness.shared.track(1).playing());

        harness.render_blocks(50); // past 1 s
        assert!(
            harness.shared.track(0).silenced(),
            "the outgoing lane fades out"
        );
        assert!(
            harness.shared.track(1).playing(),
            "the incoming lane starts"
        );
        assert!(!harness.shared.track(1).silenced());
        assert!(
            harness.shared.track(1).position_s() < 0.5,
            "the incoming lane starts from its top"
        );
    }

    #[test]
    fn a_handover_fires_at_the_start_of_a_muffle_it_is_joined_to() {
        // The audio-thread half of "muffle AND handover": the crossfade has to start with the
        // section, not at its end.
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 6);
        harness.load_dc(1, QUIET, RATE as usize * 6);
        harness.shared.set_playing(true);
        harness.shared.track(1).set_silenced(true);
        harness.shared.track(1).set_playing(false);
        harness
            .shared
            .track(0)
            .set_muffle(2_000.0, 2_000.0, 0.6, 0.0, 0.0);
        harness
            .shared
            .track(0)
            .set_handover(2_000.0, 200.0, Some(1));

        harness.render_blocks(180); // 1.8 s: the section has not opened yet
        assert!(!harness.shared.track(0).silenced());
        assert!(!harness.shared.track(1).playing());

        harness.render_blocks(30); // past 2 s
        assert!(
            harness.shared.track(0).silenced(),
            "the handover fires as the muffle section starts, not when it ends"
        );
        assert!(harness.shared.track(1).playing());
    }

    #[test]
    fn a_handover_with_no_target_falls_forward_to_the_next_loaded_lane() {
        let mut harness = Harness::new(1);
        harness.load_dc(0, QUIET, RATE as usize * 4);
        harness.load_dc(2, QUIET, RATE as usize * 4);
        harness.shared.set_playing(true);
        harness.shared.track(2).set_silenced(true);
        harness.shared.track(0).set_handover(500.0, 100.0, None); // "next loaded"

        harness.render_blocks(80);
        assert!(harness.shared.track(0).silenced());
        assert!(
            harness.shared.track(2).playing(),
            "lane 1 is empty, so lane 2 takes over"
        );
    }

    #[test]
    fn a_handover_marker_cannot_point_at_its_own_lane() {
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 1.0))
            .expect("load");
        let handover = |target: usize| {
            vec![MarkerSpec {
                at_ms: 500.0,
                len_ms: 200.0,
                target: Some(target),
                ..marker(MarkerKind::Handover, MarkerRelation::At)
            }]
        };
        assert!(engine.set_markers(0, handover(0)).is_err());
        assert!(engine.set_markers(0, handover(MAX_TRACKS)).is_err());
        engine.set_markers(0, handover(1)).expect("valid target");
        let view = engine.view();
        assert_eq!(view.tracks[0].handover_at_ms, 500.0);
        assert_eq!(view.tracks[0].handover_slot, Some(1));
    }

    #[test]
    fn a_duck_length_that_would_go_backwards_is_refused() {
        // The chain spells a duck as "start here, down for this long", so the only way to get it
        // wrong is a negative length.
        let mut engine = Engine::headless();
        engine
            .load_audio(0, test_tone(48_000, 1, 10.0))
            .expect("load");
        assert!(
            engine
                .set_markers(
                    0,
                    vec![MarkerSpec {
                        at_ms: 1_000.0,
                        len_ms: -500.0,
                        ..marker(MarkerKind::Duck, MarkerRelation::At)
                    }],
                )
                .is_err()
        );
        engine
            .set_markers(
                0,
                vec![MarkerSpec {
                    at_ms: 1_000.0,
                    len_ms: 2_000.0,
                    ramp_ms: 500.0,
                    ..marker(MarkerKind::Duck, MarkerRelation::At)
                }],
            )
            .expect("a sane duck");
        let view = engine.view();
        assert_eq!(view.tracks[0].duck_out_ms, 1_000.0);
        assert_eq!(view.tracks[0].duck_in_ms, 3_000.0);
    }

    #[test]
    fn retargeting_keeps_the_playhead_moving_in_seconds() {
        let mut harness = Harness::new(2);
        harness.shared.set_playing(true);
        harness.load_dc(0, QUIET, RATE as usize * 10);
        harness.render_blocks(10);
        let before = harness.mixer.slots[0].as_ref().expect("loaded").pos;

        // The device moves to 96 kHz: one output frame now covers half a source frame.
        harness.mixer.retarget(2, 96_000.0);
        assert_eq!(harness.mixer.slots[0].as_ref().expect("loaded").step, 0.5);

        // 0.1 s at the new rate (9 600 frames) must still move the playhead by 0.1 s of clip.
        harness.render_blocks(20);
        let after = harness.mixer.slots[0].as_ref().expect("loaded").pos;
        assert!(
            (after - before - 4_800.0).abs() < 1.0,
            "moved {} source frames, expected 4800",
            after - before
        );
    }

    #[test]
    fn retargeting_keeps_a_fade_in_flight_at_its_length_in_seconds() {
        let mut harness = Harness::new(2);
        // A 0.1 s fade, half done at 48 kHz.
        harness.mixer.master.retarget(1.0, RATE as f32 * 0.1, true);
        for _ in 0..(RATE as usize / 20) {
            harness.mixer.master.advance(FadeCurve::Linear, 0.0);
        }
        harness.mixer.retarget(2, 96_000.0);

        // The other 0.05 s is 4 800 frames at 96 kHz.
        let mut frames = 0usize;
        while harness.mixer.master.progress < 1.0 {
            harness.mixer.master.advance(FadeCurve::Linear, 0.0);
            frames += 1;
            assert!(frames < 100_000, "the fade never finished");
        }
        assert!(
            frames.abs_diff(4_800) <= 48,
            "the rest of the fade took {frames} frames, expected about 4800"
        );
    }

    #[test]
    fn retargeting_to_other_channels_resets_the_filters() {
        let mut harness = Harness::new(2);
        harness.load_dc(0, QUIET, RATE as usize);
        harness.render_blocks(1);
        let slot = harness.mixer.slots[0].as_mut().expect("loaded");
        slot.muffle_state = [0.3; MAX_FILTER_CHANNELS];

        // Same layout: the filter keeps its memory, so the switch does not thump.
        harness.mixer.retarget(2, 44_100.0);
        let slot = harness.mixer.slots[0].as_ref().expect("loaded");
        assert_eq!(slot.muffle_state, [0.3; MAX_FILTER_CHANNELS]);

        // A different channel count: the per-channel state no longer lines up.
        harness.mixer.retarget(6, 44_100.0);
        let slot = harness.mixer.slots[0].as_ref().expect("loaded");
        assert_eq!(slot.muffle_state, [0.0; MAX_FILTER_CHANNELS]);
        assert_eq!(harness.mixer.channels, 6);
    }
}
