//! R113：EAC 911 参考盘**离线读偏移校准**（路径 A：cyanrip 读参考段；无 SPTI）。
//!
//! ## 定位
//!
//! R94（AccurateRip 参考盘校准，[`crate::cd::calibrate`]）需要联网、且要求该盘已被
//! AccurateRip 收录；本模块提供**离线互补/交叉验证**：用 EAC（Exact Audio Copy）内置的
//! 911 张参考盘表（CDDB DiscID + 32 字节 PCM 指纹）直接测出驱动器读偏移，不需要网络。
//!
//! 它只作为一种新的**测量方法**接入 R94 的校准状态机/持久化/命令/UI（`method =
//! "eac_reference"`），复用「不自动应用、用户确认后才写设置」的语义。
//!
//! ## 算法（来自 EAC 1.8 逆向复现，Rust 语义重写，非逐字移植）
//!
//! - 参考段：绝对 LBA [`EAC_REFERENCE_START_LBA`]（`0x1B1F3` = 111091）起 40 扇区
//!   = [`EAC_REFERENCE_WINDOW_BYTES`]（94,080 B = 23,520 个 stereo sample-pair）；
//! - 表内每条记录含 32 B 指纹（8 个 sample-pair）。全零指纹对应静音，匹配时跳过。
//!   其余指纹在窗口内每个 **4 B 对齐**位置比较，收集全部命中。
//! - 读偏移 `offset = pair_index − reference_zero_pair`，默认
//!   `reference_zero_pair = 11_079 = 11_760（中点）− 681（EAC 常数）`；
//! - 每次读取分别汇总同 CDDB ID 的指纹。任一窗口多处命中或压片偏移冲突时报告歧义，
//!   所有窗口均为零命中时报告 `NoMatch`。
//! - 重复读中仅一窗命中或两个唯一偏移不同，报告 `EAC_REF_UNSTABLE`。每窗唯一且
//!   偏移一致时才给出建议。
//!
//! **重要（EAC 侧 2026-11-29 复核）**：`681 ± i` 由 Frida 注入实验实测（中点 `0xB7C0`
//! 报 681、+100 报 781、−100 报 581），但**没有**用 911 表内实体盘做过端到端验证；
//! 表内指纹可能包含作者驱动器的偏移、不同 pressing 也可能不同。因此：
//! - `reference_zero_pair` **可配置**（[`EAC_REFERENCE_ZERO_PAIR_ENV`]，默认 11079），
//!   不要把 11079 当成唯一真相；
//! - 结果默认标 **tentative/unverified**；只有与已知值（DriveOffsets 表提示或
//!   AR 参考盘校准记录，容差 [`KNOWN_OFFSET_TOLERANCE_PAIRS`] 内）一致时才算
//!   verified/自动建议；不一致时写明确 warning（不硬判坏盘、不自动采用）。
//!
//! ## 读取（路径 A）
//!
//! 不新增 SPTI/READ CD 路径（EAC 侧未确定「无 C2 纯 2352 B」的 flags，明确不要照抄）。
//! 由 [`ReferenceSectorReader`] 注入：生产实现 [`CyanripReferenceSectorReader`] 复用 R94
//! 的 cyanrip 只读选中轨思路（`-l` 选轨、`read_offset = 0`、paranoia 3、默认不
//! overread（R226）/ 无 `-Z`、
//! FLAC→WAV 解码），再按绝对 LBA 把覆盖参考段的 1–2 条音轨 PCM 拼成 94,080 B 窗口。
//! 参考段跨轨时选相邻两轨拼接；TOC 区间不连续/被裁/etc. 在读取前预检并给出明确错误。
//!
//! ## 错误码（`EAC_REF_*`；命令层透传）
//!
//! `EAC_REF_TABLE_INVALID` / `EAC_REF_TABLE_EMPTY` / `EAC_REF_INVALID_ZERO_PAIR` /
//! `EAC_REF_INVALID_TOC` / `EAC_REF_WINDOW_OUT_OF_RANGE` / `EAC_REF_WINDOW_TRUNCATED` /
//! `EAC_REF_READ_FAILED` / `EAC_REF_UNSTABLE` / `EAC_REF_OFFSET_OUT_OF_RANGE`
//! （`EAC_REF_NOT_IN_DATABASE` / `EAC_REF_NO_MATCH` / `EAC_REF_AMBIGUOUS` 走
//! `CalibrationOutcome::NoMatch` 的稳定 label）。
//!
//! ## 边界
//!
//! - **不访问真实光驱/不运行真实 cyanrip/不联网**：全部单测用合成窗口、fake reader、
//!   fake clock；生产编排由命令层注入。
//! - 不修改 cyanrip 调用参数、不实现 `-s 0` + Rust 平移 fallback（R111 结论：无收益）；
//! - 不猜测偏移、不伪造命中数、不自动应用。

use std::path::{Path, PathBuf};

use crate::cd::backend::{
    BackendError, BackendErrorKind, CapturedDisc, ReadSettings, RipProgress, RippingBackend,
};
use crate::cd::calibrate::{
    CalibrationClock, CalibrationMethod, CalibrationOptions, CalibrationOutcome, CalibrationPhase,
    CalibrationProgress, CalibrationReport, NoMatchReason, OffsetSuggestion,
    EXPERIMENTAL_RISK_NOTE, MAX_SEARCH_RANGE, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
    calibration_read_settings,
};
use crate::cd::ids::cddb_id;
use crate::cd::probe_win32::DriveIdentity;
use crate::cd::toc::Toc;

#[cfg(test)]
mod tests;

/* ─── 常量（EAC 1.8 参考盘校准几何）────────────────────────────────────── */

/// 参考段起始绝对 LBA：`0x1B1F3` = 111091（EAC `offset_calibration.c` 的硬编码常数）。
pub const EAC_REFERENCE_START_LBA: u32 = 0x1B1F3;
/// 参考段扇区数（EAC 两次各 20 扇区批量读）。
pub const EAC_REFERENCE_SECTOR_COUNT: u32 = 40;
/// 每扇区用户数据字节数（CD-DA）。
pub const BYTES_PER_SECTOR: usize = 2352;
/// 每个 stereo sample-pair 的字节数（16-bit × 2）。
pub const BYTES_PER_PAIR: usize = 4;
/// 参考段窗口字节数 = 40 × 2352 = 94,080。
pub const EAC_REFERENCE_WINDOW_BYTES: usize = EAC_REFERENCE_SECTOR_COUNT as usize * BYTES_PER_SECTOR;
/// 参考段窗口 sample-pair 数 = 23,520。
pub const EAC_REFERENCE_WINDOW_PAIRS: usize = EAC_REFERENCE_WINDOW_BYTES / BYTES_PER_PAIR;
/// 窗口中点（字节）= `0xB7C0` = 47,040；= 11,760 sample-pair。
pub const EAC_REFERENCE_MIDPOINT_BYTES: usize = EAC_REFERENCE_WINDOW_BYTES / 2;
/// 窗口中点（sample-pair）= 11,760。
pub const EAC_REFERENCE_MIDPOINT_PAIRS: usize = EAC_REFERENCE_MIDPOINT_BYTES / BYTES_PER_PAIR;
/// 指纹字节数（32 B = 8 个 stereo sample-pair = 16 个 16-bit 采样）。
pub const FINGERPRINT_BYTES: usize = 32;
/// 指纹占用的 sample-pair 数（32 / 4 = 8）。
pub const FINGERPRINT_PAIRS: usize = FINGERPRINT_BYTES / BYTES_PER_PAIR;
/// 默认零点（sample-pair 下标）：`11_760 − 681 = 11_079`。
///
/// 来源：EAC 常数 681 + 中点定义；`report = 681±i` 的 Frida 实测只证明该换算自洽，
/// 不代表表内所有指纹都恰好以 11,079 为零点（作者驱动器偏移/pressing 差异未知）。
pub const DEFAULT_REFERENCE_ZERO_PAIR: i32 = 11_079;
/// 零点覆盖环境变量（十进制 i32；非法值 → 功能明确报错，不回退猜测）。
pub const EAC_REFERENCE_ZERO_PAIR_ENV: &str = "BLUSHIFT_EAC_REFERENCE_ZERO_PAIR";
/// 数据表覆盖环境变量（CSV 路径；解析失败 → 功能禁用并报错，不回退内置表）。
pub const EAC_REFERENCE_TABLE_ENV: &str = "BLUSHIFT_EAC_REFERENCE_DISCS";
/// 内置数据表 SHA-256（EAC 侧逐字节复核；911 条数据 + 表头 + UTF-8 BOM）。
pub const EAC_REFERENCE_TABLE_SHA256: &str =
    "2996097AAFC2C4602EA74E0D393587E5A31654613367179AA50B7E436810C78D";
/// 内置数据表行数（不含表头）。
pub const EAC_REFERENCE_TABLE_ROWS: usize = 911;
/// 与已知偏移（DriveOffsets 表提示 / AR 校准记录）交叉验证的容差（sample-pair）。
///
/// 正常测量应为整数 sample-pair 精确相等；留 ±1 仅用于吸收表/记录的口径舍入，
/// 超出即视为「参考盘校准与已知表不一致」（warning + tentative，不自动验证）。
pub const KNOWN_OFFSET_TOLERANCE_PAIRS: i32 = 1;

/// 内置 CSV（编译期嵌入；`include_bytes!` 保留原始 BOM，便于校验 SHA-256 与文件一致）。
const EAC_REFERENCE_TABLE_BYTES: &[u8] = include_bytes!("../../data/EAC-REFERENCE-DISCS.csv");

/* ─── 配置（可覆盖基准/交叉验证）────────────────────────────────────────── */

/// 已知偏移的来源（用于交叉验证 EAC 参考盘测量值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownOffsetSource {
    /// 官方 DriveOffsets 表（按光驱型号匹配）。
    DriveOffsetsTable,
    /// 已保存的 R94 AR 参考盘校准记录。
    AccurateRipCalibration,
}

impl KnownOffsetSource {
    /// 协议/日志字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DriveOffsetsTable => "drive_offsets_table",
            Self::AccurateRipCalibration => "accurate_rip_calibration",
        }
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::DriveOffsetsTable => "官方 DriveOffsets 表",
            Self::AccurateRipCalibration => "AR 参考盘校准记录",
        }
    }
}

/// 已知偏移（交叉验证输入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownOffset {
    /// 已知读偏移（sample-pair）。
    pub offset: i32,
    /// 来源。
    pub source: KnownOffsetSource,
}

/// 一次 EAC 参考盘校准的配置（命令层从环境变量/已有记录/选项合成）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EacReferenceConfig {
    /// 窗口内指纹零点（pair 下标；默认 [`DEFAULT_REFERENCE_ZERO_PAIR`]）。
    pub reference_zero_pair: i32,
    /// 总读取次数：1 = 只读一次；2 = 重复读一次做稳定性校验（推荐）。
    pub stability_reads: u8,
    /// 已知偏移（DriveOffsets 表 / AR 校准）；`None` = 无法交叉验证 → tentative。
    pub known_offset: Option<KnownOffset>,
    /// 命令层在跑校准前已产生的非致命提示（如设置文件损坏、环境变量异常被忽略等）。
    pub setup_warnings: Vec<String>,
}

impl Default for EacReferenceConfig {
    fn default() -> Self {
        Self {
            reference_zero_pair: DEFAULT_REFERENCE_ZERO_PAIR,
            stability_reads: 1,
            known_offset: None,
            setup_warnings: Vec::new(),
        }
    }
}

impl EacReferenceConfig {
    /// 解析零点覆盖值（`value = None` → 默认；非法 → 明确错误）。
    pub fn zero_pair_from_value(value: Option<&str>) -> Result<i32, EacReferenceError> {
        let Some(raw) = value else {
            return Ok(DEFAULT_REFERENCE_ZERO_PAIR);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(DEFAULT_REFERENCE_ZERO_PAIR);
        }
        let parsed: i32 = trimmed.parse().map_err(|_| EacReferenceError::InvalidZeroPair {
            value: raw.to_string(),
            detail: "不是十进制整数".to_string(),
        })?;
        validate_zero_pair(parsed)?;
        Ok(parsed)
    }

    /// 从进程环境读取零点覆盖（`BLUSHIFT_EAC_REFERENCE_ZERO_PAIR`）。
    pub fn zero_pair_from_env() -> Result<i32, EacReferenceError> {
        let value = std::env::var_os(EAC_REFERENCE_ZERO_PAIR_ENV)
            .map(|raw| raw.to_string_lossy().into_owned());
        Self::zero_pair_from_value(value.as_deref())
    }
}

/// 校验零点范围：必须让指纹（32 B）完整落在窗口内。
pub fn validate_zero_pair(zero_pair: i32) -> Result<(), EacReferenceError> {
    let max_pair = (EAC_REFERENCE_WINDOW_PAIRS - FINGERPRINT_PAIRS) as i32;
    if !(0..=max_pair).contains(&zero_pair) {
        return Err(EacReferenceError::InvalidZeroPair {
            value: zero_pair.to_string(),
            detail: format!("必须在 0..={max_pair}（窗口内 pair 下标）"),
        });
    }
    Ok(())
}

/* ─── 错误 ──────────────────────────────────────────────────────────────── */

/// EAC 参考盘校准错误（稳定错误码 + 中文说明；命令层透传）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EacReferenceError {
    /// 数据表（CSV）解析失败。
    TableParse {
        /// 近似行号（1 基）。
        line: usize,
        /// 细节。
        detail: String,
    },
    /// 数据表为空（只有表头）。
    TableEmpty,
    /// 数据表读取 IO 失败。
    TableIo {
        /// 文件路径。
        path: String,
        /// 细节。
        detail: String,
    },
    /// 零点配置非法。
    InvalidZeroPair {
        /// 原始值。
        value: String,
        /// 细节。
        detail: String,
    },
    /// 无法计算 CDDB DiscID（TOC 异常）。
    InvalidToc {
        /// 细节。
        detail: String,
    },
    /// 该盘不在 911 参考盘表（CDDB DiscID 未收录）。
    NotInDatabase {
        /// 计算出的 CDDB DiscID。
        disc_id: u32,
    },
    /// 没有音频轨。
    NoAudioTracks,
    /// 参考段超出音频区（盘太短/末轨之后是数据区/区间不连续）。
    WindowOutOfRange {
        /// 细节。
        detail: String,
    },
    /// 读到的参考窗口长度不完整（跨轨拼接失败/后端 PCM 截断）。
    WindowTruncated {
        /// 期望字节数。
        expected: usize,
        /// 实际字节数。
        actual: usize,
    },
    /// 读盘失败（后端错误）。
    ReadFailed {
        /// 细节。
        detail: String,
    },
    /// 重复读结果不稳定（唯一偏移不同，或仅一次得到唯一命中）。
    Unstable {
        /// 细节。
        detail: String,
    },
    /// 指纹命中多个位置（周期音频/静音），不猜。
    MultipleMatches {
        /// 命中处数。
        matches: usize,
        /// 候选偏移（去重排序）。
        offsets: Vec<i32>,
    },
    /// 指纹在窗口内 0 命中（盘不在表/参考段被裁/读盘错误/pressing 不同）。
    NoMatch {
        /// CDDB DiscID。
        disc_id: u32,
        /// 参与匹配的表条目数。
        entries: usize,
    },
    /// 计算出的偏移超出允许范围（`±2939`），视为不可信。
    OffsetOutOfRange {
        /// 计算出的偏移。
        offset: i32,
    },
}

impl EacReferenceError {
    /// 稳定错误码（`EAC_REF_*`；NoMatch 走 `NoMatchReason::label`）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::TableParse { .. } | Self::TableIo { .. } => "EAC_REF_TABLE_INVALID",
            Self::TableEmpty => "EAC_REF_TABLE_EMPTY",
            Self::InvalidZeroPair { .. } => "EAC_REF_INVALID_ZERO_PAIR",
            Self::InvalidToc { .. } => "EAC_REF_INVALID_TOC",
            Self::NotInDatabase { .. } => "EAC_REF_NOT_IN_DATABASE",
            Self::NoAudioTracks => "EAC_REF_NO_AUDIO_TRACKS",
            Self::WindowOutOfRange { .. } => "EAC_REF_WINDOW_OUT_OF_RANGE",
            Self::WindowTruncated { .. } => "EAC_REF_WINDOW_TRUNCATED",
            Self::ReadFailed { .. } => "EAC_REF_READ_FAILED",
            Self::Unstable { .. } => "EAC_REF_UNSTABLE",
            Self::MultipleMatches { .. } => "EAC_REF_AMBIGUOUS",
            Self::NoMatch { .. } => "EAC_REF_NO_MATCH",
            Self::OffsetOutOfRange { .. } => "EAC_REF_OFFSET_OUT_OF_RANGE",
        }
    }

    /// 面向用户的中文说明（含下一步动作）。
    pub fn message(&self) -> String {
        match self {
            Self::TableParse { line, detail } => format!(
                "EAC 参考盘数据表解析失败（第 {line} 行附近：{detail}）：\
                 内置表损坏或 BLUSHIFT_EAC_REFERENCE_DISCS 指向的文件格式不对；\
                 该功能已禁用（不会回退到猜测表），请检查文件"
            ),
            Self::TableEmpty => "EAC 参考盘数据表为空（只有表头）：该功能已禁用".to_string(),
            Self::TableIo { path, detail } => format!(
                "无法读取 EAC 参考盘数据表 {path}（{detail}）：该功能已禁用；\
                 请检查 BLUSHIFT_EAC_REFERENCE_DISCS 路径"
            ),
            Self::InvalidZeroPair { value, detail } => format!(
                "EAC 参考盘零点配置非法（{value:?}：{detail}）：请检查 \
                 BLUSHIFT_EAC_REFERENCE_ZERO_PAIR（默认 {DEFAULT_REFERENCE_ZERO_PAIR}）"
            ),
            Self::InvalidToc { detail } => {
                format!("无法计算 CDDB DiscID（TOC 异常：{detail}）：无法用 EAC 参考盘校准")
            }
            Self::NotInDatabase { disc_id } => format!(
                "这张盘不在 EAC 911 张参考盘表中（CDDB DiscID 0x{disc_id:08X}）：\
                 无法用 EAC 参考盘校准。请换一张表内实体 CD（该列表来自 EAC 内置参考盘），\
                 或改用 AR 参考盘校准/官方 DriveOffsets 表"
            ),
            Self::NoAudioTracks => "该盘没有音频轨，无法校准（请换 Audio CD）".to_string(),
            Self::WindowOutOfRange { detail } => format!(
                "参考段（LBA {EAC_REFERENCE_START_LBA} 起 {EAC_REFERENCE_SECTOR_COUNT} 扇区）\
                 不在该盘连续音频区内：{detail}。可能是盘太短/尾部数据区/多 session，\
                 无法用 EAC 参考盘校准"
            ),
            Self::WindowTruncated { expected, actual } => format!(
                "参考段读取不完整（期望 {expected} 字节，实际 {actual}）：\
                 后端 PCM 截断或跨轨拼接失败；请重试或换盘"
            ),
            Self::ReadFailed { detail } => {
                format!("以偏移 0 读取参考段所在音轨失败：{detail}")
            }
            Self::Unstable { detail } => format!(
                "重复读稳定校验未通过（{detail}）：同一参考盘的两次指纹结果不一致，\
                 可能读盘不稳定/盘面损伤；不给出偏移建议，请清洁光盘后重试"
            ),
            Self::MultipleMatches { matches, offsets } => format!(
                "32 B 指纹在参考窗口内命中 {matches} 处（候选偏移 {}）：\
                 周期音频/静音/错误 pressing 会这样，本实现不猜；请换一张参考盘",
                offsets
                    .iter()
                    .map(|offset| format!("{offset:+}"))
                    .collect::<Vec<_>>()
                    .join(" / ")
            ),
            Self::NoMatch { disc_id, entries } => format!(
                "参考盘表命中 CDDB DiscID 0x{disc_id:08X}（{entries} 条记录），但 32 B 指纹在参考段\
                 窗口内 0 命中：可能是不同 pressing/盘面损伤/读盘错误/参考段被裁；\
                 请清洁光盘后重试或换一张参考盘（不猜测偏移）"
            ),
            Self::OffsetOutOfRange { offset } => format!(
                "计算出的读偏移 {offset:+} 超出允许范围 ±{MAX_SEARCH_RANGE} sample-pair：\
                 结果不可信（可能读盘错误/pressing 不同），不给出建议"
            ),
        }
    }

    /// `true` = 应映射成 `CalibrationOutcome::NoMatch`（用户换盘/清洁重试可解决）；
    /// `false` = 映射成 `CalibrationOutcome::Failed`（配置/结构/读盘失败）。
    pub fn is_no_match(&self) -> bool {
        matches!(
            self,
            Self::NotInDatabase { .. } | Self::NoMatch { .. } | Self::MultipleMatches { .. }
        )
    }

    /// 映射成 `NoMatchReason`（仅 [`Self::is_no_match`] 为真时有效）。
    pub fn to_no_match_reason(&self) -> NoMatchReason {
        match self {
            Self::NotInDatabase { disc_id } => {
                NoMatchReason::EacReferenceNotInDatabase { disc_id: *disc_id }
            }
            Self::NoMatch { disc_id, entries } => NoMatchReason::EacReferenceNoMatch {
                disc_id: *disc_id,
                entries: *entries,
            },
            Self::MultipleMatches { matches, offsets } => NoMatchReason::EacReferenceAmbiguous {
                matches: *matches,
                offsets: offsets.clone(),
            },
            _ => NoMatchReason::EacReferenceNoMatch {
                disc_id: 0,
                entries: 0,
            },
        }
    }
}

impl std::fmt::Display for EacReferenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message())
    }
}

impl std::error::Error for EacReferenceError {}

/* ─── 数据表（CSV 解析 / 内置 / 覆盖）────────────────────────────────────── */

/// 一条 EAC 参考盘记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceDiscEntry {
    /// 表内序号（0..=910）。
    pub index: u32,
    /// EAC.exe 内的虚拟地址（仅溯源）。
    pub va: u32,
    /// 盘名：**保留 CSV 原文**（EAC 表带前导空格）；展示请用 [`Self::title`] 的
    /// [`ReferenceDiscEntry::display_title`]。
    pub title: String,
    /// freedb/CDDB DiscID（不是 AccurateRip ID）。
    pub disc_id: u32,
    /// 32 B PCM 指纹（保留表中原值）。
    pub fingerprint: [u8; FINGERPRINT_BYTES],
    /// EAN-13 条码（空/全零占位 → `None`）。
    pub ean: Option<String>,
}

impl ReferenceDiscEntry {
    /// 展示用盘名（去掉 EAC 表的前导空格）。
    pub fn display_title(&self) -> &str {
        self.title.trim()
    }
}

/// 数据表来源（日志/UI 溯源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceTableSource {
    /// 编译期内置表。
    Embedded,
    /// 环境变量覆盖的外部 CSV。
    Override(PathBuf),
}

impl ReferenceTableSource {
    /// 协议字符串。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::Override(_) => "override",
        }
    }

    /// 中文展示名。
    pub fn label(&self) -> String {
        match self {
            Self::Embedded => "内置 EAC 911 参考盘表".to_string(),
            Self::Override(path) => format!("外部覆盖表 {}", path.display()),
        }
    }
}

/// EAC 911 参考盘表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceDiscTable {
    entries: Vec<ReferenceDiscEntry>,
    source: ReferenceTableSource,
}

impl ReferenceDiscTable {
    /// 全部条目（按 CSV 顺序）。
    pub fn entries(&self) -> &[ReferenceDiscEntry] {
        &self.entries
    }

    /// 条目数（内置表应为 [`EAC_REFERENCE_TABLE_ROWS`]）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 唯一 DiscID 数（内置表应为 893：911 条中同专辑不同压片）。
    pub fn unique_disc_ids(&self) -> usize {
        let mut ids: Vec<u32> = self.entries.iter().map(|entry| entry.disc_id).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.len()
    }

    /// 数据表来源。
    pub fn source(&self) -> &ReferenceTableSource {
        &self.source
    }

    /// 按 CDDB DiscID 查全部条目（同 ID 多 pressing；按 CSV 顺序）。
    pub fn entries_for(&self, disc_id: u32) -> Vec<&ReferenceDiscEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.disc_id == disc_id)
            .collect()
    }

    /// 构造（测试/内部用；不做 CSV 解析）。
    pub fn from_entries(
        entries: Vec<ReferenceDiscEntry>,
        source: ReferenceTableSource,
    ) -> Result<Self, EacReferenceError> {
        if entries.is_empty() {
            return Err(EacReferenceError::TableEmpty);
        }
        Ok(Self { entries, source })
    }
}

/// RFC4180-lite CSV 记录解析（支持引号字段内的逗号、`""` 转义、CRLF/LF）。
fn parse_csv_records(text: &str) -> Result<Vec<Vec<String>>, EacReferenceError> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut quote_closed = false;
    let mut line = 1usize;
    let mut chars = text.chars().peekable();
    let mut any_field = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                        quote_closed = true;
                    }
                }
                _ => {
                    if ch == '\n' {
                        line += 1;
                    }
                    field.push(ch);
                }
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() && !quote_closed => {
                in_quotes = true;
                any_field = true;
            }
            ',' => {
                record.push(std::mem::take(&mut field));
                any_field = true;
                quote_closed = false;
            }
            '\r' => {
                // CRLF：忽略 \r（字段内容里的 \r 目前数据没有；不静默改成空格）。
            }
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
                any_field = false;
                quote_closed = false;
                line += 1;
            }
            _ => {
                field.push(ch);
                any_field = true;
            }
        }
    }
    if in_quotes {
        return Err(EacReferenceError::TableParse {
            line,
            detail: "引号字段未闭合".to_string(),
        });
    }
    if any_field || !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(record);
    }
    Ok(records)
}

/// 解析 `0x` 前缀十六进制 u32。
fn parse_hex_u32(raw: &str, line: usize, column: &str) -> Result<u32, EacReferenceError> {
    let trimmed = raw.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .ok_or_else(|| EacReferenceError::TableParse {
            line,
            detail: format!("{column} 缺少 0x 前缀：{trimmed:?}"),
        })?;
    u32::from_str_radix(digits, 16).map_err(|error| EacReferenceError::TableParse {
        line,
        detail: format!("{column} 不是合法十六进制 u32（{trimmed:?}：{error}）"),
    })
}

/// 解析十进制 u32。
fn parse_dec_u32(raw: &str, line: usize, column: &str) -> Result<u32, EacReferenceError> {
    raw.trim()
        .parse::<u32>()
        .map_err(|error| EacReferenceError::TableParse {
            line,
            detail: format!("{column} 不是合法十进制 u32（{raw:?}：{error}）"),
        })
}

/// 解析 64 个十六进制字符的 32 B 指纹。
fn parse_fingerprint(raw: &str, line: usize) -> Result<[u8; FINGERPRINT_BYTES], EacReferenceError> {
    let trimmed = raw.trim();
    if trimmed.len() != FINGERPRINT_BYTES * 2 {
        return Err(EacReferenceError::TableParse {
            line,
            detail: format!(
                "pattern_hex 长度应为 {} 个十六进制字符，实际 {}",
                FINGERPRINT_BYTES * 2,
                trimmed.len()
            ),
        });
    }
    let mut fingerprint = [0u8; FINGERPRINT_BYTES];
    for (index, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
        let text = std::str::from_utf8(chunk).map_err(|_| EacReferenceError::TableParse {
            line,
            detail: "pattern_hex 含非法 UTF-8 字符".to_string(),
        })?;
        fingerprint[index] = u8::from_str_radix(text, 16).map_err(|error| {
            EacReferenceError::TableParse {
                line,
                detail: format!("pattern_hex 第 {index} 字节不是合法十六进制（{text:?}：{error}）"),
            }
        })?;
    }
    Ok(fingerprint)
}

/// 解析 EAN-13（空 / 全零占位 → `None`）。
fn parse_ean(raw: &str, line: usize) -> Result<Option<String>, EacReferenceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0000000000000" {
        return Ok(None);
    }
    if trimmed.len() != 13 || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(EacReferenceError::TableParse {
            line,
            detail: format!("extra 不是空/13 位数字 EAN-13：{trimmed:?}"),
        });
    }
    // 全零但长度不同（防御）也视为无码。
    if trimmed.bytes().all(|byte| byte == b'0') {
        return Ok(None);
    }
    Ok(Some(trimmed.to_string()))
}

/// 解析 CSV 文本成参考盘表（纯函数，可离线单测）。
pub fn parse_reference_csv(text: &str) -> Result<ReferenceDiscTable, EacReferenceError> {
    // 剥掉 UTF-8 BOM（U+FEFF）。
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let records = parse_csv_records(text)?;
    let mut iterator = records.into_iter();
    let Some(header) = iterator.next() else {
        return Err(EacReferenceError::TableEmpty);
    };
    let header_ok = header.len() == 6
        && header
            .iter()
            .map(|column| column.trim())
            .eq(["index", "va", "title", "disc_id", "pattern_hex", "extra"]);
    if !header_ok {
        return Err(EacReferenceError::TableParse {
            line: 1,
            detail: format!("表头不符合 index,va,title,disc_id,pattern_hex,extra：{header:?}"),
        });
    }
    let mut entries = Vec::new();
    for (offset, record) in iterator.enumerate() {
        let line = offset + 2;
        // 允许尾随空行（records 解析通常不会产生；防御空记录）。
        if record.len() == 1 && record[0].trim().is_empty() {
            continue;
        }
        if record.len() != 6 {
            return Err(EacReferenceError::TableParse {
                line,
                detail: format!("数据行列数应为 6，实际 {}：{record:?}", record.len()),
            });
        }
        let index = parse_dec_u32(&record[0], line, "index")?;
        let va = parse_hex_u32(&record[1], line, "va")?;
        let title = record[2].clone();
        let disc_id = parse_hex_u32(&record[3], line, "disc_id")?;
        let fingerprint = parse_fingerprint(&record[4], line)?;
        let ean = parse_ean(&record[5], line)?;
        entries.push(ReferenceDiscEntry {
            index,
            va,
            title,
            disc_id,
            fingerprint,
            ean,
        });
    }
    if entries.is_empty() {
        return Err(EacReferenceError::TableEmpty);
    }
    Ok(ReferenceDiscTable {
        entries,
        source: ReferenceTableSource::Embedded,
    })
}

/// 读取并解析外部 CSV 覆盖文件。
pub fn load_table_from_path(path: &Path) -> Result<ReferenceDiscTable, EacReferenceError> {
    let bytes = std::fs::read(path).map_err(|error| EacReferenceError::TableIo {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|error| EacReferenceError::TableParse {
        line: 0,
        detail: format!("文件不是合法 UTF-8：{error}"),
    })?;
    let mut table = parse_reference_csv(text)?;
    table.source = ReferenceTableSource::Override(path.to_path_buf());
    Ok(table)
}

/// 加载内置表（编译期嵌入）。
pub fn load_embedded_table() -> Result<ReferenceDiscTable, EacReferenceError> {
    let text = std::str::from_utf8(EAC_REFERENCE_TABLE_BYTES).map_err(|error| {
        EacReferenceError::TableParse {
            line: 0,
            detail: format!("内置 CSV 不是合法 UTF-8：{error}"),
        }
    })?;
    parse_reference_csv(text)
}

/// 按环境变量覆盖加载表（`BLUSHIFT_EAC_REFERENCE_DISCS`；未设置 → 内置表）。
///
/// 覆盖文件解析失败时返回错误而**不静默回退**内置表（避免用户以为用了新表）。
pub fn load_configured_table() -> Result<ReferenceDiscTable, EacReferenceError> {
    if let Some(raw) = std::env::var_os(EAC_REFERENCE_TABLE_ENV) {
        let path = PathBuf::from(raw);
        return load_table_from_path(&path);
    }
    load_embedded_table()
}

/// 内置 CSV 的 SHA-256（运行时计算；仅用于自检/UI 溯源；无第三方依赖）。
pub fn embedded_table_sha256() -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(EAC_REFERENCE_TABLE_BYTES);
    let mut text = String::with_capacity(64);
    for byte in digest {
        text.push_str(&format!("{byte:02X}"));
    }
    text
}

/* ─── 指纹扫描（纯 CPU）────────────────────────────────────────────────── */

/// 从窗口的 `pair_index` 处取 32 B 指纹（越界 `None`）。
pub fn fingerprint_at(window: &[u8], pair_index: usize) -> Option<&[u8]> {
    let start = pair_index.checked_mul(BYTES_PER_PAIR)?;
    window.get(start..start + FINGERPRINT_BYTES)
}

/// 窗口指纹扫描结果（全部 4 B 对齐命中位置，pair 下标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintScan {
    /// 命中位置的 pair 下标（升序；每个 4 B 步长都检查）。
    pub matches: Vec<usize>,
}

impl FingerprintScan {
    /// 命中处数。
    pub fn len(&self) -> usize {
        self.matches.len()
    }

    /// 是否 0 命中。
    pub fn is_empty(&self) -> bool {
        self.matches.is_empty()
    }

    /// 去重后的候选偏移（按 `pair − zero_pair` 计算；保持命中顺序）。
    pub fn offsets(&self, zero_pair: i32) -> Vec<i32> {
        let mut offsets: Vec<i32> = self
            .matches
            .iter()
            .map(|pair| *pair as i32 - zero_pair)
            .collect();
        offsets.sort_unstable();
        offsets.dedup();
        offsets
    }
}

/// 校验窗口长度（必须正好 94,080 B）。
pub fn validate_window_size(window: &[u8]) -> Result<(), EacReferenceError> {
    if window.len() == EAC_REFERENCE_WINDOW_BYTES {
        Ok(())
    } else {
        Err(EacReferenceError::WindowTruncated {
            expected: EAC_REFERENCE_WINDOW_BYTES,
            actual: window.len(),
        })
    }
}

/// 4 B 步长扫描恰好 94,080 B 的窗口。全零指纹视为零命中。
pub fn scan_fingerprint(
    window: &[u8],
    fingerprint: &[u8; FINGERPRINT_BYTES],
) -> Result<FingerprintScan, EacReferenceError> {
    validate_window_size(window)?;
    let mut matches = Vec::new();
    if *fingerprint == [0; FINGERPRINT_BYTES] {
        return Ok(FingerprintScan { matches });
    }
    let last_pair = EAC_REFERENCE_WINDOW_PAIRS - FINGERPRINT_PAIRS;
    for pair in 0..=last_pair {
        let start = pair * BYTES_PER_PAIR;
        if &window[start..start + FINGERPRINT_BYTES] == fingerprint.as_slice() {
            matches.push(pair);
        }
    }
    Ok(FingerprintScan { matches })
}

/// 单条表记录的匹配结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryMatch {
    /// 表内序号。
    pub entry_index: u32,
    /// 命中处数。
    pub matches: usize,
    /// 去重候选偏移。
    pub offsets: Vec<i32>,
    /// 唯一命中的 pair 下标（恰好 1 处命中时）。
    pub unique_pair: Option<usize>,
}

/// 多条目（同 CDDB ID 不同 pressing）聚合后的匹配结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceMatchOutcome {
    /// 唯一一致命中。
    Unique {
        /// 读偏移（sample-pair）。
        offset: i32,
        /// 指纹 pair 下标。
        pair_index: usize,
        /// 一致命中的表条目数。
        entries_matched: u32,
        /// 参与匹配的表条目总数。
        entries_total: u32,
        /// 32 B 指纹命中处总数（一致条目求和）。
        fingerprint_matches: u32,
    },
    /// 0 命中。
    NoMatch {
        /// 表条目总数。
        entries_total: u32,
    },
    /// 多命中/多条目不·一致（不猜）。
    Ambiguous {
        /// 参与匹配的表条目总数。
        entries_total: u32,
        /// 命中处总数。
        fingerprint_matches: u32,
        /// 去重候选偏移。
        offsets: Vec<i32>,
    },
}

/// 对同 CDDB ID 的全部表条目做指纹匹配并聚合（纯 CPU；窗口须先在别处校验）。
///
/// 规则：
/// - 全零指纹计入条目总数，贡献零个命中。
/// - 任一条目出现多处命中 → `Ambiguous`（周期音频/静音，不猜）；
/// - 多条条目各自唯一命中但偏移不同 → `Ambiguous`（pressing/基准冲突，不猜）；
/// - 至少一条条目唯一命中、且所有唯一命中偏移一致 → `Unique`（其余压片不命中不冲突）；
/// - 全部 0 命中 → `NoMatch`。
pub fn match_entries(
    entries: &[&ReferenceDiscEntry],
    window: &[u8],
    zero_pair: i32,
) -> Result<ReferenceMatchOutcome, EacReferenceError> {
    validate_window_size(window)?;
    let entries_total = entries.len() as u32;
    let mut entry_matches: Vec<EntryMatch> = Vec::with_capacity(entries.len());
    for entry in entries {
        let scan = scan_fingerprint(window, &entry.fingerprint)?;
        entry_matches.push(EntryMatch {
            entry_index: entry.index,
            matches: scan.len(),
            offsets: scan.offsets(zero_pair),
            unique_pair: scan.matches.first().copied().filter(|_| scan.len() == 1),
        });
    }
    let total_hits: usize = entry_matches.iter().map(|entry| entry.matches).sum();
    if entry_matches.iter().any(|entry| entry.matches > 1) {
        let mut offsets: Vec<i32> = entry_matches
            .iter()
            .flat_map(|entry| entry.offsets.iter().copied())
            .collect();
        offsets.sort_unstable();
        offsets.dedup();
        return Ok(ReferenceMatchOutcome::Ambiguous {
            entries_total,
            fingerprint_matches: total_hits as u32,
            offsets,
        });
    }
    let unique: Vec<&EntryMatch> = entry_matches
        .iter()
        .filter(|entry| entry.matches == 1)
        .collect();
    if unique.is_empty() {
        return Ok(ReferenceMatchOutcome::NoMatch { entries_total });
    }
    let mut offsets: Vec<i32> = unique.iter().map(|entry| entry.offsets[0]).collect();
    offsets.sort_unstable();
    offsets.dedup();
    if offsets.len() != 1 {
        return Ok(ReferenceMatchOutcome::Ambiguous {
            entries_total,
            fingerprint_matches: total_hits as u32,
            offsets,
        });
    }
    let offset = offsets[0];
    let pair_index = unique[0]
        .unique_pair
        .expect("matches == 1 必有 unique_pair");
    Ok(ReferenceMatchOutcome::Unique {
        offset,
        pair_index,
        entries_matched: unique.len() as u32,
        entries_total,
        fingerprint_matches: total_hits as u32,
    })
}

/* ─── 读取计划（绝对 LBA → 音轨切片）────────────────────────────────────── */

/// 覆盖参考段的一条音轨切片。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceSlice {
    /// TOC 轨道号。
    pub track_number: u8,
    /// 该轨起始绝对 LBA。
    pub track_start_lba: u32,
    /// 该轨总帧数（与 cyanrip `-l` 输出 PCM 对齐）。
    pub track_frames: u32,
    /// 切片在该轨 PCM 内的字节偏移。
    pub byte_offset: usize,
    /// 切片字节数。
    pub byte_len: usize,
}

/// 参考段读取计划（1–2 条音轨；跨轨时按 TOC 顺序拼接）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceReadPlan {
    /// 切片（按 TOC 顺序）。
    pub slices: Vec<ReferenceSlice>,
    /// 需要交给后端读取的轨道号（去重，按顺序）。
    pub tracks: Vec<u8>,
}

impl ReferenceReadPlan {
    /// 需要读取的总字节数（必须等于 [`EAC_REFERENCE_WINDOW_BYTES`]）。
    pub fn total_bytes(&self) -> usize {
        self.slices.iter().map(|slice| slice.byte_len).sum()
    }
}

/// 计算参考段读取计划：找出覆盖 `[0x1B1F3, +40)` 的音轨切片并预检。
///
/// 预检（失败即明确错误，不读盘）：
/// - 盘必须有音频轨，且参考段完整落在音频区（`audio_leadout_lba`）内；
/// - 参考段跨轨时各切片必须**连续覆盖**整个 94,080 B（中间夹数据轨/gap/参考段在
///   音轨 pregap 之外都会被拒绝）；
/// - 切片必须完整落在所选轨 PCM 内。
pub fn plan_reference_read(toc: &Toc) -> Result<ReferenceReadPlan, EacReferenceError> {
    if toc.audio_track_count() == 0 {
        return Err(EacReferenceError::NoAudioTracks);
    }
    let audio_leadout = toc.audio_leadout_lba().ok_or_else(|| {
        EacReferenceError::WindowOutOfRange {
            detail: "TOC 缺少尾随数据轨的会话边界证据，无法确定音频区 lead-out".to_string(),
        }
    })?;
    let start = EAC_REFERENCE_START_LBA;
    let end = start
        .checked_add(EAC_REFERENCE_SECTOR_COUNT)
        .ok_or_else(|| EacReferenceError::WindowOutOfRange {
            detail: "参考段 LBA 溢出".to_string(),
        })?;
    if end > audio_leadout {
        return Err(EacReferenceError::WindowOutOfRange {
            detail: format!(
                "参考段结束 LBA {end} 超过音频区 lead-out {audio_leadout}（盘长不足）"
            ),
        });
    }

    let mut slices = Vec::new();
    for (index, track) in toc.tracks().iter().enumerate() {
        if !track.kind.is_audio() {
            continue;
        }
        let Some(frames) = toc.audio_track_length_frames(index) else {
            continue;
        };
        if frames == 0 {
            continue;
        }
        let track_end = track
            .start_lba
            .checked_add(frames)
            .ok_or_else(|| EacReferenceError::WindowOutOfRange {
                detail: format!("轨道 {} 长度溢出", track.number),
            })?;
        let overlap_start = track.start_lba.max(start);
        let overlap_end = track_end.min(end);
        if overlap_start >= overlap_end {
            continue;
        }
        let byte_offset = (overlap_start - track.start_lba) as usize * BYTES_PER_SECTOR;
        let byte_len = (overlap_end - overlap_start) as usize * BYTES_PER_SECTOR;
        let expected_frames = frames as usize * BYTES_PER_SECTOR;
        if byte_offset + byte_len > expected_frames {
            return Err(EacReferenceError::WindowOutOfRange {
                detail: format!(
                    "轨道 {} 切片 [{byte_offset}, {}] 超出该轨 PCM（{expected_frames} 字节）",
                    track.number,
                    byte_offset + byte_len
                ),
            });
        }
        slices.push(ReferenceSlice {
            track_number: track.number,
            track_start_lba: track.start_lba,
            track_frames: frames,
            byte_offset,
            byte_len,
        });
    }
    let total: usize = slices.iter().map(|slice| slice.byte_len).sum();
    if total != EAC_REFERENCE_WINDOW_BYTES {
        return Err(EacReferenceError::WindowOutOfRange {
            detail: format!(
                "参考段 {start}..{end} 未被连续音频轨完整覆盖（覆盖 {total}/{EAC_REFERENCE_WINDOW_BYTES} 字节）：可能跨数据轨/gap/参考段在音轨预间隔中"
            ),
        });
    }
    if slices.is_empty() {
        return Err(EacReferenceError::NoAudioTracks);
    }
    let mut tracks: Vec<u8> = Vec::new();
    for slice in &slices {
        if tracks.last() != Some(&slice.track_number) {
            tracks.push(slice.track_number);
        }
    }
    Ok(ReferenceReadPlan { slices, tracks })
}

/// 某个切片在当前轨 PCM 里真正能取到的字节数（用于 `WindowTruncated.actual`）。
fn available_slice_bytes(
    slice: &ReferenceSlice,
    track: &crate::cd::backend::CapturedTrack,
) -> usize {
    track
        .pcm_le_bytes
        .len()
        .saturating_sub(slice.byte_offset)
        .min(slice.byte_len)
}

/// 把读到的各轨 PCM 按绝对 LBA 切片拼成 94,080 B 参考窗口。
///
/// 严格校验：选中轨必须都返回；每轨 PCM 长度必须 = 该轨帧数 × 2352（与 cyanrip
/// `-l` 输出契约一致）；切片必须完整可读。任何不符 → [`EacReferenceError::WindowTruncated`]，
/// 其中 `actual` 是**真正能拼出的字节数**（已拼接部分 + 本切片可取到的部分）。
pub fn assemble_reference_window(
    plan: &ReferenceReadPlan,
    captured: &CapturedDisc,
) -> Result<Vec<u8>, EacReferenceError> {
    let mut window = Vec::with_capacity(EAC_REFERENCE_WINDOW_BYTES);
    for slice in &plan.slices {
        let Some(track) = captured.tracks.iter().find(|track| track.number == slice.track_number)
        else {
            return Err(EacReferenceError::WindowTruncated {
                expected: EAC_REFERENCE_WINDOW_BYTES,
                actual: window.len(),
            });
        };
        let expected = slice.track_frames as usize * BYTES_PER_SECTOR;
        let actual = window.len() + available_slice_bytes(slice, track);
        if track.pcm_le_bytes.len() != expected {
            return Err(EacReferenceError::WindowTruncated {
                expected: EAC_REFERENCE_WINDOW_BYTES,
                actual,
            });
        }
        let end = slice.byte_offset + slice.byte_len;
        let bytes = track
            .pcm_le_bytes
            .get(slice.byte_offset..end)
            .ok_or(EacReferenceError::WindowTruncated {
                expected: EAC_REFERENCE_WINDOW_BYTES,
                actual,
            })?;
        window.extend_from_slice(bytes);
    }
    validate_window_size(&window)?;
    Ok(window)
}

/* ─── 读取注入（生产 = cyanrip；单测 = fake）──────────────────────────────── */

/// 参考段 PCM 读取器（生产 = cyanrip 只读选中轨；单测 = 合成 PCM）。
///
/// 契约：返回的每条选中轨 PCM 必须与 TOC 音轨帧数一致（`frames × 2352` 字节），
/// **不含**任何读偏移校正（`settings.read_offset` 必须为 0 由调用方保证）。
pub trait ReferenceSectorReader {
    /// 读取 `tracks`（TOC 轨道号列表）的原始 PCM。
    fn read_tracks(
        &mut self,
        drive: &str,
        toc: &Toc,
        tracks: &[u8],
        settings: &ReadSettings,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError>;
}

/// 生产实现：复用 R94 cyanrip 校准读取器思路（`-l` 只读选中轨 + FLAC→WAV 解码）。
///
/// 与 [`crate::cd::calibrate::CyanripCalibrationReader`] 等价；单独实现是为了让 EAC
/// 参考盘路径拥有独立 trait/可替换边界（未来如实现 SPTI 路径 B 可直接替换）。
pub struct CyanripReferenceSectorReader {
    /// `cyanrip.exe`。
    pub cyanrip: PathBuf,
    /// bundled `flac.exe`（cyanrip `-o flac` 产物解码用）。
    pub flac: PathBuf,
}

impl ReferenceSectorReader for CyanripReferenceSectorReader {
    fn read_tracks(
        &mut self,
        drive: &str,
        toc: &Toc,
        tracks: &[u8],
        settings: &ReadSettings,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError> {
        let mut backend = crate::cd::cyanrip::CyanripBackend::new(self.cyanrip.clone())
            .with_flac_executable(self.flac.clone())
            .with_track_selection(tracks.to_vec())
            // R125：EAC 参考盘校准读盘的 cyanrip 同样登记（kind=CdCalibration）。
            .with_owned_child(
                drive.chars().next(),
                crate::child_registry::ChildKind::CdCalibration,
                None,
            );
        backend.read_disc(drive, toc, settings, progress, is_cancelled)
    }
}

/* ─── 运行流程（注入式，可离线单测）──────────────────────────────────────── */

/// EAC 参考盘校准输入。
pub struct EacReferenceInput<'a> {
    /// 盘符（大写字母）。
    pub drive: char,
    /// 已探测/校验的 TOC。
    pub toc: &'a Toc,
    /// 光驱身份（持久化匹配；探测失败可为 `None`）。
    pub identity: Option<&'a DriveIdentity>,
    /// 用户输入的参考盘名称（**表命中时以表内标题为准**，此字段仅记录用户原始输入）。
    pub reference_disc: Option<&'a str>,
    /// 复用 R94 校准选项（`timeout` 生效；`range/max_tracks/verify_full_track` 在
    /// EAC 路径里含义不同：`verify_full_track` 映射为是否做重复读稳定校验）。
    pub options: &'a CalibrationOptions,
    /// EAC 参考盘配置（零点/重复读/交叉验证/预置提示）。
    pub config: &'a EacReferenceConfig,
}

/// 从配置 + 选项推导总读取次数（1/2）。
///
/// [`CalibrationOptions::verify_full_track`] 在 EAC 路径里的含义是「是否做重复读
/// 稳定校验」（见 [`EacReferenceInput`] 文档；命令层也用它映射
/// `stability_reads`）：关闭时**强制只读 1 次**（绝不偷偷多读一遍）；开启时按
/// [`EacReferenceConfig::stability_reads`] 的 1/2 执行。
fn configured_stability_reads(input: &EacReferenceInput<'_>) -> u8 {
    if !input.options.verify_full_track {
        return 1;
    }
    input.config.stability_reads.clamp(1, 2)
}

/// 构造 EAC 参考盘报告（早期返回也带完整基础字段）。
fn make_report(
    input: &EacReferenceInput<'_>,
    outcome: CalibrationOutcome,
    evidence: Option<EacReferenceEvidence>,
    warnings: Vec<String>,
    tracks_used: Vec<u8>,
    elapsed_ms: u64,
) -> CalibrationReport {
    let reference_disc = evidence
        .as_ref()
        .and_then(|evidence| evidence.title.clone())
        .or_else(|| {
            input
                .reference_disc
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        });
    CalibrationReport {
        drive: input.drive,
        identity: input.identity.cloned(),
        reference_disc,
        ids: None,
        db_records: evidence
            .as_ref()
            .map(|evidence| evidence.entries_total as usize)
            .unwrap_or(0),
        db_max_confidence: 0,
        tracks_used,
        searched_range: 0,
        outcome,
        warnings,
        elapsed_ms,
        method: CalibrationMethod::EacReference,
        eac_reference: evidence,
    }
}

/// 运行一次 EAC 参考盘离线校准（不写设置、不自动应用；完全依赖注入）。
pub fn run_eac_reference_calibration(
    input: &EacReferenceInput<'_>,
    table: &ReferenceDiscTable,
    reader: &mut dyn ReferenceSectorReader,
    clock: &dyn CalibrationClock,
    user_cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(CalibrationProgress),
) -> CalibrationReport {
    let started_ms = clock.now_ms();
    let timeout_ms = input.options.timeout.as_millis().min(u64::MAX as u128) as u64;
    let mut warnings: Vec<String> = vec![EXPERIMENTAL_RISK_NOTE.to_string()];
    warnings.extend(input.config.setup_warnings.iter().cloned());
    let mut tracks_used: Vec<u8> = Vec::new();

    macro_rules! elapsed {
        () => {
            clock.now_ms().saturating_sub(started_ms)
        };
    }
    macro_rules! report {
        ($outcome:expr, $evidence:expr) => {
            make_report(
                input,
                $outcome,
                $evidence,
                warnings.clone(),
                tracks_used.clone(),
                elapsed!(),
            )
        };
    }
    macro_rules! abort_kind {
        () => {{
            if user_cancel() {
                Some(CalibrationOutcome::Cancelled)
            } else if elapsed!() >= timeout_ms {
                Some(CalibrationOutcome::TimedOut)
            } else {
                None
            }
        }};
    }
    macro_rules! fail {
        ($error:expr) => {{
            let error: EacReferenceError = $error;
            if error.is_no_match() {
                report!(CalibrationOutcome::NoMatch(error.to_no_match_reason()), None)
            } else {
                report!(
                    CalibrationOutcome::Failed {
                        code: error.code(),
                        message: error.message(),
                    },
                    None
                )
            }
        }};
    }

    // 0) 选项/配置校验（与 R94 同口径错误码，便于前端复用错误分类）。
    if let Err(error) = input.options.validate() {
        return report!(
            CalibrationOutcome::Failed {
                code: "CD_CAL_INVALID_OPTIONS",
                message: error.to_string(),
            },
            None
        );
    }
    if timeout_ms < MIN_TIMEOUT_MS || timeout_ms > MAX_TIMEOUT_MS {
        return report!(
            CalibrationOutcome::Failed {
                code: "CD_CAL_INVALID_OPTIONS",
                message: format!(
                    "总时限 {timeout_ms} ms 非法：只接受 {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS} ms"
                ),
            },
            None
        );
    }
    if let Err(error) = validate_zero_pair(input.config.reference_zero_pair) {
        return fail!(error);
    }
    if table.is_empty() {
        return fail!(EacReferenceError::TableEmpty);
    }
    if input.toc.audio_track_count() == 0 {
        return report!(
            CalibrationOutcome::NoMatch(NoMatchReason::NoAudioTracks),
            None
        );
    }
    if let Some(outcome) = abort_kind!() {
        return report!(outcome, None);
    }

    // 1) CDDB DiscID → 911 表查询。
    progress(CalibrationProgress::new(
        CalibrationPhase::Preparing,
        5.0,
        "计算 CDDB DiscID 并查询 EAC 911 参考盘表（离线）…",
    ));
    let disc_id = match cddb_id(input.toc) {
        Ok(disc_id) => disc_id,
        Err(error) => {
            return fail!(EacReferenceError::InvalidToc {
                detail: error.to_string(),
            });
        }
    };
    let entries = table.entries_for(disc_id);
    let entries_total = entries.len() as u32;
    if entries.is_empty() {
        return fail!(EacReferenceError::NotInDatabase { disc_id });
    }
    warnings.push(format!(
        "EAC 参考盘表命中：CDDB DiscID 0x{disc_id:08X}，{entries_total} 条记录（{}）",
        table.source().label()
    ));
    // 表内标题（展示/持久化用；保留首个记录标题）。
    let table_title = entries[0].display_title().to_string();
    macro_rules! evidence {
        ($stability_verified:expr, $reads:expr) => {
            EacReferenceEvidence {
                disc_id,
                title: Some(table_title.clone()),
                table_source: table.source().as_str().to_string(),
                entries_total,
                entries_matched: 0,
                fingerprint_matches: 0,
                pair_index: 0,
                reference_zero_pair: input.config.reference_zero_pair,
                stability_reads: $reads,
                stability_verified: $stability_verified,
                cross_check_offset: input.config.known_offset.map(|known| known.offset),
                cross_check_source: input.config.known_offset.map(|known| known.source),
                cross_check_consistent: false,
                tentative: true,
            }
        };
    }

    // 2) 读取计划（绝对 LBA → 音轨切片；预检不读盘）。
    let total_reads = configured_stability_reads(input);
    let plan = match plan_reference_read(input.toc) {
        Ok(plan) => plan,
        Err(error) => {
            if error.is_no_match() {
                return report!(
                    CalibrationOutcome::NoMatch(error.to_no_match_reason()),
                    Some(evidence!(false, total_reads))
                );
            }
            return report!(
                CalibrationOutcome::Failed {
                    code: error.code(),
                    message: error.message(),
                },
                Some(evidence!(false, total_reads))
            );
        }
    };
    tracks_used = plan.tracks.clone();
    let device = crate::cd::calibrate::device_arg(input.drive);
    let read_settings = calibration_read_settings(0);

    // 3) 读取 1–2 次（每次重新读盘做稳定性校验；不并发）。
    progress(CalibrationProgress::new(
        CalibrationPhase::Reading,
        15.0,
        format!(
            "以偏移 0 读取参考段所在 {} 条音轨（LBA {} 起 {} 扇区；总时限 ≤{}s）…",
            plan.tracks.len(),
            EAC_REFERENCE_START_LBA,
            EAC_REFERENCE_SECTOR_COUNT,
            input.options.timeout.as_secs()
        ),
    ));
    let mut windows: Vec<Vec<u8>> = Vec::with_capacity(total_reads as usize);
    for read_index in 0..total_reads {
        if let Some(outcome) = abort_kind!() {
            return report!(outcome, Some(evidence!(false, read_index)));
        }
        if read_index > 0 {
            progress(CalibrationProgress::new(
                CalibrationPhase::Verifying,
                70.0,
                format!("重复读参考段做稳定校验（第 {}/{total_reads} 次）…", read_index + 1),
            ));
        }
        let mut reading_progress = |rip: RipProgress| {
            progress(
                CalibrationProgress::new(
                    CalibrationPhase::Reading,
                    20.0 + rip.percent() * 0.4,
                    format!(
                        "读取参考盘轨道 {}（{}/{} 帧，错误 {}）",
                        rip.track_number, rip.frames_read, rip.frames_total, rip.errors
                    ),
                )
                .with_track(rip.track_number),
            );
        };
        let captured = reader.read_tracks(
            &device,
            input.toc,
            &plan.tracks,
            &read_settings,
            &mut reading_progress,
            &(|| user_cancel() || clock.now_ms().saturating_sub(started_ms) >= timeout_ms),
        );
        let captured = match captured {
            Ok(captured) => captured,
            Err(error) => {
                let outcome = match error.kind {
                    BackendErrorKind::Cancelled => {
                        if user_cancel() {
                            CalibrationOutcome::Cancelled
                        } else if elapsed!() >= timeout_ms {
                            CalibrationOutcome::TimedOut
                        } else {
                            CalibrationOutcome::Failed {
                                code: "EAC_REF_READ_FAILED",
                                message: format!("读盘被中止（未说明原因）：{}", error.message),
                            }
                        }
                    }
                    _ => CalibrationOutcome::Failed {
                        code: "EAC_REF_READ_FAILED",
                        message: format!(
                            "以偏移 0 读取参考段所在音轨失败：{}",
                            error.message
                        ),
                    },
                };
                return report!(outcome, Some(evidence!(false, read_index)));
            }
        };
        if captured.total_errors() > 0 {
            warnings.push(format!(
                "参考段读取出现 {} 个未修正错误：指纹命中可能不可靠，请清洁光盘后重试",
                captured.total_errors()
            ));
        }
        match assemble_reference_window(&plan, &captured) {
            Ok(window) => windows.push(window),
            Err(error) => {
                return report!(
                    CalibrationOutcome::Failed {
                        code: error.code(),
                        message: error.message(),
                    },
                    Some(evidence!(false, read_index))
                );
            }
        }
    }
    if let Some(outcome) = abort_kind!() {
        return report!(outcome, Some(evidence!(false, total_reads)));
    }

    // 4) 指纹扫描 + 多 pressing 聚合。
    progress(CalibrationProgress::new(
        CalibrationPhase::Analyzing,
        78.0,
        format!(
            "在 94,080 B 参考窗口内扫描 32 B 指纹（{} 条表记录，零点 pair {}）…",
            entries_total, input.config.reference_zero_pair
        ),
    ));
    let mut read_matches = match windows
        .iter()
        .map(|window| match_entries(&entries, window, input.config.reference_zero_pair))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(read_matches) => read_matches,
        Err(error) => {
            return report!(
                CalibrationOutcome::Failed {
                    code: error.code(),
                    message: error.message(),
                },
                Some(evidence!(false, total_reads))
            );
        }
    };
    // 报告首个歧义窗口的实测命中数和候选偏移。
    if let Some(ReferenceMatchOutcome::Ambiguous {
        fingerprint_matches,
        offsets,
        ..
    }) = read_matches
        .iter()
        .find(|outcome| matches!(outcome, ReferenceMatchOutcome::Ambiguous { .. }))
    {
        return report!(
            CalibrationOutcome::NoMatch(NoMatchReason::EacReferenceAmbiguous {
                matches: *fingerprint_matches as usize,
                offsets: offsets.clone(),
            }),
            Some(evidence!(false, total_reads))
        );
    }
    if let [first, second] = read_matches.as_slice() {
        let unique_offset = |outcome: &ReferenceMatchOutcome| match outcome {
            ReferenceMatchOutcome::Unique { offset, .. } => Some(*offset),
            _ => None,
        };
        let (first, second) = (unique_offset(first), unique_offset(second));
        if first != second {
            let describe = |offset: Option<i32>| match offset {
                Some(offset) => format!("读到偏移 {offset:+}"),
                None => "指纹 0 命中".to_string(),
            };
            let error = EacReferenceError::Unstable {
                detail: format!("第 1 次{}，第 2 次{}", describe(first), describe(second)),
            };
            return report!(
                CalibrationOutcome::Failed {
                    code: error.code(),
                    message: error.message(),
                },
                Some(evidence!(false, total_reads))
            );
        }
    }
    let Some(ReferenceMatchOutcome::Unique {
        offset,
        pair_index,
        entries_matched,
        fingerprint_matches,
        ..
    }) = read_matches.pop()
    else {
        return report!(
            CalibrationOutcome::NoMatch(NoMatchReason::EacReferenceNoMatch {
                disc_id,
                entries: entries_total as usize,
            }),
            Some(evidence!(false, total_reads))
        );
    };
    if offset.unsigned_abs() > MAX_SEARCH_RANGE {
        let error = EacReferenceError::OffsetOutOfRange { offset };
        return report!(
            CalibrationOutcome::Failed {
                code: error.code(),
                message: error.message(),
            },
            Some(evidence!(false, total_reads))
        );
    }
    let pair_index = u32::try_from(pair_index).unwrap_or(u32::MAX);
    let stability_verified = total_reads >= 2;

    // 5) 交叉验证（DriveOffsets 表 / AR 校准记录）→ tentative 或 verified。
    let mut suggestion = OffsetSuggestion {
        offset,
        confidence: 0,
        tracks_confirmed: u8::try_from(entries_matched).unwrap_or(u8::MAX),
        tracks_total: u8::try_from(entries_total).unwrap_or(u8::MAX),
        ar_full_track_verified: false,
        hits: Vec::new(),
        verified_records: Vec::new(),
        warnings: Vec::new(),
        method: CalibrationMethod::EacReference,
        eac_fingerprint_matches: Some(fingerprint_matches),
    };
    let mut cross_check_consistent = false;
    let mut tentative = true;
    if let Some(known) = input.config.known_offset {
        let difference = offset - known.offset;
        if difference.unsigned_abs() as i32 <= KNOWN_OFFSET_TOLERANCE_PAIRS {
            cross_check_consistent = true;
            tentative = false;
            warnings.push(format!(
                "EAC 参考盘校准 {:+} 与已知偏移 {:+}（{}）一致（容差 ±{KNOWN_OFFSET_TOLERANCE_PAIRS}）：标记为已验证",
                offset,
                known.offset,
                known.source.label(),
            ));
        } else {
            warnings.push(format!(
                "参考盘校准与已知表不一致：EAC 参考盘测得 {offset:+}，{} 给出 {:+}（差 {} sample-pair，超过容差 ±{KNOWN_OFFSET_TOLERANCE_PAIRS}）。\
                 这可能是表内指纹含作者驱动器偏移/不同 pressing/零点假设（当前 pair 零点 {}）不合适；\
                 本结果标记为 tentative（未验证）、不自动作为已验证建议，请先真机复核或改用 AR 校准，不要据此判断盘片/驱动有问题",
                known.source.label(),
                known.offset,
                difference,
                input.config.reference_zero_pair
            ));
            suggestion.warnings.push(format!(
                "与 {} 的已知偏移 {:+} 不一致（差 {}）：要求用户真机确认后再应用",
                known.source.label(),
                known.offset,
                difference
            ));
        }
    } else {
        warnings.push(format!(
            "无法交叉验证：官方 DriveOffsets 表未命中且没有 AR 参考盘校准记录。EAC 参考盘校准为 tentative（未验证）——\
             零点 pair {} 假设与表内指纹的采集条件（作者驱动器偏移/pressing）均未用实体参考盘闭合；\
             建议先与 DriveOffsets/AR 校准交叉验证后再应用",
            input.config.reference_zero_pair
        ));
        suggestion
            .warnings
            .push("无可用的 DriveOffsets/AR 校准记录做交叉验证：结果为 tentative（未验证）".to_string());
    }
    if let Some(warning) = crate::cd::offset_search::paranoia_offset_warning(offset) {
        // R111：该提示已改为准确表述（cyanrip 应用层窗口 / 末轨末尾可能静音 / AR 不受影响）。
        suggestion.warnings.push(warning.clone());
        warnings.push(warning);
    }

    progress(CalibrationProgress::new(
        CalibrationPhase::Done,
        100.0,
        format!(
            "EAC 参考盘指纹唯一命中：读偏移 {offset:+}（pair {pair_index}，0x{disc_id:08X}）{}",
            if tentative { "，tentative（未验证）" } else { "" }
        ),
    ));
    let mut evidence = evidence!(stability_verified, total_reads);
    evidence.entries_matched = entries_matched;
    evidence.fingerprint_matches = fingerprint_matches;
    evidence.pair_index = pair_index;
    evidence.cross_check_consistent = cross_check_consistent;
    evidence.tentative = tentative;
    suggestion.confidence = if tentative { 0 } else { 1 };
    report!(CalibrationOutcome::Unique(suggestion), Some(evidence))
}

/* ─── 证据（持久化/日志/UI 展示）────────────────────────────────────────── */

/// EAC 参考盘校准证据（报告/DTO/日志展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EacReferenceEvidence {
    /// 命中的 CDDB DiscID。
    pub disc_id: u32,
    /// 表内参考盘标题（展示用；trim 后）。
    pub title: Option<String>,
    /// 数据表来源：`embedded` / `override`。
    pub table_source: String,
    /// 该 DiscID 在表内的记录数（同专辑不同 pressing）。
    pub entries_total: u32,
    /// 指纹唯一命中的记录数。
    pub entries_matched: u32,
    /// 32 B 指纹在窗口内的命中处数。
    pub fingerprint_matches: u32,
    /// 指纹命中的窗口 pair 下标。
    pub pair_index: u32,
    /// 本次使用的零点（pair 下标）。
    pub reference_zero_pair: i32,
    /// 实际读取次数（1/2）。
    pub stability_reads: u8,
    /// 重复读稳定校验是否通过（仅 `stability_reads >= 2` 为 true）。
    pub stability_verified: bool,
    /// 交叉验证的已知偏移（如 DriveOffsets 表值）。
    pub cross_check_offset: Option<i32>,
    /// 交叉验证来源。
    pub cross_check_source: Option<KnownOffsetSource>,
    /// 是否与已知偏移一致（容差内）。
    pub cross_check_consistent: bool,
    /// 是否 tentative（未验证：无交叉验证或与已知值不一致）。
    pub tentative: bool,
}

impl EacReferenceEvidence {
    /// 一行中文摘要（结果/日志用）。
    pub fn summary_line(&self) -> String {
        let mut text = format!(
            "EAC 参考盘校准：CDDB 0x{:08X}（{}，{} 条记录）· 32 B 指纹命中 {} 处 · pair {} / 零点 {}",
            self.disc_id,
            self.title.as_deref().unwrap_or("<未知标题>"),
            self.entries_total,
            self.fingerprint_matches,
            self.pair_index,
            self.reference_zero_pair
        );
        if self.stability_verified {
            text.push_str(" · 重复读一致");
        } else {
            text.push_str(" · 未做重复读校验");
        }
        if self.tentative {
            text.push_str(" · tentative（未验证）");
        }
        text
    }
}

/// 供命令层使用的只读辅助：`KnownOffset` 构造。
pub fn known_offset(offset: i32, source: KnownOffsetSource) -> KnownOffset {
    KnownOffset { offset, source }
}

/// 生产读取设置（复用 R94 校准口径：偏移 0 / paranoia 3 / **默认不 overread**
/// （R226；可用 `BLUSHIFT_CD_OVERREAD=1` 显式开启）/ 不抓 HTOA）。
pub fn reference_read_settings() -> ReadSettings {
    calibration_read_settings(0)
}

/// 读取计划是否完全落在音频区（命令层/UI 预检用）。
pub fn check_reference_readable(toc: &Toc) -> Result<ReferenceReadPlan, EacReferenceError> {
    plan_reference_read(toc)
}
