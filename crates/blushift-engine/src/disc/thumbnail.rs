//! 抓取页逐轨画面缩略图（R110）：**单 mpv 会话**抽帧 + 磁盘缓存 + 设备租约。
//!
//! ## 目标
//! 标题列表只能看到时长/大小/mpls，无法区分「菜单循环/假 playlist/花絮」等假轨。本模块用
//! 随包 mpv（或用户自定义 mpv，复用 player 的路径解析/冒烟/回退）打开**单个标题**，seek 到
//! 指定时间点截图，返回 `data:` URL 供前端 160×90 展示；不抓轨、不改动任何媒体文件。
//!
//! ## 一次批次 = 一个 mpv 会话（R110 用户细化要求）
//! AACS 2.0 的握手/解密初始化在 mpv 启动 + 首次 `loadfile` 时完成（约 3–10s）；若每帧/每轨
//! 都新起 mpv，20 条标题就会反复握手（数十秒到数分钟）。因此本模块的批量接口：
//!
//! 1. 启动**一次** `mpv --idle` + 命名管道 IPC（[`crate::mpv::MpvController`]，端口/管道名由
//!    mpv 模块随机生成，无鉴权但不落日志）；
//! 2. 同一会话内按标题顺序 `loadfile bd://mpls/<N>`（DVD 为 `dvd://<title>`），seek 到目标
//!    秒 + `screenshot-to-file`，命中缓存则完全不碰 mpv；
//! 3. 批次结束（成功/失败/取消/超时）统一 `quit`，RAII 释放设备租约。
//!
//! 单帧 IPC 序列：
//! `loadfile` → 等 `file-loaded` → `set_property pause=true` → `seek <pos> absolute` →
//! 轮询 `time-pos` ≥ pos-0.5 → 等 1.2s 稳定 → `screenshot-to-file <tmp.jpg> video` →
//! 轮询文件非空 → 下一条。
//!
//! ## 时间点策略（默认 25%）
//! - 单帧（默认）：`duration × 25%`；时长未知时回退 10s；
//! - 三帧（可疑长轨，前端触发）：20% / 50% / 80%，同一会话内完成；
//! - 前端可显式指定任意 `positionSeconds`（首帧 0 / 10s / 25% / 50% / 80% 等）。
//!
//! ## 缓存
//! `%LOCALAPPDATA%\Blushift\cache\title-thumbs\<key>.jpg`（便携布局回退
//! `<exe>\data\cache\title-thumbs`）。key = 来源/标题/播放列表/时间点的 SHA-256 截断 +
//! 盘片/标题布局前缀。只读查询不探测来源、不申请租约、不启动 mpv；无身份时不复用磁盘缓存。
//!
//! ## 安全边界
//! - **固定 mpv 参数**：参数由本模块生成（`--no-config --no-input-terminal --no-osc
//!   --no-audio --window-minimized=no --geometry=1x1+0+0 --screenshot-sw=yes
//!   --screenshot-format=jpg …`），标题/时间点只以数字
//!   拼接，路径参数经绝对路径 + NUL/换行/前导 `-` 校验后作为**单个 argv**，不接受任何前端
//!   参数注入；`loadfile` URL 只由白名单前缀（`bd://mpls/<digits>` / `dvd://<digits>`）构造；
//! - 物理盘/dev 在抽帧期间持有该盘 `playback` 设备租约（同盘播放/抓取/探测 → `[DRIVE_BUSY]`，
//!   可复制），批次结束/失败/取消/panic 展开都经 RAII 释放；
//! - 单批次/单帧有超时（[`BATCH_TIMEOUT`] / [`FIRST_LOAD_TIMEOUT`] /
//!   [`SUBSEQUENT_LOAD_TIMEOUT`] / [`SEEK_TIMEOUT`] / [`SCREENSHOT_TIMEOUT`]），到点终止会话；
//!   首帧给 60s：真机 UHD + LibMMBD 的 AACS2 首次握手可能 >20s（主播放器也是等，只是没有
//!   加载超时），15s 会稳定误报；加载超时错误带 `last_event` + mpv 日志尾部便于定位；
//! - 截图按 [`SCREENSHOT_FLAGS_FALLBACK`]（`video` → `window` → `subtitles`）回退，失败错误
//!   保留 mpv 原文/最后事件（真机 gpu-next 最小化窗口下 `screenshot-to-file` 会
//!   `error running command`，已改为 1×1 窗口 + `--screenshot-sw=yes`）；
//! - 输出图片上限 [`MAX_IMAGE_BYTES`]（200KB，供 `data:` URL 直接展示，避免 CSP/远程图）；
//! - 失败一律 `[THUMBNAIL_*]` 结构化错误，**不影响标题列表**；UHD 缺少 LibMMBD 时明确报错。
//!
//! ## 测试边界
//! 单测通过 [`ThumbnailSessionFactory`] 注入 fake 会话（记录 IPC 调用顺序、模拟超时/失败/
//! 取消），**不启动真实 mpv、不访问光驱、不联网**；生产 [`MpvSessionFactory`] 由真机验证清单
//! 覆盖。三帧相似度比较在前端 canvas 上做（dHash），本模块只负责提供三帧 dataURL。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::deps::env::ProbeEnv;
use crate::drive_lease::{DriveLeaseManager, LeaseKind, LeasePolicy, parse_drive_root};
use crate::makemkv::runner::{CancelFlag, Clock};
use crate::mpv::ipc::EndFileReason;
use crate::mpv::{DEFAULT_PIPE_CONNECT_TIMEOUT, MpvController, MpvEvent, SpawnOptions};

// ─── 常量 ────────────────────────────────────────────────────────────────────

/// 默认抽帧时间点（占标题时长比例；R110 用户细化：25%，不是 10s）。
pub const DEFAULT_POSITION_FRACTION: f64 = 0.25;
/// 时长未知时默认抽帧秒数（无法计算 25% 的兜底，明确标注而非猜测时长）。
pub const DEFAULT_POSITION_FALLBACK_SECONDS: u32 = 10;
/// 可疑长轨三帧时间点（占标题时长比例）。
pub const SUSPICIOUS_FRAME_FRACTIONS: [f64; 3] = [0.20, 0.50, 0.80];
/// 单个时间点上限（10 小时；超出视为非法请求而不是静默截断）。
pub const MAX_POSITION_SECONDS: u32 = 36_000;
/// 单条请求最多标题数（一次会话可处理；超出由前端分批）。
pub const MAX_ITEMS_PER_BATCH: usize = 40;
/// 单条请求最多帧数（40 标题 × 3 帧 = 120）。
pub const MAX_FRAMES_PER_BATCH: usize = 120;
/// 单标题最多帧数（三帧比对；更多请分批）。
pub const MAX_FRAMES_PER_ITEM: usize = 3;
/// 单张图片上限（`data:` URL 直接展示；超过明确报错，不降采样重试）。
pub const MAX_IMAGE_BYTES: usize = 200 * 1024;
/// 缓存 key 里客户端前缀的长度上限。
pub const MAX_CLIENT_CACHE_KEY_LEN: usize = 64;
/// mpv 会话启动（管道就绪）超时。
pub const SESSION_CONNECT_TIMEOUT: Duration = DEFAULT_PIPE_CONNECT_TIMEOUT;
/// **首帧** `loadfile` 到 `file-loaded` 的超时。
///
/// 真机 R110（UHD + LibMMBD）：15s 稳定失败 `[THUMBNAIL_TIMEOUT] 未收到 file-loaded`，而主播放器
/// 用同一盘/同 mpv 可以正常播放菜单——主播放器**没有加载超时**，只是在等 AACS 2.0 首次握手 +
/// UHD mpls 打开（libmmbd 拉起 MakeMKV 引擎，实测可 >20s）。单批次只做一次 AACS/进程启动，
/// 首帧给 60s；后续标题复用同一会话，30s 足够（仍可随时取消/批次超时兜底）。
pub const FIRST_LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// 后续标题 `loadfile` 超时（同一 mpv 会话、同一盘，已建立解密会话；仍留余量）。
pub const SUBSEQUENT_LOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// seek 后等待 `time-pos` 到位的超时（UHD 4K 盘 seek 可能较慢）。
pub const SEEK_TIMEOUT: Duration = Duration::from_secs(15);
/// `screenshot-to-file` 后等待文件落盘的超时。
pub const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(5);
/// 单批次整体超时：首帧最多 60s（AACS/libmmbd 握手）+ 多标题/多帧；10 分钟是「防挂死」上限，
/// 批次可随时取消（`disc_title_thumbnail_cancel`），取消/失败都统一 quit mpv 并释放租约。
pub const BATCH_TIMEOUT: Duration = Duration::from_secs(600);
/// 空闲补图最多两个本地标题，各等 1.2s 稳定；五秒后停止等待，不沿用手动批次的长超时。
pub const BACKGROUND_TIMEOUT: Duration = Duration::from_secs(5);
const BACKGROUND_MAX_TITLES: usize = 2;
/// 轮询间隔（IPC 属性/文件落盘检查）。
pub const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// seek 后画面稳定等待（避免截到 seek 中间帧）。
pub const SEEK_SETTLE: Duration = Duration::from_millis(1200);
/// 缓存图片扩展名（固定 jpg；`screenshot-to-file` 按扩展名决定格式）。
pub const CACHE_EXTENSION: &str = "jpg";
/// 缓存图片 MIME。
pub const CACHE_MIME: &str = "image/jpeg";
/// 缩略图缓存根相对 `%LOCALAPPDATA%\Blushift` 的子路径。
pub const CACHE_SUBDIR: [&str; 2] = ["cache", "title-thumbs"];

// ─── 数据类型 ────────────────────────────────────────────────────────────────

/// 光盘媒体类型（决定 mpv URL：`bd://mpls/<N>` vs `dvd://<title>`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThumbnailMedia {
    /// 蓝光 / UHD（`bd://mpls/<N>` + `--bluray-device`）。
    BluRay,
    /// DVD（`dvd://<title>` + `--dvd-device`）。
    Dvd,
}

impl ThumbnailMedia {
    /// 稳定小写标签（缓存 key/日志）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BluRay => "bd",
            Self::Dvd => "dvd",
        }
    }
}

/// 已校验的媒体来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbnailSource {
    /// 物理光驱（占设备租约）。
    Optical {
        /// 大写盘符。
        drive: char,
    },
    /// ISO 镜像（不占设备租约；`--bluray-device`/`--dvd-device` 指向文件）。
    Iso {
        /// 绝对路径。
        path: PathBuf,
    },
    /// 已 dump 的 BDMV/VIDEO_TS 目录（不占设备租约）。
    File {
        /// 绝对路径。
        path: PathBuf,
    },
    /// OS 设备名（可解析盘符时占租约；`/dev/sr0` 等非盘符形式不占）。
    Dev {
        /// 设备名（如 `F:` / `\\.\F:` / `/dev/sr0`）。
        device: String,
        /// 可解析出的盘符。
        drive: Option<char>,
    },
}

impl ThumbnailSource {
    /// 可关联的设备租约盘符（物理盘/dev；ISO/目录为 `None`）。
    pub fn lease_letter(&self) -> Option<char> {
        match self {
            Self::Optical { drive } => Some(*drive),
            Self::Iso { .. } | Self::File { .. } => None,
            Self::Dev { drive, .. } => *drive,
        }
    }

    /// mpv `--bluray-device` / `--dvd-device` 的取值（`F:` 或绝对路径/设备名）。
    pub fn device_arg(&self) -> String {
        match self {
            Self::Optical { drive } => format!("{drive}:"),
            Self::Iso { path } | Self::File { path } => path.display().to_string(),
            Self::Dev { device, .. } => device.clone(),
        }
    }

    /// 展示/缓存 key 用的稳定短标签（**不含**长路径，避免文件名超长）。
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Optical { .. } => "disc",
            Self::Iso { .. } => "iso",
            Self::File { .. } => "file",
            Self::Dev { .. } => "dev",
        }
    }

    /// 用于缓存 key 的来源身份（盘符或完整路径；只进 SHA-256，不直接进文件名）。
    fn identity(&self) -> String {
        match self {
            Self::Optical { drive } => format!("drive:{drive}"),
            Self::Iso { path } | Self::File { path } => {
                format!("path:{}", path.to_string_lossy())
            }
            Self::Dev { device, .. } => format!("dev:{device}"),
        }
    }

    /// 诊断文案（事件/结果展示）。
    pub fn label(&self) -> String {
        match self {
            Self::Optical { drive } => format!("光驱 {drive}:"),
            Self::Iso { path } => format!("ISO {}", path.display()),
            Self::File { path } => format!("目录 {}", path.display()),
            Self::Dev { device, .. } => format!("设备 {device}"),
        }
    }
}

/// 一帧的抽帧计划（已校验、可缓存、可构造 mpv URL）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FramePlan {
    /// 标题 id（前端标题表主键；缓存 key/事件归属用）。
    pub title_id: u32,
    /// 蓝光源 playlist 编号（DVD 为 `None`）。
    pub source_mpls: Option<u32>,
    /// 交给 `loadfile` 的 URL（`bd://mpls/<N>` / `dvd://<title>`）。
    pub url: String,
    /// 抽帧时间点（秒，绝对位置）。
    pub position_seconds: u32,
    /// 缓存未命中默认帧时，用于查找曾手动生成的预设帧。
    pub duration_seconds: Option<u32>,
    /// 磁盘缓存 key（文件名，不含目录与扩展名）。
    pub cache_key: String,
}

/// 一批缩略图的完整计划（一个 mpv 会话）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPlan {
    /// 只读本地 JPEG，未命中不得转入播放器。
    pub cache_only: bool,
    /// 仅允许固定磁盘上的非 UHD 镜像/目录，失败或超时立即结束。
    pub background: bool,
    /// 媒体来源。
    pub source: ThumbnailSource,
    /// 媒体类型（BD/DVD）。
    pub media: ThumbnailMedia,
    /// 前端 UHD 提示（复用 libmmbd 预检；不只是否加密的权威判定）。
    pub uhd: bool,
    /// 是否所有帧都带显式时间点；仅用于诊断文案。
    pub explicit_positions: bool,
    /// 前端提供的缓存前缀（已校验的 ASCII 安全串；只作为 key 的可读前缀）。
    pub client_cache_key: Option<String>,
    /// 帧列表（按请求顺序，已去重）。
    pub frames: Vec<FramePlan>,
}

// ─── 请求 DTO ────────────────────────────────────────────────────────────────

/// 单个标题的抽帧请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TitleThumbnailItemRequest {
    /// 标题 id（`DiscTitleDto.id`）。
    pub title_id: u32,
    /// 蓝光源 playlist 编号（`sourceMpls`）；DVD 标题不填。
    pub source_mpls: Option<u32>,
    /// 标题时长（秒；默认 25% 时间点需要；未知时回退 10s）。
    pub duration_seconds: Option<u32>,
    /// 显式抽帧时间点（秒，绝对位置；按顺序最多 3 个）。
    ///
    /// 为空 = 用默认 25%（或时长未知时的 10s）——**由后端计算**，前端不需要猜。
    pub positions_seconds: Vec<u32>,
}

/// 批量缩略图请求（`disc_title_thumbnails`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TitleThumbnailsRequest {
    /// 只查缓存。即使全部未命中也不能启动播放器或访问媒体。
    pub cache_only: bool,
    /// 空闲自动补图；只接受小批默认单帧。
    pub background: bool,
    /// 关联进度与发起端，防止旧批次迟到事件污染新盘。
    pub request_id: Option<String>,
    /// 来源种类：`disc` / `iso` / `file` / `dev`。
    pub source_kind: Option<String>,
    /// 物理光驱盘符（`disc` 必填）。
    pub drive: Option<String>,
    /// ISO/BDMV 绝对路径（`iso`/`file` 必填），或 `dev` 设备名。
    pub path: Option<String>,
    /// 媒体类型提示（`blu_ray` / `dvd`；来自 `titles.disc.mediaKind`）。
    pub media_kind: Option<String>,
    /// UHD 提示（来自前端对 2160p/HEVC 的判定）：为 true 时预检 LibMMBD。
    pub uhd: Option<bool>,
    /// 客户端缓存前缀（可选；只接受 ASCII 安全字符，后端仍以完整字段派生 key）。
    pub cache_key: Option<String>,
    /// 标题/时间点列表（1..=40 个标题、≤120 帧）。
    pub items: Vec<TitleThumbnailItemRequest>,
}

// ─── 错误码 ──────────────────────────────────────────────────────────────────

/// 稳定错误码（`[CODE]` 前缀由错误文本携带，前端可复制）。
pub mod codes {
    /// 请求参数非法。
    pub const INVALID_REQUEST: &str = "THUMBNAIL_INVALID_REQUEST";
    /// 已有缩略图批次在运行。
    pub const BUSY: &str = "THUMBNAIL_BUSY";
    /// mpv 路径解析失败/不可用。
    pub const MPV_MISSING: &str = "THUMBNAIL_MPV_MISSING";
    /// UHD 需要 LibMMBD 但 mpv 目录没有。
    pub const LIBMMBD_MISSING: &str = "THUMBNAIL_LIBMMBD_MISSING";
    /// mpv 会话启动/握手失败。
    pub const SESSION_FAILED: &str = "THUMBNAIL_SESSION_FAILED";
    /// 标题加载失败（loadfile/超时）。
    pub const LOAD_FAILED: &str = "THUMBNAIL_LOAD_FAILED";
    /// 加载标题超时（未收到 `file-loaded`；附 `last_event`/mpv 日志尾部诊断）。
    ///
    /// 与 [`TIMEOUT`]（截图/seek/批次超时）区分：真机上 UHD AACS2 首次握手较慢时报这个码，
    /// 错误文本包含 mpv 最后事件与 stderr 尾部，便于判断是握手慢、盘片错误还是会话无响应。
    pub const LOAD_TIMEOUT: &str = "THUMBNAIL_LOAD_TIMEOUT";
    /// 截图失败。
    pub const CAPTURE_FAILED: &str = "THUMBNAIL_CAPTURE_FAILED";
    /// 抽帧/加载/批次超时。
    pub const TIMEOUT: &str = "THUMBNAIL_TIMEOUT";
    /// mpv 没有输出图片。
    pub const NO_OUTPUT: &str = "THUMBNAIL_NO_OUTPUT";
    /// 输出图片超过大小上限。
    pub const TOO_LARGE: &str = "THUMBNAIL_TOO_LARGE";
    /// 本地读写失败（缓存目录/临时文件）。
    pub const IO_FAILED: &str = "THUMBNAIL_IO_FAILED";
    /// 没有活动的缩略图批次（取消失败/幂等提示）。
    pub const NO_ACTIVE_BATCH: &str = "THUMBNAIL_NO_ACTIVE_BATCH";
}

/// 构造 `[CODE] 中文说明` 错误文本。
fn coded(code: &str, message: impl AsRef<str>) -> String {
    format!("[{code}] {}", message.as_ref())
}

// ─── 请求解析（纯函数；单测覆盖）────────────────────────────────────────────

/// 计算默认抽帧时间点：`duration × 25%`；时长未知回退 10s。
///
/// 对极短标题保证落在 [0, duration-1] 内（避免 seek 到末尾无画面）。
pub fn default_position_seconds(duration_seconds: Option<u32>) -> u32 {
    match duration_seconds {
        Some(duration) if duration > 0 => {
            let computed = (f64::from(duration) * DEFAULT_POSITION_FRACTION).round();
            let upper = duration.saturating_sub(1);
            (computed.max(0.0) as u32).min(upper)
        }
        // 0 / 未知：无法计算 25%，用固定 10s 并在文案说明（不伪造时长）。
        _ => DEFAULT_POSITION_FALLBACK_SECONDS,
    }
}

/// 按比例计算时间点（三帧 20/50/80% 与前端预设共用）。
///
/// `duration` 未知时返回 `None`（比例时间点无法安全计算，调用方应禁用该预设）。
pub fn fraction_position_seconds(duration_seconds: Option<u32>, fraction: f64) -> Option<u32> {
    let duration = duration_seconds.filter(|value| *value > 0)?;
    let fraction = fraction.clamp(0.0, 0.99);
    let computed = (f64::from(duration) * fraction).round();
    Some((computed.max(0.0) as u32).min(duration.saturating_sub(1)))
}

/// 解析/校验批量请求（绝不猜测映射；错误带 `[THUMBNAIL_INVALID_REQUEST]`）。
pub fn parse_batch_request(request: &TitleThumbnailsRequest) -> Result<BatchPlan, String> {
    let invalid = |message: String| coded(codes::INVALID_REQUEST, message);
    if let Some(id) = request.request_id.as_deref() {
        validate_client_cache_key(id)?;
    }
    if request.background && (request.cache_only || request.uhd == Some(true)
        || request.items.len() > BACKGROUND_MAX_TITLES
        || request.items.iter().any(|item| !item.positions_seconds.is_empty()))
    {
        return Err(invalid("自动补图仅支持非 UHD 来源的至多两个默认单帧".to_string()));
    }
    let source_kind = request
        .source_kind
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid("缺少 sourceKind：只接受 disc / iso / file / dev".to_string()))?
        .to_ascii_lowercase();

    let drive_value = request
        .drive
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let path_value = request
        .path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let source = match source_kind.as_str() {
        "disc" => {
            if path_value.is_some() {
                return Err(invalid(
                    "sourceKind=disc 时不能同时提供 path（请用 drive 传盘符）".to_string(),
                ));
            }
            let drive = drive_value.ok_or_else(|| {
                invalid("sourceKind=disc 时必须提供 drive（如 \"F\" / \"F:\"）".to_string())
            })?;
            let letter = parse_drive_root(drive).ok_or_else(|| {
                invalid(format!(
                    "非法盘符 {drive:?}：只接受 A-Z 字母，可带冒号（如 \"F\" / \"F:\"）"
                ))
            })?;
            ThumbnailSource::Optical { drive: letter }
        }
        "iso" => {
            if drive_value.is_some() {
                return Err(invalid(
                    "sourceKind=iso 时不能同时提供 drive（ISO 不占设备租约）".to_string(),
                ));
            }
            let path = path_value.ok_or_else(|| {
                invalid("sourceKind=iso 时必须提供 ISO 绝对路径 path".to_string())
            })?;
            ThumbnailSource::Iso {
                path: validate_absolute_path(path, false, "ISO 文件", request)?,
            }
        }
        "file" => {
            if drive_value.is_some() {
                return Err(invalid(
                    "sourceKind=file 时不能同时提供 drive（BDMV/VIDEO_TS 目录不占设备租约）"
                        .to_string(),
                ));
            }
            let path = path_value.ok_or_else(|| {
                invalid("sourceKind=file 时必须提供 BDMV/VIDEO_TS 目录绝对路径 path".to_string())
            })?;
            ThumbnailSource::File {
                path: validate_absolute_path(path, true, "BDMV/VIDEO_TS 目录", request)?,
            }
        }
        "dev" => {
            let device = path_value.or(drive_value).ok_or_else(|| {
                invalid(
                    "sourceKind=dev 时必须提供 path（设备名，如 \"F:\" / \"\\\\.\\F:\"）"
                        .to_string(),
                )
            })?;
            validate_device_name(device)?;
            let letter = parse_drive_root(device);
            let device = match letter {
                Some(letter) => format!("{letter}:"),
                None => device.to_string(),
            };
            ThumbnailSource::Dev {
                device,
                drive: letter,
            }
        }
        other => {
            return Err(invalid(format!(
                "不支持的 sourceKind {other:?}：只接受 disc / iso / file / dev"
            )));
        }
    };

    if request.background && !matches!(source, ThumbnailSource::Iso { .. } | ThumbnailSource::File { .. }) {
        return Err(invalid("物理光驱和设备仅支持手动抽帧".to_string()));
    }
    let client_cache_key = match request
        .cache_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => Some(validate_client_cache_key(value)?),
        None => None,
    };

    if request.items.is_empty() {
        return Err(invalid(
            "items 不能为空：至少需要一个标题的抽帧请求".to_string(),
        ));
    }
    if request.items.len() > MAX_ITEMS_PER_BATCH {
        return Err(invalid(format!(
            "items 过多（{} 个；单批次最多 {MAX_ITEMS_PER_BATCH} 个标题）",
            request.items.len()
        )));
    }

    let media_hint = match request
        .media_kind
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => None,
        Some(kind) => match kind.to_ascii_lowercase().as_str() {
            "blu_ray" | "bluray" | "bd" | "uhd_blu_ray" | "uhdbluray" | "uhd" => {
                Some(ThumbnailMedia::BluRay)
            }
            "dvd" => Some(ThumbnailMedia::Dvd),
            other => {
                return Err(invalid(format!(
                    "不支持的 mediaKind {other:?}：只接受 blu_ray / dvd（CD 不支持缩略图）"
                )));
            }
        },
    };

    let any_mpls = request.items.iter().any(|item| item.source_mpls.is_some());
    let media = match media_hint {
        Some(media) => media,
        // 未给提示：全部标题都有 mpls → 蓝光；全部没有 → DVD（不做混合猜测）。
        None if any_mpls => ThumbnailMedia::BluRay,
        None => ThumbnailMedia::Dvd,
    };
    let uhd = request.uhd.unwrap_or(false);
    if uhd && media == ThumbnailMedia::Dvd {
        return Err(invalid(
            "uhd=true 只适用于蓝光/UHD 来源（DVD 没有 AACS2/LibMMBD 依赖）".to_string(),
        ));
    }

    let mut frames: Vec<FramePlan> = Vec::new();
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    let mut explicit_positions = true;
    for item in &request.items {
        if item.title_id > 9_999 {
            return Err(invalid(format!(
                "titleId 超出范围：{}（0–9999）",
                item.title_id
            )));
        }
        if let Some(mpls) = item.source_mpls {
            if mpls > 99_999 {
                return Err(invalid(format!("sourceMpls 超出范围：{mpls}（0–99999）")));
            }
        }
        if let Some(duration) = item.duration_seconds {
            if duration as u64 > (MAX_POSITION_SECONDS as u64) * 4 {
                return Err(invalid(format!(
                    "durationSeconds 超出范围：{duration}（0–{}）",
                    MAX_POSITION_SECONDS as u64 * 4
                )));
            }
        }
        match (media, item.source_mpls) {
            (ThumbnailMedia::BluRay, None) => {
                return Err(invalid(format!(
                    "蓝光标题 #{} 缺少 sourceMpls：无法安全映射 mpv playlist（拒绝猜测）",
                    item.title_id
                )));
            }
            (ThumbnailMedia::Dvd, Some(_)) => {
                return Err(invalid(format!(
                    "DVD 标题 #{} 不应带 sourceMpls（mpls 只用于蓝光）",
                    item.title_id
                )));
            }
            _ => {}
        }
        // 先按值去重再校验数量（重复时间点是同一帧，不应占用 3 帧额度）。
        let mut positions: Vec<u32> = Vec::new();
        let mut raw_seen: HashSet<u32> = HashSet::new();
        for position in &item.positions_seconds {
            if raw_seen.insert(*position) {
                positions.push(*position);
            }
        }
        if positions.is_empty() {
            explicit_positions = false;
            positions.push(default_position_seconds(item.duration_seconds));
        }
        if positions.len() > MAX_FRAMES_PER_ITEM {
            return Err(invalid(format!(
                "标题 #{} 的时间点过多（{} 个；单标题最多 {MAX_FRAMES_PER_ITEM} 帧）",
                item.title_id,
                positions.len()
            )));
        }
        let mut item_seen: HashSet<u32> = HashSet::new();
        for position in positions {
            if position > MAX_POSITION_SECONDS {
                return Err(invalid(format!(
                    "positionSeconds 超出范围：{position}（0–{MAX_POSITION_SECONDS}）"
                )));
            }
            if !item_seen.insert(position) {
                continue; // 同一标题重复时间点：去重
            }
            if !seen.insert((item.title_id, position)) {
                continue; // 跨 item 完全重复：去重
            }
            let url = frame_url(media, item.source_mpls, item.title_id)?;
            let cache_key =
                frame_cache_key(&source, media, item, position, client_cache_key.as_deref());
            frames.push(FramePlan {
                title_id: item.title_id,
                source_mpls: item.source_mpls,
                url,
                position_seconds: position,
                duration_seconds: item.duration_seconds,
                cache_key,
            });
        }
    }
    if frames.is_empty() {
        return Err(invalid("请求没有产生任何有效帧".to_string()));
    }
    if frames.len() > MAX_FRAMES_PER_BATCH {
        return Err(invalid(format!(
            "帧数过多（{} 帧；单批次最多 {MAX_FRAMES_PER_BATCH} 帧）",
            frames.len()
        )));
    }
    Ok(BatchPlan {
        cache_only: request.cache_only,
        background: request.background,
        source,
        media,
        uhd,
        explicit_positions,
        client_cache_key,
        frames,
    })
}

/// 校验绝对路径（ISO 文件 / BDMV 目录），拒绝 NUL/换行/前导 `-`。
fn validate_absolute_path(
    input: &str,
    want_dir: bool,
    label: &str,
    request: &TitleThumbnailsRequest,
) -> Result<PathBuf, String> {
    if input.contains('\0') || input.contains('\r') || input.contains('\n') {
        return Err(coded(
            codes::INVALID_REQUEST,
            format!("{label}路径包含非法字符（NUL/换行）"),
        ));
    }
    if input.starts_with('-') {
        return Err(coded(
            codes::INVALID_REQUEST,
            format!("{label}路径不能以 `-` 开头（mpv CLI 选项注入形态）：{input:?}"),
        ));
    }
    let path = PathBuf::from(input);
    if !path.is_absolute() {
        return Err(coded(
            codes::INVALID_REQUEST,
            format!(
                "{label}路径必须是绝对路径：{}（可粘贴资源管理器「复制为路径」的结果）",
                path.display()
            ),
        ));
    }
    if request.cache_only {
        // 网络共享、已卸载镜像和设备路径的 metadata 也可能唤醒媒体或阻塞。
        return Ok(path);
    }
    if request.background && !fixed_local_path(&path, crate::disc::drives::real_drive_type) {
        return Err(coded(codes::INVALID_REQUEST, "只在本机固定磁盘上自动补图，请手动生成"));
    }
    let metadata = std::fs::metadata(&path).map_err(|error| {
        coded(
            codes::INVALID_REQUEST,
            format!("无法访问{label}路径（{}）：{error}", path.display()),
        )
    })?;
    if want_dir && !metadata.is_dir() {
        return Err(coded(
            codes::INVALID_REQUEST,
            format!("{label}路径不是目录：{}", path.display()),
        ));
    }
    if !want_dir && !metadata.is_file() {
        return Err(coded(
            codes::INVALID_REQUEST,
            format!("{label}路径不是文件：{}", path.display()),
        ));
    }
    Ok(path)
}

/// 自动路径先排除 UNC、设备、光驱、可移动盘和映射盘，再从根开始逐级排除挂载点/链接。
/// 无可靠设备类型信息的平台只恢复缓存。手动操作保留原有来源支持。
#[cfg(windows)]
fn fixed_local_path(path: &Path, drive_type: impl FnOnce(char) -> u32) -> bool {
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else { return false };
    let Prefix::Disk(letter) = prefix.kind() else { return false };
    if parts.next() != Some(Component::RootDir)
        || drive_type(char::from(letter)) != crate::disc::drives::DRIVE_FIXED
    {
        return false;
    }
    let mut current = PathBuf::from(format!("{}:/", char::from(letter)));
    parts.all(|part| {
        let Component::Normal(name) = part else { return false };
        current.push(name);
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        std::fs::symlink_metadata(&current)
            .is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
    })
}

#[cfg(not(windows))]
fn fixed_local_path(_: &Path, _: impl FnOnce(char) -> u32) -> bool {
    false
}

/// 校验 `dev:` 设备名（不接受空白/NUL/换行，避免拼进 argv 歧义）。
fn validate_device_name(input: &str) -> Result<(), String> {
    if input.is_empty() {
        return Err(coded(codes::INVALID_REQUEST, "dev 设备名不能为空"));
    }
    if input.chars().any(|ch| ch.is_whitespace()) {
        return Err(coded(
            codes::INVALID_REQUEST,
            format!("dev 设备名不能包含空白（收到 {input:?}）"),
        ));
    }
    if input.contains('\0') {
        return Err(coded(
            codes::INVALID_REQUEST,
            "dev 设备名包含非法字符（NUL）",
        ));
    }
    Ok(())
}

/// 校验客户端缓存前缀：只接受 `A-Za-z0-9._-`，禁止 `..`，长度 ≤64。
fn validate_client_cache_key(input: &str) -> Result<String, String> {
    if input.len() > MAX_CLIENT_CACHE_KEY_LEN {
        return Err(coded(
            codes::INVALID_REQUEST,
            format!("cacheKey 过长（上限 {MAX_CLIENT_CACHE_KEY_LEN} 字节）"),
        ));
    }
    if input == "." || input == ".." || input.contains("..") {
        return Err(coded(
            codes::INVALID_REQUEST,
            "cacheKey 不能包含 `..`（防止路径穿越）",
        ));
    }
    if !input
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(coded(
            codes::INVALID_REQUEST,
            "cacheKey 只接受 ASCII 字母/数字/`-`/`_`/`.`",
        ));
    }
    Ok(input.to_string())
}

/// 构造单帧 mpv URL（白名单前缀 + 纯数字；BD 需要 mpls）。
pub fn frame_url(
    media: ThumbnailMedia,
    source_mpls: Option<u32>,
    title_id: u32,
) -> Result<String, String> {
    match media {
        ThumbnailMedia::BluRay => {
            let mpls = source_mpls.ok_or_else(|| {
                coded(
                    codes::INVALID_REQUEST,
                    format!("蓝光标题 #{title_id} 缺少 sourceMpls，无法构造 bd://mpls URL"),
                )
            })?;
            Ok(format!("bd://mpls/{mpls}"))
        }
        ThumbnailMedia::Dvd => {
            if title_id > 99 {
                return Err(coded(
                    codes::INVALID_REQUEST,
                    format!("DVD 标题序号超出范围：{title_id}（0–99）"),
                ));
            }
            // mpv `dvd://<title>` 的 title 从 1 开始，而 MakeMKV 的 title id 从 0 开始：
            // 这里做 +1 映射（真机验证项；映射失败只影响该标题缩略图，不猜测其它位置）。
            let mpv_title = title_id.saturating_add(1);
            Ok(format!("dvd://{mpv_title}"))
        }
    }
}

/// 单帧缓存 key（可读前缀 + SHA-256 截断；只含 ASCII 安全字符，长度有界）。
fn frame_cache_key(
    source: &ThumbnailSource,
    media: ThumbnailMedia,
    item: &TitleThumbnailItemRequest,
    position: u32,
    client_cache_key: Option<&str>,
) -> String {
    use sha2::{Digest, Sha256};
    let identity = source.identity();
    let client = client_cache_key.unwrap_or("");
    let raw = format!(
        "v2|{client}|{}|{identity}|{}|{}|{}|{position}|{:?}",
        source.tag(),
        media.as_str(),
        item.title_id,
        item.source_mpls
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string()),
        item.duration_seconds
    );
    let digest = Sha256::digest(raw.as_bytes());
    let hash: String = digest
        .iter()
        .take(10)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let title_tag = match item.source_mpls {
        Some(mpls) => format!("m{mpls:05}"),
        None => format!("t{:02}", item.title_id),
    };
    let prefix = client_cache_key
        .map(|value| format!("{value}-"))
        .unwrap_or_default();
    format!("{prefix}{}-{title_tag}-p{position}-{hash}", source.tag())
}

// ─── mpv 会话参数 / 环境 ─────────────────────────────────────────────────────

/// 会话固定参数（在 `crate::mpv::process::base_args` 之后追加；**固定白名单，无用户输入**）。
///
/// - `--no-audio`：抽帧不需要音频，减少初始化/设备占用；
/// - `--no-osc` / `--no-input-terminal`：无头会话不留交互控件；
/// - `--window-minimized=no` + `--geometry=1x1+0+0` + `--no-border` + `--ontop=no`：
///   **真机 UHD 修复**：gpu-next 在最小化窗口下 `screenshot-to-file` 会
///   `error running command`（无可截取帧）；改为 1×1 无边框窗口（不抢焦点、不要求全屏），
///   让 VO 正常渲染一帧后再截图；
/// - `--screenshot-sw=yes`：强制软件截图（绕过 hwdec/VO 帧不可用问题；配合 `--hwdec=auto-safe`，
///   UHD HEVC 软解一帧成本可接受）；
/// - `--hwdec=auto-safe`：UHD HEVC 10-bit 需要硬件解码才能产生可截图帧；`--hwdec=no` 在真机失败过；
/// - `--screenshot-format=jpg` + `--screenshot-jpeg-quality=82`：固定输出格式/大小；
/// - `--vf=format=yuv420p,scale=640:-2`：UHD p010 10-bit 必须先转 8-bit 才能写 JPEG（真机 `vo=image` 报 bit depth 10）；输出 640 宽，保证 ≤200KB
///   dataURL 上限；比例由 mpv 保持。
/// - `--bluray-device=` / `--dvd-device=`：整批会话共用同一盘/来源。
pub fn build_session_args(plan: &BatchPlan) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--no-audio".to_string(),
        "--no-osc".to_string(),
        "--no-input-terminal".to_string(),
        "--window-minimized=no".to_string(),
        "--geometry=1x1+0+0".to_string(),
        "--no-border".to_string(),
        "--ontop=no".to_string(),
        "--screenshot-sw=yes".to_string(),
        "--hwdec=auto-safe".to_string(),
        "--screenshot-format=jpg".to_string(),
        "--screenshot-jpeg-quality=82".to_string(),
        "--vf=format=yuv420p,scale=640:-2".to_string(),
    ];
    let device = plan.source.device_arg();
    if plan.background {
        // 无窗口且不抢焦点。手动 UHD 仍沿用真机验证过的 gpu-next 参数。
        args.extend(["--vo=null".into(), "--hwdec=no".into(), "--load-scripts=no".into()]);
    }
    match plan.media {
        ThumbnailMedia::BluRay => args.push(format!("--bluray-device={device}")),
        ThumbnailMedia::Dvd => args.push(format!("--dvd-device={device}")),
    }
    args
}

/// 与主播放器 / `player_start` env 白名单一致、需要透传给抽帧会话的路径/开关。
///
/// 主播放器前端会给蓝光/UHD 注入 `JAVA_HOME`（BD-J 菜单），并按需透传
/// `LIBBLURAY_CP` / `LIBAACS_PATH` / `LIBBDPLUS_PATH` / `AACS_NO_CACHE`。抽帧虽然不播菜单，
/// 但真机要求「与主 player 一致的最小 env」：把宿主进程已有的这些键原样复制，避免
/// 解密桥/BD-J jar 走不同的加载路径。
pub const PLAYER_ENV_KEYS: [&str; 4] = [
    "LIBBLURAY_CP",
    "LIBAACS_PATH",
    "LIBBDPLUS_PATH",
    "AACS_NO_CACHE",
];

/// mpv 抽帧会话的工作目录：mpv.exe 所在目录。
///
/// libbluray 用 `LoadLibraryEx(APP_DIR)` 找同目录 `libmmbd64.dll`；把 cwd 固定到 mpv 目录
/// 后，`libmmbd64.dll`/`libmakemkv64.dll` 等走裸名 `LoadLibrary` 的间接依赖也与「从 mpv
/// 目录启动」一致，不依赖宿主进程 cwd（安装目录/开发目录/其它 worktree）。
pub fn mpv_working_dir(exe: &Path) -> Option<PathBuf> {
    exe.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

/// 构造抽帧子进程 env（可注入 `lookup` 便于单测；生产见 [`build_session_env`]）。
///
/// - `PATH` 前置 mpv 目录（同目录 DLL 的搜索兜底 + 原宿主 PATH 保留）；
/// - 复制 [`PLAYER_ENV_KEYS`]（宿主进程存在时）；
/// - `JAVA_HOME` 由调用方按媒体类型提供（蓝光/UHD 注入、DVD 不注入，与 `DiscPanel` 一致）。
fn build_session_env_with(
    exe: &Path,
    java_home: Option<&Path>,
    lookup: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    if let Some(dir) = mpv_working_dir(exe) {
        let mut dirs: Vec<PathBuf> = vec![dir];
        if let Some(existing) = lookup("PATH") {
            dirs.extend(
                std::env::split_paths(&existing).filter(|path| !path.as_os_str().is_empty()),
            );
        }
        if let Ok(joined) = std::env::join_paths(dirs) {
            env.insert("PATH".to_string(), joined.to_string_lossy().into_owned());
        }
    }
    if let Some(home) = java_home {
        env.insert("JAVA_HOME".to_string(), home.display().to_string());
    }
    for key in PLAYER_ENV_KEYS {
        if let Some(value) = lookup(key) {
            if !value.trim().is_empty() {
                env.insert(key.to_string(), value);
            }
        }
    }
    env
}

/// 生产环境构造：读取当前进程环境；`JAVA_HOME` 由命令层按媒体类型解析后传入。
pub fn build_session_env(exe: &Path, java_home: Option<&Path>) -> HashMap<String, String> {
    build_session_env_with(exe, java_home, |key| std::env::var(key).ok())
}

/// 在 mpv.exe 同目录查找 AACS/BD+ 解密桥（LibMMBD 或 libaacs/libbdplus 替身）。
///
/// 只做**只读目录列举**（不加载 DLL、不执行任何程序、不访问光驱）。
pub fn find_aacs_bridge(mpv_exe: &Path) -> Option<PathBuf> {
    let dir = mpv_exe.parent()?;
    let entries = std::fs::read_dir(dir).ok()?;
    let candidates = [
        "libmmbd64.dll",
        "libmmbd.dll",
        "libaacs.dll",
        "libbdplus.dll",
        "libaacs64.dll",
        "libbdplus64.dll",
    ];
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if candidates.contains(&name.as_str()) {
            return Some(entry.path());
        }
    }
    None
}

/// UHD 预检：`uhd=true` 的蓝光来源要求 mpv 目录存在 LibMMBD/libaacs/libbdplus。
///
/// 明确报错而不是让 mpv 在 AACS2 握手阶段超时（错误信息可复制，指向依赖页）。
pub fn ensure_libmmbd_available(mpv_exe: &Path) -> Result<(), String> {
    if find_aacs_bridge(mpv_exe).is_some() {
        return Ok(());
    }
    Err(coded(
        codes::LIBMMBD_MISSING,
        format!(
            "UHD 蓝光抽帧需要 LibMMBD（MakeMKV 的 libmmbd64.dll）或 libaacs/libbdplus 解密桥，\
             但 mpv 目录（{}）中没有找到：请到「依赖」页部署 LibMMBD 后重试；\
             普通未加密蓝光/DVD 不受影响。",
            mpv_exe
                .parent()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "（未知）".to_string())
        ),
    ))
}

// ─── 缓存 ────────────────────────────────────────────────────────────────────

/// 缩略图缓存根：`%LOCALAPPDATA%\Blushift\cache\title-thumbs`（便携回退 `<exe>\data\...`）。
pub fn cache_dir(env: &ProbeEnv) -> Option<PathBuf> {
    env.blushift_root()
        .map(|root| root.join(CACHE_SUBDIR[0]).join(CACHE_SUBDIR[1]))
        .or_else(|| {
            let dir = env
                .portable_data_dir()
                .join(CACHE_SUBDIR[0])
                .join(CACHE_SUBDIR[1]);
            (!dir.as_os_str().is_empty()).then_some(dir)
        })
}

/// 单帧缓存文件路径（`<cacheRoot>/<key>.jpg`）。
pub fn cache_file(env: &ProbeEnv, cache_key: &str) -> Option<PathBuf> {
    let dir = cache_dir(env)?;
    Some(dir.join(format!("{cache_key}.{CACHE_EXTENSION}")))
}

/// 读缓存帧；不存在/为空/超限返回 `None`（当作未命中，不报错）。
pub fn read_cached_frame(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_IMAGE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path).ok()?.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes).ok()?;
    // 只读查询可以和手动写入并行，半张 JPEG 当作未命中。
    (bytes.len() <= MAX_IMAGE_BYTES && bytes.starts_with(b"\xff\xd8") && bytes.ends_with(b"\xff\xd9"))
        .then_some(bytes)
}

/// 写缓存帧（失败不影响本次返回；缓存目录不可用时静默跳过，由调用方决定是否记录）。
pub fn write_cached_frame(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            coded(
                codes::IO_FAILED,
                format!("创建缩略图缓存目录失败（{}）：{error}", parent.display()),
            )
        })?;
    }
    std::fs::write(path, bytes).map_err(|error| {
        coded(
            codes::IO_FAILED,
            format!("写入缩略图缓存失败（{}）：{error}", path.display()),
        )
    })
}

/// 字节 → `data:` URL（空/超限返回 `None`，避免超大 payload）。
pub fn encode_data_url(mime: &str, bytes: &[u8]) -> Option<String> {
    use base64::Engine as _;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

// ─── 会话抽象（生产 mpv / 单测 fake）────────────────────────────────────────

/// 单帧操作错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// 超时（loadfile/seek/screenshot 到点）。
    TimedOut(String),
    /// 其它失败（IPC 断开/命令失败/无画面）。
    Failed(String),
}

impl SessionError {
    fn message(&self) -> &str {
        match self {
            Self::TimedOut(message) | Self::Failed(message) => message,
        }
    }
}

/// 一次抽帧批次要启动的 mpv 会话规格。
///
/// 环境变量由工厂按自己的 mpv.exe 位置生成（[`build_session_env`]），不经过请求，
/// 避免前端注入 env。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSpec {
    /// 追加在 mpv 基础参数之后的固定参数（[`build_session_args`]）。
    pub args: Vec<String>,
    /// R125：物理光驱盘符（ISO/目录来源为 `None`）；用于把 mpv 抽帧会话登记到 R126
    /// 自有子进程注册表（按盘 preflight 可确认/清理残留 mpv）。
    pub drive: Option<char>,
}

/// 可注入的 mpv 会话（生产：[`MpvThumbnailSession`]；单测：fake，不启动任何进程）。
pub trait ThumbnailSession: Send {
    /// `loadfile` 并等待 `file-loaded`（或明确失败）。
    fn load_title(&mut self, url: &str) -> Result<(), SessionError>;
    /// seek 到 `position_seconds` 并截图到 `out_path`（覆盖写，jpg）。
    fn capture_frame(&mut self, position_seconds: u32, out_path: &Path)
    -> Result<(), SessionError>;
    /// 结束会话（幂等；批次结束/取消/失败都调用）。
    fn quit(&mut self);
}

/// 可注入的会话工厂（单测注入 fake，记录"只启动一次 mpv"）。
pub trait ThumbnailSessionFactory: Send + Sync {
    /// 启动一个会话；失败信息应自带 `[THUMBNAIL_SESSION_FAILED]` 前缀（或由驱动层补）。
    fn start(&self, spec: &SessionSpec) -> Result<Box<dyn ThumbnailSession>, String>;
}

/// 生产会话工厂：`MpvController`（`--idle=yes` + 随机命名管道 IPC）。
///
/// 启动方式与主播放器保持一致：cwd = mpv.exe 目录、透传 `JAVA_HOME`/解密桥 env、
/// `--bluray-device=`/`--dvd-device=` 在启动参数里给一次，之后批次内只 `loadfile` 换标题。
pub struct MpvSessionFactory {
    exe: PathBuf,
    env: HashMap<String, String>,
    budget: SessionBudget,
}

/// 用户取消和自动批次截止时间都在帧内检查，避免等待完整的 60 秒加载超时。
#[derive(Clone)]
struct SessionBudget {
    cancel: CancelFlag,
    deadline: Option<Instant>,
}

impl SessionBudget {
    fn remaining(&self, limit: Duration) -> Result<Duration, SessionError> {
        if self.cancel.is_cancelled() {
            return Err(SessionError::Failed("抽帧已取消".into()));
        }
        let Some(end) = self.deadline else { return Ok(limit) };
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            self.cancel.cancel();
            return Err(SessionError::TimedOut("自动补图已到时间上限".into()));
        }
        Ok(left.min(limit))
    }
}

impl MpvSessionFactory {
    /// 用已解析/冒烟通过的 mpv.exe + 已构造的 env（[`build_session_env`]）构造工厂。
    pub fn new(
        exe: impl Into<PathBuf>,
        env: HashMap<String, String>,
        cancel: CancelFlag,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            exe: exe.into(),
            env,
            budget: SessionBudget { cancel, deadline },
        }
    }
}

impl ThumbnailSessionFactory for MpvSessionFactory {
    fn start(&self, spec: &SessionSpec) -> Result<Box<dyn ThumbnailSession>, String> {
        let working_dir = mpv_working_dir(&self.exe);
        let options = match working_dir.as_ref() {
            Some(dir) => SpawnOptions::default().with_current_dir(dir.clone()),
            None => SpawnOptions::default(),
        };
        // 诊断（GUI 进程通常无控制台，真机可用调试器/日志工具抓取）：确认与主 player 一致的
        // cwd/env 键/设备参数；不含敏感值（env 只列键名）。
        let mut env_keys: Vec<&str> = self.env.keys().map(String::as_str).collect();
        env_keys.sort_unstable();
        eprintln!(
            "[title-thumbnail] 启动 mpv 会话: exe={} cwd={} env_keys={:?} args={:?}",
            self.exe.display(),
            working_dir
                .as_ref()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "(inherited)".to_string()),
            env_keys,
            spec.args,
        );
        let controller = MpvController::spawn_with_options(
            &self.exe,
            &spec.args,
            &self.env,
            options,
            self.budget.remaining(SESSION_CONNECT_TIMEOUT)
                .map_err(|error| coded(codes::TIMEOUT, error.message()))?,
        )
        .map_err(|error| {
            coded(
                codes::SESSION_FAILED,
                format!("启动 mpv 抽帧会话失败：{error}"),
            )
        })?;
        let pid = controller.process_id();
        // R125：把抽帧 mpv 登记到 R126 自有子进程注册表（仅物理盘来源）；失败只记诊断，
        // 不影响抽帧。会话 Drop/退出时注销，kill 未确认的残留留给按盘 preflight 清理。
        if let Some(drive) = spec.drive {
            match crate::child_registry::register_spawned(
                pid,
                Some(drive),
                crate::child_registry::ChildKind::Thumbnail,
                None,
            ) {
                Ok(_) => {
                    // 竞态收口：若 mpv 在登记前已极速退出，立即移除登记。
                    let _ = crate::child_registry::unregister_if_exited(pid);
                }
                Err(error) => {
                    eprintln!(
                        "[title-thumbnail][child-registry][warn] mpv 抽帧会话登记失败\
                         （pid={pid}，drive={drive}）：{error}"
                    );
                }
            }
        }
        let events = controller.events();
        Ok(Box::new(MpvThumbnailSession {
            controller,
            budget: self.budget.clone(),
            events,
            sequence: 0,
            load_count: 0,
            last_event: None,
            pid,
        }))
    }
}

/// 生产会话：一个 mpv 进程 + IPC。所有单帧操作都带超时。
struct MpvThumbnailSession {
    controller: MpvController,
    budget: SessionBudget,
    events: Receiver<MpvEvent>,
    sequence: u64,
    /// 已执行的 `loadfile` 次数（0 = 首帧；首帧超时单独放宽）。
    load_count: usize,
    /// 最后一个 IPC 事件名（诊断：load 超时时写进错误，真机定位卡在哪一步）。
    last_event: Option<String>,
    /// R125：mpv 进程 id（会话结束时注销 R126 自有子进程登记）。
    pid: u32,
}

impl Drop for MpvThumbnailSession {
    fn drop(&mut self) {
        // R125：会话结束（quit/失败/批次结束）→ 进程确认退出/PID 已复用时移除登记；
        // kill 未确认的孤儿登记保留，交给下一轮按盘 preflight 清理。
        let _ = crate::child_registry::unregister_if_exited(self.pid);
    }
}

impl MpvThumbnailSession {
    fn command(&self, command: serde_json::Value, limit: Duration) -> Result<serde_json::Value, SessionError> {
        self.controller.command_with_timeout(command, self.budget.remaining(limit)?)
            .map_err(|error| SessionError::Failed(error.to_string()))
    }

    /// 排空已积压事件（换标题前避免上一标题的 file-loaded 被误判为本次成功）。
    fn drain_events(&self) {
        while self.events.try_recv().is_ok() {}
    }

    /// 记录最后一个 IPC 事件（`end-file(reason)` 带原因；其它用事件名）。
    fn record_event(&mut self, event: &MpvEvent) {
        self.last_event = Some(match event {
            MpvEvent::EndFile { reason, .. } => format!("end-file({})", reason.as_str()),
            other => other.name().to_string(),
        });
    }

    /// 诊断串：`last_event=… mpv_log=[err] … | …`（截断，避免错误文本过长）。
    ///
    /// mpv 的 stdout/stderr 由 [`MpvController::logs`] 环形缓冲提供：UHD 握手失败时通常能看到
    /// libbluray/libmmbd/MakeMKV 的原始报错；真机复测可直接复制该字段反馈。
    fn diagnostics(&self) -> String {
        fn truncate(line: &str) -> String {
            let flat = line.replace(['\r', '\n'], " ");
            if flat.chars().count() <= 220 {
                return flat;
            }
            let mut text: String = flat.chars().take(220).collect();
            text.push('…');
            text
        }
        let logs = self.controller.logs();
        let tail: Vec<String> = logs.iter().rev().take(8).rev().map(|line| truncate(line)).collect();
        format!(
            "last_event={} mpv_log={}",
            self.last_event.as_deref().unwrap_or("(none)"),
            if tail.is_empty() {
                "(empty)".to_string()
            } else {
                tail.join(" | ")
            }
        )
    }

    /// seek 后等待 `time-pos` 接近目标（最多 [`SEEK_TIMEOUT`]）。
    ///
    /// mpv `seek ... absolute` 对超出实际标题时长的目标会钳制到末尾；若只等「精确到目标」
    /// 会白白超时。因此同时用 `seeking` 属性判定：seek 已结束（`seeking=false`）且已稳定
    /// >400ms 时接受当前画面（位置以 `time-pos` 为准，不伪造目标位置）。
    fn wait_for_position(&self, position_seconds: u32) -> Result<(), SessionError> {
        let started = Instant::now();
        let target = f64::from(position_seconds);
        let mut last_error: Option<String> = None;
        while started.elapsed() < SEEK_TIMEOUT {
            self.budget.remaining(POLL_INTERVAL)?;
            let pos = self.command(json!(["get_property", "time-pos"]), SEEK_TIMEOUT)
                .and_then(|value| value.as_f64().ok_or_else(|| SessionError::Failed("time-pos 暂不可用".into())));
            match pos {
                Ok(current) if current >= target - 0.5 => return Ok(()),
                Ok(current) => {
                    // seek 已被 mpv 接受并结束（例如目标超过实际时长被钳制）：
                    // 稳定 400ms 后接受当前帧，避免无意义的 8s 超时。
                    let seeking = self.command(json!(["get_property", "seeking"]), SEEK_TIMEOUT)
                        .ok().and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    if !seeking && current > 0.0 && started.elapsed() > Duration::from_millis(400) {
                        return Ok(());
                    }
                }
                Err(error) => last_error = Some(error.message().to_owned()),
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        Err(SessionError::TimedOut(format!(
            "seek 到 {position_seconds}s 超时（{}s）{}",
            SEEK_TIMEOUT.as_secs(),
            last_error
                .map(|error| format!("；最后一次读取 time-pos 错误：{error}"))
                .unwrap_or_default()
        )))
    }
    /// 等待截图文件出现且非空（mpv 的 `screenshot-to-file` 返回后文件通常已落盘，
    /// 仍做有界轮询兜底）。
    fn wait_for_file(&self, path: &Path) -> Result<u64, SessionError> {
        let started = Instant::now();
        while started.elapsed() < SCREENSHOT_TIMEOUT {
            self.budget.remaining(POLL_INTERVAL)?;
            if let Ok(metadata) = std::fs::metadata(path) {
                if metadata.is_file() && metadata.len() > 0 {
                    return Ok(metadata.len());
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(SessionError::TimedOut(format!(
            "等待截图文件落盘超时（{}s）：{}",
            SCREENSHOT_TIMEOUT.as_secs(),
            path.display()
        )))
    }
}

/// 截图 flags 回退顺序：真机 UHD gpu-next 下 `video` 可能报
/// `error running command`（无软件可截帧）；依次尝试 `video` → `window` → `subtitles`。
pub const SCREENSHOT_FLAGS_FALLBACK: [&str; 3] = ["video", "window", "subtitles"];

/// 依次尝试每个截图 flags，成功即返回该 flags；全部失败返回每次尝试的原文（诊断用）。
///
/// 纯函数式（可注入 `attempt`），单测不启动 mpv 即可覆盖「video 失败→window 成功」等分支。
fn capture_with_flag_fallbacks(
    mut attempt: impl FnMut(&'static str) -> Result<(), SessionError>,
) -> Result<&'static str, Vec<String>> {
    let mut errors: Vec<String> = Vec::new();
    for flags in SCREENSHOT_FLAGS_FALLBACK {
        match attempt(flags) {
            Ok(()) => return Ok(flags),
            Err(SessionError::TimedOut(message)) => {
                errors.push(format!("{flags}: 超时：{message}"));
            }
            Err(SessionError::Failed(message)) => {
                errors.push(format!("{flags}: {message}"));
            }
        }
    }
    Err(errors)
}

impl ThumbnailSession for MpvThumbnailSession {
    fn load_title(&mut self, url: &str) -> Result<(), SessionError> {
        if !url.starts_with("bd://mpls/") && !url.starts_with("dvd://") {
            return Err(SessionError::Failed(format!(
                "拒绝加载非白名单 URL（只允许 bd://mpls/<N> / dvd://<title>）：{url:?}"
            )));
        }
        let first_load = self.load_count == 0;
        self.load_count = self.load_count.saturating_add(1);
        let timeout = if first_load {
            FIRST_LOAD_TIMEOUT
        } else {
            SUBSEQUENT_LOAD_TIMEOUT
        };
        self.drain_events();
        self.last_event = Some("loadfile-sent".to_string());
        let load = crate::mpv::loadfile_command(url, None)
            .map_err(|error| SessionError::Failed(format!("loadfile {url} 失败：{error}")))?;
        self.command(load, crate::mpv::ipc::DEFAULT_REQUEST_TIMEOUT)?;
        let started = Instant::now();
        let mut replacing_previous = !first_load;
        while started.elapsed() < timeout {
            match self.events.recv_timeout(self.budget.remaining(POLL_INTERVAL)?) {
                Ok(event) => {
                    self.record_event(&event);
                    match event {
                        // 第二个 loadfile 先产生上一条的 end-file(stop)，再 start-file。
                        // 只忽略切换前的 stop，真实加载错误和新标题的结束仍需报告。
                        MpvEvent::EndFile { reason: EndFileReason::Stop, .. } if replacing_previous => {
                            replacing_previous = false;
                        }
                        MpvEvent::StartFile { .. } => replacing_previous = false,
                        MpvEvent::FileLoaded { .. } => {
                            eprintln!(
                                "[title-thumbnail] 加载 {url} 成功（首帧={first_load}，耗时 {:.1}s）",
                                started.elapsed().as_secs_f64()
                            );
                            return Ok(());
                        }
                        MpvEvent::EndFile {
                            reason, file_error, ..
                        } => {
                            if reason == EndFileReason::Error {
                                return Err(SessionError::Failed(format!(
                                    "加载 {url} 失败：{}；{}",
                                    file_error
                                        .unwrap_or_else(|| "mpv 报告 end-file(error)".to_string()),
                                    self.diagnostics()
                                )));
                            }
                            return Err(SessionError::Failed(format!(
                                "加载 {url} 期间播放结束（reason={}）：可能是无效 playlist/盘片错误；{}",
                                reason.as_str(),
                                self.diagnostics()
                            )));
                        }
                        MpvEvent::Shutdown | MpvEvent::Disconnected => {
                            return Err(SessionError::Failed(format!(
                                "mpv 会话在加载 {url} 时退出/断开；{}",
                                self.diagnostics()
                            )));
                        }
                        _ => {}
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(SessionError::Failed(format!(
                        "mpv 事件通道已断开；{}",
                        self.diagnostics()
                    )));
                }
            }
        }
        Err(SessionError::TimedOut(format!(
            "加载 {url} 超时（{}s，{}）：未收到 file-loaded；{}",
            timeout.as_secs(),
            if first_load {
                "首帧：UHD/AACS2 + LibMMBD 首次握手可能较慢；主播放器也会等，只是没有超时"
            } else {
                "后续标题：同一 mpv 会话已完成首次握手"
            },
            self.diagnostics()
        )))
    }

    fn capture_frame(
        &mut self,
        position_seconds: u32,
        out_path: &Path,
    ) -> Result<(), SessionError> {
        // 暂停以固定画面（截图命令在暂停状态也走 VO 渲染；避免 seek 途中截到中间帧）。
        let _ = self.command(json!(["set_property", "pause", true]), crate::mpv::ipc::DEFAULT_REQUEST_TIMEOUT);
        self.command(json!(["seek", f64::from(position_seconds), "absolute"]), SEEK_TIMEOUT)?;
        self.wait_for_position(position_seconds)?;
        let settle = Instant::now();
        while settle.elapsed() < SEEK_SETTLE {
            let left = SEEK_SETTLE.saturating_sub(settle.elapsed());
            std::thread::sleep(self.budget.remaining(left.min(POLL_INTERVAL))?);
        }
        self.sequence = self.sequence.wrapping_add(1);
        let started = Instant::now();
        // 真机修复：`screenshot-to-file` 在 gpu-next/最小化窗口下可能 `error running command`；
        // 按 video → window → subtitles 依次重试，并把 mpv 原文/最后事件写进错误。
        let result = capture_with_flag_fallbacks(|flags| {
            self.budget.remaining(POLL_INTERVAL)?;
            self.last_event = Some(format!("screenshot-to-file({flags})"));
            let _ = std::fs::remove_file(out_path);
            let path = out_path.to_str().ok_or_else(|| SessionError::Failed("截图路径不是有效 UTF-8".into()))?;
            let shot = crate::mpv::screenshot_command(path, flags)
                .map_err(|error| SessionError::Failed(error.to_string()))?;
            self.command(shot, crate::mpv::ipc::DEFAULT_REQUEST_TIMEOUT)?;
            self.wait_for_file(out_path).map(|_| ())
        });
        match result {
            Ok(flags) => {
                eprintln!(
                    "[title-thumbnail] 截图成功（flags={flags}，位置 {position_seconds}s，耗时 {:.1}s）",
                    started.elapsed().as_secs_f64()
                );
                Ok(())
            }
            Err(errors) => Err(SessionError::Failed(format!(
                "截图失败（flags 回退 {} 均失败）：{}；{}",
                SCREENSHOT_FLAGS_FALLBACK.join("→"),
                errors.join(" | "),
                self.diagnostics()
            ))),
        }
    }

    fn quit(&mut self) {
        let _ = self.controller.quit();
    }
}

// ─── 批量驱动（可注入 fake；单测覆盖缓存/租约/取消/超时/单会话）──────────────

/// 单帧结果（成功含 `data:` URL；失败含可复制 `[THUMBNAIL_*]` 错误，不影响其它帧）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleThumbnailFrameDto {
    /// 标题 id。
    pub title_id: u32,
    /// 抽帧位置（秒）。
    pub position_seconds: u32,
    /// `data:` URL（失败/超限时 `None`）。
    pub data_url: Option<String>,
    /// 图片 MIME（成功时）。
    pub mime: Option<String>,
    /// 本地缓存路径（成功且缓存可用时）。
    pub cache_path: Option<String>,
    /// 是否命中磁盘缓存（未启动 mpv / 未实际截图）。
    pub cached: bool,
    /// 失败原因（`[THUMBNAIL_*] …`，可复制）。
    pub error: Option<String>,
}

/// 批量抽帧结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    /// 已处理的帧（成功/失败；被取消未处理的帧不在此列表）。
    pub frames: Vec<TitleThumbnailFrameDto>,
    /// 是否实际启动了 mpv 会话（全部命中缓存的批次为 false）。
    pub session_started: bool,
    /// 是否因取消提前结束（未处理帧不再返回）。
    pub cancelled: bool,
    /// 整体耗时（毫秒）。
    pub elapsed_ms: u64,
}

impl BatchOutcome {
    /// 成功帧数。
    pub fn success_frames(&self) -> usize {
        self.frames
            .iter()
            .filter(|frame| frame.error.is_none() && frame.data_url.is_some())
            .count()
    }

    /// 缓存命中帧数。
    pub fn cached_frames(&self) -> usize {
        self.frames.iter().filter(|frame| frame.cached).count()
    }
}

fn cached_frame(
    env: &ProbeEnv,
    title_id: u32,
    position_seconds: u32,
    key: &str,
) -> Option<TitleThumbnailFrameDto> {
    let path = cache_file(env, key)?;
    let bytes = read_cached_frame(&path)?;
    Some(TitleThumbnailFrameDto {
        title_id,
        position_seconds,
        data_url: Some(encode_data_url(CACHE_MIME, &bytes)?),
        mime: Some(CACHE_MIME.to_string()),
        cache_path: Some(path.display().to_string()),
        cached: true,
        error: None,
    })
}

/// 列表只读快照：默认帧优先，未命中再找手动预设/三帧中的一张，保留真实时间点。
/// 没有盘片身份就没有可信缓存。这里没有播放器工厂、租约、临时目录或全局事件。
pub fn cached_previews(plan: &BatchPlan, env: &ProbeEnv) -> Vec<TitleThumbnailFrameDto> {
    let Some(scope) = plan.client_cache_key.as_deref() else { return Vec::new() };
    plan.frames.iter().filter_map(|frame| {
        let exact = cached_frame(env, frame.title_id, frame.position_seconds, &frame.cache_key);
        if exact.is_some() || plan.explicit_positions {
            return exact;
        }
        let item = TitleThumbnailItemRequest {
            title_id: frame.title_id,
            source_mpls: frame.source_mpls,
            duration_seconds: frame.duration_seconds,
            ..Default::default()
        };
        let mut seen = HashSet::from([frame.position_seconds]);
        SUSPICIOUS_FRAME_FRACTIONS.into_iter()
            .filter_map(|ratio| fraction_position_seconds(frame.duration_seconds, ratio))
            .chain([10, 0])
            .filter(|position| seen.insert(*position))
            .find_map(|position| {
                let key = frame_cache_key(&plan.source, plan.media, &item, position, Some(scope));
                cached_frame(env, frame.title_id, position, &key)
            })
    }).collect()
}

/// 抽帧临时目录（优先 `%LOCALAPPDATA%\Blushift\cache\title-thumbs`，回退 `%TEMP%`；批次结束尽力清理）。
struct TempFrameDir {
    path: PathBuf,
}

impl TempFrameDir {
    fn create(base: Option<PathBuf>) -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        let parent = base.unwrap_or_else(std::env::temp_dir);
        let path = parent.join(format!(
            "blushift-title-thumbs-{}-{stamp}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).map_err(|error| {
            coded(
                codes::IO_FAILED,
                format!("创建缩略图临时目录失败（{}）：{error}", path.display()),
            )
        })?;
        Ok(Self { path })
    }

    fn frame_path(&self, sequence: usize) -> PathBuf {
        self.path
            .join(format!("frame-{sequence:04}.{CACHE_EXTENSION}"))
    }
}

impl Drop for TempFrameDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 执行一个批次（**单会话**；全部缓存命中时不启动 mpv）。
///
/// - `on_frame`：每完成一帧（成功或失败）回调一次（命令层用于 emit 进度事件并收集结果）；
/// - 返回 `Err`：只有在**启动前**失败（租约 `[DRIVE_BUSY]` / 会话启动失败 / 临时目录失败）；
///   单帧失败在 `outcome.frames[i].error` 中，不中断其它帧；
/// - 取消：批次开始前已取消 → 直接返回 `cancelled=true`；运行中取消 → 停止后续帧
///   （已处理的保留），会话统一 quit；
/// - 批次整体超时（[`BATCH_TIMEOUT`]）→ 停止并给剩余帧 `[THUMBNAIL_TIMEOUT]`。
pub fn run_batch(
    plan: &BatchPlan,
    env: &ProbeEnv,
    factory: &dyn ThumbnailSessionFactory,
    lease_manager: &DriveLeaseManager,
    cancel: &CancelFlag,
    clock: &dyn Clock,
    mut on_frame: impl FnMut(TitleThumbnailFrameDto),
) -> Result<BatchOutcome, String> {
    let started = clock.now();
    let mut frames: Vec<TitleThumbnailFrameDto> = Vec::new();
    let mut session_started = false;
    let mut cancelled = false;
    let mut emit = |frame: TitleThumbnailFrameDto| {
        on_frame(frame.clone());
        frames.push(frame);
    };

    if cancel.is_cancelled() {
        return Ok(BatchOutcome {
            frames,
            session_started: false,
            cancelled: true,
            elapsed_ms: 0,
        });
    }

    // 1) 缓存命中：不占租约、不启动 mpv。即便绕过命令层，cacheOnly 也绝不补抽。
    if plan.cache_only {
        return Ok(BatchOutcome {
            frames: cached_previews(plan, env),
            session_started: false,
            cancelled: false,
            elapsed_ms: duration_millis(clock.now().saturating_duration_since(started)),
        });
    }
    let mut pending: Vec<usize> = Vec::new();
    for (index, frame) in plan.frames.iter().enumerate() {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        let hit = plan.client_cache_key.as_ref().and_then(|_| {
            cached_frame(env, frame.title_id, frame.position_seconds, &frame.cache_key)
        });
        match hit {
            Some(frame) => emit(frame),
            None => pending.push(index),
        }
    }

    if cancelled || pending.is_empty() {
        return Ok(BatchOutcome {
            frames,
            session_started,
            cancelled,
            elapsed_ms: duration_millis(clock.now().saturating_duration_since(started)),
        });
    }

    // 2) 物理盘/dev：整个抽帧会话期间持有 playback 租约（同盘忙 → [DRIVE_BUSY]）。
    let _lease = match plan.source.lease_letter() {
        Some(letter) => Some(
            lease_manager
                .acquire(letter, LeaseKind::Playback, LeasePolicy::reject())
                .map_err(|error| error.message())?,
        ),
        None => None,
    };
    if let Some(lease) = _lease.as_ref() {
        lease.set_note("标题缩略图抽帧（mpv 单会话）");
    }

    // 3) 单会话：按标题分组，每个标题只 loadfile 一次。
    let temp_dir = TempFrameDir::create(cache_dir(env))?;
    let spec = SessionSpec {
        args: build_session_args(plan),
        drive: plan.source.lease_letter(),
    };
    let mut session = factory.start(&spec)?;
    session_started = true;

    let mut cursor = 0usize;
    let mut timed_out = false;
    'batch: while cursor < pending.len() {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if clock.now().saturating_duration_since(started) >= BATCH_TIMEOUT {
            timed_out = true;
            break;
        }
        let first_index = pending[cursor];
        let url = plan.frames[first_index].url.clone();
        // 同一 URL 的连续帧（三帧）在同一个标题加载后依次截取。
        let group_end = pending[cursor..]
            .iter()
            .position(|index| plan.frames[*index].url != url)
            .map(|offset| cursor + offset)
            .unwrap_or(pending.len());
        match session.load_title(&url) {
            Ok(()) => {}
            Err(_) if cancel.is_cancelled() || plan.background => {
                cancelled = true;
                break;
            }
            Err(error) => {
                let message = match &error {
                    SessionError::TimedOut(_) => coded(
                        codes::LOAD_TIMEOUT,
                        format!(
                            "加载 {url} 超时（标题 #{}）：{}",
                            plan.frames[first_index].title_id,
                            error.message()
                        ),
                    ),
                    SessionError::Failed(_) => coded(
                        codes::LOAD_FAILED,
                        format!(
                            "加载 {url} 失败（标题 #{}）：{}",
                            plan.frames[first_index].title_id,
                            error.message()
                        ),
                    ),
                };
                for index in &pending[cursor..group_end] {
                    let frame = &plan.frames[*index];
                    emit(TitleThumbnailFrameDto {
                        title_id: frame.title_id,
                        position_seconds: frame.position_seconds,
                        data_url: None,
                        mime: None,
                        cache_path: None,
                        cached: false,
                        error: Some(message.clone()),
                    });
                }
                cursor = group_end;
                continue;
            }
        }
        for (offset, index) in pending[cursor..group_end].iter().enumerate() {
            if cancel.is_cancelled() {
                cancelled = true;
                break 'batch;
            }
            if clock.now().saturating_duration_since(started) >= BATCH_TIMEOUT {
                timed_out = true;
                break 'batch;
            }
            let frame = &plan.frames[*index];
            let out_path = temp_dir.frame_path(cursor + offset);
            let capture = session.capture_frame(frame.position_seconds, &out_path);
            if capture.is_err() && (cancel.is_cancelled() || plan.background) {
                cancelled = true;
                break 'batch;
            }
            let result = match capture {
                Err(error) => Err(match &error {
                    SessionError::TimedOut(_) => coded(
                        codes::TIMEOUT,
                        format!(
                            "标题 #{} 抽帧 {position}s 超时：{}",
                            frame.title_id,
                            error.message(),
                            position = frame.position_seconds
                        ),
                    ),
                    SessionError::Failed(_) => coded(
                        codes::CAPTURE_FAILED,
                        format!(
                            "标题 #{} 抽帧 {position}s 失败：{}",
                            frame.title_id,
                            error.message(),
                            position = frame.position_seconds
                        ),
                    ),
                }),
                Ok(()) => read_and_encode_frame(env, frame, &out_path, plan.client_cache_key.is_some()),
            };
            match result {
                Ok((data_url, cache_path)) => emit(TitleThumbnailFrameDto {
                    title_id: frame.title_id,
                    position_seconds: frame.position_seconds,
                    data_url: Some(data_url),
                    mime: Some(CACHE_MIME.to_string()),
                    cache_path,
                    cached: false,
                    error: None,
                }),
                Err(error) => emit(TitleThumbnailFrameDto {
                    title_id: frame.title_id,
                    position_seconds: frame.position_seconds,
                    data_url: None,
                    mime: None,
                    cache_path: None,
                    cached: false,
                    error: Some(error),
                }),
            }
        }
        cursor = group_end;
    }
    session.quit();
    drop(session);

    // 4) 批次超时：剩余帧明确标记（不是静默丢弃）。
    if timed_out {
        for index in &pending[cursor..] {
            let frame = &plan.frames[*index];
            emit(TitleThumbnailFrameDto {
                title_id: frame.title_id,
                position_seconds: frame.position_seconds,
                data_url: None,
                mime: None,
                cache_path: None,
                cached: false,
                error: Some(coded(
                    codes::TIMEOUT,
                    format!(
                        "缩略图批次超过 {}s 上限，已中止（标题 #{} 未抽帧）",
                        BATCH_TIMEOUT.as_secs(),
                        frame.title_id
                    ),
                )),
            });
        }
    }

    let mut deduped: Vec<TitleThumbnailFrameDto> = Vec::with_capacity(frames.len());
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    for frame in frames {
        if seen.insert((frame.title_id, frame.position_seconds)) {
            deduped.push(frame);
        }
    }
    Ok(BatchOutcome {
        frames: deduped,
        session_started,
        cancelled,
        elapsed_ms: duration_millis(clock.now().saturating_duration_since(started)),
    })
}

/// 读取刚截取的图片 → 校验大小 → 写缓存 → dataURL。
fn read_and_encode_frame(
    env: &ProbeEnv,
    frame: &FramePlan,
    out_path: &Path,
    persist: bool,
) -> Result<(String, Option<String>), String> {
    let bytes = std::fs::read(out_path).map_err(|error| {
        coded(
            codes::NO_OUTPUT,
            format!(
                "mpv 未输出截图文件（{}）：{error}；可能是该时间点无画面/解码失败",
                out_path.display()
            ),
        )
    })?;
    if bytes.is_empty() {
        return Err(coded(codes::NO_OUTPUT, "mpv 输出的截图为空文件"));
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(coded(
            codes::TOO_LARGE,
            format!(
                "截图 {}KB 超过上限 {}KB：请降低分辨率/换更低质量重试",
                bytes.len() / 1024,
                MAX_IMAGE_BYTES / 1024
            ),
        ));
    }
    let cache_path = persist.then(|| cache_file(env, &frame.cache_key)).flatten();
    let cache_path_display = match cache_path.as_deref() {
        Some(path) => {
            // 缓存写失败不阻断本次展示（dataURL 仍返回）；错误只影响"下次命中"。
            match write_cached_frame(path, &bytes) {
                Ok(()) => Some(path.display().to_string()),
                Err(error) => {
                    eprintln!("[title-thumbnail][warn] {error}");
                    None
                }
            }
        }
        None => None,
    };
    let data_url = encode_data_url(CACHE_MIME, &bytes).ok_or_else(|| {
        coded(
            codes::TOO_LARGE,
            format!("截图过大无法转 dataURL（{}KB）", bytes.len() / 1024),
        )
    })?;
    Ok((data_url, cache_path_display))
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // ── 测试环境（全部在系统临时目录；不访问光驱/不启动 mpv/不联网）──────────

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "blushift-thumb-test-{label}-{}-{stamp}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("创建测试根目录");
            Self { path }
        }

        fn env(&self) -> ProbeEnv {
            ProbeEnv::for_test(&self.path)
        }

        fn write_file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("创建测试子目录");
            }
            std::fs::write(&path, bytes).expect("写测试文件");
            path
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 每次 `now()` 前进固定步长的时钟（模拟批次超时，不真的等待）。
    struct StepClock {
        step: Duration,
        calls: AtomicUsize,
        start: Instant,
    }

    impl StepClock {
        fn new(step: Duration) -> Self {
            Self {
                step,
                calls: AtomicUsize::new(0),
                start: Instant::now(),
            }
        }
    }

    impl Clock for StepClock {
        fn now(&self) -> Instant {
            let calls = self.calls.fetch_add(1, Ordering::Relaxed);
            self.start + self.step * u32::try_from(calls).unwrap_or(u32::MAX)
        }
    }

    // ── fake mpv 会话（记录 IPC 调用序列 / 模拟失败/超时/取消）────────────────

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeCall {
        Load(String),
        Capture(u32),
        Quit,
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    enum FakeWriteMode {
        #[default]
        Normal,
        NoFile,
        Empty,
        Oversize,
    }

    #[derive(Debug, Clone, Default)]
    struct FakeState {
        starts: usize,
        calls: Vec<FakeCall>,
        specs: Vec<SessionSpec>,
        fail_load_urls: Vec<String>,
        /// 模拟首帧加载超时（UHD AACS/libmmbd 握手慢），错误文本带诊断字段。
        load_timeout: bool,
        /// 模拟截图 flags 全部失败（真机 gpu-next 无帧），错误文本带 mpv 原文/诊断。
        capture_fail_with_diag: bool,
        timeout_capture_at: Option<usize>,
        cancel_after_capture: Option<usize>,
        write_mode: FakeWriteMode,
        quit_count: usize,
        capture_count: usize,
        start_error: Option<String>,
    }

    #[derive(Clone)]
    struct FakeFactory {
        state: Arc<Mutex<FakeState>>,
        cancel: Option<CancelFlag>,
    }

    impl FakeFactory {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeState::default())),
                cancel: None,
            }
        }

        fn with_cancel(cancel: CancelFlag) -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeState::default())),
                cancel: Some(cancel),
            }
        }

        fn setup(&self, update: impl FnOnce(&mut FakeState)) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            update(&mut state);
        }

        fn snapshot(&self) -> FakeState {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    struct FakeSession {
        state: Arc<Mutex<FakeState>>,
        cancel: Option<CancelFlag>,
    }

    impl ThumbnailSession for FakeSession {
        fn load_title(&mut self, url: &str) -> Result<(), SessionError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(FakeCall::Load(url.to_string()));
            if state.fail_load_urls.iter().any(|failed| failed == url) {
                return Err(SessionError::Failed(
                    "fake load 失败；last_event=start-file mpv_log=[err] fake open failed"
                        .to_string(),
                ));
            }
            if state.load_timeout {
                return Err(SessionError::TimedOut(format!(
                    "加载 {url} 超时（60s，首帧）：未收到 file-loaded；\
                     last_event=start-file mpv_log=[err] libbluray: AACS handshake in progress | \
                     [err] libmmbd: MakeMKV engine starting"
                )));
            }
            Ok(())
        }

        fn capture_frame(
            &mut self,
            position_seconds: u32,
            out_path: &Path,
        ) -> Result<(), SessionError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(FakeCall::Capture(position_seconds));
            let capture_index = state.capture_count;
            state.capture_count += 1;
            if state.capture_fail_with_diag {
                return Err(SessionError::Failed(
                    "截图失败（flags 回退 video→window→subtitles 均失败）：\
                     video: screenshot-to-file(video) 失败：error running command | \
                     window: screenshot-to-file(window) 失败：error running command | \
                     subtitles: screenshot-to-file(subtitles) 失败：error running command；\
                     last_event=screenshot-to-file(subtitles) mpv_log=[err] screenshot failed"
                        .to_string(),
                ));
            }
            if state.timeout_capture_at == Some(capture_index) {
                return Err(SessionError::TimedOut("fake 截图超时".to_string()));
            }
            match state.write_mode {
                FakeWriteMode::Normal => {
                    std::fs::write(out_path, b"\xff\xd8fake-jpeg-bytes\xff\xd9").expect("fake 写截图");
                }
                FakeWriteMode::Oversize => {
                    std::fs::write(out_path, vec![7u8; MAX_IMAGE_BYTES + 1])
                        .expect("fake 写超大截图");
                }
                FakeWriteMode::Empty => {
                    std::fs::write(out_path, b"").expect("fake 写空截图");
                }
                FakeWriteMode::NoFile => {}
            }
            let cancel_after = state.cancel_after_capture == Some(capture_index);
            drop(state);
            if cancel_after {
                if let Some(cancel) = self.cancel.as_ref() {
                    cancel.cancel();
                }
            }
            Ok(())
        }

        fn quit(&mut self) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(FakeCall::Quit);
            state.quit_count += 1;
        }
    }

    impl ThumbnailSessionFactory for FakeFactory {
        fn start(&self, spec: &SessionSpec) -> Result<Box<dyn ThumbnailSession>, String> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.starts += 1;
            state.specs.push(spec.clone());
            if let Some(error) = state.start_error.clone() {
                return Err(error);
            }
            drop(state);
            Ok(Box::new(FakeSession {
                state: Arc::clone(&self.state),
                cancel: self.cancel.clone(),
            }))
        }
    }

    // ── 请求构造 helper ────────────────────────────────────────────────────

    fn bd_item(
        title_id: u32,
        mpls: u32,
        duration: Option<u32>,
        positions: Vec<u32>,
    ) -> TitleThumbnailItemRequest {
        TitleThumbnailItemRequest {
            title_id,
            source_mpls: Some(mpls),
            duration_seconds: duration,
            positions_seconds: positions,
        }
    }

    fn dvd_item(title_id: u32, duration: Option<u32>) -> TitleThumbnailItemRequest {
        TitleThumbnailItemRequest {
            title_id,
            source_mpls: None,
            duration_seconds: duration,
            positions_seconds: Vec::new(),
        }
    }

    fn disc_request(items: Vec<TitleThumbnailItemRequest>) -> TitleThumbnailsRequest {
        TitleThumbnailsRequest {
            source_kind: Some("disc".to_string()),
            drive: Some("F:".to_string()),
            cache_key: Some("test-disc".to_string()),
            items,
            ..TitleThumbnailsRequest::default()
        }
    }

    fn disc_plan(items: Vec<TitleThumbnailItemRequest>) -> BatchPlan {
        parse_batch_request(&disc_request(items)).expect("合法请求应解析成功")
    }

    fn run(
        plan: &BatchPlan,
        env: &ProbeEnv,
        factory: &FakeFactory,
        manager: &DriveLeaseManager,
        cancel: &CancelFlag,
        clock: &dyn Clock,
    ) -> (Result<BatchOutcome, String>, Vec<TitleThumbnailFrameDto>) {
        let mut emitted = Vec::new();
        let outcome = run_batch(plan, env, factory, manager, cancel, clock, |frame| {
            emitted.push(frame);
        });
        (outcome, emitted)
    }

    // ── 时间点策略（R110：默认 25%）─────────────────────────────────────────

    #[test]
    fn default_position_is_25_percent_with_10s_fallback() {
        assert_eq!(default_position_seconds(None), 10);
        assert_eq!(default_position_seconds(Some(0)), 10, "时长未知/0 回退 10s");
        assert_eq!(default_position_seconds(Some(3600)), 900);
        assert_eq!(default_position_seconds(Some(100)), 25);
        assert_eq!(default_position_seconds(Some(4)), 1);
        assert_eq!(
            default_position_seconds(Some(1)),
            0,
            "1s 标题不 seek 到末尾"
        );
        assert_eq!(default_position_seconds(Some(7200)), 1800);
    }

    #[test]
    fn fraction_positions_cover_three_frame_presets() {
        assert_eq!(fraction_position_seconds(Some(3600), 0.20), Some(720));
        assert_eq!(fraction_position_seconds(Some(3600), 0.50), Some(1800));
        assert_eq!(fraction_position_seconds(Some(3600), 0.80), Some(2880));
        assert_eq!(fraction_position_seconds(None, 0.5), None);
        assert_eq!(fraction_position_seconds(Some(0), 0.5), None);
        // 比例被钳制在 [0, 0.99]，不会 seek 到 EOF 之外。
        assert_eq!(fraction_position_seconds(Some(100), 1.5), Some(99));
        for fraction in SUSPICIOUS_FRAME_FRACTIONS {
            assert!(fraction_position_seconds(Some(600), fraction).is_some());
        }
    }

    // ── 请求校验 ────────────────────────────────────────────────────────────

    #[test]
    fn parse_disc_bluray_request_builds_frames_and_defaults() {
        let plan = disc_plan(vec![bd_item(0, 800, Some(3600), vec![])]);
        assert_eq!(plan.source, ThumbnailSource::Optical { drive: 'F' });
        assert_eq!(plan.source.lease_letter(), Some('F'));
        assert_eq!(plan.media, ThumbnailMedia::BluRay);
        assert_eq!(plan.frames.len(), 1);
        assert_eq!(plan.frames[0].url, "bd://mpls/800");
        assert_eq!(plan.frames[0].position_seconds, 900, "默认 25%");
        assert!(!plan.explicit_positions);
        assert!(
            plan.frames[0]
                .cache_key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        );
    }

    #[test]
    fn parse_iso_and_file_sources_do_not_hold_lease() {
        let root = TempRoot::new("iso");
        let iso = root.write_file("disc.iso", b"iso");
        let request = TitleThumbnailsRequest {
            source_kind: Some("iso".to_string()),
            path: Some(iso.display().to_string()),
            media_kind: Some("blu_ray".to_string()),
            items: vec![bd_item(2, 801, Some(1800), vec![0, 900])],
            ..TitleThumbnailsRequest::default()
        };
        let plan = parse_batch_request(&request).expect("ISO 请求");
        assert_eq!(plan.source.lease_letter(), None);
        assert_eq!(plan.frames.len(), 2);
        assert_eq!(plan.frames[0].position_seconds, 0);
        assert!(plan.source.device_arg().ends_with("disc.iso"));
        assert_eq!(plan.media, ThumbnailMedia::BluRay);

        let dir = root.path.join("movie");
        std::fs::create_dir_all(&dir).expect("创建 BDMV 目录");
        let request = TitleThumbnailsRequest {
            source_kind: Some("file".to_string()),
            path: Some(dir.display().to_string()),
            media_kind: Some("blu_ray".to_string()),
            items: vec![bd_item(1, 803, Some(120), vec![])],
            ..TitleThumbnailsRequest::default()
        };
        let plan = parse_batch_request(&request).expect("目录请求");
        assert_eq!(plan.source.lease_letter(), None);
        assert_eq!(plan.frames[0].position_seconds, 30);
    }

    #[test]
    fn parse_dev_source_normalizes_letter_and_lease() {
        let request = TitleThumbnailsRequest {
            source_kind: Some("dev".to_string()),
            path: Some(r"\\.\f:".to_string()),
            items: vec![dvd_item(0, Some(600))],
            ..TitleThumbnailsRequest::default()
        };
        let plan = parse_batch_request(&request).expect("dev 请求");
        assert_eq!(
            plan.source,
            ThumbnailSource::Dev {
                device: "F:".to_string(),
                drive: Some('F'),
            }
        );
        assert_eq!(plan.source.lease_letter(), Some('F'));
    }

    #[test]
    fn parse_dvd_request_uses_one_based_dvd_url_and_25_percent() {
        let request = TitleThumbnailsRequest {
            source_kind: Some("disc".to_string()),
            drive: Some("G".to_string()),
            media_kind: Some("dvd".to_string()),
            items: vec![dvd_item(2, Some(600))],
            ..TitleThumbnailsRequest::default()
        };
        let plan = parse_batch_request(&request).expect("DVD 请求");
        assert_eq!(plan.media, ThumbnailMedia::Dvd);
        assert_eq!(plan.frames[0].url, "dvd://3", "mpv dvd title 从 1 开始");
        assert_eq!(plan.frames[0].position_seconds, 150);
    }

    #[test]
    fn parse_batch_marks_explicit_positions_and_dedupes() {
        let plan = disc_plan(vec![
            bd_item(0, 800, Some(3600), vec![0, 900, 900, 1800]),
            bd_item(1, 801, Some(1800), vec![450]),
        ]);
        assert!(plan.explicit_positions);
        assert_eq!(plan.frames.len(), 4, "同标题重复时间点去重");
        assert_eq!(
            plan.frames
                .iter()
                .map(|frame| (frame.title_id, frame.position_seconds))
                .collect::<Vec<_>>(),
            vec![(0, 0), (0, 900), (0, 1800), (1, 450)]
        );
    }

    #[test]
    fn parse_rejects_illegal_requests_with_stable_code() {
        let cases: Vec<(TitleThumbnailsRequest, &str)> = vec![
            (TitleThumbnailsRequest::default(), "缺少 sourceKind"),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![])],
                    ..TitleThumbnailsRequest::default()
                },
                "必须提供 drive",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some(r"D:\iso\a.iso".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![])],
                    ..TitleThumbnailsRequest::default()
                },
                "非法盘符",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("iso".to_string()),
                    path: Some("relative/a.iso".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![])],
                    ..TitleThumbnailsRequest::default()
                },
                "绝对路径",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    items: vec![],
                    ..TitleThumbnailsRequest::default()
                },
                "items 不能为空",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    media_kind: Some("blu_ray".to_string()),
                    items: vec![dvd_item(0, Some(60))],
                    ..TitleThumbnailsRequest::default()
                },
                "缺少 sourceMpls",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    media_kind: Some("dvd".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![])],
                    ..TitleThumbnailsRequest::default()
                },
                "不应带 sourceMpls",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    uhd: Some(true),
                    media_kind: Some("dvd".to_string()),
                    items: vec![dvd_item(0, Some(60))],
                    ..TitleThumbnailsRequest::default()
                },
                "DVD 没有 AACS2",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![MAX_POSITION_SECONDS + 1])],
                    ..TitleThumbnailsRequest::default()
                },
                "positionSeconds 超出范围",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![1, 2, 3, 4])],
                    ..TitleThumbnailsRequest::default()
                },
                "时间点过多",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    cache_key: Some("../escape".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![])],
                    ..TitleThumbnailsRequest::default()
                },
                "不能包含 `..`",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    cache_key: Some("a b".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![])],
                    ..TitleThumbnailsRequest::default()
                },
                "cacheKey 只接受",
            ),
            (
                TitleThumbnailsRequest {
                    source_kind: Some("disc".to_string()),
                    drive: Some("F".to_string()),
                    media_kind: Some("cd".to_string()),
                    items: vec![bd_item(0, 800, Some(60), vec![])],
                    ..TitleThumbnailsRequest::default()
                },
                "不支持的 mediaKind",
            ),
        ];
        for (request, expected) in cases {
            let error = parse_batch_request(&request).expect_err("非法请求必须被拒绝");
            assert!(
                error.starts_with("[THUMBNAIL_INVALID_REQUEST]"),
                "错误码前缀：{error}"
            );
            assert!(
                error.contains(expected),
                "错误文案应含 {expected:?}：{error}"
            );
        }
    }

    #[test]
    fn parse_accepts_client_cache_key_and_scopes_keys() {
        let mut request = disc_request(vec![bd_item(0, 800, Some(60), vec![])]);
        request.cache_key = Some("batch-01".to_string());
        let plan = parse_batch_request(&request).expect("合法 cacheKey");
        assert!(plan.frames[0].cache_key.starts_with("batch-01-"));
        assert!(plan.frames[0].cache_key.len() <= 80);
    }

    // ── mpv 参数（固定白名单，防注入）────────────────────────────────────────

    #[test]
    fn session_args_are_fixed_and_avoid_minimized_window() {
        // 真机修复：gpu-next 最小化窗口下 screenshot-to-file 报 error running command。
        let plan = disc_plan(vec![bd_item(0, 800, Some(3600), vec![])]);
        let args = build_session_args(&plan);
        for expected in [
            "--no-audio",
            "--no-osc",
            "--no-input-terminal",
            "--window-minimized=no",
            "--geometry=1x1+0+0",
            "--no-border",
            "--ontop=no",
            "--screenshot-sw=yes",
            "--hwdec=auto-safe",
            "--screenshot-format=jpg",
            "--screenshot-jpeg-quality=82",
            "--vf=format=yuv420p,scale=640:-2",
        ] {
            assert!(
                args.iter().any(|arg| arg == expected),
                "缺少固定参数 {expected}"
            );
        }
        // 明确禁止最小化（真机失败原因），也不要求全屏/抢焦点。
        assert!(
            !args.iter().any(|arg| arg == "--window-minimized=yes"),
            "不得再使用最小化窗口（gpu-next 截图会失败）：{args:?}"
        );
        assert!(!args.iter().any(|arg| arg.starts_with("--fullscreen")));
        assert!(args.contains(&"--bluray-device=F:".to_string()));
        assert!(
            args.iter()
                .all(|arg| !arg.starts_with("-") || arg.starts_with("--")),
            "不得出现单破折号/位置参数注入形态：{args:?}"
        );
        assert!(
            args.iter()
                .all(|arg| !arg.starts_with("--input-ipc-server")),
            "会话参数不得覆盖 mpv 模块的 IPC 管道"
        );
    }

    #[test]
    fn screenshot_flags_fall_back_video_then_window_then_subtitles() {
        // video 失败 → window 成功：只尝试两次并返回成功的 flags。
        let mut attempts: Vec<&str> = Vec::new();
        let result = capture_with_flag_fallbacks(|flags| {
            attempts.push(flags);
            if flags == "video" {
                Err(SessionError::Failed(
                    "screenshot-to-file(video) 失败：error running command".to_string(),
                ))
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Ok("window"));
        assert_eq!(attempts, vec!["video", "window"]);

        // 两种失败（含超时）后 subtitles 成功：错误原文不丢。
        let mut attempts: Vec<&str> = Vec::new();
        let result = capture_with_flag_fallbacks(|flags| {
            attempts.push(flags);
            match flags {
                "video" => Err(SessionError::Failed("error running command".to_string())),
                "window" => Err(SessionError::TimedOut("等待截图文件落盘超时".to_string())),
                _ => Ok(()),
            }
        });
        assert_eq!(result, Ok("subtitles"));
        assert_eq!(attempts, vec!["video", "window", "subtitles"]);

        // 全部失败：返回三条原文（含 flags 与错误类型），供上层拼进可复制错误。
        let result = capture_with_flag_fallbacks(|flags| {
            Err(SessionError::Failed(format!(
                "screenshot-to-file({flags}) 失败：error running command"
            )))
        });
        let errors = result.expect_err("全部失败应返回错误列表");
        assert_eq!(errors.len(), 3);
        assert!(errors[0].starts_with("video:"), "{errors:?}");
        assert!(errors[1].starts_with("window:"), "{errors:?}");
        assert!(errors[2].starts_with("subtitles:"), "{errors:?}");
        assert!(errors.iter().all(|error| error.contains("error running command")));
    }

    #[test]
    fn session_args_use_dvd_device_for_dvd_and_keep_paths_as_single_argv() {
        let root = TempRoot::new("args");
        let iso = root.write_file("My Disc.iso", b"iso");
        let request = TitleThumbnailsRequest {
            source_kind: Some("iso".to_string()),
            path: Some(iso.display().to_string()),
            media_kind: Some("dvd".to_string()),
            items: vec![dvd_item(0, Some(600))],
            ..TitleThumbnailsRequest::default()
        };
        let plan = parse_batch_request(&request).expect("DVD ISO 请求");
        let args = build_session_args(&plan);
        let device_arg = format!("--dvd-device={}", iso.display());
        assert!(
            args.contains(&device_arg),
            "路径带空格也必须作为单个 argv：{args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg.contains("dvd://")),
            "URL 由 loadfile 传，不进启动参数"
        );
    }

    #[test]
    fn session_env_prepends_mpv_directory_and_copies_player_env() {
        let root = TempRoot::new("env");
        let mpv_dir = root.path.join("deps/mpv");
        std::fs::create_dir_all(&mpv_dir).expect("创建 mpv 目录");
        let exe = mpv_dir.join("mpv.exe");
        let java_home = root.path.join("deps/jre8");
        let fake_env = |key: &str| match key {
            "PATH" => Some(r"C:\Windows\System32".to_string()),
            "LIBAACS_PATH" => Some(r"C:\mpv\libmmbd64".to_string()),
            "LIBBDPLUS_PATH" => Some(r"C:\mpv\libmmbd64".to_string()),
            "LIBBLURAY_CP" => Some(r"C:\mpv\libbluray.jar".to_string()),
            "AACS_NO_CACHE" => Some("1".to_string()),
            _ => None,
        };
        let env = build_session_env_with(&exe, Some(&java_home), fake_env);
        let path = env.get("PATH").expect("PATH 应被注入");
        let lower = path.to_ascii_lowercase();
        assert!(
            lower.contains(&mpv_dir.display().to_string().to_ascii_lowercase()),
            "PATH 应包含 mpv 目录：{path}"
        );
        assert!(
            lower.contains(r"c:\windows\system32"),
            "PATH 应保留宿主 PATH：{path}"
        );
        // 与主 player 一致：蓝光/UHD 注入 JAVA_HOME，并透传解密桥/BD-J 路径开关。
        assert_eq!(
            env.get("JAVA_HOME").map(String::as_str),
            Some(java_home.display().to_string().as_str())
        );
        assert_eq!(
            env.get("LIBAACS_PATH").map(String::as_str),
            Some(r"C:\mpv\libmmbd64")
        );
        assert_eq!(
            env.get("LIBBDPLUS_PATH").map(String::as_str),
            Some(r"C:\mpv\libmmbd64")
        );
        assert_eq!(
            env.get("LIBBLURAY_CP").map(String::as_str),
            Some(r"C:\mpv\libbluray.jar")
        );
        assert_eq!(env.get("AACS_NO_CACHE").map(String::as_str), Some("1"));
        // 空值/缺失键不注入（不伪造 env）。
        let empty_env = build_session_env_with(&exe, None, |key| match key {
            "PATH" => Some(String::new()),
            "LIBBLURAY_CP" => Some("   ".to_string()),
            _ => None,
        });
        assert!(!empty_env.contains_key("LIBBLURAY_CP"));
        assert!(!empty_env.contains_key("JAVA_HOME"), "DVD 不注入 JAVA_HOME");
        // 生产入口（读宿主环境）不 panic：至少 PATH 始终存在（含 mpv 目录）。
        let production = build_session_env(&exe, None);
        assert!(production.contains_key("PATH"));
    }

    #[test]
    fn mpv_working_dir_is_mpv_exe_directory() {
        let root = TempRoot::new("cwd");
        let mpv_dir = root.path.join("deps/mpv/0.42.0");
        std::fs::create_dir_all(&mpv_dir).expect("创建 mpv 目录");
        assert_eq!(mpv_working_dir(&mpv_dir.join("mpv.exe")), Some(mpv_dir));
        assert_eq!(mpv_working_dir(Path::new("mpv.exe")), None);
    }

    // ── UHD / LibMMBD 预检 ──────────────────────────────────────────────────

    #[test]
    fn uhd_requires_an_aacs_bridge_next_to_mpv() {
        let root = TempRoot::new("libmmbd");
        let mpv_dir = root.path.join("mpv");
        std::fs::create_dir_all(&mpv_dir).expect("创建 mpv 目录");
        let exe = mpv_dir.join("mpv.exe");
        let error = ensure_libmmbd_available(&exe).expect_err("缺少解密桥必须明确报错");
        assert!(error.starts_with("[THUMBNAIL_LIBMMBD_MISSING]"), "{error}");
        assert!(error.contains("依赖"), "错误应指向依赖页：{error}");
        assert_eq!(find_aacs_bridge(&exe), None);

        std::fs::write(mpv_dir.join("libmmbd64.dll"), b"fake dll").expect("写 fake DLL");
        ensure_libmmbd_available(&exe).expect("有解密桥时通过");
        assert!(find_aacs_bridge(&exe).is_some());
    }

    // ── 缓存 / dataURL ──────────────────────────────────────────────────────

    #[test]
    fn cache_key_is_deterministic_unique_and_ascii_safe() {
        let first = disc_plan(vec![bd_item(0, 800, Some(3600), vec![])]);
        let second = disc_plan(vec![bd_item(0, 800, Some(3600), vec![])]);
        assert_eq!(
            first.frames[0].cache_key, second.frames[0].cache_key,
            "同参数 key 稳定"
        );

        let other_position = disc_plan(vec![bd_item(0, 800, Some(3600), vec![1800])]);
        assert_ne!(
            first.frames[0].cache_key,
            other_position.frames[0].cache_key
        );
        let mut other_drive = disc_request(vec![bd_item(0, 800, Some(3600), vec![])]);
        other_drive.drive = Some("G".to_string());
        let other_drive = parse_batch_request(&other_drive).expect("G 盘请求");
        assert_ne!(first.frames[0].cache_key, other_drive.frames[0].cache_key);
        for key in [
            &first.frames[0].cache_key,
            &other_position.frames[0].cache_key,
        ] {
            assert!(key.len() <= 80, "缓存 key 过长：{key}");
            assert!(!key.contains('/') && !key.contains('\\') && !key.contains(".."));
        }
    }

    #[test]
    fn cache_file_round_trip_and_invalid_cache_ignored() {
        let root = TempRoot::new("cache");
        let env = root.env();
        let path = cache_file(&env, "bd-t00-p900-deadbeefdeadbeef").expect("缓存路径");
        assert!(path.ends_with("bd-t00-p900-deadbeefdeadbeef.jpg"));
        assert_eq!(read_cached_frame(&path), None, "不存在的缓存视为未命中");
        let jpeg = b"\xff\xd8jpeg\xff\xd9";
        write_cached_frame(&path, jpeg).expect("写缓存");
        assert_eq!(read_cached_frame(&path).as_deref(), Some(&jpeg[..]));
        write_cached_frame(&path, b"\xff\xd8partial").expect("模拟写入未完成");
        assert_eq!(read_cached_frame(&path), None, "半张图片不复用");
        std::fs::write(&path, vec![0u8; MAX_IMAGE_BYTES + 1]).expect("写超大缓存");
        assert_eq!(read_cached_frame(&path), None, "超大缓存文件视为未命中");
        std::fs::write(&path, b"").expect("写空缓存");
        assert_eq!(read_cached_frame(&path), None, "空缓存文件视为未命中");
    }

    #[test]
    fn data_url_respects_size_and_empty_limits() {
        assert!(encode_data_url(CACHE_MIME, &[]).is_none());
        let ok = encode_data_url(CACHE_MIME, b"jpeg").expect("小图应可编码");
        assert!(ok.starts_with("data:image/jpeg;base64,"), "{ok}");
        assert!(encode_data_url(CACHE_MIME, &vec![1u8; MAX_IMAGE_BYTES + 1]).is_none());
        let exact =
            encode_data_url(CACHE_MIME, &vec![1u8; MAX_IMAGE_BYTES]).expect("上限内应可编码");
        assert!(exact.len() > MAX_IMAGE_BYTES);
    }

    // ── 批量驱动：单会话 / 缓存命中 / 租约 / 失败 / 取消 / 超时 ─────────────

    #[test]
    fn one_session_serves_all_titles_and_frames() {
        let root = TempRoot::new("single-session");
        let env = root.env();
        let plan = disc_plan(vec![
            bd_item(0, 800, Some(3600), vec![0, 1800, 2880]),
            bd_item(1, 801, Some(1800), vec![450]),
        ]);
        let factory = FakeFactory::new();
        let cancel = CancelFlag::new();
        let clock = StepClock::new(Duration::ZERO);
        let (outcome, emitted) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &clock,
        );
        let outcome = outcome.expect("批次应成功");
        assert!(outcome.session_started);
        assert_eq!(outcome.frames.len(), 4);
        assert_eq!(outcome.success_frames(), 4);
        assert_eq!(emitted.len(), 4, "每帧都应回调一次（进度事件）");
        let state = factory.snapshot();
        assert_eq!(state.starts, 1, "整批只启动一个 mpv 会话");
        assert_eq!(state.quit_count, 1);
        assert_eq!(state.specs.len(), 1);
        assert!(
            state.specs[0]
                .args
                .iter()
                .any(|arg| arg == "--bluray-device=F:")
        );
        let loads: Vec<_> = state
            .calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::Load(url) => Some(url.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            loads,
            vec!["bd://mpls/800", "bd://mpls/801"],
            "每标题只 loadfile 一次"
        );
        let captures: Vec<_> = state
            .calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::Capture(position) => Some(*position),
                _ => None,
            })
            .collect();
        assert_eq!(captures, vec![0, 1800, 2880, 450]);
        // 成功帧都带 dataURL，且已落盘缓存（密钥与帧对应）。
        assert!(outcome.frames.iter().all(|frame| frame.data_url.is_some()));
        for frame in &outcome.frames {
            assert!(!frame.cached);
            let cache_path = frame.cache_path.as_deref().expect("应写缓存");
            assert!(Path::new(cache_path).is_file());
        }
    }

    #[test]
    fn cache_hit_second_run_does_not_start_mpv() {
        let root = TempRoot::new("cache-hit");
        let env = root.env();
        let plan = disc_plan(vec![
            bd_item(0, 800, Some(3600), vec![]),
            bd_item(1, 801, Some(1800), vec![]),
        ]);
        let factory = FakeFactory::new();
        let cancel = CancelFlag::new();
        let clock = StepClock::new(Duration::ZERO);
        let manager = DriveLeaseManager::new();
        let first = run(&plan, &env, &factory, &manager, &cancel, &clock)
            .0
            .expect("首次批次");
        assert!(first.session_started);
        assert_eq!(factory.snapshot().starts, 1);

        // 第二次：全部命中缓存 → 不启动 mpv、不申请租约。
        let second = run(&plan, &env, &factory, &manager, &cancel, &clock)
            .0
            .expect("缓存批次");
        assert!(!second.session_started, "全缓存命中不得启动 mpv");
        assert_eq!(factory.snapshot().starts, 1, "mpv 会话数不变");
        assert_eq!(second.cached_frames(), 2);
        assert_eq!(second.success_frames(), 2);
        assert!(second.frames.iter().all(|frame| frame.cached));
        assert!(second.frames.iter().all(|frame| frame.data_url.is_some()));
    }

    #[test]
    fn read_only_preview_misses_never_claim_a_lease_or_open_an_unmounted_source() {
        let root = TempRoot::new("lookup");
        let env = root.env();
        let manager = DriveLeaseManager::new();
        let _busy = manager.acquire('F', LeaseKind::Playback, LeasePolicy::reject()).unwrap();
        let factory = FakeFactory::new();
        let mut request = disc_request(vec![bd_item(0, 800, Some(3600), vec![])]);
        request.cache_only = true;
        request.uhd = Some(true);
        let mut unmounted = request.clone();
        unmounted.source_kind = Some("iso".into());
        unmounted.drive = None;
        unmounted.path = Some(root.path.join("removed.iso").display().to_string());
        for request in [request, unmounted.clone()] {
            let plan = parse_batch_request(&request).expect("只查缓存不得 stat 来源");
            let (outcome, emitted) = run(
                &plan, &env, &factory, &manager, &CancelFlag::new(), &StepClock::new(Duration::ZERO),
            );
            let outcome = outcome.unwrap();
            assert!(outcome.frames.is_empty() && !outcome.session_started && !outcome.cancelled);
            assert!(emitted.is_empty());
        }
        assert_eq!(factory.snapshot().starts, 0);
        assert!(!cache_dir(&env).unwrap().exists());
        unmounted.cache_only = false;
        assert!(parse_batch_request(&unmounted).is_err(), "实际抽帧仍要检查媒体");
        unmounted.cache_only = true;
        unmounted.path = Some("relative.iso".into());
        assert!(parse_batch_request(&unmounted).is_err(), "只读也必须校验绝对路径");
    }

    #[test]
    fn cache_only_returns_just_hits_prefers_default_and_never_reuses_a_previous_disc() {
        let root = TempRoot::new("partial");
        let env = root.env();
        let mut request = disc_request(vec![
            bd_item(0, 800, Some(1000), vec![]),
            bd_item(1, 801, Some(900), vec![]),
        ]);
        request.cache_only = true;
        let plan = parse_batch_request(&request).unwrap();
        let manual = disc_plan(vec![bd_item(0, 800, Some(1000), vec![500])]);
        let store = |frame: &FramePlan| {
            write_cached_frame(&cache_file(&env, &frame.cache_key).unwrap(), b"\xff\xd8jpg\xff\xd9").unwrap();
        };
        store(&manual.frames[0]);
        let frames = cached_previews(&plan, &env);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].cached && frames[0].error.is_none());
        assert_eq!(frames[0].position_seconds, 500);
        store(&plan.frames[0]);
        assert_eq!(cached_previews(&plan, &env)[0].position_seconds, 250);
        request.cache_key = Some("other-disc".into());
        assert!(cached_previews(&parse_batch_request(&request).unwrap(), &env).is_empty());
        request.cache_key = None;
        let anonymous = parse_batch_request(&request).unwrap();
        store(&anonymous.frames[0]);
        assert!(cached_previews(&anonymous, &env).is_empty());
        request.cache_only = false;
        request.items.truncate(1);
        let manual = parse_batch_request(&request).unwrap();
        let (outcome, _) = run(
            &manual, &env, &FakeFactory::new(), &DriveLeaseManager::new(),
            &CancelFlag::new(), &StepClock::new(Duration::ZERO),
        );
        let frame = outcome.unwrap().frames.remove(0);
        assert!(!frame.cached && frame.cache_path.is_none() && frame.data_url.is_some());
    }

    #[test]
    fn background_requests_reject_devices_uhd_multiple_frames_and_oversized_batches() {
        let mut request = disc_request(vec![bd_item(0, 800, Some(1200), vec![])]);
        request.background = true;
        assert!(parse_batch_request(&request).is_err());
        request.source_kind = Some("dev".into());
        assert!(parse_batch_request(&request).is_err());
        request.source_kind = Some("iso".into());
        request.drive = None;
        request.path = Some("unused".into());
        let rejected = |req: &TitleThumbnailsRequest| {
            assert!(parse_batch_request(req).unwrap_err().contains("至多两个默认单帧"));
        };
        request.uhd = Some(true);
        rejected(&request);
        request.uhd = Some(false);
        request.cache_only = true;
        rejected(&request);
        request.cache_only = false;
        request.items[0].positions_seconds = vec![10, 20, 30];
        rejected(&request);
        request.items = (0..3).map(|id| bd_item(id, id, Some(1200), vec![])).collect();
        rejected(&request);
    }

    #[cfg(windows)]
    #[test]
    fn auto_path_checks_volume_type_before_accessing_the_source() {
        let root = TempRoot::new("volume");
        let iso = root.write_file("test.iso", b"synthetic");
        assert!(fixed_local_path(&iso, |_| crate::disc::drives::DRIVE_FIXED));
        for drive_type in [0, 2, 4, 5] {
            assert!(!fixed_local_path(&iso, |_| drive_type));
        }
        for path in [r"\\host\video\film.iso", r"\\.\F:", r"\\?\F:\", r"movie.iso"] {
            assert!(!fixed_local_path(Path::new(path), |_| panic!("设备/UNC 直接拒绝")));
        }
    }

    #[test]
    fn automatic_capture_stops_at_first_failure_and_session_waits_observe_cancellation() {
        let root = TempRoot::new("idle");
        let request = TitleThumbnailsRequest {
            source_kind: Some("file".into()),
            path: Some(root.path.display().to_string()),
            items: vec![bd_item(1, 800, Some(60), vec![]), bd_item(2, 801, Some(60), vec![])],
            ..Default::default()
        };
        let mut plan = parse_batch_request(&request).unwrap();
        plan.background = true; // 独立测试驱动，不调用宿主卷类型检测。
        assert!(build_session_args(&plan).iter().any(|arg| arg == "--vo=null"));
        let factory = FakeFactory::new();
        factory.setup(|state| state.load_timeout = true);
        let (outcome, _) = run(
            &plan, &root.env(), &factory, &DriveLeaseManager::new(),
            &CancelFlag::new(), &StepClock::new(Duration::ZERO),
        );
        assert!(outcome.unwrap().cancelled);
        assert_eq!(factory.snapshot().calls, vec![FakeCall::Load("bd://mpls/800".into()), FakeCall::Quit]);
        let budget = SessionBudget { cancel: CancelFlag::new(), deadline: Some(Instant::now()) };
        assert!(matches!(budget.remaining(FIRST_LOAD_TIMEOUT), Err(SessionError::TimedOut(_))));
        assert!(budget.cancel.is_cancelled());
        let manual = SessionBudget { cancel: CancelFlag::new(), deadline: None };
        assert_eq!(manual.remaining(FIRST_LOAD_TIMEOUT), Ok(FIRST_LOAD_TIMEOUT));
        manual.cancel.cancel();
        assert!(manual.remaining(POLL_INTERVAL).is_err());
    }

    #[test]
    fn same_drive_playback_lease_blocks_batch_with_drive_busy() {
        let root = TempRoot::new("lease");
        let env = root.env();
        let plan = disc_plan(vec![bd_item(0, 800, Some(3600), vec![])]);
        let factory = FakeFactory::new();
        let manager = DriveLeaseManager::new();
        let holder = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("模拟播放占用 F:");
        let cancel = CancelFlag::new();
        let clock = StepClock::new(Duration::ZERO);
        let (outcome, emitted) = run(&plan, &env, &factory, &manager, &cancel, &clock);
        let error = outcome.expect_err("同盘播放占用必须拒绝");
        assert!(
            error.starts_with("[DRIVE_BUSY]"),
            "保持原始可复制错误码：{error}"
        );
        assert_eq!(emitted.len(), 0);
        assert_eq!(factory.snapshot().starts, 0, "租约失败不得启动 mpv");
        drop(holder);
        // 释放后重试成功（失败可重试）。
        let outcome = run(&plan, &env, &factory, &manager, &cancel, &clock)
            .0
            .expect("释放后应成功");
        assert_eq!(outcome.success_frames(), 1);
    }

    #[test]
    fn capture_timeout_is_reported_per_frame_and_batch_continues() {
        let root = TempRoot::new("timeout");
        let env = root.env();
        let plan = disc_plan(vec![bd_item(0, 800, Some(3600), vec![0, 900])]);
        let factory = FakeFactory::new();
        factory.setup(|state| state.timeout_capture_at = Some(0));
        let cancel = CancelFlag::new();
        let clock = StepClock::new(Duration::ZERO);
        let (outcome, _) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &clock,
        );
        let outcome = outcome.expect("单帧超时不终止批次");
        assert_eq!(outcome.frames.len(), 2);
        let error = outcome.frames[0].error.as_deref().expect("第 1 帧超时");
        assert!(error.starts_with("[THUMBNAIL_TIMEOUT]"), "{error}");
        assert!(outcome.frames[1].error.is_none(), "第 2 帧继续成功");
        assert_eq!(factory.snapshot().quit_count, 1);
    }

    #[test]
    fn screenshot_retry_failure_reports_capture_failed_with_mpv_diagnostics() {
        // 真机 UHD：load/seek 成功，screenshot-to-file 报 error running command；
        // 生产会话会按 video→window→subtitles 重试，错误需带 mpv 原文/最后事件。
        let root = TempRoot::new("capture-fail-diag");
        let env = root.env();
        let plan = disc_plan(vec![bd_item(0, 1, Some(7200), vec![1489])]);
        let factory = FakeFactory::new();
        factory.setup(|state| state.capture_fail_with_diag = true);
        let cancel = CancelFlag::new();
        let (outcome, emitted) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &StepClock::new(Duration::ZERO),
        );
        let outcome = outcome.expect("截图失败是单帧错误");
        assert_eq!(emitted.len(), 1);
        let error = outcome.frames[0]
            .error
            .as_deref()
            .expect("应有截图失败错误");
        assert!(error.starts_with("[THUMBNAIL_CAPTURE_FAILED]"), "{error}");
        assert!(
            error.contains("video→window→subtitles"),
            "错误应说明 flags 回退：{error}"
        );
        assert!(
            error.contains("error running command"),
            "错误应保留 mpv 原文：{error}"
        );
        assert!(error.contains("last_event="), "错误应带最后事件：{error}");
        assert!(error.contains("mpv_log="), "错误应带 mpv 日志：{error}");
        // 仍是单会话：失败后会话统一 quit（不重启 mpv）。
        assert_eq!(factory.snapshot().starts, 1);
        assert_eq!(factory.snapshot().quit_count, 1);
    }

    #[test]
    fn load_failure_marks_title_frames_and_continues_next_title() {
        let root = TempRoot::new("load-fail");
        let env = root.env();
        let plan = disc_plan(vec![
            bd_item(0, 800, Some(3600), vec![0, 900]),
            bd_item(1, 801, Some(1800), vec![]),
        ]);
        let factory = FakeFactory::new();
        factory.setup(|state| state.fail_load_urls = vec!["bd://mpls/800".to_string()]);
        let cancel = CancelFlag::new();
        let clock = StepClock::new(Duration::ZERO);
        let (outcome, _) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &clock,
        );
        let outcome = outcome.expect("加载失败不终止批次");
        assert_eq!(outcome.frames.len(), 3);
        assert!(
            outcome.frames[0]
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("[THUMBNAIL_LOAD_FAILED]")),
            "{:?}",
            outcome.frames[0].error
        );
        assert!(outcome.frames[1].error.is_some(), "同标题第 2 帧同样失败");
        assert!(outcome.frames[2].error.is_none(), "下一个标题继续抽帧");
    }

    #[test]
    fn missing_or_oversized_screenshots_are_structured_errors() {
        for (mode, code) in [
            (FakeWriteMode::NoFile, "[THUMBNAIL_NO_OUTPUT]"),
            (FakeWriteMode::Empty, "[THUMBNAIL_NO_OUTPUT]"),
            (FakeWriteMode::Oversize, "[THUMBNAIL_TOO_LARGE]"),
        ] {
            let root = TempRoot::new("bad-output");
            let env = root.env();
            let plan = disc_plan(vec![bd_item(0, 800, Some(3600), vec![])]);
            let factory = FakeFactory::new();
            factory.setup(|state| state.write_mode = mode);
            let cancel = CancelFlag::new();
            let clock = StepClock::new(Duration::ZERO);
            let (outcome, _) = run(
                &plan,
                &env,
                &factory,
                &DriveLeaseManager::new(),
                &cancel,
                &clock,
            );
            let outcome = outcome.expect("单帧失败不影响批次返回");
            let error = outcome.frames[0].error.as_deref().expect("应有错误");
            assert!(error.starts_with(code), "期望 {code}，实际 {error}");
            assert!(outcome.frames[0].data_url.is_none());
        }
    }

    #[test]
    fn cancel_stops_queue_and_quits_single_session() {
        let root = TempRoot::new("cancel");
        let env = root.env();
        let plan = disc_plan(vec![
            bd_item(0, 800, Some(3600), vec![]),
            bd_item(1, 801, Some(1800), vec![]),
        ]);
        let cancel = CancelFlag::new();
        let factory = FakeFactory::with_cancel(cancel.clone());
        factory.setup(|state| state.cancel_after_capture = Some(0));
        let clock = StepClock::new(Duration::ZERO);
        let (outcome, _) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &clock,
        );
        let outcome = outcome.expect("取消不是错误");
        assert!(outcome.cancelled, "应标记取消");
        assert_eq!(outcome.frames.len(), 1, "只保留取消前已完成的帧");
        let state = factory.snapshot();
        assert_eq!(state.starts, 1);
        assert_eq!(state.quit_count, 1, "取消后仍统一 quit 会话");
        assert!(
            !state
                .calls
                .contains(&FakeCall::Load("bd://mpls/801".to_string()))
        );

        // 批次开始前已取消：不启动会话。
        let cancel2 = CancelFlag::new();
        cancel2.cancel();
        let factory2 = FakeFactory::with_cancel(cancel2.clone());
        let (outcome, _) = run(
            &plan,
            &env,
            &factory2,
            &DriveLeaseManager::new(),
            &cancel2,
            &StepClock::new(Duration::ZERO),
        );
        let outcome = outcome.expect("预取消");
        assert!(outcome.cancelled);
        assert!(!outcome.session_started);
        assert_eq!(factory2.snapshot().starts, 0);
    }

    #[test]
    fn batch_timeout_marks_remaining_frames_as_timeout() {
        let root = TempRoot::new("batch-timeout");
        let env = root.env();
        let plan = disc_plan(vec![
            bd_item(0, 800, Some(3600), vec![]),
            bd_item(1, 801, Some(1800), vec![]),
        ]);
        let factory = FakeFactory::new();
        let cancel = CancelFlag::new();
        // 第 2 次 now() 已超过批次上限（第 1 次给 started）。
        let clock = StepClock::new(BATCH_TIMEOUT);
        let (outcome, _) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &clock,
        );
        let outcome = outcome.expect("批次超时不是顶层错误");
        assert!(outcome.session_started);
        assert_eq!(outcome.frames.len(), 2, "剩余帧明确标记而不是静默丢弃");
        assert!(outcome.frames.iter().all(|frame| {
            frame
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("[THUMBNAIL_TIMEOUT]"))
        }));
        assert_eq!(factory.snapshot().capture_count, 0);
        assert_eq!(factory.snapshot().quit_count, 1);
    }

    #[test]
    fn session_start_failure_propagates_with_code() {
        let root = TempRoot::new("session-fail");
        let env = root.env();
        let plan = disc_plan(vec![bd_item(0, 800, Some(3600), vec![])]);
        let factory = FakeFactory::new();
        factory.setup(|state| {
            state.start_error = Some("[THUMBNAIL_SESSION_FAILED] fake 启动失败".to_string())
        });
        let cancel = CancelFlag::new();
        let (outcome, emitted) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &StepClock::new(Duration::ZERO),
        );
        let error = outcome.expect_err("会话启动失败应返回顶层错误");
        assert!(error.starts_with("[THUMBNAIL_SESSION_FAILED]"), "{error}");
        assert_eq!(emitted.len(), 0);
    }

    #[test]
    fn dvd_plan_runs_single_session_with_dvd_urls() {
        let root = TempRoot::new("dvd");
        let env = root.env();
        let request = TitleThumbnailsRequest {
            source_kind: Some("disc".to_string()),
            drive: Some("G".to_string()),
            media_kind: Some("dvd".to_string()),
            items: vec![dvd_item(0, Some(600)), dvd_item(1, Some(300))],
            ..TitleThumbnailsRequest::default()
        };
        let plan = parse_batch_request(&request).expect("DVD 请求");
        let factory = FakeFactory::new();
        let cancel = CancelFlag::new();
        let (outcome, _) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &StepClock::new(Duration::ZERO),
        );
        let outcome = outcome.expect("DVD 批次");
        assert_eq!(outcome.success_frames(), 2);
        let state = factory.snapshot();
        assert_eq!(state.starts, 1);
        assert!(
            state.specs[0]
                .args
                .iter()
                .any(|arg| arg == "--dvd-device=G:")
        );
        let loads: Vec<_> = state
            .calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::Load(url) => Some(url.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(loads, vec!["dvd://1", "dvd://2"]);
    }

    // ── 真机修复回归：UHD 首帧加载超时放宽 + 诊断 + env/cwd ─────────────────

    #[test]
    fn load_and_batch_timeouts_are_raised_for_uhd_aacs_handshake() {
        // 真机 UHD + LibMMBD：15s 内未 file-loaded，主播放器同盘可播放（只是没有加载超时）。
        assert_eq!(FIRST_LOAD_TIMEOUT, Duration::from_secs(60), "首帧 60s");
        assert_eq!(
            SUBSEQUENT_LOAD_TIMEOUT,
            Duration::from_secs(30),
            "后续标题 30s"
        );
        assert!(
            SUBSEQUENT_LOAD_TIMEOUT < FIRST_LOAD_TIMEOUT,
            "首帧含 AACS/libmmbd 握手，应比后续标题更宽松"
        );
        assert_eq!(SEEK_TIMEOUT, Duration::from_secs(15));
        assert_eq!(SCREENSHOT_TIMEOUT, Duration::from_secs(5));
        assert_eq!(
            BATCH_TIMEOUT,
            Duration::from_secs(600),
            "批次总超时需容纳首帧握手 + 多标题/多帧，同时仍可取消"
        );
        // 诊断字段：错误码独立（区别于截图/批次 TIMEOUT）。
        assert_eq!(codes::LOAD_TIMEOUT, "THUMBNAIL_LOAD_TIMEOUT");
        assert_ne!(codes::LOAD_TIMEOUT, codes::TIMEOUT);
    }

    #[test]
    fn load_timeout_error_has_load_timeout_code_and_diagnostics() {
        let root = TempRoot::new("load-timeout");
        let env = root.env();
        let plan = disc_plan(vec![bd_item(0, 1, Some(7200), vec![])]);
        let factory = FakeFactory::new();
        factory.setup(|state| state.load_timeout = true);
        let cancel = CancelFlag::new();
        let (outcome, emitted) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &StepClock::new(Duration::ZERO),
        );
        let outcome = outcome.expect("加载超时是单帧错误，不是顶层错误");
        assert_eq!(outcome.frames.len(), 1);
        let error = outcome.frames[0].error.as_deref().expect("应有加载超时错误");
        assert!(
            error.starts_with("[THUMBNAIL_LOAD_TIMEOUT]"),
            "加载超时必须用独立错误码：{error}"
        );
        assert!(
            error.contains("last_event=start-file"),
            "错误必须带最后 IPC 事件：{error}"
        );
        assert!(
            error.contains("mpv_log=") && error.contains("libmmbd"),
            "错误必须带 mpv 日志尾部：{error}"
        );
        assert!(
            error.contains("60s") && error.contains("首帧"),
            "错误应说明首帧握手超时预算：{error}"
        );
        assert_eq!(emitted.len(), 1, "失败帧仍要回调（UI 显示失败）");
        // 加载失败不中断批次：会话仍只启动一次并统一 quit。
        assert_eq!(factory.snapshot().starts, 1);
        assert_eq!(factory.snapshot().quit_count, 1);
        assert_eq!(factory.snapshot().capture_count, 0, "未加载成功不截图");
    }

    #[test]
    fn load_failure_error_also_carries_diagnostics() {
        let root = TempRoot::new("load-fail-diag");
        let env = root.env();
        let plan = disc_plan(vec![bd_item(0, 1, Some(7200), vec![])]);
        let factory = FakeFactory::new();
        factory.setup(|state| state.fail_load_urls = vec!["bd://mpls/1".to_string()]);
        let cancel = CancelFlag::new();
        let (outcome, _) = run(
            &plan,
            &env,
            &factory,
            &DriveLeaseManager::new(),
            &cancel,
            &StepClock::new(Duration::ZERO),
        );
        let outcome = outcome.expect("返回批次");
        let error = outcome.frames[0].error.as_deref().expect("应有加载失败错误");
        assert!(error.starts_with("[THUMBNAIL_LOAD_FAILED]"), "{error}");
        assert!(error.contains("last_event="), "{error}");
        assert!(error.contains("mpv_log="), "{error}");
    }
}
