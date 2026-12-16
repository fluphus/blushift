//! OS detection + path resolution (Windows known folders / XDG) + IPC endpoint naming.
//!
//! Design constraints:
//! - **Pure `std` and injectable**: every path rule accepts an [`EnvMap`] snapshot, so unit
//!   tests on a Windows host can validate Linux/macOS rules without touching the real env.
//! - **Windows equivalent**: `%LOCALAPPDATA%\Blushift` (data/settings/log root) is preserved.
//! - **Linux safety**: the IPC socket only lives in `$XDG_RUNTIME_DIR` (absolute path) and
//!   never defaults to `/tmp`; when it is missing the caller must degrade explicitly.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Target OS family (only the broad families the project cares about).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsFamily {
    Windows,
    Linux,
    MacOs,
    OtherUnix,
}

impl OsFamily {
    /// Family of the current compilation target.
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::OtherUnix
        }
    }

    /// Executable suffix (`.exe` on Windows, empty elsewhere).
    pub fn exe_suffix(self) -> &'static str {
        match self {
            Self::Windows => ".exe",
            _ => "",
        }
    }

    /// `PATH` list separator.
    pub fn path_list_separator(self) -> char {
        match self {
            Self::Windows => ';',
            _ => ':',
        }
    }

    /// Stable short name (CLI JSON / logs).
    pub fn name(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::MacOs => "macos",
            Self::OtherUnix => "unix",
        }
    }

    /// Whether the platform uses Windows named pipes for IPC.
    pub fn uses_named_pipe(self) -> bool {
        matches!(self, Self::Windows)
    }

    /// Whether the platform uses Unix domain sockets for IPC.
    pub fn uses_unix_socket(self) -> bool {
        !matches!(self, Self::Windows)
    }
}

/// Read-only environment snapshot. Windows folds ASCII variable names, never their values.
#[derive(Debug, Clone, Default)]
pub struct EnvMap {
    vars: BTreeMap<OsString, OsString>,
}

impl EnvMap {
    /// Snapshot the current process environment.
    pub fn from_process() -> Self {
        Self::from_pairs(std::env::vars_os())
    }

    /// Build a snapshot (tests / injection). Later duplicates overwrite earlier ones.
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        let mut vars = BTreeMap::new();
        for (key, value) in pairs {
            let mut key = key.into();
            if cfg!(windows) {
                key.make_ascii_uppercase();
            }
            vars.insert(key, value.into());
        }
        Self { vars }
    }

    /// Raw value (`None` when unset).
    pub fn get(&self, key: &str) -> Option<&OsStr> {
        #[cfg(windows)]
        let key = &key.to_ascii_uppercase();
        self.vars.get(OsStr::new(key)).map(OsString::as_os_str)
    }

    /// String value (`None` for non-UTF-8; use [`EnvMap::get_path`] for paths).
    pub fn get_str(&self, key: &str) -> Option<String> {
        self.get(key)
            .map(|value| value.to_string_lossy().into_owned())
    }

    /// Path value: trims surrounding whitespace; empty counts as unset.
    pub fn get_path(&self, key: &str) -> Option<PathBuf> {
        let value = self.get(key)?;
        let text = value.to_string_lossy();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }
}

/// "Absolute path" under the target OS semantics (**not** the host's `Path::is_absolute`, so
/// Linux rules can be validated on Windows and vice versa).
pub fn is_absolute_for(os: OsFamily, path: &Path) -> bool {
    let text = path.to_string_lossy();
    match os {
        OsFamily::Windows => {
            let bytes = text.as_bytes();
            let drive_absolute = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && (bytes[2] == b'\\' || bytes[2] == b'/');
            drive_absolute || text.starts_with(r"\\")
        }
        _ => text.starts_with('/'),
    }
}

/// Resolved application paths (all absolute; unresolvable roots are `None`, no CWD guesses).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformPaths {
    /// Current OS family (path rules + IPC endpoint).
    pub os: OsFamily,
    /// Current executable directory (base of portable layout `<exe>/data/...`; empty if
    /// unavailable).
    pub exe_dir: PathBuf,
    /// Application data root:
    /// - Windows: `%LOCALAPPDATA%\Blushift`;
    /// - Linux: `$XDG_DATA_HOME/blushift` (default `~/.local/share/blushift`);
    /// - macOS: `~/Library/Application Support/Blushift`.
    pub data_dir: Option<PathBuf>,
    /// Application config root (Linux `XDG_CONFIG_HOME`; Windows same as `data_dir`).
    pub config_dir: Option<PathBuf>,
    /// Application state root (Linux `XDG_STATE_HOME`; Windows same as `data_dir`).
    pub state_dir: Option<PathBuf>,
    /// Application cache root (Linux `XDG_CACHE_HOME`; Windows same as `data_dir`).
    pub cache_dir: Option<PathBuf>,
    /// Private runtime directory (Linux `$XDG_RUNTIME_DIR`; `None` on Windows).
    pub runtime_dir: Option<PathBuf>,
    /// Log directory (Windows `...\Blushift\logs`; Linux `$XDG_STATE_HOME/blushift/logs`).
    pub logs_dir: Option<PathBuf>,
}

impl PlatformPaths {
    /// Resolve from the current process environment.
    pub fn from_process() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        Self::resolve(OsFamily::current(), &EnvMap::from_process(), &exe_dir)
    }

    /// Resolve paths for a given OS family (injectable environment; core cross-platform
    /// entry point).
    pub fn resolve(os: OsFamily, env: &EnvMap, exe_dir: &Path) -> Self {
        match os {
            OsFamily::Windows => Self::resolve_windows(env, exe_dir),
            OsFamily::Linux => Self::resolve_linux(env, exe_dir),
            OsFamily::MacOs => Self::resolve_macos(env, exe_dir),
            OsFamily::OtherUnix => Self::resolve_linux(env, exe_dir),
        }
    }

    fn resolve_windows(env: &EnvMap, exe_dir: &Path) -> Self {
        let local_app_data = env
            .get_path("LOCALAPPDATA")
            .or_else(|| {
                env.get_path("USERPROFILE")
                    .map(|home| home.join("AppData").join("Local"))
            })
            .or_else(|| env.get_path("APPDATA"));
        let root = local_app_data.map(|base| base.join("Blushift"));
        Self {
            os: OsFamily::Windows,
            exe_dir: exe_dir.to_path_buf(),
            data_dir: root.clone(),
            config_dir: root.clone(),
            state_dir: root.clone(),
            cache_dir: root.clone(),
            runtime_dir: None,
            logs_dir: root.map(|root| root.join("logs")),
        }
    }

    fn resolve_linux(env: &EnvMap, exe_dir: &Path) -> Self {
        let home = env.get_path("HOME");
        // XDG requires absolute paths; judge by **target OS** semantics. Relative paths are
        // treated as unset so behaviour never depends on the CWD.
        let xdg = |key: &str| {
            env.get_path(key)
                .filter(|path| is_absolute_for(OsFamily::Linux, path))
        };
        let data_base = xdg("XDG_DATA_HOME")
            .or_else(|| home.as_ref().map(|home| home.join(".local").join("share")));
        let config_base =
            xdg("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|home| home.join(".config")));
        let state_base = xdg("XDG_STATE_HOME")
            .or_else(|| home.as_ref().map(|home| home.join(".local").join("state")));
        let cache_base =
            xdg("XDG_CACHE_HOME").or_else(|| home.as_ref().map(|home| home.join(".cache")));
        let data_dir = data_base.map(|base| base.join("blushift"));
        let config_dir = config_base.map(|base| base.join("blushift"));
        let state_dir = state_base.map(|base| base.join("blushift"));
        let cache_dir = cache_base.map(|base| base.join("blushift"));
        Self {
            os: OsFamily::Linux,
            exe_dir: exe_dir.to_path_buf(),
            logs_dir: state_dir.as_ref().map(|state| state.join("logs")),
            data_dir,
            config_dir,
            state_dir,
            cache_dir,
            // Only absolute paths; **no** `/tmp` fallback (predictable world-writable dirs
            // can be pre-created by other users).
            runtime_dir: xdg("XDG_RUNTIME_DIR"),
        }
    }

    fn resolve_macos(env: &EnvMap, exe_dir: &Path) -> Self {
        let home = env.get_path("HOME");
        let app_support = home.as_ref().map(|home| {
            home.join("Library")
                .join("Application Support")
                .join("Blushift")
        });
        Self {
            os: OsFamily::MacOs,
            exe_dir: exe_dir.to_path_buf(),
            data_dir: app_support.clone(),
            config_dir: app_support.clone(),
            state_dir: app_support,
            cache_dir: home
                .as_ref()
                .map(|home| home.join("Library").join("Caches").join("Blushift")),
            logs_dir: home
                .as_ref()
                .map(|home| home.join("Library").join("Logs").join("Blushift")),
            runtime_dir: None,
        }
    }

    /// User dependency root (`<data_dir>/deps`).
    pub fn deps_dir(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|data| data.join("deps"))
    }

    /// Portable data root `<exe>/data`.
    pub fn portable_data_dir(&self) -> PathBuf {
        self.exe_dir.join("data")
    }

    /// Portable dependency root `<exe>/data/deps`.
    pub fn portable_deps_dir(&self) -> PathBuf {
        self.portable_data_dir().join("deps")
    }

    /// IPC endpoint for mpv/helper:
    /// - Windows: `\\.\pipe\<name>`;
    /// - Linux/macOS: `$XDG_RUNTIME_DIR/blushift-<name>.sock`.
    ///
    /// `name` may only contain `[A-Za-z0-9_-]`, otherwise `None` (prevents path separators
    /// / traversal from entering the socket path).
    pub fn ipc_endpoint(&self, name: &str) -> Option<String> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return None;
        }
        if self.os.uses_named_pipe() {
            return Some(format!(r"\\.\pipe\{name}"));
        }
        let runtime = self.runtime_dir.as_ref()?;
        let path = runtime.join(format!("blushift-{name}.sock"));
        Some(path.to_string_lossy().into_owned())
    }

    /// Degradable variant of [`PlatformPaths::ipc_endpoint`]: on Unix, when
    /// `XDG_RUNTIME_DIR` is missing or relative, fall back to the system temp directory.
    ///
    /// Returns `(endpoint, used_fallback)`; `used_fallback = true` means the 0700 private
    /// directory isolation is lost, so the caller must log one warning (never silent).
    pub fn ipc_endpoint_with_fallback(&self, name: &str) -> Option<(String, bool)> {
        if let Some(endpoint) = self.ipc_endpoint(name) {
            return Some((endpoint, false));
        }
        if self.os.uses_named_pipe() {
            return None;
        }
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return None;
        }
        let path = std::env::temp_dir().join(format!("blushift-{name}.sock"));
        Some((path.to_string_lossy().into_owned(), true))
    }
}

/// Ensure a directory exists (new directories are created with 0700 on Unix; an existing
/// directory is left untouched so user configuration permissions are not changed).
pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::temp_root;
    use super::*;

    /// Path comparisons normalise to `/`: when validating Linux/macOS rules on a Windows
    /// host, `PathBuf::join` uses the host separator but the semantic path is the same.
    fn norm(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    fn assert_path(actual: Option<&PathBuf>, expected: &str) {
        assert_eq!(actual.map(|path| norm(path)), Some(expected.to_string()));
    }

    fn linux_env() -> EnvMap {
        EnvMap::from_pairs([
            ("HOME", "/home/alice"),
            ("XDG_DATA_HOME", "/home/alice/.local/share"),
            ("XDG_CONFIG_HOME", "/home/alice/.config"),
            ("XDG_STATE_HOME", "/home/alice/.local/state"),
            ("XDG_CACHE_HOME", "/home/alice/.cache"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ])
    }

    #[test]
    fn environment_names_follow_host_case_rules_without_changing_values() {
        let env = EnvMap::from_pairs([("Blushift_Flac_Exe", "MiXeD"), ("Path", "Tools")]);
        assert_eq!(env.get("Blushift_Flac_Exe"), Some(OsStr::new("MiXeD")));
        assert_eq!(
            env.get("BLUSHIFT_FLAC_EXE"),
            cfg!(windows).then_some(OsStr::new("MiXeD"))
        );
        assert_eq!(
            env.get("PATH"),
            cfg!(windows).then_some(OsStr::new("Tools"))
        );
    }

    #[test]
    fn os_family_helpers_are_consistent() {
        assert_eq!(OsFamily::Windows.exe_suffix(), ".exe");
        assert_eq!(OsFamily::Linux.exe_suffix(), "");
        assert_eq!(OsFamily::Windows.path_list_separator(), ';');
        assert_eq!(OsFamily::Linux.path_list_separator(), ':');
        assert!(OsFamily::Windows.uses_named_pipe());
        assert!(!OsFamily::Windows.uses_unix_socket());
        assert!(OsFamily::Linux.uses_unix_socket());
        assert!(!OsFamily::current().name().is_empty());
    }

    #[test]
    fn absolute_path_detection_follows_target_os_not_host() {
        assert!(is_absolute_for(
            OsFamily::Linux,
            Path::new("/run/user/1000")
        ));
        assert!(!is_absolute_for(OsFamily::Linux, Path::new("relative/run")));
        assert!(is_absolute_for(
            OsFamily::Windows,
            Path::new(r"C:\Users\bob")
        ));
        assert!(is_absolute_for(
            OsFamily::Windows,
            Path::new(r"\\server\share")
        ));
        assert!(!is_absolute_for(OsFamily::Windows, Path::new(r"C:")));
        assert!(!is_absolute_for(OsFamily::Windows, Path::new("relative")));
    }

    #[test]
    fn linux_xdg_paths_resolve_into_app_subdirs() {
        let paths =
            PlatformPaths::resolve(OsFamily::Linux, &linux_env(), Path::new("/opt/blushift"));
        assert_path(paths.data_dir.as_ref(), "/home/alice/.local/share/blushift");
        assert_path(paths.config_dir.as_ref(), "/home/alice/.config/blushift");
        assert_path(
            paths.state_dir.as_ref(),
            "/home/alice/.local/state/blushift",
        );
        assert_path(paths.cache_dir.as_ref(), "/home/alice/.cache/blushift");
        assert_path(
            paths.logs_dir.as_ref(),
            "/home/alice/.local/state/blushift/logs",
        );
        assert_path(paths.runtime_dir.as_ref(), "/run/user/1000");
        assert_path(
            paths.deps_dir().as_ref(),
            "/home/alice/.local/share/blushift/deps",
        );
        assert_eq!(norm(&paths.portable_deps_dir()), "/opt/blushift/data/deps");
    }

    #[test]
    fn linux_relative_xdg_vars_are_ignored() {
        let env = EnvMap::from_pairs([
            ("HOME", "/home/alice"),
            ("XDG_DATA_HOME", "relative/data"),
            ("XDG_RUNTIME_DIR", "relative/run"),
        ]);
        let paths = PlatformPaths::resolve(OsFamily::Linux, &env, Path::new("/opt/blushift"));
        assert_path(paths.data_dir.as_ref(), "/home/alice/.local/share/blushift");
        assert_eq!(
            paths.runtime_dir, None,
            "relative XDG_RUNTIME_DIR must count as unset"
        );
    }

    #[test]
    fn linux_without_home_has_no_guessed_roots() {
        let paths = PlatformPaths::resolve(
            OsFamily::Linux,
            &EnvMap::default(),
            Path::new("/opt/blushift"),
        );
        assert_eq!(paths.data_dir, None);
        assert_eq!(paths.logs_dir, None);
        assert_eq!(paths.runtime_dir, None);
        assert_eq!(norm(&paths.exe_dir), "/opt/blushift");
    }

    #[test]
    fn windows_paths_are_stable_and_equivalent_to_localappdata() {
        let env = EnvMap::from_pairs([("LOCALAPPDATA", r"C:\Users\bob\AppData\Local")]);
        let paths = PlatformPaths::resolve(
            OsFamily::Windows,
            &env,
            Path::new(r"C:\Program Files\Blushift"),
        );
        assert_path(
            paths.data_dir.as_ref(),
            "C:/Users/bob/AppData/Local/Blushift",
        );
        assert_path(
            paths.logs_dir.as_ref(),
            "C:/Users/bob/AppData/Local/Blushift/logs",
        );
        assert_eq!(paths.config_dir, paths.data_dir);
        assert_eq!(paths.runtime_dir, None);
    }

    #[test]
    fn windows_without_localappdata_falls_back_to_userprofile() {
        let env = EnvMap::from_pairs([("USERPROFILE", r"C:\Users\bob")]);
        let paths = PlatformPaths::resolve(OsFamily::Windows, &env, Path::new(r"C:\x"));
        assert_path(
            paths.data_dir.as_ref(),
            "C:/Users/bob/AppData/Local/Blushift",
        );
    }

    #[test]
    fn macos_uses_library_directories() {
        let env = EnvMap::from_pairs([("HOME", "/Users/carol")]);
        let paths = PlatformPaths::resolve(
            OsFamily::MacOs,
            &env,
            Path::new("/Applications/Blushift.app"),
        );
        assert_path(
            paths.data_dir.as_ref(),
            "/Users/carol/Library/Application Support/Blushift",
        );
        assert_path(
            paths.logs_dir.as_ref(),
            "/Users/carol/Library/Logs/Blushift",
        );
    }

    #[test]
    fn ipc_endpoint_is_named_pipe_on_windows_and_socket_on_linux() {
        let windows = PlatformPaths::resolve(
            OsFamily::Windows,
            &EnvMap::from_pairs([("LOCALAPPDATA", r"C:\Local")]),
            Path::new(r"C:\x"),
        );
        assert_eq!(
            windows.ipc_endpoint("blushift-abc").as_deref(),
            Some(r"\\.\pipe\blushift-abc")
        );

        let linux =
            PlatformPaths::resolve(OsFamily::Linux, &linux_env(), Path::new("/opt/blushift"));
        let endpoint = linux.ipc_endpoint("blushift-abc").expect("socket endpoint");
        assert_eq!(
            endpoint.replace('\\', "/"),
            "/run/user/1000/blushift-blushift-abc.sock"
        );
        assert_eq!(linux.ipc_endpoint("../evil"), None);
        assert_eq!(linux.ipc_endpoint(""), None);
        // No XDG_RUNTIME_DIR: degrade to the temp dir and mark the fallback.
        let no_runtime = PlatformPaths::resolve(
            OsFamily::Linux,
            &EnvMap::from_pairs([("HOME", "/home/alice")]),
            Path::new("/opt/blushift"),
        );
        let (fallback_endpoint, used_fallback) = no_runtime
            .ipc_endpoint_with_fallback("blushift-abc")
            .expect("fallback endpoint");
        assert!(used_fallback);
        assert!(fallback_endpoint.ends_with(".sock"));
    }

    #[test]
    fn linux_without_runtime_dir_has_no_socket_endpoint() {
        let env = EnvMap::from_pairs([("HOME", "/home/alice")]);
        let paths = PlatformPaths::resolve(OsFamily::Linux, &env, Path::new("/opt/blushift"));
        assert_eq!(paths.ipc_endpoint("blushift-abc"), None);
    }

    #[test]
    fn ensure_dir_creates_nested_directory() {
        let root = temp_root("paths");
        let nested = root.join("a").join("b");
        ensure_dir(&nested).expect("create dir");
        assert!(nested.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }
}
