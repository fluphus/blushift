//! 探测环境快照与候选路径解析（纯文件系统元数据，不读盘、不运行外部程序）。
//!
//! 为什么需要 `ProbeEnv`：探测逻辑如果直接读 `std::env` / 固定 `C:\` 路径，就无法在
//! 无用户环境的 CI / 单测里验证。这里把「当前进程环境」收敛成一个可注入的快照：
//! - 生产： [`ProbeEnv::from_process`]（读环境变量、当前 exe 目录、开发期 hint）；
//! - 测试： [`ProbeEnv::for_test`]（全部指向临时目录，`allow_version_probe = false`，
//!   **保证测试既不执行外部程序、也不触碰真实用户 deps 目录**）。

use std::path::{Path, PathBuf};

/// 探测所需的环境快照（全部只读）。
#[derive(Debug, Clone, Default)]
pub struct ProbeEnv {
    /// 当前可执行文件所在目录（便携布局 `<exe>\data\deps\...` 的基准）。
    pub exe_dir: PathBuf,
    /// `%LOCALAPPDATA%`（用户态依赖根 `%LOCALAPPDATA%\Blushift` 的基准）。
    pub local_app_data: Option<PathBuf>,
    /// `%APPDATA%`（KEYDB 的 `%APPDATA%\aacs\KEYDB.cfg` 基准）。
    pub app_data: Option<PathBuf>,
    /// `%ProgramData%`（KEYDB 的系统级 `aacs\KEYDB.cfg` 基准；缺省用 `C:\ProgramData`）。
    pub program_data: Option<PathBuf>,
    /// `%ProgramFiles%`（MakeMKV 默认安装目录的基准）。
    pub program_files: Option<PathBuf>,
    /// `%ProgramFiles(x86)%`（32 位 MakeMKV 默认安装目录的基准）。
    pub program_files_x86: Option<PathBuf>,
    /// `%USERPROFILE%`（用户目录；KEYDB 兜底同步目标 `%USERPROFILE%\.MakeMKV\KEYDB.cfg` 的基准）。
    ///
    /// 测试快照也指向临时目录（`<root>/home`），保证单测**绝不写真实用户目录**。
    pub user_profile: Option<PathBuf>,
    /// `JAVA_HOME`（已去除空值/首尾空白）。
    pub java_home: Option<PathBuf>,
    /// `PATH` 拆分后的目录列表（只做 `is_file` 检查，不执行）。
    pub path_dirs: Vec<PathBuf>,
    /// 开发期 mpv 提示：`<repo>\.scratch\mpv-full\mpv.exe`（仅 debug 构建且不自动扫描目录）。
    pub dev_mpv_hint: Option<PathBuf>,
    /// 是否允许运行**只读版本命令**（仅 `mpv.exe --version`）。
    ///
    /// 测试必须为 `false`；探测的其余部分（文件/注册表）不受此开关影响。
    pub allow_version_probe: bool,
}

impl ProbeEnv {
    /// 从当前进程环境收集快照（生产路径；不执行任何外部程序）。
    pub fn from_process() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let env_path = |name: &str| {
            std::env::var_os(name).and_then(|value| {
                // 系统环境变量偶有首尾空白（手改注册表/脚本拼接），按注释承诺 trim 后再用。
                let text = value.to_string_lossy();
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(trimmed))
                }
            })
        };
        let java_home = env_path("JAVA_HOME");
        let path_dirs = std::env::var_os("PATH")
            .map(|value| split_path_dirs(&value))
            .unwrap_or_default();
        let dev_mpv_hint = dev_mpv_hint_from_manifest_dir();

        // Windows：沿用 `%LOCALAPPDATA%` / `%APPDATA%` / `%USERPROFILE%`（行为与改造前完全一致）。
        #[cfg(windows)]
        let (local_app_data, app_data, user_profile) = (
            env_path("LOCALAPPDATA"),
            env_path("APPDATA"),
            env_path("USERPROFILE"),
        );
        // Linux/其它 Unix：回退到 XDG Base Directory。否则 Linux GUI 的设置/日志/WebUI/deps/
        // KEYDB 都会因为 `LOCALAPPDATA` 不存在而报 `[ENV_UNAVAILABLE] %LOCALAPPDATA% 未设置`。
        #[cfg(not(windows))]
        let (user_profile, local_app_data, app_data) = xdg_user_dirs(
            env_path("HOME"),
            env_path("XDG_DATA_HOME"),
            env_path("XDG_CONFIG_HOME"),
        );

        #[cfg(windows)]
        let (program_data, program_files, program_files_x86) = (
            env_path("ProgramData").or_else(|| Some(PathBuf::from(r"C:\ProgramData"))),
            env_path("ProgramFiles").or_else(|| Some(PathBuf::from(r"C:\Program Files"))),
            env_path("ProgramFiles(x86)")
                .or_else(|| Some(PathBuf::from(r"C:\Program Files (x86)"))),
        );
        // Linux 没有 Program Files / ProgramData 概念：保持 `None`（依赖探测会跳过这些根，
        // 改为检查系统包管理器目录，见 `makemkv::default_install_dirs`）。
        #[cfg(not(windows))]
        let (program_data, program_files, program_files_x86) =
            (None::<PathBuf>, None::<PathBuf>, None::<PathBuf>);

        Self {
            exe_dir,
            local_app_data,
            app_data,
            program_data,
            program_files,
            program_files_x86,
            user_profile,
            java_home,
            path_dirs,
            dev_mpv_hint,
            allow_version_probe: true,
        }
    }

    /// 测试用快照：所有目录都落在 `root` 下，禁止执行外部程序。
    ///
    /// 目录约定（测试代码可自行创建对应文件）：
    /// - `<root>/local` → `%LOCALAPPDATA%`
    /// - `<root>/roaming` → `%APPDATA%`
    /// - `<root>/programdata` → `%ProgramData%`
    /// - `<root>/programfiles` / `<root>/programfilesx86` → `%ProgramFiles%` / `%ProgramFiles(x86)%`
    /// - `<root>/home` → `%USERPROFILE%`（`.MakeMKV` 兜底同步的测试基准）
    /// - `<root>/app` → exe 目录
    /// - `<root>/pathbin` → PATH 目录
    pub fn for_test(root: &Path) -> Self {
        Self {
            exe_dir: root.join("app"),
            local_app_data: Some(root.join("local")),
            app_data: Some(root.join("roaming")),
            program_data: Some(root.join("programdata")),
            program_files: Some(root.join("programfiles")),
            program_files_x86: Some(root.join("programfilesx86")),
            user_profile: Some(root.join("home")),
            java_home: None,
            path_dirs: vec![root.join("pathbin")],
            dev_mpv_hint: None,
            allow_version_probe: false,
        }
    }

    /// `%LOCALAPPDATA%\Blushift`（用户态依赖/数据根）。
    pub fn blushift_root(&self) -> Option<PathBuf> {
        self.local_app_data
            .as_ref()
            .map(|base| base.join("Blushift"))
    }

    /// 用户态依赖根 `%LOCALAPPDATA%\Blushift\deps`。
    pub fn deps_root(&self) -> Option<PathBuf> {
        self.blushift_root().map(|root| root.join("deps"))
    }

    /// 便携数据根 `<exe>\data`（安装包内置依赖/数据的基准）。
    pub fn portable_data_dir(&self) -> PathBuf {
        self.exe_dir.join("data")
    }

    /// 便携依赖根 `<exe>\data\deps`。
    pub fn portable_deps_root(&self) -> PathBuf {
        self.portable_data_dir().join("deps")
    }

    /// `<component>` 在所有布局下的候选根（用户态优先，其次便携）。
    ///
    /// 返回顺序即探测优先级；重复路径会去重。
    pub fn component_roots(&self, component: &str) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(deps) = self.deps_root() {
            roots.push(deps.join(component));
        }
        roots.push(self.portable_deps_root().join(component));
        roots.dedup();
        roots
    }

    /// 私有数据目录候选（KEYDB 私有副本等）：`%LOCALAPPDATA%\Blushift\data`、`<exe>\data`。
    pub fn data_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(root) = self.blushift_root() {
            dirs.push(root.join("data"));
        }
        dirs.push(self.portable_data_dir());
        dirs.dedup();
        dirs
    }
}

/// 解析 Unix 用户目录（XDG Base Directory），返回 `(user_profile, local_app_data, app_data)`。
///
/// - `local_app_data`（应用数据/依赖根）= `$XDG_DATA_HOME`（**仅绝对路径**）；
///   否则回退 `$HOME/.local/share`；
/// - `app_data`（KEYDB 的 AACS 目录）= `$XDG_CONFIG_HOME`（**仅绝对路径**）；
///   否则回退 `$HOME/.config`；
/// - XDG 规范要求变量值是绝对路径：**相对路径必须忽略**，否则会随 CWD 漂移、探测读写错目录。
///
/// 纯函数（不读环境变量、不碰文件系统），Windows 构建上也能单测。
#[cfg_attr(windows, allow(dead_code))] // 生产只有 Unix 分支调用；Windows 上由单测覆盖
pub fn xdg_user_dirs(
    home: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
    let absolute = |path: Option<PathBuf>| path.filter(|dir| dir.is_absolute());
    let local_app_data = absolute(xdg_data_home)
        .or_else(|| home.as_ref().map(|home| home.join(".local").join("share")));
    let app_data =
        absolute(xdg_config_home).or_else(|| home.as_ref().map(|home| home.join(".config")));
    (home, local_app_data, app_data)
}

/// 开发期 mpv 提示路径（`<repo>\.scratch\mpv-full\mpv.exe`）。
///
/// 仅 debug 构建返回；**只计算路径、不扫描目录**（`.scratch` 可能很大）。
fn dev_mpv_hint_from_manifest_dir() -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    // `CARGO_MANIFEST_DIR` = `<repo>/app/src-tauri`；向上两级是仓库根。
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest.parent()?.parent()?;
    Some(workspace.join(".scratch").join("mpv-full").join("mpv.exe"))
}

/// 拆分 `PATH` 环境变量值（过滤空段）。
///
/// Windows 的 `PATH` 允许 `;` 分隔且常见 `;;`/末尾 `;`；`split_paths` 会产出空 `PathBuf`，
/// 而 `PathBuf::new().join("mpv.exe")` 是**相对路径**，会命中当前工作目录：
/// 既不符合 Windows 搜索语义，也存在 CWD 劫持风险。因此统一在这里过滤。
pub fn split_path_dirs(value: &std::ffi::OsStr) -> Vec<PathBuf> {
    std::env::split_paths(value)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect()
}

/// 列出目录下的直接子目录（只读一层，不递归、不读文件内容）。
///
/// - 目录不存在/无权限 → 空 `Vec`；
/// - NTFS symlink / junction（`mklink /D`、Scoop shim 目录）：`file_type()` 不是目录，但目标可能是
///   目录，需要跟随一次（单层遍历，不存在递归成环风险）。
pub fn subdirectories(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let is_directory = match entry.file_type() {
            Ok(kind) if kind.is_dir() => true,
            Ok(kind) if kind.is_symlink() => entry.path().is_dir(),
            _ => false,
        };
        if is_directory {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    dirs
}

/// 在 `<component_root>/<version>/<exe_name>` 布局中找**最高版本**的可执行文件。
///
/// 只枚举 `component_root` 一层子目录（如 `deps\mpv\0.42.0\`），不扫描大目录。
/// 返回 `(exe_path, version_dir_name)`。
pub fn newest_versioned_exe(component_root: &Path, exe_name: &str) -> Option<(PathBuf, String)> {
    let mut candidates: Vec<(crate::deps::version::Version, PathBuf, String)> = Vec::new();
    for dir in subdirectories(component_root) {
        let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(version) = crate::deps::version::Version::parse(name) else {
            continue;
        };
        let exe = dir.join(exe_name);
        if exe.is_file() {
            candidates.push((version, exe, name.to_string()));
        }
    }
    candidates.sort_by(|left, right| {
        left.0
            .cmp_numeric(&right.0)
            .then_with(|| left.2.cmp(&right.2))
    });
    candidates.pop().map(|(_, exe, version)| (exe, version))
}

/// 在 PATH 目录列表中查找文件（只做 `is_file`，**不执行**）。
///
/// 空目录项（`PATH` 里的 `;;`）会被跳过：空 `PathBuf` 拼出的相对路径会命中当前工作目录。
pub fn find_in_path(path_dirs: &[PathBuf], file_name: &str) -> Option<PathBuf> {
    path_dirs
        .iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(file_name))
        .find(|candidate| candidate.is_file())
}

/// 文件大小（字节，仅元数据）；不存在/无权限/**不是普通文件** → `None`。
pub fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
}

/// 修改时间（仅元数据）；不存在/无权限/不是普通文件 → `None`。
pub fn modified_time(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.is_file())?
        .modified()
        .ok()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    #[test]
    fn for_test_is_hermetic() {
        let root = TempDir::new("probe-env");
        let env = ProbeEnv::for_test(root.path());
        assert_eq!(env.local_app_data, Some(root.path().join("local")));
        assert_eq!(env.app_data, Some(root.path().join("roaming")));
        assert_eq!(env.program_data, Some(root.path().join("programdata")));
        assert_eq!(env.program_files, Some(root.path().join("programfiles")));
        assert_eq!(
            env.program_files_x86,
            Some(root.path().join("programfilesx86"))
        );
        assert_eq!(env.user_profile, Some(root.path().join("home")));
        assert_eq!(env.exe_dir, root.path().join("app"));
        assert!(env.java_home.is_none());
        assert!(env.dev_mpv_hint.is_none());
        assert!(!env.allow_version_probe, "测试环境必须禁止执行外部程序");
    }

    #[cfg(windows)]
    #[test]
    fn layout_roots_are_derived_from_windows_conventions() {
        let env = ProbeEnv {
            local_app_data: Some(PathBuf::from(r"C:\Users\me\AppData\Local")),
            exe_dir: PathBuf::from(r"D:\Apps\Blushift"),
            ..ProbeEnv::default()
        };
        assert_eq!(
            env.blushift_root().unwrap(),
            PathBuf::from(r"C:\Users\me\AppData\Local\Blushift")
        );
        assert_eq!(
            env.deps_root().unwrap(),
            PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\deps")
        );
        assert_eq!(
            env.portable_deps_root(),
            PathBuf::from(r"D:\Apps\Blushift\data\deps")
        );
        assert_eq!(
            env.component_roots("mpv"),
            vec![
                PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\deps\mpv"),
                PathBuf::from(r"D:\Apps\Blushift\data\deps\mpv"),
            ]
        );
    }

    #[test]
    fn newest_versioned_exe_picks_highest_semver_dir() {
        let root = TempDir::new("newest-exe");
        for version in ["0.38.0", "0.42.0", "0.41.0", "not-a-version"] {
            let dir = root.path().join(version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("mpv.exe"), b"stub").unwrap();
        }
        // 非版本目录/空目录应被忽略。
        std::fs::create_dir_all(root.path().join("junk")).unwrap();

        let (exe, version) = newest_versioned_exe(root.path(), "mpv.exe").unwrap();
        assert_eq!(version, "0.42.0");
        assert_eq!(exe, root.path().join("0.42.0").join("mpv.exe"));
    }

    #[test]
    fn newest_versioned_exe_requires_exe_and_handles_missing_root() {
        let root = TempDir::new("newest-exe-missing");
        std::fs::create_dir_all(root.path().join("0.42.0")).unwrap(); // 目录存在但没有 exe
        assert!(newest_versioned_exe(root.path(), "mpv.exe").is_none());
        assert!(newest_versioned_exe(&root.path().join("nope"), "mpv.exe").is_none());
    }

    #[test]
    fn subdirectories_only_lists_directories_and_sorted() {
        let root = TempDir::new("subdirs");
        std::fs::create_dir_all(root.path().join("b")).unwrap();
        std::fs::create_dir_all(root.path().join("a")).unwrap();
        std::fs::write(root.path().join("file.txt"), b"x").unwrap();

        let names: Vec<String> = subdirectories(root.path())
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
        assert!(subdirectories(&root.path().join("nope")).is_empty());
    }

    #[test]
    fn find_in_path_checks_files_only() {
        let root = TempDir::new("path-lookup");
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("tool.exe"), b"stub").unwrap();
        // first 里放一个同名目录：不应命中。
        std::fs::create_dir_all(first.join("tool.exe")).unwrap();

        let dirs = vec![first, second];
        assert_eq!(
            find_in_path(&dirs, "tool.exe"),
            Some(root.path().join("second").join("tool.exe"))
        );
        assert!(find_in_path(&dirs, "nope.exe").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn split_path_dirs_drops_empty_segments() {
        // Windows 上 `;;`/末尾 `;` 会产生空项；空项拼出的相对路径会命中 CWD。
        let value = std::ffi::OsString::from(r"C:\a;;C:\b;");
        let dirs = split_path_dirs(&value);
        assert_eq!(
            dirs,
            vec![PathBuf::from(r"C:\a"), PathBuf::from(r"C:\b")],
            "空段必须被过滤"
        );
        assert!(split_path_dirs(&std::ffi::OsString::from(";;")).is_empty());
    }

    #[test]
    fn find_in_path_skips_empty_directory_entries() {
        // 空目录项 + 不存在的文件名：不能因为 join 出相对路径而误命中当前工作目录。
        let empty = PathBuf::new();
        assert_eq!(
            find_in_path(
                std::slice::from_ref(&empty),
                "blushift-nonexistent-probe.exe"
            ),
            None
        );
        // 有真实命中项时也不受前面的空项影响。
        let root = TempDir::new("path-empty-entry");
        root.write("bin/tool.exe", b"stub");
        let dirs = vec![empty, root.path().join("bin")];
        assert_eq!(
            find_in_path(&dirs, "tool.exe"),
            Some(root.path().join("bin").join("tool.exe"))
        );
    }

    #[test]
    fn file_metadata_helpers() {
        let root = TempDir::new("metadata");
        let file = root.path().join("f.bin");
        std::fs::write(&file, b"12345").unwrap();
        assert_eq!(file_size(&file), Some(5));
        assert!(modified_time(&file).is_some());
        assert_eq!(file_size(&root.path().join("nope")), None);
        assert_eq!(modified_time(&root.path().join("nope")), None);
        // 同名目录不是文件：大小/修改时间都必须返回 None（keydb 依赖该语义）。
        let directory = root.path().join("dir-as-file");
        std::fs::create_dir_all(&directory).unwrap();
        assert_eq!(file_size(&directory), None);
        assert_eq!(modified_time(&directory), None);
    }

    /// 构造**当前平台**的绝对路径（Windows `C:\...`；Unix `/...`），让 XDG 纯逻辑单测跨平台可跑。
    fn absolute_path(parts: &[&str]) -> PathBuf {
        #[cfg(windows)]
        let mut path = PathBuf::from(r"C:\");
        #[cfg(not(windows))]
        let mut path = PathBuf::from("/");
        for part in parts {
            path.push(part);
        }
        path
    }

    #[test]
    fn xdg_user_dirs_resolve_xdg_and_home_fallbacks() {
        let home = absolute_path(&["home", "me"]);

        // 无 XDG 变量 → `$HOME/.local/share` 与 `$HOME/.config`。
        let (profile, local, config) = xdg_user_dirs(Some(home.clone()), None, None);
        assert_eq!(profile, Some(home.clone()));
        assert_eq!(local, Some(home.join(".local").join("share")));
        assert_eq!(config, Some(home.join(".config")));

        // XDG 绝对路径优先，且两个变量互不影响。
        let xdg_data = absolute_path(&["srv", "data"]);
        let xdg_config = absolute_path(&["srv", "config"]);
        let (_, local, config) = xdg_user_dirs(Some(home.clone()), Some(xdg_data.clone()), None);
        assert_eq!(local, Some(xdg_data.clone()));
        assert_eq!(config, Some(home.join(".config")));
        let (_, local, config) = xdg_user_dirs(Some(home.clone()), None, Some(xdg_config.clone()));
        assert_eq!(local, Some(home.join(".local").join("share")));
        assert_eq!(config, Some(xdg_config.clone()));

        // 相对 XDG 路径必须忽略（XDG 规范要求绝对路径）。
        let relative_xdg = PathBuf::from("relative").join("xdg");
        let (_, local, config) = xdg_user_dirs(
            Some(home.clone()),
            Some(relative_xdg.clone()),
            Some(relative_xdg.clone()),
        );
        assert_eq!(local, Some(home.join(".local").join("share")));
        assert_eq!(config, Some(home.join(".config")));

        // 没有 HOME：绝对 XDG 仍可用；相对 XDG 仍被忽略。
        let (profile, local, config) = xdg_user_dirs(None, Some(xdg_data.clone()), None);
        assert_eq!(profile, None);
        assert_eq!(local, Some(xdg_data));
        assert_eq!(config, None);
        let (profile, local, config) = xdg_user_dirs(None, None, Some(relative_xdg));
        assert_eq!((profile, local, config), (None, None, None));
    }

    #[test]
    fn split_path_dirs_splits_platform_separator_and_drops_empty() {
        // `std::env::split_paths` 的平台分隔符：Windows `;`、Unix `:`。
        let separator = if cfg!(windows) { ';' } else { ':' };
        let raw = format!("first{separator}{separator}second{separator}");
        assert_eq!(
            split_path_dirs(std::ffi::OsStr::new(&raw)),
            vec![PathBuf::from("first"), PathBuf::from("second")],
            "空段必须被过滤（{separator:?} 分隔）"
        );
    }

    /// Linux GUI 关键回归：`HOME` 存在时必须推导出 `LOCALAPPDATA`/`APPDATA` 等价目录，
    /// 否则设置/日志/WebUI/deps/KEYDB 全部会报 `[ENV_UNAVAILABLE]`。
    #[cfg(not(windows))]
    #[test]
    fn from_process_on_unix_falls_back_to_xdg_directories() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return; // 极端环境没有 HOME：不把宿主环境当成断言。
        };
        let env = ProbeEnv::from_process();
        assert_eq!(env.user_profile, Some(home.clone()));
        assert_eq!(
            env.local_app_data,
            Some(
                std::env::var_os("XDG_DATA_HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .unwrap_or_else(|| home.join(".local").join("share"))
            )
        );
        assert_eq!(
            env.app_data,
            Some(
                std::env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .unwrap_or_else(|| home.join(".config"))
            )
        );
        assert!(env.program_data.is_none());
        assert!(env.program_files.is_none());
        assert!(env.program_files_x86.is_none());
        assert!(env.blushift_root().is_some());
        assert!(env.deps_root().is_some());
    }

    /// 目录联接/symlink 的 `file_type()` 不是 `is_dir()`；`subdirectories` 应跟随一次。
    ///
    /// 创建 symlink 需要 `SeCreateSymbolicLinkPrivilege`（开发者模式/管理员）；无法创建时跳过。
    #[cfg(windows)]
    #[test]
    fn subdirectories_follows_directory_symlinks_when_creatable() {
        let root = TempDir::new("subdirs-symlink");
        let target = root.mkdir("real-target");
        let parent = root.mkdir("scan");
        let link = parent.join("linked-dir");
        if std::os::windows::fs::symlink_dir(&target, &link).is_err() {
            return; // 无权限创建符号链接：跳过（不影响其它断言）。
        }
        let dirs = subdirectories(&parent);
        assert!(dirs.contains(&link), "应跟随目录符号链接: {dirs:?}");
    }
}
