//! CD「在线校验/元数据层」（R22）：AccurateRip + MusicBrainz + Cover Art Archive，
//! 可选 CTDB verify。
//!
//! ## 分层
//!
//! ```text
//! check_disc_online()          ← 编排：AR / MB 独立降级、封面、缓存
//!   ├─ AccurateRipClient       ← https→http 回退、13+9N 二进制解析、v1/v2 匹配
//!   ├─ MusicBrainzClient       ← discid JSON、≥1.1s 串行限流、release 筛选建议
//!   ├─ CoverArtClient          ← release JSON、front/1200 封面字节
//!   └─ CtdbClient (可选)       ← lookup2 XML、CTDBID verify（不 repair）
//!        └─ HttpTransport trait ← UreqTransport（生产）/ MockTransport（单测）
//! ```
//!
//! ## 硬性约束（本任务）
//!
//! - **单测零网络**：所有协议客户端只依赖 [`HttpTransport`]；单测注入
//!   [`http::MockTransport`]（`#[cfg(test)]`）返回预置字节，`cargo test --lib`
//!   不会建立任何 socket；
//! - **不阻塞抓轨**：在线查询是「尽力而为」的旁路；离线/超时/服务器错误都返回
//!   明确的 `Offline/Unavailable/Error` 枚举，调用方直接写 log
//!   `AccurateRip: not checked (offline)`，绝不把网络失败当「坏 rip」；
//! - **可取消、有总时限**：抓轨取消闭包传入 [`HttpGate`]；每次真实请求前检查，
//!   取消/超预算立即返回「未校验」（R85 W3）。单次请求的 connect/总体超时也已
//!   收紧（连接 8 s；JSON 总体 20 s；封面 15 s），且 AccurateRip 超时失败不再
//!   https→http 二次等待；
//! - **响应体有界**：JSON/XML/二进制响应 ≤ [`MAX_JSON_RESPONSE_BYTES`]（1 MiB），
//!   封面图片 ≤ [`MAX_COVER_RESPONSE_BYTES`]（10 MiB），超限返回
//!   `CD_ONLINE_RESPONSE_TOO_LARGE`（R85 W4）；
//! - **重定向安全（R100）**：元数据/封面/平台请求统一经
//!   [`get_with_retry_allowed`]（`RetryPolicy::metadata()` + 来源 [`HostAllowlist`]）；
//!   请求 URL 与重定向**最终 URL** 都校验，跨域 → `CD_ONLINE_REDIRECT_REJECTED`；
//! - **缓存**：[`cache::MemoryCache`] 按 key + TTL 缓存确定性结果（默认 24 h），
//!   网络/服务器失败时各客户端回退**过期缓存**（[`cache::MemoryCache::get_ignore_ttl`]）
//!   并在报告 `message` 里带 [`cache::STALE_CACHE_MARKER`]；抓轨编排层用
//!   [`DiscOnlineReport::stale_fallback_warnings`] 转成 warnings/log（R85 W2）；
//!   AccurateRip 的 2xx HTML 错误页/空响应属于「响应异常」→ `Malformed`（未校验），
//!   不缓存、不当作未收录，下次查询可重试；
//! - **AudioRip 与 MB 相互独立**：AR 查询失败不影响 MB 查询（反之亦然），
//!   封面查询仅在拿到 release MBID 时执行。
//!
//! ## User-Agent
//!
//! MusicBrainz 要求 UA 含可联系信息；[`DEFAULT_USER_AGENT`] 是内置默认值，
//! 产品接入时应通过 [`OnlineConfig::user_agent`] 改成真实项目地址/邮箱。
//!
//! ## 真实网络测试
//!
//! 带 `#[ignore]` 的 `live_*` 测试默认不跑；需要真实网络时显式执行并设置
//! `BLUSHIFT_ONLINE_TEST=1`（否则测试内部直接 return，不联网）：
//!
//! ```text
//! BLUSHIFT_ONLINE_TEST=1 cargo test --lib -- --ignored cd::online
//! ```

// 在线层是面向后续集成（命令层/编排层）的协议 API：公开类型/重导出当前只有
// 测试使用，`cd::mod` 已统一 `allow(dead_code)`；这里再放开 unused_imports，
// 避免为“暂时未接入”的重导出逐个加 allow。
#![allow(unused_imports)]

pub mod accuraterip;
pub mod cache;
pub mod clock;
pub mod coverart;
pub mod ctdb;
pub mod discogs;
pub mod http;
pub mod itunes;
pub mod lrclib;
pub mod lyrics_settings;
pub mod metadata;
pub mod metadata_settings;
pub mod musicbrainz;
pub mod platform;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cd::crc::ArChecksums;
use crate::cd::ids::{self, AccurateRipIds};
use crate::cd::toc::Toc;

pub use accuraterip::{
    AccurateRipClient, ArDatabase, ArLookup, ArMatchReport, ArNotListedReason, ArRecord,
    ArTrackChecksums, ArTrackMatch, accuraterip_urls, match_frame450, match_tracks,
    parse_accuraterip_binary,
};
pub use cache::{
    CachedValue, DEFAULT_CACHE_CAPACITY, DEFAULT_CACHE_TTL, MemoryCache, STALE_CACHE_MARKER,
    is_stale_cache_note, stale_cache_note,
};
pub use clock::{MonotonicClock, RateLimiter, SharedClock, SystemClock};
pub use coverart::{CaaImage, CaaLookup, CaaRelease, CoverArtClient, CoverFetch};
pub use ctdb::{CtdbClient, CtdbEntry, CtdbLookup, CtdbResponse, CtdbVerdict};
pub use discogs::{
    DISCOGS_ATTRIBUTION, DISCOGS_MIN_INTERVAL, DiscogsClient, DiscogsIdentifier, DiscogsImage,
    DiscogsLookup, DiscogsRelease, DiscogsReleaseLookup, DiscogsSearchCriteria,
    DiscogsSearchResponse, DiscogsSearchResult, DiscogsTrack, is_valid_release_id,
    parse_duration_ms, parse_release_response, parse_search_response as parse_discogs_search,
    release_url as discogs_release_url, search_result_candidate, search_url as discogs_search_url,
    split_search_title,
};
pub use http::{
    BUDGET_EXHAUSTED_CODE, CANCELLED_CODE, CHECKSUM_MISMATCH_CODE, COVER_ART_ARCHIVE_ALLOWLIST,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_COVER_REQUEST_TIMEOUT, DEFAULT_REQUEST_TIMEOUT,
    DISCOGS_ALLOWLIST, HostAllowlist, HttpError, HttpErrorKind, HttpGate, HttpResponse,
    HttpTransport, ITUNES_ALLOWLIST, MAX_COVER_RESPONSE_BYTES, MAX_JSON_RESPONSE_BYTES,
    MUSICBRAINZ_ALLOWLIST, NETEASE_PAGE_ALLOWLIST, NETWORK_FAILURE_CODE, NOT_IN_DATABASE_CODE,
    OnlineDiagnostics, OnlineFailureKind, PLATFORM_IMAGE_ALLOWLIST, RATE_LIMITED_CODE,
    REDIRECT_REJECTED_CODE, RESPONSE_TOO_LARGE_CODE, RetryPolicy, SERVER_ERROR_CODE,
    SPOTIFY_OEMBED_ALLOWLIST, SharedTransport, TIMEOUT_CODE, TRANSPORT_ERROR_CODE,
    UNVERIFIED_OFFLINE_CODE, UreqTransport, VerificationOutcome, ensure_final_url_allowed,
    get_with_retry, get_with_retry_allowed, host_of,
};
pub use itunes::{
    ITUNES_DEFAULT_STOREFRONT, ITUNES_MIN_INTERVAL, ItunesArtwork, ItunesClient, ItunesEntity,
    ItunesLookup, ItunesResult, ItunesSearchResponse, artwork_url_1000, artwork_url_with_size,
    collection_candidate_from_results, fetch_artwork, find_track_result, is_valid_itunes_id,
    is_valid_storefront, is_valid_upc, lookup_upc_url, lookup_url, parse_search_response,
    search_url, tracks_from_results,
};
pub use lrclib::{
    LRCLIB_ACCEPT, LRCLIB_ALLOWLIST, LRCLIB_BASE_URL, LRCLIB_MAX_CANDIDATES, LRCLIB_MIN_INTERVAL,
    LRCLIB_USER_AGENT, LYRICS_LOOKUP_BUDGET, LYRICS_MATCH_EXACT, LYRICS_MATCH_SEARCH,
    LYRICS_SOURCE_LRCLIB, LYRICS_SOURCE_MANUAL, LrclibClient, LrclibLookup, LrclibQuery,
    LrclibRecord, LrclibSearch, LyricsAlbumReport, LyricsCandidate, LyricsLookupStatus,
    LyricsTrackQuery, LyricsTrackReport, MAX_LYRICS_TEXT_BYTES, MAX_MANUAL_IMPORT_BYTES,
    MAX_QUERY_LEN, ManualLyrics, get_url as lrclib_get_url, normalize_lyrics_text,
    parse_get_response as parse_lrclib_get, parse_lrc_timestamps, parse_manual_lyrics,
    parse_manual_lyrics_bytes, parse_search_response as parse_lrclib_search,
    search_url as lrclib_search_url,
};
pub use lyrics_settings::{
    LYRICS_LEGAL_NOTICE, LYRICS_SETTINGS_FILE_NAME, LYRICS_SETTINGS_SCHEMA, LYRICS_SOURCE_LABEL,
    LyricsMode, LyricsSettings, LyricsSettingsError, LyricsSettingsUpdate,
    load_for_env as load_lyrics_settings_for_env, load_settings as load_lyrics_settings,
    save_settings as save_lyrics_settings, settings_path as lyrics_settings_path,
    update_for_env as update_lyrics_settings,
};
pub use metadata::{
    CandidateKind, DiscMetadataReport, MetadataCandidate, MetadataCover, MetadataRelease,
    MetadataSearchReport, MetadataSource, MetadataSourceStatus, MetadataTrack, build_search_query,
    clamp_lookup_timeout, fetch_image_bytes, image_dimensions, image_mime, merge_candidates,
    normalize_search_query, rank_candidates,
};
pub use metadata_settings::{
    AUTO_LOOKUP_TIMEOUT, CdMetadataSettings, CdMetadataSettingsUpdate, DEFAULT_ITUNES_STOREFRONT,
    METADATA_SETTINGS_FILE_NAME, METADATA_SETTINGS_SCHEMA, MetadataSettingsError,
    load_for_env as load_metadata_settings_for_env, load_settings as load_metadata_settings,
    normalize_source_priority, normalize_storefront, save_settings as save_metadata_settings,
    settings_path as metadata_settings_path, system_storefront,
    update_for_env as update_metadata_settings,
};
pub use musicbrainz::{
    MB_MIN_INTERVAL, MbDiscidLookup, MbDiscidResult, MbRelease, MbReleaseDetail, MbReleaseLookup,
    MbReleaseSuggestion, MusicBrainzClient, is_valid_mbid, rank_releases,
};
pub use platform::{
    MAX_HTML_RESPONSE_BYTES, NETEASE_PAGE_USER_AGENT, PLATFORM_MIN_INTERVAL, PlatformClient,
    PlatformFetch, PlatformUrl, SpotifyKind, SpotifyOembed, classify_platform_url, extract_json_ld,
    extract_meta, image_host_note, is_allowed_image_url, netease_song_candidate,
    parse_iso8601_duration_ms, parse_netease_song_page, parse_spotify_oembed, spotify_oembed_url,
};

/// 内置默认 User-Agent（MusicBrainz 要求含联系信息）。
///
/// 产品接入应通过 [`OnlineConfig::user_agent`] 覆盖为真实项目地址/邮箱。
pub const DEFAULT_USER_AGENT: &str = concat!(
    "Blushift/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/blushift-suite)"
);

/// 一次「无盘在线校验」（AR + MB + 封面）的总时间预算（默认 90 s，可配置）。
///
/// R88：为覆盖 AR/CTDB 最多 5 次尝试（指数退避约 0.5→4 s + 抖动）与单次请求
/// 超时，预算从 25 s 放宽到 90 s；仍由 [`HttpGate`] 在每次请求/退避前检查，
/// 取消或预算耗尽立即停止（绝不无限等待）。单测可注入更短预算。
pub const DEFAULT_CHECK_BUDGET: Duration = Duration::from_secs(90);

/// 在线层配置。
///
/// **`Debug` 手工实现**：`discogs_token` 只输出 `<redacted>`（设置/日志脱敏）。
#[derive(Clone, PartialEq, Eq)]
pub struct OnlineConfig {
    /// 所有请求的 User-Agent（MusicBrainz 要求含联系方式）。
    pub user_agent: String,
    /// MusicBrainz 串行请求最小间隔（默认 1.1 s，官方 1 req/s 留余量）。
    pub mb_min_interval: Duration,
    /// 确定性查询结果缓存 TTL（默认 24 h）。
    pub cache_ttl: Duration,
    /// HTTP 连接超时（默认 8 s；JSON/封面共用）。
    pub connect_timeout: Duration,
    /// HTTP 整请求超时（默认 20 s，含读取响应体；JSON/XML/二进制协议）。
    pub request_timeout: Duration,
    /// 封面图片整请求超时（默认 15 s；图片通常很快，离线时尽快放弃）。
    pub cover_request_timeout: Duration,
    /// 单次「无盘在线校验」的总时间预算（默认 25 s）。
    ///
    /// 每次真实请求前检查；预算用尽后不再发起新请求（AR/MB/CTDB 串行时不会
    /// 叠加出 40–60 s+ 的离线等待）。
    pub check_budget: Duration,
    /// AccurateRip 是否 https 失败回退 http（默认 true）。
    pub ar_https_fallback: bool,
    /// Discogs 个人 token（R90；只用于 `Authorization: Discogs token=…`，**不写日志**）。
    pub discogs_token: Option<String>,
    /// Discogs 串行请求最小间隔（认证 60 次/分 → 默认 1.1 s）。
    pub discogs_min_interval: Duration,
    /// iTunes 串行请求最小间隔（约 20 次/分 → 默认 3.1 s）。
    pub itunes_min_interval: Duration,
    /// iTunes storefront（小写两位国家码；默认 `us`，设置层按系统区域覆盖）。
    pub itunes_storefront: String,
    /// iTunes 是否作为封面候选（默认 true；仍需 fetchCover + 用户确认）。
    pub itunes_cover_candidates: bool,
    /// R107：LRCLIB 串行请求最小间隔（社区服务，默认 1.1 s；测试可设更短）。
    pub lrclib_min_interval: Duration,
}

impl std::fmt::Debug for OnlineConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OnlineConfig")
            .field("user_agent", &self.user_agent)
            .field("mb_min_interval", &self.mb_min_interval)
            .field("cache_ttl", &self.cache_ttl)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("cover_request_timeout", &self.cover_request_timeout)
            .field("check_budget", &self.check_budget)
            .field("ar_https_fallback", &self.ar_https_fallback)
            .field(
                "discogs_token",
                &self.discogs_token.as_ref().map(|_| "<redacted>"),
            )
            .field("discogs_min_interval", &self.discogs_min_interval)
            .field("itunes_min_interval", &self.itunes_min_interval)
            .field("itunes_storefront", &self.itunes_storefront)
            .field("itunes_cover_candidates", &self.itunes_cover_candidates)
            .field("lrclib_min_interval", &self.lrclib_min_interval)
            .finish()
    }
}

impl Default for OnlineConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            mb_min_interval: MB_MIN_INTERVAL,
            cache_ttl: DEFAULT_CACHE_TTL,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            cover_request_timeout: DEFAULT_COVER_REQUEST_TIMEOUT,
            check_budget: DEFAULT_CHECK_BUDGET,
            ar_https_fallback: true,
            discogs_token: None,
            discogs_min_interval: Duration::from_millis(1_100),
            itunes_min_interval: itunes::ITUNES_MIN_INTERVAL,
            itunes_storefront: itunes::ITUNES_DEFAULT_STOREFRONT.to_owned(),
            itunes_cover_candidates: true,
            lrclib_min_interval: lrclib::LRCLIB_MIN_INTERVAL,
        }
    }
}

impl OnlineConfig {
    /// 默认配置。
    pub fn new() -> Self {
        Self::default()
    }

    /// 覆盖 User-Agent（builder 风格）。
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// 覆盖 MusicBrainz 最小请求间隔（builder 风格；测试可设更短）。
    pub fn with_mb_min_interval(mut self, interval: Duration) -> Self {
        self.mb_min_interval = interval;
        self
    }

    /// R88：覆盖在线校验总预算（默认 90 s；测试/特殊场景可调）。
    pub fn with_check_budget(mut self, budget: Duration) -> Self {
        self.check_budget = budget;
        self
    }
}

/// `check_disc_online` 的可选开关。
#[derive(Debug, Clone)]
pub struct OnlineCheckOptions {
    /// 是否查询 AccurateRip。
    pub include_accurate_rip: bool,
    /// 是否查询 MusicBrainz。
    pub include_musicbrainz: bool,
    /// 是否下载 Cover Art Archive 封面（需要 release MBID）。
    pub fetch_cover_art: bool,
    /// 指定封面 release MBID（`None` = 用 MusicBrainz 最佳候选）。
    pub cover_release_mbid: Option<String>,
}

impl Default for OnlineCheckOptions {
    fn default() -> Self {
        Self {
            include_accurate_rip: true,
            include_musicbrainz: true,
            fetch_cover_art: true,
            cover_release_mbid: None,
        }
    }
}

impl OnlineCheckOptions {
    /// 默认开关。
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定封面 release MBID（builder 风格）。
    pub fn with_cover_release_mbid(mut self, mbid: impl Into<String>) -> Self {
        self.cover_release_mbid = Some(mbid.into());
        self
    }
}

/// 用户显式选择的候选（R89：切换候选后重新获取曲目/封面）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataSelection {
    /// 来源。
    pub source: MetadataSource,
    /// 来源内 id（MBID / Discogs release id / iTunes collectionId|trackId …）。
    pub id: String,
    /// 候选类型（R91：iTunes 单曲候选需要知道按 trackId 还是 collectionId 取详情）。
    pub kind: CandidateKind,
}

impl MetadataSelection {
    /// 构造 album/release 选择。
    pub fn new(source: MetadataSource, id: impl Into<String>) -> Self {
        Self {
            source,
            id: id.into(),
            kind: CandidateKind::Release,
        }
    }

    /// 指定候选类型（builder 风格；R91 单曲候选）。
    pub fn with_kind(mut self, kind: CandidateKind) -> Self {
        self.kind = kind;
        self
    }
}

/// 多源元数据查询选项（R89–R92）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataLookupOptions {
    /// 是否下载封面（用户「抓取封面」开关；关闭时封面字段为 `None`）。
    pub fetch_cover: bool,
    /// 文本搜索上下文（CD-TEXT/用户输入；`None` = 由 MB 最佳候选推导）。
    pub search_query: Option<String>,
    /// 是否查询 Discogs（R90；需要 token，设置层控制）。
    pub include_discogs: bool,
    /// 是否查询 iTunes（R91）。
    pub include_itunes: bool,
    /// 来源优先级（默认 MusicBrainz 优先）。
    pub source_priority: Vec<MetadataSource>,
    /// 用户显式选择的候选（`None` = 默认最佳候选）。
    pub selection: Option<MetadataSelection>,
}

impl Default for MetadataLookupOptions {
    fn default() -> Self {
        Self {
            fetch_cover: true,
            search_query: None,
            include_discogs: false,
            include_itunes: true,
            source_priority: MetadataSource::default_priority(),
            selection: None,
        }
    }
}

impl MetadataLookupOptions {
    /// 默认选项（抓封面 / 默认优先级 / 无显式选择）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定显式选择（builder 风格）。
    pub fn with_selection(mut self, selection: MetadataSelection) -> Self {
        self.selection = Some(selection);
        self
    }

    /// 指定文本搜索上下文（builder 风格）。
    pub fn with_search_query(mut self, query: Option<String>) -> Self {
        self.search_query = query;
        self
    }
}

/// AccurateRip 校验状态（面向 log/UI 的归一化枚举）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArStatus {
    /// 全部音频轨 verified。
    Verified,
    /// 部分轨 verified。
    Partial,
    /// 数据库有记录但所有轨都不匹配。
    NotVerified,
    /// 数据库未收录（仅 HTTP 404）。
    NotListed,
    /// 传输错误（离线/超时）：未校验。
    Offline,
    /// 服务器错误/响应异常（含 2xx HTML 错误页、空响应、非法二进制）：未校验。
    Error,
    /// 未执行（无音频轨 / Disc ID 无法计算（如 `InvalidToc`）/ 本地 CRC 数量
    /// 不匹配 / 配置关闭）。
    NotChecked,
}

impl ArStatus {
    /// 中文标签（log 用）。
    pub fn label(self) -> &'static str {
        match self {
            ArStatus::Verified => "accurately ripped",
            ArStatus::Partial => "partially accurate",
            ArStatus::NotVerified => "cannot be verified as accurate",
            ArStatus::NotListed => "not in database",
            ArStatus::Offline => "not checked (offline)",
            ArStatus::Error => "not checked (server error)",
            ArStatus::NotChecked => "not checked",
        }
    }

    /// 是否 verified。
    pub fn is_verified(self) -> bool {
        self == ArStatus::Verified
    }
}

/// AccurateRip 部分报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArReport {
    /// 归一化状态。
    pub status: ArStatus,
    /// 由 TOC 算出的 AR disc id（未算出为 `None`）。
    pub ids: Option<AccurateRipIds>,
    /// 逐轨匹配明细（未匹配时为 `None`）。
    pub matches: Option<ArMatchReport>,
    /// 原因/错误描述。
    pub message: Option<String>,
}

impl ArReport {
    /// R88：归一化校验结论（UI/日志徽标；严格区分「未收录/网络失败/校验不通过」）。
    ///
    /// - `Verified` → 绿；`Partial` → 黄（部分轨通过）；
    /// - `NotListed` → 灰「数据库未收录，无法校验」（仅 HTTP 404）；
    /// - `Offline` → 黄「未校验（网络）」；`Error` → 黄「未校验（服务器/响应异常）」；
    /// - `NotVerified` → 红「校验不通过（CRC 不一致）」；
    /// - 过期缓存回退（message 带 [`STALE_CACHE_MARKER`]）单独由
    ///   [`DiscOnlineReport::stale_fallback_warnings`] 标注，不篡改已缓存结论。
    pub fn outcome(&self) -> VerificationOutcome {
        match self.status {
            ArStatus::Verified => VerificationOutcome::Verified,
            ArStatus::Partial => VerificationOutcome::Partial,
            ArStatus::NotVerified => VerificationOutcome::ChecksumMismatch,
            ArStatus::NotListed => VerificationOutcome::NotInDatabase,
            ArStatus::Offline | ArStatus::Error => {
                VerificationOutcome::from_failure(self.query_failure())
            }
            ArStatus::NotChecked => VerificationOutcome::NotChecked,
        }
    }

    fn query_failure(&self) -> OnlineFailureKind {
        self.message
            .as_deref()
            .and_then(OnlineFailureKind::from_message)
            .unwrap_or(if self.status == ArStatus::Offline {
                OnlineFailureKind::NetworkFailure
            } else {
                OnlineFailureKind::ServerError
            })
    }

    /// 稳定错误码（仅失败/未校验状态有值）。
    pub fn failure_code(&self) -> Option<&'static str> {
        match self.status {
            ArStatus::NotListed => Some(NOT_IN_DATABASE_CODE),
            ArStatus::NotVerified => Some(CHECKSUM_MISMATCH_CODE),
            ArStatus::Offline | ArStatus::Error => Some(self.query_failure().code()),
            ArStatus::Verified | ArStatus::Partial | ArStatus::NotChecked => None,
        }
    }

    /// 可复制诊断（网络失败等带 `[CODE] stage=AR; host=…; attempts=…` 的完整文案）。
    pub fn diagnostics(&self) -> Option<&str> {
        self.message
            .as_deref()
            .filter(|message| OnlineFailureKind::from_message(message).is_some())
    }

    /// 一行摘要（log/UI 直接用）。
    ///
    /// **过期缓存回退**（message 带 [`STALE_CACHE_MARKER`]）会追加到**所有**状态
    /// 之后（包括 verified），否则「离线回退的旧结果」看起来和新鲜结论一样。
    pub fn summary_line(&self) -> String {
        let base = match (&self.status, &self.matches) {
            (ArStatus::Verified | ArStatus::Partial | ArStatus::NotVerified, Some(matches)) => {
                format!("AccurateRip: {}", matches.summary_line())
            }
            (_, Some(matches)) => format!(
                "AccurateRip: {} ({})",
                self.status.label(),
                matches.summary_line()
            ),
            _ => match &self.message {
                Some(message) => format!("AccurateRip: {} — {message}", self.status.label()),
                None => format!("AccurateRip: {}", self.status.label()),
            },
        };
        with_stale_note(base, self.message.as_deref())
    }
}

/// 把过期缓存回退说明追加到摘要（仅当 message 是 stale 标记时）。
fn with_stale_note(base: String, message: Option<&str>) -> String {
    match message {
        Some(message) if is_stale_cache_note(message) => format!("{base} — {message}"),
        _ => base,
    }
}

/// MusicBrainz 状态 → 多源元数据来源状态字符串。
fn mb_status_str(status: MbStatus) -> &'static str {
    match status {
        MbStatus::Found => "found",
        MbStatus::NotFound => "notFound",
        MbStatus::Offline => "offline",
        MbStatus::Error => "error",
        MbStatus::NotChecked => "notChecked",
    }
}

/// 过期缓存回退说明 → 警告列表（非 stale 不生成警告）。
fn stale_warning(label: &str, message: Option<&str>) -> Vec<String> {
    match message {
        Some(message) if is_stale_cache_note(message) => vec![format!("{label}：{message}")],
        _ => Vec::new(),
    }
}

/// MusicBrainz DiscID 候选 → 统一候选（保留排序分/理由；字段缺失不伪造）。
fn mb_candidates_from_report(report: &MbReport) -> Vec<MetadataCandidate> {
    let mut candidates = Vec::with_capacity(report.releases.len());
    for (index, release) in report.releases.iter().enumerate() {
        let suggestion = report
            .suggestions
            .iter()
            .find(|suggestion| suggestion.release_index == index);
        let mut candidate = MetadataCandidate::new(
            MetadataSource::MusicBrainz,
            release.id.clone(),
            release.title.clone(),
        );
        candidate.artist = release.artist_credit_string();
        candidate.date = release.date.clone();
        candidate.country = release.effective_country();
        candidate.track_count = release.effective_track_count();
        candidate.score = suggestion.map(|suggestion| suggestion.score).unwrap_or(0);
        candidate.score_reasons = suggestion
            .map(|suggestion| suggestion.reasons.clone())
            .unwrap_or_default();
        candidate.release_status = release.status.clone();
        candidate.format = release
            .media
            .iter()
            .find_map(|medium| medium.format.clone());
        candidate.label = release.label_name().map(str::to_owned);
        candidate.catalog_number = release.catalog_number().map(str::to_owned);
        candidate.barcode = release.barcode.clone();
        candidates.push(candidate);
    }
    candidates
}

type MetadataDiscTracks = std::collections::BTreeMap<u32, Vec<MetadataTrack>>;

fn match_metadata_disc(
    toc: &Toc,
    mut discs: MetadataDiscTracks,
) -> Result<Vec<MetadataTrack>, &'static str> {
    if discs.is_empty() {
        return Err("来源未返回曲目列表");
    }
    for (index, (&disc, tracks)) in discs.iter_mut().enumerate() {
        tracks.sort_unstable_by_key(|track| track.number);
        if disc as usize != index + 1
            || tracks
                .iter()
                .enumerate()
                .any(|(index, track)| track.number as usize != index + 1)
        {
            return Err("碟号或轨号缺失、重复或不连续");
        }
    }

    let multi_disc = discs.len() > 1;
    let track_count = toc.audio_track_count();
    let mut by_count = discs
        .into_values()
        .filter(|tracks| tracks.len() == track_count);
    let mut tracks = if multi_disc {
        let durations = toc
            .audio_tracks()
            .map(|track| {
                toc.audio_track_length_frames_by_number(track.number)
                    .filter(|frames| *frames > 0)
                    .map(crate::cd::toc::frames_to_millis)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or("本碟缺少完整的逐轨时长，无法确认多碟发行版中的碟序")?;
        // Discogs 通常仅有秒级时长，TOC 的相邻 INDEX 01 差值还可能包含 pregap。
        const DURATION_TOLERANCE_MS: u64 = 2_000;
        let mut plausible = by_count.filter(|tracks| {
            tracks.iter().zip(&durations).all(|(track, &local_ms)| {
                track
                    .duration_ms
                    .filter(|ms| *ms > 0)
                    .is_none_or(|ms| u64::from(ms).abs_diff(local_ms) <= DURATION_TOLERANCE_MS)
            })
        });
        let tracks = plausible.next().ok_or("多碟曲目的轨数或时长与本碟不符")?;
        // 缺少时长的碟仍有可能匹配，不能以另一个碟有时长为由排除它。
        if plausible.next().is_some()
            || tracks
                .iter()
                .any(|track| track.duration_ms.unwrap_or(0) == 0)
        {
            return Err("多碟曲目无法通过逐轨时长唯一确认本碟");
        }
        tracks
    } else {
        by_count.next().ok_or("来源曲目数与本碟音轨数不一致")?
    };
    for (metadata_track, toc_track) in tracks.iter_mut().zip(toc.audio_tracks()) {
        metadata_track.number = u32::from(toc_track.number);
    }
    Ok(tracks)
}

fn local_metadata_tracks(
    toc: &Toc,
    candidate: &mut MetadataCandidate,
    discs: Result<MetadataDiscTracks, &'static str>,
    warnings: &mut Vec<String>,
) -> Vec<MetadataTrack> {
    match discs.and_then(|discs| match_metadata_disc(toc, discs)) {
        Ok(tracks) => {
            candidate.track_count = u32::try_from(tracks.len()).ok();
            tracks
        }
        Err(reason) => {
            warnings.push(format!(
                "{}：{reason}。本碟曲目未自动填入，请核对后手动填写。",
                candidate.source.label()
            ));
            Vec::new()
        }
    }
}

/// MusicBrainz 查询状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MbStatus {
    /// 查到 DiscID（`releases` 可能为空）。
    Found,
    /// 404：DiscID 不在 MusicBrainz。
    NotFound,
    /// 传输错误（离线/超时）：未查询。
    Offline,
    /// 服务器错误/JSON 损坏：未查询。
    Error,
    /// 未执行（无音频轨 / DiscID 计算失败 / 配置关闭）。
    NotChecked,
}

impl MbStatus {
    /// 中文标签（log 用）。
    pub fn label(self) -> &'static str {
        match self {
            MbStatus::Found => "found",
            MbStatus::NotFound => "not found",
            MbStatus::Offline => "not checked (offline)",
            MbStatus::Error => "not checked (error)",
            MbStatus::NotChecked => "not checked",
        }
    }
}

/// MusicBrainz 部分报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MbReport {
    /// 归一化状态。
    pub status: MbStatus,
    /// 查询的 DiscID。
    pub discid: Option<String>,
    /// release 候选。
    pub releases: Vec<MbRelease>,
    /// 筛选建议（已排序，第一项最优）。
    pub suggestions: Vec<MbReleaseSuggestion>,
    /// 原因/错误描述。
    pub message: Option<String>,
}

impl MbReport {
    /// 最佳候选 release MBID（没有 release 时为 `None`）。
    pub fn best_release_mbid(&self) -> Option<&str> {
        self.suggestions
            .first()
            .map(|suggestion| suggestion.mbid.as_str())
    }

    /// 一行摘要（log/UI 直接用）。
    pub fn summary_line(&self) -> String {
        let base = match self.status {
            MbStatus::Found => {
                let discid = self.discid.as_deref().unwrap_or("<unknown>");
                if self.releases.is_empty() {
                    format!("MusicBrainz: discid {discid} known, no releases")
                } else {
                    format!(
                        "MusicBrainz: discid {discid}, {} release candidate(s)",
                        self.releases.len()
                    )
                }
            }
            _ => match &self.message {
                Some(message) => format!("MusicBrainz: {} — {message}", self.status.label()),
                None => format!("MusicBrainz: {}", self.status.label()),
            },
        };
        with_stale_note(base, self.message.as_deref())
    }
}

/// Cover Art Archive 状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverArtStatus {
    /// 已下载封面字节。
    Fetched,
    /// 无封面（404 / 无 front 图）。
    NoCover,
    /// 传输错误（离线/超时）。
    Offline,
    /// 服务器错误/坏图片。
    Error,
    /// 未请求（关闭 / 没有可用 release MBID）。
    NotRequested,
}

impl CoverArtStatus {
    /// 中文标签（log 用）。
    pub fn label(self) -> &'static str {
        match self {
            CoverArtStatus::Fetched => "downloaded",
            CoverArtStatus::NoCover => "no cover",
            CoverArtStatus::Offline => "not fetched (offline)",
            CoverArtStatus::Error => "not fetched (error)",
            CoverArtStatus::NotRequested => "not requested",
        }
    }
}

/// Cover Art Archive 部分报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverArtReport {
    /// 归一化状态。
    pub status: CoverArtStatus,
    /// 使用的 release MBID。
    pub release_mbid: Option<String>,
    /// 实际下载 URL。
    pub url: Option<String>,
    /// 封面字节（成功时）。
    pub bytes: Option<Vec<u8>>,
    /// 原因/错误描述。
    pub message: Option<String>,
}

impl CoverArtReport {
    /// 一行摘要（log/UI 直接用）。
    pub fn summary_line(&self) -> String {
        let base = match self.status {
            CoverArtStatus::Fetched => format!(
                "Cover Art: {} ({} bytes, {})",
                self.status.label(),
                self.bytes.as_ref().map(Vec::len).unwrap_or(0),
                self.url.as_deref().unwrap_or("<no url>")
            ),
            _ => match &self.message {
                Some(message) => format!("Cover Art: {} — {message}", self.status.label()),
                None => format!("Cover Art: {}", self.status.label()),
            },
        };
        with_stale_note(base, self.message.as_deref())
    }
}

/// 一次在线校验的完整报告（AR / MB / 封面各自独立）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscOnlineReport {
    /// AccurateRip 结果。
    pub ar: ArReport,
    /// MusicBrainz 结果。
    pub musicbrainz: MbReport,
    /// 封面结果（`fetch_cover_art=false` 或无法解析 release 时为 `None`）。
    pub cover_art: Option<CoverArtReport>,
}

impl DiscOnlineReport {
    /// 生成 log 摘要行（每项一行，顺序固定）。
    pub fn summary_lines(&self) -> Vec<String> {
        let mut lines = vec![self.ar.summary_line(), self.musicbrainz.summary_line()];
        if let Some(cover_art) = &self.cover_art {
            lines.push(cover_art.summary_line());
        }
        lines
    }

    /// 过期缓存回退的 warning 列表（R85 W2：抓轨编排层写入 warnings/log）。
    ///
    /// 网络失败后回退的 AR/MB/封面结果不是错误，但**必须**让用户知道数据可能
    /// 过期；返回空列表表示本次全部结果为新鲜查询。
    pub fn stale_fallback_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(message) = self.ar.message.as_deref() {
            if is_stale_cache_note(message) {
                warnings.push(format!("AccurateRip：{message}"));
            }
        }
        if let Some(message) = self.musicbrainz.message.as_deref() {
            if is_stale_cache_note(message) {
                warnings.push(format!("MusicBrainz：{message}"));
            }
        }
        if let Some(cover) = &self.cover_art {
            if let Some(message) = cover.message.as_deref() {
                if is_stale_cache_note(message) {
                    warnings.push(format!("Cover Art：{message}"));
                }
            }
        }
        warnings
    }
}

/// 在线校验/元数据编排客户端。
///
/// 生产用 [`OnlineClient::new`]（ureq 传输层）；单测用
/// [`OnlineClient::with_parts`] 注入 [`http::MockTransport`] 与
/// [`clock::TestClock`]，零网络、零真实等待。
pub struct OnlineClient {
    config: OnlineConfig,
    ar: AccurateRipClient,
    mb: MusicBrainzClient,
    caa: CoverArtClient,
    ctdb: CtdbClient,
    itunes: ItunesClient,
    lrclib: LrclibClient,
    discogs: Option<DiscogsClient>,
    platform: PlatformClient,
}

impl OnlineClient {
    /// 默认配置 + ureq 传输层 + 系统时钟。
    pub fn new() -> Self {
        Self::with_config(OnlineConfig::default())
    }

    /// 自定义配置（ureq 传输层 / 系统时钟）。
    ///
    /// JSON/XML/二进制协议与封面图片使用**两个不同超时的 transport**：封面走
    /// 更短的整请求超时（默认 15 s），避免大图/坏图拖慢离线收尾。
    pub fn with_config(config: OnlineConfig) -> Self {
        let json_transport: SharedTransport = Arc::new(UreqTransport::with_timeouts(
            config.connect_timeout,
            config.request_timeout,
        ));
        let cover_transport: SharedTransport = Arc::new(UreqTransport::with_timeouts(
            config.connect_timeout,
            config.cover_request_timeout,
        ));
        // with_parts 使用单一 transport；生产路径按用途分两个后手工组装。
        let user_agent = config.user_agent.clone();
        Self {
            ar: AccurateRipClient::with_parts(
                json_transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                Arc::new(SystemClock),
                config.ar_https_fallback,
            ),
            mb: MusicBrainzClient::with_parts(
                json_transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                Arc::new(SystemClock),
                config.mb_min_interval,
            ),
            caa: CoverArtClient::with_parts(
                cover_transport,
                user_agent.clone(),
                config.cache_ttl,
                Arc::new(SystemClock),
            ),
            ctdb: CtdbClient::with_parts(
                json_transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                Arc::new(SystemClock),
            ),
            itunes: ItunesClient::with_parts(
                json_transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                Arc::new(SystemClock),
                config.itunes_min_interval,
            ),
            // R107：LRCLIB 可选歌词源（默认不发起任何请求：设置关闭时命令层不会调用）。
            lrclib: LrclibClient::with_parts(
                json_transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                Arc::new(SystemClock),
                config.lrclib_min_interval,
            ),
            discogs: config.discogs_token.as_deref().map(|token| {
                DiscogsClient::with_parts(
                    json_transport,
                    user_agent,
                    token,
                    config.cache_ttl,
                    Arc::new(SystemClock),
                    config.discogs_min_interval,
                )
            }),
            platform: PlatformClient::new(Arc::new(UreqTransport::with_timeouts(
                config.connect_timeout,
                config.request_timeout,
            ))),
            config,
        }
    }

    /// 全参数构造（单测注入 MockTransport / TestClock）。
    pub fn with_parts(
        config: OnlineConfig,
        transport: SharedTransport,
        clock: SharedClock,
    ) -> Self {
        let user_agent = config.user_agent.clone();
        let platform = PlatformClient::with_parts(
            transport.clone(),
            config.cache_ttl,
            clock.clone(),
            platform::PLATFORM_MIN_INTERVAL,
        );
        let discogs = config.discogs_token.as_deref().map(|token| {
            DiscogsClient::with_parts(
                transport.clone(),
                user_agent.clone(),
                token,
                config.cache_ttl,
                clock.clone(),
                config.discogs_min_interval,
            )
        });
        let lrclib = LrclibClient::with_parts(
            transport.clone(),
            user_agent.clone(),
            config.cache_ttl,
            clock.clone(),
            config.lrclib_min_interval,
        );
        Self {
            ar: AccurateRipClient::with_parts(
                transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                clock.clone(),
                config.ar_https_fallback,
            ),
            mb: MusicBrainzClient::with_parts(
                transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                clock.clone(),
                config.mb_min_interval,
            ),
            caa: CoverArtClient::with_parts(
                transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                clock.clone(),
            ),
            ctdb: CtdbClient::with_parts(
                transport.clone(),
                user_agent.clone(),
                config.cache_ttl,
                clock.clone(),
            ),
            itunes: ItunesClient::with_parts(
                transport,
                user_agent,
                config.cache_ttl,
                clock,
                config.itunes_min_interval,
            ),
            lrclib,
            discogs,
            platform,
            config,
        }
    }

    /// 当前配置。
    pub fn config(&self) -> &OnlineConfig {
        &self.config
    }

    /// AccurateRip 客户端（单独查询/测试用）。
    pub fn ar(&self) -> &AccurateRipClient {
        &self.ar
    }

    /// MusicBrainz 客户端（单独查询/测试用）。
    pub fn musicbrainz(&self) -> &MusicBrainzClient {
        &self.mb
    }

    /// Cover Art Archive 客户端（单独查询/测试用）。
    pub fn cover_art(&self) -> &CoverArtClient {
        &self.caa
    }

    /// CTDB 客户端（verify 需整盘镜像，不参与 [`OnlineClient::check_disc_online`]）。
    pub fn ctdb(&self) -> &CtdbClient {
        &self.ctdb
    }

    /// iTunes 客户端（单独查询/测试用；R91）。
    pub fn itunes(&self) -> &ItunesClient {
        &self.itunes
    }

    /// R107：LRCLIB 可选歌词源客户端（设置关闭时命令层不会调用；默认不联网）。
    pub fn lrclib(&self) -> &LrclibClient {
        &self.lrclib
    }

    /// Discogs 客户端（R90；未配置 token 时为 `None`，Discogs 全部跳过）。
    pub fn discogs(&self) -> Option<&DiscogsClient> {
        self.discogs.as_ref()
    }

    /// 编排一次「无盘在线校验」：AR + MB（+封面），各自独立降级。
    ///
    /// - `track_crcs`：由 [`crate::cd::crc::ar_crc_v1_v2`] 算出的**每音频轨**
    ///   v1/v2 CRC（顺序 = 音频轨顺序，长度必须等于音频轨数，否则 AR 不匹配只查库）；
    /// - 任何一项失败都只影响该项的状态字段，函数本身不返回 `Result`、不 panic；
    /// - 兼容入口：不取消（无抓轨取消闭包），仍受 [`OnlineConfig::check_budget`]
    ///   总时限约束。抓轨请用 [`OnlineClient::check_disc_online_with_cancel`]。
    pub fn check_disc_online(&self, toc: &Toc, track_crcs: &[ArChecksums]) -> DiscOnlineReport {
        self.check_disc_online_with(toc, track_crcs, &OnlineCheckOptions::default())
    }

    /// 带开关的 [`OnlineClient::check_disc_online`]（不可取消的兼容入口）。
    pub fn check_disc_online_with(
        &self,
        toc: &Toc,
        track_crcs: &[ArChecksums],
        options: &OnlineCheckOptions,
    ) -> DiscOnlineReport {
        let never = HttpGate::never();
        self.check_disc_online_with_gate(toc, track_crcs, options, &never)
    }

    /// 可取消的 [`OnlineClient::check_disc_online_with`]（抓轨编排层使用）。
    ///
    /// 每次真实请求前检查取消闭包；取消后立即返回「未校验」状态（不再发任何
    /// 请求），抓轨可快速收尾。整次查询还受 [`OnlineConfig::check_budget`]
    /// 总时限约束（离线黑洞最多等一次请求的超时）。
    pub fn check_disc_online_with_cancel(
        &self,
        toc: &Toc,
        track_crcs: &[ArChecksums],
        options: &OnlineCheckOptions,
        is_cancelled: &dyn Fn() -> bool,
    ) -> DiscOnlineReport {
        let deadline = Instant::now().checked_add(self.config.check_budget);
        let gate = HttpGate::new(is_cancelled, deadline);
        self.check_disc_online_with_gate(toc, track_crcs, options, &gate)
    }

    /// 核心编排（显式 gate：取消 + 总时限）。
    fn check_disc_online_with_gate(
        &self,
        toc: &Toc,
        track_crcs: &[ArChecksums],
        options: &OnlineCheckOptions,
        gate: &HttpGate<'_>,
    ) -> DiscOnlineReport {
        // 已取消/超预算时三项都直接返回「未校验」，但仍尝试过期缓存（不发请求）。
        let ar = self.check_accuraterip(toc, track_crcs, options.include_accurate_rip, gate);
        let musicbrainz = self.check_musicbrainz(toc, options.include_musicbrainz, gate);

        // 封面 release 选择：显式指定 > MusicBrainz 最佳候选。
        // 注意：AR 失败完全不影响封面（独立）。
        let cover_art = if options.fetch_cover_art {
            let release_mbid = options
                .cover_release_mbid
                .as_deref()
                .filter(|mbid| !mbid.is_empty())
                .map(str::to_owned)
                .or_else(|| musicbrainz.best_release_mbid().map(str::to_owned));
            match release_mbid {
                Some(release_mbid) => Some(self.check_cover_art(&release_mbid, gate)),
                None => Some(CoverArtReport {
                    status: CoverArtStatus::NotRequested,
                    release_mbid: None,
                    url: None,
                    bytes: None,
                    message: Some(
                        "没有可用的 release MBID（MusicBrainz 未找到候选或已离线）".to_owned(),
                    ),
                }),
            }
        } else {
            None
        };

        DiscOnlineReport {
            ar,
            musicbrainz,
            cover_art,
        }
    }

    /// 单独执行 AccurateRip 校验（含本地 CRC 匹配；带取消/时限与过期缓存回退）。
    fn check_accuraterip(
        &self,
        toc: &Toc,
        track_crcs: &[ArChecksums],
        enabled: bool,
        gate: &HttpGate<'_>,
    ) -> ArReport {
        let ids = ids::accurate_rip_ids(toc);
        if !enabled {
            return ArReport {
                status: ArStatus::NotChecked,
                ids: ids.ok(),
                matches: None,
                message: Some("配置关闭".to_owned()),
            };
        }
        let ids = match ids {
            Ok(ids) => ids,
            Err(error) => {
                // 透传 `IdError` 原因（R28 新增 `InvalidToc`，另有 `NoAudioTracks`），
                // 不再固定提示「TOC 没有音频轨」而吞掉 InvalidToc。
                return ArReport {
                    status: ArStatus::NotChecked,
                    ids: None,
                    matches: None,
                    message: Some(format!("无法计算 AccurateRip disc id：{error}")),
                };
            }
        };
        let expected_tracks = toc.audio_track_count();
        if track_crcs.len() != expected_tracks {
            return ArReport {
                status: ArStatus::NotChecked,
                ids: Some(ids),
                matches: None,
                message: Some(format!(
                    "本地每轨 CRC 数量 {} ≠ 音频轨数 {expected_tracks}，跳过匹配",
                    track_crcs.len()
                )),
            };
        }

        let (lookup, stale_age) = self.ar.lookup_with(&ids, gate);
        let stale_message = stale_age.map(stale_cache_note);
        match lookup {
            ArLookup::Hit(database) => {
                let matches = database.match_tracks(track_crcs);
                let status = if matches.all_verified {
                    ArStatus::Verified
                } else if matches.verified_tracks > 0 {
                    ArStatus::Partial
                } else {
                    ArStatus::NotVerified
                };
                ArReport {
                    status,
                    ids: Some(ids),
                    matches: Some(matches),
                    message: stale_message,
                }
            }
            ArLookup::NotListed(reason) => ArReport {
                status: ArStatus::NotListed,
                ids: Some(ids),
                matches: None,
                message: stale_message.or_else(|| Some(reason.label().to_owned())),
            },
            ArLookup::Network { message } => ArReport {
                status: ArStatus::Offline,
                ids: Some(ids),
                matches: None,
                message: Some(message),
            },
            ArLookup::Server { status } => ArReport {
                status: ArStatus::Error,
                ids: Some(ids),
                matches: None,
                message: Some(format!("AccurateRip 服务器错误 HTTP {status}")),
            },
            ArLookup::Malformed { message } => ArReport {
                status: ArStatus::Error,
                ids: Some(ids),
                matches: None,
                message: Some(message),
            },
        }
    }

    /// 单独执行 MusicBrainz DiscID 查询（带取消/时限与过期缓存回退）。
    fn check_musicbrainz(&self, toc: &Toc, enabled: bool, gate: &HttpGate<'_>) -> MbReport {
        let discid = ids::mb_discid(toc).ok();
        if !enabled {
            return MbReport {
                status: MbStatus::NotChecked,
                discid,
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: Some("配置关闭".to_owned()),
            };
        }
        let Some(discid) = discid else {
            return MbReport {
                status: MbStatus::NotChecked,
                discid: None,
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: Some("TOC 无法计算 MusicBrainz DiscID".to_owned()),
            };
        };

        let (lookup, stale_age) = self.mb.lookup_with(&discid, gate);
        let stale_message = stale_age.map(stale_cache_note);
        match lookup {
            MbDiscidLookup::Found(result) => {
                let suggestions = result.suggestions(toc.audio_track_count());
                let message = stale_message.or_else(|| {
                    result
                        .releases
                        .is_empty()
                        .then(|| "DiscID 在 MusicBrainz 中但没有关联 release".to_owned())
                });
                MbReport {
                    status: MbStatus::Found,
                    discid: Some(result.discid),
                    releases: result.releases,
                    suggestions,
                    message,
                }
            }
            MbDiscidLookup::NotFound => MbReport {
                status: MbStatus::NotFound,
                discid: Some(discid),
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: stale_message
                    .or_else(|| Some("DiscID 未被 MusicBrainz 收录（404）".to_owned())),
            },
            MbDiscidLookup::Network { message } => MbReport {
                status: MbStatus::Offline,
                discid: Some(discid),
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: Some(message),
            },
            MbDiscidLookup::Server { status } => MbReport {
                status: MbStatus::Error,
                discid: Some(discid),
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: Some(format!("MusicBrainz 服务器错误 HTTP {status}")),
            },
            MbDiscidLookup::Malformed { message } => MbReport {
                status: MbStatus::Error,
                discid: Some(discid),
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: Some(message),
            },
        }
    }

    /// 单独下载封面字节（带取消/时限与过期缓存回退）。
    fn check_cover_art(&self, release_mbid: &str, gate: &HttpGate<'_>) -> CoverArtReport {
        let (fetch, stale_age) = self.caa.fetch_front_cover_with(release_mbid, gate);
        let stale_message = stale_age.map(stale_cache_note);
        match fetch {
            CoverFetch::Fetched {
                bytes,
                url,
                release_mbid,
            } => CoverArtReport {
                status: CoverArtStatus::Fetched,
                release_mbid: Some(release_mbid),
                url: Some(url),
                bytes: Some(bytes),
                message: stale_message,
            },
            CoverFetch::NoCover => CoverArtReport {
                status: CoverArtStatus::NoCover,
                release_mbid: Some(release_mbid.to_owned()),
                url: None,
                bytes: None,
                message: stale_message,
            },
            CoverFetch::Network { message } => CoverArtReport {
                status: CoverArtStatus::Offline,
                release_mbid: Some(release_mbid.to_owned()),
                url: None,
                bytes: None,
                message: Some(message),
            },
            CoverFetch::Server { status } => CoverArtReport {
                status: CoverArtStatus::Error,
                release_mbid: Some(release_mbid.to_owned()),
                url: None,
                bytes: None,
                message: Some(format!("CAA 服务器错误 HTTP {status}")),
            },
            CoverFetch::Malformed { message } => CoverArtReport {
                status: CoverArtStatus::Error,
                release_mbid: Some(release_mbid.to_owned()),
                url: None,
                bytes: None,
                message: Some(message),
            },
        }
    }

    // ── R89–R92：多源元数据查询 ────────────────────────────────────────────

    /// 多源元数据查询（DiscID → 候选合并 → 默认/显式选择 → 曲目/封面）。
    ///
    /// - 候选统一为 [`MetadataCandidate`]（含 `source` 标记与排序理由）；
    /// - `options.selection = Some(..)` 时按用户选择重新获取该候选的曲目/专辑
    ///   字段/封面（R89），`None` 时默认第一候选；
    /// - 所有网络失败只影响对应来源状态/警告，函数本身不返回 `Result`、不
    ///   panic、不伪造字段；
    /// - 每次真实请求前检查 `gate`（取消/总时限），超时后仍返回已拿到的部分
    ///   结果（前端可提示「查询超时，仅部分字段」）。
    pub fn lookup_metadata(
        &self,
        toc: &Toc,
        options: &MetadataLookupOptions,
        gate: &HttpGate<'_>,
    ) -> DiscMetadataReport {
        // ① MusicBrainz DiscID 候选（唯一接受 DiscID/TOC 的来源）。
        let musicbrainz = self.check_musicbrainz(toc, true, gate);
        let mut warnings = stale_warning("MusicBrainz", musicbrainz.message.as_deref());
        let mut sources = vec![MetadataSourceStatus::new(
            MetadataSource::MusicBrainz,
            mb_status_str(musicbrainz.status),
            musicbrainz.message.clone(),
        )];
        let mb_candidates = mb_candidates_from_report(&musicbrainz);

        // ② 文本源（iTunes R91 / Discogs R90）候选：只在用户/自动查询提供了文本
        //    搜索上下文时合并（否则不额外发请求，保持手动查询快且可预期）。
        let mut groups = vec![mb_candidates];
        if options.selection.is_none() {
            if options.include_itunes {
                let (itunes_candidates, itunes_status) =
                    self.collect_itunes_candidates(toc, options, &musicbrainz, gate, &mut warnings);
                groups.push(itunes_candidates);
                sources.push(itunes_status);
            } else {
                sources.push(MetadataSourceStatus::new(
                    MetadataSource::Itunes,
                    "disabled",
                    Some("iTunes 来源已在设置中关闭".to_owned()),
                ));
            }
            if options.include_discogs {
                let (discogs_candidates, discogs_status) =
                    self.collect_discogs_candidates(options, &musicbrainz, gate, &mut warnings);
                groups.push(discogs_candidates);
                sources.push(discogs_status);
            } else {
                sources.push(MetadataSourceStatus::new(
                    MetadataSource::Discogs,
                    "disabled",
                    Some("Discogs 来源未启用或未配置 token（默认关闭）".to_owned()),
                ));
            }
        }

        // ③ 候选合并 + 选择：显式选择（用户切换候选）> 排序第一。
        let mut candidates = merge_candidates(groups, &options.source_priority);
        let explicit = options.selection.as_ref();
        if let Some(selection) =
            explicit.filter(|selection| selection.source == MetadataSource::MusicBrainz)
        {
            if !candidates.iter().any(|candidate| {
                candidate.source == selection.source && candidate.id == selection.id
            }) {
                warnings.push(format!(
                    "选中的候选不在本次候选列表中（{} · {}）：仍按该 id 尝试获取详情",
                    selection.source.label(),
                    selection.id
                ));
            }
        }
        let fallback_candidate = explicit.map(|selection| {
            let mut candidate =
                MetadataCandidate::new(selection.source, selection.id.clone(), String::new());
            candidate.kind = selection.kind;
            candidate
        });
        let chosen = explicit
            .and_then(|selection| {
                candidates
                    .iter()
                    .find(|candidate| {
                        candidate.source == selection.source && candidate.id == selection.id
                    })
                    .cloned()
            })
            .or_else(|| {
                if explicit.is_none() {
                    candidates.first().cloned()
                } else {
                    None
                }
            })
            .or(fallback_candidate);

        // ④ 详情 + 封面。本地 DiscID 以 TOC 计算值为准（不依赖服务端回显）。
        let local_discid = ids::mb_discid(toc).ok();
        let (selected, cover) = match chosen {
            Some(candidate) => self.load_metadata_candidate(
                &candidate,
                local_discid.as_deref(),
                toc,
                options.fetch_cover,
                gate,
                &mut warnings,
            ),
            None => (
                None,
                options.fetch_cover.then(|| {
                    MetadataCover::empty(
                        CoverArtStatus::NotRequested,
                        MetadataSource::MusicBrainz,
                        "",
                        Some("没有可用的 release 候选（MusicBrainz 未命中/离线）".to_owned()),
                    )
                }),
            ),
        };

        // 显式选择只取详情。按名称找到的候选（含 iTunes 单曲解析到的专辑）也可再次选中。
        if explicit.is_some() {
            if let Some(release) = &selected {
                let candidate = &release.candidate;
                if !candidate.title.is_empty()
                    && !candidates
                        .iter()
                        .any(|other| other.source == candidate.source && other.id == candidate.id)
                {
                    candidates.push(candidate.clone());
                }
            }
        }

        DiscMetadataReport {
            musicbrainz,
            candidates,
            selected,
            cover,
            sources,
            warnings,
        }
    }

    /// 按用户选择重新获取某个 release/候选的曲目列表/专辑字段/封面（R89）。
    ///
    /// 便捷入口：等价于 [`OnlineClient::lookup_metadata`] +
    /// [`MetadataLookupOptions::with_selection`]（MusicBrainz release）。
    pub fn lookup_metadata_release(
        &self,
        toc: &Toc,
        release_mbid: &str,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
    ) -> DiscMetadataReport {
        let options = MetadataLookupOptions {
            fetch_cover,
            selection: Some(MetadataSelection::new(
                MetadataSource::MusicBrainz,
                release_mbid,
            )),
            include_itunes: false,
            ..MetadataLookupOptions::default()
        };
        self.lookup_metadata(toc, &options, gate)
    }

    /// 拉取一个候选的详情（曲目/专辑字段）与封面；失败只写 warning，不伪造。
    fn load_metadata_candidate(
        &self,
        candidate: &MetadataCandidate,
        local_discid: Option<&str>,
        toc: &Toc,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
    ) -> (Option<MetadataRelease>, Option<MetadataCover>) {
        match candidate.source {
            MetadataSource::MusicBrainz => self.load_mb_metadata_release(
                candidate,
                local_discid,
                toc.audio_track_count(),
                fetch_cover,
                gate,
                warnings,
            ),
            MetadataSource::Itunes => self.load_itunes_metadata(
                candidate,
                toc,
                fetch_cover,
                gate,
                warnings,
            ),
            MetadataSource::Discogs => self.load_discogs_metadata(
                candidate,
                toc,
                fetch_cover,
                gate,
                warnings,
            ),
            // R90/R92：Discogs/平台源详情在后续任务接入；当前如实标注未支持。
            other => {
                warnings.push(format!(
                    "{} 候选详情暂不可用：仅展示候选摘要字段",
                    other.label()
                ));
                (
                    Some(MetadataRelease {
                        candidate: candidate.clone(),
                        tracks: Vec::new(),
                        warnings: vec![format!("{} 曲目列表暂不可得", other.label())],
                    }),
                    other
                        .is_experimental()
                        .then(|| {
                            MetadataCover::empty(
                                CoverArtStatus::NotRequested,
                                other,
                                candidate.id.clone(),
                                Some("实验性来源暂不自动获取封面".to_owned()),
                            )
                        })
                        .filter(|_| fetch_cover),
                )
            }
        }
    }

    /// MusicBrainz release 详情 + CAA 封面。
    fn load_mb_metadata_release(
        &self,
        candidate: &MetadataCandidate,
        local_discid: Option<&str>,
        expected_track_count: usize,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
    ) -> (Option<MetadataRelease>, Option<MetadataCover>) {
        // MBID 直接拼 URL 路径：非法值不发任何请求（含封面）。
        if !is_valid_mbid(&candidate.id) {
            warnings.push(format!(
                "release MBID 格式非法（需要 36 位 UUID）：{:?}",
                candidate.id
            ));
            return (
                None,
                fetch_cover.then(|| {
                    MetadataCover::empty(
                        CoverArtStatus::Error,
                        MetadataSource::MusicBrainz,
                        candidate.id.clone(),
                        Some("release MBID 格式非法，未获取封面".to_owned()),
                    )
                }),
            );
        }
        let (lookup, stale_age) = self.mb.lookup_release_with(&candidate.id, gate);
        if let Some(age) = stale_age {
            warnings.push(format!(
                "MusicBrainz release 详情：{}",
                stale_cache_note(age)
            ));
        }
        let release = match lookup {
            MbReleaseLookup::Found(detail) => {
                // M12③：多碟 release 必须按本地 DiscID 选中**本碟** medium，不能把
                // 全部 medium 拼成 1..=N（否则 Disc 2 会拿到 Disc 1 的曲目）。
                let disc_track_count_u32 = local_discid.and_then(|discid| {
                    detail.effective_track_count_for_discid_with_track_count(
                        discid,
                        expected_track_count,
                    )
                });
                let disc_track_count =
                    disc_track_count_u32.and_then(|count| usize::try_from(count).ok());
                let detail_candidate =
                    detail.to_candidate(disc_track_count.or(Some(expected_track_count)));
                let mut detail_candidate = detail_candidate;
                if let Some(count) = disc_track_count_u32 {
                    // release 级 `track-count` 是多碟总数（如 Disc 1+2 = 22）；本碟
                    // 候选应显示本碟音轨数（如 12），避免 UI 仍按整 release 计数。
                    detail_candidate.track_count = Some(count);
                }
                let tracks = match local_discid {
                    Some(discid) => {
                        detail.tracks_for_discid_with_track_count(discid, expected_track_count)
                    }
                    None => detail.tracks(),
                };
                let mut release_warnings = Vec::new();
                if tracks.is_empty() {
                    release_warnings.push("该 release 未提供曲目列表（仅专辑字段可用）".to_owned());
                }
                Some(MetadataRelease {
                    candidate: detail_candidate,
                    tracks,
                    warnings: release_warnings,
                })
            }
            MbReleaseLookup::NotFound => {
                warnings.push(format!(
                    "MusicBrainz release {} 不存在（404）：仅使用 DiscID 候选摘要字段",
                    candidate.id
                ));
                self.summary_only_release(candidate, "release 详情不存在（404）")
            }
            other => {
                warnings.push(format!(
                    "MusicBrainz release 详情获取失败（仅使用候选摘要字段）：{other}"
                ));
                self.summary_only_release(candidate, &format!("release 详情获取失败：{other}"))
            }
        };
        let cover = if fetch_cover {
            let report = self.check_cover_art(&candidate.id, gate);
            if let Some(message) = report.message.as_deref() {
                if is_stale_cache_note(message) {
                    warnings.push(format!("Cover Art：{message}"));
                }
            }
            Some(MetadataCover {
                status: report.status,
                source: MetadataSource::MusicBrainz,
                id: candidate.id.clone(),
                url: report.url,
                bytes: report.bytes,
                message: report.message,
            })
        } else {
            None
        };
        (release, cover)
    }

    /// 详情不可得时的「仅候选摘要」结果（候选标题为空 → `None`，不伪造）。
    fn summary_only_release(
        &self,
        candidate: &MetadataCandidate,
        reason: &str,
    ) -> Option<MetadataRelease> {
        if candidate.title.is_empty() {
            return None;
        }
        Some(MetadataRelease {
            candidate: candidate.clone(),
            tracks: Vec::new(),
            warnings: vec![reason.to_owned()],
        })
    }

    /// 文本源 iTunes 候选收集（R91）：文本搜索 album + 条码（UPC）桥梁。
    ///
    /// 只在有文本搜索上下文时发请求；失败写来源状态/警告，不影响 MB/抓轨。
    fn collect_itunes_candidates(
        &self,
        toc: &Toc,
        options: &MetadataLookupOptions,
        musicbrainz: &MbReport,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
    ) -> (Vec<MetadataCandidate>, MetadataSourceStatus) {
        let expected_track_count = toc.audio_track_count();
        let storefront = self.config.itunes_storefront.clone();
        if !itunes::is_valid_storefront(&storefront) {
            return (
                Vec::new(),
                MetadataSourceStatus::new(
                    MetadataSource::Itunes,
                    "error",
                    Some(format!(
                        "iTunes storefront 非法（需要两位国家码）：{storefront:?}；请到元数据设置修正"
                    )),
                ),
            );
        }
        let Some(query) = options.search_query.as_deref() else {
            return (
                Vec::new(),
                MetadataSourceStatus::new(
                    MetadataSource::Itunes,
                    "notChecked",
                    Some(
                        "没有文本搜索上下文（CD-TEXT/表单为空）；可按名称手动搜索或手工填写"
                            .to_owned(),
                    ),
                ),
            );
        };

        let mut candidates: Vec<MetadataCandidate> = Vec::new();
        // `match` 覆盖全部 ItunesLookup 变体，每个分支都赋 status。
        let mut status: MetadataSourceStatus;
        let (lookup, stale_age) =
            self.itunes
                .search_with(query, ItunesEntity::Album, &storefront, gate);
        if let Some(age) = stale_age {
            warnings.push(format!("iTunes：{}", stale_cache_note(age)));
        }
        match lookup {
            ItunesLookup::Found(response) => {
                candidates = response
                    .results
                    .iter()
                    .filter(|result| result.is_collection())
                    .filter_map(|result| result.collection_candidate(Some(expected_track_count)))
                    .collect();
                status = if candidates.is_empty() {
                    MetadataSourceStatus::new(
                        MetadataSource::Itunes,
                        "notFound",
                        Some("iTunes 无匹配专辑（可按名称搜索或换 storefront）".to_owned()),
                    )
                } else {
                    MetadataSourceStatus::new(MetadataSource::Itunes, "found", None)
                };
            }
            ItunesLookup::NotFound => {
                status = MetadataSourceStatus::new(
                    MetadataSource::Itunes,
                    "notFound",
                    Some("iTunes 无匹配结果".to_owned()),
                );
            }
            ItunesLookup::Network { message } => {
                warnings.push(format!("iTunes 查询失败（未阻断）：{message}"));
                status =
                    MetadataSourceStatus::new(MetadataSource::Itunes, "offline", Some(message));
            }
            ItunesLookup::Server { status: code } => {
                warnings.push(format!("iTunes 服务器错误 HTTP {code}（未阻断）"));
                status = MetadataSourceStatus::new(
                    MetadataSource::Itunes,
                    "error",
                    Some(format!("HTTP {code}")),
                );
            }
            ItunesLookup::Malformed { message } => {
                warnings.push(format!("iTunes 响应损坏（未阻断）：{message}"));
                status = MetadataSourceStatus::new(MetadataSource::Itunes, "error", Some(message));
            }
        }

        // 文本搜索无候选时用 MusicBrainz 候选条码做 UPC 桥（跨源匹配）。
        if candidates.is_empty() {
            let upc = musicbrainz
                .releases
                .iter()
                .find_map(|release| release.barcode.clone())
                .filter(|barcode| itunes::is_valid_upc(barcode));
            if let Some(upc) = upc {
                let (lookup, stale_age) = self.itunes.lookup_upc_with(&upc, &storefront, gate);
                if let Some(age) = stale_age {
                    warnings.push(format!("iTunes UPC 查询：{}", stale_cache_note(age)));
                }
                if let ItunesLookup::Found(response) = lookup {
                    candidates = response
                        .results
                        .iter()
                        .filter(|result| result.is_collection())
                        .filter_map(|result| {
                            result.collection_candidate(Some(expected_track_count))
                        })
                        .collect();
                    for candidate in &mut candidates {
                        candidate.score += 5;
                        candidate
                            .score_reasons
                            .insert(0, format!("UPC/EAN {upc} 跨源匹配"));
                    }
                    if !candidates.is_empty() {
                        status = MetadataSourceStatus::new(
                            MetadataSource::Itunes,
                            "found",
                            Some(format!("UPC/EAN {upc} 跨源匹配")),
                        );
                    }
                }
            }
        }

        // 同 id 去重（文本搜索与 UPC 可能返回同一 collection）。
        let mut deduped: Vec<MetadataCandidate> = Vec::new();
        for candidate in candidates {
            if !deduped.iter().any(|item| item.id == candidate.id) {
                deduped.push(candidate);
            }
        }
        (deduped, status)
    }

    /// iTunes 候选详情 + 曲目 + 封面（R91）。
    ///
    /// - album 候选：`lookup?id=<collectionId>&entity=song` 同时拿专辑字段 + 曲目；
    /// - track 候选：先按 trackId lookup 找到所属 collectionId，再拉专辑曲目；
    ///   失败时如实保留单曲字段、曲目为空；
    /// - 封面：1000 → 实际尺寸校验 → 100 回退；`itunes_cover_candidates` 关闭时不下载。
    fn load_itunes_metadata(
        &self,
        candidate: &MetadataCandidate,
        toc: &Toc,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
    ) -> (Option<MetadataRelease>, Option<MetadataCover>) {
        let storefront = self.config.itunes_storefront.clone();
        if !itunes::is_valid_storefront(&storefront) {
            warnings.push(format!(
                "iTunes storefront 非法（{storefront:?}）：未获取详情"
            ));
            return (
                self.summary_only_release(candidate, "iTunes storefront 非法"),
                None,
            );
        }
        if !itunes::is_valid_itunes_id(&candidate.id) {
            warnings.push(format!("iTunes 候选 id 非法：{:?}", candidate.id));
            return (self.summary_only_release(candidate, "iTunes id 非法"), None);
        }

        if candidate.kind == CandidateKind::Track {
            return self.load_itunes_track_candidate(
                candidate,
                toc,
                fetch_cover,
                gate,
                warnings,
                &storefront,
            );
        }

        let (lookup, stale_age) =
            self.itunes
                .lookup_collection_with(&candidate.id, &storefront, gate);
        if let Some(age) = stale_age {
            warnings.push(format!("iTunes 专辑详情：{}", stale_cache_note(age)));
        }
        match lookup {
            ItunesLookup::Found(response) => {
                let collection_id = candidate.id.trim().parse::<u64>().ok();
                let mut detail_candidate = collection_id
                    .and_then(|id| {
                        itunes::collection_candidate_from_results(
                            &response.results,
                            id,
                            Some(toc.audio_track_count()),
                        )
                    })
                    .unwrap_or_else(|| candidate.clone());
                let mut release_warnings = Vec::new();
                let discs = collection_id
                    .ok_or("专辑 id 无效")
                    .and_then(|id| itunes::discs_from_results(&response.results, id));
                let tracks =
                    local_metadata_tracks(toc, &mut detail_candidate, discs, &mut release_warnings);
                let cover = if fetch_cover {
                    Some(self.itunes_cover_report(&detail_candidate, gate))
                } else {
                    None
                };
                (
                    Some(MetadataRelease {
                        candidate: detail_candidate,
                        tracks,
                        warnings: release_warnings,
                    }),
                    cover,
                )
            }
            other => {
                warnings.push(format!(
                    "iTunes 专辑详情获取失败（仅使用候选摘要字段）：{other}"
                ));
                let cover = fetch_cover.then(|| {
                    MetadataCover::empty(
                        CoverArtStatus::Error,
                        MetadataSource::Itunes,
                        candidate.id.clone(),
                        Some(format!("专辑详情获取失败：{other}")),
                    )
                });
                (
                    self.summary_only_release(candidate, &format!("专辑详情获取失败：{other}")),
                    cover,
                )
            }
        }
    }

    /// iTunes 单曲候选：trackId → collectionId → 专辑字段 + 曲目。
    fn load_itunes_track_candidate(
        &self,
        candidate: &MetadataCandidate,
        toc: &Toc,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
        storefront: &str,
    ) -> (Option<MetadataRelease>, Option<MetadataCover>) {
        let (lookup, stale_age) = self
            .itunes
            .lookup_track_with(&candidate.id, storefront, gate);
        if let Some(age) = stale_age {
            warnings.push(format!("iTunes 单曲详情：{}", stale_cache_note(age)));
        }
        let ItunesLookup::Found(response) = lookup else {
            warnings.push(format!(
                "iTunes 单曲详情获取失败（仅使用候选摘要字段）：{lookup}"
            ));
            return (
                self.summary_only_release(candidate, &format!("单曲详情获取失败：{lookup}")),
                fetch_cover.then(|| {
                    MetadataCover::empty(
                        CoverArtStatus::Error,
                        MetadataSource::Itunes,
                        candidate.id.clone(),
                        Some(format!("单曲详情获取失败：{lookup}")),
                    )
                }),
            );
        };
        let track_id = candidate.id.trim().parse::<u64>().ok();
        let track = track_id.and_then(|id| itunes::find_track_result(&response.results, id));
        let collection_id = track.and_then(|track| track.collection_id);
        let Some(collection_id) = collection_id else {
            // 拿不到所属专辑：如实保留单曲字段（不伪造 album）。
            let mut release_warnings =
                vec!["iTunes 单曲结果没有 collectionId：无法获取专辑曲目列表".to_owned()];
            if track.is_none() {
                release_warnings.push("单曲 lookup 未返回该 trackId 行".to_owned());
            }
            return (
                Some(MetadataRelease {
                    candidate: candidate.clone(),
                    tracks: Vec::new(),
                    warnings: release_warnings,
                }),
                None,
            );
        };
        let (album_lookup, stale_age) =
            self.itunes
                .lookup_collection_with(&collection_id.to_string(), storefront, gate);
        if let Some(age) = stale_age {
            warnings.push(format!("iTunes 专辑详情：{}", stale_cache_note(age)));
        }
        match album_lookup {
            ItunesLookup::Found(album_response) => {
                let mut album_candidate = itunes::collection_candidate_from_results(
                    &album_response.results,
                    collection_id,
                    Some(toc.audio_track_count()),
                )
                .unwrap_or_else(|| candidate.clone());
                let mut release_warnings = vec![format!(
                    "由单曲 {} 关联到专辑 {collection_id}",
                    candidate.id
                )];
                let discs = itunes::discs_from_results(&album_response.results, collection_id);
                let tracks =
                    local_metadata_tracks(toc, &mut album_candidate, discs, &mut release_warnings);
                let cover = if fetch_cover {
                    Some(self.itunes_cover_report(&album_candidate, gate))
                } else {
                    None
                };
                (
                    Some(MetadataRelease {
                        candidate: album_candidate,
                        tracks,
                        warnings: release_warnings,
                    }),
                    cover,
                )
            }
            other => {
                warnings.push(format!(
                    "iTunes 单曲所属专辑详情获取失败（仅使用单曲摘要字段）：{other}"
                ));
                (
                    Some(MetadataRelease {
                        candidate: candidate.clone(),
                        tracks: Vec::new(),
                        warnings: vec![format!("所属专辑详情获取失败：{other}")],
                    }),
                    None,
                )
            }
        }
    }

    /// iTunes 封面结果（设置关闭/无 URL/失败都如实标注，不伪造）。
    fn itunes_cover_report(
        &self,
        candidate: &MetadataCandidate,
        gate: &HttpGate<'_>,
    ) -> MetadataCover {
        let id = candidate.id.clone();
        if !self.config.itunes_cover_candidates {
            return MetadataCover::empty(
                CoverArtStatus::NotRequested,
                MetadataSource::Itunes,
                id,
                Some("设置已关闭「iTunes 作为封面候选」".to_owned()),
            );
        }
        let Some(artwork_url_100) = candidate
            .artwork_url
            .as_deref()
            .and_then(|url| itunes::artwork_url_with_size(url, 100))
            .or_else(|| candidate.artwork_url.clone())
        else {
            return MetadataCover::empty(
                CoverArtStatus::NoCover,
                MetadataSource::Itunes,
                id,
                Some("iTunes 结果没有 artworkUrl100".to_owned()),
            );
        };
        match self.itunes.fetch_artwork_with(&artwork_url_100, Some(gate)) {
            Ok(artwork) => MetadataCover {
                status: CoverArtStatus::Fetched,
                source: MetadataSource::Itunes,
                id,
                url: Some(artwork.url),
                bytes: Some(artwork.bytes),
                message: artwork.message,
            },
            Err(error) => MetadataCover::empty(
                error.status,
                MetadataSource::Itunes,
                id,
                Some(error.message),
            ),
        }
    }

    /// 文本源 Discogs 候选收集（R90）：文本搜索 + 条码（UPC）桥。
    ///
    /// 只有配置了 token 且在设置中启用时才会被调用；无文本搜索上下文时只返回
    /// `notChecked` 状态、不发请求。失败只写来源状态/警告，不影响 MB/iTunes/抓轨。
    fn collect_discogs_candidates(
        &self,
        options: &MetadataLookupOptions,
        musicbrainz: &MbReport,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
    ) -> (Vec<MetadataCandidate>, MetadataSourceStatus) {
        let Some(client) = self.discogs.as_ref() else {
            return (
                Vec::new(),
                MetadataSourceStatus::new(
                    MetadataSource::Discogs,
                    "disabled",
                    Some(
                        "Discogs 未配置 token（默认关闭；请到元数据设置保存 personal token）"
                            .to_owned(),
                    ),
                ),
            );
        };
        let mut criteria = DiscogsSearchCriteria::default();
        if let Some(query) = options.search_query.as_deref() {
            criteria.query = Some(query.to_owned());
        }
        if !criteria.has_criteria() {
            return (
                Vec::new(),
                MetadataSourceStatus::new(
                    MetadataSource::Discogs,
                    "notChecked",
                    Some(
                        "没有文本搜索上下文（CD-TEXT/表单为空）；可手工填写或按名称搜索".to_owned(),
                    ),
                ),
            );
        }

        let mut candidates: Vec<MetadataCandidate> = Vec::new();
        // `match` 覆盖全部 DiscogsLookup 变体，每个分支都赋 status。
        let mut status: MetadataSourceStatus;
        let (lookup, stale_age) = client.search_with(&criteria, gate);
        if let Some(age) = stale_age {
            warnings.push(format!("Discogs：{}", stale_cache_note(age)));
        }
        status = match lookup {
            DiscogsLookup::Found(response) => {
                candidates = response
                    .results
                    .iter()
                    .filter_map(discogs::search_result_candidate)
                    .collect();
                if candidates.is_empty() {
                    MetadataSourceStatus::new(
                        MetadataSource::Discogs,
                        "notFound",
                        Some("Discogs 无匹配 release".to_owned()),
                    )
                } else {
                    MetadataSourceStatus::new(MetadataSource::Discogs, "found", None)
                }
            }
            DiscogsLookup::NotFound => MetadataSourceStatus::new(
                MetadataSource::Discogs,
                "notFound",
                Some("Discogs 无匹配 release".to_owned()),
            ),
            DiscogsLookup::Disabled => MetadataSourceStatus::new(
                MetadataSource::Discogs,
                "disabled",
                Some("Discogs 未配置 token（默认关闭）".to_owned()),
            ),
            DiscogsLookup::Unauthorized { status: code } => {
                warnings.push(format!(
                    "Discogs 认证失败 HTTP {code}：请到元数据设置重新保存 token（未阻断其他来源）"
                ));
                MetadataSourceStatus::new(
                    MetadataSource::Discogs,
                    "error",
                    Some(format!("认证失败 HTTP {code}（token 无效/权限不足）")),
                )
            }
            DiscogsLookup::Network { message } => {
                warnings.push(format!("Discogs 查询失败（未阻断）：{message}"));
                MetadataSourceStatus::new(MetadataSource::Discogs, "offline", Some(message))
            }
            DiscogsLookup::Server { status: code } => {
                warnings.push(format!("Discogs 服务器错误 HTTP {code}（未阻断）"));
                MetadataSourceStatus::new(
                    MetadataSource::Discogs,
                    "error",
                    Some(format!("HTTP {code}")),
                )
            }
            DiscogsLookup::Malformed { message } => {
                warnings.push(format!("Discogs 响应损坏（未阻断）：{message}"));
                MetadataSourceStatus::new(MetadataSource::Discogs, "error", Some(message))
            }
        };

        // 文本搜索无候选 → 用 MB 候选条码做一次 UPC 桥。
        if candidates.is_empty() {
            let upc = musicbrainz
                .releases
                .iter()
                .find_map(|release| release.barcode.clone())
                .filter(|barcode| {
                    let digits: String = barcode.chars().filter(char::is_ascii_digit).collect();
                    (8..=14).contains(&digits.len())
                });
            if let Some(upc) = upc {
                let barcode_criteria = DiscogsSearchCriteria {
                    barcode: Some(upc.clone()),
                    ..DiscogsSearchCriteria::default()
                };
                let (lookup, stale_age) = client.search_with(&barcode_criteria, gate);
                if let Some(age) = stale_age {
                    warnings.push(format!("Discogs UPC 查询：{}", stale_cache_note(age)));
                }
                if let DiscogsLookup::Found(response) = lookup {
                    candidates = response
                        .results
                        .iter()
                        .filter_map(discogs::search_result_candidate)
                        .collect();
                    for candidate in &mut candidates {
                        candidate.score += 5;
                        candidate
                            .score_reasons
                            .insert(0, format!("UPC/EAN {upc} 跨源匹配"));
                    }
                    if !candidates.is_empty() {
                        status = MetadataSourceStatus::new(
                            MetadataSource::Discogs,
                            "found",
                            Some(format!("UPC/EAN {upc} 跨源匹配")),
                        );
                    }
                }
            }
        }

        let mut deduped: Vec<MetadataCandidate> = Vec::new();
        for candidate in candidates {
            if !deduped.iter().any(|item| item.id == candidate.id) {
                deduped.push(candidate);
            }
        }
        (deduped, status)
    }

    /// Discogs release 详情 + 曲目 + 封面（R90）。
    ///
    /// 封面为签名 URL（约 6h 时效、Restricted Data）：只即时下载、不缓存字节；
    /// 下载失败时绕过 release 缓存重取一次详情（签名可能已过期），仍失败如实标注。
    fn load_discogs_metadata(
        &self,
        candidate: &MetadataCandidate,
        toc: &Toc,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
    ) -> (Option<MetadataRelease>, Option<MetadataCover>) {
        let Some(client) = self.discogs.as_ref() else {
            return (
                self.summary_only_release(candidate, "Discogs 未配置 token（已跳过）"),
                fetch_cover.then(|| {
                    MetadataCover::empty(
                        CoverArtStatus::NotRequested,
                        MetadataSource::Discogs,
                        candidate.id.clone(),
                        Some("Discogs 未配置 token：未获取封面".to_owned()),
                    )
                }),
            );
        };
        if !discogs::is_valid_release_id(&candidate.id) {
            warnings.push(format!(
                "Discogs release id 非法（需要数字 id）：{:?}",
                candidate.id
            ));
            return (
                self.summary_only_release(candidate, "Discogs release id 非法"),
                None,
            );
        }
        let (lookup, stale_age) = client.release_with(&candidate.id, gate, true);
        if let Some(age) = stale_age {
            warnings.push(format!("Discogs release 详情：{}", stale_cache_note(age)));
        }
        match lookup {
            DiscogsReleaseLookup::Found(release) => {
                let mut detail_candidate = release.to_candidate(Some(toc.audio_track_count()));
                let mut release_warnings = vec![DISCOGS_ATTRIBUTION.to_owned()];
                let tracks = local_metadata_tracks(
                    toc,
                    &mut detail_candidate,
                    release.cd_discs(),
                    &mut release_warnings,
                );
                let cover = if fetch_cover {
                    Some(self.discogs_cover_report(client, &release, gate, warnings))
                } else {
                    None
                };
                (
                    Some(MetadataRelease {
                        candidate: detail_candidate,
                        tracks,
                        warnings: release_warnings,
                    }),
                    cover,
                )
            }
            other => {
                warnings.push(format!(
                    "Discogs release 详情获取失败（仅使用候选摘要字段）：{other}"
                ));
                let cover = fetch_cover.then(|| {
                    MetadataCover::empty(
                        CoverArtStatus::Error,
                        MetadataSource::Discogs,
                        candidate.id.clone(),
                        Some(format!("release 详情获取失败：{other}")),
                    )
                });
                (
                    self.summary_only_release(candidate, &format!("release 详情获取失败：{other}")),
                    cover,
                )
            }
        }
    }

    /// Discogs 封面（签名 URL 即时下载；失败重取详情一次；不缓存图片字节）。
    fn discogs_cover_report(
        &self,
        client: &DiscogsClient,
        release: &DiscogsRelease,
        gate: &HttpGate<'_>,
        warnings: &mut Vec<String>,
    ) -> MetadataCover {
        let id = release.id.to_string();
        let attribution = release.attribution_line();
        let Some(mut url) = release.primary_image_url() else {
            return MetadataCover::empty(
                CoverArtStatus::NoCover,
                MetadataSource::Discogs,
                id,
                Some(format!(
                    "Discogs release 无封面图片（{DISCOGS_ATTRIBUTION}）"
                )),
            );
        };
        let mut refreshed = false;
        loop {
            match client.fetch_cover_with(&url, Some(gate)) {
                Ok(bytes) => {
                    return MetadataCover {
                        status: CoverArtStatus::Fetched,
                        source: MetadataSource::Discogs,
                        id,
                        url: Some(url),
                        bytes: Some(bytes),
                        message: Some(attribution),
                    };
                }
                Err(error) => {
                    if refreshed || error.status == CoverArtStatus::Offline {
                        return MetadataCover::empty(
                            error.status,
                            MetadataSource::Discogs,
                            id,
                            Some(format!(
                                "Discogs 封面获取失败：{}（{DISCOGS_ATTRIBUTION}）",
                                error.message
                            )),
                        );
                    }
                    // 签名 URL 约 6h 时效：绕过缓存重取 release 详情后重试一次。
                    refreshed = true;
                    let (retry, stale_age) = client.release_with(&id, gate, false);
                    if let Some(age) = stale_age {
                        warnings.push(format!("Discogs 封面重试：{}", stale_cache_note(age)));
                    }
                    match retry {
                        DiscogsReleaseLookup::Found(fresh) => match fresh.primary_image_url() {
                            Some(fresh_url) => {
                                url = fresh_url;
                                continue;
                            }
                            None => {
                                return MetadataCover::empty(
                                    CoverArtStatus::NoCover,
                                    MetadataSource::Discogs,
                                    id,
                                    Some("Discogs release 无封面图片".to_owned()),
                                );
                            }
                        },
                        other => {
                            return MetadataCover::empty(
                                CoverArtStatus::Error,
                                MetadataSource::Discogs,
                                id,
                                Some(format!("Discogs 封面重试失败：{other}")),
                            );
                        }
                    }
                }
            }
        }
    }

    /// 「按名称搜索」多源候选（R91：iTunes album/song；R90 追加 Discogs）。
    ///
    /// 不涉及 DiscID/TOC；仅供用户手动搜索候选，选中后由前端调用
    /// `cd_lookup_metadata`（带 `selection`）或专用候选详情命令获取曲目。
    pub fn search_metadata(
        &self,
        query: &str,
        entity: ItunesEntity,
        include_itunes: bool,
        include_discogs: bool,
        gate: &HttpGate<'_>,
    ) -> MetadataSearchReport {
        let normalized = normalize_search_query(query);
        let mut warnings = Vec::new();
        let mut sources = Vec::new();
        let mut groups: Vec<Vec<MetadataCandidate>> = Vec::new();

        if include_itunes {
            match normalized.as_deref() {
                Some(query) => {
                    let storefront = self.config.itunes_storefront.clone();
                    if !itunes::is_valid_storefront(&storefront) {
                        sources.push(MetadataSourceStatus::new(
                            MetadataSource::Itunes,
                            "error",
                            Some(format!("iTunes storefront 非法：{storefront:?}")),
                        ));
                    } else {
                        let (lookup, stale_age) =
                            self.itunes.search_with(query, entity, &storefront, gate);
                        if let Some(age) = stale_age {
                            warnings.push(format!("iTunes：{}", stale_cache_note(age)));
                        }
                        match lookup {
                            ItunesLookup::Found(response) => {
                                let candidates: Vec<MetadataCandidate> = match entity {
                                    ItunesEntity::Album => response
                                        .results
                                        .iter()
                                        .filter(|result| result.is_collection())
                                        .filter_map(|result| result.collection_candidate(None))
                                        .collect(),
                                    ItunesEntity::Song => response
                                        .results
                                        .iter()
                                        .filter_map(ItunesResult::track_candidate)
                                        .collect(),
                                };
                                let mut deduped: Vec<MetadataCandidate> = Vec::new();
                                for candidate in candidates {
                                    if !deduped.iter().any(|item| item.id == candidate.id) {
                                        deduped.push(candidate);
                                    }
                                }
                                if deduped.is_empty() {
                                    sources.push(MetadataSourceStatus::new(
                                        MetadataSource::Itunes,
                                        "notFound",
                                        Some("iTunes 无匹配结果".to_owned()),
                                    ));
                                } else {
                                    sources.push(MetadataSourceStatus::new(
                                        MetadataSource::Itunes,
                                        "found",
                                        None,
                                    ));
                                    groups.push(deduped);
                                }
                            }
                            ItunesLookup::NotFound => sources.push(MetadataSourceStatus::new(
                                MetadataSource::Itunes,
                                "notFound",
                                Some("iTunes 无匹配结果".to_owned()),
                            )),
                            ItunesLookup::Network { message } => {
                                warnings.push(format!("iTunes 搜索失败（未阻断）：{message}"));
                                sources.push(MetadataSourceStatus::new(
                                    MetadataSource::Itunes,
                                    "offline",
                                    Some(message),
                                ));
                            }
                            ItunesLookup::Server { status } => {
                                sources.push(MetadataSourceStatus::new(
                                    MetadataSource::Itunes,
                                    "error",
                                    Some(format!("HTTP {status}")),
                                ))
                            }
                            ItunesLookup::Malformed { message } => {
                                warnings.push(format!("iTunes 响应损坏（未阻断）：{message}"));
                                sources.push(MetadataSourceStatus::new(
                                    MetadataSource::Itunes,
                                    "error",
                                    Some(message),
                                ));
                            }
                        }
                    }
                }
                None => sources.push(MetadataSourceStatus::new(
                    MetadataSource::Itunes,
                    "notChecked",
                    Some("搜索词为空".to_owned()),
                )),
            }
        } else {
            sources.push(MetadataSourceStatus::new(
                MetadataSource::Itunes,
                "disabled",
                Some("iTunes 来源已在设置中关闭".to_owned()),
            ));
        }

        if include_discogs {
            match (self.discogs.as_ref(), normalized.as_deref()) {
                (Some(client), Some(query)) => {
                    let criteria = DiscogsSearchCriteria::from_query(query);
                    let (lookup, stale_age) = client.search_with(&criteria, gate);
                    if let Some(age) = stale_age {
                        warnings.push(format!("Discogs：{}", stale_cache_note(age)));
                    }
                    match lookup {
                        DiscogsLookup::Found(response) => {
                            let candidates: Vec<MetadataCandidate> = response
                                .results
                                .iter()
                                .filter_map(discogs::search_result_candidate)
                                .collect();
                            if candidates.is_empty() {
                                sources.push(MetadataSourceStatus::new(
                                    MetadataSource::Discogs,
                                    "notFound",
                                    Some("Discogs 无匹配 release".to_owned()),
                                ));
                            } else {
                                sources.push(MetadataSourceStatus::new(
                                    MetadataSource::Discogs,
                                    "found",
                                    None,
                                ));
                                groups.push(candidates);
                            }
                        }
                        DiscogsLookup::NotFound => sources.push(MetadataSourceStatus::new(
                            MetadataSource::Discogs,
                            "notFound",
                            Some("Discogs 无匹配 release".to_owned()),
                        )),
                        DiscogsLookup::Disabled => sources.push(MetadataSourceStatus::new(
                            MetadataSource::Discogs,
                            "disabled",
                            Some("Discogs 未配置 token（默认关闭）".to_owned()),
                        )),
                        DiscogsLookup::Unauthorized { status } => {
                            warnings.push(format!(
                                "Discogs 认证失败 HTTP {status}：请到元数据设置重新保存 token"
                            ));
                            sources.push(MetadataSourceStatus::new(
                                MetadataSource::Discogs,
                                "error",
                                Some(format!("认证失败 HTTP {status}")),
                            ));
                        }
                        DiscogsLookup::Network { message } => {
                            warnings.push(format!("Discogs 搜索失败（未阻断）：{message}"));
                            sources.push(MetadataSourceStatus::new(
                                MetadataSource::Discogs,
                                "offline",
                                Some(message),
                            ));
                        }
                        DiscogsLookup::Server { status } => {
                            sources.push(MetadataSourceStatus::new(
                                MetadataSource::Discogs,
                                "error",
                                Some(format!("HTTP {status}")),
                            ))
                        }
                        DiscogsLookup::Malformed { message } => {
                            warnings.push(format!("Discogs 响应损坏（未阻断）：{message}"));
                            sources.push(MetadataSourceStatus::new(
                                MetadataSource::Discogs,
                                "error",
                                Some(message),
                            ));
                        }
                    }
                }
                (None, _) => sources.push(MetadataSourceStatus::new(
                    MetadataSource::Discogs,
                    "disabled",
                    Some("Discogs 未配置 token（默认关闭）".to_owned()),
                )),
                (Some(_), None) => sources.push(MetadataSourceStatus::new(
                    MetadataSource::Discogs,
                    "notChecked",
                    Some("搜索词为空".to_owned()),
                )),
            }
        }

        MetadataSearchReport {
            candidates: merge_candidates(groups, &MetadataSource::default_priority()),
            query: normalized,
            sources,
            warnings,
        }
    }

    /// 平台客户端（R92；单独查询/测试用）。
    pub fn platform(&self) -> &PlatformClient {
        &self.platform
    }

    /// 实验性平台 URL 元数据（R92）：用户手动粘贴**一个** URL → 公开页面/公开 API。
    ///
    /// - 只分类 URL；实际请求只发往代码内构造的固定 URL/白名单域名；
    /// - Apple Music → 公开 iTunes Lookup；Spotify → 公开 oEmbed；网易云 → 仅单曲页；
    /// - 网易云专辑页为 SPA 外壳 → `unsupported`（如实说明，不逆向/不伪装爬虫）；
    /// - 失败只写 `sources`/`warnings`，不 panic、不伪造；封面受 `fetch_cover` 控制。
    pub fn lookup_platform_url(
        &self,
        toc: &Toc,
        url: &str,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
    ) -> DiscMetadataReport {
        match platform::classify_platform_url(url) {
            PlatformUrl::Unsupported { reason } => self.platform_report(
                toc,
                None,
                "unsupported",
                Some(reason.clone()),
                Vec::new(),
                None,
                None,
                vec![reason],
            ),
            PlatformUrl::NeteaseAlbum { album_id } => {
                let message = format!(
                    "网易云专辑页（id {album_id}）是 SPA 外壳：不解析、不伪装搜索引擎、不调用社区逆向 API。请粘贴单曲 URL 或手工填写/用 MB/Discogs/iTunes 按名称搜索"
                );
                self.platform_report(
                    toc,
                    Some(MetadataSource::Netease),
                    "unsupported",
                    Some(message.clone()),
                    Vec::new(),
                    None,
                    None,
                    vec![message],
                )
            }
            PlatformUrl::AppleMusicAlbum {
                storefront,
                album_id,
                song_id,
            } => self.lookup_apple_platform(
                toc,
                url,
                &storefront,
                &album_id,
                song_id.as_deref(),
                fetch_cover,
                gate,
            ),
            PlatformUrl::Spotify { kind, id } => {
                self.lookup_spotify_platform(toc, url, kind, &id, fetch_cover, gate)
            }
            PlatformUrl::NeteaseSong { song_id } => {
                self.lookup_netease_platform(toc, url, &song_id, fetch_cover, gate)
            }
        }
    }

    /// Apple Music URL → 公开 iTunes Lookup（不使用 MusicKit/JWT）。
    fn lookup_apple_platform(
        &self,
        toc: &Toc,
        url: &str,
        storefront: &str,
        album_id: &str,
        song_id: Option<&str>,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
    ) -> DiscMetadataReport {
        let mut warnings = Vec::new();
        if !itunes::is_valid_itunes_id(album_id) || !itunes::is_valid_storefront(storefront) {
            let message = "Apple Music URL 的 album id/storefront 非法".to_owned();
            return self.platform_report(
                toc,
                Some(MetadataSource::AppleMusic),
                "error",
                Some(message.clone()),
                Vec::new(),
                None,
                None,
                vec![message],
            );
        }
        let (lookup, stale_age) = self
            .itunes
            .lookup_collection_with(album_id, storefront, gate);
        if let Some(age) = stale_age {
            warnings.push(format!("iTunes：{}", stale_cache_note(age)));
        }
        match lookup {
            ItunesLookup::Found(response) => {
                let collection_id = album_id.parse::<u64>().ok();
                let expected = toc.audio_track_count();
                let mut candidate = collection_id
                    .and_then(|id| {
                        itunes::collection_candidate_from_results(
                            &response.results,
                            id,
                            Some(expected),
                        )
                    })
                    .unwrap_or_else(|| {
                        MetadataCandidate::new(MetadataSource::AppleMusic, album_id, String::new())
                    });
                candidate.source = MetadataSource::AppleMusic;
                candidate.experimental = true;
                candidate.source_url = Some(url.to_owned());
                candidate.score_reasons.insert(
                    0,
                    "Apple Music URL → 公开 iTunes Lookup（未使用 MusicKit/JWT）".to_owned(),
                );
                if let Some(song_id) = song_id {
                    candidate
                        .score_reasons
                        .insert(0, format!("URL 指向单曲 id {song_id}（仍按专辑拉取曲目）"));
                }
                let tracks = collection_id
                    .map(|id| itunes::tracks_from_results(&response.results, id))
                    .unwrap_or_default();
                let mut release_warnings = vec![platform::apple_lookup_note(album_id)];
                if tracks.is_empty() {
                    release_warnings
                        .push("iTunes Lookup 未返回曲目列表（仅专辑字段可用）".to_owned());
                }
                let cover = if fetch_cover {
                    self.apple_platform_cover(&candidate, gate)
                } else {
                    None
                };
                self.platform_report(
                    toc,
                    Some(MetadataSource::AppleMusic),
                    "found",
                    None,
                    vec![candidate.clone()],
                    Some(MetadataRelease {
                        candidate,
                        tracks,
                        warnings: release_warnings,
                    }),
                    cover,
                    warnings,
                )
            }
            other => {
                let message = format!("Apple Music URL → iTunes Lookup 失败：{other}");
                warnings.push(message.clone());
                let cover = fetch_cover.then(|| {
                    MetadataCover::empty(
                        CoverArtStatus::Error,
                        MetadataSource::AppleMusic,
                        album_id,
                        Some(message.clone()),
                    )
                });
                self.platform_report(
                    toc,
                    Some(MetadataSource::AppleMusic),
                    "error",
                    Some(message),
                    Vec::new(),
                    None,
                    cover,
                    warnings,
                )
            }
        }
    }

    /// Apple Music 封面（复用 iTunes artwork：1000→尺寸校验→100 回退）。
    fn apple_platform_cover(
        &self,
        candidate: &MetadataCandidate,
        gate: &HttpGate<'_>,
    ) -> Option<MetadataCover> {
        if !self.config.itunes_cover_candidates {
            return Some(MetadataCover::empty(
                CoverArtStatus::NotRequested,
                MetadataSource::AppleMusic,
                candidate.id.clone(),
                Some(
                    "设置已关闭「iTunes 作为封面候选」（Apple Music URL 复用 iTunes artwork）"
                        .to_owned(),
                ),
            ));
        }
        let artwork_url_100 = candidate
            .artwork_url
            .as_deref()
            .and_then(|url| itunes::artwork_url_with_size(url, 100))
            .or_else(|| candidate.artwork_url.clone());
        let Some(artwork_url_100) = artwork_url_100 else {
            return Some(MetadataCover::empty(
                CoverArtStatus::NoCover,
                MetadataSource::AppleMusic,
                candidate.id.clone(),
                Some("iTunes Lookup 结果没有 artworkUrl100".to_owned()),
            ));
        };
        match self.itunes.fetch_artwork_with(&artwork_url_100, Some(gate)) {
            Ok(artwork) => Some(MetadataCover {
                status: CoverArtStatus::Fetched,
                source: MetadataSource::AppleMusic,
                id: candidate.id.clone(),
                url: Some(artwork.url),
                bytes: Some(artwork.bytes),
                message: artwork.message,
            }),
            Err(error) => Some(MetadataCover::empty(
                error.status,
                MetadataSource::AppleMusic,
                candidate.id.clone(),
                Some(error.message),
            )),
        }
    }

    /// Spotify URL → 公开 oEmbed（无曲目列表，如实说明）。
    fn lookup_spotify_platform(
        &self,
        toc: &Toc,
        url: &str,
        kind: SpotifyKind,
        id: &str,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
    ) -> DiscMetadataReport {
        let mut warnings = Vec::new();
        let fetch = self.platform.fetch_spotify_oembed(url, gate);
        match fetch {
            PlatformFetch::Found(oembed) => {
                let classified = PlatformUrl::Spotify {
                    kind,
                    id: id.to_owned(),
                };
                let Some(candidate) = platform::spotify_candidate(&classified, &oembed, url) else {
                    let message = "Spotify oEmbed 结果缺少可用字段（title）".to_owned();
                    return self.platform_report(
                        toc,
                        Some(MetadataSource::Spotify),
                        "error",
                        Some(message.clone()),
                        Vec::new(),
                        None,
                        None,
                        vec![message],
                    );
                };
                let release_warnings = vec![
                    "Spotify oEmbed 仅公开 title/thumbnail/author，不提供曲目列表（实验性）"
                        .to_owned(),
                ];
                let cover = if fetch_cover {
                    self.platform_cover_from_url(
                        MetadataSource::Spotify,
                        id,
                        candidate.artwork_url.as_deref(),
                        gate,
                    )
                } else {
                    None
                };
                self.platform_report(
                    toc,
                    Some(MetadataSource::Spotify),
                    "found",
                    None,
                    vec![candidate.clone()],
                    Some(MetadataRelease {
                        candidate,
                        tracks: Vec::new(),
                        warnings: release_warnings,
                    }),
                    cover,
                    warnings,
                )
            }
            other => {
                let message = format!("Spotify oEmbed 获取失败：{other:?}");
                warnings.push(message.clone());
                self.platform_report(
                    toc,
                    Some(MetadataSource::Spotify),
                    if matches!(other, PlatformFetch::Network { .. }) {
                        "offline"
                    } else {
                        "error"
                    },
                    Some(message.clone()),
                    Vec::new(),
                    None,
                    fetch_cover.then(|| {
                        MetadataCover::empty(
                            CoverArtStatus::Error,
                            MetadataSource::Spotify,
                            id,
                            Some(message),
                        )
                    }),
                    warnings,
                )
            }
        }
    }

    /// 网易云单曲 URL → 公开页面 JSON-LD/OG（专辑页明确不支持）。
    fn lookup_netease_platform(
        &self,
        toc: &Toc,
        url: &str,
        song_id: &str,
        fetch_cover: bool,
        gate: &HttpGate<'_>,
    ) -> DiscMetadataReport {
        let mut warnings = Vec::new();
        let fetch = self.platform.fetch_netease_song_page(song_id, gate);
        match fetch {
            PlatformFetch::Found(page) => {
                let Some(release) = platform::netease_release(&page, song_id, url) else {
                    let message = "网易云页面缺少公开曲名（JSON-LD/OG 均未命中）".to_owned();
                    return self.platform_report(
                        toc,
                        Some(MetadataSource::Netease),
                        "error",
                        Some(message.clone()),
                        Vec::new(),
                        None,
                        None,
                        vec![message],
                    );
                };
                let candidate = release.candidate.clone();
                let cover = if fetch_cover {
                    self.platform_cover_from_url(
                        MetadataSource::Netease,
                        song_id,
                        page.image.as_deref(),
                        gate,
                    )
                } else {
                    None
                };
                self.platform_report(
                    toc,
                    Some(MetadataSource::Netease),
                    "found",
                    None,
                    vec![candidate],
                    Some(release),
                    cover,
                    warnings,
                )
            }
            other => {
                let message = format!("网易云单曲页获取失败：{other:?}");
                warnings.push(message.clone());
                self.platform_report(
                    toc,
                    Some(MetadataSource::Netease),
                    if matches!(other, PlatformFetch::Network { .. }) {
                        "offline"
                    } else {
                        "error"
                    },
                    Some(message.clone()),
                    Vec::new(),
                    None,
                    fetch_cover.then(|| {
                        MetadataCover::empty(
                            CoverArtStatus::Error,
                            MetadataSource::Netease,
                            song_id,
                            Some(message),
                        )
                    }),
                    warnings,
                )
            }
        }
    }

    /// 平台封面：仅允许官方 CDN 白名单；失败如实标注。
    fn platform_cover_from_url(
        &self,
        source: MetadataSource,
        id: &str,
        image_url: Option<&str>,
        gate: &HttpGate<'_>,
    ) -> Option<MetadataCover> {
        let Some(image_url) = image_url.filter(|url| !url.is_empty()) else {
            return Some(MetadataCover::empty(
                CoverArtStatus::NoCover,
                source,
                id,
                Some("平台结果没有封面 URL".to_owned()),
            ));
        };
        if !platform::is_allowed_image_url(image_url) {
            return Some(MetadataCover::empty(
                CoverArtStatus::NotRequested,
                source,
                id,
                Some(platform::image_host_note(image_url)),
            ));
        }
        match self.platform.fetch_cover_with(image_url, Some(gate)) {
            Ok(bytes) => Some(MetadataCover {
                status: CoverArtStatus::Fetched,
                source,
                id: id.to_owned(),
                url: Some(image_url.to_owned()),
                bytes: Some(bytes),
                message: Some(
                    "实验性平台来源封面（仅用于个人抓轨文件；请遵守平台条款）".to_owned(),
                ),
            }),
            Err(error) => Some(MetadataCover::empty(
                error.status,
                source,
                id,
                Some(error.message),
            )),
        }
    }

    /// 平台 URL 报告统一构造（MB 状态如实为 `notChecked`：平台源不使用 DiscID）。
    #[allow(clippy::too_many_arguments)]
    fn platform_report(
        &self,
        toc: &Toc,
        source: Option<MetadataSource>,
        status: &str,
        message: Option<String>,
        candidates: Vec<MetadataCandidate>,
        selected: Option<MetadataRelease>,
        cover: Option<MetadataCover>,
        warnings: Vec<String>,
    ) -> DiscMetadataReport {
        DiscMetadataReport {
            musicbrainz: MbReport {
                status: MbStatus::NotChecked,
                discid: ids::mb_discid(toc).ok(),
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: Some(
                    "平台 URL 源不使用 DiscID/TOC（仅用户粘贴 URL 后的公开页面/公开 API）"
                        .to_owned(),
                ),
            },
            candidates,
            selected,
            cover,
            sources: source
                .map(|source| MetadataSourceStatus::new(source, status, message))
                .into_iter()
                .collect(),
            warnings,
        }
    }

    /// CTDB verify（需要整盘音频镜像；只校验不修复）。
    ///
    /// 兼容入口：不取消（无抓轨取消闭包），仍受总时限约束。
    pub fn verify_ctdb(&self, toc: &Toc, image_pcm: &[u8]) -> CtdbVerdict {
        let never = HttpGate::never();
        self.verify_ctdb_with(toc, image_pcm, &never).0
    }
    /// 可取消/有时限的 CTDB verify。
    ///
    /// 返回 `(结论, 过期缓存年龄)`：年龄 `Some` 表示 CTDB 数据库响应来自离线
    /// 过期缓存回退，调用方必须写 warning/log。
    pub fn verify_ctdb_with(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        gate: &HttpGate<'_>,
    ) -> (CtdbVerdict, Option<Duration>) {
        self.ctdb.verify_with(toc, image_pcm, gate)
    }
}

impl Default for OnlineClient {
    fn default() -> Self {
        Self::new()
    }
}

/// 真实网络测试总开关：`BLUSHIFT_ONLINE_TEST=1`。
///
/// 所有 `live_*` 测试都带 `#[ignore]` 且先检查本开关；未设置时测试直接
/// return，**即使显式 `--ignored` 也不会联网**。
#[cfg(test)]
pub(crate) fn live_online_tests_enabled() -> bool {
    std::env::var("BLUSHIFT_ONLINE_TEST").as_deref() == Ok("1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::crc::{ArChecksums, ar_crc_v1_v2};
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;
    use crate::cd::toc::{Toc, TrackKind};

    fn pattern_pcm(sample_pairs: u32, seed: u32) -> Vec<u8> {
        (0..sample_pairs)
            .flat_map(|i| {
                let value = (i as u64)
                    .wrapping_mul(2_654_435_761)
                    .wrapping_add(seed as u64) as u32;
                value.to_le_bytes()
            })
            .collect()
    }

    /// 3 音频轨、纯音频 Toc（与 AR/MB 测试一致）。
    fn toc_three_tracks() -> Toc {
        Toc::from_starts(&[0, 15_000, 45_000], 67_500).unwrap()
    }

    fn track_crcs() -> Vec<ArChecksums> {
        vec![
            ar_crc_v1_v2(&pattern_pcm(300_000, 1), true, false).unwrap(),
            ar_crc_v1_v2(&pattern_pcm(7_000, 2), false, false).unwrap(),
            ar_crc_v1_v2(&pattern_pcm(9_000, 3), false, true).unwrap(),
        ]
    }

    fn ar_binary(track_crcs: &[ArChecksums]) -> Vec<u8> {
        let ids = ids::accurate_rip_ids(&toc_three_tracks()).unwrap();
        let mut bytes = Vec::new();
        bytes.push(track_crcs.len() as u8);
        bytes.extend_from_slice(&ids.id1.to_le_bytes());
        bytes.extend_from_slice(&ids.id2.to_le_bytes());
        bytes.extend_from_slice(&ids.cddb.to_le_bytes());
        for crc in track_crcs {
            bytes.push(7); // confidence
            bytes.extend_from_slice(&crc.v1.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes()); // Frame450
        }
        bytes
    }

    const MB_JSON: &str = r#"{
        "id": "discid-fixture",
        "release-count": 1,
        "releases": [
            {
                "id": "release-fixture-mbid",
                "title": "Fixture Album",
                "status": "Official",
                "date": "2001-02-03",
                "country": "US",
                "track-count": 3
            }
        ]
    }"#;

    const CAA_JSON: &str = r#"{"images": [{"front": true, "approved": true, "image": "https://coverartarchive.org/front.jpg",
        "thumbnails": {"1200": "https://coverartarchive.org/front-1200.jpg"}}]}"#;

    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 1, 2, 3];

    fn client(mock: Arc<MockTransport>, clock: Arc<TestClock>) -> OnlineClient {
        let config = OnlineConfig {
            user_agent: "Blushift-test/0.1 (https://example.test)".to_owned(),
            mb_min_interval: Duration::from_millis(1100),
            cache_ttl: Duration::from_secs(60),
            connect_timeout: Duration::from_millis(100),
            request_timeout: Duration::from_millis(200),
            cover_request_timeout: Duration::from_millis(150),
            check_budget: DEFAULT_CHECK_BUDGET,
            ar_https_fallback: true,
            ..OnlineConfig::default()
        };
        OnlineClient::with_parts(config, mock, clock)
    }

    /// 带自定义总时限的客户端：验证总预算中止路径。
    fn client_with_budget(
        mock: Arc<MockTransport>,
        clock: Arc<TestClock>,
        check_budget: Duration,
    ) -> OnlineClient {
        let config = OnlineConfig {
            user_agent: "Blushift-test/0.1 (https://example.test)".to_owned(),
            mb_min_interval: Duration::from_millis(1100),
            cache_ttl: Duration::from_secs(60),
            connect_timeout: Duration::from_millis(100),
            request_timeout: Duration::from_millis(200),
            cover_request_timeout: Duration::from_millis(150),
            check_budget,
            ar_https_fallback: true,
            ..OnlineConfig::default()
        };
        OnlineClient::with_parts(config, mock, clock)
    }

    #[test]
    fn check_disc_online_combines_ar_mb_and_cover() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("application/octet-stream"), ar_binary(&track_crcs()));
        mock.push_json(MB_JSON);
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), JPEG);
        let clock = TestClock::new();
        let online = client(mock.clone(), clock);

        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &track_crcs(),
            &OnlineCheckOptions {
                cover_release_mbid: Some("release-fixture-mbid".to_owned()),
                ..OnlineCheckOptions::default()
            },
        );

        assert_eq!(report.ar.status, ArStatus::Verified);
        assert_eq!(report.ar.matches.as_ref().unwrap().verified_tracks, 3);
        assert_eq!(report.musicbrainz.status, MbStatus::Found);
        assert_eq!(report.musicbrainz.releases.len(), 1);
        assert_eq!(report.musicbrainz.suggestions.len(), 1);

        let cover = report.cover_art.as_ref().unwrap();
        assert_eq!(cover.status, CoverArtStatus::Fetched);
        assert_eq!(cover.bytes.as_deref(), Some(JPEG));
        assert_eq!(
            cover.url.as_deref(),
            Some("https://coverartarchive.org/front-1200.jpg")
        );

        let lines = report.summary_lines();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("Accurately ripped"));
        assert!(lines[1].contains("release candidate"));
        assert!(lines[2].contains("Cover Art: downloaded"));
    }

    #[test]
    fn ar_failure_does_not_block_musicbrainz() {
        let mock = Arc::new(MockTransport::new());
        // AR：https/http 各重试 5 次都断网（R88）；MB 正常；封面用 MB 最佳候选。
        for _ in 0..10 {
            mock.push_error("offline");
        }
        mock.push_json(MB_JSON);
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), JPEG);
        let online = client(mock.clone(), TestClock::new());

        let report = online.check_disc_online(&toc_three_tracks(), &track_crcs());
        assert_eq!(report.ar.status, ArStatus::Offline);
        // R88：网络失败必须是「未校验（网络）」，诊断含 attempts/host 且不写成校验失败。
        assert_eq!(
            report.ar.outcome(),
            crate::cd::online::VerificationOutcome::NetworkFailure
        );
        let diagnostics = report.ar.diagnostics().expect("网络失败必须带可复制诊断");
        assert!(
            diagnostics.contains("[CD_ONLINE_NETWORK_FAILURE]"),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("attempts="), "{diagnostics}");
        assert!(diagnostics.contains("不代表抓轨结果错误"), "{diagnostics}");
        assert_eq!(report.musicbrainz.status, MbStatus::Found);
        assert_eq!(
            report.cover_art.as_ref().unwrap().status,
            CoverArtStatus::Fetched
        );
    }

    #[test]
    fn musicbrainz_failure_does_not_block_ar() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("application/octet-stream"), ar_binary(&track_crcs()));
        mock.push_error("offline"); // MB
        let online = client(mock.clone(), TestClock::new());

        let report = online.check_disc_online(&toc_three_tracks(), &track_crcs());
        assert_eq!(report.ar.status, ArStatus::Verified);
        assert_eq!(report.musicbrainz.status, MbStatus::Offline);
        // 没有 release MBID → 封面 NotRequested。
        let cover = report.cover_art.as_ref().unwrap();
        assert_eq!(cover.status, CoverArtStatus::NotRequested);
    }

    #[test]
    fn cover_art_uses_explicit_mbid_even_when_musicbrainz_offline() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("application/octet-stream"), ar_binary(&track_crcs()));
        // R88：MB 网络失败会在单 URL 上有界重试 3 次后才降级。
        for _ in 0..3 {
            mock.push_error("offline");
        }
        mock.push_status(404); // CAA：无封面
        let online = client(mock.clone(), TestClock::new());

        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &track_crcs(),
            &OnlineCheckOptions {
                cover_release_mbid: Some("explicit-mbid".to_owned()),
                ..OnlineCheckOptions::default()
            },
        );
        assert_eq!(report.musicbrainz.status, MbStatus::Offline);
        assert_eq!(
            report.cover_art.as_ref().unwrap().status,
            CoverArtStatus::NoCover
        );
    }

    #[test]
    fn ar_not_listed_and_not_verified_states() {
        // 未收录：https 404 + http 404。
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        mock.push_status(404);
        mock.push_json(r#"{"id": "d", "releases": []}"#);
        let online = client(mock.clone(), TestClock::new());
        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &track_crcs(),
            &OnlineCheckOptions {
                fetch_cover_art: false,
                ..OnlineCheckOptions::default()
            },
        );
        assert_eq!(report.ar.status, ArStatus::NotListed);
        assert!(report.ar.summary_line().contains("not in database"));

        // 在库但 CRC 全不匹配：用错误 CRC。
        let mock = Arc::new(MockTransport::new());
        let wrong = vec![
            ArChecksums { v1: 1, v2: 2 },
            ArChecksums { v1: 3, v2: 4 },
            ArChecksums { v1: 5, v2: 6 },
        ];
        let binary = ar_binary(&track_crcs());
        mock.push_bytes(Some("application/octet-stream"), binary);
        mock.push_json(MB_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &wrong,
            &OnlineCheckOptions {
                fetch_cover_art: false,
                ..OnlineCheckOptions::default()
            },
        );
        assert_eq!(report.ar.status, ArStatus::NotVerified);
        assert_eq!(report.ar.matches.as_ref().unwrap().verified_tracks, 0);
    }

    #[test]
    fn ar_success_html_page_is_unverified_error_not_not_listed() {
        // 2xx HTML 错误页不是「未收录」：必须落到 Error/未校验，且 outcome
        // 不能是 NotInDatabase（灰）或 ChecksumMismatch（红/坏 rip）。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            200,
            Some("text/html; charset=utf-8"),
            "<html>server error</html>",
        ));
        mock.push_json(MB_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &track_crcs(),
            &OnlineCheckOptions {
                fetch_cover_art: false,
                ..OnlineCheckOptions::default()
            },
        );

        assert_eq!(report.ar.status, ArStatus::Error);
        assert_eq!(report.ar.outcome(), VerificationOutcome::ServerError);
        let message = report.ar.message.as_deref().unwrap_or_default();
        assert!(message.contains("无法判断是否收录"), "{message}");
        assert!(!message.contains("损坏"), "{message}");
        // AR 异常不影响 MusicBrainz（独立降级）。
        assert_eq!(report.musicbrainz.status, MbStatus::Found);
    }

    #[test]
    fn ar_skips_matching_when_crc_count_mismatch() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &track_crcs()[..2],
            &OnlineCheckOptions {
                fetch_cover_art: false,
                ..OnlineCheckOptions::default()
            },
        );
        assert_eq!(report.ar.status, ArStatus::NotChecked);
        assert_eq!(report.musicbrainz.status, MbStatus::Found);
        // 未发 AR 请求：只剩 MB 一次请求。
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn check_can_disable_every_online_lookup() {
        let mock = Arc::new(MockTransport::new());
        let online = client(mock.clone(), TestClock::new());
        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &track_crcs(),
            &OnlineCheckOptions {
                include_accurate_rip: false,
                include_musicbrainz: false,
                fetch_cover_art: false,
                cover_release_mbid: None,
            },
        );
        assert_eq!(report.ar.status, ArStatus::NotChecked);
        assert_eq!(report.musicbrainz.status, MbStatus::NotChecked);
        assert!(report.cover_art.is_none());
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn ar_not_checked_message_propagates_id_error_reason() {
        // Nit（R33）：R28 让 accurate_rip_ids 新增 InvalidToc 后，check_accuraterip
        // 不得再固定提示「TOC 没有音频轨」而 `.ok()` 吞掉错误原因。
        let mock = Arc::new(MockTransport::new());
        let online = client(mock.clone(), TestClock::new());
        let options = OnlineCheckOptions {
            include_musicbrainz: false,
            fetch_cover_art: false,
            ..OnlineCheckOptions::default()
        };

        // ① 无音频轨：透传 IdError::NoAudioTracks 的说明。
        let data_only = Toc::from_layout(&[(0, TrackKind::Data, None)], 10_000).unwrap();
        let report = online.check_disc_online_with(&data_only, &[], &options);
        assert_eq!(report.ar.status, ArStatus::NotChecked);
        let message = report.ar.message.as_deref().unwrap_or_default();
        assert!(message.contains("没有音频轨"), "{message}");
        assert!(message.contains("AccurateRip"), "{message}");

        // ② InvalidToc（leadout = u32::MAX 使 CDDB 长度字段超出 16 位）：
        // 原因必须透传，而不是误导成「没有音频轨」。
        let overflow = Toc::from_starts(&[0], u32::MAX).unwrap();
        assert!(matches!(
            ids::accurate_rip_ids(&overflow),
            Err(ids::IdError::InvalidToc { .. })
        ));
        let report = online.check_disc_online_with(&overflow, &[], &options);
        assert_eq!(report.ar.status, ArStatus::NotChecked);
        let message = report.ar.message.as_deref().unwrap_or_default();
        assert!(message.contains("TOC 无法用于 Disc ID"), "{message}");
        assert!(message.contains("AccurateRip"), "{message}");

        // Disc ID 在传输层之前就失败：不得发出网络请求。
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn repeated_checks_use_cache_and_do_not_repeat_requests() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("application/octet-stream"), ar_binary(&track_crcs()));
        mock.push_json(MB_JSON);
        let online = client(mock.clone(), TestClock::new());

        let options = OnlineCheckOptions {
            fetch_cover_art: false,
            ..OnlineCheckOptions::default()
        };
        let first = online.check_disc_online_with(&toc_three_tracks(), &track_crcs(), &options);
        let second = online.check_disc_online_with(&toc_three_tracks(), &track_crcs(), &options);
        assert_eq!(first, second);
        // AR 1 次 + MB 1 次；第二次全部走缓存。
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn ctdb_verify_is_available_via_client() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("text/xml"),
            r#"<ctdb status="stable"><entry crc32="00000000" confidence="1" stride="5880" toc="0:300:700"/></ctdb>"#,
        );
        let online = client(mock.clone(), TestClock::new());
        // 小 TOC（700 帧 ≈ 1.6 MB PCM），避免测试分配 GB 级内存。
        let toc = Toc::from_starts(&[0, 300], 700).unwrap();
        let image = vec![0u8; 700 * 2352];
        let verdict = online.verify_ctdb(&toc, &image);
        assert!(!verdict.is_verified(), "全零镜像 CTDBID 不应等于 0");
    }

    #[test]
    fn check_disc_online_with_cancel_aborts_without_requests() {
        // W3：抓轨取消闭包传入在线校验 → 所有子查询立即返回「未校验」且零请求。
        let mock = Arc::new(MockTransport::new());
        let online = client(mock.clone(), TestClock::new());
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let report = online.check_disc_online_with_cancel(
            &toc_three_tracks(),
            &track_crcs(),
            &OnlineCheckOptions {
                cover_release_mbid: Some("explicit-mbid".to_owned()),
                ..OnlineCheckOptions::default()
            },
            &check,
        );
        assert_eq!(report.ar.status, ArStatus::Offline);
        assert_eq!(report.musicbrainz.status, MbStatus::Offline);
        assert_eq!(
            report.cover_art.as_ref().unwrap().status,
            CoverArtStatus::Offline
        );
        assert_eq!(mock.request_count(), 0, "取消后不得发出任何在线请求");
        assert!(
            report.summary_lines().iter().all(|line| {
                line.contains("not checked")
                    || line.contains("not fetched")
                    || line.contains("not requested")
            }),
            "{:?}",
            report.summary_lines()
        );
    }

    #[test]
    fn check_disc_online_total_budget_exhaustion_aborts_without_requests() {
        // W3：离线黑洞时 AR/MB/CTDB 串行不能叠加超时；总预算为 0 时一次都不发。
        let mock = Arc::new(MockTransport::new());
        let online = client_with_budget(mock.clone(), TestClock::new(), Duration::ZERO);
        let report = online.check_disc_online_with_cancel(
            &toc_three_tracks(),
            &track_crcs(),
            &OnlineCheckOptions {
                cover_release_mbid: Some("explicit-mbid".to_owned()),
                ..OnlineCheckOptions::default()
            },
            &|| false,
        );
        assert_eq!(report.ar.status, ArStatus::Offline);
        assert_eq!(report.musicbrainz.status, MbStatus::Offline);
        assert_eq!(mock.request_count(), 0, "预算耗尽后不得发出在线请求");
    }

    #[test]
    fn stale_cache_fallback_is_surfaced_as_warnings() {
        // W2：网络失败 → 各客户端回退过期缓存，编排层把「数据可能过期」写入
        // warnings（log notes），绝不静默当成新鲜结论。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("application/octet-stream"), ar_binary(&track_crcs()));
        mock.push_json(MB_JSON);
        let clock = TestClock::new();
        let online = client(mock.clone(), clock.clone());
        let options = OnlineCheckOptions {
            fetch_cover_art: false,
            ..OnlineCheckOptions::default()
        };
        let fresh = online.check_disc_online_with(&toc_three_tracks(), &track_crcs(), &options);
        assert_eq!(fresh.ar.status, ArStatus::Verified);
        assert!(
            fresh.stale_fallback_warnings().is_empty(),
            "新鲜结果不应有告警"
        );

        clock.advance(Duration::from_secs(2 * 3600));
        // AR 两次传输错误（https+http），MB 超时；都能回退过期缓存。
        mock.push_error("offline");
        mock.push_error("offline");
        mock.push_timeout("offline");
        let stale = online.check_disc_online_with(&toc_three_tracks(), &track_crcs(), &options);
        assert_eq!(stale.ar.status, ArStatus::Verified, "应回退 AR 过期命中");
        assert_eq!(
            stale.musicbrainz.status,
            MbStatus::Found,
            "应回退 MB 过期结果"
        );
        let warnings = stale.stale_fallback_warnings();
        assert_eq!(warnings.len(), 2, "AR + MB 各一条告警：{warnings:?}");
        assert!(warnings.iter().all(|w| w.contains(STALE_CACHE_MARKER)));
        assert!(
            stale.ar.summary_line().contains(STALE_CACHE_MARKER),
            "log 摘要必须能看到过期回退：{}",
            stale.ar.summary_line()
        );
        assert!(
            stale
                .musicbrainz
                .summary_line()
                .contains(STALE_CACHE_MARKER)
        );
    }

    #[test]
    fn expired_no_cover_cache_is_marked_stale_after_network_failure() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let online = client(mock.clone(), clock.clone());
        let gate = HttpGate::never();
        mock.push_status(404);
        let fresh = online.check_cover_art("release-fixture", &gate);
        assert_eq!(fresh.status, CoverArtStatus::NoCover);
        assert!(fresh.message.is_none());

        clock.advance(online.config().cache_ttl + Duration::from_secs(1));
        for _ in 0..3 {
            mock.push_timeout("offline");
        }
        let stale = online.check_cover_art("release-fixture", &gate);
        assert_eq!(stale.status, CoverArtStatus::NoCover);
        assert!(is_stale_cache_note(stale.message.as_deref().unwrap()));
    }

    #[test]
    fn oversized_online_response_maps_to_error_without_panicking() {
        // W4：MB 响应 > 1 MiB → 状态 Error + 稳定错误码（不会整包读入参与解析）。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("application/json"),
            vec![b'{'; MAX_JSON_RESPONSE_BYTES + 1],
        );
        let online = client(mock.clone(), TestClock::new());
        let report = online.check_disc_online_with(
            &toc_three_tracks(),
            &[],
            &OnlineCheckOptions {
                include_accurate_rip: false,
                fetch_cover_art: false,
                ..OnlineCheckOptions::default()
            },
        );
        assert_eq!(report.musicbrainz.status, MbStatus::Error);
        let message = report.musicbrainz.message.as_deref().unwrap_or_default();
        assert!(
            message.contains("[CD_ONLINE_RESPONSE_TOO_LARGE]"),
            "{message}"
        );
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn verify_ctdb_with_cancel_aborts_without_request() {
        let mock = Arc::new(MockTransport::new());
        let online = client(mock.clone(), TestClock::new());
        let toc = Toc::from_starts(&[0, 300], 700).unwrap();
        let image = vec![0u8; 700 * 2352];
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = HttpGate::from_cancel(&check);
        let (verdict, stale_age) = online.verify_ctdb_with(&toc, &image, &gate);
        assert!(
            matches!(verdict, CtdbVerdict::Unavailable { .. }),
            "{verdict:?}"
        );
        assert!(stale_age.is_none());
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    #[ignore = "真实网络测试：需要 BLUSHIFT_ONLINE_TEST=1 且显式 --ignored"]
    fn live_full_online_check_is_env_gated() {
        // 真实网络测试：默认 #[ignore]；BLUSHIFT_ONLINE_TEST=1 时显式运行。
        if !live_online_tests_enabled() {
            return;
        }
        let online = OnlineClient::new();
        // whipper ladyhawke 夹具 TOC（12 音频轨 + 尾部数据轨）；不提供本地 CRC →
        // AR 只查库不匹配；MB 会真实查询；封面跟随 MB 最佳候选。
        let starts = [
            0u32, 15_537, 31_691, 50_866, 66_466, 81_202, 99_409, 115_920, 133_093, 149_847,
            161_560, 177_682,
        ];
        let toc = Toc::from_starts(&starts, 210_385).unwrap();
        let report = online.check_disc_online(&toc, &[]);
        // 网络可能不可用：只断言不 panic 且状态自洽。
        match report.ar.status {
            ArStatus::NotChecked => {}
            _ => panic!("无本地 CRC 时 AR 应为 NotChecked：{:?}", report.ar),
        }
        assert!(matches!(
            report.musicbrainz.status,
            MbStatus::Found | MbStatus::NotFound | MbStatus::Offline | MbStatus::Error
        ));
    }

    // ── R89：多候选 release / 选择重取曲目 / 封面 ─────────────────────────

    /// R89 用 DiscID 响应：release MBID 采用真实 UUID 形式（严格校验通过）。
    const MB_CANDIDATES_JSON: &str = r#"{
        "id": "discid-fixture",
        "release-count": 2,
        "releases": [
            {
                "id": "b6c2b7c7-0000-0000-0000-000000000001",
                "title": "Fixture Album",
                "status": "Official",
                "date": "2001-02-03",
                "country": "US",
                "track-count": 3
            },
            {
                "id": "b6c2b7c7-0000-0000-0000-000000000002",
                "title": "Fixture Album (bootleg)",
                "status": "Bootleg",
                "track-count": 2
            }
        ]
    }"#;

    /// 接近真实 MB `/release/{mbid}` 响应（3 轨，与 `MB_CANDIDATES_JSON` 第一项对应）。
    const RELEASE_DETAIL_JSON: &str = r#"{
        "id": "b6c2b7c7-0000-0000-0000-000000000001",
        "title": "Fixture Album",
        "status": "Official",
        "date": "2001-02-03",
        "country": "US",
        "track-count": 3,
        "artist-credit": [{"name": "Fixture Artist", "joinphrase": "", "artist": {"id": "artist-f", "name": "Fixture Artist"}}],
        "label-info": [{"catalog-number": "FIX-001", "label": {"id": "label-f", "name": "Fixture Label"}}],
        "media": [{
            "position": 1,
            "format": "CD",
            "track-count": 3,
            "tracks": [
                {"position": 1, "number": "1", "title": "First Song", "length": 180000},
                {"position": 2, "number": "2", "title": "Second Song", "length": 200000},
                {"position": 3, "number": "3", "title": "Third Song", "length": 220000}
            ]
        }]
    }"#;

    fn metadata_options(fetch_cover: bool) -> MetadataLookupOptions {
        MetadataLookupOptions {
            fetch_cover,
            ..MetadataLookupOptions::default()
        }
    }

    #[test]
    fn r89_lookup_metadata_returns_candidates_selected_tracks_and_cover() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON);
        mock.push_json(RELEASE_DETAIL_JSON);
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), JPEG);
        let online = client(mock.clone(), TestClock::new());

        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &metadata_options(true),
            &HttpGate::never(),
        );

        assert_eq!(report.musicbrainz.status, MbStatus::Found);
        assert_eq!(report.candidates.len(), 2);
        let candidate = &report.candidates[0];
        assert_eq!(candidate.source, MetadataSource::MusicBrainz);
        assert_eq!(candidate.id, "b6c2b7c7-0000-0000-0000-000000000001");
        assert_eq!(candidate.title, "Fixture Album");
        assert_eq!(candidate.track_count, Some(3));

        let selected = report.selected.as_ref().expect("应默认选中最佳候选");
        assert_eq!(
            selected.candidate.id,
            "b6c2b7c7-0000-0000-0000-000000000001"
        );
        assert_eq!(
            selected
                .tracks
                .iter()
                .map(|track| track.title.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["First Song", "Second Song", "Third Song"]
        );
        assert_eq!(selected.candidate.artist.as_deref(), Some("Fixture Artist"));
        assert_eq!(
            selected.candidate.catalog_number.as_deref(),
            Some("FIX-001")
        );

        let cover = report
            .cover
            .as_ref()
            .expect("fetchCover=true 必须有封面结果");
        assert_eq!(cover.status, CoverArtStatus::Fetched);
        assert_eq!(cover.source, MetadataSource::MusicBrainz);
        assert_eq!(cover.bytes.as_deref(), Some(JPEG));
        assert!(report.sources[0].is_found());

        // 请求顺序：DiscID → release 详情 → CAA release JSON → 封面图片。
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 4, "{urls:?}");
        assert!(urls[0].contains("/ws/2/discid/"));
        assert!(urls[1].contains("/ws/2/release/b6c2b7c7-0000-0000-0000-000000000001"));
        assert!(urls[2].contains("coverartarchive.org/release/"));
        assert_eq!(urls[3], "https://coverartarchive.org/front-1200.jpg");
    }

    #[test]
    fn r89_lookup_metadata_release_fetches_selected_release_not_best() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON); // DiscID 候选 2 个
        mock.push_json(RELEASE_DETAIL_JSON);
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), JPEG);
        let online = client(mock.clone(), TestClock::new());

        let report = online.lookup_metadata_release(
            &toc_three_tracks(),
            "b6c2b7c7-0000-0000-0000-000000000001",
            true,
            &HttpGate::never(),
        );
        assert_eq!(
            report
                .selected
                .as_ref()
                .map(|item| item.candidate.id.as_str()),
            Some("b6c2b7c7-0000-0000-0000-000000000001")
        );
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 4, "{urls:?}");
        assert!(urls[1].contains("/ws/2/release/b6c2b7c7-0000-0000-0000-000000000001"));
    }

    #[test]
    fn r89_lookup_metadata_multi_disc_selects_local_discid_medium() {
        // M12③：多碟 release 必须按本地 DiscID 选中本碟 medium（Disc 2 的 3 轨），
        // 不能把两个 medium 拼成 5 轨或误取 Disc 1 的曲目。
        let toc = toc_three_tracks();
        let local_discid = ids::mb_discid(&toc).expect("测试 TOC 应能计算 DiscID");
        let detail = format!(
            r#"{{
                "id": "b6c2b7c7-0000-0000-0000-000000000001",
                "title": "Two Disc Album",
                "status": "Official",
                "track-count": 5,
                "media": [
                    {{
                        "position": 1,
                        "format": "CD",
                        "track-count": 2,
                        "discs": [{{"id": "disc-one-id"}}],
                        "tracks": [
                            {{"position": 1, "number": "1", "title": "Disc One A"}},
                            {{"position": 2, "number": "2", "title": "Disc One B"}}
                        ]
                    }},
                    {{
                        "position": 2,
                        "format": "CD",
                        "track-count": 3,
                        "discs": [{{"id": "{local_discid}"}}],
                        "tracks": [
                            {{"position": 1, "number": "1", "title": "Disc Two A"}},
                            {{"position": 2, "number": "2", "title": "Disc Two B"}},
                            {{"position": 3, "number": "3", "title": "Disc Two C"}}
                        ]
                    }}
                ]
            }}"#
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON);
        mock.push_json(&detail);
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_metadata(&toc, &metadata_options(false), &HttpGate::never());
        let selected = report.selected.as_ref().expect("应选中 release");
        assert_eq!(
            selected
                .tracks
                .iter()
                .map(|track| track.title.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["Disc Two A", "Disc Two B", "Disc Two C"],
            "多碟 release 必须只返回本地 DiscID 对应 medium 的曲目"
        );
        assert_eq!(
            selected.candidate.track_count,
            Some(3),
            "候选音轨数应为本碟音轨数（不是 release 总数 5）"
        );
        assert_eq!(mock.request_count(), 2, "{:?}", mock.request_urls());
    }

    #[test]
    fn r89_lookup_metadata_rejects_invalid_mbid_without_network_fabrication() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_metadata_release(
            &toc_three_tracks(),
            "not-a-uuid",
            true,
            &HttpGate::never(),
        );
        // 只发了 DiscID 请求；非法 MBID 不再发 release/CAA 请求。
        assert_eq!(mock.request_count(), 1, "{:?}", mock.request_urls());
        assert!(report.selected.is_none(), "不得伪造选中 release");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("MBID"))
        );
        let cover = report.cover.as_ref().expect("fetchCover=true");
        assert_eq!(cover.status, CoverArtStatus::Error);
    }

    #[test]
    fn r89_lookup_metadata_offline_keeps_candidate_but_no_fake_tracks() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON); // DiscID 命中候选
        mock.push_error("offline"); // release 详情失败
        mock.push_error("offline"); // CAA 查询失败
        let online = client(mock.clone(), TestClock::new());

        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &metadata_options(true),
            &HttpGate::never(),
        );
        let selected = report.selected.as_ref().expect("候选摘要仍应返回");
        assert!(selected.tracks.is_empty(), "离线不得伪造曲目");
        assert_eq!(
            selected.candidate.id,
            "b6c2b7c7-0000-0000-0000-000000000001"
        );
        let cover = report.cover.as_ref().expect("fetchCover=true");
        assert_eq!(cover.status, CoverArtStatus::Offline);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("release 详情获取失败")),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn r89_lookup_metadata_no_candidates_returns_not_requested_cover() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let online = client(mock.clone(), TestClock::new());

        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &metadata_options(true),
            &HttpGate::never(),
        );
        assert!(report.candidates.is_empty());
        assert!(report.selected.is_none());
        let cover = report.cover.as_ref().expect("fetchCover=true");
        assert_eq!(cover.status, CoverArtStatus::NotRequested);
        assert_eq!(mock.request_count(), 1, "无候选不得请求封面");
    }

    #[test]
    fn r89_lookup_metadata_respects_cancel_gate_without_requests() {
        let mock = Arc::new(MockTransport::new());
        let online = client(mock.clone(), TestClock::new());
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = HttpGate::from_cancel(&check);
        let report = online.lookup_metadata(&toc_three_tracks(), &metadata_options(true), &gate);
        assert_eq!(mock.request_count(), 0);
        assert_eq!(report.musicbrainz.status, MbStatus::Offline);
        assert!(report.candidates.is_empty());
    }

    #[test]
    fn r89_lookup_metadata_fetch_cover_false_returns_no_cover() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON);
        mock.push_json(RELEASE_DETAIL_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &metadata_options(false),
            &HttpGate::never(),
        );
        assert!(report.cover.is_none());
        assert!(report.selected.is_some());
        assert_eq!(mock.request_count(), 2, "fetchCover=false 不得请求 CAA");
    }

    // ── R91：iTunes Search API（文本搜索 / UPC 桥 / 候选详情 / 封面）────────

    /// iTunes 搜索响应：1 个 album collection（trackCount=3）。
    const ITUNES_SEARCH_JSON: &str = r#"{
        "resultCount": 1,
        "results": [{
            "wrapperType": "collection",
            "collectionType": "Album",
            "collectionId": 1440833098,
            "collectionName": "Fixture Album",
            "artistName": "Fixture Artist",
            "releaseDate": "2001-02-03T08:00:00Z",
            "country": "USA",
            "trackCount": 3,
            "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.jpg"
        }]
    }"#;

    /// iTunes `lookup?id=<collection>&entity=song` 响应：collection 行 + 3 曲目。
    const ITUNES_LOOKUP_JSON: &str = r#"{
        "resultCount": 4,
        "results": [
            {
                "wrapperType": "collection",
                "collectionType": "Album",
                "collectionId": 1440833098,
                "collectionName": "Fixture Album",
                "artistName": "Fixture Artist",
                "releaseDate": "2001-02-03T08:00:00Z",
                "country": "USA",
                "trackCount": 3,
                "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.jpg"
            },
            {"wrapperType": "track", "collectionId": 1440833098, "trackId": 1440833100, "trackName": "First Song", "artistName": "Fixture Artist", "trackNumber": 1, "discNumber": 1, "trackTimeMillis": 180000},
            {"wrapperType": "track", "collectionId": 1440833098, "trackId": 1440833101, "trackName": "Second Song", "artistName": "Fixture Artist", "trackNumber": 2, "discNumber": 1, "trackTimeMillis": 200000},
            {"wrapperType": "track", "collectionId": 1440833098, "trackId": 1440833102, "trackName": "Third Song", "artistName": "Fixture Artist", "trackNumber": 3, "discNumber": 1, "trackTimeMillis": 220000}
        ]
    }"#;

    /// iTunes 单曲 lookup（仅 track 行，含 collectionId）。
    const ITUNES_TRACK_JSON: &str = r#"{
        "resultCount": 1,
        "results": [{
            "wrapperType": "track",
            "collectionId": 1440833098,
            "trackId": 1440833100,
            "trackName": "First Song",
            "artistName": "Fixture Artist",
            "trackNumber": 1,
            "discNumber": 1,
            "collectionName": "Fixture Album",
            "releaseDate": "2001-02-03T08:00:00Z",
            "country": "USA",
            "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.jpg"
        }]
    }"#;

    /// 带 UPC 的 DiscID 候选（用于 iTunes UPC 桥）。
    const MB_CANDIDATES_BARCODE_JSON: &str = r#"{
        "id": "discid-fixture",
        "release-count": 1,
        "releases": [{
            "id": "b6c2b7c7-0000-0000-0000-000000000001",
            "title": "Fixture Album",
            "status": "Official",
            "date": "2001-02-03",
            "country": "US",
            "barcode": "0123456789012",
            "track-count": 3
        }]
    }"#;

    /// 合成一张带 SOF 尺寸的 JPEG（仅用于尺寸校验测试）。
    fn jpeg_with_dims(width: u16, height: u16) -> Vec<u8> {
        vec![
            0xFF,
            0xD8,
            0xFF,
            0xE0,
            0x00,
            0x04,
            0x00,
            0x00,
            0xFF,
            0xC0,
            0x00,
            0x11,
            0x08,
            (height >> 8) as u8,
            (height & 0xFF) as u8,
            (width >> 8) as u8,
            (width & 0xFF) as u8,
            0x00,
            0x00,
            0x00,
        ]
    }

    fn metadata_options_with_query(query: &str) -> MetadataLookupOptions {
        MetadataLookupOptions {
            fetch_cover: true,
            search_query: Some(query.to_owned()),
            include_itunes: true,
            ..MetadataLookupOptions::default()
        }
    }

    #[test]
    fn r91_lookup_metadata_merges_itunes_candidates_and_keeps_mb_priority() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON); // DiscID
        mock.push_json(ITUNES_SEARCH_JSON); // iTunes 文本搜索
        mock.push_json(RELEASE_DETAIL_JSON); // MB 选中详情
        mock.push_json(CAA_JSON); // CAA
        mock.push_bytes(Some("image/jpeg"), JPEG); // 封面图片
        let online = client(mock.clone(), TestClock::new());

        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &metadata_options_with_query("Fixture Artist Fixture Album"),
            &HttpGate::never(),
        );
        assert_eq!(report.candidates.len(), 3, "{:?}", report.candidates);
        assert_eq!(
            report.candidates[0].source,
            MetadataSource::MusicBrainz,
            "MB 必须保持优先"
        );
        let itunes = report
            .candidates
            .iter()
            .find(|candidate| candidate.source == MetadataSource::Itunes)
            .expect("应有 iTunes 候选");
        assert_eq!(itunes.id, "1440833098");
        assert_eq!(itunes.title, "Fixture Album");
        assert_eq!(itunes.track_count, Some(3));
        assert!(
            itunes
                .artwork_url
                .as_deref()
                .unwrap_or_default()
                .contains("/1000x1000bb.jpg")
        );
        assert_eq!(report.sources.len(), 3);
        assert!(report.sources[0].is_found());
        assert_eq!(report.sources[1].source, MetadataSource::Itunes);
        assert!(report.sources[1].is_found());
        // Discogs 未启用/未配置 token → 状态 disabled（不请求）。
        assert_eq!(report.sources[2].source, MetadataSource::Discogs);
        assert_eq!(report.sources[2].status, "disabled");
        // 默认仍选中 MB 最佳候选。
        assert_eq!(
            report.selected.as_ref().map(|item| item.candidate.source),
            Some(MetadataSource::MusicBrainz)
        );
        // 请求顺序：DiscID → iTunes 搜索 → MB release → CAA → 图片。
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 5, "{urls:?}");
        assert!(urls[1].starts_with("https://itunes.apple.com/search?term="));
    }

    #[test]
    fn r91_lookup_metadata_uses_upc_bridge_when_text_search_empty() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_BARCODE_JSON); // DiscID（含条码）
        mock.push_json(r#"{"resultCount":0,"results":[]}"#); // iTunes 文本搜索 0
        mock.push_json(ITUNES_SEARCH_JSON); // iTunes UPC lookup 命中
        mock.push_json(RELEASE_DETAIL_JSON); // MB release 详情
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), JPEG);
        let online = client(mock.clone(), TestClock::new());

        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &metadata_options_with_query("Fixture Artist"),
            &HttpGate::never(),
        );
        let itunes = report
            .candidates
            .iter()
            .find(|candidate| candidate.source == MetadataSource::Itunes)
            .expect("UPC 桥应产生 iTunes 候选");
        assert!(
            itunes
                .score_reasons
                .iter()
                .any(|reason| reason.contains("UPC/EAN")),
            "{:?}",
            itunes.score_reasons
        );
        let urls = mock.request_urls();
        assert!(
            urls.iter()
                .any(|url| url.contains("lookup?upc=0123456789012")),
            "{urls:?}"
        );
    }

    #[test]
    fn r91_lookup_metadata_selects_itunes_album_detail_and_cover() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404); // DiscID 未命中（简化：只验证 iTunes 选择）
        mock.push_json(ITUNES_LOOKUP_JSON); // collection lookup（含曲目）
        mock.push_bytes(Some("image/jpeg"), jpeg_with_dims(1000, 1000)); // 1000 封面
        let online = client(mock.clone(), TestClock::new());

        let options = MetadataLookupOptions {
            fetch_cover: true,
            selection: Some(
                MetadataSelection::new(MetadataSource::Itunes, "1440833098")
                    .with_kind(CandidateKind::Release),
            ),
            ..MetadataLookupOptions::default()
        };
        let report = online.lookup_metadata(&toc_three_tracks(), &options, &HttpGate::never());
        let selected = report.selected.as_ref().expect("应返回 iTunes 选中候选");
        assert_eq!(selected.candidate.source, MetadataSource::Itunes);
        assert_eq!(selected.candidate.id, "1440833098");
        assert_eq!(selected.candidate.title, "Fixture Album");
        assert_eq!(selected.tracks.len(), 3);
        assert_eq!(selected.tracks[0].title.as_deref(), Some("First Song"));
        let cover = report.cover.as_ref().expect("应返回 iTunes 封面");
        assert_eq!(cover.status, CoverArtStatus::Fetched);
        assert_eq!(cover.source, MetadataSource::Itunes);
        assert!(
            cover
                .url
                .as_deref()
                .unwrap_or_default()
                .contains("1000x1000bb")
        );
        assert_eq!(cover.bytes.as_ref().map(Vec::len), Some(20));
        // DiscID 404 → iTunes lookup → 封面图片。
        assert_eq!(mock.request_count(), 3, "{:?}", mock.request_urls());
    }

    #[test]
    fn itunes_multi_disc_requires_a_unique_duration_match() {
        use serde_json::json;

        let toc = Toc::from_starts(&[0, 15_000], 45_000).unwrap();
        let song = |disc, number, duration: Option<u32>, title| {
            json!({
                "wrapperType": "track", "collectionId": 1440833098,
                "discNumber": disc, "discCount": 2, "trackNumber": number,
                "trackTimeMillis": duration, "trackName": title
            })
        };
        for (disc_one_duration, matched) in
            [(Some(180_000), true), (Some(200_000), false), (None, false)]
        {
            let response = json!({"results": [
                {"wrapperType": "collection", "collectionId": 1440833098,
                 "collectionName": "Two Disc Album", "trackCount": 4},
                song(1, 1, disc_one_duration, "Disc One A"),
                song(1, 2, Some(400_000), "Disc One B"),
                song(2, 2, Some(400_000), "Disc Two B"),
                song(2, 1, Some(200_000), "Disc Two A")
            ]});
            let mock = Arc::new(MockTransport::new());
            mock.push_status(404);
            mock.push_json(&response.to_string());
            let online = client(mock.clone(), TestClock::new());
            let options = MetadataLookupOptions {
                fetch_cover: false,
                selection: Some(MetadataSelection::new(MetadataSource::Itunes, "1440833098")),
                ..MetadataLookupOptions::default()
            };
            let report = online.lookup_metadata(&toc, &options, &HttpGate::never());
            let selected = report.selected.unwrap();
            assert_eq!(selected.candidate.title, "Two Disc Album");
            assert_eq!(report.candidates, vec![selected.candidate.clone()]);
            if matched {
                assert_eq!(selected.candidate.track_count, Some(2));
                assert_eq!(
                    selected
                        .tracks
                        .iter()
                        .map(|track| (track.number, track.title.as_deref()))
                        .collect::<Vec<_>>(),
                    [(1, Some("Disc Two A")), (2, Some("Disc Two B"))]
                );
            } else {
                assert!(selected.tracks.is_empty());
                assert!(
                    selected
                        .warnings
                        .iter()
                        .any(|warning| warning.contains("无法通过逐轨时长唯一确认"))
                );
            }
            assert_eq!(mock.request_count(), 2, "详情选择无需重新搜索其他来源");
        }
    }

    #[test]
    fn r91_lookup_metadata_track_selection_resolves_collection() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404); // DiscID 未命中
        mock.push_json(ITUNES_TRACK_JSON); // track lookup
        mock.push_json(ITUNES_LOOKUP_JSON); // collection lookup（曲目）
        mock.push_bytes(Some("image/jpeg"), jpeg_with_dims(1000, 1000)); // 封面
        let online = client(mock.clone(), TestClock::new());

        let options = MetadataLookupOptions {
            fetch_cover: true,
            selection: Some(
                MetadataSelection::new(MetadataSource::Itunes, "1440833100")
                    .with_kind(CandidateKind::Track),
            ),
            ..MetadataLookupOptions::default()
        };
        let report = online.lookup_metadata(&toc_three_tracks(), &options, &HttpGate::never());
        let selected = report.selected.as_ref().expect("单曲候选应解析到所属专辑");
        assert_eq!(selected.candidate.source, MetadataSource::Itunes);
        assert_eq!(selected.candidate.id, "1440833098");
        assert_eq!(selected.candidate.kind, CandidateKind::Release);
        assert_eq!(selected.tracks.len(), 3);
        assert!(
            selected
                .warnings
                .iter()
                .any(|warning| warning.contains("单曲")),
            "{:?}",
            selected.warnings
        );
        let urls = mock.request_urls();
        assert!(urls.iter().any(|url| url.contains("lookup?id=1440833100")));
        assert!(
            urls.iter()
                .any(|url| url.contains("lookup?id=1440833098&entity=song"))
        );
    }

    #[test]
    fn r91_search_metadata_returns_itunes_album_candidates() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(ITUNES_SEARCH_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.search_metadata(
            "Fixture Artist",
            ItunesEntity::Album,
            true,
            false,
            &HttpGate::never(),
        );
        assert_eq!(report.query.as_deref(), Some("Fixture Artist"));
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].source, MetadataSource::Itunes);
        assert_eq!(report.candidates[0].id, "1440833098");
        assert_eq!(report.sources.len(), 1);
        assert!(report.sources[0].is_found());
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn r91_search_metadata_song_entity_returns_track_candidates() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(ITUNES_SEARCH_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.search_metadata(
            "First Song",
            ItunesEntity::Song,
            true,
            false,
            &HttpGate::never(),
        );
        // fixture 第一条是 collection（无 trackId）→ song 搜索无单曲候选。
        assert!(report.candidates.is_empty());
        assert_eq!(report.sources[0].status, "notFound");
    }

    #[test]
    fn r91_lookup_metadata_without_query_does_not_touch_itunes() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON);
        mock.push_json(RELEASE_DETAIL_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &MetadataLookupOptions {
                fetch_cover: false,
                include_itunes: true,
                ..MetadataLookupOptions::default()
            },
            &HttpGate::never(),
        );
        assert!(
            report
                .candidates
                .iter()
                .all(|candidate| candidate.source != MetadataSource::Itunes)
        );
        assert!(
            report
                .sources
                .iter()
                .any(|source| source.source == MetadataSource::Itunes
                    && source.status == "notChecked")
        );
        assert_eq!(mock.request_count(), 2, "{:?}", mock.request_urls());
    }

    #[test]
    fn r91_config_debug_redacts_discogs_token() {
        let config = OnlineConfig {
            discogs_token: Some("super-secret-token".to_owned()),
            ..OnlineConfig::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("super-secret-token"));
        assert!(debug.contains("<redacted>"));
    }

    // ── R90：Discogs 只读第二源（token/候选合并/详情/封面 Restricted Data）──

    const DISCOGS_SEARCH_JSON: &str = r#"{
        "pagination": {"items": 1, "page": 1, "pages": 1},
        "results": [{
            "id": 123456,
            "title": "Fixture Artist - Fixture Album",
            "year": "2001",
            "country": "US",
            "format": ["CD", "Album"],
            "label": ["Fixture Label"],
            "type": "release",
            "thumb": "https://i.discogs.com/img/thumb.jpg",
            "cover_image": "https://i.discogs.com/img/cover.jpg",
            "resource_url": "https://api.discogs.com/releases/123456",
            "barcode": ["0123456789012"]
        }]
    }"#;

    const DISCOGS_RELEASE_JSON: &str = r#"{
        "id": 123456,
        "title": "Fixture Album",
        "artists": [{"name": "Fixture Artist"}],
        "year": 2001,
        "country": "US",
        "labels": [{"name": "Fixture Label", "catno": "FIX-001"}],
        "formats": [{"name": "CD", "descriptions": ["Album"]}],
        "tracklist": [
            {"position": "1", "type_": "track", "title": "First Song", "duration": "3:00"},
            {"position": "2", "type_": "track", "title": "Second Song", "duration": "3:20"},
            {"position": "3", "type_": "track", "title": "Third Song", "duration": "3:40"}
        ],
        "identifiers": [{"type": "Barcode", "value": "0123456789012"}],
        "images": [{"type": "primary", "uri": "https://i.discogs.com/img/primary.jpg", "uri150": "https://i.discogs.com/img/primary-150.jpg", "width": 1200, "height": 1200}],
        "thumb": "https://i.discogs.com/img/thumb.jpg"
    }"#;

    const DISCOGS_RELEASE_JSON_REFRESHED: &str = r#"{
        "id": 123456,
        "title": "Fixture Album",
        "artists": [{"name": "Fixture Artist"}],
        "year": 2001,
        "country": "US",
        "labels": [{"name": "Fixture Label", "catno": "FIX-001"}],
        "formats": [{"name": "CD", "descriptions": ["Album"]}],
        "tracklist": [
            {"position": "1", "type_": "track", "title": "First Song", "duration": "3:00"}
        ],
        "identifiers": [{"type": "Barcode", "value": "0123456789012"}],
        "images": [{"type": "primary", "uri": "https://i.discogs.com/img/primary-fresh.jpg", "width": 1200, "height": 1200}],
        "thumb": "https://i.discogs.com/img/thumb.jpg"
    }"#;

    fn client_with_discogs(
        mock: Arc<MockTransport>,
        clock: Arc<TestClock>,
        token: Option<&str>,
    ) -> OnlineClient {
        let config = OnlineConfig {
            user_agent: "Blushift-test/0.1 (https://example.test)".to_owned(),
            mb_min_interval: Duration::from_millis(1100),
            cache_ttl: Duration::from_secs(60),
            connect_timeout: Duration::from_millis(100),
            request_timeout: Duration::from_millis(200),
            cover_request_timeout: Duration::from_millis(150),
            check_budget: DEFAULT_CHECK_BUDGET,
            ar_https_fallback: true,
            discogs_token: token.map(str::to_owned),
            discogs_min_interval: Duration::from_millis(1100),
            itunes_min_interval: Duration::from_millis(3100),
            itunes_storefront: "us".to_owned(),
            itunes_cover_candidates: true,
            lrclib_min_interval: lrclib::LRCLIB_MIN_INTERVAL,
        };
        OnlineClient::with_parts(config, mock, clock)
    }

    #[test]
    fn r90_lookup_metadata_merges_discogs_candidates_and_keeps_mb_priority() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(MB_CANDIDATES_JSON); // DiscID
        mock.push_json(DISCOGS_SEARCH_JSON); // Discogs 文本搜索
        mock.push_json(RELEASE_DETAIL_JSON); // MB 选中详情
        let online = client_with_discogs(mock.clone(), TestClock::new(), Some("personal-token"));

        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &MetadataLookupOptions {
                fetch_cover: false,
                search_query: Some("Fixture Artist Fixture Album".to_owned()),
                include_discogs: true,
                include_itunes: false,
                ..MetadataLookupOptions::default()
            },
            &HttpGate::never(),
        );
        assert_eq!(report.candidates.len(), 3, "{:?}", report.candidates);
        assert_eq!(report.candidates[0].source, MetadataSource::MusicBrainz);
        let discogs = report
            .candidates
            .iter()
            .find(|candidate| candidate.source == MetadataSource::Discogs)
            .expect("应合并 Discogs 候选");
        assert_eq!(discogs.id, "123456");
        assert_eq!(discogs.title, "Fixture Album");
        assert_eq!(discogs.artist.as_deref(), Some("Fixture Artist"));
        assert_eq!(discogs.barcode.as_deref(), Some("0123456789012"));
        assert!(
            discogs
                .source_url
                .as_deref()
                .unwrap_or_default()
                .contains("discogs.com/release/123456")
        );
        let status = report
            .sources
            .iter()
            .find(|status| status.source == MetadataSource::Discogs)
            .unwrap();
        assert!(status.is_found());
        // 请求顺序：DiscID → Discogs 搜索 → MB 详情；Discogs 搜索带认证头。
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 3, "{urls:?}");
        assert!(urls[1].contains("/database/search?q="));
        let search_request = &mock.requests()[1];
        assert_eq!(
            search_request.headers[2],
            (
                "Authorization".to_owned(),
                "Discogs token=personal-token".to_owned()
            )
        );
    }

    #[test]
    fn r90_lookup_metadata_selected_discogs_release_tracks_and_cover_attribution() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404); // DiscID 未命中
        mock.push_json(DISCOGS_RELEASE_JSON); // release 详情
        mock.push_bytes(Some("image/jpeg"), JPEG); // 封面（签名 URL 即时下载）
        let online = client_with_discogs(mock.clone(), TestClock::new(), Some("personal-token"));

        let options = MetadataLookupOptions {
            fetch_cover: true,
            selection: Some(MetadataSelection::new(MetadataSource::Discogs, "123456")),
            include_discogs: true,
            include_itunes: false,
            ..MetadataLookupOptions::default()
        };
        let report = online.lookup_metadata(&toc_three_tracks(), &options, &HttpGate::never());
        let selected = report
            .selected
            .as_ref()
            .expect("应返回 Discogs 选中 release");
        assert_eq!(selected.candidate.source, MetadataSource::Discogs);
        assert_eq!(selected.candidate.id, "123456");
        assert_eq!(selected.candidate.title, "Fixture Album");
        assert_eq!(selected.candidate.artist.as_deref(), Some("Fixture Artist"));
        assert_eq!(
            selected.candidate.catalog_number.as_deref(),
            Some("FIX-001")
        );
        assert_eq!(selected.candidate.barcode.as_deref(), Some("0123456789012"));
        assert_eq!(selected.tracks.len(), 3);
        assert_eq!(selected.tracks[0].title.as_deref(), Some("First Song"));
        assert!(
            selected
                .warnings
                .iter()
                .any(|warning| warning.contains("Data provided by Discogs")),
            "{:?}",
            selected.warnings
        );
        let cover = report.cover.as_ref().expect("fetchCover=true 应有封面");
        assert_eq!(cover.status, CoverArtStatus::Fetched);
        assert_eq!(cover.source, MetadataSource::Discogs);
        assert_eq!(
            cover.url.as_deref(),
            Some("https://i.discogs.com/img/primary.jpg")
        );
        assert!(
            cover
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("Data provided by Discogs"),
            "{:?}",
            cover.message
        );
        assert_eq!(mock.request_count(), 3, "{:?}", mock.request_urls());
    }

    #[test]
    fn discogs_multi_disc_requires_explicit_track_positions() {
        use serde_json::json;

        let toc = Toc::from_starts(&[0, 15_000], 45_000).unwrap();
        let ordered = json!([
            {"type_": "heading", "title": "Disc One"},
            {"position": "1-1", "title": "Disc One A", "duration": "3:00"},
            {"position": "1-2", "title": "Disc One B", "duration": "6:40"},
            {"type_": "heading", "title": "Disc Two"},
            {"position": "CD2-02", "title": "Disc Two B", "duration": "6:40"},
            {"position": "CD2-01", "title": "Disc Two A", "duration": "3:20"}
        ]);
        let unnumbered = json!([
            {"position": "1", "title": "Disc Two A", "duration": "3:20"},
            {"position": "2", "title": "Disc Two B", "duration": "6:40"}
        ]);
        for (tracklist, matched) in [(ordered, true), (unnumbered, false)] {
            let response = json!({
                "id": 123456, "title": "Two Disc Album",
                "formats": [{"name": "CD", "qty": "2"}], "tracklist": tracklist
            });
            let mock = Arc::new(MockTransport::new());
            mock.push_status(404);
            mock.push_json(&response.to_string());
            let online = client_with_discogs(mock, TestClock::new(), Some("personal-token"));
            let options = MetadataLookupOptions {
                fetch_cover: false,
                selection: Some(MetadataSelection::new(MetadataSource::Discogs, "123456")),
                ..MetadataLookupOptions::default()
            };
            let report = online.lookup_metadata(&toc, &options, &HttpGate::never());
            let selected = report.selected.unwrap();
            assert_eq!(selected.candidate.title, "Two Disc Album");
            if matched {
                assert_eq!(selected.candidate.track_count, Some(2));
                assert_eq!(
                    selected
                        .tracks
                        .iter()
                        .map(|track| (track.number, track.title.as_deref()))
                        .collect::<Vec<_>>(),
                    [(1, Some("Disc Two A")), (2, Some("Disc Two B"))]
                );
            } else {
                assert!(selected.tracks.is_empty());
                assert!(
                    selected
                        .warnings
                        .iter()
                        .any(|warning| warning.contains("碟数与发行版声明不符"))
                );
            }
        }
    }

    #[test]
    fn r90_discogs_cover_expired_signed_url_retries_with_cache_bypass() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404); // DiscID
        mock.push_json(DISCOGS_RELEASE_JSON); // 首次 release（签名 URL 过期）
        mock.push_status(403); // 过期签名 URL → 403
        mock.push_json(DISCOGS_RELEASE_JSON_REFRESHED); // 绕过缓存重取
        mock.push_bytes(Some("image/jpeg"), JPEG); // 新签名 URL 成功
        let online = client_with_discogs(mock.clone(), TestClock::new(), Some("personal-token"));

        let options = MetadataLookupOptions {
            fetch_cover: true,
            selection: Some(MetadataSelection::new(MetadataSource::Discogs, "123456")),
            include_discogs: true,
            include_itunes: false,
            ..MetadataLookupOptions::default()
        };
        let report = online.lookup_metadata(&toc_three_tracks(), &options, &HttpGate::never());
        let cover = report.cover.as_ref().expect("封面应重试成功");
        assert_eq!(cover.status, CoverArtStatus::Fetched);
        assert_eq!(
            cover.url.as_deref(),
            Some("https://i.discogs.com/img/primary-fresh.jpg")
        );
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 5, "{urls:?}");
        assert!(urls[2].contains("primary.jpg"));
        assert!(urls[3].contains("/releases/123456"));
        assert!(urls[4].contains("primary-fresh.jpg"));

        // 重复查询复用刷新过的 release JSON，但每次显式获取都下载图片。
        mock.push_bytes(Some("image/jpeg"), JPEG);
        let repeated = online.lookup_metadata(&toc_three_tracks(), &options, &HttpGate::never());
        assert_eq!(repeated.cover.unwrap().bytes.as_deref(), Some(JPEG));
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 6);
        assert_eq!(urls[5], urls[4]);
    }

    #[test]
    fn r90_lookup_metadata_without_token_disables_discogs() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404); // DiscID 未命中
        let online = client_with_discogs(mock.clone(), TestClock::new(), None);
        let report = online.lookup_metadata(
            &toc_three_tracks(),
            &MetadataLookupOptions {
                fetch_cover: false,
                search_query: Some("Anything".to_owned()),
                include_discogs: true,
                include_itunes: false,
                ..MetadataLookupOptions::default()
            },
            &HttpGate::never(),
        );
        let status = report
            .sources
            .iter()
            .find(|status| status.source == MetadataSource::Discogs)
            .unwrap();
        assert_eq!(status.status, "disabled");
        assert!(report.candidates.is_empty());
        assert_eq!(mock.request_count(), 1, "无 token 不得请求 Discogs");
    }

    #[test]
    fn r90_search_metadata_includes_discogs_results() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(DISCOGS_SEARCH_JSON);
        let online = client_with_discogs(mock.clone(), TestClock::new(), Some("personal-token"));
        let report = online.search_metadata(
            "Fixture Artist",
            ItunesEntity::Album,
            false,
            true,
            &HttpGate::never(),
        );
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].source, MetadataSource::Discogs);
        assert_eq!(report.candidates[0].id, "123456");
        assert_eq!(report.candidates[0].title, "Fixture Album");
        let status = report
            .sources
            .iter()
            .find(|status| status.source == MetadataSource::Discogs)
            .unwrap();
        assert!(status.is_found());
        assert_eq!(mock.request_count(), 1);
    }

    // ── R92：实验性平台 URL 源（Apple→iTunes Lookup / Spotify oEmbed / 网易云单曲页）──

    const APPLE_PLATFORM_URL: &str =
        "https://music.apple.com/jp/album/fixture-album/1440833098?i=1440833100";
    const SPOTIFY_PLATFORM_URL: &str = "https://open.spotify.com/track/4aawyAB9vmqN3uQ7FjRGTy";
    const SPOTIFY_OEMBED_JSON: &str = r#"{
        "title": "Fixture Track",
        "thumbnail_url": "https://i.scdn.co/image/ab67616d0000b273fixture",
        "author_name": "Fixture Artist",
        "provider_name": "Spotify",
        "type": "rich"
    }"#;
    const NETEASE_HTML: &str = r#"<!DOCTYPE html><html><head>
        <script type="application/ld+json">
        {
          "@context": "https://schema.org",
          "@type": "MusicRecording",
          "name": "JSON-LD 曲名",
          "byArtist": {"type": "MusicGroup", "name": "JSON-LD 艺术家"},
          "inAlbum": {"type": "MusicAlbum", "name": "JSON-LD 专辑"},
          "datePublished": "2001-02-03",
          "duration": "PT3M45S",
          "image": "https://p1.music.126.net/fixture.jpg"
        }
        </script>
        </head><body></body></html>"#;

    #[test]
    fn r92_platform_apple_url_uses_public_itunes_lookup() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(ITUNES_LOOKUP_JSON); // iTunes Lookup
        mock.push_bytes(Some("image/jpeg"), jpeg_with_dims(1000, 1000)); // artwork 1000
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_platform_url(
            &toc_three_tracks(),
            APPLE_PLATFORM_URL,
            true,
            &HttpGate::never(),
        );
        assert_eq!(
            report.selected.as_ref().unwrap().candidate.source,
            MetadataSource::AppleMusic
        );
        let candidate = &report.candidates[0];
        assert_eq!(candidate.source, MetadataSource::AppleMusic);
        assert!(candidate.experimental);
        assert_eq!(candidate.source_url.as_deref(), Some(APPLE_PLATFORM_URL));
        assert!(
            candidate
                .score_reasons
                .iter()
                .any(|reason| reason.contains("iTunes Lookup"))
        );
        let selected = report.selected.as_ref().unwrap();
        assert_eq!(selected.candidate.id, "1440833098");
        assert_eq!(selected.candidate.title, "Fixture Album");
        assert_eq!(selected.tracks.len(), 3);
        let cover = report.cover.as_ref().unwrap();
        assert_eq!(cover.status, CoverArtStatus::Fetched);
        assert_eq!(cover.source, MetadataSource::AppleMusic);
        assert_eq!(report.sources[0].source, MetadataSource::AppleMusic);
        assert!(report.sources[0].is_found());
        assert_eq!(mock.request_count(), 2, "{:?}", mock.request_urls());
        assert!(mock.request_urls()[0].contains("itunes.apple.com/lookup?id=1440833098"));
    }

    #[test]
    fn r92_platform_spotify_url_uses_public_oembed_without_tracklist() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SPOTIFY_OEMBED_JSON);
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_platform_url(
            &toc_three_tracks(),
            SPOTIFY_PLATFORM_URL,
            false,
            &HttpGate::never(),
        );
        let candidate = &report.candidates[0];
        assert_eq!(candidate.source, MetadataSource::Spotify);
        assert_eq!(candidate.kind, CandidateKind::Track);
        assert_eq!(candidate.title, "Fixture Track");
        assert_eq!(candidate.artist.as_deref(), Some("Fixture Artist"));
        let selected = report.selected.as_ref().unwrap();
        assert!(
            selected.tracks.is_empty(),
            "oEmbed 不提供曲目列表，不得伪造"
        );
        assert!(
            selected
                .warnings
                .iter()
                .any(|warning| warning.contains("不提供曲目列表"))
        );
        assert!(report.cover.is_none());
        assert_eq!(report.sources[0].source, MetadataSource::Spotify);
        assert_eq!(mock.request_count(), 1);
        assert!(mock.request_urls()[0].starts_with("https://open.spotify.com/oembed?url="));
    }

    #[test]
    fn r92_platform_spotify_cover_downloads_only_allowed_cdn() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SPOTIFY_OEMBED_JSON);
        mock.push_bytes(Some("image/jpeg"), jpeg_with_dims(640, 640));
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_platform_url(
            &toc_three_tracks(),
            SPOTIFY_PLATFORM_URL,
            true,
            &HttpGate::never(),
        );
        let cover = report.cover.as_ref().unwrap();
        assert_eq!(cover.status, CoverArtStatus::Fetched);
        assert_eq!(cover.source, MetadataSource::Spotify);
        assert_eq!(
            cover.url.as_deref(),
            Some("https://i.scdn.co/image/ab67616d0000b273fixture")
        );
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn r92_platform_netease_song_url_parses_json_ld_without_fabrication() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/html; charset=utf-8"), NETEASE_HTML);
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_platform_url(
            &toc_three_tracks(),
            "https://music.163.com/song?id=123456",
            false,
            &HttpGate::never(),
        );
        let candidate = &report.candidates[0];
        assert_eq!(candidate.source, MetadataSource::Netease);
        assert_eq!(candidate.kind, CandidateKind::Track);
        assert_eq!(candidate.title, "JSON-LD 曲名");
        assert_eq!(candidate.artist.as_deref(), Some("JSON-LD 艺术家"));
        assert_eq!(candidate.date.as_deref(), Some("2001-02-03"));
        assert_eq!(
            candidate.artwork_url.as_deref(),
            Some("https://p1.music.126.net/fixture.jpg")
        );
        let selected = report.selected.as_ref().unwrap();
        assert!(selected.tracks.is_empty());
        assert!(
            selected
                .warnings
                .iter()
                .any(|warning| warning.contains("不提供专辑曲目列表"))
        );
        assert_eq!(
            mock.request_urls()[0],
            "https://music.163.com/song?id=123456"
        );
        assert_eq!(report.sources[0].source, MetadataSource::Netease);
    }

    #[test]
    fn r92_platform_netease_album_url_is_explicitly_unsupported() {
        let mock = Arc::new(MockTransport::new());
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_platform_url(
            &toc_three_tracks(),
            "https://music.163.com/album?id=789",
            true,
            &HttpGate::never(),
        );
        assert!(report.candidates.is_empty());
        assert!(report.selected.is_none());
        assert_eq!(report.sources[0].status, "unsupported");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("SPA"))
        );
        assert_eq!(mock.request_count(), 0, "专辑页不支持时不得发请求");
    }

    #[test]
    fn r92_platform_rejects_non_whitelisted_hosts_and_cancel_gate() {
        let mock = Arc::new(MockTransport::new());
        let online = client(mock.clone(), TestClock::new());
        let report = online.lookup_platform_url(
            &toc_three_tracks(),
            "https://evil.example.com/album/123",
            true,
            &HttpGate::never(),
        );
        assert!(report.candidates.is_empty());
        assert_eq!(report.sources.len(), 0);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("白名单"))
        );
        assert_eq!(mock.request_count(), 0);

        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = HttpGate::from_cancel(&check);
        let report =
            online.lookup_platform_url(&toc_three_tracks(), SPOTIFY_PLATFORM_URL, false, &gate);
        assert_eq!(report.sources[0].status, "offline");
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
    }
}
