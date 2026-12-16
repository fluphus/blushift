//! R102：CD 读偏移检测——上游算法/行为移植（fre:ac / CUETools / whipper / cyanrip）。
//!
//! ## 版权与来源（GPL-3.0-or-later）
//!
//! 本项目整体许可为 **GPL-3.0-or-later**（见仓库根 `LICENSE` / `NOTICE`）。本模块
//! 移植下列上游项目的算法、常量与行为；上游均为 GPL 兼容许可，按 GPL-3.0-or-later
//! 合并分发，并保留原始版权与来源：
//!
//! - **fre:ac**（GPL-2.0-or-later），`Copyright (C) 2001-2022 Robert Kausch
//!   <robert.kausch@freac.org>`：
//!   - `components/verifier/accuraterip/drive.cpp:145-299`（参考盘 track1 固定窗口
//!     `445` 帧起读 `11` 扇区、窗口内 4 B 位移穷举、frame450 比较、候选
//!     `i/4 - 5*588`、DriveOffsets 表 tie-break、多盘候选交集、Automatic/Verified
//!     配置级别）→ [`freac_scan_track1_window`]、[`FreacSession`]、
//!     [`effective_configuration_level`]；
//!   - `components/verifier/accuraterip/algorithm.cpp:45-84`（AR v1/v2 权重与
//!     首/末轨跳 5 扇区）→ [`CrcPrefixSums::track_crc_v1_at`]；
//!   - `components/verifier/accuraterip/algorithm.cpp:86-117`（disc id，已有实现
//!     见 `cd::ids`，本模块不重复）；
//!   - `components/verifier/accuraterip/driveoffsets.cpp:44-125`（DriveOffsets
//!     解析；本产品已有 `cd::offsets`，此处仅对接匹配/tie-break）。
//! - **CUETools**（GPL-2.0-or-later），`Copyright (C) 2006-2008 Moitah
//!   <moitah@yahoo.com>`、`Copyright (C) 2008-2025 Gregory S. Chudov
//!   <gchudov@gmail.com>`（上游 `License.txt:4-5`）：
//!   - `CUETools.AccurateRip/AccurateRip.cs:130-176`（`CRC`/`CRC450` 的前缀和
//!     O(1) 公式：`crcb - crca - offs*(sumb-suma)`）；
//!   - `CUETools.AccurateRip/AccurateRip.cs:1036-1134`（“Offsetted by N”、
//!     “More than 16 offsets match!” 与 per-track “Accurately ripped with
//!     offset(s)” 语义）；
//!   - `CUETools.AccurateRip/AccurateRip.cs:1358-1365`（`_arOffsetRange =
//!     5*588-1 = 2939` 搜索半径）。→ [`CrcPrefixSums`]、
//!     [`find_offsetted_offsets`]、[`OffsettedReport::render_lines`]。
//! - **whipper**（GPL-3.0-or-later），`Copyright (C) 2009 Thomas Vander Stichele`：
//!   - `whipper/command/offset.py:49-227`（单轨先试 + 其余轨整轨确认、末轨不参与、
//!     失败/歧义文案、≥3 轨要求）→ [`whipper_plan`]、[`whipper_evaluate`]；
//!   - `whipper/program/cdparanoia.py:286-296`（`--sample-offset > 587` 的上游
//!     bug 警告与 issue 链接）→ [`paranoia_offset_warning`]。
//! - **cyanrip**（LGPL-2.1-or-later；本产品以 GPL-3.0-or-later 分发其算法行为，
//!   依据 LGPL-2.1 §3 允许转为 GPL 的条款；版权/作者见上游 `LICENSE.md` 与
//!   各源文件头，本模块不另行声称）：
//!   - `src/cyanrip_main.c:509-642`（`-f` 的 range 从 6 帧倍增、frame450 单帧
//!     滑窗、候选命中要求 CRC 非 0 且等于该轨 AR 记录的最大 confidence、
//!     confidence 累加/不同值重置、失败文案）→ [`cyanrip_range_schedule`]、
//!     [`CyanripProbe`]、[`cyanrip_classify_failure`]；
//!   - `src/accurip.c:257-271`（`crip_find_ar` 遍历全部 entry 取 confidence；
//!     本产品 `cd::online::accuraterip` 已实现同语义，本模块复用其数据模型）。
//!
//! ## 模块职责
//!
//! 纯离线算法层：**不读光驱、不联网、不运行外部程序**。输入是调用方已读到的
//! PCM（偏移 0 或校准重读后的整轨/窗口）与已查询到的 AR 数据库
//! （[`ArDatabase`]），输出是候选偏移、置信度、tie-break 结果与失败原因。
//!
//! 三个使用层次：
//!
//! 1. **窗口层**（fre:ac / cyanrip）：只读 track 450 帧附近 `2R` 扇区，滑窗穷举
//!    ±2939 sample-pair 的 4 B 位移，用 `frame450` 单帧加权 CRC 匹配 AR 记录的
//!    `Frame450CRC` → [`scan_frame450_offsets_in_track`] /
//!    [`freac_scan_track1_window`] / [`CrcPrefixSums::scan_frame450`]；
//! 2. **整盘层**（CUETools）：对整盘音频 PCM **逐轨流式**累加前缀边界表
//!    （内存 O(range)，支持 80 分钟整盘），O(1) 计算任意候选偏移的整轨 CRC（v1）
//!    与 frame450 CRC；报告 “Offsetted by N”（±2939，最多 16 个）
//!    → [`find_offsetted_offsets`]；
//! 3. **判定层**（fre:ac / whipper）：候选交集、DriveOffsets 表 tie-break、
//!    多盘确认、末轨排除、`|offset|>587` 警告、置信度与失败分类
//!    → [`FreacSession`]、[`whipper_evaluate`]、[`cyanrip_classify_failure`]、
//!    [`decide_candidates`]、[`outcome_from_candidates`]。
//!
//! ## 与既有模块的对接
//!
//! - `cd::crc::ar_crc_450`：本模块 [`sector_weighted_crc`] / [`frame450_crc_at`]
//!   与其同规格（单测钉死等价），[`verify_frame450_aligned`] 直接调用它；
//! - `cd::online::accuraterip::match_frame450`：本模块 [`verify_frame450_aligned`]
//!   与 [`ArFrame450Index`] 单测交叉验证与它一致；搜索窗口层的
//!   [`ArFrame450Index`] 只是为 O(1) 候选查找建的倒排索引，数据语义相同；
//! - `cd::offsets::DriveOffsetTable`：本模块 [`decide_candidates`] /
//!   [`table_hint`] 用其 `match_drive` / `suggestions` 做 tie-break 与建议，
//!   不重新解析 `DriveOffsets.bin`。
//!
//! ## R94 适配（不修改 R94 未合入的 UI/命令）
//!
//! R94 的 `cd::calibrate` 分支已有 `frame450_window_crc` + `scan_candidate_offsets`
//! 的朴素实现。本模块提供可直接替换的等价入口：
//!
//! - [`scan_offset0_tracks`]：输入 R94 已读的 `(track_number, audio_ordinal,
//!   偏移 0 整轨 PCM)`，一次返回按「命中轨数/confidence/|offset|」排序的候选
//!   （语义与 R94 `scan_candidate_offsets` 相同）；
//! - [`intersect_track_scans`] / [`aggregate_track_scans`]：严格交集（whipper
//!   口径）或按轨聚合（cyanrip 口径）；
//! - [`decide_candidates`]：用 `DriveOffsetTable` 做 fre:ac 式 tie-break，
//!   多候选时**绝不猜**；
//! - [`outcome_from_candidates`]：唯一 + 整轨 AR 复核通过才给 `Verified`，
//!   否则只给 `Suggested`/`Ambiguous`；`|offset|>587` 自动附 whipper 警告；
//! - 迁移建议：把 R94 的读轨结果交给 [`scan_offset0_tracks`]，用本模块的
//!   [`OffsetCandidate`] 映射回 `CalibrationHit`/`OffsetSuggestion`。本模块不新增命令/DTO。
//!
//! ## 硬性约束（与 R96 §3 对齐）
//!
//! - **永不自动应用**：本模块只给候选/建议；写设置必须由命令层在用户显式确认后
//!   执行；
//! - **crc == 0 必须拒绝**（全零/静音帧加权和为 0，无判别力）；
//! - 候选必须来自 AR 数据库的真实 `Frame450CRC`（非 0），多候选不得猜测；
//! - 大读偏移（> 587 samples）只提示 cyanrip 的「盘缘可能静音/未 overread」行为，
//!   方向必须与 `A[k] = R[k + d]` 一致：正偏移缺 lead-out（末轨末尾）、负偏移缺
//!   lead-in（首轨开头）；不得声称 libcdio 读错位（R111：libcdio-paranoia #14
//!   只影响 cd-paranoia CLI，不影响 cyanrip 应用层 `-s`；AR/frame450 不受影响）。
//! - 搜索半径上限 `±2939`（AR 5 扇区检测窗口）；fre:ac 的 `-2940` 边界候选
//!   在 [`freac_scan_track1_window`] 中保留（上游行为），需要 AR 口径时用
//!   [`freac_scan_track1_ar_range`] 过滤。

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use crate::cd::crc::{ArChecksums, CrcError, SECTOR_SAMPLE_PAIRS, ar_crc_450, ar_crc_v1_v2};
use crate::cd::offsets::{DriveOffsetTable, MatchedOffset};
use crate::cd::online::accuraterip::ArDatabase;

/* ─── 常量（都与上游精确口径一致，单位见注释）───────────────────────────── */

/// 一个 CD 帧的 stereo sample-pair 数：`2352 / 4 = 588`。
pub const PAIRS_PER_FRAME: u32 = SECTOR_SAMPLE_PAIRS;
/// 帧450 的 0 基帧号（AR 偏移检测固定取该帧起 1 个扇区）。
pub const FRAME_450: u32 = 450;
/// 帧450 在一个“整轨 PCM 缓冲区”里的起始 sample-pair 下标：`450*588 = 264600`。
pub const FRAME_450_START_PAIR: u64 = FRAME_450 as u64 * PAIRS_PER_FRAME as u64;
/// frame450 CRC 的窗口长度（sample-pair）：1 个扇区 = 588。
pub const FRAME_450_WINDOW_PAIRS: u64 = PAIRS_PER_FRAME as u64;
/// 一个扇区的字节数（16-bit stereo 44.1 kHz）。
pub const BYTES_PER_FRAME: usize = 2352;

/// AR 偏移检测搜索半径上限：`5*588 - 1 = 2939` sample-pair。
///
/// 来源：CUETools `AccurateRip.cs:1358`（`_arOffsetRange = 5 * 588 - 1`）；
/// fre:ac 的窗口穷举实际到 `-2940`（见 [`FREAC_MIN_CANDIDATE_OFFSET`]），
/// 超出 AR 窗口的候选不可能命中数据库，本模块按 AR 口径裁剪。
pub const AR_OFFSET_RANGE: i32 = 5 * PAIRS_PER_FRAME as i32 - 1;

/// fre:ac 参考盘 track1 读取起点（帧，0 基）：`drive.cpp:195` `Seek(445 * samplesPerSector)`。
pub const FREAC_WINDOW_START_FRAME: u32 = 445;
/// fre:ac 读取的扇区数：`drive.cpp:199` `bytes >= 11 * bytesPerSector`。
pub const FREAC_WINDOW_FRAMES: usize = 11;
/// fre:ac 实际作为候选起点的字节窗口：`drive.cpp:203` `i < 10 * bytesPerSector`。
pub const FREAC_SCAN_BYTES: usize = 10 * BYTES_PER_FRAME;
/// fre:ac 候选下界：`drive.cpp:214` `i / 4 - 5 * samplesPerSector` = `-2940`。
pub const FREAC_MIN_CANDIDATE_OFFSET: i32 = -(5 * PAIRS_PER_FRAME as i32);

/// whipper 的 offset find 最少轨数：`offset.py:92-95`（<3 轨直接拒绝）。
pub const WHIPPER_MIN_TRACKS: usize = 3;
/// whipper 的 `--sample-offset` 上游 bug 阈值：`cdparanoia.py:286`（`> 587`）。
pub const WHIPPER_OFFSET_PARANOIA_THRESHOLD: i32 = 587;

/// cyanrip `-f` 初始 range（帧）：`cyanrip_main.c:1685` `find_drive_offset_range = 6`。
pub const CYANRIP_INITIAL_RANGE_FRAMES: u32 = 6;
/// cyanrip range 倍增上限（帧）：`6 * 2^9 = 3072`，覆盖 `±2939` sample-pair。
pub const CYANRIP_MAX_RANGE_FRAMES: u32 = 3072;
/// cyanrip 建议的最低确认置信度（R96 §3.4：`confidence == 1` 只作候选建议，
/// 不得自动应用；`>= 2` 才可作为建议值）。
pub const CYANRIP_RECOMMENDED_CONFIDENCE: u8 = 2;

/// CUETools verbose 报告最多列出的 “Offsetted by N” 条目数：`AccurateRip.cs:1053,1088`。
pub const MAX_REPORTED_OFFSETS: usize = 16;

/// 前缀和索引允许的最大 sample-pair 数。
///
/// 每个 pair 需要 `2 * u32`（加权前缀 + 朴素前缀），4M pairs ≈ 16 MB PCM /
/// 32 MB 索引。整盘 80 分钟镜像约 2.1 亿 pairs，**不要**对整盘建
/// [`CrcPrefixSums`] 索引：偏移搜索请用 [`scan_frame450_offsets_in_track`] 的
/// 本地窗口入口，整盘 “Offsetted by N” 请用流式边界表的
/// [`find_offsetted_offsets`]（内存 O(range)，与整盘长度无关）。超出本上限的
/// [`CrcPrefixSums::new`] 返回 [`OffsetSearchError::PrefixTooLarge`]，绝不静默 OOM。
pub const MAX_PREFIX_PAIRS: usize = 4_000_000;

/* ─── 错误与失败原因 ─────────────────────────────────────────────────────── */

/// 纯算法层错误（输入非法/越界；不是“校准失败”的业务原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetSearchError {
    /// PCM 字节数不是 4 的倍数（16-bit stereo sample-pair 必须完整）。
    UnalignedPcm {
        /// 实际字节数。
        bytes: usize,
    },
    /// PCM/窗口太短，放不下需要读取的扇区。
    PcmTooShort {
        /// 实际字节数。
        bytes: usize,
        /// 至少需要的字节数。
        minimum_bytes: usize,
    },
    /// 整轨比 `450 帧 + 搜索半径 + 1 扇区` 还短，无法做 frame450 检测。
    TrackTooShort {
        /// TOC 轨道号。
        track: u8,
        /// 实际帧数。
        frames: u32,
        /// 该搜索半径下最少需要的帧数（[`min_track_frames`]）。
        minimum_frames: u32,
    },
    /// 搜索半径非法（必须 `0..=2939` sample-pair）。
    InvalidRange {
        /// 传入的半径。
        range: i32,
    },
    /// 候选偏移越界（负偏移把窗口推到 PCM 起点之前）。
    OutOfBounds {
        /// 需要访问的起始 sample-pair（可为负）。
        start_pair: i64,
        /// 缓冲区 sample-pair 数。
        pairs: u64,
    },
    /// 前缀和索引输入过大（见 [`MAX_PREFIX_PAIRS`]）。
    PrefixTooLarge {
        /// 实际 pairs。
        pairs: usize,
        /// 允许上限。
        maximum: usize,
    },
    /// 前缀和窗口长度为 0（调用方 bug）。
    EmptyWindow,
    /// CRC 层错误（透传 `cd::crc`）。
    Crc {
        /// 错误文本。
        message: String,
    },
}

impl fmt::Display for OffsetSearchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnalignedPcm { bytes } => write!(
                formatter,
                "PCM 字节数 {bytes} 不是 4 的倍数（16-bit stereo sample-pair 必须完整）"
            ),
            Self::PcmTooShort {
                bytes,
                minimum_bytes,
            } => write!(
                formatter,
                "PCM 只有 {bytes} 字节，至少需要 {minimum_bytes} 字节"
            ),
            Self::TrackTooShort {
                track,
                frames,
                minimum_frames,
            } => write!(
                formatter,
                "轨道 {track} 只有 {frames} 帧，需要至少 {minimum_frames} 帧才能做 frame450 偏移检测"
            ),
            Self::InvalidRange { range } => write!(
                formatter,
                "偏移搜索半径 {range} 非法：只接受 0..={AR_OFFSET_RANGE} sample-pair"
            ),
            Self::OutOfBounds { start_pair, pairs } => write!(
                formatter,
                "候选窗口起点 {start_pair} 越界（缓冲区共 {pairs} sample-pair）"
            ),
            Self::PrefixTooLarge { pairs, maximum } => write!(
                formatter,
                "前缀和索引输入 {pairs} sample-pair 超过上限 {maximum}；请改用窗口/单轨片段"
            ),
            Self::EmptyWindow => write!(formatter, "前缀和窗口长度为 0"),
            Self::Crc { message } => write!(formatter, "CRC 计算失败：{message}"),
        }
    }
}

impl Error for OffsetSearchError {}

impl From<CrcError> for OffsetSearchError {
    fn from(error: CrcError) -> Self {
        match error {
            CrcError::UnalignedPcm { bytes } => Self::UnalignedPcm { bytes },
            other => Self::Crc {
                message: other.to_string(),
            },
        }
    }
}

/// 偏移搜索/校准的**业务失败原因**（映射到 UI/日志文案；全部可解释，不静默）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetFailure {
    /// AR 数据库没有这张盘（仅 HTTP 404；含 404 状态下的 HTML 错误页）。
    NotInDatabase,
    /// AR 查询不可用（离线/服务器错误/2xx HTML 或空体/响应异常）：不是“盘不对”，不能当坏 rip。
    ArUnavailable {
        /// 可复制的错误描述。
        message: String,
    },
    /// 没有音频轨。
    NoAudioTracks,
    /// 参与判定的轨数不足（whipper：`offset find` 至少 3 轨）。
    NotEnoughTracks {
        /// 实际音频轨数。
        found: usize,
        /// 最少需要。
        minimum: usize,
    },
    /// AR 记录缺少 `Frame450CRC`（很旧的提交/极短轨），无法做偏移检测。
    NoFrame450Data,
    /// 所有候选轨都短于 `450 帧 + 搜索半径 + 1 扇区`。
    TrackTooShort {
        /// 该搜索半径下最少需要的帧数。
        minimum_frames: u32,
        /// 实际最长可用轨的帧数。
        longest_frames: u32,
    },
    /// 在 `±range` 内没有候选命中（读错误/盘面损伤/压片与库不符/偏移超范围）。
    NoMatchInRange {
        /// 搜索半径（sample-pair）。
        range: i32,
    },
    /// 多个候选且无法唯一化：**绝不猜**，需要第二张 AR 参考盘/官方表 tie-break。
    Ambiguous {
        /// 候选偏移（升序）。
        candidates: Vec<i32>,
    },
    /// 读盘失败（后端错误文本；调用方映射）。
    ReadError {
        /// 可复制错误描述。
        message: String,
    },
    /// 用户取消。
    Cancelled,
}

impl OffsetFailure {
    /// 稳定短标签（日志/结果字段用）。
    pub fn label(&self) -> &'static str {
        match self {
            Self::NotInDatabase => "not_in_database",
            Self::ArUnavailable { .. } => "ar_unavailable",
            Self::NoAudioTracks => "no_audio_tracks",
            Self::NotEnoughTracks { .. } => "not_enough_tracks",
            Self::NoFrame450Data => "no_frame450_data",
            Self::TrackTooShort { .. } => "track_too_short",
            Self::NoMatchInRange { .. } => "no_match_in_range",
            Self::Ambiguous { .. } => "ambiguous",
            Self::ReadError { .. } => "read_error",
            Self::Cancelled => "cancelled",
        }
    }

    /// 面向用户的中文原因（含下一步动作；措辞语义移植自 whipper/cyanrip 的失败提示）。
    pub fn message(&self) -> String {
        match self {
            Self::NotInDatabase => "这张盘不在 AccurateRip 数据库：无法用参考盘校准；\
                 请换一张常见商业 CD（非自刻盘）"
                .to_string(),
            Self::ArUnavailable { message } => format!(
                "AccurateRip 查询不可用（{message}）：请检查网络/代理后重试；\
                 也可先手动输入偏移"
            ),
            Self::NoAudioTracks => "该盘没有音频轨，无法校准（请换 Audio CD）".to_string(),
            Self::NotEnoughTracks { found, minimum } => format!(
                "whipper offset find 需要至少 {minimum} 条音轨（当前 {found} 条）：\
                 请换一张曲目更多的参考盘"
            ),
            Self::NoFrame450Data => "AccurateRip 记录缺少偏移检测校验值（Frame450CRC，\
                 可能是很旧的提交）：无法用该盘校准，请换一张盘"
                .to_string(),
            Self::TrackTooShort {
                minimum_frames,
                longest_frames,
            } => format!(
                "没有足够长的轨道可做偏移检测：需要 ≥{minimum_frames} 帧\
                 （约 {seconds} 秒），最长可用轨只有 {longest_frames} 帧",
                seconds = *minimum_frames as f64 / 75.0
            ),
            Self::NoMatchInRange { range } => format!(
                "在 ±{range} sample-pair 内没有匹配的读偏移：可能读盘错误/盘面损伤，\
                 或该盘的 pressing 与数据库记录不一致。请清洁光盘后重试或换一张参考盘"
            ),
            Self::Ambiguous { candidates } => format!(
                "命中 {} 个候选偏移（{}）：无法唯一确定，绝不自动应用；\
                 请换第二张 AccurateRip 参考盘做交集，或用官方 DriveOffsets 表 tie-break",
                candidates.len(),
                candidates
                    .iter()
                    .map(|offset| offset_text(*offset))
                    .collect::<Vec<_>>()
                    .join(" / ")
            ),
            Self::ReadError { message } => format!("读盘失败：{message}"),
            Self::Cancelled => "校准已取消（未写入任何设置）".to_string(),
        }
    }
}

impl fmt::Display for OffsetFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl Error for OffsetFailure {}

/* ─── 候选模型 ───────────────────────────────────────────────────────────── */

/// 单轨上某个候选偏移的 frame450 命中明细。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame450Candidate {
    /// 候选读偏移（sample-pair；正负号与 EAC/cyanrip `-s` 同口径）。
    pub offset: i32,
    /// 本地算出的 frame450 CRC（非 0）。
    pub crc: u32,
    /// TOC 轨道号。
    pub track_number: u8,
    /// 音频轨序号（0 基，对应 AR 数据库 `tracks[]` 下标）。
    pub audio_ordinal: u8,
    /// 命中的 AR 记录 `(记录下标, confidence)`（`ArDatabase::records`）。
    pub records: Vec<(usize, u8)>,
    /// 命中记录中的最大 confidence（1..=255）。
    pub max_confidence: u8,
}

/// 某条轨在某候选偏移上的命中证据（多轨聚合用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame450Evidence {
    /// TOC 轨道号。
    pub track_number: u8,
    /// 音频轨序号（0 基）。
    pub audio_ordinal: u8,
    /// 本地 frame450 CRC。
    pub frame450_crc: u32,
    /// 命中的 AR 记录 `(记录下标, confidence)`。
    pub records: Vec<(usize, u8)>,
    /// 命中记录的最大 confidence。
    pub max_confidence: u8,
}

impl Frame450Evidence {
    fn from_candidate(candidate: &Frame450Candidate) -> Self {
        Self {
            track_number: candidate.track_number,
            audio_ordinal: candidate.audio_ordinal,
            frame450_crc: candidate.crc,
            records: candidate.records.clone(),
            max_confidence: candidate.max_confidence,
        }
    }

    /// 命中的 AR 记录下标（兼容只关心下标时的便利方法）。
    pub fn record_indices(&self) -> Vec<usize> {
        self.records.iter().map(|(index, _)| *index).collect()
    }
}

/// 多条轨聚合后的候选偏移（`offset` 相同才聚合）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetCandidate {
    /// 候选读偏移（sample-pair）。
    pub offset: i32,
    /// 命中记录中的最大 confidence。
    pub max_confidence: u8,
    /// 确认该偏移的轨数。
    pub tracks_confirmed: u8,
    /// 参与聚合的轨数。
    pub tracks_total: u8,
    /// 逐轨证据（按 track_number 排序）。
    pub evidence: Vec<Frame450Evidence>,
}

impl OffsetCandidate {
    /// 是否所有参与轨都确认了这个偏移（whipper 的“整轨确认”口径）。
    pub fn is_confirmed_on_all_tracks(&self) -> bool {
        self.tracks_confirmed == self.tracks_total
    }

    /// 展示用 sign+数值（`+667` / `-54`）。
    pub fn offset_text(&self) -> String {
        offset_text(self.offset)
    }

    /// 一行摘要。
    pub fn summary_line(&self) -> String {
        format!(
            "{:+}（{}/{} 轨，confidence {}）",
            self.offset, self.tracks_confirmed, self.tracks_total, self.max_confidence
        )
    }
}

/// 单轨扫描结果（[`aggregate_track_scans`] / [`intersect_track_scans`] 的输入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackScan {
    /// TOC 轨道号。
    pub track_number: u8,
    /// 音频轨序号（0 基）。
    pub audio_ordinal: u8,
    /// 该轨命中的候选偏移（通常唯一，静音/周期音频可能多个）。
    pub candidates: Vec<Frame450Candidate>,
}

impl TrackScan {
    /// 构造单轨扫描结果。
    pub fn new(track_number: u8, audio_ordinal: u8, candidates: Vec<Frame450Candidate>) -> Self {
        Self {
            track_number,
            audio_ordinal,
            candidates,
        }
    }
}

/// 展示用 `sign + 绝对值`（`+667` / `-54` / `+0`）。
pub fn offset_text(offset: i32) -> String {
    format!("{offset:+}")
}

/* ─── AR 数据库 frame450 倒排索引 ───────────────────────────────────────── */

/// 一条 AR 记录匹配信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame450Match {
    /// 命中的 AR 记录 `(记录下标, confidence)`。
    pub records: Vec<(usize, u8)>,
    /// 命中记录的最大 confidence。
    pub max_confidence: u8,
}

/// 按「音频轨序号 → frame450 CRC → AR 记录」建的倒排索引（偏移搜索热路径）。
///
/// 语义与 [`crate::cd::online::accuraterip::match_frame450`] 完全一致（任一 record
/// 的任一轨命中即可，`crc != 0`
/// 才有效）；只是把它变成 O(1) 查找。单测交叉验证两者一致。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArFrame450Index {
    tracks: Vec<BTreeMap<u32, Vec<(usize, u8)>>>,
}

impl ArFrame450Index {
    /// 从 AR 数据库建索引（忽略 `frame450_crc == 0` 的记录）。
    pub fn from_database(database: &ArDatabase) -> Self {
        let track_count = database.track_count();
        let mut tracks: Vec<BTreeMap<u32, Vec<(usize, u8)>>> = vec![BTreeMap::new(); track_count];
        for (record_index, record) in database.records.iter().enumerate() {
            for (ordinal, entry) in record.tracks.iter().enumerate() {
                if !entry.has_submissions() || entry.frame450_crc == 0 {
                    continue;
                }
                let Some(track) = tracks.get_mut(ordinal) else {
                    // 记录轨数比数据库声明多（异常数据）：忽略多余项，不 panic。
                    continue;
                };
                track
                    .entry(entry.frame450_crc)
                    .or_default()
                    .push((record_index, entry.confidence));
            }
        }
        Self { tracks }
    }

    /// 索引里的音频轨数。
    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// 某音频轨是否有可用的 frame450 校验值。
    pub fn has_frame450(&self, audio_ordinal: usize) -> bool {
        self.tracks
            .get(audio_ordinal)
            .is_some_and(|track| !track.is_empty())
    }

    /// 某音频轨任意记录的 frame450 最大 confidence（0 = 无数据）。
    pub fn max_confidence(&self, audio_ordinal: usize) -> u8 {
        self.tracks
            .get(audio_ordinal)
            .and_then(|track| track.values().flatten().map(|(_, conf)| *conf).max())
            .unwrap_or(0)
    }

    /// 任意音频轨是否存在 frame450 数据。
    pub fn any_frame450(&self) -> bool {
        self.tracks.iter().any(|track| !track.is_empty())
    }

    /// 查找本地 frame450 CRC 的命中记录（`crc == 0` 永远不匹配）。
    pub fn matches(&self, audio_ordinal: usize, crc: u32) -> Option<Frame450Match> {
        if crc == 0 {
            return None;
        }
        let entries = self.tracks.get(audio_ordinal)?.get(&crc)?;
        let mut max_confidence = 0u8;
        for (_record_index, confidence) in entries {
            max_confidence = max_confidence.max(*confidence);
        }
        Some(Frame450Match {
            records: entries.clone(),
            max_confidence,
        })
    }
}

/* ─── CUETools：O(1) 前缀和 CRC / CRC450 ─────────────────────────────────── */

/// 一整段 PCM 的两个前缀和：
///
/// ```text
/// weighted[i] = Σ_{j<i} value[j] * (j + 1)        (mod 2^32)
/// plain[i]    = Σ_{j<i} value[j]                  (mod 2^32)
/// ```
///
/// 任意窗口 `[start, start+len)` 的「窗口内相对加权和」（权重 1..=len）为：
///
/// ```text
/// crc = (weighted[start+len] - weighted[start])
///     - start * (plain[start+len] - plain[start])      (mod 2^32)
/// ```
///
/// 这正是 CUETools `AccurateRip.cs:168-176` 的 `crcb - crca - offs*(sumb-suma)`
/// （`offs = 450*588 + oi`，窗口固定 588）。整轨 v1（带首/末轨 5 扇区跳过）同样
/// 可用一次前缀差 + 一次线性修正 O(1) 得到（[`Self::track_crc_v1_at`]）。
///
/// **内存**：`2 * u32 / pair`；本结构只应用于窗口/单轨片段，整盘镜像请分轨处理
/// （见 [`MAX_PREFIX_PAIRS`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrcPrefixSums {
    weighted: Vec<u32>,
    plain: Vec<u32>,
    pairs: u64,
}

impl CrcPrefixSums {
    /// 扫描整段 PCM 建前缀和（O(n)；输入必须 4 字节对齐）。
    pub fn new(pcm: &[u8]) -> Result<Self, OffsetSearchError> {
        if pcm.len() % 4 != 0 {
            return Err(OffsetSearchError::UnalignedPcm { bytes: pcm.len() });
        }
        let pairs = pcm.len() / 4;
        if pairs == 0 {
            return Err(OffsetSearchError::PcmTooShort {
                bytes: 0,
                minimum_bytes: 4,
            });
        }
        if pairs > MAX_PREFIX_PAIRS {
            return Err(OffsetSearchError::PrefixTooLarge {
                pairs,
                maximum: MAX_PREFIX_PAIRS,
            });
        }
        let mut weighted = Vec::with_capacity(pairs + 1);
        let mut plain = Vec::with_capacity(pairs + 1);
        weighted.push(0u32);
        plain.push(0u32);
        let mut weight_sum = 0u32;
        let mut plain_sum = 0u32;
        for (index, chunk) in pcm.chunks_exact(4).enumerate() {
            let value = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            weight_sum = weight_sum.wrapping_add(value.wrapping_mul(index as u32 + 1));
            plain_sum = plain_sum.wrapping_add(value);
            weighted.push(weight_sum);
            plain.push(plain_sum);
        }
        Ok(Self {
            weighted,
            plain,
            pairs: pairs as u64,
        })
    }

    /// 缓冲区 sample-pair 数。
    pub fn pair_count(&self) -> u64 {
        self.pairs
    }

    /// 任意窗口 `[start_pair, start_pair + len_pairs)` 的窗口内相对加权和
    /// （权重 1..=len_pairs），O(1)。
    pub fn window_crc_at(&self, start_pair: u64, len_pairs: u64) -> Result<u32, OffsetSearchError> {
        if len_pairs == 0 {
            return Err(OffsetSearchError::EmptyWindow);
        }
        let end_pair = start_pair
            .checked_add(len_pairs)
            .ok_or(OffsetSearchError::OutOfBounds {
                start_pair: start_pair as i64,
                pairs: self.pairs,
            })?;
        if end_pair > self.pairs {
            return Err(OffsetSearchError::OutOfBounds {
                start_pair: start_pair as i64,
                pairs: self.pairs,
            });
        }
        let weighted =
            self.weighted[end_pair as usize].wrapping_sub(self.weighted[start_pair as usize]);
        let plain = self.plain[end_pair as usize].wrapping_sub(self.plain[start_pair as usize]);
        Ok(weighted.wrapping_sub((start_pair as u32).wrapping_mul(plain)))
    }

    /// 帧450 CRC：等价于对「该窗口第一个扇区」调用 `cd::crc::ar_crc_450` 的结果
    /// （单测钉死），O(1)。
    pub fn frame450_crc_at(&self, start_pair: u64) -> Result<u32, OffsetSearchError> {
        self.window_crc_at(start_pair, FRAME_450_WINDOW_PAIRS)
    }

    /// 整轨 AR v1（AccurateRip 每轨 CRC 的低 32 位版本）在候选偏移 `offset`
    /// 处的值，O(1)。
    ///
    /// 权重口径与 [`crate::cd::crc::ar_crc_v1_v2`] 完全一致：位置权重从**缓冲区
    /// 起点**算起（`j + 1`），首轨开头与末轨结尾各跳过 5 扇区（参考实现的
    /// 2939/2940 边界语义，见 `crc.rs` 文档）；`offset == 0` 时必须等于
    /// `ar_crc_v1_v2(...).v1`（单测钉死）。
    ///
    /// 对应 CUETools `CRC(iTrack, oi)`（`AccurateRip.cs:145-165`，v2 只在
    /// `oi == 0` 参与比较，故此处只移植 v1 的 O(1) 版本）。
    pub fn track_crc_v1_at(
        &self,
        track_start_pair: u64,
        track_pairs: u64,
        offset: i32,
        is_first_track: bool,
        is_last_track: bool,
    ) -> Result<u32, OffsetSearchError> {
        let skip_start: i64 = if is_first_track {
            (5 * PAIRS_PER_FRAME - 1) as i64
        } else {
            0
        };
        let skip_end: i64 = if is_last_track {
            (5 * PAIRS_PER_FRAME) as i64
        } else {
            0
        };
        let base = track_start_pair as i64 + offset as i64;
        let start = base + skip_start;
        let end = base + track_pairs as i64 - skip_end;
        // 参考实现对“短到跳过区间为空”的轨道返回 0（不 panic），保持同语义。
        if end <= start || start >= self.pairs as i64 {
            return Ok(0);
        }
        // `base` 允许为负：首轨开头被跳过 2939 个 pair，负偏移只要求实际参与
        // 加权的窗口 `[start, end)` 落在缓冲区内（`base` 只进加权公式，负值按
        // 2^32 回绕与参考实现的绝对位置权重等价）。
        if start < 0 || end < 0 || end as u64 > self.pairs {
            return Err(OffsetSearchError::OutOfBounds {
                start_pair: start,
                pairs: self.pairs,
            });
        }
        let weighted = self.weighted[end as usize].wrapping_sub(self.weighted[start as usize]);
        let plain = self.plain[end as usize].wrapping_sub(self.plain[start as usize]);
        Ok(weighted.wrapping_sub((base as u32).wrapping_mul(plain)))
    }

    /// 在 `center_pair` 附近穷举 `±range` sample-pair 候选（步长 1）并与 AR 索引
    /// 比对；`center_pair` 是**帧450 起点**在缓冲区里的 pair 下标。
    ///
    /// - `range` ∈ `0..=2939`；越界返回 [`OffsetSearchError::InvalidRange`]；
    /// - 越出缓冲区边界的候选直接跳过（窗口读得不够长时只减少候选，不误报）；
    /// - `crc == 0` 的候选丢弃（静音帧无判别力，R96 §3.6）；
    /// - 候选按 offset 升序返回。
    pub fn scan_frame450(
        &self,
        center_pair: u64,
        range: i32,
        index: &ArFrame450Index,
        track_number: u8,
        audio_ordinal: u8,
    ) -> Result<Vec<Frame450Candidate>, OffsetSearchError> {
        if !(0..=AR_OFFSET_RANGE).contains(&range) {
            return Err(OffsetSearchError::InvalidRange { range });
        }
        if !index.has_frame450(audio_ordinal as usize) {
            return Ok(Vec::new());
        }
        let mut candidates = Vec::new();
        for offset in -range..=range {
            let start = center_pair as i64 + offset as i64;
            if start < 0 {
                continue;
            }
            let start = start as u64;
            if start + FRAME_450_WINDOW_PAIRS > self.pairs {
                continue;
            }
            let crc = self.frame450_crc_at(start)?;
            if crc == 0 {
                continue;
            }
            if let Some(matched) = index.matches(audio_ordinal as usize, crc) {
                candidates.push(Frame450Candidate {
                    offset,
                    crc,
                    track_number,
                    audio_ordinal,
                    records: matched.records,
                    max_confidence: matched.max_confidence,
                });
            }
        }
        Ok(candidates)
    }
}

/* ─── 单帧/单扇区加权 CRC（fre:ac / cyanrip 的滑窗原语）─────────────────── */

/// 对一个扇区的前 `2352` 字节做 AR v1 式加权和：权重 1..=588，u32 回绕。
///
/// 等价于 cyanrip `search_for_offset`（`cyanrip_main.c:526-537`）与 fre:ac
/// `drive.cpp:203-215` 的滑窗计算；等价于对该扇区调用
/// `cd::crc::ar_crc_450`（后者取整轨第 450 帧）。
pub fn sector_weighted_crc(sector: &[u8]) -> Result<u32, OffsetSearchError> {
    if sector.len() < BYTES_PER_FRAME {
        return Err(OffsetSearchError::PcmTooShort {
            bytes: sector.len(),
            minimum_bytes: BYTES_PER_FRAME,
        });
    }
    let mut sum = 0u32;
    for (index, chunk) in sector[..BYTES_PER_FRAME].chunks_exact(4).enumerate() {
        let value = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        sum = sum.wrapping_add(value.wrapping_mul(index as u32 + 1));
    }
    Ok(sum)
}

/// 从 PCM 的 `start_pair` 起算一个扇区的 frame450 CRC（朴素 O(588)，不建索引）。
pub fn frame450_crc_at(pcm: &[u8], start_pair: u64) -> Result<u32, OffsetSearchError> {
    if pcm.len() % 4 != 0 {
        return Err(OffsetSearchError::UnalignedPcm { bytes: pcm.len() });
    }
    let start_bytes = start_pair
        .checked_mul(4)
        .ok_or(OffsetSearchError::OutOfBounds {
            start_pair: start_pair as i64,
            pairs: (pcm.len() / 4) as u64,
        })?;
    let end_bytes = start_bytes
        .checked_add(BYTES_PER_FRAME as u64)
        .ok_or(OffsetSearchError::OutOfBounds {
            start_pair: start_pair as i64,
            pairs: (pcm.len() / 4) as u64,
        })?;
    if end_bytes > pcm.len() as u64 {
        return Err(OffsetSearchError::OutOfBounds {
            start_pair: start_pair as i64,
            pairs: (pcm.len() / 4) as u64,
        });
    }
    sector_weighted_crc(&pcm[start_bytes as usize..end_bytes as usize])
}

/// 直接核验「已按候选偏移对齐的整轨 PCM」的帧450 CRC。
///
/// 这是与既有 AR 模块的对接点（也用于第二张参考盘的确认）：`pcm` 必须是按该
/// 候选偏移重读/校正后的该音频轨 PCM（长度 ≥ 451 帧），内部调用
/// `crc::ar_crc_450` 并按 `audio_ordinal` 直接比对 `ArTrackChecksums`。
pub fn verify_frame450_aligned(
    database: &ArDatabase,
    audio_ordinal: usize,
    aligned_track_pcm: &[u8],
) -> Result<bool, OffsetSearchError> {
    let crc = ar_crc_450(aligned_track_pcm)?;
    if crc == 0 {
        return Ok(false);
    }
    // 直接按 `audio_ordinal` 查该轨的 AR 记录项。
    //
    // 旧实现把单元素 `[crc]` 交给 `match_frame450` 后取 `hits[audio_ordinal]`：
    // `match_frame450` 返回的 Vec 长度 = 传入 CRC 列表长度（恒为 1），所以只有
    // `audio_ordinal == 0` 时才可能为 true，其它轨一律误报 false。这里直接
    // 比对目标轨的 `frame450_crc`（`matches_frame450` 仍保证非 0 且相等）。
    Ok(database.records.iter().any(|record| {
        record
            .tracks
            .get(audio_ordinal)
            .is_some_and(|entry| entry.matches_frame450(crc))
    }))
}

/// 该搜索半径下最少需要的轨道帧数：`451 + ceil(range / 588)`。
///
/// 推导：`450*588 + range + 588 ≤ frames*588`。`range` 会先钳到
/// `0..=2939`（非法输入按 0 处理；调用方应先用
/// [`OffsetSearchError::InvalidRange`] 校验，此处只为 const 友好）。
pub fn min_track_frames(range: i32) -> u32 {
    let range = range.clamp(0, AR_OFFSET_RANGE) as u32;
    FRAME_450 + 1 + range.div_ceil(PAIRS_PER_FRAME)
}

/* ─── 整轨/窗口扫描入口 ──────────────────────────────────────────────────── */

/// 扫描一条**偏移 0 整轨 PCM** 的 frame450 候选（窗口 `±range`，中心为帧450）。
///
/// 这是 fre:ac/cyanrip 算法最省读盘量的形式：调用方只需读该轨（或该轨
/// `[450-range, 450+range]` 附近的 PCM）。要实现“只读 2R 扇区”，把窗口 PCM
/// 交给 [`scan_frame450_offsets_in_window`] 并给出中心 pair 下标即可。
///
/// **内存**：只对帧450 附近的本地窗口 `[450*588 - range, 451*588 + range]`
/// 建前缀和（≤ 6,466 pairs ≈ 25.8 KB），不再把整轨 PCM 交给
/// [`CrcPrefixSums`]——整轨可长达数分钟（> [`MAX_PREFIX_PAIRS`]），旧实现会
/// 因此直接报 [`OffsetSearchError::PrefixTooLarge`] 而让正常歌曲无法校准。
/// 由于窗口前缀差只依赖窗口内相对位置，切片后的 CRC 与整轨前缀和逐位相同。
pub fn scan_frame450_offsets_in_track(
    pcm: &[u8],
    track_number: u8,
    audio_ordinal: u8,
    range: i32,
    index: &ArFrame450Index,
) -> Result<Vec<Frame450Candidate>, OffsetSearchError> {
    if !(0..=AR_OFFSET_RANGE).contains(&range) {
        return Err(OffsetSearchError::InvalidRange { range });
    }
    if pcm.len() % 4 != 0 {
        return Err(OffsetSearchError::UnalignedPcm { bytes: pcm.len() });
    }
    let pairs = (pcm.len() / 4) as u64;
    let minimum_pairs = FRAME_450_START_PAIR + range as u64 + FRAME_450_WINDOW_PAIRS;
    if pairs < minimum_pairs {
        return Err(OffsetSearchError::TrackTooShort {
            track: track_number,
            frames: (pairs / PAIRS_PER_FRAME as u64) as u32,
            minimum_frames: min_track_frames(range),
        });
    }
    // 只切出 frame450 ± range 的本地窗口（边界已被上面的 `minimum_pairs` 保证）：
    // `win_start = 264600 - range`、`win_end = 265188 + range`。
    let win_start = FRAME_450_START_PAIR - range as u64;
    let win_end = FRAME_450_START_PAIR + FRAME_450_WINDOW_PAIRS + range as u64;
    let window = &pcm[win_start as usize * 4..win_end as usize * 4];
    let prefix = CrcPrefixSums::new(window)?;
    prefix.scan_frame450(
        FRAME_450_START_PAIR - win_start,
        range,
        index,
        track_number,
        audio_ordinal,
    )
}

/// 扫描一段**窗口 PCM**：`center_pair` = 帧450 起点在窗口里的 pair 下标。
///
/// 对应 cyanrip 的 `2*range` 帧窗口（`cyanrip_main.c:571-586`）：调用方把窗口
/// 起点放在 `track_start + 450 - range` 帧，则 `center_pair = range*588`。
pub fn scan_frame450_offsets_in_window(
    pcm: &[u8],
    center_pair: u64,
    track_number: u8,
    audio_ordinal: u8,
    range: i32,
    index: &ArFrame450Index,
) -> Result<Vec<Frame450Candidate>, OffsetSearchError> {
    let prefix = CrcPrefixSums::new(pcm)?;
    prefix.scan_frame450(center_pair, range, index, track_number, audio_ordinal)
}

/* ─── fre:ac 移植：track1 固定窗口穷举 + 候选交集 + 表 tie-break ─────────── */

/// fre:ac 将 `i / 4 - 5*588` 生成的候选偏移（`drive.cpp:203-214`）。
///
/// 起点 `i = 0` → `-2940`（比 AR 窗口 `-2939` 多 1），终点 `i = 10*2352 - 4`
/// → `+2939`；共 `5880` 个候选。AR 数据库不会收录窗口外的偏移，用
/// [`freac_scan_track1_ar_range`] 可裁到 `±2939`。
pub fn freac_candidate_offsets() -> Vec<i32> {
    (0..FREAC_SCAN_BYTES)
        .step_by(4)
        .map(|index| (index / 4) as i32 + FREAC_MIN_CANDIDATE_OFFSET)
        .collect()
}

/// fre:ac 参考盘 track1 固定窗口扫描（`drive.cpp:195-216`）。
///
/// 输入是从 **track1 第 445 帧起读到的 11 个扇区**（`11*2352 = 25872` 字节）的
/// 原始 PCM；对窗口内每个 4 B 位移（共 5880 个）取 1 个扇区算 frame450 CRC，
/// 与 AR 记录的 `Frame450CRC` 比对，命中则候选偏移 = `i/4 - 5*588`。
///
/// 与上游一致：返回的候选包含 `-2940` 边界值；调用方若按 AR 口径使用请再调
/// [`freac_scan_track1_ar_range`]。`crc == 0` 的候选按 R96 规则丢弃。
pub fn freac_scan_track1_window(
    pcm: &[u8],
    index: &ArFrame450Index,
    audio_ordinal: u8,
) -> Result<Vec<Frame450Candidate>, OffsetSearchError> {
    if pcm.len() % 4 != 0 {
        return Err(OffsetSearchError::UnalignedPcm { bytes: pcm.len() });
    }
    let minimum = FREAC_WINDOW_FRAMES * BYTES_PER_FRAME;
    if pcm.len() < minimum {
        return Err(OffsetSearchError::PcmTooShort {
            bytes: pcm.len(),
            minimum_bytes: minimum,
        });
    }
    if !index.has_frame450(audio_ordinal as usize) {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    for start in (0..FREAC_SCAN_BYTES).step_by(4) {
        let crc = sector_weighted_crc(&pcm[start..start + BYTES_PER_FRAME])?;
        if crc == 0 {
            continue;
        }
        let offset = (start / 4) as i32 + FREAC_MIN_CANDIDATE_OFFSET;
        if let Some(matched) = index.matches(audio_ordinal as usize, crc) {
            candidates.push(Frame450Candidate {
                offset,
                crc,
                track_number: 1,
                audio_ordinal,
                records: matched.records,
                max_confidence: matched.max_confidence,
            });
        }
    }
    Ok(candidates)
}

/// [`freac_scan_track1_window`] 的 AR 口径版本：裁掉 `-2940` 这个窗口外候选。
pub fn freac_scan_track1_ar_range(
    pcm: &[u8],
    index: &ArFrame450Index,
    audio_ordinal: u8,
) -> Result<Vec<Frame450Candidate>, OffsetSearchError> {
    let mut candidates = freac_scan_track1_window(pcm, index, audio_ordinal)?;
    candidates.retain(|candidate| (-AR_OFFSET_RANGE..=AR_OFFSET_RANGE).contains(&candidate.offset));
    Ok(candidates)
}

/// fre:ac 配置级别（`drive.cpp:64-93,296-321`）。
///
/// - `Automatic`：官方 DriveOffsets 表命中（未做参考盘检测）；
/// - `Verified`：参考盘检测成功（候选唯一）；
/// - `Manual`：用户手动输入且与表值不一致；
/// - `ManualOverride`：已验证/自动结果被用户手动改写；
/// - `Unconfigured`：未配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConfigurationLevel {
    /// 未配置。
    Unconfigured,
    /// 官方表命中（自动）。
    Automatic,
    /// 用户手动输入。
    Manual,
    /// 已验证结果被用户覆盖。
    ManualOverride,
    /// 参考盘检测验证。
    Verified,
}

impl ConfigurationLevel {
    /// 稳定字符串（DTO/log 用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Automatic => "automatic",
            Self::Manual => "manual",
            Self::ManualOverride => "manual_override",
            Self::Verified => "verified",
        }
    }

    /// 稳定数值（与 fre:ac 的枚举顺序一致，写配置时使用）。
    pub fn code(self) -> u8 {
        match self {
            Self::Unconfigured => 0,
            Self::Automatic => 1,
            Self::Manual => 2,
            Self::ManualOverride => 3,
            Self::Verified => 4,
        }
    }

    /// 是否“已验证”（只有 Verified 才允许声称检测通过）。
    pub fn is_verified(self) -> bool {
        self == Self::Verified
    }
}

/// 复算 fre:ac 的有效配置级别（`drive.cpp:64-93` 的逐行行为移植）。
///
/// 参数：
/// - `stored`：持久化的级别；
/// - `detected_offset`：参考盘检测出的偏移（无则 `None`，视作 fre:ac 的
///   `DriveOffset::Invalid`/未配置，比较时按 0 处理）；
/// - `table_offset`：官方表匹配偏移（无则 `None`，按 0 处理）；
/// - `ripper_offset_used` / `ripper_offset`：外部 ripper 配置是否/如何覆盖。
///
/// 返回“对外展示/写日志”的有效级别（不修改存储；调用方决定是否落盘）。
pub fn effective_configuration_level(
    stored: ConfigurationLevel,
    detected_offset: Option<i32>,
    table_offset: Option<i32>,
    ripper_offset_used: bool,
    ripper_offset: i32,
) -> ConfigurationLevel {
    let detected = detected_offset.unwrap_or(0);
    let table = table_offset.unwrap_or(0);
    match stored {
        ConfigurationLevel::Verified => {
            if (detected != 0 && !ripper_offset_used)
                || (ripper_offset_used && ripper_offset != detected)
            {
                ConfigurationLevel::ManualOverride
            } else {
                ConfigurationLevel::Verified
            }
        }
        ConfigurationLevel::Automatic => {
            if (table != 0 && !ripper_offset_used) || (ripper_offset_used && ripper_offset != table)
            {
                ConfigurationLevel::Manual
            } else {
                ConfigurationLevel::Automatic
            }
        }
        ConfigurationLevel::Unconfigured => {
            if ripper_offset_used {
                ConfigurationLevel::Manual
            } else {
                ConfigurationLevel::Unconfigured
            }
        }
        other => other,
    }
}

/// 单盘扫描提交后的下一步（fre:ac `drive.cpp:177-284` 的多盘循环语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreacSessionStep {
    /// 候选仍不唯一：换一张 AccurateRip 参考盘再求交集。
    NeedAnotherDisc {
        /// 当前候选（可能为空 = 交集为空，上游下一轮会从头累积）。
        candidates: Vec<i32>,
        /// 已提交的盘数。
        disc_count: u32,
    },
    /// 候选唯一：检测成功（fre:ac 置 `ConfigurationLevelVerified`）。
    Verified {
        /// 唯一偏移。
        offset: i32,
        /// 已提交的盘数（`1` = 第一张盘即唯一/表值命中）。
        disc_count: u32,
        /// 官方表 tie-break 是否直接采纳（`true` = 表值命中，未做多盘交集）。
        via_table: bool,
    },
    /// 该盘没有任何候选命中。
    NoCandidate {
        /// 已提交的盘数。
        disc_count: u32,
    },
}

/// fre:ac 式多盘候选交集会话（`drive.cpp:222-284`）。
///
/// 规则（与上游一致）：
/// - 第一张盘：逐个候选累加；若某候选等于官方表值，**立即**收敛为该值
///   （`drive.cpp:228-239` 的 tie-break 短路）；
/// - 后续盘：与已累计候选求交集；若交集为空，上游下一轮会重新从“无候选”
///   开始（本实现如实保留：下一次 [`Self::submit_disc`] 会重新累积）；
/// - 只剩 1 个候选 → [`FreacSessionStep::Verified`]。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreacSession {
    candidates: Vec<i32>,
    disc_count: u32,
}

impl FreacSession {
    /// 新建会话。
    pub fn new() -> Self {
        Self::default()
    }

    /// 已提交的盘数。
    pub fn disc_count(&self) -> u32 {
        self.disc_count
    }

    /// 当前候选（升序去重）。
    pub fn candidates(&self) -> &[i32] {
        &self.candidates
    }

    /// 提交一张盘的候选偏移与本盘对应的官方表值，返回下一步。
    pub fn submit_disc(
        &mut self,
        candidates: &[i32],
        table_offset: Option<i32>,
    ) -> FreacSessionStep {
        self.disc_count = self.disc_count.saturating_add(1);
        if self.candidates.is_empty() {
            // 第一张盘（或交集被清空后的重新累积）：逐候选加入，表值命中即收敛。
            let mut accepted = false;
            for offset in candidates {
                if Some(*offset) == table_offset {
                    self.candidates = vec![*offset];
                    accepted = true;
                    break;
                }
                if !self.candidates.contains(offset) {
                    self.candidates.push(*offset);
                }
            }
            if accepted {
                self.candidates.sort_unstable();
                return FreacSessionStep::Verified {
                    offset: self.candidates[0],
                    disc_count: self.disc_count,
                    via_table: true,
                };
            }
        } else {
            self.candidates
                .retain(|candidate| candidates.contains(candidate));
        }
        self.candidates.sort_unstable();
        if self.candidates.len() == 1 {
            FreacSessionStep::Verified {
                offset: self.candidates[0],
                disc_count: self.disc_count,
                via_table: false,
            }
        } else if self.candidates.is_empty() {
            FreacSessionStep::NoCandidate {
                disc_count: self.disc_count,
            }
        } else {
            FreacSessionStep::NeedAnotherDisc {
                candidates: self.candidates.clone(),
                disc_count: self.disc_count,
            }
        }
    }
}

/* ─── whipper 移植：单轨先试 + 其余轨确认 + 末轨排除 + 大偏移警告 ───────── */

/// whipper `offset find` 的判定计划（`offset.py:92-95,144-178`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhipperPlan {
    /// 音频轨总数。
    pub track_count: usize,
    /// 先试的轨道（恒为 1）。
    pub trial_track: u8,
    /// 确认轨（2..=N-1，**排除末轨**；末轨可能因 overread/lead-out 边界不可靠）。
    pub confirmation_tracks: Vec<u8>,
    /// 成功需要的命中轨数（= N-1，含 trial 轨）。
    pub expected_matches: usize,
}

/// 生成 whipper 判定计划；少于 3 条音轨直接失败（上游要求）。
pub fn whipper_plan(track_count: usize) -> Result<WhipperPlan, OffsetFailure> {
    if track_count < WHIPPER_MIN_TRACKS {
        return Err(OffsetFailure::NotEnoughTracks {
            found: track_count,
            minimum: WHIPPER_MIN_TRACKS,
        });
    }
    let confirmation_tracks: Vec<u8> = (2..track_count).map(|track| track as u8).collect();
    Ok(WhipperPlan {
        track_count,
        trial_track: 1,
        expected_matches: track_count - 1,
        confirmation_tracks,
    })
}

/// whipper 判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhipperVerdict {
    /// 除末轨外全部命中：偏移确认成功。
    Confirmed,
    /// 命中不足：记录当前命中数，继续尝试下一个偏移（不因单轨命中就接受）。
    Partial {
        /// 已命中轨数（含 trial 轨）。
        matched: usize,
        /// 成功需要的命中轨数。
        expected: usize,
    },
}

/// 按 whipper 规则判定：`matched_tracks` 为本次候选偏移下命中的 TOC 轨道号集合。
///
/// 成功条件：trial 轨（1）与**全部**确认轨（2..=N-1）都命中；末轨 N 不参与。
pub fn whipper_evaluate(plan: &WhipperPlan, matched_tracks: &BTreeSet<u8>) -> WhipperVerdict {
    let mut matched = 0usize;
    if matched_tracks.contains(&plan.trial_track) {
        matched += 1;
    }
    for track in &plan.confirmation_tracks {
        if matched_tracks.contains(track) {
            matched += 1;
        }
    }
    if matched >= plan.expected_matches {
        WhipperVerdict::Confirmed
    } else {
        WhipperVerdict::Partial {
            matched,
            expected: plan.expected_matches,
        }
    }
}

/// whipper 的“只命中部分轨”日志文案（`offset.py:172-174` 语义）。
pub fn whipper_partial_message(matched: usize, track_count: usize) -> String {
    format!("only {matched} of {track_count} tracks matched, continuing...")
}

/// whipper 失败文案（`offset.py:176-178`）。
pub const WHIPPER_NO_MATCH_MESSAGE: &str =
    "no matching offset found. Consider trying again with a different disc";

/// 大读偏移（绝对值 > 587 samples）提示（R111 已修正为准确表述）。
///
/// 历史：whipper `cdparanoia.py:286-296` 对 `--sample-offset > 587` 告警，对应
/// libcdio-paranoia #14。但该缺陷**只影响 cd-paranoia 命令行**的 span/TOC 校验，
/// 本产品用 cyanrip 子进程（`-s` 是应用层读窗口，不走 libcdio sample-offset 路径），
/// **不受该缺陷影响**。因此本提示只说明 cyanrip 的实际行为，且方向必须与偏移
/// 代数一致（`A[k] = R[k + d]`）：
///
/// - `offset > 0`：读取源位置更靠后的样本 → 末轨末尾读进 lead-out（盘尾），
///   未启用 `-O` 时静音补在 **末轨末尾**；
/// - `offset < 0`：读取源位置更靠前的样本 → 首轨开头读进 lead-in（盘首），
///   未启用 `-O` 时静音补在 **首轨开头**。
///
/// 除盘首/盘尾边缘外相邻轨内容逐字节正确；AR v1/v2 与 frame450 不受影响。
/// 返回 `None` 表示无需警告。
pub fn paranoia_offset_warning(offset: i32) -> Option<String> {
    if offset.abs() <= WHIPPER_OFFSET_PARANOIA_THRESHOLD {
        return None;
    }
    let pairs = offset.unsigned_abs();
    let millis = f64::from(pairs) / 44.1;
    // 正偏移缺盘尾（lead-out）样本；负偏移缺盘首（lead-in）样本。
    let (edge, direction) = if offset > 0 {
        ("末轨末尾", "lead-out（盘尾）")
    } else {
        ("首轨开头", "lead-in（盘首）")
    };
    Some(format!(
        "读偏移 {offset:+} 超过 {WHIPPER_OFFSET_PARANOIA_THRESHOLD} samples：按当前抓轨后端的行为，\
         大偏移时相邻轨内容仍逐字节正确，仅{edge}最多 {pairs} samples（约 {millis:.1} ms）\
         在未启用 {direction} 方向 overread（`-O`）时可能为静音；AR v1/v2 与 frame450 不受影响，\
         请勿仅凭该偏移把 AR/CTDB 校验不一致归因于读偏移"
    ))
}

/* ─── cyanrip 移植：range 倍增 + confidence + 失败分类 ──────────────────── */

/// cyanrip `-f` 的 range 倍增序列（帧）：`6, 12, 24, …, 3072`。
///
/// 来源：`cyanrip_main.c:1685` 初始 6、`:639-641` 失败后 `search_for_drive_offset(ctx, 2*range)`；
/// 上限取 3072 以保证 `3072*588 ≥ 2939`（覆盖 AR 检测窗口）。
pub fn cyanrip_range_schedule() -> Vec<u32> {
    let mut schedule = Vec::new();
    let mut range = CYANRIP_INITIAL_RANGE_FRAMES;
    while range <= CYANRIP_MAX_RANGE_FRAMES {
        schedule.push(range);
        range = range.saturating_mul(2);
    }
    schedule
}

/// 单次 range 扫描的单侧 sample-pair 半径（钳到 AR 窗口 `±2939`）。
pub fn cyanrip_scan_range_pairs(range_frames: u32) -> i32 {
    let pairs = range_frames.saturating_mul(PAIRS_PER_FRAME) as i64;
    pairs.min(AR_OFFSET_RANGE as i64) as i32
}

/// 一条轨能否参与 cyanrip 式扫描（`cyanrip_main.c:563-569` 的两条 continue）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CyanripTrackReadiness {
    /// 可用：有 AR 记录且轨长 ≥ `450 + range` 帧。
    Usable,
    /// 该轨在 AR 数据库没有记录（上游 `ar_db_status != FOUND`）。
    NoArEntry,
    /// 该轨太短（上游 `(end - start) < (450 + range)`）。
    TooShort {
        /// 实际帧数。
        frames: u32,
        /// 该 range 下最少需要的帧数（`450 + range` 帧；与 frame450 检测最小
        /// [`min_track_frames`] 的差 1 帧是上游 `end-start` 与长度口径差异，
        /// 这里保留上游口径）。
        needed: u32,
    },
}

/// 判断单轨是否可用（`has_frame450` = 该轨在 AR 记录中存在非 0 frame450）。
pub fn cyanrip_track_readiness(
    frames: u32,
    range_frames: u32,
    has_frame450: bool,
) -> CyanripTrackReadiness {
    if !has_frame450 {
        return CyanripTrackReadiness::NoArEntry;
    }
    let needed = FRAME_450.saturating_add(range_frames);
    if frames < needed {
        return CyanripTrackReadiness::TooShort { frames, needed };
    }
    CyanripTrackReadiness::Usable
}

/// cyanrip 式单次观测结果（`cyanrip_main.c:602-620`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CyanripObservation {
    /// 该轨没有命中（`offset_found` 不变）。
    NothingFound,
    /// 第一次找到偏移：confidence = 1。
    FirstFound {
        /// 偏移。
        offset: i32,
    },
    /// 与已有偏移一致：confidence += 1。
    Confirmed {
        /// 偏移。
        offset: i32,
        /// 累加后的 confidence。
        confidence: u8,
    },
    /// 与已有偏移不同：丢弃旧值、以新值重新开始（上游 “scrapping old offset”）。
    Replaced {
        /// 旧偏移。
        previous: i32,
        /// 新偏移（confidence = 1）。
        offset: i32,
    },
}

/// cyanrip 式跨轨 offset 探测状态机（`cyanrip_main.c:594-641`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CyanripProbe {
    offset: Option<i32>,
    confidence: u8,
}

impl CyanripProbe {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前偏移（尚未命中为 `None`）。
    pub fn offset(&self) -> Option<i32> {
        self.offset
    }

    /// 当前 confidence（同意当前偏移的轨数；0 = 未命中）。
    pub fn confidence(&self) -> u8 {
        self.confidence
    }

    /// 观测一条轨的扫描结果（`offset` 为 `None` = 该轨无命中/不可用）。
    pub fn observe(&mut self, offset: Option<i32>) -> CyanripObservation {
        match (self.offset, offset) {
            (_, None) => CyanripObservation::NothingFound,
            (None, Some(found)) => {
                self.offset = Some(found);
                self.confidence = 1;
                CyanripObservation::FirstFound { offset: found }
            }
            (Some(current), Some(found)) if current == found => {
                self.confidence = self.confidence.saturating_add(1);
                CyanripObservation::Confirmed {
                    offset: found,
                    confidence: self.confidence,
                }
            }
            (Some(previous), Some(found)) => {
                self.offset = Some(found);
                self.confidence = 1;
                CyanripObservation::Replaced {
                    previous,
                    offset: found,
                }
            }
        }
    }

    /// 最终结论（未命中返回 `None`）。
    pub fn finish(&self) -> Option<CyanripOffset> {
        self.offset.map(|offset| CyanripOffset {
            offset,
            confidence: self.confidence,
        })
    }

    /// 是否达到“建议采用”的最低 confidence（[`CYANRIP_RECOMMENDED_CONFIDENCE`]）。
    pub fn meets_recommended_confidence(&self) -> bool {
        self.offset.is_some() && self.confidence >= CYANRIP_RECOMMENDED_CONFIDENCE
    }

    /// 清空状态（换盘/重试）。
    pub fn reset(&mut self) {
        self.offset = None;
        self.confidence = 0;
    }
}

/// cyanrip 最终结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CyanripOffset {
    /// 偏移（sample-pair）。
    pub offset: i32,
    /// confidence（同意该偏移的轨数）。
    pub confidence: u8,
}

/// cyanrip 失败分类（`cyanrip_main.c:624-637` 的三种文案）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CyanripFailure {
    /// `No track had AccuRip entry, cannot find offset!`
    NoArEntry,
    /// `No track was long enough, unable to find drive offset!`
    NoTrackLongEnough,
    /// `Was not able to find drive offset with a radius of R frames, trying again with a larger radius...`
    RangeExhausted {
        /// 已用完的 range（帧）。
        range: u32,
    },
}

impl CyanripFailure {
    /// 上游文案（日志/诊断可原样对照）。
    pub fn message(&self) -> String {
        match self {
            Self::NoArEntry => "No track had AccuRip entry, cannot find offset!".to_string(),
            Self::NoTrackLongEnough => {
                "No track was long enough, unable to find drive offset!".to_string()
            }
            Self::RangeExhausted { range } => format!(
                "Was not able to find drive offset with a radius of {range} frames, \
                 trying again with a larger radius..."
            ),
        }
    }
}

/// 按 cyanrip 规则分类一次 range 扫描失败（`cyanrip_main.c:624-637`）。
///
/// 返回 `None` 表示“有轨可用但本 range 无命中，应倍增 range 重试”。
pub fn cyanrip_classify_failure(
    range_frames: u32,
    had_ar_entry: bool,
    any_track_long_enough: bool,
) -> Option<CyanripFailure> {
    if !had_ar_entry {
        return Some(CyanripFailure::NoArEntry);
    }
    if !any_track_long_enough {
        return Some(CyanripFailure::NoTrackLongEnough);
    }
    let _ = range_frames;
    None
}

/// cyanrip “找到偏移”日志（`cyanrip_main.c:606-611`）。
pub fn cyanrip_found_message(offset: i32, track: u8, is_last: bool) -> String {
    format!(
        "Offset of {}{} found in track {track}{}",
        if offset >= 0 { '+' } else { '-' },
        offset.abs(),
        if is_last {
            ""
        } else {
            ", trying to confirm with another track"
        }
    )
}

/// cyanrip “确认偏移”日志（`cyanrip_main.c:614-618`）。
pub fn cyanrip_confirmed_message(offset: i32, confidence: u8, track: u8, is_last: bool) -> String {
    format!(
        "Offset of {}{} confirmed (confidence: {confidence}) in track {track}{}",
        if offset >= 0 { '+' } else { '-' },
        offset.abs(),
        if is_last {
            ""
        } else {
            ", trying to confirm with another track"
        }
    )
}

/// cyanrip “丢弃旧偏移”日志（`cyanrip_main.c:620-625`）。
pub fn cyanrip_replaced_message(offset: i32, track: u8, previous: i32, is_last: bool) -> String {
    format!(
        "New offset of {}{} found at track {track}, scrapping old offset of {}{}{}",
        if offset >= 0 { '+' } else { '-' },
        offset.abs(),
        if previous >= 0 { '+' } else { '-' },
        previous.abs(),
        if is_last {
            ""
        } else {
            ", trying to confirm with another track"
        }
    )
}

/// cyanrip 最终日志（`cyanrip_main.c:639-641`）。
pub fn cyanrip_final_message(offset: i32, confidence: u8) -> String {
    format!(
        "Drive offset of {}{} found (confidence: {confidence})!",
        if offset >= 0 { '+' } else { '-' },
        offset.abs()
    )
}

/* ─── 候选聚合（多轨交集 / 并集）─────────────────────────────────────────── */

#[derive(Debug, Default)]
struct OffsetAggregate {
    evidence: Vec<Frame450Evidence>,
    tracks: BTreeSet<u8>,
    max_confidence: u8,
}

fn collect_candidates(scans: &[TrackScan], require_all_tracks: bool) -> Vec<OffsetCandidate> {
    let tracks_total = scans.len() as u8;
    let mut aggregated: BTreeMap<i32, OffsetAggregate> = BTreeMap::new();
    for scan in scans {
        for candidate in &scan.candidates {
            let aggregate = aggregated.entry(candidate.offset).or_default();
            if aggregate.tracks.contains(&scan.track_number) {
                continue;
            }
            aggregate.tracks.insert(scan.track_number);
            aggregate.max_confidence = aggregate.max_confidence.max(candidate.max_confidence);
            aggregate
                .evidence
                .push(Frame450Evidence::from_candidate(candidate));
        }
    }
    let mut candidates: Vec<OffsetCandidate> = aggregated
        .into_iter()
        .filter(|(_, aggregate)| !require_all_tracks || aggregate.tracks.len() == scans.len())
        .map(|(offset, mut aggregate)| {
            aggregate
                .evidence
                .sort_by(|left, right| left.track_number.cmp(&right.track_number));
            OffsetCandidate {
                offset,
                max_confidence: aggregate.max_confidence,
                tracks_confirmed: aggregate.tracks.len() as u8,
                tracks_total,
                evidence: aggregate.evidence,
            }
        })
        .collect();
    candidates.sort_by(|left, right| {
        right
            .tracks_confirmed
            .cmp(&left.tracks_confirmed)
            .then(right.max_confidence.cmp(&left.max_confidence))
            .then(left.offset.abs().cmp(&right.offset.abs()))
            .then(left.offset.cmp(&right.offset))
    });
    candidates
}

/// 按偏移聚合多条轨的扫描结果（cyanrip/R94 口径：命中轨多者优先，不要求全轨）。
pub fn aggregate_track_scans(scans: &[TrackScan]) -> Vec<OffsetCandidate> {
    collect_candidates(scans, false)
}

/// 求多条轨扫描结果的严格交集（whipper 口径：只有全部参与轨都命中的偏移才保留）。
pub fn intersect_track_scans(scans: &[TrackScan]) -> Vec<OffsetCandidate> {
    collect_candidates(scans, true)
}

/// R94 适配入口：输入 `(TOC 轨道号, 音频轨序号, 偏移 0 整轨 PCM)`，输出按
/// 「命中轨数 / confidence / |offset|」排序的候选（并集；严格确认请再调
/// [`intersect_track_scans`]）。
///
/// 跳过 AR 数据库里没有 frame450 数据的轨（不参与判定，也不会误报失败）。
/// 一次多轨扫描的汇总（R94 校准适配用）。
///
/// - [`Self::candidates`]：按偏移聚合的**并集**（含只在部分轨命中的弱候选）；
/// - [`Self::intersection`]：**严格多轨交集**（所有参与扫描的轨都命中的偏移，
///   即 whipper 的“其余轨确认”口径）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OffsetScanSummary {
    /// 并集候选（按命中轨数/confidence/|offset| 排序）。
    pub candidates: Vec<OffsetCandidate>,
    /// 严格交集候选（按同样规则排序）。
    pub intersection: Vec<OffsetCandidate>,
}

/// [`scan_offset0_tracks`] 的详细版：一次扫描同时返回并集与严格交集。
///
/// R94 `cd::calibrate` 用本入口替换原先的朴素 `frame450_window_crc` +
/// `scan_candidate_offsets`：窗口枚举走 fre:ac/CUETools/cyanrip 移植的
/// O(1) 前缀和扫描，聚合用 [`aggregate_track_scans`] /
/// [`intersect_track_scans`]（与 [`scan_offset0_tracks`] 同一路径）。
///
/// 跳过 AR 数据库里没有 frame450 数据的轨（不参与判定，也不会误报失败）；
/// 任一参与轨长度不足时报 [`OffsetSearchError::TrackTooShort`]（调用方可逐轨降级）。
pub fn scan_offset0_tracks_detailed(
    inputs: &[(u8, u8, &[u8])],
    database: &ArDatabase,
    range: i32,
) -> Result<OffsetScanSummary, OffsetSearchError> {
    let index = ArFrame450Index::from_database(database);
    let mut scans = Vec::new();
    for (track_number, audio_ordinal, pcm) in inputs {
        if !index.has_frame450(*audio_ordinal as usize) {
            continue;
        }
        let candidates =
            scan_frame450_offsets_in_track(pcm, *track_number, *audio_ordinal, range, &index)?;
        scans.push(TrackScan::new(*track_number, *audio_ordinal, candidates));
    }
    Ok(OffsetScanSummary {
        candidates: aggregate_track_scans(&scans),
        intersection: intersect_track_scans(&scans),
    })
}

/// 输入 `(TOC 轨道号, 音频轨序号, 偏移 0 整轨 PCM)`，返回按「命中轨数 /
/// confidence / |offset|」排序的并集候选（等价于
/// [`scan_offset0_tracks_detailed`] 的 `candidates`）。
pub fn scan_offset0_tracks(
    inputs: &[(u8, u8, &[u8])],
    database: &ArDatabase,
    range: i32,
) -> Result<Vec<OffsetCandidate>, OffsetSearchError> {
    Ok(scan_offset0_tracks_detailed(inputs, database, range)?.candidates)
}

/// 检查参与判定的轨道可得性并给出明确失败原因（cyanrip/fre:ac 失败分类汇总）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackAvailability {
    /// 轨道帧数。
    pub frames: u32,
    /// 该轨在 AR 数据库是否有非 0 frame450 数据。
    pub has_frame450: bool,
}

/// 按可用性分类失败：无音频轨 / 无 frame450 数据 / 所有轨太短 / 可用。
pub fn classify_track_availability(
    tracks: &[TrackAvailability],
    range: i32,
) -> Result<(), OffsetFailure> {
    if tracks.is_empty() {
        return Err(OffsetFailure::NoAudioTracks);
    }
    if !tracks.iter().any(|track| track.has_frame450) {
        return Err(OffsetFailure::NoFrame450Data);
    }
    let minimum_frames = min_track_frames(range);
    let usable = tracks
        .iter()
        .filter(|track| track.has_frame450)
        .any(|track| track.frames >= minimum_frames);
    if usable {
        return Ok(());
    }
    let longest_frames = tracks.iter().map(|track| track.frames).max().unwrap_or(0);
    Err(OffsetFailure::TrackTooShort {
        minimum_frames,
        longest_frames,
    })
}

/* ─── DriveOffsets 表 tie-break ─────────────────────────────────────────── */

/// 唯一化判定的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateSource {
    /// 只有一个候选。
    Single,
    /// 多候选，但官方 DriveOffsets 表值命中其中之一（fre:ac tie-break）。
    DriveOffsetTable,
}

/// 候选唯一化决定（绝不猜测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateDecision {
    /// 已唯一：`source` 说明是单候选还是表 tie-break。
    Unique {
        /// 偏移。
        offset: i32,
        /// 唯一化来源。
        source: CandidateSource,
    },
    /// 仍多候选：需要第二张参考盘/用户手动选择。
    Ambiguous {
        /// 候选（升序）。
        candidates: Vec<i32>,
        /// 官方表可能匹配的偏移（若有，供 UI 提示；不作为自动结论）。
        table_hint: Option<i32>,
    },
    /// 没有候选。
    Empty,
}

/// 用官方表匹配值对候选做 tie-break（fre:ac `drive.cpp:228-239` 语义）。
pub fn decide_candidates_with_hint(
    candidates: &[i32],
    table_hint: Option<i32>,
) -> CandidateDecision {
    let mut unique: Vec<i32> = candidates.to_vec();
    unique.sort_unstable();
    unique.dedup();
    match unique.len() {
        0 => CandidateDecision::Empty,
        1 => CandidateDecision::Unique {
            offset: unique[0],
            source: CandidateSource::Single,
        },
        _ => match table_hint {
            Some(hint) if unique.contains(&hint) => CandidateDecision::Unique {
                offset: hint,
                source: CandidateSource::DriveOffsetTable,
            },
            hint => CandidateDecision::Ambiguous {
                candidates: unique,
                table_hint: hint,
            },
        },
    }
}

/// 用 `DriveOffsetTable` 匹配 `vendor/product` 后做 tie-break。
pub fn decide_candidates(
    candidates: &[i32],
    table: Option<&DriveOffsetTable>,
    vendor: &str,
    product: &str,
) -> CandidateDecision {
    let hint = table
        .and_then(|table| table.match_drive(vendor, product))
        .map(|matched| matched.offset);
    decide_candidates_with_hint(candidates, hint)
}

/// 官方表匹配值（tie-break 提示；未命中返回 `None`）。
pub fn table_hint(table: &DriveOffsetTable, vendor: &str, product: &str) -> Option<MatchedOffset> {
    table.match_drive(vendor, product)
}

/* ─── 统一结局 ───────────────────────────────────────────────────────────── */

/// 统一偏移搜索结局（UI/日志层直接消费；**不自动应用**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetSearchOutcome {
    /// 唯一候选且整轨 v1/v2 AR 复核通过（`Verified` 的充分条件）。
    Verified {
        /// 偏移。
        offset: i32,
        /// fre:ac 配置级别（通常 `Verified`）。
        level: ConfigurationLevel,
        /// confidence。
        confidence: u8,
        /// 确认轨数。
        tracks_confirmed: u8,
        /// 参与轨数。
        tracks_total: u8,
        /// 证据。
        evidence: Vec<Frame450Evidence>,
        /// 非致命告警（例如 `|offset|>587`）。
        warnings: Vec<String>,
    },
    /// 唯一候选但未做/未通过整轨 AR 复核：只能作为“建议”，**不得声称已验证**。
    Suggested {
        /// 偏移。
        offset: i32,
        /// fre:ac 配置级别。
        level: ConfigurationLevel,
        /// confidence。
        confidence: u8,
        /// 确认轨数。
        tracks_confirmed: u8,
        /// 参与轨数。
        tracks_total: u8,
        /// 证据。
        evidence: Vec<Frame450Evidence>,
        /// 非致命告警。
        warnings: Vec<String>,
    },
    /// 多候选：列出并明确“不自动应用”。
    Ambiguous {
        /// 候选偏移（升序）。
        candidates: Vec<i32>,
        /// 详细候选（含置信度/证据）。
        detail: Vec<OffsetCandidate>,
    },
    /// 失败（带明确原因）。
    NoMatch(OffsetFailure),
}

impl OffsetSearchOutcome {
    /// 稳定状态字符串（DTO/日志）。
    pub fn status_str(&self) -> &'static str {
        match self {
            Self::Verified { .. } => "verified",
            Self::Suggested { .. } => "suggested",
            Self::Ambiguous { .. } => "ambiguous",
            Self::NoMatch(failure) => failure.label(),
        }
    }

    /// 建议偏移（唯一候选/已验证）。
    pub fn offset(&self) -> Option<i32> {
        match self {
            Self::Verified { offset, .. } | Self::Suggested { offset, .. } => Some(*offset),
            _ => None,
        }
    }

    /// 是否允许自动应用：**永远 false**（本模块不自动应用；命令层需用户确认）。
    pub fn is_auto_applicable(&self) -> bool {
        false
    }

    /// 一行摘要（中文）。
    pub fn summary_line(&self) -> String {
        match self {
            Self::Verified {
                offset,
                confidence,
                tracks_confirmed,
                tracks_total,
                warnings,
                ..
            } => {
                let warning = if warnings.is_empty() {
                    String::new()
                } else {
                    format!("；警告：{}", warnings.join("；"))
                };
                format!(
                    "偏移已校准并复核：{offset:+}（confidence {confidence}，\
                     {tracks_confirmed}/{tracks_total} 轨；AR 命中）{warning}"
                )
            }
            Self::Suggested {
                offset,
                confidence,
                tracks_confirmed,
                tracks_total,
                warnings,
                ..
            } => {
                let warning = if warnings.is_empty() {
                    String::new()
                } else {
                    format!("；警告：{}", warnings.join("；"))
                };
                format!(
                    "建议读偏移 {offset:+}（confidence {confidence}，\
                     {tracks_confirmed}/{tracks_total} 轨；未通过整轨 AR 复核，需用户确认）{warning}"
                )
            }
            Self::Ambiguous { candidates, .. } => format!(
                "命中 {} 个候选偏移（{}）：未自动应用，请换第二张参考盘/手动确认",
                candidates.len(),
                candidates
                    .iter()
                    .map(|offset| offset_text(*offset))
                    .collect::<Vec<_>>()
                    .join(" / ")
            ),
            Self::NoMatch(failure) => format!("偏移检测失败：{}", failure.message()),
        }
    }
}

/// 由候选（已排序）+ fre:ac 配置级别 + 整轨 AR 复核结果生成统一结局。
///
/// 规则（R96 §3.4 的“绝不自动应用/不伪造”硬约束）：
/// - 唯一候选 + `full_track_verified == true` → `Verified`；
/// - 唯一候选 + 未复核 → `Suggested`（即便 fre:ac 级别是 `Verified`，也不冒充
///   “AR 命中”）；
/// - 多候选：官方表 hint 命中则收敛为该唯一值（fre:ac tie-break），否则
///   `Ambiguous`；
/// - 空候选 → `NoMatch(NoMatchInRange { range })`；
/// - 唯一候选绝对偏移 > 587 → 自动附 R111 修正后的盘缘静音提示（正偏移
///   `末轨末尾` / lead-out，负偏移 `首轨开头` / lead-in）。
pub fn outcome_from_candidates(
    candidates: &[OffsetCandidate],
    level: ConfigurationLevel,
    table_hint: Option<i32>,
    full_track_verified: bool,
    range: i32,
) -> OffsetSearchOutcome {
    if candidates.is_empty() {
        return OffsetSearchOutcome::NoMatch(OffsetFailure::NoMatchInRange { range });
    }
    let candidates_detail = candidates.to_vec();
    let offsets: Vec<i32> = candidates
        .iter()
        .map(|candidate| candidate.offset)
        .collect();
    let decision = decide_candidates_with_hint(&offsets, table_hint);
    match decision {
        CandidateDecision::Unique { offset, .. } => {
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.offset == offset)
                .cloned()
                .unwrap_or_else(|| OffsetCandidate {
                    offset,
                    max_confidence: 0,
                    tracks_confirmed: 1,
                    tracks_total: 1,
                    evidence: Vec::new(),
                });
            let mut warnings = Vec::new();
            if let Some(warning) = paranoia_offset_warning(candidate.offset) {
                warnings.push(warning);
            }
            if full_track_verified {
                OffsetSearchOutcome::Verified {
                    offset: candidate.offset,
                    level,
                    confidence: candidate.max_confidence,
                    tracks_confirmed: candidate.tracks_confirmed,
                    tracks_total: candidate.tracks_total,
                    evidence: candidate.evidence,
                    warnings,
                }
            } else {
                OffsetSearchOutcome::Suggested {
                    offset: candidate.offset,
                    level,
                    confidence: candidate.max_confidence,
                    tracks_confirmed: candidate.tracks_confirmed,
                    tracks_total: candidate.tracks_total,
                    evidence: candidate.evidence,
                    warnings,
                }
            }
        }
        CandidateDecision::Ambiguous { candidates, .. } => OffsetSearchOutcome::Ambiguous {
            detail: candidates_detail,
            candidates,
        },
        CandidateDecision::Empty => {
            OffsetSearchOutcome::NoMatch(OffsetFailure::NoMatchInRange { range })
        }
    }
}

/* ─── CUETools：整盘 “Offsetted by N” 报告 ──────────────────────────────── */

/// 整盘音频镜像里一条音频轨的跨度（sample-pair，相对 PCM 缓冲区起点）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackSpan {
    /// TOC 轨道号（报告用）。
    pub track_number: u8,
    /// 音频轨序号（0 基，对应 AR record 的 tracks[] 下标）。
    pub audio_ordinal: u8,
    /// 该轨在 PCM 缓冲区中的起始 pair 下标。
    pub start_pair: u64,
    /// 该轨帧数（`pairs = frames * 588`）。
    pub pairs: u64,
    /// 是否 TOC 中第一条音频轨（整轨 CRC 首端跳 5 扇区）。
    pub first_audio: bool,
    /// 是否 TOC 中最后一条音频轨（整轨 CRC 末端跳 5 扇区）。
    pub last_audio: bool,
}

impl TrackSpan {
    /// 该轨 frame450 起点在缓冲区里的 pair 下标。
    pub fn frame_450_pair(&self) -> u64 {
        self.start_pair + FRAME_450_START_PAIR
    }
}

/// 整盘偏移 0 的 AR 状态（CUETools 非 verbose “Accurately ripped” 语义的子集）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZeroOffsetStatus {
    /// 整轨 v1 命中任一记录的轨数。
    pub matched_tracks: u32,
    /// 整轨 v2 命中任一记录的轨数。
    pub v2_matched_tracks: u32,
    /// 是否全部音频轨 v1 或 v2 命中（`all_matched` 不要求 offset 非 0）。
    pub all_matched: bool,
}

/// 一条 “Offsetted by N” 命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsettedMatch {
    /// 偏移（sample-pair）。
    pub offset: i32,
    /// 整轨 CRC 命中的轨数。
    pub matched_tracks: u32,
    /// frame450 CRC 命中的轨数（部分命中报告用）。
    pub partial_tracks: u32,
    /// 命中记录中的最大 confidence。
    pub max_confidence: u8,
}

/// 整盘 “Offsetted by N” 报告（CUETools `AccurateRip.cs:1036-1134`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OffsettedReport {
    /// 音频轨数。
    pub audio_tracks: u32,
    /// 搜索半径（sample-pair；上限 2939）。
    pub searched_range: i32,
    /// 整盘全部轨都命中整轨 CRC 的偏移（不含 0）。
    pub offsetted: Vec<OffsettedMatch>,
    /// 部分命中（整轨 CRC 或 frame450 命中，但不是全部轨；CUETools 的第二段报告）。
    pub partial: Vec<OffsettedMatch>,
    /// 是否因超过 [`MAX_REPORTED_OFFSETS`] 而截断（上游 “More than 16 offsets match!”）。
    pub truncated: bool,
    /// 偏移 0 的 AR 状态。
    pub zero_offset: ZeroOffsetStatus,
}

impl OffsettedReport {
    /// 按 CUETools verbose 语义渲染 “Offsetted by N:” 行（含 16 条上限文案）。
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for matched in &self.offsetted {
            lines.push(format!("Offsetted by {}:", matched.offset));
        }
        for matched in &self.partial {
            lines.push(format!("Offsetted by {}:", matched.offset));
        }
        if self.truncated {
            lines.push("More than 16 offsets match!".to_string());
        }
        lines
    }

    /// 一行摘要。
    pub fn summary_line(&self) -> String {
        if self.truncated {
            return format!(
                "AccurateRip: {} 条轨；命中超过 {} 个偏移（已截断）",
                self.audio_tracks, MAX_REPORTED_OFFSETS
            );
        }
        if self.offsetted.is_empty() && self.partial.is_empty() {
            return format!(
                "AccurateRip: {} 条轨；±{} 内没有 offset(s) 命中，偏移 0 {}/{} 轨",
                self.audio_tracks,
                self.searched_range,
                self.zero_offset.matched_tracks,
                self.audio_tracks
            );
        }
        format!(
            "AccurateRip: {} 条轨；完整命中偏移 {} 个、部分命中 {} 个（±{}）",
            self.audio_tracks,
            self.offsetted.len(),
            self.partial.len(),
            self.searched_range
        )
    }
}

/// 一段连续绝对 pair 索引上的稀疏前缀和（只记录 `[first_index, last_index]`）。
///
/// 值以**扫描窗口起点**为基线（不是缓冲区起点）：所有查询都只做同一次扫描
/// 内的前缀差，而 [`CrcPrefixSums::track_crc_v1_at`] / `frame450_crc_at` 的公式
/// 只使用差值，因此基线与绝对前缀和逐位等价。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrefixBoundaryWindow {
    /// 窗口第一个绝对 pair 下标。
    first_index: u64,
    /// `weighted[i] = Σ_{j<index} value[j] * (j + 1)`（相对扫描起点）。
    weighted: Vec<u32>,
    /// `plain[i] = Σ_{j<index} value[j]`（相对扫描起点）。
    plain: Vec<u32>,
}

impl PrefixBoundaryWindow {
    /// 构造 `[first_index, last_index]` 的窗口（自动裁到 `[0, total_pairs]`）。
    fn new(first_index: i64, last_index: i64, total_pairs: u64) -> Option<Self> {
        if last_index < 0 {
            return None;
        }
        let total = i64::try_from(total_pairs).ok()?;
        let first = first_index.clamp(0, total);
        let last = last_index.clamp(0, total);
        if last < first {
            return None;
        }
        let len = usize::try_from(last - first).ok()?.checked_add(1)?;
        Some(Self {
            first_index: first as u64,
            weighted: vec![0; len],
            plain: vec![0; len],
        })
    }

    /// 窗口最后一个绝对 pair 下标。
    fn last_index(&self) -> u64 {
        self.first_index + self.weighted.len() as u64 - 1
    }

    /// `index` 在窗口里的位置（越界 `None`）。
    fn position(&self, index: i64) -> Option<usize> {
        if index < 0 {
            return None;
        }
        let offset = (index as u64).checked_sub(self.first_index)?;
        let offset = usize::try_from(offset).ok()?;
        (offset < self.weighted.len()).then_some(offset)
    }

    /// `index` 处的 `(weighted, plain)` 前缀和（越界 `None`）。
    fn sums(&self, index: i64) -> Option<(u32, u32)> {
        let position = self.position(index)?;
        Some((self.weighted[position], self.plain[position]))
    }
}

/// 单次流式扫描填充全部边界窗口（`pcm` 必须 4 字节对齐）。
///
/// 对 `[scan_start, scan_end)` 逐 pair 累加绝对前缀和，并且在每个窗口覆盖的
/// 下标处记下当前值；窗口之外只保留两个 u32 累加器，因此内存恒为 O(range)，
/// 与整盘长度无关（80 分钟整盘 ≈ 2.1 亿 pairs 也不会额外分配）。
fn fill_prefix_boundary_windows(pcm: &[u8], windows: &mut [Option<PrefixBoundaryWindow>]) {
    let scan_start = windows.iter().flatten().map(|window| window.first_index).min();
    let scan_end = windows.iter().flatten().map(PrefixBoundaryWindow::last_index).max();
    let (Some(scan_start), Some(scan_end)) = (scan_start, scan_end) else {
        return;
    };
    if scan_end <= scan_start {
        return;
    }
    let mut weighted_sum = 0u32;
    let mut plain_sum = 0u32;
    let mut index = scan_start;
    let start_byte = scan_start as usize * 4;
    let end_byte = scan_end as usize * 4;
    for chunk in pcm[start_byte..end_byte].chunks_exact(4) {
        let value = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        weighted_sum = weighted_sum.wrapping_add(value.wrapping_mul(index as u32 + 1));
        plain_sum = plain_sum.wrapping_add(value);
        index += 1;
        for window in windows.iter_mut().flatten() {
            if let Some(position) = window.position(index as i64) {
                window.weighted[position] = weighted_sum;
                window.plain[position] = plain_sum;
            }
        }
    }
}

/// 单轨流式累加器：对一条轨的每个候选偏移维护整盘统计。
#[allow(clippy::too_many_arguments)]
fn accumulate_track_offsets(
    pcm: &[u8],
    span: &TrackSpan,
    range: i32,
    database: &ArDatabase,
    matched: &mut [u32],
    partial: &mut [u32],
    confidence: &mut [u8],
) {
    let total_pairs = (pcm.len() / 4) as u64;
    let skip_start: i64 = if span.first_audio {
        (5 * PAIRS_PER_FRAME - 1) as i64
    } else {
        0
    };
    let skip_end: i64 = if span.last_audio {
        (5 * PAIRS_PER_FRAME) as i64
    } else {
        0
    };
    let track_start = span.start_pair as i64;
    let track_pairs = span.pairs as i64;
    let range_i = range as i64;
    let lo_base = track_start + skip_start;
    let hi_base = track_start + track_pairs - skip_end;
    let frame450_base = span.frame_450_pair() as i64;
    let mut windows = [
        PrefixBoundaryWindow::new(lo_base - range_i, lo_base + range_i, total_pairs),
        PrefixBoundaryWindow::new(hi_base - range_i, hi_base + range_i, total_pairs),
        PrefixBoundaryWindow::new(
            frame450_base - range_i,
            frame450_base + range_i + FRAME_450_WINDOW_PAIRS as i64,
            total_pairs,
        ),
    ];
    fill_prefix_boundary_windows(pcm, &mut windows);
    let [lo_window, hi_window, frame450_window] = windows;
    for offset in -range..=range {
        // 偏移 0 由 `OffsettedReport::zero_offset` 单独统计（CUETools 语义）。
        if offset == 0 {
            continue;
        }
        let base = track_start + offset as i64;
        let start = base + skip_start;
        let end = base + track_pairs - skip_end;
        // 与 `CrcPrefixSums::track_crc_v1_at` 的边界语义逐行一致：
        // 先判“跳过区间为空/起点越过缓冲区”→ 返回 0；再判越界 → 跳过该轨。
        let v1 = if end <= start || start >= total_pairs as i64 {
            Some(0)
        } else if start < 0 || end < 0 || end > total_pairs as i64 {
            None
        } else {
            match (
                lo_window.as_ref().and_then(|window| window.sums(start)),
                hi_window.as_ref().and_then(|window| window.sums(end)),
            ) {
                (Some((lo_weighted, lo_plain)), Some((hi_weighted, hi_plain))) => Some(
                    hi_weighted
                        .wrapping_sub(lo_weighted)
                        .wrapping_sub((base as u32).wrapping_mul(hi_plain.wrapping_sub(lo_plain))),
                ),
                // 理论上窗口已覆盖全部合法下标；缺失时按越界处理（不伪造 CRC）。
                _ => None,
            }
        };
        let Some(v1) = v1 else {
            // 旧实现 `let Ok(v1) = ... else { continue; }`：整轨 CRC 越界时整条轨
            //（含 frame450）都不参与该偏移的统计，这里保持一致。
            continue;
        };
        let frame450 = frame450_window.as_ref().and_then(|window| {
            let frame_start = frame450_base + offset as i64;
            let frame_end = frame_start + FRAME_450_WINDOW_PAIRS as i64;
            if frame_start < 0 || frame_end > total_pairs as i64 {
                return None;
            }
            let (start_weighted, start_plain) = window.sums(frame_start)?;
            let (end_weighted, end_plain) = window.sums(frame_end)?;
            Some(
                end_weighted
                    .wrapping_sub(start_weighted)
                    .wrapping_sub(
                        (frame_start as u32)
                            .wrapping_mul(end_plain.wrapping_sub(start_plain)),
                    ),
            )
        });
        let mut track_full = false;
        let mut track_partial = false;
        let mut track_confidence = 0u8;
        for record in &database.records {
            let Some(entry) = record.tracks.get(span.audio_ordinal as usize) else {
                continue;
            };
            if entry.is_usable() && entry.crc == v1 {
                track_full = true;
                track_confidence = track_confidence.max(entry.confidence);
                break;
            }
            if let Some(frame450) = frame450 {
                if entry.matches_frame450(frame450) {
                    track_partial = true;
                    track_confidence = track_confidence.max(entry.confidence);
                }
            }
        }
        let slot = (offset + range) as usize;
        if track_full {
            matched[slot] = matched[slot].saturating_add(1);
        } else if track_partial {
            partial[slot] = partial[slot].saturating_add(1);
        }
        confidence[slot] = confidence[slot].max(track_confidence);
    }
}

/// CUETools `GenerateFullLog` 的流式前缀边界版本：对整盘音频 PCM 搜索
/// `oi ∈ [-range, range]` 的 “Offsetted by N”。
///
/// 语义（`AccurateRip.cs:1043-1096`）：
/// - 完整命中：每条音频轨的整轨 v1（`CRC(iTrack, oi)`）都等于某条 AR 记录的
///   `CRC`（且记录 CRC 非 0），且 `oi != 0`；
/// - 部分命中：整轨 v1 未全中，但该偏移下整轨 CRC 或 frame450 CRC 至少命中一轨；
/// - 最多报告 [`MAX_REPORTED_OFFSETS`] 个（`truncated = true` 对应上游
///   “More than 16 offsets match!”）；
/// - `oi == 0` 单独汇总到 [`OffsettedReport::zero_offset`]（CUETools 的
///   “Accurately ripped” 判断用 v1 或 v2）。
///
/// **内存/性能**：逐轨单遍流式扫描，只在 `lo`/`hi`/`frame450` 三个边界窗口
/// 记录前缀和（每个窗口 ≤ `2 * range + 1` 项，range = 2939 时约 145 KB/轨），
/// 因此 80 分钟整盘（≈ 2.1 亿 pairs）也可直接处理，**不再**受
/// [`MAX_PREFIX_PAIRS`] 限制、也不会为整盘分配 2×u32/pair 的索引。
pub fn find_offsetted_offsets(
    pcm: &[u8],
    spans: &[TrackSpan],
    database: &ArDatabase,
    range: i32,
    max_reported: usize,
) -> Result<OffsettedReport, OffsetSearchError> {
    if !(0..=AR_OFFSET_RANGE).contains(&range) {
        return Err(OffsetSearchError::InvalidRange { range });
    }
    if spans.is_empty() {
        return Ok(OffsettedReport {
            searched_range: range,
            ..OffsettedReport::default()
        });
    }
    if pcm.len() % 4 != 0 {
        return Err(OffsetSearchError::UnalignedPcm { bytes: pcm.len() });
    }
    if pcm.is_empty() {
        return Err(OffsetSearchError::PcmTooShort {
            bytes: 0,
            minimum_bytes: 4,
        });
    }
    let audio_tracks = spans.len() as u32;
    let mut report = OffsettedReport {
        audio_tracks,
        searched_range: range,
        ..OffsettedReport::default()
    };
    let slots = 2 * range as usize + 1;
    let mut matched_tracks = vec![0u32; slots];
    let mut partial_tracks = vec![0u32; slots];
    let mut max_confidence = vec![0u8; slots];

    for span in spans {
        // ── 偏移 0：v1 或 v2 命中（CUETools Confidence/Accurately ripped 语义）───
        let aligned = track_slice(pcm, span.start_pair, span.pairs)?;
        let checksums = ar_crc_v1_v2(aligned, span.first_audio, span.last_audio)?;
        let mut v1_hit = false;
        let mut v2_hit = false;
        for record in &database.records {
            let Some(entry) = record.tracks.get(span.audio_ordinal as usize) else {
                continue;
            };
            if entry.crc == 0 {
                continue;
            }
            if entry.crc == checksums.v1 {
                v1_hit = true;
            }
            if entry.crc == checksums.v2 {
                v2_hit = true;
            }
        }
        if v1_hit {
            report.zero_offset.matched_tracks += 1;
        }
        if v2_hit {
            report.zero_offset.v2_matched_tracks += 1;
        }

        // ── ±range：单遍流式边界前缀和（无整盘/整轨堆拷贝）────────────────
        accumulate_track_offsets(
            pcm,
            span,
            range,
            database,
            &mut matched_tracks,
            &mut partial_tracks,
            &mut max_confidence,
        );
    }
    report.zero_offset.all_matched = report.zero_offset.matched_tracks == audio_tracks
        || report.zero_offset.v2_matched_tracks == audio_tracks;

    // ── 汇总 ±range 搜索（不含 0）────────────────────────────────────────
    for offset in -range..=range {
        if offset == 0 {
            continue;
        }
        let slot = (offset + range) as usize;
        let matched = matched_tracks[slot];
        let partial = partial_tracks[slot];
        if matched == audio_tracks {
            if report.offsetted.len() >= max_reported {
                report.truncated = true;
            } else {
                report.offsetted.push(OffsettedMatch {
                    offset,
                    matched_tracks: matched,
                    partial_tracks: 0,
                    max_confidence: max_confidence[slot],
                });
            }
        } else if matched + partial > 0 {
            if report.partial.len() >= max_reported {
                report.truncated = true;
            } else {
                report.partial.push(OffsettedMatch {
                    offset,
                    matched_tracks: matched,
                    partial_tracks: partial,
                    max_confidence: max_confidence[slot],
                });
            }
        }
    }
    Ok(report)
}

/// 从缓冲区里切出某轨的 PCM 切片（越界报错）。
fn track_slice<'a>(
    pcm: &'a [u8],
    start_pair: u64,
    pairs: u64,
) -> Result<&'a [u8], OffsetSearchError> {
    let start = start_pair
        .checked_mul(4)
        .ok_or(OffsetSearchError::OutOfBounds {
            start_pair: start_pair as i64,
            pairs: (pcm.len() / 4) as u64,
        })? as usize;
    let len = pairs.checked_mul(4).ok_or(OffsetSearchError::OutOfBounds {
        start_pair: start_pair as i64,
        pairs: (pcm.len() / 4) as u64,
    })? as usize;
    let end = start
        .checked_add(len)
        .ok_or(OffsetSearchError::OutOfBounds {
            start_pair: start_pair as i64,
            pairs: (pcm.len() / 4) as u64,
        })?;
    if end > pcm.len() {
        return Err(OffsetSearchError::OutOfBounds {
            start_pair: start_pair as i64,
            pairs: (pcm.len() / 4) as u64,
        });
    }
    Ok(&pcm[start..end])
}

/* ─── 整轨 AR 复核（CUETools Confidence 语义）───────────────────────────── */

/// 单轨整轨 AR 复核结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullTrackVerdict {
    /// 本地整轨 v1。
    pub v1: u32,
    /// 本地整轨 v2。
    pub v2: u32,
    /// 是否命中任一记录（`record.crc == v1 || record.crc == v2`，且记录 CRC 非 0）。
    pub matched: bool,
    /// 命中记录中的最大 confidence。
    pub max_confidence: u8,
    /// 命中的 AR 记录下标。
    pub record_indices: Vec<usize>,
}

/// 用整轨 v1/v2 复核一条已按候选偏移对齐的轨道（CUETools `Confidence` 语义）。
///
/// `aligned_track_pcm` 必须是按候选偏移重读/校正后的轨道 PCM；`is_first_track` /
/// `is_last_track` 决定 AR 的首/末轨 5 扇区跳过（与 `crc::ar_crc_v1_v2` 一致）。
pub fn verify_full_track_aligned(
    database: &ArDatabase,
    audio_ordinal: usize,
    aligned_track_pcm: &[u8],
    is_first_track: bool,
    is_last_track: bool,
) -> Result<FullTrackVerdict, OffsetSearchError> {
    let checksums: ArChecksums = ar_crc_v1_v2(aligned_track_pcm, is_first_track, is_last_track)?;
    let mut verdict = FullTrackVerdict {
        v1: checksums.v1,
        v2: checksums.v2,
        matched: false,
        max_confidence: 0,
        record_indices: Vec::new(),
    };
    for (record_index, record) in database.records.iter().enumerate() {
        let Some(entry) = record.tracks.get(audio_ordinal) else {
            continue;
        };
        if !entry.is_usable() {
            continue;
        }
        if entry.crc == checksums.v1 || entry.crc == checksums.v2 {
            verdict.matched = true;
            verdict.max_confidence = verdict.max_confidence.max(entry.confidence);
            verdict.record_indices.push(record_index);
        }
    }
    Ok(verdict)
}

#[cfg(test)]
mod tests;

/// Wave B（C5 / M1）回归：超长整轨/整盘不再触发 `PrefixTooLarge`，流式边界
/// 前缀和与整轨前缀和逐位一致，`verify_frame450_aligned` 直接按轨序查找。
#[cfg(test)]
mod wave_b_tests {
    use super::*;
    use crate::cd::crc::{ar_crc_450, ar_crc_v1_v2};
    use crate::cd::online::accuraterip::{ArDatabase, ArRecord, ArTrackChecksums};

    fn pair_value(index: i64, seed: u32) -> u32 {
        (index as u64)
            .wrapping_mul(2_654_435_761)
            .wrapping_add(seed as u64) as u32
    }

    fn pcm_from(seed: u32, pairs: u64) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(pairs as usize * 4);
        for index in 0..pairs as i64 {
            bytes.extend_from_slice(&pair_value(index, seed).to_le_bytes());
        }
        bytes
    }

    /// 模拟 `R[i] = T[i - drive_offset]`（读偏移污染；与 `cd::crc` 生成器一致）。
    fn shifted_pcm(seed: u32, pairs: u64, drive_offset: i32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(pairs as usize * 4);
        for index in 0..pairs as i64 {
            bytes.extend_from_slice(
                &pair_value(index - drive_offset as i64, seed).to_le_bytes(),
            );
        }
        bytes
    }

    fn ar_record(entries: &[(u8, u32, u32)]) -> ArRecord {
        ArRecord {
            track_count: entries.len() as u8,
            id1: 0x0010_e284,
            id2: 0x0092_28a3,
            cddb: 0x9809_ff0b,
            tracks: entries
                .iter()
                .map(|(confidence, crc, frame450_crc)| ArTrackChecksums {
                    confidence: *confidence,
                    crc: *crc,
                    frame450_crc: *frame450_crc,
                })
                .collect(),
        }
    }

    fn database(records: Vec<ArRecord>) -> ArDatabase {
        ArDatabase { records }
    }

    fn frame450_of(pcm: &[u8]) -> u32 {
        ar_crc_450(pcm).expect("合成轨足够 451 帧")
    }

    fn disc_spans(track_pairs: u64, tracks: usize) -> Vec<TrackSpan> {
        (0..tracks)
            .map(|index| TrackSpan {
                track_number: (index + 1) as u8,
                audio_ordinal: index as u8,
                start_pair: track_pairs * index as u64,
                pairs: track_pairs,
                first_audio: index == 0,
                last_audio: index == tracks - 1,
            })
            .collect()
    }

    fn disc_database(pcm: &[u8], spans: &[TrackSpan], confidence: u8) -> ArDatabase {
        let entries: Vec<(u8, u32, u32)> = spans
            .iter()
            .map(|span| {
                let slice = &pcm
                    [span.start_pair as usize * 4..(span.start_pair + span.pairs) as usize * 4];
                let checksums = ar_crc_v1_v2(slice, span.first_audio, span.last_audio)
                    .expect("PCM 对齐");
                (confidence, checksums.v1, frame450_of(slice))
            })
            .collect();
        database(vec![ar_record(&entries)])
    }

    /// 抛掉 `MAX_PREFIX_PAIRS` 的参考实现：逐轨在带 `±range` 上下文的切片上建
    /// [`CrcPrefixSums`]（每轨长度 + 2×range 仍 < 上限），逐偏移重算同样口径。
    fn reference_report(
        pcm: &[u8],
        spans: &[TrackSpan],
        database: &ArDatabase,
        range: i32,
        max_reported: usize,
    ) -> OffsettedReport {
        let total_pairs = (pcm.len() / 4) as u64;
        let audio_tracks = spans.len() as u32;
        let mut report = OffsettedReport {
            audio_tracks,
            searched_range: range,
            ..OffsettedReport::default()
        };
        let slots = 2 * range as usize + 1;
        let mut matched_tracks = vec![0u32; slots];
        let mut partial_tracks = vec![0u32; slots];
        let mut max_confidence = vec![0u8; slots];
        for span in spans {
            let slice = &pcm
                [span.start_pair as usize * 4..(span.start_pair + span.pairs) as usize * 4];
            let checksums =
                ar_crc_v1_v2(slice, span.first_audio, span.last_audio).expect("PCM 对齐");
            let mut v1_hit = false;
            let mut v2_hit = false;
            for record in &database.records {
                let Some(entry) = record.tracks.get(span.audio_ordinal as usize) else {
                    continue;
                };
                if entry.crc == 0 {
                    continue;
                }
                if entry.crc == checksums.v1 {
                    v1_hit = true;
                }
                if entry.crc == checksums.v2 {
                    v2_hit = true;
                }
            }
            if v1_hit {
                report.zero_offset.matched_tracks += 1;
            }
            if v2_hit {
                report.zero_offset.v2_matched_tracks += 1;
            }

            let context_start = span.start_pair.saturating_sub(range as u64);
            let context_end = (span
                .start_pair
                .saturating_add(span.pairs)
                .saturating_add(range as u64))
            .min(total_pairs);
            let context = &pcm[context_start as usize * 4..context_end as usize * 4];
            let prefix = CrcPrefixSums::new(context).expect("参考窗口小于前缀上限");
            let local_start = span.start_pair - context_start;
            for offset in -range..=range {
                if offset == 0 {
                    continue;
                }
                let Ok(v1) = prefix.track_crc_v1_at(
                    local_start,
                    span.pairs,
                    offset,
                    span.first_audio,
                    span.last_audio,
                ) else {
                    continue;
                };
                let frame450_start = (local_start + FRAME_450_START_PAIR)
                    .saturating_add_signed(offset as i64);
                let frame450 = prefix.frame450_crc_at(frame450_start).ok();
                let mut track_full = false;
                let mut track_partial = false;
                let mut track_confidence = 0u8;
                for record in &database.records {
                    let Some(entry) = record.tracks.get(span.audio_ordinal as usize) else {
                        continue;
                    };
                    if entry.crc != 0 && entry.crc == v1 {
                        track_full = true;
                        track_confidence = track_confidence.max(entry.confidence);
                        break;
                    }
                    if let Some(frame450) = frame450 {
                        if entry.frame450_crc != 0 && entry.frame450_crc == frame450 {
                            track_partial = true;
                            track_confidence = track_confidence.max(entry.confidence);
                        }
                    }
                }
                let slot = (offset + range) as usize;
                if track_full {
                    matched_tracks[slot] += 1;
                } else if track_partial {
                    partial_tracks[slot] += 1;
                }
                max_confidence[slot] = max_confidence[slot].max(track_confidence);
            }
        }
        report.zero_offset.all_matched = report.zero_offset.matched_tracks == audio_tracks
            || report.zero_offset.v2_matched_tracks == audio_tracks;
        for offset in -range..=range {
            if offset == 0 {
                continue;
            }
            let slot = (offset + range) as usize;
            let matched = matched_tracks[slot];
            let partial = partial_tracks[slot];
            if matched == audio_tracks {
                if report.offsetted.len() >= max_reported {
                    report.truncated = true;
                } else {
                    report.offsetted.push(OffsettedMatch {
                        offset,
                        matched_tracks: matched,
                        partial_tracks: 0,
                        max_confidence: max_confidence[slot],
                    });
                }
            } else if matched + partial > 0 {
                if report.partial.len() >= max_reported {
                    report.truncated = true;
                } else {
                    report.partial.push(OffsettedMatch {
                        offset,
                        matched_tracks: matched,
                        partial_tracks: partial,
                        max_confidence: max_confidence[slot],
                    });
                }
            }
        }
        report
    }

    /// 朴素整轨 v1：直接按 `track_crc_v1_at` 的公式逐 pair 累加（含负 base 回绕）。
    fn brute_force_v1(pcm: &[u8], span: &TrackSpan, offset: i32) -> Option<u32> {
        let total_pairs = (pcm.len() / 4) as i64;
        let skip_start: i64 = if span.first_audio {
            (5 * PAIRS_PER_FRAME - 1) as i64
        } else {
            0
        };
        let skip_end: i64 = if span.last_audio {
            (5 * PAIRS_PER_FRAME) as i64
        } else {
            0
        };
        let base = span.start_pair as i64 + offset as i64;
        let start = base + skip_start;
        let end = base + span.pairs as i64 - skip_end;
        if end <= start || start >= total_pairs {
            return Some(0);
        }
        if start < 0 || end < 0 || end > total_pairs {
            return None;
        }
        let mut sum = 0u32;
        for index in start..end {
            let value = u32::from_le_bytes(
                pcm[index as usize * 4..index as usize * 4 + 4]
                    .try_into()
                    .expect("4 字节 sample-pair"),
            );
            let weight = (index - base + 1) as u32;
            sum = sum.wrapping_add(value.wrapping_mul(weight));
        }
        Some(sum)
    }

    #[test]
    fn scan_frame450_offsets_in_track_handles_track_longer_than_prefix_limit() {
        // 4.2M pairs ≈ 95 秒（> MAX_PREFIX_PAIRS = 4M）：旧实现直接 PrefixTooLarge。
        let pairs = MAX_PREFIX_PAIRS as u64 + 200_000;
        let true_pcm = pcm_from(101, pairs);
        assert!((pairs as usize) > MAX_PREFIX_PAIRS);
        let true_frame450 = frame450_of(&true_pcm);
        let db = database(vec![ar_record(&[(5, 1, true_frame450)])]);
        let index = ArFrame450Index::from_database(&db);
        for drive_offset in [667, -48] {
            let shifted = shifted_pcm(101, pairs, drive_offset);
            let candidates =
                scan_frame450_offsets_in_track(&shifted, 1, 0, AR_OFFSET_RANGE, &index)
                    .expect(">MAX_PREFIX_PAIRS 的整轨也必须能扫描");
            assert_eq!(
                candidates
                    .iter()
                    .map(|candidate| candidate.offset)
                    .collect::<Vec<_>>(),
                vec![drive_offset],
                "drive_offset {drive_offset}"
            );
            // 朴素 frame450（sector_weighted_crc）与整轨 AR frame450 逐位一致。
            let expected_start =
                (FRAME_450_START_PAIR as i64 + drive_offset as i64) as u64;
            let naive = frame450_crc_at(&shifted, expected_start).expect("窗口在轨内");
            assert_eq!(naive, true_frame450);
            assert_eq!(candidates[0].crc, naive, "切片前缀和必须与整轨逐位相同");
        }
    }

    #[test]
    fn find_offsetted_offsets_streams_disc_longer_than_prefix_limit() {
        let track_pairs = 1_500_000u64;
        let tracks = 3usize;
        let total_pairs = track_pairs * tracks as u64;
        assert!((total_pairs as usize) > MAX_PREFIX_PAIRS);
        let spans = disc_spans(track_pairs, tracks);
        let true_pcm = pcm_from(113, total_pairs);
        // 记录 A = v1、记录 B = v2：偏移 0 的 “Accurately ripped” 两版本都覆盖。
        let mut records = disc_database(&true_pcm, &spans, 7).records;
        let v2_entries: Vec<(u8, u32, u32)> = spans
            .iter()
            .map(|span| {
                let slice = &true_pcm
                    [span.start_pair as usize * 4..(span.start_pair + span.pairs) as usize * 4];
                let checksums =
                    ar_crc_v1_v2(slice, span.first_audio, span.last_audio).expect("PCM 对齐");
                (7, checksums.v2, frame450_of(slice))
            })
            .collect();
        records.push(ar_record(&v2_entries));
        let db = database(records);
        for drive_offset in [-48, 667] {
            let pcm = shifted_pcm(113, total_pairs, drive_offset);
            let report = find_offsetted_offsets(
                &pcm,
                &spans,
                &db,
                AR_OFFSET_RANGE,
                MAX_REPORTED_OFFSETS,
            )
            .expect(">MAX_PREFIX_PAIRS 的整盘也必须能搜索");
            let reference =
                reference_report(&pcm, &spans, &db, AR_OFFSET_RANGE, MAX_REPORTED_OFFSETS);
            assert_eq!(report, reference, "流式边界表必须与整轨前缀和逐位一致");
            let matched = report
                .offsetted
                .iter()
                .find(|matched| matched.offset == drive_offset)
                .unwrap_or_else(|| panic!("应报告 Offsetted by {drive_offset}: {report:?}"));
            assert_eq!(matched.matched_tracks, tracks as u32);
            // 朴素逐 pair AR v1 与数据库记录逐轨比对（真·暴力参考）。
            for span in &spans {
                let brute = brute_force_v1(&pcm, span, drive_offset)
                    .expect("正常盘中该偏移的整轨窗口在缓冲区内");
                let expected = db.records[0].tracks[span.audio_ordinal as usize].crc;
                assert_eq!(
                    brute, expected,
                    "offset {drive_offset} track {} 的暴力 v1 应命中",
                    span.track_number
                );
            }
            if drive_offset != 0 {
                assert!(!report.zero_offset.all_matched);
            }
        }
        // 偏移 0：v1/v2 两条记录都应命中（与旧实现语义一致）。
        let report = find_offsetted_offsets(
            &true_pcm,
            &spans,
            &db,
            AR_OFFSET_RANGE,
            MAX_REPORTED_OFFSETS,
        )
        .expect("偏移 0 报告");
        assert!(report.zero_offset.all_matched);
        assert_eq!(report.zero_offset.v2_matched_tracks, tracks as u32);
        assert!(report.offsetted.is_empty(), "偏移 0 不列入 Offsetted by N");
    }

    #[test]
    fn verify_frame450_aligned_looks_up_requested_track_directly() {
        let first = pcm_from(201, 300_000);
        let second = pcm_from(202, 300_000);
        let first_crc = frame450_of(&first);
        let second_crc = frame450_of(&second);
        assert_ne!(first_crc, second_crc);
        let db = database(vec![ar_record(&[
            (3, 0xAAAA_AAAA, first_crc),
            (4, 0xBBBB_BBBB, second_crc),
        ])]);
        // 旧实现 `match_frame450(&[crc])` 返回长度 1 的 Vec，`get(1)` 恒 None：
        // 第 2 条音频轨永远误报 false。现在必须按 audio_ordinal 直接查。
        assert!(verify_frame450_aligned(&db, 1, &second).expect("合法 PCM"));
        assert!(!verify_frame450_aligned(&db, 1, &first).expect("合法 PCM"));
        assert!(verify_frame450_aligned(&db, 0, &first).expect("合法 PCM"));
        // 越界轨序不 panic、返回 false。
        assert!(!verify_frame450_aligned(&db, 9, &first).expect("合法 PCM"));
    }

    /// 越界的轨跨度必须返回 `OutOfBounds`（不能误报 TrackTooShort 或 panic）。
    #[test]
    fn find_offsetted_offsets_reports_out_of_bounds_span_cleanly() {
        let pcm = pcm_from(301, 1_000);
        let spans = vec![TrackSpan {
            track_number: 1,
            audio_ordinal: 0,
            start_pair: 900,
            pairs: 500,
            first_audio: true,
            last_audio: true,
        }];
        let db = database(vec![ar_record(&[(1, 1, 1)])]);
        assert!(matches!(
            find_offsetted_offsets(&pcm, &spans, &db, 10, MAX_REPORTED_OFFSETS),
            Err(OffsetSearchError::OutOfBounds { start_pair, pairs })
                if start_pair == 900 && pairs == 1_000
        ));
    }
}
