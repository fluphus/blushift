//! MakeMKV 探测（外部进程，**只探测、不捆绑、不安装、不运行**）。
//!
//! 探测顺序（`docs/DEPENDENCIES.md`）：
//! ① `HKLM\SOFTWARE\WOW6432Node\...\Uninstall\MakeMKV`（DisplayVersion + InstallLocation /
//!    UninstallString 推导目录）→ ② 64 位视图卸载项 → ③ 默认安装目录
//! `C:\Program Files (x86)\MakeMKV` / `C:\Program Files\MakeMKV` → ④ PATH；
//! `HKCU\Software\MakeMKV` 作为「安装痕迹」兜底（可能只有激活信息，没有路径）。
//!
//! R71（Phase 2-lite）加固：找到安装后对 `makemkvcon64.exe` 做**只读结构校验**——
//! - [`pe::arch_of`] 必须为 x64（32 位/ARM/损坏映像 → `Warn`，不误报 `Ok`）；
//! - [`pe::version_info`] 解析 PE 版本资源，**优先于注册表 `DisplayVersion`**（便携安装无注册表
//!   场景仍能确认版本；两者不一致时以 PE 资源为准并在 detail 注明注册表旧值）；
//! - detail 记录 `path / version / 版本来源 / arch / sha256`（makemkvcon64.exe 约 5.4 MB，
//!   sha256 为 best-effort：超过 [`MAX_SHA256_FILE_BYTES`] 或读取失败则不计算、留「未计算」）。
//!
//! 本模块只读：注册表读取走 [`RegistryReader`]，文件系统只做存在性/PE 头/版本资源读取，
//! **从不执行** `makemkvcon64.exe`（真实 `makemkvcon -r info` 属 M0/M2 光驱窗口，且用户抓盘期间禁止）。

use std::path::{Path, PathBuf};

use super::env::{self, ProbeEnv};
use super::pe;
use super::registry::{self, Hive, RegistryReader};
use super::version;
#[cfg(windows)]
use super::version::VersionStatus;
use super::{ProbeResult, ProbeState};

/// 探测结果 id。
pub const ID: &str = "makemkv";
/// `blues.jar`（MakeMKV 的 BD-J 引擎判定资源）的探测结果 id。
pub const BLUES_JAR_ID: &str = "makemkv_blues_jar";
/// 可执行文件名（Windows 64 位 CLI）。
#[cfg(windows)]
pub const EXE_NAME: &str = "makemkvcon64.exe";
/// 可执行文件名（Linux 发行版包 `makemkv-bin` 的 `makemkvcon`）。
#[cfg(not(windows))]
pub const EXE_NAME: &str = "makemkvcon";
/// LibMMBD 桥接 DLL 名（从 MakeMKV 目录复制到 mpv 目录，见 [`super::libmmbd`]）。
pub const LIBMMBD_DLL: &str = "libmmbd64.dll";
/// BD-J 引擎判定用 jar（随 MakeMKV 安装目录，M0 待实测其在 libmmbd 路径中的作用）。
pub const BLUES_JAR: &str = "blues.jar";
/// MakeMKV 自带的 SDF/LibreDrive 诊断工具（只检查存在，不执行；见 [`super::sdf`]）。
pub const SDF_TOOL: &str = "sdftool.exe";
/// Linux 包管理器安装目录（`/usr/local/bin` 优先于发行版维护的 `/usr/bin`）。
///
/// Windows 构建也保留该常量（`default_install_dirs` 只在 Unix 分支使用），
/// 以便纯逻辑单测在 Windows 上也能验证 Linux 发现顺序。
#[cfg_attr(windows, allow(dead_code))]
pub const LINUX_BIN_DIRS: [&str; 2] = ["/usr/local/bin", "/usr/bin"];
/// 最低版本：≥ v2.0.0（UHD 解密能力与版本强相关，本机实测 v2.0.0）。
pub const MIN_VERSION: &str = "2.0.0";
/// `makemkvcon64.exe` 计算 SHA256 的字节上限（best-effort；避免探测时读取异常大文件）。
///
/// 真实 MakeMKV 2.0.0 的 `makemkvcon64.exe` 约 5.4 MB，远小于该上限。
pub const MAX_SHA256_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// MakeMKV 安装来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallSource {
    /// 32 位视图卸载项（x64 Windows 上的常见安装）。
    RegistryWow6432,
    /// 64 位视图卸载项（安装到 `Program Files` 时）。
    Registry64,
    /// 默认安装目录。
    DefaultDir,
    /// PATH。
    Path,
}

impl InstallSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::RegistryWow6432 => "注册表卸载项（32 位视图）",
            Self::Registry64 => "注册表卸载项（64 位视图）",
            Self::DefaultDir => "默认安装目录",
            Self::Path => "PATH",
        }
    }
}

/// 已定位的 MakeMKV 安装。
#[derive(Debug, Clone)]
pub struct MakeMkvInstall {
    /// 安装目录（含 `makemkvcon64.exe`）。
    pub dir: PathBuf,
    /// `makemkvcon64.exe`。
    pub exe: PathBuf,
    /// 注册表 `DisplayVersion` 解析后的版本（可能 `None`）。
    ///
    /// R71 起**不再是唯一版本来源**：优先用 [`Self::exe_version`]（PE 版本资源，覆盖便携安装），
    /// 两者都不可用时才判定「版本未知」。请用 [`Self::effective_version`] 取有效版本。
    pub version: Option<String>,
    /// 探测来源。
    pub source: InstallSource,
    /// 同目录 `libmmbd64.dll`（存在时）。
    pub libmmbd: Option<PathBuf>,
    /// 同目录 `blues.jar`（存在时）。
    pub blues_jar: Option<PathBuf>,
    /// 同目录 `sdftool.exe`（LibreDrive/SDF 诊断工具，存在时）。
    pub sdftool: Option<PathBuf>,
    /// `makemkvcon64.exe` 的 PE 架构（只读解析；无法解析 → `None`）。探测时填充。
    pub exe_arch: Option<pe::PeArch>,
    /// `makemkvcon64.exe` 的 PE 版本资源版本（已规范化，如 `"2.0.0"`；无/非法 → `None`）。
    /// 探测时填充，优先于注册表 `DisplayVersion`。
    pub exe_version: Option<String>,
    /// `makemkvcon64.exe` 字节数（探测时填充，best-effort）。
    pub exe_bytes: Option<u64>,
    /// `makemkvcon64.exe` SHA256（探测时填充；文件过大/读取失败 → `None`）。
    pub exe_sha256: Option<String>,
}

impl MakeMkvInstall {
    /// 有效版本：**PE 版本资源优先**，回退注册表 `DisplayVersion`（便携安装无注册表场景）。
    pub fn effective_version(&self) -> Option<&str> {
        self.exe_version.as_deref().or(self.version.as_deref())
    }
}

/// MakeMKV 探测报告。
#[derive(Debug)]
pub struct MakemkvProbeReport {
    /// 找到的安装（`None` 表示无路径可用的安装）。
    pub install: Option<MakeMkvInstall>,
    /// 注册表里是否存在安装痕迹（`HKCU\Software\MakeMKV` / 卸载项）。
    pub traces_present: bool,
    /// MakeMKV 本体探测结果。
    pub result: ProbeResult,
    /// blues.jar 探测结果。
    pub blues_jar: ProbeResult,
}

/// 默认安装目录（**只从 [`ProbeEnv`] 取 ProgramFiles 根**）。
///
/// Windows 快照缺省时返回空：禁止回退宿主机 `C:\Program Files*` 字面量——`ProbeEnv::default()`
/// 与测试夹具不应触碰真实用户环境；生产入口 [`ProbeEnv::from_process`] 已自带 `C:\Program Files*`
/// 默认值，所以正常探测行为不变。
///
/// Linux 上 `makemkv-bin` 把 `makemkvcon` 直接装进系统 bin 目录，因此这里追加
/// `/usr/local/bin`、`/usr/bin`（已在 `PATH` 中的不重复追加）。
pub fn default_install_dirs(env: &ProbeEnv) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(root) = env.program_files_x86.as_ref() {
        dirs.push(root.join("MakeMKV"));
    }
    if let Some(root) = env.program_files.as_ref() {
        dirs.push(root.join("MakeMKV"));
    }
    #[cfg(not(windows))]
    {
        // Linux：系统包安装位置（`PATH` 缺失/被裁剪时仍能找到 makemkvcon）。
        dirs.extend(linux_bin_candidates(&env.path_dirs));
    }
    dirs.dedup();
    dirs
}

/// Linux 系统 bin 候选：`/usr/local/bin`、`/usr/bin`（已在 `path_dirs` 里的跳过）。
///
/// 纯函数；Windows 构建也保留，便于单测在 Windows 上验证 Linux 发现逻辑。
#[cfg_attr(windows, allow(dead_code))] // 生产仅 Unix 分支调用；由单测覆盖
pub fn linux_bin_candidates(path_dirs: &[PathBuf]) -> Vec<PathBuf> {
    LINUX_BIN_DIRS
        .iter()
        .map(PathBuf::from)
        .filter(|dir| !path_dirs.iter().any(|existing| existing == dir))
        .collect()
}

/// 从卸载命令推导安装目录（纯函数，便于单测）。
///
/// 支持：
/// - `"C:\Program Files (x86)\MakeMKV\uninst.exe" /S` → `C:\Program Files (x86)\MakeMKV`
/// - `C:\Program Files\MakeMKV\uninst.exe`（无引号、路径含空格）→ 父目录
/// - `MsiExec.exe /X{...}` / 空串 / 非 exe → `None`
pub fn derive_install_dir_from_uninstall_string(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let exe_part = if let Some(stripped) = trimmed.strip_prefix('"') {
        let end = stripped.find('"')?;
        &stripped[..end]
    } else {
        // 未加引号：取到第一个 `.exe` 结尾（路径可能含空格；参数在 exe 之后）。
        let lower = trimmed.to_ascii_lowercase();
        let idx = lower.find(".exe")?;
        trimmed.get(..idx + 4)?
    };
    let path = Path::new(exe_part.trim());
    if !path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("exe"))
        .unwrap_or(false)
    {
        return None;
    }
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

/// 定位 MakeMKV 安装（纯只读；不执行 makemkvcon）。
///
/// 卸载项处理要点（审查 Major ⑫）：
/// - `InstallLocation` 与 `UninstallString` 推导目录**都尝试**（前者失效时后者兜底）；
/// - 注册表版本只在与命中目录对应的卸载项一致时才套用，避免**失效卸载项的
///   `DisplayVersion` 张冠李戴**到默认目录/PATH 安装。
pub fn locate(registry: &dyn RegistryReader, env: &ProbeEnv) -> Option<MakeMkvInstall> {
    let uninstall_keys = [
        (
            registry::paths::MAKEMKV_UNINSTALL_WOW6432,
            InstallSource::RegistryWow6432,
        ),
        (
            registry::paths::MAKEMKV_UNINSTALL_64,
            InstallSource::Registry64,
        ),
    ];

    // 注册表声明的「目录 + 版本」，供默认目录/PATH 命中时核对（只有目录一致才沿用版本）。
    let mut registry_dirs: Vec<(PathBuf, Option<String>)> = Vec::new();
    for (key, source) in uninstall_keys {
        let version = version_hint(registry.read_string(Hive::LocalMachine, key, "DisplayVersion"));
        let install_location = registry
            .read_string(Hive::LocalMachine, key, "InstallLocation")
            .map(|value| value.trim().trim_matches('"').to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let uninstall_derived = registry
            .read_string(Hive::LocalMachine, key, "UninstallString")
            .as_deref()
            .and_then(derive_install_dir_from_uninstall_string);
        // 先试 InstallLocation；失效（目录不存在/没有 makemkvcon64.exe）时再试 UninstallString。
        for dir in [install_location, uninstall_derived].into_iter().flatten() {
            registry_dirs.push((dir.clone(), version.clone()));
            if let Some(install) = inspect_dir(dir, version.clone(), source) {
                return Some(install);
            }
        }
    }

    // 默认安装目录
    for dir in default_install_dirs(env) {
        let version = registry_version_for_dir(&registry_dirs, &dir);
        if let Some(install) = inspect_dir(dir, version, InstallSource::DefaultDir) {
            return Some(install);
        }
    }

    // PATH
    if let Some(exe) = env::find_in_path(&env.path_dirs, EXE_NAME) {
        if let Some(dir) = exe.parent() {
            let version = registry_version_for_dir(&registry_dirs, dir);
            if let Some(install) = inspect_dir(dir.to_path_buf(), version, InstallSource::Path) {
                return Some(install);
            }
        }
    }

    None
}

/// `DisplayVersion` → 版本提示：能规范化的取规范化值，无法解析的保留原文
/// （让 `VersionStatus::Unknown` 分支可达并如实展示，而不是静默丢弃后只剩 `Warn/无版本`）。
fn version_hint(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(version::parse_version_token(trimmed).unwrap_or_else(|| trimmed.to_string()))
}

/// 只有与卸载项声明的目录一致时，才沿用该卸载项的 `DisplayVersion`。
fn registry_version_for_dir(
    registry_dirs: &[(PathBuf, Option<String>)],
    dir: &Path,
) -> Option<String> {
    registry_dirs
        .iter()
        .find(|(candidate, _)| same_dir(candidate, dir))
        .and_then(|(_, version)| version.clone())
}

/// Windows 目录相等比较（大小写不敏感，忽略末尾分隔符）。
fn same_dir(left: &Path, right: &Path) -> bool {
    fn normalize(path: &Path) -> String {
        path.to_string_lossy()
            .trim_end_matches(&['\\', '/'][..])
            .to_ascii_lowercase()
    }
    normalize(left) == normalize(right)
}

/// 检查目录下的 `makemkvcon64.exe` 及其同目录附属文件（公开以便其它探测/单测复用夹具）。
///
/// 只做文件系统存在性检查；PE 版本/架构/SHA256 等结构信息由 [`probe`] 在最终命中的安装上
/// 通过 [`enrich_install`] 填充（避免 `locate` 对多个候选目录重复读大文件）。
pub fn inspect_dir(
    dir: PathBuf,
    version: Option<String>,
    source: InstallSource,
) -> Option<MakeMkvInstall> {
    let exe = dir.join(EXE_NAME);
    if !exe.is_file() {
        return None;
    }
    let libmmbd = dir.join(LIBMMBD_DLL);
    let blues = dir.join(BLUES_JAR);
    let sdftool = dir.join(SDF_TOOL);
    Some(MakeMkvInstall {
        libmmbd: libmmbd.is_file().then_some(libmmbd),
        blues_jar: blues.is_file().then_some(blues),
        sdftool: sdftool.is_file().then_some(sdftool),
        dir,
        exe,
        version,
        source,
        exe_arch: None,
        exe_version: None,
        exe_bytes: None,
        exe_sha256: None,
    })
}

/// 把 PE 版本资源文本规范化为数字版本；全零占位（`0.0.0.0`）视为「无版本」。
#[cfg_attr(not(windows), allow(dead_code))] // Windows 专属；Linux 构建仅单测回放该纯逻辑
fn normalized_pe_version(info: &pe::PeVersionInfo) -> Option<String> {
    for text in [
        info.file_version_text.as_deref(),
        info.product_version_text.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        // R73 Minor：文本版本也要过滤全零占位（`"0.0.0.0"` 文本形式），否则会覆盖 fixed 判定。
        if let Some(parsed) = version::parse_version_token(text)
            && !version::is_zero_version(&parsed)
        {
            return Some(parsed);
        }
    }
    let fixed = info.fixed_text();
    if version::is_zero_version(&fixed) {
        None
    } else {
        Some(fixed)
    }
}

/// 只读补齐 `makemkvcon64.exe` 的架构 / PE 版本资源 / 大小 / SHA256（探测专用）。
///
/// Windows 才解析 PE 头/版本资源；Linux 的 `makemkvcon` 是 ELF，没有 PE 目录项可读。
/// 所有读取都是只读的；任何一项失败都只是把对应字段留 `None`，不阻断探测。
fn enrich_install(mut install: MakeMkvInstall) -> MakeMkvInstall {
    #[cfg(windows)]
    {
        install.exe_arch = pe::arch_of(&install.exe);
        install.exe_version =
            pe::version_info(&install.exe).and_then(|info| normalized_pe_version(&info));
    }
    if let Ok(metadata) = std::fs::metadata(&install.exe)
        && metadata.is_file()
    {
        let bytes = metadata.len();
        install.exe_bytes = Some(bytes);
        if bytes > 0 && bytes <= MAX_SHA256_FILE_BYTES {
            install.exe_sha256 = crate::deps::downloader::sha256_file(&install.exe).ok();
        }
    }
    install
}

/// 探测 MakeMKV（本体 + blues.jar）；**不运行** makemkvcon。
pub fn probe(registry: &dyn RegistryReader, env: &ProbeEnv) -> MakemkvProbeReport {
    let install = locate(registry, env).map(enrich_install);
    let traces_present = registry.key_exists(Hive::CurrentUser, registry::paths::MAKEMKV_USER)
        || registry.key_exists(
            Hive::LocalMachine,
            registry::paths::MAKEMKV_UNINSTALL_WOW6432,
        )
        || registry.key_exists(Hive::LocalMachine, registry::paths::MAKEMKV_UNINSTALL_64);

    let result = match &install {
        Some(install) => probe_install(install),
        None if traces_present => ProbeResult::new(
            ID,
            ProbeState::Warn,
            "注册表显示 MakeMKV 已安装（HKCU\\Software\\MakeMKV 或卸载项），但未找到 makemkvcon64.exe（安装可能损坏/被移动，或只装了 LibMMBD 授权组件）",
        ),
        None => {
            // 缺失提示必须列出当前平台实际检查过的目录（Windows 注册表/Program Files、
            // Linux 系统 bin），否则用户无法判断该装哪个包。
            #[cfg(windows)]
            let message = "未找到 MakeMKV（已查：注册表卸载项 32/64 位视图、\
                 C:\\Program Files (x86)\\MakeMKV、C:\\Program Files\\MakeMKV、PATH）。\
                 UHD/BD 直播解密与视频抓取需要 MakeMKV ≥ v2.0.0（仅探测，不捆绑）";
            #[cfg(not(windows))]
            let message = "未找到 MakeMKV（已查：/usr/local/bin、/usr/bin、PATH）。\
                 请用发行版包管理器安装（Debian/Ubuntu: `sudo apt install makemkv-bin`；\
                 其它发行版见 https://www.makemkv.com/download/）。\
                 UHD/BD 直播解密与视频抓取需要 MakeMKV ≥ v2.0.0（仅探测，不捆绑）";
            ProbeResult::new(ID, ProbeState::Missing, message)
        }
    };

    let blues_jar = probe_blues_jar(install.as_ref());
    MakemkvProbeReport {
        install,
        traces_present,
        result,
        blues_jar,
    }
}

/// 版本来源说明（PE 版本资源优先；与注册表不一致时把注册表旧值也写进 detail 便于排障）。
///
/// R73 Minor：一致性必须按**数字版本语义**比较（`2.0.0.0` 与 `2.0.0` 是同一版本），
/// 不能用字符串 `!=` 误报「以 PE 为准」的升级残留提示。
fn version_source_note(install: &MakeMkvInstall) -> String {
    match (install.exe_version.as_deref(), install.version.as_deref()) {
        (Some(pe_version), Some(registry_version))
            if version::compare_text(pe_version, registry_version)
                != version::VersionStatus::Matches =>
        {
            format!(
                "PE 版本资源；注册表 DisplayVersion={registry_version}（以 PE 为准，可能为升级残留）"
            )
        }
        (Some(_), _) => "PE 版本资源".to_string(),
        (None, Some(_)) => "注册表 DisplayVersion".to_string(),
        (None, None) => "无可用版本来源".to_string(),
    }
}

/// Windows：PE 架构门禁 + PE 版本资源/注册表版本判定（行为与改造前完全一致）。
#[cfg(windows)]
fn probe_install(install: &MakeMkvInstall) -> ProbeResult {
    // ① 架构门禁：非 x64 / 无法解析 PE → Warn（绝不能因为注册表版本满足就报 Ok）。
    let arch_note = match install.exe_arch {
        Some(arch) if arch.is_x64() => None,
        Some(arch) => Some(format!(
            "makemkvcon64.exe 架构为 {}（必须 x64：32 位/ARM 映像无法作为 64 位 Blushift 的外部进程）",
            arch.label()
        )),
        None => Some(
            "makemkvcon64.exe 无法解析 PE 头（文件损坏/被截断/不是 PE），无法确认是 64 位可执行文件"
                .to_string(),
        ),
    };

    // ② 版本判定：PE 版本资源优先，回退注册表 DisplayVersion。
    let version = install.effective_version();
    let (state, mut detail) = match arch_note {
        Some(note) => (ProbeState::Warn, note),
        None => match version {
            Some(found) => {
                let source = version_source_note(install);
                match version::compare_text(found, MIN_VERSION) {
                    VersionStatus::Older => (
                        ProbeState::Outdated,
                        format!(
                            "版本 {found} 低于最低要求 {MIN_VERSION}（UHD 能力与版本强相关；来源：{source}）"
                        ),
                    ),
                    VersionStatus::Matches | VersionStatus::Newer => {
                        (ProbeState::Ok, format!("版本 {found}（来源：{source}）"))
                    }
                    VersionStatus::Unknown => (
                        ProbeState::Warn,
                        format!("版本 {found} 无法解析（最低要求 {MIN_VERSION}；来源：{source}）"),
                    ),
                }
            }
            None => (
                ProbeState::Warn,
                format!(
                    "PE 版本资源与注册表 DisplayVersion 均无法解析版本（最低要求 {MIN_VERSION}）"
                ),
            ),
        },
    };

    detail.push_str(&format!("；来源：{}", install.source.label()));
    // ③ 诊断留痕：path / arch / sha256（sha256 为探测期 best-effort）。
    let sha256_note = install
        .exe_sha256
        .as_deref()
        .unwrap_or("未计算（文件过大或读取失败）");
    detail.push_str(&format!(
        "；exe：{}；架构：{}；sha256：{}",
        install.exe.display(),
        install
            .exe_arch
            .map(pe::PeArch::label)
            .unwrap_or("无法解析"),
        sha256_note
    ));
    detail.push_str(&format!(
        "；libmmbd64.dll {}；blues.jar {}",
        if install.libmmbd.is_some() {
            "✓"
        } else {
            "✗"
        },
        if install.blues_jar.is_some() {
            "✓"
        } else {
            "✗"
        }
    ));

    let mut result = ProbeResult::new(ID, state, detail).with_path(install.exe.clone());
    if let Some(version) = version {
        result = result.with_version(version.to_string());
    }
    result
}

/// Linux：`makemkvcon` 是 ELF，没有 PE 版本资源/注册表版本可读；找到即视为可用（`Ok`）。
///
/// 不执行 `makemkvcon --version`（本模块的硬边界是「只探测、不运行」），因此 detail 明确写：
/// - 已找到的实际路径与发现来源；
/// - 版本若能从便携安装的 `DisplayVersion` 提示拿到就展示，否则说明需用户自行运行确认；
/// - 不检查 `libmmbd64.dll` / `sdftool.exe`（Windows 附属文件在 Linux 上不存在，不能因此报警告）。
#[cfg(not(windows))]
fn probe_install(install: &MakeMkvInstall) -> ProbeResult {
    let mut detail = String::from("已找到 makemkvcon（Linux 系统安装，可直接用于 BD/DVD 抓取）");
    match install.effective_version() {
        Some(version) => detail.push_str(&format!(
            "；版本 {version}（来源：{}）",
            version_source_note(install)
        )),
        None => detail.push_str(
            "；版本未探测（本模块不执行外部程序，可用 `makemkvcon --version` 自行确认）",
        ),
    }
    detail.push_str(&format!(
        "；来源：{}；exe：{}；blues.jar：{}",
        install.source.label(),
        install.exe.display(),
        if install.blues_jar.is_some() {
            "✓"
        } else {
            "✗"
        }
    ));

    let mut result = ProbeResult::new(ID, ProbeState::Ok, detail).with_path(install.exe.clone());
    if let Some(version) = install.effective_version() {
        result = result.with_version(version.to_string());
    }
    result
}

fn probe_blues_jar(install: Option<&MakeMkvInstall>) -> ProbeResult {
    let Some(install) = install else {
        return ProbeResult::new(
            BLUES_JAR_ID,
            ProbeState::Missing,
            "未找到 MakeMKV 安装目录，无法检查 blues.jar（随 MakeMKV 分发，不捆绑）",
        );
    };
    match &install.blues_jar {
        Some(jar) => ProbeResult::new(
            BLUES_JAR_ID,
            ProbeState::Ok,
            "blues.jar 已找到（MakeMKV 的 BD-J/HDMV 判定资源；具体用途待 M0 光驱窗口实测）",
        )
        .with_path(jar.clone()),
        None => ProbeResult::new(
            BLUES_JAR_ID,
            ProbeState::Warn,
            format!(
                "MakeMKV 目录缺 {}（非致命；BD-J 判定能力待 M0 实测确认，缺少时不阻塞基础播放）",
                BLUES_JAR
            ),
        )
        .with_path(install.dir.clone()),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::pe::test_fixtures::{makemkvcon_exe, pe_with_version};
    use crate::deps::registry::MockRegistry;
    use crate::deps::test_support::{MACHINE_X64, MACHINE_X86, TempDir, fake_pe};

    fn env_for(root: &TempDir) -> ProbeEnv {
        ProbeEnv::for_test(root.path())
    }

    #[test]
    fn derive_install_dir_handles_quoted_and_unquoted_uninstall_strings() {
        let cases = [
            (
                r#""C:\Program Files (x86)\MakeMKV\uninst.exe" /S"#,
                Some(PathBuf::from(r"C:\Program Files (x86)\MakeMKV")),
            ),
            (
                r"C:\Program Files\MakeMKV\uninst.exe",
                Some(PathBuf::from(r"C:\Program Files\MakeMKV")),
            ),
            (
                r"C:\Program Files\MakeMKV\uninst.exe /S",
                Some(PathBuf::from(r"C:\Program Files\MakeMKV")),
            ),
            (r#"MsiExec.exe /X{ABC-123}"#, None),
            (r#""C:\only-a-file.exe""#, Some(PathBuf::from(r"C:\"))),
            ("", None),
            ("not-a-path", None),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                derive_install_dir_from_uninstall_string(raw),
                expected,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn locate_uses_wow6432_uninstall_install_location_and_display_version() {
        let root = TempDir::new("makemkv-registry");
        let env = env_for(&root);
        root.write("install/makemkvcon64.exe", &fake_pe(MACHINE_X64));
        root.write("install/libmmbd64.dll", b"stub");
        root.write("install/blues.jar", b"jar");

        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "2.0.0",
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("install").to_str().unwrap(),
            )
            .with_key(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
            );

        let report = probe(&registry, &env);
        let install = report.install.expect("应找到 MakeMKV");
        assert_eq!(install.source, InstallSource::RegistryWow6432);
        assert_eq!(install.version.as_deref(), Some("2.0.0"));
        assert!(install.libmmbd.is_some());
        assert!(install.blues_jar.is_some());
        assert_eq!(report.result.state, ProbeState::Ok);
        assert_eq!(report.blues_jar.state, ProbeState::Ok);
        assert!(report.traces_present);
    }

    #[test]
    fn locate_derives_dir_from_uninstall_string() {
        let root = TempDir::new("makemkv-uninstall");
        let env = env_for(&root);
        root.write("mkv/makemkvcon64.exe", &fake_pe(MACHINE_X64));
        let uninstall = format!(
            r#""{}" /S"#,
            root.path().join("mkv").join("uninst.exe").display()
        );

        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "UninstallString",
                &uninstall,
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "1.17.9",
            );

        let report = probe(&registry, &env);
        assert_eq!(report.install.unwrap().dir, root.path().join("mkv"));
        assert_eq!(report.result.state, ProbeState::Outdated);
        assert!(report.result.detail.contains("1.17.9"));
    }

    #[test]
    fn locate_falls_back_to_default_install_dir() {
        let root = TempDir::new("makemkv-default");
        let env = env_for(&root);
        root.write(
            "programfilesx86/MakeMKV/makemkvcon64.exe",
            &fake_pe(MACHINE_X64),
        );

        let report = probe(&MockRegistry::new(), &env);
        let install = report.install.expect("默认目录应命中");
        assert_eq!(install.source, InstallSource::DefaultDir);
        assert_eq!(report.result.state, ProbeState::Warn); // 无注册表版本 → Warn
        assert!(report.result.detail.contains("DisplayVersion"));
    }

    #[test]
    fn locate_falls_back_to_path() {
        let root = TempDir::new("makemkv-path");
        let env = env_for(&root);
        root.write("pathbin/makemkvcon64.exe", &fake_pe(MACHINE_X64));
        root.write("pathbin/blues.jar", b"jar");

        let report = probe(&MockRegistry::new(), &env);
        let install = report.install.expect("PATH 应命中");
        assert_eq!(install.source, InstallSource::Path);
        assert_eq!(report.blues_jar.state, ProbeState::Ok);
    }

    #[test]
    fn registry_traces_without_exe_are_warn() {
        let root = TempDir::new("makemkv-traces");
        let env = env_for(&root);
        let registry =
            MockRegistry::new().with_key(Hive::CurrentUser, registry::paths::MAKEMKV_USER);

        let report = probe(&registry, &env);
        assert!(report.install.is_none());
        assert!(report.traces_present);
        assert_eq!(report.result.state, ProbeState::Warn);
        assert_eq!(report.blues_jar.state, ProbeState::Missing);
    }

    #[test]
    fn nothing_installed_is_missing() {
        let root = TempDir::new("makemkv-missing");
        let env = env_for(&root);
        let report = probe(&MockRegistry::new(), &env);
        assert!(report.install.is_none());
        assert!(!report.traces_present);
        assert_eq!(report.result.state, ProbeState::Missing);
        assert_eq!(report.blues_jar.state, ProbeState::Missing);
    }

    #[test]
    fn newer_version_is_ok() {
        let root = TempDir::new("makemkv-newer");
        let env = env_for(&root);
        root.write("install/makemkvcon64.exe", &fake_pe(MACHINE_X64));
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("install").to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "v2.1.0",
            );

        let report = probe(&registry, &env);
        assert_eq!(report.result.state, ProbeState::Ok);
        assert_eq!(report.result.version.as_deref(), Some("2.1.0"));
    }

    #[test]
    fn default_install_dirs_does_not_fall_back_to_host_paths() {
        // 快照没有 ProgramFiles 时不得回退宿主机字面量（ProbeEnv::default() 会触碰真实宿主）。
        assert!(default_install_dirs(&ProbeEnv::default()).is_empty());
        // 生产快照（from_process）自带 Windows 标准默认值，行为不变。
        let env = ProbeEnv {
            program_files: Some(PathBuf::from(r"C:\Program Files")),
            program_files_x86: Some(PathBuf::from(r"C:\Program Files (x86)")),
            ..ProbeEnv::default()
        };
        assert_eq!(
            default_install_dirs(&env),
            vec![
                PathBuf::from(r"C:\Program Files (x86)\MakeMKV"),
                PathBuf::from(r"C:\Program Files\MakeMKV"),
            ]
        );
    }

    #[test]
    fn linux_bin_candidates_prefer_local_and_skip_dirs_already_on_path() {
        assert_eq!(
            linux_bin_candidates(&[]),
            vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")],
            "Linux 包管理器安装目录必须按 /usr/local/bin → /usr/bin 顺序"
        );
        // 已在 PATH 的目录不重复追加（避免同一目录被探测两次）。
        assert_eq!(
            linux_bin_candidates(&[PathBuf::from("/usr/bin")]),
            vec![PathBuf::from("/usr/local/bin")]
        );
    }

    /// Linux：系统 bin 目录自动进入默认安装目录，且不依赖 Windows 的 ProgramFiles 快照。
    #[cfg(not(windows))]
    #[test]
    fn linux_default_install_dirs_include_system_bin_dirs() {
        let env = ProbeEnv {
            path_dirs: vec![PathBuf::from("/usr/bin")],
            ..ProbeEnv::default()
        };
        assert_eq!(
            default_install_dirs(&env),
            vec![PathBuf::from("/usr/local/bin")]
        );
        assert_eq!(
            default_install_dirs(&ProbeEnv::default()),
            vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")]
        );
    }

    /// Linux：找到 `makemkvcon`（ELF，无 PE 头）必须直接 `Ok`，不能套用 Windows 的
    /// 「无法解析 PE 头 / libmmbd64.dll / sdftool.exe」警告。
    #[cfg(not(windows))]
    #[test]
    fn linux_probe_install_is_ok_without_windows_pe_or_sidecar_checks() {
        let root = TempDir::new("makemkv-linux-probe");
        let exe = root.write("bin/makemkvcon", b"\x7fELF-stub");
        let install = inspect_dir(root.path().join("bin"), None, InstallSource::Path)
            .expect("目录内存在 makemkvcon 即应命中");
        let result = probe_install(&install);
        assert_eq!(result.state, ProbeState::Ok, "{:?}", result);
        assert_eq!(result.path, Some(exe));
        assert!(result.detail.contains("Linux"), "{}", result.detail);
        assert!(
            result.detail.contains("makemkvcon --version"),
            "无版本来源时必须提示用户自行确认版本：{}",
            result.detail
        );
        assert!(!result.detail.contains("PE 头"), "{}", result.detail);
        assert!(!result.detail.contains("libmmbd64.dll"), "{}", result.detail);
        assert!(!result.detail.contains("sdftool.exe"), "{}", result.detail);
    }

    #[test]
    fn invalid_install_location_falls_back_to_uninstall_string() {
        let root = TempDir::new("makemkv-install-location-stale");
        let env = env_for(&root);
        // InstallLocation 指向不存在的目录；UninstallString 指向真实目录 → 应回退后命中。
        root.write("real/makemkvcon64.exe", &fake_pe(MACHINE_X64));
        let uninstall = format!(
            r#""{}" /S"#,
            root.path().join("real").join("uninst.exe").display()
        );
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("stale").to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "UninstallString",
                &uninstall,
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "2.0.0",
            );

        let install = locate(&registry, &env).expect("UninstallString 兜底应命中");
        assert_eq!(install.dir, root.path().join("real"));
        assert_eq!(install.version.as_deref(), Some("2.0.0"));
    }

    #[test]
    fn stale_uninstall_version_is_not_applied_to_path_install() {
        let root = TempDir::new("makemkv-stale-version");
        let env = env_for(&root);
        // 注册表卸载项指向别的目录（失效/已卸载），PATH 里是另一份安装。
        root.write("pathbin/makemkvcon64.exe", &fake_pe(MACHINE_X64));
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("gone").to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "1.17.9",
            );

        let report = probe(&registry, &env);
        let install = report.install.expect("PATH 安装应命中");
        assert_eq!(install.source, InstallSource::Path);
        // 陈旧卸载项的版本不能套到 PATH 安装上。
        assert_eq!(install.version, None);
        assert_eq!(report.result.version, None);
        assert_eq!(report.result.state, ProbeState::Warn);
    }

    #[test]
    fn unparsable_display_version_makes_unknown_status_reachable() {
        let root = TempDir::new("makemkv-weird-version");
        let env = env_for(&root);
        root.write("install/makemkvcon64.exe", &fake_pe(MACHINE_X64));
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("install").to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "beta-preview",
            );

        let report = probe(&registry, &env);
        assert_eq!(report.result.state, ProbeState::Warn);
        // 原始 DisplayVersion 如实保留（不再被 parse 失败静默丢弃）。
        assert_eq!(report.result.version.as_deref(), Some("beta-preview"));
        assert!(
            report.result.detail.contains("无法解析"),
            "{}",
            report.result.detail
        );
    }

    // ─── R71：PE 版本资源 / x64 架构 / 诊断留痕 ─────────────────────────

    #[test]
    fn portable_install_without_registry_uses_pe_version_resource() {
        let root = TempDir::new("makemkv-portable-pe-version");
        let env = env_for(&root);
        // 便携场景：只有默认目录里的 makemkvcon64.exe，注册表没有任何版本信息。
        root.write(
            "programfilesx86/MakeMKV/makemkvcon64.exe",
            &makemkvcon_exe(),
        );

        let report = probe(&MockRegistry::new(), &env);
        assert_eq!(report.result.state, ProbeState::Ok, "{:?}", report.result);
        assert_eq!(report.result.version.as_deref(), Some("2.0.0"));
        assert!(
            report.result.detail.contains("PE 版本资源"),
            "{}",
            report.result.detail
        );
        let install = report.install.expect("默认目录应命中");
        assert_eq!(install.exe_version.as_deref(), Some("2.0.0"));
        assert_eq!(install.exe_arch, Some(pe::PeArch::X64));
    }

    #[test]
    fn pe_version_is_preferred_over_stale_registry_display_version() {
        let root = TempDir::new("makemkv-pe-version-stale-registry");
        let env = env_for(&root);
        // PE 资源 1.17.9（真实安装版本），注册表残留 2.0.0 → 必须按 PE 判 Outdated。
        root.write(
            "install/makemkvcon64.exe",
            &pe_with_version(MACHINE_X64, (1, 17, 9, 0), Some("v1.17.9"), None),
        );
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("install").to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "2.0.0",
            );

        let report = probe(&registry, &env);
        assert_eq!(
            report.result.state,
            ProbeState::Outdated,
            "{:?}",
            report.result
        );
        assert_eq!(report.result.version.as_deref(), Some("1.17.9"));
        assert!(
            report.result.detail.contains("注册表 DisplayVersion=2.0.0"),
            "详情应注明注册表旧值：{}",
            report.result.detail
        );
    }

    /// Minor R73：文本版本为全零占位时不得覆盖 fixed 判定；数字等价版本不得误报「升级残留」。
    #[test]
    fn zero_text_version_falls_back_to_fixed_and_numeric_versions_compare_equal() {
        let zero_text = pe::PeVersionInfo {
            major: 0,
            minor: 0,
            build: 0,
            revision: 0,
            file_version_text: Some("0.0.0.0".to_string()),
            product_version_text: None,
        };
        assert_eq!(
            normalized_pe_version(&zero_text),
            None,
            "全零文本+全零 fixed → 无版本"
        );

        let mixed = pe::PeVersionInfo {
            major: 2,
            minor: 0,
            build: 0,
            revision: 0,
            file_version_text: Some("0.0.0".to_string()),
            product_version_text: None,
        };
        assert_eq!(
            normalized_pe_version(&mixed).as_deref(),
            Some("2.0.0.0"),
            "全零文本必须回退 fixed 版本"
        );

        let base = MakeMkvInstall {
            libmmbd: None,
            blues_jar: None,
            sdftool: None,
            dir: PathBuf::from(r"C:\MakeMKV"),
            exe: PathBuf::from(r"C:\MakeMKV\makemkvcon64.exe"),
            version: Some("2.0.0".to_string()),
            source: InstallSource::DefaultDir,
            exe_arch: None,
            exe_version: Some("2.0.0.0".to_string()),
            exe_bytes: None,
            exe_sha256: None,
        };
        // `2.0.0.0`（PE）与 `2.0.0`（注册表）是同一版本：不得提示「升级残留」。
        assert_eq!(version_source_note(&base), "PE 版本资源");

        let stale = MakeMkvInstall {
            version: Some("2.1.0".to_string()),
            ..base
        };
        assert!(
            version_source_note(&stale).contains("升级残留"),
            "{}",
            version_source_note(&stale)
        );
    }

    #[test]
    fn non_x64_makemkvcon_is_warn_even_with_good_registry_version() {
        let root = TempDir::new("makemkv-x86-exe");
        let env = env_for(&root);
        root.write("install/makemkvcon64.exe", &fake_pe(MACHINE_X86));
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("install").to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "2.0.0",
            );

        let report = probe(&registry, &env);
        assert_eq!(report.result.state, ProbeState::Warn, "{:?}", report.result);
        assert!(
            report.result.detail.contains("32 位 x86"),
            "{}",
            report.result.detail
        );
        assert!(
            report.result.detail.contains("x64"),
            "{}",
            report.result.detail
        );
    }

    #[test]
    fn corrupt_makemkvcon_pe_is_warn_not_ok() {
        let root = TempDir::new("makemkv-corrupt-exe");
        let env = env_for(&root);
        root.write("install/makemkvcon64.exe", b"definitely-not-a-pe");
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                root.path().join("install").to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "2.0.0",
            );

        let report = probe(&registry, &env);
        assert_eq!(report.result.state, ProbeState::Warn, "{:?}", report.result);
        assert!(
            report.result.detail.contains("无法解析 PE 头"),
            "{}",
            report.result.detail
        );
    }

    #[test]
    fn probe_detail_records_path_arch_and_sha256() {
        let root = TempDir::new("makemkv-detail");
        let env = env_for(&root);
        let exe_bytes = makemkvcon_exe();
        let exe = root.write("programfilesx86/MakeMKV/makemkvcon64.exe", &exe_bytes);
        let expected_sha256 = crate::deps::downloader::sha256_file(&exe).unwrap();

        let report = probe(&MockRegistry::new(), &env);
        assert_eq!(report.result.state, ProbeState::Ok, "{:?}", report.result);
        for expected in [
            exe.display().to_string(),
            "架构：x64".to_string(),
            format!("sha256：{expected_sha256}"),
        ] {
            assert!(
                report.result.detail.contains(&expected),
                "detail 缺少 {expected}：{}",
                report.result.detail
            );
        }
    }
}
