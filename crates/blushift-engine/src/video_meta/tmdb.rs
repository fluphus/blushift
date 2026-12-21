//! R136：TMDB（The Movie Database）影视元数据刮削后端（BD/DVD）。
//!
//! ## 范围
//!
//! - 用户显式触发的 **单次搜索**（`GET /3/search/movie`）与 **电影详情**
//!   （`GET /3/movie/{id}?append_to_response=credits`，一次请求同时取演职员表）；
//! - 应用时写 Kodi 风格 movie NFO（文件目标 `<stem>.nfo`；目录目标 `movie.nfo`）
//!   与海报（文件目标 `<stem>-poster.jpg`；目录目标 `poster.jpg`），
//!   **不重新封装 MKV、不改用户媒体文件**；
//! - 封面预览受 WebView CSP 限制：后端有界下载后以 `data:<mime>;base64,…`
//!   返回，不把远程 https 图片直接交给 `<img>`。
//!
//! ## 密钥（API Key / Read Access Token）
//!
//! - 由用户在 UI 输入，Windows 后端用 **Windows DPAPI**（当前用户绑定）加密后写
//!   `%LOCALAPPDATA%\Blushift\tmdb-settings.json`，**明文不落盘**；Linux 使用
//!   `linux-0600:` 前缀 + base64 的 owner-only 存储，并强制设置文件 `0600`；
//! - 请求时二选一自动识别：v4 Read Access Token（JWT，`eyJ…`）走
//!   `Authorization: Bearer …`；v3 API Key 走 `api_key` query 参数；
//! - 密钥**绝不写日志/遥测**，错误消息对密钥做脱敏（即使底层传输错误带上
//!   含 key 的 URL 也会被替换为 `<redacted>`）；前端 DTO 只回传
//!   `apiKeyConfigured: bool`，不回传明文；
//! - 支持清除（`clearApiKey`）。
//!
//! ## 网络 / 安全约束（复用 R88/R100 设施）
//!
//! - 传输层只依赖 [`crate::cd::online::HttpTransport`]（生产 `UreqTransport` /
//!   单测 `MockTransport`），`cargo test --lib` 不会建立任何 socket；
//! - 来源白名单 [`TMDB_ALLOWLIST`]（`api.themoviedb.org` / `image.tmdb.org`），
//!   请求 URL 与重定向最终 URL 都校验（跨域 → `TMDB_REDIRECT_REJECTED`）；
//! - 响应体有界：JSON ≤1 MiB；缩略图 ≤512 KiB、详情预览 ≤2 MiB、海报 ≤10 MiB
//!   （声明长度与实际字节双校验）；海报必须 `image/*` Content-Type + JPEG/PNG 魔数；
//! - 串行限流：API ≥250 ms/请求，图片 CDN ≥100 ms/请求；有界重试
//!   [`RetryPolicy::metadata`]（3 次、指数退避、取消/预算感知）；
//! - 缓存：进程内 [`MemoryCache`]（搜索 30 min、详情 6 h），网络/服务器失败时
//!   回退过期缓存并在 warnings 显式标注「可能过期」；
//! - 路径限制：输出路径必须是绝对路径且有已存在目录；sidecar 文件名由后端
//!   固定派生（`movie.nfo`/`poster.jpg` 或 `<stem>.nfo`/`<stem>-poster.jpg`），
//!   写盘前断言落点父目录 == 规范化后的输出目录，用户无法用文件名逃逸目录；
//! - NFO 所有文本做 XML 1.0 转义 + 非法控制字符清洗。
//!
//! ## 合规边界（数据来源/署名）
//!
//! TMDB API 条款要求保留署名：本产品使用 TMDB API 获取数据，但未获 TMDB
//! 认可或认证（"This product uses the TMDB API but is not endorsed or
//! certified by TMDB."）。API 端点/字段依据 TMDB 官方文档
//! （<https://developer.themoviedb.org/docs>）与公开客户端实现（Kodi TMDB
//! scraper 的字段映射思路）整理；**未复制任何第三方源代码**，不新增 crate。
//! 数据只用于用户个人离线媒体整理，不镜像/不批量/不做公开服务。
//!
//! ## 实现边界
//!
//! `video_meta/tmdb.rs` 不直接依赖 `ureq`；命令层在本模块内实现（不修改
//! `commands.rs`），`lib.rs` 只追加模块声明与命令注册。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cd::online::cache::MemoryCache;
use crate::cd::online::clock::{RateLimiter, SharedClock, SystemClock};
use crate::cd::online::http::{
    HostAllowlist, HttpGate, MAX_COVER_RESPONSE_BYTES, MAX_JSON_RESPONSE_BYTES, OnlineDiagnostics,
    OnlineFailureKind, RetryPolicy, SharedTransport, get_with_retry_allowed,
};
use crate::cd::online::metadata::{image_dimensions, image_mime, normalize_search_query};
use crate::deps::env::ProbeEnv;

// ----------------------------------------------------------------------
// 常量（API 端点 / 限流 / 缓存 / 上限）
// ----------------------------------------------------------------------

/// TMDB API 基地址（官方 v3；v4 Read Access Token 共用同一组端点）。
pub const TMDB_API_BASE: &str = "https://api.themoviedb.org";

/// TMDB 图片 CDN 基地址。
pub const TMDB_IMAGE_BASE: &str = "https://image.tmdb.org";

/// TMDB 网页基地址（结果回链，仅展示/复制，不自动打开）。
pub const TMDB_SITE_BASE: &str = "https://www.themoviedb.org";

/// R100 风格来源白名单：API 与图片 CDN（精确主机，拒绝子域伪装）。
pub const TMDB_ALLOWLIST: HostAllowlist =
    HostAllowlist::new(&["api.themoviedb.org", "image.tmdb.org"], &[]);

/// 显式 User-Agent（与应用其它联网功能一致）。
pub const TMDB_USER_AGENT: &str = crate::cd::online::DEFAULT_USER_AGENT;

/// TMDB API 串行限流：官方约 50 req/s，客户端保守取 250 ms/请求。
pub const TMDB_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// 图片 CDN 串行限流（与 API 限流分开；一次搜索最多 10 张缩略图）。
pub const TMDB_COVER_MIN_INTERVAL: Duration = Duration::from_millis(100);

/// 单次搜索最多为多少条结果加载缩略图（控制单次请求量/IPC 体积）。
pub const TMDB_SEARCH_COVER_LIMIT: usize = 10;

/// TV 搜索单次最多返回条数（不下载封面，轻量快速；避免一次 IPC 过大）。
pub const TMDB_TV_SEARCH_LIMIT: usize = 15;

/// TV 季号上限（防止构造异常 URL；TMDB 现有剧集远低于 200 季）。
pub const TMDB_TV_SEASON_MAX: u32 = 200;

/// 搜索缩略图字节上限（`w342` 常见 20–80 KiB）。
pub const TMDB_THUMB_MAX_BYTES: usize = 512 * 1024;

/// 详情预览字节上限（`w500` 常见 50–300 KiB）。
pub const TMDB_PREVIEW_MAX_BYTES: usize = 2 * 1024 * 1024;

/// 应用写海报的字节上限（与全局封面限制一致：10 MiB）。
pub const TMDB_POSTER_MAX_BYTES: usize = MAX_COVER_RESPONSE_BYTES;

/// 搜索缓存 TTL（30 分钟）。
pub const TMDB_SEARCH_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

/// 电影详情缓存 TTL（6 小时）。
pub const TMDB_MOVIE_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// 单次命令的在线时间预算（覆盖有限重试）。
pub const TMDB_COMMAND_BUDGET: Duration = Duration::from_secs(45);

/// JSON 请求的 `Accept`。
const TMDB_ACCEPT: &str = "application/json";

/// 图片请求的 `Accept`。
const TMDB_IMAGE_ACCEPT: &str = "image/jpeg, image/png, image/*;q=0.8";

/// 设置文件 schema 版本。
pub const TMDB_SETTINGS_SCHEMA: u32 = 1;

/// 设置文件名（`%LOCALAPPDATA%\Blushift\tmdb-settings.json`）。
pub const TMDB_SETTINGS_FILE_NAME: &str = "tmdb-settings.json";

/// 默认语言（中文优先；TMDB 中文片名覆盖度通常足够）。
pub const TMDB_DEFAULT_LANGUAGE: &str = "zh-CN";

/// 密钥最大长度（v4 JWT 约 200+ 字符；防超长垃圾写入）。
pub const TMDB_MAX_API_KEY_LEN: usize = 512;

/// 稳定错误码：未配置密钥（缺失）。
pub const TMDB_API_KEY_MISSING_CODE: &str = "TMDB_API_KEY_MISSING";
/// 稳定错误码：密钥格式非法。
pub const TMDB_INVALID_API_KEY_CODE: &str = "TMDB_INVALID_API_KEY";
/// 稳定错误码：认证失败（HTTP 401/403；密钥无效/无权限）。
pub const TMDB_AUTH_FAILED_CODE: &str = "TMDB_AUTH_FAILED";
/// 稳定错误码：搜索关键词为空。
pub const TMDB_INVALID_KEYWORD_CODE: &str = "TMDB_INVALID_KEYWORD";
/// 稳定错误码：年份非法。
pub const TMDB_INVALID_YEAR_CODE: &str = "TMDB_INVALID_YEAR";
/// 稳定错误码：语言非法。
pub const TMDB_INVALID_LANGUAGE_CODE: &str = "TMDB_INVALID_LANGUAGE";
/// 稳定错误码：电影 id 非法。
pub const TMDB_INVALID_MOVIE_ID_CODE: &str = "TMDB_INVALID_MOVIE_ID";
/// 稳定错误码：剧集 id 非法。
pub const TMDB_INVALID_TV_ID_CODE: &str = "TMDB_INVALID_TV_ID";
/// 稳定错误码：季号非法（0–200；0 = 特别篇）。
pub const TMDB_INVALID_SEASON_CODE: &str = "TMDB_INVALID_SEASON_NUMBER";
/// 稳定错误码：输出路径非法（非绝对路径/父目录不存在/文件名主干非法）。
pub const TMDB_INVALID_OUTPUT_PATH_CODE: &str = "TMDB_INVALID_OUTPUT_PATH";
/// 稳定错误码：TMDB 明确无此电影（404）。
pub const TMDB_NOT_IN_DATABASE_CODE: &str = "TMDB_NOT_IN_DATABASE";
/// 稳定错误码：网络连接失败（DNS/TLS/超时/断流/5xx 重试耗尽）。
pub const TMDB_NETWORK_FAILURE_CODE: &str = "TMDB_NETWORK_FAILURE";
/// 稳定错误码：限流（429 重试耗尽）。
pub const TMDB_RATE_LIMITED_CODE: &str = "TMDB_RATE_LIMITED";
/// 稳定错误码：服务器确定性错误（非 2xx 且非 404/401/403）。
pub const TMDB_SERVER_ERROR_CODE: &str = "TMDB_SERVER_ERROR";
/// 稳定错误码：在线请求被取消/时间预算耗尽。
pub const TMDB_CANCELLED_CODE: &str = "TMDB_CANCELLED";
/// 稳定错误码：重定向最终 URL 不在白名单（跨域，已拒绝）。
pub const TMDB_REDIRECT_REJECTED_CODE: &str = "TMDB_REDIRECT_REJECTED";
/// 稳定错误码：响应体超限。
pub const TMDB_RESPONSE_TOO_LARGE_CODE: &str = "TMDB_RESPONSE_TOO_LARGE";
/// 稳定错误码：响应不是可解析的 JSON/字段非法。
pub const TMDB_INVALID_RESPONSE_CODE: &str = "TMDB_INVALID_RESPONSE";
/// 稳定错误码：电影没有海报。
pub const TMDB_COVER_NOT_FOUND_CODE: &str = "TMDB_COVER_NOT_FOUND";
/// 稳定错误码：图片 URL 主机不在白名单。
pub const TMDB_COVER_HOST_REJECTED_CODE: &str = "TMDB_COVER_HOST_REJECTED";
/// 稳定错误码：海报下载失败（网络/HTTP 错误）。
pub const TMDB_COVER_DOWNLOAD_FAILED_CODE: &str = "TMDB_COVER_DOWNLOAD_FAILED";
/// 稳定错误码：海报字节超过该用途上限。
pub const TMDB_COVER_TOO_LARGE_CODE: &str = "TMDB_COVER_TOO_LARGE";
/// 稳定错误码：海报响应不是 JPEG/PNG（或 Content-Type 非 image/*）。
pub const TMDB_COVER_INVALID_IMAGE_CODE: &str = "TMDB_COVER_INVALID_IMAGE";
/// 稳定错误码：NFO/海报/设置写盘失败。
pub const TMDB_IO_ERROR_CODE: &str = "TMDB_IO_ERROR";
/// 稳定错误码：设置文件损坏/不支持 schema。
pub const TMDB_SETTINGS_INVALID_CODE: &str = "TMDB_SETTINGS_INVALID";
/// 稳定错误码：DPAPI 加密密钥失败（拒绝明文落盘）。
pub const TMDB_KEY_PROTECT_FAILED_CODE: &str = "TMDB_KEY_PROTECT_FAILED";

/// 数据来源标识（前端徽标）。
pub const TMDB_SOURCE: &str = "tmdb";
/// 数据来源展示名。
pub const TMDB_SOURCE_LABEL: &str = "TMDB";
/// UI 归属文案（TMDB 条款要求保留）。
pub const TMDB_ATTRIBUTION: &str =
    "数据来源：TMDB (The Movie Database)。本产品使用 TMDB API 获取数据，但未获 TMDB 认可或认证。";
/// 合规说明（写进 UI 折叠说明）。
pub const TMDB_TERMS_NOTE: &str = "TMDB 数据仅用于个人离线媒体整理：单次手动搜索、不后台轮询、\
不批量抓取、不镜像数据库、不做公开服务。本产品使用 TMDB API 获取数据，但未获 TMDB 认可或认证。\
海报版权归原权利人，仅写入用户本机媒体目录。";

// ----------------------------------------------------------------------
// 错误（结构化、可复制）
// ----------------------------------------------------------------------

/// TMDB 刮削的结构化错误。
///
/// 命令层返回 `Err("[CODE] message")`（与项目其它命令一致），UI 可复制整段；
/// `retryable` 供前端提示「稍后重试」而不重试确定性错误。消息中绝不含密钥。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmdbError {
    /// 稳定错误码（`TMDB_*`）。
    pub code: &'static str,
    /// 中文可复制诊断（已对密钥脱敏）。
    pub message: String,
    /// 是否瞬时错误（网络/限流/超时）。
    pub retryable: bool,
}

impl TmdbError {
    /// 构造错误。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }

    /// 替换错误码（保留脱敏后的消息）。
    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = code;
        self
    }

    /// 把 `OnlineDiagnostics` 映射为稳定错误码。
    ///
    /// **不拼接 `diagnostics.describe()`**（其中含完整 URL；v3 API Key 在 query
    /// 中会泄漏），只取 host/状态码/尝试次数等非敏感信息，并对消息二次脱敏。
    pub fn from_diagnostics(diagnostics: &OnlineDiagnostics, api_key: &str) -> Self {
        if matches!(diagnostics.http_status, Some(401 | 403)) {
            return Self {
                code: TMDB_AUTH_FAILED_CODE,
                message: redact_secret(
                    &format!(
                        "TMDB 认证失败（HTTP {}）：API Key/Token 无效、已过期或没有权限；\
                         请检查密钥（v3 API Key 或 v4 Read Access Token）后重试",
                        diagnostics.http_status.unwrap_or(0)
                    ),
                    api_key,
                ),
                retryable: false,
            };
        }
        let (code, retryable) = match diagnostics.kind {
            OnlineFailureKind::NotInDatabase => (TMDB_NOT_IN_DATABASE_CODE, false),
            OnlineFailureKind::NetworkFailure => (TMDB_NETWORK_FAILURE_CODE, true),
            OnlineFailureKind::RateLimited => (TMDB_RATE_LIMITED_CODE, true),
            OnlineFailureKind::Cancelled => (TMDB_CANCELLED_CODE, false),
            OnlineFailureKind::ServerError => (TMDB_SERVER_ERROR_CODE, false),
            OnlineFailureKind::RedirectRejected => (TMDB_REDIRECT_REJECTED_CODE, false),
            OnlineFailureKind::UnverifiedOffline => (TMDB_NETWORK_FAILURE_CODE, true),
            OnlineFailureKind::ChecksumMismatch | OnlineFailureKind::NotChecked => {
                (TMDB_SERVER_ERROR_CODE, false)
            }
        };
        let code = if diagnostics.last_error_kind == "response_too_large" {
            TMDB_RESPONSE_TOO_LARGE_CODE
        } else {
            code
        };
        let status = diagnostics
            .http_status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "-".to_owned());
        let message = format!(
            "TMDB 请求失败（host={}；http={status}；attempts={}）：{}",
            diagnostics.host,
            diagnostics.attempts,
            failure_reason_zh(diagnostics)
        );
        Self {
            code,
            message: redact_secret(&message, api_key),
            retryable,
        }
    }
}

impl fmt::Display for TmdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for TmdbError {}

/// 底层失败类型 → 中文原因（不含 URL，v3 API Key 不会经此泄漏）。
fn failure_reason_zh(diagnostics: &OnlineDiagnostics) -> &'static str {
    match diagnostics.last_error_kind {
        "timeout" => "请求超时（网络不可达或过慢）",
        "transport" => "网络连接失败（DNS/TLS/连接中断），请检查网络/代理",
        "http_429" => "请求过于频繁（被限流），请稍后重试",
        "http_5xx" => "TMDB 服务器错误，请稍后重试",
        "http_4xx" => "请求被拒绝（HTTP 4xx）",
        "response_too_large" => "响应体超过上限，已中止读取",
        "budget_exhausted" => "在线查询时间预算耗尽",
        "cancelled" => "查询已取消",
        "redirect_rejected" => "重定向目标不在来源白名单，已拒绝",
        _ => "未知网络错误",
    }
}

/// 对消息中的密钥做脱敏（明文 + URL 编码两种形式；防御底层错误消息带 URL）。
pub fn redact_secret(text: &str, secret: &str) -> String {
    let secret = secret.trim();
    if secret.is_empty() {
        return text.to_owned();
    }
    let mut output = text.replace(secret, "<redacted>");
    let encoded = percent_encode(secret);
    if encoded != secret {
        output = output.replace(&encoded, "<redacted>");
    }
    output
}

// ----------------------------------------------------------------------
// DTO（camelCase，前端 types.ts 一一对应）
// ----------------------------------------------------------------------

/// 封面预览/缓存结果（CSP 限制下前端用 `dataUrl` 展示；`cachePath` 供排障/复用）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbCoverDto {
    /// 状态：`fetched` / `noCover` / `failed` / `skipped` / `notRequested`。
    pub status: String,
    /// `data:<mime>;base64,…`（≤5 MiB，供 `<img>` 在 CSP `img-src data:` 下显示）。
    pub data_url: Option<String>,
    /// 本地缓存文件绝对路径（应用时复用同一份字节写 poster）。
    pub cache_path: Option<String>,
    /// 实际下载 URL（图片 CDN）。
    pub url: Option<String>,
    /// 图片 MIME（`image/jpeg` / `image/png`）。
    pub mime: Option<String>,
    /// 字节数。
    pub bytes: Option<u64>,
    /// 像素宽（可解析时）。
    pub width: Option<u32>,
    /// 像素高（可解析时）。
    pub height: Option<u32>,
    /// 错误/降级原因（可复制）。
    pub message: Option<String>,
}

/// 搜索结果条目（TMDB `/search/movie`）。
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbSearchItemDto {
    /// TMDB 电影 id。
    pub id: u64,
    /// 当前语言标题（`language` 参数）。
    pub title: String,
    /// 原始语言标题。
    pub original_title: String,
    /// 上映日期（`YYYY-MM-DD`；TMDB 未知时为空）。
    pub release_date: Option<String>,
    /// 年份（由上映日期取前 4 位）。
    pub year: Option<u32>,
    /// 简介（当前语言）。
    pub overview: Option<String>,
    /// 海报相对路径（`/abc.jpg`）。
    pub poster_path: Option<String>,
    /// 海报缩略图 URL（`w342`；仅展示用，前端不直接加载远程图）。
    pub poster_url: Option<String>,
    /// 背景图相对路径。
    pub backdrop_path: Option<String>,
    /// 评分（0–10；无评分 `null`）。
    pub score: Option<f64>,
    /// 评分人数。
    pub vote_count: Option<u32>,
    /// 原始语言（ISO 639-1）。
    pub original_language: Option<String>,
    /// 是否成人内容（搜索请求固定 `include_adult=false`）。
    pub adult: bool,
    /// TMDB 电影页 URL（来源回链）。
    pub tmdb_url: String,
    /// 封面缩略图预览（CSP 限制下用 dataUrl 展示；下载失败只降级）。
    pub cover: Option<TmdbCoverDto>,
}

/// 演员（TMDB `credits.cast`）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbActorDto {
    /// 演员名。
    pub name: String,
    /// 角色名（可能为空）。
    pub character: Option<String>,
    /// 演职员表顺序（TMDB `order`）。
    pub order: Option<u32>,
}

/// 电影详情（TMDB `/movie/{id}` + `credits`）。
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbMovieDto {
    /// TMDB 电影 id。
    pub id: u64,
    /// 当前语言标题。
    pub title: String,
    /// 原始语言标题。
    pub original_title: String,
    /// 上映日期（`YYYY-MM-DD`）。
    pub release_date: Option<String>,
    /// 年份。
    pub year: Option<u32>,
    /// 片长（分钟）。
    pub runtime_minutes: Option<u32>,
    /// 类型（当前语言）。
    pub genres: Vec<String>,
    /// 简介（当前语言）。
    pub overview: Option<String>,
    /// 宣传语。
    pub tagline: Option<String>,
    /// 海报相对路径（`/abc.jpg`）。
    pub poster_path: Option<String>,
    /// 海报预览 URL（`w500`）。
    pub poster_url: Option<String>,
    /// 背景图相对路径。
    pub backdrop_path: Option<String>,
    /// 背景图 URL（`w780`）。
    pub backdrop_url: Option<String>,
    /// 评分（0–10；无评分 `null`）。
    pub score: Option<f64>,
    /// 评分人数。
    pub vote_count: Option<u32>,
    /// 原始语言。
    pub original_language: Option<String>,
    /// IMDb id（`tt…`；没有则 `null`）。
    pub imdb_id: Option<String>,
    /// 是否成人内容。
    pub adult: bool,
    /// 发行状态（Released 等；TMDB 原始英文）。
    pub status: Option<String>,
    /// 官方主页（仅展示/复制，不自动打开）。
    pub homepage: Option<String>,
    /// 制作公司（供 NFO `<studio>`）。
    pub studios: Vec<String>,
    /// 制作国家/地区。
    pub countries: Vec<String>,
    /// 对白语言（英文名）。
    pub spoken_languages: Vec<String>,
    /// 导演（crew `job=Director`）。
    pub directors: Vec<String>,
    /// 编剧（crew `job=Screenplay/Writer/Story/Teleplay`）。
    pub writers: Vec<String>,
    /// 演员（按 TMDB `order` 升序，最多 20 条）。
    pub actors: Vec<TmdbActorDto>,
    /// TMDB 电影页 URL。
    pub tmdb_url: String,
    /// 详情封面预览（CSP 限制下用 dataUrl 展示）。
    pub cover: Option<TmdbCoverDto>,
}

/// 一次搜索的结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbSearchDto {
    /// 规范化后的查询词。
    pub keyword: String,
    /// 年份过滤。
    pub year: Option<u32>,
    /// 生效语言（`zh-CN` 等）。
    pub language: String,
    /// 匹配总数（TMDB `total_results`）。
    pub total: u32,
    /// 结果条目（单页上限 20）。
    pub items: Vec<TmdbSearchItemDto>,
    /// 来源 id（固定 `tmdb`）。
    pub source: String,
    /// 来源展示名。
    pub source_label: String,
    /// 归属文案（TMDB 条款要求）。
    pub attribution: String,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 缓存年龄秒（命中缓存时）。
    pub cache_age_seconds: Option<u64>,
    /// 非致命告警（空结果/截断/过期缓存回退/封面预览失败摘要/设置警告）。
    pub warnings: Vec<String>,
    /// 查询时间（UTC ISO-8601）。
    pub fetched_at: String,
}

/// 电影详情结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbMovieReportDto {
    /// 电影详情。
    pub movie: TmdbMovieDto,
    /// 来源 id（固定 `tmdb`）。
    pub source: String,
    /// 来源展示名。
    pub source_label: String,
    /// 归属文案。
    pub attribution: String,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 缓存年龄秒。
    pub cache_age_seconds: Option<u64>,
    /// 非致命告警。
    pub warnings: Vec<String>,
    /// 查询时间（UTC ISO-8601）。
    pub fetched_at: String,
}

/// 电视剧搜索结果条目（TMDB `/search/tv`；不下载封面，轻量快速）。
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbTvSearchItemDto {
    /// TMDB 剧集 id。
    pub id: u32,
    /// 当前语言剧名（`language` 参数）。
    pub name: String,
    /// 原始语言剧名（可能为空）。
    pub original_name: Option<String>,
    /// 首播日期（`YYYY-MM-DD`；TMDB 未知时为空）。
    pub first_air_date: Option<String>,
    /// 年份（由首播日期取前 4 位）。
    pub year: Option<u32>,
    /// 简介（当前语言）。
    pub overview: Option<String>,
    /// 评分（0–10；无评分 `null`）。
    pub vote_average: Option<f64>,
    /// TMDB 剧集页 URL（来源回链）。
    pub url: String,
}

/// TV 搜索的结果（最多 [`TMDB_TV_SEARCH_LIMIT`] 条，不下载封面）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbTvSearchDto {
    /// 规范化后的查询词。
    pub query: String,
    /// 生效语言（`zh-CN` 等）。
    pub language: String,
    /// 匹配总数（TMDB `total_results`）。
    pub total_results: u32,
    /// 结果条目（最多 [`TMDB_TV_SEARCH_LIMIT`] 条）。
    pub items: Vec<TmdbTvSearchItemDto>,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 非致命告警（空结果/截断/过期缓存回退/设置警告）。
    pub warnings: Vec<String>,
    /// 来源 id（固定 `tmdb`）。
    pub source: &'static str,
    /// 归属文案（TMDB 条款要求）。
    pub attribution: &'static str,
}

/// 电视剧季摘要（TMDB `/tv/{id}` 的 `seasons`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbTvSeasonSummaryDto {
    /// 季号（0 = 特别篇）。
    pub season_number: u32,
    /// 季名（TMDB 当前语言）。
    pub name: String,
    /// 该季集数。
    pub episode_count: u32,
    /// 首播日期（`YYYY-MM-DD`；特别篇/未定档可能为空）。
    pub air_date: Option<String>,
}

/// 电视剧详情（TMDB `/tv/{id}`；季列表按季号排序，特别篇 0 置末）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbTvDetailsDto {
    /// TMDB 剧集 id。
    pub id: u32,
    /// 当前语言剧名。
    pub name: String,
    /// 原始语言剧名（可能为空）。
    pub original_name: Option<String>,
    /// 首播日期（`YYYY-MM-DD`）。
    pub first_air_date: Option<String>,
    /// 季列表（按 `season_number` 升序；特别篇 0 排在最后）。
    pub seasons: Vec<TmdbTvSeasonSummaryDto>,
    /// TMDB 剧集页 URL。
    pub url: String,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 非致命告警。
    pub warnings: Vec<String>,
    /// 来源 id（固定 `tmdb`）。
    pub source: &'static str,
    /// 归属文案（TMDB 条款要求）。
    pub attribution: &'static str,
}

/// 电视剧单集（TMDB `/tv/{id}/season/{n}` 的 `episodes`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbTvEpisodeDto {
    /// 集号。
    pub episode_number: u32,
    /// 季号。
    pub season_number: u32,
    /// 集名（TMDB 当前语言）。
    pub name: String,
    /// 播出日期（`YYYY-MM-DD`）。
    pub air_date: Option<String>,
    /// 片长（分钟）。
    pub runtime_minutes: Option<u32>,
    /// 简介（当前语言）。
    pub overview: Option<String>,
}

/// 电视剧单季详情（TMDB `/tv/{id}/season/{n}`；集按集号排序）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbTvSeasonDto {
    /// TMDB 剧集 id。
    pub tv_id: u32,
    /// 季号。
    pub season_number: u32,
    /// 季名。
    pub name: String,
    /// 集列表（按 `episode_number` 升序）。
    pub episodes: Vec<TmdbTvEpisodeDto>,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 非致命告警。
    pub warnings: Vec<String>,
    /// 来源 id（固定 `tmdb`）。
    pub source: &'static str,
    /// 归属文案（TMDB 条款要求）。
    pub attribution: &'static str,
}

/// 应用（写 NFO + poster）结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbApplyReportDto {
    /// 电影 id。
    pub movie_id: u64,
    /// 输出路径（用户传入的文件或目录原始路径）。
    pub output_path: String,
    /// 写入的 NFO 绝对路径。
    pub nfo_path: String,
    /// 写入的海报绝对路径（未写为 `null`）。
    pub poster_path: Option<String>,
    /// 海报结果（`notRequested` / `fetched` / `failed` / `noCover`）。
    pub cover: TmdbCoverDto,
    /// 实际写入的文件路径。
    pub written: Vec<String>,
    /// 覆盖的已存在文件路径。
    pub overwritten: Vec<String>,
    /// 非致命告警。
    pub warnings: Vec<String>,
    /// 归属文案。
    pub attribution: String,
    /// 完成时间（UTC ISO-8601）。
    pub done_at: String,
}

/// TMDB 本机设置（**不回传密钥明文**）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbSettingsDto {
    /// 是否已配置可用密钥（DPAPI 解密成功）。
    pub api_key_configured: bool,
    /// 当前语言（`zh-CN` 等）。
    pub language: String,
    /// 设置文件绝对路径（诊断/复制）。
    pub settings_path: String,
    /// 读取警告（损坏回退默认值/解密失败为 `Some`）。
    pub warning: Option<String>,
    /// 归属文案。
    pub attribution: String,
    /// 合规说明。
    pub terms_note: String,
}

/// `tmdb_settings_set` 参数（全部可选；省略 = 保持原值）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TmdbSettingsUpdateDto {
    /// 新密钥（`""` = 保持不变；清除请用 `clearApiKey`）；明文只经 IPC 一次。
    pub api_key: Option<String>,
    /// 显式清除已保存的密钥。
    pub clear_api_key: bool,
    /// 新语言（`zh-CN`/`ja`/`en-US` 等）。
    pub language: Option<String>,
}

// ----------------------------------------------------------------------
// 纯函数：语言 / 密钥 / URL / 图片路径
// ----------------------------------------------------------------------

/// 规范化 TMDB `language`：`xx` / `xx-YY`（大小写归一；空 = 默认 zh-CN）。
///
/// 返回 `None` = 非法（调用方报 `TMDB_INVALID_LANGUAGE`）。
pub fn normalize_language(raw: Option<&str>) -> Option<String> {
    let Some(raw) = raw else {
        return Some(TMDB_DEFAULT_LANGUAGE.to_owned());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(TMDB_DEFAULT_LANGUAGE.to_owned());
    }
    let mut parts = trimmed.split('-');
    let language = parts.next().unwrap_or_default();
    if !(2..=3).contains(&language.len())
        || !language.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return None;
    }
    let mut output = language.to_ascii_lowercase();
    if let Some(region) = parts.next() {
        if region.len() != 2 || !region.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            return None;
        }
        output.push('-');
        output.push_str(&region.to_ascii_uppercase());
    }
    if parts.next().is_some() {
        return None;
    }
    Some(output)
}

/// 规范化用户输入的 TMDB 密钥（v3 API Key 或 v4 Read Access Token）。
///
/// 规则：去首尾空白后 8–512 个可见 ASCII 字符（不含空白）。
pub fn normalize_api_key(raw: &str) -> Option<String> {
    let key = raw.trim();
    if key.len() < 8 || key.len() > TMDB_MAX_API_KEY_LEN {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return None;
    }
    Some(key.to_owned())
}

/// 是否是 v4 Read Access Token（JWT：三段 base64url，以 `eyJ` 开头）。
pub fn is_bearer_token(api_key: &str) -> bool {
    let key = api_key.trim();
    key.starts_with("eyJ") && key.matches('.').count() == 2
}

/// 年份参数校验（TMDB `year` 只接受 4 位年份；1870 年以前没有电影）。
pub fn validate_year(year: Option<u32>) -> Result<Option<u32>, TmdbError> {
    match year {
        None => Ok(None),
        Some(0) => Err(TmdbError::new(
            TMDB_INVALID_YEAR_CODE,
            "年份非法（0）：请填写 1870–2100 之间的四位年份，或留空",
        )),
        Some(year) if !(1870..=2100).contains(&year) => Err(TmdbError::new(
            TMDB_INVALID_YEAR_CODE,
            format!("年份非法（{year}）：请填写 1870–2100 之间的四位年份，或留空"),
        )),
        Some(year) => Ok(Some(year)),
    }
}

/// 最小 URL query 百分号编码（只保留 RFC 3986 unreserved 字符）。
pub fn percent_encode(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                output.push(*byte as char);
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

/// 搜索 URL（**不含密钥**；v3 密钥由 [`authorized_url`] 追加）。
pub fn search_url(keyword: &str, year: Option<u32>, language: &str) -> String {
    let mut url = format!(
        "{TMDB_API_BASE}/3/search/movie?query={}&language={}&include_adult=false&page=1",
        percent_encode(keyword),
        percent_encode(language)
    );
    if let Some(year) = year {
        url.push_str(&format!("&year={year}"));
    }
    url
}

/// 电影详情 URL（`append_to_response=credits` 一次取演职员表；**不含密钥**）。
pub fn movie_url(id: u64, language: &str) -> String {
    format!(
        "{TMDB_API_BASE}/3/movie/{id}?language={}&append_to_response=credits",
        percent_encode(language)
    )
}

/// TV 搜索 URL（**不含密钥**；`first_air_date_year` 为可选年份过滤）。
pub fn tv_search_url(keyword: &str, year: Option<u32>, language: &str) -> String {
    let mut url = format!(
        "{TMDB_API_BASE}/3/search/tv?query={}&language={}&include_adult=false&page=1",
        percent_encode(keyword),
        percent_encode(language)
    );
    if let Some(year) = year {
        url.push_str(&format!("&first_air_date_year={year}"));
    }
    url
}

/// TV 详情 URL（**不含密钥**）。
pub fn tv_details_url(id: u32, language: &str) -> String {
    format!(
        "{TMDB_API_BASE}/3/tv/{id}?language={}",
        percent_encode(language)
    )
}

/// TV 单季详情 URL（**不含密钥**）。
pub fn tv_season_url(id: u32, season_number: u32, language: &str) -> String {
    format!(
        "{TMDB_API_BASE}/3/tv/{id}/season/{season_number}?language={}",
        percent_encode(language)
    )
}

/// 给不含密钥的 API URL 附加认证：v4 Bearer 不加 query；v3 API Key 加 `api_key`。
pub fn authorized_url(base_url: &str, api_key: &str) -> String {
    if is_bearer_token(api_key) {
        base_url.to_owned()
    } else if base_url.contains('?') {
        format!("{base_url}&api_key={}", percent_encode(api_key))
    } else {
        format!("{base_url}?api_key={}", percent_encode(api_key))
    }
}

/// 校验并规范化 TMDB 图片相对路径（必须以 `/` 开头、无 `..`/反斜杠/控制字符）。
pub fn normalize_image_path(raw: &str) -> Option<String> {
    let path = raw.trim();
    if path.is_empty() || path.len() > 512 {
        return None;
    }
    if !path.starts_with('/') || path.contains("..") || path.contains('\\') {
        return None;
    }
    if path
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return None;
    }
    Some(path.to_owned())
}

/// 图片 URL（尺寸 `w342` / `w500` / `w780` / `original`）。
pub fn image_url(path: &str, size: &str) -> Option<String> {
    let path = normalize_image_path(path)?;
    if !matches!(size, "w185" | "w342" | "w500" | "w780" | "original") {
        return None;
    }
    Some(format!("{TMDB_IMAGE_BASE}/t/p/{size}{path}"))
}

/// 图片用途（决定尺寸候选顺序与字节上限）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmdbPosterSize {
    /// 搜索结果缩略图（`w342` → `w185`；≤512 KiB）。
    Thumb,
    /// 详情预览（`w500` → `w342`；≤2 MiB）。
    Preview,
    /// 应用写 poster（`original` → `w780`；≤10 MiB）。
    Poster,
}

impl TmdbPosterSize {
    /// 该用途的字节上限。
    pub fn max_bytes(self) -> usize {
        match self {
            Self::Thumb => TMDB_THUMB_MAX_BYTES,
            Self::Preview => TMDB_PREVIEW_MAX_BYTES,
            Self::Poster => TMDB_POSTER_MAX_BYTES,
        }
    }

    /// 尺寸候选顺序（首个超限/失败时回退下一个）。
    pub fn candidates(self) -> &'static [&'static str] {
        match self {
            Self::Thumb => &["w342", "w185"],
            Self::Preview => &["w500", "w342"],
            Self::Poster => &["original", "w780"],
        }
    }

    /// 用途 id（磁盘缓存文件名）。
    fn id(self) -> &'static str {
        match self {
            Self::Thumb => "thumb",
            Self::Preview => "preview",
            Self::Poster => "poster",
        }
    }
}

// ----------------------------------------------------------------------
// API 原始结构（serde 严格 + default 容错；未知字段忽略）
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiSearchPage {
    #[serde(default)]
    total_results: u32,
    #[serde(default)]
    results: Vec<ApiMovieSummary>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiMovieSummary {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    original_title: String,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    release_date: String,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
    #[serde(default)]
    vote_average: f64,
    #[serde(default)]
    vote_count: u32,
    #[serde(default)]
    original_language: String,
    #[serde(default)]
    adult: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiMovieDetail {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    original_title: String,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    release_date: String,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
    #[serde(default)]
    vote_average: f64,
    #[serde(default)]
    vote_count: u32,
    #[serde(default)]
    original_language: String,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    adult: bool,
    #[serde(default)]
    runtime: Option<u32>,
    #[serde(default)]
    tagline: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    homepage: String,
    #[serde(default)]
    genres: Vec<ApiName>,
    #[serde(default)]
    production_companies: Vec<ApiName>,
    #[serde(default)]
    production_countries: Vec<ApiName>,
    #[serde(default)]
    spoken_languages: Vec<ApiLanguage>,
    #[serde(default)]
    credits: Option<ApiCredits>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiName {
    #[serde(default)]
    name: String,
    #[serde(default)]
    english_name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiLanguage {
    #[serde(default)]
    name: String,
    #[serde(default)]
    english_name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiCredits {
    #[serde(default)]
    cast: Vec<ApiCast>,
    #[serde(default)]
    crew: Vec<ApiCrew>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiCast {
    #[serde(default)]
    name: String,
    #[serde(default)]
    character: String,
    #[serde(default)]
    order: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiCrew {
    #[serde(default)]
    name: String,
    #[serde(default)]
    job: String,
}

// ── TV（/search/tv 与 /tv/{id}/season/{n}）原始结构 ─────────────────────

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiTvSearchPage {
    #[serde(default)]
    total_results: u32,
    #[serde(default)]
    results: Vec<ApiTvSummary>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiTvSummary {
    #[serde(default)]
    id: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    original_name: String,
    #[serde(default)]
    first_air_date: String,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    vote_average: f64,
    #[serde(default)]
    vote_count: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiTvDetail {
    #[serde(default)]
    id: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    original_name: String,
    #[serde(default)]
    first_air_date: String,
    #[serde(default)]
    seasons: Vec<ApiTvSeasonSummary>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiTvSeasonSummary {
    #[serde(default)]
    season_number: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    episode_count: u32,
    #[serde(default)]
    air_date: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiTvSeasonDetail {
    #[serde(default)]
    name: String,
    #[serde(default)]
    episodes: Vec<ApiTvEpisode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiTvEpisode {
    #[serde(default)]
    episode_number: u32,
    #[serde(default)]
    season_number: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    air_date: Option<String>,
    #[serde(default)]
    runtime: Option<u32>,
    #[serde(default)]
    overview: String,
}

// ----------------------------------------------------------------------
// 解析（纯函数；单测不联网）
// ----------------------------------------------------------------------

/// 搜索响应解析结果。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TmdbSearchPage {
    /// 匹配总数。
    pub total: u32,
    /// 结果条目。
    pub items: Vec<TmdbSearchItemDto>,
}

/// 解析 `/search/movie` 响应（非法 JSON → `TMDB_INVALID_RESPONSE`）。
pub fn parse_search_response(bytes: &[u8]) -> Result<TmdbSearchPage, String> {
    let page: ApiSearchPage = serde_json::from_slice(bytes)
        .map_err(|error| format!("TMDB 搜索响应不是合法 JSON：{error}"))?;
    let mut items = Vec::with_capacity(page.results.len());
    for raw in page.results {
        if raw.id == 0 {
            // 无 id 的条目无法再次查询详情：跳过（不伪造）。
            continue;
        }
        items.push(search_item_from_api(raw));
    }
    Ok(TmdbSearchPage {
        total: page.total_results,
        items,
    })
}

/// 解析 `/movie/{id}` 响应。
pub fn parse_movie_response(bytes: &[u8]) -> Result<TmdbMovieDto, String> {
    let raw: ApiMovieDetail = serde_json::from_slice(bytes)
        .map_err(|error| format!("TMDB 详情响应不是合法 JSON：{error}"))?;
    if raw.id == 0 {
        return Err("TMDB 详情响应缺少电影 id（可能不是电影条目）".to_owned());
    }
    Ok(movie_from_api(raw))
}

// ----------------------------------------------------------------------
// TV 解析（纯函数；命令层通过 TmdbClient 缓存后转 DTO）
// ----------------------------------------------------------------------

/// TV 搜索解析结果。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TmdbTvSearchPage {
    /// 匹配总数。
    pub total: u32,
    /// 结果条目。
    pub items: Vec<TmdbTvSearchItemDto>,
}

/// TV 详情缓存值（只含 API 元数据；`from_cache`/`warnings` 由客户端填充）。
#[derive(Debug, Clone, PartialEq)]
struct TvDetailsCacheValue {
    id: u32,
    name: String,
    original_name: Option<String>,
    first_air_date: Option<String>,
    seasons: Vec<TmdbTvSeasonSummaryDto>,
}

/// TV 单季缓存值。
#[derive(Debug, Clone, PartialEq)]
struct TvSeasonCacheValue {
    name: String,
    episodes: Vec<TmdbTvEpisodeDto>,
}

/// TV 搜索结果缓存值。
#[derive(Debug, Clone, PartialEq)]
struct TvSearchCacheValue {
    total_results: u32,
    items: Vec<TmdbTvSearchItemDto>,
}

fn tv_url(id: u32) -> String {
    format!("{TMDB_SITE_BASE}/tv/{id}")
}

/// 解析 `/search/tv` 响应（id=0 的条目无法再查详情，直接跳过）。
pub fn parse_tv_search_response(bytes: &[u8]) -> Result<TmdbTvSearchPage, String> {
    let page: ApiTvSearchPage = serde_json::from_slice(bytes)
        .map_err(|error| format!("TMDB TV 搜索响应不是合法 JSON：{error}"))?;
    let mut items = Vec::with_capacity(page.results.len());
    for raw in page.results {
        if raw.id == 0 {
            continue;
        }
        items.push(tv_search_item_from_api(raw));
    }
    if items.len() > TMDB_TV_SEARCH_LIMIT {
        items.truncate(TMDB_TV_SEARCH_LIMIT);
    }
    Ok(TmdbTvSearchPage {
        total: page.total_results,
        items,
    })
}

/// 解析 `/tv/{id}` 响应（季按季号排序，特别篇 0 置末）。
fn parse_tv_details_response(bytes: &[u8]) -> Result<TvDetailsCacheValue, String> {
    let raw: ApiTvDetail = serde_json::from_slice(bytes)
        .map_err(|error| format!("TMDB TV 详情响应不是合法 JSON：{error}"))?;
    if raw.id == 0 {
        return Err("TMDB TV 详情响应缺少剧集 id（可能不是剧集条目）".to_owned());
    }
    let mut seasons: Vec<TmdbTvSeasonSummaryDto> = raw
        .seasons
        .into_iter()
        .map(|season| {
            let name = optional_trimmed(&season.name).unwrap_or_else(|| {
                if season.season_number == 0 {
                    "特别篇".to_owned()
                } else {
                    format!("第 {} 季", season.season_number)
                }
            });
            TmdbTvSeasonSummaryDto {
                season_number: season.season_number,
                name,
                episode_count: season.episode_count,
                air_date: season.air_date.as_deref().and_then(normalize_release_date),
            }
        })
        .collect();
    // 数值顺序，但把特别篇（0）放最后，方便前端直接选第 1 季。
    seasons.sort_by_key(|season| (season.season_number == 0, season.season_number));
    seasons.dedup_by_key(|season| season.season_number);
    Ok(TvDetailsCacheValue {
        id: raw.id,
        name: display_title(&raw.name, &raw.original_name),
        original_name: optional_trimmed(&raw.original_name),
        first_air_date: normalize_release_date(&raw.first_air_date),
        seasons,
    })
}

/// 解析 `/tv/{id}/season/{n}` 响应（集按集号升序）。
fn parse_tv_season_response(bytes: &[u8]) -> Result<TvSeasonCacheValue, String> {
    let raw: ApiTvSeasonDetail = serde_json::from_slice(bytes)
        .map_err(|error| format!("TMDB TV 季响应不是合法 JSON：{error}"))?;
    let mut episodes: Vec<TmdbTvEpisodeDto> = raw
        .episodes
        .into_iter()
        .map(|episode| TmdbTvEpisodeDto {
            episode_number: episode.episode_number,
            season_number: episode.season_number,
            name: episode.name.trim().to_owned(),
            air_date: episode.air_date.as_deref().and_then(normalize_release_date),
            runtime_minutes: episode.runtime.filter(|minutes| *minutes > 0),
            overview: optional_trimmed(&episode.overview),
        })
        .collect();
    episodes.sort_by_key(|episode| episode.episode_number);
    Ok(TvSeasonCacheValue {
        name: raw.name.trim().to_owned(),
        episodes,
    })
}

fn tv_search_item_from_api(raw: ApiTvSummary) -> TmdbTvSearchItemDto {
    let first_air_date = normalize_release_date(&raw.first_air_date);
    TmdbTvSearchItemDto {
        id: raw.id,
        name: display_title(&raw.name, &raw.original_name),
        original_name: optional_trimmed(&raw.original_name),
        year: year_from_date(first_air_date.as_deref()),
        first_air_date,
        overview: optional_trimmed(&raw.overview),
        vote_average: score_from_api(raw.vote_average, raw.vote_count),
        url: tv_url(raw.id),
    }
}

/// 上映日期规范化：只接受 `YYYY-MM-DD`；其它（空/部分日期）→ `None`。
fn normalize_release_date(raw: &str) -> Option<String> {
    let date = raw.trim();
    if date.len() != 10 {
        return None;
    }
    let bytes = date.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return None;
    }
    Some(date.to_owned())
}

/// 由 `YYYY-MM-DD` 取年份。
fn year_from_date(date: Option<&str>) -> Option<u32> {
    let year = date?.get(..4)?;
    year.parse::<u32>().ok().filter(|year| *year > 0)
}

/// TMDB 评分：无评分（0 分/0 票）→ `None`，不伪造 0 分。
fn score_from_api(vote_average: f64, vote_count: u32) -> Option<f64> {
    if vote_count == 0 || !(0.1..=10.0).contains(&vote_average) {
        return None;
    }
    Some(vote_average)
}

fn display_title(title: &str, original_title: &str) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return title.to_owned();
    }
    original_title.trim().to_owned()
}

fn optional_trimmed(raw: &str) -> Option<String> {
    let value = raw.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn tmdb_movie_url(id: u64) -> String {
    format!("{TMDB_SITE_BASE}/movie/{id}")
}

fn search_item_from_api(raw: ApiMovieSummary) -> TmdbSearchItemDto {
    let title = display_title(&raw.title, &raw.original_title);
    let release_date = normalize_release_date(&raw.release_date);
    let poster_path = raw.poster_path.as_deref().and_then(normalize_image_path);
    let poster_url = poster_path
        .as_deref()
        .and_then(|path| image_url(path, "w342"));
    let backdrop_path = raw.backdrop_path.as_deref().and_then(normalize_image_path);
    TmdbSearchItemDto {
        id: raw.id,
        tmdb_url: tmdb_movie_url(raw.id),
        title,
        original_title: raw.original_title.trim().to_owned(),
        year: year_from_date(release_date.as_deref()),
        release_date,
        overview: optional_trimmed(&raw.overview),
        poster_path,
        poster_url,
        backdrop_path,
        score: score_from_api(raw.vote_average, raw.vote_count),
        vote_count: (raw.vote_count > 0).then_some(raw.vote_count),
        original_language: optional_trimmed(&raw.original_language),
        adult: raw.adult,
        cover: None,
    }
}

fn movie_from_api(raw: ApiMovieDetail) -> TmdbMovieDto {
    let title = display_title(&raw.title, &raw.original_title);
    let release_date = normalize_release_date(&raw.release_date);
    let poster_path = raw.poster_path.as_deref().and_then(normalize_image_path);
    let poster_url = poster_path
        .as_deref()
        .and_then(|path| image_url(path, "w500"));
    let backdrop_path = raw.backdrop_path.as_deref().and_then(normalize_image_path);
    let backdrop_url = backdrop_path
        .as_deref()
        .and_then(|path| image_url(path, "w780"));
    let credits = raw.credits.unwrap_or_default();

    let mut directors: Vec<String> = Vec::new();
    let mut writers: Vec<String> = Vec::new();
    let mut actors: Vec<TmdbActorDto> = credits
        .cast
        .into_iter()
        .filter(|cast| !cast.name.trim().is_empty())
        .map(|cast| TmdbActorDto {
            name: cast.name.trim().to_owned(),
            character: optional_trimmed(&cast.character),
            order: cast.order,
        })
        .collect();
    for crew in credits.crew {
        let name = crew.name.trim();
        if name.is_empty() {
            continue;
        }
        let job = crew.job.trim();
        if job.eq_ignore_ascii_case("Director") {
            push_unique(&mut directors, name);
        } else if matches!(
            job.to_ascii_lowercase().as_str(),
            "screenplay" | "writer" | "story" | "teleplay"
        ) {
            push_unique(&mut writers, name);
        }
    }
    actors.sort_by_key(|actor| actor.order.unwrap_or(u32::MAX));
    actors.truncate(20);

    TmdbMovieDto {
        id: raw.id,
        tmdb_url: tmdb_movie_url(raw.id),
        title,
        original_title: raw.original_title.trim().to_owned(),
        year: year_from_date(release_date.as_deref()),
        release_date,
        runtime_minutes: raw.runtime.filter(|runtime| *runtime > 0),
        genres: names_of(raw.genres),
        overview: optional_trimmed(&raw.overview),
        tagline: optional_trimmed(&raw.tagline),
        poster_path,
        poster_url,
        backdrop_path,
        backdrop_url,
        score: score_from_api(raw.vote_average, raw.vote_count),
        vote_count: (raw.vote_count > 0).then_some(raw.vote_count),
        original_language: optional_trimmed(&raw.original_language),
        imdb_id: raw
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|imdb| imdb.starts_with("tt") && imdb.len() > 2)
            .map(str::to_owned),
        adult: raw.adult,
        status: optional_trimmed(&raw.status),
        homepage: optional_trimmed(&raw.homepage),
        studios: names_of(raw.production_companies),
        countries: names_of(raw.production_countries),
        spoken_languages: raw
            .spoken_languages
            .into_iter()
            .filter_map(|language| {
                let name = if language.english_name.trim().is_empty() {
                    language.name
                } else {
                    language.english_name
                };
                optional_trimmed(&name)
            })
            .collect(),
        directors,
        writers,
        actors,
        cover: None,
    }
}

fn names_of(items: Vec<ApiName>) -> Vec<String> {
    let mut output = Vec::new();
    for item in items {
        let name = if item.name.trim().is_empty() {
            item.english_name
        } else {
            item.name
        };
        if let Some(name) = optional_trimmed(&name) {
            push_unique(&mut output, &name);
        }
    }
    output
}

fn push_unique(target: &mut Vec<String>, value: &str) {
    if !target.iter().any(|existing| existing == value) {
        target.push(value.to_owned());
    }
}

// ----------------------------------------------------------------------
// 客户端（串行限流 + 进程内缓存 + 有界重试 + 过期缓存回退）
// ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct SearchCacheValue {
    total: u32,
    items: Vec<TmdbSearchItemDto>,
}

/// 一次搜索的客户端结果。
#[derive(Debug, Clone, PartialEq)]
pub struct TmdbSearchOutcome {
    /// 规范化查询词。
    pub keyword: String,
    /// 年份过滤。
    pub year: Option<u32>,
    /// 生效语言。
    pub language: String,
    /// 匹配总数。
    pub total: u32,
    /// 条目列表。
    pub items: Vec<TmdbSearchItemDto>,
    /// 是否命中缓存。
    pub from_cache: bool,
    /// 缓存年龄。
    pub cache_age: Option<Duration>,
    /// 非致命告警。
    pub warnings: Vec<String>,
}

/// 一次电影详情的客户端结果。
#[derive(Debug, Clone, PartialEq)]
pub struct TmdbMovieOutcome {
    /// 电影详情。
    pub movie: TmdbMovieDto,
    /// 是否命中缓存。
    pub from_cache: bool,
    /// 缓存年龄。
    pub cache_age: Option<Duration>,
    /// 非致命告警。
    pub warnings: Vec<String>,
}

/// 一次成功下载的海报字节 + 元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmdbCoverBytes {
    /// 实际下载 URL（规范化为 https）。
    pub source_url: String,
    /// 原始字节。
    pub bytes: Vec<u8>,
    /// 由魔数判定的 MIME（`image/jpeg` / `image/png`）。
    pub mime: &'static str,
    /// 像素宽（可解析时）。
    pub width: Option<u32>,
    /// 像素高（可解析时）。
    pub height: Option<u32>,
    /// 降级说明（如 original 超限回退 w780）。
    pub note: Option<String>,
}

impl Default for TmdbCoverBytes {
    fn default() -> Self {
        Self {
            source_url: String::new(),
            bytes: Vec::new(),
            mime: "image/jpeg",
            width: None,
            height: None,
            note: None,
        }
    }
}

/// TMDB 客户端（串行限流 + 进程内缓存 + 有界重试 + 过期缓存回退）。
pub struct TmdbClient {
    transport: SharedTransport,
    user_agent: String,
    api_limiter: RateLimiter,
    cover_limiter: RateLimiter,
    search_cache: MemoryCache<SearchCacheValue>,
    movie_cache: MemoryCache<TmdbMovieDto>,
    tv_search_cache: MemoryCache<TvSearchCacheValue>,
    tv_details_cache: MemoryCache<TvDetailsCacheValue>,
    tv_season_cache: MemoryCache<TvSeasonCacheValue>,
    cover_cache: MemoryCache<TmdbCoverBytes>,
}

impl TmdbClient {
    /// 生产默认（系统时钟 / 30 min 搜索缓存 / 6 h 详情缓存 / 250 ms 限流）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            TMDB_USER_AGENT,
            TMDB_SEARCH_CACHE_TTL,
            TMDB_MOVIE_CACHE_TTL,
            Arc::new(SystemClock),
            TMDB_MIN_INTERVAL,
            TMDB_COVER_MIN_INTERVAL,
        )
    }

    /// 全参数构造（单测注入 `MockTransport` / `TestClock` / 零间隔）。
    #[allow(clippy::too_many_arguments)]
    pub fn with_parts(
        transport: SharedTransport,
        user_agent: impl Into<String>,
        search_ttl: Duration,
        movie_ttl: Duration,
        clock: SharedClock,
        min_interval: Duration,
        cover_min_interval: Duration,
    ) -> Self {
        Self {
            transport,
            user_agent: user_agent.into(),
            api_limiter: RateLimiter::with_clock(min_interval, clock.clone()),
            cover_limiter: RateLimiter::with_clock(cover_min_interval, clock.clone()),
            search_cache: MemoryCache::with_clock(search_ttl, clock.clone()),
            movie_cache: MemoryCache::with_clock(movie_ttl, clock.clone()),
            tv_search_cache: MemoryCache::with_clock(search_ttl, clock.clone()),
            tv_details_cache: MemoryCache::with_clock(movie_ttl, clock.clone()),
            tv_season_cache: MemoryCache::with_clock(movie_ttl, clock.clone()),
            cover_cache: MemoryCache::with_clock(TMDB_MOVIE_CACHE_TTL, clock),
        }
    }

    /// 搜索电影（用户显式触发；空关键词/非法参数不发请求）。
    pub fn search_with(
        &self,
        keyword: &str,
        year: Option<u32>,
        language: &str,
        api_key: &str,
        gate: &HttpGate<'_>,
    ) -> Result<TmdbSearchOutcome, TmdbError> {
        let Some(keyword) = normalize_search_query(keyword) else {
            return Err(TmdbError::new(
                TMDB_INVALID_KEYWORD_CODE,
                "搜索关键词为空（或只含控制字符）",
            ));
        };
        let year = validate_year(year)?;
        let Some(language) = normalize_language(Some(language)) else {
            return Err(invalid_language_error(language));
        };
        if normalize_api_key(api_key).is_none() {
            return Err(invalid_api_key_error());
        }
        let cache_key = format!(
            "search:{language}:{}:{}",
            year.map(|year| year.to_string()).unwrap_or_default(),
            keyword.to_lowercase()
        );
        if let Some(cached) = self.search_cache.get(&cache_key) {
            return Ok(self.search_outcome(
                keyword,
                year,
                language,
                cached.value.total,
                cached.value.items,
                true,
                Some(cached.age),
                Vec::new(),
            ));
        }
        if gate.should_abort() {
            return match self.stale_search(&cache_key) {
                Some((value, age)) => Ok(self.search_outcome(
                    keyword,
                    year,
                    language,
                    value.total,
                    value.items,
                    true,
                    Some(age),
                    vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                )),
                None => Err(TmdbError::new(
                    TMDB_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        let base_url = search_url(&keyword, year, &language);
        let url = authorized_url(&base_url, api_key);
        let bearer = format!("Bearer {api_key}");
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", TMDB_ACCEPT),
        ];
        if is_bearer_token(api_key) {
            headers.push(("Authorization", bearer.as_str()));
        }
        self.api_limiter.acquire();
        let response = get_with_retry_allowed(
            self.transport.as_ref(),
            "TMDB",
            &url,
            &headers,
            MAX_JSON_RESPONSE_BYTES,
            gate,
            RetryPolicy::metadata(),
            Some(&TMDB_ALLOWLIST),
        );
        match response {
            Ok(response) => {
                if !response.is_success() {
                    return Err(map_response_error(&response));
                }
                if response.is_html() {
                    return Err(TmdbError::new(
                        TMDB_INVALID_RESPONSE_CODE,
                        "TMDB 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
                    ));
                }
                let page = parse_search_response(&response.body)
                    .map_err(|message| TmdbError::new(TMDB_INVALID_RESPONSE_CODE, message))?;
                let mut warnings = Vec::new();
                if page.items.is_empty() {
                    warnings.push(
                        "TMDB 未找到匹配电影：可更换关键词/年份，或检查语言设置（中文片名可能不同）"
                            .to_owned(),
                    );
                } else if page.total > page.items.len() as u32 {
                    warnings.push(format!(
                        "共 {} 条匹配，仅返回第 1 页前 {} 条（单次搜索上限）",
                        page.total,
                        page.items.len()
                    ));
                }
                self.search_cache.insert(
                    cache_key,
                    SearchCacheValue {
                        total: page.total,
                        items: page.items.clone(),
                    },
                );
                Ok(self.search_outcome(
                    keyword, year, language, page.total, page.items, false, None, warnings,
                ))
            }
            Err(diagnostics) => {
                if Self::is_stale_eligible(&diagnostics) {
                    if let Some((value, age)) = self.stale_search(&cache_key) {
                        return Ok(self.search_outcome(
                            keyword,
                            year,
                            language,
                            value.total,
                            value.items,
                            true,
                            Some(age),
                            vec![stale_warning(age, &diagnostics)],
                        ));
                    }
                }
                Err(TmdbError::from_diagnostics(&diagnostics, api_key))
            }
        }
    }

    /// 电影详情（`append_to_response=credits` 一次取演职员表）。
    pub fn movie_with(
        &self,
        id: u64,
        language: &str,
        api_key: &str,
        gate: &HttpGate<'_>,
    ) -> Result<TmdbMovieOutcome, TmdbError> {
        if id == 0 {
            return Err(TmdbError::new(
                TMDB_INVALID_MOVIE_ID_CODE,
                "电影 id 非法（需要正整数）",
            ));
        }
        let Some(language) = normalize_language(Some(language)) else {
            return Err(invalid_language_error(language));
        };
        if normalize_api_key(api_key).is_none() {
            return Err(invalid_api_key_error());
        }
        let cache_key = format!("movie:{id}:{language}");
        if let Some(cached) = self.movie_cache.get(&cache_key) {
            return Ok(TmdbMovieOutcome {
                movie: cached.value,
                from_cache: true,
                cache_age: Some(cached.age),
                warnings: Vec::new(),
            });
        }
        if gate.should_abort() {
            return match self.stale_movie(&cache_key) {
                Some((movie, age)) => Ok(TmdbMovieOutcome {
                    movie,
                    from_cache: true,
                    cache_age: Some(age),
                    warnings: vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                }),
                None => Err(TmdbError::new(
                    TMDB_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        let base_url = movie_url(id, &language);
        let url = authorized_url(&base_url, api_key);
        let bearer = format!("Bearer {api_key}");
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", TMDB_ACCEPT),
        ];
        if is_bearer_token(api_key) {
            headers.push(("Authorization", bearer.as_str()));
        }
        self.api_limiter.acquire();
        let response = get_with_retry_allowed(
            self.transport.as_ref(),
            "TMDB",
            &url,
            &headers,
            MAX_JSON_RESPONSE_BYTES,
            gate,
            RetryPolicy::metadata(),
            Some(&TMDB_ALLOWLIST),
        );
        match response {
            Ok(response) => {
                if !response.is_success() {
                    return Err(map_response_error(&response));
                }
                if response.is_html() {
                    return Err(TmdbError::new(
                        TMDB_INVALID_RESPONSE_CODE,
                        "TMDB 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
                    ));
                }
                let movie = parse_movie_response(&response.body)
                    .map_err(|message| TmdbError::new(TMDB_INVALID_RESPONSE_CODE, message))?;
                self.movie_cache.insert(cache_key, movie.clone());
                Ok(TmdbMovieOutcome {
                    movie,
                    from_cache: false,
                    cache_age: None,
                    warnings: Vec::new(),
                })
            }
            Err(diagnostics) => {
                if Self::is_stale_eligible(&diagnostics) {
                    if let Some((movie, age)) = self.stale_movie(&cache_key) {
                        return Ok(TmdbMovieOutcome {
                            movie,
                            from_cache: true,
                            cache_age: Some(age),
                            warnings: vec![stale_warning(age, &diagnostics)],
                        });
                    }
                }
                Err(TmdbError::from_diagnostics(&diagnostics, api_key))
            }
        }
    }

    /// 搜索电视剧（用户显式触发；轻量：不下载封面，最多 [`TMDB_TV_SEARCH_LIMIT`] 条）。
    pub fn tv_search_with(
        &self,
        keyword: &str,
        year: Option<u32>,
        language: &str,
        api_key: &str,
        gate: &HttpGate<'_>,
    ) -> Result<TmdbTvSearchDto, TmdbError> {
        let Some(keyword) = normalize_search_query(keyword) else {
            return Err(TmdbError::new(
                TMDB_INVALID_KEYWORD_CODE,
                "搜索关键词为空（或只含控制字符）",
            ));
        };
        let year = validate_year(year)?;
        let Some(language) = normalize_language(Some(language)) else {
            return Err(invalid_language_error(language));
        };
        if normalize_api_key(api_key).is_none() {
            return Err(invalid_api_key_error());
        }
        let cache_key = format!(
            "tv-search:{language}:{}:{}",
            year.map(|year| year.to_string()).unwrap_or_default(),
            keyword.to_lowercase()
        );
        if let Some(cached) = self.tv_search_cache.get(&cache_key) {
            return Ok(Self::tv_search_dto(
                keyword,
                language,
                cached.value.total_results,
                cached.value.items,
                true,
                Vec::new(),
            ));
        }
        if gate.should_abort() {
            return match self.stale_tv_search(&cache_key) {
                Some((value, age)) => Ok(Self::tv_search_dto(
                    keyword,
                    language,
                    value.total_results,
                    value.items,
                    true,
                    vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                )),
                None => Err(TmdbError::new(
                    TMDB_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        let base_url = tv_search_url(&keyword, year, &language);
        match self.authorized_get(&base_url, api_key, gate) {
            Ok(response) => {
                if !response.is_success() {
                    return Err(map_tv_response_error(&response));
                }
                if response.is_html() {
                    return Err(TmdbError::new(
                        TMDB_INVALID_RESPONSE_CODE,
                        "TMDB 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
                    ));
                }
                let page = parse_tv_search_response(&response.body)
                    .map_err(|message| TmdbError::new(TMDB_INVALID_RESPONSE_CODE, message))?;
                let mut warnings = Vec::new();
                if page.items.is_empty() {
                    warnings.push(
                        "TMDB 未找到匹配剧集：可更换关键词/年份，或检查语言设置（中文剧名可能不同）"
                            .to_owned(),
                    );
                } else if page.total > page.items.len() as u32 {
                    warnings.push(format!(
                        "共 {} 条匹配，仅返回前 {} 条（单次搜索上限 {}）",
                        page.total,
                        page.items.len(),
                        TMDB_TV_SEARCH_LIMIT
                    ));
                }
                self.tv_search_cache.insert(
                    cache_key,
                    TvSearchCacheValue {
                        total_results: page.total,
                        items: page.items.clone(),
                    },
                );
                Ok(Self::tv_search_dto(
                    keyword,
                    language,
                    page.total,
                    page.items,
                    false,
                    warnings,
                ))
            }
            Err(diagnostics) => {
                if Self::is_stale_eligible(&diagnostics) {
                    if let Some((value, age)) = self.stale_tv_search(&cache_key) {
                        return Ok(Self::tv_search_dto(
                            keyword,
                            language,
                            value.total_results,
                            value.items,
                            true,
                            vec![stale_warning(age, &diagnostics)],
                        ));
                    }
                }
                Err(TmdbError::from_diagnostics(&diagnostics, api_key))
            }
        }
    }

    /// 电视剧详情（`/tv/{id}`；季列表已排序，特别篇 0 置末）。
    pub fn tv_details_with(
        &self,
        id: u32,
        language: &str,
        api_key: &str,
        gate: &HttpGate<'_>,
    ) -> Result<TmdbTvDetailsDto, TmdbError> {
        if id == 0 {
            return Err(TmdbError::new(
                TMDB_INVALID_TV_ID_CODE,
                "剧集 id 非法（需要正整数）",
            ));
        }
        let Some(language) = normalize_language(Some(language)) else {
            return Err(invalid_language_error(language));
        };
        if normalize_api_key(api_key).is_none() {
            return Err(invalid_api_key_error());
        }
        let cache_key = format!("tv:{id}:{language}");
        if let Some(cached) = self.tv_details_cache.get(&cache_key) {
            return Ok(Self::tv_details_dto(cached.value, true, Vec::new()));
        }
        if gate.should_abort() {
            return match self.stale_tv_details(&cache_key) {
                Some((value, age)) => Ok(Self::tv_details_dto(
                    value,
                    true,
                    vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                )),
                None => Err(TmdbError::new(
                    TMDB_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        let base_url = tv_details_url(id, &language);
        match self.authorized_get(&base_url, api_key, gate) {
            Ok(response) => {
                if !response.is_success() {
                    return Err(map_tv_response_error(&response));
                }
                if response.is_html() {
                    return Err(TmdbError::new(
                        TMDB_INVALID_RESPONSE_CODE,
                        "TMDB 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
                    ));
                }
                let details = parse_tv_details_response(&response.body)
                    .map_err(|message| TmdbError::new(TMDB_INVALID_RESPONSE_CODE, message))?;
                self.tv_details_cache.insert(cache_key, details.clone());
                Ok(Self::tv_details_dto(details, false, Vec::new()))
            }
            Err(diagnostics) => {
                if Self::is_stale_eligible(&diagnostics) {
                    if let Some((value, age)) = self.stale_tv_details(&cache_key) {
                        return Ok(Self::tv_details_dto(
                            value,
                            true,
                            vec![stale_warning(age, &diagnostics)],
                        ));
                    }
                }
                Err(TmdbError::from_diagnostics(&diagnostics, api_key))
            }
        }
    }

    /// 电视剧单季详情（`/tv/{id}/season/{n}`；集按集号升序）。
    pub fn tv_season_with(
        &self,
        tv_id: u32,
        season_number: u32,
        language: &str,
        api_key: &str,
        gate: &HttpGate<'_>,
    ) -> Result<TmdbTvSeasonDto, TmdbError> {
        if tv_id == 0 {
            return Err(TmdbError::new(
                TMDB_INVALID_TV_ID_CODE,
                "剧集 id 非法（需要正整数）",
            ));
        }
        if season_number > TMDB_TV_SEASON_MAX {
            return Err(TmdbError::new(
                TMDB_INVALID_SEASON_CODE,
                format!(
                    "季号非法（{season_number}）：TMDB 季号需在 0–{TMDB_TV_SEASON_MAX} 之间（0 = 特别篇）"
                ),
            ));
        }
        let Some(language) = normalize_language(Some(language)) else {
            return Err(invalid_language_error(language));
        };
        if normalize_api_key(api_key).is_none() {
            return Err(invalid_api_key_error());
        }
        let cache_key = format!("tv-season:{tv_id}:{season_number}:{language}");
        if let Some(cached) = self.tv_season_cache.get(&cache_key) {
            return Ok(Self::tv_season_dto(
                tv_id,
                season_number,
                cached.value,
                true,
                Vec::new(),
            ));
        }
        if gate.should_abort() {
            return match self.stale_tv_season(&cache_key) {
                Some((value, age)) => Ok(Self::tv_season_dto(
                    tv_id,
                    season_number,
                    value,
                    true,
                    vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                )),
                None => Err(TmdbError::new(
                    TMDB_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        let base_url = tv_season_url(tv_id, season_number, &language);
        match self.authorized_get(&base_url, api_key, gate) {
            Ok(response) => {
                if !response.is_success() {
                    return Err(map_tv_response_error(&response));
                }
                if response.is_html() {
                    return Err(TmdbError::new(
                        TMDB_INVALID_RESPONSE_CODE,
                        "TMDB 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
                    ));
                }
                let mut value = parse_tv_season_response(&response.body)
                    .map_err(|message| TmdbError::new(TMDB_INVALID_RESPONSE_CODE, message))?;
                if value.name.is_empty() {
                    value.name = if season_number == 0 {
                        "特别篇".to_owned()
                    } else {
                        format!("第 {season_number} 季")
                    };
                }
                // 个别季响应缺 `episode.season_number`：回填请求季号（特别篇 0 保持）。
                if season_number != 0 {
                    for episode in &mut value.episodes {
                        if episode.season_number == 0 {
                            episode.season_number = season_number;
                        }
                    }
                }
                self.tv_season_cache.insert(cache_key, value.clone());
                Ok(Self::tv_season_dto(
                    tv_id,
                    season_number,
                    value,
                    false,
                    Vec::new(),
                ))
            }
            Err(diagnostics) => {
                if Self::is_stale_eligible(&diagnostics) {
                    if let Some((value, age)) = self.stale_tv_season(&cache_key) {
                        return Ok(Self::tv_season_dto(
                            tv_id,
                            season_number,
                            value,
                            true,
                            vec![stale_warning(age, &diagnostics)],
                        ));
                    }
                }
                Err(TmdbError::from_diagnostics(&diagnostics, api_key))
            }
        }
    }

    /// 带认证的有界 JSON GET（v3 密钥走 query、v4 Token 走 Bearer；密钥不外泄）。
    fn authorized_get(
        &self,
        base_url: &str,
        api_key: &str,
        gate: &HttpGate<'_>,
    ) -> Result<crate::cd::online::HttpResponse, OnlineDiagnostics> {
        let url = authorized_url(base_url, api_key);
        let bearer = format!("Bearer {api_key}");
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", TMDB_ACCEPT),
        ];
        if is_bearer_token(api_key) {
            headers.push(("Authorization", bearer.as_str()));
        }
        self.api_limiter.acquire();
        get_with_retry_allowed(
            self.transport.as_ref(),
            "TMDB",
            &url,
            &headers,
            MAX_JSON_RESPONSE_BYTES,
            gate,
            RetryPolicy::metadata(),
            Some(&TMDB_ALLOWLIST),
        )
    }

    fn tv_search_dto(
        query: String,
        language: String,
        total_results: u32,
        items: Vec<TmdbTvSearchItemDto>,
        from_cache: bool,
        warnings: Vec<String>,
    ) -> TmdbTvSearchDto {
        TmdbTvSearchDto {
            query,
            language,
            total_results,
            items,
            from_cache,
            warnings,
            source: TMDB_SOURCE,
            attribution: TMDB_ATTRIBUTION,
        }
    }

    fn tv_details_dto(
        value: TvDetailsCacheValue,
        from_cache: bool,
        warnings: Vec<String>,
    ) -> TmdbTvDetailsDto {
        TmdbTvDetailsDto {
            id: value.id,
            name: value.name,
            original_name: value.original_name,
            first_air_date: value.first_air_date,
            seasons: value.seasons,
            url: tv_url(value.id),
            from_cache,
            warnings,
            source: TMDB_SOURCE,
            attribution: TMDB_ATTRIBUTION,
        }
    }

    fn tv_season_dto(
        tv_id: u32,
        season_number: u32,
        value: TvSeasonCacheValue,
        from_cache: bool,
        warnings: Vec<String>,
    ) -> TmdbTvSeasonDto {
        TmdbTvSeasonDto {
            tv_id,
            season_number,
            name: value.name,
            episodes: value.episodes,
            from_cache,
            warnings,
            source: TMDB_SOURCE,
            attribution: TMDB_ATTRIBUTION,
        }
    }

    fn stale_tv_search(&self, cache_key: &str) -> Option<(TvSearchCacheValue, Duration)> {
        self.tv_search_cache
            .get_ignore_ttl(cache_key)
            .map(|cached| (cached.value, cached.age))
    }

    fn stale_tv_details(&self, cache_key: &str) -> Option<(TvDetailsCacheValue, Duration)> {
        self.tv_details_cache
            .get_ignore_ttl(cache_key)
            .map(|cached| (cached.value, cached.age))
    }

    fn stale_tv_season(&self, cache_key: &str) -> Option<(TvSeasonCacheValue, Duration)> {
        self.tv_season_cache
            .get_ignore_ttl(cache_key)
            .map(|cached| (cached.value, cached.age))
    }

    /// 下载海报（按用途候选尺寸回退；进程内缓存同一 URL 不重复下载）。
    pub fn fetch_cover_with(
        &self,
        poster_path: &str,
        size: TmdbPosterSize,
        gate: &HttpGate<'_>,
    ) -> Result<TmdbCoverBytes, TmdbError> {
        let Some(poster_path) = normalize_image_path(poster_path) else {
            return Err(TmdbError::new(
                TMDB_COVER_NOT_FOUND_CODE,
                "该电影没有可用海报（poster_path 为空或非法）",
            ));
        };
        let mut failures: Vec<String> = Vec::new();
        let mut last_code: &'static str = TMDB_COVER_DOWNLOAD_FAILED_CODE;
        let candidates: Vec<(String, String)> = size
            .candidates()
            .iter()
            .filter_map(|candidate| {
                image_url(&poster_path, candidate).map(|url| ((*candidate).to_owned(), url))
            })
            .collect();
        if candidates.is_empty() {
            return Err(TmdbError::new(
                TMDB_COVER_NOT_FOUND_CODE,
                "该电影没有可用海报（无法构造受信任的图片 URL）",
            ));
        }
        for (index, (candidate_size, url)) in candidates.iter().enumerate() {
            if let Some(cached) = self.cover_cache.get(url) {
                let mut cover = cached.value;
                if index > 0 {
                    cover.note = Some(format!(
                        "已回退到较小尺寸海报（{candidate_size}）；原因：{}",
                        failures.join("；")
                    ));
                }
                return Ok(cover);
            }
            if gate.should_abort() {
                return Err(TmdbError::new(
                    TMDB_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                ));
            }
            self.cover_limiter.acquire();
            match self.fetch_image(url, size.max_bytes(), gate) {
                Ok(bytes) => {
                    let mime = image_mime(&bytes).ok_or_else(|| {
                        TmdbError::new(
                            TMDB_COVER_INVALID_IMAGE_CODE,
                            format!("海报响应不是 JPEG/PNG 图片：{url}"),
                        )
                    })?;
                    let dimensions = image_dimensions(&bytes);
                    let cover = TmdbCoverBytes {
                        source_url: url.clone(),
                        bytes,
                        mime,
                        width: dimensions.map(|(width, _)| width),
                        height: dimensions.map(|(_, height)| height),
                        note: (index > 0).then(|| {
                            format!(
                                "已回退到较小尺寸海报（{candidate_size}）；原因：{}",
                                failures.join("；")
                            )
                        }),
                    };
                    self.cover_cache.insert(url.clone(), cover.clone());
                    return Ok(cover);
                }
                Err(error) => {
                    last_code = error.code;
                    failures.push(format!("{candidate_size}: {}", error.message));
                }
            }
        }
        Err(TmdbError::new(
            last_code,
            format!(
                "TMDB 海报下载失败（已尝试 {} 个尺寸）：{}",
                candidates.len(),
                failures.join("；")
            ),
        ))
    }

    /// 单张图片有界下载（白名单 + 有界重试 + Content-Type/魔数校验）。
    fn fetch_image(
        &self,
        url: &str,
        max_bytes: usize,
        gate: &HttpGate<'_>,
    ) -> Result<Vec<u8>, TmdbError> {
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", TMDB_IMAGE_ACCEPT),
        ];
        match get_with_retry_allowed(
            self.transport.as_ref(),
            "TMDBImage",
            url,
            &headers,
            max_bytes,
            gate,
            RetryPolicy::metadata(),
            Some(&TMDB_ALLOWLIST),
        ) {
            Ok(response) => {
                if !response.is_success() {
                    let code = if response.is_not_found() {
                        TMDB_COVER_NOT_FOUND_CODE
                    } else {
                        TMDB_COVER_DOWNLOAD_FAILED_CODE
                    };
                    return Err(TmdbError::new(
                        code,
                        format!("海报下载失败：HTTP {}（{url}）", response.status),
                    ));
                }
                let content_type = response.content_type_base();
                if !content_type.is_empty() && !content_type.starts_with("image/") {
                    return Err(TmdbError::new(
                        TMDB_COVER_INVALID_IMAGE_CODE,
                        format!("海报响应 Content-Type 不是图片（{content_type}；{url}）"),
                    ));
                }
                if response.is_html() {
                    return Err(TmdbError::new(
                        TMDB_COVER_INVALID_IMAGE_CODE,
                        format!("海报响应是 HTML 而不是图片（{url}）"),
                    ));
                }
                if image_mime(&response.body).is_none() {
                    return Err(TmdbError::new(
                        TMDB_COVER_INVALID_IMAGE_CODE,
                        format!("海报响应不是 JPEG/PNG 图片（{url}）"),
                    ));
                }
                Ok(response.body)
            }
            Err(diagnostics) => {
                let code = if diagnostics.last_error_kind == "response_too_large" {
                    TMDB_COVER_TOO_LARGE_CODE
                } else if diagnostics.kind == OnlineFailureKind::RedirectRejected {
                    TMDB_COVER_HOST_REJECTED_CODE
                } else {
                    TMDB_COVER_DOWNLOAD_FAILED_CODE
                };
                Err(TmdbError::from_diagnostics(&diagnostics, "").with_code(code))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_outcome(
        &self,
        keyword: String,
        year: Option<u32>,
        language: String,
        total: u32,
        items: Vec<TmdbSearchItemDto>,
        from_cache: bool,
        cache_age: Option<Duration>,
        warnings: Vec<String>,
    ) -> TmdbSearchOutcome {
        TmdbSearchOutcome {
            keyword,
            year,
            language,
            total,
            items,
            from_cache,
            cache_age,
            warnings,
        }
    }

    fn stale_search(&self, cache_key: &str) -> Option<(SearchCacheValue, Duration)> {
        self.search_cache
            .get_ignore_ttl(cache_key)
            .map(|cached| (cached.value, cached.age))
    }

    fn stale_movie(&self, cache_key: &str) -> Option<(TmdbMovieDto, Duration)> {
        self.movie_cache
            .get_ignore_ttl(cache_key)
            .map(|cached| (cached.value, cached.age))
    }

    /// 网络/限流/服务器错误才回退过期缓存；认证失败绝不回退（避免掩盖密钥问题）。
    fn is_stale_eligible(diagnostics: &OnlineDiagnostics) -> bool {
        !matches!(diagnostics.http_status, Some(401 | 403))
            && matches!(
                diagnostics.kind,
                OnlineFailureKind::NetworkFailure
                    | OnlineFailureKind::RateLimited
                    | OnlineFailureKind::ServerError
            )
    }
}

fn invalid_api_key_error() -> TmdbError {
    TmdbError::new(
        TMDB_INVALID_API_KEY_CODE,
        "TMDB 密钥格式非法：需要 8–512 个可见 ASCII 字符的 v3 API Key 或 v4 Read Access Token（不含空白）",
    )
}

fn invalid_language_error(raw: &str) -> TmdbError {
    TmdbError::new(
        TMDB_INVALID_LANGUAGE_CODE,
        format!("语言代码非法（{raw:?}）：支持 zh-CN / zh-TW / ja / en-US 等 `xx` 或 `xx-YY` 形式"),
    )
}

fn map_response_error(response: &crate::cd::online::HttpResponse) -> TmdbError {
    match response.status {
        401 | 403 => TmdbError::new(
            TMDB_AUTH_FAILED_CODE,
            format!(
                "TMDB 认证失败（HTTP {}）：API Key/Token 无效、已过期或没有权限；请检查密钥后重试",
                response.status
            ),
        ),
        404 => TmdbError::new(
            TMDB_NOT_IN_DATABASE_CODE,
            "TMDB 未找到该电影（HTTP 404）：可能已下架或 id 不属于电影条目",
        ),
        status => TmdbError::new(
            TMDB_SERVER_ERROR_CODE,
            format!("TMDB 返回 HTTP {status}：请稍后重试"),
        ),
    }
}

/// TV 端点的 HTTP 错误映射（404 语义是「剧集/季不存在」，不冒充电影）。
fn map_tv_response_error(response: &crate::cd::online::HttpResponse) -> TmdbError {
    match response.status {
        401 | 403 => TmdbError::new(
            TMDB_AUTH_FAILED_CODE,
            format!(
                "TMDB 认证失败（HTTP {}）：API Key/Token 无效、已过期或没有权限；请检查密钥后重试",
                response.status
            ),
        ),
        404 => TmdbError::new(
            TMDB_NOT_IN_DATABASE_CODE,
            "TMDB 未找到该剧集/季（HTTP 404）：可能已下架，或剧集 id/季号有误",
        ),
        status => TmdbError::new(
            TMDB_SERVER_ERROR_CODE,
            format!("TMDB 返回 HTTP {status}：请稍后重试"),
        ),
    }
}

/// 过期缓存回退的显式告警（含缓存年龄与失败原因；绝不静默当新鲜结果）。
fn stale_warning(age: Duration, diagnostics: &OnlineDiagnostics) -> String {
    format!(
        "在线请求失败，回退 {:.0} 分钟前的缓存结果（可能过期，仅供个人整理参考）：{}",
        age.as_secs_f64() / 60.0,
        failure_reason_zh(diagnostics)
    )
}

/// 当前 UTC 时间 ISO-8601（复用项目既有工具，不引入 chrono）。
pub fn now_iso8601() -> String {
    crate::metadata::bangumi::now_iso8601()
}

// ----------------------------------------------------------------------
// NFO / 应用目标 / 写盘
// ----------------------------------------------------------------------

/// 应用（写盘）目标（文件媒体或目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmdbApplyTarget {
    /// 输出媒体文件（如 `D:\Rips\Movie.mkv`）：sidecar 写在同目录。
    File {
        /// 规范化的输出目录（= 媒体文件父目录）。
        dir: PathBuf,
        /// 文件名主干（`Movie`）。
        stem: String,
    },
    /// 目录（如 `D:\Rips\Movie`）：写 `movie.nfo` + `poster.jpg`。
    Directory {
        /// 规范化的目标目录。
        dir: PathBuf,
    },
}

impl TmdbApplyTarget {
    /// 目标目录（已规范化；所有写入必须落在该目录内）。
    pub fn dir(&self) -> &Path {
        match self {
            Self::File { dir, .. } | Self::Directory { dir } => dir,
        }
    }

    /// Kodi NFO 路径：文件目标 `<stem>.nfo`；目录目标 `movie.nfo`。
    pub fn nfo_path(&self) -> PathBuf {
        match self {
            Self::File { dir, stem } => dir.join(format!("{stem}.nfo")),
            Self::Directory { dir } => dir.join("movie.nfo"),
        }
    }

    /// 海报路径：文件目标 `<stem>-poster.jpg`；目录目标 `poster.jpg`。
    pub fn poster_path(&self) -> PathBuf {
        match self {
            Self::File { dir, stem } => dir.join(format!("{stem}-poster.jpg")),
            Self::Directory { dir } => dir.join("poster.jpg"),
        }
    }
}

/// 解析用户传入的输出路径（绝对路径；文件或目录两种模式）。
///
/// 只接受已存在的目录或「父目录已存在」的文件路径；返回的目录路径已
/// `canonicalize`，后续 sidecar 落点由后端固定派生，无法逃逸该目录。
pub fn resolve_apply_target(raw: &str) -> Result<TmdbApplyTarget, TmdbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_output_path(
            "输出路径为空：需要绝对文件路径（如 D:\\Rips\\Movie.mkv）或已存在的绝对目录",
        ));
    }
    if trimmed.contains('\0') {
        return Err(invalid_output_path("输出路径包含非法字符（NUL）"));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(invalid_output_path(format!(
            "输出路径必须是绝对路径（收到 {trimmed:?}）"
        )));
    }
    let trailing_separator = trimmed.ends_with('\\') || trimmed.ends_with('/');
    if trailing_separator {
        if !path.is_dir() {
            return Err(invalid_output_path(format!(
                "输出目录不存在：{}",
                path.display()
            )));
        }
        return directory_target(&path);
    }
    if path.is_dir() {
        return directory_target(&path);
    }
    let is_file_like = path.is_file()
        || path
            .extension()
            .is_some_and(|extension| !extension.is_empty());
    if !is_file_like {
        return Err(invalid_output_path(format!(
            "无法判断输出路径类型（{}）：请给出媒体文件绝对路径（含扩展名）或已存在的目录",
            path.display()
        )));
    }
    let parent = path
        .parent()
        .filter(|parent| parent.is_dir())
        .ok_or_else(|| {
            invalid_output_path(format!("输出文件所在目录不存在：{}", path.display()))
        })?;
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .ok_or_else(|| invalid_output_path(format!("输出文件名主干为空：{}", path.display())))?;
    validate_file_stem(&stem)?;
    let dir = canonical_output_dir(parent)?;
    Ok(TmdbApplyTarget::File { dir, stem })
}

/// 目录模式（目录必须已存在；规范化路径）。
fn directory_target(path: &Path) -> Result<TmdbApplyTarget, TmdbError> {
    if path.file_name().is_none() {
        return Err(invalid_output_path(format!(
            "不能把磁盘根目录作为输出目录：{}",
            path.display()
        )));
    }
    Ok(TmdbApplyTarget::Directory {
        dir: canonical_output_dir(path)?,
    })
}

/// 规范化输出目录（必须存在且是目录）。
fn canonical_output_dir(dir: &Path) -> Result<PathBuf, TmdbError> {
    let canonical = std::fs::canonicalize(dir).map_err(|error| {
        invalid_output_path(format!("输出目录不可用（{}）：{error}", dir.display()))
    })?;
    if !canonical.is_dir() {
        return Err(invalid_output_path(format!(
            "输出路径不是目录：{}",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// 文件名主干校验（Windows 非法字符 / 结尾空格句点 / 相对名）。
fn validate_file_stem(stem: &str) -> Result<(), TmdbError> {
    if stem == "." || stem == ".." {
        return Err(invalid_output_path(
            "输出文件名主干非法（`.`/`..`）：请使用真实的媒体文件名",
        ));
    }
    if stem.ends_with(' ') || stem.ends_with('.') {
        return Err(invalid_output_path(format!(
            "输出文件名主干不能以空格或句点结尾（{stem:?}）"
        )));
    }
    if stem.chars().any(|ch| {
        ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    }) {
        return Err(invalid_output_path(format!(
            "输出文件名主干包含非法字符（{stem:?}）"
        )));
    }
    Ok(())
}

fn invalid_output_path(message: impl Into<String>) -> TmdbError {
    TmdbError::new(TMDB_INVALID_OUTPUT_PATH_CODE, message)
}

/// 用户可见路径：去掉 Windows `canonicalize` 产生的 `\\?\` 扩展前缀（仅展示；
/// 实际写盘仍用规范化路径保证不逃逸输出目录）。
fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        text
    }
}

/// sidecar 写入报告（内部用；命令层转 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmdbWriteReport {
    /// NFO 路径。
    pub nfo_path: PathBuf,
    /// poster 路径（未写为 `None`）。
    pub poster_path: Option<PathBuf>,
    /// 实际写入的文件。
    pub written: Vec<PathBuf>,
    /// 覆盖的已存在文件。
    pub overwritten: Vec<PathBuf>,
    /// 非致命告警。
    pub warnings: Vec<String>,
}

/// 写 NFO（+ 可选 poster）到目标目录：**原子写**（同目录临时文件 + rename），
/// 失败不留半截文件；覆盖同名文件记录 `overwritten`（不静默）；**不碰媒体文件**。
pub fn write_media_sidecar(
    target: &TmdbApplyTarget,
    movie: &TmdbMovieDto,
    cover: Option<&TmdbCoverBytes>,
) -> Result<TmdbWriteReport, TmdbError> {
    let dir = target.dir();
    if !dir.is_dir() {
        return Err(invalid_output_path(format!(
            "输出目录不存在：{}",
            display_path(dir)
        )));
    }
    let nfo_path = target.nfo_path();
    let poster_path = cover.map(|_| target.poster_path());
    ensure_child_of(dir, &nfo_path)?;
    if let Some(poster_path) = poster_path.as_ref() {
        ensure_child_of(dir, poster_path)?;
    }

    let mut written: Vec<PathBuf> = Vec::new();
    let mut overwritten: Vec<PathBuf> = Vec::new();
    let mut created: Vec<PathBuf> = Vec::new();

    // 先写海报（字节多、更可能失败）；失败时尚未写 NFO → 不产生半成品 sidecar。
    if let (Some(cover), Some(poster_path)) = (cover, poster_path.as_ref()) {
        let existed = poster_path.exists();
        if existed {
            overwritten.push(poster_path.clone());
        }
        write_atomic(poster_path, &cover.bytes)?;
        written.push(poster_path.clone());
        if !existed {
            created.push(poster_path.clone());
        }
    }

    let nfo = build_nfo_xml(movie);
    let nfo_existed = nfo_path.exists();
    if nfo_existed {
        overwritten.push(nfo_path.clone());
    }
    if let Err(error) = write_atomic(&nfo_path, nfo.as_bytes()) {
        // 回滚本次新建的海报（覆盖的旧文件保持原样，不破坏用户已有海报）。
        for path in &created {
            let _ = std::fs::remove_file(path);
        }
        return Err(error);
    }
    if !nfo_existed {
        created.push(nfo_path.clone());
    }
    written.push(nfo_path.clone());

    let mut warnings = Vec::new();
    if let Some(poster_path) = poster_path.as_ref() {
        ensure_child_of(dir, poster_path)?;
    }
    if cover.is_none() {
        warnings.push(
            "未写入 poster：封面未请求或下载失败（NFO 已写入；可稍后重新应用或手动放置海报）"
                .to_owned(),
        );
    } else if let Some(note) = cover.and_then(|cover| cover.note.as_deref()) {
        warnings.push(note.to_owned());
    }

    Ok(TmdbWriteReport {
        nfo_path,
        poster_path,
        written,
        overwritten,
        warnings,
    })
}

/// 断言落点父目录就是规范化后的输出目录（防文件名逃逸）。
fn ensure_child_of(dir: &Path, path: &Path) -> Result<(), TmdbError> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid_output_path(format!("sidecar 路径非法：{}", display_path(path))))?;
    if parent != dir {
        return Err(invalid_output_path(format!(
            "sidecar 落点不在输出目录内（已拒绝）：{}",
            display_path(path)
        )));
    }
    if path.file_name().is_none() {
        return Err(invalid_output_path(format!(
            "sidecar 文件名为空（已拒绝）：{}",
            display_path(path)
        )));
    }
    Ok(())
}

/// 原子写文件（同目录临时文件 + rename；失败清理临时文件）。
fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), TmdbError> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmdb-sidecar".to_owned());
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}",
        crate::deps::manifest::unique_suffix()
    ));
    let result = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, contents)?;
        std::fs::rename(&tmp, path)
    })();
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(TmdbError::new(
                TMDB_IO_ERROR_CODE,
                format!("写入 {} 失败：{error}", display_path(path)),
            ))
        }
    }
}

/// 生成 Kodi 风格 movie NFO（XML 1.0；所有文本做转义/控制字符清洗）。
///
/// 字段映射：title/originaltitle、year、premiered、plot/outline、tagline、
/// runtime（分钟）、rating/votes、uniqueid type=tmdb（默认）+ imdb、genre、
/// studio、director、credits、actor（name/role/order）、country、language、
/// website（TMDB 电影页）与 source 标注。
pub fn build_nfo_xml(movie: &TmdbMovieDto) -> String {
    let mut xml = String::with_capacity(1024);
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n");
    xml.push_str("<movie>\n");
    push_xml_element(&mut xml, "title", &movie.title);
    if !movie.original_title.is_empty() {
        push_xml_element(&mut xml, "originaltitle", &movie.original_title);
    }
    if let Some(year) = movie.year {
        push_xml_element(&mut xml, "year", &year.to_string());
    }
    if let Some(date) = movie.release_date.as_deref() {
        push_xml_element(&mut xml, "premiered", date);
    }
    if let Some(summary) = movie.overview.as_deref() {
        push_xml_element(&mut xml, "plot", summary);
        push_xml_element(&mut xml, "outline", summary);
    }
    if let Some(tagline) = movie.tagline.as_deref() {
        push_xml_element(&mut xml, "tagline", tagline);
    }
    if let Some(runtime) = movie.runtime_minutes {
        push_xml_element(&mut xml, "runtime", &runtime.to_string());
    }
    if let Some(score) = movie.score {
        push_xml_element(&mut xml, "rating", &format!("{score:.1}"));
    }
    if let Some(votes) = movie.vote_count {
        push_xml_element(&mut xml, "votes", &votes.to_string());
    }
    xml.push_str(&format!(
        "  <uniqueid type=\"tmdb\" default=\"true\">{}</uniqueid>\n",
        movie.id
    ));
    if let Some(imdb) = movie.imdb_id.as_deref() {
        push_xml_element_with_attr(&mut xml, "uniqueid", &[("type", "imdb")], imdb);
    }
    for genre in &movie.genres {
        push_xml_element(&mut xml, "genre", genre);
    }
    for studio in &movie.studios {
        push_xml_element(&mut xml, "studio", studio);
    }
    for director in &movie.directors {
        push_xml_element(&mut xml, "director", director);
    }
    for writer in &movie.writers {
        push_xml_element(&mut xml, "credits", writer);
    }
    for (index, actor) in movie.actors.iter().enumerate() {
        xml.push_str("  <actor>\n");
        push_xml_element_indented(&mut xml, "name", &actor.name);
        push_xml_element_indented(
            &mut xml,
            "role",
            actor
                .character
                .as_deref()
                .unwrap_or(if index == 0 { "主演" } else { "演员" }),
        );
        push_xml_element_indented(&mut xml, "order", &index.to_string());
        xml.push_str("  </actor>\n");
    }
    for country in &movie.countries {
        push_xml_element(&mut xml, "country", country);
    }
    for language in &movie.spoken_languages {
        push_xml_element(&mut xml, "language", language);
    }
    if let Some(homepage) = movie.homepage.as_deref() {
        push_xml_element(&mut xml, "website", homepage);
    } else {
        push_xml_element(&mut xml, "website", &movie.tmdb_url);
    }
    push_xml_element(&mut xml, "source", TMDB_SOURCE_LABEL);
    xml.push_str("</movie>\n");
    xml
}

fn push_xml_element(xml: &mut String, tag: &str, text: &str) {
    xml.push_str(&format!(
        "  <{tag}>{}</{tag}>\n",
        crate::metadata::bangumi::xml_escape(text.trim())
    ));
}

fn push_xml_element_indented(xml: &mut String, tag: &str, text: &str) {
    xml.push_str(&format!(
        "    <{tag}>{}</{tag}>\n",
        crate::metadata::bangumi::xml_escape(text.trim())
    ));
}

fn push_xml_element_with_attr(
    xml: &mut String,
    tag: &str,
    attributes: &[(&str, &str)],
    text: &str,
) {
    let mut attributes_xml = String::new();
    for (name, value) in attributes {
        attributes_xml.push_str(&format!(
            " {name}=\"{}\"",
            crate::metadata::bangumi::xml_escape(value)
        ));
    }
    xml.push_str(&format!(
        "  <{tag}{attributes_xml}>{}</{tag}>\n",
        crate::metadata::bangumi::xml_escape(text.trim())
    ));
}

// ----------------------------------------------------------------------
// 本机设置（密钥 DPAPI 加密落盘、可清除、绝不回传明文）
// ----------------------------------------------------------------------

/// 设置文件名内的持久化结构（**明文密钥不在此结构内**）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct TmdbSettingsFile {
    schema: u32,
    language: String,
    #[serde(
        default,
        rename = "apiKeyEncrypted",
        skip_serializing_if = "Option::is_none"
    )]
    api_key_encrypted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

impl Default for TmdbSettingsFile {
    fn default() -> Self {
        Self {
            schema: TMDB_SETTINGS_SCHEMA,
            language: TMDB_DEFAULT_LANGUAGE.to_owned(),
            api_key_encrypted: None,
            updated_at: None,
        }
    }
}

impl fmt::Debug for TmdbSettingsFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TmdbSettingsFile")
            .field("schema", &self.schema)
            .field("language", &self.language)
            .field(
                "api_key_encrypted",
                &self.api_key_encrypted.as_ref().map(|_| "<redacted-dpapi>"),
            )
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 读取后的内存设置（含解密密钥；只在进程内使用）。
///
/// **`Debug` 手工实现**：密钥永远输出 `<redacted>`，防止设置结构被 `{:?}`
/// 写进日志/错误面板时泄漏。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LoadedTmdbSettings {
    /// 语言。
    pub language: String,
    /// 解密后的密钥（仅内存；不会序列化/回传前端）。
    pub api_key: Option<String>,
    /// 密钥是否已配置（DPAPI 密文存在且解密成功）。
    pub api_key_configured: bool,
    /// 读取警告（损坏/解密失败；不含密钥）。
    pub warning: Option<String>,
}

impl fmt::Debug for LoadedTmdbSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoadedTmdbSettings")
            .field("language", &self.language)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("api_key_configured", &self.api_key_configured)
            .field("warning", &self.warning)
            .finish()
    }
}

/// 设置文件路径：优先 `%LOCALAPPDATA%\Blushift`，便携布局回退 `<exe>\data`。
pub fn settings_path(env: &ProbeEnv) -> PathBuf {
    env.blushift_root()
        .unwrap_or_else(|| env.portable_data_dir())
        .join(TMDB_SETTINGS_FILE_NAME)
}

/// 读取设置（文件不存在 → 默认值；损坏 → 默认值 + warning，不阻塞刮削）。
pub fn load_for_env(env: &ProbeEnv) -> (LoadedTmdbSettings, PathBuf, Option<String>) {
    let path = settings_path(env);
    match load_settings(&path) {
        Ok(loaded) => (loaded, path, None),
        Err(message) => (
            LoadedTmdbSettings {
                language: TMDB_DEFAULT_LANGUAGE.to_owned(),
                ..Default::default()
            },
            path,
            Some(message),
        ),
    }
}

/// 读取并解密设置文件。
pub fn load_settings(path: &Path) -> Result<LoadedTmdbSettings, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedTmdbSettings {
                language: TMDB_DEFAULT_LANGUAGE.to_owned(),
                ..Default::default()
            });
        }
        Err(error) => {
            return Err(format!(
                "[{TMDB_SETTINGS_INVALID_CODE}] 读取 TMDB 设置失败（{}）：{error}",
                path.display()
            ));
        }
    };
    let file: TmdbSettingsFile = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "[{TMDB_SETTINGS_INVALID_CODE}] TMDB 设置文件损坏（{}）：{error}；已回退默认值（请重新保存密钥/语言）",
            path.display()
        )
    })?;
    if file.schema != TMDB_SETTINGS_SCHEMA {
        return Err(format!(
            "[{TMDB_SETTINGS_INVALID_CODE}] TMDB 设置 schema={} 不受支持（期望 {TMDB_SETTINGS_SCHEMA}）；已回退默认值",
            file.schema
        ));
    }
    let language = normalize_language(Some(&file.language))
        .unwrap_or_else(|| TMDB_DEFAULT_LANGUAGE.to_owned());
    let mut warning = None;
    let api_key = match file.api_key_encrypted.as_deref() {
        Some(encrypted) => match dpapi::unprotect(encrypted) {
            Ok(plaintext) => normalize_api_key(&plaintext),
            Err(error) => {
                warning = Some(format!(
                    "TMDB 密钥解密失败（{error}）：请重新保存密钥（密文保留，不会回退明文）"
                ));
                None
            }
        },
        None => None,
    };
    if api_key.is_none() && file.api_key_encrypted.is_none() {
        warning = None;
    }
    Ok(LoadedTmdbSettings {
        language,
        api_key_configured: api_key.is_some(),
        api_key,
        warning,
    })
}

/// 应用设置更新并原子落盘（密钥用 DPAPI 加密；加密失败拒绝保存，绝不写明文）。
pub fn update_settings_for_env(
    env: &ProbeEnv,
    update: &TmdbSettingsUpdateDto,
) -> Result<(TmdbSettingsDto, PathBuf), String> {
    let path = settings_path(env);
    let (current, _, load_warning) = load_for_env(env);
    let language = match update.language.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            normalize_language(Some(raw)).ok_or_else(|| invalid_language_error(raw).to_string())?
        }
        _ => current.language,
    };
    let mut api_key = if update.clear_api_key {
        None
    } else {
        current.api_key
    };
    if !update.clear_api_key {
        if let Some(raw) = update.api_key.as_deref() {
            if !raw.trim().is_empty() {
                api_key = Some(
                    normalize_api_key(raw).ok_or_else(|| invalid_api_key_error().to_string())?,
                );
            }
        }
    }
    let api_key_encrypted = match api_key.as_deref() {
        Some(key) => Some(dpapi::protect(key).map_err(|error| {
            format!(
                "[{TMDB_KEY_PROTECT_FAILED_CODE}] TMDB 密钥无法用平台安全存储编码（{error}）：\
                 为避免明文落盘，已拒绝保存密钥"
            )
        })?),
        None => None,
    };
    let file = TmdbSettingsFile {
        schema: TMDB_SETTINGS_SCHEMA,
        language: language.clone(),
        api_key_encrypted,
        updated_at: Some(now_iso8601()),
    };
    write_settings_json(&path, &file)?;
    Ok((
        TmdbSettingsDto {
            api_key_configured: api_key.is_some(),
            language,
            settings_path: path.display().to_string(),
            warning: load_warning,
            attribution: TMDB_ATTRIBUTION.to_owned(),
            terms_note: TMDB_TERMS_NOTE.to_owned(),
        },
        path,
    ))
}

/// 当前设置 DTO（**不回传密钥明文**）。
pub fn settings_dto_for_env(env: &ProbeEnv) -> TmdbSettingsDto {
    let (loaded, path, warning) = load_for_env(env);
    TmdbSettingsDto {
        api_key_configured: loaded.api_key_configured,
        language: loaded.language,
        settings_path: path.display().to_string(),
        warning,
        attribution: TMDB_ATTRIBUTION.to_owned(),
        terms_note: TMDB_TERMS_NOTE.to_owned(),
    }
}

/// 原子写入设置 JSON（同目录临时文件 + rename；失败不留半截 JSON）。
fn write_settings_json(path: &Path, file: &TmdbSettingsFile) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "[{TMDB_IO_ERROR_CODE}] 创建 TMDB 设置目录失败（{}）：{error}",
                parent.display()
            )
        })?;
    }
    let mut json = serde_json::to_string_pretty(file)
        .map_err(|error| format!("[{TMDB_IO_ERROR_CODE}] TMDB 设置序列化失败：{error}"))?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{TMDB_SETTINGS_FILE_NAME}.tmp-{}",
        crate::deps::manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        write_private_settings_file(&tmp, json.as_bytes())?;
        std::fs::rename(&tmp, path)?;
        // rename 保留临时文件权限；这里再强制一次（防御旧目标权限/文件系统差异）。
        #[cfg(unix)]
        enforce_owner_only_permissions(path)?;
        Ok(())
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!(
                "[{TMDB_IO_ERROR_CODE}] 写入 TMDB 设置失败（{}）：{error}",
                path.display()
            ))
        }
    }
}

/// 写设置临时文件：Unix 以 `0600` 创建（密钥/DPAPI 密文所在文件绝不 group/world 可读）。
fn write_private_settings_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

/// Unix：把设置文件权限强制为 `0600`（owner-only）。
#[cfg(unix)]
fn enforce_owner_only_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// 解析本次请求使用的密钥：显式传入优先，否则读本机设置（DPAPI 解密）。
fn resolve_api_key(
    env: &ProbeEnv,
    explicit: Option<&str>,
) -> Result<(String, Vec<String>), TmdbError> {
    if let Some(raw) = explicit {
        if !raw.trim().is_empty() {
            return normalize_api_key(raw)
                .map(|key| (key, Vec::new()))
                .ok_or_else(invalid_api_key_error);
        }
    }
    let (loaded, _, warning) = load_for_env(env);
    let mut warnings = Vec::new();
    if let Some(warning) = warning {
        warnings.push(warning);
    }
    match loaded.api_key {
        Some(key) => Ok((key, warnings)),
        None => Err(TmdbError::new(
            TMDB_API_KEY_MISSING_CODE,
            "未配置 TMDB 密钥：请在卡片中填写并保存 TMDB v3 API Key 或 v4 Read Access Token（只保存在本机），或本次临时输入后重试",
        )),
    }
}

/// 解析本次请求使用的语言：显式传入优先，否则读本机设置。
fn resolve_language(env: &ProbeEnv, explicit: Option<&str>) -> Result<String, TmdbError> {
    if let Some(raw) = explicit {
        if !raw.trim().is_empty() {
            return normalize_language(Some(raw)).ok_or_else(|| invalid_language_error(raw));
        }
    }
    let (loaded, _, _) = load_for_env(env);
    normalize_language(Some(&loaded.language))
        .ok_or_else(|| invalid_language_error(&loaded.language))
}

// ----------------------------------------------------------------------
// Windows DPAPI（与 cd::online::metadata_settings 中同一套封装，独立副本；
// 因任务写作用域不允许修改 CD 文件，这里只链接系统 DLL，不新增 crate）
// ----------------------------------------------------------------------

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;
    use std::ptr;

    use base64::Engine as _;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    /// 应用内固定 entropy（与 TMDB 密钥一起参与加密；不随文件分发）。
    const ENTROPY: &[u8] = b"Blushift.VideoMeta.TmdbApiKey.v1";

    fn blob(bytes: &[u8]) -> DataBlob {
        DataBlob {
            cb_data: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            pb_data: bytes.as_ptr().cast_mut(),
        }
    }

    /// 释放 DPAPI 分配的输出了解内存（`LocalFree`）。
    ///
    /// # Safety
    /// `data` 必须是系统 API 成功返回的 DATA_BLOB（`pb_data` 由 `LocalAlloc` 分配）。
    unsafe fn free_output(data: &DataBlob) {
        if !data.pb_data.is_null() {
            // SAFETY: DPAPI 输出缓冲区由 LocalAlloc 分配，用 LocalFree 释放。
            unsafe {
                LocalFree(data.pb_data.cast::<c_void>());
            }
        }
    }

    fn last_error(context: &str) -> String {
        format!(
            "{context}（Win32 错误码 {}）",
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        )
    }

    /// 加密明文密钥 → base64（DPAPI blob）。
    pub fn protect(plaintext: &str) -> Result<String, String> {
        let input = blob(plaintext.as_bytes());
        let entropy = blob(ENTROPY);
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        // SAFETY: 输入/输出均为有效指针；输出由系统分配，成功后 LocalFree。
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(last_error("CryptProtectData 失败"));
        }
        // SAFETY: 成功时 pb_data/cb_data 描述系统分配的缓冲区。
        let bytes = unsafe {
            if output.pb_data.is_null() || output.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            }
        };
        // SAFETY: 输出缓冲区由系统分配。
        unsafe { free_output(&output) };
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    /// base64（DPAPI blob）→ 明文密钥。
    pub fn unprotect(encoded: &str) -> Result<String, String> {
        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|error| format!("DPAPI 密文 base64 解析失败：{error}"))?;
        if ciphertext.is_empty() {
            return Err("DPAPI 密文为空".to_owned());
        }
        let input = blob(&ciphertext);
        let entropy = blob(ENTROPY);
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let mut description: *mut u16 = ptr::null_mut();
        // SAFETY: 输入/输出均为有效指针；输出由系统分配，成功后 LocalFree。
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                &mut description,
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if !description.is_null() {
            // SAFETY: 系统分配的说明字符串，用 LocalFree 释放。
            unsafe {
                LocalFree(description.cast::<c_void>());
            }
        }
        if ok == 0 {
            return Err(last_error("CryptUnprotectData 失败"));
        }
        // SAFETY: 成功时 pb_data/cb_data 描述系统分配的缓冲区。
        let bytes = unsafe {
            if output.pb_data.is_null() || output.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            }
        };
        // SAFETY: 输出缓冲区由系统分配。
        unsafe { free_output(&output) };
        String::from_utf8(bytes).map_err(|error| format!("DPAPI 明文不是 UTF-8：{error}"))
    }
}

/// 非 Windows：使用 **Linux 本机 owner-only（0600）** 存储。
///
/// 不引入 OS 密钥环/crate：密文带显式 `linux-0600:` 前缀 + base64 明文，落盘文件由
/// [`write_settings_json`] 强制 `0600`。前缀让读取端能明确区分：
/// - `linux-0600:` → 本平台格式；
/// - 其它（例如迁移过来的 Windows DPAPI base64）→ 明确报错并提示重新保存，绝不把旧密文
///   误当明文/新格式。
#[cfg(not(windows))]
mod dpapi {
    use base64::Engine as _;

    /// Linux 存储格式前缀（显式标记，避免与 Windows DPAPI base64 混淆）。
    pub(crate) const LINUX_PREFIX: &str = "linux-0600:";

    /// 明文密钥 → `linux-0600:<base64>`（不写明文；权限由设置写入函数强制 0600）。
    pub fn protect(plaintext: &str) -> Result<String, String> {
        if plaintext.is_empty() {
            return Err("密钥为空".to_owned());
        }
        Ok(format!(
            "{LINUX_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(plaintext.as_bytes())
        ))
    }

    /// `linux-0600:<base64>` → 明文密钥（其它格式明确拒绝，不回退明文）。
    pub fn unprotect(encoded: &str) -> Result<String, String> {
        let trimmed = encoded.trim();
        let payload = trimmed.strip_prefix(LINUX_PREFIX).ok_or_else(|| {
            "当前平台不支持 Windows DPAPI 密文（期望 linux-0600: 前缀）：请重新保存密钥"
                .to_owned()
        })?;
        if payload.is_empty() {
            return Err("密钥密文为空".to_owned());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|error| format!("密钥 base64 解析失败：{error}"))?;
        if bytes.is_empty() {
            return Err("密钥明文为空".to_owned());
        }
        String::from_utf8(bytes).map_err(|error| format!("密钥明文不是 UTF-8：{error}"))
    }
}

// ----------------------------------------------------------------------
// 命令层（本模块自带；lib.rs 只注册，不改 commands.rs）
// ----------------------------------------------------------------------

/// 进程级 TMDB 客户端：复用 ureq Agent + 进程内缓存 + 全局串行限流。
fn tmdb_client() -> &'static TmdbClient {
    static CLIENT: std::sync::OnceLock<TmdbClient> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| TmdbClient::new(Arc::new(crate::cd::online::UreqTransport::new())))
}

/// 单次命令的 [`HttpGate`] 截止时刻（有界在线预算）。
fn tmdb_deadline() -> Instant {
    Instant::now() + TMDB_COMMAND_BUDGET
}

/// TMDB 海报缓存根：`%LOCALAPPDATA%\Blushift\cache\tmdb`（便携版在 `<exe>\data\cache\tmdb`）。
fn cover_cache_dir(env: &ProbeEnv) -> PathBuf {
    env.blushift_root()
        .map(|root| root.join("cache").join("tmdb"))
        .unwrap_or_else(|| env.portable_data_dir().join("cache").join("tmdb"))
}

/// 海报缓存文件（`<movieId>-<size>.img`；扩展名由魔数判定，不信任后缀）。
fn cover_cache_file(dir: &Path, movie_id: u64, size: &str) -> PathBuf {
    dir.join(format!("{movie_id}-{size}.img"))
}

/// 读磁盘海报缓存（魔数校验；损坏/不存在 → `None`）。
fn read_cached_cover(dir: &Path, movie_id: u64, size: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(cover_cache_file(dir, movie_id, size)).ok()?;
    image_mime(&bytes)?;
    Some(bytes)
}

/// 写磁盘海报缓存（失败只返回 `None`，不影响主流程）。
fn write_cached_cover(dir: &Path, movie_id: u64, size: &str, bytes: &[u8]) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let path = cover_cache_file(dir, movie_id, size);
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

/// 封面字节 → DTO（`dataUrl` 供 CSP 下预览；`cachePath` 供应用复用/排障）。
fn cover_dto(
    status: &str,
    bytes: Option<&[u8]>,
    url: Option<&str>,
    cache_path: Option<&Path>,
    note: Option<String>,
) -> TmdbCoverDto {
    let mime = bytes.and_then(image_mime);
    let dimensions = bytes.and_then(image_dimensions);
    let data_url = mime.and_then(|mime| {
        bytes.and_then(|bytes| {
            crate::metadata::bangumi::cover_data_url(mime, bytes, 5 * 1024 * 1024)
        })
    });
    TmdbCoverDto {
        status: status.to_owned(),
        data_url,
        cache_path: cache_path.map(|path| path.display().to_string()),
        url: url.map(str::to_owned),
        mime: mime.map(str::to_owned),
        bytes: bytes.map(|bytes| bytes.len() as u64),
        width: dimensions.map(|(width, _)| width),
        height: dimensions.map(|(_, height)| height),
        message: note,
    }
}

/// 搜索结果附加封面缩略图（有界：≤10 张、每张 ≤512 KiB；失败只降级）。
fn attach_search_cover(
    client: &TmdbClient,
    gate: &HttpGate<'_>,
    cache_dir: &Path,
    item: &mut TmdbSearchItemDto,
    index: usize,
) -> bool {
    if index >= TMDB_SEARCH_COVER_LIMIT {
        item.cover = Some(TmdbCoverDto {
            status: "skipped".to_owned(),
            message: Some(format!(
                "单次搜索最多加载 {} 张封面预览（此条未加载，选择后仍可在详情预览）",
                TMDB_SEARCH_COVER_LIMIT
            )),
            ..Default::default()
        });
        return true;
    }
    let Some(poster_path) = item.poster_path.clone() else {
        item.cover = Some(TmdbCoverDto {
            status: "noCover".to_owned(),
            message: Some("该电影没有海报".to_owned()),
            ..Default::default()
        });
        return true;
    };
    if let Some(bytes) = read_cached_cover(cache_dir, item.id, "thumb") {
        let cache_file = cover_cache_file(cache_dir, item.id, "thumb");
        item.cover = Some(cover_dto(
            "fetched",
            Some(&bytes),
            item.poster_url.as_deref(),
            Some(&cache_file),
            Some("来自本地海报缓存（单次搜索不重复下载）".to_owned()),
        ));
        return true;
    }
    match client.fetch_cover_with(&poster_path, TmdbPosterSize::Thumb, gate) {
        Ok(cover) => {
            let cache_path = write_cached_cover(cache_dir, item.id, "thumb", &cover.bytes);
            item.cover = Some(cover_dto(
                "fetched",
                Some(&cover.bytes),
                Some(&cover.source_url),
                cache_path.as_deref(),
                cover.note.clone(),
            ));
            true
        }
        Err(error) => {
            item.cover = Some(cover_dto(
                "failed",
                None,
                item.poster_url.as_deref(),
                None,
                Some(error.to_string()),
            ));
            false
        }
    }
}

/// 详情/应用附带的封面字节（优先复用磁盘缓存，避免重复下载）。
fn resolve_cover_bytes(
    env: &ProbeEnv,
    client: &TmdbClient,
    gate: &HttpGate<'_>,
    movie: &TmdbMovieDto,
    size: TmdbPosterSize,
    warnings: &mut Vec<String>,
) -> Option<(TmdbCoverBytes, Option<PathBuf>)> {
    let Some(poster_path) = movie.poster_path.clone() else {
        return None;
    };
    let cache_dir = cover_cache_dir(env);
    // ① 详情/应用可复用 preview/poster 缓存（>=400px）。
    if matches!(size, TmdbPosterSize::Preview | TmdbPosterSize::Poster) {
        for cached_size in ["preview", "poster"] {
            if let Some(bytes) = read_cached_cover(&cache_dir, movie.id, cached_size) {
                let dimensions = image_dimensions(&bytes);
                if dimensions.is_some_and(|(width, _)| width >= 400) {
                    let mime = image_mime(&bytes).unwrap_or("image/jpeg");
                    let cover = TmdbCoverBytes {
                        source_url: movie.poster_url.clone().unwrap_or_default(),
                        bytes,
                        mime,
                        width: dimensions.map(|(width, _)| width),
                        height: dimensions.map(|(_, height)| height),
                        note: Some("复用本机海报缓存（避免重复下载）".to_owned()),
                    };
                    let cache_path =
                        write_cached_cover(&cache_dir, movie.id, size.id(), &cover.bytes);
                    return Some((cover, cache_path));
                }
            }
        }
    }
    // ② 有界下载。
    match client.fetch_cover_with(&poster_path, size, gate) {
        Ok(cover) => {
            let cache_path = write_cached_cover(&cache_dir, movie.id, size.id(), &cover.bytes);
            if let Some(note) = cover.note.as_deref() {
                warnings.push(note.to_owned());
            }
            Some((cover, cache_path))
        }
        Err(error) => {
            warnings.push(format!("海报下载失败：{error}（不影响 NFO 写入）"));
            None
        }
    }
}

/// `tmdb_search` 的阻塞实现（用户显式触发；空结果不是错误）。
fn search_blocking(
    keyword: &str,
    year: Option<u32>,
    language: Option<&str>,
    api_key: Option<&str>,
) -> Result<TmdbSearchDto, String> {
    let env = ProbeEnv::from_process();
    let language = resolve_language(&env, language).map_err(|error| error.to_string())?;
    let (key, mut warnings) = resolve_api_key(&env, api_key).map_err(|error| error.to_string())?;
    let never_cancelled = || false;
    let gate = HttpGate::new(&never_cancelled, Some(tmdb_deadline()));
    let outcome = tmdb_client()
        .search_with(keyword, year, &language, &key, &gate)
        .map_err(|error| error.to_string())?;
    warnings.extend(outcome.warnings);
    let cache_dir = cover_cache_dir(&env);
    let mut items = outcome.items;
    let mut cover_failures = 0usize;
    for (index, item) in items.iter_mut().enumerate() {
        if !attach_search_cover(tmdb_client(), &gate, &cache_dir, item, index) {
            cover_failures += 1;
        }
    }
    if cover_failures > 0 {
        warnings.push(format!(
            "{cover_failures} 条搜索结果的海报预览下载失败（不影响搜索/应用；应用时会重新尝试）"
        ));
    }
    if items.iter().any(|item| {
        item.cover
            .as_ref()
            .is_some_and(|cover| cover.status == "skipped")
    }) {
        warnings.push(format!(
            "为控制单次请求量，只有前 {} 条结果加载了海报预览",
            TMDB_SEARCH_COVER_LIMIT
        ));
    }
    Ok(TmdbSearchDto {
        keyword: outcome.keyword,
        year: outcome.year,
        language: outcome.language,
        total: outcome.total,
        items,
        source: TMDB_SOURCE.to_owned(),
        source_label: TMDB_SOURCE_LABEL.to_owned(),
        attribution: TMDB_ATTRIBUTION.to_owned(),
        from_cache: outcome.from_cache,
        cache_age_seconds: outcome.cache_age.map(|age| age.as_secs()),
        warnings,
        fetched_at: now_iso8601(),
    })
}

/// `tmdb_movie` 的阻塞实现：详情 + 封面预览。
fn movie_blocking(
    id: u64,
    language: Option<&str>,
    api_key: Option<&str>,
) -> Result<TmdbMovieReportDto, String> {
    let env = ProbeEnv::from_process();
    let language = resolve_language(&env, language).map_err(|error| error.to_string())?;
    let (key, mut warnings) = resolve_api_key(&env, api_key).map_err(|error| error.to_string())?;
    let never_cancelled = || false;
    let gate = HttpGate::new(&never_cancelled, Some(tmdb_deadline()));
    let outcome = tmdb_client()
        .movie_with(id, &language, &key, &gate)
        .map_err(|error| error.to_string())?;
    let mut movie = outcome.movie;
    warnings.extend(outcome.warnings);
    let cache_dir = cover_cache_dir(&env);
    let cover = match resolve_cover_bytes(
        &env,
        tmdb_client(),
        &gate,
        &movie,
        TmdbPosterSize::Preview,
        &mut warnings,
    ) {
        Some((cover, cache_path)) => cover_dto(
            "fetched",
            Some(&cover.bytes),
            Some(&cover.source_url),
            cache_path.as_deref(),
            cover.note.clone(),
        ),
        None if movie.poster_path.is_none() => cover_dto(
            "noCover",
            None,
            None,
            None,
            Some("该电影没有海报".to_owned()),
        ),
        None => {
            let cached = read_cached_cover(&cache_dir, movie.id, "preview")
                .or_else(|| read_cached_cover(&cache_dir, movie.id, "poster"));
            match cached {
                Some(bytes) => cover_dto(
                    "fetched",
                    Some(&bytes),
                    movie.poster_url.as_deref(),
                    Some(&cover_cache_file(&cache_dir, movie.id, "preview")),
                    Some("来自本地海报缓存（当前网络下载失败）".to_owned()),
                ),
                None => cover_dto(
                    "failed",
                    None,
                    movie.poster_url.as_deref(),
                    None,
                    warnings.last().cloned(),
                ),
            }
        }
    };
    movie.cover = Some(cover);
    Ok(TmdbMovieReportDto {
        movie,
        source: TMDB_SOURCE.to_owned(),
        source_label: TMDB_SOURCE_LABEL.to_owned(),
        attribution: TMDB_ATTRIBUTION.to_owned(),
        from_cache: outcome.from_cache,
        cache_age_seconds: outcome.cache_age.map(|age| age.as_secs()),
        warnings,
        fetched_at: now_iso8601(),
    })
}

/// `tmdb_apply` 的阻塞实现（写 NFO + poster；不重新封装 MKV）。
fn apply_blocking(
    output_path: &str,
    movie_id: u64,
    write_poster: bool,
    language: Option<&str>,
    api_key: Option<&str>,
) -> Result<TmdbApplyReportDto, String> {
    let env = ProbeEnv::from_process();
    let language = resolve_language(&env, language).map_err(|error| error.to_string())?;
    let (key, mut warnings) = resolve_api_key(&env, api_key).map_err(|error| error.to_string())?;
    let never_cancelled = || false;
    let gate = HttpGate::new(&never_cancelled, Some(tmdb_deadline()));
    let outcome = tmdb_client()
        .movie_with(movie_id, &language, &key, &gate)
        .map_err(|error| error.to_string())?;
    let movie = outcome.movie;
    warnings.extend(outcome.warnings);
    let target = resolve_apply_target(output_path).map_err(|error| error.to_string())?;

    let mut cover_dto_value = TmdbCoverDto {
        status: "notRequested".to_owned(),
        message: Some("未请求下载海报（writePoster=false）：只写 NFO".to_owned()),
        ..Default::default()
    };
    let cover_bytes = if write_poster {
        match resolve_cover_bytes(
            &env,
            tmdb_client(),
            &gate,
            &movie,
            TmdbPosterSize::Poster,
            &mut warnings,
        ) {
            Some((cover, cache_path)) => {
                cover_dto_value = cover_dto(
                    "fetched",
                    Some(&cover.bytes),
                    Some(&cover.source_url),
                    cache_path.as_deref(),
                    cover.note.clone(),
                );
                Some(cover)
            }
            None => {
                let message = if movie.poster_path.is_none() {
                    Some("该电影没有海报：只写 NFO（可稍后手动放置 poster.jpg）".to_owned())
                } else {
                    warnings.last().cloned()
                };
                cover_dto_value = cover_dto(
                    if movie.poster_path.is_none() {
                        "noCover"
                    } else {
                        "failed"
                    },
                    None,
                    movie.poster_url.as_deref(),
                    None,
                    message,
                );
                None
            }
        }
    } else {
        None
    };

    let report = write_media_sidecar(&target, &movie, cover_bytes.as_ref())
        .map_err(|error| error.to_string())?;
    warnings.extend(report.warnings);
    if let Some(path) = report.poster_path.as_ref() {
        // 应用结果里的 `cover.cachePath` 指向实际写入的海报文件（便于复制/排障）。
        cover_dto_value.cache_path = Some(display_path(path));
    }
    Ok(TmdbApplyReportDto {
        movie_id: movie.id,
        output_path: output_path.trim().to_owned(),
        nfo_path: display_path(&report.nfo_path),
        poster_path: report.poster_path.as_ref().map(|path| display_path(path)),
        cover: cover_dto_value,
        written: report
            .written
            .iter()
            .map(|path| display_path(path))
            .collect(),
        overwritten: report
            .overwritten
            .iter()
            .map(|path| display_path(path))
            .collect(),
        warnings,
        attribution: TMDB_ATTRIBUTION.to_owned(),
        done_at: now_iso8601(),
    })
}

/// 读取 TMDB 本机设置（密钥只回传「是否已配置」，**不回传明文**）。
pub fn tmdb_settings_get() -> Result<TmdbSettingsDto, String> {
    let env = ProbeEnv::from_process();
    Ok(settings_dto_for_env(&env))
}

/// 保存 TMDB 本机设置：密钥用 Windows DPAPI 加密落盘（明文不落盘），可显式清除。
pub fn tmdb_settings_set(update: TmdbSettingsUpdateDto) -> Result<TmdbSettingsDto, String> {
    let env = ProbeEnv::from_process();
    let (mut dto, path) = update_settings_for_env(&env, &update)?;
    dto.settings_path = path.display().to_string();
    Ok(dto)
}

/// 搜索 TMDB 电影（**仅用户点击搜索时联网**）。
///
/// - `keyword`：作品名（中文/原名均可）；`year`：可选年份过滤；
/// - `language`：`zh-CN`（默认）/`zh-TW`/`ja`/`en-US` 等；
/// - `apiKey`：可选；传入则本次使用（不落盘），为空则使用本机已保存密钥；
/// - 搜索结果含海报缩略图 `dataUrl`（CSP 限制下不能直接加载远程图）。
///
/// 稳定错误码：`TMDB_API_KEY_MISSING` / `TMDB_AUTH_FAILED` / `TMDB_INVALID_KEYWORD` /
/// `TMDB_NETWORK_FAILURE` / `TMDB_RATE_LIMITED` / `TMDB_SERVER_ERROR` /
/// `TMDB_REDIRECT_REJECTED` / `TMDB_RESPONSE_TOO_LARGE` 等。
pub fn tmdb_search(
    keyword: String,
    year: Option<u32>,
    language: Option<String>,
    api_key: Option<String>,
) -> Result<TmdbSearchDto, String> {
    search_blocking(&keyword, year, language.as_deref(), api_key.as_deref())
}

/// 获取 TMDB 电影详情（含类型/片长/导演/编剧/演员 + 海报预览）。
///
/// 稳定错误码：`TMDB_INVALID_MOVIE_ID` / `TMDB_NOT_IN_DATABASE` / `TMDB_AUTH_FAILED` /
/// `TMDB_API_KEY_MISSING` / 网络类错误码。
pub fn tmdb_movie(
    id: u64,
    language: Option<String>,
    api_key: Option<String>,
) -> Result<TmdbMovieReportDto, String> {
    movie_blocking(id, language.as_deref(), api_key.as_deref())
}

/// 应用 TMDB 电影：写 Kodi movie NFO + 海报到指定输出目录/文件旁。
///
/// - `outputPath`：媒体文件绝对路径（如 `D:\Rips\Movie.mkv`，父目录须存在）或
///   已存在的绝对目录；文件目标写 `<stem>.nfo`/`<stem>-poster.jpg`，目录目标写
///   `movie.nfo`/`poster.jpg`；
/// - `writePoster`：是否下载海报（≤10 MiB；失败不影响 NFO，但不会写半截图片）；
/// - `language`/`apiKey`：同搜索。
///
/// 覆盖同名文件时在 `overwritten` 中列出（不静默）；**不重新封装/不修改媒体文件**。
/// 稳定错误码：`TMDB_INVALID_OUTPUT_PATH` / `TMDB_IO_ERROR` / 详情查询类错误码。
pub fn tmdb_apply(
    output_path: String,
    movie_id: u64,
    write_poster: bool,
    language: Option<String>,
    api_key: Option<String>,
) -> Result<TmdbApplyReportDto, String> {
    apply_blocking(
        &output_path,
        movie_id,
        write_poster,
        language.as_deref(),
        api_key.as_deref(),
    )
}

/// `tmdb_tv_search` 的阻塞实现（用户显式触发；不下载封面，轻量快速）。
pub(crate) fn tv_search_blocking(
    keyword: &str,
    year: Option<u32>,
    language: Option<&str>,
    explicit_key: Option<&str>,
) -> Result<TmdbTvSearchDto, String> {
    let env = ProbeEnv::from_process();
    let language = resolve_language(&env, language).map_err(|error| error.to_string())?;
    let (key, mut warnings) =
        resolve_api_key(&env, explicit_key).map_err(|error| error.to_string())?;
    let never_cancelled = || false;
    let gate = HttpGate::new(&never_cancelled, Some(tmdb_deadline()));
    let mut dto = tmdb_client()
        .tv_search_with(keyword, year, &language, &key, &gate)
        .map_err(|error| error.to_string())?;
    warnings.extend(dto.warnings);
    dto.warnings = warnings;
    Ok(dto)
}

/// `tmdb_tv_details` 的阻塞实现（季列表；无封面下载）。
pub(crate) fn tv_details_blocking(
    tv_id: u32,
    language: Option<&str>,
    explicit_key: Option<&str>,
) -> Result<TmdbTvDetailsDto, String> {
    let env = ProbeEnv::from_process();
    let language = resolve_language(&env, language).map_err(|error| error.to_string())?;
    let (key, mut warnings) =
        resolve_api_key(&env, explicit_key).map_err(|error| error.to_string())?;
    let never_cancelled = || false;
    let gate = HttpGate::new(&never_cancelled, Some(tmdb_deadline()));
    let mut dto = tmdb_client()
        .tv_details_with(tv_id, &language, &key, &gate)
        .map_err(|error| error.to_string())?;
    warnings.extend(dto.warnings);
    dto.warnings = warnings;
    Ok(dto)
}

/// `tmdb_tv_season` 的阻塞实现（单季集列表；无封面下载）。
pub(crate) fn tv_season_blocking(
    tv_id: u32,
    season_number: u32,
    language: Option<&str>,
    explicit_key: Option<&str>,
) -> Result<TmdbTvSeasonDto, String> {
    let env = ProbeEnv::from_process();
    let language = resolve_language(&env, language).map_err(|error| error.to_string())?;
    let (key, mut warnings) =
        resolve_api_key(&env, explicit_key).map_err(|error| error.to_string())?;
    let never_cancelled = || false;
    let gate = HttpGate::new(&never_cancelled, Some(tmdb_deadline()));
    let mut dto = tmdb_client()
        .tv_season_with(tv_id, season_number, &language, &key, &gate)
        .map_err(|error| error.to_string())?;
    warnings.extend(dto.warnings);
    dto.warnings = warnings;
    Ok(dto)
}

/// 搜索 TMDB 电视剧（**仅用户点击搜索时联网**；轻量，不下载封面）。
///
/// - `keyword`：剧名（中文/原名均可）；`year`：可选首播年份过滤；
/// - `language`：`zh-CN`（默认）/`zh-TW`/`ja`/`en-US` 等；
/// - 返回最多 [`TMDB_TV_SEARCH_LIMIT`] 条，含剧名/原名/首播日期/年份/简介/评分与 TMDB 回链；
/// - 密钥复用本机 DPAPI 保存的 TMDB v3 API Key / v4 Token（不回传明文）。
///
/// 稳定错误码：`TMDB_API_KEY_MISSING` / `TMDB_AUTH_FAILED` / `TMDB_INVALID_KEYWORD` /
/// `TMDB_INVALID_YEAR` / `TMDB_INVALID_LANGUAGE` / `TMDB_NETWORK_FAILURE` /
/// `TMDB_RATE_LIMITED` / `TMDB_SERVER_ERROR` / `TMDB_REDIRECT_REJECTED` /
/// `TMDB_RESPONSE_TOO_LARGE` 等。
pub fn tmdb_tv_search(
    keyword: String,
    year: Option<u32>,
    language: Option<String>,
) -> Result<TmdbTvSearchDto, String> {
    tv_search_blocking(&keyword, year, language.as_deref(), None)
}

/// 获取 TMDB 电视剧详情（剧名/原名/首播日期 + 季列表）。
///
/// 季列表按季号升序、特别篇（season 0）排在最后；不下载封面（轻量）。
/// 稳定错误码：`TMDB_INVALID_TV_ID` / `TMDB_NOT_IN_DATABASE` / `TMDB_AUTH_FAILED` /
/// `TMDB_API_KEY_MISSING` / `TMDB_INVALID_LANGUAGE` / 网络类错误码。
pub fn tmdb_tv_details(
    tv_id: u32,
    language: Option<String>,
) -> Result<TmdbTvDetailsDto, String> {
    tv_details_blocking(tv_id, language.as_deref(), None)
}

/// 获取 TMDB 电视剧单季详情（集列表按集号升序）。
///
/// - `seasonNumber`：0 = 特别篇；上限 [`TMDB_TV_SEASON_MAX`]；
/// - 集信息含集号/季号/集名/播出日期/片长/简介；不下载封面（轻量）。
/// 稳定错误码：`TMDB_INVALID_TV_ID` / `TMDB_INVALID_SEASON_NUMBER` /
/// `TMDB_NOT_IN_DATABASE` / `TMDB_AUTH_FAILED` / `TMDB_API_KEY_MISSING` /
/// `TMDB_INVALID_LANGUAGE` / 网络类错误码。
pub fn tmdb_tv_season(
    tv_id: u32,
    season_number: u32,
    language: Option<String>,
) -> Result<TmdbTvSeasonDto, String> {
    tv_season_blocking(tv_id, season_number, language.as_deref(), None)
}

// ----------------------------------------------------------------------
// 单测（全部离线：MockTransport / 纯函数 / 临时目录；不建立任何 socket）
// ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::{HttpResponse, MockTransport};
    use std::sync::Arc;

    const API_KEY: &str = "0123456789abcdef0123456789abcdef";
    const BEARER_TOKEN: &str = "eyJExample.DummyPayload.NotASignature";

    const SEARCH_JSON: &str = r#"{
        "page": 1,
        "total_results": 2,
        "total_pages": 1,
        "results": [
            {
                "adult": false,
                "id": 438631,
                "title": "沙丘",
                "original_title": "Dune",
                "overview": "A & B <x> 的沙漠故事",
                "release_date": "2021-10-22",
                "poster_path": "/poster-dune.jpg",
                "backdrop_path": "/backdrop-dune.jpg",
                "vote_average": 7.8,
                "vote_count": 12000,
                "original_language": "en"
            },
            {
                "adult": false,
                "id": 0,
                "title": "无 id 的条目必须跳过",
                "original_title": "skip",
                "release_date": "2020-01-01"
            },
            {
                "adult": true,
                "id": 2,
                "title": "",
                "original_title": "Original Only",
                "overview": "   ",
                "release_date": "",
                "poster_path": "https://evil.test/poster.jpg",
                "vote_average": 0.0,
                "vote_count": 0,
                "original_language": ""
            }
        ]
    }"#;

    const MOVIE_JSON: &str = r#"{
        "id": 438631,
        "title": "沙丘",
        "original_title": "Dune",
        "overview": "A & B <x> \"quote\" 'apos'",
        "release_date": "2021-10-22",
        "poster_path": "/poster-dune.jpg",
        "backdrop_path": "/backdrop-dune.jpg",
        "vote_average": 7.8,
        "vote_count": 12000,
        "original_language": "en",
        "imdb_id": "tt1160419",
        "adult": false,
        "runtime": 155,
        "tagline": "Beyond fear, destiny awaits.",
        "status": "Released",
        "homepage": "https://www.dunemovie.com/",
        "genres": [{"id": 878, "name": "科幻"}, {"id": 12, "name": "冒险"}],
        "production_companies": [{"id": 1, "name": "Legendary Pictures"}, {"id": 2, "name": "Villeneuve Films"}],
        "production_countries": [{"iso_3166_1": "US", "name": "United States of America"}],
        "spoken_languages": [{"english_name": "English", "iso_639_1": "en", "name": "English"}],
        "credits": {
            "cast": [
                {"name": "Rebecca Ferguson", "character": "Lady Jessica", "order": 1},
                {"name": "Timothée Chalamet", "character": "Paul Atreides", "order": 0}
            ],
            "crew": [
                {"name": "Denis Villeneuve", "job": "Director"},
                {"name": "Jon Spaihts", "job": "Screenplay"},
                {"name": "Denis Villeneuve", "job": "Writer"},
                {"name": "Eric Roth", "job": "Screenplay"},
                {"name": "Hans Zimmer", "job": "Original Music Composer"}
            ]
        }
    }"#;

    // ── TV fixtures ─────────────────────────────────────────────────────

    const TV_DETAILS_JSON: &str = r#"{
        "id": 1399,
        "name": "权力的游戏",
        "original_name": "Game of Thrones",
        "first_air_date": "2011-04-17",
        "seasons": [
            {"season_number": 2, "name": "第 2 季", "episode_count": 10, "air_date": "2012-04-01"},
            {"season_number": 0, "name": "特别篇", "episode_count": 2, "air_date": null},
            {"season_number": 1, "name": "第 1 季", "episode_count": 10, "air_date": "2011-04-17"}
        ]
    }"#;

    const TV_SEASON_JSON: &str = r#"{
        "season_number": 1,
        "name": "第 1 季",
        "episodes": [
            {"episode_number": 2, "name": "第二集", "air_date": "2011-04-24", "runtime": 55, "overview": "第二集简介"},
            {"episode_number": 1, "season_number": 1, "name": "第一集", "air_date": "2011-04-17", "runtime": 60, "overview": "   "}
        ]
    }"#;

    /// 构造 TV 搜索 JSON（用于验证最多返回 15 条）。
    fn tv_search_json(count: u32) -> String {
        let results: Vec<serde_json::Value> = (0..count)
            .map(|index| {
                serde_json::json!({
                    "id": 100 + index,
                    "name": format!("剧集 {index}"),
                    "original_name": format!("Show {index}"),
                    "first_air_date": "2020-05-01",
                    "overview": " 简介 ",
                    "vote_average": 8.1,
                    "vote_count": 100
                })
            })
            .collect();
        serde_json::json!({
            "page": 1,
            "total_results": count,
            "results": results
        })
        .to_string()
    }

    // ── fixture 工具 ────────────────────────────────────────────────────

    fn client_for(mock: &Arc<MockTransport>) -> TmdbClient {
        client_with_clock(mock, TestClock::new())
    }

    fn client_with_clock(mock: &Arc<MockTransport>, clock: Arc<TestClock>) -> TmdbClient {
        TmdbClient::with_parts(
            mock.clone(),
            TMDB_USER_AGENT,
            TMDB_SEARCH_CACHE_TTL,
            TMDB_MOVIE_CACHE_TTL,
            clock,
            Duration::ZERO,
            Duration::ZERO,
        )
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
        ];
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0; 8]);
        bytes
    }

    fn temp_dir(tag: &str) -> PathBuf {
        // 单测临时目录放在 `<crate>/target/test-tmp`（工作区内）而不是 `%TEMP%`：
        // 部分受限执行环境（沙箱/AppContainer）会拒绝测试进程写系统临时目录，
        // 表现为 `create_dir_all` 的 PermissionDenied。进程内递增序号保证并行唯一。
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("tmdb-{tag}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&path).expect("创建临时目录");
        path
    }

    fn sample_movie() -> TmdbMovieDto {
        parse_movie_response(MOVIE_JSON.as_bytes()).expect("解析电影详情")
    }

    // ── 解析 ────────────────────────────────────────────────────────────

    #[test]
    fn parse_search_response_maps_fields_and_skips_invalid_items() {
        let page = parse_search_response(SEARCH_JSON.as_bytes()).expect("解析搜索响应");
        assert_eq!(page.total, 2);
        assert_eq!(page.items.len(), 2, "id=0 的条目必须跳过");
        let first = &page.items[0];
        assert_eq!(first.id, 438631);
        assert_eq!(first.title, "沙丘");
        assert_eq!(first.original_title, "Dune");
        assert_eq!(first.release_date.as_deref(), Some("2021-10-22"));
        assert_eq!(first.year, Some(2021));
        assert_eq!(first.score, Some(7.8));
        assert_eq!(first.poster_path.as_deref(), Some("/poster-dune.jpg"));
        assert_eq!(
            first.poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w342/poster-dune.jpg")
        );
        assert_eq!(first.tmdb_url, "https://www.themoviedb.org/movie/438631");
        assert_eq!(page.items[1].title, "Original Only", "空标题回退原名");
        assert_eq!(page.items[1].release_date, None);
        assert_eq!(page.items[1].score, None, "0 票不伪造 0 分");
        assert_eq!(page.items[1].poster_path, None, "非相对路径的海报必须拒绝");
        assert!(page.items[1].adult);
    }

    #[test]
    fn parse_movie_response_collects_credits_genres_and_runtime() {
        let movie = sample_movie();
        assert_eq!(movie.id, 438631);
        assert_eq!(movie.title, "沙丘");
        assert_eq!(movie.original_title, "Dune");
        assert_eq!(movie.year, Some(2021));
        assert_eq!(movie.runtime_minutes, Some(155));
        assert_eq!(movie.genres, vec!["科幻", "冒险"]);
        assert_eq!(movie.directors, vec!["Denis Villeneuve"]);
        assert_eq!(
            movie.writers,
            vec!["Jon Spaihts", "Denis Villeneuve", "Eric Roth"],
            "编剧去重且保留顺序（Denis Villeneuve 同时是 Writer）"
        );
        assert_eq!(movie.actors.len(), 2);
        assert_eq!(movie.actors[0].name, "Timothée Chalamet", "按 order 排序");
        assert_eq!(movie.actors[0].character.as_deref(), Some("Paul Atreides"));
        assert_eq!(movie.actors[1].name, "Rebecca Ferguson");
        assert_eq!(
            movie.studios,
            vec!["Legendary Pictures", "Villeneuve Films"]
        );
        assert_eq!(movie.countries, vec!["United States of America"]);
        assert_eq!(movie.spoken_languages, vec!["English"]);
        assert_eq!(movie.imdb_id.as_deref(), Some("tt1160419"));
        assert_eq!(
            movie.poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/poster-dune.jpg")
        );
        assert_eq!(
            movie.backdrop_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w780/backdrop-dune.jpg")
        );
        assert_eq!(
            movie.tagline.as_deref(),
            Some("Beyond fear, destiny awaits.")
        );
        assert_eq!(movie.tmdb_url, "https://www.themoviedb.org/movie/438631");
    }

    #[test]
    fn parse_movie_response_rejects_missing_id_and_broken_json() {
        assert!(parse_movie_response(b"{}").is_err());
        assert!(parse_movie_response(b"not json").is_err());
        assert!(parse_search_response(b"not json").is_err());
    }

    // ── 语言 / 密钥 / URL ───────────────────────────────────────────────

    #[test]
    fn normalize_language_accepts_common_codes_and_rejects_garbage() {
        assert_eq!(normalize_language(None).as_deref(), Some("zh-CN"));
        assert_eq!(normalize_language(Some("")).as_deref(), Some("zh-CN"));
        assert_eq!(normalize_language(Some("zh-cn")).as_deref(), Some("zh-CN"));
        assert_eq!(normalize_language(Some("ja")).as_deref(), Some("ja"));
        assert_eq!(normalize_language(Some("en-us")).as_deref(), Some("en-US"));
        assert_eq!(normalize_language(Some("zh-Hant-TW")), None);
        assert_eq!(normalize_language(Some("zh1")), None);
        assert_eq!(normalize_language(Some("中")), None);
        assert_eq!(normalize_language(Some("zh-")), None);
    }

    #[test]
    fn api_key_and_year_validation() {
        assert!(normalize_api_key(API_KEY).is_some());
        assert!(normalize_api_key("  ").is_none());
        assert!(normalize_api_key("short").is_none());
        assert!(normalize_api_key("has space in key").is_none());
        assert!(is_bearer_token(BEARER_TOKEN));
        assert!(!is_bearer_token(API_KEY));
        assert_eq!(validate_year(None).unwrap(), None);
        assert_eq!(validate_year(Some(2021)).unwrap(), Some(2021));
        assert_eq!(
            validate_year(Some(0)).unwrap_err().code,
            TMDB_INVALID_YEAR_CODE
        );
        assert_eq!(
            validate_year(Some(3000)).unwrap_err().code,
            TMDB_INVALID_YEAR_CODE
        );
    }

    #[test]
    fn redact_secret_replaces_plain_and_encoded_key() {
        let text = format!("GET https://api.themoviedb.org/3/search/movie?api_key={API_KEY} 失败");
        let redacted = redact_secret(&text, API_KEY);
        assert!(!redacted.contains(API_KEY));
        assert!(redacted.contains("<redacted>"));
        assert_eq!(redact_secret("nothing", ""), "nothing");
    }

    #[test]
    fn search_url_encodes_query_and_never_contains_key() {
        let url = search_url("沙丘 Dune", Some(2021), "zh-CN");
        assert!(url.starts_with("https://api.themoviedb.org/3/search/movie?"));
        assert!(url.contains("query=%E6%B2%99%E4%B8%98%20Dune"), "{url}");
        assert!(url.contains("language=zh-CN"));
        assert!(url.contains("include_adult=false"));
        assert!(url.contains("&year=2021"));
        assert!(!url.contains("api_key"));
        assert!(!search_url("x", None, "ja").contains("year="));
    }

    #[test]
    fn authorized_url_uses_query_for_v3_and_bearer_for_v4() {
        let base = search_url("dune", None, "zh-CN");
        let v3 = authorized_url(&base, API_KEY);
        assert!(v3.ends_with(&format!("&api_key={API_KEY}")));
        let v4 = authorized_url(&base, BEARER_TOKEN);
        assert_eq!(v4, base, "v4 密钥不得出现在 URL 中");
    }

    #[test]
    fn image_url_rejects_untrusted_paths() {
        assert_eq!(
            image_url("/abc.jpg", "w500").as_deref(),
            Some("https://image.tmdb.org/t/p/w500/abc.jpg")
        );
        assert!(image_url("https://evil.test/abc.jpg", "w500").is_none());
        assert!(image_url("/a/../b.jpg", "w500").is_none());
        assert!(image_url("/abc.jpg", "huge").is_none());
        assert!(image_url("/a b.jpg", "w500").is_none());
        assert!(normalize_image_path("").is_none());
    }

    // ── 客户端：搜索 ────────────────────────────────────────────────────

    #[test]
    fn search_with_v3_key_sends_api_key_query_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        let client = client_for(&mock);
        let outcome = client
            .search_with("沙丘", Some(2021), "zh-CN", API_KEY, &HttpGate::never())
            .expect("搜索成功");
        assert_eq!(outcome.total, 2);
        assert_eq!(outcome.items.len(), 2);
        assert_eq!(outcome.items[0].title, "沙丘");
        assert!(!outcome.from_cache);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].url.contains(&format!("api_key={API_KEY}")));
        assert!(requests[0].url.contains("year=2021"));
        assert_eq!(requests[0].method, "GET");
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, value)| name == "User-Agent" && !value.is_empty())
        );
        assert!(
            !requests[0]
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("Authorization")),
            "v3 密钥不走 Authorization"
        );
        // 进程内缓存：第二次不重复请求。
        let cached = client
            .search_with("沙丘", Some(2021), "zh-CN", API_KEY, &HttpGate::never())
            .expect("缓存搜索");
        assert!(cached.from_cache);
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn search_with_v4_token_sends_bearer_header_and_no_key_in_url() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        let client = client_for(&mock);
        client
            .search_with("dune", None, "en-US", BEARER_TOKEN, &HttpGate::never())
            .expect("搜索成功");
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].url.contains("api_key"));
        assert!(requests[0].url.contains("language=en-US"));
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("Authorization")
                    && value == &format!("Bearer {BEARER_TOKEN}"))
        );
    }

    #[test]
    fn search_network_failure_redacts_api_key_in_error() {
        let mock = Arc::new(MockTransport::new());
        mock.push_error(format!(
            "GET https://api.themoviedb.org/3/search/movie?api_key={API_KEY} 连接失败"
        ));
        let client = client_for(&mock);
        let error = client
            .search_with("dune", None, "zh-CN", API_KEY, &HttpGate::never())
            .expect_err("网络失败");
        assert_eq!(error.code, TMDB_NETWORK_FAILURE_CODE);
        assert!(error.retryable);
        assert!(!error.message.contains(API_KEY), "{}", error.message);
        // 错误消息只用 host/状态码/尝试次数等非敏感信息，不拼接底层 URL。
        assert!(
            error.message.contains("api.themoviedb.org"),
            "{}",
            error.message
        );
        assert!(!error.message.contains("api_key"), "{}", error.message);
    }

    #[test]
    fn search_auth_failure_is_clear_and_never_contains_key() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(401);
        let client = client_for(&mock);
        let error = client
            .search_with("dune", None, "zh-CN", API_KEY, &HttpGate::never())
            .expect_err("401");
        assert_eq!(error.code, TMDB_AUTH_FAILED_CODE);
        assert!(!error.retryable);
        assert!(error.message.contains("API Key/Token"), "{}", error.message);
        assert!(!error.message.contains(API_KEY));
    }

    #[test]
    fn search_and_movie_reject_invalid_input_without_request() {
        let mock = Arc::new(MockTransport::new());
        let client = client_for(&mock);
        assert_eq!(
            client
                .search_with("   ", None, "zh-CN", API_KEY, &HttpGate::never())
                .expect_err("空关键词")
                .code,
            TMDB_INVALID_KEYWORD_CODE
        );
        assert_eq!(
            client
                .search_with("dune", Some(3000), "zh-CN", API_KEY, &HttpGate::never())
                .expect_err("非法年份")
                .code,
            TMDB_INVALID_YEAR_CODE
        );
        assert_eq!(
            client
                .search_with("dune", None, "zh-Hant-TW", API_KEY, &HttpGate::never())
                .expect_err("非法语言")
                .code,
            TMDB_INVALID_LANGUAGE_CODE
        );
        assert_eq!(
            client
                .movie_with(0, "zh-CN", API_KEY, &HttpGate::never())
                .expect_err("非法 id")
                .code,
            TMDB_INVALID_MOVIE_ID_CODE
        );
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn search_redirect_to_non_allowlisted_host_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            HttpResponse::new(
                200,
                Some("application/json"),
                SEARCH_JSON.as_bytes().to_vec(),
            )
            .with_final_url("https://evil.test/search"),
        );
        let client = client_for(&mock);
        let error = client
            .search_with("dune", None, "zh-CN", API_KEY, &HttpGate::never())
            .expect_err("跨域重定向必须拒绝");
        assert_eq!(error.code, TMDB_REDIRECT_REJECTED_CODE);
        assert!(!error.message.contains(API_KEY));
    }

    #[test]
    fn search_oversized_json_is_rejected_with_stable_code() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            HttpResponse::new(
                200,
                Some("application/json"),
                SEARCH_JSON.as_bytes().to_vec(),
            )
            .with_declared_content_length(Some(2 * 1024 * 1024)),
        );
        let client = client_for(&mock);
        let error = client
            .search_with("dune", None, "zh-CN", API_KEY, &HttpGate::never())
            .expect_err("JSON 超限");
        assert_eq!(error.code, TMDB_RESPONSE_TOO_LARGE_CODE);
    }

    // ── 客户端：详情 ────────────────────────────────────────────────────

    #[test]
    fn movie_with_parses_detail_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MOVIE_JSON);
        let client = client_for(&mock);
        let outcome = client
            .movie_with(438631, "zh-CN", API_KEY, &HttpGate::never())
            .expect("详情");
        assert_eq!(outcome.movie.title, "沙丘");
        assert_eq!(outcome.movie.runtime_minutes, Some(155));
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].url.contains("/3/movie/438631"));
        assert!(requests[0].url.contains("append_to_response=credits"));
        let cached = client
            .movie_with(438631, "zh-CN", API_KEY, &HttpGate::never())
            .expect("缓存详情");
        assert!(cached.from_cache);
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn movie_404_maps_to_not_in_database() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let client = client_for(&mock);
        let error = client
            .movie_with(42, "zh-CN", API_KEY, &HttpGate::never())
            .expect_err("404");
        assert_eq!(error.code, TMDB_NOT_IN_DATABASE_CODE);
    }

    #[test]
    fn movie_network_failure_falls_back_to_expired_cache_with_warning() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = client_with_clock(&mock, clock.clone());
        mock.push_json(MOVIE_JSON);
        client
            .movie_with(438631, "zh-CN", API_KEY, &HttpGate::never())
            .expect("首次详情");
        clock.advance(TMDB_MOVIE_CACHE_TTL + Duration::from_secs(1));
        mock.push_error("断网");
        let outcome = client
            .movie_with(438631, "zh-CN", API_KEY, &HttpGate::never())
            .expect("过期缓存回退");
        assert!(outcome.from_cache);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("回退") && warning.contains("可能过期"))
        );
    }

    // ── 客户端：TV 搜索 / 详情 / 季 ─────────────────────────────────────

    #[test]
    fn tv_search_truncates_to_15_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(&tv_search_json(18));
        let client = client_for(&mock);
        let outcome = client
            .tv_search_with("权力的游戏", None, "zh-CN", API_KEY, &HttpGate::never())
            .expect("TV 搜索");
        assert_eq!(outcome.query, "权力的游戏");
        assert_eq!(outcome.language, "zh-CN");
        assert_eq!(outcome.total_results, 18);
        assert_eq!(outcome.items.len(), TMDB_TV_SEARCH_LIMIT);
        assert!(!outcome.from_cache);
        assert_eq!(outcome.source, TMDB_SOURCE);
        assert_eq!(outcome.attribution, TMDB_ATTRIBUTION);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("前 15 条")),
            "{:?}",
            outcome.warnings
        );
        let first = &outcome.items[0];
        assert_eq!(first.id, 100);
        assert_eq!(first.name, "剧集 0");
        assert_eq!(first.original_name.as_deref(), Some("Show 0"));
        assert_eq!(first.first_air_date.as_deref(), Some("2020-05-01"));
        assert_eq!(first.year, Some(2020));
        assert_eq!(first.overview.as_deref(), Some("简介"));
        assert_eq!(first.vote_average, Some(8.1));
        assert_eq!(first.url, "https://www.themoviedb.org/tv/100");
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].url.contains("/3/search/tv?query="));
        assert!(requests[0].url.contains("language=zh-CN"));
        assert!(requests[0].url.contains(&format!("api_key={API_KEY}")));
        assert!(!requests[0].url.contains("evil"));
        // 缓存：第二次不发请求。
        let cached = client
            .tv_search_with("权力的游戏", None, "zh-CN", API_KEY, &HttpGate::never())
            .expect("缓存搜索");
        assert!(cached.from_cache);
        assert_eq!(cached.items, outcome.items);
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn tv_search_uses_year_filter_and_rejects_invalid_input_without_request() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(&tv_search_json(1));
        let client = client_for(&mock);
        let outcome = client
            .tv_search_with("show", Some(2020), "en-US", API_KEY, &HttpGate::never())
            .expect("年份过滤");
        assert_eq!(outcome.items.len(), 1);
        let url = &mock.requests()[0].url;
        assert!(url.contains("first_air_date_year=2020"), "{url}");
        assert!(url.contains("language=en-US"), "{url}");

        // 非法输入不得发请求。
        let validating = Arc::new(MockTransport::new());
        let client = client_for(&validating);
        assert_eq!(
            client
                .tv_search_with("   ", None, "zh-CN", API_KEY, &HttpGate::never())
                .expect_err("空关键词")
                .code,
            TMDB_INVALID_KEYWORD_CODE
        );
        assert_eq!(
            client
                .tv_search_with("show", Some(3000), "zh-CN", API_KEY, &HttpGate::never())
                .expect_err("非法年份")
                .code,
            TMDB_INVALID_YEAR_CODE
        );
        assert_eq!(
            client
                .tv_details_with(0, "zh-CN", API_KEY, &HttpGate::never())
                .expect_err("非法剧集 id")
                .code,
            TMDB_INVALID_TV_ID_CODE
        );
        assert_eq!(
            client
                .tv_season_with(0, 1, "zh-CN", API_KEY, &HttpGate::never())
                .expect_err("非法剧集 id")
                .code,
            TMDB_INVALID_TV_ID_CODE
        );
        assert_eq!(
            client
                .tv_season_with(
                    1399,
                    TMDB_TV_SEASON_MAX + 1,
                    "zh-CN",
                    API_KEY,
                    &HttpGate::never()
                )
                .expect_err("非法季号")
                .code,
            TMDB_INVALID_SEASON_CODE
        );
        assert_eq!(
            client
                .tv_details_with(1399, "zh-Hant-TW", API_KEY, &HttpGate::never())
                .expect_err("非法语言")
                .code,
            TMDB_INVALID_LANGUAGE_CODE
        );
        assert_eq!(validating.request_count(), 0);
    }

    #[test]
    fn tv_details_parses_seasons_with_specials_last_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(TV_DETAILS_JSON);
        let client = client_for(&mock);
        let details = client
            .tv_details_with(1399, "zh-CN", API_KEY, &HttpGate::never())
            .expect("TV 详情");
        assert_eq!(details.id, 1399);
        assert_eq!(details.name, "权力的游戏");
        assert_eq!(details.original_name.as_deref(), Some("Game of Thrones"));
        assert_eq!(details.first_air_date.as_deref(), Some("2011-04-17"));
        assert_eq!(details.url, "https://www.themoviedb.org/tv/1399");
        assert_eq!(
            details
                .seasons
                .iter()
                .map(|season| season.season_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 0],
            "特别篇（0）排最后，常规季按季号升序"
        );
        assert_eq!(details.seasons[0].name, "第 1 季");
        assert_eq!(details.seasons[0].episode_count, 10);
        assert_eq!(
            details.seasons[0].air_date.as_deref(),
            Some("2011-04-17")
        );
        assert_eq!(details.seasons[2].air_date, None);
        assert!(!details.from_cache);
        assert!(mock.requests()[0].url.contains("/3/tv/1399?"));
        assert!(mock.requests()[0].url.contains("language=zh-CN"));
        let cached = client
            .tv_details_with(1399, "zh-CN", API_KEY, &HttpGate::never())
            .expect("缓存详情");
        assert!(cached.from_cache);
        assert_eq!(cached.seasons, details.seasons);
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn tv_season_parses_episodes_sorted_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(TV_SEASON_JSON);
        let client = client_for(&mock);
        let season = client
            .tv_season_with(1399, 1, "zh-CN", API_KEY, &HttpGate::never())
            .expect("TV 季详情");
        assert_eq!(season.tv_id, 1399);
        assert_eq!(season.season_number, 1);
        assert_eq!(season.name, "第 1 季");
        assert_eq!(season.episodes.len(), 2);
        assert_eq!(season.episodes[0].episode_number, 1);
        assert_eq!(season.episodes[0].season_number, 1);
        assert_eq!(season.episodes[0].name, "第一集");
        assert_eq!(season.episodes[0].runtime_minutes, Some(60));
        assert_eq!(
            season.episodes[0].overview, None,
            "空白简介必须归一为 null"
        );
        assert_eq!(season.episodes[1].episode_number, 2);
        assert_eq!(
            season.episodes[1].season_number, 1,
            "缺 season_number 的集回填请求季号"
        );
        assert_eq!(season.episodes[1].runtime_minutes, Some(55));
        assert_eq!(season.episodes[1].overview.as_deref(), Some("第二集简介"));
        assert!(!season.from_cache);
        assert!(mock.requests()[0].url.contains("/3/tv/1399/season/1?"));
        let cached = client
            .tv_season_with(1399, 1, "zh-CN", API_KEY, &HttpGate::never())
            .expect("缓存季详情");
        assert!(cached.from_cache);
        assert_eq!(cached.episodes, season.episodes);
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn tv_network_failure_redacts_api_key_in_error() {
        let mock = Arc::new(MockTransport::new());
        mock.push_error(format!(
            "GET https://api.themoviedb.org/3/tv/1399?api_key={API_KEY} 连接失败"
        ));
        let client = client_for(&mock);
        let error = client
            .tv_details_with(1399, "zh-CN", API_KEY, &HttpGate::never())
            .expect_err("网络失败");
        assert_eq!(error.code, TMDB_NETWORK_FAILURE_CODE);
        assert!(error.retryable);
        assert!(!error.message.contains(API_KEY), "{}", error.message);
        assert!(
            error.message.contains("api.themoviedb.org"),
            "{}",
            error.message
        );
        assert!(!error.message.contains("api_key"), "{}", error.message);
    }

    #[test]
    fn tv_details_network_failure_falls_back_to_expired_cache_with_warning() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = client_with_clock(&mock, clock.clone());
        mock.push_json(TV_DETAILS_JSON);
        client
            .tv_details_with(1399, "zh-CN", API_KEY, &HttpGate::never())
            .expect("首次详情");
        clock.advance(TMDB_MOVIE_CACHE_TTL + Duration::from_secs(1));
        mock.push_error("断网");
        let details = client
            .tv_details_with(1399, "zh-CN", API_KEY, &HttpGate::never())
            .expect("过期缓存回退");
        assert!(details.from_cache);
        assert!(
            details
                .warnings
                .iter()
                .any(|warning| warning.contains("回退") && warning.contains("可能过期")),
            "{:?}",
            details.warnings
        );
    }

    #[test]
    fn tv_404_maps_to_not_in_database() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let client = client_for(&mock);
        let error = client
            .tv_details_with(42, "zh-CN", API_KEY, &HttpGate::never())
            .expect_err("404");
        assert_eq!(error.code, TMDB_NOT_IN_DATABASE_CODE);
        assert!(error.message.contains("剧集/季"), "{}", error.message);
    }

    // ── 客户端：海报 ────────────────────────────────────────────────────

    #[test]
    fn cover_download_is_bounded_validated_and_cached() {
        let mock = Arc::new(MockTransport::new());
        let png = png_bytes(342, 513);
        mock.push_response(HttpResponse::new(200, Some("image/png"), png.clone()));
        let client = client_for(&mock);
        let cover = client
            .fetch_cover_with(
                "/poster-dune.jpg",
                TmdbPosterSize::Thumb,
                &HttpGate::never(),
            )
            .expect("下载海报");
        assert_eq!(cover.mime, "image/png");
        assert_eq!(cover.width, Some(342));
        assert_eq!(cover.height, Some(513));
        assert_eq!(cover.bytes, png);
        assert_eq!(
            cover.source_url,
            "https://image.tmdb.org/t/p/w342/poster-dune.jpg"
        );
        assert_eq!(mock.request_count(), 1);
        let requests = mock.requests();
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, value)| name == "Accept" && value.contains("image/"))
        );
        let second = client
            .fetch_cover_with(
                "/poster-dune.jpg",
                TmdbPosterSize::Thumb,
                &HttpGate::never(),
            )
            .expect("缓存海报");
        assert_eq!(second.bytes, cover.bytes);
        assert_eq!(mock.request_count(), 1, "同一 URL 不重复下载");
    }

    #[test]
    fn cover_rejects_html_wrong_content_type_and_oversize() {
        // HTML 错误页 → 非法图片（Thumb 有 w342/w185 两个候选，两个都返回 HTML）。
        let mock = Arc::new(MockTransport::new());
        for _ in 0..2 {
            mock.push_response(HttpResponse::new(
                200,
                Some("text/html"),
                b"<!doctype html><html>oops</html>".to_vec(),
            ));
        }
        let client = client_for(&mock);
        assert_eq!(
            client
                .fetch_cover_with("/p.jpg", TmdbPosterSize::Thumb, &HttpGate::never())
                .expect_err("HTML")
                .code,
            TMDB_COVER_INVALID_IMAGE_CODE
        );
        // 非图片 Content-Type → 拒绝（两个候选尺寸都返回同样的错误响应）。
        let mock = Arc::new(MockTransport::new());
        for _ in 0..2 {
            mock.push_response(HttpResponse::new(
                200,
                Some("application/octet-stream"),
                png_bytes(10, 10),
            ));
        }
        let client = client_for(&mock);
        assert_eq!(
            client
                .fetch_cover_with("/p.jpg", TmdbPosterSize::Thumb, &HttpGate::never())
                .expect_err("错误 Content-Type")
                .code,
            TMDB_COVER_INVALID_IMAGE_CODE
        );
        // 声明超限 → 拒绝（不读取 body；两个候选尺寸都超限）。
        let mock = Arc::new(MockTransport::new());
        for _ in 0..2 {
            mock.push_response(
                HttpResponse::new(200, Some("image/png"), png_bytes(10, 10))
                    .with_declared_content_length(Some(TMDB_THUMB_MAX_BYTES as u64 + 1)),
            );
        }
        let client = client_for(&mock);
        assert_eq!(
            client
                .fetch_cover_with("/p.jpg", TmdbPosterSize::Thumb, &HttpGate::never())
                .expect_err("超限")
                .code,
            TMDB_COVER_TOO_LARGE_CODE
        );
        // 非白名单图片 URL → 拒绝且不发请求。
        let mock = Arc::new(MockTransport::new());
        let client = client_for(&mock);
        assert_eq!(
            client
                .fetch_cover_with(
                    "https://evil.test/p.jpg",
                    TmdbPosterSize::Thumb,
                    &HttpGate::never()
                )
                .expect_err("非法路径")
                .code,
            TMDB_COVER_NOT_FOUND_CODE
        );
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn cover_falls_back_to_smaller_size_when_large_is_too_big() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            HttpResponse::new(200, Some("image/png"), png_bytes(1, 1))
                .with_declared_content_length(Some(TMDB_THUMB_MAX_BYTES as u64 + 1)),
        );
        mock.push_response(HttpResponse::new(
            200,
            Some("image/png"),
            png_bytes(185, 278),
        ));
        let client = client_for(&mock);
        let cover = client
            .fetch_cover_with("/p.jpg", TmdbPosterSize::Thumb, &HttpGate::never())
            .expect("回退较小尺寸");
        assert!(cover.source_url.ends_with("/w185/p.jpg"));
        assert!(cover.note.is_some());
        assert_eq!(cover.width, Some(185));
        assert_eq!(mock.request_count(), 2);
    }

    // ── NFO ─────────────────────────────────────────────────────────────

    #[test]
    fn build_nfo_xml_escapes_and_maps_kodi_fields() {
        let movie = sample_movie();
        let xml = build_nfo_xml(&movie);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\""));
        assert!(xml.contains("<movie>"));
        assert!(xml.contains("<title>沙丘</title>"));
        assert!(xml.contains("<originaltitle>Dune</originaltitle>"));
        assert!(xml.contains("<year>2021</year>"));
        assert!(xml.contains("<premiered>2021-10-22</premiered>"));
        assert!(xml.contains("<runtime>155</runtime>"));
        assert!(xml.contains("<rating>7.8</rating>"));
        assert!(xml.contains("<votes>12000</votes>"));
        assert!(xml.contains("A &amp; B &lt;x&gt; &quot;quote&quot; &apos;apos&apos;"));
        assert!(xml.contains("<uniqueid type=\"tmdb\" default=\"true\">438631</uniqueid>"));
        assert!(xml.contains("<uniqueid type=\"imdb\">tt1160419</uniqueid>"));
        assert!(xml.contains("<genre>科幻</genre>"));
        assert!(xml.contains("<studio>Legendary Pictures</studio>"));
        assert!(xml.contains("<director>Denis Villeneuve</director>"));
        assert!(xml.contains("<credits>Jon Spaihts</credits>"));
        assert!(xml.contains("<name>Timothée Chalamet</name>"));
        assert!(xml.contains("<role>Paul Atreides</role>"));
        assert!(xml.contains("<country>United States of America</country>"));
        assert!(xml.contains("<language>English</language>"));
        assert!(xml.contains("<source>TMDB</source>"));
        assert!(xml.contains("<website>https://www.dunemovie.com/</website>"));
        assert!(!xml.contains('\u{1}'));
    }

    #[test]
    fn build_nfo_xml_sanitizes_control_chars() {
        let mut movie = sample_movie();
        movie.title = "Bad\u{1}Title".to_owned();
        let xml = build_nfo_xml(&movie);
        assert!(!xml.contains('\u{1}'));
        assert!(xml.contains("<title>Bad Title</title>"));
    }

    // ── 应用目标 / 写盘 ─────────────────────────────────────────────────

    #[test]
    fn resolve_apply_target_derives_kodi_file_names() {
        let dir = temp_dir("target");
        let canonical = std::fs::canonicalize(&dir).expect("canonical");
        let media_path = dir.join("Movie.mkv");
        let target = resolve_apply_target(media_path.to_string_lossy().as_ref()).expect("文件目标");
        assert_eq!(target.dir(), canonical.as_path());
        assert_eq!(target.nfo_path(), canonical.join("Movie.nfo"));
        assert_eq!(target.poster_path(), canonical.join("Movie-poster.jpg"));

        let dir_target = resolve_apply_target(dir.to_string_lossy().as_ref()).expect("目录目标");
        assert_eq!(dir_target.dir(), canonical.as_path());
        assert_eq!(dir_target.nfo_path(), canonical.join("movie.nfo"));
        assert_eq!(dir_target.poster_path(), canonical.join("poster.jpg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_apply_target_rejects_relative_empty_and_missing_parent() {
        assert_eq!(
            resolve_apply_target("Rips/Movie.mkv").unwrap_err().code,
            TMDB_INVALID_OUTPUT_PATH_CODE
        );
        assert_eq!(
            resolve_apply_target("   ").unwrap_err().code,
            TMDB_INVALID_OUTPUT_PATH_CODE
        );
        assert_eq!(
            resolve_apply_target("Z:\\definitely-not-exists-136\\Movie.mkv")
                .unwrap_err()
                .code,
            TMDB_INVALID_OUTPUT_PATH_CODE
        );
        assert_eq!(
            resolve_apply_target("no-extension").unwrap_err().code,
            TMDB_INVALID_OUTPUT_PATH_CODE
        );
    }

    #[test]
    fn write_media_sidecar_writes_nfo_and_poster_then_overwrites() {
        let dir = temp_dir("write");
        let canonical = std::fs::canonicalize(&dir).expect("canonical");
        let target =
            resolve_apply_target(dir.join("Movie.mkv").to_string_lossy().as_ref()).expect("目标");
        let movie = sample_movie();
        let png = png_bytes(600, 900);
        let cover = TmdbCoverBytes {
            source_url: "https://image.tmdb.org/t/p/original/poster-dune.jpg".to_owned(),
            bytes: png.clone(),
            mime: "image/png",
            width: Some(600),
            height: Some(900),
            note: None,
        };
        let report = write_media_sidecar(&target, &movie, Some(&cover)).expect("写 sidecar");
        assert_eq!(report.nfo_path, canonical.join("Movie.nfo"));
        assert_eq!(report.poster_path, Some(canonical.join("Movie-poster.jpg")));
        assert_eq!(report.written.len(), 2);
        assert!(report.overwritten.is_empty());
        assert!(
            std::fs::read(&report.nfo_path)
                .unwrap()
                .starts_with(b"<?xml")
        );
        assert_eq!(
            std::fs::read(canonical.join("Movie-poster.jpg")).unwrap(),
            png
        );
        // 目录里不能留下临时文件（原子写）。
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "不应留下临时文件：{names:?}");

        // 再次应用：覆盖同名文件并在 overwritten 中列出（不静默）。
        let report = write_media_sidecar(&target, &movie, Some(&cover)).expect("覆盖 sidecar");
        assert_eq!(report.overwritten.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_media_sidecar_without_poster_writes_nfo_only_with_warning() {
        let dir = temp_dir("write-nfo");
        let canonical = std::fs::canonicalize(&dir).expect("canonical");
        let target = resolve_apply_target(dir.to_string_lossy().as_ref()).expect("目录目标");
        let report = write_media_sidecar(&target, &sample_movie(), None).expect("写 NFO");
        assert_eq!(report.nfo_path, canonical.join("movie.nfo"));
        assert_eq!(report.poster_path, None);
        assert!(!dir.join("poster.jpg").exists());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("poster"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 本机设置 ────────────────────────────────────────────────────────

    #[test]
    fn settings_defaults_to_zh_cn_and_reports_path() {
        let root = temp_dir("settings-default");
        let env = ProbeEnv::for_test(&root);
        let dto = settings_dto_for_env(&env);
        assert!(!dto.api_key_configured);
        assert_eq!(dto.language, "zh-CN");
        assert!(dto.settings_path.ends_with("tmdb-settings.json"));
        assert!(dto.attribution.contains("TMDB"));
        assert!(!dto.settings_path.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_update_language_persists_and_clear_key_is_noop_without_key() {
        let root = temp_dir("settings-language");
        let env = ProbeEnv::for_test(&root);
        let (dto, _) = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                language: Some("ja".to_owned()),
                ..Default::default()
            },
        )
        .expect("保存语言");
        assert_eq!(dto.language, "ja");
        assert!(!dto.api_key_configured);
        let (loaded, _, warning) = load_for_env(&env);
        assert_eq!(loaded.language, "ja");
        assert_eq!(warning, None);
        // 清除密钥（当前无密钥）不报错。
        let (dto, _) = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                clear_api_key: true,
                ..Default::default()
            },
        )
        .expect("清除密钥");
        assert!(!dto.api_key_configured);
        assert_eq!(dto.language, "ja");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_rejects_invalid_language_and_key() {
        let root = temp_dir("settings-invalid");
        let env = ProbeEnv::for_test(&root);
        let error = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                language: Some("zh-Hant-TW".to_owned()),
                ..Default::default()
            },
        )
        .expect_err("非法语言");
        assert!(error.contains(TMDB_INVALID_LANGUAGE_CODE), "{error}");
        let error = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                api_key: Some("short".to_owned()),
                ..Default::default()
            },
        )
        .expect_err("非法密钥");
        assert!(error.contains(TMDB_INVALID_API_KEY_CODE), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_corrupt_file_warns_and_falls_back_to_defaults() {
        let root = temp_dir("settings-corrupt");
        let env = ProbeEnv::for_test(&root);
        let path = settings_path(&env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{bad json").unwrap();
        let (loaded, _, warning) = load_for_env(&env);
        assert_eq!(loaded.language, "zh-CN");
        assert!(!loaded.api_key_configured);
        assert!(warning.unwrap().contains(TMDB_SETTINGS_INVALID_CODE));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_unsupported_schema_is_rejected() {
        let root = temp_dir("settings-schema");
        let env = ProbeEnv::for_test(&root);
        let path = settings_path(&env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, br#"{"schema": 99, "language": "zh-CN"}"#).unwrap();
        let error = load_settings(&path).expect_err("未知 schema");
        assert!(error.contains("schema=99"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn settings_saves_key_with_dpapi_and_never_writes_plaintext() {
        let root = temp_dir("settings-key");
        let env = ProbeEnv::for_test(&root);
        let (dto, path) = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                api_key: Some(API_KEY.to_owned()),
                language: Some("en-US".to_owned()),
                ..Default::default()
            },
        )
        .expect("保存密钥");
        assert!(dto.api_key_configured);
        assert_eq!(dto.language, "en-US");
        // 明文绝不出现在设置文件中。
        let raw = std::fs::read_to_string(&path).expect("读设置文件");
        assert!(!raw.contains(API_KEY), "明文密钥不能落盘：{raw}");
        assert!(raw.contains("apiKeyEncrypted"));
        // 读取时 DPAPI 解密回内存，且 DTO 不回传明文。
        let (loaded, _, warning) = load_for_env(&env);
        assert_eq!(warning, None);
        assert_eq!(loaded.api_key.as_deref(), Some(API_KEY));
        assert!(loaded.api_key_configured);
        let dto = settings_dto_for_env(&env);
        assert!(dto.api_key_configured);
        assert!(!serde_json::to_string(&dto).unwrap().contains(API_KEY));
        // 明文密钥不进入 Debug 输出（日志泄漏防护）。
        assert!(!format!("{loaded:?}").contains(API_KEY));
        // 清除密钥。
        let (dto, path) = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                clear_api_key: true,
                ..Default::default()
            },
        )
        .expect("清除密钥");
        assert!(!dto.api_key_configured);
        let raw = std::fs::read_to_string(&path).expect("读设置文件");
        assert!(!raw.contains("apiKeyEncrypted"));
        let (loaded, _, _) = load_for_env(&env);
        assert_eq!(loaded.api_key, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn display_path_strips_windows_extended_prefix() {
        assert_eq!(
            display_path(Path::new(r"\\?\C:\Rips\Movie.nfo")),
            r"C:\Rips\Movie.nfo"
        );
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share\Movie.nfo")),
            r"\\server\share\Movie.nfo"
        );
        assert_eq!(
            display_path(Path::new(r"D:\Rips\Movie.nfo")),
            r"D:\Rips\Movie.nfo"
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_api_key_prefers_explicit_then_saved_and_errors_when_missing() {
        let root = temp_dir("settings-resolve");
        let env = ProbeEnv::for_test(&root);
        let error = resolve_api_key(&env, None).expect_err("未配置");
        assert_eq!(error.code, TMDB_API_KEY_MISSING_CODE);
        update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                api_key: Some(API_KEY.to_owned()),
                ..Default::default()
            },
        )
        .expect("保存密钥");
        let (key, warnings) = resolve_api_key(&env, None).expect("已配置");
        assert_eq!(key, API_KEY);
        assert!(warnings.is_empty());
        let explicit = "abcdefabcdefabcdefabcdefabcdefab";
        let (key, warnings) = resolve_api_key(&env, Some(explicit)).expect("显式密钥");
        assert_eq!(key, explicit);
        assert!(warnings.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Linux：`linux-0600:` + base64 存储、设置文件 `0600`、保存/加载/清除全链路。
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_settings_save_load_clear_roundtrip_with_0600() {
        use std::os::unix::fs::PermissionsExt;

        // 放进系统 `/tmp`（原生 POSIX tmpfs/ext4），避免仓库位于 WSL `/mnt/c`（drvfs 忽略
        // chmod 0600）时出现与产品逻辑无关的权限位假失败。
        static LINUX_COUNTER: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let unique = LINUX_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "blushift-tmdb-linux-0600-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("创建 Linux 临时目录");
        let env = ProbeEnv::for_test(&root);
        let (dto, path) = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                api_key: Some(API_KEY.to_owned()),
                language: Some("ja-JP".to_owned()),
                ..Default::default()
            },
        )
        .expect("Linux 应能保存密钥");
        assert!(dto.api_key_configured);

        let raw = std::fs::read_to_string(&path).expect("读设置文件");
        assert!(
            raw.contains("linux-0600:"),
            "Linux 密文必须带显式 linux-0600: 前缀：{raw}"
        );
        assert!(!raw.contains(API_KEY), "明文密钥不能落盘：{raw}");
        let mode = std::fs::metadata(&path)
            .expect("设置文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "Linux 设置文件必须 owner-only（0600）");

        let (loaded, _, warning) = load_for_env(&env);
        assert_eq!(warning, None);
        assert_eq!(loaded.api_key.as_deref(), Some(API_KEY));
        assert!(loaded.api_key_configured);
        assert_eq!(loaded.language, "ja-JP");
        // DTO/Debug 绝不回传明文。
        let dto = settings_dto_for_env(&env);
        assert!(dto.api_key_configured);
        assert!(!serde_json::to_string(&dto).unwrap().contains(API_KEY));
        assert!(!format!("{loaded:?}").contains(API_KEY));

        // 清除密钥：文件不再含密文字段，权限仍为 0600。
        let (dto, path) = update_settings_for_env(
            &env,
            &TmdbSettingsUpdateDto {
                clear_api_key: true,
                ..Default::default()
            },
        )
        .expect("清除密钥");
        assert!(!dto.api_key_configured);
        let raw = std::fs::read_to_string(&path).expect("读设置文件");
        assert!(!raw.contains("apiKeyEncrypted"), "{raw}");
        let mode = std::fs::metadata(&path)
            .expect("设置文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(load_for_env(&env).0.api_key, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Linux：直接验证 `linux-0600:` 编解码与「不回退 Windows DPAPI 旧密文」。
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_secret_codec_roundtrip_rejects_foreign_formats() {
        let token = "linux-secret-token-测试-123";
        let encrypted = dpapi::protect(token).expect("编码");
        assert!(encrypted.starts_with("linux-0600:"));
        assert!(!encrypted.contains(token));
        assert_eq!(dpapi::unprotect(&encrypted).expect("解码"), token);
        // Windows DPAPI base64（无前缀）必须明确拒绝，不能被当成新格式/明文。
        use base64::Engine as _;
        let dpapi_blob = base64::engine::general_purpose::STANDARD.encode(b"windows-dpapi-blob");
        assert!(dpapi::unprotect(&dpapi_blob).is_err());
        assert!(dpapi::unprotect("not-base64!!").is_err());
        assert!(dpapi::unprotect("").is_err());
    }
}
