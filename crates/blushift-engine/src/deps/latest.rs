//! 实验频道（latest）安装 + 回滚（R68）。
//!
//! 与稳定频道（`deps::installer` 的固定版本 + 严格固定哈希）完全隔离的一条**可选**流水线：
//!
//! ```text
//! 检查更新（deps::updates）→ 用户显式点「安装 latest」
//!   → 下载上游最新资产（HTTPS）
//!       ├─ 有官方 digest：严格校验官方 SHA256（失败即中止）
//!       └─ 无官方 digest：下载后计算实际 SHA256 → 返回前端展示 → 用户勾选确认后再继续
//!   → 解压（沿用 archive 硬化 + 白名单策略）
//!   → 兼容性冒烟（PE x64 / --version / required_files / jar 版本 / libFLAC.dll）
//!       └─ 任一硬性失败：不安装、不碰现有 stable 目录
//!   → 原子安装到**新版本目录**（如 `mpv/0.43.0`），原 stable 目录保留
//!   → manifest：channel=latest、trustMode=experimental、verified=<官方 digest 是否存在>、
//!     previous=<stable 快照>
//! ```
//!
//! 安全底线：
//! - 只有 `channel=latest`（用户在 UI 二次确认后显式开启）才能调用；
//! - 上游 URL/版本/digest 全部由后端重新解析（`UpdateChecker::check_one`），**绝不接受前端
//!   传入任意 URL**；而且只允许 `deps-lock.json` 白名单里的 4 个组件；
//! - 有官方 digest 时永远严格校验；无 digest 时永不静默落盘——必须由用户确认实际 SHA256；
//! - 不提供任何「跳过校验」入口（官方 digest 与结构/冒烟检查不可跳过）；
//! - 安装失败/冒烟失败不会破坏现有 stable 安装（新版本先落 staging，冒烟通过后才 rename）。
//!
//! 回滚：
//! - latest 安装**从不删除**原 stable 版本目录（新版本安装到独立版本目录），所以回滚只需把
//!   实验版本目录原子移走 + 恢复 manifest 记录（`Manifest::restore_previous`）；
//! - 若实验版本目录移走失败则不改 manifest（保持现状），避免「清单与磁盘分裂」。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::deps::CancelToken;
use crate::deps::archive::{self, ArchiveError, ExtractPolicy};
use crate::deps::downloader::{self, DownloadError, DownloadOptions, HttpFetcher};
use crate::deps::manifest::{
    self, Acquisition, ComponentSpec, InstallChannel, InstallRecord, InstallSource, InstalledInfo,
    Manifest, ManifestError, PreviousInstall, TrustMode,
};
use crate::deps::smoke::{self, CommandRunner, SmokeInput, SmokeReport};
use crate::deps::updates::{DepsUpdateItem, UpdateChecker};
use crate::deps::version::{self, Version};

/// 待确认下载的 staging 目录名前缀（`<deps>/.staging/latest-<组件 id>`）。
pub const LATEST_PENDING_PREFIX: &str = "latest-";
/// 待确认下载的元数据文件名。
pub const PENDING_FILE_NAME: &str = "pending.json";
/// 待确认元数据 schema。
pub const PENDING_SCHEMA: u32 = 1;
/// 实验频道单资产大小上限（mpv 66 MB / JRE 40 MB；留足增长余量）。
pub const LATEST_MAX_ASSET_BYTES: u64 = 1024 * 1024 * 1024;

// ─── 进度事件 ─────────────────────────────────────────────────────────────

/// 实验频道安装进度事件（命令层映射为 `deps://progress`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestInstallEvent {
    /// 开始处理。
    Started {
        /// 组件 id。
        component_id: String,
        /// 上游最新版本。
        version: String,
    },
    /// 下载进度。
    Downloading {
        /// 组件 id。
        component_id: String,
        /// 已下载字节。
        downloaded: u64,
        /// 总字节（未知为 `None`）。
        total: Option<u64>,
    },
    /// 校验/计算哈希。
    Verifying {
        /// 组件 id。
        component_id: String,
        /// 中文说明。
        message: String,
    },
    /// 解压到 staging。
    Extracting {
        /// 组件 id。
        component_id: String,
    },
    /// 兼容性冒烟的一项结果。
    Smoke {
        /// 组件 id。
        component_id: String,
        /// 第几项（1 基）。
        index: usize,
        /// 预计总项数（用于进度文案）。
        total: usize,
        /// 检查标题。
        title: String,
        /// 是否通过。
        ok: bool,
        /// 严重级别（`hard` / `warn`）。
        severity: &'static str,
        /// 中文详情。
        detail: String,
    },
    /// staging → 新版本目录的原子安装。
    Installing {
        /// 组件 id。
        component_id: String,
        /// 目标目录（绝对路径）。
        target: PathBuf,
    },
    /// 安装完成。
    Installed {
        /// 组件 id。
        component_id: String,
        /// 已安装版本。
        version: String,
        /// 目录占用字节。
        bytes: u64,
        /// 是否通过官方 digest 校验。
        verified: bool,
    },
}

// ─── 待确认下载元数据 ─────────────────────────────────────────────────────

/// 无官方 digest 时的「待用户确认」下载元数据（落盘在 staging，跨两次 IPC 调用复用同一份
/// 字节，避免确认时重新下载）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingLatestAsset {
    /// schema 版本。
    pub schema: u32,
    /// 组件 id。
    pub component_id: String,
    /// 上游最新版本。
    pub version: String,
    /// 资产 URL。
    pub asset_url: String,
    /// 资产文件名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_name: Option<String>,
    /// 上游声明的资产大小（未知为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_size: Option<u64>,
    /// 实际下载文件的 SHA256（用户确认的值必须与它一致）。
    pub actual_sha256: String,
    /// 官方 digest（无 digest 路径恒为 `None`；保留字段便于未来审计）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_digest: Option<String>,
    /// 下载时间（Unix 秒）。
    pub created_at_unix: u64,
}

// ─── 结果 / 错误 ─────────────────────────────────────────────────────────

/// 一次实验频道安装的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestOutcome {
    /// 上游没有官方 digest：已下载到 staging，等待用户确认实际 SHA256 后再次调用。
    NeedsConfirmation {
        /// 组件 id。
        component_id: String,
        /// 上游最新版本。
        version: String,
        /// 实际下载文件的 SHA256（前端必须完整展示给用户）。
        actual_sha256: String,
        /// 文件字节数。
        bytes: u64,
        /// 下载地址。
        used_url: String,
        /// 资产文件名。
        asset_name: Option<String>,
        /// 中文说明。
        message: String,
    },
    /// 安装成功。
    Installed(LatestInstalled),
}

/// 一次成功的实验频道安装。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestInstalled {
    /// 组件 id。
    pub component_id: String,
    /// 安装版本。
    pub version: String,
    /// 安装目录（绝对路径）。
    pub target: PathBuf,
    /// 安装目录（相对 deps 根，`/` 分隔）。
    pub target_relative: String,
    /// 目录占用字节数。
    pub bytes: u64,
    /// 资产 SHA256。
    pub sha256: String,
    /// 是否通过官方 digest 校验（`false` = 用户显式确认实际哈希的实验安装）。
    pub verified: bool,
    /// 实际命中的下载地址。
    pub used_url: String,
    /// 回滚目标版本（安装前 stable 版本；首次安装为 `None`）。
    pub previous_version: Option<String>,
    /// 兼容性冒烟报告。
    pub smoke: SmokeReport,
    /// 中文结果说明。
    pub message: String,
}

/// 实验频道安装错误（命令层映射为 `[CODE] 中文说明`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestError {
    /// 当前设置不是 latest 频道（用户未显式开启实验频道）。
    ChannelDisabled,
    /// 组件不在 latest 白名单（只允许 mpv/jre8/cyanrip/flac）。
    NotEligible {
        /// 组件 id。
        component_id: String,
        /// 原因。
        reason: String,
    },
    /// 已安装的版本就是上游最新版本。
    UpToDate {
        /// 组件 id。
        component_id: String,
        /// 当前版本。
        version: String,
    },
    /// 上游版本号无法安全用作目录名（含路径分隔符等）。
    InvalidVersion {
        /// 组件 id。
        component_id: String,
        /// 原始版本。
        version: String,
    },
    /// 更新检查结果缺少 URL/版本（检查失败/上游格式变化）。
    MissingUpdateInfo {
        /// 组件 id。
        component_id: String,
        /// 原因。
        reason: String,
    },
    /// 下载失败（含官方 digest 不符）。
    Download(DownloadError),
    /// 官方 digest 严格校验失败（防御性兜底）。
    DigestMismatch {
        /// 期望 digest。
        expected: String,
        /// 实际 digest。
        actual: String,
    },
    /// 用户确认哈希格式非法。
    ConfirmHashInvalid {
        /// 原始输入。
        raw: String,
    },
    /// 有官方 digest 时不允许使用「信任本次下载」参数（官方 digest 必须严格校验）。
    ConfirmUnexpected,
    /// 没有可用的待确认下载（staging 被清理/应用重启）。
    PendingMissing {
        /// 组件 id。
        component_id: String,
    },
    /// 待确认下载的哈希与用户确认值/当前文件实际哈希不一致。
    ConfirmMismatch {
        /// 期望值。
        expected: String,
        /// 实际值。
        actual: String,
    },
    /// 解压/落位/原子安装失败。
    Archive(ArchiveError),
    /// 兼容性冒烟硬性失败（未启用新版本，旧版本保持可用）。
    SmokeFailed {
        /// 冒烟报告。
        report: SmokeReport,
    },
    /// manifest 读写/状态机失败。
    Manifest(ManifestError),
    /// 用户请求取消（协作式取消；staging/待确认下载已清理，原有安装不受影响）。
    Cancelled,
    /// 其它本地 IO。
    Io {
        /// 路径。
        path: PathBuf,
        /// 原因。
        message: String,
    },
}

impl fmt::Display for LatestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelDisabled => write!(
                formatter,
                "当前更新频道为 stable（稳定）：latest 实验频道必须先由你显式确认开启后才能安装"
            ),
            Self::NotEligible {
                component_id,
                reason,
            } => write!(
                formatter,
                "组件 {component_id} 不支持 latest 实验频道：{reason}"
            ),
            Self::UpToDate {
                component_id,
                version,
            } => write!(
                formatter,
                "组件 {component_id} 已安装上游最新版本 v{version}，无需重复安装"
            ),
            Self::InvalidVersion {
                component_id,
                version,
            } => write!(
                formatter,
                "组件 {component_id} 的上游版本 {version:?} 含非法字符，拒绝用作安装目录"
            ),
            Self::MissingUpdateInfo {
                component_id,
                reason,
            } => write!(
                formatter,
                "组件 {component_id} 的更新信息不完整：{reason}；请重新「检查更新」后重试"
            ),
            Self::Download(error) => write!(formatter, "latest 资产下载失败：{error}"),
            Self::DigestMismatch { expected, actual } => write!(
                formatter,
                "官方 digest 严格校验失败：期望 {expected}，实际 {actual}；已拒绝安装"
            ),
            Self::ConfirmHashInvalid { raw } => write!(
                formatter,
                "确认哈希格式非法（必须是 64 位十六进制 SHA256，收到 {raw:?}）"
            ),
            Self::ConfirmUnexpected => write!(
                formatter,
                "该资产上游提供了官方 digest：必须严格校验，不允许使用「信任本次下载」确认流程"
            ),
            Self::PendingMissing { component_id } => write!(
                formatter,
                "组件 {component_id} 没有待确认的 latest 下载（staging 已被清理/应用重启）：\
                 请重新点击「安装 latest」下载后再确认"
            ),
            Self::ConfirmMismatch { expected, actual } => write!(
                formatter,
                "你确认的 SHA256 与当前文件实际哈希不一致（期望 {expected}，实际 {actual}）：\
                 文件可能已被替换，已拒绝安装；请重新下载后再确认"
            ),
            Self::Archive(error) => write!(formatter, "latest 资产解压/原子安装失败：{error}"),
            Self::SmokeFailed { report } => {
                write!(
                    formatter,
                    "兼容性冒烟未通过，已拒绝启用新版本：{}",
                    report.summary()
                )
            }
            Self::Manifest(error) => write!(formatter, "依赖清单写入失败：{error}"),
            // 与稳定安装器同一稳定错误码：命令层 reject / manifest `error` 都带 `[INSTALL_CANCELLED]`。
            Self::Cancelled => write!(
                formatter,
                "[INSTALL_CANCELLED] 安装已取消（用户请求中断；未完成的临时文件已清理，\
                 原有安装未受影响）"
            ),
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "latest 安装 IO 失败（{}）：{message}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for LatestError {}

impl LatestError {
    /// 稳定错误码（命令层 `[CODE]` 前缀；契约文档有对照表）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::ChannelDisabled => "LATEST_CHANNEL_DISABLED",
            Self::NotEligible { .. } => "LATEST_NOT_ELIGIBLE",
            Self::UpToDate { .. } => "LATEST_UP_TO_DATE",
            Self::InvalidVersion { .. } => "LATEST_INVALID_VERSION",
            Self::MissingUpdateInfo { .. } => "LATEST_UPDATE_INFO_MISSING",
            Self::Download(_) => "LATEST_DOWNLOAD_FAILED",
            Self::DigestMismatch { .. } => "LATEST_DIGEST_MISMATCH",
            Self::ConfirmHashInvalid { .. } => "LATEST_CONFIRM_HASH_INVALID",
            Self::ConfirmUnexpected => "LATEST_CONFIRM_UNEXPECTED",
            Self::PendingMissing { .. } => "LATEST_CONFIRM_REQUIRED",
            Self::ConfirmMismatch { .. } => "LATEST_CONFIRM_MISMATCH",
            Self::Archive(_) => "LATEST_EXTRACT_FAILED",
            Self::SmokeFailed { .. } => "LATEST_SMOKE_FAILED",
            Self::Manifest(_) => "LATEST_MANIFEST_FAILED",
            Self::Cancelled => "INSTALL_CANCELLED",
            Self::Io { .. } => "LATEST_IO",
        }
    }

    /// 结构化错误类型（前端诊断卡片；非下载/容器错误为 `None`）。
    pub fn error_kind(&self) -> Option<&'static str> {
        match self {
            Self::Download(error) => Some(error.error_kind()),
            Self::DigestMismatch { .. } | Self::ConfirmMismatch { .. } => Some("checksum_mismatch"),
            Self::SmokeFailed { .. } => Some("compatibility_smoke_failed"),
            Self::Archive(_) => Some("archive_unsafe"),
            Self::Cancelled => Some("cancelled"),
            _ => None,
        }
    }

    /// 是否为用户取消（命令层据此选择「已取消」而不是「失败」的日志/文案）。
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
            || matches!(self, Self::Download(DownloadError::Cancelled))
            || matches!(self, Self::Archive(ArchiveError::Cancelled))
    }
}

/// 取消检查辅助（`None` = 不可取消，恒返回 `false`）。
fn is_cancelled(cancel: Option<&CancelToken>) -> bool {
    cancel.is_some_and(CancelToken::is_cancelled)
}

/// 解压/原子安装错误 → latest 错误（把「用户取消」从普通 archive 失败里区分出来）。
fn map_archive_error(error: ArchiveError) -> LatestError {
    match error {
        ArchiveError::Cancelled => LatestError::Cancelled,
        other => LatestError::Archive(other),
    }
}

/// 下载错误 → latest 错误（取消单独分类，避免被误报成网络失败）。
fn map_download_error(error: DownloadError) -> LatestError {
    match error {
        DownloadError::Cancelled => LatestError::Cancelled,
        other => LatestError::Download(other),
    }
}

/// 回滚「latest → stable」错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackError {
    /// 组件 id 不在固定清单。
    UnknownComponent {
        /// 组件 id。
        component_id: String,
    },
    /// 当前安装不是实验频道 / 没有可回滚的上一版本。
    Unavailable {
        /// 组件 id。
        component_id: String,
        /// 原因。
        reason: String,
    },
    /// 上一版本目录不存在/不完整（被手动删除/杀软隔离）。
    TargetMissing {
        /// 组件 id。
        component_id: String,
        /// 期望目录（相对 deps 根）。
        target: String,
        /// 原因。
        reason: String,
    },
    /// 目录移动/原子交换失败。
    Io {
        /// 路径。
        path: PathBuf,
        /// 原因。
        message: String,
    },
    /// manifest 读写失败。
    Manifest(ManifestError),
}

impl fmt::Display for RollbackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownComponent { component_id } => write!(
                formatter,
                "未知依赖组件 id {component_id:?}：不在固定清单中"
            ),
            Self::Unavailable {
                component_id,
                reason,
            } => write!(formatter, "组件 {component_id} 无法回滚：{reason}"),
            Self::TargetMissing {
                component_id,
                target,
                reason,
            } => write!(
                formatter,
                "组件 {component_id} 的稳定版本目录 {target} 不可用：{reason}"
            ),
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "回滚目录操作失败（{}）：{message}",
                    path.display()
                )
            }
            Self::Manifest(error) => write!(formatter, "回滚时依赖清单写入失败：{error}"),
        }
    }
}

impl std::error::Error for RollbackError {}

impl RollbackError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownComponent { .. } => "ROLLBACK_UNKNOWN_COMPONENT",
            Self::Unavailable { .. } => "ROLLBACK_UNAVAILABLE",
            Self::TargetMissing { .. } => "ROLLBACK_TARGET_MISSING",
            Self::Io { .. } => "ROLLBACK_IO",
            Self::Manifest(_) => "ROLLBACK_MANIFEST_FAILED",
        }
    }
}

/// 回滚结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackOutcome {
    /// 组件 id。
    pub component_id: String,
    /// 恢复到的 stable 版本。
    pub version: Option<String>,
    /// 恢复后的安装目录（绝对路径）。
    pub target: PathBuf,
    /// 恢复后的安装目录（相对 deps 根）。
    pub target_relative: String,
    /// 被移走的实验版本。
    pub removed_experimental_version: Option<String>,
    /// 中文说明。
    pub message: String,
}

// ─── 安装请求 ─────────────────────────────────────────────────────────────

/// 一次实验频道安装请求（`item` 必须来自后端自己的更新检查，**不接受前端 URL**）。
pub struct LatestInstallRequest<'a> {
    /// 固定清单组件规格（决定 required_files/目标目录/解压白名单）。
    pub spec: &'a ComponentSpec,
    /// 后端重新解析出的最新版本信息。
    pub item: &'a DepsUpdateItem,
    /// 用户确认的实际 SHA256（仅「上游无官方 digest」路径使用；有 digest 时必须为 `None`）。
    pub trust_sha256: Option<&'a str>,
    /// 当前频道（必须为 `latest`）。
    pub channel: InstallChannel,
}

// ─── 路径/目录工具 ────────────────────────────────────────────────────────

/// 组件 id 安全化（只用于 staging 目录名）。
fn sanitize_component(id: &str) -> String {
    id.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// 上游版本号 → 安全目录名片段（允许 `[0-9A-Za-z._-]`；拒绝空/路径分隔符/前导点）。
pub fn sanitize_version_for_dir(version: &str) -> Option<String> {
    let trimmed = version.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') || trimmed.len() > 32 {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// 实验频道安装目录（相对 deps 根）：沿用固定清单的组件段 + 最新版本目录，
/// 例如 `mpv/0.42.0` → `mpv/0.43.0`。
pub fn latest_target_relative(
    spec: &ComponentSpec,
    latest_version: &str,
) -> Result<String, LatestError> {
    let Some(component) = spec.target.split('/').find(|part| !part.is_empty()) else {
        return Err(LatestError::MissingUpdateInfo {
            component_id: spec.id.clone(),
            reason: format!("固定清单 target {:?} 不是「组件/版本」形态", spec.target),
        });
    };
    let Some(version) = sanitize_version_for_dir(latest_version) else {
        return Err(LatestError::InvalidVersion {
            component_id: spec.id.clone(),
            version: latest_version.to_string(),
        });
    };
    Ok(format!("{component}/{version}"))
}

/// staging 根（与安装器同一目录，保证同卷 rename 原子）。
fn staging_root(deps_root: &Path) -> PathBuf {
    deps_root.join(crate::deps::installer::STAGING_DIR_NAME)
}

/// 组件待确认下载目录：`<deps>/.staging/latest-<id>`。
pub fn pending_dir(deps_root: &Path, component_id: &str) -> PathBuf {
    staging_root(deps_root).join(format!(
        "{LATEST_PENDING_PREFIX}{}",
        sanitize_component(component_id)
    ))
}

/// 待确认目录里的资产文件路径。
pub fn pending_asset_path(deps_root: &Path, component_id: &str) -> PathBuf {
    pending_dir(deps_root, component_id).join("asset.bin")
}

/// 读取待确认元数据（不存在/损坏 → `None`）。
fn load_pending(deps_root: &Path, component_id: &str) -> Option<PendingLatestAsset> {
    let path = pending_dir(deps_root, component_id).join(PENDING_FILE_NAME);
    let bytes = fs::read(path).ok()?;
    let pending: PendingLatestAsset = serde_json::from_slice(&bytes).ok()?;
    (pending.schema == PENDING_SCHEMA && pending.component_id == component_id).then_some(pending)
}

/// 原子写入待确认元数据（失败 → IO 错误）。
fn save_pending(deps_root: &Path, pending: &PendingLatestAsset) -> Result<(), LatestError> {
    let directory = pending_dir(deps_root, &pending.component_id);
    fs::create_dir_all(&directory).map_err(|error| LatestError::Io {
        path: directory.clone(),
        message: error.to_string(),
    })?;
    let mut json = serde_json::to_string_pretty(pending).map_err(|error| LatestError::Io {
        path: directory.clone(),
        message: error.to_string(),
    })?;
    json.push('\n');
    let path = directory.join(PENDING_FILE_NAME);
    let tmp = directory.join(format!(
        "{PENDING_FILE_NAME}.tmp-{}",
        manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        fs::write(&tmp, json.as_bytes())?;
        fs::rename(&tmp, &path)
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(LatestError::Io {
                path,
                message: error.to_string(),
            })
        }
    }
}

/// 清理某组件的待确认下载目录（best effort）。
fn cleanup_pending(deps_root: &Path, component_id: &str) {
    let _ = archive::remove_path_if_exists(&pending_dir(deps_root, component_id));
}

/// 清理其它组件的陈旧待确认下载（保留本次组件；避免用户切换组件后堆积大文件）。
fn cleanup_other_pending(deps_root: &Path, keep_component: &str) {
    let root = staging_root(deps_root);
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let keep = format!(
        "{LATEST_PENDING_PREFIX}{}",
        sanitize_component(keep_component)
    );
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(LATEST_PENDING_PREFIX) && name != keep {
            let _ = archive::remove_path_if_exists(&entry.path());
        }
    }
}

// ─── manifest 读写 ────────────────────────────────────────────────────────

fn load_manifest(deps_root: &Path) -> Result<Manifest, LatestError> {
    Manifest::load(&manifest::manifest_path(deps_root)).map_err(LatestError::Manifest)
}

/// 在清单锁内执行一次「读-改-写」（与安装器同一把按路径互斥锁）。
fn update_manifest<T>(
    deps_root: &Path,
    operation: impl FnOnce(&mut Manifest, SystemTime) -> Result<T, LatestError>,
) -> Result<T, LatestError> {
    let path = manifest::manifest_path(deps_root);
    manifest::with_manifest_lock(&path, || {
        let now = SystemTime::now();
        let mut loaded =
            Manifest::load_or_recover_checked(&path, now).map_err(LatestError::Manifest)?;
        let before = loaded.clone();
        let value = operation(&mut loaded, now)?;
        if loaded != before {
            loaded.save(&path).map_err(LatestError::Manifest)?;
        }
        Ok(value)
    })
}

/// 在清单锁内执行一次「读-改-写」的回滚版本（错误类型为 [`RollbackError`]）。
fn update_manifest_rollback<T>(
    deps_root: &Path,
    operation: impl FnOnce(&mut Manifest, SystemTime) -> Result<T, RollbackError>,
) -> Result<T, RollbackError> {
    let path = manifest::manifest_path(deps_root);
    manifest::with_manifest_lock(&path, || {
        let now = SystemTime::now();
        let mut loaded =
            Manifest::load_or_recover_checked(&path, now).map_err(RollbackError::Manifest)?;
        let before = loaded.clone();
        let value = operation(&mut loaded, now)?;
        if loaded != before {
            loaded.save(&path).map_err(RollbackError::Manifest)?;
        }
        Ok(value)
    })
}

/// 记录「失败但旧安装仍可用」（实验安装失败时不得把现有稳定安装降级）。
fn record_failure_keep_prior(deps_root: &Path, component_id: &str, error: &LatestError) {
    let kind = error.error_kind();
    let message = error.to_string();
    let _ = update_manifest(deps_root, |manifest, now| {
        manifest
            .record_warning_keep_state(component_id, kind, message, now)
            .map_err(LatestError::Manifest)?;
        Ok(())
    });
}

/// 目录是否是「已安装且必需文件齐全」的组件目录。
fn component_dir_intact(directory: &Path, spec: &ComponentSpec) -> bool {
    directory.is_dir()
        && archive::missing_required_files(directory, &spec.required_files).is_empty()
}

/// 目录是否包含给定的必需文件（latest 流水线专用：`required_files` 可能已被
/// [`latest_required_files`] 过滤，不能用固定清单的 required_files 判定）。
fn directory_has_required_files(directory: &Path, required_files: &[String]) -> bool {
    directory.is_dir() && archive::missing_required_files(directory, required_files).is_empty()
}

/// latest 流水线的有效必需文件清单（Blocking R73）。
///
/// `deps-lock.json` 里 mpv 的 `requiredFiles` 写死了 `libbluray-j2se-1.5.1.jar` 等固定版本
/// 文件名；上游 latest 升级 libbluray（如 1.5.2）后，解压阶段会直接判「缺必需文件」而必败。
/// 因此 mpv 的 latest 路径只强制 `mpv.exe`，BD-J jar 交给冒烟的 `jar-version-match`
/// 通配校验（缺 jar 仅警告，版本不一致硬失败）。
fn latest_required_files(spec: &ComponentSpec) -> Vec<String> {
    if spec.id != "mpv" {
        return spec.required_files.clone();
    }
    spec.required_files
        .iter()
        .filter(|relative| !is_versioned_libbluray_jar(relative))
        .cloned()
        .collect()
}

/// 是否为带版本号的 libbluray BD-J jar（`libbluray-j2se-*` / `libbluray-awt-j2se-*`）。
fn is_versioned_libbluray_jar(relative: &str) -> bool {
    let file_name = relative
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(relative)
        .to_ascii_lowercase();
    (file_name.starts_with("libbluray-j2se-") || file_name.starts_with("libbluray-awt-j2se-"))
        && file_name.ends_with(".jar")
}

/// 记录当前的已安装目录（优先用 manifest 记录 target，旧清单缺 target 时回退固定清单目录）。
fn record_target_dir(deps_root: &Path, spec: &ComponentSpec, record: &InstallRecord) -> PathBuf {
    match record.target.as_deref() {
        Some(relative) => manifest::target_path(&spec.target_root.resolve(deps_root), relative),
        None => spec.target_dir(deps_root),
    }
}

/// 是否可回滚到上一版本（`deps_status` DTO 用）。
pub fn can_rollback(spec: &ComponentSpec, record: &InstallRecord, deps_root: &Path) -> bool {
    if !record.is_installed() || record.channel() != InstallChannel::Latest {
        return false;
    }
    let Some(previous) = record.previous_install() else {
        return false;
    };
    let root = spec.target_root.resolve(deps_root);
    let previous_dir = manifest::target_path(&root, &previous.target);
    component_dir_intact(&previous_dir, spec)
}

/// 上一版本号（`deps_status` 展示用；无 previous 为 `None`）。
pub fn previous_version(record: &InstallRecord) -> Option<String> {
    record
        .previous_install()
        .and_then(|previous| previous.version.clone())
}

// ─── 主流程 ───────────────────────────────────────────────────────────────

/// 安装上游 latest 版本（默认无副作用地下载到 staging；无官方 digest 时先返回
/// [`LatestOutcome::NeedsConfirmation`]）。
///
/// `runner` 只在**兼容性冒烟**阶段使用（生产 [`smoke::SystemCommandRunner`]，单测 Mock）。
pub fn install_latest(
    fetcher: &dyn HttpFetcher,
    deps_root: &Path,
    request: &LatestInstallRequest<'_>,
    runner: &dyn CommandRunner,
    progress: &mut dyn FnMut(LatestInstallEvent),
) -> Result<LatestOutcome, LatestError> {
    install_latest_with_cancel(fetcher, deps_root, request, None, runner, progress)
}

/// [`install_latest`] 的可取消版本（生产命令层使用）。
///
/// 取消检查点：下载分块/切源、解压逐条目、冒烟前、`staging → 新版本目录` 原子 rename 前；
/// 取消后清理 staging/待确认下载，**不碰**现有 stable 安装，返回 [`LatestError::Cancelled`]。
pub fn install_latest_with_cancel(
    fetcher: &dyn HttpFetcher,
    deps_root: &Path,
    request: &LatestInstallRequest<'_>,
    cancel: Option<&CancelToken>,
    runner: &dyn CommandRunner,
    progress: &mut dyn FnMut(LatestInstallEvent),
) -> Result<LatestOutcome, LatestError> {
    let spec = request.spec;
    let component_id = spec.id.clone();
    if is_cancelled(cancel) {
        // 还没开始任何写入：直接返回取消（命令层会按「任务已结束/已取消」收尾）。
        return Err(LatestError::Cancelled);
    }
    if !request.channel.is_latest() {
        return Err(LatestError::ChannelDisabled);
    }
    if !crate::deps::updates::is_latest_eligible(&component_id) || !request.item.channel_eligible {
        return Err(LatestError::NotEligible {
            component_id,
            reason: "只允许 mpv / jre8 / cyanrip / flac 走 latest 实验频道".to_string(),
        });
    }
    let Some(latest_version) = request.item.latest_version.clone() else {
        return Err(LatestError::MissingUpdateInfo {
            component_id,
            reason: "更新检查结果没有最新版本号（上游接口变更/限流）".to_string(),
        });
    };
    let Some(latest_version) = sanitize_version_for_dir(&latest_version) else {
        return Err(LatestError::InvalidVersion {
            component_id,
            version: latest_version,
        });
    };
    let Some(latest_url) = request.item.latest_url.clone() else {
        return Err(LatestError::MissingUpdateInfo {
            component_id,
            reason: "更新检查结果没有下载地址".to_string(),
        });
    };
    if !latest_url.starts_with("https://") {
        return Err(LatestError::MissingUpdateInfo {
            component_id,
            reason: format!("非 HTTPS 下载地址已拒绝：{latest_url}"),
        });
    }
    let official_digest = match request.item.latest_digest.as_deref() {
        Some(raw) => {
            let normalized =
                updates_normalize_digest(raw).ok_or_else(|| LatestError::MissingUpdateInfo {
                    component_id: component_id.clone(),
                    reason: format!("上游 digest 格式非法：{raw:?}"),
                })?;
            Some(normalized)
        }
        None => None,
    };
    let trust_sha256 = match request.trust_sha256.map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            let normalized = raw.to_ascii_lowercase();
            if !manifest::is_sha256_hex(&normalized) {
                return Err(LatestError::ConfirmHashInvalid {
                    raw: raw.to_string(),
                });
            }
            if official_digest.is_some() {
                return Err(LatestError::ConfirmUnexpected);
            }
            Some(normalized)
        }
        _ => None,
    };

    // 已有安装：若版本已是最新且目录完好 → 幂等跳过。
    // Blocking R73：latest 安装的目录完好判定必须用「过滤掉固定版本 jar 名字」的有效必需文件，
    // 否则新版 mpv（libbluray 1.5.2 jar）会被误判目录不完整 → 同一版本反复重下。
    let effective_required_files = latest_required_files(spec);
    let prior_manifest = load_manifest(deps_root)?;
    let prior_record = prior_manifest.status(&component_id).cloned();
    let prior_installed = prior_record
        .as_ref()
        .filter(|record| record.is_installed())
        .filter(|record| {
            directory_has_required_files(
                &record_target_dir(deps_root, spec, record),
                &effective_required_files,
            )
        });
    if let Some(record) = prior_installed
        && let Some(current) = record.version.as_deref()
        && versions_equal(current, &latest_version)
    {
        return Err(LatestError::UpToDate {
            component_id,
            version: latest_version,
        });
    }

    cleanup_other_pending(deps_root, &component_id);
    progress(LatestInstallEvent::Started {
        component_id: component_id.clone(),
        version: latest_version.clone(),
    });

    let result = install_latest_inner(
        fetcher,
        deps_root,
        request,
        spec,
        &component_id,
        &latest_version,
        &latest_url,
        official_digest.as_deref(),
        trust_sha256.as_deref(),
        prior_record.as_ref(),
        cancel,
        runner,
        progress,
    );
    if let Err(error) = &result {
        // 失败/取消：清理 staging（「待确认哈希不一致」保留已下载字节，便于用户重新核对/确认）。
        // 旧 stable 安装保持原样（清单不降级）。
        if !matches!(
            error,
            LatestError::ConfirmMismatch { .. } | LatestError::PendingMissing { .. }
        ) {
            cleanup_pending(deps_root, &component_id);
        }
        if prior_installed.is_some() {
            record_failure_keep_prior(deps_root, &component_id, error);
        } else if !matches!(
            error,
            LatestError::ConfirmMismatch { .. } | LatestError::PendingMissing { .. }
        ) {
            let cancelled = error.is_cancelled();
            let _ = update_manifest(deps_root, |manifest, now| {
                if cancelled {
                    // 取消不是失败：状态回到「未安装」并保留 `[INSTALL_CANCELLED]` 说明。
                    if manifest.status(&component_id).is_some() {
                        manifest
                            .record_cancelled(&component_id, error.to_string(), now)
                            .map_err(LatestError::Manifest)?;
                    }
                } else {
                    manifest
                        .record_failed_with_kind(
                            &component_id,
                            error.error_kind(),
                            error.to_string(),
                            now,
                        )
                        .map_err(LatestError::Manifest)?;
                }
                Ok(())
            });
        }
    }
    result
}

/// `install_latest` 的内层实现（便于失败路径统一清理/记录）。
#[allow(clippy::too_many_arguments)]
fn install_latest_inner(
    fetcher: &dyn HttpFetcher,
    deps_root: &Path,
    request: &LatestInstallRequest<'_>,
    spec: &ComponentSpec,
    component_id: &str,
    latest_version: &str,
    latest_url: &str,
    official_digest: Option<&str>,
    trust_sha256: Option<&str>,
    prior_record: Option<&InstallRecord>,
    cancel: Option<&CancelToken>,
    runner: &dyn CommandRunner,
    progress: &mut dyn FnMut(LatestInstallEvent),
) -> Result<LatestOutcome, LatestError> {
    if is_cancelled(cancel) {
        return Err(LatestError::Cancelled);
    }
    let pending_directory = pending_dir(deps_root, component_id);
    let asset_path = pending_asset_path(deps_root, component_id);
    let payload_directory = pending_directory.join("payload");

    // 1. 取资产：优先复用「待确认」下载；否则下载（有官方 digest 时严格校验）。
    let actual_sha256;
    let verified;
    let used_url;
    if let Some(trust) = trust_sha256 {
        // 第二次调用：复用已下载字节，重新计算哈希（防确认后文件被替换）。
        let pending =
            load_pending(deps_root, component_id).ok_or_else(|| LatestError::PendingMissing {
                component_id: component_id.to_string(),
            })?;
        if pending.version != latest_version || pending.asset_url != latest_url {
            return Err(LatestError::PendingMissing {
                component_id: component_id.to_string(),
            });
        }
        if !asset_path.is_file() {
            return Err(LatestError::PendingMissing {
                component_id: component_id.to_string(),
            });
        }
        let actual = downloader::sha256_file(&asset_path).map_err(|error| LatestError::Io {
            path: asset_path.clone(),
            message: error.to_string(),
        })?;
        if actual != pending.actual_sha256 {
            return Err(LatestError::ConfirmMismatch {
                expected: pending.actual_sha256,
                actual,
            });
        }
        if actual != trust {
            return Err(LatestError::ConfirmMismatch {
                expected: trust.to_string(),
                actual,
            });
        }
        actual_sha256 = actual;
        verified = false;
        used_url = pending.asset_url;
    } else if let Some(digest) = official_digest {
        // 官方 digest：严格校验（下载器内 + 本函数防御性二次比对）。
        progress(LatestInstallEvent::Verifying {
            component_id: component_id.to_string(),
            message: "正在下载上游 latest 资产并严格校验官方 SHA256…".to_string(),
        });
        // Major R73：staging 路径固定为 `latest-<id>/asset.bin` 且允许续传——上次崩溃/旧版本
        // 遗留的 partial 会被拼进本次下载（首下必失败）。带官方 digest 的路径每次重新下载，
        // 因此先清掉旧 partial（确认路径复用不受影响：本分支不使用待确认字节）。
        let _ = archive::remove_path_if_exists(&asset_path);
        let report = download_asset(
            fetcher,
            component_id,
            latest_url,
            request.item.asset_size,
            Some(digest),
            &asset_path,
            cancel,
            progress,
        )?;
        if !report.eq_ignore_ascii_case(digest) {
            return Err(LatestError::DigestMismatch {
                expected: digest.to_string(),
                actual: report,
            });
        }
        actual_sha256 = report;
        verified = true;
        used_url = latest_url.to_string();
    } else {
        // 无官方 digest：下载 → 计算实际 SHA256 → 首次调用返回待确认（字节留在 staging）。
        let reusable = load_pending(deps_root, component_id).is_some_and(|pending| {
            pending.version == latest_version
                && pending.asset_url == latest_url
                && pending.official_digest.is_none()
        }) && asset_path.is_file();
        if reusable {
            let actual = downloader::sha256_file(&asset_path).map_err(|error| LatestError::Io {
                path: asset_path.clone(),
                message: error.to_string(),
            })?;
            actual_sha256 = actual;
        } else {
            cleanup_pending(deps_root, component_id);
            progress(LatestInstallEvent::Verifying {
                component_id: component_id.to_string(),
                message: "上游未提供官方 SHA256：正在下载并计算实际哈希…".to_string(),
            });
            actual_sha256 = download_asset(
                fetcher,
                component_id,
                latest_url,
                request.item.asset_size,
                None,
                &asset_path,
                cancel,
                progress,
            )?;
        }
        used_url = latest_url.to_string();
        let bytes = fs::metadata(&asset_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let pending = PendingLatestAsset {
            schema: PENDING_SCHEMA,
            component_id: component_id.to_string(),
            version: latest_version.to_string(),
            asset_url: latest_url.to_string(),
            asset_name: request.item.asset_name.clone(),
            asset_size: request.item.asset_size,
            actual_sha256: actual_sha256.clone(),
            official_digest: None,
            created_at_unix: SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0),
        };
        save_pending(deps_root, &pending)?;
        return Ok(LatestOutcome::NeedsConfirmation {
            component_id: component_id.to_string(),
            version: latest_version.to_string(),
            actual_sha256: actual_sha256.clone(),
            bytes,
            used_url,
            asset_name: request.item.asset_name.clone(),
            message: format!(
                "上游未提供官方 SHA256。已下载 latest 资产（{}），实际 SHA256 已计算；\
                 请核对来源并显式确认「信任本次下载」后才会安装到本机（manifest 记 verified=false）。",
                format_bytes_human(bytes)
            ),
        });
    }

    // 2. 解压/落位到 staging（沿用 archive 硬化 + 固定清单白名单）。
    // Blocking R73：mpv 的有效必需文件已过滤掉固定版本 BD-J jar 名。
    if is_cancelled(cancel) {
        return Err(LatestError::Cancelled);
    }
    let effective_required_files = latest_required_files(spec);
    progress(LatestInstallEvent::Extracting {
        component_id: component_id.to_string(),
    });
    extract_latest_asset(
        spec,
        &asset_path,
        &payload_directory,
        &effective_required_files,
        cancel,
    )?;
    if is_cancelled(cancel) {
        return Err(LatestError::Cancelled);
    }

    // 3. 兼容性冒烟（硬性失败 → 不启用，旧版本保持）。
    if is_cancelled(cancel) {
        return Err(LatestError::Cancelled);
    }
    // 冒烟同样使用过滤后的必需文件（否则新版 mpv 的 required-files 检查也会误报硬失败）；
    // jar 交给 `jar-version-match` 通配校验。
    let smoke_spec = ComponentSpec {
        required_files: effective_required_files,
        ..spec.clone()
    };
    let smoke_total = smoke::expected_check_count(&smoke_spec);
    let mut smoke_index = 0usize;
    let mut smoke_progress = |check: &smoke::SmokeCheck| {
        smoke_index += 1;
        progress(LatestInstallEvent::Smoke {
            component_id: component_id.to_string(),
            index: smoke_index,
            total: smoke_total,
            title: check.title.clone(),
            ok: check.ok,
            severity: match check.severity {
                smoke::SmokeSeverity::Hard => "hard",
                smoke::SmokeSeverity::Warn => "warn",
            },
            detail: check.detail.clone(),
        });
    };
    let report = smoke::run_smoke_checks(
        &SmokeInput {
            spec: &smoke_spec,
            directory: &payload_directory,
            expected_version: latest_version,
            runner,
        },
        &mut smoke_progress,
    );
    if !report.passed() {
        return Err(LatestError::SmokeFailed { report });
    }

    // 4. 目标目录（新版本目录）+ 上一版本快照（最早 stable 快照优先）。
    if is_cancelled(cancel) {
        return Err(LatestError::Cancelled);
    }
    let target_relative = latest_target_relative(spec, latest_version)?;
    let target_root = spec.target_root.resolve(deps_root);
    let target_directory = manifest::target_path(&target_root, &target_relative);
    let previous = match prior_record {
        Some(record) if record.is_installed() => record
            .previous_install()
            .filter(|previous| previous.target != target_relative)
            .cloned()
            .or_else(|| PreviousInstall::from_record(record, &spec.target)),
        _ => None,
    };
    progress(LatestInstallEvent::Installing {
        component_id: component_id.to_string(),
        target: target_directory.clone(),
    });

    // 5. staging → 新版本目录（原子；失败由 archive::install_dir 回滚）。
    // 取消检查在 install_dir_cancellable 内做「rename 前最后一次」；rename 成功后即视为完成。
    archive::install_dir_cancellable(&payload_directory, &target_directory, cancel)
        .map_err(map_archive_error)?;
    let bytes = archive::directory_size_bytes(&target_directory);

    // 6. 写 manifest（channel=latest / source=upstream-latest / trustMode=experimental /
    //    verified=官方 digest 是否存在 / previous 快照）。
    let info = InstalledInfo {
        version: Some(latest_version.to_string()),
        size: Some(bytes),
        sha256: Some(actual_sha256.clone()),
        source: InstallSource::UpstreamLatest,
        target: Some(target_relative.clone()),
        verified: Some(verified),
        trust_mode: Some(TrustMode::Experimental),
        expected_sha256: official_digest.map(str::to_string),
        download_url: Some(used_url.clone()),
    };
    let previous_for_manifest = previous.clone();
    let new_target_directory = target_directory.clone();
    let license = spec.license.clone();
    // Major R73：共享目录失效必须按「被替换的当前记录实际 target」匹配，而不是固定清单的
    // `spec.target`（latest→latest 升级时当前 target 已是上一个实验版本目录）。
    let replaced_target = prior_record
        .as_ref()
        .filter(|record| record.is_installed())
        .and_then(|record| record.target.clone())
        .unwrap_or_else(|| spec.target.clone());
    update_manifest(deps_root, move |manifest, now| {
        manifest
            .record_latest_installed(component_id, info, previous_for_manifest, now)
            .map_err(LatestError::Manifest)?;
        // GPL/LGPL 审计字段：记录组件许可证（实验频道不生成 NOTICE 文件，保留清单留痕）。
        manifest.record_license(component_id, Some(&license), Vec::new());
        invalidate_shared_target_components(
            manifest,
            component_id,
            &replaced_target,
            Some(&new_target_directory),
            now,
        );
        Ok(())
    })?;

    cleanup_pending(deps_root, component_id);
    progress(LatestInstallEvent::Installed {
        component_id: component_id.to_string(),
        version: latest_version.to_string(),
        bytes,
        verified,
    });
    Ok(LatestOutcome::Installed(LatestInstalled {
        component_id: component_id.to_string(),
        version: latest_version.to_string(),
        target: target_directory,
        target_relative,
        bytes,
        sha256: actual_sha256,
        verified,
        used_url,
        previous_version: previous.and_then(|previous| previous.version),
        smoke: report,
        message: if verified {
            format!(
                "已安装上游 latest 版本 v{latest_version}（官方 digest 校验通过，实验频道；可随时回滚到 stable）"
            )
        } else {
            format!(
                "已安装上游 latest 版本 v{latest_version}（按你的显式确认使用实际 SHA256，未通过官方校验；实验频道，可随时回滚到 stable）"
            )
        },
    }))
}

/// 下载 latest 资产到指定 staging 路径（单 URL；有 digest 时严格校验）。
fn download_asset(
    fetcher: &dyn HttpFetcher,
    component_id: &str,
    url: &str,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    destination: &Path,
    cancel: Option<&CancelToken>,
    progress: &mut dyn FnMut(LatestInstallEvent),
) -> Result<String, LatestError> {
    let options = DownloadOptions {
        max_attempts: 3,
        retry_delay: std::time::Duration::from_millis(500),
        allow_resume: true,
        max_bytes: Some(LATEST_MAX_ASSET_BYTES),
        ..DownloadOptions::default()
    };
    let mut on_progress = |downloaded: u64, total: Option<u64>| {
        progress(LatestInstallEvent::Downloading {
            component_id: component_id.to_string(),
            downloaded,
            total,
        });
    };
    let mut on_fallback = |_fallback: downloader::MirrorFallback<'_>| {};
    let report = downloader::download_with_fallbacks_cancel(
        fetcher,
        &[url],
        expected_size,
        expected_sha256,
        destination,
        &options,
        cancel,
        &mut on_progress,
        &mut on_fallback,
    )
    .map_err(map_download_error)?;
    Ok(report.report.sha256)
}

/// 解压/落位到 staging（与稳定安装器同一套 archive 硬化 + 白名单语义）。
///
/// `required_files` 是 latest 流水线的**有效必需文件**（见 [`latest_required_files`]；
/// mpv 会过滤掉固定版本 BD-J jar 名，避免上游升级 libbluray 后解压阶段误判失败）。
fn extract_latest_asset(
    spec: &ComponentSpec,
    asset_path: &Path,
    payload_directory: &Path,
    required_files: &[String],
    cancel: Option<&CancelToken>,
) -> Result<(), LatestError> {
    if is_cancelled(cancel) {
        return Err(LatestError::Cancelled);
    }
    archive::fresh_directory(payload_directory).map_err(LatestError::Archive)?;
    if let Acquisition::Download { file_name } = &spec.acquisition {
        let relative = archive::safe_relative_path(file_name).map_err(LatestError::Archive)?;
        let destination = payload_directory.join(&relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| LatestError::Io {
                path: parent.to_path_buf(),
                message: error.to_string(),
            })?;
        }
        fs::copy(asset_path, &destination).map_err(|error| LatestError::Io {
            path: destination,
            message: error.to_string(),
        })?;
    } else {
        let policy = if spec.files.is_empty() {
            ExtractPolicy::all()
        } else {
            ExtractPolicy::from_files(&spec.files).map_err(LatestError::Archive)?
        };
        archive::extract_zip_cancellable(asset_path, payload_directory, &policy, cancel)
            .map_err(map_archive_error)?;
    }
    if is_cancelled(cancel) {
        return Err(LatestError::Cancelled);
    }
    let mut missing = archive::missing_required_files(payload_directory, required_files);
    if !missing.is_empty()
        && !matches!(spec.acquisition, Acquisition::Download { .. })
        && archive::flatten_single_root(payload_directory).map_err(LatestError::Archive)?
    {
        missing = archive::missing_required_files(payload_directory, required_files);
    }
    if !missing.is_empty() {
        return Err(LatestError::MissingUpdateInfo {
            component_id: spec.id.clone(),
            reason: format!("解压后缺少必需文件：{}", missing.join(", ")),
        });
    }
    Ok(())
}

/// 实验频道安装/回滚后：若其它组件与**被替换/被移走**的安装目录共用目录（典型：`libmmbd`
/// 与 mpv 同目录），新目录里没有它们的文件 → 在清单里标记为不可用并提示重新部署。
///
/// Major R73：
/// - `replaced_target` 必须是「被替换的当前记录实际 `target`」（通常在 latest→latest 升级时
///   是上一个实验版本目录），不能固定用 `spec.target`；
/// - `new_target_directory = None` 表示目录已被移走（回滚），共用该目录的组件一律失效。
fn invalidate_shared_target_components(
    manifest: &mut Manifest,
    owner_id: &str,
    replaced_target: &str,
    new_target_directory: Option<&Path>,
    now: SystemTime,
) {
    let mut affected = Vec::new();
    for (id, record) in &manifest.components {
        if id == owner_id || !record.is_installed() {
            continue;
        }
        if record.target.as_deref() != Some(replaced_target) {
            continue;
        }
        let Some(other_spec) = manifest::fixed_component(id) else {
            continue;
        };
        if other_spec.required_files.is_empty() {
            continue;
        }
        // 新版本目录里是否还有该组件的必需文件？没有 → 需要重新部署。
        let still_present = new_target_directory.is_some_and(|directory| {
            archive::missing_required_files(directory, &other_spec.required_files).is_empty()
        });
        if still_present {
            continue;
        }
        affected.push((id.clone(), other_spec.required_files.clone()));
    }
    for (id, required_files) in affected {
        let reason = match new_target_directory {
            Some(_) => format!(
                "组件 {id} 与 {owner_id} 共用安装目录 {replaced_target}；实验频道已把 {owner_id} \
                 切换到新版本目录，新目录不含 {id} 的必需文件（{}），需重新部署/安装 {id}",
                required_files.join(", ")
            ),
            None => format!(
                "组件 {id} 与 {owner_id} 共用安装目录 {replaced_target}；实验频道回滚已移走该目录，\
                 清单无法再指向 {id} 的文件（{}），需重新部署/安装 {id}",
                required_files.join(", ")
            ),
        };
        let _ = manifest.record_unavailable(&id, reason, now);
    }
}

// ─── 回滚 ─────────────────────────────────────────────────────────────────

/// 回滚某组件到实验频道安装前的 stable 版本（原子；不重新下载/复制）。
///
/// 前提：该组件当前是 latest 安装且 manifest 有 `previous` 快照，且快照目录完好。
pub fn rollback_to_stable(
    deps_root: &Path,
    component_id: &str,
) -> Result<RollbackOutcome, RollbackError> {
    let Some(spec) = manifest::fixed_component(component_id) else {
        return Err(RollbackError::UnknownComponent {
            component_id: component_id.to_string(),
        });
    };
    let manifest_path = manifest::manifest_path(deps_root);
    let loaded = Manifest::load(&manifest_path).map_err(RollbackError::Manifest)?;
    let Some(record) = loaded.status(component_id).cloned() else {
        return Err(RollbackError::Unavailable {
            component_id: component_id.to_string(),
            reason: "没有安装记录".to_string(),
        });
    };
    if !record.is_installed() {
        return Err(RollbackError::Unavailable {
            component_id: component_id.to_string(),
            reason: "当前未安装（没有可回滚的实验安装）".to_string(),
        });
    }
    if record.channel() != InstallChannel::Latest {
        return Err(RollbackError::Unavailable {
            component_id: component_id.to_string(),
            reason: "当前安装不是实验频道（stable 安装无需回滚）".to_string(),
        });
    }
    let Some(previous) = record.previous_install().cloned() else {
        return Err(RollbackError::Unavailable {
            component_id: component_id.to_string(),
            reason: "该实验安装没有保留上一版本快照（首次安装即 latest），无法回滚".to_string(),
        });
    };
    let target_root = spec.target_root.resolve(deps_root);
    let previous_directory = manifest::target_path(&target_root, &previous.target);
    if !component_dir_intact(&previous_directory, &spec) {
        return Err(RollbackError::TargetMissing {
            component_id: component_id.to_string(),
            target: previous.target.clone(),
            reason: "目录不存在或必需文件缺失（可能被手动删除/杀毒隔离）；可重新安装 stable 版本"
                .to_string(),
        });
    }
    let current_relative = record.target.clone().unwrap_or_else(|| spec.target.clone());
    let current_directory = manifest::target_path(&target_root, &current_relative);
    let removed_version = record.version.clone();

    if current_relative != previous.target {
        // 先把实验版本目录原子移出 deps 树（同卷 staging），再改清单；失败不改清单。
        let staging = staging_root(deps_root);
        fs::create_dir_all(&staging).map_err(|error| RollbackError::Io {
            path: staging.clone(),
            message: error.to_string(),
        })?;
        let trash = staging.join(format!(
            "rollback-{}-{}",
            sanitize_component(component_id),
            manifest::unique_suffix()
        ));
        if current_directory.exists() {
            fs::rename(&current_directory, &trash).map_err(|error| RollbackError::Io {
                path: current_directory.clone(),
                message: format!("无法移走实验版本目录（可能正被其它进程占用）：{error}"),
            })?;
        }
        let restore_result = update_manifest_rollback(deps_root, |manifest, now| {
            let restored = manifest
                .restore_previous(component_id, now)
                .map_err(RollbackError::Manifest)?;
            if restored.is_none() {
                return Err(RollbackError::Unavailable {
                    component_id: component_id.to_string(),
                    reason: "回滚时上一版本快照已不存在".to_string(),
                });
            }
            // Major R73：实验版本目录已被移走 → 清单里指向该目录的共享组件（典型 libmmbd）
            // 必须同步失效，否则会显示 Installed 但文件已不存在。
            // 传 `None` 表示目录已被移走（不是「切换到新目录」）。
            invalidate_shared_target_components(
                manifest,
                component_id,
                &current_relative,
                None,
                now,
            );
            Ok(())
        });
        if let Err(error) = restore_result {
            // 清单恢复失败：把实验版本目录放回去，保持「清单与磁盘一致」。
            if current_directory.exists() {
                let _ = archive::remove_path_if_exists(&current_directory);
            }
            if trash.exists() {
                let _ = fs::rename(&trash, &current_directory);
            }
            return Err(error);
        }
        // 删除被移走的实验版本目录（best effort；失败只留 staging 残留）。
        let _ = archive::remove_path_if_exists(&trash);
    } else {
        update_manifest_rollback(deps_root, |manifest, now| {
            manifest
                .restore_previous(component_id, now)
                .map_err(RollbackError::Manifest)?;
            Ok(())
        })?;
    }

    Ok(RollbackOutcome {
        component_id: component_id.to_string(),
        version: previous.version.clone(),
        target: previous_directory.clone(),
        target_relative: previous.target.clone(),
        removed_experimental_version: removed_version.clone(),
        message: match (&previous.version, &removed_version) {
            (Some(stable), Some(experimental)) => format!(
                "已回滚到 stable 版本 v{stable}（实验版本 v{experimental} 的目录已移除；\
                 可继续在「更新频道」里切回 stable）"
            ),
            (Some(stable), None) => format!("已回滚到 stable 版本 v{stable}"),
            _ => "已回滚到上一版本（stable）".to_string(),
        },
    })
}

// ─── 小工具 ──────────────────────────────────────────────────────────────

/// 版本数字段是否相等（不可解析 → `false`）。
///
/// Blocking（R73）：JRE8 的 `8u512` / `1.8.0_512` 数字段只解析出主版本 8，更新号在
/// `suffix`；只比 `Version::cmp_numeric` 会把 `8u512` 与 `8u522` 误判相等 → latest 安装
/// 必被 `LATEST_UP_TO_DATE` 拦截。因此先按 `parse_java_version` 的 `(major, update)` 比较
/// （与 `updates::compare_versions` 同源），再回退数字段比较。
fn versions_equal(left: &str, right: &str) -> bool {
    if let (Some(left_java), Some(right_java)) = (
        version::parse_java_version(left),
        version::parse_java_version(right),
    ) && left_java.update.is_some()
        && right_java.update.is_some()
    {
        return left_java.major == right_java.major && left_java.update == right_java.update;
    }
    match (Version::parse(left), Version::parse(right)) {
        (Some(left), Some(right)) => left.cmp_numeric(&right) == std::cmp::Ordering::Equal,
        _ => false,
    }
}

/// 规范化官方 digest（防御性：上游检查模块已规范化）。
fn updates_normalize_digest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("sha256:")
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    manifest::is_sha256_hex(&hex).then_some(hex)
}

/// 字节数的人类可读文本（与命令层风格一致）。
fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 重新解析最新版本信息（供命令层在安装前调用；与检查缓存共用 `UpdateChecker`）。
pub fn resolve_update_item(
    checker: &UpdateChecker<'_>,
    component_id: &str,
) -> Result<DepsUpdateItem, LatestError> {
    let current = manifest::component_version(component_id).map(str::to_string);
    checker
        .check_one(component_id, current.as_deref())
        .map_err(|error| LatestError::MissingUpdateInfo {
            component_id: component_id.to_string(),
            reason: error.message,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::ComponentState;
    use crate::deps::downloader::MockFetcher;
    use crate::deps::manifest::{AssetUrl, AssetUrlRole, TargetRoot};
    use crate::deps::smoke::CommandOutput;
    use crate::deps::test_support::{MACHINE_X64, MACHINE_X86, TempDir, fake_pe};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fixed_now() -> SystemTime {
        static CLOCK: AtomicU64 = AtomicU64::new(1_800_000_000);
        SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(CLOCK.fetch_add(10_000, Ordering::Relaxed))
    }

    /// Mock 命令执行器：预置 `--version` 输出，绝不执行真实程序。
    struct MockRunner {
        output: Result<CommandOutput, String>,
        calls: RefCell<usize>,
    }

    impl MockRunner {
        fn version(text: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: format!("{text}\n"),
                    stderr: String::new(),
                }),
                calls: RefCell::new(0),
            }
        }
    }

    impl CommandRunner for MockRunner {
        fn run_version(
            &self,
            _exe: &Path,
            _args: &[&str],
            _timeout: std::time::Duration,
        ) -> std::io::Result<CommandOutput> {
            *self.calls.borrow_mut() += 1;
            self.output.clone().map_err(std::io::Error::other)
        }
    }

    fn mpv_zip(x64: bool) -> Vec<u8> {
        let machine = if x64 { MACHINE_X64 } else { MACHINE_X86 };
        let pe = fake_pe(machine);
        let jar = b"jar".to_vec();
        archive::zip_bytes(&[
            ("mpv.exe", pe.as_slice()),
            ("libbluray-j2se-1.5.1.jar", jar.as_slice()),
            ("libbluray-awt-j2se-1.5.1.jar", jar.as_slice()),
        ])
    }

    /// 播种「stable 已安装」目录 + manifest 记录（模拟 R67/R69 的稳定安装）。
    fn seed_stable_mpv(deps: &Path) -> ComponentSpec {
        let spec = manifest::fixed_component("mpv").unwrap();
        let dir = spec.target_dir(deps);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mpv.exe"), fake_pe(MACHINE_X64)).unwrap();
        std::fs::write(dir.join("libbluray-j2se-1.5.1.jar"), b"jar").unwrap();
        std::fs::write(dir.join("libbluray-awt-j2se-1.5.1.jar"), b"jar").unwrap();
        let now = fixed_now();
        let mut manifest = Manifest::new(now);
        manifest
            .record_installed(
                "mpv",
                InstalledInfo {
                    version: Some("0.42.0".to_string()),
                    size: Some(1024),
                    sha256: Some("a".repeat(64)),
                    source: InstallSource::Online,
                    target: Some("mpv/0.42.0".to_string()),
                    verified: Some(true),
                    trust_mode: Some(TrustMode::Pinned),
                    expected_sha256: None,
                    download_url: None,
                },
                now,
            )
            .unwrap();
        manifest.save(&manifest::manifest_path(deps)).unwrap();
        spec
    }

    fn update_item(
        component_id: &str,
        latest_version: &str,
        url: &str,
        digest: Option<&str>,
    ) -> DepsUpdateItem {
        DepsUpdateItem {
            component_id: component_id.to_string(),
            display_name: "测试组件".to_string(),
            current_version: Some("0.42.0".to_string()),
            latest_version: Some(latest_version.to_string()),
            latest_url: Some(url.to_string()),
            latest_digest: digest.map(str::to_string),
            digest_source: if digest.is_some() {
                "github-asset-digest".to_string()
            } else {
                "none".to_string()
            },
            asset_name: Some("asset.zip".to_string()),
            asset_size: None,
            source: "github:test/test".to_string(),
            channel_eligible: true,
            update_available: true,
            notes: String::new(),
            error: None,
        }
    }

    fn mpv_item(zip: &[u8], digest: Option<&str>) -> DepsUpdateItem {
        let digest = digest.map(|_| downloader::sha256_bytes(zip));
        update_item(
            "mpv",
            "0.43.0",
            "https://example.test/mpv-v0.43.0-x86_64-w64-mingw32-full.zip",
            digest.as_deref(),
        )
    }

    fn install(
        fetcher: &MockFetcher,
        deps: &Path,
        spec: &ComponentSpec,
        item: &DepsUpdateItem,
        trust: Option<&str>,
        runner: &MockRunner,
    ) -> Result<LatestOutcome, LatestError> {
        install_latest(
            fetcher,
            deps,
            &LatestInstallRequest {
                spec,
                item,
                trust_sha256: trust,
                channel: InstallChannel::Latest,
            },
            runner,
            &mut |_| {},
        )
    }

    /// R88：latest 资产下载统一走 `downloader::download_with_fallbacks`（Range 续传 +
    /// 有界重试 + 截断检测）。首次响应被截断 → 自动从截断处续传成功（两次请求，
    /// 第二次必须带 `Range`），manifest 只记录最终完整资产哈希。
    #[test]
    fn latest_asset_download_resumes_after_truncation() {
        let root = TempDir::new("latest-resume");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let total = zip.len();
        let cut = total / 2;
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        // 第一次：声明完整 Content-Length，但响应体只有前半段（服务端/代理截断）。
        fetcher.push_response(
            200,
            Some(total as u64),
            None,
            zip[..cut].to_vec(),
            None,
        );
        // 第二次：服务器支持 Range → 返回剩余区间。
        fetcher.push_partial(
            zip[cut..].to_vec(),
            downloader::ContentRange {
                start: cut as u64,
                end: (total - 1) as u64,
                total: Some(total as u64),
            },
            None,
        );
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));

        let outcome = install(&fetcher, &deps, &spec, &item, None, &runner).expect("续传必须成功");
        assert!(matches!(outcome, LatestOutcome::Installed(_)));
        // 两次请求：第一次无 Range，第二次从截断处续传。
        assert_eq!(fetcher.request_count(), 2);
        let requests = fetcher.requests();
        assert_eq!(requests[0].range, None);
        assert_eq!(
            requests[1].range,
            Some(downloader::ByteRange::from(cut as u64))
        );
        assert!(deps.join("mpv/0.43.0/mpv.exe").is_file());
        // manifest 记录的是完整资产（前缀 + 区间）的哈希，不是半截文件。
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            manifest.status("mpv").unwrap().sha256.as_deref(),
            Some(digest.as_str())
        );
    }

    #[test]
    fn cancel_during_latest_download_cleans_staging_and_keeps_stable_install() {
        let root = TempDir::new("latest-cancel");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let cancel = std::sync::Arc::new(crate::deps::CancelToken::new());
        let cancel_on_download = cancel.clone();
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));
        let request = LatestInstallRequest {
            spec: &spec,
            item: &item,
            trust_sha256: None,
            channel: InstallChannel::Latest,
        };

        let result = install_latest_with_cancel(
            &fetcher,
            &deps,
            &request,
            Some(cancel.as_ref()),
            &runner,
            &mut |event| {
                if matches!(event, LatestInstallEvent::Downloading { .. }) {
                    cancel_on_download.cancel();
                }
            },
        );

        assert!(matches!(result, Err(LatestError::Cancelled)), "{result:?}");
        assert!(cancel.is_cancelled());
        // 未创建新版本目录，staging/待确认下载已清理，旧 stable 安装仍在。
        assert!(!deps.join("mpv/0.43.0").exists());
        assert!(
            !pending_dir(&deps, "mpv").exists(),
            "取消后 latest staging 必须清理"
        );
        assert!(deps.join("mpv/0.42.0/mpv.exe").is_file());
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.state, ComponentState::Installed);
        assert_eq!(record.version.as_deref(), Some("0.42.0"));
        assert!(
            record
                .error
                .as_deref()
                .is_some_and(|message| message.starts_with("[INSTALL_CANCELLED]")),
            "{record:?}"
        );
    }

    #[test]
    fn official_digest_install_adds_versioned_dir_keeps_stable_and_records_previous() {
        let root = TempDir::new("latest-digest");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));

        let outcome = install(&fetcher, &deps, &spec, &item, None, &runner).expect("install");
        let LatestOutcome::Installed(installed) = outcome else {
            panic!("expected installed");
        };
        assert!(installed.verified);
        assert_eq!(installed.version, "0.43.0");
        assert!(
            installed.target.ends_with("mpv\\0.43.0") || installed.target.ends_with("mpv/0.43.0")
        );
        // 旧 stable 目录未被删除（回滚依据）。
        assert!(deps.join("mpv/0.42.0/mpv.exe").is_file());
        assert!(deps.join("mpv/0.43.0/mpv.exe").is_file());
        // staging 已清理。
        assert!(!pending_dir(&deps, "mpv").exists());

        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.version.as_deref(), Some("0.43.0"));
        assert_eq!(record.channel(), InstallChannel::Latest);
        assert!(record.is_experimental());
        assert_eq!(record.trust_mode, Some(TrustMode::Experimental));
        assert_eq!(record.verified, Some(true));
        assert_eq!(record.source, Some(InstallSource::UpstreamLatest));
        assert_eq!(
            record.download_url.as_deref(),
            Some(item.latest_url.as_deref().unwrap())
        );
        let previous = record.previous_install().expect("previous");
        assert_eq!(previous.version.as_deref(), Some("0.42.0"));
        assert_eq!(previous.target, "mpv/0.42.0");
        // R73 Major：回滚快照必须携带 stable 来源（否则回滚后残留 upstream-latest）。
        assert_eq!(previous.source, Some(InstallSource::Online));
        assert!(can_rollback(&spec, record, &deps));
        assert_eq!(previous_version(record).as_deref(), Some("0.42.0"));
        // 冒烟全部通过且至少执行过一次 --version。
        assert!(installed.smoke.passed());
        assert!(*runner.calls.borrow() >= 1);
    }

    #[test]
    fn no_digest_requires_explicit_confirmation_then_installs_unverified() {
        let root = TempDir::new("latest-confirm");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let actual = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, None);

        // 第一次：下载 + 返回实际 SHA256（不安装、不动旧目录）。
        let outcome = install(&fetcher, &deps, &spec, &item, None, &runner).expect("prepare");
        let LatestOutcome::NeedsConfirmation {
            actual_sha256,
            version,
            bytes,
            ..
        } = outcome
        else {
            panic!("expected confirmation request");
        };
        assert_eq!(actual_sha256, actual);
        assert_eq!(version, "0.43.0");
        assert_eq!(bytes, zip.len() as u64);
        assert!(pending_dir(&deps, "mpv").join(PENDING_FILE_NAME).is_file());
        assert!(!deps.join("mpv/0.43.0").exists());
        assert_eq!(fetcher.request_count(), 1);
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            manifest.status("mpv").unwrap().version.as_deref(),
            Some("0.42.0")
        );

        // 错误确认值：拒绝且保留 staging（可重新确认）。
        let wrong = "f".repeat(64);
        let error = install(&fetcher, &deps, &spec, &item, Some(&wrong), &runner).unwrap_err();
        assert!(matches!(error, LatestError::ConfirmMismatch { .. }));
        assert!(pending_dir(&deps, "mpv").is_file() || pending_dir(&deps, "mpv").exists());

        // 正确确认值：安装成功、verified=false、trustMode=experimental，且不重新下载。
        let outcome =
            install(&fetcher, &deps, &spec, &item, Some(&actual), &runner).expect("install");
        let LatestOutcome::Installed(installed) = outcome else {
            panic!("expected installed");
        };
        assert!(!installed.verified);
        assert_eq!(fetcher.request_count(), 1, "确认阶段不得重新下载");
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.verified, Some(false));
        assert_eq!(record.trust_mode, Some(TrustMode::Experimental));
        assert_eq!(record.sha256.as_deref(), Some(actual.as_str()));
        assert_eq!(record.expected_sha256, None);
        assert_eq!(record.channel(), InstallChannel::Latest);
    }

    #[test]
    fn official_digest_mismatch_aborts_and_keeps_stable_install() {
        let root = TempDir::new("latest-digest-mismatch");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        // 错误的官方 digest → 下载器严格校验失败。
        let item = update_item(
            "mpv",
            "0.43.0",
            "https://example.test/mpv.zip",
            Some(&"b".repeat(64)),
        );

        let error = install(&fetcher, &deps, &spec, &item, None, &runner).unwrap_err();
        assert!(matches!(error, LatestError::Download(_)), "{error:?}");
        assert!(!deps.join("mpv/0.43.0").exists());
        assert!(deps.join("mpv/0.42.0/mpv.exe").is_file());
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.version.as_deref(), Some("0.42.0"));
        assert_eq!(record.channel(), InstallChannel::Stable);
        // 失败原因已记录（保留 Installed 状态，不降级可用性）。
        assert!(record.error.is_some());
        assert!(!pending_dir(&deps, "mpv").exists());
    }

    #[test]
    fn smoke_hard_failure_aborts_and_keeps_stable_install() {
        let root = TempDir::new("latest-smoke-fail");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        // 32 位 mpv.exe → PE x64 冒烟硬失败。
        let zip = mpv_zip(false);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));

        let error = install(&fetcher, &deps, &spec, &item, None, &runner).unwrap_err();
        match &error {
            LatestError::SmokeFailed { report } => {
                assert!(!report.passed());
                assert!(
                    report
                        .hard_failures
                        .iter()
                        .any(|line| line.contains("PE x64"))
                );
            }
            other => panic!("expected smoke failure, got {other:?}"),
        }
        assert!(!deps.join("mpv/0.43.0").exists());
        assert!(deps.join("mpv/0.42.0/mpv.exe").is_file());
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.version.as_deref(), Some("0.42.0"));
        assert!(record.is_installed());
    }

    #[test]
    fn rollback_moves_experimental_dir_and_restores_stable_record() {
        let root = TempDir::new("latest-rollback");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));
        let _ = install(&fetcher, &deps, &spec, &item, None, &runner).expect("install");

        let outcome = rollback_to_stable(&deps, "mpv").expect("rollback");
        assert_eq!(outcome.version.as_deref(), Some("0.42.0"));
        assert_eq!(
            outcome.removed_experimental_version.as_deref(),
            Some("0.43.0")
        );
        assert!(!deps.join("mpv/0.43.0").exists());
        assert!(deps.join("mpv/0.42.0/mpv.exe").is_file());
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("mpv").unwrap();
        assert_eq!(record.version.as_deref(), Some("0.42.0"));
        assert_eq!(record.channel(), InstallChannel::Stable);
        assert_eq!(
            record.source,
            Some(InstallSource::Online),
            "回滚后来源必须是 stable 来源（不得残留 upstream-latest）"
        );
        assert!(record.previous_install().is_none());
        assert!(!can_rollback(&spec, record, &deps));
        // 再次回滚 → 不可用。
        assert!(matches!(
            rollback_to_stable(&deps, "mpv"),
            Err(RollbackError::Unavailable { .. })
        ));
    }

    #[test]
    fn rollback_fails_when_previous_directory_was_removed() {
        let root = TempDir::new("latest-rollback-missing");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));
        let _ = install(&fetcher, &deps, &spec, &item, None, &runner).expect("install");
        std::fs::remove_dir_all(deps.join("mpv/0.42.0")).unwrap();
        let error = rollback_to_stable(&deps, "mpv").unwrap_err();
        assert!(matches!(error, RollbackError::TargetMissing { .. }));
        // 实验版本仍在、清单未被改动（不会出现「清单说 stable 但目录被删」）。
        assert!(deps.join("mpv/0.43.0/mpv.exe").is_file());
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            manifest.status("mpv").unwrap().version.as_deref(),
            Some("0.43.0")
        );
    }

    #[test]
    fn channel_disabled_and_component_whitelist_are_enforced() {
        let root = TempDir::new("latest-gates");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));

        // 频道未开启 → 拒绝（频道门禁）。
        let error = install_latest(
            &fetcher,
            &deps,
            &LatestInstallRequest {
                spec: &spec,
                item: &item,
                trust_sha256: None,
                channel: InstallChannel::Stable,
            },
            &runner,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(error, LatestError::ChannelDisabled));
        assert_eq!(error.code(), "LATEST_CHANNEL_DISABLED");

        // libmmbd 不在 latest 白名单。
        let libmmbd_spec = ComponentSpec {
            id: "libmmbd".to_string(),
            version: None,
            acquisition: Acquisition::CopyFromUser {
                source: "makemkv".to_string(),
            },
            urls: vec![AssetUrl {
                url: "https://example.test/libmmbd.dll".to_string(),
                role: AssetUrlRole::Upstream,
                enabled: true,
            }],
            size: None,
            sha256: None,
            target: "mpv/0.42.0".to_string(),
            target_root: TargetRoot::Deps,
            license: "EULA".to_string(),
            files: Vec::new(),
            required_files: vec!["libmmbd64.dll".to_string()],
            source_urls: Vec::new(),
            pinned_binaries: std::collections::BTreeMap::new(),
            note: String::new(),
        };
        let libmmbd_item =
            update_item("libmmbd", "1.0.0", "https://example.test/libmmbd.dll", None);
        let error =
            install(&fetcher, &deps, &libmmbd_spec, &libmmbd_item, None, &runner).unwrap_err();
        assert!(matches!(error, LatestError::NotEligible { .. }));
    }

    #[test]
    fn up_to_date_is_reported_without_download() {
        let root = TempDir::new("latest-up-to-date");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        // 把清单改成 0.43.0 且目录齐全（模拟已装 latest）。
        let now = fixed_now();
        let mut manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        manifest
            .record_installed(
                "mpv",
                InstalledInfo {
                    version: Some("0.43.0".to_string()),
                    size: Some(1),
                    sha256: Some("c".repeat(64)),
                    source: InstallSource::Online,
                    target: Some("mpv/0.43.0".to_string()),
                    verified: Some(true),
                    trust_mode: Some(TrustMode::Experimental),
                    expected_sha256: None,
                    download_url: None,
                },
                now,
            )
            .unwrap();
        manifest.save(&manifest::manifest_path(&deps)).unwrap();
        let latest_dir = deps.join("mpv/0.43.0");
        std::fs::create_dir_all(&latest_dir).unwrap();
        std::fs::write(latest_dir.join("mpv.exe"), fake_pe(MACHINE_X64)).unwrap();
        std::fs::write(latest_dir.join("libbluray-j2se-1.5.1.jar"), b"jar").unwrap();
        std::fs::write(latest_dir.join("libbluray-awt-j2se-1.5.1.jar"), b"jar").unwrap();

        let fetcher = MockFetcher::new();
        let runner = MockRunner::version("mpv 0.43.0");
        let item = update_item("mpv", "0.43.0", "https://example.test/mpv.zip", None);
        let error = install(&fetcher, &deps, &spec, &item, None, &runner).unwrap_err();
        assert!(matches!(error, LatestError::UpToDate { .. }));
        assert_eq!(fetcher.request_count(), 0);
    }

    #[test]
    fn cyanrip_single_file_latest_install_and_rollback_unavailable() {
        let root = TempDir::new("latest-cyanrip");
        let deps = root.mkdir("deps");
        let spec = manifest::fixed_component("cyanrip").unwrap();
        let asset = fake_pe(MACHINE_X64);
        let digest = downloader::sha256_bytes(&asset);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(asset.clone());
        let runner = MockRunner::version("cyanrip 0.9.4");
        let item = update_item(
            "cyanrip",
            "0.9.4",
            "https://example.test/cyanrip-win64.exe",
            Some(&digest),
        );
        let outcome = install(&fetcher, &deps, &spec, &item, None, &runner).expect("install");
        let LatestOutcome::Installed(installed) = outcome else {
            panic!("expected installed");
        };
        assert_eq!(installed.target_relative, "cyanrip/0.9.4");
        assert!(deps.join("cyanrip/0.9.4/cyanrip.exe").is_file());
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("cyanrip").unwrap();
        assert_eq!(record.channel(), InstallChannel::Latest);
        assert!(record.previous_install().is_none());
        // 首次安装即 latest：无回滚目标。
        assert!(matches!(
            rollback_to_stable(&deps, "cyanrip"),
            Err(RollbackError::Unavailable { .. })
        ));
    }

    #[test]
    fn confirmation_without_pending_download_is_structured_error() {
        let root = TempDir::new("latest-no-pending");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let fetcher = MockFetcher::new();
        let runner = MockRunner::version("mpv 0.43.0");
        let item = update_item("mpv", "0.43.0", "https://example.test/mpv.zip", None);
        let hash = "d".repeat(64);
        let error = install(&fetcher, &deps, &spec, &item, Some(&hash), &runner).unwrap_err();
        assert!(matches!(error, LatestError::PendingMissing { .. }));
        assert_eq!(error.code(), "LATEST_CONFIRM_REQUIRED");
        assert_eq!(fetcher.request_count(), 0);
    }

    #[test]
    fn invalid_version_and_path_helpers_are_strict() {
        assert_eq!(
            sanitize_version_for_dir("0.43.0").as_deref(),
            Some("0.43.0")
        );
        assert_eq!(sanitize_version_for_dir("8u522").as_deref(), Some("8u522"));
        assert!(sanitize_version_for_dir("").is_none());
        assert!(sanitize_version_for_dir("..").is_none());
        assert!(sanitize_version_for_dir("0/43").is_none());
        assert!(sanitize_version_for_dir("0.43 build").is_none());
        let spec = manifest::fixed_component("mpv").unwrap();
        assert_eq!(
            latest_target_relative(&spec, "0.43.0").unwrap(),
            "mpv/0.43.0"
        );
        assert!(matches!(
            latest_target_relative(&spec, "../evil"),
            Err(LatestError::InvalidVersion { .. })
        ));
        assert!(matches!(
            latest_target_relative(&spec, "0.43.0"),
            Ok(relative) if !relative.contains("..")
        ));
    }

    // ── R73 复审回归 ──────────────────────────────────────────────────────

    /// Blocking R73：`versions_equal` 必须按 Java `(major, update)` 比较，否则 `8u512`
    /// 与 `8u522` 被误判相等 → latest 安装必被 `LATEST_UP_TO_DATE` 拦截。
    #[test]
    fn versions_equal_is_java_update_aware() {
        assert!(!versions_equal("8u512", "8u522"));
        assert!(!versions_equal("1.8.0_512", "1.8.0_522"));
        assert!(versions_equal("8u512", "1.8.0_512"));
        assert!(versions_equal("8u522", "8u522-b09"));
        assert!(!versions_equal("8u522", "9"));
        // 非 Java 形态沿用数字段比较。
        assert!(versions_equal("0.42", "0.42.0"));
        assert!(versions_equal("0.42.0", "0.42.0-UNKNOWN"));
        assert!(!versions_equal("0.42.0", "0.43.0"));
        assert!(!versions_equal("garbage", "0.43.0"));
    }

    fn write_relative(root: &Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// 播种「stable 已安装的 JRE8 8u512」（目录 + manifest 记录）。
    fn seed_stable_jre8(deps: &Path) -> ComponentSpec {
        let spec = manifest::fixed_component("jre8").unwrap();
        let dir = deps.join("jre8/8u512");
        write_relative(&dir, "bin/java.exe", &fake_pe(MACHINE_X64));
        write_relative(&dir, "bin/server/jvm.dll", &fake_pe(MACHINE_X64));
        let now = fixed_now();
        let mut manifest = Manifest::new(now);
        manifest
            .record_installed(
                "jre8",
                InstalledInfo {
                    version: Some("8u512".to_string()),
                    size: Some(1024),
                    sha256: Some("b".repeat(64)),
                    source: InstallSource::Online,
                    target: Some("jre8/8u512".to_string()),
                    verified: Some(true),
                    trust_mode: Some(TrustMode::Pinned),
                    expected_sha256: None,
                    download_url: None,
                },
                now,
            )
            .unwrap();
        manifest.save(&manifest::manifest_path(deps)).unwrap();
        spec
    }

    fn jre_zip() -> Vec<u8> {
        let java = fake_pe(MACHINE_X64);
        let jvm = fake_pe(MACHINE_X64);
        archive::zip_bytes(&[
            ("bin/java.exe", java.as_slice()),
            ("bin/server/jvm.dll", jvm.as_slice()),
        ])
    }

    /// Blocking R73 回归：JRE8 从 `8u512` 升级到 `8u522` 的 latest 安装必须成功，
    /// 而不是报 `LATEST_UP_TO_DATE`。
    #[test]
    fn jre8_latest_upgrade_from_8u512_to_8u522_installs() {
        let root = TempDir::new("latest-jre8-upgrade");
        let deps = root.mkdir("deps");
        let spec = seed_stable_jre8(&deps);
        let zip = jre_zip();
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner =
            MockRunner::version("openjdk version \"1.8.0_522\"\nOpenJDK Runtime Environment\n");
        let mut item = update_item(
            "jre8",
            "8u522",
            "https://example.test/OpenJDK8U-jre.zip",
            Some(&digest),
        );
        item.asset_size = Some(zip.len() as u64);

        let outcome =
            install(&fetcher, &deps, &spec, &item, None, &runner).expect("JRE latest 升级");
        let LatestOutcome::Installed(installed) = outcome else {
            panic!("expected installed");
        };
        assert_eq!(installed.version, "8u522");
        assert_eq!(installed.target_relative, "jre8/8u522");
        assert!(deps.join("jre8/8u522/bin/java.exe").is_file());
        assert!(installed.smoke.passed(), "{}", installed.smoke.summary());
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("jre8").unwrap();
        assert_eq!(record.version.as_deref(), Some("8u522"));
        assert_eq!(record.channel(), InstallChannel::Latest);
        assert_eq!(
            record
                .previous_install()
                .map(|previous| previous.target.as_str()),
            Some("jre8/8u512")
        );
    }

    /// Blocking R73 回归：上游 mpv 升级 libbluray（1.5.2 jar）时，latest 解压/冒烟不得再被
    /// `deps-lock.json` 写死的 1.5.1 jar 名字拦住。
    #[test]
    fn mpv_latest_accepts_new_libbluray_jar_version() {
        let root = TempDir::new("latest-mpv-new-jar");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let mpv_exe = fake_pe(MACHINE_X64);
        let zip = archive::zip_bytes(&[
            ("mpv.exe", mpv_exe.as_slice()),
            ("libbluray-j2se-1.5.2.jar", b"jar".as_slice()),
            ("libbluray-awt-j2se-1.5.2.jar", b"jar".as_slice()),
        ]);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0\nlibbluray 1.5.2\n");
        let item = mpv_item(&zip, Some(&digest));

        let outcome =
            install(&fetcher, &deps, &spec, &item, None, &runner).expect("新版 jar 应通过");
        let LatestOutcome::Installed(installed) = outcome else {
            panic!("expected installed");
        };
        assert!(installed.smoke.passed(), "{}", installed.smoke.summary());
        assert!(
            deps.join("mpv/0.43.0/libbluray-j2se-1.5.2.jar").is_file(),
            "新版本 jar 必须落盘"
        );
    }

    /// Blocking R73 回归：上游 mpv 包不含 BD-J jar 时，latest 安装只应给「缺 jar」警告
    /// （仍可播放），不得在解压阶段硬失败。
    #[test]
    fn mpv_latest_without_bdj_jars_installs_with_warning() {
        let root = TempDir::new("latest-mpv-no-jar");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let mpv_exe = fake_pe(MACHINE_X64);
        let zip = archive::zip_bytes(&[("mpv.exe", mpv_exe.as_slice())]);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0\n");
        let item = mpv_item(&zip, Some(&digest));

        let outcome = install(&fetcher, &deps, &spec, &item, None, &runner).expect("缺 jar 仅警告");
        let LatestOutcome::Installed(installed) = outcome else {
            panic!("expected installed");
        };
        assert!(installed.smoke.passed(), "{}", installed.smoke.summary());
        assert!(
            installed
                .smoke
                .warnings
                .iter()
                .any(|line| line.contains("BD-J")),
            "{:?}",
            installed.smoke.warnings
        );
        assert!(deps.join("mpv/0.43.0/mpv.exe").is_file());
    }

    /// Blocking R73：已装 latest 目录只有新版本 jar 时，重复安装同版本必须 `UpToDate`
    /// （幂等判定不能再用固定 1.5.1 jar 名）。
    #[test]
    fn latest_up_to_date_check_ignores_fixed_bdj_jar_names() {
        let root = TempDir::new("latest-up-to-date-new-jar");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let mpv_exe = fake_pe(MACHINE_X64);
        let zip = archive::zip_bytes(&[
            ("mpv.exe", mpv_exe.as_slice()),
            ("libbluray-j2se-1.5.2.jar", b"jar".as_slice()),
            ("libbluray-awt-j2se-1.5.2.jar", b"jar".as_slice()),
        ]);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0\nlibbluray 1.5.2\n");
        let item = mpv_item(&zip, Some(&digest));
        let _ = install(&fetcher, &deps, &spec, &item, None, &runner).expect("install");

        // 同一版本再次安装：不得重新下载（幂等 UpToDate）。
        let second_fetcher = MockFetcher::new();
        let error = install(&second_fetcher, &deps, &spec, &item, None, &runner).unwrap_err();
        assert!(matches!(error, LatestError::UpToDate { .. }), "{error:?}");
        assert_eq!(second_fetcher.request_count(), 0);
    }

    /// Major R73：固定 staging 路径可能残留上次崩溃的旧 partial；带官方 digest 的下载前
    /// 必须清掉，否则会被当作续传字节（等长坏文件会 0 次请求直接失败）。
    #[test]
    fn official_digest_download_clears_stale_pending_asset() {
        let root = TempDir::new("latest-stale-pending");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        let zip = mpv_zip(true);
        let digest = downloader::sha256_bytes(&zip);
        // 模拟上次崩溃遗留的「等长坏 partial」。
        let pending = pending_dir(&deps, "mpv");
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::write(pending.join("asset.bin"), vec![0xAA_u8; zip.len()]).unwrap();

        let mock = MockFetcher::new();
        mock.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        let mut item = mpv_item(&zip, Some(&digest));
        item.asset_size = Some(zip.len() as u64);
        let outcome =
            install(&mock, &deps, &spec, &item, None, &runner).expect("必须忽略旧 partial");
        let LatestOutcome::Installed(_) = outcome else {
            panic!("expected installed");
        };
        assert_eq!(mock.request_count(), 1, "清掉坏 partial 后应正常请求一次");
        assert!(!pending.exists(), "安装成功后 staging 必须清理");
    }

    fn seed_libmmbd_record(deps: &Path, target: &str) {
        let now = fixed_now();
        let mut manifest = Manifest::load(&manifest::manifest_path(deps)).unwrap();
        manifest
            .record_installed(
                "libmmbd",
                InstalledInfo {
                    version: Some("2.0.0".to_string()),
                    size: Some(4),
                    sha256: Some("d".repeat(64)),
                    source: InstallSource::Makemkv,
                    target: Some(target.to_string()),
                    verified: None,
                    trust_mode: Some(TrustMode::ExternalUnpinned),
                    expected_sha256: None,
                    download_url: None,
                },
                now,
            )
            .unwrap();
        manifest.save(&manifest::manifest_path(deps)).unwrap();
    }

    /// Major R73：latest 安装后必须按「被替换的当前记录 target」失效同目录的 libmmbd
    /// （旧实现只比固定清单 `mpv/0.42.0`，latest→latest 升级会漏掉）。
    #[test]
    fn latest_install_invalidates_shared_libmmbd_at_prior_target() {
        let root = TempDir::new("latest-libmmbd-invalidate");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);
        std::fs::write(deps.join("mpv/0.42.0/libmmbd64.dll"), b"deployed-dll").unwrap();
        seed_libmmbd_record(&deps, "mpv/0.42.0");

        let zip = mpv_zip(true);
        let digest = downloader::sha256_bytes(&zip);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let runner = MockRunner::version("mpv 0.43.0");
        let item = mpv_item(&zip, Some(&digest));
        let _ = install(&fetcher, &deps, &spec, &item, None, &runner).expect("install latest");

        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("libmmbd").unwrap();
        assert_eq!(
            record.state,
            crate::deps::ComponentState::Missing,
            "共用旧 mpv 目录的 libmmbd 必须失效"
        );
        assert!(
            record.error.as_deref().unwrap_or("").contains("mpv/0.42.0"),
            "{:?}",
            record.error
        );
    }

    /// Major R73：latest→latest 升级 + 回滚都必须让「指向被移走目录」的 libmmbd 失效，
    /// 且回滚后 mpv 记录恢复 stable 来源（不能残留 upstream-latest）。
    #[test]
    fn latest_upgrade_and_rollback_invalidate_libmmbd_in_moved_directories() {
        let root = TempDir::new("latest-libmmbd-upgrade-rollback");
        let deps = root.mkdir("deps");
        let spec = seed_stable_mpv(&deps);

        let zip43 = mpv_zip(true);
        let digest43 = downloader::sha256_bytes(&zip43);
        let fetcher43 = MockFetcher::new();
        fetcher43.push_bytes(zip43.clone());
        let runner43 = MockRunner::version("mpv 0.43.0");
        let item43 = mpv_item(&zip43, Some(&digest43));
        let _ = install(&fetcher43, &deps, &spec, &item43, None, &runner43).expect("0.43.0");

        // 用户把 libmmbd 重新部署进了实验目录 0.43.0。
        std::fs::write(deps.join("mpv/0.43.0/libmmbd64.dll"), b"deployed-dll").unwrap();
        seed_libmmbd_record(&deps, "mpv/0.43.0");

        // latest→latest：升级到 0.44.0。
        let zip44 = mpv_zip(true);
        let digest44 = downloader::sha256_bytes(&zip44);
        let fetcher44 = MockFetcher::new();
        fetcher44.push_bytes(zip44.clone());
        let runner44 = MockRunner::version("mpv 0.44.0");
        let mut item44 = update_item(
            "mpv",
            "0.44.0",
            "https://example.test/mpv-v0.44.0-x86_64-w64-mingw32-full.zip",
            Some(&digest44),
        );
        item44.asset_size = Some(zip44.len() as u64);
        let _ = install(&fetcher44, &deps, &spec, &item44, None, &runner44).expect("0.44.0");

        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let mpv_record = manifest.status("mpv").unwrap();
        assert_eq!(mpv_record.version.as_deref(), Some("0.44.0"));
        assert_eq!(
            mpv_record
                .previous_install()
                .map(|previous| previous.target.as_str()),
            Some("mpv/0.42.0"),
            "latest→latest 必须保留最早的 stable 快照"
        );
        assert_eq!(
            manifest.status("libmmbd").unwrap().state,
            crate::deps::ComponentState::Missing,
            "被替换的 0.43.0 目录里的 libmmbd 必须失效"
        );

        // 重新部署到 0.44.0 后回滚：目录被移走 → libmmbd 再次失效。
        std::fs::write(deps.join("mpv/0.44.0/libmmbd64.dll"), b"deployed-dll").unwrap();
        seed_libmmbd_record(&deps, "mpv/0.44.0");
        let rollback = rollback_to_stable(&deps, "mpv").expect("rollback");
        assert_eq!(rollback.version.as_deref(), Some("0.42.0"));

        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let libmmbd = manifest.status("libmmbd").unwrap();
        assert_eq!(
            libmmbd.state,
            crate::deps::ComponentState::Missing,
            "回滚移走实验目录后 libmmbd 必须失效"
        );
        assert!(
            libmmbd.error.as_deref().unwrap_or("").contains("回滚"),
            "{:?}",
            libmmbd.error
        );
        let mpv_record = manifest.status("mpv").unwrap();
        assert_eq!(
            mpv_record.source,
            Some(InstallSource::Online),
            "回滚必须恢复 stable 来源"
        );
        assert_eq!(mpv_record.channel(), InstallChannel::Stable);
    }
}
