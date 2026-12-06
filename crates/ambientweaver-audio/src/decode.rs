//! File decoding. Runs entirely on the control thread; the audio callback only ever sees
//! the finished interleaved `f32` buffer it is handed.

use std::fs::File;
use std::path::Path;

use crate::state::MAX_SESSION_BYTES;

/// Decoded audio is `f32` on every lane, so a clip's cost is frames × channels × this.
const BYTES_PER_SAMPLE: usize = std::mem::size_of::<f32>();

/// File extensions this decoder handles.
///
/// One list, kept next to the crates that decide it: symphonia's default features cover
/// wav/flac/ogg-vorbis, and `Cargo.toml` adds `mp3`, `isomp4` and `aac`. A playlist picks up exactly
/// what a lane can decode, so if a feature is ever added, this is where it is announced — otherwise
/// the format would work when dropped on a lane and be silently skipped inside a folder.
pub const DECODABLE_EXTENSIONS: [&str; 8] =
    ["wav", "flac", "ogg", "oga", "mp3", "m4a", "mp4", "aac"];

use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, Track, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// A fully decoded file: interleaved `f32` samples, ready for the mixer.
#[derive(Debug, Clone)]
pub struct DecodedAudio {
    pub samples: Box<[f32]>,
    pub channels: u16,
    pub sample_rate: u32,
}

impl DecodedAudio {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1) as usize
    }

    pub fn duration_s(&self) -> f64 {
        self.frames() as f64 / self.sample_rate.max(1) as f64
    }
}

#[derive(Debug)]
pub enum DecodeError {
    Io(std::io::Error),
    Symphonia(SymphoniaError),
    NoAudioTrack,
    NoCodecParameters,
    Empty,
    /// The clip would decode to more memory than a session may use.
    TooLarge,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Io(err) => write!(f, "cannot read file: {err}"),
            DecodeError::Symphonia(err) => write!(f, "cannot decode file: {err}"),
            DecodeError::NoAudioTrack => write!(f, "no decodable audio track found"),
            DecodeError::NoCodecParameters => write!(f, "track has no audio codec parameters"),
            DecodeError::Empty => write!(f, "file decoded to zero samples"),
            DecodeError::TooLarge => write!(
                f,
                "clip decodes to more than the {} MB a session may hold (about {} minutes of \
                 48 kHz stereo); pick a shorter one",
                MAX_SESSION_BYTES / (1024 * 1024),
                MAX_SESSION_BYTES / (BYTES_PER_SAMPLE * 2 * 48_000) / 60
            ),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<std::io::Error> for DecodeError {
    fn from(err: std::io::Error) -> Self {
        DecodeError::Io(err)
    }
}

impl From<SymphoniaError> for DecodeError {
    fn from(err: SymphoniaError) -> Self {
        DecodeError::Symphonia(err)
    }
}

/// Decode `path` into memory.
///
/// Whole-file decoding is deliberate for Phase 1: ambiance tracks are minutes long, so a
/// few hundred MB at most, and it keeps the audio callback free of I/O entirely.
pub fn decode_file(path: &Path) -> Result<DecodedAudio, DecodeError> {
    let file = File::open(path)?;
    let source = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(extension);
    }

    let mut format = symphonia::default::get_probe().probe(
        &hint,
        source,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or(DecodeError::NoAudioTrack)?;
    // Reject a clip that cannot fit from the size the container declares, before decoding a single
    // packet: an oversized file otherwise costs seconds of work and its full decoded size in RAM
    // before the same answer arrives.
    if declared_bytes(track).is_some_and(|bytes| bytes > MAX_SESSION_BYTES) {
        return Err(DecodeError::TooLarge);
    }
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or(DecodeError::NoCodecParameters)?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(codec_params, &AudioDecoderOptions::default())?;
    let track_id = track.id;

    let mut samples: Vec<f32> = Vec::new();
    // `copy_to_vec_interleaved` resizes its destination to the current packet, so packets are
    // copied through this scratch vector and appended.
    let mut packet_samples: Vec<f32> = Vec::new();
    let mut channels = 0u16;
    let mut sample_rate = 0u32;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            // Chained OGG streams: keep what has been decoded so far.
            Err(SymphoniaError::ResetRequired) => break,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(err) => return Err(err.into()),
        };

        if packet.track_id != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = decoded.spec();
                channels = spec.channels().count() as u16;
                sample_rate = spec.rate();
                // Converts the codec's native sample format to f32 for us.
                packet_samples.clear();
                decoded.copy_to_vec_interleaved(&mut packet_samples);
                samples.extend_from_slice(&packet_samples);
                // Stop while it is still affordable, not after the OOM killer has stepped in.
                // Streams that declare no length land here, with the real channel count known.
                if samples.len() * BYTES_PER_SAMPLE > MAX_SESSION_BYTES {
                    return Err(DecodeError::TooLarge);
                }
            }
            // A single bad packet (corrupt frame, truncated tail) must not lose the track.
            Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::IoError(_)) => continue,
            Err(err) => return Err(err.into()),
        }
    }

    if samples.is_empty() || channels == 0 || sample_rate == 0 {
        return Err(DecodeError::Empty);
    }

    Ok(DecodedAudio {
        samples: samples.into_boxed_slice(),
        channels,
        sample_rate,
    })
}

/// Decoded size the container declares for a track, when it states one.
///
/// MP3 with a Xing/LAME header, WAV, FLAC, OGG and MP4 all state their frame count and channel
/// layout, so an oversized clip can be refused without decoding it. Anything that states nothing
/// stays covered by the check inside the decode loop.
fn declared_bytes(track: &Track) -> Option<usize> {
    let params = track.codec_params.as_ref()?.audio()?;
    let frames = usize::try_from(track.num_frames?).ok()?;
    let channels = params.channels.as_ref()?.count();
    (frames > 0 && channels > 0).then(|| frames * channels * BYTES_PER_SAMPLE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::test_support::write_wav;

    #[test]
    fn the_budget_counts_bytes_so_long_stereo_and_short_surround_fail_alike() {
        let bytes = |frames: usize, channels: usize| frames * channels * BYTES_PER_SAMPLE;
        // An hour of 44.1 kHz stereo fits, which is the point of counting bytes instead of minutes.
        assert!(bytes(44_100 * 3_600, 2) < MAX_SESSION_BYTES);
        // Two hours of the same does not.
        assert!(bytes(44_100 * 7_200, 2) > MAX_SESSION_BYTES);
        // Nor does half an hour of 96 kHz 5.1, which a duration limit would have waved through.
        assert!(bytes(96_000 * 1_800, 6) > MAX_SESSION_BYTES);
    }

    #[test]
    fn decodes_every_packet_of_a_pcm_wav() {
        let path = std::env::temp_dir().join("ambientweaver-decode-test.wav");
        write_wav(&path, 44_100, 2, 44_100); // one second of stereo
        let decoded = decode_file(&path).expect("decode");
        let _ = std::fs::remove_file(&path);

        assert_eq!(decoded.channels, 2);
        assert_eq!(decoded.sample_rate, 44_100);
        // Regression guard: `copy_to_vec_interleaved` resizes, so forgetting to append would
        // leave only the last packet here.
        assert_eq!(decoded.frames(), 44_100);
        assert!((decoded.duration_s() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_container_declaring_its_size_is_believed() {
        use symphonia::core::audio::Channels;
        use symphonia::core::codecs::CodecParameters;
        use symphonia::core::codecs::audio::AudioCodecParameters;
        let track = |frames: Option<u64>, rate: Option<u32>, channels: Option<u16>| {
            let mut params = AudioCodecParameters::new();
            if let Some(rate) = rate {
                params.with_sample_rate(rate);
            }
            if let Some(channels) = channels {
                params.with_channels(Channels::Discrete(channels));
            }
            let mut track = Track::new(0);
            track.num_frames = frames;
            track.codec_params = Some(CodecParameters::Audio(params));
            track
        };

        let hour = track(Some(44_100 * 3_600), Some(44_100), Some(2));
        assert_eq!(
            declared_bytes(&hour),
            Some(44_100 * 3_600 * 2 * BYTES_PER_SAMPLE)
        );
        assert!(
            declared_bytes(&hour).unwrap() < MAX_SESSION_BYTES,
            "an hour of stereo fits"
        );

        let two_hours = track(Some(44_100 * 7_200), Some(44_100), Some(2));
        assert!(declared_bytes(&two_hours).unwrap() > MAX_SESSION_BYTES);

        // Size needs only frames and channels, so a stream that omits its sample rate is still
        // caught; one that omits frames or channels falls through to the decode-loop check.
        assert_eq!(
            declared_bytes(&track(Some(1_000), None, Some(2))),
            Some(8_000)
        );
        assert_eq!(declared_bytes(&track(None, Some(44_100), Some(2))), None);
        assert_eq!(
            declared_bytes(&track(Some(1_000), Some(44_100), None)),
            None
        );
        assert_eq!(declared_bytes(&Track::new(0)), None);
    }
}

/// Fixtures for tests that need a real audio file.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    /// Minimal 16-bit PCM WAV writer, so tests do not need fixtures.
    pub(crate) fn write_wav(path: &Path, sample_rate: u32, channels: u16, frames: usize) {
        let data_len = (frames * channels as usize * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let value = ((frame as f32 * 0.01).sin() * 8000.0) as i16;
            for _ in 0..channels {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        std::fs::write(path, &bytes).expect("write test wav");
    }
}
