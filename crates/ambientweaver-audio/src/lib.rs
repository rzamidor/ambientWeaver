//! ambientWeaver audio engine.
//!
//! The engine is split along one hard rule: **the audio callback never allocates,
//! never locks and never deallocates.**
//!
//! * Continuous parameters (gains, fade shapes, loop flags, transport, meters) live in
//!   [`MixerShared`], a bank of atomics. Any thread may write them at any time.
//! * Structural changes (loading or dropping a track's decoded buffer) travel over a
//!   lock-free SPSC ring ([`rtrb`]) as `Command`s; replaced buffers are handed back to
//!   the control thread through a second ring so the callback never frees memory either.
//! * Every gain change is ramped over a configurable time along a [`FadeCurve`], so nothing
//!   is ever hard-cut.
//!
//! ```no_run
//! use ambientweaver_audio::{Engine, EngineConfig, FadeCurve};
//!
//! let mut engine = Engine::new(EngineConfig::default()).expect("an output device");
//! engine.set_master_gain_db(-6.0);
//! engine.load_file(0, std::path::Path::new("forest.ogg")).unwrap();
//! engine.load_file(1, std::path::Path::new("tavern.ogg")).unwrap();
//! engine.crossfade(0, 1, 5_000.0).unwrap();
//! engine.set_track_curve(1, FadeCurve::EqualPower).unwrap();
//! ```

mod decode;
mod devices;
mod engine;
mod peaks;
mod state;

pub use decode::{DECODABLE_EXTENSIONS, DecodeError, DecodedAudio, decode_file};
pub use devices::{
    DeviceMonitor, OutputDevice, OutputDevices, OutputStatus, PinnedOutput, list_output_devices,
};
pub use engine::{
    AdvanceReason, DeviceInfo, DueAdvance, Engine, EngineConfig, EngineError, MarkerKind,
    MarkerRelation, MarkerSpec, PRESET_VERSION, Preset, TrackAudio, TrackDoc, audio_files_in,
    display_path, test_tone,
};
pub use peaks::{PEAK_BUCKETS, peaks};
pub use state::{
    DEFAULT_FADE_IN_MS, DEFAULT_FADE_OUT_MS, FadeCurve, MAX_SESSION_BYTES, MAX_TRACKS,
    MAX_TRANSITION_MS, MIN_CROSSFADE_MS, MIN_GAIN_DB, MixerView, TrackView, rms_to_db,
};
