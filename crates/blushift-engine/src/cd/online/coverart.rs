//! Cover Art Archive（CAA）封面客户端：release JSON → front/1200 缩略图 → 图片字节。
//!
//! ## 协议（依据 r8 P1.4 + CAA 官方 API 文档）
//!
//! - `GET https://coverartarchive.org/release/{mbid}/` 返回 JSON
//!   （服务器通常会 307 到 `index.json`，ureq 自动跟随）：
//!   `images[]` 每项含 `front/back/types/comment/approved/image/thumbnails`；
//! - 缩略图 key：`250` / `500` / `1200`（旧别名 `small`(250) / `large`(500)）；
//!   任务要求优先取 **front/1200**，本模块顺序为 `1200 → large → 500 → 250 → image`；
//! - `404` = 该 release 无封面（**不是错误**）；
//! - 图片字节要校验魔数（JPEG/PNG/GIF/WebP）：archive.org 出错时会返回 200 +
//!   HTML 错误页，必须识别为坏数据而不是当封面写进 FLAC；
//! - 结果与图片字节都缓存（key = release MBID / 图片 URL），避免重复下载与热链。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::cache::MemoryCache;
use super::clock::{SharedClock, SystemClock};
use super::http::SharedTransport;
use super::{DEFAULT_CACHE_TTL, DEFAULT_USER_AGENT};

/// Cover Art Archive 基地址。
pub const CAA_BASE_URL: &str = "https://coverartarchive.org";
/// 请求 Accept 头：图片下载时声明可接受图片类型。
pub const CAA_IMAGE_ACCEPT: &str = "image/jpeg, image/png, image/*;q=0.8";

// 最多保留 8 张、32 MiB 图片字节。更大的封面仍按下载上限交付。
const IMAGE_CACHE_CAPACITY: usize = 8;
const IMAGE_CACHE_MAX_ENTRY_BYTES: usize = 4 * 1024 * 1024;

/// release 封面 JSON 查询 URL（注意末尾 `/`，CAA 会 307 到 `index.json`）。
pub fn release_lookup_url(release_mbid: &str) -> String {
    format!("{CAA_BASE_URL}/release/{release_mbid}/")
}

/// 反序列化 CAA 图片 id：真实 API 返回**整数**（如 `12345`），旧文档/测试里是字符串；
/// 这里同时接受 integer/string/null，统一存成 `Option<String>`。
fn de_opt_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    use std::fmt;

    struct IdVisitor;

    impl<'de> Visitor<'de> for IdVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("null, integer or string Cover Art Archive image id")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(value.to_string()))
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(value.to_string()))
        }

        fn visit_u128<E>(self, value: u128) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(value.to_string()))
        }

        fn visit_i128<E>(self, value: i128) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(value.to_string()))
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(value.to_owned()))
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(value))
        }
    }

    deserializer.deserialize_any(IdVisitor)
}

/// CAA `images[]` 中的一张图。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct CaaImage {
    /// 图片 id（CAA 实际返回整数，兼容字符串；缺失为 None）。
    #[serde(default, deserialize_with = "de_opt_id")]
    pub id: Option<String>,
    /// 是否 front（官方标记）。
    pub front: bool,
    /// 是否 back。
    pub back: bool,
    /// 类型标签（Front / Back / Booklet / Medium …）。
    pub types: Vec<String>,
    /// 备注。
    pub comment: Option<String>,
    /// 是否已审核。
    pub approved: bool,
    /// 原图 URL。
    pub image: String,
    /// 缩略图 URL（key：`250`/`500`/`1200`，旧别名 `small`/`large`）。
    pub thumbnails: HashMap<String, String>,
}

impl CaaImage {
    /// 是否 front：官方 `front` 标记或 `types` 含 Front（大小写不敏感）。
    pub fn is_front(&self) -> bool {
        self.front
            || self
                .types
                .iter()
                .any(|kind| kind.eq_ignore_ascii_case("front"))
    }

    /// 1200px 缩略图 URL（任务要求的首选尺寸）。
    pub fn thumbnail_1200(&self) -> Option<&str> {
        self.thumbnails.get("1200").map(String::as_str)
    }

    /// 偏好 URL：`1200 → large → 500 → 250 → small → image`。
    ///
    /// 返回空串只可能出现在 JSON 缺字段的异常数据上；调用方应回退到
    /// [`CaaImage::image`]。
    pub fn preferred_url(&self) -> &str {
        for key in ["1200", "large", "500", "250", "small"] {
            if let Some(url) = self.thumbnails.get(key) {
                if !url.is_empty() {
                    return url;
                }
            }
        }
        &self.image
    }
}

/// CAA release JSON 响应。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct CaaResponse {
    /// 该 release 的图片列表。
    pub images: Vec<CaaImage>,
    /// release MBID（响应冗余字段）。
    pub release: Option<String>,
}

/// 一个 release 的封面集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaaRelease {
    /// release MBID。
    pub release_mbid: String,
    /// 全部图片。
    pub images: Vec<CaaImage>,
}

impl CaaRelease {
    /// 选出 front 图：优先已审核（`approved`）的 front，其次任意 front。
    pub fn front_image(&self) -> Option<&CaaImage> {
        select_front_image(&self.images)
    }

    /// front/1200 封面 URL（CAA 无 front 图时返回 `None`）。
    pub fn front_cover_url(&self) -> Option<&str> {
        self.front_image().map(CaaImage::preferred_url)
    }
}

/// 从图片列表中选 front：优先已审核 front，其次任意 front；没有 front 返回 `None`。
pub fn select_front_image(images: &[CaaImage]) -> Option<&CaaImage> {
    let fronts: Vec<&CaaImage> = images.iter().filter(|image| image.is_front()).collect();
    if fronts.is_empty() {
        return None;
    }
    fronts
        .iter()
        .find(|image| image.approved)
        .copied()
        .or_else(|| fronts.first().copied())
}

/// 解析 CAA release JSON。
pub fn parse_caa_response(body: &[u8], release_mbid: &str) -> Result<CaaRelease, String> {
    let raw: CaaResponse =
        serde_json::from_slice(body).map_err(|error| format!("CAA JSON 解析失败：{error}"))?;
    Ok(CaaRelease {
        release_mbid: release_mbid.to_owned(),
        images: raw.images,
    })
}

/// 判断字节是否常见图片魔数（JPEG/PNG/GIF/WebP）。
///
/// CAA 的图片实际托管在 archive.org，出错时可能返回 200 + HTML；写 FLAC
/// PICTURE block 前必须确认是图片，否则会产出坏封面。
pub fn is_image_bytes(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true; // JPEG SOI
    }
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        return true; // PNG
    }
    if bytes.starts_with(b"GIF8") {
        return true; // GIF87a/89a
    }
    bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

/// CAA 查询结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaaLookup {
    /// 拿到图片列表（可能为空）。
    Found(CaaRelease),
    /// 该 release 无封面（404 / 空图片列表 / 无 front 图）。
    NoCover,
    /// 传输错误（离线/超时/TLS）：未获取。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 非 2xx/404 状态（5xx/429…）。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// JSON 损坏。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl std::fmt::Display for CaaLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaaLookup::Found(release) => {
                write!(f, "CAA 找到 {} 张图片", release.images.len())
            }
            CaaLookup::NoCover => write!(f, "CAA 无封面（404/空列表）"),
            CaaLookup::Network { message } => write!(f, "CAA 网络错误：{message}"),
            CaaLookup::Server { status } => write!(f, "CAA 服务器错误 HTTP {status}"),
            CaaLookup::Malformed { message } => write!(f, "CAA 响应损坏：{message}"),
        }
    }
}

/// 封面下载结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverFetch {
    /// 下载成功（已通过图片魔数校验）。
    Fetched {
        /// 图片字节。
        bytes: Vec<u8>,
        /// 实际下载 URL（1200 缩略图或原图）。
        url: String,
        /// release MBID。
        release_mbid: String,
    },
    /// 该 release 无 front 封面（404 / 空列表 / 无 front 图）。
    NoCover,
    /// 传输错误（离线/超时/TLS）。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 服务器错误（5xx/429/404 之外的 4xx）。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// JSON 损坏或图片字节不是合法图片。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl CoverFetch {
    /// 是否成功拿到图片字节。
    pub fn is_fetched(&self) -> bool {
        matches!(self, CoverFetch::Fetched { .. })
    }

    /// 借用图片字节（成功时）。
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            CoverFetch::Fetched { bytes, .. } => Some(bytes),
            _ => None,
        }
    }
}

/// Cover Art Archive 在线客户端。
///
/// - release JSON 与图片字节都缓存（默认 24 h），key 分别 = MBID / 图片 URL；
/// - 请求带 User-Agent（CAA 无官方速率限制，但要求缓存/不热链，本模块默认
///   缓存，符合要求）；
/// - `404` 一律视为 [`CaaLookup::NoCover`] / [`CoverFetch::NoCover`]，不是错误。
pub struct CoverArtClient {
    transport: SharedTransport,
    user_agent: String,
    cache: MemoryCache<CaaLookup>,
    image_cache: MemoryCache<Arc<[u8]>>,
}

impl CoverArtClient {
    /// 生产默认（系统时钟 / 24h 缓存）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            DEFAULT_USER_AGENT,
            DEFAULT_CACHE_TTL,
            Arc::new(SystemClock),
        )
    }

    /// 全参数构造（测试注入 MockTransport / TestClock）。
    pub fn with_parts(
        transport: SharedTransport,
        user_agent: impl Into<String>,
        cache_ttl: Duration,
        clock: SharedClock,
    ) -> Self {
        Self {
            transport,
            user_agent: user_agent.into(),
            cache: MemoryCache::with_clock(cache_ttl, clock.clone()),
            image_cache: MemoryCache::with_clock(cache_ttl, clock)
                .with_capacity(IMAGE_CACHE_CAPACITY),
        }
    }

    /// 当前 User-Agent。
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// 清空所有缓存（release JSON + 图片字节）。
    pub fn clear_cache(&self) {
        self.cache.clear();
        self.image_cache.clear();
    }

    /// 查询一个 release 的封面列表（带缓存）。
    ///
    /// 兼容入口：不取消、无时限、不使用过期缓存回退。
    pub fn lookup(&self, release_mbid: &str) -> CaaLookup {
        self.lookup_with(release_mbid, &super::http::HttpGate::never())
            .0
    }

    /// 可取消/有时限、且带离线过期缓存回退的封面列表查询。
    ///
    /// 返回值第二个元素 `Some(age)` 表示结果为**网络失败后回退的过期缓存**，
    /// 调用方必须写 warning/log。
    pub fn lookup_with(
        &self,
        release_mbid: &str,
        gate: &super::http::HttpGate<'_>,
    ) -> (CaaLookup, Option<Duration>) {
        if release_mbid.is_empty() {
            return (
                CaaLookup::Malformed {
                    message: "release MBID 为空".to_owned(),
                },
                None,
            );
        }
        if let Some(cached) = self.cache.get(release_mbid) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.offline_fallback(
                release_mbid,
                CaaLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }

        let url = release_lookup_url(release_mbid);
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", "application/json"),
        ];
        let outcome = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "CAA",
            &url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::COVER_ART_ARCHIVE_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    CaaLookup::NoCover
                } else if response.is_success() {
                    if response.is_html() {
                        CaaLookup::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_owned(),
                        }
                    } else {
                        match parse_caa_response(&response.body, release_mbid) {
                            Ok(release) if release.images.is_empty() => CaaLookup::NoCover,
                            Ok(release) => CaaLookup::Found(release),
                            Err(message) => CaaLookup::Malformed { message },
                        }
                    }
                } else {
                    CaaLookup::Server {
                        status: response.status,
                    }
                }
            }
            // R88/R100：响应体超限/重定向被拒绝是确定性协议错误（不重试）。
            Err(diagnostics)
                if matches!(
                    diagnostics.last_error_kind,
                    "response_too_large" | "redirect_rejected" | "url_not_allowed"
                ) =>
            {
                CaaLookup::Malformed {
                    message: diagnostics.describe(),
                }
            }
            // R88：网络/超时/5xx 重试耗尽 → 可复制诊断（分类 + attempts/host/url）。
            Err(diagnostics) => CaaLookup::Network {
                message: diagnostics.describe(),
            },
        };

        if matches!(outcome, CaaLookup::Found(_) | CaaLookup::NoCover) {
            self.cache.insert(release_mbid.to_owned(), outcome.clone());
            return (outcome, None);
        }
        match outcome {
            CaaLookup::Network { .. } | CaaLookup::Server { .. } => {
                self.offline_fallback(release_mbid, outcome)
            }
            other => (other, None),
        }
    }

    /// 网络/服务器失败时的过期缓存回退（没有缓存则原样返回失败结局）。
    fn offline_fallback(
        &self,
        release_mbid: &str,
        outcome: CaaLookup,
    ) -> (CaaLookup, Option<Duration>) {
        match self.cache.get_ignore_ttl(release_mbid) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }

    /// 查询 front 封面 URL（不下载；无 front 图返回 `None`）。
    pub fn front_cover_url(&self, release_mbid: &str) -> Option<String> {
        match self.lookup(release_mbid) {
            CaaLookup::Found(release) => release.front_cover_url().map(str::to_owned),
            _ => None,
        }
    }

    /// 查询并下载 front/1200 封面，返回详细结局（离线/无封面可区分）。
    ///
    /// 兼容入口：不取消、无时限、不使用过期缓存回退。
    pub fn fetch_front_cover(&self, release_mbid: &str) -> CoverFetch {
        self.fetch_front_cover_with(release_mbid, &super::http::HttpGate::never())
            .0
    }

    /// 可取消/有时限、且带离线过期缓存回退的封面下载。
    ///
    /// 返回值第二个元素 `Some(age)` 表示结果为**网络失败后回退的过期缓存**
    /// （release JSON 或图片字节任一来自过期缓存），调用方必须写 warning/log。
    pub fn fetch_front_cover_with(
        &self,
        release_mbid: &str,
        gate: &super::http::HttpGate<'_>,
    ) -> (CoverFetch, Option<Duration>) {
        let (lookup, lookup_stale) = self.lookup_with(release_mbid, gate);
        let release = match lookup {
            CaaLookup::Found(release) => release,
            CaaLookup::NoCover => return (CoverFetch::NoCover, lookup_stale),
            CaaLookup::Network { message } => return (CoverFetch::Network { message }, None),
            CaaLookup::Server { status } => return (CoverFetch::Server { status }, None),
            CaaLookup::Malformed { message } => return (CoverFetch::Malformed { message }, None),
        };

        let Some(url) = release.front_cover_url() else {
            return (CoverFetch::NoCover, lookup_stale);
        };
        let url = url.to_owned();

        if let Some(cached) = self.image_cache.get(&url) {
            return (
                CoverFetch::Fetched {
                    bytes: cached.value.to_vec(),
                    url,
                    release_mbid: release.release_mbid,
                },
                lookup_stale,
            );
        }
        if gate.should_abort() {
            return self.image_offline_fallback(
                &url,
                release.release_mbid,
                lookup_stale,
                CoverFetch::Network {
                    message: gate.abort_message(),
                },
            );
        }

        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", CAA_IMAGE_ACCEPT),
        ];
        match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "CAA",
            &url,
            &headers,
            super::http::MAX_COVER_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::COVER_ART_ARCHIVE_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    (CoverFetch::NoCover, lookup_stale)
                } else if !response.is_success() {
                    (
                        CoverFetch::Server {
                            status: response.status,
                        },
                        lookup_stale,
                    )
                } else if !is_image_bytes(&response.body) {
                    (
                        CoverFetch::Malformed {
                            message: format!(
                                "图片 URL 返回的不是图片（{} 字节，content-type={:?}）",
                                response.body.len(),
                                response.content_type
                            ),
                        },
                        lookup_stale,
                    )
                } else {
                    if response.body.len() <= IMAGE_CACHE_MAX_ENTRY_BYTES {
                        self.image_cache
                            .insert(url.clone(), Arc::from(response.body.as_slice()));
                    } else {
                        self.image_cache.remove(&url);
                    }
                    (
                        CoverFetch::Fetched {
                            bytes: response.body,
                            url,
                            release_mbid: release.release_mbid,
                        },
                        lookup_stale,
                    )
                }
            }
            // R88/R100：响应体超限/重定向被拒绝是确定性协议错误（不重试）。
            Err(diagnostics)
                if matches!(
                    diagnostics.last_error_kind,
                    "response_too_large" | "redirect_rejected" | "url_not_allowed"
                ) =>
            {
                (
                    CoverFetch::Malformed {
                        message: diagnostics.describe(),
                    },
                    lookup_stale,
                )
            }
            // R88：网络/超时/5xx 重试耗尽 → 可复制诊断；保留过期图片缓存回退。
            Err(diagnostics) => self.image_offline_fallback(
                &url,
                release.release_mbid,
                lookup_stale,
                CoverFetch::Network {
                    message: diagnostics.describe(),
                },
            ),
        }
    }

    /// 图片下载网络失败时的过期图片缓存回退。
    ///
    /// 图片按 URL 缓存（同一 URL 的字节稳定），网络失败时回退旧字节并保留
    /// release JSON 阶段可能已产生的过期缓存年龄标记。
    fn image_offline_fallback(
        &self,
        url: &str,
        release_mbid: String,
        lookup_stale: Option<Duration>,
        outcome: CoverFetch,
    ) -> (CoverFetch, Option<Duration>) {
        match self.image_cache.get_ignore_ttl(url) {
            Some(stale) => (
                CoverFetch::Fetched {
                    bytes: stale.value.to_vec(),
                    url: url.to_owned(),
                    release_mbid,
                },
                Some(stale.age.max(lookup_stale.unwrap_or_default())),
            ),
            None => (outcome, lookup_stale),
        }
    }

    /// 任务书要求的字节接口：成功返回 `Some(图片字节)`，**无封面或任何失败
    /// 都返回 `None`**（调用方拿不到原因时用 [`CoverArtClient::fetch_front_cover`]）。
    pub fn fetch_front_cover_bytes(&self, release_mbid: &str) -> Option<Vec<u8>> {
        match self.fetch_front_cover(release_mbid) {
            CoverFetch::Fetched { bytes, .. } => Some(bytes),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;

    const CAA_JSON: &str = r#"{
        "images": [
            {
                "id": "back-1",
                "front": false,
                "back": true,
                "types": ["Back"],
                "comment": "",
                "approved": true,
                "image": "https://coverartarchive.org/release/mbid-1/back.jpg",
                "thumbnails": {"250": "https://coverartarchive.org/back-250.jpg", "1200": "https://coverartarchive.org/back-1200.jpg"}
            },
            {
                "id": "front-1",
                "front": true,
                "back": false,
                "types": ["Front"],
                "comment": "Front cover",
                "approved": true,
                "image": "https://coverartarchive.org/release/mbid-1/front.jpg",
                "thumbnails": {"250": "https://coverartarchive.org/front-250.jpg", "500": "https://coverartarchive.org/front-500.jpg", "1200": "https://coverartarchive.org/front-1200.jpg"}
            }
        ],
        "release": "mbid-1"
    }"#;

    const JPEG_BYTES: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];

    fn mock_client(mock: Arc<MockTransport>, clock: Arc<TestClock>) -> CoverArtClient {
        CoverArtClient::with_parts(
            mock,
            "Blushift-test/0.1 (https://example.test)",
            Duration::from_secs(60),
            clock,
        )
    }

    #[test]
    fn release_url_has_trailing_slash() {
        assert_eq!(
            release_lookup_url("b6c2b7c7-0000-0000-0000-000000000001"),
            "https://coverartarchive.org/release/b6c2b7c7-0000-0000-0000-000000000001/"
        );
    }

    #[test]
    fn parse_selects_front_image_and_1200_thumbnail() {
        let release = parse_caa_response(CAA_JSON.as_bytes(), "mbid-1").unwrap();
        assert_eq!(release.release_mbid, "mbid-1");
        assert_eq!(release.images.len(), 2);

        let front = release.front_image().expect("应有 front 图");
        assert_eq!(front.id.as_deref(), Some("front-1"));
        assert_eq!(
            release.front_cover_url(),
            Some("https://coverartarchive.org/front-1200.jpg")
        );

        // 1200 优先，其次 large/500/250/small/image。
        assert_eq!(
            front.thumbnail_1200(),
            Some("https://coverartarchive.org/front-1200.jpg")
        );
        assert_eq!(
            front.preferred_url(),
            "https://coverartarchive.org/front-1200.jpg"
        );
    }

    #[test]
    fn parse_accepts_integer_image_id_from_real_caa_api() {
        // 真实 CAA 响应里 id 是整数（R44 实测发现），不能因此让整盘封面解析失败。
        let json = r#"{
            "images": [
                {
                    "id": 123456789,
                    "front": true,
                    "back": false,
                    "types": ["Front"],
                    "comment": "",
                    "approved": true,
                    "image": "https://coverartarchive.org/release/mbid-2/front.jpg",
                    "thumbnails": {"1200": "https://coverartarchive.org/real-front-1200.jpg"}
                }
            ]
        }"#;
        let release = parse_caa_response(json.as_bytes(), "mbid-2").unwrap();
        let front = release.front_image().expect("integer id 不应影响解析");
        assert_eq!(front.id.as_deref(), Some("123456789"));
        assert_eq!(
            release.front_cover_url(),
            Some("https://coverartarchive.org/real-front-1200.jpg")
        );
    }

    #[test]
    fn preferred_url_fallback_order() {
        let mut image = CaaImage {
            image: "https://coverartarchive.org/original.jpg".to_owned(),
            ..CaaImage::default()
        };
        assert_eq!(
            image.preferred_url(),
            "https://coverartarchive.org/original.jpg"
        );
        image.thumbnails.insert(
            "250".to_owned(),
            "https://coverartarchive.org/250.jpg".to_owned(),
        );
        assert_eq!(image.preferred_url(), "https://coverartarchive.org/250.jpg");
        image.thumbnails.insert(
            "500".to_owned(),
            "https://coverartarchive.org/500.jpg".to_owned(),
        );
        assert_eq!(image.preferred_url(), "https://coverartarchive.org/500.jpg");
        image.thumbnails.insert(
            "large".to_owned(),
            "https://coverartarchive.org/large.jpg".to_owned(),
        );
        assert_eq!(
            image.preferred_url(),
            "https://coverartarchive.org/large.jpg"
        );
        image.thumbnails.insert(
            "1200".to_owned(),
            "https://coverartarchive.org/1200.jpg".to_owned(),
        );
        assert_eq!(
            image.preferred_url(),
            "https://coverartarchive.org/1200.jpg"
        );
    }

    #[test]
    fn approved_front_is_preferred_over_unapproved() {
        let images = vec![
            CaaImage {
                front: true,
                approved: false,
                image: "https://coverartarchive.org/unapproved.jpg".to_owned(),
                ..CaaImage::default()
            },
            CaaImage {
                front: true,
                approved: true,
                image: "https://coverartarchive.org/approved.jpg".to_owned(),
                ..CaaImage::default()
            },
        ];
        let selected = select_front_image(&images).unwrap();
        assert_eq!(selected.image, "https://coverartarchive.org/approved.jpg");
    }

    #[test]
    fn image_magic_detection() {
        assert!(is_image_bytes(JPEG_BYTES));
        assert!(is_image_bytes(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A]));
        assert!(is_image_bytes(b"GIF89a...."));
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(b"WEBPVP8 ");
        assert!(is_image_bytes(&webp));
        assert!(!is_image_bytes(b"<html>not an image</html>"));
        assert!(!is_image_bytes(&[]));
    }

    // ------------------------------------------------------------------
    // 客户端（MockTransport，零网络）
    // ------------------------------------------------------------------

    #[test]
    fn fetch_downloads_front_1200_and_caches_bytes() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), JPEG_BYTES);
        let client = mock_client(mock.clone(), TestClock::new());

        let fetch = client.fetch_front_cover("mbid-1");
        let CoverFetch::Fetched {
            bytes,
            url,
            release_mbid,
        } = fetch
        else {
            panic!("应下载到封面：{fetch:?}");
        };
        assert_eq!(bytes.to_vec(), JPEG_BYTES.to_vec());
        assert_eq!(url, "https://coverartarchive.org/front-1200.jpg");
        assert_eq!(release_mbid, "mbid-1");
        assert_eq!(mock.request_count(), 2);
        assert_eq!(
            mock.request_urls(),
            vec![
                release_lookup_url("mbid-1"),
                "https://coverartarchive.org/front-1200.jpg".to_owned()
            ]
        );
        assert_eq!(
            mock.requests()[0].headers[0],
            (
                "User-Agent".to_owned(),
                "Blushift-test/0.1 (https://example.test)".to_owned()
            )
        );

        // 第二次调用：JSON 与图片字节都命中缓存，不再发请求。
        assert_eq!(
            client.fetch_front_cover_bytes("mbid-1"),
            Some(JPEG_BYTES.to_vec())
        );
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn image_cache_evicts_oldest_at_capacity() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone());
        for index in 0..=IMAGE_CACHE_CAPACITY {
            mock.push_json(&format!(
                r#"{{"images":[{{"front":true,"image":"https://coverartarchive.org/{index}.jpg"}}]}}"#
            ));
            mock.push_bytes(Some("image/jpeg"), JPEG_BYTES);
            assert!(
                client
                    .fetch_front_cover(&format!("mbid-{index}"))
                    .is_fetched()
            );
            clock.advance(Duration::from_secs(1));
        }
        assert_eq!(client.image_cache.len(), IMAGE_CACHE_CAPACITY);

        let requests = mock.request_count();
        assert!(client.fetch_front_cover("mbid-1").is_fetched());
        assert_eq!(mock.request_count(), requests);
        mock.push_bytes(Some("image/jpeg"), JPEG_BYTES);
        assert!(client.fetch_front_cover("mbid-0").is_fetched());
        assert_eq!(mock.request_count(), requests + 1); // JSON 仍命中，最旧图片需重取
    }

    #[test]
    fn large_cover_is_delivered_without_retaining_its_bytes() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new());
        let mut large_jpeg = vec![0; IMAGE_CACHE_MAX_ENTRY_BYTES + 1];
        large_jpeg[..JPEG_BYTES.len()].copy_from_slice(JPEG_BYTES);
        let size = large_jpeg.len();
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), large_jpeg);
        assert_eq!(
            client.fetch_front_cover("mbid-1").bytes().unwrap().len(),
            size
        );
        assert!(client.image_cache.is_empty());

        mock.push_bytes(Some("image/jpeg"), JPEG_BYTES);
        assert_eq!(client.fetch_front_cover("mbid-1").bytes(), Some(JPEG_BYTES));
        assert_eq!(mock.request_count(), 3);
    }

    #[test]
    fn fetch_404_and_empty_images_mean_no_cover() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let client = mock_client(mock.clone(), TestClock::new());
        assert_eq!(client.fetch_front_cover("mbid-x"), CoverFetch::NoCover);
        assert_eq!(client.fetch_front_cover_bytes("mbid-x"), None);

        // 空图片列表 → NoCover（且已缓存）。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("application/json"),
            r#"{"images": [], "release": "x"}"#,
        );
        let client = mock_client(mock.clone(), TestClock::new());
        assert_eq!(client.fetch_front_cover("x"), CoverFetch::NoCover);
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn fetch_reports_terminal_errors() {
        // 网络错误
        let mock = Arc::new(MockTransport::new());
        mock.push_error("offline");
        let client = mock_client(mock.clone(), TestClock::new());
        assert!(matches!(
            client.fetch_front_cover("mbid-1"),
            CoverFetch::Network { .. }
        ));
        assert_eq!(client.fetch_front_cover_bytes("mbid-1"), None);

        // 服务器错误：R88 有界重试（3 次）耗尽后是「未校验（网络）」，不是坏 rip。
        let mock = Arc::new(MockTransport::new());
        for _ in 0..3 {
            mock.push_status(503);
        }
        let client = mock_client(mock.clone(), TestClock::new());
        let fetch = client.fetch_front_cover("mbid-1");
        let CoverFetch::Network { message } = fetch else {
            panic!("503 重试耗尽后必须是 Network：{fetch:?}");
        };
        assert!(message.contains("[CD_ONLINE_NETWORK_FAILURE]"), "{message}");
        assert!(message.contains("attempts=3"), "{message}");
        assert_eq!(mock.request_count(), 3);

        // JSON 损坏
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("application/json"), "not-json");
        let client = mock_client(mock.clone(), TestClock::new());
        assert!(matches!(
            client.fetch_front_cover("mbid-1"),
            CoverFetch::Malformed { .. }
        ));
    }

    #[test]
    fn fetch_rejects_non_image_bytes() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("text/html"), "<html>archive.org error</html>");
        let client = mock_client(mock.clone(), TestClock::new());
        let fetch = client.fetch_front_cover("mbid-1");
        assert!(matches!(fetch, CoverFetch::Malformed { .. }));
        assert_eq!(client.fetch_front_cover_bytes("mbid-1"), None);
        // 坏数据不缓存图片字节：再次调用会重试图片请求（JSON 已缓存）。
        mock.push_bytes(Some("image/jpeg"), JPEG_BYTES);
        assert_eq!(
            client.fetch_front_cover_bytes("mbid-1"),
            Some(JPEG_BYTES.to_vec())
        );
    }

    #[test]
    fn image_404_maps_to_no_cover() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        mock.push_status(404);
        let client = mock_client(mock.clone(), TestClock::new());
        assert_eq!(client.fetch_front_cover("mbid-1"), CoverFetch::NoCover);
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn front_cover_url_returns_none_when_only_back_image() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("application/json"),
            r#"{"images": [{"front": false, "back": true, "image": "https://coverartarchive.org/back.jpg", "types": ["Back"]}]}"#,
        );
        let client = mock_client(mock.clone(), TestClock::new());
        assert_eq!(client.front_cover_url("mbid-1"), None);
        assert_eq!(client.fetch_front_cover("mbid-1"), CoverFetch::NoCover);
    }

    #[test]
    fn cover_fetch_falls_back_to_stale_cache_on_network_failure() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        mock.push_bytes(Some("image/jpeg"), JPEG_BYTES);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone());
        assert!(client.fetch_front_cover("mbid-1").is_fetched());

        // 过期（TTL 60s → 推进 2h）后 JSON + 图片请求都失败。
        clock.advance(Duration::from_secs(2 * 3600));
        mock.push_timeout("offline");
        mock.push_timeout("offline");
        let gate = crate::cd::online::http::HttpGate::never();
        let (fetch, stale_age) = client.fetch_front_cover_with("mbid-1", &gate);
        let CoverFetch::Fetched { bytes, .. } = fetch else {
            panic!("离线应回退过期封面缓存：{fetch:?}");
        };
        assert_eq!(bytes.as_slice(), JPEG_BYTES);
        let age = stale_age.expect("回退过期缓存必须报告缓存年龄");
        assert!(age >= Duration::from_secs(2 * 3600), "{age:?}");
        assert!(super::super::cache::is_stale_cache_note(
            &super::super::cache::stale_cache_note(age)
        ));
    }

    #[test]
    fn cover_fetch_aborts_without_request_when_gate_cancelled() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new());
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = crate::cd::online::http::HttpGate::from_cancel(&check);
        let (fetch, stale_age) = client.fetch_front_cover_with("mbid-1", &gate);
        assert!(matches!(fetch, CoverFetch::Network { .. }), "{fetch:?}");
        assert!(stale_age.is_none());
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
    }

    #[test]
    fn cover_fetch_rejects_oversized_json_and_image_with_stable_code() {
        // JSON 查询响应超 1 MiB。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("application/json"),
            vec![b'{'; crate::cd::online::http::MAX_JSON_RESPONSE_BYTES + 1],
        );
        let client = mock_client(mock.clone(), TestClock::new());
        let fetch = client.fetch_front_cover("mbid-1");
        let CoverFetch::Malformed { message } = fetch else {
            panic!("超大 JSON 必须判为 Malformed：{fetch:?}");
        };
        assert!(
            message.contains("[CD_ONLINE_RESPONSE_TOO_LARGE]"),
            "{message}"
        );

        // 图片响应超 10 MiB。
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        mock.push_bytes(
            Some("image/jpeg"),
            vec![0u8; crate::cd::online::http::MAX_COVER_RESPONSE_BYTES + 1],
        );
        let client = mock_client(mock.clone(), TestClock::new());
        let fetch = client.fetch_front_cover("mbid-1");
        let CoverFetch::Malformed { message } = fetch else {
            panic!("超大图片必须判为 Malformed：{fetch:?}");
        };
        assert!(
            message.contains("[CD_ONLINE_RESPONSE_TOO_LARGE]"),
            "{message}"
        );
    }

    #[test]
    #[ignore = "真实网络测试：需要 BLUSHIFT_ONLINE_TEST=1 且显式 --ignored"]
    fn live_cover_art_fetch_is_env_gated() {
        // 真实网络测试：默认 #[ignore]；BLUSHIFT_ONLINE_TEST=1 时显式运行。
        if std::env::var("BLUSHIFT_ONLINE_TEST").as_deref() != Ok("1") {
            return;
        }
        use crate::cd::online::musicbrainz::{MbDiscidLookup, MusicBrainzClient};

        let transport: SharedTransport = Arc::new(crate::cd::online::http::UreqTransport::new());
        // 已知 DiscID（whipper ladyhawke 夹具）→ MB 最佳 release → CAA 下载。
        // 网络不可用/该 release 无封面都不是失败（None 合法）。
        let mb = MusicBrainzClient::new(transport.clone());
        let MbDiscidLookup::Found(result) = mb.lookup("KnpGsLhvH.lPrNc1PBL21lb9Bg4-") else {
            return;
        };
        let Some(release_mbid) = result.best_release_mbid(12).map(str::to_owned) else {
            return;
        };
        let client = CoverArtClient::new(transport);
        if let Some(bytes) = client.fetch_front_cover_bytes(&release_mbid) {
            assert!(!bytes.is_empty(), "封面字节不应为空");
            assert!(is_image_bytes(&bytes), "下载内容应为图片");
        }
    }

    // ─── R100：封面请求接 R88 重试 + 重定向最终 URL 白名单 ───────────────

    #[test]
    fn r100_image_retries_then_succeeds() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        mock.push_status(503);
        mock.push_bytes(Some("image/jpeg"), JPEG_BYTES);
        let client = mock_client(mock.clone(), TestClock::new());
        let fetch = client.fetch_front_cover("mbid-1");
        assert!(fetch.is_fetched(), "{fetch:?}");
        assert_eq!(mock.request_count(), 3, "JSON 1 次 + 图片 5xx 重试后成功");
    }

    #[test]
    fn r100_image_cross_domain_redirect_is_rejected_but_archive_org_allowed() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        // 官方 CAA 图片 307 → archive.org 是白名单内重定向：放行。
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("image/jpeg"), JPEG_BYTES)
                .with_final_url("https://ia801.us.archive.org/26/items/mbid/front.jpg"),
        );
        let client = mock_client(mock.clone(), TestClock::new());
        assert!(client.fetch_front_cover("mbid-1").is_fetched());

        // 跨域重定向到任意主机：结构化拒绝（不使用响应体；不重试）。
        let mock = Arc::new(MockTransport::new());
        mock.push_json(CAA_JSON);
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("image/jpeg"), JPEG_BYTES)
                .with_final_url("https://evil.test/front.jpg"),
        );
        let client = mock_client(mock.clone(), TestClock::new());
        let fetch = client.fetch_front_cover("mbid-1");
        let CoverFetch::Malformed { message } = fetch else {
            panic!("跨域重定向必须拒绝：{fetch:?}");
        };
        assert!(message.contains("CD_ONLINE_REDIRECT_REJECTED"), "{message}");
        assert!(message.contains("evil.test"), "{message}");
        assert_eq!(mock.request_count(), 2, "确定性拒绝不重试");
    }
}
