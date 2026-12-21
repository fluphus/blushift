//! 依赖安装器（R34「傻瓜化」编排层）。
//!
//! 把下载器/解压器/清单串成一条可重入、可回滚的流水线：
//!
//! ```text
//! [在线] 下载原包 → SHA256/大小校验 ─┐
//! [离线] 用户原包 → SHA256/大小校验 ─┼→ 解压到 staging → 必需文件检查 → 原子安装 → 写 manifest
//!                                    ┘
//! ```
//!
//! 关键保证：
//! - 只安装 [`crate::deps::manifest`] 里的**固定版本**组件；不接受运行时任意 URL；
//! - 所有写操作先落在 `<deps>/.staging/` 下，成功后才 `rename` 到目标目录（失败回滚）；
//! - 失败不污染已安装目标；`manifest.json` 记录失败原因，便于 UI 显示与重试；
//! - **清单读-改-写加路径级互斥锁**（R40 Blocking）：并发安装不会互相覆盖记录，`Io`/未知
//!   schema 不会被当成损坏清单清空；只有 JSON 损坏才备份自愈；
//! - `force` 重装失败但旧安装完好时，清单保持 `Installed` 并只把原因写进 `error`（不降级可用性）；
//! - 整体替换共享目录（如 mpv 重装）后，把同目录里**文件已不存在**的其它组件重置为 `Missing`，
//!   保证清单与磁盘一致（LibMMBD 不会被假装成仍已安装）；
//! - 幂等：manifest 已记录且目标目录/必需文件完好时不再联网（`force` 可强制重装）；
//! - 事件回调（[`InstallEvent`]）可接 UI 进度条，也可用 [`channel_sink`] 转 `mpsc` 通道。
//!
//! LibMMBD 不下载、不重分发：从用户已安装的 MakeMKV 目录**复制** `libmmbd64.dll` 到 mpv 目录，
//! 替换前把旧文件备份为 `libmmbd64.dll.bak`，并把 MakeMKV 版本记入 manifest。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::SystemTime;

use crate::deps::CancelToken;
use crate::deps::ComponentState;
use crate::deps::archive::{self, ArchiveError};
use crate::deps::downloader::{
    self, DownloadError, DownloadOptions, FallbackDownloadReport, HttpFetcher, MirrorFallback,
    sha256_file,
};
use crate::deps::libmmbd::{self, DeployError, DeployOutcome};
use crate::deps::manifest::{
    self, Acquisition, ComponentSpec, InstallRecord, InstallSource, InstalledInfo, Manifest,
    ManifestError, TrustMode, unique_suffix,
};
use crate::deps::pe;

/// staging 根目录名（位于 deps 根下；与最终安装目录同卷，保证 rename 是原子的）。
pub const STAGING_DIR_NAME: &str = ".staging";
/// 安装时随包写入的合规 NOTICE 文件名（组件目录根部；GPL 分发义务与源码获取方式）。
pub const NOTICE_FILE_NAME: &str = "THIRD-PARTY-NOTICE.txt";
/// LibMMBD 旧版本备份文件名（固定名，避免每次部署都堆积新备份）。
pub const LIBMMBD_BACKUP_NAME: &str = "libmmbd64.dll.bak";

/// LibMMBD 替换失败时的用户提示（约定）：Windows 上被 mpv.exe 占用的 DLL 无法改名/覆盖，
/// 唯一可靠解法是先退出 mpv。所有 libmmbd 替换失败消息都必须带这句。
pub const LIBMMBD_MPV_RUNNING_HINT: &str =
    "若 mpv 正在运行，请先完全退出 mpv（含托盘/后台进程）后重试";

/// 安装进度事件（UI/日志消费；纯数据，可直接 serde 序列化后双击场景）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallEvent {
    /// 开始处理某组件。
    Started {
        /// 组件 id。
        id: String,
        /// 目标版本（无版本概念为 `None`）。
        version: Option<String>,
    },
    /// 已安装且完好，本次跳过。
    UpToDate {
        /// 组件 id。
        id: String,
        /// 已安装版本。
        version: Option<String>,
    },
    /// 下载进度（字节；`total` 未知时为 `None`）。
    Downloading {
        /// 组件 id。
        id: String,
        /// 已下载字节数。
        downloaded: u64,
        /// 总字节数（未知为 `None`）。
        total: Option<u64>,
    },
    /// 校验中（SHA256/大小）。
    Verifying {
        /// 组件 id。
        id: String,
    },
    /// 解压中。
    Extracting {
        /// 组件 id。
        id: String,
    },
    /// 原子安装中（staging → 目标）。
    Installing {
        /// 组件 id。
        id: String,
        /// 最终目标目录。
        target: PathBuf,
    },
    /// 安装成功。
    Installed {
        /// 组件 id。
        id: String,
        /// 已安装版本。
        version: Option<String>,
        /// 安装后占用字节数。
        bytes: u64,
        /// 资产 SHA256（离线/在线一致）。
        sha256: Option<String>,
        /// 是否本来就已经安装好（幂等跳过）。
        already_installed: bool,
    },
    /// 主源失败、自动切换下一个镜像（R67 多源 fallback；UI 可提示「正在切换镜像…」）。
    MirrorFallback {
        /// 组件 id。
        id: String,
        /// 失败的地址。
        failed_url: String,
        /// 即将尝试的地址。
        next_url: String,
        /// 失败原因（中文，含结构化类型）。
        reason: String,
        /// 结构化错误类型（`errorKind`）。
        error_kind: String,
    },
    /// 失败（中文原因 + 结构化诊断）。
    Failed {
        /// 组件 id。
        id: String,
        /// 错误描述。
        error: String,
        /// 结构化错误类型（`errorKind`；非下载类错误可能为 `None`）。
        error_kind: Option<String>,
        /// 实际尝试过的下载地址数（离线安装为 0）。
        mirror_attempts: u32,
    },
}

impl InstallEvent {
    /// 事件关联的组件 id。
    pub fn id(&self) -> &str {
        match self {
            Self::Started { id, .. }
            | Self::UpToDate { id, .. }
            | Self::Downloading { id, .. }
            | Self::Verifying { id }
            | Self::Extracting { id }
            | Self::Installing { id, .. }
            | Self::Installed { id, .. }
            | Self::MirrorFallback { id, .. }
            | Self::Failed { id, .. } => id,
        }
    }
}

/// 把事件转发到 `mpsc` 通道的 sink（命令层可把它交给前端事件泵）。
pub fn channel_sink(sender: mpsc::Sender<InstallEvent>) -> impl FnMut(InstallEvent) {
    move |event| {
        // 接收端关闭说明 UI 已退出/取消：丢弃事件即可，安装流程继续完成（避免半安装）。
        let _ = sender.send(event);
    }
}

/// 安装来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentSource<'a> {
    /// 在线下载（按固定清单 URL，多源 fallback）。
    Online,
    /// 用户提供的离线包（仍然强制 size/SHA256 校验）。
    Offline(&'a Path),
    /// **受控覆盖**（R67）：仅本地离线文件、用户二次确认后，允许哈希与固定清单不一致。
    ///
    /// `override_sha256` 是前端展示给用户确认的「实际文件哈希」；安装器会重新计算实际哈希
    /// 并与其比对（防前端误传/文件在确认后被替换）。绝不用于在线下载。
    OfflineOverride {
        /// 用户选择的本机文件。
        path: &'a Path,
        /// 前端确认过的实际 SHA256（安装器二次核对）。
        override_sha256: &'a str,
    },
}

impl ComponentSource<'_> {
    /// 持久化到 manifest 的来源。
    pub const fn install_source(&self) -> InstallSource {
        match self {
            Self::Online => InstallSource::Online,
            Self::Offline(_) | Self::OfflineOverride { .. } => InstallSource::Offline,
        }
    }

    /// 日志用标签。
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Online => "在线下载",
            Self::Offline(_) => "离线导入",
            Self::OfflineOverride { .. } => "离线导入（未校验自定义文件）",
        }
    }

    /// 是否用户显式覆盖了固定 SHA256（受控逃生舱，仅离线路径）。
    pub const fn is_override(&self) -> bool {
        matches!(self, Self::OfflineOverride { .. })
    }
}

/// 安装器配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerOptions {
    /// 下载行为（重试/缓冲/续传）。
    pub download: DownloadOptions,
    /// 即使 manifest 记录已安装也强制重装（修复损坏/升级）。
    pub force: bool,
    /// manifest 路径覆盖（测试用；默认 `<deps 根>/manifest.json`）。
    pub manifest_path: Option<PathBuf>,
}

impl Default for InstallerOptions {
    fn default() -> Self {
        Self {
            download: DownloadOptions::default(),
            force: false,
            manifest_path: None,
        }
    }
}

/// 一次成功安装的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledComponent {
    pub binary_sha256: Option<String>,
    /// 组件 id。
    pub id: String,
    /// 安装版本。
    pub version: Option<String>,
    /// 最终安装目录（绝对/相对由调用方传入的 deps 根决定）。
    pub target: PathBuf,
    /// 安装目录占用字节数。
    pub bytes: u64,
    /// 资产 SHA256（下载或导入的原始文件哈希）。
    pub sha256: Option<String>,
    /// 是否为幂等跳过（没有真正写盘）。
    pub already_installed: bool,
    /// 实际命中的下载地址（离线导入为 `None`；多源 fallback 后为成功那个 URL）。
    pub used_url: Option<String>,
    /// 切源次数（多源 fallback 失败过的地址数；离线为 0）。
    pub mirror_attempts: u32,
    /// 字节是否通过固定 SHA256 校验（用户覆盖为 `false`）。
    pub verified: bool,
    /// 可信模式。
    pub trust_mode: TrustMode,
}

/// 安装错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// 当前组件或安装来源不支持通用安装流程。
    UnsupportedComponent { id: String, reason: String },
    /// 固定清单缺少 size/SHA256（安全约束：不允许无校验安装）。
    MissingChecksum { id: String },
    /// 可安装组件在 `deps-lock.json` 里没有可用下载地址。
    MissingDownloadUrl { id: String },
    /// 下载失败（含校验失败）。
    Download(DownloadError),
    /// 安装包或解包后的文件校验失败。
    Verify(DownloadError),
    /// 受控覆盖时前端确认的哈希与本机文件实际哈希不一致（文件被替换/前端误传）。
    OverrideMismatch { expected: String, actual: String },
    /// 解压/原子安装失败。
    Archive(ArchiveError),
    /// 清单读写/状态机失败。
    Manifest(ManifestError),
    /// 解压后缺少必需文件（已在 staging 内，不会污染目标）。
    MissingRequiredFiles { id: String, missing: Vec<String> },
    /// 解压/落盘后的可执行文件不是 x64 PE（32 位/损坏；受控覆盖的底线检查）。
    InvalidPeArchitecture {
        file: String,
        found: Option<pe::PeArch>,
    },
    /// LibMMBD 部署失败。
    Deployment(DeployError),
    /// 用户请求取消（协作式取消；staging/下载临时文件已清理，已安装版本不受影响）。
    Cancelled,
    /// 其它本地 IO。
    Io { path: PathBuf, message: String },
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedComponent { id, reason } => {
                write!(formatter, "组件 {id} 不能自动安装：{reason}")
            }
            Self::MissingChecksum { id } => write!(
                formatter,
                "组件 {id} 的固定清单缺少大小/SHA256 校验信息，拒绝安装（安全约束）"
            ),
            Self::MissingDownloadUrl { id } => write!(
                formatter,
                "组件 {id} 在 deps-lock.json 中没有可用下载地址（upstream/mirror 均为空或未启用）"
            ),
            Self::Download(error) => write!(formatter, "下载失败：{error}"),
            Self::Verify(error) => write!(formatter, "安装包或文件校验失败：{error}"),
            Self::OverrideMismatch { expected, actual } => write!(
                formatter,
                "自定义文件的 SHA256 与确认值不一致（确认值 {expected}，当前实际 {actual}）：\
                 文件可能已被替换，请重新选择/重新确认"
            ),
            Self::Archive(error) => write!(formatter, "解压/安装失败：{error}"),
            Self::Manifest(error) => write!(formatter, "依赖清单写入失败：{error}"),
            Self::MissingRequiredFiles { id, missing } => write!(
                formatter,
                "组件 {id} 解压后缺少必需文件（{}），已放弃安装",
                missing.join(", ")
            ),
            Self::InvalidPeArchitecture { file, found } => write!(
                formatter,
                "文件 {file} 不是 x64 PE（实际：{}）：32 位/损坏二进制无法与 64 位 mpv 配合",
                found.map(pe::PeArch::label).unwrap_or("无法解析")
            ),
            Self::Deployment(error) => write!(formatter, "LibMMBD 部署失败：{error}"),
            // 稳定错误码写进 Display：命令层 reject / `InstallEvent::Failed` / manifest `error`
            // 三条通道都带 `[INSTALL_CANCELLED]`，用户与日志看到的是同一个码与说明。
            Self::Cancelled => write!(
                formatter,
                "[INSTALL_CANCELLED] 安装已取消（用户请求中断；未完成的临时文件已清理，\
                 已安装版本未受影响）"
            ),
            Self::Io { path, message } => {
                write!(formatter, "安装 IO 失败（{}）：{message}", path.display())
            }
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Download(error) | Self::Verify(error) => Some(error),
            Self::Archive(error) => Some(error),
            Self::Manifest(error) => Some(error),
            Self::Deployment(error) => Some(error),
            Self::UnsupportedComponent { .. }
            | Self::MissingChecksum { .. }
            | Self::MissingDownloadUrl { .. }
            | Self::OverrideMismatch { .. }
            | Self::MissingRequiredFiles { .. }
            | Self::InvalidPeArchitecture { .. }
            | Self::Cancelled
            | Self::Io { .. } => None,
        }
    }
}

impl InstallError {
    /// 结构化错误类型（前端 `errorKind`；无对应分类返回 `None`，前端按 `[CODE]` 兜底）。
    pub fn error_kind(&self) -> Option<&'static str> {
        match self {
            Self::Download(error) | Self::Verify(error) => Some(error.error_kind()),
            Self::OverrideMismatch { .. } => Some("checksum_mismatch"),
            Self::Archive(_) => Some("archive_unsafe"),
            Self::MissingRequiredFiles { .. } => Some("missing_required_files"),
            Self::InvalidPeArchitecture { .. } => Some("html_or_invalid_format"),
            Self::MissingDownloadUrl { .. } => Some("link_unavailable"),
            Self::Cancelled => Some("cancelled"),
            Self::UnsupportedComponent { .. }
            | Self::MissingChecksum { .. }
            | Self::Manifest(_)
            | Self::Deployment(_)
            | Self::Io { .. } => None,
        }
    }

    /// 实际失败的下载地址数（多源 fallback 的诊断字段；非下载错误为 0）。
    pub fn mirror_attempts(&self) -> u32 {
        match self {
            Self::Download(DownloadError::AllMirrorsFailed { attempts }) => attempts.len() as u32,
            Self::Download(_) => 1,
            _ => 0,
        }
    }

    /// 是否为用户取消（调用方据此区分「失败」与「取消」的状态/文案）。
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
            || matches!(self, Self::Download(DownloadError::Cancelled))
            || matches!(self, Self::Archive(ArchiveError::Cancelled))
    }
}

/// 依赖安装器（持有 HTTP 传输层 + deps 根目录）。
pub struct Installer<'a> {
    fetcher: &'a dyn HttpFetcher,
    deps_root: PathBuf,
    options: InstallerOptions,
    /// 协作式取消令牌（生产命令层注入；`None` = 不可取消，用于历史单测/只读工具）。
    cancel: Option<Arc<CancelToken>>,
}

impl<'a> Installer<'a> {
    /// 默认选项构造。
    pub fn new(fetcher: &'a dyn HttpFetcher, deps_root: impl Into<PathBuf>) -> Self {
        Self::with_options(fetcher, deps_root, InstallerOptions::default())
    }

    /// 自定义选项构造。
    pub fn with_options(
        fetcher: &'a dyn HttpFetcher,
        deps_root: impl Into<PathBuf>,
        options: InstallerOptions,
    ) -> Self {
        Self {
            fetcher,
            deps_root: deps_root.into(),
            options,
            cancel: None,
        }
    }

    /// 注入协作式取消令牌（命令层为每个安装任务创建；下载/解压/原子 rename 前检查）。
    pub fn with_cancel(mut self, cancel: Arc<CancelToken>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// 是否已请求取消。
    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
    }

    /// 依赖根目录（如 `%LOCALAPPDATA%\Blushift\deps`）。
    pub fn deps_root(&self) -> &Path {
        &self.deps_root
    }

    /// manifest 路径。
    pub fn manifest_path(&self) -> PathBuf {
        self.options
            .manifest_path
            .clone()
            .unwrap_or_else(|| manifest::manifest_path(&self.deps_root))
    }

    /// staging 根目录。
    pub fn staging_root(&self) -> PathBuf {
        self.deps_root.join(STAGING_DIR_NAME)
    }

    /// 尚未安装/需要更新的固定版本可安装组件（UI「一键安装」列表）。
    ///
    /// MKVToolNix 仅由用户按需安装，不加入一键安装列表。
    pub fn pending_components(&self) -> Vec<ComponentSpec> {
        manifest::all_components()
            .into_iter()
            .filter(|spec| spec.id != manifest::MKVTOOLNIX_ID)
            .filter(|spec| spec.is_installer_supported() && self.up_to_date_record(spec).is_none())
            .collect()
    }

    /// 在线安装一个固定版本组件（下载→校验→解压→原子安装→写 manifest）。
    pub fn install(
        &self,
        spec: &ComponentSpec,
        source: ComponentSource<'_>,
        progress: &mut dyn FnMut(InstallEvent),
    ) -> Result<InstalledComponent, InstallError> {
        let id = spec.id.clone();
        let version = spec.version.clone();
        progress(InstallEvent::Started {
            id: id.clone(),
            version: version.clone(),
        });

        // 约束 1：固定工具只接受官方包，拒绝离线覆盖。
        let is_mkvtoolnix = spec.id == manifest::MKVTOOLNIX_ID;
        if (is_mkvtoolnix || manifest::ps_binary(&spec.id).is_some()) && source.is_override() {
            return fail_install(
                progress,
                id.clone(),
                InstallError::UnsupportedComponent {
                    id,
                    reason: "托管工具只接受与当前平台锁定摘要一致的完整官方包".into(),
                },
            );
        }
        if !spec.is_installer_supported() {
            let error = InstallError::UnsupportedComponent {
                id: id.clone(),
                reason: format!(
                    "获取方式为 {}（libmmbd 用 deploy_libmmbd、jar 随 mpv 解压、KEYDB 走更新流程）",
                    spec.acquisition.as_str()
                ),
            };
            return fail_install(progress, id, error);
        }
        // 约束 2：固定版本资产必须带 size + SHA256（不允许「无校验安装」）。
        // 受控覆盖也只跳过**哈希比对**，固定清单仍必须存在（用于审计 `expectedSha256`）。
        if !spec.has_checksum() {
            let error = InstallError::MissingChecksum { id: id.clone() };
            return fail_install(progress, id, error);
        }

        // 重装前记录「已安装且完好」的旧状态：若本次在触碰目标目录前失败，必须恢复 Installed，
        // 不能把磁盘上仍然完好的组件在清单里降级成 Failed（R40 Major）。
        let prior_installed = self.up_to_date_record(spec);

        // 幂等：manifest 记录已安装 + 目标目录/必需文件完好 → 不联网。
        if !self.options.force
            && let Some(record) = prior_installed.clone()
        {
            progress(InstallEvent::UpToDate {
                id: id.clone(),
                version: record.version.clone(),
            });
            let target = spec.target_dir(&self.deps_root);
            let bytes = record.size.unwrap_or(0);
            // 终态事件也发一次（`already_installed = true`），保证消费者总以 Installed 收尾。
            progress(InstallEvent::Installed {
                id: id.clone(),
                version: record.version.clone(),
                bytes,
                sha256: record.sha256.clone(),
                already_installed: true,
            });
            return Ok(InstalledComponent {
                binary_sha256: None,
                id,
                version: record.version,
                target,
                bytes,
                sha256: record.sha256.clone(),
                already_installed: true,
                used_url: record.download_url.clone(),
                mirror_attempts: 0,
                // 旧清单没有 R67 字段时按「固定哈希安装」理解（R67 之前全部安装都强制哈希）。
                verified: record.verified.unwrap_or(true),
                trust_mode: record.trust_mode.unwrap_or(TrustMode::Pinned),
            });
        }

        let target_dir = spec.target_dir(&self.deps_root);
        let staging_root = self.staging_root();
        if let Err(error) =
            fs::create_dir_all(&staging_root).and_then(|_| archive::check_directory(&staging_root))
        {
            let error = InstallError::Io {
                path: staging_root.clone(),
                message: error.to_string(),
            };
            return fail_install(progress, id, error);
        }
        let safe_id = sanitize_for_filename(&id);
        let suffix = unique_suffix();
        let staging_dir = staging_root.join(format!("{safe_id}-install-{suffix}"));
        // 解包格式由锁定组件和平台决定，不信任用户选择的离线文件扩展名。
        let is_direct_download = matches!(spec.acquisition, Acquisition::Download { .. });
        let download_path = staging_root.join(format!(
            "{safe_id}-{suffix}{}",
            if is_direct_download {
                ".download"
            } else if is_mkvtoolnix {
                if cfg!(windows) { ".7z" } else { ".AppImage" }
            } else {
                ".zip"
            }
        ));

        // 崩溃恢复：先落一个中间态，应用被杀时下次启动可识别（manifest 失败不阻塞安装）。
        self.persist_transition(&id, ComponentState::Downloading);

        let result = (|| -> Result<InstalledComponent, InstallError> {
            // 0. 取消检查点（令牌可能在 Started 事件之后才被设置）：此时还没有任何下载/解压写入。
            if self.is_cancelled() {
                return Err(InstallError::Cancelled);
            }
            // 1. 取得资产：
            //    - 在线：按 deps-lock.json 的多源列表 fallback（403/404/410/哈希不符/text/html 都切源）；
            //    - 离线：强制 size/SHA256 与固定清单一致；
            //    - 受控覆盖（仅离线）：跳过哈希比对，但重新计算实际哈希并与用户确认值二次核对。
            let mut used_url: Option<String> = None;
            let mut mirror_attempts = 0u32;
            let mut verified = true;
            let trust_mode: TrustMode;
            let asset_sha256: String = match source {
                ComponentSource::Online => {
                    let urls = spec.download_urls();
                    if urls.is_empty() {
                        return Err(InstallError::MissingDownloadUrl { id: id.clone() });
                    }
                    // `download_with_fallbacks` 需要同时接收「进度」与「切源」两个回调；
                    // 两者都要复用同一个 `progress` 事件 sink，这里用 `RefCell` 共享可变借用
                    //（两个回调在下载器内不会嵌套调用，运行期 borrow 冲突不可能发生）。
                    let progress_cell = std::cell::RefCell::new(&mut *progress);
                    let mut on_progress = |downloaded: u64, total: Option<u64>| {
                        (*progress_cell.borrow_mut())(InstallEvent::Downloading {
                            id: id.clone(),
                            downloaded,
                            total,
                        });
                    };
                    let mut on_fallback = |fallback: MirrorFallback<'_>| {
                        (*progress_cell.borrow_mut())(InstallEvent::MirrorFallback {
                            id: id.clone(),
                            failed_url: fallback.failed_url.to_string(),
                            next_url: fallback.next_url.to_string(),
                            reason: fallback.error.to_string(),
                            error_kind: fallback.error.error_kind().to_string(),
                        });
                    };
                    let FallbackDownloadReport {
                        report,
                        used_url: hit,
                        failed_attempts,
                    } = downloader::download_with_fallbacks_cancel(
                        self.fetcher,
                        &urls,
                        spec.size,
                        spec.sha256.as_deref(),
                        &download_path,
                        &self.options.download,
                        self.cancel.as_deref(),
                        &mut on_progress,
                        &mut on_fallback,
                    )
                    .map_err(map_download_error)?;
                    // 下载完成 → 落盘「校验中」中间态：崩溃恢复能区分「下载了一半」与「下载完但没装完」。
                    if self.is_cancelled() {
                        return Err(InstallError::Cancelled);
                    }
                    self.persist_transition(&id, ComponentState::Verifying);
                    progress(InstallEvent::Verifying { id: id.clone() });
                    used_url = Some(hit);
                    mirror_attempts = failed_attempts.len() as u32;
                    trust_mode = TrustMode::Pinned;
                    report.sha256
                }
                ComponentSource::Offline(asset_path) => {
                    // 离线分支同样先持久化 Verifying（状态机 Missing→Downloading 已在入口落盘）。
                    if self.is_cancelled() {
                        return Err(InstallError::Cancelled);
                    }
                    self.persist_transition(&id, ComponentState::Verifying);
                    progress(InstallEvent::Verifying { id: id.clone() });
                    let verification =
                        downloader::verify_file(asset_path, spec.size, spec.sha256.as_deref())
                            .map_err(InstallError::Verify)?;
                    if self.is_cancelled() {
                        return Err(InstallError::Cancelled);
                    }
                    trust_mode = TrustMode::Pinned;
                    verification.sha256
                }
                ComponentSource::OfflineOverride {
                    path: asset_path,
                    override_sha256,
                } => {
                    if self.is_cancelled() {
                        return Err(InstallError::Cancelled);
                    }
                    self.persist_transition(&id, ComponentState::Verifying);
                    progress(InstallEvent::Verifying { id: id.clone() });
                    let verification = downloader::verify_file(asset_path, None, None)
                        .map_err(InstallError::Verify)?;
                    if self.is_cancelled() {
                        return Err(InstallError::Cancelled);
                    }
                    let confirmed = override_sha256.trim().to_ascii_lowercase();
                    if !manifest::is_sha256_hex(&confirmed) {
                        return Err(InstallError::OverrideMismatch {
                            expected: override_sha256.trim().to_string(),
                            actual: verification.sha256,
                        });
                    }
                    // 后端二次核对：用户确认的哈希必须等于当前文件实际哈希（防确认后被替换）。
                    if confirmed != verification.sha256 {
                        return Err(InstallError::OverrideMismatch {
                            expected: confirmed,
                            actual: verification.sha256,
                        });
                    }
                    verified = false;
                    trust_mode = TrustMode::UserOverride;
                    verification.sha256
                }
            };
            let asset_path: &Path = match source {
                ComponentSource::Online => &download_path,
                ComponentSource::Offline(path) | ComponentSource::OfflineOverride { path, .. } => {
                    path
                }
            };
            let expected_pin_sha256 = spec.sha256.clone();

            // 2. 准备 staging：按白名单解压，或单文件 exe 直接落位（失败只会留下 staging，
            //    绝不会碰目标目录）。
            if self.is_cancelled() {
                return Err(InstallError::Cancelled);
            }
            archive::fresh_directory(&staging_dir).map_err(InstallError::Archive)?;
            if is_direct_download {
                let file_name = spec.acquisition.download_file_name().ok_or_else(|| {
                    InstallError::UnsupportedComponent {
                        id: id.clone(),
                        reason: "单文件下载缺少安装文件名".to_string(),
                    }
                })?;
                // 文件名按安全相对路径校验（防清单里写出 `..\\`/绝对路径）。
                let relative =
                    archive::safe_relative_path(file_name).map_err(InstallError::Archive)?;
                let destination = staging_dir.join(&relative);
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|error| InstallError::Io {
                        path: parent.to_path_buf(),
                        message: error.to_string(),
                    })?;
                }
                match source {
                    ComponentSource::Online => {
                        // 同一 staging 根内 rename（不产生第二份 8MB 拷贝）。
                        fs::rename(&download_path, &destination).map_err(|error| {
                            InstallError::Io {
                                path: destination.clone(),
                                message: error.to_string(),
                            }
                        })?;
                    }
                    ComponentSource::Offline(_) | ComponentSource::OfflineOverride { .. } => {
                        // 用户的离线文件只读不移动；复制后校验落盘副本与源哈希一致。
                        fs::copy(asset_path, &destination).map_err(|error| InstallError::Io {
                            path: destination.clone(),
                            message: error.to_string(),
                        })?;
                        downloader::verify_file(&destination, None, Some(&asset_sha256))
                            .map_err(InstallError::Verify)?;
                    }
                }
            } else {
                progress(InstallEvent::Extracting { id: id.clone() });
                archive::extract_component(spec, asset_path, &staging_dir, self.cancel.as_deref())
                    .map_err(map_archive_error)?;
            }

            // 解压完成后的取消检查点：还没碰目标目录，取消只会留下（即将清理的）staging。
            if self.is_cancelled() {
                return Err(InstallError::Cancelled);
            }

            // 3. 必需文件齐全才允许落盘（避免「装了个空目录」）。
            //    真实发行包常见「单层包装目录」（Temurin JRE zip → jdk8u512-b09-jre/），
            //    此时先上提一层再检查，避免把正确资产误判为缺失。
            let mut missing = archive::missing_required_files(&staging_dir, &spec.required_files);
            if !missing.is_empty()
                && !is_direct_download
                && !is_mkvtoolnix
                && archive::flatten_single_root(&staging_dir).map_err(InstallError::Archive)?
            {
                missing = archive::missing_required_files(&staging_dir, &spec.required_files);
            }
            if !missing.is_empty() {
                return Err(InstallError::MissingRequiredFiles {
                    id: id.clone(),
                    missing,
                });
            }

            // 3b. 托管工具必须逐个校验落盘文件。单个 binary_sha256 仅用于 redumper 的授权。
            if is_mkvtoolnix {
                super::mkvtoolnix::verify(&staging_dir, spec).map_err(InstallError::Verify)?;
            }
            let binary_sha256 = if manifest::ps_binary(&spec.id).is_some() {
                #[cfg(target_os = "linux")]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let path = staging_dir.join(manifest::ps_binary(&spec.id).unwrap());
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(
                        |error| InstallError::Io {
                            path,
                            message: error.to_string(),
                        },
                    )?;
                }
                Some(super::playstation::verify(&staging_dir, spec).map_err(InstallError::Verify)?)
            } else {
                None
            };
            if source.is_override() {
                ensure_required_pe_is_x64(&staging_dir, spec)?;
            }

            // 4. 合规 NOTICE：许可证、资产来源/哈希、对应源码地址（GPL 分发义务）随包落盘。
            if self.is_cancelled() {
                return Err(InstallError::Cancelled);
            }
            write_compliance_notice(
                &staging_dir,
                spec,
                &asset_sha256,
                source.install_source(),
                verified,
                trust_mode,
                used_url.as_deref().or_else(|| spec.primary_url()),
            )
            .map_err(|error| InstallError::Io {
                path: staging_dir.join(NOTICE_FILE_NAME),
                message: error.to_string(),
            })?;

            // 5. staging → 目标目录（备份/回滚在 archive::install_dir 内）。
            //    取消检查在 install_dir_cancellable 内做「rename 前最后一次」；一旦 rename 成功
            //    安装即视为完成（不会再把已就位的新版本删掉），随后的取消请求按「任务已结束」处理。
            progress(InstallEvent::Installing {
                id: id.clone(),
                target: target_dir.clone(),
            });
            if is_mkvtoolnix
                && let Some(parent) = target_dir.parent()
                && let Err(error) = archive::check_directory(parent)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(InstallError::Archive(ArchiveError::io(parent, &error)));
            }
            archive::install_dir_cancellable(&staging_dir, &target_dir, self.cancel.as_deref())
                .map_err(map_archive_error)?;

            // 6. 写 manifest（状态机 Downloading → Verifying → Installed），并记录随包许可证文件。
            let bytes = archive::directory_size_bytes(&target_dir);
            self.record_installed(
                spec,
                source.install_source(),
                &asset_sha256,
                bytes,
                verified,
                trust_mode,
                expected_pin_sha256,
                used_url.clone(),
            )?;
            self.record_license_metadata(
                &spec.id,
                &spec.license,
                collect_license_files(&target_dir),
            );

            Ok(InstalledComponent {
                binary_sha256,
                id: id.clone(),
                version: version.clone(),
                target: target_dir.clone(),
                bytes,
                sha256: Some(asset_sha256),
                already_installed: false,
                used_url,
                mirror_attempts,
                verified,
                trust_mode,
            })
        })();

        // 6. 清理：staging 目录/下载 zip 不留在 deps 根下（失败也清理，partial 仅用于本次重试）。
        let _ = archive::remove_path_if_exists(&staging_dir);
        let _ = archive::remove_path_if_exists(&download_path);

        match result {
            Ok(installed) => {
                progress(InstallEvent::Installed {
                    id: id.clone(),
                    version: installed.version.clone(),
                    bytes: installed.bytes,
                    sha256: installed.sha256.clone(),
                    already_installed: installed.already_installed,
                });
                Ok(installed)
            }
            Err(error) => {
                if let Some(prior) = prior_installed
                    .as_ref()
                    .filter(|_| self.target_still_intact(spec))
                {
                    // 旧安装完好（失败发生在替换目标目录之前/替换已回滚）：恢复 Installed 并保留说明，
                    // 而不是把组件降级成 Failed（否则 pending_components/UI 误判「不可用」）。
                    self.preserve_prior_install(&id, prior, &error);
                } else if error.is_cancelled() {
                    // 用户取消不是安装失败：清理状态机到「未安装」并保留取消说明（不伪造失败/成功）。
                    self.record_cancelled(&id, &error);
                } else {
                    // 失败原因写入 manifest（best effort）；状态机允许 * → Failed。
                    self.record_failure(&id, &error);
                }
                let error_kind = error.error_kind().map(str::to_string);
                let mirror_attempts = error.mirror_attempts();
                progress(InstallEvent::Failed {
                    id,
                    error: error.to_string(),
                    error_kind,
                    mirror_attempts,
                });
                Err(error)
            }
        }
    }

    /// 任务契约命名：在线/离线统一安装入口（等价于 [`Installer::install`]）。
    pub fn install_component(
        &self,
        spec: &ComponentSpec,
        source: ComponentSource<'_>,
        progress: &mut dyn FnMut(InstallEvent),
    ) -> Result<InstalledComponent, InstallError> {
        self.install(spec, source, progress)
    }

    /// 离线导入：用户提供与固定版本一致的原始文件（仍强制 size/SHA256 校验）。
    pub fn install_offline(
        &self,
        spec: &ComponentSpec,
        zip_path: &Path,
        progress: &mut dyn FnMut(InstallEvent),
    ) -> Result<InstalledComponent, InstallError> {
        self.install(spec, ComponentSource::Offline(zip_path), progress)
    }

    /// **受控覆盖**（R67）：仅本地离线文件、用户二次确认后，允许哈希与固定清单不一致。
    ///
    /// 绝不用于在线下载；`override_sha256` 必须等于安装器重新计算的实际哈希。
    pub fn install_offline_override(
        &self,
        spec: &ComponentSpec,
        path: &Path,
        override_sha256: &str,
        progress: &mut dyn FnMut(InstallEvent),
    ) -> Result<InstalledComponent, InstallError> {
        self.install(
            spec,
            ComponentSource::OfflineOverride {
                path,
                override_sha256,
            },
            progress,
        )
    }

    /// 部署 LibMMBD 并写入 manifest（记录 MakeMKV 版本 + DLL SHA256/大小）。
    ///
    /// R72：文件层面（门禁/复制/备份/校验）由 [`deploy_libmmbd_versioned_report`] 完成
    /// （**首步**调用 [`libmmbd::inspect_source_dll`] 只读结构预检）；这里只负责编排、日志与清单记录。
    pub fn deploy_libmmbd(
        &self,
        mpv_dir: &Path,
        makemkv_dir: &Path,
        makemkv_version: Option<&str>,
        progress: &mut dyn FnMut(InstallEvent),
    ) -> Result<DeployOutcome, InstallError> {
        let id = libmmbd::ID.to_string();
        progress(InstallEvent::Started {
            id: id.clone(),
            version: makemkv_version.map(str::to_string),
        });

        // R72：走带门禁的 report 入口（首步只读预检源 DLL）；清单记录逻辑保持不变。
        let outcome = match deploy_libmmbd_versioned_report(mpv_dir, makemkv_dir, makemkv_version) {
            Ok(report) => {
                let libmmbd::DeployReport { outcome, source } = report;
                // manifest 没有「导出摘要」字段（R72 不强行改 schema）：把门禁通过后的源 DLL
                // 结构摘要（size/SHA256/架构/命名导出数/核心符号）写入部署日志；
                // size/SHA256 仍按原逻辑（outcome.bytes/sha256）写入 manifest。
                eprintln!(
                    "[deps][libmmbd] 部署门禁通过：{}；目标 {}（{}）",
                    source.summary_zh(),
                    outcome.plan.target.display(),
                    if outcome.already_in_place {
                        "已在位，幂等跳过"
                    } else {
                        "已复制并原子替换"
                    }
                );
                outcome
            }
            Err(error) => {
                let error = InstallError::Deployment(error);
                // Major R73：部署失败发生在「源 DLL 门禁/替换目标」之前或原子替换已回滚时，
                // 磁盘上原有 `libmmbd64.dll` 仍然可用（mpv 运行占用/源门禁失败都属此类）。
                // 不能因为一次重部署失败把清单从 Installed 降级为 Failed（违背 install 的保护）。
                if self.deployed_libmmbd_still_usable(mpv_dir) {
                    self.record_warning_keep_installed(&id, &error);
                } else {
                    self.record_failure(&id, &error);
                }
                let error_kind = error.error_kind().map(str::to_string);
                progress(InstallEvent::Failed {
                    id,
                    error: error.to_string(),
                    error_kind,
                    mirror_attempts: 0,
                });
                return Err(error);
            }
        };

        // 复用部署阶段已算出的 SHA256/大小（R40 Nit：不要在幂等命中时第三次读盘算哈希）。
        let sha256 = outcome
            .sha256
            .clone()
            .or_else(|| sha256_file(&outcome.plan.target).ok());
        let size = outcome.bytes.or_else(|| {
            fs::metadata(&outcome.plan.target)
                .ok()
                .filter(|metadata| metadata.is_file())
                .map(|metadata| metadata.len())
        });
        // 清单记录的是「组件目标目录」（mpv 版本目录），而不是 DLL 文件本身。
        let target_relative = self.relative_to_deps_root(mpv_dir);
        let record_result = self.mutate_manifest(|manifest, now| {
            // 幂等命中且清单记录已完全一致（版本/哈希/大小/来源/目标）→ 不重写 manifest.json。
            let already_recorded = outcome.already_in_place
                && manifest.status(libmmbd::ID).is_some_and(|record| {
                    record.is_installed()
                        && record.version.as_deref() == makemkv_version
                        && record.size == size
                        && record.sha256.as_deref().zip(sha256.as_deref()).is_some_and(
                            |(recorded, current)| recorded.eq_ignore_ascii_case(current),
                        )
                        && record.source == Some(InstallSource::Makemkv)
                        && record.target == target_relative
                });
            if already_recorded {
                return Ok(());
            }
            manifest
                .record_installed(
                    libmmbd::ID,
                    InstalledInfo {
                        version: makemkv_version.map(str::to_string),
                        size,
                        sha256: sha256.clone(),
                        source: InstallSource::Makemkv,
                        target: target_relative,
                        verified: None,
                        trust_mode: Some(TrustMode::ExternalUnpinned),
                        expected_sha256: None,
                        download_url: None,
                    },
                    now,
                )
                .map_err(InstallError::Manifest)?;
            Ok(())
        });
        if let Err(error) = record_result {
            self.record_failure(&id, &error);
            let error_kind = error.error_kind().map(str::to_string);
            progress(InstallEvent::Failed {
                id,
                error: error.to_string(),
                error_kind,
                mirror_attempts: 0,
            });
            return Err(error);
        }

        progress(InstallEvent::Installed {
            id,
            version: makemkv_version.map(str::to_string),
            bytes: size.unwrap_or(0),
            sha256,
            already_installed: outcome.already_in_place,
        });
        Ok(outcome)
    }

    /// 清理 `.staging` 下所有残留（应用启动时调用；返回清理条目数）。
    pub fn cleanup_staging(&self) -> io::Result<usize> {
        let staging_root = self.staging_root();
        let entries = match archive::check_directory(&staging_root)
            .and_then(|_| fs::read_dir(&staging_root))
        {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        // 用 `archive::remove_path_if_exists`：它按 symlink_metadata 判断类型（不跟随 junction/
        // 符号链接，避免把链接目标删掉），并且是「尽力清理」——单个条目失败不阻断其余条目。
        let mut removed = 0usize;
        let mut first_error = None;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            match archive::remove_path_if_exists(&entry.path()) {
                Ok(()) => removed += 1,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(removed),
        }
    }

    /// manifest 中「已安装且完好」的记录（否则 `None`）。
    fn up_to_date_record(&self, spec: &ComponentSpec) -> Option<manifest::InstallRecord> {
        let path = self.manifest_path();
        let manifest = Manifest::load(&path).ok()?;
        let record = manifest.status(&spec.id)?;
        if !record.is_installed() || !record.version_matches(spec.version.as_deref()) {
            return None;
        }
        let target = spec.target_dir(&self.deps_root);
        if spec.id == manifest::MKVTOOLNIX_ID
            && (record.sha256 != spec.sha256 || super::mkvtoolnix::verify(&target, spec).is_err())
        {
            return None;
        }
        if manifest::ps_binary(&spec.id).is_some()
            && (record.sha256 != spec.sha256 || super::playstation::verify(&target, spec).is_err())
        {
            return None;
        }
        if !target.is_dir() {
            return None;
        }
        // 必需文件缺失（用户手动删了/杀毒隔离）→ 视为需要重装。
        if !archive::missing_required_files(&target, &spec.required_files).is_empty() {
            return None;
        }
        Some(record.clone())
    }

    /// 在清单路径级互斥锁内执行一次「读（严格自愈）→ 改 → 原子写」。
    ///
    /// 这是安装器**唯一**允许的清单写入口：并发安装不会互相覆盖；`Io`/`UnsupportedSchema`
    /// 会原样报错而不是被当成损坏清单清空（R40 Blocking）。清单内容无变化时跳过落盘。
    fn mutate_manifest<T>(
        &self,
        operation: impl FnOnce(&mut Manifest, SystemTime) -> Result<T, InstallError>,
    ) -> Result<T, InstallError> {
        let path = self.manifest_path();
        let now = SystemTime::now();
        manifest::with_manifest_lock(&path, || {
            let mut manifest =
                Manifest::load_or_recover_checked(&path, now).map_err(InstallError::Manifest)?;
            let before = manifest.clone();
            let value = operation(&mut manifest, now)?;
            if manifest != before {
                manifest.save(&path).map_err(InstallError::Manifest)?;
            }
            Ok(value)
        })
    }

    /// best effort 版本（失败忽略：真正的安装错误已经产生，不能让它被清单错误掩盖）。
    fn mutate_manifest_best_effort(
        &self,
        operation: impl FnOnce(&mut Manifest, SystemTime) -> Result<(), InstallError>,
    ) {
        let _ = self.mutate_manifest(|manifest, now| {
            operation(manifest, now)?;
            Ok(())
        });
    }

    /// 持久化安装成功（manifest 状态机 → Verifying → Installed），并处理共享目标目录失效。
    ///
    /// R67：同时落盘可信模式（`verified`/`trustMode`/`expectedSha256`/`downloadUrl`），
    /// 让依赖页与后续排障能区分「固定哈希安装」与「用户受控覆盖（未校验）」。
    #[allow(clippy::too_many_arguments)]
    fn record_installed(
        &self,
        spec: &ComponentSpec,
        source: InstallSource,
        asset_sha256: &str,
        bytes: u64,
        verified: bool,
        trust_mode: TrustMode,
        expected_sha256: Option<String>,
        download_url: Option<String>,
    ) -> Result<(), InstallError> {
        self.mutate_manifest(|manifest, now| {
            // 正常路径已持久化 Verifying；重试/恢复路径可能仍是 Downloading，补齐合法中间态。
            if manifest.status(&spec.id).map(|record| record.state)
                == Some(ComponentState::Downloading)
            {
                manifest
                    .transition(&spec.id, ComponentState::Verifying, now)
                    .map_err(InstallError::Manifest)?;
            }
            manifest
                .record_installed(
                    &spec.id,
                    InstalledInfo {
                        version: spec.version.clone(),
                        size: Some(bytes),
                        sha256: Some(asset_sha256.to_string()),
                        source,
                        target: Some(spec.target.clone()),
                        verified: Some(verified),
                        trust_mode: Some(trust_mode),
                        expected_sha256,
                        download_url,
                    },
                    now,
                )
                .map_err(InstallError::Manifest)?;
            self.invalidate_components_in_replaced_target(manifest, spec, now);
            Ok(())
        })
    }

    /// 记录随包许可证信息（`manifest.json` 的 `license`/`licenseFiles` 审计字段）。
    ///
    /// 清单字段是 R54 新增的可选字段（旧清单缺省即 `None`/空），不改变状态机；写入失败
    /// 不应让「已经装好的组件」变成失败，因此这里 best-effort。
    fn record_license_metadata(&self, id: &str, license: &str, license_files: Vec<String>) {
        let _ = self.mutate_manifest(|manifest, _now| {
            manifest.record_license(id, Some(license), license_files);
            Ok(())
        });
    }

    /// 安装器整体替换了 `spec.target` 目录后，把**同目录、但文件未被本次安装提供**的其它已安装
    /// 组件（典型：与 mpv 共目录的 libmmbd）重置为 `Missing` 并写明原因。
    ///
    /// 判定依据是磁盘事实：重装后该组件必需文件是否仍存在。这样 mpv 包内自带的 BD-J jar
    /// （同 target、文件仍在新包里）保持 `Installed`，而外部复制/部署进来的 DLL 会正确失效。
    fn invalidate_components_in_replaced_target(
        &self,
        manifest: &mut Manifest,
        spec: &ComponentSpec,
        now: SystemTime,
    ) {
        let shared: Vec<String> = manifest
            .components
            .iter()
            .filter(|(id, record)| {
                id.as_str() != spec.id
                    && record.is_installed()
                    && record.target.as_deref() == Some(spec.target.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in shared {
            let Some(other) = manifest::fixed_component(&id) else {
                continue;
            };
            if other.target.as_str() != spec.target.as_str() {
                continue;
            }
            let target = other.target_dir(&self.deps_root);
            if archive::missing_required_files(&target, &other.required_files).is_empty() {
                continue;
            }
            let reason = format!(
                "组件 {id} 与 {} 共用安装目录 {}；后者重装已整体替换该目录且未包含该组件文件，\
                 需重新部署/安装 {id}",
                spec.id, other.target
            );
            let _ = manifest.record_unavailable(&id, reason, now);
        }
    }

    /// 目标目录当前是否仍然「完好」（目录存在且必需文件齐全）。
    fn target_still_intact(&self, spec: &ComponentSpec) -> bool {
        let target = spec.target_dir(&self.deps_root);
        if spec.id == manifest::MKVTOOLNIX_ID {
            return super::mkvtoolnix::verify(&target, spec).is_ok();
        }
        target.is_dir() && archive::missing_required_files(&target, &spec.required_files).is_empty()
    }

    /// 失败但旧安装完好：恢复 `Installed` 记录（保留失败说明，不降级组件可用性）。
    fn preserve_prior_install(&self, id: &str, prior: &InstallRecord, error: &InstallError) {
        let info = InstalledInfo {
            version: prior.version.clone(),
            size: prior.size,
            sha256: prior.sha256.clone(),
            source: prior.source.unwrap_or(InstallSource::Online),
            target: prior.target.clone(),
            verified: prior.verified,
            trust_mode: prior.trust_mode,
            expected_sha256: prior.expected_sha256.clone(),
            download_url: prior.download_url.clone(),
        };
        let message = if error.is_cancelled() {
            format!("重装已取消，已保留原有安装：{error}")
        } else {
            format!("重装失败，已保留原有安装：{error}")
        };
        self.mutate_manifest_best_effort(|manifest, now| {
            manifest
                .restore_installed(id, info, message, now)
                .map_err(InstallError::Manifest)
        });
    }

    /// 记录失败（best effort：清单写不进去也不能掩盖真正的安装错误）。
    ///
    /// R67：同时落盘结构化 `errorKind`，依赖页/诊断卡片可直接按类型给建议，不必解析中文。
    fn record_failure(&self, id: &str, error: &InstallError) {
        self.mutate_manifest_best_effort(|manifest, now| {
            manifest
                .record_failed_with_kind(id, error.error_kind(), error.to_string(), now)
                .map_err(InstallError::Manifest)
        });
    }

    /// 记录用户取消（best effort）：状态回到「未安装」（`* → Failed → Missing`，状态机合法），
    /// 保留 `[INSTALL_CANCELLED]` 说明；磁盘上没有任何半安装目标（全部写在 staging）。
    ///
    /// 已经被 `preserve_prior_install` 恢复为 `Installed` 的组件不会走到这里。
    fn record_cancelled(&self, id: &str, error: &InstallError) {
        self.mutate_manifest_best_effort(|manifest, now| {
            if manifest.status(id).is_none() {
                return Ok(());
            }
            manifest
                .record_cancelled(id, error.to_string(), now)
                .map_err(InstallError::Manifest)
        });
    }

    /// 记录「失败但已安装状态保持可用」的诊断（不降级状态机）。
    ///
    /// Major R73：LibMMBD 重部署失败但目标 DLL 仍完好时使用（`record_warning_keep_state`）。
    fn record_warning_keep_installed(&self, id: &str, error: &InstallError) {
        let message = format!("重部署失败，已保留原有安装：{error}");
        self.mutate_manifest_best_effort(|manifest, now| {
            manifest
                .record_warning_keep_state(id, error.error_kind(), message, now)
                .map_err(InstallError::Manifest)
        });
    }

    /// 清单记录为已安装，且目标 `libmmbd64.dll` 仍通过只读结构门禁（存在/大小/x64/导出）。
    ///
    /// 用于重部署失败时判断「原有 LibMMBD 是否仍然可用」，决定保留 Installed 还是降级 Failed。
    fn deployed_libmmbd_still_usable(&self, mpv_dir: &Path) -> bool {
        let Some(record) = Manifest::load(&self.manifest_path())
            .ok()
            .and_then(|manifest| manifest.status(libmmbd::ID).cloned())
        else {
            return false;
        };
        if !record.is_installed() {
            return false;
        }
        // 记录目标必须就是本次部署目录（避免把「别的 mpv 目录里还能用」当成当前可用）。
        if let Some(relative) = record.target.as_deref()
            && self.relative_to_deps_root(mpv_dir).as_deref() != Some(relative)
        {
            return false;
        }
        libmmbd::inspect_source_dll(&mpv_dir.join(libmmbd::DLL_NAME)).is_ok()
    }

    /// 中间态持久化（崩溃恢复用；失败忽略）。
    fn persist_transition(&self, id: &str, state: ComponentState) {
        self.mutate_manifest_best_effort(|manifest, now| {
            manifest
                .transition(id, state, now)
                .map_err(InstallError::Manifest)
        });
    }

    /// 把绝对路径转成相对 deps 根的 `/` 分隔路径（无法转换返回 `None`）。
    fn relative_to_deps_root(&self, path: &Path) -> Option<String> {
        let relative = path.strip_prefix(&self.deps_root).ok()?;
        Some(relative.to_string_lossy().replace('\\', "/"))
    }
}

/// 文件名安全化（组件 id 只用于 staging 名称，不允许路径分隔符）。
fn sanitize_for_filename(id: &str) -> String {
    let sanitized: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "component".to_string()
    } else {
        sanitized
    }
}

/// 解压/原子安装错误 → 安装错误（把「用户取消」从普通 archive 失败里区分出来）。
fn map_archive_error(error: ArchiveError) -> InstallError {
    match error {
        ArchiveError::Cancelled => InstallError::Cancelled,
        other => InstallError::Archive(other),
    }
}

/// 下载错误 → 安装错误（取消单独分类，避免被误报成网络/校验失败）。
fn map_download_error(error: DownloadError) -> InstallError {
    match error {
        DownloadError::Cancelled => InstallError::Cancelled,
        other => InstallError::Download(other),
    }
}

/// 安装前置校验失败：发 `Failed` 事件后原样返回错误（R67：事件带结构化 `errorKind`）。
///
/// 抽成函数是为了保证「所有前置失败路径」的事件字段完全一致（此前三处重复构造
/// `InstallEvent::Failed`，R67 新增字段时漏改一处就会编译失败/漏字段）。
fn fail_install(
    progress: &mut dyn FnMut(InstallEvent),
    id: String,
    error: InstallError,
) -> Result<InstalledComponent, InstallError> {
    progress(InstallEvent::Failed {
        id,
        error: error.to_string(),
        error_kind: error.error_kind().map(str::to_string),
        mirror_attempts: error.mirror_attempts(),
    });
    Err(error)
}

/// 受控覆盖（`OfflineOverride`）的底线检查：必需文件中的可执行映像必须是 **x64 PE**。
///
/// 用户覆盖固定 SHA256 只跳过「字节与清单一致」这一条；防 32 位/损坏二进制的底线不可跳过
/// （32 位 exe/dll 与 64 位 mpv 组合必然运行失败）。这里只读 PE 头（[`pe::arch_of`]），
/// **不加载、不执行**目标文件；jar / 数据文件等非 PE 类型不检查。
fn ensure_required_pe_is_x64(directory: &Path, spec: &ComponentSpec) -> Result<(), InstallError> {
    for relative in &spec.required_files {
        let is_image = relative.rsplit_once('.').is_some_and(|(_, extension)| {
            extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("dll")
        });
        if !is_image {
            continue;
        }
        let path = directory.join(relative);
        match pe::arch_of(&path) {
            Some(arch) if arch.is_x64() => {}
            found => {
                return Err(InstallError::InvalidPeArchitecture {
                    file: relative.clone(),
                    found,
                });
            }
        }
    }
    Ok(())
}

/// 许可证/NOTICE 文件名前缀（大小写不敏感；安装后记录到 manifest `licenseFiles`）。
/// `third-party` 覆盖安装器生成的 `THIRD-PARTY-NOTICE.txt`，其余覆盖发行包常见文本名。
const LICENSE_FILE_PREFIXES: [&str; 5] = ["copying", "license", "notice", "authors", "third-party"];
/// 扫描许可证文件的最大目录深度（安装目录根部 + 1 层足够覆盖发行包布局）。
const LICENSE_SCAN_MAX_DEPTH: usize = 2;

/// 把合规 NOTICE 写入 staging（安装成功后随组件目录一起落盘）。
///
/// 内容覆盖 GPL 分发最低要求：组件 id/版本、许可证、资产下载地址与 SHA256、对应源码
/// 获取地址（[`manifest::source_code_url`] / [`manifest::source_archive_url`]）、以及
/// 「独立进程调用、不链接主程序」的边界说明。R67 起额外记录**可信模式**
/// （`pinned` / `user-override`）：用户受控覆盖时明确写出「未校验」及被覆盖的期望哈希，
/// 避免离线包内出现「看起来已校验」的误导性 NOTICE。在线安装时本文件同样落盘。
fn write_compliance_notice(
    directory: &Path,
    spec: &ComponentSpec,
    asset_sha256: &str,
    source: InstallSource,
    verified: bool,
    trust_mode: TrustMode,
    used_url: Option<&str>,
) -> io::Result<()> {
    let version = spec.version.as_deref().unwrap_or("（无固定版本）");
    let source_url = manifest::source_code_url(&spec.id).unwrap_or("（不适用）");
    let source_archive = manifest::source_archive_url(&spec.id).unwrap_or("（不适用）");
    let asset_url = used_url.unwrap_or("（离线导入，无下载地址）");
    let pinned_sha256 = spec.sha256.as_deref().unwrap_or("（无固定哈希）");
    let verification = if verified {
        "已校验（与固定 SHA256 一致）".to_string()
    } else {
        format!(
            "未校验（用户自定义覆盖：本地文件实际 SHA256 与固定清单不一致，\
             仅通过容器/必需文件/PE x64 底线检查；清单期望 SHA256={pinned_sha256}）"
        )
    };
    let content = format!(
        "Blushift 第三方组件合规 NOTICE\n\
         ================================\n\
         组件 (component): {id}\n\
         版本 (version): {version}\n\
         许可证 (license): {license}\n\
         安装来源 (source): {source}\n\
         已校验 (verified): {verification}\n\
         可信模式 (trust mode): {trust_mode}\n\
         固定清单 SHA256 (pinned sha256): {pinned_sha256}\n\
         资产下载地址 (asset): {asset_url}\n\
         资产 SHA256 (asset sha256): {asset_sha256}\n\
         对应源码 (source code): {source_url}\n\
         源码包 (source archive): {source_archive}\n\
         备注 (note): {note}\n\
         \n\
         本组件由 Blushift 以独立进程方式调用（CLI/文件交换），未与 Blushift 主程序静态或\n\
         动态链接，属 GPL 意义上的独立程序（aggregate）。若本组件为 GPL 许可，分发方须随附\n\
         本 NOTICE、许可证文本（见同目录 COPYING*/LICENSE*）并提供对应源码获取方式；离线全量包\n\
         须同时附 GPL-2.0/GPL-3.0 等许可证全文与源码归档。源码地址失效时以上游项目发布页为准，\
         Blushift 不修改这些二进制。\n",
        id = spec.id,
        license = spec.license,
        trust_mode = trust_mode.as_str(),
        source = match source {
            InstallSource::Online => "online（在线下载，SHA256 固定校验）",
            InstallSource::Offline => "offline（用户提供的离线文件）",
            InstallSource::Makemkv => "makemkv（从用户已安装软件复制，不重分发）",
            InstallSource::UpstreamLatest => {
                "upstream-latest（上游最新 release；官方 digest 或用户显式确认实际 SHA256）"
            }
        },
        note = spec.note,
    );
    fs::write(directory.join(NOTICE_FILE_NAME), content.as_bytes())
}

/// 扫描安装目录内的许可证/NOTICE 文件（相对路径，`/` 分隔、排序、深度受限）。
///
/// 记录到 manifest 的目的：离线包审计/合规检查可确认「安装出来的组件目录里到底带了哪些
/// 许可证文本」，而不必重新解压资产；缺失也不导致安装失败（合法最小的单文件资产由生成的
/// `THIRD-PARTY-NOTICE.txt` 兜底）。
fn collect_license_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, directory: &Path, depth: usize, out: &mut Vec<String>) {
        if depth > LICENSE_SCAN_MAX_DEPTH {
            return;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                walk(root, &path, depth + 1, out);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if LICENSE_FILE_PREFIXES
                .iter()
                .any(|prefix| lower.starts_with(prefix))
                || (directory.ends_with("licenses") && lower.ends_with(".txt"))
            {
                let relative = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(relative);
            }
        }
    }

    let mut files = Vec::new();
    walk(root, root, 0, &mut files);
    files.sort();
    files.dedup();
    files
}

/// 把用户 MakeMKV 目录的 `libmmbd64.dll` 部署到 mpv 目录（**不下载、不重分发**）。
///
/// R72 起本函数只是 [`deploy_libmmbd_versioned_report`] 的 outcome 视图：
/// **生产部署第一步**（在任何目标检查/写操作之前）会对源 DLL 做只读结构门禁——
/// 存在、>10 KiB、PE x64、导出表含 libaacs ABI 核心符号（`aacs_open`/`aacs_decrypt_unit`）。
/// 失败返回明确 [`DeployError`]（大小/架构/缺失导出原因），**不写盘、不覆盖/不删除现有目标**。
/// 通过后进入目标检查、复制、临时文件校验、`.bak` 备份与原子替换。
///
/// 同目录共存策略：mpv 整体重装会替换整个版本目录，清单里同目录的 `libmmbd` 会被标记为
/// `Missing`（见 `install()` 的共享目标失效处理），需要用户重新部署；重新部署是幂等的。
/// 记录 MakeMKV 版本由调用方通过 [`Installer::deploy_libmmbd`] 写 manifest。
pub fn deploy_libmmbd(mpv_dir: &Path, makemkv_dir: &Path) -> Result<DeployOutcome, DeployError> {
    deploy_libmmbd_versioned(mpv_dir, makemkv_dir, None)
}

/// [`deploy_libmmbd`] 的带版本变体（版本只写入返回值，不落盘）。
pub fn deploy_libmmbd_versioned(
    mpv_dir: &Path,
    makemkv_dir: &Path,
    makemkv_version: Option<&str>,
) -> Result<DeployOutcome, DeployError> {
    deploy_libmmbd_versioned_report(mpv_dir, makemkv_dir, makemkv_version)
        .map(|report| report.outcome)
}

/// **生产部署门禁 + 源结构报告**（R72；`installer` 侧唯一部署实现）。
///
/// 1. **首步**调用 [`libmmbd::inspect_source_dll`] 做只读预检（存在、>10 KiB、PE x64、
///    导出表含 `aacs_open`/`aacs_decrypt_unit` 等 libaacs ABI 核心符号），任一失败立即返回
///    明确 [`DeployError`] 且**不触碰目标**（不部署/不覆盖/不删除现有 DLL）；
/// 2. 目标目录/同名路径类型检查 → 幂等判断（size+SHA256）→ 临时文件校验 → `.bak` 备份 +
///    原子替换（失败回滚，错误提示附带「先退出 mpv」）；
/// 3. 返回 [`libmmbd::DeployReport`]（outcome 含 size/SHA256，source 含架构/导出摘要）。
///
/// 所有生产入口（[`deploy_libmmbd`]、[`deploy_libmmbd_versioned`]、
/// [`Installer::deploy_libmmbd`]、[`libmmbd::deploy_libmmbd_checked`]）最终都走这里。
pub fn deploy_libmmbd_versioned_report(
    mpv_dir: &Path,
    makemkv_dir: &Path,
    makemkv_version: Option<&str>,
) -> Result<libmmbd::DeployReport, DeployError> {
    let plan = libmmbd::plan_deploy(mpv_dir, makemkv_dir);
    // 门禁必须是第一个动作：只读源文件，不合格直接拒绝，绝不触碰目标目录。
    let source = libmmbd::inspect_source_dll(&plan.source)?;
    deploy_libmmbd_inspected(mpv_dir, plan, source, makemkv_version)
}

/// [`deploy_libmmbd_versioned_report`] 的下半段：源预检已通过，执行目标检查与原子替换。
fn deploy_libmmbd_inspected(
    mpv_dir: &Path,
    plan: libmmbd::DeployPlan,
    source: libmmbd::SourceDllInfo,
    makemkv_version: Option<&str>,
) -> Result<libmmbd::DeployReport, DeployError> {
    if !mpv_dir.is_dir() {
        return Err(DeployError::TargetDirMissing(mpv_dir.to_path_buf()));
    }
    // 目标同名路径若是目录/其它类型，必须明确报错（Windows rename 不能覆盖目录）。
    match fs::symlink_metadata(&plan.target) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(DeployError::TargetNotFile(plan.target.clone())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(DeployError::Io(format!(
                "读取目标 {} 元数据失败：{error}",
                plan.target.display()
            )));
        }
    }
    // 门禁已算出 size/SHA256（`inspect_source_dll`），复用不再重复读盘。
    let source_sha256 = source.sha256.clone();
    let source_bytes = source.bytes;

    // 幂等：目标已一致（size + SHA256）时什么都不做。
    if let Ok(target_metadata) = fs::metadata(&plan.target)
        && target_metadata.is_file()
        && target_metadata.len() == source_bytes
        && let Ok(target_sha256) = sha256_file(&plan.target)
        && target_sha256.eq_ignore_ascii_case(&source_sha256)
    {
        return Ok(libmmbd::DeployReport {
            outcome: DeployOutcome {
                plan,
                already_in_place: true,
                copied: false,
                makemkv_version: makemkv_version.map(str::to_string),
                bytes: Some(source_bytes),
                sha256: Some(source_sha256),
            },
            source,
        });
    }

    // 先复制到同目录临时文件并校验，避免直接覆盖目标时产生半拷贝。
    let temp = mpv_dir.join(format!(".libmmbd64.dll.new-{}", unique_suffix()));
    if let Err(error) = fs::copy(&plan.source, &temp) {
        let _ = fs::remove_file(&temp);
        return Err(DeployError::Io(format!(
            "复制 {} 到 {} 失败：{error}",
            plan.source.display(),
            temp.display()
        )));
    }
    let verify_temp = (|| -> Result<(), String> {
        let metadata = fs::metadata(&temp).map_err(|error| error.to_string())?;
        if metadata.len() != source_bytes {
            return Err(format!(
                "临时文件大小不符（{} != {}）",
                metadata.len(),
                source_bytes
            ));
        }
        let sha256 = sha256_file(&temp).map_err(|error| error.to_string())?;
        if !sha256.eq_ignore_ascii_case(&source_sha256) {
            return Err("临时文件 SHA256 与源文件不符".to_string());
        }
        Ok(())
    })();
    if let Err(message) = verify_temp {
        let _ = fs::remove_file(&temp);
        return Err(DeployError::Io(format!("部署校验失败：{message}")));
    }

    // 备份旧版本（固定 .bak 名称，覆盖上一次备份），然后原子替换。
    // Windows 上 `fs::rename` 可原子覆盖同名普通文件；**不能**先 remove 旧备份再 rename：
    // 一旦 rename 因 mpv.exe 占用 DLL 失败，旧备份会永久丢失（R40 Minor）。
    let backup = mpv_dir.join(LIBMMBD_BACKUP_NAME);
    let had_target = plan.target.is_file();
    if had_target && let Err(error) = fs::rename(&plan.target, &backup) {
        let _ = fs::remove_file(&temp);
        return Err(DeployError::Io(format!(
            "备份旧 {} 失败（{}）：{error}；{LIBMMBD_MPV_RUNNING_HINT}",
            plan.target.display(),
            backup.display()
        )));
    }

    if let Err(error) = fs::rename(&temp, &plan.target) {
        // 回滚：把备份换回目标位置。
        if had_target && let Err(restore_error) = fs::rename(&backup, &plan.target) {
            let _ = fs::remove_file(&temp);
            return Err(DeployError::Io(format!(
                "替换 {} 失败：{error}；恢复备份失败：{restore_error}（旧文件在 {}）；\
                 {LIBMMBD_MPV_RUNNING_HINT}",
                plan.target.display(),
                backup.display()
            )));
        }
        let _ = fs::remove_file(&temp);
        return Err(DeployError::Io(format!(
            "替换 {} 失败：{error}；{LIBMMBD_MPV_RUNNING_HINT}",
            plan.target.display()
        )));
    }

    Ok(libmmbd::DeployReport {
        outcome: DeployOutcome {
            plan,
            already_in_place: false,
            copied: true,
            makemkv_version: makemkv_version.map(str::to_string),
            bytes: Some(source_bytes),
            sha256: Some(source_sha256),
        },
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::deps::downloader::MockFetcher;
    use crate::deps::manifest::{Acquisition, TargetRoot};
    use crate::deps::mpv;
    use crate::deps::pe::test_fixtures::{
        PeBuilder, libmmbd_dll, libmmbd_dll_with_exports, pe_with_padded_exports,
    };
    use crate::deps::test_support::{MACHINE_X64, MACHINE_X86, TempDir, fake_pe};
    use std::error::Error as _;

    fn test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        archive::zip_bytes(entries)
    }

    /// 生成「可通过 R72 部署门禁的 LibMMBD 夹具」：x64、>10 KiB、导出表含全部必需 ABI 符号。
    ///
    /// `marker` 参与 `padding`，用于构造内容/大小不同的合法版本（升级替换/备份测试）。
    fn pe_dll(marker: u8) -> Vec<u8> {
        pe_with_padded_exports(
            MACHINE_X64,
            &libmmbd::expected_exports(),
            11 * 1024 + marker as usize,
        )
    }

    fn spec_for(zip: &[u8], id: &str) -> ComponentSpec {
        ComponentSpec {
            id: id.to_string(),
            version: Some("1.0.0".to_string()),
            acquisition: Acquisition::OnlineArchive,
            urls: vec![manifest::AssetUrl {
                url: format!("https://example.test/{id}.zip"),
                role: manifest::AssetUrlRole::Upstream,
                enabled: true,
            }],
            size: Some(zip.len() as u64),
            sha256: Some(downloader::sha256_bytes(zip)),
            target: format!("{id}/1.0.0"),
            target_root: TargetRoot::Deps,
            license: "MIT".to_string(),
            files: Vec::new(),
            required_files: vec!["app.exe".to_string()],
            source_urls: vec![format!("https://example.test/{id}/source")],
            pinned_binaries: std::collections::BTreeMap::new(),
            note: String::new(),
        }
    }

    fn default_zip() -> Vec<u8> {
        test_zip(&[
            ("app.exe", b"app-binary"),
            ("lib/libfoo.dll", b"dll"),
            ("readme.txt", b"hello"),
        ])
    }

    fn options_offline_retry() -> InstallerOptions {
        InstallerOptions {
            download: DownloadOptions {
                retry_delay: std::time::Duration::ZERO,
                ..DownloadOptions::default()
            },
            ..InstallerOptions::default()
        }
    }

    /// 单次尝试（用于断言「会重试的错误」最终暴露的原始错误）。
    fn options_single_attempt() -> InstallerOptions {
        InstallerOptions {
            download: DownloadOptions {
                max_attempts: 1,
                retry_delay: std::time::Duration::ZERO,
                ..DownloadOptions::default()
            },
            ..InstallerOptions::default()
        }
    }

    #[test]
    fn online_install_end_to_end_writes_target_and_manifest() {
        let root = TempDir::new("installer-online");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = default_zip();
        fetcher.push_bytes(zip.clone());
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let mut events = Vec::new();

        let installed = installer
            .install(&spec, ComponentSource::Online, &mut |event| {
                events.push(event)
            })
            .unwrap();

        assert!(!installed.already_installed);
        assert_eq!(installed.version.as_deref(), Some("1.0.0"));
        assert_eq!(
            installed.sha256.as_deref(),
            Some(downloader::sha256_bytes(&zip).as_str())
        );
        let target = deps.join("testpkg/1.0.0");
        assert_eq!(installed.target, target);
        assert_eq!(fs::read(target.join("app.exe")).unwrap(), b"app-binary");
        assert!(target.join("lib/libfoo.dll").is_file());

        // manifest：schema/状态/来源/版本/哈希/时间戳。
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("testpkg").unwrap();
        assert_eq!(record.state, ComponentState::Installed);
        assert_eq!(record.version.as_deref(), Some("1.0.0"));
        assert_eq!(record.source, Some(InstallSource::Online));
        assert_eq!(record.target.as_deref(), Some("testpkg/1.0.0"));
        assert!(record.installed_at.is_some());
        assert!(record.updated_at.is_some());
        assert_eq!(record.size, Some(archive::directory_size_bytes(&target)));

        // 事件顺序：Started → 下载/校验/解压/安装 → Installed。
        assert!(matches!(events.first(), Some(InstallEvent::Started { .. })));
        assert!(matches!(
            events.last(),
            Some(InstallEvent::Installed { .. })
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, InstallEvent::Downloading { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, InstallEvent::Verifying { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, InstallEvent::Extracting { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, InstallEvent::Installing { .. }))
        );

        // staging 与下载 zip 都不残留在 deps 根。
        assert!(!installer.staging_root().read_dir().unwrap().any(|_| true));
    }

    /// 单测用小分块下载配置（让「下载中途取消」真的发生在第一个分块之后）。
    fn options_small_chunks() -> InstallerOptions {
        InstallerOptions {
            download: DownloadOptions {
                chunk_size: 32 * 1024,
                retry_delay: std::time::Duration::ZERO,
                ..DownloadOptions::default()
            },
            ..InstallerOptions::default()
        }
    }

    /// staging 是否为空（取消路径必须清理临时文件）。
    fn staging_is_empty(installer: &Installer<'_>) -> bool {
        installer
            .staging_root()
            .read_dir()
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true)
    }

    #[test]
    fn cancel_during_download_aborts_before_extract_and_cleans_staging() {
        let root = TempDir::new("installer-cancel-download");
        let deps = root.mkdir("deps");
        // 512 KiB 无效 zip 字节：取消发生在下载阶段，永远不会走到校验/解压。
        let payload = vec![0x5A_u8; 512 * 1024];
        let spec = spec_for(&payload, "testpkg");
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let cancel = Arc::new(CancelToken::new());
        let cancel_on_download = cancel.clone();
        let installer = Installer::with_options(&fetcher, &deps, options_small_chunks())
            .with_cancel(cancel.clone());
        let mut events = Vec::new();

        let result = installer.install(&spec, ComponentSource::Online, &mut |event| {
            if matches!(event, InstallEvent::Downloading { .. }) {
                // 第一个下载分块后用户点「取消安装」。
                cancel_on_download.cancel();
            }
            events.push(event);
        });

        assert!(matches!(result, Err(InstallError::Cancelled)), "{result:?}");
        assert!(cancel.is_cancelled());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, InstallEvent::Extracting { .. })),
            "下载阶段取消不得进入解压：{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, InstallEvent::Installing { .. })),
            "下载阶段取消不得开始原子安装：{events:?}"
        );
        assert!(!deps.join("testpkg/1.0.0").exists(), "取消不得创建目标目录");
        assert!(staging_is_empty(&installer), "取消后 staging 必须清理");
        let loaded = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = loaded.status("testpkg").unwrap();
        assert_eq!(record.state, ComponentState::Missing);
        assert_eq!(record.error_kind.as_deref(), Some("cancelled"));
        assert!(
            record
                .error
                .as_deref()
                .is_some_and(|message| message.starts_with("[INSTALL_CANCELLED]")),
            "{record:?}"
        );
    }

    #[test]
    fn cancel_during_extract_aborts_before_rename_and_cleans_staging() {
        let root = TempDir::new("installer-cancel-extract");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let spec = spec_for(&zip, "testpkg");
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let cancel = Arc::new(CancelToken::new());
        let cancel_on_extract = cancel.clone();
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry())
            .with_cancel(cancel.clone());
        let mut events = Vec::new();

        let result = installer.install(&spec, ComponentSource::Online, &mut |event| {
            if matches!(event, InstallEvent::Extracting { .. }) {
                // 解压事件发出后立刻取消：archive 的第一个条目检查点命中。
                cancel_on_extract.cancel();
            }
            events.push(event);
        });

        assert!(matches!(result, Err(InstallError::Cancelled)), "{result:?}");
        assert!(cancel.is_cancelled());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, InstallEvent::Installing { .. })),
            "解压阶段取消不得进入原子安装：{events:?}"
        );
        assert!(!deps.join("testpkg/1.0.0").exists(), "取消不得创建目标目录");
        assert!(staging_is_empty(&installer), "取消后 staging 必须清理");
        let loaded = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            loaded.status("testpkg").unwrap().state,
            ComponentState::Missing
        );
    }

    #[test]
    fn cancel_before_rename_keeps_previous_install_and_retry_succeeds() {
        let root = TempDir::new("installer-cancel-rename");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let spec = spec_for(&zip, "testpkg");
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let first = Installer::with_options(&fetcher, &deps, options_offline_retry())
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        assert!(!first.already_installed);
        let target = deps.join("testpkg/1.0.0");
        assert_eq!(fs::read(target.join("app.exe")).unwrap(), b"app-binary");

        // 强制重装，在「staging → 目标」rename 前的最后检查点取消。
        let cancel = Arc::new(CancelToken::new());
        let cancel_on_installing = cancel.clone();
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(zip.clone());
        let options = InstallerOptions {
            force: true,
            ..options_offline_retry()
        };
        let installer =
            Installer::with_options(&fetcher, &deps, options).with_cancel(cancel.clone());
        let mut events = Vec::new();
        let result = installer.install(&spec, ComponentSource::Online, &mut |event| {
            if matches!(event, InstallEvent::Installing { .. }) {
                cancel_on_installing.cancel();
            }
            events.push(event);
        });

        assert!(matches!(result, Err(InstallError::Cancelled)), "{result:?}");
        // 已安装版本必须原样保留（内容/清单都不降级）。
        assert_eq!(
            fs::read(target.join("app.exe")).unwrap(),
            b"app-binary",
            "取消不得破坏已安装版本"
        );
        assert!(staging_is_empty(&installer), "取消后 staging 必须清理");
        let loaded = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = loaded.status("testpkg").unwrap();
        assert_eq!(record.state, ComponentState::Installed);
        assert!(
            record
                .error
                .as_deref()
                .is_some_and(|message| message.contains("重装已取消")),
            "{record:?}"
        );

        // 取消后再次安装成功（新令牌；force 重装覆盖旧版本）。
        let retry_fetcher = MockFetcher::new();
        retry_fetcher.push_bytes(zip.clone());
        let retry_options = InstallerOptions {
            force: true,
            ..options_offline_retry()
        };
        let retried = Installer::with_options(&retry_fetcher, &deps, retry_options)
            .with_cancel(Arc::new(CancelToken::new()))
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        assert!(!retried.already_installed);
        let reloaded = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            reloaded.status("testpkg").unwrap().state,
            ComponentState::Installed
        );
    }

    #[test]
    fn install_is_idempotent_and_does_not_download_again() {
        let root = TempDir::new("installer-idempotent");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = default_zip();
        fetcher.push_bytes(zip.clone());
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        assert_eq!(fetcher.request_count(), 1);

        let mut events = Vec::new();
        let again = installer
            .install(&spec, ComponentSource::Online, &mut |event| {
                events.push(event)
            })
            .unwrap();
        assert!(again.already_installed);
        assert_eq!(fetcher.request_count(), 1, "幂等跳过不应重新下载");
        assert!(matches!(events.first(), Some(InstallEvent::Started { .. })));
        assert!(matches!(events[1], InstallEvent::UpToDate { .. }));
        assert!(matches!(
            events.last(),
            Some(InstallEvent::Installed {
                already_installed: true,
                ..
            })
        ));
    }

    #[test]
    fn force_reinstall_repairs_target_after_manual_damage() {
        let root = TempDir::new("installer-force");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = default_zip();
        fetcher.push_bytes(zip.clone());
        fetcher.push_bytes(zip.clone());
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        // 模拟用户/杀毒软件破坏了目标文件。
        fs::write(deps.join("testpkg/1.0.0/app.exe"), b"broken").unwrap();

        let options = InstallerOptions {
            force: true,
            ..options_offline_retry()
        };
        let forced = Installer::with_options(&fetcher, &deps, options);
        let installed = forced
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        assert!(!installed.already_installed);
        assert_eq!(
            fs::read(deps.join("testpkg/1.0.0/app.exe")).unwrap(),
            b"app-binary"
        );
        assert_eq!(fetcher.request_count(), 2);
    }

    #[test]
    fn install_rejects_sha_mismatch_and_leaves_no_target() {
        let root = TempDir::new("installer-bad-sha");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = default_zip();
        fetcher.push_bytes(zip.clone());
        let mut spec = spec_for(&zip, "testpkg");
        spec.sha256 = Some("00".repeat(32));
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let mut last_event = None;

        let error = installer
            .install(&spec, ComponentSource::Online, &mut |event| {
                last_event = Some(event)
            })
            .unwrap_err();
        assert!(matches!(
            error,
            InstallError::Download(DownloadError::Sha256Mismatch { .. })
        ));
        assert!(!deps.join("testpkg/1.0.0").exists(), "校验失败不得安装");
        assert!(matches!(last_event, Some(InstallEvent::Failed { .. })));
        // 失败原因写入 manifest。
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            manifest.status("testpkg").unwrap().state,
            ComponentState::Failed
        );
        assert!(manifest.status("testpkg").unwrap().error.is_some());
    }

    #[test]
    fn install_rejects_size_mismatch() {
        let root = TempDir::new("installer-bad-size");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = default_zip();
        fetcher.push_bytes(zip.clone());
        let mut spec = spec_for(&zip, "testpkg");
        spec.size = Some(zip.len() as u64 + 1);
        // 单次尝试：短读虽然「可续传」，但这里断言最终暴露的失败类型是大小不符。
        let installer = Installer::with_options(&fetcher, &deps, options_single_attempt());

        let error = installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(matches!(
            error,
            InstallError::Download(DownloadError::SizeMismatch { .. })
        ));
        assert!(!deps.join("testpkg/1.0.0").exists());
    }

    #[test]
    fn install_rejects_zip_path_traversal_without_writing_outside_staging() {
        let root = TempDir::new("installer-traversal");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = test_zip(&[("app.exe", b"ok"), ("../evil.txt", b"pwned")]);
        fetcher.push_bytes(zip.clone());
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let error = installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(matches!(
            error,
            InstallError::Archive(ArchiveError::PathTraversal { .. })
        ));
        assert!(!deps.join("testpkg/1.0.0").exists());
        assert!(!deps.join("evil.txt").exists());
        assert!(!root.path().join("evil.txt").exists());
        // staging 已清理。
        assert!(!installer.staging_root().read_dir().unwrap().any(|_| true));
    }

    #[test]
    fn install_flattens_single_wrapper_directory_for_required_files() {
        let root = TempDir::new("installer-wrapper-dir");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        // 模拟 Temurin JRE zip：所有文件都在单层 jdk8u512-b09-jre/ 下。
        let zip = test_zip(&[
            ("jdk8u512-b09-jre/bin/java.exe", b"java"),
            ("jdk8u512-b09-jre/bin/server/jvm.dll", b"jvm"),
            ("jdk8u512-b09-jre/release", b"JAVA_VERSION=1.8.0_512"),
        ]);
        fetcher.push_bytes(zip.clone());
        let mut spec = spec_for(&zip, "jre8");
        spec.required_files = vec!["bin/java.exe".to_string(), "bin/server/jvm.dll".to_string()];
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let installed = installer
            .install_component(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        let target = installed.target;
        assert!(target.join("bin/java.exe").is_file());
        assert!(target.join("bin/server/jvm.dll").is_file());
        assert!(
            !target.join("jdk8u512-b09-jre").exists(),
            "包装目录应被上提"
        );
    }

    #[test]
    fn install_missing_required_file_does_not_touch_existing_target() {
        let root = TempDir::new("installer-missing-required");
        let deps = root.mkdir("deps");
        let target = deps.join("testpkg/1.0.0");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("app.exe"), b"previous-good-version").unwrap();

        let fetcher = MockFetcher::new();
        // 新版本 zip 里没有必需文件 "app.exe"（只有别的文件）。
        let zip = test_zip(&[("other.dll", b"other")]);
        fetcher.push_bytes(zip.clone());
        let mut spec = spec_for(&zip, "testpkg");
        spec.required_files = vec!["app.exe".to_string()];
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let error = installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, InstallError::MissingRequiredFiles { .. }));
        // 旧目标原样保留（staging 失败绝不碰目标目录）。
        assert_eq!(
            fs::read(target.join("app.exe")).unwrap(),
            b"previous-good-version"
        );
    }

    #[test]
    fn offline_import_verifies_hash_and_keeps_user_file() {
        let root = TempDir::new("installer-offline");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let offline_zip = root.write("offline/testpkg.zip", &zip);
        let fetcher = MockFetcher::new(); // 离线导入不应联网
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let installed = installer
            .install_offline(&spec, &offline_zip, &mut |_| {})
            .unwrap();
        assert!(!installed.already_installed);
        assert_eq!(fetcher.request_count(), 0, "离线导入不得联网");
        assert_eq!(
            fs::read(deps.join("testpkg/1.0.0/app.exe")).unwrap(),
            b"app-binary"
        );
        assert!(offline_zip.exists(), "用户的离线包不能被删除");

        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            manifest.status("testpkg").unwrap().source,
            Some(InstallSource::Offline)
        );

        // 哈希不符：拒绝且不删除用户文件、不破坏已安装目标。
        let mut bad_spec = spec.clone();
        bad_spec.version = Some("2.0.0".to_string());
        bad_spec.target = "testpkg/2.0.0".to_string();
        bad_spec.sha256 = Some("11".repeat(32));
        let error = installer
            .install_offline(&bad_spec, &offline_zip, &mut |_| {})
            .unwrap_err();
        assert!(matches!(
            error,
            InstallError::Verify(DownloadError::Sha256Mismatch { .. })
        ));
        assert!(offline_zip.exists());
        assert!(!deps.join("testpkg/2.0.0").exists());
        assert!(deps.join("testpkg/1.0.0/app.exe").is_file());
    }

    // ── R54：单文件 Download 与 zip 子路径映射（全部离线，MockFetcher + 内存 zip）──────

    /// 单文件下载组件规格（cyanrip 形态：URL/size/SHA + 落盘文件名）。
    fn direct_spec_for(bytes: &[u8], id: &str, file_name: &str) -> ComponentSpec {
        ComponentSpec {
            id: id.to_string(),
            version: Some("1.0.0".to_string()),
            acquisition: Acquisition::Download {
                file_name: file_name.to_string(),
            },
            urls: vec![manifest::AssetUrl {
                url: format!("https://example.test/{id}.exe"),
                role: manifest::AssetUrlRole::Upstream,
                enabled: true,
            }],
            size: Some(bytes.len() as u64),
            sha256: Some(downloader::sha256_bytes(bytes)),
            target: format!("{id}/1.0.0"),
            target_root: TargetRoot::Deps,
            license: "GPL-3.0-or-later".to_string(),
            files: Vec::new(),
            required_files: vec![file_name.to_string()],
            source_urls: vec![format!("https://example.test/{id}/source")],
            pinned_binaries: std::collections::BTreeMap::new(),
            note: "R54 测试：单文件下载".to_string(),
        }
    }

    /// zip 子路径映射组件规格（flac 形态：`Win64/flac.exe=>flac.exe` 白名单）。
    fn mapped_spec_for(zip: &[u8], id: &str) -> ComponentSpec {
        ComponentSpec {
            id: id.to_string(),
            version: Some("1.0.0".to_string()),
            acquisition: Acquisition::OnlineArchive,
            urls: vec![manifest::AssetUrl {
                url: format!("https://example.test/{id}.zip"),
                role: manifest::AssetUrlRole::Upstream,
                enabled: true,
            }],
            size: Some(zip.len() as u64),
            sha256: Some(downloader::sha256_bytes(zip)),
            target: format!("{id}/1.0.0"),
            target_root: TargetRoot::Deps,
            license: "GPL-2.0-or-later".to_string(),
            files: vec![
                "Win64/flac.exe=>flac.exe".to_string(),
                "Win64/metaflac.exe=>metaflac.exe".to_string(),
                "Win64/libFLAC.dll=>libFLAC.dll".to_string(),
                "COPYING.GPL=>COPYING.GPL".to_string(),
                "COPYING.Xiph=>COPYING.Xiph".to_string(),
            ],
            required_files: vec![
                "flac.exe".to_string(),
                "metaflac.exe".to_string(),
                "libFLAC.dll".to_string(),
            ],
            source_urls: vec![format!("https://example.test/{id}/source")],
            pinned_binaries: std::collections::BTreeMap::new(),
            note: "R54 测试：zip 子路径提取".to_string(),
        }
    }

    #[test]
    fn direct_download_install_writes_single_exe_notice_and_license_record() {
        let root = TempDir::new("installer-direct");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let bytes = b"fake-x64-exe-bytes".to_vec();
        fetcher.push_bytes(bytes.clone());
        let spec = direct_spec_for(&bytes, "cyantest", "cyantest.exe");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let mut events = Vec::new();

        let installed = installer
            .install(&spec, ComponentSource::Online, &mut |event| {
                events.push(event)
            })
            .unwrap();

        let target = deps.join("cyantest/1.0.0");
        assert_eq!(installed.target, target);
        assert_eq!(fs::read(target.join("cyantest.exe")).unwrap(), bytes);
        // 单文件下载不经过 zip 解压，但下载/校验/安装事件齐全。
        assert!(
            events
                .iter()
                .any(|event| matches!(event, InstallEvent::Downloading { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, InstallEvent::Extracting { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, InstallEvent::Installing { .. }))
        );

        // 合规 NOTICE 随包落盘（许可证、资产哈希、源码获取地址）。
        let notice = fs::read_to_string(target.join(NOTICE_FILE_NAME)).unwrap();
        assert!(notice.contains("cyantest"), "{notice}");
        assert!(notice.contains("GPL-3.0-or-later"), "{notice}");
        assert!(
            notice.contains(&downloader::sha256_bytes(&bytes)),
            "{notice}"
        );
        assert!(
            notice.contains("https://"),
            "NOTICE 应含源码/资产地址：{notice}"
        );

        // manifest 记录许可证与随包许可证文件。
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("cyantest").unwrap();
        assert_eq!(record.state, ComponentState::Installed);
        assert_eq!(record.license.as_deref(), Some("GPL-3.0-or-later"));
        assert!(
            record.license_files.contains(&NOTICE_FILE_NAME.to_string()),
            "{:?}",
            record.license_files
        );
        // staging/下载临时文件不残留。
        assert!(!installer.staging_root().read_dir().unwrap().any(|_| true));
    }

    #[test]
    fn mapped_archive_install_extracts_win64_subset_and_records_license_files() {
        let root = TempDir::new("installer-mapped");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = test_zip(&[
            ("flac-1.5.0-win/", b""),
            ("flac-1.5.0-win/Win32/flac.exe", b"win32-skip"),
            ("flac-1.5.0-win/Win64/flac.exe", b"flac64"),
            ("flac-1.5.0-win/Win64/metaflac.exe", b"meta64"),
            ("flac-1.5.0-win/Win64/libFLAC.dll", b"libflac"),
            ("flac-1.5.0-win/Win64/libFLAC++.dll", b"cxx-skip"),
            ("flac-1.5.0-win/COPYING.GPL", b"gpl-text"),
            ("flac-1.5.0-win/COPYING.Xiph", b"bsd-text"),
            ("flac-1.5.0-win/CHANGELOG.md", b"changelog-skip"),
        ]);
        fetcher.push_bytes(zip.clone());
        let spec = mapped_spec_for(&zip, "flactest");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let installed = installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        let target = deps.join("flactest/1.0.0");
        assert_eq!(installed.target, target);

        // 白名单内的 Win64 子路径被改名提取到安装目录根部；Win32/无关文件不落地。
        assert_eq!(fs::read(target.join("flac.exe")).unwrap(), b"flac64");
        assert_eq!(fs::read(target.join("metaflac.exe")).unwrap(), b"meta64");
        assert_eq!(fs::read(target.join("libFLAC.dll")).unwrap(), b"libflac");
        assert_eq!(fs::read(target.join("COPYING.GPL")).unwrap(), b"gpl-text");
        assert!(!target.join("Win64").exists());
        assert!(!target.join("Win32").exists());
        assert!(!target.join("libFLAC++.dll").exists());
        assert!(!target.join("CHANGELOG.md").exists());
        assert!(target.join(NOTICE_FILE_NAME).is_file());

        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("flactest").unwrap();
        assert_eq!(record.license.as_deref(), Some("GPL-2.0-or-later"));
        for expected in ["COPYING.GPL", "COPYING.Xiph", NOTICE_FILE_NAME] {
            assert!(
                record.license_files.iter().any(|file| file == expected),
                "{expected} 未记录：{:?}",
                record.license_files
            );
        }
    }

    #[test]
    fn direct_download_offline_import_copies_verified_file_and_keeps_user_asset() {
        let root = TempDir::new("installer-direct-offline");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let bytes = b"offline-single-exe".to_vec();
        let user_file = root.write("downloads/tool.exe", &bytes);
        let spec = direct_spec_for(&bytes, "toolpkg", "tool.exe");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let installed = installer
            .install(&spec, ComponentSource::Offline(&user_file), &mut |_| {})
            .unwrap();
        assert!(user_file.is_file(), "离线导入不得移动/删除用户文件");
        let target = deps.join("toolpkg/1.0.0");
        assert_eq!(installed.target, target);
        assert_eq!(fs::read(target.join("tool.exe")).unwrap(), bytes);
        assert_eq!(
            installed.sha256.as_deref(),
            Some(downloader::sha256_bytes(&bytes).as_str())
        );
        assert_eq!(fetcher.request_count(), 0, "离线导入不联网");
    }

    #[test]
    fn direct_download_checksum_mismatch_leaves_no_target() {
        let root = TempDir::new("installer-direct-badsha");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(b"tampered-bytes".to_vec());
        let expected = b"expected-bytes";
        let spec = direct_spec_for(expected, "badpkg", "bad.exe");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let error = installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(
                error,
                InstallError::Download(DownloadError::Sha256Mismatch { .. })
            ),
            "{error}"
        );
        assert!(!deps.join("badpkg/1.0.0").exists());
    }

    #[test]
    fn mapped_archive_invalid_mapping_is_rejected_before_touching_target() {
        let root = TempDir::new("installer-mapped-invalid");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = test_zip(&[("pkg/evil.exe", b"x")]);
        fetcher.push_bytes(zip.clone());
        let mut spec = mapped_spec_for(&zip, "mappedbad");
        spec.files = vec!["Win64/flac.exe=>../escape.exe".to_string()];
        spec.required_files = vec!["escape.exe".to_string()];
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let error = installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(
                error,
                InstallError::Archive(ArchiveError::InvalidMapping { .. })
            ),
            "{error}"
        );
        assert!(!deps.join("mappedbad/1.0.0").exists());
        assert!(!deps.join("escape.exe").exists());
    }

    #[test]
    fn unsupported_components_and_missing_checksums_are_rejected() {
        let root = TempDir::new("installer-unsupported");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        // libmmbd 是「从用户目录复制」，不能走在线 zip 流程。
        let libmmbd = manifest::fixed_component(libmmbd::ID).unwrap();
        let error = installer
            .install(&libmmbd, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, InstallError::UnsupportedComponent { .. }));

        // 在线组件缺少校验信息：拒绝安装（安全约束）。
        let zip = default_zip();
        let mut spec = spec_for(&zip, "testpkg");
        spec.sha256 = None;
        let error = installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, InstallError::MissingChecksum { .. }));
        assert_eq!(fetcher.request_count(), 0, "缺少校验信息时不得联网");
    }

    #[test]
    fn pending_components_lists_only_downloadable_not_installed() {
        let root = TempDir::new("installer-pending");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let ids: Vec<String> = installer
            .pending_components()
            .into_iter()
            .map(|spec| spec.id)
            .collect();
        let mut expected = vec!["mpv", "jre8", "cyanrip"];
        if cfg!(all(windows, target_arch = "x86_64")) {
            expected.push(manifest::FLAC_ID);
        }
        if manifest::ps_spec(manifest::REDUMPER_ID).is_some() {
            expected.extend(manifest::PS_IDS);
        }
        assert_eq!(ids, expected);
    }

    #[test]
    fn cleanup_staging_removes_leftovers() {
        let root = TempDir::new("installer-cleanup");
        let deps = root.mkdir("deps");
        let staging = deps.join(STAGING_DIR_NAME);
        fs::create_dir_all(staging.join("leftover-install")).unwrap();
        fs::write(staging.join("leftover.zip"), b"x").unwrap();
        let fetcher = MockFetcher::new();
        let installer = Installer::new(&fetcher, &deps);
        assert_eq!(installer.cleanup_staging().unwrap(), 2);
        assert_eq!(installer.cleanup_staging().unwrap(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_staging_does_not_follow_directory_symlink() {
        let root = TempDir::new("installer-cleanup-symlink");
        let deps = root.mkdir("deps");
        let outside = root.mkdir("outside");
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let staging = deps.join(STAGING_DIR_NAME);
        fs::create_dir_all(&staging).unwrap();
        let link = staging.join("linked-outside");
        // 无创建符号链接权限（非开发者模式/非管理员）时跳过：不影响其它断言。
        if std::os::windows::fs::symlink_dir(&outside, &link).is_err() {
            return;
        }
        let fetcher = MockFetcher::new();
        let installer = Installer::new(&fetcher, &deps);
        // 清理只应处理 staging 里的链接本身，绝不能顺着链接删掉 outside 的内容。
        let _ = installer.cleanup_staging();
        assert!(
            outside.join("keep.txt").is_file(),
            "cleanup_staging 不得跟随目录链接删除 staging 之外的文件"
        );
    }

    #[test]
    fn events_can_be_forwarded_through_mpsc_channel() {
        let root = TempDir::new("installer-channel");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        let zip = default_zip();
        fetcher.push_bytes(zip.clone());
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let (sender, receiver) = mpsc::channel();
        let mut sink = channel_sink(sender);
        installer
            .install(&spec, ComponentSource::Online, &mut sink)
            .unwrap();

        let events: Vec<InstallEvent> = receiver.try_iter().collect();
        assert!(matches!(events.first(), Some(InstallEvent::Started { .. })));
        assert!(matches!(
            events.last(),
            Some(InstallEvent::Installed { .. })
        ));
    }

    // ── LibMMBD 部署 ──────────────────────────────────────────────

    fn fake_makemkv(root: &TempDir, dll_bytes: &[u8]) -> PathBuf {
        let directory = root.mkdir("programfilesx86/MakeMKV");
        root.write("programfilesx86/MakeMKV/makemkvcon64.exe", b"stub");
        root.write("programfilesx86/MakeMKV/libmmbd64.dll", dll_bytes);
        directory
    }

    #[test]
    fn deploy_libmmbd_copies_idempotently_and_backs_up_old_version() {
        let root = TempDir::new("libmmbd-deploy");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let v2 = pe_dll(1);
        let v2_1 = pe_dll(2);
        let makemkv_dir = fake_makemkv(&root, &v2);

        let first = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap();
        assert!(first.copied);
        assert!(!first.already_in_place);
        assert_eq!(
            first.sha256.as_deref(),
            Some(downloader::sha256_bytes(&v2).as_str())
        );
        assert_eq!(first.bytes, Some(v2.len() as u64));
        assert_eq!(fs::read(mpv_dir.join(libmmbd::DLL_NAME)).unwrap(), v2);
        assert!(
            !mpv_dir.join(LIBMMBD_BACKUP_NAME).exists(),
            "首次部署无需备份"
        );

        // 第二次同样内容：幂等，不写入。
        let second = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap();
        assert!(second.already_in_place);
        assert!(!second.copied);

        // MakeMKV 升级：内容变化 → 替换并保留旧版本备份。
        fs::write(makemkv_dir.join(libmmbd::DLL_NAME), &v2_1).unwrap();
        let third = deploy_libmmbd_versioned(&mpv_dir, &makemkv_dir, Some("2.1.0")).unwrap();
        assert!(third.copied);
        assert_eq!(third.makemkv_version.as_deref(), Some("2.1.0"));
        assert_eq!(fs::read(mpv_dir.join(libmmbd::DLL_NAME)).unwrap(), v2_1);
        assert_eq!(
            fs::read(mpv_dir.join(LIBMMBD_BACKUP_NAME)).unwrap(),
            v2,
            "旧版本必须备份"
        );
    }

    #[test]
    fn deploy_libmmbd_rejects_non_x64_or_corrupt_source() {
        let root = TempDir::new("libmmbd-pe-check");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let makemkv_dir = root.mkdir("makemkv");

        // 损坏 PE（>10 KiB 随机字节，排除「太小」干扰）：无法确认架构 → 拒绝。
        root.write("makemkv/libmmbd64.dll", &vec![0xAB_u8; 11 * 1024 + 1]);
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(
            matches!(error, DeployError::SourceNotX64 { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("x64"));
        assert!(!mpv_dir.join(libmmbd::DLL_NAME).exists());

        // 32 位 x86 DLL（>10 KiB 且导出齐全，排除「太小/缺导出」干扰）→ 明确拒绝并报告架构。
        root.write(
            "makemkv/libmmbd64.dll",
            &pe_with_padded_exports(MACHINE_X86, libmmbd::AACS_REQUIRED_EXPORTS, 11 * 1024),
        );
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        match error {
            DeployError::SourceNotX64 { arch, .. } => assert!(arch.contains("x86"), "{arch}"),
            other => panic!("期望 SourceNotX64，实际 {other:?}"),
        }
        assert!(!mpv_dir.join(libmmbd::DLL_NAME).exists());

        // 合法 x64（含必需导出）才能部署。
        root.write("makemkv/libmmbd64.dll", &pe_dll(1));
        assert!(deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap().copied);
    }

    #[test]
    fn deploy_libmmbd_gate_rejects_invalid_sources_without_touching_existing_target() {
        let root = TempDir::new("libmmbd-gate-preserve");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let makemkv_dir = root.mkdir("makemkv");
        // 已部署的旧版目标：任何门禁失败都不得覆盖/删除它，也不得留下 `.bak`/临时文件。
        let existing = pe_dll(7);
        fs::write(mpv_dir.join(libmmbd::DLL_NAME), &existing).unwrap();

        // 1) <10 KiB：SourceTooSmall。
        root.write("makemkv/libmmbd64.dll", b"not-a-libmmbd");
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(
            matches!(error, DeployError::SourceTooSmall { bytes: 13, .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("拒绝部署"), "{error}");
        assert_target_unchanged(&mpv_dir, &existing);

        // 2) 损坏 PE（>10 KiB）：SourceNotX64。
        root.write("makemkv/libmmbd64.dll", &vec![0u8; 11 * 1024]);
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(
            matches!(error, DeployError::SourceNotX64 { .. }),
            "{error:?}"
        );
        assert_target_unchanged(&mpv_dir, &existing);

        // 3) x86 DLL（导出齐全但架构错误）：SourceNotX64 且错误含架构原因。
        root.write(
            "makemkv/libmmbd64.dll",
            &pe_with_padded_exports(MACHINE_X86, libmmbd::AACS_REQUIRED_EXPORTS, 11 * 1024),
        );
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        match &error {
            DeployError::SourceNotX64 { arch, .. } => assert!(arch.contains("x86"), "{arch}"),
            other => panic!("期望 SourceNotX64，实际 {other:?}"),
        }
        assert_target_unchanged(&mpv_dir, &existing);

        // 4) 缺 aacs_decrypt_unit 导出：MissingAacsExports（错误含缺失符号）。
        root.write(
            "makemkv/libmmbd64.dll",
            &libmmbd_dll_with_exports(&["aacs_open"]),
        );
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        match &error {
            DeployError::MissingAacsExports {
                missing,
                named_exports,
                ..
            } => {
                assert_eq!(missing, &vec!["aacs_decrypt_unit".to_string()]);
                assert_eq!(*named_exports, 1);
            }
            other => panic!("期望 MissingAacsExports，实际 {other:?}"),
        }
        assert!(error.to_string().contains("aacs_decrypt_unit"), "{error}");
        assert_target_unchanged(&mpv_dir, &existing);

        // 5) 合法 x64 PE（>10 KiB）但完全没有导出表：MissingAacsExports{named_exports:0}。
        let mut builder = PeBuilder::new(MACHINE_X64);
        builder.place(&vec![0u8; 11 * 1024], 4);
        root.write("makemkv/libmmbd64.dll", &builder.finish());
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(
            matches!(
                error,
                DeployError::MissingAacsExports {
                    named_exports: 0,
                    ..
                }
            ),
            "{error:?}"
        );
        assert_target_unchanged(&mpv_dir, &existing);

        // 6) 源缺失：SourceMissing，目标同样保持不变。
        fs::remove_file(makemkv_dir.join(libmmbd::DLL_NAME)).unwrap();
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(matches!(error, DeployError::SourceMissing(_)), "{error:?}");
        assert_target_unchanged(&mpv_dir, &existing);
    }

    /// 断言部署门禁失败后：现有目标字节未变、无 `.bak`、无残留临时文件。
    fn assert_target_unchanged(mpv_dir: &Path, expected: &[u8]) {
        let target = mpv_dir.join(libmmbd::DLL_NAME);
        assert_eq!(fs::read(&target).unwrap(), expected, "现有目标 DLL 被改动");
        assert!(
            !mpv_dir.join(LIBMMBD_BACKUP_NAME).exists(),
            "门禁失败不得产生 .bak 备份"
        );
        let leftovers: Vec<String> = fs::read_dir(mpv_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".libmmbd64.dll.new-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "门禁失败不得残留临时文件: {leftovers:?}"
        );
    }

    #[test]
    fn deploy_libmmbd_gate_runs_before_target_checks() {
        // R72「首行门禁」：源不合格时即使目标目录不存在，也先报源问题（且不创建目标目录）。
        let root = TempDir::new("libmmbd-gate-order");
        let mpv_dir = root.path().join("deps/mpv/missing");
        let makemkv_dir = root.mkdir("makemkv");
        root.write("makemkv/libmmbd64.dll", b"too-small");
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(
            matches!(error, DeployError::SourceTooSmall { .. }),
            "{error:?}"
        );
        assert!(!mpv_dir.exists(), "门禁失败不得创建/触碰目标目录");
    }

    #[test]
    fn deploy_libmmbd_versioned_report_records_source_structure() {
        let root = TempDir::new("libmmbd-report");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let dll = libmmbd_dll();
        let makemkv_dir = fake_makemkv(&root, &dll);

        let report = deploy_libmmbd_versioned_report(&mpv_dir, &makemkv_dir, Some("2.0.0"))
            .expect("合法 LibMMBD 夹具应部署成功");
        assert!(report.outcome.copied && !report.outcome.already_in_place);
        assert_eq!(report.outcome.bytes, Some(dll.len() as u64));
        assert_eq!(
            report.outcome.sha256.as_deref(),
            Some(report.source.sha256.as_str())
        );
        assert_eq!(report.source.arch, crate::deps::pe::PeArch::X64);
        assert_eq!(report.source.bytes, dll.len() as u64);
        assert_eq!(
            report.source.exports.named_exports,
            libmmbd::expected_exports().len()
        );
        assert!(report.source.has_required_exports());
        assert!(report.source.summary_zh().contains("aacs_open"));
        assert!(report.source.summary_zh().contains("aacs_decrypt_unit"));
        assert_eq!(fs::read(mpv_dir.join(libmmbd::DLL_NAME)).unwrap(), dll);

        // 幂等命中同样返回源结构报告（供命令层日志/诊断使用）。
        let again = deploy_libmmbd_versioned_report(&mpv_dir, &makemkv_dir, Some("2.0.0"))
            .expect("幂等部署应成功");
        assert!(again.outcome.already_in_place && !again.outcome.copied);
        assert_eq!(again.source.sha256, report.source.sha256);
        assert_eq!(
            again.source.exports.named_exports,
            report.source.exports.named_exports
        );
    }

    #[test]
    fn deploy_libmmbd_rejects_directory_target_and_keeps_backup() {
        let root = TempDir::new("libmmbd-target-dir");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let makemkv_dir = fake_makemkv(&root, &pe_dll(1));
        // 目标同名路径是目录：不能直接 rename 覆盖，必须明确报错（且不触碰目录）。
        let target_dir = mpv_dir.join(libmmbd::DLL_NAME);
        fs::create_dir_all(&target_dir).unwrap();
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert_eq!(error, DeployError::TargetNotFile(target_dir.clone()));
        assert!(target_dir.is_dir());

        // 目标换成旧文件 + 已有上一次备份：升级时必须用新备份原子覆盖旧备份，
        // 不能先把旧 `.bak` 删掉（否则替换失败会永久丢备份）。
        fs::remove_dir(&target_dir).unwrap();
        let old = pe_dll(2);
        fs::write(mpv_dir.join(libmmbd::DLL_NAME), &old).unwrap();
        fs::write(mpv_dir.join(LIBMMBD_BACKUP_NAME), b"stale-older-backup").unwrap();
        fs::write(makemkv_dir.join(libmmbd::DLL_NAME), &pe_dll(3)).unwrap();
        let outcome = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap();
        assert!(outcome.copied);
        assert_eq!(
            fs::read(mpv_dir.join(LIBMMBD_BACKUP_NAME)).unwrap(),
            old,
            "备份必须更新为上一版目标内容"
        );
    }

    #[test]
    fn deploy_libmmbd_errors_are_explicit() {
        let root = TempDir::new("libmmbd-deploy-errors");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let makemkv_dir = root.mkdir("makemkv");
        // 源 DLL 缺失。
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(matches!(error, DeployError::SourceMissing(_)));
        assert!(error.to_string().contains("libmmbd64.dll"));

        // 源 DLL 为 0 字节：门禁明确拒绝（SourceTooSmall，含字节数与安全下限）。
        root.write("makemkv/libmmbd64.dll", b"");
        let error = deploy_libmmbd(&mpv_dir, &makemkv_dir).unwrap_err();
        assert!(
            matches!(
                error,
                DeployError::SourceTooSmall {
                    bytes: 0,
                    min_bytes: libmmbd::MIN_SOURCE_BYTES,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("0 字节"));
        assert!(!mpv_dir.join(libmmbd::DLL_NAME).exists());

        // mpv 目录不存在（源合法，门禁通过后才报目标目录问题）。
        root.write("makemkv/libmmbd64.dll", &pe_dll(1));
        let error = deploy_libmmbd(&root.path().join("missing-mpv"), &makemkv_dir).unwrap_err();
        assert!(matches!(error, DeployError::TargetDirMissing(_)));
    }

    #[test]
    fn libmmbd_replacement_failure_hint_tells_user_to_close_mpv() {
        // 约定：mpv 占用 DLL 导致改名失败时，错误提示必须指导用户先退出 mpv。
        assert!(LIBMMBD_MPV_RUNNING_HINT.contains("退出 mpv"));
        let error = DeployError::Io(format!(
            "替换 x 失败：os error 5；{LIBMMBD_MPV_RUNNING_HINT}"
        ));
        assert!(error.to_string().contains("退出 mpv"));
    }

    #[test]
    fn installer_deploy_libmmbd_records_makemkv_version_in_manifest() {
        let root = TempDir::new("libmmbd-manifest");
        let deps = root.mkdir("deps");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let dll = pe_dll(9);
        let makemkv_dir = fake_makemkv(&root, &dll);
        let fetcher = MockFetcher::new();
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let mut events = Vec::new();
        let path = manifest::manifest_path(&deps);

        let outcome = installer
            .deploy_libmmbd(&mpv_dir, &makemkv_dir, Some("2.0.0"), &mut |event| {
                events.push(event)
            })
            .unwrap();
        assert!(outcome.copied);
        let manifest = Manifest::load(&path).unwrap();
        let record = manifest.status(libmmbd::ID).unwrap();
        assert_eq!(record.state, ComponentState::Installed);
        assert_eq!(record.version.as_deref(), Some("2.0.0"));
        assert_eq!(record.source, Some(InstallSource::Makemkv));
        assert_eq!(record.target.as_deref(), Some("mpv/0.42.0"));
        assert_eq!(
            record.sha256.as_deref(),
            Some(downloader::sha256_bytes(&dll).as_str())
        );
        assert_eq!(record.size, Some(dll.len() as u64));
        assert!(matches!(
            events.last(),
            Some(InstallEvent::Installed { .. })
        ));
        let first_manifest_bytes = fs::read(&path).unwrap();

        // 第二次部署：幂等，仍然成功且**不重写** manifest.json（R40 Nit：不重复算哈希/写盘）。
        let again = installer
            .deploy_libmmbd(&mpv_dir, &makemkv_dir, Some("2.0.0"), &mut |_| {})
            .unwrap();
        assert!(again.already_in_place);
        assert_eq!(
            fs::read(&path).unwrap(),
            first_manifest_bytes,
            "幂等命中不应重写 manifest.json（updatedAt 也不变）"
        );
    }

    #[test]
    fn deploy_libmmbd_missing_source_marks_manifest_failed() {
        let root = TempDir::new("libmmbd-manifest-failed");
        let deps = root.mkdir("deps");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let makemkv_dir = root.mkdir("makemkv"); // 没有 libmmbd64.dll
        let fetcher = MockFetcher::new();
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());

        let error = installer
            .deploy_libmmbd(&mpv_dir, &makemkv_dir, Some("2.0.0"), &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, InstallError::Deployment(_)));
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            manifest.status(libmmbd::ID).unwrap().state,
            ComponentState::Failed
        );
    }

    /// Major R73：已部署的 `libmmbd64.dll` 仍完好时，重部署失败（源门禁失败/占用）不得把
    /// 清单从 `Installed` 降级为 `Failed`，只记录警告并保留原安装信息。
    #[test]
    fn redeploy_failure_keeps_installed_when_deployed_dll_still_usable() {
        let root = TempDir::new("libmmbd-redeploy-preserve");
        let deps = root.mkdir("deps");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let dll = pe_dll(9);
        let makemkv_dir = fake_makemkv(&root, &dll);
        let fetcher = MockFetcher::new();
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let path = manifest::manifest_path(&deps);

        // 先成功部署一次（清单 Installed，目标 DLL 完好）。
        installer
            .deploy_libmmbd(&mpv_dir, &makemkv_dir, Some("2.0.0"), &mut |_| {})
            .unwrap();
        assert_eq!(
            Manifest::load(&path)
                .unwrap()
                .status(libmmbd::ID)
                .unwrap()
                .state,
            ComponentState::Installed
        );

        // 源 DLL 门禁失败（MakeMKV 升级到一半/文件损坏）：目标仍是完好旧 DLL。
        fs::write(makemkv_dir.join(libmmbd::DLL_NAME), b"corrupt-not-a-dll").unwrap();
        let error = installer
            .deploy_libmmbd(&mpv_dir, &makemkv_dir, Some("2.1.0"), &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, InstallError::Deployment(_)), "{error:?}");
        assert!(
            mpv_dir.join(libmmbd::DLL_NAME).is_file(),
            "旧 DLL 不得被删除"
        );

        let record = Manifest::load(&path)
            .unwrap()
            .status(libmmbd::ID)
            .cloned()
            .unwrap();
        assert_eq!(
            record.state,
            ComponentState::Installed,
            "重部署失败但目标 DLL 仍可用时不得降级为 Failed"
        );
        assert_eq!(record.version.as_deref(), Some("2.0.0"), "保留原安装版本");
        assert!(
            record.error.as_deref().unwrap_or("").contains("重部署失败"),
            "必须留下失败诊断：{:?}",
            record.error
        );

        // 目标 DLL 不可用（被删）→ 才允许降级 Failed（保持旧语义）。
        fs::remove_file(mpv_dir.join(libmmbd::DLL_NAME)).unwrap();
        let error = installer
            .deploy_libmmbd(&mpv_dir, &makemkv_dir, Some("2.1.0"), &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, InstallError::Deployment(_)));
        assert_eq!(
            Manifest::load(&path)
                .unwrap()
                .status(libmmbd::ID)
                .unwrap()
                .state,
            ComponentState::Failed
        );
    }

    #[test]
    fn force_reinstall_failure_keeps_previous_install_usable() {
        let root = TempDir::new("installer-force-fail-preserve");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let spec = spec_for(&zip, "testpkg");
        let path = manifest::manifest_path(&deps);
        // 先成功安装一次。
        let fetcher_ok = MockFetcher::new();
        fetcher_ok.push_bytes(zip.clone());
        let installer = Installer::with_options(&fetcher_ok, &deps, options_offline_retry());
        installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();
        assert!(deps.join("testpkg/1.0.0/app.exe").is_file());

        // 强制重装，但下载阶段就失败（根本没触碰目标目录）。
        let fetcher_bad = MockFetcher::new();
        fetcher_bad.push_error("connection reset");
        let failing = Installer::with_options(
            &fetcher_bad,
            &deps,
            InstallerOptions {
                force: true,
                ..options_single_attempt()
            },
        );
        let error = failing
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, InstallError::Download(_)), "{error:?}");

        // 旧安装仍然完好，清单必须保持 Installed（只把失败原因写进 error 字段）。
        assert_eq!(
            fs::read(deps.join("testpkg/1.0.0/app.exe")).unwrap(),
            b"app-binary"
        );
        let manifest = Manifest::load(&path).unwrap();
        let record = manifest.status("testpkg").unwrap();
        assert_eq!(
            record.state,
            ComponentState::Installed,
            "重装失败不得把完好的旧安装降级为 Failed"
        );
        assert_eq!(record.version.as_deref(), Some("1.0.0"));
        assert!(
            record.error.as_deref().unwrap_or("").contains("保留"),
            "{:?}",
            record.error
        );
    }

    #[test]
    fn force_reinstall_failure_without_prior_install_marks_failed() {
        let root = TempDir::new("installer-force-fail-fresh");
        let deps = root.mkdir("deps");
        let fetcher = MockFetcher::new();
        fetcher.push_error("dns failure");
        let zip = default_zip();
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(
            &fetcher,
            &deps,
            InstallerOptions {
                force: true,
                ..options_single_attempt()
            },
        );
        installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap_err();
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(
            manifest.status("testpkg").unwrap().state,
            ComponentState::Failed
        );
    }

    #[test]
    fn concurrent_installs_keep_all_manifest_records() {
        let root = TempDir::new("installer-concurrent");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let fetcher = MockFetcher::new();
        let ids: Vec<String> = (0..8).map(|index| format!("pkg{index}")).collect();
        for _ in &ids {
            fetcher.push_bytes(zip.clone());
        }
        // 所有组件字节相同（mock 队列按 FIFO 发放也能匹配各自的 SHA256），按 id 并发安装。
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = ids
                .iter()
                .map(|id| {
                    let fetcher = &fetcher;
                    let deps = &deps;
                    let zip = &zip;
                    scope.spawn(move || {
                        let spec = spec_for(zip, id);
                        let installer =
                            Installer::with_options(fetcher, deps, options_offline_retry());
                        installer
                            .install(&spec, ComponentSource::Online, &mut |_| {})
                            .map(|installed| installed.id)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("安装线程 panic"))
                .collect::<Vec<_>>()
        });
        assert!(results.iter().all(Result::is_ok), "{results:?}");

        // 并发「读-改-写」不得互相覆盖：8 条记录全部存在且为 Installed。
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        assert_eq!(manifest.components.len(), ids.len(), "并发安装丢失清单记录");
        for id in &ids {
            assert_eq!(
                manifest.status(id).map(|record| record.state),
                Some(ComponentState::Installed),
                "{id}"
            );
            assert!(deps.join(id).join("1.0.0/app.exe").is_file());
        }
    }

    #[test]
    fn reinstall_sharing_target_invalidates_deployed_libmmbd() {
        let root = TempDir::new("installer-shared-target");
        let deps = root.mkdir("deps");
        let mpv_dir = root.mkdir("deps/mpv/0.42.0");
        let now = SystemTime::now();
        let path = manifest::manifest_path(&deps);

        // 磁盘：mpv 包内文件 + 已部署的 libmmbd DLL；清单：mpv/jar/libmmbd 全部 Installed 且共目录。
        for (name, bytes) in [
            (mpv::MPV_EXE, b"mpv-exe".as_slice()),
            (mpv::J2SE_JAR, b"j2se-jar".as_slice()),
            (mpv::AWT_JAR, b"awt-jar".as_slice()),
            (libmmbd::DLL_NAME, b"deployed-dll".as_slice()),
        ] {
            fs::write(mpv_dir.join(name), bytes).unwrap();
        }
        let mut manifest = Manifest::new(now);
        for (id, version, target) in [
            ("mpv", Some("0.42.0"), "mpv/0.42.0"),
            (mpv::JAR_ID, Some(mpv::JAR_VERSION), "mpv/0.42.0"),
        ] {
            manifest
                .record_installed(
                    id,
                    InstalledInfo {
                        version: version.map(str::to_string),
                        size: None,
                        sha256: None,
                        source: InstallSource::Online,
                        target: Some(target.to_string()),
                        verified: Some(true),
                        trust_mode: Some(TrustMode::Pinned),
                        expected_sha256: None,
                        download_url: None,
                    },
                    now,
                )
                .unwrap();
        }
        manifest
            .record_deployed(
                libmmbd::ID,
                Some("2.0.0"),
                Some(&"cd".repeat(32)),
                Some(9),
                now,
            )
            .unwrap();
        manifest.save(&path).unwrap();

        // 强制重装 mpv：新 zip 含 mpv 包内文件，但不含外部部署进来的 libmmbd64.dll。
        let new_zip = test_zip(&[
            (mpv::MPV_EXE, b"mpv-exe-v2"),
            (mpv::J2SE_JAR, b"j2se-jar"),
            (mpv::AWT_JAR, b"awt-jar"),
        ]);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(new_zip.clone());
        let mut spec = spec_for(&new_zip, "mpv");
        spec.version = Some("0.42.0".to_string());
        spec.target = "mpv/0.42.0".to_string();
        spec.required_files = vec![
            mpv::MPV_EXE.to_string(),
            mpv::J2SE_JAR.to_string(),
            mpv::AWT_JAR.to_string(),
        ];
        let installer = Installer::with_options(
            &fetcher,
            &deps,
            InstallerOptions {
                force: true,
                ..options_offline_retry()
            },
        );
        installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap();

        assert!(
            !mpv_dir.join(libmmbd::DLL_NAME).exists(),
            "旧 DLL 应被目录替换清掉"
        );
        let load = Manifest::load(&path).unwrap();
        let libmmbd_record = load.status(libmmbd::ID).unwrap();
        assert_eq!(
            libmmbd_record.state,
            ComponentState::Missing,
            "同目录 libmmbd 必须随磁盘状态失效，不能仍显示 Installed"
        );
        assert!(
            libmmbd_record
                .error
                .as_deref()
                .unwrap_or("")
                .contains("重新部署"),
            "{:?}",
            libmmbd_record.error
        );
        assert_eq!(
            load.status(mpv::JAR_ID).unwrap().state,
            ComponentState::Installed,
            "同目录但文件仍在新包里的 BD-J jar 不应被误判失效"
        );
        assert_eq!(load.status("mpv").unwrap().state, ComponentState::Installed);
        assert_eq!(fs::read(mpv_dir.join(mpv::MPV_EXE)).unwrap(), b"mpv-exe-v2");
    }

    #[test]
    fn verifying_state_is_persisted_before_extraction() {
        let root = TempDir::new("installer-verifying-state");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let offline_zip = root.write("offline/testpkg.zip", &zip);
        let fetcher = MockFetcher::new();
        let spec = spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let path = manifest::manifest_path(&deps);
        let mut verifying_state = None;
        let mut extracting_state = None;

        installer
            .install_offline(&spec, &offline_zip, &mut |event| match &event {
                InstallEvent::Verifying { .. } => {
                    verifying_state = Manifest::load(&path)
                        .ok()
                        .and_then(|manifest| manifest.status("testpkg").map(|record| record.state));
                }
                InstallEvent::Extracting { .. } => {
                    extracting_state = Manifest::load(&path)
                        .ok()
                        .and_then(|manifest| manifest.status("testpkg").map(|record| record.state));
                }
                _ => {}
            })
            .unwrap();
        assert_eq!(
            verifying_state,
            Some(ComponentState::Verifying),
            "校验阶段必须先把 Verifying 落盘（崩溃恢复状态机）"
        );
        assert_eq!(
            extracting_state,
            Some(ComponentState::Verifying),
            "解压/安装阶段清单应保持 Verifying 中间态"
        );
        assert_eq!(
            Manifest::load(&path)
                .unwrap()
                .status("testpkg")
                .unwrap()
                .state,
            ComponentState::Installed
        );
    }

    #[test]
    fn install_error_sources_and_paths_are_classified() {
        // 错误分类：下载/校验/解压/清单错误必须暴露 source（命令层据此映射错误码）。
        let download = InstallError::Download(DownloadError::Transport("boom".to_string()));
        assert!(download.source().is_some());
        let verify = InstallError::Verify(DownloadError::SizeMismatch {
            expected: 2,
            actual: 1,
        });
        assert!(verify.source().is_some());
        let unsupported = InstallError::UnsupportedComponent {
            id: "libmmbd".to_string(),
            reason: "copy-from-user".to_string(),
        };
        assert!(unsupported.source().is_none());
        assert!(unsupported.to_string().contains("libmmbd"));
        // DeployError 变体区分「架构不符」与「目标类型不符」，便于命令层给出不同提示。
        let x64 = InstallError::Deployment(DeployError::SourceNotX64 {
            path: PathBuf::from(r"C:\Program Files (x86)\MakeMKV\libmmbd64.dll"),
            arch: "32 位 x86".to_string(),
        });
        assert!(x64.to_string().contains("x64"));
        let target_not_file =
            InstallError::Deployment(DeployError::TargetNotFile(PathBuf::from("x")));
        assert!(target_not_file.to_string().contains("不是普通文件"));
    }

    #[test]
    fn sanitize_for_filename_strips_path_separators() {
        assert_eq!(sanitize_for_filename("mpv"), "mpv");
        assert_eq!(sanitize_for_filename("../evil"), "___evil");
        assert_eq!(sanitize_for_filename(""), "component");
    }

    #[test]
    fn install_event_id_is_consistent() {
        let event = InstallEvent::Downloading {
            id: "mpv".to_string(),
            downloaded: 1,
            total: Some(2),
        };
        assert_eq!(event.id(), "mpv");
    }

    #[test]
    fn install_events_are_send_across_threads() {
        // 命令层可能把事件从后台线程转发到 UI：InstallEvent 必须 Send。
        let (sender, receiver) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            sender
                .send(InstallEvent::Started {
                    id: "mpv".to_string(),
                    version: None,
                })
                .unwrap();
        });
        handle.join().unwrap();
        assert!(matches!(
            receiver.try_recv().unwrap(),
            InstallEvent::Started { .. }
        ));
    }

    // ── R67：多源 fallback 与离线受控覆盖（全部 Mock，零网络）────────────────────

    /// 双源规格：`urls` = [上游（404/坏字节）, 自建镜像]。
    fn fallback_spec_for(zip: &[u8], id: &str) -> ComponentSpec {
        let mut spec = spec_for(zip, id);
        spec.urls = vec![
            manifest::AssetUrl {
                url: format!("https://upstream.example/{id}.zip"),
                role: manifest::AssetUrlRole::Upstream,
                enabled: true,
            },
            manifest::AssetUrl {
                url: format!("https://mirror.example/{id}.zip"),
                role: manifest::AssetUrlRole::Mirror,
                enabled: true,
            },
        ];
        spec
    }

    #[test]
    fn online_install_switches_to_mirror_and_records_used_url() {
        let root = TempDir::new("installer-fallback");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let fetcher = MockFetcher::new();
        // 上游 404（删链）→ 自动切镜像成功。
        fetcher.push_response(404, None, None, Vec::new(), None);
        fetcher.push_bytes(zip.clone());
        let spec = fallback_spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let mut fallbacks = Vec::new();
        let mut events = Vec::new();

        let installed = installer
            .install(&spec, ComponentSource::Online, &mut |event| {
                if let InstallEvent::MirrorFallback {
                    failed_url,
                    next_url,
                    error_kind,
                    ..
                } = &event
                {
                    fallbacks.push((failed_url.clone(), next_url.clone(), error_kind.clone()));
                }
                events.push(event);
            })
            .unwrap();

        assert_eq!(
            installed.used_url.as_deref(),
            Some("https://mirror.example/testpkg.zip")
        );
        assert_eq!(installed.mirror_attempts, 1);
        assert!(installed.verified);
        assert_eq!(installed.trust_mode, TrustMode::Pinned);
        assert_eq!(fallbacks.len(), 1);
        assert_eq!(fallbacks[0].2, "link_unavailable");
        assert_eq!(fetcher.request_count(), 2);

        // manifest 落盘：可信模式/实际命中源。
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("testpkg").unwrap();
        assert_eq!(record.verified, Some(true));
        assert_eq!(record.trust_mode, Some(TrustMode::Pinned));
        assert_eq!(
            record.download_url.as_deref(),
            Some("https://mirror.example/testpkg.zip")
        );
        assert_eq!(record.error, None);
    }

    #[test]
    fn all_mirrors_failed_reports_structured_error_and_attempts() {
        let root = TempDir::new("installer-fallback-fail");
        let deps = root.mkdir("deps");
        let zip = default_zip();
        let fetcher = MockFetcher::new();
        fetcher.push_response(404, None, None, Vec::new(), None);
        fetcher.push_response(500, None, None, Vec::new(), None);
        let spec = fallback_spec_for(&zip, "testpkg");
        let installer = Installer::with_options(&fetcher, &deps, options_single_attempt());
        let mut events = Vec::new();

        let error = installer
            .install(&spec, ComponentSource::Online, &mut |event| {
                events.push(event)
            })
            .unwrap_err();
        let InstallError::Download(DownloadError::AllMirrorsFailed { attempts }) = &error else {
            panic!("全部源失败必须返回 AllMirrorsFailed：{error:?}");
        };
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].error_kind, "link_unavailable");
        assert_eq!(error.error_kind(), Some("network_transient"));
        assert_eq!(error.mirror_attempts(), 2);

        // 终态 Failed 事件必须带结构化 errorKind + 已尝试源数（前端诊断卡片依赖）。
        let Some(InstallEvent::Failed {
            error_kind,
            mirror_attempts,
            ..
        }) = events
            .iter()
            .rev()
            .find(|event| matches!(event, InstallEvent::Failed { .. }))
        else {
            panic!("缺少 Failed 事件：{events:?}");
        };
        assert_eq!(error_kind.as_deref(), Some("network_transient"));
        assert_eq!(*mirror_attempts, 2);

        // manifest 同样记录 errorKind（依赖页无需解析中文即可分类）。
        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("testpkg").unwrap();
        assert_eq!(record.state, ComponentState::Failed);
        assert_eq!(record.error_kind.as_deref(), Some("network_transient"));
        assert!(!deps.join("testpkg/1.0.0").exists());
    }

    #[test]
    fn offline_override_marks_unverified_and_secondary_checks_hash() {
        let root = TempDir::new("installer-override");
        let deps = root.mkdir("deps");
        // 用户自备 zip：内容与固定清单不同（固定清单哈希是随机 64 位 hex），但 app.exe 是 x64 PE。
        let zip = test_zip(&[("app.exe", &fake_pe(MACHINE_X64)[..])]);
        let user_zip = root.write("downloads/custom.zip", &zip);
        let mut spec = spec_for(&zip, "testpkg");
        spec.sha256 = Some("11".repeat(32)); // 与用户文件不一致的固定哈希
        let fetcher = MockFetcher::new(); // 覆盖安装也不得联网
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let actual = downloader::sha256_bytes(&zip);

        let installed = installer
            .install_offline_override(&spec, &user_zip, &actual, &mut |_| {})
            .unwrap();
        assert!(!installed.verified, "用户覆盖必须标记未校验");
        assert_eq!(installed.trust_mode, TrustMode::UserOverride);
        assert_eq!(installed.sha256.as_deref(), Some(actual.as_str()));
        assert_eq!(fetcher.request_count(), 0, "受控覆盖不得联网");
        assert!(user_zip.is_file(), "不得移动/删除用户文件");

        let manifest = Manifest::load(&manifest::manifest_path(&deps)).unwrap();
        let record = manifest.status("testpkg").unwrap();
        assert_eq!(record.verified, Some(false));
        assert_eq!(record.trust_mode, Some(TrustMode::UserOverride));
        assert_eq!(record.expected_sha256, Some("11".repeat(32)));
        assert_eq!(record.sha256.as_deref(), Some(actual.as_str()));
        assert_eq!(record.source, Some(InstallSource::Offline));
        // 随包 NOTICE 明确写出「未校验（自定义覆盖）」，避免被误当成已校验安装。
        let notice = fs::read_to_string(deps.join("testpkg/1.0.0").join(NOTICE_FILE_NAME)).unwrap();
        assert!(notice.contains("未校验"), "{notice}");
        assert!(
            notice.contains(TrustMode::UserOverride.as_str()),
            "{notice}"
        );

        // 确认哈希与文件实际哈希不一致 → 拒绝（防确认后文件被替换/前端误传）。
        let mut next = spec.clone();
        next.version = Some("2.0.0".to_string());
        next.target = "testpkg/2.0.0".to_string();
        let error = installer
            .install_offline_override(&next, &user_zip, &"22".repeat(32), &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(error, InstallError::OverrideMismatch { .. }),
            "{error}"
        );
        assert!(!deps.join("testpkg/2.0.0").exists());
    }

    #[test]
    fn offline_override_still_requires_x64_pe() {
        let root = TempDir::new("installer-override-pe");
        let deps = root.mkdir("deps");
        // 32 位/损坏的 app.exe：即使用户覆盖哈希也必须拒绝（底线检查不可跳过）。
        let zip = test_zip(&[("app.exe", &fake_pe(MACHINE_X86)[..])]);
        let user_zip = root.write("downloads/x86.zip", &zip);
        let mut spec = spec_for(&zip, "testpkg");
        spec.sha256 = Some("33".repeat(32));
        let fetcher = MockFetcher::new();
        let installer = Installer::with_options(&fetcher, &deps, options_offline_retry());
        let actual = downloader::sha256_bytes(&zip);

        let error = installer
            .install_offline_override(&spec, &user_zip, &actual, &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(error, InstallError::InvalidPeArchitecture { .. }),
            "{error}"
        );
        assert_eq!(error.error_kind(), Some("html_or_invalid_format"));
        assert!(!deps.join("testpkg/1.0.0").exists());
        assert!(user_zip.is_file());
    }
}
