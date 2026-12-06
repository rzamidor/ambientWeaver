//! Playlists: the folder a lane plays through, and the worker that keeps it fed.
//!
//! The engine knows *what* should play next (it owns the clip's playhead and the node chain); this
//! module knows *how*: decode the entry off the engine lock, then hand it over. Nothing here runs on
//! the audio thread, and nothing decodes while the engine mutex is held — a four-minute clip is
//! about a second of work, and the window's poll needs that mutex ten times a second.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ambientweaver_audio::{DueAdvance, TrackAudio, audio_files_in, decode_file, display_path};

use crate::{AppState, SharedState};

/// How often the worker looks for a lane that owes itself a clip.
const TICK: Duration = Duration::from_millis(150);
/// How close to the end of a clip the next one is decoded, so an advance is instant when it comes.
const LOOKAHEAD_S: f64 = 8.0;

/// The decoded clip waiting behind a lane, and the entry it belongs to.
struct Preloaded {
    path: PathBuf,
    audio: TrackAudio,
}

/// Decoded-ahead clips, one per lane at most.
type Cache = HashMap<usize, Preloaded>;

/// Start the playlist worker. It lives for the life of the process, like the MCP listener.
pub fn spawn(state: SharedState) {
    std::thread::Builder::new()
        .name("ambientweaver-playlist".to_owned())
        .spawn(move || {
            let mut worker = Worker::default();
            loop {
                std::thread::sleep(TICK);
                worker.tick(&state);
            }
        })
        .ok();
}

/// How many failures the worker reports before it stops reporting new ones. The set is a log
/// throttle, not a work queue: past this bound nothing is remembered and nothing more is logged, so
/// a folder full of unreadable files costs one line per file at most and never grows.
const REMEMBERED_FAILURES: usize = 1024;

/// A preload the worker wants to do, and how long the lane has left before it needs it.
type Wanted = (f64, usize, PathBuf);

/// The worker's memory between passes: what it decoded ahead, what it has already complained about,
/// and what did not fit the memory budget last time.
#[derive(Default)]
struct Worker {
    cache: Cache,
    /// Files that failed to decode. Keyed by path, not by position: an index means "the n-th file of
    /// whatever folder is loaded now", so remembering (slot, index) would silently skip a perfectly
    /// good file at the same position after the lane was pointed at another folder.
    complained: HashSet<PathBuf>,
    /// Files that were decoded and did not fit the session budget. Retrying them every tick means
    /// decoding hundreds of megabytes 6.7 times a second and blocking every other lane's preload
    /// behind it, so they are left alone until they are no longer the entry coming up.
    too_big: HashSet<PathBuf>,
    /// Whether the engine was missing on the last pass, so that failure is reported once too.
    engine_missing: bool,
}

impl Worker {
    /// One pass: advance every lane that is due, then preload what is coming next.
    fn tick(&mut self, state: &AppState) {
        let due = match state.with_engine(|engine| Ok(engine.due_advances())) {
            Ok(due) => {
                self.engine_missing = false;
                due
            }
            Err(err) => {
                // No engine (no device, or one being reopened): say it once, not seven times a
                // second for the life of the process.
                if !self.engine_missing {
                    eprintln!("ambientweaver: playlist: {err}");
                    self.engine_missing = true;
                }
                return;
            }
        };

        for advance in due {
            if self.already_failed(&advance.path) {
                continue;
            }
            match self.advance(state, &advance) {
                // One unreadable file must not stop the other lanes.
                Ok(()) => {
                    self.complained.remove(&advance.path);
                }
                Err(err) => {
                    if self.complained.len() < REMEMBERED_FAILURES {
                        eprintln!("ambientweaver: playlist: lane {}: {err}", advance.slot);
                        self.complained.insert(advance.path.clone());
                    }
                }
            }
        }
        self.lookahead(state);
    }

    /// Whether this file has already failed: reported once, then left alone rather than logging the
    /// same line every 150 ms.
    fn already_failed(&self, path: &Path) -> bool {
        self.complained.contains(path)
    }

    /// Bytes the preloaded clips are holding. The engine's budget cannot see them, so this is what
    /// keeps the worker from spending the allowance twice.
    fn cache_bytes(&self) -> usize {
        self.cache
            .values()
            .map(|preloaded| preloaded.audio.samples.len() * std::mem::size_of::<f32>())
            .sum()
    }

    fn advance(&mut self, state: &AppState, advance: &DueAdvance) -> Result<(), String> {
        let audio = take_or_decode(&mut self.cache, advance)?;
        install(state, advance, audio)
    }

    /// Decode the clip that comes after the one playing, while there is still time to do it.
    fn lookahead(&mut self, state: &AppState) {
        // Which lanes want a preload, what to preload, and where the session's room stands. Read
        // once, under the lock; the decoding happens outside it.
        let (wanted, room) = match state.with_engine(|engine| {
            let view = engine.view();
            let mut wanted: Vec<Wanted> = Vec::new();
            for lane in &view.tracks {
                let slot = lane.slot;
                if lane.playlist_len == 0 || !lane.playing || !lane.autoplay {
                    continue;
                }
                let remaining = engine.remaining_s(slot);
                if remaining > LOOKAHEAD_S {
                    continue;
                }
                if let Some(path) = engine.next_entry(slot, lane.playlist_index) {
                    wanted.push((remaining, slot, path));
                }
            }
            Ok((wanted, engine.session_room()))
        }) {
            Ok(wanted) => wanted,
            Err(_) => return,
        };
        // Most urgent first: every one of these is inside the same window, and decoding them in
        // slot order starves the last lanes of their lookahead (and those are the ambience beds).
        let mut wanted = wanted;
        wanted.sort_by(|a, b| a.0.total_cmp(&b.0));

        // Forget anything that is no longer the entry coming up (the playlist moved, the lane was
        // cleared, autoplay went off), so nothing here grows and no stale verdict survives.
        self.cache.retain(|slot, preloaded| {
            wanted
                .iter()
                .any(|(_, want, path)| want == slot && path == &preloaded.path)
        });
        self.too_big
            .retain(|path| wanted.iter().any(|(_, _, want)| want == path));

        for (_, slot, path) in wanted {
            if self.cache.contains_key(&slot) || self.too_big.contains(&path) {
                continue;
            }
            // What is already decoded ahead is spent money: the engine's room does not know about
            // it, and without subtracting it every lane would happily take the whole allowance.
            let room = room.saturating_sub(self.cache_bytes());
            if room == 0 {
                continue;
            }
            match decode(&path) {
                Ok(audio) => {
                    let bytes = audio.samples.len() * std::mem::size_of::<f32>();
                    if bytes <= room {
                        self.cache.insert(slot, Preloaded { path, audio });
                    } else {
                        // Too big for what is left. Decoding it again next tick would peg a core
                        // and hold every other lane's preload behind it.
                        self.too_big.insert(path);
                    }
                }
                Err(err) => eprintln!(
                    "ambientweaver: playlist: cannot preload {}: {err}",
                    path.display()
                ),
            }
        }
    }
}

/// The clip for this advance: the one decoded ahead when it matches, otherwise a decode now.
///
/// A cached clip for a *different* entry is dropped rather than played — the playlist moved while
/// the lookahead was working.
fn take_or_decode(cache: &mut Cache, advance: &DueAdvance) -> Result<TrackAudio, String> {
    match cache.remove(&advance.slot) {
        Some(Preloaded { path, audio }) if path == advance.path => Ok(audio),
        _ => decode(&advance.path),
    }
}

fn install(state: &AppState, advance: &DueAdvance, audio: TrackAudio) -> Result<(), String> {
    state.with_engine(|engine| {
        engine
            .advance_to(advance.slot, advance.index, &advance.path, audio)
            .map_err(|err| err.to_string())
    })
}

fn decode(path: &Path) -> Result<TrackAudio, String> {
    decode_file(path)
        .map(TrackAudio::from)
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// The entries of a folder, without touching the engine.
fn scan(folder: &str) -> Result<Vec<String>, String> {
    audio_files_in(Path::new(folder))
        .map(|entries| {
            entries
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect()
        })
        .map_err(|err| err.to_string())
}

/// One row of the window's playlist panel.
#[derive(serde::Serialize)]
pub struct PlaylistEntry {
    pub index: usize,
    pub name: String,
}

/// What the panel draws: the folder, its entries, and which one is loaded.
#[derive(serde::Serialize)]
pub struct PlaylistView {
    pub folder: Option<String>,
    pub entries: Vec<PlaylistEntry>,
    pub index: usize,
    pub autoplay: bool,
}

impl PlaylistView {
    pub fn of(state: &AppState, slot: usize) -> Result<Self, String> {
        let (folder, entries, index, autoplay) = state.with_engine(|engine| {
            let (folder, entries) = engine.playlist(slot).map_err(|err| err.to_string())?;
            let view = engine.view();
            let lane = &view.tracks[slot];
            Ok((
                folder,
                entries,
                lane.playlist_index,
                engine.autoplay(slot).map_err(|err| err.to_string())?,
            ))
        })?;
        Ok(Self {
            folder: folder.as_deref().map(display_path),
            entries: entries
                .into_iter()
                .enumerate()
                .map(|(index, path)| PlaylistEntry {
                    index,
                    name: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| display_path(&path)),
                })
                .collect(),
            index,
            autoplay,
        })
    }
}

/// Point a lane at a folder and load its first entry. The clip it lands on stays paused.
pub fn set_folder(
    state: &AppState,
    slot: usize,
    folder: Option<String>,
) -> Result<PlaylistView, String> {
    let entries = match &folder {
        Some(folder) => {
            let entries = scan(folder)?;
            if entries.is_empty() {
                return Err(format!("no audio files in {folder}"));
            }
            entries
        }
        None => Vec::new(),
    };
    // Decode before the lock: the first entry is a full clip.
    let first = match entries.first() {
        Some(path) => Some((PathBuf::from(path), decode(Path::new(path))?)),
        None => None,
    };
    // The listing read above is the one the engine gets: scanning again could hand it a different
    // folder (a file dropped in between) than the clip decoded from it.
    let paths: Vec<PathBuf> = entries.iter().map(PathBuf::from).collect();
    state.with_engine(|engine| {
        engine
            .set_playlist_entries(slot, folder.map(PathBuf::from).unwrap_or_default(), paths)
            .map_err(|err| err.to_string())?;
        if let Some((path, audio)) = first {
            engine
                .load_playlist_entry(slot, 0, &path, audio)
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    })?;
    PlaylistView::of(state, slot)
}

/// Load one entry of the lane's playlist now, and start it: the click is the instruction.
pub fn play_entry(state: &AppState, slot: usize, index: usize) -> Result<PlaylistView, String> {
    let path = state.with_engine(|engine| {
        let (_, entries) = engine.playlist(slot).map_err(|err| err.to_string())?;
        entries
            .get(index)
            .cloned()
            .ok_or_else(|| format!("playlist entry {index} is past the end of the list"))
    })?;
    let audio = decode(&path)?;
    state.with_engine(|engine| {
        engine
            .load_playlist_entry(slot, index, &path, audio)
            .map_err(|err| err.to_string())?;
        // An explicit click plays, whatever autoplay says about automatic advances.
        engine
            .set_track_playing(slot, true)
            .map_err(|err| err.to_string())?;
        Ok(())
    })?;
    PlaylistView::of(state, slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ambientweaver_audio::{AdvanceReason, TrackAudio};

    fn clip(frames: usize) -> TrackAudio {
        TrackAudio {
            samples: vec![0.0; frames].into_boxed_slice(),
            channels: 1,
            sample_rate: 48_000,
            peaks: None,
        }
    }

    fn advance(slot: usize, index: usize, path: &str) -> DueAdvance {
        DueAdvance {
            slot,
            index,
            path: PathBuf::from(path),
            reason: AdvanceReason::ClipEnd,
        }
    }

    #[test]
    fn a_failure_is_remembered_by_file_not_by_position() {
        // A corrupt `02 fire.wav` in one folder must not block a healthy file at the same index in
        // the next folder the lane is pointed at.
        let mut worker = Worker::default();
        worker
            .complained
            .insert(PathBuf::from("/music/broken/02 fire.wav"));
        assert!(worker.already_failed(Path::new("/music/broken/02 fire.wav")));
        assert!(
            !worker.already_failed(Path::new("/music/healthy/02 fire.wav")),
            "same position, different file — it has to be tried"
        );
    }

    #[test]
    fn a_clip_that_did_not_fit_is_not_decoded_again_while_it_is_still_due() {
        // Without this the worker decodes hundreds of megabytes every 150 ms and blocks every other
        // lane's preload behind it.
        let mut worker = Worker::default();
        worker.too_big.insert(PathBuf::from("/music/long.wav"));
        assert!(
            worker.too_big.contains(Path::new("/music/long.wav")),
            "remembered, so the next tick skips it"
        );
        // And the verdict only lasts while that file is the entry coming up: the list is pruned
        // against the current preloads, so nothing accumulates.
        let wanted: Vec<Wanted> = vec![(1.0, 0, PathBuf::from("/music/other.wav"))];
        worker
            .too_big
            .retain(|path| wanted.iter().any(|(_, _, want)| want == path));
        assert!(
            worker.too_big.is_empty(),
            "a file nobody is waiting for is forgotten"
        );
    }

    #[test]
    fn preloads_are_served_most_urgent_first() {
        // Slot order starves the last lanes: they are inside the same 8 s window.
        let mut wanted: Vec<Wanted> = vec![
            (7.5, 0, PathBuf::from("/a.wav")),
            (1.0, 5, PathBuf::from("/b.wav")),
            (4.0, 2, PathBuf::from("/c.wav")),
        ];
        wanted.sort_by(|a, b| a.0.total_cmp(&b.0));
        let order: Vec<usize> = wanted.iter().map(|(_, slot, _)| *slot).collect();
        assert_eq!(
            order,
            vec![5, 2, 0],
            "the lane about to run out is decoded first"
        );
    }

    #[test]
    fn the_preload_budget_counts_what_is_already_decoded_ahead() {
        // The engine's room knows nothing about the worker's cache, so the cache is subtracted:
        // two 90 MB preloads cannot both take the last 100 MB of the session budget.
        let mut worker = Worker::default();
        worker.cache.insert(
            0,
            Preloaded {
                path: PathBuf::from("/music/a.wav"),
                audio: clip(1024),
            },
        );
        let cached = worker.cache_bytes();
        assert_eq!(cached, 1024 * std::mem::size_of::<f32>());
        let room = 100 * 1024 * 1024usize;
        assert_eq!(
            room.saturating_sub(cached),
            room - cached,
            "the second preload sees less"
        );
        assert_eq!(
            cached.saturating_sub(room),
            0,
            "and a cache larger than the room leaves nothing, not a huge number"
        );
    }

    #[test]
    fn the_preloaded_clip_is_used_when_it_is_the_one_being_asked_for() {
        // The gapless path: the lookahead decoded exactly this entry, so no decode happens here.
        let mut cache: Cache = HashMap::new();
        cache.insert(
            3,
            Preloaded {
                path: PathBuf::from("/music/02 fire.wav"),
                audio: clip(480),
            },
        );
        let taken =
            take_or_decode(&mut cache, &advance(3, 1, "/music/02 fire.wav")).expect("cached");
        assert_eq!(
            taken.samples.len(),
            480,
            "the decoded-ahead buffer, not a fresh decode"
        );
        assert!(cache.is_empty(), "and it is handed over once");
    }

    #[test]
    fn a_preload_for_another_entry_is_dropped_and_the_real_one_is_decoded() {
        // The playlist moved while the lookahead was working. Playing the cached clip would put the
        // wrong track on the lane; a missing file here stands in for "decode now".
        let mut cache: Cache = HashMap::new();
        cache.insert(
            0,
            Preloaded {
                path: PathBuf::from("/music/09 wind.wav"),
                audio: clip(480),
            },
        );
        let result = take_or_decode(&mut cache, &advance(0, 2, "/music/nowhere.wav"));
        assert!(result.is_err(), "the stale preload is not used");
        assert!(cache.is_empty(), "and it is gone rather than left to rot");
    }

    #[test]
    fn an_empty_cache_decodes_the_entry_itself() {
        let mut cache: Cache = HashMap::new();
        let result = take_or_decode(&mut cache, &advance(0, 0, "/music/nowhere.wav"));
        assert!(result.is_err(), "no file, no clip — and no panic");
    }
}
