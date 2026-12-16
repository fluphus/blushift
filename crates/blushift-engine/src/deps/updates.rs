//! 依赖更新检查 + 更新频道设置（R68）。
//!
//! 本模块只做**检查**，不安装、不写 manifest：
//! - `deps_check_updates` 命令对 4 个可更新组件查询上游最新 release：
//!   mpv（GitHub `mpv-player/mpv`）、cyanrip（GitHub `cyanreg/cyanrip`）、
//!   flac（Xiph releases 目录）、JRE8（Adoptium API v3）；
//! - 解析最新 tag/asset 名/大小/官方 digest（GitHub asset `digest`、Adoptium `checksum` 优先；
//!   GitHub 无 digest 时尝试同 release 的 `.sha256` 资产；Xiph 不提供官方校验和 → `None`）；
//! - 与 `deps-lock.json` 固定版本比较，返回当前/最新/来源/digest/`channelEligible`；
//! - 结果缓存 **24h**（`<Blushift>\cache\deps-updates.json`），重复点按不重复请求；
//! - 离线/限流/解析失败 → 结构化错误（`UpdateCheckError`）而不是 reject：依赖页照常渲染，
//!   顶部显示可复制的诊断条；若磁盘上有上次成功缓存则回退展示并标记 `fromCache`。
//!
//! 安全边界：
//! - 只访问上游**只读** HTTPS API/目录索引（通过 [`HttpFetcher`] 抽象，单测全 Mock、零网络）；
//! - 不下载安装资产（检查只读 JSON/HTML）；不执行任何外部程序；不访问光驱；
//! - 最新版本/URL/digest **永远由后端解析**，命令层不接受前端传入的 URL（见 `deps::latest`）。
//!
//! 频道设置持久化在 `<Blushift>\settings.json`（`%LOCALAPPDATA%\Blushift\settings.json`，
//! 原子写入；默认 `stable`）。开启 `latest` 必须由用户在 UI 二次确认后显式调用
//! `deps_set_update_channel(confirmed=true)`。

use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::deps::downloader::HttpFetcher;
use crate::deps::manifest::{self, InstallChannel};
use crate::deps::version::{self, Version};

// ─── 常量 ─────────────────────────────────────────────────────────────────

/// 更新频道设置文件名（位于 `<Blushift>` 根；与 deps 根同级）。
pub const SETTINGS_FILE_NAME: &str = "settings.json";
/// 设置文件 schema（不兼容变更时递增，读到未知版本按损坏处理并回退默认值）。
pub const SETTINGS_SCHEMA: u32 = 1;
/// 更新检查缓存文件名（位于 `<Blushift>\cache\`）。
pub const UPDATES_CACHE_FILE_NAME: &str = "deps-updates.json";
/// 更新检查缓存 schema。
pub const UPDATE_CACHE_SCHEMA: u32 = 1;
/// 更新检查缓存有效期：24 小时（任务书要求；过期后再次点击才重新请求上游）。
pub const UPDATE_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
/// 单次更新检查响应体上限（GitHub release JSON 通常 < 200 KiB；防恶意/异常大响应）。
pub const MAX_UPDATE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// `fetch_text` 最多尝试次数（含首次；R88：仅 transient 错误重试）。
pub const FETCH_MAX_ATTEMPTS: u32 = 3;
/// `fetch_text` 重试基础退避（线性递增：base × 已尝试次数；单测注入零延迟）。
pub const FETCH_RETRY_DELAY: Duration = Duration::from_millis(200);
/// 生产 User-Agent 由下载器统一设置（GitHub 要求可识别 UA）。
pub const GITHUB_MPV_LATEST_API: &str =
    "https://api.github.com/repos/mpv-player/mpv/releases/latest";
/// cyanrip 上游 release API。
pub const GITHUB_CYANRIP_LATEST_API: &str =
    "https://api.github.com/repos/cyanreg/cyanrip/releases/latest";
/// Adoptium/AQAvit API：Temurin 8 JRE x64 Windows 最新版本。
pub const ADOPTIUM_JRE8_LATEST_API: &str = "https://api.adoptium.net/v3/assets/latest/8/hotspot\
     ?architecture=x64&image_type=jre&os=windows&vendor=eclipse&project=jdk";
/// Xiph flac releases 目录（HTML 索引；无官方 JSON API / SHA256）。
pub const XIPH_FLAC_RELEASES_URL: &str = "https://downloads.xiph.org/releases/flac/";
/// Xiph releases 的下载基地址（目录索引里的相对链接拼到这里）。
pub const XIPH_FLAC_DOWNLOAD_BASE: &str = "https://downloads.xiph.org/releases/flac/";

/// 可「检查更新 / 走 latest 频道」的组件（顺序即 UI 展示顺序）。
pub const UPDATE_COMPONENT_IDS: [&str; 4] = ["mpv", "jre8", "cyanrip", "flac"];

/// 组件是否支持 latest 实验频道。
pub fn is_latest_eligible(id: &str) -> bool {
    UPDATE_COMPONENT_IDS.contains(&id)
}

/// 组件显示名（更新列表用；未知回退 `未知组件`）。
///
/// 与依赖页卡片/安装状态一致：只写源包/发行包名字，不附加括号说明。
pub fn component_display_name(id: &str) -> &'static str {
    match id {
        "mpv" => "mpv",
        "jre8" => "Temurin JRE 8",
        "cyanrip" => "cyanrip",
        "flac" => "flac",
        _ => "未知组件",
    }
}

/// 实验频道的风险提示（后端返回给前端；UI 二次确认文案必须包含该句）。
pub const LATEST_CHANNEL_RISK_TEXT: &str = "上游新版本可能破坏 BD-J 菜单、CD 抓取或光驱读取；latest 频道仅在愿意承担风险时使用。\
     安装前会做兼容性冒烟（PE x64 / --version / 必需文件 / 压缩包白名单 / jar 匹配），\
     硬性失败不会启用新版本并保留原有安装，可随时「回滚到 stable」。";

// ─── 设置持久化 ───────────────────────────────────────────────────────────

/// `settings.json`（当前只有更新频道；未来其它设置可直接追加可选字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    /// schema 版本。
    #[serde(default = "default_settings_schema")]
    pub schema: u32,
    /// 更新频道（缺省 = stable；未知值按损坏处理，不静默猜测）。
    #[serde(default)]
    pub update_channel: InstallChannel,
    /// 最近一次修改时间（UTC ISO-8601；仅展示/排障）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

fn default_settings_schema() -> u32 {
    SETTINGS_SCHEMA
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema: SETTINGS_SCHEMA,
            update_channel: InstallChannel::Stable,
            updated_at: None,
        }
    }
}

impl AppSettings {
    /// 指定频道的设置值（`updated_at` 为当前时间）。
    pub fn with_channel(channel: InstallChannel, now: SystemTime) -> Self {
        Self {
            schema: SETTINGS_SCHEMA,
            update_channel: channel,
            updated_at: Some(manifest::system_time_to_iso8601(now)),
        }
    }
}

/// 设置文件错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    /// 文件 IO 失败。
    Io { path: PathBuf, message: String },
    /// JSON 解析失败。
    Json { path: PathBuf, message: String },
    /// schema 不受支持。
    UnsupportedSchema { found: u32, expected: u32 },
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "设置文件读取/写入失败（{}）：{message}",
                    path.display()
                )
            }
            Self::Json { path, message } => {
                write!(
                    formatter,
                    "设置文件格式错误（{}）：{message}",
                    path.display()
                )
            }
            Self::UnsupportedSchema { found, expected } => write!(
                formatter,
                "设置文件 schema={found} 不受支持（期望 {expected}）；已回退默认稳定频道"
            ),
        }
    }
}

impl std::error::Error for SettingsError {}

/// 设置文件路径：`<Blushift 根>/settings.json`。
pub fn settings_path(blushift_root: &Path) -> PathBuf {
    blushift_root.join(SETTINGS_FILE_NAME)
}

/// 更新缓存路径：`<Blushift 根>/cache/deps-updates.json`。
pub fn updates_cache_path(blushift_root: &Path) -> PathBuf {
    blushift_root.join("cache").join(UPDATES_CACHE_FILE_NAME)
}

/// 读取设置（文件不存在 → 默认 stable；损坏/未知 schema → 结构化错误，由调用方决定回退）。
pub fn load_settings(path: &Path) -> Result<AppSettings, SettingsError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AppSettings::default());
        }
        Err(error) => {
            return Err(SettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    let settings: AppSettings =
        serde_json::from_slice(&bytes).map_err(|error| SettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    if settings.schema != SETTINGS_SCHEMA {
        return Err(SettingsError::UnsupportedSchema {
            found: settings.schema,
            expected: SETTINGS_SCHEMA,
        });
    }
    Ok(settings)
}

/// 读取设置；失败回退默认 stable 并返回错误文本（`deps_status` 展示用，不阻塞页面）。
pub fn channel_setting_or_default(path: &Path) -> (InstallChannel, Option<String>) {
    match load_settings(path) {
        Ok(settings) => (settings.update_channel, None),
        Err(error) => (InstallChannel::Stable, Some(error.to_string())),
    }
}

/// 原子写入设置（同目录临时文件 + rename；失败不会留下半截 JSON）。
pub fn save_settings(path: &Path, settings: &AppSettings) -> Result<(), SettingsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| SettingsError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let mut json = serde_json::to_string_pretty(settings).map_err(|error| SettingsError::Json {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        SETTINGS_FILE_NAME,
        manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        fs::write(&tmp, json.as_bytes())?;
        fs::rename(&tmp, path)
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(SettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    }
}

/// 设置更新频道（保留设置文件里的其它字段；损坏的设置文件按默认值重建——这是用户显式操作）。
pub fn set_channel_setting(
    path: &Path,
    channel: InstallChannel,
    now: SystemTime,
) -> Result<AppSettings, SettingsError> {
    let mut settings = load_settings(path).unwrap_or_default();
    settings.schema = SETTINGS_SCHEMA;
    settings.update_channel = channel;
    settings.updated_at = Some(manifest::system_time_to_iso8601(now));
    save_settings(path, &settings)?;
    Ok(settings)
}

// ─── 检查结果 DTO ─────────────────────────────────────────────────────────

/// 单个组件的最新版本信息（`deps_check_updates` 数组项；serde camelCase）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepsUpdateItem {
    /// 组件 id（与 `deps_status`/`probe_environment` 对齐）。
    pub component_id: String,
    /// 中文显示名。
    pub display_name: String,
    /// 当前固定版本（来自 `deps-lock.json`；无版本概念为 `None`）。
    pub current_version: Option<String>,
    /// 上游最新版本（解析失败/检查失败为 `None`）。
    pub latest_version: Option<String>,
    /// 最新资产下载地址（HTTPS；检查失败为 `None`）。
    pub latest_url: Option<String>,
    /// 官方 digest（小写 64 位 SHA256 hex；上游未提供为 `None`）。
    pub latest_digest: Option<String>,
    /// digest 来源：`github-asset-digest` / `sha256-asset` / `adoptium-checksum` / `none`。
    pub digest_source: String,
    /// 资产文件名（展示/排障）。
    pub asset_name: Option<String>,
    /// 资产字节数（上游 API 提供时）。
    pub asset_size: Option<u64>,
    /// 版本来源（`github:mpv-player/mpv` / `adoptium:temurin8` / `xiph:flac` 等）。
    pub source: String,
    /// 是否支持 latest 实验频道（当前 4 个可更新组件均为 true）。
    pub channel_eligible: bool,
    /// 是否有比固定版本更新的版本。
    pub update_available: bool,
    /// 中文说明（含 first-party 兼容性注意事项）。
    pub notes: String,
    /// 本组件检查失败的结构化原因（成功为 `None`）。
    ///
    /// R87（E2E F1）：**总是序列化为 `"error": null`**，不能 `skip_serializing_if` 省略。
    /// 前端 `DepsUpdateItem.error` 类型是 `DepsUpdatesError | null`，省略字段会得到
    /// `undefined`，`item.error !== null` 判定为真 → 读 `error.kind` 抛
    /// `Cannot read properties of undefined (reading 'kind')` 整页崩溃。旧缓存仍兼容：`default`。
    #[serde(default)]
    pub error: Option<UpdateCheckError>,
}

impl DepsUpdateItem {
    /// 检查成功且确有新版本。
    pub fn has_update(&self) -> bool {
        self.update_available && self.error.is_none()
    }

    /// 最新版本是否需要用户显式确认实际 SHA256（上游无官方 digest）。
    pub fn requires_hash_confirmation(&self) -> bool {
        self.latest_digest.is_none() && self.latest_url.is_some()
    }
}

/// 更新检查的结构化错误（不 reject；依赖页据此显示诊断条）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckError {
    /// 稳定分类：`network_transient` / `rate_limited` / `link_unavailable` /
    /// `html_or_invalid_format` / `parse_failed` / `cache_stale`。
    pub kind: String,
    /// 中文错误说明（含上游/URL 等诊断信息，可直接复制反馈）。
    pub message: String,
    /// 是否值得稍后重试（网络/限流 = true；解析失败 = false）。
    pub retryable: bool,
}

impl UpdateCheckError {
    /// 构造统一格式的错误。
    pub fn new(kind: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            kind: kind.to_string(),
            message: message.into(),
            retryable,
        }
    }
}

/// `deps_check_updates` 返回（检查只读、不安装；离线/限流不阻断依赖页）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepsUpdatesDto {
    /// 检查时间（UTC ISO-8601；来自缓存时为缓存时间）。
    pub checked_at: String,
    /// 结果是否来自磁盘缓存（24h 内）。
    pub from_cache: bool,
    /// 检查时使用的频道（`stable` / `latest`）。
    pub channel: InstallChannel,
    /// 各组件结果（顺序固定：mpv / jre8 / cyanrip / flac）。
    pub items: Vec<DepsUpdateItem>,
    /// 整体结构化错误（成功为 `None`；部分失败时为汇总，逐项错误见 `items[].error`）。
    ///
    /// R87（E2E F1）：与 `DepsUpdateItem.error` 同理，成功时必须序列化为 `"error": null`，
    /// 否则前端拿到 `undefined` 后 `updates?.error != null` 等判别会失效（旧缓存用 `default` 兼容）。
    #[serde(default)]
    pub error: Option<UpdateCheckError>,
    /// 中文补充说明（缓存策略等）。
    #[serde(default)]
    pub notes: Vec<String>,
}

/// 更新检查缓存（`<Blushift>\cache\deps-updates.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepsUpdatesCache {
    /// schema 版本。
    pub schema: u32,
    /// 生成缓存时嵌入的 `deps-lock.json` 目录版本（R73 Minor：应用升级后旧缓存立即失效，
    /// 不会 24h 内继续展示旧 currentVersion）。
    #[serde(default)]
    pub catalog_version: u64,
    /// 检查时间（Unix 秒）。
    pub checked_at_unix: u64,
    /// 检查时使用的频道。
    pub channel: InstallChannel,
    /// 各组件结果。
    pub items: Vec<DepsUpdateItem>,
}

impl DepsUpdatesCache {
    /// 是否仍在 24h 有效期内**且**目录版本与当前 `deps-lock.json` 一致。
    pub fn is_fresh(&self, now_unix: u64) -> bool {
        self.schema == UPDATE_CACHE_SCHEMA
            && self.catalog_version == manifest::deps_lock().catalog_version
            && now_unix.saturating_sub(self.checked_at_unix) <= UPDATE_CACHE_TTL_SECS
    }
}

/// 读取磁盘缓存（文件不存在/损坏 → `None`，不影响检查）。
pub fn load_updates_cache(path: &Path) -> Option<DepsUpdatesCache> {
    let bytes = fs::read(path).ok()?;
    let cache: DepsUpdatesCache = serde_json::from_slice(&bytes).ok()?;
    (cache.schema == UPDATE_CACHE_SCHEMA).then_some(cache)
}

/// 原子写入磁盘缓存（best effort：缓存写失败不影响检查结果）。
pub fn save_updates_cache(path: &Path, cache: &DepsUpdatesCache) {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let Ok(mut json) = serde_json::to_string_pretty(cache) else {
        return;
    };
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        UPDATES_CACHE_FILE_NAME,
        manifest::unique_suffix()
    ));
    if fs::write(&tmp, json.as_bytes()).is_ok() && fs::rename(&tmp, path).is_ok() {
        return;
    }
    let _ = fs::remove_file(&tmp);
}

// ─── HTTP 小工具 ──────────────────────────────────────────────────────────

/// 内部：单次上游检查失败（`kind` 为稳定结构值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceError {
    /// 稳定错误类型。
    pub kind: &'static str,
    /// 中文说明。
    pub message: String,
    /// 是否可重试。
    pub retryable: bool,
}

impl SourceError {
    fn new(kind: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable,
        }
    }

    fn to_check_error(&self) -> UpdateCheckError {
        UpdateCheckError::new(self.kind, self.message.clone(), self.retryable)
    }
}

/// 读取有界响应体（超限返回错误；最多读 `limit + 1` 字节以判定是否超限）。
fn read_body_limited(body: &mut dyn Read, limit: usize) -> Result<Vec<u8>, SourceError> {
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = body.read(&mut chunk).map_err(|error| {
            SourceError::new(
                "network_transient",
                format!("读取上游响应体失败：{error}"),
                true,
            )
        })?;
        if read == 0 {
            return Ok(buffer);
        }
        if buffer.len().saturating_add(read) > limit {
            return Err(SourceError::new(
                "parse_failed",
                format!("上游响应体超过上限（{} 字节），已拒绝解析", limit),
                false,
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// 是否为 GitHub API 限流响应（403/429 + 标准 JSON 文案）。
///
/// R73 Minor：`429 Too Many Requests` 本身就是限流语义，即使没有 `rate limit` 文案也必须
/// 归类 `rate_limited`；`403` 才需要文案辅助判定（避免把普通权限错误误判成限流）。
fn is_rate_limited_status(status: u16, body: &str) -> bool {
    if status == 429 {
        return true;
    }
    status == 403
        && (body.to_ascii_lowercase().contains("rate limit")
            || body.contains("API rate limit exceeded"))
}

/// 单次 GET 的失败（内部）：`retry_immediately` 决定是否在同一 URL 上重试。
struct FetchAttemptError {
    error: SourceError,
    retry_immediately: bool,
}

impl FetchAttemptError {
    fn retryable(error: SourceError) -> Self {
        Self {
            error,
            retry_immediately: true,
        }
    }

    fn fatal(error: SourceError) -> Self {
        Self {
            error,
            retry_immediately: false,
        }
    }
}

/// GET 一个文本资源（JSON/HTML）；状态码/Content-Type/大小全部按结构化错误分类。
///
/// R88：transient 失败（传输错误/超时/5xx/408/429）做有界重试（[`FETCH_MAX_ATTEMPTS`] 次、
/// 线性退避）；403/404/410、HTML、解析/超限等确定性错误**不重试**。最终失败仍返回
/// 结构化 [`SourceError`]（`kind` 不变），`message` 追加实际尝试次数便于排障。
pub fn fetch_text(
    fetcher: &dyn HttpFetcher,
    url: &str,
    max_bytes: usize,
) -> Result<String, SourceError> {
    fetch_text_with_retry(fetcher, url, max_bytes, FETCH_MAX_ATTEMPTS, FETCH_RETRY_DELAY)
}

/// [`fetch_text`] 的带策略实现（单测注入零延迟；生产用默认常量）。
pub(crate) fn fetch_text_with_retry(
    fetcher: &dyn HttpFetcher,
    url: &str,
    max_bytes: usize,
    max_attempts: u32,
    retry_delay: Duration,
) -> Result<String, SourceError> {
    let max_attempts = max_attempts.max(1);
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match fetch_text_once(fetcher, url, max_bytes) {
            Ok(text) => return Ok(text),
            Err(failure) => {
                if !failure.retry_immediately || attempts >= max_attempts {
                    let mut error = failure.error;
                    if attempts > 1 {
                        // 保持 `kind` 契约不变，只在文案里补充尝试次数（可复制诊断）。
                        error.message = format!("{}（同一地址已尝试 {attempts} 次）", error.message);
                    }
                    return Err(error);
                }
                if !retry_delay.is_zero() {
                    // 线性退避（200ms / 400ms…）；测试注入 ZERO 避免真实等待。
                    std::thread::sleep(retry_delay.saturating_mul(attempts));
                }
            }
        }
    }
}

/// 单次 GET 尝试（不重试），错误分 transient/确定性两类。
fn fetch_text_once(
    fetcher: &dyn HttpFetcher,
    url: &str,
    max_bytes: usize,
) -> Result<String, FetchAttemptError> {
    let mut response = fetcher.get(url, None).map_err(|error| {
        // 传输层失败（DNS/TLS/连接/读超时）：可重试的 transient 错误。
        FetchAttemptError::retryable(SourceError::new(
            "network_transient",
            format!("请求上游 {url} 失败：{}", error.message()),
            true,
        ))
    })?;
    let status = response.status;
    let mut body = match read_body_limited(response.body.as_mut(), max_bytes) {
        Ok(body) => body,
        Err(error) => {
            let retry = error.kind == "network_transient";
            return Err(if retry {
                FetchAttemptError::retryable(error)
            } else {
                FetchAttemptError::fatal(error)
            });
        }
    };
    let text = String::from_utf8_lossy(&body).into_owned();
    if !(200..300).contains(&status) {
        let kind = if is_rate_limited_status(status, &text) {
            "rate_limited"
        } else if matches!(status, 403 | 404 | 410) {
            "link_unavailable"
        } else {
            "network_transient"
        };
        let detail = if text.trim().is_empty() {
            String::new()
        } else {
            format!("；上游响应：{}", truncate_chars(text.trim(), 240))
        };
        let error = SourceError::new(
            kind,
            format!("上游 {url} 返回 HTTP {status}{detail}"),
            kind != "link_unavailable",
        );
        // R88：「稍后再试」类状态才在本次检查内重试；403 限流/404 等确定性答复不重试，
        // 避免对上游限流器/缺失链接做无意义的连续请求。
        let retry = matches!(status, 408 | 429) || (500..600).contains(&status);
        return Err(if retry {
            FetchAttemptError::retryable(error)
        } else {
            FetchAttemptError::fatal(error)
        });
    }
    if let Some(content_type) = response.content_type.as_deref()
        && crate::deps::downloader::is_html_content_type(Some(content_type))
        && !url.ends_with('/')
    {
        // 目录索引页本身就是 HTML（Xiph），只有 JSON API 才拒绝 HTML。
        return Err(FetchAttemptError::fatal(SourceError::new(
            "html_or_invalid_format",
            format!(
                "上游 {url} 返回的是网页（{content_type}）而不是 JSON 数据：\
                 疑似代理/登录页劫持或接口已变更"
            ),
            false,
        )));
    }
    // 典型代理返回的 HTML 可能没有 content-type：以首个非空白字符 `<` 再兜一层
    //（目录索引页本身就是 HTML，只对非目录 URL 拒绝）。
    if text.trim_start().starts_with('<') && !url.ends_with('/') {
        return Err(FetchAttemptError::fatal(SourceError::new(
            "html_or_invalid_format",
            format!("上游 {url} 返回内容不是合法 JSON（疑似代理劫持/接口变更）"),
            false,
        )));
    }
    body.clear();
    Ok(text)
}

/// 截断到最多 `max` 个字符（UTF-8 安全；尾部加省略号）。
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max).collect();
    format!("{truncated}…")
}

// ─── 上游解析：GitHub release ─────────────────────────────────────────────

/// GitHub release 里的资产条目（只保留检查所需字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubAsset {
    /// 资产文件名。
    pub name: String,
    /// 下载地址（HTTPS）。
    pub url: String,
    /// 字节数（API 提供时）。
    pub size: Option<u64>,
    /// 官方 digest（API `digest` 字段，形如 `sha256:<hex>`）。
    pub digest: Option<String>,
}

/// GitHub `releases/latest` 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRelease {
    /// tag（如 `v0.42.0`）。
    pub tag: String,
    /// 资产列表。
    pub assets: Vec<GithubAsset>,
}

/// 从 `sha256:<hex>` / `<hex>` 中提取规范小写 SHA256 hex。
pub fn normalize_digest(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let hex = raw
        .strip_prefix("sha256:")
        .or_else(|| raw.strip_prefix("SHA256:"))
        .unwrap_or(raw)
        .trim()
        .to_ascii_lowercase();
    manifest::is_sha256_hex(&hex).then_some(hex)
}

/// 解析 GitHub release JSON（`tag_name` + `assets[]`）。
pub fn parse_github_release(json: &str) -> Result<GithubRelease, SourceError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|error| {
        SourceError::new(
            "parse_failed",
            format!("GitHub release JSON 解析失败：{error}"),
            false,
        )
    })?;
    let tag = value
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| {
            SourceError::new(
                "parse_failed",
                "GitHub release JSON 缺少 tag_name 字段（接口可能已变更）",
                false,
            )
        })?
        .to_string();
    let mut assets = Vec::new();
    if let Some(list) = value.get("assets").and_then(serde_json::Value::as_array) {
        for asset in list {
            let Some(name) = asset.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(url) = asset
                .get("browser_download_url")
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            if !url.starts_with("https://") {
                continue;
            }
            assets.push(GithubAsset {
                name: name.to_string(),
                url: url.to_string(),
                size: asset.get("size").and_then(serde_json::Value::as_u64),
                digest: asset
                    .get("digest")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|raw| normalize_digest(Some(raw))),
            });
        }
    }
    if assets.is_empty() {
        return Err(SourceError::new(
            "parse_failed",
            "GitHub release 没有可用资产（上游可能只发布了源码 tag）",
            false,
        ));
    }
    Ok(GithubRelease { tag, assets })
}

/// 把 tag 规范成展示/比较用版本（去 `v` 前缀）。
pub fn version_from_tag(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).trim().to_string()
}

/// 选择 mpv 官方 Windows full 构建资产（优先 `*-full.zip` + `x86_64`）。
pub fn select_mpv_full_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    assets
        .iter()
        .find(|asset| {
            asset.name.starts_with("mpv-")
                && asset.name.ends_with("-full.zip")
                && asset.name.contains("x86_64")
        })
        .or_else(|| {
            assets.iter().find(|asset| {
                asset.name.starts_with("mpv-")
                    && asset.name.ends_with(".zip")
                    && asset.name.contains("x86_64")
            })
        })
}

/// 选择 cyanrip Windows 单文件 exe 资产。
pub fn select_cyanrip_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    assets
        .iter()
        .find(|asset| asset.name == "cyanrip-win64.exe")
        .or_else(|| {
            assets
                .iter()
                .find(|asset| asset.name.ends_with(".exe") && asset.name.contains("win64"))
        })
}

/// 从文本里提取第一个 64 位 hex（GitHub `.sha256` 资产内容可能是 `hash  filename`）。
pub fn parse_sha256_text(text: &str) -> Option<String> {
    for token in text.split(|ch: char| !ch.is_ascii_hexdigit()) {
        let lower = token.to_ascii_lowercase();
        if manifest::is_sha256_hex(&lower) {
            return Some(lower);
        }
    }
    None
}

// ─── 上游解析：Adoptium JRE8 ──────────────────────────────────────────────

/// Adoptium `assets/latest/8` 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptiumJre {
    /// release 名（如 `jdk8u512-b09`）。
    pub release_name: String,
    /// 规范化版本（`8u512`，便于与 `deps-lock.json` 的 `8u512` 比较/展示）。
    pub normalized_version: String,
    /// 下载地址（HTTPS）。
    pub url: String,
    /// 资产文件名。
    pub name: String,
    /// 字节数。
    pub size: Option<u64>,
    /// 官方 SHA256（checksum 字段）。
    pub sha256: Option<String>,
}

/// 从 Java 版本文本规范出 `8u<update>`（失败返回 `None`）。
pub fn normalize_jre_version(text: &str) -> Option<String> {
    let parsed = version::parse_java_version(text)?;
    if parsed.major != 8 {
        return Some(format!("{}", parsed.major));
    }
    match parsed.update {
        Some(update) => Some(format!("8u{update}")),
        None => Some("8".to_string()),
    }
}

/// 解析 Adoptium API JSON（数组；取第一个资产的 package 信息）。
pub fn parse_adoptium_jre(json: &str) -> Result<AdoptiumJre, SourceError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|error| {
        SourceError::new(
            "parse_failed",
            format!("Adoptium JSON 解析失败：{error}"),
            false,
        )
    })?;
    let first = value
        .as_array()
        .and_then(|list| list.first())
        .ok_or_else(|| {
            SourceError::new(
                "parse_failed",
                "Adoptium 返回空数组（没有可用 JRE8 资产）",
                false,
            )
        })?;
    let package = first.pointer("/binary/package").ok_or_else(|| {
        SourceError::new(
            "parse_failed",
            "Adoptium JSON 缺少 binary.package 字段（接口可能已变更）",
            false,
        )
    })?;
    let url = package
        .get("link")
        .and_then(serde_json::Value::as_str)
        .filter(|url| url.starts_with("https://"))
        .ok_or_else(|| SourceError::new("parse_failed", "Adoptium package 缺少 HTTPS link", false))?
        .to_string();
    let name = package
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("OpenJDK8U-jre_x64_windows_hotspot.zip")
        .to_string();
    let size = package.get("size").and_then(serde_json::Value::as_u64);
    let sha256 = package
        .get("checksum")
        .and_then(serde_json::Value::as_str)
        .and_then(|raw| normalize_digest(Some(raw)));
    let release_name = first
        .get("release_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            SourceError::new(
                "parse_failed",
                "Adoptium JSON 缺少 release_name 字段",
                false,
            )
        })?
        .to_string();
    let normalized_version = normalize_jre_version(&release_name)
        .or_else(|| {
            first
                .pointer("/version/semver")
                .and_then(serde_json::Value::as_str)
                .and_then(normalize_jre_version)
        })
        .ok_or_else(|| {
            SourceError::new(
                "parse_failed",
                format!("无法从 Adoptium release_name {release_name:?} 解析 Java 版本"),
                false,
            )
        })?;
    Ok(AdoptiumJre {
        release_name,
        normalized_version,
        url,
        name,
        size,
        sha256,
    })
}

// ─── 上游解析：Xiph flac 目录 ─────────────────────────────────────────────

/// Xiph flac releases 目录里最新 Windows zip。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XiphFlacRelease {
    /// 版本（如 `1.5.0`）。
    pub version: String,
    /// 资产文件名（`flac-1.5.0-win.zip`）。
    pub name: String,
    /// 绝对下载地址。
    pub url: String,
}

/// 从 Xiph releases 目录 HTML 索引里解析最新 `flac-<ver>-win.zip`。
///
/// 目录索引无 JSON API、无官方 SHA256；只解析链接文本，不做网络猜测。
pub fn parse_xiph_flac_listing(html: &str) -> Option<XiphFlacRelease> {
    let mut best: Option<(Version, XiphFlacRelease)> = None;
    let mut search_from = 0usize;
    while let Some(offset) = html[search_from..].find("flac-") {
        let start = search_from + offset;
        search_from = start + "flac-".len();
        let rest = &html[search_from..];
        let Some(end) = rest.find("-win.zip") else {
            continue;
        };
        let version_text = &rest[..end];
        if version_text.is_empty()
            || version_text.len() > 32
            || !version_text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        {
            continue;
        }
        let Some(parsed) = Version::parse(version_text) else {
            continue;
        };
        let name = format!("flac-{version_text}-win.zip");
        let replace = match &best {
            Some((best_version, _)) => {
                parsed.cmp_numeric(best_version) == std::cmp::Ordering::Greater
            }
            None => true,
        };
        if replace {
            best = Some((
                parsed,
                XiphFlacRelease {
                    version: version_text.to_string(),
                    name,
                    url: format!("{XIPH_FLAC_DOWNLOAD_BASE}flac-{version_text}-win.zip"),
                },
            ));
        }
    }
    best.map(|(_, release)| release)
}

// ─── 检查器 ───────────────────────────────────────────────────────────────

/// 一次完整检查的目标描述（顺序固定）。
struct UpdateTarget {
    id: &'static str,
    notes: &'static str,
}

const UPDATE_TARGETS: [UpdateTarget; 4] = [
    UpdateTarget {
        id: "mpv",
        notes: "latest 版 mpv 可能更换内置 libbluray / BD-J jar 版本；安装前会做 jar 版本一致性、\
                启动 --version 与 PE x64 冒烟，硬性失败不会替换现有安装。",
    },
    UpdateTarget {
        id: "jre8",
        notes: "仅查询 Adoptium Temurin 8 JRE x64 latest（BD-J 依赖 x64 JRE8；其它大版本不兼容）。",
    },
    UpdateTarget {
        id: "cyanrip",
        notes: "上游个人项目，latest 可能改变 CLI/输出格式（CD 抓取兼容性风险）；安装前只做 \
                PE x64/--version/必需文件冒烟，参数兼容性需真机验证。",
    },
    UpdateTarget {
        id: "flac",
        notes: "Xiph 目录不提供官方 SHA256：latest 安装会先下载并展示实际 SHA256，\
                必须由你显式确认后才落盘（verified=false，实验渠道）。",
    },
];

/// 更新检查器（持有 HTTP 传输层 + 缓存路径；单测注入 MockFetcher）。
pub struct UpdateChecker<'a> {
    fetcher: &'a dyn HttpFetcher,
    cache_path: PathBuf,
    /// R88：单次上游请求最多尝试次数（默认 [`FETCH_MAX_ATTEMPTS`]；单测可注入）。
    fetch_max_attempts: u32,
    /// R88：重试基础退避（默认 [`FETCH_RETRY_DELAY`]；单测注入零延迟）。
    fetch_retry_delay: Duration,
}

impl<'a> UpdateChecker<'a> {
    /// 构造检查器。
    pub fn new(fetcher: &'a dyn HttpFetcher, cache_path: impl Into<PathBuf>) -> Self {
        Self {
            fetcher,
            cache_path: cache_path.into(),
            fetch_max_attempts: FETCH_MAX_ATTEMPTS,
            fetch_retry_delay: FETCH_RETRY_DELAY,
        }
    }

    /// 覆盖请求重试策略（builder 风格；单测注入 `Duration::ZERO` 避免真实等待）。
    pub fn with_retry_policy(mut self, max_attempts: u32, retry_delay: Duration) -> Self {
        self.fetch_max_attempts = max_attempts.max(1);
        self.fetch_retry_delay = retry_delay;
        self
    }

    /// 带重试策略的文本 GET（R88：同一 URL 的 transient 失败有界重试）。
    fn fetch(&self, url: &str, max_bytes: usize) -> Result<String, SourceError> {
        fetch_text_with_retry(
            self.fetcher,
            url,
            max_bytes,
            self.fetch_max_attempts,
            self.fetch_retry_delay,
        )
    }

    /// 执行一次检查（24h 内且未 `force` 时直接返回缓存）。
    pub fn check(&self, channel: InstallChannel, force: bool, now_unix: u64) -> DepsUpdatesDto {
        let cached = load_updates_cache(&self.cache_path);
        if !force
            && let Some(cache) = cached.as_ref()
            && cache.is_fresh(now_unix)
            && cache.channel == channel
        {
            // R73 Minor：缓存只保存「最新版本元数据」；`currentVersion`/`updateAvailable`
            // 必须按当前 `deps-lock.json` 重算，否则应用升级后 24h 内仍展示旧 currentVersion。
            let mut items = cache.items.clone();
            refresh_cached_items(&mut items);
            return DepsUpdatesDto {
                checked_at: manifest::unix_seconds_to_iso8601(cache.checked_at_unix),
                from_cache: true,
                channel,
                items,
                error: None,
                notes: vec![format!(
                    "使用 24h 内的缓存结果（点「检查更新」可强制刷新；缓存文件 {}）",
                    self.cache_path.display()
                )],
            };
        }

        let mut items = Vec::with_capacity(UPDATE_TARGETS.len());
        let mut failures: Vec<(String, SourceError)> = Vec::new();
        for target in UPDATE_TARGETS.iter() {
            let current = manifest::component_version(target.id).map(str::to_string);
            match self.check_one(target.id, current.as_deref()) {
                Ok(item) => items.push(item),
                Err(error) => {
                    failures.push((target.id.to_string(), error.clone()));
                    items.push(failed_item(target, current, &error));
                }
            }
        }

        // 全部失败：优先回退到磁盘上任意时间的上次成功缓存（离线/限流时不把页面变空）。
        if failures.len() == UPDATE_TARGETS.len()
            && let Some(cache) = cached.as_ref()
            && !cache.items.is_empty()
        {
            let kinds: Vec<&str> = failures.iter().map(|(_, error)| error.kind).collect();
            let kind = dominant_kind(&kinds);
            // R73 Minor：回退缓存时返回**当前频道**（不是缓存写入时的频道），并按当前
            // `deps-lock.json` 重算 currentVersion/updateAvailable。
            let mut items = cache.items.clone();
            refresh_cached_items(&mut items);
            return DepsUpdatesDto {
                checked_at: manifest::unix_seconds_to_iso8601(cache.checked_at_unix),
                from_cache: true,
                channel,
                // R73 Minor：必须返回按当前 deps-lock 重算过的 items（含 currentVersion/
                // updateAvailable），不能把未刷新的 cache.items 直接透传给前端。
                items,
                error: Some(UpdateCheckError::new(
                    "cache_stale",
                    format!(
                        "无法连接上游（{kind}）：{}。以下展示上次检查结果（{}），可稍后重试。",
                        failures[0].1.message,
                        manifest::unix_seconds_to_iso8601(cache.checked_at_unix)
                    ),
                    true,
                )),
                notes: vec!["离线/限流时展示上次成功缓存；不会阻塞依赖页其它功能。".to_string()],
            };
        }

        let error = if failures.is_empty() {
            None
        } else {
            let kinds: Vec<&str> = failures.iter().map(|(_, error)| error.kind).collect();
            let kind = dominant_kind(&kinds).to_string();
            let detail = failures
                .iter()
                .map(|(id, error)| format!("{}：{}", component_display_name(id), error.message))
                .collect::<Vec<_>>()
                .join("；");
            Some(UpdateCheckError::new(
                &kind,
                format!("{} 个组件检查失败：{detail}", failures.len()),
                failures.iter().any(|(_, error)| error.retryable),
            ))
        };

        let dto = DepsUpdatesDto {
            checked_at: manifest::unix_seconds_to_iso8601(now_unix),
            from_cache: false,
            channel,
            items,
            error,
            notes: vec![
                "更新检查只读上游元数据，不下载/不安装任何资产；结果缓存 24h。".to_string(),
            ],
        };
        if dto.error.is_none() {
            save_updates_cache(
                &self.cache_path,
                &DepsUpdatesCache {
                    schema: UPDATE_CACHE_SCHEMA,
                    catalog_version: manifest::deps_lock().catalog_version,
                    checked_at_unix: now_unix,
                    channel,
                    items: dto.items.clone(),
                },
            );
        }
        dto
    }

    /// 检查单个组件（latest 安装命令内部也用同一函数重新解析，**绝不信任前端传入的 URL**）。
    pub fn check_one(
        &self,
        id: &str,
        current_version: Option<&str>,
    ) -> Result<DepsUpdateItem, SourceError> {
        match id {
            "mpv" => self.check_github(
                id,
                "mpv-player/mpv",
                GITHUB_MPV_LATEST_API,
                current_version,
                select_mpv_full_asset,
            ),
            "cyanrip" => self.check_github(
                id,
                "cyanreg/cyanrip",
                GITHUB_CYANRIP_LATEST_API,
                current_version,
                select_cyanrip_asset,
            ),
            "jre8" => self.check_adoptium(current_version),
            "flac" => self.check_xiph_flac(current_version),
            other => Err(SourceError::new(
                "parse_failed",
                format!("组件 {other} 不支持更新检查（只检查 mpv/jre8/cyanrip/flac）"),
                false,
            )),
        }
    }

    fn check_github(
        &self,
        id: &str,
        repo: &str,
        api_url: &str,
        current_version: Option<&str>,
        selector: fn(&[GithubAsset]) -> Option<&GithubAsset>,
    ) -> Result<DepsUpdateItem, SourceError> {
        let json = self.fetch(api_url, MAX_UPDATE_RESPONSE_BYTES)?;
        let release = parse_github_release(&json)?;
        let display_name = component_display_name(id);
        let latest_version = version_from_tag(&release.tag);
        let asset = selector(&release.assets).ok_or_else(|| {
            SourceError::new(
                "link_unavailable",
                format!(
                    "{} 最新 release {} 没有找到预期的 Windows x64 资产（上游可能更改了构建产物命名）",
                    display_name, release.tag
                ),
                false,
            )
        })?;
        // 官方 digest 优先；没有则尝试同 release 的 `<asset>.sha256` 小文件。
        let mut digest_source = "none";
        let mut digest = asset.digest.clone();
        if digest.is_some() {
            digest_source = "github-asset-digest";
        } else {
            let checksum_names = [
                format!("{}.sha256", asset.name),
                format!("{}.sha256sum", asset.name),
            ];
            if let Some(checksum_asset) = release
                .assets
                .iter()
                .find(|candidate| checksum_names.iter().any(|name| name == &candidate.name))
            {
                if let Ok(text) = self.fetch(&checksum_asset.url, 8 * 1024) {
                    if let Some(parsed) = parse_sha256_text(&text) {
                        digest = Some(parsed);
                        digest_source = "sha256-asset";
                    }
                }
            }
        }
        let update_available = compare_versions(current_version, Some(&latest_version));
        Ok(DepsUpdateItem {
            component_id: id.to_string(),
            display_name: display_name.to_string(),
            current_version: current_version.map(str::to_string),
            latest_version: Some(latest_version.clone()),
            latest_url: Some(asset.url.clone()),
            latest_digest: digest,
            digest_source: digest_source.to_string(),
            asset_name: Some(asset.name.clone()),
            asset_size: asset.size,
            source: format!("github:{repo}"),
            channel_eligible: is_latest_eligible(id),
            update_available,
            notes: target_notes(id).to_string(),
            error: None,
        })
    }

    fn check_adoptium(&self, current_version: Option<&str>) -> Result<DepsUpdateItem, SourceError> {
        let json = self.fetch(ADOPTIUM_JRE8_LATEST_API, MAX_UPDATE_RESPONSE_BYTES)?;
        let jre = parse_adoptium_jre(&json)?;
        let update_available = compare_versions(current_version, Some(&jre.normalized_version));
        // R73 Minor：没有 checksum 时不能谎称 digest 来源是 adoptium-checksum（前端会误以为
        // latest 安装可严格校验，实际会走「用户显式确认实际哈希」分支）。
        let digest_source = if jre.sha256.is_some() {
            "adoptium-checksum"
        } else {
            "none"
        };
        Ok(DepsUpdateItem {
            component_id: "jre8".to_string(),
            display_name: component_display_name("jre8").to_string(),
            current_version: current_version.map(str::to_string),
            latest_version: Some(jre.normalized_version),
            latest_url: Some(jre.url),
            latest_digest: jre.sha256,
            digest_source: digest_source.to_string(),
            asset_name: Some(jre.name),
            asset_size: jre.size,
            source: "adoptium:api/v3/assets/latest/8".to_string(),
            channel_eligible: true,
            update_available,
            notes: target_notes("jre8").to_string(),
            error: None,
        })
    }

    fn check_xiph_flac(
        &self,
        current_version: Option<&str>,
    ) -> Result<DepsUpdateItem, SourceError> {
        let html = self.fetch(XIPH_FLAC_RELEASES_URL, MAX_UPDATE_RESPONSE_BYTES)?;
        let release = parse_xiph_flac_listing(&html).ok_or_else(|| {
            SourceError::new(
                "parse_failed",
                "Xiph flac releases 目录里没有找到 flac-*-win.zip（索引格式可能已变更）",
                false,
            )
        })?;
        let update_available = compare_versions(current_version, Some(&release.version));
        Ok(DepsUpdateItem {
            component_id: "flac".to_string(),
            display_name: component_display_name("flac").to_string(),
            current_version: current_version.map(str::to_string),
            latest_version: Some(release.version),
            latest_url: Some(release.url),
            // Xiph 官方目录不提供 SHA256/签名；必须由用户显式确认实际哈希（实验频道）。
            latest_digest: None,
            digest_source: "none".to_string(),
            asset_name: Some(release.name),
            asset_size: None,
            source: "xiph:flac-releases".to_string(),
            channel_eligible: true,
            update_available,
            notes: target_notes("flac").to_string(),
            error: None,
        })
    }
}

/// 组件检查失败时仍返回的占位项（UI 逐项展示错误，不丢组件）。
fn failed_item(
    target: &UpdateTarget,
    current: Option<String>,
    error: &SourceError,
) -> DepsUpdateItem {
    DepsUpdateItem {
        component_id: target.id.to_string(),
        display_name: component_display_name(target.id).to_string(),
        current_version: current,
        latest_version: None,
        latest_url: None,
        latest_digest: None,
        digest_source: "none".to_string(),
        asset_name: None,
        asset_size: None,
        source: source_label(target.id).to_string(),
        channel_eligible: is_latest_eligible(target.id),
        update_available: false,
        notes: target_notes(target.id).to_string(),
        error: Some(error.to_check_error()),
    }
}

/// 组件的上游来源标签（占位项用）。
fn source_label(id: &str) -> &'static str {
    match id {
        "mpv" => "github:mpv-player/mpv",
        "cyanrip" => "github:cyanreg/cyanrip",
        "jre8" => "adoptium:api/v3/assets/latest/8",
        "flac" => "xiph:flac-releases",
        _ => "unknown",
    }
}

/// 组件的静态注意事项。
fn target_notes(id: &str) -> &'static str {
    UPDATE_TARGETS
        .iter()
        .find(|target| target.id == id)
        .map(|target| target.notes)
        .unwrap_or("")
}

/// 多错误里挑「最能代表根因」的一种（限流 > 链接不可用 > 网络 > 解析）。
fn dominant_kind(kinds: &[&str]) -> &'static str {
    for candidate in [
        "rate_limited",
        "link_unavailable",
        "html_or_invalid_format",
        "network_transient",
        "parse_failed",
    ] {
        if kinds.contains(&candidate) {
            return candidate;
        }
    }
    "parse_failed"
}

/// 缓存条目在返回前按「当前 `deps-lock.json` 固定版本」重算 `currentVersion`/`updateAvailable`。
///
/// R73 Minor：缓存只应缓存「上游最新版本元数据」；应用升级换了固定版本后，24h 缓存里的
/// 旧 `currentVersion`/`updateAvailable` 会误导用户，必须在命中时重算。
fn refresh_cached_items(items: &mut [DepsUpdateItem]) {
    for item in items {
        let current = manifest::component_version(&item.component_id).map(str::to_string);
        item.update_available =
            compare_versions(current.as_deref(), item.latest_version.as_deref());
        item.current_version = current;
    }
}

/// 是否有比当前版本更新的版本（任一不可解析 → `false`，不误报）。
pub fn compare_versions(current: Option<&str>, latest: Option<&str>) -> bool {
    let (Some(current), Some(latest)) = (current, latest) else {
        return false;
    };
    // Java 版本（`8u512` / `1.8.0_512`）数字段只有主版本，必须按更新号比较。
    if let (Some(current_java), Some(latest_java)) = (
        version::parse_java_version(current),
        version::parse_java_version(latest),
    ) && current_java.update.is_some()
        && latest_java.update.is_some()
    {
        return match current_java.major.cmp(&latest_java.major) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => current_java.update < latest_java.update,
        };
    }
    let (Some(current), Some(latest)) = (Version::parse(current), Version::parse(latest)) else {
        return false;
    };
    matches!(current.cmp_numeric(&latest), std::cmp::Ordering::Less)
}

#[cfg(test)]
mod tests {
    /// R88：零延迟重试策略的检查器（生产默认 200ms 线性退避，单测不真实等待）。
    fn checker<'a>(
        fetcher: &'a dyn HttpFetcher,
        cache: impl Into<PathBuf>,
    ) -> UpdateChecker<'a> {
        UpdateChecker::new(fetcher, cache).with_retry_policy(FETCH_MAX_ATTEMPTS, Duration::ZERO)
    }
    use super::*;
    use crate::deps::downloader::MockFetcher;
    use crate::deps::test_support::TempDir;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn now_unix() -> u64 {
        static CLOCK: AtomicU64 = AtomicU64::new(1_800_000_000);
        CLOCK.fetch_add(10_000, Ordering::Relaxed)
    }

    fn settings_file(root: &TempDir) -> PathBuf {
        settings_path(root.path())
    }

    fn cache_file(root: &TempDir) -> PathBuf {
        updates_cache_path(root.path())
    }

    const MPV_JSON: &str = r#"{
        "tag_name": "v0.43.0",
        "assets": [
            {"name": "mpv-v0.43.0.tar.gz", "browser_download_url": "https://example.test/mpv.tar.gz", "size": 1234},
            {"name": "mpv-v0.43.0-x86_64-w64-mingw32-full.zip",
             "browser_download_url": "https://example.test/mpv-v0.43.0-x86_64-w64-mingw32-full.zip",
             "size": 66000000,
             "digest": "sha256:AAAA0000bbbb1111cccc2222dddd3333eeee4444ffff5555aaaa6666bbbb7777"}
        ]
    }"#;

    const CYANRIP_JSON: &str = r#"{
        "tag_name": "v0.9.4",
        "assets": [
            {"name": "cyanrip-win64.exe", "browser_download_url": "https://example.test/cyanrip-win64.exe", "size": 8000000, "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111"},
            {"name": "cyanrip-src-v0.9.4.tar.gz", "browser_download_url": "https://example.test/cyanrip-src.tar.gz"}
        ]
    }"#;

    const ADOPTIUM_JSON: &str = r#"[{
        "release_name": "jdk8u522-b09",
        "version": {"semver": "8.0.522+9"},
        "binary": {"package": {
            "name": "OpenJDK8U-jre_x64_windows_hotspot_8u522b09.zip",
            "link": "https://example.test/OpenJDK8U-jre_x64_windows_hotspot_8u522b09.zip",
            "checksum": "2222222222222222222222222222222222222222222222222222222222222222",
            "size": 40000000
        }}
    }]"#;

    const XIPH_HTML: &str = r#"<html><body>
        <a href="flac-1.4.3-win.zip">flac-1.4.3-win.zip</a>
        <a href="flac-1.5.0-win.zip">flac-1.5.0-win.zip</a>
        <a href="flac-1.6.0-win.zip">flac-1.6.0-win.zip</a>
        <a href="flac-1.6.0.tar.xz">flac-1.6.0.tar.xz</a>
    </body></html>"#;

    fn push_full_check(fetcher: &MockFetcher) {
        fetcher.push_bytes(MPV_JSON);
        fetcher.push_bytes(ADOPTIUM_JSON);
        fetcher.push_bytes(CYANRIP_JSON);
        fetcher.push_bytes(XIPH_HTML);
    }

    #[test]
    fn update_component_display_names_are_source_packages_without_gloss() {
        // 与依赖页卡片（deps::component_display_name）保持同一命名：不带括号说明。
        assert_eq!(component_display_name("mpv"), "mpv");
        assert_eq!(component_display_name("jre8"), "Temurin JRE 8");
        assert_eq!(component_display_name("cyanrip"), "cyanrip");
        assert_eq!(component_display_name("flac"), "flac");
        assert_eq!(component_display_name("unknown"), "未知组件");
        for id in UPDATE_COMPONENT_IDS {
            let name = component_display_name(id);
            assert!(!name.contains('（') && !name.contains('('), "{id}: {name}");
        }
    }

    #[test]
    fn github_release_parsing_selects_full_asset_and_normalizes_digest() {
        let release = parse_github_release(MPV_JSON).unwrap();
        assert_eq!(release.tag, "v0.43.0");
        assert_eq!(version_from_tag(&release.tag), "0.43.0");
        let asset = select_mpv_full_asset(&release.assets).unwrap();
        assert_eq!(asset.name, "mpv-v0.43.0-x86_64-w64-mingw32-full.zip");
        assert_eq!(asset.size, Some(66_000_000));
        assert_eq!(
            asset.digest.as_deref(),
            Some("aaaa0000bbbb1111cccc2222dddd3333eeee4444ffff5555aaaa6666bbbb7777")
        );

        let cyanrip = parse_github_release(CYANRIP_JSON).unwrap();
        assert_eq!(
            select_cyanrip_asset(&cyanrip.assets).unwrap().name,
            "cyanrip-win64.exe"
        );
    }

    #[test]
    fn digest_helpers_reject_bad_values_and_parse_sha256_assets() {
        assert!(normalize_digest(Some("sha256:")).is_none());
        assert!(normalize_digest(Some("not-a-hash")).is_none());
        assert!(
            normalize_digest(Some(
                "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            ))
            .is_some()
        );
        assert_eq!(
            parse_sha256_text(
                "3333333333333333333333333333333333333333333333333333333333333333  mpv.zip\n"
            )
            .as_deref(),
            Some("3333333333333333333333333333333333333333333333333333333333333333")
        );
        assert!(parse_sha256_text("abc def").is_none());
    }

    #[test]
    fn adoptium_json_parses_version_url_checksum() {
        let jre = parse_adoptium_jre(ADOPTIUM_JSON).unwrap();
        assert_eq!(jre.release_name, "jdk8u522-b09");
        assert_eq!(jre.normalized_version, "8u522");
        assert_eq!(
            jre.url,
            "https://example.test/OpenJDK8U-jre_x64_windows_hotspot_8u522b09.zip"
        );
        assert_eq!(jre.size, Some(40_000_000));
        assert_eq!(
            jre.sha256.as_deref(),
            Some("2222222222222222222222222222222222222222222222222222222222222222")
        );
    }

    #[test]
    fn xiph_listing_picks_highest_win_zip() {
        let release = parse_xiph_flac_listing(XIPH_HTML).unwrap();
        assert_eq!(release.version, "1.6.0");
        assert_eq!(release.name, "flac-1.6.0-win.zip");
        assert_eq!(
            release.url,
            "https://downloads.xiph.org/releases/flac/flac-1.6.0-win.zip"
        );
        assert!(parse_xiph_flac_listing("<html>nothing</html>").is_none());
    }

    #[test]
    fn full_check_returns_four_items_with_updates_and_writes_cache() {
        let root = TempDir::new("updates-check");
        let fetcher = MockFetcher::new();
        push_full_check(&fetcher);
        let checker = checker(&fetcher, cache_file(&root));
        let dto = checker.check(InstallChannel::Stable, false, now_unix());

        assert!(!dto.from_cache);
        assert!(dto.error.is_none());
        assert_eq!(
            dto.items
                .iter()
                .map(|item| item.component_id.as_str())
                .collect::<Vec<_>>(),
            vec!["mpv", "jre8", "cyanrip", "flac"]
        );
        let mpv = &dto.items[0];
        assert_eq!(mpv.current_version.as_deref(), Some("0.42.0"));
        assert_eq!(mpv.latest_version.as_deref(), Some("0.43.0"));
        assert!(mpv.update_available);
        assert_eq!(mpv.source, "github:mpv-player/mpv");
        assert_eq!(mpv.digest_source, "github-asset-digest");
        assert!(mpv.channel_eligible);
        let jre = &dto.items[1];
        assert_eq!(jre.latest_version.as_deref(), Some("8u522"));
        assert!(jre.update_available);
        let flac = &dto.items[3];
        assert_eq!(flac.latest_version.as_deref(), Some("1.6.0"));
        assert!(flac.latest_digest.is_none());
        assert_eq!(flac.digest_source, "none");
        assert!(flac.requires_hash_confirmation());
        // 缓存已写盘且 24h 内直接命中（不再请求上游）。
        assert!(cache_file(&root).is_file());
        let cached = checker.check(InstallChannel::Stable, false, now_unix());
        assert!(cached.from_cache);
        assert_eq!(fetcher.request_count(), 4);
    }

    /// R87（E2E F1 回归）：成功时 DTO 必须**总是**序列化 `"error":null`。
    ///
    /// 前端 `DepsUpdateItem.error` / `DepsUpdatesDto.error` 的 TS 类型是 `... | null`；
    /// 一旦字段被 `skip_serializing_if` 省略，JS 侧拿到 `undefined`，
    /// `item.error !== null` 误判为真并读取 `error.kind` → 整页错误边界。
    /// 此测试锁定线上 JSON 契约（camelCase + error 字段存在且为 null）。
    #[test]
    fn update_dto_always_serializes_error_null_for_frontend() {
        let root = TempDir::new("updates-error-null");
        let fetcher = MockFetcher::new();
        push_full_check(&fetcher);
        let checker = checker(&fetcher, cache_file(&root));
        let dto = checker.check(InstallChannel::Stable, false, now_unix());
        assert!(dto.error.is_none());
        assert!(dto.items.iter().all(|item| item.error.is_none()));

        let value = serde_json::to_value(&dto).expect("DTO 可序列化");
        // 顶层：`error` 键必须存在且为 null（不能缺字段）。
        assert!(
            value.as_object().expect("对象").contains_key("error"),
            "DepsUpdatesDto 缺少 error 字段：{value}"
        );
        assert!(value["error"].is_null(), "DepsUpdatesDto.error 应为 null");
        assert!(value["fromCache"].is_boolean(), "camelCase 契约：{value}");
        // 逐项：每个成功项都必须带 `error: null`。
        for item in value["items"].as_array().expect("items 数组") {
            assert!(
                item.as_object().expect("item 对象").contains_key("error"),
                "DepsUpdateItem 缺少 error 字段：{item}"
            );
            assert!(item["error"].is_null(), "DepsUpdateItem.error 应为 null");
            assert!(item["componentId"].is_string(), "camelCase 契约：{item}");
        }
        // 序列化后的字符串同样必须含 `"error":null`（紧凑 JSON；空格不影响断言）。
        let text = serde_json::to_string(&dto).expect("DTO 可序列化");
        assert!(text.contains("\"error\":null"), "{text}");

        // 旧缓存兼容：字段缺失（历史版本 skip 序列化）仍能反序列化为 None。
        let mut legacy = serde_json::to_value(&dto).expect("DTO 可序列化");
        legacy["error"] = serde_json::json!(null);
        for item in legacy["items"].as_array_mut().expect("items 数组") {
            item.as_object_mut().expect("item 对象").remove("error");
        }
        legacy.as_object_mut().expect("对象").remove("error");
        let parsed: DepsUpdatesDto = serde_json::from_value(legacy).expect("旧缓存兼容");
        assert!(parsed.error.is_none());
        assert!(parsed.items.iter().all(|item| item.error.is_none()));
    }

    #[test]
    fn cache_is_reused_within_24h_and_expires_after() {
        let root = TempDir::new("updates-cache");
        let fetcher = MockFetcher::new();
        push_full_check(&fetcher);
        let checker = checker(&fetcher, cache_file(&root));
        let first = checker.check(InstallChannel::Stable, false, 1_000_000);
        assert!(!first.from_cache);

        // 24h 内：命中缓存，不发请求。
        let inside = checker.check(
            InstallChannel::Stable,
            false,
            1_000_000 + UPDATE_CACHE_TTL_SECS - 1,
        );
        assert!(inside.from_cache);
        assert_eq!(inside.items, first.items);
        assert_eq!(fetcher.request_count(), 4);

        // 超过 24h：强制刷新（队列为空 → 全部失败 → 回退上次缓存 + cache_stale 错误）。
        let expired = checker.check(
            InstallChannel::Stable,
            false,
            1_000_000 + UPDATE_CACHE_TTL_SECS + 1,
        );
        assert!(expired.from_cache);
        assert_eq!(
            expired.error.as_ref().map(|error| error.kind.as_str()),
            Some("cache_stale")
        );
        // 队列为空 → 每个组件都按 R88 有界重试（3 次尝试）后才回退缓存。
        assert_eq!(
            fetcher.request_count(),
            4 + UPDATE_TARGETS.len() * FETCH_MAX_ATTEMPTS as usize
        );
    }

    #[test]
    fn force_check_bypasses_cache() {
        let root = TempDir::new("updates-force");
        let fetcher = MockFetcher::new();
        push_full_check(&fetcher);
        let checker = checker(&fetcher, cache_file(&root));
        let _ = checker.check(InstallChannel::Stable, false, 2_000_000);
        push_full_check(&fetcher);
        let forced = checker.check(InstallChannel::Stable, true, 2_000_001);
        assert!(!forced.from_cache);
        assert_eq!(fetcher.request_count(), 8);
    }

    #[test]
    fn rate_limited_upstream_maps_to_structured_error() {
        let root = TempDir::new("updates-rate-limit");
        let fetcher = MockFetcher::new();
        let body = r#"{"message":"API rate limit exceeded for 1.2.3.4.","documentation_url":"https://docs.github.com"}"#;
        fetcher.push_response_with_content_type(
            403,
            Some(body.len() as u64),
            None,
            body,
            Some("application/json; charset=utf-8"),
            None,
        );
        fetcher.push_bytes(ADOPTIUM_JSON);
        fetcher.push_response_with_content_type(
            403,
            Some(body.len() as u64),
            None,
            body,
            Some("application/json; charset=utf-8"),
            None,
        );
        fetcher.push_bytes(XIPH_HTML);
        let checker = checker(&fetcher, cache_file(&root));
        let dto = checker.check(InstallChannel::Stable, false, now_unix());
        // mpv + cyanrip 限流；jre/flac 成功 → 整体错误为 rate_limited，逐项错误可见。
        let error = dto.error.expect("整体错误");
        assert_eq!(error.kind, "rate_limited");
        assert!(error.retryable);
        assert_eq!(dto.items[0].error.as_ref().unwrap().kind, "rate_limited");
        assert_eq!(dto.items[2].error.as_ref().unwrap().kind, "rate_limited");
        assert!(dto.items[1].error.is_none());
        assert!(dto.items[3].error.is_none());
        // 部分失败不写缓存（避免把失败结果当成 24h 真值）。
        assert!(!cache_file(&root).is_file());
    }

    /// Minor R73：HTTP 429 即使没有 `rate limit` 文案也必须归类 `rate_limited`。
    #[test]
    fn http_429_without_rate_limit_text_is_still_rate_limited() {
        assert!(is_rate_limited_status(429, ""));
        assert!(is_rate_limited_status(429, "{\"message\":\"slow down\"}"));
        assert!(!is_rate_limited_status(403, "{\"message\":\"forbidden\"}"));
        assert!(is_rate_limited_status(403, "API rate limit exceeded"));
    }

    /// Minor R73：24h 缓存必须校验 `catalogVersion`（应用升级换固定版本后旧缓存立即失效）。
    #[test]
    fn cache_with_stale_catalog_version_is_ignored() {
        let root = TempDir::new("updates-cache-catalog");
        let file = cache_file(&root);
        // 手工写一份「24h 内但 catalogVersion 过旧」的缓存。
        save_updates_cache(
            &file,
            &DepsUpdatesCache {
                schema: UPDATE_CACHE_SCHEMA,
                catalog_version: manifest::deps_lock().catalog_version.saturating_sub(1),
                checked_at_unix: 1_000_000,
                channel: InstallChannel::Stable,
                items: Vec::new(),
            },
        );
        let fetcher = MockFetcher::new();
        push_full_check(&fetcher);
        let checker = checker(&fetcher, file);
        let dto = checker.check(InstallChannel::Stable, false, 1_000_001);
        assert!(!dto.from_cache, "目录版本不一致的缓存必须视为过期");
        assert_eq!(fetcher.request_count(), 4);
    }

    /// Minor R73：回退缓存时 `channel` 必须是**当前**频道（不是缓存写入时的频道），
    /// 且逐项 `currentVersion` 按当前 deps-lock 重算。
    #[test]
    fn stale_cache_fallback_uses_current_channel_and_refreshes_items() {
        let root = TempDir::new("updates-cache-channel");
        let fetcher = MockFetcher::new();
        push_full_check(&fetcher);
        let checker = checker(&fetcher, cache_file(&root));
        let _ = checker.check(InstallChannel::Stable, false, 1_000_000);
        assert!(cache_file(&root).is_file());

        // 模拟应用升级前写入的旧缓存：currentVersion 与当前 deps-lock 不一致；回退时必须
        // 按当前固定版本重算（不能把未刷新的 cache.items 原样返回给前端）。
        let cache_path = cache_file(&root);
        let mut stale = load_updates_cache(&cache_path).expect("刚写入的缓存应可读取");
        stale.items[0].current_version = Some("0.40.0".to_string());
        stale.items[0].update_available = false;
        save_updates_cache(&cache_path, &stale);

        // 队列为空：4 个组件全部失败 → 回退缓存；此时请求的是 latest 频道。
        let offline = checker.check(InstallChannel::Latest, false, 1_000_001);
        assert!(offline.from_cache);
        assert_eq!(offline.channel, InstallChannel::Latest, "必须返回当前频道");
        assert_eq!(
            offline.items[0].current_version.as_deref(),
            Some("0.42.0"),
            "回退缓存也必须按当前 deps-lock 重算 currentVersion"
        );
        assert_eq!(offline.items[0].latest_version.as_deref(), Some("0.43.0"));
        assert!(offline.items[0].update_available);
    }

    /// Minor R73：Adoptium 没有 checksum 时 `digestSource` 必须是 `none`（前端据此走显式确认）。
    #[test]
    fn adoptium_without_checksum_reports_digest_source_none() {
        const NO_CHECKSUM: &str = r#"[{
            "release_name": "jdk8u522-b09",
            "binary": {"package": {
                "name": "OpenJDK8U-jre_x64_windows_hotspot_8u522b09.zip",
                "link": "https://example.test/OpenJDK8U-jre.zip",
                "size": 40000000
            }}
        }]"#;
        let root = TempDir::new("updates-adoptium-nodigest");
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(ADOPTIUM_JSON);
        fetcher.push_bytes(NO_CHECKSUM);
        let checker = checker(&fetcher, cache_file(&root));
        let with_checksum = checker
            .check_one("jre8", Some("8u512"))
            .expect("checksum 场景");
        assert_eq!(with_checksum.digest_source, "adoptium-checksum");
        assert!(with_checksum.latest_digest.is_some());
        let without_checksum = checker
            .check_one("jre8", Some("8u512"))
            .expect("无 checksum 场景");
        assert_eq!(without_checksum.digest_source, "none");
        assert!(without_checksum.latest_digest.is_none());
        assert!(without_checksum.requires_hash_confirmation());
    }

    #[test]
    fn offline_without_cache_returns_structured_network_error() {
        let root = TempDir::new("updates-offline");
        let fetcher = MockFetcher::new();
        for _ in 0..4 {
            fetcher.push_error("connection refused");
        }
        let checker = checker(&fetcher, cache_file(&root));
        let dto = checker.check(InstallChannel::Stable, false, now_unix());
        let error = dto.error.expect("整体错误");
        assert_eq!(error.kind, "network_transient");
        assert!(error.retryable);
        assert!(!dto.from_cache);
        assert_eq!(dto.items.len(), 4);
        assert!(dto.items.iter().all(|item| item.error.is_some()));
    }

    #[test]
    fn html_page_instead_of_json_is_classified() {
        let root = TempDir::new("updates-html");
        let fetcher = MockFetcher::new();
        fetcher.push_html("<html>proxy login</html>");
        fetcher.push_html("<html>proxy login</html>");
        fetcher.push_html("<html>proxy login</html>");
        let html = "<html><a href=\"flac-1.5.0-win.zip\">flac</a></html>";
        fetcher.push_response_with_content_type(
            200,
            Some(html.len() as u64),
            None,
            html,
            Some("text/html"),
            None,
        );
        let checker = checker(&fetcher, cache_file(&root));
        let dto = checker.check(InstallChannel::Stable, false, now_unix());
        assert_eq!(
            dto.items[0].error.as_ref().unwrap().kind,
            "html_or_invalid_format"
        );
        assert_eq!(
            dto.items[2].error.as_ref().unwrap().kind,
            "html_or_invalid_format"
        );
        // Xiph 目录索引本身就是 HTML：只要能解析出链接就算成功。
        assert!(dto.items[3].error.is_none());
        assert_eq!(dto.items[3].latest_version.as_deref(), Some("1.5.0"));
    }

    #[test]
    fn digest_fallback_reads_sha256_asset_when_release_has_no_digest() {
        let root = TempDir::new("updates-sha-asset");
        let fetcher = MockFetcher::new();
        let json = r#"{
            "tag_name": "v0.43.0",
            "assets": [
                {"name": "mpv-v0.43.0-x86_64-w64-mingw32-full.zip",
                 "browser_download_url": "https://example.test/mpv.zip", "size": 10},
                {"name": "mpv-v0.43.0-x86_64-w64-mingw32-full.zip.sha256",
                 "browser_download_url": "https://example.test/mpv.zip.sha256", "size": 80}
            ]
        }"#;
        fetcher.push_bytes(json);
        fetcher.push_bytes(
            "4444444444444444444444444444444444444444444444444444444444444444  mpv.zip\n",
        );
        fetcher.push_bytes(ADOPTIUM_JSON);
        fetcher.push_bytes(CYANRIP_JSON);
        fetcher.push_bytes(XIPH_HTML);
        let checker = checker(&fetcher, cache_file(&root));
        let dto = checker.check(InstallChannel::Stable, false, now_unix());
        let mpv = &dto.items[0];
        assert_eq!(mpv.digest_source, "sha256-asset");
        assert_eq!(
            mpv.latest_digest.as_deref(),
            Some("4444444444444444444444444444444444444444444444444444444444444444")
        );
    }

    #[test]
    fn settings_default_stable_roundtrip_and_invalid_json_fallback() {
        let root = TempDir::new("updates-settings");
        let path = settings_file(&root);
        // 不存在 → 默认 stable，不报错。
        assert_eq!(
            load_settings(&path).unwrap().update_channel,
            InstallChannel::Stable
        );

        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let saved = set_channel_setting(&path, InstallChannel::Latest, now).unwrap();
        assert_eq!(saved.update_channel, InstallChannel::Latest);
        assert!(saved.updated_at.is_some());
        // 重新读取 + JSON 字段 camelCase。
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"updateChannel\": \"latest\""), "{text}");
        assert_eq!(
            load_settings(&path).unwrap().update_channel,
            InstallChannel::Latest
        );

        // 写回 stable。
        set_channel_setting(&path, InstallChannel::Stable, now).unwrap();
        assert_eq!(
            load_settings(&path).unwrap().update_channel,
            InstallChannel::Stable
        );

        // 损坏 JSON → 结构化错误，调用方回退 stable。
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_settings(&path).is_err());
        let (channel, error) = channel_setting_or_default(&path);
        assert_eq!(channel, InstallChannel::Stable);
        assert!(error.unwrap().contains("格式错误"));
        // 未知 schema → 错误，不静默猜测。
        std::fs::write(&path, br#"{"schema":99,"updateChannel":"latest"}"#).unwrap();
        assert!(matches!(
            load_settings(&path),
            Err(SettingsError::UnsupportedSchema { found: 99, .. })
        ));
    }

    #[test]
    fn version_comparison_and_eligibility_are_stable() {
        assert!(compare_versions(Some("0.42.0"), Some("0.43.0")));
        assert!(!compare_versions(Some("0.42.0"), Some("0.42.0")));
        assert!(!compare_versions(Some("0.43.0"), Some("0.42.0")));
        assert!(!compare_versions(None, Some("0.43.0")));
        assert!(!compare_versions(Some("bad"), Some("0.43.0")));
        assert!(is_latest_eligible("mpv"));
        assert!(is_latest_eligible("flac"));
        assert!(!is_latest_eligible("libmmbd"));
        assert!(!is_latest_eligible("keydb"));
        assert_eq!(
            normalize_jre_version("jdk8u522-b09").as_deref(),
            Some("8u522")
        );
        assert_eq!(normalize_jre_version("8u512").as_deref(), Some("8u512"));
        assert_eq!(
            normalize_jre_version("OpenJDK8U-jre_x64_windows_hotspot_8u512b09").as_deref(),
            Some("8u512")
        );
    }

    #[test]
    fn channel_enum_serializes_lowercase_and_parses_case_insensitively() {
        assert_eq!(
            serde_json::to_string(&InstallChannel::Stable).unwrap(),
            "\"stable\""
        );
        assert_eq!(
            serde_json::to_string(&InstallChannel::Latest).unwrap(),
            "\"latest\""
        );
        assert_eq!(
            InstallChannel::parse(" LATEST "),
            Some(InstallChannel::Latest)
        );
        assert_eq!(
            InstallChannel::parse("stable"),
            Some(InstallChannel::Stable)
        );
        assert!(InstallChannel::parse("beta").is_none());
        assert_eq!(InstallChannel::Latest.label(), "实验（latest）");
    }

    // ─── R88：fetch_text 有界重试（仅 transient；保留结构化 kind）──────────

    #[test]
    fn fetch_text_retries_transport_error_then_succeeds() {
        let fetcher = MockFetcher::new();
        fetcher.push_error("connection reset by peer");
        fetcher.push_bytes("{\"ok\":true}");
        let text =
            fetch_text_with_retry(&fetcher, "https://example.test/x", 1024, 3, Duration::ZERO)
                .expect("第二次应成功");
        assert_eq!(text, "{\"ok\":true}");
        assert_eq!(fetcher.request_count(), 2);
    }

    #[test]
    fn fetch_text_retries_5xx_then_succeeds() {
        let fetcher = MockFetcher::new();
        fetcher.push_response(503, None, None, Vec::new(), None);
        fetcher.push_bytes("[]");
        let text =
            fetch_text_with_retry(&fetcher, "https://example.test/x", 1024, 3, Duration::ZERO)
                .expect("5xx 后重试应成功");
        assert_eq!(text, "[]");
        assert_eq!(fetcher.request_count(), 2);
    }

    #[test]
    fn fetch_text_retries_429_then_succeeds() {
        let fetcher = MockFetcher::new();
        fetcher.push_response_with_content_type(
            429,
            Some(0),
            None,
            "",
            Some("application/json"),
            None,
        );
        fetcher.push_bytes("[{}]");
        let text =
            fetch_text_with_retry(&fetcher, "https://example.test/x", 1024, 3, Duration::ZERO)
                .expect("429 退避后应成功");
        assert_eq!(fetcher.request_count(), 2, "{text}");
    }

    #[test]
    fn fetch_text_does_not_retry_404_or_html() {
        // 404：确定性不可用，不重试。
        let fetcher = MockFetcher::new();
        fetcher.push_response(404, None, None, Vec::new(), None);
        let error =
            fetch_text_with_retry(&fetcher, "https://example.test/missing", 1024, 3, Duration::ZERO)
                .expect_err("404 必须失败");
        assert_eq!(error.kind, "link_unavailable");
        assert_eq!(fetcher.request_count(), 1, "404 不得重试");

        // HTML 代理页：不重试（重试只会拿到同一登录页）。
        let fetcher = MockFetcher::new();
        fetcher.push_html("<html>proxy login</html>");
        let error =
            fetch_text_with_retry(&fetcher, "https://example.test/x", 1024, 3, Duration::ZERO)
                .expect_err("HTML 必须失败");
        assert_eq!(error.kind, "html_or_invalid_format");
        assert_eq!(fetcher.request_count(), 1, "HTML 不得重试");
    }

    #[test]
    fn fetch_text_does_not_retry_github_403_rate_limit() {
        // GitHub 403 + `rate limit` 文案：立即归类限流且**不重试**（重试会继续消耗配额）。
        let fetcher = MockFetcher::new();
        let body = r#"{"message":"API rate limit exceeded for 1.2.3.4."}"#;
        fetcher.push_response_with_content_type(
            403,
            Some(body.len() as u64),
            None,
            body,
            Some("application/json"),
            None,
        );
        let error =
            fetch_text_with_retry(&fetcher, "https://example.test/x", 1024, 3, Duration::ZERO)
                .expect_err("403 限流必须失败");
        assert_eq!(error.kind, "rate_limited");
        assert_eq!(fetcher.request_count(), 1);
    }

    #[test]
    fn fetch_text_exhausts_transient_retries_with_attempt_count() {
        let fetcher = MockFetcher::new();
        for _ in 0..FETCH_MAX_ATTEMPTS {
            fetcher.push_error("connection refused");
        }
        let error =
            fetch_text_with_retry(&fetcher, "https://example.test/x", 1024, 3, Duration::ZERO)
                .expect_err("重试耗尽必须失败");
        assert_eq!(error.kind, "network_transient", "最终错误 kind 必须保留");
        assert!(error.retryable);
        assert!(error.message.contains("已尝试 3 次"), "{}", error.message);
        assert_eq!(fetcher.request_count(), FETCH_MAX_ATTEMPTS as usize);
    }

    #[test]
    fn fetch_text_429_exhaustion_keeps_rate_limited_kind() {
        let fetcher = MockFetcher::new();
        for _ in 0..FETCH_MAX_ATTEMPTS {
            fetcher.push_response(429, None, None, Vec::new(), None);
        }
        let error =
            fetch_text_with_retry(&fetcher, "https://example.test/x", 1024, 3, Duration::ZERO)
                .expect_err("持续 429 必须失败");
        assert_eq!(error.kind, "rate_limited");
        assert_eq!(fetcher.request_count(), FETCH_MAX_ATTEMPTS as usize);
    }

    #[test]
    fn update_checker_uses_bounded_retry_for_upstream_failure() {
        let root = TempDir::new("updates-retry");
        let fetcher = MockFetcher::new();
        let checker = checker(&fetcher, cache_file(&root));
        let dto = checker.check(InstallChannel::Stable, false, now_unix());
        assert_eq!(
            dto.error.as_ref().map(|error| error.kind.as_str()),
            Some("network_transient")
        );
        // 4 个组件 ×（1 次 + 2 次重试）。
        assert_eq!(
            fetcher.request_count(),
            UPDATE_TARGETS.len() * FETCH_MAX_ATTEMPTS as usize
        );
    }
}
