//! 多源 CD 元数据统一模型（R89–R92）。
//!
//! MusicBrainz / Discogs / iTunes / 实验性平台 URL 源的查询结果在编排层统一
//! 收敛为本模块的 [`MetadataCandidate`]（候选摘要）、[`MetadataRelease`]
//! （用户选中的候选 + 曲目列表）与 [`MetadataCover`]（封面字节），前端只认
//! 这一套 DTO，用 `source` 字段渲染来源徽标。
//!
//! 设计约束：
//! - **来源只读**：本模块不发起任何协议请求；图片下载经 [`fetch_image_bytes`] /
//!   [`fetch_image_bytes_with_hosts`]，走 R88 有界重试（10 MiB 上限）并校验图片魔数 +
//!   （可选）重定向最终 URL 白名单（R100）；
//! - **不伪造**：缺字段保持 `None`；错误由各源客户端以枚举返回，编排层写入
//!   [`MetadataSourceStatus`]，绝不 panic、绝不把失败当成功；
//! - **候选排序确定性**：来源优先级（默认 MusicBrainz 优先）→ 分数降序 →
//!   来源 id → 标题，便于 UI 与单测稳定。

use super::CoverArtStatus;
use super::http::{HttpTransport, MAX_COVER_RESPONSE_BYTES};

/// 元数据来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MetadataSource {
    /// MusicBrainz（DiscID + release 详情）。
    MusicBrainz,
    /// Discogs（只读；个人 token）。
    Discogs,
    /// iTunes Search API（公开、文本搜索）。
    Itunes,
    /// Apple Music 平台 URL（实验性；内部走 iTunes Lookup）。
    AppleMusic,
    /// Spotify 平台 URL（实验性；公开 oEmbed）。
    Spotify,
    /// 网易云平台 URL（实验性；公开页面 JSON-LD/OG）。
    Netease,
}

impl MetadataSource {
    /// 全部来源（固定顺序 = 默认优先级）。
    pub const ALL: [MetadataSource; 6] = [
        MetadataSource::MusicBrainz,
        MetadataSource::Discogs,
        MetadataSource::Itunes,
        MetadataSource::AppleMusic,
        MetadataSource::Spotify,
        MetadataSource::Netease,
    ];

    /// 稳定 id（序列化/设置文件/日志使用；大小写不敏感解析）。
    pub fn id(self) -> &'static str {
        match self {
            MetadataSource::MusicBrainz => "musicbrainz",
            MetadataSource::Discogs => "discogs",
            MetadataSource::Itunes => "itunes",
            MetadataSource::AppleMusic => "appleMusic",
            MetadataSource::Spotify => "spotify",
            MetadataSource::Netease => "netease",
        }
    }

    /// 中文标签（UI 来源徽标）。
    pub fn label(self) -> &'static str {
        match self {
            MetadataSource::MusicBrainz => "MusicBrainz",
            MetadataSource::Discogs => "Discogs",
            MetadataSource::Itunes => "iTunes",
            MetadataSource::AppleMusic => "Apple Music（实验性）",
            MetadataSource::Spotify => "Spotify（实验性）",
            MetadataSource::Netease => "网易云音乐（实验性）",
        }
    }

    /// 解析来源 id（大小写不敏感；未知返回 `None`）。
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::ALL
            .into_iter()
            .find(|source| source.id().eq_ignore_ascii_case(value))
    }

    /// 默认优先级（MusicBrainz 优先）。
    pub fn default_priority() -> Vec<MetadataSource> {
        Self::ALL.to_vec()
    }

    /// 是否实验性平台源（需要风险二次确认）。
    pub fn is_experimental(self) -> bool {
        matches!(
            self,
            MetadataSource::AppleMusic | MetadataSource::Spotify | MetadataSource::Netease
        )
    }

    /// 是否支持文本搜索（iTunes / Discogs；MB 只认 DiscID）。
    pub fn is_text_search(self) -> bool {
        matches!(self, MetadataSource::Discogs | MetadataSource::Itunes)
    }
}

impl Default for MetadataSource {
    fn default() -> Self {
        Self::MusicBrainz
    }
}

/// 候选类型：整张 release 或单曲。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum CandidateKind {
    /// 整张 release（可拉取曲目列表）。
    #[default]
    Release,
    /// 单曲（曲目列表可能不可得，如实标注）。
    Track,
}

impl CandidateKind {
    /// 稳定 id（序列化用）。
    pub fn id(self) -> &'static str {
        match self {
            CandidateKind::Release => "release",
            CandidateKind::Track => "track",
        }
    }
}

/// 一个统一候选（多源合并后展示/选择）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetadataCandidate {
    /// 来源。
    pub source: MetadataSource,
    /// 来源内稳定 id（MBID / Discogs release id / iTunes collectionId|trackId / 平台 URL）。
    pub id: String,
    /// 候选类型。
    pub kind: CandidateKind,
    /// 标题（release / track 名）。
    pub title: String,
    /// 艺术家显示名。
    pub artist: Option<String>,
    /// 发行日期（`YYYY` / `YYYY-MM-DD`）。
    pub date: Option<String>,
    /// 国家/地区。
    pub country: Option<String>,
    /// 音轨数（单曲/未知为 `None`）。
    pub track_count: Option<u32>,
    /// 排序分（越高越优先；各源内部评分口径）。
    pub score: i32,
    /// 排序理由（中文；UI 展示）。
    pub score_reasons: Vec<String>,
    /// 发行状态（Official / Promotion …）。
    pub release_status: Option<String>,
    /// 介质格式（CD / Digital Media …）。
    pub format: Option<String>,
    /// 厂牌。
    pub label: Option<String>,
    /// 厂牌目录号（**不写 CUE CATALOG**；CATALOG 只用数字 UPC/EAN）。
    pub catalog_number: Option<String>,
    /// 条形码/UPC/EAN。
    pub barcode: Option<String>,
    /// 封面预览 URL（仅展示/下载候选；不自动嵌入）。
    pub artwork_url: Option<String>,
    /// 来源页面 URL（平台 URL 源/诊断用）。
    pub source_url: Option<String>,
    /// 实验性/未验证来源（UI 徽标）。
    pub experimental: bool,
}

impl MetadataCandidate {
    /// 构造最小候选（builder 起点）。
    pub fn new(source: MetadataSource, id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            source,
            id: id.into(),
            kind: CandidateKind::Release,
            title: title.into(),
            experimental: source.is_experimental(),
            ..Self::default()
        }
    }

    /// 来源排序位次（未列出 → 末尾；相同优先级按来源枚举顺序）。
    pub fn priority_rank(&self, priority: &[MetadataSource]) -> usize {
        priority
            .iter()
            .position(|source| *source == self.source)
            .unwrap_or_else(|| priority.len() + source_order(self.source))
    }

    /// 一行摘要（日志/UI 用；不伪装缺失字段）。
    pub fn summary_line(&self) -> String {
        let mut parts = vec![format!("[{}] {}", self.source.label(), self.title)];
        if let Some(artist) = &self.artist {
            parts.push(format!("— {artist}"));
        }
        if let Some(date) = &self.date {
            parts.push(format!("({date})"));
        }
        if let Some(count) = self.track_count {
            parts.push(format!("{count} 轨"));
        }
        parts.push(format!("评分 {}", self.score));
        parts.join(" ")
    }
}

/// 来源在固定枚举中的顺序（优先级列表未列出的来源按此兜底）。
fn source_order(source: MetadataSource) -> usize {
    MetadataSource::ALL
        .iter()
        .position(|item| *item == source)
        .unwrap_or(usize::MAX)
}

/// 一条曲目（用户确认后写入用户文件；本模块不落盘）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetadataTrack {
    /// 曲目序号（1 基；多碟时取绝对序号由调用方决定）。
    pub number: u32,
    /// 曲名。
    pub title: Option<String>,
    /// 曲目艺术家。
    pub artist: Option<String>,
    /// 时长（毫秒）。
    pub duration_ms: Option<u32>,
    /// ISRC。
    pub isrc: Option<String>,
}

impl MetadataTrack {
    /// 曲名/艺术家是否都缺失（UI 可据此提示「无可写字段」）。
    pub fn is_empty(&self) -> bool {
        self.title.as_deref().unwrap_or_default().is_empty()
            && self.artist.as_deref().unwrap_or_default().is_empty()
            && self.isrc.as_deref().unwrap_or_default().is_empty()
    }
}

/// 用户选中的候选 + 该候选的曲目列表（拉取失败时曲目为空，不伪造）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataRelease {
    /// 选中的候选（含来源/字段）。
    pub candidate: MetadataCandidate,
    /// 曲目列表（可能为空：详情接口失败/单曲候选/离线）。
    pub tracks: Vec<MetadataTrack>,
    /// 非致命说明（例如「曲目列表不可得」「已离线，仅展示候选字段」）。
    pub warnings: Vec<String>,
}

/// 封面结果（多源统一；`id` 为来源内 release id）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataCover {
    /// 归一化状态（复用 CAA 的状态枚举）。
    pub status: CoverArtStatus,
    /// 封面来源。
    pub source: MetadataSource,
    /// 来源内 release id。
    pub id: String,
    /// 实际下载 URL。
    pub url: Option<String>,
    /// 图片字节（成功时）。
    pub bytes: Option<Vec<u8>>,
    /// 原因/降级说明。
    pub message: Option<String>,
}

impl MetadataCover {
    /// 空封面结果（未请求/失败）。
    pub fn empty(
        status: CoverArtStatus,
        source: MetadataSource,
        id: impl Into<String>,
        message: Option<String>,
    ) -> Self {
        Self {
            status,
            source,
            id: id.into(),
            url: None,
            bytes: None,
            message,
        }
    }
}

/// 单个来源的查询状态（UI 来源徽标 + 可复制的降级原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataSourceStatus {
    /// 来源。
    pub source: MetadataSource,
    /// 状态：`found` / `notFound` / `disabled` / `offline` / `error` / `notChecked`。
    pub status: String,
    /// 说明/降级原因。
    pub message: Option<String>,
}

impl MetadataSourceStatus {
    /// 构造。
    pub fn new(source: MetadataSource, status: impl Into<String>, message: Option<String>) -> Self {
        Self {
            source,
            status: status.into(),
            message,
        }
    }

    /// 是否 `found`。
    pub fn is_found(&self) -> bool {
        self.status == "found"
    }
}

/// 一次「按名称/条码搜索」的候选结果（不含 TOC；R91 搜索入口使用）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetadataSearchReport {
    /// 规范化后的查询串（`None` = 空/非法，未发起请求）。
    pub query: Option<String>,
    /// 合并后的候选（已排序）。
    pub candidates: Vec<MetadataCandidate>,
    /// 各来源状态。
    pub sources: Vec<MetadataSourceStatus>,
    /// 非致命告警（限流/过期缓存/来源关闭等）。
    pub warnings: Vec<String>,
}

/// 一次「多源元数据查询」的完整结果（命令层映射为 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscMetadataReport {
    /// MusicBrainz DiscID 查询结果（兼容旧 DTO）。
    pub musicbrainz: super::MbReport,
    /// 合并后的候选（已按来源优先级 + 分数排序）。
    pub candidates: Vec<MetadataCandidate>,
    /// 默认/用户选中的候选 + 曲目（可能为 `None`：无候选）。
    pub selected: Option<MetadataRelease>,
    /// 封面结果（`fetch_cover=false` 时为 `None`）。
    pub cover: Option<MetadataCover>,
    /// 各来源状态。
    pub sources: Vec<MetadataSourceStatus>,
    /// 非致命告警（限流/过期缓存/详情拉取失败等）。
    pub warnings: Vec<String>,
}

impl DiscMetadataReport {
    /// 默认选中的候选（排序第一）。
    pub fn best_candidate(&self) -> Option<&MetadataCandidate> {
        self.candidates.first()
    }
}

/// 按「来源优先级 → 分数降序 → 来源 → 标题」排序（确定性）。
pub fn rank_candidates(candidates: &mut [MetadataCandidate], priority: &[MetadataSource]) {
    candidates.sort_by(|left, right| {
        left.priority_rank(priority)
            .cmp(&right.priority_rank(priority))
            .then_with(|| right.score.cmp(&left.score))
            .then_with(|| source_order(left.source).cmp(&source_order(right.source)))
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.id.cmp(&right.id))
    });
}

/// 合并多个来源的候选：同 `(source, id)` 去重（保留先出现者），再排序。
pub fn merge_candidates(
    groups: Vec<Vec<MetadataCandidate>>,
    priority: &[MetadataSource],
) -> Vec<MetadataCandidate> {
    let mut merged: Vec<MetadataCandidate> = Vec::new();
    for group in groups {
        for candidate in group {
            if candidate.id.is_empty() {
                continue;
            }
            let exists = merged
                .iter()
                .any(|item| item.source == candidate.source && item.id == candidate.id);
            if !exists {
                merged.push(candidate);
            }
        }
    }
    rank_candidates(&mut merged, priority);
    merged
}

/// 文本搜索查询串规范化：trim + 合并空白 + 丢弃控制字符 + 上限 200 字符。
///
/// 返回 `None` 表示空/全控制字符（调用方直接跳过文本源，不发请求）。
pub fn normalize_search_query(query: &str) -> Option<String> {
    let mut output = String::new();
    let mut last_space = false;
    for ch in query.chars() {
        if ch.is_control() {
            continue;
        }
        if ch.is_whitespace() {
            if !last_space && !output.is_empty() {
                output.push(' ');
            }
            last_space = true;
            continue;
        }
        last_space = false;
        output.push(ch);
        if output.chars().count() >= 200 {
            break;
        }
    }
    let trimmed = output.trim().to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// 由「艺术家 + 标题」拼文本搜索串（任一缺失时只用另一个；都空返回 `None`）。
pub fn build_search_query(artist: Option<&str>, title: Option<&str>) -> Option<String> {
    let artist = artist.map(str::trim).filter(|value| !value.is_empty());
    let title = title.map(str::trim).filter(|value| !value.is_empty());
    match (artist, title) {
        (Some(artist), Some(title)) => normalize_search_query(&format!("{artist} {title}")),
        (Some(artist), None) => normalize_search_query(artist),
        (None, Some(title)) => normalize_search_query(title),
        (None, None) => None,
    }
}

/// Keep HTTP cancellation and timeout separate from a bad URL, image or HTTP response.
#[derive(Debug)]
pub struct CoverFetchError {
    pub status: CoverArtStatus,
    pub message: String,
}

impl CoverFetchError {
    pub(super) fn failed(message: impl Into<String>) -> Self {
        Self {
            status: CoverArtStatus::Error,
            message: message.into(),
        }
    }

    fn interrupted(message: String) -> Self {
        Self {
            status: CoverArtStatus::Offline,
            message,
        }
    }
}

/// 下载一张封面图片（多源共用）：仅 HTTPS、有界（10 MiB）、必须 JPEG/PNG 魔数。
///
/// 只返回字节，不落盘；命令层在用户确认/抓轨时才写用户缓存文件。
/// `gate` 非空时在发请求前检查取消/截止预算（抓轨前自动查询/用户取消）。
///
/// R100：封面下载同样经 [`super::http::get_with_retry`]（有界重试/取消/超时/
/// 结构化错误）；本入口不限制主机，供内部/测试使用；生产客户端必须用
/// [`fetch_image_bytes_with_hosts`] 传入来源白名单（防跨域重定向）。
pub fn fetch_image_bytes(
    transport: &dyn HttpTransport,
    url: &str,
    user_agent: &str,
    gate: Option<&super::HttpGate<'_>>,
) -> Result<Vec<u8>, CoverFetchError> {
    fetch_image_bytes_with_hosts(transport, url, user_agent, gate, None)
}

/// [`fetch_image_bytes`] + 来源主机白名单（R100：请求 URL 与重定向最终 URL 都校验）。
pub fn fetch_image_bytes_with_hosts(
    transport: &dyn HttpTransport,
    url: &str,
    user_agent: &str,
    gate: Option<&super::HttpGate<'_>>,
    allow: Option<&super::http::HostAllowlist>,
) -> Result<Vec<u8>, CoverFetchError> {
    if !url.starts_with("https://") {
        return Err(CoverFetchError::failed(format!(
            "封面 URL 不是 HTTPS（已拒绝）：{url}"
        )));
    }
    let never_gate;
    let gate = match gate {
        Some(gate) => gate,
        None => {
            never_gate = super::HttpGate::never();
            &never_gate
        }
    };
    if gate.should_abort() {
        return Err(CoverFetchError::interrupted(gate.abort_message()));
    }
    let headers = [
        ("User-Agent", user_agent),
        ("Accept", "image/jpeg, image/png, image/*;q=0.8"),
    ];
    // R100：统一经 R88 有界重试（最多 3 次尝试、退避/取消/预算感知）+ 白名单。
    let response = super::http::get_with_retry_allowed(
        transport,
        "COVER",
        url,
        &headers,
        MAX_COVER_RESPONSE_BYTES,
        gate,
        super::http::RetryPolicy::metadata(),
        allow,
    )
    .map_err(|diagnostics| {
        if diagnostics.interrupted() {
            CoverFetchError::interrupted(diagnostics.describe())
        } else {
            CoverFetchError::failed(diagnostics.describe())
        }
    })?;
    if !response.is_success() {
        return Err(CoverFetchError::failed(format!(
            "封面下载失败：HTTP {}",
            response.status
        )));
    }
    // FLAC PICTURE 只接受 JPEG/PNG；GIF/WebP 等即使能识别也不能嵌入，按失败处理（不伪造封面）。
    if image_mime(&response.body).is_none() {
        return Err(CoverFetchError::failed(
            "封面响应不是可写入 FLAC 的 JPEG/PNG 图片",
        ));
    }
    Ok(response.body)
}

/// 图片 MIME（由魔数判定；未知返回 `None`）。
pub fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    crate::cd::encoder::detect_image_mime(bytes)
}

/// 解析图片像素尺寸（PNG IHDR / JPEG SOF；解析失败返回 `None`）。
///
/// 用于验证 iTunes artwork 尺寸替换（官方未承诺 `100x100` → `1000x1000` 一定可用）：
/// 尺寸校验失败时调用方回退原始 100 图。
pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG：8 字节签名 + IHDR（长度 13，类型 IHDR，宽/高各 4 字节大端）。
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() >= 24 && bytes[..8] == PNG_SIGNATURE && &bytes[12..16] == b"IHDR" {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if width > 0 && height > 0 {
            return Some((width, height));
        }
        return None;
    }
    // JPEG：跳过 0xFFD8 后扫描段；SOF0/1/2/… 段内 [precision][height:2][width:2]。
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut index = 2usize;
        while index + 1 < bytes.len() {
            if bytes[index] != 0xFF {
                index += 1;
                continue;
            }
            let mut marker = bytes[index + 1];
            let mut cursor = index + 2;
            while marker == 0xFF && cursor < bytes.len() {
                marker = bytes[cursor];
                cursor += 1;
            }
            if marker == 0xD8 || marker == 0xD9 {
                index = cursor;
                continue;
            }
            if cursor + 1 >= bytes.len() {
                return None;
            }
            let segment_len = u16::from_be_bytes([bytes[cursor], bytes[cursor + 1]]) as usize;
            let data_start = cursor + 2;
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof {
                if data_start + 5 > bytes.len() {
                    return None;
                }
                let height = u16::from_be_bytes([bytes[data_start + 1], bytes[data_start + 2]]);
                let width = u16::from_be_bytes([bytes[data_start + 3], bytes[data_start + 4]]);
                if width > 0 && height > 0 {
                    return Some((u32::from(width), u32::from(height)));
                }
                return None;
            }
            if segment_len < 2 {
                return None;
            }
            index = cursor + segment_len;
        }
    }
    None
}

/// 默认 iTunes storefront（系统区域无法判定时用 `us`；设置层负责覆盖）。
pub const DEFAULT_STOREFRONT: &str = "us";

/// 查询超时钳制（命令参数 `timeoutMs`；抓轨前自动查询用 15 s 有界超时）。
///
/// - `None` → `None`（不设截止时刻，沿用单次请求超时）；
/// - 钳制到 2 s..=120 s，避免前端传 0/超大值导致永久阻塞或立即中止。
pub fn clamp_lookup_timeout(requested_ms: Option<u64>) -> Option<std::time::Duration> {
    const MIN_MS: u64 = 2_000;
    const MAX_MS: u64 = 120_000;
    requested_ms.map(|ms| std::time::Duration::from_millis(ms.clamp(MIN_MS, MAX_MS)))
}

/// 抓轨前自动查询的有界超时（15 s；超时/失败继续抓轨）。
pub const AUTO_LOOKUP_BEFORE_RIP_TIMEOUT_MS: u64 = 15_000;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::http::MockTransport;
    use std::sync::Arc;

    fn candidate(source: MetadataSource, id: &str, title: &str, score: i32) -> MetadataCandidate {
        MetadataCandidate {
            source,
            id: id.to_owned(),
            title: title.to_owned(),
            score,
            ..MetadataCandidate::default()
        }
    }

    #[test]
    fn source_ids_roundtrip_and_labels() {
        for source in MetadataSource::ALL {
            assert_eq!(MetadataSource::parse(source.id()), Some(source));
            assert!(!source.label().is_empty());
        }
        assert_eq!(
            MetadataSource::parse("MUSICBRAINZ"),
            Some(MetadataSource::MusicBrainz)
        );
        assert_eq!(
            MetadataSource::parse("appleMusic"),
            Some(MetadataSource::AppleMusic)
        );
        assert_eq!(MetadataSource::parse("unknown"), None);
        assert!(MetadataSource::AppleMusic.is_experimental());
        assert!(!MetadataSource::MusicBrainz.is_experimental());
        assert!(MetadataSource::Itunes.is_text_search());
        assert!(!MetadataSource::AppleMusic.is_text_search());
        assert_eq!(MetadataSource::default(), MetadataSource::MusicBrainz);
    }

    #[test]
    fn ranking_respects_priority_then_score_then_source() {
        let mut candidates = vec![
            candidate(MetadataSource::Itunes, "it-1", "B", 90),
            candidate(MetadataSource::Discogs, "dg-1", "C", 10),
            candidate(MetadataSource::MusicBrainz, "mb-low", "A", 1),
            candidate(MetadataSource::MusicBrainz, "mb-high", "D", 8),
        ];
        rank_candidates(&mut candidates, &MetadataSource::default_priority());
        assert_eq!(
            candidates
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["mb-high", "mb-low", "dg-1", "it-1"]
        );

        // 自定义优先 Discogs → Discogs 在前，其余按默认顺序。
        let priority = vec![
            MetadataSource::Discogs,
            MetadataSource::MusicBrainz,
            MetadataSource::Itunes,
        ];
        rank_candidates(&mut candidates, &priority);
        assert_eq!(candidates[0].id, "dg-1");
        assert_eq!(candidates[1].id, "mb-high");
    }

    #[test]
    fn merge_dedupes_same_source_id_and_skips_empty_ids() {
        let groups = vec![
            vec![candidate(MetadataSource::MusicBrainz, "same", "First", 5)],
            vec![
                candidate(MetadataSource::MusicBrainz, "same", "Dup", 9),
                candidate(MetadataSource::Discogs, "same", "Discogs same id ok", 2),
                candidate(MetadataSource::Itunes, "", "empty id", 99),
            ],
        ];
        let merged = merge_candidates(groups, &MetadataSource::default_priority());
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title, "First");
        assert!(
            merged
                .iter()
                .all(|item| item.id != "" && item.title != "Dup")
        );
    }

    #[test]
    fn search_query_normalization_trims_and_caps() {
        assert_eq!(normalize_search_query("  A   B  "), Some("A B".to_owned()));
        assert_eq!(normalize_search_query("\u{0}\u{1}  "), None);
        assert_eq!(normalize_search_query(""), None);
        assert_eq!(
            normalize_search_query("a".repeat(300).as_str())
                .unwrap()
                .chars()
                .count(),
            200
        );
        assert_eq!(
            build_search_query(Some(" Artist "), Some("Album")),
            Some("Artist Album".to_owned())
        );
        assert_eq!(
            build_search_query(None, Some("Album")),
            Some("Album".to_owned())
        );
        assert_eq!(build_search_query(None, None), None);
    }

    #[test]
    fn timeout_is_clamped_to_documented_bounds() {
        assert_eq!(clamp_lookup_timeout(None), None);
        assert_eq!(
            clamp_lookup_timeout(Some(0)),
            Some(std::time::Duration::from_millis(2_000))
        );
        assert_eq!(
            clamp_lookup_timeout(Some(15_000)),
            Some(std::time::Duration::from_millis(15_000))
        );
        assert_eq!(
            clamp_lookup_timeout(Some(u64::MAX)),
            Some(std::time::Duration::from_millis(120_000))
        );
        assert_eq!(AUTO_LOOKUP_BEFORE_RIP_TIMEOUT_MS, 15_000);
    }

    #[test]
    fn candidate_summary_does_not_fabricate_missing_fields() {
        let item = candidate(MetadataSource::Discogs, "123", "Title", 7);
        let summary = item.summary_line();
        assert!(summary.contains("[Discogs] Title"));
        assert!(!summary.contains("—"));
        assert!(!summary.contains("轨"));
        assert_eq!(item.priority_rank(&MetadataSource::default_priority()), 1);
    }

    #[test]
    fn fetch_image_rejects_http_and_non_image_and_oversize() {
        let mock = Arc::new(MockTransport::new());
        let error = fetch_image_bytes(&*mock, "http://img.test/a.jpg", "ua/1", None).unwrap_err();
        assert_eq!(error.status, CoverArtStatus::Error);
        assert!(error.message.contains("HTTPS"));
        assert_eq!(mock.request_count(), 0);

        mock.push_bytes(Some("text/html"), b"<html>oops".to_vec());
        let error = fetch_image_bytes(&*mock, "https://img.test/a.jpg", "ua/1", None).unwrap_err();
        assert!(error.message.contains("图片"));

        mock.push_bytes(Some("image/jpeg"), vec![0xFF, 0xD8, 0xFF, 0xE0]);
        let bytes = fetch_image_bytes(&*mock, "https://img.test/a.jpg", "ua/1", None).unwrap();
        assert_eq!(bytes.len(), 4);

        mock.push_bytes(Some("image/jpeg"), vec![0u8; MAX_COVER_RESPONSE_BYTES + 1]);
        let error =
            fetch_image_bytes(&*mock, "https://img.test/big.jpg", "ua/1", None).unwrap_err();
        assert_eq!(error.status, CoverArtStatus::Error);
        assert!(error.message.contains("CD_ONLINE_RESPONSE_TOO_LARGE"));

        let requests = mock.requests();
        assert!(
            requests
                .iter()
                .all(|request| request.url.starts_with("https://"))
        );
        assert_eq!(image_mime(&[0xFF, 0xD8, 0xFF]), Some("image/jpeg"));
        assert_eq!(image_mime(b"nope"), None);
    }

    #[test]
    fn fetch_image_respects_cancel_gate_without_request() {
        use crate::cd::online::HttpGate;
        let mock = Arc::new(MockTransport::new());
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = HttpGate::from_cancel(&check);
        let error =
            fetch_image_bytes(&*mock, "https://img.test/a.jpg", "ua/1", Some(&gate)).unwrap_err();
        assert_eq!(error.status, CoverArtStatus::Offline);
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn cover_failure_uses_http_classification_not_the_message() {
        let mock = MockTransport::new();
        let url = "https://img.test/cover.jpg";
        // A URL in an ordinary error can contain words used in translated messages.
        let error =
            fetch_image_bytes(&mock, "http://img.test/取消-超时.jpg", "ua/1", None).unwrap_err();
        assert_eq!(error.status, CoverArtStatus::Error);
        assert_eq!(mock.request_count(), 0);
        for _ in 0..3 {
            mock.push_timeout("connect timed out");
        }
        let error = fetch_image_bytes(&mock, url, "ua/1", None).unwrap_err();
        assert_eq!(error.status, CoverArtStatus::Offline);
        assert_eq!(mock.request_count(), 3);
    }

    #[test]
    fn image_dimensions_parses_png_and_jpeg() {
        // PNG：签名 + 长度(13) + "IHDR" + 宽 800 高 600。
        let mut png = Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&800u32.to_be_bytes());
        png.extend_from_slice(&600u32.to_be_bytes());
        assert_eq!(image_dimensions(&png), Some((800, 600)));

        // JPEG：SOI + APP0(len=4) + SOF0[precision=8][height=100][width=200]。
        let jpeg = [
            0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00,
            0x64, 0x00, 0xC8, 0x00, 0x00, 0x00,
        ];
        assert_eq!(image_dimensions(&jpeg), Some((200, 100)));

        assert_eq!(image_dimensions(b"not an image"), None);
        assert_eq!(image_dimensions(&[0xFF, 0xD8]), None);
    }
}
