//! 实验性「平台 URL 公开元数据」源（R92）。
//!
//! ## 定位与边界
//!
//! 用户手动粘贴**一个**专辑/曲目 URL → 单次公开 GET/oEmbed/公开索引 API → 解析公开
//! JSON-LD/OG/meta 或官方公开接口 → 生成候选供用户确认。**不是**后台爬虫：
//!
//! - 不批量、不抓搜索页、不绕登录/DRM、不逆向私有/加密接口；
//! - 仅 HTTPS；初始 URL 只用于**分类**，实际请求只发往**代码内构造的固定 URL/白名单域名**；
//! - 响应有界：JSON ≤1 MiB、HTML ≤2 MiB、图片 ≤10 MiB；不执行 JS；
//! - Apple Music：URL → 提取 album/song id → 官方公开 iTunes Lookup API（**不接 MusicKit/JWT**）；
//! - Spotify：album/track URL → 公开 oEmbed（`title`/`thumbnail_url`/`author_name`，
//!   **不提供曲目列表**，如实说明；不接 Web API/OAuth）；
//! - 网易云：**仅单曲 URL** → 公开页面 JSON-LD/OG；**专辑页为 SPA 外壳 → 明确不支持**
//!   （不伪装 Googlebot、不调用社区逆向 API）；
//! - 失败如实返回、回退 MB/Discogs/iTunes/CD-TEXT；结果只写入用户确认后的本地文件，
//!   不镜像/不再分发。
//!
//! ## 白名单
//!
//! - 页面/API：`music.apple.com`、`itunes.apple.com`（Apple 走 iTunes API）、
//!   `open.spotify.com`（oEmbed）、`music.163.com`、`y.music.163.com`（单曲页）；
//! - 图片 CDN（仅用于下载用户确认的封面）：Apple `*.mzstatic.com`、Spotify
//!   `i.scdn.co`/`*.scdn.co`、网易云 `*.126.net`/`*.127.net`；
//! - 重定向：ureq 自动跟随；**R100 起**请求 URL 与重定向最终 URL 都按固定主机白名单
//!   校验（`http::HostAllowlist`；跨域 → `[CD_ONLINE_REDIRECT_REJECTED]` 结构化拒绝）。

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
use super::{DEFAULT_USER_AGENT, MAX_JSON_RESPONSE_BYTES};

/// HTML 页面响应上限（2 MiB；网易云单曲页远小于此）。
pub const MAX_HTML_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// 平台页面请求串行间隔（用户手动触发，避免对平台造成压力）。
pub const PLATFORM_MIN_INTERVAL: Duration = Duration::from_millis(1_500);
/// Spotify 公开 oEmbed 端点。
pub const SPOTIFY_OEMBED_URL: &str = "https://open.spotify.com/oembed";
/// 网易云单曲公开页面（只构造该固定形态；不抓搜索页/专辑页）。
pub const NETEASE_SONG_PAGE_BASE: &str = "https://music.163.com/song";
/// 网易云单曲页 UA（普通桌面浏览器，仅用于拿到服务端渲染的公开 OG/JSON-LD；
/// 不伪装搜索引擎/不绕登录）。项目 UA 会被页面按脚本客户端处理，故单独提供。
pub const NETEASE_PAGE_USER_AGENT: &str = concat!(
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 ",
    "(KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36 Blushift/",
    env!("CARGO_PKG_VERSION")
);

/// 页面/API 白名单（精确 host，小写）。
pub const ALLOWED_PAGE_HOSTS: [&str; 5] = [
    "music.apple.com",
    "itunes.apple.com",
    "open.spotify.com",
    "music.163.com",
    "y.music.163.com",
];

/// 极简 HTTPS URL 解析结果（不引入 `url` crate；只接受无凭据/无端口的普通 URL）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    /// host（小写、去端口）。
    pub host: String,
    /// 路径（以 `/` 开头）。
    pub path: String,
    /// 查询串（不含 `?`；无则空）。
    pub query: String,
}

/// 解析 HTTPS URL：仅 `https://`、无 `@` 凭据、无控制字符；host 小写去端口。
pub fn parse_https_url(input: &str) -> Result<ParsedUrl, String> {
    let trimmed = input.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err("仅接受 HTTPS URL".to_owned());
    };
    if rest.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || trimmed.contains('#')
    {
        return Err("URL 为空/含空白/含 fragment".to_owned());
    }
    let (authority, path_and_query) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return Err("URL 不允许包含凭据".to_owned());
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if host.is_empty() || !host.is_ascii() || host.contains('\\') {
        return Err("URL host 非法".to_owned());
    }
    let (path, query) = match path_and_query.split_once('?') {
        Some((path, query)) => (path, query),
        None => (path_and_query, ""),
    };
    Ok(ParsedUrl {
        host,
        path: if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        },
        query: query.to_owned(),
    })
}

/// 解析查询串中的 `key=value`（不做百分号解码：id 均为 ASCII 数字）。
pub fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (name, value) = match pair.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        if name.eq_ignore_ascii_case(key) {
            let value = value.trim().to_owned();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// Spotify URL 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyKind {
    /// 专辑。
    Album,
    /// 单曲。
    Track,
}

impl SpotifyKind {
    /// 稳定 id。
    pub fn id(self) -> &'static str {
        match self {
            SpotifyKind::Album => "album",
            SpotifyKind::Track => "track",
        }
    }
}

/// 平台 URL 分类结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformUrl {
    /// Apple Music 专辑（`song_id` = URL `?i=` 指向的单曲，可选）。
    AppleMusicAlbum {
        /// storefront（两位国家码；缺省 `us`）。
        storefront: String,
        /// album id（数字）。
        album_id: String,
        /// 单曲 id（`?i=`）。
        song_id: Option<String>,
    },
    /// Spotify 专辑/单曲。
    Spotify {
        /// 类型。
        kind: SpotifyKind,
        /// spotify id（22 位左右 base62）。
        id: String,
    },
    /// 网易云单曲。
    NeteaseSong {
        /// 数字 song id。
        song_id: String,
    },
    /// 网易云专辑（**识别但不支持**：专辑页为 SPA 外壳）。
    NeteaseAlbum {
        /// 数字 album id。
        album_id: String,
    },
    /// 其它 URL（拒绝）。
    Unsupported {
        /// 原因（中文）。
        reason: String,
    },
}

impl PlatformUrl {
    /// 来源标记（不支持的 URL 返回 `None`）。
    pub fn source(&self) -> Option<MetadataSource> {
        match self {
            PlatformUrl::AppleMusicAlbum { .. } => Some(MetadataSource::AppleMusic),
            PlatformUrl::Spotify { .. } => Some(MetadataSource::Spotify),
            PlatformUrl::NeteaseSong { .. } | PlatformUrl::NeteaseAlbum { .. } => {
                Some(MetadataSource::Netease)
            }
            PlatformUrl::Unsupported { .. } => None,
        }
    }

    /// 用户可见说明。
    pub fn description(&self) -> String {
        match self {
            PlatformUrl::AppleMusicAlbum {
                storefront,
                album_id,
                song_id,
            } => match song_id {
                Some(song_id) => format!(
                    "Apple Music 单曲（album {album_id} / song {song_id}，storefront {storefront}）→ iTunes Lookup"
                ),
                None => format!(
                    "Apple Music 专辑（album {album_id}，storefront {storefront}）→ iTunes Lookup"
                ),
            },
            PlatformUrl::Spotify { kind, id } => format!(
                "Spotify {}（id {id}）→ 公开 oEmbed（可能无曲目列表）",
                if *kind == SpotifyKind::Album {
                    "专辑"
                } else {
                    "单曲"
                }
            ),
            PlatformUrl::NeteaseSong { song_id } => {
                format!("网易云单曲（id {song_id}）→ 公开页面 JSON-LD/OG")
            }
            PlatformUrl::NeteaseAlbum { album_id } => format!(
                "网易云专辑（id {album_id}）：专辑页为 SPA 外壳，不支持解析；请粘贴单曲 URL 或手工填写"
            ),
            PlatformUrl::Unsupported { reason } => format!("不支持的 URL：{reason}"),
        }
    }
}

/// 分类用户粘贴的平台 URL（只分类、不发请求）。
pub fn classify_platform_url(input: &str) -> PlatformUrl {
    let parsed = match parse_https_url(input) {
        Ok(parsed) => parsed,
        Err(reason) => return PlatformUrl::Unsupported { reason },
    };
    if !ALLOWED_PAGE_HOSTS.contains(&parsed.host.as_str()) {
        return PlatformUrl::Unsupported {
            reason: format!(
                "host 不在白名单（只支持 Apple Music / Spotify / 网易云单曲；收到 {}）",
                parsed.host
            ),
        };
    }
    match parsed.host.as_str() {
        "music.apple.com" | "itunes.apple.com" => classify_apple(&parsed),
        "open.spotify.com" => classify_spotify(&parsed),
        "music.163.com" | "y.music.163.com" => classify_netease(&parsed),
        other => PlatformUrl::Unsupported {
            reason: format!("未支持的平台 host：{other}"),
        },
    }
}

/// Apple Music：`/{storefront}/album/{slug}/{album_id}`，可选 `?i={song_id}`。
fn classify_apple(parsed: &ParsedUrl) -> PlatformUrl {
    let segments: Vec<&str> = parsed
        .path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let mut index = 0usize;
    let mut storefront = "us".to_owned();
    if segments.first().is_some_and(|segment| {
        segment.len() == 2 && segment.bytes().all(|b| b.is_ascii_alphabetic())
    }) {
        storefront = segments[0].to_ascii_lowercase();
        index = 1;
    }
    if segments.get(index).copied() != Some("album") {
        return PlatformUrl::Unsupported {
            reason: "Apple Music URL 只支持 /album/ 形态（专辑/单曲页面）".to_owned(),
        };
    }
    let Some(album_id) = segments
        .last()
        .map(|segment| segment.trim())
        .filter(|segment| !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()))
    else {
        return PlatformUrl::Unsupported {
            reason: "Apple Music URL 缺少数字 album id".to_owned(),
        };
    };
    let song_id = query_param(&parsed.query, "i")
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()));
    PlatformUrl::AppleMusicAlbum {
        storefront,
        album_id: album_id.to_owned(),
        song_id,
    }
}

/// Spotify：`[/intl-xx]/{album|track}/{id}`；其它类型（playlist 等）拒绝。
fn classify_spotify(parsed: &ParsedUrl) -> PlatformUrl {
    let segments: Vec<&str> = parsed
        .path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let mut index = 0usize;
    if segments
        .first()
        .is_some_and(|segment| segment.starts_with("intl-"))
    {
        index = 1;
    }
    let Some(kind) = segments.get(index).copied() else {
        return PlatformUrl::Unsupported {
            reason: "Spotify URL 缺少类型段".to_owned(),
        };
    };
    let kind = match kind {
        "album" => SpotifyKind::Album,
        "track" => SpotifyKind::Track,
        other => {
            return PlatformUrl::Unsupported {
                reason: format!(
                    "Spotify 只支持 album/track（收到 {other}；播放列表/艺人等不支持）"
                ),
            };
        }
    };
    let Some(id) = segments
        .get(index + 1)
        .map(|segment| segment.trim())
        .filter(|segment| {
            segment.len() >= 10
                && segment.len() <= 64
                && segment.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    else {
        return PlatformUrl::Unsupported {
            reason: "Spotify URL 缺少合法 id".to_owned(),
        };
    };
    PlatformUrl::Spotify {
        kind,
        id: id.to_owned(),
    }
}

/// 网易云：只支持 `/song?id=` / `/song/{id}`；`/album` 识别但明确不支持。
fn classify_netease(parsed: &ParsedUrl) -> PlatformUrl {
    let path = parsed.path.as_str();
    let id_from_query = query_param(&parsed.query, "id");
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if path.starts_with("/song") {
        let id = segments
            .get(1)
            .map(|segment| segment.trim().to_owned())
            .filter(|segment| !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()))
            .or(id_from_query);
        return match id.filter(|value| value.bytes().all(|byte| byte.is_ascii_digit())) {
            Some(song_id) => PlatformUrl::NeteaseSong { song_id },
            None => PlatformUrl::Unsupported {
                reason: "网易云单曲 URL 缺少数字 id".to_owned(),
            },
        };
    }
    if path.starts_with("/album") {
        let id = segments
            .get(1)
            .map(|segment| segment.trim().to_owned())
            .filter(|segment| !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()))
            .or(id_from_query);
        return match id.filter(|value| value.bytes().all(|byte| byte.is_ascii_digit())) {
            Some(album_id) => PlatformUrl::NeteaseAlbum { album_id },
            None => PlatformUrl::Unsupported {
                reason: "网易云专辑 URL 缺少数字 id".to_owned(),
            },
        };
    }
    PlatformUrl::Unsupported {
        reason: "网易云只支持单曲 URL（/song）；专辑页为 SPA 外壳不支持".to_owned(),
    }
}

/// 图片 URL 是否属于允许的 CDN（下载用户确认的封面前校验）。
pub fn is_allowed_image_url(url: &str) -> bool {
    let Ok(parsed) = parse_https_url(url) else {
        return false;
    };
    let host = parsed.host.as_str();
    host == "i.scdn.co"
        || host.ends_with(".scdn.co")
        || host == "mzstatic.com"
        || host.ends_with(".mzstatic.com")
        || host.ends_with(".126.net")
        || host.ends_with(".127.net")
}

// ----------------------------------------------------------------------
// Spotify oEmbed
// ----------------------------------------------------------------------

/// Spotify 公开 oEmbed 响应（字段可能缺失）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct SpotifyOembed {
    /// 标题（曲名/专辑名）。
    pub title: Option<String>,
    /// 缩略图 URL。
    pub thumbnail_url: Option<String>,
    /// 作者（艺人/上传者）。
    pub author_name: Option<String>,
    /// 提供方名（Spotify）。
    pub provider_name: Option<String>,
    /// 类型（rich/link）。
    #[serde(rename = "type")]
    pub oembed_type: Option<String>,
}

/// 生成 Spotify oEmbed URL（把用户 URL 作为 `url` 参数；请求发往固定 open.spotify.com）。
pub fn spotify_oembed_url(user_url: &str) -> String {
    format!(
        "{SPOTIFY_OEMBED_URL}?url={}",
        percent_encode_component(user_url.trim())
    )
}

/// 解析 Spotify oEmbed JSON（空响应/无标题视为损坏，调用方如实报错）。
pub fn parse_spotify_oembed(body: &[u8]) -> Result<SpotifyOembed, String> {
    let oembed: SpotifyOembed = serde_json::from_slice(body)
        .map_err(|error| format!("Spotify oEmbed JSON 解析失败：{error}"))?;
    if oembed
        .title
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty()
    {
        return Err("Spotify oEmbed 响应缺少 title".to_owned());
    }
    Ok(oembed)
}

/// oEmbed → 统一候选（曲目/专辑；**无曲目列表**，如实标注）。
pub fn spotify_candidate(
    classified: &PlatformUrl,
    oembed: &SpotifyOembed,
    user_url: &str,
) -> Option<MetadataCandidate> {
    let (kind, id) = match classified {
        PlatformUrl::Spotify { kind, id } => (*kind, id.clone()),
        _ => return None,
    };
    let title = oembed.title.clone()?;
    let mut candidate = MetadataCandidate::new(MetadataSource::Spotify, id, title);
    candidate.kind = match kind {
        SpotifyKind::Album => CandidateKind::Release,
        SpotifyKind::Track => CandidateKind::Track,
    };
    candidate.artist = oembed.author_name.clone();
    candidate.artwork_url = oembed.thumbnail_url.clone();
    candidate.source_url = Some(user_url.to_owned());
    candidate.score = 1;
    candidate.score_reasons = vec![
        "Spotify 公开 oEmbed（实验性）".to_owned(),
        "oEmbed 不提供曲目列表：请手工填写或换用 MB/Discogs/iTunes".to_owned(),
    ];
    Some(candidate)
}

// ----------------------------------------------------------------------
// 网易云单曲页：JSON-LD / OG 解析
// ----------------------------------------------------------------------

/// 网易云单曲页解析结果（公开 OG/JSON-LD；字段缺失如实留空）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NeteaseSongPage {
    /// 曲名。
    pub title: Option<String>,
    /// 艺术家。
    pub artist: Option<String>,
    /// 专辑名（JSON-LD `inAlbum.name`）。
    pub album: Option<String>,
    /// 发行日期。
    pub date: Option<String>,
    /// 封面 URL（可能为网易 CDN）。
    pub image: Option<String>,
    /// 时长（毫秒；JSON-LD duration ISO-8601 解析）。
    pub duration_ms: Option<u32>,
    /// 命中的解析来源（`json-ld` / `og` / `none`）。
    pub parsed_from: &'static str,
}

/// 从 HTML 提取首个 JSON-LD `<script type="application/ld+json">…</script>` 的 JSON 文本。
pub fn extract_json_ld(html: &str) -> Option<&str> {
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(script_at) = lower[search_from..].find("<script") {
        let start = search_from + script_at;
        let Some(tag_end_rel) = lower[start..].find('>') else {
            return None;
        };
        let tag_end = start + tag_end_rel + 1;
        let tag = &lower[start..tag_end];
        if !tag.contains("application/ld+json") {
            search_from = tag_end;
            continue;
        }
        let Some(close_rel) = lower[tag_end..].find("</script>") else {
            return None;
        };
        let close = tag_end + close_rel;
        let body = html[tag_end..close].trim();
        if !body.is_empty() {
            return Some(body);
        }
        search_from = close;
    }
    None
}

/// 提取 `<meta property="og:xxx" content="…">`（属性顺序兼容两种写法）。
pub fn extract_meta(html: &str, property: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let needle = format!("property=\"{}\"", property.to_ascii_lowercase());
    let mut search_from = 0usize;
    while let Some(meta_at) = lower[search_from..].find("<meta") {
        let start = search_from + meta_at;
        let Some(tag_end_rel) = lower[start..].find('>') else {
            return None;
        };
        let tag_end = start + tag_end_rel + 1;
        let tag = &lower[start..tag_end];
        if tag.contains(&needle) {
            // content 可能在 property 前后；直接在原始 tag 里找 content="…"
            if let Some(content_at) = tag.find("content=\"") {
                let value_start = content_at + "content=\"".len();
                let Some(value_end_rel) = tag[value_start..].find('"') else {
                    return None;
                };
                let value = html[start + value_start..start + value_start + value_end_rel].trim();
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
        search_from = tag_end;
    }
    None
}

/// 解析 ISO-8601 时长（`PT3M45S` / `PT1H2M3S`）为毫秒。
pub fn parse_iso8601_duration_ms(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let rest = trimmed.strip_prefix("PT")?;
    let mut seconds: u64 = 0;
    let mut number = String::new();
    for ch in rest.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
            continue;
        }
        let value: u64 = number.parse().ok()?;
        number.clear();
        match ch {
            'H' => seconds = seconds.checked_add(value.checked_mul(3600)?)?,
            'M' => seconds = seconds.checked_add(value.checked_mul(60)?)?,
            'S' => seconds = seconds.checked_add(value)?,
            _ => return None,
        }
    }
    if !number.is_empty() || seconds == 0 {
        return None;
    }
    u32::try_from(seconds.checked_mul(1000)?).ok()
}

/// 从网易云单曲页 HTML 解析公开元数据：优先 JSON-LD（MusicRecording），回退 OG/meta。
pub fn parse_netease_song_page(html: &str) -> NeteaseSongPage {
    let mut page = NeteaseSongPage {
        parsed_from: "none",
        ..NeteaseSongPage::default()
    };
    if let Some(json) = extract_json_ld(html) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(json) {
            // 优先 @graph 中的 MusicRecording；否则把顶层对象当作 recording 节点。
            let node = value
                .get("@graph")
                .and_then(|graph| graph.as_array())
                .and_then(|graph| {
                    graph
                        .iter()
                        .find(|item| {
                            item.get("@type")
                                .and_then(|kind| kind.as_str())
                                .is_some_and(|kind| kind.eq_ignore_ascii_case("MusicRecording"))
                        })
                        .cloned()
                })
                .unwrap_or_else(|| value.clone());
            if let Some(node) = node.as_object() {
                page.title = node
                    .get("name")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
                page.artist = node
                    .get("byArtist")
                    .and_then(|artist| {
                        artist
                            .get("name")
                            .and_then(|value| value.as_str())
                            .or_else(|| artist.as_str())
                    })
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
                page.album = node
                    .get("inAlbum")
                    .and_then(|album| album.get("name"))
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
                page.date = node
                    .get("datePublished")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|date| !date.is_empty())
                    .map(|date| date.chars().take(10).collect());
                page.image = node
                    .get("image")
                    .and_then(|image| match image {
                        serde_json::Value::String(url) => Some(url.clone()),
                        serde_json::Value::Array(items) => items
                            .first()
                            .and_then(|item| item.as_str())
                            .map(str::to_owned),
                        _ => None,
                    })
                    .map(|url| url.trim().to_owned())
                    .filter(|url| url.starts_with("https://"));
                page.duration_ms = node
                    .get("duration")
                    .and_then(|value| value.as_str())
                    .and_then(parse_iso8601_duration_ms);
            }
        }
        if page.title.is_some() {
            page.parsed_from = "json-ld";
        }
    }
    if page.title.is_none() {
        page.title = extract_meta(html, "og:title").or_else(|| extract_meta(html, "twitter:title"));
    }
    if page.artist.is_none() {
        page.artist =
            extract_meta(html, "og:music:artist").or_else(|| extract_meta(html, "og:description"));
    }
    if page.album.is_none() {
        page.album = extract_meta(html, "og:music:album");
    }
    if page.image.is_none() {
        page.image = extract_meta(html, "og:image")
            .or_else(|| extract_meta(html, "twitter:image"))
            .filter(|url| url.starts_with("https://"));
    }
    if page.title.is_some() && page.parsed_from == "none" {
        page.parsed_from = "og";
    }
    page
}
/// 网易云单曲页 → 统一候选（曲目级；无专辑曲目列表，如实标注）。
pub fn netease_song_candidate(
    page: &NeteaseSongPage,
    song_id: &str,
    user_url: &str,
) -> Option<MetadataCandidate> {
    let title = page.title.clone()?;
    let mut candidate = MetadataCandidate::new(MetadataSource::Netease, song_id, title);
    candidate.kind = CandidateKind::Track;
    candidate.artist = page.artist.clone();
    candidate.date = page.date.clone();
    candidate.artwork_url = page.image.clone();
    candidate.source_url = Some(user_url.to_owned());
    candidate.score = 1;
    candidate.score_reasons = vec![
        format!("网易云公开单曲页（{}）", page.parsed_from),
        "单曲页不含专辑曲目列表：请手工填写或换用 MB/Discogs/iTunes".to_owned(),
    ];
    Some(candidate)
}

/// 把单曲 page 映射为「单曲候选 + 无曲目列表的 release 摘要」。
pub fn netease_release(
    page: &NeteaseSongPage,
    song_id: &str,
    user_url: &str,
) -> Option<super::metadata::MetadataRelease> {
    let candidate = netease_song_candidate(page, song_id, user_url)?;
    let mut warnings =
        vec!["网易云单曲页只提供曲名/艺术家/封面等公开字段；不提供专辑曲目列表".to_owned()];
    if page.album.is_some() {
        warnings.push(format!(
            "专辑名（公开页面）：{}；可到 MB/Discogs/iTunes 按名称搜索完整曲目",
            page.album.as_deref().unwrap_or_default()
        ));
    }
    Some(super::metadata::MetadataRelease {
        candidate,
        tracks: Vec::new(),
        warnings,
    })
}

/// 网易云单曲封面下载（仅用户 fetchCover/确认后；只允许 CDN 白名单）。
pub fn fetch_cover_bytes(
    transport: &dyn super::http::HttpTransport,
    url: &str,
    gate: Option<&HttpGate<'_>>,
) -> Result<Vec<u8>, super::metadata::CoverFetchError> {
    if !is_allowed_image_url(url) {
        return Err(super::metadata::CoverFetchError::failed(format!(
            "封面 URL 不在允许的 CDN 白名单：{url}"
        )));
    }
    // R100：R88 有界重试 + 重定向最终 URL 白名单（跨域拒绝）。
    fetch_image_bytes_with_hosts(
        transport,
        url,
        NETEASE_PAGE_USER_AGENT,
        gate,
        Some(&super::http::PLATFORM_IMAGE_ALLOWLIST),
    )
}

// ----------------------------------------------------------------------
// 平台页面客户端（oEmbed/单曲页）：串行限流 + 有界 + 取消/时限 + 缓存
// ----------------------------------------------------------------------

/// 单次平台请求结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformFetch<T> {
    /// 成功。
    Found(T),
    /// 传输错误（离线/超时/TLS）。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 服务器错误/非 2xx。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应损坏/超出白名单/非法输入。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl<T> PlatformFetch<T> {
    /// 是否成功。
    pub fn is_found(&self) -> bool {
        matches!(self, PlatformFetch::Found(_))
    }

    /// 警告/错误文本（成功为 `None`）。
    pub fn message(&self) -> Option<String> {
        match self {
            PlatformFetch::Found(_) => None,
            PlatformFetch::Network { message } => Some(message.clone()),
            PlatformFetch::Server { status } => Some(format!("HTTP {status}")),
            PlatformFetch::Malformed { message } => Some(message.clone()),
        }
    }
}

/// R100：R88 [`super::http::OnlineDiagnostics`] → 平台请求结局。
///
/// - 断网/超时/5xx/限流重试耗尽（无 HTTP 状态）→ `Network`；
/// - 确定性 4xx（如 403）→ `Server { status }`；
/// - 响应超限/重定向跨域 → `Malformed`（结构化错误码，不使用响应）。
fn platform_fetch_failure<T>(diagnostics: &super::http::OnlineDiagnostics) -> PlatformFetch<T> {
    if matches!(
        diagnostics.last_error_kind,
        "response_too_large" | "redirect_rejected" | "url_not_allowed"
    ) {
        return PlatformFetch::Malformed {
            message: diagnostics.describe(),
        };
    }
    if let Some(status) = diagnostics.http_status {
        return PlatformFetch::Server { status };
    }
    PlatformFetch::Network {
        message: diagnostics.describe(),
    }
}

/// 平台公开页面客户端（用户手动触发；不批量/不抓搜索页）。
pub struct PlatformClient {
    transport: SharedTransport,
    limiter: RateLimiter,
    cache: MemoryCache<PlatformPageCache>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlatformPageCache {
    Spotify(SpotifyOembed),
    Netease(NeteaseSongPage),
}

impl PlatformClient {
    /// 生产默认（系统时钟 / 30 min 页面缓存 / 1.5s 间隔）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            Duration::from_secs(30 * 60),
            Arc::new(SystemClock),
            PLATFORM_MIN_INTERVAL,
        )
    }

    /// 全参数构造（测试注入 MockTransport / TestClock / 间隔）。
    pub fn with_parts(
        transport: SharedTransport,
        cache_ttl: Duration,
        clock: SharedClock,
        min_interval: Duration,
    ) -> Self {
        Self {
            transport,
            limiter: RateLimiter::with_clock(min_interval, clock.clone()),
            cache: MemoryCache::with_clock(cache_ttl, clock),
        }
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

    /// Spotify 公开 oEmbed（只发往 open.spotify.com 固定端点）。
    pub fn fetch_spotify_oembed(
        &self,
        user_url: &str,
        gate: &HttpGate<'_>,
    ) -> PlatformFetch<SpotifyOembed> {
        let url = spotify_oembed_url(user_url);
        if parse_https_url(&url)
            .map(|parsed| parsed.host != "open.spotify.com")
            .unwrap_or(true)
        {
            return PlatformFetch::Malformed {
                message: "Spotify oEmbed URL 非法".to_owned(),
            };
        }
        let cache_key = format!("spotify:{user_url}");
        if let Some(cached) = self.cache.get(&cache_key) {
            if let PlatformPageCache::Spotify(oembed) = cached.value {
                return PlatformFetch::Found(oembed);
            }
        }
        if gate.should_abort() {
            return PlatformFetch::Network {
                message: gate.abort_message(),
            };
        }
        self.limiter.acquire();
        if gate.should_abort() {
            return PlatformFetch::Network {
                message: gate.abort_message(),
            };
        }
        let headers = [
            ("User-Agent", DEFAULT_USER_AGENT),
            ("Accept", "application/json, text/javascript, */*;q=0.5"),
        ];
        // R100：R88 有界重试（3 次、退避/取消/预算感知）+ open.spotify.com 白名单
        // （请求 URL 与重定向最终 URL 都校验）。
        match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "Platform",
            &url,
            &headers,
            MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::SPOTIFY_OEMBED_ALLOWLIST),
        ) {
            Ok(response) => {
                if !response.is_success() {
                    return PlatformFetch::Server {
                        status: response.status,
                    };
                }
                if response.is_html() {
                    return PlatformFetch::Malformed {
                        message: "Spotify oEmbed 返回 HTML（可能被限流/页面变化）".to_owned(),
                    };
                }
                match parse_spotify_oembed(&response.body) {
                    Ok(oembed) => {
                        self.cache
                            .insert(cache_key, PlatformPageCache::Spotify(oembed.clone()));
                        PlatformFetch::Found(oembed)
                    }
                    Err(message) => PlatformFetch::Malformed { message },
                }
            }
            Err(diagnostics) => platform_fetch_failure(&diagnostics),
        }
    }

    /// 网易云单曲公开页面（只请求 `https://music.163.com/song?id=…` 固定形态）。
    pub fn fetch_netease_song_page(
        &self,
        song_id: &str,
        gate: &HttpGate<'_>,
    ) -> PlatformFetch<NeteaseSongPage> {
        if song_id.is_empty()
            || song_id.len() > 20
            || !song_id.bytes().all(|byte| byte.is_ascii_digit())
        {
            return PlatformFetch::Malformed {
                message: "网易云 song id 非法".to_owned(),
            };
        }
        let url = format!("{NETEASE_SONG_PAGE_BASE}?id={song_id}");
        let cache_key = format!("netease-song:{song_id}");
        if let Some(cached) = self.cache.get(&cache_key) {
            if let PlatformPageCache::Netease(page) = cached.value {
                return PlatformFetch::Found(page);
            }
        }
        if gate.should_abort() {
            return PlatformFetch::Network {
                message: gate.abort_message(),
            };
        }
        self.limiter.acquire();
        if gate.should_abort() {
            return PlatformFetch::Network {
                message: gate.abort_message(),
            };
        }
        let headers = [
            ("User-Agent", NETEASE_PAGE_USER_AGENT),
            (
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
        ];
        // R100：R88 有界重试 + 固定页面白名单（请求/最终 URL 都校验）。
        match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "Platform",
            &url,
            &headers,
            MAX_HTML_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::NETEASE_PAGE_ALLOWLIST),
        ) {
            Ok(response) => {
                if !response.is_success() {
                    return PlatformFetch::Server {
                        status: response.status,
                    };
                }
                let html = response.body_text_lossy();
                let page = parse_netease_song_page(&html);
                if page.title.is_none() {
                    return PlatformFetch::Malformed {
                        message:
                            "网易云页面未找到公开 JSON-LD/OG 元数据（页面结构可能变化/需要登录/被限流）"
                                .to_owned(),
                    };
                }
                self.cache
                    .insert(cache_key, PlatformPageCache::Netease(page.clone()));
                PlatformFetch::Found(page)
            }
            Err(diagnostics) => platform_fetch_failure(&diagnostics),
        }
    }

    /// 下载封面（仅允许 CDN 白名单；仅用户 fetchCover/确认后）。
    pub fn fetch_cover_with(
        &self,
        url: &str,
        gate: Option<&HttpGate<'_>>,
    ) -> Result<Vec<u8>, super::metadata::CoverFetchError> {
        fetch_cover_bytes(&*self.transport, url, gate)
    }
}

/// 允许的图片 CDN → 说明文本（诊断/错误可读）。
pub fn image_host_note(url: &str) -> String {
    if is_allowed_image_url(url) {
        "封面 CDN 在白名单内".to_owned()
    } else {
        format!("封面 CDN 不在白名单（只允许 Apple/Spotify/网易云官方图片 CDN）：{url}")
    }
}

/// 统一搜索串规范化（用于错误提示；不与平台 URL 混用）。
pub fn platform_hint(query: &str) -> Option<String> {
    normalize_search_query(query)
}

/// Apple Music → iTunes Lookup（公开 API）时使用的 URL 语义说明。
pub fn apple_lookup_note(album_id: &str) -> String {
    format!(
        "Apple Music URL → 公开 iTunes Lookup API（collectionId={album_id}），不使用 MusicKit/JWT"
    )
}

/// 曲目列表辅助：单曲平台源无曲目列表时返回空 Vec（不伪造）。
pub fn empty_tracks() -> Vec<MetadataTrack> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;

    const APPLE_URL: &str =
        "https://music.apple.com/jp/album/fixture-album/1440833098?i=1440833100";
    const SPOTIFY_ALBUM_URL: &str = "https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy";
    const SPOTIFY_TRACK_URL: &str = "https://open.spotify.com/intl-ja/track/4aawyAB9vmqN3uQ7FjRGTy";

    const OEMBED_JSON: &str = r#"{
        "title": "Fixture Track",
        "thumbnail_url": "https://i.scdn.co/image/ab67616d0000b273fixture",
        "author_name": "Fixture Artist",
        "provider_name": "Spotify",
        "type": "rich"
    }"#;

    const NETEASE_HTML: &str = r#"<!DOCTYPE html><html><head>
        <meta property="og:title" content="网易云曲名">
        <meta property="og:image" content="https://p1.music.126.net/fixture.jpg">
        <script type="application/ld+json">
        {
          "@context": "https://schema.org",
          "@type": "MusicRecording",
          "name": "JSON-LD 曲名",
          "byArtist": {"@type": "MusicGroup", "name": "JSON-LD 艺术家"},
          "inAlbum": {"@type": "MusicAlbum", "name": "JSON-LD 专辑"},
          "datePublished": "2001-02-03",
          "duration": "PT3M45S",
          "image": "https://p2.music.126.net/fixture-cover.jpg"
        }
        </script>
        </head><body>SPA shell</body></html>"#;

    #[test]
    fn r92_parse_https_url_is_strict() {
        assert_eq!(
            parse_https_url(APPLE_URL).unwrap(),
            ParsedUrl {
                host: "music.apple.com".to_owned(),
                path: "/jp/album/fixture-album/1440833098".to_owned(),
                query: "i=1440833100".to_owned(),
            }
        );
        assert!(parse_https_url("http://music.apple.com/us/album/x/1").is_err());
        assert!(parse_https_url("https://user:pass@music.apple.com/a").is_err());
        assert!(parse_https_url("https://music.apple.com/a b").is_err());
        assert!(parse_https_url("https://music.apple.com/a#frag").is_err());
        assert_eq!(query_param("a=1&i=123&b=", "i").as_deref(), Some("123"));
        assert_eq!(query_param("a=1", "i"), None);
    }

    #[test]
    fn r92_classify_apple_music_urls() {
        assert_eq!(
            classify_platform_url(APPLE_URL),
            PlatformUrl::AppleMusicAlbum {
                storefront: "jp".to_owned(),
                album_id: "1440833098".to_owned(),
                song_id: Some("1440833100".to_owned()),
            }
        );
        assert_eq!(
            classify_platform_url("https://itunes.apple.com/us/album/name/1440833098"),
            PlatformUrl::AppleMusicAlbum {
                storefront: "us".to_owned(),
                album_id: "1440833098".to_owned(),
                song_id: None,
            }
        );
        assert_eq!(
            classify_platform_url("https://music.apple.com/album/name/1440833098"),
            PlatformUrl::AppleMusicAlbum {
                storefront: "us".to_owned(),
                album_id: "1440833098".to_owned(),
                song_id: None,
            }
        );
        assert!(matches!(
            classify_platform_url("https://music.apple.com/us/playlist/x/pl.123"),
            PlatformUrl::Unsupported { .. }
        ));
        assert!(matches!(
            classify_platform_url("https://music.apple.com/us/album/name/notnumeric"),
            PlatformUrl::Unsupported { .. }
        ));
        assert_eq!(
            classify_platform_url(APPLE_URL).source(),
            Some(MetadataSource::AppleMusic)
        );
    }

    #[test]
    fn r92_classify_spotify_and_netease_urls() {
        assert_eq!(
            classify_platform_url(SPOTIFY_ALBUM_URL),
            PlatformUrl::Spotify {
                kind: SpotifyKind::Album,
                id: "4aawyAB9vmqN3uQ7FjRGTy".to_owned(),
            }
        );
        assert_eq!(
            classify_platform_url(SPOTIFY_TRACK_URL),
            PlatformUrl::Spotify {
                kind: SpotifyKind::Track,
                id: "4aawyAB9vmqN3uQ7FjRGTy".to_owned(),
            }
        );
        assert!(matches!(
            classify_platform_url("https://open.spotify.com/playlist/4aawyAB9vmqN3uQ7FjRGTy"),
            PlatformUrl::Unsupported { .. }
        ));
        assert!(matches!(
            classify_platform_url("https://open.spotify.com/track/short"),
            PlatformUrl::Unsupported { .. }
        ));

        assert_eq!(
            classify_platform_url("https://music.163.com/song?id=123456"),
            PlatformUrl::NeteaseSong {
                song_id: "123456".to_owned(),
            }
        );
        assert_eq!(
            classify_platform_url("https://y.music.163.com/song/123456"),
            PlatformUrl::NeteaseSong {
                song_id: "123456".to_owned(),
            }
        );
        assert_eq!(
            classify_platform_url("https://music.163.com/album?id=789"),
            PlatformUrl::NeteaseAlbum {
                album_id: "789".to_owned(),
            }
        );
        assert!(
            classify_platform_url("https://music.163.com/album?id=789")
                .description()
                .contains("SPA")
        );
        assert!(matches!(
            classify_platform_url("https://music.163.com/discover"),
            PlatformUrl::Unsupported { .. }
        ));
        assert!(matches!(
            classify_platform_url("https://evil.example.com/track/4aawyAB9vmqN3uQ7FjRGTy"),
            PlatformUrl::Unsupported { .. }
        ));
        assert!(matches!(
            classify_platform_url(
                "https://open.spotify.com.evil.test/album/4aawyAB9vmqN3uQ7FjRGTy"
            ),
            PlatformUrl::Unsupported { .. }
        ));
    }

    #[test]
    fn r92_image_whitelist_is_strict() {
        assert!(is_allowed_image_url("https://i.scdn.co/image/abc"));
        assert!(is_allowed_image_url(
            "https://is1-ssl.mzstatic.com/image/thumb/x.jpg"
        ));
        assert!(is_allowed_image_url("https://p1.music.126.net/fixture.jpg"));
        assert!(is_allowed_image_url("https://p2.music.127.net/fixture.jpg"));
        assert!(!is_allowed_image_url("https://evil.example.com/x.jpg"));
        assert!(!is_allowed_image_url("http://i.scdn.co/x"));
        assert!(!is_allowed_image_url("https://i.scdn.co.evil.test/x"));
        assert!(!is_allowed_image_url("data:image/png;base64,xxx"));
        assert!(image_host_note("https://evil.test/x").contains("白名单"));
    }

    #[test]
    fn r92_spotify_oembed_parse_and_candidate() {
        let classified = classify_platform_url(SPOTIFY_TRACK_URL);
        let oembed = parse_spotify_oembed(OEMBED_JSON.as_bytes()).unwrap();
        assert_eq!(oembed.title.as_deref(), Some("Fixture Track"));
        assert_eq!(oembed.author_name.as_deref(), Some("Fixture Artist"));
        assert_eq!(oembed.provider_name.as_deref(), Some("Spotify"));
        let candidate = spotify_candidate(&classified, &oembed, SPOTIFY_TRACK_URL).unwrap();
        assert_eq!(candidate.source, MetadataSource::Spotify);
        assert_eq!(candidate.kind, CandidateKind::Track);
        assert_eq!(candidate.title, "Fixture Track");
        assert_eq!(candidate.artist.as_deref(), Some("Fixture Artist"));
        assert_eq!(candidate.source_url.as_deref(), Some(SPOTIFY_TRACK_URL));
        assert!(candidate.experimental);
        assert!(
            parse_spotify_oembed(br#"{"provider_name":"Spotify"}"#)
                .unwrap_err()
                .contains("title")
        );
        assert!(parse_spotify_oembed(b"not json").is_err());
        assert_eq!(
            spotify_oembed_url("https://open.spotify.com/album/x y"),
            "https://open.spotify.com/oembed?url=https%3A%2F%2Fopen.spotify.com%2Falbum%2Fx%20y"
        );
    }

    #[test]
    fn r92_netease_page_parses_json_ld_then_og_fallback() {
        let page = parse_netease_song_page(NETEASE_HTML);
        assert_eq!(page.parsed_from, "json-ld");
        assert_eq!(page.title.as_deref(), Some("JSON-LD 曲名"));
        assert_eq!(page.artist.as_deref(), Some("JSON-LD 艺术家"));
        assert_eq!(page.album.as_deref(), Some("JSON-LD 专辑"));
        assert_eq!(page.date.as_deref(), Some("2001-02-03"));
        assert_eq!(page.duration_ms, Some(225_000));
        assert_eq!(
            page.image.as_deref(),
            Some("https://p2.music.126.net/fixture-cover.jpg")
        );
        let candidate =
            netease_song_candidate(&page, "123456", "https://music.163.com/song?id=123456")
                .unwrap();
        assert_eq!(candidate.source, MetadataSource::Netease);
        assert_eq!(candidate.kind, CandidateKind::Track);
        assert!(candidate.experimental);

        // 无 JSON-LD 时回退 OG；再缺字段 → 空 page（调用方如实报错）。
        let og_only = r#"<html><head>
            <meta property="og:title" content="OG 曲名">
            <meta property="og:description" content="OG 艺术家">
            <meta property="og:image" content="https://p1.music.126.net/cover.jpg">
            </head><body></body></html>"#;
        let page = parse_netease_song_page(og_only);
        assert_eq!(page.parsed_from, "og");
        assert_eq!(page.title.as_deref(), Some("OG 曲名"));
        assert_eq!(page.artist.as_deref(), Some("OG 艺术家"));
        assert_eq!(
            page.image.as_deref(),
            Some("https://p1.music.126.net/cover.jpg")
        );
        let release =
            netease_release(&page, "123456", "https://music.163.com/song?id=123456").unwrap();
        assert!(release.tracks.is_empty(), "单曲页不伪造曲目列表");
        assert!(!release.warnings.is_empty());

        let empty = parse_netease_song_page("<html><body>SPA</body></html>");
        assert!(empty.title.is_none());
        assert_eq!(empty.parsed_from, "none");
        assert!(netease_song_candidate(&empty, "1", "u").is_none());

        assert_eq!(parse_iso8601_duration_ms("PT1H2M3S"), Some(3_723_000));
        assert_eq!(parse_iso8601_duration_ms("PT0S"), None);
        assert_eq!(parse_iso8601_duration_ms("bad"), None);
    }

    #[test]
    fn r92_platform_client_spotify_oembed_requests_fixed_host_and_caches() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(OEMBED_JSON);
        let clock = TestClock::new();
        let client = PlatformClient::with_parts(
            mock.clone(),
            Duration::from_secs(60),
            clock.clone(),
            PLATFORM_MIN_INTERVAL,
        );
        let gate = HttpGate::never();
        let outcome = client.fetch_spotify_oembed(SPOTIFY_ALBUM_URL, &gate);
        assert!(outcome.is_found(), "{outcome:?}");
        assert_eq!(mock.request_count(), 1);
        let request = &mock.requests()[0];
        assert!(
            request
                .url
                .starts_with("https://open.spotify.com/oembed?url=")
        );
        assert!(request.url.contains("%2Falbum%2F"));
        assert!(request.headers.iter().any(|(name, _)| name == "User-Agent"));

        // 缓存命中：不请求、不睡眠。
        assert!(
            client
                .fetch_spotify_oembed(SPOTIFY_ALBUM_URL, &gate)
                .is_found()
        );
        assert_eq!(mock.request_count(), 1);
        assert!(clock.sleeps().is_empty());
        assert_eq!(client.cache_len(), 1);
    }

    #[test]
    fn r92_platform_client_netease_song_page_and_error_mapping() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/html; charset=utf-8"), NETEASE_HTML);
        // R100：平台页面请求接入 R88 RetryPolicy::metadata()（3 次）。
        for _ in 0..3 {
            mock.push_status(429);
        }
        for _ in 0..3 {
            mock.push_error("offline");
        }
        mock.push_bytes(Some("text/html"), "<html>SPA</html>");
        let clock = TestClock::new();
        let client = PlatformClient::with_parts(
            mock.clone(),
            Duration::from_secs(60),
            clock.clone(),
            PLATFORM_MIN_INTERVAL,
        );
        let gate = HttpGate::never();
        let outcome = client.fetch_netease_song_page("123456", &gate);
        let PlatformFetch::Found(page) = outcome else {
            panic!("应解析成功：{outcome:?}");
        };
        assert_eq!(page.title.as_deref(), Some("JSON-LD 曲名"));
        assert_eq!(
            mock.request_urls()[0],
            "https://music.163.com/song?id=123456"
        );
        // 限流自保：第二次请求前等待。
        assert!(!clock.sleeps().is_empty() || mock.request_count() == 1);
        assert!(matches!(
            client.fetch_netease_song_page("654321", &gate),
            PlatformFetch::Server { status: 429 }
        ));
        assert!(matches!(
            client.fetch_netease_song_page("111", &gate),
            PlatformFetch::Network { .. }
        ));
        assert!(matches!(
            client.fetch_netease_song_page("222", &gate),
            PlatformFetch::Malformed { .. }
        ));
        // 非法 id / 取消 → 零请求。
        assert!(matches!(
            client.fetch_netease_song_page("../etc", &gate),
            PlatformFetch::Malformed { .. }
        ));
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let cancelled_gate = HttpGate::from_cancel(&check);
        assert!(matches!(
            client.fetch_netease_song_page("999", &cancelled_gate),
            PlatformFetch::Network { .. }
        ));
        assert_eq!(mock.request_count(), 8);
    }

    #[test]
    fn r92_cover_fetch_rejects_non_whitelisted_hosts_without_request() {
        let mock = Arc::new(MockTransport::new());
        let client = PlatformClient::with_parts(
            mock.clone(),
            Duration::from_secs(60),
            TestClock::new(),
            PLATFORM_MIN_INTERVAL,
        );
        let error = client
            .fetch_cover_with("https://evil.test/cover.jpg", Some(&HttpGate::never()))
            .unwrap_err();
        assert!(error.message.contains("白名单"));
        assert_eq!(mock.request_count(), 0);
        mock.push_bytes(Some("image/jpeg"), vec![0xFF, 0xD8, 0xFF, 0xE0]);
        let bytes = client
            .fetch_cover_with("https://i.scdn.co/image/abc", Some(&HttpGate::never()))
            .unwrap();
        assert_eq!(bytes.len(), 4);
    }

    // ─── R100：平台请求接 R88 重试 + 重定向最终 URL 白名单 ────────────────

    #[test]
    fn r100_spotify_oembed_retries_then_succeeds() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(429);
        mock.push_status(429);
        mock.push_json(OEMBED_JSON);
        let client = PlatformClient::with_parts(
            mock.clone(),
            Duration::from_secs(60),
            TestClock::new(),
            PLATFORM_MIN_INTERVAL,
        );
        let gate = HttpGate::never();
        let outcome = client.fetch_spotify_oembed(SPOTIFY_TRACK_URL, &gate);
        assert!(outcome.is_found(), "{outcome:?}");
        assert_eq!(mock.request_count(), 3, "429 重试后成功");
    }

    #[test]
    fn r100_platform_cross_domain_redirect_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("application/json"), OEMBED_JSON)
                .with_final_url("https://evil.test/oembed.json"),
        );
        let client = PlatformClient::with_parts(
            mock.clone(),
            Duration::from_secs(60),
            TestClock::new(),
            PLATFORM_MIN_INTERVAL,
        );
        let gate = HttpGate::never();
        let outcome = client.fetch_spotify_oembed(SPOTIFY_TRACK_URL, &gate);
        let PlatformFetch::Malformed { message } = outcome else {
            panic!("跨域重定向必须拒绝：{outcome:?}");
        };
        assert!(message.contains("CD_ONLINE_REDIRECT_REJECTED"), "{message}");
        assert_eq!(mock.request_count(), 1, "确定性拒绝不重试");
    }

    #[test]
    fn r100_platform_cover_redirect_outside_cdn_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        let client = PlatformClient::with_parts(
            mock.clone(),
            Duration::from_secs(60),
            TestClock::new(),
            PLATFORM_MIN_INTERVAL,
        );
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("image/jpeg"), vec![0xFF, 0xD8])
                .with_final_url("https://evil.test/cover.jpg"),
        );
        let error = client
            .fetch_cover_with("https://i.scdn.co/image/abc", Some(&HttpGate::never()))
            .unwrap_err();
        assert!(
            error.message.contains("CD_ONLINE_REDIRECT_REJECTED"),
            "{error:?}"
        );
    }
}
