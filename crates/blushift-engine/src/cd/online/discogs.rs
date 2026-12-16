//! Discogs 只读元数据客户端（R90）：`/database/search` + `/releases/{id}`。
//!
//! ## 协议与边界（依据 r97 调研 + Discogs API 文档）
//!
//! - **只读 GET**：`GET https://api.discogs.com/database/search`（需要认证）与
//!   `GET https://api.discogs.com/releases/{id}`；没有任何 POST/PUT/DELETE、不接受
//!   前端任意 URL；release id 严格数字校验；
//! - **认证**：个人 access token → 请求头 `Authorization: Discogs token=<token>`；
//!   认证额度约 60 次/分 → 串行限流 ≥1.1 s（匿名 25 次/分**不使用**：search 必须认证）；
//! - **没有 `/releases/{id}/images` 端点**：封面 URL 只在 release 详情 `images[]` 里，
//!   是**带时效的签名 URL**（约 6h，Restricted Data）→ 本模块：
//!   - 只缓存 search/release JSON（元数据 CC0，24h）；**不缓存图片字节**；
//!   - 封面只在用户 `fetchCover`/确认后即时下载，失败时调用方可绕过缓存重取 release
//!     详情（签名 URL 过期）后再试一次；
//!   - UI/文档必须标注 “Data provided by Discogs” 并回链 release 页；
//! - token 只来自本地设置（DPAPI 加密存储，见 `metadata_settings`），**绝不写日志**；
//!   本模块任何错误消息都不包含 token/URL 查询串里的签名；
//! - 网络/限流/无 token/401 → 明确枚举，编排层跳过 Discogs，不影响 MB/iTunes/CD-TEXT/抓轨。

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::cache::MemoryCache;
use super::clock::{RateLimiter, SharedClock, SystemClock};
use super::http::{HttpGate, SharedTransport};
use super::itunes::percent_encode_component;
use super::metadata::{
    CandidateKind, MetadataCandidate, MetadataSource, MetadataTrack, fetch_image_bytes_with_hosts,
    normalize_search_query,
};
use super::{DEFAULT_CACHE_TTL, DEFAULT_USER_AGENT, MetadataDiscTracks};

/// Discogs API 基地址。
pub const DISCOGS_BASE_URL: &str = "https://api.discogs.com";
/// 认证用户约 60 次/分 → 串行间隔 1.1 s（留余量）。
pub const DISCOGS_MIN_INTERVAL: Duration = Duration::from_millis(1_100);
/// 请求 Accept 头。
pub const DISCOGS_ACCEPT: &str = "application/json";
/// 单次搜索最大结果数（UI 展示用；减少解析/限流压力）。
pub const DISCOGS_SEARCH_LIMIT: usize = 10;
/// 封面版权/来源标注（UI/日志/封面说明必须带上）。
pub const DISCOGS_ATTRIBUTION: &str =
    "Data provided by Discogs（元数据 CC0；封面为 Restricted Data，仅个人使用、不再分发）";

/// 生成 release 详情 URL（id 必须已通过 [`is_valid_release_id`] 校验）。
pub fn release_url(id: &str) -> String {
    format!("{DISCOGS_BASE_URL}/releases/{id}")
}

/// 生成 database/search URL（至少一个检索条件；返回 `None` 表示无条件）。
///
/// `type=release` 固定；`per_page` 限制结果数；条码检索优先（UPC 桥）。
pub fn search_url(criteria: &DiscogsSearchCriteria) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(barcode) = criteria
        .barcode
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("barcode={}", percent_encode_component(barcode)));
    } else {
        if let Some(artist) = criteria
            .artist
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            parts.push(format!("artist={}", percent_encode_component(artist)));
        }
        if let Some(title) = criteria
            .release_title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            parts.push(format!("release_title={}", percent_encode_component(title)));
        }
        if parts.is_empty() {
            if let Some(query) = criteria.query.as_deref().and_then(normalize_search_query) {
                parts.push(format!("q={}", percent_encode_component(&query)));
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    parts.push("type=release".to_owned());
    parts.push(format!("per_page={DISCOGS_SEARCH_LIMIT}"));
    Some(format!(
        "{DISCOGS_BASE_URL}/database/search?{}",
        parts.join("&")
    ))
}

/// release id 是否合法（纯数字正整数；直接拼进 URL 路径）。
pub fn is_valid_release_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && id.len() <= 18
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && id.parse::<u64>().is_ok_and(|value| value > 0)
}

/// 搜索条件（`barcode` 优先；否则 artist+release_title；否则 q）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscogsSearchCriteria {
    /// 自由文本（艺术家/专辑/曲名）。
    pub query: Option<String>,
    /// 艺术家。
    pub artist: Option<String>,
    /// 专辑标题。
    pub release_title: Option<String>,
    /// UPC/EAN（Discogs search 支持 barcode 参数；跨源匹配桥梁）。
    pub barcode: Option<String>,
}

impl DiscogsSearchCriteria {
    /// 由统一搜索串构造（q 检索）。
    pub fn from_query(query: &str) -> Self {
        Self {
            query: Some(query.to_owned()),
            ..Self::default()
        }
    }

    /// 是否有任一有效条件。
    pub fn has_criteria(&self) -> bool {
        [
            self.barcode.as_deref(),
            self.artist.as_deref(),
            self.release_title.as_deref(),
            self.query.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| !value.trim().is_empty())
    }
}

/// Discogs search 响应顶层。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsSearchResponse {
    /// 分页信息（不参与业务）。
    pub pagination: DiscogsPagination,
    /// 结果列表。
    pub results: Vec<DiscogsSearchResult>,
}

/// Discogs 分页信息。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsPagination {
    /// 当前页条目数。
    pub items: Option<u32>,
    /// 页码。
    pub page: Option<u32>,
    /// 总页数。
    pub pages: Option<u32>,
}

/// Discogs search 单条结果（release）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsSearchResult {
    /// release id。
    pub id: u64,
    /// 标题（Discogs 格式通常为 `Artist - Title`）。
    pub title: String,
    /// 发行年份（Discogs 常用字符串，也见数字；统一转字符串）。
    #[serde(deserialize_with = "de_opt_string")]
    pub year: Option<String>,
    /// 国家/地区。
    pub country: Option<String>,
    /// 格式（`CD` / `Vinyl` …）。
    pub format: Vec<String>,
    /// 厂牌。
    pub label: Vec<String>,
    /// 类型（release/master）。
    #[serde(rename = "type")]
    pub result_type: Option<String>,
    /// 缩略图 URL（150px；签名 URL，勿长期缓存）。
    pub thumb: Option<String>,
    /// 封面 URL（可能缺失）。
    pub cover_image: Option<String>,
    /// release 资源 URL（API）。
    pub resource_url: Option<String>,
    /// 主 release id（master 结果时）。
    pub master_id: Option<u64>,
    /// 条码（部分结果返回）。
    pub barcode: Vec<String>,
}

/// 兼容 Discogs 的 `year` 字段（字符串/数字/null 都可能）。
fn de_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};

    struct YearVisitor;

    impl<'de> Visitor<'de> for YearVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("字符串、数字或 null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            let trimmed = value.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
            let trimmed = value.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
            Ok(Some(value.to_string()))
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
            Ok(Some(value.to_string()))
        }
    }

    deserializer.deserialize_any(YearVisitor)
}

/// Discogs release 详情。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsRelease {
    /// release id。
    pub id: u64,
    /// 标题。
    pub title: String,
    /// 艺术家。
    pub artists: Vec<DiscogsArtist>,
    /// 年份。
    #[serde(deserialize_with = "de_opt_string")]
    pub year: Option<String>,
    /// 国家/地区。
    pub country: Option<String>,
    /// 发行日期文本（可能为空）。
    pub released: Option<String>,
    /// 厂牌。
    pub labels: Vec<DiscogsLabel>,
    /// 格式。
    pub formats: Vec<DiscogsFormat>,
    /// 曲目列表。
    pub tracklist: Vec<DiscogsTrack>,
    /// 标识（条码/目录号/矩阵号…）。
    pub identifiers: Vec<DiscogsIdentifier>,
    /// 图片（**签名 URL，约 6h 时效**；无 `/images` 端点，只有这里）。
    pub images: Vec<DiscogsImage>,
    /// 缩略图。
    pub thumb: Option<String>,
    /// resource URL（API）。
    pub resource_url: Option<String>,
    /// 风格。
    pub styles: Vec<String>,
    /// 类型。
    pub genres: Vec<String>,
}

/// Discogs 艺术家。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsArtist {
    /// 名称。
    pub name: Option<String>,
    /// 角色（Credit）。
    pub role: Option<String>,
}

/// Discogs 厂牌。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsLabel {
    /// 名称。
    pub name: Option<String>,
    /// 目录号。
    pub catno: Option<String>,
}

/// Discogs 格式。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsFormat {
    /// 名称（CD / Vinyl …）。
    pub name: Option<String>,
    /// 该格式的介质数量（Discogs 通常以字符串返回）。
    #[serde(deserialize_with = "de_opt_string")]
    pub qty: Option<String>,
    /// 描述（Album / Reissue / Remastered …）。
    pub descriptions: Vec<String>,
}

/// Discogs 曲目（`type` 可能是 track/heading/index）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsTrack {
    /// 位置（`1`、`A1`、空串）。
    pub position: Option<String>,
    /// 类型：`track` / `heading` / `index`。
    #[serde(rename = "type_")]
    pub track_type: Option<String>,
    /// 曲名。
    pub title: Option<String>,
    /// 时长（`3:45` / `1:02:03`）。
    pub duration: Option<String>,
    /// 曲目艺术家。
    pub artists: Vec<DiscogsArtist>,
}

impl DiscogsTrack {
    fn metadata_track(&self, number: u32) -> MetadataTrack {
        let artist = self
            .artists
            .iter()
            .filter_map(|artist| artist.name.as_ref())
            .find(|name| !name.trim().is_empty())
            .cloned();
        MetadataTrack {
            number,
            title: self.title.clone(),
            artist,
            duration_ms: self.duration.as_deref().and_then(parse_duration_ms),
            isrc: None,
        }
    }
}

fn cd_track_position(position: &str) -> Option<(Option<u32>, u32)> {
    fn positive_number(value: &str) -> Option<u32> {
        if !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse().ok().filter(|number| *number > 0)
    }

    let position = position.trim();
    if let Some((disc, track)) = position.split_once('-') {
        let disc = if disc
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("CD"))
        {
            disc[2..].trim_start()
        } else {
            disc
        };
        Some((Some(positive_number(disc)?), positive_number(track)?))
    } else {
        Some((None, positive_number(position)?))
    }
}

/// Discogs 标识（Barcode/Matrix/Rights Society…）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsIdentifier {
    /// 类型。
    #[serde(rename = "type")]
    pub identifier_type: Option<String>,
    /// 值。
    pub value: Option<String>,
}

/// Discogs 图片（签名 URL；约 6h 时效）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DiscogsImage {
    /// primary / secondary。
    #[serde(rename = "type")]
    pub image_type: Option<String>,
    /// 原图 URL（签名）。
    pub uri: Option<String>,
    /// 150px 缩略图 URL（签名）。
    pub uri150: Option<String>,
    /// 宽。
    pub width: Option<u32>,
    /// 高。
    pub height: Option<u32>,
}

/// 把 `H:MM:SS` / `M:SS` 时长解析为毫秒。
pub fn parse_duration_ms(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut total_seconds: u64 = 0;
    let mut segments = 0usize;
    for part in trimmed.split(':') {
        let part = part.trim();
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        total_seconds = total_seconds
            .checked_mul(60)?
            .checked_add(part.parse::<u64>().ok()?)?;
        segments += 1;
    }
    if segments == 0 || segments > 3 || total_seconds > 24 * 3600 {
        return None;
    }
    u32::try_from(total_seconds.checked_mul(1000)?).ok()
}

/// 解析 release 搜索 JSON。
pub fn parse_search_response(body: &[u8]) -> Result<DiscogsSearchResponse, String> {
    serde_json::from_slice(body).map_err(|error| format!("Discogs search JSON 解析失败：{error}"))
}

/// 解析 release 详情 JSON。
pub fn parse_release_response(body: &[u8]) -> Result<DiscogsRelease, String> {
    let release: DiscogsRelease = serde_json::from_slice(body)
        .map_err(|error| format!("Discogs release JSON 解析失败：{error}"))?;
    if release.id == 0 || release.title.trim().is_empty() {
        return Err("Discogs release 响应缺少 id/title（可能是错误 JSON）".to_owned());
    }
    Ok(release)
}

/// 分离 Discogs search 标题的 `Artist - Title`（失败时整段作为标题）。
pub fn split_search_title(title: &str) -> (Option<String>, String) {
    let trimmed = title.trim();
    if let Some((artist, rest)) = trimmed.split_once(" - ") {
        let artist = artist.trim();
        let rest = rest.trim();
        if !artist.is_empty() && !rest.is_empty() {
            return (Some(artist.to_owned()), rest.to_owned());
        }
    }
    (None, trimmed.to_owned())
}

/// 把 Discogs search 结果映射为统一候选。
pub fn search_result_candidate(result: &DiscogsSearchResult) -> Option<MetadataCandidate> {
    if result.id == 0 {
        return None;
    }
    let (artist, title) = split_search_title(&result.title);
    let title = if title.is_empty() {
        "（无标题）".to_owned()
    } else {
        title
    };
    let mut candidate =
        MetadataCandidate::new(MetadataSource::Discogs, result.id.to_string(), title);
    candidate.kind = CandidateKind::Release;
    candidate.artist = artist;
    candidate.date = result.year.clone();
    candidate.country = result.country.clone();
    candidate.format = result
        .format
        .iter()
        .find(|value| !value.trim().is_empty())
        .cloned();
    candidate.label = result
        .label
        .iter()
        .find(|value| !value.trim().is_empty())
        .cloned();
    candidate.artwork_url = result.cover_image.clone().or_else(|| result.thumb.clone());
    candidate.source_url = Some(format!("https://www.discogs.com/release/{}", result.id));
    let mut score = 1;
    let mut reasons = vec!["Discogs 文本搜索结果（请人工确认）".to_owned()];
    if candidate.date.is_some() {
        score += 1;
        reasons.push(format!(
            "有发行年份 ({})",
            candidate.date.as_deref().unwrap_or_default()
        ));
    }
    if candidate
        .format
        .as_deref()
        .is_some_and(|format| format.eq_ignore_ascii_case("CD"))
    {
        score += 1;
        reasons.push("格式 CD".to_owned());
    }
    if !result.barcode.is_empty() {
        candidate.barcode = result
            .barcode
            .iter()
            .find(|value| !value.trim().is_empty())
            .cloned();
    }
    candidate.score = score;
    candidate.score_reasons = reasons;
    Some(candidate)
}

impl DiscogsRelease {
    /// 艺术家显示名（逗号连接）。
    pub fn artist_string(&self) -> Option<String> {
        let names: Vec<String> = self
            .artists
            .iter()
            .filter_map(|artist| artist.name.clone())
            .filter(|name| !name.trim().is_empty())
            .collect();
        (!names.is_empty()).then(|| names.join(", "))
    }

    /// 格式名（第一个非空）。
    pub fn format_name(&self) -> Option<String> {
        self.formats
            .iter()
            .find_map(|format| format.name.clone())
            .filter(|name| !name.trim().is_empty())
    }

    /// 厂牌名。
    pub fn label_name(&self) -> Option<String> {
        self.labels
            .iter()
            .find_map(|label| label.name.clone())
            .filter(|name| !name.trim().is_empty())
    }

    /// 目录号。
    pub fn catalog_number(&self) -> Option<String> {
        self.labels
            .iter()
            .find_map(|label| label.catno.clone())
            .filter(|catno| !catno.trim().is_empty())
    }

    /// 条码标识。
    pub fn barcode(&self) -> Option<String> {
        self.identifiers
            .iter()
            .find(|identifier| {
                identifier
                    .identifier_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("barcode"))
            })
            .and_then(|identifier| identifier.value.clone())
            .filter(|value| !value.trim().is_empty())
    }

    /// 有效曲目（跳过 heading/index；缺 position 时按顺序编号）。
    pub fn tracks(&self) -> Vec<MetadataTrack> {
        let mut tracks = Vec::new();
        for entry in &self.tracklist {
            if entry
                .track_type
                .as_deref()
                .is_some_and(|kind| !kind.eq_ignore_ascii_case("track"))
            {
                continue;
            }
            let number = entry
                .position
                .as_deref()
                .map(str::trim)
                .filter(|position| !position.is_empty())
                .and_then(|position| {
                    let digits: String =
                        position.chars().take_while(char::is_ascii_digit).collect();
                    digits.parse::<u32>().ok().filter(|value| *value > 0)
                })
                .unwrap_or_else(|| u32::try_from(tracks.len() + 1).unwrap_or(1));
            tracks.push(entry.metadata_track(number));
        }
        tracks
    }

    /// 只接受明确的 CD 轨号（`1`、`1-1`、`CD1-01`）。
    pub(super) fn cd_discs(&self) -> Result<MetadataDiscTracks, &'static str> {
        let mut discs = MetadataDiscTracks::new();
        let mut missing_disc_number = false;
        for entry in &self.tracklist {
            match entry.track_type.as_deref() {
                Some(kind) if kind.eq_ignore_ascii_case("heading") => continue,
                Some(kind) if !kind.eq_ignore_ascii_case("track") => {
                    return Err("曲目列表含无法确认轨号的索引或分组");
                }
                _ => {}
            }
            let (disc, number) = entry
                .position
                .as_deref()
                .and_then(cd_track_position)
                .ok_or("无法从曲目位置确认 CD 碟号和轨号")?;
            missing_disc_number |= disc.is_none();
            discs
                .entry(disc.unwrap_or(1))
                .or_default()
                .push(entry.metadata_track(number));
        }
        if missing_disc_number && discs.len() > 1 {
            return Err("多碟曲目缺少碟号");
        }

        let cd_formats = self.formats.iter().filter(|format| {
            format.name.as_deref().is_some_and(|name| {
                name.eq_ignore_ascii_case("CD") || name.eq_ignore_ascii_case("CDr")
            })
        });
        let mut minimum_disc_count = 0usize;
        let mut all_quantities_known = true;
        for format in cd_formats {
            let count = match format.qty.as_deref() {
                Some(qty) => qty
                    .parse::<usize>()
                    .ok()
                    .filter(|count| *count > 0)
                    .ok_or("CD 数量无效")?,
                None => {
                    all_quantities_known = false;
                    1
                }
            };
            minimum_disc_count = minimum_disc_count.checked_add(count).ok_or("CD 数量无效")?;
        }
        if minimum_disc_count > discs.len()
            || (all_quantities_known && minimum_disc_count > 0 && minimum_disc_count != discs.len())
        {
            return Err("曲目列表的碟数与发行版声明不符");
        }
        Ok(discs)
    }

    /// 首选封面图片（primary 优先；`uri` 优先于 150 缩略图）。
    pub fn primary_image(&self) -> Option<&DiscogsImage> {
        self.images
            .iter()
            .find(|image| {
                image
                    .image_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("primary"))
            })
            .or_else(|| self.images.first())
    }

    /// 首选封面 URL（签名 URL；可能过期）。
    pub fn primary_image_url(&self) -> Option<String> {
        self.primary_image()
            .and_then(|image| image.uri.clone().or_else(|| image.uri150.clone()))
            .or_else(|| self.thumb.clone())
    }

    /// release 页面 URL（回链）。
    pub fn source_url(&self) -> String {
        format!("https://www.discogs.com/release/{}", self.id)
    }

    /// 映射为统一候选。
    pub fn to_candidate(&self, expected_track_count: Option<usize>) -> MetadataCandidate {
        let tracks = self.tracks();
        let track_count_matches = expected_track_count
            .and_then(|count| u32::try_from(count).ok())
            .is_some_and(|count| u32::try_from(tracks.len()).ok() == Some(count));
        let mut score = 1;
        let mut reasons = vec![format!("Discogs release {}", self.id)];
        if self.year.is_some() {
            score += 1;
            reasons.push(format!(
                "有发行年份 ({})",
                self.year.as_deref().unwrap_or_default()
            ));
        }
        if self
            .format_name()
            .as_deref()
            .is_some_and(|format| format.eq_ignore_ascii_case("CD"))
        {
            score += 1;
            reasons.push("格式 CD".to_owned());
        }
        if track_count_matches {
            score += 3;
            if let Some(count) = expected_track_count {
                reasons.push(format!("音轨数一致 ({count})"));
            }
        }
        let mut candidate = MetadataCandidate::new(
            MetadataSource::Discogs,
            self.id.to_string(),
            self.title.clone(),
        );
        candidate.kind = CandidateKind::Release;
        candidate.artist = self.artist_string();
        candidate.date = self.year.clone();
        candidate.country = self.country.clone();
        candidate.track_count = u32::try_from(tracks.len()).ok();
        candidate.score = score;
        candidate.score_reasons = reasons;
        candidate.format = self.format_name();
        candidate.label = self.label_name();
        candidate.catalog_number = self.catalog_number();
        candidate.barcode = self.barcode();
        candidate.artwork_url = self.primary_image_url();
        candidate.source_url = Some(self.source_url());
        if let Some(identifier) = self.identifiers.iter().find(|identifier| {
            identifier
                .identifier_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("catalog number"))
        }) {
            if candidate.catalog_number.is_none() {
                candidate.catalog_number = identifier.value.clone();
            }
        }
        candidate
    }

    /// 封面下载（仅用户 fetchCover/确认后调用；不缓存字节）。
    pub fn attribution_line(&self) -> String {
        format!("{DISCOGS_ATTRIBUTION} · {}", self.source_url())
    }
}

/// Discogs search 查询结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscogsLookup {
    /// 命中（结果可能为空）。
    Found(DiscogsSearchResponse),
    /// 0 条结果。
    NotFound,
    /// 无 token：不查询（默认禁用）。
    Disabled,
    /// 401/403：token 无效/权限不足。
    Unauthorized {
        /// HTTP 状态码。
        status: u16,
    },
    /// 传输错误（离线/超时/TLS）。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 非 2xx/401/403/404（5xx/429…）。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应不是合法 JSON。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl DiscogsLookup {
    /// 是否命中。
    pub fn is_found(&self) -> bool {
        matches!(self, DiscogsLookup::Found(_))
    }

    /// 是否「无法查询」（网络/服务器/损坏/未授权）。
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            DiscogsLookup::Network { .. }
                | DiscogsLookup::Server { .. }
                | DiscogsLookup::Malformed { .. }
                | DiscogsLookup::Unauthorized { .. }
        )
    }
}

impl std::fmt::Display for DiscogsLookup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiscogsLookup::Found(response) => {
                write!(formatter, "Discogs 命中 {} 条结果", response.results.len())
            }
            DiscogsLookup::NotFound => write!(formatter, "Discogs 无匹配结果"),
            DiscogsLookup::Disabled => write!(formatter, "Discogs 未配置 token（已跳过）"),
            DiscogsLookup::Unauthorized { status } => write!(
                formatter,
                "Discogs 认证失败 HTTP {status}（token 无效/权限不足；请到设置重新保存 token）"
            ),
            DiscogsLookup::Network { message } => {
                write!(formatter, "Discogs 网络错误（未查询）：{message}")
            }
            DiscogsLookup::Server { status } => {
                write!(formatter, "Discogs 服务器错误 HTTP {status}（未查询）")
            }
            DiscogsLookup::Malformed { message } => {
                write!(formatter, "Discogs 响应损坏（未查询）：{message}")
            }
        }
    }
}

/// Discogs release 详情查询结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscogsReleaseLookup {
    /// 命中。
    Found(DiscogsRelease),
    /// 404。
    NotFound,
    /// 无 token：不查询。
    Disabled,
    /// 401/403。
    Unauthorized {
        /// HTTP 状态码。
        status: u16,
    },
    /// 传输错误。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 其它非 2xx。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应损坏。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl DiscogsReleaseLookup {
    /// 是否命中。
    pub fn is_found(&self) -> bool {
        matches!(self, DiscogsReleaseLookup::Found(_))
    }
}

impl std::fmt::Display for DiscogsReleaseLookup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiscogsReleaseLookup::Found(release) => {
                write!(
                    formatter,
                    "Discogs release {}（{} 轨）",
                    release.id,
                    release.tracks().len()
                )
            }
            DiscogsReleaseLookup::NotFound => write!(formatter, "Discogs release 不存在（404）"),
            DiscogsReleaseLookup::Disabled => write!(formatter, "Discogs 未配置 token（已跳过）"),
            DiscogsReleaseLookup::Unauthorized { status } => write!(
                formatter,
                "Discogs 认证失败 HTTP {status}（token 无效/权限不足）"
            ),
            DiscogsReleaseLookup::Network { message } => {
                write!(formatter, "Discogs 网络错误（未查询）：{message}")
            }
            DiscogsReleaseLookup::Server { status } => {
                write!(formatter, "Discogs 服务器错误 HTTP {status}（未查询）")
            }
            DiscogsReleaseLookup::Malformed { message } => {
                write!(formatter, "Discogs 响应损坏（未查询）：{message}")
            }
        }
    }
}

/// Discogs 只读客户端（串行限流 + 缓存 + 取消/时限 + 过期缓存回退）。
pub struct DiscogsClient {
    transport: SharedTransport,
    user_agent: String,
    token: String,
    limiter: RateLimiter,
    search_cache: MemoryCache<DiscogsLookup>,
    release_cache: MemoryCache<DiscogsReleaseLookup>,
}

impl DiscogsClient {
    /// 构造（token 必须非空；空 token 应在上层直接跳过 Discogs）。
    pub fn new(transport: SharedTransport, token: impl Into<String>) -> Self {
        Self::with_parts(
            transport,
            DEFAULT_USER_AGENT,
            token,
            DEFAULT_CACHE_TTL,
            Arc::new(SystemClock),
            DISCOGS_MIN_INTERVAL,
        )
    }

    /// 全参数构造（测试注入 MockTransport / TestClock / 间隔）。
    pub fn with_parts(
        transport: SharedTransport,
        user_agent: impl Into<String>,
        token: impl Into<String>,
        cache_ttl: Duration,
        clock: SharedClock,
        min_interval: Duration,
    ) -> Self {
        Self {
            transport,
            user_agent: user_agent.into(),
            token: token.into(),
            limiter: RateLimiter::with_clock(min_interval, clock.clone()),
            search_cache: MemoryCache::with_clock(cache_ttl, clock.clone()),
            release_cache: MemoryCache::with_clock(cache_ttl, clock),
        }
    }

    /// 最小请求间隔。
    pub fn min_interval(&self) -> Duration {
        self.limiter.interval()
    }

    /// token 是否可用（非空；不返回 token 本身）。
    pub fn has_token(&self) -> bool {
        !self.token.trim().is_empty()
    }

    /// 缓存条目数。
    pub fn cache_len(&self) -> usize {
        self.search_cache.len() + self.release_cache.len()
    }

    /// 清空缓存。
    pub fn clear_cache(&self) {
        self.search_cache.clear();
        self.release_cache.clear();
    }

    /// 文本/条码搜索（带缓存/限流/取消/过期回退）。
    pub fn search_with(
        &self,
        criteria: &DiscogsSearchCriteria,
        gate: &HttpGate<'_>,
    ) -> (DiscogsLookup, Option<Duration>) {
        if !self.has_token() {
            return (DiscogsLookup::Disabled, None);
        }
        let Some(url) = search_url(criteria) else {
            return (
                DiscogsLookup::Malformed {
                    message: "Discogs 搜索缺少检索条件".to_owned(),
                },
                None,
            );
        };
        let cache_key = format!("search:{url}");
        if let Some(cached) = self.search_cache.get(&cache_key) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.offline_search_fallback(
                &cache_key,
                DiscogsLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }
        self.limiter.acquire();
        if gate.should_abort() {
            return self.offline_search_fallback(
                &cache_key,
                DiscogsLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }
        let outcome = match self.get_json(&url, gate) {
            Ok(response) => {
                if response.is_not_found() {
                    DiscogsLookup::NotFound
                } else if response.is_success() {
                    if response.is_html() {
                        DiscogsLookup::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_owned(),
                        }
                    } else {
                        match parse_search_response(&response.body) {
                            Ok(parsed) if parsed.results.is_empty() => DiscogsLookup::NotFound,
                            Ok(parsed) => DiscogsLookup::Found(parsed),
                            Err(message) => DiscogsLookup::Malformed { message },
                        }
                    }
                } else if response.status == 401 || response.status == 403 {
                    DiscogsLookup::Unauthorized {
                        status: response.status,
                    }
                } else {
                    DiscogsLookup::Server {
                        status: response.status,
                    }
                }
            }
            Err(diagnostics) => discogs_lookup_failure(&diagnostics),
        };
        if matches!(outcome, DiscogsLookup::Found(_) | DiscogsLookup::NotFound) {
            self.search_cache.insert(cache_key, outcome.clone());
            return (outcome, None);
        }
        match outcome {
            DiscogsLookup::Network { .. } | DiscogsLookup::Server { .. } => {
                self.offline_search_fallback(&cache_key, outcome)
            }
            other => (other, None),
        }
    }

    /// release 详情查询（带缓存；`use_cache=false` 用于签名封面 URL 过期后重取）。
    pub fn release_with(
        &self,
        id: &str,
        gate: &HttpGate<'_>,
        use_cache: bool,
    ) -> (DiscogsReleaseLookup, Option<Duration>) {
        if !self.has_token() {
            return (DiscogsReleaseLookup::Disabled, None);
        }
        if !is_valid_release_id(id) {
            return (
                DiscogsReleaseLookup::Malformed {
                    message: format!("Discogs release id 非法：{id:?}"),
                },
                None,
            );
        }
        let cache_key = format!("release:{}", id.trim());
        if use_cache {
            if let Some(cached) = self.release_cache.get(&cache_key) {
                return (cached.value, None);
            }
        }
        if gate.should_abort() {
            return self.offline_release_fallback(
                &cache_key,
                DiscogsReleaseLookup::Network {
                    message: gate.abort_message(),
                },
                use_cache,
            );
        }
        self.limiter.acquire();
        if gate.should_abort() {
            return self.offline_release_fallback(
                &cache_key,
                DiscogsReleaseLookup::Network {
                    message: gate.abort_message(),
                },
                use_cache,
            );
        }
        let url = release_url(id.trim());
        let outcome = match self.get_json(&url, gate) {
            Ok(response) => {
                if response.is_not_found() {
                    DiscogsReleaseLookup::NotFound
                } else if response.is_success() {
                    if response.is_html() {
                        DiscogsReleaseLookup::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_owned(),
                        }
                    } else {
                        match parse_release_response(&response.body) {
                            Ok(release) => DiscogsReleaseLookup::Found(release),
                            Err(message) => DiscogsReleaseLookup::Malformed { message },
                        }
                    }
                } else if response.status == 401 || response.status == 403 {
                    DiscogsReleaseLookup::Unauthorized {
                        status: response.status,
                    }
                } else {
                    DiscogsReleaseLookup::Server {
                        status: response.status,
                    }
                }
            }
            Err(diagnostics) => discogs_release_lookup_failure(&diagnostics),
        };
        if matches!(
            outcome,
            DiscogsReleaseLookup::Found(_) | DiscogsReleaseLookup::NotFound
        ) {
            self.release_cache.insert(cache_key, outcome.clone());
            return (outcome, None);
        }
        match outcome {
            DiscogsReleaseLookup::Network { .. } | DiscogsReleaseLookup::Server { .. } => {
                self.offline_release_fallback(&cache_key, outcome, use_cache)
            }
            other => (other, None),
        }
    }

    /// 下载封面（签名 URL；失败返回错误，由调用方决定是否绕过缓存重取 release）。
    ///
    /// R100：仅允许 Discogs 主机（含图片 CDN）；R88 有界重试 + 重定向最终 URL 校验。
    pub fn fetch_cover_with(
        &self,
        url: &str,
        gate: Option<&HttpGate<'_>>,
    ) -> Result<Vec<u8>, super::metadata::CoverFetchError> {
        super::metadata::fetch_image_bytes_with_hosts(
            &*self.transport,
            url,
            self.user_agent.as_str(),
            gate,
            Some(&super::http::DISCOGS_ALLOWLIST),
        )
    }

    /// 带认证头的有界 JSON GET（R100：统一经 R88 有界重试 + Discogs 主机白名单）。
    fn get_json(
        &self,
        url: &str,
        gate: &HttpGate<'_>,
    ) -> Result<super::http::HttpResponse, super::http::OnlineDiagnostics> {
        let authorization = format!("Discogs token={}", self.token.trim());
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", DISCOGS_ACCEPT),
            ("Authorization", authorization.as_str()),
        ];
        super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "Discogs",
            url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::DISCOGS_ALLOWLIST),
        )
    }

    /// 搜索失败时的过期缓存回退。
    fn offline_search_fallback(
        &self,
        cache_key: &str,
        outcome: DiscogsLookup,
    ) -> (DiscogsLookup, Option<Duration>) {
        match self.search_cache.get_ignore_ttl(cache_key) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }

    /// release 失败时的过期缓存回退（`use_cache=false` 不读缓存）。
    fn offline_release_fallback(
        &self,
        cache_key: &str,
        outcome: DiscogsReleaseLookup,
        use_cache: bool,
    ) -> (DiscogsReleaseLookup, Option<Duration>) {
        if !use_cache {
            return (outcome, None);
        }
        match self.release_cache.get_ignore_ttl(cache_key) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }
}

/// R100：R88 [`super::http::OnlineDiagnostics`] → Discogs 搜索结局。
///
/// - 断网/超时/5xx/限流重试耗尽（无 HTTP 状态）→ `Network`（可回退过期缓存）；
/// - 401/403 → `Unauthorized`（token 失效；不缓存、不重试）；
/// - 其它确定性 HTTP 状态（400 等）→ `Server { status }`；
/// - 响应超限/重定向跨域 → `Malformed`（结构化错误码，不使用响应）。
fn discogs_lookup_failure(diagnostics: &super::http::OnlineDiagnostics) -> DiscogsLookup {
    if matches!(
        diagnostics.last_error_kind,
        "response_too_large" | "redirect_rejected" | "url_not_allowed"
    ) {
        return DiscogsLookup::Malformed {
            message: diagnostics.describe(),
        };
    }
    if let Some(status) = diagnostics.http_status {
        return match status {
            401 | 403 => DiscogsLookup::Unauthorized { status },
            status => DiscogsLookup::Server { status },
        };
    }
    DiscogsLookup::Network {
        message: diagnostics.describe(),
    }
}

/// R100：[`super::http::OnlineDiagnostics`] → Discogs release 结局（语义同
/// [`discogs_lookup_failure`]）。
fn discogs_release_lookup_failure(
    diagnostics: &super::http::OnlineDiagnostics,
) -> DiscogsReleaseLookup {
    if matches!(
        diagnostics.last_error_kind,
        "response_too_large" | "redirect_rejected" | "url_not_allowed"
    ) {
        return DiscogsReleaseLookup::Malformed {
            message: diagnostics.describe(),
        };
    }
    if let Some(status) = diagnostics.http_status {
        return match status {
            401 | 403 => DiscogsReleaseLookup::Unauthorized { status },
            status => DiscogsReleaseLookup::Server { status },
        };
    }
    DiscogsReleaseLookup::Network {
        message: diagnostics.describe(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;

    const TOKEN: &str = "test-personal-token";

    const SEARCH_JSON: &str = r#"{
        "pagination": {"items": 2, "page": 1, "pages": 1},
        "results": [
            {
                "id": 123456,
                "title": "Fixture Artist - Fixture Album",
                "year": "2001",
                "country": "US",
                "format": ["CD", "Album"],
                "label": ["Fixture Label"],
                "type": "release",
                "thumb": "https://i.discogs.com/thumb/abc.jpg",
                "cover_image": "https://i.discogs.com/cover/abc.jpg",
                "resource_url": "https://api.discogs.com/releases/123456",
                "master_id": 777,
                "barcode": ["0123456789012"]
            },
            {
                "id": 654321,
                "title": "Various - Compilation",
                "year": 1999,
                "format": ["Vinyl"],
                "label": ["Other Label"],
                "type": "release"
            }
        ]
    }"#;

    const RELEASE_JSON: &str = r#"{
        "id": 123456,
        "title": "Fixture Album",
        "artists": [{"name": "Fixture Artist", "role": ""}],
        "year": 2001,
        "country": "US",
        "released": "2001-02-03",
        "labels": [{"name": "Fixture Label", "catno": "FIX-001"}],
        "formats": [{"name": "CD", "descriptions": ["Album", "Reissue"]}],
        "styles": ["Pop"],
        "genres": ["Rock"],
        "tracklist": [
            {"position": "", "type_": "heading", "title": "Side A", "duration": ""},
            {"position": "1", "type_": "track", "title": "First Song", "duration": "3:00",
             "artists": [{"name": "Fixture Artist", "role": ""}]},
            {"position": "2", "type_": "track", "title": "Second Song", "duration": "3:20"},
            {"position": "3", "type_": "track", "title": "Third Song", "duration": "3:40"}
        ],
        "identifiers": [
            {"type": "Barcode", "value": "0123456789012", "description": "Scanned"},
            {"type": "Catalog Number", "value": "FIX-001"}
        ],
        "images": [
            {"type": "secondary", "uri": "https://i.discogs.com/img/secondary.jpg", "uri150": "https://i.discogs.com/img/secondary-150.jpg", "width": 600, "height": 600},
            {"type": "primary", "uri": "https://i.discogs.com/img/primary.jpg", "uri150": "https://i.discogs.com/img/primary-150.jpg", "width": 1200, "height": 1200}
        ],
        "thumb": "https://i.discogs.com/img/thumb.jpg",
        "resource_url": "https://api.discogs.com/releases/123456"
    }"#;

    fn mock_client(
        mock: Arc<MockTransport>,
        clock: Arc<TestClock>,
        interval: Duration,
    ) -> DiscogsClient {
        DiscogsClient::with_parts(
            mock,
            "Blushift-test/0.1 (https://example.test)",
            TOKEN,
            Duration::from_secs(60),
            clock,
            interval,
        )
    }

    #[test]
    fn r90_url_builders_and_validation_are_strict() {
        assert_eq!(
            release_url("123456"),
            "https://api.discogs.com/releases/123456"
        );
        assert_eq!(
            search_url(&DiscogsSearchCriteria::from_query(
                "Fixture Artist Fixture Album"
            ))
            .as_deref(),
            Some(
                "https://api.discogs.com/database/search?q=Fixture%20Artist%20Fixture%20Album&type=release&per_page=10"
            )
        );
        assert_eq!(
            search_url(&DiscogsSearchCriteria {
                artist: Some("A&B".to_owned()),
                release_title: Some("Title".to_owned()),
                ..DiscogsSearchCriteria::default()
            })
            .as_deref(),
            Some(
                "https://api.discogs.com/database/search?artist=A%26B&release_title=Title&type=release&per_page=10"
            )
        );
        assert_eq!(
            search_url(&DiscogsSearchCriteria {
                barcode: Some("0123456789012".to_owned()),
                query: Some("ignored".to_owned()),
                ..DiscogsSearchCriteria::default()
            })
            .as_deref(),
            Some(
                "https://api.discogs.com/database/search?barcode=0123456789012&type=release&per_page=10"
            )
        );
        assert_eq!(search_url(&DiscogsSearchCriteria::default()), None);
        assert!(!DiscogsSearchCriteria::default().has_criteria());
        assert!(DiscogsSearchCriteria::from_query("x").has_criteria());

        assert!(is_valid_release_id("123456"));
        assert!(!is_valid_release_id("0"));
        assert!(!is_valid_release_id("../etc"));
        assert!(!is_valid_release_id("12a"));
        assert!(!is_valid_release_id(""));
        assert_eq!(parse_duration_ms("3:45"), Some(225_000));
        assert_eq!(parse_duration_ms("1:02:03"), Some(3_723_000));
        assert_eq!(parse_duration_ms(""), None);
        assert_eq!(parse_duration_ms("abc"), None);
        assert_eq!(parse_duration_ms("1:2:3:4"), None);
    }

    #[test]
    fn r90_parse_search_maps_fields_and_year_types() {
        let response = parse_search_response(SEARCH_JSON.as_bytes()).unwrap();
        assert_eq!(response.results.len(), 2);
        assert_eq!(response.results[0].id, 123_456);
        assert_eq!(response.results[0].year.as_deref(), Some("2001"));
        assert_eq!(response.results[1].year.as_deref(), Some("1999"));

        let candidate = search_result_candidate(&response.results[0]).unwrap();
        assert_eq!(candidate.source, MetadataSource::Discogs);
        assert_eq!(candidate.id, "123456");
        assert_eq!(candidate.title, "Fixture Album");
        assert_eq!(candidate.artist.as_deref(), Some("Fixture Artist"));
        assert_eq!(candidate.date.as_deref(), Some("2001"));
        assert_eq!(candidate.format.as_deref(), Some("CD"));
        assert_eq!(candidate.label.as_deref(), Some("Fixture Label"));
        assert_eq!(candidate.barcode.as_deref(), Some("0123456789012"));
        assert!(
            candidate
                .source_url
                .as_deref()
                .unwrap()
                .contains("discogs.com/release/123456")
        );
        assert!(!candidate.experimental);
        assert!(candidate.artwork_url.is_some());
        assert_eq!(
            search_result_candidate(&DiscogsSearchResult::default()),
            None
        );

        let (artist, title) = split_search_title("A - B - C");
        assert_eq!(artist.as_deref(), Some("A"));
        assert_eq!(title, "B - C");
        let (artist, title) = split_search_title("No separator");
        assert_eq!(artist, None);
        assert_eq!(title, "No separator");
    }

    #[test]
    fn r90_parse_release_maps_tracks_identifiers_images() {
        let release = parse_release_response(RELEASE_JSON.as_bytes()).unwrap();
        assert_eq!(release.id, 123_456);
        assert_eq!(release.title, "Fixture Album");
        assert_eq!(release.artist_string().as_deref(), Some("Fixture Artist"));
        assert_eq!(release.format_name().as_deref(), Some("CD"));
        assert_eq!(release.label_name().as_deref(), Some("Fixture Label"));
        assert_eq!(release.catalog_number().as_deref(), Some("FIX-001"));
        assert_eq!(release.barcode().as_deref(), Some("0123456789012"));
        assert_eq!(
            release.primary_image_url().as_deref(),
            Some("https://i.discogs.com/img/primary.jpg")
        );
        assert!(
            release
                .attribution_line()
                .contains("Data provided by Discogs")
        );
        assert!(release.source_url().contains("release/123456"));

        // heading 被跳过；position 数字解析；缺 position 时顺序补。
        let tracks = release.tracks();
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
        assert_eq!(tracks[0].artist.as_deref(), Some("Fixture Artist"));

        let candidate = release.to_candidate(Some(3));
        assert_eq!(candidate.track_count, Some(3));
        assert_eq!(candidate.score, 6); // base 1 + 年份 1 + CD 1 + 音轨数一致 3
        assert_eq!(candidate.barcode.as_deref(), Some("0123456789012"));
        assert_eq!(candidate.catalog_number.as_deref(), Some("FIX-001"));

        assert!(parse_release_response(br#"{"id": 1, "title": ""}"#).is_err());
        assert!(parse_release_response(b"not json").is_err());
    }

    #[test]
    fn r90_client_requires_token_and_never_requests_without_it() {
        let mock = Arc::new(MockTransport::new());
        let client = DiscogsClient::with_parts(
            mock.clone(),
            "ua/1",
            "   ",
            Duration::from_secs(60),
            TestClock::new(),
            DISCOGS_MIN_INTERVAL,
        );
        assert!(!client.has_token());
        let gate = HttpGate::never();
        let (search, stale) = client.search_with(&DiscogsSearchCriteria::from_query("x"), &gate);
        assert_eq!(search, DiscogsLookup::Disabled);
        assert!(stale.is_none());
        let (release, _) = client.release_with("123", &gate, true);
        assert_eq!(release, DiscogsReleaseLookup::Disabled);
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn r90_client_search_sends_auth_header_and_url_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), DISCOGS_MIN_INTERVAL);
        let gate = HttpGate::never();
        let criteria = DiscogsSearchCriteria::from_query("Fixture Artist Fixture Album");

        let (outcome, stale) = client.search_with(&criteria, &gate);
        assert!(outcome.is_found(), "{outcome:?}");
        assert!(stale.is_none());
        assert_eq!(mock.request_count(), 1);
        let request = &mock.requests()[0];
        assert!(request.url.contains("/database/search?q="));
        assert_eq!(request.headers[0].0, "User-Agent");
        assert_eq!(
            request.headers[1],
            ("Accept".to_owned(), DISCOGS_ACCEPT.to_owned())
        );
        assert_eq!(
            request.headers[2],
            ("Authorization".to_owned(), format!("Discogs token={TOKEN}"))
        );

        // 缓存命中：不请求、不睡眠。
        assert!(client.search_with(&criteria, &gate).0.is_found());
        assert_eq!(mock.request_count(), 1);
        assert!(clock.sleeps().is_empty());
        assert_eq!(client.cache_len(), 1);
    }

    #[test]
    fn r90_client_rate_limits_and_maps_unauthorized_errors() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(SEARCH_JSON);
        mock.push_status(401);
        mock.push_json(r#"{"pagination":{},"results":[]}"#);
        // R100：Discogs 请求接入 R88 RetryPolicy::metadata()（3 次）。
        for _ in 0..3 {
            mock.push_status(503);
        }
        mock.push_error("offline");
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), DISCOGS_MIN_INTERVAL);
        let gate = HttpGate::never();

        assert!(
            client
                .search_with(&DiscogsSearchCriteria::from_query("one"), &gate)
                .0
                .is_found()
        );
        assert!(clock.sleeps().is_empty(), "首次请求不应等待");
        assert_eq!(
            client
                .search_with(&DiscogsSearchCriteria::from_query("two"), &gate)
                .0,
            DiscogsLookup::Unauthorized { status: 401 }
        );
        assert_eq!(clock.sleeps(), vec![DISCOGS_MIN_INTERVAL]);
        assert_eq!(
            client
                .search_with(&DiscogsSearchCriteria::from_query("three"), &gate)
                .0,
            DiscogsLookup::NotFound
        );
        assert!(matches!(
            client
                .search_with(&DiscogsSearchCriteria::from_query("four"), &gate)
                .0,
            DiscogsLookup::Server { status: 503 }
        ));
        assert!(matches!(
            client
                .search_with(&DiscogsSearchCriteria::from_query("five"), &gate)
                .0,
            DiscogsLookup::Network { .. }
        ));
    }

    #[test]
    fn r90_client_release_cache_bypass_and_stale_fallback() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(RELEASE_JSON);
        mock.push_json(RELEASE_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), DISCOGS_MIN_INTERVAL);
        let gate = HttpGate::never();

        assert!(client.release_with("123456", &gate, true).0.is_found());
        assert!(client.release_with("123456", &gate, true).0.is_found());
        assert_eq!(mock.request_count(), 1, "缓存命中不请求");
        // 绕过缓存（签名封面 URL 过期后重取）。
        assert!(client.release_with("123456", &gate, false).0.is_found());
        assert_eq!(mock.request_count(), 2);

        // 过期缓存回退。
        clock.advance(Duration::from_secs(2 * 3600));
        mock.push_timeout("offline");
        let (fallback, age) = client.release_with("123456", &gate, true);
        assert!(fallback.is_found());
        assert!(age.is_some());
    }

    #[test]
    fn r90_client_cancel_and_bad_input_never_request() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new(), DISCOGS_MIN_INTERVAL);
        let gate = HttpGate::never();
        assert!(matches!(
            client.release_with("../../etc", &gate, true).0,
            DiscogsReleaseLookup::Malformed { .. }
        ));
        assert!(matches!(
            client
                .search_with(&DiscogsSearchCriteria::default(), &gate)
                .0,
            DiscogsLookup::Malformed { .. }
        ));
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let cancelled_gate = HttpGate::from_cancel(&check);
        let (outcome, _) =
            client.search_with(&DiscogsSearchCriteria::from_query("x"), &cancelled_gate);
        assert!(matches!(outcome, DiscogsLookup::Network { .. }));
        assert_eq!(mock.request_count(), 0, "非法/取消输入不得发请求");
    }

    // ─── R100：Discogs 请求接 R88 重试 + 重定向最终 URL 白名单 ────────────

    #[test]
    fn r100_release_retries_then_succeeds_and_rejects_cross_domain_redirect() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(503);
        mock.push_json(RELEASE_JSON);
        let client = mock_client(mock.clone(), TestClock::new(), DISCOGS_MIN_INTERVAL);
        let gate = HttpGate::never();
        let (outcome, _) = client.release_with("123456", &gate, true);
        assert!(outcome.is_found(), "{outcome:?}");
        assert_eq!(mock.request_count(), 2, "503 后重试成功");

        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("application/json"), RELEASE_JSON)
                .with_final_url("https://evil.test/release.json"),
        );
        let client = mock_client(mock.clone(), TestClock::new(), DISCOGS_MIN_INTERVAL);
        let (outcome, _) = client.release_with("123456", &gate, true);
        let DiscogsReleaseLookup::Malformed { message } = outcome else {
            panic!("跨域重定向必须拒绝：{outcome:?}");
        };
        assert!(message.contains("CD_ONLINE_REDIRECT_REJECTED"), "{message}");
        assert_eq!(mock.request_count(), 1, "确定性拒绝不重试");
    }

    #[test]
    fn r100_cover_redirect_outside_discogs_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("image/jpeg"), vec![0xFF, 0xD8])
                .with_final_url("https://evil.test/img/primary.jpg"),
        );
        let client = mock_client(mock.clone(), TestClock::new(), DISCOGS_MIN_INTERVAL);
        let error = client
            .fetch_cover_with(
                "https://i.discogs.com/img/primary.jpg",
                Some(&HttpGate::never()),
            )
            .unwrap_err();
        assert!(
            error.message.contains("CD_ONLINE_REDIRECT_REJECTED"),
            "{error:?}"
        );
        assert_eq!(mock.request_count(), 1, "确定性拒绝不重试");
    }
}
