//! Lock-free parameter bank shared between control threads and the audio callback.
//!
//! Everything in here is a plain atomic: the control side (CLI, Tauri commands, and later
//! the MCP tools) writes, the audio thread reads once per block. Nothing here can block,
//! so a stuck UI can never stall audio.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Number of mixer lanes.
///
/// Lanes are pre-allocated so the audio callback never has to grow a collection. Adding a
/// track means filling a free lane, not resizing anything on the audio thread.
pub const MAX_TRACKS: usize = 16;

/// Quietest gain any control surface may request, in dB.
pub const MIN_GAIN_DB: f32 = -60.0;

/// Loudest gain any control surface may request, in dB.
pub const MAX_GAIN_DB: f32 = 12.0;

/// Default time constant for gain changes. ambientWeaver never hard-cuts audio.
pub const DEFAULT_RAMP_MS: f32 = 250.0;

/// Default duration of a triggered fade-in (the plan's track mock shows 2 s).
/// Default position of the custom-curve knob: the middle, which is a straight line.
pub const DEFAULT_CURVE_AMOUNT: f32 = 0.5;

/// Target slot meaning "whichever loaded lane comes after this one".
pub const HANDOVER_NEXT: u8 = u8::MAX;

pub const DEFAULT_FADE_IN_MS: f32 = 2_000.0;

/// What a session may hold in decoded audio. One clip is allowed to use all of it, which is about
/// an hour of 44.1/48 kHz stereo; anything larger is refused before it is decoded.
pub const MAX_SESSION_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Default duration of a triggered fade-out (the plan's track mock shows 3 s).
pub const DEFAULT_FADE_OUT_MS: f32 = 3_000.0;

/// Longest transition any caller may ask for: fades, crossfades and ramps all share it, so a
/// duration can never be silently cut from one limit to another.
pub const MAX_TRANSITION_MS: f32 = 60_000.0;

/// Shortest crossfade. A zero-length crossfade is a hard cut — the one thing the mixer promises
/// never to do — so it is lifted to something audible instead.
pub const MIN_CROSSFADE_MS: f32 = 100.0;

/// Longest *section* a marker may cover (the muffle filter). A section is not a transition, so
/// `MAX_TRANSITION_MS` would be the wrong ceiling: an hour-long muffle is a legitimate move.
pub const MAX_SECTION_MS: f32 = 3_600_000.0;

#[inline]
pub(crate) fn store_f32(atom: &AtomicU32, value: f32) {
    atom.store(value.to_bits(), Ordering::Relaxed);
}

#[inline]
pub(crate) fn load_f32(atom: &AtomicU32) -> f32 {
    f32::from_bits(atom.load(Ordering::Relaxed))
}

/// Clamp a requested gain into [`MIN_GAIN_DB`] to [`MAX_GAIN_DB`].
///
/// Every entry point that takes a gain from outside (UI, CLI, MCP) goes through this, so a
/// hostile or buggy caller cannot drive the mixer into clipping or NaNs.
pub fn clamp_gain_db(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
    } else {
        MIN_GAIN_DB
    }
}

pub fn db_to_linear(db: f32) -> f32 {
    10f32.powf(clamp_gain_db(db) / 20.0)
}

/// Meter level in dB. Silence floors at -120 dB, and the CLI, the app and the MCP tools all
/// report the same number because they all call this.
///
/// Computed in `f64` on purpose: `f32::log10` resolves to `log10f@GLIBC_2.43`, and one such call
/// makes every release artifact refuse to start on any distro older than the machine that built
/// it. `f64::log10` is the ancient `GLIBC_2.2.5` symbol, so this costs nothing but a cast.
pub fn rms_to_db(rms: f32) -> f32 {
    if rms.is_finite() && rms > 1e-6 {
        20.0 * (f64::from(rms).log10() as f32)
    } else {
        -120.0
    }
}

pub fn linear_to_db(linear: f32) -> f32 {
    match linear.partial_cmp(&0.0) {
        Some(std::cmp::Ordering::Greater) => {
            clamp_gain_db(20.0 * (f64::from(linear).log10() as f32))
        }
        _ => MIN_GAIN_DB,
    }
}

/// Shape of a gain transition, applied over the transition's progress `t` in `0..=1`.
///
/// The shape is evaluated per sample, so a transition always lands exactly on its target and
/// never needs a "snap" at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum FadeCurve {
    /// Straight line in amplitude: predictable for short corrections, but a long fade set this way
    /// is only 6 dB down halfway and sounds like "normal volume, then a drop".
    Linear,
    /// `t²`: slow start, faster finish — a musical shape, still gentle in the middle.
    Exponential,
    /// `sin(t·π/2)`: equal-power, so a crossfade keeps a constant perceived loudness.
    EqualPower,
    /// Straight line in decibels, −60 dB to unity: what a fade *sounds* like. Halfway through a
    /// one-minute fade it is 30 dB down, so the clip really does emerge from near silence. Default,
    /// because a fade that cannot be heard is the wrong default.
    #[default]
    Decibel,
    /// `t^k`, where the lane's shape knob picks k between 0.25 (quick rise) and 4 (slow rise),
    /// through 1 (linear) at the middle.
    Custom,
}

impl FadeCurve {
    /// Gain at position `t` in 0…1. Every curve starts silent (within 60 dB) and ends at unity.
    fn decibel_shape(t: f32) -> f32 {
        if t <= 0.0 {
            return 0.0; // exactly silent at the very start
        }
        // −60 dB at t = 0 up to 0 dB at t = 1: 10^((t − 1) · 60/20).
        10f32.powf((t - 1.0) * 3.0)
    }
}

impl FadeCurve {
    /// Gain at position `t` in 0…1. `amount` is the lane's shape knob and only `Custom` reads it.
    pub fn shape(self, t: f32, amount: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            FadeCurve::Linear => t,
            FadeCurve::Exponential => t * t,
            FadeCurve::EqualPower => (t * std::f32::consts::FRAC_PI_2).sin(),
            FadeCurve::Decibel => Self::decibel_shape(t),
            // 8^(2a − 1): a = 0 → t^0.125, a = 0.5 → t (linear), a = 1 → t^8. Any point in the unit
            // square picks one of these — the window takes the exponent as log(y)/log(x) — so a
            // hand-drawn curve is exact rather than fitted. The 8 is what makes the corners of that
            // square reachable; 4 left a band where the dot could not go where it was dragged.
            FadeCurve::Custom => t.powf(8f32.powf(2.0 * amount.clamp(0.0, 1.0) - 1.0)),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FadeCurve::Linear => "linear",
            FadeCurve::Exponential => "exponential",
            FadeCurve::EqualPower => "equal-power",
            FadeCurve::Decibel => "decibel",
            FadeCurve::Custom => "custom",
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            FadeCurve::Linear => 0,
            FadeCurve::Exponential => 1,
            FadeCurve::EqualPower => 2,
            FadeCurve::Decibel => 3,
            FadeCurve::Custom => 4,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            0 => FadeCurve::Linear,
            1 => FadeCurve::Exponential,
            2 => FadeCurve::EqualPower,
            3 => FadeCurve::Decibel,
            4 => FadeCurve::Custom,
            // An unknown discriminant means a corrupted atomic, not a preference.
            _ => FadeCurve::default(),
        }
    }
}

/// Per-lane parameters. Read by the audio callback at the start of every block.
#[derive(Debug)]
pub struct TrackParams {
    gain: AtomicU32,
    ramp_ms: AtomicU32,
    curve: AtomicU8,
    /// Shape knob for `FadeCurve::Custom` (0 = quick, 0.5 = linear, 1 = slow).
    curve_amount: AtomicU32,
    fade_in_ms: AtomicU32,
    fade_out_ms: AtomicU32,
    loop_enabled: AtomicBool,
    silenced: AtomicBool,
    /// Per-lane transport. Lanes start paused, so loading a file is never audible on its own.
    playing: AtomicBool,
    restart: AtomicU32,
    /// Handover marker: position in the clip (0 = none), crossfade length, and target lane
    /// (`HANDOVER_NEXT` = whichever loaded lane comes next).
    handover_at_ms: AtomicU32,
    handover_len_ms: AtomicU32,
    handover_slot: AtomicU8,
    /// Duck markers: fade down from this position, back up at that one, both over `duck_len_ms`.
    /// 0 means "no marker", which makes one marker a fade to the end and the other a fade from the
    /// start.
    duck_out_ms: AtomicU32,
    duck_in_ms: AtomicU32,
    duck_len_ms: AtomicU32,
    /// Muffle section: the low-pass closes from `muffle_at_ms` for `muffle_len_ms`, as hard as
    /// `muffle_amount` says (0 = open, 1 = as dark as it gets).
    muffle_at_ms: AtomicU32,
    muffle_len_ms: AtomicU32,
    muffle_amount: AtomicU32,
    /// How long the section takes to arrive and to leave. 0 keeps the built-in edge, so presets
    /// written before these existed sound exactly as they did.
    muffle_fade_in_ms: AtomicU32,
    muffle_fade_out_ms: AtomicU32,
    /// Scheduled transport: freeze this lane's playhead at `pause_at_ms`, resume it at
    /// `start_at_ms`. 0 means "no such node". The fades are how long each move takes, so a pause
    /// is a fade-out and a start a fade-in rather than a snap.
    pause_at_ms: AtomicU32,
    start_at_ms: AtomicU32,
    pause_fade_ms: AtomicU32,
    start_fade_ms: AtomicU32,
    /// How long this lane holds fire when something hands over to it (`entry` from its ladder),
    /// and the deadline a handover writes here so the lane can start itself when it is due.
    entry_wait_ms: AtomicU32,
    entry_due_ms: AtomicU32,
    /// Thin section: a high-pass from `thin_at_ms` for `thin_len_ms`, as thin as `thin_amount`.
    thin_at_ms: AtomicU32,
    thin_len_ms: AtomicU32,
    thin_amount: AtomicU32,
    thin_fade_in_ms: AtomicU32,
    thin_fade_out_ms: AtomicU32,
    /// Volume node: move this lane's gain to `volume_db` at `volume_at_ms`, over `volume_fade_ms`.
    volume_at_ms: AtomicU32,
    volume_fade_ms: AtomicU32,
    volume_db: AtomicU32,
    /// Where a seek wants the playhead, in source frames, plus the generation that announces it.
    seek_target: AtomicU64,
    seek: AtomicU32,
    source_rate: AtomicU32,
    source_frames: AtomicU64,
    position: AtomicU64,
    meter: AtomicU32,
}

/// Every field of [`TrackParams`] at once, so a lane swap cannot move half a lane.
///
/// This mirrors the struct field for field on purpose: adding a parameter breaks the build here
/// until it is listed, rather than silently staying behind on the lane that was swapped away.
struct ParamsSnapshot {
    gain: u32,
    ramp_ms: u32,
    curve: u8,
    curve_amount: u32,
    fade_in_ms: u32,
    fade_out_ms: u32,
    loop_enabled: bool,
    silenced: bool,
    playing: bool,
    restart: u32,
    handover_at_ms: u32,
    handover_len_ms: u32,
    handover_slot: u8,
    duck_out_ms: u32,
    duck_in_ms: u32,
    duck_len_ms: u32,
    muffle_at_ms: u32,
    muffle_len_ms: u32,
    muffle_amount: u32,
    muffle_fade_in_ms: u32,
    muffle_fade_out_ms: u32,
    pause_at_ms: u32,
    start_at_ms: u32,
    pause_fade_ms: u32,
    start_fade_ms: u32,
    entry_wait_ms: u32,
    entry_due_ms: u32,
    thin_at_ms: u32,
    thin_len_ms: u32,
    thin_amount: u32,
    thin_fade_in_ms: u32,
    thin_fade_out_ms: u32,
    volume_at_ms: u32,
    volume_fade_ms: u32,
    volume_db: u32,
    seek_target: u64,
    seek: u32,
    source_rate: u32,
    source_frames: u64,
    position: u64,
    meter: u32,
}

impl TrackParams {
    fn new() -> Self {
        Self {
            gain: AtomicU32::new(1.0f32.to_bits()),
            ramp_ms: AtomicU32::new(DEFAULT_RAMP_MS.to_bits()),
            curve: AtomicU8::new(FadeCurve::default().as_u8()),
            curve_amount: AtomicU32::new(DEFAULT_CURVE_AMOUNT.to_bits()),
            fade_in_ms: AtomicU32::new(DEFAULT_FADE_IN_MS.to_bits()),
            fade_out_ms: AtomicU32::new(DEFAULT_FADE_OUT_MS.to_bits()),
            loop_enabled: AtomicBool::new(false),
            silenced: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            restart: AtomicU32::new(0),
            handover_at_ms: AtomicU32::new(0),
            handover_len_ms: AtomicU32::new(3_000f32.to_bits()),
            handover_slot: AtomicU8::new(HANDOVER_NEXT),
            duck_out_ms: AtomicU32::new(0),
            duck_in_ms: AtomicU32::new(0),
            duck_len_ms: AtomicU32::new(1_000f32.to_bits()),
            muffle_at_ms: AtomicU32::new(0),
            muffle_len_ms: AtomicU32::new(4_000f32.to_bits()),
            muffle_amount: AtomicU32::new(0.6f32.to_bits()),
            muffle_fade_in_ms: AtomicU32::new(0),
            muffle_fade_out_ms: AtomicU32::new(0),
            pause_at_ms: AtomicU32::new(0),
            start_at_ms: AtomicU32::new(0),
            pause_fade_ms: AtomicU32::new(1_500f32.to_bits()),
            start_fade_ms: AtomicU32::new(1_000f32.to_bits()),
            entry_wait_ms: AtomicU32::new(0),
            entry_due_ms: AtomicU32::new(0),
            thin_at_ms: AtomicU32::new(0),
            thin_len_ms: AtomicU32::new(6_000f32.to_bits()),
            thin_amount: AtomicU32::new(0.6f32.to_bits()),
            thin_fade_in_ms: AtomicU32::new(0),
            thin_fade_out_ms: AtomicU32::new(0),
            volume_at_ms: AtomicU32::new(0),
            volume_fade_ms: AtomicU32::new(1_000f32.to_bits()),
            volume_db: AtomicU32::new(0),
            seek_target: AtomicU64::new(0),
            seek: AtomicU32::new(0),
            source_rate: AtomicU32::new(48_000),
            source_frames: AtomicU64::new(0),
            position: AtomicU64::new(0),
            meter: AtomicU32::new(0),
        }
    }

    pub fn gain_db(&self) -> f32 {
        linear_to_db(load_f32(&self.gain))
    }

    /// Linear (amplitude) gain, as read by the audio callback.
    pub(crate) fn linear_gain(&self) -> f32 {
        load_f32(&self.gain)
    }

    pub fn set_gain_db(&self, db: f32) {
        store_f32(&self.gain, db_to_linear(db));
    }

    pub fn ramp_ms(&self) -> f32 {
        load_f32(&self.ramp_ms)
    }

    /// Transition time used to reach the next gain target.
    pub fn set_ramp_ms(&self, ms: f32) {
        store_f32(&self.ramp_ms, ms.clamp(0.0, MAX_TRANSITION_MS));
    }

    pub fn curve(&self) -> FadeCurve {
        FadeCurve::from_u8(self.curve.load(Ordering::Relaxed))
    }

    pub fn curve_amount(&self) -> f32 {
        load_f32(&self.curve_amount)
    }

    pub fn set_curve_amount(&self, amount: f32) {
        store_f32(&self.curve_amount, amount.clamp(0.0, 1.0));
    }

    pub fn set_curve(&self, curve: FadeCurve) {
        self.curve.store(curve.as_u8(), Ordering::Relaxed);
    }

    pub fn fade_in_ms(&self) -> f32 {
        load_f32(&self.fade_in_ms)
    }

    pub fn set_fade_in_ms(&self, ms: f32) {
        store_f32(&self.fade_in_ms, ms.clamp(0.0, MAX_TRANSITION_MS));
    }

    pub fn fade_out_ms(&self) -> f32 {
        load_f32(&self.fade_out_ms)
    }

    pub fn set_fade_out_ms(&self, ms: f32) {
        store_f32(&self.fade_out_ms, ms.clamp(0.0, MAX_TRANSITION_MS));
    }

    pub fn loop_enabled(&self) -> bool {
        self.loop_enabled.load(Ordering::Relaxed)
    }

    pub fn playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Relaxed);
    }

    pub fn set_loop_enabled(&self, enabled: bool) {
        self.loop_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Silence keeps the playhead moving with the envelope at zero, so it can be undone.
    pub fn silenced(&self) -> bool {
        self.silenced.load(Ordering::Relaxed)
    }

    pub fn set_silenced(&self, silenced: bool) {
        self.silenced.store(silenced, Ordering::Relaxed);
    }

    pub(crate) fn restart_generation(&self) -> u32 {
        self.restart.load(Ordering::Relaxed)
    }

    /// Ask the audio thread to move this lane's playhead back to the start.
    pub fn handover(&self) -> (f32, f32, Option<usize>) {
        (
            load_f32(&self.handover_at_ms),
            load_f32(&self.handover_len_ms),
            (self.handover_slot.load(Ordering::Relaxed) != HANDOVER_NEXT)
                .then(|| usize::from(self.handover_slot.load(Ordering::Relaxed))),
        )
    }

    pub fn set_handover(&self, at_ms: f32, len_ms: f32, target: Option<usize>) {
        store_f32(
            &self.handover_at_ms,
            at_ms.clamp(0.0, MAX_TRANSITION_MS * 1_000.0),
        );
        store_f32(&self.handover_len_ms, len_ms.clamp(0.0, MAX_TRANSITION_MS));
        self.handover_slot.store(
            target.map_or(HANDOVER_NEXT, |slot| slot as u8),
            Ordering::Relaxed,
        );
    }

    pub fn duck(&self) -> (f32, f32, f32) {
        (
            load_f32(&self.duck_out_ms),
            load_f32(&self.duck_in_ms),
            load_f32(&self.duck_len_ms),
        )
    }

    pub fn set_duck(&self, out_ms: f32, in_ms: f32, len_ms: f32) {
        let longest = MAX_TRANSITION_MS * 1_000.0;
        store_f32(&self.duck_out_ms, out_ms.clamp(0.0, longest));
        store_f32(&self.duck_in_ms, in_ms.clamp(0.0, longest));
        store_f32(&self.duck_len_ms, len_ms.clamp(1.0, MAX_TRANSITION_MS));
    }

    /// Drop every marker band, keeping their lengths as the defaults for the next placement.
    ///
    /// A lane's markers belong to the clip on it: clearing the lane takes them with it, otherwise a
    /// band nobody placed any more fires as soon as the lane is refilled.
    pub fn clear_markers(&self) {
        self.set_handover(0.0, load_f32(&self.handover_len_ms), None);
        self.set_duck(0.0, 0.0, load_f32(&self.duck_len_ms));
        self.set_muffle(
            0.0,
            load_f32(&self.muffle_len_ms),
            load_f32(&self.muffle_amount),
            load_f32(&self.muffle_fade_in_ms),
            load_f32(&self.muffle_fade_out_ms),
        );
        self.set_transport_nodes(0.0, 0.0);
        self.set_entry_wait(0.0);
        self.set_entry_due(0.0);
        self.set_thin(
            0.0,
            load_f32(&self.thin_len_ms),
            load_f32(&self.thin_amount),
            load_f32(&self.thin_fade_in_ms),
            load_f32(&self.thin_fade_out_ms),
        );
        self.set_volume(0.0, load_f32(&self.volume_fade_ms), MIN_GAIN_DB);
    }

    /// The scheduled transport nodes: freeze at the first, resume at the second (0 = none).
    pub fn transport_nodes(&self) -> (f32, f32) {
        (load_f32(&self.pause_at_ms), load_f32(&self.start_at_ms))
    }

    pub fn set_transport_nodes(&self, pause_at_ms: f32, start_at_ms: f32) {
        store_f32(&self.pause_at_ms, pause_at_ms.clamp(0.0, MAX_SECTION_MS));
        store_f32(&self.start_at_ms, start_at_ms.clamp(0.0, MAX_SECTION_MS));
    }

    /// How long the pause and start moves take, in milliseconds.
    pub fn transport_fades(&self) -> (f32, f32) {
        (load_f32(&self.pause_fade_ms), load_f32(&self.start_fade_ms))
    }

    pub fn set_transport_fades(&self, pause_ms: f32, start_ms: f32) {
        store_f32(&self.pause_fade_ms, pause_ms.clamp(0.0, MAX_TRANSITION_MS));
        store_f32(&self.start_fade_ms, start_ms.clamp(0.0, MAX_TRANSITION_MS));
    }

    /// How long this lane holds fire when a handover activates it.
    pub fn entry_wait(&self) -> f32 {
        load_f32(&self.entry_wait_ms)
    }

    pub fn set_entry_wait(&self, wait_ms: f32) {
        store_f32(&self.entry_wait_ms, wait_ms.clamp(0.0, MAX_SECTION_MS));
    }

    /// The thin section: where it starts (0 = none), how long it lasts, how thin it gets, and how
    /// long each edge takes (0 = the built-in edge).
    pub fn thin(&self) -> (f32, f32, f32, f32, f32) {
        (
            load_f32(&self.thin_at_ms),
            load_f32(&self.thin_len_ms),
            load_f32(&self.thin_amount),
            load_f32(&self.thin_fade_in_ms),
            load_f32(&self.thin_fade_out_ms),
        )
    }

    pub fn set_thin(
        &self,
        at_ms: f32,
        len_ms: f32,
        amount: f32,
        fade_in_ms: f32,
        fade_out_ms: f32,
    ) {
        store_f32(&self.thin_at_ms, at_ms.clamp(0.0, MAX_SECTION_MS));
        store_f32(&self.thin_len_ms, len_ms.clamp(0.0, MAX_SECTION_MS));
        store_f32(&self.thin_amount, amount.clamp(0.0, 1.0));
        // An edge longer than the section would never finish arriving, so it is bounded by it.
        store_f32(
            &self.thin_fade_in_ms,
            fade_in_ms.clamp(0.0, len_ms.max(0.0)),
        );
        store_f32(
            &self.thin_fade_out_ms,
            fade_out_ms.clamp(0.0, len_ms.max(0.0)),
        );
    }

    /// The volume node: when the move happens (0 = none), how long it takes, where it lands (dB).
    pub fn volume(&self) -> (f32, f32, f32) {
        (
            load_f32(&self.volume_at_ms),
            load_f32(&self.volume_fade_ms),
            linear_to_db(load_f32(&self.volume_db)),
        )
    }

    /// Stored linear so the callback can compare without a log; `volume()` reports it in dB.
    pub fn set_volume(&self, at_ms: f32, fade_ms: f32, db: f32) {
        store_f32(&self.volume_at_ms, at_ms.clamp(0.0, MAX_SECTION_MS));
        store_f32(&self.volume_fade_ms, fade_ms.clamp(0.0, MAX_TRANSITION_MS));
        store_f32(&self.volume_db, db_to_linear(db));
    }

    /// Deadline (session milliseconds) a handover sets so a waiting lane starts itself.
    pub fn entry_due(&self) -> f32 {
        load_f32(&self.entry_due_ms)
    }

    pub fn set_entry_due(&self, due_ms: f32) {
        store_f32(&self.entry_due_ms, due_ms.max(0.0));
    }

    /// The muffle section: where it starts (0 = none), how long it lasts, how dark it gets, and how
    /// long each edge takes (0 = the built-in edge).
    pub fn muffle(&self) -> (f32, f32, f32, f32, f32) {
        (
            load_f32(&self.muffle_at_ms),
            load_f32(&self.muffle_len_ms),
            load_f32(&self.muffle_amount),
            load_f32(&self.muffle_fade_in_ms),
            load_f32(&self.muffle_fade_out_ms),
        )
    }

    /// Place (or clear, with `at_ms == 0`) the muffle section.
    ///
    /// `amount` runs 0…1: 0 leaves the clip untouched, 1 closes the filter as far as it goes. The
    /// length is a *section*, not a transition, so it is bounded by the session rather than by
    /// `MAX_TRANSITION_MS` (a muffled hour is legal, a muffled minute for a crossfade is not).
    pub fn set_muffle(
        &self,
        at_ms: f32,
        len_ms: f32,
        amount: f32,
        fade_in_ms: f32,
        fade_out_ms: f32,
    ) {
        store_f32(&self.muffle_at_ms, at_ms.clamp(0.0, MAX_SECTION_MS));
        store_f32(&self.muffle_len_ms, len_ms.clamp(0.0, MAX_SECTION_MS));
        store_f32(&self.muffle_amount, amount.clamp(0.0, 1.0));
        store_f32(
            &self.muffle_fade_in_ms,
            fade_in_ms.clamp(0.0, len_ms.max(0.0)),
        );
        store_f32(
            &self.muffle_fade_out_ms,
            fade_out_ms.clamp(0.0, len_ms.max(0.0)),
        );
    }

    /// Exchange every parameter with another lane's set.
    ///
    /// A lane swap has to move more than the buffer: the gain, the curve, the markers and the
    /// seek/restart generations all describe that clip, so leaving any of them behind would either
    /// change the sound or make the callback act on a request meant for the other lane.
    pub(crate) fn swap(&self, other: &TrackParams) {
        let (mine, theirs) = (self.snapshot(), other.snapshot());
        self.restore(theirs);
        other.restore(mine);
    }

    fn snapshot(&self) -> ParamsSnapshot {
        ParamsSnapshot {
            gain: self.gain.load(Ordering::Relaxed),
            ramp_ms: self.ramp_ms.load(Ordering::Relaxed),
            curve: self.curve.load(Ordering::Relaxed),
            curve_amount: self.curve_amount.load(Ordering::Relaxed),
            fade_in_ms: self.fade_in_ms.load(Ordering::Relaxed),
            fade_out_ms: self.fade_out_ms.load(Ordering::Relaxed),
            loop_enabled: self.loop_enabled.load(Ordering::Relaxed),
            silenced: self.silenced.load(Ordering::Relaxed),
            playing: self.playing.load(Ordering::Relaxed),
            restart: self.restart.load(Ordering::Relaxed),
            handover_at_ms: self.handover_at_ms.load(Ordering::Relaxed),
            handover_len_ms: self.handover_len_ms.load(Ordering::Relaxed),
            handover_slot: self.handover_slot.load(Ordering::Relaxed),
            duck_out_ms: self.duck_out_ms.load(Ordering::Relaxed),
            duck_in_ms: self.duck_in_ms.load(Ordering::Relaxed),
            duck_len_ms: self.duck_len_ms.load(Ordering::Relaxed),
            muffle_at_ms: self.muffle_at_ms.load(Ordering::Relaxed),
            muffle_len_ms: self.muffle_len_ms.load(Ordering::Relaxed),
            muffle_amount: self.muffle_amount.load(Ordering::Relaxed),
            muffle_fade_in_ms: self.muffle_fade_in_ms.load(Ordering::Relaxed),
            muffle_fade_out_ms: self.muffle_fade_out_ms.load(Ordering::Relaxed),
            pause_at_ms: self.pause_at_ms.load(Ordering::Relaxed),
            start_at_ms: self.start_at_ms.load(Ordering::Relaxed),
            pause_fade_ms: self.pause_fade_ms.load(Ordering::Relaxed),
            start_fade_ms: self.start_fade_ms.load(Ordering::Relaxed),
            entry_wait_ms: self.entry_wait_ms.load(Ordering::Relaxed),
            entry_due_ms: self.entry_due_ms.load(Ordering::Relaxed),
            thin_at_ms: self.thin_at_ms.load(Ordering::Relaxed),
            thin_len_ms: self.thin_len_ms.load(Ordering::Relaxed),
            thin_amount: self.thin_amount.load(Ordering::Relaxed),
            thin_fade_in_ms: self.thin_fade_in_ms.load(Ordering::Relaxed),
            thin_fade_out_ms: self.thin_fade_out_ms.load(Ordering::Relaxed),
            volume_at_ms: self.volume_at_ms.load(Ordering::Relaxed),
            volume_fade_ms: self.volume_fade_ms.load(Ordering::Relaxed),
            volume_db: self.volume_db.load(Ordering::Relaxed),
            seek_target: self.seek_target.load(Ordering::Relaxed),
            seek: self.seek.load(Ordering::Relaxed),
            source_rate: self.source_rate.load(Ordering::Relaxed),
            source_frames: self.source_frames.load(Ordering::Relaxed),
            position: self.position.load(Ordering::Relaxed),
            meter: self.meter.load(Ordering::Relaxed),
        }
    }

    fn restore(&self, saved: ParamsSnapshot) {
        self.gain.store(saved.gain, Ordering::Relaxed);
        self.ramp_ms.store(saved.ramp_ms, Ordering::Relaxed);
        self.curve.store(saved.curve, Ordering::Relaxed);
        self.curve_amount
            .store(saved.curve_amount, Ordering::Relaxed);
        self.fade_in_ms.store(saved.fade_in_ms, Ordering::Relaxed);
        self.fade_out_ms.store(saved.fade_out_ms, Ordering::Relaxed);
        self.loop_enabled
            .store(saved.loop_enabled, Ordering::Relaxed);
        self.silenced.store(saved.silenced, Ordering::Relaxed);
        self.playing.store(saved.playing, Ordering::Relaxed);
        self.restart.store(saved.restart, Ordering::Relaxed);
        self.handover_at_ms
            .store(saved.handover_at_ms, Ordering::Relaxed);
        self.handover_len_ms
            .store(saved.handover_len_ms, Ordering::Relaxed);
        self.handover_slot
            .store(saved.handover_slot, Ordering::Relaxed);
        self.duck_out_ms.store(saved.duck_out_ms, Ordering::Relaxed);
        self.duck_in_ms.store(saved.duck_in_ms, Ordering::Relaxed);
        self.duck_len_ms.store(saved.duck_len_ms, Ordering::Relaxed);
        self.muffle_at_ms
            .store(saved.muffle_at_ms, Ordering::Relaxed);
        self.muffle_len_ms
            .store(saved.muffle_len_ms, Ordering::Relaxed);
        self.muffle_amount
            .store(saved.muffle_amount, Ordering::Relaxed);
        self.muffle_fade_in_ms
            .store(saved.muffle_fade_in_ms, Ordering::Relaxed);
        self.muffle_fade_out_ms
            .store(saved.muffle_fade_out_ms, Ordering::Relaxed);
        self.pause_at_ms.store(saved.pause_at_ms, Ordering::Relaxed);
        self.start_at_ms.store(saved.start_at_ms, Ordering::Relaxed);
        self.pause_fade_ms
            .store(saved.pause_fade_ms, Ordering::Relaxed);
        self.start_fade_ms
            .store(saved.start_fade_ms, Ordering::Relaxed);
        self.entry_wait_ms
            .store(saved.entry_wait_ms, Ordering::Relaxed);
        self.entry_due_ms
            .store(saved.entry_due_ms, Ordering::Relaxed);
        self.thin_at_ms.store(saved.thin_at_ms, Ordering::Relaxed);
        self.thin_len_ms.store(saved.thin_len_ms, Ordering::Relaxed);
        self.thin_amount.store(saved.thin_amount, Ordering::Relaxed);
        self.thin_fade_in_ms
            .store(saved.thin_fade_in_ms, Ordering::Relaxed);
        self.thin_fade_out_ms
            .store(saved.thin_fade_out_ms, Ordering::Relaxed);
        self.volume_at_ms
            .store(saved.volume_at_ms, Ordering::Relaxed);
        self.volume_fade_ms
            .store(saved.volume_fade_ms, Ordering::Relaxed);
        self.volume_db.store(saved.volume_db, Ordering::Relaxed);
        self.seek_target.store(saved.seek_target, Ordering::Relaxed);
        self.seek.store(saved.seek, Ordering::Relaxed);
        self.source_rate.store(saved.source_rate, Ordering::Relaxed);
        self.source_frames
            .store(saved.source_frames, Ordering::Relaxed);
        self.position.store(saved.position, Ordering::Relaxed);
        self.meter.store(saved.meter, Ordering::Relaxed);
    }

    pub(crate) fn seek_generation(&self) -> u32 {
        self.seek.load(Ordering::Relaxed)
    }

    pub(crate) fn seek_target(&self) -> u64 {
        self.seek_target.load(Ordering::Relaxed)
    }

    /// Ask the audio thread to put the playhead at `frame` (source frames). The target is stored
    /// before the generation is bumped, so a reader that sees a new generation sees its target too.
    pub fn request_seek(&self, frame: u64) {
        self.seek_target.store(frame, Ordering::Relaxed);
        self.seek.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request_restart(&self) {
        self.restart.fetch_add(1, Ordering::Relaxed);
    }

    pub fn source_rate(&self) -> u32 {
        self.source_rate.load(Ordering::Relaxed)
    }

    pub fn source_frames(&self) -> u64 {
        self.source_frames.load(Ordering::Relaxed)
    }

    /// Length of the loaded clip in ms (0 while the lane is empty).
    pub fn clip_ms(&self) -> f32 {
        let rate = self.source_rate().max(1);
        (self.source_frames() as f64 * 1_000.0 / f64::from(rate)) as f32
    }

    /// Put the playhead where a test needs it. The audio thread owns this in a real session.
    #[cfg(test)]
    pub(crate) fn set_position_frames(&self, frames: u64) {
        self.position.store(frames, Ordering::Relaxed);
    }

    /// Whether the playhead sits on the clip's last frame.
    ///
    /// The audio thread holds it there when a clip runs out (a looping lane never gets here), so
    /// this is how the control side notices that a playlist owes the lane its next entry.
    pub fn at_clip_end(&self) -> bool {
        let frames = self.source_frames();
        frames > 0 && self.position.load(Ordering::Relaxed) as f64 + 1.0 >= frames as f64
    }

    /// Playhead in seconds of source material (for progress display and seeking).
    pub fn position_s(&self) -> f64 {
        let rate = self.source_rate().max(1) as f64;
        self.position.load(Ordering::Relaxed) as f64 / rate
    }

    pub fn meter(&self) -> f32 {
        load_f32(&self.meter)
    }

    pub(crate) fn describe_loaded(&self, sample_rate: u32, frames: u64) {
        self.source_rate.store(sample_rate, Ordering::Relaxed);
        self.source_frames.store(frames, Ordering::Relaxed);
        self.position.store(0, Ordering::Relaxed);
        self.meter.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn store_position(&self, frame: u64) {
        self.position.store(frame, Ordering::Relaxed);
    }

    pub(crate) fn store_meter(&self, rms: f32) {
        store_f32(&self.meter, rms);
    }
}

/// The authoritative, shared mixer state.
pub struct MixerShared {
    master_gain: AtomicU32,
    master_meter: AtomicU32,
    stream_errors: AtomicU32,
    playing: AtomicBool,
    tracks: [TrackParams; MAX_TRACKS],
}

impl MixerShared {
    pub fn new() -> Self {
        Self {
            master_gain: AtomicU32::new(1.0f32.to_bits()),
            master_meter: AtomicU32::new(0f32.to_bits()),
            stream_errors: AtomicU32::new(0),
            playing: AtomicBool::new(false),
            tracks: std::array::from_fn(|_| TrackParams::new()),
        }
    }

    /// Lane parameters. Panics on an out-of-range slot, which is a programmer error: every
    /// external entry point validates the slot first.
    pub fn track(&self, slot: usize) -> &TrackParams {
        &self.tracks[slot]
    }

    pub fn master_gain_db(&self) -> f32 {
        linear_to_db(load_f32(&self.master_gain))
    }

    pub(crate) fn master_gain_linear(&self) -> f32 {
        load_f32(&self.master_gain)
    }

    pub fn set_master_gain_db(&self, db: f32) {
        store_f32(&self.master_gain, db_to_linear(db));
    }

    pub fn master_meter(&self) -> f32 {
        load_f32(&self.master_meter)
    }

    /// How many errors the backend's stream callback has reported (device gone, xruns, ...).
    /// A count rather than a message keeps the callback allocation- and lock-free.
    pub fn stream_errors(&self) -> u32 {
        self.stream_errors.load(Ordering::Relaxed)
    }

    pub(crate) fn record_stream_error(&self) {
        self.stream_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// A fresh stream starts with a clean record; the old count was about the old device.
    pub(crate) fn reset_stream_errors(&self) {
        self.stream_errors.store(0, Ordering::Relaxed);
    }

    pub fn playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Relaxed);
    }

    pub(crate) fn store_master_meter(&self, rms: f32) {
        store_f32(&self.master_meter, rms);
    }

    /// Serializable snapshot of the mixer, used by the Tauri layer and (later) MCP resources.
    /// Track labels and file paths are control-thread data, so `Engine::view` fills them in.
    pub fn view(&self) -> MixerView {
        MixerView {
            max_tracks: self.tracks.len(),
            playing: self.playing(),
            stream_errors: self.stream_errors(),
            master_gain_db: self.master_gain_db(),
            master_meter: self.master_meter(),
            tracks: self
                .tracks
                .iter()
                .enumerate()
                .map(|(slot, track)| {
                    let (handover_at_ms, handover_len_ms, handover_slot) = track.handover();
                    let (duck_out_ms, duck_in_ms, duck_len_ms) = track.duck();
                    let (
                        muffle_at_ms,
                        muffle_len_ms,
                        muffle_amount,
                        muffle_fade_in,
                        muffle_fade_out,
                    ) = track.muffle();
                    let (pause_at_ms, start_at_ms) = track.transport_nodes();
                    let (thin_at_ms, thin_len_ms, thin_amount, thin_fade_in, thin_fade_out) =
                        track.thin();
                    let (volume_at_ms, volume_fade_ms, volume_db) = track.volume();
                    let (pause_fade_ms, start_fade_ms) = track.transport_fades();
                    TrackView {
                        slot,
                        handover_at_ms,
                        handover_len_ms,
                        handover_slot,
                        duck_out_ms,
                        duck_in_ms,
                        duck_len_ms,
                        muffle_at_ms,
                        muffle_len_ms,
                        muffle_amount,
                        muffle_fade_in_ms: muffle_fade_in,
                        muffle_fade_out_ms: muffle_fade_out,
                        pause_at_ms,
                        start_at_ms,
                        pause_fade_ms,
                        start_fade_ms,
                        entry_wait_ms: track.entry_wait(),
                        thin_at_ms,
                        thin_len_ms,
                        thin_amount,
                        thin_fade_in_ms: thin_fade_in,
                        thin_fade_out_ms: thin_fade_out,
                        volume_at_ms,
                        volume_fade_ms,
                        volume_db,
                        // Waits and the chain itself are control-thread data; `Engine::view`
                        // fills them in.
                        wait_spans: Vec::new(),
                        switch_at_ms: 0.0,
                        playlist_folder: None,
                        playlist_len: 0,
                        playlist_index: 0,
                        autoplay: true,
                        markers: Vec::new(),
                        playing: track.playing(),
                        load_id: 0,
                        label: None,
                        file: None,
                        gain_db: track.gain_db(),
                        ramp_ms: track.ramp_ms(),
                        curve: track.curve(),
                        curve_amount: track.curve_amount(),
                        fade_in_ms: track.fade_in_ms(),
                        fade_out_ms: track.fade_out_ms(),
                        loop_enabled: track.loop_enabled(),
                        silenced: track.silenced(),
                        loaded: track.source_frames() > 0,
                        duration_s: track.source_frames() as f64
                            / track.source_rate().max(1) as f64,
                        position_s: track.position_s(),
                        meter: track.meter(),
                    }
                })
                .collect(),
        }
    }
}

impl Default for MixerShared {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TrackView {
    pub slot: usize,
    /// Handover marker: position in the clip, crossfade length, target lane (null = next loaded).
    pub handover_at_ms: f32,
    pub handover_len_ms: f32,
    pub handover_slot: Option<usize>,
    /// Duck markers: down from `duck_out_ms`, back up at `duck_in_ms`, over `duck_len_ms`.
    pub duck_out_ms: f32,
    pub duck_in_ms: f32,
    pub duck_len_ms: f32,
    /// Muffle section: starts at `muffle_at_ms` (0 = none), lasts `muffle_len_ms`, as dark as
    /// `muffle_amount` (0 = open, 1 = fully muffled).
    pub muffle_at_ms: f32,
    pub muffle_len_ms: f32,
    pub muffle_amount: f32,
    /// How long each edge of the section takes, so the track can draw the ramp it will follow.
    /// 0 means the built-in edge, which is what a preset written before these existed carries.
    pub muffle_fade_in_ms: f32,
    pub muffle_fade_out_ms: f32,
    /// Scheduled transport nodes: freeze this lane's playhead here, resume it there (0 = none),
    /// each over its own fade.
    pub pause_at_ms: f32,
    pub start_at_ms: f32,
    pub pause_fade_ms: f32,
    pub start_fade_ms: f32,
    /// How long the lane waits before it takes over from a handover.
    pub entry_wait_ms: f32,
    /// Thin section: a high-pass from `thin_at_ms` for `thin_len_ms`, as thin as `thin_amount`.
    pub thin_at_ms: f32,
    pub thin_len_ms: f32,
    pub thin_amount: f32,
    pub thin_fade_in_ms: f32,
    pub thin_fade_out_ms: f32,
    /// Volume node: the lane's gain moves to `volume_db` at `volume_at_ms`, over `volume_fade_ms`.
    pub volume_at_ms: f32,
    pub volume_fade_ms: f32,
    pub volume_db: f32,
    /// Every wait node's resolved span in the clip, so the track can draw the gaps it makes.
    /// Waits may repeat, so this is a list rather than a pair of atomics; the control thread fills
    /// it in from the chain (the audio thread never needs it).
    pub wait_spans: Vec<[f32; 2]>,
    /// Where the lane's `switch to` node lands in the clip (0 = none). A moment, not a section.
    pub switch_at_ms: f32,
    /// The folder this lane plays through, when it has a playlist. The names themselves arrive from
    /// `Engine::playlist(slot)` rather than on every poll: a folder can hold hundreds of files.
    pub playlist_folder: Option<String>,
    pub playlist_len: usize,
    /// Which entry of that folder is loaded now.
    pub playlist_index: usize,
    /// Whether an advance starts the clip it loads (see the playlist spec in `docs/ROADMAP.md`).
    pub autoplay: bool,
    /// The marker chain, in the order the window lists it. Filled in by the control thread; the
    /// fields above hold the resolved milliseconds the audio thread reads.
    pub markers: Vec<crate::engine::MarkerSpec>,
    /// Whether this lane's own transport is running.
    pub playing: bool,
    /// Bumped every time audio is loaded into this slot, so the window knows to refetch its shape
    /// even when the file path is unchanged.
    pub load_id: u32,
    /// Display name, normally the file stem. Filled in by the control thread.
    pub label: Option<String>,
    /// Source file path, when the lane was filled from a file. Filled in by the control thread.
    pub file: Option<String>,
    pub gain_db: f32,
    pub ramp_ms: f32,
    pub curve: FadeCurve,
    /// Shape knob for `Custom` (ignored by the built-in curves).
    pub curve_amount: f32,
    pub fade_in_ms: f32,
    pub fade_out_ms: f32,
    pub loop_enabled: bool,
    pub silenced: bool,
    pub loaded: bool,
    pub duration_s: f64,
    pub position_s: f64,
    pub meter: f32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MixerView {
    /// Lane slots the engine has. The window shows as many as it likes, up to this.
    pub max_tracks: usize,
    pub playing: bool,
    /// Backend stream errors since start; non-zero means the output device is in trouble.
    pub stream_errors: u32,
    pub master_gain_db: f32,
    pub master_meter: f32,
    pub tracks: Vec<TrackView>,
}

/// Shrink a pair of clip fades that do not fit into `room_ms`, keeping their proportions.
///
/// Clip fades are positions in the clip: the fade-in rises from its start, the fade-out falls to
/// its end. When the two add up to more than the clip they overlap, the clip never reaches full
/// level (2 s in + 3 s out on a 1.7 s clip peaks at about −70 dB on the decibel curve), and the
/// window's handles land on the wrong ends. Pairs that already fit are returned unchanged.
pub fn fit_fades(fade_in_ms: f32, fade_out_ms: f32, room_ms: f32) -> (f32, f32) {
    let fade_in_ms = fade_in_ms.max(0.0);
    let fade_out_ms = fade_out_ms.max(0.0);
    let room_ms = room_ms.max(0.0);
    let total = fade_in_ms + fade_out_ms;
    if total <= room_ms || total <= 0.0 {
        return (fade_in_ms, fade_out_ms);
    }
    let scale = room_ms / total;
    (fade_in_ms * scale, fade_out_ms * scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gains_are_clamped_to_the_supported_range() {
        assert_eq!(clamp_gain_db(999.0), MAX_GAIN_DB);
        assert_eq!(clamp_gain_db(-999.0), MIN_GAIN_DB);
        assert_eq!(clamp_gain_db(f32::NAN), MIN_GAIN_DB);
        assert_eq!(db_to_linear(0.0), 1.0);
    }

    #[test]
    fn atomics_round_trip_through_db() {
        let shared = MixerShared::new();
        shared.set_master_gain_db(-6.0);
        assert!((shared.master_gain_db() + 6.0).abs() < 0.01);
        shared.track(3).set_gain_db(-12.0);
        assert!((shared.track(3).gain_db() + 12.0).abs() < 0.01);
    }

    #[test]
    fn curves_hit_both_endpoints() {
        for curve in [
            FadeCurve::Linear,
            FadeCurve::Exponential,
            FadeCurve::EqualPower,
            FadeCurve::Decibel,
            FadeCurve::Custom,
        ] {
            assert_eq!(curve.shape(0.0, 0.5), 0.0, "{curve:?} must start at zero");
            assert!(
                (curve.shape(1.0, 0.5) - 1.0).abs() < 1e-6,
                "{curve:?} must reach one"
            );
            assert!(curve.shape(0.5, 0.5) <= 1.0 && curve.shape(0.5, 0.5) >= 0.0);
        }
        // Equal-power is the loudest shape in the middle, exponential the quietest.
        assert!(FadeCurve::Exponential.shape(0.5, 0.5) < FadeCurve::Linear.shape(0.5, 0.5));
        assert!(FadeCurve::EqualPower.shape(0.5, 0.5) > FadeCurve::Linear.shape(0.5, 0.5));
    }

    #[test]
    fn curve_selection_round_trips_through_the_atomic() {
        let shared = MixerShared::new();
        for curve in [
            FadeCurve::Exponential,
            FadeCurve::EqualPower,
            FadeCurve::Linear,
            FadeCurve::Decibel,
        ] {
            shared.track(0).set_curve(curve);
            assert_eq!(shared.track(0).curve(), curve);
        }
    }

    #[test]
    fn meter_levels_have_one_definition() {
        assert_eq!(rms_to_db(0.0), -120.0);
        assert_eq!(rms_to_db(f32::NAN), -120.0);
        assert!((rms_to_db(1.0) - 0.0).abs() < 1e-6);
        assert!((rms_to_db(0.5) + 6.0206).abs() < 0.001);
    }

    #[test]
    fn transitions_share_one_upper_limit() {
        let shared = MixerShared::new();
        let track = shared.track(0);

        // What the UI and the tools offer must survive the clamp.
        track.set_ramp_ms(30_000.0);
        track.set_fade_in_ms(30_000.0);
        track.set_fade_out_ms(30_000.0);
        assert_eq!(track.ramp_ms(), 30_000.0);
        assert_eq!(track.fade_in_ms(), 30_000.0);
        assert_eq!(track.fade_out_ms(), 30_000.0);

        // And all three stop at the same place.
        track.set_ramp_ms(MAX_TRANSITION_MS * 10.0);
        track.set_fade_in_ms(MAX_TRANSITION_MS * 10.0);
        track.set_fade_out_ms(MAX_TRANSITION_MS * 10.0);
        assert_eq!(track.ramp_ms(), MAX_TRANSITION_MS);
        assert_eq!(track.fade_in_ms(), MAX_TRANSITION_MS);
        assert_eq!(track.fade_out_ms(), MAX_TRANSITION_MS);
    }

    #[test]
    fn stream_errors_are_counted_and_visible() {
        let shared = MixerShared::new();
        assert_eq!(shared.stream_errors(), 0);
        shared.record_stream_error();
        shared.record_stream_error();
        assert_eq!(shared.stream_errors(), 2);
        assert_eq!(shared.view().stream_errors, 2);
    }

    #[test]
    fn restart_generation_only_moves_forward() {
        let shared = MixerShared::new();
        let before = shared.track(1).restart_generation();
        shared.track(1).request_restart();
        shared.track(1).request_restart();
        assert_eq!(shared.track(1).restart_generation(), before + 2);
    }

    #[test]
    fn the_custom_knob_moves_between_quick_linear_and_slow() {
        // 0 is a fast rise, 0.5 a straight line, 1 a slow one; the ends stay anchored.
        let at = |amount: f32| FadeCurve::Custom.shape(0.25, amount);
        assert!(at(0.0) > at(0.5), "a low knob rises faster than linear");
        assert!((at(0.5) - 0.25).abs() < 1e-5, "the middle is t itself");
        assert!(at(1.0) < at(0.5), "a high knob rises slower");
        for amount in [0.0, 0.25, 0.5, 0.75, 1.0] {
            assert_eq!(FadeCurve::Custom.shape(0.0, amount), 0.0);
            assert!((FadeCurve::Custom.shape(1.0, amount) - 1.0).abs() < 1e-5);
        }
        // Monotonic in t, whatever the knob says.
        for amount in [0.0, 0.5, 1.0] {
            let mut previous = 0.0;
            for step in 0..=10 {
                let value = FadeCurve::Custom.shape(step as f32 / 10.0, amount);
                assert!(value >= previous - 1e-6, "amount {amount} dips at {step}");
                previous = value;
            }
        }
    }

    #[test]
    fn fades_that_fit_are_left_alone() {
        assert_eq!(fit_fades(2_000.0, 3_000.0, 60_000.0), (2_000.0, 3_000.0));
        assert_eq!(fit_fades(2_000.0, 3_000.0, 5_000.0), (2_000.0, 3_000.0));
        assert_eq!(fit_fades(0.0, 0.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn fades_that_overlap_shrink_in_proportion() {
        let (fade_in, fade_out) = fit_fades(2_000.0, 3_000.0, 1_000.0);
        assert!((fade_in - 400.0).abs() < 0.01, "{fade_in}");
        assert!((fade_out - 600.0).abs() < 0.01, "{fade_out}");
    }
}
