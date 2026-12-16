//! KEYDB 探测（可选组件：老 BD 的 AACS 兜底；**只读元数据，不解析/不修改内容**）。
//!
//! 背景：UHD AACS2 走 LibMMBD/LibreDrive，不读 KEYDB；KEYDB 只对老 BD 有意义。
//! 因此这里绝不解析大文件内容（fvonline 库压缩包约 23 MB，解压后更大），只报告：
//! 路径、大小、修改日期、是否可能过期（启发式），具体内容校验留给下载/合并模块（M3）。
//!
//! 候选位置（任务书顺序）：
//! 1. `%APPDATA%\aacs\KEYDB.cfg`（Windows libaacs 默认用户级）；Linux 为
//!    `$XDG_CONFIG_HOME/aacs/KEYDB.cfg`（回退 `$HOME/.config/aacs/KEYDB.cfg`）；
//! 2. `C:\ProgramData\aacs\KEYDB.cfg`（Windows 系统级；Linux 无对应路径）；
//! 3. 私有副本 `%LOCALAPPDATA%\Blushift\data\keydb\KEYDB.cfg` / `<exe>\data\keydb\KEYDB.cfg`
//!    （应用管理/合并用，mpv 用 `--bluray-key-file` 指向）。
//!
//! R106 双写：更新/离线 zip 导入/自动更新在语义门禁通过后，除 libaacs 标准路径外，
//! 还**兜底同步**一份到 `%USERPROFILE%\.MakeMKV\KEYDB.cfg`（Windows）/ `$HOME/.MakeMKV/KEYDB.cfg`
//! （Linux）（开关 `keydbSyncMakeMkv`，默认开）。MakeMKV 是否实际读取该文件**未证实**
//! （官方以 LibreDrive/内置密钥为主，R3/R74 真机实验显示 MakeMKV 抓 UHD 并不需要它），
//! 此同步只是用户实测场景的兼容兜底；`.MakeMKV` 失败只记 warning
//! （`[KEYDB_MAKEMKV_SYNC_FAILED]`），aacs 成功仍算更新成功。

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::archive::{self, ExtractPolicy};
use super::downloader::{self, ByteRange, ContentRange};
use super::env::ProbeEnv;
use super::manifest;
use super::{ProbeResult, ProbeState};

/// 探测结果 id。
pub const ID: &str = "keydb";
/// KEYDB 文件名（大小写按社区惯例）。
pub const FILE_NAME: &str = "KEYDB.cfg";
/// 超过该天数未更新时提示「可能过期」（启发式，仅 Warn，不阻塞）。
pub const STALE_AFTER_DAYS: u64 = 180;

/// libaacs 用户级配置根：Windows `%APPDATA%`；Linux `$XDG_CONFIG_HOME`（`ProbeEnv` 已把
/// `$HOME/.config` 作为回退写入 `app_data`）。`app_data` 缺失时再按 Unix 约定显式回退。
fn keydb_config_base(env: &ProbeEnv) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env.app_data.clone()
    }
    #[cfg(not(windows))]
    {
        env.app_data.clone().or_else(|| {
            env.user_profile
                .as_ref()
                .map(|home| home.join(".config"))
        })
    }
}

/// KEYDB 来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyDbSource {
    /// `%APPDATA%\aacs\KEYDB.cfg`。
    AppDataAacs,
    /// `%ProgramData%\aacs\KEYDB.cfg`。
    ProgramDataAacs,
    /// 用户态私有副本 `%LOCALAPPDATA%\Blushift\data\keydb\KEYDB.cfg`。
    PrivateLocal,
    /// 便携私有副本 `<exe>\data\keydb\KEYDB.cfg`。
    PrivatePortable,
}

impl KeyDbSource {
    pub fn label(self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::AppDataAacs => "%APPDATA%\\aacs",
            #[cfg(not(windows))]
            Self::AppDataAacs => "$XDG_CONFIG_HOME/aacs（回退 $HOME/.config/aacs）",
            Self::ProgramDataAacs => "%ProgramData%\\aacs",
            Self::PrivateLocal => "应用私有目录",
            Self::PrivatePortable => "便携私有目录",
        }
    }
}

/// 找到的 KEYDB（只含元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDbLocation {
    pub path: PathBuf,
    pub source: KeyDbSource,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// 枚举候选路径（不检查存在性）。
///
/// `%ProgramData%` 只从 [`ProbeEnv`] 取：快照缺省时**不硬编码** `C:\ProgramData`
/// （`ProbeEnv::default()`/测试夹具不应触碰宿主机；生产快照 [`ProbeEnv::from_process`] 已带默认值）。
pub fn candidates(env: &ProbeEnv) -> Vec<(KeyDbSource, PathBuf)> {
    let mut paths = Vec::new();
    if let Some(config_base) = keydb_config_base(env) {
        paths.push((
            KeyDbSource::AppDataAacs,
            config_base.join("aacs").join(FILE_NAME),
        ));
    }
    if let Some(program_data) = env.program_data.as_ref() {
        paths.push((
            KeyDbSource::ProgramDataAacs,
            program_data.join("aacs").join(FILE_NAME),
        ));
    }
    if let Some(root) = env.blushift_root() {
        paths.push((
            KeyDbSource::PrivateLocal,
            root.join("data").join("keydb").join(FILE_NAME),
        ));
    }
    paths.push((
        KeyDbSource::PrivatePortable,
        env.portable_data_dir().join("keydb").join(FILE_NAME),
    ));
    paths
}

/// 定位第一个存在的 KEYDB（只读文件元数据）。
///
/// 单次 `fs::metadata` 同时取大小/修改时间，并校验 `is_file()`：同名目录（例如用户误建的
/// `KEYDB.cfg\` 目录）不是 KEYDB，不能当成 0 字节文件。
pub fn locate(env: &ProbeEnv) -> Option<KeyDbLocation> {
    candidates(env).into_iter().find_map(|(source, path)| {
        let metadata = std::fs::metadata(&path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(KeyDbLocation {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            path,
            source,
        })
    })
}

/// 探测 KEYDB 状态。
pub fn probe(env: &ProbeEnv) -> ProbeResult {
    let Some(location) = locate(env) else {
        return ProbeResult::new(
            ID,
            ProbeState::Missing,
            "未找到 KEYDB.cfg（可选组件：仅老 BD 的 AACS 密钥兜底需要；\
             UHD AACS2 走 LibMMBD/LibreDrive，不依赖 KEYDB）",
        );
    };

    let size_text = format_size(location.size);
    let mut detail = format!(
        "找到 KEYDB.cfg（{}，来源：{}）",
        size_text,
        location.source.label()
    );
    let age = location
        .modified
        .and_then(|modified| age_days(modified, SystemTime::now()));
    if let (Some(modified), Some(age)) = (location.modified, age) {
        if let Some(unix) = unix_seconds(modified) {
            detail.push_str(&format!(
                "；更新于 {}（{} 天前）",
                format_unix_date(unix),
                age
            ));
        }
    }

    let state = if location.size == 0 {
        detail.push_str("；文件为空，视为无效");
        ProbeState::Warn
    } else if age.map(|age| age > STALE_AFTER_DAYS).unwrap_or(false) {
        detail.push_str(&format!(
            "；超过 {STALE_AFTER_DAYS} 天未更新，新盘可能缺密钥（可在依赖页更新）"
        ));
        ProbeState::Warn
    } else {
        ProbeState::Ok
    };

    ProbeResult::new(ID, state, detail).with_path(location.path)
}

/// KEYDB 本身没有可靠的版本号（社区日更库），返回 `None` 而不是伪造版本。
pub fn version_of(_location: &KeyDbLocation) -> Option<String> {
    None
}

/// 文件年龄（天）；`modified` 晚于 `now`（时钟回拨）时无法计算 → `None`
/// （调用方按「未过期」处理，不误报 Warn）。
pub fn age_days(modified: SystemTime, now: SystemTime) -> Option<u64> {
    let elapsed = now.duration_since(modified).ok()?;
    Some(elapsed.as_secs() / 86_400)
}

/// `SystemTime` → Unix 秒（1970 之前返回 `None`）。
pub fn unix_seconds(time: SystemTime) -> Option<u64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

/// Unix 秒 → `YYYY-MM-DD`（UTC；纯算法，无 `chrono` 依赖，便于单测）。
pub fn format_unix_date(seconds: u64) -> String {
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

/// 人类可读大小（二进制单位，一位小数）。
pub fn format_size(bytes: u64) -> String {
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

// ─── KEYDB 一键更新（R74）────────────────────────────────────────────────
//
// 设计（见 `docs/DEPENDENCIES.md`）：
// - 主目标：libaacs 标准用户级路径 `%APPDATA%\aacs\KEYDB.cfg`；
// - R106 兜底目标：`%USERPROFILE%\.MakeMKV\KEYDB.cfg`（开关 `keydbSyncMakeMkv`，默认开）。
//   MakeMKV 是否实际读取未证实（官方以 LibreDrive/内置密钥为主），此同步仅兼容兜底；
//   `.MakeMKV` 失败**不阻断** aacs 写入，只产生 `[KEYDB_MAKEMKV_SYNC_FAILED]` warning；
//   独立备份名 `KEYDB.cfg.blushift.bak`，不覆盖 MakeMKV 自己的备份；
// - 只写用户目录（`%APPDATA%` / `%USERPROFILE%`），**不碰 MakeMKV 安装目录**、不写
//   `%ProgramData%\aacs`；
// - fvonline 社区库日更、**无固定哈希** → 不做 SHA256 pin，只做可证明的结构/语义门禁：
//   HTTPS（ureq 跟随 302）+ 拒绝 `text/html` 代理登录页 + 下载大小 5–128 MiB +
//   zip 白名单只解出 `KEYDB.cfg` + 解压后大小范围 + 合法条目/密钥行 ≥1000；
//   **任一门禁失败都不改动现有文件**；
// - 通过后才备份现有文件为同目录 `KEYDB.cfg.bak`，再用同卷临时文件 `sync_all` → `rename`
//   原子替换（Windows `MoveFileEx(MOVEFILE_REPLACE_EXISTING)`）；
// - 在线下载 URL 由后端固定（**不接受前端传 URL**）；离线 zip 走完全相同的校验/备份/写入流程；
// - 单测全部离线：注入 [`KeyDbFetcher`] Mock + `TempDir` + 可注入 `aacs_dir`，
//   **不联网、不读真实用户 KEYDB、不写真实 `%APPDATA%`**。

/// fvonline 社区日更库入口（302 → `/export/keydb_eng.zip`；固定 URL，**不接受前端传 URL**）。
pub const UPDATE_URL: &str = "https://fvonline-db.bplaced.net/fv_download.php?lang=eng";
/// DTO `source` 稳定值：社区数据（无固定哈希，`verified` 恒 `false`）。
pub const UPDATE_SOURCE: &str = "community";
/// 备份文件名（与目标同目录；保留最近一次可恢复版本）。
pub const BACKUP_FILE_NAME: &str = "KEYDB.cfg.bak";
/// R106：`.MakeMKV` 兜底同步目录名（位于 `%USERPROFILE%` 下；MakeMKV 的 HK/内置密钥目录）。
///
/// **只写用户目录**，绝不写 MakeMKV 安装目录（`%ProgramFiles%\MakeMKV`）。
pub const MAKEMKV_DIR_NAME: &str = ".MakeMKV";
/// R106：`.MakeMKV` 目标的独立备份名（不覆盖 MakeMKV 自己的 `KEYDB.cfg.bak`）。
pub const MAKEMKV_BACKUP_FILE_NAME: &str = "KEYDB.cfg.blushift.bak";
/// R106：`.MakeMKV` 同步失败时的稳定 warning 前缀（不是 reject；aacs 成功仍算成功）。
pub const MAKEMKV_SYNC_FAILED_CODE: &str = "KEYDB_MAKEMKV_SYNC_FAILED";
/// R106：`.MakeMKV` 同步状态稳定值（更新结果 DTO）。
pub const MAKEMKV_SYNC_SYNCED: &str = "synced";
/// R106：`.MakeMKV` 同步状态稳定值：开关关闭（未写入）。
pub const MAKEMKV_SYNC_SKIPPED: &str = "skipped";
/// R106：`.MakeMKV` 同步状态稳定值：写入/备份/回读失败（aacs 仍成功 → partial）。
pub const MAKEMKV_SYNC_FAILED: &str = "failed";
/// R106：`.MakeMKV` 同步状态稳定值：无法确定 `%USERPROFILE%`（未写入）。
pub const MAKEMKV_SYNC_UNAVAILABLE: &str = "unavailable";
/// 下载/解压 staging 子目录名（`<deps>/.staging`）。
pub const STAGING_DIR_NAME: &str = ".staging";
/// 在线 zip 最小字节数（真实资产约 22.4 MiB；防代理错误页/半截文件被当成资产）。
pub const MIN_DOWNLOAD_BYTES: u64 = 5 * 1024 * 1024;
/// 在线 zip 最大字节数（真实资产约 22.4 MiB；防无限/恶意响应撑爆磁盘）。
pub const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
/// 解压后 `KEYDB.cfg` 最小字节数（真实资产 >20 MiB；主语义门槛是 [`MIN_KEY_LINES`]）。
pub const MIN_KEYDB_BYTES: u64 = 16 * 1024;
/// 解压后 `KEYDB.cfg` 最大字节数（zip bomb 门禁；真实资产约 20–70 MiB）。
pub const MAX_KEYDB_BYTES: u64 = 512 * 1024 * 1024;
/// 语义门禁：合法条目行 + 全局密钥行下限（真实 English 库约 55k 条目）。
pub const MIN_KEY_LINES: usize = 1000;
/// zip 条目数上限（真实资产只有极少数条目；防「百万空文件」zip bomb）。
pub const MAX_ZIP_ENTRIES: usize = 64;
/// 单行最多保留多少字节用于结构分类（超长行只按前缀判定，不无限分配内存）。
const MAX_LINE_PREFIX_BYTES: usize = 512;
/// 在线下载连接（含 TLS 握手）超时。
pub const UPDATE_CONNECT_TIMEOUT: Duration = downloader::DEFAULT_CONNECT_TIMEOUT;
/// 在线下载单次 socket 读超时（5–128 MiB 资产不能设整请求超时）。
pub const UPDATE_READ_TIMEOUT: Duration = downloader::DEFAULT_READ_TIMEOUT;
/// 在线下载最多尝试次数（含首次；只有 transient 错误才消耗重试次数）。
///
/// R88：真机 fvonline 在约 21.8/23.5 MB 处被服务端/中间层截断（`io: unexpected end of file`），
/// 单次 GET 只能安全失败；允许「保留 partial → `Range` 续传」的 3 次尝试可自愈。
pub const DOWNLOAD_MAX_ATTEMPTS: u32 = 3;
/// 重试基础退避（线性递增：`base × 已尝试次数`；单测注入 `ZERO` 避免真实等待）。
pub const DOWNLOAD_RETRY_DELAY: Duration = Duration::from_millis(300);

/// 在线下载重试策略（生产用 [`Default`]；单测注入零延迟以保持快速/确定性）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyDbRetryPolicy {
    /// 最大尝试次数（含首次；`0` 按 1 处理）。
    pub max_attempts: u32,
    /// 基础退避（线性递增）。
    pub retry_delay: Duration,
}

impl Default for KeyDbRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DOWNLOAD_MAX_ATTEMPTS,
            retry_delay: DOWNLOAD_RETRY_DELAY,
        }
    }
}

/// DTO `via` 稳定值：在线下载社区库。
pub const VIA_ONLINE: &str = "online";
/// DTO `via` 稳定值：本地 zip 离线导入。
pub const VIA_OFFLINE_ZIP: &str = "offlineZip";
/// DTO `via` 稳定值：从 `.bak` 恢复。
pub const VIA_BACKUP: &str = "backup";

/// KEYDB 更新/恢复操作参数（生产全为 `None`；单测注入临时路径，绝不触碰真实用户目录）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyDbUpdateOptions {
    /// 本地 zip（绝对路径；`None` = 在线下载社区库）。
    pub offline_zip: Option<PathBuf>,
    /// 覆盖目标目录（生产 `None` → `%APPDATA%\aacs`；单测注入临时目录）。
    pub aacs_dir: Option<PathBuf>,
    /// 覆盖 staging 根（生产 `None` → `<deps>/.staging`；单测注入临时目录）。
    pub staging_root: Option<PathBuf>,
    /// R106：覆盖 `.MakeMKV` 目标目录（生产 `None` → `%USERPROFILE%\.MakeMKV`；单测注入临时目录）。
    pub makemkv_dir: Option<PathBuf>,
    /// R106：覆盖「同步到 `.MakeMKV`」开关（`None` → 读取持久化设置 `keydbSyncMakeMkv`，默认 true；
    /// 单测注入 `Some(false)` 验证开关关闭只写 aacs）。
    pub sync_make_mkv: Option<bool>,
}

/// KEYDB 更新/恢复的稳定错误码（`code()`）+ 中文说明；命令层拼成 `[CODE] 说明` reject。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyDbUpdateError {
    /// 无法确定 `%APPDATA%` / 依赖目录（环境变量缺失）。
    EnvUnavailable,
    /// 离线 zip 路径非法（非绝对路径/不存在/不是文件）。
    OfflineZipInvalid { path: String, reason: String },
    /// HTTP 传输层失败（DNS/TLS/超时/断流/响应截断）；`attempts` 为已实际尝试次数。
    ///
    /// R88：下载循环内部把「传输失败、读取中断、提前 EOF、5xx/408/429」视为 transient 并
    /// 保留 staging partial 用 `Range` 续传；`attempts == DOWNLOAD_MAX_ATTEMPTS` 表示重试已用尽。
    FetchFailed { message: String, attempts: u32 },
    /// HTTP 状态码不在可重试范围（或 5xx 重试耗尽后仍失败）。
    HttpStatus { status: u16, attempts: u32 },
    /// 服务器返回网页（`text/html`）而非 zip 资产；或响应体/文件内容疑似 HTML。
    HtmlResponse,
    /// 下载/zip 字节数小于下限（截断/代理错误页）。
    DownloadTooSmall { size: u64, min: u64 },
    /// 下载/zip 字节数超过上限（恶意/异常大响应）。
    DownloadTooLarge { size: u64, max: u64 },
    /// 不是合法 zip（缺少 PK 魔数/结构损坏）。
    BadZip(String),
    /// zip 安全解压失败（路径穿越/符号链接/加密条目/zip bomb/解压 IO）。
    ExtractFailed(String),
    /// zip 内没有白名单要求的 `KEYDB.cfg`。
    MissingEntry,
    /// 文本语义非法（含 NUL / 以 `<` 开头疑似 HTML）。
    InvalidText(String),
    /// 解压后大小不在允许范围。
    SizeOutOfRange { size: u64, min: u64, max: u64 },
    /// 合法条目/密钥行数不足（截断/伪造/非 KEYDB 文本）。
    TooFewKeyLines { found: usize, min: usize },
    /// 备份现有文件失败（开始写目标之前；现有文件保持不变）。
    BackupFailed(String),
    /// 原子写入目标失败（临时文件已清理；现有文件保持不变）。
    WriteFailed(String),
    /// 没有可恢复的 `.bak` 备份。
    BackupMissing(PathBuf),
    /// 本地 IO 失败（状态读取等）。
    Io(String),
}

impl KeyDbUpdateError {
    /// 稳定错误码（前端 `DEPS_ERROR_HINTS` 对照；同一语义永不复用/改名）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::EnvUnavailable => "KEYDB_ENV_UNAVAILABLE",
            Self::OfflineZipInvalid { .. } => "KEYDB_OFFLINE_ZIP_INVALID",
            Self::FetchFailed { .. } => "KEYDB_FETCH_FAILED",
            Self::HttpStatus { .. } => "KEYDB_HTTP_STATUS",
            Self::HtmlResponse => "KEYDB_HTML_RESPONSE",
            Self::DownloadTooSmall { .. } => "KEYDB_DOWNLOAD_TOO_SMALL",
            Self::DownloadTooLarge { .. } => "KEYDB_DOWNLOAD_TOO_LARGE",
            Self::BadZip(_) => "KEYDB_BAD_ZIP",
            Self::ExtractFailed(_) => "KEYDB_EXTRACT_FAILED",
            Self::MissingEntry => "KEYDB_MISSING_ENTRY",
            Self::InvalidText(_) => "KEYDB_INVALID_TEXT",
            Self::SizeOutOfRange { .. } => "KEYDB_SIZE_OUT_OF_RANGE",
            Self::TooFewKeyLines { .. } => "KEYDB_TOO_FEW_KEYS",
            Self::BackupFailed(_) => "KEYDB_BACKUP_FAILED",
            Self::WriteFailed(_) => "KEYDB_WRITE_FAILED",
            Self::BackupMissing(_) => "KEYDB_BACKUP_MISSING",
            Self::Io(_) => "KEYDB_IO",
        }
    }

    /// 是否为可重试的 transient 失败（网络/超时/5xx/408/429/截断）。
    ///
    /// R88：下载循环内部据此决定「保留 partial + `Range` 续传」；`code()` 仍是稳定错误码
    /// （耗尽重试后 UI 文案不变，只是 `Display` 带尝试次数）。
    pub fn is_transient(&self) -> bool {
        match self {
            Self::FetchFailed { .. } => true,
            Self::HttpStatus { status, .. } => {
                matches!(*status, 408 | 416 | 429) || (500..600).contains(status)
            }
            _ => false,
        }
    }

    /// 实际尝试次数（仅网络/HTTP 类错误有值；其它错误为 `None`）。
    pub fn attempts(&self) -> Option<u32> {
        match self {
            Self::FetchFailed { attempts, .. } | Self::HttpStatus { attempts, .. } => {
                Some(*attempts)
            }
            _ => None,
        }
    }

    /// 是否已耗尽重试（`attempts == DOWNLOAD_MAX_ATTEMPTS` 且 transient）。
    pub fn is_exhausted(&self) -> bool {
        self.is_transient()
            && self
                .attempts()
                .is_some_and(|attempts| attempts >= DOWNLOAD_MAX_ATTEMPTS)
    }
}

impl std::fmt::Display for KeyDbUpdateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EnvUnavailable => {
                #[cfg(windows)]
                {
                    write!(
                        formatter,
                        "无法确定 KEYDB 标准路径：%APPDATA% 未设置；请检查系统环境变量"
                    )
                }
                #[cfg(not(windows))]
                {
                    write!(
                        formatter,
                        "无法确定 KEYDB 标准路径：$XDG_CONFIG_HOME 与 $HOME 均未设置；\
                         请设置 XDG_CONFIG_HOME（或 HOME）后重试"
                    )
                }
            }
            Self::OfflineZipInvalid { path, reason } => write!(
                formatter,
                "离线 zip 路径无效（{path}）：{reason}；请填写存在的 zip 文件完整绝对路径"
            ),
            Self::FetchFailed { message, attempts } => write!(
                formatter,
                "下载 KEYDB 失败（已尝试 {attempts} 次）：{message}；请检查网络/代理后重试，或改用「从 zip 导入」"
            ),
            Self::HttpStatus { status, attempts } => write!(
                formatter,
                "社区库服务器返回 HTTP {status}（非 200；已尝试 {attempts} 次）；请稍后重试或改用「从 zip 导入」"
            ),
            Self::HtmlResponse => write!(
                formatter,
                "服务器/文件返回的是网页（text/html）而不是 KEYDB zip：常见于公司代理/校园网登录页，\
                 请完成网络认证后重试"
            ),
            Self::DownloadTooSmall { size, min } => write!(
                formatter,
                "下载内容只有 {size} 字节，小于下限 {min} 字节（疑似截断/代理错误页），已拒绝"
            ),
            Self::DownloadTooLarge { size, max } => write!(
                formatter,
                "内容 {size} 字节超过上限 {max} 字节，已拒绝（防止恶意/异常大响应）"
            ),
            Self::BadZip(message) => write!(
                formatter,
                "不是合法 zip：{message}；请重新下载社区库 zip 后再导入"
            ),
            Self::ExtractFailed(message) => write!(
                formatter,
                "zip 未通过安全解压校验：{message}；出于安全约束已拒绝（不会写入任何文件）"
            ),
            Self::MissingEntry => write!(
                formatter,
                "zip 内没有 KEYDB.cfg（只接受 fvonline 社区库 zip，且仅提取该文件）"
            ),
            Self::InvalidText(message) => write!(formatter, "KEYDB 内容不是合法文本：{message}"),
            Self::SizeOutOfRange { size, min, max } => write!(
                formatter,
                "KEYDB 大小 {size} 字节不在允许范围（{min}–{max} 字节），疑似截断/伪造文件，已拒绝"
            ),
            Self::TooFewKeyLines { found, min } => write!(
                formatter,
                "KEYDB 只有 {found} 条合法密钥/条目行（下限 {min}），疑似截断/伪造文件，已拒绝且未改动现有文件"
            ),
            Self::BackupFailed(message) => write!(
                formatter,
                "备份现有 KEYDB 失败：{message}；现有文件未被改动"
            ),
            Self::WriteFailed(message) => write!(
                formatter,
                "写入 KEYDB 标准路径失败：{message}；现有文件未被改动（临时文件已清理）"
            ),
            Self::BackupMissing(path) => write!(
                formatter,
                "没有可恢复的备份：{} 不存在；请先执行一次「更新 KEYDB」（更新前会自动备份）",
                path.display()
            ),
            Self::Io(message) => write!(formatter, "本地 IO 失败：{message}"),
        }
    }
}

impl std::error::Error for KeyDbUpdateError {}

/// R106：单个 KEYDB 写入目标的独立状态（状态 DTO：aacs + `.MakeMKV` 两目标）。
///
/// 只读文件元数据（大小/修改时间/备份），**不读文件内容**；状态是稳定字符串，
/// 前端不解析中文文案。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KeyDbTargetStateDto {
    /// 目标路径（无法确定用户目录等情况下为 `None`）。
    pub path: Option<String>,
    /// 目标文件当前是否存在。
    pub exists: bool,
    /// 文件字节数。
    pub size: Option<u64>,
    /// 文件修改时间（UTC ISO-8601）。
    pub updated_at: Option<String>,
    /// 状态稳定值：`ok` / `missing` / `empty` / `error` / `disabled` / `unavailable`。
    pub status: String,
    /// 该目标独立备份路径（存在时）。
    pub backup_path: Option<String>,
    /// 备份文件字节数。
    pub backup_size: Option<u64>,
    /// 状态说明/错误（可复制；**不含文件内容**）。
    pub detail: Option<String>,
}

/// R106：`.MakeMKV` 兜底同步结果（更新/恢复结果 DTO）。
///
/// 同步失败**不会**让更新 reject：aacs 写入成功时本次更新仍算成功（`partial=true` +
/// `warnings` 里带 `[KEYDB_MAKEMKV_SYNC_FAILED]` 可复制错误）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KeyDbMakeMkvSyncDto {
    /// 同步开关是否开启（`keydbSyncMakeMkv`，默认 true）。
    pub enabled: bool,
    /// 稳定状态：`synced` / `skipped` / `failed` / `unavailable`。
    pub status: String,
    /// 目标路径（已解析时；无法确定 `%USERPROFILE%` 为 `None`）。
    pub path: Option<String>,
    /// 写入后文件字节数（成功时）。
    pub size: Option<u64>,
    /// 写入后回读 SHA256（成功时；本地指纹，不是上游固定哈希）。
    pub sha256: Option<String>,
    /// `.MakeMKV` 独立备份路径（本次覆盖旧文件且备份成功时）。
    pub backup_path: Option<String>,
    /// 同步成功时间（UTC ISO-8601）。
    pub updated_at: Option<String>,
    /// 失败原因（可复制；`[KEYDB_MAKEMKV_SYNC_FAILED] ...` 前缀，不含文件内容）。
    pub error: Option<String>,
}

/// 一次 KEYDB 更新/恢复结果（命令层直接序列化给前端）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyDbUpdateOutcome {
    /// 写入的标准路径（`%APPDATA%\aacs\KEYDB.cfg`）。
    pub path: String,
    /// 最终文件字节数。
    pub size: u64,
    /// 最终文件 SHA256（十六进制；**不是**上游固定哈希，仅用于本地识别/报告）。
    pub sha256: String,
    /// 社区库版本戳（HTTP `FVDB_ChangeDate` 头优先；zip 内注释标记兜底；离线 zip 可能为 `None`）。
    pub change_date: Option<String>,
    /// 合法条目行 + 全局密钥行数（语义门禁指标）。
    pub key_lines: usize,
    /// 本次操作前的备份路径（`.bak`；首次写入/无旧文件为 `None`）。
    pub backup_path: Option<String>,
    /// 数据来源（恒 `community`；社区库日更、无固定哈希）。
    pub source: String,
    /// 是否通过固定哈希校验（KEYDB **恒 `false`**：上游无固定哈希，UI 须常驻黄色未校验徽标）。
    pub verified: bool,
    /// 操作通道：`online` / `offlineZip` / `backup`。
    pub via: String,
    /// R88：本次成功下载从多少字节处续传（`0` = 完整下载；离线/恢复恒 `0`）。
    ///
    /// 前端/日志可据此显示「已续传 X MiB」；`attempts` 为实际 HTTP 尝试次数。
    #[serde(default)]
    pub resumed_from: u64,
    /// R88：本次实际尝试次数（离线 zip / 恢复备份恒 `1`；在线成功一般 1–3）。
    #[serde(default)]
    pub attempts: u32,
    /// 中文结果说明（toast/卡片可直接展示）。
    pub message: String,
    /// R106：`.MakeMKV` 兜底同步结果（aacs 成功后执行；失败只产生 warning）。
    #[serde(default)]
    pub makemkv: KeyDbMakeMkvSyncDto,
    /// R106：aacs 已成功、`.MakeMKV` 同步失败（partial：明确告知，可按提示重试同步）。
    #[serde(default)]
    pub partial: bool,
    /// R106：非致命 warning 列表（`[KEYDB_MAKEMKV_SYNC_FAILED] ...`；aacs 成功仍算成功）。
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// KEYDB 当前状态（依赖页 KEYDB 卡片；只读，不联网）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyDbStatusDto {
    /// 是否存在可被 libaacs 读取的 KEYDB（按探测候选顺序）。
    pub found: bool,
    /// 命中文件路径。
    pub path: Option<String>,
    /// 数据来源（恒 `community`）。
    pub source: String,
    /// 来源目录标签（`%APPDATA%\aacs` / `%ProgramData%\aacs` / 私有目录）。
    pub source_label: Option<String>,
    /// 文件字节数。
    pub size: Option<u64>,
    /// 修改时间（UTC ISO-8601）。
    pub modified: Option<String>,
    /// 距今天数（时钟回拨时为 `None`）。
    pub age_days: Option<u64>,
    /// 是否超过 `STALE_AFTER_DAYS` 天未更新（仅提示，不阻塞）。
    pub stale: bool,
    /// 命中文件 SHA256（读取/解析失败为 `None`）。
    pub sha256: Option<String>,
    /// 合法条目/密钥行数（读取/解析失败为 `None`）。
    pub key_lines: Option<usize>,
    /// KEYDB 内记录的社区库版本戳（若有）。
    pub change_date: Option<String>,
    /// 扫描告警（文件为空/超过哈希上限/不是合法 KEYDB 等；不影响展示基础信息）。
    pub scan_error: Option<String>,
    /// 是否通过固定哈希校验（恒 `false`；UI 黄色「未校验社区数据」徽标）。
    pub verified: bool,
    /// 应用管理的标准写入路径（`%APPDATA%\aacs\KEYDB.cfg`）。
    pub managed_path: Option<String>,
    /// 标准写入路径当前是否存在文件。
    pub managed_exists: bool,
    /// 可恢复备份路径（`KEYDB.cfg.bak` 存在时）。
    pub backup_path: Option<String>,
    /// 备份文件字节数。
    pub backup_size: Option<u64>,
    /// R106：「同步到 `.MakeMKV`」开关（`keydbSyncMakeMkv`，默认 true）。
    pub makemkv_sync_enabled: bool,
    /// R106：aacs 目标独立状态（路径/大小/更新时间/状态/备份）。
    pub aacs: KeyDbTargetStateDto,
    /// R106：`.MakeMKV` 目标独立状态（路径/大小/更新时间/状态/备份；开关关闭为 `disabled`）。
    pub makemkv: KeyDbTargetStateDto,
}

/// 一次 HTTP GET 的最小响应信息（KEYDB 更新需要 `FVDB_ChangeDate` 头，故不复用
/// [`downloader::FetchResponse`]——`deps/downloader.rs` 不在本任务文件范围内）。
///
/// R88：支持 `Range: bytes=N-` 断点续传；服务器响应必须提供
/// `status/content-length/content-range` 供调用方交叉校验（截断响应绝不当成功）。
pub struct KeyDbFetchResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// `Content-Length`（缺失为 `None`；206 时是本次区间长度）。
    pub content_length: Option<u64>,
    /// 解析后的 `Content-Range`（仅 206 有意义；复用 [`downloader::ContentRange`]）。
    pub content_range: Option<ContentRange>,
    /// `Content-Type`（用于拒绝 `text/html` 代理登录页）。
    pub content_type: Option<String>,
    /// `FVDB_ChangeDate`（或 `_ISO` 变体）社区库版本戳。
    pub change_date: Option<String>,
    /// 响应体流（读错误/提前 EOF 视为可续传的 transient 网络中断）。
    pub body: Box<dyn Read>,
}

/// 可注入的 HTTP 抽象：生产用 [`UreqKeyDbFetcher`]，单测用 Mock（零网络）。
pub trait KeyDbFetcher: Send + Sync {
    /// GET `url`（302 由实现跟随；4xx/5xx 作为状态码返回，不映射成错误）。
    ///
    /// `range` 为 `Some` 时附加 `Range: bytes=<start>-`（断点续传）；实现必须原样返回
    /// `status/content-length/content-range`，由下载循环做门禁判断。
    fn fetch(&self, url: &str, range: Option<ByteRange>) -> Result<KeyDbFetchResponse, String>;
}

/// 生产用 KEYDB 下载器：ureq 3 + rustls（HTTPS-only、跟随 302、连接/读超时）。
#[derive(Debug, Clone)]
pub struct UreqKeyDbFetcher {
    agent: ureq::Agent,
}

impl UreqKeyDbFetcher {
    /// 默认超时。
    pub fn new() -> Self {
        Self::with_timeouts(UPDATE_CONNECT_TIMEOUT, UPDATE_READ_TIMEOUT)
    }

    /// 自定义连接/单次读超时（单测只构造、不发请求）。
    pub fn with_timeouts(connect_timeout: Duration, read_timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // 只允许 HTTPS（含 302 目标）：明文 HTTP 会让社区库下载可被中间人替换。
            .https_only(true)
            .user_agent(downloader::USER_AGENT)
            .timeout_connect(Some(connect_timeout))
            .timeout_per_read(Some(read_timeout))
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl Default for UreqKeyDbFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyDbFetcher for UreqKeyDbFetcher {
    fn fetch(&self, url: &str, range: Option<ByteRange>) -> Result<KeyDbFetchResponse, String> {
        let mut request = self
            .agent
            .get(url)
            // 二进制 zip 不接受服务端压缩（会破坏字节数/Content-Range 语义）。
            .header("Accept-Encoding", "identity");
        if let Some(range) = range {
            request = request.header("Range", &range.header_value());
        }
        let response = request
            .call()
            .map_err(|error| format!("GET {url} 失败：{error}"))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(sanitize_header_value)
                .flatten()
        };
        let content_length =
            header("content-length").and_then(|value| value.trim().parse::<u64>().ok());
        let content_range = header("content-range").and_then(|value| ContentRange::parse(&value));
        let content_type = header("content-type");
        // R3 调研：fvonline 的响应头带 `FVDB_ChangeDate`（GET/HEAD 行为不一致，以 GET 为准）。
        let change_date = header("fvdb_changedate").or_else(|| header("fvdb_changedate_iso"));
        let (_parts, body) = response.into_parts();
        Ok(KeyDbFetchResponse {
            status,
            content_length,
            content_range,
            content_type,
            change_date,
            body: Box::new(body.into_reader()),
        })
    }
}

/// 响应头值清洗：去首尾空白/控制字符，限长 64 字符，空值视为缺失。
fn sanitize_header_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sanitized: String = trimmed
        .chars()
        .filter(|character| character.is_ascii_graphic() || *character == ' ')
        .take(64)
        .collect();
    let sanitized = sanitized.trim().to_string();
    (!sanitized.is_empty()).then_some(sanitized)
}

/// KEYDB 结构扫描结果（更新门禁与状态展示共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDbScan {
    /// 实际读到的字节数。
    pub bytes: u64,
    /// 文件 SHA256。
    pub sha256: String,
    /// 合法条目行 + 全局密钥行总数。
    pub key_lines: usize,
    /// `0x<40hex> = 标题` 条目行数。
    pub entry_lines: usize,
    /// `| DK |` / `| PK |` / `| HC |` / `| M |` … 全局密钥行数。
    pub global_key_lines: usize,
    /// 文件内记录的社区库版本戳（若存在）。
    pub change_date: Option<String>,
}

/// 生产入口：在线/离线更新 KEYDB（主目标 `%APPDATA%\aacs\KEYDB.cfg`；
/// R106 默认再兜底同步到 `%USERPROFILE%\.MakeMKV\KEYDB.cfg`，开关见设置 `keydbSyncMakeMkv`）。
pub fn update_keydb(options: &KeyDbUpdateOptions) -> Result<KeyDbUpdateOutcome, KeyDbUpdateError> {
    let env = ProbeEnv::from_process();
    let fetcher = UreqKeyDbFetcher::new();
    update_keydb_with(&fetcher, &env, options)
}

/// 可注入实现（单测用 Mock fetcher + `ProbeEnv::for_test` + 临时 `aacs_dir`）。
pub fn update_keydb_with(
    fetcher: &dyn KeyDbFetcher,
    env: &ProbeEnv,
    options: &KeyDbUpdateOptions,
) -> Result<KeyDbUpdateOutcome, KeyDbUpdateError> {
    update_keydb_with_policy(fetcher, env, options, &KeyDbRetryPolicy::default())
}

/// 带重试策略的可注入实现（单测注入零延迟；生产走 [`KeyDbRetryPolicy::default`]）。
fn update_keydb_with_policy(
    fetcher: &dyn KeyDbFetcher,
    env: &ProbeEnv,
    options: &KeyDbUpdateOptions,
    policy: &KeyDbRetryPolicy,
) -> Result<KeyDbUpdateOutcome, KeyDbUpdateError> {
    let aacs_dir = resolve_aacs_dir(env, options)?;
    let staging_root = resolve_staging_root(env, options)?;
    let target = aacs_keydb_path(&aacs_dir);
    let backup = backup_path_for(&target);
    let staging = StagingGuard::new(&staging_root, "update")?;

    // 1) 取得 zip：离线导入只读用户文件（不复制/不移动）；在线下载固定 URL 到 staging。
    let (zip_path, header_change_date, via, resumed_from, attempts) = match options
        .offline_zip
        .as_deref()
    {
        Some(zip_path) => {
            validate_offline_zip(zip_path)?;
            verify_zip_payload(zip_path)?;
            (zip_path.to_path_buf(), None, VIA_OFFLINE_ZIP, 0, 1)
        }
        None => {
            let download = staging.path.join("keydb-community.zip");
            let report = download_keydb_zip(fetcher, &download, policy)?;
            // 下载成功 ≠ 资产有效：zip 完整性（魔数 + 中央目录）与体积门禁仍是最终门禁，
            // 任一项失败都不改动现有文件、也不覆盖 `.bak`。
            verify_zip_payload(&download)?;
            let size = fs::metadata(&download)
                .map_err(|error| KeyDbUpdateError::Io(format!("读取下载文件元数据失败：{error}")))?
                .len();
            check_download_size(size)?;
            (
                download,
                report.change_date,
                VIA_ONLINE,
                report.resumed_from,
                report.attempts,
            )
        }
    };

    // 2) 白名单解压（只落 KEYDB.cfg）+ 语义门禁。全部通过前不改动现有文件。
    let extracted = extract_keydb(&zip_path, &staging.path)?;
    let scan = validate_update_candidate(&extracted)?;

    // 3) 备份现有文件 → 原子写入标准路径 → **回读 SHA256** 校验（防半截/错位写入）。
    let backed_up = backup_existing_keydb(&target, &backup)?;
    write_keydb_atomically_verified(&extracted, &target, &scan.sha256)?;
    let backup_path = backed_up.then(|| backup.display().to_string());

    // 4) R106：兜底同步到 `%USERPROFILE%\.MakeMKV\KEYDB.cfg`（开关 `keydbSyncMakeMkv`，默认 true）。
    //    aacs 已成功；`.MakeMKV` 的任何失败只记 warning（partial），绝不回滚/影响 aacs 结果。
    let makemkv = sync_keydb_to_makemkv(env, options, &extracted, &scan);
    let mut warnings = Vec::new();
    if let Some(error) = makemkv.error.clone() {
        warnings.push(error);
    }
    let partial = !warnings.is_empty();

    // R88：在线下载的「断点续传/尝试次数」必须在结果里可见（排障 + UI 提示）。
    let transfer_note = if via == VIA_ONLINE {
        let resume = if resumed_from > 0 {
            format!("，断点续传自 {}", format_size(resumed_from))
        } else {
            String::new()
        };
        format!("（下载尝试 {attempts} 次{resume}）")
    } else {
        String::new()
    };
    let prefix = if partial {
        "KEYDB 已更新（aacs 成功；.MakeMKV 同步失败，partial）"
    } else {
        "KEYDB 已更新（社区数据，未校验）"
    };
    let message = format!(
        "{prefix}：{}，{} 条密钥行{}；SHA256 {}…{}{transfer_note}",
        format_size(scan.bytes),
        scan.key_lines,
        match backup_path.as_deref() {
            Some(path) => format!("；原文件已备份为 {path}"),
            None => "；原文件不存在，本次为首次写入".to_string(),
        },
        &scan.sha256[..12.min(scan.sha256.len())],
        makemkv_sync_note(&makemkv),
    );
    Ok(KeyDbUpdateOutcome {
        path: target.display().to_string(),
        size: scan.bytes,
        sha256: scan.sha256,
        change_date: header_change_date.or(scan.change_date),
        key_lines: scan.key_lines,
        backup_path,
        source: UPDATE_SOURCE.to_string(),
        verified: false,
        via: via.to_string(),
        resumed_from,
        attempts,
        message,
        makemkv,
        partial,
        warnings,
    })
}

/// 生产入口：从 `%APPDATA%\aacs\KEYDB.cfg.bak` 恢复上一次备份。
pub fn restore_keydb_backup(
    options: &KeyDbUpdateOptions,
) -> Result<KeyDbUpdateOutcome, KeyDbUpdateError> {
    let env = ProbeEnv::from_process();
    restore_keydb_backup_with(&env, options)
}

/// 可注入实现（单测用 `TempDir` + 注入 `aacs_dir`）。
pub fn restore_keydb_backup_with(
    env: &ProbeEnv,
    options: &KeyDbUpdateOptions,
) -> Result<KeyDbUpdateOutcome, KeyDbUpdateError> {
    let aacs_dir = resolve_aacs_dir(env, options)?;
    let target = aacs_keydb_path(&aacs_dir);
    let backup = backup_path_for(&target);
    match fs::metadata(&backup) {
        Ok(metadata) if metadata.is_file() => {}
        _ => return Err(KeyDbUpdateError::BackupMissing(backup)),
    }
    let size = fs::metadata(&backup)
        .map_err(|error| KeyDbUpdateError::Io(format!("读取备份元数据失败：{error}")))?
        .len();
    if size == 0 {
        return Err(KeyDbUpdateError::BackupFailed(
            "备份文件为空，拒绝恢复（可先「更新 KEYDB」生成新备份）".to_string(),
        ));
    }
    if size > MAX_KEYDB_BYTES {
        return Err(KeyDbUpdateError::SizeOutOfRange {
            size,
            min: 1,
            max: MAX_KEYDB_BYTES,
        });
    }
    let scan = scan_keydb_file(&backup)?;
    write_keydb_atomically_verified(&backup, &target, &scan.sha256)?;
    // R106：恢复备份**只回滚 aacs 标准路径**（`docs/COMMAND-CONTRACT.md`）；
    // 不自动改写 `.MakeMKV` 兜底副本（避免「回滚 aacs 却把 MakeMKV 库也回滚」的意外副作用）。
    let sync_enabled = resolve_sync_make_mkv(env, options);
    let makemkv = KeyDbMakeMkvSyncDto {
        enabled: sync_enabled,
        status: MAKEMKV_SYNC_SKIPPED.to_string(),
        path: resolve_makemkv_dir(env, options)
            .map(|dir| dir.join(FILE_NAME).display().to_string()),
        error: None,
        ..KeyDbMakeMkvSyncDto::default()
    };
    Ok(KeyDbUpdateOutcome {
        path: target.display().to_string(),
        size: scan.bytes,
        sha256: scan.sha256,
        change_date: scan.change_date,
        key_lines: scan.key_lines,
        backup_path: Some(backup.display().to_string()),
        source: UPDATE_SOURCE.to_string(),
        verified: false,
        via: VIA_BACKUP.to_string(),
        resumed_from: 0,
        attempts: 1,
        message: format!(
            "已从备份恢复 KEYDB：{}（{} 条密钥行）；备份文件保留，可重复恢复或再次更新；\
             恢复仅写 aacs 标准路径，不自动同步 .MakeMKV",
            format_size(scan.bytes),
            scan.key_lines
        ),
        makemkv,
        partial: false,
        warnings: Vec::new(),
    })
}

/// 生产入口：KEYDB 当前状态（只读；命中文件会计算 SHA256/行数；不联网、不写盘）。
pub fn status_from_process() -> KeyDbStatusDto {
    status_with(&ProbeEnv::from_process())
}

/// 可注入实现（单测用 `ProbeEnv::for_test`，不读真实用户文件）。
///
/// R106：除原有扁平字段（兼容旧前端）外，另给 aacs 与 `.MakeMKV` 两个写入目标各自独立的
/// `aacs` / `makemkv` 状态（路径/大小/更新时间/状态/备份）与同步开关 `makemkvSyncEnabled`。
pub fn status_with(env: &ProbeEnv) -> KeyDbStatusDto {
    let sync_enabled = resolve_sync_make_mkv(env, &KeyDbUpdateOptions::default());
    let managed = keydb_config_base(env).map(|base| aacs_keydb_path(&base.join("aacs")));
    let aacs_backup = managed.as_ref().map(|target| backup_path_for(target));
    let aacs = keydb_target_state(managed.clone(), aacs_backup, true, "");
    let makemkv_dir = resolve_makemkv_dir(env, &KeyDbUpdateOptions::default());
    let makemkv = keydb_target_state(
        makemkv_dir.as_ref().map(|dir| dir.join(FILE_NAME)),
        makemkv_dir
            .as_ref()
            .map(|dir| dir.join(MAKEMKV_BACKUP_FILE_NAME)),
        sync_enabled,
        "同步开关已关闭（KEYDB 卡片可开启；aacs 标准路径不受影响）",
    );
    let mut dto = KeyDbStatusDto {
        found: false,
        path: None,
        source: UPDATE_SOURCE.to_string(),
        source_label: None,
        size: None,
        modified: None,
        age_days: None,
        stale: false,
        sha256: None,
        key_lines: None,
        change_date: None,
        scan_error: None,
        verified: false,
        managed_path: managed.as_ref().map(|path| path.display().to_string()),
        managed_exists: aacs.exists,
        backup_path: aacs.backup_path.clone(),
        backup_size: aacs.backup_size,
        makemkv_sync_enabled: sync_enabled,
        aacs,
        makemkv,
    };
    let Some(location) = locate(env) else {
        return dto;
    };
    dto.found = true;
    dto.path = Some(location.path.display().to_string());
    dto.source_label = Some(location.source.label().to_string());
    dto.size = Some(location.size);
    if let Some(modified) = location.modified {
        dto.modified = Some(manifest::system_time_to_iso8601(modified));
        dto.age_days = age_days(modified, SystemTime::now());
        dto.stale = dto.age_days.is_some_and(|days| days > STALE_AFTER_DAYS);
    }
    if location.size == 0 {
        dto.scan_error = Some("文件为空，视为无效（可更新或删除后重新放置）".to_string());
        return dto;
    }
    if location.size > MAX_KEYDB_BYTES {
        dto.scan_error = Some(format!(
            "文件大小 {} 超过哈希/行数解析上限 {}，跳过内容校验",
            format_size(location.size),
            format_size(MAX_KEYDB_BYTES)
        ));
        return dto;
    }
    match scan_keydb_file(&location.path) {
        Ok(scan) => {
            if scan.bytes != location.size {
                dto.scan_error = Some(format!(
                    "扫描字节数（{}）与文件大小（{}）不一致",
                    scan.bytes, location.size
                ));
            }
            dto.sha256 = Some(scan.sha256);
            dto.key_lines = Some(scan.key_lines);
            dto.change_date = scan.change_date;
        }
        Err(error) => dto.scan_error = Some(error.to_string()),
    }
    dto
}

/// 目标文件：`<aacs_dir>\KEYDB.cfg`。
fn aacs_keydb_path(aacs_dir: &Path) -> PathBuf {
    aacs_dir.join(FILE_NAME)
}

/// 备份文件：与目标同目录的 `KEYDB.cfg.bak`。
fn backup_path_for(target: &Path) -> PathBuf {
    target.with_file_name(BACKUP_FILE_NAME)
}

/// 解析目标目录：注入值优先，否则 libaacs 用户级配置根下的 `aacs`
/// （Windows `%APPDATA%\aacs`；Linux `$XDG_CONFIG_HOME/aacs`，回退 `$HOME/.config/aacs`）。
fn resolve_aacs_dir(
    env: &ProbeEnv,
    options: &KeyDbUpdateOptions,
) -> Result<PathBuf, KeyDbUpdateError> {
    if let Some(dir) = options.aacs_dir.as_ref() {
        return Ok(dir.clone());
    }
    keydb_config_base(env)
        .map(|base| base.join("aacs"))
        .ok_or(KeyDbUpdateError::EnvUnavailable)
}

/// 解析 staging 根：注入值优先，否则 `<deps>/.staging`。
fn resolve_staging_root(
    env: &ProbeEnv,
    options: &KeyDbUpdateOptions,
) -> Result<PathBuf, KeyDbUpdateError> {
    if let Some(root) = options.staging_root.as_ref() {
        return Ok(root.clone());
    }
    env.deps_root()
        .map(|deps| deps.join(STAGING_DIR_NAME))
        .ok_or(KeyDbUpdateError::EnvUnavailable)
}

// ─── R106：`.MakeMKV` 兜底同步（只写用户目录；失败不阻断 aacs）────────────────
//
// 背景（用户实测，2026-11-29）：首次 UHD 解密时 HK 下载失败，手动把 KEYDB.cfg 放到
// `%USERPROFILE%\.MakeMKV` 后成功。任务书结论：即使因果未证实（R3/R74 真机实验显示
// MakeMKV 抓 UHD 并不读 KEYDB），同步到 `.MakeMKV` 也没有坏处，因此默认双写；
// 但 `.MakeMKV` 任何失败都只是 warning，aacs 成功仍算更新成功（partial）。

/// 解析 `.MakeMKV` 目录：注入值优先；否则用户目录下的 `.MakeMKV`
/// （Windows `%USERPROFILE%\.MakeMKV`；Linux `$HOME/.MakeMKV`）。
///
/// **只写用户目录**：绝不写 MakeMKV 安装目录（`%ProgramFiles%\MakeMKV`）。
fn resolve_makemkv_dir(env: &ProbeEnv, options: &KeyDbUpdateOptions) -> Option<PathBuf> {
    if let Some(dir) = options.makemkv_dir.as_ref() {
        return Some(dir.clone());
    }
    env.user_profile
        .as_ref()
        .map(|home| home.join(MAKEMKV_DIR_NAME))
}

/// 解析「同步到 `.MakeMKV`」开关：注入口优先；否则持久化设置 `keydbSyncMakeMkv`（默认 true）。
fn resolve_sync_make_mkv(env: &ProbeEnv, options: &KeyDbUpdateOptions) -> bool {
    options.sync_make_mkv.unwrap_or_else(|| {
        load_auto_update_store_for(env)
            .0
            .settings
            .keydb_sync_make_mkv
    })
}

/// `[KEYDB_MAKEMKV_SYNC_FAILED]` warning 文本（可复制；**不含文件内容**）。
fn makemkv_sync_warning(message: impl std::fmt::Display) -> String {
    format!(
        "[{MAKEMKV_SYNC_FAILED_CODE}] .MakeMKV 同步失败：{message}；aacs 标准路径已更新成功，\
         可稍后重试或忽略（此同步仅为兼容兜底，MakeMKV 是否实际读取 KEYDB 未证实）"
    )
}

/// 更新结果里 `.MakeMKV` 同步的一句话说明。
fn makemkv_sync_note(sync: &KeyDbMakeMkvSyncDto) -> String {
    match sync.status.as_str() {
        MAKEMKV_SYNC_SYNCED => format!(
            "；已同步到 .MakeMKV 兜底路径 {}（MakeMKV 是否实际读取未证实，仅兼容兜底）",
            sync.path.as_deref().unwrap_or("—")
        ),
        MAKEMKV_SYNC_SKIPPED => "；未同步 .MakeMKV（设置已关闭）".to_string(),
        MAKEMKV_SYNC_UNAVAILABLE => "；未同步 .MakeMKV（无法确定 %USERPROFILE%）".to_string(),
        _ => "；aacs 已成功，但 .MakeMKV 同步失败（partial，见 warning；可按提示重试）".to_string(),
    }
}

/// 回读 SHA256 校验：原子写入后重新扫描目标，必须与门禁扫描得到的 SHA256 完全一致。
///
/// 失败返回 [`KeyDbUpdateError::WriteFailed`]（临时文件已清理；目标可能已是新内容，
/// 调用方对 `.MakeMKV` 只记 warning，aacs 路径则 reject 并提示可从 `.bak` 恢复）。
fn write_keydb_atomically_verified(
    source: &Path,
    target: &Path,
    expected_sha256: &str,
) -> Result<KeyDbScan, KeyDbUpdateError> {
    write_keydb_atomically(source, target)?;
    let reread = scan_keydb_file(target)?;
    if reread.sha256 != expected_sha256 {
        return Err(KeyDbUpdateError::WriteFailed(format!(
            "写入 {} 后回读 SHA256 不一致（写入 {}…，回读 {}…）；可能被占用/磁盘异常，请重试",
            target.display(),
            &expected_sha256[..12.min(expected_sha256.len())],
            &reread.sha256[..12.min(reread.sha256.len())]
        )));
    }
    Ok(reread)
}

/// R106：把已通过语义门禁的 KEYDB 原子同步到 `%USERPROFILE%\.MakeMKV\KEYDB.cfg`。
///
/// - 开关关闭 → `skipped`（不建目录/不写盘）；
/// - 无法确定 `%USERPROFILE%` → `unavailable`（warning，aacs 不受影响）；
/// - `.MakeMKV` 不存在 → `create_dir_all` 创建（权限失败 → `failed` + warning，不阻断 aacs）；
/// - 目标已存在 → 先备份为独立备份名 `KEYDB.cfg.blushift.bak`（**不覆盖** MakeMKV 自己的
///   `KEYDB.cfg.bak`）；
/// - 同卷临时文件 → `sync_all` → rename 原子替换 → **回读 SHA256**。
///
/// 任何失败都只返回 `status=failed` + `error`（`[KEYDB_MAKEMKV_SYNC_FAILED]`），**绝不**影响
/// 已成功的 aacs 结果；错误文本只含路径/体积信息，不含文件内容。
fn sync_keydb_to_makemkv(
    env: &ProbeEnv,
    options: &KeyDbUpdateOptions,
    source: &Path,
    scan: &KeyDbScan,
) -> KeyDbMakeMkvSyncDto {
    let enabled = resolve_sync_make_mkv(env, options);
    let dir = resolve_makemkv_dir(env, options);
    let mut sync = KeyDbMakeMkvSyncDto {
        enabled,
        status: MAKEMKV_SYNC_SKIPPED.to_string(),
        path: dir
            .as_ref()
            .map(|dir| dir.join(FILE_NAME).display().to_string()),
        ..KeyDbMakeMkvSyncDto::default()
    };
    if !enabled {
        return sync;
    }
    let Some(dir) = dir else {
        sync.status = MAKEMKV_SYNC_UNAVAILABLE.to_string();
        sync.error = Some(makemkv_sync_warning(
            "无法确定 %USERPROFILE%（环境变量缺失），已跳过；aacs 标准路径已更新成功",
        ));
        return sync;
    };
    let target = dir.join(FILE_NAME);
    let backup = dir.join(MAKEMKV_BACKUP_FILE_NAME);
    // 1) 目录不存在则创建（权限失败 → warning，不阻断 aacs）。
    if let Err(error) = fs::create_dir_all(&dir) {
        sync.status = MAKEMKV_SYNC_FAILED.to_string();
        sync.error = Some(makemkv_sync_warning(format!(
            "创建目录 {} 失败（权限/磁盘/同名文件占用）：{error}",
            dir.display()
        )));
        return sync;
    }
    // 2) 备份旧文件（独立备份名；不覆盖 MakeMKV 自己的 KEYDB.cfg.bak）。
    match backup_existing_keydb(&target, &backup) {
        Ok(true) => sync.backup_path = Some(backup.display().to_string()),
        Ok(false) => {}
        Err(error) => {
            sync.status = MAKEMKV_SYNC_FAILED.to_string();
            sync.error = Some(makemkv_sync_warning(format!(
                "备份现有 .MakeMKV KEYDB 失败：{error}（目标文件未被改动）"
            )));
            return sync;
        }
    }
    // 3) 原子写入 + 回读 SHA256 校验。
    match write_keydb_atomically_verified(source, &target, &scan.sha256) {
        Ok(reread) => {
            sync.status = MAKEMKV_SYNC_SYNCED.to_string();
            sync.size = Some(reread.bytes);
            sync.sha256 = Some(reread.sha256);
            sync.updated_at = fs::metadata(&target)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .map(manifest::system_time_to_iso8601);
        }
        Err(error) => {
            sync.status = MAKEMKV_SYNC_FAILED.to_string();
            sync.error = Some(makemkv_sync_warning(format!(
                "写入 {} 失败：{error}",
                target.display()
            )));
        }
    }
    sync
}

/// 单个写入目标的只读状态（文件元数据；**不读文件内容**）。
///
/// 状态稳定值：`ok` / `missing` / `empty` / `error` / `disabled` / `unavailable`。
fn keydb_target_state(
    path: Option<PathBuf>,
    backup: Option<PathBuf>,
    enabled: bool,
    disabled_detail: &str,
) -> KeyDbTargetStateDto {
    let mut state = KeyDbTargetStateDto {
        path: path.as_ref().map(|path| path.display().to_string()),
        status: "unavailable".to_string(),
        ..KeyDbTargetStateDto::default()
    };
    if let Some(backup) = backup {
        if backup.is_file() {
            state.backup_size = fs::metadata(&backup).ok().map(|metadata| metadata.len());
            state.backup_path = Some(backup.display().to_string());
        }
    }
    let Some(path) = path else {
        state.detail = Some("无法确定路径（环境变量缺失）".to_string());
        return state;
    };
    state.status = if enabled {
        "missing".to_string()
    } else {
        "disabled".to_string()
    };
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            state.exists = true;
            state.size = Some(metadata.len());
            if let Some(modified) = metadata.modified().ok() {
                state.updated_at = Some(manifest::system_time_to_iso8601(modified));
            }
            if enabled {
                if metadata.len() == 0 {
                    state.status = "empty".to_string();
                    state.detail = Some("文件为空，视为无效（可重新更新）".to_string());
                } else {
                    state.status = "ok".to_string();
                }
            }
        }
        Ok(_) => {
            state.detail = Some("同名路径不是普通文件（目录/链接），不会覆盖".to_string());
            state.status = if enabled {
                "error".to_string()
            } else {
                "disabled".to_string()
            };
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            state.detail = Some(if enabled {
                "尚无文件（成功更新时自动创建）".to_string()
            } else {
                disabled_detail.to_string()
            });
        }
        Err(error) => {
            state.detail = Some(format!("读取元数据失败：{error}"));
            state.status = if enabled {
                "error".to_string()
            } else {
                "disabled".to_string()
            };
        }
    }
    state
}

/// staging 目录 RAII 守卫：成功/失败/提前返回都递归清理（不残留半截 zip/解压文件）。
struct StagingGuard {
    path: PathBuf,
}

impl StagingGuard {
    fn new(root: &Path, label: &str) -> Result<Self, KeyDbUpdateError> {
        let path = root.join(format!("keydb-{label}-{}", manifest::unique_suffix()));
        archive::fresh_directory(&path)
            .map_err(|error| KeyDbUpdateError::Io(format!("创建 staging 目录失败：{error}")))?;
        Ok(Self { path })
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 校验离线 zip 路径：必须存在、是普通文件、体积不超过下载上限（不设下限，允许裁剪包）。
fn validate_offline_zip(path: &Path) -> Result<u64, KeyDbUpdateError> {
    if !path.is_absolute() {
        return Err(KeyDbUpdateError::OfflineZipInvalid {
            path: path.display().to_string(),
            reason: "必须是绝对路径".to_string(),
        });
    }
    let metadata = fs::metadata(path).map_err(|error| KeyDbUpdateError::OfflineZipInvalid {
        path: path.display().to_string(),
        reason: format!("文件不可访问：{error}"),
    })?;
    if !metadata.is_file() {
        return Err(KeyDbUpdateError::OfflineZipInvalid {
            path: path.display().to_string(),
            reason: "不是普通文件".to_string(),
        });
    }
    let size = metadata.len();
    if size > MAX_DOWNLOAD_BYTES {
        return Err(KeyDbUpdateError::DownloadTooLarge {
            size,
            max: MAX_DOWNLOAD_BYTES,
        });
    }
    Ok(size)
}

// ─── 在线下载：断点续传 + 有界重试（R88）────────────────────────────────
//
// 真机故障（2026-11-29）：fvonline 在约 21.8/23.5 MB 处被服务端/中间层截断
//（ureq 报 `io: unexpected end of file`），单次 GET 只能安全失败。R88 的处理：
// - 下载循环最多 [`DOWNLOAD_MAX_ATTEMPTS`] 次（线性退避）；只有 transient 失败重试；
// - 下载中/成功后校验响应头声明的长度；短读（提前 EOF/读超时/连接重置）时**保留**
//   staging partial，下一次用 `Range: bytes=<已有字节>-` 继续；
// - 服务器忽略 Range 返回 200 → 清空 partial 从 0 重下（`resumed_from=0`）；
// - `Content-Range` 起点必须等于本地 partial 长度、总长必须在 5–128 MiB；
// - 任一「确定性」门禁（HTML/过小/过大/非法 206/zip 损坏）立即失败、不重试；
// - 重试耗尽后错误带尝试次数（`FetchFailed/HttpStatus` 的 `attempts`），稳定错误码不变。

/// 一次成功下载的报告（失败由 [`KeyDbUpdateError`] 表达）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyDbDownloadReport {
    /// 响应头 `FVDB_ChangeDate`（最近一次成功响应；可能为 `None`）。
    change_date: Option<String>,
    /// 最终那次尝试开始时已有的字节数（`0` = 完整下载）。
    resumed_from: u64,
    /// 实际 HTTP 请求次数。
    attempts: u32,
}

/// 单次尝试的结局（`complete=false` 表示「有进展，但服务器只给了一个区间窗口」）。
struct KeyDbAttemptOutcome {
    complete: bool,
    change_date: Option<String>,
    resumed_from: u64,
}

/// 单次尝试失败：`transient=true` 才允许保留 partial 重试/续传。
struct KeyDbAttemptFailure {
    error: KeyDbUpdateError,
    transient: bool,
}

impl KeyDbAttemptFailure {
    fn transient(error: KeyDbUpdateError) -> Self {
        Self {
            error,
            transient: true,
        }
    }

    fn fatal(error: KeyDbUpdateError) -> Self {
        Self {
            error,
            transient: false,
        }
    }
}

/// 在线下载 zip 到 staging（Range 续传 + 有界重试）；返回版本戳/续传信息。
fn download_keydb_zip(
    fetcher: &dyn KeyDbFetcher,
    destination: &Path,
    policy: &KeyDbRetryPolicy,
) -> Result<KeyDbDownloadReport, KeyDbUpdateError> {
    let max_attempts = policy.max_attempts.max(1);
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match download_keydb_attempt(fetcher, UPDATE_URL, destination, attempts) {
            Ok(outcome) => {
                if outcome.complete {
                    return Ok(KeyDbDownloadReport {
                        change_date: outcome.change_date,
                        resumed_from: outcome.resumed_from,
                        attempts,
                    });
                }
                // 服务器只回了区间的一部分（例如只给 1 MiB 窗口）：立即继续 Range 续传
                //（不按「失败」退避），但总请求数仍受 max_attempts 约束，避免死循环。
                if attempts >= max_attempts {
                    return Err(KeyDbUpdateError::FetchFailed {
                        message: "服务器分多次返回区间，重试次数用尽后仍未下载完整".to_string(),
                        attempts,
                    });
                }
            }
            Err(failure) => {
                if !failure.transient || attempts >= max_attempts {
                    return Err(failure.error);
                }
                // 线性退避（基础 300ms → 300/600…）；测试注入 ZERO 避免真实等待。
                if !policy.retry_delay.is_zero() {
                    std::thread::sleep(policy.retry_delay.saturating_mul(attempts));
                }
            }
        }
    }
}

/// 单次 HTTP 尝试：续传/重下 + 响应头长度/区间校验 + 流式落盘。
fn download_keydb_attempt(
    fetcher: &dyn KeyDbFetcher,
    url: &str,
    destination: &Path,
    attempt: u32,
) -> Result<KeyDbAttemptOutcome, KeyDbAttemptFailure> {
    // 已有 partial（上次尝试保留）→ 计算续传起点；超过硬上限的坏 partial 直接清掉。
    let mut offset = fs::metadata(destination)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if offset > MAX_DOWNLOAD_BYTES {
        let _ = fs::remove_file(destination);
        offset = 0;
    }
    let range = (offset > 0).then(|| ByteRange::from(offset));
    let mut response = fetcher.fetch(url, range).map_err(|message| {
        // 传输层失败（DNS/TLS/超时/连接重置）：保留已有 partial，下一次 Range 续传。
        KeyDbAttemptFailure::transient(KeyDbUpdateError::FetchFailed {
            message,
            attempts: attempt,
        })
    })?;

    let status = response.status;
    // R67/R88：Content-Type 为 text/html 说明拿到的是代理/登录页而不是 zip；确定性失败不重试。
    if downloader::is_html_content_type(response.content_type.as_deref()) {
        let _ = fs::remove_file(destination);
        return Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::HtmlResponse));
    }

    match status {
        // 200 = 完整资源（首次请求，或服务器忽略 Range）：从 0 重写。
        200 => {
            let declared = response.content_length;
            check_declared_size(declared).map_err(KeyDbAttemptFailure::fatal)?;
            let written = stream_body_to(destination, false, 0, &mut response.body, attempt)?;
            validate_declared_length(destination, written, declared, attempt)?;
            Ok(KeyDbAttemptOutcome {
                complete: true,
                change_date: response.change_date,
                resumed_from: 0,
            })
        }
        // 206 = 区间响应：必须与本地 partial 起点/服务器总长交叉校验。
        206 => match response.content_range {
            Some(content_range) => {
                if content_range.start != offset {
                    if offset > 0 {
                        // 本地 partial 与资源不匹配（换版本/换源）：清掉，下次从 0 重下。
                        let _ = fs::remove_file(destination);
                        return Err(KeyDbAttemptFailure::transient(
                            KeyDbUpdateError::FetchFailed {
                                message: format!(
                                    "断点续传区间不匹配（期望从 {offset} 字节开始，服务器返回 {}），已清空 partial 重下",
                                    content_range.start
                                ),
                                attempts: attempt,
                            },
                        ));
                    }
                    return Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::FetchFailed {
                        message: format!(
                            "服务器返回的区间起点非法（未请求 Range 却返回 {}-{}）",
                            content_range.start, content_range.end
                        ),
                        attempts: attempt,
                    }));
                }
                if content_range.end < content_range.start {
                    return Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::FetchFailed {
                        message: format!(
                            "服务器返回非法 Content-Range（{}-{}）",
                            content_range.start, content_range.end
                        ),
                        attempts: attempt,
                    }));
                }
                check_declared_size(content_range.total).map_err(KeyDbAttemptFailure::fatal)?;
                let expected = content_range
                    .end
                    .saturating_sub(content_range.start)
                    .saturating_add(1);
                let written =
                    stream_body_to(destination, true, offset, &mut response.body, attempt)?;
                if written > expected {
                    let _ = fs::remove_file(destination);
                    return Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::FetchFailed {
                        message: format!(
                            "响应体超过 Content-Range 声明的区间长度：声明 {expected} 字节，实收 {written} 字节"
                        ),
                        attempts: attempt,
                    }));
                }
                if written < expected {
                    // 区间内短读：保留 partial，下一次从 offset+written 继续 Range。
                    return Err(KeyDbAttemptFailure::transient(
                        KeyDbUpdateError::FetchFailed {
                            message: format!(
                                "响应体被截断：Content-Range 声明区间 {expected} 字节，实收 {written} 字节"
                            ),
                            attempts: attempt,
                        },
                    ));
                }
                let total_written = offset.saturating_add(written);
                if let Some(total) = content_range.total {
                    if total_written > total {
                        let _ = fs::remove_file(destination);
                        return Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::FetchFailed {
                            message: format!(
                                "续传后文件大小 {total_written} 超过服务器声明的总长 {total}"
                            ),
                            attempts: attempt,
                        }));
                    }
                    if total_written < total {
                        // 服务器只给了一个区间窗口：继续下一次 Range（有进展，无退避）。
                        return Ok(KeyDbAttemptOutcome {
                            complete: false,
                            change_date: response.change_date,
                            resumed_from: offset,
                        });
                    }
                }
                Ok(KeyDbAttemptOutcome {
                    complete: true,
                    change_date: response.change_date,
                    resumed_from: offset,
                })
            }
            None => {
                if offset > 0 {
                    let _ = fs::remove_file(destination);
                    Err(KeyDbAttemptFailure::transient(
                        KeyDbUpdateError::FetchFailed {
                            message: "服务器返回 206 但缺少 Content-Range；已清空 partial 从头重下"
                                .to_string(),
                            attempts: attempt,
                        },
                    ))
                } else {
                    Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::FetchFailed {
                        message: "服务器返回 206 但缺少 Content-Range，无法校验区间".to_string(),
                        attempts: attempt,
                    }))
                }
            }
        },
        // 416 = 请求区间不可满足：offset>0 时本地 partial 可能不是这个资源，清掉重来；
        // 没发 Range 时重试无意义。
        416 => {
            if offset > 0 {
                let _ = fs::remove_file(destination);
                Err(KeyDbAttemptFailure::transient(
                    KeyDbUpdateError::HttpStatus {
                        status,
                        attempts: attempt,
                    },
                ))
            } else {
                Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::HttpStatus {
                    status,
                    attempts: attempt,
                }))
            }
        }
        other if is_retryable_http_status(other) => {
            // 5xx/408/429：服务器临时故障——保留 partial，退避后用 Range 续传。
            Err(KeyDbAttemptFailure::transient(
                KeyDbUpdateError::HttpStatus {
                    status: other,
                    attempts: attempt,
                },
            ))
        }
        other => Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::HttpStatus {
            status: other,
            attempts: attempt,
        })),
    }
}

/// 5xx/408/429 属于 transient（值得有界重试）；其余 4xx 是确定性拒绝。
fn is_retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 429) || (500..600).contains(&status)
}

/// 响应头声明大小门禁（5–128 MiB）：超限/过小都是确定性失败，不重试。
fn check_declared_size(declared: Option<u64>) -> Result<(), KeyDbUpdateError> {
    let Some(size) = declared else {
        return Ok(());
    };
    if size > MAX_DOWNLOAD_BYTES {
        return Err(KeyDbUpdateError::DownloadTooLarge {
            size,
            max: MAX_DOWNLOAD_BYTES,
        });
    }
    if size < MIN_DOWNLOAD_BYTES {
        return Err(KeyDbUpdateError::DownloadTooSmall {
            size,
            min: MIN_DOWNLOAD_BYTES,
        });
    }
    Ok(())
}

/// 校验 200 响应的实收字节数与 `Content-Length`：短读可续传，超读不可信。
fn validate_declared_length(
    destination: &Path,
    received: u64,
    declared: Option<u64>,
    attempt: u32,
) -> Result<(), KeyDbAttemptFailure> {
    let Some(declared) = declared else {
        return Ok(());
    };
    if received > declared {
        let _ = fs::remove_file(destination);
        return Err(KeyDbAttemptFailure::fatal(KeyDbUpdateError::FetchFailed {
            message: format!(
                "响应体超过声明长度：服务器声明 {declared} 字节，实收 {received} 字节（已删除不可信文件）"
            ),
            attempts: attempt,
        }));
    }
    if received < declared {
        // 提前 EOF（TCP FIN/代理裁剪）：保留已下载前缀，下一次用 Range 续传。
        return Err(KeyDbAttemptFailure::transient(
            KeyDbUpdateError::FetchFailed {
                message: format!(
                    "响应体被截断：服务器声明 {declared} 字节，实收 {received} 字节（保留已下载部分准备续传）"
                ),
                attempts: attempt,
            },
        ));
    }
    Ok(())
}

/// 把响应体流式写入 staging（`append=false` 时截断重写）；返回本次写入字节数。
fn stream_body_to(
    destination: &Path,
    append: bool,
    start: u64,
    body: &mut dyn Read,
    attempt: u32,
) -> Result<u64, KeyDbAttemptFailure> {
    let opened = if append {
        fs::OpenOptions::new()
            .write(true)
            .append(true)
            .open(destination)
    } else {
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(destination)
    };
    let mut file = opened.map_err(|error| {
        KeyDbAttemptFailure::fatal(KeyDbUpdateError::WriteFailed(format!(
            "创建 staging 临时文件失败（{}）：{error}",
            destination.display()
        )))
    })?;
    let mut buffer = vec![0u8; downloader::DEFAULT_CHUNK_SIZE];
    let mut written = 0u64;
    loop {
        let read = match body.read(&mut buffer) {
            Ok(read) => read,
            Err(error) => {
                // 读超时/连接重置/`unexpected end of file`：保留已写部分供 Range 续传。
                return Err(KeyDbAttemptFailure::transient(
                    KeyDbUpdateError::FetchFailed {
                        message: format!(
                            "读取响应体失败（本次已写 {written} 字节，总计 {} 字节）：{error}",
                            start.saturating_add(written)
                        ),
                        attempts: attempt,
                    },
                ));
            }
        };
        if read == 0 {
            break;
        }
        written = written.saturating_add(read as u64);
        let total = start.saturating_add(written);
        if total > MAX_DOWNLOAD_BYTES {
            drop(file);
            let _ = fs::remove_file(destination);
            return Err(KeyDbAttemptFailure::fatal(
                KeyDbUpdateError::DownloadTooLarge {
                    size: total,
                    max: MAX_DOWNLOAD_BYTES,
                },
            ));
        }
        file.write_all(&buffer[..read]).map_err(|error| {
            KeyDbAttemptFailure::fatal(KeyDbUpdateError::WriteFailed(format!(
                "写 staging 临时文件失败：{error}"
            )))
        })?;
    }
    file.sync_all().map_err(|error| {
        KeyDbAttemptFailure::fatal(KeyDbUpdateError::WriteFailed(format!(
            "staging 临时文件落盘失败：{error}"
        )))
    })?;
    Ok(written)
}

/// 检查 zip 魔数/HTML 特征/中央目录完整性（R88：完整下载后仍须做最终 zip 门禁）。
///
/// - 代理登录页常以 200 + 网页返回（Content-Type 也可能缺失）→ `KEYDB_HTML_RESPONSE`；
/// - 只有本地文件头但缺少 `End of Central Directory`（服务端缓存了半截文件、但
///   `Content-Length` 与实收字节又恰好一致）→ `KEYDB_BAD_ZIP`，绝不进入解压/写盘；
/// - 中央目录偏移/大小必须落在文件内且指向 `PK\x01\x02` 目录签名（zip 结构门禁）。
fn verify_zip_payload(path: &Path) -> Result<(), KeyDbUpdateError> {
    let mut file = File::open(path)
        .map_err(|error| KeyDbUpdateError::Io(format!("打开 zip 失败：{error}")))?;
    let metadata = file
        .metadata()
        .map_err(|error| KeyDbUpdateError::Io(format!("读取 zip 元数据失败：{error}")))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(KeyDbUpdateError::BadZip(
            "下载文件为空/不是普通文件".to_string(),
        ));
    }
    let len = metadata.len();
    let mut prefix = [0u8; 8];
    let mut filled = 0usize;
    while filled < prefix.len() {
        let read = file
            .read(&mut prefix[filled..])
            .map_err(|error| KeyDbUpdateError::Io(format!("读取 zip 头失败：{error}")))?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    let prefix = &prefix[..filled];
    let start = prefix
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(prefix.len());
    let head = &prefix[start..];
    if head.first() == Some(&b'<') {
        return Err(KeyDbUpdateError::HtmlResponse);
    }
    if !(head.starts_with(b"PK\x03\x04")
        || head.starts_with(b"PK\x05\x06")
        || head.starts_with(b"PK\x07\x08"))
    {
        return Err(KeyDbUpdateError::BadZip(
            "缺少 zip 魔数（可能不是 fvonline 社区库 zip，或已被截断/损坏）".to_string(),
        ));
    }
    verify_zip_central_directory(&mut file, len)
}

/// 校验 zip 中央目录（EOCD）存在且指向合法中央目录头（zip 结构完整性最终门禁）。
fn verify_zip_central_directory(file: &mut File, len: u64) -> Result<(), KeyDbUpdateError> {
    const EOCD_MIN_BYTES: u64 = 22;
    const MAX_COMMENT_BYTES: u64 = 65_535;
    if len < EOCD_MIN_BYTES {
        return Err(KeyDbUpdateError::BadZip(
            "文件过短，缺少 zip 中央目录结束记录（疑似截断）".to_string(),
        ));
    }
    let tail_len = len.min(EOCD_MIN_BYTES + MAX_COMMENT_BYTES);
    let tail_start = len - tail_len;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|error| KeyDbUpdateError::Io(format!("定位 zip 尾部失败：{error}")))?;
    let mut tail = vec![0u8; tail_len as usize];
    file.read_exact(&mut tail)
        .map_err(|error| KeyDbUpdateError::Io(format!("读取 zip 尾部失败：{error}")))?;
    // 从后往前找最后一个 EOCD 签名（`PK\x05\x06`）。
    let Some(position) = tail.windows(4).rposition(|window| window == b"PK\x05\x06") else {
        return Err(KeyDbUpdateError::BadZip(
            "缺少 zip 中央目录结束记录（EOCD）：文件被截断或不是完整 zip".to_string(),
        ));
    };
    let eocd = tail_start + position as u64;
    if eocd + EOCD_MIN_BYTES > len {
        return Err(KeyDbUpdateError::BadZip(
            "zip 中央目录结束记录不完整（疑似截断）".to_string(),
        ));
    }
    let record = &tail[position..];
    let comment_len = u64::from(u16::from_le_bytes([record[20], record[21]]));
    if eocd + EOCD_MIN_BYTES + comment_len > len {
        return Err(KeyDbUpdateError::BadZip(
            "zip 注释长度超出文件末尾（疑似截断/结构损坏）".to_string(),
        ));
    }
    let central_size = u64::from(u32::from_le_bytes([
        record[12], record[13], record[14], record[15],
    ]));
    let central_offset = u64::from(u32::from_le_bytes([
        record[16], record[17], record[18], record[19],
    ]));
    // zip64 用 0xFFFFFFFF 占位（真实值在 zip64 记录里）：交给后续解压器判定。
    if central_size != u64::from(u32::MAX) && central_offset != u64::from(u32::MAX) {
        let central_end = central_offset.saturating_add(central_size);
        if central_offset >= len || central_end > len || central_end > eocd {
            return Err(KeyDbUpdateError::BadZip(
                "zip 中央目录偏移/大小越界（疑似截断/结构损坏）".to_string(),
            ));
        }
        if central_size > 0 {
            let mut signature = [0u8; 4];
            file.seek(SeekFrom::Start(central_offset))
                .map_err(|error| KeyDbUpdateError::Io(format!("定位 zip 中央目录失败：{error}")))?;
            file.read_exact(&mut signature)
                .map_err(|error| KeyDbUpdateError::Io(format!("读取 zip 中央目录失败：{error}")))?;
            if signature != *b"PK\x01\x02" {
                return Err(KeyDbUpdateError::BadZip(
                    "中央目录签名非法（文件可能被截断/篡改）".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// 在线下载体积门禁（魔数检查之后；诊断顺序：HTML/坏 zip 优先于「太小」）。
fn check_download_size(size: u64) -> Result<(), KeyDbUpdateError> {
    if size < MIN_DOWNLOAD_BYTES {
        return Err(KeyDbUpdateError::DownloadTooSmall {
            size,
            min: MIN_DOWNLOAD_BYTES,
        });
    }
    if size > MAX_DOWNLOAD_BYTES {
        return Err(KeyDbUpdateError::DownloadTooLarge {
            size,
            max: MAX_DOWNLOAD_BYTES,
        });
    }
    Ok(())
}

/// zip 白名单解压：只把 `KEYDB.cfg` 落到 staging（其它条目跳过、不写盘；非法条目整包拒绝）。
fn extract_keydb(zip_path: &Path, staging_dir: &Path) -> Result<PathBuf, KeyDbUpdateError> {
    let extract_dir = staging_dir.join("extract");
    let mut policy = ExtractPolicy::mapped([(FILE_NAME, FILE_NAME)]);
    policy.max_entries = MAX_ZIP_ENTRIES;
    policy.max_file_bytes = MAX_KEYDB_BYTES;
    policy.max_total_bytes = MAX_KEYDB_BYTES;
    let report = archive::extract_zip(zip_path, &extract_dir, &policy)
        .map_err(|error| KeyDbUpdateError::ExtractFailed(error.to_string()))?;
    let extracted_path = extract_dir.join(FILE_NAME);
    let found = report
        .extracted
        .iter()
        .any(|name| name.eq_ignore_ascii_case(FILE_NAME));
    if !found || !report.missing.is_empty() || !extracted_path.is_file() {
        return Err(KeyDbUpdateError::MissingEntry);
    }
    Ok(extracted_path)
}

/// 语义门禁：大小范围 + 合法条目/密钥行数。
fn validate_update_candidate(path: &Path) -> Result<KeyDbScan, KeyDbUpdateError> {
    let scan = scan_keydb_file(path)?;
    if scan.bytes < MIN_KEYDB_BYTES || scan.bytes > MAX_KEYDB_BYTES {
        return Err(KeyDbUpdateError::SizeOutOfRange {
            size: scan.bytes,
            min: MIN_KEYDB_BYTES,
            max: MAX_KEYDB_BYTES,
        });
    }
    if scan.key_lines < MIN_KEY_LINES {
        return Err(KeyDbUpdateError::TooFewKeyLines {
            found: scan.key_lines,
            min: MIN_KEY_LINES,
        });
    }
    Ok(scan)
}

/// 流式扫描 KEYDB 文件：SHA256 + 条目/密钥行计数 + 可选 `FVDB_ChangeDate` 标记。
///
/// 不把整文件读进内存（真实库 20–70 MiB；恶意包可能更大）：按 64 KiB 块流式哈希，
/// 只保留每行前 [`MAX_LINE_PREFIX_BYTES`] 字节做结构分类（条目/密钥行的语法都在行首）。
pub fn scan_keydb_file(path: &Path) -> Result<KeyDbScan, KeyDbUpdateError> {
    let metadata = fs::metadata(path).map_err(|error| {
        KeyDbUpdateError::Io(format!("读取 {} 元数据失败：{error}", path.display()))
    })?;
    if !metadata.is_file() {
        return Err(KeyDbUpdateError::Io(format!(
            "{} 不是普通文件",
            path.display()
        )));
    }
    let file = File::open(path)
        .map_err(|error| KeyDbUpdateError::Io(format!("打开 {} 失败：{error}", path.display())))?;
    scan_keydb_reader(file)
}

/// [`scan_keydb_file`] 的流式实现（便于单测直接喂内存字节）。
fn scan_keydb_reader<R: Read>(reader: R) -> Result<KeyDbScan, KeyDbUpdateError> {
    let mut reader = io::BufReader::with_capacity(64 * 1024, reader);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut pending: Vec<u8> = Vec::with_capacity(MAX_LINE_PREFIX_BYTES);
    let mut entry_lines = 0usize;
    let mut global_key_lines = 0usize;
    let mut change_date: Option<String> = None;
    let mut first_line = true;
    let mut total = 0u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| KeyDbUpdateError::Io(format!("读取 KEYDB 失败：{error}")))?;
        if read == 0 {
            break;
        }
        let data = &buffer[..read];
        hasher.update(data);
        total = total.saturating_add(read as u64);
        if data.contains(&0) {
            return Err(KeyDbUpdateError::InvalidText(
                "内容含 NUL 字节（不是文本 KEYDB）".to_string(),
            ));
        }
        for &byte in data {
            if byte == b'\n' {
                process_keydb_line(
                    &pending,
                    &mut first_line,
                    &mut entry_lines,
                    &mut global_key_lines,
                    &mut change_date,
                )?;
                pending.clear();
            } else if pending.len() < MAX_LINE_PREFIX_BYTES {
                pending.push(byte);
            }
        }
    }
    if !pending.is_empty() {
        process_keydb_line(
            &pending,
            &mut first_line,
            &mut entry_lines,
            &mut global_key_lines,
            &mut change_date,
        )?;
    }
    let digest = hasher.finalize();
    Ok(KeyDbScan {
        bytes: total,
        sha256: to_hex(&digest[..]),
        key_lines: entry_lines + global_key_lines,
        entry_lines,
        global_key_lines,
        change_date,
    })
}

/// 单行分类（只看行首结构；标题/注释内容不参与判定）。
fn process_keydb_line(
    raw: &[u8],
    first_line: &mut bool,
    entry_lines: &mut usize,
    global_key_lines: &mut usize,
    change_date: &mut Option<String>,
) -> Result<(), KeyDbUpdateError> {
    let mut line = raw;
    if *first_line {
        *first_line = false;
        // UTF-8 BOM 可能出现在首行（FindVUK 输出）；剥掉后再判 HTML/条目。
        if let Some(rest) = line.strip_prefix("\u{feff}".as_bytes()) {
            line = rest;
        }
        let trimmed = trim_ascii(line);
        if trimmed.first() == Some(&b'<') {
            return Err(KeyDbUpdateError::InvalidText(
                "内容以 '<' 开头：疑似 HTML 页面而不是 KEYDB 文本".to_string(),
            ));
        }
    }
    if change_date.is_none()
        && let Some(value) = extract_fvdb_change_date(line)
    {
        *change_date = Some(value);
    }
    let line = trim_ascii(line);
    if line.is_empty() || line[0] == b'#' || line[0] == b';' {
        return Ok(());
    }
    match classify_keydb_line(line) {
        KeyDbLineKind::Entry => *entry_lines += 1,
        KeyDbLineKind::GlobalKey => *global_key_lines += 1,
        KeyDbLineKind::Other => {}
    }
    Ok(())
}

/// KEYDB 行分类（只看结构，不校验标题文本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyDbLineKind {
    /// `0x<40hex> = 标题`（disc ID 条目行）。
    Entry,
    /// `| DK |` / `| PK |` / `| HC |` / `| M 0x… |` 等全局密钥行。
    GlobalKey,
    /// 注释/空行/无法识别的行（不计数，但不视为错误）。
    Other,
}

fn classify_keydb_line(line: &[u8]) -> KeyDbLineKind {
    if is_disc_entry_line(line) {
        return KeyDbLineKind::Entry;
    }
    if is_global_key_line(line) {
        return KeyDbLineKind::GlobalKey;
    }
    KeyDbLineKind::Other
}

/// disc ID 条目行：`0x` + 40 位十六进制 + 空白/`=` 分隔（libaacs v2：`0x<40hex> = 标题`）。
fn is_disc_entry_line(line: &[u8]) -> bool {
    if line.len() < 42 || line[0] != b'0' || !(line[1] == b'x' || line[1] == b'X') {
        return false;
    }
    if !line[2..42].iter().all(u8::is_ascii_hexdigit) {
        return false;
    }
    match line.get(42) {
        None => false,
        // 第 43 字节仍是 hex → disc ID 超长（非法条目）；只接受空白/`=`。
        Some(byte) => !byte.is_ascii_hexdigit() && (byte.is_ascii_whitespace() || *byte == b'='),
    }
}

/// 全局密钥行：`|` + 已知 tag（DK/PK/HC/M/I/V/U/D/B/P/T）+ 至少 32 位 hex 密钥值。
fn is_global_key_line(line: &[u8]) -> bool {
    if line.first() != Some(&b'|') {
        return false;
    }
    let rest = trim_start_ascii(&line[1..]);
    let tag_len = rest
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if tag_len == 0 || tag_len > 2 {
        return false;
    }
    const KNOWN_TAGS: [&[u8]; 11] = [
        b"DK", b"PK", b"HC", b"M", b"I", b"V", b"U", b"D", b"B", b"P", b"T",
    ];
    let tag = &rest[..tag_len];
    if !KNOWN_TAGS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(tag))
    {
        return false;
    }
    contains_hex_token(line, 32)
}

/// 行内是否存在 `0x` + 至少 `min_hex_digits` 位十六进制（密钥值长度门禁）。
fn contains_hex_token(line: &[u8], min_hex_digits: usize) -> bool {
    let mut index = 0usize;
    while index + 2 <= line.len() {
        if line[index] == b'0' && (line[index + 1] == b'x' || line[index + 1] == b'X') {
            let start = index + 2;
            let mut end = start;
            while end < line.len() && line[end].is_ascii_hexdigit() {
                end += 1;
            }
            if end - start >= min_hex_digits {
                return true;
            }
            index = end.max(start);
        } else {
            index += 1;
        }
    }
    false
}

/// 提取行内 `FVDB_ChangeDate[:=] 值`（社区库版本戳；容忍 `_ISO` 变体/注释前缀）。
fn extract_fvdb_change_date(line: &[u8]) -> Option<String> {
    const MARKER: &[u8] = b"FVDB_ChangeDate";
    let start = find_ascii_case_insensitive(line, MARKER)?;
    let rest = &line[start + MARKER.len()..];
    let rest = rest.strip_prefix(b"_ISO").unwrap_or(rest);
    let separator = rest
        .iter()
        .position(|byte| *byte == b':' || *byte == b'=')?;
    let value = trim_ascii(&rest[separator + 1..]);
    let text: String = value
        .iter()
        .take(40)
        .map(|byte| {
            if byte.is_ascii_graphic() {
                *byte as char
            } else {
                ' '
            }
        })
        .collect();
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = bytes {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn trim_start_ascii(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// 备份现有 KEYDB（存在时）：同目录临时文件 → rename 为 `KEYDB.cfg.bak`。
///
/// 返回是否真的备份（目标不存在 → `false`，不算错误）。
fn backup_existing_keydb(target: &Path, backup: &Path) -> Result<bool, KeyDbUpdateError> {
    let metadata = match fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(KeyDbUpdateError::BackupFailed(format!(
                "读取现有 KEYDB 元数据失败（{}）：{error}",
                target.display()
            )));
        }
    };
    if !metadata.is_file() {
        return Err(KeyDbUpdateError::BackupFailed(format!(
            "现有路径不是普通文件，拒绝覆盖：{}",
            target.display()
        )));
    }
    let parent = backup.parent().ok_or_else(|| {
        KeyDbUpdateError::BackupFailed(format!("备份路径没有父目录：{}", backup.display()))
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        KeyDbUpdateError::BackupFailed(format!("创建备份目录失败（{}）：{error}", parent.display()))
    })?;
    let temp = sibling_temp_path(backup, "bak");
    fs::copy(target, &temp).map_err(|error| {
        KeyDbUpdateError::BackupFailed(format!("写备份临时文件失败（{}）：{error}", temp.display()))
    })?;
    if let Err(error) = flush_file(&temp) {
        let _ = fs::remove_file(&temp);
        return Err(KeyDbUpdateError::BackupFailed(format!(
            "备份临时文件落盘失败：{error}"
        )));
    }
    if let Err(error) = fs::rename(&temp, backup) {
        let _ = fs::remove_file(&temp);
        return Err(KeyDbUpdateError::BackupFailed(format!(
            "备份替换失败（{} → {}）：{error}",
            temp.display(),
            backup.display()
        )));
    }
    Ok(true)
}

/// 原子写入：同目录临时文件（复制 + `sync_all`）→ rename 覆盖目标。
///
/// 失败时删除临时文件并返回错误：**目标文件保持原样**（要么旧文件，要么新文件，不会半新半旧）。
fn write_keydb_atomically(source: &Path, target: &Path) -> Result<(), KeyDbUpdateError> {
    let parent = target.parent().ok_or_else(|| {
        KeyDbUpdateError::WriteFailed(format!("目标路径没有父目录：{}", target.display()))
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        KeyDbUpdateError::WriteFailed(format!(
            "创建 aacs 目录失败（{}）：{error}",
            parent.display()
        ))
    })?;
    let temp = sibling_temp_path(target, "new");
    fs::copy(source, &temp).map_err(|error| {
        KeyDbUpdateError::WriteFailed(format!("写目标临时文件失败（{}）：{error}", temp.display()))
    })?;
    if let Err(error) = flush_file(&temp) {
        let _ = fs::remove_file(&temp);
        return Err(KeyDbUpdateError::WriteFailed(format!(
            "目标临时文件落盘失败：{error}"
        )));
    }
    if let Err(error) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(KeyDbUpdateError::WriteFailed(format!(
            "原子替换 KEYDB 失败（{} → {}）：{error}",
            temp.display(),
            target.display()
        )));
    }
    Ok(())
}

/// 同目录临时文件名：`.<name>.<label>-<pid-seq>`（`rename` 与目标同卷，保证原子性）。
fn sibling_temp_path(target: &Path, label: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| FILE_NAME.to_string());
    parent.join(format!(
        ".{file_name}.{label}-{}",
        manifest::unique_suffix()
    ))
}

/// `FlushFileBuffers`（Windows 上只读句柄无法 sync，必须用写句柄打开）。
fn flush_file(path: &Path) -> io::Result<()> {
    let file = fs::OpenOptions::new().write(true).open(path)?;
    file.sync_all()
}

/// Howard Hinnant 的 `civil_from_days`（把 Unix 天数转公历；1970-01-01 = 0）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if month <= 2 { year + 1 } else { year }, month, day)
}

// ─── R93：KEYDB / DriveOffsets 自动更新框架（设置/状态/调度 + 偏移表 provider）──
//
// 设计（任务书 R93 B/C）：
// - **R106 起默认开启**（KEYDB/DriveOffsets = `auto`，每 7 天；用户可关闭）；
//   仅当对应组件非 off 且到间隔时才联网；可选「仅提醒」/「自动安装」；
// - 间隔：启动后检查 + 每 24h/7d（`interval_secs` 只接受 1h..=7d，UI 给 24h/7d 两档）；
// - 设置 + 最近检查/成功/失败状态持久化到 `%LOCALAPPDATA%\Blushift\auto-update.json`
//   （原子写；损坏回退默认值并保留错误文本，不阻塞页面）；
// - DriveOffsets provider：GET AccurateRip 公开表格 → 解析/校验（cd::offsets）→
//   保留原始 HTML 快照/hash/日期 → 原子替换 + `.bak`（失败保留旧表）；
// - KEYDB provider：**复用 R74 已有 `update_keydb_with`**（fvonline zip 语义门禁/
//   备份/原子替换），只加调度与状态，不重写下载逻辑；
//   ⚠ R88（下载重试/断点续传）合入后：只需把下面的唯一调用点
//   [`run_keydb_auto_update`] 换成 R88 的 retry-aware 入口（函数名/签名以 R88 为准），
//   本框架不改；
// - 任何失败都不影响抓轨/播放：只记录状态并保留旧表/旧 KEYDB；
// - 单测全部离线：Mock fetcher + `ProbeEnv::for_test` + `TempDir`，不联网/不碰用户目录。

/// 自动更新设置/状态文件名（位于 `%LOCALAPPDATA%\Blushift\`）。
pub const AUTO_UPDATE_STORE_FILE_NAME: &str = "auto-update.json";
/// 设置/状态 schema（不兼容变更时递增）。
pub const AUTO_UPDATE_SCHEMA: u32 = 1;
/// 24 小时间隔（UI 默认）。
pub const AUTO_UPDATE_INTERVAL_24H_SECS: u64 = 24 * 60 * 60;
/// 7 天间隔（UI 可选）。
pub const AUTO_UPDATE_INTERVAL_7D_SECS: u64 = 7 * 24 * 60 * 60;
/// 允许的最小检查间隔（防前端抖动/误触发；1 小时）。
pub const AUTO_UPDATE_MIN_INTERVAL_SECS: u64 = 60 * 60;
/// 允许的最大检查间隔（30 天；超过按 7 天钳制）。
pub const AUTO_UPDATE_MAX_INTERVAL_SECS: u64 = 30 * 24 * 60 * 60;
/// 组件 id：KEYDB。
pub const AUTO_UPDATE_KEYDB: &str = "keydb";
/// 组件 id：DriveOffsets。
pub const AUTO_UPDATE_DRIVE_OFFSETS: &str = "driveOffsets";
/// 自动更新管理的组件 id（顺序即 UI 顺序）。
pub const AUTO_UPDATE_COMPONENTS: [&str; 2] = [AUTO_UPDATE_KEYDB, AUTO_UPDATE_DRIVE_OFFSETS];
/// DriveOffsets 原始 HTML 快照目录名（位于 `<Blushift>\data\` 下）。
pub const OFFSETS_SNAPSHOT_DIR_NAME: &str = "drive-offsets";
/// 保留的原始 HTML 快照数量上限（超出删最旧，避免无限增长）。
pub const MAX_OFFSETS_SNAPSHOTS: usize = 5;
/// 公开 HTML 响应体上限（真实页面约 1.7 MiB；防恶意/异常大响应）。
pub const MAX_OFFSETS_HTML_BYTES: u64 = 8 * 1024 * 1024;
/// 公开 HTML 响应体下限（真实页面约 1.7 MiB；防代理错误页/截断）。
pub const MIN_OFFSETS_HTML_BYTES: u64 = 64 * 1024;
/// 官方 `DriveOffsets.bin` 直链（R96 实测：200 / 339,204 B / 带 ETag / Last-Modified）。
///
/// **自动更新主路径**：条件 GET（`If-None-Match`/`If-Modified-Since`）→ 304 跳过、
/// 200 校验后原子替换；HTML 公开表格解析仅作后备。
pub const DEFAULT_OFFSETS_BIN_URL: &str =
    "https://www.accuraterip.com/accuraterip/DriveOffsets.bin";
/// 官方 bin 直链的本地「有效」TTL：10 天（真实更新频率远低于此；仍每次条件 GET）。
pub const OFFSETS_BIN_TTL_SECS: u64 = 10 * 24 * 60 * 60;
/// 官方 bin 响应体上限（真实 339,204 B；防恶意/异常大响应）。
pub const MAX_OFFSETS_BIN_BYTES: u64 = 8 * 1024 * 1024;
/// 官方 bin 响应体下限（真实 339,204 B；防代理错误页/截断）。
pub const MIN_OFFSETS_BIN_BYTES: u64 = 16 * 1024;
/// 导入官方 bin 的大小上限（真实 339,204 B；防拿错大文件）。
pub const MAX_OFFSETS_IMPORT_BYTES: u64 = 8 * 1024 * 1024;

/// 自动更新模式（R106 起默认 `Auto`；用户可在 UI 关闭）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AutoUpdateMode {
    /// 关闭（不联网、不提醒；用户显式选择后持久化保留）。
    Off,
    /// 仅提醒：按间隔检查数据源并记录「有可用更新」，**不自动安装**。
    Notify,
    /// 自动安装：校验通过后原子替换（失败保留旧数据），可回滚。
    #[default]
    Auto,
}

impl AutoUpdateMode {
    /// 稳定字符串（DTO 用）。
    pub fn as_str(self) -> &'static str {
        match self {
            AutoUpdateMode::Off => "off",
            AutoUpdateMode::Notify => "notify",
            AutoUpdateMode::Auto => "auto",
        }
    }

    /// 是否启用（非 off）。
    pub fn is_enabled(self) -> bool {
        self != AutoUpdateMode::Off
    }
}

/// 自动更新设置（持久化）。
///
/// R106：默认 **开启**（KEYDB/DriveOffsets 均为 `Auto`，每 7 天检查一次）；
/// 旧 store 里的显式 `off` 会原样保留，不强制迁移。KEYDB 体积大（约 22 MiB），
/// 7 天间隔是刻意选择；DriveOffsets 有 10 天 TTL/条件 GET，7 天同样合理。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoUpdateSettings {
    /// schema 版本。
    pub schema: u32,
    /// KEYDB 更新模式（默认 `auto`）。
    pub keydb: AutoUpdateMode,
    /// DriveOffsets 更新模式（默认 `auto`）。
    pub drive_offsets: AutoUpdateMode,
    /// 检查间隔（秒；默认 7 天；UI 可选 24h/7d）。
    pub interval_secs: u64,
    /// 自定义 DriveOffsets HTTPS 镜像（`None` = 官方公开表格 URL）。
    pub drive_offsets_mirror: Option<String>,
    /// R106：KEYDB 更新/导入/自动更新后，是否兜底同步到 `%USERPROFILE%\.MakeMKV\KEYDB.cfg`
    /// （默认 **true**；`false` 时只写 aacs 标准路径）。
    pub keydb_sync_make_mkv: bool,
    /// 最近修改时间（UTC ISO-8601）。
    pub updated_at: Option<String>,
}

impl Default for AutoUpdateSettings {
    fn default() -> Self {
        Self {
            schema: AUTO_UPDATE_SCHEMA,
            keydb: AutoUpdateMode::Auto,
            drive_offsets: AutoUpdateMode::Auto,
            interval_secs: AUTO_UPDATE_INTERVAL_7D_SECS,
            drive_offsets_mirror: None,
            keydb_sync_make_mkv: true,
            updated_at: None,
        }
    }
}

/// 自动更新设置/校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoUpdateSettingsError {
    /// 检查间隔非法（1h..=30d）。
    InvalidInterval(u64),
    /// 自定义镜像 URL 非法（必须 HTTPS、无凭证/片段）。
    InvalidMirror(String),
    /// 本地 IO 失败。
    Io(String),
    /// JSON 序列化失败。
    Json(String),
}

impl AutoUpdateSettingsError {
    /// 稳定错误码（前端可复制）。
    pub fn code(&self) -> &'static str {
        match self {
            AutoUpdateSettingsError::InvalidInterval(_) => "AUTO_UPDATE_INVALID_INTERVAL",
            AutoUpdateSettingsError::InvalidMirror(_) => "AUTO_UPDATE_INVALID_MIRROR",
            AutoUpdateSettingsError::Io(_) => "AUTO_UPDATE_IO",
            AutoUpdateSettingsError::Json(_) => "AUTO_UPDATE_JSON",
        }
    }
}

impl std::fmt::Display for AutoUpdateSettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInterval(seconds) => write!(
                formatter,
                "自动更新间隔 {seconds} 秒非法：只接受 {AUTO_UPDATE_MIN_INTERVAL_SECS}..=\
                 {AUTO_UPDATE_MAX_INTERVAL_SECS} 秒（UI 建议 24 小时或 7 天）"
            ),
            Self::InvalidMirror(reason) => write!(
                formatter,
                "自定义 DriveOffsets 镜像 URL 非法：{reason}；只接受 HTTPS 地址"
            ),
            Self::Io(message) => write!(formatter, "自动更新设置读写失败：{message}"),
            Self::Json(message) => write!(formatter, "自动更新设置序列化失败：{message}"),
        }
    }
}

impl std::error::Error for AutoUpdateSettingsError {}

/// 校验自定义 DriveOffsets 镜像 URL：只允许 HTTPS，拒绝凭证/片段/控制字符/超长。
///
/// 默认数据源固定 [`crate::cd::offsets::DEFAULT_OFFSETS_URL`]；自定义镜像必须是
/// HTTPS（明文 HTTP 可被中间人替换偏移表）。响应内容仍要通过 HTML 解析 +
/// 4 条表门禁，URL 白名单不是唯一防线。
pub fn validate_offsets_mirror_url(url: &str) -> Result<(), AutoUpdateSettingsError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "URL 为空".to_string(),
        ));
    }
    if trimmed.len() > 2048 {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "URL 超过 2048 字符".to_string(),
        ));
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "URL 含空白/控制字符".to_string(),
        ));
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "必须使用 https://（拒绝明文 HTTP）".to_string(),
        ));
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "缺少主机名".to_string(),
        ));
    }
    if host.contains('@') {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "不允许 URL 内嵌凭证（user:pass@）".to_string(),
        ));
    }
    if trimmed.contains('#') {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "不允许 URL 片段（#...）".to_string(),
        ));
    }
    if host.starts_with('.') || host.ends_with('.') || !host.contains('.') {
        return Err(AutoUpdateSettingsError::InvalidMirror(
            "主机名不合法".to_string(),
        ));
    }
    Ok(())
}

impl AutoUpdateSettings {
    /// 校验并规范化（间隔钳制到允许范围；镜像空串视为 `None`）。
    pub fn validated(mut self) -> Result<Self, AutoUpdateSettingsError> {
        if self.interval_secs < AUTO_UPDATE_MIN_INTERVAL_SECS
            || self.interval_secs > AUTO_UPDATE_MAX_INTERVAL_SECS
        {
            return Err(AutoUpdateSettingsError::InvalidInterval(self.interval_secs));
        }
        let mirror = self
            .drive_offsets_mirror
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string);
        if let Some(url) = &mirror {
            validate_offsets_mirror_url(url)?;
        }
        self.drive_offsets_mirror = mirror;
        self.schema = AUTO_UPDATE_SCHEMA;
        Ok(self)
    }

    /// 实际生效的 DriveOffsets 数据源 URL。
    pub fn offsets_source_url(&self) -> String {
        self.drive_offsets_mirror
            .clone()
            .unwrap_or_else(|| crate::cd::offsets::DEFAULT_OFFSETS_URL.to_string())
    }
}

/// 单组件自动更新状态（持久化 + 状态页展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoUpdateComponentState {
    /// 最近一次检查/尝试时间（UTC ISO-8601）。
    pub last_checked_at: Option<String>,
    /// 最近一次检查/尝试时间（Unix 秒；调度用）。
    pub last_checked_unix: Option<u64>,
    /// 最近一次成功时间（UTC ISO-8601）。
    pub last_success_at: Option<String>,
    /// 最近一次成功时间（Unix 秒）。
    pub last_success_unix: Option<u64>,
    /// 最近一次操作（`check` / `update` / `import` / `rollback`）。
    pub last_action: Option<String>,
    /// 最近一次失败原因（可复制；成功时保留上次错误直至下次成功）。
    pub last_error: Option<String>,
    /// 最近一次失败稳定错误码。
    pub last_error_code: Option<String>,
    /// 数据来源（`community` / `accurateripPublicTable` / `officialBinImport`）。
    pub source: Option<String>,
    /// 版本/快照标记（KEYDB change date / 偏移表快照日期）。
    pub version: Option<String>,
    /// 记录数（偏移表）或密钥行数（KEYDB）。
    pub records: Option<usize>,
    /// 偏移表快照日期。
    pub snapshot_date: Option<String>,
    /// 安装文件 SHA-256（本地指纹，不是上游固定哈希）。
    pub sha256: Option<String>,
    /// 原始 HTML 快照路径（DriveOffsets notify/auto 均保留）。
    pub html_snapshot: Option<String>,
    /// 官方 bin 直链条件 GET 的 `ETag`（下次 `If-None-Match`）。
    pub etag: Option<String>,
    /// 官方 bin 直链条件 GET 的 `Last-Modified`（下次 `If-Modified-Since`）。
    pub last_modified: Option<String>,
    /// 数据源 URL（bin 直链或 HTML 后备）。
    pub source_url: Option<String>,
    /// HTTP 304：服务端表示未修改（未重复下载/未安装）。
    pub not_modified: bool,
    /// 远程资源最后修改时间（Last-Modified 原文/解析日期）。
    pub remote_modified: Option<String>,
    /// 备份路径（下次可回滚）。
    pub backup_path: Option<String>,
    /// 安装/管理路径。
    pub installed_path: Option<String>,
    /// R106：最近一次更新的 `.MakeMKV` 兜底同步状态（`synced` / `skipped` / `failed` / `unavailable`）。
    pub makemkv_sync_status: Option<String>,
    /// R106：`.MakeMKV` 同步目标路径。
    pub makemkv_sync_path: Option<String>,
    /// R106：`.MakeMKV` 同步失败原因（可复制；不含文件内容）。
    pub makemkv_sync_error: Option<String>,
    /// 是否有可用更新但尚未安装（仅提醒模式）。
    pub update_available: bool,
    /// 状态说明（中文，可直接展示）。
    pub message: Option<String>,
}

/// 自动更新持久化状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoUpdateState {
    /// KEYDB 状态。
    pub keydb: AutoUpdateComponentState,
    /// DriveOffsets 状态。
    pub drive_offsets: AutoUpdateComponentState,
}

/// 持久化文件（设置 + 状态同文件，原子写）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoUpdateStore {
    /// schema 版本。
    pub schema: u32,
    /// 设置。
    pub settings: AutoUpdateSettings,
    /// 状态。
    pub state: AutoUpdateState,
    /// 最近保存时间（UTC ISO-8601）。
    pub updated_at: Option<String>,
}

impl Default for AutoUpdateStore {
    fn default() -> Self {
        Self {
            schema: AUTO_UPDATE_SCHEMA,
            settings: AutoUpdateSettings::default(),
            state: AutoUpdateState::default(),
            updated_at: None,
        }
    }
}

/// 持久化文件路径：`<Blushift 根>/auto-update.json`。
pub fn auto_update_store_path(env: &ProbeEnv) -> Option<PathBuf> {
    env.blushift_root()
        .map(|root| root.join(AUTO_UPDATE_STORE_FILE_NAME))
}

/// 读取持久化文件（不存在 → 默认开启（auto/7 天）；损坏/schema 不符 → 默认 + 错误文本）。
pub fn load_auto_update_store_for(env: &ProbeEnv) -> (AutoUpdateStore, Option<String>) {
    let Some(path) = auto_update_store_path(env) else {
        return (
            AutoUpdateStore::default(),
            Some("无法确定自动更新设置路径（%LOCALAPPDATA% 缺失）".to_string()),
        );
    };
    load_auto_update_store_at(&path)
}

/// 从指定路径读取（单测注入 TempDir）。
pub fn load_auto_update_store_at(path: &Path) -> (AutoUpdateStore, Option<String>) {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (AutoUpdateStore::default(), None);
        }
        Err(error) => {
            return (
                AutoUpdateStore::default(),
                Some(format!(
                    "读取自动更新设置失败（{}）：{error}",
                    path.display()
                )),
            );
        }
    };
    match serde_json::from_slice::<AutoUpdateStore>(&bytes) {
        Ok(mut store) => {
            if store.schema != AUTO_UPDATE_SCHEMA {
                let error = format!(
                    "自动更新设置 schema={} 不受支持（期望 {AUTO_UPDATE_SCHEMA}）；已回退默认（自动安装、每 7 天）",
                    store.schema
                );
                return (AutoUpdateStore::default(), Some(error));
            }
            // 设置文件可能被手改：读取时再次校验；非法值回退默认但不丢状态。
            match store.settings.clone().validated() {
                Ok(settings) => store.settings = settings,
                Err(error) => {
                    let error_text = error.to_string();
                    store.settings = AutoUpdateSettings::default();
                    return (store, Some(error_text));
                }
            }
            (store, None)
        }
        Err(error) => (
            AutoUpdateStore::default(),
            Some(format!(
                "自动更新设置格式错误（{}）：{error}",
                path.display()
            )),
        ),
    }
}

/// 原子保存（同目录临时文件 + rename；失败清理临时文件）。
pub fn save_auto_update_store_at(
    path: &Path,
    store: &AutoUpdateStore,
) -> Result<(), AutoUpdateSettingsError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            AutoUpdateSettingsError::Io(format!("创建目录失败（{}）：{error}", parent.display()))
        })?;
    }
    let mut json = serde_json::to_string_pretty(store)
        .map_err(|error| AutoUpdateSettingsError::Json(error.to_string()))?;
    json.push('\n');
    let temp = sibling_temp_path(path, "new");
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|error| {
        AutoUpdateSettingsError::Io(format!(
            "写入自动更新设置失败（{}）：{error}",
            path.display()
        ))
    })
}

/// 保存到 env 对应路径。
pub fn save_auto_update_store_for(
    env: &ProbeEnv,
    store: &AutoUpdateStore,
) -> Result<(), AutoUpdateSettingsError> {
    let path = auto_update_store_path(env).ok_or_else(|| {
        AutoUpdateSettingsError::Io("无法确定自动更新设置路径（%LOCALAPPDATA% 缺失）".to_string())
    })?;
    save_auto_update_store_at(&path, store)
}

/// 自动更新调度计划（纯函数；单测覆盖开关/间隔/时钟回拨）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoUpdatePlan {
    /// KEYDB 是否到期检查。
    pub keydb_due: bool,
    /// DriveOffsets 是否到期检查。
    pub drive_offsets_due: bool,
    /// 当前 Unix 秒。
    pub now_unix: u64,
    /// 生效间隔（秒）。
    pub interval_secs: u64,
}

/// 是否到期：从未检查 → 是；最后尝试时间晚于当前（时钟回拨）→ 是（限流交给调用方）。
fn component_due(
    mode: AutoUpdateMode,
    last_checked_unix: Option<u64>,
    now_unix: u64,
    interval: u64,
) -> bool {
    if !mode.is_enabled() {
        return false;
    }
    match last_checked_unix {
        None => true,
        Some(last) if last > now_unix => true,
        Some(last) => now_unix.saturating_sub(last) >= interval.max(AUTO_UPDATE_MIN_INTERVAL_SECS),
    }
}

/// 计算调度计划（启动后/定时器调用；组件为 `off` 时对应 `due` 为 false）。
pub fn plan_auto_update(
    settings: &AutoUpdateSettings,
    state: &AutoUpdateState,
    now: SystemTime,
) -> AutoUpdatePlan {
    let now_unix = unix_seconds(now).unwrap_or(0);
    let interval = settings
        .interval_secs
        .clamp(AUTO_UPDATE_MIN_INTERVAL_SECS, AUTO_UPDATE_MAX_INTERVAL_SECS);
    AutoUpdatePlan {
        keydb_due: component_due(
            settings.keydb,
            state.keydb.last_checked_unix,
            now_unix,
            interval,
        ),
        drive_offsets_due: component_due(
            settings.drive_offsets,
            state.drive_offsets.last_checked_unix,
            now_unix,
            interval,
        ),
        now_unix,
        interval_secs: interval,
    }
}

/// DriveOffsets 公开表 HTTP 响应（provider 抽象，单测 Mock 零网络）。
pub struct OffsetsHtmlResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// `Content-Type`。
    pub content_type: Option<String>,
    /// `Content-Length`（缺失为 `None`）。
    pub content_length: Option<u64>,
    /// 响应体（已限长读取）。
    pub body: Vec<u8>,
}

/// 可注入的 DriveOffsets 公开表 HTTP 抽象。
pub trait OffsetsHtmlFetcher: Send + Sync {
    /// GET `url`；4xx/5xx 作为状态码返回，不映射成错误。
    fn fetch_html(&self, url: &str) -> Result<OffsetsHtmlResponse, String>;
}

/// 生产用 DriveOffsets 下载器（ureq 3 + rustls：HTTPS-only、跟随 302、连接/读超时）。
#[derive(Debug, Clone)]
pub struct UreqOffsetsHtmlFetcher {
    agent: ureq::Agent,
}

impl UreqOffsetsHtmlFetcher {
    /// 默认超时（与 KEYDB 下载共用连接/读超时常量）。
    pub fn new() -> Self {
        Self::with_timeouts(UPDATE_CONNECT_TIMEOUT, UPDATE_READ_TIMEOUT)
    }

    /// 自定义连接/单次读超时（单测只构造、不发请求）。
    pub fn with_timeouts(connect_timeout: Duration, read_timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .https_only(true)
            .user_agent(downloader::USER_AGENT)
            .timeout_connect(Some(connect_timeout))
            .timeout_per_read(Some(read_timeout))
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl Default for UreqOffsetsHtmlFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl OffsetsHtmlFetcher for UreqOffsetsHtmlFetcher {
    fn fetch_html(&self, url: &str) -> Result<OffsetsHtmlResponse, String> {
        let response = self
            .agent
            .get(url)
            .header("Accept-Encoding", "identity")
            .call()
            .map_err(|error| format!("GET {url} 失败：{error}"))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.chars().take(128).collect::<String>())
        };
        let content_type = header("content-type");
        let content_length = header("content-length").and_then(|value| value.parse::<u64>().ok());
        let (_parts, body) = response.into_parts();
        let mut reader = body.into_reader();
        let mut bytes = Vec::new();
        reader
            .by_ref()
            .take(MAX_OFFSETS_HTML_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("读取 DriveOffsets HTML 响应失败：{error}"))?;
        Ok(OffsetsHtmlResponse {
            status,
            content_type,
            content_length,
            body: bytes,
        })
    }
}

/// 官方 `DriveOffsets.bin` 直链 HTTP 响应（条件 GET）。
pub struct OffsetBinResponse {
    /// HTTP 状态码（`200` = 有正文，`304` = 未修改，其它按错误处理）。
    pub status: u16,
    /// `ETag`（下次 `If-None-Match`）。
    pub etag: Option<String>,
    /// `Last-Modified`（下次 `If-Modified-Since`）。
    pub last_modified: Option<String>,
    /// `Content-Length`（缺失为 `None`）。
    pub content_length: Option<u64>,
    /// 响应体（304 为空）。
    pub body: Vec<u8>,
}

/// 可注入的官方 bin 直链 HTTP 抽象（条件 GET；单测 Mock 零网络）。
pub trait OffsetsBinFetcher: Send + Sync {
    /// GET `url`，带可选 `If-None-Match` / `If-Modified-Since`；
    /// 302 由实现跟随，4xx/5xx 作为状态码返回（不映射成错误）。
    fn fetch_bin(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<OffsetBinResponse, String>;
}

/// 生产用官方 bin 下载器（ureq 3 + rustls：HTTPS-only、跟随 302、连接/读超时）。
#[derive(Debug, Clone)]
pub struct UreqOffsetsBinFetcher {
    agent: ureq::Agent,
}

impl UreqOffsetsBinFetcher {
    /// 默认超时。
    pub fn new() -> Self {
        Self::with_timeouts(UPDATE_CONNECT_TIMEOUT, UPDATE_READ_TIMEOUT)
    }

    /// 自定义连接/单次读超时（单测只构造、不发请求）。
    pub fn with_timeouts(connect_timeout: Duration, read_timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .https_only(true)
            .user_agent(downloader::USER_AGENT)
            .timeout_connect(Some(connect_timeout))
            .timeout_per_read(Some(read_timeout))
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl Default for UreqOffsetsBinFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl OffsetsBinFetcher for UreqOffsetsBinFetcher {
    fn fetch_bin(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<OffsetBinResponse, String> {
        let mut request = self.agent.get(url).header("Accept-Encoding", "identity");
        if let Some(etag) = etag.filter(|value| !value.is_empty()) {
            request = request.header("If-None-Match", etag);
        }
        if let Some(last_modified) = last_modified.filter(|value| !value.is_empty()) {
            request = request.header("If-Modified-Since", last_modified);
        }
        let response = request
            .call()
            .map_err(|error| format!("GET {url} 失败：{error}"))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.chars().take(256).collect::<String>())
        };
        let etag = header("etag");
        let last_modified = header("last-modified");
        let content_length = header("content-length").and_then(|value| value.parse::<u64>().ok());
        if status != 200 {
            return Ok(OffsetBinResponse {
                status,
                etag,
                last_modified,
                content_length,
                body: Vec::new(),
            });
        }
        let (_parts, body) = response.into_parts();
        let mut reader = body.into_reader();
        let mut bytes = Vec::new();
        reader
            .by_ref()
            .take(MAX_OFFSETS_BIN_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("读取 DriveOffsets.bin 响应失败：{error}"))?;
        Ok(OffsetBinResponse {
            status,
            etag,
            last_modified,
            content_length,
            body: bytes,
        })
    }
}

/// 官方 bin 字节 → 校验记录（复用 HTML 表的 4 条门禁；失败不触碰旧表）。
fn validate_bin_table_bytes(
    bytes: &[u8],
    baseline: usize,
    label: &str,
) -> Result<(crate::cd::offsets::DriveOffsetTable, usize), DriveOffsetsUpdateError> {
    use crate::cd::offsets;
    if bytes.is_empty() {
        return Err(DriveOffsetsUpdateError::InvalidBin(format!("{label} 为空")));
    }
    let table = offsets::DriveOffsetTable::parse(bytes).map_err(|error| {
        DriveOffsetsUpdateError::InvalidBin(format!("{label} 解析失败：{error}"))
    })?;
    let records: Vec<offsets::HtmlOffsetRecord> = table
        .entries()
        .map(|entry| offsets::HtmlOffsetRecord {
            name: entry.name.clone(),
            offset: entry.offset,
            submissions: entry.submissions,
            percent: 100,
        })
        .collect();
    let stats = offsets::validate_html_records(&records, baseline)
        .map_err(DriveOffsetsUpdateError::Validation)?;
    Ok((table, stats.records))
}

/// 当前已安装表的记录数（不存在/解析失败为 0；只用于状态展示）。
fn installed_offsets_records(target: &Path) -> usize {
    crate::cd::offsets::DriveOffsetTable::load(target)
        .map(|table| table.len())
        .unwrap_or(0)
}

/// 从 `Last-Modified`（RFC 7231）提取 `YYYY-MM-DD`；解析失败回退当前 UTC 日期。
fn snapshot_date_from_last_modified(last_modified: Option<&str>, now_unix: u64) -> String {
    let Some(raw) = last_modified else {
        return format_unix_date(now_unix);
    };
    // `Last-Modified: Wed, 29 Oct 2026 00:00:00 GMT` —— 只需要 「DD Mon YYYY」。
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() >= 4 {
        let day = parts[1].trim_end_matches(',');
        let month = match parts[2] {
            "Jan" => Some(1),
            "Feb" => Some(2),
            "Mar" => Some(3),
            "Apr" => Some(4),
            "May" => Some(5),
            "Jun" => Some(6),
            "Jul" => Some(7),
            "Aug" => Some(8),
            "Sep" => Some(9),
            "Oct" => Some(10),
            "Nov" => Some(11),
            "Dec" => Some(12),
            _ => None,
        };
        if let (Ok(day), Some(month), Ok(year)) =
            (day.parse::<u32>(), month, parts[3].parse::<i64>())
        {
            if (1..=12).contains(&month) && (1..=31).contains(&day) {
                return format!("{year:04}-{month:02}-{day:02}");
            }
        }
    }
    format_unix_date(now_unix)
}

/// 官方 bin 直链自动更新（**主路径**，R96）：条件 GET → 304 跳过 / 200 校验后原子替换。
///
/// - `If-None-Match` / `If-Modified-Since` 来自上次成功状态（持久化在 `auto-update.json`）；
/// - 10 天 TTL：若本次 200 内容 SHA-256 与已装表一致且上次成功在 TTL 内 → 不重写文件；
/// - 校验：字节数下限/上限、长度 % 69、记录数 ≥ 内置 90%、offset −2000..+2000、
///   submissions>0、同名键冲突；
/// - 原子替换 + `.bak`（失败保留旧表）；sidecar 记录 ETag/Last-Modified/来源 URL。
///
/// ⚠ R88（下载重试/断点续传）合入后：本文件仅 339 KiB，如需统一重试语义可复用
/// R88 的 retry wrapper；HTML 后备路径同理。当前单次 GET + 失败回退 HTML。
pub fn update_drive_offsets_bin_with(
    fetcher: &dyn OffsetsBinFetcher,
    env: &ProbeEnv,
    settings: &AutoUpdateSettings,
    options: &DriveOffsetsUpdateOptions,
) -> Result<DriveOffsetsUpdateOutcome, DriveOffsetsUpdateError> {
    use crate::cd::offsets;

    let url = options
        .bin_source_url
        .clone()
        .or_else(|| settings.drive_offsets_mirror.clone())
        .unwrap_or_else(|| DEFAULT_OFFSETS_BIN_URL.to_string());
    validate_offsets_mirror_url(&url)
        .map_err(|error| DriveOffsetsUpdateError::InvalidMirror(error.to_string()))?;
    let baseline = options
        .baseline_records
        .unwrap_or(offsets::BUNDLED_SNAPSHOT_RECORDS);
    let target = resolve_offsets_target(env, options)?;
    let now_unix = now_unix_or(options.now_unix);
    let existing_records = installed_offsets_records(&target);
    let existing_sha = fs::read(&target)
        .ok()
        .map(|bytes| offsets::sha256_hex(&bytes));

    // 条件 GET（304 → 不下载/不安装）。
    let response = fetcher
        .fetch_bin(
            &url,
            options.etag.as_deref(),
            options.last_modified.as_deref(),
        )
        .map_err(DriveOffsetsUpdateError::FetchFailed)?;
    let remote_modified = response.last_modified.clone();
    if response.status == 304 {
        let snapshot_date =
            snapshot_date_from_last_modified(response.last_modified.as_deref(), now_unix);
        return Ok(DriveOffsetsUpdateOutcome {
            path: Some(target.display().to_string()),
            records: existing_records,
            sha256: existing_sha.clone().unwrap_or_default(),
            html_sha256: None,
            html_snapshot: None,
            source_url: url,
            snapshot_date: Some(snapshot_date),
            purged_rows: 0,
            skipped_rows: 0,
            backup_path: None,
            previous_records: Some(existing_records),
            installed: false,
            dry_run: options.dry_run,
            source: "accurateripBin".to_string(),
            etag: response.etag.clone().or(options.etag.clone()),
            last_modified: response
                .last_modified
                .clone()
                .or(options.last_modified.clone()),
            remote_modified,
            not_modified: true,
            warnings: Vec::new(),
            message: "DriveOffsets.bin 未修改（HTTP 304），未重复下载/未替换本地表".to_string(),
        });
    }
    if response.status != 200 {
        return Err(DriveOffsetsUpdateError::HttpStatus(response.status));
    }
    let size = response.body.len() as u64;
    let min_bytes = options.min_bytes_override.unwrap_or(MIN_OFFSETS_BIN_BYTES);
    if size < min_bytes {
        return Err(DriveOffsetsUpdateError::HtmlTooSmall {
            size,
            min: min_bytes,
        });
    }
    if size > MAX_OFFSETS_BIN_BYTES {
        return Err(DriveOffsetsUpdateError::HtmlTooLarge {
            size,
            max: MAX_OFFSETS_BIN_BYTES,
        });
    }
    if size % offsets::RECORD_SIZE as u64 != 0 {
        return Err(DriveOffsetsUpdateError::InvalidBin(format!(
            "长度 {size} 不是 {} 字节记录的整数倍",
            offsets::RECORD_SIZE
        )));
    }
    let (_table, records) =
        validate_bin_table_bytes(&response.body, baseline, "官方 DriveOffsets.bin")?;
    let table_sha256 = offsets::sha256_hex(&response.body);
    let snapshot_date =
        snapshot_date_from_last_modified(response.last_modified.as_deref(), now_unix);

    // 内容未变（服务器没给 304 但字节一致）：TTL 内不重写文件，只更新检查时间/验证器。
    let unchanged = existing_sha.as_deref() == Some(table_sha256.as_str());
    if unchanged {
        return Ok(DriveOffsetsUpdateOutcome {
            path: Some(target.display().to_string()),
            records,
            sha256: table_sha256,
            html_sha256: None,
            html_snapshot: None,
            source_url: url,
            snapshot_date: Some(snapshot_date.clone()),
            purged_rows: 0,
            skipped_rows: 0,
            backup_path: None,
            previous_records: Some(existing_records),
            installed: false,
            dry_run: options.dry_run,
            source: "accurateripBin".to_string(),
            etag: response.etag,
            last_modified: response.last_modified,
            remote_modified,
            not_modified: true,
            warnings: Vec::new(),
            message: format!(
                "DriveOffsets.bin 内容未变化（{records} 条记录，快照 {snapshot_date}），未重复替换本地表"
            ),
        });
    }

    // 仅提醒模式：校验完成但不安装。
    if options.dry_run {
        return Ok(DriveOffsetsUpdateOutcome {
            path: None,
            records,
            sha256: table_sha256,
            html_sha256: None,
            html_snapshot: None,
            source_url: url,
            snapshot_date: Some(snapshot_date.clone()),
            purged_rows: 0,
            skipped_rows: 0,
            backup_path: None,
            previous_records: existing_sha.map(|_| existing_records),
            installed: false,
            dry_run: true,
            source: "accurateripBin".to_string(),
            etag: response.etag,
            last_modified: response.last_modified,
            remote_modified,
            not_modified: false,
            warnings: Vec::new(),
            message: format!(
                "发现官方 DriveOffsets.bin 更新（{records} 条记录，快照 {snapshot_date}），仅提醒模式未安装"
            ),
        });
    }

    // 原子替换 + sidecar。
    let installed = offsets::install_bin_atomically(&response.body, &target)
        .map_err(DriveOffsetsUpdateError::Install)?;
    let installed_at = manifest::system_time_to_iso8601(SystemTime::now());
    let meta = offsets::OffsetTableMeta {
        origin: offsets::OffsetTableOrigin::AutoSynced,
        records: installed.records,
        snapshot_date: Some(snapshot_date.clone()),
        sha256: Some(table_sha256.clone()),
        source_url: Some(url.clone()),
        html_sha256: None,
        html_snapshot: None,
        installed_at: Some(installed_at),
        backup_path: installed
            .backup_path
            .as_ref()
            .map(|path| path.display().to_string()),
        purged_rows: None,
        skipped_rows: None,
        ..offsets::OffsetTableMeta::default()
    };
    let mut warnings = Vec::new();
    if let Err(error) = offsets::write_table_meta(&target, &meta) {
        warnings.push(format!("写入偏移表 sidecar 元数据失败：{error}"));
    }
    Ok(DriveOffsetsUpdateOutcome {
        path: Some(target.display().to_string()),
        records: installed.records,
        sha256: table_sha256,
        html_sha256: None,
        html_snapshot: None,
        source_url: url,
        snapshot_date: Some(snapshot_date.clone()),
        purged_rows: 0,
        skipped_rows: 0,
        backup_path: installed.backup_path.map(|path| path.display().to_string()),
        previous_records: installed.previous_records,
        installed: true,
        dry_run: false,
        source: "accurateripBin".to_string(),
        etag: response.etag,
        last_modified: response.last_modified,
        remote_modified,
        not_modified: false,
        warnings,
        message: format!(
            "DriveOffsets 已从官方 bin 更新：{} 条记录（快照 {}），旧表{}；校验门禁通过，可回滚",
            installed.records,
            snapshot_date,
            if let Some(previous) = installed.previous_records {
                format!("（{previous} 条）已备份为 .bak")
            } else {
                "不存在，本次为首次写入".to_string()
            }
        ),
    })
}

/// DriveOffsets 更新/导入结果（命令层直接序列化给前端）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveOffsetsUpdateOutcome {
    /// 安装后的表路径（仅提醒模式为 `None`）。
    pub path: Option<String>,
    /// 表记录数。
    pub records: usize,
    /// 表 SHA-256（本地指纹）。
    pub sha256: String,
    /// 原始 HTML 快照 SHA-256。
    pub html_sha256: Option<String>,
    /// 原始 HTML 快照路径。
    pub html_snapshot: Option<String>,
    /// 数据源 URL。
    pub source_url: String,
    /// 快照日期（UTC `YYYY-MM-DD`）。
    pub snapshot_date: Option<String>,
    /// `[Purged]` 行数。
    pub purged_rows: usize,
    /// 跳过的非数据行数。
    pub skipped_rows: usize,
    /// 旧表备份路径。
    pub backup_path: Option<String>,
    /// 旧表记录数。
    pub previous_records: Option<usize>,
    /// 是否已安装（false = 仅提醒/导入校验预览）。
    pub installed: bool,
    /// 是否仅检查（未安装）。
    pub dry_run: bool,
    /// 数据来源：`accurateripPublicTable` / `accurateripBin` / `officialBinImport` / `backupRestore`。
    pub source: String,
    /// bin 直链条件 GET 的 `ETag`（下次 `If-None-Match`）。
    pub etag: Option<String>,
    /// bin 直链条件 GET 的 `Last-Modified`（下次 `If-Modified-Since`）。
    pub last_modified: Option<String>,
    /// 远程资源最后修改时间（诊断/展示）。
    pub remote_modified: Option<String>,
    /// HTTP 304：服务端表示未修改（本次未下载/未安装）。
    pub not_modified: bool,
    /// 非致命告警。
    pub warnings: Vec<String>,
    /// 中文结果说明。
    pub message: String,
}

/// DriveOffsets 更新/导入稳定错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveOffsetsUpdateError {
    /// 无法确定用户数据目录。
    EnvUnavailable,
    /// URL 非法。
    InvalidMirror(String),
    /// HTTP 传输失败。
    FetchFailed(String),
    /// HTTP 状态非 200。
    HttpStatus(u16),
    /// 响应体过小（代理错误页/截断）。
    HtmlTooSmall { size: u64, min: u64 },
    /// 响应体过大。
    HtmlTooLarge { size: u64, max: u64 },
    /// HTML 解析失败（页面结构变化/不是偏移表）。
    Parse(crate::cd::offsets::OffsetHtmlError),
    /// 表校验失败（4 条门禁）。
    Validation(crate::cd::offsets::OffsetValidationError),
    /// 原子替换/回滚失败（旧表保持原样）。
    Install(crate::cd::offsets::OffsetInstallError),
    /// bin 直链内容非法（长度不是 69 的倍数/解析失败）。
    InvalidBin(String),
    /// 导入文件非法。
    ImportInvalid { path: String, reason: String },
    /// 本地 IO 失败。
    Io(String),
}

impl DriveOffsetsUpdateError {
    /// 稳定错误码（前端可复制/对照文案）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::EnvUnavailable => "OFFSETS_ENV_UNAVAILABLE",
            Self::InvalidMirror(_) => "OFFSETS_MIRROR_INVALID",
            Self::FetchFailed(_) => "OFFSETS_FETCH_FAILED",
            Self::HttpStatus(_) => "OFFSETS_HTTP_STATUS",
            Self::HtmlTooSmall { .. } => "OFFSETS_HTML_TOO_SMALL",
            Self::HtmlTooLarge { .. } => "OFFSETS_HTML_TOO_LARGE",
            Self::Parse(_) => "OFFSETS_PARSE_FAILED",
            Self::Validation(_) => "OFFSETS_VALIDATION_FAILED",
            Self::Install(_) => "OFFSETS_INSTALL_FAILED",
            Self::InvalidBin(_) => "OFFSETS_BIN_INVALID",
            Self::ImportInvalid { .. } => "OFFSETS_IMPORT_INVALID",
            Self::Io(_) => "OFFSETS_IO",
        }
    }
}

impl std::fmt::Display for DriveOffsetsUpdateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EnvUnavailable => write!(
                formatter,
                "无法确定用户数据目录（%LOCALAPPDATA% 缺失），无法保存偏移表"
            ),
            Self::InvalidMirror(reason) => write!(formatter, "偏移表镜像 URL 非法：{reason}"),
            Self::FetchFailed(message) => write!(
                formatter,
                "下载 AccurateRip 公开偏移表失败：{message}；请检查网络/代理后重试，或改用「导入官方 DriveOffsets.bin」"
            ),
            Self::HttpStatus(status) => write!(
                formatter,
                "偏移表服务器返回 HTTP {status}（非 200）；请稍后重试或改用导入方式"
            ),
            Self::HtmlTooSmall { size, min } => write!(
                formatter,
                "偏移表响应只有 {size} 字节（下限 {min}），疑似代理错误页/截断；已拒绝替换"
            ),
            Self::HtmlTooLarge { size, max } => write!(
                formatter,
                "偏移表响应 {size} 字节超过上限 {max}，已拒绝替换"
            ),
            Self::Parse(error) => write!(formatter, "偏移表 HTML 解析失败：{error}；已保留旧表"),
            Self::Validation(error) => {
                write!(formatter, "偏移表校验失败：{error}；已保留旧表")
            }
            Self::Install(error) => write!(formatter, "偏移表落盘失败：{error}；已保留旧表"),
            Self::InvalidBin(reason) => write!(
                formatter,
                "官方 DriveOffsets.bin 内容非法：{reason}；已保留旧表"
            ),
            Self::ImportInvalid { path, reason } => {
                write!(formatter, "导入文件非法（{path}）：{reason}")
            }
            Self::Io(message) => write!(formatter, "本地 IO 失败：{message}"),
        }
    }
}

impl std::error::Error for DriveOffsetsUpdateError {}

/// DriveOffsets 更新参数（生产全为 `None`；单测注入临时路径/固定时钟）。
#[derive(Debug, Clone, Default)]
pub struct DriveOffsetsUpdateOptions {
    /// 覆盖安装目标（生产 `None` → `<Blushift>\data\DriveOffsets.bin`）。
    pub target_path: Option<PathBuf>,
    /// 覆盖 HTML 快照目录（生产 `None` → `<Blushift>\data\drive-offsets`）。
    pub snapshot_dir: Option<PathBuf>,
    /// 校验基线记录数（生产 `None` → 内置快照 4,916）。
    pub baseline_records: Option<usize>,
    /// 覆盖数据源 URL（生产 `None` → 设置里的镜像或官方 URL）。
    pub source_url: Option<String>,
    /// 固定当前 Unix 秒（单测确定性；生产 `None` → 系统时间）。
    pub now_unix: Option<u64>,
    /// 仅检查/校验，不安装（「仅提醒」模式与预览）。
    pub dry_run: bool,
    /// 上次成功检查的 Unix 秒（用于 10 天 TTL 判断；`None` = 无记录）。
    pub last_success_unix: Option<u64>,
    /// 上次 bin 直链的 `ETag`（条件 GET `If-None-Match`）。
    pub etag: Option<String>,
    /// 上次 bin 直链的 `Last-Modified`（条件 GET `If-Modified-Since`）。
    pub last_modified: Option<String>,
    /// 覆盖 bin 直链 URL（生产 `None` → [`DEFAULT_OFFSETS_BIN_URL`]）。
    pub bin_source_url: Option<String>,
    /// 覆盖 bin 响应体下限（仅测试用小 fixture；生产 `None` → [`MIN_OFFSETS_BIN_BYTES`]）。
    pub min_bytes_override: Option<u64>,
}

/// DriveOffsets 托管安装路径：`<Blushift>\data\DriveOffsets.bin`。
///
/// 该位置在 `cd::pipeline::locate_offsets_table` 的 `data_dirs()` 候选里、且优先于
/// 便携/内置快照 → 自动更新后的表会覆盖内置表生效；sidecar 记录来源。
pub fn managed_drive_offsets_path(env: &ProbeEnv) -> Option<PathBuf> {
    env.blushift_root()
        .map(|root| root.join("data").join("DriveOffsets.bin"))
}

fn resolve_offsets_target(
    env: &ProbeEnv,
    options: &DriveOffsetsUpdateOptions,
) -> Result<PathBuf, DriveOffsetsUpdateError> {
    options
        .target_path
        .clone()
        .or_else(|| managed_drive_offsets_path(env))
        .ok_or(DriveOffsetsUpdateError::EnvUnavailable)
}

fn resolve_offsets_snapshot_dir(
    env: &ProbeEnv,
    options: &DriveOffsetsUpdateOptions,
) -> Option<PathBuf> {
    options.snapshot_dir.clone().or_else(|| {
        env.blushift_root()
            .map(|root| root.join("data").join(OFFSETS_SNAPSHOT_DIR_NAME))
    })
}

/// 当前 Unix 秒（调用方未固定时）。
fn now_unix_or(options_unix: Option<u64>) -> u64 {
    options_unix
        .or_else(|| unix_seconds(SystemTime::now()))
        .unwrap_or(0)
}

/// 下载并（可选）安装 DriveOffsets 公开表。
///
/// 全流程：GET → 大小门禁 → HTML 解析 → 4 条表校验 → 保留原始 HTML 快照 →
/// 编码 69B 表 → 原子替换（`.bak` 备份）→ sidecar 元数据。任何一步失败/校验
/// 不通过都**不触碰旧表**。
pub fn update_drive_offsets_with(
    fetcher: &dyn OffsetsHtmlFetcher,
    env: &ProbeEnv,
    settings: &AutoUpdateSettings,
    options: &DriveOffsetsUpdateOptions,
) -> Result<DriveOffsetsUpdateOutcome, DriveOffsetsUpdateError> {
    use crate::cd::offsets;

    let source_url = options
        .source_url
        .clone()
        .unwrap_or_else(|| settings.offsets_source_url());
    // 官方默认 URL 与自定义镜像都必须通过 HTTPS 校验（默认 URL 固定为官方域名）。
    validate_offsets_mirror_url(&source_url)
        .map_err(|error| DriveOffsetsUpdateError::InvalidMirror(error.to_string()))?;
    let baseline = options
        .baseline_records
        .unwrap_or(offsets::BUNDLED_SNAPSHOT_RECORDS);

    // 1) 下载（大小上限由 fetcher 硬截断，这里再兜底判定）。
    let response = fetcher
        .fetch_html(&source_url)
        .map_err(DriveOffsetsUpdateError::FetchFailed)?;
    if response.status != 200 {
        return Err(DriveOffsetsUpdateError::HttpStatus(response.status));
    }
    let size = response.body.len() as u64;
    if size == 0 || size < MIN_OFFSETS_HTML_BYTES {
        return Err(DriveOffsetsUpdateError::HtmlTooSmall {
            size,
            min: MIN_OFFSETS_HTML_BYTES,
        });
    }
    if size > MAX_OFFSETS_HTML_BYTES {
        return Err(DriveOffsetsUpdateError::HtmlTooLarge {
            size,
            max: MAX_OFFSETS_HTML_BYTES,
        });
    }
    // 明确是 HTML 但内容是登录页时由解析门禁（NoDataRows）兜底；content-type 仅诊断。
    let _content_type = response.content_type;

    // 2) 解析 + 校验（失败保留旧表）。
    let html_text = offsets::decode_html_bytes(&response.body);
    let parsed =
        offsets::parse_accuraterip_html(&html_text).map_err(DriveOffsetsUpdateError::Parse)?;
    let stats = offsets::validate_html_records(&parsed.records, baseline)
        .map_err(DriveOffsetsUpdateError::Validation)?;

    // 3) 保留原始 HTML 快照（hash/日期/路径进 sidecar 与状态）。
    let now_unix = now_unix_or(options.now_unix);
    let snapshot_date = format_unix_date(now_unix);
    let html_sha256 = offsets::sha256_hex(&response.body);
    let mut warnings = Vec::new();
    let html_snapshot = match resolve_offsets_snapshot_dir(env, options) {
        Some(dir) => {
            match write_html_snapshot(&dir, &response.body, &snapshot_date, &html_sha256) {
                Ok(path) => Some(path),
                Err(error) => {
                    warnings.push(format!("保存原始 HTML 快照失败（不影响表更新）：{error}"));
                    None
                }
            }
        }
        None => None,
    };

    // 4) 编码为本地 69B 表。
    let bin_bytes = offsets::encode_records_to_bin(&parsed.records);
    let table_sha256 = offsets::sha256_hex(&bin_bytes);

    // 5) 仅提醒模式：不写盘，返回可展示信息。
    if options.dry_run {
        return Ok(DriveOffsetsUpdateOutcome {
            path: None,
            records: stats.records,
            sha256: table_sha256,
            html_sha256: Some(html_sha256),
            html_snapshot: html_snapshot.map(|path| path.display().to_string()),
            source_url,
            snapshot_date: Some(snapshot_date.clone()),
            purged_rows: parsed.purged_rows,
            skipped_rows: parsed.skipped_rows,
            backup_path: None,
            previous_records: None,
            installed: false,
            dry_run: true,
            source: "accurateripPublicTable".to_string(),
            etag: None,
            last_modified: None,
            remote_modified: None,
            not_modified: false,
            warnings,
            message: format!(
                "已获取 AccurateRip 公开偏移表（{} 条记录，快照 {}），仅提醒模式未安装",
                stats.records, snapshot_date
            ),
        });
    }

    // 6) 原子替换 + sidecar 元数据（失败保留旧表）。
    let target = resolve_offsets_target(env, options)?;
    let installed = offsets::install_bin_atomically(&bin_bytes, &target)
        .map_err(DriveOffsetsUpdateError::Install)?;
    let installed_at = manifest::system_time_to_iso8601(SystemTime::now());
    let meta = offsets::OffsetTableMeta {
        origin: offsets::OffsetTableOrigin::AutoSynced,
        records: installed.records,
        snapshot_date: Some(snapshot_date.clone()),
        sha256: Some(table_sha256.clone()),
        source_url: Some(source_url.clone()),
        html_sha256: Some(html_sha256.clone()),
        html_snapshot: html_snapshot
            .as_ref()
            .map(|path| path.display().to_string()),
        installed_at: Some(installed_at),
        backup_path: installed
            .backup_path
            .as_ref()
            .map(|path| path.display().to_string()),
        purged_rows: Some(parsed.purged_rows),
        skipped_rows: Some(parsed.skipped_rows),
        ..offsets::OffsetTableMeta::default()
    };
    if let Err(error) = offsets::write_table_meta(&target, &meta) {
        warnings.push(format!(
            "写入偏移表 sidecar 元数据失败（表已更新，来源/日期将回退路径推断）：{error}"
        ));
    }
    let backup_path = installed.backup_path.map(|path| path.display().to_string());
    Ok(DriveOffsetsUpdateOutcome {
        path: Some(target.display().to_string()),
        records: installed.records,
        sha256: table_sha256,
        html_sha256: Some(html_sha256),
        html_snapshot: html_snapshot.map(|path| path.display().to_string()),
        source_url,
        snapshot_date: Some(snapshot_date.clone()),
        purged_rows: parsed.purged_rows,
        skipped_rows: parsed.skipped_rows,
        backup_path,
        previous_records: installed.previous_records,
        installed: true,
        dry_run: false,
        source: "accurateripPublicTable".to_string(),
        etag: None,
        last_modified: None,
        remote_modified: None,
        not_modified: false,
        warnings,
        message: format!(
            "DriveOffsets 已自动更新：{} 条记录（快照 {}），旧表{}；校验门禁通过，可回滚",
            installed.records,
            snapshot_date,
            if let Some(previous) = installed.previous_records {
                format!("（{previous} 条）已备份为 .bak")
            } else {
                "不存在，本次为首次写入".to_string()
            }
        ),
    })
}

/// 导入官方 `DriveOffsets.bin`（本地文件；仍通过同一套 4 条门禁）。
///
/// 官方 bin 无百分比如段；这里把 submissions 视为权威，校验记录数 ≥ 内置 90%、
/// offset 范围、submissions>0、同名键冲突，然后原子替换 + `.bak` + sidecar。
pub fn import_drive_offsets_bin_with(
    env: &ProbeEnv,
    source: &Path,
    options: &DriveOffsetsUpdateOptions,
) -> Result<DriveOffsetsUpdateOutcome, DriveOffsetsUpdateError> {
    use crate::cd::offsets;

    let display = source.display().to_string();
    if !source.is_absolute() {
        return Err(DriveOffsetsUpdateError::ImportInvalid {
            path: display,
            reason: "必须是绝对路径".to_string(),
        });
    }
    let metadata =
        fs::metadata(source).map_err(|error| DriveOffsetsUpdateError::ImportInvalid {
            path: display.clone(),
            reason: format!("文件不可访问：{error}"),
        })?;
    if !metadata.is_file() {
        return Err(DriveOffsetsUpdateError::ImportInvalid {
            path: display.clone(),
            reason: "不是普通文件".to_string(),
        });
    }
    let size = metadata.len();
    if size > MAX_OFFSETS_IMPORT_BYTES {
        return Err(DriveOffsetsUpdateError::HtmlTooLarge {
            size,
            max: MAX_OFFSETS_IMPORT_BYTES,
        });
    }
    let bin_bytes = fs::read(source)
        .map_err(|error| DriveOffsetsUpdateError::Io(format!("读取导入文件失败：{error}")))?;
    let table = offsets::DriveOffsetTable::parse(&bin_bytes).map_err(|error| {
        DriveOffsetsUpdateError::ImportInvalid {
            path: display.clone(),
            reason: error.to_string(),
        }
    })?;
    // 把官方 bin 记录转成 HTML 记录形态（percent 无意义，填 100），复用同一套校验。
    let records: Vec<offsets::HtmlOffsetRecord> = table
        .entries()
        .map(|entry| offsets::HtmlOffsetRecord {
            name: entry.name.clone(),
            offset: entry.offset,
            submissions: entry.submissions,
            percent: 100,
        })
        .collect();
    let baseline = options
        .baseline_records
        .unwrap_or(offsets::BUNDLED_SNAPSHOT_RECORDS);
    let stats = offsets::validate_html_records(&records, baseline)
        .map_err(DriveOffsetsUpdateError::Validation)?;
    let table_sha256 = offsets::sha256_hex(&bin_bytes);
    let now_unix = now_unix_or(options.now_unix);
    let installed_at = manifest::system_time_to_iso8601(SystemTime::now());
    let snapshot_date = format_unix_date(now_unix);
    let target = resolve_offsets_target(env, options)?;
    let installed = offsets::install_bin_atomically(&bin_bytes, &target)
        .map_err(DriveOffsetsUpdateError::Install)?;
    let meta = offsets::OffsetTableMeta {
        origin: offsets::OffsetTableOrigin::Imported,
        records: installed.records,
        snapshot_date: Some(snapshot_date.clone()),
        sha256: Some(table_sha256.clone()),
        source_url: Some(format!("file://{}", source.display())),
        installed_at: Some(installed_at),
        backup_path: installed
            .backup_path
            .as_ref()
            .map(|path| path.display().to_string()),
        ..offsets::OffsetTableMeta::default()
    };
    let mut warnings = Vec::new();
    if let Err(error) = offsets::write_table_meta(&target, &meta) {
        warnings.push(format!("写入偏移表 sidecar 元数据失败：{error}"));
    }
    Ok(DriveOffsetsUpdateOutcome {
        path: Some(target.display().to_string()),
        records: stats.records,
        sha256: table_sha256,
        html_sha256: None,
        html_snapshot: None,
        source_url: format!("file://{}", source.display()),
        snapshot_date: Some(snapshot_date),
        purged_rows: 0,
        skipped_rows: 0,
        backup_path: installed.backup_path.map(|path| path.display().to_string()),
        previous_records: installed.previous_records,
        installed: true,
        dry_run: false,
        source: "officialBinImport".to_string(),
        etag: None,
        last_modified: None,
        remote_modified: None,
        not_modified: false,
        warnings,
        message: format!(
            "已导入官方 DriveOffsets.bin：{} 条记录，旧表已备份（可回滚）",
            installed.records
        ),
    })
}

/// 从 `.bak` 回滚 DriveOffsets（保留 `.bak`，可重复回滚）。
pub fn restore_drive_offsets_backup(
    env: &ProbeEnv,
    options: &DriveOffsetsUpdateOptions,
) -> Result<DriveOffsetsUpdateOutcome, DriveOffsetsUpdateError> {
    use crate::cd::offsets;
    let target = resolve_offsets_target(env, options)?;
    let restored =
        offsets::restore_backup_atomically(&target).map_err(DriveOffsetsUpdateError::Install)?;
    // 回滚后删除 sidecar（旧 sidecar 描述的是被替换的新表；回滚来源未知，
    // 让运行时按路径推断，避免陈旧来源/日期污染结果）。
    let _ = fs::remove_file(offsets::table_meta_path(&target));
    Ok(DriveOffsetsUpdateOutcome {
        path: Some(target.display().to_string()),
        records: restored.records,
        sha256: restored.sha256,
        html_sha256: None,
        html_snapshot: None,
        source_url: "file://.bak".to_string(),
        snapshot_date: None,
        purged_rows: 0,
        skipped_rows: 0,
        backup_path: restored.backup_path.map(|path| path.display().to_string()),
        previous_records: restored.previous_records,
        installed: true,
        dry_run: false,
        source: "backupRestore".to_string(),
        etag: None,
        last_modified: None,
        remote_modified: None,
        not_modified: false,
        warnings: Vec::new(),
        message: format!(
            "已从备份回滚 DriveOffsets：{} 条记录（备份保留，可再次回滚）",
            restored.records
        ),
    })
}

/// 写原始 HTML 快照并清理超出保留数量的旧快照（失败不阻断更新）。
fn write_html_snapshot(
    directory: &Path,
    body: &[u8],
    snapshot_date: &str,
    sha256: &str,
) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let short = &sha256[..16.min(sha256.len())];
    let path = directory.join(format!("driveoffsets-{snapshot_date}-{short}.htm"));
    fs::write(&path, body)?;
    // 只保留最近 MAX_OFFSETS_SNAPSHOTS 个快照（按文件名日期+hash 排序，删除最旧）。
    let mut snapshots: Vec<PathBuf> = fs::read_dir(directory)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("htm"))
        })
        .collect();
    snapshots.sort();
    while snapshots.len() > MAX_OFFSETS_SNAPSHOTS {
        let oldest = snapshots.remove(0);
        let _ = fs::remove_file(oldest);
    }
    Ok(path)
}

/// KEYDB 更新可用性（「仅提醒」模式：只看响应头，不下载 22 MiB 正文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDbUpdateAvailability {
    /// HTTP 状态码。
    pub status: u16,
    /// 声明的内容长度。
    pub content_length: Option<u64>,
    /// 社区库版本戳（`FVDB_ChangeDate`）。
    pub change_date: Option<String>,
    /// 数据来源（恒 `community`）。
    pub source: String,
    /// 说明。
    pub message: String,
}

/// 探测 KEYDB 社区库是否有更新（只读响应头；不读正文/不写文件）。
///
/// R88 集成：`KeyDbFetcher::fetch` 现在带 `Option<ByteRange>`（断点续传）；提醒模式只需
/// 一次 HEAD-like GET（`range=None`），不进入 R88 的有界重试/续传循环——网络失败由调度器
/// 记录 `last_error`，下次间隔再试即可。
pub fn check_keydb_update_availability(
    fetcher: &dyn KeyDbFetcher,
) -> Result<KeyDbUpdateAvailability, KeyDbUpdateError> {
    let response =
        fetcher
            .fetch(UPDATE_URL, None)
            .map_err(|message| KeyDbUpdateError::FetchFailed {
                message,
                attempts: 1,
            })?;
    if response.status != 200 {
        return Err(KeyDbUpdateError::HttpStatus {
            status: response.status,
            attempts: 1,
        });
    }
    if downloader::is_html_content_type(response.content_type.as_deref()) {
        return Err(KeyDbUpdateError::HtmlResponse);
    }
    if let Some(declared) = response.content_length {
        if declared > MAX_DOWNLOAD_BYTES {
            return Err(KeyDbUpdateError::DownloadTooLarge {
                size: declared,
                max: MAX_DOWNLOAD_BYTES,
            });
        }
        if declared < MIN_DOWNLOAD_BYTES {
            return Err(KeyDbUpdateError::DownloadTooSmall {
                size: declared,
                min: MIN_DOWNLOAD_BYTES,
            });
        }
    }
    Ok(KeyDbUpdateAvailability {
        status: response.status,
        content_length: response.content_length,
        change_date: response.change_date,
        source: UPDATE_SOURCE.to_string(),
        message: "社区库响应正常（仅提醒模式未下载/未安装）".to_string(),
    })
}

/// 单组件一次自动更新的结果（命令层拼成 summary）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoUpdateComponentResult {
    /// 组件 id（`keydb` / `driveOffsets`）。
    pub component: String,
    /// 动作：`updated` / `available` / `failed`。
    pub action: String,
    /// 中文说明。
    pub message: String,
    /// 稳定错误码（失败时）。
    pub error_code: Option<String>,
    /// 是否实际安装/写入。
    pub installed: bool,
    /// 记录数/密钥行数。
    pub records: Option<usize>,
    /// 版本/快照标记。
    pub version: Option<String>,
    /// 安装/管理路径。
    pub path: Option<String>,
    /// 备份路径。
    pub backup_path: Option<String>,
    /// R106：`.MakeMKV` 兜底同步状态（`synced`/`skipped`/`failed`/`unavailable`；仅 KEYDB）。
    #[serde(default)]
    pub makemkv_sync_status: Option<String>,
    /// R106：`.MakeMKV` 同步失败原因（可复制 warning；aacs 成功仍算更新成功）。
    #[serde(default)]
    pub makemkv_sync_error: Option<String>,
}

/// 一次「到期检查」的汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AutoUpdateRunSummary {
    /// 各组件结果（仅包含到期/强制检查的组件）。
    pub results: Vec<AutoUpdateComponentResult>,
    /// 检查时间（UTC ISO-8601）。
    pub checked_at: Option<String>,
    /// 设置读取/保存错误（不阻塞）。
    pub store_error: Option<String>,
    /// 汇总说明。
    pub message: String,
}

/// KEYDB 自动更新（**唯一 R88 集成点**）：
/// R88 合入前调用现有 [`update_keydb_with`]（fvonline zip 语义门禁/备份/原子替换）；
/// R88 合入后改调其 retry-aware 入口（保留本函数签名/状态记录逻辑即可）。
fn run_keydb_auto_update(
    fetcher: &dyn KeyDbFetcher,
    env: &ProbeEnv,
    options: &KeyDbUpdateOptions,
) -> Result<KeyDbUpdateOutcome, KeyDbUpdateError> {
    update_keydb_with(fetcher, env, options)
}

/// 记录一次 KEYDB 自动更新结果（成功/失败状态入 store，失败保留旧 KEYDB）。
fn apply_keydb_result(
    state: &mut AutoUpdateComponentState,
    result: Result<KeyDbUpdateOutcome, KeyDbUpdateError>,
    now: SystemTime,
) -> AutoUpdateComponentResult {
    let iso = manifest::system_time_to_iso8601(now);
    let now_unix = unix_seconds(now).unwrap_or(0);
    state.last_checked_at = Some(iso.clone());
    state.last_checked_unix = Some(now_unix);
    match result {
        Ok(outcome) => {
            state.last_success_at = Some(iso);
            state.last_success_unix = Some(now_unix);
            state.last_action = Some("update".to_string());
            state.last_error = None;
            state.last_error_code = None;
            state.source = Some(outcome.source.clone());
            state.version = outcome.change_date.clone();
            state.records = Some(outcome.key_lines);
            state.sha256 = Some(outcome.sha256.clone());
            state.backup_path = outcome.backup_path.clone();
            state.installed_path = Some(outcome.path.clone());
            // R106：`.MakeMKV` 兜底同步状态（失败只是 warning，不影响本次「更新成功」）。
            state.makemkv_sync_status = Some(outcome.makemkv.status.clone());
            state.makemkv_sync_path = outcome.makemkv.path.clone();
            state.makemkv_sync_error = outcome.makemkv.error.clone();
            state.update_available = false;
            state.message = Some(outcome.message.clone());
            AutoUpdateComponentResult {
                component: AUTO_UPDATE_KEYDB.to_string(),
                action: "updated".to_string(),
                message: outcome.message,
                error_code: None,
                installed: true,
                records: Some(outcome.key_lines),
                version: outcome.change_date,
                path: Some(outcome.path),
                backup_path: outcome.backup_path,
                makemkv_sync_status: Some(outcome.makemkv.status),
                makemkv_sync_error: outcome.makemkv.error,
            }
        }
        Err(error) => {
            let message = error.to_string();
            state.last_action = Some("update".to_string());
            state.last_error = Some(message.clone());
            state.last_error_code = Some(error.code().to_string());
            state.message = Some(message.clone());
            AutoUpdateComponentResult {
                component: AUTO_UPDATE_KEYDB.to_string(),
                action: "failed".to_string(),
                message,
                error_code: Some(error.code().to_string()),
                installed: false,
                records: None,
                version: None,
                path: None,
                backup_path: None,
                makemkv_sync_status: None,
                makemkv_sync_error: None,
            }
        }
    }
}

/// 记录一次 KEYDB「仅提醒」检查结果。
fn apply_keydb_availability(
    state: &mut AutoUpdateComponentState,
    result: Result<KeyDbUpdateAvailability, KeyDbUpdateError>,
    installed_version: Option<String>,
    now: SystemTime,
) -> AutoUpdateComponentResult {
    let iso = manifest::system_time_to_iso8601(now);
    let now_unix = unix_seconds(now).unwrap_or(0);
    state.last_checked_at = Some(iso.clone());
    state.last_checked_unix = Some(now_unix);
    state.last_action = Some("check".to_string());
    match result {
        Ok(availability) => {
            state.last_success_at = Some(iso);
            state.last_success_unix = Some(now_unix);
            state.last_error = None;
            state.last_error_code = None;
            state.source = Some(availability.source.clone());
            let changed = availability
                .change_date
                .as_deref()
                .is_some_and(|date| Some(date) != installed_version.as_deref());
            state.update_available = changed;
            state.version = availability.change_date.clone();
            let message = if changed {
                format!(
                    "发现 KEYDB 社区库有更新（版本合并标记 {}），仅提醒模式未安装；请手动点击「更新 KEYDB」",
                    availability.change_date.as_deref().unwrap_or("未知")
                )
            } else {
                "KEYDB 社区库检查完成（仅提醒模式；未发现可判定更新，未安装）".to_string()
            };
            state.message = Some(message.clone());
            AutoUpdateComponentResult {
                component: AUTO_UPDATE_KEYDB.to_string(),
                action: if changed { "available" } else { "updated" }.to_string(),
                message,
                error_code: None,
                installed: false,
                records: None,
                version: availability.change_date,
                path: None,
                backup_path: None,
                makemkv_sync_status: None,
                makemkv_sync_error: None,
            }
        }
        Err(error) => {
            let message = error.to_string();
            state.last_error = Some(message.clone());
            state.last_error_code = Some(error.code().to_string());
            state.message = Some(message.clone());
            AutoUpdateComponentResult {
                component: AUTO_UPDATE_KEYDB.to_string(),
                action: "failed".to_string(),
                message,
                error_code: Some(error.code().to_string()),
                installed: false,
                records: None,
                version: None,
                path: None,
                backup_path: None,
                makemkv_sync_status: None,
                makemkv_sync_error: None,
            }
        }
    }
}

/// 记录一次 DriveOffsets 更新/提醒结果。
fn apply_offsets_result(
    state: &mut AutoUpdateComponentState,
    result: Result<DriveOffsetsUpdateOutcome, DriveOffsetsUpdateError>,
    now: SystemTime,
) -> AutoUpdateComponentResult {
    let iso = manifest::system_time_to_iso8601(now);
    let now_unix = unix_seconds(now).unwrap_or(0);
    state.last_checked_at = Some(iso.clone());
    state.last_checked_unix = Some(now_unix);
    match result {
        Ok(outcome) => {
            state.last_success_at = Some(iso);
            state.last_success_unix = Some(now_unix);
            state.last_action =
                Some(if outcome.installed { "update" } else { "check" }.to_string());
            state.last_error = None;
            state.last_error_code = None;
            state.source = Some(outcome.source.clone());
            state.version = outcome.snapshot_date.clone();
            state.snapshot_date = outcome.snapshot_date.clone();
            state.records = Some(outcome.records);
            state.sha256 = Some(outcome.sha256.clone());
            state.html_snapshot = outcome.html_snapshot.clone();
            state.backup_path = outcome.backup_path.clone();
            state.installed_path = outcome.path.clone();
            state.etag = outcome.etag.clone();
            state.last_modified = outcome.last_modified.clone();
            state.source_url = Some(outcome.source_url.clone());
            state.remote_modified = outcome.remote_modified.clone();
            state.not_modified = outcome.not_modified;
            state.update_available = !outcome.installed && !outcome.not_modified;
            state.message = Some(outcome.message.clone());
            AutoUpdateComponentResult {
                component: AUTO_UPDATE_DRIVE_OFFSETS.to_string(),
                action: if outcome.installed {
                    "updated".to_string()
                } else if outcome.not_modified {
                    // HTTP 304 / 内容未变：检查成功但无需安装（不是「有新版本」）。
                    "checked".to_string()
                } else {
                    "available".to_string()
                },
                message: outcome.message.clone(),
                error_code: None,
                installed: outcome.installed,
                records: Some(outcome.records),
                version: outcome.snapshot_date.clone(),
                path: outcome.path.clone(),
                backup_path: outcome.backup_path.clone(),
                makemkv_sync_status: None,
                makemkv_sync_error: None,
            }
        }
        Err(error) => {
            let message = error.to_string();
            state.last_action = Some("update".to_string());
            state.last_error = Some(message.clone());
            state.last_error_code = Some(error.code().to_string());
            state.message = Some(message.clone());
            AutoUpdateComponentResult {
                component: AUTO_UPDATE_DRIVE_OFFSETS.to_string(),
                action: "failed".to_string(),
                message,
                error_code: Some(error.code().to_string()),
                installed: false,
                records: None,
                version: None,
                path: None,
                backup_path: None,
                makemkv_sync_status: None,
                makemkv_sync_error: None,
            }
        }
    }
}

/// 记录一次 DriveOffsets 手动导入/回滚结果（写入 store 并保存；命令层用）。
pub fn record_drive_offsets_outcome(
    env: &ProbeEnv,
    result: Result<DriveOffsetsUpdateOutcome, DriveOffsetsUpdateError>,
    now: SystemTime,
) -> (AutoUpdateComponentResult, Option<String>) {
    let (mut store, load_error) = load_auto_update_store_for(env);
    let component = apply_offsets_result(&mut store.state.drive_offsets, result, now);
    store.schema = AUTO_UPDATE_SCHEMA;
    store.updated_at = Some(manifest::system_time_to_iso8601(now));
    let save_error = save_auto_update_store_for(env, &store)
        .err()
        .map(|error| error.to_string());
    (component, save_error.or(load_error))
}

/// 自动更新 `run` 的组件作用域（D3：UI 卡片「立即检查/更新」只作用于本卡组件）。
///
/// 旧行为：`auto_update run` 总是同时检查 KEYDB + DriveOffsets —— 在 CD 页点
/// 「立即检查/更新」会顺带下载/替换 22 MiB 的 KEYDB，在依赖页点同一按钮会顺带改写
/// CD 偏移表。命令层通过请求字段 `components` 显式收窄作用域；省略/`null` = 全部
/// 组件（兼容旧客户端与启动后台检查）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoUpdateScope {
    /// 是否包含 KEYDB。
    pub keydb: bool,
    /// 是否包含 DriveOffsets。
    pub drive_offsets: bool,
}

impl Default for AutoUpdateScope {
    fn default() -> Self {
        Self::ALL
    }
}

impl AutoUpdateScope {
    /// 全部组件（旧行为；启动后台检查使用）。
    pub const ALL: Self = Self {
        keydb: true,
        drive_offsets: true,
    };
    /// 仅 KEYDB。
    pub const KEYDB: Self = Self {
        keydb: true,
        drive_offsets: false,
    };
    /// 仅 DriveOffsets。
    pub const DRIVE_OFFSETS: Self = Self {
        keydb: false,
        drive_offsets: true,
    };

    /// 按组件 id 解析作用域（未知 id 返回 `None`，由命令层转稳定错误码）。
    pub fn for_component(component: &str) -> Option<Self> {
        match component {
            AUTO_UPDATE_KEYDB => Some(Self::KEYDB),
            AUTO_UPDATE_DRIVE_OFFSETS => Some(Self::DRIVE_OFFSETS),
            _ => None,
        }
    }

    /// 是否包含全部组件。
    pub fn is_all(self) -> bool {
        self.keydb && self.drive_offsets
    }

    /// 是否不包含任何组件（非法作用域；命令层拒绝）。
    pub fn is_empty(self) -> bool {
        !self.keydb && !self.drive_offsets
    }

    /// 作用域中文标签（用于 run 汇总文案）。
    pub fn label(self) -> &'static str {
        match (self.keydb, self.drive_offsets) {
            (true, true) => "全部组件",
            (true, false) => "KEYDB",
            (false, true) => "DriveOffsets",
            (false, false) => "无组件",
        }
    }
}

/// 一次自动更新运行的注入参数（生产默认；单测注入小基线/临时路径）。
#[derive(Debug, Clone)]
pub struct AutoUpdateRunOptions {
    /// DriveOffsets provider 选项（校验基线/路径/固定时钟）。
    pub offsets: DriveOffsetsUpdateOptions,
    /// KEYDB 更新选项（生产默认；单测注入临时 `aacs_dir`/staging）。
    pub keydb: KeyDbUpdateOptions,
    /// 组件作用域（默认全部；命令层按 UI 卡片收窄）。
    pub components: AutoUpdateScope,
}

impl Default for AutoUpdateRunOptions {
    fn default() -> Self {
        Self {
            offsets: DriveOffsetsUpdateOptions::default(),
            keydb: KeyDbUpdateOptions::default(),
            components: AutoUpdateScope::ALL,
        }
    }
}

/// 按设置/间隔执行到期检查（或 `force` 手动检查）；只处理启用的组件。
///
/// - `force = true`：忽略间隔（用户点「立即检查/更新」），但仍尊重「off」；
/// - 非阻塞由命令层负责（`spawn_blocking`）；本函数同步执行、可注入 Mock fetcher；
/// - 成败都写入 `store.state` 并（env 有路径时）原子保存；失败不影响旧数据。
#[allow(clippy::too_many_arguments)]
pub fn run_due_auto_updates_with(
    keydb_fetcher: &dyn KeyDbFetcher,
    bin_fetcher: &dyn OffsetsBinFetcher,
    offsets_fetcher: &dyn OffsetsHtmlFetcher,
    env: &ProbeEnv,
    store: &mut AutoUpdateStore,
    now: SystemTime,
    force: bool,
) -> AutoUpdateRunSummary {
    run_due_auto_updates_with_options(
        keydb_fetcher,
        bin_fetcher,
        offsets_fetcher,
        env,
        store,
        now,
        force,
        &AutoUpdateRunOptions::default(),
    )
}

/// [`run_due_auto_updates_with`] 的可注入参数版本（单测小基线/临时路径）。
#[allow(clippy::too_many_arguments)]
pub fn run_due_auto_updates_with_options(
    keydb_fetcher: &dyn KeyDbFetcher,
    bin_fetcher: &dyn OffsetsBinFetcher,
    offsets_fetcher: &dyn OffsetsHtmlFetcher,
    env: &ProbeEnv,
    store: &mut AutoUpdateStore,
    now: SystemTime,
    force: bool,
    run_options: &AutoUpdateRunOptions,
) -> AutoUpdateRunSummary {
    let plan = plan_auto_update(&store.settings, &store.state, now);
    let checked_at = manifest::system_time_to_iso8601(now);
    let mut summary = AutoUpdateRunSummary {
        results: Vec::new(),
        checked_at: Some(checked_at),
        store_error: None,
        message: String::new(),
    };
    let settings = store.settings.clone();
    let mode_keydb = settings.keydb;
    let mode_offsets = settings.drive_offsets;
    // D3：作用域外的组件即使到期/force 也不检查、不联网、不写状态。
    let scope = run_options.components;
    let keydb_due = scope.keydb && (plan.keydb_due || (force && mode_keydb.is_enabled()));
    let offsets_due =
        scope.drive_offsets && (plan.drive_offsets_due || (force && mode_offsets.is_enabled()));

    // 1) KEYDB：复用现有 update_keydb_with（R74/R88 入口）。
    if keydb_due {
        if mode_keydb == AutoUpdateMode::Auto {
            // R106：自动安装同样遵守 `.MakeMKV` 双写开关（显式注入，避免多读一次 store）。
            let mut keydb_options = run_options.keydb.clone();
            if keydb_options.sync_make_mkv.is_none() {
                keydb_options.sync_make_mkv = Some(settings.keydb_sync_make_mkv);
            }
            let result = run_keydb_auto_update(keydb_fetcher, env, &keydb_options);
            let component = apply_keydb_result(&mut store.state.keydb, result, now);
            summary.results.push(component);
        } else {
            let result = check_keydb_update_availability(keydb_fetcher);
            let installed_version = store.state.keydb.version.clone();
            let component =
                apply_keydb_availability(&mut store.state.keydb, result, installed_version, now);
            summary.results.push(component);
        }
    }

    // 2) DriveOffsets：**主路径 = 官方 bin 直链条件 GET**（R96）；失败回退 HTML 后备。
    if offsets_due {
        let mut options = DriveOffsetsUpdateOptions {
            dry_run: mode_offsets == AutoUpdateMode::Notify,
            etag: store.state.drive_offsets.etag.clone(),
            last_modified: store.state.drive_offsets.last_modified.clone(),
            last_success_unix: store.state.drive_offsets.last_success_unix,
            ..run_options.offsets.clone()
        };
        let result = match update_drive_offsets_bin_with(bin_fetcher, env, &settings, &options) {
            Ok(outcome) => Ok(outcome),
            Err(bin_error) => {
                let bin_code = bin_error.code();
                let bin_text = bin_error.to_string();
                // HTML 后备：清空 bin 专属注入（URL/验证器），用公开表格地址解析。
                options.source_url = run_options.offsets.source_url.clone();
                match update_drive_offsets_with(offsets_fetcher, env, &settings, &options) {
                    Ok(mut outcome) => {
                        outcome.warnings.push(format!(
                            "官方 DriveOffsets.bin 直链失败（{bin_code}）：{bin_text}；\
                             已回退 HTML 公开表格解析"
                        ));
                        Ok(outcome)
                    }
                    Err(html_error) => Err(DriveOffsetsUpdateError::FetchFailed(format!(
                        "官方 bin 直链失败（{bin_code}）：{bin_text}；HTML 后备也失败（{}）：{}",
                        html_error.code(),
                        html_error
                    ))),
                }
            }
        };
        // 仅提醒模式若内容与当前已装表完全一致，则不算「有可用更新」。
        if mode_offsets == AutoUpdateMode::Notify {
            if let Ok(outcome) = &result {
                if let Some(installed) = &store.state.drive_offsets.sha256 {
                    if installed == &outcome.sha256 {
                        // 同内容：仅更新检查时间，不提示有更新。
                        store.state.drive_offsets.update_available = false;
                    }
                }
            }
        }
        let component = apply_offsets_result(&mut store.state.drive_offsets, result, now);
        summary.results.push(component);
    }

    let failed = summary
        .results
        .iter()
        .filter(|result| result.action == "failed")
        .count();
    // D3：作用域收窄时在文案里点名本次检查的组件，避免用户误以为另一组件也被检查过。
    let scope_label = if scope.is_all() {
        None
    } else {
        Some(scope.label())
    };
    summary.message = if summary.results.is_empty() {
        match scope_label {
            Some(label) => format!("{label} 没有到期的自动更新（off 或未到间隔）"),
            None => "没有到期的自动更新（全部 off 或未到间隔）".to_string(),
        }
    } else if failed == 0 {
        match scope_label {
            Some(label) => {
                format!("自动更新检查完成（{label}：{} 个组件）", summary.results.len())
            }
            None => format!("自动更新检查完成（{} 个组件）", summary.results.len()),
        }
    } else {
        let success = summary.results.len() - failed;
        match scope_label {
            Some(label) => format!(
                "自动更新完成（{label}）：{success} 个组件成功，{failed} 个失败（旧数据已保留，可重试）"
            ),
            None => format!(
                "自动更新完成：{success} 个组件成功，{failed} 个失败（旧数据已保留，可重试）"
            ),
        }
    };
    store.schema = AUTO_UPDATE_SCHEMA;
    store.updated_at = Some(manifest::system_time_to_iso8601(now));
    if let Err(error) = save_auto_update_store_for(env, store) {
        let text = error.to_string();
        summary.store_error = Some(text.clone());
        summary.message.push_str(&format!("；状态保存失败：{text}"));
    }
    summary
}

/// 生产入口：读取设置 → 执行到期检查/强制检查 → 保存状态。
///
/// 作用域 = 全部组件（旧行为；启动后台检查与内部调用使用）。
pub fn run_due_auto_updates(env: &ProbeEnv, force: bool) -> AutoUpdateRunSummary {
    run_due_auto_updates_scoped(env, force, AutoUpdateScope::ALL)
}

/// 生产入口（D3：指定组件作用域）：只检查/更新作用域内组件，其余组件状态不变。
///
/// - `components` 为空作用域（`is_empty`）时等价于全部组件（防御性：命令层已拒绝空作用域）；
/// - `force = true` 仍尊重各组件的 `off`（不联网）；
/// - 失败保留旧数据，只写 store 状态。
pub fn run_due_auto_updates_scoped(
    env: &ProbeEnv,
    force: bool,
    components: AutoUpdateScope,
) -> AutoUpdateRunSummary {
    let (mut store, load_error) = load_auto_update_store_for(env);
    let keydb_fetcher = UreqKeyDbFetcher::new();
    let bin_fetcher = UreqOffsetsBinFetcher::new();
    let offsets_fetcher = UreqOffsetsHtmlFetcher::new();
    let run_options = AutoUpdateRunOptions {
        components: if components.is_empty() {
            AutoUpdateScope::ALL
        } else {
            components
        },
        ..AutoUpdateRunOptions::default()
    };
    let mut summary = run_due_auto_updates_with_options(
        &keydb_fetcher,
        &bin_fetcher,
        &offsets_fetcher,
        env,
        &mut store,
        SystemTime::now(),
        force,
        &run_options,
    );
    if summary.store_error.is_none() {
        summary.store_error = load_error;
    }
    summary
}

// ─── R106：启动后台自动检查（默认开启；进程内只触发一次）──────────────────
//
// 需求（R106 追加）：默认 Auto + 每 7 天；应用启动时后台加载 store → plan →
// 到期才执行 `run_due_auto_updates(false)`。必须：
// - **不阻塞启动、不弹窗、失败不改 UI**（setup 里独立线程，结果只写 store 状态）；
// - 只在设置非 off 且到期时执行（off 绝不联网）；
// - 进程内幂等（多窗口/setup 重入/并发调用只触发一次）。

/// 启动自动检查的进程内幂等门闩（`setup` 重入/多窗口/并发调用只触发一次）。
static STARTUP_AUTO_UPDATE_GATE: AtomicBool = AtomicBool::new(false);

/// 计算启动自动检查计划（纯函数；只读设置/状态，**不联网**）。
///
/// 返回 `Some(plan)` = 至少一个组件到期；`None` = 全 off 或都未到间隔。
pub fn plan_startup_auto_update(env: &ProbeEnv, now: SystemTime) -> Option<AutoUpdatePlan> {
    let (store, _load_error) = load_auto_update_store_for(env);
    let plan = plan_auto_update(&store.settings, &store.state, now);
    (plan.keydb_due || plan.drive_offsets_due).then_some(plan)
}

/// 原子抢占启动检查门闩：返回 `true` 表示本次获得执行权（并发调用只有一个 `true`）。
fn claim_startup_auto_update(gate: &AtomicBool) -> bool {
    !gate.swap(true, Ordering::SeqCst)
}

/// 可注入的启动自动检查（单测用指定 env/门闩/runner；**绝不联网**）。
///
/// - 门闩已被抢占 → `None`（不重复执行）；
/// - 未到期/全 off → `None`（不联网、不写 store）；
/// - 否则调用 `runner`（生产 = [`run_due_auto_updates`]，失败只记录状态）。
pub fn run_startup_auto_update_with(
    env: &ProbeEnv,
    now: SystemTime,
    gate: &AtomicBool,
    runner: impl FnOnce() -> AutoUpdateRunSummary,
) -> Option<AutoUpdateRunSummary> {
    if !claim_startup_auto_update(gate) {
        return None;
    }
    plan_startup_auto_update(env, now)?;
    Some(runner())
}

/// 生产入口：启动后台自动检查（**不阻塞 UI、不弹窗**；进程内只执行一次）。
///
/// `lib.rs` setup 用后台线程调用；未到期/全 off 直接返回 `None`，不联网。
pub fn run_startup_auto_update_once() -> Option<AutoUpdateRunSummary> {
    let env = ProbeEnv::from_process();
    run_startup_auto_update_with(&env, SystemTime::now(), &STARTUP_AUTO_UPDATE_GATE, || {
        run_due_auto_updates(&env, false)
    })
}

/// 保存用户显式修改的设置（保留状态；非法值拒绝，不写盘）。
pub fn set_auto_update_settings(
    env: &ProbeEnv,
    settings: AutoUpdateSettings,
    now: SystemTime,
) -> Result<AutoUpdateStore, AutoUpdateSettingsError> {
    let mut settings = settings.validated()?;
    settings.updated_at = Some(manifest::system_time_to_iso8601(now));
    let (mut store, _load_error) = load_auto_update_store_for(env);
    store.settings = settings;
    store.schema = AUTO_UPDATE_SCHEMA;
    store.updated_at = Some(manifest::system_time_to_iso8601(now));
    save_auto_update_store_for(env, &store)?;
    Ok(store)
}

/// 组件状态 DTO（命令层直接序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoUpdateComponentDto {
    /// 组件 id。
    pub id: String,
    /// 当前模式（`off`/`notify`/`auto`）。
    pub mode: String,
    /// 最近检查时间。
    pub last_checked_at: Option<String>,
    /// 最近成功时间。
    pub last_success_at: Option<String>,
    /// 最近错误。
    pub last_error: Option<String>,
    /// 最近错误码。
    pub last_error_code: Option<String>,
    /// 数据来源。
    pub source: Option<String>,
    /// 版本/快照标记。
    pub version: Option<String>,
    /// 记录数/密钥行数。
    pub records: Option<usize>,
    /// 快照日期。
    pub snapshot_date: Option<String>,
    /// 本地 SHA-256 指纹。
    pub sha256: Option<String>,
    /// 备份路径。
    pub backup_path: Option<String>,
    /// 安装/管理路径。
    pub installed_path: Option<String>,
    /// 是否有可用更新未安装（仅提醒模式）。
    pub update_available: bool,
    /// HTTP 304：最近一次检查服务端表示未修改（未重复下载/替换）。
    pub not_modified: bool,
    /// 数据源 URL（bin 直链 / HTML 后备 / 社区库）。
    pub source_url: Option<String>,
    /// 远程 `Last-Modified` / 快照标记。
    pub remote_modified: Option<String>,
    /// 原始 HTML 快照路径（HTML 后备解析时保留）。
    pub html_snapshot: Option<String>,
    /// 状态说明。
    pub message: Option<String>,
    /// 是否到期（调度提示）。
    pub due: bool,
    /// R106：`.MakeMKV` 兜底同步开关（`keydbSyncMakeMkv`）。
    pub makemkv_sync_enabled: bool,
    /// R106：最近一次更新的 `.MakeMKV` 同步状态（`synced` / `skipped` / `failed` / `unavailable`）。
    pub makemkv_sync_status: Option<String>,
    /// R106：`.MakeMKV` 同步目标路径（最近一次更新）。
    pub makemkv_sync_path: Option<String>,
    /// R106：`.MakeMKV` 同步失败原因（可复制；`[KEYDB_MAKEMKV_SYNC_FAILED] ...`）。
    pub makemkv_sync_error: Option<String>,
}

/// 自动更新状态 DTO（`auto_update` 命令 status 返回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoUpdateStatusDto {
    /// KEYDB 模式。
    pub keydb_mode: String,
    /// DriveOffsets 模式。
    pub drive_offsets_mode: String,
    /// 检查间隔（秒）。
    pub interval_secs: u64,
    /// 自定义镜像 URL（None = 官方）。
    pub drive_offsets_mirror: Option<String>,
    /// 生效的 DriveOffsets 数据源 URL。
    pub offsets_source_url: String,
    /// 默认数据源 URL（UI 展示）。
    pub default_offsets_url: String,
    /// 允许的间隔选项（秒）。
    pub interval_options: Vec<u64>,
    /// KEYDB 组件状态。
    pub keydb: AutoUpdateComponentDto,
    /// DriveOffsets 组件状态。
    pub drive_offsets: AutoUpdateComponentDto,
    /// 持久化文件路径。
    pub store_path: Option<String>,
    /// 设置读取错误（损坏回退默认时）。
    pub store_error: Option<String>,
    /// R106：`.MakeMKV` 兜底同步开关（`keydbSyncMakeMkv`，默认 true）。
    pub keydb_sync_make_mkv: bool,
    /// 说明。
    pub message: String,
}

fn component_dto(
    id: &str,
    mode: AutoUpdateMode,
    state: &AutoUpdateComponentState,
    due: bool,
    makemkv_sync_enabled: bool,
) -> AutoUpdateComponentDto {
    AutoUpdateComponentDto {
        id: id.to_string(),
        mode: mode.as_str().to_string(),
        last_checked_at: state.last_checked_at.clone(),
        last_success_at: state.last_success_at.clone(),
        last_error: state.last_error.clone(),
        last_error_code: state.last_error_code.clone(),
        source: state.source.clone(),
        version: state.version.clone(),
        records: state.records,
        snapshot_date: state.snapshot_date.clone(),
        sha256: state.sha256.clone(),
        backup_path: state.backup_path.clone(),
        installed_path: state.installed_path.clone(),
        update_available: state.update_available,
        not_modified: state.not_modified,
        source_url: state.source_url.clone(),
        remote_modified: state.remote_modified.clone(),
        html_snapshot: state.html_snapshot.clone(),
        message: state.message.clone(),
        due,
        makemkv_sync_enabled,
        makemkv_sync_status: state.makemkv_sync_status.clone(),
        makemkv_sync_path: state.makemkv_sync_path.clone(),
        makemkv_sync_error: state.makemkv_sync_error.clone(),
    }
}

/// 读取当前自动更新状态（只读；不联网、不写盘）。
pub fn auto_update_status_with(env: &ProbeEnv, now: SystemTime) -> AutoUpdateStatusDto {
    let (store, load_error) = load_auto_update_store_for(env);
    let plan = plan_auto_update(&store.settings, &store.state, now);
    let settings = store.settings.clone();
    AutoUpdateStatusDto {
        keydb_mode: settings.keydb.as_str().to_string(),
        drive_offsets_mode: settings.drive_offsets.as_str().to_string(),
        interval_secs: settings.interval_secs,
        drive_offsets_mirror: settings.drive_offsets_mirror.clone(),
        offsets_source_url: settings.offsets_source_url(),
        default_offsets_url: crate::cd::offsets::DEFAULT_OFFSETS_URL.to_string(),
        interval_options: vec![AUTO_UPDATE_INTERVAL_24H_SECS, AUTO_UPDATE_INTERVAL_7D_SECS],
        keydb: component_dto(
            AUTO_UPDATE_KEYDB,
            settings.keydb,
            &store.state.keydb,
            plan.keydb_due,
            settings.keydb_sync_make_mkv,
        ),
        drive_offsets: component_dto(
            AUTO_UPDATE_DRIVE_OFFSETS,
            settings.drive_offsets,
            &store.state.drive_offsets,
            plan.drive_offsets_due,
            false,
        ),
        store_path: auto_update_store_path(env).map(|path| path.display().to_string()),
        store_error: load_error,
        keydb_sync_make_mkv: settings.keydb_sync_make_mkv,
        message: "自动更新默认开启（KEYDB/DriveOffsets 自动安装、每 7 天）；关闭后不联网，失败保留旧数据、不影响抓取/播放"
            .to_string(),
    }
}

/// 生产入口：保存设置（命令层调用）。
pub fn set_auto_update_settings_from_process(
    settings: AutoUpdateSettings,
) -> Result<AutoUpdateStore, AutoUpdateSettingsError> {
    set_auto_update_settings(&ProbeEnv::from_process(), settings, SystemTime::now())
}

// ─── 测试共用夹具（`deps::keydb` 各测试子模块通过 `use super::*` 复用）──────────

/// 构造合法 KEYDB 文本：`| DK |`/`| PK |` 全局块 + `entries` 条 disc 条目（每条带 `| V |`）。
///
/// 行格式与 libaacs KEYDB v2 一致：`0x<40hex> = 标题`、`| V 0x<32hex> | U 1-0x<32hex>`。
#[cfg(test)]
fn fixture_keydb(entries: usize) -> Vec<u8> {
    let mut text = String::new();
    text.push_str("# KEYDB.cfg fixture for offline unit tests\n");
    text.push_str("; FVDB_ChangeDate: 2026.11.01 01:02:03\n");
    text.push_str("| DK | DEVICE_KEY 0x");
    text.push_str(&"ab".repeat(16));
    text.push_str(" | DEVICE_NODE 0x1 | KEY_UV 0x1 | KEY_U_MASK_SHIFT 0x0\n");
    text.push_str("| PK | 0x");
    text.push_str(&"cd".repeat(16));
    text.push('\n');
    for index in 0..entries {
        text.push_str(&format!(
            "0x{:040x} = Fixture Film {index:05} [2026]\n",
            index + 1
        ));
        text.push_str(&format!(
            "| V 0x{:032x} | U 1-0x{:032x}\n",
            index + 1,
            index + 1
        ));
    }
    text.into_bytes()
}

/// 离线 zip：只含 `KEYDB.cfg`。
#[cfg(test)]
fn keydb_zip(entries: usize) -> Vec<u8> {
    let keydb = fixture_keydb(entries);
    archive::zip_bytes(&[("KEYDB.cfg", &keydb)])
}

/// 在线 zip：真实资产约 22.4 MiB；用白名单外的 `padding.bin` 把体积撑过 5 MiB 下限
/// （解压时该条目被白名单跳过，不会写盘——同时验证「只提取 KEYDB.cfg」）。
#[cfg(test)]
fn online_keydb_zip(entries: usize) -> Vec<u8> {
    let keydb = fixture_keydb(entries);
    let padding = vec![0u8; 5 * 1024 * 1024];
    archive::zip_bytes(&[("KEYDB.cfg", &keydb), ("padding.bin", &padding)])
}

/// 单测共享：零延迟重试策略（与生产相同的 3 次尝试上限；单测不真实 sleep）。
#[cfg(test)]
fn fast_policy() -> KeyDbRetryPolicy {
    KeyDbRetryPolicy {
        max_attempts: DOWNLOAD_MAX_ATTEMPTS,
        retry_delay: Duration::ZERO,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;
    use std::time::Duration;

    #[test]
    fn candidates_order_and_layouts() {
        let root = TempDir::new("keydb-candidates");
        let env = ProbeEnv::for_test(root.path());
        let candidates = candidates(&env);
        let paths: Vec<PathBuf> = candidates.iter().map(|(_, path)| path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                root.path().join("roaming/aacs/KEYDB.cfg"),
                root.path().join("programdata/aacs/KEYDB.cfg"),
                root.path().join("local/Blushift/data/keydb/KEYDB.cfg"),
                root.path().join("app/data/keydb/KEYDB.cfg"),
            ]
        );
        assert_eq!(candidates[0].0, KeyDbSource::AppDataAacs);
        assert_eq!(candidates[2].0, KeyDbSource::PrivateLocal);
    }

    #[test]
    fn locate_prefers_user_aacs_then_falls_back_to_private() {
        let root = TempDir::new("keydb-locate");
        let env = ProbeEnv::for_test(root.path());
        assert!(locate(&env).is_none());

        root.write("local/Blushift/data/keydb/KEYDB.cfg", b"abc");
        let location = locate(&env).unwrap();
        assert_eq!(location.source, KeyDbSource::PrivateLocal);
        assert_eq!(location.size, 3);

        // 用户级 aacs 优先于私有副本。
        root.write("roaming/aacs/KEYDB.cfg", b"x");
        let location = locate(&env).unwrap();
        assert_eq!(location.source, KeyDbSource::AppDataAacs);
    }

    #[test]
    fn missing_keydb_is_missing_and_optional() {
        let root = TempDir::new("keydb-missing");
        let env = ProbeEnv::for_test(root.path());
        let result = probe(&env);
        assert_eq!(result.id, ID);
        assert_eq!(result.state, ProbeState::Missing);
        assert!(result.detail.contains("可选"));
        assert_eq!(result.version, None);
    }

    #[test]
    fn present_keydb_is_ok_and_has_metadata_only_detail() {
        let root = TempDir::new("keydb-ok");
        let env = ProbeEnv::for_test(root.path());
        root.write("roaming/aacs/KEYDB.cfg", b"0123456789");
        let result = probe(&env);
        assert_eq!(result.state, ProbeState::Ok);
        assert_eq!(
            result.path,
            Some(root.path().join("roaming/aacs/KEYDB.cfg"))
        );
        assert!(result.detail.contains("10 B"), "{}", result.detail);
        assert!(result.detail.contains("%APPDATA%"));
    }

    #[test]
    fn empty_keydb_is_warn() {
        let root = TempDir::new("keydb-empty");
        let env = ProbeEnv::for_test(root.path());
        root.write("programdata/aacs/KEYDB.cfg", b"");
        let result = probe(&env);
        assert_eq!(result.state, ProbeState::Warn);
        assert!(result.detail.contains("空"));
    }

    #[test]
    fn age_days_and_unix_seconds() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(200 * 86_400);
        assert_eq!(
            age_days(
                SystemTime::UNIX_EPOCH + Duration::from_secs(195 * 86_400),
                now
            ),
            Some(5)
        );
        assert_eq!(age_days(now, SystemTime::UNIX_EPOCH), None); // 时钟回拨保护
        assert_eq!(
            unix_seconds(SystemTime::UNIX_EPOCH + Duration::from_secs(42)),
            Some(42)
        );
        assert_eq!(
            unix_seconds(SystemTime::UNIX_EPOCH - Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn unix_date_formatting_matches_known_vectors() {
        let cases = [
            (0u64, "1970-01-01"),
            (86_400, "1970-01-02"),
            (1_609_459_200, "2021-01-01"),
            (1_700_000_000, "2023-11-14"),
            (1_893_456_000, "2030-01-01"),
        ];
        for (seconds, expected) in cases {
            assert_eq!(format_unix_date(seconds), expected, "{seconds}");
        }
    }

    #[test]
    fn keydb_named_directory_is_not_a_file() {
        let root = TempDir::new("keydb-directory");
        let env = ProbeEnv::for_test(root.path());
        // 同名目录：fs::metadata 成功但是目录，不能当成 0 字节 KEYDB。
        root.mkdir("roaming/aacs/KEYDB.cfg");
        assert!(locate(&env).is_none());

        // 下一个候选里的真实文件才会命中。
        root.write("local/Blushift/data/keydb/KEYDB.cfg", b"abc");
        let location = locate(&env).unwrap();
        assert_eq!(location.source, KeyDbSource::PrivateLocal);
        assert_eq!(location.size, 3);
    }

    #[test]
    fn candidates_without_program_data_do_not_fall_back_to_host_paths() {
        // 快照缺省 %ProgramData% 时不得硬编码宿主机 C:\ProgramData。
        let default_candidates = candidates(&ProbeEnv::default());
        assert!(
            default_candidates
                .iter()
                .all(|(_, path)| !path.to_string_lossy().contains("ProgramData")),
            "{default_candidates:?}"
        );
        // 生产快照（from_process）自带 Windows 标准默认值，行为不变。
        let env = ProbeEnv {
            app_data: Some(PathBuf::from(r"C:\Users\me\AppData\Roaming")),
            program_data: Some(PathBuf::from(r"C:\ProgramData")),
            ..ProbeEnv::default()
        };
        let paths: Vec<PathBuf> = candidates(&env).into_iter().map(|(_, path)| path).collect();
        assert!(
            paths.contains(&PathBuf::from(r"C:\ProgramData\aacs\KEYDB.cfg")),
            "{paths:?}"
        );
    }

    #[test]
    fn size_formatting() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(23_505_423), "22.4 MiB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0 GiB");
    }

    #[test]
    fn version_is_none_not_faked() {
        let location = KeyDbLocation {
            path: PathBuf::from("x"),
            source: KeyDbSource::AppDataAacs,
            size: 1,
            modified: None,
        };
        assert_eq!(version_of(&location), None);
    }
}

// ─── R74：KEYDB 一键更新（全离线 Mock；不联网/不读真实用户文件）──────────────

#[cfg(test)]
mod update_tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    // ─── 夹具（`fixture_keydb` / `keydb_zip` / `online_keydb_zip` / `fast_policy`
    //     由父模块 `#[cfg(test)]` 夹具提供，经 `use super::*` 复用）──────────────

    /// 单测用脚本化 fetcher：按预置队列返回响应/错误，并记录每次请求（含 Range）。
    ///
    /// - 队列按调用顺序消费；队列为空时返回传输错误（便于断言「没有多余请求」）；
    /// - 支持 200/206/任意状态码、声明长度 > 实际 body（截断）、`fail_after`（读到第 N
    ///   字节后连接中断，模拟真机 `unexpected end of file`）；
    /// - 仅在 `cfg(test)` 编译，生产二进制不包含测试代码。
    struct MockFetcher {
        state: std::sync::Mutex<MockState>,
    }

    #[derive(Default)]
    struct MockState {
        replies: std::collections::VecDeque<MockReply>,
        requests: Vec<MockRequest>,
    }

    enum MockReply {
        Response {
            status: u16,
            content_length: Option<u64>,
            content_range: Option<ContentRange>,
            content_type: Option<String>,
            change_date: Option<String>,
            body: Vec<u8>,
            fail_after: Option<usize>,
        },
        Error(String),
    }

    /// 一次被 MockFetcher 记录下来的请求。
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct MockRequest {
        url: String,
        range: Option<ByteRange>,
    }

    impl MockFetcher {
        fn new() -> Self {
            Self {
                state: std::sync::Mutex::new(MockState::default()),
            }
        }

        /// 追加一条 200 完整 zip 响应（`Content-Length` = body 长度）。
        fn push_zip(&self, body: impl Into<Vec<u8>>) {
            let body = body.into();
            let length = body.len() as u64;
            self.push_response(
                200,
                Some(length),
                None,
                Some("application/zip"),
                None,
                body,
                None,
            );
        }

        /// 追加一条 200 响应：声明 `declared` 字节，但 body 可能更短/中途断线（截断）。
        fn push_truncated_200(
            &self,
            declared: u64,
            body: impl Into<Vec<u8>>,
            fail_after: Option<usize>,
        ) {
            self.push_response(
                200,
                Some(declared),
                None,
                Some("application/zip"),
                None,
                body.into(),
                fail_after,
            );
        }

        /// 追加一条 206 区间响应（`Content-Length` = body 长度）。
        fn push_partial(&self, body: impl Into<Vec<u8>>, content_range: ContentRange) {
            let body = body.into();
            let length = body.len() as u64;
            self.push_response(
                206,
                Some(length),
                Some(content_range),
                Some("application/zip"),
                None,
                body,
                None,
            );
        }

        /// 追加一条任意响应；`fail_after` 模拟「读到第 N 字节后断线」。
        fn push_response(
            &self,
            status: u16,
            content_length: Option<u64>,
            content_range: Option<ContentRange>,
            content_type: Option<&str>,
            change_date: Option<&str>,
            body: impl Into<Vec<u8>>,
            fail_after: Option<usize>,
        ) {
            self.lock().replies.push_back(MockReply::Response {
                status,
                content_length,
                content_range,
                content_type: content_type.map(str::to_string),
                change_date: change_date.map(str::to_string),
                body: body.into(),
                fail_after,
            });
        }

        /// 追加一条传输错误（模拟 DNS/TLS 失败/断网）。
        fn push_error(&self, message: impl Into<String>) {
            self.lock()
                .replies
                .push_back(MockReply::Error(message.into()));
        }

        /// 已记录的请求（按发生顺序）。
        fn requests(&self) -> Vec<MockRequest> {
            self.lock().requests.clone()
        }

        /// 请求次数。
        fn request_count(&self) -> usize {
            self.lock().requests.len()
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    impl KeyDbFetcher for MockFetcher {
        fn fetch(&self, url: &str, range: Option<ByteRange>) -> Result<KeyDbFetchResponse, String> {
            let mut state = self.lock();
            state.requests.push(MockRequest {
                url: url.to_string(),
                range,
            });
            match state.replies.pop_front() {
                Some(MockReply::Response {
                    status,
                    content_length,
                    content_range,
                    content_type,
                    change_date,
                    body,
                    fail_after,
                }) => Ok(KeyDbFetchResponse {
                    status,
                    content_length,
                    content_range,
                    content_type,
                    change_date,
                    body: Box::new(MockBody {
                        data: body,
                        position: 0,
                        fail_after,
                    }),
                }),
                Some(MockReply::Error(message)) => Err(message),
                None => Err(format!("MockFetcher 队列为空：请求 {url} 没有预置响应")),
            }
        }
    }

    /// Mock 响应体：可模拟「读到第 N 字节后连接中断」。
    struct MockBody {
        data: Vec<u8>,
        position: usize,
        fail_after: Option<usize>,
    }

    impl Read for MockBody {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if let Some(limit) = self.fail_after
                && self.position >= limit
            {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "MockFetcher: 模拟服务器提前断开（unexpected end of file）",
                ));
            }
            if self.position >= self.data.len() {
                return Ok(0);
            }
            let available = self.data.len() - self.position;
            let mut allowed = available.min(buffer.len());
            if let Some(limit) = self.fail_after {
                allowed = allowed.min(limit.saturating_sub(self.position));
            }
            buffer[..allowed].copy_from_slice(&self.data[self.position..self.position + allowed]);
            self.position += allowed;
            Ok(allowed)
        }
    }

    struct FailingFetcher;

    impl KeyDbFetcher for FailingFetcher {
        fn fetch(
            &self,
            _url: &str,
            _range: Option<ByteRange>,
        ) -> Result<KeyDbFetchResponse, String> {
            Err("模拟 DNS/TLS 失败".to_string())
        }
    }

    /// 所有更新测试走零延迟策略（生产默认带 300ms 线性退避）。
    fn run_update(
        fetcher: &dyn KeyDbFetcher,
        env: &ProbeEnv,
        options: &KeyDbUpdateOptions,
    ) -> Result<KeyDbUpdateOutcome, KeyDbUpdateError> {
        update_keydb_with_policy(fetcher, env, options, &fast_policy())
    }

    fn test_paths(root: &TempDir) -> (ProbeEnv, PathBuf, PathBuf) {
        let env = ProbeEnv::for_test(root.path());
        let aacs = root.path().join("roaming").join("aacs");
        let staging = root.path().join("staging");
        (env, aacs, staging)
    }

    fn options_for(aacs: &Path, staging: &Path) -> KeyDbUpdateOptions {
        KeyDbUpdateOptions {
            aacs_dir: Some(aacs.to_path_buf()),
            staging_root: Some(staging.to_path_buf()),
            // R106：`.MakeMKV` 同步默认开启，但测试必须注入临时目录；这里显式关掉，
            // 需要验证双写的用例再用 `makemkv_options(...)` 单独打开。
            sync_make_mkv: Some(false),
            ..KeyDbUpdateOptions::default()
        }
    }

    fn offline_options(aacs: &Path, staging: &Path, zip: &Path) -> KeyDbUpdateOptions {
        KeyDbUpdateOptions {
            offline_zip: Some(zip.to_path_buf()),
            ..options_for(aacs, staging)
        }
    }

    /// R106：双写测试选项（`.MakeMKV` 用注入的临时目录，绝不碰真实 `%USERPROFILE%`）。
    fn makemkv_options(aacs: &Path, staging: &Path, makemkv: &Path) -> KeyDbUpdateOptions {
        KeyDbUpdateOptions {
            makemkv_dir: Some(makemkv.to_path_buf()),
            sync_make_mkv: Some(true),
            ..options_for(aacs, staging)
        }
    }

    fn offline_makemkv_options(
        aacs: &Path,
        staging: &Path,
        makemkv: &Path,
        zip: &Path,
    ) -> KeyDbUpdateOptions {
        KeyDbUpdateOptions {
            offline_zip: Some(zip.to_path_buf()),
            ..makemkv_options(aacs, staging, makemkv)
        }
    }

    fn write_old_target(aacs: &Path, bytes: &[u8]) {
        fs::create_dir_all(aacs).expect("创建 aacs 目录");
        fs::write(aacs.join(FILE_NAME), bytes).expect("写旧 KEYDB");
    }

    /// 目录内条目名（验证没有残留 `.KEYDB.cfg.new-*` / `.bak-*` 临时文件）。
    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("读目录")
            .map(|entry| {
                entry
                    .expect("目录项")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn assert_target_untouched(aacs: &Path, expected: &[u8]) {
        assert_eq!(
            fs::read(aacs.join(FILE_NAME)).expect("旧 KEYDB 必须仍在"),
            expected
        );
    }

    // ─── 离线导入：正常流程（备份 + 原子写入）──────────────────────────────

    #[test]
    fn offline_zip_update_backs_up_and_atomically_replaces_target() {
        let root = TempDir::new("keydb-update-ok");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n0xdeadbeef\n".to_vec();
        write_old_target(&aacs, &old);
        let keydb = fixture_keydb(1200);
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1200));

        let outcome = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect("合法离线 zip 必须成功");

        let target = aacs.join(FILE_NAME);
        let backup = aacs.join(BACKUP_FILE_NAME);
        // 目标被替换为新内容（同一文件系统 rename；无半新半旧）。
        assert_eq!(fs::read(&target).expect("读目标"), keydb);
        // 旧文件完整备份到 .bak。
        assert_eq!(fs::read(&backup).expect("读备份"), old);
        // DTO 字段契约。
        assert_eq!(outcome.path, target.display().to_string());
        assert_eq!(outcome.size, keydb.len() as u64);
        assert_eq!(outcome.sha256, downloader::sha256_bytes(&keydb));
        assert_eq!(outcome.source, UPDATE_SOURCE);
        assert!(!outcome.verified);
        assert_eq!(outcome.via, VIA_OFFLINE_ZIP);
        assert!(outcome.key_lines >= MIN_KEY_LINES, "{}", outcome.key_lines);
        assert_eq!(outcome.backup_path, Some(backup.display().to_string()));
        // 夹具内的版本戳被记录（离线没有 HTTP 头，走文本标记）。
        assert_eq!(outcome.change_date.as_deref(), Some("2026.11.01 01:02:03"));
        // 备份/替换过程不残留任何临时文件。
        assert_eq!(
            entry_names(&aacs),
            vec![FILE_NAME.to_string(), BACKUP_FILE_NAME.to_string()],
            "不得残留临时文件"
        );
        assert!(!staging.exists() || entry_names(&staging).is_empty());
    }

    #[test]
    fn offline_zip_skips_wrapper_dir_and_extra_entries() {
        let root = TempDir::new("keydb-update-multifile");
        let (env, aacs, staging) = test_paths(&root);
        let keydb = fixture_keydb(1000);
        // 单层包装目录 + 白名单外文件：只提取 KEYDB.cfg，其余条目跳过不写盘。
        let zip_path = root.write(
            "fixtures/wrapped.zip",
            &archive::zip_bytes(&[
                ("fvonline-export/KEYDB.cfg", &keydb),
                ("fvonline-export/readme.txt", b"not a keydb"),
                ("fvonline-export/nested/other.cfg", b"also not a keydb"),
            ]),
        );

        let outcome = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect("包装目录 + 多余文件应按白名单成功");

        assert_eq!(fs::read(aacs.join(FILE_NAME)).expect("读目标"), keydb);
        assert_eq!(outcome.backup_path, None, "首次写入没有旧文件可备份");
        assert_eq!(entry_names(&aacs), vec![FILE_NAME.to_string()]);
        // 多余条目不得落盘。
        assert!(!staging.join("extract/readme.txt").exists());
        assert!(!staging.join("extract").exists(), "staging 应已清理");
    }

    // ─── 离线导入：各类拒绝路径都必须不动现有文件 ─────────────────────────

    #[test]
    fn missing_keydb_entry_leaves_target_untouched() {
        let root = TempDir::new("keydb-update-missing-entry");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        let zip_path = root.write(
            "fixtures/no-keydb.zip",
            &archive::zip_bytes(&[("readme.txt", b"no keydb here")]),
        );

        let error = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect_err("缺少 KEYDB.cfg 必须失败");

        assert_eq!(error.code(), "KEYDB_MISSING_ENTRY");
        assert_target_untouched(&aacs, &old);
        assert!(!aacs.join(BACKUP_FILE_NAME).exists(), "失败时不得生成备份");
        assert_eq!(entry_names(&aacs), vec![FILE_NAME.to_string()]);
    }

    #[test]
    fn path_traversal_zip_is_rejected_and_target_untouched() {
        let root = TempDir::new("keydb-update-traversal");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        let keydb = fixture_keydb(1000);
        let zip_path = root.write(
            "fixtures/traversal.zip",
            &archive::zip_bytes(&[("KEYDB.cfg", &keydb), ("../evil.cfg", b"path traversal")]),
        );

        let error = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect_err("路径穿越必须被拒绝");

        assert_eq!(error.code(), "KEYDB_EXTRACT_FAILED");
        assert_target_untouched(&aacs, &old);
        assert!(!aacs.join(BACKUP_FILE_NAME).exists());
    }

    #[test]
    fn too_few_key_lines_rejected_and_target_untouched() {
        let root = TempDir::new("keydb-update-few-keys");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        // 体积超过 16 KiB 下限，但只有 5 条条目 → 语义门禁拒绝（截断/伪造）。
        let mut text = String::new();
        for index in 0..200 {
            text.push_str(&format!(
                "# padding comment line {index:03} 000000000000000000000000000000000000000000000000000000000000\n"
            ));
        }
        for index in 0..5 {
            text.push_str(&format!("0x{:040x} = Only {index}\n", index + 1));
        }
        let zip_path = root.write(
            "fixtures/few-keys.zip",
            &archive::zip_bytes(&[("KEYDB.cfg", text.as_bytes())]),
        );

        let error = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect_err("行数不足必须拒绝");

        assert_eq!(error.code(), "KEYDB_TOO_FEW_KEYS");
        assert!(error.to_string().contains("1000"), "{error}");
        assert_target_untouched(&aacs, &old);
        assert!(!aacs.join(BACKUP_FILE_NAME).exists());
    }

    #[test]
    fn too_small_keydb_rejected_and_target_untouched() {
        let root = TempDir::new("keydb-update-too-small");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        let zip_path = root.write(
            "fixtures/tiny.zip",
            &archive::zip_bytes(&[("KEYDB.cfg", b"0xtiny = stub\n")]),
        );

        let error = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect_err("过小文件必须拒绝");

        assert_eq!(error.code(), "KEYDB_SIZE_OUT_OF_RANGE");
        assert_target_untouched(&aacs, &old);
    }

    #[test]
    fn bad_zip_rejected() {
        let root = TempDir::new("keydb-update-bad-zip");
        let (env, aacs, staging) = test_paths(&root);
        write_old_target(&aacs, b"# old\n");
        let zip_path = root.write("fixtures/bad.zip", b"this is definitely not a zip");

        let error = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect_err("坏 zip 必须拒绝");
        assert_eq!(error.code(), "KEYDB_BAD_ZIP");
        assert_target_untouched(&aacs, b"# old\n");
    }

    #[test]
    fn html_payload_rejected() {
        let root = TempDir::new("keydb-update-html-file");
        let (env, aacs, staging) = test_paths(&root);
        write_old_target(&aacs, b"# old\n");
        let zip_path = root.write(
            "fixtures/login-page.zip",
            b"<html><body>please login to continue</body></html>",
        );

        let error = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect_err("HTML 页面必须拒绝");
        assert_eq!(error.code(), "KEYDB_HTML_RESPONSE");
        assert_target_untouched(&aacs, b"# old\n");
    }

    #[test]
    fn offline_zip_path_validation() {
        let root = TempDir::new("keydb-update-offline-path");
        let (env, aacs, staging) = test_paths(&root);
        let missing = root.path().join("fixtures/missing.zip");
        let directory = root.mkdir("fixtures/folder.zip");

        for (path, label) in [
            (PathBuf::from("relative.zip"), "相对路径"),
            (missing, "不存在的绝对路径"),
            (directory, "目录"),
        ] {
            let error = run_update(
                &MockFetcher::new(),
                &env,
                &offline_options(&aacs, &staging, &path),
            )
            .expect_err(label);
            assert_eq!(error.code(), "KEYDB_OFFLINE_ZIP_INVALID", "{label}");
        }
    }

    // ─── 在线下载（Mock：不联网）──────────────────────────────────────────

    #[test]
    fn online_download_records_change_date_and_attempt_metrics() {
        let root = TempDir::new("keydb-update-online-ok");
        let (env, aacs, staging) = test_paths(&root);
        let body = online_keydb_zip(1000);
        let total = body.len() as u64;
        let fetcher = MockFetcher::new();
        fetcher.push_response(
            200,
            Some(total),
            None,
            Some("application/zip"),
            Some("2026.11.27 06:56:45"),
            body,
            None,
        );

        let outcome =
            run_update(&fetcher, &env, &options_for(&aacs, &staging)).expect("在线 Mock 必须成功");

        assert_eq!(outcome.via, VIA_ONLINE);
        assert_eq!(outcome.change_date.as_deref(), Some("2026.11.27 06:56:45"));
        assert!(outcome.key_lines >= MIN_KEY_LINES);
        // R88：首次即成功 → attempts=1、resumed_from=0。
        assert_eq!(outcome.attempts, 1);
        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(fetcher.request_count(), 1);
        assert!(fs::read(aacs.join(FILE_NAME)).expect("读目标").len() as u64 >= MIN_KEYDB_BYTES);
        // 白名单外的 padding 不落盘。
        assert_eq!(entry_names(&aacs), vec![FILE_NAME.to_string()]);
    }

    #[test]
    fn online_html_content_type_rejected_without_retry() {
        let root = TempDir::new("keydb-update-online-html");
        let (env, aacs, staging) = test_paths(&root);
        let fetcher = MockFetcher::new();
        fetcher.push_response(
            200,
            Some(18),
            None,
            Some("TEXT/HTML; charset=utf-8"),
            None,
            b"<html>login</html>".to_vec(),
            None,
        );

        let error = run_update(&fetcher, &env, &options_for(&aacs, &staging))
            .expect_err("text/html 必须拒绝");
        assert_eq!(error.code(), "KEYDB_HTML_RESPONSE");
        // HTML 是确定性失败：不得重试（否则会浪费 3 次请求/退避）。
        assert_eq!(fetcher.request_count(), 1);
        assert!(!error.is_transient());
        assert!(!aacs.exists(), "失败时不得创建/写入 aacs 目录内容");
    }

    #[test]
    fn online_transport_errors_exhaust_bounded_attempts() {
        let root = TempDir::new("keydb-update-online-transport");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        let fetcher = MockFetcher::new();
        for _ in 0..DOWNLOAD_MAX_ATTEMPTS {
            fetcher.push_error("模拟 DNS/TLS 失败");
        }

        let error = run_update(&fetcher, &env, &options_for(&aacs, &staging))
            .expect_err("传输失败必须耗尽重试");
        assert_eq!(error.code(), "KEYDB_FETCH_FAILED");
        assert_eq!(fetcher.request_count(), DOWNLOAD_MAX_ATTEMPTS as usize);
        assert_eq!(error.attempts(), Some(DOWNLOAD_MAX_ATTEMPTS));
        assert!(error.is_transient());
        assert!(error.is_exhausted());
        assert!(error.to_string().contains("3 次"), "{error}");
        // 失败不覆盖现有文件。
        assert_target_untouched(&aacs, &old);
    }

    #[test]
    fn online_failing_fetcher_is_stable_structured_error() {
        let root = TempDir::new("keydb-update-online-failing");
        let (env, aacs, staging) = test_paths(&root);
        let error =
            run_update(&FailingFetcher, &env, &options_for(&aacs, &staging)).expect_err("传输失败");
        assert_eq!(error.code(), "KEYDB_FETCH_FAILED");
        assert!(!aacs.exists());
    }

    #[test]
    fn online_declared_too_large_rejected_early_without_retry() {
        let root = TempDir::new("keydb-update-online-too-large");
        let (env, aacs, staging) = test_paths(&root);
        let fetcher = MockFetcher::new();
        fetcher.push_truncated_200(MAX_DOWNLOAD_BYTES + 1, b"PK\x03\x04tiny".to_vec(), None);

        let error =
            run_update(&fetcher, &env, &options_for(&aacs, &staging)).expect_err("超限必须拒绝");
        assert_eq!(error.code(), "KEYDB_DOWNLOAD_TOO_LARGE");
        assert_eq!(fetcher.request_count(), 1, "确定性错误不得重试");
        assert!(!aacs.exists());
    }

    #[test]
    fn online_declared_too_small_rejected_early_without_retry() {
        let root = TempDir::new("keydb-update-online-too-small");
        let (env, aacs, staging) = test_paths(&root);
        let fetcher = MockFetcher::new();
        fetcher.push_truncated_200(1024, b"PK\x03\x04tiny".to_vec(), None);

        let error =
            run_update(&fetcher, &env, &options_for(&aacs, &staging)).expect_err("过小必须拒绝");
        assert_eq!(error.code(), "KEYDB_DOWNLOAD_TOO_SMALL");
        assert_eq!(fetcher.request_count(), 1, "确定性错误不得重试");
        assert!(!aacs.exists());
    }

    #[test]
    fn online_truncated_200_exhausts_retries_and_keeps_partial_checked_each_time() {
        let root = TempDir::new("keydb-update-online-truncated");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        let fetcher = MockFetcher::new();
        // 每次声明 6 MiB 但只给 9 字节：每次都被判截断（transient），3 次后耗尽。
        for _ in 0..DOWNLOAD_MAX_ATTEMPTS {
            fetcher.push_truncated_200(6 * 1024 * 1024, b"PK\x03\x04tiny".to_vec(), None);
        }

        let error = run_update(&fetcher, &env, &options_for(&aacs, &staging))
            .expect_err("截断必须耗尽重试");
        assert_eq!(error.code(), "KEYDB_FETCH_FAILED");
        assert!(error.to_string().contains("截断"), "{error}");
        assert_eq!(fetcher.request_count(), DOWNLOAD_MAX_ATTEMPTS as usize);
        // 第 2/3 次请求必须带 Range（从上次已保留的前缀续传）。
        let partial = b"PK\x03\x04tiny".len() as u64;
        let requests = fetcher.requests();
        assert_eq!(requests[1].range, Some(ByteRange::from(partial)));
        assert_eq!(requests[2].range, Some(ByteRange::from(partial)));
        assert_target_untouched(&aacs, &old);
    }

    #[test]
    fn online_mid_body_eof_resumes_with_range_and_succeeds() {
        let root = TempDir::new("keydb-update-online-resume");
        let (env, aacs, staging) = test_paths(&root);
        let body = online_keydb_zip(1000);
        let total = body.len() as u64;
        let cut = (body.len() * 2 / 3) as u64;
        let cut_usize = cut as usize;
        let fetcher = MockFetcher::new();
        // 第 1 次：完整 zip + 正确 Content-Length，但读到 cut 字节后连接中断
        //（等价真机 `io: unexpected end of file`）。
        fetcher.push_truncated_200(total, body.clone(), Some(cut_usize));
        // 第 2 次：服务器支持 Range，返回剩余区间。
        fetcher.push_partial(
            body[cut_usize..].to_vec(),
            ContentRange {
                start: cut,
                end: total - 1,
                total: Some(total),
            },
        );

        let outcome =
            run_update(&fetcher, &env, &options_for(&aacs, &staging)).expect("断点续传必须成功");

        assert_eq!(outcome.via, VIA_ONLINE);
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.resumed_from, cut);
        let requests = fetcher.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].range, None);
        assert_eq!(requests[1].range, Some(ByteRange::from(cut)));
        // 最终写入的必须是完整 zip（前缀 + 区间 = 原文件）。
        assert_eq!(
            fs::read(aacs.join(FILE_NAME)).expect("读目标").len() as u64,
            fixture_keydb(1000).len() as u64
        );
        assert_eq!(entry_names(&aacs), vec![FILE_NAME.to_string()]);
    }

    #[test]
    fn online_server_ignoring_range_200_restarts_from_zero() {
        let root = TempDir::new("keydb-update-online-ignore-range");
        let (env, aacs, staging) = test_paths(&root);
        let body = online_keydb_zip(1000);
        let total = body.len() as u64;
        let cut = (body.len() / 2) as u64;
        let fetcher = MockFetcher::new();
        // 第 1 次：短读（提前 EOF），保留 cut 字节 partial。
        fetcher.push_truncated_200(total, body[..cut as usize].to_vec(), None);
        // 第 2 次：服务器忽略 Range，返回 200 完整资源 → 必须清空 partial 从头重下。
        fetcher.push_zip(body);

        let outcome = run_update(&fetcher, &env, &options_for(&aacs, &staging))
            .expect("忽略 Range 时必须从头重下成功");

        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.resumed_from, 0, "200 重下不得报告续传");
        let requests = fetcher.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].range, Some(ByteRange::from(cut)));
        assert_eq!(
            fs::read(aacs.join(FILE_NAME)).expect("读目标").len() as u64,
            fixture_keydb(1000).len() as u64
        );
    }

    #[test]
    fn online_5xx_retried_then_succeeds() {
        let root = TempDir::new("keydb-update-online-5xx-retry");
        let (env, aacs, staging) = test_paths(&root);
        let fetcher = MockFetcher::new();
        fetcher.push_response(503, None, None, None, None, Vec::new(), None);
        fetcher.push_zip(online_keydb_zip(1000));

        let outcome =
            run_update(&fetcher, &env, &options_for(&aacs, &staging)).expect("5xx 后重试必须成功");
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(fetcher.request_count(), 2);
    }

    #[test]
    fn online_5xx_exhaustion_keeps_stable_http_status_code() {
        let root = TempDir::new("keydb-update-online-5xx-exhausted");
        let (env, aacs, staging) = test_paths(&root);
        let fetcher = MockFetcher::new();
        for _ in 0..DOWNLOAD_MAX_ATTEMPTS {
            fetcher.push_response(503, None, None, None, None, Vec::new(), None);
        }

        let error = run_update(&fetcher, &env, &options_for(&aacs, &staging))
            .expect_err("5xx 重试耗尽必须失败");
        assert_eq!(error.code(), "KEYDB_HTTP_STATUS");
        assert!(error.to_string().contains("503"), "{error}");
        assert_eq!(error.attempts(), Some(DOWNLOAD_MAX_ATTEMPTS));
        assert_eq!(fetcher.request_count(), DOWNLOAD_MAX_ATTEMPTS as usize);
    }

    #[test]
    fn online_content_range_total_too_large_rejected_without_retry() {
        let root = TempDir::new("keydb-update-online-range-too-large");
        let (env, aacs, staging) = test_paths(&root);
        let fetcher = MockFetcher::new();
        fetcher.push_response(
            206,
            Some(9),
            Some(ContentRange {
                start: 0,
                end: 8,
                total: Some(MAX_DOWNLOAD_BYTES + 1),
            }),
            Some("application/zip"),
            None,
            b"PK\x03\x04tiny".to_vec(),
            None,
        );

        let error = run_update(&fetcher, &env, &options_for(&aacs, &staging))
            .expect_err("总长超限必须拒绝");
        assert_eq!(error.code(), "KEYDB_DOWNLOAD_TOO_LARGE");
        assert_eq!(fetcher.request_count(), 1);
    }

    #[test]
    fn online_zip_missing_central_directory_rejected_as_final_gate() {
        let root = TempDir::new("keydb-update-online-bad-central-dir");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        let full = online_keydb_zip(1000);
        // 字节数与 Content-Length 一致，但尾部被裁剪（缺 EOCD 中央目录）：
        // 必须被 zip 完整性门禁拦下，且不重试（重下同一截断资产只会重复失败）。
        let truncated = full[..full.len() - 40].to_vec();
        let fetcher = MockFetcher::new();
        fetcher.push_zip(truncated);

        let error = run_update(&fetcher, &env, &options_for(&aacs, &staging))
            .expect_err("缺中央目录必须拒绝");
        assert_eq!(error.code(), "KEYDB_BAD_ZIP");
        assert_eq!(fetcher.request_count(), 1, "zip 门禁失败不重试");
        assert_target_untouched(&aacs, &old);
        assert!(!aacs.join(BACKUP_FILE_NAME).exists());
    }

    // ─── 备份 / 原子写入失败路径 ─────────────────────────────────────────

    #[test]
    fn backup_failure_keeps_existing_target_untouched() {
        let root = TempDir::new("keydb-update-backup-fail");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# old user KEYDB\n".to_vec();
        write_old_target(&aacs, &old);
        // 用同名目录占住 `.bak`：备份 rename 必然失败 → 必须在写目标前中止。
        fs::create_dir_all(aacs.join(BACKUP_FILE_NAME)).expect("创建 .bak 目录");
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1000));

        let error = run_update(
            &MockFetcher::new(),
            &env,
            &offline_options(&aacs, &staging, &zip_path),
        )
        .expect_err("备份失败必须中止");

        assert_eq!(error.code(), "KEYDB_BACKUP_FAILED");
        assert_target_untouched(&aacs, &old);
        // 没有残留的 `.KEYDB.cfg.bak.bak-*` 临时文件（.bak 目录本身保留）。
        let names = entry_names(&aacs);
        assert!(
            names.iter().all(|name| !name.contains(".bak-")),
            "{names:?}"
        );
    }

    #[test]
    fn atomic_write_failure_cleans_temp_and_keeps_existing_file() {
        let root = TempDir::new("keydb-update-atomic-fail");
        let aacs = root.mkdir("aacs");
        let target = aacs.join(FILE_NAME);
        let source = root.write("new-keydb.cfg", b"new keydb bytes");
        // 目标被同名目录占住：Windows 上 rename 到目录必然失败。
        fs::create_dir_all(&target).expect("创建 KEYDB.cfg 目录");

        let error = write_keydb_atomically(&source, &target).expect_err("rename 到目录必须失败");
        assert_eq!(error.code(), "KEYDB_WRITE_FAILED");
        assert!(target.is_dir(), "原目录保持不变");
        let names = entry_names(&aacs);
        assert!(
            names.iter().all(|name| !name.contains(".new-")),
            "不得残留临时文件：{names:?}"
        );
    }

    // ─── 恢复备份 ────────────────────────────────────────────────────────

    #[test]
    fn restore_backup_replaces_target_and_keeps_backup() {
        let root = TempDir::new("keydb-restore-ok");
        let (env, aacs, staging) = test_paths(&root);
        let restored = fixture_keydb(1100);
        let current = fixture_keydb(1200);
        write_old_target(&aacs, &current);
        fs::write(aacs.join(BACKUP_FILE_NAME), &restored).expect("写 .bak");

        let outcome = restore_keydb_backup_with(&env, &options_for(&aacs, &staging))
            .expect("有备份必须可恢复");

        assert_eq!(outcome.via, VIA_BACKUP);
        assert_eq!(outcome.size, restored.len() as u64);
        assert_eq!(outcome.sha256, downloader::sha256_bytes(&restored));
        assert!(outcome.key_lines >= MIN_KEY_LINES);
        assert_eq!(
            outcome.backup_path,
            Some(aacs.join(BACKUP_FILE_NAME).display().to_string())
        );
        assert_eq!(fs::read(aacs.join(FILE_NAME)).expect("读目标"), restored);
        // 备份文件保留，可重复恢复。
        assert!(aacs.join(BACKUP_FILE_NAME).is_file());
        assert_eq!(
            entry_names(&aacs),
            vec![FILE_NAME.to_string(), BACKUP_FILE_NAME.to_string()]
        );
    }

    #[test]
    fn restore_without_backup_fails() {
        let root = TempDir::new("keydb-restore-missing");
        let (env, aacs, staging) = test_paths(&root);
        let old = b"# current\n".to_vec();
        write_old_target(&aacs, &old);

        let error = restore_keydb_backup_with(&env, &options_for(&aacs, &staging))
            .expect_err("无备份必须失败");
        assert_eq!(error.code(), "KEYDB_BACKUP_MISSING");
        assert_target_untouched(&aacs, &old);
    }

    // ─── 状态（只读）─────────────────────────────────────────────────────

    #[test]
    fn status_reports_metadata_scan_and_backup() {
        let root = TempDir::new("keydb-status");
        let env = ProbeEnv::for_test(root.path());
        let keydb = fixture_keydb(1050);
        root.write("roaming/aacs/KEYDB.cfg", &keydb);
        root.write("roaming/aacs/KEYDB.cfg.bak", b"# previous backup\n");

        let status = status_with(&env);
        assert!(status.found);
        assert_eq!(
            status.path,
            Some(
                root.path()
                    .join("roaming")
                    .join("aacs")
                    .join(FILE_NAME)
                    .display()
                    .to_string()
            )
        );
        assert_eq!(status.source, UPDATE_SOURCE);
        assert!(!status.verified);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(status.source_label.as_deref(), Some("%APPDATA%\\aacs"));
        #[cfg(target_os = "linux")]
        assert_eq!(
            status.source_label.as_deref(),
            Some("$XDG_CONFIG_HOME/aacs（回退 $HOME/.config/aacs）")
        );
        assert_eq!(status.size, Some(keydb.len() as u64));
        assert_eq!(status.sha256, Some(downloader::sha256_bytes(&keydb)));
        assert_eq!(status.key_lines, Some(1050 * 2 + 2));
        assert_eq!(status.change_date.as_deref(), Some("2026.11.01 01:02:03"));
        assert_eq!(status.scan_error, None);
        assert!(status.managed_exists);
        assert_eq!(
            status.backup_size,
            Some(b"# previous backup\n".len() as u64)
        );
        assert!(status.backup_path.is_some());
        assert!(status.modified.is_some());
        assert!(!status.stale, "刚写入的文件不应过期");
    }

    #[test]
    fn status_missing_file_reports_managed_path() {
        let root = TempDir::new("keydb-status-missing");
        let env = ProbeEnv::for_test(root.path());
        let status = status_with(&env);
        assert!(!status.found);
        assert_eq!(status.path, None);
        assert_eq!(status.key_lines, None);
        assert!(!status.managed_exists);
        assert_eq!(
            status.managed_path,
            Some(
                root.path()
                    .join("roaming")
                    .join("aacs")
                    .join(FILE_NAME)
                    .display()
                    .to_string()
            )
        );
        assert_eq!(status.backup_path, None);
    }

    #[test]
    fn env_unavailable_without_app_data() {
        let root = TempDir::new("keydb-env-unavailable");
        let env = ProbeEnv::default(); // app_data/local_app_data 均为 None
        let error = run_update(&MockFetcher::new(), &env, &KeyDbUpdateOptions::default())
            .expect_err("无 %APPDATA% 必须报环境错误");
        assert_eq!(error.code(), "KEYDB_ENV_UNAVAILABLE");
        let _ = root; // 仅确保测试不触碰真实环境
    }

    // ─── R106：`.MakeMKV` 双写（备份/原子写/回读 SHA256/partial/开关）────────────

    #[test]
    fn offline_update_dual_writes_aacs_and_makemkv_with_independent_backup() {
        let root = TempDir::new("keydb-dual-write");
        let (env, aacs, staging) = test_paths(&root);
        let makemkv = root.path().join("makemkv");
        let old_aacs = b"# old aacs KEYDB\n".to_vec();
        let old_makemkv = b"# old MakeMKV FindVUK KEYDB\n".to_vec();
        let own_makemkv_backup = b"# MakeMKV own backup (must stay untouched)\n".to_vec();
        write_old_target(&aacs, &old_aacs);
        root.write("makemkv/KEYDB.cfg", &old_makemkv);
        root.write("makemkv/KEYDB.cfg.bak", &own_makemkv_backup);
        let keydb = fixture_keydb(1200);
        let expected_sha = downloader::sha256_bytes(&keydb);
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1200));

        let outcome = run_update(
            &MockFetcher::new(),
            &env,
            &offline_makemkv_options(&aacs, &staging, &makemkv, &zip_path),
        )
        .expect("双写必须成功");

        // 1) aacs 主目标：内容 + 旧文件 `.bak`（原有语义不变）。
        assert_eq!(fs::read(aacs.join(FILE_NAME)).unwrap(), keydb);
        assert_eq!(fs::read(aacs.join(BACKUP_FILE_NAME)).unwrap(), old_aacs);
        // 2) `.MakeMKV` 兜底目标：内容 + 独立备份名（不覆盖 MakeMKV 自己的备份）。
        assert_eq!(fs::read(makemkv.join(FILE_NAME)).unwrap(), keydb);
        assert_eq!(
            fs::read(makemkv.join(MAKEMKV_BACKUP_FILE_NAME)).unwrap(),
            old_makemkv
        );
        assert_eq!(
            fs::read(makemkv.join(BACKUP_FILE_NAME)).unwrap(),
            own_makemkv_backup,
            "不得覆盖 MakeMKV 自己的备份"
        );
        // 3) 结果 DTO：两目标独立；`partial=false`；同步信息可展示。
        assert!(!outcome.partial);
        assert!(outcome.warnings.is_empty());
        assert!(outcome.makemkv.enabled);
        assert_eq!(outcome.makemkv.status, MAKEMKV_SYNC_SYNCED);
        assert_eq!(
            outcome.makemkv.path,
            Some(makemkv.join(FILE_NAME).display().to_string())
        );
        assert_eq!(outcome.makemkv.size, Some(keydb.len() as u64));
        assert_eq!(
            outcome.makemkv.sha256.as_deref(),
            Some(expected_sha.as_str())
        );
        assert_eq!(
            outcome.makemkv.backup_path,
            Some(makemkv.join(MAKEMKV_BACKUP_FILE_NAME).display().to_string())
        );
        assert!(outcome.makemkv.updated_at.is_some());
        assert!(outcome.message.contains(".MakeMKV"), "{}", outcome.message);
        // 4) 不残留临时文件（`.KEYDB.cfg.new-*` / `.bak-*`）。
        assert_eq!(
            entry_names(&makemkv),
            vec![
                FILE_NAME.to_string(),
                BACKUP_FILE_NAME.to_string(),
                MAKEMKV_BACKUP_FILE_NAME.to_string(),
            ]
        );
    }

    #[test]
    fn makemkv_directory_is_created_when_missing() {
        let root = TempDir::new("keydb-makemkv-mkdir");
        let (env, aacs, staging) = test_paths(&root);
        let makemkv = root.path().join("home").join(".MakeMKV");
        assert!(!makemkv.exists(), "前置：.MakeMKV 不存在");
        let keydb = fixture_keydb(1100);
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1100));

        let outcome = run_update(
            &MockFetcher::new(),
            &env,
            &offline_makemkv_options(&aacs, &staging, &makemkv, &zip_path),
        )
        .expect("目录不存在时应自动创建并同步成功");

        assert!(makemkv.is_dir(), "必须创建 .MakeMKV 目录");
        assert_eq!(fs::read(makemkv.join(FILE_NAME)).unwrap(), keydb);
        assert_eq!(outcome.makemkv.status, MAKEMKV_SYNC_SYNCED);
        assert_eq!(outcome.makemkv.backup_path, None, "首次写入无旧文件可备份");
        assert!(!outcome.partial);
    }

    #[test]
    fn makemkv_sync_disabled_writes_only_aacs() {
        let root = TempDir::new("keydb-makemkv-disabled");
        let (env, aacs, staging) = test_paths(&root);
        let makemkv = root.path().join("makemkv-disabled");
        let keydb = fixture_keydb(1000);
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1000));
        let options = KeyDbUpdateOptions {
            sync_make_mkv: Some(false),
            makemkv_dir: Some(makemkv.clone()),
            ..offline_options(&aacs, &staging, &zip_path)
        };

        let outcome =
            run_update(&MockFetcher::new(), &env, &options).expect("开关关闭时只写 aacs 必须成功");

        assert_eq!(fs::read(aacs.join(FILE_NAME)).unwrap(), keydb);
        assert!(!makemkv.exists(), "开关关闭时不得创建/写入 .MakeMKV");
        assert!(!outcome.makemkv.enabled);
        assert_eq!(outcome.makemkv.status, MAKEMKV_SYNC_SKIPPED);
        assert!(!outcome.partial);
        assert!(
            outcome.message.contains("未同步 .MakeMKV"),
            "{}",
            outcome.message
        );
    }

    #[test]
    fn makemkv_creation_failure_degrades_to_partial_warning() {
        let root = TempDir::new("keydb-makemkv-blocked-dir");
        let (env, aacs, staging) = test_paths(&root);
        let keydb = fixture_keydb(1000);
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1000));
        // 用同名普通文件占住 `.MakeMKV`：create_dir_all 必然失败（模拟权限/占用失败）。
        let blocked = root.write("blocked-makemkv", b"not a directory");
        let options = KeyDbUpdateOptions {
            sync_make_mkv: Some(true),
            makemkv_dir: Some(blocked),
            ..offline_options(&aacs, &staging, &zip_path)
        };

        let outcome = run_update(&MockFetcher::new(), &env, &options)
            .expect("aacs 成功时 .MakeMKV 失败必须仍是成功（partial）");

        // aacs 主目标成功。
        assert_eq!(fs::read(aacs.join(FILE_NAME)).unwrap(), keydb);
        // `.MakeMKV` 失败：partial + 可复制 warning；不 reject。
        assert!(outcome.partial);
        assert_eq!(outcome.makemkv.status, MAKEMKV_SYNC_FAILED);
        assert_eq!(outcome.warnings.len(), 1);
        assert!(
            outcome.warnings[0].starts_with(&format!("[{MAKEMKV_SYNC_FAILED_CODE}]")),
            "{}",
            outcome.warnings[0]
        );
        assert!(
            outcome
                .makemkv
                .error
                .as_deref()
                .is_some_and(|error| { error.contains(MAKEMKV_SYNC_FAILED_CODE) })
        );
        assert!(outcome.message.contains("partial"), "{}", outcome.message);
    }

    #[test]
    fn makemkv_existing_target_is_directory_degrades_to_partial_and_untouched() {
        let root = TempDir::new("keydb-makemkv-target-dir");
        let (env, aacs, staging) = test_paths(&root);
        let keydb = fixture_keydb(1000);
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1000));
        let makemkv = root.mkdir("makemkv-target-dir");
        // `.MakeMKV\KEYDB.cfg` 是目录：拒绝覆盖（备份阶段失败）→ partial，且目录保持原样。
        fs::create_dir_all(makemkv.join(FILE_NAME)).expect("创建同名目录");
        fs::write(makemkv.join(FILE_NAME).join("keep.txt"), b"keep").expect("写占位文件");

        let outcome = run_update(
            &MockFetcher::new(),
            &env,
            &offline_makemkv_options(&aacs, &staging, &makemkv, &zip_path),
        )
        .expect("aacs 成功、.MakeMKV 目标被占用时必须降级为 partial");

        assert_eq!(fs::read(aacs.join(FILE_NAME)).unwrap(), keydb);
        assert!(outcome.partial);
        assert_eq!(outcome.makemkv.status, MAKEMKV_SYNC_FAILED);
        assert!(makemkv.join(FILE_NAME).is_dir(), "同名目录不得被覆盖");
        assert_eq!(
            fs::read(makemkv.join(FILE_NAME).join("keep.txt")).unwrap(),
            b"keep"
        );
        assert!(
            !makemkv.join(MAKEMKV_BACKUP_FILE_NAME).exists(),
            "备份失败时不得生成 .MakeMKV 备份"
        );
    }

    #[test]
    fn makemkv_sync_unavailable_without_user_profile_is_partial() {
        let root = TempDir::new("keydb-makemkv-no-profile");
        let (mut env, aacs, staging) = test_paths(&root);
        env.user_profile = None; // 模拟 %USERPROFILE% 缺失
        let keydb = fixture_keydb(1000);
        let zip_path = root.write("fixtures/keydb.zip", &keydb_zip(1000));
        let options = KeyDbUpdateOptions {
            sync_make_mkv: Some(true),
            makemkv_dir: None,
            ..offline_options(&aacs, &staging, &zip_path)
        };

        let outcome = run_update(&MockFetcher::new(), &env, &options)
            .expect("环境缺失时 .MakeMKV 只降级 warning，aacs 仍成功");

        assert_eq!(fs::read(aacs.join(FILE_NAME)).unwrap(), keydb);
        assert!(outcome.partial);
        assert_eq!(outcome.makemkv.status, MAKEMKV_SYNC_UNAVAILABLE);
        assert!(outcome.makemkv.error.is_some());
    }

    #[test]
    fn write_verify_rejects_sha_mismatch() {
        let root = TempDir::new("keydb-verify-mismatch");
        let aacs = root.mkdir("verify-aacs");
        let source = root.write("verify-source.cfg", &fixture_keydb(3));
        let target = aacs.join(FILE_NAME);

        let error = write_keydb_atomically_verified(&source, &target, "deadbeef")
            .expect_err("回读 SHA256 不一致必须报错");
        assert_eq!(error.code(), "KEYDB_WRITE_FAILED");
        assert!(error.to_string().contains("回读 SHA256"), "{error}");
        // 文档化行为：rename 已完成（目标=候选文件），错误要求上层重试/恢复。
        assert_eq!(fs::read(&target).unwrap(), fs::read(&source).unwrap());
        assert!(
            entry_names(&aacs)
                .iter()
                .all(|name| !name.contains(".new-")),
            "不得残留临时文件"
        );
    }

    #[test]
    fn status_reports_dual_targets_and_sync_switch() {
        let root = TempDir::new("keydb-status-dual");
        let env = ProbeEnv::for_test(root.path());
        let keydb = fixture_keydb(1050);
        root.write("roaming/aacs/KEYDB.cfg", &keydb);
        root.write("home/.MakeMKV/KEYDB.cfg", &keydb);
        root.write("home/.MakeMKV/KEYDB.cfg.blushift.bak", b"# old mkv\n");

        let status = status_with(&env);
        // aacs 目标独立状态。
        assert!(status.makemkv_sync_enabled);
        assert_eq!(status.aacs.status, "ok");
        assert_eq!(
            status.aacs.path,
            Some(
                root.path()
                    .join("roaming")
                    .join("aacs")
                    .join(FILE_NAME)
                    .display()
                    .to_string()
            )
        );
        assert_eq!(status.aacs.size, Some(keydb.len() as u64));
        assert!(status.aacs.updated_at.is_some());
        // `.MakeMKV` 目标独立状态 + 独立备份。
        assert_eq!(status.makemkv.status, "ok");
        assert_eq!(
            status.makemkv.path,
            Some(
                root.path()
                    .join("home")
                    .join(MAKEMKV_DIR_NAME)
                    .join(FILE_NAME)
                    .display()
                    .to_string()
            )
        );
        assert_eq!(status.makemkv.size, Some(keydb.len() as u64));
        assert!(status.makemkv.updated_at.is_some());
        assert_eq!(
            status.makemkv.backup_path,
            Some(
                root.path()
                    .join("home")
                    .join(MAKEMKV_DIR_NAME)
                    .join(MAKEMKV_BACKUP_FILE_NAME)
                    .display()
                    .to_string()
            )
        );
        assert_eq!(
            status.makemkv.backup_size,
            Some(b"# old mkv\n".len() as u64)
        );
        // 旧扁平字段兼容：backupPath 仍指 aacs 的 `.bak`（此处无）。
        assert_eq!(status.backup_path, None);

        // 关闭开关 → status 显示 disabled（aacs 状态不受影响）。
        set_auto_update_settings(
            &env,
            AutoUpdateSettings {
                keydb_sync_make_mkv: false,
                ..AutoUpdateSettings::default()
            },
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        )
        .expect("保存设置");
        let disabled = status_with(&env);
        assert!(!disabled.makemkv_sync_enabled);
        assert_eq!(disabled.makemkv.status, "disabled");
        assert_eq!(disabled.aacs.status, "ok");
    }

    // ─── 解析/错误码稳定性 ───────────────────────────────────────────────

    #[test]
    fn scan_counts_only_structural_lines() {
        let root = TempDir::new("keydb-scan-counts");
        let env = ProbeEnv::for_test(root.path());
        let path = root.write("scan/KEYDB.cfg", &fixture_keydb(3));
        let scan = scan_keydb_file(&path).expect("扫描");
        assert_eq!(scan.entry_lines, 3);
        assert_eq!(scan.global_key_lines, 5); // 2 个全局块 + 每条目 1 个 | V |
        assert_eq!(scan.key_lines, 8);
        assert_eq!(scan.change_date.as_deref(), Some("2026.11.01 01:02:03"));
        assert_eq!(scan.sha256, downloader::sha256_bytes(&fixture_keydb(3)));
        let _ = env;
    }

    #[test]
    fn structural_line_parser_rejects_lookalikes() {
        // 短 disc ID、超长 disc ID、未知 tag、没有 0x 密钥值的全局行都不计数。
        let text = b"# comment\n\
0x1234 = too short\n\
| ZZ 0x00000000000000000000000000000000\n\
| DK no key value here\n\
| M 0x00000000000000000000000000000000 | V 0x00000000000000000000000000000000\n\
0x0123456789abcdef0123456789abcdef01234567 = valid entry\n";
        let scan = scan_keydb_reader(io::Cursor::new(text.to_vec())).expect("扫描");
        assert_eq!(scan.entry_lines, 1);
        assert_eq!(scan.global_key_lines, 1);
    }

    #[test]
    fn error_codes_are_stable() {
        let cases: Vec<(KeyDbUpdateError, &str)> = vec![
            (KeyDbUpdateError::EnvUnavailable, "KEYDB_ENV_UNAVAILABLE"),
            (
                KeyDbUpdateError::OfflineZipInvalid {
                    path: "x".to_string(),
                    reason: "y".to_string(),
                },
                "KEYDB_OFFLINE_ZIP_INVALID",
            ),
            (
                KeyDbUpdateError::FetchFailed {
                    message: "t".to_string(),
                    attempts: DOWNLOAD_MAX_ATTEMPTS,
                },
                "KEYDB_FETCH_FAILED",
            ),
            (
                KeyDbUpdateError::HttpStatus {
                    status: 502,
                    attempts: DOWNLOAD_MAX_ATTEMPTS,
                },
                "KEYDB_HTTP_STATUS",
            ),
            (KeyDbUpdateError::HtmlResponse, "KEYDB_HTML_RESPONSE"),
            (
                KeyDbUpdateError::DownloadTooSmall { size: 1, min: 2 },
                "KEYDB_DOWNLOAD_TOO_SMALL",
            ),
            (
                KeyDbUpdateError::DownloadTooLarge { size: 3, max: 2 },
                "KEYDB_DOWNLOAD_TOO_LARGE",
            ),
            (KeyDbUpdateError::BadZip("z".to_string()), "KEYDB_BAD_ZIP"),
            (
                KeyDbUpdateError::ExtractFailed("e".to_string()),
                "KEYDB_EXTRACT_FAILED",
            ),
            (KeyDbUpdateError::MissingEntry, "KEYDB_MISSING_ENTRY"),
            (
                KeyDbUpdateError::InvalidText("t".to_string()),
                "KEYDB_INVALID_TEXT",
            ),
            (
                KeyDbUpdateError::SizeOutOfRange {
                    size: 1,
                    min: 2,
                    max: 3,
                },
                "KEYDB_SIZE_OUT_OF_RANGE",
            ),
            (
                KeyDbUpdateError::TooFewKeyLines {
                    found: 1,
                    min: 1000,
                },
                "KEYDB_TOO_FEW_KEYS",
            ),
            (
                KeyDbUpdateError::BackupFailed("b".to_string()),
                "KEYDB_BACKUP_FAILED",
            ),
            (
                KeyDbUpdateError::WriteFailed("w".to_string()),
                "KEYDB_WRITE_FAILED",
            ),
            (
                KeyDbUpdateError::BackupMissing(PathBuf::from("x")),
                "KEYDB_BACKUP_MISSING",
            ),
            (KeyDbUpdateError::Io("i".to_string()), "KEYDB_IO"),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code);
            assert!(!error.to_string().is_empty());
        }
    }
}

/// R93：自动更新框架（设置/调度/条件 GET/校验回退/原子替换/状态）离线单测。
///
/// 全部 Mock transport + `TempDir`：不联网、不碰用户目录、不运行外部程序。
#[cfg(test)]
mod auto_update_tests {
    use super::*;
    use crate::cd::offsets;
    use crate::deps::test_support::TempDir;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixed_now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    fn bin_records(items: &[(&str, i32, u32)]) -> Vec<u8> {
        let records: Vec<offsets::HtmlOffsetRecord> = items
            .iter()
            .map(|(name, offset, submissions)| offsets::HtmlOffsetRecord {
                name: (*name).to_string(),
                offset: *offset,
                submissions: *submissions,
                percent: 100,
            })
            .collect();
        offsets::encode_records_to_bin(&records)
    }

    fn bin_response(
        status: u16,
        body: Vec<u8>,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> OffsetBinResponse {
        OffsetBinResponse {
            status,
            etag: etag.map(str::to_string),
            last_modified: last_modified.map(str::to_string),
            content_length: Some(body.len() as u64),
            body,
        }
    }

    #[derive(Default)]
    struct BinMock {
        responses: Mutex<VecDeque<Result<OffsetBinResponse, String>>>,
        requests: Mutex<Vec<(Option<String>, Option<String>)>>,
    }

    impl BinMock {
        fn new(responses: Vec<Result<OffsetBinResponse, String>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        fn last_request(&self) -> (Option<String>, Option<String>) {
            self.requests.lock().unwrap().last().cloned().unwrap()
        }
    }

    impl OffsetsBinFetcher for BinMock {
        fn fetch_bin(
            &self,
            _url: &str,
            etag: Option<&str>,
            last_modified: Option<&str>,
        ) -> Result<OffsetBinResponse, String> {
            self.requests
                .lock()
                .unwrap()
                .push((etag.map(str::to_string), last_modified.map(str::to_string)));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("mock: 没有更多脚本化响应".to_string()))
        }
    }

    #[derive(Default)]
    struct HtmlMock {
        body: Vec<u8>,
        calls: AtomicUsize,
    }

    impl OffsetsHtmlFetcher for HtmlMock {
        fn fetch_html(&self, _url: &str) -> Result<OffsetsHtmlResponse, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(OffsetsHtmlResponse {
                status: 200,
                content_type: Some("text/html; charset=windows-1252".to_string()),
                content_length: Some(self.body.len() as u64),
                body: self.body.clone(),
            })
        }
    }

    fn html_fixture(items: &[(&str, i32, u32)]) -> Vec<u8> {
        let mut html = String::from(
            "<html><body><table><tr><td>CD Drive</td><td>Correction Offset</td>\
             <td>Submitted By</td><td>Percentage Agree</td></tr>",
        );
        for (name, offset, submissions) in items {
            html.push_str(&format!(
                "<tr><td><font>{name}</font></td><td><font>{offset:+}</font></td>\
                 <td><font>{submissions}</font></td><td><font>100%</font></td></tr>"
            ));
        }
        html.push_str(
            "<tr><td><font>DVD - RW</font></td><td><font>[Purged]</font></td>\
             <td><font>0</font></td><td><font>100%</font></td></tr></table></body></html>",
        );
        // 填充到 64 KiB 下限以上（真实页面 1.7 MiB；Mock 只验证下限门禁）。
        while html.len() < 70 * 1024 {
            html.push_str("<!-- padding -->");
        }
        html.into_bytes()
    }

    struct KeyDbMock;

    impl KeyDbFetcher for KeyDbMock {
        fn fetch(
            &self,
            _url: &str,
            _range: Option<ByteRange>,
        ) -> Result<KeyDbFetchResponse, String> {
            Ok(KeyDbFetchResponse {
                status: 200,
                content_length: Some(30 * 1024 * 1024),
                content_range: None,
                content_type: Some("application/zip".to_string()),
                change_date: Some("2026.11.29 01:02:03".to_string()),
                body: Box::new(std::io::Cursor::new(Vec::<u8>::new())),
            })
        }
    }

    fn offset_options(baseline: usize) -> DriveOffsetsUpdateOptions {
        DriveOffsetsUpdateOptions {
            baseline_records: Some(baseline),
            now_unix: Some(1_800_000_000),
            // 单测 fixture 很小（真实 339 KiB）；只覆盖下限，不影响其它门禁。
            min_bytes_override: Some(0),
            ..DriveOffsetsUpdateOptions::default()
        }
    }

    fn delivered_managed(env: &ProbeEnv) -> PathBuf {
        managed_drive_offsets_path(env).expect("测试 env 应有 local/Blushift")
    }

    // ─── 设置 / 调度 ─────────────────────────────────────────────────────

    #[test]
    fn settings_default_on_and_validate_modes_interval_mirror() {
        let settings = AutoUpdateSettings::default();
        // R106 追加需求：默认开启自动安装（KEYDB/DriveOffsets），间隔 7 天。
        assert_eq!(settings.keydb, AutoUpdateMode::Auto);
        assert_eq!(settings.drive_offsets, AutoUpdateMode::Auto);
        assert_eq!(settings.interval_secs, AUTO_UPDATE_INTERVAL_7D_SECS);
        assert_eq!(settings.schema, AUTO_UPDATE_SCHEMA);
        assert_eq!(AutoUpdateMode::default(), AutoUpdateMode::Auto);
        // R106：`.MakeMKV` 兜底同步默认开启（用户实测场景；失败不阻断 aacs）。
        assert!(
            settings.keydb_sync_make_mkv,
            "keydbSyncMakeMkv 默认必须为 true"
        );

        // 非法间隔。
        let too_short = AutoUpdateSettings {
            interval_secs: 10,
            ..AutoUpdateSettings::default()
        };
        assert!(matches!(
            too_short.validated(),
            Err(AutoUpdateSettingsError::InvalidInterval(10))
        ));
        // 非法镜像（明文 HTTP / 凭证 / 片段 / 空白）。
        for url in [
            "http://www.accuraterip.com/driveoffsets.htm",
            "https://user:pass@www.accuraterip.com/x",
            "https://www.accuraterip.com/x#frag",
            "https://www.accuraterip.com/x y",
        ] {
            let settings = AutoUpdateSettings {
                drive_offsets_mirror: Some(url.to_string()),
                ..AutoUpdateSettings::default()
            };
            assert!(
                matches!(
                    settings.validated(),
                    Err(AutoUpdateSettingsError::InvalidMirror(_))
                ),
                "非法镜像应被拒绝：{url}"
            );
        }
        // 合法自定义 HTTPS 镜像 + 空串视为官方源。
        let custom = AutoUpdateSettings {
            drive_offsets: AutoUpdateMode::Auto,
            keydb: AutoUpdateMode::Notify,
            drive_offsets_mirror: Some("https://mirror.example.com/DriveOffsets.bin".to_string()),
            ..AutoUpdateSettings::default()
        }
        .validated()
        .expect("合法设置");
        assert_eq!(custom.keydb, AutoUpdateMode::Notify);
        assert_eq!(
            custom.offsets_source_url(),
            "https://mirror.example.com/DriveOffsets.bin"
        );
        let official = AutoUpdateSettings {
            drive_offsets_mirror: Some("   ".to_string()),
            ..AutoUpdateSettings::default()
        }
        .validated()
        .unwrap();
        assert_eq!(official.drive_offsets_mirror, None);
        assert_eq!(
            official.offsets_source_url(),
            crate::cd::offsets::DEFAULT_OFFSETS_URL
        );
    }

    #[test]
    fn plan_respects_off_interval_and_clock_rollback() {
        // 显式全 off：永不到期（R106 起默认是 Auto，需要显式构造 off）。
        let mut settings = AutoUpdateSettings {
            keydb: AutoUpdateMode::Off,
            drive_offsets: AutoUpdateMode::Off,
            ..AutoUpdateSettings::default()
        };
        let state = AutoUpdateState::default();
        let plan = plan_auto_update(&settings, &state, fixed_now());
        assert!(!plan.keydb_due && !plan.drive_offsets_due);

        // R106 默认（Auto + 7 天）：从未检查 → 到期。
        let plan = plan_auto_update(&AutoUpdateSettings::default(), &state, fixed_now());
        assert!(
            plan.keydb_due && plan.drive_offsets_due,
            "默认 Auto/7d 且从未检查必须到期"
        );
        assert_eq!(plan.interval_secs, AUTO_UPDATE_INTERVAL_7D_SECS);

        settings.keydb = AutoUpdateMode::Auto;
        settings.drive_offsets = AutoUpdateMode::Notify;
        settings.interval_secs = AUTO_UPDATE_INTERVAL_24H_SECS;
        // 从未检查 → 到期。
        let plan = plan_auto_update(&settings, &state, fixed_now());
        assert!(plan.keydb_due && plan.drive_offsets_due);

        // 刚刚检查过 → 未到期。
        let now_unix = unix_seconds(fixed_now()).unwrap();
        let mut checked = AutoUpdateState::default();
        checked.keydb.last_checked_unix = Some(now_unix - 60);
        checked.drive_offsets.last_checked_unix = Some(now_unix - 60);
        let plan = plan_auto_update(&settings, &checked, fixed_now());
        assert!(!plan.keydb_due && !plan.drive_offsets_due);

        // 超过 24h → 到期；7 天间隔下 25h 未到期。
        let mut old = AutoUpdateState::default();
        old.keydb.last_checked_unix = Some(now_unix - 25 * 3600);
        old.drive_offsets.last_checked_unix = Some(now_unix - 8 * 24 * 3600);
        let plan = plan_auto_update(&settings, &old, fixed_now());
        assert!(plan.keydb_due, "25h > 24h 应到期");
        assert!(plan.drive_offsets_due, "8d > 7d 应到期");
        settings.interval_secs = AUTO_UPDATE_INTERVAL_7D_SECS;
        let plan = plan_auto_update(&settings, &old, fixed_now());
        assert!(!plan.keydb_due, "7d 间隔下 25h 不应到期");
        assert!(plan.drive_offsets_due);

        // 时钟回拨（最后检查晚于 now）→ 视为到期（限流交给上次成功时间）。
        let mut future = AutoUpdateState::default();
        future.keydb.last_checked_unix = Some(now_unix + 3600);
        let plan = plan_auto_update(&settings, &future, fixed_now());
        assert!(plan.keydb_due);
    }

    // ─── R106：启动自动检查（默认 Auto/7 天；off 不联网；进程内只触发一次）────

    #[test]
    fn startup_plan_default_is_due_and_off_is_not() {
        let root = TempDir::new("startup-plan");
        let env = ProbeEnv::for_test(root.path());
        // 新装（无 store）→ 默认 Auto + 7 天，从未检查 → 到期。
        let plan = plan_startup_auto_update(&env, fixed_now()).expect("默认设置应到期");
        assert!(plan.keydb_due && plan.drive_offsets_due);
        assert_eq!(plan.interval_secs, AUTO_UPDATE_INTERVAL_7D_SECS);

        // 显式关闭：不到期（off 绝不联网）。
        set_auto_update_settings(
            &env,
            AutoUpdateSettings {
                keydb: AutoUpdateMode::Off,
                drive_offsets: AutoUpdateMode::Off,
                ..AutoUpdateSettings::default()
            },
            fixed_now(),
        )
        .expect("保存 off 设置");
        assert!(plan_startup_auto_update(&env, fixed_now()).is_none());

        // 默认设置但刚检查过（7 天内）→ 不到期。
        let mut store = AutoUpdateStore::default();
        let now_unix = unix_seconds(fixed_now()).unwrap();
        store.state.keydb.last_checked_unix = Some(now_unix - 60);
        store.state.drive_offsets.last_checked_unix = Some(now_unix - 60);
        save_auto_update_store_for(&env, &store).expect("保存状态");
        assert!(plan_startup_auto_update(&env, fixed_now()).is_none());
    }

    #[test]
    fn startup_auto_update_runs_at_most_once_and_never_when_off() {
        let root = TempDir::new("startup-once");
        let env = ProbeEnv::for_test(root.path());
        // 默认到期 → runner 恰好执行一次；第二次调用被门闩拦下。
        let gate = AtomicBool::new(false);
        let calls = Cell::new(0);
        let first = run_startup_auto_update_with(&env, fixed_now(), &gate, || {
            calls.set(calls.get() + 1);
            AutoUpdateRunSummary::default()
        });
        assert!(first.is_some());
        assert_eq!(calls.get(), 1);
        let second = run_startup_auto_update_with(&env, fixed_now(), &gate, || {
            calls.set(calls.get() + 1);
            AutoUpdateRunSummary::default()
        });
        assert!(second.is_none(), "门闩已抢占后不得重复执行");
        assert_eq!(calls.get(), 1);

        // 显式 off：新门闩也不调用 runner（不联网、不写 store）。
        set_auto_update_settings(
            &env,
            AutoUpdateSettings {
                keydb: AutoUpdateMode::Off,
                drive_offsets: AutoUpdateMode::Off,
                ..AutoUpdateSettings::default()
            },
            fixed_now(),
        )
        .expect("保存 off 设置");
        let off_gate = AtomicBool::new(false);
        let off_calls = Cell::new(0);
        let off = run_startup_auto_update_with(&env, fixed_now(), &off_gate, || {
            off_calls.set(off_calls.get() + 1);
            AutoUpdateRunSummary::default()
        });
        assert!(off.is_none());
        assert_eq!(off_calls.get(), 0);
        // 门闩已被本次占住（即使后续改回 Auto，也不会在同一进程内重跑启动检查）。
        assert!(!claim_startup_auto_update(&off_gate));
    }

    #[test]
    fn startup_gate_claims_once_under_concurrency() {
        let gate = AtomicBool::new(false);
        let winners = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    if claim_startup_auto_update(&gate) {
                        winners.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(winners.load(Ordering::SeqCst), 1, "并发只有一个执行者");
    }

    #[test]
    fn store_roundtrip_and_corrupt_file_falls_back_to_default_on() {
        let root = TempDir::new("auto-update-store");
        let env = ProbeEnv::for_test(root.path());
        let mut store = AutoUpdateStore::default();
        store.settings.drive_offsets = AutoUpdateMode::Auto;
        store.state.drive_offsets.records = Some(4_878);
        store.state.drive_offsets.etag = Some("\"v1\"".to_string());
        save_auto_update_store_for(&env, &store).expect("保存设置");
        let (loaded, error) = load_auto_update_store_for(&env);
        assert!(error.is_none());
        assert_eq!(loaded.settings.drive_offsets, AutoUpdateMode::Auto);
        assert_eq!(loaded.state.drive_offsets.records, Some(4_878));
        assert_eq!(loaded.state.drive_offsets.etag.as_deref(), Some("\"v1\""));

        // 旧 store 的显式 off / 24h 原样保留（R106 只改默认值，不做迁移）。
        store.settings.keydb = AutoUpdateMode::Off;
        store.settings.drive_offsets = AutoUpdateMode::Off;
        store.settings.interval_secs = AUTO_UPDATE_INTERVAL_24H_SECS;
        save_auto_update_store_for(&env, &store).expect("保存旧设置");
        let (loaded, error) = load_auto_update_store_for(&env);
        assert!(error.is_none());
        assert_eq!(loaded.settings.keydb, AutoUpdateMode::Off);
        assert_eq!(loaded.settings.drive_offsets, AutoUpdateMode::Off);
        assert_eq!(loaded.settings.interval_secs, AUTO_UPDATE_INTERVAL_24H_SECS);

        // 损坏文件 → 回退默认（R106：Auto/7 天）+ 错误文本（不 panic、不阻塞页面）。
        let path = auto_update_store_path(&env).unwrap();
        fs::write(&path, b"{ not json").unwrap();
        let (fallback, error) = load_auto_update_store_for(&env);
        assert!(error.is_some());
        assert_eq!(fallback.settings.keydb, AutoUpdateMode::Auto);
        assert_eq!(fallback.settings.drive_offsets, AutoUpdateMode::Auto);
        assert_eq!(
            fallback.settings.interval_secs,
            AUTO_UPDATE_INTERVAL_7D_SECS
        );
    }

    // ─── bin 直链主路径（R96）────────────────────────────────────────────

    #[test]
    fn bin_provider_installs_valid_table_backs_up_and_records_sidecar() {
        let root = TempDir::new("auto-offsets-bin");
        let env = ProbeEnv::for_test(root.path());
        let target = delivered_managed(&env);
        let old_bytes = bin_records(&[("PIONEER  - BD-RW   BDR-UD04", 6, 1)]);
        crate::cd::offsets::install_bin_atomically(&old_bytes, &target).expect("旧表");
        let new_bytes = bin_records(&[
            ("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            ("ASUS     - DRW-24B1ST", 6, 10),
            ("TOSHIBA  - SD-C2&1", -54, 7),
        ]);
        let fetcher = BinMock::new(vec![Ok(bin_response(
            200,
            new_bytes.clone(),
            Some("\"v2\""),
            Some("Thu, 29 Oct 2026 00:00:00 GMT"),
        ))]);
        let settings = AutoUpdateSettings::default();
        let outcome = update_drive_offsets_bin_with(&fetcher, &env, &settings, &offset_options(3))
            .expect("合法 bin 应安装");
        assert!(outcome.installed);
        assert_eq!(outcome.records, 3);
        assert_eq!(outcome.previous_records, Some(1));
        assert_eq!(outcome.source, "accurateripBin");
        assert_eq!(outcome.snapshot_date.as_deref(), Some("2026-10-29"));
        assert_eq!(outcome.etag.as_deref(), Some("\"v2\""));
        assert_eq!(fs::read(&target).unwrap(), new_bytes);
        assert!(crate::cd::offsets::table_backup_path(&target).is_file());
        // sidecar：来源 autoSynced + 快照日期 + URL。
        let meta = crate::cd::offsets::load_table_meta(&target).expect("sidecar");
        assert_eq!(
            meta.origin,
            crate::cd::offsets::OffsetTableOrigin::AutoSynced
        );
        assert_eq!(meta.records, 3);
        assert_eq!(meta.snapshot_date.as_deref(), Some("2026-10-29"));
        assert_eq!(meta.source_url.as_deref(), Some(DEFAULT_OFFSETS_BIN_URL));
        // 首次请求无语义验证器。
        assert_eq!(fetcher.last_request(), (None, None));
    }

    #[test]
    fn bin_provider_conditional_get_304_skips_download_and_keeps_validators() {
        let root = TempDir::new("auto-offsets-304");
        let env = ProbeEnv::for_test(root.path());
        let target = delivered_managed(&env);
        let bytes = bin_records(&[
            ("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            ("ASUS     - DRW-24B1ST", 6, 10),
            ("TOSHIBA  - SD-C2&1", -54, 7),
        ]);
        crate::cd::offsets::install_bin_atomically(&bytes, &target).expect("已有表");
        let fetcher = BinMock::new(vec![Ok(bin_response(
            304,
            Vec::new(),
            Some("\"same\""),
            Some("Thu, 29 Oct 2026 00:00:00 GMT"),
        ))]);
        let mut options = offset_options(3);
        options.etag = Some("\"same\"".to_string());
        options.last_modified = Some("Thu, 29 Oct 2026 00:00:00 GMT".to_string());
        let outcome =
            update_drive_offsets_bin_with(&fetcher, &env, &AutoUpdateSettings::default(), &options)
                .expect("304 应成功返回未修改");
        assert!(outcome.not_modified);
        assert!(!outcome.installed);
        assert_eq!(outcome.records, 3, "304 时沿用本地表记录数");
        assert_eq!(
            fetcher.last_request(),
            (
                Some("\"same\"".to_string()),
                Some("Thu, 29 Oct 2026 00:00:00 GMT".to_string())
            ),
            "条件 GET 必须带 If-None-Match/If-Modified-Since"
        );
        // 文件未被重写，也没有新增备份。
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert!(!crate::cd::offsets::table_backup_path(&target).exists());
    }

    #[test]
    fn bin_provider_200_unchanged_content_does_not_rewrite_file() {
        let root = TempDir::new("auto-offsets-unchanged");
        let env = ProbeEnv::for_test(root.path());
        let target = delivered_managed(&env);
        let bytes = bin_records(&[
            ("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            ("ASUS     - DRW-24B1ST", 6, 10),
            ("TOSHIBA  - SD-C2&1", -54, 7),
        ]);
        crate::cd::offsets::install_bin_atomically(&bytes, &target).expect("已有表");
        let fetcher = BinMock::new(vec![Ok(bin_response(
            200,
            bytes.clone(),
            Some("\"v3\""),
            None,
        ))]);
        let outcome = update_drive_offsets_bin_with(
            &fetcher,
            &env,
            &AutoUpdateSettings::default(),
            &offset_options(3),
        )
        .expect("内容未变应视为未修改");
        assert!(outcome.not_modified);
        assert!(!outcome.installed);
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert!(!crate::cd::offsets::table_backup_path(&target).exists());
    }

    #[test]
    fn bin_provider_rejects_bad_bytes_and_keeps_old_table() {
        let root = TempDir::new("auto-offsets-bad-bin");
        let env = ProbeEnv::for_test(root.path());
        let target = delivered_managed(&env);
        let old = bin_records(&[("PIONEER  - BD-RW   BDR-UD04", 667, 255)]);
        crate::cd::offsets::install_bin_atomically(&old, &target).expect("旧表");
        // 长度不是 69 的倍数。
        let mut bad = bin_records(&[("PIONEER  - BD-RW   BDR-UD04", 667, 255)]);
        bad.push(0);
        let fetcher = BinMock::new(vec![Ok(bin_response(200, bad, None, None))]);
        let error = update_drive_offsets_bin_with(
            &fetcher,
            &env,
            &AutoUpdateSettings::default(),
            &offset_options(1),
        )
        .expect_err("坏 bin 必须拒绝");
        assert!(
            error.code() == "OFFSETS_BIN_INVALID" || error.code() == "OFFSETS_HTML_TOO_SMALL",
            "{}",
            error.code()
        );
        assert_eq!(fs::read(&target).unwrap(), old, "失败必须保留旧表");
        // 记录数低于基线 90%。
        let fetcher = BinMock::new(vec![Ok(bin_response(
            200,
            bin_records(&[("PIONEER  - BD-RW   BDR-UD04", 667, 255)]),
            None,
            None,
        ))]);
        let error = update_drive_offsets_bin_with(
            &fetcher,
            &env,
            &AutoUpdateSettings::default(),
            &offset_options(10),
        )
        .expect_err("记录数不足必须拒绝");
        assert_eq!(error.code(), "OFFSETS_VALIDATION_FAILED");
        assert_eq!(fs::read(&target).unwrap(), old);
    }

    #[test]
    fn bin_provider_dry_run_validates_without_installing() {
        let root = TempDir::new("auto-offsets-dry-run");
        let env = ProbeEnv::for_test(root.path());
        let target = delivered_managed(&env);
        let bytes = bin_records(&[
            ("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            ("ASUS     - DRW-24B1ST", 6, 10),
            ("TOSHIBA  - SD-C2&1", -54, 7),
        ]);
        let fetcher = BinMock::new(vec![Ok(bin_response(200, bytes, None, None))]);
        let mut options = offset_options(3);
        options.dry_run = true;
        let outcome =
            update_drive_offsets_bin_with(&fetcher, &env, &AutoUpdateSettings::default(), &options)
                .expect("仅提醒模式应成功");
        assert!(outcome.dry_run);
        assert!(!outcome.installed);
        assert_eq!(outcome.records, 3);
        assert!(!target.exists(), "仅提醒模式不得写盘");
    }

    // ─── 调度器（Mock transport）─────────────────────────────────────────

    fn scheduler_store(
        keydb_mode: AutoUpdateMode,
        offsets_mode: AutoUpdateMode,
    ) -> AutoUpdateStore {
        let mut store = AutoUpdateStore::default();
        store.settings.keydb = keydb_mode;
        store.settings.drive_offsets = offsets_mode;
        store.settings.interval_secs = AUTO_UPDATE_INTERVAL_24H_SECS;
        store
    }

    fn run_options_with_baseline(baseline: usize) -> AutoUpdateRunOptions {
        AutoUpdateRunOptions {
            offsets: offset_options(baseline),
            ..AutoUpdateRunOptions::default()
        }
    }

    #[test]
    fn scheduler_off_never_touches_network() {
        let root = TempDir::new("auto-sched-off");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbMock;
        let bins = BinMock::new(Vec::new());
        let html = HtmlMock::default();
        let mut store = scheduler_store(AutoUpdateMode::Off, AutoUpdateMode::Off);
        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options_with_baseline(3),
        );
        assert!(summary.results.is_empty(), "全 off 时不得有组件检查");
        assert_eq!(bins.calls(), 0, "off 时不得联网请求 bin");
        assert_eq!(html.calls.load(Ordering::SeqCst), 0);
        assert!(!delivered_managed(&env).exists());
    }

    // ─── D3：run 组件作用域 ───────────────────────────────────────────────

    #[test]
    fn auto_update_scope_parsing_and_labels() {
        assert_eq!(
            AutoUpdateScope::for_component("keydb"),
            Some(AutoUpdateScope::KEYDB)
        );
        assert_eq!(
            AutoUpdateScope::for_component("driveOffsets"),
            Some(AutoUpdateScope::DRIVE_OFFSETS)
        );
        assert_eq!(AutoUpdateScope::for_component("unknown"), None);
        assert_eq!(AutoUpdateScope::for_component(""), None);
        assert!(AutoUpdateScope::default().is_all(), "默认作用域必须是全部组件");
        assert!(!AutoUpdateScope::KEYDB.is_all());
        assert!(!AutoUpdateScope::DRIVE_OFFSETS.is_all());
        assert!(!AutoUpdateScope::KEYDB.is_empty());
        assert!(AutoUpdateScope {
            keydb: false,
            drive_offsets: false,
        }
        .is_empty());
        assert_eq!(AutoUpdateScope::ALL.label(), "全部组件");
        assert_eq!(AutoUpdateScope::KEYDB.label(), "KEYDB");
        assert_eq!(AutoUpdateScope::DRIVE_OFFSETS.label(), "DriveOffsets");
    }

    #[test]
    fn scheduler_scope_keydb_only_skips_drive_offsets() {
        let root = TempDir::new("auto-sched-scope-keydb");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbMock;
        let bins = BinMock::new(Vec::new());
        let html = HtmlMock::default();
        // 两组件都开启 + force：若未按作用域收窄，会同时请求 KEYDB 与 DriveOffsets。
        let mut store = scheduler_store(AutoUpdateMode::Notify, AutoUpdateMode::Auto);
        let mut options = run_options_with_baseline(3);
        options.components = AutoUpdateScope::KEYDB;
        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &options,
        );
        assert_eq!(summary.results.len(), 1, "作用域只应检查 KEYDB");
        assert_eq!(summary.results[0].component, AUTO_UPDATE_KEYDB);
        assert_eq!(bins.calls(), 0, "KEYDB 作用域不得请求 DriveOffsets");
        assert_eq!(html.calls.load(Ordering::SeqCst), 0);
        assert!(
            store.state.drive_offsets.last_checked_at.is_none(),
            "作用域外组件状态不得被写"
        );
        assert!(store.state.keydb.last_checked_at.is_some());
        assert!(
            summary.message.contains("KEYDB"),
            "文案应点名作用域组件：{}",
            summary.message
        );
    }

    #[test]
    fn scheduler_scope_drive_offsets_only_skips_keydb() {
        let root = TempDir::new("auto-sched-scope-offsets");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbMock;
        let bytes = bin_records(&[("PIONEER  - BD-RW   BDR-UD04", 667, 255)]);
        let bins = BinMock::new(vec![Ok(bin_response(200, bytes, None, None))]);
        let html = HtmlMock::default();
        // KEYDB=auto（若未收窄会尝试下载 KEYDB），作用域只允许 DriveOffsets。
        let mut store = scheduler_store(AutoUpdateMode::Auto, AutoUpdateMode::Notify);
        let mut options = run_options_with_baseline(1);
        options.components = AutoUpdateScope::DRIVE_OFFSETS;
        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &options,
        );
        assert_eq!(summary.results.len(), 1, "作用域只应检查 DriveOffsets");
        assert_eq!(summary.results[0].component, AUTO_UPDATE_DRIVE_OFFSETS);
        assert_eq!(bins.calls(), 1, "DriveOffsets 应正常检查一次");
        assert!(
            store.state.keydb.last_checked_at.is_none(),
            "KEYDB 不在作用域内：不得检查/写状态"
        );
        assert!(store.state.keydb.version.is_none());
        assert!(
            summary.message.contains("DriveOffsets"),
            "文案应点名作用域组件：{}",
            summary.message
        );
    }

    #[test]
    fn scheduler_notify_validates_but_does_not_install() {
        let root = TempDir::new("auto-sched-notify");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbMock;
        let bytes = bin_records(&[
            ("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            ("ASUS     - DRW-24B1ST", 6, 10),
            ("TOSHIBA  - SD-C2&1", -54, 7),
        ]);
        let bins = BinMock::new(vec![Ok(bin_response(200, bytes, None, None))]);
        let html = HtmlMock::default();
        let mut store = scheduler_store(AutoUpdateMode::Off, AutoUpdateMode::Notify);
        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options_with_baseline(3),
        );
        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].component, AUTO_UPDATE_DRIVE_OFFSETS);
        assert_eq!(summary.results[0].action, "available");
        assert!(!summary.results[0].installed);
        assert!(store.state.drive_offsets.update_available);
        assert!(!delivered_managed(&env).exists(), "仅提醒不得安装");
        // 状态已持久化。
        let (loaded, error) = load_auto_update_store_for(&env);
        assert!(error.is_none());
        assert!(loaded.state.drive_offsets.update_available);
        assert_eq!(loaded.state.drive_offsets.records, Some(3));
    }

    #[test]
    fn scheduler_auto_installs_persists_state_and_second_run_gets_304() {
        let root = TempDir::new("auto-sched-auto");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbMock;
        let bytes = bin_records(&[
            ("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            ("ASUS     - DRW-24B1ST", 6, 10),
            ("TOSHIBA  - SD-C2&1", -54, 7),
        ]);
        let bins = BinMock::new(vec![
            Ok(bin_response(200, bytes.clone(), Some("\"v1\""), None)),
            Ok(bin_response(
                304,
                Vec::new(),
                Some("\"v1\""),
                Some("Thu, 29 Oct 2026 00:00:00 GMT"),
            )),
        ]);
        let html = HtmlMock::default();
        let mut store = scheduler_store(AutoUpdateMode::Off, AutoUpdateMode::Auto);
        let first = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options_with_baseline(3),
        );
        assert_eq!(first.results.len(), 1);
        assert_eq!(first.results[0].action, "updated");
        assert!(first.results[0].installed);
        let target = delivered_managed(&env);
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert_eq!(store.state.drive_offsets.etag.as_deref(), Some("\"v1\""));
        assert_eq!(store.state.drive_offsets.records, Some(3));
        assert_eq!(
            store.state.drive_offsets.source.as_deref(),
            Some("accurateripBin")
        );
        let (loaded, _) = load_auto_update_store_for(&env);
        assert_eq!(loaded.state.drive_offsets.records, Some(3));
        assert!(store.state.drive_offsets.last_success_at.is_some());

        // 第二次：状态里的 ETag 作为条件 GET，服务器 304 → 不下载/不替换。
        let second = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now() + Duration::from_secs(3600),
            true,
            &run_options_with_baseline(3),
        );
        assert_eq!(second.results.len(), 1);
        assert_eq!(second.results[0].action, "checked", "304 应视为已检查未变");
        assert_eq!(
            bins.last_request().0.as_deref(),
            Some("\"v1\""),
            "第二次必须携带 If-None-Match"
        );
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert!(store.state.drive_offsets.not_modified);
        assert!(!store.state.drive_offsets.update_available);
    }

    #[test]
    fn scheduler_falls_back_to_html_when_bin_download_fails() {
        let root = TempDir::new("auto-sched-fallback");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbMock;
        let bins = BinMock::new(vec![Err("mock: TLS 失败".to_string())]);
        let html = HtmlMock {
            body: html_fixture(&[
                ("PIONEER  - BD-RW   BDR-UD04", 667, 255),
                ("ASUS     - DRW-24B1ST", 6, 10),
                ("TOSHIBA  - SD-C2&1", -54, 7),
            ]),
            calls: AtomicUsize::new(0),
        };
        let mut store = scheduler_store(AutoUpdateMode::Off, AutoUpdateMode::Auto);
        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options_with_baseline(3),
        );
        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].action, "updated");
        assert_eq!(bins.calls(), 1);
        assert_eq!(html.calls.load(Ordering::SeqCst), 1, "bin 失败应回退 HTML");
        assert!(delivered_managed(&env).is_file());
        assert_eq!(
            store.state.drive_offsets.source.as_deref(),
            Some("accurateripPublicTable")
        );
        assert!(summary.results[0].installed);
    }

    #[test]
    fn scheduler_keydb_notify_only_reads_headers() {
        let root = TempDir::new("auto-sched-keydb-notify");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbMock;
        let bins = BinMock::new(Vec::new());
        let html = HtmlMock::default();
        let mut store = scheduler_store(AutoUpdateMode::Notify, AutoUpdateMode::Off);
        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options_with_baseline(3),
        );
        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].component, AUTO_UPDATE_KEYDB);
        assert_eq!(summary.results[0].action, "available");
        assert!(!summary.results[0].installed);
        assert!(store.state.keydb.update_available);
        assert_eq!(
            store.state.keydb.version.as_deref(),
            Some("2026.11.29 01:02:03")
        );
    }

    // ─── R106：KEYDB 自动更新 → aacs + `.MakeMKV` 双写 ─────────────────────

    /// 在线 KEYDB zip Mock：返回一份合法社区库资产（通过体积/zip/语义门禁，零网络）。
    struct KeyDbZipMock {
        body: Vec<u8>,
    }

    impl KeyDbFetcher for KeyDbZipMock {
        fn fetch(
            &self,
            _url: &str,
            _range: Option<ByteRange>,
        ) -> Result<KeyDbFetchResponse, String> {
            Ok(KeyDbFetchResponse {
                status: 200,
                content_length: Some(self.body.len() as u64),
                content_range: None,
                content_type: Some("application/zip".to_string()),
                change_date: Some("2026.11.29 01:02:03".to_string()),
                body: Box::new(std::io::Cursor::new(self.body.clone())),
            })
        }
    }

    fn keydb_run_options(makemkv_dir: Option<PathBuf>, sync: Option<bool>) -> AutoUpdateRunOptions {
        AutoUpdateRunOptions {
            offsets: offset_options(3),
            keydb: KeyDbUpdateOptions {
                makemkv_dir,
                sync_make_mkv: sync,
                ..KeyDbUpdateOptions::default()
            },
            ..AutoUpdateRunOptions::default()
        }
    }

    #[test]
    fn scheduler_keydb_auto_update_dual_writes_makemkv() {
        let root = TempDir::new("auto-sched-keydb-dual");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbZipMock {
            body: online_keydb_zip(1000),
        };
        let bins = BinMock::new(Vec::new());
        let html = HtmlMock::default();
        let mut store = scheduler_store(AutoUpdateMode::Auto, AutoUpdateMode::Off);
        let makemkv_dir = root.path().join("home").join(".MakeMKV");
        let run_options = keydb_run_options(Some(makemkv_dir.clone()), None);

        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options,
        );

        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].component, AUTO_UPDATE_KEYDB);
        assert_eq!(summary.results[0].action, "updated");
        assert!(summary.results[0].installed);
        assert_eq!(
            summary.results[0].makemkv_sync_status.as_deref(),
            Some(MAKEMKV_SYNC_SYNCED)
        );
        // 两个目标都写入且内容一致（同一 SHA256/字节）。
        let aacs_target = env.app_data.as_ref().unwrap().join("aacs").join(FILE_NAME);
        let mkv_target = makemkv_dir.join(FILE_NAME);
        assert!(aacs_target.is_file(), "aacs 主目标必须写入");
        assert!(mkv_target.is_file(), ".MakeMKV 兜底目标必须写入");
        assert_eq!(
            fs::read(&aacs_target).unwrap(),
            fs::read(&mkv_target).unwrap()
        );
        // 状态持久化（自动更新状态页可展示 `.MakeMKV` 同步结果）。
        assert_eq!(
            store.state.keydb.makemkv_sync_status.as_deref(),
            Some(MAKEMKV_SYNC_SYNCED)
        );
        let (loaded, error) = load_auto_update_store_for(&env);
        assert!(error.is_none());
        assert_eq!(
            loaded.state.keydb.makemkv_sync_status.as_deref(),
            Some(MAKEMKV_SYNC_SYNCED)
        );
    }

    #[test]
    fn scheduler_keydb_auto_update_respects_makemkv_sync_switch() {
        let root = TempDir::new("auto-sched-keydb-disabled");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbZipMock {
            body: online_keydb_zip(1000),
        };
        let bins = BinMock::new(Vec::new());
        let html = HtmlMock::default();
        let mut store = scheduler_store(AutoUpdateMode::Auto, AutoUpdateMode::Off);
        store.settings.keydb_sync_make_mkv = false;
        let makemkv_dir = root.path().join("home").join(".MakeMKV");
        // run_options 不注入开关 → 调度器必须使用持久化设置（false）。
        let run_options = keydb_run_options(Some(makemkv_dir.clone()), None);

        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options,
        );

        assert_eq!(summary.results[0].action, "updated");
        assert_eq!(
            summary.results[0].makemkv_sync_status.as_deref(),
            Some(MAKEMKV_SYNC_SKIPPED)
        );
        assert!(
            !makemkv_dir.join(FILE_NAME).exists(),
            "开关关闭时自动更新不得写 .MakeMKV"
        );
        assert!(
            env.app_data
                .as_ref()
                .unwrap()
                .join("aacs")
                .join(FILE_NAME)
                .is_file()
        );
    }

    #[test]
    fn scheduler_keydb_auto_update_partial_when_makemkv_blocked() {
        let root = TempDir::new("auto-sched-keydb-partial");
        let env = ProbeEnv::for_test(root.path());
        let keydb = KeyDbZipMock {
            body: online_keydb_zip(1000),
        };
        let bins = BinMock::new(Vec::new());
        let html = HtmlMock::default();
        let mut store = scheduler_store(AutoUpdateMode::Auto, AutoUpdateMode::Off);
        // 同名文件占住 `.MakeMKV`：同步失败 → 仍是 updated（aacs 成功）+ warning。
        let blocked = root.write("blocked-makemkv", b"not a directory");
        let run_options = keydb_run_options(Some(blocked), Some(true));

        let summary = run_due_auto_updates_with_options(
            &keydb,
            &bins,
            &html,
            &env,
            &mut store,
            fixed_now(),
            true,
            &run_options,
        );

        assert_eq!(
            summary.results[0].action, "updated",
            "aacs 成功仍算更新成功"
        );
        assert!(summary.results[0].installed);
        assert_eq!(
            summary.results[0].makemkv_sync_status.as_deref(),
            Some(MAKEMKV_SYNC_FAILED)
        );
        assert!(
            summary.results[0]
                .makemkv_sync_error
                .as_deref()
                .is_some_and(|error| error.contains(MAKEMKV_SYNC_FAILED_CODE))
        );
        assert!(summary.results[0].message.contains("partial"));
        assert!(
            env.app_data
                .as_ref()
                .unwrap()
                .join("aacs")
                .join(FILE_NAME)
                .is_file()
        );
    }
}

/// Linux 专属：XDG 配置目录 / `$HOME/.config` 回退 / `$HOME/.MakeMKV` 双写目标。
#[cfg(all(test, not(windows)))]
mod linux_tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    #[test]
    fn linux_keydb_paths_follow_xdg_and_home_conventions() {
        let root = TempDir::new("keydb-linux-paths");
        let home = root.path().join("home");
        let xdg = root.path().join("xdg-config");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg).unwrap();

        let mut env = ProbeEnv::for_test(root.path());
        env.app_data = Some(xdg.clone());
        env.user_profile = Some(home.clone());

        let found_candidates = candidates(&env);
        let first = found_candidates.first().expect("至少应有 XDG 候选");
        assert_eq!(first.0, KeyDbSource::AppDataAacs);
        assert_eq!(first.1, xdg.join("aacs").join(FILE_NAME),
            "Linux 主路径必须是 $XDG_CONFIG_HOME/aacs/KEYDB.cfg");
        assert_eq!(
            resolve_aacs_dir(&env, &KeyDbUpdateOptions::default()).unwrap(),
            xdg.join("aacs")
        );
        assert_eq!(
            resolve_makemkv_dir(&env, &KeyDbUpdateOptions::default()),
            Some(home.join(MAKEMKV_DIR_NAME))
        );

        // `app_data` 缺失（只注入了 HOME）→ 标准 `$HOME/.config/aacs` 回退。
        let mut fallback_env = ProbeEnv::for_test(root.path());
        fallback_env.app_data = None;
        fallback_env.user_profile = Some(home.clone());
        let fallback_first = candidates(&fallback_env)
            .into_iter()
            .next()
            .expect("至少应有 HOME 候选");
        assert_eq!(fallback_first.0, KeyDbSource::AppDataAacs);
        assert_eq!(
            fallback_first.1,
            home.join(".config").join("aacs").join(FILE_NAME)
        );
        assert_eq!(
            resolve_aacs_dir(&fallback_env, &KeyDbUpdateOptions::default()).unwrap(),
            home.join(".config").join("aacs")
        );

        // 真实文件被探测（只读元数据，不解析内容）。
        let aacs_dir = xdg.join("aacs");
        std::fs::create_dir_all(&aacs_dir).unwrap();
        std::fs::write(aacs_dir.join(FILE_NAME), b"stub-keydb").unwrap();
        let located = locate(&env).expect("XDG 下的 KEYDB 应被定位");
        assert_eq!(located.path, aacs_dir.join(FILE_NAME));
        assert_eq!(located.source, KeyDbSource::AppDataAacs);
    }
}
