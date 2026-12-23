//! Output devices: what can be listed, how one is found again, and a monitor that reports changes.
//!
//! A device is identified by cpal's [`cpal::DeviceId`] in its string form (`"<host>:<id>"`), never
//! by its display name. On PipeWire the id part is the node name
//! (`pipewire:alsa_output.usb-…analog-stereo`), which survives reboots and replugging — the same
//! key Easy Effects stores for its output device. Names are only labels: they are not unique, and
//! a node without a description is reported as `"unknown"`.
//!
//! What cpal lists as an output on PipeWire is every node that can take audio: the real sinks
//! (exposed as duplex), but also its own `sink_default`/`output_default` aliases and every other
//! application's playback stream. Only sinks are places a mix can go, so the list is filtered here,
//! and "follow the system default" is a separate choice rather than an entry in it.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait};
use serde::{Deserialize, Serialize};

use crate::engine::EngineError;

/// One device a mix can be sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDevice {
    /// Stable id, `"<host>:<device>"`. This is what is stored and passed back to select it.
    pub id: String,
    /// The backend's description, e.g. "Sharkoon Gaming DAC Pro S Analog Stereo".
    pub name: String,
    /// `name`, plus " (2)", " (3)" … when several devices share it, so a picker can tell them apart.
    pub label: String,
}

/// The devices available right now, and which of them the system default currently points to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDevices {
    pub devices: Vec<OutputDevice>,
    /// Id of the device the system default resolves to, when the backend can say. PipeWire's
    /// default is an alias, so this is only known while the [`DeviceMonitor`] watches the graph.
    pub default_id: Option<String>,
}

impl OutputDevices {
    pub fn contains(&self, id: &str) -> bool {
        self.devices.iter().any(|device| device.id == id)
    }

    pub fn get(&self, id: &str) -> Option<&OutputDevice> {
        self.devices.iter().find(|device| device.id == id)
    }
}

/// A device the user chose. The name is kept with the id so a device that is unplugged can still
/// be shown by name ("… (not connected)") while the mix waits for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedOutput {
    pub id: String,
    pub name: String,
}

/// The output side as the window and agents see it: what is connected, what was chosen, and
/// where the mix is actually playing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputStatus {
    pub devices: Vec<OutputDevice>,
    /// The device the system default currently resolves to, when known.
    pub default_id: Option<String>,
    /// The chosen device, or `None` to follow the system default.
    pub pinned: Option<PinnedOutput>,
    /// Whether the chosen device is connected. While it is not, the mix plays on the default.
    pub pinned_connected: bool,
    /// What the stream is open on: a device id, or `None` for the system default. `None` too
    /// when no stream is open; `streaming` tells the two apart.
    pub active: Option<String>,
    pub streaming: bool,
}

/// What cpal reports about one device, before filtering.
#[derive(Debug, Clone)]
struct RawDevice {
    id: String,
    name: String,
    input: bool,
    output: bool,
}

/// Ids of cpal's synthetic PipeWire defaults. They follow the default sink, which is what the
/// "System default" choice already does, so they are never listed as devices of their own.
const PIPEWIRE_ALIASES: &[&str] = &[
    "pipewire:sink_default",
    "pipewire:output_default",
    "pipewire:input_default",
];

/// The output devices of the default host.
pub fn list_output_devices() -> Result<OutputDevices, EngineError> {
    read(None)
}

fn is_pipewire(host: cpal::HostId) -> bool {
    host.name().eq_ignore_ascii_case("pipewire")
}

/// Filter cpal's raw list down to places a mix can go, without duplicates, labelled.
///
/// On PipeWire a sink is reported as duplex (it can also be captured), while application streams
/// are output-only; `sinks`, when the graph watcher supplies it, narrows that further to the nodes
/// whose media class is exactly a sink, which drops PipeWire's internal sinks too.
fn tidy(raw: Vec<RawDevice>, pipewire: bool, sinks: Option<&[String]>) -> Vec<OutputDevice> {
    let mut devices: Vec<OutputDevice> = Vec::new();
    for device in raw {
        if !device.output || devices.iter().any(|seen| seen.id == device.id) {
            continue;
        }
        if pipewire {
            if PIPEWIRE_ALIASES.contains(&device.id.as_str()) || !device.input {
                continue;
            }
            if let Some(sinks) = sinks {
                let node = device.id.strip_prefix("pipewire:").unwrap_or(&device.id);
                if !sinks.iter().any(|sink| sink == node) {
                    continue;
                }
            }
        }
        devices.push(OutputDevice {
            label: device.name.clone(),
            id: device.id,
            name: device.name,
        });
    }

    // Number the second and later devices that share a name, in list order.
    let mut totals: HashMap<String, usize> = HashMap::new();
    for device in &devices {
        *totals.entry(device.name.clone()).or_default() += 1;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for device in &mut devices {
        if totals[&device.name] > 1 {
            let count = seen.entry(device.name.clone()).or_default();
            *count += 1;
            if *count > 1 {
                device.label = format!("{} ({count})", device.name);
            }
        }
    }
    devices
}

/// Find the device to open. `None` is the system default. `Some` is an id from
/// [`list_output_devices`]; for older callers (the CLI's `--device`, presets of the past) a
/// display name is accepted too and matched against the descriptions.
pub(crate) fn open_device(spec: Option<&str>) -> Result<cpal::Device, EngineError> {
    let host = cpal::default_host();
    let Some(spec) = spec else {
        return host
            .default_output_device()
            .ok_or(EngineError::NoOutputDevice);
    };
    if let Ok(id) = spec.parse::<cpal::DeviceId>() {
        // An id that is not there is not there; it must never fall through to a name match.
        return host
            .device_by_id(&id)
            .ok_or_else(|| EngineError::DeviceNotFound(spec.to_owned()));
    }
    // A display name (the CLI, older callers). Only real outputs qualify: on PipeWire not the
    // default aliases and not another app's stream, many of which are all called "unknown".
    let pipewire = is_pipewire(host.id());
    host.output_devices()?
        .find(|device| {
            let is_sink = !pipewire
                || (device.supports_input()
                    && device
                        .id()
                        .is_ok_and(|id| !PIPEWIRE_ALIASES.contains(&id.to_string().as_str())));
            is_sink
                && device
                    .description()
                    .is_ok_and(|description| description.name() == spec)
        })
        .ok_or_else(|| EngineError::DeviceNotFound(spec.to_owned()))
}

/// How often the list is re-read when nothing pushes changes (no PipeWire, or its watcher died).
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// With the PipeWire watcher running, a slow re-read only guards against a missed event.
const WATCHED_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How long to wait before trying to attach the graph watcher again after it went away. Long enough
/// that a restarting sound server is not hammered, short enough that the next change is followed.
const WATCHER_RETRY: Duration = Duration::from_secs(30);
/// Quiet time before acting on a burst of graph events. Plugging in a USB DAC or switching a
/// Bluetooth profile emits several adds and removes within a few hundred milliseconds.
const DEBOUNCE: Duration = Duration::from_millis(300);

/// Reports the output device list whenever it changes.
///
/// On PipeWire a watcher thread follows the graph (sinks appearing and disappearing, and the
/// `default.audio.sink` setting), the same signals Easy Effects listens to. Everywhere else, and
/// whenever the watcher cannot connect, the list is polled. Either way the callback sees one
/// debounced [`OutputDevices`] per real change. The monitor runs for the life of the process.
pub struct DeviceMonitor {
    _worker: std::thread::JoinHandle<()>,
}

impl DeviceMonitor {
    pub fn spawn<F>(mut on_change: F) -> std::io::Result<Self>
    where
        F: FnMut(OutputDevices) + Send + 'static,
    {
        let worker = std::thread::Builder::new()
            .name("ambientweaver-devices".to_owned())
            .spawn(move || {
                let (graph_tx, graph_rx) = mpsc::channel::<Graph>();
                // The sender is kept: a sound server that restarts kills the watcher, and the
                // monitor re-attaches to the same channel below.
                let mut watching = watch::spawn(graph_tx.clone());
                let mut graph: Option<Graph> = None;
                let mut last: Option<OutputDevices> = None;
                // A watcher that never attached (PipeWire still coming up at login) gets retried on
                // the same schedule as one that later went away — otherwise the first failure means
                // polling at 2 s for the rest of the process.
                let mut retry_at: Option<Instant> =
                    (!watching).then(|| Instant::now() + WATCHER_RETRY);

                // The watcher's first picture of the graph (sinks and default) arrives as a burst
                // right after it connects; wait for it so the first report is already complete.
                if watching {
                    while let Ok(update) = graph_rx.recv_timeout(DEBOUNCE) {
                        graph = Some(update);
                    }
                }

                loop {
                    let snapshot = read(graph.as_ref()).ok();
                    if let Some(snapshot) = snapshot
                        && last.as_ref() != Some(&snapshot)
                    {
                        on_change(snapshot.clone());
                        last = Some(snapshot);
                    }

                    if !watching {
                        // Polling covers the gap; the retry is what makes it a gap rather than the
                        // rest of the session (restarting PipeWire is a normal thing to do).
                        if retry_at.is_some_and(|at| Instant::now() >= at) {
                            retry_at = None;
                            if watch::spawn(graph_tx.clone()) {
                                watching = true;
                                eprintln!("ambientweaver-audio: device watcher re-attached");
                            } else {
                                retry_at = Some(Instant::now() + WATCHER_RETRY);
                            }
                        }
                        std::thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                    match graph_rx.recv_timeout(WATCHED_POLL_INTERVAL) {
                        Ok(update) => {
                            graph = Some(update);
                            // Let the burst settle, keeping only the newest picture of the graph.
                            loop {
                                match graph_rx.recv_timeout(DEBOUNCE) {
                                    Ok(update) => graph = Some(update),
                                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                                        watching = false;
                                        retry_at = Some(Instant::now() + WATCHER_RETRY);
                                        break;
                                    }
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            // The sound server went away or restarted; poll from here on.
                            eprintln!(
                                "ambientweaver-audio: device watcher stopped; polling until it can \
                                 be re-attached"
                            );
                            watching = false;
                            graph = None;
                            retry_at = Some(Instant::now() + WATCHER_RETRY);
                        }
                    }
                }
            })?;
        Ok(Self { _worker: worker })
    }
}

/// What the PipeWire watcher knows: the node names of the real sinks, and the default sink.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Graph {
    sinks: Vec<String>,
    default_sink: Option<String>,
}

/// The current device list, sharpened by the watcher's view of the graph when there is one.
fn read(graph: Option<&Graph>) -> Result<OutputDevices, EngineError> {
    let host = cpal::default_host();
    let pipewire = is_pipewire(host.id());
    let raw: Vec<RawDevice> = host
        .output_devices()?
        .filter_map(|device| {
            let id = device.id().ok()?.to_string();
            let name = device
                .description()
                .map(|description| description.name().to_owned())
                .unwrap_or_else(|_| id.clone());
            Some(RawDevice {
                id,
                name,
                input: device.supports_input(),
                output: device.supports_output(),
            })
        })
        .collect();
    let graph = graph.filter(|_| pipewire);
    let devices = tidy(raw, pipewire, graph.map(|graph| graph.sinks.as_slice()));
    let default_id = match graph {
        // PipeWire's default is an alias; the watcher knows which node it points at.
        Some(graph) => graph
            .default_sink
            .as_ref()
            .map(|node| format!("pipewire:{node}")),
        None if pipewire => None,
        // Elsewhere the default device is a real one and can be matched by id.
        None => host
            .default_output_device()
            .and_then(|device| device.id().ok())
            .map(|id| id.to_string()),
    }
    .filter(|id| devices.iter().any(|device| &device.id == id));
    Ok(OutputDevices {
        devices,
        default_id,
    })
}

/// The PipeWire graph watcher. Compiled only where cpal's PipeWire host is.
#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod watch {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::Duration;

    use pipewire::{
        self as pw, context::ContextRc, core::PW_ID_CORE, main_loop::MainLoopRc,
        metadata::Metadata, types::ObjectType,
    };

    use super::Graph;

    /// Media classes a mix can be sent to. `…/Internal` nodes are PipeWire's own plumbing.
    const SINK_CLASSES: &[&str] = &["Audio/Sink", "Audio/Duplex"];
    const DEFAULT_SINK_KEY: &str = "default.audio.sink";

    /// Start the watcher thread. `false` when PipeWire is not reachable, so the caller polls.
    pub(super) fn spawn(tx: mpsc::Sender<Graph>) -> bool {
        let (ready_tx, ready_rx) = mpsc::channel();
        let started = std::thread::Builder::new()
            .name("ambientweaver-pipewire-watch".to_owned())
            .spawn(move || {
                if let Err(err) = run(tx, &ready_tx) {
                    eprintln!("ambientweaver-audio: PipeWire device watcher unavailable: {err}");
                    let _ = ready_tx.send(false);
                }
            });
        started.is_ok()
            && ready_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or(false)
    }

    #[derive(Default)]
    struct State {
        /// Registry id → node name, for every sink currently in the graph.
        sinks: BTreeMap<u32, String>,
        default_sink: Option<String>,
    }

    impl State {
        fn graph(&self) -> Graph {
            Graph {
                sinks: self.sinks.values().cloned().collect(),
                default_sink: self.default_sink.clone(),
            }
        }
    }

    fn run(tx: mpsc::Sender<Graph>, ready: &mpsc::Sender<bool>) -> Result<(), pw::Error> {
        // `pw::init` runs `pw_init` once per process and never undoes it. That keeps libpipewire
        // initialised for this thread even when cpal's own guard drops its count to zero (between
        // two streams, during a device switch).
        pw::init();
        let mainloop = MainLoopRc::new(None)?;
        let context = ContextRc::new(&mainloop, None)?;
        let core = context.connect_rc(None)?;
        let registry = core.get_registry_rc()?;

        let state = Rc::new(RefCell::new(State::default()));
        // Bound metadata objects and their listeners must outlive the callbacks that created them.
        let bound: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::new(RefCell::new(Vec::new()));

        let notify = {
            let state = Rc::clone(&state);
            let mainloop = mainloop.clone();
            let tx = tx.clone();
            Rc::new(move || {
                let graph = state.borrow().graph();
                if tx.send(graph).is_err() {
                    // Nobody is listening any more.
                    mainloop.quit();
                }
            })
        };

        let _registry_listener = registry
            .add_listener_local()
            .global({
                let state = Rc::clone(&state);
                let registry = registry.clone();
                let bound = Rc::clone(&bound);
                let notify = Rc::clone(&notify);
                move |global| {
                    let Some(props) = global.props else { return };
                    match global.type_ {
                        ObjectType::Node => {
                            let class = props.get("media.class").unwrap_or_default();
                            if !SINK_CLASSES.contains(&class) {
                                return;
                            }
                            let Some(name) = props.get("node.name") else {
                                return;
                            };
                            state.borrow_mut().sinks.insert(global.id, name.to_owned());
                            notify();
                        }
                        ObjectType::Metadata => {
                            if props.get("metadata.name") != Some("default") {
                                return;
                            }
                            let Ok(metadata) = registry.bind::<Metadata, _>(global) else {
                                return;
                            };
                            let listener = metadata
                                .add_listener_local()
                                .property({
                                    let state = Rc::clone(&state);
                                    let notify = Rc::clone(&notify);
                                    move |subject, key, _type, value| {
                                        // The same metadata object carries per-stream entries
                                        // (subject = a stream's node id, e.g. a target picked in
                                        // pavucontrol), cleared with a `None` key whenever that
                                        // stream closes. Only the global ones are about the
                                        // default sink.
                                        if subject != PW_ID_CORE {
                                            return 0;
                                        }
                                        // `None` as the key means every property was cleared.
                                        if key.is_none() || key == Some(DEFAULT_SINK_KEY) {
                                            let sink = value.and_then(sink_name);
                                            let changed = {
                                                let mut state = state.borrow_mut();
                                                let changed = state.default_sink != sink;
                                                state.default_sink = sink;
                                                changed
                                            };
                                            if changed {
                                                notify();
                                            }
                                        }
                                        0
                                    }
                                })
                                .register();
                            let mut bound = bound.borrow_mut();
                            bound.push(Box::new(metadata));
                            bound.push(Box::new(listener));
                        }
                        _ => {}
                    }
                }
            })
            .global_remove({
                let state = Rc::clone(&state);
                let notify = Rc::clone(&notify);
                move |id| {
                    let removed = state.borrow_mut().sinks.remove(&id).is_some();
                    if removed {
                        notify();
                    }
                }
            })
            .register();

        // A core error on the connection itself means the server went away (or restarted). Ending
        // the loop drops the sender, and the monitor falls back to polling.
        let _core_listener = core
            .add_listener_local()
            .error({
                let mainloop = mainloop.clone();
                move |id, _seq, _res, message| {
                    if id == PW_ID_CORE {
                        eprintln!("ambientweaver-audio: PipeWire connection lost: {message}");
                        mainloop.quit();
                    }
                }
            })
            .register();

        let _ = ready.send(true);
        mainloop.run();
        Ok(())
    }

    /// The node name in a `default.audio.sink` value, which is JSON: `{ "name": "<node.name>" }`.
    pub(super) fn sink_name(value: &str) -> Option<String> {
        serde_json::from_str::<serde_json::Value>(value)
            .ok()?
            .get("name")?
            .as_str()
            .map(str::to_owned)
    }
}

/// No PipeWire watcher on this platform: the monitor polls.
#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
mod watch {
    use std::sync::mpsc;

    use super::Graph;

    pub(super) fn spawn(_tx: mpsc::Sender<Graph>) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(id: &str, name: &str, input: bool, output: bool) -> RawDevice {
        RawDevice {
            id: id.to_owned(),
            name: name.to_owned(),
            input,
            output,
        }
    }

    /// What cpal 0.18 reported on a real CachyOS + Easy Effects machine (shortened ids).
    fn pipewire_listing() -> Vec<RawDevice> {
        vec![
            raw("pipewire:sink_default", "default_sink", true, true),
            raw("pipewire:output_default", "default_output", false, true),
            raw("pipewire:easyeffects_sink", "Easy Effects Sink", true, true),
            raw(
                "pipewire:alsa_output.usb-Sharkoon",
                "Sharkoon Gaming DAC Pro S Analog Stereo",
                true,
                true,
            ),
            raw(
                "pipewire:alsa_output.pci-Ryzen",
                "Ryzen HD Audio Controller Pro",
                true,
                true,
            ),
            // Other applications' playback streams: output-only, mostly without a description.
            raw("pipewire:Firefox", "unknown", false, true),
            raw("pipewire:steam", "unknown", false, true),
            raw("pipewire:ambientweaver", "unknown", false, true),
            raw("pipewire:speech-dispatcher", "unknown", false, true),
            // A microphone, which cpal lists as input only.
            raw("pipewire:alsa_input.usb-mic", "USB Mic", true, false),
        ]
    }

    #[test]
    fn pipewire_lists_only_sinks() {
        let devices = tidy(pipewire_listing(), true, None);
        let names: Vec<&str> = devices.iter().map(|device| device.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Easy Effects Sink",
                "Sharkoon Gaming DAC Pro S Analog Stereo",
                "Ryzen HD Audio Controller Pro"
            ]
        );
    }

    #[test]
    fn the_watcher_narrows_the_list_to_real_sinks() {
        let mut listing = pipewire_listing();
        listing.push(raw("pipewire:effect_input.eq", "EQ internal", true, true));
        let sinks = [
            "easyeffects_sink".to_owned(),
            "alsa_output.usb-Sharkoon".to_owned(),
            "alsa_output.pci-Ryzen".to_owned(),
        ];
        let devices = tidy(listing, true, Some(&sinks));
        assert_eq!(devices.len(), 3);
        assert!(devices.iter().all(|device| device.name != "EQ internal"));
    }

    #[test]
    fn duplicate_names_get_numbered_labels_and_keep_their_ids() {
        let devices = tidy(
            vec![
                raw("pipewire:dac-a", "USB DAC", true, true),
                raw("pipewire:dac-b", "USB DAC", true, true),
                raw("pipewire:dac-c", "USB DAC", true, true),
                raw("pipewire:hdmi", "HDMI", true, true),
            ],
            true,
            None,
        );
        let labels: Vec<&str> = devices.iter().map(|device| device.label.as_str()).collect();
        assert_eq!(labels, ["USB DAC", "USB DAC (2)", "USB DAC (3)", "HDMI"]);
        let ids: Vec<&str> = devices.iter().map(|device| device.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "pipewire:dac-a",
                "pipewire:dac-b",
                "pipewire:dac-c",
                "pipewire:hdmi"
            ]
        );
    }

    #[test]
    fn the_same_id_is_listed_once() {
        let devices = tidy(
            vec![
                raw("wasapi:{a}", "Speakers", false, true),
                raw("wasapi:{a}", "Speakers", false, true),
            ],
            false,
            None,
        );
        assert_eq!(devices.len(), 1);
    }

    #[test]
    fn other_hosts_keep_output_only_devices() {
        // WASAPI and ALSA outputs are not duplex; only PipeWire needs the sink filter.
        let devices = tidy(
            vec![
                raw("wasapi:{a}", "Speakers", false, true),
                raw("wasapi:{b}", "Microphone", true, false),
            ],
            false,
            None,
        );
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "Speakers");
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn the_default_sink_name_is_read_from_its_json() {
        assert_eq!(
            watch::sink_name(r#"{ "name": "easyeffects_sink" }"#).as_deref(),
            Some("easyeffects_sink")
        );
        assert_eq!(watch::sink_name("not json"), None);
        assert_eq!(watch::sink_name(r#"{ "other": 1 }"#), None);
    }
}
