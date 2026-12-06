//! The tool surface an agent sees, plus the dispatch that maps it onto [`MixerApi`].
//!
//! Every argument is validated here — slot bounds, finite numbers, clamped gains, curve names and
//! (for `load_file`) the path policy — so a misbehaving agent gets a tool error instead of
//! disturbing the mixer.

use std::path::PathBuf;

use ambientweaver_audio::{FadeCurve, MixerView, OutputStatus};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::handler::MixerApi;
use crate::paths::PathPolicy;

/// Outcome of one `tools/call`.
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
}

impl ToolResult {
    fn ok(value: Value) -> Self {
        Self {
            text: serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
            is_error: false,
        }
    }

    fn message(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

fn slot_schema(description: &str) -> Value {
    json!({ "type": "integer", "minimum": 0, "description": description })
}

/// Every tool this server exposes, in the order an agent should discover them.
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "list_tracks",
            description: "Current mixer state: every lane's label, gain, curve, loop/silence \
                          flags, playhead and level, plus the master gain.",
            input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        },
        ToolDefinition {
            name: "set_master_gain",
            description: "Set the master fader in dB (clamped to -60..+12).",
            input_schema: json!({
                "type": "object",
                "properties": { "gain_db": { "type": "number", "description": "gain in dB" } },
                "required": ["gain_db"]
            }),
        },
        ToolDefinition {
            name: "set_playing",
            description: "Start or pause the whole mixer. Pausing fades lanes out over their ramp \
                          time and freezes their playheads.",
            input_schema: json!({
                "type": "object",
                "properties": { "playing": { "type": "boolean" } },
                "required": ["playing"]
            }),
        },
        ToolDefinition {
            name: "set_track_gain",
            description: "Set one lane's gain in dB (clamped to -60..+12). The change is always \
                          ramped, never a hard cut.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane index"),
                    "gain_db": { "type": "number" }
                },
                "required": ["slot", "gain_db"]
            }),
        },
        ToolDefinition {
            name: "set_track_loop",
            description: "Turn looping on or off for one lane.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane index"),
                    "enabled": { "type": "boolean" }
                },
                "required": ["slot", "enabled"]
            }),
        },
        ToolDefinition {
            name: "toggle_loop",
            description: "Flip one lane's loop flag.",
            input_schema: json!({
                "type": "object",
                "properties": { "slot": slot_schema("lane index") },
                "required": ["slot"]
            }),
        },
        ToolDefinition {
            name: "trigger_fade",
            description: "Fade one lane in (restarting it from the top) or out (keeping its \
                          playhead) over the given duration.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane index"),
                    "direction": { "type": "string", "enum": ["in", "out"] },
                    "duration_ms": { "type": "number", "minimum": 0, "description": "defaults to the lane's configured fade time" }
                },
                "required": ["slot", "direction"]
            }),
        },
        ToolDefinition {
            name: "crossfade",
            description: "Weave one lane into another: equal-power fade over duration_ms, the \
                          incoming lane restarts from the top.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "from": slot_schema("lane fading out"),
                    "to": slot_schema("lane fading in"),
                    "duration_ms": { "type": "number", "minimum": 0, "description": "default 5000" }
                },
                "required": ["from", "to"]
            }),
        },
        ToolDefinition {
            name: "silence_track",
            description: "Silence a lane (fade to zero, playhead keeps running) or unsilence it.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane index"),
                    "silenced": { "type": "boolean", "description": "default true" },
                    "duration_ms": { "type": "number", "minimum": 0 }
                },
                "required": ["slot"]
            }),
        },
        ToolDefinition {
            name: "set_track_curve",
            description: "Choose the fade shape for a lane: decibel (−60 dB ramp, the default and \
                          the one that sounds like a fade), exponential, equal-power or linear.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane index"),
                    "curve": {
                        "type": "string",
                        "enum": ["decibel", "exponential", "equal-power", "linear", "custom"]
                    }
                },
                "required": ["slot", "curve"]
            }),
        },
        ToolDefinition {
            name: "load_file",
            description: "Load an audio file into a lane. Only paths under the allowed roots are \
                          accepted; the lane fades in from silence.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane index"),
                    "path": { "type": "string", "description": "absolute path to an audio file" }
                },
                "required": ["slot", "path"]
            }),
        },
        ToolDefinition {
            name: "clear_track",
            description: "Empty a lane.",
            input_schema: json!({
                "type": "object",
                "properties": { "slot": slot_schema("lane index") },
                "required": ["slot"]
            }),
        },
        ToolDefinition {
            name: "swap_tracks",
            description: "Trade places between two lanes, audio and settings included. The lane that \
                          is playing keeps playing from the same position, so reordering never \
                          interrupts the mix.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "from": slot_schema("lane to move"),
                    "to": slot_schema("lane it trades places with")
                },
                "required": ["from", "to"]
            }),
        },
        ToolDefinition {
            name: "set_playlist",
            description: "Play a lane through a folder instead of a single file: its audio files, in \
                          name order, one after another. The first clip is loaded and left paused. \
                          Pass null to go back to the file the lane has.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane that plays the folder"),
                    "folder": { "type": ["string", "null"], "description": "absolute path of a folder of audio files, or null to clear the playlist" }
                },
                "required": ["slot", "folder"]
            }),
        },
        ToolDefinition {
            name: "play_playlist_entry",
            description: "Load one entry of a lane's playlist now and start it, skipping the rest of \
                          the queue.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "slot": slot_schema("lane with a playlist"),
                    "index": { "type": "integer", "minimum": 0, "description": "entry number, as list_tracks reports it" }
                },
                "required": ["slot", "index"]
            }),
        },
        ToolDefinition {
            name: "next_clip",
            description: "Move a lane on to the next entry of its playlist, the same step it takes \
                          on its own when a clip ends.",
            input_schema: json!({
                "type": "object",
                "properties": { "slot": slot_schema("lane with a playlist") },
                "required": ["slot"]
            }),
        },
        ToolDefinition {
            name: "list_outputs",
            description: "Output devices the mix can play on (each with the id to select it), which \
                          one the system default points to, the device the user chose if any, and \
                          where the mix is playing right now.",
            input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        },
        ToolDefinition {
            name: "set_output",
            description: "Move the mix to another output device. `device` is an id (or label) from \
                          list_outputs; null or \"default\" follows the system default and forgets \
                          the saved choice. The choice is remembered across restarts, so only change \
                          it when the user asks. The mix keeps playing from where it was.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "device": {
                        "type": ["string", "null"],
                        "description": "device id or label, or null / \"default\" for the system default"
                    }
                },
                "required": ["device"]
            }),
        },
        ToolDefinition {
            name: "restart_track",
            description: "Move a lane's playhead back to the start (it fades back in from silence).",
            input_schema: json!({
                "type": "object",
                "properties": { "slot": slot_schema("lane index") },
                "required": ["slot"]
            }),
        },
    ]
}

#[derive(Deserialize)]
struct SlotArgs {
    slot: usize,
}

/// Two lanes: the source and the one it trades places with.
#[derive(Deserialize)]
struct PlaylistArgs {
    slot: usize,
    #[serde(default)]
    folder: Option<String>,
}

#[derive(Deserialize)]
struct EntryArgs {
    slot: usize,
    index: usize,
}

#[derive(Deserialize)]
struct SlotOnlyArgs {
    slot: usize,
}

#[derive(Deserialize)]
struct SwapArgs {
    from: usize,
    to: usize,
}

#[derive(Deserialize)]
struct GainArgs {
    slot: usize,
    gain_db: f64,
}

#[derive(Deserialize)]
struct LoopArgs {
    slot: usize,
    enabled: bool,
}

#[derive(Deserialize)]
struct FadeArgs {
    slot: usize,
    direction: String,
    #[serde(default)]
    duration_ms: Option<f64>,
}

#[derive(Deserialize)]
struct CrossfadeArgs {
    from: usize,
    to: usize,
    #[serde(default)]
    duration_ms: Option<f64>,
}

#[derive(Deserialize)]
struct SilenceArgs {
    slot: usize,
    #[serde(default)]
    silenced: Option<bool>,
    #[serde(default)]
    duration_ms: Option<f64>,
}

#[derive(Deserialize)]
struct CurveArgs {
    slot: usize,
    curve: String,
}

#[derive(Deserialize)]
struct LoadArgs {
    slot: usize,
    path: String,
}

#[derive(Deserialize)]
struct PlayingArgs {
    playing: bool,
}

#[derive(Deserialize)]
struct OutputArgs {
    device: Option<String>,
}

#[derive(Deserialize)]
struct GainOnlyArgs {
    gain_db: f64,
}

fn parse<T: serde::de::DeserializeOwned>(arguments: &Value) -> Result<T, ToolResult> {
    serde_json::from_value(arguments.clone())
        .map_err(|err| ToolResult::error(format!("invalid arguments: {err}")))
}

/// Durations come from an agent, so reject NaN/infinity before anything reaches the engine.
fn duration(value: Option<f64>, default_ms: f32) -> Result<f32, ToolResult> {
    match value {
        None => Ok(default_ms),
        Some(ms) if ms.is_finite() && ms >= 0.0 => {
            Ok((ms as f32).min(ambientweaver_audio::MAX_TRANSITION_MS))
        }
        Some(_) => Err(ToolResult::error(
            "duration_ms must be a finite, non-negative number",
        )),
    }
}

fn finite(value: f64, name: &str) -> Result<f32, ToolResult> {
    if value.is_finite() {
        Ok(value as f32)
    } else {
        Err(ToolResult::error(format!("{name} must be a finite number")))
    }
}

fn curve_from(name: &str) -> Result<FadeCurve, ToolResult> {
    match name.to_ascii_lowercase().as_str() {
        "linear" => Ok(FadeCurve::Linear),
        "exponential" => Ok(FadeCurve::Exponential),
        "equal-power" | "equal_power" | "equalpower" => Ok(FadeCurve::EqualPower),
        "decibel" | "db" => Ok(FadeCurve::Decibel),
        "custom" => Ok(FadeCurve::Custom),
        other => Err(ToolResult::error(format!(
            "unknown curve {other:?}; expected decibel, exponential, equal-power, linear or custom"
        ))),
    }
}

/// The state a caller sees after a successful mutation: just that lane, not the whole mixer.
fn lane_state(api: &mut dyn MixerApi, slot: usize) -> Value {
    let view = api.view();
    match view.tracks.into_iter().find(|track| track.slot == slot) {
        Some(track) => json!({
            "slot": track.slot,
            "label": track.label,
            "file": track.file,
            "gain_db": track.gain_db,
            "curve": track.curve,
            "loop_enabled": track.loop_enabled,
            "silenced": track.silenced,
            "position_s": track.position_s,
            "duration_s": track.duration_s,
            "level_db": level_db(track.meter),
        }),
        None => json!({ "slot": slot }),
    }
}

pub(crate) fn level_db(rms: f32) -> f32 {
    ambientweaver_audio::rms_to_db(rms)
}

/// Human/agent readable snapshot of the whole mixer.
pub(crate) fn mixer_state(api: &mut dyn MixerApi) -> Value {
    let view = api.view();
    summarize(&view)
}

fn summarize(view: &MixerView) -> Value {
    json!({
        "playing": view.playing,
        // Non-zero means the output device is in trouble; the agent should stop trusting meters.
        "stream_errors": view.stream_errors,
        "master_gain_db": view.master_gain_db,
        "master_level_db": level_db(view.master_meter),
        "tracks": view
            .tracks
            .iter()
            .filter(|track| track.loaded)
            .map(|track| json!({
                "slot": track.slot,
                "label": track.label,
                "file": track.file,
                "gain_db": track.gain_db,
                "curve": track.curve,
                "loop_enabled": track.loop_enabled,
                "silenced": track.silenced,
                "position_s": track.position_s,
                "duration_s": track.duration_s,
                // A lane pointed at a folder says where in it the lane is; the names are not in
                // the snapshot (a folder can hold hundreds), the index is what the tools take.
                "playlist": if track.playlist_len > 0 {
                    json!({
                        "folder": track.playlist_folder,
                        "index": track.playlist_index,
                        "len": track.playlist_len,
                        "autoplay": track.autoplay,
                    })
                } else {
                    Value::Null
                },
                "level_db": level_db(track.meter),
            }))
            .collect::<Vec<_>>(),
    })
}

/// What an agent needs to know about outputs, with ids next to the labels it would say aloud.
fn outputs_summary(status: &OutputStatus) -> Value {
    let label_of = |id: &str| {
        status
            .devices
            .iter()
            .find(|device| device.id == id)
            .map(|device| device.label.clone())
    };
    let playing_on = if !status.streaming {
        Value::Null
    } else {
        match &status.active {
            Some(id) => json!(label_of(id).unwrap_or_else(|| id.clone())),
            None => json!("system default"),
        }
    };
    json!({
        "playing_on": playing_on,
        "following_default": status.pinned.is_none(),
        "default_device": status.default_id.as_deref().and_then(label_of),
        "chosen": status.pinned.as_ref().map(|pinned| json!({
            "id": pinned.id,
            "name": pinned.name,
            "connected": status.pinned_connected,
        })),
        "devices": status.devices.iter().map(|device| json!({
            "id": device.id,
            "label": device.label,
            "default": status.default_id.as_deref() == Some(device.id.as_str()),
        })).collect::<Vec<_>>(),
    })
}

/// Dispatch one tool call. Unknown tools and bad arguments come back as tool errors, which is
/// what MCP clients display to the model, rather than as protocol failures.
pub fn call(
    api: &mut dyn MixerApi,
    paths: &PathPolicy,
    name: &str,
    arguments: Value,
) -> ToolResult {
    let arguments = if arguments.is_null() {
        json!({})
    } else {
        arguments
    };

    match name {
        "list_tracks" => ToolResult::ok(mixer_state(api)),

        "set_master_gain" => match parse::<GainOnlyArgs>(&arguments)
            .and_then(|args| finite(args.gain_db, "gain_db"))
            .and_then(|db| api.set_master_gain(db).map_err(ToolResult::error))
        {
            Ok(()) => ToolResult::message(format!(
                "master gain now {:.1} dB",
                api.view().master_gain_db
            )),
            Err(result) => result,
        },

        "set_playing" => {
            match parse::<PlayingArgs>(&arguments)
                .and_then(|args| api.set_playing(args.playing).map_err(ToolResult::error))
            {
                Ok(()) => ToolResult::message(if api.view().playing {
                    "mixer playing"
                } else {
                    "mixer paused"
                }),
                Err(result) => result,
            }
        }

        "set_track_gain" => match parse::<GainArgs>(&arguments)
            .and_then(|args| finite(args.gain_db, "gain_db").map(|db| (args.slot, db)))
            .and_then(|(slot, db)| {
                api.set_track_gain(slot, db).map_err(ToolResult::error)?;
                Ok(slot)
            }) {
            Ok(slot) => ToolResult::ok(lane_state(api, slot)),
            Err(result) => result,
        },

        "set_track_loop" => match parse::<LoopArgs>(&arguments).and_then(|args| {
            api.set_track_loop(args.slot, args.enabled)
                .map_err(ToolResult::error)?;
            Ok(args.slot)
        }) {
            Ok(slot) => ToolResult::ok(lane_state(api, slot)),
            Err(result) => result,
        },

        "toggle_loop" => match parse::<SlotArgs>(&arguments) {
            Ok(args) => {
                let current = api
                    .view()
                    .tracks
                    .into_iter()
                    .find(|track| track.slot == args.slot)
                    .map(|track| track.loop_enabled)
                    .unwrap_or(false);
                match api.set_track_loop(args.slot, !current) {
                    Ok(()) => ToolResult::ok(lane_state(api, args.slot)),
                    Err(err) => ToolResult::error(err),
                }
            }
            Err(result) => result,
        },

        "trigger_fade" => match parse::<FadeArgs>(&arguments) {
            Ok(args) => {
                let direction = args.direction.to_ascii_lowercase();
                let default_ms = match direction.as_str() {
                    "in" => ambientweaver_audio::DEFAULT_FADE_IN_MS,
                    "out" => ambientweaver_audio::DEFAULT_FADE_OUT_MS,
                    other => {
                        return ToolResult::error(format!(
                            "unknown direction {other:?}; expected \"in\" or \"out\""
                        ));
                    }
                };
                let duration = match duration(args.duration_ms, default_ms) {
                    Ok(value) => value,
                    Err(result) => return result,
                };
                // The duration belongs to this action; the lane's saved fade time stays untouched.
                let outcome = match (direction.as_str(), args.duration_ms) {
                    ("in", Some(_)) => api.fade_in_over(args.slot, duration),
                    ("in", None) => api.fade_in(args.slot),
                    (_, Some(_)) => api.fade_out_over(args.slot, duration),
                    (_, None) => api.fade_out(args.slot),
                };
                match outcome {
                    Ok(()) => ToolResult::ok(lane_state(api, args.slot)),
                    Err(err) => ToolResult::error(err),
                }
            }
            Err(result) => result,
        },

        "crossfade" => match parse::<CrossfadeArgs>(&arguments) {
            Ok(args) => {
                let duration = match duration(args.duration_ms, 5_000.0) {
                    // The engine lifts a zero-length crossfade to its floor; report that number.
                    Ok(value) => value.max(ambientweaver_audio::MIN_CROSSFADE_MS),
                    Err(result) => return result,
                };
                match api.crossfade(args.from, args.to, duration) {
                    Ok(()) => ToolResult::ok(json!({
                        "from": args.from,
                        "to": args.to,
                        "duration_ms": duration,
                        "state": mixer_state(api),
                    })),
                    Err(err) => ToolResult::error(err),
                }
            }
            Err(result) => result,
        },

        "silence_track" => match parse::<SilenceArgs>(&arguments) {
            Ok(args) => {
                let silenced = args.silenced.unwrap_or(true);
                let outcome = if silenced {
                    match args.duration_ms {
                        Some(ms) => match duration(Some(ms), 0.0) {
                            Ok(value) => api.fade_out_over(args.slot, value),
                            Err(result) => return result,
                        },
                        None => api.fade_out(args.slot),
                    }
                } else {
                    // Unsilence must not restart the clip: the plan's silence semantics keep the
                    // playhead running, and the UI's toggle behaves the same way. The ramp is the
                    // caller's duration when given, otherwise whatever the lane already carries.
                    let ramped = match args.duration_ms {
                        Some(ms) => match duration(Some(ms), 0.0) {
                            Ok(value) => api.set_track_ramp_ms(args.slot, value),
                            Err(result) => return result,
                        },
                        None => Ok(()),
                    };
                    ramped.and_then(|()| api.set_track_silenced(args.slot, false))
                };
                match outcome {
                    Ok(()) => ToolResult::ok(lane_state(api, args.slot)),
                    Err(err) => ToolResult::error(err),
                }
            }
            Err(result) => result,
        },

        "set_track_curve" => match parse::<CurveArgs>(&arguments) {
            Ok(args) => match curve_from(&args.curve) {
                Ok(curve) => match api.set_track_curve(args.slot, curve) {
                    Ok(()) => ToolResult::ok(lane_state(api, args.slot)),
                    Err(err) => ToolResult::error(err),
                },
                Err(result) => result,
            },
            Err(result) => result,
        },

        "load_file" => match parse::<LoadArgs>(&arguments) {
            Ok(args) => {
                let path: PathBuf = match paths.check(std::path::Path::new(&args.path)) {
                    Ok(path) => path,
                    Err(err) => return ToolResult::error(err),
                };
                match api.load_file(args.slot, &path) {
                    Ok(()) => ToolResult::ok(lane_state(api, args.slot)),
                    Err(err) => ToolResult::error(err),
                }
            }
            Err(result) => result,
        },

        "clear_track" => match parse::<SlotArgs>(&arguments) {
            Ok(args) => match api.clear_track(args.slot) {
                Ok(()) => ToolResult::message(format!("track {} cleared", args.slot)),
                Err(err) => ToolResult::error(err),
            },
            Err(result) => result,
        },

        "set_playlist" => match parse::<PlaylistArgs>(&arguments) {
            Ok(args) => {
                let folder = match &args.folder {
                    Some(folder) => match paths.check_folder(std::path::Path::new(folder)) {
                        Ok(path) => Some(path.to_string_lossy().into_owned()),
                        Err(err) => return ToolResult::error(err),
                    },
                    None => None,
                };
                match api.set_playlist(args.slot, folder) {
                    Ok(summary) => ToolResult::message(summary),
                    Err(err) => ToolResult::error(err),
                }
            }
            Err(result) => result,
        },

        "play_playlist_entry" => match parse::<EntryArgs>(&arguments) {
            Ok(args) => match api.play_playlist_entry(args.slot, args.index) {
                Ok(summary) => ToolResult::message(summary),
                Err(err) => ToolResult::error(err),
            },
            Err(result) => result,
        },

        "next_clip" => match parse::<SlotOnlyArgs>(&arguments) {
            Ok(args) => match api.next_clip(args.slot) {
                Ok(summary) => ToolResult::message(summary),
                Err(err) => ToolResult::error(err),
            },
            Err(result) => result,
        },

        "swap_tracks" => match parse::<SwapArgs>(&arguments) {
            Ok(args) => match api.swap_tracks(args.from, args.to) {
                Ok(()) => ToolResult::message(format!(
                    "lanes {} and {} traded places",
                    args.from, args.to
                )),
                Err(err) => ToolResult::error(err),
            },
            Err(result) => result,
        },

        "list_outputs" => match api.outputs() {
            Ok(status) => ToolResult::ok(outputs_summary(&status)),
            Err(err) => ToolResult::error(err),
        },

        "set_output" => match parse::<OutputArgs>(&arguments) {
            Ok(args) => {
                // "default" and "system default" (what list_outputs itself says) mean the same as null.
                let device = args.device.filter(|device| {
                    let device = device.trim();
                    !device.is_empty()
                        && !device.eq_ignore_ascii_case("default")
                        && !device.eq_ignore_ascii_case("system default")
                });
                match api.select_output(device) {
                    Ok((status, warnings)) => {
                        let mut summary = outputs_summary(&status);
                        if !warnings.is_empty() {
                            summary["warnings"] = json!(warnings);
                        }
                        ToolResult::ok(summary)
                    }
                    Err(err) => ToolResult::error(err),
                }
            }
            Err(result) => result,
        },

        "restart_track" => match parse::<SlotArgs>(&arguments) {
            Ok(args) => match api.restart(args.slot) {
                Ok(()) => ToolResult::ok(lane_state(api, args.slot)),
                Err(err) => ToolResult::error(err),
            },
            Err(result) => result,
        },

        other => ToolResult::error(format!("unknown tool {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testing::FakeMixer;

    fn call_tool(mixer: &mut FakeMixer, name: &str, arguments: Value) -> ToolResult {
        call(mixer, &PathPolicy::deny_all(), name, arguments)
    }

    /// The same, with a policy that allows something (playlists are checked like files are).
    fn call_with(
        mixer: &mut FakeMixer,
        paths: &PathPolicy,
        name: &str,
        arguments: Value,
    ) -> ToolResult {
        call(mixer, paths, name, arguments)
    }

    #[test]
    fn list_tracks_summarises_loaded_lanes() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(&mut mixer, "list_tracks", json!({}));
        assert!(!result.is_error);
        assert!(
            result.text.contains("\"label\": \"forest\""),
            "{}",
            result.text
        );
        assert!(result.text.contains("\"level_db\""), "{}", result.text);
    }

    #[test]
    fn swap_tracks_trades_two_lanes() {
        let mut mixer = FakeMixer::with_track(0);
        mixer
            .tracks
            .push(crate::testing::FakeMixer::with_track(1).tracks[0].clone());

        let result = call_tool(&mut mixer, "swap_tracks", json!({ "from": 0, "to": 1 }));
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["swap 0 1"]);
        assert!(result.text.contains("traded places"), "{}", result.text);
    }

    #[test]
    fn set_track_gain_forwards_and_returns_the_lane() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(
            &mut mixer,
            "set_track_gain",
            json!({ "slot": 0, "gain_db": -6.0 }),
        );
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["gain 0 -6"]);
        assert!(result.text.contains("\"slot\": 0"));
    }

    #[test]
    fn non_finite_gains_are_rejected() {
        // JSON cannot carry NaN/infinity (serde_json refuses the literal), so this guard matters
        // for any future transport that hands over a float directly.
        assert!(serde_json::from_str::<Value>("{\"gain_db\": 1e999}").is_err());
        assert!(finite(f64::INFINITY, "gain_db").is_err());
        assert!(finite(f64::NAN, "gain_db").is_err());
        assert!(finite(-6.0, "gain_db").is_ok());

        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(
            &mut mixer,
            "set_track_gain",
            json!({ "slot": 0, "gain_db": -6.0 }),
        );
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["gain 0 -6"]);
    }

    #[test]
    fn trigger_fade_carries_its_duration_without_rewriting_the_lane() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(
            &mut mixer,
            "trigger_fade",
            json!({ "slot": 0, "direction": "in", "duration_ms": 1500 }),
        );
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["fade in over 0 1500"]);

        mixer.calls.clear();
        let result = call_tool(
            &mut mixer,
            "trigger_fade",
            json!({ "slot": 0, "direction": "out" }),
        );
        assert!(!result.is_error, "{}", result.text);
        // No explicit duration: the lane's own configured fade-out decides.
        assert_eq!(mixer.calls, vec!["fade out 0"]);
    }

    #[test]
    fn unsilencing_keeps_the_playhead_instead_of_restarting() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(
            &mut mixer,
            "silence_track",
            json!({ "slot": 0, "silenced": false }),
        );
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(
            mixer.calls,
            vec!["silence 0 false"],
            "unsilence must not use fade_in, which restarts the clip"
        );

        mixer.calls.clear();
        let result = call_tool(
            &mut mixer,
            "silence_track",
            json!({ "slot": 0, "silenced": true, "duration_ms": 800 }),
        );
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["fade out over 0 800"]);

        // A duration on the way back in must be honoured, not dropped.
        mixer.calls.clear();
        let result = call_tool(
            &mut mixer,
            "silence_track",
            json!({ "slot": 0, "silenced": false, "duration_ms": 5000 }),
        );
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["ramp 0 5000", "silence 0 false"]);
    }

    #[test]
    fn the_state_snapshot_reports_device_trouble() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(&mut mixer, "list_tracks", json!({}));
        assert!(!result.is_error, "{}", result.text);
        assert!(
            result.text.contains("stream_errors"),
            "an agent must be able to see a dead device: {}",
            result.text
        );
    }

    #[test]
    fn trigger_fade_rejects_unknown_directions() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(
            &mut mixer,
            "trigger_fade",
            json!({ "slot": 0, "direction": "sideways" }),
        );
        assert!(result.is_error);
        assert!(result.text.contains("unknown direction"), "{}", result.text);
        assert!(mixer.calls.is_empty());
    }

    #[test]
    fn crossfade_defaults_to_five_seconds() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(&mut mixer, "crossfade", json!({ "from": 0, "to": 1 }));
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["crossfade 0 1 5000"]);
    }

    #[test]
    fn a_zero_length_crossfade_request_is_lifted_and_reported_honestly() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(
            &mut mixer,
            "crossfade",
            json!({ "from": 0, "to": 1, "duration_ms": 0 }),
        );
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(
            mixer.calls,
            vec![format!(
                "crossfade 0 1 {}",
                ambientweaver_audio::MIN_CROSSFADE_MS
            )],
            "the engine floors a zero-length crossfade, so the tool must say so"
        );
        assert!(
            result
                .text
                .contains(&format!("{}", ambientweaver_audio::MIN_CROSSFADE_MS)),
            "the reply must not echo the 0 ms that was refused: {}",
            result.text
        );
    }

    #[test]
    fn toggle_loop_reads_then_flips() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(&mut mixer, "toggle_loop", json!({ "slot": 0 }));
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["loop 0 true"]);
        assert!(
            result.text.contains("\"loop_enabled\": true"),
            "{}",
            result.text
        );
    }

    #[test]
    fn silence_track_defaults_to_silencing() {
        let mut mixer = FakeMixer::with_track(0);
        let result = call_tool(&mut mixer, "silence_track", json!({ "slot": 0 }));
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(mixer.calls, vec!["fade out 0"]);
    }

    #[test]
    fn curve_names_are_validated() {
        let mut mixer = FakeMixer::with_track(0);
        let ok = call_tool(
            &mut mixer,
            "set_track_curve",
            json!({ "slot": 0, "curve": "equal-power" }),
        );
        assert!(!ok.is_error, "{}", ok.text);
        assert_eq!(mixer.calls, vec!["curve 0 equal-power"]);

        let bad = call_tool(
            &mut mixer,
            "set_track_curve",
            json!({ "slot": 0, "curve": "wobbly" }),
        );
        assert!(bad.is_error);
        assert!(bad.text.contains("unknown curve"), "{}", bad.text);
    }

    #[test]
    fn set_playlist_is_confined_to_the_allowed_roots() {
        let mut mixer = FakeMixer::with_track(0);
        let outside = std::env::temp_dir();
        let policy = crate::paths::PathPolicy::deny_all();
        let call = |mixer: &mut FakeMixer, folder: &str| {
            call_with(
                mixer,
                &policy,
                "set_playlist",
                json!({ "slot": 0, "folder": folder }),
            )
        };
        let outside = outside.to_string_lossy().into_owned();
        let refused = call(&mut mixer, &outside);
        assert!(refused.is_error, "a folder outside the roots is refused");
    }

    #[test]
    fn the_playlist_tools_move_a_lane_through_its_folder() {
        let dir =
            std::env::temp_dir().join(format!("ambientweaver-mcp-list-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut mixer = FakeMixer::with_track(0);
        let policy = crate::paths::PathPolicy::from_roots([dir.clone()]);
        let folder = dir.to_string_lossy().into_owned();

        let set = call_with(
            &mut mixer,
            &policy,
            "set_playlist",
            json!({ "slot": 0, "folder": folder }),
        );
        assert!(!set.is_error, "{}", set.text);
        assert!(set.text.contains("3 files"), "{}", set.text);

        let next = call_with(&mut mixer, &policy, "next_clip", json!({ "slot": 0 }));
        assert!(!next.is_error, "{}", next.text);
        assert!(next.text.contains("entry 1"), "{}", next.text);

        // At the last entry there is nowhere to go, and the tool says so.
        let _ = call_with(&mut mixer, &policy, "next_clip", json!({ "slot": 0 }));
        let past = call_with(&mut mixer, &policy, "next_clip", json!({ "slot": 0 }));
        assert!(past.is_error, "{}", past.text);
        assert!(past.text.contains("last entry"), "{}", past.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_file_is_refused_outside_the_allowed_roots() {
        let mut mixer = FakeMixer::with_track(0);
        let file = std::env::temp_dir().join("ambientweaver-tool-load.wav");
        std::fs::write(&file, b"x").expect("write test file");
        let result = call_tool(
            &mut mixer,
            "load_file",
            json!({ "slot": 0, "path": file.display().to_string() }),
        );
        assert!(result.is_error);
        assert!(
            result.text.contains("outside the allowed roots"),
            "{}",
            result.text
        );
        assert!(
            mixer.calls.is_empty(),
            "a refused path must not reach the engine"
        );
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn engine_errors_become_tool_errors() {
        let mut mixer = with_failing_engine();
        let result = call_tool(&mut mixer, "restart_track", json!({ "slot": 0 }));
        assert!(result.is_error);
        assert!(result.text.contains("lane is locked"), "{}", result.text);
    }

    fn with_failing_engine() -> FakeMixer {
        let mut mixer = FakeMixer::with_track(0);
        mixer.fail_with = Some("lane is locked".to_owned());
        mixer
    }

    #[test]
    fn unknown_tools_are_reported_as_tool_errors() {
        let mut mixer = FakeMixer::default();
        let result = call_tool(&mut mixer, "drop_the_bass", json!({}));
        assert!(result.is_error);
        assert!(result.text.contains("unknown tool"), "{}", result.text);
    }

    #[test]
    fn every_declared_tool_is_dispatchable() {
        // Cheap guard against a tool being advertised without a dispatch arm.
        let mut mixer = FakeMixer::with_track(0);
        for definition in tool_definitions() {
            let result = call(
                &mut mixer,
                &PathPolicy::deny_all(),
                definition.name,
                json!({}),
            );
            assert!(
                !result.text.contains("unknown tool"),
                "{} is advertised but not dispatched",
                definition.name
            );
        }
    }

    fn two_outputs() -> FakeMixer {
        let mut mixer = FakeMixer::with_track(0);
        mixer.outputs = OutputStatus {
            devices: vec![
                ambientweaver_audio::OutputDevice {
                    id: "pipewire:easyeffects_sink".to_owned(),
                    name: "Easy Effects Sink".to_owned(),
                    label: "Easy Effects Sink".to_owned(),
                },
                ambientweaver_audio::OutputDevice {
                    id: "pipewire:alsa_output.usb-Sharkoon".to_owned(),
                    name: "Sharkoon Gaming DAC".to_owned(),
                    label: "Sharkoon Gaming DAC".to_owned(),
                },
            ],
            default_id: Some("pipewire:easyeffects_sink".to_owned()),
            streaming: true,
            ..OutputStatus::default()
        };
        mixer
    }

    #[test]
    fn list_outputs_names_the_default_and_where_the_mix_plays() {
        let mut mixer = two_outputs();
        let result = call_tool(&mut mixer, "list_outputs", json!({}));
        assert!(!result.is_error, "{}", result.text);
        let value: Value = serde_json::from_str(&result.text).unwrap();
        assert_eq!(value["playing_on"], "system default");
        assert_eq!(value["following_default"], true);
        assert_eq!(value["default_device"], "Easy Effects Sink");
        assert_eq!(
            value["devices"][1]["id"],
            "pipewire:alsa_output.usb-Sharkoon"
        );
        assert_eq!(value["devices"][0]["default"], true);
    }

    #[test]
    fn set_output_pins_by_id_or_label_and_default_unpins() {
        let mut mixer = two_outputs();
        let result = call_tool(
            &mut mixer,
            "set_output",
            json!({ "device": "Sharkoon Gaming DAC" }),
        );
        assert!(!result.is_error, "{}", result.text);
        let value: Value = serde_json::from_str(&result.text).unwrap();
        assert_eq!(value["playing_on"], "Sharkoon Gaming DAC");
        assert_eq!(value["chosen"]["id"], "pipewire:alsa_output.usb-Sharkoon");

        for reset in [
            json!({ "device": null }),
            json!({ "device": "default" }),
            json!({ "device": "System default" }),
        ] {
            let result = call_tool(&mut mixer, "set_output", reset);
            let value: Value = serde_json::from_str(&result.text).unwrap();
            assert_eq!(value["following_default"], true);
            assert_eq!(value["chosen"], Value::Null);
        }
        // "default" reaches the mixer as no device at all, the same as null.
        assert_eq!(
            mixer.calls,
            [
                "output Sharkoon Gaming DAC",
                "output default",
                "output default",
                "output default"
            ]
        );
    }

    #[test]
    fn set_output_reports_an_unknown_device() {
        let mut mixer = two_outputs();
        let result = call_tool(&mut mixer, "set_output", json!({ "device": "HDMI" }));
        assert!(result.is_error);
        assert!(result.text.contains("HDMI"), "{}", result.text);
    }
}
