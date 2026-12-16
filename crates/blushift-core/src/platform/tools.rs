//! System tool discovery (mpv / MakeMKV / cyanrip / flac / java / MKVToolNix).
//!
//! Default lookup order on each platform
//!
//! 1. explicit environment override: `BLUSHIFT_MPV_PATH` / `BLUSHIFT_MAKEMKV_PATH` /
//!    `BLUSHIFT_CYANRIP_PATH` / `BLUSHIFT_FLAC_PATH` / `BLUSHIFT_JAVA_PATH`; cyanrip/flac also
//!    accept `BLUSHIFT_CYANRIP_EXE` / `BLUSHIFT_FLAC_EXE` ahead of their `_PATH` aliases (a
//!    usable `_EXE` wins, an unusable hint falls through to `_PATH`, and an invalid `_PATH`
//!    still stops the search);
//! 2. application dependency directory `<data_dir>/deps/<component>/<version>/<exe>`;
//! 3. portable directory `<exe>/data/deps/<component>/<version>/<exe>`;
//! 4. `PATH`;
//! 5. Windows installer registry entries;
//! 6. common system directories on Linux/macOS, and Windows `Program Files` /
//!    `Program Files (x86)` install subdirectories.
//!
//! MKVToolNix reporting and chapter commands first honor explicit overrides, with
//! `BLUSHIFT_MKVMERGE` and `BLUSHIFT_MKVPROPEDIT` ahead of their `_PATH` aliases. They then
//! search the saved directory, Program Files, PATH (including Unix package directories),
//! app deps, portable deps and the Windows installer registry. Each MKVToolNix deps root accepts a
//! direct binary followed by the newest versioned binary. An invalid override stops the search.
//!
//! Only the saved path, filesystem metadata and read-only registry values are inspected.
//! No tool execution, network, optical drive access or registry writes. On Unix the
//! executable bit (`mode & 0o111`) is required in addition to `is_file()`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::paths::{is_absolute_for, EnvMap, OsFamily, PlatformPaths};

/// Primary explicit path override for mkvmerge.
pub const MKVMERGE_ENV_OVERRIDE: &str = "BLUSHIFT_MKVMERGE";
/// Primary explicit path override for mkvpropedit.
pub const MKVPROPEDIT_ENV_OVERRIDE: &str = "BLUSHIFT_MKVPROPEDIT";
/// Unix package directories searched immediately after PATH for MKVToolNix.
pub const MKVTOOLNIX_UNIX_BIN_DIRS: [&str; 2] = ["/usr/local/bin", "/usr/bin"];

const MKVTOOLNIX_COMPONENT: &str = "mkvtoolnix";
const MKVTOOLNIX_INSTALL_DIR: &str = "MKVToolNix";
const MAX_MKVTOOLNIX_DIRECTORY_BYTES: usize = 16 * 1024;

/// App-compatible explicit executable override for cyanrip (`_EXE` wins over `_PATH`).
pub const CYANRIP_EXE_ENV_OVERRIDE: &str = "BLUSHIFT_CYANRIP_EXE";
/// App-compatible explicit executable override for flac (`_EXE` wins over `_PATH`).
pub const FLAC_EXE_ENV_OVERRIDE: &str = "BLUSHIFT_FLAC_EXE";

/// External tool that can be discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Mpv,
    MakeMkvCon,
    Cyanrip,
    Flac,
    Java,
    /// MKVToolNix `mkvmerge` (MPLS lossless split / remux).
    MkvMerge,
    /// MKVToolNix `mkvpropedit` (chapter/title writes).
    MkvPropEdit,
}

impl Tool {
    /// Stable id (CLI JSON / logs / environment variable derivation).
    pub fn id(self) -> &'static str {
        match self {
            Self::Mpv => "mpv",
            Self::MakeMkvCon => "makemkvcon",
            Self::Cyanrip => "cyanrip",
            Self::Flac => "flac",
            Self::Java => "java",
            Self::MkvMerge => "mkvmerge",
            Self::MkvPropEdit => "mkvpropedit",
        }
    }

    /// Display name.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Mpv => "mpv",
            Self::MakeMkvCon => "MakeMKV (makemkvcon)",
            Self::Cyanrip => "cyanrip",
            Self::Flac => "flac",
            Self::Java => "Java",
            Self::MkvMerge => "MKVToolNix (mkvmerge)",
            Self::MkvPropEdit => "MKVToolNix (mkvpropedit)",
        }
    }

    /// Explicit path override environment variable (single file path only).
    pub const fn env_override(self) -> &'static str {
        match self {
            Self::Mpv => "BLUSHIFT_MPV_PATH",
            Self::MakeMkvCon => "BLUSHIFT_MAKEMKV_PATH",
            Self::Cyanrip => "BLUSHIFT_CYANRIP_PATH",
            Self::Flac => "BLUSHIFT_FLAC_PATH",
            Self::Java => "BLUSHIFT_JAVA_PATH",
            Self::MkvMerge => "BLUSHIFT_MKVMERGE_PATH",
            Self::MkvPropEdit => "BLUSHIFT_MKVPROPEDIT_PATH",
        }
    }

    fn mkvtoolnix_override(self) -> Option<&'static str> {
        match self {
            Self::MkvMerge => Some(MKVMERGE_ENV_OVERRIDE),
            Self::MkvPropEdit => Some(MKVPROPEDIT_ENV_OVERRIDE),
            _ => None,
        }
    }

    /// App/engine-compatible `_EXE` hint for CD tools (tried before the core `_PATH` alias).
    fn exe_env_override(self) -> Option<&'static str> {
        match self {
            Self::Cyanrip => Some(CYANRIP_EXE_ENV_OVERRIDE),
            Self::Flac => Some(FLAC_EXE_ENV_OVERRIDE),
            _ => None,
        }
    }

    fn configured_path(self, env: &EnvMap) -> Option<PathBuf> {
        if let Some(primary) = self.mkvtoolnix_override() {
            let value = env.get(primary).or_else(|| env.get(self.env_override()))?;
            // Keep explicitly empty paths so the resolver can reject them before fallback.
            return Some(match value.to_str() {
                Some(path) => PathBuf::from(path.trim()),
                None => PathBuf::from(value),
            });
        }
        if let Some(primary) = self.exe_env_override() {
            if let Some(path) = env
                .get(primary)
                .map(PathBuf::from)
                .filter(|path| is_usable_cd_env_override(path))
            {
                return Some(path);
            }
            return env
                .get(self.env_override())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from);
        }
        env.get_path(self.env_override())
    }

    /// Dependency component name (`deps/<component>`); system Java has none.
    pub fn deps_component(self) -> Option<&'static str> {
        match self {
            Self::Mpv => Some("mpv"),
            Self::MakeMkvCon => Some("makemkv"),
            Self::Cyanrip => Some("cyanrip"),
            Self::Flac => Some("flac"),
            Self::Java => None,
            Self::MkvMerge | Self::MkvPropEdit => Some(MKVTOOLNIX_COMPONENT),
        }
    }

    /// Executable names in priority order.
    pub fn exe_names(self, os: OsFamily) -> Vec<&'static str> {
        match (self, os) {
            (Self::Mpv, OsFamily::Windows) => vec!["mpv.exe"],
            (Self::Mpv, _) => vec!["mpv"],
            (Self::MakeMkvCon, OsFamily::Windows) => vec!["makemkvcon64.exe", "makemkvcon.exe"],
            (Self::MakeMkvCon, _) => vec!["makemkvcon"],
            (Self::Cyanrip, OsFamily::Windows) => vec!["cyanrip.exe"],
            (Self::Cyanrip, _) => vec!["cyanrip"],
            (Self::Flac, OsFamily::Windows) => vec!["flac.exe"],
            (Self::Flac, _) => vec!["flac"],
            (Self::Java, OsFamily::Windows) => vec!["java.exe"],
            (Self::Java, _) => vec!["java"],
            (Self::MkvMerge, OsFamily::Windows) => vec!["mkvmerge.exe"],
            (Self::MkvMerge, _) => vec!["mkvmerge"],
            (Self::MkvPropEdit, OsFamily::Windows) => vec!["mkvpropedit.exe"],
            (Self::MkvPropEdit, _) => vec!["mkvpropedit"],
        }
    }

    /// Common install directories on Linux/macOS besides `PATH` (checked only if present).
    pub fn system_dirs(self, os: OsFamily) -> &'static [&'static str] {
        match os {
            OsFamily::Linux => &["/usr/local/bin", "/usr/bin", "/bin", "/snap/bin"],
            OsFamily::MacOs => &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"],
            _ => &[],
        }
    }

    /// Install subdirectories below a Windows `ProgramFiles` base (e.g.
    /// `C:\Program Files (x86)\MakeMKV`). Empty for tools without a Windows installer
    /// directory; the caller still checks [`ToolEnv::os`] before using them.
    pub fn windows_install_subdirs(self) -> &'static [&'static str] {
        match self {
            Self::MakeMkvCon => &["MakeMKV"],
            Self::MkvMerge | Self::MkvPropEdit => &[MKVTOOLNIX_INSTALL_DIR],
            _ => &[],
        }
    }

    /// Every known tool in fixed order (CLI `tools` output).
    pub fn all() -> &'static [Tool] {
        &[
            Self::Mpv,
            Self::MakeMkvCon,
            Self::Cyanrip,
            Self::Flac,
            Self::Java,
            Self::MkvMerge,
            Self::MkvPropEdit,
        ]
    }
}

/// Where a tool was found (diagnostics / UI display).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSource {
    /// Explicit environment variable override.
    EnvOverride,
    /// MKVToolNix directory selected in the desktop application.
    ConfiguredDirectory,
    /// Application user dependency directory (`data_dir/deps/...`).
    AppDeps,
    /// Portable dependency directory (`<exe>/data/deps/...`).
    PortableDeps,
    /// `PATH`.
    Path,
    /// Windows uninstall registry entry (read-only `HKLM`).
    Registry,
    /// Platform system directory.
    SystemDir,
    /// Development-time `.scratch` hint (mpv only, debug builds).
    DevHint,
}

impl ToolSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::EnvOverride => "环境变量",
            Self::ConfiguredDirectory => "用户指定目录",
            Self::AppDeps => "应用依赖目录",
            Self::PortableDeps => "便携依赖目录",
            Self::Path => "PATH",
            Self::Registry => "Windows 注册表",
            Self::SystemDir => "系统目录",
            Self::DevHint => "开发期 .scratch",
        }
    }

    /// Stable id for JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EnvOverride => "env_override",
            Self::ConfiguredDirectory => "configured_directory",
            Self::AppDeps => "app_deps",
            Self::PortableDeps => "portable_deps",
            Self::Path => "path",
            Self::Registry => "registry",
            Self::SystemDir => "system_dir",
            Self::DevHint => "dev_hint",
        }
    }
}

/// MKVToolNix source used by the chapter commands, including the Program Files slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MkvToolNixSource {
    EnvOverride,
    ConfiguredDirectory,
    ProgramFiles,
    ProgramFilesX86,
    Path,
    AppDeps,
    PortableDeps,
    Registry,
}

impl MkvToolNixSource {
    fn tool_source(self) -> ToolSource {
        match self {
            Self::EnvOverride => ToolSource::EnvOverride,
            Self::ConfiguredDirectory => ToolSource::ConfiguredDirectory,
            Self::ProgramFiles | Self::ProgramFilesX86 => ToolSource::SystemDir,
            Self::Path => ToolSource::Path,
            Self::AppDeps => ToolSource::AppDeps,
            Self::PortableDeps => ToolSource::PortableDeps,
            Self::Registry => ToolSource::Registry,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProgramFiles => "program_files",
            Self::ProgramFilesX86 => "program_files_x86",
            _ => self.tool_source().as_str(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ProgramFiles => "%ProgramFiles%\\MKVToolNix",
            Self::ProgramFilesX86 => "%ProgramFiles(x86)%\\MKVToolNix",
            _ => self.tool_source().label(),
        }
    }
}

/// A located tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLocation {
    pub tool: Tool,
    pub path: PathBuf,
    pub source: ToolSource,
    /// Version directory name under the application deps layout (e.g. `0.42.0`); `None` for
    /// other sources.
    pub version_dir: Option<String>,
}

/// Tool discovery environment (injectable; Windows unit tests never touch the real user dirs).
#[derive(Debug, Clone)]
pub struct ToolEnv {
    pub os: OsFamily,
    pub exe_dir: PathBuf,
    /// Application data root (`.../Blushift`).
    pub data_dir: Option<PathBuf>,
    /// `PATH` split into directories (empty segments filtered out).
    pub path_dirs: Vec<PathBuf>,
    /// Explicit overrides: `tool.id()` → path.
    pub overrides: BTreeMap<&'static str, PathBuf>,
    /// Development-time mpv hint (debug only; computed path, no directory scan).
    pub dev_mpv_hint: Option<PathBuf>,
    /// Windows `ProgramFiles` / `ProgramFiles(x86)` roots. Empty in [`ToolEnv::for_test`]
    /// and [`ToolEnv::default`] so unit tests never inspect the real `C:\Program Files`;
    /// [`ToolEnv::from_process`] appends the standard fallbacks when the env omits them.
    pub windows_program_dirs: Vec<PathBuf>,
    /// Whether [`find_tool`] may consult the read-only Windows uninstall registry. `false`
    /// in [`ToolEnv::for_test`] / [`ToolEnv::default`]; [`ToolEnv::from_platform_paths`]
    /// enables it for a Windows snapshot. Unit-test builds never open the real registry;
    /// registry logic is tested through injected readers.
    pub windows_registry: bool,
    /// Preference file, read only when looking up MKVToolNix.
    pub mkvtoolnix_settings_path: Option<PathBuf>,
    /// MKVToolNix-specific Program Files roots when aliases supply additional directories.
    /// `None` uses [`Self::windows_program_dirs`].
    pub mkvtoolnix_program_dirs: Option<Vec<PathBuf>>,
    /// Include Unix package directories in MKVToolNix discovery. Disabled in injected tests.
    pub mkvtoolnix_unix_bins: bool,
}

impl Default for ToolEnv {
    fn default() -> Self {
        let os = OsFamily::current();
        Self {
            os,
            exe_dir: PathBuf::new(),
            data_dir: None,
            path_dirs: Vec::new(),
            overrides: BTreeMap::new(),
            dev_mpv_hint: None,
            windows_program_dirs: Vec::new(),
            windows_registry: false,
            mkvtoolnix_settings_path: None,
            mkvtoolnix_program_dirs: None,
            mkvtoolnix_unix_bins: false,
        }
    }
}

impl ToolEnv {
    /// Build from the current process environment (no external program is executed).
    pub fn from_process() -> Self {
        let paths = PlatformPaths::from_process();
        let mut env = Self::from_platform_paths(&paths, &EnvMap::from_process());
        if env.os == OsFamily::Windows {
            // `ProgramFiles`/`ProgramFiles(x86)` are almost always present; these fallbacks
            // keep discovery working in stripped environments. Only `from_process` uses
            // them: `from_platform_paths`/`for_test` stay fully injectable and hermetic.
            for fallback in [r"C:\Program Files", r"C:\Program Files (x86)"] {
                push_unique_windows_dir(&mut env.windows_program_dirs, PathBuf::from(fallback));
            }
        }
        env
    }

    /// Build from an existing [`PlatformPaths`] + env snapshot (avoids re-reading the env).
    pub fn from_platform_paths(paths: &PlatformPaths, env: &EnvMap) -> Self {
        let mut overrides = BTreeMap::new();
        for tool in Tool::all() {
            if let Some(value) = tool.configured_path(env) {
                overrides.insert(tool.id(), value);
            }
        }
        let mut windows_program_dirs = Vec::new();
        if paths.os == OsFamily::Windows {
            for key in ["ProgramFiles", "ProgramFiles(x86)"] {
                if let Some(dir) = env.get_path(key) {
                    push_unique_windows_dir(&mut windows_program_dirs, dir);
                }
            }
        }
        let mkvtoolnix_program_dirs = (paths.os == OsFamily::Windows)
            .then(|| mkvtoolnix_program_dirs(env))
            .filter(|dirs| dirs != &windows_program_dirs);
        Self {
            os: paths.os,
            exe_dir: paths.exe_dir.clone(),
            data_dir: paths.data_dir.clone(),
            path_dirs: env
                .get("PATH")
                .map(|value| split_path_dirs(value, paths.os))
                .unwrap_or_default(),
            overrides,
            dev_mpv_hint: dev_mpv_hint(paths.os),
            windows_program_dirs,
            // Production snapshots may use the read-only installer registry; `for_test`
            // explicitly disables it. The real reader is also a no-op in test builds.
            windows_registry: paths.os == OsFamily::Windows,
            mkvtoolnix_settings_path: mkvtoolnix_settings_path(paths),
            mkvtoolnix_program_dirs,
            mkvtoolnix_unix_bins: paths.os != OsFamily::Windows,
        }
    }

    /// Test / injection: specify OS and roots without reading the real environment.
    pub fn for_test(os: OsFamily, data_dir: Option<PathBuf>, path_dirs: Vec<PathBuf>) -> Self {
        Self {
            os,
            exe_dir: PathBuf::from("/test/exe"),
            data_dir,
            path_dirs,
            overrides: BTreeMap::new(),
            dev_mpv_hint: None,
            // Never touch the host's real Program Files or registry from unit tests.
            windows_program_dirs: Vec::new(),
            windows_registry: false,
            mkvtoolnix_settings_path: None,
            mkvtoolnix_program_dirs: None,
            mkvtoolnix_unix_bins: false,
        }
    }

    /// Portable dependency root `<exe>/data/deps`.
    pub fn portable_deps_dir(&self) -> PathBuf {
        self.exe_dir.join("data").join("deps")
    }

    /// System install directories to scan for `tool`: the platform list (Linux/macOS) plus,
    /// on Windows, `<ProgramFiles>\<install subdir>` and
    /// `<ProgramFiles(x86)>\<install subdir>`.
    pub fn system_dirs_for(&self, tool: Tool) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = tool
            .system_dirs(self.os)
            .iter()
            .map(PathBuf::from)
            .collect();
        if self.os == OsFamily::Windows {
            for base in &self.windows_program_dirs {
                if !base.is_absolute() {
                    continue;
                }
                for subdir in tool.windows_install_subdirs() {
                    dirs.push(base.join(subdir));
                }
            }
        }
        dirs
    }

    pub(crate) fn mkvtoolnix_search(&self, tool: Tool) -> MkvToolNixSearch {
        let mut deps_roots = Vec::new();
        if let Some(data_dir) = &self.data_dir {
            deps_roots.push((data_dir.join("deps"), MkvToolNixSource::AppDeps));
            if matches!(self.os, OsFamily::Linux | OsFamily::OtherUnix)
                && data_dir.ends_with("blushift")
            {
                // Older Linux GUI releases used the capitalized application directory.
                deps_roots.push((
                    data_dir.with_file_name("Blushift").join("deps"),
                    MkvToolNixSource::AppDeps,
                ));
            }
        }
        deps_roots.push((self.portable_deps_dir(), MkvToolNixSource::PortableDeps));

        MkvToolNixSearch {
            override_path: self.overrides.get(tool.id()).cloned(),
            configured_directory: self
                .mkvtoolnix_settings_path
                .as_deref()
                .and_then(read_mkvtoolnix_directory),
            program_dirs: if self.os == OsFamily::Windows {
                self.mkvtoolnix_program_dirs
                    .as_ref()
                    .unwrap_or(&self.windows_program_dirs)
                    .clone()
            } else {
                Vec::new()
            },
            path_dirs: mkvtoolnix_path_dirs(&self.path_dirs, self.mkvtoolnix_unix_bins),
            deps_roots,
        }
    }
}

pub(crate) struct MkvToolNixSearch {
    pub override_path: Option<PathBuf>,
    pub configured_directory: Option<PathBuf>,
    pub program_dirs: Vec<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    pub deps_roots: Vec<(PathBuf, MkvToolNixSource)>,
}

/// One UTF-8 absolute path, shared by the desktop shell and CLI. Never default to the CWD.
pub fn mkvtoolnix_settings_path(paths: &PlatformPaths) -> Option<PathBuf> {
    let root = paths
        .config_dir
        .clone()
        .unwrap_or_else(|| paths.portable_data_dir());
    root.is_absolute()
        .then(|| root.join("mkvtoolnix-directory.txt"))
}

fn valid_mkvtoolnix_directory_path(directory: &Path) -> bool {
    use std::path::Component;

    #[cfg(windows)]
    {
        use std::path::Prefix;
        // Do not probe UNC shares or device namespaces supplied through a saved preference.
        if !matches!(directory.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return false;
        }
    }
    directory.is_absolute()
        && !directory
            .components()
            .any(|part| part == Component::ParentDir)
        && directory.to_str().is_some_and(|s| {
            s.len() <= MAX_MKVTOOLNIX_DIRECTORY_BYTES && !s.chars().any(char::is_control)
        })
}

/// Keep a well-formed selection visible even when its tools have moved or been removed.
fn read_mkvtoolnix_directory(path: &Path) -> Option<PathBuf> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_MKVTOOLNIX_DIRECTORY_BYTES as u64 + 1)
        .read_to_string(&mut raw)
        .ok()?;
    let directory = PathBuf::from(raw);
    valid_mkvtoolnix_directory_path(&directory).then_some(directory)
}

/// Validate the pair before saving and again at lookup, without executing either program.
pub fn validate_mkvtoolnix_directory(directory: &Path, os: OsFamily) -> Result<(), String> {
    if !valid_mkvtoolnix_directory_path(directory) {
        return Err("请选择 MKVToolNix 的本地绝对目录，路径中不能包含 .. 或控制字符".into());
    }
    for tool in [Tool::MkvMerge, Tool::MkvPropEdit] {
        let exe = tool.exe_names(os)[0];
        let path = directory.join(exe);
        if !executable_metadata(&path).is_some_and(|file| file.len() > 0) {
            return Err(format!(
                "所选目录缺少有效的 {exe}，请选择同时包含 mkvmerge 和 mkvpropedit 的 MKVToolNix 目录"
            ));
        }
    }
    Ok(())
}

fn mkvtoolnix_program_dirs(env: &EnvMap) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for (keys, standard_dir) in [
        (
            [
                "ProgramFiles",
                "PROGRAMFILES",
                "ProgramW6432",
                "PROGRAMW6432",
            ],
            "Program Files",
        ),
        (
            [
                "ProgramFiles(x86)",
                "PROGRAMFILES(X86)",
                "ProgramFilesX86",
                "PROGRAMFILESX86",
            ],
            "Program Files (x86)",
        ),
    ] {
        let mut found = false;
        for dir in keys.into_iter().filter_map(|key| env.get_path(key)) {
            found = true;
            push_unique_windows_dir(&mut dirs, dir);
        }
        if !found {
            if let Some(drive) = env.get_str("SystemDrive") {
                let dir = PathBuf::from(format!("{}\\{standard_dir}", drive.trim()));
                if is_absolute_for(OsFamily::Windows, &dir) {
                    push_unique_windows_dir(&mut dirs, dir);
                }
            }
        }
    }
    dirs
}

pub(crate) fn mkvtoolnix_path_dirs(path_dirs: &[PathBuf], include_unix_bins: bool) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path_dirs
        .iter()
        .filter(|dir| dir.is_absolute())
        .cloned()
        .collect();
    if include_unix_bins {
        for dir in MKVTOOLNIX_UNIX_BIN_DIRS.map(PathBuf::from) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Comparison key for a Windows path: separator-normalized, trailing separator removed and
/// case-insensitive. Paths compare by string so injected test roots behave like real
/// Windows paths.
fn windows_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .trim_end_matches(|ch: char| ch == '\\' || ch == '/')
        .replace('/', "\\")
        .to_lowercase()
}

/// Append `dir` unless an equivalent Windows path is already present.
fn push_unique_windows_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    let key = windows_path_key(&dir);
    if dirs
        .iter()
        .any(|existing| windows_path_key(existing) == key)
    {
        return;
    }
    dirs.push(dir);
}

/// Split `PATH` by the separator of `os` (empty segments filtered: an empty segment would
/// resolve to the CWD and is a hijack risk).
pub fn split_path_dirs(value: &std::ffi::OsStr, os: OsFamily) -> Vec<PathBuf> {
    if os == OsFamily::current() {
        // The native parser handles quoted Windows PATH entries and preserves OS strings.
        return std::env::split_paths(value)
            .filter_map(|dir| match dir.to_str() {
                Some(text) if text.trim().is_empty() => None,
                Some(text) => Some(PathBuf::from(text.trim())),
                None => Some(dir),
            })
            .collect();
    }
    let text = value.to_string_lossy();
    text.split(os.path_list_separator())
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Whether `path` is an **executable file** (Windows only checks `is_file`; Unix also
/// requires at least one execute bit).
pub fn is_executable(path: &Path) -> bool {
    executable_metadata(path).is_some()
}

fn executable_metadata(path: &Path) -> Option<std::fs::Metadata> {
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(metadata)
}

/// CD tool overrides must be absolute executable files without `..` components.
pub fn is_usable_cd_env_override(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
        && is_executable(path)
}

/// Find an executable in a directory list (in `exe_names` order; no suspicious directories).
pub fn find_in_path(exe_names: &[&str], dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        if !dir.is_absolute() {
            // Relative directories in PATH move with the CWD; never used for security
            // sensitive tool discovery.
            continue;
        }
        for exe in exe_names {
            let candidate = dir.join(exe);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Find a tool in system install directories, preferring executable names across all
/// directories (`makemkvcon64.exe` before `makemkvcon.exe`) while keeping directory order
/// within one executable name.
fn find_in_system_dirs(exe_names: &[&str], dirs: &[PathBuf]) -> Option<PathBuf> {
    exe_names.iter().find_map(|exe| find_in_path(&[*exe], dirs))
}

/// Read-only registry access used by Windows installer discovery.
///
/// Only `HKLM` values are read. Implementations must never write, execute programs, or
/// expand environment variables. Missing keys/values and denied access are `None`.
trait RegistryLookup {
    fn read_string(&self, subkey: &str, value: &str) -> Option<String>;
}

/// Real Windows registry reader (production builds only).
///
/// `winreg` is a Windows-only dependency; only `open_subkey` (`KEY_READ`) and `get_value`
/// are used. Unit-test builds return `None` unconditionally so `cargo test` can never touch
/// the host registry; registry logic is tested through injected [`RegistryLookup`] readers.
struct SystemRegistry;

#[cfg(all(windows, not(test)))]
impl RegistryLookup for SystemRegistry {
    fn read_string(&self, subkey: &str, value: &str) -> Option<String> {
        use winreg::enums::HKEY_LOCAL_MACHINE;
        use winreg::RegKey;

        RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey(subkey)
            .ok()?
            .get_value::<String, _>(value)
            .ok()
    }
}

#[cfg(not(all(windows, not(test))))]
impl RegistryLookup for SystemRegistry {
    fn read_string(&self, _subkey: &str, _value: &str) -> Option<String> {
        None
    }
}

/// Uninstall keys written by the official MakeMKV installer (32-bit view first, matching
/// the GUI dependency probe).
const MAKEMKV_UNINSTALL_KEYS: &[&str] = &[
    r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\MakeMKV",
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\MakeMKV",
];

/// Uninstall keys written by the official MKVToolNix installer (64-bit view first).
const MKVTOOLNIX_UNINSTALL_KEYS: &[&str] = &[
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\MKVToolNix",
    r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\MKVToolNix",
];

fn registry_uninstall_keys(tool: Tool) -> &'static [&'static str] {
    match tool {
        Tool::MakeMkvCon => MAKEMKV_UNINSTALL_KEYS,
        Tool::MkvMerge | Tool::MkvPropEdit => MKVTOOLNIX_UNINSTALL_KEYS,
        _ => &[],
    }
}

/// Read an installer's declared directories for callers with their own tool search order.
/// Returns an empty list outside Windows and in core unit tests.
pub fn windows_registry_install_dirs(tool: Tool) -> Vec<PathBuf> {
    registry_install_dirs(tool, &SystemRegistry)
}

/// Directories declared by an installer's uninstall entry, in deterministic order.
///
/// `InstallLocation` is used as-is (after validation); `UninstallString` and `DisplayIcon`
/// only contribute the directory of an absolute `.exe` path. This discovers custom install
/// directories without executing the installer/uninstaller. Relative paths, unexpanded
/// `%VAR%` values and non-Windows paths are ignored.
fn registry_install_dirs(tool: Tool, registry: &dyn RegistryLookup) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for key in registry_uninstall_keys(tool) {
        if let Some(raw) = registry.read_string(key, "InstallLocation") {
            if let Some(dir) = registry_install_location(&raw) {
                push_unique_windows_dir(&mut dirs, dir);
            }
        }
        for value in ["UninstallString", "DisplayIcon"] {
            if let Some(raw) = registry.read_string(key, value) {
                if let Some(dir) = registry_executable_dir(&raw) {
                    push_unique_windows_dir(&mut dirs, dir);
                }
            }
        }
    }
    dirs
}

/// Normalize and validate a registry `InstallLocation` directory.
fn registry_install_location(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() || trimmed.contains('%') {
        // Unset/empty or an unexpanded `%ProgramFiles%`-style value: never guess.
        return None;
    }
    let trimmed = trimmed.trim_end_matches(|ch: char| ch == '\\' || ch == '/');
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    is_absolute_for(OsFamily::Windows, &path).then_some(path)
}

/// Derive the install directory from an `UninstallString` / `DisplayIcon` value.
fn registry_executable_dir(raw: &str) -> Option<PathBuf> {
    let exe = registry_executable_path(raw)?;
    if !exe.to_ascii_lowercase().ends_with(".exe") {
        return None;
    }
    let separator = exe.rfind(|ch: char| ch == '\\' || ch == '/')?;
    let parent = exe[..separator].trim();
    if parent.is_empty() {
        return None;
    }
    registry_install_location(parent)
}

/// Extract the executable path from a command/icon registry value.
///
/// Supports quoted commands (`"C:\Dir\uninst.exe" /S`, `"C:\Dir\app.exe",0`) and unquoted
/// paths with spaces (`C:\Program Files\App\uninst.exe /S`).
fn registry_executable_path(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(stripped) = trimmed.strip_prefix('"') {
        let end = stripped.find('"')?;
        let path = stripped[..end].trim();
        return (!path.is_empty()).then_some(path);
    }
    let lower = trimmed.to_ascii_lowercase();
    let end = lower.find(".exe")? + 4;
    Some(trimmed[..end].trim())
}

/// Windows directory equality (case, separator style and trailing separator ignored).
fn same_windows_dir(left: &Path, right: &Path) -> bool {
    windows_path_key(left) == windows_path_key(right)
}

/// Find `exe_names` in the direct children of `root`, choosing the "highest" version
/// directory.
///
/// Version directory names (`0.42.0` / `1.5.0`) compare by numeric segments; other segments
/// compare as strings. Only one level is scanned, no recursion, no file contents read.
pub fn newest_versioned_child(root: &Path, exe_names: &[&str]) -> Option<(PathBuf, String)> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut best: Option<(Vec<VersionPart>, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        for exe in exe_names {
            let candidate = entry.path().join(exe);
            if is_executable(&candidate) {
                let key = version_key(&name);
                if best.as_ref().is_none_or(|(best_key, _, _)| key > *best_key) {
                    best = Some((key, name.clone(), candidate));
                }
                break;
            }
        }
    }
    best.map(|(_, version, path)| (path, version))
}

/// Version string comparison key: numeric segments by value, other segments by string.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum VersionPart {
    Number(u64),
    Text(String),
}

fn version_key(raw: &str) -> Vec<VersionPart> {
    let mut parts = Vec::new();
    let mut number = String::new();
    let mut text = String::new();
    let flush_text = |text: &mut String, parts: &mut Vec<VersionPart>| {
        if !text.is_empty() {
            parts.push(VersionPart::Text(std::mem::take(text)));
        }
    };
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            flush_text(&mut text, &mut parts);
            number.push(ch);
        } else {
            if !number.is_empty() {
                parts.push(VersionPart::Number(
                    number.parse::<u64>().unwrap_or(u64::MAX),
                ));
                number.clear();
            }
            text.push(ch);
        }
    }
    flush_text(&mut text, &mut parts);
    if !number.is_empty() {
        parts.push(VersionPart::Number(
            number.parse::<u64>().unwrap_or(u64::MAX),
        ));
    }
    parts
}

fn mkvtoolnix_candidates<'a>(
    (tool, os): (Tool, OsFamily),
    override_path: Option<&'a Path>,
    configured_directory: Option<&'a Path>,
    program_dirs: &'a [PathBuf],
    path_dirs: &'a [PathBuf],
    deps_roots: &'a [(PathBuf, MkvToolNixSource)],
) -> impl Iterator<Item = (PathBuf, MkvToolNixSource, Option<String>)> + 'a {
    let exe = tool.exe_names(os)[0];
    let configured = configured_directory
        .into_iter()
        .filter(move |dir| validate_mkvtoolnix_directory(dir, os).is_ok())
        .map(move |dir| (dir.join(exe), MkvToolNixSource::ConfiguredDirectory, None));
    let program_files = program_dirs
        .iter()
        .enumerate()
        .filter(|(_, dir)| dir.is_absolute())
        .map(move |(index, dir)| {
            let source = if index == 0 {
                MkvToolNixSource::ProgramFiles
            } else {
                MkvToolNixSource::ProgramFilesX86
            };
            (dir.join(MKVTOOLNIX_INSTALL_DIR).join(exe), source, None)
        });
    let path = path_dirs
        .iter()
        .filter(|dir| dir.is_absolute())
        .map(move |dir| (dir.join(exe), MkvToolNixSource::Path, None));
    let deps = deps_roots.iter().flat_map(move |(root, source)| {
        let component = root.join(MKVTOOLNIX_COMPONENT);
        let direct = (component.join(exe), *source, None);
        let versioned = std::iter::once_with(move || {
            newest_versioned_child(&component, &[exe])
                .map(|(path, version)| (path, *source, Some(version)))
        });
        std::iter::once(direct).chain(versioned.flatten())
    });

    let fallback = override_path
        .is_none()
        .then_some(configured.chain(program_files).chain(path).chain(deps));
    override_path
        .into_iter()
        .map(|path| (path.to_path_buf(), MkvToolNixSource::EnvOverride, None))
        .chain(fallback.into_iter().flatten())
}

/// Resolve an MKVToolNix executable using the chapter search order. The registry lookup
/// runs only if there is no explicit override and the filesystem candidates are exhausted.
pub(crate) fn find_mkvtoolnix(
    tool: (Tool, OsFamily),
    override_path: Option<&Path>,
    configured_directory: Option<&Path>,
    program_dirs: &[PathBuf],
    path_dirs: &[PathBuf],
    deps_roots: &[(PathBuf, MkvToolNixSource)],
    registry_path: impl FnOnce() -> Option<PathBuf>,
) -> Option<(PathBuf, MkvToolNixSource, Option<String>)> {
    let found = mkvtoolnix_candidates(
        tool,
        override_path,
        configured_directory,
        program_dirs,
        path_dirs,
        deps_roots,
    )
    .find(|(path, _, _)| is_executable(path));
    if found.is_some() || override_path.is_some() {
        return found;
    }
    registry_path().map(|path| (path, MkvToolNixSource::Registry, None))
}

/// Generate filesystem candidate paths for a tool (in priority order; existence is not
/// checked except for the configured MKVToolNix pair and versioned dependency directories).
///
/// Registry-backed candidates are resolved only by [`find_tool`] (they need a live
/// read-only registry) and are therefore not part of this pure list.
pub fn candidate_paths(tool: Tool, env: &ToolEnv) -> Vec<(PathBuf, ToolSource)> {
    if tool.mkvtoolnix_override().is_some() {
        let search = env.mkvtoolnix_search(tool);
        return mkvtoolnix_candidates(
            (tool, env.os),
            search.override_path.as_deref(),
            search.configured_directory.as_deref(),
            &search.program_dirs,
            &search.path_dirs,
            &search.deps_roots,
        )
        .map(|(path, source, _)| (path, source.tool_source()))
        .collect();
    }
    let exe_names = tool.exe_names(env.os);
    let mut candidates = Vec::new();

    if let Some(path) = env.overrides.get(tool.id()) {
        candidates.push((path.clone(), ToolSource::EnvOverride));
    }

    if let Some(component) = tool.deps_component() {
        if let Some(data_dir) = env.data_dir.as_ref() {
            let root = data_dir.join("deps").join(component);
            if let Some((path, _)) = newest_versioned_child(&root, &exe_names) {
                candidates.push((path, ToolSource::AppDeps));
            }
        }
        let root = env.portable_deps_dir().join(component);
        if let Some((path, _)) = newest_versioned_child(&root, &exe_names) {
            candidates.push((path, ToolSource::PortableDeps));
        }
    }

    for dir in &env.path_dirs {
        for exe in &exe_names {
            candidates.push((dir.join(exe), ToolSource::Path));
        }
    }
    let system_dirs = env.system_dirs_for(tool);
    for exe in &exe_names {
        for dir in &system_dirs {
            candidates.push((dir.join(exe), ToolSource::SystemDir));
        }
    }

    if tool == Tool::Mpv {
        if let Some(hint) = env.dev_mpv_hint.as_ref() {
            candidates.push((hint.clone(), ToolSource::DevHint));
        }
    }
    candidates
}

/// Locate a tool (first real executable).
///
/// When an explicit override exists but is not executable, `None` is returned (never
/// silently fall back to another copy in `PATH`: configuration errors must be visible).
///
/// Registry discovery requires [`ToolEnv::windows_registry`] on Windows. For MakeMKV it
/// follows `PATH` and precedes the default `Program Files` directories, with executable-name
/// priority across both. MKVToolNix uses the chapter-command order documented above.
pub fn find_tool(tool: Tool, env: &ToolEnv) -> Option<ToolLocation> {
    find_tool_with_registry(tool, env, &SystemRegistry)
}

fn find_tool_with_registry(
    tool: Tool,
    env: &ToolEnv,
    registry: &dyn RegistryLookup,
) -> Option<ToolLocation> {
    if tool.mkvtoolnix_override().is_some() {
        let search = env.mkvtoolnix_search(tool);
        let exe_names = tool.exe_names(env.os);
        let (path, source, version_dir) = find_mkvtoolnix(
            (tool, env.os),
            search.override_path.as_deref(),
            search.configured_directory.as_deref(),
            &search.program_dirs,
            &search.path_dirs,
            &search.deps_roots,
            || {
                if env.windows_registry && env.os == OsFamily::Windows {
                    find_in_path(&exe_names, &registry_install_dirs(tool, registry))
                } else {
                    None
                }
            },
        )?;
        return Some(ToolLocation {
            tool,
            path,
            source: source.tool_source(),
            version_dir,
        });
    }
    if let Some(path) = env.overrides.get(tool.id()) {
        let usable = if tool.exe_env_override().is_some() {
            is_usable_cd_env_override(path)
        } else {
            is_executable(path)
        };
        if usable {
            return Some(ToolLocation {
                tool,
                path: path.clone(),
                source: ToolSource::EnvOverride,
                version_dir: None,
            });
        }
        return None;
    }
    let exe_names = tool.exe_names(env.os);
    if let Some(component) = tool.deps_component() {
        if let Some(data_dir) = env.data_dir.as_ref() {
            let root = data_dir.join("deps").join(component);
            if let Some((path, version)) = newest_versioned_child(&root, &exe_names) {
                return Some(ToolLocation {
                    tool,
                    path,
                    source: ToolSource::AppDeps,
                    version_dir: Some(version),
                });
            }
        }
        let root = env.portable_deps_dir().join(component);
        if let Some((path, version)) = newest_versioned_child(&root, &exe_names) {
            return Some(ToolLocation {
                tool,
                path,
                source: ToolSource::PortableDeps,
                version_dir: Some(version),
            });
        }
    }
    if let Some(path) = find_in_path(&exe_names, &env.path_dirs) {
        return Some(ToolLocation {
            tool,
            path,
            source: ToolSource::Path,
            version_dir: None,
        });
    }
    let registry_dirs = if env.windows_registry && env.os == OsFamily::Windows {
        registry_install_dirs(tool, registry)
    } else {
        Vec::new()
    };
    let mut system_dirs = if registry_dirs.is_empty() {
        env.system_dirs_for(tool)
    } else {
        // Registry entries first (custom install directories), then the default install
        // locations. One combined list keeps 64-bit executable preference global.
        let mut combined = Vec::new();
        for dir in registry_dirs.iter().cloned() {
            push_unique_windows_dir(&mut combined, dir);
        }
        for dir in env.system_dirs_for(tool) {
            push_unique_windows_dir(&mut combined, dir);
        }
        combined
    };
    system_dirs.retain(|dir| !env.path_dirs.contains(dir));
    if let Some(path) = find_in_system_dirs(&exe_names, &system_dirs) {
        let source = match path.parent() {
            Some(parent)
                if registry_dirs
                    .iter()
                    .any(|dir| same_windows_dir(dir, parent)) =>
            {
                ToolSource::Registry
            }
            _ => ToolSource::SystemDir,
        };
        return Some(ToolLocation {
            tool,
            path,
            source,
            version_dir: None,
        });
    }
    if tool == Tool::Mpv {
        if let Some(hint) = env.dev_mpv_hint.as_ref() {
            if is_executable(hint) {
                return Some(ToolLocation {
                    tool,
                    path: hint.clone(),
                    source: ToolSource::DevHint,
                    version_dir: None,
                });
            }
        }
    }
    None
}

/// Development-time mpv hint (`<repo>/.scratch/mpv-full/<exe>`; computed for debug builds).
fn dev_mpv_hint(os: OsFamily) -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let manifest = PathBuf::from(option_env!("CARGO_MANIFEST_DIR")?);
    let workspace = manifest.parent()?.parent()?;
    Some(
        workspace
            .join(".scratch")
            .join("mpv-full")
            .join(format!("mpv{}", os.exe_suffix())),
    )
}

#[cfg(test)]
mod tests {
    use super::super::test_support::temp_root;
    use super::*;
    use crate::chapter::{apply, split};

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, b"stub").expect("write stub");
        // On Linux/macOS tool candidates must be executable; CI also runs these tests there.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub executable");
        }
    }

    fn resolve_chapter_tool(
        tool: Tool,
        paths: &PlatformPaths,
        env: &EnvMap,
        registry_dirs: Vec<PathBuf>,
    ) -> Result<(PathBuf, MkvToolNixSource), String> {
        match tool {
            Tool::MkvMerge => {
                let mut env = split::MkvmergeEnv::from_platform_paths(paths, env);
                env.registry_dirs = registry_dirs;
                split::resolve_mkvmerge(&env).map(|location| (location.path, location.source))
            }
            Tool::MkvPropEdit => {
                let mut env = apply::MkvpropeditEnv::from_platform_paths(paths, env);
                env.registry_dirs = registry_dirs;
                apply::resolve_mkvpropedit(&env).map(|location| (location.path, location.source))
            }
            _ => unreachable!("not a chapter tool"),
        }
    }

    #[test]
    fn tool_ids_and_exe_names_are_platform_specific() {
        assert_eq!(Tool::Mpv.exe_names(OsFamily::Windows), vec!["mpv.exe"]);
        assert_eq!(Tool::Mpv.exe_names(OsFamily::Linux), vec!["mpv"]);
        assert_eq!(
            Tool::MakeMkvCon.exe_names(OsFamily::Windows),
            vec!["makemkvcon64.exe", "makemkvcon.exe"]
        );
        assert_eq!(
            Tool::MakeMkvCon.exe_names(OsFamily::Linux),
            vec!["makemkvcon"]
        );
        assert_eq!(Tool::Cyanrip.env_override(), "BLUSHIFT_CYANRIP_PATH");
        assert_eq!(Tool::MkvMerge.env_override(), "BLUSHIFT_MKVMERGE_PATH");
        assert_eq!(
            Tool::MkvPropEdit.env_override(),
            "BLUSHIFT_MKVPROPEDIT_PATH"
        );
        assert_eq!(Tool::MkvMerge.deps_component(), Some("mkvtoolnix"));
        assert_eq!(Tool::MkvPropEdit.deps_component(), Some("mkvtoolnix"));
        assert_eq!(
            Tool::MkvMerge.exe_names(OsFamily::Windows),
            vec!["mkvmerge.exe"]
        );
        assert_eq!(
            Tool::MkvPropEdit.exe_names(OsFamily::Linux),
            vec!["mkvpropedit"]
        );
        assert_eq!(Tool::Java.deps_component(), None);
        assert_eq!(Tool::all().len(), 7);
        assert_eq!(Tool::MakeMkvCon.windows_install_subdirs(), &["MakeMKV"][..]);
        assert_eq!(
            Tool::MkvMerge.windows_install_subdirs(),
            &["MKVToolNix"][..]
        );
        assert_eq!(
            Tool::MkvPropEdit.windows_install_subdirs(),
            &["MKVToolNix"][..]
        );
        assert!(Tool::Mpv.windows_install_subdirs().is_empty());
    }

    #[test]
    fn path_splitting_filters_empty_segments() {
        let dirs = split_path_dirs(
            std::ffi::OsStr::new("/usr/bin::/bin:/opt/x"),
            OsFamily::Linux,
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/opt/x")
            ]
        );
        let win = split_path_dirs(std::ffi::OsStr::new(r"C:\a;;C:\b"), OsFamily::Windows);
        assert_eq!(win, vec![PathBuf::from(r"C:\a"), PathBuf::from(r"C:\b")]);
    }

    #[test]
    fn newest_versioned_child_prefers_highest_numeric_version() {
        let root = temp_root("versions");
        // Both Windows and Linux executable names are created so the test matches on any
        // host (Linux requires the execute bit, provided by `touch`).
        touch(
            &root
                .join("0.41.0")
                .join(format!("mpv{}", OsFamily::Windows.exe_suffix())),
        );
        touch(&root.join("0.42.0").join("mpv.exe"));
        touch(&root.join("0.42.0").join("mpv"));
        touch(&root.join("0.9.0").join("mpv.exe"));
        touch(&root.join("0.9.0").join("mpv"));
        std::fs::create_dir_all(root.join("not-a-version")).expect("dir");
        let (path, version) = newest_versioned_child(&root, &["mpv", "mpv.exe"]).expect("found");
        assert_eq!(version, "0.42.0");
        assert!(path.starts_with(root.join("0.42.0")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_tool_prefers_env_override_then_path() {
        let root = temp_root("find");
        let override_path = root.join("custom").join("mpv");
        touch(&override_path);
        let path_dir = root.join("bin");
        touch(&path_dir.join("mpv"));

        let mut env = ToolEnv::for_test(OsFamily::Linux, None, vec![path_dir.clone()]);
        env.overrides.insert("mpv", override_path.clone());
        let found = find_tool(Tool::Mpv, &env).expect("override found");
        assert_eq!(found.path, override_path);
        assert_eq!(found.source, ToolSource::EnvOverride);

        // An existing but non-executable override must not silently fall back to PATH.
        let mut env_bad = ToolEnv::for_test(OsFamily::Linux, None, vec![path_dir]);
        env_bad
            .overrides
            .insert("mpv", root.join("missing").join("mpv"));
        assert_eq!(find_tool(Tool::Mpv, &env_bad), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cd_tool_exe_env_overrides_are_discovered_and_prioritized() {
        let root = temp_root("cd-exe-env");
        let os = OsFamily::current();
        for (tool, exe_var, path_var) in [
            (
                Tool::Cyanrip,
                CYANRIP_EXE_ENV_OVERRIDE,
                "BLUSHIFT_CYANRIP_PATH",
            ),
            (Tool::Flac, FLAC_EXE_ENV_OVERRIDE, "BLUSHIFT_FLAC_PATH"),
        ] {
            let exe_name = tool.exe_names(os)[0];
            let exe = root.join(format!("{}-exe", tool.id())).join(exe_name);
            touch(&exe);
            let alias = root.join(format!("{}-alias", tool.id())).join(exe_name);
            touch(&alias);

            // The reported failure: only the app/engine `_EXE` hint is set.
            let env = EnvMap::from_pairs([(exe_var, exe.as_os_str())]);
            let paths = PlatformPaths::resolve(os, &env, &root);
            let found = find_tool(tool, &ToolEnv::from_platform_paths(&paths, &env))
                .expect("_EXE-only hint must be discovered");
            assert_eq!(found.path, exe);
            assert_eq!(found.source, ToolSource::EnvOverride);

            // `_EXE` wins when both names are set.
            let env =
                EnvMap::from_pairs([(exe_var, exe.as_os_str()), (path_var, alias.as_os_str())]);
            let paths = PlatformPaths::resolve(os, &env, &root);
            let found = find_tool(tool, &ToolEnv::from_platform_paths(&paths, &env))
                .expect("both hint names must resolve");
            assert_eq!(found.path, exe, "_EXE must win over _PATH");
            assert_eq!(found.source, ToolSource::EnvOverride);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unusable_cd_exe_hint_falls_back_to_path_alias_and_path() {
        let root = temp_root("cd-exe-fallback");
        let os = OsFamily::current();
        for (tool, exe_var, path_var) in [
            (
                Tool::Cyanrip,
                CYANRIP_EXE_ENV_OVERRIDE,
                "BLUSHIFT_CYANRIP_PATH",
            ),
            (Tool::Flac, FLAC_EXE_ENV_OVERRIDE, "BLUSHIFT_FLAC_PATH"),
        ] {
            let exe_name = tool.exe_names(os)[0];
            let alias = root.join(format!("{}-alias", tool.id())).join(exe_name);
            touch(&alias);

            let missing = root.join("missing").join(exe_name);
            let relative = PathBuf::from(format!("missing-{exe_name}"));
            let directory = root.join(format!("{}-hint-dir", tool.id()));
            std::fs::create_dir_all(&directory).expect("create hint directory");
            // `..` is rejected even when the lexically resolved path is the valid alias.
            let nested = root.join(format!("{}-nested", tool.id()));
            std::fs::create_dir_all(&nested).expect("create nested directory");
            let parent_dir = nested
                .join("..")
                .join(format!("{}-alias", tool.id()))
                .join(exe_name);
            let hints = [missing, relative, directory, parent_dir];

            for hint in &hints {
                let env = EnvMap::from_pairs([
                    (exe_var, hint.as_os_str()),
                    (path_var, alias.as_os_str()),
                ]);
                let paths = PlatformPaths::resolve(os, &env, &root);
                let found = find_tool(tool, &ToolEnv::from_platform_paths(&paths, &env))
                    .expect("unusable _EXE must fall back to _PATH");
                assert_eq!(found.path, alias, "{tool:?}");
                assert_eq!(found.source, ToolSource::EnvOverride);

                let invalid = EnvMap::from_pairs([(path_var, hint.as_os_str())]);
                let mut invalid_env = ToolEnv::from_platform_paths(&paths, &invalid);
                invalid_env.path_dirs = vec![alias.parent().unwrap().to_owned()];
                assert_eq!(find_tool(tool, &invalid_env), None, "{tool:?}: {hint:?}");
            }

            // Without `_PATH`, an unusable `_EXE` must not block PATH discovery.
            let bin = root.join(format!("{}-bin", tool.id()));
            touch(&bin.join(exe_name));
            let path_value = std::env::join_paths([&bin]).expect("join PATH");
            let env = EnvMap::from_pairs([
                (exe_var, hints[0].as_os_str()),
                ("PATH", path_value.as_os_str()),
            ]);
            let paths = PlatformPaths::resolve(os, &env, &root);
            let found = find_tool(tool, &ToolEnv::from_platform_paths(&paths, &env))
                .expect("unusable _EXE must not hide a PATH copy");
            assert_eq!(found.path, bin.join(exe_name));
            assert_eq!(found.source, ToolSource::Path);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_tool_locates_app_deps_layout() {
        let root = temp_root("appdeps");
        let data_dir = root.join("local").join("Blushift");
        // Use the tested OS (Linux) executable name; on a Windows host `is_executable` only
        // requires a file.
        let exe_name = Tool::Mpv.exe_names(OsFamily::Linux)[0];
        let exe = data_dir
            .join("deps")
            .join("mpv")
            .join("0.42.0")
            .join(exe_name);
        touch(&exe);
        let env = ToolEnv::for_test(OsFamily::Linux, Some(data_dir), vec![]);
        let found = find_tool(Tool::Mpv, &env).expect("app deps found");
        assert_eq!(found.source, ToolSource::AppDeps);
        assert_eq!(found.version_dir.as_deref(), Some("0.42.0"));
        assert_eq!(found.path, exe);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_tool_locates_mkvtoolnix_binaries() {
        let root = temp_root("mkvtoolnix");
        let data_dir = root.join("Blushift");
        let version_dir = data_dir.join("deps").join("mkvtoolnix").join("88.0");
        touch(&version_dir.join("mkvmerge"));
        touch(&version_dir.join("mkvpropedit"));
        let env = ToolEnv::for_test(OsFamily::Linux, Some(data_dir), vec![]);
        let merge = find_tool(Tool::MkvMerge, &env).expect("mkvmerge found");
        assert_eq!(merge.source, ToolSource::AppDeps);
        assert_eq!(merge.version_dir.as_deref(), Some("88.0"));
        assert!(merge.path.ends_with("mkvmerge"));
        let propedit = find_tool(Tool::MkvPropEdit, &env).expect("mkvpropedit found");
        assert_eq!(propedit.source, ToolSource::AppDeps);
        assert!(propedit.path.ends_with("mkvpropedit"));

        // Explicit environment override wins and may point outside deps.
        let override_path = root.join("custom").join("mkvmerge");
        touch(&override_path);
        let mut env_override = env.clone();
        env_override
            .overrides
            .insert(Tool::MkvMerge.id(), override_path.clone());
        let found = find_tool(Tool::MkvMerge, &env_override).expect("override found");
        assert_eq!(found.source, ToolSource::EnvOverride);
        assert_eq!(found.path, override_path);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mkvtoolnix_preference_never_uses_relative_paths() {
        let paths = PlatformPaths::resolve(OsFamily::current(), &EnvMap::default(), Path::new(""));
        assert!(mkvtoolnix_settings_path(&paths).is_none());
        assert!(!valid_mkvtoolnix_directory_path(Path::new("relative")));
        #[cfg(windows)]
        for path in [
            r"C:relative",
            r"\\server\share",
            r"\\.\device",
            r"\\?\UNC\server\share",
        ] {
            assert!(!valid_mkvtoolnix_directory_path(Path::new(path)));
        }
    }

    #[test]
    fn mkvtoolnix_saved_directory_matches_chapter_commands() {
        let root = temp_root("mkvtoolnix-directory");
        let os = OsFamily::current();
        let bin = root.join("path");
        let selected = root.join("工具 MKVToolNix");
        let env = EnvMap::from_pairs([
            ("PATH", bin.as_os_str()),
            ("LOCALAPPDATA", root.as_os_str()),
            ("HOME", root.as_os_str()),
        ]);
        let paths = PlatformPaths::resolve(os, &env, &root);
        let settings = mkvtoolnix_settings_path(&paths).unwrap();
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, selected.to_str().unwrap()).unwrap();
        let tools = [Tool::MkvMerge, Tool::MkvPropEdit];
        for tool in tools {
            let exe = tool.exe_names(os)[0];
            touch(&bin.join(exe));
            touch(&selected.join(exe));
        }
        let check = |dir: &Path, source: MkvToolNixSource| {
            let snapshot = ToolEnv::from_platform_paths(&paths, &env);
            for tool in tools {
                let expected = dir.join(tool.exe_names(os)[0]);
                let report = find_tool_with_registry(tool, &snapshot, &PanicRegistry).unwrap();
                assert_eq!(report.path, expected);
                assert_eq!(report.source, source.tool_source());
                assert_eq!(
                    resolve_chapter_tool(tool, &paths, &env, vec![]).unwrap(),
                    (expected, source)
                );
            }
        };
        check(&selected, MkvToolNixSource::ConfiguredDirectory);

        // One missing sibling invalidates the entire selection, even for an existing snapshot.
        let edit = apply::MkvpropeditEnv::from_platform_paths(&paths, &env);
        std::fs::remove_file(selected.join(split::MKVMERGE_EXE)).unwrap();
        assert_eq!(
            apply::resolve_mkvpropedit(&edit).unwrap().source,
            MkvToolNixSource::Path
        );
        check(&bin, MkvToolNixSource::Path);
        touch(&selected.join(split::MKVMERGE_EXE));
        check(&selected, MkvToolNixSource::ConfiguredDirectory);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let propedit = selected.join(apply::MKVPROPEDIT_EXE);
            std::fs::set_permissions(&propedit, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(validate_mkvtoolnix_directory(&selected, os).is_err());
            check(&bin, MkvToolNixSource::Path);
        }

        for invalid in ["relative", "", "bad\npath"] {
            std::fs::write(&settings, invalid).unwrap();
            assert!(read_mkvtoolnix_directory(&settings).is_none());
            check(&bin, MkvToolNixSource::Path);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mkvtoolnix_overrides_match_chapter_commands() {
        let root = temp_root("mkvtoolnix-aliases");
        let os = OsFamily::current();
        let bin = root.join("bin");
        let primary = root.join("primary");
        let alias = root.join("alias");
        let missing = root.join("missing");
        touch(&primary);
        touch(&alias);
        // Even a working saved directory cannot supersede or hide a broken override.
        let selected = root.join("selected");
        touch(&selected.join(split::MKVMERGE_EXE));
        touch(&selected.join(apply::MKVPROPEDIT_EXE));
        let paths = PlatformPaths::resolve(os, &EnvMap::default(), &root);
        let settings = mkvtoolnix_settings_path(&paths).unwrap();
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(settings, selected.to_str().unwrap()).unwrap();

        for (tool, primary_var, path_var) in [
            (
                Tool::MkvMerge,
                "BLUSHIFT_MKVMERGE",
                "BLUSHIFT_MKVMERGE_PATH",
            ),
            (
                Tool::MkvPropEdit,
                "BLUSHIFT_MKVPROPEDIT",
                "BLUSHIFT_MKVPROPEDIT_PATH",
            ),
        ] {
            touch(&bin.join(tool.exe_names(os)[0]));
            for (primary_value, alias_value, expected) in [
                (Some(primary.as_path()), None, Some(&primary)),
                (None, Some(alias.as_path()), Some(&alias)),
                (
                    Some(primary.as_path()),
                    Some(alias.as_path()),
                    Some(&primary),
                ),
                (Some(missing.as_path()), Some(alias.as_path()), None),
                (Some(Path::new("")), Some(alias.as_path()), None),
                (None, Some(bin.as_path()), None),
            ] {
                let mut vars = vec![("PATH", bin.as_os_str())];
                vars.extend(primary_value.map(|value| (primary_var, value.as_os_str())));
                vars.extend(alias_value.map(|value| (path_var, value.as_os_str())));
                let env = EnvMap::from_pairs(vars);
                let paths = PlatformPaths::resolve(os, &env, &root);
                let report = find_tool_with_registry(
                    tool,
                    &ToolEnv::from_platform_paths(&paths, &env),
                    &PanicRegistry,
                );
                let chapter = resolve_chapter_tool(tool, &paths, &env, Vec::new());

                if let Some(expected) = expected {
                    let report = report.expect("reported override");
                    assert_eq!(&report.path, expected);
                    assert_eq!(report.source, ToolSource::EnvOverride);
                    assert_eq!(
                        chapter.unwrap(),
                        (report.path, MkvToolNixSource::EnvOverride)
                    );
                } else {
                    assert!(report.is_none(), "invalid override for {tool:?}");
                    let error = chapter.unwrap_err();
                    assert!(
                        error.contains(primary_var) && error.contains(path_var),
                        "{error}"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn find_tool_ignores_relative_path_directories() {
        let env = ToolEnv::for_test(OsFamily::Windows, None, vec![PathBuf::from("relative-bin")]);
        assert_eq!(find_tool(Tool::Mpv, &env), None);
    }

    #[test]
    fn candidate_paths_include_expected_sources() {
        let root = temp_root("candidates");
        let data_dir = root.join("Blushift");
        let env = ToolEnv::for_test(
            OsFamily::Linux,
            Some(data_dir),
            vec![PathBuf::from("/usr/local/bin")],
        );
        let candidates = candidate_paths(Tool::Mpv, &env);
        assert!(candidates.iter().any(|(path, source)| {
            *source == ToolSource::Path && path == &PathBuf::from("/usr/local/bin/mpv")
        }));
        assert!(candidates
            .iter()
            .any(|(_, source)| *source == ToolSource::SystemDir));

        // Windows: injected Program Files roots become SystemDir candidates (64-bit first).
        let mut windows = ToolEnv::for_test(OsFamily::Windows, None, vec![]);
        let program_files = root.join("ProgramFiles(x86)");
        windows.windows_program_dirs = vec![program_files.clone()];
        let candidates = candidate_paths(Tool::MakeMkvCon, &windows);
        let first_system_dir = candidates
            .iter()
            .find(|(_, source)| *source == ToolSource::SystemDir);
        assert_eq!(
            first_system_dir,
            Some(&(
                program_files.join("MakeMKV").join("makemkvcon64.exe"),
                ToolSource::SystemDir
            ))
        );
        assert!(candidates.iter().any(|(path, source)| {
            *source == ToolSource::SystemDir
                && path == &program_files.join("MakeMKV").join("makemkvcon.exe")
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Windows tool environment with only the injected program-file roots (hermetic: no
    /// dependency directories, no `PATH`, no host `C:\Program Files`).
    fn windows_env(program_dirs: Vec<PathBuf>) -> ToolEnv {
        let mut env = ToolEnv::for_test(OsFamily::Windows, None, Vec::new());
        env.windows_program_dirs = program_dirs;
        env
    }

    #[test]
    fn windows_program_files_discovers_makemkvcon_and_prefers_64_bit() {
        let root = temp_root("win-makemkv");
        let program_files = root.join("ProgramFiles");
        let program_files_x86 = root.join("ProgramFiles(x86)");
        // 32-bit copy in the secondary base, 64-bit copy in the primary one: the 64-bit
        // executable name wins regardless of base ordering.
        touch(&program_files_x86.join("MakeMKV").join("makemkvcon.exe"));
        touch(&program_files.join("MakeMKV").join("makemkvcon64.exe"));

        let env = windows_env(vec![program_files_x86.clone(), program_files.clone()]);
        let found = find_tool(Tool::MakeMkvCon, &env).expect("makemkvcon64.exe under ProgramFiles");
        assert_eq!(found.source, ToolSource::SystemDir);
        assert_eq!(
            found.path,
            program_files.join("MakeMKV").join("makemkvcon64.exe")
        );

        // The 32-bit executable name is still discovered when it is the only copy.
        let env_x86 = windows_env(vec![program_files_x86.clone()]);
        let found_x86 =
            find_tool(Tool::MakeMkvCon, &env_x86).expect("makemkvcon.exe under ProgramFiles(x86)");
        assert_eq!(found_x86.source, ToolSource::SystemDir);
        assert_eq!(
            found_x86.path,
            program_files_x86.join("MakeMKV").join("makemkvcon.exe")
        );

        // `PATH` keeps priority over system install directories.
        let bin = root.join("bin");
        touch(&bin.join("makemkvcon.exe"));
        let mut env_path = ToolEnv::for_test(OsFamily::Windows, None, vec![bin.clone()]);
        env_path.windows_program_dirs = vec![program_files_x86, program_files];
        let found_path = find_tool(Tool::MakeMkvCon, &env_path).expect("PATH copy");
        assert_eq!(found_path.source, ToolSource::Path);
        assert_eq!(found_path.path, bin.join("makemkvcon.exe"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_program_files_discovers_mkvtoolnix() {
        let root = temp_root("win-mkvtoolnix");
        let program_files = root.join("ProgramFiles");
        let tool_dir = program_files.join("MKVToolNix");
        touch(&tool_dir.join("mkvmerge.exe"));
        touch(&tool_dir.join("mkvpropedit.exe"));
        let env = windows_env(vec![program_files]);

        let merge = find_tool(Tool::MkvMerge, &env).expect("mkvmerge.exe under ProgramFiles");
        assert_eq!(merge.source, ToolSource::SystemDir);
        assert_eq!(merge.path, tool_dir.join("mkvmerge.exe"));
        let propedit =
            find_tool(Tool::MkvPropEdit, &env).expect("mkvpropedit.exe under ProgramFiles");
        assert_eq!(propedit.source, ToolSource::SystemDir);
        assert_eq!(propedit.path, tool_dir.join("mkvpropedit.exe"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_program_files_env_is_collected_and_deduplicated() {
        let root = temp_root("win-program-env");
        let program_files = root.join("Program Files");
        let env_map = EnvMap::from_pairs([
            ("ProgramFiles", program_files.to_string_lossy().into_owned()),
            (
                "ProgramFiles(x86)",
                program_files.to_string_lossy().to_uppercase(),
            ),
        ]);
        let paths = PlatformPaths::resolve(OsFamily::Windows, &env_map, &root.join("exe"));
        let env = ToolEnv::from_platform_paths(&paths, &env_map);
        assert_eq!(env.windows_program_dirs, vec![program_files.clone()]);
        assert!(env.windows_registry);

        // Non-Windows targets ignore `ProgramFiles*` and the registry entirely.
        let linux_paths = PlatformPaths::resolve(OsFamily::Linux, &env_map, &root.join("exe"));
        let linux_env = ToolEnv::from_platform_paths(&linux_paths, &env_map);
        assert!(linux_env.windows_program_dirs.is_empty());
        assert!(!linux_env.windows_registry);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_environments_never_inject_windows_program_dirs() {
        for env in [
            ToolEnv::for_test(OsFamily::Windows, None, Vec::new()),
            ToolEnv::for_test(OsFamily::Linux, None, Vec::new()),
            ToolEnv::default(),
        ] {
            assert!(
                env.windows_program_dirs.is_empty(),
                "test/default environments must stay hermetic"
            );
        }

        let mut env = ToolEnv::for_test(OsFamily::Windows, None, Vec::new());
        env.windows_program_dirs = vec![PathBuf::from("relative-program-files")];
        assert!(
            env.system_dirs_for(Tool::MakeMkvCon).is_empty(),
            "relative Program Files bases must be skipped"
        );
    }

    #[derive(Default)]
    struct MockRegistry {
        values: Vec<(String, String, String)>,
    }

    impl MockRegistry {
        fn with(mut self, key: &str, value: &str, data: &str) -> Self {
            self.values
                .push((key.to_string(), value.to_string(), data.to_string()));
            self
        }
    }

    impl RegistryLookup for MockRegistry {
        fn read_string(&self, key: &str, value: &str) -> Option<String> {
            self.values
                .iter()
                .find(|(entry_key, entry_value, _)| entry_key == key && entry_value == value)
                .map(|(_, _, data)| data.clone())
        }
    }

    /// Panics if consulted: proves hermetic environments never read the registry.
    struct PanicRegistry;

    impl RegistryLookup for PanicRegistry {
        fn read_string(&self, key: &str, value: &str) -> Option<String> {
            panic!("registry must not be read ({key} / {value})");
        }
    }

    #[cfg(windows)]
    #[test]
    fn mkvtoolnix_multi_install_priority_matches_chapter_commands() {
        let root = temp_root("mkvtoolnix-priority");
        let program_files = root.join("Program Files");
        let program_files_x86 = root.join("Program Files (x86)");
        let bin = root.join("path;with separator");
        let local = root.join("local");
        let exe_dir = root.join("exe");
        let registry_dir = root.join("Custom Install");
        let path = std::env::join_paths([&bin]).expect("quote PATH directory");
        let env = EnvMap::from_pairs([
            ("ProgramW6432", program_files.as_os_str()),
            ("ProgramFiles(x86)", program_files_x86.as_os_str()),
            ("PATH", path.as_os_str()),
            ("LOCALAPPDATA", local.as_os_str()),
        ]);
        let paths = PlatformPaths::resolve(OsFamily::Windows, &env, &exe_dir);
        let tool_env = ToolEnv::from_platform_paths(&paths, &env);
        let registry = MockRegistry::default().with(
            MKVTOOLNIX_UNINSTALL_KEYS[0],
            "InstallLocation",
            registry_dir.to_str().unwrap(),
        );

        let app = local.join("Blushift/deps/mkvtoolnix");
        let portable = exe_dir.join("data/deps/mkvtoolnix");
        let installs = [
            (
                program_files.join("MKVToolNix"),
                MkvToolNixSource::ProgramFiles,
                None,
            ),
            (
                program_files_x86.join("MKVToolNix"),
                MkvToolNixSource::ProgramFilesX86,
                None,
            ),
            (bin, MkvToolNixSource::Path, None),
            (app.clone(), MkvToolNixSource::AppDeps, None),
            (app.join("100.0"), MkvToolNixSource::AppDeps, Some("100.0")),
            (app.join("99.0"), MkvToolNixSource::AppDeps, Some("99.0")),
            (portable, MkvToolNixSource::PortableDeps, None),
            (registry_dir, MkvToolNixSource::Registry, None),
        ];

        for tool in [Tool::MkvMerge, Tool::MkvPropEdit] {
            let exe = tool.exe_names(OsFamily::Windows)[0];
            for (dir, _, _) in &installs {
                touch(&dir.join(exe));
            }
            for (dir, source, version_dir) in &installs {
                let reader: &dyn RegistryLookup = if *source == MkvToolNixSource::Registry {
                    &registry
                } else {
                    &PanicRegistry
                };
                let expected = dir.join(exe);
                let report = find_tool_with_registry(tool, &tool_env, reader).unwrap();
                assert_eq!(report.path, expected);
                assert_eq!(report.source, source.tool_source());
                assert_eq!(report.version_dir.as_deref(), *version_dir);
                let chapter = resolve_chapter_tool(
                    tool,
                    &paths,
                    &env,
                    registry_install_dirs(tool, &registry),
                );
                assert_eq!(chapter.unwrap(), (expected.clone(), *source));
                std::fs::remove_file(expected).expect("remove candidate");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_install_dirs_reads_documented_uninstall_values() {
        let registry = MockRegistry::default()
            .with(
                MAKEMKV_UNINSTALL_KEYS[0],
                "InstallLocation",
                r"D:\Apps\MakeMKV",
            )
            .with(
                MAKEMKV_UNINSTALL_KEYS[1],
                "UninstallString",
                r#""C:\Program Files\MakeMKV\uninst.exe" /S"#,
            )
            .with(
                MKVTOOLNIX_UNINSTALL_KEYS[0],
                "UninstallString",
                r"C:\Program Files\MKVToolNix\uninst.exe",
            )
            .with(
                MKVTOOLNIX_UNINSTALL_KEYS[0],
                "DisplayIcon",
                r#""C:\Program Files\MKVToolNix\mkvtoolnix-gui.exe",0"#,
            );

        assert_eq!(
            registry_install_dirs(Tool::MakeMkvCon, &registry),
            vec![
                PathBuf::from(r"D:\Apps\MakeMKV"),
                PathBuf::from(r"C:\Program Files\MakeMKV")
            ]
        );
        // Both MKVToolNix values point at the same directory and are deduplicated.
        assert_eq!(
            registry_install_dirs(Tool::MkvMerge, &registry),
            vec![PathBuf::from(r"C:\Program Files\MKVToolNix")]
        );
        assert!(registry_install_dirs(Tool::Mpv, &registry).is_empty());
        assert!(registry_install_dirs(Tool::Java, &registry).is_empty());
    }

    #[test]
    fn registry_path_parsing_ignores_unusable_values() {
        assert_eq!(
            registry_executable_path(r#""C:\Apps\A\uninst.exe" /S"#),
            Some(r"C:\Apps\A\uninst.exe")
        );
        assert_eq!(
            registry_executable_path(r"C:\Program Files\A\uninst.exe /S"),
            Some(r"C:\Program Files\A\uninst.exe")
        );
        assert_eq!(
            registry_executable_path(r#""C:\Apps\A\app.exe",0"#),
            Some(r"C:\Apps\A\app.exe")
        );
        assert_eq!(registry_executable_path(r"C:\Apps\A\readme.txt"), None);
        assert_eq!(registry_executable_path(""), None);
        assert_eq!(registry_executable_dir("MsiExec.exe /X{0000}"), None);
        assert_eq!(
            registry_executable_dir(r"C:\Apps\A\uninst.exe /S"),
            Some(PathBuf::from(r"C:\Apps\A"))
        );
        assert_eq!(registry_install_location("   "), None);
        assert_eq!(registry_install_location(r"%ProgramFiles%\MakeMKV"), None);
        assert_eq!(registry_install_location(r"relative\MakeMKV"), None);
        assert_eq!(
            registry_install_location(r#""D:\Apps\MakeMKV\"#),
            Some(PathBuf::from(r"D:\Apps\MakeMKV"))
        );
        assert!(same_windows_dir(
            Path::new(r"C:\Apps\MakeMKV"),
            Path::new("c:/apps/makemkv/")
        ));
        assert!(!same_windows_dir(
            Path::new(r"C:\Apps\MakeMKV"),
            Path::new(r"C:\Apps\MKVToolNix")
        ));
    }

    #[test]
    fn registry_install_dirs_reject_unexpanded_and_relative_values() {
        let registry = MockRegistry::default()
            .with(
                MAKEMKV_UNINSTALL_KEYS[1],
                "InstallLocation",
                r"%ProgramFiles%\MakeMKV",
            )
            .with(
                MAKEMKV_UNINSTALL_KEYS[1],
                "UninstallString",
                r"relative\uninst.exe",
            )
            .with(
                MAKEMKV_UNINSTALL_KEYS[1],
                "DisplayIcon",
                r"relative\icon.exe,0",
            );
        assert!(registry_install_dirs(Tool::MakeMkvCon, &registry).is_empty());
    }

    #[test]
    fn test_environments_never_read_the_registry() {
        let linux = ToolEnv::for_test(OsFamily::Linux, None, Vec::new());
        assert_eq!(
            find_tool_with_registry(Tool::MakeMkvCon, &linux, &PanicRegistry),
            None
        );

        let windows = ToolEnv::for_test(OsFamily::Windows, None, Vec::new());
        assert!(!windows.windows_registry);
        assert_eq!(
            find_tool_with_registry(Tool::MakeMkvCon, &windows, &PanicRegistry),
            None
        );

        // A caller may not force registry access on a non-Windows host: Linux behaviour
        // stays exactly as before.
        let mut linux_enabled = ToolEnv::for_test(OsFamily::Linux, None, Vec::new());
        linux_enabled.windows_registry = true;
        assert_eq!(
            find_tool_with_registry(Tool::MakeMkvCon, &linux_enabled, &PanicRegistry),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn registry_discovers_custom_makemkv_and_mkvtoolnix_directories() {
        let root = temp_root("registry-tools");
        let makemkv_dir = root.join("Custom Apps").join("MakeMKV");
        touch(&makemkv_dir.join("makemkvcon64.exe"));
        let mkvtoolnix_dir = root.join("Custom Apps").join("MKVToolNix");
        touch(&mkvtoolnix_dir.join("mkvmerge.exe"));
        touch(&mkvtoolnix_dir.join("mkvpropedit.exe"));

        let makemkv_command = format!(r#""{}" /S"#, makemkv_dir.join("uninst.exe").display());
        let mkvtoolnix_command = format!(r#""{}" /S"#, mkvtoolnix_dir.join("uninst.exe").display());
        let registry = MockRegistry::default()
            .with(
                MAKEMKV_UNINSTALL_KEYS[0],
                "UninstallString",
                &makemkv_command,
            )
            .with(
                MKVTOOLNIX_UNINSTALL_KEYS[0],
                "UninstallString",
                &mkvtoolnix_command,
            );

        let mut env = ToolEnv::for_test(OsFamily::Windows, None, Vec::new());
        env.windows_registry = true;

        let makemkv =
            find_tool_with_registry(Tool::MakeMkvCon, &env, &registry).expect("custom MakeMKV");
        assert_eq!(makemkv.source, ToolSource::Registry);
        assert_eq!(makemkv.path, makemkv_dir.join("makemkvcon64.exe"));

        let merge =
            find_tool_with_registry(Tool::MkvMerge, &env, &registry).expect("custom mkvmerge");
        assert_eq!(merge.source, ToolSource::Registry);
        assert_eq!(merge.path, mkvtoolnix_dir.join("mkvmerge.exe"));

        let propedit = find_tool_with_registry(Tool::MkvPropEdit, &env, &registry)
            .expect("custom mkvpropedit");
        assert_eq!(propedit.source, ToolSource::Registry);
        assert_eq!(propedit.path, mkvtoolnix_dir.join("mkvpropedit.exe"));

        // `DisplayIcon` alone (no InstallLocation/UninstallString) is sufficient.
        let icon_registry = MockRegistry::default().with(
            MKVTOOLNIX_UNINSTALL_KEYS[0],
            "DisplayIcon",
            &format!("{},0", mkvtoolnix_dir.join("mkvtoolnix-gui.exe").display()),
        );
        let merge = find_tool_with_registry(Tool::MkvMerge, &env, &icon_registry)
            .expect("mkvmerge via DisplayIcon");
        assert_eq!(merge.source, ToolSource::Registry);
        assert_eq!(merge.path, mkvtoolnix_dir.join("mkvmerge.exe"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn registry_keeps_explicit_app_deps_and_path_priority() {
        let root = temp_root("registry-priority");
        let registry_dir = root.join("RegistryMakeMKV");
        touch(&registry_dir.join("makemkvcon64.exe"));
        let registry_dir_value = registry_dir.to_string_lossy().into_owned();
        let registry = MockRegistry::default().with(
            MAKEMKV_UNINSTALL_KEYS[1],
            "InstallLocation",
            &registry_dir_value,
        );

        // An invalid explicit override must not fall back to the registry.
        let mut override_env = ToolEnv::for_test(OsFamily::Windows, None, Vec::new());
        override_env.windows_registry = true;
        override_env.overrides.insert(
            Tool::MakeMkvCon.id(),
            root.join("missing").join("makemkvcon.exe"),
        );
        assert_eq!(
            find_tool_with_registry(Tool::MakeMkvCon, &override_env, &registry),
            None
        );

        // App deps wins over the registry.
        let data_dir = root.join("data");
        touch(
            &data_dir
                .join("deps")
                .join("makemkv")
                .join("1.0")
                .join("makemkvcon.exe"),
        );
        let mut deps_env = ToolEnv::for_test(OsFamily::Windows, Some(data_dir), Vec::new());
        deps_env.windows_registry = true;
        let deps =
            find_tool_with_registry(Tool::MakeMkvCon, &deps_env, &registry).expect("app deps");
        assert_eq!(deps.source, ToolSource::AppDeps);

        // `PATH` wins even when the registry copy has the 64-bit executable name.
        let bin = root.join("bin");
        touch(&bin.join("makemkvcon.exe"));
        let mut path_env = ToolEnv::for_test(OsFamily::Windows, None, vec![bin.clone()]);
        path_env.windows_registry = true;
        let path =
            find_tool_with_registry(Tool::MakeMkvCon, &path_env, &registry).expect("PATH copy");
        assert_eq!(path.source, ToolSource::Path);
        assert_eq!(path.path, bin.join("makemkvcon.exe"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn registry_preserves_64_bit_executable_priority_across_system_dirs() {
        let root = temp_root("registry-64-priority");
        let registry_dir = root.join("RegistryMakeMKV");
        touch(&registry_dir.join("makemkvcon.exe"));
        let program_files = root.join("ProgramFiles");
        touch(&program_files.join("MakeMKV").join("makemkvcon64.exe"));

        let registry_dir_value = registry_dir.to_string_lossy().into_owned();
        let registry = MockRegistry::default().with(
            MAKEMKV_UNINSTALL_KEYS[1],
            "InstallLocation",
            &registry_dir_value,
        );
        let mut env = ToolEnv::for_test(OsFamily::Windows, None, Vec::new());
        env.windows_registry = true;
        env.windows_program_dirs = vec![program_files.clone()];

        let found = find_tool_with_registry(Tool::MakeMkvCon, &env, &registry)
            .expect("64-bit copy under Program Files");
        assert_eq!(found.source, ToolSource::SystemDir);
        assert_eq!(
            found.path,
            program_files.join("MakeMKV").join("makemkvcon64.exe")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
