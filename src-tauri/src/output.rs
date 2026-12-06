//! Where the mix goes: the user's choice, kept between runs, against what is connected.
//!
//! The model is Easy Effects': either follow the system default, or pin one device by its stable
//! id. A pinned device that is unplugged is not forgotten: the mix plays on the default meanwhile
//! and moves back as soon as the device reappears. Choosing "System default" again is the reset —
//! it drops the pin and deletes the saved choice, so the app is back to how it started.
//!
//! The saved choice lives in the app's config directory, not in presets: a preset is a mix that
//! should play on anyone's machine, an output device belongs to this one.

use std::path::PathBuf;

use ambientweaver_audio::{OutputDevices, PinnedOutput};
use serde::{Deserialize, Serialize};

/// Overrides the settings directory (tests, portable setups).
const CONFIG_DIR_ENV: &str = "AMBIENTWEAVER_CONFIG_DIR";
/// Same folder Tauri derives from the bundle identifier, so everything the app keeps sits together.
const APP_DIR: &str = "dev.ambientweaver.app";
const SETTINGS_FILE: &str = "settings.json";
const SETTINGS_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    version: u32,
    /// The pinned output device, or absent to follow the system default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<PinnedOutput>,
}

/// `<config dir>/dev.ambientweaver.app/settings.json`, or `None` when the platform gives no
/// config directory (the choice then lasts for the session only).
pub fn settings_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(CONFIG_DIR_ENV) {
        return Some(PathBuf::from(dir).join(SETTINGS_FILE));
    }
    config_dir().map(|dir| dir.join(APP_DIR).join(SETTINGS_FILE))
}

#[cfg(target_os = "linux")]
fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

#[cfg(target_os = "windows")]
fn config_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn config_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
    })
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn config_dir() -> Option<PathBuf> {
    None
}

/// The saved choice. A missing, unreadable or foreign file means "follow the default".
pub fn load_pinned() -> Option<PinnedOutput> {
    let path = settings_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<Settings>(&text) {
        // A file from an older build (or hand-written without a version) is read as it is; the
        // fields it has are the fields it means.
        Ok(settings) if settings.version <= SETTINGS_VERSION => settings.output,
        // A newer one may describe things this build cannot honour. Ignoring the file is a lost
        // pin; guessing at it could point the mix at the wrong device.
        Ok(newer) => {
            eprintln!(
                "ambientWeaver: ignoring settings {}: version {} is newer than {SETTINGS_VERSION}",
                path.display(),
                newer.version
            );
            None
        }
        Err(err) => {
            eprintln!(
                "ambientWeaver: ignoring unreadable settings {}: {err}",
                path.display()
            );
            None
        }
    }
}

/// Save the choice. `None` is the reset: the file is removed, as if the app had never run.
pub fn save_pinned(pinned: Option<&PinnedOutput>) -> Result<(), String> {
    let Some(path) = settings_path() else {
        return Ok(());
    };
    let Some(pinned) = pinned else {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("cannot reset {}: {err}", path.display())),
        };
    };
    let settings = Settings {
        version: SETTINGS_VERSION,
        output: Some(pinned.clone()),
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(&settings).map_err(|err| err.to_string())?;
    // Write then rename, so a crash mid-write never leaves a half file behind.
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, text)
        .and_then(|()| std::fs::rename(&partial, &path))
        .map_err(|err| format!("cannot save {}: {err}", path.display()))
}

/// What the stream should be open on: the pinned device while it is connected, otherwise the
/// system default (`None`). Before the first device report, a pinned device is tried as is.
pub fn target(pinned: Option<&PinnedOutput>, devices: Option<&OutputDevices>) -> Option<String> {
    let pinned = pinned?;
    match devices {
        Some(devices) if !devices.contains(&pinned.id) => None,
        _ => Some(pinned.id.clone()),
    }
}

/// Turn what a caller sent into a device to pin. Accepts an id, or (for agents and older clients)
/// a device's label or name. `None` when nothing connected matches.
pub fn resolve(requested: &str, devices: Option<&OutputDevices>) -> Option<PinnedOutput> {
    let devices = devices?;
    devices
        .devices
        .iter()
        .find(|device| device.id == requested)
        .or_else(|| {
            devices
                .devices
                .iter()
                .find(|device| device.label == requested)
        })
        .or_else(|| {
            devices
                .devices
                .iter()
                .find(|device| device.name == requested)
        })
        .map(|device| PinnedOutput {
            id: device.id.clone(),
            name: device.name.clone(),
        })
}

/// Serialises the tests that point the settings directory somewhere else.
#[cfg(test)]
pub(crate) static TEST_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use ambientweaver_audio::OutputDevice;

    fn device(id: &str, name: &str) -> OutputDevice {
        OutputDevice {
            id: id.to_owned(),
            name: name.to_owned(),
            label: name.to_owned(),
        }
    }

    fn connected(ids: &[(&str, &str)]) -> OutputDevices {
        OutputDevices {
            devices: ids.iter().map(|(id, name)| device(id, name)).collect(),
            default_id: None,
        }
    }

    fn pin(id: &str) -> PinnedOutput {
        PinnedOutput {
            id: id.to_owned(),
            name: "DAC".to_owned(),
        }
    }

    #[test]
    fn following_the_default_never_pins() {
        let devices = connected(&[("pipewire:dac", "DAC")]);
        assert_eq!(target(None, Some(&devices)), None);
        assert_eq!(target(None, None), None);
    }

    #[test]
    fn a_connected_pin_is_used() {
        let devices = connected(&[("pipewire:dac", "DAC"), ("pipewire:hdmi", "HDMI")]);
        assert_eq!(
            target(Some(&pin("pipewire:dac")), Some(&devices)).as_deref(),
            Some("pipewire:dac")
        );
    }

    #[test]
    fn an_unplugged_pin_falls_back_to_the_default_and_returns() {
        let pinned = pin("pipewire:dac");
        let unplugged = connected(&[("pipewire:hdmi", "HDMI")]);
        assert_eq!(target(Some(&pinned), Some(&unplugged)), None);
        let replugged = connected(&[("pipewire:hdmi", "HDMI"), ("pipewire:dac", "DAC")]);
        assert_eq!(
            target(Some(&pinned), Some(&replugged)).as_deref(),
            Some("pipewire:dac")
        );
    }

    #[test]
    fn before_the_first_report_the_pin_is_tried() {
        // At startup the monitor has not reported yet; the saved device is opened directly, and
        // only a failure falls back to the default.
        assert_eq!(
            target(Some(&pin("pipewire:dac")), None).as_deref(),
            Some("pipewire:dac")
        );
    }

    #[test]
    fn requests_resolve_by_id_label_or_name() {
        let mut devices = connected(&[("pipewire:a", "USB DAC"), ("pipewire:b", "USB DAC")]);
        devices.devices[1].label = "USB DAC (2)".to_owned();
        assert_eq!(
            resolve("pipewire:b", Some(&devices)).unwrap().id,
            "pipewire:b"
        );
        assert_eq!(
            resolve("USB DAC (2)", Some(&devices)).unwrap().id,
            "pipewire:b"
        );
        // A bare shared name picks the first, as the picker lists them.
        assert_eq!(resolve("USB DAC", Some(&devices)).unwrap().id, "pipewire:a");
        assert!(resolve("pipewire:gone", Some(&devices)).is_none());
        assert!(resolve("pipewire:a", None).is_none());
    }

    #[test]
    fn a_settings_file_from_a_newer_build_is_ignored_rather_than_guessed_at() {
        // The version field is only worth writing if something reads it: a newer file may describe
        // a shape this build cannot honour, and a lost pin beats a mix on the wrong device.
        let _env = TEST_ENV
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir =
            std::env::temp_dir().join(format!("ambientweaver-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        // SAFETY: every test that touches the variable holds `TEST_ENV`.
        unsafe { std::env::set_var(CONFIG_DIR_ENV, &dir) };

        let newer = dir.join(SETTINGS_FILE);
        std::fs::write(
            &newer,
            r#"{"version": 99, "output": {"id": "pipewire:future", "name": "Future"}}"#,
        )
        .expect("write");
        assert!(load_pinned().is_none(), "a newer version is not read");

        // An older or unversioned file is read as it is: those are fields this build understands.
        std::fs::write(
            &newer,
            r#"{"output": {"id": "pipewire:old", "name": "Old"}}"#,
        )
        .expect("write");
        assert_eq!(
            load_pinned().map(|pinned| pinned.id),
            Some("pipewire:old".to_owned())
        );

        unsafe { std::env::remove_var(CONFIG_DIR_ENV) };
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_choice_survives_a_restart_and_the_reset_removes_it() {
        let _env = TEST_ENV
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir =
            std::env::temp_dir().join(format!("ambientweaver-settings-{}", std::process::id()));
        // SAFETY: every test that touches the variable holds `TEST_ENV`.
        unsafe { std::env::set_var(CONFIG_DIR_ENV, &dir) };

        assert_eq!(load_pinned(), None);
        let pinned = PinnedOutput {
            id: "pipewire:alsa_output.usb-Sharkoon".to_owned(),
            name: "Sharkoon Gaming DAC Pro S Analog Stereo".to_owned(),
        };
        save_pinned(Some(&pinned)).unwrap();
        assert_eq!(load_pinned(), Some(pinned));

        save_pinned(None).unwrap();
        assert!(
            !dir.join(SETTINGS_FILE).exists(),
            "the reset must remove the file"
        );
        assert_eq!(load_pinned(), None);
        // Resetting twice is fine.
        save_pinned(None).unwrap();

        std::fs::write(dir.join(SETTINGS_FILE), "{ not json").unwrap();
        assert_eq!(load_pinned(), None, "a broken file means the default");

        let _ = std::fs::remove_dir_all(&dir);
        unsafe { std::env::remove_var(CONFIG_DIR_ENV) };
    }
}
