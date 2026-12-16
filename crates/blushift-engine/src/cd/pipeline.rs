//! CD 抓轨编排层（R55）：探测 → 单次读盘 → HTOA → FLAC 编码 → AR/CTDB → log/产物。
//!
//! ## 职责边界
//!
//! 本模块是**纯编排 + 可注入依赖**的阻塞实现（无 Tauri 依赖），命令层在
//! `spawn_blocking` 线程里调用 [`run_rip`]，通过回调把进度转成 `cd://event`。
//! 这样 `cargo test --lib` 可以完全离线运行：探测用 fake `CdProbeBackend`、
//! 读盘用 fake `RippingBackend`、编码用 fake `FlacEncoder`、在线校验用
//! fake [`OnlineChecks`]——**不访问光驱、不运行真实 cyanrip/flac、不联网**。
//!
//! ## 流水线（严格单次读盘）
//!
//! ```text
//! 探测 TOC（probe_win32，免提权，只读）
//!   → 读偏移 = 用户覆盖 / DriveOffsets 自动匹配 / 0（未验证，明确写进 log）
//!   → 单次读盘（cyanrip 后端：一次读出全部音频轨 PCM + HTOA 候选区间）
//!   → HTOA 真实性判定（>150 帧 + PCM 非静音，禁止把标准静音 pregap 当 HTOA）
//!   → 整轨镜像拼装（真实 HTOA 时前缀 HTOA PCM）→ FLAC（内嵌 CUESHEET/PICTURE）
//!   → 分轨（同一份 PCM 切片，绝不二次读盘；真实 HTOA 独立 `00 - HTOA.flac`）
//!   → AR 校验（本地每轨 v1/v2 CRC + 在线库）→ CTDB verify（整盘镜像，只校验不修复）
//!   → R104：repair 成功且复核通过时，用 patched PCM **重新编码最终 FLAC/CUE/log**
//!     （patched WAV 另存为证据；失败回退原始 PCM 并明确报告）
//!   → CUE / EAC 风格 log / JSON sidecar / 封面 / SHA-256 清单
//! ```
//!
//! ## 失败/取消清理
//!
//! - 所有产物先写 `<输出目录>/.blushift-cd-staging-<唯一后缀>/`，成功后才移入
//!   `<输出目录>/<专辑名>/`；任何失败/取消都由 [`StagingDir`] 的 `Drop` 递归删除
//!   staging（真实 flac 的取消清理另有编码器自身兜底）；
//! - 取消令牌贯穿读盘/编码（后端/编码器每块检查）与阶段边界；
//! - Job Object 兜底见 [`crate::cd::job_guard`]：命令层在抓轨前安装 Job，
//!   进程 spawn 点把子进程加入 Job，宿主异常退出时内核一并回收。
//!
//! ## 不伪造数据
//!
//! 峰值电平等本流水线没有真实测量的字段一律 `None`；AR/CTDB 离线时如实
//! 写 `not checked (offline)`；读偏移未匹配官方表时明确标记 `default 0 (unverified)`
//! 并写入 warnings（不偷偷用 0 冒充已校验）。
//!
//! ## 读盘一致性 / 日志上游对齐（R103）
//!
//! 本轮只移植上游**行为/字段事实**（仓库已 GPL-3.0-or-later；whipper GPL-3.0+、
//! CUETools/fre:ac GPL-2.0+ 均兼容，未复制上游代码）：
//!
//! - cyanrip `-Z` 整轨重复读取（R95 已传）的每轮 EAC CRC32 被解析成
//!   [`crate::cd::backend::RepeatReadVerification`]：写 log 的 `Test CRC`/
//!   `Track quality`（whipper `program/cdparanoia.py:180-196,344-391` 的
//!   `min(2·frames/reads,1)` 结构：最少读取轮数 / 实际读取轮数）。启用 `-Z` 时，
//!   接受轮须有足够的匹配读取，且其 CRC 须与解码后 PCM 一致；证据不足或不一致
//!   时标记 `Copy: NOT OK` 并告警。AR/CTDB 独立校验。
//! - R111 修正：libcdio-paranoia #14 只影响 **cd-paranoia 命令行** 的 span/TOC
//!   校验（正偏移跨整扇区时 `exit(1)`/输出长度异常），**不影响 cyanrip**——其 `-s`
//!   是应用层读窗口平移（不经过 libcdio sample-offset 路径）。实测/仿真：+667 时
//!   前 N−1 轨逐字节正确，仅末轨末尾最多 |offset| samples（+667≈15ms）在未启用
//!   `-O` lead-out overread 时可能为静音；AR v1/v2 与 frame450 不受影响（首/末轨
//!   各跳过 5 扇区 = 2940 pairs > 常见大偏移）。因此读偏移绝对值 > 587 时写的是
//!   **末轨末尾静音/overread 提示**（而非「libcdio 读错位风险」），且不得仅凭该
//!   偏移把 AR/CTDB mismatch 判为坏 rip。
//! - AR offset 报告文案：无匹配时明确「未执行 CUETools 式 `Offsetted by N`
//!   偏移搜索（±2939 samples）」，偏移未验证时不得据此判定抓轨错误。
//! - cyanrip 音频轨 `Frame read failed!` 无 LSN → 用错误首次出现时的读盘进度
//!   估算 LBA 范围（标注「估算，非精确」）写入 `[CD_READ_ERRORS]` 诊断。
//!
//! ## R226：默认关闭 cyanrip `-O`（overread）与停滞看门狗修正
//!
//! - 读盘默认**不传** `-O`：真机 ASUS SDRW-08U7M-U USB 在 `-O` 下读末轨 lead-out
//!   会忙等卡死（100% CPU、无 I/O、无进度行；cyanrip README 明确 overread 不被
//!   驱动支持时可能 freeze），`-Z` 多遍重读会叠加该风险。关闭后末轨末尾最多
//!   |offset| samples 以静音补齐（EAC 默认，AR v1/v2/CTDBID 不受影响），warning/
//!   结果摘要/EAC log 的 `Overread into Lead-In/Out` 全部如实写 No；需要逐位
//!   overread 时用 `BLUSHIFT_CD_OVERREAD=1` 显式开启。
//! - `-Z` 重复读同一轨时 cyanrip 的 percent 会从 0 重启；编排层为 UI 单调把帧数
//!   钳制在历史最大值，`RipProgress` 数值不变。停滞看门狗（`cd::cyanrip`）因此改为
//!   「任意进度行 = 活动」，否则会把正常重复读误判成 `CD_READ_STALL`（真机 Perfect
//!   失败根因）。真实的 overread 忙等仍然完全不产生进度行，120s 无进度仍会触发。
//!
//! ## 坏道自动重试（R95）
//!
//! 读盘阶段是**有界分层重试**（绝不无限循环）：
//! - 用户设置：paranoid 级别 `0..=3`（默认 3）、单扇区最大重读 `5..=50`（默认 10）、
//!   首轮失败后的整盘重抓轮数 `0..=2`（默认 2；即最多 3 次尝试）；
//! - 首轮失败（后端返回 `ReadError` / 未修正错误 / 读回 PCM 不完整）才进入下一次尝试；
//!   每次尝试提高单扇区重读次数（`max_retries × 2/× 4`，上限 50）并保持 paranoid=3；
//!   cyanrip 后端另在重抓轮降速（`-S`，R95）并提高 `-Z` 重复校验次数；
//! - **取消 / 换盘 / 设备忙 / 元数据错误 / 内部错误不重试**（分类见
//!   [`crate::cd::backend::BackendError::retryable_read`]）；
//! - 每轮保留结果，选择「错误最少」的一次；最终仍有未修正错误 → `[CD_READ_ERRORS]`
//!   （逐轮 + 逐轨错误/位置，并注明读偏移是否已验证），绝不伪造成功。
//!
//! ## 整轨 + 分轨同时输出时的外部 CUE（R85 W11 说明）
//!
//! 双选时同一份 PCM 只读一次盘，外部 `.cue` **只有一份**且按**分轨布局**书写
//! （引用逐轨 FLAC 文件名）；整轨 FLAC 的精确镜像布局保存在 FLAC 内嵌的 Type 5
//! `CUESHEET` block 中（采样级精确、可 seek）。因此：
//! - 用分轨 FLAC + 外部 `.cue` 播放/归档：正确；
//! - 用整轨 FLAC + 外部 `.cue` 复原镜像：**不适用**，应使用 FLAC 内嵌 CUESHEET
//!   （或单独只勾选整轨时的 `.cue`，那时外部 CUE 才是镜像布局）。
//! 这是「一个请求只产出一份外部 CUE」的既定产品取舍，不是数据丢失。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::cd::backend::{
    CapturedDisc, CapturedTrack, ReadFailure, ReadSettings, ReadStall, ReadStallFallback,
    ReadStallPolicy, ReadStallRecovery, RepeatReadVerification, RippingBackend,
    overread_leadinout_from_env,
};
use crate::cd::calibrate::{
    CalibrationRecord, CalibrationStore, KnownOffsetInput, KnownOffsetSource,
    KnownOffsetTableEvidence, OffsetCalibrationInfo, OffsetOrigin, resolve_known_offset,
};
use crate::cd::crc::{self, ArChecksums};
use crate::cd::cue::{
    self, CueLayout, CueMetadata, CueOptions, CueTrackMetadata, GapPolicy, HtoaStatus,
};
use crate::cd::encoder::{
    self, AlbumTags, EncodeProgress, FlacEncoder, FlacEncoderConfig, PictureSpec,
    SplitTracksEncodeRequest, TrackEncodeSource, TrackTags, WholeImageEncodeRequest,
    XiphFlacEncoder,
};
use crate::cd::ids;
use crate::cd::log::{
    self, ArVerdict, CTDB_TRACK_CRC_VERIFY_FAILED_CODE, CtdbLog, CtdbRepairLog,
    CtdbVerdict as LogCtdbVerdict, DiscIdentifiers, DriveLogInfo, HtoaLog, LyricsLog,
    MetadataSourceLog, OffsetCalibrationLog, OffsetSource, OriginalTrackReadLog, OutputFileLog,
    OutputKind, ReadModeLog, RepeatReadLog, RipLog, ToolInfo, TrackLog, TrackLyricsLog,
};
use crate::cd::offsets::{DriveOffsetTable, LoadedOffsetTable, OffsetTableOrigin};
use crate::cd::online::ctdb::{
    CtdbRepairArRecheck, CtdbRepairOptions, CtdbRepairOutcome, CtdbRepairReport,
    ar_checksums_from_image,
};
use crate::cd::online::lyrics_settings::{LYRICS_SOURCE_LABEL, LyricsMode};
use crate::cd::online::{
    ArStatus, CtdbVerdict, DiscOnlineReport, HttpGate, OnlineCheckOptions, OnlineClient,
    VerificationOutcome, lrclib, stale_cache_note,
};
use crate::cd::probe_win32::{CdProbeBackend, DriveIdentity, ProbeError, ProbeOptions};
use crate::cd::toc::Toc;
use crate::deps::env::ProbeEnv;

/// 抓轨进度阶段（命令层序列化为小写字符串：`probing` / `reading` / …）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RipPhase {
    /// 探测 TOC / 光驱身份。
    Probing,
    /// 单次读盘（全部音频轨 PCM）。
    Reading,
    /// HTOA 判定。
    Htoa,
    /// FLAC 编码（整轨 + 分轨）。
    Encoding,
    /// AR / CTDB 在线校验（失败不阻断）。
    Verifying,
    /// CUE / log / 封面 / SHA-256 / 产物落盘。
    Writing,
    /// 成功完成。
    Done,
    /// 失败终止。
    Error,
    /// 用户取消。
    Cancelled,
}

impl RipPhase {
    /// 事件/契约用的小写字符串（稳定，前端按它分支）。
    pub fn as_str(self) -> &'static str {
        match self {
            RipPhase::Probing => "probing",
            RipPhase::Reading => "reading",
            RipPhase::Htoa => "htoa",
            RipPhase::Encoding => "encoding",
            RipPhase::Verifying => "verifying",
            RipPhase::Writing => "writing",
            RipPhase::Done => "done",
            RipPhase::Error => "error",
            RipPhase::Cancelled => "cancelled",
        }
    }

    /// 是否终态（done/error/cancelled）。
    pub fn is_terminal(self) -> bool {
        matches!(self, RipPhase::Done | RipPhase::Error | RipPhase::Cancelled)
    }
}

/// 一次进度快照（命令层加上 jobId 后作为 `cd://event` payload）。
#[derive(Debug, Clone, PartialEq)]
pub struct RipProgress {
    /// 当前阶段。
    pub phase: RipPhase,
    /// 整体百分比 0..=100（钳制）。
    pub percent: f64,
    /// 当前轨道号（读盘/编码阶段；其它阶段为 `None`）。
    pub track: Option<u8>,
    /// R133：已读音频帧（读盘 `reading` 阶段；跨轨累计；其它阶段为 `None`）。
    pub frames_read: Option<u64>,
    /// R133：计划读取的音频总帧（读盘阶段；前端速度统计的分母；其它阶段为 `None`）。
    pub frames_total: Option<u64>,
    /// 中文说明（可直接展示；不伪造测量值）。
    pub message: String,
    /// R95：当前读盘尝试序号（1 起；非读盘重试阶段为 `None`）。
    pub attempt: Option<u8>,
    /// R95：计划读盘尝试总数（1 = 不做整盘重抓；`None` = 不适用）。
    pub max_attempts: Option<u8>,
    /// R95：读盘重试轮次（0 = 首轮；1.. = 第 N 轮整盘重抓；`None` = 不适用）。
    pub round: Option<u8>,
    /// R95：本次尝试失败的错误分类（如 `readError` / `deviceBusy`；成功/进行中为 `None`）。
    pub error_kind: Option<&'static str>,
    /// R95：该错误是否可自动重试（`error_kind` 存在时有意义）。
    pub retryable: bool,
    /// R134：读盘停滞提示（`Some(连续无进度秒数)`；正常进度为 `None`）。
    pub stall_seconds: Option<u64>,
    /// R134：停滞恢复策略（如 `overreadDisabled`；正常进度为 `None`）。
    pub fallback: Option<&'static str>,
}

impl RipProgress {
    /// 构造阶段进度。
    pub fn new(phase: RipPhase, percent: f64, message: impl Into<String>) -> Self {
        Self {
            phase,
            percent: percent.clamp(0.0, 100.0),
            track: None,
            frames_read: None,
            frames_total: None,
            message: message.into(),
            attempt: None,
            max_attempts: None,
            round: None,
            error_kind: None,
            retryable: false,
            stall_seconds: None,
            fallback: None,
        }
    }

    /// 附加当前轨道号。
    pub fn with_track(mut self, track: u8) -> Self {
        self.track = Some(track);
        self
    }

    /// R133：附加读盘帧进度（`read` = 已读音频帧，`total` = 计划音频总帧；均跨轨累计）。
    pub fn with_frames(mut self, read: u64, total: u64) -> Self {
        // 空 TOC（total=0）没有可换算的字节数：保持 None，前端显示 `--` 而不是假 0%。
        if total > 0 {
            self.frames_read = Some(read.min(total));
            self.frames_total = Some(total);
        }
        self
    }

    /// R134：附加读盘停滞/恢复标记（事件 DTO 透传给 UI 显示警告）。
    pub fn with_stall(mut self, stall_seconds: u64, fallback: Option<&'static str>) -> Self {
        self.stall_seconds = Some(stall_seconds);
        self.fallback = fallback;
        self
    }

    /// R95：附加读盘尝试信息（attempt 从 1 起；round 0 = 首轮）。
    pub fn with_attempt(mut self, attempt: u8, max_attempts: u8, round: u8) -> Self {
        self.attempt = Some(attempt);
        self.max_attempts = Some(max_attempts);
        self.round = Some(round);
        self
    }

    /// R95：附加重试决策（错误分类 + 是否可重试）。
    pub fn with_error_kind(mut self, kind: &'static str, retryable: bool) -> Self {
        self.error_kind = Some(kind);
        self.retryable = retryable;
        self
    }
}

/// 进度回调类型（命令层转 `cd://event`；测试收集后断言阶段顺序）。
pub type ProgressFn<'a> = &'a mut dyn FnMut(RipProgress);

/// 取消令牌（读盘后端/编码器/流水线阶段边界共享）。
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// 新建未取消的令牌。
    pub fn new() -> Self {
        Self::default()
    }

    /// 请求取消（幂等）。
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// 是否已取消。
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// 单轨元数据（来自前端选择/用户编辑的 MusicBrainz release 或手工输入）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackMetadata {
    /// TOC 轨道号（1..=99）。
    pub number: u8,
    /// 曲名。
    pub title: Option<String>,
    /// 逐轨艺术家（缺省回退专辑艺术家）。
    pub artist: Option<String>,
    /// ISRC。
    pub isrc: Option<String>,
}

/// 专辑级元数据（缺省字段回退 CD-TEXT / 留空，不伪造）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RipMetadata {
    /// 专辑标题。
    pub album: Option<String>,
    /// 专辑艺术家。
    pub album_artist: Option<String>,
    /// 发行日期（`YYYY` / `YYYY-MM-DD`）。
    pub date: Option<String>,
    /// UPC/EAN（写 CUE `CATALOG`）。
    pub catalog: Option<String>,
    /// MusicBrainz release MBID（写 `MUSICBRAINZ_ALBUMID`）。
    pub musicbrainz_album_id: Option<String>,
    /// R100：实际选中的元数据来源（写 EAC log `Metadata source:` 行；`None` = 无来源，
    /// 绝不伪造）。由命令层从用户选中的候选转换并校验。
    pub metadata_source: Option<MetadataSourceLog>,
    /// 逐轨元数据。
    pub tracks: Vec<TrackMetadata>,
}

impl RipMetadata {
    fn track(&self, number: u8) -> Option<&TrackMetadata> {
        self.tracks.iter().find(|track| track.number == number)
    }
}

/// 抓轨请求（命令层由 DTO 转换；全部为纯数据）。
///
/// R95：`paranoia_level` / `max_retries` / `max_retry_rounds` 由前端「读盘重试」设置区
/// 提供，并原样写入 EAC 风格 log 的 `read_mode`；默认值与历史行为一致（3 / 10），
/// 重抓轮数默认 2（坏道盘最多 3 次尝试）。
#[derive(Debug, Clone, PartialEq)]
pub struct RipRequest {
    /// 盘符（A-Z；后端会统一大写）。
    pub drive_letter: char,
    /// 输出根目录（绝对路径；流水线在其中创建 staging 与专辑子目录）。
    pub output_dir: PathBuf,
    /// 输出整轨 FLAC + 外部 CUE。
    pub whole_image: bool,
    /// 另导出分轨 FLAC（同一份 PCM 切分）。
    pub split_tracks: bool,
    /// 真实 HTOA 是否单独输出 `00 - HTOA.flac`（整轨镜像始终包含真实 HTOA）。
    pub keep_htoa: bool,
    /// FLAC 压缩级别 0..=8。
    pub flac_level: u8,
    /// 分轨并发数（编码器会钳制到 2..=4）。
    pub parallel_jobs: usize,
    /// 读取偏移覆盖（`Some` = 用户手动指定；`None` = 自动匹配官方表）。
    pub offset_override: Option<i32>,
    /// 是否做 AccurateRip 校验（ar_crc + 在线查询）。
    pub accurate_rip: bool,
    /// R95：paranoid 级别 `0..=3`（cyanrip `-P`；默认 3 = 最高）。
    pub paranoia_level: u8,
    /// R95：单扇区最大重读次数 `5..=50`（cyanrip `-r`；默认 10）。
    ///
    /// R96 语义修正：cyanrip `-r` 是 **paranoia 的「连续无进展验证轮次」上限**（不是
    /// SCSI 单命令重试次数；检查发生在 `retry_count % 5 == 0`，实际粒度是 5 的倍数）。
    pub max_retries: u32,
    /// R96/R225：整轨重复抓取直到当前轮 CRC 匹配 N 个先前轮（cyanrip `-Z`；`2..=5`，默认 2；
    /// `0` = 禁用 `-Z` 单遍读取，`1` 非法）。
    ///
    /// 这是**轮内**的一致性确认（比整盘重抓高效）；最终仍以 AR/CTDB 结论为准。
    pub repeat_rips: u8,
    /// R95：首轮失败后的**整盘重抓轮数** `0..=2`（默认 2；0 = 关闭自动重抓）。
    pub max_retry_rounds: u8,
    /// 是否做 CTDB verify（需整盘镜像）。
    pub ctdb: bool,
    /// R99/R104：实验性 CTDB parity 云端纠错（`None` = 后端不执行；UI R104 起
    /// 默认开启，首次风险确认持久化后自动带 `enabled+confirmed`；v1 限 offset=0/整盘镜像）。
    pub ctdb_repair: Option<CtdbRepairRequest>,
    /// 封面文件（由 `cd_lookup_metadata` 缓存后传入；`None` = 不嵌封面）。
    pub cover_path: Option<PathBuf>,
    /// 元数据（缺省字段回退 CD-TEXT）。
    pub metadata: RipMetadata,
    /// R107：歌词写入选项（默认关闭；命令层从设置 + 用户选择构造）。
    pub lyrics: RipLyricsOptions,
    /// R128：抓轨/校验/修复全部完成后是否生成 `SHA256SUMS.txt`（默认由命令层给 true；
    /// verify 不通过时即使为 true 也**不生成**成功清单，只给明确原因）。
    pub generate_sha256_manifest: bool,
}

/// R107：单轨歌词选择（前端「获取歌词」候选或手动导入 → 抓轨请求）。
///
/// **法律边界**：歌词只写入用户自己的抓轨产物（FLAC 标签 / `.lrc` sidecar），
/// 不写日志正文、不内置歌词库、不做镜像/再分发；来源/正文由用户显式选择。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RipTrackLyrics {
    /// TOC 轨道号（1..=99）。
    pub number: u8,
    /// 来源稳定 id（`lrclib` / `manual`）。
    pub source: String,
    /// LRCLIB 记录 id（手动导入为 `None`；只用于 log 溯源，不含歌词正文）。
    pub lrclib_id: Option<u64>,
    /// 纯文本歌词（用户选中的候选正文；`import_path` 存在时以文件为准）。
    pub plain_lyrics: Option<String>,
    /// 同步歌词（LRC；同上）。
    pub synced_lyrics: Option<String>,
    /// 手动导入的 `.lrc`/`.txt` 文件路径（抓轨时重新读取，避免大文本 IPC 与
    /// 用户修改后不一致；读取失败只 warning，不阻断抓轨）。
    pub import_path: Option<PathBuf>,
}

/// R107：抓轨歌词写入选项（设置 + 用户选择；命令层构造，流水线只消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipLyricsOptions {
    /// 歌词功能是否启用（默认 false；未启用时 `tracks` 被忽略并写 warning）。
    pub enabled: bool,
    /// 写入模式（plain / synced / both）。
    pub mode: LyricsMode,
    /// 分轨 FLAC 是否写 `LYRICS`（默认 true）。
    pub embed_plain: bool,
    /// 同步歌词是否写 `<track>.lrc` sidecar（默认 true）。
    pub write_lrc: bool,
    /// 是否额外写 `UNSYNCEDLYRICS` 兼容标签（默认 false）。
    pub embed_unsynced_compat: bool,
    /// 是否额外把同步歌词写进 `SYNCEDLYRICS` 标签（默认 false）。
    pub embed_synced_tag: bool,
    /// 用户逐轨选择（找不到的轨道忽略并 warning；未选择的轨道标 skipped）。
    pub tracks: Vec<RipTrackLyrics>,
}

impl Default for RipLyricsOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: LyricsMode::Plain,
            embed_plain: true,
            write_lrc: true,
            embed_unsynced_compat: false,
            embed_synced_tag: false,
            tracks: Vec::new(),
        }
    }
}

/// R107：整轨 FLAC 的逐轨歌词策略（默认不写；勾选分轨才写 LYRICS/.lrc）。
pub const CD_LYRICS_WHOLE_IMAGE_POLICY: &str = "wholeImageDefaultNoPerTrackLyrics";
/// R107：单轨歌词状态：已写入（标签和/或 sidecar）。
pub const CD_LYRICS_STATUS_APPLIED: &str = "applied";
/// R107：单轨歌词状态：选择了歌词但没有可写内容（纯音乐/空文本）。
pub const CD_LYRICS_STATUS_NO_LYRICS: &str = "noLyrics";
/// R107：单轨歌词状态：该轨未选择歌词。
pub const CD_LYRICS_STATUS_SKIPPED: &str = "skipped";
/// R107：单轨歌词状态：策略不适用（整轨模式不写逐轨歌词）。
pub const CD_LYRICS_STATUS_NOT_APPLIED: &str = "notApplied";
/// R107：单轨歌词状态：歌词导入/写入失败（仅 warning，音频不受影响）。
pub const CD_LYRICS_STATUS_INVALID: &str = "invalid";
/// R107：单轨歌词状态：`.lrc` sidecar 写入失败（音频/标签不受影响）。
pub const CD_LYRICS_STATUS_WRITE_FAILED: &str = "writeFailed";

/// R107：抓轨前解析后的单轨歌词（正文只用于写标签/文件，**绝不写日志**）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedTrackLyrics {
    number: u8,
    source: Option<String>,
    lrclib_id: Option<u64>,
    plain: Option<String>,
    synced: Option<String>,
    status: String,
    message: Option<String>,
    /// 已写入的 `.lrc` 文件名（失败/未写为 `None`）。
    lrc_file: Option<String>,
}

impl ResolvedTrackLyrics {
    /// 该轨要写入 FLAC 的歌词标签（按模式/开关过滤；空值忽略）。
    fn tags(&self, options: &RipLyricsOptions) -> Vec<encoder::Tag> {
        let plain = if options.mode.includes_plain() && options.embed_plain {
            self.plain.as_deref()
        } else {
            None
        };
        let synced_tag = options.mode.includes_synced() && options.embed_synced_tag;
        encoder::lyrics_tags(
            plain,
            options.embed_unsynced_compat && options.mode.includes_plain(),
            self.synced.as_deref(),
            synced_tag,
        )
    }

    /// 该轨需要写 `.lrc` sidecar 时的同步歌词。
    fn sidecar_lyrics(&self, options: &RipLyricsOptions) -> Option<&str> {
        (options.mode.includes_synced() && options.write_lrc)
            .then(|| self.synced.as_deref())
            .flatten()
    }
}

/// R107：一次抓轨的歌词解析结果（含日志记录所需的来源/状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedLyrics {
    options: RipLyricsOptions,
    tracks: Vec<ResolvedTrackLyrics>,
}

impl ResolvedLyrics {
    fn track(&self, number: u8) -> Option<&ResolvedTrackLyrics> {
        self.tracks.iter().find(|track| track.number == number)
    }

    fn track_mut(&mut self, number: u8) -> Option<&mut ResolvedTrackLyrics> {
        self.tracks.iter_mut().find(|track| track.number == number)
    }

    /// 转成 EAC log / JSON sidecar 的歌词报告（**不含歌词正文**）。
    fn to_log(&self) -> LyricsLog {
        LyricsLog {
            enabled: self.options.enabled,
            mode: self.options.mode.as_str().to_string(),
            source: LYRICS_SOURCE_LABEL.to_string(),
            embed_plain: self.options.embed_plain,
            write_lrc: self.options.write_lrc,
            unsynced_compat: self.options.embed_unsynced_compat,
            synced_tag: self.options.embed_synced_tag,
            whole_image_policy: CD_LYRICS_WHOLE_IMAGE_POLICY.to_string(),
            tracks: self
                .tracks
                .iter()
                .map(|track| TrackLyricsLog {
                    number: track.number,
                    status: track.status.clone(),
                    source: track.source.clone(),
                    lrclib_id: track.lrclib_id,
                    lyrics_tag_written: track.status == CD_LYRICS_STATUS_APPLIED
                        && (!track.tags(&self.options).is_empty()),
                    lrc_file: track.lrc_file.clone(),
                    message: track.message.clone(),
                })
                .collect(),
        }
    }
}

/// R95：paranoid 级别允许范围（cyanrip `-P 0..=3`）。
pub const CD_PARANOIA_LEVEL_MIN: u8 = 0;
/// R95：paranoid 级别上限（cyanrip `-P 3` = max）。
pub const CD_PARANOIA_LEVEL_MAX: u8 = 3;
/// R95：单扇区最大重读次数的默认值（与历史行为一致）。
pub const CD_DEFAULT_MAX_RETRIES: u32 = 10;
/// R95：单扇区最大重读次数的允许下限（UI 可调 5..=50）。
pub const CD_MAX_RETRIES_MIN: u32 = 5;
/// R95：单扇区最大重读次数的允许上限（UI 可调 5..=50）。
pub const CD_MAX_RETRIES_MAX: u32 = 50;
/// R95：默认整盘重抓轮数（首次 + 最多 2 轮）。
pub const CD_DEFAULT_MAX_RETRY_ROUNDS: u8 = 2;
/// R95：整盘重抓轮数上限（绝不无限循环）。
pub const CD_MAX_RETRY_ROUNDS: u8 = 2;
/// R95：默认 paranoid 级别（最高）。
pub const CD_DEFAULT_PARANOIA_LEVEL: u8 = 3;
/// R96：默认整轨重复校验次数（cyanrip `-Z 2`：连续 2 次 EAC CRC 一致才接受）。
pub const CD_DEFAULT_REPEAT_RIPS: u8 = 2;
/// R96/R225：整轨重复校验次数允许下限（`2` = 至少连续两次 EAC CRC 一致；
/// `0` 见 [`CD_REPEAT_RIPS_DISABLED`]；`1` 单次重复无意义，仍非法）。
pub const CD_REPEAT_RIPS_MIN: u8 = 2;
/// R96：整轨重复校验次数允许上限（坏盘时间 ×N，必须有界）。
pub const CD_REPEAT_RIPS_MAX: u8 = 5;
/// R225：`repeat_rips = 0` = **禁用 cyanrip `-Z`**（单遍读取），是正常校验字段。
///
/// 真机 ASUS SDRW-08U7M-U USB 光驱在新 CD-RW 上执行 `-Z` 第 2 次整盘重读时 120s
/// 无进度（`CD_READ_STALL`），同一驱动单遍读取正常；因此需要显式关闭多遍重复读。
/// `1` 仍非法（`-Z 1` 不构成一致性校验）。
pub const CD_REPEAT_RIPS_DISABLED: u8 = 0;
/// R96：自动重抓轮的降速目标（cyanrip `-S 8`；仅当后端支持读速度时生效）。
pub const CD_RETRY_READ_SPEED: u16 = 8;

/// R134：读盘停滞判定默认阈值（秒；0 = 关闭）。真机 R134 复现：cyanrip 在最后一轨
/// 剩 ~60–69 帧时 100% CPU 忙循环、无 I/O、无进度，取消正常——必须靠「无进度超时」
/// 才能从外部有界终止。可用 `BLUSHIFT_CD_STALL_TIMEOUT_SECS` 覆盖。
pub const CD_READ_STALL_TIMEOUT_SECS: u64 = 120;
/// R134：单次读盘总时长上限默认值（秒；0 = 关闭）。仅作终止兜底（80min CD 在
/// 0.4× 实时下也远小于 6h）。可用 `BLUSHIFT_CD_READ_TOTAL_TIMEOUT_SECS` 覆盖。
pub const CD_READ_TOTAL_TIMEOUT_SECS: u64 = 6 * 60 * 60;

/// R95：单次读盘尝试的记录（成功/失败都记；供结果 DTO、事件与告警使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadAttemptReport {
    /// 尝试序号（1 起）。
    pub attempt: u8,
    /// 重抓轮次（0 = 首轮；1.. = 自动重抓第 N 轮）。
    pub retry_round: u8,
    /// 本轮失败分类（`None` = 本轮无读错误）；值如 `readError` / `deviceBusy`。
    pub error_kind: Option<&'static str>,
    /// 该错误是否可继续自动重试（`error_kind` 存在时有意义）。
    pub retryable: bool,
    /// 后端报告的读错误详情；精确位置和估算位置分开保存。
    read_failure: Option<Box<ReadFailure>>,
    /// 本轮读到/报告的错误数（0 = 未报告）。
    pub errors: u32,
    /// 本轮结果摘要（成功写「通过」；失败附后端错误摘要，已截断）。
    pub message: String,
}

/// R95：失败时附带的检索/重试元信息（命令层映射到错误 DTO，前端可展示/复制）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipRetryInfo {
    /// 已尝试的读盘次数（1 = 只读了一次）。
    pub attempts: u8,
    /// 失败分类（`readError` / `deviceBusy` / `cancelled` / …）。
    pub error_kind: String,
    /// 该失败分类是否可自动重试（供 UI 提示「可重试/不可重试」）。
    pub retryable: bool,
}

/// R99：实验性 CTDB 云端纠错请求（后端仅显式请求才执行；UI R104 起默认开启 +
/// 一次性持久风险确认）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CtdbRepairRequest {
    /// 设置开关（后端缺省 `false`；UI R104 起默认开启）。
    pub enabled: bool,
    /// 用户风险确认（UI 一次性持久确认；后端不代替用户确认）。
    pub confirmed: bool,
    /// 是否允许 confidence < 2 的条目（默认 `false`）。
    pub allow_low_confidence: bool,
}

impl RipRequest {
    /// 校验请求（在探测/读盘之前快速失败）。
    pub fn validate(&self) -> Result<(), RipError> {
        // Linux 光驱槽位 `'0'..='9'` / `'a'..='z'`（`/dev/sr0`..`/dev/sr35`）与 Windows
        // 盘符 `'A'..='Z'` 共用 `drive_letter`；大写字母在 Linux 上仅用于跨平台 mock/
        // Windows 盘符兼容，**不得**把数字/小写槽位当成非法盘符。
        #[cfg(target_os = "linux")]
        let drive_accepted = blushift_core::linux_sys::sr_index_from_slot(self.drive_letter)
            .is_some()
            || self.drive_letter.is_ascii_uppercase();
        #[cfg(not(target_os = "linux"))]
        let drive_accepted = self.drive_letter.is_ascii_alphabetic();
        if !drive_accepted {
            #[cfg(target_os = "linux")]
            let accepted = "只接受 Linux 槽位 0-9 / a-z 或大写 A-Z（如 \"0\"、\"a\"）";
            #[cfg(not(target_os = "linux"))]
            let accepted = "只接受 A-Z 字母（前端应传大写，如 \"E\"）";
            return Err(RipError::new(
                "CD_INVALID_DRIVE",
                format!("非法盘符 {:?}：{accepted}", self.drive_letter),
            ));
        }
        if !self.output_dir.is_absolute() {
            return Err(RipError::new(
                "CD_OUTPUT_DIR_INVALID",
                format!(
                    "输出目录必须是绝对路径（收到 {}）",
                    self.output_dir.display()
                ),
            ));
        }
        if !self.whole_image && !self.split_tracks {
            return Err(RipError::new(
                "CD_INVALID_OPTIONS",
                "至少选择一种输出格式：整轨 FLAC 或分轨 FLAC（可同时勾选）",
            ));
        }
        if self.flac_level > encoder::MAX_COMPRESSION_LEVEL {
            return Err(RipError::new(
                "CD_INVALID_OPTIONS",
                format!(
                    "FLAC 压缩级别 {} 非法（只支持 0..={}）",
                    self.flac_level,
                    encoder::MAX_COMPRESSION_LEVEL
                ),
            ));
        }
        if self.parallel_jobs == 0 {
            return Err(RipError::new(
                "CD_INVALID_OPTIONS",
                "分轨并发数必须 ≥ 1（编码器会按 2..=4 钳制）",
            ));
        }
        // R95：读盘重试设置范围（前端已校验；后端兜底拒绝非法值，绝不静默接受）。
        if !(CD_PARANOIA_LEVEL_MIN..=CD_PARANOIA_LEVEL_MAX).contains(&self.paranoia_level) {
            return Err(RipError::new(
                "CD_INVALID_OPTIONS",
                format!(
                    "paranoid 级别 {} 非法（只支持 {}..={}）",
                    self.paranoia_level, CD_PARANOIA_LEVEL_MIN, CD_PARANOIA_LEVEL_MAX
                ),
            ));
        }
        if !(CD_MAX_RETRIES_MIN..=CD_MAX_RETRIES_MAX).contains(&self.max_retries) {
            return Err(RipError::new(
                "CD_INVALID_OPTIONS",
                format!(
                    "paranoia 验证轮次（-r）{} 非法（只支持 {}..={}；检查粒度为 5 的倍数）",
                    self.max_retries, CD_MAX_RETRIES_MIN, CD_MAX_RETRIES_MAX
                ),
            ));
        }
        // R96/R225：`0` = 禁用 `-Z`（单遍读取）是正常字段；`1` 与越界值一律拒绝
        // （不静默钳制/降级，避免用户以为设置已生效）。
        if self.repeat_rips != CD_REPEAT_RIPS_DISABLED
            && !(CD_REPEAT_RIPS_MIN..=CD_REPEAT_RIPS_MAX).contains(&self.repeat_rips)
        {
            return Err(RipError::new(
                "CD_INVALID_OPTIONS",
                format!(
                    "整轨重复校验次数（-Z）{} 非法（只支持 0（关闭 -Z、单遍读取）或 {}..={}）",
                    self.repeat_rips, CD_REPEAT_RIPS_MIN, CD_REPEAT_RIPS_MAX
                ),
            ));
        }
        // M2/F4：cyanrip 的 `-Z N` 需要至少 N+1 轮验证读取；`-r` 低于该下限时
        // 不再硬拒绝（旧预设兼容性），而是在 `run_rip` 里由 `read_settings` 自动
        // 提升到 `repeat_rips + 1` 并写显式 warning（绝不静默）。
        if self.max_retry_rounds > CD_MAX_RETRY_ROUNDS {
            return Err(RipError::new(
                "CD_INVALID_OPTIONS",
                format!(
                    "整盘重抓轮数 {} 非法（只支持 0..={}，绝不无限重试）",
                    self.max_retry_rounds, CD_MAX_RETRY_ROUNDS
                ),
            ));
        }
        // R99：实验性 CTDB 云端纠错必须建立在 CTDB verify 之上，且必须显式二次确认。
        if let Some(repair) = &self.ctdb_repair {
            if repair.enabled {
                if !self.ctdb {
                    return Err(RipError::new(
                        "CD_INVALID_OPTIONS",
                        "启用 CTDB 云端纠错前必须同时启用 CTDB verify",
                    ));
                }
                if !repair.confirmed {
                    return Err(RipError::new(
                        "CD_CTDB_REPAIR_DISABLED",
                        "CTDB 云端纠错需要用户风险确认（confirmed=false 时拒绝启动）",
                    ));
                }
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for track in &self.metadata.tracks {
            if !(1..=99).contains(&track.number) {
                return Err(RipError::new(
                    "CD_INVALID_METADATA",
                    format!("元数据轨道号 {} 非法（只接受 1..=99）", track.number),
                ));
            }
            if !seen.insert(track.number) {
                return Err(RipError::new(
                    "CD_INVALID_METADATA",
                    format!("元数据轨道号 {} 重复", track.number),
                ));
            }
        }
        Ok(())
    }
}

/// 稳定错误（`[CODE] 中文说明`；命令层直接 reject 该字符串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipError {
    /// 稳定错误码（大写 ASCII，如 `CD_NO_DISC` / `CD_RIP_BUSY`）。
    pub code: &'static str,
    /// 中文说明。
    pub message: String,
    /// R95：读盘重试元信息（非读盘失败为 `None`；命令层映射到错误 DTO）。
    pub retry: Option<RipRetryInfo>,
    /// R134：读盘停滞诊断（`CD_READ_STALL` 时携带；命令层映射到错误 DTO）。
    pub stall: Option<ReadStall>,
}

impl RipError {
    /// 构造错误。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry: None,
            stall: None,
        }
    }

    /// R134：附加读盘停滞诊断（仅 `CD_READ_STALL` 使用）。
    pub fn with_stall(mut self, stall: Option<ReadStall>) -> Self {
        self.stall = stall;
        self
    }

    /// R95：附加读盘重试元信息（已尝试次数 / 错误分类 / 是否可重试）。
    pub fn with_retry_info(mut self, retry: RipRetryInfo) -> Self {
        self.retry = Some(retry);
        self
    }

    /// 用户取消。
    pub fn cancelled() -> Self {
        Self::new("CD_CANCELLED", "抓轨已取消（已清理 staging 与临时产物）")
    }

    /// 返回给前端的 `[CODE] 中文说明` 字符串。
    pub fn to_command_error(&self) -> String {
        format!("[{}] {}", self.code, self.message)
    }
}

impl fmt::Display for RipError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for RipError {}

/// 外部工具路径（cyanrip / flac / DriveOffsets.bin）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPaths {
    /// `cyanrip.exe`（读盘后端）。
    pub cyanrip: Option<PathBuf>,
    /// `flac.exe`（编码器）。
    pub flac: Option<PathBuf>,
    /// 官方 `DriveOffsets.bin` 快照（可选；缺失时读偏移回退 0 并明确标注）。
    pub offsets: Option<PathBuf>,
}

/// 读盘后端工厂（生产 = cyanrip；单测 = fake backend，不启动进程）。
pub trait RipBackendFactory: Send + Sync {
    /// 创建一次抓轨用的后端实例（每次抓轨一个，抓完即弃）。
    fn create(&self) -> Result<Box<dyn RippingBackend>, RipError>;

    /// R125：带任务身份（光驱/jobId）创建后端——生产实现把 cyanrip 子进程登记到 R126
    /// 自有子进程注册表，供按盘 preflight 精确清理。默认实现忽略上下文（兼容既有 fake）。
    fn create_for(&self, drive: char, job_id: &str) -> Result<Box<dyn RippingBackend>, RipError> {
        let _ = (drive, job_id);
        self.create()
    }
}

/// FLAC 编码器工厂（生产 = Xiph flac.exe；单测 = fake encoder）。
pub trait EncoderFactory: Send + Sync {
    /// 创建编码器实例。
    fn create(&self) -> Result<Box<dyn FlacEncoder>, RipError>;
}

/// 生产读盘后端工厂（cyanrip 外部进程）。
pub struct CyanripBackendFactory {
    /// `cyanrip.exe` 路径。
    pub executable: PathBuf,
}

impl RipBackendFactory for CyanripBackendFactory {
    fn create(&self) -> Result<Box<dyn RippingBackend>, RipError> {
        Ok(Box::new(crate::cd::cyanrip::CyanripBackend::new(
            self.executable.clone(),
        )))
    }

    fn create_for(&self, drive: char, job_id: &str) -> Result<Box<dyn RippingBackend>, RipError> {
        Ok(Box::new(
            crate::cd::cyanrip::CyanripBackend::new(self.executable.clone()).with_owned_child(
                Some(drive),
                crate::child_registry::ChildKind::CdRip,
                Some(job_id.to_string()),
            ),
        ))
    }
}

/// 生产编码器工厂（Xiph `flac.exe`，stdin raw PCM）。
pub struct XiphEncoderFactory {
    /// 编码器配置（可执行文件、级别、并发、verify）。
    pub config: FlacEncoderConfig,
}

impl EncoderFactory for XiphEncoderFactory {
    fn create(&self) -> Result<Box<dyn FlacEncoder>, RipError> {
        Ok(Box::new(XiphFlacEncoder::new(self.config.clone())))
    }
}

/// 在线校验开关（抓轨阶段只做 AR/CTDB；MB/封面由 `cd_lookup_metadata` 负责）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnlineRequest {
    /// 查询 AccurateRip。
    pub accurate_rip: bool,
    /// 查询 MusicBrainz（抓轨阶段通常 false）。
    pub musicbrainz: bool,
    /// 下载封面（抓轨阶段通常 false，封面由元数据查询缓存）。
    pub cover_art: bool,
}

/// CTDB 校验结果 + 过期库缓存回退信息。
#[derive(Debug, Clone)]
pub struct CtdbCheck {
    /// CTDB 校验结论（本地镜像/CRC 总是本次真实计算）。
    pub verdict: CtdbVerdict,
    /// CTDB 数据库响应来自**网络失败后回退的过期缓存**时的缓存年龄；
    /// `Some` 表示调用方必须把它写入 warnings/log（数据可能过期）。
    pub stale_fallback_age: Option<Duration>,
}

/// 在线校验抽象（生产 = [`LiveOnlineChecks`]；单测 = mock，不联网）。
pub trait OnlineChecks: Send + Sync {
    /// AR + MB（+封面）查询；失败项由实现返回相应状态，**不得 panic/返回 Err**。
    ///
    /// `is_cancelled`：抓轨取消检查闭包；传入在线子查询后，取消时立即返回
    /// 「未校验」状态（不再发请求），抓轨可快速收尾（R85 W3）。
    fn check_disc(
        &self,
        toc: &Toc,
        track_crcs: &[ArChecksums],
        request: &OnlineRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> DiscOnlineReport;

    /// CTDB verify（整盘镜像；只校验不修复）。`is_cancelled` 同上。
    fn verify_ctdb(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        is_cancelled: &dyn Fn() -> bool,
    ) -> CtdbCheck;

    /// R99：实验性 CTDB parity 云端纠错（v1：offset=0 / 整盘镜像；**不写盘**）。
    ///
    /// 返回失败/取消/不适用时 `patched_image_pcm` 必须为 `None`；实现不得
    /// 伪造成功，也不得在复核失败时返回 patched 数据。
    fn repair_ctdb(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        options: &CtdbRepairOptions,
        is_cancelled: &dyn Fn() -> bool,
    ) -> CtdbRepairOutcome;
}

/// 生产在线校验（复用 `cd::online::OnlineClient`；网络失败只影响状态字段）。
pub struct LiveOnlineChecks {
    /// 在线客户端（ureq 传输层 + 系统时钟 + 内存缓存）。
    pub client: OnlineClient,
}

impl OnlineChecks for LiveOnlineChecks {
    fn check_disc(
        &self,
        toc: &Toc,
        track_crcs: &[ArChecksums],
        request: &OnlineRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> DiscOnlineReport {
        let options = OnlineCheckOptions {
            include_accurate_rip: request.accurate_rip,
            include_musicbrainz: request.musicbrainz,
            fetch_cover_art: request.cover_art,
            cover_release_mbid: None,
        };
        self.client
            .check_disc_online_with_cancel(toc, track_crcs, &options, is_cancelled)
    }

    fn verify_ctdb(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        is_cancelled: &dyn Fn() -> bool,
    ) -> CtdbCheck {
        // 与 `check_disc_online_with_cancel` 相同的总时限语义。
        let deadline = Instant::now().checked_add(self.client.config().check_budget);
        let gate = HttpGate::new(is_cancelled, deadline);
        let (verdict, stale_fallback_age) = self.client.verify_ctdb_with(toc, image_pcm, &gate);
        CtdbCheck {
            verdict,
            stale_fallback_age,
        }
    }

    fn repair_ctdb(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        options: &CtdbRepairOptions,
        is_cancelled: &dyn Fn() -> bool,
    ) -> CtdbRepairOutcome {
        // parity 网络阶段有独立总预算（与 verify 的 90s 预算分开；默认 60s）。
        let deadline = Instant::now().checked_add(options.network_budget);
        let gate = HttpGate::new(is_cancelled, deadline);
        self.client
            .ctdb()
            .repair_with(toc, image_pcm, options, &gate)
    }
}

/// 编排依赖（全部可注入；`run_rip` 不触碰真实设备/网络/工具）。
pub struct RipDeps<'a> {
    /// TOC/驱动身份探测后端。
    pub probe: &'a dyn CdProbeBackend,
    /// 读盘后端工厂。
    pub backend_factory: &'a dyn RipBackendFactory,
    /// 编码器工厂。
    pub encoder_factory: &'a dyn EncoderFactory,
    /// 在线校验。
    pub online: &'a dyn OnlineChecks,
    /// 官方偏移表（可选；缺失时回退 0 并记录 warning）。
    pub offsets: Option<&'a DriveOffsetTable>,
    /// R94：已保存的读偏移校准/手动确认记录（可选；`None` = 无校准）。
    pub calibration: Option<&'a CalibrationStore>,
    /// 额外 warnings 前缀（如“无 Job 兜底”由命令层传入）。
    pub extra_warnings: Vec<String>,
}

/// 读偏移解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetResolution {
    /// 读偏移（samples）。
    pub offset: i32,
    /// 来源（写 log）。
    pub source: OffsetSource,
    /// 官方表提交次数（自动匹配时）。
    pub submissions: Option<u32>,
    /// 命中的官方表名称（自动匹配时）。
    pub matched_name: Option<String>,
    /// 偏移是否经官方表验证（R93：`false` = 手动覆盖/默认 0 → AR/CTDB mismatch
    /// 不能判定「校验不通过」，结论不可靠）。
    ///
    /// R94：AR 参考盘校准记录同样视为已验证（驱动读偏移已通过 AR 数据校准）；
    /// 手动确认记录为未验证。
    pub verified: bool,
    /// 偏移表来源（R93：bundled/userTable/imported/autoSynced/manual；非表命中 `None`）。
    pub table_origin: Option<OffsetTableOrigin>,
    /// 偏移表记录数（官方表命中时）。
    pub table_records: Option<usize>,
    /// 偏移表快照日期（sidecar；未知 `None`）。
    pub table_date: Option<String>,
    /// R94：校准/手动确认信息（写 log/结果；无校准记录时 `None`）。
    ///
    /// 来源优先级：AR 校准记录 `verified = true`（`verified` 字段同步为 true）；
    /// 手动确认 `verified = false`（`verified` 字段同步为 false，AR/CTDB mismatch
    /// 走 R93 的「校验结论不可靠」降级）。
    pub calibration: Option<OffsetCalibrationInfo>,
}

impl OffsetResolution {
    /// 偏移来源的一行摘要（log/warnings/结果页共用）。
    pub fn describe(&self) -> String {
        let origin = match self.table_origin {
            Some(origin) => format!("表来源：{}", origin.label()),
            None => "无官方表来源".to_string(),
        };
        let table = match (self.table_records, self.table_date.as_deref()) {
            (Some(records), Some(date)) => format!("，{records} 条记录，快照 {date}"),
            (Some(records), None) => format!("，{records} 条记录"),
            _ => String::new(),
        };
        let calibration = self
            .calibration
            .as_ref()
            .map(|info| format!("；{}", info.summary_line()))
            .unwrap_or_default();
        format!(
            "{:+}（{}；{origin}{table}；{}{calibration}）",
            self.offset,
            self.source.label(),
            if self.verified {
                "已验证"
            } else {
                "未验证——校验结论不可靠"
            }
        )
    }
}

/// 读偏移未验证时的统一警示文案（R93 C）。
pub const OFFSET_UNVERIFIED_WARNING: &str = "读偏移未验证（手动覆盖/默认 0 或缺少官方表）：\
     AccurateRip/CTDB 不匹配不能判定为“校验不通过”，校验结论不可靠";

/// R111：大读偏移（绝对值 > 587 samples）的「末轨末尾可能静音」提示阈值。
///
/// 语义（R111 已核实，**不是**「libcdio 读错位风险」）：
/// - 587 = 588 − 1 只是 **cd-paranoia 命令行** `--sample-offset` 的 span/TOC 校验
///   边界（正偏移 ≥588 时把 TOC 扇区 +1 导致 span 校验 `exit(1)`，libcdio-paranoia
///   #14，2024-02 已修 / 10.2+2.0.2 起）；本产品经 cyanrip 子进程抓轨，其 `-s` 是
///   **应用层读窗口平移**，不走该 CLI 路径，因此该缺陷**不影响本产品**；
/// - 对 cyanrip `-s`：前 N−1 轨逐字节正确；末轨末尾最多 |offset| sample-pair 在
///   **未启用 `-O` lead-out overread** 时可能是静音（+667 ≈ 15.12 ms）。AR v1/v2
///   与 frame450 不受影响（首/末轨各跳过 5 扇区 = 2940 pairs > 常见大偏移）；
/// - 该提示只用于「如实告知末轨边缘可能非真样本」，不能作为「大偏移会读错位」的
///   依据，也不能仅凭它把 AR/CTDB mismatch 判为坏 rip（需先复核偏移/盘面）。
pub const LARGE_OFFSET_TAIL_SILENCE_THRESHOLD: i32 = 587;

/// R103：AR 无匹配时的 offset 报告文案（CUETools `Offsetted by N` 语义）。
///
/// 本产品**没有实现** AR 偏移搜索（CUETools 会在 ±2939 samples 内逐轨匹配并列出
/// 「Offsetted by N」）；当读偏移未验证时，当前偏移无匹配不能作为「抓轨错误/坏 rip」
/// 的证据。返回 `None` = 无需提示（偏移已验证或 AR 未给出 mismatch 结论）。
pub fn ar_offset_report_warning(status: ArStatus, offset_verified: bool) -> Option<String> {
    if offset_verified || !matches!(status, ArStatus::NotVerified | ArStatus::Partial) {
        return None;
    }
    Some(
        "AccurateRip 无匹配：未执行 CUETools 式「Offsetted by N」偏移搜索\
         （搜索范围 ±2939 samples）——读偏移未验证时数据库可能在另一个偏移命中，\
         不能据此判定抓轨错误/坏 rip"
            .to_string(),
    )
}

/// R111：读偏移绝对值 > 587 时的盘缘静音提示（`None` = 无需提示）。
///
/// 方向必须与偏移代数一致（`A[k] = R[k + d]`）：
/// - `offset > 0`（如 Pioneer +667）读取源位置更靠后的样本，末轨末尾会读进
///   lead-out（盘尾）→ 未启用 `-O` 时静音补在**末轨末尾**；
/// - `offset < 0`（如 -48）读取源位置更靠前的样本，Track 01 开头会读进
///   lead-in（盘首）→ 未启用 `-O` 时静音补在**首轨开头**。
///
/// 文案已按 R111 调查结论修正（libcdio-paranoia #14 只影响 cd-paranoia CLI，
/// 不影响 cyanrip 应用层 `-s`；AR/frame450 不受影响；未验证前不要声称已解决）。
pub fn large_offset_tail_silence_warning(offset: i32) -> Option<String> {
    (offset.unsigned_abs() > LARGE_OFFSET_TAIL_SILENCE_THRESHOLD.unsigned_abs()).then(|| {
        let pairs = offset.unsigned_abs();
        let millis = f64::from(pairs) / 44.1;
        // 正偏移缺的是盘尾（lead-out）样本；负偏移缺的是盘首（lead-in）样本。
        let (edge, direction) = if offset > 0 {
            ("末轨末尾", "lead-out（盘尾）")
        } else {
            ("首轨开头", "lead-in（盘首）")
        };
        format!(
            "读偏移 {offset:+} 的绝对值超过 {LARGE_OFFSET_TAIL_SILENCE_THRESHOLD} samples：\
             大偏移时相邻轨内容仍逐字节正确，仅{edge}最多 {pairs} samples（约 {millis:.1} ms）\
             在未启用 {direction} 方向 overread（`-O`）时可能为静音；\
             AR v1/v2 与 frame450 不受影响。\
             如遇 AR/CTDB 校验不一致，请先复核偏移值与盘面，不要只归因于读取偏移。"
        )
    })
}

/// R226：默认关闭 `-O`（lead-in/lead-out overread）时写入 warnings/结果页的如实说明。
///
/// 不静默：明确「按读偏移方向在盘首/盘尾最多 |offset| samples 以静音补齐（EAC
/// 默认行为）」「AR v1/v2 与 CTDBID 不受影响」以及显式开启方式
/// （[`crate::cd::backend::CD_OVERREAD_ENV`]）。仅在 offset 非 0（确有缺失样本）时写入。
///
/// 方向与 [`large_offset_tail_silence_warning`] 一致：正偏移缺 lead-out（盘尾）、
/// 负偏移缺 lead-in（盘首）。
pub fn cd_overread_disabled_warning(read_offset: i32) -> String {
    let millis = f64::from(read_offset.unsigned_abs()) / 44.1;
    let (edge, direction) = if read_offset > 0 {
        ("末轨末尾", "lead-out（盘尾）")
    } else {
        ("首轨开头", "lead-in（盘首）")
    };
    format!(
        "[CD_OVERREAD_DISABLED] 读盘默认未启用 cyanrip -O（lead-in/lead-out overread）：\
         避免不支持 overread 的驱动（如 ASUS USB）在盘首/盘尾忙等卡死；\
         {edge}最多 {} samples（当前 offset={read_offset:+}，约 {millis:.1} ms）\
         在 {direction} 方向以静音补齐（EAC 默认补静音行为；AR v1/v2 与 CTDBID 不受影响）。\
         需要逐位 overread 时可设环境变量 {} 后重试。",
        read_offset.unsigned_abs(),
        crate::cd::backend::CD_OVERREAD_ENV
    )
}

/// 解析读偏移（兼容入口：无已保存校准记录）。
///
/// 优先级：用户本次显式覆盖 > 官方表自动匹配 > 0（未验证，明确 warning）。
/// 需要已保存校准记录时用 [`resolve_offset_with_calibration`]。
pub fn resolve_offset(
    table: Option<&DriveOffsetTable>,
    identity: Option<&DriveIdentity>,
    override_value: Option<i32>,
    warnings: &mut Vec<String>,
) -> OffsetResolution {
    resolve_offset_with_calibration(table, identity, override_value, '?', None, warnings)
}

/// 由持久化记录构造偏移解析结果（R94/R113/R114 共用）。
///
/// R114：来源映射沿用 log 口径——AR/EAC 校准记录 = `DriveCalibration`；
/// 手动确认记录 = `UserOverride`（未验证）。
fn resolution_from_calibration_record(record: &CalibrationRecord) -> OffsetResolution {
    let info = OffsetCalibrationInfo::from_record(record);
    let source = match record.origin {
        OffsetOrigin::ManualConfirmation => OffsetSource::UserOverride,
        OffsetOrigin::AccurateRipCalibration | OffsetOrigin::EacReferenceDiscCalibration => {
            OffsetSource::DriveCalibration
        }
    };
    OffsetResolution {
        offset: record.offset,
        source,
        submissions: None,
        matched_name: None,
        verified: record.verified && !record.tentative,
        table_origin: None,
        table_records: None,
        table_date: None,
        calibration: Some(info),
    }
}

/// 回退 0 的解析结果（未验证；caller 负责写 warning）。
fn default_zero_resolution(warnings: &mut Vec<String>) -> OffsetResolution {
    warnings.push(OFFSET_UNVERIFIED_WARNING.to_string());
    OffsetResolution {
        offset: 0,
        source: OffsetSource::DefaultZero,
        submissions: None,
        matched_name: None,
        verified: false,
        table_origin: None,
        table_records: None,
        table_date: None,
        calibration: None,
    }
}

/// 解析读偏移（R114：按用户确定的优先级链解析；R93 表来源语义保持）。
///
/// 优先级（用户确定，不猜测、不静默）：
/// 1. 用户**本次显式覆盖**（抓轨页手动输入）> 一切；标记未验证；
/// 2. **官方 DriveOffsets 表精确匹配**（默认最高自动置信度；不联网/不读盘）；
/// 3. 已落盘的**已验证校准缓存**（同驱动：AR 已验证 / EAC 已交叉验证）；
/// 4. AR 云端自动校准（由 `cd_auto_calibrate` 执行，抓轨层不触发）；
/// 5. EAC 911 参考盘离线校准（tentative 只展示，**不自动采用**）；
/// 6. 已保存的手动确认（采用且标记未验证）/ 同厂商模糊建议（需确认）；
/// 7. 回退 0（`DefaultZero`，明确 warning）。
///
/// 冲突检测（R114）：官方表与已验证缓存数值不一致 → **都不自动采用** + warning；
/// AR 与 EAC 已验证缓存互相冲突 → 两者都不采用（继续按更低优先级解析）。
///
/// R93 集成点：表来源/快照元数据经 `KnownOffsetTableEvidence` 透传；`verified`
/// 语义保持（未验证时 AR/CTDB mismatch 不得判定「校验不通过」）。
pub fn resolve_offset_with_calibration(
    table: Option<&DriveOffsetTable>,
    identity: Option<&DriveIdentity>,
    override_value: Option<i32>,
    drive: char,
    calibration: Option<&CalibrationStore>,
    warnings: &mut Vec<String>,
) -> OffsetResolution {
    let resolved = resolve_known_offset(&KnownOffsetInput {
        drive,
        identity,
        override_value,
        table,
        store: calibration,
    });
    warnings.extend(resolved.warnings.iter().cloned());
    if !resolved.adopted {
        return default_zero_resolution(warnings);
    }
    let table_fields = |evidence: &KnownOffsetTableEvidence| {
        (
            Some(evidence.submissions),
            Some(evidence.matched_name.clone()),
            Some(evidence.table_origin),
            Some(evidence.table_records),
            evidence.table_date.clone(),
        )
    };
    match resolved.source {
        KnownOffsetSource::UserOverride => OffsetResolution {
            offset: resolved.offset,
            source: OffsetSource::UserOverride,
            submissions: None,
            matched_name: None,
            verified: false,
            table_origin: None,
            table_records: None,
            table_date: None,
            calibration: None,
        },
        KnownOffsetSource::DriveOffsetsTable => {
            let (submissions, matched_name, table_origin, table_records, table_date) = resolved
                .table
                .as_ref()
                .map(table_fields)
                .unwrap_or((None, None, None, None, None));
            OffsetResolution {
                offset: resolved.offset,
                source: OffsetSource::AccurateRipTable,
                submissions,
                matched_name,
                verified: true,
                table_origin,
                table_records,
                table_date,
                calibration: None,
            }
        }
        KnownOffsetSource::SavedCalibration | KnownOffsetSource::ManualConfirmation => resolved
            .record
            .as_ref()
            .map(resolution_from_calibration_record)
            .unwrap_or_else(|| default_zero_resolution(warnings)),
        // AR 云端/EAC 参考盘实时校准不在抓轨层触发；tentative 缓存不自动采用。
        KnownOffsetSource::AccurateRip
        | KnownOffsetSource::EacReference
        | KnownOffsetSource::ManualSuggestion
        | KnownOffsetSource::DefaultZero => default_zero_resolution(warnings),
    }
}

/// 定位官方 `DriveOffsets.bin`（只读文件元数据）。
///
/// 顺序：`BLUSHIFT_DRIVEOFFSETS`（绝对路径且存在）→ 用户态 deps 根 →
/// `%LOCALAPPDATA%\Blushift\data` → 便携 `<exe>\data` → 便携 deps 根 →
/// （仅 `allow_dev_hint` 时）仓库 `research/tmp/DriveOffsets.bin` 开发夹具。
pub fn locate_offsets_table(env: &ProbeEnv, allow_dev_hint: bool) -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("BLUSHIFT_DRIVEOFFSETS") {
        let path = PathBuf::from(raw);
        if path.is_absolute() && path.is_file() {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    if let Some(deps_root) = env.deps_root() {
        candidates.push(deps_root.join("DriveOffsets.bin"));
    }
    for dir in env.data_dirs() {
        candidates.push(dir.join("DriveOffsets.bin"));
    }
    candidates.push(env.portable_deps_root().join("DriveOffsets.bin"));
    if allow_dev_hint {
        if let Some(hint) = dev_offsets_hint() {
            candidates.push(hint);
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// 开发期偏移表夹具（仅 debug 构建；只计算路径，不扫描目录）。
fn dev_offsets_hint() -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest.parent()?.parent()?;
    let path = workspace
        .join("research")
        .join("tmp")
        .join("DriveOffsets.bin");
    path.is_file().then_some(path)
}

/// 按路径推断偏移表来源（R93；sidecar 元数据会覆盖该推断）。
fn infer_offset_origin(env: &ProbeEnv, path: &Path) -> OffsetTableOrigin {
    if let Some(raw) = std::env::var_os("BLUSHIFT_DRIVEOFFSETS") {
        if PathBuf::from(raw) == path {
            return OffsetTableOrigin::Manual;
        }
    }
    let portable = env.portable_deps_root().join("DriveOffsets.bin");
    if path == portable {
        return OffsetTableOrigin::Bundled;
    }
    // 内置快照还会被开发期/便携布局放在 `<exe>/data` 下。
    if path.starts_with(env.portable_data_dir()) {
        return OffsetTableOrigin::Bundled;
    }
    OffsetTableOrigin::UserTable
}

/// 定位并加载偏移表（含来源/记录数/快照日期/备份；R93）。
///
/// 供命令层/结果页使用：先按 [`locate_offsets_table`] 的候选顺序找文件，再读
/// sidecar（自动同步/导入写入）确定真实来源；sidecar 缺失时按路径推断。
pub fn locate_and_load_offset_table(
    env: &ProbeEnv,
    allow_dev_hint: bool,
) -> Option<LoadedOffsetTable> {
    let path = locate_offsets_table(env, allow_dev_hint)?;
    load_offset_table_view(env, &path)
}

/// 从已知路径加载偏移表视图（命令层在工具解析阶段已定位路径时使用）。
pub fn load_offset_table_view(env: &ProbeEnv, path: &Path) -> Option<LoadedOffsetTable> {
    let fallback = infer_offset_origin(env, path);
    match crate::cd::offsets::load_table_with_meta(path, fallback) {
        Ok(loaded) => Some(loaded),
        Err(error) => {
            eprintln!(
                "[cd][warn] 读取 DriveOffsets.bin 失败（{}）：{error}；读偏移自动匹配不可用",
                path.display()
            );
            None
        }
    }
}

/// 抓轨结果（命令层映射成结果 DTO；不含 Tauri 类型）。
#[derive(Debug, Clone)]
pub struct RipReport {
    /// 盘符（大写）。
    pub drive_letter: char,
    /// 本次使用的 TOC（探测得到的权威口径）。
    pub toc: Toc,
    /// 光驱身份（读取失败为 `None`）。
    pub identity: Option<DriveIdentity>,
    /// 实际读偏移（samples）。
    pub read_offset: i32,
    /// 偏移来源。
    pub offset_source: OffsetSource,
    /// 官方表提交次数（自动匹配时）。
    pub offset_submissions: Option<u32>,
    /// 命中的官方表名称。
    pub offset_matched_name: Option<String>,
    /// 偏移是否经官方表/校准验证（R93：未验证时 AR/CTDB mismatch 不能判「校验不通过」）。
    pub offset_verified: bool,
    /// 偏移表来源（R93：bundled/userTable/imported/autoSynced/manual）。
    pub offset_table_origin: Option<OffsetTableOrigin>,
    /// 偏移表记录数（R93）。
    pub offset_table_records: Option<usize>,
    /// 偏移表快照日期（R93）。
    pub offset_table_date: Option<String>,
    /// R94：校准/手动确认信息（无校准记录为 `None`）。
    pub offset_calibration: Option<OffsetCalibrationInfo>,
    /// HTOA 判定结果。
    pub htoa: HtoaStatus,
    /// HTOA 是否单独输出为 `00 - HTOA.flac`。
    pub htoa_exported: bool,
    /// 解析后的元数据（含逐轨标题）。
    pub metadata: ResolvedMetadata,
    /// 最终输出目录（专辑子目录绝对路径）。
    pub output_dir: PathBuf,
    /// 产物清单（图片/分轨/CUE/封面；log 单独给出路径）。
    pub outputs: Vec<OutputFile>,
    /// 逐轨结果（CRC/错误）。
    pub tracks: Vec<TrackOutput>,
    /// R95：读盘尝试记录（1 条 = 首轮一次通过；多条 = 触发了自动重抓）。
    pub read_attempts: Vec<ReadAttemptReport>,
    /// R134：读盘停滞恢复证据（`Some` = 「停滞 → 关 `-O` 重试成功」；正常为 `None`）。
    ///
    /// 有值时必须同时出现在 `warnings`（`[CD_READ_STALL_FALLBACK]`）与结果 DTO，
    /// 让用户知道末轨末尾 |offset| samples 可能为静音。
    pub read_stall: Option<ReadStallRecovery>,
    /// 在线校验结果（未启用为 `None`）。
    pub online: Option<DiscOnlineReport>,
    /// CTDB 结果（未启用为 `None`）。
    pub ctdb: Option<CtdbVerdict>,
    /// R99/R104：实验性 CTDB 云端纠错报告（未启用/未触发为 `None`；成功时 patched
    /// 整盘 WAV 作为证据单独落盘，**最终 FLAC/CUE/log 由 patched PCM 重新编码**）。
    pub ctdb_repair: Option<CtdbRepairReport>,
    /// R104：最终 FLAC/CUE/log 是否以 **CTDB 修复后 PCM** 编码。
    ///
    /// `true` 时 `ctdb_repair.used_for_encoding` 亦为 `true`；repair 失败/复核失败/
    /// 最终重编码失败都会回退原始读盘 PCM，此时为 `false` 并在 warnings/log 明确。
    pub repair_applied: bool,
    /// R104：最终产物的 PCM 来源：`originalReadPcm` / `ctdbRepairedPcm`。
    pub encoding_source: &'static str,
    /// 文本 log 路径。
    pub log_text_path: Option<PathBuf>,
    /// JSON sidecar 路径。
    pub log_json_path: Option<PathBuf>,
    /// log 摘要行（AR/CTDB/偏移/告警；结果页可直接展示）。
    pub log_summary: Vec<String>,
    /// 非致命告警（读偏移未验证、离线未校验、Job 降级等）。
    pub warnings: Vec<String>,
    /// R128：生成的 `SHA256SUMS.txt` 绝对路径（未生成/关闭/verify 未通过/失败为 `None`）。
    pub manifest_path: Option<PathBuf>,
    /// R128：清单文件条数（FLAC/CUE/log/封面等；未生成 = 0）。
    pub manifest_files: u32,
    /// R128：清单覆盖的字节数（未生成 = 0）。
    pub manifest_bytes: u64,
    /// R128：未生成清单的明确原因（关闭/verify 未通过/取消/哈希失败；已生成 = `None`）。
    pub manifest_skipped_reason: Option<String>,
    /// R128：哈希/写清单失败原因（只 warning；产物不受影响；`None` = 无失败）。
    pub manifest_error: Option<String>,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 解析后的专辑元数据（缺省字段为 `None`，不伪造）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedMetadata {
    /// 专辑标题（请求 > CD-TEXT，可能为空）。
    pub album: Option<String>,
    /// 专辑艺术家（请求 > CD-TEXT）。
    pub album_artist: Option<String>,
    /// 发行日期。
    pub date: Option<String>,
    /// 流派（写 `GENRE` Vorbis Comment 与 `REM GENRE`；来源缺省为 `None`）。
    pub genre: Option<String>,
    /// UPC/EAN。
    pub catalog: Option<String>,
    /// MusicBrainz release MBID。
    pub musicbrainz_album_id: Option<String>,
    /// R100：实际选中的元数据来源（供 EAC log / JSON sidecar / 结果 DTO；`None` 不伪造）。
    pub metadata_source: Option<MetadataSourceLog>,
    /// 逐轨标题/艺术家/ISRC。
    pub tracks: Vec<ResolvedTrack>,
}

/// 解析后的单轨元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTrack {
    /// TOC 轨道号。
    pub number: u8,
    /// 曲名。
    pub title: Option<String>,
    /// 艺术家。
    pub artist: Option<String>,
    /// ISRC。
    pub isrc: Option<String>,
}

/// 单轨抓轨结果（CRC/错误统计）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackOutput {
    /// TOC 轨道号。
    pub number: u8,
    /// 曲名（解析后）。
    pub title: Option<String>,
    /// 输出文件名（分轨时；整轨独享时为 `None`）。
    pub file_name: Option<String>,
    /// EAC 风格 CRC32。
    pub eac_crc: Option<u32>,
    /// AccurateRip v1 CRC。
    pub ar_v1: Option<u32>,
    /// AccurateRip v2 CRC。
    pub ar_v2: Option<u32>,
    /// 光驱读取的未修正错误数。
    pub errors: u32,
    /// 原始 PCM 是否无错误复制。适用性见结果的 `encoding_source`。
    pub copy_ok: bool,
}

/// 产物条目（绝对路径 + 大小 + SHA-256）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputFile {
    /// 产物类型。
    pub kind: OutputKind,
    /// 绝对路径。
    pub path: PathBuf,
    /// 对应 TOC 轨道号（分轨时）。
    pub track_number: Option<u8>,
    /// 字节数。
    pub size_bytes: u64,
    /// SHA-256（十六进制小写；读取失败为 `None`）。
    pub sha256: Option<String>,
}

/// staging 目录守卫：`Drop` 时递归删除（成功/失败/panic 都清理）。
///
/// 提交时把选定产物移出 staging，Drop 清理暂存目录和未采用的 CTDB 编码产物。
struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    /// 在输出根目录下**独占创建**唯一 staging 目录。
    ///
    /// 用 `fs::create_dir`（不是 `create_dir_all`/`exists` 检查）：撞名时返回
    /// `AlreadyExists` 并重试，消除「检查后创建」的 TOCTOU（快速并发时 Windows
    /// 时钟粒度不足以区分两个 staging 目录名）。
    fn create(output_dir: &Path) -> Result<Self, RipError> {
        fs::create_dir_all(output_dir).map_err(|error| {
            RipError::new(
                "CD_OUTPUT_DIR_INVALID",
                format!("创建输出目录失败（{}）：{error}", output_dir.display()),
            )
        })?;
        static NEXT_STAGING: AtomicU64 = AtomicU64::new(0);
        for _ in 0..32 {
            let unique = format!(
                "{}{}-{}-{}",
                STAGING_PREFIX,
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0),
                NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
            );
            let path = output_dir.join(unique);
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(RipError::new(
                        "CD_OUTPUT_DIR_INVALID",
                        format!("创建 staging 目录失败（{}）：{error}", path.display()),
                    ));
                }
            }
        }
        Err(RipError::new(
            "CD_OUTPUT_DIR_INVALID",
            format!(
                "无法创建唯一 staging 目录（{}，连续 32 次撞名）",
                output_dir.display()
            ),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// staging 目录名前缀（命令层/前端可据此识别未提交的残留）。
pub const STAGING_PREFIX: &str = ".blushift-cd-staging-";

// 进度百分比锚点（各阶段起止；保证单调不减）。
const PCT_PROBING: f64 = 2.0;
const PCT_READING_START: f64 = 3.0;
const PCT_READING_END: f64 = 55.0;
const PCT_HTOA: f64 = 57.0;
const PCT_ENCODING_START: f64 = 58.0;
/// 整轨 + 分轨同时启用时，整轨编码收尾 / 分轨编码起点的百分比锚点（进度不倒退）。
const PCT_ENCODING_SPLIT_START: f64 = 68.0;
const PCT_ENCODING_END: f64 = 80.0;
const PCT_VERIFYING_START: f64 = 81.0;
const PCT_VERIFYING_END: f64 = 92.0;
/// R104：repair 成功且复核通过后，以 patched PCM **重新编码最终产物**的进度区间。
///
/// 仍属于 `writing` 阶段（`verifying → writing` 契约顺序不变），且百分比高于
/// `PCT_VERIFYING_END`、低于 `PCT_WRITING`，保证进度单调不回退。
const PCT_REPAIR_REENCODE_START: f64 = 92.2;
const PCT_REPAIR_REENCODE_END: f64 = 93.6;
const PCT_WRITING: f64 = 94.0;
/// R104：最终产物的 PCM 来源（结果 DTO / log / UI 共用稳定字符串）。
pub const CD_ENCODING_SOURCE_ORIGINAL: &str = "originalReadPcm";
/// R104：修复后 PCM 作为最终 FLAC/CUE/log 的编码源。
pub const CD_ENCODING_SOURCE_REPAIRED: &str = "ctdbRepairedPcm";
/// 封面文件大小上限（超过只 warning 跳过，避免把超大图读进内存）。
const MAX_COVER_BYTES: u64 = 16 * 1024 * 1024;

/// 平台感知的盘符/槽位归一化：Linux 槽位（`'0'..='9'` / `'a'..='z'`，如 `'a'` = sr10）
/// **原样保留**；Windows 盘符统一大写（跨平台 mock 传大写字母时两平台一致）。
fn normalize_rip_drive_letter(letter: char) -> char {
    #[cfg(target_os = "linux")]
    {
        if blushift_core::linux_sys::sr_index_from_slot(letter).is_some() {
            return letter;
        }
    }
    letter.to_ascii_uppercase()
}

/// 抓轨主流程（阻塞；命令层在 `spawn_blocking` 内调用）。
///
/// `job_id` 仅用于诊断日志（事件由命令层包装）；失败返回 [`RipError`]（取消也走
/// 该类型，`code = CD_CANCELLED`）。成功返回完整 [`RipReport`]。
pub fn run_rip(
    job_id: &str,
    deps: &RipDeps<'_>,
    request: &RipRequest,
    cancel: &CancelToken,
    progress: ProgressFn<'_>,
) -> Result<RipReport, RipError> {
    let started = Instant::now();
    request.validate()?;
    let letter = normalize_rip_drive_letter(request.drive_letter);
    let mut warnings = deps.extra_warnings.clone();

    // 0) 取消前置检查（命令层可能在排队期间就收到取消）。
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }

    // 1) 探测 TOC / 驱动身份。
    emit(
        progress,
        RipProgress::new(RipPhase::Probing, PCT_PROBING, "探测光盘 TOC"),
    );
    let probe = deps
        .probe
        .probe(letter, &ProbeOptions::default())
        .map_err(probe_error_to_rip)?;
    let toc = probe.toc.clone();
    if toc.audio_track_count() == 0 {
        return Err(RipError::new(
            "CD_NOT_AUDIO",
            "该光盘没有音频轨（不是 Audio CD），无法抓轨",
        ));
    }
    if toc.audio_leadout_lba().is_none() {
        return Err(RipError::new(
            "CD_CUE_FAILED",
            "TOC 缺少尾随数据轨的会话边界证据，无法确定末音频轨的结束位置，无法开始抓轨",
        ));
    }
    let identity = probe.identity.clone();

    // 2) 读偏移解析（用户覆盖 > 已保存校准 > 官方表 > 0 未验证）。
    let offset = resolve_offset_with_calibration(
        deps.offsets,
        identity.as_ref(),
        request.offset_override,
        letter,
        deps.calibration,
        &mut warnings,
    );
    // R111：|offset| > 587 的「末轨末尾可能静音」提示（不是 libcdio 读错位风险；
    // libcdio-paranoia #14 只影响 cd-paranoia CLI，不影响 cyanrip 应用层 `-s`）。
    if let Some(warning) = large_offset_tail_silence_warning(offset.offset) {
        warnings.push(warning);
    }

    // 2.5) 元数据解析与规范化必须在**读盘前**完成：非 13 位 catalog / 非 12 位
    //      ISRC 在这里过滤 + warning，而不是读完整盘后在 CUE 阶段丢 PCM 失败。
    // 音频轨之间夹数据轨（音频/数据/音频）无法用单段音频镜像/CUE 表达：在
    // **读盘前**就拒绝，避免耗时数分钟读完整盘后才在 CUE 阶段报错并丢弃全部 PCM。
    cue::ensure_audio_region_is_contiguous(&toc).map_err(cue_error_to_rip)?;
    let metadata = resolve_metadata(&toc, request, probe.cd_text.as_ref(), &mut warnings);
    // R107：歌词解析在**读盘前**完成（手动导入路径读取失败只 warning，绝不阻断；
    // 未启用时直接 None，不产生任何网络/文件访问）。
    let mut lyrics = resolve_lyrics(&toc, request, &mut warnings);
    let stem = metadata
        .album
        .as_deref()
        .map(encoder::sanitize_file_stem)
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "CD".to_string());
    let disc_ids = collect_disc_ids(&toc);

    // 3) staging（失败/取消自动清理）。
    let staging = StagingDir::create(&request.output_dir)?;

    // 4) 单次读盘（全部音频轨 PCM + HTOA 候选区间）。R95：坏道有界分层重试。
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }
    // 读盘设置与 log 的 read_mode 字段共用同一份定义（见 `read_settings`）。
    let settings = read_settings(
        offset.offset,
        toc.htoa_candidate().is_some(),
        request.paranoia_level,
        request.max_retries,
        request.repeat_rips,
    );
    // F4（P2-4）：`-Z` 需要至少 repeat_rips+1 轮验证读取。旧预设（-r 5 + -Z 5）
    // 不再硬拒绝：`read_settings` 已自动提升到 6，这里必须显式告知用户实际生效值。
    if settings.max_retries > request.max_retries {
        warnings.push(format!(
            "paranoia 验证轮次（-r）{} 低于整轨重复校验 -Z {} 所需下限（repeat_rips + 1）：\
             已自动提升为 -r {}（兼容旧预设）",
            request.max_retries, request.repeat_rips, settings.max_retries
        ));
    }
    // R226：默认关闭 -O（overread）必须如实告知（按偏移方向盘缘可能补静音），不静默；
    // offset=0 时没有缺失样本，不必刷这条 warning（log 仍记录 Overread=No）。
    if !settings.overread_leadin_leadout && offset.offset != 0 {
        warnings.push(cd_overread_disabled_warning(offset.offset));
    }
    let total_frames = total_audio_frames(&toc);
    let mut backend = deps.backend_factory.create_for(letter, job_id)?;
    let device = format!("{letter}:");
    // 尝试次数 = 首轮 + 有界重抓轮次（0..=2；绝不无限循环）。
    let max_attempts = request
        .max_retry_rounds
        .min(CD_MAX_RETRY_ROUNDS)
        .saturating_add(1);
    let mut read_attempts: Vec<ReadAttemptReport> = Vec::new();
    // 轮次间保留「错误最少」的结果（同错误数保留更早一轮；不因重抓丢掉首轮成果）。
    let mut best: Option<(CapturedDisc, u32, ReadSettings)> = None;
    let mut last_error: Option<crate::cd::backend::BackendError> = None;
    for round in 0..max_attempts {
        if cancel.is_cancelled() {
            return Err(RipError::cancelled());
        }
        let attempt = round + 1;
        let attempt_settings = if round == 0 {
            settings.clone()
        } else {
            retry_read_settings(&settings, round)
        };
        let start_message = if round == 0 {
            format!("读取光盘（第 {attempt}/{max_attempts} 次尝试）")
        } else {
            format!(
                "坏道重抓：第 {attempt}/{max_attempts} 次尝试（降速至 {}x，-r {} 验证轮次，-Z {} 重复校验）",
                attempt_settings.read_speed.unwrap_or(0),
                attempt_settings.max_retries,
                attempt_settings.repeat_rips
            )
        };
        emit(
            progress,
            RipProgress::new(RipPhase::Reading, PCT_READING_START, start_message)
                .with_attempt(attempt, max_attempts, round)
                .with_frames(0, total_frames),
        );
        let result = {
            let mut on_progress = |rip: crate::cd::backend::RipProgress| {
                // R134：读盘停滞通知（含即将回退的读参数）→ 立即以带标记的进度事件
                // 透传 UI；不得伪装成普通读盘进度。
                if let Some(stall_seconds) = rip.stall_seconds {
                    let fallback_label = rip.fallback.map(ReadStallFallback::as_str);
                    let fallback_note = rip
                        .fallback
                        .map(|fallback| fallback.description(offset.offset))
                        .unwrap_or_else(|| "未配置自动回退，将如实失败".to_string());
                    emit(
                        progress,
                        RipProgress::new(
                            RipPhase::Reading,
                            PCT_READING_START,
                            format!(
                                "读盘停滞：连续 {stall_seconds}s 无进度增长，已终止 cyanrip；\
                                 {fallback_note}"
                            ),
                        )
                        .with_attempt(attempt, max_attempts, round)
                        .with_error_kind("readStall", true)
                        .with_stall(stall_seconds, fallback_label),
                    );
                    return;
                }
                // R133：跨轨累计已读音频帧（与 percent 同一 done 定义），随事件透传给前端
                // 计算 x / MB/s / ETA（不改变进度主流程）。
                let completed_before = track_frames_before(&toc, rip.track_number);
                let done_frames =
                    completed_before.saturating_add(rip.frames_read.min(rip.frames_total));
                let fraction = if total_frames == 0 {
                    0.0
                } else {
                    (done_frames as f64 / total_frames as f64).clamp(0.0, 1.0)
                };
                let percent = PCT_READING_START + (PCT_READING_END - PCT_READING_START) * fraction;
                let attempt_label = if max_attempts > 1 {
                    format!("第 {attempt}/{max_attempts} 次尝试；")
                } else {
                    String::new()
                };
                emit(
                    progress,
                    RipProgress::new(
                        RipPhase::Reading,
                        percent,
                        format!(
                            "{attempt_label}读取轨道 {}（{}/{} 帧，错误 {}）",
                            rip.track_number, rip.frames_read, rip.frames_total, rip.errors
                        ),
                    )
                    .with_track(rip.track_number)
                    .with_attempt(attempt, max_attempts, round)
                    .with_frames(done_frames, total_frames),
                );
            };
            let cancel_check = || cancel.is_cancelled();
            backend.read_disc(
                &device,
                &toc,
                &attempt_settings,
                &mut on_progress,
                &cancel_check,
            )
        };
        if cancel.is_cancelled() {
            return Err(RipError::cancelled());
        }
        match result {
            Ok(disc) => {
                // 后端返回残缺/非法 PCM 属于契约错误，不进入坏道重抓（既有稳定错误码）。
                validate_captured(&toc, &disc)?;
                let errors = u32::try_from(disc.total_errors()).unwrap_or(u32::MAX);
                read_attempts.push(ReadAttemptReport {
                    attempt,
                    retry_round: round,
                    error_kind: (errors > 0).then_some("readErrors"),
                    retryable: errors > 0,
                    read_failure: None,
                    errors,
                    message: if errors == 0 {
                        "读盘通过（无未修正错误）".to_string()
                    } else {
                        format!("读盘完成但仍有 {errors} 个未修正错误")
                    },
                });
                if best
                    .as_ref()
                    .is_none_or(|(_, best_errors, _)| errors < *best_errors)
                {
                    best = Some((disc, errors, attempt_settings.clone()));
                }
                if errors == 0 {
                    break;
                }
                if attempt >= max_attempts {
                    warnings.push(format!(
                        "坏道重抓 {attempt}/{max_attempts} 次后仍有 {errors} 个未修正错误（已到上限，不再重试）"
                    ));
                    break;
                }
                warnings.push(format!(
                    "第 {attempt}/{max_attempts} 次读盘仍有 {errors} 个未修正错误：\
                     自动提高单扇区重读次数后重抓整盘（有界重试，绝不无限循环）"
                ));
                emit(
                    progress,
                    RipProgress::new(
                        RipPhase::Reading,
                        PCT_READING_START,
                        format!(
                            "第 {attempt}/{max_attempts} 次读盘有 {errors} 个未修正错误：准备重抓"
                        ),
                    )
                    .with_attempt(attempt, max_attempts, round)
                    .with_error_kind("readErrors", true),
                );
            }
            Err(error) => {
                let retryable = error.retryable_read();
                let error_kind = backend_error_kind_label(error.kind);
                read_attempts.push(ReadAttemptReport {
                    attempt,
                    retry_round: round,
                    error_kind: Some(error_kind),
                    retryable,
                    errors: error
                        .read_failure
                        .as_ref()
                        .map_or(0, |failure| failure.reported_errors),
                    read_failure: error.read_failure.clone(),
                    message: truncate_chars(&error.message, 400),
                });
                if retryable && attempt < max_attempts {
                    warnings.push(format!(
                        "第 {attempt}/{max_attempts} 次读盘失败（{error_kind}，可重试）：\
                         {}；自动提高单扇区重读次数后重抓整盘",
                        truncate_chars(&error.message, 200)
                    ));
                    emit(
                        progress,
                        RipProgress::new(
                            RipPhase::Reading,
                            PCT_READING_START,
                            format!(
                                "第 {attempt}/{max_attempts} 次读盘失败（{error_kind}）：准备自动重抓"
                            ),
                        )
                        .with_attempt(attempt, max_attempts, round)
                        .with_error_kind(error_kind, true),
                    );
                    last_error = Some(error);
                    continue;
                }
                emit(
                    progress,
                    RipProgress::new(
                        RipPhase::Reading,
                        PCT_READING_START,
                        format!(
                            "第 {attempt}/{max_attempts} 次读盘失败（{error_kind}{}）",
                            if retryable {
                                "，重试已到上限"
                            } else {
                                "，该错误不自动重试"
                            }
                        ),
                    )
                    .with_attempt(attempt, max_attempts, round)
                    .with_error_kind(error_kind, retryable),
                );
                last_error = Some(error);
                break;
            }
        }
    }
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }
    // 结论：首轮/重抓中只要有一轮「零未修正错误」即成功；否则明确失败，绝不伪造成功。
    let (captured, mut final_settings) = match best {
        Some((disc, 0, chosen_settings)) => (disc, chosen_settings),
        Some((disc, errors, _)) => {
            return Err(read_errors_failure(
                &read_attempts,
                Some((&disc, errors)),
                last_error.as_ref(),
                &offset,
            )
            .with_retry_info(RipRetryInfo {
                attempts: u8::try_from(read_attempts.len()).unwrap_or(u8::MAX),
                error_kind: "readErrors".to_string(),
                retryable: true,
            }));
        }
        None => {
            let Some(error) = last_error else {
                return Err(RipError::new(
                    "CD_INTERNAL_ERROR",
                    "读盘阶段没有返回结果也没有错误（后端契约异常）",
                ));
            };
            if read_attempts.iter().any(|attempt| attempt.retryable) || error.retryable_read() {
                return Err(
                    read_errors_failure(&read_attempts, None, Some(&error), &offset)
                        .with_retry_info(RipRetryInfo {
                            attempts: u8::try_from(read_attempts.len()).unwrap_or(u8::MAX),
                            error_kind: "readErrors".to_string(),
                            retryable: true,
                        }),
                );
            }
            let error_kind = backend_error_kind_label(error.kind);
            return Err(map_backend_error(&error)
                .with_retry_info(RipRetryInfo {
                    attempts: u8::try_from(read_attempts.len().max(1)).unwrap_or(u8::MAX),
                    error_kind: error_kind.to_string(),
                    retryable: false,
                })
                .with_stall(error.stall.clone()));
        }
    };
    if read_attempts.len() > 1 {
        warnings.push(format!(
            "读盘共尝试 {} 次（首轮失败后自动重抓 {} 轮）：最终采用第 {} 次零错误结果",
            read_attempts.len(),
            read_attempts.len() - 1,
            read_attempts.len()
        ));
    }
    // R134：读盘停滞恢复证据（停滞 → 关闭 -O 重试成功）必须写进 warnings/log/结果
    // DTO；同时把 log 的 read_mode 改成**实际生效**参数（恢复轮没有 -O），禁止静默。
    if let Some(recovery) = captured.stall_recovery.as_ref() {
        warnings.push(recovery.warning(offset.offset));
        final_settings.overread_leadin_leadout = false;
    }

    // 5) HTOA 判定（TOC >150 帧 + PCM 非静音；不伪造）。
    let htoa = cue::classify_htoa(&toc, captured.htoa_pcm.as_deref());
    // W1（R85）：候选 >150 帧但 PCM 缺失/长度不符时不能静默——log 与 warnings 都要
    // 明确记录「未验证/未导出 HTOA」，避免用户误以为该盘没有隐藏轨。
    if let HtoaStatus::Unverified { frames } = htoa {
        warnings.push(htoa_unverified_warning(frames));
    }
    emit(
        progress,
        RipProgress::new(
            RipPhase::Htoa,
            PCT_HTOA,
            format!("HTOA：{}", htoa_label(htoa)),
        ),
    );
    let htoa_exported = request.split_tracks && request.keep_htoa && htoa.is_real();

    // 6) CUE 元数据（pre-emphasis 来自读盘结果；catalog/ISRC 已在读盘前规范化）。
    let cue_metadata = build_cue_metadata(&toc, &metadata, &disc_ids, &captured);

    // 7) 编码（整轨 + 分轨；一次读盘的 PCM 复用）。
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }
    let cover = prepare_cover(request.cover_path.as_deref(), staging.path(), &mut warnings)?;
    let picture = cover
        .as_ref()
        .and_then(|cover| PictureSpec::from_file(&cover.staged_path).ok());
    if cover.is_some() && picture.is_none() {
        warnings.push("封面文件无法识别为 JPEG/PNG，已跳过内嵌封面".to_string());
    }
    let album_tags = build_album_tags(&metadata, &disc_ids);
    // 分轨文件名先算出来：整轨文件名要避免与分轨撞名（专辑名可能恰好是
    // "01 - 曲名" 这类与 `track_file_name` 相同的字符串）。
    let split_file_names: Vec<String> = if request.split_tracks {
        toc.audio_tracks()
            .map(|track| {
                let title = track_title(&metadata, track.number).unwrap_or("");
                encoder::track_file_name(track.number, title)
            })
            .collect()
    } else {
        Vec::new()
    };
    let whole_image_conflicts = |file_name: &str| -> bool {
        // `split_file_names` 只在 split_tracks 时非空；再显式判一次开关，避免
        // 整轨模式下误把空列表当「无冲突」的语义依赖。
        let clashes_split = request.split_tracks
            && split_file_names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(file_name));
        let clashes_htoa = htoa_exported && file_name.eq_ignore_ascii_case(encoder::HTOA_FILE_NAME);
        clashes_split || clashes_htoa
    };
    let mut whole_file_name = format!("{stem}.flac");
    if whole_image_conflicts(&whole_file_name) {
        whole_file_name = format!("{stem} (image).flac");
    }
    if whole_image_conflicts(&whole_file_name) {
        // 极端情况："<stem> (image).flac" 仍撞名：加进程内序号兜底。
        whole_file_name = format!("{stem} (image 2).flac");
    }
    let cancel_check = || cancel.is_cancelled();
    // R104：编码上下文（repair 前后两次编码共用；PCM 源由参数决定）。
    let encode_ctx = EncodeContext {
        staging: staging.path(),
        stem: &stem,
        toc: &toc,
        metadata: &metadata,
        album_tags: &album_tags,
        cue_metadata: &cue_metadata,
        picture: picture.as_ref(),
        htoa,
        htoa_exported,
        whole_image: request.whole_image,
        split_tracks: request.split_tracks,
        whole_file_name: &whole_file_name,
        split_file_names: &split_file_names,
        lyrics: lyrics.as_ref(),
        encoder_factory: deps.encoder_factory,
        cancel: &cancel_check,
    };
    // 正常路径：用原始读盘 PCM 编码。
    let encode_plan = EncodeProgressPlan {
        phase: RipPhase::Encoding,
        whole: (
            PCT_ENCODING_START,
            if request.split_tracks {
                PCT_ENCODING_SPLIT_START
            } else {
                PCT_ENCODING_END
            },
        ),
        split: (
            if request.whole_image {
                PCT_ENCODING_SPLIT_START
            } else {
                PCT_ENCODING_START
            },
            PCT_ENCODING_END,
        ),
        prefix: "编码",
    };
    let mut encode_files = encode_artifacts(&encode_ctx, &captured, &encode_plan, progress)?;

    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }

    // 8) 在线校验：AR（本地 CRC + 在线库）/ CTDB（整盘镜像）。失败不阻断。
    //
    // W3（R85）：取消闭包传入在线层——用户取消时在线查询立即返回「未校验」（不再
    // 发起/等待后续请求），抓轨随后在阶段边界返回 cancelled；离线黑洞另有总时限
    // 与收紧后的 connect/请求超时兜底。
    emit(
        progress,
        RipProgress::new(
            RipPhase::Verifying,
            PCT_VERIFYING_START,
            "校验 AccurateRip / CTDB",
        ),
    );
    let original_checks = compute_track_checks(
        &toc,
        &captured,
        Some(final_settings.repeat_rips),
        &mut warnings,
    );
    let ar_crcs: Vec<ArChecksums> = original_checks
        .iter()
        .filter_map(|checks| checks.ar_checksums)
        .collect();
    let cancel_check = || cancel.is_cancelled();
    let mut online = if request.accurate_rip {
        Some(deps.online.check_disc(
            &toc,
            &ar_crcs,
            &OnlineRequest {
                accurate_rip: true,
                musicbrainz: false,
                cover_art: false,
            },
            &cancel_check,
        ))
    } else {
        None
    };
    // R99：CTDB verify 的整盘镜像在 repair 启用时保留（避免重复构建数百 MB PCM）。
    let mut ctdb_image: Option<Vec<u8>> = None;
    let ctdb_check = if request.ctdb {
        // CTDB 输入从 Track 01 INDEX 01 起算、**不含 HTOA**（crc.rs/ctdb.rs 契约）：
        // 混入 HTOA 会让所有真实 HTOA 盘 CTDBID 误报 mismatch 且逐轨 CRC 错位。
        let image = build_audio_image_pcm(&toc, &captured);
        let check = deps.online.verify_ctdb(&toc, &image, &cancel_check);
        ctdb_image = Some(image);
        Some(check)
    } else {
        None
    };
    if let Some(check) = &ctdb_check {
        if let Some(age) = check.stale_fallback_age {
            warnings.push(format!("CTDB：{}", stale_cache_note(age)));
        }
        // R88：CTDB 未校验/网络失败的可复制诊断进 log（unknown/mismatch 语义不变）。
        //
        // 整盘 CTDBID 命中但逐轨 CRC 校验失败是**已知校验失败**，不是网络/离线：
        // 必须写明确原因，且 manifest 门禁会拒绝生成「成功清单」（见
        // `cd_manifest_verify_gate`）；普通 Unavailable 仍走原诊断策略。
        if let Some(reason) = ctdb_track_crc_verify_failure_message(&check.verdict) {
            warnings.push(format!(
                "CTDB 逐轨 CRC 校验失败（{CTDB_TRACK_CRC_VERIFY_FAILED_CODE}）：\
                 整盘 CTDBID 命中，但逐轨 CRC 长度/内容不符或本地逐轨 CRC 不可计算；{reason}"
            ));
        } else if let Some(diagnostics) = check.verdict.diagnostics() {
            warnings.push(format!("CTDB 诊断：{diagnostics}"));
        }
    }
    let ctdb = ctdb_check.as_ref().map(|check| check.verdict.clone());
    // F4（P1-1/P2-5）：CTDB verified 不再等同于「无条件通过」。非零匹配偏移与
    // 逐轨 CRC 不一致都必须显式写 warning；绝不抑制既有 AR/偏移 warning。
    if let Some(CtdbVerdict::Verified(verified)) = ctdb.as_ref() {
        if let Some(matched_offset) = verified.matched_offset.filter(|&offset| offset != 0) {
            let warning = if offset.verified {
                // P2-4：matched_offset 是**压片（pressing）偏移**，不是驱动读偏移；
                // 符号还可能相对 AccurateRip `Offsetted-by` 相反——不得据此改已验证读偏移。
                format!(
                    "CTDB 在跨压片偏移 {matched_offset:+} sample pairs 处匹配（confidence {}）：\
                     通常为不同压片版本偏移（符号可能与 AccurateRip 相反），非精确 offset 0 命中；\
                     请勿直接据此修改已验证的驱动读偏移，仅在伴随 AR 不匹配时再复核校准",
                    verified.confidence
                )
            } else {
                format!(
                    "CTDB 仅在非零偏移 {matched_offset:+} sample pairs 处匹配（confidence {}），\
                     且当前驱动读偏移未验证：可能为压片偏移或驱动读偏移错误，\
                     请勿直接据此改写偏移值，请勿视作精确偏移校验通过，建议先完成驱动偏移校准",
                    verified.confidence
                )
            };
            warnings.push(warning);
        }
        if verified.track_crc_mismatches > 0 {
            let checked = verified
                .track_crcs_checked
                .max(verified.track_crc_mismatches);
            warnings.push(format!(
                "CTDB 整盘校验命中，但有 {}/{} 轨逐轨 CRC 不匹配（请核对单轨音频与偏移边界）",
                verified.track_crc_mismatches, checked
            ));
        }
    }

    // 8.5) R99/R104：实验性 CTDB 云端纠错（后端仅显式请求才执行；UI R104 起默认开启）。
    //
    // 门禁（全部满足才发起网络/解码）：
    // - 设置启用 + 用户风险确认；CTDB verify 已完成且结论为 mismatch；
    // - 偏移已验证（R93/R94 占位：来源非 DefaultZero）且 offset=0（v1）；
    // - 无真实 HTOA（v1）；R95 本地重试占位视为已尝试；
    // - 下载 parity → RS 解码 → 内存 XOR patch → 重算 CTDBID/逐轨 CRC；
    // - CTDB 复核通过后，按请求记录修复后 AR 结论并把 patched 整盘 WAV 写入 staging；
    // - 应用成功后在 8.6) 以 patched PCM 重新编码最终 FLAC/CUE/log（失败回退原始 PCM）。
    let mut ctdb_repair: Option<CtdbRepairReport> = None;
    let mut repair_staged_files: Vec<(String, PathBuf)> = Vec::new();
    // R104：复核通过的 patched PCM（在 8.6 用于最终重编码；失败/取消为 None）。
    let mut patched_for_encoding: Option<Vec<u8>> = None;
    let mut patched_online = None;
    if let Some(repair_request) = request.ctdb_repair.filter(|repair| repair.enabled) {
        let mismatch = matches!(ctdb.as_ref(), Some(CtdbVerdict::Mismatch { .. }));
        if !request.ctdb || ctdb_image.is_none() {
            ctdb_repair = Some(CtdbRepairReport::skipped(
                "notApplicable",
                crate::cd::repair::CODE_NOT_APPLICABLE,
                "未启用/未执行 CTDB verify，无法触发云端纠错",
            ));
        } else if !mismatch {
            ctdb_repair = Some(CtdbRepairReport::skipped(
                "notApplicable",
                crate::cd::repair::CODE_NOT_APPLICABLE,
                "CTDB 结论不是 mismatch（verified/unknown/unavailable）：不触发云端纠错",
            ));
        } else if cancel.is_cancelled() {
            ctdb_repair = Some(CtdbRepairReport::skipped(
                "cancelled",
                crate::cd::repair::CODE_CANCELLED,
                "用户在云端纠错前取消",
            ));
        } else {
            emit(
                progress,
                RipProgress::new(
                    RipPhase::Verifying,
                    PCT_VERIFYING_END,
                    "CTDB 云端纠错（实验性）：下载 parity / RS 解码 / 复核",
                ),
            );
            let options = CtdbRepairOptions {
                enabled: true,
                confirmed: repair_request.confirmed,
                // R93：偏移真状态（官方表命中 / 用户手动覆盖且表可验证 = verified）；
                // 回退 0（未验证）视为不知道偏移 → repair 必须拒绝。R94 校准向导合入后
                // 同样通过 OffsetResolution.verified 生效。
                offset_verified: offset.verified,
                // C2：镜像已在读盘阶段补偿过硬件偏移，CTDB repair 的**残余**
                // read_offset 必须为 0；把驱动偏移单独传给 parity 保护带检查。
                read_offset: 0,
                drive_read_offset: offset.offset,
                overread_leadin_leadout: final_settings.overread_leadin_leadout,
                htoa_present: htoa.is_real(),
                // R95：进入 CTDB verify 阶段时读盘自动重抓循环已结束（成功/不可重试/轮数
                // 上限），云端纠错是其后最后手段；R95 的逐轮记录已写入 result.readAttempts
                // 与 EAC log（两者互不影响）。
                local_retries_exhausted: true,
                allow_low_confidence: repair_request.allow_low_confidence,
                ..CtdbRepairOptions::default()
            };
            let outcome = match ctdb_image.as_deref() {
                Some(image) => deps.online.repair_ctdb(&toc, image, &options, &cancel_check),
                None => CtdbRepairOutcome {
                    report: CtdbRepairReport::skipped(
                        "notApplicable",
                        crate::cd::repair::CODE_NOT_APPLICABLE,
                        "CTDB 镜像缺失，无法触发云端纠错",
                    ),
                    patched_image_pcm: None,
                },
            };
            let verified = outcome.is_applied();
            let CtdbRepairOutcome {
                mut report,
                patched_image_pcm,
            } = outcome;
            report.used_for_encoding = false;
            if let Some(patched) = patched_image_pcm.filter(|_| verified) {
                // AR 复核：用 patched 镜像重算逐轨 AR v1/v2 并重新查询 AR 数据库。
                if request.accurate_rip {
                    let patched_ar = ar_checksums_from_image(&toc, &patched);
                    let recheck = deps.online.check_disc(
                        &toc,
                        &patched_ar,
                        &OnlineRequest {
                            accurate_rip: true,
                            musicbrainz: false,
                            cover_art: false,
                        },
                        &cancel_check,
                    );
                    let matches = recheck.ar.matches.as_ref();
                    report.ar_recheck = Some(CtdbRepairArRecheck {
                        before_summary: online.as_ref().map(|online| online.ar.summary_line()),
                        after_summary: recheck.ar.summary_line(),
                        after_outcome: recheck.ar.outcome(),
                        after_verified_tracks: matches.map_or(0, |matches| matches.verified_tracks),
                        after_total_tracks: matches
                            .map_or(toc.audio_track_count(), |matches| matches.total_tracks),
                    });
                    patched_online = Some(recheck);
                }
                // patched 整盘 WAV 作为证据写入 staging；最终产物在 8.6) 用 patched
                // PCM 重新编码（失败由 staging 清理 / DestinationGuard 回滚）。
                let wav_name = unique_staged_file_name(staging.path(), &stem, "wav", "CTDB repaired");
                let wav_path = staging.path().join(&wav_name);
                write_pcm_wav(&wav_path, &patched)?;
                repair_staged_files.push((wav_name, wav_path));
                // R104：复核通过的 patched PCM 留给 8.6) 重编码最终产物。
                patched_for_encoding = Some(patched);
            } else {
                if report.status == "applied" {
                    report.status = "failed";
                    report.error_code = Some(crate::cd::repair::CODE_VERIFY_FAILED);
                    report.message = "CTDB 修复缺少复核通过的目标 CTDBID 或修后 PCM".to_string();
                }
                warnings.push(format!(
                    "CTDB 修复未应用（{}）：{}；最终产物使用原始读盘 PCM（原始数据未被覆盖）",
                    report.status, report.message
                ));
            }
            ctdb_repair = Some(report);
        }
    }
    emit(
        progress,
        RipProgress::new(
            RipPhase::Verifying,
            PCT_VERIFYING_END,
            "在线校验完成（失败项如实记录，不影响抓轨产物）",
        ),
    );


    // 8.6) R104：repair 应用 + 复核通过 → 最终 FLAC/CUE/log 必须以 patched PCM 编码。
    //
    // 修后编码使用独立的 staging 子目录。全部成功后才替换产物清单，失败时可直接提交
    // 首轮原始 PCM 编码产物。两种情况都保留 patched WAV 作为修复证据。
    let mut repaired_checks = None;
    if let Some(patched) = patched_for_encoding.take() {
        let reencode_plan = EncodeProgressPlan {
            phase: RipPhase::Writing,
            whole: (
                PCT_REPAIR_REENCODE_START,
                if request.split_tracks {
                    PCT_REPAIR_REENCODE_START + 0.5
                } else {
                    PCT_REPAIR_REENCODE_END
                },
            ),
            split: (
                if request.whole_image {
                    PCT_REPAIR_REENCODE_START + 0.5
                } else {
                    PCT_REPAIR_REENCODE_START
                },
                PCT_REPAIR_REENCODE_END,
            ),
            prefix: "以 CTDB 修复后 PCM 重新编码",
        };
        let reencode = split_image_pcm_into_captured(
            &toc,
            &patched,
            &captured.pre_emphasis_tracks,
            captured.htoa_pcm.as_deref(),
        )
        .and_then(|repaired_captured| {
            let repaired_staging = staging.path().join("ctdb-reencode");
            fs::create_dir(&repaired_staging).map_err(|error| {
                RipError::new("CD_IO_ERROR", format!("创建 CTDB 重编码目录失败（{error}）"))
            })?;
            let repaired_ctx = EncodeContext {
                staging: &repaired_staging,
                ..encode_ctx
            };
            let files =
                encode_artifacts(&repaired_ctx, &repaired_captured, &reencode_plan, progress)?;
            Ok((repaired_captured, files))
        });
        match reencode {
            Ok((repaired_captured, files)) => {
                encode_files = files;
                // 最终 CRC/AR 取自修复后 PCM。光驱读证据只属于原始 PCM。
                let mut checks = compute_track_checks(&toc, &repaired_captured, None, &mut warnings);
                for (repaired, original) in checks.iter_mut().zip(&original_checks) {
                    repaired.errors = original.errors;
                    repaired.track_quality_percent = original.track_quality_percent;
                }
                repaired_checks = Some(checks);
                online = patched_online;
                if let Some(report) = ctdb_repair.as_mut() {
                    report.used_for_encoding = true;
                }
                warnings.push(
                    "CTDB 修复已应用：最终 FLAC 由修复后 PCM 重新编码，日志保留原始光驱读取证据，修复后 WAV 已另存"
                        .to_string(),
                );
            }
            Err(error) => {
                warnings.push(format!(
                    "CTDB 修复后重编码失败（{}）。最终产物使用首轮原始读盘 PCM 编码，patched WAV 保留为证据",
                    error.message
                ));
            }
        }
    }
    let repair_applied = repaired_checks.is_some();
    let track_checks = repaired_checks.as_deref().unwrap_or(&original_checks);

    // 封面是独立产物，随最终选定的编码产物一起落盘。
    if let Some(cover) = &cover {
        encode_files.push((OutputKind::Cover, None, cover.staged_path.clone()));
    }

    // AR 诊断、逐轨结论和摘要均使用最终编码源的校验结果。
    if let Some(online) = &online {
        warnings.extend(online.stale_fallback_warnings());
        if let Some(diagnostics) = online.ar.diagnostics() {
            warnings.push(format!("AccurateRip 诊断：{diagnostics}"));
        }
        if let Some(warning) = ar_offset_report_warning(online.ar.status, offset.verified) {
            warnings.push(warning);
        }
    }

    // 9) 产物落盘：唯一专辑子目录 → 移动产物 → SHA-256。
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }
    emit(
        progress,
        RipProgress::new(
            RipPhase::Writing,
            PCT_WRITING,
            "写入 CUE / log / SHA-256 清单",
        ),
    );
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }
    // 独占创建目标目录：失败时 `DestinationGuard` 回滚删除整个目录，
    // 保证「失败不留半成品」契约（含移动中途失败 / log 写入失败）。
    let mut destination_guard =
        DestinationGuard::new(create_unique_destination(&request.output_dir, &stem)?);
    let destination = destination_guard.path().to_path_buf();
    let mut outputs = Vec::new();
    for (kind, track_number, staged_path) in &encode_files {
        let file_name = staged_path
            .file_name()
            .map(|name| name.to_os_string())
            .ok_or_else(|| {
                RipError::new(
                    "CD_IO_ERROR",
                    format!("产物路径非法（缺少文件名）：{}", staged_path.display()),
                )
            })?;
        let final_path = destination.join(&file_name);
        move_file(staged_path, &final_path)?;
        let described = describe_output(*kind, *track_number, &final_path);
        // R128：产物 SHA-256 读取失败只 warning（不影响产物），且绝不伪造清单。
        if described.sha256.is_none() {
            warnings.push(format!(
                "[CD_OUTPUT_HASH_FAILED] 产物 SHA-256 计算失败（读取失败）：{}；\
                 不影响产物本身；本次不会生成含伪造哈希的清单",
                final_path.display()
            ));
        }
        outputs.push(described);
    }

    // R99：CTDB 云端纠错 patched WAV 移入目标目录（原产物已正常移动，互不影响）。
    if !repair_staged_files.is_empty() {
        let mut patched_files = Vec::with_capacity(repair_staged_files.len());
        for (file_name, staged_path) in &repair_staged_files {
            let final_path = destination.join(file_name);
            move_file(staged_path, &final_path)?;
            let size_bytes = fs::metadata(&final_path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            patched_files.push(crate::cd::online::ctdb::CtdbRepairFile {
                path: final_path.display().to_string(),
                size_bytes,
                sha256: log::sha256_file(&final_path).ok(),
            });
        }
        if let Some(report) = &mut ctdb_repair {
            report.patched_files = patched_files;
            // JSON sidecar 与 patched WAV 同目录（自身不入产物清单/不参与 SHA 自校验）。
            let json_name = unique_staged_file_name(&destination, &stem, "json", "CTDB repaired");
            let json_path = destination.join(&json_name);
            if let Some(json) = ctdb_repair_json(report) {
                write_text_file(&json_path, &json)?;
            }
        }
    }

    // 9.5) R107：同步歌词 `.lrc` sidecar 直接写入最终目录。
    //
    // 只对「分轨且有 synced 歌词」的轨道写 `<track stem>.lrc`；整轨模式默认不写
    // 逐轨歌词（策略见 `resolve_lyrics`）。写入失败**只 warning**：不删除音频、
    // 不中断 log/结果（歌词是附加信息，不能因为歌词失败丢抓轨产物）。
    let mut lyrics_log: Option<LyricsLog> = None;
    if let Some(resolved) = lyrics.as_mut() {
        // 先克隆写入选项：循环内需要 &mut 单轨记录，不能再从 resolved 里借 options。
        let sidecar_options = resolved.options.clone();
        if request.split_tracks {
            for (position, track) in toc.audio_tracks().enumerate() {
                let Some(track_file_name) = split_file_names.get(position) else {
                    continue;
                };
                let Some(lrc_name) = lyrics_sidecar_file_name(track_file_name) else {
                    warnings.push(format!(
                        "轨道 {} 的输出文件名无法派生 .lrc 名称，已跳过同步歌词 sidecar",
                        track.number
                    ));
                    continue;
                };
                let Some(entry) = resolved.track_mut(track.number) else {
                    continue;
                };
                if entry.status != CD_LYRICS_STATUS_APPLIED {
                    continue;
                }
                let Some(synced) = entry.sidecar_lyrics(&sidecar_options).map(str::to_string)
                else {
                    continue;
                };
                match write_lyrics_sidecar(&destination, &lrc_name, &synced) {
                    Ok(path) => {
                        entry.lrc_file = Some(lrc_name);
                        outputs.push(describe_output(
                            OutputKind::Lyrics,
                            Some(track.number),
                            &path,
                        ));
                    }
                    Err(error) => {
                        entry.status = CD_LYRICS_STATUS_WRITE_FAILED.to_string();
                        entry.message =
                            Some(format!("写入 .lrc 失败（{error}）；音频/FLAC 标签不受影响"));
                        warnings.push(format!(
                            "轨道 {} 歌词 .lrc 写入失败（不阻断抓轨，音频不受影响）：{error}",
                            track.number
                        ));
                    }
                }
            }
        }
        lyrics_log = Some(resolved.to_log());
    }

    // 10) EAC 风格 log + JSON sidecar（产物清单已含 SHA-256，log 自身不入清单）。
    emit(
        progress,
        RipProgress::new(RipPhase::Writing, PCT_WRITING + 2.0, "生成 EAC 风格 log"),
    );
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }
    let mut manifest_skipped_reason = if request.generate_sha256_manifest {
        cd_manifest_verify_gate(
            request,
            offset.verified,
            toc.audio_track_count(),
            online.as_ref(),
            ctdb.as_ref(),
            ctdb_repair.as_ref(),
            repair_applied,
        )
        .map(|block| match block {
            CdManifestVerifyBlock::Failed(reason) => {
                let skip = crate::hash_manifest::ManifestSkip::VerifyNotPassed(reason);
                let message = skip.message();
                warnings.push(format!("[CD_VERIFY_NOT_PASSED] {message}"));
                format!("[{}] {message}", skip.as_str())
            }
            CdManifestVerifyBlock::Incomplete(reason) => {
                let message =
                    format!("校验未完成。{reason}。不生成 SHA-256 成功清单，抓取产物已保留");
                warnings.push(message.clone());
                format!("[verifyNotPassed] {message}")
            }
        })
    } else {
        let skip = crate::hash_manifest::ManifestSkip::Disabled;
        Some(format!("[{}] {}", skip.as_str(), skip.message()))
    };
    let log_paths = write_log(
        &destination,
        &stem,
        &toc,
        track_checks,
        &original_checks,
        &metadata,
        &identity,
        &offset,
        &final_settings,
        &read_attempts,
        htoa,
        htoa_exported,
        &outputs,
        online.as_ref(),
        ctdb.as_ref(),
        ctdb_repair.as_ref(),
        lyrics_log.as_ref(),
        &warnings,
        &disc_ids,
    )?;
    // 10.5) R128：SHA-256 清单（verify/repair 完成后、提交前）。
    //
    // 门禁已在写日志前确定。清单获准时，对最终 FLAC/CUE/log/封面等全部落盘文件
    // 流式哈希并原子写 `SHA256SUMS.txt`。哈希/写盘失败记入 warning，取消会回滚产物。
    let mut manifest_path: Option<PathBuf> = None;
    let mut manifest_files: u32 = 0;
    let mut manifest_bytes: u64 = 0;
    let mut manifest_error: Option<String> = None;
    if manifest_skipped_reason.is_none() {
        let mut manifest_files_input = Vec::new();
        let mut build_error: Option<String> = None;
        match crate::hash_manifest::list_regular_files(&destination) {
            Ok(files) => {
                for path in files {
                    let relative_name =
                        match crate::hash_manifest::relative_name_for(&destination, &path) {
                            Ok(name) => name,
                            Err(error) => {
                                build_error = Some(error);
                                break;
                            }
                        };
                    let size_bytes = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                    if size_bytes == 0 {
                        build_error = Some(format!(
                            "产物为空文件，拒绝写入成功清单：{}",
                            path.display()
                        ));
                        break;
                    }
                    manifest_files_input.push(crate::hash_manifest::ManifestFile {
                        relative_name,
                        absolute_path: path,
                        size_bytes,
                    });
                }
            }
            Err(error) => {
                build_error = Some(format!(
                    "扫描输出目录失败（{}）：{error}",
                    destination.display()
                ));
            }
        }
        if let Some(error) = build_error {
            warnings.push(format!(
                "[CD_HASH_MANIFEST_FAILED] {error}；本次不生成 SHA256 清单（产物不受影响）"
            ));
            manifest_error = Some(error);
        } else if manifest_files_input.is_empty() {
            manifest_skipped_reason = Some(format!(
                "[{}] {}",
                crate::hash_manifest::ManifestSkip::NoOutputs.as_str(),
                crate::hash_manifest::ManifestSkip::NoOutputs.message()
            ));
        } else {
            let cancel_check = || cancel.is_cancelled();
            let options = crate::hash_manifest::ManifestOptions {
                output_dir: destination.clone(),
                files: manifest_files_input,
                aggregate: false,
                job_id: job_id.to_string(),
                cancel: &cancel_check,
                lock_wait: crate::hash_manifest::DEFAULT_LOCK_WAIT,
            };
            let report = crate::hash_manifest::generate_manifest(&options, &mut |hash_progress| {
                emit(
                    progress,
                    RipProgress::new(
                        RipPhase::Writing,
                        PCT_WRITING + 2.6 + hash_progress.percent * 0.02,
                        format!(
                            "计算 SHA-256 清单（{}/{}）：{}（{:.0}%）",
                            hash_progress.file_index,
                            hash_progress.file_count,
                            hash_progress.file_name,
                            hash_progress.percent
                        ),
                    ),
                );
            });
            manifest_path = report.path.clone();
            manifest_files = u32::try_from(report.entries.len()).unwrap_or(u32::MAX);
            manifest_bytes = report.bytes_hashed;
            manifest_error = report.error.clone();
            if let Some(error) = &report.error {
                warnings.push(format!(
                    "[CD_HASH_MANIFEST_FAILED] {error}；本次不生成 SHA256 清单（产物不受影响）"
                ));
            }
            if let Some(skip) = &report.skipped {
                if !matches!(skip, crate::hash_manifest::ManifestSkip::Disabled) {
                    warnings.push(format!(
                        "[CD_HASH_MANIFEST_SKIPPED] {}",
                        skip.message()
                    ));
                }
                manifest_skipped_reason =
                    Some(format!("[{}] {}", skip.as_str(), skip.message()));
            }
            for warning in &report.warnings {
                warnings.push(format!("[CD_HASH_MANIFEST] {warning}"));
            }
        }
    }
    // 提交前的取消由 guard 回滚目标目录。提交后按成功返回。
    if cancel.is_cancelled() {
        return Err(RipError::cancelled());
    }
    destination_guard.commit();

    // 11) 报告（done 由命令层发出；这里只返回结果）。
    for warning in &warnings {
        eprintln!("[cd][warn][{job_id}] {warning}");
    }
    let mut log_summary = Vec::new();
    // R100：结果页/日志摘要显示实际选中的元数据来源（无来源不写，绝不伪造）。
    if let Some(source) = &metadata.metadata_source {
        log_summary.push(source.summary_line());
    }
    if let Some(online) = &online {
        log_summary.push(online.ar.summary_line());
    } else {
        log_summary.push("AccurateRip: not checked (disabled)".to_string());
    }
    if let Some(ctdb) = &ctdb {
        if let Some(reason) = ctdb_track_crc_verify_failure_message(ctdb) {
            // 已知逐轨 CRC 校验失败：不能显示成普通的「未校验/网络离线」。
            log_summary.push(format!(
                "CTDB 逐轨 CRC 校验失败（{CTDB_TRACK_CRC_VERIFY_FAILED_CODE}）：\
                 整盘 CTDBID 命中，但逐轨 CRC 长度/内容不符或本地逐轨 CRC 不可计算；{reason}"
            ));
        } else {
            let label = if repair_applied { "CTDB 原始读盘" } else { "CTDB" };
            log_summary.push(format!("{label}: {ctdb}"));
        }
        // 逐轨 CRC 证据必须可审计：0 checked 只代表数据库未提供，
        // 不能写成「逐轨通过」；0 mismatch 也要显式显示。
        if let CtdbVerdict::Verified(verified) = ctdb {
            let evidence = if verified.track_crcs_checked == 0 {
                "未校验（数据库未提供 trackcrcs；仅整盘 CTDBID 证据）"
                    .to_string()
            } else {
                format!(
                    "{}/{} 不一致",
                    verified.track_crc_mismatches, verified.track_crcs_checked
                )
            };
            log_summary.push(format!("CTDB 逐轨 CRC: {evidence}"));
        }
    }
    // R99/R104：repair 状态必须显著写进结果摘要（应用/尝试/失败/未应用都写，禁止静默）。
    if let Some(repair) = &ctdb_repair {
        let outcome = repair_log_outcome(repair);
        let encoding_source = if repair.used_for_encoding {
            "ctdbRepairedPcm（最终 FLAC/CUE/log 已由修复后 PCM 重新编码；patched WAV 保留为证据）"
        } else {
            "originalReadPcm（原始读盘；patched 结果未用于最终产物）"
        };
        let track_crcs = match (repair.track_crcs_checked, repair.track_crcs_matched) {
            (Some(checked), Some(matched)) if checked > 0 => format!("{matched}/{checked}"),
            _ => "unavailable".to_string(),
        };
        let repair_offset = repair
            .matched_offset
            .map(|value| format!("{value:+} sample pairs"))
            .unwrap_or_else(|| "-".to_string());
        log_summary.push(format!(
            "CTDB repair: {outcome} (entry={}, npar={}, errors={}, confidence={}, \
             trackCrcs={track_crcs}, offset={:+} sample pairs, repairOffset={repair_offset}, \
             verify={})；最终编码源 {encoding_source}",
            repair
                .entry_id
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            repair
                .npar
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            repair.corrected_symbols,
            repair
                .confidence
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            repair.offset,
            repair_verify_label(repair)
        ));
    } else {
        log_summary.push(
            "CTDB repair: not_applied (未启用；最终编码源 originalReadPcm，原始读盘未覆盖)"
                .to_string(),
        );
    }
    if repair_applied {
        log_summary.push(
            "Test & Copy 不适用（最终 FLAC 使用 CTDB 修复后 PCM，原始光驱读取证据见日志）"
                .to_string(),
        );
    }
    // R107：歌词写入摘要（启用时必写；正文永不进摘要/log）。
    if let Some(lyrics) = &lyrics_log {
        log_summary.push(format!("Lyrics: {}", lyrics.summary_line()));
    }
    // R93 C：偏移来源/验证状态进结果摘要；未验证时 AR/CTDB mismatch 不得显示成
    // 「校验不通过」，必须明确「校验结论不可靠」。
    log_summary.push(format!("读偏移 {}", offset.describe()));
    // R226：overread 实际生效状态进结果摘要（默认关闭；绝不静默）。
    if final_settings.overread_leadin_leadout {
        log_summary.push(
            "读盘 overread: 开启（cyanrip -O，环境变量显式开启；末轨可逐位 overread）"
                .to_string(),
        );
    } else {
        // 静音补齐的盘缘取决于偏移方向（正 = lead-out 盘尾 / 负 = lead-in 盘首）；
        // 0 偏移虽然没有缺失样本，仍按 0 samples 的盘尾文案展示。
        let edge = if offset.offset < 0 {
            "首轨开头"
        } else {
            "末轨末尾"
        };
        log_summary.push(format!(
            "读盘 overread: 关闭（默认；避免不支持 overread 的驱动在盘首/盘尾忙等卡死；\
             {edge}最多 {} samples 以静音补齐，EAC 默认行为；AR v1/v2/CTDBID 不受影响；\
             可由 {} 显式开启）",
            offset.offset.unsigned_abs(),
            crate::cd::backend::CD_OVERREAD_ENV
        ));
    }
    // R95：自动重抓轮次摘要（首轮 + N 轮重试，最终零错误）。
    if read_attempts.len() > 1 {
        log_summary.push(format!(
            "读盘尝试 {} 次（首轮 + {} 轮自动重抓，最终零错误）",
            read_attempts.len(),
            read_attempts.len() - 1
        ));
    }
    // R94：校准来源/参考盘证据（AR/CTDB 结论可信度）。
    if let Some(calibration) = &offset.calibration {
        log_summary.push(calibration.summary_line());
    }
    // R93 C：未验证偏移下的 AR/CTDB mismatch 不得显示成「校验不通过」。
    if !offset.verified {
        let ar_mismatch = online.as_ref().is_some_and(|online| {
            matches!(
                online.ar.status,
                crate::cd::online::ArStatus::NotVerified | crate::cd::online::ArStatus::Partial
            )
        });
        let ctdb_mismatch = ctdb
            .as_ref()
            .is_some_and(|verdict| matches!(verdict, CtdbVerdict::Mismatch { .. }));
        if ar_mismatch || ctdb_mismatch {
            log_summary.push(
                "偏移未验证：AR/CTDB 不匹配不能判定为“校验不通过”（校验结论不可靠）".to_string(),
            );
        }
        // F4（P1-1）：非零 CTDB 匹配 + 未验证读偏移不能证明驱动偏移校准正确。
        let ctdb_non_zero_match = ctdb.as_ref().is_some_and(|verdict| {
            matches!(
                verdict,
                CtdbVerdict::Verified(verified)
                    if verified.matched_offset.is_some_and(|offset| offset != 0)
            )
        });
        if ctdb_non_zero_match {
            log_summary.push(
                "偏移未验证：CTDB 在非零偏移命中，cannot confirm exact drive offset calibration\
                 （读偏移未验证时非零匹配不能确认精确驱动偏移校准）；\
                 该命中不能视作精确偏移校验通过，请先完成驱动偏移校准"
                    .to_string(),
            );
        }
    }
    // R128：SHA-256 清单结果（生成/未生成原因都必须写进结果摘要，绝不静默）。
    if let Some(path) = &manifest_path {
        log_summary.push(format!(
            "SHA256 清单：{}（{} 个文件，{} 字节）",
            path.display(),
            manifest_files,
            manifest_bytes
        ));
    } else if let Some(reason) = &manifest_skipped_reason {
        log_summary.push(format!("SHA256 清单：未生成（{reason}）"));
    }
    log_summary.push(format!(
        "输出 {} 个文件到 {}",
        outputs.len(),
        destination.display()
    ));
    let tracks = build_track_outputs(track_checks, &metadata, &outputs);

    Ok(RipReport {
        drive_letter: letter,
        toc,
        identity,
        read_offset: offset.offset,
        offset_source: offset.source,
        offset_submissions: offset.submissions,
        offset_matched_name: offset.matched_name.clone(),
        offset_verified: offset.verified,
        offset_table_origin: offset.table_origin,
        offset_table_records: offset.table_records,
        offset_table_date: offset.table_date.clone(),
        offset_calibration: offset.calibration.clone(),
        htoa,
        htoa_exported,
        metadata,
        output_dir: destination,
        outputs,
        tracks,
        read_attempts,
        read_stall: captured.stall_recovery.clone(),
        online,
        ctdb,
        ctdb_repair,
        repair_applied,
        encoding_source: if repair_applied {
            CD_ENCODING_SOURCE_REPAIRED
        } else {
            CD_ENCODING_SOURCE_ORIGINAL
        },
        log_text_path: Some(log_paths.0),
        log_json_path: Some(log_paths.1),
        log_summary,
        warnings,
        manifest_path,
        manifest_files,
        manifest_bytes,
        manifest_skipped_reason,
        manifest_error,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// R104：编码上下文（repair 前后两次编码共用；只含与 PCM 源无关的固定输入）。
struct EncodeContext<'a> {
    staging: &'a Path,
    stem: &'a str,
    toc: &'a Toc,
    metadata: &'a ResolvedMetadata,
    album_tags: &'a AlbumTags,
    cue_metadata: &'a CueMetadata,
    picture: Option<&'a PictureSpec>,
    htoa: HtoaStatus,
    htoa_exported: bool,
    whole_image: bool,
    split_tracks: bool,
    whole_file_name: &'a str,
    split_file_names: &'a [String],
    /// R107：解析后的歌词（`None` = 歌词功能关闭；整轨不写逐轨歌词）。
    lyrics: Option<&'a ResolvedLyrics>,
    encoder_factory: &'a dyn EncoderFactory,
    /// 取消检查（编码器要求 `Fn() -> bool + Sync`，与 `CancelCheck` 同型）。
    cancel: &'a (dyn Fn() -> bool + Sync),
}

/// 一次编码的进度设置（阶段 + 百分比区间 + 文案前缀）。
#[derive(Clone, Copy)]
struct EncodeProgressPlan {
    /// 进度阶段（正常路径 = `Encoding`；repair 后重编码 = `Writing`，保持契约顺序）。
    phase: RipPhase,
    /// 整轨编码百分比区间（起, 止）。
    whole: (f64, f64),
    /// 分轨编码百分比区间（起, 止）。
    split: (f64, f64),
    /// 进度文案前缀（正常 = `编码`；repair 后重编码 = `以 CTDB 修复后 PCM 重新编码`）。
    prefix: &'static str,
}

/// 编码产物清单（顺序：整轨 → 分轨 → CUE，与旧内联逻辑一致）。
type EncodedArtifacts = Vec<(OutputKind, Option<u8>, PathBuf)>;

/// 用给定 PCM 源编码整轨/分轨 FLAC（+ 外部 CUE）。
///
/// R104：正常路径用原始读盘 PCM；CTDB repair 成功且复核通过后，用同一函数以
/// patched PCM **重新编码最终产物**。`captured` 的轨号/长度必须与 TOC 一致；
/// HTOA 只在 `captured.htoa_pcm` 存在且 `htoa` 为真实时取用。
fn encode_artifacts(
    ctx: &EncodeContext<'_>,
    captured: &CapturedDisc,
    plan: &EncodeProgressPlan,
    progress: ProgressFn<'_>,
) -> Result<EncodedArtifacts, RipError> {
    let mut encoded: EncodedArtifacts = Vec::new();

    if ctx.whole_image {
        let cue_text = cue::render_cue(
            ctx.toc,
            &CueOptions::new(CueLayout::SingleImage {
                file_name: ctx.whole_file_name.to_string(),
            })
            .with_metadata(ctx.cue_metadata.clone())
            .with_htoa(ctx.htoa)
            .with_gap_policy(GapPolicy::AppendedToPrevious)
            .with_comment(format!("Blushift {}", env!("CARGO_PKG_VERSION"))),
        )
        .map_err(cue_error_to_rip)?;
        let image_pcm = build_image_pcm(ctx.toc, captured, ctx.htoa);
        let output_path = ctx.staging.join(ctx.whole_file_name);
        let encoder = ctx.encoder_factory.create()?;
        let whole_request = {
            let mut whole_request = WholeImageEncodeRequest::new(
                &image_pcm,
                ctx.toc,
                ctx.htoa,
                &cue_text,
                output_path.clone(),
                ctx.album_tags.to_tags(),
                ctx.cancel,
            );
            // Type 5 CUESHEET 原生支持 CATALOG/ISRC/FLAGS PRE：完整 CUE 的元数据
            // 必须透传，否则整轨 FLAC 的 CUESHEET 会丢 pre-emphasis / ISRC。
            whole_request = whole_request.with_cuesheet_metadata(ctx.cue_metadata.clone());
            if let Some(picture) = ctx.picture {
                whole_request = whole_request.with_picture(picture.clone());
            }
            whole_request
        };
        let (whole_start, whole_end) = plan.whole;
        let mut on_progress = |encode: EncodeProgress| {
            let fraction = if encode.total == 0 {
                0.0
            } else {
                encode.completed as f64 / encode.total as f64
            };
            emit(
                progress,
                RipProgress::new(
                    plan.phase,
                    whole_start + (whole_end - whole_start) * fraction,
                    format!("{}整轨 FLAC（{}）", plan.prefix, encode.label),
                ),
            );
        };
        let outcome = encoder
            .encode_whole_image(&whole_request, &mut on_progress)
            .map_err(encode_error_to_rip)?;
        for file in &outcome.files {
            encoded.push((OutputKind::Image, None, file.output_path.clone()));
        }
        let cue_path = ctx.staging.join(format!("{}.cue", ctx.stem));
        write_text_file(&cue_path, &cue_text)?;
        encoded.push((OutputKind::Cue, None, cue_path));
    }

    if ctx.split_tracks {
        if (ctx.cancel)() {
            return Err(RipError::cancelled());
        }
        let cue_text = cue::render_cue(
            ctx.toc,
            &CueOptions::new(CueLayout::SplitTracks {
                file_names: ctx.split_file_names.to_vec(),
            })
            .with_metadata(ctx.cue_metadata.clone())
            .with_htoa(ctx.htoa)
            // keep_htoa=false 时不会输出 `00 - HTOA.flac`：CUE 必须退回 Track 01
            // PREGAP，不能写出引用不存在文件的 FILE 行。
            .with_htoa_file_exported(ctx.htoa_exported)
            .with_gap_policy(GapPolicy::AppendedToPrevious)
            .with_comment(format!("Blushift {}", env!("CARGO_PKG_VERSION"))),
        )
        .map_err(cue_error_to_rip)?;

        // TRACKTOTAL 按**最大音频轨号**计：首部数据轨时轨号为 2..N、音频轨数 N-1，
        // 用 N-1 会让 TRACKNUMBER 超过 TRACKTOTAL（失真）。
        let track_total = ctx
            .toc
            .audio_tracks()
            .last()
            .map(|track| track.number)
            .unwrap_or_else(|| ctx.toc.audio_track_count().min(99) as u8)
            .min(99);
        let mut sources: Vec<TrackEncodeSource<'_>> = Vec::new();
        let captured_by_number: std::collections::BTreeMap<u8, &[u8]> = captured
            .tracks
            .iter()
            .map(|track| (track.number, track.pcm_le_bytes.as_slice()))
            .collect();
        for (position, track) in ctx.toc.audio_tracks().enumerate() {
            let Some(pcm) = captured_by_number.get(&track.number).copied() else {
                return Err(RipError::new(
                    "CD_PCM_INCOMPLETE",
                    format!("读盘结果缺少轨道 {} 的 PCM（后端返回不完整）", track.number),
                ));
            };
            let title = track_title(ctx.metadata, track.number);
            let tags = TrackTags {
                album: ctx.album_tags.clone(),
                title: title.map(str::to_string),
                artist: track_artist(ctx.metadata, track.number),
                number: Some(track.number),
                total: Some(track_total),
                isrc: track_isrc(ctx.metadata, track.number),
                musicbrainz_track_id: None,
            };
            // R107：分轨 FLAC 写入歌词标签（LYRICS；可选 UNSYNCEDLYRICS /
            // SYNCEDLYRICS）。整轨 FLAC 不写逐轨歌词（策略见 `resolve_lyrics`）。
            let mut track_tags = tags.to_tags();
            if let Some(lyrics) = ctx.lyrics {
                if let Some(entry) = lyrics.track(track.number) {
                    track_tags.extend(entry.tags(&lyrics.options));
                }
            }
            sources.push(TrackEncodeSource {
                pcm,
                output_path: ctx.staging.join(&ctx.split_file_names[position]),
                tags: track_tags,
                number: Some(track.number),
                label: ctx.split_file_names[position].clone(),
            });
        }
        if ctx.htoa_exported {
            if let Some(pcm) = captured.htoa_pcm.as_deref() {
                sources.push(TrackEncodeSource::htoa(
                    ctx.staging,
                    pcm,
                    encoder::htoa_tags(ctx.album_tags),
                ));
            }
        }
        let total_files = sources.len();
        // 分轨进度必须附轨道号（COMMAND-CONTRACT §12.3）；HTOA 文件无轨道号。
        // 必须在 `sources` 被移进请求之前建立标签→轨号映射。
        let label_tracks: std::collections::BTreeMap<String, u8> = sources
            .iter()
            .filter_map(|source| source.number.map(|number| (source.label.clone(), number)))
            .collect();
        let encoder = ctx.encoder_factory.create()?;
        let split_request = {
            let mut split_request = SplitTracksEncodeRequest::new(sources, ctx.cancel);
            if let Some(picture) = ctx.picture {
                split_request = split_request.with_picture(picture.clone());
            }
            split_request
        };
        let (split_start, split_end) = plan.split;
        let mut on_progress = |encode: EncodeProgress| {
            let fraction = if total_files == 0 {
                0.0
            } else {
                encode.completed as f64 / total_files as f64
            };
            let mut event = RipProgress::new(
                plan.phase,
                split_start + (split_end - split_start) * fraction,
                format!("{}分轨 FLAC（{}）", plan.prefix, encode.label),
            );
            if let Some(number) = label_tracks.get(&encode.label) {
                event = event.with_track(*number);
            }
            emit(progress, event);
        };
        let outcome = encoder
            .encode_tracks(&split_request, &mut on_progress)
            .map_err(encode_error_to_rip)?;
        for file in &outcome.files {
            encoded.push((
                OutputKind::Track,
                file.track_number,
                file.output_path.clone(),
            ));
        }
        let cue_path = ctx.staging.join(format!("{}.cue", ctx.stem));
        write_text_file(&cue_path, &cue_text)?;
        // 整轨 + 分轨同时勾选时共用一个 CUE 文件（分轨布局）；已有同名 CUE 时不重复追加。
        if !encoded
            .iter()
            .any(|(kind, _, path)| *kind == OutputKind::Cue && path == &cue_path)
        {
            encoded.push((OutputKind::Cue, None, cue_path));
        }
    }

    Ok(encoded)
}

/// R104：把修复后整盘音频镜像按 TOC 精确切分回逐轨 PCM（最终重编码/CRC 重算用）。
///
/// 长度 derive 自 TOC；任何不一致都返回错误（调用方回退原始 PCM，绝不编码残缺数据）。
fn split_image_pcm_into_captured(
    toc: &Toc,
    image_pcm: &[u8],
    pre_emphasis_tracks: &[u8],
    htoa_pcm: Option<&[u8]>,
) -> Result<CapturedDisc, RipError> {
    let mut offset = 0usize;
    let mut tracks = Vec::with_capacity(toc.audio_track_count());
    for track in toc.audio_tracks() {
        let frames = toc
            .audio_track_length_frames_by_number(track.number)
            .ok_or_else(|| {
                RipError::new(
                    "CD_INTERNAL_ERROR",
                    format!(
                        "TOC 轨道 {} 缺少音频区长度，无法切分修复后镜像",
                        track.number
                    ),
                )
            })?;
        let length = usize::try_from(frames)
            .ok()
            .and_then(|frames| frames.checked_mul(crate::cd::toc::BYTES_PER_SECTOR as usize))
            .ok_or_else(|| {
                RipError::new(
                    "CD_INTERNAL_ERROR",
                    format!("TOC 轨道 {} 长度无法换算为字节数", track.number),
                )
            })?;
        let end = offset
            .checked_add(length)
            .filter(|end| *end <= image_pcm.len())
            .ok_or_else(|| {
                RipError::new(
                    "CD_INTERNAL_ERROR",
                    format!(
                        "修复后镜像长度不足：轨道 {} 需要 {}..{} 字节（镜像 {} 字节）",
                        track.number,
                        offset,
                        offset.saturating_add(length),
                        image_pcm.len()
                    ),
                )
            })?;
        tracks.push(CapturedTrack {
            number: track.number,
            pcm_le_bytes: image_pcm[offset..end].to_vec(),
            errors: Vec::new(),
            read_verification: None,
        });
        offset = end;
    }
    if offset != image_pcm.len() {
        return Err(RipError::new(
            "CD_INTERNAL_ERROR",
            format!(
                "修复后镜像长度 {} 与 TOC 音频区 {} 字节不一致",
                image_pcm.len(),
                offset
            ),
        ));
    }
    Ok(CapturedDisc {
        tracks,
        htoa_pcm: htoa_pcm.map(<[u8]>::to_vec),
        pre_emphasis_tracks: pre_emphasis_tracks.to_vec(),
        stall_recovery: None,
    })
}

/// 封面准备结果。
struct PreparedCover {
    /// staging 内封面副本（供 `PictureSpec::from_file` 与落盘复用）。
    staged_path: PathBuf,
}

/// 把用户选择的封面复制到 staging（保留原文件；不合法只 warning，不阻断抓轨）。
fn prepare_cover(
    cover_path: Option<&Path>,
    staging: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<PreparedCover>, RipError> {
    let Some(source) = cover_path else {
        return Ok(None);
    };
    if !source.is_file() {
        warnings.push(format!("封面文件不存在，已跳过：{}", source.display()));
        return Ok(None);
    }
    if let Ok(meta) = fs::metadata(source) {
        if meta.len() > MAX_COVER_BYTES {
            warnings.push(format!(
                "封面文件过大（{} 字节 > {MAX_COVER_BYTES} 字节上限），已跳过内嵌",
                meta.len()
            ));
            return Ok(None);
        }
    }
    let bytes = match fs::read(source) {
        Ok(bytes) => bytes,
        Err(error) => {
            warnings.push(format!("读取封面失败（{}）：{error}", source.display()));
            return Ok(None);
        }
    };
    let Some(mime) = encoder::detect_image_mime(&bytes) else {
        warnings.push(format!(
            "封面不是 JPEG/PNG（{}），已跳过内嵌",
            source.display()
        ));
        return Ok(None);
    };
    let extension = if mime == "image/png" { "png" } else { "jpg" };
    let staged_path = staging.join(format!("cover.{extension}"));
    fs::write(&staged_path, &bytes).map_err(|error| {
        RipError::new(
            "CD_IO_ERROR",
            format!(
                "写入 staging 封面失败（{}）：{error}",
                staged_path.display()
            ),
        )
    })?;
    Ok(Some(PreparedCover { staged_path }))
}

/// 解析元数据：请求字段 > CD-TEXT 字段；都没有则为 `None`（不伪造）。
fn resolve_metadata(
    toc: &Toc,
    request: &RipRequest,
    cd_text: Option<&crate::cd::probe_win32::CdTextInfo>,
    warnings: &mut Vec<String>,
) -> ResolvedMetadata {
    let album = first_non_empty(vec![
        request.metadata.album.clone(),
        cd_text.and_then(|text| text.title.clone()),
    ]);
    let album_artist = first_non_empty(vec![
        request.metadata.album_artist.clone(),
        cd_text.and_then(|text| text.performer.clone()),
    ]);
    let catalog = first_non_empty(vec![
        request.metadata.catalog.clone(),
        cd_text.and_then(|text| text.upc_ean.clone()),
    ]);
    let tracks = toc
        .audio_tracks()
        .map(|track| {
            let requested = request.metadata.track(track.number);
            let cd_text_track = cd_text.and_then(|text| {
                text.tracks
                    .iter()
                    .find(|candidate| candidate.number == track.number)
            });
            let title = first_non_empty(vec![
                requested.and_then(|meta| meta.title.clone()),
                cd_text_track.and_then(|meta| meta.title.clone()),
            ]);
            let artist = first_non_empty(vec![
                requested.and_then(|meta| meta.artist.clone()),
                cd_text_track.and_then(|meta| meta.performer.clone()),
            ])
            .or_else(|| album_artist.clone());
            let isrc = normalize_isrc(
                track.number,
                first_non_empty(vec![
                    requested.and_then(|meta| meta.isrc.clone()),
                    cd_text_track.and_then(|meta| meta.isrc.clone()),
                ]),
                warnings,
            );
            ResolvedTrack {
                number: track.number,
                title,
                artist,
                isrc,
            }
        })
        .collect();
    ResolvedMetadata {
        album,
        album_artist,
        date: first_non_empty(vec![request.metadata.date.clone()]),
        genre: None,
        catalog: normalize_catalog(catalog, warnings),
        musicbrainz_album_id: first_non_empty(vec![request.metadata.musicbrainz_album_id.clone()]),
        metadata_source: request.metadata.metadata_source.clone(),
        tracks,
    }
}

/// 规范化 CUE `CATALOG`：先只剔除空白与 `-`（与 [`normalize_isrc`] 同口径，
/// **不剥离字母**），剩余必须全为 ASCII 数字且 13 位（直接采用）或 12 位
/// （UPC 左补 0 成 EAN-13）。其余（如厂牌号 `WPCL-10234`、`CAT-20240101-1234`
/// 这类含字母编号）→ `None` + warning，绝不把字母删掉后拼成「看似合法」的
/// 数字串冒充 UPC/EAN，也避免整盘读完后在 CUE 阶段以 `CD_CUE_FAILED` 丢弃 PCM。
fn normalize_catalog(catalog: Option<String>, warnings: &mut Vec<String>) -> Option<String> {
    let raw = catalog?;
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .collect();
    let all_digits = cleaned.bytes().all(|byte| byte.is_ascii_digit());
    match cleaned.len() {
        13 if all_digits => Some(cleaned),
        12 if all_digits => Some(format!("0{cleaned}")),
        _ => {
            warnings.push(format!(
                "CATALOG/UPC {raw:?} 不合规（去空白/连字符后 {} 位、必须全为 ASCII 数字且为 12/13 位），已忽略",
                cleaned.len()
            ));
            None
        }
    }
}

/// 规范化逐轨 `ISRC`：去 `-`/空白并转大写；必须 12 位 ASCII 字母数字，否则
/// `None` + warning（CUE/Type 5 都要求 12 位，提前过滤而不是读完整盘后失败）。
fn normalize_isrc(number: u8, isrc: Option<String>, warnings: &mut Vec<String>) -> Option<String> {
    let raw = isrc?;
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    if cleaned.len() == 12 && cleaned.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        Some(cleaned)
    } else {
        warnings.push(format!(
            "轨道 {number} 的 ISRC {raw:?} 不合规（必须 12 位 ASCII 字母数字），已忽略"
        ));
        None
    }
}

/// 返回第一个 trim 后非空的字符串（按优先级）。
fn first_non_empty(values: Vec<Option<String>>) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_string())
}

/// 专辑级标签（顺序稳定；空值由编码器跳过）。
fn build_album_tags(metadata: &ResolvedMetadata, ids: &DiscIdentifiers) -> AlbumTags {
    AlbumTags {
        album: metadata.album.clone(),
        album_artist: metadata.album_artist.clone(),
        date: metadata.date.clone(),
        genre: metadata.genre.clone(),
        cddb_id: ids.cddb_id.map(|id| format!("{id:08X}")),
        musicbrainz_disc_id: ids.mb_discid.clone(),
        musicbrainz_album_id: metadata.musicbrainz_album_id.clone(),
    }
}

// ─── R107：歌词解析 / 写入 ─────────────────────────────────────────────────

/// 把用户选择/手动导入的歌词解析成逐轨可写内容（抓轨前调用一次）。
///
/// - 关闭时返回 `None`（用户选择被忽略并写 warning）；
/// - 手动导入文件在**抓轨时**重新读取（路径存在时优先于请求内正文）；
/// - 歌词正文超限/为空只 warning，不阻断抓轨；无可用歌词的轨道标 `noLyrics`；
/// - 整轨模式（`whole_image && !split_tracks`）默认不写逐轨歌词 → 标 `notApplied`。
fn resolve_lyrics(
    toc: &Toc,
    request: &RipRequest,
    warnings: &mut Vec<String>,
) -> Option<ResolvedLyrics> {
    let options = &request.lyrics;
    if !options.enabled {
        if !options.tracks.is_empty() {
            warnings.push(format!(
                "歌词功能未启用：已忽略 {} 条歌词选择（设置 → 歌词 → 启用并确认法律提示）",
                options.tracks.len()
            ));
        }
        return None;
    }
    let audio_numbers: Vec<u8> = toc.audio_tracks().map(|track| track.number).collect();
    for selection in &options.tracks {
        if !audio_numbers.contains(&selection.number) {
            warnings.push(format!(
                "歌词选择引用不存在的轨道 {}，已忽略（本 CD 音频轨：{:?}）",
                selection.number, audio_numbers
            ));
        }
    }
    let mut resolved = ResolvedLyrics {
        options: options.clone(),
        tracks: Vec::with_capacity(audio_numbers.len()),
    };
    for number in audio_numbers {
        let Some(selection) = options
            .tracks
            .iter()
            .find(|selection| selection.number == number)
        else {
            resolved.tracks.push(ResolvedTrackLyrics {
                number,
                source: None,
                lrclib_id: None,
                plain: None,
                synced: None,
                status: CD_LYRICS_STATUS_SKIPPED.to_string(),
                message: Some("未选择歌词".to_string()),
                lrc_file: None,
            });
            continue;
        };
        let mut entry = ResolvedTrackLyrics {
            number,
            source: Some(selection.source.trim().to_ascii_lowercase()),
            lrclib_id: selection.lrclib_id,
            plain: None,
            synced: None,
            status: CD_LYRICS_STATUS_APPLIED.to_string(),
            message: None,
            lrc_file: None,
        };
        if let Some(path) = &selection.import_path {
            match lrclib::parse_manual_lyrics(path) {
                Ok(manual) => {
                    entry.source = Some(lrclib::LYRICS_SOURCE_MANUAL.to_string());
                    entry.lrclib_id = None;
                    entry.plain = manual.plain_lyrics;
                    entry.synced = manual.synced_lyrics;
                    for note in &manual.warnings {
                        warnings.push(format!("轨道 {number} 歌词导入：{note}"));
                    }
                }
                Err(error) => {
                    entry.status = CD_LYRICS_STATUS_INVALID.to_string();
                    entry.message = Some(error.clone());
                    warnings.push(format!(
                        "轨道 {number} 歌词导入失败（不阻断抓轨，未写歌词）：{error}"
                    ));
                }
            }
        } else {
            let plain_raw = selection.plain_lyrics.as_deref();
            let synced_raw = selection.synced_lyrics.as_deref();
            entry.plain = lrclib::normalize_lyrics_text(plain_raw);
            entry.synced = lrclib::normalize_lyrics_text(synced_raw);
            if plain_raw.is_some() && entry.plain.is_none() {
                warnings.push(format!(
                    "轨道 {number} 的纯文本歌词为空或超过单段上限（256 KiB），已忽略"
                ));
            }
            if synced_raw.is_some() && entry.synced.is_none() {
                warnings.push(format!(
                    "轨道 {number} 的同步歌词为空或超过单段上限（256 KiB），已忽略"
                ));
            }
        }
        if entry.status == CD_LYRICS_STATUS_APPLIED {
            let writes_plain =
                options.mode.includes_plain() && options.embed_plain && entry.plain.is_some();
            let writes_sidecar =
                options.mode.includes_synced() && options.write_lrc && entry.synced.is_some();
            let writes_synced_tag = options.mode.includes_synced()
                && options.embed_synced_tag
                && entry.synced.is_some();
            if !(writes_plain || writes_sidecar || writes_synced_tag) {
                entry.status = CD_LYRICS_STATUS_NO_LYRICS.to_string();
                entry.message = Some(if entry.plain.is_none() && entry.synced.is_none() {
                    "候选没有可用歌词（可能为纯音乐）".to_string()
                } else {
                    "当前歌词模式/写入开关下没有可写内容".to_string()
                });
            }
        }
        resolved.tracks.push(entry);
    }
    if request.whole_image && !request.split_tracks {
        for track in &mut resolved.tracks {
            if track.status == CD_LYRICS_STATUS_APPLIED {
                track.status = CD_LYRICS_STATUS_NOT_APPLIED.to_string();
                track.message = Some(
                    "整轨 FLAC 默认不写逐轨歌词（整轨内嵌 CUESHEET 不携带逐轨 LYRICS；如需写入请同时勾选「分轨」）"
                        .to_string(),
                );
            }
        }
        warnings.push(format!(
            "歌词：整轨 FLAC 默认不写逐轨歌词（策略 {CD_LYRICS_WHOLE_IMAGE_POLICY}）；如需写入 LYRICS/.lrc 请勾选「分轨」"
        ));
    }
    if !resolved
        .tracks
        .iter()
        .any(|track| track.status == CD_LYRICS_STATUS_APPLIED)
    {
        warnings.push(
            "歌词：本次没有写入任何歌词（无选择/无匹配/写入策略不适用，详见 log）".to_string(),
        );
    }
    Some(resolved)
}

/// `<track>.flac` → `<track>.lrc`（文件名没有扩展名时退化为追加 `.lrc`）。
fn lyrics_sidecar_file_name(track_file_name: &str) -> Option<String> {
    let stem = match track_file_name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => stem,
        _ => track_file_name,
    };
    if stem.is_empty() {
        return None;
    }
    Some(format!("{stem}.lrc"))
}

/// 写同步歌词 `.lrc` sidecar（失败只由调用方转 warning；绝不阻断音频产物）。
fn write_lyrics_sidecar(
    destination: &Path,
    file_name: &str,
    synced_lyrics: &str,
) -> std::io::Result<PathBuf> {
    let path = destination.join(file_name);
    fs::write(&path, synced_lyrics.as_bytes())?;
    Ok(path)
}

/// CUE 元数据（整轨/分轨共用）。
fn build_cue_metadata(
    toc: &Toc,
    metadata: &ResolvedMetadata,
    ids: &DiscIdentifiers,
    captured: &CapturedDisc,
) -> CueMetadata {
    let pre_emphasis = &captured.pre_emphasis_tracks;
    CueMetadata {
        catalog: metadata.catalog.clone(),
        cddb_id: ids.cddb_id,
        mb_discid: ids.mb_discid.clone(),
        album_performer: metadata.album_artist.clone(),
        album_title: metadata.album.clone(),
        genre: metadata.genre.clone(),
        date: metadata.date.clone(),
        tracks: toc
            .audio_tracks()
            .map(|track| CueTrackMetadata {
                number: track.number,
                title: track_title(metadata, track.number).map(str::to_string),
                performer: track_artist(metadata, track.number),
                isrc: track_isrc(metadata, track.number),
                pre_emphasis: pre_emphasis.contains(&track.number),
            })
            .collect(),
    }
}

fn track_title(metadata: &ResolvedMetadata, number: u8) -> Option<&str> {
    metadata
        .tracks
        .iter()
        .find(|track| track.number == number)
        .and_then(|track| track.title.as_deref())
}

fn track_artist(metadata: &ResolvedMetadata, number: u8) -> Option<String> {
    metadata
        .tracks
        .iter()
        .find(|track| track.number == number)
        .and_then(|track| track.artist.clone())
}

fn track_isrc(metadata: &ResolvedMetadata, number: u8) -> Option<String> {
    metadata
        .tracks
        .iter()
        .find(|track| track.number == number)
        .and_then(|track| track.isrc.clone())
}

/// 光盘标识（CDDB / MB DiscID / AR v1/v2）；任何一项失败都只留对应字段 `None`。
fn collect_disc_ids(toc: &Toc) -> DiscIdentifiers {
    let ar = ids::accurate_rip_ids(toc).ok();
    DiscIdentifiers {
        cddb_id: ids::cddb_id(toc).ok(),
        mb_discid: ids::mb_discid(toc).ok(),
        ar_id1: ar.as_ref().map(|ids| ids.id1),
        ar_id2: ar.as_ref().map(|ids| ids.id2),
        audio_tracks: u8::try_from(toc.audio_track_count()).ok(),
    }
}

/// 单轨 CRC 统计（读盘后一次算完；失败项记为 `None` + warning）。
struct TrackChecks {
    number: u8,
    eac_crc: Option<u32>,
    ar_checksums: Option<ArChecksums>,
    errors: u32,
    copy_ok: bool,
    /// R103：本轨 pre-emphasis 标志（来自读盘结果；log `Pre-emphasis` 字段）。
    pre_emphasis: bool,
    /// 接受轮经匹配轮次和本地 Copy CRC 核对后，用于 EAC 风格日志。
    test_crc: Option<u32>,
    repeat_read: Option<RepeatReadLog>,
    track_quality_percent: Option<f64>,
    /// M11③：EAC 风格精确峰值电平（0.0..=100.0；无 PCM 为 `None`）。
    peak_level_percent: Option<f64>,
}

/// `drive_repeat_rips` 为 `None` 时，PCM 来自 CTDB 修复，光驱 Test & Copy 不适用。
fn compute_track_checks(
    toc: &Toc,
    captured: &CapturedDisc,
    drive_repeat_rips: Option<u8>,
    warnings: &mut Vec<String>,
) -> Vec<TrackChecks> {
    let by_number: std::collections::BTreeMap<u8, &crate::cd::backend::CapturedTrack> = captured
        .tracks
        .iter()
        .map(|track| (track.number, track))
        .collect();
    let audio_tracks: Vec<crate::cd::toc::Track> = toc.audio_tracks().cloned().collect();
    let total = audio_tracks.len();
    audio_tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let pre_emphasis = captured.pre_emphasis_tracks.contains(&track.number);
            let Some(captured_track) = by_number.get(&track.number) else {
                warnings.push(format!("轨道 {} 无读盘结果，CRC 未计算", track.number));
                return TrackChecks {
                    number: track.number,
                    eac_crc: None,
                    ar_checksums: None,
                    errors: 0,
                    copy_ok: false,
                    pre_emphasis,
                    test_crc: None,
                    repeat_read: None,
                    track_quality_percent: None,
                    peak_level_percent: None,
                };
            };
            let pcm = captured_track.pcm_le_bytes.as_slice();
            let eac_crc = crc::eac_crc32(pcm);
            let peak_level_percent = Some(compute_eac_peak_level_percent(pcm));
            let is_first = index == 0;
            let is_last = index + 1 == total;
            let ar_checksums = match crc::ar_crc_v1_v2(pcm, is_first, is_last) {
                Ok(checksums) => Some(checksums),
                Err(error) => {
                    warnings.push(format!(
                        "轨道 {} 的 AccurateRip CRC 计算失败（{}），该轨不参与 AR",
                        track.number, error
                    ));
                    None
                }
            };
            let (repeat_read, test_crc, track_quality_percent) = if let Some(repeat_rips) =
                drive_repeat_rips.filter(|&count| count != CD_REPEAT_RIPS_DISABLED)
            {
                let missing = RepeatReadVerification::default();
                let verification = captured_track.read_verification.as_ref().unwrap_or(&missing);
                let matches_request = verification.required_matches == repeat_rips;
                let consistent = matches_request && verification.consistent();
                let matches_copy_crc = verification.output_crc == Some(eac_crc);
                if let Some(reported) = verification.output_crc.filter(|_| !matches_copy_crc) {
                    warnings.push(format!(
                        "轨道 {} 的 cyanrip 接受轮 EAC CRC32 {reported:08X} 与原始读盘 PCM \
                         的 Copy CRC {eac_crc:08X} 不一致（编码/解码链路或 PCM 偏移处理）",
                        track.number
                    ));
                }
                if !consistent {
                    let reason = if verification.limit_reached {
                        "已达重复上限仍未一致"
                    } else {
                        "接受轮或匹配轮次的 CRC 证据缺失、不足或不一致"
                    };
                    warnings.push(format!(
                        "轨道 {} 的重复读取校验未通过（原始读盘，cyanrip -Z {repeat_rips}，观测到 {} 轮）：{reason}",
                        track.number, verification.passes
                    ));
                }
                let repeat_read = RepeatReadLog {
                    required_matches: repeat_rips,
                    passes: verification.passes,
                    consistent,
                    matches_copy_crc,
                    limit_reached: verification.limit_reached,
                    crcs: verification.distinct_crcs(),
                };
                let test_crc = verification.output_crc.filter(|_| consistent && matches_copy_crc);
                let quality = (matches_request
                    && (consistent || verification.limit_reached)
                    && verification.passes >= verification.minimum_passes())
                    .then(|| verification.track_quality_percent());
                (Some(repeat_read), test_crc, quality)
            } else {
                (None, None, None)
            };
            let copy_ok = drive_repeat_rips.is_some_and(|repeat_rips| {
                captured_track.errors.is_empty()
                    && (repeat_rips == CD_REPEAT_RIPS_DISABLED || test_crc.is_some())
            });
            TrackChecks {
                number: track.number,
                eac_crc: Some(eac_crc),
                ar_checksums,
                errors: u32::try_from(captured_track.errors.len()).unwrap_or(u32::MAX),
                copy_ok,
                pre_emphasis,
                test_crc,
                repeat_read,
                track_quality_percent,
                peak_level_percent,
            }
        })
        .collect()
}

/// EAC 风格精确峰值电平（百分比，保留 1 位小数，向下截断）。
///
/// 取 16-bit LE 采样的最大绝对值：`floor(max_abs * 1000 / 32768) / 10`。
/// 因此 `i16::MIN`（-32768）→ 100.0，`i16::MAX`（32767）→ 99.9，静音 → 0.0。
fn compute_eac_peak_level_percent(pcm: &[u8]) -> f64 {
    let max_abs: u32 = pcm
        .chunks_exact(2)
        .map(|bytes| i32::from(i16::from_le_bytes([bytes[0], bytes[1]])).unsigned_abs())
        .max()
        .unwrap_or(0);
    ((f64::from(max_abs) * 1000.0 / 32768.0).floor()) / 10.0
}

/// 按 **TOC 音频轨顺序**拼接纯音频区 PCM（整轨镜像与 CTDB 共用；不含 HTOA）。
///
/// 不能直接按 `captured.tracks` 顺序拼：后端若乱序/错序返回，整轨镜像会音轨错序。
fn build_audio_image_pcm(toc: &Toc, captured: &CapturedDisc) -> Vec<u8> {
    let by_number: std::collections::BTreeMap<u8, &[u8]> = captured
        .tracks
        .iter()
        .map(|track| (track.number, track.pcm_le_bytes.as_slice()))
        .collect();
    let mut image = Vec::new();
    for track in toc.audio_tracks() {
        if let Some(pcm) = by_number.get(&track.number) {
            image.extend_from_slice(pcm);
        }
    }
    image
}

/// 整轨镜像 PCM：真实 HTOA 时 HTOA 前缀 + 按 TOC 顺序的全部音频轨。
fn build_image_pcm(toc: &Toc, captured: &CapturedDisc, htoa: HtoaStatus) -> Vec<u8> {
    if htoa.is_real() {
        if let Some(htoa_pcm) = &captured.htoa_pcm {
            let audio = build_audio_image_pcm(toc, captured);
            let mut image = Vec::with_capacity(htoa_pcm.len() + audio.len());
            image.extend_from_slice(htoa_pcm);
            image.extend_from_slice(&audio);
            return image;
        }
    }
    build_audio_image_pcm(toc, captured)
}

/// 读盘结果完整性校验：轨号集合必须与 TOC 音频轨一致、每轨长度必须等于 TOC
/// 精确帧长（缺轨/多轨/截断都快速失败，绝不静默编码残缺 PCM）。
fn validate_captured(toc: &Toc, captured: &CapturedDisc) -> Result<(), RipError> {
    let expected_numbers: Vec<u8> = toc.audio_tracks().map(|track| track.number).collect();
    if captured.tracks.len() != expected_numbers.len() {
        return Err(RipError::new(
            "CD_PCM_INCOMPLETE",
            format!(
                "读盘结果轨道数 {} ≠ TOC 音频轨数 {}（后端返回不完整）",
                captured.tracks.len(),
                expected_numbers.len()
            ),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for track in &captured.tracks {
        if !seen.insert(track.number) {
            return Err(RipError::new(
                "CD_PCM_INCOMPLETE",
                format!("读盘结果轨道号 {} 重复", track.number),
            ));
        }
        if !expected_numbers.contains(&track.number) {
            return Err(RipError::new(
                "CD_PCM_INCOMPLETE",
                format!(
                    "读盘结果含 TOC 之外的轨道 {}（TOC 音频轨：{expected_numbers:?}）",
                    track.number
                ),
            ));
        }
        let Some(expected_bytes) = toc
            .audio_track_length_frames_by_number(track.number)
            .and_then(|frames| usize::try_from(frames).ok())
            .and_then(|frames| frames.checked_mul(crate::cd::toc::BYTES_PER_SECTOR as usize))
        else {
            return Err(RipError::new(
                "CD_PCM_INCOMPLETE",
                format!(
                    "TOC 轨道 {} 的音频区长度非法（无法计算应有 PCM 长度）",
                    track.number
                ),
            ));
        };
        if track.pcm_le_bytes.len() != expected_bytes {
            return Err(RipError::new(
                "CD_PCM_INCOMPLETE",
                format!(
                    "轨道 {} 的 PCM 长度 {} 字节 ≠ TOC 应有 {expected_bytes} 字节（后端截断/错轨）",
                    track.number,
                    track.pcm_le_bytes.len()
                ),
            ));
        }
    }
    for number in expected_numbers {
        if !seen.contains(&number) {
            return Err(RipError::new(
                "CD_PCM_INCOMPLETE",
                format!("读盘结果缺少 TOC 轨道 {number} 的 PCM"),
            ));
        }
    }
    Ok(())
}

/// 单轨 CRC 结果 → 结果 DTO 用列表。
fn build_track_outputs(
    checks: &[TrackChecks],
    metadata: &ResolvedMetadata,
    outputs: &[OutputFile],
) -> Vec<TrackOutput> {
    let split_file_names: std::collections::BTreeMap<u8, String> = outputs
        .iter()
        .filter(|output| output.kind == OutputKind::Track)
        .filter_map(|output| {
            output.track_number.map(|number| {
                (
                    number,
                    output
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            })
        })
        .collect();
    checks
        .iter()
        .map(|checks| TrackOutput {
            number: checks.number,
            title: metadata
                .tracks
                .iter()
                .find(|track| track.number == checks.number)
                .and_then(|track| track.title.clone()),
            file_name: split_file_names.get(&checks.number).cloned(),
            eac_crc: checks.eac_crc,
            ar_v1: checks.ar_checksums.as_ref().map(|value| value.v1),
            ar_v2: checks.ar_checksums.as_ref().map(|value| value.v2),
            errors: checks.errors,
            copy_ok: checks.copy_ok,
        })
        .collect()
}

/// 写 EAC 风格 log + JSON sidecar，返回 `(text_path, json_path)`。
///
/// `settings` 是**最终采用那一轮**的实际读盘参数（重抓时会提高重读次数）；
/// `read_attempts` 记录读盘尝试历史（R95：触发自动重抓时写入 log 的 `read_mode.attempts`）。
#[allow(clippy::too_many_arguments)]
fn write_log(
    destination: &Path,
    stem: &str,
    toc: &Toc,
    checks: &[TrackChecks],
    original_checks: &[TrackChecks],
    metadata: &ResolvedMetadata,
    identity: &Option<DriveIdentity>,
    offset: &OffsetResolution,
    settings: &ReadSettings,
    read_attempts: &[ReadAttemptReport],
    htoa: HtoaStatus,
    htoa_exported: bool,
    outputs: &[OutputFile],
    online: Option<&DiscOnlineReport>,
    ctdb: Option<&CtdbVerdict>,
    ctdb_repair: Option<&CtdbRepairReport>,
    lyrics: Option<&LyricsLog>,
    warnings: &[String],
    disc_ids: &DiscIdentifiers,
) -> Result<(PathBuf, PathBuf), RipError> {
    let disc_ids = disc_ids.clone();
    let identity = identity.as_ref();
    let track_logs = build_track_logs(toc, checks, metadata, outputs, online);
    let outputs_log: Vec<OutputFileLog> = outputs
        .iter()
        .map(|output| OutputFileLog {
            kind: output.kind,
            path: output
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| output.path.display().to_string()),
            sha256: output.sha256.clone(),
            size_bytes: Some(output.size_bytes),
        })
        .collect();
    let ctdb_log = ctdb.map(|verdict| CtdbLog {
        verdict: map_ctdb_verdict(verdict),
        per_track: Vec::new(),
    });
    // R104：CTDB repair 状态（应用/尝试/失败/未应用都写，禁止静默）。
    let ctdb_repair_log = ctdb_repair.map(|report| CtdbRepairLog {
        outcome: repair_log_outcome(report).to_string(),
        status: report.status.to_string(),
        code: report.error_code.map(str::to_string),
        message: report.message.clone(),
        entry_id: report.entry_id,
        confidence: report.confidence,
        npar: report.npar,
        // 偏移是 CD samples（立体声采样帧），不乘 2；修复偏移单独落盘。
        offset: report.offset,
        matched_offset: report.matched_offset,
        corrected_symbols: report.corrected_symbols,
        affected_sectors: u32::try_from(report.affected_sectors.len()).unwrap_or(u32::MAX),
        ctdb_id_before: report.ctdb_id_before,
        ctdb_id_after: report.ctdb_id_after,
        track_crcs_matched: report.track_crcs_matched,
        track_crcs_checked: report.track_crcs_checked,
        ar_recheck_after: report
            .ar_recheck
            .as_ref()
            .map(|recheck| recheck.after_summary.clone()),
        ar_recheck_outcome: report
            .ar_recheck
            .as_ref()
            .map(|recheck| recheck.after_outcome.as_str().to_string()),
        verify: repair_verify_label(report).to_string(),
        encoding_source: if report.used_for_encoding {
            "ctdb_repaired"
        } else {
            "original_read"
        }
        .to_string(),
        used_for_encoding: report.used_for_encoding,
        original_track_reads: if report.used_for_encoding {
            original_checks
                .iter()
                .map(|track| OriginalTrackReadLog {
                    number: track.number,
                    test_crc: track.test_crc,
                    copy_crc: track.eac_crc,
                    copy_ok: track.copy_ok,
                    repeat_read: track.repeat_read.clone(),
                })
                .collect()
        } else {
            Vec::new()
        },
        patched_files: report
            .patched_files
            .iter()
            .map(|file| {
                std::path::Path::new(&file.path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.path.clone())
            })
            .collect(),
        attempts: report
            .attempts
            .iter()
            .map(|attempt| {
                format!(
                    "entry={} npar={} result={} ({})",
                    attempt
                        .entry_id
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    attempt.npar,
                    attempt.result,
                    attempt.message
                )
            })
            .collect(),
        elapsed_ms: report.elapsed_ms,
    });
    // 偏移未验证的 warning 已由 `resolve_offset` 写入 warnings；这里不再重复追加。
    let notes = warnings.to_vec();
    let htoa_unverified = matches!(htoa, HtoaStatus::Unverified { .. });
    let htoa_log = HtoaLog {
        present: htoa.is_real(),
        frames: htoa.frames().unwrap_or(0),
        kept_separate: htoa_exported,
        file_name: htoa_exported.then(|| encoder::HTOA_FILE_NAME.to_string()),
        unverified: htoa_unverified,
        unverified_reason: htoa_unverified.then(|| {
            "候选 INDEX 00 区间（>150 帧）没有可核对的 PCM（读盘结果缺失或长度不符）：\
             未认定 HTOA、未导出，不代表该盘没有隐藏轨"
                .to_string()
        }),
    };
    let log = RipLog {
        schema_version: log::LOG_SCHEMA_VERSION,
        generated_at: crate::deps::manifest::system_time_to_iso8601(SystemTime::now()),
        tool: ToolInfo {
            name: "Blushift".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        album_performer: metadata.album_artist.clone(),
        album_title: metadata.album.clone(),
        // R100：EAC log / JSON sidecar 记录实际选中的元数据来源（None = 不写）。
        metadata_source: metadata.metadata_source.clone(),
        // R107：歌词来源/状态（未启用为 None；正文不落日志）。
        lyrics: lyrics.cloned(),
        identifiers: disc_ids,
        drive: DriveLogInfo {
            vendor: identity
                .map(|value| value.vendor.clone())
                .unwrap_or_default(),
            product: identity
                .map(|value| value.product.clone())
                .unwrap_or_default(),
            firmware: identity
                .map(|value| value.revision.clone())
                .filter(|value| !value.is_empty()),
            read_offset: offset.offset,
            offset_source: offset.source,
            offset_submissions: offset.submissions,
            offset_table_source: offset.table_origin,
            offset_table_records: offset.table_records,
            offset_table_date: offset.table_date.clone(),
            offset_verified: offset.verified,
            offset_calibration: offset.calibration.as_ref().map(|calibration| {
                OffsetCalibrationLog {
                    source: calibration.origin.as_str().to_string(),
                    verified: calibration.verified,
                    reference_disc: calibration.reference_disc.clone(),
                    ar_confidence: calibration.ar_confidence,
                    reference_disc_id: calibration.reference_disc_id,
                    fingerprint_match: calibration.fingerprint_match,
                    tracks_confirmed: calibration.tracks_confirmed,
                    tracks_total: calibration.tracks_total,
                }
            }),
        },
        // 与后端实际读盘参数同源（`read_settings`/`retry_read_settings`）。
        // `ReadModeLog::from_read_settings` 按实际 `-P` 级别生成模式描述，并只记录
        // 当前 cyanrip 后端确认使用的能力（C2/accurate stream/cache defeat = false）；
        // 不能把请求值/未验证能力写成 Yes，也不能在 `-P 0/1` 写 Secure。
        read_mode: ReadModeLog::from_read_settings(
            settings,
            u8::try_from(read_attempts.len().max(1)).unwrap_or(u8::MAX),
            u8::try_from(read_attempts.len().saturating_sub(1)).unwrap_or(u8::MAX),
        ),
        gap_policy: GapPolicy::AppendedToPrevious.label().to_string(),
        htoa: htoa_log,
        toc: RipLog::toc_table_from(toc),
        tracks: track_logs,
        ctdb: ctdb_log,
        ctdb_repair: ctdb_repair_log,
        outputs: outputs_log,
        notes,
    };
    let text = log.render_text();
    let text_path = destination.join(format!("{stem}.log"));
    fs::write(&text_path, text.as_bytes()).map_err(|error| {
        RipError::new(
            "CD_LOG_WRITE_FAILED",
            format!("写入 log 失败（{}）：{error}", text_path.display()),
        )
    })?;
    let json = log.render_json().map_err(|error| {
        RipError::new(
            "CD_LOG_WRITE_FAILED",
            format!("序列化 JSON sidecar 失败：{error}"),
        )
    })?;
    let json_path = destination.join(format!("{stem}.log.json"));
    fs::write(&json_path, json.as_bytes()).map_err(|error| {
        RipError::new(
            "CD_LOG_WRITE_FAILED",
            format!("写入 JSON sidecar 失败（{}）：{error}", json_path.display()),
        )
    })?;
    Ok((text_path, json_path))
}

/// 逐轨 log 数据（AR 结论按在线结果映射；离线/关闭如实标注）。
fn build_track_logs(
    toc: &Toc,
    checks: &[TrackChecks],
    metadata: &ResolvedMetadata,
    outputs: &[OutputFile],
    online: Option<&DiscOnlineReport>,
) -> Vec<TrackLog> {
    let sha_by_track: std::collections::BTreeMap<u8, (Option<String>, Option<String>)> = outputs
        .iter()
        .filter(|output| output.kind == OutputKind::Track)
        .filter_map(|output| {
            output.track_number.map(|number| {
                (
                    number,
                    (
                        Some(
                            output
                                .path
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        ),
                        output.sha256.clone(),
                    ),
                )
            })
        })
        .collect();
    checks
        .iter()
        .enumerate()
        .map(|(index, checks)| {
            let track = toc
                .audio_tracks()
                .nth(index)
                .cloned()
                .unwrap_or_else(|| crate::cd::toc::Track::audio(checks.number, 0));
            let ar = ar_verdict_for(index, online);
            let (file_name, sha256) = sha_by_track
                .get(&checks.number)
                .cloned()
                .unwrap_or((None, None));
            TrackLog {
                number: checks.number,
                filename: file_name,
                title: metadata
                    .tracks
                    .iter()
                    .find(|meta| meta.number == checks.number)
                    .and_then(|meta| meta.title.clone()),
                start_lba: track.start_lba,
                length_frames: toc
                    .audio_track_length_frames_by_number(checks.number)
                    .unwrap_or(0),
                pregap_frames: track.pregap_frames(),
                // M11③：由捕获 PCM 计算的精确 EAC 峰值电平（无 PCM 为 None）。
                peak_level_percent: checks.peak_level_percent,
                pre_emphasis: checks.pre_emphasis,
                track_quality_percent: checks.track_quality_percent,
                test_crc: checks.test_crc,
                eac_crc: checks.eac_crc,
                ar_v1: checks.ar_checksums.as_ref().map(|value| value.v1),
                ar_v2: checks.ar_checksums.as_ref().map(|value| value.v2),
                ar,
                sha256,
                copy_ok: checks.copy_ok,
                errors: checks.errors,
                repeat_read: checks.repeat_read.clone(),
            }
        })
        .collect()
}

/// 第 `audio_index`（0 基）音频轨的 AR 结论。
fn ar_verdict_for(audio_index: usize, online: Option<&DiscOnlineReport>) -> ArVerdict {
    let Some(online) = online else {
        return ArVerdict::NotChecked;
    };
    match online.ar.status {
        ArStatus::Verified | ArStatus::Partial | ArStatus::NotVerified => {
            let Some(matches) = &online.ar.matches else {
                return ArVerdict::NotChecked;
            };
            let Some(track) = matches
                .tracks
                .iter()
                .find(|candidate| candidate.track == audio_index + 1)
            else {
                return ArVerdict::NotChecked;
            };
            if track.verified() {
                ArVerdict::Accurate {
                    confidence: track.confidence,
                    version: if track.v2_hit { 2 } else { 1 },
                }
            } else {
                ArVerdict::Inaccurate {
                    // 本地一轨未命中时 `max_confidence`（仅命中轨）恒为 0；
                    // 用数据库全部记录的最大 confidence 才是真实可提交数。
                    db_max_confidence: matches.database_max_confidence,
                }
            }
        }
        ArStatus::NotListed => ArVerdict::DatabaseMissing,
        ArStatus::Offline | ArStatus::Error => ArVerdict::NetworkError,
        ArStatus::NotChecked => ArVerdict::NotChecked,
    }
}

fn map_ctdb_verdict(verdict: &CtdbVerdict) -> LogCtdbVerdict {
    match verdict {
        CtdbVerdict::Verified(verified) => LogCtdbVerdict::Verified {
            confidence: verified.confidence,
            // F4（P1-1）：`Some(0)` 归一化为 `None`（精确 offset 0 命中），
            // 避免旧 log 消费者把 0 当成「跨压片偏移」。
            matched_offset: verified.matched_offset.filter(|&offset| offset != 0),
            // F4（P2-5）+ 审计：逐轨 checked/mismatch 即使为 0 也必须落盘。
            track_crcs_checked: verified.track_crcs_checked,
            track_crc_mismatches: verified.track_crc_mismatches,
            // 可得的 entry 定位信息：entry 下标 + 本地重算 CTDBID（不伪造数据库 id）。
            entry_index: Some(verified.entry_index),
            ctdb_id: Some(verified.ctdb_id),
        },
        CtdbVerdict::Mismatch { .. } => LogCtdbVerdict::Differs { samples: None },
        CtdbVerdict::Unknown => LogCtdbVerdict::NotFound,
        CtdbVerdict::Unavailable { .. } => LogCtdbVerdict::Error {
            // 只有已知「整盘命中但逐轨 CRC 失败」才改变日志文案；普通网络/离线
            // 仍输出原来的 `lookup/verification error`。
            track_crc_verify_failed: ctdb_track_crc_verify_failure_message(verdict).is_some(),
        },
    }
}

/// CTDB「整盘 CTDBID 命中、但逐轨 CRC 长度/内容不符或本地不可算」的已知校验失败。
fn ctdb_track_crc_verify_failure_message(verdict: &CtdbVerdict) -> Option<&str> {
    let CtdbVerdict::Unavailable { message, .. } = verdict else {
        return None;
    };
    (verdict.failure_code() == Some(CTDB_TRACK_CRC_VERIFY_FAILED_CODE)).then_some(message.as_str())
}

/// 选择并**独占创建**唯一输出子目录：`<输出根>/<stem>`；同名已存在时依次
/// `" (2)"` … `" (99)"`。
///
/// 用 `fs::create_dir`（不是 `exists` 检查）消除 TOCTOU：并发抓轨同时提交同名
/// 专辑时只有一个能拿到目录。返回的目录已创建，失败时由 [`DestinationGuard`]
/// 回滚删除（保证「失败不留半成品」）。
fn create_unique_destination(output_dir: &Path, stem: &str) -> Result<PathBuf, RipError> {
    for attempt in 1..=99u32 {
        let name = if attempt == 1 {
            stem.to_string()
        } else {
            format!("{stem} ({attempt})")
        };
        let candidate = output_dir.join(name);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(RipError::new(
                    "CD_OUTPUT_DIR_INVALID",
                    format!("创建输出目录失败（{}）：{error}", candidate.display()),
                ));
            }
        }
    }
    Err(RipError::new(
        "CD_OUTPUT_EXISTS",
        format!(
            "输出目录下同名专辑目录已存在（{}，已尝试 99 个后缀）；请更换输出目录或清理旧结果",
            output_dir.display()
        ),
    ))
}

/// 产物目标目录回滚守卫：提交前任何失败（移动中途 / log 写入失败）都会删除
/// **整个**目标目录，确保失败不留半成品。
struct DestinationGuard {
    path: PathBuf,
    committed: bool,
}

impl DestinationGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// 标记全部产物已成功落盘（此后 Drop 不再删除目录）。
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for DestinationGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// 移动单个文件（同卷 rename；跨卷降级为 copy+remove）。
fn move_file(source: &Path, target: &Path) -> Result<(), RipError> {
    match fs::rename(source, target) {
        Ok(()) => Ok(()),
        Err(rename_error) => match fs::copy(source, target) {
            Ok(_) => {
                let _ = fs::remove_file(source);
                Ok(())
            }
            Err(copy_error) => Err(RipError::new(
                "CD_IO_ERROR",
                format!(
                    "移动产物失败（{} → {}）：rename {rename_error}；copy {copy_error}",
                    source.display(),
                    target.display()
                ),
            )),
        },
    }
}

/// 写 UTF-8 文本文件（无 BOM）。
fn write_text_file(path: &Path, text: &str) -> Result<(), RipError> {
    fs::write(path, text.as_bytes()).map_err(|error| {
        RipError::new(
            "CD_IO_ERROR",
            format!("写入文件失败（{}）：{error}", path.display()),
        )
    })
}

/// 写 patched 整盘 WAV（44 字节 RIFF/WAVE 头 + 16-bit stereo LE 44.1 kHz PCM）。
///
/// 流式写入（不额外克隆整盘 PCM），供 R99 CTDB 云端纠错的 patched 结果落盘。
fn write_pcm_wav(path: &Path, pcm: &[u8]) -> Result<(), RipError> {
    use std::io::Write as _;
    let data_bytes = u32::try_from(pcm.len()).map_err(|_| {
        RipError::new(
            "CD_IO_ERROR",
            format!("patched PCM 过大（{} 字节）无法写入 WAV", pcm.len()),
        )
    })?;
    let data_size = data_bytes.to_le_bytes();
    let riff_size = data_bytes
        .checked_add(36)
        .ok_or_else(|| RipError::new("CD_IO_ERROR", "WAV 头大小溢出".to_string()))?
        .to_le_bytes();
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&riff_size);
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    header.extend_from_slice(&1u16.to_le_bytes()); // PCM
    header.extend_from_slice(&2u16.to_le_bytes()); // stereo
    header.extend_from_slice(&44_100u32.to_le_bytes());
    header.extend_from_slice(&176_400u32.to_le_bytes()); // byte rate = 44100*2*2
    header.extend_from_slice(&4u16.to_le_bytes()); // block align
    header.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_size);
    let mut file = fs::File::create(path).map_err(|error| {
        RipError::new(
            "CD_IO_ERROR",
            format!("创建 patched WAV 失败（{}）：{error}", path.display()),
        )
    })?;
    file.write_all(&header)
        .and_then(|()| file.write_all(pcm))
        .and_then(|()| file.flush())
        .map_err(|error| {
            RipError::new(
                "CD_IO_ERROR",
                format!("写入 patched WAV 失败（{}）：{error}", path.display()),
            )
        })
}

/// staging 内唯一文件名：`<stem> (<suffix>).<ext>`，撞名时追加序号。
fn unique_staged_file_name(dir: &Path, stem: &str, extension: &str, suffix: &str) -> String {
    for index in 0..32 {
        let name = if index == 0 {
            format!("{stem} ({suffix}).{extension}")
        } else {
            format!("{stem} ({suffix} {index}).{extension}")
        };
        if !dir.join(&name).exists() {
            return name;
        }
    }
    format!("{stem} ({suffix}).{extension}")
}

/// R104：repair 结果分类（`applied` / `attempted` / `failed` / `not_applied`）。
///
/// - `applied`：复核通过且 patched PCM 已用于最终产物编码；
/// - `attempted`：尝试过 parity 下载/解码但未成功（含复核失败/取消）；
/// - `failed`：未产生任何尝试就失败（如门禁/网络前置失败）；
/// - `not_applied`：因门禁不满足而未尝试（无需修复/未确认/不适用等）。
fn repair_log_outcome(report: &CtdbRepairReport) -> &'static str {
    if report.used_for_encoding {
        "applied"
    } else if report.status == "applied" || !report.attempts.is_empty() {
        // 修复已成功但最终重编码回退原始 PCM：仍按「已尝试」报告，绝不写 applied。
        "attempted"
    } else if matches!(report.status, "failed" | "cancelled") {
        "failed"
    } else {
        "not_applied"
    }
}

/// R104/R129：repair 复核结论标签。
///
/// - `passed`：`applied` **且有逐轨 CRC 证据**（`track_crcs_checked > 0` 且
///   `track_crcs_matched == track_crcs_checked`）；
/// - `passed_whole_disc_only`：`applied` 且修后 CTDBID 命中，但数据库未给
///   trackcrcs；只能声称整盘 CTDBID 通过，**不得**声称
///   逐轨通过；
/// - `failed`：修复失败/取消或逐轨统计自相矛盾；
/// - `not_run`：未应用/未触发。
fn repair_verify_label(report: &CtdbRepairReport) -> &'static str {
    match report.status {
        "applied" => match (report.track_crcs_checked, report.track_crcs_matched) {
            (Some(checked), Some(matched)) if checked > 0 && matched == checked => "passed",
            (Some(0), Some(0)) | (None, None) => "passed_whole_disc_only",
            _ => "failed",
        },
        "failed" | "cancelled" => "failed",
        _ => "not_run",
    }
}

#[derive(Debug)]
enum CdManifestVerifyBlock {
    Failed(String),
    Incomplete(String),
}

/// R128：SHA-256「成功清单」的 verify 门禁。
///
/// 返回 `Some` 表示校验失败或证据不足，保留产物并说明清单未生成的原因。
/// 规则（与 R93/R99/R104 既有语义一致，不改判抓轨本身成败）：
/// - AR：偏移已验证时，原始 PCM 的 `NotVerified` 或修复后 PCM 的实际 CRC 不匹配
///   （含部分匹配）阻止成功清单。未收录、离线和未校验无需阻止清单。
/// - CTDB `Unavailable`：只有带已知码
///   `CD_ONLINE_CTDB_TRACK_CRC_VERIFY_FAILED`（整盘 CTDBID 命中但逐轨 CRC 长度/
///   内容不符或本地不可算）才拒绝；普通网络/离线/服务器/取消等 `Unavailable`
///   保持原策略（不拒绝，由结果页如实显示「未校验」）。
/// - CTDB：`Mismatch` 阻止清单。偏移未验证时结论不确定；偏移已验证时，可由
///   实际用于最终产物的修复结果解除门禁，前提是命中所选条目的目标 CTDBID 且所有音频轨复核通过。
fn cd_manifest_verify_gate(
    request: &RipRequest,
    offset_verified: bool,
    audio_track_count: usize,
    online: Option<&DiscOnlineReport>,
    ctdb: Option<&CtdbVerdict>,
    ctdb_repair: Option<&CtdbRepairReport>,
    repair_applied: bool,
) -> Option<CdManifestVerifyBlock> {
    if request.accurate_rip && offset_verified {
        if repair_applied {
            if let Some(recheck) = ctdb_repair.and_then(|repair| repair.ar_recheck.as_ref())
                && matches!(
                    recheck.after_outcome,
                    VerificationOutcome::ChecksumMismatch | VerificationOutcome::Partial
                )
            {
                return Some(CdManifestVerifyBlock::Failed(format!(
                    "CTDB 修复后 AccurateRip 复核发现 CRC 不匹配（{}/{} 轨命中）",
                    recheck.after_verified_tracks, recheck.after_total_tracks
                )));
            }
        } else if online.is_some_and(|report| report.ar.status == ArStatus::NotVerified) {
            return Some(CdManifestVerifyBlock::Failed(
                "AccurateRip 校验不通过（逐轨 CRC 与数据库不一致）".to_string(),
            ));
        }
    }
    // 已知逐轨 CRC 校验失败：整盘 CTDBID 命中但逐轨长度/内容不符或本地不可算。
    // 这是确定的校验失败，不能生成「成功清单」；普通离线/网络错误不带该码，
    // 仍按既有策略放行（仅结果页标注未校验）。
    if let Some(reason) = ctdb.and_then(ctdb_track_crc_verify_failure_message) {
        return Some(CdManifestVerifyBlock::Failed(format!(
            "CTDB 逐轨 CRC 校验失败（{CTDB_TRACK_CRC_VERIFY_FAILED_CODE}）：整盘 CTDBID 命中，\
             但逐轨 CRC 长度/内容不符或本地逐轨 CRC 不可计算；{reason}"
        )));
    }
    if let Some(CtdbVerdict::Mismatch {
        expected, actual, ..
    }) = ctdb
    {
        if !offset_verified {
            return Some(CdManifestVerifyBlock::Incomplete(format!(
                "读偏移未验证，CTDB 不匹配（本地 CTDBID {actual:#010x} ≠ 数据库 {expected:#010x}），不能据此判定坏盘。请先复核读偏移"
            )));
        }
        let Some(repair) = ctdb_repair.filter(|report| repair_applied && report.used_for_encoding)
        else {
            return Some(CdManifestVerifyBlock::Failed(format!(
                "原始 PCM 的 CTDBID {actual:#010x} 与数据库 {expected:#010x} 不匹配，最终产物未应用已复核的修复"
            )));
        };
        if !repair.has_verified_target_ctdb_id() {
            return Some(CdManifestVerifyBlock::Failed(
                "CTDB 修复后整盘 CRC 未通过所选条目的目标 CTDBID 复核".to_string(),
            ));
        }
        if repair.track_crcs_checked != repair.track_crcs_matched {
            return Some(CdManifestVerifyBlock::Failed(
                "CTDB 修复后逐轨 CRC 复核未全通过".to_string(),
            ));
        }
        let checked = repair.track_crcs_checked.unwrap_or(0);
        if checked == 0 || checked as usize != audio_track_count {
            return Some(CdManifestVerifyBlock::Incomplete(format!(
                "CTDB 修复后缺少完整逐轨 CRC 证据（{checked}/{audio_track_count} 轨已复核）"
            )));
        }
    }
    None
}

/// R99：CTDB repair 报告的 JSON sidecar（可复制诊断；不含 PCM 本体）。
///
/// 偏移单位固定为 CD samples（立体声采样帧），**不乘 2**；`repairOffset` 是本次
/// 修复实际使用的跨压片偏移（`null` = 未使用/未匹配）。`verify=passed` 只在
/// 逐轨 CRC 证据齐全时出现，否则是 `passed_whole_disc_only`。
fn ctdb_repair_json(report: &CtdbRepairReport) -> Option<String> {
    let track_crcs_evidence = match (report.track_crcs_checked, report.track_crcs_matched) {
        (Some(checked), Some(matched)) if checked > 0 && matched == checked => {
            "per_track_all_matched"
        }
        (Some(0), Some(0)) | (None, None) => "unavailable",
        _ => "per_track_mismatch",
    };
    let value = serde_json::json!({
        "task": "ctdb-repair",
        "experimental": true,
        "status": report.status,
        "errorCode": report.error_code,
        "message": report.message,
        "entryId": report.entry_id,
        "confidence": report.confidence,
        "npar": report.npar,
        "strideSymbols": report.stride_symbols,
        "parityUrl": report.parity_url,
        "offset": report.offset,
        "offsetUnits": "samples (stereo sample-pairs; not multiplied by 2)",
        "repairOffset": report.matched_offset,
        "correctedSymbols": report.corrected_symbols,
        "streamsWithErrors": report.streams_with_errors,
        "affectedSectors": report.affected_sectors,
        "sectorRanges": report
            .sector_ranges
            .iter()
            .map(|(start, end)| serde_json::json!([start, end]))
            .collect::<Vec<_>>(),
        "ctdbIdBefore": report.ctdb_id_before.map(|value| format!("{value:08X}")),
        "ctdbIdAfter": report.ctdb_id_after.map(|value| format!("{value:08X}")),
        "trackCrcsMatched": report.track_crcs_matched,
        "trackCrcsChecked": report.track_crcs_checked,
        "trackCrcsEvidence": track_crcs_evidence,
        "arRecheck": report.ar_recheck,
        "patchedFiles": report.patched_files,
        "usedForEncoding": report.used_for_encoding,
        "repairOutcome": repair_log_outcome(report),
        "verify": repair_verify_label(report),
        "encodingSource": if report.used_for_encoding {
            "ctdb_repaired"
        } else {
            "original_read"
        },
        "attempts": report.attempts,
        "elapsedMs": report.elapsed_ms,
        "note": "repair 成功且复核通过时，最终 FLAC/CUE/log 由 patched PCM 重新编码；patched WAV 仅作证据保留（原始读盘逐轮记录/原始 CTDBID 未被覆盖）。偏移以 CD samples（立体声采样帧）计，不乘 2；没有逐轨 CRC 证据时 verify 为 passed_whole_disc_only，绝不声称逐轨通过。",
    });
    serde_json::to_string_pretty(&value).ok()
}

/// 产物条目（大小 + SHA-256）。
fn describe_output(kind: OutputKind, track_number: Option<u8>, path: &Path) -> OutputFile {
    let size_bytes = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let sha256 = log::sha256_file(path).ok();
    OutputFile {
        kind,
        path: path.to_path_buf(),
        track_number,
        size_bytes,
        sha256,
    }
}

/// 每轨之前累计的音频帧数（读盘进度换算整体百分比用）。
fn track_frames_before(toc: &Toc, track_number: u8) -> u64 {
    let mut total = 0u64;
    for track in toc.audio_tracks() {
        if track.number >= track_number {
            break;
        }
        total = total.saturating_add(
            toc.audio_track_length_frames_by_number(track.number)
                .unwrap_or(0) as u64,
        );
    }
    total
}

/// 读盘设置（后端参数与 log 的 `read_mode` 字段共用同一份定义）。
///
/// R95/R96：paranoid 级别、`-r` 验证轮次、`-Z` 重复校验次数来自用户设置（请求已校验范围）。
///
/// R226：`-O`（lead-in/lead-out overread）**默认关闭**（[`crate::cd::backend::CD_OVERREAD_DEFAULT`]）：
/// 真机 ASUS SDRW-08U7M-U USB 在 `-O` 下读末轨 lead-out 时会进入
/// libcdio-paranoia/驱动忙等（100% CPU、无 I/O、无进度行），cyanrip README 明确
/// 该选项不被驱动支持时可能 freeze；`-Z` 多遍重读会让该风险叠加。关闭后末轨末尾
/// 最多 |offset| samples 以静音补齐（EAC 默认行为；AR v1/v2 与 CTDBID 不受影响）。
/// 需要逐位 overread 的诊断/驱动可设 [`crate::cd::backend::CD_OVERREAD_ENV`] 显式开启。
fn read_settings(
    read_offset: i32,
    capture_htoa: bool,
    paranoia_level: u8,
    max_retries: u32,
    repeat_rips: u8,
) -> ReadSettings {
    // M2/P2-4：`-Z repeat_rips` 至少需要 repeat_rips+1 轮验证读取；兼容旧预设
    // （如 `-r 5 -Z 5`），这里自动提升有效下限并在 `run_rip` 发出显式告警。
    let max_retries = if repeat_rips >= CD_REPEAT_RIPS_MIN {
        max_retries.max(u32::from(repeat_rips).saturating_add(1))
    } else {
        max_retries
    };
    ReadSettings {
        read_offset,
        paranoia_level,
        max_retries,
        repeat_rips,
        // 首轮不降速（None = 驱动默认/最大）；重抓轮由 `retry_read_settings` 降速。
        read_speed: None,
        c2_pointers: false,
        // R226：默认不 overread（环境变量显式开启时仍可恢复 R134 关 -O 兜底）。
        overread_leadin_leadout: overread_leadinout_from_env(),
        fill_missing_with_silence: true,
        // HTOA 候选区间必须读出来才能判定真实 HTOA；keep_htoa 只影响分轨是否单独输出。
        capture_htoa,
        read_stall: read_stall_policy_from_env(),
    }
}

/// R134：读盘停滞/恢复策略（测试可见；env 覆盖，非法值忽略并回落默认）。
///
/// - `BLUSHIFT_CD_STALL_TIMEOUT_SECS`：无进度秒数（默认 120；0 = 关闭检测）；
/// - `BLUSHIFT_CD_READ_TOTAL_TIMEOUT_SECS`：单次读盘总时长（默认 21600；0 = 关闭）。
///
/// 恢复策略固定为「关闭 `-O` overread 重试一次」：cyanrip README 明确 `-O` 不被驱动
/// 支持时可能 freeze；关闭后末轨末尾 |offset| samples 补静音（EAC 默认），通过
/// warning/结果 DTO/UI 如实向用户说明，不静默。
///
/// R226：读盘默认不再传 `-O`（见 [`read_settings`]），因此这里声明的恢复轮只会在
/// 用户/诊断显式开启 overread（`BLUSHIFT_CD_OVERREAD=1`）时才真正发生；仍作为
/// 停滞兜底保留（watchdog 判据是「120s 无任何 stdout 进度行」，与 overread 无关）。
pub fn read_stall_policy_from_env() -> ReadStallPolicy {
    fn secs_from_env(name: &str) -> Option<Option<Duration>> {
        let raw = std::env::var(name).ok()?;
        let secs = raw.trim().parse::<u64>().ok()?;
        Some((secs > 0).then(|| Duration::from_secs(secs)))
    }
    ReadStallPolicy {
        stall_timeout: secs_from_env("BLUSHIFT_CD_STALL_TIMEOUT_SECS")
            .unwrap_or(Some(Duration::from_secs(CD_READ_STALL_TIMEOUT_SECS))),
        total_timeout: secs_from_env("BLUSHIFT_CD_READ_TOTAL_TIMEOUT_SECS")
            .unwrap_or(Some(Duration::from_secs(CD_READ_TOTAL_TIMEOUT_SECS))),
        retry_without_overread: true,
        max_recovery_attempts: 1,
    }
}

/// R95/R96：第 `retry_round` 轮整盘重抓的读盘设置。
///
/// 换读策略（三重递进，全部有界）：
/// - **降速**：cyanrip `-S` 支持读速度（README「Sets the drive speed if possible」），
///   重抓轮把速度降到 [`CD_RETRY_READ_SPEED`]（若用户已设更低值则保持更低）；
/// - **提高 paranoia 验证轮次**：`-r` 提升到 `base × 2`（第 1 轮）/ `× 4`（第 2 轮），
///   上限 50（注意 `-r` 的检查粒度是 5 的倍数）；
/// - **提高重复校验次数**：`-Z` 至少保持用户设置（默认 2），坏盘重抓轮提升到 3；
///   **用户显式禁用 `-Z`（`repeat_rips = 0`）时保持禁用**，不静默重新启用多遍重复读。
///
/// 重试次数永远有界（轮次由 [`CD_MAX_RETRY_ROUNDS`] 限制），绝不无限循环。
fn retry_read_settings(base: &ReadSettings, retry_round: u8) -> ReadSettings {
    let mut settings = base.clone();
    settings.paranoia_level = CD_PARANOIA_LEVEL_MAX;
    let factor = 1u32 << u32::from(retry_round.min(4));
    settings.max_retries = base
        .max_retries
        .saturating_mul(factor)
        .clamp(CD_MAX_RETRIES_MIN, CD_MAX_RETRIES_MAX);
    // 坏盘重抓轮提高重复校验次数（最多 3 次一致，避免时间不可控）；`0`（禁用 -Z）
    // 保持 0——用户/档位显式关闭多遍重复读时不得在重抓轮偷偷打开。用户显式配置
    // 更高值（4/5）时保持不降级，且不超过 `CD_REPEAT_RIPS_MAX`。
    settings.repeat_rips = if base.repeat_rips == CD_REPEAT_RIPS_DISABLED {
        CD_REPEAT_RIPS_DISABLED
    } else {
        base.repeat_rips.max(3).min(CD_REPEAT_RIPS_MAX)
    };
    // 重抓轮降速（用户已设更低速度时保持更低）。
    settings.read_speed = Some(
        base.read_speed
            .unwrap_or(CD_RETRY_READ_SPEED)
            .min(CD_RETRY_READ_SPEED),
    );
    settings
}

/// R95：后端错误分类的稳定标签（事件/结果/错误 DTO 用，camelCase 字符串）。
fn backend_error_kind_label(kind: crate::cd::backend::BackendErrorKind) -> &'static str {
    use crate::cd::backend::BackendErrorKind;
    match kind {
        BackendErrorKind::NotSupported => "notSupported",
        BackendErrorKind::DeviceBusy => "deviceBusy",
        BackendErrorKind::ReadError => "readError",
        BackendErrorKind::ReadStall => "readStall",
        BackendErrorKind::Cancelled => "cancelled",
        BackendErrorKind::Io => "ioError",
        BackendErrorKind::Metadata => "metadata",
        BackendErrorKind::Internal => "internal",
    }
}

/// R95：按字符数截断（错误消息可能含多字节中文/超长 stderr）。
fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let truncated: String = text.chars().take(limit).collect();
    format!("{truncated}…")
}

/// R95：`[CD_READ_ERRORS]` 失败（逐轮 + 逐轨/位置 + 读偏移状态），绝不伪造成功。
///
/// 参数：
/// - `attempts`：每次读盘尝试记录（首轮 + 自动重抓轮次）；
/// - `best`：错误最少的一次「带错误结果」（若后端能返回 PCM；cyanrip 通常返回 Err）；
/// - `last_error`：最后一次后端错误（附原始诊断，便于复制反馈）；
/// - `offset`：读偏移解析结果（未验证时必须提醒 AR 结论不可靠）。
fn read_errors_failure(
    attempts: &[ReadAttemptReport],
    best: Option<(&CapturedDisc, u32)>,
    last_error: Option<&crate::cd::backend::BackendError>,
    offset: &OffsetResolution,
) -> RipError {
    let mut round_lines: Vec<String> = Vec::new();
    for attempt in attempts {
        let round_label = if attempt.retry_round == 0 {
            "首轮".to_string()
        } else {
            format!("第 {} 轮重抓", attempt.retry_round)
        };
        let kind = attempt.error_kind.unwrap_or("ok");
        round_lines.push(format!(
            "{round_label}（第 {}/{} 次尝试，{kind}）：{}",
            attempt.attempt,
            attempts.len().max(1),
            attempt.message
        ));
    }
    let rounds_text = if round_lines.is_empty() {
        "没有可用的读盘尝试记录".to_string()
    } else {
        round_lines.join("；")
    };
    // 逐轨错误/位置：优先用「错误最少」结果的每轨错误；否则使用后端记录的 LSN。
    let mut track_lines: Vec<String> = Vec::new();
    if let Some((disc, _)) = best {
        for track in &disc.tracks {
            if track.errors.is_empty() {
                continue;
            }
            let positions: Vec<String> = track
                .errors
                .iter()
                .take(8)
                .map(|error| format!("LBA {}", error.sector_lba))
                .collect();
            let suffix = if track.errors.len() > positions.len() {
                format!("，另 {} 处", track.errors.len() - positions.len())
            } else {
                String::new()
            };
            track_lines.push(format!(
                "轨道 {}：{} 个错误（{}{suffix}）",
                track.number,
                track.errors.len(),
                positions.join("、")
            ));
        }
    }
    if track_lines.is_empty() {
        let lsns: Vec<u32> = attempts
            .iter()
            .filter_map(|attempt| attempt.read_failure.as_deref())
            .flat_map(|failure| failure.failed_lsns.iter().copied())
            .collect();
        if !lsns.is_empty() {
            track_lines.push(format!(
                "后端报告的失败位置 LSN：{}",
                lsns.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
    }
    // R103：cyanrip 音频轨没有 LSN，但后端会用「错误首次出现时的读盘进度」给出
    // 估算 LBA（±1 帧量级）。仅在拿不到精确位置时展示，且明确标注「估算」。
    if track_lines.is_empty() {
        if let Some(estimated) = attempts
            .iter()
            .filter_map(|attempt| attempt.read_failure.as_deref())
            .find_map(ReadFailure::estimated_positions)
        {
            track_lines.push(format!(
                "{estimated}（按读盘进度估算，非精确扇区号；音频轨 `Frame read failed!` 不带 LSN）"
            ));
        }
    }
    if track_lines.is_empty() {
        track_lines.push(
            "后端没有给出可定位的每轨错误/LSN（cyanrip 音频轨的 `Frame read failed!` 不带位置，\
             且本次未捕获到可用于估算位置的错误进度；无法确定具体坏道位置）"
                .to_string(),
        );
    }
    let offset_text = match offset.source {
        crate::cd::log::OffsetSource::DefaultZero => {
            "读偏移未验证（默认 0）：若该光驱真实偏移非 0，可能是偏移错误而非盘面坏道，AR 结论同样不可靠"
        }
        crate::cd::log::OffsetSource::AccurateRipTable => {
            "读偏移来自官方 DriveOffsets 表（已校验），错误更可能是盘面/光驱问题；\
             大偏移时仅末轨末尾最多 |offset| samples 在无 -O 时可能静音，\
             AR/frame450 不受影响；若怀疑偏移未生效，可用 AccurateRip 参考盘复核\
             （CUETools 对偏移命中会报告「Offsetted by N」）"
        }
        crate::cd::log::OffsetSource::UserOverride => {
            "读偏移为用户手动覆盖（未经官方表校验），请确认偏移值正确后再判断是否为坏道"
        }
        crate::cd::log::OffsetSource::DriveCalibration => {
            "读偏移来自自动校准，AR 结论以本地 CRC 为准"
        }
    };
    let last_text = last_error
        .map(|error| {
            format!(
                "最后一次失败（{}）：{}",
                backend_error_kind_label(error.kind),
                truncate_chars(&error.message, 400)
            )
        })
        .unwrap_or_else(|| "最后一轮仍有未修正错误".to_string());
    let attempts_count = attempts.len().max(1);
    let extra_rounds = attempts_count.saturating_sub(1);
    RipError::new(
        "CD_READ_ERRORS",
        format!(
            "读盘在 {attempts_count} 次尝试（首轮 + {extra_rounds} 轮自动重抓，含降速/提高 -r/-Z）\
             后仍有未修正错误，未生成任何产物、也不伪造成功。逐轮：{rounds_text}。逐轨/位置：{track_text}。\
             {last_text}。{offset_text}。若同一位置在各轮均失败，疑似物理坏道/盘面损伤：\
             请清洁光盘后重试；重抓已自动降速并提高重复校验次数",
            track_text = track_lines.join("；"),
        ),
    )
}

fn total_audio_frames(toc: &Toc) -> u64 {
    toc.audio_tracks()
        .map(|track| {
            toc.audio_track_length_frames_by_number(track.number)
                .unwrap_or(0) as u64
        })
        .sum()
}

fn htoa_label(htoa: HtoaStatus) -> String {
    match htoa {
        HtoaStatus::NotCandidate => "无候选区间".to_string(),
        HtoaStatus::SilentPregap { frames } => {
            format!("候选 {frames} 帧为静音 pregap（非 HTOA）")
        }
        HtoaStatus::Real { frames } => format!("真实 HTOA（{frames} 帧）"),
        HtoaStatus::Unverified { frames } => {
            format!("候选 {frames} 帧但无法核对 PCM（不认定 HTOA）")
        }
    }
}

/// HTOA `Unverified` 的 warning 文本（W1：结果 warnings + log notes 都写入，
/// 明确「未验证/未导出」，不伪造已导出）。
fn htoa_unverified_warning(frames: u32) -> String {
    format!(
        "HTOA 候选 {frames} 帧（Track 01 INDEX 00 > 150 帧）但读盘结果没有可核对的该区间 PCM\
         （缺失或长度不符）：未认定、未导出 HTOA；若光盘确有隐藏轨，本次结果缺少这段音频"
    )
}

/// 探测错误 → 稳定错误码（沿用 R53 `ProbeError::code()`）。
fn probe_error_to_rip(error: ProbeError) -> RipError {
    let code = match error.code() {
        "CD_INVALID_DRIVE" => "CD_INVALID_DRIVE",
        "CD_NO_DISC" => "CD_NO_DISC",
        "CD_DEVICE_NOT_READY" => "CD_DEVICE_NOT_READY",
        "CD_ACCESS_DENIED" => "CD_ACCESS_DENIED",
        "CD_DEVICE_BUSY" => "CD_DEVICE_BUSY",
        "CD_IOCTL_UNSUPPORTED" => "CD_IOCTL_UNSUPPORTED",
        "CD_UDF_NOT_MOUNTED" => "CD_UDF_NOT_MOUNTED",
        "CD_DATA_DISC" => "CD_DATA_DISC",
        "CD_NOT_AUDIO" => "CD_NOT_AUDIO",
        "CD_MALFORMED_RESPONSE" => "CD_MALFORMED_RESPONSE",
        _ => "CD_IO_ERROR",
    };
    RipError::new(code, error.to_string())
}

fn map_backend_error(error: &crate::cd::backend::BackendError) -> RipError {
    use crate::cd::backend::BackendErrorKind;
    match error.kind {
        BackendErrorKind::Cancelled => RipError::cancelled(),
        BackendErrorKind::DeviceBusy => RipError::new(
            "CD_DEVICE_BUSY",
            format!("光驱被占用或后端无法读取：{}", error.message),
        ),
        BackendErrorKind::ReadError => RipError::new(
            "CD_READ_FAILED",
            format!("读盘出现不可恢复错误：{}", error.message),
        ),
        // R134：读盘停滞（盘尾 overread/驱动忙等）——后端已按策略尝试有界恢复；
        // 恢复仍失败时必须如实失败，绝不静默成功/生成成功清单。
        BackendErrorKind::ReadStall => RipError::new(
            "CD_READ_STALL",
            format!(
                "读盘停滞（已按策略尝试有界恢复；不生成成功产物/清单）：{}",
                error.message
            ),
        ),
        BackendErrorKind::NotSupported => RipError::new(
            "CD_BACKEND_UNSUPPORTED",
            format!("读盘后端不支持该操作：{}", error.message),
        ),
        BackendErrorKind::Io => RipError::new(
            "CD_IO_ERROR",
            format!("读盘进程/IO 错误：{}", error.message),
        ),
        BackendErrorKind::Metadata => RipError::new(
            "CD_PROBE_FAILED",
            format!("读盘元数据错误：{}", error.message),
        ),
        BackendErrorKind::Internal => RipError::new(
            "CD_INTERNAL_ERROR",
            format!("读盘后端内部错误：{}", error.message),
        ),
    }
}

fn cue_error_to_rip(error: crate::cd::cue::CueError) -> RipError {
    RipError::new(
        "CD_CUE_FAILED",
        format!("生成 CUE 失败（不伪造结果，已中止）：{error}"),
    )
}

fn encode_error_to_rip(error: crate::cd::encoder::EncodeError) -> RipError {
    let code: &'static str = match error.code() {
        "CD_ENCODER_INVALID_CONFIG" => "CD_ENCODER_INVALID_CONFIG",
        "CD_ENCODER_MISSING" => "CD_ENCODER_MISSING",
        "CD_ENCODER_SPAWN_FAILED" => "CD_ENCODER_SPAWN_FAILED",
        "CD_ENCODE_INVALID_PCM" => "CD_ENCODE_INVALID_PCM",
        "CD_ENCODE_PCM_MISMATCH" => "CD_ENCODE_PCM_MISMATCH",
        "CD_ENCODE_INVALID_CUESHEET" => "CD_ENCODE_INVALID_CUESHEET",
        "CD_ENCODE_INVALID_TAGS" => "CD_ENCODE_INVALID_TAGS",
        "CD_ENCODE_INVALID_PICTURE" => "CD_ENCODE_INVALID_PICTURE",
        "CD_ENCODE_VERIFY_FAILED" => "CD_ENCODE_VERIFY_FAILED",
        "CD_ENCODE_DISK_FULL" => "CD_ENCODE_DISK_FULL",
        "CD_ENCODE_FAILED" => "CD_ENCODE_FAILED",
        "CD_ENCODE_CANCELLED" => "CD_CANCELLED",
        "CD_ENCODE_IO_ERROR" => "CD_IO_ERROR",
        _ => "CD_ENCODE_FAILED",
    };
    RipError::new(code, error.to_string())
}

fn emit(progress: ProgressFn<'_>, value: RipProgress) {
    progress(value);
}

/// 把命令层定位到的偏移表加载为 `DriveOffsetTable`（无表/坏表都只降级）。
pub fn load_offset_table(path: Option<&Path>) -> Option<DriveOffsetTable> {
    let path = path?;
    match DriveOffsetTable::load(path) {
        Ok(table) => Some(table),
        Err(error) => {
            eprintln!(
                "[cd][warn] 读取 DriveOffsets.bin 失败（{}）：{error}；读偏移自动匹配不可用",
                path.display()
            );
            None
        }
    }
}

/// 工具就绪检查（命令层 `cd_tool_status` / 抓轨前置）。
pub fn missing_tools(tools: &ToolPaths) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if tools.cyanrip.is_none() {
        missing.push("cyanrip");
    }
    if tools.flac.is_none() {
        missing.push("flac");
    }
    missing
}

#[cfg(test)]
mod tests {
    mod ctdb_repair;

    use super::*;
    use crate::cd::backend::{
        BackendError, CapturedDisc, CapturedTrack, RipProgress as BackendRipProgress,
    };
    use crate::cd::encoder::{EncodeError, EncodeOutcome, EncodedFile};
    use crate::cd::online::accuraterip::ArMatchReport;
    use crate::cd::online::ctdb::CtdbVerified;
    use crate::cd::online::lrclib;
    use crate::cd::online::lyrics_settings::LyricsMode;
    use crate::cd::online::{
        ArReport, ArStatus, ArTrackMatch, CoverArtReport, CoverArtStatus, CtdbVerdict,
        DiscOnlineReport, MbReport, MbStatus,
    };
    use crate::cd::probe_win32::{
        CdProbeReport, CdTextInfo, CdTextTrack, ProbeErrorKind, StandardTocData, StandardTocEntry,
    };
    use crate::cd::toc::TrackKind;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 测试临时目录（Drop 清理；不触碰真实输出目录）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "blushift-r55-pipeline-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap_or_else(|error| {
                panic!("创建测试临时目录失败（{}）：{error}", path.display())
            });
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 测试 TOC：3 音频轨（with_htoa 时 Track 01 有 300 帧 INDEX 00 候选）。
    fn test_toc(with_htoa: bool) -> Toc {
        if with_htoa {
            Toc::from_layout(
                &[
                    (300, TrackKind::Audio, Some(0)),
                    (1500, TrackKind::Audio, None),
                    (3000, TrackKind::Audio, None),
                ],
                4500,
            )
            .unwrap()
        } else {
            Toc::from_layout(
                &[
                    (0, TrackKind::Audio, None),
                    (1200, TrackKind::Audio, None),
                    (2700, TrackKind::Audio, None),
                ],
                4200,
            )
            .unwrap()
        }
    }

    fn fake_probe_report(toc: Toc, with_cd_text: bool) -> CdProbeReport {
        let mut entries: Vec<StandardTocEntry> = toc
            .tracks()
            .iter()
            .map(|track| StandardTocEntry {
                track_number: track.number,
                adr: 1,
                control: if track.kind.is_audio() { 0 } else { 4 },
                is_data: !track.kind.is_audio(),
                lba: track.start_lba,
            })
            .collect();
        entries.push(StandardTocEntry {
            track_number: 0xAA,
            adr: 1,
            control: 0,
            is_data: false,
            lba: toc.leadout_lba(),
        });
        let cd_text = with_cd_text.then(|| CdTextInfo {
            block_number: 0,
            is_unicode: false,
            title: Some("CD-TEXT Album".to_string()),
            performer: Some("CD-TEXT Artist".to_string()),
            upc_ean: None,
            tracks: toc
                .audio_tracks()
                .map(|track| CdTextTrack {
                    number: track.number,
                    title: Some(format!("CD-TEXT Track {}", track.number)),
                    performer: None,
                    isrc: None,
                })
                .collect(),
            pack_count: 1,
            truncated: false,
        });
        CdProbeReport {
            drive_letter: 'E',
            identity: Some(DriveIdentity {
                vendor: "PIONEER".to_string(),
                product: "BD-RW   BDR-UD04".to_string(),
                revision: "1.00".to_string(),
                serial_number: None,
                bus_type: Some("SATA".to_string()),
                device_type: Some(5),
                is_optical: true,
            }),
            toc: toc.clone(),
            standard_toc: StandardTocData {
                first_track: 1,
                last_track: toc.len() as u8,
                entries,
                leadout_lba: Some(toc.leadout_lba()),
            },
            full_toc: None,
            cd_text,
            diagnostics: Vec::new(),
        }
    }

    struct FakeProbe {
        report: Mutex<Option<CdProbeReport>>,
        calls: AtomicU64,
    }

    impl FakeProbe {
        fn new(report: CdProbeReport) -> Self {
            Self {
                report: Mutex::new(Some(report)),
                calls: AtomicU64::new(0),
            }
        }
    }

    impl CdProbeBackend for FakeProbe {
        fn probe(
            &self,
            _drive_letter: char,
            _options: &ProbeOptions,
        ) -> Result<CdProbeReport, ProbeError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.report
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| ProbeError::new(ProbeErrorKind::NoMedia, "fake probe 已耗尽"))
        }
    }

    /// R95：脚本化读盘结果（每次 `read_disc` 消费一个；耗尽后按 `fail`/正常逻辑产出）。
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeReadOutcome {
        /// 读盘失败（模拟 cyanrip 非 0 退出 / `READERR`）；消息形如真实 cyanrip 错误。
        ReadError,
        /// 设备忙（不可自动重试）。
        DeviceBusy,
        /// 成功返回 PCM，但带指定数量的未修正错误（逐轨错误 + 位置）。
        WithErrors(usize),
        /// R134：读盘停滞且恢复失败（模拟 cyanrip 盘尾忙循环被 kill 后仍失败）。
        ReadStall,
        /// R134：读盘停滞 → 关闭 `-O` 重试成功（成功结果带 stall_recovery 标记）。
        StallRecovered,
    }

    /// fake 读盘后端：按 TOC 音频轨产出确定性的非静音 PCM（单次调用）。
    ///
    /// `drop_track`/`short_track`/`shuffle` 用于模拟残缺/乱序后端（校验测试）；
    /// `script`（R95）用于按调用顺序模拟「坏道首轮失败、次轮成功」等重试场景。
    struct FakeBackend {
        htoa_silent: bool,
        /// 模拟后端未返回 HTOA 候选区间 PCM（W1 Unverified 场景）。
        htoa_pcm_missing: bool,
        fail: bool,
        drop_track: Option<u8>,
        short_track: Option<u8>,
        shuffle: bool,
        script: Vec<FakeReadOutcome>,
        calls: Arc<AtomicU64>,
        /// F4：后端实际收到的读盘设置（断言 `-r` 自动提升后的有效值）。
        last_settings: Arc<Mutex<Option<ReadSettings>>>,
    }

    impl RippingBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn read_disc(
            &mut self,
            _drive: &str,
            toc: &Toc,
            settings: &ReadSettings,
            progress: &mut dyn FnMut(BackendRipProgress),
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<CapturedDisc, BackendError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            *self.last_settings.lock().unwrap() = Some(settings.clone());
            let scripted = if self.script.is_empty() {
                None
            } else {
                Some(self.script.remove(0))
            };
            match scripted {
                Some(FakeReadOutcome::ReadError) => {
                    return Err(BackendError::read_error("Read failed").with_read_failure(
                        ReadFailure {
                            reported_errors: 2,
                            ..Default::default()
                        },
                    ));
                }
                Some(FakeReadOutcome::DeviceBusy) => {
                    return Err(BackendError::new(
                        crate::cd::backend::BackendErrorKind::DeviceBusy,
                        "fake 设备忙（模拟光驱被占用；不可自动重试）",
                    ));
                }
                Some(FakeReadOutcome::StallRecovered) => {
                    // 先上报「停滞 + 即将关闭 -O 重试」事件（与真实 cyanrip 后端一致）。
                    progress(BackendRipProgress {
                        stall_seconds: Some(120),
                        fallback: Some(ReadStallFallback::OverreadDisabled),
                        ..BackendRipProgress::default()
                    });
                }
                Some(FakeReadOutcome::ReadStall) => {
                    return Err(BackendError::read_stall(
                        "cyanrip 第 2 次读盘停滞：连续 120s 无进度增长，最后进度 轨道 2（16692/16761 帧）；\
                         已终止进程（kill 已确认退出并回收），不再无限等待",
                        ReadStall {
                            track_number: Some(2),
                            frames_read: 16692,
                            frames_total: 16761,
                            stall_seconds: 120,
                            elapsed_ms: 30_000,
                            total_timeout: false,
                            kill_confirmed: true,
                        },
                    ));
                }
                _ => {}
            }
            if self.fail {
                return Err(BackendError::read_error("fake 读盘失败"));
            }
            if is_cancelled() {
                return Err(BackendError::cancelled());
            }
            let mut tracks = Vec::new();
            for track in toc.audio_tracks() {
                let frames = toc
                    .audio_track_length_frames_by_number(track.number)
                    .unwrap_or(0) as u64;
                let mut pcm = vec![0u8; frames as usize * 2352];
                for (index, chunk) in pcm.chunks_mut(2352).enumerate() {
                    chunk[0] = track.number.wrapping_add(index as u8);
                    chunk[2351] = 0x7F;
                }
                progress(BackendRipProgress {
                    track_number: track.number,
                    frames_read: frames,
                    frames_total: frames,
                    errors: 0,
                    ..BackendRipProgress::default()
                });
                tracks.push(CapturedTrack {
                    number: track.number,
                    pcm_le_bytes: pcm,
                    errors: Vec::new(),
                    read_verification: None,
                });
            }
            if let Some(FakeReadOutcome::WithErrors(error_count)) = scripted {
                // 把未修正错误摊到音频轨上（每轨都带错误/位置，覆盖「逐轨错误」报告路径）。
                let track_total = tracks.len().max(1);
                for (index, track) in tracks.iter_mut().enumerate() {
                    let count =
                        error_count / track_total + usize::from(index < error_count % track_total);
                    for offset in 0..count {
                        track.errors.push(crate::cd::backend::TrackReadError {
                            track_number: track.number,
                            sector_lba: 150 + (index as u32 * 1000) + offset as u32,
                            message: "unrecovered read error".to_string(),
                        });
                    }
                }
            }
            if let Some(number) = self.drop_track {
                tracks.retain(|track| track.number != number);
            }
            if let Some(number) = self.short_track {
                for track in tracks.iter_mut().filter(|track| track.number == number) {
                    if track.pcm_le_bytes.len() >= 2352 {
                        track.pcm_le_bytes.truncate(track.pcm_le_bytes.len() - 2352);
                    }
                }
            }
            if self.shuffle {
                tracks.reverse();
            }
            let htoa_pcm = if settings.capture_htoa && !self.htoa_pcm_missing {
                toc.htoa_candidate().map(|region| {
                    if self.htoa_silent {
                        vec![0u8; region.frames as usize * 2352]
                    } else {
                        vec![0x42u8; region.frames as usize * 2352]
                    }
                })
            } else {
                None
            };
            // R134：模拟「停滞 → 关闭 -O 重试成功」时在成功结果上带恢复标记。
            let stall_recovery = matches!(scripted, Some(FakeReadOutcome::StallRecovered)).then(|| {
                ReadStallRecovery {
                    stalls: vec![ReadStall {
                        track_number: Some(2),
                        frames_read: 16692,
                        frames_total: 16761,
                        stall_seconds: 120,
                        elapsed_ms: 30_000,
                        total_timeout: false,
                        kill_confirmed: true,
                    }],
                    fallback: ReadStallFallback::OverreadDisabled,
                    attempts: 2,
                }
            });
            Ok(CapturedDisc {
                tracks,
                htoa_pcm,
                pre_emphasis_tracks: vec![2],
                stall_recovery,
            })
        }
    }

    struct FakeBackendFactory {
        backend: Mutex<FakeBackendState>,
        calls: Arc<AtomicU64>,
        /// F4：后端实际收到的读盘设置（断言有效 `-r`）。
        last_settings: Arc<Mutex<Option<ReadSettings>>>,
    }

    #[derive(Clone)]
    struct FakeBackendState {
        htoa_silent: bool,
        htoa_pcm_missing: bool,
        fail: bool,
        drop_track: Option<u8>,
        short_track: Option<u8>,
        shuffle: bool,
        /// R95：本盘每次读盘的脚本化结果（按顺序各轮消费）。
        script: Vec<FakeReadOutcome>,
    }

    impl RipBackendFactory for FakeBackendFactory {
        fn create(&self) -> Result<Box<dyn RippingBackend>, RipError> {
            let state = self.backend.lock().unwrap().clone();
            Ok(Box::new(FakeBackend {
                htoa_silent: state.htoa_silent,
                htoa_pcm_missing: state.htoa_pcm_missing,
                fail: state.fail,
                drop_track: state.drop_track,
                short_track: state.short_track,
                shuffle: state.shuffle,
                script: state.script,
                calls: self.calls.clone(),
                last_settings: self.last_settings.clone(),
            }))
        }
    }

    impl FakeBackendFactory {
        fn calls(&self) -> u64 {
            self.calls.load(Ordering::Relaxed)
        }

        /// F4：后端最近一次 `read_disc` 收到的设置（未读盘 = `None`）。
        fn last_read_settings(&self) -> Option<ReadSettings> {
            self.last_settings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    /// fake 编码器：只写标记文件（不运行真实 flac）。
    struct FakeEncoder {
        fail: bool,
        /// R104：记录每次编码实际收到的 PCM（断言 repair 后最终编码源）。
        recorded: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
        /// R107：记录每次编码实际收到的标签（断言 LYRICS/UNSYNCEDLYRICS 等）。
        tags: Arc<Mutex<Vec<(String, Vec<encoder::Tag>)>>>,
    }

    impl FlacEncoder for FakeEncoder {
        fn encode_whole_image(
            &self,
            request: &WholeImageEncodeRequest<'_>,
            progress: &mut dyn FnMut(EncodeProgress),
        ) -> Result<EncodeOutcome, EncodeError> {
            if self.fail {
                return Err(EncodeError::new(
                    crate::cd::encoder::EncodeErrorKind::ProcessFailed,
                    "fake 编码失败",
                ));
            }
            self.recorded
                .lock()
                .unwrap()
                .push(("whole".to_string(), request.pcm.to_vec()));
            self.tags
                .lock()
                .unwrap()
                .push(("whole".to_string(), request.tags.clone()));
            std::fs::write(&request.output_path, b"fLaC-fake-whole").expect("写 fake flac");
            progress(EncodeProgress {
                label: request
                    .output_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                completed: 1,
                total: 1,
                input_bytes: request.pcm.len(),
            });
            Ok(EncodeOutcome {
                files: vec![EncodedFile {
                    label: "whole".to_string(),
                    output_path: request.output_path.clone(),
                    input_bytes: request.pcm.len(),
                    is_htoa: request.htoa.is_real(),
                    track_number: None,
                }],
                elapsed_ms: 1,
            })
        }

        fn encode_tracks(
            &self,
            request: &SplitTracksEncodeRequest<'_>,
            progress: &mut dyn FnMut(EncodeProgress),
        ) -> Result<EncodeOutcome, EncodeError> {
            if self.fail {
                return Err(EncodeError::new(
                    crate::cd::encoder::EncodeErrorKind::ProcessFailed,
                    "fake 编码失败",
                ));
            }
            let mut files = Vec::new();
            let total = request.tracks.len();
            for (index, track) in request.tracks.iter().enumerate() {
                self.recorded
                    .lock()
                    .unwrap()
                    .push((format!("track:{}", track.label), track.pcm.to_vec()));
                self.tags
                    .lock()
                    .unwrap()
                    .push((format!("track:{}", track.label), track.tags.clone()));
                std::fs::write(&track.output_path, b"fLaC-fake-track").expect("写 fake flac");
                files.push(EncodedFile {
                    label: track.label.clone(),
                    output_path: track.output_path.clone(),
                    input_bytes: track.pcm.len(),
                    is_htoa: track.is_htoa(),
                    track_number: track.number,
                });
                progress(EncodeProgress {
                    label: track.label.clone(),
                    completed: index + 1,
                    total,
                    input_bytes: track.pcm.len(),
                });
            }
            Ok(EncodeOutcome {
                files,
                elapsed_ms: 1,
            })
        }
    }

    struct FakeEncoderFactory {
        fail: AtomicBool,
        creates: AtomicU64,
        /// R104：编码输入 PCM 记录（`(label, pcm)`；断言 repair 后重编码）。
        recorded: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
        /// R107：编码输入标签记录（`(label, tags)`）。
        tags: Arc<Mutex<Vec<(String, Vec<encoder::Tag>)>>>,
    }

    impl EncoderFactory for FakeEncoderFactory {
        fn create(&self) -> Result<Box<dyn FlacEncoder>, RipError> {
            self.creates.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(FakeEncoder {
                fail: self.fail.load(Ordering::Relaxed),
                recorded: self.recorded.clone(),
                tags: self.tags.clone(),
            }))
        }
    }

    struct FakeOnline {
        ar_verified: AtomicBool,
        /// R94：强制指定 AR 状态（`NotVerified` 等）；`None` = 按 `ar_verified` 推导。
        ar_status_override: Mutex<Option<ArStatus>>,
        ar_recheck_status: Option<ArStatus>,
        /// 模拟「网络失败回退过期缓存」：AR/MB 结果消息带 stale 标记。
        stale_fallback: AtomicBool,
        /// 取消信号是否在在线校验期间被观察到（W3 取消传播断言）。
        cancelled_seen: AtomicBool,
        /// 在线校验期间等待取消的轮询上限（毫秒；避免测试挂死）。
        wait_for_cancel_ms: AtomicU64,
        calls: AtomicU64,
        ctdb_calls: AtomicU64,
        /// `verify_ctdb` 收到的镜像（断言 CTDB 输入不含 HTOA）。
        last_ctdb_image: Mutex<Option<Vec<u8>>>,
        /// R104：`verify_ctdb` 返回 mismatch（触发 repair 测试）。
        ctdb_mismatch: AtomicBool,
        /// F4：`verify_ctdb` 的自定义结论（非零 matched_offset / 逐轨 CRC 不一致）。
        ctdb_override: Mutex<Option<CtdbVerdict>>,
        /// R104：`repair_ctdb` 返回「已修复 + patched PCM」（测试最终重编码）。
        repair_patched: AtomicBool,
        /// C2：`repair_ctdb` 收到的选项（断言残余/驱动偏移与 overread 接线）。
        last_repair_options: Mutex<Option<CtdbRepairOptions>>,
    }

    impl FakeOnline {
        /// 模拟慢速在线查询：轮询取消信号，直到被取消或超时（毫秒）。
        fn wait_for_cancel(&self, is_cancelled: &dyn Fn() -> bool) {
            if self.wait_for_cancel_ms.load(Ordering::Relaxed) == 0 {
                return;
            }
            let started = Instant::now();
            loop {
                if is_cancelled() {
                    self.cancelled_seen.store(true, Ordering::Relaxed);
                    return;
                }
                if started.elapsed()
                    >= Duration::from_millis(self.wait_for_cancel_ms.load(Ordering::Relaxed))
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn stale_message(&self) -> Option<String> {
            self.stale_fallback
                .load(Ordering::Relaxed)
                .then(|| stale_cache_note(Duration::from_secs(25 * 3600)))
        }
    }

    impl OnlineChecks for FakeOnline {
        fn check_disc(
            &self,
            toc: &Toc,
            _track_crcs: &[ArChecksums],
            _request: &OnlineRequest,
            is_cancelled: &dyn Fn() -> bool,
        ) -> DiscOnlineReport {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            self.wait_for_cancel(is_cancelled);
            let initial_status = self
                .ar_status_override
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .unwrap_or(if self.ar_verified.load(Ordering::Relaxed) {
                    ArStatus::Verified
                } else {
                    ArStatus::Offline
                });
            let status = if call == 0 {
                initial_status
            } else {
                self.ar_recheck_status.unwrap_or(initial_status)
            };
            let total_tracks = toc.audio_track_count();
            let verified_tracks = match status {
                ArStatus::Verified => total_tracks,
                ArStatus::Partial => total_tracks.saturating_sub(1),
                _ => 0,
            };
            let matches = matches!(
                status,
                ArStatus::Verified | ArStatus::Partial | ArStatus::NotVerified
            )
            .then(|| ArMatchReport {
                total_tracks,
                verified_tracks,
                all_verified: status == ArStatus::Verified,
                max_confidence: if verified_tracks > 0 { 12 } else { 0 },
                database_max_confidence: 12,
                record_count: 2,
                matched_records: usize::from(verified_tracks > 0),
                v1_hits: 0,
                v2_hits: verified_tracks,
                tracks: (1..=total_tracks)
                    .map(|track| {
                        let hit = track <= verified_tracks;
                        ArTrackMatch {
                            track,
                            v1_hit: false,
                            v2_hit: hit,
                            confidence: if hit { 12 } else { 0 },
                            matched_records: usize::from(hit),
                        }
                    })
                    .collect(),
            });
            DiscOnlineReport {
                ar: ArReport {
                    status,
                    ids: ids::accurate_rip_ids(toc).ok(),
                    matches,
                    message: self.stale_message(),
                },
                musicbrainz: MbReport {
                    status: MbStatus::NotChecked,
                    discid: ids::mb_discid(toc).ok(),
                    releases: Vec::new(),
                    suggestions: Vec::new(),
                    message: Some("测试不联网".to_string()),
                },
                cover_art: Some(CoverArtReport {
                    status: CoverArtStatus::NotRequested,
                    release_mbid: None,
                    url: None,
                    bytes: None,
                    message: self.stale_message(),
                }),
            }
        }

        fn verify_ctdb(
            &self,
            _toc: &Toc,
            image_pcm: &[u8],
            is_cancelled: &dyn Fn() -> bool,
        ) -> CtdbCheck {
            self.ctdb_calls.fetch_add(1, Ordering::Relaxed);
            self.wait_for_cancel(is_cancelled);
            *self.last_ctdb_image.lock().unwrap() = Some(image_pcm.to_vec());
            let verdict = if let Some(override_verdict) = self
                .ctdb_override
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            {
                override_verdict
            } else if self.ctdb_mismatch.load(Ordering::Relaxed) {
                CtdbVerdict::Mismatch {
                    expected: 0x1111_1111,
                    actual: 0x2222_2222,
                    confidence: 5,
                }
            } else {
                CtdbVerdict::Verified(CtdbVerified {
                    entry_index: 0,
                    ctdb_id: 0x1234_5678,
                    confidence: 7,
                    stride: 5880,
                    has_parity: false,
                    track_crcs_checked: 3,
                    track_crc_mismatches: 0,
                    toc_matches: true,
                    matched_offset: None,
                })
            };
            CtdbCheck {
                verdict,
                stale_fallback_age: self
                    .stale_fallback
                    .load(Ordering::Relaxed)
                    .then(|| Duration::from_secs(25 * 3600)),
            }
        }

        fn repair_ctdb(
            &self,
            toc: &Toc,
            image_pcm: &[u8],
            options: &CtdbRepairOptions,
            is_cancelled: &dyn Fn() -> bool,
        ) -> CtdbRepairOutcome {
            *self.last_repair_options.lock().unwrap() = Some(options.clone());
            self.wait_for_cancel(is_cancelled);
            // R104：成功路径（模拟已修复 PCM；仍不触发任何真实网络/解码）。
            if self.repair_patched.load(Ordering::Relaxed) {
                let mut patched = image_pcm.to_vec();
                // 确定性修改 3 个字节（模拟 RS 纠正后的 PCM，长度不变）。
                for offset in [0usize, 1, 1000] {
                    if offset < patched.len() {
                        patched[offset] ^= 0xFF;
                    }
                }
                let mut report = CtdbRepairReport::skipped(
                    "applied",
                    crate::cd::repair::CODE_APPLIED,
                    "测试：CTDB parity 修复成功（模拟，未联网/未解码真实镜像）",
                );
                report.entry_id = Some(168_724);
                report.confidence = Some(5);
                report.npar = Some(16);
                report.stride_symbols = Some(5880);
                report.corrected_symbols = 3;
                report.streams_with_errors = 1;
                report.affected_sectors = vec![1];
                report.ctdb_id_before = Some(0x2222_2222);
                report.target_ctdb_id = Some(0x1111_1111);
                report.ctdb_id_after = Some(0x1111_1111);
                let track_count = toc.audio_track_count() as u32;
                report.track_crcs_matched = Some(track_count);
                report.track_crcs_checked = Some(track_count);
                // 偏移是 CD samples（立体声采样帧），不乘 2；修复偏移 = 压片偏移。
                report.offset = 0;
                report.matched_offset = Some(6);
                return CtdbRepairOutcome {
                    report,
                    patched_image_pcm: Some(patched),
                };
            }
            // 测试不联网/不做 RS 解码：repair 由 ctdb.rs/repair.rs 的 MockTransport
            // 单测覆盖；流水线测试只断言「启用时被触发且失败不阻断」。
            CtdbRepairOutcome {
                report: CtdbRepairReport::skipped(
                    "failed",
                    crate::cd::repair::CODE_DOWNLOAD_FAILED,
                    "测试环境不联网：parity 下载失败",
                ),
                patched_image_pcm: None,
            }
        }
    }

    struct Harness {
        probe: FakeProbe,
        backend_factory: FakeBackendFactory,
        encoder_factory: FakeEncoderFactory,
        online: FakeOnline,
    }

    impl Harness {
        fn new(toc: Toc, with_cd_text: bool) -> Self {
            Self {
                probe: FakeProbe::new(fake_probe_report(toc, with_cd_text)),
                backend_factory: FakeBackendFactory {
                    backend: Mutex::new(FakeBackendState {
                        htoa_silent: false,
                        htoa_pcm_missing: false,
                        fail: false,
                        drop_track: None,
                        short_track: None,
                        shuffle: false,
                        script: Vec::new(),
                    }),
                    calls: Arc::new(AtomicU64::new(0)),
                    last_settings: Arc::new(Mutex::new(None)),
                },
                encoder_factory: FakeEncoderFactory {
                    fail: AtomicBool::new(false),
                    creates: AtomicU64::new(0),
                    recorded: Arc::new(Mutex::new(Vec::new())),
                    tags: Arc::new(Mutex::new(Vec::new())),
                },
                online: FakeOnline {
                    ar_verified: AtomicBool::new(true),
                    ar_status_override: Mutex::new(None),
                    ar_recheck_status: None,
                    stale_fallback: AtomicBool::new(false),
                    cancelled_seen: AtomicBool::new(false),
                    wait_for_cancel_ms: AtomicU64::new(0),
                    calls: AtomicU64::new(0),
                    ctdb_calls: AtomicU64::new(0),
                    last_ctdb_image: Mutex::new(None),
                    ctdb_mismatch: AtomicBool::new(false),
                    ctdb_override: Mutex::new(None),
                    repair_patched: AtomicBool::new(false),
                    last_repair_options: Mutex::new(None),
                },
            }
        }

        /// R104：fake 编码器实际收到的 PCM（顺序 = 编码调用顺序）。
        fn encoded_pcm(&self) -> Vec<(String, Vec<u8>)> {
            self.encoder_factory
                .recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        /// R107：fake 编码器实际收到的标签（顺序 = 编码调用顺序）。
        fn encoded_tags(&self) -> Vec<(String, Vec<encoder::Tag>)> {
            self.encoder_factory
                .tags
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        fn deps<'a>(&'a self, offsets: Option<&'a DriveOffsetTable>) -> RipDeps<'a> {
            RipDeps {
                probe: &self.probe,
                backend_factory: &self.backend_factory,
                encoder_factory: &self.encoder_factory,
                online: &self.online,
                offsets,
                calibration: None,
                extra_warnings: Vec::new(),
            }
        }
    }

    fn default_request(output_dir: &Path) -> RipRequest {
        RipRequest {
            // 大写字母在两平台都表示 Windows 盘符（Linux 小写字母是 sr10..sr35 槽位）。
            drive_letter: 'E',
            output_dir: output_dir.to_path_buf(),
            whole_image: true,
            split_tracks: false,
            keep_htoa: true,
            flac_level: 5,
            parallel_jobs: 2,
            offset_override: None,
            accurate_rip: true,
            paranoia_level: CD_DEFAULT_PARANOIA_LEVEL,
            max_retries: CD_DEFAULT_MAX_RETRIES,
            repeat_rips: CD_DEFAULT_REPEAT_RIPS,
            max_retry_rounds: CD_DEFAULT_MAX_RETRY_ROUNDS,
            ctdb: true,
            ctdb_repair: None,
            cover_path: None,
            metadata: RipMetadata {
                album: Some("测试专辑".to_string()),
                album_artist: Some("测试艺术家".to_string()),
                date: Some("2026".to_string()),
                catalog: None,
                musicbrainz_album_id: None,
                metadata_source: None,
                tracks: Vec::new(),
            },
            lyrics: RipLyricsOptions::default(),
            generate_sha256_manifest: true,
        }
    }

    fn synthetic_offset_record(offset: i16, name: &str, submissions: u32) -> Vec<u8> {
        let mut record = vec![0u8; crate::cd::offsets::RECORD_SIZE];
        record[0..2].copy_from_slice(&offset.to_le_bytes());
        let name_bytes = name.as_bytes();
        let name_size = crate::cd::offsets::NAME_SIZE;
        let copy_len = name_bytes.len().min(name_size);
        record[2..2 + copy_len].copy_from_slice(&name_bytes[..copy_len]);
        let misc = 2 + name_size;
        record[misc..misc + 4].copy_from_slice(&submissions.to_le_bytes());
        record
    }

    fn synthetic_offset_table(offset: i16, name: &str, submissions: u32) -> DriveOffsetTable {
        DriveOffsetTable::parse(&synthetic_offset_record(offset, name, submissions))
            .expect("合成官方偏移记录")
    }

    fn run(
        harness: &Harness,
        request: &RipRequest,
        offsets: Option<&DriveOffsetTable>,
    ) -> (Result<RipReport, RipError>, Vec<RipProgress>) {
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let mut progress = |event: RipProgress| events.push(event);
        let deps = harness.deps(offsets);
        let result = run_rip("test-job", &deps, request, &cancel, &mut progress);
        (result, events)
    }

    fn staging_leftovers(root: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(root)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(STAGING_PREFIX)
                    })
                    .map(|entry| entry.file_name())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn happy_path_whole_image_with_auto_offset_ar_and_ctdb() {
        let temp = TempDir::new("happy-whole");
        let harness = Harness::new(test_toc(false), false);
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let request = default_request(temp.path());
        let (result, events) = run(&harness, &request, Some(&table));
        let report = result.expect("happy path 应成功");
        assert_eq!(report.read_offset, 667);
        assert_eq!(report.offset_source, OffsetSource::AccurateRipTable);
        assert_eq!(report.offset_submissions, Some(255));
        assert_eq!(
            harness.backend_factory.calls(),
            1,
            "单次读盘：后端只应调用一次"
        );
        assert_eq!(report.htoa, HtoaStatus::NotCandidate);
        assert!(report.output_dir.is_dir());
        assert_eq!(report.outputs.len(), 2, "整轨 FLAC + 外部 CUE");
        assert!(
            report
                .outputs
                .iter()
                .any(|output| output.kind == OutputKind::Image)
        );
        assert!(
            report
                .outputs
                .iter()
                .any(|output| output.kind == OutputKind::Cue)
        );
        for output in &report.outputs {
            assert!(
                output.path.is_file(),
                "产物应存在：{}",
                output.path.display()
            );
            assert!(output.size_bytes > 0);
            assert!(output.sha256.is_some(), "应计算 SHA-256");
        }
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(log_text.contains("Accurately ripped"), "log 应含 AR 结论");
        assert!(log_json.contains("\"verdict\""));
        assert!(log::verify_log_checksum(&log_text), "log 自校验必须通过");
        // 阶段顺序：probing → reading → hota → encoding → verifying → writing。
        let phases: Vec<RipPhase> = events.iter().map(|event| event.phase).collect();
        assert_eq!(phases.first().copied(), Some(RipPhase::Probing));
        let order = |phase: RipPhase| match phase {
            RipPhase::Probing => 0,
            RipPhase::Reading => 1,
            RipPhase::Htoa => 2,
            RipPhase::Encoding => 3,
            RipPhase::Verifying => 4,
            RipPhase::Writing => 5,
            RipPhase::Done => 6,
            RipPhase::Error | RipPhase::Cancelled => 7,
        };
        for pair in phases.windows(2) {
            assert!(
                order(pair[0]) <= order(pair[1]),
                "阶段必须单调前进：{:?} → {:?}",
                pair[0],
                pair[1]
            );
        }
        assert!(
            events
                .iter()
                .all(|event| (0.0..=100.0).contains(&event.percent))
        );
        assert!(
            staging_leftovers(temp.path()).is_empty(),
            "成功后 staging 必须清理"
        );
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("AccurateRip"))
        );
        assert_eq!(harness.online.calls.load(Ordering::Relaxed), 1);
        assert_eq!(harness.online.ctdb_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn split_tracks_with_real_htoa_exports_htoa_file_from_one_read() {
        let temp = TempDir::new("split-htoa");
        let harness = Harness::new(test_toc(true), false);
        let mut request = default_request(temp.path());
        request.whole_image = false;
        request.split_tracks = true;
        request.keep_htoa = true;
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("分轨 + HTOA 应成功");
        assert_eq!(report.htoa, HtoaStatus::Real { frames: 300 });
        assert!(report.htoa_exported);
        assert_eq!(harness.backend_factory.calls(), 1, "单次读盘");
        let htoa_file = report
            .outputs
            .iter()
            .find(|output| {
                output
                    .path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().contains("HTOA"))
            })
            .expect("真实 HTOA 应单独输出 00 - HTOA.flac");
        assert!(htoa_file.path.is_file());
        assert_eq!(
            report
                .outputs
                .iter()
                .filter(|output| output.kind == OutputKind::Track)
                .count(),
            4,
            "3 音频轨 + HTOA"
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("DriveOffsets") || warning.contains("读偏移")),
            "无官方偏移表时必须明确 warning：{:?}",
            report.warnings
        );
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(log_text.contains("Hidden Track One Audio") || log_text.contains("HTOA"));
    }

    #[test]
    fn silent_pregap_is_not_treated_as_real_htoa() {
        let temp = TempDir::new("silent-pregap");
        let harness = Harness::new(test_toc(true), false);
        harness.backend_factory.backend.lock().unwrap().htoa_silent = true;
        let mut request = default_request(temp.path());
        request.split_tracks = true;
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("静音 pregap 应正常抓轨");
        assert_eq!(report.htoa, HtoaStatus::SilentPregap { frames: 300 });
        assert!(!report.htoa_exported);
        assert!(
            report.outputs.iter().all(|output| !output
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("HTOA"))),
            "静音 pregap 不得输出 HTOA 文件"
        );
    }

    #[test]
    fn unverified_htoa_is_reported_in_warnings_and_log() {
        // W1（R85）：候选 300 帧但后端没返回该区间 PCM → Unverified。
        // 必须：进度事件 + warnings + log（文本/JSON）都明确「未验证/未导出」，
        // 不得显示成 "Not present"，也不得伪造 HTOA 文件。
        let temp = TempDir::new("htoa-unverified");
        let harness = Harness::new(test_toc(true), false);
        harness
            .backend_factory
            .backend
            .lock()
            .unwrap()
            .htoa_pcm_missing = true;
        let mut request = default_request(temp.path());
        request.split_tracks = true;
        let (result, events) = run(&harness, &request, None);
        let report = result.expect("HTOA 未验证不得阻断抓轨");
        assert_eq!(report.htoa, HtoaStatus::Unverified { frames: 300 });
        assert!(!report.htoa_exported);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("HTOA") && warning.contains("未认定")),
            "warnings 必须记录 HTOA 未验证原因：{:?}",
            report.warnings
        );
        assert!(
            report.outputs.iter().all(|output| !output
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("HTOA"))),
            "未验证候选不得伪造 HTOA 输出文件"
        );
        assert!(
            events.iter().any(
                |event| event.phase == RipPhase::Htoa && event.message.contains("无法核对 PCM")
            ),
            "进度事件必须提示候选无法核对"
        );
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("Unverified (candidate 300 frames"),
            "log 必须写 Unverified 而不是 Not present：{log_text}"
        );
        assert!(
            !log_text
                .lines()
                .any(|line| line.starts_with("HTOA") && line.contains("Not present")),
            "log 不得把未验证候选写成 Not present：{log_text}"
        );
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(
            log_json.contains("\"unverified\": true") || log_json.contains("\"unverified\":true"),
            "JSON sidecar 必须记录 unverified：{log_json}"
        );
    }

    #[test]
    fn stale_online_cache_fallback_is_written_to_warnings_and_log() {
        // W2（R85）：在线网络失败回退过期缓存时，结果 warnings 与 log notes 必须
        // 明确「数据可能过期」，不得静默当成新鲜结论。
        let temp = TempDir::new("stale-online");
        let harness = Harness::new(test_toc(false), false);
        harness.online.stale_fallback.store(true, Ordering::Relaxed);
        let (result, _events) = run(&harness, &default_request(temp.path()), None);
        let report = result.expect("过期缓存回退不得阻断抓轨");
        let warnings = &report.warnings;
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("AccurateRip") && warning.contains("过期缓存")),
            "AR 过期回退必须写 warning：{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("CTDB") && warning.contains("过期缓存")),
            "CTDB 过期回退必须写 warning：{warnings:?}"
        );
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("[stale-cache-fallback]"),
            "log notes 必须包含过期缓存标记：{log_text}"
        );
        assert!(log_text.contains("过期缓存"), "{log_text}");
        let json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(json.contains("stale-cache-fallback"), "{json}");
    }

    #[test]
    fn cancel_during_online_verification_returns_quickly() {
        // W3（R85）：取消闭包传入在线校验 → 正在等待网络的 mock 立即观察到取消，
        // run_rip 快速返回 CD_CANCELLED（而不是等在线阶段结束）。
        let temp = TempDir::new("cancel-online");
        let harness = Harness::new(test_toc(false), false);
        harness
            .online
            .wait_for_cancel_ms
            .store(5_000, Ordering::Relaxed);
        let request = default_request(temp.path());
        let cancel = CancelToken::new();
        let started = Instant::now();
        let (outcome, cancel_started) = std::thread::scope(|scope| {
            let harness_ref = &harness;
            let request_ref = &request;
            let cancel_ref = &cancel;
            let handle = scope.spawn(move || {
                let deps = harness_ref.deps(None);
                let mut events = Vec::new();
                let mut progress = |event: RipProgress| events.push(event);
                run_rip(
                    "cancel-online-job",
                    &deps,
                    request_ref,
                    cancel_ref,
                    &mut progress,
                )
            });
            // 等在线阶段真正开始，再取消。
            let wait_deadline = Instant::now() + Duration::from_secs(5);
            while harness.online.calls.load(Ordering::Relaxed) == 0
                && Instant::now() < wait_deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                harness.online.calls.load(Ordering::Relaxed),
                1,
                "在线阶段应已开始"
            );
            // P1-4：阈值只衡量「取消 → 返回」这一段；并行 CI 负载下读盘/编码可能
            // 在 cancel() 之前就耗时 ~1.6s，把整段 run_rip 硬卡 < 2s 会造成假红。
            let cancel_started = Instant::now();
            cancel.cancel();
            (
                handle.join().expect("run_rip 线程不应 panic"),
                cancel_started,
            )
        });
        let error = outcome.expect_err("在线校验期间取消必须返回取消错误");
        assert_eq!(error.code, "CD_CANCELLED", "{error}");
        assert!(
            harness.online.cancelled_seen.load(Ordering::Relaxed),
            "取消信号必须传入在线校验（否则会一直等到网络超时）"
        );
        assert!(
            cancel_started.elapsed() < Duration::from_secs(2),
            "取消必须快速生效（证明中断了 5s 在线等待），从 cancel() 起实际耗时 {:?}",
            cancel_started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "整体必须远早于 5s mock 网络超时返回，实际耗时 {:?}",
            started.elapsed()
        );
        assert!(
            staging_leftovers(temp.path()).is_empty(),
            "取消后 staging 必须清理"
        );
    }

    #[test]
    fn both_whole_and_split_share_the_same_single_read_and_one_cue() {
        let temp = TempDir::new("both");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.split_tracks = true;
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("整轨 + 分轨应成功");
        assert_eq!(harness.backend_factory.calls(), 1);
        assert_eq!(
            report
                .outputs
                .iter()
                .filter(|output| output.kind == OutputKind::Cue)
                .count(),
            1,
            "整轨 + 分轨共用一份外部 CUE"
        );
        assert_eq!(
            report
                .outputs
                .iter()
                .filter(|output| output.kind == OutputKind::Image)
                .count(),
            1
        );
        assert_eq!(
            report
                .outputs
                .iter()
                .filter(|output| output.kind == OutputKind::Track)
                .count(),
            3
        );
    }

    #[test]
    fn user_offset_override_wins_over_table() {
        let temp = TempDir::new("offset-override");
        let harness = Harness::new(test_toc(false), false);
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let mut request = default_request(temp.path());
        request.offset_override = Some(-54);
        let (result, _events) = run(&harness, &request, Some(&table));
        let report = result.expect("用户覆盖偏移应成功");
        assert_eq!(report.read_offset, -54);
        assert_eq!(report.offset_source, OffsetSource::UserOverride);
    }

    #[test]
    fn offline_online_checks_do_not_fail_the_rip() {
        let temp = TempDir::new("offline");
        let harness = Harness::new(test_toc(false), false);
        harness.online.ar_verified.store(false, Ordering::Relaxed);
        let (result, _events) = run(&harness, &default_request(temp.path()), None);
        let report = result.expect("在线校验失败不得阻断抓轨");
        let online = report.online.as_ref().expect("启用 AR 时应有报告");
        assert_eq!(online.ar.status, ArStatus::Offline);
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("network/server error") && !log_text.contains("Accurately ripped"),
            "离线必须如实写入 log（不得标成 verified）：{log_text}"
        );
    }

    #[test]
    fn cancel_before_start_returns_cancelled_without_touching_drive() {
        let temp = TempDir::new("cancel-early");
        let harness = Harness::new(test_toc(false), false);
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut events = Vec::new();
        let deps = harness.deps(None);
        let error = run_rip(
            "test-job",
            &deps,
            &default_request(temp.path()),
            &cancel,
            &mut |event| events.push(event),
        )
        .unwrap_err();
        assert_eq!(error.code, "CD_CANCELLED");
        assert_eq!(harness.backend_factory.calls(), 0, "取消后不得开始读盘");
        assert_eq!(
            harness.probe.calls.load(Ordering::Relaxed),
            0,
            "取消后不得探测"
        );
        assert!(
            staging_leftovers(temp.path()).is_empty(),
            "取消后 staging 必须清理"
        );
    }

    #[test]
    fn cancellation_during_writing_rolls_back_outputs() {
        for writing_message in ["写入 CUE", "生成 EAC 风格 log", "计算 SHA-256 清单"] {
            let temp = TempDir::new("cancel-writing");
            let harness = Harness::new(test_toc(false), false);
            let cancel = CancelToken::new();
            let retained = temp.path().join("existing.txt");
            fs::write(&retained, "keep").unwrap();

            let error = run_rip(
                "test-job",
                &harness.deps(None),
                &default_request(temp.path()),
                &cancel,
                &mut |event| {
                    if event.phase == RipPhase::Writing
                        && event.message.starts_with(writing_message)
                    {
                        cancel.cancel();
                    }
                },
            )
            .expect_err(writing_message);

            assert_eq!(error.code, "CD_CANCELLED", "{writing_message}");
            assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
            assert_eq!(fs::read_to_string(&retained).unwrap(), "keep");
        }
    }

    #[test]
    fn failure_cleans_staging_and_does_not_leave_partial_outputs() {
        let temp = TempDir::new("encode-fail");
        let harness = Harness::new(test_toc(false), false);
        harness.encoder_factory.fail.store(true, Ordering::Relaxed);
        let (result, _events) = run(&harness, &default_request(temp.path()), None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_ENCODE_FAILED");
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert!(entries.is_empty(), "失败后输出目录必须干净：{entries:?}");
    }

    #[test]
    fn read_failure_retries_then_reports_cd_read_errors_and_cleans_staging() {
        // R95：后端持续读失败（模拟 cyanrip 每轮 READERR/非 0）→ 有界重试后明确
        // `[CD_READ_ERRORS]`，绝不伪造成功；staging 必须清理。
        let temp = TempDir::new("read-fail");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().fail = true;
        let (result, events) = run(&harness, &default_request(temp.path()), None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_READ_ERRORS", "{error}");
        assert_eq!(
            harness.backend_factory.calls(),
            3,
            "默认 2 轮重抓 = 首轮 + 2 = 3 次尝试"
        );
        assert!(
            error.message.contains("首轮") && error.message.contains("第 2 轮重抓"),
            "失败信息必须逐轮列出尝试：{}",
            error.message
        );
        let retry = error.retry.expect("读错误必须带重试元信息");
        assert_eq!(retry.attempts, 3);
        assert!(retry.retryable, "坏道读错误对用户仍可重试");
        assert!(
            events.iter().any(|event| event.attempt == Some(3)),
            "进度事件必须带尝试序号：{events:?}"
        );
        assert!(
            staging_leftovers(temp.path()).is_empty(),
            "失败后 staging 必须清理"
        );
    }

    #[test]
    fn retry_on_read_error_succeeds_on_second_attempt_and_logs_attempts() {
        // R95：fake cyanrip 首轮失败（READERR/非 0）→ 第 2 轮提高重读后成功。
        let temp = TempDir::new("retry-success");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().script =
            vec![FakeReadOutcome::ReadError, FakeReadOutcome::ReadError];
        let (result, events) = run(&harness, &default_request(temp.path()), None);
        let report = result.expect("第 3 次尝试应成功");
        assert_eq!(harness.backend_factory.calls(), 3);
        assert_eq!(report.read_attempts.len(), 3);
        assert_eq!(report.read_attempts[0].error_kind, Some("readError"));
        assert!(report.read_attempts[0].retryable);
        assert_eq!(report.read_attempts[0].errors, 2, "应保留后端报告的错误数");
        assert_eq!(report.read_attempts[2].error_kind, None);
        assert_eq!(report.read_attempts[2].errors, 0);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("重抓")),
            "成功重抓也必须如实记录 warning：{:?}",
            report.warnings
        );
        // log read_mode 必须反映自动重抓（attempts = 3 / retry_rounds = 2）。
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(
            log_json.contains("\"attempts\": 3") || log_json.contains("\"attempts\":3"),
            "JSON sidecar 必须记录 attempts：{log_json}"
        );
        assert!(
            log_json.contains("\"retry_rounds\": 2") || log_json.contains("\"retry_rounds\":2"),
            "JSON sidecar 必须记录 retry_rounds：{log_json}"
        );
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("Read attempts"),
            "文本 log 必须记录读盘尝试：{log_text}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.attempt == Some(2) && event.round == Some(1)),
            "重抓轮次/尝试必须出现在进度事件：{events:?}"
        );
    }

    #[test]
    fn retry_uses_higher_retries_and_higher_paranoia_but_stays_bounded() {
        // R95/R96：重抓设置 = 降速 + 提高 -r 验证轮次 + 提高 -Z 重复校验；全部有界。
        let base = read_settings(12, false, 1, 10, 2);
        let round1 = retry_read_settings(&base, 1);
        assert_eq!(round1.max_retries, 20);
        assert_eq!(round1.paranoia_level, CD_PARANOIA_LEVEL_MAX);
        assert_eq!(round1.read_speed, Some(CD_RETRY_READ_SPEED));
        assert_eq!(round1.repeat_rips, 3);
        assert_eq!(round1.read_offset, 12);
        let round2 = retry_read_settings(&base, 2);
        assert_eq!(round2.max_retries, 40);
        assert_eq!(round2.repeat_rips, 3);
        let high = read_settings(0, false, 3, 50, 5);
        assert_eq!(retry_read_settings(&high, 1).max_retries, 50);
        assert_eq!(retry_read_settings(&high, 2).max_retries, 50);
        // M8：重抓轮不得把用户显式配置的更高 -Z 降级；上限为 CD_REPEAT_RIPS_MAX。
        assert_eq!(retry_read_settings(&high, 1).repeat_rips, 5);
        let custom = read_settings(-54, true, 2, 30, 4);
        assert_eq!(
            retry_read_settings(&custom, 1).repeat_rips,
            4,
            "用户配置 repeat_rips=4 不得在重抓轮被降级为 3"
        );
        // R225：用户/档位显式禁用 -Z（0）时，坏盘重抓轮必须保持禁用（单遍读取）。
        let disabled = read_settings(0, false, 1, 10, CD_REPEAT_RIPS_DISABLED);
        assert_eq!(
            retry_read_settings(&disabled, 1).repeat_rips,
            CD_REPEAT_RIPS_DISABLED
        );
        assert_eq!(
            retry_read_settings(&disabled, 2).repeat_rips,
            CD_REPEAT_RIPS_DISABLED
        );
        // 用户已设更低读速时保持更低，不升速。
        let mut slow = read_settings(0, false, 0, 5, 2);
        slow.read_speed = Some(4);
        assert_eq!(retry_read_settings(&slow, 1).read_speed, Some(4));
        let low = read_settings(0, false, 0, 5, 2);
        assert_eq!(retry_read_settings(&low, 1).max_retries, 10);
        // 用户设置原样进入首轮 ReadSettings（paranoia/-r/-Z 可调；首轮不降速）。
        let custom = read_settings(-54, true, 2, 30, 4);
        assert_eq!(custom.paranoia_level, 2);
        assert_eq!(custom.max_retries, 30);
        assert_eq!(custom.repeat_rips, 4);
        assert_eq!(custom.read_speed, None);
        assert_eq!(custom.read_offset, -54);
        assert!(custom.capture_htoa);
    }

    #[test]
    fn retry_exhaustion_uses_fewest_errors_result_and_reports_track_positions() {
        // R95：轮次间选「错误最少」结果；最终仍有未修正错误 → CD_READ_ERRORS 带逐轨
        // 错误/位置（fake 后端能返回带错误的 PCM，模拟非 cyanrip 后端的错误可观测形态）。
        let temp = TempDir::new("retry-best");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().script = vec![
            FakeReadOutcome::WithErrors(3),
            FakeReadOutcome::WithErrors(1),
            FakeReadOutcome::WithErrors(2),
        ];
        let request = default_request(temp.path());
        let (result, _events) = run(&harness, &request, None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_READ_ERRORS");
        assert_eq!(harness.backend_factory.calls(), 3);
        assert!(
            error.message.contains("轨道") && error.message.contains("LBA"),
            "必须给出逐轨错误/位置：{}",
            error.message
        );
        // 错误最少的一次是第 2 轮（1 个错误）→ 报告里应列出 1 个错误的轨道。
        assert!(
            error.message.contains("轨道 1：1 个错误"),
            "应选择错误最少结果（第 2 轮）：{}",
            error.message
        );
    }

    #[test]
    fn device_busy_is_not_retried_and_maps_to_stable_code() {
        // R95：设备忙不进入坏道重抓（只尝试一次）。
        let temp = TempDir::new("busy-no-retry");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().script = vec![FakeReadOutcome::DeviceBusy];
        let (result, _events) = run(&harness, &default_request(temp.path()), None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_DEVICE_BUSY", "{error}");
        assert_eq!(harness.backend_factory.calls(), 1, "设备忙不得自动重抓");
        let retry = error.retry.expect("错误应带重试元信息");
        assert_eq!(retry.attempts, 1);
        assert!(!retry.retryable);
    }

    #[test]
    fn read_stall_failure_is_cd_read_stall_and_never_writes_success_artifacts() {
        // R134：停滞恢复仍失败 → 如实 [CD_READ_STALL]（结构化 stall + 不可重试），
        // 不生成成功清单、不残留 staging，绝不静默成功。
        let temp = TempDir::new("stall-fail");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().script =
            vec![FakeReadOutcome::ReadStall];
        let (result, events) = run(&harness, &default_request(temp.path()), None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_READ_STALL", "{error}");
        assert!(
            error.message.contains("读盘停滞") && error.message.contains("16692/16761"),
            "错误消息必须保留停滞位置信息：{}",
            error.message
        );
        let retry = error.retry.clone().expect("CD_READ_STALL 应带重试元信息");
        assert_eq!(retry.attempts, 1);
        assert_eq!(retry.error_kind, "readStall");
        assert!(!retry.retryable, "停滞不进入整盘坏道重抓（后端已内部回退一次）");
        let stall = error.stall.clone().expect("必须带结构化停滞诊断");
        assert_eq!(stall.track_number, Some(2));
        assert_eq!(stall.frames_read, 16692);
        assert_eq!(stall.frames_total, 16761);
        assert!(stall.kill_confirmed);
        // 失败路径不得留下 staging / 成功清单。
        assert!(
            staging_leftovers(temp.path()).is_empty(),
            "失败不得残留 staging"
        );
        assert!(
            !temp.path().join("SHA256SUMS.txt").exists(),
            "失败绝不生成成功 SHA256 清单"
        );
        // 失败路径不得出现 done 进度（终态 error 由命令层 finish_cd_job 发出）。
        assert!(!events.iter().any(|event| event.phase == RipPhase::Done));
    }

    #[test]
    fn read_stall_recovered_success_is_warned_and_logged_honestly() {
        // R134：停滞 → 关闭 -O 重试成功：结果/事件带 fallback 标记、warning 明确
        // 「末轨尾部可能静音」、log 的 Overread 字段记录实际生效值（No）。
        let temp = TempDir::new("stall-recovered");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().script =
            vec![FakeReadOutcome::StallRecovered];
        let (result, events) = run(&harness, &default_request(temp.path()), None);
        let report = result.expect("恢复轮成功应返回结果（但必须带 warning/标记）");
        let recovery = report.read_stall.clone().expect("结果必须带 read_stall 标记");
        assert_eq!(recovery.fallback, ReadStallFallback::OverreadDisabled);
        assert_eq!(recovery.attempts, 2);
        assert_eq!(recovery.stalls.len(), 1);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("[CD_READ_STALL_FALLBACK]")
                    && warning.contains("overreadDisabled")
                    && warning.contains("静音")),
            "必须向用户明确末轨末尾可能静音：{:?}",
            report.warnings
        );
        // log 的 Overread 字段必须是恢复轮实际生效值（关闭）。
        let log_path = report.log_text_path.clone().expect("成功应有 log");
        let log_text = std::fs::read_to_string(log_path).expect("读 log");
        let overread_line = log_text
            .lines()
            .find(|line| line.contains("Overread into Lead-In/Out"))
            .expect("log 必须记录 Overread 字段");
        assert!(
            overread_line.contains("No"),
            "恢复轮关闭 -O 后 log 必须如实写 No：{overread_line}"
        );
        // 进度事件携带 stall/fallback 标记（UI 即时提示）。
        assert!(
            events
                .iter()
                .any(|event| event.stall_seconds == Some(120)
                    && event.fallback == Some("overreadDisabled")),
            "事件必须带 stall/fallback 标记：{events:?}"
        );
        // 恢复成功仍正常写成功清单（结果已明确告警，不是静默成功）。
        assert!(report.manifest_path.is_some(), "恢复成功应正常生成清单");
    }

    #[test]
    fn cancellation_between_retry_rounds_returns_cancelled() {
        // R95：取消发生在重试决策点 → 不再发起下一次读盘，终态 cancelled。
        let temp = TempDir::new("cancel-retry");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().script = vec![FakeReadOutcome::ReadError];
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let deps = harness.deps(None);
        let result = run_rip(
            "test-job",
            &deps,
            &default_request(temp.path()),
            &cancel,
            &mut |event: RipProgress| {
                // 首个读盘失败事件（带 error_kind）即请求取消。
                if event.error_kind == Some("readError") {
                    cancel.cancel();
                }
                events.push(event);
            },
        );
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_CANCELLED");
        assert_eq!(harness.backend_factory.calls(), 1, "取消后不得再读盘");
    }

    #[test]
    fn retry_rounds_zero_disables_automatic_retry() {
        // R95：maxRetryRounds=0 时保持历史行为（只读一次），失败仍是 CD_READ_ERRORS。
        let temp = TempDir::new("no-retry");
        let harness = Harness::new(test_toc(false), false);
        harness.backend_factory.backend.lock().unwrap().fail = true;
        let mut request = default_request(temp.path());
        request.max_retry_rounds = 0;
        let (result, _events) = run(&harness, &request, None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_READ_ERRORS");
        assert_eq!(harness.backend_factory.calls(), 1);
        assert_eq!(error.retry.expect("应带重试信息").attempts, 1);
    }

    #[test]
    fn non_retryable_error_classification_blocks_bad_disc_retry() {
        let media_changed = BackendError::read_error("new disc").with_read_failure(ReadFailure {
            retry_blocked: true,
            ..Default::default()
        });
        assert!(!media_changed.retryable_read());
        for kind in [
            crate::cd::backend::BackendErrorKind::DeviceBusy,
            crate::cd::backend::BackendErrorKind::Cancelled,
            crate::cd::backend::BackendErrorKind::Io,
        ] {
            assert!(!BackendError::new(kind, "Frame read failed!").retryable_read());
        }
        let read = BackendError::read_error("D:/取消/无盘/设备忙/READERR: 999");
        assert!(read.retryable_read());
        assert!(read.read_failure.is_none());
    }

    #[test]
    fn unknown_trailing_data_boundary_fails_before_reading_the_disc() {
        let temp = TempDir::new("trailing-data-precheck");
        let toc = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (15_000, TrackKind::Data, None)],
            20_000,
        )
        .unwrap();
        let harness = Harness::new(toc, false);
        let (result, _) = run(&harness, &default_request(temp.path()), None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_CUE_FAILED", "{error}");
        assert!(error.message.contains("会话边界证据"), "{error}");
        assert_eq!(harness.backend_factory.calls(), 0);
        assert!(staging_leftovers(temp.path()).is_empty());
    }

    #[test]
    fn audio_data_audio_mixed_mode_fails_before_reading_the_disc() {
        // 音频/数据/音频混合模式无法用单段音频镜像表示：必须在**读盘前**拒绝，
        // 而不是读完整盘后才在 CUE 阶段失败并丢弃全部 PCM。
        let temp = TempDir::new("mixed-mode-precheck");
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (1200, TrackKind::Data, None),
                (2400, TrackKind::Audio, None),
            ],
            4200,
        )
        .unwrap();
        let harness = Harness::new(toc, false);
        let (result, _events) = run(&harness, &default_request(temp.path()), None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_CUE_FAILED", "{error}");
        assert!(
            error.message.contains("数据轨") || error.message.contains("轨 2"),
            "错误应指出夹层数据轨：{}",
            error.message
        );
        assert_eq!(
            harness.backend_factory.calls(),
            0,
            "必须在读盘前失败（不得耗时读完整盘）"
        );
        assert!(
            staging_leftovers(temp.path()).is_empty(),
            "前置拒绝不得创建/残留 staging"
        );
    }

    #[test]
    fn probe_error_maps_to_probe_error_code() {
        let temp = TempDir::new("probe-fail");
        let harness = Harness::new(test_toc(false), false);
        *harness.probe.report.lock().unwrap() = None;
        let (result, _events) = run(&harness, &default_request(temp.path()), None);
        let error = result.unwrap_err();
        assert_eq!(error.code, "CD_NO_DISC", "{error}");
    }

    #[test]
    fn request_validation_rejects_invalid_combinations() {
        let request = RipRequest {
            drive_letter: '?',
            output_dir: PathBuf::from("relative"),
            whole_image: false,
            split_tracks: false,
            keep_htoa: true,
            flac_level: 9,
            parallel_jobs: 0,
            offset_override: None,
            accurate_rip: false,
            paranoia_level: CD_DEFAULT_PARANOIA_LEVEL,
            max_retries: CD_DEFAULT_MAX_RETRIES,
            repeat_rips: CD_DEFAULT_REPEAT_RIPS,
            max_retry_rounds: CD_DEFAULT_MAX_RETRY_ROUNDS,
            ctdb: false,
            ctdb_repair: None,
            cover_path: None,
            metadata: RipMetadata::default(),
            lyrics: RipLyricsOptions::default(),
            generate_sha256_manifest: true,
        };
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_DRIVE");

        let temp = TempDir::new("validate");
        let mut request = default_request(temp.path());
        request.flac_level = 9;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.flac_level = 5;
        // R95：读盘重试设置范围兜底校验（前端已校验；后端仍拒绝非法值）。
        request.paranoia_level = 4;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.paranoia_level = 3;
        request.max_retries = 51;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.max_retries = 10;
        // R225：`repeat_rips=0` = 禁用 -Z（单遍）合法；1 仍非法；2..=5 合法；6 越界。
        request.repeat_rips = CD_REPEAT_RIPS_DISABLED;
        assert!(
            request.validate().is_ok(),
            "repeat_rips=0 必须允许（禁用 -Z、单遍读取）"
        );
        for allowed in CD_REPEAT_RIPS_MIN..=CD_REPEAT_RIPS_MAX {
            request.repeat_rips = allowed;
            assert!(
                request.validate().is_ok(),
                "repeat_rips={allowed} 必须允许"
            );
        }
        request.repeat_rips = 1;
        assert_eq!(
            request.validate().unwrap_err().code,
            "CD_INVALID_OPTIONS",
            "repeat_rips=1 仍非法（单次重复无意义）"
        );
        request.repeat_rips = 6;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.repeat_rips = 2;
        // F4（P2-4）：旧预设 -r 5 + -Z 5 不再硬拒绝（run_rip 自动提升为 -r 6）。
        request.repeat_rips = 5;
        request.max_retries = 5;
        assert!(
            request.validate().is_ok(),
            "repeat_rips=5 时 -r 5 必须允许（自动提升为 -r 6，兼容旧预设）"
        );
        request.max_retries = 6;
        assert!(
            request.validate().is_ok(),
            "repeat_rips=5 时 -r 6 必须允许"
        );
        // 越界 -r 仍必须拒绝（4 / 51）。
        request.max_retries = 4;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.max_retries = 51;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.repeat_rips = 2;
        request.max_retries = 10;
        request.max_retry_rounds = 3;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.max_retry_rounds = 2;
        request.whole_image = false;
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_OPTIONS");
        request.split_tracks = true;
        request.metadata.tracks = vec![
            TrackMetadata {
                number: 1,
                title: Some("a".to_string()),
                artist: None,
                isrc: None,
            },
            TrackMetadata {
                number: 1,
                title: Some("b".to_string()),
                artist: None,
                isrc: None,
            },
        ];
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_METADATA");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn request_validation_accepts_linux_drive_slots() {
        let temp = TempDir::new("validate-linux-slots");
        for letter in ['0', 'a'] {
            let mut request = default_request(temp.path());
            request.drive_letter = letter;
            assert!(
                request.validate().is_ok(),
                "Linux 槽位 {letter:?} 必须通过校验（/dev/srN）"
            );
            assert_eq!(
                normalize_rip_drive_letter(letter),
                letter,
                "Linux 槽位不得被大写化/折叠"
            );
        }
        // 大写字母在 Linux 上是跨平台 mock/Windows 盘符，保留原样。
        assert_eq!(normalize_rip_drive_letter('A'), 'A');
    }

    #[test]
    fn request_validation_rejects_punctuation_drive_on_all_platforms() {
        let temp = TempDir::new("validate-drive-punctuation");
        let mut request = default_request(temp.path());
        request.drive_letter = '!';
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_DRIVE");
        let mut request = default_request(temp.path());
        request.drive_letter = ' ';
        assert_eq!(request.validate().unwrap_err().code, "CD_INVALID_DRIVE");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn normalize_rip_drive_letter_uppercases_windows_letters() {
        assert_eq!(normalize_rip_drive_letter('e'), 'E');
        assert_eq!(normalize_rip_drive_letter('E'), 'E');
    }

    #[test]
    fn cd_text_is_fallback_metadata_and_request_wins() {
        let temp = TempDir::new("metadata");
        let harness = Harness::new(test_toc(false), true);
        let mut request = default_request(temp.path());
        request.metadata.album = None;
        request.metadata.album_artist = None;
        request.metadata.tracks = vec![TrackMetadata {
            number: 2,
            title: Some("用户覆盖曲名".to_string()),
            artist: Some("用户艺术家".to_string()),
            isrc: None,
        }];
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("CD-TEXT 回退应成功");
        assert_eq!(report.metadata.album.as_deref(), Some("CD-TEXT Album"));
        assert_eq!(
            report.metadata.album_artist.as_deref(),
            Some("CD-TEXT Artist")
        );
        let track1 = report
            .metadata
            .tracks
            .iter()
            .find(|track| track.number == 1)
            .unwrap();
        assert_eq!(track1.title.as_deref(), Some("CD-TEXT Track 1"));
        let track2 = report
            .metadata
            .tracks
            .iter()
            .find(|track| track.number == 2)
            .unwrap();
        assert_eq!(track2.title.as_deref(), Some("用户覆盖曲名"));
        assert_eq!(track2.artist.as_deref(), Some("用户艺术家"));
    }

    #[test]
    fn duplicate_album_directory_gets_unique_suffix() {
        let temp = TempDir::new("duplicate-dir");
        let harness = Harness::new(test_toc(false), false);
        let request = default_request(temp.path());
        let first = run(&harness, &request, None).0.expect("第一次应成功");
        let second = run(&harness, &request, None).0.expect("第二次应自动换目录");
        assert_ne!(first.output_dir, second.output_dir);
        assert!(
            second
                .output_dir
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("(2)")),
            "第二个目录应带 (2) 后缀：{}",
            second.output_dir.display()
        );
    }

    #[test]
    fn htoa_export_disabled_keeps_htoa_classification_but_no_separate_file() {
        let temp = TempDir::new("htoa-keep-off");
        let harness = Harness::new(test_toc(true), false);
        let mut request = default_request(temp.path());
        request.split_tracks = true;
        request.whole_image = false;
        request.keep_htoa = false;
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("keep_htoa=false 应正常抓轨");
        assert!(report.htoa.is_real());
        assert!(!report.htoa_exported);
        assert!(
            report.outputs.iter().all(|output| !output
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("HTOA"))),
            "keep_htoa=false 时不得输出 HTOA 文件"
        );
    }

    #[test]
    fn cover_is_copied_to_output_and_embedded_input_is_detected() {
        let temp = TempDir::new("cover");
        let harness = Harness::new(test_toc(false), false);
        let cover_source = temp.path().join("source-cover.jpg");
        std::fs::write(&cover_source, [0xFFu8, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0]).unwrap();
        let mut request = default_request(temp.path());
        request.cover_path = Some(cover_source);
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("带封面抓轨应成功");
        let cover = report
            .outputs
            .iter()
            .find(|output| output.kind == OutputKind::Cover)
            .expect("封面应作为独立产物落盘");
        assert!(cover.path.is_file());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("无法识别为 JPEG/PNG")),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn offset_table_lookup_and_tool_helpers() {
        let temp = TempDir::new("tools");
        let env = ProbeEnv::for_test(temp.path());
        assert!(locate_offsets_table(&env, false).is_none());
        let deps = temp.path().join("local/Blushift/deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(
            deps.join("DriveOffsets.bin"),
            synthetic_offset_record(667, "PIONEER  - BD-RW   BDR-UD04", 255),
        )
        .unwrap();
        let located = locate_offsets_table(&env, false).expect("deps 根下的偏移表应被找到");
        let table = load_offset_table(Some(&located)).expect("合法表应加载成功");
        assert_eq!(table.len(), 1);
        let tools = ToolPaths {
            cyanrip: None,
            flac: None,
            offsets: Some(located),
        };
        assert_eq!(missing_tools(&tools), vec!["cyanrip", "flac"]);
    }

    #[test]
    fn portable_offsets_payload_is_located_and_marked_bundled() {
        // R93 A：离线包内置 `<exe>\data\deps\DriveOffsets.bin` 必须能被运行时定位，
        // 且来源推断为 bundled（sidecar 缺失时）。
        let temp = TempDir::new("tools-portable");
        let env = ProbeEnv::for_test(temp.path());
        let portable_deps = temp.path().join("app/data/deps");
        std::fs::create_dir_all(&portable_deps).unwrap();
        std::fs::write(
            portable_deps.join("DriveOffsets.bin"),
            synthetic_offset_record(667, "PIONEER  - BD-RW   BDR-UD04", 255),
        )
        .unwrap();
        let located = locate_offsets_table(&env, false).expect("便携 payload 的偏移表应被找到");
        assert_eq!(located, portable_deps.join("DriveOffsets.bin"));
        let view = load_offset_table_view(&env, &located).expect("合法表应加载");
        assert_eq!(view.origin, OffsetTableOrigin::Bundled);
        assert_eq!(view.table.len(), 1);
        assert!(view.snapshot_date.is_none());
        assert!(view.backup_path.is_none());
        // 同上，但用户自动同步表（%LOCALAPPDATA%\Blushift\data）优先于便携内置表。
        let user_dir = temp.path().join("local/Blushift/data");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(
            user_dir.join("DriveOffsets.bin"),
            synthetic_offset_record(6, "PIONEER  - BD-RW   BDR-UD04", 1),
        )
        .unwrap();
        let located = locate_offsets_table(&env, false).expect("用户表应优先");
        assert_eq!(located, user_dir.join("DriveOffsets.bin"));
        let view = load_offset_table_view(&env, &located).unwrap();
        assert_eq!(view.origin, OffsetTableOrigin::UserTable);
    }

    #[test]
    fn resolve_offset_reports_verification_and_table_metadata() {
        let identity = || DriveIdentity {
            vendor: "PIONEER".to_string(),
            product: "BD-RW   BDR-UD04".to_string(),
            revision: "1.00".to_string(),
            serial_number: None,
            bus_type: Some("SATA".to_string()),
            device_type: Some(5),
            is_optical: true,
        };
        let table = DriveOffsetTable::parse(&synthetic_offset_record(
            667,
            "PIONEER  - BD-RW   BDR-UD04",
            255,
        ))
        .unwrap()
        .with_origin(OffsetTableOrigin::AutoSynced)
        .with_snapshot_date(Some("2026-10-29".to_string()));
        let mut warnings = Vec::new();
        let resolution = resolve_offset(Some(&table), Some(&identity()), None, &mut warnings);
        assert_eq!(resolution.offset, 667);
        assert_eq!(resolution.source, OffsetSource::AccurateRipTable);
        assert!(resolution.verified, "官方表命中必须标记已验证");
        assert_eq!(resolution.table_origin, Some(OffsetTableOrigin::AutoSynced));
        assert_eq!(resolution.table_records, Some(1));
        assert_eq!(resolution.table_date.as_deref(), Some("2026-10-29"));
        assert!(warnings.is_empty());
        assert!(resolution.describe().contains("已验证"));

        // 手动覆盖：未验证 + 明确 warning（AR/CTDB mismatch 不得判校验不通过）。
        let mut warnings = Vec::new();
        let manual = resolve_offset(Some(&table), Some(&identity()), Some(-54), &mut warnings);
        assert_eq!(manual.offset, -54);
        assert_eq!(manual.source, OffsetSource::UserOverride);
        assert!(!manual.verified);
        assert!(manual.table_origin.is_none());
        assert!(
            warnings.iter().any(|warning| warning.contains("校验结论不可靠")
                || warning.contains("校验不通过")),
            "{warnings:?}"
        );
        assert!(manual.describe().contains("未验证"));

        // 缺表/无身份：默认 0 + 未验证。
        let mut warnings = Vec::new();
        let defaulted = resolve_offset(None, None, None, &mut warnings);
        assert_eq!(defaulted.offset, 0);
        assert_eq!(defaulted.source, OffsetSource::DefaultZero);
        assert!(!defaulted.verified);
        assert!(warnings.iter().any(|warning| warning.contains("未验证")));
    }
    #[test]
    fn offset_risk_and_ar_offset_report_warnings_are_explicit() {
        // 文案按偏移方向提示盘首/盘尾可能静音、需复核偏移与盘面，不引用内部缺陷编号或实现名。
        assert!(large_offset_tail_silence_warning(587).is_none());
        assert!(large_offset_tail_silence_warning(-587).is_none());
        assert!(large_offset_tail_silence_warning(0).is_none());
        // 代数方向（A[k] = R[k + d]）：+667 读进 lead-out（盘尾），-667 读进
        // lead-in（盘首）；两条分支不得再写反。
        let warning = large_offset_tail_silence_warning(667).expect("+667 必须提示");
        assert!(warning.contains("587"), "{warning}");
        assert!(warning.contains("+667"), "{warning}");
        assert!(warning.contains("末轨末尾"), "{warning}");
        assert!(warning.contains("lead-out"), "{warning}");
        assert!(!warning.contains("首轨开头"), "{warning}");
        assert!(warning.contains("AR v1/v2"), "{warning}");
        assert!(warning.contains("AR/CTDB"), "{warning}");
        for forbidden in ["R111", "libcdio", "cyanrip", "mismatch", "whipper issue #234"] {
            assert!(
                !warning.contains(forbidden),
                "用户文案不得包含内部/开发叙事 {forbidden:?}：{warning}"
            );
        }
        let negative = large_offset_tail_silence_warning(-667).expect("-667 必须提示");
        assert!(negative.contains("首轨开头"), "{negative}");
        assert!(negative.contains("lead-in"), "{negative}");
        assert!(!negative.contains("末轨末尾"), "{negative}");
        // 小负偏移不触发大偏移阈值提示，但 `-O` 关闭说明仍要指出盘首方向。
        assert!(large_offset_tail_silence_warning(-48).is_none());
        let small_negative = cd_overread_disabled_warning(-48);
        assert!(small_negative.contains("首轨开头"), "{small_negative}");
        assert!(small_negative.contains("lead-in"), "{small_negative}");
        assert!(!small_negative.contains("末轨末尾"), "{small_negative}");
        // 正偏移的默认 `-O` 关闭说明同样指向盘尾。
        let positive_overread = cd_overread_disabled_warning(667);
        assert!(positive_overread.contains("末轨末尾"), "{positive_overread}");
        assert!(positive_overread.contains("lead-out"), "{positive_overread}");
        // R103：AR offset 报告文案（仅「未验证 + AR mismatch」时提示）。
        let ar = ar_offset_report_warning(ArStatus::NotVerified, false)
            .expect("未验证的 AR mismatch 必须提示");
        assert!(ar.contains("Offsetted by N"), "{ar}");
        assert!(ar.contains("±2939"), "{ar}");
        assert!(ar_offset_report_warning(ArStatus::Partial, false).is_some());
        assert!(ar_offset_report_warning(ArStatus::NotVerified, true).is_none());
        assert!(ar_offset_report_warning(ArStatus::Verified, false).is_none());
        assert!(ar_offset_report_warning(ArStatus::Offline, false).is_none());
    }

    #[test]
    fn big_verified_offset_emits_tail_silence_warning_in_report_and_log() {
        let temp = TempDir::new("offset-risk-report");
        let harness = Harness::new(test_toc(false), false);
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let (result, _events) = run(&harness, &default_request(temp.path()), Some(&table));
        let report = result.expect("+667 抓轨应成功");
        assert_eq!(report.read_offset, 667);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("末轨末尾") && warning.contains("587")),
            "|offset|>587 必须写「末轨末尾可能静音」warning（正偏移缺 lead-out）：{:?}",
            report.warnings
        );
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("末轨末尾") && log_text.contains("587"),
            "偏移提示必须进 log notes"
        );
        assert!(
            !log_text.contains("libcdio-paranoia）在超过该阈值时有已知读错位"),
            "R111 后不得再写旧误导文案"
        );
    }

    #[test]
    fn repeat_read_verification_sets_quality_test_crc_and_mismatch_warning() {
        let toc = test_toc(false);
        let frames: Vec<u32> = toc
            .audio_tracks()
            .map(|track| {
                toc.audio_track_length_frames_by_number(track.number)
                    .unwrap()
            })
            .collect();
        let mut tracks: Vec<CapturedTrack> = frames
            .iter()
            .enumerate()
            .map(|(index, frames)| captured_track(index as u8 + 1, *frames))
            .collect();
        // 轨 1：-Z 2 五轮读取收敛到三个相同 CRC，且与解码产物匹配。
        let crc1 = crc::eac_crc32(&tracks[0].pcm_le_bytes);
        let early_crcs = [crc1 ^ 1, crc1 ^ 2];
        tracks[0].read_verification = Some(RepeatReadVerification {
            required_matches: 2,
            passes: 5,
            crcs: vec![early_crcs[0], early_crcs[1], crc1, crc1, crc1],
            output_crc: Some(crc1),
            limit_reached: false,
        });
        // 轨 2：重复读取彼此一致，但 cyanrip 报的 CRC ≠ 本地解码 PCM CRC
        // （跨「读盘 → FLAC 编码 → 解码 → 回读」链路的完整性警告）。
        let crc2 = crc::eac_crc32(&tracks[1].pcm_le_bytes);
        let bogus = !crc2;
        tracks[1].read_verification = Some(RepeatReadVerification {
            required_matches: 2,
            passes: 3,
            crcs: vec![bogus; 3],
            output_crc: Some(bogus),
            limit_reached: false,
        });
        // 轨 3：达到重复上限仍未一致（读盘不稳定）。
        tracks[2].read_verification = Some(RepeatReadVerification {
            required_matches: 2,
            passes: 10,
            crcs: vec![1, 2],
            output_crc: None,
            limit_reached: true,
        });
        let captured = CapturedDisc {
            tracks,
            htoa_pcm: None,
            pre_emphasis_tracks: vec![2],
            stall_recovery: None,
        };
        let mut warnings = Vec::new();
        let checks = compute_track_checks(&toc, &captured, Some(2), &mut warnings);
        assert!(checks[0].copy_ok, "一致且 CRC 匹配 → Copy OK");
        assert!(
            !checks[1].copy_ok,
            "cyanrip CRC ≠ 本地 CRC → 不能标 Copy OK"
        );
        assert!(!checks[2].copy_ok, "重复上限仍未一致 → 不能标 Copy OK");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("编码/解码链路")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("已达重复上限仍未一致")),
            "{warnings:?}"
        );

        let logs = build_track_logs(&toc, &checks, &ResolvedMetadata::default(), &[], None);
        let repeat0 = logs[0].repeat_read.as_ref().unwrap();
        assert_eq!(repeat0.passes, 5);
        assert_eq!(repeat0.crcs, vec![early_crcs[0], early_crcs[1], crc1]);
        assert!(repeat0.consistent);
        assert_eq!(logs[0].test_crc, Some(crc1), "一致时写 Test CRC");
        assert_eq!(logs[0].eac_crc, Some(crc1));
        assert_eq!(logs[0].track_quality_percent, Some(60.0));
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.starts_with("轨道 1 "))
        );
        assert!(logs[1].pre_emphasis, "读盘结果的 pre-emphasis 必须进 log");
        assert_eq!(logs[1].test_crc, None, "Copy CRC 不一致不能写 Test CRC");
        assert_eq!(logs[1].eac_crc, Some(crc2));
        let repeat1 = logs[1].repeat_read.as_ref().unwrap();
        assert!(repeat1.consistent, "轨 2 的重复读取彼此一致");
        assert!(
            !repeat1.matches_copy_crc,
            "接受轮 CRC ≠ 本地 Copy CRC 必须记录链路可疑"
        );
        assert!(logs[2].repeat_read.as_ref().unwrap().limit_reached);
        assert!(
            logs[2].track_quality_percent.unwrap() < 50.0,
            "多次重读才放弃的轨 quality 必须显著低于 100%"
        );
        assert!(logs[2].repeat_read.as_ref().unwrap().crcs.len() >= 2);
    }

    #[test]
    fn eac_peak_level_matches_exact_16bit_extremes() {
        assert_eq!(compute_eac_peak_level_percent(&[]), 0.0);
        assert_eq!(compute_eac_peak_level_percent(&[0, 0, 0, 0]), 0.0);
        // i16::MIN（-32768）→ 100.0；i16::MAX（32767）→ 99.9。
        assert_eq!(
            compute_eac_peak_level_percent(&i16::MIN.to_le_bytes()),
            100.0
        );
        assert_eq!(
            compute_eac_peak_level_percent(&i16::MAX.to_le_bytes()),
            99.9
        );
        // 0x4000 = 16384 → 50.0%；负值与正值取绝对值，混合时取最大。
        let pcm = [
            0x00, 0x00, // 0
            0x00, 0x40, // 16384
            0x00, 0xC0, // -16384
            0x01, 0x00, // 256（忽略）
        ];
        assert_eq!(compute_eac_peak_level_percent(&pcm), 50.0);
        // 0.5 LSB 级差异也应向下截断到 0.1% 精度。
        let one = 1i16.to_le_bytes();
        assert_eq!(compute_eac_peak_level_percent(&one), 0.0);
        let three = 3i16.to_le_bytes();
        assert_eq!(compute_eac_peak_level_percent(&three), 0.0);
        let hundred = 100i16.to_le_bytes();
        assert_eq!(compute_eac_peak_level_percent(&hundred), 0.3);
    }

    #[test]
    fn repeat_read_verification_requires_evidence_for_copy_ok() {
        let toc = test_toc(false);
        let frames = toc
            .audio_track_length_frames_by_number(1)
            .expect("轨道 1 长度");
        let track = captured_track(1, frames);
        let crc = crc::eac_crc32(&track.pcm_le_bytes);
        let good = RepeatReadVerification {
            required_matches: 2,
            passes: 3,
            crcs: vec![crc; 3],
            output_crc: Some(crc),
            limit_reached: false,
        };
        let mut captured = CapturedDisc {
            tracks: vec![track],
            htoa_pcm: None,
            pre_emphasis_tracks: Vec::new(),
            stall_recovery: None,
        };
        for verification in [
            None,
            Some(RepeatReadVerification {
                output_crc: None,
                ..good.clone()
            }),
            Some(RepeatReadVerification {
                passes: 2,
                crcs: vec![crc; 2],
                ..good.clone()
            }),
            Some(RepeatReadVerification {
                required_matches: 1,
                ..good
            }),
        ] {
            let has_accepted_crc = verification
                .as_ref()
                .is_some_and(|read| read.output_crc.is_some());
            captured.tracks[0].read_verification = verification;
            let mut warnings = Vec::new();
            let checks = compute_track_checks(&toc, &captured, Some(2), &mut warnings);
            let logs = build_track_logs(&toc, &checks, &ResolvedMetadata::default(), &[], None);
            assert!(!logs[0].copy_ok);
            assert_eq!(logs[0].test_crc, None);
            assert_eq!(logs[0].eac_crc, Some(crc));
            assert_eq!(logs[0].track_quality_percent, None);
            let repeat = logs[0].repeat_read.as_ref().unwrap();
            assert!(!repeat.consistent);
            assert_eq!(repeat.matches_copy_crc, has_accepted_crc);
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("轨道 1 的重复读取校验未通过"))
            );
        }

        captured.tracks[0].read_verification = None;
        let checks = compute_track_checks(
            &toc,
            &captured,
            Some(CD_REPEAT_RIPS_DISABLED),
            &mut Vec::new(),
        );
        let logs = build_track_logs(&toc, &checks, &ResolvedMetadata::default(), &[], None);
        assert!(logs[0].copy_ok);
        assert_eq!(logs[0].test_crc, None);
        assert!(logs[0].repeat_read.is_none());
    }

    #[test]
    fn resolved_genre_and_date_flow_to_album_tags_and_cue_metadata() {
        // M10：ResolvedMetadata.{genre,date} 必须同时进入 Vorbis GENRE/DATE 与
        // 外部 CUE 的 REM GENRE/REM DATE（不能只写其中一个）。
        let toc = test_toc(false);
        let ids = collect_disc_ids(&toc);
        let metadata = ResolvedMetadata {
            album: Some("Fixture Album".to_string()),
            album_artist: Some("Fixture Artist".to_string()),
            date: Some("2005-02-14".to_string()),
            genre: Some("Jazz".to_string()),
            ..ResolvedMetadata::default()
        };
        let tags = build_album_tags(&metadata, &ids);
        assert_eq!(tags.genre.as_deref(), Some("Jazz"));
        assert_eq!(tags.date.as_deref(), Some("2005-02-14"));

        let captured = CapturedDisc::default();
        let cue = build_cue_metadata(&toc, &metadata, &ids, &captured);
        assert_eq!(cue.genre.as_deref(), Some("Jazz"));
        assert_eq!(cue.date.as_deref(), Some("2005-02-14"));
        let rendered = crate::cd::cue::render_cue(
            &toc,
            &crate::cd::cue::CueOptions::new(crate::cd::cue::CueLayout::SingleImage {
                file_name: "image.flac".to_string(),
            })
            .with_metadata(cue),
        )
        .unwrap();
        assert!(rendered.starts_with("REM GENRE \"Jazz\"\nREM DATE 2005-02-14\n"));
    }

    #[test]
    fn split_image_pcm_preserves_htoa_pcm() {
        let toc = Toc::from_layout(
            &[
                (200, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        // 音频镜像 = Track 01 正片（14800 帧）+ Track 02（15000 帧）。
        let audio_frames = 14_800 + 15_000;
        let image = vec![0x22u8; audio_frames * crate::cd::toc::BYTES_PER_SECTOR as usize];
        let htoa = vec![0x11u8; 200 * crate::cd::toc::BYTES_PER_SECTOR as usize];
        let captured =
            split_image_pcm_into_captured(&toc, &image, &[2], Some(&htoa)).expect("切分应成功");
        assert_eq!(
            captured.htoa_pcm.as_deref(),
            Some(htoa.as_slice()),
            "HTOA PCM 不得在修复镜像切分时被丢弃"
        );
        assert_eq!(captured.pre_emphasis_tracks, vec![2]);
        assert_eq!(captured.tracks[0].pcm_le_bytes.len(), 14_800 * 2352);
        assert_eq!(captured.tracks[1].pcm_le_bytes.len(), 15_000 * 2352);
    }

    #[test]
    fn read_errors_failure_reports_estimated_error_positions() {
        let mut offset_warnings = Vec::new();
        let offset = resolve_offset(None, None, None, &mut offset_warnings);
        let attempts = vec![ReadAttemptReport {
            attempt: 1,
            retry_round: 0,
            error_kind: Some("readError"),
            retryable: true,
            errors: 2,
            message: "read failure".into(),
            read_failure: Some(Box::new(ReadFailure {
                reported_errors: 2,
                estimated_lbas: [(1, vec![100, 101])].into(),
                ..Default::default()
            })),
        }];
        let error = read_errors_failure(&attempts, None, None, &offset);
        assert_eq!(error.code, "CD_READ_ERRORS");
        assert!(error.message.contains("≈ LBA 100,101"), "{}", error.message);
        assert!(error.message.contains("估算"), "{}", error.message);
        assert!(
            error.message.contains("无法确定具体坏道位置") || error.message.contains("非精确"),
            "{}",
            error.message
        );

        let mut exact = attempts[0].clone();
        exact.message = "X".repeat(400);
        exact.read_failure.as_mut().unwrap().failed_lsns = vec![45, 991];
        let precise = read_errors_failure(&[exact], None, None, &offset);
        assert!(
            precise.message.contains("LSN：45、991"),
            "{}",
            precise.message
        );
        assert!(!precise.message.contains("≈ LBA"));

        // 完全没有位置信息时回退文案必须明确「无法确定具体坏道位置」。
        let fallback = read_errors_failure(
            &[ReadAttemptReport {
                message: "失败 LSN: 99；其他 012345 数字".to_string(),
                read_failure: None,
                ..attempts[0].clone()
            }],
            None,
            None,
            &offset,
        );
        assert!(
            fallback.message.contains("无法确定具体坏道位置"),
            "{}",
            fallback.message
        );
    }

    fn captured_track(number: u8, frames: u32) -> CapturedTrack {
        CapturedTrack {
            number,
            pcm_le_bytes: vec![number; frames as usize * 2352],
            errors: Vec::new(),
            read_verification: None,
        }
    }

    #[test]
    fn image_pcm_follows_toc_order_even_if_backend_is_shuffled() {
        let toc = test_toc(false);
        let frames: Vec<u32> = toc
            .audio_tracks()
            .map(|track| {
                toc.audio_track_length_frames_by_number(track.number)
                    .unwrap()
            })
            .collect();
        // 后端乱序返回：3、1、2。
        let captured = CapturedDisc {
            tracks: vec![
                captured_track(3, frames[2]),
                captured_track(1, frames[0]),
                captured_track(2, frames[1]),
            ],
            htoa_pcm: None,
            pre_emphasis_tracks: Vec::new(),
            stall_recovery: None,
        };
        // 集合与长度正确时校验通过（顺序由 build_image_pcm 负责）。
        validate_captured(&toc, &captured).expect("轨号集合/帧长正确时应通过");
        let mut expected = Vec::new();
        expected.extend(vec![1u8; frames[0] as usize * 2352]);
        expected.extend(vec![2u8; frames[1] as usize * 2352]);
        expected.extend(vec![3u8; frames[2] as usize * 2352]);
        assert_eq!(
            build_image_pcm(&toc, &captured, HtoaStatus::NotCandidate),
            expected,
            "整轨镜像必须按 TOC 音频轨顺序拼装"
        );
        assert_eq!(build_audio_image_pcm(&toc, &captured), expected);
    }

    #[test]
    fn tampered_read_results_fail_before_encoding() {
        for (tag, drop_track, short_track) in
            [("drop", Some(2u8), None), ("short", None, Some(2u8))]
        {
            let temp = TempDir::new(&format!("tamper-{tag}"));
            let harness = Harness::new(test_toc(false), false);
            {
                let mut state = harness.backend_factory.backend.lock().unwrap();
                state.drop_track = drop_track;
                state.short_track = short_track;
            }
            let (result, _) = run(&harness, &default_request(temp.path()), None);
            let error = result.expect_err("残缺/截断的读盘结果必须失败");
            assert_eq!(error.code, "CD_PCM_INCOMPLETE", "{tag}: {error}");
            assert_eq!(
                harness.encoder_factory.creates.load(Ordering::Relaxed),
                0,
                "完整性校验必须在编码前完成"
            );
            assert!(staging_leftovers(temp.path()).is_empty());
        }
    }

    #[test]
    fn ctdb_image_excludes_htoa_prefix() {
        let temp = TempDir::new("ctdb-no-htoa");
        let harness = Harness::new(test_toc(true), false);
        let (result, _) = run(&harness, &default_request(temp.path()), None);
        let report = result.expect("应成功");
        assert_eq!(report.htoa, HtoaStatus::Real { frames: 300 });
        let toc = report.toc.clone();
        let expected_bytes: usize = toc
            .audio_tracks()
            .map(|track| {
                toc.audio_track_length_frames_by_number(track.number)
                    .unwrap() as usize
                    * 2352
            })
            .sum();
        let image = harness
            .online
            .last_ctdb_image
            .lock()
            .unwrap()
            .clone()
            .expect("启用 CTDB 时应收到镜像");
        assert_eq!(
            image.len(),
            expected_bytes,
            "CTDB 输入必须从 Track 01 INDEX 01 起算、不含 HTOA 前缀"
        );
        // fake PCM 首字节 = 轨号：首字节必须是 Track 01 的 1，而不是 HTOA 的 0x42。
        assert_eq!(image[0], 1);
        assert!(!image[..16].iter().all(|byte| *byte == 0x42));
    }

    #[test]
    fn split_keep_htoa_false_cue_does_not_reference_missing_file() {
        let temp = TempDir::new("cue-no-htoa");
        let harness = Harness::new(test_toc(true), false);
        let mut request = default_request(temp.path());
        request.whole_image = false;
        request.split_tracks = true;
        request.keep_htoa = false;
        let (result, _) = run(&harness, &request, None);
        let report = result.expect("keep_htoa=false 应成功");
        assert!(report.htoa.is_real());
        assert!(!report.htoa_exported);
        let cue = report
            .outputs
            .iter()
            .find(|output| output.kind == OutputKind::Cue)
            .expect("应输出 CUE");
        let text = std::fs::read_to_string(&cue.path).unwrap();
        assert!(
            !text.contains("00 - HTOA.flac"),
            "CUE 不得引用不存在的 HTOA 文件：{text}"
        );
        assert!(
            text.contains("PREGAP"),
            "未导出 HTOA 时 Track 01 pregap 必须用 PREGAP 表达：{text}"
        );
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("FILE \"") {
                let name = rest.split('"').next().unwrap();
                let path = report.output_dir.join(name);
                assert!(
                    path.is_file(),
                    "CUE 引用的文件必须真实存在：{}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn catalog_and_isrc_are_normalized_before_the_read() {
        let temp = TempDir::new("metadata-normalize");
        let harness = Harness::new(test_toc(false), false);
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let mut request = default_request(temp.path());
        // 厂牌号不是 13 位数字（以前会在读完整盘后以 CD_CUE_FAILED 失败）。
        request.metadata.catalog = Some("WPCL-10234".to_string());
        request.metadata.tracks = vec![TrackMetadata {
            number: 2,
            title: None,
            artist: None,
            // 带 '-' 的 ISRC 应被规范化成 12 位大写 ASCII。
            isrc: Some("jp-u902 503122".to_string()),
        }];
        let (result, _) = run(&harness, &request, Some(&table));
        let report = result.expect("不合规 CATALOG 不得让整盘读完后失败");
        assert!(report.metadata.catalog.is_none());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("CATALOG")),
            "{:?}",
            report.warnings
        );
        let cue = report
            .outputs
            .iter()
            .find(|output| output.kind == OutputKind::Cue)
            .unwrap();
        let text = std::fs::read_to_string(&cue.path).unwrap();
        assert!(
            !text.contains("CATALOG "),
            "不合规 CATALOG 必须被过滤：{text}"
        );
        assert!(
            text.contains("ISRC JPU902503122"),
            "带 '-' 的 ISRC 应规范化为 12 位：{text}"
        );
        assert_eq!(
            harness.backend_factory.calls(),
            1,
            "规范化发生在读盘前，不应导致重读"
        );
    }

    #[test]
    fn normalize_catalog_never_strips_letters_into_a_fake_upc() {
        let mut warnings = Vec::new();
        // 分隔符（空白/连字符）可剔除：13 位直接采用。
        assert_eq!(
            normalize_catalog(Some("4-006381-333931".to_string()), &mut warnings),
            Some("4006381333931".to_string())
        );
        // 12 位 UPC 左补 0 成 EAN-13。
        assert_eq!(
            normalize_catalog(Some("012345678901".to_string()), &mut warnings),
            Some("0012345678901".to_string())
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        // 含字母的厂牌/内部编号：旧实现会删字母后恰好拼出 13 位数字并冒充 UPC。
        for raw in ["CAT-20240101-1234", "WPCL-10234", "40063813339X1"] {
            assert_eq!(
                normalize_catalog(Some(raw.to_string()), &mut warnings),
                None,
                "{raw} 不得被规范化成数字 UPC"
            );
        }
        assert_eq!(normalize_catalog(None, &mut warnings), None);
        assert_eq!(warnings.len(), 3, "每个被拒绝的 catalog 一条 warning");
        assert!(warnings.iter().all(|warning| warning.contains("CATALOG")));
    }

    #[test]
    fn whole_and_split_encoding_progress_is_monotonic_and_has_track() {
        let temp = TempDir::new("progress-both");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.split_tracks = true;
        let (result, events) = run(&harness, &request, None);
        result.expect("整轨 + 分轨应成功");
        let encoding: Vec<&RipProgress> = events
            .iter()
            .filter(|event| event.phase == RipPhase::Encoding)
            .collect();
        assert!(encoding.len() >= 2);
        for pair in encoding.windows(2) {
            assert!(
                pair[0].percent <= pair[1].percent + f64::EPSILON,
                "编码进度不得倒退：{} → {}",
                pair[0].percent,
                pair[1].percent
            );
        }
        assert!(
            encoding
                .iter()
                .any(|event| matches!(event.track, Some(1..=3))),
            "分轨进度必须附轨道号：{:?}",
            encoding.iter().map(|event| event.track).collect::<Vec<_>>()
        );
        for pair in events.windows(2) {
            assert!(
                pair[0].percent <= pair[1].percent + f64::EPSILON,
                "整体进度不得倒退：{:?} → {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn rip_progress_carries_frames_for_rate_estimation() {
        // R133：reading 阶段带跨轨音频帧进度（前端 x/MB/s/ETA 数据源）。
        let reading = RipProgress::new(RipPhase::Reading, PCT_READING_START, "读取")
            .with_track(2)
            .with_frames(1_500, 4_200);
        assert_eq!(reading.frames_read, Some(1_500));
        assert_eq!(reading.frames_total, Some(4_200));

        let clamped = RipProgress::new(RipPhase::Reading, PCT_READING_START, "读取")
            .with_frames(9_999, 4_200);
        assert_eq!(clamped.frames_read, Some(4_200), "帧进度不得超过总帧");

        // 空 TOC（total=0）：保持 None，前端显示 `--` 而不是假 0 字节。
        let empty =
            RipProgress::new(RipPhase::Reading, PCT_READING_START, "读取").with_frames(0, 0);
        assert_eq!(empty.frames_read, None);
        assert_eq!(empty.frames_total, None);

        // 非 reading 阶段（含 probing/encoding）不带帧进度。
        let probing = RipProgress::new(RipPhase::Probing, PCT_PROBING, "探测");
        assert_eq!(probing.frames_read, None);
        assert_eq!(probing.frames_total, None);
    }

    #[test]
    fn inaccurate_verdict_reports_database_max_confidence() {
        let toc = test_toc(false);
        let matches = ArMatchReport {
            total_tracks: 3,
            verified_tracks: 0,
            all_verified: false,
            // 命中轨的最大 confidence 为 0（全未命中），但数据库里有 9。
            max_confidence: 0,
            database_max_confidence: 9,
            record_count: 1,
            matched_records: 0,
            v1_hits: 0,
            v2_hits: 0,
            tracks: (1..=3)
                .map(|track| ArTrackMatch {
                    track,
                    v1_hit: false,
                    v2_hit: false,
                    confidence: 0,
                    matched_records: 0,
                })
                .collect(),
        };
        let online = DiscOnlineReport {
            ar: ArReport {
                status: ArStatus::NotVerified,
                ids: ids::accurate_rip_ids(&toc).ok(),
                matches: Some(matches),
                message: None,
            },
            musicbrainz: MbReport {
                status: MbStatus::NotChecked,
                discid: None,
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: None,
            },
            cover_art: None,
        };
        assert_eq!(
            ar_verdict_for(0, Some(&online)),
            ArVerdict::Inaccurate {
                db_max_confidence: 9
            },
            "log 的 db_max_confidence 必须取数据库真实最大 confidence"
        );
    }

    /* ── R128：抓取后 SHA-256 清单（verify/repair 门禁 + 内容/Unicode/失败）──── */

    #[test]
    fn sha256_manifest_written_after_success_and_covers_final_files() {
        let temp = TempDir::new("manifest-success");
        let harness = Harness::new(test_toc(false), false);
        let request = default_request(temp.path());
        let (result, _) = run(&harness, &request, None);
        let report = result.expect("默认 fake 后端抓轨应成功");
        let manifest_path = report
            .manifest_path
            .clone()
            .expect("成功抓轨应生成 SHA256SUMS.txt");
        assert_eq!(
            manifest_path.file_name().and_then(|name| name.to_str()),
            Some(crate::hash_manifest::MANIFEST_FILE_NAME)
        );
        assert_eq!(
            manifest_path.parent(),
            Some(report.output_dir.as_path()),
            "清单必须在最终专辑目录内"
        );
        let text = std::fs::read_to_string(&manifest_path).expect("读清单");
        assert!(!text.starts_with('\u{feff}'), "清单必须 UTF-8 无 BOM");
        assert!(
            !text.contains("  *"),
            "禁止任务书的两个空格+星号（GNU 不可解析）写法：{text}"
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), report.manifest_files as usize);
        assert!(
            report.manifest_files >= 3,
            "至少应包含 FLAC/CUE/log：{lines:?}"
        );
        let mut names = Vec::new();
        for line in &lines {
            let (sha, name) = line
                .split_once(" *")
                .unwrap_or_else(|| panic!("清单行必须为 `sha *name`：{line}"));
            assert_eq!(sha.len(), 64, "SHA-256 必须 64 位 hex：{line}");
            let path = report.output_dir.join(name);
            assert!(path.is_file(), "清单条目必须是最终目录内文件：{path:?}");
            assert_eq!(
                sha,
                crate::cd::log::sha256_file(&path).expect("重算哈希"),
                "清单哈希必须与最终文件一致：{name}"
            );
            names.push(name);
        }
        assert!(
            names.iter().any(|name| name.ends_with(".flac")),
            "必须包含最终 FLAC：{names:?}"
        );
        assert!(
            names.iter().any(|name| name.ends_with(".log")),
            "必须包含最终 log：{names:?}"
        );
        assert!(
            names.iter().any(|name| name.ends_with(".json")),
            "必须包含 JSON sidecar：{names:?}"
        );
        assert!(
            !names
                .iter()
                .any(|name| *name == crate::hash_manifest::MANIFEST_FILE_NAME),
            "清单不得包含自身"
        );
        // Unicode 专辑名产生的文件名必须无损写进清单（UTF-8）。
        assert!(
            names
                .iter()
                .any(|name| name.contains('专') || name.contains('测')),
            "Unicode 文件名必须原样写入：{names:?}"
        );
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("SHA256 清单")),
            "结果摘要必须写清单路径：{:?}",
            report.log_summary
        );
        assert!(report.manifest_error.is_none());
        assert!(report.manifest_skipped_reason.is_none());
    }

    #[test]
    fn sha256_manifest_skipped_when_verify_not_passed() {
        let temp = TempDir::new("manifest-verify-fail");
        let harness = Harness::new(test_toc(false), false);
        // 官方表精确命中 → offset verified；AR 明确 NotVerified → 校验不通过。
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        *harness
            .online
            .ar_status_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ArStatus::NotVerified);
        let mut request = default_request(temp.path());
        request.ctdb = false;
        request.ctdb_repair = None;
        let (result, _) = run_with_calibration(&harness, &request, Some(&table), None);
        let report = result.expect("verify 不通过不阻断抓轨（只在结果中明确标识）");
        assert!(report.offset_verified);
        assert!(
            report.manifest_path.is_none(),
            "verify 不通过不得生成「成功清单」：{report:?}"
        );
        let reason = report.manifest_skipped_reason.clone().expect("必须有跳过原因");
        assert!(
            reason.contains("verifyNotPassed") && reason.contains("AccurateRip"),
            "{reason}"
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("校验未通过") && warning.contains("不生成")),
            "{:?}",
            report.warnings
        );
        assert!(!report.output_dir.join("SHA256SUMS.txt").exists());
    }

    #[test]
    fn sha256_manifest_skipped_when_disabled() {
        let temp = TempDir::new("manifest-disabled");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.generate_sha256_manifest = false;
        let (result, _) = run(&harness, &request, None);
        let report = result.expect("关闭清单不影响抓轨");
        assert!(report.manifest_path.is_none());
        assert!(
            report
                .manifest_skipped_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("disabled")),
            "{:?}",
            report.manifest_skipped_reason
        );
        assert!(!report.output_dir.join("SHA256SUMS.txt").exists());
    }

    /// CTDB mismatch（未修复）→ 不生成清单；repair 应用且复核通过 → 放行。
    #[test]
    fn manifest_gate_blocks_ctdb_mismatch_unless_repair_verified() {
        let temp = TempDir::new("manifest-gate");
        let mut request = default_request(temp.path());
        request.accurate_rip = false;
        request.ctdb = true;
        let mismatch = CtdbVerdict::Mismatch {
            expected: 0x1111_1111,
            actual: 0x2222_2222,
            confidence: 5,
        };
        let reason = cd_manifest_verify_gate(&request, true, 3, None, Some(&mismatch), None, false)
            .expect("未修复的 CTDB mismatch 必须阻止成功清单");
        assert!(
            matches!(&reason, CdManifestVerifyBlock::Failed(message) if message.contains("CTDB")),
            "{reason:?}"
        );
        // 修复失败（report 存在但 status=failed）仍阻止。
        let failed = CtdbRepairReport::skipped(
            "failed",
            crate::cd::repair::CODE_DOWNLOAD_FAILED,
            "下载失败",
        );
        assert!(
            cd_manifest_verify_gate(
                &request,
                true,
                3,
                None,
                Some(&mismatch),
                Some(&failed),
                false
            )
            .is_some()
        );
        let mut applied = CtdbRepairReport::skipped(
            "applied",
            crate::cd::repair::CODE_APPLIED,
            "已修复（模拟）",
        );
        applied.target_ctdb_id = Some(0x3333_3333);
        applied.ctdb_id_after = applied.target_ctdb_id;
        applied.track_crcs_checked = Some(3);
        applied.track_crcs_matched = Some(3);
        // verify 报告的高 confidence 条目与实际修复的条目不同。
        for (used_for_encoding, repair_applied) in [(false, true), (true, false), (true, true)] {
            applied.used_for_encoding = used_for_encoding;
            assert_eq!(
                cd_manifest_verify_gate(
                    &request,
                    true,
                    3,
                    None,
                    Some(&mismatch),
                    Some(&applied),
                    repair_applied
                )
                .is_none(),
                used_for_encoding && repair_applied
            );
        }
        // 修后 CRC 即便等于原始 mismatch 的高 confidence 条目，也必须命中实际修复条目。
        applied.ctdb_id_after = Some(0x1111_1111);
        assert!(matches!(
            cd_manifest_verify_gate(&request, true, 3, None, Some(&mismatch), Some(&applied), true),
            Some(CdManifestVerifyBlock::Failed(_))
        ));
        applied.ctdb_id_after = applied.target_ctdb_id;
        applied.target_ctdb_id = None;
        assert!(matches!(
            cd_manifest_verify_gate(&request, true, 3, None, Some(&mismatch), Some(&applied), true),
            Some(CdManifestVerifyBlock::Failed(_))
        ));
        applied.target_ctdb_id = applied.ctdb_id_after;
        // 修后 AR 确认有 CRC 不匹配时阻止清单。
        request.accurate_rip = true;
        applied.ar_recheck = Some(CtdbRepairArRecheck {
            before_summary: None,
            after_summary: "部分匹配".to_string(),
            after_outcome: VerificationOutcome::Partial,
            after_verified_tracks: 2,
            after_total_tracks: 3,
        });
        let reason = cd_manifest_verify_gate(
            &request,
            true,
            3,
            None,
            Some(&mismatch),
            Some(&applied),
            true,
        )
        .expect("修复后 AR 复核未全通过必须阻止清单");
        assert!(
            matches!(&reason, CdManifestVerifyBlock::Failed(message) if message.contains("AccurateRip 复核")),
            "{reason:?}"
        );

        for (outcome, blocks_manifest) in [
            (VerificationOutcome::ChecksumMismatch, true),
            (VerificationOutcome::NetworkFailure, false),
            (VerificationOutcome::NotInDatabase, false),
            (VerificationOutcome::NotChecked, false),
        ] {
            let recheck = applied.ar_recheck.as_mut().unwrap();
            recheck.after_outcome = outcome;
            recheck.after_verified_tracks = 0;
            assert_eq!(
                cd_manifest_verify_gate(
                    &request,
                    true,
                    3,
                    None,
                    Some(&mismatch),
                    Some(&applied),
                    true,
                )
                .is_some(),
                blocks_manifest,
                "{outcome:?}",
            );
        }
    }

    /// 已知「整盘 CTDBID 命中但逐轨 CRC 校验失败」必须阻止清单；
    /// 普通网络/离线/服务器 `Unavailable` 保持既有放行策略。
    #[test]
    fn manifest_gate_blocks_ctdb_track_crc_verify_failure_but_allows_offline() {
        let temp = TempDir::new("manifest-gate-ctdb-track-crc");
        let mut request = default_request(temp.path());
        request.accurate_rip = false;
        request.ctdb = true;
        let known = CtdbVerdict::Unavailable {
            message: format!(
                "[{CTDB_TRACK_CRC_VERIFY_FAILED_CODE}] CTDB 整盘 CTDBID 命中，\
                 但逐轨 CRC 长度/内容不符或本地逐轨 CRC 不可计算"
            ),
        };
        let Some(CdManifestVerifyBlock::Failed(reason)) =
            cd_manifest_verify_gate(&request, true, 3, None, Some(&known), None, false)
        else {
            panic!("已知逐轨 CRC 校验失败必须阻止成功清单");
        };
        assert!(reason.contains("逐轨 CRC 校验失败"), "{reason}");
        assert!(
            reason.contains(CTDB_TRACK_CRC_VERIFY_FAILED_CODE),
            "{reason}"
        );

        // 普通 Unavailable（离线/网络/服务器/取消）不是已知逐轨失败：保持原策略。
        for message in [
            "[CD_ONLINE_UNVERIFIED_OFFLINE] 离线，未完成 CTDB 校验".to_string(),
            "[CD_ONLINE_NETWORK_FAILURE] 网络失败".to_string(),
            "[CD_ONLINE_SERVER_ERROR] 服务器错误".to_string(),
            "普通未校验原因".to_string(),
            format!("[CD_ONLINE_SERVER_ERROR] server mentioned {CTDB_TRACK_CRC_VERIFY_FAILED_CODE}"),
        ] {
            let unavailable = CtdbVerdict::Unavailable { message };
            assert!(
                cd_manifest_verify_gate(&request, true, 3, None, Some(&unavailable), None, false)
                    .is_none(),
                "普通 Unavailable 不得被当成已知逐轨 CRC 失败"
            );
        }
    }

    /// 修复报告可记录整盘复核通过，清单需要覆盖所有音频轨的 CRC 证据。
    #[test]
    fn repair_verify_label_and_manifest_require_track_crc_evidence_for_passed() {
        let temp = TempDir::new("repair-track-evidence");
        let mut request = default_request(temp.path());
        request.accurate_rip = false;
        request.ctdb = true;
        let mismatch = CtdbVerdict::Mismatch {
            expected: 0x1111_1111,
            actual: 0x2222_2222,
            confidence: 5,
        };
        let mut applied =
            CtdbRepairReport::skipped("applied", crate::cd::repair::CODE_APPLIED, "已修复（模拟）");
        applied.target_ctdb_id = Some(0x1111_1111);
        applied.ctdb_id_after = applied.target_ctdb_id;
        applied.used_for_encoding = true;

        // checked=0 / None：只有整盘 CTDBID 证据 → 绝不写 passed。
        for (checked, matched) in [(Some(0u32), Some(0u32)), (None, None)] {
            applied.track_crcs_checked = checked;
            applied.track_crcs_matched = matched;
            assert_eq!(
                repair_verify_label(&applied),
                "passed_whole_disc_only",
                "无逐轨证据时绝不能声称逐轨 passed（checked={checked:?} matched={matched:?}）"
            );
            assert!(matches!(
                cd_manifest_verify_gate(
                    &request,
                    true,
                    2,
                    None,
                    Some(&mismatch),
                    Some(&applied),
                    true
                ),
                Some(CdManifestVerifyBlock::Incomplete(_))
            ));
        }

        // 有逐轨证据但不全一致：标签 failed，manifest 拒绝。
        for (checked, matched) in [
            (Some(2), Some(1)),
            (Some(0), Some(1)),
            (None, Some(0)),
            (Some(2), None),
        ] {
            applied.track_crcs_checked = checked;
            applied.track_crcs_matched = matched;
            assert_eq!(repair_verify_label(&applied), "failed");
            assert!(
                matches!(
                    cd_manifest_verify_gate(
                        &request,
                        true,
                        2,
                        None,
                        Some(&mismatch),
                        Some(&applied),
                        true
                    ),
                    Some(CdManifestVerifyBlock::Failed(_))
                ),
                "逐轨 CRC 不一致时不得放行成功清单"
            );
        }

        applied.track_crcs_checked = Some(1);
        applied.track_crcs_matched = Some(1);
        assert!(matches!(
            cd_manifest_verify_gate(&request, true, 2, None, Some(&mismatch), Some(&applied), true),
            Some(CdManifestVerifyBlock::Incomplete(_))
        ));
        applied.track_crcs_checked = Some(2);
        applied.track_crcs_matched = Some(2);
        assert_eq!(repair_verify_label(&applied), "passed");
        assert!(
            cd_manifest_verify_gate(&request, true, 2, None, Some(&mismatch), Some(&applied), true)
                .is_none()
        );
    }

    /// AR mismatch 仅在偏移已验证时才判「校验不通过」（R93：未验证偏移结论不可靠）。
    #[test]
    fn manifest_gate_ar_mismatch_requires_verified_offset() {
        let temp = TempDir::new("manifest-gate-ar");
        let mut request = default_request(temp.path());
        request.ctdb = false;
        request.ctdb_repair = None;
        let online = DiscOnlineReport {
            ar: crate::cd::online::ArReport {
                status: ArStatus::NotVerified,
                ids: None,
                matches: None,
                message: None,
            },
            musicbrainz: crate::cd::online::MbReport {
                status: crate::cd::online::MbStatus::NotChecked,
                discid: None,
                releases: Vec::new(),
                suggestions: Vec::new(),
                message: None,
            },
            cover_art: None,
        };
        assert!(
            cd_manifest_verify_gate(&request, false, 3, Some(&online), None, None, false).is_none(),
            "偏移未验证时 AR mismatch 不得判校验不通过"
        );
        let Some(CdManifestVerifyBlock::Failed(reason)) =
            cd_manifest_verify_gate(&request, true, 3, Some(&online), None, None, false)
        else {
            panic!("偏移已验证 + AR NotVerified = 校验不通过");
        };
        assert!(reason.contains("AccurateRip"), "{reason}");
        // 离线/未收录不是「校验不通过」。
        let mut unverified = online.clone();
        unverified.ar.status = ArStatus::Offline;
        assert!(
            cd_manifest_verify_gate(&request, true, 3, Some(&unverified), None, None, false).is_none()
        );
    }



    fn run_with_calibration(
        harness: &Harness,
        request: &RipRequest,
        offsets: Option<&DriveOffsetTable>,
        calibration: Option<&crate::cd::calibrate::CalibrationStore>,
    ) -> (Result<RipReport, RipError>, Vec<RipProgress>) {
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let mut progress = |event: RipProgress| events.push(event);
        let deps = RipDeps {
            probe: &harness.probe,
            backend_factory: &harness.backend_factory,
            encoder_factory: &harness.encoder_factory,
            online: &harness.online,
            offsets,
            calibration,
            extra_warnings: Vec::new(),
        };
        let result = run_rip("test-job", &deps, request, &cancel, &mut progress);
        (result, events)
    }

    /// 校准记录（型号与 fake INQUIRY 一致）。
    fn calibration_store_with(
        offset: i32,
        origin: crate::cd::calibrate::OffsetOrigin,
    ) -> crate::cd::calibrate::CalibrationStore {
        use crate::cd::calibrate::{CalibrationRecord, CalibrationStore, OffsetOrigin};
        let identity = crate::cd::probe_win32::DriveIdentity {
            vendor: "PIONEER".to_string(),
            product: "BD-RW   BDR-UD04".to_string(),
            revision: "1.00".to_string(),
            serial_number: None,
            bus_type: Some("SATA".to_string()),
            device_type: Some(5),
            is_optical: true,
        };
        let mut record =
            CalibrationRecord::manual('E', Some(&identity), offset, "2026-11-29T00:00:00Z");
        if origin == OffsetOrigin::AccurateRipCalibration {
            // 转成 AR 校准记录形态（测试构造；真实路径由 `calibrate::run` 产出）。
            record.origin = OffsetOrigin::AccurateRipCalibration;
            record.verified = true;
            record.reference_disc = Some("Test Disc".to_string());
            record.ar_disc_id1 = Some(0x1234);
            record.ar_disc_id2 = Some(0x5678);
            record.ar_confidence = Some(12);
            record.tracks_confirmed = 2;
            record.tracks_total = 2;
            record.note = None;
        } else if origin == OffsetOrigin::EacReferenceDiscCalibration {
            record.origin = OffsetOrigin::EacReferenceDiscCalibration;
            record.verified = true;
            record.reference_disc = Some("Bjork - Debut".to_string());
            record.reference_disc_id = Some(0xA80C_7F0C);
            record.fingerprint_match = Some(1);
            record.fingerprint_pair = Some(11_760);
            record.read_variant = Some("cyanrip:track_selection+flac_decode".to_string());
            record.tracks_confirmed = 1;
            record.tracks_total = 1;
            record.note = None;
        }
        let mut store = CalibrationStore::new();
        store.upsert(record).expect("合法校准记录");
        store
    }

    fn identity_for_tests() -> crate::cd::probe_win32::DriveIdentity {
        crate::cd::probe_win32::DriveIdentity {
            vendor: "PIONEER".to_string(),
            product: "BD-RW   BDR-UD04".to_string(),
            revision: "1.00".to_string(),
            serial_number: None,
            bus_type: Some("SATA".to_string()),
            device_type: Some(5),
            is_optical: true,
        }
    }

    /// EAC 参考盘校准记录（可指定 tentative = verified false）。
    fn eac_calibration_record(offset: i32, verified: bool) -> crate::cd::calibrate::CalibrationRecord {
        use crate::cd::calibrate::CalibrationRecord;
        let identity = identity_for_tests();
        let mut record =
            CalibrationRecord::manual('E', Some(&identity), offset, "2026-11-29T00:00:00Z");
        record.origin = crate::cd::calibrate::OffsetOrigin::EacReferenceDiscCalibration;
        record.verified = verified;
        record.tentative = !verified;
        record.reference_disc = Some("Bjork - Debut".to_string());
        record.reference_disc_id = Some(0xA80C_7F0C);
        record.fingerprint_match = Some(1);
        record.fingerprint_pair = Some(11_760);
        record.read_variant = Some("cyanrip:track_selection+flac_decode".to_string());
        record.tracks_confirmed = 1;
        record.tracks_total = 1;
        record.note = None;
        record
    }

    fn ar_calibration_record(offset: i32) -> crate::cd::calibrate::CalibrationRecord {
        let mut store = calibration_store_with(
            offset,
            crate::cd::calibrate::OffsetOrigin::AccurateRipCalibration,
        );
        store.records.remove(0)
    }

    #[test]
    fn table_and_verified_cache_conflict_is_not_auto_applied() {
        let temp = TempDir::new("calibration-table-cache-conflict");
        let harness = Harness::new(test_toc(false), false);
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let store = calibration_store_with(
            600,
            crate::cd::calibrate::OffsetOrigin::AccurateRipCalibration,
        );
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, Some(&table), Some(&store));
        let report = result.expect("表/缓存冲突时仍应能抓轨（回退 0）");
        assert_eq!(
            report.read_offset, 0,
            "R114：官方表与已验证缓存数值冲突时两者都不自动采用 → 回退 0"
        );
        assert_eq!(report.offset_source, OffsetSource::DefaultZero);
        assert!(!report.offset_verified);
        assert!(report.offset_calibration.is_none());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("读偏移来源冲突")
                    && warning.contains("不自动采用任一值")),
            "{:?}",
            report.warnings
        );
        // 用户本次显式覆盖仍然置顶（即使存在表/缓存冲突）。
        let mut request = default_request(temp.path());
        request.offset_override = Some(700);
        let (result, _) = run_with_calibration(&harness, &request, Some(&table), Some(&store));
        let report = result.expect("手动覆盖抓轨应成功");
        assert_eq!(report.read_offset, 700);
        assert_eq!(report.offset_source, OffsetSource::UserOverride);
    }

    #[test]
    fn table_exact_match_wins_over_same_verified_cache() {
        let temp = TempDir::new("calibration-table-cache-same");
        let harness = Harness::new(test_toc(false), false);
        let table = synthetic_offset_table(600, "PIONEER  - BD-RW   BDR-UD04", 255);
        let store = calibration_store_with(
            600,
            crate::cd::calibrate::OffsetOrigin::AccurateRipCalibration,
        );
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, Some(&table), Some(&store));
        let report = result.expect("表/缓存一致时抓轨应成功");
        assert_eq!(report.read_offset, 600);
        assert_eq!(
            report.offset_source,
            OffsetSource::AccurateRipTable,
            "R114：官方表精确匹配优先于缓存"
        );
        assert!(report.offset_verified);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("一致")),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn saved_calibration_record_is_used_when_table_absent_and_logs_evidence() {
        let temp = TempDir::new("calibration-log");
        let harness = Harness::new(test_toc(false), false);
        let store = calibration_store_with(
            600,
            crate::cd::calibrate::OffsetOrigin::AccurateRipCalibration,
        );
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, None, Some(&store));
        let report = result.expect("带校准记录的抓轨应成功");
        assert_eq!(
            report.read_offset, 600,
            "无官方表时已保存的已验证校准应被采用"
        );
        assert_eq!(
            report.offset_source,
            OffsetSource::DriveCalibration,
            "结果来源必须是 calibrated"
        );
        let calibration = report.offset_calibration.expect("应有校准信息");
        assert!(calibration.verified);
        assert_eq!(calibration.reference_disc.as_deref(), Some("Test Disc"));
        assert_eq!(calibration.origin, OffsetOrigin::AccurateRipCalibration);
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("偏移已校准") && line.contains("Test Disc")),
            "AR/CTDB 结论必须显示「偏移已校准（参考盘 X，AR 命中）」：{:?}",
            report.log_summary
        );
        // log 文本必须带校准行（EAC log 可溯源）
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(log_text.contains("Read offset calibration"), "{log_text}");
        assert!(log_text.contains("AccurateRip hit"), "{log_text}");

        // 用户本次显式覆盖 > 已保存校准
        let mut request = default_request(temp.path());
        request.offset_override = Some(700);
        let (result, _) = run_with_calibration(&harness, &request, None, Some(&store));
        let report = result.expect("手动覆盖抓轨应成功");
        assert_eq!(report.read_offset, 700);
        assert_eq!(report.offset_source, OffsetSource::UserOverride);
        assert!(report.offset_calibration.is_none());
    }

    #[test]
    fn fuzzy_table_suggestion_is_not_auto_applied() {
        // R114：DriveOffsets 只有容错/同厂商模糊匹配（exact=false）→ 未验证建议，需用户确认。
        // 表内记录与探测身份仅「USB 前缀剥离」后匹配（exact=false）。
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW BDR-UD04", 255);
        let fuzzy_identity = crate::cd::probe_win32::DriveIdentity {
            vendor: "PIONEER".to_string(),
            product: "USB BD-RW BDR-UD04".to_string(),
            revision: "1.00".to_string(),
            serial_number: None,
            bus_type: Some("USB".to_string()),
            device_type: Some(5),
            is_optical: true,
        };
        let mut warnings = Vec::new();
        let resolution = resolve_offset_with_calibration(
            Some(&table),
            Some(&fuzzy_identity),
            None,
            'E',
            None,
            &mut warnings,
        );
        assert_eq!(resolution.offset, 0, "模糊建议不得自动采用");
        assert_eq!(resolution.source, OffsetSource::DefaultZero);
        assert!(!resolution.verified);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("未精确收录") || warning.contains("需用户")),
            "{warnings:?}"
        );
    }

    #[test]
    fn manual_confirmation_record_is_used_but_marked_unverified() {
        let temp = TempDir::new("calibration-manual");
        let harness = Harness::new(test_toc(false), false);
        let store =
            calibration_store_with(42, crate::cd::calibrate::OffsetOrigin::ManualConfirmation);
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, None, Some(&store));
        let report = result.expect("手动确认偏移抓轨应成功");
        assert_eq!(report.read_offset, 42);
        assert_eq!(report.offset_source, OffsetSource::UserOverride);
        let calibration = report.offset_calibration.expect("应有校准信息");
        assert!(!calibration.verified, "手动确认不得标记已验证");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("手动确认")),
            "{:?}",
            report.warnings
        );
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("手动确认")),
            "{:?}",
            report.log_summary
        );
    }

    #[test]
    fn eac_reference_calibration_record_is_used_when_table_absent_and_logs_evidence() {
        let temp = TempDir::new("calibration-eacref-log");
        let harness = Harness::new(test_toc(false), false);
        let mut store = crate::cd::calibrate::CalibrationStore::new();
        store
            .upsert(eac_calibration_record(600, true))
            .expect("合法 EAC 记录");
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, None, Some(&store));
        let report = result.expect("带 EAC 参考盘校准的抓轨应成功");
        assert_eq!(
            report.read_offset, 600,
            "无官方表时已交叉验证的 EAC 记录应被采用"
        );
        assert_eq!(report.offset_source, OffsetSource::DriveCalibration);
        assert!(report.offset_verified, "交叉验证通过的 EAC 记录应 verified");
        let calibration = report.offset_calibration.expect("应有校准信息");
        assert_eq!(
            calibration.origin,
            crate::cd::calibrate::OffsetOrigin::EacReferenceDiscCalibration
        );
        assert_eq!(calibration.reference_disc.as_deref(), Some("Bjork - Debut"));
        assert_eq!(calibration.reference_disc_id, Some(0xA80C_7F0C));
        assert_eq!(calibration.fingerprint_match, Some(1));
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("偏移已校准") && line.contains("EAC 参考盘")),
            "结果摘要必须展示 EAC 参考盘来源/标题/命中数：{:?}",
            report.log_summary
        );
        // log 文本 + JSON sidecar 均可溯源。
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(log_text.contains("EAC reference disc"), "{log_text}");
        assert!(log_text.contains("Bjork - Debut"), "{log_text}");
        assert!(log_text.contains("0xA80C7F0C"), "{log_text}");
        let json_text = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json_text).unwrap();
        let calibration_json = &value["drive"]["offset_calibration"];
        assert_eq!(
            calibration_json["source"].as_str(),
            Some("eac_reference_disc_calibration")
        );
        assert_eq!(
            calibration_json["referenceDiscId"].as_u64(),
            Some(0xA80C_7F0Cu64)
        );
        assert_eq!(calibration_json["fingerprintMatch"].as_u64(), Some(1));
    }

    #[test]
    fn tentative_eac_reference_record_is_not_auto_applied() {
        let temp = TempDir::new("calibration-eacref-tentative");
        let harness = Harness::new(test_toc(false), false);
        let mut store = crate::cd::calibrate::CalibrationStore::new();
        store
            .upsert(eac_calibration_record(600, false))
            .expect("合法 tentative EAC 记录");
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, None, Some(&store));
        let report = result.expect("带 tentative 记录的抓轨应成功（回退 0）");
        assert_eq!(
            report.read_offset, 0,
            "R114：EAC tentative 缓存**不自动采用** → 回退 0 并明确未验证"
        );
        assert_eq!(report.offset_source, OffsetSource::DefaultZero);
        assert!(!report.offset_verified);
        assert!(report.offset_calibration.is_none());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("tentative") && warning.contains("不自动采用")),
            "{:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("读偏移未验证")),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn ar_and_eac_calibration_conflict_is_not_auto_applied() {
        let temp = TempDir::new("calibration-conflict");
        let harness = Harness::new(test_toc(false), false);
        let mut store = crate::cd::calibrate::CalibrationStore::new();
        store
            .upsert(ar_calibration_record(600))
            .expect("合法 AR 记录");
        store
            .upsert(eac_calibration_record(700, true))
            .expect("合法 EAC 记录");
        assert_eq!(store.records.len(), 2, "不同来源记录应并存");
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, Some(&table), Some(&store));
        let report = result.expect("冲突时仍应能抓轨（回退官方表）");
        assert_eq!(
            report.read_offset, 667,
            "AR/EAC 冲突时不得自动采用任一校准值，应回退官方表"
        );
        assert_eq!(report.offset_source, OffsetSource::AccurateRipTable);
        assert!(report.offset_calibration.is_none());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("读偏移校准记录冲突")
                    && warning.contains("不自动采用")),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn calibration_priority_is_ar_then_eac_then_manual() {
        let temp = TempDir::new("calibration-priority");
        let harness = Harness::new(test_toc(false), false);
        let request = default_request(temp.path());
        // AR 与 EAC 一致 → 用 AR（优先级更高）。
        let mut store = crate::cd::calibrate::CalibrationStore::new();
        store.upsert(ar_calibration_record(600)).unwrap();
        store.upsert(eac_calibration_record(600, true)).unwrap();
        store
            .upsert(crate::cd::calibrate::CalibrationRecord::manual(
                'E',
                Some(&identity_for_tests()),
                42,
                "now",
            ))
            .unwrap();
        let (result, _) = run_with_calibration(&harness, &request, None, Some(&store));
        let report = result.expect("优先级抓轨应成功");
        assert_eq!(report.read_offset, 600);
        assert_eq!(
            report.offset_calibration.as_ref().map(|info| info.origin),
            Some(crate::cd::calibrate::OffsetOrigin::AccurateRipCalibration)
        );
        // 没有 AR → EAC 高于手动确认。
        let mut store = crate::cd::calibrate::CalibrationStore::new();
        store.upsert(eac_calibration_record(600, true)).unwrap();
        store
            .upsert(crate::cd::calibrate::CalibrationRecord::manual(
                'E',
                Some(&identity_for_tests()),
                42,
                "now",
            ))
            .unwrap();
        let (result, _) = run_with_calibration(&harness, &request, None, Some(&store));
        let report = result.expect("EAC 优先抓轨应成功");
        assert_eq!(report.read_offset, 600);
        assert_eq!(
            report.offset_calibration.as_ref().map(|info| info.origin),
            Some(crate::cd::calibrate::OffsetOrigin::EacReferenceDiscCalibration)
        );
    }

    #[test]
    fn unverified_offset_marks_ar_mismatch_as_unreliable() {
        let temp = TempDir::new("calibration-unverified");
        let harness = Harness::new(test_toc(false), false);
        // 模拟「偏移未验证 + AR 有记录但不匹配」：mismatch 不得直接判失败。
        *harness.online.ar_status_override.lock().unwrap() = Some(ArStatus::NotVerified);
        let request = default_request(temp.path());
        let (result, _) = run_with_calibration(&harness, &request, None, None);
        let report = result.expect("抓轨本身应成功（校验结论如实降级）");
        assert_eq!(report.offset_source, OffsetSource::DefaultZero);
        assert!(!report.offset_verified, "回退 0 必须未验证");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("读偏移未验证")
                    && warning.contains("校验结论不可靠")),
            "未验证偏移必须写「校验结论不可靠」warning：{:?}",
            report.warnings
        );
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("不匹配不能判定为“校验不通过”")
                    && line.contains("校验结论不可靠")),
            "AR/CTDB 不匹配不得直接判失败：{:?}",
            report.log_summary
        );
    }

    /// F4：构造带 non-zero matched_offset / 逐轨 CRC 不一致的 CTDB verified 结论。
    fn fake_ctdb_verified(matched_offset: Option<i32>, track_crc_mismatches: usize) -> CtdbVerdict {
        CtdbVerdict::Verified(CtdbVerified {
            entry_index: 0,
            ctdb_id: 0x1234_5678,
            confidence: 7,
            stride: 11_760,
            has_parity: false,
            track_crcs_checked: 3,
            track_crc_mismatches,
            toc_matches: true,
            matched_offset,
        })
    }

    /// 读取并解析本次抓轨的 JSON sidecar（断言 log.rs 中的 CTDB/read_mode 字段）。
    fn parse_json_log(report: &RipReport) -> crate::cd::log::RipLog {
        let json = std::fs::read_to_string(
            report
                .log_json_path
                .as_ref()
                .expect("成功结果必须写 JSON sidecar"),
        )
        .expect("读取 JSON sidecar");
        crate::cd::log::RipLog::parse_json(&json).expect("JSON sidecar 必须可解析")
    }

    /// F4（P1-1）：CTDB verified 但匹配在非零偏移时，无论读偏移是否已验证都必须
    /// 写显式 warning，并传播到结果摘要/EAC log/JSON sidecar。
    #[test]
    fn ctdb_non_zero_matched_offset_warns_and_propagates_to_log() {
        // ① 读偏移已验证（官方表命中）：warning 提示「可能为不同压片/驱动偏移偏差」。
        let temp = TempDir::new("ctdb-nonzero-verified");
        let harness = Harness::new(test_toc(false), false);
        *harness.online.ctdb_override.lock().unwrap() = Some(fake_ctdb_verified(Some(48), 0));
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let request = default_request(temp.path());
        let (result, _) = run(&harness, &request, Some(&table));
        let report = result.expect("CTDB 非零匹配不阻断抓轨");
        assert!(report.offset_verified);
        let warning = report
            .warnings
            .iter()
            .find(|warning| warning.contains("CTDB 在跨压片偏移"))
            .unwrap_or_else(|| panic!("必须写显式 CTDB 跨压片偏移 warning：{:?}", report.warnings));
        assert!(
            warning.contains("+48 sample pairs") && warning.contains("confidence 7"),
            "{warning}"
        );
        assert!(warning.contains("不同压片版本偏移"), "{warning}");
        assert!(warning.contains("符号可能与 AccurateRip 相反"), "{warning}");
        assert!(warning.contains("非精确 offset 0 命中"), "{warning}");
        assert!(
            warning.contains("请勿直接据此修改已验证的驱动读偏移"),
            "{warning}"
        );
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("offset +48 sample pairs")),
            "结果摘要必须带非零偏移：{:?}",
            report.log_summary
        );
        let text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(text.contains("offset +48 sample pairs"), "{text}");
        let log = parse_json_log(&report);
        assert_eq!(
            log.ctdb.as_ref().map(|ctdb| ctdb.verdict),
            Some(crate::cd::log::CtdbVerdict::Verified {
                confidence: 7,
                matched_offset: Some(48),
                track_crcs_checked: 3,
                track_crc_mismatches: 0,
                entry_index: Some(0),
                ctdb_id: Some(0x1234_5678),
            }),
            "matched_offset 必须传播进 RipLog"
        );

        // ② 读偏移未验证：warning 必须明确「该命中不能视作精确偏移校验通过」。
        let temp = TempDir::new("ctdb-nonzero-unverified");
        let harness = Harness::new(test_toc(false), false);
        *harness.online.ctdb_override.lock().unwrap() = Some(fake_ctdb_verified(Some(-102), 0));
        let request = default_request(temp.path());
        let (result, _) = run(&harness, &request, None);
        let report = result.expect("未验证偏移同样不阻断抓轨");
        assert!(!report.offset_verified);
        let warning = report
            .warnings
            .iter()
            .find(|warning| warning.contains("CTDB 仅在非零偏移"))
            .unwrap_or_else(|| panic!("必须写显式 CTDB 未验证偏移 warning：{:?}", report.warnings));
        assert!(
            warning.contains("-102 sample pairs") && warning.contains("驱动读偏移未验证"),
            "{warning}"
        );
        assert!(warning.contains("可能为压片偏移或驱动读偏移错误"), "{warning}");
        assert!(warning.contains("请勿直接据此改写偏移值"), "{warning}");
        assert!(warning.contains("请勿视作精确偏移校验通过"), "{warning}");
        assert!(warning.contains("建议先完成驱动偏移校准"), "{warning}");
        assert!(
            report.log_summary.iter().any(|line| line
                .contains("cannot confirm exact drive offset calibration")),
            "未验证偏移 + 非零 CTDB 匹配必须进结果摘要：{:?}",
            report.log_summary
        );
        let log = parse_json_log(&report);
        assert_eq!(
            log.ctdb.as_ref().map(|ctdb| ctdb.verdict),
            Some(crate::cd::log::CtdbVerdict::Verified {
                confidence: 7,
                matched_offset: Some(-102),
                track_crcs_checked: 3,
                track_crc_mismatches: 0,
                entry_index: Some(0),
                ctdb_id: Some(0x1234_5678),
            })
        );
    }

    /// F4（P2-5）：整盘 CTDB 命中但逐轨 CRC 不一致必须写 warning 并进 RipLog。
    #[test]
    fn ctdb_track_crc_mismatch_warns_and_propagates_to_log() {
        let temp = TempDir::new("ctdb-track-mismatch");
        let harness = Harness::new(test_toc(false), false);
        *harness.online.ctdb_override.lock().unwrap() = Some(fake_ctdb_verified(None, 1));
        let request = default_request(temp.path());
        let (result, _) = run(&harness, &request, None);
        let report = result.expect("逐轨 CRC 不一致不阻断抓轨（但必须显式告警）");
        let warning = report
            .warnings
            .iter()
            .find(|warning| warning.contains("CTDB 整盘校验命中"))
            .unwrap_or_else(|| panic!("必须写逐轨 CRC warning：{:?}", report.warnings));
        assert!(
            warning.contains("1/3 轨") && warning.contains("逐轨 CRC 不匹配"),
            "{warning}"
        );
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("1 track CRC mismatch(es)")),
            "结果摘要必须带逐轨 CRC 不一致：{:?}",
            report.log_summary
        );
        let log = parse_json_log(&report);
        assert_eq!(
            log.ctdb.as_ref().map(|ctdb| ctdb.verdict),
            Some(crate::cd::log::CtdbVerdict::Verified {
                confidence: 7,
                matched_offset: None,
                track_crcs_checked: 3,
                track_crc_mismatches: 1,
                entry_index: Some(0),
                ctdb_id: Some(0x1234_5678),
            }),
            "track_crc_mismatches 必须传播进 RipLog"
        );
    }

    /// 已知「整盘 CTDBID 命中但逐轨 CRC 校验失败」：不阻断抓轨本身，但必须
    /// 阻止成功清单、写明确 warning/log（不能显示成普通网络/离线未校验）；
    /// 普通离线仍保持既有策略（清单可生成）。
    #[test]
    fn ctdb_track_crc_verify_failure_blocks_manifest_and_is_reported_not_offline() {
        let temp = TempDir::new("ctdb-track-crc-verify-failed");
        let harness = Harness::new(test_toc(false), false);
        let message = format!(
            "[{CTDB_TRACK_CRC_VERIFY_FAILED_CODE}] CTDB 整盘 CTDBID 命中，\
             但逐轨 CRC 长度/内容不符或本地逐轨 CRC 不可计算"
        );
        *harness.online.ctdb_override.lock().unwrap() = Some(CtdbVerdict::Unavailable { message });
        let request = default_request(temp.path());
        let (result, _) = run(&harness, &request, None);
        let report = result.expect("已知逐轨 CRC 失败不阻断抓轨本身");

        assert!(
            report.manifest_path.is_none(),
            "已知逐轨 CRC 校验失败不得生成成功清单"
        );
        let reason = report
            .manifest_skipped_reason
            .as_deref()
            .expect("必须写未生成清单的明确原因");
        assert!(
            reason.contains("逐轨 CRC 校验失败")
                && reason.contains(CTDB_TRACK_CRC_VERIFY_FAILED_CODE),
            "{reason}"
        );
        assert!(
            report.warnings.iter().any(|warning| {
                warning.contains("逐轨 CRC 校验失败")
                    && warning.contains(CTDB_TRACK_CRC_VERIFY_FAILED_CODE)
            }),
            "必须写已知校验失败 warning（不是普通网络诊断）：{:?}",
            report.warnings
        );
        assert!(
            report.log_summary.iter().any(|line| {
                line.contains("逐轨 CRC 校验失败")
                    && line.contains(CTDB_TRACK_CRC_VERIFY_FAILED_CODE)
            }),
            "结果摘要必须显示已知逐轨失败：{:?}",
            report.log_summary
        );
        let text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            text.contains("verification failed"),
            "EAC log 必须显示 verification failed：{text}"
        );
        assert!(text.contains(CTDB_TRACK_CRC_VERIFY_FAILED_CODE), "{text}");
        assert!(
            !text.contains("lookup/verification error"),
            "已知逐轨失败不得退化成普通 lookup error：{text}"
        );
        let log = parse_json_log(&report);
        assert_eq!(
            log.ctdb.as_ref().map(|ctdb| ctdb.verdict),
            Some(crate::cd::log::CtdbVerdict::Error {
                track_crc_verify_failed: true,
            })
        );

        // 普通离线：CTDB Unavailable 仍不阻止清单（既有策略不变）。
        let offline_temp = TempDir::new("ctdb-offline-manifest");
        let offline_harness = Harness::new(test_toc(false), false);
        *offline_harness.online.ctdb_override.lock().unwrap() = Some(CtdbVerdict::Unavailable {
            message: "[CD_ONLINE_UNVERIFIED_OFFLINE] 离线，未完成 CTDB 校验".to_string(),
        });
        let (result, _) = run(
            &offline_harness,
            &default_request(offline_temp.path()),
            None,
        );
        let offline_report = result.expect("普通离线不阻断抓轨");
        assert!(
            offline_report.manifest_path.is_some(),
            "普通离线必须保持原策略：可以生成成功清单"
        );
        assert!(
            offline_report
                .manifest_skipped_reason
                .as_deref()
                .is_none_or(|reason| !reason.contains("逐轨 CRC 校验失败")),
            "普通离线不能被归为已知逐轨失败：{:?}",
            offline_report.manifest_skipped_reason
        );
    }

    /// F4（P2-4）：旧预设 `-r 5` + `-Z 5` 通过 validate，运行时自动提升到 `-r 6`
    /// （后端/日志均为有效值），并写显式自动提升 warning。
    #[test]
    fn legacy_preset_auto_clamps_validation_rounds_and_warns() {
        let temp = TempDir::new("auto-clamp-r");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.max_retries = 5;
        request.repeat_rips = 5;
        request
            .validate()
            .expect("旧预设 (-r 5 + -Z 5) 必须通过 validate");

        let (result, _) = run(&harness, &request, None);
        let report = result.expect("自动提升 -r 后应成功");
        assert!(
            report.warnings.iter().any(|warning| {
                warning.contains("paranoia 验证轮次（-r）5")
                    && warning.contains("整轨重复校验 -Z 5")
                    && warning.contains("已自动提升为 -r 6")
            }),
            "必须写显式自动提升 warning：{:?}",
            report.warnings
        );
        let settings = harness
            .backend_factory
            .last_read_settings()
            .expect("后端必须收到读盘设置");
        assert_eq!(settings.max_retries, 6, "后端必须收到有效 -r 6（不是 5）");
        assert_eq!(settings.repeat_rips, 5);
        let log = parse_json_log(&report);
        assert_eq!(
            log.read_mode.max_retries, 6,
            "EAC log read_mode 必须记录有效 -r 6"
        );
        assert_eq!(log.read_mode.repeat_rips, 5);
    }

    /// R104：repair 成功且复核通过 → 最终 FLAC 必须以 patched PCM 重新编码；
    /// 结果/log/JSON 必须显著标注 applied + 编码来源（不静默）。
    #[test]
    fn repair_applied_reencodes_final_artifacts_with_patched_pcm_and_reports() {
        let temp = TempDir::new("repair-applied");
        let mut harness = Harness::new(test_toc(false), false);
        *harness.online.ar_status_override.get_mut().unwrap() = Some(ArStatus::NotVerified);
        harness.online.ar_recheck_status = Some(ArStatus::Offline);
        harness.online.ctdb_mismatch.store(true, Ordering::Relaxed);
        harness.online.repair_patched.store(true, Ordering::Relaxed);
        let mut request = default_request(temp.path());
        request.ctdb_repair = Some(CtdbRepairRequest {
            enabled: true,
            confirmed: true,
            allow_low_confidence: false,
        });
        let table = synthetic_offset_table(0, "PIONEER  - BD-RW   BDR-UD04", 255);
        let (result, events) = run(&harness, &request, Some(&table));
        let report = result.expect("repair 成功不应阻断抓轨");

        // 1) 最终编码源 = patched PCM（repairApplied=true）。
        assert!(
            report.repair_applied,
            "repair applied 时最终产物必须来自 patched PCM"
        );
        assert_eq!(report.encoding_source, CD_ENCODING_SOURCE_REPAIRED);
        let repair = report.ctdb_repair.as_ref().expect("启用 repair 必须有报告");
        assert_eq!(repair.status, "applied");
        assert!(repair.used_for_encoding);
        assert_eq!(repair.entry_id, Some(168_724));
        assert_eq!(repair.npar, Some(16));
        assert_eq!(repair.corrected_symbols, 3);
        let recheck = repair.ar_recheck.as_ref().unwrap();
        assert!(
            recheck
                .before_summary
                .as_deref()
                .unwrap()
                .contains("Cannot be verified as accurate")
        );
        assert_eq!(recheck.after_outcome, VerificationOutcome::NetworkFailure);
        assert_eq!(report.online.as_ref().unwrap().ar.status, ArStatus::Offline);
        assert!(report.offset_verified);
        assert!(report.manifest_path.is_some());
        // 偏移单位 = CD samples（立体声采样帧），不做 ×2。
        assert_eq!(repair.offset, 0);
        assert_eq!(repair.matched_offset, Some(6));
        assert_eq!(repair.track_crcs_checked, Some(3));
        assert_eq!(repair.track_crcs_matched, Some(3));

        // 2) fake 编码器调用记录：先原始读盘 PCM，再 patched PCM（长度不变、内容不同）。
        let encoded = harness.encoded_pcm();
        let whole: Vec<&Vec<u8>> = encoded
            .iter()
            .filter(|(label, _)| label == "whole")
            .map(|(_, pcm)| pcm)
            .collect();
        assert_eq!(whole.len(), 2, "repair 应用后必须重新编码一次：{encoded:?}");
        assert_eq!(whole[0].len(), whole[1].len(), "patched PCM 长度必须不变");
        assert_ne!(
            whole[0], whole[1],
            "最终编码源必须是 patched PCM（不是原始读盘）"
        );
        assert_eq!(whole[1][0], whole[0][0] ^ 0xFF);
        assert_eq!(whole[1][1], whole[0][1] ^ 0xFF);
        assert_eq!(whole[1][1000], whole[0][1000] ^ 0xFF);

        // 3) 产物存在；EAC log / JSON sidecar 必须写 applied + verify=passed + 编码源。
        for output in &report.outputs {
            assert!(output.path.is_file(), "产物应存在：{}", output.path.display());
        }
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(log_text.contains("not checked (offline)"), "{log_text}");
        assert!(log_text.contains("network/server error"), "{log_text}");
        assert!(log_json.contains("\"ar_recheck_outcome\": \"network_failure\""));
        assert!(log_text.contains("CTDB repair"), "EAC log 必须写 repair 行");
        assert!(log_text.contains("applied"), "EAC log 必须标注 applied");
        assert!(
            log_text.contains("verify=passed"),
            "EAC log 必须标注 verify=passed：{log_text}"
        );
        // 逐轨证据/偏移必须可审计；偏移不得乘 2（CD samples = stereo sample-pairs）。
        assert!(
            log_text.contains("trackCrcs=3/3"),
            "EAC log 必须写逐轨 CRC checked/matched：{log_text}"
        );
        assert!(
            log_text.contains("offset=+0 sample pairs"),
            "EAC log 必须写 repair 读偏移：{log_text}"
        );
        assert!(
            log_text.contains("repairOffset=+6 sample pairs"),
            "EAC log 必须写修复偏移 +6（不是 +12）：{log_text}"
        );
        assert!(
            !log_text.contains("repairOffset=+12"),
            "偏移不得乘 2：{log_text}"
        );
        assert!(
            log_text.contains("ctdb_repaired"),
            "EAC log 必须标注最终编码源 ctdb_repaired"
        );
        assert!(
            log_json.contains("\"outcome\": \"applied\""),
            "JSON sidecar 必须标注 outcome=applied：{log_json}"
        );
        assert!(
            log_json.contains("\"used_for_encoding\": true"),
            "JSON sidecar 必须标注 used_for_encoding=true"
        );
        let log = RipLog::parse_json(&log_json).unwrap();
        assert!(!log.tracks.is_empty());
        assert!(log.tracks.iter().all(|track| {
            track.test_crc.is_none()
                && !track.copy_ok
                && track.eac_crc.is_some()
                && track.repeat_read.is_none()
        }));
        assert!(
            log_json.contains("\"matched_offset\": 6"),
            "主 JSON sidecar 必须写修复偏移 6（不是 12）：{log_json}"
        );
        // 主 log 的 repair 段：偏移/逐轨证据可审计，verify 有逐轨证据才 passed。
        let log = parse_json_log(&report);
        let repair_log = log
            .ctdb_repair
            .as_ref()
            .expect("主 JSON sidecar 必须包含 ctdb_repair");
        assert_eq!(repair_log.offset, 0);
        assert_eq!(repair_log.matched_offset, Some(6));
        assert_eq!(repair_log.track_crcs_checked, Some(3));
        assert_eq!(repair_log.track_crcs_matched, Some(3));
        assert_eq!(repair_log.verify, "passed");
        // ctdb_repair_json 独立 sidecar：修复偏移/单位/逐轨证据必须显式。
        let repair_json_path = std::fs::read_dir(&report.output_dir)
            .expect("读取输出目录")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| {
                path.extension().and_then(|ext| ext.to_str()) == Some("json")
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.contains("CTDB repaired"))
            })
            .expect("启用 repair 且应用成功时必须写 CTDB repair JSON sidecar");
        let repair_json = std::fs::read_to_string(&repair_json_path).unwrap();
        assert!(
            repair_json.contains("\"repairOffset\": 6"),
            "repair JSON 必须写修复偏移 6（不是 12）：{repair_json}"
        );
        assert!(
            repair_json.contains("\"offset\": 0"),
            "repair JSON 必须写读偏移 0：{repair_json}"
        );
        assert!(
            repair_json.contains("\"trackCrcsEvidence\": \"per_track_all_matched\""),
            "repair JSON 必须明确逐轨证据：{repair_json}"
        );
        assert!(
            repair_json.contains("not multiplied by 2"),
            "repair JSON 必须声明偏移单位不乘 2：{repair_json}"
        );
        assert!(
            repair_json.contains("\"verify\": \"passed\""),
            "有逐轨证据时 verify=passed：{repair_json}"
        );
        assert!(
            report.log_summary.iter().any(|line| {
                line.contains("CTDB repair: applied") && line.contains("ctdbRepairedPcm")
            }),
            "结果摘要必须显著告知 applied + 编码源：{:?}",
            report.log_summary
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("由修复后 PCM 重新编码")),
            "必须写「最终产物由修复后 PCM 重新编码」warning：{:?}",
            report.warnings
        );
        // 4) patched WAV 证据保留。
        assert_eq!(repair.patched_files.len(), 1);
        let patched_wav = Path::new(&repair.patched_files[0].path);
        assert!(patched_wav.is_file());
        let repair_sidecar = fs::read_to_string(patched_wav.with_extension("json")).unwrap();
        let repair_json: serde_json::Value = serde_json::from_str(&repair_sidecar).unwrap();
        assert_eq!(repair_json["arRecheck"]["afterOutcome"], "network_failure");

        // 5) 进度阶段顺序不回退（repair 后重编码在 writing 阶段内）。
        let phases: Vec<RipPhase> = events.iter().map(|event| event.phase).collect();
        let order = |phase: RipPhase| match phase {
            RipPhase::Probing => 0,
            RipPhase::Reading => 1,
            RipPhase::Htoa => 2,
            RipPhase::Encoding => 3,
            RipPhase::Verifying => 4,
            RipPhase::Writing => 5,
            RipPhase::Done => 6,
            RipPhase::Error | RipPhase::Cancelled => 7,
        };
        for pair in phases.windows(2) {
            assert!(
                order(pair[0]) <= order(pair[1]),
                "阶段必须单调前进：{:?} → {:?}",
                pair[0],
                pair[1]
            );
        }
        assert!(
            events
                .iter()
                .any(|event| event.message.contains("以 CTDB 修复后 PCM 重新编码")),
            "必须发出修复后重编码进度事件"
        );
        // 原始 AR 查询 + 修复后 AR 复核。
        assert_eq!(harness.online.calls.load(Ordering::Relaxed), 2);
    }

    /// C2/M8：repair 选项必须传「残余偏移 0 + 驱动偏移 + overread」，且 repair
    /// 重编码后封面仍是最终产物之一（不能被静默丢弃）。
    #[test]
    fn repair_options_use_residual_zero_and_cover_survives_reencode() {
        let temp = TempDir::new("repair-options-cover");
        let harness = Harness::new(test_toc(false), false);
        harness.online.ctdb_mismatch.store(true, Ordering::Relaxed);
        harness.online.repair_patched.store(true, Ordering::Relaxed);
        let cover = temp.path().join("cover.png");
        std::fs::write(
            &cover,
            [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        )
        .unwrap();
        let mut request = default_request(temp.path());
        request.cover_path = Some(cover);
        request.ctdb_repair = Some(CtdbRepairRequest {
            enabled: true,
            confirmed: true,
            allow_low_confidence: false,
        });
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let (result, _events) = run(&harness, &request, Some(&table));
        let report = result.expect("repair + 封面不应失败");
        assert!(report.repair_applied);

        let options = harness
            .online
            .last_repair_options
            .lock()
            .unwrap()
            .clone()
            .expect("repair_ctdb 必须收到选项");
        assert_eq!(
            options.read_offset, 0,
            "镜像已补偿硬件偏移，残余 read_offset 必须为 0"
        );
        assert_eq!(
            options.drive_read_offset, 667,
            "驱动读偏移必须单独传入 parity 保护带检查"
        );
        assert!(!options.overread_leadin_leadout);
        assert!(options.offset_verified);

        assert!(
            report.outputs.iter().any(|output| output.kind == OutputKind::Cover),
            "CTDB repair 重编码后封面必须保留在 outputs：{:?}",
            report.outputs
        );
        let cover_output = report
            .outputs
            .iter()
            .find(|output| output.kind == OutputKind::Cover)
            .unwrap();
        assert!(cover_output.path.is_file(), "封面产物必须实际落盘");
    }

    /// R104：repair 失败/未应用 → 最终产物必须仍是原始读盘 PCM（不重编码），
    /// 且 log/JSON 明确记录 failed/not_applied（不静默、不伪造成功）。
    #[test]
    fn repair_failure_keeps_original_pcm_and_is_reported_not_applied() {
        let temp = TempDir::new("repair-failed");
        let harness = Harness::new(test_toc(false), false);
        harness.online.ctdb_mismatch.store(true, Ordering::Relaxed);
        // repair_patched=false → fake repair 返回 failed（无 patched PCM）。
        let mut request = default_request(temp.path());
        request.ctdb_repair = Some(CtdbRepairRequest {
            enabled: true,
            confirmed: true,
            allow_low_confidence: false,
        });
        let table = synthetic_offset_table(0, "PIONEER  - BD-RW   BDR-UD04", 255);
        let (result, _events) = run(&harness, &request, Some(&table));
        let report = result.expect("repair 失败不应阻断抓轨");

        assert!(!report.repair_applied, "repair 失败时不得声称已应用");
        assert_eq!(report.encoding_source, CD_ENCODING_SOURCE_ORIGINAL);
        let repair = report.ctdb_repair.as_ref().expect("启用 repair 必须有报告");
        assert_eq!(repair.status, "failed");
        assert!(!repair.used_for_encoding);
        assert!(repair.patched_files.is_empty(), "失败不得产出 patched 证据");
        assert!(report.manifest_path.is_none());
        assert!(!report.output_dir.join("SHA256SUMS.txt").exists());

        // 只编码一次（原始读盘 PCM），没有 patched 重编码。
        let encoded = harness.encoded_pcm();
        let whole: Vec<&Vec<u8>> = encoded
            .iter()
            .filter(|(label, _)| label == "whole")
            .map(|(_, pcm)| pcm)
            .collect();
        assert_eq!(whole.len(), 1, "repair 失败时不应重编码：{encoded:?}");

        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("CTDB repair") && log_text.contains("failed"),
            "EAC log 必须写明 failed：{log_text}"
        );
        assert!(
            log_text.contains("original_read"),
            "EAC log 必须标注最终编码源 original_read"
        );
        assert!(
            log_json.contains("\"outcome\": \"failed\""),
            "JSON sidecar 必须标注 outcome=failed"
        );
        assert!(
            log_json.contains("\"used_for_encoding\": false"),
            "JSON sidecar 必须标注 used_for_encoding=false"
        );
        assert!(
            report.log_summary.iter().any(|line| {
                line.contains("CTDB repair: failed") && line.contains("originalReadPcm")
            }),
            "结果摘要必须告知未应用 + 原始编码源：{:?}",
            report.log_summary
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("CTDB 修复未应用")),
            "必须写未应用 warning（不静默）：{:?}",
            report.warnings
        );
        // 普通产物仍在，且没有额外的 patched WAV 混入产物清单。
        assert!(report
            .outputs
            .iter()
            .any(|output| output.kind == OutputKind::Image));
        assert!(report
            .outputs
            .iter()
            .all(|output| output.kind != OutputKind::Log && output.kind != OutputKind::Json));
    }

    /// R104：启用 repair 但 CTDB 已 verified（无需修复）→ 也要显示「未应用修复」状态。
    #[test]
    fn repair_enabled_without_mismatch_is_reported_not_applied() {
        let temp = TempDir::new("repair-not-needed");
        let harness = Harness::new(test_toc(false), false);
        // 默认 FakeOnline.verify_ctdb = verified → repair 不触发。
        let mut request = default_request(temp.path());
        request.ctdb_repair = Some(CtdbRepairRequest {
            enabled: true,
            confirmed: true,
            allow_low_confidence: false,
        });
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("repair 未触发不应阻断抓轨");
        assert!(!report.repair_applied);
        assert_eq!(report.encoding_source, CD_ENCODING_SOURCE_ORIGINAL);
        let repair = report.ctdb_repair.as_ref().expect("启用 repair 必须有报告");
        assert_eq!(repair.status, "notApplicable");
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("CTDB repair") && log_text.contains("not_applied"),
            "无需修复也要显示未应用状态：{log_text}"
        );
        assert!(
            log_text.contains("verify=not_run"),
            "未触发时 verify=not_run：{log_text}"
        );
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(log_json.contains("\"outcome\": \"not_applied\""));
    }

    // ─── R107：歌词写入（Mock/fake 全离线；不联网、不运行真实 flac）────────────

    fn lyrics_selection(number: u8, plain: &str, synced: &str) -> RipTrackLyrics {
        RipTrackLyrics {
            number,
            source: lrclib::LYRICS_SOURCE_LRCLIB.to_string(),
            lrclib_id: Some(12_345 + u64::from(number)),
            plain_lyrics: Some(plain.to_string()),
            synced_lyrics: Some(synced.to_string()),
            import_path: None,
        }
    }

    fn lyrics_options(tracks: Vec<RipTrackLyrics>) -> RipLyricsOptions {
        RipLyricsOptions {
            enabled: true,
            mode: LyricsMode::Both,
            embed_plain: true,
            write_lrc: true,
            embed_unsynced_compat: true,
            embed_synced_tag: true,
            tracks,
        }
    }

    fn tag_value(tags: &[encoder::Tag], name: &str) -> Option<String> {
        tags.iter()
            .find(|tag| tag.name == name)
            .map(|tag| tag.value.clone())
    }

    #[test]
    fn lyrics_split_tracks_write_tags_and_lrc_sidecars_without_logging_body() {
        let temp = TempDir::new("lyrics-split");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.whole_image = false;
        request.split_tracks = true;
        request.lyrics = lyrics_options(vec![
            lyrics_selection(
                1,
                "秘密歌词第一行\n秘密歌词第二行",
                "[00:01.00]秘密歌词第一行",
            ),
            lyrics_selection(2, "第二轨歌词", "[00:01.00]第二轨歌词"),
            lyrics_selection(3, "第三轨歌词", "[00:01.00]第三轨歌词"),
        ]);
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("歌词写入不得阻断正常抓轨");

        // ① `.lrc` sidecar 作为产物落盘（kind=Lyrics，带轨号与 SHA-256）。
        let sidecars: Vec<&OutputFile> = report
            .outputs
            .iter()
            .filter(|output| output.kind == OutputKind::Lyrics)
            .collect();
        assert_eq!(sidecars.len(), 3, "{:?}", report.outputs);
        assert!(
            sidecars
                .iter()
                .all(|output| output.path.extension().is_some_and(|ext| ext == "lrc"))
        );
        assert!(
            sidecars
                .iter()
                .all(|output| output.track_number.is_some() && output.sha256.is_some())
        );
        let first_sidecar = std::fs::read_to_string(&sidecars[0].path).unwrap();
        assert!(
            first_sidecar.contains("[00:01.00]秘密歌词第一行"),
            "{first_sidecar}"
        );

        // ② 分轨 FLAC 标签：LYRICS / UNSYNCEDLYRICS / SYNCEDLYRICS 都写入。
        let encoded_tags = harness.encoded_tags();
        let first = encoded_tags
            .iter()
            .find(|(label, _)| label == "track:01.flac")
            .map(|(_, tags)| tags)
            .expect("应记录轨道 1 标签");
        assert_eq!(
            tag_value(first, encoder::LYRICS_TAG).as_deref(),
            Some("秘密歌词第一行\n秘密歌词第二行")
        );
        assert_eq!(
            tag_value(first, encoder::UNSYNCED_LYRICS_TAG).as_deref(),
            Some("秘密歌词第一行\n秘密歌词第二行")
        );
        assert!(
            tag_value(first, encoder::SYNCED_LYRICS_TAG)
                .unwrap()
                .contains("[00:01.00]")
        );
        // 未选择歌词时不伪造标签（本测试所有轨都选了；HTOA 不存在）。
        assert!(
            encoded_tags
                .iter()
                .filter(|(label, _)| label.starts_with("track:"))
                .all(|(_, tags)| tag_value(tags, encoder::LYRICS_TAG).is_some())
        );

        // ③ EAC log / JSON 记录来源/状态，但**不写歌词正文**。
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(log_text.contains("Lyrics"), "{log_text}");
        assert!(log_text.contains("enabled (mode both"), "{log_text}");
        assert!(log_text.contains("source lrclib"), "{log_text}");
        assert!(log_text.contains("applied"), "{log_text}");
        assert!(log_text.contains("LYRICS tag"), "{log_text}");
        assert!(!log_text.contains("秘密歌词第一行"), "log 不得包含歌词正文");
        assert!(
            !log_json.contains("秘密歌词"),
            "JSON sidecar 不得包含歌词正文"
        );
        assert!(log_json.contains("\"lyrics\""), "{log_json}");
        assert!(log_json.contains("\"lrclib_id\""), "{log_json}");
        assert!(log_json.contains("\"lrc_file\""), "{log_json}");
        assert!(log_json.contains("wholeImageDefaultNoPerTrackLyrics"));
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.starts_with("Lyrics:")),
            "结果摘要必须包含歌词状态：{:?}",
            report.log_summary
        );
    }

    #[test]
    fn lyrics_whole_image_only_default_is_not_applied_and_never_embeds_per_track() {
        let temp = TempDir::new("lyrics-whole");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.whole_image = true;
        request.split_tracks = false;
        request.lyrics = lyrics_options(vec![lyrics_selection(
            1,
            "整轨不应写逐轨",
            "[00:01.00]整轨不应写逐轨",
        )]);
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("整轨模式下选择歌词也不得阻断抓轨");

        // 整轨 FLAC 不携带逐轨歌词；不输出 .lrc。
        let encoded_tags = harness.encoded_tags();
        let whole = encoded_tags
            .iter()
            .find(|(label, _)| label == "whole")
            .map(|(_, tags)| tags)
            .expect("应记录整轨标签");
        assert!(tag_value(whole, encoder::LYRICS_TAG).is_none());
        assert!(
            !report
                .outputs
                .iter()
                .any(|output| output.kind == OutputKind::Lyrics)
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("整轨 FLAC 默认不写逐轨歌词")),
            "整轨策略必须明确 warning：{:?}",
            report.warnings
        );
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(
            log_text.contains("notApplied"),
            "log 必须记录 notApplied：{log_text}"
        );
        assert!(log_text.contains("wholeImageDefaultNoPerTrackLyrics"));
        assert!(!log_text.contains("整轨不应写逐轨"));
    }

    #[test]
    fn lyrics_disabled_ignores_selection_with_warning() {
        let temp = TempDir::new("lyrics-disabled");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.split_tracks = true;
        request.lyrics = RipLyricsOptions {
            tracks: vec![lyrics_selection(1, "不应写入", "[00:01.00]不应写入")],
            ..RipLyricsOptions::default()
        };
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("歌词关闭不得影响抓轨");
        assert!(
            !report
                .outputs
                .iter()
                .any(|output| output.kind == OutputKind::Lyrics)
        );
        assert!(
            harness
                .encoded_tags()
                .iter()
                .all(|(_, tags)| tag_value(tags, encoder::LYRICS_TAG).is_none())
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("歌词功能未启用")),
            "{:?}",
            report.warnings
        );
        let log_json = std::fs::read_to_string(report.log_json_path.as_ref().unwrap()).unwrap();
        assert!(!log_json.contains("\"lyrics\""));
    }

    #[test]
    fn lyrics_manual_import_reads_file_at_rip_time_and_failures_only_warn() {
        let temp = TempDir::new("lyrics-import");
        let harness = Harness::new(test_toc(false), false);
        let lrc_path = temp.path().join("manual.lrc");
        std::fs::write(&lrc_path, "[00:02.00]手动导入歌词\n[00:04.00]第二行\n").unwrap();
        let missing = temp.path().join("missing.lrc");
        let mut request = default_request(temp.path());
        request.whole_image = false;
        request.split_tracks = true;
        request.lyrics = lyrics_options(vec![
            RipTrackLyrics {
                number: 1,
                source: lrclib::LYRICS_SOURCE_MANUAL.to_string(),
                lrclib_id: None,
                plain_lyrics: None,
                synced_lyrics: None,
                import_path: Some(lrc_path.clone()),
            },
            RipTrackLyrics {
                number: 2,
                source: lrclib::LYRICS_SOURCE_MANUAL.to_string(),
                lrclib_id: None,
                plain_lyrics: None,
                synced_lyrics: None,
                import_path: Some(missing),
            },
        ]);
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("歌词导入失败不得阻断抓轨");

        let encoded_tags = harness.encoded_tags();
        let first = encoded_tags
            .iter()
            .find(|(label, _)| label == "track:01.flac")
            .map(|(_, tags)| tags)
            .expect("应记录轨道 1 标签");
        assert_eq!(
            tag_value(first, encoder::LYRICS_TAG).as_deref(),
            Some("手动导入歌词\n第二行")
        );
        // 手动导入没有专辑级标签，仍然写 sidecar。
        let lrc_outputs: Vec<&OutputFile> = report
            .outputs
            .iter()
            .filter(|output| output.kind == OutputKind::Lyrics)
            .collect();
        assert_eq!(lrc_outputs.len(), 1, "{:?}", report.outputs);
        assert_eq!(
            lrc_outputs[0].track_number,
            Some(1),
            "只有轨道 1 有可用歌词"
        );
        // 轨道 2 导入失败：warning + log invalid；轨道 3 未选择 → skipped。
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("歌词导入失败")),
            "{:?}",
            report.warnings
        );
        let log_text = std::fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
        assert!(log_text.contains("invalid"), "{log_text}");
        assert!(log_text.contains("skipped"), "{log_text}");
        assert!(!log_text.contains("手动导入歌词"), "log 不得包含歌词正文");
        // 音频产物完整（3 轨 FLAC + CUE）——歌词失败未丢产物。
        assert_eq!(
            report
                .outputs
                .iter()
                .filter(|output| output.kind == OutputKind::Track)
                .count(),
            3
        );
    }

    #[test]
    fn lyrics_sidecar_write_failure_is_an_error_value_for_warning_conversion() {
        // 同步歌词 sidecar 写入目标非法（父路径是文件）→ 返回 Err（调用方只 warning）。
        let temp = TempDir::new("lyrics-write-fail");
        let blocker = temp.path().join("blocker");
        std::fs::write(&blocker, b"file-not-dir").unwrap();
        let error = write_lyrics_sidecar(&blocker, "01.lrc", "[00:01.00]x").unwrap_err();
        assert!(!error.to_string().is_empty());
        // 名称派生：.flac → .lrc；无扩展名追加 .lrc。
        assert_eq!(
            lyrics_sidecar_file_name("01 - 曲名.flac").as_deref(),
            Some("01 - 曲名.lrc")
        );
        assert_eq!(
            lyrics_sidecar_file_name("track").as_deref(),
            Some("track.lrc")
        );
    }

    #[test]
    fn lyrics_tags_respect_mode_and_switches() {
        let selection = lyrics_selection(1, "plain body", "[00:01.00]synced body");
        let mut resolved = ResolvedLyrics {
            options: lyrics_options(vec![selection.clone()]),
            tracks: vec![ResolvedTrackLyrics {
                number: 1,
                source: Some("lrclib".to_string()),
                lrclib_id: Some(1),
                plain: Some("plain body".to_string()),
                synced: Some("[00:01.00]synced body".to_string()),
                status: CD_LYRICS_STATUS_APPLIED.to_string(),
                message: None,
                lrc_file: None,
            }],
        };
        // Both + 全部开关：3 个标签。
        let tags = resolved.tracks[0].tags(&resolved.options);
        assert_eq!(tags.len(), 3);
        // 只写 synced：只有 SYNCEDLYRICS（默认 embed_synced_tag=false 时为空）。
        resolved.options.mode = LyricsMode::Synced;
        resolved.options.embed_synced_tag = false;
        assert!(resolved.tracks[0].tags(&resolved.options).is_empty());
        resolved.options.embed_synced_tag = true;
        let tags = resolved.tracks[0].tags(&resolved.options);
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, encoder::SYNCED_LYRICS_TAG);
        // 手动导入的 LRC 只有 synced 时，plain 标签不伪造。
        resolved.tracks[0].plain = None;
        resolved.options.mode = LyricsMode::Plain;
        resolved.options.embed_synced_tag = true;
        assert!(resolved.tracks[0].tags(&resolved.options).is_empty());
    }

    /* ------------------- R226：默认关闭 -O（overread）------------------- */

    #[test]
    fn read_settings_defaults_to_no_overread_with_explicit_disclosure() {
        // R226：读盘默认不传 -O；offset 非 0 时必须能生成「末轨末尾补静音」的如实
        // warning，并给出显式开启方式。多遍重复读（-Z）保持用户设置，不被降级。
        let settings = read_settings(667, true, 3, 10, 2);
        assert!(
            !settings.overread_leadin_leadout,
            "R226：默认必须关闭 -O（overread）"
        );
        assert!(settings.fill_missing_with_silence, "缺失样本仍按 EAC 默认补静音");
        assert_eq!(settings.repeat_rips, 2, "不得静默降级 -Z 多遍重复读");
        assert_eq!(
            settings.read_stall.max_recovery_attempts, 1,
            "R134 停滞恢复兜底必须保留"
        );

        let warning = cd_overread_disabled_warning(667);
        assert!(warning.contains("[CD_OVERREAD_DISABLED]"), "{warning}");
        assert!(warning.contains("静音"), "{warning}");
        assert!(warning.contains("667"), "{warning}");
        assert!(warning.contains("AR v1/v2"), "{warning}");
        assert!(
            warning.contains("BLUSHIFT_CD_OVERREAD"),
            "必须告诉用户如何显式开启 overread：{warning}"
        );
    }

    #[test]
    fn overread_default_off_is_disclosed_in_warnings_summary_and_log() {
        // R226：默认关 -O 不是静默变化——结果 warnings/摘要/EAC log 的 Overread 字段
        // 都必须如实体现「关闭 + 末轨末尾可能补静音」。
        let temp = TempDir::new("overread-off-disclosed");
        let harness = Harness::new(test_toc(false), false);
        let table = synthetic_offset_table(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        let (result, _events) = run(&harness, &default_request(temp.path()), Some(&table));
        let report = result.expect("正常路径应成功");
        assert_eq!(report.read_offset, 667);
        assert!(
            report.warnings.iter().any(|warning| warning
                .contains("[CD_OVERREAD_DISABLED]")
                && warning.contains("静音")
                && warning.contains("BLUSHIFT_CD_OVERREAD")),
            "默认关 -O 必须写如实 warning：{:?}",
            report.warnings
        );
        assert!(
            report
                .log_summary
                .iter()
                .any(|line| line.contains("overread: 关闭")),
            "结果摘要必须写明 overread 实际生效状态：{:?}",
            report.log_summary
        );
        let log_text = std::fs::read_to_string(report.log_text_path.expect("成功应有 log"))
            .expect("读取 EAC log");
        let overread_line = log_text
            .lines()
            .find(|line| line.contains("Overread into Lead-In/Out"))
            .expect("log 必须记录 Overread 字段");
        assert!(
            overread_line.contains("No"),
            "默认关 -O 时 log 必须如实写 No：{overread_line}"
        );
    }

    #[test]
    fn log_read_mode_reflects_paranoia_zero_without_false_secure_or_feature_claims() {
        // 上游 cyanrip `-P 0` = PARANOIA_MODE_DISABLE：log 不得写 Secure，也不得把
        // C2/accurate stream/cache defeat（当前后端未使用/未验证）写成 Yes。
        let temp = TempDir::new("read-mode-paranoia-zero");
        let harness = Harness::new(test_toc(false), false);
        let mut request = default_request(temp.path());
        request.paranoia_level = 0;
        let (result, _events) = run(&harness, &request, None);
        let report = result.expect("P0（关闭 paranoid）抓轨本身应成功（fake backend）");
        let log = parse_json_log(&report);
        assert_eq!(log.read_mode.paranoia_level, 0);
        assert!(
            log.read_mode.mode.contains("Paranoia disabled"),
            "P0 必须如实写关闭：{}",
            log.read_mode.mode
        );
        assert!(
            !log.read_mode.mode.contains("Secure"),
            "P0 不能写 Secure：{}",
            log.read_mode.mode
        );
        assert!(!log.read_mode.c2_pointers);
        assert!(!log.read_mode.accurate_stream);
        assert!(!log.read_mode.cache_defeat);

        let text = std::fs::read_to_string(
            report
                .log_text_path
                .as_ref()
                .expect("成功抓轨必须生成 EAC log"),
        )
        .expect("读取 EAC log");
        let read_line = text
            .lines()
            .find(|line| line.starts_with("Read mode"))
            .expect("log 必须有 Read mode 行");
        assert!(read_line.contains("Paranoia disabled"), "{read_line}");
        assert!(!read_line.contains("Secure"), "{read_line}");
        let accurate_line = text
            .lines()
            .find(|line| line.starts_with("Accurate stream"))
            .expect("log 必须有 Accurate stream 行");
        assert!(accurate_line.contains("Unverified"), "{accurate_line}");
        assert!(!accurate_line.contains("Yes"), "{accurate_line}");
        let cache_line = text
            .lines()
            .find(|line| line.starts_with("Defeat audio cache"))
            .expect("log 必须有 Defeat audio cache 行");
        assert!(
            cache_line.contains("EAC-style cache defeat not used"),
            "P0 的 cache defeat 必须写未使用 EAC 式缓存失效：{cache_line}"
        );
    }
}
