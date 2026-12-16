//! AccurateRip 在线校验客户端：URL 构造 / 二进制响应解析 / 每轨 CRC 匹配。
//!
//! ## 协议（依据 r8、whipper / cyanrip / CUETools 三实现对照）
//!
//! - GET `https://www.accuraterip.com/accuraterip/{a}/{b}/{c}/dBAR-{NNN}-{id1:08x}-{id2:08x}-{cddb:08x}.bin`
//!   （`a/b/c` = id1 的最低 3 个半字节，`NNN` = 音频轨数；**快速失败**时回退 http，
//!   超时黑洞不回退，避免两次超时叠加）；
//! - 响应是**多条记录首尾相接**的二进制：每条 = 13 字节头
//!   `u8 轨数 + u32le id1 + u32le id2 + u32le cddb` + 每音频轨 9 字节
//!   `u8 confidence + u32le 整轨CRC + u32le Frame450CRC`；
//! - **HTTP 404（含 HTML 错误页）= 该盘未收录**（404 是数据库的权威信号）；
//! - **2xx + HTML 错误页 / 空响应 = 成功状态但响应不可识别**：无法判断是否
//!   收录，按「未校验」处理，不缓存、可稍后重试；绝不写成「未收录」或「坏 rip」；
//! - 网络错误 / 5xx = 「未校验」。
//!
//! ## 关键语义更正：第二个 CRC 不是 v2 CRC，而是 Frame450CRC
//!
//! 任务书草案把 9 字节条目写成 `confidence + v1_crc + v2_crc`；但对照 CUETools
//! `CUETools.AccurateRip/AccurateRip.cs::ContactAccurateRip()` 的实际解析
//! （`trk.CRC = readIntLE(urlData, 1); trk.Frame450CRC = readIntLE(urlData, 5);`）
//! 与偏移检测代码（`crc450OI == AccDisks[di].tracks[trno].Frame450CRC`）可确认：
//! **第二个 4 字节是 450 帧偏移检测 CRC（Frame450CRC），不是 v2**。
//!
//! 数据库里每条记录的 `CRC` 字段可能是 v1 提交批次、也可能是 v2 提交批次
//! （旧/新客户端混存），因此 CUETools 的匹配逻辑是「本地算出的 v1 **或** v2
//! 任一等于记录 CRC 即命中」（`CRC(iTrack) == ...CRC || CRCV2(iTrack) == ...CRC`），
//! 本实现完全照此实现，并在 [`ArMatchReport`] 中分别统计 `v1_hits` / `v2_hits`。
//! [`crate::cd::crc::ar_crc_450`] 算出的值可用于 [`match_frame450`]（偏移检测，
//! 一期不自动搜索 offset，只作为解析正确性与后续偏移校准的证据）。
//!
//! ## confidence 语义
//!
//! confidence = 该轨被独立提交且 CRC 一致的次数；同一 URL 的多条记录代表不同
//! pressing/提交批次。匹配时取命中记录的**最大 confidence**（EAC/dBpoweramp/
//! CUETools 的展示口径），不自己发明 0–100 分。

use std::sync::Arc;
use std::time::Duration;

use crate::cd::crc::ArChecksums;
use crate::cd::ids::AccurateRipIds;

use super::cache::MemoryCache;
use super::clock::{SharedClock, SystemClock};
use super::http::{HttpResponse, SharedTransport};
use super::{DEFAULT_CACHE_TTL, DEFAULT_USER_AGENT};

/// AccurateRip 主机名（https 与 http 共用）。
pub const ACCURATERIP_HOST: &str = "www.accuraterip.com";
/// 请求 Accept 头：二进制响应（AR 服务器也常无视它，仅作礼貌标注）。
pub const ACCURATERIP_ACCEPT: &str = "application/octet-stream";

/// 生成 AccurateRip 查询的两个候选 URL：`(https, http)`。
///
/// r8/whipper/cyanrip/CUETools 均支持两种 scheme；默认先 HTTPS，传输层失败
/// （TLS/连接/DNS/超时）再回退 HTTP。URL 路径由
/// [`AccurateRipIds::db_path`] 生成（已有单测钉死 `a/b/c` 半字节顺序）。
pub fn accuraterip_urls(ids: &AccurateRipIds) -> (String, String) {
    let path = ids.db_path();
    (
        format!("https://{ACCURATERIP_HOST}/accuraterip/{path}"),
        format!("http://{ACCURATERIP_HOST}/accuraterip/{path}"),
    )
}

/// 响应「未收录」的具体原因（只有 HTTP 404 才是权威信号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArNotListedReason {
    /// HTTP 404 + 非 HTML 响应体：AccurateRip 数据库没有这张盘的记录。
    NotFound,
    /// HTTP 404 + HTML 错误页：状态码仍是权威 404，按未收录处理。
    HtmlErrorPage,
}

impl ArNotListedReason {
    /// 给日志/UI 用的中文描述。
    pub fn label(self) -> &'static str {
        match self {
            ArNotListedReason::NotFound => "AccurateRip 未收录（404）",
            ArNotListedReason::HtmlErrorPage => "AccurateRip 未收录（404，HTML 错误页）",
        }
    }
}

/// AccurateRip 查询结果。
///
/// 结局互斥且语义明确，**不会 panic、也不会把「查询失败」当「rip 不符」**：
/// - [`ArLookup::Hit`]：数据库有记录（可能仍全部不匹配，见 [`ArMatchReport`]）；
/// - [`ArLookup::NotListed`]：数据库没有这张盘（**仅 HTTP 404**，404 的
///   HTML 错误页也算 404）；
/// - 2xx 但 HTML 错误页 / 空响应 / 二进制非法：响应异常，**无法判断是否收录**，
///   按「未校验」处理（[`ArLookup::Malformed`]），不是坏 rip；
/// - 网络错误 / 5xx：未校验，由调用方展示为「无法在线校验」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArLookup {
    /// 查询成功，拿到一条或多条记录。
    Hit(ArDatabase),
    /// 数据库未收录（仅 HTTP 404；404 的 HTML 错误页也按未收录处理）。
    NotListed(ArNotListedReason),
    /// 传输错误（离线/超时/TLS）：未校验。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 服务器返回非 2xx 状态（5xx/403/429…）：未校验。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// 响应/输入不是可用的 AR 数据：2xx HTML 错误页、空响应、长度/轨数非法、
    /// 响应超限、无法计算 DiscID 等。属于「未校验」，**不是**未收录，也不是坏 rip。
    Malformed {
        /// 解析/响应异常描述。
        message: String,
    },
}

impl ArLookup {
    /// 是否拿到了数据库记录（不代表 CRC 匹配）。
    pub fn is_hit(&self) -> bool {
        matches!(self, ArLookup::Hit(_))
    }

    /// 是否明确未收录（仅 HTTP 404）。
    pub fn is_not_listed(&self) -> bool {
        matches!(self, ArLookup::NotListed(_))
    }

    /// 是否属于「无法校验」（离线/服务器/成功状态异常响应），对应 log 的
    /// `not checked` 而不是 `Cannot be verified as accurate`。
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            ArLookup::Network { .. } | ArLookup::Server { .. } | ArLookup::Malformed { .. }
        )
    }
}

impl std::fmt::Display for ArLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArLookup::Hit(database) => write!(
                f,
                "AccurateRip 收录（{} 条记录 × {} 轨）",
                database.record_count(),
                database.track_count()
            ),
            ArLookup::NotListed(reason) => write!(f, "{}", reason.label()),
            ArLookup::Network { message } => write!(f, "AccurateRip 网络错误（未校验）：{message}"),
            ArLookup::Server { status } => {
                write!(f, "AccurateRip 服务器错误 HTTP {status}（未校验）")
            }
            ArLookup::Malformed { message } => {
                write!(f, "AccurateRip 响应异常（未校验）：{message}")
            }
        }
    }
}

/// 一条 AccurateRip 数据库记录（一个 pressing / 一个提交批次的整盘结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArRecord {
    /// 记录内音频轨数（= 响应头 u8；应与 URL 里的 NNN 一致）。
    pub track_count: u8,
    /// AR disc id 1（响应头，用于核对）。
    pub id1: u32,
    /// AR disc id 2。
    pub id2: u32,
    /// URL 第三段的 CDDB id（全 TOC 语义）。
    pub cddb: u32,
    /// 每音频轨校验值（按音频轨顺序，长度 = `track_count`）。
    pub tracks: Vec<ArTrackChecksums>,
}

/// 一条记录里单个音频轨的校验值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArTrackChecksums {
    /// 该轨被独立提交且一致命中的次数（1 表示仅一份提交）。
    pub confidence: u8,
    /// 数据库整轨 CRC：可能是 v1 或 v2 提交批次的值（AR 库混存）。
    pub crc: u32,
    /// Frame450CRC：读偏移检测用校验值（**不是** v2 CRC，见模块文档）。
    pub frame450_crc: u32,
}

impl ArTrackChecksums {
    /// 该条目是否有独立提交（`confidence > 0`）。
    ///
    /// AR `.bin` 响应里可能出现全零占位条目（`confidence = 0, crc = 0,
    /// frame450_crc = 0`，例如服务器补轨/异常提交）：`confidence == 0` 表示该轨
    /// 没有任何独立提交，不能作为任何“命中”证据。
    pub fn has_submissions(&self) -> bool {
        self.confidence > 0
    }

    /// 整轨 CRC 是否有判别力：`crc != 0 && confidence > 0`。
    ///
    /// `crc == 0` 与“本地 v1/v2 恰好为 0”的静音/空 PCM 无法区分，必须拒绝。
    pub fn is_usable(&self) -> bool {
        self.crc != 0 && self.has_submissions()
    }

    /// 与本地算出的 v1/v2 比较：任一相等即该轨命中（CUETools/whipper 语义）。
    ///
    /// 空占位条目（[`Self::is_usable`] 为 false）恒不命中。
    pub fn matches(&self, computed: &ArChecksums) -> ArTrackHit {
        if !self.is_usable() {
            return ArTrackHit {
                v1: false,
                v2: false,
            };
        }
        ArTrackHit {
            v1: self.crc == computed.v1,
            v2: self.crc == computed.v2,
        }
    }

    /// 与本地 [`crate::cd::crc::ar_crc_450`] 结果比较（偏移检测）。
    ///
    /// `frame450_crc` 是**独立**校验值：不要求整轨 `crc != 0`（合法 AR 记录
    /// 可能只提交 frame450），但 `confidence == 0` 的空占位条目与
    /// `frame450_crc == 0` 恒不命中。
    pub fn matches_frame450(&self, computed_450: u32) -> bool {
        self.has_submissions() && self.frame450_crc != 0 && self.frame450_crc == computed_450
    }
}

/// 单轨 v1/v2 命中情况。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArTrackHit {
    /// 本地 v1 CRC 与数据库记录相等。
    pub v1: bool,
    /// 本地 v2 CRC 与数据库记录相等。
    pub v2: bool,
}

impl ArTrackHit {
    /// 任一版本命中（= 该轨 verified）。
    pub fn any(self) -> bool {
        self.v1 || self.v2
    }
}

/// AR 响应解析出来的整盘数据库（多条记录）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArDatabase {
    /// 记录列表（响应中多条记录首尾相接）。
    pub records: Vec<ArRecord>,
}

impl ArDatabase {
    /// 记录条数（不同 pressing / 提交批次）。
    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    /// 音频轨数（取第一条记录的轨数；无记录返回 0）。
    pub fn track_count(&self) -> usize {
        self.records
            .first()
            .map(|record| record.track_count as usize)
            .unwrap_or(0)
    }

    /// 所有记录所有轨中的最大 confidence（0 = 没有记录）。
    pub fn max_confidence(&self) -> u8 {
        self.records
            .iter()
            .flat_map(|record| record.tracks.iter())
            .map(|track| track.confidence)
            .max()
            .unwrap_or(0)
    }

    /// 与本地每轨 v1/v2 CRC 匹配，汇总 confidence / pressing 数 / v1、v2 命中。
    pub fn match_tracks(&self, computed: &[ArChecksums]) -> ArMatchReport {
        match_tracks(self, computed)
    }
}

/// 每轨匹配结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArTrackMatch {
    /// 音频轨序号（1 基，按音频轨重新编号，与 AR disc id 的乘数口径一致）。
    pub track: usize,
    /// 本地 v1 CRC 是否命中任一记录的 `crc` 字段。
    pub v1_hit: bool,
    /// 本地 v2 CRC 是否命中任一记录的 `crc` 字段。
    pub v2_hit: bool,
    /// 命中记录 confidence 之和（跨 pressing 累加，`u8` 饱和到 255；未命中为 0）。
    pub confidence: u8,
    /// 命中的记录条数（pressing 数，未命中为 0）。
    pub matched_records: usize,
}

impl ArTrackMatch {
    /// 该轨是否 verified（任一版本命中）。
    pub fn verified(&self) -> bool {
        self.v1_hit || self.v2_hit
    }
}

/// 整盘 AR 匹配报告（评测层/日志层直接消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArMatchReport {
    /// 参与匹配的音频轨数（= 本地 CRC 列表长度）。
    pub total_tracks: usize,
    /// 命中的音频轨数。
    pub verified_tracks: usize,
    /// 是否所有音频轨都命中（整盘精确）。
    pub all_verified: bool,
    /// 各命中的轨的 confidence（跨 pressing 累加值）中的最大值；全未命中恒为 0。
    pub max_confidence: u8,
    /// 数据库（全部记录、全部轨）的最大 confidence —— 即使本地一轨未命中也有值。
    /// log 的 `db_max_confidence` 用它，避免输出 `database max confidence 0`。
    pub database_max_confidence: u8,
    /// 数据库记录总数（pressing / 提交批次数）。
    pub record_count: usize,
    /// 至少命中一轨的记录数。
    pub matched_records: usize,
    /// v1 命中的轨数。
    pub v1_hits: usize,
    /// v2 命中的轨数。
    pub v2_hits: usize,
    /// 逐轨明细。
    pub tracks: Vec<ArTrackMatch>,
}

impl ArMatchReport {
    /// 生成 EAC 风格的一句话摘要（供 log/UI 直接使用）。
    ///
    /// 例：`Accurately ripped (confidence 12) [3/3 tracks, 2/4 records matched]`。
    pub fn summary_line(&self) -> String {
        if self.total_tracks == 0 {
            return "AccurateRip: no tracks".to_owned();
        }
        if self.all_verified {
            format!(
                "Accurately ripped (confidence {}) [{}/{} tracks, {}/{} records matched, v1/v2 {}/{}]",
                self.max_confidence,
                self.verified_tracks,
                self.total_tracks,
                self.matched_records,
                self.record_count,
                self.v1_hits,
                self.v2_hits
            )
        } else if self.verified_tracks > 0 {
            format!(
                "Partially accurate ripped ({}/{} tracks, confidence {})",
                self.verified_tracks, self.total_tracks, self.max_confidence
            )
        } else {
            format!(
                "Cannot be verified as accurate ({}/{} tracks matched)",
                self.verified_tracks, self.total_tracks
            )
        }
    }
}

/// 与本地每轨 v1/v2 CRC 匹配；汇总 confidence、pressing 数、v1/v2 命中情况。
///
/// 匹配口径（逐行对照 CUETools `AccurateRip.cs` 的 `Confidence(iTrack)` /
/// whipper `_match_responses`）：
/// - 对每条记录、每轨：`record.crc == computed.v1` 或 `record.crc == computed.v2`
///   即该轨命中该记录；
/// - 轨 confidence = **所有命中记录的 confidence 之和**（跨 pressing 累加；
///   同一条记录每轨只有一个 `entry`，因此每条记录最多加一次；`u8` 饱和到
///   `255`，避免 DTO/schema 变化）；
/// - pressing 数 = 命中任一轨的记录条数；整盘 verified = 每轨至少命中一条记录。
pub fn match_tracks(database: &ArDatabase, computed: &[ArChecksums]) -> ArMatchReport {
    let mut tracks: Vec<ArTrackMatch> = (1..=computed.len())
        .map(|track| ArTrackMatch {
            track,
            v1_hit: false,
            v2_hit: false,
            confidence: 0,
            matched_records: 0,
        })
        .collect();

    let mut matched_records = 0usize;
    for record in &database.records {
        let mut record_matched = false;
        for (index, computed_track) in computed.iter().enumerate() {
            let Some(entry) = record.tracks.get(index) else {
                continue;
            };
            let hit = entry.matches(computed_track);
            if !hit.any() {
                continue;
            }
            record_matched = true;
            let track = &mut tracks[index];
            track.matched_records += 1;
            track.v1_hit |= hit.v1;
            track.v2_hit |= hit.v2;
            // CUETools：同一轨在所有命中 pressing 上的 confidence 相加；空占位
            // 条目（confidence/crc = 0）已在 `ArTrackChecksums::matches` 中拒绝。
            track.confidence = track.confidence.saturating_add(entry.confidence);
        }
        if record_matched {
            matched_records += 1;
        }
    }

    let verified_tracks = tracks.iter().filter(|track| track.verified()).count();
    let max_confidence = tracks
        .iter()
        .map(|track| track.confidence)
        .max()
        .unwrap_or(0);
    let v1_hits = tracks.iter().filter(|track| track.v1_hit).count();
    let v2_hits = tracks.iter().filter(|track| track.v2_hit).count();

    ArMatchReport {
        total_tracks: computed.len(),
        verified_tracks,
        all_verified: !computed.is_empty() && verified_tracks == computed.len(),
        max_confidence,
        database_max_confidence: database.max_confidence(),
        record_count: database.record_count(),
        matched_records,
        v1_hits,
        v2_hits,
        tracks,
    }
}

/// 用本地每轨 [`crate::cd::crc::ar_crc_450`] 值与数据库 Frame450CRC 比较，
/// 返回每轨是否命中（偏移检测/后续校准用；一期不自动搜索 offset）。
pub fn match_frame450(database: &ArDatabase, computed_450: &[u32]) -> Vec<bool> {
    (0..computed_450.len())
        .map(|index| {
            database.records.iter().any(|record| {
                record
                    .tracks
                    .get(index)
                    .is_some_and(|entry| entry.matches_frame450(computed_450[index]))
            })
        })
        .collect()
}

/// AR 二进制响应解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArParseError {
    /// 空响应体。
    Empty,
    /// 数据在读取某字段时被截断。
    Truncated {
        /// 出错的字节偏移。
        offset: usize,
        /// 该字段所需字节数。
        needed: usize,
        /// 剩余字节数。
        remaining: usize,
    },
    /// 记录头的轨数字段非法（0 或 > 99）。
    InvalidTrackCount {
        /// 出错的字节偏移。
        offset: usize,
        /// 读到的轨数。
        track_count: u8,
    },
}

impl std::fmt::Display for ArParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArParseError::Empty => write!(f, "AccurateRip 响应为空"),
            ArParseError::Truncated {
                offset,
                needed,
                remaining,
            } => write!(
                f,
                "AccurateRip 响应在偏移 {offset} 处被截断（需要 {needed} 字节，仅剩 {remaining}）"
            ),
            ArParseError::InvalidTrackCount {
                offset,
                track_count,
            } => write!(
                f,
                "AccurateRip 响应偏移 {offset} 的轨数 {track_count} 非法（应为 1..=99）"
            ),
        }
    }
}

impl std::error::Error for ArParseError {}

fn read_u32_le(body: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        body[offset],
        body[offset + 1],
        body[offset + 2],
        body[offset + 3],
    ])
}

/// 解析 AccurateRip 二进制响应（13 + 9N 多记录首尾相接）。
///
/// 全程边界检查，绝不 panic；格式不符返回 [`ArParseError`]。
pub fn parse_accuraterip_binary(body: &[u8]) -> Result<ArDatabase, ArParseError> {
    if body.is_empty() {
        return Err(ArParseError::Empty);
    }

    let mut records = Vec::new();
    let mut offset = 0usize;
    while offset < body.len() {
        let remaining = body.len() - offset;
        if remaining < 13 {
            return Err(ArParseError::Truncated {
                offset,
                needed: 13,
                remaining,
            });
        }
        let record_offset = offset;
        let track_count = body[offset];
        if track_count == 0 || track_count > 99 {
            return Err(ArParseError::InvalidTrackCount {
                offset: record_offset,
                track_count,
            });
        }
        let id1 = read_u32_le(body, offset + 1);
        let id2 = read_u32_le(body, offset + 5);
        let cddb = read_u32_le(body, offset + 9);
        offset += 13;

        let mut tracks = Vec::with_capacity(track_count as usize);
        for _ in 0..track_count {
            let remaining = body.len() - offset;
            if remaining < 9 {
                return Err(ArParseError::Truncated {
                    offset,
                    needed: 9,
                    remaining,
                });
            }
            tracks.push(ArTrackChecksums {
                confidence: body[offset],
                crc: read_u32_le(body, offset + 1),
                frame450_crc: read_u32_le(body, offset + 5),
            });
            offset += 9;
        }

        records.push(ArRecord {
            track_count,
            id1,
            id2,
            cddb,
            tracks,
        });
    }

    Ok(ArDatabase { records })
}

/// 把一次 HTTP 响应归类为 [`ArLookup`]（不含 https→http 回退逻辑，便于单测）。
pub fn interpret_accuraterip_response(response: HttpResponse) -> ArLookup {
    // 只有 404 是 AccurateRip「未收录」的权威信号；404 附带的 HTML 错误页
    // 不改变这个结论（服务器已明确答复该 URL 没有记录）。
    if response.is_not_found() {
        return ArLookup::NotListed(if response.is_html() {
            ArNotListedReason::HtmlErrorPage
        } else {
            ArNotListedReason::NotFound
        });
    }
    if !response.is_success() {
        return ArLookup::Server {
            status: response.status,
        };
    }
    // 2xx 本身不是「未收录」的协议信号。AR 服务器/代理/WAF 可能在成功状态
    // 返回 HTML 错误页或空 body；这些响应不能证明该盘不在数据库，也不能
    // 用来判定抓轨结果，统一按「未校验」返回（调用方不缓存，下次可重试）。
    //
    // 上游 whipper/cyanrip 曾把「空 body」启发式当作未收录，但服务器表达
    // 未收录的权威信号是 404；没有证据表明 2xx 空 body 是协议有效的未收录
    // （也可能是代理/服务器截断），因此这里不再保留 EmptyBody 分支。
    if response.is_html() {
        return ArLookup::Malformed {
            message: format!(
                "AccurateRip 返回 HTTP {} 成功状态但内容是 HTML/XML 错误页（不是 AR 二进制）：\
                 无法判断是否收录，本次未校验，可稍后重试",
                response.status
            ),
        };
    }
    if response.body.is_empty() {
        return ArLookup::Malformed {
            message: format!(
                "AccurateRip 返回 HTTP {} 但响应体为空：空响应不是可靠的未收录信号，\
                 无法判断是否收录（可能被代理/服务器截断），本次未校验，可稍后重试",
                response.status
            ),
        };
    }
    match parse_accuraterip_binary(&response.body) {
        Ok(database) => ArLookup::Hit(database),
        Err(error) => ArLookup::Malformed {
            message: format!(
                "AccurateRip 返回 HTTP {} 但响应不是合法 AR 二进制（{error}）：\
                 无法判断是否收录，本次未校验",
                response.status
            ),
        },
    }
}

/// AccurateRip 在线客户端。
///
/// - 查询结果按 `db_path()` 缓存；只缓存**确定性结果**（Hit / NotListed），
///   网络错误与成功状态异常（2xx HTML/空体/非法二进制 → Malformed）不缓存
///   （下次查询重新请求，避免一次异常影响后续结论）；
/// - 默认 https 遇到**快速失败**（TLS/DNS/连接拒绝，非超时）或 5xx 时回退 http
///   一次；**404 不回退**（那是服务器明确答复「数据库没有该盘」，无需再问一遍
///   http）；超时属于「离线黑洞」，不再换 scheme 二次等待（避免 2× 超时叠加）；
/// - 网络/服务器失败时若存在**过期缓存**，回退最近一次成功结果，并把缓存年龄
///   由调用方写进报告消息（[`super::cache::stale_cache_note`]），绝不静默冒充
///   新鲜结论；
/// - 所有请求带 User-Agent（协议实质要求）与 `Accept` 头；
/// - 每次真实请求前检查 [`super::http::HttpGate`]（取消/在线总时限），中止时
///   立即返回「未校验」。
pub struct AccurateRipClient {
    transport: SharedTransport,
    user_agent: String,
    cache: MemoryCache<ArLookup>,
    https_fallback: bool,
}

impl AccurateRipClient {
    /// 生产默认：系统时钟、24h 缓存、https 失败回退 http。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            DEFAULT_USER_AGENT,
            DEFAULT_CACHE_TTL,
            Arc::new(SystemClock),
            true,
        )
    }

    /// 全参数构造（测试注入 MockTransport / TestClock / 短 TTL）。
    pub fn with_parts(
        transport: SharedTransport,
        user_agent: impl Into<String>,
        cache_ttl: Duration,
        clock: SharedClock,
        https_fallback: bool,
    ) -> Self {
        Self {
            transport,
            user_agent: user_agent.into(),
            cache: MemoryCache::with_clock(cache_ttl, clock),
            https_fallback,
        }
    }

    /// 当前 User-Agent。
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// 缓存条目数。
    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// 清空缓存。
    pub fn clear_cache(&self) {
        self.cache.clear();
    }

    /// 查询一张盘的 AccurateRip 记录（带缓存与 https→http 回退）。
    ///
    /// 兼容入口：不取消、无时限、不使用过期缓存回退（单测/旧调用方）。
    /// 编排层（抓轨）应使用 [`AccurateRipClient::lookup_with`]。
    pub fn lookup(&self, ids: &AccurateRipIds) -> ArLookup {
        self.lookup_with(ids, &super::http::HttpGate::never()).0
    }

    /// 可取消/有时限、且带离线过期缓存回退的查询。
    ///
    /// 返回值 `(查询结果, 过期缓存年龄)`：第二个元素 `Some(age)` 表示结果为
    /// **网络失败后回退的过期缓存**，调用方必须写 warning/log。
    pub fn lookup_with(
        &self,
        ids: &AccurateRipIds,
        gate: &super::http::HttpGate<'_>,
    ) -> (ArLookup, Option<Duration>) {
        let cache_key = ids.db_path();
        if let Some(cached) = self.cache.get(&cache_key) {
            return (cached.value, None);
        }

        // 已取消/超预算：直接给出「未校验」，尽力用过期缓存，但绝不发请求。
        if gate.should_abort() {
            return self.offline_fallback(
                &cache_key,
                ArLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }

        let (https_url, http_url) = accuraterip_urls(ids);
        let candidates: Vec<&str> = if self.https_fallback {
            vec![https_url.as_str(), http_url.as_str()]
        } else {
            vec![https_url.as_str()]
        };
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", ACCURATERIP_ACCEPT),
        ];

        let mut last_outcome: Option<ArLookup> = None;
        for url in candidates {
            if gate.should_abort() {
                break;
            }
            match super::http::get_with_retry_allowed(
                self.transport.as_ref(),
                "AR",
                url,
                &headers,
                super::http::MAX_JSON_RESPONSE_BYTES,
                gate,
                super::http::RetryPolicy::ar_ctdb(),
                // R111：AR 下载同样校验**重定向最终 URL**（SSRF 修复）：只允许
                // AccurateRip 官方 http/https 主机，跨域重定向确定性拒绝。
                Some(&super::http::ACCURATERIP_ALLOWLIST),
            ) {
                Ok(response) => {
                    let outcome = interpret_accuraterip_response(response);
                    match &outcome {
                        // 确定性结果：缓存并立即返回（HTTP 层成功响应，不再换 scheme）。
                        ArLookup::Hit(_) | ArLookup::NotListed(_) => {
                            self.cache.insert(cache_key, outcome.clone());
                            return (outcome, None);
                        }
                        // 成功状态异常（HTML/空体/非法二进制）或响应体超限：
                        // 服务器已给出响应，换 scheme 重问也不会更确定；不缓存，
                        // 保留「未校验」并立即返回（下次查询会重新请求）。
                        ArLookup::Malformed { .. } => return (outcome, None),
                        // 服务器错误：保留最后一次结论，尝试下一个候选 URL。
                        ArLookup::Server { .. } | ArLookup::Network { .. } => {
                            last_outcome = Some(outcome);
                        }
                    }
                }
                Err(diagnostics) if diagnostics.last_error_kind == "response_too_large" => {
                    // 确定性协议错误：响应体超限不重试、不换 scheme。
                    return (
                        ArLookup::Malformed {
                            message: diagnostics.describe(),
                        },
                        None,
                    );
                }
                Err(diagnostics) => {
                    // R88：失败分类/尝试次数/host/url/httpStatus 全部写进可复制诊断；
                    // **网络失败只标注「未校验（网络）」，绝不写成校验不通过**。
                    let text = diagnostics.describe();
                    last_outcome = Some(ArLookup::Network { message: text });
                    // 取消/预算耗尽：立即停止（不再换 scheme）。
                    if diagnostics.kind == super::http::OnlineFailureKind::Cancelled {
                        break;
                    }
                    // 超时黑洞不再 https→http 二次等待（W3 超时叠加修复）。
                    if diagnostics.last_error_kind == "timeout" {
                        break;
                    }
                }
            }
        }

        let outcome = match last_outcome {
            Some(outcome) => outcome,
            None => ArLookup::Network {
                message: gate.abort_message(),
            },
        };
        // 服务器错误也可回退过期缓存（数据库内容对同一 disc id 是稳定的）。
        match &outcome {
            ArLookup::Network { .. } | ArLookup::Server { .. } => {
                self.offline_fallback(&cache_key, outcome)
            }
            _ => (outcome, None),
        }
    }

    /// 网络/服务器失败时的过期缓存回退（没有缓存则原样返回失败结局）。
    fn offline_fallback(&self, cache_key: &str, outcome: ArLookup) -> (ArLookup, Option<Duration>) {
        match self.cache.get_ignore_ttl(cache_key) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::crc::{ar_crc_450, ar_crc_v1_v2};
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;

    /// 构造纯音频 Toc 的三条测试 PCM（首/中/末轨）。
    fn pattern_pcm(sample_pairs: u32, seed: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(sample_pairs as usize * 4);
        for i in 0..sample_pairs {
            let value = (i as u64)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(seed as u64) as u32;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn ids() -> AccurateRipIds {
        AccurateRipIds {
            id1: 0x0010_e284,
            id2: 0x0092_28a3,
            cddb: 0x9809_ff0b,
            audio_tracks: 11,
        }
    }

    /// 手工编码一条 AR 记录（13 + 9N）。
    fn record_bytes(
        track_count: u8,
        id1: u32,
        id2: u32,
        cddb: u32,
        tracks: &[(u8, u32, u32)],
    ) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(13 + 9 * tracks.len());
        bytes.push(track_count);
        bytes.extend_from_slice(&id1.to_le_bytes());
        bytes.extend_from_slice(&id2.to_le_bytes());
        bytes.extend_from_slice(&cddb.to_le_bytes());
        for (confidence, crc, frame450) in tracks {
            bytes.push(*confidence);
            bytes.extend_from_slice(&crc.to_le_bytes());
            bytes.extend_from_slice(&frame450.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn urls_use_https_then_http_with_expected_path() {
        let (https, http) = accuraterip_urls(&ids());
        let suffix = "4/8/2/dBAR-011-0010e284-009228a3-9809ff0b.bin";
        assert_eq!(
            https,
            format!("https://www.accuraterip.com/accuraterip/{suffix}")
        );
        assert_eq!(
            http,
            format!("http://www.accuraterip.com/accuraterip/{suffix}")
        );
    }

    #[test]
    fn parse_single_record() {
        let binary = record_bytes(
            2,
            0x1122_3344,
            0x5566_7788,
            0x99aa_bbcc,
            &[(5, 0x0000_0001, 0x0000_0002), (9, 0x0000_0003, 0x0000_0004)],
        );
        let database = parse_accuraterip_binary(&binary).unwrap();
        assert_eq!(database.record_count(), 1);
        assert_eq!(database.track_count(), 2);
        let record = &database.records[0];
        assert_eq!(record.id1, 0x1122_3344);
        assert_eq!(record.id2, 0x5566_7788);
        assert_eq!(record.cddb, 0x99aa_bbcc);
        assert_eq!(
            record.tracks,
            vec![
                ArTrackChecksums {
                    confidence: 5,
                    crc: 1,
                    frame450_crc: 2
                },
                ArTrackChecksums {
                    confidence: 9,
                    crc: 3,
                    frame450_crc: 4
                },
            ]
        );
    }

    #[test]
    fn parse_multiple_concatenated_records() {
        // whipper 夹具形态：同一 URL 的多条记录（不同 pressing/版本）。
        let mut binary = record_bytes(1, 0xAAAA_AAAA, 1, 2, &[(3, 10, 11)]);
        binary.extend(record_bytes(1, 0xBBBB_BBBB, 3, 4, &[(7, 20, 21)]));
        let database = parse_accuraterip_binary(&binary).unwrap();
        assert_eq!(database.record_count(), 2);
        assert_eq!(database.records[0].id1, 0xAAAA_AAAA);
        assert_eq!(database.records[1].id1, 0xBBBB_BBBB);
        assert_eq!(database.records[1].tracks[0].confidence, 7);
        assert_eq!(database.max_confidence(), 7);
    }

    #[test]
    fn parse_rejects_empty_and_truncated_data_without_panicking() {
        assert_eq!(parse_accuraterip_binary(&[]), Err(ArParseError::Empty));

        // 头不足 13 字节。
        let short_header = vec![1u8; 12];
        assert_eq!(
            parse_accuraterip_binary(&short_header),
            Err(ArParseError::Truncated {
                offset: 0,
                needed: 13,
                remaining: 12
            })
        );

        // 头完整但轨数据不足 9 字节。
        let mut truncated_track = record_bytes(1, 1, 2, 3, &[(1, 2, 3)]);
        truncated_track.truncate(13 + 4);
        assert_eq!(
            parse_accuraterip_binary(&truncated_track),
            Err(ArParseError::Truncated {
                offset: 13,
                needed: 9,
                remaining: 4
            })
        );

        // 第二条记录只写了一半头。
        let mut trailing = record_bytes(1, 1, 2, 3, &[(1, 2, 3)]);
        trailing.extend_from_slice(&[1u8; 5]);
        assert!(matches!(
            parse_accuraterip_binary(&trailing),
            Err(ArParseError::Truncated { .. })
        ));
    }

    #[test]
    fn parse_rejects_illegal_track_count() {
        let zero_tracks = record_bytes(0, 1, 2, 3, &[]);
        assert_eq!(
            parse_accuraterip_binary(&zero_tracks),
            Err(ArParseError::InvalidTrackCount {
                offset: 0,
                track_count: 0
            })
        );
        let too_many = record_bytes(100, 1, 2, 3, &[]);
        assert_eq!(
            parse_accuraterip_binary(&too_many),
            Err(ArParseError::InvalidTrackCount {
                offset: 0,
                track_count: 100
            })
        );
    }

    #[test]
    fn interpret_keeps_404_not_listed_and_treats_success_anomalies_as_unverified() {
        // 404 非 HTML → 未收录。
        assert_eq!(
            interpret_accuraterip_response(HttpResponse::new(404, None::<String>, Vec::new())),
            ArLookup::NotListed(ArNotListedReason::NotFound)
        );
        // 404 HTML 错误页 → 状态码仍是权威 404，保持未收录（不会当成坏 rip）。
        assert_eq!(
            interpret_accuraterip_response(HttpResponse::new(
                404,
                Some("text/html"),
                "<html>not found</html>"
            )),
            ArLookup::NotListed(ArNotListedReason::HtmlErrorPage)
        );
        // 404 空 body → 仍由 404 表达未收录，不受 body 启发式影响。
        assert_eq!(
            interpret_accuraterip_response(HttpResponse::new(404, None::<String>, Vec::new())),
            ArLookup::NotListed(ArNotListedReason::NotFound)
        );

        // 200 HTML 错误页 → 成功状态但响应不可识别：无法判断是否收录，未校验。
        let html = interpret_accuraterip_response(HttpResponse::new(
            200,
            Some("text/html; charset=utf-8"),
            "<html>error</html>",
        ));
        let ArLookup::Malformed { message } = &html else {
            panic!("200 HTML 必须是 Malformed（未校验），实际 {html:?}");
        };
        assert!(message.contains("无法判断是否收录"), "{message}");
        assert!(!message.contains("损坏"), "不能暗示音频/响应损坏：{message}");
        assert!(!html.is_not_listed());
        assert!(html.is_unavailable());

        // 200 空 body → 同理，不能当成确定未收录，也不能缓存。
        let empty =
            interpret_accuraterip_response(HttpResponse::new(200, None::<String>, Vec::new()));
        let ArLookup::Malformed { message } = &empty else {
            panic!("200 空 body 必须是 Malformed（未校验），实际 {empty:?}");
        };
        assert!(message.contains("无法判断是否收录"), "{message}");
        assert!(!empty.is_not_listed());
        assert!(empty.is_unavailable());

        // 5xx → 未校验（服务器错误）。
        assert_eq!(
            interpret_accuraterip_response(HttpResponse::new(503, None::<String>, Vec::new())),
            ArLookup::Server { status: 503 }
        );

        // 合法二进制 → 正常命中（不能把正常响应误伤为 Malformed）。
        let binary = record_bytes(1, 1, 2, 3, &[(4, 5, 6)]);
        assert!(matches!(
            interpret_accuraterip_response(HttpResponse::new(
                200,
                Some("application/octet-stream"),
                binary
            )),
            ArLookup::Hit(_)
        ));

        // 损坏的二进制 → Malformed（未校验），不 panic。
        assert!(matches!(
            interpret_accuraterip_response(HttpResponse::new(
                200,
                Some("application/octet-stream"),
                vec![1u8, 2, 3]
            )),
            ArLookup::Malformed { .. }
        ));
    }

    #[test]
    fn match_tracks_marks_all_verified_when_either_crc_version_hits() {
        // 三轨 PCM：首/中/末
        let pcm_first = pattern_pcm(300_000, 1);
        let pcm_middle = pattern_pcm(7_000, 2);
        let pcm_last = pattern_pcm(9_000, 3);
        let checksums = [
            ar_crc_v1_v2(&pcm_first, true, false).unwrap(),
            ar_crc_v1_v2(&pcm_middle, false, false).unwrap(),
            ar_crc_v1_v2(&pcm_last, false, true).unwrap(),
        ];

        // 记录 A：v1 提交批次；记录 B：v2 提交批次。
        let record_a = record_bytes(
            3,
            ids().id1,
            ids().id2,
            ids().cddb,
            &[
                (3, checksums[0].v1, 0),
                (3, checksums[1].v1, 0),
                (3, checksums[2].v1, 0),
            ],
        );
        let record_b = record_bytes(
            3,
            ids().id1,
            ids().id2,
            ids().cddb,
            &[
                (7, checksums[0].v2, 0),
                (7, checksums[1].v2, 0),
                (7, checksums[2].v2, 0),
            ],
        );
        let mut binary = record_a;
        binary.extend(record_b);
        let database = parse_accuraterip_binary(&binary).unwrap();

        let report = database.match_tracks(&checksums);
        assert_eq!(report.total_tracks, 3);
        assert_eq!(report.verified_tracks, 3);
        assert!(report.all_verified);
        assert_eq!(report.record_count, 2);
        assert_eq!(report.matched_records, 2);
        assert_eq!(report.v1_hits, 3);
        assert_eq!(report.v2_hits, 3);
        // CUETools 口径：两条 pressing 都命中同一轨时 confidence 相加（3 + 7）。
        assert_eq!(report.max_confidence, 10);
        assert!(report.tracks.iter().all(|track| track.confidence == 10));
        assert!(report.tracks.iter().all(|track| track.verified()));
        assert!(report.summary_line().contains("Accurately ripped"));
    }

    /// CUETools `Confidence(iTrack)`：多条 pressing 命中同一轨时相加（饱和到 255）。
    #[test]
    fn match_tracks_sums_confidence_across_pressings_with_saturating_u8() {
        // 两条匹配记录 confidence 5 + 7 → 12，而不是旧实现的最大值 7。
        let checksums = [ArChecksums {
            v1: 0x1111_2222,
            v2: 0,
        }];
        let mut binary = record_bytes(1, 1, 2, 3, &[(5, 0x1111_2222, 0)]);
        binary.extend(record_bytes(1, 1, 2, 3, &[(7, 0x1111_2222, 0)]));
        binary.extend(record_bytes(1, 1, 2, 3, &[(6, 0x3333_4444, 0)]));
        let report = parse_accuraterip_binary(&binary).unwrap().match_tracks(&checksums);
        assert_eq!(report.verified_tracks, 1);
        assert_eq!(report.matched_records, 2);
        assert_eq!(report.tracks[0].confidence, 12);
        assert_eq!(report.tracks[0].matched_records, 2);
        assert_eq!(report.max_confidence, 12);
        assert!(report.summary_line().contains("confidence 12"));
        assert!(report.summary_line().contains("2/3 records matched"));

        // u8 饱和：200 + 100 → 255（不 panic、不回绕、不改 DTO schema）。
        let checksums = [ArChecksums {
            v1: 0x3333_4444,
            v2: 0,
        }];
        let mut binary = record_bytes(1, 1, 2, 3, &[(200, 0x3333_4444, 0)]);
        binary.extend(record_bytes(1, 1, 2, 3, &[(100, 0x3333_4444, 0)]));
        let report = parse_accuraterip_binary(&binary).unwrap().match_tracks(&checksums);
        assert_eq!(report.tracks[0].confidence, 255);
        assert_eq!(report.max_confidence, 255);

        // confidence == 0 / crc == 0 的空占位条目贡献 0，且不算命中。
        let checksums = [
            ArChecksums {
                v1: 0x5555_6666,
                v2: 0,
            },
            ArChecksums { v1: 0, v2: 0 },
        ];
        let mut binary = record_bytes(2, 1, 2, 3, &[(0, 0x5555_6666, 0), (5, 0, 0)]);
        binary.extend(record_bytes(2, 1, 2, 3, &[(9, 0x5555_6666, 0), (5, 0, 0)]));
        let report = parse_accuraterip_binary(&binary).unwrap().match_tracks(&checksums);
        // 零 confidence 记录不计入；只有 confidence 9 的记录了贡献。
        assert_eq!(report.tracks[0].confidence, 9);
        assert_eq!(report.tracks[0].matched_records, 1);
        assert_eq!(report.tracks[1].confidence, 0);
        assert_eq!(report.tracks[1].matched_records, 0);
        assert_eq!(report.verified_tracks, 1);
        // 第一条记录两轨都是空占位（confidence 0 / crc 0）→ 不算任何命中，
        // 只有第二条记录计入 pressing 数。
        assert_eq!(report.matched_records, 1);
        assert_eq!(report.max_confidence, 9);
    }

    #[test]
    fn match_tracks_reports_partial_and_unmatched() {
        let pcm = [pattern_pcm(10_000, 1), pattern_pcm(10_000, 2)];
        let checksums = [
            ar_crc_v1_v2(&pcm[0], true, false).unwrap(),
            ar_crc_v1_v2(&pcm[1], false, true).unwrap(),
        ];
        // 只有第一轨命中；第二轨用一个肯定不对的值。
        let binary = record_bytes(
            2,
            ids().id1,
            ids().id2,
            ids().cddb,
            &[(4, checksums[0].v1, 0), (4, 0xDEAD_BEEF, 0)],
        );
        let database = parse_accuraterip_binary(&binary).unwrap();
        let report = database.match_tracks(&checksums);
        assert_eq!(report.verified_tracks, 1);
        assert!(!report.all_verified);
        assert_eq!(report.record_count, 1);
        assert_eq!(report.matched_records, 1);
        assert_eq!(report.max_confidence, 4);
        assert!(report.tracks[0].verified());
        assert!(!report.tracks[1].verified());
        assert_eq!(report.tracks[1].confidence, 0);
        assert!(report.summary_line().contains("Partially"));

        // 完全对不上（如抓轨错误/offset 不匹配）。
        let binary = record_bytes(2, ids().id1, ids().id2, ids().cddb, &[(4, 1, 0), (4, 2, 0)]);
        let database = parse_accuraterip_binary(&binary).unwrap();
        let report = database.match_tracks(&checksums);
        assert_eq!(report.verified_tracks, 0);
        assert_eq!(report.matched_records, 0);
        assert_eq!(report.max_confidence, 0);
        assert!(report.summary_line().contains("Cannot be verified"));
    }

    #[test]
    fn match_tracks_handles_empty_and_short_records() {
        // 服务器记录 3 轨，本地只算 1 轨：只比较第一轨，不越界 panic。
        let binary = record_bytes(3, 1, 2, 3, &[(5, 7, 8), (5, 9, 10), (5, 11, 12)]);
        let database = parse_accuraterip_binary(&binary).unwrap();
        let report = database.match_tracks(&[ArChecksums { v1: 7, v2: 0 }]);
        assert_eq!(report.total_tracks, 1);
        assert_eq!(report.verified_tracks, 1);
        // 本地空：total 0，不算 verified。
        let report = database.match_tracks(&[]);
        assert_eq!(report.total_tracks, 0);
        assert!(!report.all_verified);
        assert!(report.summary_line().contains("no tracks"));
    }

    #[test]
    fn frame450_matching_uses_parsed_frame450_field() {
        let pcm = pattern_pcm(300_000, 1);
        let checksums = ar_crc_v1_v2(&pcm, true, false).unwrap();
        let frame450 = ar_crc_450(&pcm).unwrap();
        let binary = record_bytes(
            1,
            ids().id1,
            ids().id2,
            ids().cddb,
            &[(2, checksums.v1, frame450)],
        );
        let database = parse_accuraterip_binary(&binary).unwrap();
        assert_eq!(database.records[0].tracks[0].frame450_crc, frame450);
        assert_eq!(match_frame450(&database, &[frame450]), vec![true]);
        assert_eq!(match_frame450(&database, &[frame450 ^ 1]), vec![false]);
    }

    /// Wave B：`crc == 0` / `confidence == 0` 的 `.bin` 空占位条目不得被当成命中。
    #[test]
    fn zero_crc_and_zero_confidence_entries_are_never_matched() {
        // crc == 0：本地静音轨的 v1/v2 也是 0，整轨匹配必须拒绝。
        let zero_crc = ArTrackChecksums {
            confidence: 5,
            crc: 0,
            frame450_crc: 0x1234_5678,
        };
        assert!(!zero_crc.is_usable());
        assert!(zero_crc.has_submissions());
        assert!(!zero_crc.matches(&ArChecksums { v1: 0, v2: 0 }).any());
        // frame450 是独立校验值：整轨 crc 为 0 不影响它在 frame450 扫描中可用。
        assert!(zero_crc.matches_frame450(0x1234_5678));

        // confidence == 0：没有独立提交，整轨与 frame450 匹配都必须拒绝。
        let zero_confidence = ArTrackChecksums {
            confidence: 0,
            crc: 7,
            frame450_crc: 0x1234_5678,
        };
        assert!(!zero_confidence.is_usable());
        assert!(!zero_confidence.has_submissions());
        assert!(!zero_confidence
            .matches(&ArChecksums { v1: 7, v2: 0 })
            .any());
        assert!(!zero_confidence.matches_frame450(0x1234_5678));
        // frame450_crc == 0 同样没有判别力。
        assert!(!ArTrackChecksums {
            confidence: 1,
            crc: 7,
            frame450_crc: 0,
        }
        .matches_frame450(0));

        // 正常条目仍工作。
        let usable = ArTrackChecksums {
            confidence: 1,
            crc: 7,
            frame450_crc: 0x1234_5678,
        };
        assert!(usable.is_usable());
        assert!(usable.matches(&ArChecksums { v1: 7, v2: 0 }).any());
        assert!(usable.matches_frame450(0x1234_5678));

        // 端到端：全零条目记录不得让 match_tracks / match_frame450 报命中。
        let binary = record_bytes(1, 1, 2, 3, &[(0, 0, 0)]);
        let database = parse_accuraterip_binary(&binary).unwrap();
        let report = database.match_tracks(&[ArChecksums { v1: 0, v2: 0 }]);
        assert_eq!(report.verified_tracks, 0);
        assert!(!report.all_verified);
        assert_eq!(report.max_confidence, 0);
        assert_eq!(match_frame450(&database, &[0]), vec![false]);
        // 正常条目对照：非 0 CRC + confidence > 0 时可命中。
        let binary = record_bytes(1, 1, 2, 3, &[(1, 5, 0)]);
        let database = parse_accuraterip_binary(&binary).unwrap();
        assert_eq!(
            database
                .match_tracks(&[ArChecksums { v1: 5, v2: 0 }])
                .verified_tracks,
            1
        );
    }

    // ------------------------------------------------------------------
    // 客户端：https→http 回退、缓存、header
    // ------------------------------------------------------------------

    fn client(mock: Arc<MockTransport>, clock: Arc<TestClock>) -> AccurateRipClient {
        AccurateRipClient::with_parts(
            mock,
            "Blushift-test/0.1 (https://example.test)",
            Duration::from_secs(60),
            clock,
            true,
        )
    }

    #[test]
    fn client_falls_back_to_http_after_network_error() {
        let mock = Arc::new(MockTransport::new());
        // R88：https 上连续传输失败会重试到上限（5 次）后才切 http。
        for _ in 0..5 {
            mock.push_error("tls handshake failed");
        }
        let binary = record_bytes(1, 1, 2, 3, &[(4, 5, 6)]);
        mock.push_bytes(Some("application/octet-stream"), binary);
        let clock = TestClock::new();
        let ar = client(mock.clone(), clock);

        let outcome = ar.lookup(&ids());
        assert!(matches!(outcome, ArLookup::Hit(_)));
        let urls = mock.request_urls();
        assert_eq!(urls.len(), 6, "https 5 次尝试 + http 1 次成功");
        assert!(urls[..5].iter().all(|url| url.starts_with("https://www.accuraterip.com/")));
        assert!(urls[5].starts_with("http://www.accuraterip.com/"));
    }

    #[test]
    fn client_sends_user_agent_and_accept_headers() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("application/octet-stream"),
            record_bytes(1, 1, 2, 3, &[(4, 5, 6)]),
        );
        let ar = client(mock.clone(), TestClock::new());
        ar.lookup(&ids());

        let request = &mock.requests()[0];
        assert_eq!(
            request.headers,
            vec![
                (
                    "User-Agent".to_owned(),
                    "Blushift-test/0.1 (https://example.test)".to_owned()
                ),
                ("Accept".to_owned(), "application/octet-stream".to_owned()),
            ]
        );
    }

    #[test]
    fn client_does_not_fallback_when_disabled() {
        let mock = Arc::new(MockTransport::new());
        mock.push_error("offline");
        let ar = AccurateRipClient::with_parts(
            mock.clone(),
            "Blushift-test/0.1",
            Duration::from_secs(60),
            TestClock::new(),
            false,
        );
        let outcome = ar.lookup(&ids());
        assert!(matches!(outcome, ArLookup::Network { .. }));
        assert!(outcome.is_unavailable());
        // R88：单 URL 有界重试 5 次（https only，不切 http）。
        assert_eq!(mock.request_count(), 5);
    }

    #[test]
    fn client_caches_hits_but_not_network_errors() {
        let mock = Arc::new(MockTransport::new());
        let binary = record_bytes(1, 1, 2, 3, &[(4, 5, 6)]);
        mock.push_bytes(Some("application/octet-stream"), binary);
        let clock = TestClock::new();
        let ar = client(mock.clone(), clock);

        assert!(matches!(ar.lookup(&ids()), ArLookup::Hit(_)));
        assert!(matches!(ar.lookup(&ids()), ArLookup::Hit(_)));
        assert_eq!(mock.request_count(), 1, "同 key 第二次查询应命中缓存");
        assert_eq!(ar.cache_len(), 1);

        ar.clear_cache();
        assert_eq!(ar.cache_len(), 0);

        // 网络错误不缓存：两次 lookup 都会真的发请求。
        // R88：每次 lookup 在 https 重试 5 次 + http 重试 5 次 = 10 次请求。
        let mock = Arc::new(MockTransport::new());
        for _ in 0..20 {
            mock.push_error("offline");
        }
        let ar = client(mock.clone(), TestClock::new());
        assert!(matches!(ar.lookup(&ids()), ArLookup::Network { .. }));
        assert!(matches!(ar.lookup(&ids()), ArLookup::Network { .. }));
        assert_eq!(mock.request_count(), 20);
        assert_eq!(ar.cache_len(), 0);
    }

    #[test]
    fn client_caches_not_listed_and_404_does_not_retry_other_scheme() {
        // 404 是「服务器明确答复未收录」：不需要再换 scheme 重试（省一次请求）。
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let ar = client(mock.clone(), TestClock::new());
        let outcome = ar.lookup(&ids());
        assert_eq!(outcome, ArLookup::NotListed(ArNotListedReason::NotFound));
        assert_eq!(mock.request_count(), 1);
        assert!(mock.request_urls()[0].starts_with("https://www.accuraterip.com/"));
        // 未收录结果已缓存。
        assert!(matches!(ar.lookup(&ids()), ArLookup::NotListed(_)));
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn client_caches_404_html_as_not_listed() {
        // 404 即使附带 HTML 错误页，仍是权威「未收录」：缓存，不换 scheme。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            404,
            Some("text/html; charset=utf-8"),
            "<html>not found</html>",
        ));
        let ar = client(mock.clone(), TestClock::new());
        assert_eq!(
            ar.lookup(&ids()),
            ArLookup::NotListed(ArNotListedReason::HtmlErrorPage)
        );
        assert_eq!(mock.request_count(), 1);
        assert_eq!(ar.cache_len(), 1);
        // 第二次命中 404 缓存，不再发请求。
        assert_eq!(
            ar.lookup(&ids()),
            ArLookup::NotListed(ArNotListedReason::HtmlErrorPage)
        );
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn client_success_html_is_unverified_not_cached_and_retry_can_hit() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            200,
            Some("text/html; charset=utf-8"),
            "<html>server error</html>",
        ));
        mock.push_bytes(
            Some("application/octet-stream"),
            record_bytes(1, 1, 2, 3, &[(4, 5, 6)]),
        );
        let ar = client(mock.clone(), TestClock::new());

        let first = ar.lookup(&ids());
        let ArLookup::Malformed { message } = &first else {
            panic!("200 HTML 必须未校验，实际 {first:?}");
        };
        assert!(message.contains("无法判断是否收录"), "{message}");
        assert!(!first.is_not_listed());
        assert!(first.is_unavailable());
        assert_eq!(ar.cache_len(), 0, "成功状态异常响应不得缓存");
        assert_eq!(mock.request_count(), 1);

        // 没有缓存，下一次查询重新请求；这次返回合法二进制 → 正常命中并缓存。
        let second = ar.lookup(&ids());
        assert!(matches!(second, ArLookup::Hit(_)), "{second:?}");
        assert_eq!(mock.request_count(), 2);
        assert_eq!(ar.cache_len(), 1);
    }

    #[test]
    fn client_success_empty_body_is_unverified_not_cached_and_retry_can_hit() {
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(200, None::<String>, Vec::new()));
        mock.push_bytes(
            Some("application/octet-stream"),
            record_bytes(1, 1, 2, 3, &[(4, 5, 6)]),
        );
        let ar = client(mock.clone(), TestClock::new());

        let first = ar.lookup(&ids());
        let ArLookup::Malformed { message } = &first else {
            panic!("200 空 body 必须未校验，实际 {first:?}");
        };
        assert!(message.contains("无法判断是否收录"), "{message}");
        assert!(!first.is_not_listed());
        assert!(first.is_unavailable());
        assert_eq!(ar.cache_len(), 0, "成功状态异常响应不得缓存");
        assert_eq!(mock.request_count(), 1);

        // 异常不缓存，下一次查询可重试并命中正常二进制。
        let second = ar.lookup(&ids());
        assert!(matches!(second, ArLookup::Hit(_)), "{second:?}");
        assert_eq!(mock.request_count(), 2);
        assert_eq!(ar.cache_len(), 1);
    }

    #[test]
    fn client_retries_5xx_bounded_then_falls_back_to_http() {
        // R88：5xx 属于 transient，先在有界重试内重试；耗尽后（非超时）切 http 再试一轮。
        let mock = Arc::new(MockTransport::new());
        for _ in 0..10 {
            mock.push_status(503);
        }
        let ar = client(mock.clone(), TestClock::new());
        let outcome = ar.lookup(&ids());
        let ArLookup::Network { message } = outcome else {
            panic!("5xx 耗尽后必须是「未校验（网络）」，而不是把服务器故障当坏 rip");
        };
        assert!(message.contains("CD_ONLINE_NETWORK_FAILURE"), "{message}");
        assert!(message.contains("attempts="), "{message}");
        assert!(message.contains("不代表抓轨结果错误"), "{message}");
        assert_eq!(mock.request_count(), 10, "https 5 + http 5（各重试到上限）");
    }

    #[test]
    fn client_malformed_response_is_not_retried_or_cached() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("application/octet-stream"), vec![1u8, 2, 3]);
        let ar = client(mock.clone(), TestClock::new());
        assert!(matches!(ar.lookup(&ids()), ArLookup::Malformed { .. }));
        assert_eq!(mock.request_count(), 1);
        assert_eq!(ar.cache_len(), 0);
    }

    #[test]
    fn client_does_not_retry_http_after_timeout_to_avoid_doubling_the_wait() {
        // R88：超时允许在 https 上有界重试（5 次），但耗尽后**不切 http** 二次等待
        //（W3 超时叠加修复：避免 2×5 次超时黑洞叠加）。
        let mock = Arc::new(MockTransport::new());
        // 5 次尝试全部超时（离线黑洞）；耗尽后不得切 http 二次等待。
        for _ in 0..5 {
            mock.push_timeout("connect timed out");
        }
        let ar = client(mock.clone(), TestClock::new());
        let outcome = ar.lookup(&ids());
        assert!(matches!(outcome, ArLookup::Network { .. }), "{outcome:?}");
        assert_eq!(mock.request_count(), 5, "https 有界重试 5 次后停止");
        assert!(
            mock.request_urls()
                .iter()
                .all(|url| url.starts_with("https://www.accuraterip.com/")),
            "超时耗尽后不得再向 http 发请求"
        );
    }

    #[test]
    fn client_falls_back_to_stale_cache_on_network_failure_with_markerable_age() {
        let mock = Arc::new(MockTransport::new());
        let clock = TestClock::new();
        mock.push_bytes(
            Some("application/octet-stream"),
            record_bytes(1, 1, 2, 3, &[(4, 5, 6)]),
        );
        let ar = client(mock.clone(), clock.clone());
        assert!(matches!(ar.lookup(&ids()), ArLookup::Hit(_)));
        assert_eq!(ar.cache_len(), 1);

        // 缓存过期（TTL 60s → 推进 2h），随后网络失败。
        clock.advance(Duration::from_secs(2 * 3600));
        mock.push_timeout("offline");
        let gate = crate::cd::online::http::HttpGate::never();
        let (outcome, stale_age) = ar.lookup_with(&ids(), &gate);
        assert!(
            matches!(outcome, ArLookup::Hit(_)),
            "离线时应回退过期缓存：{outcome:?}"
        );
        let age = stale_age.expect("回退过期缓存必须报告缓存年龄");
        assert!(age >= Duration::from_secs(2 * 3600), "{age:?}");
        let note = super::super::cache::stale_cache_note(age);
        assert!(super::super::cache::is_stale_cache_note(&note));

        // 明确的 warning 语义：note 含标记 + 年龄。
        assert!(note.contains("[stale-cache-fallback]"), "{note}");
    }

    #[test]
    fn client_aborts_without_request_when_gate_cancelled_or_expired() {
        let mock = Arc::new(MockTransport::new());
        let ar = client(mock.clone(), TestClock::new());

        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = crate::cd::online::http::HttpGate::from_cancel(&check);
        let (outcome, stale_age) = ar.lookup_with(&ids(), &gate);
        assert!(matches!(outcome, ArLookup::Network { .. }), "{outcome:?}");
        assert!(stale_age.is_none());
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
        if let ArLookup::Network { message } = outcome {
            assert!(message.contains("取消"), "{message}");
        }

        let never = crate::cd::online::http::HttpGate::never();
        let past = std::time::Instant::now() - Duration::from_millis(1);
        let expired = crate::cd::online::http::HttpGate::new(never.cancelled_ref(), Some(past));
        let (outcome, _) = ar.lookup_with(&ids(), &expired);
        assert!(matches!(outcome, ArLookup::Network { .. }), "{outcome:?}");
        assert_eq!(mock.request_count(), 0, "超预算后不得发请求");
    }

    #[test]
    fn client_rejects_oversized_response_with_stable_code() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("application/octet-stream"),
            vec![0u8; crate::cd::online::http::MAX_JSON_RESPONSE_BYTES + 1],
        );
        let ar = client(mock.clone(), TestClock::new());
        let outcome = ar.lookup(&ids());
        let ArLookup::Malformed { message } = outcome else {
            panic!("超大响应必须判为 Malformed：{outcome:?}");
        };
        assert!(
            message.contains("[CD_ONLINE_RESPONSE_TOO_LARGE]"),
            "必须带稳定错误码：{message}"
        );
        assert_eq!(mock.request_count(), 1);
        assert_eq!(ar.cache_len(), 0);
    }

    #[test]
    fn client_rejects_cross_host_redirect_with_stable_code() {
        // R111（SSRF）：https 响应 302 跟随到非 AccurateRip 主机 → 确定性拒绝，
        // 不使用响应体、不重试、不缓存；禁止降级到 http 二次等待前也不接受响应。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(302, None::<String>, Vec::<u8>::new())
                .with_final_url("http://evil.example/x"),
        );
        // 关闭 https→http 回退，确保断言的是「重定向拒绝」而不是回退行为。
        let ar = AccurateRipClient::with_parts(
            mock.clone(),
            "Blushift-test/0.1",
            Duration::from_secs(60),
            TestClock::new(),
            false,
        );
        let gate = crate::cd::online::http::HttpGate::never();
        let (outcome, stale_age) = ar.lookup_with(&ids(), &gate);
        let ArLookup::Network { message } = outcome else {
            panic!("跨域重定向必须映射为「未校验（网络）」：{outcome:?}");
        };
        assert!(
            message.contains(crate::cd::online::http::REDIRECT_REJECTED_CODE),
            "必须带稳定重定向拒绝码：{message}"
        );
        assert!(stale_age.is_none());
        assert_eq!(mock.request_count(), 1, "确定性拒绝不得重试");
        assert_eq!(ar.cache_len(), 0, "被拒绝的响应不得缓存");
        // IPv4 字面量重定向同样拒绝（避免 SSRF 指向内网地址）。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            crate::cd::online::http::HttpResponse::new(302, None::<String>, Vec::<u8>::new())
                .with_final_url("http://127.0.0.1/evil"),
        );
        let ar = AccurateRipClient::with_parts(
            mock.clone(),
            "Blushift-test/0.1",
            Duration::from_secs(60),
            TestClock::new(),
            false,
        );
        let (outcome, _) = ar.lookup_with(&ids(), &gate);
        let ArLookup::Network { message } = outcome else {
            panic!("IP 字面量重定向必须拒绝：{outcome:?}");
        };
        assert!(
            message.contains(crate::cd::online::http::REDIRECT_REJECTED_CODE),
            "{message}"
        );
    }

    #[test]
    #[ignore = "真实网络测试：需要 BLUSHIFT_ONLINE_TEST=1 且显式 --ignored"]
    fn live_accuraterip_lookup_is_env_gated() {
        // 真实网络测试：默认 #[ignore]；BLUSHIFT_ONLINE_TEST=1 时显式运行。
        if std::env::var("BLUSHIFT_ONLINE_TEST").as_deref() != Ok("1") {
            return;
        }
        let transport: SharedTransport = Arc::new(crate::cd::online::http::UreqTransport::new());
        let client = AccurateRipClient::new(transport);
        // whipper 测试夹具 `dBAR-011-0010e284-009228a3-9809ff0b.bin` 的 disc id：
        // 真实收录过的盘（响应内容随数据库变化，只冒烟断言可解析）。
        let fixture_ids = AccurateRipIds {
            id1: 0x0010_e284,
            id2: 0x0092_28a3,
            cddb: 0x9809_ff0b,
            audio_tracks: 11,
        };
        let outcome = client.lookup(&fixture_ids);
        match outcome {
            ArLookup::Hit(database) => {
                assert!(database.record_count() >= 1, "命中响应应至少 1 条记录");
                assert_eq!(database.track_count(), 11);
            }
            // 网络不可用/数据库未收录都不算 live 冒烟失败。
            ArLookup::NotListed(_) | ArLookup::Network { .. } | ArLookup::Server { .. } => {}
            ArLookup::Malformed { .. } => panic!("AccurateRip 返回无法解析的二进制"),
        }
    }
}
