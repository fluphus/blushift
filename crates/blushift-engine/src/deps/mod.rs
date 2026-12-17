//! 依赖探测与诊断（M1 基础，**全部只读、零光驱访问**）。
//!
//! 组件：mpv v0.42.0 full（含 1.5.1 BD-J jar）、Temurin JRE8 8u514、libmmbd（从用户 MakeMKV 复制）、
//! MakeMKV（只探测，不捆绑）、可选社区 KEYDB、WebView2（系统运行时）、SDF/LibreDrive 诊断工具。
//! 版本/哈希/部署策略见 `docs/DEPENDENCIES.md`。
//!
//! 安全边界：
//! - 不枚举/不访问真实光驱（用户可能正在抓盘）；唯一允许执行的外部程序是 `mpv.exe --no-config --version`；
//! - 不运行 `makemkvcon64.exe` / `java.exe` / `sdftool.exe`（只检查存在）；
//! - 注册表只读；不写系统环境；不下载/不重分发 LibMMBD（`libmmbd` 只从用户已安装的
//!   MakeMKV 目录复制本机 DLL，且 R72 起生产部署入口首步强制源 DLL 结构门禁）；
//! - 单测通过 [`env::ProbeEnv`] 注入临时目录 + [`registry::MockRegistry`] 完全离线，
//!   `allow_version_probe = false` 保证不执行任何外部程序。
//!
//! 模块结构：
//! - [`env`]      探测环境快照（可注入）+ 候选路径解析（纯文件系统元数据）
//! - [`registry`] 只读注册表抽象（真实实现 + 测试 Mock）
//! - [`pe`]       只读 PE 头解析（JRE `jvm.dll` 等二进制架构核验）
//! - [`version`]  版本解析/比较（纯函数）
//! - [`mpv`]      mpv / BD-J jar
//! - [`mpv_custom`] mpv 自定义能力（R82）：自定义 mpv.exe 路径 + 配置目录 + 附加参数、
//!   兼容性冒烟（PE x64 / `--version` / full 构建 / jar 版本）、设置持久化
//! - [`jre`]      JRE8（JAVA_HOME / deps / JavaSoft 注册表；x64 核验）
//! - [`makemkv`]  MakeMKV 安装（卸载项 / 默认目录 / PATH / HKCU 兜底）
//! - [`libmmbd`]  LibMMBD 探测 + 部署（R72：生产入口首步只读结构门禁：[`libmmbd::inspect_source_dll`]）
//! - [`keydb`]    KEYDB 元数据（可选组件）
//! - [`sdf`]      sdftool/LibreDrive 诊断（只探测工具存在 + 纯解析函数）
//! - [`webview2`] WebView2 Runtime（注册表 `pv`）
//! - [`manifest`]  固定版本组件清单 + `deps/manifest.json` 读写/安装状态机（R34）
//! - [`downloader`] 流式下载/断点续传/SHA256+大小校验（HttpFetcher 抽象，R34）
//! - [`archive`]   zip 安全解压（路径穿越/符号链接防护）+ staging 原子安装/回滚（R34）
//! - [`installer`] 安装编排（下载→校验→解压→安装→清单）+ LibMMBD 部署 + 离线导入（R34）
//! - [`updates`]   依赖更新检查（mpv/cyanrip/flac/JRE latest + 官方 digest；24h 缓存）与
//!   更新频道设置持久化（stable/latest，R68）
//! - [`smoke`]     latest 安装前后的兼容性冒烟（PE x64 / --version 解析 / required_files /
//!   BD-J jar 版本匹配 / libFLAC.dll；可注入 CommandRunner，单测零执行，R68）
//! - [`latest`]    latest 实验频道安装流水线 + 原子回滚到 stable（versioned 目录保留旧版，R68）
//! - [`vendor`]    非随包分发依赖的官方获取入口（deps-lock `links`/`vendorLinks` 唯一读取路径 +
//!   HTTPS/域名白名单 + Mock opener；R75）
//!
//! CD 后端工具（R54，供后续 `cd` 命令层接线；本模块只做路径解析，不启动进程）：
//! - [`resolve_cyanrip_path`] / [`resolve_flac_path`]：按固定清单的目标目录 + 必需文件
//!   解析已安装的 `cyanrip.exe` / `flac.exe`（含 `libFLAC.dll` 等必需文件完整性检查）；
//! - [`resolve_cyanrip_path_from_process_env`] / [`resolve_flac_path_from_process_env`]：
//!   生产入口，先看 `BLUSHIFT_CYANRIP_EXE` / `BLUSHIFT_FLAC_EXE` 显式覆盖，再查标准 deps 根。
//! 安装/版本/校验信息见 `manifest::fixed_component("cyanrip")` 与 `manifest::cd_component("flac")`。
//!
//! 对命令层的用法（已由 `commands::probe_environment` 接线 `probe_environment_lines`）：
//! ```text
//! let results = deps::probe_all();                 // Vec<ProbeResult>（serde 可序列化）
//! let lines: Vec<String> = results.iter().map(|r| r.to_string()).collect();  // 过渡期 UI
//! ```
//!
//! 说明：解析/诊断类函数（`sdf::parse_sdftool_info`、`mpv::read_mpv_version` 等）要到
//! M0 光驱窗口/依赖向导才接线，因此模块级暂时统一 `#![allow(dead_code)]`；全部接线后应删除
//! （届时若仍有少量未接线项，应改为逐项 `#[allow(dead_code)]` 并注明原因）。

#![allow(dead_code)]

pub mod archive;
pub mod downloader;
pub mod env;
pub mod installer;
pub mod jre;
pub mod keydb;
pub mod latest;
pub mod libmmbd;
pub mod makemkv;
pub mod manifest;
pub(crate) mod mkvtoolnix;
pub mod mpv;
pub mod mpv_custom;
pub mod pe;
pub(crate) mod playstation;
pub mod registry;
pub mod sdf;
pub mod smoke;
pub mod updates;
pub mod vendor;
pub mod version;
pub mod webview2;

#[cfg(test)]
pub(crate) mod test_support;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// 协作式取消令牌（**仅 std 原子，无第三方 crate**）。
///
/// 语义（见 `deps/downloader.rs` / `archive.rs` / `installer.rs` / `latest.rs`）：
/// - 命令层为每个正在运行的组件安装任务创建一个令牌（按 `componentId` 注册在
///   `commands::DepsInstallState`）；
/// - 下载分块循环、zip 解压逐条目/逐块、`staging → 目标` 原子 rename 前都会
///   [`CancelToken::is_cancelled`] 检查；取消后安装流程**不做半安装**：所有写操作都落在
///   `<deps>/.staging/`，取消路径统一清理 staging/下载临时文件，已安装的旧版本不受影响；
/// - 令牌一旦置位不可回退（一次安装一个令牌；重装必须重新申请）。
#[derive(Debug, Default)]
pub struct CancelToken {
    cancelled: AtomicBool,
}

impl CancelToken {
    /// 新令牌（未取消）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 请求取消；返回 `true` = 本次调用首次置位，`false` = 之前已经请求过（重复取消）。
    pub fn cancel(&self) -> bool {
        !self.cancelled.swap(true, Ordering::SeqCst)
    }

    /// 是否已请求取消（下载/解压/rename 前的检查点使用）。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn flag(&self) -> &AtomicBool {
        &self.cancelled
    }
}

/// 依赖组件描述（M1 探测期的轻量类型）。
///
/// R34 起固定版本清单与安装状态使用 [`manifest::ComponentSpec`] / [`manifest::InstallRecord`]
/// （含获取方式、解压白名单、必需文件、SHA256 等完整字段）；本类型保留给命令层/前端历史契约，
/// 新代码请用 `manifest` 模块。
#[derive(Debug, Clone)]
pub struct ComponentSpec {
    pub id: String,
    pub version: String,
    pub url: Option<String>,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub target: String,
    pub license: String,
}

/// 组件安装生命周期状态（下载器用；**与探测状态 [`ProbeState`] 无关**）。
///
/// 序列化为小写字符串（`"missing"`/`"downloading"`/…），供 `deps/manifest.json` 持久化；
/// 合法迁移规则见 [`manifest::ComponentState::can_transition_to`]（R34 状态机）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentState {
    Missing,
    Downloading,
    Verifying,
    Installed,
    Failed,
}

/// 单项依赖的探测状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeState {
    /// 可用且版本/文件满足要求。
    Ok,
    /// 缺失（需要安装/部署）。
    Missing,
    /// 已找到但版本低于要求。
    Outdated,
    /// 已找到但存在需要用户注意的问题（版本无法确认、文件不完整、高版本未测试等）。
    Warn,
}

impl ProbeState {
    /// 中文标签（`Display`/UI 用）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "正常",
            Self::Missing => "缺失",
            Self::Outdated => "版本过旧",
            Self::Warn => "警告",
        }
    }
}

/// 组件显示名（**唯一映射**：依赖页卡片 / 安装状态 / 错误提示 / 更新列表共用）。
///
/// 卡片名称只写源包/发行包自己的名字，**不再附加括号说明**（旧版曾在组件名后
/// 追加「播放器」「运行时」「解密桥」「编码器」等中文注释，导致同一组件在卡片/安装状态/
/// 更新列表之间叫法不一致）；这里集中维护，
/// `ProbeResult::label()` 与 `commands::deps_component_label()` 都走同一份，避免
/// 「卡片名称」与「安装状态名称」不一致。未知 id 回退为 id 本身。
pub fn component_display_name(id: &str) -> &str {
    match id {
        mpv::ID => "mpv",
        // 随 mpv full 包分发的 BD-J JAR（实际包名 libbluray-j2se-<ver>.jar）。
        mpv::JAR_ID => "libbluray-j2se",
        // Adoptium Temurin 8 的 JRE 发行包。
        jre::ID => "Temurin JRE 8",
        makemkv::ID => "MakeMKV",
        makemkv::BLUES_JAR_ID => "MakeMKV blues.jar",
        libmmbd::ID => "libmmbd",
        sdf::ID => "LibreDrive/SDF 诊断",
        keydb::ID => "KEYDB",
        webview2::ID => "WebView2 Runtime",
        manifest::CYANRIP_ID => "cyanrip",
        manifest::FLAC_ID => "flac",
        manifest::REDUMPER_ID => "redumper",
        manifest::MKVTOOLNIX_ID => "MKVToolNix",
        other => other,
    }
}

/// 单项依赖的探测结果（`serde::Serialize` 供前端依赖向导直接消费）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    /// 稳定 id（前端按 id 归类/排序）：`mpv` / `mpv_libbluray_j2se` / `jre8` / `makemkv` /
    /// `makemkv_blues_jar` / `libmmbd` / `libredrive_sdf` / `keydb` / `webview2`。
    pub id: String,
    /// 探测状态。
    pub state: ProbeState,
    /// 规范化版本（探测不到/无版本概念时为 `None`；KEYDB 无版本号，不伪造）。
    pub version: Option<String>,
    /// 人类可读诊断详情（中文，面向用户）。
    pub detail: String,
    /// 关联路径（可执行文件/目录/jar/DLL；无则 `None`）。
    pub path: Option<PathBuf>,
}

impl ProbeResult {
    /// 构造结果（详情必填，避免前端出现「空状态」）。
    pub fn new(id: &str, state: ProbeState, detail: impl Into<String>) -> Self {
        Self {
            id: id.to_string(),
            state,
            version: None,
            detail: detail.into(),
            path: None,
        }
    }

    /// 附带版本。
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// 附带路径。
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// 组件显示名（与 [`component_display_name`] 同一份映射；未知 id 回退为 id 本身）。
    pub fn label(&self) -> &str {
        component_display_name(&self.id)
    }
}

impl fmt::Display for ProbeResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let version = self
            .version
            .as_deref()
            .map(|version| format!(" v{version}"))
            .unwrap_or_default();
        write!(
            formatter,
            "[{}] {}{}：{}",
            self.state.label(),
            self.label(),
            version,
            self.detail
        )?;
        if let Some(path) = self.path.as_deref() {
            write!(formatter, "（{}）", path.display())?;
        }
        Ok(())
    }
}

/// 探测本机环境（生产入口：读真实环境/注册表；唯一执行的外部程序是 `mpv --no-config --version`）。
///
/// **同步阻塞**：最坏约 5s（PATH/用户目录 mpv 的版本探测有 5s 超时；关掉
/// [`env::ProbeEnv::allow_version_probe`] 则不执行外部程序、几乎不阻塞）。
/// 命令层应通过 `tauri::async_runtime::spawn_blocking`（或 async command）调用，
/// 避免阻塞 Tauri 主线程/前端请求。
pub fn probe_all() -> Vec<ProbeResult> {
    probe_all_with(
        &env::ProbeEnv::from_process(),
        &registry::WindowsRegistry::new(),
    )
}

/// 可注入的探测入口（单测用临时目录 + MockRegistry，零真实环境访问）。
pub fn probe_all_with(
    env: &env::ProbeEnv,
    registry: &dyn registry::RegistryReader,
) -> Vec<ProbeResult> {
    let mpv_report = mpv::probe(env);
    let makemkv_report = makemkv::probe(registry, env);

    let mut results = Vec::with_capacity(9);
    results.push(mpv_report.result);
    results.push(mpv_report.jars);
    results.push(jre::probe(registry, env));
    results.push(makemkv_report.result);
    results.push(makemkv_report.blues_jar);
    results.push(libmmbd::probe(
        makemkv_report.install.as_ref(),
        mpv_report.location.as_ref(),
    ));
    results.push(sdf::probe(makemkv_report.install.as_ref()));
    results.push(keydb::probe(env));
    results.push(webview2::probe(registry));
    results
}

/// 探测结果的人类可读行（过渡期 `commands::probe_environment -> Vec<String>` 可直接用）。
pub fn probe_environment_lines() -> Vec<String> {
    probe_all().iter().map(ToString::to_string).collect()
}

// ─── CD 后端工具路径解析（R54；deps 模块内，不接命令层、不启动进程）───────────────

/// cyanrip 可执行文件的显式覆盖环境变量（集成测试/开发期用；生产默认走固定安装目录）。
pub const CYANRIP_ENV_HINT: &str = blushift_core::platform::tools::CYANRIP_EXE_ENV_OVERRIDE;
/// 与 `blushift-core` 统一 CLI/headless 保持兼容的 cyanrip 覆盖环境变量。
pub const CYANRIP_CORE_ENV_HINT: &str =
    blushift_core::platform::tools::Tool::Cyanrip.env_override();
/// flac 可执行文件的显式覆盖环境变量（集成测试/开发期用；生产默认走固定安装目录）。
pub const FLAC_ENV_HINT: &str = blushift_core::platform::tools::FLAC_EXE_ENV_OVERRIDE;
/// 与 `blushift-core` 统一 CLI/headless 保持兼容的 flac 覆盖环境变量。
pub const FLAC_CORE_ENV_HINT: &str = blushift_core::platform::tools::Tool::Flac.env_override();

/// 在 `deps_root` 下解析已安装的 `cyanrip.exe`。
///
/// 只有「目标目录存在且固定清单里的必需文件齐全」才返回路径（避免把缺 DLL/半安装目录
/// 当成可用后端）；只做文件系统元数据查询，**不执行**任何程序、不访问光驱。
pub fn resolve_cyanrip_path(deps_root: &Path) -> Option<PathBuf> {
    resolve_component_executable(deps_root, manifest::CYANRIP_ID, manifest::CYANRIP_EXE)
}

/// 在 `deps_root` 下解析已安装的 `flac.exe`。
///
/// 必需文件同时包含 `metaflac.exe` 与 `libFLAC.dll`：`flac.exe` 动态依赖 `libFLAC.dll`，
/// 只装 exe 会在运行时 DLL 加载失败。
pub fn resolve_flac_path(deps_root: &Path) -> Option<PathBuf> {
    resolve_component_executable(deps_root, manifest::FLAC_ID, manifest::FLAC_EXE)
}

/// 统一解析单个 CD 工具（供 `cd_tool_status`、`cd_rip_start`、`CyanripBackend` 共用）。
///
/// 解析顺序（严格只读文件元数据，不启动外部进程）：
/// 1. 显式环境变量覆盖：`BLUSHIFT_*_EXE` 优先，其次 `blushift-core` 约定的 `BLUSHIFT_*_PATH`（`"env"`）；
/// 2. 用户态依赖目录 `env.deps_root()`（`"deps"`）；
/// 3. 便携依赖目录 `env.portable_deps_root()`（`"portable"`）；
/// 4. **非 Windows（Linux/macOS）**：回退检索 `env.path_dirs`（`"path"`），以及在生产环境
///    （`env.allow_version_probe == true`，避免污染 `ProbeEnv::for_test` 单测）检索平台标准系统目录
///    `/usr/local/bin`、`/usr/bin`、`/bin`、`/snap/bin`（`"system"`），与 `blushift-core` 保持一致。
pub fn resolve_cd_tool_for_env(
    env: &env::ProbeEnv,
    tool: blushift_core::platform::tools::Tool,
    primary_env: &str,
    compat_env: &str,
    resolve_deps: fn(&Path) -> Option<PathBuf>,
) -> (Option<PathBuf>, &'static str) {
    if let Some(overridden) =
        executable_from_env_hint(primary_env).or_else(|| executable_from_env_hint(compat_env))
    {
        return (Some(overridden), "env");
    }
    if let Some(deps_root) = env.deps_root()
        && let Some(path) = resolve_deps(&deps_root)
    {
        return (Some(path), "deps");
    }
    if let Some(path) = resolve_deps(&env.portable_deps_root()) {
        return (Some(path), "portable");
    }
    #[cfg(not(windows))]
    {
        use blushift_core::platform::paths::OsFamily;
        use blushift_core::platform::tools::is_executable;

        let os = OsFamily::current();
        let names = tool.exe_names(os);
        for dir in &env.path_dirs {
            if !dir.is_absolute() {
                continue;
            }
            for name in &names {
                let candidate = dir.join(name);
                if is_executable(&candidate) {
                    return (Some(candidate), "path");
                }
            }
        }
        if env.allow_version_probe {
            for raw_dir in tool.system_dirs(os) {
                let dir = Path::new(raw_dir);
                for name in &names {
                    let candidate = dir.join(name);
                    if is_executable(&candidate) {
                        return (Some(candidate), "system");
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    let _ = tool;
    (None, "none")
}

/// 生产入口：`BLUSHIFT_CYANRIP_EXE`/`BLUSHIFT_CYANRIP_PATH` → 用户/便携 deps →（Linux）PATH/系统目录。
pub fn resolve_cyanrip_path_from_process_env() -> Option<PathBuf> {
    let env = env::ProbeEnv::from_process();
    resolve_cd_tool_for_env(
        &env,
        blushift_core::platform::tools::Tool::Cyanrip,
        CYANRIP_ENV_HINT,
        CYANRIP_CORE_ENV_HINT,
        resolve_cyanrip_path,
    )
    .0
}

/// 生产入口：`BLUSHIFT_FLAC_EXE`/`BLUSHIFT_FLAC_PATH` → 用户/便携 deps →（Linux）PATH/系统目录。
pub fn resolve_flac_path_from_process_env() -> Option<PathBuf> {
    let env = env::ProbeEnv::from_process();
    resolve_cd_tool_for_env(
        &env,
        blushift_core::platform::tools::Tool::Flac,
        FLAC_ENV_HINT,
        FLAC_CORE_ENV_HINT,
        resolve_flac_path,
    )
    .0
}

/// 固定清单组件的可执行文件解析（优先 manifest 实际安装目录 + 必需文件完整性检查）。
///
/// Blocking R73：latest 实验频道把 `cyanrip`/`flac` 装到**新版本目录**（如
/// `cyanrip/0.10.0`）且 `manifest.json` 的 `Installed` 记录带 `target`；旧实现只看固定清单
/// `spec.target`（`cyanrip/0.9.3.1`）→ 用户装了新版仍报未安装/静默用旧版。解析顺序：
/// 1. manifest 的 `Installed` 记录 `target`（验必需文件 + 可执行文件都在）；
/// 2. 回退固定清单 `spec.target_dir`（stable 安装，兼容旧清单/无 manifest 场景）。
fn resolve_component_executable(
    deps_root: &Path,
    component_id: &str,
    executable: &str,
) -> Option<PathBuf> {
    let spec = manifest::fixed_component(component_id)?;
    let target_root = spec.target_root.resolve(deps_root);
    // 1) manifest 记录的实际安装目录（latest 新版本目录 / stable 目录都可能）。
    if let Ok(loaded) = manifest::Manifest::load(&manifest::manifest_path(deps_root))
        && let Some(record) = loaded
            .status(component_id)
            .filter(|record| record.is_installed())
        && let Some(relative) = record.target.as_deref()
    {
        let directory = manifest::target_path(&target_root, relative);
        if archive::missing_required_files(&directory, &spec.required_files).is_empty() {
            let candidate = directory.join(executable);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // 2) 固定清单目录回退。
    let target = spec.target_dir(deps_root);
    if !target.is_dir()
        || !archive::missing_required_files(&target, &spec.required_files).is_empty()
    {
        return None;
    }
    let candidate = target.join(executable);
    candidate.is_file().then_some(candidate)
}

/// 读取环境变量覆盖的可执行文件路径：必须是存在的**绝对可执行文件路径**且不含 `..`
/// （拒绝相对路径/目录/路径穿越/Unix 无执行位文件，避免被引导到任意程序）。
fn executable_from_env_hint(env_hint: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(env_hint)?);
    blushift_core::platform::tools::is_usable_cd_env_override(&path).then_some(path)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::registry::MockRegistry;
    use crate::deps::test_support::{MACHINE_X64, TempDir, fake_pe};

    /// 构造一个「依赖齐备」的临时环境：mpv+jars、JRE8、MakeMKV（含 libmmbd/blues/sdftool）、
    /// KEYDB、WebView2 注册表，且 libmmbd 已「部署」到 mpv 目录（仅创建占位文件，不执行拷贝逻辑）。
    fn full_fixture(root: &TempDir) -> (env::ProbeEnv, MockRegistry) {
        let env = env::ProbeEnv::for_test(root.path());
        // mpv + BD-J jar（版本目录名即可满足测试；allow_version_probe=false 不执行程序）。
        root.write("local/Blushift/deps/mpv/0.42.0/mpv.exe", b"stub");
        root.write(
            "local/Blushift/deps/mpv/0.42.0/libbluray-j2se-1.5.1.jar",
            b"jar",
        );
        root.write(
            "local/Blushift/deps/mpv/0.42.0/libbluray-awt-j2se-1.5.1.jar",
            b"jar",
        );
        // JRE8（bin\server\jvm.dll 必须是 x64 PE，否则按 Blocking ② 会报 Warn 而不是 Ok）
        root.write("local/Blushift/deps/jre8/8u512/bin/java.exe", b"stub");
        root.write(
            "local/Blushift/deps/jre8/8u512/bin/server/jvm.dll",
            &fake_pe(MACHINE_X64),
        );
        // MakeMKV（默认安装目录）+ 附属文件 + 注册表版本。
        // R71 起 makemkvcon64.exe 需为可解析的 x64 PE（且带版本资源）；libmmbd64.dll 需为
        // 通过 ABI 预检的合法夹具（见 deps::pe::test_fixtures）。
        let makemkv_dir = root.mkdir("programfilesx86/MakeMKV");
        root.write(
            "programfilesx86/MakeMKV/makemkvcon64.exe",
            &crate::deps::pe::test_fixtures::makemkvcon_exe(),
        );
        for file in ["blues.jar", "sdftool.exe"] {
            root.write(&format!("programfilesx86/MakeMKV/{file}"), b"stub");
        }
        let libmmbd_dll = crate::deps::pe::test_fixtures::libmmbd_dll();
        root.write("programfilesx86/MakeMKV/libmmbd64.dll", &libmmbd_dll);
        // LibMMBD 已部署到 mpv 目录（内容与源一致；探测按 size+SHA256 判定一致）。
        root.write("local/Blushift/deps/mpv/0.42.0/libmmbd64.dll", &libmmbd_dll);
        // KEYDB（用户级）。
        root.write("roaming/aacs/KEYDB.cfg", b"0123456789");
        let registry = MockRegistry::new()
            .with_key(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "InstallLocation",
                makemkv_dir.to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::MAKEMKV_UNINSTALL_WOW6432,
                "DisplayVersion",
                "2.0.0",
            )
            .with_string(
                Hive::LocalMachine,
                registry::paths::WEBVIEW2_CLIENT_WOW6432,
                "pv",
                "158.0.4370.33",
            );
        (env, registry)
    }

    use crate::deps::registry::Hive;

    #[test]
    fn probe_all_with_full_fixture_reports_all_ok_in_stable_order() {
        let root = TempDir::new("probe-all-full");
        let (env, registry) = full_fixture(&root);
        let results = probe_all_with(&env, &registry);

        let ids: Vec<&str> = results.iter().map(|result| result.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "mpv",
                "mpv_libbluray_j2se",
                "jre8",
                "makemkv",
                "makemkv_blues_jar",
                "libmmbd",
                "libredrive_sdf",
                "keydb",
                "webview2",
            ]
        );
        for result in &results {
            assert_eq!(result.state, ProbeState::Ok, "{} -> {result}", result.id);
        }
        assert_eq!(results[0].version.as_deref(), Some("0.42.0"));
        assert_eq!(results[2].version.as_deref(), Some("8u512"));
        assert_eq!(results[3].version.as_deref(), Some("2.0.0"));
        assert_eq!(results[8].version.as_deref(), Some("158.0.4370.33"));
    }

    #[test]
    fn probe_all_with_empty_fixture_reports_all_missing() {
        let root = TempDir::new("probe-all-empty");
        let env = env::ProbeEnv::for_test(root.path());
        let results = probe_all_with(&env, &MockRegistry::new());

        assert_eq!(results.len(), 9);
        for result in &results {
            assert_eq!(
                result.state,
                ProbeState::Missing,
                "{} -> {result}",
                result.id
            );
        }
    }

    #[test]
    fn probe_state_serializes_lowercase_and_fields_camel_case() {
        let result = ProbeResult::new("mpv", ProbeState::Outdated, "太旧")
            .with_version("0.41.0")
            .with_path(r"C:\x\mpv.exe");
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["id"], "mpv");
        assert_eq!(value["state"], "outdated");
        assert_eq!(value["version"], "0.41.0");
        assert_eq!(value["detail"], "太旧");
        assert_eq!(value["path"], r"C:\x\mpv.exe");
        // camelCase 字段：确认没有 snake_case 泄漏。
        assert!(value.get("state").is_some());
    }

    #[test]
    fn display_includes_state_label_and_component() {
        let line = ProbeResult::new(mpv::ID, ProbeState::Ok, "可用")
            .with_version("0.42.0")
            .to_string();
        assert!(line.contains("[正常]"), "{line}");
        assert!(line.contains("[正常] mpv v0.42.0"), "{line}");
        assert!(line.contains("v0.42.0"), "{line}");
        assert!(line.contains("可用"), "{line}");
    }

    #[test]
    fn unknown_component_falls_back_to_id_label() {
        let result = ProbeResult::new("custom", ProbeState::Warn, "x");
        assert_eq!(result.label(), "custom");
    }

    #[test]
    fn real_windows_registry_reader_is_constructible_without_touching_state() {
        // 只构造（不做任何读取），确保真实实现可被生产入口使用。
        let _registry = registry::WindowsRegistry::new();
        let _default = registry::WindowsRegistry::default();
    }

    #[test]
    fn cd_tool_path_resolution_requires_complete_install_layout() {
        let root = TempDir::new("resolve-cd-tools");
        let deps = root.mkdir("deps");

        // 未安装 → None。
        assert_eq!(resolve_cyanrip_path(&deps), None);
        assert_eq!(resolve_flac_path(&deps), None);

        // cyanrip：单文件 exe（固定版本目录）。
        let cyanrip_dir = root.mkdir("deps/cyanrip/0.9.3.1");
        root.write("deps/cyanrip/0.9.3.1/cyanrip.exe", b"stub");
        assert_eq!(
            resolve_cyanrip_path(&deps),
            Some(cyanrip_dir.join("cyanrip.exe"))
        );

        // flac：只有 flac.exe 不算可用（动态依赖的 libFLAC.dll 缺失）。
        root.write("deps/flac/1.5.0/flac.exe", b"stub");
        assert_eq!(resolve_flac_path(&deps), None);
        root.write("deps/flac/1.5.0/metaflac.exe", b"stub");
        root.write("deps/flac/1.5.0/libFLAC.dll", b"stub");
        assert_eq!(
            resolve_flac_path(&deps),
            Some(deps.join("flac/1.5.0/flac.exe"))
        );

        // 必需文件被删除（杀软隔离/手动删）→ 视为不可用。
        std::fs::remove_file(deps.join("flac/1.5.0/libFLAC.dll")).unwrap();
        assert_eq!(resolve_flac_path(&deps), None);
    }

    /// R73 Blocking：latest 频道把 `cyanrip`/`flac` 装到新版本目录后，解析必须优先用
    /// `manifest.json` 记录的实际 `target`；回滚/文件缺失时回退固定稳定版本目录。
    #[test]
    fn cd_tool_path_resolution_prefers_manifest_install_target_then_fallback() {
        use crate::deps::manifest::{InstallSource, InstalledInfo, Manifest, TrustMode};

        let root = TempDir::new("resolve-cd-latest");
        let deps = root.mkdir("deps");
        // 稳定版本目录（固定清单 target）先装好。
        root.write("deps/cyanrip/0.9.3.1/cyanrip.exe", b"stable-cyanrip");
        root.write("deps/flac/1.5.0/flac.exe", b"stable-flac");
        root.write("deps/flac/1.5.0/metaflac.exe", b"stable-metaflac");
        root.write("deps/flac/1.5.0/libFLAC.dll", b"stable-libflac");
        // latest 安装的新版本目录。
        root.write("deps/cyanrip/0.10.0/cyanrip.exe", b"latest-cyanrip");
        root.write("deps/flac/1.6.0/flac.exe", b"latest-flac");
        root.write("deps/flac/1.6.0/metaflac.exe", b"latest-metaflac");
        root.write("deps/flac/1.6.0/libFLAC.dll", b"latest-libflac");

        let now = std::time::SystemTime::now();
        let record_latest = |manifest: &mut Manifest, id: &str, target: &str, version: &str| {
            manifest
                .record_installed(
                    id,
                    InstalledInfo {
                        version: Some(version.to_string()),
                        size: Some(1),
                        sha256: Some("ab".repeat(32)),
                        source: InstallSource::UpstreamLatest,
                        target: Some(target.to_string()),
                        verified: Some(true),
                        trust_mode: Some(TrustMode::Experimental),
                        expected_sha256: None,
                        download_url: None,
                    },
                    now,
                )
                .unwrap();
        };
        let mut manifest = Manifest::new(now);
        record_latest(&mut manifest, "cyanrip", "cyanrip/0.10.0", "0.10.0");
        record_latest(&mut manifest, "flac", "flac/1.6.0", "1.6.0");
        manifest
            .save(&manifest::manifest_path(&deps))
            .expect("写 manifest");

        assert_eq!(
            resolve_cyanrip_path(&deps),
            Some(deps.join("cyanrip/0.10.0/cyanrip.exe")),
            "latest 安装的 cyanrip 必须被解析到新版本目录"
        );
        assert_eq!(
            resolve_flac_path(&deps),
            Some(deps.join("flac/1.6.0/flac.exe")),
            "latest 安装的 flac 必须被解析到新版本目录"
        );

        // latest 目录被破坏（必需文件缺失）→ 回退固定 stable 目录，绝不静默用残缺目录。
        std::fs::remove_file(deps.join("cyanrip/0.10.0/cyanrip.exe")).unwrap();
        assert_eq!(
            resolve_cyanrip_path(&deps),
            Some(deps.join("cyanrip/0.9.3.1/cyanrip.exe"))
        );

        // 回滚：manifest target 恢复 stable 目录 → 解析 stable。
        let mut manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        manifest
            .record_installed(
                "cyanrip",
                InstalledInfo {
                    version: Some("0.9.3.1".to_string()),
                    size: Some(1),
                    sha256: Some("cd".repeat(32)),
                    source: InstallSource::Online,
                    target: Some("cyanrip/0.9.3.1".to_string()),
                    verified: Some(true),
                    trust_mode: Some(TrustMode::Pinned),
                    expected_sha256: None,
                    download_url: None,
                },
                now,
            )
            .unwrap();
        manifest.save(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            resolve_cyanrip_path(&deps),
            Some(deps.join("cyanrip/0.9.3.1/cyanrip.exe"))
        );

        // 无 manifest（首次/便携态）仍按固定清单目录解析。
        std::fs::remove_file(manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            resolve_flac_path(&deps),
            Some(deps.join("flac/1.5.0/flac.exe"))
        );
    }

    #[test]
    fn component_labels_use_source_package_names_without_parenthetical_gloss() {
        // 卡片只写源包/发行包名字，不附加括号说明（所有已知组件统一在这里锁定）。
        for (id, expected) in [
            (mpv::ID, "mpv"),
            (mpv::JAR_ID, "libbluray-j2se"),
            (jre::ID, "Temurin JRE 8"),
            (makemkv::ID, "MakeMKV"),
            (makemkv::BLUES_JAR_ID, "MakeMKV blues.jar"),
            (libmmbd::ID, "libmmbd"),
            (sdf::ID, "LibreDrive/SDF 诊断"),
            (keydb::ID, "KEYDB"),
            (webview2::ID, "WebView2 Runtime"),
            (manifest::CYANRIP_ID, "cyanrip"),
            (manifest::FLAC_ID, "flac"),
        ] {
            assert_eq!(component_display_name(id), expected, "{id}");
            assert_eq!(
                ProbeResult::new(id, ProbeState::Missing, "x").label(),
                expected,
                "{id}"
            );
            assert!(
                !expected.contains('（') && !expected.contains('('),
                "组件名不得带括号说明：{expected}"
            );
        }
        assert_eq!(component_display_name("custom"), "custom");
    }
}
