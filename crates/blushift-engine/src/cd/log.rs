//! EAC 风格文本日志 + JSON sidecar。
//!
//! ## 设计原则
//!
//! - **不伪造 EAC 的 `==== Log checksum ====`**：EAC 的校验算法未公开，我们生成
//!   自有 log，并在末尾写 `SHA256(log body) = <hex>`（对之前全部 UTF-8 文本、
//!   含换行计算），任何脚本都能复算验证（[`verify_log_checksum`]）。
//! - 文本是给人看的兼容格式（hbcl / CUETools 等工具大致可读），**不是** EAC 官方
//!   格式；JSON sidecar（[`RipLog::render_json`]）才是机器可读的权威结果。
//! - 所有字段来自调用方已完成的抓轨结果；本模块不做任何网络/光驱访问。
//!
//! ## 内容
//!
//! 头部（工具/时间/ID）、驱动器与读取参数、逐轨 TOC、逐轨 CRC/AR/CTDB 结果、
//! 输出文件 SHA-256 清单、汇总行。SHA-256 实现内联在本文件（Cargo.toml 未加
//! `sha2` 依赖；`sha1` 只用于 DiscID）。
//!
//! ## R103 上游字段对齐（行为/字段事实，未复制上游代码）
//!
//! 仓库整体 GPL-3.0-or-later（`LICENSE`/`NOTICE`），与以下上游兼容；本文件只按
//! **EAC 日志字段事实**补齐缺失字段，不复制实现：
//!
//! - whipper（GPL-3.0-or-later）`whipper/result/logger.py:193-259`：EAC 风格
//!   `Track quality` / `Test CRC` / `Copy CRC` / `Pre-emphasis` 字段与
//!   `SHA-256 hash:` 自校验行语义（本文件用 `SHA256(log body) = ...` 等价实现，
//!   不伪造 EAC 私有校验算法）；
//! - whipper（GPL-3.0+）`whipper/program/cdparanoia.py:180-196`：
//!   `track quality = min(2·frames/reads, 1)` 的「最少读取量/实际读取量」结构；
//!   本产品用 cyanrip `-Z` 的完整读取轮数代入（`100 × min((N+1)/passes, 1)`），
//!   见 [`crate::cd::backend::RepeatReadVerification::track_quality_percent`]；
//! - CUETools（GPL-2.0+）`CUETools.Processor/CUESheetLogWriter.cs:88-99,101-261`：
//!   `Null samples used in CRC calculations`、`Delete leading and trailing silent
//!   blocks`、逐轨字段顺序（字段事实）；
//! - CUETools `CUETools.AccurateRip/AccurateRip.cs:1036-1134`：AR 多偏移报告
//!   `Offsetted by N` / `all offset(s)` 语义（本产品未实现偏移搜索，log/警告里
//!   明确标注「未执行 ±2939 samples 偏移搜索」，不当成坏 rip 证据）；
//! - fre:ac（GPL-2.0+）`components/verifier/accuraterip/algorithm.cpp:45-84`：
//!   AR v1/v2 首/末轨跳过 5 扇区（本仓库 `cd/crc.rs` 既有实现已逐行核对一致）。

use std::fmt;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::cd::toc::{Toc, frames_to_millis};

/// JSON sidecar 的当前 schema 版本。
pub const LOG_SCHEMA_VERSION: u32 = 1;

/// 文本 log 校验行前缀（行内为整个 body 的 SHA-256 十六进制）。
pub const LOG_CHECKSUM_PREFIX: &str = "SHA256(log body) = ";

/// 音频 CD Track 1 的标准 lead-in pregap（2 秒 = 150 帧）。
const TRACK_ONE_LEADIN_FRAMES: u32 = 150;

fn default_schema_version() -> u32 {
    LOG_SCHEMA_VERSION
}

/// R95：`ReadModeLog::attempts` 的向后兼容默认值（旧 sidecar 无该字段 = 只读了一次）。
fn default_one_u8() -> u8 {
    1
}

/// R96：`ReadModeLog::repeat_rips` 的向后兼容默认值（旧 sidecar 无该字段 = 产品默认 2）。
///
/// 注意：这是**反序列化缺省**；`0`（R225 禁用 `-Z` 单遍读取）是正常值，不会被改写。
fn default_repeat_rips() -> u8 {
    2
}

/// 向后兼容默认值：旧 JSON sidecar 无 `matches_copy_crc` 时按 `true`（不做额外指控）。
fn default_true() -> bool {
    true
}

/// serde：`false` 不写出（旧 sidecar 缺字段反序列化为 `false`；普通错误输出不变）。
fn is_false(value: &bool) -> bool {
    !*value
}

/// 工具信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// 工具名（如 `Blushift`）。
    pub name: String,
    /// 版本（如 `0.1.0`）。
    pub version: String,
}

/// 读偏移来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffsetSource {
    /// 官方 DriveOffsets 表自动匹配（附提交次数）。
    AccurateRipTable,
    /// 用户手动覆盖。
    UserOverride,
    /// 用已知 AccurateRip 数据自动校准。
    DriveCalibration,
    /// 未匹配到，回退默认 0（**不精确**，log 中明确标注）。
    DefaultZero,
}

impl OffsetSource {
    /// 写进 log 的说明文本。
    pub fn label(self) -> &'static str {
        match self {
            OffsetSource::AccurateRipTable => "AccurateRip drive offsets table",
            OffsetSource::UserOverride => "user override",
            OffsetSource::DriveCalibration => {
                "drive calibration (AccurateRip reference disc / EAC reference disc)"
            }
            OffsetSource::DefaultZero => "default 0 (unverified)",
        }
    }
}

/// 读偏移校准信息（R94：来源/参考盘/AR confidence；R113：EAC 参考盘 CDDB/指纹）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffsetCalibrationLog {
    /// 来源：`accurate_rip_calibration` / `eac_reference_disc_calibration` /
    /// `manual_confirmation`。
    pub source: String,
    /// 是否已验证（AR 复核通过 / EAC 参考盘与已知偏移交叉验证一致）。
    pub verified: bool,
    /// 参考盘名称（AR/EAC 校准时有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_disc: Option<String>,
    /// AR confidence（AR 校准时有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ar_confidence: Option<u8>,
    /// R113：EAC 参考盘命中的 CDDB DiscID（EAC 校准时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_disc_id: Option<u32>,
    /// R113：EAC 参考盘 32 B 指纹命中处数（EAC 校准时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint_match: Option<u32>,
    /// 命中/复核轨数（AR 口径；EAC 为一致命中的表记录数）。
    #[serde(default)]
    pub tracks_confirmed: u8,
    /// 参与校准轨数（AR 口径；EAC 为表内同 DiscID 记录数）。
    #[serde(default)]
    pub tracks_total: u8,
}

/// 驱动器信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveLogInfo {
    /// SCSI INQUIRY vendor（8 字符，可含尾部空格）。
    pub vendor: String,
    /// SCSI INQUIRY product（16 字符）。
    pub product: String,
    /// 固件版本（若有）。
    pub firmware: Option<String>,
    /// 实际使用的读偏移校正值（samples，可负）。
    pub read_offset: i32,
    /// 偏移来源。
    pub offset_source: OffsetSource,
    /// 官方表提交次数（自动匹配时）。
    pub offset_submissions: Option<u32>,
    /// 偏移表本身来源（R93：`bundled` / `userTable` / `imported` / `autoSynced` /
    /// `manual`；非官方表命中为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_table_source: Option<crate::cd::offsets::OffsetTableOrigin>,
    /// 偏移表记录数（官方表命中时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_table_records: Option<usize>,
    /// 偏移表快照日期（sidecar 提供；未知 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_table_date: Option<String>,
    /// 偏移是否经官方表验证（R93：`false` = 手动覆盖/默认 0/无身份）。
    ///
    /// **偏移未验证时 AR/CTDB mismatch 不能判定「校验不通过」**——本字段用于
    /// log 与结果页统一降级措辞（「偏移未验证，校验结论不可靠」）。
    /// 旧 JSON sidecar 缺该字段时按 `false`（保守：不把未验证当已验证）。
    #[serde(default)]
    pub offset_verified: bool,
    /// R94：校准/手动确认信息（旧 log/sidecar 反序列化时为 `None`）。
    ///
    /// AR 校准记录 `verified = true`（此时 `offset_verified` 也应为 true）；
    /// 手动确认记录 `verified = false`（与 `offset_verified = false` 一致）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_calibration: Option<OffsetCalibrationLog>,
}

/// 读取/重读模式（Secure / paranoid）参数。
///
/// **不得硬编码 `Secure`**：cyanrip 0.9.3.1 `src/cyanrip_main.c:104-109` 的
/// `paranoia_level_map` 是 0 = 关闭全部纠错、1 = 仅 overlap 读、2 = overlap +
/// verify、3 = full paranoia（允许跳过坏扇区）。只有 2/3 同时 overlap + verify，
/// 才可描述为 Secure；0/1 必须如实写「关闭 / 仅 overlap」。
///
/// `c2_pointers` / `accurate_stream` / `cache_defeat` 只表示**已证实实际使用**的
/// 能力，不是用户请求值或光驱能力：
/// - C2：cyanrip 无 C2 开关，libcdio-paranoia 也不消费 C2 → `false` = 未使用；
/// - accurate stream：cyanrip/libcdio-paranoia 不查询/不利用该 EAC 特性 →
///   `false` = 未使用/未验证（**不代表光驱不支持**）；
/// - cache defeat：不是 EAC 式缓存失效；`false` = 未使用（libcdio-paranoia 的
///   overlap/cache model 不等同于 EAC cache defeat，也不能据此称「无缓存建模」）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadModeLog {
    /// 读取模式描述。当前生产路径必须由 [`Self::mode_for_paranoia_level`] 生成；
    /// 旧 sidecar 可能保留历史字符串，不能反过来当作 `paranoia_level` 的证据。
    pub mode: String,
    /// paranoid 级别（cyanrip `-P 0..3`；0=关闭）。
    pub paranoia_level: u8,
    /// 单扇区最大重读次数。
    ///
    /// R96 语义修正：这是 cyanrip `-r`，即 libcdio-paranoia 的「连续无进展验证轮次」
    /// 上限（检查粒度为 5 的倍数），**不是** SCSI 单命令重试次数。
    pub max_retries: u32,
    /// R96：cyanrip `-Z N` 整轨重复校验所需的先前匹配轮数（`2..=5`）。
    ///
    /// R225：`0` = 禁用 `-Z`（单遍读取；Master 单遍校验档位使用）。旧 sidecar 无该
    /// 字段时按产品历史默认 `2` 反序列化。
    #[serde(default = "default_repeat_rips")]
    pub repeat_rips: u8,
    /// R96：实际使用的读速度（cyanrip `-S`；`null` = 驱动默认/最大速度，仅重抓轮降速）。
    #[serde(default)]
    pub read_speed: Option<u16>,
    /// R95：本次抓轨的读盘尝试次数（1 = 首轮一次通过；>1 = 触发过自动整盘重抓）。
    #[serde(default = "default_one_u8")]
    pub attempts: u8,
    /// R95：自动整盘重抓轮数（`attempts - 1`；0 = 未触发自动重抓）。
    #[serde(default)]
    pub retry_rounds: u8,
    /// 是否**确认实际使用** C2 指针（不是用户请求或光驱能力）。
    ///
    /// 当前 cyanrip 后端无 C2 开关，libcdio-paranoia 也不消费 C2，因此生产值恒为
    /// `false`（未使用）。旧 sidecar 的历史 `true` 不代表当前版本仍在使用。
    #[serde(default)]
    pub c2_pointers: bool,
    /// 是否**确认实际利用** accurate stream。
    ///
    /// cyanrip/libcdio-paranoia 不查询也不利用 EAC 的 accurate stream 特性；
    /// `false` 表示未使用/未验证，**不是**「光驱不支持」的硬件结论。
    #[serde(default)]
    pub accurate_stream: bool,
    /// 是否执行 EAC 式缓存失效（cache defeat）。
    ///
    /// libcdio-paranoia 使用 overlap 读与缓存建模，但不是 EAC 式 cache defeat；
    /// `false` = 未使用，也不代表完全没有缓存建模。
    #[serde(default)]
    pub cache_defeat: bool,
    /// 是否 overread lead-in/lead-out。
    pub overread_leadin_leadout: bool,
    /// 缺样本是否补静音。
    pub fill_missing_with_silence: bool,
}

impl ReadModeLog {
    /// 按实际传给 cyanrip 的 `-P` 级别生成模式描述。
    ///
    /// 映射依据 cyanrip 0.9.3.1 `src/cyanrip_main.c:104-109`：
    /// 0 = `PARANOIA_MODE_DISABLE`，1 = `PARANOIA_MODE_OVERLAP`，
    /// 2 = `PARANOIA_MODE_OVERLAP | PARANOIA_MODE_VERIFY`，
    /// 3 = `PARANOIA_MODE_FULL ^ PARANOIA_MODE_NEVERSKIP`。
    pub const fn mode_for_paranoia_level(level: u8) -> &'static str {
        match level {
            0 => "Paranoia disabled (cyanrip -P 0: no overlap, no verification)",
            1 => "Overlap reads only, no verification (cyanrip -P 1)",
            2 => "Secure (cyanrip -P 2: overlap + verify)",
            3 => "Secure (cyanrip -P 3: full paranoia, sector skip allowed)",
            _ => "Unknown paranoia level (cyanrip -P outside 0..=3)",
        }
    }

    /// 由最终生效的读盘设置 + 尝试历史生成 log 记录。
    ///
    /// 只记录实际传给后端的值。C2/accurate stream/cache defeat 是当前 cyanrip
    /// 后端未实现/未使用的能力，不能从请求值推断为 `true`（见结构体文档）。
    pub fn from_read_settings(
        settings: &crate::cd::backend::ReadSettings,
        attempts: u8,
        retry_rounds: u8,
    ) -> Self {
        Self {
            mode: Self::mode_for_paranoia_level(settings.paranoia_level).to_string(),
            paranoia_level: settings.paranoia_level,
            max_retries: settings.max_retries,
            repeat_rips: settings.repeat_rips,
            read_speed: settings.read_speed,
            attempts,
            retry_rounds,
            // 当前后端未使用这些能力：记录「未使用」，不是硬件能力结论。
            c2_pointers: false,
            accurate_stream: false,
            cache_defeat: false,
            overread_leadin_leadout: settings.overread_leadin_leadout,
            fill_missing_with_silence: settings.fill_missing_with_silence,
        }
    }

    fn c2_pointers_label(&self) -> &'static str {
        if self.c2_pointers {
            "Yes (confirmed in use)"
        } else {
            "No (not used; cyanrip/libcdio-paranoia do not consume C2)"
        }
    }

    fn accurate_stream_label(&self) -> &'static str {
        if self.accurate_stream {
            "Yes (confirmed in use)"
        } else {
            "Unverified (not queried or used by cyanrip/libcdio-paranoia; \
             not a drive-capability claim)"
        }
    }

    fn cache_defeat_label(&self) -> &'static str {
        if self.cache_defeat {
            "Yes (confirmed in use)"
        } else {
            // libcdio-paranoia 的 cdrom_cache_handler 在 P0..3 都仍会执行；
            // 这里只能说「未做 EAC 式 cache defeat」，不能声称「没有缓存建模」。
            "No (EAC-style cache defeat not used; libcdio-paranoia uses its own cache model)"
        }
    }
}

/// HTOA 信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HtoaLog {
    /// 是否存在真实 HTOA。
    pub present: bool,
    /// HTOA 帧数（不存在为 0）。
    pub frames: u32,
    /// 是否单独输出为 `00 - HTOA.flac`。
    pub kept_separate: bool,
    /// HTOA 文件名（单独输出时）。
    pub file_name: Option<String>,
    /// 是否存在**未验证的 HTOA 候选**（Track 01 INDEX 00 > 150 帧，但没有可核对
    /// 的 PCM）。此时 `present = false` 但**不等于**「没有隐藏轨」。
    ///
    /// R85 W1：旧版 log 只会显示 `HTOA : Not present`，用户无法判断是否漏抓。
    #[serde(default)]
    pub unverified: bool,
    /// 未验证原因（`unverified = true` 时）。
    #[serde(default)]
    pub unverified_reason: Option<String>,
}

/// TOC 单轨记录（log 表格用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocTrackLog {
    /// TOC 轨道号。
    pub number: u8,
    /// `audio` / `data`。
    pub kind: String,
    /// INDEX 01 绝对 LBA。
    pub start_lba: u32,
    /// 到下一轨（末轨到 lead-out）的帧数。
    ///
    /// 音频轨使用 [`Toc::audio_track_length_frames`]，边界未知时记为 0。
    /// 数据轨用物理坐标差。
    pub length_frames: u32,
    /// INDEX 00 pregap 帧数。
    pub pregap_frames: u32,
}

impl TocTrackLog {
    fn kind_label(&self) -> &'static str {
        if self.kind == "data" { "Data" } else { "Audio" }
    }
}

/// AccurateRip 结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ArVerdict {
    /// 未校验（离线/用户关闭）。
    NotChecked,
    /// 数据库无此盘（404）。
    DatabaseMissing,
    /// 网络/服务器错误（不能当作坏 rip）。
    NetworkError,
    /// 命中（v1 或 v2；confidence 为该记录被独立提交次数）。
    Accurate {
        /// 命中记录的 confidence。
        confidence: u8,
        /// 命中的 CRC 版本（1 或 2）。
        version: u8,
    },
    /// 有记录但无 CRC 匹配。
    Inaccurate {
        /// 数据库中该盘所有记录的最高 confidence（展示用；0 表示无记录可用）。
        db_max_confidence: u8,
    },
}

impl ArVerdict {
    /// 文本行（`offset_verified = false` 时明确标注校验结论不可靠）。
    ///
    /// R93 关键语义：读偏移未验证（含回退 0/手动覆盖）时，AR 无 CRC 匹配
    /// **只能算「无法校验」而不是「校验不通过」**——必须让 log/结果页读者
    /// 看到「偏移未验证，校验结论不可靠」，不能直接下 rip 坏的结论。
    fn summary_line(self, offset_verified: bool) -> String {
        match self {
            ArVerdict::NotChecked => "AccurateRip: not checked (offline or disabled)".to_string(),
            // EAC 原文：该轨不在 AccurateRip 数据库里。
            ArVerdict::DatabaseMissing => "Track not present in AccurateRip database".to_string(),
            ArVerdict::NetworkError => {
                "AccurateRip: lookup failed (network/server error), not a rip error".to_string()
            }
            // EAC 原文不含版本号；v1/v2 已由逐轨 `AccurateRip v1/v2 CRC` 行给出，
            // JSON sidecar 仍保留 `version`。CRC 括号在渲染时按命中版本追加。
            ArVerdict::Accurate { confidence, .. } => {
                format!("Accurately ripped (confidence {confidence})")
            }
            ArVerdict::Inaccurate { db_max_confidence } if !offset_verified => format!(
                "Cannot be verified as accurate (no matching CRC at this offset, database max \
                 confidence {db_max_confidence}); read offset UNVERIFIED — database may match at \
                 a different offset (AccurateRip 'Offsetted by N', search range ±2939 samples); \
                 verification conclusion unreliable"
            ),
            ArVerdict::Inaccurate { db_max_confidence } => format!(
                "Cannot be verified as accurate (no matching CRC, database max confidence {db_max_confidence})"
            ),
        }
    }
}

/// cyanrip `-Z` 整轨重复读取（test&copy 多读）的 CRC 一致性记录（R103）。
///
/// 字段事实来源（未复制上游代码）：
/// - whipper `whipper/result/logger.py:193-259`：EAC 风格 `Test CRC` / `Copy CRC` /
///   `Track quality` 字段集合；
/// - whipper `whipper/program/cdparanoia.py:180-196,344-391`：test&copy 双读 CRC
///   必须一致、`track quality = min(2·frames/reads,1)`；
/// - cyanrip `src/cyanrip_main.c:1163-1211`：`-Z N` 接受与先前任意 N 轮 CRC
///   匹配的当前轮（`Repeating ripping`/`Done;` 输出行）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatReadLog {
    /// `-Z N` 要求匹配的先前轮数（0 = 未知）。
    #[serde(default)]
    pub required_matches: u8,
    /// 实际完整读取轮数（≥2 才构成 test&copy 双读）。
    #[serde(default)]
    pub passes: u8,
    /// 观测到的先前轮次是否足以验证接受轮 CRC。
    #[serde(default)]
    pub consistent: bool,
    /// 接受轮 EAC CRC32 是否等于本地解码 PCM 的 Copy CRC（R103 链路核对）。
    ///
    /// `false` 表示缺少接受轮 CRC，或接受轮 CRC 与解码产物的 PCM CRC 不同。
    #[serde(default = "default_true")]
    pub matches_copy_crc: bool,
    /// 是否达到重复上限仍未一致（读盘不稳定/疑似坏道）。
    #[serde(default)]
    pub limit_reached: bool,
    /// 观察到的各轮 EAC CRC32（保序去重；诊断用）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub crcs: Vec<u32>,
}

/// 单轨抓轨结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackLog {
    /// TOC 轨道号（从 1 开始，数据轨不会出现在抓轨结果里）。
    pub number: u8,
    /// 输出文件名（分轨时）。
    pub filename: Option<String>,
    /// 曲名。
    pub title: Option<String>,
    /// INDEX 01 绝对 LBA。
    pub start_lba: u32,
    /// 轨道帧数。
    ///
    /// 音频轨 = 该轨 INDEX 01 → 下一轨 INDEX 01（含下一轨 pregap）；末音频轨到
    /// 音频区 lead-out（Enhanced CD 已扣除 11400 帧 session 间隔，见
    /// [`TocTrackLog::length_frames`] 的数据口径）。
    pub length_frames: u32,
    /// 本轨自身 pregap 帧数。
    pub pregap_frames: u32,
    /// 峰值电平（相对满幅百分比 0..=100，仅信息）。
    pub peak_level_percent: Option<f64>,
    /// 本轨是否有 pre-emphasis 标志（CUE `FLAGS PRE` / 去加重依据）。
    ///
    /// R103：whipper `result/logger.py` 的 EAC 逐轨 `Pre-emphasis` 字段事实；
    /// 旧 JSON sidecar 缺该字段时按 `false`（保守）。
    #[serde(default)]
    pub pre_emphasis: bool,
    /// 原始光驱读取的质量百分比（0..=100，paranoia 统计）。
    ///
    /// R103：由 cyanrip `-Z` 多读一致性推导（`100 × min((N+1)/passes, 1)`，
    /// 即 whipper `min(2·frames/reads,1)` 的「最少读取量/实际读取量」结构）；
    /// 后端无 `-Z` 观测时为 `None`（不伪造测量值）。
    pub track_quality_percent: Option<f64>,
    /// EAC 风格 Test CRC（标准 CRC-32）：通过 `-Z` 匹配次数和 Copy CRC 核对的
    /// 接受轮 CRC。
    #[serde(default)]
    pub test_crc: Option<u32>,
    /// 最终 PCM 的 EAC 风格 CRC（标准 CRC-32，见 `crc::eac_crc32`）。
    /// 使用原始读盘 PCM 时为 Copy CRC。
    ///
    /// 对应 EAC log 的 `Null samples used in CRC calculations : Yes`（null
    /// sample 也参与 CRC，不做剔除）。
    pub eac_crc: Option<u32>,
    /// AccurateRip v1 CRC。
    pub ar_v1: Option<u32>,
    /// AccurateRip v2 CRC。
    pub ar_v2: Option<u32>,
    /// AccurateRip 结论。
    pub ar: ArVerdict,
    /// 输出文件 SHA-256（分轨时）。
    pub sha256: Option<String>,
    /// 本轨是否无错误复制。修复后 PCM 的光驱复制校验不适用，见 `ctdb_repair.used_for_encoding`。
    pub copy_ok: bool,
    /// 原始光驱读取的未修正错误数。
    pub errors: u32,
    /// R103：`-Z` 整轨重复读取（test&copy 多读）CRC 一致性记录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_read: Option<RepeatReadLog>,
}

impl TrackLog {
    /// EAC 逐轨 AccurateRip 行的 `[XXXXXXXX]` CRC 括号。
    ///
    /// 命中 v1/v2 时用对应版本的本地 AR CRC（EAC 语义）；其它结论优先 v2、再 v1。
    /// 没有本地 AR CRC 时不伪造括号。
    fn ar_crc_bracket(&self) -> Option<String> {
        let crc = match self.ar {
            ArVerdict::Accurate { version: 2, .. } => self.ar_v2.or(self.ar_v1),
            ArVerdict::Accurate { version: 1, .. } => self.ar_v1.or(self.ar_v2),
            _ => self.ar_v2.or(self.ar_v1),
        }?;
        Some(format!("[{crc:08X}]"))
    }
}

/// 光盘标识（log 头部 & JSON）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscIdentifiers {
    /// CDDB/FreeDB ID（全 TOC 算法）。
    pub cddb_id: Option<u32>,
    /// MusicBrainz DiscID（28 字符）。
    pub mb_discid: Option<String>,
    /// AccurateRip disc id v1。
    pub ar_id1: Option<u32>,
    /// AccurateRip disc id v2。
    pub ar_id2: Option<u32>,
    /// 音频轨数量。
    pub audio_tracks: Option<u8>,
}

/// CTDB「整盘 CTDBID 命中、但逐轨 CRC 校验失败」的稳定错误码。
///
/// 仅用于结构化的逐轨失败，不把普通网络错误当作已知 CRC 不符。
pub use super::online::ctdb::TRACK_CRC_VERIFY_FAILED_CODE as CTDB_TRACK_CRC_VERIFY_FAILED_CODE;

/// CTDB 结论（二期 verify；一期通常为 `NotChecked`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CtdbVerdict {
    /// 未校验（一期默认）。
    NotChecked,
    /// 数据库无此盘。
    NotFound,
    /// 整盘校验通过。
    Verified {
        /// 数据库 confidence。
        confidence: u32,
        /// 跨压片/非零匹配偏移（stereo sample-pair）；`None` = 精确 offset 0 命中。
        ///
        /// F4（P1-1）：旧 sidecar 无该字段 → `None`（向后兼容；offset 0 文案不变）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matched_offset: Option<i32>,
        /// 逐轨 CRC 参与比对的轨数（0 = 数据库未给 trackcrcs）。
        ///
        /// 必须落盘（即使为 0）：只有 `track_crcs_checked > 0 && mismatches == 0`
        /// 才能声称逐轨 CRC 通过；0 表示**没有逐轨证据**，不能与「0 个不一致」混淆。
        /// 旧 sidecar 无该字段 → 0（向后兼容）。
        #[serde(default)]
        track_crcs_checked: usize,
        /// 逐轨 CRC 不匹配数（0 也必须落盘，作为可审计证据）。
        ///
        /// 旧 sidecar 无该字段 → 0（向后兼容）；此字段不再省略 0，否则无法区分
        /// 「确实 0 个不一致」与「旧版本没记录」。
        #[serde(default)]
        track_crc_mismatches: usize,
        /// 命中的 CTDB entry 在本次响应中的下标（审计定位用；旧 sidecar = `None`）。
        ///
        /// 说明：CTDB 数据库的提交记录 id 由 online 层解析，但 `CtdbVerified`
        /// 当前只暴露 entry 下标；日志层如实记录可得的下标，不伪造 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_index: Option<usize>,
        /// 本地重算的 CTDBID（= 数据库 entry 的 `crc32`；审计定位用；旧 sidecar = `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ctdb_id: Option<u32>,
    },
    /// 存在差异（可能可修复，三期才做 repair）。
    Differs {
        /// 差异样本数（未知为 `None`）。
        samples: Option<u64>,
    },
    /// 查询/校验错误。
    Error {
        /// 是否为已知的「整盘 CTDBID 命中但逐轨 CRC 校验失败」
        /// （`CD_ONLINE_CTDB_TRACK_CRC_VERIFY_FAILED`）。
        ///
        /// `false`（旧 sidecar 缺省）保持既有 `lookup/verification error` 文案；
        /// 普通网络/离线/服务器错误仍是 `false`，不改变既有异常行为。
        #[serde(default, skip_serializing_if = "is_false")]
        track_crc_verify_failed: bool,
    },
}

impl CtdbVerdict {
    /// 文本行（`offset_verified = false` 时明确标注校验结论不可靠；R93）。
    fn summary_line(self, offset_verified: bool) -> String {
        match self {
            CtdbVerdict::NotChecked => "not checked (phase 2 feature)".to_string(),
            CtdbVerdict::NotFound => "database entry not found".to_string(),
            CtdbVerdict::Verified {
                confidence,
                matched_offset,
                track_crcs_checked,
                track_crc_mismatches,
                entry_index,
                ctdb_id,
            } => {
                let mut line = format!("verified OK (confidence {confidence})");
                if let Some(ctdb_id) = ctdb_id {
                    line.push_str(&format!("; CTDBID {ctdb_id:08X}"));
                }
                if let Some(entry_index) = entry_index {
                    line.push_str(&format!("; entry #{entry_index}"));
                }
                match matched_offset.filter(|&offset| offset != 0) {
                    None => {}
                    Some(offset) if offset_verified => line.push_str(&format!(
                        "; CTDB matched at offset {offset:+} sample pairs (different pressing offset; \
                         do not alter verified drive read offset directly)"
                    )),
                    Some(offset) => line.push_str(&format!(
                        "; CTDB matched at offset {offset:+} sample pairs; read offset UNVERIFIED — \
                         non-zero match may mask drive read offset error"
                    )),
                }
                // 逐轨证据必须显式落文本：checked=0 时绝不能写成「逐轨通过」。
                // 旧 sidecar 可能只有 mismatch 没有 checked：按 mismatch 兜底，
                // 不能因为缺 checked 就把已知不一致静默成「无逐轨证据」。
                let effective_checked = track_crcs_checked.max(track_crc_mismatches);
                if effective_checked == 0 {
                    line.push_str(
                        "; per-track CRC evidence unavailable (whole-disc CTDBID only)",
                    );
                } else if track_crc_mismatches > 0 {
                    line.push_str(&format!(
                        "; WARNING: {track_crc_mismatches}/{effective_checked} track CRC mismatch(es)"
                    ));
                } else {
                    line.push_str(&format!(
                        "; track CRCs {track_crcs_checked}/{track_crcs_checked} matched"
                    ));
                }
                line
            }
            CtdbVerdict::Differs { samples } if !offset_verified => match samples {
                Some(samples) => format!(
                    "differs in {samples} samples; read offset UNVERIFIED — verification conclusion unreliable"
                ),
                None => {
                    "differs from database; read offset UNVERIFIED — verification conclusion unreliable"
                        .to_string()
                }
            },
            CtdbVerdict::Differs { samples } => match samples {
                Some(samples) => format!("differs in {samples} samples"),
                None => "differs from database".to_string(),
            },
            CtdbVerdict::Error {
                track_crc_verify_failed: false,
            } => "lookup/verification error".to_string(),
            CtdbVerdict::Error {
                track_crc_verify_failed: true,
            } => format!(
                "verification failed: {CTDB_TRACK_CRC_VERIFY_FAILED_CODE} (whole-disc CTDBID \
                 matched, but per-track CRC length/content mismatch or local per-track CRCs \
                 unavailable)"
            ),
        }
    }
}

/// CTDB 单轨状态（文本由调用方装配，如 `(12/12) Accurately ripped`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtdbTrackLog {
    /// 轨道号。
    pub number: u8,
    /// 状态文本。
    pub status: String,
}

/// CTDB 结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtdbLog {
    /// 整盘结论。
    pub verdict: CtdbVerdict,
    /// 逐轨状态。
    pub per_track: Vec<CtdbTrackLog>,
}

/// 输出文件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    /// 整轨镜像（FLAC/WAV）。
    Image,
    /// 分轨文件。
    Track,
    /// CUE sheet。
    Cue,
    /// 封面图片。
    Cover,
    /// 歌词 `.lrc` sidecar（R107；分轨同步歌词）。
    Lyrics,
    /// 文本 log。
    Log,
    /// JSON sidecar。
    Json,
}

impl OutputKind {
    fn label(self) -> &'static str {
        match self {
            OutputKind::Image => "image",
            OutputKind::Track => "track",
            OutputKind::Cue => "cue",
            OutputKind::Cover => "cover",
            OutputKind::Lyrics => "lyrics",
            OutputKind::Log => "log",
            OutputKind::Json => "json",
        }
    }
}

/// 输出文件清单条目（SHA-256 用来让第三方验证"文件没在 log 生成后被改"）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFileLog {
    /// 文件类型。
    pub kind: OutputKind,
    /// 文件路径（相对输出目录或绝对路径，由调用方决定）。
    pub path: String,
    /// 文件 SHA-256。
    pub sha256: Option<String>,
    /// 文件字节数。
    pub size_bytes: Option<u64>,
}

/// R100：实际选中的元数据来源（写 EAC log `Metadata source:` 行与 JSON sidecar）。
///
/// **不伪造**：没有用户确认的元数据来源时 [`RipLog::metadata_source`] 为 `None`，
/// log 不出现该行；来源/ID 均来自前端选择的候选（命令层已校验形态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataSourceLog {
    /// 来源稳定 id（`musicBrainz` / `discogs` / `itunes` / `appleMusic` / `spotify` / `netease`）。
    pub source: String,
    /// 来源内稳定 id（MB release MBID / Discogs release id / iTunes collectionId / 平台 URL）。
    pub id: String,
    /// 展示标签（`MusicBrainz` / `Discogs` / `iTunes` / …）。
    pub label: String,
    /// 来源页面 URL（平台 URL 源使用；其它来源通常为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl MetadataSourceLog {
    /// 一行摘要（log 头部字段 + 结果页 `logSummary`）。
    pub fn summary_line(&self) -> String {
        format!("Metadata source: {}", self.describe())
    }

    /// 人类可读描述（区分各来源的稳定 id 语义；不拼接不存在的字段）。
    pub fn describe(&self) -> String {
        match self.source.as_str() {
            "musicBrainz" => format!("MusicBrainz release MBID: {}", self.id),
            "discogs" => format!("Discogs release id: {}", self.id),
            "itunes" => format!("iTunes collectionId: {}", self.id),
            "appleMusic" => format!(
                "Apple Music URL: {}",
                self.url.as_deref().unwrap_or(self.id.as_str())
            ),
            "spotify" => format!(
                "Spotify URL: {}",
                self.url.as_deref().unwrap_or(self.id.as_str())
            ),
            "netease" => format!(
                "网易云音乐 URL: {}",
                self.url.as_deref().unwrap_or(self.id.as_str())
            ),
            other => format!("{other}: {}", self.id),
        }
    }

    /// 结果页来源徽标文本（`MusicBrainz · release MBID <id>`）。
    pub fn badge_line(&self) -> String {
        let label = if self.label.trim().is_empty() {
            self.source.as_str()
        } else {
            self.label.as_str()
        };
        format!("{label} · {}", self.describe())
    }
}

/// R107：单轨歌词写入记录（**只记来源/状态/文件名，不写歌词正文**）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackLyricsLog {
    /// TOC 轨道号。
    pub number: u8,
    /// 稳定状态（`applied` / `noLyrics` / `skipped` / `notApplied` / `writeFailed`）。
    pub status: String,
    /// 歌词来源（`lrclib` / `manual` / `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// LRCLIB 记录 id（手动导入为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lrclib_id: Option<u64>,
    /// 是否写入 FLAC `LYRICS` 标签。
    pub lyrics_tag_written: bool,
    /// 是否写入 `.lrc` sidecar（写入时为文件名，不写绝对路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lrc_file: Option<String>,
    /// 原因/降级说明（**不含歌词正文**）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl TrackLyricsLog {
    /// EAC log 单轨行（不含歌词正文）。
    pub fn describe(&self) -> String {
        let mut text = self.status.clone();
        if let Some(source) = &self.source {
            text.push_str(&format!(", source {source}"));
        }
        if let Some(id) = self.lrclib_id {
            text.push_str(&format!(" id={id}"));
        }
        if self.lyrics_tag_written {
            text.push_str(", LYRICS tag");
        }
        if let Some(lrc_file) = &self.lrc_file {
            text.push_str(&format!(", {lrc_file}"));
        }
        if let Some(message) = &self.message {
            text.push_str(&format!(" — {message}"));
        }
        text
    }
}

/// R107：整次抓轨的歌词写入报告（EAC log / JSON sidecar 共用；正文永不落日志）。
///
/// - `enabled=false` 时 `RipLog::lyrics` 为 `None`；
/// - 启用后无论「全部应用/部分无歌词/写入失败」都写报告，禁止静默；
/// - 整轨 FLAC 默认不写逐轨歌词（[`LyricsLog::whole_image_policy`] 明确策略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsLog {
    /// 歌词功能是否启用。
    pub enabled: bool,
    /// 写入模式（`plain` / `synced` / `both`）。
    pub mode: String,
    /// 来源说明（`LRCLIB (https://lrclib.net)`；手动导入单轨会标注 manual）。
    pub source: String,
    /// 是否允许写纯文本 `LYRICS`。
    pub embed_plain: bool,
    /// 是否写 `.lrc` sidecar。
    pub write_lrc: bool,
    /// 是否写 `UNSYNCEDLYRICS` 兼容标签。
    pub unsynced_compat: bool,
    /// 是否写 `SYNCEDLYRICS` 标签。
    pub synced_tag: bool,
    /// 整轨 FLAC 的逐轨歌词策略（`perTrackLyricsNotEmbeddedInWholeImage`）。
    pub whole_image_policy: String,
    /// 逐轨记录（按 TOC 顺序）。
    pub tracks: Vec<TrackLyricsLog>,
}

impl LyricsLog {
    /// 一行摘要（log 头部/结果页 `logSummary`；不含歌词正文）。
    pub fn summary_line(&self) -> String {
        let applied = self
            .tracks
            .iter()
            .filter(|track| track.status == "applied")
            .count();
        let failed = self
            .tracks
            .iter()
            .filter(|track| track.status == "writeFailed")
            .count();
        let no_lyrics = self
            .tracks
            .iter()
            .filter(|track| track.status == "noLyrics" || track.status == "skipped")
            .count();
        let mut text = format!(
            "enabled (mode {}, source {}, applied {}/{})",
            self.mode,
            self.source,
            applied,
            self.tracks.len()
        );
        if no_lyrics > 0 {
            text.push_str(&format!(", {no_lyrics} track(s) without lyrics"));
        }
        if failed > 0 {
            text.push_str(&format!(", {failed} write failure(s) (audio untouched)"));
        }
        text
    }

    /// 按轨道号查记录。
    pub fn track(&self, number: u8) -> Option<&TrackLyricsLog> {
        self.tracks.iter().find(|track| track.number == number)
    }
}

/// 最终编码采用 CTDB 修复后 PCM 时，保留原始光驱读取的逐轨证据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginalTrackReadLog {
    pub number: u8,
    pub test_crc: Option<u32>,
    pub copy_crc: Option<u32>,
    pub copy_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_read: Option<RepeatReadLog>,
}

/// R99/R104：CTDB parity 云端纠错状态（EAC log / JSON sidecar 共用；**禁止静默**）。
///
/// 无论 repair 成功、尝试后失败、取消还是因门禁未触发，都必须写进 log/sidecar；
/// 只有「用户未请求 repair」时 `RipLog::ctdb_repair` 才为 `None`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtdbRepairLog {
    /// 结果分类：`applied` / `attempted` / `failed` / `not_applied`。
    pub outcome: String,
    /// 后端原始 status（`applied`/`failed`/`cancelled`/`notApplicable`/…）。
    pub status: String,
    /// 稳定错误码（成功 = `CD_CTDB_REPAIR_APPLIED`）。
    pub code: Option<String>,
    /// 可复制摘要/原因。
    pub message: String,
    /// 命中的 CTDB entry id。
    pub entry_id: Option<u64>,
    /// entry confidence。
    pub confidence: Option<u32>,
    /// 实际使用的 npar。
    pub npar: Option<u32>,
    /// 本次 repair 使用的读偏移（samples；CD 通行口径 = 立体声采样帧，
    /// **不乘 2**；旧 sidecar 缺省 0）。
    #[serde(default)]
    pub offset: i32,
    /// 本次修复命中的跨压片偏移（stereo sample-pair；`None` = 未使用/未匹配；
    /// **不乘 2**）。`Some(0)` 与 `None` 语义不同：前者明确按 offset 0 修复。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_offset: Option<i32>,
    /// 修正的 16-bit sample 数。
    pub corrected_symbols: u32,
    /// 受影响扇区数。
    pub affected_sectors: u32,
    /// 修补前本地 CTDBID。
    pub ctdb_id_before: Option<u32>,
    /// 修补后本地 CTDBID（= 数据库 entry crc32）。
    pub ctdb_id_after: Option<u32>,
    /// 修后逐轨 EAC CRC 命中数。
    pub track_crcs_matched: Option<u32>,
    /// 修后逐轨 EAC CRC 参与比对轨数。
    pub track_crcs_checked: Option<u32>,
    /// 修后 AccurateRip 复核摘要（未复核为 `None`）。
    pub ar_recheck_after: Option<String>,
    /// 修补后 AccurateRip 归一化结论。
    pub ar_recheck_outcome: Option<String>,
    /// 复核结论：`passed` / `passed_whole_disc_only` / `failed` / `not_run`。
    ///
    /// `passed` 只在**有逐轨 CRC 证据**（`track_crcs_checked > 0` 且
    /// `track_crcs_matched == track_crcs_checked`）时使用；只有整盘 CTDBID
    /// 命中时必须是 `passed_whole_disc_only`，不得声称逐轨通过。
    pub verify: String,
    /// 最终 FLAC/CUE/log 的 PCM 来源：`ctdb_repaired` / `original_read`。
    pub encoding_source: String,
    /// 是否真的以 patched PCM 重新编码了最终产物。
    pub used_for_encoding: bool,
    /// 修复后 PCM 用于最终编码时，单独记录原始光驱的 Test & Copy 证据。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub original_track_reads: Vec<OriginalTrackReadLog>,
    /// patched WAV 证据文件（文件名；删除即回滚证据）。
    pub patched_files: Vec<String>,
    /// 逐次尝试摘要。
    pub attempts: Vec<String>,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
}

impl CtdbRepairLog {
    /// 是否有完整的逐轨 CRC 证据（`applied` 时据此决定能否声称逐轨通过）。
    pub fn per_track_evidence(&self) -> bool {
        matches!(
            (self.track_crcs_checked, self.track_crcs_matched),
            (Some(checked), Some(matched)) if checked > 0 && matched == checked
        )
    }

    /// EAC log 行：`CTDB repair: applied|attempted|failed (entry, npar, errors,
    /// confidence, trackCrcs, offset, repairOffset, verify=...)`。
    ///
    /// 未应用同样写出（禁止静默）；偏移单位是 CD samples（立体声采样帧），
    /// **不乘 2**。没有逐轨 CRC 证据时 `verify` 为 `passed_whole_disc_only`
    /// 或 `not_run`，绝不写成逐轨 `passed`。
    pub fn summary_line(&self) -> String {
        let entry = self
            .entry_id
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let npar = self
            .npar
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let confidence = self
            .confidence
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let track_crcs = match (self.track_crcs_checked, self.track_crcs_matched) {
            (Some(checked), Some(matched)) if checked > 0 => format!("{matched}/{checked}"),
            _ => "unavailable".to_string(),
        };
        let repair_offset = self
            .matched_offset
            .map(|value| format!("{value:+} sample pairs"))
            .unwrap_or_else(|| "-".to_string());
        format!(
            "{} (entry={entry}, npar={npar}, errors={}, confidence={confidence}, \
             trackCrcs={track_crcs}, offset={:+} sample pairs, repairOffset={repair_offset}, \
             verify={})",
            self.outcome, self.corrected_symbols, self.offset, self.verify
        )
    }
}

/// 完整抓轨日志（文本 + JSON sidecar 共用）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RipLog {
    /// JSON schema 版本。
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// 生成时间（调用方提供，建议 RFC 3339；本模块不引入 chrono 依赖）。
    pub generated_at: String,
    /// 工具信息。
    pub tool: ToolInfo,
    /// 专辑艺术家。
    pub album_performer: Option<String>,
    /// 专辑标题。
    pub album_title: Option<String>,
    /// R100：实际选中的元数据来源（无来源不写；旧 sidecar 缺省为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_source: Option<MetadataSourceLog>,
    /// R107：歌词写入报告（未启用为 `None`；**不写歌词正文**）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyrics: Option<LyricsLog>,
    /// 光盘标识。
    pub identifiers: DiscIdentifiers,
    /// 驱动器信息。
    pub drive: DriveLogInfo,
    /// 读取模式。
    pub read_mode: ReadModeLog,
    /// gap 处理策略（与 CUE 生成时一致）。
    pub gap_policy: String,
    /// HTOA 信息。
    pub htoa: HtoaLog,
    /// TOC 表格。
    pub toc: Vec<TocTrackLog>,
    /// 逐轨结果。
    pub tracks: Vec<TrackLog>,
    /// CTDB 结果（可选）。
    pub ctdb: Option<CtdbLog>,
    /// R99/R104：CTDB parity 云端纠错状态（未请求为 `None`；任何执行结果都必须写，
    /// 禁止静默——`applied`/`attempted`/`failed`/`not_applied`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctdb_repair: Option<CtdbRepairLog>,
    /// 输出文件清单。
    pub outputs: Vec<OutputFileLog>,
    /// 备注（已知限制/降级说明等）。
    pub notes: Vec<String>,
}

impl RipLog {
    /// 由 TOC 生成 log 的 TOC 表格部分（数据轨也包含，便于第三方核对）。
    ///
    /// CD-Extra 使用已确认的音频区边界。缺少证据时记录未知轨长。
    pub fn toc_table_from(toc: &Toc) -> Vec<TocTrackLog> {
        toc.tracks()
            .iter()
            .enumerate()
            .map(|(index, track)| TocTrackLog {
                number: track.number,
                kind: match track.kind {
                    crate::cd::toc::TrackKind::Audio => "audio".to_string(),
                    crate::cd::toc::TrackKind::Data => "data".to_string(),
                },
                start_lba: track.start_lba,
                length_frames: if track.kind.is_audio() {
                    toc.audio_track_length_frames(index).unwrap_or(0)
                } else {
                    toc.track_length_frames(index).unwrap_or(0)
                },
                pregap_frames: track.pregap_frames(),
            })
            .collect()
    }

    /// 是否全部音轨 AccurateRip 命中。
    pub fn all_accurate(&self) -> bool {
        !self.tracks.is_empty()
            && self
                .tracks
                .iter()
                .all(|track| matches!(track.ar, ArVerdict::Accurate { .. }))
    }

    /// 本次读偏移是否**已验证**（R93/R94/R113）。
    ///
    /// 官方表命中、AR 参考盘校准（整轨复核通过）、EAC 参考盘校准（与已知偏移交叉
    /// 验证一致）都算验证；手动覆盖/默认 0/tentative EAC 一律未验证。旧 JSON
    /// sidecar 缺 `offset_verified` 字段时保守按 `false`（不把未验证当已验证）。
    pub fn offset_verified(&self) -> bool {
        self.drive.offset_verified
            && matches!(
                self.drive.offset_source,
                OffsetSource::AccurateRipTable | OffsetSource::DriveCalibration
            )
    }

    /// 是否存在「因偏移未验证而不可靠」的 mismatch 类结论（AR 不匹配 / CTDB 差异）。
    pub fn has_unreliable_mismatch(&self) -> bool {
        if self.offset_verified() {
            return false;
        }
        let ar_mismatch = self
            .tracks
            .iter()
            .any(|track| matches!(track.ar, ArVerdict::Inaccurate { .. }));
        let ctdb_mismatch = self
            .ctdb
            .as_ref()
            .is_some_and(|ctdb| matches!(ctdb.verdict, CtdbVerdict::Differs { .. }));
        ar_mismatch || ctdb_mismatch
    }

    /// 未修正错误总数。
    ///
    /// 使用 `saturating_add`：JSON sidecar 可能来自不可信/被篡改文件，`u32`
    /// 直接求和会在 debug 构建 overflow panic。
    pub fn total_errors(&self) -> u32 {
        self.tracks
            .iter()
            .fold(0u32, |sum, track| sum.saturating_add(track.errors))
    }

    /// 渲染 EAC 风格文本 log（末尾附 `SHA256(log body)` 自校验行）。
    pub fn render_text(&self) -> String {
        let mut out = String::with_capacity(8 * 1024);
        let _ = writeln!(out, "Blushift secure CD ripper log");
        let _ = writeln!(out);

        let tool = format!("{} {}", self.tool.name, self.tool.version);
        field(&mut out, "Ripper", &tool);
        field(&mut out, "Log creation time", &self.generated_at);
        if let Some(performer) = &self.album_performer {
            field(&mut out, "Album performer", performer);
        }
        if let Some(title) = &self.album_title {
            field(&mut out, "Album title", title);
        }
        // R100：实际选中的元数据来源（MB MBID / Discogs id / iTunes collectionId /
        // 平台 URL；无来源不写，绝不伪造）。
        if let Some(source) = &self.metadata_source {
            field(&mut out, "Metadata source", &source.describe());
        }
        if let Some(cddb) = self.identifiers.cddb_id {
            field(&mut out, "CDDB ID", &format!("{cddb:08X}"));
        }
        if let Some(discid) = &self.identifiers.mb_discid {
            field(&mut out, "MusicBrainz DiscID", discid);
        }
        if let Some(id1) = self.identifiers.ar_id1 {
            field(&mut out, "AccurateRip disc ID 1", &format!("{id1:08X}"));
        }
        if let Some(id2) = self.identifiers.ar_id2 {
            field(&mut out, "AccurateRip disc ID 2", &format!("{id2:08X}"));
        }
        if let Some(audio_tracks) = self.identifiers.audio_tracks {
            field(&mut out, "Audio tracks", &audio_tracks.to_string());
        }
        let _ = writeln!(out);

        // 驱动器 / 读取参数
        let drive_name = format!(
            "{} {}",
            self.drive.vendor.trim_end(),
            self.drive.product.trim_end()
        );
        field(&mut out, "Used drive", drive_name.trim());
        if let Some(firmware) = &self.drive.firmware {
            field(&mut out, "Firmware", firmware);
        }
        let offset_suffix = match self.drive.offset_submissions {
            Some(submissions) if self.drive.offset_source == OffsetSource::AccurateRipTable => {
                format!(" ({} submissions)", submissions)
            }
            _ => String::new(),
        };
        field(
            &mut out,
            "Read offset correction",
            &format!("{:+}{offset_suffix}", self.drive.read_offset),
        );
        if let Some(calibration) = &self.drive.offset_calibration {
            let text = if calibration.source == "eac_reference_disc_calibration" {
                let reference = calibration
                    .reference_disc
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .unwrap_or("<unknown>");
                let disc_id = calibration
                    .reference_disc_id
                    .map(|id| format!(", CDDB ID 0x{id:08X}"))
                    .unwrap_or_default();
                let matches = calibration
                    .fingerprint_match
                    .map(|count| format!(", 32-byte fingerprint matched {count} location(s)"))
                    .unwrap_or_default();
                if calibration.verified {
                    format!(
                        "EAC reference disc \"{reference}\"{disc_id} (offline fingerprint hit, cross-checked{matches})"
                    )
                } else {
                    format!(
                        "EAC reference disc \"{reference}\"{disc_id} (TENTATIVE; not cross-checked with DriveOffsets/AR; AR/CTDB mismatch is not a rip failure{matches})"
                    )
                }
            } else if calibration.verified {
                let reference = calibration
                    .reference_disc
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .unwrap_or("<unknown>");
                let confidence = calibration
                    .ar_confidence
                    .map(|confidence| format!(", confidence {confidence}"))
                    .unwrap_or_default();
                format!(
                    "reference disc \"{reference}\" (AccurateRip hit, {}/{} tracks{confidence})",
                    calibration.tracks_confirmed, calibration.tracks_total
                )
            } else {
                "manual confirmation (NOT verified; AR/CTDB mismatch is not a rip failure)"
                    .to_string()
            };
            field(&mut out, "Read offset calibration", &text);
        }
        if self.drive.offset_source == OffsetSource::DefaultZero {
            field(
                &mut out,
                "Offset warning",
                "drive not found in offsets table; offset 0 is NOT accurate",
            );
        }
        // R93：偏移表来源/记录数/日期 + 是否验证（结果可复现/可审计）。
        if let Some(origin) = self.drive.offset_table_source {
            field(&mut out, "Offset table source", origin.label());
        }
        if let Some(records) = self.drive.offset_table_records {
            let date = self
                .drive
                .offset_table_date
                .as_deref()
                .map(|date| format!(", snapshot {date}"))
                .unwrap_or_default();
            field(
                &mut out,
                "Offset table",
                &format!("{records} records{date}"),
            );
        }
        if !self.offset_verified() {
            // 关键语义（R93 C）：未验证偏移下 AR/CTDB mismatch 不能判「校验不通过」。
            field(
                &mut out,
                "Offset reliability",
                "UNVERIFIED — AR/CTDB mismatch does not prove the rip is bad \
                 (verification conclusion unreliable)",
            );
        }
        field(
            &mut out,
            "Read mode",
            &format!(
                "{}; paranoid level {}, frame retries {}, repeat rips {}",
                self.read_mode.mode,
                self.read_mode.paranoia_level,
                self.read_mode.max_retries,
                self.read_mode.repeat_rips
            ),
        );
        if let Some(speed) = self.read_mode.read_speed {
            field(
                &mut out,
                "Read speed",
                &format!("{speed}x (reduced for retry)"),
            );
        }
        // R95：坏道自动重抓（attempts > 1 时说明触发过整盘重抓并最终零错误成功）。
        field(
            &mut out,
            "Read attempts",
            &format!(
                "{} (automatic full-disc retries: {})",
                self.read_mode.attempts, self.read_mode.retry_rounds
            ),
        );
        field(&mut out, "C2 pointers", self.read_mode.c2_pointers_label());
        field(
            &mut out,
            "Accurate stream",
            self.read_mode.accurate_stream_label(),
        );
        field(
            &mut out,
            "Defeat audio cache",
            self.read_mode.cache_defeat_label(),
        );
        field(
            &mut out,
            "Overread into Lead-In/Out",
            yes_no(self.read_mode.overread_leadin_leadout),
        );
        field(
            &mut out,
            "Fill missing offset samples",
            if self.read_mode.fill_missing_with_silence {
                "Yes (silence)"
            } else {
                "No"
            },
        );
        // R103：EAC/CUETools 日志字段事实（whipper result/logger.py）；
        // 本产品 Copy CRC 含 null sample、不做首尾静音裁剪（见 crc.rs 模块文档）。
        field(&mut out, "Null samples used in CRC", "Yes (EAC-compatible)");
        field(&mut out, "Delete leading/trailing silence", "No");
        field(&mut out, "Gap handling", &self.gap_policy);
        if self.htoa.present {
            let file = self
                .htoa
                .file_name
                .as_deref()
                .filter(|_| self.htoa.kept_separate)
                .map(|name| format!(", kept separately as \"{name}\""))
                .unwrap_or_default();
            field(
                &mut out,
                "HTOA",
                &format!("Present ({} frames){}", self.htoa.frames, file),
            );
        } else if self.htoa.unverified {
            // W1：候选存在但无法验证 ≠ 没有 HTOA；必须让用户看到「可能漏了」。
            let reason = self
                .htoa
                .unverified_reason
                .as_deref()
                .unwrap_or("候选 INDEX 00 区间 PCM 缺失或长度不符");
            field(
                &mut out,
                "HTOA",
                &format!(
                    "Unverified (candidate {} frames; not detected/not exported — {reason})",
                    self.htoa.frames
                ),
            );
        } else {
            field(&mut out, "HTOA", "Not present");
        }
        // R107：歌词功能来源/状态（**只写状态与来源，绝不写歌词正文**）。
        if let Some(lyrics) = &self.lyrics {
            field(&mut out, "Lyrics", &lyrics.summary_line());
        }
        let _ = writeln!(out);

        // TOC
        let _ = writeln!(out, "TOC of the extracted CD");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "     Track | Type  |   Start  |  Length  | Start sector | End sector"
        );
        let _ = writeln!(
            out,
            "    --------------------------------------------------------------"
        );
        for track in &self.toc {
            // checked_sub/checked_add：JSON sidecar 可能被篡改，u32 直接相加或
            // `start + length - 1` 会在 debug 构建 panic / 回绕。0 长度轨没有
            // End sector（显示 "-"），绝不写 `start - 1`。
            let end_sector = track
                .length_frames
                .checked_sub(1)
                .and_then(|offset| track.start_lba.checked_add(offset))
                .map_or_else(|| "-".to_string(), |end| end.to_string());
            let length = if track.length_frames == 0 {
                "-".to_string()
            } else {
                format_log_duration(track.length_frames)
            };
            let _ = writeln!(
                out,
                "     {:>3}  | {:<5} | {:>8} | {:>8} | {:>12} | {:>10}",
                track.number,
                track.kind_label(),
                format_log_duration(track.start_lba),
                length,
                track.start_lba,
                end_sector
            );
            if track.pregap_frames > 0 {
                let _ = writeln!(
                    out,
                    "          | pregap: {} ({} frames, {})",
                    format_log_duration(track.pregap_frames),
                    track.pregap_frames,
                    track.kind_label()
                );
            }
        }
        let _ = writeln!(out);

        // 最终 PCM 的 CRC 与原始光驱的测试证据各自对应自己的 PCM。
        let repair_encoded = self
            .ctdb_repair
            .as_ref()
            .filter(|repair| repair.used_for_encoding);
        let (quality_label, test_crc_label, repeat_label) = if repair_encoded.is_some() {
            (
                "Drive read quality",
                "Drive read Test CRC",
                "Drive repeat reads",
            )
        } else {
            ("Track quality", "Test CRC", "Repeat reads")
        };
        let mut repeat_unverified_tracks = Vec::new();
        for track in &self.tracks {
            let _ = writeln!(out, "Track {:02}", track.number);
            let _ = writeln!(out);
            if let Some(filename) = &track.filename {
                track_field(&mut out, "Filename", filename);
            }
            if let Some(title) = &track.title {
                track_field(&mut out, "Title", title);
            }
            track_field(&mut out, "Start sector", &track.start_lba.to_string());
            // EAC 风格时长 `M:SS.FF`（format_log_duration，而非 MSF 的 MM:SS:FF）。
            track_field(
                &mut out,
                "Length",
                &format_log_duration(track.length_frames),
            );
            // EAC `Pre-gap length` 用 `H:MM:SS.FF`；音频 CD Track 1 恒含标准
            // 150 帧（2 秒）lead-in pregap，program-area 的 INDEX 00 pregap 另加。
            let pregap_frames = if track.number == 1 {
                TRACK_ONE_LEADIN_FRAMES.saturating_add(track.pregap_frames)
            } else {
                track.pregap_frames
            };
            if track.number == 1 || track.pregap_frames > 0 {
                track_field(
                    &mut out,
                    "Pre-gap length",
                    &format_pregap_hmsf(pregap_frames),
                );
            }
            if let Some(peak) = track.peak_level_percent {
                track_field(&mut out, "Peak level", &format!("{peak:.1} %"));
            }
            // R103：whipper EAC log 的逐轨 Pre-emphasis 字段事实（仅有标志时输出）。
            if track.pre_emphasis {
                track_field(&mut out, "Pre-emphasis", "Yes (FLAGS PRE)");
            }
            if let Some(quality) = track.track_quality_percent {
                track_field(&mut out, quality_label, &format!("{quality:.1} %"));
            }
            let original_read = repair_encoded.and_then(|repair| {
                repair
                    .original_track_reads
                    .iter()
                    .find(|read| read.number == track.number)
            });
            let (test_crc, repeat_read) = match original_read {
                Some(read) => (read.test_crc, read.repeat_read.as_ref()),
                None if repair_encoded.is_none() => (track.test_crc, track.repeat_read.as_ref()),
                None => (None, None),
            };
            if let Some(test_crc) = test_crc {
                track_field(&mut out, test_crc_label, &format!("{test_crc:08X}"));
            }
            if let Some(crc) = original_read.and_then(|read| read.copy_crc) {
                track_field(&mut out, "Drive read Copy CRC", &format!("{crc:08X}"));
            }
            if let Some(crc) = track.eac_crc {
                let label = if repair_encoded.is_some() {
                    "Repaired PCM CRC"
                } else {
                    "Copy CRC"
                };
                track_field(&mut out, label, &format!("{crc:08X}"));
            }
            if let Some(repeat) = repeat_read {
                if !repeat.consistent || !repeat.matches_copy_crc {
                    repeat_unverified_tracks.push(format!("{:02}", track.number));
                }
                let status = if repeat.limit_reached {
                    "EAC CRC MISMATCH (repeat limit reached)"
                } else if !repeat.consistent {
                    "EAC CRC unverified (incomplete or inconsistent repeat-read evidence)"
                } else if !repeat.matches_copy_crc {
                    "EAC CRC consistent but DIFFERS from Copy CRC (encode/decode chain)"
                } else if repeat.crcs.len() > 1 {
                    "EAC CRC consistent after earlier differences"
                } else {
                    "EAC CRC consistent"
                };
                let crcs = repeat
                    .crcs
                    .iter()
                    .map(|crc| format!("{crc:08X}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let crcs = if crcs.is_empty() {
                    String::new()
                } else {
                    format!(" [{crcs}]")
                };
                track_field(
                    &mut out,
                    repeat_label,
                    &format!(
                        "{} complete reads (need {} matches), {status}{crcs}",
                        repeat.passes, repeat.required_matches
                    ),
                );
            }
            if let Some(v1) = track.ar_v1 {
                track_field(&mut out, "AccurateRip v1 CRC", &format!("{v1:08X}"));
            }
            if let Some(v2) = track.ar_v2 {
                track_field(&mut out, "AccurateRip v2 CRC", &format!("{v2:08X}"));
            }
            // EAC 逐轨 AR 行带本地 CRC 括号（如 `Accurately ripped (confidence 12)  [14DFB472]`）。
            let mut ar_line = track.ar.summary_line(self.offset_verified());
            if let Some(bracket) = track.ar_crc_bracket() {
                ar_line.push_str("  ");
                ar_line.push_str(&bracket);
            }
            track_field(&mut out, "AccurateRip", &ar_line);
            if let Some(sha256) = &track.sha256 {
                track_field(&mut out, "SHA-256", sha256);
            }
            if repair_encoded.is_some() {
                track_field(&mut out, "Drive read errors", &track.errors.to_string());
                if let Some(read) = original_read {
                    track_field(
                        &mut out,
                        "Drive read Copy",
                        if read.copy_ok { "OK" } else { "NOT OK" },
                    );
                }
                track_field(&mut out, "Copy", "N/A (CTDB-repaired PCM)");
            } else {
                track_field(&mut out, "Errors", &track.errors.to_string());
                track_field(
                    &mut out,
                    "Copy",
                    if track.copy_ok { "OK" } else { "NOT OK" },
                );
            }
            // R107：逐轨歌词来源/状态（只写状态/文件名，不写歌词正文）。
            if let Some(lyrics_track) = self
                .lyrics
                .as_ref()
                .and_then(|lyrics| lyrics.track(track.number))
            {
                track_field(&mut out, "Lyrics", &lyrics_track.describe());
            }
            let _ = writeln!(out);
        }

        // CTDB
        if let Some(ctdb) = &self.ctdb {
            let label = if repair_encoded.is_some() {
                "CTDB status (drive read)"
            } else {
                "CTDB status"
            };
            field(
                &mut out,
                label,
                &ctdb.verdict.summary_line(self.offset_verified()),
            );
            for track in &ctdb.per_track {
                field(
                    &mut out,
                    &format!("CTDB track {:02}", track.number),
                    &track.status,
                );
            }
            let _ = writeln!(out);
        }

        // R99/R104：CTDB repair 状态（应用/尝试/失败/未应用都写，禁止静默）。
        if let Some(repair) = &self.ctdb_repair {
            field(&mut out, "CTDB repair", &repair.summary_line());
            field(
                &mut out,
                "CTDB repair encoding source",
                if repair.used_for_encoding {
                    "ctdb_repaired (patched PCM; patched WAV kept as evidence)"
                } else {
                    "original_read (patched result not used for final artifacts)"
                },
            );
            if let Some(recheck) = &repair.ar_recheck_after {
                field(&mut out, "CTDB repair AR recheck", recheck);
            }
            for file in &repair.patched_files {
                field(&mut out, "CTDB repair patched file", file);
            }
            let _ = writeln!(out);
        }

        // 输出文件
        if !self.outputs.is_empty() {
            let _ = writeln!(out, "Output files");
            let _ = writeln!(out);
            for output in &self.outputs {
                let sha = output.sha256.as_deref().unwrap_or("-");
                let size = output
                    .size_bytes
                    .map(|bytes| bytes.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let _ = writeln!(
                    out,
                    "     [{:<5}] {}  sha256={}  bytes={}",
                    output.kind.label(),
                    output.path,
                    sha,
                    size
                );
            }
            let _ = writeln!(out);
        }

        // 备注
        if !self.notes.is_empty() {
            let _ = writeln!(out, "Notes");
            let _ = writeln!(out);
            for note in &self.notes {
                let _ = writeln!(out, "  - {note}");
            }
            let _ = writeln!(out);
        }

        // 汇总
        let summary = if self.tracks.is_empty() {
            // `.all()` 对空集合恒为 true：必须显式区分「空轨」，否则会误报
            // "AccurateRip not checked" 让空 log 看起来像正常未校验结果。
            "No tracks were ripped (empty log)"
        } else if self.has_unreliable_mismatch() {
            // R93 C：偏移未验证时 AR/CTDB mismatch 不能判「校验不通过」。
            "Read offset UNVERIFIED: AR/CTDB mismatch does not prove the rip is bad \
             (verification conclusion unreliable)"
        } else if self.all_accurate() {
            "All tracks accurately ripped"
        } else if self
            .tracks
            .iter()
            .all(|track| matches!(track.ar, ArVerdict::DatabaseMissing))
        {
            // 全部音轨都「不在 AccurateRip 数据库」时，不能写 misleading 的
            // "Some tracks could not be verified" / "All tracks accurately ripped"。
            "None of the tracks are present in the AccurateRip database"
        } else if self
            .tracks
            .iter()
            .all(|track| matches!(track.ar, ArVerdict::NetworkError))
        {
            // 全部网络/服务器错误：不能归入 "offline or disabled"（用户可能在线）。
            "AccurateRip lookup failed for all tracks (network/server error; rip not verified)"
        } else if self
            .tracks
            .iter()
            .all(|track| matches!(track.ar, ArVerdict::NotChecked | ArVerdict::NetworkError))
        {
            "AccurateRip not checked (offline or disabled)"
        } else {
            "Some tracks could not be verified as accurate"
        };
        let _ = writeln!(out, "{summary}");
        // 汇总未通过光驱重复读取核对的轨道。
        if !repeat_unverified_tracks.is_empty() {
            let scope = if repair_encoded.is_some() {
                "Original drive Test & copy"
            } else {
                "Test & copy"
            };
            let _ = writeln!(
                out,
                "{scope}: repeat-read verification failed on track(s) {} (see per-track `{repeat_label}`)",
                repeat_unverified_tracks.join(", ")
            );
        }
        // 原始 PCM 沿用 EAC 的 Copy 判定。修复后 PCM 单独报告光驱读错。
        let total_errors = self.total_errors();
        if self.tracks.is_empty() {
            let _ = writeln!(out, "No track results to report");
        } else if repair_encoded.is_some() {
            let _ = writeln!(out, "Test & copy: not applicable to CTDB-repaired FLAC");
            if total_errors > 0 {
                let _ = writeln!(
                    out,
                    "Original drive read: {total_errors} errors occurred"
                );
            }
        } else if total_errors == 0 && self.tracks.iter().all(|track| track.copy_ok) {
            let _ = writeln!(out, "No errors occurred");
        } else if total_errors == 0 {
            let _ = writeln!(out, "There were errors");
        } else {
            let _ = writeln!(out, "{total_errors} errors occurred");
        }
        let _ = writeln!(out, "End of status report");
        let _ = writeln!(out);

        // 自校验行：对以上全部 body 计算 SHA-256（不伪造 EAC 的 Log checksum）
        let checksum = sha256_hex(out.as_bytes());
        let _ = writeln!(out, "{LOG_CHECKSUM_PREFIX}{checksum}");
        out
    }

    /// 渲染 JSON sidecar（pretty，末尾换行）。
    pub fn render_json(&self) -> Result<String, serde_json::Error> {
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    /// 解析 JSON sidecar。
    pub fn parse_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }
}

fn field(out: &mut String, label: &str, value: &str) {
    let _ = writeln!(out, "{label:<27}: {value}");
}

fn track_field(out: &mut String, label: &str, value: &str) {
    let _ = writeln!(out, "     {label:<24}: {value}");
}

fn yes_no(value: bool) -> &'static str {
    if value { "Yes" } else { "No" }
}

/// 找到自校验 footer 的行首位置（`LOG_CHECKSUM_PREFIX` 必须位于行首）。
///
/// 不能对全文做子串搜索：曲目标题/备注里出现同样文本时会被误当成校验行，
/// 甚至可伪造通过。渲染器只把校验行放在最后一行行首。
fn checksum_footer_start(text: &str) -> Option<usize> {
    text.match_indices(LOG_CHECKSUM_PREFIX)
        .filter(|(index, _)| *index == 0 || text.as_bytes().get(index - 1) == Some(&b'\n'))
        .map(|(index, _)| index)
        .last()
}

/// 校验文本 log 末尾的自校验行。
///
/// 对**行首** `SHA256(log body) = ` 之前的所有字节（UTF-8）重算 SHA-256 并比较；
/// 缺失/格式错误返回 `false`。行内出现同样文本（如曲目标题）不会影响匹配。
pub fn verify_log_checksum(text: &str) -> bool {
    let Some(position) = checksum_footer_start(text) else {
        return false;
    };
    let body = &text[..position];
    let recorded = text[position + LOG_CHECKSUM_PREFIX.len()..].trim();
    recorded.len() == 64
        && recorded.bytes().all(|byte| byte.is_ascii_hexdigit())
        && recorded.eq_ignore_ascii_case(&sha256_hex(body.as_bytes()))
}

/// SHA-256 轮常量（FIPS 180-4）。
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-256 初始状态（FIPS 180-4）。
const SHA256_INIT: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// 流式 SHA-256（FIPS 180-4，零新增依赖）。
///
/// 与 `sha256_hex` 的一次性接口相比：
/// - `update()` 可以分块喂入，内部只在栈上维护 64 B 缓冲与 8 个状态字；
/// - **不复制/不扩容输入**：对 400–700 MB 的 FLAC/WAV 镜像做校验时内存峰值
///   不随文件大小增长（旧实现把整个 `&[u8]` 拷进 padding Vec，瞬时翻倍内存）；
/// - `finalize()` 的尾部补齐只在 128 B 栈缓冲区里构造，不再 `Vec` 分配。
///
/// 典型用法：`sha256_file()`（内部按 1 MiB 块流式读）或
/// `Sha256::new().update(a).update(b).hex()`。
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffered: usize,
    length_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// 新建空 hasher。
    pub fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buffer: [0u8; 64],
            buffered: 0,
            length_bytes: 0,
        }
    }

    /// 追加一段数据（可多次调用；支持任意长度、任意边界）。
    pub fn update(&mut self, data: &[u8]) -> &mut Self {
        self.length_bytes = self.length_bytes.wrapping_add(data.len() as u64);
        let mut remaining = data;

        // 先补满当前 64 B 缓冲（只在缓冲跨块时拷贝一次）。
        if self.buffered > 0 {
            let take = (64 - self.buffered).min(remaining.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&remaining[..take]);
            self.buffered += take;
            remaining = &remaining[take..];
            if self.buffered == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffered = 0;
            }
        }

        // 整块直接 zero-copy 压缩（不经过缓冲）。
        while remaining.len() >= 64 {
            let (block, rest) = remaining.split_at(64);
            self.compress(block);
            remaining = rest;
        }

        // 余数留到下次 update/finalize。
        if !remaining.is_empty() {
            self.buffer[..remaining.len()].copy_from_slice(remaining);
            self.buffered = remaining.len();
        }
        self
    }

    /// 完成计算并返回 32 字节摘要（消费 self）。
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.length_bytes.wrapping_mul(8);
        let buffered = self.buffered;
        // 尾部最多两块：buffered=0..55 → 1 块；56..63 → 2 块。仅 128 B 栈缓冲。
        let mut tail = [0u8; 128];
        tail[..buffered].copy_from_slice(&self.buffer[..buffered]);
        tail[buffered] = 0x80;
        let padded_len = if buffered < 56 { 64 } else { 128 };
        tail[padded_len - 8..padded_len].copy_from_slice(&bit_len.to_be_bytes());

        let mut offset = 0usize;
        while offset < padded_len {
            let mut block = [0u8; 64];
            block.copy_from_slice(&tail[offset..offset + 64]);
            self.compress(&block);
            offset += 64;
        }

        let mut digest = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    /// 完成计算并返回小写十六进制（64 字符）。
    pub fn hex(self) -> String {
        let digest = self.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
        }
        hex
    }

    /// 压缩一个 64 B 块（`block.len()` 必须 >= 64；只读前 64 B）。
    fn compress(&mut self, block: &[u8]) {
        let mut w = [0u32; 64];
        for (index, word) in block[..64].chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }

        let mut a = self.state[0];
        let mut b = self.state[1];
        let mut c = self.state[2];
        let mut d = self.state[3];
        let mut e = self.state[4];
        let mut f = self.state[5];
        let mut g = self.state[6];
        let mut h = self.state[7];

        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(choose)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(majority);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// 一次计算 SHA-256（小写十六进制；内部走 [`Sha256`] 流式实现，不做整块拷贝）。
///
/// Cargo.toml 只有 `sha1`（DiscID 用）；为避免新增依赖，SHA-256 在本模块内联实现
/// （FIPS 180-4），并用公开测试向量验证。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.hex()
}

/// 流式计算文件 SHA-256（小写十六进制），内存占用与文件大小无关。
///
/// 按 1 MiB 块读取；用于 log 的 `outputs[].sha256` 清单，避免把 400–700 MB
/// 镜像整体读入内存。
pub fn sha256_file(path: impl AsRef<std::path::Path>) -> std::io::Result<String> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.hex())
}

/// 由 `Toc` 构造逐轨 TOC 表格（便利函数；等价于 [`RipLog::toc_table_from`]）。
pub fn toc_log(toc: &Toc) -> Vec<TocTrackLog> {
    RipLog::toc_table_from(toc)
}

/// 把帧数格式化为 log 里的 `M:SS.FF`（例如 `Length 6:17.49`）。
pub fn format_log_duration(frames: u32) -> String {
    let minutes = frames / 4500;
    let seconds = (frames / 75) % 60;
    let rest = frames % 75;
    format!("{minutes}:{seconds:02}.{rest:02}")
}

/// 把帧数格式化为 EAC `Pre-gap length` 的 `H:MM:SS.FF`。
///
/// 例：150 帧 → `0:00:02.00`（Track 1 标准 2 s lead-in），108 帧 → `0:00:01.33`。
/// 小时位按 EAC 用单数字（`0:`），分钟/秒/帧两位。
pub fn format_pregap_hmsf(frames: u32) -> String {
    let hours = frames / (75 * 60 * 60);
    let minutes = (frames / (75 * 60)) % 60;
    let seconds = (frames / 75) % 60;
    let rest = frames % 75;
    format!("{hours}:{minutes:02}:{seconds:02}.{rest:02}")
}

/// 毫秒 → `M:SS.FF`。
pub fn millis_to_log_duration(millis: u64) -> String {
    let frames = ((millis * 75) / 1000) as u32;
    format_log_duration(frames)
}

/// 帧数 → 人类可读 `M:SS`（信息性）。
pub fn format_log_seconds(frames: u32) -> String {
    let millis = frames_to_millis(frames);
    format!("{}:{:02}", millis / 60_000, (millis / 1000) % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::toc::{Toc, TrackKind};

    fn sample_toc() -> Toc {
        Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (28_324, TrackKind::Audio, Some(28_245)),
                (46_110, TrackKind::Audio, None),
            ],
            238_034,
        )
        .unwrap()
    }

    fn sample_log() -> RipLog {
        RipLog {
            schema_version: LOG_SCHEMA_VERSION,
            generated_at: "2026-11-27T12:00:00+08:00".to_string(),
            tool: ToolInfo {
                name: "Blushift".to_string(),
                version: "0.1.0".to_string(),
            },
            album_performer: Some("Bloc Party".to_string()),
            album_title: Some("Silent Alarm".to_string()),
            metadata_source: None,
            lyrics: None,
            identifiers: DiscIdentifiers {
                cddb_id: Some(0xB90C_650D),
                mb_discid: Some("KnpGsLhvH.lPrNc1PBL21lb9Bg4-".to_string()),
                ar_id1: Some(0x0019_d4c3),
                ar_id2: Some(0x00fe_8924),
                audio_tracks: Some(2),
            },
            drive: DriveLogInfo {
                vendor: "PIONEER ".to_string(),
                product: "BD-RW   BDR-UD04".to_string(),
                firmware: Some("1.14".to_string()),
                read_offset: 667,
                offset_source: OffsetSource::AccurateRipTable,
                offset_submissions: Some(255),
                offset_table_source: Some(crate::cd::offsets::OffsetTableOrigin::Bundled),
                offset_table_records: Some(4_916),
                offset_table_date: Some("2026-11-01".to_string()),
                offset_verified: true,
                offset_calibration: None,
            },
            read_mode: ReadModeLog {
                mode: ReadModeLog::mode_for_paranoia_level(3).to_string(),
                paranoia_level: 3,
                max_retries: 10,
                repeat_rips: 2,
                read_speed: None,
                attempts: 1,
                retry_rounds: 0,
                c2_pointers: false,
                // 样例代表当前 cyanrip 后端：未查询/未利用 accurate stream，不得写 Yes。
                accurate_stream: false,
                cache_defeat: false,
                overread_leadin_leadout: true,
                fill_missing_with_silence: true,
            },
            gap_policy: "Appended to previous track (EAC-style)".to_string(),
            htoa: HtoaLog {
                present: false,
                frames: 0,
                kept_separate: false,
                file_name: None,
                unverified: false,
                unverified_reason: None,
            },
            toc: RipLog::toc_table_from(&sample_toc()),
            tracks: vec![
                TrackLog {
                    number: 1,
                    filename: Some("01 - Like Eating Glass.flac".to_string()),
                    title: Some("Like Eating Glass".to_string()),
                    start_lba: 0,
                    length_frames: 28_324,
                    pregap_frames: 0,
                    peak_level_percent: Some(98.4),
                    pre_emphasis: false,
                    track_quality_percent: Some(100.0),
                    test_crc: Some(0xB472_8E10),
                    eac_crc: Some(0xB472_8E10),
                    ar_v1: Some(0xD7E7_CDAE),
                    ar_v2: Some(0x14DF_B472),
                    ar: ArVerdict::Accurate {
                        confidence: 12,
                        version: 2,
                    },
                    sha256: Some(
                        "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
                            .to_string(),
                    ),
                    copy_ok: true,
                    errors: 0,
                    repeat_read: Some(RepeatReadLog {
                        required_matches: 2,
                        passes: 3,
                        consistent: true,
                        matches_copy_crc: true,
                        limit_reached: false,
                        crcs: vec![0xB472_8E10],
                    }),
                },
                TrackLog {
                    number: 2,
                    filename: None,
                    title: None,
                    start_lba: 28_324,
                    length_frames: 17_786,
                    pregap_frames: 79,
                    peak_level_percent: None,
                    pre_emphasis: true,
                    track_quality_percent: Some(98.7),
                    test_crc: None,
                    eac_crc: Some(0x581D_1F4C),
                    ar_v1: Some(0xCDF8_3650),
                    ar_v2: Some(0xCEB3_1D04),
                    ar: ArVerdict::NotChecked,
                    sha256: None,
                    copy_ok: true,
                    errors: 0,
                    repeat_read: None,
                },
            ],
            ctdb: Some(CtdbLog {
                verdict: CtdbVerdict::Verified {
                    confidence: 12,
                    matched_offset: None,
                    track_crcs_checked: 2,
                    track_crc_mismatches: 0,
                    entry_index: Some(0),
                    ctdb_id: Some(0x1234_5678),
                },
                per_track: vec![
                    CtdbTrackLog {
                        number: 1,
                        status: "(12/12) Accurately ripped".to_string(),
                    },
                    CtdbTrackLog {
                        number: 2,
                        status: "not in database".to_string(),
                    },
                ],
            }),
            ctdb_repair: None,
            outputs: vec![
                OutputFileLog {
                    kind: OutputKind::Image,
                    path: "Silent Alarm.flac".to_string(),
                    sha256: Some("00".repeat(32)),
                    size_bytes: Some(123_456_789),
                },
                OutputFileLog {
                    kind: OutputKind::Cue,
                    path: "Silent Alarm.cue".to_string(),
                    sha256: Some("11".repeat(32)),
                    size_bytes: Some(1_234),
                },
            ],
            notes: vec!["C2 pointers not available on this drive".to_string()],
        }
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"The quick brown fox jumps over the lazy dog"),
            "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
        );
        // 长输入跨多个 64 字节块
        let long = vec![0x61u8; 1000];
        assert_eq!(
            sha256_hex(&long),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    #[test]
    fn sha256_padding_boundaries_are_streamed_correctly() {
        // 55/56/63/64/65/119/120 字节钉死 padding 分支（buffered < 56 → 1 块，
        // >= 56 → 2 块；64/120 恰好整块）。期望值由 Python hashlib 独立计算。
        let cases: [(usize, &str); 8] = [
            (
                55,
                "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
            ),
            (
                56,
                "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
            ),
            (
                63,
                "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34",
            ),
            (
                64,
                "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
            ),
            (
                65,
                "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0",
            ),
            (
                119,
                "31eba51c313a5c08226adf18d4a359cfdfd8d2e816b13f4af952f7ea6584dcfb",
            ),
            (
                120,
                "2f3d335432c70b580af0e8e1b3674a7c020d683aa5f73aaaedfdc55af904c21c",
            ),
            (
                1000,
                "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3",
            ),
        ];
        for (length, expected) in cases {
            let data = vec![0x61u8; length];
            assert_eq!(sha256_hex(&data), expected, "length {length}");
        }
        // 1 MiB NIST 向量：证明大输入流式实现与标准一致
        assert_eq!(
            sha256_hex(&vec![0x61u8; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_streaming_updates_match_one_shot() {
        // 任意分块边界（含 1 字节块）都必须与一次性计算一致 → 验证跨块缓冲。
        let data: Vec<u8> = (0..500u32)
            .map(|i| (i.wrapping_mul(37) % 251) as u8)
            .collect();
        let expected = sha256_hex(&data);
        for chunk in [1usize, 3, 7, 63, 64, 65, 127, 128, 129, 499] {
            let mut hasher = Sha256::new();
            for part in data.chunks(chunk) {
                hasher.update(part);
            }
            assert_eq!(hasher.hex(), expected, "chunk size {chunk}");
        }
        // 空输入、分段全空
        let mut empty = Sha256::new();
        empty.update(b"abc").update(b"");
        assert_eq!(
            empty.hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_file_streams_from_disk() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = format!(
            "blushift-r17-sha-{}-{}.bin",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(unique);
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let hashed = sha256_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(hashed, sha256_hex(&data));
        assert_eq!(hashed.len(), 64);
        // 缺失文件返回 IO 错误（不 panic）
        assert!(sha256_file("definitely/not/a/file.bin").is_err());
    }

    #[test]
    fn renders_eac_style_text_log_with_checksum() {
        let log = sample_log();
        let text = log.render_text();
        assert!(text.starts_with("Blushift secure CD ripper log\n"));
        assert!(text.contains("Blushift 0.1.0"));
        assert!(text.contains("PIONEER BD-RW   BDR-UD04"));
        assert!(text.contains("+667 (255 submissions)"));
        assert!(text.contains("C2 pointers"));
        assert!(text.contains("TOC of the extracted CD"));
        assert!(text.contains("Track | Type  |   Start  |  Length  | Start sector | End sector"));
        // TOC 表增加 Type 列，数据轨可区分
        assert!(text.contains("  1  | Audio |"));
        assert!(text.contains("  2  | Audio |"));
        assert!(text.contains("Track 01"));
        assert!(text.contains("B4728E10"));
        assert!(text.contains("D7E7CDAE"));
        assert!(text.contains("Accurately ripped (confidence 12)  [14DFB472]"));
        assert!(text.contains("AccurateRip: not checked (offline or disabled)"));
        assert!(text.contains("verified OK (confidence 12)"));
        assert!(
            text.contains("track CRCs 2/2 matched"),
            "EAC log 必须写逐轨 CRC checked/matched：{text}"
        );
        assert!(text.contains("CTDBID 12345678"), "{text}");
        assert!(text.contains("Output files"));
        assert!(text.contains("[image] Silent Alarm.flac"));
        assert!(text.contains("End of status report"));
        assert!(text.contains("Some tracks could not be verified as accurate"));
        assert!(text.contains(LOG_CHECKSUM_PREFIX));
        // 自校验行是最后一行
        let last_line = text.trim_end().lines().last().unwrap();
        assert!(last_line.starts_with(LOG_CHECKSUM_PREFIX));
        assert_eq!(last_line.len(), LOG_CHECKSUM_PREFIX.len() + 64);
        assert!(verify_log_checksum(&text));
    }

    #[test]
    fn renders_r103_test_copy_quality_and_ar_offset_fields() {
        // R103：Test CRC/Repeat reads/Track quality/Pre-emphasis + EAC 字段事实。
        let text = sample_log().render_text();
        assert!(text.contains("Null samples used in CRC"), "{text}");
        assert!(text.contains("Delete leading/trailing silence"), "{text}");
        assert!(text.contains("Test CRC"));
        assert!(text.contains("Test CRC                : B4728E10"));
        assert!(text.contains("Copy CRC                : B4728E10"));
        assert!(text.contains("Track quality           : 100.0 %"));
        assert!(text.contains("Repeat reads"));
        assert!(text.contains("3 complete reads (need 2 matches), EAC CRC consistent"));
        assert!(text.contains("Pre-emphasis"));
        assert!(!text.contains("Test & copy: repeat-read verification failed"));

        let mut log = sample_log();
        let repeat = log.tracks[0].repeat_read.as_mut().unwrap();
        repeat.passes = 5;
        repeat.crcs = vec![1, 2, 0xB472_8E10];
        let text = log.render_text();
        assert!(text.contains(
            "EAC CRC consistent after earlier differences [00000001, 00000002, B4728E10]"
        ));
        assert!(text.contains("Test CRC                : B4728E10"));
        assert!(text.contains("Copy                    : OK"));
        assert!(!text.contains("Test & copy: repeat-read verification failed"));

        // 不一致 → 不写 Test CRC（不伪造 test&copy 通过）+ 明确汇总行。
        let mut log = sample_log();
        log.tracks[0].test_crc = None;
        log.tracks[0].copy_ok = false;
        log.tracks[0].repeat_read = Some(RepeatReadLog {
            required_matches: 2,
            passes: 4,
            consistent: false,
            matches_copy_crc: true,
            limit_reached: false,
            crcs: vec![0x0000_0001, 0xB472_8E10],
        });
        let text = log.render_text();
        assert!(!text.contains("Test CRC                : B4728E10"));
        assert!(text.contains("Copy                    : NOT OK"));
        assert!(text.contains("EAC CRC unverified"));
        assert!(text.contains("Test & copy: repeat-read verification failed on track(s) 01"));
        assert!(verify_log_checksum(&text));

        // 重复读取彼此一致但接受 CRC ≠ 本地 Copy CRC：不写 Test CRC，明确链路可疑。
        let mut log = sample_log();
        log.tracks[0].test_crc = None;
        log.tracks[0].copy_ok = false;
        log.tracks[0].repeat_read = Some(RepeatReadLog {
            required_matches: 2,
            passes: 3,
            consistent: true,
            matches_copy_crc: false,
            limit_reached: false,
            crcs: vec![0x1111_2222],
        });
        let text = log.render_text();
        assert!(!text.contains("Test CRC                : B4728E10"));
        assert!(text.contains("DIFFERS from Copy CRC"));
        assert!(text.contains("Test & copy: repeat-read verification failed on track(s) 01"));
        assert!(verify_log_checksum(&text));
    }

    #[test]
    fn verify_log_checksum_detects_tampering() {
        let text = sample_log().render_text();
        assert!(verify_log_checksum(&text));
        let tampered = text.replace("confidence 12", "confidence 13");
        assert!(!verify_log_checksum(&tampered));
        assert!(!verify_log_checksum("no checksum here"));
        // 修改校验行本身也要失败
        let mut chars: Vec<char> = text.chars().collect();
        let start = text.rfind(LOG_CHECKSUM_PREFIX).unwrap() + LOG_CHECKSUM_PREFIX.len();
        chars[start] = if chars[start] == '0' { '1' } else { '0' };
        let forged: String = chars.into_iter().collect();
        assert!(!verify_log_checksum(&forged));
    }

    #[test]
    fn all_accurate_summary_and_error_summary() {
        let mut log = sample_log();
        log.tracks[1].ar = ArVerdict::Accurate {
            confidence: 5,
            version: 1,
        };
        let text = log.render_text();
        assert!(text.contains("All tracks accurately ripped"));
        assert!(!text.contains("Some tracks could not be verified"));

        let mut log = sample_log();
        log.tracks[0].errors = 2;
        log.tracks[0].copy_ok = false;
        log.tracks[1].copy_ok = false;
        let text = log.render_text();
        assert!(text.contains("2 errors occurred"));
        assert!(text.contains("NOT OK"));
    }

    #[test]
    fn copy_not_ok_with_zero_errors_is_not_reported_as_no_errors() {
        // EAC 口径：copy_ok=false（CRC mismatch / 中断）时即使 errors 计数为 0，
        // 日志尾部也必须写 "There were errors"，不能写 "No errors occurred"。
        let mut log = sample_log();
        log.tracks[0].copy_ok = false;
        let text = log.render_text();
        assert!(text.contains("There were errors"), "{text}");
        assert!(!text.contains("No errors occurred"), "{text}");
        assert!(text.contains("NOT OK"), "{text}");

        // 所有轨都 Copy OK 且零错误时仍写 EAC 的 "No errors occurred"。
        let clean = sample_log().render_text();
        assert!(clean.contains("No errors occurred"), "{clean}");
        assert!(!clean.contains("There were errors"), "{clean}");
    }

    #[test]
    fn zero_length_toc_track_does_not_underflow_end_sector() {
        let mut log = sample_log();
        log.toc = vec![TocTrackLog {
            number: 1,
            kind: "audio".to_string(),
            start_lba: 1_000,
            length_frames: 0,
            pregap_frames: 0,
        }];
        let text = log.render_text();
        let row = text
            .lines()
            .find(|line| line.contains("| Audio |"))
            .expect("TOC row");
        // 0 长度轨没有 End sector：必须显示 "-"，不能显示 `start - 1`（999）。
        assert_eq!(row.rsplit('|').next().unwrap().trim(), "-", "{row}");
        assert!(!row.contains("999"), "{row}");
        assert!(verify_log_checksum(&text));
    }

    #[test]
    fn pregap_length_uses_eac_hmsf_and_track_one_leadin() {
        assert_eq!(format_pregap_hmsf(0), "0:00:00.00");
        assert_eq!(format_pregap_hmsf(150), "0:00:02.00");
        assert_eq!(format_pregap_hmsf(108), "0:00:01.33");
        assert_eq!(format_pregap_hmsf(150 + 33), "0:00:02.33");

        let text = sample_log().render_text();
        let pregap_line = |number: u8| {
            let mut in_track = false;
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("Track ") {
                    in_track = rest.trim().parse::<u8>().ok() == Some(number);
                    continue;
                }
                if in_track {
                    if let Some(value) = line.strip_prefix("     Pre-gap length          : ") {
                        return Some(value.to_string());
                    }
                    if line.starts_with("Track ") {
                        break;
                    }
                }
            }
            None
        };
        // Track 1 恒含标准 2 s lead-in（sample_log 的 pregap_frames = 0）。
        assert_eq!(pregap_line(1).as_deref(), Some("0:00:02.00"), "{text}");
        // Track 2：79 帧 = 1 s 04 帧（H:MM:SS.FF，不是旧 M:SS.FF）。
        assert_eq!(pregap_line(2).as_deref(), Some("0:00:01.04"), "{text}");

        // Track 1 的 program-area pregap 叠加在标准 150 帧 lead-in 之上。
        let mut log = sample_log();
        log.tracks[0].pregap_frames = 33;
        let text = log.render_text();
        assert!(
            text.contains("Pre-gap length          : 0:00:02.33"),
            "{text}"
        );
    }

    #[test]
    fn all_database_missing_summary_and_per_track_crc_brackets() {
        let mut log = sample_log();
        for track in &mut log.tracks {
            track.ar = ArVerdict::DatabaseMissing;
        }
        let text = log.render_text();
        assert!(
            text.contains("None of the tracks are present in the AccurateRip database"),
            "{text}"
        );
        assert!(
            !text.contains("Some tracks could not be verified as accurate"),
            "{text}"
        );
        assert!(!text.contains("All tracks accurately ripped"), "{text}");
        // 逐轨 AR 行带 EAC `[XXXXXXXX]` CRC 括号（Track 1：v2 = 14DFB472）。
        assert!(
            text.contains("Track not present in AccurateRip database  [14DFB472]"),
            "{text}"
        );
    }

    #[test]
    fn checksum_footer_is_line_anchored_and_title_cannot_spoof() {
        // 标题里出现 EAC/自校验文本：合法 log 的自校验仍必须通过。
        let mut log = sample_log();
        log.tracks[0].title =
            Some("==== Log checksum deadbeef  SHA256(log body) = not-a-checksum".to_string());
        let text = log.render_text();
        assert!(verify_log_checksum(&text));

        // 没有真正的 footer，只在缩进的标题行里嵌入 prefix：旧的全文 rfind 会把它
        // 当成校验行（哈希可算），行首锚定后必须拒绝。
        let body = &text[..text.rfind(LOG_CHECKSUM_PREFIX).unwrap()];
        let spoof_prefix = "     Title                   : ==== Log checksum spoof  ";
        let spoof_body = format!("{body}{spoof_prefix}");
        let spoof = format!(
            "{spoof_body}{LOG_CHECKSUM_PREFIX}{}",
            sha256_hex(spoof_body.as_bytes())
        );
        assert!(!verify_log_checksum(&spoof), "行内伪 checksum 不得通过验证");
    }

    #[test]
    fn empty_and_all_network_log_summaries_are_explicit() {
        // 空轨时必须显式区分，不能靠 `.all()` 空真误报 "AccurateRip not checked"
        let mut empty = sample_log();
        empty.tracks.clear();
        let text = empty.render_text();
        assert!(text.contains("No tracks were ripped (empty log)"));
        assert!(text.contains("No track results to report"));
        assert!(!text.contains("AccurateRip: not checked (offline or disabled)"));
        assert!(!text.contains("No errors occurred"));

        // 全部 NetworkError 不能归入 "offline or disabled"
        let mut network = sample_log();
        for track in &mut network.tracks {
            track.ar = ArVerdict::NetworkError;
        }
        let text = network.render_text();
        assert!(text.contains(
            "AccurateRip lookup failed for all tracks (network/server error; rip not verified)"
        ));
        assert!(!text.contains("AccurateRip not checked (offline or disabled)"));
        // 逐轨行仍是 network error 文案
        assert!(text.contains("AccurateRip: lookup failed (network/server error)"));

        // NotChecked 与 NetworkError 混合：才归入 offline/disabled 汇总
        let mut mixed = sample_log();
        mixed.tracks[0].ar = ArVerdict::NotChecked;
        mixed.tracks[1].ar = ArVerdict::NetworkError;
        let text = mixed.render_text();
        assert!(text.contains("AccurateRip not checked (offline or disabled)"));
    }

    #[test]
    fn total_errors_saturates_on_hostile_json() {
        let mut log = sample_log();
        log.tracks[0].errors = u32::MAX;
        log.tracks[1].errors = 2;
        assert_eq!(log.total_errors(), u32::MAX);
        // 单轨正常情况不受影响
        let mut log = sample_log();
        log.tracks[0].errors = 3;
        log.tracks[1].errors = 4;
        assert_eq!(log.total_errors(), 7);
    }

    #[test]
    fn toc_table_rendering_survives_u32_overflow_fields() {
        // 直接构造被篡改/异常 JSON 产生的 TOC 行：start + length 溢出 u32。
        let mut log = sample_log();
        log.toc = vec![TocTrackLog {
            number: 1,
            kind: "audio".to_string(),
            start_lba: u32::MAX - 5,
            length_frames: 100,
            pregap_frames: 0,
        }];
        let text = log.render_text();
        assert!(text.contains("Type"));
        // 溢出时 End sector 显示 "-"（不 panic、不回绕）
        assert!(text.contains(" |          -"));
    }

    #[test]
    fn inaccurate_verdict_uses_db_max_confidence_name() {
        let verdict = ArVerdict::Inaccurate {
            db_max_confidence: 7,
        };
        assert!(
            verdict
                .summary_line(true)
                .contains("database max confidence 7")
        );
        // R93：偏移未验证 → mismatch 行必须标注结论不可靠。
        let unverified = verdict.summary_line(false);
        assert!(unverified.contains("database max confidence 7"));
        assert!(unverified.contains("read offset UNVERIFIED"));
        assert!(unverified.contains("verification conclusion unreliable"));
        let json = serde_json::to_string(&verdict).unwrap();
        assert!(json.contains("db_max_confidence"));
        let parsed: ArVerdict = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, verdict);
    }

    #[test]
    fn json_sidecar_roundtrips() {
        let log = sample_log();
        let json = log.render_json().unwrap();
        assert!(json.ends_with('\n'));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["schema_version"], serde_json::json!(1));
        assert_eq!(value["drive"]["read_offset"], serde_json::json!(667));
        assert_eq!(
            value["tracks"][0]["ar"]["status"],
            serde_json::json!("accurate")
        );
        assert_eq!(
            value["tracks"][0]["ar"]["confidence"],
            serde_json::json!(12)
        );
        assert_eq!(
            value["drive"]["offset_source"],
            serde_json::json!("accurate_rip_table")
        );
        // R93：来源/记录数/日期/是否验证进入 JSON sidecar。
        assert_eq!(
            value["drive"]["offset_table_source"],
            serde_json::json!("bundled")
        );
        assert_eq!(
            value["drive"]["offset_table_records"],
            serde_json::json!(4916)
        );
        assert_eq!(
            value["drive"]["offset_table_date"],
            serde_json::json!("2026-11-01")
        );
        assert_eq!(value["drive"]["offset_verified"], serde_json::json!(true));
        assert_eq!(
            value["ctdb"]["verdict"]["status"],
            serde_json::json!("verified")
        );
        // 审计：checked / 0 mismatch / entry 定位 / CTDBID 都必须落 JSON。
        assert_eq!(
            value["ctdb"]["verdict"]["track_crcs_checked"],
            serde_json::json!(2)
        );
        assert_eq!(
            value["ctdb"]["verdict"]["track_crc_mismatches"],
            serde_json::json!(0)
        );
        assert_eq!(
            value["ctdb"]["verdict"]["entry_index"],
            serde_json::json!(0)
        );
        assert_eq!(
            value["ctdb"]["verdict"]["ctdb_id"],
            serde_json::json!(0x1234_5678u32)
        );
        assert_eq!(value["outputs"][1]["kind"], serde_json::json!("cue"));

        let parsed = RipLog::parse_json(&json).unwrap();
        assert_eq!(parsed, log);
    }

    #[test]
    fn htoa_line_is_rendered_when_present() {
        let mut log = sample_log();
        log.htoa = HtoaLog {
            present: true,
            frames: 15_220,
            kept_separate: true,
            file_name: Some("00 - HTOA.flac".to_string()),
            unverified: false,
            unverified_reason: None,
        };
        let text = log.render_text();
        assert!(text.contains("Present (15220 frames)"));
        assert!(text.contains("kept separately as \"00 - HTOA.flac\""));
    }

    #[test]
    fn unverified_htoa_is_rendered_not_as_not_present() {
        // W1：候选 >150 帧但没有可核对 PCM → log 必须写 Unverified + 原因，
        // 绝不能显示成 "Not present"（会让用户误以为该盘没有隐藏轨）。
        let mut log = sample_log();
        log.htoa = HtoaLog {
            present: false,
            frames: 300,
            kept_separate: false,
            file_name: None,
            unverified: true,
            unverified_reason: Some("候选区间 PCM 缺失或长度不符".to_string()),
        };
        log.notes = vec!["HTOA 候选 300 帧但无法核对 PCM：未认定、未导出".to_string()];
        let text = log.render_text();
        assert!(text.contains("Unverified (candidate 300 frames"), "{text}");
        assert!(text.contains("候选区间 PCM 缺失或长度不符"), "{text}");
        assert!(
            !text
                .lines()
                .any(|line| line.starts_with("HTOA") && line.contains("Not present")),
            "未验证候选不得渲染成 Not present：{text}"
        );
        // notes 也要写进文本 log。
        assert!(text.contains("未认定、未导出"), "{text}");
    }

    #[test]
    fn default_zero_offset_is_flagged() {
        let mut log = sample_log();
        log.drive.offset_source = OffsetSource::DefaultZero;
        log.drive.offset_submissions = None;
        log.drive.offset_verified = false;
        let text = log.render_text();
        assert!(text.contains("+0"));
        assert!(text.contains("Offset warning"));
        assert!(text.contains("NOT accurate"));
        // R93 C：未验证偏移必须显示「校验结论不可靠」。
        assert!(text.contains("Offset reliability"));
        assert!(text.contains("verification conclusion unreliable"));
    }

    #[test]
    fn unverified_offset_mismatch_never_reads_as_failed_verification() {
        // 偏移未验证 + AR 不匹配 + CTDB 差异：log 的行/汇总都必须标注结论不可靠，
        // 不能只写 "Cannot be verified as accurate" 让用户当成 rip 失败。
        let mut log = sample_log();
        log.drive.offset_source = OffsetSource::DefaultZero;
        log.drive.read_offset = 0;
        log.drive.offset_verified = false;
        log.drive.offset_table_source = None;
        log.drive.offset_table_records = None;
        log.drive.offset_table_date = None;
        for track in &mut log.tracks {
            track.ar = ArVerdict::Inaccurate {
                db_max_confidence: 12,
            };
        }
        log.ctdb = Some(CtdbLog {
            verdict: CtdbVerdict::Differs { samples: Some(5) },
            per_track: Vec::new(),
        });
        let text = log.render_text();
        assert!(text.contains("read offset UNVERIFIED"), "{text}");
        assert!(
            text.contains("Read offset UNVERIFIED: AR/CTDB mismatch does not prove the rip is bad"),
            "{text}"
        );
        assert!(!text.contains("Some tracks could not be verified as accurate"));
        assert!(!text.contains("differs in 5 samples\n"), "{text}");

        // 偏移已验证时保留原有措辞（不把真实 mismatch 标成不可靠）。
        let mut verified = sample_log();
        for track in &mut verified.tracks {
            track.ar = ArVerdict::Inaccurate {
                db_max_confidence: 12,
            };
        }
        verified.ctdb = Some(CtdbLog {
            verdict: CtdbVerdict::Differs { samples: Some(5) },
            per_track: Vec::new(),
        });
        let text = verified.render_text();
        assert!(!text.contains("read offset UNVERIFIED"));
        assert!(text.contains("Some tracks could not be verified as accurate"));
        assert!(text.contains("differs in 5 samples"));
    }

    #[test]
    fn legacy_json_sidecar_without_offset_verified_is_conservatively_unverified() {
        // 旧 sidecar（R93 之前）没有 offset_table_source/offset_verified 字段：
        // 反序列化必须成功，且 offset_verified() 按 false（保守，不把未验证当验证）。
        let log = sample_log();
        let mut value: serde_json::Value =
            serde_json::from_str(&log.render_json().unwrap()).unwrap();
        let drive = value["drive"].as_object_mut().unwrap();
        drive.remove("offset_verified");
        drive.remove("offset_table_source");
        drive.remove("offset_table_records");
        drive.remove("offset_table_date");
        let parsed = RipLog::parse_json(&serde_json::to_string(&value).unwrap()).unwrap();
        assert!(!parsed.offset_verified());
        assert_eq!(parsed.drive.offset_table_source, None);
    }

    #[test]
    fn toc_table_from_toc_includes_pregap_and_data_tracks() {
        // Enhanced CD：音频轨后接数据轨。TOC 表里音频轨长度必须是**音频区**长度
        // （扣 11400 帧 session 间隔），数据轨用物理长度。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (30_000, TrackKind::Data, Some(29_900)),
            ],
            60_000,
        )
        .unwrap();
        assert_eq!(toc_log(&toc)[0].length_frames, 0);
        let toc = toc.with_audio_leadout_override(18_600).unwrap();
        let table = toc_log(&toc);
        assert_eq!(table.len(), 2);
        assert_eq!(table[0].kind, "audio");
        assert_eq!(table[0].length_frames, 30_000 - 11_400);
        assert_eq!(table[1].kind, "data");
        assert_eq!(table[1].pregap_frames, 100);
        // 数据轨仍按物理差
        assert_eq!(table[1].length_frames, 30_000);
        // 纯音频盘：TOC 表长度与物理一致
        let pure = Toc::from_starts(&[0, 15_000, 45_000], 67_500).unwrap();
        let table = toc_log(&pure);
        assert_eq!(table[2].length_frames, 22_500);
    }

    #[test]
    fn duration_helpers() {
        assert_eq!(format_log_duration(0), "0:00.00");
        assert_eq!(format_log_duration(150), "0:02.00");
        assert_eq!(format_log_duration(28_324), "6:17.49");
        assert_eq!(format_log_seconds(238_034), "52:53");
        assert_eq!(millis_to_log_duration(2_000), "0:02.00");
    }

    #[test]
    fn ctdb_verified_log_serde_backward_compatible() {
        // 旧 sidecar 没有 checked / entry / CTDBID → 反序列化成功（默认 0/None）。
        // 0 mismatch 必须继续写出：旧版本「省略 0」让审计无法区分 0 与未记录。
        let legacy: CtdbVerdict =
            serde_json::from_str(r#"{"status":"verified","confidence":12}"#).unwrap();
        assert_eq!(
            legacy,
            CtdbVerdict::Verified {
                confidence: 12,
                matched_offset: None,
                track_crcs_checked: 0,
                track_crc_mismatches: 0,
                entry_index: None,
                ctdb_id: None,
            }
        );
        assert_eq!(
            serde_json::to_string(&legacy).unwrap(),
            r#"{"status":"verified","confidence":12,"track_crcs_checked":0,"track_crc_mismatches":0}"#
        );

        let with_details: CtdbVerdict = serde_json::from_str(
            r#"{"status":"verified","confidence":12,"matched_offset":48,"track_crcs_checked":3,"track_crc_mismatches":1,"entry_index":2,"ctdb_id":305419896}"#,
        )
        .unwrap();
        assert_eq!(
            with_details,
            CtdbVerdict::Verified {
                confidence: 12,
                matched_offset: Some(48),
                track_crcs_checked: 3,
                track_crc_mismatches: 1,
                entry_index: Some(2),
                ctdb_id: Some(0x1234_5678),
            }
        );
        let json = serde_json::to_string(&with_details).unwrap();
        assert!(json.contains(r#""matched_offset":48"#), "{json}");
        assert!(json.contains(r#""track_crcs_checked":3"#), "{json}");
        assert!(json.contains(r#""track_crc_mismatches":1"#), "{json}");
        assert!(json.contains(r#""entry_index":2"#), "{json}");
        assert!(json.contains(r#""ctdb_id":305419896"#), "{json}");

        // `Some(0)` 与 `None` 都在 offset 0 语义下保持旧文案。
        let zero_offset = CtdbVerdict::Verified {
            confidence: 12,
            matched_offset: Some(0),
            track_crcs_checked: 0,
            track_crc_mismatches: 0,
            entry_index: None,
            ctdb_id: None,
        };
        let json = serde_json::to_string(&zero_offset).unwrap();
        assert!(json.contains(r#""matched_offset":0"#), "{json}");

        // 已知逐轨 CRC 校验失败与普通错误必须可区分；旧 `error` 输出保持不变。
        let generic: CtdbVerdict = serde_json::from_str(r#"{"status":"error"}"#).unwrap();
        assert_eq!(
            generic,
            CtdbVerdict::Error {
                track_crc_verify_failed: false,
            }
        );
        assert_eq!(
            serde_json::to_string(&generic).unwrap(),
            r#"{"status":"error"}"#
        );
        let known = CtdbVerdict::Error {
            track_crc_verify_failed: true,
        };
        assert_eq!(
            serde_json::to_string(&known).unwrap(),
            r#"{"status":"error","track_crc_verify_failed":true}"#
        );
    }

    #[test]
    fn ctdb_verified_summary_line_reports_offset_and_track_mismatches() {
        // 没有逐轨证据（checked=0）：必须显式声明只有整盘 CTDBID，不能写「逐轨通过」。
        let no_evidence = CtdbVerdict::Verified {
            confidence: 12,
            matched_offset: None,
            track_crcs_checked: 0,
            track_crc_mismatches: 0,
            entry_index: Some(0),
            ctdb_id: Some(0x1234_5678),
        };
        assert_eq!(
            no_evidence.summary_line(true),
            "verified OK (confidence 12); CTDBID 12345678; entry #0; \
             per-track CRC evidence unavailable (whole-disc CTDBID only)"
        );
        assert_eq!(
            no_evidence.summary_line(false),
            no_evidence.summary_line(true)
        );

        let exact = CtdbVerdict::Verified {
            confidence: 12,
            matched_offset: None,
            track_crcs_checked: 3,
            track_crc_mismatches: 0,
            entry_index: None,
            ctdb_id: None,
        };
        assert_eq!(
            exact.summary_line(true),
            "verified OK (confidence 12); track CRCs 3/3 matched"
        );
        assert_eq!(exact.summary_line(false), exact.summary_line(true));
        // Some(0) == 精确 offset 0：不出现 offset 文本。
        let zero_offset = CtdbVerdict::Verified {
            confidence: 12,
            matched_offset: Some(0),
            track_crcs_checked: 3,
            track_crc_mismatches: 0,
            entry_index: None,
            ctdb_id: None,
        };
        assert_eq!(zero_offset.summary_line(true), exact.summary_line(true));
        assert_eq!(zero_offset.summary_line(false), exact.summary_line(false));

        let verified_offset = CtdbVerdict::Verified {
            confidence: 7,
            matched_offset: Some(48),
            track_crcs_checked: 3,
            track_crc_mismatches: 0,
            entry_index: None,
            ctdb_id: None,
        };
        let line = verified_offset.summary_line(true);
        assert!(line.contains("verified OK (confidence 7)"), "{line}");
        assert!(line.contains("offset +48 sample pairs"), "{line}");
        assert!(line.contains("different pressing offset"), "{line}");
        assert!(
            line.contains("do not alter verified drive read offset directly"),
            "{line}"
        );
        assert!(line.contains("track CRCs 3/3 matched"), "{line}");
        let unverified = verified_offset.summary_line(false);
        assert!(
            unverified.contains("verified OK (confidence 7)"),
            "{unverified}"
        );
        assert!(unverified.contains("offset +48 sample pairs"), "{unverified}");
        assert!(
            unverified.contains("read offset UNVERIFIED"),
            "{unverified}"
        );
        assert!(
            unverified.contains("non-zero match may mask drive read offset error"),
            "{unverified}"
        );
        assert!(
            unverified.contains("track CRCs 3/3 matched"),
            "{unverified}"
        );

        // 逐轨 CRC 不一致：即使 offset=0 也要追加 WARNING（绝不当成无条件通过）。
        let mismatched = CtdbVerdict::Verified {
            confidence: 7,
            matched_offset: None,
            track_crcs_checked: 3,
            track_crc_mismatches: 2,
            entry_index: None,
            ctdb_id: None,
        };
        let line = mismatched.summary_line(true);
        assert_eq!(
            line,
            "verified OK (confidence 7); WARNING: 2/3 track CRC mismatch(es)"
        );

        // 旧 sidecar 只有 mismatch、没有 checked：必须按 mismatch 兜底显示，
        // 不能因为 checked=0 就静默成「无逐轨证据」。
        let legacy_mismatch = CtdbVerdict::Verified {
            confidence: 7,
            matched_offset: None,
            track_crcs_checked: 0,
            track_crc_mismatches: 1,
            entry_index: None,
            ctdb_id: None,
        };
        assert_eq!(
            legacy_mismatch.summary_line(true),
            "verified OK (confidence 7); WARNING: 1/1 track CRC mismatch(es)"
        );
    }

    #[test]
    fn ctdb_repair_log_reports_offsets_and_per_track_evidence() {
        let repair = CtdbRepairLog {
            outcome: "applied".to_string(),
            status: "applied".to_string(),
            code: Some("CD_CTDB_REPAIR_APPLIED".to_string()),
            message: "修后 CTDBID 与逐轨 CRC 复核通过".to_string(),
            entry_id: Some(168_724),
            confidence: Some(5),
            npar: Some(16),
            offset: 0,
            matched_offset: Some(6),
            corrected_symbols: 3,
            affected_sectors: 1,
            ctdb_id_before: Some(0x2222_2222),
            ctdb_id_after: Some(0x1111_1111),
            track_crcs_matched: Some(2),
            track_crcs_checked: Some(2),
            ar_recheck_after: None,
            ar_recheck_outcome: None,
            verify: "passed".to_string(),
            encoding_source: "ctdb_repaired".to_string(),
            used_for_encoding: true,
            original_track_reads: Vec::new(),
            patched_files: Vec::new(),
            attempts: Vec::new(),
            elapsed_ms: 1,
        };
        let line = repair.summary_line();
        assert!(line.contains("trackCrcs=2/2"), "{line}");
        assert!(line.contains("offset=+0 sample pairs"), "{line}");
        assert!(line.contains("repairOffset=+6 sample pairs"), "{line}");
        assert!(!line.contains("+12"), "偏移不得乘 2：{line}");
        assert!(repair.per_track_evidence());

        // 没有逐轨证据：verify 只能是 passed_whole_disc_only，且 summary 不写 2/2。
        let no_evidence = CtdbRepairLog {
            track_crcs_matched: Some(0),
            track_crcs_checked: Some(0),
            verify: "passed_whole_disc_only".to_string(),
            matched_offset: None,
            ..repair.clone()
        };
        let line = no_evidence.summary_line();
        assert!(line.contains("verify=passed_whole_disc_only"), "{line}");
        assert!(line.contains("trackCrcs=unavailable"), "{line}");
        assert!(line.contains("repairOffset=-"), "{line}");
        assert!(!no_evidence.per_track_evidence());

        // EAC 文本 log 必须带偏移/逐轨证据，且自校验仍有效。
        let mut log = sample_log();
        log.ctdb_repair = Some(repair);
        log.tracks[0].errors = 2;
        let text = log.render_text();
        assert!(text.contains("trackCrcs=2/2"), "{text}");
        assert!(text.contains("offset=+0 sample pairs"), "{text}");
        assert!(text.contains("repairOffset=+6 sample pairs"), "{text}");
        assert!(text.contains("Test & copy: not applicable to CTDB-repaired FLAC"));
        assert!(text.contains("Original drive read: 2 errors occurred"));
        assert!(
            verify_log_checksum(&text),
            "加入 repair 字段后自校验必须通过"
        );
    }

    #[test]
    fn ctdb_error_distinguishes_track_crc_verification_failure() {
        let generic = CtdbVerdict::Error {
            track_crc_verify_failed: false,
        };
        assert_eq!(generic.summary_line(true), "lookup/verification error");
        assert_eq!(generic.summary_line(false), "lookup/verification error");

        let known = CtdbVerdict::Error {
            track_crc_verify_failed: true,
        };
        let line = known.summary_line(true);
        assert!(line.contains(CTDB_TRACK_CRC_VERIFY_FAILED_CODE), "{line}");
        assert!(line.contains("per-track CRC"), "{line}");
        assert!(!line.contains("lookup/verification error"), "{line}");
    }

    #[test]
    fn display_labels_are_stable() {
        assert_eq!(OffsetSource::DefaultZero.label(), "default 0 (unverified)");
        assert_eq!(
            ArVerdict::DatabaseMissing.summary_line(true),
            "Track not present in AccurateRip database"
        );
        assert_eq!(
            ArVerdict::Accurate {
                confidence: 3,
                version: 2
            }
            .summary_line(true),
            "Accurately ripped (confidence 3)"
        );
        assert!(
            CtdbVerdict::Differs { samples: Some(5) }
                .summary_line(true)
                .contains('5')
        );
        // R93：未验证时 CTDB 差异行同样标注结论不可靠。
        assert!(
            CtdbVerdict::Differs { samples: Some(5) }
                .summary_line(false)
                .contains("read offset UNVERIFIED")
        );
        assert!(matches!(CtdbVerdict::NotChecked, CtdbVerdict::NotChecked));
    }

    // ─── R100：Metadata source 行 / JSON sidecar / 展示文本 ───────────────

    fn source_log(source: &str, id: &str, label: &str, url: Option<&str>) -> MetadataSourceLog {
        MetadataSourceLog {
            source: source.to_owned(),
            id: id.to_owned(),
            label: label.to_owned(),
            url: url.map(str::to_owned),
        }
    }

    #[test]
    fn r100_metadata_source_line_written_and_omitted_when_absent() {
        // 无来源：log 不出现 Metadata source 行（不伪造）。
        let text = sample_log().render_text();
        assert!(!text.contains("Metadata source"), "{text}");
        assert!(verify_log_checksum(&text));

        // 有来源：写稳定的一行（含来源语义与 id），自校验行仍有效。
        let mut log = sample_log();
        log.metadata_source = Some(source_log(
            "musicBrainz",
            "b6c2b7c7-0000-0000-0000-000000000001",
            "MusicBrainz",
            None,
        ));
        let text = log.render_text();
        assert!(text.contains("Metadata source"), "{text}");
        assert!(
            text.contains("MusicBrainz release MBID: b6c2b7c7-0000-0000-0000-000000000001"),
            "{text}"
        );
        assert!(
            verify_log_checksum(&text),
            "加入来源行后 log 自校验仍必须通过"
        );

        // JSON sidecar：字段可序列化/反序列化；无来源时省略（字段名为 snake_case）。
        let json = log.render_json().unwrap();
        assert!(json.contains("\"metadata_source\""), "{json}");
        let parsed = RipLog::parse_json(&json).unwrap();
        assert_eq!(
            parsed
                .metadata_source
                .as_ref()
                .map(|value| value.id.as_str()),
            Some("b6c2b7c7-0000-0000-0000-000000000001")
        );
        let without = sample_log().render_json().unwrap();
        assert!(!without.contains("metadata_source"), "{without}");
    }

    #[test]
    fn r100_metadata_source_describe_uses_source_specific_id_semantics() {
        assert_eq!(
            source_log("musicBrainz", "mbid-1", "MusicBrainz", None).describe(),
            "MusicBrainz release MBID: mbid-1"
        );
        assert_eq!(
            source_log("discogs", "123456", "Discogs", None).describe(),
            "Discogs release id: 123456"
        );
        assert_eq!(
            source_log("itunes", "1440833098", "iTunes", None).describe(),
            "iTunes collectionId: 1440833098"
        );
        assert_eq!(
            source_log(
                "spotify",
                "4aawyAB9vmqN3uQ7FjRGTy",
                "Spotify（实验性）",
                Some("https://open.spotify.com/track/4aawyAB9vmqN3uQ7FjRGTy")
            )
            .describe(),
            "Spotify URL: https://open.spotify.com/track/4aawyAB9vmqN3uQ7FjRGTy"
        );
        assert_eq!(
            source_log("netease", "123456", "网易云音乐（实验性）", None).summary_line(),
            "Metadata source: 网易云音乐 URL: 123456"
        );
    }

    #[test]
    fn read_mode_tracks_effective_paranoia_and_never_overclaims_features() {
        // 上游 cyanrip 0.9.3.1 `src/cyanrip_main.c:104-109`：0 关闭、1 仅 overlap、
        // 2/3 overlap+verify。只有 2/3 可以写 Secure；C2/accurate stream/cache
        // defeat 当前后端都未使用/未验证，文本与 JSON 都不得写 Yes。
        let cases = [
            (0u8, "Paranoia disabled", false),
            (1u8, "Overlap reads only", false),
            (2u8, "Secure (cyanrip -P 2", true),
            (3u8, "Secure (cyanrip -P 3", true),
        ];
        for (level, expected_mode, secure) in cases {
            let mut settings = crate::cd::backend::ReadSettings::default();
            settings.paranoia_level = level;
            settings.max_retries = 10;
            settings.repeat_rips = 2;
            settings.read_speed = Some(8);
            settings.overread_leadin_leadout = level % 2 == 0;
            settings.fill_missing_with_silence = true;

            let mode = ReadModeLog::from_read_settings(&settings, 2, 1);
            assert_eq!(mode.mode, ReadModeLog::mode_for_paranoia_level(level));
            assert_eq!(mode.paranoia_level, level);
            assert_eq!(mode.max_retries, 10);
            assert_eq!(mode.repeat_rips, 2);
            assert_eq!(mode.read_speed, Some(8));
            assert_eq!(mode.attempts, 2);
            assert_eq!(mode.retry_rounds, 1);
            assert_eq!(mode.overread_leadin_leadout, level % 2 == 0);
            assert!(!mode.c2_pointers, "C2 未使用，不能写 Yes");
            assert!(
                !mode.accurate_stream,
                "accurate stream 未验证/未使用，不能写 Yes"
            );
            assert!(!mode.cache_defeat, "EAC cache defeat 未使用，不能写 Yes");

            let mut log = sample_log();
            log.read_mode = mode;
            let text = log.render_text();
            let read_line = text
                .lines()
                .find(|line| line.starts_with("Read mode"))
                .expect("必须有 Read mode 行");
            assert!(read_line.contains(expected_mode), "{read_line}");
            assert_eq!(
                read_line.contains("Secure"),
                secure,
                "只有 -P 2/3 可以写 Secure：{read_line}"
            );
            assert!(
                read_line.contains(&format!("paranoid level {level}")),
                "{read_line}"
            );
            let c2_line = text
                .lines()
                .find(|line| line.starts_with("C2 pointers"))
                .expect("必须有 C2 pointers 行");
            assert!(c2_line.contains("No (not used"), "{c2_line}");
            let accurate_line = text
                .lines()
                .find(|line| line.starts_with("Accurate stream"))
                .expect("必须有 Accurate stream 行");
            assert!(accurate_line.contains("Unverified"), "{accurate_line}");
            assert!(!accurate_line.contains("Yes"), "{accurate_line}");
            let cache_line = text
                .lines()
                .find(|line| line.starts_with("Defeat audio cache"))
                .expect("必须有 Defeat audio cache 行");
            assert!(cache_line.contains("No ("), "{cache_line}");
            assert!(
                cache_line.contains("EAC-style cache defeat not used"),
                "{cache_line}"
            );
            assert!(
                cache_line.contains("libcdio-paranoia uses its own cache model"),
                "{cache_line}"
            );

            let json = log.render_json().unwrap();
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(
                value["read_mode"]["mode"],
                serde_json::json!(ReadModeLog::mode_for_paranoia_level(level))
            );
            assert_eq!(
                value["read_mode"]["paranoia_level"],
                serde_json::json!(level)
            );
            assert_eq!(value["read_mode"]["c2_pointers"], serde_json::json!(false));
            assert_eq!(
                value["read_mode"]["accurate_stream"],
                serde_json::json!(false)
            );
            assert_eq!(
                value["read_mode"]["cache_defeat"],
                serde_json::json!(false)
            );
        }
    }
}
