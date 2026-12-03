//! The output stream, and the hand-off that lets the mixer outlive it.
//!
//! The [`Mixer`] lives inside the stream callback, because that is the only thread allowed to
//! touch it. Switching device used to mean dropping the stream and with it every decoded clip,
//! playhead and fade in flight. Now the mixer travels: the control thread raises a release flag,
//! the callback renders one last block that fades to silence, moves the mixer into a one-slot
//! [`rtrb`] ring and goes quiet. The control thread takes it from there, re-rates it for the new
//! device and moves it into the next stream's callback, which fades in.
//!
//! Two fallbacks keep that from depending on any one backend's behaviour:
//!
//! 1. If the callback never runs again (the device is already gone), the mixer comes home when
//!    the closure is dropped: [`Callback`]'s `Drop` pushes it into the same ring. cpal's
//!    PipeWire, ALSA and WASAPI streams join their audio thread on drop, so it is back by the
//!    time the drop returns.
//! 2. If neither path returns it in time, [`Output::release`] reports `None` and the engine
//!    rebuilds a mixer from the preset snapshot, which is what every device switch did before.
//!
//! Nothing here allocates on the audio thread: the ring is created on the control thread, a push
//! is a move, and the scratch buffer is sized before the stream starts.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

use super::{
    DeviceInfo, EngineConfig, EngineError, Mixer, SCRATCH_FRAMES, counts_as_device_failure,
};
use crate::state::MixerShared;

/// Length of the fade on each side of a hand-off. Short enough to read as a switch, long enough
/// that neither edge clicks.
const HANDOFF_FADE_MS: f64 = 10.0;
/// How long the control thread waits for the callback to give the mixer back before dropping the
/// stream to force it. Longer than PipeWire's largest quantum (8192 frames ≈ 186 ms at 44.1 kHz),
/// so a healthy stream always makes it; the engine and output locks are held meanwhile.
const RELEASE_TIMEOUT: Duration = Duration::from_millis(250);
/// How long it waits after the drop for the closure's `Drop` to return it.
const DROP_TIMEOUT: Duration = Duration::from_millis(250);

/// A running output stream that owns the mixer until [`Output::release`] takes it back.
pub(super) struct Output {
    stream: cpal::Stream,
    release: Arc<AtomicBool>,
    home: rtrb::Consumer<Mixer>,
}

/// Opening a stream failed. The mixer comes back with the error whenever it could be recovered,
/// so a failed switch never costs the mix.
pub(super) struct OpenFailure {
    pub error: EngineError,
    pub mixer: Option<Mixer>,
}

impl Output {
    /// Open `config`'s device and move `mixer` into its callback.
    pub(super) fn open(
        config: &EngineConfig,
        mut mixer: Mixer,
        shared: &Arc<MixerShared>,
    ) -> Result<(Self, DeviceInfo), Box<OpenFailure>> {
        // Boxed: the mixer is a few kilobytes, and this is the rare path.
        let fail = |error: EngineError, mixer: Mixer| {
            Box::new(OpenFailure {
                error,
                mixer: Some(mixer),
            })
        };

        let device = match crate::devices::open_device(config.device.as_deref()) {
            Ok(device) => device,
            Err(error) => return Err(fail(error, mixer)),
        };
        // cpal names PipeWire's default alias "default_output"; say what it means instead.
        let name = match config.device {
            None => "system default".to_owned(),
            Some(_) => device
                .description()
                .map(|description| description.name().to_owned())
                .unwrap_or_else(|_| "unknown device".to_owned()),
        };
        let supported = match device.default_output_config() {
            Ok(supported) => supported,
            Err(error) => return Err(fail(error.into(), mixer)),
        };
        let sample_format = supported.sample_format();
        let mut stream_config: StreamConfig = supported.config();
        if let Some(frames) = config.buffer_frames {
            stream_config.buffer_size = cpal::BufferSize::Fixed(frames);
        }

        // Every rate-dependent number in the mixer is recomputed here, on the control thread.
        mixer.retarget(
            stream_config.channels as usize,
            f64::from(stream_config.sample_rate),
        );

        let release = Arc::new(AtomicBool::new(false));
        let (home_tx, mut home) = rtrb::RingBuffer::new(1);
        let callback = Callback::new(
            mixer,
            &stream_config,
            Arc::clone(shared),
            Arc::clone(&release),
            home_tx,
        );

        // Every sample format needs its own stream type, so we branch once here and the
        // callback body stays generic.
        let built = match sample_format {
            SampleFormat::F32 => build::<f32>(&device, &stream_config, shared, callback),
            SampleFormat::F64 => build::<f64>(&device, &stream_config, shared, callback),
            SampleFormat::I8 => build::<i8>(&device, &stream_config, shared, callback),
            SampleFormat::I16 => build::<i16>(&device, &stream_config, shared, callback),
            SampleFormat::I32 => build::<i32>(&device, &stream_config, shared, callback),
            SampleFormat::I64 => build::<i64>(&device, &stream_config, shared, callback),
            SampleFormat::U8 => build::<u8>(&device, &stream_config, shared, callback),
            SampleFormat::U16 => build::<u16>(&device, &stream_config, shared, callback),
            SampleFormat::U32 => build::<u32>(&device, &stream_config, shared, callback),
            SampleFormat::U64 => build::<u64>(&device, &stream_config, shared, callback),
            other => {
                // The callback was never handed to cpal; dropping it here sends the mixer home.
                drop(callback);
                return Err(Box::new(OpenFailure {
                    error: EngineError::UnsupportedSampleFormat(other),
                    mixer: wait_for(&mut home, DROP_TIMEOUT),
                }));
            }
        };
        let stream = match built {
            Ok(stream) => stream,
            Err(error) => {
                // cpal dropped the closure, and with it the callback state; the mixer is home.
                return Err(Box::new(OpenFailure {
                    error: error.into(),
                    mixer: wait_for(&mut home, DROP_TIMEOUT),
                }));
            }
        };
        if let Err(error) = stream.play() {
            drop(stream);
            return Err(Box::new(OpenFailure {
                error: error.into(),
                mixer: wait_for(&mut home, DROP_TIMEOUT),
            }));
        }

        let info = DeviceInfo {
            name,
            sample_rate: stream_config.sample_rate,
            channels: stream_config.channels,
            sample_format: format!("{sample_format:?}"),
            buffer_frames: config.buffer_frames,
        };
        Ok((
            Self {
                stream,
                release,
                home,
            },
            info,
        ))
    }

    /// Stop the stream and take the mixer back. `None` means it could not be recovered and the
    /// caller has to rebuild one. `device_failed` skips waiting for a callback that will not come
    /// (the device reported itself gone), so an unplug does not stall the switch.
    pub(super) fn release(mut self, device_failed: bool) -> Option<Mixer> {
        self.release.store(true, Ordering::Release);
        if !device_failed && let Some(mixer) = wait_for(&mut self.home, RELEASE_TIMEOUT) {
            return Some(mixer);
        }
        // The callback did not run in time (a dead device, a stalled server). Dropping the stream
        // drops the closure, whose `Drop` sends the mixer home.
        let Self {
            stream, mut home, ..
        } = self;
        drop(stream);
        wait_for(&mut home, DROP_TIMEOUT)
    }
}

/// Poll the hand-off ring until the mixer arrives or `timeout` runs out.
fn wait_for(home: &mut rtrb::Consumer<Mixer>, timeout: Duration) -> Option<Mixer> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(mixer) = home.pop() {
            return Some(mixer);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Everything the callback owns. Built on the control thread; only ever reused afterwards.
struct Callback {
    mixer: Option<Mixer>,
    scratch: Vec<f32>,
    channels: usize,
    /// Frames of fade-in still to apply after the stream starts, out of `fade_frames`.
    fade_left: usize,
    fade_frames: usize,
    shared: Arc<MixerShared>,
    release: Arc<AtomicBool>,
    home: rtrb::Producer<Mixer>,
}

impl Callback {
    fn new(
        mixer: Mixer,
        config: &StreamConfig,
        shared: Arc<MixerShared>,
        release: Arc<AtomicBool>,
        home: rtrb::Producer<Mixer>,
    ) -> Self {
        let channels = (config.channels as usize).max(1);
        let fade_frames =
            ((HANDOFF_FADE_MS * 0.001 * f64::from(config.sample_rate)) as usize).max(1);
        Self {
            mixer: Some(mixer),
            // Allocated here, on the control thread, so the callback only ever reuses it.
            scratch: vec![0.0; SCRATCH_FRAMES * channels],
            channels,
            fade_left: fade_frames,
            fade_frames,
            shared,
            release,
            home,
        }
    }

    /// Fill one device buffer. Once the mixer has gone home this writes silence until the stream
    /// is dropped.
    fn fill<T>(&mut self, output: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        let Some(mixer) = self.mixer.as_mut() else {
            output.fill(T::EQUILIBRIUM);
            return;
        };
        let releasing = self.release.load(Ordering::Acquire);
        let total_frames = (output.len() / self.channels).max(1);
        let mut frames_done = 0usize;

        for chunk in output.chunks_mut(self.scratch.len()) {
            let buffer = &mut self.scratch[..chunk.len()];
            mixer.render(buffer, &self.shared);

            apply_gates(
                buffer,
                self.channels,
                &mut self.fade_left,
                self.fade_frames,
                releasing.then_some((&mut frames_done, total_frames)),
            );

            for (dst, src) in chunk.iter_mut().zip(buffer.iter()) {
                *dst = T::from_sample(*src);
            }
        }

        if releasing {
            self.send_home();
        }
    }

    fn send_home(&mut self) {
        if let Some(mixer) = self.mixer.take() {
            // The ring holds one mixer and there is only ever one, so this cannot be full; if it
            // somehow is, keep the mixer rather than drop it (and free buffers) here.
            if let Err(rtrb::PushError::Full(mixer)) = self.home.push(mixer) {
                self.mixer = Some(mixer);
            }
        }
    }
}

/// Apply the start-up fade-in and, on the release block, the fade-out to one rendered chunk.
///
/// `fade_left` counts down the fade-in frames still owed; `release` carries how many frames of the
/// last block are already done and how long that block is, so the fade-out spans the whole block
/// even when it is rendered in several chunks.
fn apply_gates(
    buffer: &mut [f32],
    channels: usize,
    fade_left: &mut usize,
    fade_frames: usize,
    mut release: Option<(&mut usize, usize)>,
) {
    if release.is_none() && *fade_left == 0 {
        return;
    }
    for frame in buffer.chunks_mut(channels.max(1)) {
        let mut gain = 1.0f32;
        if *fade_left > 0 {
            gain *= 1.0 - *fade_left as f32 / fade_frames.max(1) as f32;
            *fade_left -= 1;
        }
        if let Some((done, total)) = release.as_mut() {
            **done += 1;
            gain *= 1.0 - **done as f32 / (*total).max(1) as f32;
        }
        for sample in frame {
            *sample *= gain;
        }
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        // The stream is being torn down without the release flag having been seen (or before the
        // callback ever ran): send the mixer home from here instead.
        self.send_home();
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    shared: &Arc<MixerShared>,
    mut callback: Callback,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let error_state = Arc::clone(shared);
    let released = Arc::clone(&callback.release);
    device.build_output_stream::<T, _, _>(
        *config,
        move |output: &mut [T], _: &cpal::OutputCallbackInfo| callback.fill(output),
        move |err: cpal::Error| {
            // Tearing down a released stream reports its own disconnection; that is the switch
            // working, not the device failing.
            if released.load(Ordering::Acquire) {
                return;
            }
            eprintln!("ambientweaver-audio: stream error: {err}");
            if counts_as_device_failure(err.kind()) {
                error_state.record_stream_error();
            }
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn callback(rate: u32) -> (Callback, rtrb::Consumer<Mixer>, Arc<AtomicBool>) {
        let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(4);
        let (recycled_tx, _recycled_rx) = rtrb::RingBuffer::new(4);
        let mixer = Mixer::new(2, f64::from(rate), cmd_rx, recycled_tx);
        let config = StreamConfig {
            channels: 2,
            sample_rate: rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let release = Arc::new(AtomicBool::new(false));
        let (home_tx, home) = rtrb::RingBuffer::new(1);
        let callback = Callback::new(
            mixer,
            &config,
            Arc::new(MixerShared::new()),
            Arc::clone(&release),
            home_tx,
        );
        (callback, home, release)
    }

    #[test]
    fn the_callback_hands_the_mixer_back_when_released() {
        let (mut callback, mut home, release) = callback(48_000);
        let mut out = vec![0.0f32; 512 * 2];
        callback.fill(&mut out);
        assert!(home.pop().is_err(), "nothing goes home before the release");

        release.store(true, Ordering::Release);
        callback.fill(&mut out);
        assert!(
            home.pop().is_ok(),
            "the released callback must send the mixer home"
        );

        // From then on it only writes silence.
        out.fill(1.0);
        callback.fill(&mut out);
        assert!(out.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn dropping_the_callback_sends_the_mixer_home() {
        // A dead device never runs the callback again; tearing the stream down must still return
        // the mixer.
        let (callback, mut home, _release) = callback(48_000);
        drop(callback);
        assert!(home.pop().is_ok());
    }

    #[test]
    fn a_released_mixer_only_goes_home_once() {
        let (mut callback, mut home, release) = callback(48_000);
        release.store(true, Ordering::Release);
        let mut out = vec![0.0f32; 64 * 2];
        callback.fill(&mut out);
        drop(callback);
        assert!(home.pop().is_ok());
        assert!(home.pop().is_err(), "the drop must not send a second mixer");
    }

    #[test]
    fn the_fade_in_rises_from_silence_to_unity() {
        let mut buffer = vec![1.0f32; 8 * 2];
        let mut left = 4;
        apply_gates(&mut buffer, 2, &mut left, 4, None);
        let gains: Vec<f32> = buffer.chunks(2).map(|frame| frame[0]).collect();
        assert_eq!(gains, [0.0, 0.25, 0.5, 0.75, 1.0, 1.0, 1.0, 1.0]);
        assert_eq!(left, 0);
        // Both channels of a frame get the same gain.
        assert!(buffer.chunks(2).all(|frame| frame[0] == frame[1]));
    }

    #[test]
    fn the_release_block_fades_to_silence_across_its_chunks() {
        // One 8-frame block rendered as two 4-frame chunks still ramps once, end to end.
        let mut done = 0;
        let mut left = 0;
        let mut first = vec![1.0f32; 4];
        let mut second = vec![1.0f32; 4];
        apply_gates(&mut first, 1, &mut left, 4, Some((&mut done, 8)));
        apply_gates(&mut second, 1, &mut left, 4, Some((&mut done, 8)));
        let gains: Vec<f32> = first.iter().chain(second.iter()).copied().collect();
        assert_eq!(gains, [0.875, 0.75, 0.625, 0.5, 0.375, 0.25, 0.125, 0.0]);
    }

    #[test]
    fn steady_playback_is_left_untouched() {
        let mut buffer = vec![0.5f32; 16];
        let mut left = 0;
        apply_gates(&mut buffer, 2, &mut left, 4, None);
        assert!(buffer.iter().all(|sample| *sample == 0.5));
    }
}
