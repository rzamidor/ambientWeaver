//! A recording fake of [`MixerApi`] so the protocol layer can be tested without an audio device.

use std::path::Path;

use ambientweaver_audio::{
    DeviceInfo, FadeCurve, MixerView, OutputDevice, OutputStatus, PinnedOutput, TrackView,
};

use crate::handler::MixerApi;

#[derive(Default)]
pub struct FakeMixer {
    /// Every mutating call in the order it happened, e.g. `gain 0 -6`.
    pub calls: Vec<String>,
    pub tracks: Vec<TrackView>,
    pub master_gain_db: f32,
    pub playing: bool,
    /// When set, every mutating call fails with this message.
    pub fail_with: Option<String>,
    pub outputs: OutputStatus,
}

impl FakeMixer {
    /// A mixer with one loaded lane (slot 0) and a loop flag that `toggle_loop` can flip.
    pub fn with_track(slot: usize) -> Self {
        let mut mixer = FakeMixer::default();
        mixer.tracks.push(TrackView {
            slot,
            playing: false,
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
            pause_fade_ms: 0.0,
            start_fade_ms: 0.0,
            entry_wait_ms: 0.0,
            thin_at_ms: 0.0,
            thin_len_ms: 0.0,
            thin_amount: 0.0,
            volume_at_ms: 0.0,
            volume_fade_ms: 0.0,
            volume_db: 0.0,
            wait_spans: Vec::new(),
            markers: Vec::new(),
            load_id: 1,
            label: Some("forest".to_owned()),
            file: Some("/audio/forest.ogg".to_owned()),
            gain_db: 0.0,
            ramp_ms: 250.0,
            curve: FadeCurve::Linear,
            curve_amount: 0.5,
            fade_in_ms: 2_000.0,
            fade_out_ms: 3_000.0,
            loop_enabled: false,
            silenced: false,
            loaded: true,
            duration_s: 60.0,
            position_s: 1.5,
            meter: 0.1,
        });
        mixer
    }

    fn check(&self) -> Result<(), String> {
        match &self.fail_with {
            Some(message) => Err(message.clone()),
            None => Ok(()),
        }
    }
}

impl MixerApi for FakeMixer {
    fn device_info(&mut self) -> Result<DeviceInfo, String> {
        Ok(DeviceInfo {
            name: "fake device".to_owned(),
            sample_rate: 48_000,
            channels: 2,
            sample_format: "F32".to_owned(),
            buffer_frames: Some(512),
        })
    }

    fn view(&mut self) -> MixerView {
        MixerView {
            max_tracks: ambientweaver_audio::MAX_TRACKS,
            playing: self.playing,
            stream_errors: 0,
            master_gain_db: self.master_gain_db,
            master_meter: 0.05,
            tracks: self.tracks.clone(),
        }
    }

    fn set_master_gain(&mut self, db: f32) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("master {db}"));
        self.master_gain_db = db;
        Ok(())
    }

    fn set_playing(&mut self, playing: bool) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("playing {playing}"));
        self.playing = playing;
        Ok(())
    }

    fn set_track_gain(&mut self, slot: usize, db: f32) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("gain {slot} {db}"));
        Ok(())
    }

    fn set_track_loop(&mut self, slot: usize, enabled: bool) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("loop {slot} {enabled}"));
        if let Some(track) = self.tracks.iter_mut().find(|track| track.slot == slot) {
            track.loop_enabled = enabled;
        }
        Ok(())
    }

    fn set_track_silenced(&mut self, slot: usize, silenced: bool) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("silence {slot} {silenced}"));
        Ok(())
    }

    fn set_track_curve(&mut self, slot: usize, curve: FadeCurve) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("curve {slot} {}", curve.label()));
        if let Some(track) = self.tracks.iter_mut().find(|track| track.slot == slot) {
            track.curve = curve;
        }
        Ok(())
    }

    fn set_track_ramp_ms(&mut self, slot: usize, ramp_ms: f32) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("ramp {slot} {ramp_ms}"));
        Ok(())
    }

    fn fade_in(&mut self, slot: usize) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("fade in {slot}"));
        Ok(())
    }

    fn fade_out(&mut self, slot: usize) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("fade out {slot}"));
        Ok(())
    }

    fn fade_in_over(&mut self, slot: usize, duration_ms: f32) -> Result<(), String> {
        self.check()?;
        self.calls
            .push(format!("fade in over {slot} {duration_ms}"));
        Ok(())
    }

    fn fade_out_over(&mut self, slot: usize, duration_ms: f32) -> Result<(), String> {
        self.check()?;
        self.calls
            .push(format!("fade out over {slot} {duration_ms}"));
        Ok(())
    }

    fn crossfade(&mut self, from: usize, to: usize, duration_ms: f32) -> Result<(), String> {
        self.check()?;
        self.calls
            .push(format!("crossfade {from} {to} {duration_ms}"));
        Ok(())
    }

    fn restart(&mut self, slot: usize) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("restart {slot}"));
        Ok(())
    }

    fn load_file(&mut self, slot: usize, path: &Path) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("load {slot} {}", path.display()));
        Ok(())
    }

    fn clear_track(&mut self, slot: usize) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("clear {slot}"));
        self.tracks.retain(|track| track.slot != slot);
        Ok(())
    }

    fn swap_tracks(&mut self, a: usize, b: usize) -> Result<(), String> {
        self.check()?;
        self.calls.push(format!("swap {a} {b}"));
        let first = self.tracks.iter().position(|track| track.slot == a);
        let second = self.tracks.iter().position(|track| track.slot == b);
        match (first, second) {
            (Some(first), Some(second)) => {
                self.tracks.swap(first, second);
                Ok(())
            }
            _ => Err(format!("lanes {a} and {b} are not both loaded")),
        }
    }

    fn outputs(&mut self) -> Result<OutputStatus, String> {
        Ok(self.outputs.clone())
    }

    fn select_output(
        &mut self,
        device: Option<String>,
    ) -> Result<(OutputStatus, Vec<String>), String> {
        self.check()?;
        self.calls
            .push(format!("output {}", device.as_deref().unwrap_or("default")));
        match device {
            None => {
                self.outputs.pinned = None;
                self.outputs.pinned_connected = false;
                self.outputs.active = None;
            }
            Some(requested) => {
                let found: Option<OutputDevice> = self
                    .outputs
                    .devices
                    .iter()
                    .find(|device| device.id == requested || device.label == requested)
                    .cloned();
                let device =
                    found.ok_or_else(|| format!("no connected output device {requested:?}"))?;
                self.outputs.pinned = Some(PinnedOutput {
                    id: device.id.clone(),
                    name: device.name.clone(),
                });
                self.outputs.pinned_connected = true;
                self.outputs.active = Some(device.id);
            }
        }
        Ok((self.outputs.clone(), Vec::new()))
    }
}
