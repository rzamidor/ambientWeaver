//! Headless test harness for the ambientWeaver engine (Phase 1 mixing, Phase 3 fades/presets).
//!
//! ```text
//! cargo run -p ambientweaver-audio --bin ambientweaver-cli -- devices
//! cargo run -p ambientweaver-audio --bin ambientweaver-cli -- tone --seconds 3 --gain-db -12
//! cargo run -p ambientweaver-audio --bin ambientweaver-cli -- play ambience.ogg --loop --curve exponential
//! cargo run -p ambientweaver-audio --bin ambientweaver-cli -- crossfade forest.ogg tavern.ogg --duration 5000
//! cargo run -p ambientweaver-audio --bin ambientweaver-cli -- crossfade a.ogg b.ogg --save-preset mix.json
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ambientweaver_audio::{
    Engine, EngineConfig, FadeCurve, TrackView, list_output_devices, rms_to_db, test_tone,
};

const MONITOR_INTERVAL: Duration = Duration::from_millis(250);

fn main() {
    if let Err(err) = run() {
        eprintln!("ambientweaver-cli: {err}");
        std::process::exit(1);
    }
}

fn usage() -> String {
    "\
ambientweaver-cli — headless harness for the ambientWeaver engine

USAGE:
  ambientweaver-cli devices
  ambientweaver-cli tone  [options]
  ambientweaver-cli play <FILE> [options]
  ambientweaver-cli crossfade <FILE_A> <FILE_B> [options]
  ambientweaver-cli help

OPTIONS:
  --seconds N        how long to monitor before stopping (default: 3, 0 = until Ctrl-C)
  --gain-db DB       track gain in dB, clamped to -60..+12 (default: 0)
  --master-db DB     master gain in dB (default: 0)
  --loop             loop the track(s)
  --curve C          fade curve: linear | exponential | equal-power (default: linear)
  --fade-in MS       fade-in duration used by `play` (default: 2000)
  --fade-out MS      fade-out duration used by `play` (default: 3000)
  --duration MS      crossfade length (default: 3000)
  --after S          seconds to play before the crossfade starts (default: 2)
  --save-preset P    save the mixer to P and read it back to prove the round trip
  --device ID        output device id (or name), see `ambientweaver-cli devices`
  --buffer-frames N  request a fixed device buffer size (e.g. 256 or 512)"
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Devices,
    Help,
    Tone,
    Play,
    Crossfade,
}

#[derive(Debug)]
struct Options {
    command: Command,
    files: Vec<PathBuf>,
    seconds: f64,
    gain_db: f32,
    master_db: f32,
    loop_enabled: bool,
    curve: FadeCurve,
    fade_in_ms: f32,
    fade_out_ms: f32,
    duration_ms: f32,
    after_s: f64,
    save_preset: Option<PathBuf>,
    device: Option<String>,
    buffer_frames: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            command: Command::Help,
            files: Vec::new(),
            seconds: 3.0,
            gain_db: 0.0,
            master_db: 0.0,
            loop_enabled: false,
            curve: FadeCurve::Linear,
            fade_in_ms: ambientweaver_audio::DEFAULT_FADE_IN_MS,
            fade_out_ms: ambientweaver_audio::DEFAULT_FADE_OUT_MS,
            duration_ms: 3_000.0,
            after_s: 2.0,
            save_preset: None,
            device: None,
            buffer_frames: None,
        }
    }
}

impl Options {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut options = Options::default();
        let mut args = args;
        let mut expected_files = 0;

        if let Some(first) = args.next() {
            match first.as_str() {
                "devices" => options.command = Command::Devices,
                "tone" => options.command = Command::Tone,
                "play" => {
                    options.command = Command::Play;
                    expected_files = 1;
                }
                "crossfade" => {
                    options.command = Command::Crossfade;
                    expected_files = 2;
                }
                "help" | "-h" | "--help" => options.command = Command::Help,
                other => return Err(format!("unknown command {other:?}\n\n{}", usage())),
            }
        }

        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{arg} needs a value\n\n{}", usage()))
            };
            match arg.as_str() {
                "--seconds" => {
                    let seconds: f64 = parse(&value()?, "--seconds")?;
                    if seconds < 0.0 {
                        return Err(format!(
                            "--seconds is how long to monitor, so it cannot be negative (got {seconds}); \
                             0 means until Ctrl-C"
                        ));
                    }
                    options.seconds = seconds;
                }
                "--gain-db" => options.gain_db = parse(&value()?, "--gain-db")?,
                "--master-db" => options.master_db = parse(&value()?, "--master-db")?,
                "--fade-in" => options.fade_in_ms = parse(&value()?, "--fade-in")?,
                "--fade-out" => options.fade_out_ms = parse(&value()?, "--fade-out")?,
                "--duration" => options.duration_ms = parse(&value()?, "--duration")?,
                "--after" => options.after_s = parse(&value()?, "--after")?,
                "--buffer-frames" => {
                    options.buffer_frames = Some(parse(&value()?, "--buffer-frames")?)
                }
                "--curve" => {
                    options.curve = match value()?.as_str() {
                        "linear" => FadeCurve::Linear,
                        "exponential" => FadeCurve::Exponential,
                        "equal-power" => FadeCurve::EqualPower,
                        other => return Err(format!("unknown curve {other:?}")),
                    }
                }
                "--save-preset" => options.save_preset = Some(PathBuf::from(value()?)),
                "--device" => options.device = Some(value()?),
                "--loop" => options.loop_enabled = true,
                other if other.starts_with("--") => {
                    return Err(format!("unknown option {other}\n\n{}", usage()));
                }
                path => options.files.push(PathBuf::from(path)),
            }
        }

        if options.files.len() != expected_files {
            return Err(format!(
                "expected {expected_files} file argument(s), got {}\n\n{}",
                options.files.len(),
                usage()
            ));
        }
        Ok(options)
    }
}

fn parse<T: std::str::FromStr>(value: &str, flag: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{flag} expects a number, got {value:?}"))
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse(std::env::args().skip(1))?;

    match options.command {
        Command::Help => {
            println!("{}", usage());
            Ok(())
        }
        Command::Devices => {
            let listed = list_output_devices()?;
            if listed.devices.is_empty() {
                println!("no output devices found");
            }
            // The id is what `--device` (and the window's saved choice) uses; the label is for people.
            for device in &listed.devices {
                let marker = if listed.default_id.as_deref() == Some(device.id.as_str()) {
                    " (default)"
                } else {
                    ""
                };
                println!("{}{marker}\n    {}", device.label, device.id);
            }
            Ok(())
        }
        Command::Tone => {
            let (mut engine, info) = start(&options)?;
            let audio = test_tone(info.sample_rate, info.channels, 5.0);
            println!(
                "tone: {:.1}s at {} Hz, {} ch, device {:?}",
                audio.frames() as f64 / audio.sample_rate as f64,
                audio.sample_rate,
                audio.channels,
                info.name
            );
            engine.load_audio(0, audio)?;
            engine.set_label(0, "test tone")?;
            engine.set_playing(true);
            print_levels(&mut engine);
            monitor_for(&mut engine, options.seconds)
        }
        Command::Play => {
            let (mut engine, _) = start(&options)?;
            engine.set_track_loop(0, options.loop_enabled)?;
            engine.set_track_curve(0, options.curve)?;
            engine.load_file(0, &options.files[0])?;
            // The lane exists now, so the fade-in trigger has something to restart.
            engine.fade_in(0)?;
            describe(&mut engine);
            print_levels(&mut engine);
            monitor_for(&mut engine, options.seconds)
        }
        Command::Crossfade => {
            let (mut engine, _) = start(&options)?;
            engine.load_file(0, &options.files[0])?;
            engine.load_file(1, &options.files[1])?;
            engine.set_track_loop(0, options.loop_enabled)?;
            engine.set_track_loop(1, options.loop_enabled)?;
            engine.set_track_curve(0, options.curve)?;
            engine.set_track_curve(1, options.curve)?;
            engine.set_track_silenced(1, true)?;
            engine.set_playing(true);
            describe(&mut engine);

            if let Some(path) = &options.save_preset {
                engine.save_preset(path)?;
                let warnings = engine.load_preset(path)?;
                println!("preset round trip via {:?}", path.display());
                for warning in warnings {
                    println!("  warning: {warning}");
                }
                describe(&mut engine);
            }

            monitor_for(&mut engine, options.after_s)?;
            println!("--- crossfade over {:.0} ms ---", options.duration_ms);
            engine.crossfade(0, 1, options.duration_ms)?;
            monitor_for(&mut engine, (options.seconds - options.after_s).max(0.0))
        }
    }
}

fn start(
    options: &Options,
) -> Result<(Engine, ambientweaver_audio::DeviceInfo), Box<dyn std::error::Error>> {
    let engine = Engine::new(EngineConfig {
        device: options.device.clone(),
        buffer_frames: options.buffer_frames,
    })?;
    let info = engine.device_info().clone();
    println!(
        "device {:?}: {} Hz, {} ch, {:?}{}",
        info.name,
        info.sample_rate,
        info.channels,
        info.sample_format,
        match info.buffer_frames {
            Some(frames) => format!(", {frames} frames requested"),
            None => String::new(),
        }
    );
    engine.set_master_gain_db(options.master_db);
    for slot in 0..2 {
        engine.set_track_gain_db(slot, options.gain_db)?;
        engine.set_track_fade_in_ms(slot, options.fade_in_ms)?;
        engine.set_track_fade_out_ms(slot, options.fade_out_ms)?;
    }
    Ok((engine, info))
}

fn describe(engine: &mut Engine) {
    let view = engine.view();
    for track in view.tracks.iter().filter(|track| track.loaded) {
        println!(
            "  lane {}: {:>18} {:.2}s  {:>6.1} dB  curve {}{}{}",
            track.slot,
            track.label.clone().unwrap_or_else(|| "-".to_owned()),
            track.duration_s,
            track.gain_db,
            track.curve.label(),
            if track.loop_enabled { "  loop" } else { "" },
            if track.silenced { "  silenced" } else { "" },
        );
    }
    println!("  master {:>6.1} dB", view.master_gain_db);
}

fn level(track: &TrackView) -> f32 {
    rms_to_db(track.meter)
}

fn monitor_for(engine: &mut Engine, seconds: f64) -> Result<(), Box<dyn std::error::Error>> {
    // `--seconds 0` means "keep going until Ctrl-C", so there is no deadline to wait for.
    let deadline = (seconds > 0.0).then(|| Instant::now() + Duration::from_secs_f64(seconds));
    loop {
        print_levels(engine);
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(());
        }
        std::thread::sleep(MONITOR_INTERVAL);
    }
}

fn print_levels(engine: &mut Engine) {
    let view = engine.view();
    let lanes: Vec<String> = view
        .tracks
        .iter()
        .filter(|track| track.loaded)
        .map(|track| {
            format!(
                "L{} {:>5.2}s/{:<5.2}s {:>6.1} dB{}",
                track.slot,
                track.position_s,
                track.duration_s,
                level(track),
                if track.silenced { " (silenced)" } else { "" }
            )
        })
        .collect();
    println!(
        "{}  |  master {:>6.1} dB{}",
        if lanes.is_empty() {
            "no lanes".to_owned()
        } else {
            lanes.join("  ")
        },
        rms_to_db(view.master_meter),
        if view.playing { "" } else { "  (paused)" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Options, String> {
        Options::parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn a_negative_monitor_window_is_refused() {
        // `0` means "until Ctrl-C", which is documented. A negative value is a typo or a variable
        // that came out wrong, and silently meaning the same thing reads as a hang.
        let error = parse_args(&["tone", "--seconds", "-1"]).expect_err("refused");
        assert!(error.contains("cannot be negative"), "{error}");
        assert!(parse_args(&["tone", "--seconds", "0"]).is_ok());
        assert!(parse_args(&["tone", "--seconds", "2.5"]).is_ok());
    }

    #[test]
    fn a_flag_that_is_not_a_number_says_so() {
        let error = parse_args(&["tone", "--seconds", "soon"]).expect_err("refused");
        assert!(error.contains("expects a number"), "{error}");
    }
}
