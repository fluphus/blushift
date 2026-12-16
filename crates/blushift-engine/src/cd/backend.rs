//! 抓轨后端抽象（`RippingBackend`）。
//!
//! ## 分期
//!
//! - **一期（MVP）**：`CyanripBackend`（实现见 [`crate::cd::cyanrip`]）—— 把
//!   cyanrip.exe 当外部进程调用（许可上作为独立可执行文件、不链接、不随包静默
//!   捆绑），Rust 侧负责 TOC/偏移/AR 校验/CUE/log/UI。cyanrip 的 stdout 进度
//!   解析见 [`crate::cd::cyanrip_parse`]、WAV 产物回读见
//!   [`crate::cd::cyanrip_output`]；命令构造/取消/退出码映射/进度换算在
//!   `cyanrip` 模块内。
//! - **二期（可选）**：自研 paranoid 读取（SPTI READ CD + 缓存失效 + 重读比对）
//!   或绑定 libcdio-paranoia；实现同一 trait 即可切换。
//!
//! ## 关键语义（实现方必须遵守）
//!
//! 1. **单次读盘**：[`RippingBackend::read_disc`] 一次返回全部音频
//!    PCM；整轨/分轨/CUE/封面全部从这份内存（或临时缓存）派生，禁止二次读盘。
//! 2. **HTOA**：若 [``ReadSettings::capture_htoa``] 为真，Track 01 INDEX 00 区间
//!    PCM 通过 [`CapturedDisc::htoa_pcm`] 返回；它**不**属于任何 TOC 轨道，不参与
//!    AR 校验。注意它是**候选区间原始 PCM（可能全静音）**，真实 HTOA 必须由
//!    [`crate::cd::cue::classify_htoa`] 判定；分轨时真实 HTOA 才单独写
//!    `00 - HTOA.flac`。
//! 3. **进度/取消**：`progress` 回调只做展示（不得阻塞）；`is_cancelled` 每读一个
//!   块至少检查一次，取消时返回 [`BackendErrorKind::Cancelled`]，已读部分丢弃。
//! 4. **错误不 panic**：设备忙/无盘/读取错误/取消都映射成 [`BackendError`]，
//!   由编排层决定重试/降级/换驱。

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::time::Duration;

use crate::cd::toc::Toc;

/// R134：默认「读盘停滞」判定阈值（无帧/百分比增长的连续秒数）。
///
/// 正常读盘即使遇到坏道，`-r` 重试也会在秒级内产生一次进度行；连续 120s 无任何
/// 进度增长、进程仍存活，基本只可能是 libcdio-paranoia/驱动在盘尾/坏扇区忙等
/// （R134 真机：`-O` lead-out overread 时 cyanrip 100% CPU 忙循环、无 I/O 等待）。
/// 该值可通过环境变量 `BLUSHIFT_CD_STALL_TIMEOUT_SECS` 覆盖（0 = 关闭检测）。
pub const CD_READ_STALL_DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// R134：单次读盘尝试的硬上限（防止“有进度但极慢/反复重读”的无界等待）。
///
/// 默认 6 小时：80 分钟 CD 即使在 0.4× 实时下也远小于该上限；仅作为终止兜底，
/// 不用作性能判断；可通过 `BLUSHIFT_CD_READ_TOTAL_TIMEOUT_SECS` 覆盖（0 = 关闭）。
pub const CD_READ_TOTAL_DEFAULT_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

/// R134：读盘停滞检测与有界恢复策略（cyanrip 后端读取；其它后端可忽略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadStallPolicy {
    /// 连续多久没有任何读盘进度增长就判定停滞；`None` = 关闭检测。
    pub stall_timeout: Option<Duration>,
    /// 单次读盘尝试的总时长上限；`None` = 不设上限。
    pub total_timeout: Option<Duration>,
    /// 停滞时是否允许「关闭 lead-out overread（`-O`）」后重试一次。
    ///
    /// 这是 R134 的首选恢复策略：cyanrip README 明确 `-O` 在驱动不支持
    /// lead-out overread 时可能 freeze；关闭后末轨末尾 |offset| samples 以静音补齐
    /// （EAC 默认行为），AR/CTDB 整盘口径不受影响，但**必须**向用户告警。
    ///
    /// R226：读盘默认不再传 `-O`（[`CD_OVERREAD_DEFAULT`]），因此恢复轮只在
    /// 用户/诊断显式开启 overread（[`CD_OVERREAD_ENV`]）时才可能出现。
    pub retry_without_overread: bool,
    /// 停滞恢复重试次数上限（0 = 只读一次，不恢复）。
    pub max_recovery_attempts: u8,
}

impl ReadStallPolicy {
    /// 关闭停滞检测与恢复（单测/调用方显式要求无看门狗时使用）。
    pub const fn disabled() -> Self {
        Self {
            stall_timeout: None,
            total_timeout: None,
            retry_without_overread: false,
            max_recovery_attempts: 0,
        }
    }
}

impl Default for ReadStallPolicy {
    fn default() -> Self {
        Self {
            stall_timeout: Some(CD_READ_STALL_DEFAULT_TIMEOUT),
            total_timeout: Some(CD_READ_TOTAL_DEFAULT_TIMEOUT),
            retry_without_overread: true,
            max_recovery_attempts: 1,
        }
    }
}

/// R134：一次读盘停滞的检测结果（随错误/恢复结果上报，供 UI 与日志如实展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadStall {
    /// 停滞时最后报告的轨道号（`None` = 尚未收到任何进度）。
    pub track_number: Option<u8>,
    /// 停滞时最后报告的已读帧数。
    pub frames_read: u64,
    /// 停滞时最后报告的该轨总帧数。
    pub frames_total: u64,
    /// 无进度增长的连续秒数（四舍五入；至少 1）。
    pub stall_seconds: u64,
    /// 本次进程运行总时长（毫秒）。
    pub elapsed_ms: u64,
    /// `true` = 触发的是总时长上限（`ReadStallPolicy::total_timeout`），
    /// `false` = 触发的是无进度阈值。
    pub total_timeout: bool,
    /// kill 后是否在时限内确认进程已退出并回收（`false` = 可能残留，需 preflight）。
    pub kill_confirmed: bool,
}

impl ReadStall {
    /// 一行可展示/可复制的停滞描述（诊断用；不伪装成读盘成功）。
    pub fn summary(&self) -> String {
        let position = match self.track_number {
            Some(track) => format!(
                "轨道 {track}（{}/{} 帧）",
                self.frames_read, self.frames_total
            ),
            None => "尚未收到任何读盘进度".to_string(),
        };
        if self.total_timeout {
            format!(
                "读盘总时长超过上限：已运行 {}s，最后进度 {position}",
                self.elapsed_ms / 1000
            )
        } else {
            format!(
                "读盘停滞：连续 {}s 无进度增长，最后进度 {position}",
                self.stall_seconds
            )
        }
    }
}

/// R134：停滞恢复时使用的替代读参数（终态/事件 DTO 的稳定字符串来源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStallFallback {
    /// 关闭 cyanrip `-O`（lead-out overread）：末轨末尾 |offset| samples 以静音补齐。
    OverreadDisabled,
}

impl ReadStallFallback {
    /// 协议稳定字符串（事件/结果 DTO 用，camelCase）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OverreadDisabled => "overreadDisabled",
        }
    }

    /// 中文说明（UI/日志可直接展示；必须说明「末轨末尾可能为静音」的取舍）。
    pub fn description(self, read_offset: i32) -> String {
        match self {
            Self::OverreadDisabled => format!(
                "已关闭 cyanrip -O（lead-out overread）重试成功；末轨尾部最多 |offset| \
                 samples（当前 offset={read_offset}，约 {:.1} ms）可能为静音（EAC 默认补静音行为）",
                (read_offset.unsigned_abs() as f64) * 1000.0 / 44100.0
            ),
        }
    }
}

/// R134：停滞恢复成功的证据（挂在 [`CapturedDisc`] 上，编排层据此写 warning/log）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadStallRecovery {
    /// 触发的停滞记录（按发生顺序；通常 1 条）。
    pub stalls: Vec<ReadStall>,
    /// 恢复时采用的替代参数。
    pub fallback: ReadStallFallback,
    /// 本次读盘一共启动了几个 cyanrip 进程（≥2 = 发生过恢复重试）。
    pub attempts: u8,
}

impl ReadStallRecovery {
    /// 一行恢复说明（warning/log/DTO 共用）。
    pub fn warning(&self, read_offset: i32) -> String {
        let stall = self
            .stalls
            .first()
            .map(ReadStall::summary)
            .unwrap_or_else(|| "读盘停滞".to_string());
        format!(
            "[CD_READ_STALL_FALLBACK] {stall}；已自动以「{}」重试并成功（第 {} 次读盘）。\
             {}。最终结果不是静默成功：如末轨末尾静音不可接受，请检查光驱是否支持 \
             lead-out overread 或改用支持 overread 的驱动/工具。",
            self.fallback.as_str(),
            self.attempts,
            self.fallback.description(read_offset)
        )
    }
}

/// R226：显式开启 cyanrip `-O`（lead-in/lead-out overread）的环境变量。
///
/// 默认**关闭**：真机 ASUS SDRW-08U7M-U USB 读末轨 lead-out 时（尤其配合 `-Z`
/// 多遍重读）会进入 libcdio-paranoia/驱动忙等（100% CPU、无 I/O、无进度行），
/// cyanrip README 对 `-O` 明确写 “may freeze if unsupported by drive”。关闭后
/// 末轨末尾最多 |offset| samples 以静音补齐（EAC 默认行为；AR v1/v2 与 CTDBID
/// 不受影响）。支持 overread 的驱动需要逐位 overread 时可设
/// `BLUSHIFT_CD_OVERREAD=1` 显式开启（停滞看门狗/关 -O 兜底仍在）。
pub const CD_OVERREAD_ENV: &str = "BLUSHIFT_CD_OVERREAD";
/// R226：读盘默认是否 overread lead-in/lead-out（`false`）。
pub const CD_OVERREAD_DEFAULT: bool = false;

/// R226：解析 overread 开关取值（`1/true/on/yes` = 开；其它值 = 关；
/// `None`（未设置）= 默认关）；大小写/首尾空白容错。
pub fn parse_overread_leadinout(value: Option<&str>) -> bool {
    match value {
        Some(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        None => CD_OVERREAD_DEFAULT,
    }
}

/// R226：从环境变量解析读盘 overread 开关（默认关；见 [`CD_OVERREAD_ENV`]）。
pub fn overread_leadinout_from_env() -> bool {
    parse_overread_leadinout(std::env::var(CD_OVERREAD_ENV).ok().as_deref())
}

/// 一次读取的参数（由 TOC 探测 + Drive Offsets 匹配 + 用户设置合成）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadSettings {
    /// 读偏移校正（samples，来自 DriveOffsets 匹配或用户覆盖）。
    pub read_offset: i32,
    /// paranoid 级别（cyanrip `-P 0..3`；0 = 关闭）。
    pub paranoia_level: u8,
    /// paranoia 的「连续无进展验证轮次」上限（cyanrip `-r`，默认 10，可调 5..=50）。
    ///
    /// **语义修正（R96）**：这不是 SCSI 单命令重试次数——libcdio-paranoia 在读取连续
    /// 无进展时按该上限做验证重试，且检查发生在 `retry_count % 5 == 0`，因此实际粒度
    /// 是 5 的倍数（`-r 10` 在 5、10 检查；`-r 3` 只在 5 检查）。cyanrip 同时用它限制
    /// `-Z` 重复抓轨的总轮数。
    pub max_retries: u32,
    /// cyanrip `-Z N`：整轨重复抓取，当前轮 CRC 匹配 N 个先前轮时接受该轮
    /// （`2..=5`；0/1 = 不传该选项 = 关闭）。坏道/不稳定读取时的「轮内重复校验」。
    ///
    /// R225：产品层接受 `0`（显式禁用 `-Z`、单遍读取，适配无法多读的 USB 光驱）
    /// 或 `2..=5`；`1` 非法。本结构只负责传参（`<2` 不传 `-Z`）。
    pub repeat_rips: u8,
    /// cyanrip `-S`：读速度覆盖（None = 驱动默认/最大；重抓轮用于降速提高读稳定性）。
    pub read_speed: Option<u16>,
    /// 是否允许/使用 C2 指针。
    pub c2_pointers: bool,
    /// 是否 overread lead-in / lead-out（cyanrip `-O`；超出盘首尾时读静音或补零）。
    ///
    /// R226：生产默认 **关闭**（[`CD_OVERREAD_DEFAULT`]）——不支持 overread 的
    /// 驱动（ASUS USB 等）在末轨盘尾会忙等卡死（cyanrip README 明确可能 freeze）；
    /// 关闭后仅末轨末尾 |offset| samples 以静音补齐（EAC 默认行为，AR v1/v2 /
    /// CTDBID 不受影响）。诊断/明确支持的驱动可用 [`CD_OVERREAD_ENV`] 显式开启。
    pub overread_leadin_leadout: bool,
    /// 缺样本是否补静音（EAC 默认）。
    pub fill_missing_with_silence: bool,
    /// 是否抓取 Track 01 INDEX 00 候选区间 PCM（`>150` 帧的候选，供
    /// [`crate::cd::cue::classify_htoa`] 判定"真实 HTOA / 静音 pregap / 无法核对"）。
    ///
    /// 注意：这不是「已知存在真实 HTOA」——真实 HTOA 由 classify_htoa 用该 PCM
    /// 的非静音性判定，本字段只决定**是否把候选区间读出来**。
    pub capture_htoa: bool,
    /// R134：读盘停滞检测/有界恢复策略（默认开：120s 无进度 → 关 `-O` 重试一次）。
    pub read_stall: ReadStallPolicy,
}

impl Default for ReadSettings {
    fn default() -> Self {
        Self {
            read_offset: 0,
            paranoia_level: 3,
            max_retries: 10,
            repeat_rips: 2,
            read_speed: None,
            c2_pointers: false,
            // R226：默认不 overread（见 `CD_OVERREAD_DEFAULT`）；生产读取设置在
            // `pipeline::read_settings` 里按环境变量显式开启。
            overread_leadin_leadout: CD_OVERREAD_DEFAULT,
            fill_missing_with_silence: true,
            capture_htoa: true,
            read_stall: ReadStallPolicy::default(),
        }
    }
}

/// 进度快照（回调入参）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RipProgress {
    /// 当前轨道号（TOC 轨道号）。
    pub track_number: u8,
    /// 已读帧数（该轨内）。
    pub frames_read: u64,
    /// 该轨总帧数。
    pub frames_total: u64,
    /// 已出现的未修正错误数（累计）。
    pub errors: u32,
    /// R134：本事件是「读盘停滞」通知（`Some(停滞秒数)`）而非正常进度。
    pub stall_seconds: Option<u64>,
    /// R134：已决定/已执行的恢复策略（正常进度为 `None`）。
    pub fallback: Option<ReadStallFallback>,
}

impl RipProgress {
    /// 当前轨完成百分比（0..=100，按帧数钳制）。
    pub fn percent(&self) -> f64 {
        if self.frames_total == 0 {
            return 0.0;
        }
        (self.frames_read.min(self.frames_total) as f64) * 100.0 / self.frames_total as f64
    }

    /// R134：标记一次读盘停滞通知。
    pub fn with_stall(mut self, stall_seconds: u64) -> Self {
        self.stall_seconds = Some(stall_seconds);
        self
    }

    /// R134：标记恢复策略（用于「即将以关闭 overread 重试」事件）。
    pub fn with_fallback(mut self, fallback: ReadStallFallback) -> Self {
        self.fallback = Some(fallback);
        self
    }
}

/// 一次不可恢复的读取错误记录（paranoia 未能修正的扇区）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackReadError {
    /// 轨道号。
    pub track_number: u8,
    /// 出错的绝对 LBA（扇区）。
    pub sector_lba: u32,
    /// 错误描述（如 `read error / uncorrectable`）。
    pub message: String,
}

/// cyanrip `-Z` 整轨重复抓取（test&copy 语义的多读 CRC 一致性）观测结果。
///
/// 本产品只取**行为/格式事实**，不复制上游代码（仓库 GPL-3.0-or-later；上游
/// cyanrip 为 LGPL-2.1+ 且以独立子进程调用，whipper 为 GPL-3.0+ 仅作行为参考）：
///
/// - cyanrip `src/cyanrip_main.c:1163-1211`（v0.9.3.1 同一语义）：`-Z N` 下每轮
///   完整重读该轨，当前轮的 CRC 与先前任意 N 轮匹配时接受该轮；stdout 打印
///   `Repeating ripping (<x> out of <N> matches for current checksum <CRC>)` /
///   `Done; (<x> out of <N> matches for current checksum <CRC>)` /
///   `Done; (no matches found, but hit repeat limit of <r>)`；
/// - whipper `whipper/program/cdparanoia.py:180-196,344-391`：test&copy 双读 CRC
///   一致性与 `track quality = min(2·frames/reads, 1)`（最少读取量 / 实际读取量）；
/// - EAC/CUETools log 的 `Test CRC` / `Copy CRC` / `Track quality` 字段事实
///   （whipper `whipper/result/logger.py:193-259`、CUETools
///   `CUETools.Processor/CUESheetLogWriter.cs:88-99`）。
///
/// 这是**读盘一致性**证据（同一份 PCM 多次独立读取的 EAC CRC32 相同），
/// **不是**数据库校验：最终结论仍以 AccurateRip/CTDB 为准（R96 §4.2 注意）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepeatReadVerification {
    /// cyanrip `-Z N` 要求与接受轮匹配的先前轮数 N（0 = 后端未提供）。
    pub required_matches: u8,
    /// 实际完整读取轮数（每条 `Repeating`/`Done` 行各对应一轮完整读轨）。
    pub passes: u8,
    /// 各轮 EAC CRC32（按出现顺序，包含有 CRC 的接受轮）。超出
    /// [`RepeatReadVerification::MAX_CRCS`] 时保留最早的若干条。
    pub crcs: Vec<u32>,
    /// 接受轮（`Done;`）报告的 EAC CRC32；达到重复上限仍未匹配时为 `None`。
    pub output_crc: Option<u32>,
    /// 是否达到 `-r` 重复上限仍未拿到一致 CRC（读盘不稳定/可能坏道）。
    pub limit_reached: bool,
}

impl RepeatReadVerification {
    /// 保留产品支持的所有 `-r` 轮次，同时让轮数饱和时无法通过证据完整性检查。
    pub const MAX_CRCS: usize = u8::MAX as usize - 1;

    /// 接受轮必须是最后一轮，且有足够的先前轮次支持同一 CRC。
    pub fn consistent(&self) -> bool {
        let Some((&accepted_crc, prior_crcs)) = self.crcs.split_last() else {
            return false;
        };
        !self.limit_reached
            && self.required_matches > 0
            && self.crcs.len() == usize::from(self.passes)
            && self.output_crc == Some(accepted_crc)
            && prior_crcs
                .iter()
                .filter(|&&crc| crc == accepted_crc)
                .count()
                >= usize::from(self.required_matches)
    }

    /// 最少完整读取轮数：`-Z N` 要求 N 个先前匹配轮，加接受轮共 N+1（至少 2）。
    pub fn minimum_passes(&self) -> u8 {
        self.required_matches.saturating_add(1).max(2)
    }

    /// EAC 风格 `Track quality` 百分比（0.0..=100.0）。
    ///
    /// 公式取 whipper `min(2·frames / reads, 1)` 的**结构**（最少读取量 / 实际
    /// 读取量），把「每扇区最少读 2 次（test+copy）」替换成本后端的「`-Z N` 至少
    /// 完整读 N+1 轮」：`100 × min((N+1) / passes, 1)`。
    ///
    /// 干净盘（每轨恰好 N+1 轮）→ 100.0%；需要额外整轨重读的轨（CRC 曾不一致）
    /// 或达到重复上限才放弃的轨 → 按比例降低（不会伪造 100%）。没有任何完整
    /// 读取轮次（`passes == 0`）时没有质量证据 → 0.0（不是 100%），并做
    /// `is_finite`/`clamp(0.0, 100.0)` 兜底。
    pub fn track_quality_percent(&self) -> f64 {
        if self.passes == 0 {
            return 0.0;
        }
        let quality = f64::from(self.minimum_passes()) / f64::from(self.passes) * 100.0;
        if quality.is_finite() {
            quality.clamp(0.0, 100.0)
        } else {
            0.0
        }
    }

    /// 各轮 CRC 去重后的列表（日志诊断用；保持出现顺序）。
    pub fn distinct_crcs(&self) -> Vec<u32> {
        let mut distinct = Vec::new();
        for crc in &self.crcs {
            if !distinct.contains(crc) {
                distinct.push(*crc);
            }
        }
        distinct
    }

    /// 是否达到重复上限，或已观察到多轮读取但未能验证接受轮。
    pub fn crc_mismatch(&self) -> bool {
        self.limit_reached || (self.passes >= 2 && !self.consistent())
    }
}

/// 抓取得到的单轨 PCM。
#[derive(Debug, Clone, Default)]
pub struct CapturedTrack {
    /// TOC 轨道号。
    pub number: u8,
    /// 16-bit stereo 44.1 kHz little-endian PCM（长度 = 帧数 × 2352）。
    pub pcm_le_bytes: Vec<u8>,
    /// 本轨未修正错误（**错误只存在轨道上**：`CapturedDisc::total_errors()` 从
    /// 这里聚合，不再有冗余的 disc 级 `read_errors` 双写）。
    pub errors: Vec<TrackReadError>,
    /// 读盘阶段的重复读取 CRC 一致性观测（cyanrip `-Z`；后端无该能力时 `None`）。
    ///
    /// R103：用于 log 的 `Test CRC` / `Track quality` 与「双读 CRC 一致性」警告；
    /// **不改变** R95 的有界整盘重抓语义（这里只记录单轮内的多读一致性）。
    pub read_verification: Option<RepeatReadVerification>,
}

/// 一次抓取的完整结果（**单次读盘**的产物）。
///
/// 故意**不实现 `Clone`**：真实抓轨会持有数百 MB PCM（甚至未来的临时文件句柄），
/// 拷贝语义会悄悄复制 ~700 MB 内存。需要共享用 `&CapturedDisc`/`Arc`；未来的
/// 「临时文件形态」可把 `tracks[].pcm_le_bytes` 换成 `TempFilePcm` 而不改变
/// 上层契约。
#[derive(Debug, Default)]
pub struct CapturedDisc {
    /// 音频轨 PCM（按 TOC 顺序，数据轨不包含）。
    pub tracks: Vec<CapturedTrack>,
    /// Track 01 INDEX 00 **候选区间**的原始 PCM（`capture_htoa` 为真且 TOC 有
    /// `>150` 帧候选时才可能为 `Some`；字节数 = 候选帧数 × 2352）。
    ///
    /// 注意：这是原始候选 PCM，**可能全静音**；`htoa_pcm.is_some()` **不等价于**
    /// 「存在真实 HTOA」——真实性必须由 [`crate::cd::cue::classify_htoa`] 用
    /// 非静音性判定（TOC `>150` 帧 + PCM 非静音才认定为真实 HTOA），
    /// 分轨/AR/log 一律以 `classify_htoa` 的结果为准。
    pub htoa_pcm: Option<Vec<u8>>,
    /// 检测到 pre-emphasis 的轨道号（CUE `FLAGS PRE` / 去加重用）。
    pub pre_emphasis_tracks: Vec<u8>,
    /// R134：读盘停滞恢复证据（正常一次通过为 `None`）。
    ///
    /// `Some` 表示本次成功产物来自「停滞 → 终止旧进程 → 关闭 `-O` 重试成功」的
    /// 有界恢复；编排层**必须**把它转成用户可见 warning，并写入 log/结果 DTO。
    pub stall_recovery: Option<ReadStallRecovery>,
}

impl CapturedDisc {
    /// 总未修正错误数（由 [`CapturedTrack::errors`] 聚合，不重复存储）。
    pub fn total_errors(&self) -> usize {
        self.tracks
            .iter()
            .fold(0usize, |sum, track| sum.saturating_add(track.errors.len()))
    }

    /// 遍历所有轨道的未修正错误（UI 一次性展示用）。
    pub fn all_errors(&self) -> impl Iterator<Item = &TrackReadError> {
        self.tracks.iter().flat_map(|track| track.errors.iter())
    }

    /// 指定 TOC 轨道号的 PCM（数据轨/不存在返回 `None`）。
    pub fn track(&self, number: u8) -> Option<&CapturedTrack> {
        self.tracks.iter().find(|track| track.number == number)
    }
}

/// 后端错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendErrorKind {
    /// 后端未实现/该后端不支持此操作。
    NotSupported,
    /// 光驱被其它程序占用。
    DeviceBusy,
    /// 读盘错误（不可恢复）。
    ReadError,
    /// R134：读盘停滞（进程仍存活但长时间无进度增长，已被终止/恢复重试）。
    ///
    /// 与普通 `ReadError` 区分：这不是扇区读错，而是读进程/驱动在盘尾边界
    /// （典型 `-O` lead-out overread 不被驱动支持）忙等；有界恢复失败时必须
    /// 如实失败（`[CD_READ_STALL]`），不得伪装成读盘成功。
    ReadStall,
    /// 用户取消（已读数据丢弃）。
    Cancelled,
    /// 进程/文件 IO 错误。
    Io,
    /// 元数据/TOC 探测失败。
    Metadata,
    /// 其它内部错误。
    Internal,
}

/// Facts captured by the backend before clipping or translating its diagnostic text.
/// Exact sector numbers and estimates must never be merged.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReadFailure {
    pub reported_errors: u32,
    pub failed_lsns: Vec<u32>,
    pub estimated_lbas: BTreeMap<u8, Vec<u32>>,
    /// A media change, unavailable device or other terminal condition forbids a reread.
    pub retry_blocked: bool,
}

impl ReadFailure {
    pub fn estimated_positions(&self) -> Option<String> {
        let tracks: Vec<_> = self
            .estimated_lbas
            .iter()
            .filter(|(_, lbas)| !lbas.is_empty())
            .map(|(track, lbas)| {
                let list: Vec<_> = lbas.iter().map(u32::to_string).collect();
                format!("轨道 {track} ≈ LBA {}", list.join(","))
            })
            .collect();
        (!tracks.is_empty()).then(|| tracks.join("，"))
    }
}

/// 后端错误（包含分类 + 可展示消息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    /// 错误分类。
    pub kind: BackendErrorKind,
    /// 人类可读描述（可含 stderr 摘要）。
    pub message: String,
    pub read_failure: Option<Box<ReadFailure>>,
    /// R134：读盘停滞的结构化诊断（仅 `ReadStall` 类错误携带）。
    pub stall: Option<ReadStall>,
}

impl BackendError {
    /// 构造错误。
    pub fn new(kind: BackendErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            read_failure: None,
            stall: None,
        }
    }

    pub fn with_read_failure(mut self, failure: ReadFailure) -> Self {
        self.read_failure = Some(Box::new(failure));
        self
    }

    pub fn retryable_read(&self) -> bool {
        self.kind == BackendErrorKind::ReadError
            && !self
                .read_failure
                .as_ref()
                .is_some_and(|failure| failure.retry_blocked)
    }

    /// R134：构造带结构化停滞诊断的读盘停滞错误。
    pub fn read_stall(message: impl Into<String>, stall: ReadStall) -> Self {
        Self {
            kind: BackendErrorKind::ReadStall,
            message: message.into(),
            read_failure: None,
            stall: Some(stall),
        }
    }

    /// 未实现 / 不支持。
    pub fn not_supported(message: impl Into<String>) -> Self {
        Self::new(BackendErrorKind::NotSupported, message)
    }

    /// 用户取消。
    pub fn cancelled() -> Self {
        Self::new(BackendErrorKind::Cancelled, "抓轨已取消")
    }

    /// 读盘错误。
    pub fn read_error(message: impl Into<String>) -> Self {
        Self::new(BackendErrorKind::ReadError, message)
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "抓轨后端错误 [{:?}]：{}", self.kind, self.message)
    }
}

impl Error for BackendError {}

/// 抓轨后端抽象。
///
/// 对象安全（无泛型方法），可 `Box<dyn RippingBackend>` 按设置切换实现。
pub trait RippingBackend {
    /// 后端名称（显示/日志用，如 `cyanrip`、`native`）。
    fn name(&self) -> &'static str;

    /// 单次读取整盘全部音频 PCM。
    ///
    /// - `drive`：光驱标识（Windows `"E:"` 或设备路径 `"\\\\.\\E:"`，Linux
    ///   `"/dev/sr0"`）。实现方必须用调用方探测到的这个设备，**不得自行枚举/
    ///   猜测盘符**；
    /// - `toc`：已探测/校验过的 TOC（数据轨不抓）；
    /// - `settings`：偏移/paranoia/重试/HTOA 等参数；
    /// - `progress`：每读一块调用一次（实现方不得阻塞）；
    /// - `is_cancelled`：每块至少检查一次；返回 `true` 时尽快返回
    ///   [`BackendErrorKind::Cancelled`]。
    fn read_disc(
        &mut self,
        drive: &str,
        toc: &Toc,
        settings: &ReadSettings,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError>;
}

/// 一期后端正选：cyanrip 外部进程（v0.9.3.1 静态 win64 单 exe）。
///
/// 实现（命令构造 / stdout 进度 / 取消 kill / 退出码映射 / `-o flac` 产物解码回
/// WAV + PCM 回读）见 [`crate::cd::cyanrip::CyanripBackend`]；本文件只保留后端接口
/// 与共享类型。
/// 保留旧路径 re-export（`cd::backend::CyanripBackend`），历史骨架即在此处，
/// 编排层两种路径都可用。
#[allow(unused_imports)] // `cd` 模块当前私有；等 lib.rs 公开 cd 后自然被使用
pub use crate::cd::cyanrip::CyanripBackend;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::toc::Toc;

    fn tiny_toc() -> Toc {
        Toc::from_starts(&[0, 10], 20).unwrap()
    }

    /// 测试用 mock 后端：产出静音 PCM，按块报告进度，支持取消。
    struct MockBackend {
        frames_per_chunk: u64,
        fail_at_track: Option<u8>,
        /// 记录 read_disc 收到的 drive 参数（验证契约传参）。
        seen_drive: Option<String>,
    }

    impl MockBackend {
        fn new(frames_per_chunk: u64) -> Self {
            Self {
                frames_per_chunk,
                fail_at_track: None,
                seen_drive: None,
            }
        }
    }

    impl RippingBackend for MockBackend {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn read_disc(
            &mut self,
            drive: &str,
            toc: &Toc,
            settings: &ReadSettings,
            progress: &mut dyn FnMut(RipProgress),
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<CapturedDisc, BackendError> {
            self.seen_drive = Some(drive.to_string());
            let mut tracks = Vec::new();

            for track in toc.audio_tracks() {
                if is_cancelled() {
                    return Err(BackendError::cancelled());
                }
                if self.fail_at_track == Some(track.number) {
                    return Err(BackendError::read_error(format!(
                        "track {} 模拟读盘错误",
                        track.number
                    )));
                }
                // Major ⑧：必须用**轨道号**取轨长（旧实现把 audio_tracks() 的
                // 枚举序号当 TOC 下标，混合模式盘会取到数据轨/错误轨长）。
                let frames = toc
                    .audio_track_length_frames_by_number(track.number)
                    .unwrap_or(0) as u64;
                let mut done = 0u64;
                while done < frames {
                    done = (done + self.frames_per_chunk).min(frames);
                    progress(RipProgress {
                        track_number: track.number,
                        frames_read: done,
                        frames_total: frames,
                        errors: 0,
                        ..RipProgress::default()
                    });
                }
                // 每帧 2352 字节静音
                let bytes = frames as usize * 2352;
                tracks.push(CapturedTrack {
                    number: track.number,
                    pcm_le_bytes: vec![0u8; bytes],
                    errors: Vec::new(),
                    read_verification: None,
                });
                let _ = settings.capture_htoa; // mock 不提供真实 HTOA
            }

            Ok(CapturedDisc {
                tracks,
                htoa_pcm: None,
                pre_emphasis_tracks: Vec::new(),
                stall_recovery: None,
            })
        }
    }

    #[test]
    fn r226_overread_default_is_off_and_env_values_are_strict() {
        // R226：-O 默认关闭（真机 ASUS USB 在 overread 时忙等卡死）；只有显式
        // 环境变量取值为开才开启，未知/空值一律关（不静默把拼写错误当开启）。
        assert!(!CD_OVERREAD_DEFAULT);
        assert!(!parse_overread_leadinout(None), "未设置 = 默认关");
        for enabled in ["1", "true", "TRUE", " on ", "yes", "Yes"] {
            assert!(
                parse_overread_leadinout(Some(enabled)),
                "{enabled:?} 应解析为开启"
            );
        }
        for disabled in ["", "0", "false", "off", "no", "2", "enabled"] {
            assert!(
                !parse_overread_leadinout(Some(disabled)),
                "{disabled:?} 必须解析为关闭"
            );
        }
        // 默认 ReadSettings 与生产默认一致（关闭），避免测试/生产口径漂移。
        assert!(!ReadSettings::default().overread_leadin_leadout);
    }

    #[test]
    fn progress_percent_is_clamped() {
        let progress = RipProgress {
            track_number: 1,
            frames_read: 50,
            frames_total: 100,
            errors: 0,
            ..RipProgress::default()
        };
        assert!((progress.percent() - 50.0).abs() < f64::EPSILON);
        let over = RipProgress {
            track_number: 1,
            frames_read: 300,
            frames_total: 100,
            errors: 0,
            ..RipProgress::default()
        };
        assert!((over.percent() - 100.0).abs() < f64::EPSILON);
        let empty = RipProgress {
            track_number: 1,
            frames_read: 0,
            frames_total: 0,
            errors: 0,
            ..RipProgress::default()
        };
        assert!((empty.percent() - 0.0).abs() < f64::EPSILON);
        // R134：stall 标记不影响 percent；默认无标记。
        assert!(progress.stall_seconds.is_none());
        assert!(progress.fallback.is_none());
        let stalled = progress.with_stall(9).with_fallback(ReadStallFallback::OverreadDisabled);
        assert_eq!(stalled.stall_seconds, Some(9));
        assert_eq!(stalled.fallback, Some(ReadStallFallback::OverreadDisabled));
    }

    #[test]
    fn trait_object_reads_all_audio_tracks_with_progress() {
        let toc = tiny_toc();
        let mut backend: Box<dyn RippingBackend> = Box::new(MockBackend::new(4));
        assert_eq!(backend.name(), "mock");

        let mut progress_events = Vec::new();
        let captured = backend
            .read_disc(
                "E:",
                &toc,
                &ReadSettings::default(),
                &mut |progress| progress_events.push(progress),
                &|| false,
            )
            .unwrap();

        assert_eq!(captured.tracks.len(), 2);
        assert_eq!(captured.htoa_pcm, None);
        assert_eq!(captured.tracks[0].pcm_le_bytes.len(), 10 * 2352);
        assert_eq!(captured.tracks[1].pcm_le_bytes.len(), 10 * 2352);
        assert_eq!(captured.track(1).map(|t| t.number), Some(1));
        assert!(captured.track(3).is_none());
        assert!(
            captured
                .tracks
                .iter()
                .all(|track| track.pcm_le_bytes.iter().all(|b| *b == 0))
        );
        // 每轨 10 帧 / 每块 4 帧 → 3 块（4,8,10）× 2 轨
        assert_eq!(progress_events.len(), 6);
        assert_eq!(progress_events.last().unwrap().frames_read, 10);
        assert_eq!(captured.total_errors(), 0);
        assert_eq!(captured.all_errors().count(), 0);
    }

    #[test]
    fn mixed_mode_mock_uses_toc_index_not_audio_ordinal() {
        // Major ⑧ 回归：audio(0) / data(30000) / audio(60000) / leadout 120000。
        // 旧实现用 audio_tracks().enumerate() 的序号（1）去查 track_length_frames，
        // 会拿到数据轨长度 30000；正确末音频轨长度 = 120000 - 60000 = 60000。
        let toc = crate::cd::toc::Toc::from_layout(
            &[
                (0, crate::cd::toc::TrackKind::Audio, None),
                (30_000, crate::cd::toc::TrackKind::Data, None),
                (60_000, crate::cd::toc::TrackKind::Audio, None),
            ],
            120_000,
        )
        .unwrap();
        let mut backend = MockBackend::new(10_000);
        let captured = backend
            .read_disc("E:", &toc, &ReadSettings::default(), &mut |_| {}, &|| false)
            .unwrap();
        assert_eq!(captured.tracks.len(), 2);
        // 第一音频轨：0 → 数据轨 start 30000
        assert_eq!(captured.tracks[0].pcm_le_bytes.len(), 30_000 * 2352);
        // 第二音频轨（TOC 轨号 3）：60000 → 120000
        assert_eq!(captured.tracks[1].number, 3);
        assert_eq!(captured.tracks[1].pcm_le_bytes.len(), 60_000 * 2352);
    }

    #[test]
    fn drive_argument_reaches_the_backend() {
        let mut backend = MockBackend::new(4);
        backend
            .read_disc(
                "\\\\.\\E:",
                &tiny_toc(),
                &ReadSettings::default(),
                &mut |_| {},
                &|| false,
            )
            .unwrap();
        assert_eq!(backend.seen_drive.as_deref(), Some("\\\\.\\E:"));
    }

    #[test]
    fn captured_disc_errors_are_aggregated_from_tracks() {
        // 错误只存轨道上：total_errors 聚合，all_errors 可遍历；不再有 disc 级
        // 冗余 read_errors 双写（Major ⑧）。
        let captured = CapturedDisc {
            tracks: vec![
                CapturedTrack {
                    number: 1,
                    pcm_le_bytes: vec![0u8; 2352],
                    errors: vec![TrackReadError {
                        track_number: 1,
                        sector_lba: 5,
                        message: "ecc".to_string(),
                    }],
                    read_verification: None,
                },
                CapturedTrack {
                    number: 3,
                    pcm_le_bytes: vec![0u8; 2352],
                    errors: vec![
                        TrackReadError {
                            track_number: 3,
                            sector_lba: 7,
                            message: "ecc".to_string(),
                        },
                        TrackReadError {
                            track_number: 3,
                            sector_lba: 8,
                            message: "ecc".to_string(),
                        },
                    ],
                    read_verification: None,
                },
            ],
            ..CapturedDisc::default()
        };
        assert_eq!(captured.total_errors(), 3);
        assert_eq!(captured.all_errors().count(), 3);
        assert_eq!(
            captured
                .all_errors()
                .filter(|e| e.track_number == 3)
                .count(),
            2
        );
    }

    #[test]
    fn cancellation_and_backend_errors_are_reported() {
        let toc = tiny_toc();
        let mut backend = MockBackend::new(4);
        let error = backend
            .read_disc("E:", &toc, &ReadSettings::default(), &mut |_| {}, &|| true)
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Cancelled);

        let mut failing = MockBackend::new(4);
        failing.fail_at_track = Some(2);
        let error = failing
            .read_disc("E:", &toc, &ReadSettings::default(), &mut |_| {}, &|| false)
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::ReadError);
        assert!(error.to_string().contains("模拟读盘错误"));
    }

    #[test]
    fn cyanrip_backend_is_reexported_from_backend_module() {
        // 一期后端实现放在 `cd::cyanrip`，但 `cd::backend::CyanripBackend` 仍是
        // 可用路径（历史骨架即在此处，保留 re-export 便于编排层接入）。
        let backend = CyanripBackend::new("cyanrip.exe");
        assert_eq!(backend.name(), "cyanrip");
        assert_eq!(backend.executable(), std::path::Path::new("cyanrip.exe"));
    }

    #[test]
    fn error_display_and_constructors() {
        assert!(
            BackendError::not_supported("x")
                .to_string()
                .contains("NotSupported")
        );
        assert!(BackendError::cancelled().to_string().contains("取消"));
        assert!(BackendError::read_error("bad").to_string().contains("bad"));
        let _: &dyn Error = &BackendError::read_error("x");
    }

    #[test]
    fn repeat_read_verification_quality_and_consistency() {
        // 干净盘：-Z 2 → 3 轮完整读取全部一致 → quality 100%。
        let clean = RepeatReadVerification {
            required_matches: 2,
            passes: 3,
            crcs: vec![0x1234_ABCD; 3],
            output_crc: Some(0x1234_ABCD),
            limit_reached: false,
        };
        assert!(clean.consistent());
        assert!(!clean.crc_mismatch());
        assert_eq!(clean.minimum_passes(), 3);
        assert!((clean.track_quality_percent() - 100.0).abs() < f64::EPSILON);

        // -Z 2 接受 C：A,B,C,C,C 五轮中，最后一轮与两个先前轮匹配。
        let extra = RepeatReadVerification {
            required_matches: 2,
            passes: 5,
            crcs: vec![1, 2, 0x1234_ABCD, 0x1234_ABCD, 0x1234_ABCD],
            output_crc: Some(0x1234_ABCD),
            limit_reached: false,
        };
        assert!(extra.consistent());
        assert!(!extra.crc_mismatch());
        assert_eq!(extra.distinct_crcs(), vec![1, 2, 0x1234_ABCD]);
        assert_eq!(extra.track_quality_percent(), 60.0);

        let nonconsecutive = RepeatReadVerification {
            crcs: vec![0x1234_ABCD, 1, 0x1234_ABCD, 2, 0x1234_ABCD],
            ..extra.clone()
        };
        assert!(nonconsecutive.consistent());

        // 第 8 轮后仍需保留原始读轮和接受轮的证据。
        assert!(RepeatReadVerification::MAX_CRCS >= 11);
        let late_convergence = RepeatReadVerification {
            passes: 11,
            crcs: (1..=8).chain([0x1234_ABCD; 3]).collect(),
            ..extra
        };
        assert!(late_convergence.consistent());

        // 达到重复上限仍未匹配：不能声称一致，quality 远低于 100%。
        let unstable = RepeatReadVerification {
            required_matches: 2,
            passes: 10,
            crcs: vec![1, 2, 3],
            output_crc: None,
            limit_reached: true,
        };
        assert!(!unstable.consistent());
        assert!(unstable.crc_mismatch());
        assert!(unstable.track_quality_percent() < 50.0);

        // 只有一轮（后端未开 -Z/只输出一轮）不能构成 test&copy 双读。
        let single = RepeatReadVerification {
            required_matches: 0,
            passes: 1,
            crcs: vec![7],
            output_crc: Some(7),
            limit_reached: false,
        };
        assert!(!single.consistent());
        assert!(!single.crc_mismatch(), "单轮不算 CRC 不一致");

        // 去重/有界：保持出现顺序。
        let distinct = RepeatReadVerification {
            crcs: vec![3, 1, 3, 2, 1],
            ..RepeatReadVerification::default()
        };
        assert_eq!(distinct.distinct_crcs(), vec![3, 1, 2]);
        // passes == 0 时不 panic、且没有质量证据时返回 0%（不伪造 100%）。
        assert_eq!(
            RepeatReadVerification::default().track_quality_percent(),
            0.0,
            "没有任何完整读取轮次时不得伪造 100%（无质量证据 = 0%）"
        );
    }

    #[test]
    fn repeat_read_verification_requires_complete_matching_evidence() {
        let accepted = 0x1234_ABCD;
        for (passes, crcs) in [
            (2, vec![accepted; 2]),
            (3, vec![]),
            (3, vec![accepted; 2]),
            (3, vec![accepted, 1, accepted]),
            (4, vec![accepted, accepted, accepted, 1]),
        ] {
            let verification = RepeatReadVerification {
                required_matches: 2,
                passes,
                crcs,
                output_crc: Some(accepted),
                limit_reached: false,
            };
            assert!(!verification.consistent(), "{verification:?}");
        }
    }
}
