//! Restricting which files an agent may pull into the mixer.
//!
//! The plan's risk table asks for exactly this: an MCP client must not be able to make the app
//! read arbitrary paths. Every path is canonicalised first, so `..` segments and symlinks
//! cannot escape an allowed root.

use std::path::{Path, PathBuf};

/// A set of directory roots a tool may load audio from.
#[derive(Debug, Clone, Default)]
pub struct PathPolicy {
    roots: Vec<PathBuf>,
}

impl PathPolicy {
    /// Policy that rejects every path. Useful for a locked-down server.
    pub fn deny_all() -> Self {
        Self { roots: Vec::new() }
    }

    pub fn from_roots(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut resolved = Vec::new();
        for root in roots {
            if let Ok(canonical) = root.canonicalize() {
                resolved.push(canonical);
            }
        }
        Self { roots: resolved }
    }

    /// Default policy: the user's home directory, widened by `AMBIENTWEAVER_MCP_ROOTS`
    /// (`:`-separated on Unix, `;`-separated on Windows).
    pub fn from_env() -> Self {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            roots.push(PathBuf::from(home));
        }
        if let Some(extra) = std::env::var_os("AMBIENTWEAVER_MCP_ROOTS") {
            roots.extend(std::env::split_paths(&extra));
        }
        if roots.is_empty() {
            // No home and no explicit roots: fall back to the working directory rather than
            // silently allowing everything.
            if let Ok(cwd) = std::env::current_dir() {
                roots.push(cwd);
            }
        }
        Self::from_roots(roots)
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The same rule for a **folder**: canonicalised, a directory, and under an allowed root.
    ///
    /// A playlist is a folder, so `check` (which insists on a file) cannot serve it; the confinement
    /// has to be here, or `set_playlist` would be a way to read any directory on the machine.
    pub fn check_folder(&self, path: &Path) -> Result<PathBuf, String> {
        let canonical = path
            .canonicalize()
            .map_err(|err| format!("cannot resolve {}: {err}", path.display()))?;
        if !canonical.is_dir() {
            return Err(format!("not a folder: {}", canonical.display()));
        }
        if self.roots.iter().any(|root| canonical.starts_with(root)) {
            Ok(canonical)
        } else {
            Err(format!(
                "folder is outside the allowed roots ({}); set AMBIENTWEAVER_MCP_ROOTS to widen \
                 access",
                self.roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    }

    /// Canonicalise `path` and confirm it lives under an allowed root.
    pub fn check(&self, path: &Path) -> Result<PathBuf, String> {
        let canonical = path
            .canonicalize()
            .map_err(|err| format!("cannot resolve {}: {err}", path.display()))?;
        if !canonical.is_file() {
            return Err(format!("not a file: {}", canonical.display()));
        }
        if self.roots.iter().any(|root| canonical.starts_with(root)) {
            Ok(canonical)
        } else {
            Err(format!(
                "path is outside the allowed roots ({}); set AMBIENTWEAVER_MCP_ROOTS to widen access",
                self.roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    }
}

/// Where the app listens for MCP clients.
///
/// Override with `AMBIENTWEAVER_MCP_SOCKET` (useful in sandboxes and custom setups). Otherwise a socket
/// in `XDG_RUNTIME_DIR` (user-private, cleaned up on logout) named after the user, falling back to
/// the temp directory. On Windows the app has no local socket transport yet, so this returns
/// `None` there.
pub fn default_socket_path() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Some(explicit) = std::env::var_os("AMBIENTWEAVER_MCP_SOCKET") {
            return Some(PathBuf::from(explicit));
        }
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        Some(base.join(format!("ambientweaver-mcp-{}.sock", user_id())))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(unix)]
fn user_id() -> u32 {
    // `id -u` is the portable answer and needs no libc dependency.
    if let Some(uid) = std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.trim().parse::<u32>().ok())
    {
        return uid;
    }
    // Linux fallback; 4294967295 means "unset".
    if let Some(uid) = std::fs::read_to_string("/proc/self/loginuid")
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|uid| *uid != u32::MAX && *uid != 0)
    {
        return uid;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of this test's own: tests run in parallel and each removes its own.
    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ambientweaver-paths-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn allows_files_under_a_root_and_rejects_others() {
        let root = temp_dir("allow");
        let inside = root.join("track.wav");
        std::fs::write(&inside, b"x").expect("write test file");
        let policy = PathPolicy::from_roots([root.clone()]);

        let resolved = policy.check(&inside).expect("inside the root");
        assert!(resolved.starts_with(root.canonicalize().unwrap()));

        let outside = std::env::temp_dir().join("ambientweaver-outside.wav");
        std::fs::write(&outside, b"x").expect("write test file");
        let error = policy.check(&outside).expect_err("outside the root");
        assert!(error.contains("outside the allowed roots"), "{error}");
        let _ = std::fs::remove_file(outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_directories_and_missing_paths() {
        let root = temp_dir("reject");
        let policy = PathPolicy::from_roots([root.clone()]);
        assert!(policy.check(&root).is_err(), "a directory is not a track");
        assert!(policy.check(&root.join("missing.wav")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deny_all_rejects_everything() {
        let file = std::env::temp_dir().join("ambientweaver-deny-all.wav");
        std::fs::write(&file, b"x").expect("write test file");
        let error = PathPolicy::deny_all().check(&file).expect_err("denied");
        assert!(error.contains("outside the allowed roots"), "{error}");
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn socket_path_can_be_overridden_for_sandboxes() {
        #[cfg(unix)]
        {
            // SAFETY: this test owns the variable; nothing else in the crate reads it.
            unsafe {
                std::env::set_var("AMBIENTWEAVER_MCP_SOCKET", "/tmp/ambientweaver-custom.sock")
            };
            let path = default_socket_path().expect("override");
            assert_eq!(path, PathBuf::from("/tmp/ambientweaver-custom.sock"));
            unsafe { std::env::remove_var("AMBIENTWEAVER_MCP_SOCKET") };
        }
    }

    #[test]
    fn socket_path_is_available_on_unix() {
        #[cfg(unix)]
        {
            let path = default_socket_path().expect("a socket path on unix");
            assert!(path.to_string_lossy().ends_with(".sock"));
        }
    }
}
