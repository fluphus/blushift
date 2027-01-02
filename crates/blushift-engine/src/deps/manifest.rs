//! 固定版本依赖清单与运行期 `deps/manifest.json` 读写（安装状态机）。
//!
//! 设计目标（R34「傻瓜化」核心的第一块；R67 起以仓库根 **`deps-lock.json` 为单一真值源**）：
//! - **固定版本**：每个可安装组件只有一组经过实测的 URL / 大小 / SHA256（与
//!   `deps-lock.json`、`docs/DEPENDENCIES.md` 一致），安装器不接受任意 URL；
//! - **单一真值源**（R67 / L1）：版本/多源 URL/大小/SHA256/源码地址/子文件哈希全部来自
//!   仓库根 `deps-lock.json`（[`DEPS_LOCK_JSON`]，`include_str!` 编译期嵌入），本模块与
//!   `tools/packaging/*.ps1` 共用同一份数据，升级依赖只改一处；暴露 [`deps_lock`] /
//!   [`lock_component`] 供命令层与测试做一致性断言；
//! - **状态可恢复**：`manifest.json` 记录每个组件的安装状态、版本、时间戳与失败原因，
//!   应用重启后据此决定「无需安装 / 需重装 / 上次中断需重试」；
//! - **原子落盘**：清单写入走「同目录临时文件 + rename」，崩溃不会留下半截 JSON；
//! - **并发安全**（R40）：安装器的「读-改-写」必须套 [`with_manifest_lock`]（进程内按清单路径
//!   分桶的互斥锁）并用 [`Manifest::load_or_recover_checked`] 读取；只有 JSON 损坏会被备份自愈
//!   （`.corrupt-<时间戳>-<唯一后缀>`），`Io`/`UnsupportedSchema` 原样报错、**绝不**静默清空；
//! - **共享目录一致性**（R40）：`target` 相同且文件已被整体替换的其它组件通过
//!   [`Manifest::record_unavailable`] 变为 `Missing`，避免清单与磁盘分裂；
//! - **官方获取入口**（R75）：每个组件可带 `links`（vendorPage/downloadPage/downloadUrl/
//!   checksumUrl/notes），不随包分发的外部工具（MakeMKV/WebView2）记录在同级 `vendorLinks`；
//!   全部 URL 必须 HTTPS + 域名白名单（[`crate::deps::vendor`] 校验），运行期只允许打开
//!   这些链接（不下载/不安装）。
//!
//! 组件状态机（与探测状态 [`crate::deps::ProbeState`] 无关）：
//!
//! ```text
//! Missing ──► Downloading ──► Verifying ──► Installed
//!    │             │             │             │
//!    │             ├──► Failed ◄─┘             │
//!    ├──► Installed（外部拷贝部署，如 libmmbd） │
//!    └──► Failed                            │
//!    任何非 Installed 状态 ──► Missing（清理/卸载）
//!    Installed ──► Downloading（升级/重装）| Failed（部署失败）| Missing（卸载）
//! ```
//!
//! 时间统一存 UTC ISO-8601（`1970-01-01T00:00:00Z` 风格），避免本地时区/夏令时歧义；
//! 仓库没有 `chrono`/`time` 依赖，这里用纯函数换算（Howard Hinnant civil_from_days）。

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::deps::ComponentState;
use crate::deps::vendor::{self, ComponentLinks};

/// 清单位于 `<deps 根>/manifest.json`（与 `docs/DEPENDENCIES.md` 一致）。
pub const MANIFEST_FILE_NAME: &str = "manifest.json";
/// 清单 schema 版本；结构不兼容变更时递增，读到未知版本必须拒绝而不是猜。
pub const SCHEMA_VERSION: u32 = 1;

/// 组件获取方式（决定安装器走哪条流水线，而不是运行时猜测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquisition {
    /// 下载固定包（ZIP、7z 或 AppImage）→ 校验 SHA256/大小 → 解包 → 安装。
    OnlineArchive,
    /// 从另一个组件的 zip 中提取（libbluray BD-J jar 随 mpv full 包）。
    FromArchive { source: String },
    /// 从用户已安装的第三方软件目录复制（LibMMBD 跟随 MakeMKV，**不重分发**）。
    CopyFromUser { source: String },
    /// 直接下载数据文件（KEYDB，非 zip、日更、无固定哈希）。
    RemoteData,
    /// 固定版本**单文件**下载（zip 解压：下载 → 校验 → 以 `file_name` 落盘到 target 目录）。
    ///
    /// 用于 `cyanrip` 这类官方发布的单文件 exe（`cyanrip-win64.exe`）：
    /// `url/size/sha256` 仍为强制项，离线导入时同样校验后复制用户文件。
    Download { file_name: String },
}

impl Acquisition {
    /// 稳定的机器可读名称（写日志/报告用）。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::OnlineArchive => "online-archive",
            Self::FromArchive { .. } => "from-archive",
            Self::CopyFromUser { .. } => "copy-from-user",
            Self::RemoteData => "remote-data",
            Self::Download { .. } => "download",
        }
    }

    /// 需要解包的在线资产。单文件下载的可安装性见 [`Self::is_installer_supported`]。
    pub const fn is_online_archive(&self) -> bool {
        matches!(self, Self::OnlineArchive)
    }

    /// 是否为安装器可以处理的获取方式（固定安装包或单文件下载）。
    pub const fn is_installer_supported(&self) -> bool {
        matches!(self, Self::OnlineArchive | Self::Download { .. })
    }

    /// 单文件下载的安装文件名（需要解包的组件返回 `None`）。
    pub fn download_file_name(&self) -> Option<&str> {
        match self {
            Self::Download { file_name } => Some(file_name.as_str()),
            _ => None,
        }
    }
}

/// 组件目标目录的基准根（避免把数据目录混进 `deps/` 下）。
///
/// R40 Blocking：`keydb` 的私有副本按探测层约定位于 `<Blushift>\data\keydb`（与 `deps` 同级）
/// 或便携 `<exe>\data\keydb`，而不是 `<deps>\data\keydb`。`target` 字段只表达**相对某个根**的路径，
/// 由本枚举决定拼到哪个根下。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetRoot {
    /// 依赖根（`<deps 根>`；mpv/JRE 等自动安装资产）。
    #[default]
    Deps,
    /// 应用私有数据根（`%LOCALAPPDATA%\Blushift\data` 或便携 `<exe>\data`；KEYDB 等数据组件）。
    Data,
}

impl TargetRoot {
    /// 稳定名称（日志/诊断用）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deps => "deps",
            Self::Data => "data",
        }
    }

    /// 解析出该根的绝对/相对路径。
    pub fn resolve(self, deps_root: &Path) -> PathBuf {
        match self {
            Self::Deps => deps_root.to_path_buf(),
            Self::Data => data_root_for(deps_root),
        }
    }
}

/// 从 deps 根推导应用私有数据根（与 [`crate::deps::env::ProbeEnv`] 的布局约定一致）：
///
/// - 用户态：`…\Blushift\deps` → `…\Blushift\data`；
/// - 便携态：`…\Blushift\data\deps` → `…\Blushift\data`（父目录名已经是 `data`）。
pub fn data_root_for(deps_root: &Path) -> PathBuf {
    match deps_root.parent() {
        Some(parent) if parent.file_name().is_some_and(|name| name == "data") => {
            parent.to_path_buf()
        }
        Some(parent) => parent.join("data"),
        None => deps_root.join("data"),
    }
}

/// 固定版本组件规格（清单来自**仓库根 `deps-lock.json`**，编译期嵌入二进制，运行时不读网络/
/// 磁盘，避免供应链篡改）。
///
/// 字段用 `String`（而非 `&'static str`）是为了单测能构造临时替代规格
/// （例如把 URL 指向本地 Mock、把 SHA256 换成测试 zip 的哈希）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSpec {
    /// 稳定 id（与 `deps::ProbeResult::id` 对齐）：`mpv` / `jre8` / `mpv_libbluray_j2se` /
    /// `libmmbd` / `keydb` / `cyanrip` / `flac`。
    pub id: String,
    /// 固定版本（无版本概念的组件为 `None`，不伪造）。作为安装目录名与幂等判断依据。
    pub version: Option<String>,
    /// 获取方式。
    pub acquisition: Acquisition,
    /// 下载地址列表（`deps-lock.json` 的 `urls[]`；有序：上游在前、自建镜像在后）。
    ///
    /// 安装器只尝试 `enabled` 的条目（[`ComponentSpec::download_urls`]）；镜像占位条目默认
    /// `enabled=false`，运营方部署不可变镜像后再启用。禁止在运行时替换主机。
    pub urls: Vec<AssetUrl>,
    /// 资产精确字节数（固定包必填，用于下载前置校验/断点续传）。
    pub size: Option<u64>,
    /// 资产 SHA256（小写 hex；固定包必填）。
    pub sha256: Option<String>,
    /// 相对 deps 根的目标目录（正斜杠分隔，如 `mpv/0.42.0`；不含 `deps` 前缀）。
    pub target: String,
    /// `target` 相对的基准根（安装依赖用 [`TargetRoot::Deps`]；KEYDB 等数据用 [`TargetRoot::Data`]）。
    pub target_root: TargetRoot,
    /// 许可证标识（展示用，不参与安装逻辑）。
    pub license: String,
    /// 解压白名单（相对路径精确匹配）；为空 = 允许解压所有通过安全校验的文件。
    ///
    /// 两种写法（R54 扩展，保持字段类型不变以兼容命令层 DTO）：
    /// - `libbluray-j2se-1.5.1.jar`：按包内相对路径精确匹配，解压后保持原路径；
    /// - `Win64/flac.exe=>flac.exe`：**子路径提取 + 重命名**。箭头左侧匹配包内相对路径，
    ///   右侧是相对安装目录的落盘路径（必须以安全相对路径通过校验）；匹配时会自动忽略
    ///   「单层包装目录」（如 `flac-1.5.0-win/`），避免版本目录名写死在清单里。
    ///
    /// 带 `=>` 的规格由 [`crate::deps::archive::ExtractPolicy::from_files`] 解析；右侧路径
    /// 同时也是白名单，不在任何规则里的条目会被跳过（`ExtractReport::skipped`）。
    pub files: Vec<String>,
    /// 安装完成后必须存在的相对文件（失败即回滚，避免「装了个空目录」）。
    pub required_files: Vec<String>,
    /// 「对应源码」入口（GPL/LGPL 合规；`deps-lock.json` 的 `sourceUrls`）。
    pub source_urls: Vec<String>,
    /// 固定子文件 SHA256（`deps-lock.json` 的 `pinnedBinaries`；离线包/公证审计用）。
    pub pinned_binaries: BTreeMap<String, String>,
    /// 人类可读备注（中文，展示给用户解释许可/分发边界）。
    pub note: String,
}

impl ComponentSpec {
    /// 目标目录（基础根 + `target`，按 `/` 拆分后 join，兼容 Windows）。
    pub fn target_dir(&self, deps_root: &Path) -> PathBuf {
        target_path(&self.target_root.resolve(deps_root), &self.target)
    }

    /// 是否为需要网络下载的固定版本资产。
    ///
    /// 历史语义为需要解包的在线资产；单文件下载见
    /// [`ComponentSpec::is_installer_supported`]。
    pub fn is_downloadable(&self) -> bool {
        self.acquisition.is_online_archive()
    }

    /// 安装器是否可以处理该组件（固定安装包及单文件下载）。
    pub fn is_installer_supported(&self) -> bool {
        // Xiph 的托管包只有 Windows x64 版。Linux 通过 PATH 或显式路径使用系统 flac。
        self.acquisition.is_installer_supported()
            && (self.id != FLAC_ID || cfg!(all(windows, target_arch = "x86_64")))
    }

    /// 该资产是否带完整校验信息（在线资产必须两项都有）。
    pub fn has_checksum(&self) -> bool {
        self.size.is_some() && self.sha256.is_some()
    }

    /// 首个**可用**（`enabled`）下载地址；上游优先，其次自建镜像。
    ///
    /// 兼容旧 `ComponentSpec.url` 语义的替代方法（R67 起 `url` 字段改为多源 `urls[]`）。
    pub fn primary_url(&self) -> Option<&str> {
        self.download_urls().into_iter().next()
    }

    /// 全部可用（`enabled`）下载地址，按清单顺序（上游 → 镜像）供多源 fallback 使用。
    pub fn download_urls(&self) -> Vec<&str> {
        self.urls
            .iter()
            .filter(|asset| asset.enabled)
            .map(|asset| asset.url.as_str())
            .collect()
    }

    /// 首个上游（`role=upstream`）地址（诊断展示用；不可用时退回首个可用地址）。
    pub fn upstream_url(&self) -> Option<&str> {
        self.urls
            .iter()
            .filter(|asset| asset.enabled && asset.role == AssetUrlRole::Upstream)
            .map(|asset| asset.url.as_str())
            .next()
            .or_else(|| self.primary_url())
    }

    /// 是否有可用下载地址（无 URL 的组件：libmmbd/keydb/jar）。
    pub fn has_download_url(&self) -> bool {
        !self.download_urls().is_empty()
    }
}

/// 把正斜杠相对路径拼到 `root` 下（不解析、不 canonicalize）。
pub fn target_path(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for component in relative.split('/').filter(|part| !part.is_empty()) {
        path.push(component);
    }
    path
}

/// 清单文件路径：`<deps 根>/manifest.json`。
pub fn manifest_path(deps_root: &Path) -> PathBuf {
    deps_root.join(MANIFEST_FILE_NAME)
}

// ---------------------------------------------------------------------------
// 仓库根单一真值源：deps-lock.json（R67 / L1）
// ---------------------------------------------------------------------------
//
// 版本 / 多源 URL / 大小 / SHA256 / 源码地址 / 固定子文件哈希全部来自 `deps-lock.json`：
// - Rust 端用 `include_str!` 编译期嵌入（本文件顶部 [`DEPS_LOCK_JSON`]），运行时不读磁盘；
// - `tools/packaging/*.ps1` 直接读同一份 JSON（不再重复硬编码哈希）；
// - 首次访问时解析 + 校验（schema/HTTPS/64 位小写 hex/大小/目标路径），不合法直接 panic
//   （等价「编译期或启动时断言」：宁可构建失败也不能带着坏锁发布）。

/// 仓库根 `deps-lock.json` 原始内容（编译期嵌入）。
pub const DEPS_LOCK_JSON: &str = include_str!("../../../../deps-lock.json");
/// 本应用支持的 `deps-lock.json` schema 版本。
pub const DEPS_LOCK_SCHEMA: u32 = 1;

/// 下载地址角色（`upstream` = 上游官方；`mirror` = 自建不可变镜像/内容寻址路径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetUrlRole {
    /// 上游官方发布地址。
    Upstream,
    /// 自建只读镜像（内容寻址、不可变；老版本资产永远不覆盖）。
    Mirror,
}

impl AssetUrlRole {
    /// 稳定名称（日志/诊断）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Upstream => "upstream",
            Self::Mirror => "mirror",
        }
    }
}

fn default_asset_role() -> AssetUrlRole {
    AssetUrlRole::Upstream
}

fn default_true() -> bool {
    true
}

/// 一个下载地址条目（`deps-lock.json` 的 `urls[]` 项）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetUrl {
    /// 完整 HTTPS 地址。
    pub url: String,
    /// 地址角色（上游/镜像）。
    #[serde(default = "default_asset_role")]
    pub role: AssetUrlRole,
    /// 是否启用（镜像占位条目默认 `false`，运营方部署镜像后改为 `true`）。
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// 锁文件中的单个组件条目（`deps-lock.json` 的 `components.<key>`）。
///
/// 字段与运行期 [`ComponentSpec`] 一一对应；`componentId` 用于把文件里的可读 key
/// （如 `libbluray-jar`）映射到探测层的稳定 id（`mpv_libbluray_j2se`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockComponent {
    /// 探测层稳定 id（缺省 = JSON key 本身）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component_id: Option<String>,
    /// 固定版本（无版本概念为 `None`，不伪造）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 人类可读名称（文档/打包脚本展示用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 获取方式（`online-archive` / `download` / `from-archive` / `copy-from-user` / `remote-data`）。
    pub acquisition: String,
    /// `from-archive` / `copy-from-user` 的来源组件 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `download` 的安装文件名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// 下载地址列表（有序；上游在前、镜像在后）。
    #[serde(default)]
    pub urls: Vec<AssetUrl>,
    /// 资产字节数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// 资产 SHA256（64 位小写 hex）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 相对目标根的安装目录（正斜杠）。
    pub target: String,
    /// `deps`（默认）或 `data`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_root: Option<String>,
    /// 许可证标识。
    pub license: String,
    /// 「对应源码」入口列表（GPL/LGPL 合规）。
    #[serde(default)]
    pub source_urls: Vec<String>,
    /// 对应源码归档的精确地址（有则随 NOTICE 展示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_archive_url: Option<String>,
    /// 构建脚本/来源（如 cyanrip 的 MSYS2 workflow；合规溯源用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_url: Option<String>,
    /// 固定子文件 SHA256（审计及托管工具的安装/修复校验）。
    #[serde(default)]
    pub pinned_binaries: BTreeMap<String, String>,
    /// 解压白名单（语义同 [`ComponentSpec::files`]）。
    #[serde(default)]
    pub files: Vec<String>,
    /// 安装后必须存在的相对文件。
    #[serde(default)]
    pub required_files: Vec<String>,
    /// 中文备注（许可/分发边界）。
    #[serde(default)]
    pub note: String,
    /// R75：官方获取入口（`vendorPage` / `downloadPage` / `downloadUrl` / `checksumUrl` /
    /// `notes`）；只用于展示与「打开官方页面」，**不参与安装逻辑**。
    ///
    /// URL 必须 HTTPS + 域名白名单（[`vendor::validate_vendor_url`]）；命令层只允许
    /// `deps::vendor::open_vendor_link_with` 从本字段取 URL，不接受前端传入任意地址。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<ComponentLinks>,
}

/// `deps-lock.json` 顶层结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepsLock {
    /// schema 版本（必须等于 [`DEPS_LOCK_SCHEMA`]）。
    pub schema: u32,
    /// 目录版本（单调递增；未来 L2 签名目录的防回滚依据）。
    pub catalog_version: u64,
    /// 发布通道（`stable` / `beta`）。
    pub release_channel: String,
    /// 生成时间（UTC ISO-8601）。
    pub generated_at: String,
    /// 过期时间（UTC ISO-8601；过期只提示，不阻断离线导入）。
    pub expires_at: String,
    /// 维护说明（人类可读）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// R75：**不随包分发**的外部工具（MakeMKV/WebView2）官方获取入口。
    ///
    /// key = 外部工具稳定 id（`makemkv` / `webview2`）；字段同组件 `links`
    /// （另可带 `displayName`）。它们**不属于**安装器管理的组件，不进
    /// [`LockComponent`]/manifest 状态机，只供依赖页/抓取页展示与「打开官方页面」。
    #[serde(default)]
    pub vendor_links: BTreeMap<String, ComponentLinks>,
    /// 组件 key → 组件条目（`BTreeMap` 保证稳定排序，便于 diff/审查）。
    pub components: BTreeMap<String, LockComponent>,
}

/// 解析并校验 `deps-lock.json`（首次访问时执行一次，进程内缓存）。
///
/// 失败直接 panic：锁文件是编译期嵌入的发布数据，坏锁必须让构建/启动暴露，而不是
/// 静默回退到「无校验安装」（安全底线）。
pub fn deps_lock() -> &'static DepsLock {
    static LOCK: OnceLock<DepsLock> = OnceLock::new();
    LOCK.get_or_init(|| {
        let parsed: DepsLock = serde_json::from_str(DEPS_LOCK_JSON).unwrap_or_else(|error| {
            panic!("deps-lock.json 解析失败（include_str! 数据损坏）：{error}")
        });
        if let Err(error) = validate_deps_lock(&parsed) {
            panic!("deps-lock.json 校验失败：{error}");
        }
        parsed
    })
}

/// 按稳定 id 查锁条目（支持 `componentId` 别名：`libbluray-jar` → `mpv_libbluray_j2se`）。
pub fn lock_component(id: &str) -> Option<&'static LockComponent> {
    let lock = deps_lock();
    if id == MKVTOOLNIX_ID {
        // 不支持的平台不能回退到下方的 componentId 别名扫描。
        return lock.components.get(mkvtoolnix_key()?);
    }
    if ps_binary(id).is_some() {
        return lock.components.get(ps_key(id)?);
    }
    if let Some(component) = lock.components.get(id) {
        return Some(component);
    }
    lock.components
        .values()
        .find(|component| component.component_id.as_deref() == Some(id))
}

/// 某个组件全部启用的下载地址（按锁文件顺序）。
pub fn lock_download_urls(id: &str) -> Vec<&'static str> {
    lock_component(id)
        .map(|component| {
            component
                .urls
                .iter()
                .filter(|asset| asset.enabled)
                .map(|asset| asset.url.as_str())
                .collect()
        })
        .unwrap_or_default()
}

/// 组件的「对应源码」入口（GPL 合规：随包/在线下载页展示；未知组件返回 `None`）。
pub fn source_code_url(id: &str) -> Option<&'static str> {
    lock_component(id)
        .and_then(|component| component.source_urls.first())
        .map(String::as_str)
}

/// 组件源码包/对应源码的精确下载地址（GPL 合规用；未知组件返回 `None`）。
pub fn source_archive_url(id: &str) -> Option<&'static str> {
    lock_component(id).and_then(|component| component.source_archive_url.as_deref())
}

/// 组件固定版本（来自 `deps-lock.json`；无版本概念/未知组件返回 `None`）。
///
/// 供命令层展示（`cd_tool_status` 等）与测试断言使用：**不再**在代码里另设
/// `CYANRIP_VERSION`/`FLAC_VERSION` 之类的零散常量，避免升级时两处漂移。
pub fn component_version(id: &str) -> Option<&'static str> {
    lock_component(id).and_then(|component| component.version.as_deref())
}

/// 校验锁文件结构（schema/版本/大小/哈希/HTTPS/相对路径/pinned 子文件哈希）。
///
/// 返回首个错误（中文，含组件 key），供 [`deps_lock`] panic 与单测 `expect_err` 使用。
pub fn validate_deps_lock(lock: &DepsLock) -> Result<(), String> {
    if lock.schema != DEPS_LOCK_SCHEMA {
        return Err(format!(
            "schema={} 不受支持（期望 {}）",
            lock.schema, DEPS_LOCK_SCHEMA
        ));
    }
    if lock.catalog_version == 0 {
        return Err("catalogVersion 必须为正整数".to_string());
    }
    for (field, value) in [
        ("generatedAt", lock.generated_at.as_str()),
        ("expiresAt", lock.expires_at.as_str()),
    ] {
        if !is_iso8601_utc(value) {
            return Err(format!("{field} 不是 UTC ISO-8601：{value:?}"));
        }
    }
    if lock.expires_at < lock.generated_at {
        return Err("expiresAt 早于 generatedAt".to_string());
    }
    if lock.release_channel.trim().is_empty() {
        return Err("releaseChannel 为空".to_string());
    }
    if lock.components.is_empty() {
        return Err("components 为空".to_string());
    }

    for (key, component) in &lock.components {
        validate_lock_component(key, component)?;
    }
    // R75：`vendorLinks`（不随包分发的外部工具）只做「链接白名单」校验，不进入安装清单。
    for (id, links) in &lock.vendor_links {
        if !is_safe_component_id(id) {
            return Err(format!("vendorLinks 的 key 不是稳定组件 id：{id:?}"));
        }
        vendor::validate_component_links(&format!("vendorLinks.{id}"), links, true)?;
    }
    Ok(())
}

/// 校验单个组件条目（供 [`validate_deps_lock`] 与单测的负向用例复用）。
fn validate_lock_component(key: &str, component: &LockComponent) -> Result<(), String> {
    let context = format!("组件 {key}");
    if component.target.trim().is_empty() {
        return Err(format!("{context} 缺 target"));
    }
    if !is_safe_relative_path(&component.target) {
        return Err(format!("{context} 的 target 不是安全相对路径"));
    }
    match component.target_root.as_deref() {
        None | Some("deps") | Some("data") => {}
        Some(other) => {
            return Err(format!(
                "{context} 的 targetRoot={other:?} 非法（只允许 deps/data）"
            ));
        }
    }
    match component.acquisition.as_str() {
        "online-archive" | "remote-data" => {}
        "download" => {
            let file_name = component.file_name.as_deref().unwrap_or_default();
            if file_name.is_empty() {
                return Err(format!("{context} 获取方式为 download 但缺 fileName"));
            }
            // R73 Minor：落盘文件名必须是安全相对路径（防 `..`/盘符/绝对路径注入）。
            if !is_safe_relative_path(file_name) {
                return Err(format!(
                    "{context} 的 fileName 不是安全相对路径：{file_name:?}"
                ));
            }
        }
        "from-archive" | "copy-from-user" => {
            if component.source.as_deref().is_none_or(str::is_empty) {
                return Err(format!(
                    "{context} 获取方式为 {} 但缺 source",
                    component.acquisition
                ));
            }
        }
        other => return Err(format!("{context} 的获取方式非法：{other:?}")),
    }

    if let Some(size) = component.size
        && size == 0
    {
        return Err(format!("{context} 的 size 必须为正"));
    }
    if let Some(sha256) = &component.sha256 {
        if !is_sha256_hex(sha256) {
            return Err(format!("{context} 的 sha256 不是 64 位小写 hex"));
        }
    }
    if matches!(
        component.acquisition.as_str(),
        "online-archive" | "download"
    ) && (component.size.is_none() || component.sha256.is_none())
    {
        return Err(format!("{context} 为可下载资产但缺少 size/sha256"));
    }

    let mut upstream = 0usize;
    for asset in &component.urls {
        if !asset.url.starts_with("https://") {
            return Err(format!("{context} 的下载地址必须为 HTTPS：{}", asset.url));
        }
        if MKVTOOLNIX_KEYS.contains(&key) {
            vendor::validate_vendor_url(&asset.url)?;
            if !asset.url.starts_with("https://mkvtoolnix.download/") {
                return Err(format!("{context} 只允许从 MKVToolNix 官方站点获取"));
            }
        }
        // R73 Minor：只统计**启用**的 upstream（占位/禁用条目不算「至少一个 upstream」）。
        if asset.enabled && asset.role == AssetUrlRole::Upstream {
            upstream += 1;
        }
    }
    if matches!(
        component.acquisition.as_str(),
        "online-archive" | "download" | "remote-data"
    ) && upstream == 0
    {
        return Err(format!("{context} 至少需要一个 upstream 下载地址"));
    }

    for source in &component.source_urls {
        if !(source.starts_with("https://") || source.starts_with("http://")) {
            return Err(format!("{context} 的 sourceUrls 必须是 URL：{source}"));
        }
    }
    if let Some(archive) = &component.source_archive_url
        && !archive.starts_with("https://")
    {
        return Err(format!(
            "{context} 的 sourceArchiveUrl 必须为 HTTPS：{archive}"
        ));
    }
    if let Some(build_url) = &component.build_url
        && !build_url.starts_with("https://")
    {
        return Err(format!("{context} 的 buildUrl 必须为 HTTPS：{build_url}"));
    }

    for (name, hash) in &component.pinned_binaries {
        if !is_safe_relative_path(name) {
            return Err(format!("{context} 的 pinnedBinaries 文件名不安全：{name}"));
        }
        if !is_sha256_hex(hash) {
            return Err(format!(
                "{context} 的 pinnedBinaries[{name}] 不是 64 位小写 hex"
            ));
        }
    }
    for entry in &component.files {
        let target = entry
            .split_once("=>")
            .map(|(_, target)| target)
            .unwrap_or(entry);
        if !is_safe_relative_path(target) {
            return Err(format!("{context} 的 files 条目不是安全相对路径：{entry}"));
        }
    }
    for required in &component.required_files {
        if !is_safe_relative_path(required) {
            return Err(format!(
                "{context} 的 requiredFiles 不是安全相对路径：{required}"
            ));
        }
    }
    if MKVTOOLNIX_KEYS.contains(&key) {
        let version = component.version.as_deref().unwrap_or_default();
        if component.component_id.as_deref() != Some(MKVTOOLNIX_ID)
            || component.acquisition != "online-archive"
            || component.target_root.as_deref().unwrap_or("deps") != "deps"
            || version.is_empty()
            || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            || component.target != format!("{MKVTOOLNIX_ID}/{version}")
            || component.files.is_empty()
        {
            return Err(format!("{context} 的组件、版本、目标目录或解压白名单无效"));
        }
        for file in component.files.iter().chain(&component.required_files) {
            let (source, target) = file.split_once("=>").unwrap_or((file, file));
            if !is_safe_relative_path(source) || !component.pinned_binaries.contains_key(target) {
                return Err(format!("{context} 的 {file} 路径不安全或缺少文件摘要"));
            }
        }
    }
    if component.license.trim().is_empty() {
        return Err(format!("{context} 缺 license"));
    }
    // R75：官方获取入口（存在即校验 HTTPS + 域名白名单；每个组件必须有官方页面落点）。
    if let Some(links) = component.links.as_ref() {
        vendor::validate_component_links(&format!("{context} 的 links"), links, true)?;
    }
    Ok(())
}

/// 64 位小写 hex（SHA256 格式断言）。
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 稳定组件/外部工具 id 格式：非空、≤64 字符、`[a-z0-9_-]`（用于 `vendorLinks` key 断言）。
fn is_safe_component_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

/// 安全相对路径：非空、非绝对、不含 `..`/盘符/反斜杠转义（仅做锁文件静态校验）。
fn is_safe_relative_path(path: &str) -> bool {
    let normalized = path.trim();
    if normalized.is_empty() || normalized.starts_with('/') || normalized.starts_with('\\') {
        return false;
    }
    if normalized.contains(':') || normalized.contains('\0') {
        return false;
    }
    !normalized
        .split(['/', '\\'])
        .any(|segment| segment == ".." || segment == ".")
}

/// 粗校验 UTC ISO-8601（`YYYY-MM-DDTHH:MM:SSZ`；锁文件生成脚本保证格式）。
fn is_iso8601_utc(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'Z'
        && bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19) || byte.is_ascii_digit()
        })
}

/// 命令层「固定清单」在锁文件里的 key（保持 R37/R55 顺序不变）。
const FIXED_COMPONENT_KEYS: [&str; 6] = [
    "mpv",
    "jre8",
    "libbluray-jar",
    "libmmbd",
    "keydb",
    "cyanrip",
];
/// CD 后端补充组件在锁文件里的 key。
const CD_COMPONENT_KEYS: [&str; 1] = ["flac"];

pub const REDUMPER_ID: &str = "redumper";
pub const REDUMPER_EXE: &str = if cfg!(windows) {
    "redumper.exe"
} else {
    "redumper"
};
pub const PS_IDS: [&str; 1] = [REDUMPER_ID];
const PS_KEYS: [&str; 2] = ["redumper-win-x64", "redumper-linux-x64"];

pub fn ps_binary(id: &str) -> Option<&'static str> {
    (id == REDUMPER_ID).then_some(REDUMPER_EXE)
}

fn ps_key(id: &str) -> Option<&'static str> {
    match (id, std::env::consts::OS, std::env::consts::ARCH) {
        (REDUMPER_ID, "windows", "x86_64") => Some(PS_KEYS[0]),
        (REDUMPER_ID, "linux", "x86_64") => Some(PS_KEYS[1]),
        _ => None,
    }
}

pub fn ps_spec(id: &str) -> Option<ComponentSpec> {
    let key = ps_key(id)?;
    deps_lock()
        .components
        .get(key)
        .map(|entry| spec_from_lock(key, entry))
}

pub const MKVTOOLNIX_ID: &str = "mkvtoolnix";
const MKVTOOLNIX_KEYS: [&str; 2] = ["mkvtoolnix-win-x64", "mkvtoolnix-linux-x64"];

fn mkvtoolnix_key() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some(MKVTOOLNIX_KEYS[0]),
        ("linux", "x86_64") => Some(MKVTOOLNIX_KEYS[1]),
        _ => None,
    }
}

/// mkvmerge、mkvpropedit 和 mkvextract 共用一个按需安装的组件，按当前平台选择固定资产。
pub fn mkvtoolnix_spec() -> Option<ComponentSpec> {
    let key = mkvtoolnix_key()?;
    deps_lock()
        .components
        .get(key)
        .map(|entry| spec_from_lock(key, entry))
}

/// 把锁条目转换为运行期规格（锁文件已通过 [`validate_deps_lock`]，这里可安全 unwrap）。
fn spec_from_lock(key: &str, component: &LockComponent) -> ComponentSpec {
    let acquisition = match component.acquisition.as_str() {
        "online-archive" => Acquisition::OnlineArchive,
        "download" => Acquisition::Download {
            file_name: component
                .file_name
                .clone()
                .unwrap_or_else(|| panic!("deps-lock.json 组件 {key} 缺 fileName")),
        },
        "from-archive" => Acquisition::FromArchive {
            source: component
                .source
                .clone()
                .unwrap_or_else(|| panic!("deps-lock.json 组件 {key} 缺 source")),
        },
        "copy-from-user" => Acquisition::CopyFromUser {
            source: component
                .source
                .clone()
                .unwrap_or_else(|| panic!("deps-lock.json 组件 {key} 缺 source")),
        },
        "remote-data" => Acquisition::RemoteData,
        other => panic!("deps-lock.json 组件 {key} 的获取方式非法：{other}"),
    };
    let target_root = match component.target_root.as_deref() {
        None | Some("deps") => TargetRoot::Deps,
        Some("data") => TargetRoot::Data,
        Some(other) => panic!("deps-lock.json 组件 {key} 的 targetRoot 非法：{other}"),
    };
    ComponentSpec {
        id: component
            .component_id
            .clone()
            .unwrap_or_else(|| key.to_string()),
        version: component.version.clone(),
        acquisition,
        urls: component.urls.clone(),
        size: component.size,
        sha256: component.sha256.clone(),
        target: component.target.clone(),
        target_root,
        license: component.license.clone(),
        files: component.files.clone(),
        required_files: component.required_files.clone(),
        source_urls: component.source_urls.clone(),
        pinned_binaries: component.pinned_binaries.clone(),
        note: component.note.clone(),
    }
}

/// 按 order 里的 key 从锁文件构造规格（缺失即 panic：锁文件与代码白名单必须同步）。
fn specs_from_lock(keys: &[&str]) -> Vec<ComponentSpec> {
    let lock = deps_lock();
    keys.iter()
        .map(|key| {
            let component = lock
                .components
                .get(*key)
                .unwrap_or_else(|| panic!("deps-lock.json 缺少组件 {key}"));
            spec_from_lock(key, component)
        })
        .collect()
}

/// cyanrip 组件 id（CD 抓轨后端；探测/UI 与清单共用）。
pub const CYANRIP_ID: &str = "cyanrip";
/// cyanrip 安装后的可执行文件名（下载资产名为 `cyanrip-win64.exe`，落盘统一为 `cyanrip.exe`）。
pub const CYANRIP_EXE: &str = "cyanrip.exe";

/// flac 组件 id（CD 编码和 MKV 内嵌 FLAC 无损分割）。
pub const FLAC_ID: &str = "flac";
/// `flac.exe`（GPL-2.0-or-later CLI）。
pub const FLAC_EXE: &str = "flac.exe";
/// `metaflac.exe`（GPL-2.0-or-later CLI；仅在需要事后改标签时使用）。
pub const FLAC_METAFLAC_EXE: &str = "metaflac.exe";
/// `libFLAC.dll`（BSD-3-Clause 库；**flac.exe/metaflac.exe 动态依赖它**，必须一起安装）。
pub const FLAC_LIBRARY_DLL: &str = "libFLAC.dll";

/// 固定版本组件清单（顺序即 UI 展示顺序；与 `deps-lock.json` / `docs/DEPENDENCIES.md` 一致）。
///
/// 返回新构造的 `Vec`：规格很小（7 项、几 KB），换来单测可修改副本，值得。
pub fn fixed_components() -> Vec<ComponentSpec> {
    specs_from_lock(&FIXED_COMPONENT_KEYS)
}
/// CD 后端补充组件（R54）：flac 编码器（Xiph 官方 Windows zip 的子路径提取）。
///
/// **为什么不并入 [`fixed_components`]**：命令层 `deps_status`/`resolve_installable_spec`
/// 仍是 R37 冻结的 zip 白名单契约（`commands.rs` 的固定列表/标签测试也按固定 6 项断言），
/// `fixed_components` 保持既有 6 项顺序不变；flac 通过本函数并入 [`all_components`]。
/// R67 起两组的版本/URL/哈希同样来自 `deps-lock.json`（`LIBBLURAY_JAR` 的 key 为
/// `libbluray-jar`，映射到探测 id `mpv_libbluray_j2se`）。
pub fn cd_components() -> Vec<ComponentSpec> {
    specs_from_lock(&CD_COMPONENT_KEYS)
}

/// 全部固定组件（命令层可见的 [`fixed_components`] + CD 后端补充组件 [`cd_components`]）。
///
/// 安装器 / 路径解析 / 后续 UI 接线统一用本函数；当前顺序为 mpv、jre8、jar、libmmbd、
/// keydb、cyanrip、flac、当前平台可用的 redumper 和 MKVToolNix。
pub fn all_components() -> Vec<ComponentSpec> {
    let mut specs = fixed_components();
    specs.extend(cd_components());
    specs.extend(PS_IDS.into_iter().filter_map(ps_spec));
    specs.extend(mkvtoolnix_spec());
    specs
}

/// 按 id 查固定规格（含 CD 后端补充组件）。
pub fn fixed_component(id: &str) -> Option<ComponentSpec> {
    all_components().into_iter().find(|spec| spec.id == id)
}

/// 按 id 只查 CD 后端补充组件（flac；cyanrip 在主清单中）。
pub fn cd_component(id: &str) -> Option<ComponentSpec> {
    cd_components().into_iter().find(|spec| spec.id == id)
}

/// 组件安装来源（持久化到清单，用于审计「这是从哪来的」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallSource {
    /// 在线下载。
    Online,
    /// 用户提供的离线包。
    Offline,
    /// 从用户已安装的第三方软件复制（LibMMBD）。
    Makemkv,
    /// 上游最新 release（R68 latest 实验频道；官方 digest 或用户显式确认实际 SHA256）。
    UpstreamLatest,
}

impl InstallSource {
    /// 稳定名称（展示/日志）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Makemkv => "makemkv",
            Self::UpstreamLatest => "upstream-latest",
        }
    }
}

/// 组件安装的可信模式（R67 / L1；持久化到清单，用于审计「这份字节凭什么可信」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrustMode {
    /// 与 `deps-lock.json` 固定的 (version, size, SHA256) 完全一致（在线/普通离线导入）。
    Pinned,
    /// 用户在本地离线导入中显式覆盖哈希（`verified=false`；仍通过容器/必需文件/PE x64 底线检查）。
    UserOverride,
    /// 随离线安装包提供的便携依赖（由发布方的打包流程锁定，运行期不再逐文件复核）。
    Bundled,
    /// 外部不可哈希组件（MakeMKV/libmmbd/KEYDB 等结构/语义校验）。
    ExternalUnpinned,
    /// 远程社区数据（KEYDB；无固定哈希）。
    RemoteData,
    /// **实验频道（latest）安装**（R68）：字节来自上游最新 release，只做官方 digest（若有）+
    /// 容器/PE/结构/兼容性冒烟的受控校验；`verified` 为 `false` 时表示上游未提供官方 digest、
    /// 由用户显式确认了实际 SHA256。UI 必须常驻黄色「实验」徽标，且不静默替换。
    Experimental,
}

impl TrustMode {
    /// 稳定名称（manifest/日志/前端展示）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::UserOverride => "user-override",
            Self::Bundled => "bundled",
            Self::ExternalUnpinned => "external-unpinned",
            Self::RemoteData => "remote-data",
            Self::Experimental => "experimental",
        }
    }
}

/// 安装频道（R68；默认 `stable` = 固定版本 + 严格固定哈希）。
///
/// - `stable`：只安装 `deps-lock.json` 固定的 (version, size, SHA256)，与旧行为完全一致；
/// - `latest`：可选实验频道，从上游最新 release 安装；必须由用户在依赖页二次确认后
///   **显式切换**，且安装流程永不静默替换现有安装（见 `deps::latest`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum InstallChannel {
    /// 稳定频道（默认）。
    #[default]
    Stable,
    /// 实验频道（latest；上游最新版本）。
    Latest,
}

impl InstallChannel {
    /// 稳定名称（manifest/日志/前端/设置文件共用）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Latest => "latest",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "稳定（固定版本）",
            Self::Latest => "实验（latest）",
        }
    }

    /// 解析稳定名称（大小写/空白不敏感；未知返回 `None`）。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "latest" => Some(Self::Latest),
            _ => None,
        }
    }

    /// 是否实验频道。
    pub const fn is_latest(self) -> bool {
        matches!(self, Self::Latest)
    }
}

/// 一次实验频道安装前保留的「上一版本」快照（R68 回滚依据）。
///
/// 安装 latest 时**不删除**原来的 stable 版本目录：新版安装到新的版本目录，本结构记录旧
/// 版本的关键清单字段，`Manifest::restore_previous` 可把记录原子恢复为 stable 状态；
/// UI「回滚到 stable」只需把当前（实验）版本目录移走，无需重新下载/复制文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviousInstall {
    /// 上一版本号（无版本概念为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 上一版本安装目录占用字节数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// 上一版本资产 SHA256。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 上一版本安装来源（R73：回滚后 `source` 不得残留 `upstream-latest` 实验值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<InstallSource>,
    /// 上一版本随包许可证字段（R73：回滚后 GPL/LGPL 审计字段不得丢失）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub license_files: Vec<String>,
    /// 上一版本被用户覆盖的原期望 SHA256（R73：回滚后审计/排障字段不得丢失）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// 上一版本安装目录（相对 deps 根的 `/` 分隔路径；回滚目标）。
    pub target: String,
    /// 上一版本字节是否通过固定 SHA256 校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// 上一版本可信模式。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_mode: Option<TrustMode>,
    /// 上一版本首次安装成功时间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    /// 上一版本实际命中的下载地址（排障用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
}

impl PreviousInstall {
    /// 从已安装记录创建快照；`fallback_target` 用于旧清单缺少 `target` 字段时回退到
    /// 固定清单的目标目录（stable 版本目录）。
    ///
    /// 未安装（`state != Installed`）返回 `None`（没有可回滚的旧版本）。
    pub fn from_record(record: &InstallRecord, fallback_target: &str) -> Option<Self> {
        if !record.is_installed() {
            return None;
        }
        Some(Self {
            version: record.version.clone(),
            size: record.size,
            sha256: record.sha256.clone(),
            source: record.source,
            license_files: record.license_files.clone(),
            expected_sha256: record.expected_sha256.clone(),
            target: record
                .target
                .clone()
                .unwrap_or_else(|| fallback_target.to_string()),
            verified: record.verified,
            trust_mode: record.trust_mode,
            installed_at: record.installed_at.clone(),
            download_url: record.download_url.clone(),
        })
    }
}

/// 单个组件的持久化安装记录（清单 `components.<id>`）。
///
/// R67 起新增字段全部为 `Option`/`Vec` 且带 `serde(default)`：schema 仍为 1，
/// 旧版本清单可直接读取、新版本写回旧版本也不会触发 `UnsupportedSchema`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallRecord {
    /// 当前状态（见模块文档状态机）。
    pub state: ComponentState,
    /// 已安装/尝试安装的版本（MakeMKV 部署记录 MakeMKV 版本）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 首次安装成功时间（UTC ISO-8601）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    /// 最近一次状态变化时间（UTC ISO-8601）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// 安装后目录/应用程序总字节数（`None` = 未知/数据组件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// 下载资产 SHA256（离线/在线一致；MakeMKV 复制为 DLL 的 SHA256）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 安装来源。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<InstallSource>,
    /// 相对 deps 根的目标目录（如 `mpv/0.42.0`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// 安装时记录的许可证标识（如 `GPL-3.0-or-later`；`None` = 数据组件/不适用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// 随包安装的许可证/NOTICE 文件（相对安装目录的 `/` 分隔路径，如 `COPYING.GPL`、
    /// `THIRD-PARTY-NOTICE.txt`），供离线包合规审计。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub license_files: Vec<String>,
    /// 最近一次失败原因（中文；成功安装后清空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 最近一次失败的**结构化类型**（R67 `errorKind`：`network_transient` /
    /// `link_unavailable` / `html_or_invalid_format` / `checksum_mismatch` /
    /// `archive_unsafe` / `missing_required_files`；成功安装后清空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// 字节是否通过固定 SHA256 校验（`false` = 用户显式覆盖，UI 需常驻「未校验」黄色徽标）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// 可信模式（`pinned` / `user-override` / `bundled` / `external-unpinned` / `remote-data`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_mode: Option<TrustMode>,
    /// 用户覆盖时被覆盖的原期望 SHA256（审计/排障）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// 实际命中成功的下载地址（多源 fallback 后；便于排查镜像健康度）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// 来源目录版本（内置 `deps-lock.json` 的 `catalogVersion`；未来 L2 签名目录用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_version: Option<u64>,
    /// 安装频道（R68；`None`/旧清单 = `stable`）。
    ///
    /// 只有实验频道安装会写 `latest`；一旦回滚/重装 stable 即回到 `stable`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<InstallChannel>,
    /// 实验频道安装前保留的上一版本（stable）快照；回滚依据（R68）。
    ///
    /// 普通 stable 安装恒为 `None`；实验频道安装成功时写入（若之前已有快照则沿用最早的
    /// stable 快照，避免「latest → latest 升级」把 stable 回滚目标覆盖掉）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<PreviousInstall>,
}

impl InstallRecord {
    /// 从未安装过的记录。
    pub fn missing(now: &str) -> Self {
        Self {
            state: ComponentState::Missing,
            version: None,
            installed_at: None,
            updated_at: Some(now.to_string()),
            size: None,
            sha256: None,
            source: None,
            target: None,
            license: None,
            license_files: Vec::new(),
            error: None,
            error_kind: None,
            verified: None,
            trust_mode: None,
            expected_sha256: None,
            download_url: None,
            catalog_version: None,
            channel: None,
            previous: None,
        }
    }

    /// 是否处于「已安装」终态。
    pub const fn is_installed(&self) -> bool {
        matches!(self.state, ComponentState::Installed)
    }

    /// 是否为实验频道（latest）安装（R68；旧清单没有该字段 = stable）。
    pub fn is_experimental(&self) -> bool {
        self.channel == Some(InstallChannel::Latest)
            || self.trust_mode == Some(TrustMode::Experimental)
    }

    /// 安装频道（旧清单/未安装按 stable 处理）。
    pub fn channel(&self) -> InstallChannel {
        self.channel.unwrap_or(InstallChannel::Stable)
    }

    /// 上一版本快照（仅实验频道安装有；stable 为 `None`）。
    pub fn previous_install(&self) -> Option<&PreviousInstall> {
        self.previous.as_ref()
    }

    /// 版本是否匹配（`expected` 为 `None` = 任何版本都接受）。
    pub fn version_matches(&self, expected: Option<&str>) -> bool {
        match (self.version.as_deref(), expected) {
            (_, None) => true,
            (Some(actual), Some(expected)) => actual == expected,
            (None, Some(_)) => false,
        }
    }
}

/// 一次成功安装要写入清单的元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledInfo {
    /// 安装版本。
    pub version: Option<String>,
    /// 资产/安装结果字节数。
    pub size: Option<u64>,
    /// 资产 SHA256（MakeMKV 部署为 DLL 哈希）。
    pub sha256: Option<String>,
    /// 安装来源。
    pub source: InstallSource,
    /// 相对 deps 根的目标目录。
    pub target: Option<String>,
    /// 字节是否通过固定 SHA256 校验（`false` = 用户覆盖；`None` = 不适用/未知）。
    pub verified: Option<bool>,
    /// 可信模式。
    pub trust_mode: Option<TrustMode>,
    /// 用户覆盖时被覆盖的原期望 SHA256。
    pub expected_sha256: Option<String>,
    /// 实际命中的下载地址（离线导入为 `None`）。
    pub download_url: Option<String>,
}

impl InstalledInfo {
    /// 旧字段集合的兼容构造（未显式指定 R67 新字段时：可信模式未知、下载地址未知）。
    ///
    /// 仅测试/外部拷贝部署（libmmbd）使用；首方安装器一律显式填写全部字段。
    pub fn legacy(
        version: Option<String>,
        size: Option<u64>,
        sha256: Option<String>,
        source: InstallSource,
        target: Option<String>,
    ) -> Self {
        Self {
            version,
            size,
            sha256,
            source,
            target,
            verified: None,
            trust_mode: None,
            expected_sha256: None,
            download_url: None,
        }
    }
}

/// 运行期清单（`deps/manifest.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    /// schema 版本；必须等于 [`SCHEMA_VERSION`]。
    pub schema: u32,
    /// 清单生成时间（UTC ISO-8601；组件状态变化时间见各记录的 `updatedAt`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<String>,
    /// 组件 id → 安装记录（`BTreeMap` 保证 JSON key 稳定排序，便于 diff/审查）。
    #[serde(default)]
    pub components: BTreeMap<String, InstallRecord>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            generated_at: None,
            components: BTreeMap::new(),
        }
    }
}

impl Manifest {
    /// 空白清单（带当前时间戳）。
    pub fn new(now: SystemTime) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            generated_at: Some(system_time_to_iso8601(now)),
            components: BTreeMap::new(),
        }
    }

    /// 读取清单；文件不存在时返回按当前时间新建的空白清单。
    ///
    /// 损坏的 JSON / 未知 schema 必须报错（**不静默覆盖用户数据**）；调用方可决定
    /// 重命名坏文件后重建（见 [`Manifest::load_or_recover`]）。
    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(SystemTime::now()));
            }
            Err(error) => {
                return Err(ManifestError::Io {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                });
            }
        };
        let manifest: Self =
            serde_json::from_slice(&bytes).map_err(|error| ManifestError::Json {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        if manifest.schema != SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedSchema {
                found: manifest.schema,
                expected: SCHEMA_VERSION,
            });
        }
        Ok(manifest)
    }

    /// 读取清单；**仅 JSON 损坏**时把坏文件改名备份（`.corrupt-<时间戳>-<唯一后缀>`）并返回空白清单。
    ///
    /// 兼容入口（命令层启动自愈用）：`Io`（例如杀软/共享冲突短暂占用）与 `UnsupportedSchema`
    /// （降级版本遇到新 schema）**不再**被当成损坏清空——这里返回空白清单且不动原文件，调用方
    /// 只能用于「读不到就跳过」的 best-effort 场景，**不得**把返回值直接 `save` 回去覆盖原文件。
    /// 安装器的读-改-写路径必须用 [`Manifest::load_or_recover_checked`] 或
    /// [`with_manifest_lock`] + 本函数的严格变体。
    pub fn load_or_recover(path: &Path, now: SystemTime) -> Self {
        match Self::load(path) {
            Ok(manifest) => manifest,
            Err(ManifestError::Json { .. }) => Self::recover_corrupt_json(path, now),
            // 瞬时 IO / 未来 schema：不备份、不删除、不当作空清单落盘（调用方自行判断）。
            Err(_) => Self::new(now),
        }
    }

    /// 严格读取：只有 JSON 损坏才备份自愈（返回空白清单）；`Io` / `UnsupportedSchema` 原样返回错误。
    ///
    /// 这是安装器唯一允许的「读-改-写」入口（还必须套 [`with_manifest_lock`]）。
    pub fn load_or_recover_checked(path: &Path, now: SystemTime) -> Result<Self, ManifestError> {
        match Self::load(path) {
            Ok(manifest) => Ok(manifest),
            Err(ManifestError::Json { .. }) => Ok(Self::recover_corrupt_json(path, now)),
            Err(error) => Err(error),
        }
    }

    /// 备份损坏 JSON 并返回空白清单（best effort 改名；改名失败也不阻塞安装）。
    fn recover_corrupt_json(path: &Path, now: SystemTime) -> Self {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| MANIFEST_FILE_NAME.to_string());
        let seconds = now
            .duration_since(UNIX_EPOCH)
            .map(|delta| delta.as_secs())
            .unwrap_or(0);
        // 唯一后缀：同一秒内连续两次损坏不会互相覆盖备份（R40 Nit）。
        let backup =
            path.with_file_name(format!("{file_name}.corrupt-{seconds}-{}", unique_suffix()));
        let _ = fs::rename(path, &backup);
        Self::new(now)
    }

    /// 原子写入清单（同目录临时文件 + rename；Windows 上 rename 覆盖普通文件是原子的）。
    pub fn save(&self, path: &Path) -> Result<(), ManifestError> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent).map_err(|error| ManifestError::Io {
                path: parent.to_path_buf(),
                message: error.to_string(),
            })?;
        }
        let mut json = serde_json::to_string_pretty(self).map_err(|error| ManifestError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
        json.push('\n');

        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| MANIFEST_FILE_NAME.to_string());
        let tmp = path.with_file_name(format!("{file_name}.tmp-{}", unique_suffix()));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, path)
        })();
        match write_result {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = fs::remove_file(&tmp);
                Err(ManifestError::Io {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                })
            }
        }
    }

    /// 查询组件记录。
    pub fn status(&self, id: &str) -> Option<&InstallRecord> {
        self.components.get(id)
    }

    /// 组件是否已安装（可选校验版本）。
    pub fn is_installed(&self, id: &str, version: Option<&str>) -> bool {
        self.status(id)
            .is_some_and(|record| record.is_installed() && record.version_matches(version))
    }

    /// 已安装版本。
    pub fn installed_version(&self, id: &str) -> Option<&str> {
        self.status(id)
            .filter(|record| record.is_installed())
            .and_then(|record| record.version.as_deref())
    }

    /// 状态机迁移（唯一合法的状态写入口）。
    ///
    /// 非法迁移返回 [`ManifestError::InvalidTransition`]，且**不改动清单**。
    /// 同一状态重复迁移视为幂等 no-op（只补 `updatedAt`）。
    pub fn transition(
        &mut self,
        id: &str,
        next: ComponentState,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        let timestamp = system_time_to_iso8601(now);
        let entry = self
            .components
            .entry(id.to_string())
            .or_insert_with(|| InstallRecord::missing(&timestamp));
        if !entry.state.can_transition_to(next) {
            return Err(ManifestError::InvalidTransition {
                id: id.to_string(),
                from: entry.state,
                to: next,
            });
        }
        if entry.state != next {
            entry.state = next;
            // 进入 Failed/Missing 说明上一次安装作废：清掉成功时间戳与错误以外的残留。
            if matches!(next, ComponentState::Missing) {
                entry.installed_at = None;
            }
            entry.updated_at = Some(timestamp);
        } else if entry.updated_at.is_none() {
            entry.updated_at = Some(timestamp);
        }
        Ok(())
    }

    /// 记录安装成功（`* → Installed`，同时写入版本/大小/哈希/来源/目标）。
    pub fn record_installed(
        &mut self,
        id: &str,
        info: InstalledInfo,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        let timestamp = system_time_to_iso8601(now);
        self.transition(id, ComponentState::Installed, now)?;
        let Some(entry) = self.components.get_mut(id) else {
            // `transition` 保证记录存在；这里只是不 panic 的防御分支。
            return Err(ManifestError::InvalidTransition {
                id: id.to_string(),
                from: ComponentState::Missing,
                to: ComponentState::Installed,
            });
        };
        entry.version = info.version;
        entry.size = info.size;
        entry.sha256 = info.sha256;
        entry.source = Some(info.source);
        entry.target = info.target;
        entry.error = None;
        entry.error_kind = None;
        // R67：可信模式/来源/覆盖留痕（全部可空，旧清单反序列化为 None）。
        entry.verified = info.verified;
        entry.trust_mode = info.trust_mode;
        entry.expected_sha256 = info.expected_sha256;
        entry.download_url = info.download_url;
        entry.catalog_version = Some(deps_lock().catalog_version);
        // R68：stable 安装会清除实验频道状态（channel/previous）；实验频道安装随后由
        // [`Manifest::record_latest_installed`] 覆盖回 latest + previous 快照。
        entry.channel = Some(InstallChannel::Stable);
        entry.previous = None;
        // 「首次安装成功时间」：重装/升级不得覆写（R40 Nit）。
        entry.installed_at.get_or_insert(timestamp.clone());
        entry.updated_at = Some(timestamp);
        Ok(())
    }

    /// 记录一次**实验频道（latest）安装成功**（R68）。
    ///
    /// 在 [`Manifest::record_installed`] 的基础之上写入：
    /// - `channel = latest`（UI 常驻黄色「实验」徽标、回滚入口的依据）；
    /// - `previous = <安装前 stable 版本快照>`（回滚目标；调用方负责确认旧目录仍完好；首次
    ///   安装、此前没有稳定版本时允许为 `None`——此时 UI 不显示回滚按钮）。
    ///
    /// 注意：`previous` 由调用方决定（如果是 latest → latest 升级，应沿用**最早的 stable**
    /// 快照，而不是把当前 latest 当成回滚目标）。
    pub fn record_latest_installed(
        &mut self,
        id: &str,
        info: InstalledInfo,
        previous: Option<PreviousInstall>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        self.record_installed(id, info, now)?;
        if let Some(entry) = self.components.get_mut(id) {
            entry.channel = Some(InstallChannel::Latest);
            entry.previous = previous;
            entry.updated_at = Some(system_time_to_iso8601(now));
        }
        Ok(())
    }

    /// 回滚到实验频道安装前保留的上一版本（R68「回滚到 stable」的清单部分）。
    ///
    /// 只恢复清单字段（版本/大小/哈希/目标目录/可信模式/频道 = stable），**不动磁盘**：
    /// 旧版本目录在实验安装期间从未被删除，调用方只需把当前实验版本目录移走即可
    /// （见 `deps::latest::rollback_to_stable`）。
    ///
    /// 返回被恢复的上一版本快照；记录不可用（未安装/没有 previous）返回 `Ok(None)`。
    pub fn restore_previous(
        &mut self,
        id: &str,
        now: SystemTime,
    ) -> Result<Option<PreviousInstall>, ManifestError> {
        let Some(record) = self.components.get(id) else {
            return Ok(None);
        };
        if !record.is_installed() || record.previous.is_none() {
            return Ok(None);
        }
        // 先补齐合法状态（理论上已是 Installed；重复迁移是幂等 no-op）。
        self.transition(id, ComponentState::Installed, now)?;
        let timestamp = system_time_to_iso8601(now);
        let Some(entry) = self.components.get_mut(id) else {
            return Ok(None);
        };
        let previous = entry.previous.take();
        let Some(previous) = previous else {
            return Ok(None);
        };
        entry.version = previous.version.clone();
        entry.size = previous.size;
        entry.sha256 = previous.sha256.clone();
        entry.source = previous.source;
        entry.license_files = previous.license_files.clone();
        entry.target = Some(previous.target.clone());
        entry.verified = previous.verified;
        entry.trust_mode = previous.trust_mode;
        entry.download_url = previous.download_url.clone();
        entry.expected_sha256 = previous.expected_sha256.clone();
        entry.channel = Some(InstallChannel::Stable);
        entry.error = None;
        entry.error_kind = None;
        entry.installed_at = previous
            .installed_at
            .clone()
            .or_else(|| entry.installed_at.clone());
        entry.updated_at = Some(timestamp);
        Ok(Some(previous))
    }

    /// 记录随包许可证信息（安装成功后调用；best effort 渲染在 `deps_status` 之外的审计字段）。
    ///
    /// `license_files` 是安装目录下的相对路径（`/` 分隔），由安装器扫描 `COPYING*`/`LICENSE*`/
    /// `NOTICE*`/`AUTHORS` 以及生成的 `THIRD-PARTY-NOTICE.txt` 得到；只增补字段，不改状态机。
    pub fn record_license(&mut self, id: &str, license: Option<&str>, license_files: Vec<String>) {
        if let Some(entry) = self.components.get_mut(id) {
            entry.license = license.map(str::to_string);
            entry.license_files = license_files;
        }
    }

    /// 恢复「重装失败但旧安装仍完好」的记录：状态回到 `Installed` 并保留失败说明。
    ///
    /// 用于 `force` 重装在中途失败、但目标目录/必需文件原样未动的场景（R40 Major）：
    /// 组件仍然可用，不能因为一次失败的重装把清单降级成 `Failed` 而让 UI/`pending_components`
    /// 误判「不可用」。失败原因写进 `error` 字段，与 `InstallEvent::Failed` 一起通知 UI。
    pub fn restore_installed(
        &mut self,
        id: &str,
        info: InstalledInfo,
        error: impl Into<String>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        // `Downloading → Installed` 非法；先补合法中间态 `Verifying`（其余状态可直接恢复）。
        if self.status(id).map(|record| record.state) == Some(ComponentState::Downloading) {
            self.transition(id, ComponentState::Verifying, now)?;
        }
        self.record_installed(id, info, now)?;
        if let Some(entry) = self.components.get_mut(id) {
            entry.error = Some(error.into());
        }
        Ok(())
    }

    /// 把组件标记为不可用（`Installed → Missing`），保留「为什么」直到下次成功安装。
    ///
    /// 典型场景：mpv 重装整体替换了共享安装目录，把同目录的 `libmmbd64.dll` 一起删掉
    /// （R40 Major：清单必须与磁盘一致，否则 UI 显示正常但解密静默失败）。
    pub fn record_unavailable(
        &mut self,
        id: &str,
        reason: impl Into<String>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        self.transition(id, ComponentState::Missing, now)?;
        if let Some(entry) = self.components.get_mut(id) {
            entry.version = None;
            entry.size = None;
            entry.sha256 = None;
            entry.source = None;
            entry.verified = None;
            entry.trust_mode = None;
            entry.expected_sha256 = None;
            entry.download_url = None;
            entry.error = Some(reason.into());
            entry.error_kind = None;
            entry.channel = None;
            entry.previous = None;
            entry.updated_at = Some(system_time_to_iso8601(now));
        }
        Ok(())
    }

    /// 记录安装失败（`* → Failed`，保存中文原因）。
    ///
    /// 已处于 `Installed` 时也允许迁移（例如「安装成功但部署失败」的后续阶段），
    /// 但会保留原有版本/哈希，避免把已知安装信息抹掉后误判为未安装。
    pub fn record_failed(
        &mut self,
        id: &str,
        error: impl Into<String>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        self.record_failed_with_kind(id, None, error, now)
    }

    /// [`Manifest::record_failed`] 的带结构化错误类型版本（R67 `errorKind`）。
    ///
    /// `kind` 为前端/排障用的稳定分类（见 `deps::downloader::DownloadError::error_kind`）；
    /// `None` 表示该失败没有可分类维度（清单损坏/IO 等）。
    pub fn record_failed_with_kind(
        &mut self,
        id: &str,
        kind: Option<&str>,
        error: impl Into<String>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        self.transition(id, ComponentState::Failed, now)?;
        if let Some(entry) = self.components.get_mut(id) {
            entry.error = Some(error.into());
            entry.error_kind = kind.map(str::to_string);
        }
        Ok(())
    }

    /// 记录用户取消的安装（**不是失败**）：状态回到 `Missing`（未安装），保留
    /// `[INSTALL_CANCELLED]` 说明与 `errorKind="cancelled"`，让依赖页刷新后显示
    /// 「未安装 + 上次安装已取消」而不是把取消谎报成失败/成功。
    ///
    /// 状态机路径：`Downloading/Verifying/Failed/Installed → Failed → Missing`（合法迁移；
    /// 取消可能发生在校验阶段，`Verifying → Missing` 非法，故经 `Failed` 中转）。
    pub fn record_cancelled(
        &mut self,
        id: &str,
        reason: impl Into<String>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        self.transition(id, ComponentState::Failed, now)?;
        self.transition(id, ComponentState::Missing, now)?;
        if let Some(entry) = self.components.get_mut(id) {
            entry.version = None;
            entry.size = None;
            entry.sha256 = None;
            entry.source = None;
            entry.verified = None;
            entry.trust_mode = None;
            entry.expected_sha256 = None;
            entry.download_url = None;
            entry.channel = None;
            entry.previous = None;
            entry.error = Some(reason.into());
            entry.error_kind = Some("cancelled".to_string());
            entry.updated_at = Some(system_time_to_iso8601(now));
        }
        Ok(())
    }

    /// 记录一次「失败但现有安装保持可用」的诊断（R68 实验频道安装失败路径）。
    ///
    /// 与 [`Manifest::record_failed_with_kind`] 不同：**不改状态机/不动版本字段**，只把失败
    /// 原因写到已安装记录的 `error`/`errorKind` 上（实验频道安装失败时旧 stable 安装仍然
    /// 可用，不能把它降级成 `Failed`/`Missing`）。记录未安装时等价于 `record_failed_with_kind`。
    pub fn record_warning_keep_state(
        &mut self,
        id: &str,
        kind: Option<&str>,
        error: impl Into<String>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        let installed = self.status(id).is_some_and(|record| record.is_installed());
        if !installed {
            return self.record_failed_with_kind(id, kind, error, now);
        }
        if let Some(entry) = self.components.get_mut(id) {
            entry.error = Some(error.into());
            entry.error_kind = kind.map(str::to_string);
            entry.updated_at = Some(system_time_to_iso8601(now));
        }
        Ok(())
    }

    /// 记录「外部拷贝部署」成功（LibMMBD：状态直接 Missing → Installed，来源 `makemkv`）。
    ///
    /// LibMMBD 无固定哈希（跟随用户 MakeMKV），可信模式记为 `external-unpinned`。
    pub fn record_deployed(
        &mut self,
        id: &str,
        version: Option<&str>,
        sha256: Option<&str>,
        size: Option<u64>,
        now: SystemTime,
    ) -> Result<(), ManifestError> {
        self.record_installed(
            id,
            InstalledInfo {
                version: version.map(str::to_string),
                size,
                sha256: sha256.map(str::to_string),
                source: InstallSource::Makemkv,
                target: fixed_component(id).map(|spec| spec.target),
                verified: None,
                trust_mode: Some(TrustMode::ExternalUnpinned),
                expected_sha256: None,
                download_url: None,
            },
            now,
        )
    }

    /// 卸载/清理记录（状态回到 `Missing`，保留 `updatedAt` 与目标目录线索）。
    pub fn remove_component(&mut self, id: &str, now: SystemTime) -> Result<(), ManifestError> {
        self.transition(id, ComponentState::Missing, now)?;
        if let Some(entry) = self.components.get_mut(id) {
            entry.version = None;
            entry.size = None;
            entry.sha256 = None;
            entry.source = None;
            entry.verified = None;
            entry.trust_mode = None;
            entry.expected_sha256 = None;
            entry.download_url = None;
            entry.error = None;
            entry.error_kind = None;
            entry.channel = None;
            entry.previous = None;
        }
        Ok(())
    }

    /// 把崩溃遗留的中间态（Downloading/Verifying）标记为失败，返回被修复的组件 id。
    ///
    /// 单测/启动自愈路径调用；`#[allow]` 不需要——返回值供调用方记日志。
    pub fn recover_transient(&mut self, now: SystemTime) -> Vec<String> {
        let timestamp = system_time_to_iso8601(now);
        let mut recovered = Vec::new();
        for (id, record) in &mut self.components {
            if matches!(
                record.state,
                ComponentState::Downloading | ComponentState::Verifying
            ) {
                record.state = ComponentState::Failed;
                record.error = Some("上次安装被中断（应用退出/崩溃），可重试".to_string());
                record.updated_at = Some(timestamp.clone());
                recovered.push(id.clone());
            }
        }
        recovered
    }

    /// 删除记录（用户「彻底移除」；与 [`Manifest::remove_component`] 的区别是连记录也删掉）。
    pub fn forget(&mut self, id: &str) -> Option<InstallRecord> {
        self.components.remove(id)
    }
}

/// 在「清单路径级」进程内互斥锁内执行闭包，把读-改-写串行化。
///
/// 背景（R40 Blocking）：`Installer` 会被 `spawn_blocking` 并发调用；两个并发安装各自
/// `load → mutate → save` 会丢失更新（最后写入者覆盖），更糟的是 `Io` 错误若被当成 JSON 损坏
/// 还会静默清空其它组件记录。锁按清单绝对路径分桶，不同 deps 根互不阻塞。
///
/// 约束：**不要在同一个清单路径上嵌套调用**（`std::sync::Mutex` 不可重入）；锁内不要调用
/// 会再次进入本函数的 helper。跨进程场景（同一用户同时开两个 Blushift）仍由「应用单实例」
/// + 原子 rename 落盘兜底；本锁保证进程内线程安全。
pub fn with_manifest_lock<T>(path: &Path, operation: impl FnOnce() -> T) -> T {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    // R73 Minor：锁 key 必须与「同一清单文件」的写法差异无关（Windows 大小写不敏感、
    // `/` 与 `\` 等价、折叠重复分隔符、忽略 `\\?\` 前缀），否则同一文件会拿到两把锁。
    let key = normalize_manifest_lock_key(path);
    let mutex = {
        let mut guard = locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    let _guard = mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    operation()
}

/// 清单路径 → 互斥锁分桶 key（Windows 语义：大小写不敏感、`/`≡`\`、折叠重复分隔符、
/// 忽略 `\\?\` 前缀与末尾分隔符；与 `jre::same_path` 的归一化规则一致）。
fn normalize_manifest_lock_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', r"\");
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let mut normalized = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\\' && normalized.ends_with('\\') {
            continue;
        }
        normalized.push(ch);
    }
    normalized.trim_end_matches('\\').to_ascii_lowercase()
}

/// 清单读写/状态机错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// 文件 IO 失败（路径 + 原因）。
    Io { path: PathBuf, message: String },
    /// JSON 解析/序列化失败。
    Json { path: PathBuf, message: String },
    /// schema 版本不受支持。
    UnsupportedSchema { found: u32, expected: u32 },
    /// 非法状态迁移（状态机保证不会出现「下载一半直接已安装」这类记录）。
    InvalidTransition {
        id: String,
        from: ComponentState,
        to: ComponentState,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "依赖清单文件操作失败（{}）：{message}",
                    path.display()
                )
            }
            Self::Json { path, message } => {
                write!(
                    formatter,
                    "依赖清单格式错误（{}）：{message}",
                    path.display()
                )
            }
            Self::UnsupportedSchema { found, expected } => write!(
                formatter,
                "依赖清单 schema 版本不受支持（文件 {found}，应用期望 {expected}）；请升级 Blushift 或删除该清单"
            ),
            Self::InvalidTransition { id, from, to } => {
                write!(formatter, "组件 {id} 非法状态迁移：{from:?} → {to:?}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

/// [`ComponentState`] 的合法迁移表（R34 状态机；状态定义在 `deps/mod.rs`，下载器/安装器共用）。
impl ComponentState {
    /// 稳定的小写名称（日志/断言用；与 serde 序列化结果一致）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Installed => "installed",
            Self::Failed => "failed",
        }
    }

    /// 中文标签（UI 用）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Missing => "未安装",
            Self::Downloading => "下载中",
            Self::Verifying => "校验中",
            Self::Installed => "已安装",
            Self::Failed => "安装失败",
        }
    }

    /// 是否终态（可在清单里安全持久化；中间态崩溃后必须由 [`Manifest::recover_transient`] 修复）。
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Missing | Self::Installed | Self::Failed)
    }

    /// 状态迁移是否合法。
    ///
    /// 关键约束：`Downloading → Installed` **不允许**（必须先经过 Verifying，保证哈希校验
    /// 一定发生在「已安装」之前）；`Missing → Verifying` 也不允许（没有下载内容可供校验）。
    pub const fn can_transition_to(self, next: Self) -> bool {
        if matches!(
            (self, next),
            (Self::Missing, Self::Missing)
                | (Self::Downloading, Self::Downloading)
                | (Self::Verifying, Self::Verifying)
                | (Self::Installed, Self::Installed)
                | (Self::Failed, Self::Failed)
        ) {
            return true;
        }
        match (self, next) {
            // 开始安装 / 外部复制部署（LibMMBD 无需下载）。
            (Self::Missing, Self::Downloading | Self::Installed) => true,
            // 首次尝试即失败（连中间态都没落盘时）也要允许记录失败原因。
            (Self::Missing, Self::Failed) => true,
            // 下载完成进入校验；失败可回退为 Missing（取消/清理）。
            (Self::Downloading, Self::Verifying | Self::Failed | Self::Missing) => true,
            // 校验通过才算安装完成；校验失败可重下或失败。
            (Self::Verifying, Self::Installed | Self::Failed | Self::Downloading) => true,
            // 升级/重装/卸载/部署失败。
            (Self::Installed, Self::Downloading | Self::Missing | Self::Failed) => true,
            // 重试。
            (Self::Failed, Self::Downloading | Self::Missing | Self::Installed) => true,
            _ => false,
        }
    }

    /// 执行迁移（非法时返回错误）。
    pub fn transition_to(self, next: Self) -> Result<Self, ManifestError> {
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(ManifestError::InvalidTransition {
                id: String::new(),
                from: self,
                to: next,
            })
        }
    }
}

/// 进程内唯一后缀（临时文件/备份目录名；pid + 自增序号，无需随机数依赖）。
pub(crate) fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{sequence}", std::process::id())
}

/// `SystemTime` → UTC ISO-8601 秒级时间戳；早于 epoch 的时间钳到 epoch（清单不记录未来/负时间）。
pub fn system_time_to_iso8601(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    unix_seconds_to_iso8601(seconds)
}

/// Unix 秒 → UTC ISO-8601（`YYYY-MM-DDTHH:MM:SSZ`）。
pub fn unix_seconds_to_iso8601(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        remainder / 3_600,
        (remainder % 3_600) / 60,
        remainder % 60
    )
}

/// 公历日期换算（Howard Hinnant `civil_from_days`；`days` 为 1970-01-01 起的天数）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365; // [0, 399]
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100); // [0, 365]
    let month_prime = (5 * day_of_year + 2) / 153; // [0, 11]
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1; // [1, 31]
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    }; // [1, 12]
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;
    use crate::deps::{jre, keydb, libmmbd, mpv};

    fn fixed(label: &str) -> SystemTime {
        UNIX_EPOCH + std::time::Duration::from_secs(label.parse().unwrap())
    }

    #[test]
    fn fixed_components_match_documented_table() {
        let specs = fixed_components();
        let ids: Vec<&str> = specs.iter().map(|spec| spec.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "mpv",
                "jre8",
                "mpv_libbluray_j2se",
                "libmmbd",
                "keydb",
                "cyanrip",
            ]
        );

        let mpv = fixed_component("mpv").unwrap();
        assert_eq!(mpv.version.as_deref(), Some("0.42.0"));
        assert_eq!(mpv.primary_url(), Some(lock_download_urls("mpv")[0]));
        assert!(mpv.primary_url().unwrap().starts_with("https://"));
        assert_eq!(mpv.size, Some(65_699_428));
        assert_eq!(
            mpv.sha256.as_deref(),
            Some("c7d4ff6a67dd33659f71d81efa56335fea2213c7522fd67235f3abf0d9ea1dbd")
        );
        assert_eq!(mpv.target, "mpv/0.42.0");
        assert!(mpv.is_downloadable());
        assert!(mpv.has_checksum());
        assert!(mpv.required_files.contains(&"mpv.exe".to_string()));
        // 多源 fallback：上游在前、镜像占位默认不启用。
        assert_eq!(mpv.urls.len(), 2);
        assert_eq!(mpv.urls[0].role, AssetUrlRole::Upstream);
        assert!(mpv.urls[0].enabled);
        assert_eq!(mpv.urls[1].role, AssetUrlRole::Mirror);
        assert!(!mpv.urls[1].enabled, "镜像占位未部署时必须 enabled=false");
        assert_eq!(mpv.download_urls().len(), 1);

        let jre = fixed_component("jre8").unwrap();
        assert_eq!(jre.size, Some(40_149_424));
        assert_eq!(
            jre.sha256.as_deref(),
            Some("24c1162da5716dc261a57544a9a97ab302f5b3bd425ebea68769a39a29af3efe")
        );
        assert_eq!(jre.target, "jre8/8u514");
        assert!(
            jre.required_files
                .contains(&"bin/server/jvm.dll".to_string())
        );

        let jars = fixed_component("mpv_libbluray_j2se").unwrap();
        assert_eq!(jars.version.as_deref(), Some("1.5.1"));
        assert!(matches!(
            jars.acquisition,
            Acquisition::FromArchive { ref source } if source == "mpv"
        ));
        assert!(!jars.is_downloadable());
        assert_eq!(jars.files.len(), 2);
        // 锁文件 key 为 `libbluray-jar`，运行期 id 为 `mpv_libbluray_j2se`。
        assert!(lock_component("libbluray-jar").is_some());
        assert_eq!(
            lock_component("libbluray-jar")
                .unwrap()
                .component_id
                .as_deref(),
            Some("mpv_libbluray_j2se")
        );

        let libmmbd = fixed_component("libmmbd").unwrap();
        assert!(matches!(
            libmmbd.acquisition,
            Acquisition::CopyFromUser { ref source } if source == "makemkv"
        ));
        assert!(libmmbd.version.is_none(), "LibMMBD 无独立固定版本");
        assert!(libmmbd.download_urls().is_empty(), "不重分发，无下载地址");

        let keydb = fixed_component("keydb").unwrap();
        assert!(matches!(keydb.acquisition, Acquisition::RemoteData));
        assert_eq!(keydb.primary_url(), Some(lock_download_urls("keydb")[0]));
        assert!(keydb.version.is_none());
        // R40 Major：KEYDB 私有副本在应用数据根（与 deps 同级），不是 deps/data/keydb。
        assert_eq!(keydb.target, "keydb");
        assert_eq!(keydb.target_root, TargetRoot::Data);

        let cyanrip = fixed_component(CYANRIP_ID).unwrap();
        assert_eq!(cyanrip.version.as_deref(), Some("0.9.3.1"));
        assert!(matches!(
            &cyanrip.acquisition,
            Acquisition::Download { file_name } if file_name == CYANRIP_EXE
        ));
        assert_eq!(
            cyanrip.primary_url(),
            Some(lock_download_urls("cyanrip")[0])
        );
        assert_eq!(cyanrip.size, Some(8_326_656));
        assert_eq!(
            cyanrip.sha256.as_deref(),
            Some("ea9075cad63ccecedfacefb8481c13b40d3ffb124a5c8c1bad7b408660a1c08d")
        );
        assert_eq!(cyanrip.target, "cyanrip/0.9.3.1");
        assert_eq!(cyanrip.license, "GPL-3.0-or-later");
        assert_eq!(cyanrip.required_files, vec![CYANRIP_EXE.to_string()]);
        // 兼容命令层：单文件下载不计入历史 `is_downloadable`（在线 zip）语义，但安装器支持。
        assert!(!cyanrip.is_downloadable());
        assert!(cyanrip.is_installer_supported());
        assert!(cyanrip.has_checksum());

        // flac 在 CD 补充组件里（命令层列表保持冻结，见 `cd_components` 文档）。
        let flac = cd_component(FLAC_ID).unwrap();
        assert_eq!(flac.version.as_deref(), Some("1.5.0"));
        assert!(matches!(flac.acquisition, Acquisition::OnlineArchive));
        assert_eq!(flac.primary_url(), Some(lock_download_urls("flac")[0]));
        assert_eq!(flac.size, Some(1_318_000));
        assert_eq!(
            flac.sha256.as_deref(),
            Some("53f1500f0d6e7c61379d7fee50d4a9f7f504c650009506d9ba015530d76c0dde")
        );
        assert_eq!(flac.target, "flac/1.5.0");
        assert_eq!(flac.license, "GPL-2.0-or-later");
        // 白名单 = 子路径映射；flac.exe/metaflac.exe 动态依赖的 libFLAC.dll 与许可证文本必须在内。
        assert!(flac.files.iter().any(|entry| entry.ends_with("flac.exe")));
        assert!(
            flac.files
                .iter()
                .any(|entry| entry.ends_with("libFLAC.dll"))
        );
        assert!(
            flac.required_files.contains(&FLAC_LIBRARY_DLL.to_string()),
            "flac.exe 依赖 libFLAC.dll，缺少它安装后无法运行"
        );
        assert!(
            flac.files.iter().any(|entry| entry.contains("COPYING.GPL")),
            "GPLv2 许可证文本必须随包提取"
        );
        assert!(
            flac.files
                .iter()
                .any(|entry| entry.contains("COPYING.Xiph")),
            "libFLAC 的 BSD-3 许可证文本必须随包提取"
        );
    }

    #[test]
    fn deps_lock_is_valid_single_source_of_truth() {
        let lock = deps_lock();
        validate_deps_lock(lock).expect("deps-lock.json 必须通过结构校验");
        assert_eq!(lock.schema, DEPS_LOCK_SCHEMA);
        assert!(lock.catalog_version > 0);
        assert_eq!(lock.release_channel, "stable");
        assert_eq!(lock.generated_at, "2027-01-02T08:29:04Z");
        assert_eq!(lock.expires_at, "2027-06-12T22:46:00Z");
        assert_eq!(lock.catalog_version, 2027010201);
        let expected_keys: Vec<&str> = FIXED_COMPONENT_KEYS
            .iter()
            .chain(CD_COMPONENT_KEYS.iter())
            .chain(PS_KEYS.iter())
            .chain(MKVTOOLNIX_KEYS.iter())
            .copied()
            .collect();
        assert_eq!(lock.components.len(), expected_keys.len());
        for key in expected_keys {
            assert!(lock.components.contains_key(key), "缺组件 key {key}");
        }
        // R75：每个组件都有官方获取入口（vendorPage 必填），外部工具在 vendorLinks 段。
        for (key, component) in &lock.components {
            let links = component
                .links
                .as_ref()
                .unwrap_or_else(|| panic!("组件 {key} 缺 links"));
            assert!(
                links
                    .vendor_page
                    .as_deref()
                    .is_some_and(|url| url.starts_with("https://")),
                "组件 {key} 缺 official vendorPage"
            );
            vendor::validate_component_links(&format!("组件 {key}"), links, true)
                .unwrap_or_else(|error| panic!("{error}"));
        }
        let mut vendor_ids: Vec<&str> = lock.vendor_links.keys().map(String::as_str).collect();
        vendor_ids.sort_unstable();
        assert_eq!(vendor_ids, vec!["makemkv", "webview2"]);
        let makemkv = lock.vendor_links.get("makemkv").unwrap();
        assert_eq!(
            makemkv.download_url.as_deref(),
            Some("https://download.makemkv.com/download/Setup_MakeMKV_v2.1.0.exe")
        );
        assert_eq!(
            makemkv.checksum_url.as_deref(),
            Some("https://download.makemkv.com/download/makemkv-sha-2.1.0.txt")
        );
        assert!(
            makemkv
                .display_name
                .as_deref()
                .is_some_and(|name| name.contains("MakeMKV"))
        );
        let webview2 = lock.vendor_links.get("webview2").unwrap();
        assert!(
            webview2
                .vendor_page
                .as_deref()
                .is_some_and(|url| url.contains("developer.microsoft.com")),
            "WebView2 必须有微软官方页面入口"
        );
        // 外部工具不是安装器管理组件：`lock_component` 查不到（只有 vendorLinks 有）。
        assert!(lock_component("makemkv").is_none());
        assert!(lock_component("webview2").is_none());

        // 全量断言：哈希格式 / 大小 / 全 HTTPS / HTTPS 源码 / pinned 子文件哈希。
        for (key, component) in &lock.components {
            for asset in &component.urls {
                assert!(asset.url.starts_with("https://"), "{key}: {}", asset.url);
            }
            if let Some(sha256) = &component.sha256 {
                assert!(is_sha256_hex(sha256), "{key} sha256 格式非法");
            }
            if let Some(size) = component.size {
                assert!(size > 0, "{key} size 必须为正");
            }
            for source in &component.source_urls {
                assert!(source.starts_with("https://"), "{key}: {source}");
            }
            for (name, hash) in &component.pinned_binaries {
                assert!(is_sha256_hex(hash), "{key} pinnedBinaries[{name}] 格式非法");
            }
            // 可下载资产必须同时有 size + sha256 + upstream URL。
            if matches!(
                component.acquisition.as_str(),
                "online-archive" | "download"
            ) {
                assert!(component.size.is_some(), "{key} 缺 size");
                assert!(component.sha256.is_some(), "{key} 缺 sha256");
                assert!(
                    component
                        .urls
                        .iter()
                        .any(|url| url.role == AssetUrlRole::Upstream && url.enabled),
                    "{key} 缺启用的 upstream URL"
                );
            }
        }

        // DOC 核对：mpv/flac/cyanrip 的 pinned 子文件哈希与离线包打包脚本使用的一致。
        let flac = lock.components.get("flac").unwrap();
        assert_eq!(
            flac.pinned_binaries.get("flac.exe").map(String::as_str),
            Some("ff23d9cbc11d18c02f262c3ee455830ea13fbe8d9876249f0bdf101e3ad66709")
        );
        assert_eq!(
            flac.pinned_binaries.get("libFLAC.dll").map(String::as_str),
            Some("f93499172875fc2c0df80b57086f32e3f39e835283952ee2a59a3d4ffb097644")
        );
        let mpv = lock.components.get("mpv").unwrap();
        assert_eq!(
            mpv.pinned_binaries.get("mpv.exe").map(String::as_str),
            Some("dd3e3adb8987bf88fc26d5f7d9cf9b5b096980f86b63698c3b1e2f34c654fe3b")
        );
        let jre = lock.components.get("jre8").unwrap();
        assert_eq!(
            jre.pinned_binaries
                .get("bin/server/jvm.dll")
                .map(String::as_str),
            Some("735e17086c1d7af54bf93fb5fd50cb59847d34fedc47e378725dc94d53dafeb1")
        );
    }

    #[test]
    fn mkvtoolnix_resolves_only_the_native_asset_and_checks_pins_and_host() {
        let spec = mkvtoolnix_spec();
        let supported = cfg!(all(
            target_arch = "x86_64",
            any(windows, target_os = "linux")
        ));
        assert_eq!(spec.is_some(), supported);
        assert_eq!(lock_component(MKVTOOLNIX_ID).is_some(), supported);
        assert_eq!(fixed_component(MKVTOOLNIX_ID), spec);
        assert!(
            !fixed_components()
                .iter()
                .any(|item| item.id == MKVTOOLNIX_ID)
        );
        if let Some(spec) = spec {
            assert!(spec.is_installer_supported() && spec.has_checksum());
            assert_eq!(
                spec.target,
                format!("mkvtoolnix/{}", spec.version.as_deref().unwrap())
            );
            let extension = if cfg!(windows) { ".7z" } else { ".AppImage" };
            assert!(spec.primary_url().unwrap().ends_with(extension));
        }
        for key in MKVTOOLNIX_KEYS {
            let component = &deps_lock().components[key];
            assert_eq!(component.license, "GPL-2.0-only");
            assert_eq!(
                component.links.as_ref().unwrap().download_url.as_ref(),
                Some(&component.urls[0].url)
            );
            let mut bad = component.clone();
            bad.urls[0].url = "https://mkvtoolnix.download.invalid/asset".into();
            assert!(validate_lock_component(key, &bad).is_err());
            for tool in ["mkvmerge", "mkvpropedit", "mkvextract"] {
                let (mapping, installed) = if key == MKVTOOLNIX_KEYS[0] {
                    (
                        format!("mkvtoolnix/{tool}.exe=>{tool}.exe"),
                        vec![format!("{tool}.exe")],
                    )
                } else {
                    let binary = format!("usr/bin/{tool}");
                    (binary.clone(), vec![tool.to_owned(), binary])
                };
                assert!(component.files.contains(&mapping), "{key}: {mapping}");
                for path in installed {
                    assert!(component.required_files.contains(&path), "{key}: {path}");
                    let mut bad = component.clone();
                    assert!(bad.pinned_binaries.remove(&path).is_some());
                    assert!(validate_lock_component(key, &bad).is_err());
                }
            }
        }
    }

    #[test]
    fn deps_lock_matches_probe_layer_and_runtime_specs() {
        // 锁文件版本必须与探测层期望版本严格一致（升级依赖时两处一起改，否则启动 panic）。
        assert_eq!(
            lock_component("mpv").unwrap().version.as_deref(),
            Some(mpv::EXPECTED_VERSION)
        );
        assert_eq!(
            lock_component("jre8").unwrap().version.as_deref(),
            Some(jre::EXPECTED_LABEL)
        );
        assert_eq!(
            lock_component("mpv_libbluray_j2se")
                .unwrap()
                .version
                .as_deref(),
            Some(mpv::JAR_VERSION)
        );
        assert_eq!(
            lock_component("libmmbd").unwrap().required_files,
            vec![libmmbd::DLL_NAME.to_string()]
        );
        assert_eq!(
            lock_component("keydb").unwrap().files,
            vec![keydb::FILE_NAME.to_string()]
        );

        // 运行期规格 id 覆盖全部探测组件。
        let ids: Vec<String> = all_components().into_iter().map(|spec| spec.id).collect();
        for probe_id in [
            mpv::ID,
            jre::ID,
            mpv::JAR_ID,
            libmmbd::ID,
            keydb::ID,
            CYANRIP_ID,
            FLAC_ID,
        ] {
            assert!(ids.iter().any(|id| id == probe_id), "缺组件 {probe_id}");
        }

        // 每个可安装组件都能从锁文件解析出**可用**下载地址（多源 fallback 至少 1 个）。
        for spec in all_components() {
            if spec.is_installer_supported() {
                assert!(
                    spec.has_download_url(),
                    "{} 无可用下载地址（deps-lock.json urls[] 需至少一个 enabled upstream）",
                    spec.id
                );
                assert_eq!(
                    spec.urls,
                    lock_component(&spec.id).unwrap().urls,
                    "{} 的 urls 必须直接来自锁文件",
                    spec.id
                );
            }
        }
    }

    #[test]
    fn deps_lock_validation_rejects_bad_hashes_urls_and_paths() {
        let ok = deps_lock().clone();

        let mut uppercase = ok.clone();
        uppercase.components.get_mut("mpv").unwrap().sha256 = Some("C7D4".to_string());
        assert!(
            validate_deps_lock(&uppercase).is_err(),
            "大写/短哈希必须拒绝"
        );

        let mut http = ok.clone();
        http.components.get_mut("mpv").unwrap().urls[0].url =
            "http://example.test/mpv.zip".to_string();
        assert!(validate_deps_lock(&http).is_err(), "非 HTTPS 必须拒绝");

        let mut zero_size = ok.clone();
        zero_size.components.get_mut("flac").unwrap().size = Some(0);
        assert!(validate_deps_lock(&zero_size).is_err(), "size=0 必须拒绝");

        let mut unsafe_target = ok.clone();
        unsafe_target.components.get_mut("mpv").unwrap().target = "../escape".to_string();
        assert!(
            validate_deps_lock(&unsafe_target).is_err(),
            "路径穿越必须拒绝"
        );

        let mut bad_pin = ok.clone();
        bad_pin
            .components
            .get_mut("flac")
            .unwrap()
            .pinned_binaries
            .insert("flac.exe".to_string(), "zz".to_string());
        assert!(
            validate_deps_lock(&bad_pin).is_err(),
            "pinned 哈希非法必须拒绝"
        );

        let mut no_upstream = ok.clone();
        no_upstream.components.get_mut("mpv").unwrap().urls = vec![AssetUrl {
            url: "https://mirror.test/mpv.zip".to_string(),
            role: AssetUrlRole::Mirror,
            enabled: true,
        }];
        assert!(
            validate_deps_lock(&no_upstream).is_err(),
            "缺 upstream 必须拒绝"
        );

        // R73 Minor：只有**禁用**的 upstream 不算「至少一个 upstream」。
        let mut disabled_upstream = ok.clone();
        disabled_upstream.components.get_mut("mpv").unwrap().urls = vec![
            AssetUrl {
                url: "https://upstream.test/mpv.zip".to_string(),
                role: AssetUrlRole::Upstream,
                enabled: false,
            },
            AssetUrl {
                url: "https://mirror.test/mpv.zip".to_string(),
                role: AssetUrlRole::Mirror,
                enabled: true,
            },
        ];
        assert!(
            validate_deps_lock(&disabled_upstream).is_err(),
            "禁用的 upstream 不得计入可用源"
        );

        // R73 Minor：download 的 fileName 必须是安全相对路径。
        let mut unsafe_file_name = ok.clone();
        unsafe_file_name
            .components
            .get_mut("cyanrip")
            .unwrap()
            .file_name = Some("../cyanrip.exe".to_string());
        assert!(
            validate_deps_lock(&unsafe_file_name).is_err(),
            "fileName 路径穿越必须拒绝"
        );

        // R75：links 必须是 HTTPS + 域名白名单；vendorLinks 必须有官方页面。
        let mut http_link = ok.clone();
        http_link
            .components
            .get_mut("mpv")
            .unwrap()
            .links
            .as_mut()
            .unwrap()
            .vendor_page = Some("http://mpv.io/".to_string());
        assert!(
            validate_deps_lock(&http_link).is_err(),
            "links 非 HTTPS 必须拒绝"
        );

        let mut unknown_host_link = ok.clone();
        unknown_host_link
            .components
            .get_mut("keydb")
            .unwrap()
            .links
            .as_mut()
            .unwrap()
            .download_page = Some("https://evil.example/keydb.zip".to_string());
        assert!(
            validate_deps_lock(&unknown_host_link).is_err(),
            "links 域名不在白名单必须拒绝"
        );

        let mut vendor_http = ok.clone();
        vendor_http
            .vendor_links
            .get_mut("makemkv")
            .unwrap()
            .download_url = Some("http://www.makemkv.com/download/x.exe".to_string());
        assert!(
            validate_deps_lock(&vendor_http).is_err(),
            "vendorLinks 非 HTTPS 必须拒绝"
        );

        let mut vendor_no_page = ok.clone();
        vendor_no_page
            .vendor_links
            .get_mut("webview2")
            .unwrap()
            .vendor_page = None;
        assert!(
            validate_deps_lock(&vendor_no_page).is_err(),
            "vendorLinks 缺 vendorPage 必须拒绝"
        );

        let mut vendor_bad_id = ok.clone();
        let makemkv_links = vendor_bad_id.vendor_links.remove("makemkv").unwrap();
        vendor_bad_id
            .vendor_links
            .insert("../makemkv".to_string(), makemkv_links);
        assert!(
            validate_deps_lock(&vendor_bad_id).is_err(),
            "vendorLinks key 必须是稳定 id"
        );

        // 合法副本原样通过。
        assert!(validate_deps_lock(&ok).is_ok());
    }

    #[test]
    fn cd_components_are_installable_with_checksums_and_sources() {
        let extras = cd_components();
        let ids: Vec<&str> = extras.iter().map(|spec| spec.id.as_str()).collect();
        assert_eq!(ids, vec![FLAC_ID]);

        // 全部固定组件（含 CD 补充）都能解析到来源文件标签；CD 工具必须有校验信息与源码地址。
        let all = all_components();
        let all_ids: Vec<&str> = all.iter().map(|spec| spec.id.as_str()).collect();
        assert_eq!(
            &all_ids[..7],
            vec![
                "mpv",
                "jre8",
                "mpv_libbluray_j2se",
                "libmmbd",
                "keydb",
                CYANRIP_ID,
                FLAC_ID,
            ]
        );
        let mut optional = Vec::new();
        if ps_key(REDUMPER_ID).is_some() {
            optional.extend(PS_IDS);
        }
        if mkvtoolnix_key().is_some() {
            optional.push(MKVTOOLNIX_ID);
        }
        assert_eq!(&all_ids[7..], optional);
        for spec in [
            fixed_component(CYANRIP_ID).unwrap(),
            cd_component(FLAC_ID).unwrap(),
        ] {
            assert_eq!(
                spec.is_installer_supported(),
                spec.id != FLAC_ID || cfg!(all(windows, target_arch = "x86_64")),
                "{}", spec.id
            );
            assert!(spec.has_checksum(), "{}", spec.id);
            assert!(!spec.source_urls.is_empty(), "{} 缺 sourceUrls", spec.id);
            assert!(
                spec.source_urls
                    .iter()
                    .all(|url| url.starts_with("https://"))
            );
            let source =
                source_code_url(&spec.id).unwrap_or_else(|| panic!("{} 缺源码地址", spec.id));
            assert!(source.starts_with("https://"), "{source}");
            assert!(source_archive_url(&spec.id).is_some(), "{}", spec.id);
        }
        assert_eq!(
            source_code_url(CYANRIP_ID),
            Some("https://github.com/cyanreg/cyanrip/releases/tag/v0.9.3.1")
        );
        assert_eq!(
            source_archive_url(FLAC_ID),
            Some("https://downloads.xiph.org/releases/flac/flac-1.5.0.tar.xz")
        );
        // libbluray 1.5.1 的对应源码固定到官方标签所指向的提交。
        assert_eq!(
            source_code_url("mpv_libbluray_j2se"),
            Some("https://code.videolan.org/videolan/libbluray/-/tree/a24f4fad4d62893de647abc8671397747b2359dd")
        );
        assert_eq!(
            source_archive_url("libbluray-jar"),
            Some("https://code.videolan.org/videolan/libbluray/-/archive/a24f4fad4d62893de647abc8671397747b2359dd/libbluray-a24f4fad4d62893de647abc8671397747b2359dd.tar.gz")
        );
        assert_eq!(source_code_url("unknown"), None);
        assert_eq!(source_archive_url("unknown"), None);

        // mpv/JRE 也必须能从锁文件给出「对应源码」地址（离线包 GPL 义务）。
        assert!(source_code_url("mpv").unwrap().contains("mpv-player/mpv"));
        assert!(source_code_url("jre8").unwrap().contains("adoptium"));
    }

    #[test]
    fn trust_mode_serialization_is_stable() {
        for (mode, text) in [
            (TrustMode::Pinned, "pinned"),
            (TrustMode::UserOverride, "user-override"),
            (TrustMode::Bundled, "bundled"),
            (TrustMode::ExternalUnpinned, "external-unpinned"),
            (TrustMode::RemoteData, "remote-data"),
        ] {
            assert_eq!(mode.as_str(), text);
            assert_eq!(serde_json::to_string(&mode).unwrap(), format!("\"{text}\""));
            assert_eq!(
                serde_json::from_str::<TrustMode>(&format!("\"{text}\"")).unwrap(),
                mode
            );
        }

        // 旧清单（无 R67 字段）可反序列化；新字段默认 None。
        let legacy = serde_json::json!({
            "state": "installed",
            "version": "0.42.0",
            "sha256": "aa".repeat(32),
        });
        let record: InstallRecord = serde_json::from_value(legacy).unwrap();
        assert_eq!(record.verified, None);
        assert_eq!(record.trust_mode, None);
        assert_eq!(record.download_url, None);
    }

    #[test]
    fn target_path_splits_forward_slashes() {
        let root = Path::new(r"C:\Users\me\AppData\Local\Blushift\deps");
        assert_eq!(
            target_path(root, "mpv/0.42.0"),
            PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\deps\mpv\0.42.0")
        );
        // 空段/尾斜杠容错。
        assert_eq!(
            target_path(Path::new("root"), "a//b/"),
            PathBuf::from("root").join("a").join("b")
        );
    }

    #[test]
    fn data_root_distinguishes_user_and_portable_layouts() {
        // 用户态：<Blushift>\deps → <Blushift>\data。
        let user_deps = PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\deps");
        assert_eq!(
            data_root_for(&user_deps),
            PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\data")
        );
        // 便携态：<exe>\data\deps → <exe>\data（父目录名已经是 data）。
        let portable_deps = PathBuf::from(r"D:\Apps\Blushift\data\deps");
        assert_eq!(
            data_root_for(&portable_deps),
            PathBuf::from(r"D:\Apps\Blushift\data")
        );
        // 相对路径/无父目录也不能 panic。
        assert_eq!(data_root_for(Path::new("deps")), PathBuf::from("data"));
        assert_eq!(data_root_for(Path::new("")), PathBuf::from("data"));
    }

    #[test]
    fn keydb_target_dir_resolves_under_data_root_not_deps_root() {
        let user_deps = PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\deps");
        let spec = fixed_component("keydb").unwrap();
        assert_eq!(
            spec.target_dir(&user_deps),
            PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\data\keydb"),
            "KEYDB 必须落在探测层约定的 <Blushift>\\data\\keydb"
        );
        // 便携布局同理。
        let portable_deps = PathBuf::from(r"D:\Apps\Blushift\data\deps");
        assert_eq!(
            spec.target_dir(&portable_deps),
            PathBuf::from(r"D:\Apps\Blushift\data\keydb")
        );
        // 其余组件仍在 deps 根下。
        let mpv = fixed_component("mpv").unwrap();
        assert_eq!(
            mpv.target_dir(&user_deps),
            user_deps.join("mpv").join("0.42.0")
        );
        assert_eq!(mpv.target_root, TargetRoot::Deps);
        assert_eq!(TargetRoot::Deps.as_str(), "deps");
        assert_eq!(TargetRoot::Data.as_str(), "data");
    }

    #[test]
    fn timestamp_formatting_known_vectors() {
        assert_eq!(unix_seconds_to_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_seconds_to_iso8601(946_684_800), "2000-01-01T00:00:00Z");
        assert_eq!(
            unix_seconds_to_iso8601(1_700_000_000),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(
            unix_seconds_to_iso8601(1_735_689_600),
            "2025-01-01T00:00:00Z"
        );
        assert_eq!(
            unix_seconds_to_iso8601(1_764_259_200),
            "2025-11-27T16:00:00Z"
        );
        // 闰日：2024-02-29 = 1709164800。
        assert_eq!(
            unix_seconds_to_iso8601(1_709_164_800),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(
            system_time_to_iso8601(fixed("1735689600")),
            "2025-01-01T00:00:00Z"
        );
        // 早于 epoch：钳到 epoch，不产生负年份/panic。
        assert_eq!(
            system_time_to_iso8601(UNIX_EPOCH - std::time::Duration::from_secs(5)),
            "1970-01-01T00:00:00Z"
        );
    }

    #[test]
    fn manifest_missing_file_returns_fresh_manifest() {
        let root = TempDir::new("manifest-missing");
        let path = manifest_path(root.path());
        let manifest = Manifest::load(&path).unwrap();
        assert_eq!(manifest.schema, SCHEMA_VERSION);
        assert!(manifest.components.is_empty());
        assert!(manifest.generated_at.is_some());
    }

    #[test]
    fn manifest_roundtrip_preserves_records_and_camel_case_keys() {
        let root = TempDir::new("manifest-roundtrip");
        let path = manifest_path(root.path());
        let now = fixed("1764259200");

        let mut manifest = Manifest::new(now);
        manifest
            .transition("mpv", ComponentState::Downloading, now)
            .unwrap();
        manifest
            .transition("mpv", ComponentState::Verifying, now)
            .unwrap();
        manifest
            .record_installed(
                "mpv",
                InstalledInfo {
                    version: Some("0.42.0".to_string()),
                    size: Some(123),
                    sha256: Some("ab".repeat(32)),
                    source: InstallSource::Online,
                    target: Some("mpv/0.42.0".to_string()),
                    verified: Some(true),
                    trust_mode: Some(TrustMode::Pinned),
                    expected_sha256: None,
                    download_url: Some(lock_download_urls("mpv")[0].to_string()),
                },
                now,
            )
            .unwrap();
        manifest.record_failed("jre8", "网络超时", now).unwrap();
        manifest.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"schema\": 1"), "{text}");
        assert!(text.contains("\"generatedAt\""), "{text}");
        assert!(text.contains("\"installedAt\""), "{text}");
        assert!(text.contains("\"sha256\""), "{text}");
        assert!(text.contains("\"state\": \"installed\""), "{text}");
        assert!(text.contains("\"state\": \"failed\""), "{text}");
        assert!(
            !text.contains("generated_at"),
            "不得泄漏 snake_case: {text}"
        );
        assert!(!text.contains("\"size\": null"), "None 字段应省略: {text}");

        let loaded = Manifest::load(&path).unwrap();
        assert_eq!(loaded, manifest);
        assert!(loaded.is_installed("mpv", Some("0.42.0")));
        assert!(!loaded.is_installed("mpv", Some("0.41.0")));
        assert_eq!(loaded.installed_version("mpv"), Some("0.42.0"));
        assert_eq!(
            loaded.status("mpv").unwrap().source,
            Some(InstallSource::Online)
        );
        assert_eq!(loaded.status("jre8").unwrap().state, ComponentState::Failed);
        assert!(loaded.status("jre8").unwrap().error.is_some());
    }

    #[test]
    fn save_replaces_existing_file_without_leaving_tmp_files() {
        let root = TempDir::new("manifest-atomic-save");
        let path = manifest_path(root.path());
        let now = fixed("1764259200");

        let mut manifest = Manifest::new(now);
        manifest.save(&path).unwrap();
        let first = fs::read_to_string(&path).unwrap();

        manifest
            .record_installed(
                "mpv",
                InstalledInfo {
                    version: Some("0.42.0".to_string()),
                    size: None,
                    sha256: None,
                    source: InstallSource::Offline,
                    target: None,
                    verified: Some(true),
                    trust_mode: Some(TrustMode::Pinned),
                    expected_sha256: None,
                    download_url: None,
                },
                now,
            )
            .unwrap();
        manifest.save(&path).unwrap();
        let second = fs::read_to_string(&path).unwrap();
        assert_ne!(first, second);
        assert!(second.contains("\"mpv\""));

        let leftovers: Vec<String> = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    }

    #[test]
    fn load_rejects_unsupported_schema_and_corrupt_json() {
        let root = TempDir::new("manifest-bad");
        let path = manifest_path(root.path());

        fs::create_dir_all(root.path()).unwrap();
        fs::write(&path, br#"{"schema": 99, "components": {}}"#).unwrap();
        assert_eq!(
            Manifest::load(&path).unwrap_err(),
            ManifestError::UnsupportedSchema {
                found: 99,
                expected: SCHEMA_VERSION
            }
        );

        fs::write(&path, b"{ not json").unwrap();
        assert!(matches!(
            Manifest::load(&path).unwrap_err(),
            ManifestError::Json { .. }
        ));

        // 坏文件不会被静默覆盖：load_or_recover 备份后返回空白清单。
        let recovered = Manifest::load_or_recover(&path, fixed("1764259200"));
        assert_eq!(recovered.schema, SCHEMA_VERSION);
        assert!(!path.exists());
        let backups: Vec<String> = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
    }

    #[test]
    fn load_or_recover_checked_only_recovers_json_and_keeps_other_errors() {
        let root = TempDir::new("manifest-strict-recover");
        let path = manifest_path(root.path());
        let now = fixed("1764259200");
        fs::create_dir_all(root.path()).unwrap();

        // JSON 损坏：备份 + 空白清单（唯一允许的自愈）。
        fs::write(&path, b"{ not json").unwrap();
        let recovered = Manifest::load_or_recover_checked(&path, now).unwrap();
        assert!(recovered.components.is_empty());
        assert!(!path.exists());
        let backups = |root: &TempDir| -> Vec<String> {
            fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".corrupt-"))
                .collect()
        };
        assert_eq!(backups(&root).len(), 1);

        // UnsupportedSchema：必须返回 Err，且**不得**改名/清空文件（降级版本自愈会抹掉新数据）。
        let schema_99 = br#"{"schema": 99, "components": {}}"#;
        fs::write(&path, schema_99).unwrap();
        assert_eq!(
            Manifest::load_or_recover_checked(&path, now).unwrap_err(),
            ManifestError::UnsupportedSchema {
                found: 99,
                expected: SCHEMA_VERSION
            }
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            schema_99,
            "未知 schema 文件不得被改名/覆盖"
        );
        assert_eq!(backups(&root).len(), 1, "不得新增 .corrupt 备份");

        // Io（例如路径是目录）：必须返回 Err，而不是当成损坏清单。
        let directory_path = root.path().join("manifest-as-dir.json");
        fs::create_dir_all(&directory_path).unwrap();
        assert!(matches!(
            Manifest::load_or_recover_checked(&directory_path, now).unwrap_err(),
            ManifestError::Io { .. }
        ));
        assert!(directory_path.is_dir(), "IO 错误不得删除原路径");
        // 兼容入口不删除原文件（调用方只能用于 best effort，不得直接 save 回去）。
        let compat = Manifest::load_or_recover(&directory_path, now);
        assert!(compat.components.is_empty());
        assert!(directory_path.is_dir(), "兼容入口同样不得删除 IO 错误路径");
    }

    #[test]
    fn corrupt_backups_are_unique_within_same_second() {
        let root = TempDir::new("manifest-corrupt-unique");
        let path = manifest_path(root.path());
        // 同一秒内连续两次损坏：两次备份必须同时存在（不能互相覆盖）。
        for _ in 0..2 {
            fs::write(&path, b"broken").unwrap();
            let _ = Manifest::load_or_recover_checked(&path, fixed("1764259200")).unwrap();
        }
        let backups: Vec<String> = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 2, "同秒备份必须唯一: {backups:?}");
    }

    #[test]
    fn with_manifest_lock_serializes_concurrent_read_modify_write() {
        let root = TempDir::new("manifest-lock");
        let path = manifest_path(root.path());
        let now = fixed("1764259200");
        Manifest::new(now).save(&path).unwrap();

        // 8 个线程并发「读-改-写」：每线程跑 20 次，任何丢失更新都会让计数对不上。
        std::thread::scope(|scope| {
            for index in 0..8 {
                let path = path.clone();
                scope.spawn(move || {
                    for round in 0..20 {
                        with_manifest_lock(&path, || {
                            let mut manifest =
                                Manifest::load_or_recover_checked(&path, now).unwrap();
                            manifest
                                .transition(&format!("t{index}"), ComponentState::Downloading, now)
                                .unwrap();
                            manifest
                                .record_failed(&format!("t{index}"), format!("round {round}"), now)
                                .unwrap();
                            manifest.save(&path).unwrap();
                        });
                    }
                });
            }
        });

        let loaded = Manifest::load(&path).unwrap();
        assert_eq!(loaded.components.len(), 8, "并发读改写不得丢失记录");
        for index in 0..8 {
            assert_eq!(
                loaded.status(&format!("t{index}")).unwrap().state,
                ComponentState::Failed
            );
        }
    }

    #[test]
    fn restore_installed_keeps_prior_installation_and_error_note() {
        let now = fixed("1764259200");
        let info = InstalledInfo {
            version: Some("0.42.0".to_string()),
            size: Some(123),
            sha256: Some("ab".repeat(32)),
            source: InstallSource::Online,
            target: Some("mpv/0.42.0".to_string()),
            verified: Some(true),
            trust_mode: Some(TrustMode::Pinned),
            expected_sha256: None,
            download_url: Some(lock_download_urls("mpv")[0].to_string()),
        };
        let mut manifest = Manifest::new(now);
        manifest.record_installed("mpv", info.clone(), now).unwrap();
        let first_installed_at = manifest.status("mpv").unwrap().installed_at.clone();

        // 模拟一次失败的重装（先落 Downloading 中间态）。
        manifest
            .transition("mpv", ComponentState::Downloading, now)
            .unwrap();
        manifest
            .restore_installed("mpv", info, "网络中断，已保留原有安装", now)
            .unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.state, ComponentState::Installed);
        assert_eq!(record.version.as_deref(), Some("0.42.0"));
        assert!(record.error.as_deref().unwrap_or("").contains("保留"));
        assert_eq!(
            record.installed_at, first_installed_at,
            "恢复已安装不能把 installed_at 改成现在"
        );
        assert!(manifest.is_installed("mpv", Some("0.42.0")));
    }

    /// R73 Major：`previous` 快照必须携带 source/licenseFiles/expectedSha256，
    /// 回滚后不能残留 `upstream-latest`/丢审计字段。
    #[test]
    fn previous_install_snapshot_restores_source_license_files_and_expected_sha256() {
        let now = fixed("1764259200");
        let mut manifest = Manifest::new(now);
        let stable_info = InstalledInfo {
            version: Some("0.42.0".to_string()),
            size: Some(1024),
            sha256: Some("ab".repeat(32)),
            source: InstallSource::Online,
            target: Some("mpv/0.42.0".to_string()),
            verified: Some(true),
            trust_mode: Some(TrustMode::Pinned),
            expected_sha256: Some("cd".repeat(32)),
            download_url: Some(lock_download_urls("mpv")[0].to_string()),
        };
        manifest.record_installed("mpv", stable_info, now).unwrap();
        manifest.record_license(
            "mpv",
            Some("GPL-2.0-or-later"),
            vec![
                "LICENSE.GPL".to_string(),
                "THIRD-PARTY-NOTICE.txt".to_string(),
            ],
        );
        let stable_record = manifest.status("mpv").unwrap().clone();
        let previous = PreviousInstall::from_record(&stable_record, "mpv/0.42.0").unwrap();
        assert_eq!(previous.source, Some(InstallSource::Online));
        assert_eq!(
            previous.license_files,
            vec![
                "LICENSE.GPL".to_string(),
                "THIRD-PARTY-NOTICE.txt".to_string()
            ]
        );
        assert_eq!(
            previous.expected_sha256.as_deref(),
            Some("cd".repeat(32).as_str())
        );

        // latest 安装：source=upstream-latest；回滚必须恢复 stable 来源与审计字段。
        let latest_info = InstalledInfo {
            version: Some("0.43.0".to_string()),
            size: Some(2048),
            sha256: Some("ef".repeat(32)),
            source: InstallSource::UpstreamLatest,
            target: Some("mpv/0.43.0".to_string()),
            verified: Some(false),
            trust_mode: Some(TrustMode::Experimental),
            expected_sha256: None,
            download_url: Some("https://example.test/mpv-v0.43.0.zip".to_string()),
        };
        manifest
            .record_latest_installed("mpv", latest_info, Some(previous), now)
            .unwrap();
        assert_eq!(
            manifest.status("mpv").unwrap().source,
            Some(InstallSource::UpstreamLatest)
        );

        let restored = manifest
            .restore_previous("mpv", now + std::time::Duration::from_secs(60))
            .unwrap()
            .expect("previous 快照");
        assert_eq!(restored.version.as_deref(), Some("0.42.0"));
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.channel(), InstallChannel::Stable);
        assert_eq!(
            record.source,
            Some(InstallSource::Online),
            "回滚后来源必须是 stable 来源，不能残留 upstream-latest"
        );
        assert_eq!(
            record.license_files,
            vec![
                "LICENSE.GPL".to_string(),
                "THIRD-PARTY-NOTICE.txt".to_string()
            ],
            "回滚不得丢失许可证审计字段"
        );
        assert_eq!(
            record.expected_sha256.as_deref(),
            Some("cd".repeat(32).as_str()),
            "回滚不得丢失受控覆盖审计字段"
        );
        assert_eq!(record.trust_mode, Some(TrustMode::Pinned));
        assert!(record.previous.is_none());
    }

    /// 旧清单的 `previous` 快照没有 R73 新字段：必须可按 `serde(default)` 读取。
    #[test]
    fn previous_install_legacy_json_defaults_new_fields() {
        let json = r#"{"version":"0.42.0","target":"mpv/0.42.0","verified":true}"#;
        let previous: PreviousInstall = serde_json::from_str(json).unwrap();
        assert_eq!(previous.version.as_deref(), Some("0.42.0"));
        assert!(previous.source.is_none());
        assert!(previous.license_files.is_empty());
        assert!(previous.expected_sha256.is_none());

        // 新字段序列化往返保持。
        let roundtrip: PreviousInstall = serde_json::from_str(
            &serde_json::to_string(&PreviousInstall {
                source: Some(InstallSource::Offline),
                license_files: vec!["COPYING".to_string()],
                expected_sha256: Some("ee".repeat(32)),
                ..previous
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(roundtrip.source, Some(InstallSource::Offline));
        assert_eq!(roundtrip.license_files, vec!["COPYING".to_string()]);
        assert_eq!(
            roundtrip.expected_sha256.as_deref(),
            Some("ee".repeat(32).as_str())
        );
    }

    /// R73 Minor：锁分桶 key 必须按 Windows 路径语义归一化（同一文件不得拿到两把锁）。
    #[test]
    fn manifest_lock_key_normalizes_windows_path_spellings() {
        let base =
            normalize_manifest_lock_key(Path::new(r"C:\Users\A\Blushift\deps\manifest.json"));
        for variant in [
            r"c:\users\a\blushift\deps\manifest.json",
            r"C:/Users/A/Blushift/deps/manifest.json",
            r"\\?\C:\Users\A\Blushift\deps\manifest.json",
            r"C:\Users\A\Blushift\deps\\manifest.json",
        ] {
            assert_eq!(
                normalize_manifest_lock_key(Path::new(variant)),
                base,
                "同一清单路径的不同写法必须共享同一把锁：{variant}"
            );
        }
        assert_ne!(
            normalize_manifest_lock_key(Path::new(r"C:\Users\A\other\manifest.json")),
            base
        );
    }

    #[test]
    fn record_installed_preserves_first_installed_at_on_reinstall() {
        let now = fixed("1764259200");
        let mut manifest = Manifest::new(now);
        let info = InstalledInfo {
            version: Some("0.42.0".to_string()),
            size: Some(1),
            sha256: Some("ef".repeat(32)),
            source: InstallSource::Online,
            target: Some("mpv/0.42.0".to_string()),
            verified: Some(true),
            trust_mode: Some(TrustMode::Pinned),
            expected_sha256: None,
            download_url: Some(lock_download_urls("mpv")[0].to_string()),
        };
        manifest.record_installed("mpv", info.clone(), now).unwrap();
        let first = manifest.status("mpv").unwrap().installed_at.clone();
        let later = now + std::time::Duration::from_secs(3600);
        manifest.record_installed("mpv", info, later).unwrap();
        assert_eq!(
            manifest.status("mpv").unwrap().installed_at,
            first,
            "重装只更新 updatedAt，不覆写首次安装时间"
        );
        assert_ne!(
            manifest.status("mpv").unwrap().updated_at,
            first,
            "updatedAt 应刷新"
        );
    }

    #[test]
    fn record_unavailable_marks_missing_with_reason() {
        let now = fixed("1764259200");
        let mut manifest = Manifest::new(now);
        manifest
            .record_deployed(
                "libmmbd",
                Some("2.0.0"),
                Some(&"cd".repeat(32)),
                Some(9),
                now,
            )
            .unwrap();
        manifest
            .record_unavailable("libmmbd", "mpv 重装替换了共享目录，需重新部署", now)
            .unwrap();
        let record = manifest.status("libmmbd").unwrap();
        assert_eq!(record.state, ComponentState::Missing);
        assert!(record.version.is_none() && record.sha256.is_none());
        assert!(record.error.as_deref().unwrap().contains("重新部署"));
        assert!(!manifest.is_installed("libmmbd", None));
    }

    #[test]
    fn state_machine_allows_pipeline_and_rejects_shortcuts() {
        use ComponentState::*;
        // 正常流水线。
        assert!(Missing.can_transition_to(Downloading));
        assert!(Downloading.can_transition_to(Verifying));
        assert!(Verifying.can_transition_to(Installed));
        assert!(Installed.can_transition_to(Downloading));
        assert!(Downloading.can_transition_to(Failed));
        assert!(Verifying.can_transition_to(Failed));
        assert!(Failed.can_transition_to(Downloading));
        assert!(Failed.can_transition_to(Missing));
        // 外部拷贝部署（LibMMBD）可以直接 Missing → Installed。
        assert!(Missing.can_transition_to(Installed));
        // 首次尝试即失败也要能记录（否则清单里会留不下失败原因）。
        assert!(Missing.can_transition_to(Failed));
        // 同态幂等。
        for state in [Missing, Downloading, Verifying, Installed, Failed] {
            assert!(state.can_transition_to(state));
        }
        // 不允许的捷径：没下载/没校验就「已安装」；已安装直接回校验；缺失直接进校验。
        assert!(!Downloading.can_transition_to(Installed));
        assert!(!Missing.can_transition_to(Verifying));
        assert!(!Installed.can_transition_to(Verifying));
        assert!(!Verifying.can_transition_to(Missing));

        assert_eq!(
            Downloading.transition_to(Installed).unwrap_err(),
            ManifestError::InvalidTransition {
                id: String::new(),
                from: Downloading,
                to: Installed,
            }
        );
        assert_eq!(Missing.transition_to(Downloading).unwrap(), Downloading);
    }

    #[test]
    fn manifest_transition_rejects_invalid_and_keeps_manifest_unchanged() {
        let now = fixed("1764259200");
        let mut manifest = Manifest::new(now);
        manifest.record_failed("jre8", "校验失败", now).unwrap();
        let before = manifest.clone();

        let error = manifest
            .transition("jre8", ComponentState::Verifying, now)
            .unwrap_err();
        assert!(matches!(error, ManifestError::InvalidTransition { .. }));
        assert_eq!(manifest, before, "非法迁移不得改动清单");

        // 合法重试路径：Failed → Downloading → Verifying。
        manifest
            .transition("jre8", ComponentState::Downloading, now)
            .unwrap();
        manifest
            .transition("jre8", ComponentState::Verifying, now)
            .unwrap();
        assert_eq!(
            manifest.status("jre8").unwrap().state,
            ComponentState::Verifying
        );
    }

    #[test]
    fn recover_transient_marks_interrupted_installs_failed() {
        let now = fixed("1764259200");
        let mut manifest = Manifest::new(now);
        manifest
            .transition("mpv", ComponentState::Downloading, now)
            .unwrap();
        manifest
            .transition("jre8", ComponentState::Downloading, now)
            .unwrap();
        manifest
            .transition("jre8", ComponentState::Verifying, now)
            .unwrap();
        manifest
            .record_installed(
                "keydb",
                InstalledInfo {
                    version: None,
                    size: None,
                    sha256: None,
                    source: InstallSource::Online,
                    target: None,
                    verified: None,
                    trust_mode: Some(TrustMode::RemoteData),
                    expected_sha256: None,
                    download_url: None,
                },
                now,
            )
            .unwrap();

        let recovered = manifest.recover_transient(now);
        assert_eq!(recovered, vec!["jre8".to_string(), "mpv".to_string()]);
        assert_eq!(
            manifest.status("mpv").unwrap().state,
            ComponentState::Failed
        );
        assert!(manifest.status("mpv").unwrap().error.is_some());
        assert_eq!(
            manifest.status("keydb").unwrap().state,
            ComponentState::Installed
        );
    }

    #[test]
    fn record_deployed_marks_makemkv_source_and_version() {
        let now = fixed("1764259200");
        let digest = "cd".repeat(32);
        let mut manifest = Manifest::new(now);
        manifest
            .record_deployed("libmmbd", Some("2.0.0"), Some(&digest), Some(45_056), now)
            .unwrap();
        let record = manifest.status("libmmbd").unwrap();
        assert_eq!(record.state, ComponentState::Installed);
        assert_eq!(record.version.as_deref(), Some("2.0.0"));
        assert_eq!(record.source, Some(InstallSource::Makemkv));
        assert_eq!(record.size, Some(45_056));
        assert_eq!(record.target.as_deref(), Some("mpv/0.42.0"));
        assert_eq!(record.sha256.as_deref(), Some(digest.as_str()));
    }

    #[test]
    fn remove_component_resets_to_missing_but_keeps_timestamp() {
        let now = fixed("1764259200");
        let mut manifest = Manifest::new(now);
        manifest
            .record_installed(
                "mpv",
                InstalledInfo {
                    version: Some("0.42.0".to_string()),
                    size: Some(1),
                    sha256: Some("ef".repeat(32)),
                    source: InstallSource::Online,
                    target: Some("mpv/0.42.0".to_string()),
                    verified: Some(true),
                    trust_mode: Some(TrustMode::Pinned),
                    expected_sha256: None,
                    download_url: Some(lock_download_urls("mpv")[0].to_string()),
                },
                now,
            )
            .unwrap();
        manifest.remove_component("mpv", now).unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.state, ComponentState::Missing);
        assert!(record.version.is_none() && record.sha256.is_none());
        assert!(record.updated_at.is_some());
        assert!(manifest.installed_version("mpv").is_none());
    }

    #[test]
    fn state_labels_and_serde_are_stable() {
        let expected = [
            (ComponentState::Missing, "missing", "未安装"),
            (ComponentState::Downloading, "downloading", "下载中"),
            (ComponentState::Verifying, "verifying", "校验中"),
            (ComponentState::Installed, "installed", "已安装"),
            (ComponentState::Failed, "failed", "安装失败"),
        ];
        for (state, serialized, label) in expected {
            assert_eq!(state.as_str(), serialized);
            assert_eq!(state.label(), label);
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::Value::String(serialized.to_string())
            );
            assert_eq!(
                serde_json::from_value::<ComponentState>(serde_json::json!(serialized)).unwrap(),
                state
            );
        }
        assert!(!ComponentState::Downloading.is_terminal());
        assert!(!ComponentState::Verifying.is_terminal());
        assert!(ComponentState::Installed.is_terminal());
        assert!(ComponentState::Missing.is_terminal());
        assert!(ComponentState::Failed.is_terminal());
    }
}
