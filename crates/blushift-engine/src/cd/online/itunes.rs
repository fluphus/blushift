//! iTunes Search API 客户端（R91）：文本搜索 album/song + lookup collectionId/upc + 封面。
//!
//! ## 协议（公开、无需 key；基于 r97 调研结论）
//!
//! - `GET https://itunes.apple.com/search?term=…&entity=album|song&country=<storefront>&limit=N`
//! - `GET https://itunes.apple.com/lookup?id=<collectionId|trackId>[&entity=song][&country=…]`
//! - `GET https://itunes.apple.com/lookup?upc=<数字条码>[&entity=album]`（**跨源匹配桥梁**：
//!   MusicBrainz/Discogs 候选的 UPC/EAN 可直接查 iTunes）
//! - iTunes **不接受 DiscID/TOC**，只能文本/ID/条码查询；因此只作为 MB 之外的补充源；
//! - 频率约 20 次/分钟：本实现串行限流 ≥3.1 s（留余量），缓存确定性结果（默认 24 h），
//!   网络/5xx 失败回退过期缓存并写 stale note；
//! - 单次请求受 [`HttpGate`]（取消/截止预算）与响应上限（1 MiB JSON）约束；
//! - `artworkUrl100` → 1000 尺寸替换**不是官方承诺**：下载后校验实际像素尺寸，
//!   尺寸不足/失败时回退原始 100 图（[`fetch_artwork`]）。
//!
//! 所有结果只用于生成本地候选/写入用户确认后的文件，不做数据镜像/再分发。

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::cache::MemoryCache;
use super::clock::{RateLimiter, SharedClock, SystemClock};
use super::http::{HttpGate, SharedTransport};
use super::metadata::{
    MetadataCandidate, MetadataSource, MetadataTrack, fetch_image_bytes_with_hosts,
    image_dimensions, normalize_search_query,
};
use super::{DEFAULT_CACHE_TTL, DEFAULT_USER_AGENT, MetadataDiscTracks};

/// iTunes Search API 基地址。
pub const ITUNES_BASE_URL: &str = "https://itunes.apple.com";
/// 官方未承诺的匿名调用频率约 20 次/分钟：串行间隔 3.1 s（留约 3% 余量）。
pub const ITUNES_MIN_INTERVAL: Duration = Duration::from_millis(3_100);
/// 单次搜索最大结果数（API 上限 200；UI 展示用 25，取小值减少解析/限流压力）。
pub const ITUNES_DEFAULT_LIMIT: usize = 25;
/// 请求 Accept 头。
pub const ITUNES_ACCEPT: &str = "application/json";
/// 默认 storefront（系统区域无法判定时）。
pub const ITUNES_DEFAULT_STOREFRONT: &str = "us";
/// 1000 尺寸封面的最小可接受短边像素（低于此值视为替换未生效，回退 100）。
pub const ARTWORK_MIN_SHORT_EDGE: u32 = 500;
/// 文本搜索串最大长度（与统一搜索串规范化一致）。
const MAX_TERM_LEN: usize = 200;

/// iTunes 查询实体。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItunesEntity {
    /// 专辑（`entity=album`）。
    Album,
    /// 单曲（`entity=song`）。
    Song,
}

impl ItunesEntity {
    /// API 参数值。
    pub fn id(self) -> &'static str {
        match self {
            ItunesEntity::Album => "album",
            ItunesEntity::Song => "song",
        }
    }

    /// 解析（大小写不敏感；未知返回 `None`）。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "album" | "albums" => Some(ItunesEntity::Album),
            "song" | "songs" | "track" | "tracks" => Some(ItunesEntity::Song),
            _ => None,
        }
    }
}

/// storefront 是否合法（两位 ASCII 字母）。
pub fn is_valid_storefront(storefront: &str) -> bool {
    let storefront = storefront.trim();
    storefront.len() == 2 && storefront.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// iTunes 数字 id 是否合法（正整数；直接拼进 URL 参数）。
pub fn is_valid_itunes_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && id.len() <= 20
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && id.parse::<u64>().is_ok_and(|value| value > 0)
}

/// UPC/EAN 是否合法（8–14 位数字）。
pub fn is_valid_upc(upc: &str) -> bool {
    let upc = upc.trim();
    (8..=14).contains(&upc.len()) && upc.bytes().all(|byte| byte.is_ascii_digit())
}

/// 百分号编码查询参数（RFC 3986 unreserved 之外全部转义）。
pub fn percent_encode_component(value: &str) -> String {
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

/// 生成搜索 URL（term 规范化后百分号编码；storefront 规范化小写）。
pub fn search_url(term: &str, entity: ItunesEntity, storefront: &str, limit: usize) -> String {
    let term = normalize_search_query(term)
        .unwrap_or_default()
        .chars()
        .take(MAX_TERM_LEN)
        .collect::<String>();
    let storefront = storefront.trim().to_ascii_lowercase();
    let limit = limit.clamp(1, 200);
    format!(
        "{ITUNES_BASE_URL}/search?term={}&entity={}&country={storefront}&limit={limit}",
        percent_encode_component(&term),
        entity.id()
    )
}

/// 生成按 id lookup URL（`entity` 为 `None` 时不带该参数）。
pub fn lookup_url(id: &str, storefront: &str, entity: Option<ItunesEntity>) -> String {
    let storefront = storefront.trim().to_ascii_lowercase();
    match entity {
        Some(entity) => format!(
            "{ITUNES_BASE_URL}/lookup?id={id}&entity={}&country={storefront}",
            entity.id()
        ),
        None => format!("{ITUNES_BASE_URL}/lookup?id={id}&country={storefront}"),
    }
}

/// 生成按 UPC/EAN lookup URL（跨源条码匹配：查 album）。
pub fn lookup_upc_url(upc: &str, storefront: &str) -> String {
    let storefront = storefront.trim().to_ascii_lowercase();
    format!("{ITUNES_BASE_URL}/lookup?upc={upc}&entity=album&country={storefront}&limit=10")
}

/// 把 `artworkUrl100` 尺寸段替换为 600/1000（非官方承诺；调用方必须校验实际尺寸）。
///
/// 形如 `…/Music/…/100x100bb.jpg` → `…/1000x1000bb.jpg`；无法识别尺寸段时返回 `None`
/// （调用方回退原始 100 图，不猜测）。
pub fn artwork_url_with_size(url100: &str, size: u32) -> Option<String> {
    if size == 0 {
        return None;
    }
    let trimmed = url100.trim();
    if !trimmed.starts_with("https://") {
        return None;
    }
    let (base, file) = match trimmed.rfind('/') {
        Some(index) => (&trimmed[..=index], &trimmed[index + 1..]),
        None => return None,
    };
    let extension = if let Some(stem) = file.strip_suffix(".jpg") {
        (stem, "jpg")
    } else if let Some(stem) = file.strip_suffix(".png") {
        (stem, "png")
    } else {
        return None;
    };
    let (stem, extension) = extension;
    // 尺寸段形如 `100x100bb`（bb 可能省略）；必须同时存在数字 x 数字。
    let size_start = stem.find(|ch: char| ch.is_ascii_digit())?;
    let size_part = &stem[size_start..];
    let x_index = size_part.find('x')?;
    let width_end = x_index;
    let height_start = x_index + 1;
    let height_chars: String = size_part[height_start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if width_end == 0 || height_chars.is_empty() {
        return None;
    }
    let prefix = &stem[..size_start];
    let tail = &size_part[height_start + height_chars.len()..];
    Some(format!("{base}{prefix}{size}x{size}{tail}.{extension}"))
}

/// iTunes `artworkUrl100` → 1000 尺寸 URL（回退 600、再回退原图由调用方处理）。
pub fn artwork_url_1000(url100: &str) -> Option<String> {
    artwork_url_with_size(url100, 1000)
}

/// iTunes 封面下载结果（含实际尺寸校验信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItunesArtwork {
    /// 实际使用的图片 URL。
    pub url: String,
    /// 图片字节（JPEG/PNG）。
    pub bytes: Vec<u8>,
    /// 实际宽度（可解析时）。
    pub width: Option<u32>,
    /// 实际高度（可解析时）。
    pub height: Option<u32>,
    /// 说明（尺寸替换回退/未验证时）。
    pub message: Option<String>,
}

/// 下载 iTunes 封面：优先 1000 尺寸，校验实际像素尺寸，失败/过小回退原始 100 图。
///
/// 只读取字节，不落盘；`gate` 用于取消/截止预算。
pub fn fetch_artwork(
    transport: &dyn super::http::HttpTransport,
    user_agent: &str,
    artwork_url_100: &str,
    gate: Option<&HttpGate<'_>>,
) -> Result<ItunesArtwork, super::metadata::CoverFetchError> {
    let last_error: Option<String>;
    if let Some(url1000) = artwork_url_1000(artwork_url_100) {
        match fetch_image_bytes_with_hosts(
            transport,
            &url1000,
            user_agent,
            gate,
            Some(&super::http::ITUNES_ALLOWLIST),
        ) {
            Ok(bytes) => {
                let dimensions = image_dimensions(&bytes);
                let too_small = dimensions
                    .map(|(width, height)| width.min(height) < ARTWORK_MIN_SHORT_EDGE)
                    .unwrap_or(false);
                if !too_small {
                    return Ok(ItunesArtwork {
                        url: url1000,
                        bytes,
                        width: dimensions.map(|(width, _)| width),
                        height: dimensions.map(|(_, height)| height),
                        message: dimensions.is_none().then(|| {
                            "iTunes artwork 尺寸无法校验（已按 1000 尺寸请求）".to_owned()
                        }),
                    });
                }
                let (width, height) = dimensions.unwrap_or((0, 0));
                last_error = Some(format!(
                    "1000 尺寸封面实际为 {width}x{height}（短边 < {ARTWORK_MIN_SHORT_EDGE}），已回退 100px"
                ));
            }
            Err(error) => {
                last_error = Some(format!(
                    "1000 尺寸封面下载失败（{}），回退 100px",
                    error.message
                ))
            }
        }
    } else {
        last_error = Some("无法从 artworkUrl100 推导 1000 尺寸 URL，使用 100px".to_owned());
    }

    let bytes = fetch_image_bytes_with_hosts(
        transport,
        artwork_url_100,
        user_agent,
        gate,
        Some(&super::http::ITUNES_ALLOWLIST),
    )?;
    let dimensions = image_dimensions(&bytes);
    Ok(ItunesArtwork {
        url: artwork_url_100.to_owned(),
        bytes,
        width: dimensions.map(|(width, _)| width),
        height: dimensions.map(|(_, height)| height),
        message: last_error,
    })
}

// ----------------------------------------------------------------------
// JSON 模型
// ----------------------------------------------------------------------

/// iTunes 搜索/lookup 响应顶层。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ItunesSearchResponse {
    /// 结果数。
    pub result_count: Option<u32>,
    /// 结果列表。
    pub results: Vec<ItunesResult>,
}

/// 一条 iTunes 结果（collection 或 track；字段缺失安全降级）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ItunesResult {
    /// `collection` / `track`。
    pub wrapper_type: Option<String>,
    /// `album` / `song` 等。
    pub kind: Option<String>,
    /// 专辑类型（Album/…）。
    pub collection_type: Option<String>,
    /// collection id。
    pub collection_id: Option<u64>,
    /// track id。
    pub track_id: Option<u64>,
    /// 专辑名。
    pub collection_name: Option<String>,
    /// 曲名。
    pub track_name: Option<String>,
    /// 艺术家。
    pub artist_name: Option<String>,
    /// 发行日期（ISO-8601，可能带时间）。
    pub release_date: Option<String>,
    /// 国家/地区（三位大写码，如 USA）。
    pub country: Option<String>,
    /// 音轨数。
    pub track_count: Option<u32>,
    /// 100px 封面 URL。
    pub artwork_url_100: Option<String>,
    /// 曲目序号（收集内）。
    pub track_number: Option<u32>,
    /// 碟号。
    pub disc_number: Option<u32>,
    /// 专辑碟数（可用于识别只返回了部分碟的响应）。
    pub disc_count: Option<u32>,
    /// 时长（毫秒）。
    pub track_time_millis: Option<u64>,
}

impl ItunesResult {
    /// 是否 collection 行。
    pub fn is_collection(&self) -> bool {
        self.wrapper_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("collection"))
            || self.collection_type.is_some()
    }

    /// 是否 track 行。
    pub fn is_track(&self) -> bool {
        self.wrapper_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("track"))
            || self.track_id.is_some()
    }

    fn metadata_track(&self, number: u32) -> MetadataTrack {
        MetadataTrack {
            number,
            title: self.track_name.clone(),
            artist: self.artist_name.clone(),
            duration_ms: self
                .track_time_millis
                .and_then(|millis| u32::try_from(millis).ok()),
            isrc: None,
        }
    }

    /// 发行日期归一（只取 `YYYY-MM-DD` 或原文）。
    pub fn normalized_date(&self) -> Option<String> {
        self.release_date
            .as_deref()
            .map(str::trim)
            .filter(|date| !date.is_empty())
            .map(|date| date.chars().take(10).collect())
    }

    /// 封面 1000 URL（无法推导时回退 100）。
    pub fn artwork_url_preferred(&self) -> Option<String> {
        self.artwork_url_100
            .as_deref()
            .and_then(artwork_url_1000)
            .or_else(|| self.artwork_url_100.clone())
    }

    /// collection 行 → 统一候选（album level）。
    pub fn collection_candidate(
        &self,
        expected_track_count: Option<usize>,
    ) -> Option<MetadataCandidate> {
        let id = self.collection_id?;
        let title = self
            .collection_name
            .clone()
            .filter(|name| !name.is_empty())?;
        Some(self.collection_candidate_with(id, &title, expected_track_count))
    }

    /// 用给定 id/标题构造候选（track 行合成 collection 时也用）。
    fn collection_candidate_with(
        &self,
        collection_id: u64,
        title: &str,
        expected_track_count: Option<usize>,
    ) -> MetadataCandidate {
        let mut candidate =
            MetadataCandidate::new(MetadataSource::Itunes, collection_id.to_string(), title);
        candidate.kind = super::metadata::CandidateKind::Release;
        candidate.artist = self.artist_name.clone();
        candidate.date = self.normalized_date();
        candidate.country = self.country.clone();
        candidate.track_count = self.track_count;
        candidate.artwork_url = self.artwork_url_preferred();
        let album_kind = self
            .collection_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("album"));
        let track_count_matches = expected_track_count
            .and_then(|count| u32::try_from(count).ok())
            .is_some_and(|count| self.track_count == Some(count));
        let has_date = candidate.date.is_some();
        let mut score = 0;
        let mut reasons = Vec::new();
        if album_kind {
            score += 2;
            reasons.push("专辑 (Album)".to_owned());
        }
        if track_count_matches {
            score += 4;
            if let Some(count) = expected_track_count {
                reasons.push(format!("音轨数一致 ({count})"));
            }
        }
        if has_date {
            score += 1;
            reasons.push(format!(
                "有发行日期 ({})",
                candidate.date.as_deref().unwrap_or_default()
            ));
        }
        if reasons.is_empty() {
            reasons.push("iTunes 文本搜索结果（请人工确认）".to_owned());
        }
        candidate.score = score;
        candidate.score_reasons = reasons;
        candidate
    }

    /// track 行 → 统一候选（track level；用于 song 搜索结果）。
    pub fn track_candidate(&self) -> Option<MetadataCandidate> {
        let id = self.track_id?;
        let title = self
            .track_name
            .clone()
            .filter(|name| !name.is_empty())
            .or_else(|| self.collection_name.clone())?;
        let mut candidate = MetadataCandidate::new(MetadataSource::Itunes, id.to_string(), title);
        candidate.kind = super::metadata::CandidateKind::Track;
        candidate.artist = self.artist_name.clone();
        candidate.date = self.normalized_date();
        candidate.country = self.country.clone();
        candidate.artwork_url = self.artwork_url_preferred();
        candidate.score = 1;
        candidate.score_reasons = vec![format!(
            "单曲：{}",
            self.collection_name.as_deref().unwrap_or("所属专辑未知")
        )];
        Some(candidate)
    }
}

/// 解析搜索/lookup JSON 响应。
pub fn parse_search_response(body: &[u8]) -> Result<ItunesSearchResponse, String> {
    serde_json::from_slice(body).map_err(|error| format!("iTunes JSON 解析失败：{error}"))
}

/// iTunes 查询结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItunesLookup {
    /// 命中（至少一条结果）。
    Found(ItunesSearchResponse),
    /// 0 条结果（合法「无匹配」）。
    NotFound,
    /// 传输错误（离线/超时/TLS）。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 非 2xx/404 状态。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应不是合法 JSON / 空响应。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl ItunesLookup {
    /// 是否命中。
    pub fn is_found(&self) -> bool {
        matches!(self, ItunesLookup::Found(_))
    }

    /// 是否「无法查询」（离线/服务器/损坏）。
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            ItunesLookup::Network { .. }
                | ItunesLookup::Server { .. }
                | ItunesLookup::Malformed { .. }
        )
    }
}

impl std::fmt::Display for ItunesLookup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ItunesLookup::Found(response) => {
                write!(formatter, "iTunes 命中 {} 条结果", response.results.len())
            }
            ItunesLookup::NotFound => write!(formatter, "iTunes 无匹配结果"),
            ItunesLookup::Network { message } => {
                write!(formatter, "iTunes 网络错误（未查询）：{message}")
            }
            ItunesLookup::Server { status } => {
                write!(formatter, "iTunes 服务器错误 HTTP {status}（未查询）")
            }
            ItunesLookup::Malformed { message } => {
                write!(formatter, "iTunes 响应损坏（未查询）：{message}")
            }
        }
    }
}

/// 从 lookup/search 结果中提取 collection 候选。
///
/// `entity=song` 的 lookup 响应通常同时含 collection 行与 track 行；只有 track 行时
/// 用第一行合成 collection 候选（标题/日期/封面来自 track 行的 collection 字段，
/// 音轨数取该 collection 下的 track 行数量；缺失不伪造）。
pub fn collection_candidate_from_results(
    results: &[ItunesResult],
    collection_id: u64,
    expected_track_count: Option<usize>,
) -> Option<MetadataCandidate> {
    if let Some(collection) = results
        .iter()
        .find(|result| result.collection_id == Some(collection_id) && result.is_collection())
    {
        return collection.collection_candidate(expected_track_count);
    }
    let tracks: Vec<&ItunesResult> = results
        .iter()
        .filter(|result| result.collection_id == Some(collection_id) && result.is_track())
        .collect();
    let first = tracks.first()?;
    let title = first
        .collection_name
        .clone()
        .filter(|name| !name.is_empty())?;
    let fallback_expected = Some(tracks.len());
    let mut candidate = first.collection_candidate_with(
        collection_id,
        &title,
        fallback_expected.or(expected_track_count),
    );
    if candidate.track_count.is_none() {
        candidate.track_count = u32::try_from(tracks.len()).ok().filter(|count| *count > 0);
    }
    Some(candidate)
}

/// 从 lookup 结果提取曲目列表（按 disc/track 序号排序；跨碟绝对序号；去重）。
pub fn tracks_from_results(results: &[ItunesResult], collection_id: u64) -> Vec<MetadataTrack> {
    let mut rows: Vec<&ItunesResult> = results
        .iter()
        .filter(|result| result.collection_id == Some(collection_id) && result.is_track())
        .collect();
    rows.sort_by(|left, right| {
        left.disc_number
            .unwrap_or(1)
            .cmp(&right.disc_number.unwrap_or(1))
            .then_with(|| {
                left.track_number
                    .unwrap_or(0)
                    .cmp(&right.track_number.unwrap_or(0))
            })
            .then_with(|| left.track_id.unwrap_or(0).cmp(&right.track_id.unwrap_or(0)))
    });
    let mut seen: Vec<u64> = Vec::new();
    let mut tracks = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(track_id) = row.track_id {
            if seen.contains(&track_id) {
                continue;
            }
            seen.push(track_id);
        }
        let number = u32::try_from(tracks.len() + 1).unwrap_or(1);
        tracks.push(row.metadata_track(number));
    }
    tracks
}

/// 保留 iTunes 原始碟号和轨号，供本地 TOC 匹配。
pub(super) fn discs_from_results(
    results: &[ItunesResult],
    collection_id: u64,
) -> Result<MetadataDiscTracks, &'static str> {
    let mut rows = results
        .iter()
        .filter(|row| row.collection_id == Some(collection_id));
    let mut discs = MetadataDiscTracks::new();
    let mut missing_disc_number = false;
    for row in rows
        .clone()
        .filter(|row| row.is_track() && !row.is_collection())
    {
        let number = row.track_number.ok_or("曲目缺少轨号")?;
        missing_disc_number |= row.disc_number.is_none();
        discs
            .entry(row.disc_number.unwrap_or(1))
            .or_default()
            .push(row.metadata_track(number));
    }
    if missing_disc_number && discs.len() > 1 {
        return Err("多碟曲目缺少碟号");
    }
    let track_count = discs.values().map(Vec::len).sum::<usize>();
    if rows.any(|row| {
        row.disc_count
            .is_some_and(|count| count as usize != discs.len())
            || row.track_count.is_some_and(|count| {
                count as usize > track_count
                    || (row.is_collection() && count as usize != track_count)
            })
    }) {
        return Err("详情的碟数或曲目数与专辑声明不符");
    }
    Ok(discs)
}

/// 从 lookup 结果找 track 行（用于 song 候选详情）。
pub fn find_track_result(results: &[ItunesResult], track_id: u64) -> Option<&ItunesResult> {
    results.iter().find(|result| {
        result.track_id == Some(track_id) && !result.is_collection()
            || result.track_id == Some(track_id)
    })
}

/// iTunes 在线客户端（串行限流 + 缓存 + 取消/时限 + 过期缓存回退）。
pub struct ItunesClient {
    transport: SharedTransport,
    user_agent: String,
    limiter: RateLimiter,
    cache: MemoryCache<ItunesLookup>,
}

impl ItunesClient {
    /// 生产默认（系统时钟 / 24h 缓存 / 3.1s 间隔）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            DEFAULT_USER_AGENT,
            DEFAULT_CACHE_TTL,
            Arc::new(SystemClock),
            ITUNES_MIN_INTERVAL,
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
            cache: MemoryCache::with_clock(cache_ttl, clock),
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

    /// 缓存条目数。
    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// 清空缓存。
    pub fn clear_cache(&self) {
        self.cache.clear();
    }

    /// 文本搜索（album/song）；返回 `(结局, 过期缓存年龄)`。
    ///
    /// - 空查询/非法 storefront → 不发请求（`Malformed`）；
    /// - 取消/超预算 → 不发请求（`Network`，可回退过期缓存）；
    /// - 0 条结果 → `NotFound`（确定性结果，缓存）。
    pub fn search_with(
        &self,
        term: &str,
        entity: ItunesEntity,
        storefront: &str,
        gate: &HttpGate<'_>,
    ) -> (ItunesLookup, Option<Duration>) {
        let Some(term) = normalize_search_query(term) else {
            return (
                ItunesLookup::Malformed {
                    message: "搜索词为空".to_owned(),
                },
                None,
            );
        };
        if !is_valid_storefront(storefront) {
            return (
                ItunesLookup::Malformed {
                    message: format!("storefront 非法（需要两位国家码）：{storefront:?}"),
                },
                None,
            );
        }
        let storefront = storefront.trim().to_ascii_lowercase();
        let cache_key = format!(
            "search:{}:{storefront}:{}",
            entity.id(),
            term.to_lowercase()
        );
        let url = search_url(&term, entity, &storefront, ITUNES_DEFAULT_LIMIT);
        self.query_with_cache(&cache_key, &url, gate)
    }

    /// 按 collectionId lookup（`entity=song`：同时拿专辑字段 + 曲目列表）。
    pub fn lookup_collection_with(
        &self,
        collection_id: &str,
        storefront: &str,
        gate: &HttpGate<'_>,
    ) -> (ItunesLookup, Option<Duration>) {
        self.lookup_id_with(collection_id, storefront, Some(ItunesEntity::Song), gate)
    }

    /// 按 trackId lookup（单曲；不带 entity）。
    pub fn lookup_track_with(
        &self,
        track_id: &str,
        storefront: &str,
        gate: &HttpGate<'_>,
    ) -> (ItunesLookup, Option<Duration>) {
        self.lookup_id_with(track_id, storefront, None, gate)
    }

    /// 按 UPC/EAN lookup（跨源条码匹配：album）。
    pub fn lookup_upc_with(
        &self,
        upc: &str,
        storefront: &str,
        gate: &HttpGate<'_>,
    ) -> (ItunesLookup, Option<Duration>) {
        if !is_valid_upc(upc) {
            return (
                ItunesLookup::Malformed {
                    message: format!("UPC/EAN 非法（需要 8–14 位数字）：{upc:?}"),
                },
                None,
            );
        }
        if !is_valid_storefront(storefront) {
            return (
                ItunesLookup::Malformed {
                    message: format!("storefront 非法（需要两位国家码）：{storefront:?}"),
                },
                None,
            );
        }
        let storefront = storefront.trim().to_ascii_lowercase();
        let upc = upc.trim();
        let cache_key = format!("upc:{storefront}:{upc}");
        let url = lookup_upc_url(upc, &storefront);
        self.query_with_cache(&cache_key, &url, gate)
    }

    fn lookup_id_with(
        &self,
        id: &str,
        storefront: &str,
        entity: Option<ItunesEntity>,
        gate: &HttpGate<'_>,
    ) -> (ItunesLookup, Option<Duration>) {
        if !is_valid_itunes_id(id) {
            return (
                ItunesLookup::Malformed {
                    message: format!("iTunes id 非法（需要数字 id）：{id:?}"),
                },
                None,
            );
        }
        if !is_valid_storefront(storefront) {
            return (
                ItunesLookup::Malformed {
                    message: format!("storefront 非法（需要两位国家码）：{storefront:?}"),
                },
                None,
            );
        }
        let storefront = storefront.trim().to_ascii_lowercase();
        let cache_key = format!(
            "lookup:{storefront}:{}:{id}",
            entity.map(ItunesEntity::id).unwrap_or("id")
        );
        let url = lookup_url(id.trim(), &storefront, entity);
        self.query_with_cache(&cache_key, &url, gate)
    }

    /// 网络查询 + 缓存 + 过期回退（search/lookup 共用）。
    fn query_with_cache(
        &self,
        cache_key: &str,
        url: &str,
        gate: &HttpGate<'_>,
    ) -> (ItunesLookup, Option<Duration>) {
        if let Some(cached) = self.cache.get(cache_key) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.offline_fallback(
                cache_key,
                ItunesLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }
        self.limiter.acquire();
        if gate.should_abort() {
            return self.offline_fallback(
                cache_key,
                ItunesLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", ITUNES_ACCEPT),
        ];
        // R100：统一经 R88 有界重试（3 次、退避/取消/预算感知）+ iTunes 主机白名单
        // （请求 URL 与重定向最终 URL 都必须是 `*.apple.com`/`*.mzstatic.com`）。
        let outcome = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "iTunes",
            url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::ITUNES_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    ItunesLookup::NotFound
                } else if response.is_success() {
                    if response.is_html() {
                        ItunesLookup::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_owned(),
                        }
                    } else {
                        match parse_search_response(&response.body) {
                            Ok(parsed) if parsed.results.is_empty() => ItunesLookup::NotFound,
                            Ok(parsed) => ItunesLookup::Found(parsed),
                            Err(message) => ItunesLookup::Malformed { message },
                        }
                    }
                } else {
                    ItunesLookup::Server {
                        status: response.status,
                    }
                }
            }
            // R88/R100：响应体超限/重定向被拒绝是确定性协议错误（不缓存、不重试）。
            Err(diagnostics)
                if matches!(
                    diagnostics.last_error_kind,
                    "response_too_large" | "redirect_rejected" | "url_not_allowed"
                ) =>
            {
                ItunesLookup::Malformed {
                    message: diagnostics.describe(),
                }
            }
            // 有 HTTP 状态的非 2xx（含 5xx/429 重试耗尽、401/403）保留 Server{status}
            // 语义；离线回退逻辑不变。
            Err(diagnostics) if diagnostics.http_status.is_some() => ItunesLookup::Server {
                status: diagnostics.http_status.unwrap_or_default(),
            },
            // R88：网络/超时/5xx/限流重试耗尽 → 可复制诊断。
            Err(diagnostics) => ItunesLookup::Network {
                message: diagnostics.describe(),
            },
        };

        if matches!(outcome, ItunesLookup::Found(_) | ItunesLookup::NotFound) {
            self.cache.insert(cache_key.to_owned(), outcome.clone());
            return (outcome, None);
        }
        match outcome {
            ItunesLookup::Network { .. } | ItunesLookup::Server { .. } => {
                self.offline_fallback(cache_key, outcome)
            }
            other => (other, None),
        }
    }

    /// 网络/服务器失败时的过期缓存回退。
    fn offline_fallback(
        &self,
        cache_key: &str,
        outcome: ItunesLookup,
    ) -> (ItunesLookup, Option<Duration>) {
        match self.cache.get_ignore_ttl(cache_key) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }

    /// 下载封面（1000→尺寸校验→100 回退；不落盘）。
    pub fn fetch_artwork_with(
        &self,
        artwork_url_100: &str,
        gate: Option<&HttpGate<'_>>,
    ) -> Result<ItunesArtwork, super::metadata::CoverFetchError> {
        fetch_artwork(
            &*self.transport,
            self.user_agent.as_str(),
            artwork_url_100,
            gate,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;

    const SEARCH_JSON: &str = r#"{
        "resultCount": 2,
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
            {
                "wrapperType": "track",
                "collectionId": 1440833098,
                "trackId": 1440833100,
                "trackName": "First Song",
                "artistName": "Fixture Artist",
                "trackNumber": 1,
                "discNumber": 1,
                "trackTimeMillis": 180000,
                "collectionName": "Fixture Album",
                "releaseDate": "2001-02-03T08:00:00Z",
                "country": "USA",
                "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.jpg"
            }
        ]
    }"#;

    const LOOKUP_JSON: &str = r#"{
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
            {"wrapperType": "track", "collectionId": 1440833098, "trackId": 1, "trackName": "Third Song", "trackNumber": 3, "discNumber": 1, "trackTimeMillis": 220000},
            {"wrapperType": "track", "collectionId": 1440833098, "trackId": 2, "trackName": "First Song", "trackNumber": 1, "discNumber": 1, "trackTimeMillis": 180000},
            {"wrapperType": "track", "collectionId": 1440833098, "trackId": 3, "trackName": "Second Song", "trackNumber": 2, "discNumber": 1, "trackTimeMillis": 200000}
        ]
    }"#;

    const JPEG_1000: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x03, 0xE8,
        0x03, 0xE8, 0x00, 0x00, 0x00,
    ];
    const JPEG_100: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x64,
        0x00, 0x64, 0x00, 0x00, 0x00,
    ];

    fn mock_client(
        mock: Arc<MockTransport>,
        clock: Arc<TestClock>,
        interval: Duration,
    ) -> ItunesClient {
        ItunesClient::with_parts(
            mock,
            "Blushift-test/0.1 (https://example.test)",
            Duration::from_secs(60),
            clock,
            interval,
        )
    }

    #[test]
    fn r91_url_builders_are_exact_and_encoded() {
        assert_eq!(
            search_url(
                "Fixture Artist Fixture Album",
                ItunesEntity::Album,
                "us",
                25
            ),
            "https://itunes.apple.com/search?term=Fixture%20Artist%20Fixture%20Album&entity=album&country=us&limit=25"
        );
        assert_eq!(
            search_url("A&B 中文", ItunesEntity::Song, "JP", 5),
            "https://itunes.apple.com/search?term=A%26B%20%E4%B8%AD%E6%96%87&entity=song&country=jp&limit=5"
        );
        assert_eq!(
            lookup_url("1440833098", "us", Some(ItunesEntity::Song)),
            "https://itunes.apple.com/lookup?id=1440833098&entity=song&country=us"
        );
        assert_eq!(
            lookup_url("1440833100", "jp", None),
            "https://itunes.apple.com/lookup?id=1440833100&country=jp"
        );
        assert_eq!(
            lookup_upc_url("0123456789012", "gb"),
            "https://itunes.apple.com/lookup?upc=0123456789012&entity=album&country=gb&limit=10"
        );
    }

    #[test]
    fn r91_validation_helpers_are_strict() {
        assert!(is_valid_storefront("us"));
        assert!(is_valid_storefront("JP"));
        assert!(!is_valid_storefront("usa"));
        assert!(!is_valid_storefront("u1"));
        assert!(is_valid_itunes_id("1440833098"));
        assert!(!is_valid_itunes_id("0"));
        assert!(!is_valid_itunes_id("12abc"));
        assert!(!is_valid_itunes_id("../../etc"));
        assert!(is_valid_upc("0123456789012"));
        assert!(!is_valid_upc("123"));
        assert!(!is_valid_upc("0123456789012x"));
        assert_eq!(ItunesEntity::parse("Album"), Some(ItunesEntity::Album));
        assert_eq!(ItunesEntity::parse("song"), Some(ItunesEntity::Song));
        assert_eq!(ItunesEntity::parse("movie"), None);
    }

    #[test]
    fn r91_artwork_url_replacement_and_validation() {
        assert_eq!(
            artwork_url_1000(
                "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.jpg"
            )
            .as_deref(),
            Some("https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/1000x1000bb.jpg")
        );
        assert_eq!(
            artwork_url_with_size(
                "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.png",
                600
            )
            .as_deref(),
            Some("https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/600x600bb.png")
        );
        // 无尺寸段/非 https/非图片 → None（调用方回退原图，不猜测）。
        assert_eq!(
            artwork_url_1000("https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/art.jpg"),
            None
        );
        assert_eq!(artwork_url_1000("http://example.test/100x100bb.jpg"), None);
        assert_eq!(artwork_url_1000(""), None);
        assert_eq!(
            artwork_url_with_size("https://x.test/a/100x100bb.jpg", 0),
            None
        );
    }

    #[test]
    fn r91_parse_search_and_build_candidates() {
        let response = parse_search_response(SEARCH_JSON.as_bytes()).unwrap();
        assert_eq!(response.results.len(), 2);
        let album = response.results[0].collection_candidate(Some(3)).unwrap();
        assert_eq!(album.source, MetadataSource::Itunes);
        assert_eq!(album.id, "1440833098");
        assert_eq!(album.title, "Fixture Album");
        assert_eq!(album.artist.as_deref(), Some("Fixture Artist"));
        assert_eq!(album.date.as_deref(), Some("2001-02-03"));
        assert_eq!(album.track_count, Some(3));
        assert_eq!(album.score, 7); // Album +2 / 音轨数一致 +4 / 日期 +1
        assert!(
            album
                .artwork_url
                .as_deref()
                .unwrap()
                .contains("/1000x1000bb.jpg")
        );

        let song = response.results[1].track_candidate().unwrap();
        assert_eq!(song.kind, super::super::metadata::CandidateKind::Track);
        assert_eq!(song.id, "1440833100");
        assert_eq!(song.title, "First Song");
        assert_eq!(song.artist.as_deref(), Some("Fixture Artist"));

        assert!(response.results[0].is_collection());
        assert!(!response.results[0].is_track());
        assert!(response.results[1].is_track());
    }

    #[test]
    fn r91_lookup_tracks_are_ordered_and_collection_candidate_synthesized() {
        let response = parse_search_response(LOOKUP_JSON.as_bytes()).unwrap();
        let tracks = tracks_from_results(&response.results, 1440833098);
        assert_eq!(tracks.len(), 3);
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.title.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["First Song", "Second Song", "Third Song"]
        );
        assert_eq!(
            tracks.iter().map(|track| track.number).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(tracks[0].duration_ms, Some(180_000));
        assert_eq!(tracks[2].duration_ms, Some(220_000));

        // 只有 track 行时从 collection 字段合成 album 候选。
        let track_only: Vec<ItunesResult> = response
            .results
            .iter()
            .filter(|result| result.is_track())
            .cloned()
            .map(|mut result| {
                result.collection_name = Some("Fixture Album".to_owned());
                result.release_date = Some("2001-02-03T00:00:00Z".to_owned());
                result
            })
            .collect();
        let synthesized =
            collection_candidate_from_results(&track_only, 1440833098, Some(3)).unwrap();
        assert_eq!(synthesized.id, "1440833098");
        assert_eq!(synthesized.title, "Fixture Album");
        assert_eq!(synthesized.track_count, Some(3));
        assert!(collection_candidate_from_results(&response.results, 999, None).is_none());
    }

    #[test]
    fn rejects_lookup_that_omits_a_declared_disc() {
        let partial =
            LOOKUP_JSON.replace("\"trackCount\": 3,", "\"trackCount\": 6, \"discCount\": 2,");
        let response = parse_search_response(partial.as_bytes()).unwrap();
        assert_eq!(
            discs_from_results(&response.results, 1440833098),
            Err("详情的碟数或曲目数与专辑声明不符")
        );
    }

    #[test]
    fn r91_client_searches_with_headers_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), ITUNES_MIN_INTERVAL);
        let url = search_url(
            "Fixture Artist Fixture Album",
            ItunesEntity::Album,
            "us",
            ITUNES_DEFAULT_LIMIT,
        );
        let gate = HttpGate::never();

        let (outcome, stale) = client.search_with(
            "  Fixture Artist   Fixture Album ",
            ItunesEntity::Album,
            "US",
            &gate,
        );
        assert!(outcome.is_found(), "{outcome:?}");
        assert!(stale.is_none());
        assert_eq!(mock.request_urls(), vec![url]);
        assert_eq!(mock.requests()[0].headers[0].0, "User-Agent");
        assert_eq!(
            mock.requests()[0].headers[1],
            ("Accept".to_owned(), ITUNES_ACCEPT.to_owned())
        );

        // 缓存命中：不再请求、不触发限流。
        assert!(
            client
                .search_with(
                    "Fixture Artist Fixture Album",
                    ItunesEntity::Album,
                    "us",
                    &gate
                )
                .0
                .is_found()
        );
        assert_eq!(mock.request_count(), 1);
        assert!(clock.sleeps().is_empty());
        assert_eq!(client.cache_len(), 1);
    }

    #[test]
    fn r91_client_rate_limits_and_maps_errors() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        mock.push_json(r#"{"resultCount":0,"results":[]}"#);
        // R100：iTunes 请求接入 R88 RetryPolicy::metadata()（3 次）。
        for _ in 0..3 {
            mock.push_status(503);
        }
        for _ in 0..3 {
            mock.push_error("offline");
        }
        mock.push_bytes(Some("text/html"), "<html>blocked</html>");
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), ITUNES_MIN_INTERVAL);
        let gate = HttpGate::never();

        assert!(
            client
                .search_with("one", ItunesEntity::Album, "us", &gate)
                .0
                .is_found()
        );
        assert!(clock.sleeps().is_empty(), "首次请求不应等待");
        assert_eq!(
            client
                .search_with("two", ItunesEntity::Album, "us", &gate)
                .0,
            ItunesLookup::NotFound
        );
        assert_eq!(clock.sleeps(), vec![ITUNES_MIN_INTERVAL]);
        assert!(matches!(
            client
                .search_with("three", ItunesEntity::Album, "us", &gate)
                .0,
            ItunesLookup::Server { status: 503 }
        ));
        assert!(matches!(
            client
                .search_with("four", ItunesEntity::Album, "us", &gate)
                .0,
            ItunesLookup::Network { .. }
        ));
        assert!(matches!(
            client
                .search_with("five", ItunesEntity::Album, "us", &gate)
                .0,
            ItunesLookup::Malformed { .. }
        ));
        assert_eq!(client.cache_len(), 2, "只缓存 Found/NotFound");
    }

    #[test]
    fn r91_client_never_requests_with_bad_input_or_cancelled_gate() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new(), ITUNES_MIN_INTERVAL);
        let gate = HttpGate::never();
        assert!(matches!(
            client.search_with("", ItunesEntity::Album, "us", &gate).0,
            ItunesLookup::Malformed { .. }
        ));
        assert!(matches!(
            client.search_with("x", ItunesEntity::Album, "usa", &gate).0,
            ItunesLookup::Malformed { .. }
        ));
        assert!(matches!(
            client.lookup_collection_with("../../etc", "us", &gate).0,
            ItunesLookup::Malformed { .. }
        ));
        assert!(matches!(
            client.lookup_upc_with("123", "us", &gate).0,
            ItunesLookup::Malformed { .. }
        ));

        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let cancelled_gate = HttpGate::from_cancel(&check);
        let (outcome, _) = client.search_with("x", ItunesEntity::Album, "us", &cancelled_gate);
        assert!(matches!(outcome, ItunesLookup::Network { .. }));
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn r91_client_lookup_and_upc_use_documented_urls_and_stale_fallback() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(LOOKUP_JSON);
        mock.push_json(SEARCH_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), ITUNES_MIN_INTERVAL);
        let gate = HttpGate::never();

        let (collection, _) = client.lookup_collection_with("1440833098", "us", &gate);
        let ItunesLookup::Found(response) = collection else {
            panic!("lookup 应命中：{collection:?}");
        };
        assert_eq!(tracks_from_results(&response.results, 1440833098).len(), 3);

        let (upc, _) = client.lookup_upc_with("0123456789012", "jp", &gate);
        assert!(upc.is_found(), "{upc:?}");
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 2);
        assert_eq!(
            urls[0],
            "https://itunes.apple.com/lookup?id=1440833098&entity=song&country=us"
        );
        assert_eq!(
            urls[1],
            "https://itunes.apple.com/lookup?upc=0123456789012&entity=album&country=jp&limit=10"
        );

        // 离线回退过期缓存。
        clock.advance(Duration::from_secs(2 * 3600));
        mock.push_timeout("offline");
        let (fallback, age) = client.lookup_collection_with("1440833098", "us", &gate);
        assert!(fallback.is_found());
        assert!(age.is_some());
    }

    #[test]
    fn r91_fetch_artwork_prefers_1000_and_falls_back_on_small_or_error() {
        let mock = Arc::new(MockTransport::new());
        let gate = HttpGate::never();
        let url100 = "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.jpg";
        let url1000 = "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/1000x1000bb.jpg";

        // 1000 尺寸真实为 1000x1000 → 采用。
        mock.push_bytes(Some("image/jpeg"), JPEG_1000.to_vec());
        let artwork = fetch_artwork(&*mock, "ua/1", url100, Some(&gate)).unwrap();
        assert_eq!(artwork.url, url1000);
        assert_eq!((artwork.width, artwork.height), (Some(1000), Some(1000)));
        assert!(artwork.message.is_none());

        // 1000 URL 返回 100x100（替换未生效）→ 回退 100。
        mock.push_bytes(Some("image/jpeg"), JPEG_100.to_vec());
        mock.push_bytes(Some("image/jpeg"), JPEG_100.to_vec());
        let artwork = fetch_artwork(&*mock, "ua/1", url100, Some(&gate)).unwrap();
        assert_eq!(artwork.url, url100);
        assert_eq!((artwork.width, artwork.height), (Some(100), Some(100)));
        assert!(artwork.message.unwrap().contains("回退"));
        assert_eq!(mock.request_count(), 3);

        // 1000 下载失败（R100：重试 3 次仍失败）→ 回退 100。
        for _ in 0..3 {
            mock.push_timeout("offline");
        }
        mock.push_bytes(Some("image/jpeg"), JPEG_100.to_vec());
        let artwork = fetch_artwork(&*mock, "ua/1", url100, Some(&gate)).unwrap();
        assert_eq!(artwork.url, url100);
        assert!(artwork.message.unwrap().contains("下载失败"));
    }

    // ─── R100：iTunes 请求接 R88 重试 + 重定向最终 URL 白名单 ──────────────

    #[test]
    fn r100_search_retries_then_succeeds_and_rejects_cross_domain_redirect() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(503);
        mock.push_json(SEARCH_JSON);
        let client = mock_client(mock.clone(), TestClock::new(), ITUNES_MIN_INTERVAL);
        let gate = HttpGate::never();
        let (outcome, _) = client.search_with("retry", ItunesEntity::Album, "us", &gate);
        assert!(outcome.is_found(), "{outcome:?}");
        assert_eq!(mock.request_count(), 2, "503 后重试成功");

        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("application/json"), SEARCH_JSON)
                .with_final_url("https://evil.test/search.json"),
        );
        let client = mock_client(mock.clone(), TestClock::new(), ITUNES_MIN_INTERVAL);
        let (outcome, _) = client.search_with("evil", ItunesEntity::Album, "us", &gate);
        let ItunesLookup::Malformed { message } = outcome else {
            panic!("跨域重定向必须拒绝：{outcome:?}");
        };
        assert!(message.contains("CD_ONLINE_REDIRECT_REJECTED"), "{message}");
        assert_eq!(mock.request_count(), 1, "确定性拒绝不重试");
    }

    #[test]
    fn r100_artwork_redirect_outside_mzstatic_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        let gate = HttpGate::never();
        let url100 = "https://is1-ssl.mzstatic.com/image/thumb/Music/fixture/100x100bb.jpg";
        // 1000 与回退的 100 请求最终都被重定向到非 mzstatic/apple 主机 → 结构化拒绝。
        for _ in 0..2 {
            mock.push_response(
                crate::cd::online::http::HttpResponse::new(
                    200,
                    Some("image/jpeg"),
                    JPEG_100.to_vec(),
                )
                .with_final_url("https://evil.test/cover.jpg"),
            );
        }
        let error = fetch_artwork(&*mock, "ua/1", url100, Some(&gate)).unwrap_err();
        assert!(
            error.message.contains("CD_ONLINE_REDIRECT_REJECTED"),
            "{error:?}"
        );
        assert!(error.message.contains("evil.test"), "{error:?}");
    }
}
