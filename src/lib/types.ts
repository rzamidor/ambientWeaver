// Wire types. Field names mirror the Rust structs, so keep them snake_case:
// a rename here is a rename in `crates/ambientweaver-audio/src/state.rs`.

export type FadeCurve = "Linear" | "Exponential" | "EqualPower" | "Decibel" | "Custom";

/**
 * One node on a lane's timeline. A lane holds at most one duck, one handover and one muffle;
 * "Wait" is a gap and may repeat.
 */
export type MarkerKind =
  | "Duck"
  | "Handover"
  | "Muffle"
  | "Thin"
  | "Volume"
  | "Wait"
  | "Pause"
  | "Start"
  | "SwitchTo";

/**
 * How a node is placed relative to the one above it. "Wait" is what 0.4.0 presets used before the
 * wait *node* existed; the engine rewrites it on load, so the menu no longer offers it.
 */
export type MarkerRelation = "At" | "And" | "Then" | "Wait";

export type MarkerSpec = {
  kind: MarkerKind;
  relation: MarkerRelation;
  /** Where it starts, when `relation` is "At". */
  at_ms: number;
  /** The gap after the previous effect, when `relation` is "Wait". */
  wait_ms: number;
  /** Duck: how long the lane stays down (0 = to the end). Muffle: the section. Handover: crossfade. */
  len_ms: number;
  /** Duck: the ramp down and back up. */
  ramp_ms: number;
  /** Muffle intensity, 0…1. */
  amount: number;
  /** How long a section takes to arrive and to leave (muffle, thin); 0 = the built-in edge. */
  fade_in_ms: number;
  fade_out_ms: number;
  /** Handover target lane (null = the next loaded lane). */
  target: number | null;
  /** Switch to: the playlist entry to jump to (null = the first one). */
  entry: number | null;
  /** Volume node: the level it lands on, in dB. */
  db: number;
};

export const FADE_CURVES: FadeCurve[] = [
  "Decibel",
  "Exponential",
  "EqualPower",
  "Linear",
  "Custom",
];

export type DeviceInfo = {
  name: string;
  sample_rate: number;
  channels: number;
  sample_format: string;
  buffer_frames: number | null;
};

/** One device a mix can be sent to. Mirrors `ambientweaver_audio::OutputDevice`. */
export type OutputDevice = {
  /** Stable id, `"<host>:<device>"`, e.g. `pipewire:alsa_output.usb-…`. What gets saved. */
  id: string;
  name: string;
  /** `name`, numbered when several devices share it. */
  label: string;
};

/** Mirrors `ambientweaver_audio::PinnedOutput`. */
export type PinnedOutput = {
  id: string;
  name: string;
};

/** Mirrors `ambientweaver_audio::OutputStatus`. */
export type OutputStatus = {
  devices: OutputDevice[];
  /** The device the system default points to, when the backend can say. */
  default_id: string | null;
  /** The chosen device, or null to follow the system default. */
  pinned: PinnedOutput | null;
  pinned_connected: boolean;
  /** Where the stream is open: a device id, or null for the system default. */
  active: string | null;
  streaming: boolean;
};

/**
 * The two switches that publish the mix on the system mixer. Mirrors
 * `src-tauri/src/expose.rs::ExposeStatus`.
 */
export type ExposeStatus = {
  /** False where the platform cannot do this (Windows, macOS) or no sound server answers. */
  available: boolean;
  /** One sentence for a disabled switch: why not, and what to do instead. */
  reason: string | null;
  /** The mix is playing into the virtual device rather than the speakers. */
  output: boolean;
  /** The virtual microphone exists and carries what plays in that device. */
  microphone: boolean;
  /** The name to pick in another program, e.g. "ambientWeaver-microphone". */
  source: string | null;
  /** Every real microphone, so the window can offer them. Empty while the switch is off. */
  microphones: Microphone[];
  /** The microphone played into the virtual device (its node name), or null for the mix alone. */
  mixed: string | null;
};

/** One capture device to mix in. Mirrors `expose::Microphone`. */
export type Microphone = {
  /** The sound server's node name — what the app sends back when one is picked. */
  name: string;
  /** What a person reads, e.g. "Ryzen HD Audio Controller Digital Microphone". */
  label: string;
  /** The sound server's default input, which is where the picker starts. */
  default: boolean;
};

/** The bug-report snapshot. Mirrors `src-tauri/src/diagnostics.rs::Diagnostics`. */
export type Diagnostics = {
  version: string;
  os: string;
  arch: string;
  glibc: string | null;
  device: string | null;
  sample_rate: number | null;
  channels: number | null;
  buffer_frames: string | null;
  stream_errors: number;
  mcp: string;
  env: { name: string; value: string }[];
  paths: { name: string; value: string }[];
  /** The same facts as text, assembled in Rust — what the panel shows and the copy button copies. */
  text: string;
};

/** A newer release than this build. Mirrors `src-tauri/src/update.rs::UpdateInfo`. */
export type UpdateInfo = {
  /** The release's version without the `v`, e.g. `0.9.2`. */
  version: string;
  /** Its release page, for the link the badge opens. */
  url: string;
};

export type AudioStatus = {
  /** The build, straight from the Rust crate version, so a bug report names one version. */
  version: string;
  running: boolean;
  error: string | null;
  device: DeviceInfo | null;
  /** One sentence about the MCP listener: where it listens, or why it does not. */
  mcp: string;
  expose: ExposeStatus;
  /** A newer release, or null — which covers "still checking", "up to date" and "check failed". */
  update: UpdateInfo | null;
};

export type TrackView = {
  slot: number;
  /** That lane's own transport: loading a file leaves it paused. */
  playing: boolean;
  /** Handover marker: where the lane hands over, over what length, to which lane (null = next). */
  handover_at_ms: number;
  handover_len_ms: number;
  handover_slot: number | null;
  /** Duck markers: down at the first, back up at the second, both over `duck_len_ms`. */
  duck_out_ms: number;
  duck_in_ms: number;
  duck_len_ms: number;
  /** Muffle section: a low-pass from `muffle_at_ms` for `muffle_len_ms`, closed by `muffle_amount`. */
  muffle_at_ms: number;
  muffle_len_ms: number;
  muffle_amount: number;
  /** How long each edge takes; 0 means the built-in edge (what older presets carry). */
  muffle_fade_in_ms: number;
  muffle_fade_out_ms: number;
  /** Scheduled transport: freeze the lane here, resume it there (0 = no node). Session clock. */
  pause_at_ms: number;
  start_at_ms: number;
  pause_fade_ms: number;
  start_fade_ms: number;
  /** How long the lane waits before it takes over from a handover. */
  entry_wait_ms: number;
  /** Thin section: a high-pass from `thin_at_ms` for `thin_len_ms`, as thin as `thin_amount`. */
  thin_at_ms: number;
  thin_len_ms: number;
  thin_amount: number;
  thin_fade_in_ms: number;
  thin_fade_out_ms: number;
  /** Volume node: the gain moves to `volume_db` at `volume_at_ms`, over `volume_fade_ms`. */
  volume_at_ms: number;
  volume_fade_ms: number;
  volume_db: number;
  /** Each wait node's span in the clip, so the track can draw the gaps it makes. */
  wait_spans: [number, number][];
  /** Where the lane's switch-to node lands in the clip (0 = none). A moment, not a section. */
  switch_at_ms: number;
  /** The folder this lane plays through, when it has one. The names come from `track_playlist`. */
  playlist_folder: string | null;
  playlist_len: number;
  playlist_index: number;
  /** Whether an advance starts the clip it loads. The first clip always waits for ▶. */
  autoplay: boolean;
  /** The marker chain, in the order the lane lists it; the fields above are its resolved times. */
  markers: MarkerSpec[];
  /** Bumped on every load, so a re-dropped file refetches its waveform. */
  load_id: number;
  label: string | null;
  file: string | null;
  gain_db: number;
  ramp_ms: number;
  curve: FadeCurve;
  /** Shape knob for the custom curve (0 = quick, 0.5 = linear, 1 = slow). */
  curve_amount: number;
  fade_in_ms: number;
  fade_out_ms: number;
  loop_enabled: boolean;
  silenced: boolean;
  loaded: boolean;
  duration_s: number;
  position_s: number;
  meter: number;
};

export type MixerView = {
  /** Lane slots the engine has; the window shows up to this many. */
  max_tracks: number;
  playing: boolean;
  /** Backend stream errors since start; non-zero means the device is in trouble. */
  stream_errors: number;
  master_gain_db: number;
  master_meter: number;
  tracks: TrackView[];
};

/**
 * Longest transition the engine accepts, in seconds: matches `MAX_TRANSITION_MS` in
 * `crates/ambientweaver-audio/src/state.rs`, which clamps anything longer without saying so.
 */
export const MAX_TRANSITION_SECONDS = 60;

/** Audio file extensions offered by the native file dialog and accepted on drop. */
/**
 * Extensions the file picker offers.
 *
 * Mirrors `DECODABLE_EXTENSIONS` in `crates/ambientweaver-audio/src/decode.rs` exactly: a dialog
 * hides every file its filter does not name, so a format missing here is a file the user cannot
 * pick from a lane — while a playlist happily plays it from the same folder.
 */
export const AUDIO_EXTENSIONS = ["wav", "flac", "ogg", "oga", "mp3", "m4a", "mp4", "aac"];

/** One entry of a lane's playlist, as the panel lists it. */
export type PlaylistEntry = {
  index: number;
  name: string;
};

/** The folder a lane plays through: what the panel draws. */
export type PlaylistView = {
  folder: string | null;
  entries: PlaylistEntry[];
  index: number;
  autoplay: boolean;
};
