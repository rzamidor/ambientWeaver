//! Device switching against a live sound server.
//!
//! Ignored by default: it needs a running audio server with at least two sinks. On a PipeWire
//! desktop, two virtual sinks are enough:
//!
//! ```sh
//! pactl load-module module-null-sink sink_name=aw_test_a
//! pactl load-module module-null-sink sink_name=aw_test_b
//! cargo test -p ambientweaver-audio --test output_switch -- --ignored --test-threads=1
//! ```

use std::thread::sleep;
use std::time::Duration;

use ambientweaver_audio::{Engine, EngineConfig, list_output_devices, test_tone};

fn running_lane(engine: &mut Engine) -> f64 {
    let view = engine.view();
    let lane = &view.tracks[0];
    assert!(lane.loaded, "the lane lost its audio");
    lane.position_s
}

#[test]
#[ignore = "needs a running sound server with two or more sinks"]
fn a_switch_keeps_the_mix_playing_from_the_same_place() {
    let listed = list_output_devices().expect("device list");
    assert!(
        listed.devices.len() >= 2,
        "needs two sinks, found {:?}",
        listed.devices
    );
    let first = listed.devices[0].id.clone();
    let second = listed.devices[1].id.clone();

    let mut engine = Engine::new(EngineConfig {
        device: Some(first.clone()),
        buffer_frames: Some(512),
    })
    .expect("open the first sink");
    // A lane with no file: the old rebuild-from-preset switch lost exactly this kind of lane.
    engine
        .load_audio(0, test_tone(48_000, 2, 30.0))
        .expect("load");
    engine.set_track_playing(0, true).expect("play the lane");
    engine.set_playing(true);
    sleep(Duration::from_millis(500));
    let before = running_lane(&mut engine);
    assert!(before > 0.2, "the lane is not playing ({before} s)");

    let started = std::time::Instant::now();
    let warnings = engine
        .switch_output(&EngineConfig {
            device: Some(second.clone()),
            buffer_frames: Some(512),
        })
        .expect("switch to the second sink");
    let took = started.elapsed();
    assert!(warnings.is_empty(), "the mixer was rebuilt: {warnings:?}");
    assert!(engine.is_streaming());
    assert!(
        took < Duration::from_millis(400),
        "the switch took {took:?}; the hand-off should be quick"
    );

    sleep(Duration::from_millis(500));
    let after = running_lane(&mut engine);
    assert!(
        after > before + 0.3,
        "the playhead did not carry on: {before} s before, {after} s after"
    );

    // Back to the system default, the way the window's reset does it.
    let warnings = engine
        .switch_output(&EngineConfig {
            device: None,
            buffer_frames: Some(512),
        })
        .expect("switch to the default");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(running_lane(&mut engine) >= after);
}

#[test]
#[ignore = "needs a running sound server"]
fn a_failed_switch_keeps_the_mix_for_the_next_one() {
    let mut engine = Engine::new(EngineConfig::default()).expect("open the default");
    engine
        .load_audio(0, test_tone(48_000, 2, 30.0))
        .expect("load");
    engine.set_track_playing(0, true).expect("play the lane");
    engine.set_playing(true);
    sleep(Duration::from_millis(300));
    let before = running_lane(&mut engine);

    let missing = engine.switch_output(&EngineConfig {
        device: Some("pipewire:no_such_sink".to_owned()),
        buffer_frames: None,
    });
    assert!(missing.is_err());
    assert!(!engine.is_streaming());
    // Parked, not lost: the lane is still loaded and the next switch picks it up.
    let warnings = engine
        .switch_output(&EngineConfig::default())
        .expect("reopen the default");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(engine.is_streaming());
    assert!(running_lane(&mut engine) >= before);
}
