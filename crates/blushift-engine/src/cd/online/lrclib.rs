//! LRCLIB 可选歌词源客户端（R107）——**默认关闭、仅个人本地归档使用**。
//!
//! ## 定位与法律边界
//!
//! - LRCLIB（<https://lrclib.net>）是社区维护的**公开歌词数据库**，API 无需 key；
//!   本模块只在用户显式开启 `lyricsEnabled` 后、由用户点击「获取歌词」时按
//!   **单曲**查询；查询结果只写入用户自己的抓轨产物（FLAC Vorbis comment /
//!   `.lrc` sidecar），不做镜像、不内置歌词库、不批量下载、不再分发。
//! - 歌词文本版权归原作者/权利人所有；用户须自行确认仅用于个人使用并遵守当地
//!   法律与 LRCLIB 服务条款（设置页/UI 有同样提示）。
//! - 本模块**不把歌词正文写入任何日志/诊断**：错误消息只包含状态码/原因，
//!   候选文本只经 IPC 返回给当前页面并在抓轨请求里回传。
//!
//! ## 协议（公开 API）
//!
//! - `GET /api/get?artist_name=&track_name=&album_name=&duration=`：精确查询；
//!   200 = 单条记录；404 = 未收录（确定性，不重试）。`album_name`/`duration`
//!   可选（duration 单位秒，LRCLIB 以 ±2 s 容差匹配）。
//! - `GET /api/search?track_name=&artist_name=&album_name=`：模糊搜索，200 =
//!   记录数组（可能为空）。
//! - 响应字段：`id`（数字，LRCLIB 记录 id）、`trackName` / `artistName` /
//!   `albumName` / `duration` / `instrumental` / `plainLyrics` / `syncedLyrics`。
//! - **显式 User-Agent**（[`LRCLIB_USER_AGENT`]）：LRCLIB 要求可识别客户端；
//!   串行限流 ≥1.1 s（保守，避免批量抓取打爆社区服务）；结果按 URL 缓存
//!   （默认 24 h），网络/服务器失败可回退过期缓存并明确标注。
//!
//! ## 复用 R88 基础设施
//!
//! - 有界重试：[`super::http::RetryPolicy::metadata`]（3 次、指数退避 + 抖动、
//!   取消/总时限感知）；
//! - 域名白名单 [`LRCLIB_ALLOWLIST`]（请求 URL 与重定向最终 URL 都校验）；
//! - 响应体上限 [`super::http::MAX_JSON_RESPONSE_BYTES`]（1 MiB）；
//! - [`super::cache::MemoryCache`]（TTL + 过期回退）、[`super::clock::RateLimiter`]。
//!
//! ## 单测零网络
//!
//! 所有测试只注入 [`super::http::MockTransport`] + `TestClock`，不建立 socket、
//! 不访问真实 LRCLIB。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::DEFAULT_CACHE_TTL;
use super::cache::{MemoryCache, stale_cache_note};
use super::clock::{RateLimiter, SharedClock, SystemClock};
use super::http::{HostAllowlist, HttpGate, SharedTransport};

/// LRCLIB API 基地址。
pub const LRCLIB_BASE_URL: &str = "https://lrclib.net";
/// LRCLIB 域名白名单（只允许精确主机 `lrclib.net`，HTTPS）。
pub const LRCLIB_ALLOWLIST: HostAllowlist = HostAllowlist::new(&["lrclib.net"], &[]);
/// 串行请求最小间隔（保守 1.1 s；社区服务，不做批量轮询）。
pub const LRCLIB_MIN_INTERVAL: Duration = Duration::from_millis(1_100);
/// 请求 `Accept` 头。
pub const LRCLIB_ACCEPT: &str = "application/json";
/// 显式 User-Agent（LRCLIB 要求可识别客户端；不可用默认 MB UA 冒充）。
pub const LRCLIB_USER_AGENT: &str = concat!(
    "Blushift/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/blushift-suite; optional LRCLIB lyrics lookup, personal use only)"
);
/// 每次查询最多返回的候选数（UI 保持可读，也让单次 IPC 响应有界）。
pub const LRCLIB_MAX_CANDIDATES: usize = 5;
/// 单段歌词文本（plain 或 synced）最大字节数（256 KiB；超出视为异常数据丢弃，
/// 不截断——截断歌词会产出「看似完整实则残缺」的归档）。
pub const MAX_LYRICS_TEXT_BYTES: usize = 256 * 1024;
/// 手动导入 `.lrc`/`.txt` 的最大字节数（1 MiB，与 JSON 响应上限一致）。
pub const MAX_MANUAL_IMPORT_BYTES: u64 = 1024 * 1024;
/// 单次「整张专辑获取歌词」的总预算（默认 120 s；逐轨 2 次请求 × 1.1 s 限流，
/// 12 轨最多约 27 s 有效请求时间，留足网络抖动余量）。
pub const LYRICS_LOOKUP_BUDGET: Duration = Duration::from_secs(120);
/// 查询串最大长度（防止异常输入拼出超长 URL）。
pub const MAX_QUERY_LEN: usize = 300;

/// 候选来源稳定 id：LRCLIB。
pub const LYRICS_SOURCE_LRCLIB: &str = "lrclib";
/// 候选来源稳定 id：手动导入。
pub const LYRICS_SOURCE_MANUAL: &str = "manual";
/// 候选匹配方式：`/api/get` 精确命中。
pub const LYRICS_MATCH_EXACT: &str = "exact";
/// 候选匹配方式：`/api/search` 搜索命中。
pub const LYRICS_MATCH_SEARCH: &str = "search";

// ----------------------------------------------------------------------
// JSON 模型
// ----------------------------------------------------------------------

/// LRCLIB 单条歌词记录（字段缺失安全降级；不伪造）。
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LrclibRecord {
    /// LRCLIB 记录 id（数字；候选回传/日志引用用）。
    pub id: Option<u64>,
    /// 曲名。
    pub track_name: Option<String>,
    /// 艺术家。
    pub artist_name: Option<String>,
    /// 专辑名。
    pub album_name: Option<String>,
    /// 时长（秒；可能带小数）。
    pub duration: Option<f64>,
    /// 是否纯音乐（无歌词）。
    pub instrumental: bool,
    /// 纯文本歌词（无时间戳）。
    pub plain_lyrics: Option<String>,
    /// 同步歌词（LRC 格式，含 `[mm:ss.xx]` 时间戳）。
    pub synced_lyrics: Option<String>,
}

impl LrclibRecord {
    /// 规范化后的纯文本歌词（去首尾空白/统一换行；空或超限 → `None`）。
    pub fn normalized_plain_lyrics(&self) -> Option<String> {
        normalize_lyrics_text(self.plain_lyrics.as_deref())
    }

    /// 规范化后的同步歌词（同上；超限 → `None`，绝不截断）。
    pub fn normalized_synced_lyrics(&self) -> Option<String> {
        normalize_lyrics_text(self.synced_lyrics.as_deref())
    }

    /// 是否有可用歌词文本。
    pub fn has_lyrics(&self) -> bool {
        self.normalized_plain_lyrics().is_some() || self.normalized_synced_lyrics().is_some()
    }

    /// 时长（秒；非有限/负数 → `None`）。
    pub fn sane_duration(&self) -> Option<f64> {
        self.duration
            .filter(|value| value.is_finite() && *value > 0.0 && *value < 36_000.0)
    }
}

/// 规范化歌词文本：统一 `\n`、去 BOM/尾随空白；空白或超限返回 `None`。
pub fn normalize_lyrics_text(text: Option<&str>) -> Option<String> {
    let text = text?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut normalized = String::with_capacity(text.len());
    let mut pending_cr = false;
    for ch in text.chars() {
        match ch {
            '\r' => {
                if !pending_cr {
                    normalized.push('\n');
                    pending_cr = true;
                }
            }
            '\n' => {
                if !pending_cr {
                    normalized.push('\n');
                }
                pending_cr = false;
            }
            _ => {
                pending_cr = false;
                normalized.push(ch);
            }
        }
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LYRICS_TEXT_BYTES {
        return None;
    }
    Some(trimmed.to_string())
}

// ----------------------------------------------------------------------
// 查询 / URL
// ----------------------------------------------------------------------

/// 单曲精确查询参数（`/api/get`）。
#[derive(Debug, Clone, PartialEq)]
pub struct LrclibQuery {
    /// 曲名（必填）。
    pub track_name: String,
    /// 艺术家（必填）。
    pub artist_name: String,
    /// 专辑名（可选）。
    pub album_name: Option<String>,
    /// 时长（秒，可选；用于 ±2 s 精确匹配）。
    pub duration_secs: Option<f64>,
}

impl LrclibQuery {
    /// 构造查询（不做校验；[`LrclibClient`] 在发请求前统一校验）。
    pub fn new(track_name: impl Into<String>, artist_name: impl Into<String>) -> Self {
        Self {
            track_name: track_name.into(),
            artist_name: artist_name.into(),
            album_name: None,
            duration_secs: None,
        }
    }

    /// 附加专辑名（builder 风格）。
    pub fn with_album_name(mut self, album_name: Option<impl Into<String>>) -> Self {
        self.album_name = album_name.map(Into::into);
        self
    }

    /// 附加时长（builder 风格；非有限/越界值会被忽略）。
    pub fn with_duration_secs(mut self, duration_secs: Option<f64>) -> Self {
        self.duration_secs = duration_secs.filter(|value| value.is_finite() && *value > 0.0);
        self
    }

    /// 查询参数是否合法（曲名/艺术家非空且不超长）。
    fn validate(&self) -> Result<(), String> {
        validate_query_field("曲名", &self.track_name)?;
        validate_query_field("艺术家", &self.artist_name)?;
        if let Some(album) = self.album_name.as_deref() {
            if album.trim().len() > MAX_QUERY_LEN {
                return Err(format!("专辑名过长（> {MAX_QUERY_LEN} 字符）"));
            }
        }
        Ok(())
    }

    /// `/api/get` 的 duration 参数（整数秒；无有效时长 → `None`）。
    fn duration_param(&self) -> Option<i64> {
        self.duration_secs
            .filter(|value| value.is_finite() && *value > 0.0 && *value < 36_000.0)
            .map(|value| value.round() as i64)
    }
}

fn validate_query_field(label: &str, value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label}为空"));
    }
    if trimmed.chars().count() > MAX_QUERY_LEN {
        return Err(format!("{label}过长（> {MAX_QUERY_LEN} 字符）"));
    }
    Ok(())
}

/// 百分号编码查询参数（RFC 3986 unreserved 之外全部转义；UTF-8）。
fn percent_encode_component(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(*byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

/// 生成 `/api/get` URL（顺序固定：artist_name / track_name / album_name / duration）。
pub fn get_url(query: &LrclibQuery) -> String {
    let mut url = format!(
        "{LRCLIB_BASE_URL}/api/get?artist_name={}&track_name={}",
        percent_encode_component(query.artist_name.trim()),
        percent_encode_component(query.track_name.trim())
    );
    if let Some(album) = query
        .album_name
        .as_deref()
        .map(str::trim)
        .filter(|album| !album.is_empty())
    {
        url.push_str("&album_name=");
        url.push_str(&percent_encode_component(album));
    }
    if let Some(duration) = query.duration_param() {
        url.push_str("&duration=");
        url.push_str(&duration.to_string());
    }
    url
}

/// 生成 `/api/search` URL（顺序固定：track_name / artist_name / album_name）。
pub fn search_url(query: &LrclibQuery) -> String {
    let mut url = format!(
        "{LRCLIB_BASE_URL}/api/search?track_name={}",
        percent_encode_component(query.track_name.trim())
    );
    if !query.artist_name.trim().is_empty() {
        url.push_str("&artist_name=");
        url.push_str(&percent_encode_component(query.artist_name.trim()));
    }
    if let Some(album) = query
        .album_name
        .as_deref()
        .map(str::trim)
        .filter(|album| !album.is_empty())
    {
        url.push_str("&album_name=");
        url.push_str(&percent_encode_component(album));
    }
    url
}

// ----------------------------------------------------------------------
// 解析
// ----------------------------------------------------------------------

/// `/api/get` 结局（协议层归一化，失败不 panic、不含响应正文）。
#[derive(Debug, Clone, PartialEq)]
pub enum LrclibLookup {
    /// 精确命中一条记录。
    Hit(LrclibRecord),
    /// 404/410：LRCLIB 未收录（确定性结果，不重试）。
    NoMatch,
    /// 网络/超时/重试耗尽（可回退过期缓存）。
    Network {
        /// 可复制诊断（不含歌词正文）。
        message: String,
    },
    /// 非 2xx 服务器响应（404 之外）。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应不是合法 LRCLIB JSON（不含正文）。
    Malformed {
        /// 原因（不含响应正文）。
        message: String,
    },
}

impl LrclibLookup {
    /// 是否确定性结果（可缓存）。
    pub fn is_deterministic(&self) -> bool {
        matches!(self, LrclibLookup::Hit(_) | LrclibLookup::NoMatch)
    }

    /// 一行摘要（log/UI 可直接使用；**不含歌词正文**）。
    pub fn summary_line(&self) -> String {
        match self {
            LrclibLookup::Hit(record) => format!(
                "LRCLIB: hit id={}{}{}",
                record
                    .id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                if record.instrumental {
                    " (instrumental)"
                } else {
                    ""
                },
                if record.has_lyrics() {
                    ""
                } else {
                    " (no lyrics)"
                }
            ),
            LrclibLookup::NoMatch => "LRCLIB: not found".to_string(),
            LrclibLookup::Network { message } => {
                format!("LRCLIB: not checked (network) — {message}")
            }
            LrclibLookup::Server { status } => {
                format!("LRCLIB: not checked (server error HTTP {status})")
            }
            LrclibLookup::Malformed { message } => {
                format!("LRCLIB: malformed response — {message}")
            }
        }
    }
}

/// `/api/search` 结局。
#[derive(Debug, Clone, PartialEq)]
pub enum LrclibSearch {
    /// 至少一条结果（已截断到 [`LRCLIB_MAX_CANDIDATES`] 的原始记录）。
    Found(Vec<LrclibRecord>),
    /// 200 但数组为空 / 404：无匹配。
    Empty,
    /// 网络/超时/重试耗尽。
    Network {
        /// 可复制诊断（不含歌词正文）。
        message: String,
    },
    /// 非 2xx 服务器响应。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应不是合法 JSON 数组（不含正文）。
    Malformed {
        /// 原因（不含响应正文）。
        message: String,
    },
}

impl LrclibSearch {
    /// 是否确定性结果（可缓存）。
    pub fn is_deterministic(&self) -> bool {
        matches!(self, LrclibSearch::Found(_) | LrclibSearch::Empty)
    }

    /// 一行摘要（**不含歌词正文**）。
    pub fn summary_line(&self) -> String {
        match self {
            LrclibSearch::Found(records) => format!("LRCLIB search: {} result(s)", records.len()),
            LrclibSearch::Empty => "LRCLIB search: no results".to_string(),
            LrclibSearch::Network { message } => {
                format!("LRCLIB search: not checked (network) — {message}")
            }
            LrclibSearch::Server { status } => {
                format!("LRCLIB search: not checked (server error HTTP {status})")
            }
            LrclibSearch::Malformed { message } => {
                format!("LRCLIB search: malformed response — {message}")
            }
        }
    }
}

/// 解析 `/api/get` 响应。
///
/// - 404/410 → [`LrclibLookup::NoMatch`]；
/// - 200 + 合法 JSON → [`LrclibLookup::Hit`]（字段缺失安全降级）；
/// - 200 + HTML/坏 JSON → [`LrclibLookup::Malformed`]（**不包含响应正文**）；
/// - 其它状态 → [`LrclibLookup::Server`]。
pub fn parse_get_response(status: u16, body: &[u8]) -> LrclibLookup {
    if matches!(status, 404 | 410) {
        return LrclibLookup::NoMatch;
    }
    if !(200..300).contains(&status) {
        return LrclibLookup::Server { status };
    }
    match serde_json::from_slice::<LrclibRecord>(body) {
        Ok(record) => {
            if record.track_name.as_deref().unwrap_or("").trim().is_empty() && record.id.is_none() {
                return LrclibLookup::Malformed {
                    message: "响应缺少 id/trackName（不是 LRCLIB 记录）".to_string(),
                };
            }
            LrclibLookup::Hit(record)
        }
        Err(error) => LrclibLookup::Malformed {
            // serde 错误只含行列号/字段名，不含字段值/正文。
            message: format!("JSON 解析失败：{error}"),
        },
    }
}

/// 解析 `/api/search` 响应（数组；空数组 = 无匹配）。
pub fn parse_search_response(status: u16, body: &[u8]) -> LrclibSearch {
    if matches!(status, 404 | 410) {
        return LrclibSearch::Empty;
    }
    if !(200..300).contains(&status) {
        return LrclibSearch::Server { status };
    }
    match serde_json::from_slice::<Vec<LrclibRecord>>(body) {
        Ok(records) if records.is_empty() => LrclibSearch::Empty,
        Ok(mut records) => {
            records.truncate(LRCLIB_MAX_CANDIDATES);
            LrclibSearch::Found(records)
        }
        Err(error) => LrclibSearch::Malformed {
            message: format!("JSON 解析失败：{error}"),
        },
    }
}

// ----------------------------------------------------------------------
// 客户端
// ----------------------------------------------------------------------

/// LRCLIB 客户端（串行限流 + 缓存 + 取消/时限 + 过期缓存回退）。
pub struct LrclibClient {
    transport: SharedTransport,
    user_agent: String,
    limiter: RateLimiter,
    get_cache: MemoryCache<LrclibLookup>,
    search_cache: MemoryCache<LrclibSearch>,
}

impl LrclibClient {
    /// 生产默认（系统时钟 / 24 h 缓存 / 1.1 s 间隔 / 显式 UA）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            LRCLIB_USER_AGENT,
            DEFAULT_CACHE_TTL,
            Arc::new(SystemClock),
            LRCLIB_MIN_INTERVAL,
        )
    }

    /// 全参数构造（测试注入 MockTransport / TestClock / 间隔）。
    pub fn with_parts(
        transport: SharedTransport,
        user_agent: impl Into<String>,
        cache_ttl: Duration,
        clock: SharedClock,
        min_interval: Duration,
    ) -> Self {
        Self {
            transport,
            user_agent: user_agent.into(),
            limiter: RateLimiter::with_clock(min_interval, clock.clone()),
            get_cache: MemoryCache::with_clock(cache_ttl, clock.clone()),
            search_cache: MemoryCache::with_clock(cache_ttl, clock),
        }
    }

    /// 当前 User-Agent。
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// 最小请求间隔。
    pub fn min_interval(&self) -> Duration {
        self.limiter.interval()
    }

    /// 缓存条目总数（get + search）。
    pub fn cache_len(&self) -> usize {
        self.get_cache.len() + self.search_cache.len()
    }

    /// 清空缓存。
    pub fn clear_cache(&self) {
        self.get_cache.clear();
        self.search_cache.clear();
    }

    /// 精确查询（`/api/get`）；返回 `(结局, 过期缓存年龄)`。
    pub fn get_with(
        &self,
        query: &LrclibQuery,
        gate: &HttpGate<'_>,
    ) -> (LrclibLookup, Option<Duration>) {
        if let Err(message) = query.validate() {
            return (LrclibLookup::Malformed { message }, None);
        }
        let url = get_url(query);
        self.query_get_with_cache(&url, gate)
    }

    /// 模糊搜索（`/api/search`）；返回 `(结局, 过期缓存年龄)`。
    pub fn search_with(
        &self,
        query: &LrclibQuery,
        gate: &HttpGate<'_>,
    ) -> (LrclibSearch, Option<Duration>) {
        if let Err(message) = validate_query_field("曲名", &query.track_name) {
            return (LrclibSearch::Malformed { message }, None);
        }
        let url = search_url(query);
        self.query_search_with_cache(&url, gate)
    }

    fn query_get_with_cache(
        &self,
        url: &str,
        gate: &HttpGate<'_>,
    ) -> (LrclibLookup, Option<Duration>) {
        let cache_key = format!("get:{url}");
        if let Some(cached) = self.get_cache.get(&cache_key) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.fallback_get(
                &cache_key,
                LrclibLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }
        self.limiter.acquire();
        if gate.should_abort() {
            return self.fallback_get(
                &cache_key,
                LrclibLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", LRCLIB_ACCEPT),
        ];
        let outcome = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "LRCLIB",
            url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&LRCLIB_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    LrclibLookup::NoMatch
                } else if response.is_success() {
                    if response.is_html() {
                        LrclibLookup::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_string(),
                        }
                    } else {
                        parse_get_response(response.status, &response.body)
                    }
                } else {
                    LrclibLookup::Server {
                        status: response.status,
                    }
                }
            }
            // 响应体超限/重定向/白名单拒绝是确定性协议错误（不缓存、不重试）。
            Err(diagnostics)
                if matches!(
                    diagnostics.last_error_kind,
                    "response_too_large" | "redirect_rejected" | "url_not_allowed"
                ) =>
            {
                LrclibLookup::Malformed {
                    message: diagnostics.describe(),
                }
            }
            Err(diagnostics) if diagnostics.http_status.is_some() => LrclibLookup::Server {
                status: diagnostics.http_status.unwrap_or_default(),
            },
            Err(diagnostics) => LrclibLookup::Network {
                message: diagnostics.describe(),
            },
        };
        if outcome.is_deterministic() {
            self.get_cache.insert(cache_key, outcome.clone());
            return (outcome, None);
        }
        match outcome {
            LrclibLookup::Network { .. } | LrclibLookup::Server { .. } => {
                self.fallback_get(&cache_key, outcome)
            }
            other => (other, None),
        }
    }

    fn query_search_with_cache(
        &self,
        url: &str,
        gate: &HttpGate<'_>,
    ) -> (LrclibSearch, Option<Duration>) {
        let cache_key = format!("search:{url}");
        if let Some(cached) = self.search_cache.get(&cache_key) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.fallback_search(
                &cache_key,
                LrclibSearch::Network {
                    message: gate.abort_message(),
                },
            );
        }
        self.limiter.acquire();
        if gate.should_abort() {
            return self.fallback_search(
                &cache_key,
                LrclibSearch::Network {
                    message: gate.abort_message(),
                },
            );
        }
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", LRCLIB_ACCEPT),
        ];
        let outcome = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "LRCLIB",
            url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&LRCLIB_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    LrclibSearch::Empty
                } else if response.is_success() {
                    if response.is_html() {
                        LrclibSearch::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_string(),
                        }
                    } else {
                        parse_search_response(response.status, &response.body)
                    }
                } else {
                    LrclibSearch::Server {
                        status: response.status,
                    }
                }
            }
            Err(diagnostics)
                if matches!(
                    diagnostics.last_error_kind,
                    "response_too_large" | "redirect_rejected" | "url_not_allowed"
                ) =>
            {
                LrclibSearch::Malformed {
                    message: diagnostics.describe(),
                }
            }
            Err(diagnostics) if diagnostics.http_status.is_some() => LrclibSearch::Server {
                status: diagnostics.http_status.unwrap_or_default(),
            },
            Err(diagnostics) => LrclibSearch::Network {
                message: diagnostics.describe(),
            },
        };
        if outcome.is_deterministic() {
            self.search_cache.insert(cache_key, outcome.clone());
            return (outcome, None);
        }
        match outcome {
            LrclibSearch::Network { .. } | LrclibSearch::Server { .. } => {
                self.fallback_search(&cache_key, outcome)
            }
            other => (other, None),
        }
    }

    fn fallback_get(
        &self,
        cache_key: &str,
        outcome: LrclibLookup,
    ) -> (LrclibLookup, Option<Duration>) {
        match self.get_cache.get_ignore_ttl(cache_key) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }

    fn fallback_search(
        &self,
        cache_key: &str,
        outcome: LrclibSearch,
    ) -> (LrclibSearch, Option<Duration>) {
        match self.search_cache.get_ignore_ttl(cache_key) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }

    // ── 逐轨查询 / 整张专辑查询 ──────────────────────────────────────────

    /// 查询单轨歌词候选（精确 → 无匹配时搜索）。
    ///
    /// 网络失败只反映在 `status`/`message`，**不返回 Err、不阻断调用方**。
    pub fn lookup_track(&self, query: &LyricsTrackQuery, gate: &HttpGate<'_>) -> LyricsTrackReport {
        let number = query.number;
        let Some(title) = normalized_query_text(query.title.as_deref()) else {
            return LyricsTrackReport {
                number,
                status: LyricsLookupStatus::Skipped,
                candidates: Vec::new(),
                message: Some("曲名为空，无法查询歌词".to_string()),
            };
        };
        let Some(artist) = normalized_query_text(query.artist.as_deref()) else {
            return LyricsTrackReport {
                number,
                status: LyricsLookupStatus::Skipped,
                candidates: Vec::new(),
                message: Some("缺少艺术家信息，无法定位歌词".to_string()),
            };
        };
        let lrclib_query = LrclibQuery::new(title, artist)
            .with_album_name(query.album.clone())
            .with_duration_secs(query.duration_secs);

        let mut candidates: Vec<LyricsCandidate> = Vec::new();
        let mut stale_age: Option<Duration> = None;
        let mut message: Option<String> = None;
        let mut network_failure = false;
        let mut server_failure = false;

        let (get, get_age) = self.get_with(&lrclib_query, gate);
        if let Some(age) = get_age {
            stale_age = Some(age);
        }
        match get {
            LrclibLookup::Hit(record) => {
                let candidate = candidate_from_record(&record, &lrclib_query, LYRICS_MATCH_EXACT);
                if candidate.usable() || candidate.instrumental_only() {
                    candidates.push(candidate);
                }
                // 命中但无歌词且非纯音乐（例如空记录）→ 继续搜索兜底。
            }
            LrclibLookup::NoMatch => {}
            LrclibLookup::Network { message: reason } => {
                network_failure = true;
                message = Some(format!("LRCLIB 网络/限流失败：{reason}"));
            }
            LrclibLookup::Server { status } => {
                server_failure = true;
                message = Some(format!("LRCLIB 服务器错误 HTTP {status}"));
            }
            LrclibLookup::Malformed { message: reason } => {
                message = Some(format!("LRCLIB 响应格式异常：{reason}"));
            }
        }

        if candidates.is_empty() && !network_failure && !server_failure {
            let (search, search_age) = self.search_with(&lrclib_query, gate);
            if let Some(age) = search_age {
                stale_age = Some(age);
            }
            match search {
                LrclibSearch::Found(records) => {
                    for record in records {
                        let candidate =
                            candidate_from_record(&record, &lrclib_query, LYRICS_MATCH_SEARCH);
                        if candidate.usable() || candidate.instrumental_only() {
                            candidates.push(candidate);
                        }
                    }
                }
                LrclibSearch::Empty => {}
                LrclibSearch::Network { message: reason } => {
                    network_failure = true;
                    message = Some(format!("LRCLIB 网络/限流失败：{reason}"));
                }
                LrclibSearch::Server { status } => {
                    server_failure = true;
                    message = Some(format!("LRCLIB 服务器错误 HTTP {status}"));
                }
                LrclibSearch::Malformed { message: reason } => {
                    message = Some(format!("LRCLIB 响应格式异常：{reason}"));
                }
            }
        }

        candidates = dedupe_and_rank(candidates, LRCLIB_MAX_CANDIDATES);
        let usable = candidates.iter().any(LyricsCandidate::usable);
        let instrumental_only =
            !usable && candidates.iter().any(LyricsCandidate::instrumental_only);
        let status = if usable {
            LyricsLookupStatus::Found
        } else if instrumental_only {
            LyricsLookupStatus::Instrumental
        } else if network_failure {
            LyricsLookupStatus::Offline
        } else if server_failure {
            LyricsLookupStatus::Error
        } else {
            LyricsLookupStatus::NotFound
        };
        if let Some(age) = stale_age {
            let stale_note = format!("LRCLIB：{}", stale_cache_note(age));
            message = Some(match message {
                Some(message) => format!("{message}；{stale_note}"),
                None => stale_note,
            });
        }
        LyricsTrackReport {
            number,
            status,
            candidates,
            message,
        }
    }

    /// 逐轨查询整张专辑（按 `queries` 顺序；受 `gate` 取消/总预算约束，失败不阻断）。
    pub fn lookup_album(
        &self,
        queries: &[LyricsTrackQuery],
        gate: &HttpGate<'_>,
    ) -> LyricsAlbumReport {
        let mut tracks = Vec::with_capacity(queries.len());
        let mut warnings = Vec::new();
        for query in queries {
            if gate.should_abort() {
                tracks.push(LyricsTrackReport {
                    number: query.number,
                    status: LyricsLookupStatus::Offline,
                    candidates: Vec::new(),
                    message: Some(gate.abort_message()),
                });
                continue;
            }
            let report = self.lookup_track(query, gate);
            if let Some(message) = &report.message {
                if report.status == LyricsLookupStatus::Found
                    && message.contains(crate::cd::online::cache::STALE_CACHE_MARKER)
                {
                    warnings.push(format!("轨道 {}：{message}", report.number));
                }
            }
            tracks.push(report);
        }
        LyricsAlbumReport { tracks, warnings }
    }
}

// ----------------------------------------------------------------------
// 逐轨候选 / 报告
// ----------------------------------------------------------------------

/// 单轨歌词查询参数（命令层从 TOC/元数据构造）。
#[derive(Debug, Clone, PartialEq)]
pub struct LyricsTrackQuery {
    /// TOC 轨道号（1..=99）。
    pub number: u8,
    /// 曲名（`None`/空白 = 无法查询，标记 skipped）。
    pub title: Option<String>,
    /// 艺术家（逐轨 > 专辑；`None` = 无法定位）。
    pub artist: Option<String>,
    /// 专辑名（可选）。
    pub album: Option<String>,
    /// 时长（秒，可选；来自 TOC 帧数，用于精确匹配）。
    pub duration_secs: Option<f64>,
}

impl LyricsTrackQuery {
    /// 构造查询。
    pub fn new(number: u8) -> Self {
        Self {
            number,
            title: None,
            artist: None,
            album: None,
            duration_secs: None,
        }
    }

    /// 设置曲名（builder 风格）。
    pub fn with_title(mut self, title: Option<impl Into<String>>) -> Self {
        self.title = title.map(Into::into);
        self
    }

    /// 设置艺术家（builder 风格）。
    pub fn with_artist(mut self, artist: Option<impl Into<String>>) -> Self {
        self.artist = artist.map(Into::into);
        self
    }

    /// 设置专辑（builder 风格）。
    pub fn with_album(mut self, album: Option<impl Into<String>>) -> Self {
        self.album = album.map(Into::into);
        self
    }

    /// 设置时长秒（builder 风格；非法值忽略）。
    pub fn with_duration_secs(mut self, duration_secs: Option<f64>) -> Self {
        self.duration_secs =
            duration_secs.filter(|value| value.is_finite() && *value > 0.0 && *value < 36_000.0);
        self
    }
}

/// 单轨歌词查询状态（UI/日志稳定字符串）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricsLookupStatus {
    /// 找到至少一个可用候选（plain 或 synced）。
    Found,
    /// 找到记录但标记为纯音乐（无歌词）。
    Instrumental,
    /// 未收录/搜索无结果。
    NotFound,
    /// 网络/限流失败（未校验，不阻断抓轨）。
    Offline,
    /// 服务器错误/响应损坏（未校验）。
    Error,
    /// 输入不足（曲名/艺术家为空），未发起请求。
    Skipped,
    /// 设置关闭（命令层使用）。
    Disabled,
}

impl LyricsLookupStatus {
    /// 稳定字符串（前端/日志按它分支）。
    pub fn as_str(self) -> &'static str {
        match self {
            LyricsLookupStatus::Found => "found",
            LyricsLookupStatus::Instrumental => "instrumental",
            LyricsLookupStatus::NotFound => "notFound",
            LyricsLookupStatus::Offline => "offline",
            LyricsLookupStatus::Error => "error",
            LyricsLookupStatus::Skipped => "skipped",
            LyricsLookupStatus::Disabled => "disabled",
        }
    }

    /// 中文标签（UI 展示）。
    pub fn label_zh(self) -> &'static str {
        match self {
            LyricsLookupStatus::Found => "找到歌词",
            LyricsLookupStatus::Instrumental => "纯音乐（无歌词）",
            LyricsLookupStatus::NotFound => "未找到匹配",
            LyricsLookupStatus::Offline => "未查询（网络/限流）",
            LyricsLookupStatus::Error => "未查询（服务器错误）",
            LyricsLookupStatus::Skipped => "已跳过（缺少曲名/艺术家）",
            LyricsLookupStatus::Disabled => "歌词功能已关闭",
        }
    }

    /// 是否为「未找到/未查询」类失败（不阻断抓轨，只需提示）。
    pub fn is_failure(self) -> bool {
        !matches!(self, LyricsLookupStatus::Found)
    }
}

/// 一个歌词候选（来源/可用性/正文；用户选择后随抓轨请求回传）。
#[derive(Debug, Clone, PartialEq)]
pub struct LyricsCandidate {
    /// 来源稳定 id：`lrclib` / `manual`。
    pub source: &'static str,
    /// 来源内 id（LRCLIB 数字 id；手动导入为 `None`）。
    pub lrclib_id: Option<u64>,
    /// 曲名（来源返回；展示用）。
    pub track_name: Option<String>,
    /// 艺术家（来源返回）。
    pub artist_name: Option<String>,
    /// 专辑名（来源返回）。
    pub album_name: Option<String>,
    /// 时长（秒；来源返回）。
    pub duration_secs: Option<f64>,
    /// 是否纯音乐。
    pub instrumental: bool,
    /// 是否有 plain 歌词。
    pub has_plain: bool,
    /// 是否有 synced 歌词。
    pub has_synced: bool,
    /// plain 歌词正文（仅可用时）。
    pub plain_lyrics: Option<String>,
    /// synced 歌词正文（LRC；仅可用时）。
    pub synced_lyrics: Option<String>,
    /// 匹配分（越高越可能正确；仅用于排序/展示）。
    pub score: i32,
    /// 匹配理由（中文；展示用，不含歌词正文）。
    pub reasons: Vec<String>,
    /// 匹配方式：`exact` / `search`。
    pub match_kind: &'static str,
}

impl LyricsCandidate {
    /// 是否有可用歌词文本。
    pub fn usable(&self) -> bool {
        self.has_plain || self.has_synced
    }

    /// 是否纯音乐（无可用歌词）。
    pub fn instrumental_only(&self) -> bool {
        self.instrumental && !self.usable()
    }

    /// 稳定候选 key（来源 + id；供 UI 选择/去重）。
    pub fn key(&self) -> String {
        match self.lrclib_id {
            Some(id) => format!("{}:{id}", self.source),
            None => format!(
                "{}:{}",
                self.source,
                self.track_name.as_deref().unwrap_or("-")
            ),
        }
    }

    /// 一行摘要（UI 候选行；**不含歌词正文**）。
    pub fn summary_line(&self) -> String {
        let mut parts = vec![self.source.to_string()];
        if let Some(id) = self.lrclib_id {
            parts.push(format!("id={id}"));
        }
        if self.instrumental {
            parts.push("instrumental".to_string());
        }
        if self.has_plain {
            parts.push("plain".to_string());
        }
        if self.has_synced {
            parts.push("synced".to_string());
        }
        if let Some(duration) = self.duration_secs {
            parts.push(format!("{duration:.0}s"));
        }
        parts.join(" / ")
    }
}

/// 单轨歌词查询结果。
#[derive(Debug, Clone, PartialEq)]
pub struct LyricsTrackReport {
    /// TOC 轨道号。
    pub number: u8,
    /// 归一化状态。
    pub status: LyricsLookupStatus,
    /// 候选（按分数降序，最多 [`LRCLIB_MAX_CANDIDATES`]）。
    pub candidates: Vec<LyricsCandidate>,
    /// 原因/降级说明（**不含歌词正文**）。
    pub message: Option<String>,
}

impl LyricsTrackReport {
    /// 一行摘要（log/UI；不含歌词正文）。
    pub fn summary_line(&self) -> String {
        let base = format!("轨道 {}：{}", self.number, self.status.label_zh());
        match &self.message {
            Some(message) if self.status != LyricsLookupStatus::Found => {
                format!("{base}（{message}）")
            }
            Some(message) => format!("{base}；{message}"),
            None => base,
        }
    }
}

/// 整张专辑的歌词查询结果。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LyricsAlbumReport {
    /// 逐轨结果（按 TOC 顺序）。
    pub tracks: Vec<LyricsTrackReport>,
    /// 非致命告警（过期缓存回退等）。
    pub warnings: Vec<String>,
}

impl LyricsAlbumReport {
    /// 找到可用候选的轨道数。
    pub fn found_count(&self) -> usize {
        self.tracks
            .iter()
            .filter(|track| track.status == LyricsLookupStatus::Found)
            .count()
    }

    /// 一行摘要（结果页/日志）。
    pub fn summary_line(&self) -> String {
        format!(
            "歌词查询：{}/{} 轨找到候选",
            self.found_count(),
            self.tracks.len()
        )
    }
}

/// 从 LRCLIB 记录 + 查询构造候选（含匹配分/理由；不伪造缺失字段）。
fn candidate_from_record(
    record: &LrclibRecord,
    query: &LrclibQuery,
    match_kind: &'static str,
) -> LyricsCandidate {
    let plain = record.normalized_plain_lyrics();
    let synced = record.normalized_synced_lyrics();
    let (score, reasons) = score_record(record, query);
    LyricsCandidate {
        source: LYRICS_SOURCE_LRCLIB,
        lrclib_id: record.id,
        track_name: record.track_name.clone(),
        artist_name: record.artist_name.clone(),
        album_name: record.album_name.clone(),
        duration_secs: record.sane_duration(),
        instrumental: record.instrumental,
        has_plain: plain.is_some(),
        has_synced: synced.is_some(),
        plain_lyrics: plain,
        synced_lyrics: synced,
        score,
        reasons,
        match_kind,
    }
}

/// 计算候选匹配分 + 可读理由（纯函数，单测可断言）。
fn score_record(record: &LrclibRecord, query: &LrclibQuery) -> (i32, Vec<String>) {
    let mut score = 0i32;
    let mut reasons = Vec::new();
    let query_title = normalize_match_key(&query.track_name);
    let record_title = record
        .track_name
        .as_deref()
        .map(normalize_match_key)
        .unwrap_or_default();
    if !query_title.is_empty() && !record_title.is_empty() {
        if query_title == record_title {
            score += 40;
            reasons.push("曲名精确匹配".to_string());
        } else if record_title.contains(&query_title) || query_title.contains(&record_title) {
            score += 20;
            reasons.push("曲名部分匹配".to_string());
        } else {
            score -= 10;
            reasons.push("曲名不一致".to_string());
        }
    }
    let query_artist = normalize_match_key(&query.artist_name);
    let record_artist = record
        .artist_name
        .as_deref()
        .map(normalize_match_key)
        .unwrap_or_default();
    if !query_artist.is_empty() && !record_artist.is_empty() {
        if query_artist == record_artist {
            score += 20;
            reasons.push("艺术家精确匹配".to_string());
        } else if record_artist.contains(&query_artist) || query_artist.contains(&record_artist) {
            score += 10;
            reasons.push("艺术家部分匹配".to_string());
        }
    }
    if let (Some(query_album), Some(record_album)) = (
        query.album_name.as_deref().map(normalize_match_key),
        record.album_name.as_deref().map(normalize_match_key),
    ) {
        if !query_album.is_empty() && query_album == record_album {
            score += 5;
            reasons.push("专辑匹配".to_string());
        }
    }
    if let (Some(query_duration), Some(record_duration)) =
        (query.duration_secs, record.sane_duration())
    {
        let delta = (query_duration - record_duration).abs();
        if delta <= 2.0 {
            score += 15;
            reasons.push("时长匹配（±2 s）".to_string());
        } else if delta <= 5.0 {
            score += 8;
            reasons.push("时长接近（±5 s）".to_string());
        } else {
            score -= 5;
            reasons.push("时长差异较大".to_string());
        }
    }
    if record.normalized_synced_lyrics().is_some() {
        score += 6;
        reasons.push("含同步歌词".to_string());
    }
    if record.normalized_plain_lyrics().is_some() {
        score += 3;
        reasons.push("含纯文本歌词".to_string());
    }
    (score, reasons)
}

/// 匹配 key：小写、空白折叠、去首尾标点（不做激进归一，避免误匹配）。
fn normalize_match_key(value: &str) -> String {
    value
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|ch: char| ch.is_ascii_punctuation() || ch.is_whitespace())
        .to_string()
}

/// 查询文本规范化（trim 后为空 → `None`）。
fn normalized_query_text(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// 候选去重（同来源 id / 同曲名+艺术家）+ 按分数降序 + 截断。
fn dedupe_and_rank(mut candidates: Vec<LyricsCandidate>, limit: usize) -> Vec<LyricsCandidate> {
    candidates.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.has_synced.cmp(&left.has_synced))
            .then_with(|| right.has_plain.cmp(&left.has_plain))
            .then_with(|| {
                left.lrclib_id
                    .unwrap_or(u64::MAX)
                    .cmp(&right.lrclib_id.unwrap_or(u64::MAX))
            })
    });
    let mut seen: Vec<String> = Vec::new();
    let mut unique = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let key = candidate.key();
        let duplicate = seen.iter().any(|seen_key| seen_key == &key)
            || unique.iter().any(|existing: &LyricsCandidate| {
                existing.source == candidate.source
                    && existing.track_name.as_deref().map(normalize_match_key)
                        == candidate.track_name.as_deref().map(normalize_match_key)
                    && existing.artist_name.as_deref().map(normalize_match_key)
                        == candidate.artist_name.as_deref().map(normalize_match_key)
            });
        if duplicate {
            continue;
        }
        seen.push(key);
        unique.push(candidate);
    }
    unique.truncate(limit);
    unique
}

// ----------------------------------------------------------------------
// 手动导入（.lrc / .txt）
// ----------------------------------------------------------------------

/// 手动导入的歌词（本地文件，不联网；来源记为 `manual`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ManualLyrics {
    /// 纯文本歌词（LRC 自动剥离时间戳；`None` = 文件没有可用纯文本）。
    pub plain_lyrics: Option<String>,
    /// 同步歌词（LRC；`None` = 纯文本文件）。
    pub synced_lyrics: Option<String>,
    /// 识别出的格式：`lrc` / `txt`。
    pub format: &'static str,
    /// 非致命说明（不含歌词正文）。
    pub warnings: Vec<String>,
}

impl ManualLyrics {
    /// 是否至少有一种可用文本。
    pub fn is_usable(&self) -> bool {
        self.plain_lyrics.is_some() || self.synced_lyrics.is_some()
    }
}

/// 读取并解析手动导入的 `.lrc`/`.txt` 文件（UTF-8/UTF-16 BOM；≤ 1 MiB）。
pub fn parse_manual_lyrics(path: &Path) -> Result<ManualLyrics, String> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(extension.as_str(), "lrc" | "txt") {
        return Err(format!(
            "只支持手动导入 .lrc / .txt 歌词文件（收到 .{extension}）：{}",
            path.display()
        ));
    }
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("读取歌词文件失败（{}）：{error}", path.display()))?;
    if metadata.len() > MAX_MANUAL_IMPORT_BYTES {
        return Err(format!(
            "歌词文件过大（{} 字节 > {} 字节上限）：{}",
            metadata.len(),
            MAX_MANUAL_IMPORT_BYTES,
            path.display()
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| format!("读取歌词文件失败（{}）：{error}", path.display()))?;
    parse_manual_lyrics_bytes(&bytes)
}

/// 解析手动导入歌词字节（供单测/命令层复用；不落盘、不联网）。
pub fn parse_manual_lyrics_bytes(bytes: &[u8]) -> Result<ManualLyrics, String> {
    if bytes.len() as u64 > MAX_MANUAL_IMPORT_BYTES {
        return Err(format!(
            "歌词内容过大（{} 字节 > {} 字节上限）",
            bytes.len(),
            MAX_MANUAL_IMPORT_BYTES
        ));
    }
    let text = decode_lyrics_text(bytes)?;
    let normalized = normalize_lyrics_text(Some(&text))
        .ok_or_else(|| "歌词内容为空或超过单段上限（256 KiB）".to_string())?;
    let mut warnings = Vec::new();
    let has_timestamps = normalized
        .lines()
        .any(|line| parse_lrc_timestamps(line).is_some());
    if !has_timestamps {
        return Ok(ManualLyrics {
            plain_lyrics: Some(normalized),
            synced_lyrics: None,
            format: "txt",
            warnings,
        });
    }
    let mut plain_lines = Vec::new();
    let mut synced_lines = Vec::new();
    for line in normalized.lines() {
        if let Some(timestamps) = parse_lrc_timestamps(line) {
            synced_lines.push(line.to_string());
            // 纯文本 = 去掉全部前导时间戳后的文本（空行丢弃）。
            let mut remainder = &line[timestamps.end..];
            while let Some(more) = parse_lrc_timestamps(remainder) {
                remainder = &remainder[more.end..];
            }
            let remainder = remainder.trim();
            if !remainder.is_empty() {
                plain_lines.push(remainder.to_string());
            }
        } else if line.trim_start().starts_with('[') {
            // 元数据标签（[ti:] / [ar:] / [offset:] …）只保留在 synced 里。
            synced_lines.push(line.to_string());
        } else if !line.trim().is_empty() {
            plain_lines.push(line.to_string());
        }
    }
    if plain_lines.is_empty() {
        warnings.push("LRC 每行时间戳后没有文本：只有同步歌词".to_string());
    }
    let plain = if plain_lines.is_empty() {
        None
    } else {
        Some(plain_lines.join("\n"))
    };
    Ok(ManualLyrics {
        plain_lyrics: plain,
        synced_lyrics: Some(synced_lines.join("\n")),
        format: "lrc",
        warnings,
    })
}

/// 解码歌词文件文本（UTF-8/UTF-16 BOM；拒绝 NUL/非文本）。
fn decode_lyrics_text(bytes: &[u8]) -> Result<String, String> {
    let text = if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8(rest.to_vec()).map_err(|_| "歌词文件不是合法 UTF-8 文本".to_string())?
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        decode_utf16(rest, true)?
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        decode_utf16(rest, false)?
    } else {
        String::from_utf8(bytes.to_vec()).map_err(|_| {
            "歌词文件不是合法 UTF-8 文本（UTF-16 请保留 BOM；不接受二进制文件）".to_string()
        })?
    };
    if text.contains('\0') {
        return Err("歌词文件含 NUL 字节（疑似二进制文件），已拒绝导入".to_string());
    }
    Ok(text)
}

/// 解码 UTF-16（奇数长度/非法代理项拒绝）。
fn decode_utf16(bytes: &[u8], little_endian: bool) -> Result<String, String> {
    if bytes.len() % 2 != 0 {
        return Err("UTF-16 歌词文件长度为奇数，已拒绝导入".to_string());
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    String::from_utf16(&units).map_err(|_| "UTF-16 歌词文件含非法字符，已拒绝导入".to_string())
}

/// 解析行首 LRC 时间戳（一个或多个 `[mm:ss.xx]`/`[mm:ss]`）。
///
/// 返回**全部**时间戳前缀的字节范围（`[begin, end)`；`begin` 恒为 0）；
/// 行首不是时间戳时返回 `None`（元数据标签 `[ti:]` 不会是时间戳）。
pub fn parse_lrc_timestamps(line: &str) -> Option<std::ops::Range<usize>> {
    let bytes = line.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut cursor = 0usize;
    let mut found = false;
    loop {
        let rest = &bytes[cursor..];
        if rest.first() != Some(&b'[') {
            break;
        }
        // `[` + 1..=3 位数字 + `:` + 1..=2 位数字 + 可选 `.`/`:` + 1..=3 位数字 + `]`
        let mut index = 1usize;
        let minutes_start = index;
        while index < rest.len() && rest[index].is_ascii_digit() && index - minutes_start < 3 {
            index += 1;
        }
        if index == minutes_start || rest.get(index) != Some(&b':') {
            break;
        }
        index += 1;
        let seconds_start = index;
        while index < rest.len() && rest[index].is_ascii_digit() && index - seconds_start < 2 {
            index += 1;
        }
        if index == seconds_start {
            break;
        }
        // 秒必须两位数（LRC 约定 `mm:ss`）。
        let seconds_digits = index - seconds_start;
        if seconds_digits != 2 {
            break;
        }
        if rest.get(index) == Some(&b'.') || rest.get(index) == Some(&b':') {
            index += 1;
            let fraction_start = index;
            while index < rest.len() && rest[index].is_ascii_digit() && index - fraction_start < 3 {
                index += 1;
            }
            if index == fraction_start {
                break;
            }
        }
        if rest.get(index) != Some(&b']') {
            break;
        }
        index += 1;
        cursor += index;
        found = true;
    }
    found.then_some(0..cursor)
}

// 手动导入的候选构造由命令层/流水线完成：候选正文直接来自 [`ManualLyrics`]。

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;
    use std::sync::Arc;

    const GET_JSON: &str = r#"{
        "id": 12345,
        "trackName": "Fixture Song",
        "artistName": "Fixture Artist",
        "albumName": "Fixture Album",
        "duration": 180.0,
        "instrumental": false,
        "plainLyrics": "first line\nsecond line",
        "syncedLyrics": "[00:01.00]first line\n[00:02.50]second line"
    }"#;

    const SEARCH_JSON: &str = r#"[
        {
            "id": 12345,
            "trackName": "Fixture Song",
            "artistName": "Fixture Artist",
            "albumName": "Fixture Album",
            "duration": 180.4,
            "instrumental": false,
            "plainLyrics": "first line\nsecond line",
            "syncedLyrics": "[00:01.00]first line\n[00:02.50]second line"
        },
        {
            "id": 999,
            "trackName": "Fixture Song (Live)",
            "artistName": "Fixture Artist",
            "albumName": "Live Album",
            "duration": 240.0,
            "instrumental": false,
            "plainLyrics": "live line",
            "syncedLyrics": null
        }
    ]"#;

    const INSTRUMENTAL_JSON: &str = r#"{
        "id": 777,
        "trackName": "Fixture Song",
        "artistName": "Fixture Artist",
        "albumName": "Fixture Album",
        "duration": 180.0,
        "instrumental": true,
        "plainLyrics": null,
        "syncedLyrics": null
    }"#;

    const INSTRUMENTAL_OTHER_JSON: &str = r#"{
        "id": 778,
        "trackName": "Interlude (Instrumental)",
        "artistName": "Fixture Artist",
        "albumName": "Fixture Album",
        "duration": 60.0,
        "instrumental": true,
        "plainLyrics": null,
        "syncedLyrics": null
    }"#;

    fn mock_client(mock: Arc<MockTransport>, clock: Arc<TestClock>) -> LrclibClient {
        LrclibClient::with_parts(
            mock,
            LRCLIB_USER_AGENT,
            Duration::from_secs(60),
            clock,
            LRCLIB_MIN_INTERVAL,
        )
    }

    fn fixture_query() -> LrclibQuery {
        LrclibQuery::new("Fixture Song", "Fixture Artist")
            .with_album_name(Some("Fixture Album"))
            .with_duration_secs(Some(180.0))
    }

    fn fixture_track(number: u8) -> LyricsTrackQuery {
        LyricsTrackQuery::new(number)
            .with_title(Some("Fixture Song"))
            .with_artist(Some("Fixture Artist"))
            .with_album(Some("Fixture Album"))
            .with_duration_secs(Some(180.0))
    }

    #[test]
    fn r107_urls_are_exact_and_encoded() {
        let query = fixture_query();
        assert_eq!(
            get_url(&query),
            "https://lrclib.net/api/get?artist_name=Fixture%20Artist&track_name=Fixture%20Song&album_name=Fixture%20Album&duration=180"
        );
        assert_eq!(
            search_url(&query),
            "https://lrclib.net/api/search?track_name=Fixture%20Song&artist_name=Fixture%20Artist&album_name=Fixture%20Album"
        );
        // 无专辑/时长：省略参数（不拼空值）。
        let minimal = LrclibQuery::new("A&B 中文", "歌手");
        assert_eq!(
            get_url(&minimal),
            "https://lrclib.net/api/get?artist_name=%E6%AD%8C%E6%89%8B&track_name=A%26B%20%E4%B8%AD%E6%96%87"
        );
        // 非有限时长被忽略。
        let odd = LrclibQuery::new("Song", "Artist").with_duration_secs(Some(f64::NAN));
        assert!(!get_url(&odd).contains("duration="));
        assert!(LRCLIB_ALLOWLIST.allows_url(&get_url(&query)));
        assert!(!LRCLIB_ALLOWLIST.allows_url("https://evil.test/api/get"));
    }

    #[test]
    fn r107_parse_get_maps_hit_instrumental_no_match_and_bad_json() {
        let hit = parse_get_response(200, GET_JSON.as_bytes());
        match hit {
            LrclibLookup::Hit(record) => {
                assert_eq!(record.id, Some(12345));
                assert_eq!(record.track_name.as_deref(), Some("Fixture Song"));
                assert_eq!(record.sane_duration(), Some(180.0));
                assert!(record.has_lyrics());
                assert!(
                    record
                        .normalized_synced_lyrics()
                        .unwrap()
                        .contains("[00:01.00]")
                );
            }
            other => panic!("应命中：{other:?}"),
        }
        let instrumental = parse_get_response(200, INSTRUMENTAL_JSON.as_bytes());
        match instrumental {
            LrclibLookup::Hit(record) => {
                assert!(record.instrumental);
                assert!(!record.has_lyrics());
                assert_eq!(record.normalized_plain_lyrics(), None);
            }
            other => panic!("instrumental 应命中：{other:?}"),
        }
        assert_eq!(parse_get_response(404, b""), LrclibLookup::NoMatch);
        assert_eq!(
            parse_get_response(500, b"oops"),
            LrclibLookup::Server { status: 500 }
        );
        let malformed = parse_get_response(200, b"<html>not json</html>");
        assert!(matches!(malformed, LrclibLookup::Malformed { .. }));
        // 错误消息不得包含响应正文。
        if let LrclibLookup::Malformed { message } = malformed {
            assert!(!message.contains("not json"));
        }
        // 空对象（缺 id/trackName）视为格式异常，不伪造命中。
        assert!(matches!(
            parse_get_response(200, b"{}"),
            LrclibLookup::Malformed { .. }
        ));
    }

    #[test]
    fn r107_parse_search_maps_rows_and_empty() {
        match parse_search_response(200, SEARCH_JSON.as_bytes()) {
            LrclibSearch::Found(records) => {
                assert_eq!(records.len(), 2);
                assert_eq!(records[0].id, Some(12345));
                assert_eq!(records[1].id, Some(999));
            }
            other => panic!("应解析出搜索结果：{other:?}"),
        }
        assert_eq!(parse_search_response(200, b"[]"), LrclibSearch::Empty);
        assert_eq!(parse_search_response(404, b""), LrclibSearch::Empty);
        assert!(matches!(
            parse_search_response(200, b"{}"),
            LrclibSearch::Malformed { .. }
        ));
    }

    #[test]
    fn r107_client_uses_ua_allowlist_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(GET_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone());
        let gate = HttpGate::never();
        let (outcome, stale) = client.get_with(&fixture_query(), &gate);
        assert!(matches!(outcome, LrclibLookup::Hit(_)), "{outcome:?}");
        assert!(stale.is_none());
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, get_url(&fixture_query()));
        assert_eq!(
            requests[0].headers[0],
            ("User-Agent".to_string(), LRCLIB_USER_AGENT.to_string())
        );
        assert_eq!(
            requests[0].headers[1],
            ("Accept".to_string(), LRCLIB_ACCEPT.to_string())
        );
        assert!(requests[0].headers[0].1.contains("personal use"));

        // 缓存命中：不再发请求。
        let (cached, _) = client.get_with(&fixture_query(), &gate);
        assert!(matches!(cached, LrclibLookup::Hit(_)));
        assert_eq!(mock.request_count(), 1);
        assert_eq!(client.cache_len(), 1);
    }

    #[test]
    fn r107_client_retries_rate_limit_with_bounded_attempts() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(429);
        mock.push_status(429);
        mock.push_json(GET_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let gate = HttpGate::never();
        let (outcome, _) = client.get_with(&fixture_query(), &gate);
        assert!(matches!(outcome, LrclibLookup::Hit(_)), "{outcome:?}");
        assert_eq!(mock.request_count(), 3, "429 应有界重试到第 3 次成功");
    }

    #[test]
    fn r107_client_server_error_after_bounded_retries() {
        let mock = Arc::new(MockTransport::new());
        for _ in 0..3 {
            mock.push_status(500);
        }
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let (outcome, _) = client.get_with(&fixture_query(), &HttpGate::never());
        assert_eq!(outcome, LrclibLookup::Server { status: 500 });
        assert_eq!(mock.request_count(), 3, "元数据类查询最多 3 次尝试");
    }

    #[test]
    fn r107_network_failure_falls_back_to_stale_cache() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone());
        mock.push_json(GET_JSON);
        let (first, stale) = client.get_with(&fixture_query(), &HttpGate::never());
        assert!(first.is_deterministic());
        assert!(stale.is_none());
        clock.advance(Duration::from_secs(2 * 60 * 60));
        for _ in 0..3 {
            mock.push_error("offline");
        }
        let (fallback, age) = client.get_with(&fixture_query(), &HttpGate::never());
        assert!(matches!(fallback, LrclibLookup::Hit(_)), "{fallback:?}");
        let age = age.expect("应带过期缓存年龄");
        assert!(age >= Duration::from_secs(2 * 60 * 60));
    }

    #[test]
    fn r107_lookup_track_exact_hit_builds_usable_candidates() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(GET_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let report = client.lookup_track(&fixture_track(3), &HttpGate::never());
        assert_eq!(report.status, LyricsLookupStatus::Found);
        assert_eq!(report.number, 3);
        assert_eq!(report.candidates.len(), 1);
        let candidate = &report.candidates[0];
        assert_eq!(candidate.source, LYRICS_SOURCE_LRCLIB);
        assert_eq!(candidate.lrclib_id, Some(12345));
        assert!(candidate.has_plain && candidate.has_synced);
        assert!(candidate.usable());
        assert_eq!(candidate.match_kind, LYRICS_MATCH_EXACT);
        assert!(candidate.score > 0);
        assert!(
            candidate
                .plain_lyrics
                .as_deref()
                .unwrap()
                .contains("first line")
        );
        // 精确命中不需要再搜索。
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn r107_lookup_track_falls_back_to_search_and_ranks_candidates() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        mock.push_json(SEARCH_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let report = client.lookup_track(&fixture_track(1), &HttpGate::never());
        assert_eq!(report.status, LyricsLookupStatus::Found);
        assert_eq!(mock.request_count(), 2, "get 未命中后再 search");
        assert_eq!(report.candidates.len(), 2);
        // 精确曲名 + 时长接近的候选排在前面。
        assert_eq!(report.candidates[0].lrclib_id, Some(12345));
        assert_eq!(report.candidates[0].match_kind, LYRICS_MATCH_SEARCH);
        assert_eq!(report.candidates[1].lrclib_id, Some(999));
        assert!(
            report.candidates[0].score > report.candidates[1].score,
            "候选必须按匹配分降序：{:?}",
            report.candidates
        );
    }

    #[test]
    fn r107_lookup_track_instrumental_is_reported_without_lyrics() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(INSTRUMENTAL_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let report = client.lookup_track(&fixture_track(2), &HttpGate::never());
        assert_eq!(report.status, LyricsLookupStatus::Instrumental);
        assert_eq!(report.candidates.len(), 1);
        assert!(report.candidates[0].instrumental_only());
        assert!(report.candidates[0].plain_lyrics.is_none());
        assert!(report.candidates[0].synced_lyrics.is_none());
        assert_eq!(mock.request_count(), 1, "纯音乐无需再搜索");
    }

    #[test]
    fn r107_lookup_track_empty_search_is_not_found() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        mock.push_json("[]");
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let report = client.lookup_track(&fixture_track(1), &HttpGate::never());
        assert_eq!(report.status, LyricsLookupStatus::NotFound);
        assert!(report.candidates.is_empty());
    }

    #[test]
    fn r107_lookup_track_offline_is_non_blocking_and_reports_reason() {
        let mock = Arc::new(MockTransport::new());
        for _ in 0..3 {
            mock.push_timeout("timeout");
        }
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let report = client.lookup_track(&fixture_track(1), &HttpGate::never());
        assert_eq!(report.status, LyricsLookupStatus::Offline);
        assert!(report.candidates.is_empty());
        let message = report.message.unwrap_or_default();
        assert!(
            message.contains("网络") || message.contains("timeout"),
            "{message}"
        );
        assert_eq!(mock.request_count(), 3);
    }

    #[test]
    fn r107_lookup_track_skips_without_title_or_artist() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let no_title = LyricsTrackQuery::new(1).with_artist(Some("Artist"));
        assert_eq!(
            client.lookup_track(&no_title, &HttpGate::never()).status,
            LyricsLookupStatus::Skipped
        );
        let no_artist = LyricsTrackQuery::new(2).with_title(Some("Song"));
        assert_eq!(
            client.lookup_track(&no_artist, &HttpGate::never()).status,
            LyricsLookupStatus::Skipped
        );
        assert_eq!(mock.request_count(), 0, "输入不足不得发请求");
    }

    #[test]
    fn r107_lookup_track_cancelled_gate_makes_no_request() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let is_cancelled = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = HttpGate::new(&is_cancelled, None);
        let report = client.lookup_track(&fixture_track(1), &gate);
        assert_eq!(report.status, LyricsLookupStatus::Offline);
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
    }

    #[test]
    fn r107_lookup_album_covers_all_tracks_and_keeps_order() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(GET_JSON);
        mock.push_json(INSTRUMENTAL_OTHER_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock);
        let second = LyricsTrackQuery::new(2)
            .with_title(Some("Interlude (Instrumental)"))
            .with_artist(Some("Fixture Artist"))
            .with_album(Some("Fixture Album"))
            .with_duration_secs(Some(60.0));
        let queries = vec![fixture_track(1), second];
        let report = client.lookup_album(&queries, &HttpGate::never());
        assert_eq!(report.tracks.len(), 2);
        assert_eq!(report.tracks[0].number, 1);
        assert_eq!(report.tracks[0].status, LyricsLookupStatus::Found);
        assert_eq!(report.tracks[1].number, 2);
        assert_eq!(report.tracks[1].status, LyricsLookupStatus::Instrumental);
        assert_eq!(report.found_count(), 1);
        assert!(!report.summary_line().is_empty());
    }

    #[test]
    fn r107_manual_import_parses_lrc_and_txt() {
        let lrc =
            "[ti:Fixture]\n[ar:Artist]\n[00:01.00][00:03.00]first line\n[00:02.00]second line\n";
        let parsed = parse_manual_lyrics_bytes(lrc.as_bytes()).expect("LRC 应解析");
        assert_eq!(parsed.format, "lrc");
        assert!(
            parsed
                .plain_lyrics
                .as_deref()
                .unwrap()
                .contains("first line")
        );
        assert!(
            parsed
                .plain_lyrics
                .as_deref()
                .unwrap()
                .contains("second line")
        );
        assert!(
            parsed
                .synced_lyrics
                .as_deref()
                .unwrap()
                .contains("[00:02.00]second line")
        );
        // 元数据标签不得混进 plain。
        assert!(
            !parsed
                .plain_lyrics
                .as_deref()
                .unwrap()
                .contains("ti:Fixture")
        );

        let txt = "第一行\r\n第二行\r\n";
        let parsed = parse_manual_lyrics_bytes(txt.as_bytes()).expect("TXT 应解析");
        assert_eq!(parsed.format, "txt");
        assert_eq!(parsed.plain_lyrics.as_deref(), Some("第一行\n第二行"));
        assert!(parsed.synced_lyrics.is_none());
        assert!(parsed.is_usable());
    }

    #[test]
    fn r107_manual_import_supports_utf16_bom() {
        let text = "[00:01.00]测试歌词";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let parsed = parse_manual_lyrics_bytes(&bytes).expect("UTF-16LE 应解析");
        assert_eq!(parsed.format, "lrc");
        assert!(parsed.synced_lyrics.unwrap().contains("测试歌词"));
    }

    #[test]
    fn r107_manual_import_rejects_binary_and_empty() {
        assert!(parse_manual_lyrics_bytes(b"line\0binary").is_err());
        assert!(parse_manual_lyrics_bytes(b"").is_err());
        let path = std::env::temp_dir().join(format!(
            "blushift-r107-lyrics-{}-binary.lrc",
            std::process::id()
        ));
        std::fs::write(&path, b"abc").expect("写临时文件");
        assert!(parse_manual_lyrics(&path.with_extension("exe")).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn r107_manual_import_parses_real_lrc_file() {
        let path =
            std::env::temp_dir().join(format!("blushift-r107-import-{}.lrc", std::process::id()));
        std::fs::write(&path, "[00:01.00]line one\n").expect("写临时 lrc");
        let parsed = parse_manual_lyrics(&path).expect("应读取 LRC 文件");
        assert_eq!(parsed.format, "lrc");
        assert_eq!(parsed.plain_lyrics.as_deref(), Some("line one"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn r107_stale_marker_is_used_for_stale_candidates() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone());
        mock.push_json(GET_JSON);
        let gate = HttpGate::never();
        let _ = client.get_with(&fixture_query(), &gate);
        clock.advance(Duration::from_secs(2 * 60 * 60));
        for _ in 0..3 {
            mock.push_error("offline");
        }
        let report = client.lookup_track(&fixture_track(1), &gate);
        // get 失败后回退过期缓存 → 仍为 Found，但 message 标注 stale。
        assert_eq!(report.status, LyricsLookupStatus::Found);
        assert!(
            report
                .message
                .as_deref()
                .unwrap_or_default()
                .contains(crate::cd::online::cache::STALE_CACHE_MARKER),
            "{:?}",
            report.message
        );
    }

    #[test]
    fn r107_lrc_timestamp_parser_is_strict() {
        assert!(parse_lrc_timestamps("[00:01.00]text").is_some());
        assert!(parse_lrc_timestamps("[1:02]text").is_some());
        assert!(
            parse_lrc_timestamps("[00:01.00][00:02.00]text").is_some_and(|range| range.end == 20)
        );
        assert!(parse_lrc_timestamps("[ti:title]").is_none());
        assert!(parse_lrc_timestamps("[00:1.00]text").is_none());
        assert!(parse_lrc_timestamps("text [00:01.00]").is_none());
    }
}
