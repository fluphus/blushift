//! MusicBrainz DiscID 查询客户端：`/ws/2/discid/{discid}` JSON 解析 + 限流。
//!
//! ## 协议（依据 r8 P1.4 + MB 官方文档）
//!
//! - `GET https://musicbrainz.org/ws/2/discid/{discid}?fmt=json&inc=artists+recordings+release-groups+labels+artist-credits+discids`
//! - **必须**带可联系维护者的 User-Agent（`AppName/version (URL)`）；否则
//!   MB 会按匿名客户端限流甚至拒绝；
//! - 限流：按 IP 平均 1 req/s；本实现的 [`RateLimiter`] 保证**串行**请求且
//!   两次请求发起间隔 ≥1.1 s（可在 [`MusicBrainzClient::with_parts`] 注入
//!   虚拟时钟，单测零等待验证）；
//! - 404 = 该 DiscID 不在 MusicBrainz；
//! - 一个 DiscID 可能对应多个 release（不同国家/版本/介质），返回值提供
//!   [`MbDiscidResult::suggestions`] 排序建议（官方发行版 + 音轨数一致优先），
//!   最终选择交给用户/上层 UI；
//! - 离线/5xx/JSON 损坏 → 明确的「未校验」枚举，绝不 panic，也不阻塞抓轨。

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::cache::MemoryCache;
use super::clock::{RateLimiter, SharedClock, SystemClock};
use super::http::SharedTransport;
use super::{DEFAULT_CACHE_TTL, DEFAULT_USER_AGENT};

/// MusicBrainz Web Service 基地址。
pub const MB_BASE_URL: &str = "https://musicbrainz.org";
/// discid 查询的 `inc` 参数（任务书指定值；一次拿 release 候选 + 艺术家）。
pub const MB_DISCID_INC: &str =
    "artists+recordings+release-groups+labels+artist-credits+discids";
/// 官方要求：按 IP 平均 1 req/s；客户端串行间隔 ≥1.1 s（留 10% 余量）。
pub const MB_MIN_INTERVAL: Duration = Duration::from_millis(1_100);
/// 请求 Accept 头（MB 用查询参数 `fmt=json` 决定格式，同时标注可接受类型）。
pub const MB_ACCEPT: &str = "application/json";

/// 生成 discid 查询 URL（discid 字符集 `[A-Za-z0-9._-]`，无需百分号编码）。
pub fn discid_lookup_url(discid: &str) -> String {
    format!("{MB_BASE_URL}/ws/2/discid/{discid}?fmt=json&inc={MB_DISCID_INC}")
}

// ----------------------------------------------------------------------
// JSON 模型（serde；字段名 kebab-case 与 MB WS/2 一致，缺失字段取默认值）
// ----------------------------------------------------------------------

/// discid 查询响应顶层。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbDiscidResponse {
    /// DiscID 本体（28 字符 MB 变体 Base64）。
    pub id: Option<String>,
    /// release 数量（响应顶层冗余字段）。
    pub release_count: Option<u32>,
    /// release 候选列表。
    pub releases: Vec<MbRelease>,
}

/// 一个 MusicBrainz release（候选）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbRelease {
    /// release MBID。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 发行状态（Official / Promotion / Bootleg / Pseudo-Release …）。
    pub status: Option<String>,
    /// 发行日期（`YYYY` / `YYYY-MM-DD`）。
    pub date: Option<String>,
    /// 国家/地区代码（ISO 3166-1 alpha-2）。
    pub country: Option<String>,
    /// 条形码（UPC/EAN，字符串）。
    pub barcode: Option<String>,
    /// 音轨总数（release 级）。
    pub track_count: Option<u32>,
    /// 发行事件（国家字段缺失时从中取地区）。
    pub release_events: Vec<MbReleaseEvent>,
    /// 介质列表（CD/SACD/DVD…，含 disc ID 与 offsets）。
    pub media: Vec<MbMedium>,
    /// 艺术家 credit。
    pub artist_credit: Vec<MbArtistCredit>,
    /// release group（专辑/EP/单曲分组）。
    pub release_group: Option<MbReleaseGroup>,
    /// 厂牌/目录号。
    pub label_info: Vec<MbLabelInfo>,
}

/// 一次发行事件（日期 + 地区）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbReleaseEvent {
    /// 发行日期。
    pub date: Option<String>,
    /// 地区。
    pub area: Option<MbArea>,
}

/// MB 地区。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbArea {
    /// 地区名（如 United Kingdom）。
    pub name: Option<String>,
    /// ISO 3166-1 代码列表。
    pub iso_3166_1_codes: Vec<String>,
}

/// 一种介质（CD 等）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbMedium {
    /// 介质位置（1 基）。
    pub position: Option<u32>,
    /// 格式（如 CD）。
    pub format: Option<String>,
    /// 该介质上的音轨数。
    pub track_count: Option<u32>,
    /// 该介质对应的 disc（含 offsets，可反查 DiscID）。
    pub discs: Vec<MbDisc>,
}

/// MB disc 信息。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbDisc {
    /// DiscID（`inc=discids` 时提供；缺失/旧夹具按空串，不 panic）。
    #[serde(default)]
    pub id: String,
    /// 扇区数。
    pub sectors: Option<u32>,
    /// offset 数量。
    pub offset_count: Option<u32>,
    /// 各轨 offset（+150 语义，与 DiscID 算法一致）。
    pub offsets: Vec<u32>,
}

/// 艺术家 credit 的一项。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbArtistCredit {
    /// 显示名。
    pub name: Option<String>,
    /// 连接词（` & ` / ` feat. ` …）。
    pub joinphrase: Option<String>,
    /// 艺术家对象。
    pub artist: Option<MbArtist>,
}

/// MB 艺术家。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbArtist {
    /// 艺术家 MBID。
    pub id: Option<String>,
    /// 艺术家名。
    pub name: Option<String>,
    /// 排序名。
    pub sort_name: Option<String>,
}

/// release group。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbReleaseGroup {
    /// release group MBID。
    pub id: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 主类型（Album / Single / EP …）。
    pub primary_type: Option<String>,
    /// 次类型（Compilation / Live / Remix …）。
    pub secondary_types: Vec<String>,
    /// 首次发行日期。
    pub first_release_date: Option<String>,
}

/// 厂牌信息。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbLabelInfo {
    /// 目录号。
    pub catalog_number: Option<String>,
    /// 厂牌对象。
    pub label: Option<MbLabel>,
}

/// MB 厂牌。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbLabel {
    /// 厂牌 MBID。
    pub id: Option<String>,
    /// 厂牌名。
    pub name: Option<String>,
    /// 厂牌代码。
    pub label_code: Option<u32>,
}

impl MbRelease {
    /// 有效音轨数：优先 release 级 `track-count`，否则累加各介质。
    pub fn effective_track_count(&self) -> Option<u32> {
        if let Some(count) = self.track_count {
            return Some(count);
        }
        let counts: Vec<u32> = self
            .media
            .iter()
            .filter_map(|medium| medium.track_count)
            .collect();
        if counts.is_empty() {
            None
        } else {
            Some(counts.iter().sum())
        }
    }

    /// 选择与 DiscID 对应的 medium 下标（候选摘要只有 medium，没有曲目列表）。
    ///
    /// 多碟 release 用 `media[].discs[].id` 精确匹配；旧响应缺 `discs` 时只有
    /// 单 medium release 能唯一判定，其余返回 `None`（不静默取第一张碟）。
    pub fn medium_index_for_discid(&self, discid: &str) -> Option<usize> {
        select_medium_index(&self.media, discid, None)
    }

    /// 与 DiscID 对应 medium 的音轨数；无法匹配时回退 release 总数（旧行为）。
    pub fn effective_track_count_for_discid(&self, discid: &str) -> Option<u32> {
        match self.medium_index_for_discid(discid) {
            Some(index) => self
                .media
                .get(index)
                .and_then(|medium| medium.selection_track_count()),
            None => self.effective_track_count(),
        }
    }

    /// 有效国家/地区：优先 `country`，否则取第一个发行事件的地区 ISO 码/名称。
    pub fn effective_country(&self) -> Option<String> {
        if let Some(country) = &self.country {
            return Some(country.clone());
        }
        self.release_events.iter().find_map(|event| {
            let area = event.area.as_ref()?;
            area.iso_3166_1_codes
                .first()
                .cloned()
                .or_else(|| area.name.clone())
        })
    }

    /// 艺术家 credit 拼成显示字符串（`A & B feat. C`）。
    pub fn artist_credit_string(&self) -> Option<String> {
        if self.artist_credit.is_empty() {
            return None;
        }
        let mut output = String::new();
        for credit in &self.artist_credit {
            let name = credit
                .name
                .clone()
                .or_else(|| {
                    credit
                        .artist
                        .as_ref()
                        .and_then(|artist| artist.name.clone())
                })
                .unwrap_or_default();
            output.push_str(&name);
            if let Some(joinphrase) = &credit.joinphrase {
                output.push_str(joinphrase);
            }
        }
        let trimmed = output.trim().to_owned();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    /// 厂牌目录号（第一个非空）。
    pub fn catalog_number(&self) -> Option<&str> {
        self.label_info
            .iter()
            .find_map(|info| info.catalog_number.as_deref())
    }

    /// 厂牌名（第一个非空）。
    pub fn label_name(&self) -> Option<&str> {
        self.label_info
            .iter()
            .find_map(|info| info.label.as_ref().and_then(|label| label.name.as_deref()))
    }
}

/// 一个 DiscID 在本地的查询结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MbDiscidResult {
    /// 查询的 DiscID。
    pub discid: String,
    /// release 候选列表（可能为空：DiscID 已被 MB 收录但尚无 release）。
    pub releases: Vec<MbRelease>,
}

impl MbDiscidResult {
    /// release 候选数量。
    pub fn release_count(&self) -> usize {
        self.releases.len()
    }

    /// 按「官方发行版 + 音轨数一致 + 有日期」排序给出筛选建议。
    pub fn suggestions(&self, expected_track_count: usize) -> Vec<MbReleaseSuggestion> {
        rank_releases(&self.releases, expected_track_count)
    }

    /// 最佳候选（建议列表第一项的 release）。
    pub fn best_release(&self, expected_track_count: usize) -> Option<&MbRelease> {
        let suggestions = self.suggestions(expected_track_count);
        suggestions
            .first()
            .and_then(|suggestion| self.releases.get(suggestion.release_index))
    }

    /// 最佳候选的 MBID（CAA 查询用）。
    pub fn best_release_mbid(&self, expected_track_count: usize) -> Option<&str> {
        self.best_release(expected_track_count)
            .map(|release| release.id.as_str())
    }
}

/// 一个 release 候选的筛选建议（分数 + 理由，供 UI 展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MbReleaseSuggestion {
    /// 在 [`MbDiscidResult::releases`] 中的下标。
    pub release_index: usize,
    /// release MBID。
    pub mbid: String,
    /// release 标题。
    pub title: String,
    /// 排序分（越高越优先）。
    pub score: i32,
    /// 是否 Official。
    pub official: bool,
    /// 音轨数是否与期望一致。
    pub track_count_matches: bool,
    /// 是否有发行日期。
    pub has_date: bool,
    /// 人类可读理由（中文，按分数贡献顺序）。
    pub reasons: Vec<String>,
}

/// release 候选排序规则（确定性）：
///
/// | 条件 | 分数 |
/// |---|---|
/// | `status == "Official"` | +4 |
/// | 音轨数 == 期望值 | +3 |
/// | 有 `date` | +1 |
///
/// 同分时：有日期的在前，再按 release 列表原顺序（MB 返回顺序通常已按匹配度）。
pub fn rank_releases(
    releases: &[MbRelease],
    expected_track_count: usize,
) -> Vec<MbReleaseSuggestion> {
    let mut suggestions: Vec<MbReleaseSuggestion> = releases
        .iter()
        .enumerate()
        .map(|(release_index, release)| {
            let official = release
                .status
                .as_deref()
                .is_some_and(|status| status.eq_ignore_ascii_case("Official"));
            let track_count_matches =
                release.effective_track_count() == u32::try_from(expected_track_count).ok();
            let has_date = release.date.as_deref().is_some_and(|date| !date.is_empty());

            let mut score = 0;
            let mut reasons = Vec::new();
            if official {
                score += 4;
                reasons.push("官方发行版 (Official)".to_owned());
            }
            if track_count_matches {
                score += 3;
                reasons.push(format!("音轨数一致 ({expected_track_count})"));
            }
            if has_date {
                score += 1;
                reasons.push(format!(
                    "有发行日期 ({})",
                    release.date.as_deref().unwrap_or_default()
                ));
            }
            if reasons.is_empty() {
                reasons.push("无强匹配特征（请人工确认）".to_owned());
            }

            MbReleaseSuggestion {
                release_index,
                mbid: release.id.clone(),
                title: release.title.clone(),
                score,
                official,
                track_count_matches,
                has_date,
                reasons,
            }
        })
        .collect();

    suggestions.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.has_date.cmp(&left.has_date))
            .then_with(|| left.release_index.cmp(&right.release_index))
    });
    suggestions
}

// ----------------------------------------------------------------------
// 解析 / 结果 / 客户端
// ----------------------------------------------------------------------

/// JSON 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MbParseError {
    /// 错误描述。
    pub message: String,
}

impl std::fmt::Display for MbParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MusicBrainz JSON 解析失败：{}", self.message)
    }
}

impl std::error::Error for MbParseError {}

/// 解析 discid 查询的 JSON 响应体。
///
/// 响应里必须至少有 `id`（合法 DiscID 的查询结果）或非空 `releases`；
/// 只有 `{"error": "..."}` 的错误体视为解析错误（不是「无 release」）。
pub fn parse_discid_response(body: &[u8]) -> Result<MbDiscidResult, MbParseError> {
    let raw: MbDiscidResponse = serde_json::from_slice(body).map_err(|error| MbParseError {
        message: error.to_string(),
    })?;
    let discid = raw.id.unwrap_or_default();
    if discid.is_empty() && raw.releases.is_empty() {
        return Err(MbParseError {
            message: "响应既无 id 也无 releases（可能是错误 JSON）".to_owned(),
        });
    }
    Ok(MbDiscidResult {
        discid,
        releases: raw.releases,
    })
}

/// MusicBrainz 查询结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MbDiscidLookup {
    /// 查询成功（`releases` 可能为空）。
    Found(MbDiscidResult),
    /// HTTP 404：该 DiscID 不在 MusicBrainz。
    NotFound,
    /// 传输错误（离线/超时/TLS）：未校验。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 非 2xx/404 状态（5xx/429…）：未校验。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应不是合法 JSON：未校验。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl MbDiscidLookup {
    /// 是否查到 release 列表。
    pub fn is_found(&self) -> bool {
        matches!(self, MbDiscidLookup::Found(_))
    }

    /// 是否属于「无法校验」（离线/服务器/损坏）。
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            MbDiscidLookup::Network { .. }
                | MbDiscidLookup::Server { .. }
                | MbDiscidLookup::Malformed { .. }
        )
    }
}

impl std::fmt::Display for MbDiscidLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MbDiscidLookup::Found(result) => write!(
                f,
                "MusicBrainz 已收录（{} 个 release）",
                result.release_count()
            ),
            MbDiscidLookup::NotFound => write!(f, "MusicBrainz 未收录该 DiscID（404）"),
            MbDiscidLookup::Network { message } => {
                write!(f, "MusicBrainz 网络错误（未校验）：{message}")
            }
            MbDiscidLookup::Server { status } => {
                write!(f, "MusicBrainz 服务器错误 HTTP {status}（未校验）")
            }
            MbDiscidLookup::Malformed { message } => {
                write!(f, "MusicBrainz 响应损坏（未校验）：{message}")
            }
        }
    }
}

/// release 详情查询的 `inc` 参数（R89：用户选择候选后重新获取曲目列表）。
///
/// `recordings` 让每个 medium 的 `tracks[]` 带曲目标题/长度/艺术家；`labels`
/// 提供厂牌/目录号；`release-groups` 提供专辑类型；`discids` 让每个 medium
/// 带 `discs[].id`，多碟 release 才能按插入的 DiscID 选对 medium（M12③）。
pub const MB_RELEASE_INC: &str = "recordings+artist-credits+labels+release-groups+discids";

/// 生成 release 详情查询 URL（mbid 必须已通过 [`is_valid_mbid`] 校验）。
pub fn release_lookup_url(mbid: &str) -> String {
    format!("{MB_BASE_URL}/ws/2/release/{mbid}?fmt=json&inc={MB_RELEASE_INC}")
}

/// 校验 MusicBrainz MBID（UUID 形式 8-4-4-4-12 十六进制）。
///
/// release MBID 直接拼进 URL 路径，必须在请求前严格校验，防止任意路径/查询串
/// 注入（前端/本地设置里的 mbid 不能是任意字符串）。
pub fn is_valid_mbid(value: &str) -> bool {
    if value.len() != 36 {
        return false;
    }
    let bytes = value.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        match index {
            8 | 13 | 18 | 23 => {
                if *byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

// ── release 详情 JSON 模型（R89）─────────────────────────────────────────

/// release 详情响应顶层。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbReleaseDetail {
    /// release MBID。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 发行状态。
    pub status: Option<String>,
    /// 发行日期。
    pub date: Option<String>,
    /// 国家/地区代码。
    pub country: Option<String>,
    /// 条形码。
    pub barcode: Option<String>,
    /// release 级音轨数。
    pub track_count: Option<u32>,
    /// 艺术家 credit。
    pub artist_credit: Vec<MbArtistCredit>,
    /// 厂牌/目录号。
    pub label_info: Vec<MbLabelInfo>,
    /// 发行事件（国家缺失时兜底）。
    pub release_events: Vec<MbReleaseEvent>,
    /// release group。
    pub release_group: Option<MbReleaseGroup>,
    /// 介质列表（含曲目）。
    pub media: Vec<MbMediumDetail>,
}

/// release 详情中的一种介质。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbMediumDetail {
    /// 介质位置（1 基）。
    pub position: Option<u32>,
    /// 格式（CD / SACD / Digital Media …）。
    pub format: Option<String>,
    /// 该介质音轨数。
    pub track_count: Option<u32>,
    /// 该介质对应的 disc（含 DiscID；`inc=discids` 时存在，旧响应缺省为空）。
    #[serde(default)]
    pub discs: Vec<MbDisc>,
    /// 曲目列表。
    pub tracks: Vec<MbTrack>,
}

/// 多碟选轨所需的 medium 最小视图（`MbMedium` / `MbMediumDetail` 共用）。
trait MediumSelection {
    /// 该 medium 的 disc 列表（`inc=discids`；旧响应为空）。
    fn selection_discs(&self) -> &[MbDisc];
    /// 该 medium 的音轨数。
    fn selection_track_count(&self) -> Option<u32>;
}

impl MediumSelection for MbMedium {
    fn selection_discs(&self) -> &[MbDisc] {
        &self.discs
    }

    fn selection_track_count(&self) -> Option<u32> {
        self.track_count
    }
}

impl MediumSelection for MbMediumDetail {
    fn selection_discs(&self) -> &[MbDisc] {
        &self.discs
    }

    fn selection_track_count(&self) -> Option<u32> {
        // 优先 MB 的 `track-count`，缺失时按实际曲目数组长度。
        self.track_count
            .or_else(|| u32::try_from(self.tracks.len()).ok())
    }
}

/// 按 DiscID 选择 medium 下标（多碟 release 选轨；M12③）。
///
/// 选择顺序：
/// 1. `media[i].discs[].id == discid`（MusicBrainz `inc=discids` 精确匹配）；
/// 2. 单 medium release 直接选它（旧夹具/响应没有 `discs`，单碟行为不变）；
/// 3. 给了期望音轨数且**恰好一个** medium 与之相同 → 选它（无 `discs` 的多碟响应）；
/// 4. 无法唯一判断 → `None`：调用方回退旧行为或提示用户，绝不静默选第一张碟。
fn select_medium_index<M: MediumSelection>(
    media: &[M],
    discid: &str,
    expected_track_count: Option<usize>,
) -> Option<usize> {
    if !discid.is_empty() {
        if let Some(index) = media
            .iter()
            .position(|medium| medium.selection_discs().iter().any(|disc| disc.id == discid))
        {
            return Some(index);
        }
    }
    if media.len() == 1 {
        return Some(0);
    }
    let expected = expected_track_count.and_then(|count| u32::try_from(count).ok())?;
    let mut matches = media
        .iter()
        .enumerate()
        .filter(|(_, medium)| medium.selection_track_count() == Some(expected))
        .map(|(index, _)| index);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// release 详情中的一条曲目。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbTrack {
    /// 介质内位置（1 基）。
    pub position: Option<u32>,
    /// 显示编号（可能是 `1` / `A1` 等字符串）。
    pub number: Option<String>,
    /// 曲目标题。
    pub title: Option<String>,
    /// 长度（毫秒）。
    pub length: Option<u32>,
    /// 录音对象（`inc=recordings` 时存在）。
    pub recording: Option<MbRecording>,
}

/// MusicBrainz recording。
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MbRecording {
    /// recording MBID。
    pub id: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 长度（毫秒）。
    pub length: Option<u32>,
    /// 艺术家 credit。
    pub artist_credit: Vec<MbArtistCredit>,
}

/// 把 artist-credit 数组拼成显示字符串（`A & B feat. C`）。
fn artist_credit_display(credits: &[MbArtistCredit]) -> Option<String> {
    if credits.is_empty() {
        return None;
    }
    let mut output = String::new();
    for credit in credits {
        let name = credit
            .name
            .clone()
            .or_else(|| {
                credit
                    .artist
                    .as_ref()
                    .and_then(|artist| artist.name.clone())
            })
            .unwrap_or_default();
        output.push_str(&name);
        if let Some(joinphrase) = &credit.joinphrase {
            output.push_str(joinphrase);
        }
    }
    let trimmed = output.trim().to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// 单 medium 的音轨数：优先 MB `track-count`，缺失时按曲目数组长度。
fn medium_track_count(medium: &MbMediumDetail) -> Option<u32> {
    medium
        .track_count
        .or_else(|| u32::try_from(medium.tracks.len()).ok())
}

/// 把单个 medium 的曲目映射为统一曲目（`offset` 用于多碟绝对序号）。
fn medium_tracks_with_offset(
    medium: &MbMediumDetail,
    offset: u32,
) -> Vec<super::metadata::MetadataTrack> {
    medium
        .tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let number = track
                .position
                .or_else(|| u32::try_from(index + 1).ok())
                .unwrap_or(1);
            let recording = track.recording.as_ref();
            let title = track
                .title
                .clone()
                .or_else(|| recording.and_then(|recording| recording.title.clone()));
            let duration_ms = track
                .length
                .or_else(|| recording.and_then(|recording| recording.length));
            let artist =
                recording.and_then(|recording| artist_credit_display(&recording.artist_credit));
            super::metadata::MetadataTrack {
                number: offset.saturating_add(number),
                title,
                artist,
                duration_ms,
                isrc: None,
            }
        })
        .collect()
}

/// 本碟曲目（序号从 1 起；多碟 release 插入 Disc 2 时不会贴上 Disc 1 曲目）。
fn medium_tracks(medium: &MbMediumDetail) -> Vec<super::metadata::MetadataTrack> {
    medium_tracks_with_offset(medium, 0)
}

impl MbReleaseDetail {
    /// 艺术家显示名。
    pub fn artist_string(&self) -> Option<String> {
        artist_credit_display(&self.artist_credit)
    }

    /// 音轨总数：release 级优先，否则累加介质。
    pub fn effective_track_count(&self) -> Option<u32> {
        if let Some(count) = self.track_count {
            return Some(count);
        }
        let counts: Vec<u32> = self
            .media
            .iter()
            .filter_map(|medium| medium.track_count)
            .collect();
        if counts.is_empty() {
            None
        } else {
            Some(counts.iter().sum())
        }
    }

    /// 选择与 DiscID 对应的 medium 下标（多碟 release 选轨）。
    pub fn medium_index_for_discid(&self, discid: &str) -> Option<usize> {
        select_medium_index(&self.media, discid, None)
    }

    /// 同 [`Self::medium_index_for_discid`]，响应缺 `discs` 时按本碟音轨数唯一匹配回退。
    pub fn medium_index_for_discid_with_track_count(
        &self,
        discid: &str,
        expected_track_count: usize,
    ) -> Option<usize> {
        select_medium_index(&self.media, discid, Some(expected_track_count))
    }

    /// 与 DiscID 对应的 medium；无法唯一匹配时为 `None`。
    pub fn medium_for_discid(&self, discid: &str) -> Option<&MbMediumDetail> {
        self.medium_index_for_discid(discid)
            .and_then(|index| self.media.get(index))
    }

    /// 与 DiscID 对应 medium 的曲目（本碟序号从 1 起，不混入其它碟）。
    ///
    /// 匹配不到时回退 [`Self::tracks`]（旧行为）；有本地 TOC 音轨数时用
    /// [`Self::tracks_for_discid_with_track_count`] 可在响应缺 `discs` 时按唯一
    /// 音轨数选中。
    pub fn tracks_for_discid(&self, discid: &str) -> Vec<super::metadata::MetadataTrack> {
        match self.medium_for_discid(discid) {
            Some(medium) => medium_tracks(medium),
            None => self.tracks(),
        }
    }

    /// 同 [`Self::tracks_for_discid`]，缺失 `discs` 时按唯一音轨数回退。
    pub fn tracks_for_discid_with_track_count(
        &self,
        discid: &str,
        expected_track_count: usize,
    ) -> Vec<super::metadata::MetadataTrack> {
        let medium = self
            .medium_index_for_discid_with_track_count(discid, expected_track_count)
            .and_then(|index| self.media.get(index));
        match medium {
            Some(medium) => medium_tracks(medium),
            None => self.tracks(),
        }
    }

    /// 与 DiscID 对应 medium 的音轨数；无法匹配时回退 release 总数（旧行为）。
    pub fn effective_track_count_for_discid(&self, discid: &str) -> Option<u32> {
        match self.medium_for_discid(discid) {
            Some(medium) => medium_track_count(medium),
            None => self.effective_track_count(),
        }
    }

    /// 同 [`Self::effective_track_count_for_discid`]，缺失 `discs` 时按唯一音轨数回退。
    pub fn effective_track_count_for_discid_with_track_count(
        &self,
        discid: &str,
        expected_track_count: usize,
    ) -> Option<u32> {
        let medium = self
            .medium_index_for_discid_with_track_count(discid, expected_track_count)
            .and_then(|index| self.media.get(index));
        match medium {
            Some(medium) => medium_track_count(medium),
            None => self.effective_track_count(),
        }
    }

    /// 国家/地区：`country` 优先，否则第一个发行事件的地区。
    pub fn effective_country(&self) -> Option<String> {
        if let Some(country) = &self.country {
            return Some(country.clone());
        }
        self.release_events.iter().find_map(|event| {
            let area = event.area.as_ref()?;
            area.iso_3166_1_codes
                .first()
                .cloned()
                .or_else(|| area.name.clone())
        })
    }

    /// 第一个介质格式。
    pub fn format(&self) -> Option<String> {
        self.media.iter().find_map(|medium| medium.format.clone())
    }

    /// 厂牌目录号（第一个非空）。
    pub fn catalog_number(&self) -> Option<String> {
        self.label_info
            .iter()
            .find_map(|info| info.catalog_number.clone())
    }

    /// 厂牌名（第一个非空）。
    pub fn label_name(&self) -> Option<String> {
        self.label_info
            .iter()
            .find_map(|info| info.label.as_ref().and_then(|label| label.name.clone()))
    }

    /// 曲目列表（跨介质取绝对序号；缺字段保持 `None`，不伪造曲名）。
    ///
    /// 多碟 release 的「本碟选轨」用 [`Self::tracks_for_discid`]；本方法保留旧行为
    /// （把全部 medium 拼成 1..=N），供无 DiscID 的调用方使用。
    pub fn tracks(&self) -> Vec<super::metadata::MetadataTrack> {
        let mut tracks = Vec::new();
        let mut offset = 0u32;
        for medium in &self.media {
            tracks.extend(medium_tracks_with_offset(medium, offset));
            offset = offset.saturating_add(medium_track_count(medium).unwrap_or(0));
        }
        tracks
    }

    /// 映射为统一候选（`expected_track_count` 用于「音轨数一致」加分）。
    pub fn to_candidate(
        &self,
        expected_track_count: Option<usize>,
    ) -> super::metadata::MetadataCandidate {
        use super::metadata::{MetadataCandidate, MetadataSource};
        let official = self
            .status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("Official"));
        let track_count_matches = expected_track_count
            .and_then(|count| u32::try_from(count).ok())
            .is_some_and(|count| self.effective_track_count() == Some(count));
        let has_date = self.date.as_deref().is_some_and(|date| !date.is_empty());
        let mut score = 0;
        let mut reasons = Vec::new();
        if official {
            score += 4;
            reasons.push("官方发行版 (Official)".to_owned());
        }
        if track_count_matches {
            score += 3;
            if let Some(count) = expected_track_count {
                reasons.push(format!("音轨数一致 ({count})"));
            }
        }
        if has_date {
            score += 1;
            reasons.push(format!(
                "有发行日期 ({})",
                self.date.as_deref().unwrap_or_default()
            ));
        }
        if reasons.is_empty() {
            reasons.push("无强匹配特征（请人工确认）".to_owned());
        }
        let mut candidate = MetadataCandidate::new(
            MetadataSource::MusicBrainz,
            self.id.clone(),
            self.title.clone(),
        );
        candidate.artist = self.artist_string();
        candidate.date = self.date.clone();
        candidate.country = self.effective_country();
        candidate.track_count = self.effective_track_count();
        candidate.score = score;
        candidate.score_reasons = reasons;
        candidate.release_status = self.status.clone();
        candidate.format = self.format();
        candidate.label = self.label_name();
        candidate.catalog_number = self.catalog_number();
        candidate.barcode = self.barcode.clone();
        candidate
    }
}

/// MusicBrainz release 详情查询结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MbReleaseLookup {
    /// 查询成功。
    Found(MbReleaseDetail),
    /// HTTP 404：release MBID 不存在。
    NotFound,
    /// 传输错误（离线/超时/TLS）。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 非 2xx/404 状态（5xx/429…）。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应不是合法 JSON / 数据不完整。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl MbReleaseLookup {
    /// 是否查到 release 详情。
    pub fn is_found(&self) -> bool {
        matches!(self, MbReleaseLookup::Found(_))
    }

    /// 是否属于「无法获取」（离线/服务器/损坏）。
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            MbReleaseLookup::Network { .. }
                | MbReleaseLookup::Server { .. }
                | MbReleaseLookup::Malformed { .. }
        )
    }
}

impl std::fmt::Display for MbReleaseLookup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MbReleaseLookup::Found(detail) => write!(
                formatter,
                "MusicBrainz release {}（{} 轨）",
                detail.id,
                detail.effective_track_count().unwrap_or(0)
            ),
            MbReleaseLookup::NotFound => write!(formatter, "MusicBrainz release 不存在（404）"),
            MbReleaseLookup::Network { message } => {
                write!(formatter, "MusicBrainz 网络错误（未获取）：{message}")
            }
            MbReleaseLookup::Server { status } => {
                write!(formatter, "MusicBrainz 服务器错误 HTTP {status}（未获取）")
            }
            MbReleaseLookup::Malformed { message } => {
                write!(formatter, "MusicBrainz release 响应损坏：{message}")
            }
        }
    }
}

/// 解析 release 详情 JSON（`id`/`title` 缺失视为损坏）。
pub fn parse_release_response(body: &[u8]) -> Result<MbReleaseDetail, MbParseError> {
    let detail: MbReleaseDetail = serde_json::from_slice(body).map_err(|error| MbParseError {
        message: error.to_string(),
    })?;
    if detail.id.is_empty() || detail.title.is_empty() {
        return Err(MbParseError {
            message: "响应缺少 release id/title（可能是错误 JSON）".to_owned(),
        });
    }
    Ok(detail)
}

/// MusicBrainz 在线客户端。
///
/// - 串行限流：每次真实请求前调用 [`RateLimiter::acquire`]（间隔 ≥1.1 s）；
///   缓存命中不消耗限流额度；
/// - 缓存 Found/NotFound 结果（默认 24 h），网络/5xx/JSON 错误不缓存；
/// - 网络/服务器失败时若存在**过期缓存**，回退最近一次成功结果，缓存年龄由
///   调用方写进报告消息（[`super::cache::stale_cache_note`]）；
/// - 每次真实请求前检查 [`super::http::HttpGate`]（取消/在线总时限）；
/// - 所有请求带含联系方式的 User-Agent 与 `Accept: application/json`。
pub struct MusicBrainzClient {
    transport: SharedTransport,
    user_agent: String,
    limiter: RateLimiter,
    cache: MemoryCache<MbDiscidLookup>,
    release_cache: MemoryCache<MbReleaseLookup>,
}

impl MusicBrainzClient {
    /// 生产默认（系统时钟 / 24h 缓存 / 1.1s 间隔）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            DEFAULT_USER_AGENT,
            DEFAULT_CACHE_TTL,
            Arc::new(SystemClock),
            MB_MIN_INTERVAL,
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
            cache: MemoryCache::with_clock(cache_ttl, clock.clone()),
            release_cache: MemoryCache::with_clock(cache_ttl, clock),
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

    /// release 详情缓存条目数。
    pub fn release_cache_len(&self) -> usize {
        self.release_cache.len()
    }

    /// 清空缓存。
    pub fn clear_cache(&self) {
        self.cache.clear();
        self.release_cache.clear();
    }

    /// 按 release MBID 查询详情（曲目列表/专辑字段；R89 用户选择候选后使用）。
    ///
    /// 兼容入口：不取消、无时限、不使用过期缓存回退。
    pub fn lookup_release(&self, mbid: &str) -> MbReleaseLookup {
        self.lookup_release_with(mbid, &super::http::HttpGate::never())
            .0
    }

    /// 可取消/有时限、带离线过期缓存回退的 release 详情查询。
    ///
    /// - mbid 严格校验（UUID 形式），非法直接 `Malformed`，**不发请求**；
    /// - 与 DiscID 查询共用同一 [`RateLimiter`]（MB 官方按 IP 1 req/s）；
    /// - 返回值第二个元素 `Some(age)` = 网络失败后回退的过期缓存（调用方写 warning）。
    pub fn lookup_release_with(
        &self,
        mbid: &str,
        gate: &super::http::HttpGate<'_>,
    ) -> (MbReleaseLookup, Option<Duration>) {
        if !is_valid_mbid(mbid) {
            return (
                MbReleaseLookup::Malformed {
                    message: format!("release MBID 格式非法（需要 36 位 UUID）：{mbid:?}"),
                },
                None,
            );
        }
        let cache_key = format!("release:{mbid}");
        if let Some(cached) = self.release_cache.get(&cache_key) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.offline_release_fallback(
                &cache_key,
                MbReleaseLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }

        self.limiter.acquire();
        if gate.should_abort() {
            return self.offline_release_fallback(
                &cache_key,
                MbReleaseLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }

        let url = release_lookup_url(mbid);
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", MB_ACCEPT),
        ];
        // R100：统一经 R88 有界重试（3 次、退避/取消/预算感知）+ MB 主机白名单
        // （校验请求 URL 与重定向最终 URL；跨域 → 结构化拒绝，不回退任意主机）。
        let outcome = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "MB",
            &url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::MUSICBRAINZ_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    MbReleaseLookup::NotFound
                } else if response.is_success() {
                    if response.is_html() {
                        MbReleaseLookup::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_owned(),
                        }
                    } else {
                        match parse_release_response(&response.body) {
                            Ok(detail) => MbReleaseLookup::Found(detail),
                            Err(error) => MbReleaseLookup::Malformed {
                                message: error.to_string(),
                            },
                        }
                    }
                } else {
                    MbReleaseLookup::Server {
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
                MbReleaseLookup::Malformed {
                    message: diagnostics.describe(),
                }
            }
            // R88：网络/超时/5xx 重试耗尽 → 可复制诊断（分类 + attempts/host/url）。
            Err(diagnostics)
                if diagnostics.kind == super::http::OnlineFailureKind::ServerError
                    && diagnostics.http_status.is_some() =>
            {
                MbReleaseLookup::Server {
                    status: diagnostics.http_status.unwrap_or_default(),
                }
            }
            // R88：网络/超时/5xx 重试耗尽 → 可复制诊断（分类 + attempts/host/url）。
            Err(diagnostics) => MbReleaseLookup::Network {
                message: diagnostics.describe(),
            },
        };

        if matches!(
            outcome,
            MbReleaseLookup::Found(_) | MbReleaseLookup::NotFound
        ) {
            self.release_cache.insert(cache_key, outcome.clone());
            return (outcome, None);
        }
        match outcome {
            MbReleaseLookup::Network { .. } | MbReleaseLookup::Server { .. } => {
                self.offline_release_fallback(&cache_key, outcome)
            }
            other => (other, None),
        }
    }

    /// release 详情查询失败时的过期缓存回退。
    fn offline_release_fallback(
        &self,
        cache_key: &str,
        outcome: MbReleaseLookup,
    ) -> (MbReleaseLookup, Option<Duration>) {
        match self.release_cache.get_ignore_ttl(cache_key) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }

    /// 按 DiscID 查询 release 候选（带缓存与限流）。
    ///
    /// 兼容入口：不取消、无时限、不使用过期缓存回退。抓轨/元数据查询应使用
    /// [`MusicBrainzClient::lookup_with`]。
    pub fn lookup(&self, discid: &str) -> MbDiscidLookup {
        self.lookup_with(discid, &super::http::HttpGate::never()).0
    }

    /// 可取消/有时限、且带离线过期缓存回退的查询。
    ///
    /// 返回值第二个元素 `Some(age)` 表示结果为**网络失败后回退的过期缓存**，
    /// 调用方必须写 warning/log。
    pub fn lookup_with(
        &self,
        discid: &str,
        gate: &super::http::HttpGate<'_>,
    ) -> (MbDiscidLookup, Option<Duration>) {
        if discid.is_empty() {
            return (
                MbDiscidLookup::Malformed {
                    message: "DiscID 为空".to_owned(),
                },
                None,
            );
        }
        if let Some(cached) = self.cache.get(discid) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.offline_fallback(
                discid,
                MbDiscidLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }

        self.limiter.acquire();
        if gate.should_abort() {
            return self.offline_fallback(
                discid,
                MbDiscidLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }

        let url = discid_lookup_url(discid);
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", MB_ACCEPT),
        ];
        let outcome = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "MB",
            &url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::metadata(),
            Some(&super::http::MUSICBRAINZ_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    MbDiscidLookup::NotFound
                } else if response.is_success() {
                    if response.is_html() {
                        MbDiscidLookup::Malformed {
                            message: "服务器返回 HTML 而不是 JSON".to_owned(),
                        }
                    } else {
                        match parse_discid_response(&response.body) {
                            Ok(result) => MbDiscidLookup::Found(result),
                            Err(error) => MbDiscidLookup::Malformed {
                                message: error.to_string(),
                            },
                        }
                    }
                } else {
                    MbDiscidLookup::Server {
                        status: response.status,
                    }
                }
            }
            // R88/R100：响应体超限/重定向被拒绝是确定性协议错误（不重试、不缓存）。
            Err(diagnostics)
                if matches!(
                    diagnostics.last_error_kind,
                    "response_too_large" | "redirect_rejected" | "url_not_allowed"
                ) =>
            {
                MbDiscidLookup::Malformed {
                    message: diagnostics.describe(),
                }
            }
            // R88：网络/超时/5xx 重试耗尽 → 可复制诊断（分类 + attempts/host/url）。
            Err(diagnostics) => MbDiscidLookup::Network {
                message: diagnostics.describe(),
            },
        };

        // 只缓存确定性结果；查询失败下次重试。
        if matches!(outcome, MbDiscidLookup::Found(_) | MbDiscidLookup::NotFound) {
            self.cache.insert(discid.to_owned(), outcome.clone());
            return (outcome, None);
        }
        match outcome {
            MbDiscidLookup::Network { .. } | MbDiscidLookup::Server { .. } => {
                self.offline_fallback(discid, outcome)
            }
            other => (other, None),
        }
    }

    /// 网络/服务器失败时的过期缓存回退（没有缓存则原样返回失败结局）。
    fn offline_fallback(
        &self,
        discid: &str,
        outcome: MbDiscidLookup,
    ) -> (MbDiscidLookup, Option<Duration>) {
        match self.cache.get_ignore_ttl(discid) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;

    /// 接近真实 MB WS/2 discid 响应的夹具（两个 release，字段覆盖全）。
    const DISCID_JSON: &str = r#"{
        "id": "I5l9cCSFccLKFEKS.7wqSZAorPU-",
        "release-count": 2,
        "releases": [
            {
                "id": "b6c2b7c7-0000-0000-0000-000000000001",
                "title": "Sample Album",
                "status": "Official",
                "quality": "normal",
                "date": "1999-05-25",
                "country": "GB",
                "barcode": "5012345678901",
                "track-count": 13,
                "release-events": [
                    {"date": "1999-05-25", "area": {"id": "area-1", "name": "United Kingdom", "iso-3166-1-codes": ["GB"]}}
                ],
                "media": [
                    {
                        "position": 1,
                        "format": "CD",
                        "track-count": 13,
                        "track-offset": 0,
                        "discs": [
                            {"id": "I5l9cCSFccLKFEKS.7wqSZAorPU-", "sectors": 234567, "offset-count": 14, "offsets": [150, 15123]}
                        ]
                    }
                ],
                "artist-credit": [
                    {"name": "Artist A", "joinphrase": " & ", "artist": {"id": "artist-1", "name": "Artist A", "sort-name": "A, Artist"}},
                    {"name": "Artist B", "joinphrase": "", "artist": {"id": "artist-2", "name": "Artist B", "sort-name": "B, Artist"}}
                ],
                "release-group": {"id": "group-1", "title": "Sample Album", "primary-type": "Album", "secondary-types": [], "first-release-date": "1999"},
                "label-info": [{"catalog-number": "CAT-001", "label": {"id": "label-1", "name": "Sample Label", "label-code": 12345}}]
            },
            {
                "id": "b6c2b7c7-0000-0000-0000-000000000002",
                "title": "Sample Album (bootleg)",
                "status": "Bootleg",
                "track-count": 12,
                "release-events": [],
                "media": [{"position": 1, "format": "CD", "track-count": 12}],
                "artist-credit": []
            }
        ]
    }"#;

    fn mock_client(
        mock: Arc<MockTransport>,
        clock: Arc<TestClock>,
        interval: Duration,
    ) -> MusicBrainzClient {
        MusicBrainzClient::with_parts(
            mock,
            "Blushift-test/0.1 (https://example.test)",
            Duration::from_secs(60),
            clock,
            interval,
        )
    }

    #[test]
    fn url_is_exact_and_contains_required_inc() {
        let url = discid_lookup_url("I5l9cCSFccLKFEKS.7wqSZAorPU-");
        assert_eq!(
            url,
            "https://musicbrainz.org/ws/2/discid/I5l9cCSFccLKFEKS.7wqSZAorPU-?fmt=json&inc=artists+recordings+release-groups+labels+artist-credits+discids"
        );
        // M12③：多碟 release 必须拿 media[].discs[].id 才能按 DiscID 选 medium。
        assert!(url.contains("+discids"), "{url}");
        assert!(MB_DISCID_INC.contains("discids"));
    }

    #[test]
    fn parse_discid_json_maps_release_fields() {
        let result = parse_discid_response(DISCID_JSON.as_bytes()).unwrap();
        assert_eq!(result.discid, "I5l9cCSFccLKFEKS.7wqSZAorPU-");
        assert_eq!(result.release_count(), 2);

        let release = &result.releases[0];
        assert_eq!(release.id, "b6c2b7c7-0000-0000-0000-000000000001");
        assert_eq!(release.title, "Sample Album");
        assert_eq!(release.status.as_deref(), Some("Official"));
        assert_eq!(release.date.as_deref(), Some("1999-05-25"));
        assert_eq!(release.country.as_deref(), Some("GB"));
        assert_eq!(release.barcode.as_deref(), Some("5012345678901"));
        assert_eq!(release.effective_track_count(), Some(13));
        assert_eq!(release.effective_country().as_deref(), Some("GB"));
        assert_eq!(release.media[0].format.as_deref(), Some("CD"));
        assert_eq!(release.media[0].discs[0].sectors, Some(234_567));
        assert_eq!(release.media[0].discs[0].offsets, vec![150, 15_123]);
        assert_eq!(
            release.artist_credit_string().as_deref(),
            Some("Artist A & Artist B")
        );
        assert_eq!(
            release
                .release_group
                .as_ref()
                .unwrap()
                .primary_type
                .as_deref(),
            Some("Album")
        );
        assert_eq!(release.catalog_number(), Some("CAT-001"));
        assert_eq!(release.label_name(), Some("Sample Label"));

        // 第二 release 缺字段：全部安全降级，不 panic。
        let bare = &result.releases[1];
        assert_eq!(bare.status.as_deref(), Some("Bootleg"));
        assert_eq!(bare.effective_track_count(), Some(12));
        assert_eq!(bare.effective_country(), None);
        assert_eq!(bare.artist_credit_string(), None);
        assert_eq!(bare.catalog_number(), None);
    }

    #[test]
    fn parse_uses_release_events_area_when_country_missing() {
        let json = r#"{"id": "abc", "releases": [{"id": "r1", "title": "T", "release-events": [{"date": "2001", "area": {"name": "Japan", "iso-3166-1-codes": ["JP"]}}]}]}"#;
        let result = parse_discid_response(json.as_bytes()).unwrap();
        assert_eq!(
            result.releases[0].effective_country().as_deref(),
            Some("JP")
        );
    }

    #[test]
    fn parse_rejects_error_only_json() {
        let error = parse_discid_response(br#"{"error": "Not Found"}"#).unwrap_err();
        assert!(error.to_string().contains("MusicBrainz JSON"));
        assert!(parse_discid_response(b"not json at all").is_err());
    }

    #[test]
    fn parse_accepts_known_discid_without_releases() {
        let result =
            parse_discid_response(br#"{"id": "abc", "release-count": 0, "releases": []}"#).unwrap();
        assert_eq!(result.discid, "abc");
        assert_eq!(result.release_count(), 0);
        assert!(result.suggestions(13).is_empty());
        assert_eq!(result.best_release_mbid(13), None);
    }

    #[test]
    fn suggestions_prefer_official_and_matching_track_count() {
        let result = parse_discid_response(DISCID_JSON.as_bytes()).unwrap();
        let suggestions = result.suggestions(13);
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0].mbid, "b6c2b7c7-0000-0000-0000-000000000001");
        assert!(suggestions[0].official);
        assert!(suggestions[0].track_count_matches);
        assert!(suggestions[0].has_date);
        assert_eq!(suggestions[0].score, 8);
        assert!(
            suggestions[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("Official"))
        );

        assert_eq!(suggestions[1].mbid, "b6c2b7c7-0000-0000-0000-000000000002");
        assert!(!suggestions[1].official);
        assert!(!suggestions[1].track_count_matches);
        assert_eq!(suggestions[1].score, 0);
        assert!(suggestions[1].reasons[0].contains("人工确认"));

        assert_eq!(
            result.best_release_mbid(13),
            Some("b6c2b7c7-0000-0000-0000-000000000001")
        );
        assert_eq!(
            result
                .best_release(13)
                .map(|release| release.title.as_str()),
            Some("Sample Album")
        );
    }

    #[test]
    fn suggestions_rank_tie_break_is_deterministic() {
        let releases = vec![
            MbRelease {
                id: "no-date".to_owned(),
                title: "No date".to_owned(),
                status: Some("Official".to_owned()),
                track_count: Some(10),
                ..MbRelease::default()
            },
            MbRelease {
                id: "with-date".to_owned(),
                title: "With date".to_owned(),
                status: Some("official".to_owned()), // 大小写不敏感
                date: Some("2000".to_owned()),
                track_count: Some(10),
                ..MbRelease::default()
            },
        ];
        let suggestions = rank_releases(&releases, 10);
        assert_eq!(suggestions[0].mbid, "with-date");
        assert_eq!(suggestions[1].mbid, "no-date");
    }

    // ------------------------------------------------------------------
    // 客户端行为（MockTransport / TestClock，零网络、零真实等待）
    // ------------------------------------------------------------------

    #[test]
    fn client_queries_and_parses_releases() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(DISCID_JSON);
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);

        let outcome = client.lookup("I5l9cCSFccLKFEKS.7wqSZAorPU-");
        let MbDiscidLookup::Found(result) = outcome else {
            panic!("应查询到 release：{outcome:?}");
        };
        assert_eq!(result.release_count(), 2);
        assert_eq!(mock.request_count(), 1);
        assert_eq!(
            mock.request_urls()[0],
            discid_lookup_url("I5l9cCSFccLKFEKS.7wqSZAorPU-")
        );
        assert_eq!(
            mock.requests()[0].headers,
            vec![
                (
                    "User-Agent".to_owned(),
                    "Blushift-test/0.1 (https://example.test)".to_owned()
                ),
                ("Accept".to_owned(), "application/json".to_owned()),
            ]
        );
    }

    #[test]
    fn client_rate_limits_serial_requests_to_at_least_1_1s() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(DISCID_JSON);
        mock.push_json(r#"{"id": "disc-two", "releases": []}"#);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), MB_MIN_INTERVAL);

        client.lookup("disc-one");
        assert!(clock.sleeps().is_empty(), "首次请求不应等待");
        client.lookup("disc-two");
        assert_eq!(
            clock.sleeps(),
            vec![MB_MIN_INTERVAL],
            "第二次请求前必须等待 ≥1.1s"
        );
        assert_eq!(mock.request_count(), 2);
        assert_eq!(client.min_interval(), Duration::from_millis(1_100));
    }

    #[test]
    fn client_cache_hits_do_not_sleep_or_request() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(DISCID_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), MB_MIN_INTERVAL);

        client.lookup("disc-one");
        client.lookup("disc-one");
        assert_eq!(mock.request_count(), 1);
        assert!(clock.sleeps().is_empty(), "缓存命中不应触发限流");
        assert_eq!(client.cache_len(), 1);
    }

    #[test]
    fn client_maps_404_to_not_found_and_caches_it() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        assert_eq!(client.lookup("unknown-discid"), MbDiscidLookup::NotFound);
        // 404 是确定性结果 → 缓存。
        assert_eq!(client.lookup("unknown-discid"), MbDiscidLookup::NotFound);
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn client_maps_5xx_network_and_malformed_without_caching() {
        let mock = Arc::new(MockTransport::new());
        // R88：5xx 与传输错误都在单 URL 上有界重试（3 次），耗尽后才是 Network。
        for _ in 0..3 {
            mock.push_status(503);
        }
        for _ in 0..3 {
            mock.push_error("offline");
        }
        mock.push_json(r#"{"error":"bad"}"#);
        let client = mock_client(mock.clone(), TestClock::new(), Duration::ZERO);

        assert!(matches!(
            client.lookup("d1"),
            MbDiscidLookup::Network { .. }
        ));
        assert!(matches!(
            client.lookup("d2"),
            MbDiscidLookup::Network { .. }
        ));
        assert!(matches!(
            client.lookup("d3"),
            MbDiscidLookup::Malformed { .. }
        ));
        assert_eq!(client.cache_len(), 0);
        assert_eq!(mock.request_count(), 7);
    }

    #[test]
    fn client_rejects_empty_discid_without_network() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        assert!(matches!(
            client.lookup(""),
            MbDiscidLookup::Malformed { .. }
        ));
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn client_html_200_is_malformed() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/html"), "<html>rate limited</html>");
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        assert!(matches!(
            client.lookup("discid"),
            MbDiscidLookup::Malformed { .. }
        ));
    }

    #[test]
    fn client_aborts_without_request_when_gate_cancelled() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = crate::cd::online::http::HttpGate::from_cancel(&check);
        let (outcome, stale_age) = client.lookup_with("discid", &gate);
        assert!(
            matches!(outcome, MbDiscidLookup::Network { .. }),
            "{outcome:?}"
        );
        assert!(stale_age.is_none());
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
    }

    #[test]
    fn client_falls_back_to_stale_cache_on_network_failure() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(DISCID_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), MB_MIN_INTERVAL);
        assert!(client.lookup("discid").is_found());

        clock.advance(Duration::from_secs(2 * 3600));
        mock.push_timeout("offline");
        let gate = crate::cd::online::http::HttpGate::never();
        let (outcome, stale_age) = client.lookup_with("discid", &gate);
        assert!(outcome.is_found(), "离线应回退过期缓存：{outcome:?}");
        let age = stale_age.expect("回退过期缓存必须报告缓存年龄");
        assert!(age >= Duration::from_secs(2 * 3600), "{age:?}");
        let note = super::super::cache::stale_cache_note(age);
        assert!(super::super::cache::is_stale_cache_note(&note));
    }

    #[test]
    fn client_rejects_oversized_response_with_stable_code() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("application/json"),
            vec![0u8; crate::cd::online::http::MAX_JSON_RESPONSE_BYTES + 1],
        );
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        let outcome = client.lookup("discid");
        let MbDiscidLookup::Malformed { message } = outcome else {
            panic!("超大响应必须判为 Malformed：{outcome:?}");
        };
        assert!(
            message.contains("[CD_ONLINE_RESPONSE_TOO_LARGE]"),
            "必须带稳定错误码：{message}"
        );
        assert_eq!(mock.request_count(), 1);
        assert_eq!(client.cache_len(), 0);
    }

    #[test]
    #[ignore = "真实网络测试：需要 BLUSHIFT_ONLINE_TEST=1 且显式 --ignored"]
    fn live_musicbrainz_discid_lookup_is_env_gated() {
        // 真实网络测试：默认 #[ignore]；显式运行且设置 BLUSHIFT_ONLINE_TEST=1 才执行。
        if !live_online_tests_enabled() {
            return;
        }
        let transport: SharedTransport = Arc::new(crate::cd::online::http::UreqTransport::new());
        let client = MusicBrainzClient::new(transport);
        // whipper 测试夹具 `ladyhawke.toc` 对应的真实 DiscID（House of Heroes 等
        // 真实盘数据；仅作为「网络通路+JSON 结构」冒烟断言，不校验具体 release）。
        let outcome = client.lookup("KnpGsLhvH.lPrNc1PBL21lb9Bg4-");
        assert!(
            matches!(outcome, MbDiscidLookup::Found(_) | MbDiscidLookup::NotFound),
            "live MB 查询返回意外状态：{outcome:?}"
        );
        if let MbDiscidLookup::Found(result) = outcome {
            assert_eq!(result.discid, "KnpGsLhvH.lPrNc1PBL21lb9Bg4-");
        }
    }

    /// 真实网络测试总开关：`BLUSHIFT_ONLINE_TEST=1`。
    fn live_online_tests_enabled() -> bool {
        std::env::var("BLUSHIFT_ONLINE_TEST").as_deref() == Ok("1")
    }

    // ------------------------------------------------------------------
    // R89：release 详情（曲目列表）解析 / 候选映射 / 客户端行为
    // ------------------------------------------------------------------

    /// 接近真实 MB WS/2 `/release/{mbid}` 响应（两介质、曲目长度/艺术家齐全）。
    const RELEASE_JSON: &str = r#"{
        "id": "b6c2b7c7-0000-0000-0000-000000000001",
        "title": "Sample Album",
        "status": "Official",
        "date": "1999-05-25",
        "country": "GB",
        "barcode": "5012345678901",
        "track-count": 4,
        "artist-credit": [{"name": "Artist A", "joinphrase": "", "artist": {"id": "artist-1", "name": "Artist A"}}],
        "label-info": [{"catalog-number": "CAT-001", "label": {"id": "label-1", "name": "Sample Label"}}],
        "release-group": {"id": "group-1", "title": "Sample Album", "primary-type": "Album"},
        "media": [
            {
                "position": 1,
                "format": "CD",
                "track-count": 2,
                "tracks": [
                    {"position": 1, "number": "1", "title": "Track One", "length": 180000,
                     "recording": {"id": "rec-1", "title": "Track One", "length": 180000,
                        "artist-credit": [{"name": "Artist A", "artist": {"name": "Artist A"}}]}},
                    {"position": 2, "number": "2", "title": "Track Two", "length": 200000}
                ]
            },
            {
                "position": 2,
                "format": "CD",
                "track-count": 2,
                "tracks": [
                    {"position": 1, "number": "1", "title": "Track Three", "length": 210000},
                    {"position": 2, "number": "2", "title": "Track Four", "length": 220000}
                ]
            }
        ]
    }"#;

    #[test]
    fn r89_mbid_validation_is_strict_uuid() {
        assert!(is_valid_mbid("b6c2b7c7-0000-0000-0000-000000000001"));
        assert!(!is_valid_mbid(""));
        assert!(!is_valid_mbid("b6c2b7c7-0000-0000-0000-00000000000"));
        assert!(!is_valid_mbid("../../../etc/passwd"));
        assert!(!is_valid_mbid("b6c2b7c7_0000_0000_0000_000000000001"));
        assert!(!is_valid_mbid("b6c2b7c7-0000-0000-0000-00000000000g"));
        assert!(!is_valid_mbid(
            "b6c2b7c7-0000-0000-0000-000000000001?inc=evil"
        ));
    }

    #[test]
    fn r89_release_url_is_exact() {
        let url = release_lookup_url("b6c2b7c7-0000-0000-0000-000000000001");
        assert_eq!(
            url,
            "https://musicbrainz.org/ws/2/release/b6c2b7c7-0000-0000-0000-000000000001?fmt=json&inc=recordings+artist-credits+labels+release-groups+discids"
        );
        // DiskId → medium 选择依赖 release 详情里的 discs[].id。
        assert!(url.contains("+discids"), "{url}");
        assert!(MB_RELEASE_INC.contains("discids"));
    }

    #[test]
    fn r89_parse_release_detail_fields_and_tracks() {
        let detail = parse_release_response(RELEASE_JSON.as_bytes()).unwrap();
        assert_eq!(detail.id, "b6c2b7c7-0000-0000-0000-000000000001");
        assert_eq!(detail.title, "Sample Album");
        assert_eq!(detail.artist_string().as_deref(), Some("Artist A"));
        assert_eq!(detail.effective_track_count(), Some(4));
        assert_eq!(detail.effective_country().as_deref(), Some("GB"));
        assert_eq!(detail.format().as_deref(), Some("CD"));
        assert_eq!(detail.catalog_number().as_deref(), Some("CAT-001"));
        assert_eq!(detail.label_name().as_deref(), Some("Sample Label"));

        // 跨介质绝对序号：1..4（不是每介质重置）。
        let tracks = detail.tracks();
        assert_eq!(tracks.len(), 4);
        assert_eq!(
            tracks.iter().map(|track| track.number).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(tracks[0].title.as_deref(), Some("Track One"));
        assert_eq!(tracks[0].duration_ms, Some(180_000));
        assert_eq!(tracks[0].artist.as_deref(), Some("Artist A"));
        // 缺 recording 的曲目：标题/长度来自 track 级字段，不伪造艺术家。
        assert_eq!(tracks[1].title.as_deref(), Some("Track Two"));
        assert_eq!(tracks[1].artist, None);
        assert_eq!(tracks[2].title.as_deref(), Some("Track Three"));

        let candidate = detail.to_candidate(Some(4));
        assert_eq!(
            candidate.source,
            super::super::metadata::MetadataSource::MusicBrainz
        );
        assert_eq!(candidate.id, detail.id);
        assert_eq!(candidate.title, "Sample Album");
        assert_eq!(candidate.score, 8); // Official +4 / 音轨数一致 +3 / 有日期 +1
        assert_eq!(candidate.track_count, Some(4));
        assert_eq!(candidate.barcode.as_deref(), Some("5012345678901"));
        assert_eq!(candidate.catalog_number.as_deref(), Some("CAT-001"));
        assert!(!candidate.experimental);
    }

    /// 多碟 release 夹具：Disc 1 = 10 轨、Disc 2 = 12 轨。
    ///
    /// `include_discs = false` 模拟旧响应/旧夹具：medium 没有 `discs`。
    fn multi_disc_release_json(include_discs: bool) -> Vec<u8> {
        let tracks = |prefix: &str, count: u32| {
            (1..=count)
                .map(|position| {
                    serde_json::json!({
                        "position": position,
                        "number": position.to_string(),
                        "title": format!("{prefix} Track {position}"),
                        "length": 180_000,
                    })
                })
                .collect::<Vec<_>>()
        };
        let (discs_one, discs_two) = if include_discs {
            (
                serde_json::json!([{
                    "id": "disc-one-id", "sectors": 200_000, "offset-count": 10
                }]),
                serde_json::json!([{
                    "id": "disc-two-id", "sectors": 230_000, "offset-count": 12
                }]),
            )
        } else {
            (serde_json::json!([]), serde_json::json!([]))
        };
        serde_json::to_vec(&serde_json::json!({
            "id": "b6c2b7c7-0000-0000-0000-000000000001",
            "title": "Two Disc Album",
            "media": [
                {
                    "position": 1,
                    "format": "CD",
                    "track-count": 10,
                    "discs": discs_one,
                    "tracks": tracks("Disc 1", 10),
                },
                {
                    "position": 2,
                    "format": "CD",
                    "track-count": 12,
                    "discs": discs_two,
                    "tracks": tracks("Disc 2", 12),
                }
            ],
        }))
        .unwrap()
    }

    #[test]
    fn m12_discid_selects_matching_medium_on_multi_disc_release() {
        let body = multi_disc_release_json(true);
        let detail = parse_release_response(&body).unwrap();
        assert_eq!(detail.media[0].discs[0].id, "disc-one-id");
        assert_eq!(detail.media[1].discs[0].id, "disc-two-id");

        // 无 DiscID 的旧 `tracks()` 仍把全部碟拼成 1..=22（兼容旧调用方）。
        assert_eq!(detail.tracks().len(), 22);

        // 插入 Disc 2：只选 12 轨，序号 1..=12，不混入 Disc 1 曲目。
        assert_eq!(detail.medium_index_for_discid("disc-two-id"), Some(1));
        let tracks = detail.tracks_for_discid("disc-two-id");
        assert_eq!(tracks.len(), 12);
        assert_eq!(tracks[0].number, 1);
        assert_eq!(tracks[0].title.as_deref(), Some("Disc 2 Track 1"));
        assert_eq!(tracks[11].number, 12);
        assert_eq!(tracks[11].title.as_deref(), Some("Disc 2 Track 12"));
        assert_eq!(
            detail.effective_track_count_for_discid("disc-two-id"),
            Some(12),
            "必须选 Disc 2（12 轨），不能取 Disc 1（10 轨）"
        );

        // Disc 1 同样按 id 命中 10 轨（不是 release 汇总 22 轨）。
        assert_eq!(
            detail.effective_track_count_for_discid("disc-one-id"),
            Some(10)
        );
        assert_eq!(detail.tracks_for_discid("disc-one-id").len(), 10);

        // 未知 DiscID：多碟且无唯一音轨数 → 回退全部曲目（旧行为），不假选第一碟。
        assert_eq!(detail.tracks_for_discid("unknown-discid").len(), 22);
    }

    #[test]
    fn m12_discid_selection_falls_back_to_unique_track_count_without_discs() {
        let body = multi_disc_release_json(false);
        let detail = parse_release_response(&body).unwrap();
        assert!(detail.media.iter().all(|medium| medium.discs.is_empty()));

        // 旧响应缺 `discs`：本地 TOC 12 轨时唯一命中 Disc 2。
        assert_eq!(
            detail.medium_index_for_discid_with_track_count("local-discid", 12),
            Some(1)
        );
        let tracks = detail.tracks_for_discid_with_track_count("local-discid", 12);
        assert_eq!(tracks.len(), 12);
        assert_eq!(tracks[0].title.as_deref(), Some("Disc 2 Track 1"));
        assert_eq!(
            detail.medium_index_for_discid_with_track_count("local-discid", 10),
            Some(0)
        );
        // 音轨数不唯一（22）→ None，不静默选第一碟。
        assert_eq!(
            detail.medium_index_for_discid_with_track_count("local-discid", 22),
            None
        );
    }

    #[test]
    fn m12_single_medium_without_discs_keeps_legacy_fallback() {
        let body = serde_json::to_vec(&serde_json::json!({
            "id": "b6c2b7c7-0000-0000-0000-000000000002",
            "title": "Single Disc",
            "media": [{
                "position": 1,
                "format": "CD",
                "track-count": 3,
                "tracks": [
                    {"position": 1, "title": "One"},
                    {"position": 2, "title": "Two"},
                    {"position": 3, "title": "Three"}
                ]
            }]
        }))
        .unwrap();
        let detail = parse_release_response(&body).unwrap();
        assert_eq!(detail.medium_index_for_discid("whatever"), Some(0));
        assert_eq!(detail.tracks_for_discid("whatever").len(), 3);
        assert_eq!(
            detail.effective_track_count_for_discid("whatever"),
            Some(3)
        );
    }

    #[test]
    fn r89_parse_release_rejects_missing_id_or_title() {
        assert!(parse_release_response(br#"{"title": "no id"}"#).is_err());
        assert!(parse_release_response(br#"{"id": "only-id"}"#).is_err());
        assert!(parse_release_response(b"not json").is_err());
    }

    #[test]
    fn r89_client_fetches_release_detail_with_headers_and_cache() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(RELEASE_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), MB_MIN_INTERVAL);
        let mbid = "b6c2b7c7-0000-0000-0000-000000000001";

        let outcome = client.lookup_release(mbid);
        let MbReleaseLookup::Found(detail) = outcome else {
            panic!("应获取 release 详情：{outcome:?}");
        };
        assert_eq!(detail.effective_track_count(), Some(4));
        assert_eq!(
            mock.request_urls(),
            vec![release_lookup_url(mbid)],
            "URL 必须精确"
        );
        assert_eq!(mock.requests()[0].headers[0].0, "User-Agent");
        assert_eq!(
            mock.requests()[0].headers[1],
            ("Accept".to_owned(), "application/json".to_owned())
        );

        // 缓存命中：不再请求、不触发限流。
        assert!(client.lookup_release(mbid).is_found());
        assert_eq!(mock.request_count(), 1);
        assert!(clock.sleeps().is_empty());
        assert_eq!(client.release_cache_len(), 1);
    }

    #[test]
    fn r89_client_rejects_invalid_mbid_without_request() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        let outcome = client.lookup_release("not-a-valid-mbid");
        let MbReleaseLookup::Malformed { message } = outcome else {
            panic!("非法 MBID 必须 Malformed：{outcome:?}");
        };
        assert!(message.contains("MBID"));
        assert_eq!(mock.request_count(), 0, "非法 MBID 不得发请求");
    }

    #[test]
    fn r89_client_maps_404_and_5xx_and_cancels_before_request() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        // R100：release 详情接入 R88 RetryPolicy::metadata()（3 次）；5xx 耗尽 → Network。
        for _ in 0..3 {
            mock.push_status(503);
        }
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), MB_MIN_INTERVAL);
        let mbid = "b6c2b7c7-0000-0000-0000-000000000001";
        assert_eq!(client.lookup_release(mbid), MbReleaseLookup::NotFound);
        let failed = client.lookup_release("b6c2b7c7-0000-0000-0000-000000000002");
        let MbReleaseLookup::Network { message } = failed else {
            panic!("503 重试耗尽后必须是 Network：{failed:?}");
        };
        assert!(message.contains("[CD_ONLINE_NETWORK_FAILURE]"), "{message}");
        assert!(message.contains("attempts=3"), "{message}");

        // 取消后：不再发请求（网络失败 → 无过期缓存 → Network）。
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = crate::cd::online::http::HttpGate::from_cancel(&check);
        let (outcome, stale) =
            client.lookup_release_with("b6c2b7c7-0000-0000-0000-000000000003", &gate);
        assert!(
            matches!(outcome, MbReleaseLookup::Network { .. }),
            "{outcome:?}"
        );
        assert!(stale.is_none());
        assert_eq!(mock.request_count(), 4, "取消后不得再发请求：{outcome:?}");
    }

    #[test]
    fn r89_client_release_detail_stale_cache_fallback() {
        let mock = Arc::new(MockTransport::new());
        mock.push_json(RELEASE_JSON);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone(), MB_MIN_INTERVAL);
        let mbid = "b6c2b7c7-0000-0000-0000-000000000001";
        assert!(client.lookup_release(mbid).is_found());
        clock.advance(Duration::from_secs(2 * 3600));
        mock.push_timeout("offline");
        let gate = crate::cd::online::http::HttpGate::never();
        let (outcome, stale_age) = client.lookup_release_with(mbid, &gate);
        assert!(outcome.is_found(), "离线应回退过期缓存：{outcome:?}");
        assert!(stale_age.is_some());
    }

    // ─── R100：release 详情接 R88 重试 + 重定向最终 URL 白名单 ───────────

    #[test]
    fn r100_release_detail_retries_then_succeeds() {
        let mock = Arc::new(MockTransport::new());
        mock.push_status(503);
        mock.push_json(RELEASE_JSON);
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        let outcome = client.lookup_release("b6c2b7c7-0000-0000-0000-000000000001");
        assert!(outcome.is_found(), "{outcome:?}");
        assert_eq!(mock.request_count(), 2, "5xx 后重试成功");
    }

    #[test]
    fn r100_release_detail_cross_domain_redirect_is_rejected() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(200, Some("application/json"), RELEASE_JSON)
                .with_final_url("https://evil.test/release.json"),
        );
        let client = mock_client(mock.clone(), TestClock::new(), MB_MIN_INTERVAL);
        let outcome = client.lookup_release("b6c2b7c7-0000-0000-0000-000000000001");
        let MbReleaseLookup::Malformed { message } = outcome else {
            panic!("跨域重定向必须拒绝：{outcome:?}");
        };
        assert!(message.contains("CD_ONLINE_REDIRECT_REJECTED"), "{message}");
        assert!(message.contains("evil.test"), "{message}");
        assert_eq!(mock.request_count(), 1, "确定性拒绝不重试");
    }
}
