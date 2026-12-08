//! Publishing the mix on the system mixer, so another program can take it as a device.
//!
//! Two independent things can be exposed:
//!
//! - **as an output** — a playback device (`ambientweaver_mix`) that the mix plays into instead of
//!   the speakers, so OBS, a DAW or a browser can record or forward it;
//! - **as a microphone** — a capture device (`ambientweaver_mic`) that carries whatever plays in the
//!   first one, so Discord or Kenku FM can select it as an input.
//!
//! Both are PipeWire/PulseAudio modules, created with `pactl` and owned by the app: the microphone
//! is the monitor of the sink, so it needs the sink to exist even when the mix is not playing into
//! it (something else may be). Windows and macOS have no such call — their answer is a virtual
//! cable driver — so there the switches are shown disabled with a hint rather than hidden.
//!
//! The names are the contract with other programs: the modules are `ambientweaver_mix` and
//! `ambientweaver_mic`, described as "ambientWeaver-mix" and "ambientWeaver-microphone" — no space,
//! because `pactl` drops everything after one. A module left behind by a crash is adopted by name on
//! the next start rather than duplicated.

use std::process::Command;

use serde::Serialize;

/// The sink module's node name, as `pactl` and PipeWire report it.
const SINK_NAME: &str = "ambientweaver_mix";
/// The capture node's name.
const SOURCE_NAME: &str = "ambientweaver_mic";
/// What a person sees in their mixer and picks in other programs.
///
/// Hyphenated because `pactl` parses a `*_properties` list on whitespace and does **not** honour
/// quotes or backslash escapes there: `device.description=ambientWeaver mix` arrives as "ambientWeaver"
/// and the rest is dropped. Verified against pactl 15 on PipeWire; a space is simply not available.
pub const SINK_LABEL: &str = "ambientWeaver-mix";
pub const SOURCE_LABEL: &str = "ambientWeaver-microphone";
/// 48 kHz: the rate the engine and every other stage of a stream runs at. Asking for anything else
/// would put a resampler between the mix and the listener.
const RATE: u32 = 48_000;

/// Which of the two devices a switch means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Exposed {
    Output,
    Microphone,
}

/// A microphone the mix can be combined with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Microphone {
    /// The sound server's node name — stable across replugs, and what `pactl` is given.
    pub name: String,
    /// What a person reads, e.g. "Ryzen HD Audio Controller Digital Microphone".
    pub label: String,
    /// The sound server's default input, which is where the picker starts.
    pub default: bool,
}

/// What the window needs to draw the two switches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExposeStatus {
    /// False where the platform cannot do this at all, or no sound server answers.
    pub available: bool,
    /// Why not, in one sentence the window shows as the tooltip of a disabled switch.
    pub reason: Option<String>,
    /// The mix is playing into the virtual device.
    pub output: bool,
    /// The virtual microphone exists.
    pub microphone: bool,
    /// The name to pick in the other program, once the microphone is exposed.
    pub source: Option<String>,
    /// Every real microphone, so the window can offer them. Empty while the switch is off.
    pub microphones: Vec<Microphone>,
    /// The microphone currently played into the virtual device (its node name), if any.
    pub mixed: Option<String>,
}

impl ExposeStatus {
    /// The platform answer on a system that cannot do this, and the advice that replaces it.
    pub fn unsupported(reason: &str) -> Self {
        Self {
            available: false,
            reason: Some(reason.to_owned()),
            ..Self::default()
        }
    }
}

/// Whether this build can expose devices at all, and if not, why.
///
/// Compile-time for the platform (the call is a `pactl` one, which only Linux has) and runtime for
/// the sound server: PipeWire's PulseAudio layer is what `pactl` talks to, and a bare-ALSA session
/// has none. The answer is asked once, because it costs a subprocess.
pub fn probe() -> ExposeStatus {
    if !cfg!(target_os = "linux") {
        return ExposeStatus::unsupported(
            "Linux only — on Windows use a virtual cable such as VB-Cable for the same thing",
        );
    }
    if pactl(&["info"]).is_err() {
        return ExposeStatus::unsupported(
            "no PipeWire or PulseAudio server is running, which is what publishes the devices",
        );
    }
    ExposeStatus {
        available: true,
        ..ExposeStatus::default()
    }
}

/// What is exposed right now, read from the sound server.
pub fn status(probe: &ExposeStatus) -> ExposeStatus {
    if !probe.available {
        return probe.clone();
    }
    let Ok(listing) = pactl(&["list", "short", "modules"]) else {
        return ExposeStatus::unsupported("the sound server stopped answering");
    };
    let microphone = module_id(&listing, "module-remap-source", SOURCE_NAME).is_some();
    ExposeStatus {
        available: true,
        reason: None,
        // The sink alone does not mean the mix is playing into it; the caller knows that part.
        output: false,
        microphone,
        source: microphone.then(|| SOURCE_LABEL.to_owned()),
        // Only worth a subprocess while there is something to pick for.
        microphones: if microphone {
            microphones().unwrap_or_default()
        } else {
            Vec::new()
        },
        mixed: mixed_source(),
    }
}

/// Every real microphone: hardware capture devices, without monitors and without our own device.
///
/// A monitor is a sink's own loopback — feeding one back in is the howling case — and
/// `alsa_output.….monitor` is what one looks like in the listing.
pub fn microphones() -> Result<Vec<Microphone>, String> {
    let listing = pactl(&["list", "sources"])?;
    let default = pactl(&["info"])?
        .lines()
        .find_map(|line| {
            line.strip_prefix("Default Source:")
                .map(str::trim)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    Ok(parse_sources(&listing, &default))
}

/// The microphones in a `pactl list sources` listing, skipping monitors and our own device.
fn parse_sources(listing: &str, default: &str) -> Vec<Microphone> {
    let mut found: Vec<Microphone> = Vec::new();
    let mut name: Option<String> = None;
    let mut label: Option<String> = None;
    let mut monitor = false;
    // A block ends at the next `Source #`, and also at the end of the listing.
    let mut flush = |name: &mut Option<String>, label: &mut Option<String>, monitor: &mut bool| {
        if let Some(name) = name.take() {
            let is_monitor = *monitor || name.ends_with(".monitor");
            if !is_monitor && name != SOURCE_NAME {
                found.push(Microphone {
                    default: name == default,
                    label: label.take().unwrap_or_else(|| name.clone()),
                    name,
                });
            }
        }
        *label = None;
        *monitor = false;
    };
    for line in listing.lines() {
        let line = line.trim_start();
        if line.starts_with("Source #") {
            flush(&mut name, &mut label, &mut monitor);
            continue;
        }
        if let Some(rest) = line.strip_prefix("Name:") {
            name = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("Description:") {
            label = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("Monitor of Sink:") {
            // `n/a` is what a hardware source prints; anything else is a monitor.
            monitor = rest.trim() != "n/a";
        }
    }
    flush(&mut name, &mut label, &mut monitor);
    found
}

/// The microphone currently played into the virtual device, from its loopback module.
pub fn mixed_source() -> Option<String> {
    let listing = pactl(&["list", "short", "modules"]).ok()?;
    let line = listing.lines().find(|line| {
        let fields: Vec<&str> = line.split('\t').collect();
        fields.len() >= 3
            && fields[1] == "module-loopback"
            && fields[2].contains(&format!("sink={SINK_NAME}"))
    })?;
    let args = line.split('\t').nth(2)?;
    args.split_whitespace()
        .find_map(|pair| pair.strip_prefix("source=").map(str::to_owned))
}

/// Play `name` into the virtual device, or stop playing anything into it.
///
/// One loopback, replaced when the choice changes: two would double the voice, and the old one
/// would keep a microphone open that the user believes they switched away from.
pub fn set_mix_source(name: Option<&str>) -> Result<(), String> {
    ensure_sink()?;
    let listing = pactl(&["list", "short", "modules"])?;
    for line in listing.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() >= 3
            && fields[1] == "module-loopback"
            && fields[2].contains(&format!("sink={SINK_NAME}"))
        {
            pactl(&["unload-module", fields[0].trim()])?;
        }
    }
    let Some(name) = name else {
        return Ok(());
    };
    pactl(&[
        "load-module",
        "module-loopback",
        &format!("source={name}"),
        &format!("sink={SINK_NAME}"),
        "latency_msec=20",
    ])?;
    Ok(())
}

/// Whether the sink module exists. Separated from [`status`] because the caller asks about the
/// output switch differently: the module can exist while the mix plays elsewhere.
pub fn sink_exists() -> bool {
    pactl(&["list", "short", "modules"])
        .map(|listing| module_id(&listing, "module-null-sink", SINK_NAME).is_some())
        .unwrap_or(false)
}

/// Create the sink if it is missing, and return its device id for the engine.
///
/// The id comes from the engine's own device list rather than being built by hand: the backend
/// decides whether a sink is `pipewire:ambientweaver_mix` or `pulse:ambientweaver_mix`.
pub fn ensure_sink() -> Result<String, String> {
    let listing = pactl(&["list", "short", "modules"])?;
    if module_id(&listing, "module-null-sink", SINK_NAME).is_none() {
        pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SINK_NAME}"),
            &format!("sink_properties=device.description={SINK_LABEL}"),
            &format!("rate={RATE}"),
        ])?;
    }
    device_id(SINK_LABEL).ok_or_else(|| {
        format!("{SINK_LABEL} was created but the audio backend does not list it yet; try again")
    })
}

/// Create the capture device if it is missing. The sink must exist first.
pub fn ensure_microphone() -> Result<(), String> {
    ensure_sink()?;
    let listing = pactl(&["list", "short", "modules"])?;
    if module_id(&listing, "module-remap-source", SOURCE_NAME).is_some() {
        return Ok(());
    }
    pactl(&[
        "load-module",
        "module-remap-source",
        &format!("master={SINK_NAME}.monitor"),
        &format!("source_name={SOURCE_NAME}"),
        &format!("source_properties=device.description={SOURCE_LABEL}"),
        &format!("rate={RATE}"),
    ])?;
    Ok(())
}

/// Remove the capture device, then the sink when nothing else needs it.
///
/// The microphone goes first: it is a remap *of* the sink's monitor, and unloading the master out
/// from under it leaves a broken source behind.
pub fn remove(microphone: bool, sink: bool) -> Result<(), String> {
    let listing = pactl(&["list", "short", "modules"])?;
    if microphone && let Some(id) = module_id(&listing, "module-remap-source", SOURCE_NAME) {
        pactl(&["unload-module", &id.to_string()])?;
    }
    if sink && let Some(id) = module_id(&listing, "module-null-sink", SINK_NAME) {
        pactl(&["unload-module", &id.to_string()])?;
    }
    Ok(())
}

/// The engine's id for the device labelled `label`, as the backend names it.
fn device_id(label: &str) -> Option<String> {
    ambientweaver_audio::list_output_devices()
        .ok()?
        .devices
        .into_iter()
        .find(|device| device.label.eq_ignore_ascii_case(label) || device.id.ends_with(SINK_NAME))
        .map(|device| device.id)
}

/// One `pactl` call: its stdout, or the reason it failed.
fn pactl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("pactl")
        .args(args)
        .output()
        .map_err(|err| format!("pactl {}: {err}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "pactl {} failed: {}",
            args.join(" "),
            stderr.trim().lines().next().unwrap_or("no message")
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The id of the module of `kind` whose arguments mention `needle`, from `pactl list short modules`.
///
/// A short listing is three tab-separated columns (id, module name, arguments) with a trailing tab;
/// the arguments are what identify *our* module rather than somebody else's null sink. Long listings
/// wrap the arguments over several lines, which is why this only ever reads the short form.
fn module_id(listing: &str, kind: &str, needle: &str) -> Option<u32> {
    listing.lines().find_map(|line| {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 3 || fields[1] != kind || !fields[2].contains(needle) {
            return None;
        }
        fields[0].trim().parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exactly the shape `pactl list short modules` prints: three columns and a trailing tab.
    const LISTING: &str = "\
536870916\tmodule-null-sink\tsink_name=ambientweaver_mix sink_properties=device.description=ambientWeaver mix rate=48000\t
536870917\tmodule-remap-source\tmaster=ambientweaver_mix.monitor source_name=ambientweaver_mic source_properties=device.description=ambientWeaver microphone\t
536870918\tmodule-null-sink\tsink_name=someone_elses rate=44100\t
";
    // A wrapped entry: long arguments are printed as several lines, and no field of it is ours.
    const WRAPPED: &str = "1\tlibpipewire-module-rt\t{\n            nice.level = -11\n        }\t";

    #[test]
    fn our_modules_are_found_by_name_and_their_id_read() {
        assert_eq!(
            module_id(LISTING, "module-null-sink", SINK_NAME),
            Some(536_870_916)
        );
        assert_eq!(
            module_id(LISTING, "module-remap-source", SOURCE_NAME),
            Some(536_870_917)
        );
    }

    #[test]
    fn another_programs_sink_is_never_mistaken_for_ours() {
        // Someone else's null sink is a different module even though the kind matches: the
        // arguments are what say whose it is, which is why they are checked.
        assert_eq!(
            module_id(LISTING, "module-null-sink", "someone_elses"),
            Some(536_870_918)
        );
        assert_eq!(module_id(LISTING, "module-null-sink", "not_there"), None);
        // A missing module is None, not a panic on an empty or truncated listing.
        assert_eq!(module_id("", "module-null-sink", SINK_NAME), None);
        assert_eq!(
            module_id("7\tmodule-null-sink\n", "module-null-sink", SINK_NAME),
            None
        );
        // Control modules come first in the listing and their arguments are `{ … }` blocks.
        assert_eq!(module_id(WRAPPED, "module-null-sink", SINK_NAME), None);
        assert_eq!(
            module_id(WRAPPED, "libpipewire-module-rt", "nice.level"),
            None
        );
    }

    /// What `pactl list sources` prints on a laptop with one mic, its monitor and our own device.
    const SOURCES: &str = "\
Source #52
\tState: SUSPENDED
\tName: alsa_output.pci-0000_07_00.6.HiFi__Speaker__sink.monitor
\tDescription: Monitor of Ryzen HD Audio Controller Speaker
\tMonitor of Sink: alsa_output.pci-0000_07_00.6.HiFi__Speaker__sink
Source #54
\tState: SUSPENDED
\tName: alsa_input.pci-0000_07_00.6.HiFi__Mic1__source
\tDescription: Ryzen HD Audio Controller Digital Microphone
\tMonitor of Sink: n/a
Source #60
\tState: IDLE
\tName: ambientweaver_mic
\tDescription: ambientWeaver-microphone
\tMonitor of Sink: n/a
";

    #[test]
    fn the_picker_lists_real_microphones_only() {
        let found = parse_sources(SOURCES, "alsa_input.pci-0000_07_00.6.HiFi__Mic1__source");
        // The monitor is a sink's loopback (feeding it back in would howl) and our own device would
        // be a loop, so only hardware is offered.
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].name,
            "alsa_input.pci-0000_07_00.6.HiFi__Mic1__source"
        );
        assert_eq!(
            found[0].label,
            "Ryzen HD Audio Controller Digital Microphone"
        );
        assert!(
            found[0].default,
            "the sound server's default input is marked"
        );
    }

    #[test]
    fn a_monitor_is_recognised_even_without_the_name_suffix() {
        // Some servers name a monitor differently; the "Monitor of Sink" line is the honest test.
        let listing = "\
Source #7
\tName: loopback.capture
\tDescription: Something
\tMonitor of Sink: alsa_output.builtin
";
        assert!(parse_sources(listing, "").is_empty());
        // An empty listing is an empty picker, not a panic.
        assert!(parse_sources("", "").is_empty());
    }

    #[test]
    fn a_system_that_cannot_do_this_says_what_to_do_instead() {
        let windows = ExposeStatus::unsupported("Linux only — use VB-Cable");
        assert!(!windows.available);
        assert!(
            windows
                .reason
                .is_some_and(|reason| reason.contains("VB-Cable"))
        );
        // The switches stay false, so a window that draws them anyway shows them off.
        assert!(!windows.output && !windows.microphone && windows.source.is_none());
    }

    #[test]
    fn this_build_reports_a_usable_answer() {
        // Whatever the machine running the tests is, the probe answers one way or the other and
        // *says why* when it cannot — the window has nothing to decide on its own.
        let probe = probe();
        if probe.available {
            assert!(probe.reason.is_none());
        } else {
            assert!(
                probe.reason.is_some(),
                "an unavailable system needs a reason"
            );
        }
    }
}
