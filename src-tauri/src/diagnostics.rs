//! What a bug report needs, in one place.
//!
//! Everything here is already printed to stderr at startup, which a beta tester never sees. The
//! window's diagnostics panel shows the same facts and offers to copy them, so a report can start
//! with the build, the device, the error count and the environment instead of a round of questions.
//!
//! The **text** is assembled here rather than in the window: one place decides what a report looks
//! like, it can be tested without a webview, and the panel is then a `<pre>` and a copy button.

use serde::Serialize;

/// One setting or path, with `(unset)` rather than an empty string: a report should say which values
/// came from the environment and which are defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Setting {
    pub name: String,
    pub value: String,
}

impl Setting {
    /// A setting as the report shows it. `None` means the environment did not set it.
    pub fn of(name: &str, value: Option<String>) -> Self {
        Self {
            name: name.to_owned(),
            value: value.unwrap_or_else(|| "(unset)".to_owned()),
        }
    }
}

/// Everything the panel shows and the copy button copies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostics {
    pub version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    /// The C library this binary is running against, where that can be asked (`glibc` on Linux).
    pub glibc: Option<String>,
    /// The output device the stream is open on, as the header shows it.
    pub device: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub buffer_frames: Option<String>,
    pub stream_errors: u64,
    /// The MCP listener in one sentence, the same one `audio_status` carries.
    pub mcp: String,
    /// `AMBIENTWEAVER_*` as resolved, so a tester's environment is visible without asking.
    pub env: Vec<Setting>,
    /// Where the app keeps things.
    pub paths: Vec<Setting>,
    /// The same facts as text — filled by [`Diagnostics::into_report`], so the panel and the
    /// clipboard cannot drift from each other or from the lines the tests check.
    pub text: String,
}

impl Diagnostics {
    /// The panel's text, line by line. Pure: the caller has already gathered the values.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "ambientWeaver {} ({}/{}{})",
            self.version,
            self.os,
            self.arch,
            self.glibc
                .as_ref()
                .map(|version| format!(", glibc {version}"))
                .unwrap_or_default()
        )];
        match (&self.device, self.sample_rate, self.channels) {
            (Some(device), Some(rate), Some(channels)) => lines.push(format!(
                "device      {device} · {rate} Hz · {channels} ch · {}",
                self.buffer_frames.as_deref().unwrap_or("device default")
            )),
            _ => lines.push("device      none open".to_owned()),
        }
        lines.push(format!(
            "errors      {} stream error{}",
            self.stream_errors,
            if self.stream_errors == 1 { "" } else { "s" }
        ));
        lines.push(format!("mcp         {}", self.mcp));
        for setting in &self.env {
            lines.push(format!("env         {}={}", setting.name, setting.value));
        }
        for path in &self.paths {
            lines.push(format!("path        {}={}", path.name, path.value));
        }
        lines
    }

    /// The whole report as the copy button puts it on the clipboard.
    pub fn report(&self) -> String {
        self.lines().join("\n")
    }

    /// Fill in [`Diagnostics::text`] and hand the snapshot back, ready for the window.
    pub fn into_report(mut self) -> Self {
        self.text = self.report();
        self
    }
}

/// The running C library's version, on the only platform where that question has one answer.
///
/// `gnu_get_libc_version` returns a pointer to a static NUL-terminated string; it cannot fail in a
/// way that matters here, and a non-glibc build simply has no answer to give.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn glibc_version() -> Option<String> {
    unsafe extern "C" {
        fn gnu_get_libc_version() -> *const std::os::raw::c_char;
    }
    // SAFETY: the symbol is part of glibc, returns a static string, and is only compiled in when
    // the target actually links glibc.
    let pointer = unsafe { gnu_get_libc_version() };
    if pointer.is_null() {
        return None;
    }
    Some(
        unsafe { std::ffi::CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn glibc_version() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete() -> Diagnostics {
        Diagnostics {
            version: "0.9.1",
            os: "linux",
            arch: "x86_64",
            glibc: Some("2.39".to_owned()),
            device: Some("Ryzen HD Audio".to_owned()),
            sample_rate: Some(48_000),
            channels: Some(2),
            buffer_frames: Some("512 frames".to_owned()),
            stream_errors: 0,
            mcp: "listening on /run/user/1000/ambientweaver-mcp-1000.sock".to_owned(),
            env: vec![Setting::of("AMBIENTWEAVER_MCP", None)],
            paths: vec![Setting::of(
                "settings",
                Some("/home/x/.local/share/x".to_owned()),
            )],
            text: String::new(),
        }
    }

    #[test]
    fn a_report_names_the_build_the_device_and_the_environment() {
        let report = complete().report();
        assert!(
            report.starts_with("ambientWeaver 0.9.1 (linux/x86_64, glibc 2.39)"),
            "{report}"
        );
        assert!(
            report.contains("Ryzen HD Audio · 48000 Hz · 2 ch · 512 frames"),
            "{report}"
        );
        assert!(report.contains("errors      0 stream errors"), "{report}");
        assert!(report.contains("mcp         listening on"), "{report}");
        // An unset variable says so rather than looking like an empty value.
        assert!(report.contains("AMBIENTWEAVER_MCP=(unset)"), "{report}");
        assert!(report.contains("path        settings=/home/x"), "{report}");
    }

    #[test]
    fn the_window_gets_the_same_text_the_tests_read() {
        // One formatter: what the panel renders, what the copy button copies, and what the lines
        // above check are the same string.
        let snapshot = complete().into_report();
        assert_eq!(snapshot.text, snapshot.report());
        assert_eq!(snapshot.text.lines().count(), snapshot.lines().len());
    }

    #[test]
    fn a_session_with_no_device_still_reports_something_useful() {
        let mut quiet = complete();
        quiet.device = None;
        quiet.sample_rate = None;
        quiet.channels = None;
        quiet.stream_errors = 3;
        let report = quiet.report();
        assert!(report.contains("device      none open"), "{report}");
        assert!(report.contains("errors      3 stream errors"), "{report}");
        // …and a build with no libc answer simply leaves that part out.
        quiet.glibc = None;
        assert!(
            quiet
                .report()
                .starts_with("ambientWeaver 0.9.1 (linux/x86_64)")
        );
    }

    #[test]
    fn this_binary_knows_its_c_library_or_honestly_does_not() {
        // On glibc it must answer with something version-shaped; elsewhere it must not invent one.
        if cfg!(all(target_os = "linux", target_env = "gnu")) {
            let version = glibc_version().expect("glibc answers");
            assert!(version.contains('.'), "{version}");
        } else {
            assert!(glibc_version().is_none());
        }
    }
}
