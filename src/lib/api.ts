// Single place where the frontend talks to the Rust engine. Every call is a command; the
// engine remains the only authority on mixer state, and the UI re-reads `mixerView` after each
// change rather than keeping its own copy.

import { invoke } from "@tauri-apps/api/core";
import type {
  AudioStatus,
  Diagnostics,
  ExposeStatus,
  FadeCurve,
  MarkerSpec,
  MixerView,
  OutputStatus,
  PlaylistView,
} from "./types";

export const api = {
  audioStatus: () => invoke<AudioStatus>("audio_status"),
  reopenAudio: () => invoke("reopen_audio"),
  /** Devices on offer, the saved choice and where the mix plays. Pushed as `output-changed` too. */
  outputStatus: () => invoke<OutputStatus>("output_status"),
  /** Pin a device by id; `null` follows the system default and forgets the saved choice. */
  selectOutputDevice: (device: string | null) =>
    invoke<{ status: OutputStatus; warnings: string[] }>("select_output_device", { device }),
  mixerView: () => invoke<MixerView>("mixer_view"),

  setPlaying: (playing: boolean) => invoke("set_playing", { playing }),
  setMasterGain: (gainDb: number) => invoke("set_master_gain", { gainDb }),

  loadTrack: (slot: number, path: string) => invoke("load_track", { slot, path }),
  clearTrack: (slot: number) => invoke("clear_track", { slot }),
  swapTracks: (a: number, b: number) => invoke("swap_tracks", { a, b }),

  /** The whole marker chain in one write: relations, lengths and intensities included. */
  setTrackMarkers: (slot: number, markers: MarkerSpec[]) =>
    invoke("set_track_markers", { slot, markers }),
  setTrackPosition: (slot: number, seconds: number) =>
    invoke<number>("set_track_position", { slot, seconds }),
  setTrackPlaying: (slot: number, playing: boolean) =>
    invoke("set_track_playing", { slot, playing }),
  setTrackGain: (slot: number, gainDb: number) => invoke("set_track_gain", { slot, gainDb }),
  setTrackCurveAmount: (slot: number, amount: number) =>
    invoke("set_track_curve_amount", { slot, amount }),
  setTrackCurve: (slot: number, curve: FadeCurve) => invoke("set_track_curve", { slot, curve }),
  trackPeaks: (slot: number) => invoke<number[] | null>("track_peaks", { slot }),
  setTrackFadeTimes: (slot: number, fadeInMs: number, fadeOutMs: number) =>
    invoke("set_track_fade_times", { slot, fadeInMs, fadeOutMs }),
  setTrackLoop: (slot: number, enabled: boolean) =>
    invoke("set_track_loop", { slot, enabled }),
  setTrackSilenced: (slot: number, silenced: boolean) =>
    invoke("set_track_silenced", { slot, silenced }),

  restart: (slot: number) => invoke("restart_track", { slot }),
  crossfade: (from: number, to: number, durationMs: number) =>
    invoke("crossfade_tracks", { from, to, durationMs }),

  /** Point a lane at a folder (null clears it); the first entry is loaded and left paused. */
  setTrackPlaylist: (slot: number, folder: string | null) =>
    invoke<PlaylistView>("set_track_playlist", { slot, folder }),
  trackPlaylist: (slot: number) => invoke<PlaylistView>("track_playlist", { slot }),
  /** Load one entry of the lane's playlist now and start it. */
  playPlaylistEntry: (slot: number, index: number) =>
    invoke<PlaylistView>("play_track_playlist_entry", { slot, index }),
  setTrackAutoplay: (slot: number, autoplay: boolean) =>
    invoke("set_track_autoplay", { slot, autoplay }),

  savePreset: (path: string) => invoke("save_preset", { path }),
  /**
   * Turn the virtual output device or the virtual microphone on or off. Returns the new state;
   * fails with the reason when the system cannot do it.
   */
  setExposed: (kind: "output" | "microphone", on: boolean) =>
    invoke<ExposeStatus>("set_exposed", { kind, on }),
  /** Everything a bug report needs, as one snapshot and one copy-ready string. */
  diagnostics: () => invoke<Diagnostics>("diagnostics"),
  /** Open a release page in the system browser. The backend checks the URL is ours. */
  openRelease: (url: string) => invoke("open_release", { url }),
  /**
   * Choose the microphone played into the virtual microphone, or null to keep the mix alone.
   * Returns the new state.
   */
  setVoice: (source: string | null) => invoke<ExposeStatus>("set_voice", { source }),
  /** Returns non-fatal warnings, e.g. files that no longer exist. */
  loadPreset: (path: string) => invoke<string[]>("load_preset", { path }),
};
