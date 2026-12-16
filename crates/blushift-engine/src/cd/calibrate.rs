//! R94：CD 读偏移**校准向导（实验性）**——AccurateRip 参考盘半自动校准。
//!
//! ## 问题
//!
//! 官方 `DriveOffsets.bin` 只收录常见型号；未收录的驱动（外置 USB 桥、冷门/新
//! 型号）只能手动猜偏移，而猜错会让 **所有** AR/CTDB 校验失败。官方表缺失时
//! 必须能「用一张在 AccurateRip 库里的普通商业 CD」反推读偏移。
//!
//! ## 算法
//!
//! 流程（R94 原实现；R102 起窗口扫描/候选聚合复用 `cd::offset_search` 的
//! GPL 兼容移植算法，见文末「R102 适配」）：
//!
//! 1. 用 **偏移 0** 读 1–2 条音轨（复用 `cyanrip` 后端；只读被选中的轨，单次
//!    读盘；`-s 0`；不写 NV、不联网提交任何东西）；
//! 2. 用 AR disc id 查 AccurateRip 数据库（用户显式确认后联网；只读查询）；
//! 3. AccurateRip 每条记录里每轨的第 2 个 4 字节校验值（`Frame450CRC`，官方
//!    专为读偏移检测设计）等于「该轨第 450 个 CD 帧（0 基）起 1 个扇区、权重
//!    1..588 的位置加权和」。设驱动真实读偏移为 `d`：偏移 0 读到的 PCM
//!    `R` 满足 `R[i] = A[i - d]`（A 为正确对齐的音频流，与 cyanrip `-s` 的
//!    方向一致：为正时 `-s d` 会丢掉原始流开头 `d` 个 sample-pair）。对候选
//!    偏移 `c`，计算 `R` 在 `450*588 + c` 处的 588 个 sample-pair 加权和，命中
//!    数据库 `Frame450CRC` 当且仅当 `c = d`；
//! 4. 对全范围（默认 `-2000..=+2000`，上限 `±2939` = AR 的 5 扇区检测窗口）
//!    精确扫描：CPU 代价可忽略（~4.7M 次乘加），读盘才是瓶颈，因此**不需要**
//!    粗/细两段搜索；
//! 5. 按候选偏移聚合命中：唯一命中 → 建议值；多候选/无命中 → 明确原因，
//!    **绝不自动应用、绝不猜测**；
//! 6. 唯一候选时再做一次 **AR 复核**：以候选偏移重读这些轨（`-s <c>`），用
//!    `cd::crc::ar_crc_v1_v2` 算整轨 v1/v2，与数据库整轨 CRC 比对 → 命中才标
//!    `verified = true`（“AR 命中”）。复核失败/预算不足 → 建议保留但标注
//!    未验证，由用户决定。
//!
//! ## 边界（硬性）
//!
//! - **不自动应用**：`run_calibration` 只返回报告，写设置必须由命令层在用户
//!   显式确认后调用 [`CalibrationStore`]（`upsert`）；
//! - **不伪造**：任何网络/读盘/校验失败都如实返回原因，不拿默认值冒充校准结果；
//! - **可取消 + 总时限**（默认 60s）：读盘、搜索、复核各阶段都检查用户取消与
//!   截止时间；读盘阶段通过注入 `is_cancelled` 让后端 kill cyanrip；
//! - **测试不访问光驱、不联网、不运行真实程序**：全部通过 [`CalibrationReader`]
//!   与 [`ArDatabaseSource`] 注入 Mock（AR 侧可用现有
//!   `online::http::MockTransport`）。
//!
//! ## 持久化
//!
//! 校准/手动确认结果写入 `<Blushift 根>/cd-offset-calibration.json`（原子替换）。
//! 抓轨时由 `pipeline::resolve_offset_with_calibration` 按「用户本次显式覆盖 >
//! 已保存校准记录 > 官方表 > 0（未验证）」解析，并写进 EAC log / 结果（来源
//! `DriveCalibration` / `UserOverride`）。
//!
//! ## R102 适配
//!
//! 第 3 步的窗口枚举/候选聚合不再用本文件的朴素乘加循环，而是复用
//! `cd::offset_search`（fre:ac / CUETools / whipper / cyanrip 算法移植，
//! GPL-3.0-or-later，保留上游版权）：
//! - `offset_search::scan_offset0_tracks_detailed`：逐轨 O(1) 前缀和 frame450
//!   扫描（`CrcPrefixSums`）+ `aggregate_track_scans` 并集 +
//!   `intersect_track_scans` 严格多轨交集；
//! - `offset_search::decide_candidates_with_hint`：官方 DriveOffsets 表提示偏移
//!   的 tie-break（仅当整轨 AR 复核通过才收敛为唯一；否则仍按多候选返回）；
//! - `offset_search::paranoia_offset_warning`：大偏移提示（R111 修正为准确表述：
//!   libcdio-paranoia #14 只影响 cd-paranoia CLI，**不影响** cyanrip 应用层 `-s`
//!   读窗口；大偏移时仅盘缘最多 |offset| samples 在无 `-O` 时可能静音——正偏移
//!   在末轨末尾/lead-out、负偏移在首轨开头/lead-in，AR v1/v2/frame450 不受影响）。
//!
//! ## R113 适配
//!
//! 新增离线测量方法 `method = "eac_reference"`：用 EAC 911 张参考盘的 32 B PCM 指纹
//! 在 LBA `0x1B1F3` 起 40 扇区窗口内扫描，直接得到读偏移（[`crate::cd::eac_reference`]）。
//! 它复用本文件的报告/建议/持久化/命令状态机，但 origin 为
//! [`OffsetOrigin::EacReferenceDiscCalibration`]、方法为 [`CalibrationMethod::EacReference`]；
//! 由于 EAC 侧未用实体参考盘闭合「指纹零点」假设（默认 `pair 11079`，可配置），
//! 默认结果标 tentative/未验证，只有与 DriveOffsets 表或 AR 校准一致（容差内）才
//! 标 verified。`cd_calibration_start` 的 `method` 参数默认 `accurate_rip`，向后兼容。
//!
//! `cd_calibration_*` 命令/DTO/事件契约与“不自动应用、唯一 + 整轨 AR 复核才
//! Verified”的判定保持不变。

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::cd::backend::{
    BackendError, BackendErrorKind, CapturedDisc, CapturedTrack, ReadSettings, RipProgress,
    RippingBackend, overread_leadinout_from_env,
};
use crate::cd::crc::{SECTOR_SAMPLE_PAIRS, ar_crc_v1_v2};
use crate::cd::ids::{AccurateRipIds, accurate_rip_ids};
use crate::cd::offset_search;
use crate::cd::offsets::{DriveOffsetTable, MatchedOffset, OffsetTableOrigin};
use crate::cd::online::accuraterip::{ArDatabase, ArLookup};
use crate::cd::probe_win32::DriveIdentity;
use crate::cd::toc::Toc;
use crate::deps::env::ProbeEnv;

#[cfg(test)]
mod tests;

/* ─── 常量（与 AccurateRip 协议口径一致）────────────────────────────────── */

/// 一个 CD 帧的 stereo sample-pair 数（2352 B / 4）。
pub const PAIRS_PER_FRAME: usize = SECTOR_SAMPLE_PAIRS as usize;
/// `Frame450CRC` 窗口起点：第 450 个 CD 帧（0 基）× 588 sample-pair。
pub const FRAME_450_START_PAIR: u64 = 450 * SECTOR_SAMPLE_PAIRS as u64;
/// `Frame450CRC` 窗口长度（1 个扇区 = 588 sample-pair）。
pub const FRAME_450_WINDOW_PAIRS: usize = PAIRS_PER_FRAME;

/// 搜索半径上限：AccurateRip 偏移检测窗口 = 5 个扇区 − 1 = 2939 sample-pair。
pub const MAX_SEARCH_RANGE: u32 = 5 * SECTOR_SAMPLE_PAIRS - 1;
/// 搜索半径下限。
pub const MIN_SEARCH_RANGE: u32 = 1;
/// 默认搜索半径（`-2000..=+2000`）。
pub const DEFAULT_SEARCH_RANGE: u32 = 2000;
/// 默认可校准轨数上限（1–2 轨：读盘时长与可靠性的折中）。
pub const DEFAULT_MAX_TRACKS: u8 = 2;
/// 允许的最大校准轨数。
pub const MAX_TRACKS: u8 = 2;
/// 默认总时限（秒）；≤60s 是产品硬要求。
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// 总时限允许范围（毫秒）。
pub const MIN_TIMEOUT_MS: u64 = 5_000;
pub const MAX_TIMEOUT_MS: u64 = 60_000;
/// 参与校准的轨道长度下限（帧）：保证 `450 帧 + 搜索半径 + 1 扇区` 都在轨内。
pub const fn min_track_frames(range: u32) -> u32 {
    // 需要 sample-pair 下标 450*588 + range + 588 ≤ frames*588
    // → frames ≥ 451 + ceil(range / 588)
    451 + (range + SECTOR_SAMPLE_PAIRS - 1) / SECTOR_SAMPLE_PAIRS
}
/// 优先选择的轨道长度上限（帧，5 分钟）：限制单轨读盘时长，保证 ≤60s 预算。
pub const PREFERRED_MAX_TRACK_FRAMES: u32 = 5 * 60 * 75;
/// 搜索进度上报的偏移步长。
const SCAN_PROGRESS_STEP: i32 = 256;

/// 持久化文件名（`<Blushift 根>/cd-offset-calibration.json`）。
pub const STORE_FILE_NAME: &str = "cd-offset-calibration.json";
/// 持久化备份文件名后缀（R114：原子替换前备份旧文件，损坏时回退）。
pub const STORE_BACKUP_SUFFIX: &str = ".bak";
/// 持久化 schema 版本。
///
/// R114：v2 增加 `serialNumber`/`tentative` 等字段；**旧 v1 JSON 仍可读取**
/// （缺失字段按 `serde(default)` 补默认值），未来版本（> v2）拒绝加载并明确报错。
pub const STORE_SCHEMA_VERSION: u32 = 2;
/// 可读取的旧 schema 版本（R114：v1 校准记录文件向后兼容）。
pub const STORE_LEGACY_SCHEMA_VERSIONS: &[u32] = &[1];
/// `referenceDisc` 等自由文本上限（防止超大/控制字符写入设置）。
pub const MAX_REFERENCE_TEXT: usize = 200;
/// 实验性功能的固定风险提示（每次校准都写进 warnings/结果，UI 也常驻展示）。
///
/// R111 修正：libcdio-paranoia #14 只影响 **cd-paranoia 命令行**的 span/TOC 校验，
/// 本产品经 cyanrip 子进程抓轨、其 `-s` 是**应用层读窗口**（不经 libcdio sample-offset
/// 路径），因此该缺陷不影响本产品；大偏移时盘缘最多 |offset| samples 在未启用 `-O`
/// overread 时可能为静音，方向与偏移代数一致：正偏移缺 lead-out（末轨末尾）、
/// 负偏移缺 lead-in（首轨开头）。AR v1/v2 与 frame450 不受影响（首/末轨各跳过
/// 5 扇区 = 2940 pairs > 常见大偏移）。校准结果仍需真机复核、永不自动应用。
pub const EXPERIMENTAL_RISK_NOTE: &str = "实验性功能：读取偏移校准只给出建议、不会自动应用，需真机复核后再确认。大偏移时盘首/盘尾边缘（正偏移在末轨末尾、负偏移在首轨开头）可能有极短静音（最多约 |offset| samples）；如遇 AR/CTDB 校验不一致，请先复核偏移与盘面。";

/// R114：自动校准优先级说明（UI「查看优先级说明」/结果 warnings 共用）。
pub const AUTO_CALIBRATION_PRIORITY_NOTE: &str = "自动校准优先级（用户确定）：1) 用户显式固定覆盖；\
     2) 官方 DriveOffsets 表精确匹配（最高自动置信度；命中不联网/不读盘）；\
     3) 已落盘的已验证校准缓存（同驱动）；4) AR 云端自动校准（表未收录时；唯一命中且整轨复核通过才 verified）；\
     5) EAC 911 参考盘离线校准（tentative 除非与表/缓存一致）；\
     6) 已保存的手动确认（未验证）/ 表内同厂商模糊建议（需确认）；7) 回退 0（未验证警告）。\
     可采用的校验结果会原子写入本地缓存，启动时自动加载。EAC tentative 可单独保存供复核。";

/* ─── 选项与错误 ────────────────────────────────────────────────────────── */

/// 校准选项（全部有安全默认值；命令层可覆盖但会校验范围）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalibrationOptions {
    /// 搜索半径（sample-pair，`1..=2939`）。
    pub range: u32,
    /// 最多读取/使用几条轨道（`1..=2`）。
    pub max_tracks: u8,
    /// 总时限（含 AR 查询、读盘、复核）。
    pub timeout: Duration,
    /// 唯一候选后是否用「候选偏移重读 + 整轨 v1/v2 AR CRC」做 AR 复核。
    pub verify_full_track: bool,
    /// 并列候选的 tie-break 提示（R96：可用官方 DriveOffsets 同型号/同厂商候选
    /// 偏移做 tie-break；`None` = 不提示）。
    pub hint_offset: Option<i32>,
}

impl Default for CalibrationOptions {
    fn default() -> Self {
        Self {
            range: DEFAULT_SEARCH_RANGE,
            max_tracks: DEFAULT_MAX_TRACKS,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            verify_full_track: true,
            hint_offset: None,
        }
    }
}

impl CalibrationOptions {
    /// 校验选项（命令层在启动线程前调用）。
    pub fn validate(&self) -> Result<(), CalibrationOptionsError> {
        if !(MIN_SEARCH_RANGE..=MAX_SEARCH_RANGE).contains(&self.range) {
            return Err(CalibrationOptionsError::Range { value: self.range });
        }
        if self.max_tracks == 0 || self.max_tracks > MAX_TRACKS {
            return Err(CalibrationOptionsError::MaxTracks {
                value: self.max_tracks,
            });
        }
        let timeout_ms = self.timeout_ms();
        if timeout_ms < MIN_TIMEOUT_MS || timeout_ms > MAX_TIMEOUT_MS {
            return Err(CalibrationOptionsError::Timeout {
                value_ms: timeout_ms,
            });
        }
        if let Some(hint) = self.hint_offset {
            if hint.unsigned_abs() > MAX_SEARCH_RANGE {
                return Err(CalibrationOptionsError::Hint { value: hint });
            }
        }
        Ok(())
    }

    /// 总时限（毫秒）。
    pub fn timeout_ms(&self) -> u64 {
        self.timeout.as_millis().min(u64::MAX as u128) as u64
    }
}

/// 选项错误（命令层映射成 `[CD_CAL_INVALID_OPTIONS]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationOptionsError {
    /// 搜索半径非法。
    Range { value: u32 },
    /// 轨数非法。
    MaxTracks { value: u8 },
    /// 时限非法。
    Timeout { value_ms: u64 },
    /// tie-break 提示偏移非法。
    Hint { value: i32 },
}

impl fmt::Display for CalibrationOptionsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Range { value } => write!(
                formatter,
                "搜索半径 {value} 非法：只接受 {MIN_SEARCH_RANGE}..={MAX_SEARCH_RANGE}（sample-pair）"
            ),
            Self::MaxTracks { value } => {
                write!(formatter, "校准轨数 {value} 非法：只接受 1..={MAX_TRACKS}")
            }
            Self::Timeout { value_ms } => write!(
                formatter,
                "总时限 {value_ms} ms 非法：只接受 {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS} ms"
            ),
            Self::Hint { value } => write!(
                formatter,
                "tie-break 提示偏移 {value} 非法：必须在 ±{MAX_SEARCH_RANGE} sample-pair 内"
            ),
        }
    }
}

impl Error for CalibrationOptionsError {}

/* ─── 进度 / 阶段 ───────────────────────────────────────────────────────── */

/// 校准阶段（协议口径；前端 `cdcal://event.phase`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationPhase {
    /// 计算 AR DiscID / 校验前置条件。
    Preparing,
    /// 联网查询 AccurateRip。
    ArLookup,
    /// 偏移 0 读参考盘 PCM。
    Reading,
    /// 扫描候选偏移并比对数据库。
    Analyzing,
    /// 候选偏移的整轨 AR 复核重读。
    Verifying,
    /// 结束（终态由命令层发 done/error/cancelled）。
    Done,
}

impl CalibrationPhase {
    /// 协议字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::ArLookup => "ar_lookup",
            Self::Reading => "reading",
            Self::Analyzing => "analyzing",
            Self::Verifying => "verifying",
            Self::Done => "done",
        }
    }
}

/// 校准进度（回调入参；值全部来自真实阶段，不伪造）。
#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationProgress {
    /// 当前阶段。
    pub phase: CalibrationPhase,
    /// 整体百分比 0..=100。
    pub percent: f64,
    /// 中文说明。
    pub message: String,
    /// 当前轨道号（读盘/复核阶段）。
    pub track: Option<u8>,
}

impl CalibrationProgress {
    pub(crate) fn new(phase: CalibrationPhase, percent: f64, message: impl Into<String>) -> Self {
        Self {
            phase,
            percent: percent.clamp(0.0, 100.0),
            message: message.into(),
            track: None,
        }
    }

    pub(crate) fn with_track(mut self, track: u8) -> Self {
        self.track = Some(track);
        self
    }
}

/* ─── 校准方法（R113：AccurateRip / EAC 参考盘）──────────────────────────── */

/// 校准方法（`cd_calibration_start.method`；默认 AccurateRip，向后兼容）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationMethod {
    /// R94：AccurateRip 参考盘（联网查 Frame450CRC + 整轨复核）。
    #[default]
    AccurateRip,
    /// R113：EAC 911 参考盘离线指纹校准（cyanrip 读参考段；无 SPTI）。
    EacReference,
}

impl CalibrationMethod {
    /// 协议字符串（`cd_calibration_start` 参数 / DTO）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AccurateRip => "accurate_rip",
            Self::EacReference => "eac_reference",
        }
    }

    /// 解析协议字符串（未知 → `None`，命令层报 `CD_CAL_INVALID_OPTIONS`）。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "accurate_rip" => Some(Self::AccurateRip),
            "eac_reference" => Some(Self::EacReference),
            _ => None,
        }
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::AccurateRip => "AccurateRip 参考盘校准",
            Self::EacReference => "EAC 离线参考盘校准（实验性）",
        }
    }
}

/* ─── 结果模型 ──────────────────────────────────────────────────────────── */

/// 一条候选偏移的命中明细（哪条轨、哪条 AR 记录、confidence）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalibrationHit {
    /// TOC 轨道号。
    pub track_number: u8,
    /// 音频轨序号（0 基，与 AR 数据库 `tracks[]` 下标一致）。
    pub audio_ordinal: u8,
    /// 命中的 AR 记录下标（`ArDatabase::records`）。
    pub record_index: usize,
    /// 该 AR 记录的 confidence。
    pub record_confidence: u8,
    /// 本地 `Frame450CRC`。
    pub frame450_crc: u32,
}

/// 一个候选读偏移建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetSuggestion {
    /// 建议读偏移（sample-pair，EAC/cyanrip `-s` 同口径）。
    pub offset: i32,
    /// 命中记录中的最大 confidence（1..=255）。
    pub confidence: u8,
    /// 在多少条被读轨道上命中（1..=tracks_total）。
    pub tracks_confirmed: u8,
    /// 参与本次校准的轨道数。
    pub tracks_total: u8,
    /// 是否通过了整轨 v1/v2 AR 复核（“AR 命中”）。
    pub ar_full_track_verified: bool,
    /// 命中明细（按轨/记录排序）。
    pub hits: Vec<CalibrationHit>,
    /// 复核阶段命中的 AR 记录下标（`ar_full_track_verified` 时非空）。
    pub verified_records: Vec<usize>,
    /// 与建议相关的非致命告警（复核失败/预算不足等）。
    pub warnings: Vec<String>,
    /// 校准方法（R113：AR 参考盘 / EAC 离线参考盘）。
    pub method: CalibrationMethod,
    /// EAC 参考盘：32 B 指纹在 94,080 B 窗口内的命中处数（AR 方法为 `None`）。
    pub eac_fingerprint_matches: Option<u32>,
}

impl OffsetSuggestion {
    /// 是否「唯一命中且已复核」——UI 可展示高置信度。
    ///
    /// AR：整轨 v1/v2 复核通过；EAC 参考盘：唯一命中且与已知偏移交叉验证一致
    /// （`confidence` 在 tentative 时为 0）。
    pub fn is_high_confidence(&self) -> bool {
        match self.method {
            CalibrationMethod::AccurateRip => {
                self.ar_full_track_verified && self.tracks_confirmed == self.tracks_total
            }
            CalibrationMethod::EacReference => {
                self.eac_fingerprint_matches.is_some() && self.confidence > 0
            }
        }
    }

    /// 展示用 sign+数值。
    pub fn offset_text(&self) -> String {
        format!("{:+}", self.offset)
    }

    /// 一句话摘要。
    pub fn summary_line(&self) -> String {
        match self.method {
            CalibrationMethod::AccurateRip => {
                let verify = if self.ar_full_track_verified {
                    "AR 复核通过".to_string()
                } else if !self.warnings.is_empty() {
                    format!("AR 复核未完成（{}）", self.warnings.join("；"))
                } else {
                    "未做 AR 复核".to_string()
                };
                format!(
                    "读偏移 {:+}（confidence {}，{}/{} 轨 Frame450 命中，{verify}）",
                    self.offset, self.confidence, self.tracks_confirmed, self.tracks_total
                )
            }
            CalibrationMethod::EacReference => format!(
                "读偏移 {:+}（EAC 参考盘 32 B 指纹唯一命中 {} 处，{}/{} 条表记录；{}）",
                self.offset,
                self.eac_fingerprint_matches.unwrap_or(0),
                self.tracks_confirmed,
                self.tracks_total,
                if self.is_high_confidence() {
                    "已交叉验证"
                } else {
                    "tentative（未验证，需真机确认）"
                }
            ),
        }
    }
}

/// 读偏移校准信息（写 EAC log / 结果页展示；不含 PII/音频）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetCalibrationInfo {
    /// 生效的读偏移（sample-pair）。
    pub offset: i32,
    /// 是否通过 AR 复核（“AR 命中”）；手动确认为 false。
    pub verified: bool,
    /// 来源。
    pub origin: OffsetOrigin,
    /// 参考盘名称（AR 校准时有）。
    pub reference_disc: Option<String>,
    /// AR confidence（AR 校准时有）。
    pub ar_confidence: Option<u8>,
    /// R113：EAC 参考盘命中的 CDDB DiscID（EAC 校准时有）。
    pub reference_disc_id: Option<u32>,
    /// R113：EAC 参考盘 32 B 指纹命中处数（EAC 校准时有）。
    pub fingerprint_match: Option<u32>,
    /// 命中/复核轨数。
    pub tracks_confirmed: u8,
    /// 参与校准轨数。
    pub tracks_total: u8,
}

impl OffsetCalibrationInfo {
    /// 由持久化记录构造。
    pub fn from_record(record: &CalibrationRecord) -> Self {
        Self {
            offset: record.offset,
            verified: record.verified,
            origin: record.origin,
            reference_disc: record.reference_disc.clone(),
            ar_confidence: record.ar_confidence,
            reference_disc_id: record.reference_disc_id,
            fingerprint_match: record.fingerprint_match,
            tracks_confirmed: record.tracks_confirmed,
            tracks_total: record.tracks_total,
        }
    }

    /// 一行结论（log/结果/AR 结论前缀）。
    ///
    /// 例：`偏移已校准（参考盘 Test Disc，AR 命中，confidence 12）`、
    /// `偏移已校准（EAC 参考盘 "Bjork - Debut"，CDDB 0x0C7F0CA8，32 B 指纹 1 处匹配）`。
    pub fn summary_line(&self) -> String {
        match (self.origin, self.verified) {
            (OffsetOrigin::AccurateRipCalibration, true) => {
                let reference = self
                    .reference_disc
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .map(|text| format!("参考盘 {text}"))
                    .unwrap_or_else(|| "参考盘".to_string());
                let confidence = self
                    .ar_confidence
                    .map(|confidence| format!("，confidence {confidence}"))
                    .unwrap_or_default();
                format!("偏移已校准（{reference}，AR 命中{confidence}）")
            }
            (OffsetOrigin::EacReferenceDiscCalibration, _) => {
                let reference = self
                    .reference_disc
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .map(|text| format!("EAC 参考盘 {text}"))
                    .unwrap_or_else(|| "EAC 参考盘".to_string());
                let disc_id = self
                    .reference_disc_id
                    .map(|id| format!("，CDDB 0x{id:08X}"))
                    .unwrap_or_default();
                let matches = self
                    .fingerprint_match
                    .map(|count| format!("，32 B 指纹 {count} 处匹配"))
                    .unwrap_or_default();
                if self.verified {
                    format!("偏移已校准（{reference}{disc_id}{matches}，EAC 离线指纹命中）")
                } else {
                    format!(
                        "读偏移为 EAC 参考盘校准 tentative（未验证；{reference}{disc_id}{matches}；\
                         未与 DriveOffsets/AR 校准交叉验证或数值不一致，AR/CTDB 不匹配不能直接判定为抓轨错误)"
                    )
                }
            }
            _ => "读偏移为手动确认（未验证；AR/CTDB 不匹配不能直接判定为抓轨错误)".to_string(),
        }
    }
}

/// 无命中的具体原因（必须明确告诉用户“为什么失败”，不得静默）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoMatchReason {
    /// AccurateRip 明确未收录该盘（仅 HTTP 404，含 404 HTML 错误页）。
    DiscNotListed { detail: String },
    /// AR 查询不可用（离线/服务器错误/2xx HTML 或空响应/响应非法）。
    ArUnavailable { detail: String },
    /// 没有音频轨。
    NoAudioTracks,
    /// 没有可用的校准轨道（太短/太长/数据库无 Frame450 数据）。
    NoUsableTracks { detail: String },
    /// 数据库记录均缺少 Frame450 偏移检测校验值（极旧记录）。
    NoFrame450Data,
    /// 在 ±range 内没有匹配的偏移。
    NoCandidate { range: u32 },
    /// R113：该盘不在 EAC 911 参考盘表（CDDB DiscID 未收录）。
    EacReferenceNotInDatabase { disc_id: u32 },
    /// R113：EAC 表命中 CDDB ID，但 32 B 指纹在参考窗口内 0 命中。
    EacReferenceNoMatch { disc_id: u32, entries: usize },
    /// R113：EAC 指纹多命中/多 pressing 偏移冲突（周期音频/静音；不猜）。
    EacReferenceAmbiguous { matches: usize, offsets: Vec<i32> },
}

impl NoMatchReason {
    /// 协议/日志用短标签。
    pub fn label(&self) -> &'static str {
        match self {
            Self::DiscNotListed { .. } => "disc_not_listed",
            Self::ArUnavailable { .. } => "ar_unavailable",
            Self::NoAudioTracks => "no_audio_tracks",
            Self::NoUsableTracks { .. } => "no_usable_tracks",
            Self::NoFrame450Data => "no_frame450_data",
            Self::NoCandidate { .. } => "no_candidate",
            Self::EacReferenceNotInDatabase { .. } => "eac_reference_not_in_database",
            Self::EacReferenceNoMatch { .. } => "eac_reference_no_match",
            Self::EacReferenceAmbiguous { .. } => "eac_reference_ambiguous",
        }
    }

    /// 面向用户的中文原因（含下一步动作）。
    pub fn message(&self) -> String {
        match self {
            Self::DiscNotListed { detail } => format!(
                "这张盘不在 AccurateRip 数据库（{detail}）：无法用参考盘校准。\
                 请换一张常见商业 CD（非自刻盘；可在 EAC/AR 网站确认已被收录）"
            ),
            Self::ArUnavailable { detail } => format!(
                "AccurateRip 查询不可用（{detail}）：请检查网络/代理后重试；也可先手动输入偏移"
            ),
            Self::NoAudioTracks => "该盘没有音频轨，无法校准（请换 Audio CD）".to_string(),
            Self::NoUsableTracks { detail } => format!(
                "没有可用于校准的轨道：{detail}。校准需要 ≥{min} 帧（约 6 秒）且在 AR 库中\
                 有 Frame450 数据的音轨",
                min = min_track_frames(DEFAULT_SEARCH_RANGE)
            ),
            Self::NoFrame450Data => {
                "AccurateRip 记录缺少偏移检测校验值（Frame450CRC，可能为很旧的提交）：\
                 无法用该盘校准，请换一张盘"
                    .to_string()
            }
            Self::NoCandidate { range } => format!(
                "在 ±{range} sample-pair 内没有匹配的读偏移：可能读盘错误/盘面损伤，\
                 或该盘的 pressing 与数据库记录不一致。请清洁光盘后重试或换一张参考盘"
            ),
            Self::EacReferenceNotInDatabase { disc_id } => format!(
                "这张盘不在 EAC 911 张参考盘表中（CDDB DiscID 0x{disc_id:08X}）：\
                 无法用 EAC 离线参考盘校准。请换一张表内实体 CD（列表来自 EAC 内置参考盘），\
                 或改用 AccurateRip 参考盘校准/官方 DriveOffsets 表"
            ),
            Self::EacReferenceNoMatch { disc_id, entries } => format!(
                "EAC 参考盘表命中 CDDB DiscID 0x{disc_id:08X}（{entries} 条记录），但 32 B 指纹\
                 在参考窗口内 0 命中：可能是不同 pressing/盘面损伤/读盘错误/参考段被裁；\
                 请清洁光盘后重试或换一张参考盘（不猜测偏移）"
            ),
            Self::EacReferenceAmbiguous { matches, offsets } => format!(
                "EAC 参考盘 32 B 指纹在窗口内命中 {matches} 处（候选偏移 {}）：\
                 周期音频/静音/不同 pressing 会这样，本实现不猜；请换一张参考盘或改用 AR 校准",
                offsets
                    .iter()
                    .map(|offset| format!("{offset:+}"))
                    .collect::<Vec<_>>()
                    .join(" / ")
            ),
        }
    }
}

/// 校准结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalibrationOutcome {
    /// 唯一命中：给出建议（仍需用户确认，绝不自动应用）。
    Unique(OffsetSuggestion),
    /// 多候选：列出候选，**不猜**（用户确认前不写设置）。
    Multiple(Vec<OffsetSuggestion>),
    /// 无命中（带明确原因）。
    NoMatch(NoMatchReason),
    /// 用户取消。
    Cancelled,
    /// 超过总时限。
    TimedOut,
    /// 失败（稳定错误码 + 中文说明）。
    Failed { code: &'static str, message: String },
}

impl CalibrationOutcome {
    /// 协议状态字符串（`unique` / `multiple` / `no_match` / `cancelled` / `timed_out` / `error`）。
    pub fn status_str(&self) -> &'static str {
        match self {
            Self::Unique(_) => "unique",
            Self::Multiple(_) => "multiple",
            Self::NoMatch(_) => "no_match",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Failed { .. } => "error",
        }
    }
}

/// 一次校准的完整报告（命令层映射成 DTO；**不包含 PII/音频**）。
#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationReport {
    /// 盘符（大写）。
    pub drive: char,
    /// 光驱身份（探测失败为 `None`）。
    pub identity: Option<DriveIdentity>,
    /// 用户提供的参考盘名称（专辑/描述；用于结果展示与持久化）。
    pub reference_disc: Option<String>,
    /// AR disc ids（算出时）。
    pub ids: Option<AccurateRipIds>,
    /// AR 数据库记录数。
    pub db_records: usize,
    /// 数据库最大 confidence。
    pub db_max_confidence: u8,
    /// 本次实际读取/使用的 TOC 轨道号。
    pub tracks_used: Vec<u8>,
    /// 搜索半径（sample-pair）。
    pub searched_range: u32,
    /// 结局。
    pub outcome: CalibrationOutcome,
    /// 校准方法（R113：`accurate_rip` / `eac_reference`）。
    pub method: CalibrationMethod,
    /// R113：EAC 参考盘证据（仅 `EacReference` 方法有；AR 为 `None`）。
    pub eac_reference: Option<crate::cd::eac_reference::EacReferenceEvidence>,
    /// 非致命告警（过期缓存回退、复核未做等）。
    pub warnings: Vec<String>,
    /// 总耗时（毫秒，来自注入时钟）。
    pub elapsed_ms: u64,
}

impl CalibrationReport {
    /// 唯一建议（`Unique` 才有）。
    pub fn suggestion(&self) -> Option<&OffsetSuggestion> {
        match &self.outcome {
            CalibrationOutcome::Unique(suggestion) => Some(suggestion),
            _ => None,
        }
    }

    /// 本次可应用的候选偏移（唯一/多候选；命令层 apply 时必须校验属于它）。
    pub fn candidate_offsets(&self) -> Vec<i32> {
        match &self.outcome {
            CalibrationOutcome::Unique(suggestion) => vec![suggestion.offset],
            CalibrationOutcome::Multiple(candidates) => candidates
                .iter()
                .map(|candidate| candidate.offset)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// 参考盘展示名（用户输入 > 未提供）。
    pub fn reference_label(&self) -> Option<&str> {
        self.reference_disc
            .as_deref()
            .filter(|text| !text.is_empty())
    }

    /// 一行摘要（UI/log 直接用；中文）。
    pub fn summary_line(&self) -> String {
        match &self.outcome {
            CalibrationOutcome::Unique(suggestion) => {
                if self.method == CalibrationMethod::EacReference {
                    let evidence = self.eac_reference.as_ref();
                    let disc = self
                        .reference_label()
                        .map(|label| format!("参考盘 {label}"))
                        .unwrap_or_else(|| "参考盘".to_string());
                    let detail = evidence
                        .map(|evidence| {
                            format!(
                                "CDDB 0x{:08X}，32 B 指纹命中 {} 处，pair {}",
                                evidence.disc_id,
                                evidence.fingerprint_matches,
                                evidence.pair_index
                            )
                        })
                        .unwrap_or_default();
                    let verified = if evidence.is_some_and(|evidence| !evidence.tentative) {
                        "，已与已知偏移交叉验证"
                    } else {
                        "，tentative（未验证，需真机确认）"
                    };
                    return format!(
                        "校准完成（EAC 离线参考盘）：{disc}：建议读偏移 {:+}（{detail}{verified}）",
                        suggestion.offset
                    );
                }
                let disc = self
                    .reference_label()
                    .map(|label| format!("参考盘 {label}"))
                    .unwrap_or_else(|| "参考盘".to_string());
                let ar = if suggestion.ar_full_track_verified {
                    format!("，AR 命中（confidence {}）", suggestion.confidence)
                } else {
                    "，未通过整轨 AR 复核".to_string()
                };
                format!("校准完成：{}：建议读偏移 {:+}{ar}", disc, suggestion.offset)
            }
            CalibrationOutcome::Multiple(candidates) => format!(
                "校准结束：命中 {} 个候选偏移（{}），未自动应用；请手动复核确认",
                candidates.len(),
                candidates
                    .iter()
                    .map(|candidate| format!("{:+}", candidate.offset))
                    .collect::<Vec<_>>()
                    .join(" / ")
            ),
            CalibrationOutcome::NoMatch(reason) => {
                format!("校准失败：{}", reason.message())
            }
            CalibrationOutcome::Cancelled => "校准已取消（未写入任何设置）".to_string(),
            CalibrationOutcome::TimedOut => {
                "校准超时（超过总时限，未写入任何设置）；可减小搜索半径/轨数后重试".to_string()
            }
            CalibrationOutcome::Failed { code, message } => {
                format!("校准失败 [{code}]：{message}")
            }
        }
    }
}

/* ─── 注入接口（生产实现 + 单测 Mock）────────────────────────────────────── */

/// 偏移 0 / 候选偏移的 PCM 读取器（生产 = cyanrip 后端；单测 = 合成 PCM）。
///
/// 契约：`settings.read_offset == 0` 时返回**原始未校正** PCM；非 0 时返回
/// 按该读偏移校正后的 PCM（与 cyanrip `-s` 同语义）。返回的每条选中轨 PCM
/// 长度必须等于 TOC 帧数 × 2352。
pub trait CalibrationReader {
    /// 读取 `tracks`（TOC 轨道号列表）的 PCM；`drive` 由调用方探测传入。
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

/// AccurateRip 数据库查询（生产 = `OnlineClient`；单测 = Mock/`MockTransport`）。
pub trait ArDatabaseSource {
    /// 查询一张盘的 AR 记录。`abort` 为取消/超时闸门。
    ///
    /// 返回值包含「网络失败后回退的过期缓存」年龄（必须写 warning，不静默冒充
    /// 新鲜结果）。
    fn lookup(&self, toc: &Toc, abort: &dyn Fn() -> bool) -> (ArLookup, Option<Duration>);
}

/// 单调时钟（单测注入虚拟时间，确定性地验证超时；生产 = [`WallClock`]）。
pub trait CalibrationClock: Send + Sync {
    /// 自时钟创建以来的毫秒数（单调；不要求与系统时间相关）。
    fn now_ms(&self) -> u64;
}

/// 生产时钟（进程内 `Instant`）。
pub struct WallClock {
    started: std::time::Instant,
}

impl WallClock {
    /// 新建（从现在开始计时）。
    pub fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
        }
    }
}

impl Default for WallClock {
    fn default() -> Self {
        Self::new()
    }
}

impl CalibrationClock for WallClock {
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u64::MAX as u128) as u64
    }
}

/// 生产 AR 查询源（复用 `cd::online::AccurateRipClient`：缓存 / 过期回退 / 取消）。
pub struct LiveArSource {
    /// 在线客户端（调用方构建；缓存与限流共享）。
    pub client: crate::cd::online::AccurateRipClient,
}

impl ArDatabaseSource for LiveArSource {
    fn lookup(&self, toc: &Toc, abort: &dyn Fn() -> bool) -> (ArLookup, Option<Duration>) {
        match accurate_rip_ids(toc) {
            Ok(ids) => {
                let gate = crate::cd::online::HttpGate::from_cancel(abort);
                self.client.lookup_with(&ids, &gate)
            }
            Err(error) => (
                ArLookup::Malformed {
                    message: format!("无法计算 AR DiscID：{error}"),
                },
                None,
            ),
        }
    }
}

/// 生产 PCM 读取器：只读选中音轨的 cyanrip 后端。
///
/// 「只读选中轨」通过 [`crate::cd::cyanrip::CyanripBackend::with_track_selection`]
/// 实现（cyanrip `-l <列表>`），不会整盘读盘；每轨产出 FLAC 后用 bundled
/// flac.exe 解码回 PCM（与正常抓轨同一条链路）。
pub struct CyanripCalibrationReader {
    /// `cyanrip.exe`。
    pub cyanrip: PathBuf,
    /// bundled `flac.exe`（cyanrip `-o flac` 产物解码用）。
    pub flac: PathBuf,
}

impl CalibrationReader for CyanripCalibrationReader {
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
            // R125：校准读盘的 cyanrip 也登记到自有子进程注册表（按盘 preflight 可精确清理）。
            .with_owned_child(
                drive.chars().next(),
                crate::child_registry::ChildKind::CdCalibration,
                None,
            );
        backend.read_disc(drive, toc, settings, progress, is_cancelled)
    }
}

/* ─── 轨道选择 ──────────────────────────────────────────────────────────── */

/// 选中轨道（TOC 轨道号 + 音频序号 + 帧数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalibrationTrack {
    /// TOC 轨道号。
    pub number: u8,
    /// 音频轨序号（0 基）。
    pub audio_ordinal: u8,
    /// 帧数。
    pub frames: u32,
}

/// 从 TOC + AR 数据库选择参与校准的轨道。
///
/// 规则（全部公开可解释，不猜）：
/// 1. 只考虑音轨（数据轨不参与 AR CRC）；
/// 2. 长度必须 ≥ [`min_track_frames`]（保证 450 帧窗口 ± 半径在轨内）；
/// 3. 数据库里该音频序号的记录至少有一条 `frame450_crc != 0`（否则无法用于
///    偏移检测）；
/// 4. 优先长度 ≤ [`PREFERRED_MAX_TRACK_FRAMES`] 的轨道（限制读盘时长）；
///    按长度升序（越短读得越快），最多 `max_tracks` 条。
///
/// 返回空 = 没有可用轨（调用方给 [`NoMatchReason::NoUsableTracks`]）。
pub fn select_tracks(
    toc: &Toc,
    database: &ArDatabase,
    options: &CalibrationOptions,
) -> Vec<CalibrationTrack> {
    let min_frames = min_track_frames(options.range);
    let mut candidates: Vec<CalibrationTrack> = Vec::new();
    for (ordinal, track) in toc.audio_tracks().enumerate() {
        let ordinal = ordinal as u8;
        let Some(frames) = toc.audio_track_length_frames_by_number(track.number) else {
            continue;
        };
        if frames < min_frames {
            continue;
        }
        let has_frame450 = database.records.iter().any(|record| {
            record
                .tracks
                .get(ordinal as usize)
                .is_some_and(|entry| entry.has_submissions() && entry.frame450_crc != 0)
        });
        if !has_frame450 {
            continue;
        }
        candidates.push(CalibrationTrack {
            number: track.number,
            audio_ordinal: ordinal,
            frames,
        });
    }
    // 优先短轨（读盘快）；超过偏好上限的轨只有在没有更短轨时才用。
    candidates.sort_by_key(|track| {
        (
            track.frames > PREFERRED_MAX_TRACK_FRAMES,
            track.frames,
            track.number,
        )
    });
    candidates.truncate(options.max_tracks as usize);
    candidates
}

/* ─── Frame450CRC 与候选搜索（R102：复用 cd::offset_search 移植算法）──────── */

/// 计算一段 PCM 中 `start_pair` 起 588 个 sample-pair 的 Frame450CRC。
///
/// 权重 1..=588、u32 回绕（与 cyanrip `accurip_v1 += AV_RL32 * (j+1)` 及 AR
/// 数据的第二个校验字段同口径）。越界/非 4 字节对齐/负起点返回 `None`。
///
/// R102：委托 [`crate::cd::offset_search::frame450_crc_at`]（与 fre:ac/CUETools/
/// cyanrip 移植算法同一实现族；本函数保留给 R94 既有调用点与单测）。
pub fn frame450_window_crc(pcm: &[u8], start_pair: i64) -> Option<u32> {
    let start_pair = u64::try_from(start_pair).ok()?;
    crate::cd::offset_search::frame450_crc_at(pcm, start_pair).ok()
}

/// 把 R102 的候选模型转成 R94 的 `OffsetSuggestion`（保留逐轨/逐记录证据）。
fn suggestion_from_offset_candidate(
    candidate: &crate::cd::offset_search::OffsetCandidate,
    tracks_total: u8,
) -> OffsetSuggestion {
    let mut hits = Vec::new();
    for evidence in &candidate.evidence {
        for (record_index, record_confidence) in &evidence.records {
            hits.push(CalibrationHit {
                track_number: evidence.track_number,
                audio_ordinal: evidence.audio_ordinal,
                record_index: *record_index,
                record_confidence: *record_confidence,
                frame450_crc: evidence.frame450_crc,
            });
        }
    }
    hits.sort_by(|left, right| {
        left.track_number
            .cmp(&right.track_number)
            .then(left.record_index.cmp(&right.record_index))
    });
    OffsetSuggestion {
        offset: candidate.offset,
        confidence: candidate.max_confidence,
        tracks_confirmed: candidate.tracks_confirmed,
        tracks_total,
        ar_full_track_verified: false,
        hits,
        verified_records: Vec::new(),
        warnings: Vec::new(),
        method: CalibrationMethod::AccurateRip,
        eac_fingerprint_matches: None,
    }
}

/// 扫描候选偏移并聚合命中（纯 CPU，不读盘/不联网）。
///
/// `tracks[i] = (CalibrationTrack, 该轨偏移 0 的 PCM)`。
///
/// R102 适配：窗口枚举与候选
/// 聚合改用 [`crate::cd::offset_search`] 的移植实现——
/// [`offset_search::scan_offset0_tracks_detailed`]（内部为逐轨
/// `scan_frame450_offsets_in_track` 的 O(1) 前缀和扫描 + `aggregate_track_scans`
/// 并集 + `intersect_track_scans` 严格多轨交集）。返回：
/// - `candidates`：并集（保留旧的“仅单轨命中 → 弱建议”分支所需数据）；
/// - `intersection`：严格交集（运行流程据此判定唯一/多候选）。
///
/// 取消/超时：前缀和扫描是 O(1)/候选，整体耗时通常 <100 ms；仍在扫描前后检查
/// 一次（读盘仍是主要耗时，扫描阶段不引入长阻塞）。某轨长度异常时逐轨降级
/// （跳过该轨）以保持旧行为，不整体失败。
fn scan_candidate_offsets(
    tracks: &[(CalibrationTrack, &[u8])],
    database: &ArDatabase,
    range: u32,
    hint_offset: Option<i32>,
    clock: &dyn CalibrationClock,
    started_ms: u64,
    timeout_ms: u64,
    user_cancel: &dyn Fn() -> bool,
    mut on_progress: impl FnMut(i32, &[i32], f64),
) -> ScanOutcome {
    let index = offset_search::ArFrame450Index::from_database(database);
    let usable_inputs: Vec<(u8, u8, &[u8])> = tracks
        .iter()
        .filter(|(track, _)| index.has_frame450(track.audio_ordinal as usize))
        .map(|(track, pcm)| (track.number, track.audio_ordinal, *pcm))
        .collect();
    let total_tracks = tracks.len() as u8;
    let abort = || -> Option<ScanOutcome> {
        if user_cancel() {
            return Some(ScanOutcome::Cancelled);
        }
        if clock.now_ms().saturating_sub(started_ms) >= timeout_ms {
            return Some(ScanOutcome::TimedOut);
        }
        None
    };
    if let Some(abort) = abort() {
        return abort;
    }
    on_progress(-(range as i32), &[], 45.0);

    // 诊断：逐轨降级时只有 `TrackTooShort`（轨太短，预期内）静默跳过；其它错误
    // （PCM 未对齐/长度异常/内部 CRC 错误等）必须写进报告 warnings，不能假装
    // 该轨“不存在”而让用户以为已扫描过全部轨。
    let mut diagnostics: Vec<String> = Vec::new();

    // 整批扫描：R102 移植算法（前缀和 O(1) 候选枚举 + 并集/交集聚合）。
    let summary =
        match offset_search::scan_offset0_tracks_detailed(&usable_inputs, database, range as i32) {
            Ok(summary) => summary,
            Err(_) => {
                // 降级路径：逐轨扫描，跳过长度不足/长度不符的轨（与旧实现一致）。
                let mut scans = Vec::new();
                for (track_number, audio_ordinal, pcm) in &usable_inputs {
                    match offset_search::scan_frame450_offsets_in_track(
                        pcm,
                        *track_number,
                        *audio_ordinal,
                        range as i32,
                        &index,
                    ) {
                        Ok(candidates) => {
                            scans.push(offset_search::TrackScan::new(
                                *track_number,
                                *audio_ordinal,
                                candidates,
                            ));
                        }
                        Err(error) => {
                            if !matches!(
                                error,
                                offset_search::OffsetSearchError::TrackTooShort { .. }
                            ) {
                                diagnostics.push(format!(
                                    "轨道 {track_number} 的 Frame450 扫描失败（{error}）：\
                                     该轨不参与本次校准"
                                ));
                            }
                            continue;
                        }
                    }
                }
                offset_search::OffsetScanSummary {
                    candidates: offset_search::aggregate_track_scans(&scans),
                    intersection: offset_search::intersect_track_scans(&scans),
                }
            }
        };
    if let Some(abort) = abort() {
        return abort;
    }

    let mut candidates: Vec<OffsetSuggestion> = summary
        .candidates
        .iter()
        .map(|candidate| suggestion_from_offset_candidate(candidate, total_tracks))
        .collect();
    // 严格交集：只有“全部参与轨都命中”的偏移（whipper 口径）；与旧的
    // `tracks_confirmed == 可用轨数` 过滤等价（交集按参与扫描的轨计算，
    // 没有 frame450 数据的轨不参与，见 `scan_offset0_tracks_detailed` 文档）。
    let mut intersection: Vec<OffsetSuggestion> = summary
        .intersection
        .iter()
        .map(|candidate| suggestion_from_offset_candidate(candidate, total_tracks))
        .collect();
    intersection.retain(|candidate| candidate.tracks_confirmed == total_tracks);

    // R96 提示偏移只在并列排序时生效（是否唯一化由运行流程 + 整轨 AR 复核决定，
    // 与 `commands.rs` 的「hint 不决定最终结果」契约一致）。
    let hint = hint_offset.unwrap_or(i32::MIN);
    let tie_break = |left: &OffsetSuggestion, right: &OffsetSuggestion| {
        right
            .tracks_confirmed
            .cmp(&left.tracks_confirmed)
            .then(right.confidence.cmp(&left.confidence))
            .then((right.offset == hint).cmp(&(left.offset == hint)))
            .then(left.offset.abs().cmp(&right.offset.abs()))
            .then(left.offset.cmp(&right.offset))
    };
    candidates.sort_by(tie_break);
    intersection.sort_by(tie_break);
    on_progress(
        -(range as i32),
        &candidates
            .iter()
            .map(|candidate| candidate.offset)
            .collect::<Vec<_>>(),
        70.0,
    );
    ScanOutcome::Done {
        candidates,
        intersection,
        diagnostics,
    }
}

/// 扫描结局。
#[derive(Debug)]
enum ScanOutcome {
    Done {
        candidates: Vec<OffsetSuggestion>,
        intersection: Vec<OffsetSuggestion>,
        /// 非 `TrackTooShort` 的逐轨扫描失败诊断（写进报告 warnings）。
        diagnostics: Vec<String>,
    },
    Cancelled,
    TimedOut,
}

/* ─── 主流程 ────────────────────────────────────────────────────────────── */

/// 校准输入（探测结果 + 选项）。
pub struct CalibrationInput<'a> {
    /// 盘符（大写字母）。
    pub drive: char,
    /// 已探测/校验的 TOC。
    pub toc: &'a Toc,
    /// 光驱身份（用于持久化匹配；探测失败可为 `None`）。
    pub identity: Option<&'a DriveIdentity>,
    /// 用户提供的参考盘名称（专辑/描述；仅展示与持久化）。
    pub reference_disc: Option<&'a str>,
    /// 选项。
    pub options: &'a CalibrationOptions,
}

/// 盘符/槽位 → 后端设备参数（平台感知）。
///
/// Windows 盘符 `'F'` → `"F:"`；Linux 槽位 `'0'..='9'` / `'a'..='z'` →
/// `"/dev/srN"`（**绝不**把槽位拼成 `"0:"`，那在 Linux 上不是设备节点）。
/// 先经 [`normalize_drive_slot`] 做平台归一，再交给
/// [`blushift_core::linux_sys::display_drive_slot`]：这样 Windows 的小写 `'e'`
/// 不会被误当成 Linux `sr14`。
pub(crate) fn device_arg(drive: char) -> String {
    blushift_core::linux_sys::display_drive_slot(normalize_drive_slot(drive))
}

/// 读盘设置：偏移 0、paranoia 3、重读 10、**默认不 overread**（R226；可用
/// `BLUSHIFT_CD_OVERREAD=1` 显式开启）、**不**抓 HTOA 候选（校准只读选中轨；
/// HTOA 与 AR CRC 无关）。
///
/// R95 新增的 `repeat_rips`/`read_speed`：校准**不启用** `-Z` 轮内重复抓取
/// （`repeat_rips = 0`）——校准本身就是“读一次 + Frame450 搜索 + 整轨 CRC 复核”，
/// 再叠加 `-Z` 会成倍消耗 ≤60s 预算；读盘稳定性由 paranoia 级别保证。
///
/// R113：EAC 参考盘路径（[`crate::cd::eac_reference`]）复用同一口径（偏移 0 / 原始流）。
pub(crate) fn calibration_read_settings(read_offset: i32) -> ReadSettings {
    ReadSettings {
        read_offset,
        paranoia_level: 3,
        max_retries: 10,
        repeat_rips: 0,
        read_speed: None,
        c2_pointers: false,
        // R226：默认不传 -O（真机 ASUS USB 在 overread 时末轨盘尾忙等卡死）。
        overread_leadin_leadout: overread_leadinout_from_env(),
        fill_missing_with_silence: true,
        capture_htoa: false,
        // R134：校准是短读（1–2 轨、≤60s 预算），停滞检测沿用默认策略即可；
        // 后端恢复仅在有界策略允许时发生，不会让校准超出预算（预算到点仍取消）。
        read_stall: crate::cd::backend::ReadStallPolicy::default(),
    }
}

/// 运行一次校准（不写设置、不自动应用；完全依赖注入，可离线单测）。
///
/// 返回值永远带明确结局；`progress` 在阶段变化/进度步进时回调。`user_cancel`
/// 为用户取消；总时限由 `clock` + `options.timeout` 判定（读盘阶段同样生效，
/// 后端会在检查点 kill 子进程）。
pub fn run_calibration(
    input: &CalibrationInput<'_>,
    reader: &mut dyn CalibrationReader,
    ar: &dyn ArDatabaseSource,
    clock: &dyn CalibrationClock,
    user_cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(CalibrationProgress),
) -> CalibrationReport {
    let started_ms = clock.now_ms();
    let options = input.options;
    let timeout_ms = options.timeout_ms();
    let mut warnings: Vec<String> = Vec::new();

    macro_rules! elapsed {
        () => {
            clock.now_ms().saturating_sub(started_ms)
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

    // 统一构造报告（尽早返回时也带完整基础字段）。
    //
    // 用宏而不是闭包：报告字段（ids/db_records/tracks_used/warnings）在流程中
    // 逐步填充；闭包会持有不可变借用，导致后面赋值冲突。宏在使用点展开，取
    // 「当前最新值」。参数列表沿用 (outcome, warnings, tracks_used, elapsed)
    // 形式便于阅读，实际只用 outcome + 当前快照。
    let mut ids: Option<AccurateRipIds> = None;
    let mut db_records = 0usize;
    let mut db_max_confidence = 0u8;
    let mut tracks_used: Vec<u8> = Vec::new();
    macro_rules! make_report {
        ($outcome:expr, $_warnings:expr, $_tracks:expr, $_elapsed:expr $(,)?) => {
            CalibrationReport {
                drive: input.drive,
                identity: input.identity.cloned(),
                reference_disc: input
                    .reference_disc
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(|text| text.chars().take(MAX_REFERENCE_TEXT).collect::<String>()),
                ids,
                db_records,
                db_max_confidence,
                tracks_used: tracks_used.clone(),
                searched_range: options.range,
                outcome: $outcome,
                method: CalibrationMethod::AccurateRip,
                eac_reference: None,
                warnings: warnings.clone(),
                elapsed_ms: elapsed!(),
            }
        };
    }

    // 0) 前置校验。
    if let Err(error) = options.validate() {
        return make_report!(
            CalibrationOutcome::Failed {
                code: "CD_CAL_INVALID_OPTIONS",
                message: error.to_string(),
            },
            &mut warnings,
            &[],
            elapsed!(),
        );
    }
    // R96 风险提示：每次校准都随结果返回（UI/日志常驻展示；不是“可选提示”）。
    warnings.push(EXPERIMENTAL_RISK_NOTE.to_string());
    if input.toc.audio_track_count() == 0 {
        return make_report!(
            CalibrationOutcome::NoMatch(NoMatchReason::NoAudioTracks),
            &mut warnings,
            &[],
            elapsed!(),
        );
    }
    if input.toc.audio_leadout_lba().is_none() {
        let message = "TOC 缺少尾随数据轨的会话边界证据，无法确定末音频轨的结束位置";
        if input.toc.audio_track_count() == 1 {
            return make_report!(
                CalibrationOutcome::Failed {
                    code: "CD_CAL_INVALID_TOC",
                    message: message.to_string(),
                },
                &mut warnings,
                &[],
                elapsed!(),
            );
        }
        warnings.push(format!("{message}，已排除末音频轨"));
    }
    ids = match accurate_rip_ids(input.toc) {
        Ok(ids) => Some(ids),
        Err(error) => {
            return make_report!(
                CalibrationOutcome::Failed {
                    code: "CD_CAL_INVALID_TOC",
                    message: format!("无法计算 AccurateRip DiscID：{error}"),
                },
                &mut warnings,
                &[],
                elapsed!(),
            );
        }
    };
    if let Some(outcome) = abort_kind!() {
        return make_report!(outcome, &mut warnings, &[], elapsed!());
    }

    // 1) AR 查询（联网，用户已确认；abort 闸门同时包含取消与超时）。
    progress(CalibrationProgress::new(
        CalibrationPhase::ArLookup,
        5.0,
        "查询 AccurateRip 数据库（联网）…",
    ));
    let abort = || user_cancel() || clock.now_ms().saturating_sub(started_ms) >= timeout_ms;
    let (lookup, stale_age) = ar.lookup(input.toc, &abort);
    if let Some(age) = stale_age {
        warnings.push(format!(
            "AccurateRip 结果为网络失败后回退的过期缓存（缓存年龄 {} 分钟）：数据可能过期，请留意",
            age.as_secs() / 60
        ));
    }
    if let Some(outcome) = abort_kind!() {
        return make_report!(outcome, &mut warnings, &[], elapsed!());
    }
    let database: ArDatabase = match lookup {
        ArLookup::Hit(database) => database,
        ArLookup::NotListed(reason) => {
            return make_report!(
                CalibrationOutcome::NoMatch(NoMatchReason::DiscNotListed {
                    detail: reason.label().to_string(),
                }),
                &mut warnings,
                &[],
                elapsed!(),
            );
        }
        ArLookup::Network { message } => {
            return make_report!(
                CalibrationOutcome::NoMatch(NoMatchReason::ArUnavailable {
                    detail: format!("网络错误：{message}"),
                }),
                &mut warnings,
                &[],
                elapsed!(),
            );
        }
        ArLookup::Server { status } => {
            return make_report!(
                CalibrationOutcome::NoMatch(NoMatchReason::ArUnavailable {
                    detail: format!("服务器 HTTP {status}"),
                }),
                &mut warnings,
                &[],
                elapsed!(),
            );
        }
        ArLookup::Malformed { message } => {
            return make_report!(
                CalibrationOutcome::NoMatch(NoMatchReason::ArUnavailable {
                    detail: format!("响应异常：{message}"),
                }),
                &mut warnings,
                &[],
                elapsed!(),
            );
        }
    };
    if database.records.is_empty() {
        return make_report!(
            CalibrationOutcome::NoMatch(NoMatchReason::DiscNotListed {
                detail: "数据库返回 0 条记录".to_string(),
            }),
            &mut warnings,
            &[],
            elapsed!(),
        );
    }
    db_records = database.record_count();
    db_max_confidence = database.max_confidence();
    if database.track_count() != input.toc.audio_track_count() {
        return make_report!(
            CalibrationOutcome::Failed {
                code: "CD_CAL_DB_MISMATCH",
                message: format!(
                    "AccurateRip 记录轨数 {} 与本地 TOC 音频轨数 {} 不一致（URL/ID 或响应异常）：无法校准",
                    database.track_count(),
                    input.toc.audio_track_count()
                ),
            },
            &mut warnings,
            &[],
            elapsed!(),
        );
    }
    let has_frame450 = database
        .records
        .iter()
        .any(|record| record.tracks.iter().any(|entry| entry.frame450_crc != 0));
    if !has_frame450 {
        return make_report!(
            CalibrationOutcome::NoMatch(NoMatchReason::NoFrame450Data),
            &mut warnings,
            &[],
            elapsed!(),
        );
    }

    // 2) 选择轨道。
    let selection = select_tracks(input.toc, &database, options);
    if selection.is_empty() {
        let min_frames = min_track_frames(options.range);
        return make_report!(
            CalibrationOutcome::NoMatch(NoMatchReason::NoUsableTracks {
                detail: format!(
                    "没有任何音轨同时满足「≥{min_frames} 帧」且 AR 记录含 Frame450 偏移数据"
                ),
            }),
            &mut warnings,
            &[],
            elapsed!(),
        );
    }
    tracks_used = selection.iter().map(|track| track.number).collect();
    let selected_numbers: Vec<u8> = selection.iter().map(|track| track.number).collect();
    let total_tracks = selection.len();

    // 3) 偏移 0 读 PCM（只读选中轨；单次读盘）。
    if let Some(outcome) = abort_kind!() {
        return make_report!(outcome, &mut warnings, &tracks_used, elapsed!());
    }
    progress(CalibrationProgress::new(
        CalibrationPhase::Reading,
        12.0,
        format!(
            "以偏移 0 读取参考盘 {} 条音轨（总时限 ≤{}s）…",
            total_tracks,
            options.timeout.as_secs()
        ),
    ));
    let read_settings = calibration_read_settings(0);
    let device = device_arg(input.drive);
    let mut reading_progress = |rip: RipProgress| {
        progress(
            CalibrationProgress::new(
                CalibrationPhase::Reading,
                12.0,
                format!(
                    "读取参考盘轨道 {}（{}/{} 帧，错误 {}）",
                    rip.track_number, rip.frames_read, rip.frames_total, rip.errors
                ),
            )
            .with_track(rip.track_number),
        );
    };
    let read_started_ms = clock.now_ms();
    let captured = reader.read_tracks(
        &device,
        input.toc,
        &selected_numbers,
        &read_settings,
        &mut reading_progress,
        &abort,
    );
    let phase1_read_ms = clock.now_ms().saturating_sub(read_started_ms);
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
                            code: "CD_CAL_CANCELLED",
                            message: "读盘被中止（未说明原因）".to_string(),
                        }
                    }
                }
                _ => CalibrationOutcome::Failed {
                    code: "CD_CAL_READ_FAILED",
                    message: format!("偏移 0 读参考盘失败：{}", error.message),
                },
            };
            return make_report!(outcome, &mut warnings, &tracks_used, elapsed!());
        }
    };

    // 校验 PCM 完整性（长度必须 = TOC 帧数 × 2352，不静默接受截断）。
    let mut captured_by_track: BTreeMap<u8, &CapturedTrack> = BTreeMap::new();
    for track in &captured.tracks {
        captured_by_track.insert(track.number, track);
    }
    let mut usable: Vec<(CalibrationTrack, &[u8])> = Vec::new();
    for track in &selection {
        let Some(captured_track) = captured_by_track.get(&track.number) else {
            warnings.push(format!(
                "轨道 {} 未被后端读出（读盘不完整）：不参与本次校准",
                track.number
            ));
            continue;
        };
        let expected_bytes = track.frames as usize * crate::cd::crc::BYTES_PER_SECTOR;
        if captured_track.pcm_le_bytes.len() != expected_bytes {
            warnings.push(format!(
                "轨道 {} PCM 长度不符（期望 {} 字节，实际 {}）：不参与本次校准",
                track.number,
                expected_bytes,
                captured_track.pcm_le_bytes.len()
            ));
            continue;
        }
        usable.push((*track, captured_track.pcm_le_bytes.as_slice()));
    }
    if usable.is_empty() {
        return make_report!(
            CalibrationOutcome::NoMatch(NoMatchReason::NoUsableTracks {
                detail: "偏移 0 读盘结果没有完整可用的选中轨（读盘错误/长度不符）".to_string(),
            }),
            &mut warnings,
            &tracks_used,
            elapsed!(),
        );
    }

    // 4) 扫描候选偏移（纯 CPU；精确扫描，无需粗/细分档）。
    if let Some(outcome) = abort_kind!() {
        return make_report!(outcome, &mut warnings, &tracks_used, elapsed!());
    }
    progress(CalibrationProgress::new(
        CalibrationPhase::Analyzing,
        45.0,
        format!(
            "扫描候选偏移 ±{}（{} 条轨的 Frame450CRC）…",
            options.range,
            usable.len()
        ),
    ));
    let scan = scan_candidate_offsets(
        &usable,
        &database,
        options.range,
        options.hint_offset,
        clock,
        started_ms,
        timeout_ms,
        user_cancel,
        |_offset, hits, percent| {
            progress(CalibrationProgress::new(
                CalibrationPhase::Analyzing,
                percent,
                format!("扫描候选偏移…（已发现 {} 个命中偏移）", hits.len()),
            ));
        },
    );
    let (mut candidates, mut intersection) = match scan {
        ScanOutcome::Done {
            candidates,
            intersection,
            diagnostics,
        } => {
            // 逐轨降级的非预期错误必须出现在报告里（不能静默丢弃）。
            warnings.extend(diagnostics);
            (candidates, intersection)
        }
        ScanOutcome::Cancelled => {
            return make_report!(
                CalibrationOutcome::Cancelled,
                &mut warnings,
                &tracks_used,
                elapsed!()
            );
        }
        ScanOutcome::TimedOut => {
            return make_report!(
                CalibrationOutcome::TimedOut,
                &mut warnings,
                &tracks_used,
                elapsed!()
            );
        }
    };
    if candidates.is_empty() {
        return make_report!(
            CalibrationOutcome::NoMatch(NoMatchReason::NoCandidate {
                range: options.range,
            }),
            &mut warnings,
            &tracks_used,
            elapsed!(),
        );
    }
    for candidate in candidates.iter_mut().chain(intersection.iter_mut()) {
        candidate.tracks_total = usable.len() as u8;
    }

    // 5) R96 推荐口径：优先「多轨交集」——所有被读轨都命中的偏移才是强候选
    //    （R102：交集由 `offset_search::intersect_track_scans` 计算）。
    //    - 恰好一个交集候选 → 唯一命中（进入复核）；
    //    - 多个交集候选 → 先用 R102 `decide_candidates_with_hint`（官方
    //      DriveOffsets 表 tie-break）判断：提示值命中候选时**先以该候选进入
    //      整轨 AR 复核**，复核通过才算唯一；复核失败/预算不足仍按多候选返回
    //      （不因表提示就给出单一结论；与 `commands.rs` 的 hint 契约一致）；
    //    - 没有交集候选但只有一个弱候选（只 1 条轨命中）→ 建议但标未验证；
    //    - 多个弱候选 → 多候选。
    let total_tracks_u8 = usable.len() as u8;
    let mut hinted_tie: Option<Vec<OffsetSuggestion>> = None;
    let unique_candidate: Option<OffsetSuggestion> = if intersection.len() == 1 {
        Some(intersection.remove(0))
    } else if intersection.len() > 1 {
        let offsets: Vec<i32> = intersection
            .iter()
            .map(|candidate| candidate.offset)
            .collect();
        match offset_search::decide_candidates_with_hint(&offsets, options.hint_offset) {
            offset_search::CandidateDecision::Unique {
                offset,
                source: offset_search::CandidateSource::DriveOffsetTable,
            } if options.verify_full_track => {
                hinted_tie = Some(intersection.clone());
                intersection
                    .iter()
                    .find(|candidate| candidate.offset == offset)
                    .cloned()
            }
            _ => {
                return make_report!(
                    CalibrationOutcome::Multiple(intersection.into_iter().take(8).collect()),
                    &mut warnings,
                    &tracks_used,
                    elapsed!()
                );
            }
        }
    } else if candidates.len() == 1 {
        // 单轨/弱命中：保留建议但强制标注未验证（复核后仍可能通过）。
        let mut only = candidates.remove(0);
        only.warnings.push(format!(
            "仅 {}/{} 条轨的 Frame450 命中该偏移（未形成多轨交集）：可靠性较低，请谨慎确认",
            only.tracks_confirmed, total_tracks_u8
        ));
        Some(only)
    } else {
        return make_report!(
            CalibrationOutcome::Multiple(candidates.into_iter().take(8).collect()),
            &mut warnings,
            &tracks_used,
            elapsed!()
        );
    };

    // 6) 唯一候选：可选整轨 AR 复核（重读候选偏移；不同偏移的 PCM 用同一后端）。
    let mut suggestion = unique_candidate.expect("上一步已覆盖全部分支");
    if options.verify_full_track {
        let budget_hint = elapsed!().saturating_add(phase1_read_ms);
        if budget_hint >= timeout_ms {
            suggestion.warnings.push(format!(
                "总时限 {}s 内不足以再读一次做整轨 AR 复核：建议值未经 AR 复核，请用户确认",
                options.timeout.as_secs()
            ));
        } else if let Some(outcome) = abort_kind!() {
            return make_report!(outcome, &mut warnings, &tracks_used, elapsed!());
        } else {
            progress(CalibrationProgress::new(
                CalibrationPhase::Verifying,
                80.0,
                format!(
                    "以候选偏移 {:+} 重读选中轨道做整轨 AR 复核…",
                    suggestion.offset
                ),
            ));
            let verify_settings = calibration_read_settings(suggestion.offset);
            let verify_captured = reader.read_tracks(
                &device,
                input.toc,
                &selected_numbers,
                &verify_settings,
                &mut |_| {},
                &abort,
            );
            match verify_captured {
                Ok(captured) => {
                    apply_full_track_verification(
                        &mut suggestion,
                        &usable,
                        &captured,
                        &database,
                        input.toc,
                    );
                }
                Err(error) if error.kind == BackendErrorKind::Cancelled => {
                    if user_cancel() {
                        return make_report!(
                            CalibrationOutcome::Cancelled,
                            &mut warnings,
                            &tracks_used,
                            elapsed!()
                        );
                    }
                    if elapsed!() >= timeout_ms {
                        suggestion.warnings.push(
                            "整轨 AR 复核超时（候选偏移已找到，但复核未完成）：请用户确认"
                                .to_string(),
                        );
                    } else {
                        suggestion
                            .warnings
                            .push(format!("整轨 AR 复核读盘被中止：{}", error.message));
                    }
                }
                Err(error) => {
                    suggestion.warnings.push(format!(
                        "整轨 AR 复核重读失败（{}）：建议值未经 AR 复核",
                        error.message
                    ));
                }
            }
        }
    } else {
        suggestion
            .warnings
            .push("未启用整轨 AR 复核（实验性开关关闭）：建议值仅基于 Frame450CRC".to_string());
    }

    // R102：官方表 tie-break 到唯一候选时，只有整轨 AR 复核通过才允许给单一
    // 建议；复核失败/预算不足仍按多候选返回（绝不因表提示就猜）。
    if let Some(multiple) = hinted_tie.take() {
        if !suggestion.ar_full_track_verified {
            warnings.push(format!(
                "官方 DriveOffsets 表在多个候选中 tie-break 到 {:+}，但整轨 AR 复核未通过/未完成：\
                 仍按多候选返回（不自动应用）",
                suggestion.offset
            ));
            return make_report!(
                CalibrationOutcome::Multiple(multiple),
                &mut warnings,
                &tracks_used,
                elapsed!()
            );
        }
    }
    // R96 §3.6：`|offset|>587` 的 libcdio-paranoia 上游缺陷警告（R102 移植文案）。
    if let Some(warning) = offset_search::paranoia_offset_warning(suggestion.offset) {
        suggestion.warnings.push(warning);
    }

    progress(CalibrationProgress::new(
        CalibrationPhase::Done,
        100.0,
        suggestion.summary_line(),
    ));
    make_report!(
        CalibrationOutcome::Unique(suggestion),
        &mut warnings,
        &tracks_used,
        elapsed!()
    )
}

/// 用「候选偏移重读」的 PCM 校验整轨 v1/v2 CRC 是否命中 AR 数据库。
fn apply_full_track_verification(
    suggestion: &mut OffsetSuggestion,
    usable: &[(CalibrationTrack, &[u8])],
    captured: &CapturedDisc,
    database: &ArDatabase,
    toc: &Toc,
) {
    let audio_last_ordinal = toc.audio_track_count().saturating_sub(1);
    let mut verified_records: BTreeSet<usize> = BTreeSet::new();
    let mut verified_tracks = 0u8;
    let mut max_confidence = 0u8;
    for (track, _) in usable {
        let Some(captured_track) = captured
            .tracks
            .iter()
            .find(|item| item.number == track.number)
        else {
            suggestion.warnings.push(format!(
                "AR 复核：轨道 {} 重读结果缺失，视为未通过复核",
                track.number
            ));
            continue;
        };
        let is_first = track.audio_ordinal == 0;
        let is_last = track.audio_ordinal as u32 == audio_last_ordinal as u32;
        let checksums = match ar_crc_v1_v2(&captured_track.pcm_le_bytes, is_first, is_last) {
            Ok(checksums) => checksums,
            Err(error) => {
                suggestion.warnings.push(format!(
                    "AR 复核：轨道 {} PCM 无法计算 CRC（{error}），视为未通过复核",
                    track.number
                ));
                continue;
            }
        };
        let mut track_verified = false;
        for (record_index, record) in database.records.iter().enumerate() {
            let Some(entry) = record.tracks.get(track.audio_ordinal as usize) else {
                continue;
            };
            // AR `.bin` 的空占位条目是 `crc == 0 && confidence == 0`：0 是无判别力
            // 的“空 CRC”，若本地 v1/v2 恰好为 0（极短/静音轨）会被误判成命中。
            if entry.crc == 0 || entry.confidence == 0 {
                continue;
            }
            if entry.crc == checksums.v1 || entry.crc == checksums.v2 {
                track_verified = true;
                verified_records.insert(record_index);
                max_confidence = max_confidence.max(entry.confidence);
            }
        }
        if track_verified {
            verified_tracks += 1;
        } else {
            suggestion.warnings.push(format!(
                "全轨 CRC 未命中（轨道 {}）：候选偏移可能错误/读盘有误，请用户确认",
                track.number
            ));
        }
    }
    suggestion.ar_full_track_verified = verified_tracks == usable.len() as u8;
    suggestion.verified_records = verified_records.into_iter().collect();
    if suggestion.ar_full_track_verified {
        suggestion.confidence = suggestion.confidence.max(max_confidence);
        suggestion.warnings.clear();
    }
}

/* ─── 持久化（校准 / 手动确认结果）──────────────────────────────────────── */

/// 记录来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffsetOrigin {
    /// AccurateRip 参考盘校准（唯一命中 + 整轨复核）。
    AccurateRipCalibration,
    /// R113：EAC 911 参考盘离线指纹校准（唯一命中；`verified` 仅在与已知偏移
    /// 交叉验证一致时为 true，否则是 tentative）。
    EacReferenceDiscCalibration,
    /// 用户手动确认（候选表/手输；**未验证**）。
    ManualConfirmation,
}

impl OffsetOrigin {
    /// 协议字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AccurateRipCalibration => "accurate_rip_calibration",
            Self::EacReferenceDiscCalibration => "eac_reference_disc_calibration",
            Self::ManualConfirmation => "manual_confirmation",
        }
    }

    /// 该方法是否**支持**「已验证」状态（AR / EAC 参考盘；手动确认永远 false）。
    ///
    /// 注意：EAC 参考盘在无法交叉验证时允许 `verified = false`（tentative），
    /// 这是与 AR 记录的差异（`validate` 里单独处理）。
    pub fn is_verified(self) -> bool {
        matches!(
            self,
            Self::AccurateRipCalibration | Self::EacReferenceDiscCalibration
        )
    }
}

/// 一条已保存的读偏移记录（按光驱匹配；写入 `<Blushift>/cd-offset-calibration.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationRecord {
    /// 盘符/槽位（无冒号）：Windows 大写字母；Linux 槽位 `0-9` / `a-z` 原样保留。
    pub drive_letter: String,
    /// INQUIRY vendor（探测失败为空）。
    #[serde(default)]
    pub vendor: String,
    /// INQUIRY product（探测失败为空）。
    #[serde(default)]
    pub product: String,
    /// 固件版本（可为空）。
    #[serde(default)]
    pub revision: String,
    /// R114：INQUIRY 序列号（部分光驱/USB 桥不提供；driveKey 与同型号多盘区分用）。
    #[serde(default)]
    pub serial_number: Option<String>,
    /// 匹配键（`VENDOR|PRODUCT[|FW:..][|SN:..]` 规范化；无身份时 `drive:F`）。
    pub drive_key: String,
    /// 读偏移（sample-pair；EAC/cyanrip `-s` 同口径）。
    pub offset: i32,
    /// 来源。
    pub origin: OffsetOrigin,
    /// 是否通过 AR 复核 / EAC 参考盘交叉验证（手动确认为 false）。
    pub verified: bool,
    /// R114：是否为 tentative（EAC 参考盘未与 DriveOffsets/已验证校准交叉验证）。
    ///
    /// tentative 记录**允许保存**（供 UI 展示/复核），但解析层**不自动采用**；
    /// AR/手动记录的该字段恒为 false（`validate` 强制）。
    #[serde(default)]
    pub tentative: bool,
    /// 参考盘名称/专辑（AR 校准时有）。
    #[serde(default)]
    pub reference_disc: Option<String>,
    /// AR disc id 1。
    #[serde(default)]
    pub ar_disc_id1: Option<u32>,
    /// AR disc id 2。
    #[serde(default)]
    pub ar_disc_id2: Option<u32>,
    /// 命中 confidence。
    #[serde(default)]
    pub ar_confidence: Option<u8>,
    /// R113：EAC 参考盘命中的 CDDB DiscID（EAC 校准时有；旧 JSON 缺省 `None`）。
    #[serde(default)]
    pub reference_disc_id: Option<u32>,
    /// R113：EAC 参考盘 32 B 指纹在参考窗口内的命中处数（EAC 校准时有）。
    #[serde(default)]
    pub fingerprint_match: Option<u32>,
    /// R113：EAC 参考盘指纹命中的窗口 pair 下标（审计 `offset = pair − 零点`）。
    #[serde(default)]
    pub fingerprint_pair: Option<u32>,
    /// R113：EAC 参考盘读取变体/取证说明（如 `cyanrip:track_selection+flac_decode`）。
    #[serde(default)]
    pub read_variant: Option<String>,
    /// 复核/命中的轨数。
    #[serde(default)]
    pub tracks_confirmed: u8,
    /// 参与校准的轨数。
    #[serde(default)]
    pub tracks_total: u8,
    /// 保存时间（UTC ISO-8601，由命令层提供）。
    #[serde(default)]
    pub calibrated_at: String,
    /// 备注（自由文本，最长 200 字符）。
    #[serde(default)]
    pub note: Option<String>,
}

/// 盘符/槽位规范化（平台感知）：Linux 槽位（`'0'..='9'` / `'a'..='z'`，如 `'a'` = sr10）
/// **原样保留**，绝不折叠成大写 Windows 盘符；Windows 盘符统一大写。
fn normalize_drive_slot(drive: char) -> char {
    #[cfg(target_os = "linux")]
    {
        if blushift_core::linux_sys::sr_index_from_slot(drive).is_some() {
            return drive;
        }
    }
    drive.to_ascii_uppercase()
}

/// 单字符盘符/槽位文本是否合法（平台感知；持久化记录可能被手改）。
///
/// Windows：只接受 `A-Z`；Linux：接受 `'0'..='9'` / `'a'..='z'` 槽位或大写 `A-Z`
/// （后者用于跨平台 mock/Windows 盘符兼容）。
fn is_valid_drive_letter_text(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(letter) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        blushift_core::linux_sys::sr_index_from_slot(letter).is_some() || letter.is_ascii_uppercase()
    }
    #[cfg(not(target_os = "linux"))]
    {
        letter.is_ascii_alphabetic()
    }
}

impl CalibrationRecord {
    /// 由唯一建议 + 报告构造记录（命令层 apply 时调用，不写盘）。
    ///
    /// R113：按 `suggestion.method` 分派来源字段：
    /// - AR → `AccurateRipCalibration`，带 AR disc ID / confidence；
    /// - EAC 参考盘 → `EacReferenceDiscCalibration`，带 CDDB ID / 指纹命中数 / pair；
    ///   `verified` 取交叉验证结论（tentative 时 false，允许保存但明确未验证）。
    pub fn from_suggestion(
        report: &CalibrationReport,
        suggestion: &OffsetSuggestion,
        drive: char,
        calibrated_at: impl Into<String>,
    ) -> Self {
        let (vendor, product, revision, serial_number) = match &report.identity {
            Some(identity) => (
                identity.vendor.clone(),
                identity.product.clone(),
                identity.revision.clone(),
                identity.serial_number.clone(),
            ),
            None => (String::new(), String::new(), String::new(), None),
        };
        let reference_disc = report
            .reference_disc
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| text.chars().take(MAX_REFERENCE_TEXT).collect::<String>());
        let evidence = report.eac_reference.as_ref();
        let is_eac = suggestion.method == CalibrationMethod::EacReference;
        let tentative = is_eac && evidence.is_none_or(|evidence| evidence.tentative);
        Self {
            drive_letter: normalize_drive_slot(drive).to_string(),
            drive_key: drive_key(drive, report.identity.as_ref()),
            vendor,
            product,
            revision,
            serial_number,
            offset: suggestion.offset,
            origin: if is_eac {
                OffsetOrigin::EacReferenceDiscCalibration
            } else {
                OffsetOrigin::AccurateRipCalibration
            },
            verified: if is_eac {
                !tentative
            } else {
                suggestion.ar_full_track_verified
            },
            tentative,
            reference_disc,
            ar_disc_id1: if is_eac { None } else { report.ids.map(|ids| ids.id1) },
            ar_disc_id2: if is_eac { None } else { report.ids.map(|ids| ids.id2) },
            ar_confidence: if is_eac {
                None
            } else {
                Some(suggestion.confidence)
            },
            reference_disc_id: if is_eac {
                evidence.map(|evidence| evidence.disc_id)
            } else {
                None
            },
            fingerprint_match: if is_eac {
                suggestion.eac_fingerprint_matches
            } else {
                None
            },
            fingerprint_pair: if is_eac {
                evidence.map(|evidence| evidence.pair_index)
            } else {
                None
            },
            read_variant: if is_eac {
                Some("cyanrip:track_selection+flac_decode".to_string())
            } else {
                None
            },
            tracks_confirmed: suggestion.tracks_confirmed,
            tracks_total: suggestion.tracks_total,
            calibrated_at: calibrated_at.into(),
            note: None,
        }
    }

    /// 构造手动确认记录（**未验证**；只能来自用户显式确认）。
    pub fn manual(
        drive: char,
        identity: Option<&DriveIdentity>,
        offset: i32,
        calibrated_at: impl Into<String>,
    ) -> Self {
        let (vendor, product, revision, serial_number) = match identity {
            Some(identity) => (
                identity.vendor.clone(),
                identity.product.clone(),
                identity.revision.clone(),
                identity.serial_number.clone(),
            ),
            None => (String::new(), String::new(), String::new(), None),
        };
        Self {
            drive_letter: normalize_drive_slot(drive).to_string(),
            drive_key: drive_key(drive, identity),
            vendor,
            product,
            revision,
            serial_number,
            offset,
            origin: OffsetOrigin::ManualConfirmation,
            verified: false,
            tentative: false,
            reference_disc: None,
            ar_disc_id1: None,
            ar_disc_id2: None,
            ar_confidence: None,
            reference_disc_id: None,
            fingerprint_match: None,
            fingerprint_pair: None,
            read_variant: None,
            tracks_confirmed: 0,
            tracks_total: 0,
            calibrated_at: calibrated_at.into(),
            note: Some("用户手动确认（未经 AccurateRip 校准，未验证）".to_string()),
        }
    }

    /// 校验记录（持久化文件可能被手改成越界值）。
    ///
    /// 来源规则（R113）：
    /// - AR 校准：携带 AR disc ID/confidence/reference_disc；`verified` 必须 true
    ///   （沿用 R94 语义：未通过整轨复核的 AR 结果不可持久化）；
    /// - EAC 参考盘：必须携带 CDDB ID + 指纹命中数（`verified` 允许 false =
    ///   tentative，但此时不得携带 AR 字段）；
    /// - 手动确认：不得携带任何 AR/EAC 引用字段，且永远未验证。
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_drive_letter_text(&self.drive_letter) {
            #[cfg(target_os = "linux")]
            let accepted = "只接受 Linux 槽位 0-9 / a-z 或大写 A-Z";
            #[cfg(not(target_os = "linux"))]
            let accepted = "只接受 A-Z";
            return Err(format!(
                "盘符非法：{:?}（{accepted}）",
                self.drive_letter
            ));
        }
        let max = MAX_SEARCH_RANGE as i32;
        if self.offset < -max || self.offset > max {
            return Err(format!(
                "读偏移 {} 超出允许范围 [-{max}, +{max}]（sample-pair）",
                self.offset
            ));
        }
        if self.drive_key.trim().is_empty() {
            return Err("driveKey 为空".to_string());
        }
        match self.origin {
            OffsetOrigin::AccurateRipCalibration => {
                if !self.verified {
                    return Err("AR 校准记录的 verified 必须为 true".to_string());
                }
                if self.tentative {
                    return Err("AR 校准记录不得标记为 tentative".to_string());
                }
                if self.reference_disc_id.is_some()
                    || self.fingerprint_match.is_some()
                    || self.fingerprint_pair.is_some()
                    || self.read_variant.is_some()
                {
                    return Err("AR 校准记录不得携带 EAC 参考盘字段".to_string());
                }
            }
            OffsetOrigin::EacReferenceDiscCalibration => {
                if self.ar_disc_id1.is_some()
                    || self.ar_disc_id2.is_some()
                    || self.ar_confidence.is_some()
                {
                    return Err("EAC 参考盘校准记录不得携带 AccurateRip 结论字段".to_string());
                }
                if self.reference_disc_id.is_none() || self.fingerprint_match.is_none() {
                    return Err(
                        "EAC 参考盘校准记录必须携带 CDDB ID（referenceDiscId）与指纹命中数（fingerprintMatch）"
                            .to_string(),
                    );
                }
                // R114：tentative 与 verified 互斥；tentative 记录允许保存但解析层不自动采用。
                if self.tentative && self.verified {
                    return Err(
                        "EAC 参考盘校准记录不得同时标记 verified 与 tentative".to_string()
                    );
                }
            }
            OffsetOrigin::ManualConfirmation => {
                if self.verified || self.tentative {
                    return Err("手动确认记录不得标记为已验证/tentative".to_string());
                }
                if self.ar_disc_id1.is_some()
                    || self.ar_disc_id2.is_some()
                    || self.ar_confidence.is_some()
                    || self.reference_disc.is_some()
                    || self.reference_disc_id.is_some()
                    || self.fingerprint_match.is_some()
                    || self.fingerprint_pair.is_some()
                    || self.read_variant.is_some()
                {
                    return Err("手动确认记录不得携带 AR/EAC 参考盘结论字段".to_string());
                }
            }
        }
        Ok(())
    }

    /// 是否与本光驱匹配（优先 vendor/product 规范化；无身份时退化为盘符）。
    ///
    /// R114：记录与探测身份都带序列号时，序列号也必须一致（区分同型号多台/多盘位；
    /// 旧记录无序列号时仍按型号匹配，避免旧 JSON 失效）。固件版本变化不影响匹配。
    pub fn matches_drive(&self, drive: char, identity: Option<&DriveIdentity>) -> bool {
        if self.drive_letter != normalize_drive_slot(drive).to_string() {
            return false;
        }
        match identity {
            Some(identity) => {
                if self.vendor.trim().is_empty() && self.product.trim().is_empty() {
                    // 记录无身份 → 只按盘符匹配（仍可能命中；UI 会标注“按盘符匹配”）。
                    return true;
                }
                if normalize_model(&self.vendor, &self.product)
                    != normalize_model(&identity.vendor, &identity.product)
                {
                    return false;
                }
                match (
                    self.serial_number.as_deref().map(normalize_serial),
                    identity.serial_number.as_deref().map(normalize_serial),
                ) {
                    (Some(recorded), Some(current)) if !recorded.is_empty() && !current.is_empty() => {
                        recorded == current
                    }
                    _ => true,
                }
            }
            None => true,
        }
    }

    /// 一行摘要（UI：已校准/手动确认 + 未验证徽标）。
    pub fn summary_line(&self) -> String {
        let reference = self
            .reference_disc
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(|text| format!("，参考盘 {text}"))
            .unwrap_or_default();
        match self.origin {
            OffsetOrigin::ManualConfirmation => format!(
                "手动确认（未验证）：读偏移 {:+}{reference}（{}，未验证）",
                self.offset, self.drive_letter
            ),
            OffsetOrigin::AccurateRipCalibration => {
                let confidence = self
                    .ar_confidence
                    .map(|confidence| format!("，confidence {confidence}"))
                    .unwrap_or_default();
                format!(
                    "AR 参考盘校准：读偏移 {:+}{reference}{confidence}（{}，{}）",
                    self.offset,
                    self.drive_letter,
                    if self.verified {
                        "AR 命中"
                    } else {
                        "未验证"
                    }
                )
            }
            OffsetOrigin::EacReferenceDiscCalibration => {
                let disc_id = self
                    .reference_disc_id
                    .map(|id| format!("，CDDB 0x{id:08X}"))
                    .unwrap_or_default();
                let matches = self
                    .fingerprint_match
                    .map(|count| format!("，32 B 指纹 {count} 处匹配"))
                    .unwrap_or_default();
                format!(
                    "EAC 离线参考盘校准：读偏移 {:+}{reference}{disc_id}{matches}（{}，{}）",
                    self.offset,
                    self.drive_letter,
                    if self.verified && !self.tentative {
                        "已与已知偏移交叉验证"
                    } else {
                        "tentative（未验证；不自动采用）"
                    }
                )
            }
        }
    }
}

/// 来源优先级（数字越小优先级越高；R113：AR > EAC 参考盘 > 手动确认）。
pub fn origin_priority(origin: OffsetOrigin) -> u8 {
    match origin {
        OffsetOrigin::AccurateRipCalibration => 0,
        OffsetOrigin::EacReferenceDiscCalibration => 1,
        OffsetOrigin::ManualConfirmation => 2,
    }
}

/// 规范化型号匹配键（R114）：`VENDOR|PRODUCT[|FW:<firmware>][|SN:<serial>]`。
///
/// `vendor`/`product` 规范化后为空 → 退化为 `drive:<letter>`（旧口径）。
/// 固件/序列号在可用时追加，用于同型号多台光驱的区分；旧记录（无追加段）仍可
/// 通过 [`CalibrationRecord::matches_drive`] 按型号匹配。
pub fn drive_key(drive: char, identity: Option<&DriveIdentity>) -> String {
    match identity {
        Some(identity) => {
            let model = normalize_model(&identity.vendor, &identity.product);
            if model.is_empty() {
                return format!("drive:{}", normalize_drive_slot(drive));
            }
            let mut key = model;
            let revision = normalize_serial(&identity.revision);
            if !revision.is_empty() {
                key.push_str("|FW:");
                key.push_str(&revision);
            }
            if let Some(serial) = identity.serial_number.as_deref().map(normalize_serial) {
                if !serial.is_empty() {
                    key.push_str("|SN:");
                    key.push_str(&serial);
                }
            }
            key
        }
        None => format!("drive:{}", normalize_drive_slot(drive)),
    }
}

/// 规范化序列号/固件文本（大写、去首尾空白、控制字符剔除）。
fn normalize_serial(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_uppercase()
}

fn normalize_model(vendor: &str, product: &str) -> String {
    fn norm(value: &str) -> String {
        let mut text = String::with_capacity(value.len());
        let mut pending_space = false;
        for ch in value.trim().chars() {
            if ch.is_whitespace() {
                pending_space = !text.is_empty();
                continue;
            }
            if pending_space {
                text.push(' ');
                pending_space = false;
            }
            text.extend(ch.to_uppercase());
        }
        text
    }
    let vendor = norm(vendor);
    let product = norm(product);
    format!("{vendor}|{product}")
}

/// 持久化存储（文件：`<Blushift 根>/cd-offset-calibration.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationStore {
    /// schema 版本（未来字段演进用）。
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// 记录列表（一条/光驱；同一光驱 upsert 覆盖）。
    #[serde(default)]
    pub records: Vec<CalibrationRecord>,
}

fn default_schema_version() -> u32 {
    STORE_SCHEMA_VERSION
}

impl Default for CalibrationStore {
    fn default() -> Self {
        Self {
            schema_version: STORE_SCHEMA_VERSION,
            records: Vec::new(),
        }
    }
}

/// [`CalibrationStore::load_with_recovery`] 的读取结果（R114）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalibrationStoreLoadOutcome {
    /// 已加载存储（主文件或备份）。
    pub store: CalibrationStore,
    /// 恢复说明（主文件正常时为 `None`）。
    pub warning: Option<String>,
    /// 是否来自 `.bak` 备份（主文件损坏时）。
    pub recovered_from_backup: bool,
}

/// 校准设置备份路径（`<主文件>.bak`）。
pub fn store_backup_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| STORE_FILE_NAME.to_string());
    path.with_file_name(format!("{file_name}{STORE_BACKUP_SUFFIX}"))
}

/// 存储错误（命令层映射成 `CD_CAL_STORE_FAILED`；读取损坏文件时**不**静默清空）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalibrationStoreError {
    /// IO 错误。
    Io(String),
    /// JSON 解析失败（文件被手改/损坏）。
    Parse(String),
    /// 记录校验失败。
    InvalidRecord(String),
    /// 不支持的 schema 版本。
    Schema { found: u32 },
}

impl fmt::Display for CalibrationStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "读写校准设置失败：{message}"),
            Self::Parse(message) => write!(formatter, "校准设置 JSON 解析失败：{message}"),
            Self::InvalidRecord(message) => write!(formatter, "校准设置记录非法：{message}"),
            Self::Schema { found } => write!(
                formatter,
                "校准设置 schema 版本 {found} 不受支持（本版本支持 {STORE_SCHEMA_VERSION}）"
            ),
        }
    }
}

impl Error for CalibrationStoreError {}

impl CalibrationStore {
    /// 空存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 校准设置文件路径：`<Blushift 根>/cd-offset-calibration.json`
    /// （用户态根不可用时回退便携 `<exe>\data`）。
    pub fn path_for(env: &ProbeEnv) -> PathBuf {
        match env.blushift_root() {
            Some(root) => root.join(STORE_FILE_NAME),
            None => env.portable_data_dir().join(STORE_FILE_NAME),
        }
    }

    /// 从文件加载（文件不存在 = 空存储；损坏/非法记录返回错误，**绝不静默清空**）。
    ///
    /// R114：接受旧 schema（v1）文件（缺失字段走 `serde(default)`）；未来 schema
    /// （> [`STORE_SCHEMA_VERSION`]）明确拒绝。需要「主文件损坏 → 备份回退」时用
    /// [`Self::load_with_recovery`]。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CalibrationStoreError> {
        let path = path.as_ref();
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new());
            }
            Err(error) => return Err(CalibrationStoreError::Io(error.to_string())),
        };
        let store: CalibrationStore = serde_json::from_slice(&bytes)
            .map_err(|error| CalibrationStoreError::Parse(error.to_string()))?;
        if store.schema_version > STORE_SCHEMA_VERSION {
            return Err(CalibrationStoreError::Schema {
                found: store.schema_version,
            });
        }
        for record in &store.records {
            record
                .validate()
                .map_err(CalibrationStoreError::InvalidRecord)?;
        }
        Ok(store)
    }

    /// 读取并**回退备份**（R114）：主文件解析/校验失败且存在 `.bak` 时读备份。
    ///
    /// 语义：
    /// - 主文件正常 → 直接返回；
    /// - 主文件找不到 → 空存储（不自动用备份“复活”被删除的设置）；
    /// - 主文件损坏/非法且备份可读 → 返回备份记录 + warning（`recovered_from_backup=true`）；
    /// - 主文件损坏且备份也损坏 → 返回**主文件**错误（命令层展示 warning、绝不覆盖文件）。
    pub fn load_with_recovery(
        path: impl AsRef<Path>,
    ) -> Result<CalibrationStoreLoadOutcome, CalibrationStoreError> {
        let path = path.as_ref();
        match Self::load(path) {
            Ok(store) => Ok(CalibrationStoreLoadOutcome {
                store,
                warning: None,
                recovered_from_backup: false,
            }),
            Err(primary) => {
                let backup = store_backup_path(path);
                if !backup.is_file() {
                    return Err(primary);
                }
                match Self::load(&backup) {
                    Ok(store) => Ok(CalibrationStoreLoadOutcome {
                        store,
                        warning: Some(format!(
                            "校准设置文件损坏/非法（{primary}）：已从备份 {} 恢复读取；\
                             主文件不会被静默覆盖，下一次成功写入会重建主文件并更新备份",
                            backup.display()
                        )),
                        recovered_from_backup: true,
                    }),
                    Err(backup_error) => Err(CalibrationStoreError::Io(format!(
                        "{primary}；备份 {} 也不可用：{backup_error}",
                        backup.display()
                    ))),
                }
            }
        }
    }

    /// 原子保存（R114：旧文件备份 + 同目录临时文件 + fsync + rename；失败清理临时文件）。
    ///
    /// 顺序保证：先把新内容写进临时文件并落盘，再把**现有**文件复制为 `.bak`，最后
    /// rename 覆盖主文件。即使进程在 rename 前后崩溃，主文件/备份至少有一份完整 JSON。
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), CalibrationStoreError> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        if let Some(parent) = parent {
            std::fs::create_dir_all(parent)
                .map_err(|error| CalibrationStoreError::Io(error.to_string()))?;
        }
        let text = serde_json::to_vec_pretty(self)
            .map_err(|error| CalibrationStoreError::Parse(error.to_string()))?;
        let temp = temp_sibling(path);
        // 1) 临时文件 + fsync（崩溃时不会留下半截 JSON 被当成主文件）。
        if let Err(error) = write_file_synced(&temp, &text) {
            let _ = std::fs::remove_file(&temp);
            return Err(CalibrationStoreError::Io(error.to_string()));
        }
        // 2) 备份上一份主文件（best-effort：备份失败不阻断原子替换，主文件仍完整）。
        if path.is_file() {
            let _ = std::fs::copy(path, store_backup_path(path));
        }
        // 3) 原子替换。
        if let Err(error) = std::fs::rename(&temp, path) {
            let _ = std::fs::remove_file(&temp);
            return Err(CalibrationStoreError::Io(error.to_string()));
        }
        Ok(())
    }

    /// 查找某光驱的**生效**记录（同型号多盘符时优先同盘符）。
    ///
    /// 优先级（R113）：AR 校准 > EAC 参考盘校准 > 手动确认；同来源同盘符优先。
    /// 冲突（AR 与 EAC 数值不一致）由 `pipeline::resolve_offset_with_calibration`
    /// 负责检测并拒绝自动采用——本方法只按来源优先级返回第一条，供状态展示。
    pub fn find(
        &self,
        drive: char,
        identity: Option<&DriveIdentity>,
    ) -> Option<&CalibrationRecord> {
        let mut matches: Vec<&CalibrationRecord> = self
            .records
            .iter()
            .filter(|record| record.matches_drive(drive, identity))
            .collect();
        matches.sort_by_key(|record| origin_priority(record.origin));
        let key = drive_key(drive, identity);
        matches
            .iter()
            .find(|record| record.drive_key == key)
            .copied()
            .or_else(|| matches.first().copied())
    }

    /// 查找某光驱的**全部**匹配记录（R113：AR/EAC/手动可并存，供优先级/冲突检测）。
    ///
    /// 排序：同盘符优先 + 来源优先级（AR > EAC > 手动）。
    pub fn find_all(
        &self,
        drive: char,
        identity: Option<&DriveIdentity>,
    ) -> Vec<&CalibrationRecord> {
        let key = drive_key(drive, identity);
        let mut matches: Vec<&CalibrationRecord> = self
            .records
            .iter()
            .filter(|record| record.matches_drive(drive, identity))
            .collect();
        matches.sort_by_key(|record| {
            (
                record.drive_key != key,
                origin_priority(record.origin),
                record.calibrated_at.clone(),
            )
        });
        matches
    }

    /// upsert（同来源覆盖：同一光驱允许多来源记录并存，供优先级/冲突检测）。
    ///
    /// R94 旧行为是「一个光驱一条记录、后写覆盖一切」；R113 起按 `(driveKey,
    /// driveLetter, origin)` 覆盖：AR 与 EAC 参考盘记录可同时存在（若数值冲突，
    /// 解析层不自动采用并 warning），手动确认也不覆盖更高优先级的校准记录。
    pub fn upsert(
        &mut self,
        record: CalibrationRecord,
    ) -> Result<Option<CalibrationRecord>, CalibrationStoreError> {
        record
            .validate()
            .map_err(CalibrationStoreError::InvalidRecord)?;
        let replaced = self
            .records
            .iter()
            .position(|existing| {
                existing.origin == record.origin
                    && existing.drive_letter == record.drive_letter
                    && (existing.drive_key == record.drive_key
                        // R114：固件/序列号变化导致 driveKey 变化时，同型号同来源仍覆盖，
                        // 避免同名光驱累积多条互相冲突的记录。
                        || normalize_model(&existing.vendor, &existing.product)
                            == normalize_model(&record.vendor, &record.product))
            })
            .map(|index| self.records.remove(index));
        self.records.push(record);
        Ok(replaced)
    }

    /// 删除指定光驱的匹配记录。无身份时按盘符或槽位删除全部记录。
    pub fn remove(&mut self, drive: char, identity: Option<&DriveIdentity>) -> usize {
        let before = self.records.len();
        self.records
            .retain(|record| !record.matches_drive(drive, identity));
        before - self.records.len()
    }

    /// 清空全部记录（“恢复自动匹配”）。返回删除条数。
    pub fn clear(&mut self) -> usize {
        let count = self.records.len();
        self.records.clear();
        count
    }
}

/// 同目录临时文件名（唯一后缀：pid + 进程内序号）。
fn temp_sibling(path: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| STORE_FILE_NAME.to_string());
    path.with_file_name(format!(
        "{file_name}.{}.{}.tmp",
        std::process::id(),
        sequence
    ))
}

/// 写临时文件并 `fsync`（R114：崩溃时不会把半截 JSON 当成主文件）。
fn write_file_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/* ─── R114：读偏移来源优先级解析（自动校准/抓轨共用）────────────────────── */

/// 读偏移未验证时的统一警示（R114：与 `pipeline::OFFSET_UNVERIFIED_WARNING` 同口径）。
pub const OFFSET_UNVERIFIED_NOTE: &str = "读偏移未验证（手动覆盖/默认 0 或缺少官方表）：\
     AccurateRip/CTDB 不匹配不能判定为“校验不通过”，校验结论不可靠";

/// 偏移来源（R114 优先级，数字越小优先级越高）。
///
/// 与 [`OffsetOrigin`] 的区别：本枚举描述**这次解析结果**来自哪一层，`OffsetOrigin`
/// 只描述持久化校准记录本身的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnownOffsetSource {
    /// 1. 用户显式固定覆盖（不自动改动）。
    UserOverride,
    /// 2. DriveOffsets **精确匹配**（默认最高自动置信度；命中不联网/不读盘）。
    DriveOffsetsTable,
    /// 3. 已落盘的**已验证**校准缓存（同驱动：AR 已验证 / EAC 已交叉验证）。
    SavedCalibration,
    /// 4. AR 云端自动校准（本次运行；唯一命中且整轨复核通过才 verified）。
    AccurateRip,
    /// 5. EAC 911 参考盘离线校准（tentative 除非与表/缓存一致）。
    EacReference,
    /// 6. 已保存的手动确认（采用且标记未验证）。
    ManualConfirmation,
    /// DriveOffsets 同厂商模糊建议（未验证，需用户确认）。
    ManualSuggestion,
    /// 7. 回退 0（未验证警告）。
    DefaultZero,
}

impl KnownOffsetSource {
    /// 协议/日志字符串（DTO/前端 badge 共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserOverride | Self::ManualConfirmation => "user_override",
            Self::DriveOffsetsTable => "drive_offsets_table",
            Self::SavedCalibration => "saved_calibration",
            Self::AccurateRip => "accurate_rip",
            Self::EacReference => "eac_reference",
            Self::ManualSuggestion => "manual_suggestion",
            Self::DefaultZero => "default_zero",
        }
    }

    /// 中文展示名（UI 状态卡/结果页）。
    pub fn label(self) -> &'static str {
        match self {
            Self::UserOverride => "用户显式固定覆盖",
            Self::DriveOffsetsTable => "官方 DriveOffsets 表精确匹配",
            Self::SavedCalibration => "已保存的已验证校准",
            Self::AccurateRip => "本次 AccurateRip 校准已验证",
            Self::EacReference => "EAC 911 参考盘校准",
            Self::ManualConfirmation => "已保存的手动确认",
            Self::ManualSuggestion => "未验证建议（需确认）",
            Self::DefaultZero => "回退 0（未验证）",
        }
    }

    /// 该来源是否可能直接作为“已验证”结果（缓存/表/AR 复核/EAC 交叉验证）。
    pub fn can_be_verified(self) -> bool {
        matches!(
            self,
            Self::DriveOffsetsTable | Self::SavedCalibration | Self::AccurateRip | Self::EacReference
        )
    }
}

/// 官方 DriveOffsets 表命中证据（展示/审计用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownOffsetTableEvidence {
    /// 命中的表内名称（便于用户核对型号）。
    pub matched_name: String,
    /// 表内提交次数。
    pub submissions: u32,
    /// 提交一致百分比（HTML 快照可用时）。
    pub percent: Option<u8>,
    /// 是否规范化后的**精确**匹配（false = 容错回退，只能作为未验证建议）。
    pub exact: bool,
    /// 表来源。
    pub table_origin: OffsetTableOrigin,
    /// 表记录数。
    pub table_records: usize,
    /// 表快照日期。
    pub table_date: Option<String>,
}

/// 已落盘校准缓存分类（R114：AR/EAC/手动并存 + 冲突检测）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CachedCalibrationView {
    /// 可自动采用的已验证记录（AR 已验证优先；否则 EAC 已交叉验证）。
    pub verified: Option<CalibrationRecord>,
    /// EAC tentative 记录（展示/复核用；**不自动采用**）。
    pub tentative: Option<CalibrationRecord>,
    /// 用户已确认的手动偏移记录（未验证）。
    pub manual: Option<CalibrationRecord>,
    /// 冲突说明（AR/EAC 已验证值不一致；此时 `verified = None`）。
    pub conflicts: Vec<String>,
    /// 非致命告警。
    pub warnings: Vec<String>,
}

/// 分类某光驱的已保存校准记录（纯函数，不读盘/不联网）。
pub fn cached_calibration_view(
    store: &CalibrationStore,
    drive: char,
    identity: Option<&DriveIdentity>,
) -> CachedCalibrationView {
    let mut view = CachedCalibrationView::default();
    let records = store.find_all(drive, identity);
    let mut ar_verified: Option<&CalibrationRecord> = None;
    let mut eac_verified: Option<&CalibrationRecord> = None;
    for record in records {
        match record.origin {
            OffsetOrigin::AccurateRipCalibration if record.verified && !record.tentative => {
                if ar_verified.is_none() {
                    ar_verified = Some(record);
                }
            }
            OffsetOrigin::EacReferenceDiscCalibration => {
                if record.verified && !record.tentative {
                    if eac_verified.is_none() {
                        eac_verified = Some(record);
                    }
                } else if view.tentative.is_none() {
                    view.tentative = Some(record.clone());
                }
            }
            OffsetOrigin::ManualConfirmation => {
                if view.manual.is_none() {
                    view.manual = Some(record.clone());
                }
            }
            _ => {}
        }
    }
    match (ar_verified, eac_verified) {
        (Some(ar), Some(eac)) if ar.offset != eac.offset => {
            view.conflicts.push(format!(
                "读偏移校准记录冲突：AR 参考盘校准 {:?} 与 EAC 离线参考盘校准 {:?} 不一致——\
                 两个独立测量的冲突说明至少一个不可靠，本次**不自动采用任一校准值**；\
                 请重新校准/复核后再抓轨（可先用 AR 校准交叉验证，或清除其中一条记录）",
                format!("{:+}", ar.offset),
                format!("{:+}", eac.offset)
            ));
        }
        (Some(ar), _) => view.verified = Some(ar.clone()),
        (None, Some(eac)) => {
            if view.tentative.as_ref().is_some_and(|t| t.offset == eac.offset) {
                // 同来源新旧记录：已验证记录优先，tentative 仅作展示。
            }
            view.verified = Some(eac.clone());
        }
        (None, None) => {}
    }
    if let Some(tentative) = &view.tentative {
        view.warnings.push(format!(
            "已保存的 EAC 离线参考盘校准为 tentative（读偏移 {:+}，来源 {}）：未与 DriveOffsets/AR \
             校准交叉验证，**不自动采用**；可用「重新校准」获取已验证结果",
            tentative.offset,
            tentative.reference_disc.as_deref().unwrap_or("参考盘")
        ));
    }
    view
}

/// 优先级解析输入（R114）。
pub struct KnownOffsetInput<'a> {
    /// 盘符（大写字母）。
    pub drive: char,
    /// 光驱身份（探测失败为 `None`）。
    pub identity: Option<&'a DriveIdentity>,
    /// 用户显式固定覆盖（优先级 1；`None` = 未固定）。
    pub override_value: Option<i32>,
    /// 官方 DriveOffsets 表（未加载 = `None`）。
    pub table: Option<&'a DriveOffsetTable>,
    /// 已保存校准设置（未加载/损坏 = `None`）。
    pub store: Option<&'a CalibrationStore>,
}

/// 优先级解析结果（R114：`cd_auto_calibrate`/抓轨共用）。
#[derive(Debug, Clone, PartialEq)]
pub struct KnownOffsetResolution {
    /// 解析出的读偏移（`adopted = false` 时可能是“建议值”或 0）。
    pub offset: i32,
    /// 来源层。
    pub source: KnownOffsetSource,
    /// 是否已验证（官方表精确命中 / 已验证缓存 / AR 复核 / EAC 交叉验证）。
    pub verified: bool,
    /// 是否可直接采用（false = 仅展示建议，需用户确认或以其他方式解析）。
    pub adopted: bool,
    /// 是否需要用户确认（手动/模糊建议/tentative）。
    pub needs_confirmation: bool,
    /// 未采用上一个高优先级来源的原因（UI/日志展示）。
    pub fallback_reason: Option<String>,
    /// 记录保存时间（缓存命中时）。
    pub saved_at: Option<String>,
    /// 采用的缓存记录（缓存命中时）。
    pub record: Option<CalibrationRecord>,
    /// 官方表命中证据（表命中/同厂商建议时）。
    pub table: Option<KnownOffsetTableEvidence>,
    /// 非致命告警。
    pub warnings: Vec<String>,
    /// 冲突说明（表/缓存冲突、AR/EAC 冲突等；非 `None` 表示本次不自动采用冲突值）。
    pub conflict: Option<String>,
}

impl KnownOffsetResolution {
    /// 是否已离线解析完成（表/缓存/用户覆盖；无需读盘/联网）。
    pub fn resolved_offline(&self) -> bool {
        self.adopted
            && matches!(
                self.source,
                KnownOffsetSource::UserOverride
                    | KnownOffsetSource::DriveOffsetsTable
                    | KnownOffsetSource::SavedCalibration
            )
    }

    /// 一行摘要（状态卡/日志）。
    pub fn summary_line(&self) -> String {
        let offset = format!("{:+}", self.offset);
        if self.adopted {
            format!(
                "读偏移 {offset}（{}，{}）",
                self.source.label(),
                if self.verified {
                    "已验证"
                } else {
                    "未验证"
                }
            )
        } else {
            format!(
                "读偏移未自动采用（当前 {}）：{}",
                self.source.label(),
                self.fallback_reason
                    .clone()
                    .unwrap_or_else(|| "无可用高置信来源".to_string())
            )
        }
    }
}

/// 按 R114 优先级解析读偏移（纯函数：不访问光驱、不联网、不写盘）。
///
/// 优先级（用户确定）：
/// 1. 用户显式固定覆盖；
/// 2. DriveOffsets **精确**匹配（最高自动置信度；命中不联网/不读盘）；
/// 3. 已落盘**已验证**校准缓存（同驱动 AR 已验证 / EAC 已交叉验证）；
/// 4. AR 云端自动校准（由调用方执行，本函数不触发）；
/// 5. EAC 911 参考盘校准（tentative 只展示、不自动采用）；
/// 6. 已保存的手动确认（采用且标记未验证）/ DriveOffsets 同厂商模糊建议（需确认）；
/// 7. 回退 0（未验证警告）。
///
/// 冲突规则：官方表与已验证缓存数值不一致 → **都不自动采用** + warning；
/// AR 与 EAC 已验证缓存互相冲突 → 两者都不采用（继续按更低优先级解析）。
pub fn resolve_known_offset(input: &KnownOffsetInput<'_>) -> KnownOffsetResolution {
    // 缓存视图（即使已命中表值也计算，用于冲突检测）。
    let cache = input
        .store
        .map(|store| cached_calibration_view(store, input.drive, input.identity))
        .unwrap_or_default();

    // 1) 用户显式固定覆盖：置顶，不自动改动。
    if let Some(offset) = input.override_value {
        let mut warnings = cache.warnings.clone();
        warnings.push(format!(
            "读偏移 {offset:+} 来自用户显式固定覆盖（优先级最高、置顶，不自动改动）：\
             不自动校准/不覆盖该值；该偏移未经官方表/AR 校准验证，\
             AR/CTDB 不匹配不能判定为“校验不通过”"
        ));
        return KnownOffsetResolution {
            offset,
            source: KnownOffsetSource::UserOverride,
            verified: false,
            adopted: true,
            needs_confirmation: false,
            fallback_reason: Some("用户显式固定覆盖（不自动改动）".to_string()),
            saved_at: None,
            record: None,
            table: None,
            warnings,
            conflict: cache.conflicts.first().cloned(),
        };
    }

    // 官方表精确匹配（规范化 model 完全一致；容错回退留到优先级 6）。
    let exact_table = input.table.and_then(|table| {
        let identity = input.identity?;
        table
            .match_drive(&identity.vendor, &identity.product)
            .filter(|matched| matched.exact)
    });
    // 模糊表匹配：非精确 match_drive 或同厂商候选。
    let fuzzy_table = input.table.and_then(|table| {
        let identity = input.identity?;
        table
            .match_drive(&identity.vendor, &identity.product)
            .filter(|matched| !matched.exact)
            .or_else(|| {
                table
                    .suggestions(&identity.vendor, &identity.product, 1)
                    .into_iter()
                    .next()
                    .map(|entry| MatchedOffset {
                        offset: entry.offset,
                        submissions: entry.submissions,
                        percent: entry.percent,
                        matched_name: entry.name.clone(),
                        exact: false,
                    })
            })
    });
    let table_evidence = |matched: &MatchedOffset, exact: bool| {
        input.table.map(|table| KnownOffsetTableEvidence {
            matched_name: matched.matched_name.clone(),
            submissions: matched.submissions,
            percent: matched.percent,
            exact,
            table_origin: table.origin(),
            table_records: table.len(),
            table_date: table.snapshot_date().map(str::to_string),
        })
    };
    let mut warnings = cache.warnings.clone();
    warnings.extend(cache.conflicts.clone());

    // 2) 官方表精确匹配；但若与已验证缓存冲突 → 两者都不自动采用。
    if let Some(matched) = exact_table.as_ref() {
        if let Some(cached) = cache.verified.as_ref() {
            if cached.offset != matched.offset {
                let conflict = format!(
                    "读偏移来源冲突：官方 DriveOffsets 表精确匹配 {:+}（{}，{} 次提交）与已保存的\
                     已验证校准 {:+}（{}）不一致——表与缓存都是高置信来源但数值冲突，本次\
                     **不自动采用任一值**；请核对光驱型号后重试/清除已保存校准，或用「重新校准」重新测量",
                    matched.offset,
                    matched.matched_name,
                    matched.submissions,
                    cached.offset,
                    cached.summary_line()
                );
                warnings.push(conflict.clone());
                // 表/缓存冲突后，若没有其他可信来源，回退 0（明确未验证）。
                return fallback_zero(
                    warnings,
                    Some(conflict.clone()),
                    Some(conflict),
                    cache.manual,
                    None,
                );
            }
        }
        let mut resolution = KnownOffsetResolution {
            offset: matched.offset,
            source: KnownOffsetSource::DriveOffsetsTable,
            verified: true,
            adopted: true,
            needs_confirmation: false,
            fallback_reason: None,
            saved_at: None,
            record: None,
            table: table_evidence(matched, true),
            warnings,
            conflict: None,
        };
        if cache.verified.is_some() {
            resolution.warnings.push(format!(
                "官方 DriveOffsets 表精确匹配 {:+} 与已保存的已验证校准一致：采用官方表值（优先级更高），\
                 无需重复校准",
                matched.offset
            ));
        }
        return resolution;
    }

    // 3) 已验证校准缓存（同一驱动；AR 已验证优先，EAC 需交叉验证通过）。
    if let Some(cached) = cache.verified.as_ref() {
        warnings.push(format!(
            "采用已保存的已验证校准：{}（保存于 {}）；已落盘，下次启动无需重复校准",
            cached.summary_line(),
            cached.calibrated_at
        ));
        // EAC 已验证但不确定是否有独立的表值；按缓存采用。
        return KnownOffsetResolution {
            offset: cached.offset,
            source: KnownOffsetSource::SavedCalibration,
            verified: true,
            adopted: true,
            needs_confirmation: false,
            fallback_reason: None,
            saved_at: Some(cached.calibrated_at.clone()),
            record: Some(cached.clone()),
            table: None,
            warnings,
            conflict: cache.conflicts.first().cloned(),
        };
    }

    // 5) EAC tentative：只展示，不自动采用。
    if let Some(tentative) = cache.tentative.as_ref() {
        let reason = format!(
            "已保存的 EAC 911 参考盘校准为 tentative（读偏移 {:+}，来源 {}，保存于 {}）：\
             未与 DriveOffsets/AR 校准交叉验证，**不自动采用**；请用「重新校准」获取验证结果，\
             或在抓轨页手动确认偏移",
            tentative.offset,
            tentative
                .reference_disc
                .as_deref()
                .unwrap_or("EAC 参考盘"),
            tentative.calibrated_at
        );
        warnings.push(reason.clone());
        return KnownOffsetResolution {
            offset: tentative.offset,
            source: KnownOffsetSource::EacReference,
            verified: false,
            adopted: false,
            needs_confirmation: true,
            fallback_reason: Some(reason),
            saved_at: Some(tentative.calibrated_at.clone()),
            record: Some(tentative.clone()),
            table: None,
            warnings,
            conflict: cache.conflicts.first().cloned(),
        };
    }

    // 6) 已保存的手动确认已获得用户授权，沿用该偏移并标记未验证。
    if let Some(manual) = cache.manual {
        warnings.push(format!(
            "采用已保存的手动确认偏移 {:+}（未验证）。AR/CTDB 不匹配时校验结论不确定",
            manual.offset
        ));
        return KnownOffsetResolution {
            offset: manual.offset,
            source: KnownOffsetSource::ManualConfirmation,
            verified: false,
            adopted: true,
            needs_confirmation: false,
            fallback_reason: None,
            saved_at: Some(manual.calibrated_at.clone()),
            record: Some(manual),
            table: None,
            warnings,
            conflict: cache.conflicts.first().cloned(),
        };
    }
    if let Some(matched) = fuzzy_table.as_ref() {
        let reason = format!(
            "官方 DriveOffsets 表未精确收录该光驱，仅有同厂商/容错候选建议 {:+}（{}，{} 次提交，\
             未验证）：需用户核对型号后确认；未确认前不自动采用",
            matched.offset, matched.matched_name, matched.submissions
        );
        warnings.push(reason.clone());
        return KnownOffsetResolution {
            offset: matched.offset,
            source: KnownOffsetSource::ManualSuggestion,
            verified: false,
            adopted: false,
            needs_confirmation: true,
            fallback_reason: Some(reason),
            saved_at: None,
            record: None,
            table: table_evidence(matched, false),
            warnings,
            conflict: cache.conflicts.first().cloned(),
        };
    }

    // 7) 回退 0（未验证警告；原因明确）。
    let reason = match (input.table, input.identity) {
        (Some(_), Some(identity)) => format!(
            "光驱型号 {} 未收录于官方 DriveOffsets 表：读偏移回退 0（未验证，AR 可能不匹配）；\
             可用「自动校准」插入任意 AccurateRip 收录商业 CD（云端校准）或 911 表内盘（离线），\
             也可在抓轨页手动覆盖",
            identity.model()
        ),
        _ => "缺少光驱身份或官方 DriveOffsets.bin：读偏移回退 0（未验证，AR 可能不匹配）；\
              可用「自动校准」插入商业 CD 校准，或在抓轨页手动覆盖"
            .to_string(),
    };
    warnings.push(reason.clone());
    warnings.push(OFFSET_UNVERIFIED_NOTE.to_string());
    let _ = fuzzy_table; // 上面已消费；保留变量语义（无模糊候选时才回退 0）。
    KnownOffsetResolution {
        offset: 0,
        source: KnownOffsetSource::DefaultZero,
        verified: false,
        adopted: false,
        needs_confirmation: false,
        fallback_reason: Some(reason),
        saved_at: None,
        record: None,
        table: None,
        warnings,
        conflict: cache.conflicts.first().cloned(),
    }
}

/// 冲突/无高置信来源时的回退 0（保留手动记录供 UI 展示，但不采用）。
fn fallback_zero(
    mut warnings: Vec<String>,
    fallback_reason: Option<String>,
    conflict: Option<String>,
    manual: Option<CalibrationRecord>,
    saved_at: Option<String>,
) -> KnownOffsetResolution {
    let reason = fallback_reason.unwrap_or_else(|| {
        "没有可自动采用的读偏移来源：回退 0（未验证，AR 可能不匹配）".to_string()
    });
    warnings.push(reason.clone());
    warnings.push(OFFSET_UNVERIFIED_NOTE.to_string());
    KnownOffsetResolution {
        offset: 0,
        source: KnownOffsetSource::DefaultZero,
        verified: false,
        adopted: false,
        needs_confirmation: manual.is_some(),
        fallback_reason: Some(reason),
        saved_at,
        record: manual,
        table: None,
        warnings,
        conflict,
    }
}

/* ─── 命令层辅助：应用结论 / 摘要 ───────────────────────────────────────── */

/* ─── 平台感知盘符/槽位 ─────────────────────────────────────────────────── */

#[cfg(test)]
mod drive_slot_tests {
    use super::*;

    #[test]
    fn calibration_drive_letters_are_platform_aware() {
        #[cfg(target_os = "linux")]
        {
            assert_eq!(normalize_drive_slot('a'), 'a');
            assert_eq!(normalize_drive_slot('0'), '0');
            assert_eq!(normalize_drive_slot('A'), 'A');
            assert!(is_valid_drive_letter_text("a"));
            assert!(is_valid_drive_letter_text("0"));
            assert!(is_valid_drive_letter_text("A"));
            assert!(!is_valid_drive_letter_text("!"));
            assert!(!is_valid_drive_letter_text("ab"));
            let record = CalibrationRecord::manual('a', None, 6, "now");
            assert_eq!(record.drive_letter, "a");
            assert_eq!(record.drive_key, "drive:a");
            assert!(record.validate().is_ok());
            assert!(record.matches_drive('a', None));
            assert!(!record.matches_drive('b', None));
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(normalize_drive_slot('e'), 'E');
            assert!(is_valid_drive_letter_text("E"));
            assert!(!is_valid_drive_letter_text("0"));
            assert!(!is_valid_drive_letter_text("!"));
            let record = CalibrationRecord::manual('e', None, 6, "now");
            assert_eq!(record.drive_letter, "E");
            assert_eq!(record.drive_key, "drive:E");
            assert!(record.validate().is_ok());
            assert!(record.matches_drive('e', None));
        }
    }
}

/// 校验「用户要应用的偏移」确实来自本次校准报告（防伪造/手抖）。
pub fn suggestion_for_offset<'a>(
    report: &'a CalibrationReport,
    offset: i32,
) -> Option<&'a OffsetSuggestion> {
    match &report.outcome {
        CalibrationOutcome::Unique(suggestion) if suggestion.offset == offset => Some(suggestion),
        CalibrationOutcome::Multiple(candidates) => candidates
            .iter()
            .find(|candidate| candidate.offset == offset),
        _ => None,
    }
}

/// Wave B（C5 / AccurateRip 空条目）回归：逐轨降级诊断 + 空 CRC/confidence 防护。
#[cfg(test)]
mod wave_b_tests {
    use super::*;
    use crate::cd::backend::{CapturedDisc, CapturedTrack};
    use crate::cd::online::accuraterip::{ArDatabase, ArRecord, ArTrackChecksums};
    use crate::cd::toc::Toc;

    fn ar_database(tracks: Vec<ArTrackChecksums>) -> ArDatabase {
        ArDatabase {
            records: vec![ArRecord {
                track_count: tracks.len() as u8,
                id1: 0x0010_e284,
                id2: 0x0092_28a3,
                cddb: 0x9809_ff0b,
                tracks,
            }],
        }
    }

    fn captured_track(number: u8, pcm: Vec<u8>) -> CapturedDisc {
        CapturedDisc {
            tracks: vec![CapturedTrack {
                number,
                pcm_le_bytes: pcm,
                errors: Vec::new(),
                read_verification: None,
            }],
            htoa_pcm: None,
            pre_emphasis_tracks: Vec::new(),
            stall_recovery: None,
        }
    }

    fn empty_suggestion() -> OffsetSuggestion {
        OffsetSuggestion {
            offset: 0,
            confidence: 0,
            tracks_confirmed: 1,
            tracks_total: 1,
            ar_full_track_verified: false,
            hits: Vec::new(),
            verified_records: Vec::new(),
            warnings: Vec::new(),
            method: CalibrationMethod::AccurateRip,
            eac_fingerprint_matches: None,
        }
    }

    /// 非 `TrackTooShort` 的逐轨扫描错误必须写进诊断（旧实现静默 continue）。
    #[test]
    fn scan_candidate_offsets_records_non_track_too_short_diagnostics() {
        let database = ar_database(vec![ArTrackChecksums {
            confidence: 3,
            crc: 0x1111_2222,
            frame450_crc: 0x3333_4444,
        }]);
        let track = CalibrationTrack {
            number: 1,
            audio_ordinal: 0,
            frames: 1000,
        };
        // 未 4 字节对齐 → `OffsetSearchError::UnalignedPcm`（非 TrackTooShort）。
        let unaligned = vec![0u8; 403];
        let outcome = scan_candidate_offsets(
            &[(track, unaligned.as_slice())],
            &database,
            5,
            None,
            &WallClock::new(),
            0,
            60_000,
            &|| false,
            |_, _, _| {},
        );
        match outcome {
            ScanOutcome::Done {
                diagnostics,
                candidates,
                ..
            } => {
                assert!(candidates.is_empty());
                assert_eq!(diagnostics.len(), 1);
                assert!(diagnostics[0].contains("轨道 1"), "{diagnostics:?}");
                assert!(diagnostics[0].contains("扫描失败"), "{diagnostics:?}");
            }
            other => panic!("应 Done，实际 {other:?}"),
        }

        // TrackTooShort 是预期内的“轨太短”，保持静默（不刷 warning）。
        let short_track = CalibrationTrack {
            number: 2,
            audio_ordinal: 0,
            frames: 100,
        };
        let aligned_short = vec![0u8; 400];
        let outcome = scan_candidate_offsets(
            &[(short_track, aligned_short.as_slice())],
            &database,
            5,
            None,
            &WallClock::new(),
            0,
            60_000,
            &|| false,
            |_, _, _| {},
        );
        match outcome {
            ScanOutcome::Done { diagnostics, .. } => assert!(
                diagnostics.is_empty(),
                "TrackTooShort 不应产生诊断：{diagnostics:?}"
            ),
            other => panic!("应 Done，实际 {other:?}"),
        }
    }

    /// `.bin` 的空条目（crc == 0 / confidence == 0）不得被整轨复核当成命中。
    #[test]
    fn full_track_verification_skips_empty_crc_and_zero_confidence_entries() {
        // 空 PCM → 本地 v1 == v2 == 0；crc == 0 的空条目绝不能被判为命中。
        let toc = Toc::from_starts(&[0, 1_000, 2_000], 3_000).expect("合法 TOC");
        let usable = [(
            CalibrationTrack {
                number: 1,
                audio_ordinal: 0,
                frames: 0,
            },
            &[][..],
        )];
        let captured = captured_track(1, Vec::new());
        let database = ar_database(vec![ArTrackChecksums {
            confidence: 5,
            crc: 0,
            frame450_crc: 0x1234_5678,
        }]);
        let mut suggestion = empty_suggestion();
        apply_full_track_verification(&mut suggestion, &usable, &captured, &database, &toc);
        assert!(
            !suggestion.ar_full_track_verified,
            "crc == 0 的空 AR 条目不得判为整轨复核通过"
        );
        assert!(
            suggestion
                .warnings
                .iter()
                .any(|warning| warning.contains("全轨 CRC 未命中")),
            "{:?}",
            suggestion.warnings
        );

        // confidence == 0 的条目同样没有判别力（中间轨 v1 == 5）。
        let middle_pcm = [5u8, 0, 0, 0];
        let usable = [(
            CalibrationTrack {
                number: 2,
                audio_ordinal: 1,
                frames: 1,
            },
            &middle_pcm[..],
        )];
        let captured = captured_track(2, middle_pcm.to_vec());
        let database = ar_database(vec![
            ArTrackChecksums {
                confidence: 9,
                crc: 1,
                frame450_crc: 1,
            },
            ArTrackChecksums {
                confidence: 0,
                crc: 5,
                frame450_crc: 2,
            },
        ]);
        let mut suggestion = empty_suggestion();
        apply_full_track_verification(&mut suggestion, &usable, &captured, &database, &toc);
        assert!(
            !suggestion.ar_full_track_verified,
            "confidence == 0 的 AR 条目不得判为整轨复核通过"
        );

        // 对照组：同样的 crc 但 confidence = 1 → 复核通过。
        let database = ar_database(vec![
            ArTrackChecksums {
                confidence: 9,
                crc: 1,
                frame450_crc: 1,
            },
            ArTrackChecksums {
                confidence: 1,
                crc: 5,
                frame450_crc: 2,
            },
        ]);
        let mut suggestion = empty_suggestion();
        apply_full_track_verification(&mut suggestion, &usable, &captured, &database, &toc);
        assert!(suggestion.ar_full_track_verified);
        assert_eq!(suggestion.confidence, 1);
    }

    /// 设备参数必须平台感知：Windows 盘符 `F:`，Linux 槽位 `/dev/srN`。
    #[test]
    fn device_arg_formats_windows_letters_and_linux_slots() {
        assert_eq!(device_arg('F'), "F:");
        assert_eq!(device_arg('0'), "/dev/sr0");
        assert_eq!(device_arg('9'), "/dev/sr9");
        // 小写字母是平台相关的：Linux 为 /dev/sr10..35 槽位，Windows 为大写化盘符。
        #[cfg(target_os = "linux")]
        {
            assert_eq!(device_arg('a'), "/dev/sr10");
            assert_eq!(device_arg('e'), "/dev/sr14");
            assert_eq!(device_arg('z'), "/dev/sr35");
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(device_arg('a'), "A:");
            assert_eq!(device_arg('e'), "E:");
            assert_eq!(device_arg('z'), "Z:");
        }
    }
}
