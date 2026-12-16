//! R108：Bangumi（bgm.tv）单源刮削后端。
//!
//! ## 范围
//!
//! - 用户显式触发的 **单次搜索**（`POST /v0/search/subjects`）与 **条目详情**
//!   （`GET /v0/subjects/{id}`，音乐类型附加 `GET /v0/episodes?subject_id=…` 曲目表）；
//! - BD/DVD（三次元/动画/电影）与 CD（音乐）共用同一客户端；应用时由命令层写
//!   `<output-stem>.nfo`（Kodi XML）、`<output-stem>.bangumi.json` 与
//!   `<stem>-poster.jpg`；CD 只缓存封面供前端表单使用（**不写 NFO/JSON**）；
//! - **不重新封装 MKV**、不改用户媒体文件。
//!
//! ## 网络/安全约束（全部复用 R88/R100 设施）
//!
//! - 传输层只依赖 [`HttpTransport`]（生产 `UreqTransport` / 单测 `MockTransport`），
//!   `cargo test --lib` 不会建立任何 socket；
//! - 显式 User-Agent：`Blushift/<version> (https://github.com/…)`（复用
//!   [`crate::cd::online::DEFAULT_USER_AGENT`]）；
//! - 串行限流：Bangumi API ≥1.1 s/请求（[`BGM_MIN_INTERVAL`]）；封面 CDN 单独
//!   150 ms/请求（[`BGM_COVER_MIN_INTERVAL`]），一次搜索最多 10 张缩略图；
//! - 来源白名单：[`BANGUMI_ALLOWLIST`]（`api.bgm.tv` / `lain.bgm.tv` / `bgm.tv`），
//!   请求 URL 与重定向最终 URL 都校验（跨域 → `BGM_REDIRECT_REJECTED`）；
//! - 响应体有界：JSON ≤1 MiB；封面 ≤10 MiB（缩略图 ≤256 KiB、详情预览 ≤1.5 MiB），
//!   声明长度与实际字节双校验；
//! - 有界重试：[`RetryPolicy::metadata`]（3 次、指数退避、取消/预算感知）；
//! - 缓存：进程内 [`MemoryCache`]（搜索 30 min、条目 6 h），网络/服务器失败时回退
//!   过期缓存并在 warnings 里显式标注「可能过期」。
//!
//! ## 合规边界（API 条款/封面版权）
//!
//! Bangumi API 是**实验性**接口（官方文档标注 schema 与行为可能变化）；所有请求
//! 必须带可识别 UA、遵守限流、不批量抓取、不镜像数据库。条目文字元数据由 Bangumi
//! 用户编辑贡献，封面版权归原权利人；本功能只为**用户个人离线整理**下载单张封面，
//! 不随应用分发、不做公开服务/数据库。UI 必须显示「数据来源：Bangumi (bgm.tv)」。
//!
//! ## 封面预览与 CSP
//!
//! WebView CSP 的 `img-src` 不含任意 https 远程图，所以搜索结果/详情的封面由后端
//! **有界下载**成字节，再以 `data:<mime>;base64,…`（[`BgmCoverDto::data_url`]）返回
//! 前端展示；应用（写 poster/嵌入）复用同一份缓存字节，避免重复下载。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cd::online::cache::MemoryCache;
use crate::cd::online::clock::{RateLimiter, SharedClock, SystemClock};
use crate::cd::online::http::{
    HostAllowlist, HttpGate, MAX_COVER_RESPONSE_BYTES, MAX_JSON_RESPONSE_BYTES, OnlineDiagnostics,
    OnlineFailureKind, RetryPolicy, SharedTransport, get_with_retry_allowed,
    post_json_with_retry_allowed,
};
use crate::cd::online::metadata::{image_dimensions, image_mime, normalize_search_query};

// ----------------------------------------------------------------------
// 常量（API 端点 / 限流 / 缓存 / 上限）
// ----------------------------------------------------------------------

/// Bangumi API v0 基地址。
pub const BGM_API_BASE: &str = "https://api.bgm.tv";

/// Bangumi 网页基地址（结果里的来源回链）。
pub const BGM_SITE_BASE: &str = "https://bgm.tv";

/// R100 风格来源白名单：API、图片 CDN、网页域名（精确主机，拒绝子域伪装）。
pub const BANGUMI_ALLOWLIST: HostAllowlist =
    HostAllowlist::new(&["api.bgm.tv", "lain.bgm.tv", "bgm.tv"], &[]);

/// 显式 User-Agent（Bangumi 要求可识别应用；与应用其它联网功能一致）。
pub const BGM_USER_AGENT: &str = crate::cd::online::DEFAULT_USER_AGENT;

/// Bangumi API 串行限流：官方对匿名请求有限制，客户端保守取 ≥1.1 s/请求。
pub const BGM_MIN_INTERVAL: Duration = Duration::from_millis(1100);

/// 封面 CDN 串行限流：仅图片、与 API 限流分开；150 ms/张（≈6.7 张/秒）。
pub const BGM_COVER_MIN_INTERVAL: Duration = Duration::from_millis(150);

/// 单次搜索返回条目上限（避免一次拉太多、也控制 DTO/IPC 体积）。
pub const BGM_SEARCH_LIMIT: u32 = 20;

/// 单次搜索最多为多少条结果加载封面缩略图（用户一次搜索的预览上限）。
pub const BGM_SEARCH_COVER_LIMIT: usize = 10;

/// 单页章节数上限（Bangumi `/v0/episodes` 的 `limit` 上限为 100）。
const BGM_EPISODES_PAGE_SIZE: u32 = 100;

/// 章节列表最多拉取的页数（2 页 = 200 话；更长番剧显式告警不完整）。
const BGM_EPISODES_MAX_PAGES: u32 = 2;

/// 搜索缩略图字节上限（`images.small`/`grid` 通常 <20 KiB）。
pub const BGM_THUMB_MAX_BYTES: usize = 256 * 1024;

/// 详情大图预览字节上限（`images.large` 常见 100–800 KiB；超过则回退 `common`）。
pub const BGM_PREVIEW_MAX_BYTES: usize = 1536 * 1024;

/// 应用写 poster 的封面字节上限（与全局封面限制一致：10 MiB）。
pub const BGM_POSTER_MAX_BYTES: usize = MAX_COVER_RESPONSE_BYTES;

/// 搜索缓存 TTL（Bangumi 搜索结果短期稳定；30 分钟足够避免重复输入触发请求）。
pub const BGM_SEARCH_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

/// 条目详情缓存 TTL（条目 wiki 变化慢；6 小时内重复应用不重复请求）。
pub const BGM_SUBJECT_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// 单次命令的在线时间预算（覆盖有限重试；超时返回结构化 `BGM_CANCELLED`）。
pub const BGM_COMMAND_BUDGET: Duration = Duration::from_secs(45);

/// JSON / 图片请求的 `Accept`。
const BGM_ACCEPT: &str = "application/json";

/// 稳定错误码：关键词为空/过长。
pub const BGM_INVALID_KEYWORD_CODE: &str = "BGM_INVALID_KEYWORD";
/// 稳定错误码：类型过滤非法。
pub const BGM_INVALID_TYPE_FILTER_CODE: &str = "BGM_INVALID_TYPE_FILTER";
/// 稳定错误码：条目 id 非法。
pub const BGM_INVALID_SUBJECT_ID_CODE: &str = "BGM_INVALID_SUBJECT_ID";
/// 稳定错误码：输出路径非法（非绝对路径/缺父目录/目录不存在）。
pub const BGM_INVALID_OUTPUT_PATH_CODE: &str = "BGM_INVALID_OUTPUT_PATH";
/// 稳定错误码：媒体类型参数非法。
pub const BGM_INVALID_MEDIA_KIND_CODE: &str = "BGM_INVALID_MEDIA_KIND";
/// 稳定错误码：Bangumi 明确未收录（404）。
pub const BGM_NOT_IN_DATABASE_CODE: &str = "BGM_NOT_IN_DATABASE";
/// 稳定错误码：网络连接失败（DNS/TLS/超时/断流/5xx 重试耗尽）。
pub const BGM_NETWORK_FAILURE_CODE: &str = "BGM_NETWORK_FAILURE";
/// 稳定错误码：限流（429 重试耗尽）。
pub const BGM_RATE_LIMITED_CODE: &str = "BGM_RATE_LIMITED";
/// 稳定错误码：服务器确定性错误（非 2xx 且非 404）。
pub const BGM_SERVER_ERROR_CODE: &str = "BGM_SERVER_ERROR";
/// 稳定错误码：在线请求被取消/时间预算耗尽。
pub const BGM_CANCELLED_CODE: &str = "BGM_CANCELLED";
/// 稳定错误码：重定向最终 URL 不在白名单（跨域，已拒绝）。
pub const BGM_REDIRECT_REJECTED_CODE: &str = "BGM_REDIRECT_REJECTED";
/// 稳定错误码：响应体超限。
pub const BGM_RESPONSE_TOO_LARGE_CODE: &str = "BGM_RESPONSE_TOO_LARGE";
/// 稳定错误码：响应不是可解析的 JSON。
pub const BGM_INVALID_RESPONSE_CODE: &str = "BGM_INVALID_RESPONSE";
/// 稳定错误码：条目没有封面。
pub const BGM_COVER_NOT_FOUND_CODE: &str = "BGM_COVER_NOT_FOUND";
/// 稳定错误码：封面 URL 主机不在白名单（跨域，已拒绝）。
pub const BGM_COVER_HOST_REJECTED_CODE: &str = "BGM_COVER_HOST_REJECTED";
/// 稳定错误码：封面下载失败（网络/HTTP 错误）。
pub const BGM_COVER_DOWNLOAD_FAILED_CODE: &str = "BGM_COVER_DOWNLOAD_FAILED";
/// 稳定错误码：封面字节超过该用途上限。
pub const BGM_COVER_TOO_LARGE_CODE: &str = "BGM_COVER_TOO_LARGE";
/// 稳定错误码：封面响应不是 JPEG/PNG 图片。
pub const BGM_COVER_INVALID_IMAGE_CODE: &str = "BGM_COVER_INVALID_IMAGE";
/// 稳定错误码：sidecar/封面写盘失败。
pub const BGM_IO_ERROR_CODE: &str = "BGM_IO_ERROR";

/// 数据来源标识（前端徽标）。
pub const BGM_SOURCE: &str = "bangumi";
/// 数据来源展示名。
pub const BGM_SOURCE_LABEL: &str = "Bangumi (bgm.tv)";
/// UI 归属文案（必须显示）。
pub const BGM_ATTRIBUTION: &str = "数据来源：Bangumi (bgm.tv)";
/// 合规说明（写进 sidecar JSON / UI 折叠说明）。
pub const BGM_TERMS_NOTE: &str = "Bangumi 条目文字由用户编辑贡献，封面版权归原权利人；本数据仅用于个人离线媒体整理，\
不随应用分发、不镜像数据库、不做公开服务。Bangumi API 为实验性接口，字段/行为可能变化。";

// ----------------------------------------------------------------------
// 错误（结构化、可复制）
// ----------------------------------------------------------------------

/// Bangumi 刮削的结构化错误。
///
/// 命令层返回 `Err("[CODE] message")`（与项目其它命令一致），UI 可复制整段；
/// `retryable` 供前端提示「稍后重试」而不重试确定性错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgmError {
    /// 稳定错误码（`BGM_*`）。
    pub code: &'static str,
    /// 中文可复制诊断。
    pub message: String,
    /// 是否瞬时错误（网络/限流/超时）。
    pub retryable: bool,
}

impl BgmError {
    /// 构造错误。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }

    /// 把 `OnlineDiagnostics` 映射为稳定错误码。
    pub fn from_diagnostics(diagnostics: &OnlineDiagnostics) -> Self {
        let (code, retryable) = match diagnostics.kind {
            OnlineFailureKind::NotInDatabase => (BGM_NOT_IN_DATABASE_CODE, false),
            OnlineFailureKind::NetworkFailure => (BGM_NETWORK_FAILURE_CODE, true),
            OnlineFailureKind::RateLimited => (BGM_RATE_LIMITED_CODE, true),
            OnlineFailureKind::Cancelled => (BGM_CANCELLED_CODE, false),
            OnlineFailureKind::ServerError => (BGM_SERVER_ERROR_CODE, false),
            OnlineFailureKind::RedirectRejected => (BGM_REDIRECT_REJECTED_CODE, false),
            OnlineFailureKind::UnverifiedOffline => (BGM_NETWORK_FAILURE_CODE, true),
            OnlineFailureKind::ChecksumMismatch | OnlineFailureKind::NotChecked => {
                (BGM_SERVER_ERROR_CODE, false)
            }
        };
        // `response_too_large` 在重试层被归到 ServerError，但语义上是确定性大小拒绝。
        let code = if diagnostics.last_error_kind == "response_too_large" {
            BGM_RESPONSE_TOO_LARGE_CODE
        } else {
            code
        };
        Self {
            code,
            message: diagnostics.describe(),
            retryable,
        }
    }
}

impl fmt::Display for BgmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for BgmError {}

/// 当前 UTC 时间 ISO-8601（复用项目既有工具，不引入 chrono）。
pub fn now_iso8601() -> String {
    crate::deps::manifest::system_time_to_iso8601(SystemTime::now())
}

// ----------------------------------------------------------------------
// 类型过滤（全部/动画/电影/音乐）
// ----------------------------------------------------------------------

/// 用户可见的类型过滤。
///
/// - `all`：不带 `type`（返回所有类型，由 API 默认排序）；
/// - `anime`：`2` 动画；
/// - `movie`：`6` 三次元（真人影视；动画电影属动画类型 2，用「全部/动画」检索）；
/// - `music`：`3` 音乐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BgmTypeFilter {
    /// 全部类型。
    #[default]
    All,
    /// 动画（type=2）。
    Anime,
    /// 三次元影视（type=6）。
    Movie,
    /// 音乐（type=3）。
    Music,
}

impl BgmTypeFilter {
    /// 解析前端字符串（大小写不敏感；接受 `all/anime/movie/music` 与数字 `1/2/3/4/6`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "all" | "any" => Some(Self::All),
            "anime" | "animation" | "2" => Some(Self::Anime),
            "movie" | "film" | "real" | "6" => Some(Self::Movie),
            "music" | "3" => Some(Self::Music),
            _ => None,
        }
    }

    /// 发给 API 的 `filter.type`（`All` 返回空数组 = 不限制）。
    pub fn subject_types(self) -> &'static [u8] {
        match self {
            Self::All => &[],
            Self::Anime => &[2],
            Self::Movie => &[6],
            Self::Music => &[3],
        }
    }

    /// 前端/缓存 key 用的稳定 id。
    pub fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Anime => "anime",
            Self::Movie => "movie",
            Self::Music => "music",
        }
    }

    /// 中文标签。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Anime => "动画",
            Self::Movie => "电影（三次元）",
            Self::Music => "音乐",
        }
    }
}

/// 条目类型中文标签（1 书籍 / 2 动画 / 3 音乐 / 4 游戏 / 6 三次元）。
pub fn subject_type_label(subject_type: u8) -> &'static str {
    match subject_type {
        1 => "书籍",
        2 => "动画",
        3 => "音乐",
        4 => "游戏",
        6 => "三次元",
        _ => "未知",
    }
}

// ----------------------------------------------------------------------
// DTO（camelCase，前端 types.ts 一一对应）
// ----------------------------------------------------------------------

/// 条目封面各尺寸 URL（API 字段 `images`）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmImagesDto {
    /// 大图。
    pub large: Option<String>,
    /// 中图（400px）。
    pub common: Option<String>,
    /// 中图（800px）。
    pub medium: Option<String>,
    /// 小图（200px）。
    pub small: Option<String>,
    /// 网格图（100px）。
    pub grid: Option<String>,
}

/// 条目标签。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmTagDto {
    /// 标签名。
    pub name: String,
    /// 使用该标签的用户数。
    pub count: u64,
}

/// infobox 条目（已把 `[{k,v}]` 子项扁平化为 `父键/子键`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmInfoboxEntryDto {
    /// 键（如 `导演` / `别名/英文名`）。
    pub key: String,
    /// 值（HTML 实体已解码；数组子项用换行连接）。
    pub value: String,
}

/// 曲目（音乐条目 `/v0/episodes` 的 `type=0` 章节）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmTrackDto {
    /// 碟号（API `disc`；0/缺失为 `null`）。
    pub disc: Option<u32>,
    /// 曲目号（API `ep`，缺省用 `sort`）。
    pub number: u32,
    /// 曲名（原名）。
    pub title: String,
    /// 中文曲名（可能为 `null`）。
    pub title_cn: Option<String>,
    /// 时长秒（API `duration_seconds`；0/未知为 `null`）。
    pub duration_seconds: Option<u32>,
    /// 章节 id。
    pub episode_id: Option<u64>,
    /// 章节类型（0 本篇 / 1 SP / 2 OP / 3 ED / 4 PV / 5 MAD / 6 其他）。
    pub episode_type: u8,
}

/// 封面预览/缓存结果（CSP 限制下前端用 `dataUrl` 展示；`cachePath` 供排障/复用）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmCoverDto {
    /// 状态：`fetched` / `noCover` / `failed` / `skipped`。
    pub status: String,
    /// `data:<mime>;base64,…`（≤5 MiB，供 `<img>` 在 CSP `img-src data:` 下显示）。
    pub data_url: Option<String>,
    /// 本地缓存文件绝对路径（应用时复用同一份字节写 poster）。
    pub cache_path: Option<String>,
    /// 来源图片 URL（原始/回退后的实际下载 URL）。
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

/// 条目 DTO（搜索结果与详情共用；详情额外带 `infobox` / `tracks` / 派生字段）。
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmSubjectDto {
    /// 条目 id。
    pub id: u32,
    /// 条目类型（1/2/3/4/6）。
    pub subject_type: u8,
    /// 类型中文标签。
    pub type_label: String,
    /// 原名。
    pub name: String,
    /// 中文名（可能为 `null`/空）。
    pub name_cn: Option<String>,
    /// 展示名（中文名非空优先，否则原名）。
    pub display_name: String,
    /// 发售/播出日期（`YYYY-MM-DD`）。
    pub date: Option<String>,
    /// 年份（由 date 取前 4 位）。
    pub year: Option<u32>,
    /// 平台（TV/Web/电影…）。
    pub platform: Option<String>,
    /// 简介（HTML 实体已解码）。
    pub summary: Option<String>,
    /// 各尺寸封面 URL（http 已规范为 https）。
    pub images: BgmImagesDto,
    /// 首选封面 URL（large > common > medium > small > grid）。
    pub cover_url: Option<String>,
    /// 评分（0–10；无评分 `null`）。
    pub score: Option<f64>,
    /// 排名。
    pub rank: Option<u32>,
    /// 评分人数。
    pub rating_total: Option<u32>,
    /// 标签（按 API 顺序，通常是使用人数降序）。
    pub tags: Vec<BgmTagDto>,
    /// 章节/曲目数（API `eps`）。
    pub eps: Option<u32>,
    /// 数据库章节数（API `total_episodes`）。
    pub total_episodes: Option<u32>,
    /// 是否 R18（搜索默认过滤 nsfw=false）。
    pub nsfw: bool,
    /// 条目页 URL（来源回链）。
    pub subject_url: String,
    /// infobox（扁平键值；搜索列表也返回，前端详情直接展示）。
    pub infobox: Vec<BgmInfoboxEntryDto>,
    /// 曲目表（音乐条目详情由 `/v0/episodes` 填充；搜索列表为空）。
    pub tracks: Vec<BgmTrackDto>,
    /// 艺术家（音乐：infobox「艺术家」；影视：infobox「导演」）。
    pub artist: Option<String>,
    /// 厂牌/发行方（音乐：发行方/录音；影视：制作/出品/动画制作）。
    pub label: Option<String>,
    /// 番号（音乐 infobox「番号」；**不是** CUE CATALOG 的 UPC/EAN）。
    pub catalog_number: Option<String>,
    /// 片长（分钟；影视 infobox「片长」）。
    pub runtime_minutes: Option<u32>,
    /// 类型/题材（影视 infobox「类型」拆分）。
    pub genres: Vec<String>,
    /// 导演（拆分）。
    pub directors: Vec<String>,
    /// 编剧（拆分）。
    pub writers: Vec<String>,
    /// 主演 + 配角（拆分，主演在前）。
    pub actors: Vec<String>,
    /// 制作/出品/发行方（拆分，供 NFO `<studio>`）。
    pub studios: Vec<String>,
    /// 封面预览（CSP 限制下前端用 dataUrl 展示；下载失败只降级不阻断）。
    pub cover: Option<BgmCoverDto>,
}

impl BgmSubjectDto {
    /// 取 infobox 第一个匹配键的原始值（多值用换行连接由解析阶段完成）。
    pub fn infobox_value(&self, key: &str) -> Option<&str> {
        self.infobox
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.value.as_str())
    }
}

/// 一次搜索的结果（命令层转成 `BgmSearchDto`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmSearchDto {
    /// 查询词（规范化后）。
    pub keyword: String,
    /// 类型过滤 id（`all/anime/movie/music`）。
    pub type_filter: String,
    /// 类型过滤中文标签。
    pub type_filter_label: String,
    /// 实际发给 API 的 `filter.type`（空数组 = 不过滤）。
    pub subject_types: Vec<u8>,
    /// 匹配总数（API `total`）。
    pub total: u32,
    /// 结果条目（≤ [`BGM_SEARCH_LIMIT`]）。
    pub items: Vec<BgmSubjectDto>,
    /// 来源 id（固定 `bangumi`）。
    pub source: String,
    /// 来源展示名。
    pub source_label: String,
    /// 归属文案。
    pub attribution: String,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 缓存年龄秒（命中缓存时）。
    pub cache_age_seconds: Option<u64>,
    /// 非致命告警（空结果/截断/过期缓存回退/封面预览失败摘要）。
    pub warnings: Vec<String>,
    /// 查询时间（UTC ISO-8601）。
    pub fetched_at: String,
}

/// 条目详情结果（命令层转成 `BgmSubjectReportDto`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmSubjectReportDto {
    /// 条目详情。
    pub subject: BgmSubjectDto,
    /// 来源 id（固定 `bangumi`）。
    pub source: String,
    /// 来源展示名。
    pub source_label: String,
    /// 归属文案。
    pub attribution: String,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 缓存年龄秒（命中缓存时）。
    pub cache_age_seconds: Option<u64>,
    /// 非致命告警（曲目表缺失/过期缓存回退/封面预览失败）。
    pub warnings: Vec<String>,
    /// 查询时间（UTC ISO-8601）。
    pub fetched_at: String,
}

/// 动画本篇或特别篇列表（命令 `bgm_episodes`）。
///
/// 复用 [`BgmTrackDto`]：`number` 即话数、`title`/`title_cn` 为原名/中文名；
/// `total` 是 Bangumi 报告的本篇总话数，`episodes.len() < total` 时说明只返回了
/// 前 200 话（[`BGM_EPISODES_MAX_PAGES`] 页上限），warnings 会显式标注不完整。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmEpisodesReportDto {
    /// 条目 id。
    pub subject_id: u32,
    /// 本篇章节（已按 `(disc, number)` 稳定排序、按 `episode_id` 去重）。
    pub episodes: Vec<BgmTrackDto>,
    /// Bangumi 报告的本篇总话数。
    pub total: u32,
    /// 是否来自进程内缓存。
    pub from_cache: bool,
    /// 非致命告警（空列表/长番截断/过期缓存回退）。
    pub warnings: Vec<String>,
    /// 数据来源标识（固定 `bangumi`）。
    pub source: &'static str,
    /// UI 归属文案。
    pub attribution: &'static str,
}

/// 应用（写盘）结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BgmSidecarDto {
    /// 条目 id。
    pub subject_id: u32,
    /// 模式：`sidecar`（BD/DVD：NFO+JSON+poster）或 `coverOnly`（CD：仅缓存封面）。
    pub mode: String,
    /// 输出/媒体路径（目录模式为目录）。
    pub output_path: Option<String>,
    /// 写入的 NFO 路径（仅 sidecar 模式）。
    pub nfo_path: Option<String>,
    /// 写入的 JSON 路径（仅 sidecar 模式）。
    pub json_path: Option<String>,
    /// 封面结果（`coverOnly` 模式下 `cachePath` 即给 CD 表单的封面路径）。
    pub cover: BgmCoverDto,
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

// ----------------------------------------------------------------------
// API 原始结构（serde 严格 + default 容错；未知字段忽略）
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiImages {
    #[serde(default)]
    large: Option<String>,
    #[serde(default)]
    common: Option<String>,
    #[serde(default)]
    medium: Option<String>,
    #[serde(default)]
    small: Option<String>,
    #[serde(default)]
    grid: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiTag {
    #[serde(default)]
    name: String,
    #[serde(default)]
    count: u64,
}

/// 标签字段兼容：API 实际返回 `[{name,count,total_count}]`，部分文档示例是 `["tag"]`。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ApiTagValue {
    Object(ApiTag),
    Plain(String),
}

fn deserialize_tags<'de, D>(deserializer: D) -> Result<Vec<ApiTag>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = Vec::<ApiTagValue>::deserialize(deserializer)?;
    Ok(values
        .into_iter()
        .filter_map(|value| match value {
            ApiTagValue::Object(tag) => Some(tag),
            ApiTagValue::Plain(name) => Some(ApiTag { name, count: 0 }),
        })
        .collect())
}

#[derive(Debug, Clone, Deserialize)]
struct ApiInfoboxItem {
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: Value,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiRating {
    #[serde(default)]
    rank: Option<u32>,
    #[serde(default)]
    total: Option<u32>,
    #[serde(default)]
    score: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiSubject {
    #[serde(default)]
    id: u32,
    #[serde(rename = "type", default)]
    subject_type: u8,
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_cn: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    images: Option<ApiImages>,
    /// 旧接口/兼容字段：单张封面 URL。
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    rating: Option<ApiRating>,
    #[serde(default, deserialize_with = "deserialize_tags")]
    tags: Vec<ApiTag>,
    #[serde(default)]
    eps: Option<u32>,
    #[serde(default)]
    total_episodes: Option<u32>,
    #[serde(default)]
    infobox: Vec<ApiInfoboxItem>,
    #[serde(default)]
    nsfw: bool,
    /// 任务描述里的「扁平」响应也把 score/rank 放在顶层：兼容解析。
    #[serde(default)]
    score: Option<f64>,
    #[serde(default)]
    rank: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ApiEpisode {
    #[serde(default)]
    id: Option<u64>,
    #[serde(rename = "type", default)]
    episode_type: u8,
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_cn: Option<String>,
    #[serde(default)]
    sort: Option<f64>,
    #[serde(default)]
    ep: Option<f64>,
    #[serde(default)]
    disc: Option<u32>,
    #[serde(default)]
    duration_seconds: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiPage<T> {
    #[serde(default)]
    data: Vec<T>,
    #[serde(default)]
    results: Vec<T>,
    #[serde(default)]
    total: Option<u32>,
}

impl<T> ApiPage<T> {
    /// 兼容 `data`（OpenAPI v0 实际字段）与任务文档中的 `results` 两种字段名。
    fn into_parts(self) -> (Vec<T>, u32) {
        let items = if self.data.is_empty() {
            self.results
        } else {
            self.data
        };
        let total = self.total.unwrap_or(items.len() as u32);
        (items, total)
    }
}

/// 搜索解析结果（命令层不需要，单测/编排用）。
#[derive(Debug, Clone, PartialEq)]
pub struct BgmSearchPage {
    /// 匹配总数。
    pub total: u32,
    /// 条目列表。
    pub items: Vec<BgmSubjectDto>,
}

// ----------------------------------------------------------------------
// URL / 请求体构造
// ----------------------------------------------------------------------

/// 搜索 URL（POST，`limit`/`offset` 走 query）。
pub fn search_url(limit: u32) -> String {
    format!("{BGM_API_BASE}/v0/search/subjects?limit={limit}&offset=0")
}

/// 条目详情 URL。
pub fn subject_url(id: u32) -> String {
    format!("{BGM_API_BASE}/v0/subjects/{id}")
}

/// 章节（曲目）列表 URL。
pub fn episodes_url(id: u32, limit: u32) -> String {
    format!("{BGM_API_BASE}/v0/episodes?subject_id={id}&limit={limit}&offset=0")
}

/// 动画与音乐分开取号。特别篇须单独请求，同一作品可以同时有 EP1 和 SP1。
#[derive(Clone, Copy)]
enum Listing {
    Tracks,
    Episodes,
    Specials,
}

impl Listing {
    fn episode_type(self) -> u8 {
        u8::from(matches!(self, Self::Specials))
    }

    fn number(self, episode: &ApiEpisode) -> u32 {
        if matches!(self, Self::Tracks) {
            return episode
                .ep
                .or(episode.sort)
                .filter(|value| *value >= 0.0)
                .map(|value| value.round() as u32)
                .unwrap_or(0);
        }
        // 5.5 等总集篇不能四舍五入成第 6 集。
        episode
            .ep
            .filter(|value| *value != 0.0)
            .or(episode.sort)
            .filter(|value| *value > 0.0 && value.fract() == 0.0 && *value <= u32::MAX as f64)
            .map(|value| value as u32)
            .unwrap_or(0)
    }
}

/// 条目在 Bangumi 网页上的来源回链。
pub fn subject_page_url(id: u32) -> String {
    format!("{BGM_SITE_BASE}/subject/{id}")
}

/// 搜索请求体（JSON 字符串）：`keyword` + `sort: match` + `filter.type` + `filter.nsfw=false`。
pub fn search_request_body(keyword: &str, filter: BgmTypeFilter) -> String {
    let types = filter.subject_types();
    let body = if types.is_empty() {
        serde_json::json!({
            "keyword": keyword,
            "sort": "match",
            "filter": { "nsfw": false }
        })
    } else {
        serde_json::json!({
            "keyword": keyword,
            "sort": "match",
            "filter": { "type": types, "nsfw": false }
        })
    };
    body.to_string()
}

// ----------------------------------------------------------------------
// 解析
// ----------------------------------------------------------------------

/// 解析搜索结果（`{data|results:[Subject], total}`）。
pub fn parse_search_response(bytes: &[u8]) -> Result<BgmSearchPage, String> {
    let page: ApiPage<ApiSubject> = serde_json::from_slice(bytes)
        .map_err(|error| format!("Bangumi 搜索结果 JSON 解析失败：{error}"))?;
    let (items, total) = page.into_parts();
    Ok(BgmSearchPage {
        total,
        items: items.iter().map(subject_from_api).collect(),
    })
}

/// 解析条目详情（`Subject` 对象）。
pub fn parse_subject_response(bytes: &[u8]) -> Result<BgmSubjectDto, String> {
    let subject: ApiSubject = serde_json::from_slice(bytes)
        .map_err(|error| format!("Bangumi 条目 JSON 解析失败：{error}"))?;
    Ok(subject_from_api(&subject))
}

/// 解析章节列表为曲目表（`{data:[Episode]}`；只保留 `type=0` 本篇章节）。
#[cfg(test)]
pub fn parse_episodes_response(bytes: &[u8]) -> Result<Vec<BgmTrackDto>, String> {
    parse_episodes_page(bytes).map(|(tracks, _total)| tracks)
}

/// 解析章节列表（曲目表 + API total；total 用于「列表不完整」告警）。
pub fn parse_episodes_page(bytes: &[u8]) -> Result<(Vec<BgmTrackDto>, u32), String> {
    parse_listing(bytes, Listing::Tracks)
}

fn parse_listing(bytes: &[u8], listing: Listing) -> Result<(Vec<BgmTrackDto>, u32), String> {
    let page: ApiPage<ApiEpisode> = serde_json::from_slice(bytes)
        .map_err(|error| format!("Bangumi 章节 JSON 解析失败：{error}"))?;
    let (episodes, total) = page.into_parts();
    let mut tracks: Vec<BgmTrackDto> = episodes
        .iter()
        .filter(|episode| episode.episode_type == listing.episode_type())
        .map(|episode| {
            let number = listing.number(episode);
            BgmTrackDto {
                disc: episode.disc.filter(|disc| *disc > 0),
                number,
                title: html_unescape(&episode.name),
                title_cn: episode
                    .name_cn
                    .as_deref()
                    .map(html_unescape)
                    .filter(|value| !value.trim().is_empty()),
                duration_seconds: episode
                    .duration_seconds
                    .filter(|seconds| *seconds > 0),
                episode_id: episode.id,
                episode_type: episode.episode_type,
            }
        })
        .collect();
    // 稳定排序：先碟号（缺省按 0），再曲目号；不重排播放顺序。
    tracks.sort_by_key(|track| (track.disc.unwrap_or(0), track.number));
    Ok((tracks, total))
}

/// API 条目 → 公共 DTO（含 infobox 扁平化、派生字段、封面 URL 规范化）。
fn subject_from_api(api: &ApiSubject) -> BgmSubjectDto {
    let images = api.images.clone().unwrap_or_default();
    let mut images = BgmImagesDto {
        large: normalize_optional_cover_url(images.large.as_deref()),
        common: normalize_optional_cover_url(images.common.as_deref()),
        medium: normalize_optional_cover_url(images.medium.as_deref()),
        small: normalize_optional_cover_url(images.small.as_deref()),
        grid: normalize_optional_cover_url(images.grid.as_deref()),
    };
    // 兼容旧字段：`image` 只有单张时补进 large（不覆盖已有值）。
    if images.large.is_none() {
        images.large = normalize_optional_cover_url(api.image.as_deref());
    }
    let cover_url = images
        .large
        .clone()
        .or_else(|| images.common.clone())
        .or_else(|| images.medium.clone())
        .or_else(|| images.small.clone())
        .or_else(|| images.grid.clone());
    let name = html_unescape(&api.name);
    let name_cn = api
        .name_cn
        .as_deref()
        .map(html_unescape)
        .filter(|value| !value.trim().is_empty());
    let display_name = name_cn.clone().unwrap_or_else(|| name.clone());
    let infobox = flatten_infobox(&api.infobox);
    let tags: Vec<BgmTagDto> = api
        .tags
        .iter()
        .filter(|tag| !tag.name.trim().is_empty())
        .map(|tag| BgmTagDto {
            name: html_unescape(&tag.name),
            count: tag.count,
        })
        .collect();
    let date = api
        .date
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let year = date
        .as_deref()
        .and_then(|value| value.get(..4))
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|year| (1800..=2200).contains(year));
    let rating = api.rating.clone().unwrap_or_default();
    let score = rating.score.or(api.score).filter(|score| *score > 0.0);
    let rank = rating.rank.or(api.rank).filter(|rank| *rank > 0);
    let artist = if api.subject_type == 3 {
        infobox_first(&infobox, &["艺术家", "歌手"])
    } else {
        infobox_first(&infobox, &["导演"])
    };
    let label = if api.subject_type == 3 {
        infobox_first(&infobox, &["发行方", "录音"])
    } else {
        infobox_first(&infobox, &["制作", "出品", "动画制作"])
    };
    let catalog_number = if api.subject_type == 3 {
        infobox_first(&infobox, &["番号"])
    } else {
        None
    };
    BgmSubjectDto {
        id: api.id,
        subject_type: api.subject_type,
        type_label: subject_type_label(api.subject_type).to_owned(),
        name,
        name_cn,
        display_name,
        date,
        year,
        platform: api
            .platform
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        summary: api
            .summary
            .as_deref()
            .map(html_unescape)
            .filter(|value| !value.trim().is_empty()),
        images,
        cover_url,
        score,
        rank,
        rating_total: rating.total.filter(|total| *total > 0),
        tags,
        eps: api.eps.filter(|eps| *eps > 0),
        total_episodes: api.total_episodes.filter(|eps| *eps > 0),
        nsfw: api.nsfw,
        subject_url: subject_page_url(api.id),
        artist,
        label,
        catalog_number,
        runtime_minutes: infobox_first(&infobox, &["片长"]).and_then(|value| parse_minutes(&value)),
        genres: split_infobox_values(&infobox, &["类型"]),
        directors: split_infobox_values(&infobox, &["导演"]),
        writers: split_infobox_values(&infobox, &["编剧"]),
        actors: {
            let mut actors = split_infobox_values(&infobox, &["主演"]);
            for actor in split_infobox_values(&infobox, &["配角"]) {
                if !actors.contains(&actor) {
                    actors.push(actor);
                }
            }
            actors
        },
        studios: split_infobox_values(&infobox, &["制作", "出品", "动画制作"]),
        infobox,
        tracks: Vec::new(),
        cover: None,
    }
}

/// infobox → 扁平键值列表。
///
/// API 形态：`[{key, value: String | [{v}, {k,v}]}]`。数组子项：
/// - 无 `k`：同名键折叠成换行连接（如「别名」多行）；
/// - 有 `k`：生成 `父键/子键`（如「别名/英文名」）。
fn flatten_infobox(items: &[ApiInfoboxItem]) -> Vec<BgmInfoboxEntryDto> {
    let mut entries: Vec<BgmInfoboxEntryDto> = Vec::with_capacity(items.len());
    for item in items {
        let key = item.key.trim();
        if key.is_empty() {
            continue;
        }
        let key = key.to_owned();
        match &item.value {
            Value::String(value) => {
                let value = html_unescape(value).trim().to_owned();
                if !value.is_empty() {
                    entries.push(BgmInfoboxEntryDto { key, value });
                }
            }
            Value::Array(sub_items) => {
                for sub in sub_items {
                    match sub {
                        Value::Object(map) => {
                            let Some(Value::String(value)) = map.get("v") else {
                                continue;
                            };
                            let value = html_unescape(value).trim().to_owned();
                            if value.is_empty() {
                                continue;
                            }
                            let sub_key = map
                                .get("k")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|value| !value.is_empty());
                            match sub_key {
                                Some(sub_key) => entries.push(BgmInfoboxEntryDto {
                                    key: format!("{key}/{sub_key}"),
                                    value,
                                }),
                                None => append_infobox_value(&mut entries, &key, &value),
                            }
                        }
                        Value::String(value) => {
                            let value = html_unescape(value).trim().to_owned();
                            if !value.is_empty() {
                                append_infobox_value(&mut entries, &key, &value);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Value::Number(number) => {
                entries.push(BgmInfoboxEntryDto {
                    key,
                    value: number.to_string(),
                });
            }
            _ => {}
        }
    }
    entries
}

/// 同键追加（换行连接），保持 infobox 原始顺序。
fn append_infobox_value(entries: &mut Vec<BgmInfoboxEntryDto>, key: &str, value: &str) {
    if let Some(existing) = entries.iter_mut().find(|entry| entry.key == key) {
        if !existing.value.is_empty() {
            existing.value.push('\n');
        }
        existing.value.push_str(value);
    } else {
        entries.push(BgmInfoboxEntryDto {
            key: key.to_owned(),
            value: value.to_owned(),
        });
    }
}

/// 取 infobox 第一个匹配键的值（按给定键顺序）。
fn infobox_first(entries: &[BgmInfoboxEntryDto], keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(entry) = entries.iter().find(|entry| entry.key == *key) {
            let value = entry.value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// 拆分多值 infobox（`、`/`，`/`,`/`/`/`;`/换行），去空去重。
fn split_infobox_values(entries: &[BgmInfoboxEntryDto], keys: &[&str]) -> Vec<String> {
    let Some(raw) = infobox_first(entries, keys) else {
        return Vec::new();
    };
    let mut values: Vec<String> = Vec::new();
    for part in raw.split(['、', '，', ',', '/', '；', ';', '\n']) {
        let part = part.trim();
        if part.is_empty() || values.iter().any(|value| value == part) {
            continue;
        }
        values.push(part.to_owned());
    }
    values
}

/// 解析「155分钟」/「24 分钟」/「155 min」为分钟数（取第一段数字）。
fn parse_minutes(raw: &str) -> Option<u32> {
    let digits: String = raw
        .chars()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse::<u32>().ok().filter(|minutes| *minutes > 0)
}

/// 封面 URL 规范化：仅 HTTPS、主机必须在 [`BANGUMI_ALLOWLIST`] 内。
///
/// API 历史上会返回 `http://lain.bgm.tv/...`，对白名单内主机做 http→https 升级；
/// 其它 scheme/主机一律返回 `None`（不跟随任意 URL）。
pub fn normalize_cover_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = if let Some(rest) = trimmed.strip_prefix("http://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if !host.eq_ignore_ascii_case("lain.bgm.tv") {
            return None;
        }
        format!("https://{rest}")
    } else if trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        return None;
    };
    if BANGUMI_ALLOWLIST.allows_url(&url) {
        Some(url)
    } else {
        None
    }
}

/// 可选封面 URL 的规范化（空/非法 → `None`）。
fn normalize_optional_cover_url(raw: Option<&str>) -> Option<String> {
    raw.and_then(normalize_cover_url)
}

/// 最小 HTML 实体解码（Bangumi wiki/summary 常见 `&amp;`/`&quot;`/数字实体）。
pub fn html_unescape(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        output.push_str(&rest[..position]);
        let after = &rest[position..];
        let entity = after
            .find(';')
            .filter(|end| *end <= 12)
            .map(|end| (&after[1..end], end));
        match entity.and_then(|(name, end)| decode_entity(name).map(|ch| (ch, end))) {
            Some((ch, end)) => {
                output.push(ch);
                rest = &after[end + 1..];
            }
            None => {
                output.push('&');
                rest = &after[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

/// 单个 HTML 实体（不含 `&`/`;`）→ 字符。
fn decode_entity(entity: &str) -> Option<char> {
    let ch = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "middot" => '·',
        "ldquo" => '“',
        "rdquo" => '”',
        "lsquo" => '‘',
        "rsquo" => '’',
        "bull" => '•',
        _ => {
            let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok()?
            } else if let Some(decimal) = entity.strip_prefix('#') {
                decimal.parse::<u32>().ok()?
            } else {
                return None;
            };
            char::from_u32(code)?
        }
    };
    Some(ch)
}

// ----------------------------------------------------------------------
// 封面下载
// ----------------------------------------------------------------------

/// 封面用途（决定候选 URL 顺序与字节上限）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgmCoverSize {
    /// 搜索结果缩略图（优先 `small`/`grid`；≤256 KiB）。
    Thumb,
    /// 详情预览（优先 `large`，超限回退 `common`；≤1.5 MiB）。
    Preview,
    /// 应用写 poster（优先 `large`；≤10 MiB）。
    Poster,
}

impl BgmCoverSize {
    /// 该用途的字节上限。
    pub fn max_bytes(self) -> usize {
        match self {
            Self::Thumb => BGM_THUMB_MAX_BYTES,
            Self::Preview => BGM_PREVIEW_MAX_BYTES,
            Self::Poster => BGM_POSTER_MAX_BYTES,
        }
    }
}

/// 一次成功下载的封面字节 + 元信息。
#[derive(Debug, Clone, PartialEq)]
pub struct BgmCoverBytes {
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
    /// 降级说明（如 large 超限回退 common；成功但非首选）。
    pub note: Option<String>,
}

/// MIME → 文件扩展名（JPEG/PNG）。
pub fn image_extension(mime: &str) -> &'static str {
    if mime.contains("png") { "png" } else { "jpg" }
}

/// 字节 → `data:<mime>;base64,…`（超过 `max_bytes` 返回 `None`，避免 IPC 过大）。
pub fn cover_data_url(mime: &str, bytes: &[u8], max_bytes: usize) -> Option<String> {
    use base64::Engine as _;
    if bytes.is_empty() || bytes.len() > max_bytes {
        return None;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

/// 封面 URL 候选顺序（按用途）。
fn cover_candidates(subject: &BgmSubjectDto, size: BgmCoverSize) -> Vec<String> {
    let mut raw: Vec<&String> = Vec::new();
    match size {
        BgmCoverSize::Thumb => {
            push_cover_url(&mut raw, &subject.images.small);
            push_cover_url(&mut raw, &subject.images.grid);
            push_cover_url(&mut raw, &subject.images.common);
            push_cover_url(&mut raw, &subject.images.medium);
            push_cover_url(&mut raw, &subject.images.large);
        }
        BgmCoverSize::Preview | BgmCoverSize::Poster => {
            push_cover_url(&mut raw, &subject.images.large);
            push_cover_url(&mut raw, &subject.images.common);
            push_cover_url(&mut raw, &subject.images.medium);
        }
    }
    let mut out: Vec<String> = Vec::new();
    for url in raw {
        if let Some(url) = normalize_cover_url(url) {
            if !out.contains(&url) {
                out.push(url);
            }
        }
    }
    out
}

/// 追加去重后的封面 URL 引用。
fn push_cover_url<'a>(raw: &mut Vec<&'a String>, value: &'a Option<String>) {
    if let Some(value) = value.as_ref() {
        if !raw.iter().any(|existing| *existing == value) {
            raw.push(value);
        }
    }
}

// ----------------------------------------------------------------------
// 客户端
// ----------------------------------------------------------------------

/// 搜索缓存值。
#[derive(Debug, Clone, PartialEq)]
struct SearchCacheValue {
    total: u32,
    items: Vec<BgmSubjectDto>,
}

/// 一次搜索的客户端结果。
#[derive(Debug, Clone, PartialEq)]
pub struct BgmSearchOutcome {
    /// 规范化查询词。
    pub keyword: String,
    /// 类型过滤。
    pub filter: BgmTypeFilter,
    /// 匹配总数。
    pub total: u32,
    /// 条目列表。
    pub items: Vec<BgmSubjectDto>,
    /// 是否命中缓存。
    pub from_cache: bool,
    /// 缓存年龄。
    pub cache_age: Option<Duration>,
    /// 非致命告警。
    pub warnings: Vec<String>,
}

/// 一次条目详情的客户端结果。
#[derive(Debug, Clone, PartialEq)]
pub struct BgmSubjectOutcome {
    /// 条目详情（音乐类型含曲目表）。
    pub subject: BgmSubjectDto,
    /// 是否命中缓存。
    pub from_cache: bool,
    /// 缓存年龄。
    pub cache_age: Option<Duration>,
    /// 非致命告警。
    pub warnings: Vec<String>,
}

/// Bangumi 客户端（串行限流 + 进程内缓存 + 有界重试 + 过期缓存回退）。
pub struct BangumiClient {
    transport: SharedTransport,
    user_agent: String,
    api_limiter: RateLimiter,
    cover_limiter: RateLimiter,
    search_cache: MemoryCache<SearchCacheValue>,
    subject_cache: MemoryCache<BgmSubjectDto>,
    episodes_cache: MemoryCache<(Vec<BgmTrackDto>, u32)>,
    cover_cache: MemoryCache<BgmCoverBytes>,
}

impl BangumiClient {
    /// 生产默认（系统时钟 / 30 min 搜索缓存 / 6 h 条目缓存 / 1.1 s API 限流）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            BGM_USER_AGENT,
            BGM_SEARCH_CACHE_TTL,
            BGM_SUBJECT_CACHE_TTL,
            Arc::new(SystemClock),
            BGM_MIN_INTERVAL,
            BGM_COVER_MIN_INTERVAL,
        )
    }

    /// 全参数构造（单测注入 `MockTransport` / `TestClock` / 零间隔）。
    #[allow(clippy::too_many_arguments)]
    pub fn with_parts(
        transport: SharedTransport,
        user_agent: impl Into<String>,
        search_ttl: Duration,
        subject_ttl: Duration,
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
            subject_cache: MemoryCache::with_clock(subject_ttl, clock.clone()),
            episodes_cache: MemoryCache::with_clock(subject_ttl, clock.clone()),
            cover_cache: MemoryCache::with_clock(BGM_SUBJECT_CACHE_TTL, clock),
        }
    }

    /// 当前 User-Agent（单测断言用）。
    #[cfg(test)]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// API 最小请求间隔（单测断言用）。
    #[cfg(test)]
    pub fn min_interval(&self) -> Duration {
        self.api_limiter.interval()
    }

    /// 清空所有进程内缓存（单测/设置变更用）。
    #[cfg(test)]
    pub fn clear_cache(&self) {
        self.search_cache.clear();
        self.subject_cache.clear();
        self.episodes_cache.clear();
        self.cover_cache.clear();
    }

    /// 搜索（用户显式触发；空关键词/非法类型不发请求）。
    pub fn search_with(
        &self,
        keyword: &str,
        filter: BgmTypeFilter,
        gate: &HttpGate<'_>,
    ) -> Result<BgmSearchOutcome, BgmError> {
        let Some(keyword) = normalize_search_query(keyword) else {
            return Err(BgmError::new(
                BGM_INVALID_KEYWORD_CODE,
                "搜索关键词为空（或只含控制字符）",
            ));
        };
        let cache_key = format!("search:{}:{}", filter.id(), keyword.to_lowercase());
        if let Some(cached) = self.search_cache.get(&cache_key) {
            return Ok(self.search_outcome(
                keyword,
                filter,
                cached.value.total,
                cached.value.items,
                true,
                Some(cached.age),
                Vec::new(),
            ));
        }
        let body = search_request_body(&keyword, filter);
        let url = search_url(BGM_SEARCH_LIMIT);
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", BGM_ACCEPT),
            ("Content-Type", "application/json"),
        ];
        if gate.should_abort() {
            return match self.stale_search(&cache_key) {
                Some((value, age)) => Ok(self.search_outcome(
                    keyword,
                    filter,
                    value.total,
                    value.items,
                    true,
                    Some(age),
                    vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                )),
                None => Err(BgmError::new(
                    BGM_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        self.api_limiter.acquire();
        let response = post_json_with_retry_allowed(
            self.transport.as_ref(),
            "Bangumi",
            &url,
            &headers,
            body.as_bytes(),
            MAX_JSON_RESPONSE_BYTES,
            gate,
            RetryPolicy::metadata(),
            Some(&BANGUMI_ALLOWLIST),
        );
        match response {
            Ok(response) => {
                if response.is_not_found() {
                    return Err(BgmError::new(
                        BGM_NOT_IN_DATABASE_CODE,
                        format!("Bangumi 未找到匹配条目（HTTP 404）：{keyword}"),
                    ));
                }
                if !response.is_success() {
                    return Err(BgmError::new(
                        BGM_SERVER_ERROR_CODE,
                        format!("Bangumi 搜索失败：HTTP {}", response.status),
                    ));
                }
                if response.is_html() {
                    return Err(BgmError::new(
                        BGM_INVALID_RESPONSE_CODE,
                        "Bangumi 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
                    ));
                }
                let page = parse_search_response(&response.body)
                    .map_err(|message| BgmError::new(BGM_INVALID_RESPONSE_CODE, message))?;
                let mut warnings = Vec::new();
                if page.items.is_empty() {
                    warnings.push(
                        "Bangumi 未找到匹配条目：可更换关键词或类型过滤（搜索为 Bangumi 实验性 API）"
                            .to_owned(),
                    );
                } else if page.total > page.items.len() as u32 {
                    warnings.push(format!(
                        "共 {} 条匹配，仅返回前 {} 条（单次搜索上限 {}）",
                        page.total,
                        page.items.len(),
                        BGM_SEARCH_LIMIT
                    ));
                }
                self.search_cache.insert(
                    cache_key.clone(),
                    SearchCacheValue {
                        total: page.total,
                        items: page.items.clone(),
                    },
                );
                Ok(self.search_outcome(
                    keyword,
                    filter,
                    page.total,
                    page.items,
                    false,
                    None,
                    warnings,
                ))
            }
            Err(diagnostics) => {
                if Self::is_stale_eligible(diagnostics.kind) {
                    if let Some((value, age)) = self.stale_search(&cache_key) {
                        return Ok(self.search_outcome(
                            keyword,
                            filter,
                            value.total,
                            value.items,
                            true,
                            Some(age),
                            vec![stale_warning(age, &diagnostics)],
                        ));
                    }
                }
                Err(BgmError::from_diagnostics(&diagnostics))
            }
        }
    }

    /// 条目详情（音乐类型额外拉取曲目表；曲目失败只降级为 warning）。
    pub fn subject_with(
        &self,
        id: u32,
        include_tracks: bool,
        gate: &HttpGate<'_>,
    ) -> Result<BgmSubjectOutcome, BgmError> {
        if id == 0 {
            return Err(BgmError::new(
                BGM_INVALID_SUBJECT_ID_CODE,
                "条目 id 非法（需要正整数）",
            ));
        }
        let cache_key = format!("subject:{id}:tracks={include_tracks}");
        if let Some(cached) = self.subject_cache.get(&cache_key) {
            return Ok(BgmSubjectOutcome {
                subject: cached.value,
                from_cache: true,
                cache_age: Some(cached.age),
                warnings: Vec::new(),
            });
        }
        let url = subject_url(id);
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", BGM_ACCEPT),
        ];
        if gate.should_abort() {
            return match self.stale_subject(id, include_tracks) {
                Some((cached, age)) => Ok(BgmSubjectOutcome {
                    subject: cached,
                    from_cache: true,
                    cache_age: Some(age),
                    warnings: vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                }),
                None => Err(BgmError::new(
                    BGM_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        self.api_limiter.acquire();
        let response = get_with_retry_allowed(
            self.transport.as_ref(),
            "Bangumi",
            &url,
            &headers,
            MAX_JSON_RESPONSE_BYTES,
            gate,
            RetryPolicy::metadata(),
            Some(&BANGUMI_ALLOWLIST),
        );
        let response = match response {
            Ok(response) => response,
            Err(diagnostics) => {
                if Self::is_stale_eligible(diagnostics.kind) {
                    if let Some((cached, age)) = self.stale_subject(id, include_tracks) {
                        return Ok(BgmSubjectOutcome {
                            subject: cached,
                            from_cache: true,
                            cache_age: Some(age),
                            warnings: vec![stale_warning(age, &diagnostics)],
                        });
                    }
                }
                return Err(BgmError::from_diagnostics(&diagnostics));
            }
        };
        if response.is_not_found() {
            return Err(BgmError::new(
                BGM_NOT_IN_DATABASE_CODE,
                format!("Bangumi 条目 {id} 不存在（HTTP 404；该条目对未登录请求不可见）"),
            ));
        }
        if !response.is_success() {
            return Err(BgmError::new(
                BGM_SERVER_ERROR_CODE,
                format!("Bangumi 条目 {id} 获取失败：HTTP {}", response.status),
            ));
        }
        if response.is_html() {
            return Err(BgmError::new(
                BGM_INVALID_RESPONSE_CODE,
                "Bangumi 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
            ));
        }
        let mut subject = parse_subject_response(&response.body)
            .map_err(|message| BgmError::new(BGM_INVALID_RESPONSE_CODE, message))?;
        let mut warnings = Vec::new();
        if include_tracks && subject.subject_type == 3 {
            match self.fetch_tracks(id, gate) {
                Ok((tracks, track_total)) => {
                    if tracks.is_empty() {
                        warnings.push(
                            "Bangumi 未提供该专辑的曲目列表：请在应用中手动填写曲目（不影响抓轨）"
                                .to_owned(),
                        );
                    } else if track_total > tracks.len() as u32 {
                        warnings.push(format!(
                            "曲目列表可能不完整（{}/{} 条）：请核对后手动补全",
                            tracks.len(),
                            track_total
                        ));
                    }
                    subject.tracks = tracks;
                }
                Err(error) => {
                    warnings.push(format!(
                        "曲目列表获取失败（{}）：请手动填写曲目；专辑/艺术家/日期仍可使用",
                        error
                    ));
                }
            }
        }
        self.subject_cache.insert(cache_key, subject.clone());
        Ok(BgmSubjectOutcome {
            subject,
            from_cache: false,
            cache_age: None,
            warnings,
        })
    }

    /// 动画章节列表（本篇或特别篇，最多 2 页 / 200 话）。
    ///
    /// - `total > 100` 且第 1 页有数据时再拉第 2 页（长番 2-cour/100+ 话）；
    /// - 最多 2 次请求，超过 200 话时显式告警「列表可能不完整」；
    /// - 按 `episode_id` 去重、按 `(disc, number)` 稳定排序；
    /// - 网络/限流/服务器失败回退过期缓存（带显式 warning），认证/404 等确定性错误不回退。
    pub fn episodes_with(
        &self,
        id: u32,
        specials: bool,
        gate: &HttpGate<'_>,
    ) -> Result<BgmEpisodesReportDto, BgmError> {
        if id == 0 {
            return Err(BgmError::new(
                BGM_INVALID_SUBJECT_ID_CODE,
                "条目 id 非法（需要正整数）",
            ));
        }
        let listing = if specials { Listing::Specials } else { Listing::Episodes };
        let kind = listing.episode_type();
        let cache_key = format!("episodes:{id}:{kind}");
        if let Some(cached) = self.episodes_cache.get(&cache_key) {
            let (episodes, total) = cached.value;
            return Ok(Self::episodes_report(id, episodes, total, true, Vec::new()));
        }
        if gate.should_abort() {
            return match self.stale_episodes(&cache_key) {
                Some(((episodes, total), age)) => Ok(Self::episodes_report(
                    id,
                    episodes,
                    total,
                    true,
                    vec![format!(
                        "在线查询已中止，回退过期缓存（{:.0} 分钟前，可能过期）",
                        age.as_secs_f64() / 60.0
                    )],
                )),
                None => Err(BgmError::new(
                    BGM_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                )),
            };
        }
        let mut episodes: Vec<BgmTrackDto> = Vec::new();
        let mut total = 0u32;
        let mut warnings = Vec::new();
        for page in 0..BGM_EPISODES_MAX_PAGES {
            // 第 2 页只在第 1 页明确还有更多本篇章节时请求（严格限制最多 2 次）。
            if page > 0 && (total <= BGM_EPISODES_PAGE_SIZE || episodes.is_empty()) {
                break;
            }
            let offset = page * BGM_EPISODES_PAGE_SIZE;
            let url = format!(
                "{BGM_API_BASE}/v0/episodes?subject_id={id}&type={kind}&limit={BGM_EPISODES_PAGE_SIZE}&offset={offset}"
            );
            let headers = [
                ("User-Agent", self.user_agent.as_str()),
                ("Accept", BGM_ACCEPT),
            ];
            self.api_limiter.acquire();
            let response = get_with_retry_allowed(
                self.transport.as_ref(),
                "BangumiEpisodes",
                &url,
                &headers,
                MAX_JSON_RESPONSE_BYTES,
                gate,
                RetryPolicy::metadata(),
                Some(&BANGUMI_ALLOWLIST),
            );
            let response = match response {
                Ok(response) => response,
                Err(diagnostics) => {
                    if page == 0 {
                        if Self::is_stale_eligible(diagnostics.kind) {
                            if let Some(((episodes, total), age)) = self.stale_episodes(&cache_key) {
                                return Ok(Self::episodes_report(
                                    id,
                                    episodes,
                                    total,
                                    true,
                                    vec![stale_warning(age, &diagnostics)],
                                ));
                            }
                        }
                        return Err(BgmError::from_diagnostics(&diagnostics));
                    }
                    // 第 1 页已成功：第 2 页失败只降级为 partial 告警（不丢弃已取到的章节）。
                    warnings.push(format!(
                        "章节列表第 {} 页获取失败（{}）：仅返回前 {} 话，列表可能不完整",
                        page + 1,
                        BgmError::from_diagnostics(&diagnostics),
                        episodes.len()
                    ));
                    break;
                }
            };
            if response.is_not_found() {
                if page == 0 {
                    return Err(BgmError::new(
                        BGM_NOT_IN_DATABASE_CODE,
                        format!("Bangumi 条目 {id} 不存在（HTTP 404；该条目对未登录请求不可见）"),
                    ));
                }
                warnings.push(format!(
                    "章节列表第 {} 页返回 HTTP 404：仅返回前 {} 话，列表可能不完整",
                    page + 1,
                    episodes.len()
                ));
                break;
            }
            if !response.is_success() {
                if page == 0 {
                    return Err(BgmError::new(
                        BGM_SERVER_ERROR_CODE,
                        format!("Bangumi 条目 {id} 章节列表获取失败：HTTP {}", response.status),
                    ));
                }
                warnings.push(format!(
                    "章节列表第 {} 页获取失败（HTTP {}）：仅返回前 {} 话，列表可能不完整",
                    page + 1,
                    response.status,
                    episodes.len()
                ));
                break;
            }
            if response.is_html() {
                if page == 0 {
                    return Err(BgmError::new(
                        BGM_INVALID_RESPONSE_CODE,
                        "Bangumi 返回 HTML 而不是 JSON（可能被代理/网络设备拦截）",
                    ));
                }
                warnings.push(format!(
                    "章节列表第 {} 页返回 HTML 而不是 JSON：仅返回前 {} 话，列表可能不完整",
                    page + 1,
                    episodes.len()
                ));
                break;
            }
            let (page_tracks, page_total) = parse_listing(&response.body, listing)
                .map_err(|message| BgmError::new(BGM_INVALID_RESPONSE_CODE, message))?;
            if page == 0 {
                total = page_total;
            }
            let before = episodes.len();
            episodes.extend(page_tracks);
            // 末页/空页：不再继续请求（严格限制在 2 页以内）。
            if episodes.len() == before {
                break;
            }
        }
        // 去重（同一话可能因 API 分页边界重复返回；无 id 的章节保留）。
        let mut seen_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
        episodes.retain(|track| match track.episode_id {
            Some(episode_id) => seen_ids.insert(episode_id),
            None => true,
        });
        // 稳定排序：先碟号（缺省按 0），再话数；不重排播放顺序。
        episodes.sort_by_key(|track| (track.disc.unwrap_or(0), track.number));
        if total > episodes.len() as u32 {
            warnings.push(format!(
                "章节列表可能不完整（{}/{} 话）：单次最多拉取 {} 页 / {} 话，请手动补全后续集数",
                episodes.len(),
                total,
                BGM_EPISODES_MAX_PAGES,
                BGM_EPISODES_MAX_PAGES * BGM_EPISODES_PAGE_SIZE
            ));
        } else if episodes.is_empty() {
            warnings.push(
                if specials {
                    "Bangumi 未列出特别篇，请检查是否作为独立 OVA 收录。"
                } else {
                    "Bangumi 未提供该条目的本篇章节列表，可手动填写集数或稍后重试。"
                }
                .to_owned(),
            );
        }
        self.episodes_cache
            .insert(cache_key, (episodes.clone(), total));
        Ok(Self::episodes_report(id, episodes, total, false, warnings))
    }

    /// 构造章节列表报告（固定 source/attribution）。
    fn episodes_report(
        id: u32,
        episodes: Vec<BgmTrackDto>,
        total: u32,
        from_cache: bool,
        warnings: Vec<String>,
    ) -> BgmEpisodesReportDto {
        BgmEpisodesReportDto {
            subject_id: id,
            episodes,
            total,
            from_cache,
            warnings,
            source: BGM_SOURCE,
            attribution: BGM_ATTRIBUTION,
        }
    }

    /// 拉取音乐条目的章节列表（`/v0/episodes`）。
    fn fetch_tracks(
        &self,
        id: u32,
        gate: &HttpGate<'_>,
    ) -> Result<(Vec<BgmTrackDto>, u32), BgmError> {
        let url = episodes_url(id, 200);
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", BGM_ACCEPT),
        ];
        self.api_limiter.acquire();
        let response = get_with_retry_allowed(
            self.transport.as_ref(),
            "BangumiEpisodes",
            &url,
            &headers,
            MAX_JSON_RESPONSE_BYTES,
            gate,
            RetryPolicy::metadata(),
            Some(&BANGUMI_ALLOWLIST),
        )
        .map_err(|diagnostics| BgmError::from_diagnostics(&diagnostics))?;
        if !response.is_success() {
            return Err(BgmError::new(
                BGM_SERVER_ERROR_CODE,
                format!("曲目列表获取失败：HTTP {}", response.status),
            ));
        }
        parse_episodes_page(&response.body)
            .map_err(|message| BgmError::new(BGM_INVALID_RESPONSE_CODE, message))
    }

    /// 下载封面（按用途候选顺序回退；进程内缓存同一 URL 不重复下载）。
    pub fn fetch_cover_with(
        &self,
        subject: &BgmSubjectDto,
        size: BgmCoverSize,
        gate: &HttpGate<'_>,
    ) -> Result<BgmCoverBytes, BgmError> {
        let candidates = cover_candidates(subject, size);
        if candidates.is_empty() {
            if subject.cover_url.is_some() {
                return Err(BgmError::new(
                    BGM_COVER_HOST_REJECTED_CODE,
                    format!(
                        "Bangumi 条目 {} 的封面 URL 不在白名单（仅允许 https + lain.bgm.tv/bgm.tv）：{:?}",
                        subject.id, subject.cover_url
                    ),
                ));
            }
            return Err(BgmError::new(
                BGM_COVER_NOT_FOUND_CODE,
                format!("Bangumi 条目 {} 没有可用封面", subject.id),
            ));
        }
        let mut failures: Vec<String> = Vec::new();
        let mut last_code: &'static str = BGM_COVER_DOWNLOAD_FAILED_CODE;
        for (index, url) in candidates.iter().enumerate() {
            if let Some(cached) = self.cover_cache.get(url) {
                let mut cover = cached.value;
                if index > 0 {
                    cover.note = Some(format!(
                        "已回退到较小尺寸封面（{}）；原因：{}",
                        url,
                        failures.join("；")
                    ));
                }
                return Ok(cover);
            }
            if gate.should_abort() {
                return Err(BgmError::new(
                    BGM_CANCELLED_CODE,
                    gate.abort_message().to_string(),
                ));
            }
            self.cover_limiter.acquire();
            match self.fetch_image(url, size.max_bytes(), gate) {
                Ok(bytes) => {
                    let mut cover = BgmCoverBytes {
                        source_url: url.clone(),
                        bytes,
                        ..Default::default()
                    };
                    let mime = image_mime(&cover.bytes)
                        .ok_or_else(|| {
                            BgmError::new(
                                BGM_COVER_INVALID_IMAGE_CODE,
                                format!("封面响应不是 JPEG/PNG 图片：{url}"),
                            )
                        })?;
                    cover.mime = mime;
                    let dimensions = image_dimensions(&cover.bytes);
                    cover.width = dimensions.map(|(width, _)| width);
                    cover.height = dimensions.map(|(_, height)| height);
                    if index > 0 {
                        cover.note = Some(format!(
                            "已回退到较小尺寸封面（{}）；原因：{}",
                            url,
                            failures.join("；")
                        ));
                    }
                    self.cover_cache.insert(url.clone(), cover.clone());
                    return Ok(cover);
                }
                Err(error) => {
                    last_code = error.code;
                    failures.push(format!("{}: {}", url, error.message));
                }
            }
        }
        Err(BgmError::new(
            last_code,
            format!(
                "Bangumi 条目 {} 封面下载失败（已尝试 {} 个候选 URL）：{}",
                subject.id,
                candidates.len(),
                failures.join("；")
            ),
        ))
    }

    /// 单张图片有界下载（白名单 + 有界重试 + 魔数校验）。
    fn fetch_image(
        &self,
        url: &str,
        max_bytes: usize,
        gate: &HttpGate<'_>,
    ) -> Result<Vec<u8>, BgmError> {
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", "image/jpeg, image/png, image/*;q=0.8"),
        ];
        match get_with_retry_allowed(
            self.transport.as_ref(),
            "BangumiCover",
            url,
            &headers,
            max_bytes,
            gate,
            RetryPolicy::metadata(),
            Some(&BANGUMI_ALLOWLIST),
        ) {
            Ok(response) => {
                if !response.is_success() {
                    return Err(BgmError::new(
                        BGM_COVER_DOWNLOAD_FAILED_CODE,
                        format!("封面下载失败：HTTP {}（{url}）", response.status),
                    ));
                }
                if response.is_html() {
                    return Err(BgmError::new(
                        BGM_COVER_INVALID_IMAGE_CODE,
                        format!("封面响应是 HTML 而不是图片（{url}）"),
                    ));
                }
                if image_mime(&response.body).is_none() {
                    return Err(BgmError::new(
                        BGM_COVER_INVALID_IMAGE_CODE,
                        format!("封面响应不是 JPEG/PNG 图片（{url}）"),
                    ));
                }
                Ok(response.body)
            }
            Err(diagnostics) => {
                let code = if diagnostics.last_error_kind == "response_too_large" {
                    BGM_COVER_TOO_LARGE_CODE
                } else if diagnostics.kind == OnlineFailureKind::RedirectRejected {
                    BGM_COVER_HOST_REJECTED_CODE
                } else {
                    BGM_COVER_DOWNLOAD_FAILED_CODE
                };
                Err(BgmError::from_diagnostics(&diagnostics).with_code(code))
            }
        }
    }

    fn search_outcome(
        &self,
        keyword: String,
        filter: BgmTypeFilter,
        total: u32,
        items: Vec<BgmSubjectDto>,
        from_cache: bool,
        cache_age: Option<Duration>,
        warnings: Vec<String>,
    ) -> BgmSearchOutcome {
        BgmSearchOutcome {
            keyword,
            filter,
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

    fn stale_subject(
        &self,
        id: u32,
        include_tracks: bool,
    ) -> Option<(BgmSubjectDto, Duration)> {
        let exact = format!("subject:{id}:tracks={include_tracks}");
        if let Some(cached) = self.subject_cache.get_ignore_ttl(&exact) {
            return Some((cached.value, cached.age));
        }
        if include_tracks {
            if let Some(cached) = self
                .subject_cache
                .get_ignore_ttl(&format!("subject:{id}:tracks=false"))
            {
                return Some((cached.value, cached.age));
            }
        }
        None
    }

    /// 读取章节列表的过期缓存（网络失败时回退；语法与 `get_ignore_ttl` 一致）。
    fn stale_episodes(
        &self,
        cache_key: &str,
    ) -> Option<((Vec<BgmTrackDto>, u32), Duration)> {
        self.episodes_cache
            .get_ignore_ttl(cache_key)
            .map(|cached| (cached.value, cached.age))
    }

    fn is_stale_eligible(kind: OnlineFailureKind) -> bool {
        matches!(
            kind,
            OnlineFailureKind::NetworkFailure
                | OnlineFailureKind::RateLimited
                | OnlineFailureKind::ServerError
        )
    }
}

impl BgmError {
    /// 替换错误码（错误分类细化时保留 message）。
    fn with_code(mut self, code: &'static str) -> Self {
        self.code = code;
        self
    }
}

impl Default for BgmCoverBytes {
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

/// 过期缓存回退的显式告警（含缓存年龄与失败原因；绝不静默当新鲜结果）。
fn stale_warning(age: Duration, diagnostics: &OnlineDiagnostics) -> String {
    format!(
        "在线请求失败，回退 {:.0} 分钟前的缓存结果（可能过期，仅供个人整理参考）：{}",
        age.as_secs_f64() / 60.0,
        diagnostics.describe()
    )
}

// ----------------------------------------------------------------------
// NFO / sidecar 写盘
// ----------------------------------------------------------------------

/// sidecar 写入目标（文件媒体或目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarTarget {
    /// 输出媒体文件（如 `D:\Rips\Movie.mkv`）：sidecar 写在同目录。
    File {
        /// 媒体文件路径（可能尚不存在，父目录必须存在）。
        media_path: PathBuf,
        /// sidecar 目录（= 媒体文件父目录）。
        dir: PathBuf,
        /// 文件名主干（`Movie`）。
        stem: String,
    },
    /// 目录（如 `D:\Rips\Movie`）：sidecar 写在目录内（用目录名做主干）。
    Directory {
        /// 目标目录（必须已存在）。
        dir: PathBuf,
        /// 主干（= 目录名）。
        stem: String,
    },
}

impl SidecarTarget {
    /// 目标目录。
    pub fn dir(&self) -> &Path {
        match self {
            Self::File { dir, .. } | Self::Directory { dir, .. } => dir,
        }
    }

    /// 文件名主干。
    pub fn stem(&self) -> &str {
        match self {
            Self::File { stem, .. } | Self::Directory { stem, .. } => stem,
        }
    }

    /// Kodi NFO 路径。
    pub fn nfo_path(&self) -> PathBuf {
        self.dir().join(format!("{}.nfo", self.stem()))
    }

    /// `*.bangumi.json` 路径。
    pub fn json_path(&self) -> PathBuf {
        self.dir().join(format!("{}.bangumi.json", self.stem()))
    }

    /// poster 路径（按封面 MIME 选扩展名）。
    pub fn poster_path(&self, mime: &str) -> PathBuf {
        self.dir()
            .join(format!("{}-poster.{}", self.stem(), image_extension(mime)))
    }
}

/// 解析用户传入的输出路径（绝对路径；文件或目录两种模式）。
pub fn resolve_sidecar_target(raw: &str) -> Result<SidecarTarget, BgmError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BgmError::new(
            BGM_INVALID_OUTPUT_PATH_CODE,
            "输出路径为空：需要绝对文件路径（如 D:\\Rips\\Movie.mkv）或已存在的绝对目录",
        ));
    }
    if trimmed.contains('\0') {
        return Err(BgmError::new(
            BGM_INVALID_OUTPUT_PATH_CODE,
            "输出路径包含非法字符（NUL）",
        ));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(BgmError::new(
            BGM_INVALID_OUTPUT_PATH_CODE,
            format!("输出路径必须是绝对路径（收到 {trimmed:?}）"),
        ));
    }
    let trailing_separator = trimmed.ends_with('\\') || trimmed.ends_with('/');
    if trailing_separator {
        if !path.is_dir() {
            return Err(BgmError::new(
                BGM_INVALID_OUTPUT_PATH_CODE,
                format!("输出目录不存在：{}", path.display()),
            ));
        }
        return directory_target(path);
    }
    if path.is_dir() {
        return directory_target(path);
    }
    // 已存在的文件，或「带扩展名但尚未生成」的输出文件（BD/DVD 抓取结果可能尚未创建）。
    let is_file_like = path.is_file()
        || path
            .extension()
            .is_some_and(|extension| !extension.is_empty());
    if !is_file_like {
        return Err(BgmError::new(
            BGM_INVALID_OUTPUT_PATH_CODE,
            format!(
                "无法判断输出路径类型（{}）：请给出媒体文件绝对路径（含扩展名）或已存在的目录",
                path.display()
            ),
        ));
    }
    let parent = path
        .parent()
        .filter(|parent| parent.is_dir())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            BgmError::new(
                BGM_INVALID_OUTPUT_PATH_CODE,
                format!("输出文件所在目录不存在：{}", path.display()),
            )
        })?;
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .ok_or_else(|| {
            BgmError::new(
                BGM_INVALID_OUTPUT_PATH_CODE,
                format!("输出文件名主干为空：{}", path.display()),
            )
        })?;
    Ok(SidecarTarget::File {
        media_path: path,
        dir: parent,
        stem,
    })
}

/// 目录模式（目录必须已存在；主干取目录名）。
fn directory_target(path: PathBuf) -> Result<SidecarTarget, BgmError> {
    let stem = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| {
            BgmError::new(
                BGM_INVALID_OUTPUT_PATH_CODE,
                format!("输出目录名为空：{}", path.display()),
            )
        })?;
    Ok(SidecarTarget::Directory { dir: path, stem })
}

/// sidecar 写入报告（内部用；命令层转 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarWriteReport {
    /// NFO 路径。
    pub nfo_path: PathBuf,
    /// JSON 路径。
    pub json_path: PathBuf,
    /// poster 路径（未写封面为 `None`）。
    pub cover_path: Option<PathBuf>,
    /// 实际写入的文件。
    pub written: Vec<PathBuf>,
    /// 覆盖的已存在文件。
    pub overwritten: Vec<PathBuf>,
    /// 非致命告警。
    pub warnings: Vec<String>,
}

/// 写 BD/DVD sidecar：`<stem>.nfo` + `<stem>.bangumi.json`（+ 可选 poster）。
///
/// - 覆盖同名文件时记录 `overwritten`（不静默）；
/// - 只写 sidecar，**不碰媒体文件**（不重新封装 MKV）；
/// - 写盘失败返回 `BGM_IO_ERROR`（带路径）。
pub fn write_video_sidecar(
    target: &SidecarTarget,
    subject: &BgmSubjectDto,
    cover: Option<&BgmCoverBytes>,
    fetched_at: &str,
) -> Result<SidecarWriteReport, BgmError> {
    let written_at = now_iso8601();
    let nfo_path = target.nfo_path();
    let json_path = target.json_path();
    let mut warnings = Vec::new();
    let mut written = Vec::new();
    let mut overwritten = Vec::new();

    let nfo = build_nfo_xml(subject);
    write_text_file(&nfo_path, &nfo, &mut written, &mut overwritten)?;

    let cover_path = match cover {
        Some(cover) => {
            let poster_path = target.poster_path(cover.mime);
            write_bytes_file(&poster_path, &cover.bytes, &mut written, &mut overwritten)?;
            if let Some(note) = cover.note.as_deref() {
                warnings.push(note.to_owned());
            }
            Some(poster_path)
        }
        None => {
            warnings.push(
                "未写入 poster：封面未请求或下载失败（NFO/JSON 已写入；可稍后重新应用或手动放置封面）"
                    .to_owned(),
            );
            None
        }
    };

    let json = build_sidecar_json(subject, cover, cover_path.as_deref(), fetched_at, &written_at)?;
    write_text_file(&json_path, &json, &mut written, &mut overwritten)?;

    Ok(SidecarWriteReport {
        nfo_path,
        json_path,
        cover_path,
        written,
        overwritten,
        warnings,
    })
}

/// 写文本文件（记录 written/overwritten；父目录由调用方保证存在）。
fn write_text_file(
    path: &Path,
    contents: &str,
    written: &mut Vec<PathBuf>,
    overwritten: &mut Vec<PathBuf>,
) -> Result<(), BgmError> {
    write_bytes_file(path, contents.as_bytes(), written, overwritten)
}

/// 写字节文件（记录 written/overwritten）。
fn write_bytes_file(
    path: &Path,
    contents: &[u8],
    written: &mut Vec<PathBuf>,
    overwritten: &mut Vec<PathBuf>,
) -> Result<(), BgmError> {
    if path.exists() {
        overwritten.push(path.to_path_buf());
    }
    std::fs::write(path, contents).map_err(|error| {
        BgmError::new(
            BGM_IO_ERROR_CODE,
            format!("写入 {} 失败：{error}", path.display()),
        )
    })?;
    written.push(path.to_path_buf());
    Ok(())
}

/// 生成 Kodi 风格 movie NFO（XML 1.0；所有文本做转义/控制字符清洗）。
///
/// 字段映射：title/displayName、originaltitle/name、year/date、premiered/date、
/// plot/summary、runtime（分钟）、rating/score、votes/ratingTotal、
/// uniqueid type=bgm（默认）+ imdb（infobox `imdb_id`）、genre（infobox 类型）、
/// studio（制作/出品/动画制作）、director（导演）、credits（编剧）、
/// actor（主演+配角）、tag（Bangumi 标签前 10）、website（bgm.tv 条目页）。
pub fn build_nfo_xml(subject: &BgmSubjectDto) -> String {
    let mut xml = String::with_capacity(1024);
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n");
    xml.push_str("<movie>\n");
    push_xml_element(&mut xml, "title", &subject.display_name);
    push_xml_element(&mut xml, "originaltitle", &subject.name);
    if let Some(year) = subject.year {
        push_xml_element(&mut xml, "year", &year.to_string());
    }
    if let Some(date) = subject.date.as_deref() {
        push_xml_element(&mut xml, "premiered", date);
    }
    if let Some(summary) = subject.summary.as_deref() {
        push_xml_element(&mut xml, "plot", summary);
        push_xml_element(&mut xml, "outline", summary);
    }
    if let Some(runtime) = subject.runtime_minutes {
        push_xml_element(&mut xml, "runtime", &runtime.to_string());
    }
    if let Some(score) = subject.score {
        push_xml_element(&mut xml, "rating", &format!("{score:.1}"));
    }
    if let Some(votes) = subject.rating_total {
        push_xml_element(&mut xml, "votes", &votes.to_string());
    }
    if let Some(rank) = subject.rank {
        push_xml_element(&mut xml, "top250", &rank.to_string());
    }
    xml.push_str(&format!(
        "  <uniqueid type=\"bgm\" default=\"true\">{}</uniqueid>\n",
        subject.id
    ));
    if let Some(imdb) = subject
        .infobox_value("imdb_id")
        .map(str::trim)
        .filter(|value| value.starts_with("tt"))
    {
        push_xml_element_with_attr(&mut xml, "uniqueid", &[("type", "imdb")], imdb);
    }
    for genre in &subject.genres {
        push_xml_element(&mut xml, "genre", genre);
    }
    for studio in &subject.studios {
        push_xml_element(&mut xml, "studio", studio);
    }
    for director in &subject.directors {
        push_xml_element(&mut xml, "director", director);
    }
    for writer in &subject.writers {
        push_xml_element(&mut xml, "credits", writer);
    }
    for (index, actor) in subject.actors.iter().enumerate() {
        xml.push_str("  <actor>\n");
        push_xml_element_indented(&mut xml, "name", actor);
        push_xml_element_indented(&mut xml, "role", if index == 0 { "主演" } else { "演员" });
        push_xml_element_indented(&mut xml, "order", &index.to_string());
        xml.push_str("  </actor>\n");
    }
    for tag in subject.tags.iter().take(10) {
        push_xml_element(&mut xml, "tag", &tag.name);
    }
    push_xml_element(&mut xml, "website", &subject.subject_url);
    if let Some(platform) = subject.platform.as_deref() {
        push_xml_element(&mut xml, "source", platform);
    }
    xml.push_str("</movie>\n");
    xml
}

/// 生成 `.bangumi.json`（来源/归属/fetchedAt/完整 subject + 封面信息）。
pub fn build_sidecar_json(
    subject: &BgmSubjectDto,
    cover: Option<&BgmCoverBytes>,
    cover_path: Option<&Path>,
    fetched_at: &str,
    written_at: &str,
) -> Result<String, BgmError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct SidecarCover<'a> {
        url: &'a str,
        file: Option<String>,
        bytes: u64,
        mime: &'a str,
        width: Option<u32>,
        height: Option<u32>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Sidecar<'a> {
        schema: u32,
        source: &'a str,
        source_label: &'a str,
        attribution: &'a str,
        terms: &'a str,
        subject_url: &'a str,
        fetched_at: &'a str,
        written_at: &'a str,
        subject: &'a BgmSubjectDto,
        cover: Option<SidecarCover<'a>>,
    }
    let sidecar = Sidecar {
        schema: 1,
        source: BGM_SOURCE,
        source_label: BGM_SOURCE_LABEL,
        attribution: BGM_ATTRIBUTION,
        terms: BGM_TERMS_NOTE,
        subject_url: &subject.subject_url,
        fetched_at,
        written_at,
        subject,
        cover: cover.map(|cover| SidecarCover {
            url: &cover.source_url,
            file: cover_path
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned()),
            bytes: cover.bytes.len() as u64,
            mime: cover.mime,
            width: cover.width,
            height: cover.height,
        }),
    };
    serde_json::to_string_pretty(&sidecar)
        .map_err(|error| BgmError::new(BGM_IO_ERROR_CODE, format!("sidecar JSON 序列化失败：{error}")))
}

// ----------------------------------------------------------------------
// XML 小工具
// ----------------------------------------------------------------------

/// XML 文本转义 + 非法控制字符清洗（XML 1.0 不允许 0x00–0x08 等）。
fn sanitize_xml_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{0}'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{E}'..='\u{1F}' => output.push(' '),
            _ => output.push(ch),
        }
    }
    output
}

/// XML 文本转义（& < > " '）。
pub fn xml_escape(text: &str) -> String {
    let text = sanitize_xml_text(text);
    let mut output = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            _ => output.push(ch),
        }
    }
    output
}

fn push_xml_element(xml: &mut String, tag: &str, text: &str) {
    xml.push_str(&format!(
        "  <{tag}>{}</{tag}>\n",
        xml_escape(text.trim())
    ));
}

fn push_xml_element_indented(xml: &mut String, tag: &str, text: &str) {
    xml.push_str(&format!(
        "    <{tag}>{}</{tag}>\n",
        xml_escape(text.trim())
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
        attributes_xml.push_str(&format!(" {name}=\"{}\"", xml_escape(value)));
    }
    xml.push_str(&format!(
        "  <{tag}{attributes_xml}>{}</{tag}>\n",
        xml_escape(text.trim())
    ));
}

// ----------------------------------------------------------------------
// 命令层复用的辅助
// ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::{HttpResponse, MockTransport};
    use std::sync::Arc;

    // ── fixtures（合成数据，非真实 API 响应；不联网）────────────────────────

    const SEARCH_JSON: &str = r#"{
        "data": [{
            "id": 400602,
            "type": 2,
            "name": "葬送のフリーレン",
            "name_cn": "葬送的芙莉莲",
            "summary": "勇者一行 &amp; 精灵 <魔法> 的故事",
            "date": "2023-09-29",
            "platform": "TV",
            "images": {
                "large": "http://lain.bgm.tv/pic/cover/l/frieren.jpg",
                "common": "https://lain.bgm.tv/r/400/pic/cover/l/frieren.jpg",
                "small": "https://lain.bgm.tv/r/200/pic/cover/l/frieren.jpg"
            },
            "rating": {"rank": 43, "total": 19099, "score": 8.5},
            "tags": [{"name": "奇幻", "count": 1125}, {"name": "动画", "count": 800}],
            "eps": 28,
            "total_episodes": 28,
            "nsfw": false,
            "infobox": [
                {"key": "导演", "value": "斎藤圭一郎"},
                {"key": "类型", "value": "奇幻、冒险"},
                {"key": "片长", "value": "24分钟"},
                {"key": "imdb_id", "value": "tt1234567"},
                {"key": "别名", "value": [{"v": "Frieren"}, {"k": "英文名", "v": "Frieren: Beyond Journey's End"}]}
            ]
        }],
        "total": 5,
        "limit": 20,
        "offset": 0
    }"#;

    const SUBJECT_MUSIC_JSON: &str = r#"{
        "id": 9365,
        "type": 3,
        "name": "K-ON!! ORIGINAL SOUND TRACK Vol.2",
        "name_cn": "",
        "summary": "サウンドトラック第2弾 &amp; 剧中歌",
        "date": "2010-10-06",
        "platform": "",
        "images": {
            "large": "https://lain.bgm.tv/pic/cover/l/9365.jpg",
            "common": "https://lain.bgm.tv/r/400/pic/cover/l/9365.jpg"
        },
        "rating": {"rank": 3040, "total": 96, "score": 7.6},
        "tags": ["OST", {"name": "轻音", "count": 10, "total_count": 20}],
        "eps": 0,
        "total_episodes": 2,
        "nsfw": false,
        "infobox": [
            {"key": "艺术家", "value": "ゆいあず"},
            {"key": "发售日期", "value": "2010-10-06"},
            {"key": "发行方", "value": "ポニーキャニオン"},
            {"key": "番号", "value": "PCCG-1064"},
            {"key": "碟片数量", "value": "1"}
        ]
    }"#;

    const EPISODES_JSON: &str = r#"{
        "data": [
            {"id": 2, "type": 0, "name": "Second &amp; Track", "name_cn": "第二曲", "sort": 2.0, "ep": 2.0, "disc": 1, "duration_seconds": 240},
            {"id": 1, "type": 0, "name": "First Track", "name_cn": "", "sort": 1.0, "ep": 1.0, "disc": 1, "duration_seconds": 180},
            {"id": 3, "type": 1, "name": "SP", "sort": 3.0, "ep": 3.0, "disc": 1}
        ],
        "total": 3
    }"#;

    const ANIME_EPISODES_JSON: &str = r#"{
        "data": [
            {"id": 9001, "type": 0, "name": "第一話「旅立ち」", "name_cn": "第一话 启程", "sort": 1.0, "ep": 1.0},
            {"id": 9002, "type": 0, "name": "第二話「約束」", "name_cn": "第二话 约定", "sort": 2.0, "ep": 2.0}
        ],
        "total": 2
    }"#;

    /// 构造分页章节 JSON（长番多页测试用）。
    fn anime_episodes_page_json(start: u32, count: u32, total: u32) -> String {
        let data: Vec<Value> = (start..start + count)
            .map(|number| {
                serde_json::json!({
                    "id": 10_000 + number,
                    "type": 0,
                    "name": format!("第{number}話"),
                    "name_cn": format!("第{number}话"),
                    "sort": number,
                    "ep": number
                })
            })
            .collect();
        serde_json::json!({ "data": data, "total": total }).to_string()
    }

    const VIDEO_SUBJECT_JSON: &str = r#"{
        "id": 351322,
        "type": 6,
        "name": "Dune",
        "name_cn": "沙丘",
        "summary": "A & B <x>",
        "date": "2021-10-22",
        "platform": "电影",
        "images": {"large": "https://lain.bgm.tv/pic/cover/l/dune.jpg"},
        "rating": {"rank": 1923, "total": 18888, "score": 7.1},
        "tags": [{"name": "科幻", "count": 100}],
        "eps": 1,
        "total_episodes": 1,
        "nsfw": false,
        "infobox": [
            {"key": "上映日", "value": "2021年10月22日"},
            {"key": "片长", "value": "155分钟"},
            {"key": "类型", "value": "剧情、科幻、动作"},
            {"key": "imdb_id", "value": "tt1160419"},
            {"key": "导演", "value": "Denis Villeneuve"},
            {"key": "编剧", "value": "Jon Spaihts、Denis Villeneuve"},
            {"key": "主演", "value": "Timothée Chalamet、Rebecca Ferguson"},
            {"key": "制作", "value": "Legendary Pictures、Villeneuve Films"}
        ]
    }"#;

    fn mock_client(
        mock: &Arc<MockTransport>,
        clock: Arc<TestClock>,
        search_ttl: Duration,
        subject_ttl: Duration,
    ) -> BangumiClient {
        BangumiClient::with_parts(
            mock.clone(),
            BGM_USER_AGENT,
            search_ttl,
            subject_ttl,
            clock,
            BGM_MIN_INTERVAL,
            BGM_COVER_MIN_INTERVAL,
        )
    }

    fn default_client(mock: &Arc<MockTransport>) -> BangumiClient {
        mock_client(
            mock,
            TestClock::new(),
            BGM_SEARCH_CACHE_TTL,
            BGM_SUBJECT_CACHE_TTL,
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

    fn cover_subject(large: &str) -> BgmSubjectDto {
        BgmSubjectDto {
            id: 1,
            subject_type: 6,
            type_label: "三次元".to_owned(),
            name: "Cover".to_owned(),
            display_name: "Cover".to_owned(),
            subject_url: subject_page_url(1),
            images: BgmImagesDto {
                large: Some(large.to_owned()),
                small: Some(large.to_owned()),
                ..Default::default()
            },
            cover_url: Some(large.to_owned()),
            ..Default::default()
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "blushift-bgm-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录");
        path
    }

    // ── 解析 ──────────────────────────────────────────────────────────────

    #[test]
    fn parse_search_response_supports_data_rating_and_infobox() {
        let page = parse_search_response(SEARCH_JSON.as_bytes()).expect("解析搜索结果");
        assert_eq!(page.total, 5);
        assert_eq!(page.items.len(), 1);
        let subject = &page.items[0];
        assert_eq!(subject.id, 400602);
        assert_eq!(subject.subject_type, 2);
        assert_eq!(subject.type_label, "动画");
        assert_eq!(subject.display_name, "葬送的芙莉莲");
        assert_eq!(subject.name_cn.as_deref(), Some("葬送的芙莉莲"));
        assert_eq!(subject.date.as_deref(), Some("2023-09-29"));
        assert_eq!(subject.year, Some(2023));
        assert_eq!(subject.score, Some(8.5));
        assert_eq!(subject.rank, Some(43));
        assert_eq!(subject.rating_total, Some(19099));
        // `http://lain.bgm.tv` 必须升级为 https（白名单只接受 HTTPS）。
        assert_eq!(
            subject.images.large.as_deref(),
            Some("https://lain.bgm.tv/pic/cover/l/frieren.jpg")
        );
        assert_eq!(
            subject.cover_url.as_deref(),
            Some("https://lain.bgm.tv/pic/cover/l/frieren.jpg")
        );
        assert!(subject.summary.as_deref().unwrap().contains("& 精灵 <魔法>"));
        assert_eq!(subject.tags.len(), 2);
        assert!(subject
            .infobox
            .iter()
            .any(|entry| entry.key == "别名/英文名" && entry.value == "Frieren: Beyond Journey's End"));
        assert_eq!(subject.directors, vec!["斎藤圭一郎"]);
        assert_eq!(subject.genres, vec!["奇幻", "冒险"]);
        assert_eq!(subject.runtime_minutes, Some(24));
        assert_eq!(subject.subject_url, "https://bgm.tv/subject/400602");
    }

    #[test]
    fn parse_search_response_supports_results_field_and_flat_score_rank() {
        let json = r#"{
            "results": [
                {"id": 8, "type": 2, "name": "Code Geass", "name_cn": "",
                 "score": 7.1, "rank": 84, "tags": ["TV", {"name": "机战", "count": 3}]}
            ],
            "total": 1
        }"#;
        let page = parse_search_response(json.as_bytes()).expect("兼容 results 字段");
        assert_eq!(page.total, 1);
        let subject = &page.items[0];
        assert_eq!(subject.score, Some(7.1));
        assert_eq!(subject.rank, Some(84));
        assert_eq!(subject.name_cn, None);
        assert_eq!(subject.display_name, "Code Geass");
        assert_eq!(subject.tags.len(), 2);
        assert_eq!(subject.tags[0].name, "TV");
    }

    #[test]
    fn parse_subject_response_derives_music_fields() {
        let subject = parse_subject_response(SUBJECT_MUSIC_JSON.as_bytes()).expect("解析音乐条目");
        assert_eq!(subject.subject_type, 3);
        assert_eq!(subject.type_label, "音乐");
        assert_eq!(subject.name_cn, None);
        assert_eq!(subject.display_name, "K-ON!! ORIGINAL SOUND TRACK Vol.2");
        assert_eq!(subject.artist.as_deref(), Some("ゆいあず"));
        assert_eq!(subject.label.as_deref(), Some("ポニーキャニオン"));
        assert_eq!(subject.catalog_number.as_deref(), Some("PCCG-1064"));
        assert_eq!(subject.total_episodes, Some(2));
        assert_eq!(subject.eps, None);
        assert_eq!(subject.tags.len(), 2);
        assert!(subject.summary.as_deref().unwrap().contains("& 剧中歌"));
    }

    #[test]
    fn parse_episodes_page_keeps_main_tracks_sorted_and_duration() {
        let (tracks, total) = parse_episodes_page(EPISODES_JSON.as_bytes()).expect("解析章节");
        assert_eq!(total, 3);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].number, 1);
        assert_eq!(tracks[0].disc, Some(1));
        assert_eq!(tracks[0].title, "First Track");
        assert_eq!(tracks[0].duration_seconds, Some(180));
        assert_eq!(tracks[1].number, 2);
        assert_eq!(tracks[1].title, "Second & Track");
        assert_eq!(tracks[1].title_cn.as_deref(), Some("第二曲"));
        // 兼容入口。
        let tracks2 = parse_episodes_response(EPISODES_JSON.as_bytes()).expect("兼容入口");
        assert_eq!(tracks2.len(), 2);
    }

    #[test]
    fn type_filter_parse_and_subject_types() {
        assert_eq!(BgmTypeFilter::parse("all"), Some(BgmTypeFilter::All));
        assert_eq!(BgmTypeFilter::parse("Anime"), Some(BgmTypeFilter::Anime));
        assert_eq!(BgmTypeFilter::parse("movie"), Some(BgmTypeFilter::Movie));
        assert_eq!(BgmTypeFilter::parse("3"), Some(BgmTypeFilter::Music));
        assert_eq!(BgmTypeFilter::parse(""), Some(BgmTypeFilter::All));
        assert_eq!(BgmTypeFilter::parse("books"), None);
        assert_eq!(BgmTypeFilter::All.subject_types(), &[] as &[u8]);
        assert_eq!(BgmTypeFilter::Anime.subject_types(), &[2]);
        assert_eq!(BgmTypeFilter::Movie.subject_types(), &[6]);
        assert_eq!(BgmTypeFilter::Music.subject_types(), &[3]);
        assert_eq!(BgmTypeFilter::Music.label_zh(), "音乐");
    }

    #[test]
    fn search_request_body_includes_keyword_type_and_nsfw_filter() {
        let all: Value = serde_json::from_str(&search_request_body(" 沙丘 ", BgmTypeFilter::All))
            .expect("JSON");
        assert_eq!(all["keyword"], " 沙丘 ");
        assert_eq!(all["sort"], "match");
        assert_eq!(all["filter"]["nsfw"], false);
        assert!(all["filter"].get("type").is_none());
        let anime: Value =
            serde_json::from_str(&search_request_body("frieren", BgmTypeFilter::Anime)).expect("JSON");
        assert_eq!(anime["filter"]["type"], serde_json::json!([2]));
    }

    #[test]
    fn html_unescape_and_xml_escape_helpers() {
        assert_eq!(html_unescape("a &amp; b &lt;c&gt; &quot;d&quot;"), "a & b <c> \"d\"");
        assert_eq!(html_unescape("&#65;&#x42;"), "AB");
        assert_eq!(html_unescape("unknown &bogus; entity"), "unknown &bogus; entity");
        assert_eq!(xml_escape("A & B <x> \"y\" 'z'"), "A &amp; B &lt;x&gt; &quot;y&quot; &apos;z&apos;");
        assert_eq!(normalize_cover_url("http://lain.bgm.tv/a.jpg"), Some("https://lain.bgm.tv/a.jpg".to_owned()));
        assert_eq!(normalize_cover_url("https://evil.test/a.jpg"), None);
        assert_eq!(normalize_cover_url("http://evil.test/a.jpg"), None);
        assert_eq!(normalize_cover_url("ftp://lain.bgm.tv/a.jpg"), None);
    }

    // ── 客户端：搜索/重试/缓存/降级 ─────────────────────────────────────────

    #[test]
    fn search_posts_json_with_explicit_user_agent_and_parses() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        let client = default_client(&mock);
        let outcome = client
            .search_with("葬送的芙莉莲", BgmTypeFilter::Anime, &HttpGate::never())
            .expect("搜索成功");
        assert_eq!(outcome.total, 5);
        assert_eq!(outcome.items.len(), 1);
        assert!(!outcome.from_cache);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert!(requests[0].url.starts_with("https://api.bgm.tv/v0/search/subjects?limit=20"));
        assert_eq!(requests[0].headers[0], ("User-Agent".to_owned(), BGM_USER_AGENT.to_owned()));
        assert!(requests[0]
            .headers
            .iter()
            .any(|(name, value)| name == "Content-Type" && value == "application/json"));
        let body: Value = serde_json::from_slice(requests[0].body.as_ref().expect("POST body"))
            .expect("请求体 JSON");
        assert_eq!(body["keyword"], "葬送的芙莉莲");
        assert_eq!(body["filter"]["type"], serde_json::json!([2]));
        assert_eq!(body["filter"]["nsfw"], false);
        assert_eq!(client.user_agent(), BGM_USER_AGENT);
        assert_eq!(client.min_interval(), BGM_MIN_INTERVAL);
    }

    #[test]
    fn search_second_call_uses_cache_without_new_request() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        let client = default_client(&mock);
        let gate = HttpGate::never();
        let first = client
            .search_with("葬送的芙莉莲", BgmTypeFilter::All, &gate)
            .expect("第一次搜索");
        assert!(!first.from_cache);
        let second = client
            .search_with(" 葬送的芙莉莲 ", BgmTypeFilter::All, &gate)
            .expect("第二次搜索");
        assert!(second.from_cache);
        assert_eq!(second.cache_age, Some(Duration::ZERO));
        assert_eq!(mock.request_count(), 1);
        client.clear_cache();
        let _ = client.search_with("葬送的芙莉莲", BgmTypeFilter::All, &gate);
    }

    #[test]
    fn search_empty_result_is_not_an_error_but_warns() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(r#"{"data": [], "total": 0}"#);
        let client = default_client(&mock);
        let outcome = client
            .search_with("不存在", BgmTypeFilter::Music, &HttpGate::never())
            .expect("空结果不是错误");
        assert_eq!(outcome.total, 0);
        assert!(outcome.items.is_empty());
        assert!(outcome.warnings.iter().any(|warning| warning.contains("未找到匹配条目")));
    }

    #[test]
    fn search_429_retries_then_succeeds() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(429);
        mock.push_json(SEARCH_JSON);
        let client = default_client(&mock);
        let outcome = client
            .search_with("frieren", BgmTypeFilter::All, &HttpGate::never())
            .expect("429 后重试成功");
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn search_retries_exhausted_maps_network_failure_with_attempts() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(503);
        mock.push_status(503);
        mock.push_status(503);
        let client = default_client(&mock);
        let error = client
            .search_with("frieren", BgmTypeFilter::All, &HttpGate::never())
            .expect_err("5xx 重试耗尽");
        assert_eq!(error.code, BGM_NETWORK_FAILURE_CODE);
        assert!(error.retryable);
        assert!(error.message.contains("attempts=3"), "{}", error.message);
        assert_eq!(mock.request_count(), 3);
    }

    #[test]
    fn search_stale_cache_falls_back_on_network_failure() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = mock_client(
            &mock,
            clock.clone(),
            Duration::from_secs(60),
            Duration::from_secs(60),
        );
        mock.push_json(SEARCH_JSON);
        let gate = HttpGate::never();
        let _ = client
            .search_with("frieren", BgmTypeFilter::All, &gate)
            .expect("首次搜索");
        clock.advance(Duration::from_secs(120));
        mock.push_error("断网");
        let outcome = client
            .search_with("frieren", BgmTypeFilter::All, &gate)
            .expect("网络失败回退过期缓存");
        assert!(outcome.from_cache);
        assert!(outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("回退") && warning.contains("可能过期")));
    }

    #[test]
    fn search_redirect_to_non_allowlisted_host_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            HttpResponse::new(200, Some("application/json"), SEARCH_JSON.as_bytes().to_vec())
                .with_final_url("https://evil.test/search"),
        );
        let client = default_client(&mock);
        let error = client
            .search_with("frieren", BgmTypeFilter::All, &HttpGate::never())
            .expect_err("跨域重定向必须拒绝");
        assert_eq!(error.code, BGM_REDIRECT_REJECTED_CODE);
        assert!(!error.retryable);
    }

    #[test]
    fn search_oversized_json_is_rejected_with_stable_code() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            HttpResponse::new(200, Some("application/json"), SEARCH_JSON.as_bytes().to_vec())
                .with_declared_content_length(Some(2 * 1024 * 1024)),
        );
        let client = default_client(&mock);
        let error = client
            .search_with("frieren", BgmTypeFilter::All, &HttpGate::never())
            .expect_err("JSON 超限必须拒绝");
        assert_eq!(error.code, BGM_RESPONSE_TOO_LARGE_CODE);
    }

    #[test]
    fn search_rejects_empty_keyword_without_request() {
        let mock = Arc::new(MockTransport::new());
        let client = default_client(&mock);
        let error = client
            .search_with("   ", BgmTypeFilter::All, &HttpGate::never())
            .expect_err("空关键词");
        assert_eq!(error.code, BGM_INVALID_KEYWORD_CODE);
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn api_requests_are_serialized_at_least_one_second_apart() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = mock_client(
            &mock,
            clock.clone(),
            BGM_SEARCH_CACHE_TTL,
            BGM_SUBJECT_CACHE_TTL,
        );
        mock.push_json(SEARCH_JSON);
        mock.push_json(SEARCH_JSON);
        let gate = HttpGate::never();
        let _ = client.search_with("a", BgmTypeFilter::All, &gate);
        let _ = client.search_with("b", BgmTypeFilter::All, &gate);
        assert!(clock.total_slept() >= BGM_MIN_INTERVAL, "{:?}", clock.sleeps());
    }

    // ── 客户端：条目/曲目/封面 ──────────────────────────────────────────────

    #[test]
    fn subject_music_fetches_episodes_into_tracklist() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SUBJECT_MUSIC_JSON);
        mock.push_json(EPISODES_JSON);
        let client = default_client(&mock);
        let outcome = client
            .subject_with(9365, true, &HttpGate::never())
            .expect("音乐条目详情");
        assert_eq!(outcome.subject.tracks.len(), 2);
        assert_eq!(outcome.subject.tracks[0].title, "First Track");
        // `/v0/episodes` 的 total 含 SP（3 条），曲目表只保留 type=0（2 条）→ 必须显式提示不完整。
        assert!(outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("曲目列表可能不完整")));
        assert_eq!(mock.request_count(), 2);
        let urls = mock.request_urls();
        assert!(urls[0].ends_with("/v0/subjects/9365"));
        assert!(urls[1].contains("/v0/episodes?subject_id=9365"));
        // 缓存命中不重复请求。
        let cached = client
            .subject_with(9365, true, &HttpGate::never())
            .expect("缓存详情");
        assert!(cached.from_cache);
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn subject_episode_failure_degrades_to_warning() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SUBJECT_MUSIC_JSON);
        mock.push_error("章节接口断网");
        let client = default_client(&mock);
        let outcome = client
            .subject_with(9365, true, &HttpGate::never())
            .expect("曲目失败不阻断详情");
        assert!(outcome.subject.tracks.is_empty());
        assert!(outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("曲目列表获取失败")));
    }

    #[test]
    fn subject_404_maps_to_not_in_database() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let client = default_client(&mock);
        let error = client
            .subject_with(42, true, &HttpGate::never())
            .expect_err("404");
        assert_eq!(error.code, BGM_NOT_IN_DATABASE_CODE);
    }

    #[test]
    fn subject_rejects_invalid_id_without_request() {
        let mock = Arc::new(MockTransport::new());
        let client = default_client(&mock);
        let error = client
            .subject_with(0, true, &HttpGate::never())
            .expect_err("非法 id");
        assert_eq!(error.code, BGM_INVALID_SUBJECT_ID_CODE);
        assert_eq!(mock.request_count(), 0);
    }

    // ── 客户端：动画本篇章节（bgm_episodes） ──────────────────────────────

    #[test]
    fn episodes_single_page_returns_japanese_and_chinese_titles() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(ANIME_EPISODES_JSON);
        let client = default_client(&mock);
        let report = client
            .episodes_with(400602, false, &HttpGate::never())
            .expect("动画章节列表");
        assert_eq!(report.subject_id, 400602);
        assert_eq!(report.total, 2);
        assert_eq!(report.episodes.len(), 2);
        assert!(!report.from_cache);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.source, BGM_SOURCE);
        assert_eq!(report.attribution, BGM_ATTRIBUTION);
        assert_eq!(report.episodes[0].number, 1);
        assert_eq!(report.episodes[0].title, "第一話「旅立ち」");
        assert_eq!(report.episodes[0].title_cn.as_deref(), Some("第一话 启程"));
        assert_eq!(report.episodes[1].number, 2);
        assert_eq!(report.episodes[1].title, "第二話「約束」");
        // 请求必须是 `/v0/episodes?subject_id=…&type=0&limit=100&offset=0`（只要本篇）。
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].url,
            "https://api.bgm.tv/v0/episodes?subject_id=400602&type=0&limit=100&offset=0"
        );
        assert_eq!(
            requests[0].headers[0],
            ("User-Agent".to_owned(), BGM_USER_AGENT.to_owned())
        );
    }

    #[test]
    fn episodes_respect_season_numbering_without_rounding_recaps() {
        let (tracks, _) = parse_listing(br#"{"total":4,"data":[
            {"type":0,"ep":5,"sort":17,"name":"episode five"},
            {"type":0,"ep":0,"sort":6,"name":"episode six"},
            {"type":0,"ep":5.5,"sort":6,"name":"recap"},
            {"type":1,"ep":5,"name":"SP"}
        ]}"#, Listing::Episodes).unwrap();
        assert_eq!(tracks.iter().map(|item| item.number).collect::<Vec<_>>(), [0, 5, 6]);
    }

    #[test]
    fn specials_are_requested_and_cached_separately() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(ANIME_EPISODES_JSON);
        mock.push_json(r#"{"total":1,"data":[
            {"type":0,"ep":1,"name":"regular"},
            {"type":1,"ep":0,"sort":1,"name":"OVA"},
            {"type":2,"ep":1,"name":"OP"}
        ]}"#);
        let client = default_client(&mock);
        let gate = HttpGate::never();
        assert_eq!(client.episodes_with(400602, false, &gate).unwrap().episodes.len(), 2);
        let specials = client.episodes_with(400602, true, &gate).unwrap();
        assert_eq!(specials.episodes.len(), 1);
        assert_eq!(specials.episodes[0].number, 1);
        assert_eq!(specials.episodes[0].title, "OVA");
        assert!(mock.requests()[1].url.contains("&type=1&"));
        assert!(client.episodes_with(400602, true, &gate).unwrap().from_cache);
        assert!(client.episodes_with(400602, false, &gate).unwrap().from_cache);
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn episodes_rejects_invalid_subject_id_without_request() {
        let mock = Arc::new(MockTransport::new());
        let client = default_client(&mock);
        let error = client
            .episodes_with(0, false, &HttpGate::never())
            .expect_err("非法条目 id");
        assert_eq!(error.code, BGM_INVALID_SUBJECT_ID_CODE);
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn episodes_second_call_uses_cache_without_new_request() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(ANIME_EPISODES_JSON);
        let client = default_client(&mock);
        let gate = HttpGate::never();
        let first = client
            .episodes_with(400602, false, &gate)
            .expect("第一次章节请求");
        assert!(!first.from_cache);
        assert_eq!(mock.request_count(), 1);
        let second = client.episodes_with(400602, false, &gate).expect("缓存章节");
        assert!(second.from_cache);
        assert_eq!(second.episodes, first.episodes);
        assert_eq!(second.total, first.total);
        assert!(second.warnings.is_empty());
        assert_eq!(mock.request_count(), 1, "缓存命中不重复请求");
        client.clear_cache();
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn episodes_fetches_second_page_for_long_series_and_reports_partial() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(&anime_episodes_page_json(1, 100, 250));
        mock.push_json(&anime_episodes_page_json(101, 100, 250));
        let client = default_client(&mock);
        let report = client
            .episodes_with(400602, false, &HttpGate::never())
            .expect("长番两页章节");
        assert_eq!(mock.request_count(), 2, "最多 2 页，不能无限翻页");
        assert_eq!(report.total, 250);
        assert_eq!(report.episodes.len(), 200);
        assert_eq!(report.episodes[0].number, 1);
        assert_eq!(report.episodes[199].number, 200);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("可能不完整") && warning.contains("200/250")),
            "{:?}",
            report.warnings
        );
        let urls = mock.request_urls();
        assert!(urls[0].contains("/v0/episodes?subject_id=400602&type=0&limit=100&offset=0"));
        assert!(urls[1].contains("/v0/episodes?subject_id=400602&type=0&limit=100&offset=100"));
    }

    #[test]
    fn episodes_dedupes_by_episode_id_and_sorts_by_disc_number() {
        let json = r#"{
            "data": [
                {"id": 12, "type": 0, "name": "第三话", "sort": 3.0, "ep": 3.0},
                {"id": 10, "type": 0, "name": "第一话", "sort": 1.0, "ep": 1.0},
                {"id": 12, "type": 0, "name": "第三话（重复）", "sort": 3.0, "ep": 3.0},
                {"id": 11, "type": 0, "name": "第二话", "sort": 2.0, "ep": 2.0}
            ],
            "total": 4
        }"#;
        let mock = Arc::new(MockTransport::new());
        mock.push_json(json);
        let client = default_client(&mock);
        let report = client
            .episodes_with(400602, false, &HttpGate::never())
            .expect("去重章节");
        assert_eq!(report.episodes.len(), 3, "同一 episode_id 只保留首条");
        assert_eq!(
            report
                .episodes
                .iter()
                .map(|track| track.number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(report.episodes[2].title, "第三话");
    }

    #[test]
    fn cover_thumb_fetches_small_image_and_builds_data_url() {
        let mock = Arc::new(MockTransport::new());
        let png = png_bytes(200, 300);
        mock.push_response(HttpResponse::new(200, Some("image/png"), png.clone()));
        let client = default_client(&mock);
        let subject = cover_subject("https://lain.bgm.tv/r/200/pic/cover/l/1.jpg");
        let cover = client
            .fetch_cover_with(&subject, BgmCoverSize::Thumb, &HttpGate::never())
            .expect("封面下载");
        assert_eq!(cover.mime, "image/png");
        assert_eq!(cover.width, Some(200));
        assert_eq!(cover.height, Some(300));
        assert_eq!(cover.bytes, png);
        assert_eq!(cover.source_url, "https://lain.bgm.tv/r/200/pic/cover/l/1.jpg");
        assert_eq!(mock.request_count(), 1);
        assert!(mock.requests()[0].headers[0].0 == "User-Agent");
        let data_url = cover_data_url(cover.mime, &cover.bytes, BGM_THUMB_MAX_BYTES).expect("dataUrl");
        assert!(data_url.starts_with("data:image/png;base64,"));
        assert!(cover_data_url(cover.mime, &cover.bytes, 4).is_none());
        // 同一 URL 第二次命中进程内缓存（不重复下载）。
        let _ = client
            .fetch_cover_with(&subject, BgmCoverSize::Thumb, &HttpGate::never())
            .expect("缓存封面");
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn cover_rejects_non_allowlisted_host() {
        let mock = Arc::new(MockTransport::new());
        let client = default_client(&mock);
        let subject = cover_subject("https://evil.test/cover.jpg");
        let error = client
            .fetch_cover_with(&subject, BgmCoverSize::Thumb, &HttpGate::never())
            .expect_err("白名单外封面必须拒绝");
        assert_eq!(error.code, BGM_COVER_HOST_REJECTED_CODE);
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn cover_rejects_html_response() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            200,
            Some("text/html"),
            b"<!doctype html><html>oops</html>".to_vec(),
        ));
        let client = default_client(&mock);
        let subject = cover_subject("https://lain.bgm.tv/cover.jpg");
        let error = client
            .fetch_cover_with(&subject, BgmCoverSize::Thumb, &HttpGate::never())
            .expect_err("HTML 不是封面");
        assert_eq!(error.code, BGM_COVER_INVALID_IMAGE_CODE);
    }

    #[test]
    fn cover_over_size_limit_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            HttpResponse::new(
                200,
                Some("image/png"),
                png_bytes(10, 10),
            )
            .with_declared_content_length(Some(BGM_THUMB_MAX_BYTES as u64 + 1)),
        );
        let client = default_client(&mock);
        let subject = cover_subject("https://lain.bgm.tv/cover.jpg");
        let error = client
            .fetch_cover_with(&subject, BgmCoverSize::Thumb, &HttpGate::never())
            .expect_err("超限封面必须拒绝");
        assert_eq!(error.code, BGM_COVER_TOO_LARGE_CODE);
    }

    #[test]
    fn cover_large_falls_back_to_common() {
        let mock = Arc::new(MockTransport::new());
        // 第一张（large）声明超大 → 拒绝；第二张（common）正常。
        mock.push_response(
            HttpResponse::new(200, Some("image/png"), png_bytes(1, 1))
                .with_declared_content_length(Some(BGM_PREVIEW_MAX_BYTES as u64 + 1)),
        );
        mock.push_response(HttpResponse::new(
            200,
            Some("image/png"),
            png_bytes(400, 600),
        ));
        let client = default_client(&mock);
        let mut subject = cover_subject("https://lain.bgm.tv/pic/large.jpg");
        subject.images.common = Some("https://lain.bgm.tv/r/400/common.jpg".to_owned());
        let cover = client
            .fetch_cover_with(&subject, BgmCoverSize::Preview, &HttpGate::never())
            .expect("回退 common 成功");
        assert_eq!(cover.source_url, "https://lain.bgm.tv/r/400/common.jpg");
        assert!(cover.note.is_some());
        assert_eq!(cover.width, Some(400));
    }

    // ── sidecar：NFO/JSON/poster ───────────────────────────────────────────

    #[test]
    fn build_nfo_xml_escapes_and_maps_kodi_fields() {
        let subject = parse_subject_response(VIDEO_SUBJECT_JSON.as_bytes()).expect("影视条目");
        assert_eq!(subject.display_name, "沙丘");
        assert_eq!(subject.runtime_minutes, Some(155));
        assert_eq!(subject.directors, vec!["Denis Villeneuve"]);
        assert_eq!(subject.genres, vec!["剧情", "科幻", "动作"]);
        let xml = build_nfo_xml(&subject);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\""));
        assert!(xml.contains("<movie>"));
        assert!(xml.contains("<title>沙丘</title>"));
        assert!(xml.contains("<originaltitle>Dune</originaltitle>"));
        assert!(xml.contains("<year>2021</year>"));
        assert!(xml.contains("<premiered>2021-10-22</premiered>"));
        assert!(xml.contains("A &amp; B &lt;x&gt;"), "{xml}");
        assert!(xml.contains("<runtime>155</runtime>"));
        assert!(xml.contains("<rating>7.1</rating>"));
        assert!(xml.contains("<votes>18888</votes>"));
        assert!(xml.contains("<uniqueid type=\"bgm\" default=\"true\">351322</uniqueid>"));
        assert!(xml.contains("<uniqueid type=\"imdb\">tt1160419</uniqueid>"));
        assert!(xml.contains("<genre>科幻</genre>"));
        assert!(xml.contains("<studio>Legendary Pictures</studio>"));
        assert!(xml.contains("<director>Denis Villeneuve</director>"));
        assert!(xml.contains("<credits>Jon Spaihts</credits>"));
        assert!(xml.contains("<name>Timothée Chalamet</name>"));
        assert!(xml.contains("<website>https://bgm.tv/subject/351322</website>"));
        assert!(xml.contains("<tag>科幻</tag>"));
    }

    #[test]
    fn resolve_sidecar_target_supports_file_directory_and_errors() {
        let dir = temp_dir("target");
        let file_target = resolve_sidecar_target(
            dir.join("Movie.mkv").to_string_lossy().as_ref(),
        )
        .expect("文件目标");
        match &file_target {
            SidecarTarget::File { dir: target_dir, stem, .. } => {
                assert_eq!(target_dir, &dir);
                assert_eq!(stem, "Movie");
            }
            other => panic!("应为文件目标：{other:?}"),
        }
        assert_eq!(file_target.nfo_path(), dir.join("Movie.nfo"));
        assert_eq!(file_target.json_path(), dir.join("Movie.bangumi.json"));
        assert_eq!(file_target.poster_path("image/jpeg"), dir.join("Movie-poster.jpg"));
        assert_eq!(file_target.poster_path("image/png"), dir.join("Movie-poster.png"));

        let directory_target = resolve_sidecar_target(dir.to_string_lossy().as_ref()).expect("目录目标");
        match &directory_target {
            SidecarTarget::Directory { dir: target_dir, stem } => {
                assert_eq!(target_dir, &dir);
                assert_eq!(stem.as_str(), dir.file_name().unwrap().to_string_lossy().as_ref());
            }
            other => panic!("应为目录目标：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_sidecar_target_rejects_relative_and_missing_parent() {
        let relative = resolve_sidecar_target("Rips/Movie.mkv").expect_err("相对路径");
        assert_eq!(relative.code, BGM_INVALID_OUTPUT_PATH_CODE);
        let missing_parent = resolve_sidecar_target("Z:\\definitely-not-exists-108\\Movie.mkv")
            .expect_err("父目录不存在");
        assert_eq!(missing_parent.code, BGM_INVALID_OUTPUT_PATH_CODE);
        let empty = resolve_sidecar_target("  ").expect_err("空路径");
        assert_eq!(empty.code, BGM_INVALID_OUTPUT_PATH_CODE);
    }

    #[test]
    fn write_video_sidecar_writes_nfo_json_and_poster_then_overwrites() {
        let dir = temp_dir("sidecar");
        let media = dir.join("Movie.mkv");
        let target = resolve_sidecar_target(media.to_string_lossy().as_ref()).expect("目标");
        let subject = parse_subject_response(VIDEO_SUBJECT_JSON.as_bytes()).expect("影视条目");
        let png = png_bytes(600, 900);
        let cover = BgmCoverBytes {
            source_url: "https://lain.bgm.tv/pic/cover/l/dune.jpg".to_owned(),
            bytes: png.clone(),
            mime: "image/png",
            width: Some(600),
            height: Some(900),
            note: None,
        };
        let fetched_at = "2026-01-01T00:00:00Z";
        let report = write_video_sidecar(&target, &subject, Some(&cover), fetched_at)
            .expect("写 sidecar");
        assert_eq!(report.nfo_path, dir.join("Movie.nfo"));
        assert_eq!(report.json_path, dir.join("Movie.bangumi.json"));
        assert_eq!(report.cover_path, Some(dir.join("Movie-poster.png")));
        assert_eq!(report.written.len(), 3);
        assert!(report.overwritten.is_empty());
        assert!(std::fs::read(&report.nfo_path).unwrap().starts_with(b"<?xml"));
        let json: Value = serde_json::from_slice(&std::fs::read(&report.json_path).unwrap())
            .expect("sidecar JSON");
        assert_eq!(json["schema"], 1);
        assert_eq!(json["source"], BGM_SOURCE);
        assert_eq!(json["attribution"], BGM_ATTRIBUTION);
        assert_eq!(json["fetchedAt"], fetched_at);
        assert_eq!(json["subject"]["id"], 351322);
        assert_eq!(json["subject"]["displayName"], "沙丘");
        assert_eq!(json["cover"]["mime"], "image/png");
        assert_eq!(json["cover"]["file"], "Movie-poster.png");
        assert_eq!(std::fs::read(report.cover_path.unwrap()).unwrap(), png);

        let second = write_video_sidecar(&target, &subject, Some(&cover), fetched_at)
            .expect("覆盖写 sidecar");
        assert_eq!(second.overwritten.len(), 3);
        assert!(second.written.iter().all(|path| !path.ends_with("Movie.mkv")));
        // 不碰媒体文件（不重新封装 MKV）。
        assert!(!media.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_video_sidecar_without_cover_warns_but_succeeds() {
        let dir = temp_dir("sidecar-nocover");
        let target = resolve_sidecar_target(dir.join("Movie.mkv").to_string_lossy().as_ref())
            .expect("目标");
        let subject = parse_subject_response(VIDEO_SUBJECT_JSON.as_bytes()).expect("影视条目");
        let report = write_video_sidecar(&target, &subject, None, "2026-01-01T00:00:00Z")
            .expect("无封面也写 NFO/JSON");
        assert!(report.cover_path.is_none());
        assert!(report.written.len() >= 2);
        assert!(report.warnings.iter().any(|warning| warning.contains("未写入 poster")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
