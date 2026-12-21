//! Unified Headless V2：Headless 触发决策 + 多光驱运行时。
//!
//! 分层：
//! - **纯函数**：[`decide_insert`] / [`decide_cd_insert`]（是否触发/延迟）、
//!   [`decide_eject`]（终态后是否弹仓）、[`classify_job_outcome`] /
//!   [`classify_cd_outcome`]（既有 status → 成功/失败/取消）、
//!   [`select_all_eligible_titles`] / [`select_main_feature_title`]（MKV 决策）、
//!   [`required_free_bytes`] / [`disk_space_ok`]（磁盘预检）、
//!   [`build_webhook_payload`]（Webhook JSON）。全部可在无设备、无 GUI 环境的单测里覆盖。
//! - **运行时**：watcher 回调 → 读设置 → 决策 → 每盘延迟线程 → 活动槽位/FIFO 队列 →
//!   复用 `commands` 的 `makemkv_*_start_blocking` / `cd_rip_start_blocking` 启动任务 →
//!   轮询既有 status 到终态 → staging 原子转正/隔离 → 按策略弹仓/发 Webhook。
//!
//! 安全边界：
//! - 真实启动前检查设备租约、同盘活动/等待/排队、磁盘空间；真正启动时后端
//!   `try_begin` 还会再做一次租约/槽位校验（双保险）；
//! - 产物先写 `<outputDir>/_incoming/`，成功后 `fs::rename` 到最终目录；失败/取消移到
//!   `<outputDir>/_failed/`（空 staging 删除），媒体服务器不会扫描到半成品；
//! - 不复制/不修改抓取逻辑；不自动覆盖已有文件（沿用后端/唯一后缀行为）；
//! - 应用退出闸门置位后不再启动/不再弹仓；所有错误只记录，不 panic。

use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cd::probe_win32::{read_standard_toc_with_fallback, standard_toc_to_toc};
use crate::child_registry::{self, ChildKind};
use crate::commands::{
    BdRipRequestDto, CdMetadataSourceLogDto, CdOutputFileDto, CdRipMetadataDto, CdRipRequestDto,
    CdRipTrackMetadataDto, MakemkvBackupRequestDto, format_drive_display, format_drive_id,
};
use crate::disc::classify::{Ps3Marker, classify_with_ps3_marker};
use crate::disc::drives::enumerate_drives;
use crate::disc::fs_backend::{RealFsBackend, mounted_ps3_marker};
use crate::disc::watcher::{DiscChangeEvent, DiscChangeKind};
use crate::disc::{DiscInfo, DiscKind};
use crate::drive_lease::{DriveLeaseError, DriveLeaseManager, LeaseKind, LeasePolicy};
use crate::logging;
use crate::runtime::EngineRuntime;

use super::config::{self, CdAudioMode, CdVerifyPreset, HeadlessSettings};
use super::eject;
use super::mkv;
use super::policy::{DriveBinding, DrivePolicy, PolicyActions};
use super::review::{ReviewReason, WaitingReview, stale_review};
use super::{BeginOutcome, HeadlessDaemonState, HeadlessRunResultDto, RunKind, RunOrigin, now_iso};
use crate::deps::env::ProbeEnv;

/// 等待延迟的检查粒度（取消/退出能在一个短窗口内生效）。
const DELAY_POLL: Duration = Duration::from_millis(100);
/// 状态命令里连续多少次「既不在运行也没有匹配终态」才判定无法确认终态。
const MISSING_POLL_LIMIT: u8 = 3;
/// CD 自动抓轨的 FLAC 压缩级别（与 CD 抓轨页默认 5 一致）。
const CD_DEFAULT_FLAC_LEVEL: u8 = 5;
/// CD 自动抓轨的分轨并发数（与 CD 抓轨页默认 2 一致；流水线仍会钳制 2..=4）。
const CD_DEFAULT_PARALLEL_JOBS: usize = 2;
/// CD 自动抓轨固定保留 HTOA 单独输出（与 CD 抓轨页默认一致）。
const CD_KEEP_HTOA: bool = true;
/// 备份/MKV staging 根目录名（媒体服务器忽略该前缀目录）。
const INCOMING_DIR_NAME: &str = blushift_core::headless::staging::INCOMING_DIR_NAME;
/// 失败/取消产物隔离目录名。
const FAILED_DIR_NAME: &str = blushift_core::headless::staging::FAILED_DIR_NAME;
/// 视频产物名基名里的卷标最大字符数（与 `blushift_core::headless::staging` 的 48 保持一致）。
const BACKUP_LABEL_MAX_CHARS: usize = 48;
/// 同名冲突时最多尝试的 `_2`…`_100` 后缀数。
const BACKUP_NAME_MAX_ATTEMPTS: u32 = 100;
/// 时间戳无法解析时的稳定子目录后缀（不猜时间，便于排查）。
const BACKUP_UNKNOWN_TIME: &str = "unknown-time";
/// CD 专辑名最大字符数（Windows 单段名上限 255；给日期/冲突后缀留余量）。
const CD_ALBUM_MAX_CHARS: usize = 120;
/// CD 日期无法解析时的稳定子目录名。
const CD_UNKNOWN_DATE: &str = "unknown-date";
/// 磁盘阈值换算：显式 `minFreeSpaceGb` 沿用产品文案的 1 GB = 1_000_000_000 B；
/// 自动阈值改用 core 的二进制 GiB（与 Linux headless daemon 完全一致）。
const GB_BYTES: u64 = 1_000_000_000;
/// Webhook 连接/整请求超时。
const WEBHOOK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WEBHOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 单轮共用一个投递等待上限，覆盖单次请求超时及线程启动开销。
pub(crate) const ONCE_WEBHOOK_WAIT: Duration =
    Duration::from_secs(WEBHOOK_REQUEST_TIMEOUT.as_secs() + 1);
/// CD 自动元数据查询总预算（非阻塞、失败降级）。
const CD_METADATA_TIMEOUT: Duration = Duration::from_secs(6);
const PS3_SKIP_CODE: &str = "HEADLESS_PS3_GAME_DISC";
const OBSERVE_CODE: &str = "HEADLESS_DRIVE_OBSERVE";
const REVIEW_CODE: &str = "HEADLESS_REVIEW_REQUIRED";

fn observe_reason(drive: char) -> String {
    format!(
        "光驱 {} 设为仅观察，跳过自动抓取",
        format_drive_display(drive)
    )
}

fn ps3_skip_reason(drive: char, marker: Ps3Marker) -> String {
    format!(
        "光驱 {} 检测到 {}，识别为 PS3 游戏盘，跳过 Headless 抓取",
        format_drive_display(drive),
        marker.name()
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 纯决策（单测覆盖；不访问设备/不调用命令）
// ─────────────────────────────────────────────────────────────────────────────

/// 插盘触发决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InsertTrigger {
    /// 满足条件：延迟后启动。
    Proceed {
        /// 插盘后延迟。
        delay: Duration,
    },
    /// 跳过（稳定原因码 + 中文说明；写事件/日志）。
    Skip {
        /// 稳定原因码（`HEADLESS_*`）。
        code: &'static str,
        /// 中文说明。
        reason: String,
    },
}

impl InsertTrigger {
    /// 是否满足触发条件（测试/日志便捷）。
    #[cfg(test)]
    pub(crate) fn is_proceed(&self) -> bool {
        matches!(self, Self::Proceed { .. })
    }
}

/// 终态分类（既有 status DTO 的 `ok` / `result.status` / `error.code` → 三态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunOutcome {
    /// 全部成功。
    Success,
    /// 失败（含部分完成）。
    Failed,
    /// 取消（用户取消 / 弹盘中止 / 应用退出）。
    Cancelled,
    /// 启动前安全跳过（如 --once 需要人工选片）。
    Skipped,
}

impl RunOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
        }
    }

    pub(crate) fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }
}

/// 视频盘插盘触发决策（纯函数：只依赖设置/事件字段/忙提示，不访问设备）。
///
/// 判定顺序（文档化，测试按此覆盖）：
/// 1. 事件不是 `Inserted` → `HEADLESS_NOT_INSERTED`；
/// 2. 未启用 → `HEADLESS_DISABLED`；
/// 3. `videoEnabled=false` → `HEADLESS_AUTO_OFF`；
/// 4. 类型未识别/`Unknown` → `HEADLESS_UNKNOWN_KIND`；
/// 5. 非视频盘（Audio CD/数据盘/空白介质）→ `HEADLESS_NON_VIDEO`；
/// 6. 不在 `allowedDiscKinds` → `HEADLESS_KIND_NOT_ALLOWED`；
/// 7. 同盘已有活动/等待/排队或设备租约 → `HEADLESS_BUSY`；
/// 8. 输出目录为空 → `HEADLESS_OUTPUT_MISSING`；
/// 9. 其余 → `Proceed`（延迟取自 `startDelaySeconds`）。
pub(crate) fn decide_insert(
    settings: &HeadlessSettings,
    event_kind: DiscChangeKind,
    disc_kind: Option<DiscKind>,
    drive: char,
    busy_reason: Option<&str>,
) -> InsertTrigger {
    if event_kind != DiscChangeKind::Inserted {
        return InsertTrigger::Skip {
            code: "HEADLESS_NOT_INSERTED",
            reason: format!(
                "介质事件为 {}（只有 insert 才触发自动抓取；updated 不重复触发）",
                event_kind.as_str()
            ),
        };
    }
    if !settings.enabled {
        return InsertTrigger::Skip {
            code: "HEADLESS_DISABLED",
            reason: "Headless 自动抓取未启用".to_string(),
        };
    }
    if !settings.video_enabled {
        return InsertTrigger::Skip {
            code: "HEADLESS_AUTO_OFF",
            reason: "videoEnabled=false：插入视频盘时不自动抓取".to_string(),
        };
    }
    let Some(disc_kind) = disc_kind else {
        return InsertTrigger::Skip {
            code: "HEADLESS_UNKNOWN_KIND",
            reason: format!("光驱 {drive}: 盘类型未识别，不自动处理（避免对未知介质误操作）"),
        };
    };
    if disc_kind == DiscKind::Unknown {
        return InsertTrigger::Skip {
            code: "HEADLESS_UNKNOWN_KIND",
            reason: format!("光驱 {drive}: 盘类型未知，不自动处理（避免对未知介质误操作）"),
        };
    }
    if !disc_kind.is_video_disc() {
        return InsertTrigger::Skip {
            code: "HEADLESS_NON_VIDEO",
            reason: format!(
                "光驱 {drive}: 识别为{}，视频自动抓取不处理 CD/数据盘（CD 自动抓轨由 cdEnabled 单独控制）",
                disc_kind.label_zh()
            ),
        };
    }
    if !config::disc_kind_allowed(settings, disc_kind) {
        return InsertTrigger::Skip {
            code: "HEADLESS_KIND_NOT_ALLOWED",
            reason: format!(
                "光驱 {drive}: {} 不在允许的盘类型里（allowedDiscKinds={:?}）",
                disc_kind.label_zh(),
                settings.allowed_disc_kinds
            ),
        };
    }
    if let Some(reason) = busy_reason {
        return InsertTrigger::Skip {
            code: "HEADLESS_BUSY",
            reason: format!("光驱 {drive}: 已有活动任务或设备租约，跳过本次自动开始（{reason}）"),
        };
    }
    if settings.output_path().is_none() {
        return InsertTrigger::Skip {
            code: "HEADLESS_OUTPUT_MISSING",
            reason: "真实模式需要先设置输出目录（高级页 → Headless 自动抓取 → 选择目录 → 保存）"
                .to_string(),
        };
    }
    InsertTrigger::Proceed {
        delay: Duration::from_secs(u64::from(settings.start_delay_seconds)),
    }
}

/// 终态后是否弹仓（纯函数）。
///
/// - 成功：视频看 `ejectOnComplete`，CD 看 `cdEjectOnComplete`；
/// - 失败/取消：看 `ejectOnFailure`（默认 false）。
pub(crate) fn decide_eject(
    settings: &HeadlessSettings,
    run: RunKind,
    outcome: RunOutcome,
    cd_eject_on_complete: bool,
) -> bool {
    match outcome {
        RunOutcome::Success => match run {
            RunKind::Cd => cd_eject_on_complete,
            RunKind::Backup | RunKind::Mkv => settings.eject_on_complete,
        },
        RunOutcome::Failed | RunOutcome::Cancelled => settings.eject_on_failure,
        RunOutcome::Skipped => false,
    }
}

/// 既有 status DTO 映射为终态分类（纯函数）。
pub(crate) fn classify_job_outcome(ok: bool, status: &str, error_code: Option<&str>) -> RunOutcome {
    if ok {
        return RunOutcome::Success;
    }
    if status.trim().eq_ignore_ascii_case("cancelled")
        || error_code == Some("MAKEMKV_CANCELLED")
        || status.trim().eq_ignore_ascii_case("canceled")
    {
        return RunOutcome::Cancelled;
    }
    RunOutcome::Failed
}

/// CD 自动抓轨的运行参数快照（触发时从设置读取，等待期间不重读）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CdRunOptions {
    /// 音质档位（映射到既有 `CdRipRequestDto` 校验字段）。
    pub audio_mode: CdAudioMode,
    /// 输出整轨 FLAC + 外部 CUE。
    pub whole_image: bool,
    /// 另导出分轨 FLAC。
    pub split_tracks: bool,
    /// CD 成功后是否弹仓（触发时冻结；失败按 `ejectOnFailure`）。
    pub eject_on_complete: bool,
}

/// Audio CD 插盘触发决策（纯函数；不访问设备）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CdInsertTrigger {
    /// 满足条件：延迟后启动。
    Proceed {
        /// 插盘后延迟。
        delay: Duration,
        /// CD 运行参数。
        options: CdRunOptions,
    },
    /// 跳过（稳定原因码 + 中文说明）。
    Skip {
        /// 稳定原因码。
        code: &'static str,
        /// 中文说明。
        reason: String,
    },
}

impl CdInsertTrigger {
    /// 是否满足触发条件（测试便捷）。
    #[cfg(test)]
    pub(crate) fn is_proceed(&self) -> bool {
        matches!(self, Self::Proceed { .. })
    }
}

/// Audio CD 插盘触发决策（纯函数：只依赖设置/事件字段/忙提示，不访问设备）。
///
/// 判定顺序（文档化，测试按此覆盖）：
/// 1. 事件不是 `Inserted` → `HEADLESS_CD_NOT_INSERTED`；
/// 2. 总开关未启用 → `HEADLESS_DISABLED`；
/// 3. `cdEnabled=false` → `HEADLESS_CD_AUTO_OFF`；
/// 4. 类型未识别/`Unknown` → `HEADLESS_CD_UNKNOWN_KIND`；
/// 5. 不是 Audio CD → `HEADLESS_CD_NOT_AUDIO`；
/// 6. 同盘忙/设备租约 → `HEADLESS_BUSY`；
/// 7. 输出目录为空 → `HEADLESS_OUTPUT_MISSING`；
/// 8. 整轨/分轨都没开 → `HEADLESS_CD_NO_OUTPUT_MODE`；
/// 9. 其余 → `Proceed`。
pub(crate) fn decide_cd_insert(
    settings: &HeadlessSettings,
    event_kind: DiscChangeKind,
    disc_kind: Option<DiscKind>,
    drive: char,
    busy_reason: Option<&str>,
) -> CdInsertTrigger {
    if event_kind != DiscChangeKind::Inserted {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_CD_NOT_INSERTED",
            reason: format!(
                "介质事件为 {}（只有 insert 才触发 CD 自动抓轨；updated 不重复触发）",
                event_kind.as_str()
            ),
        };
    }
    if !settings.enabled {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_DISABLED",
            reason: "Headless 自动抓取未启用".to_string(),
        };
    }
    if !settings.cd_enabled {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_CD_AUTO_OFF",
            reason: "未开启「Audio CD 自动抓轨」（cdEnabled 默认关闭）".to_string(),
        };
    }
    let Some(disc_kind) = disc_kind else {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_CD_UNKNOWN_KIND",
            reason: format!("光驱 {drive}: 盘类型未识别，不自动抓轨（避免对未知介质误操作）"),
        };
    };
    if disc_kind == DiscKind::Unknown {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_CD_UNKNOWN_KIND",
            reason: format!("光驱 {drive}: 盘类型未知，不自动抓轨（避免对未知介质误操作）"),
        };
    }
    if disc_kind != DiscKind::AudioCd {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_CD_NOT_AUDIO",
            reason: format!(
                "光驱 {drive}: 识别为{}，CD 自动抓轨只处理 Audio CD（非音频盘交给视频自动抓取）",
                disc_kind.label_zh()
            ),
        };
    }
    if let Some(reason) = busy_reason {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_BUSY",
            reason: format!(
                "光驱 {drive}: 已有活动任务或设备租约，跳过本次 CD 自动抓轨（{reason}）"
            ),
        };
    }
    if settings.output_path().is_none() {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_OUTPUT_MISSING",
            reason: "真实模式需要先设置输出目录（高级页 → Headless 自动抓取 → 选择目录 → 保存）"
                .to_string(),
        };
    }
    if !settings.cd_whole_image && !settings.cd_split_tracks {
        return CdInsertTrigger::Skip {
            code: "HEADLESS_CD_NO_OUTPUT_MODE",
            reason: "CD 自动抓轨未选择任何输出格式（整轨/分轨至少选一个）".to_string(),
        };
    }
    CdInsertTrigger::Proceed {
        delay: Duration::from_secs(u64::from(settings.start_delay_seconds)),
        options: CdRunOptions {
            audio_mode: settings.cd_audio_mode(),
            whole_image: settings.cd_whole_image,
            split_tracks: settings.cd_split_tracks,
            eject_on_complete: settings.cd_eject_on_complete,
        },
    }
}

/// 插入事件是否需要异步复核 Audio CD（纯函数）。
pub(crate) fn should_recheck_audio_cd_on_insert(
    settings: &HeadlessSettings,
    disc_kind: Option<DiscKind>,
) -> bool {
    settings.enabled
        && settings.cd_enabled
        && matches!(
            disc_kind,
            None | Some(DiscKind::Unknown) | Some(DiscKind::Data)
        )
}

/// 既有 CD status DTO 映射为终态分类（纯函数）。
pub(crate) fn classify_cd_outcome(
    ok: bool,
    error_code: Option<&str>,
    error_kind: Option<&str>,
) -> RunOutcome {
    if ok {
        return RunOutcome::Success;
    }
    if error_code == Some("CD_CANCELLED")
        || error_kind.is_some_and(|kind| kind.trim().eq_ignore_ascii_case("cancelled"))
    {
        return RunOutcome::Cancelled;
    }
    RunOutcome::Failed
}

// ─────────────────────────────────────────────────────────────────────────────
// 启动扫描（processExistingOnLaunch）：纯决策
// ─────────────────────────────────────────────────────────────────────────────

/// 启动扫描发现的一张已放入光盘（识别结果；纯数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartupDisc {
    /// 盘符（大写字母）。
    pub drive: char,
    /// 识别出的盘类型。
    pub kind: DiscKind,
    /// 卷标（无则 `None`）。
    pub label: Option<String>,
    /// 容量（字节；无法读取时为 `None`）。
    pub size_bytes: Option<u64>,
    /// 识别详情（日志用）。
    pub detail: String,
    /// 识别依据（卷信息或 TOC）。
    pub detection: String,
    ps3: Option<Ps3Marker>,
}

impl From<DiscInfo> for StartupDisc {
    fn from(info: DiscInfo) -> Self {
        let label = info.label.trim();
        Self {
            drive: info.drive_letter,
            kind: info.kind,
            label: (!label.is_empty()).then(|| label.to_string()),
            size_bytes: info.size_bytes,
            detail: info.detail,
            detection: info.detection.label_zh().to_string(),
            ps3: None,
        }
    }
}

/// 启动扫描单盘决策（纯函数输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartupDecision {
    /// 条件满足：立即启动（`startDelaySeconds` 已在扫描前等待过，不二次延迟）。
    Proceed {
        /// 任务种类（视频备份 / MKV / CD）。
        run: RunKind,
        /// CD 运行参数（仅 CD 任务；视频任务为 `None`）。
        options: Option<CdRunOptions>,
    },
    /// 本应自动处理但条件不满足（忙/输出目录/盘类型未允许）：写事件/日志。
    Skip {
        /// 稳定原因码。
        code: &'static str,
        /// 中文说明。
        reason: String,
    },
    /// 不是启动扫描的目标（数据盘/空白介质/未知/该类型自动开关关闭）：只写 debug 日志。
    Ignore {
        code: &'static str,
        /// 中文说明。
        reason: String,
    },
}

#[derive(Debug)]
pub(crate) struct ScannedDrive {
    pub disc: StartupDisc,
    pub decision: StartupDecision,
}

#[derive(Debug, Default)]
pub(crate) struct ScanReport {
    pub drives: Vec<ScannedDrive>,
    pub scheduled: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanMode {
    Preview,
    Once,
    Startup(u64),
}

/// 启动扫描闸门（纯函数）：返回 `Some(原因)` = 本次不扫描光驱。
pub(crate) fn startup_scan_disabled_reason(settings: &HeadlessSettings) -> Option<&'static str> {
    if !settings.process_existing_on_launch {
        return Some(
            "未开启「应用启动时处理已放入的光盘」（processExistingOnLaunch=false，默认关闭）",
        );
    }
    if !settings.enabled {
        return Some("Headless 自动抓取未启用（enabled=false）");
    }
    None
}

/// 启动扫描的等待时长（复用 `startDelaySeconds`）。
pub(crate) fn startup_scan_delay(settings: &HeadlessSettings) -> Duration {
    Duration::from_secs(u64::from(settings.start_delay_seconds))
}

#[cfg(test)]
pub(crate) fn decide_startup_disc(
    settings: &HeadlessSettings,
    disc: &StartupDisc,
    busy_reason: Option<&str>,
) -> StartupDecision {
    decide_startup_disc_for_policy(settings, disc, busy_reason, DrivePolicy::Inherit)
}

/// 启动扫描单盘决策（纯函数；与插盘事件复用同一套决策）。
fn decide_startup_disc_for_policy(
    settings: &HeadlessSettings,
    disc: &StartupDisc,
    busy_reason: Option<&str>,
    policy: DrivePolicy,
) -> StartupDecision {
    if policy == DrivePolicy::Observe {
        return StartupDecision::Skip {
            code: OBSERVE_CODE,
            reason: observe_reason(disc.drive),
        };
    }
    if let Some(marker) = disc.ps3 {
        return StartupDecision::Skip {
            code: PS3_SKIP_CODE,
            reason: ps3_skip_reason(disc.drive, marker),
        };
    }
    let (code, reason) = if disc.kind == DiscKind::AudioCd {
        match decide_cd_insert(
            settings,
            DiscChangeKind::Inserted,
            Some(disc.kind),
            disc.drive,
            busy_reason,
        ) {
            CdInsertTrigger::Proceed { options, .. } => {
                return StartupDecision::Proceed {
                    run: RunKind::Cd,
                    options: Some(options),
                };
            }
            CdInsertTrigger::Skip { code, reason } => (code, reason),
        }
    } else {
        match decide_insert(
            settings,
            DiscChangeKind::Inserted,
            Some(disc.kind),
            disc.drive,
            busy_reason,
        ) {
            InsertTrigger::Proceed { .. } => {
                return StartupDecision::Proceed {
                    run: policy.video_run(settings),
                    options: None,
                };
            }
            InsertTrigger::Skip { code, reason } => (code, reason),
        }
    };
    match code {
        "HEADLESS_AUTO_OFF"
        | "HEADLESS_CD_AUTO_OFF"
        | "HEADLESS_UNKNOWN_KIND"
        | "HEADLESS_NON_VIDEO" => StartupDecision::Ignore { code, reason },
        _ => StartupDecision::Skip { code, reason },
    }
}

/// 进程级「启动扫描只执行一次」闸门。
fn claim_startup_scan_once(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::SeqCst)
}

// ─────────────────────────────────────────────────────────────────────────────
// 输出命名 / 原子 staging
// ─────────────────────────────────────────────────────────────────────────────

/// 备份/MKV staging 根：`<outputDir>/_incoming`。
fn incoming_root(output: &Path) -> PathBuf {
    output.join(INCOMING_DIR_NAME)
}

/// 失败产物根：`<outputDir>/_failed`。
fn failed_root(output: &Path) -> PathBuf {
    output.join(FAILED_DIR_NAME)
}

/// 悬空链接也占用名字；检查失败时保留原路径并报告错误。
fn path_occupied(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// 同名冲突时追加 `_2`…`_100`；用尽候选时保留现有产物。
fn unique_path(path: &Path) -> Result<PathBuf, String> {
    let is_occupied = |candidate: &Path| {
        path_occupied(candidate)
            .map_err(|error| format!("无法检查目标路径（{}）：{error}", candidate.display()))
    };
    if !is_occupied(path)? {
        return Ok(path.to_path_buf());
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    for index in 2..=BACKUP_NAME_MAX_ATTEMPTS {
        let candidate = parent.join(format!("{name}_{index}"));
        if !is_occupied(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(format!("没有可用的目标名称（{}）", path.display()))
}

/// 只清理本次通过 create_new 获得的标记；staging 产物由终态收尾处理。
#[derive(Debug)]
struct StagingReservation {
    marker: PathBuf,
    released: AtomicBool,
}

impl StagingReservation {
    fn release(&self) {
        if self.released.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Err(error) = std::fs::remove_file(&self.marker) {
            if error.kind() != ErrorKind::NotFound {
                logging::record_warn(
                    "headless",
                    format!(
                        "无法释放 staging 预占标记（{}）：{error}",
                        self.marker.display()
                    ),
                );
            }
        }
    }
}

impl Drop for StagingReservation {
    fn drop(&mut self) {
        self.release();
    }
}

/// 用同目录的标记原子预占名称。MakeMKV 整盘备份要求实际目标目录尚不存在。
fn reserve_staging_name(
    output: &Path,
    base: &str,
    has_video_destination: bool,
) -> io::Result<(String, StagingReservation)> {
    let incoming = incoming_root(output);
    std::fs::create_dir_all(&incoming)?;
    for attempt in 1..=BACKUP_NAME_MAX_ATTEMPTS {
        let name = if attempt == 1 {
            base.to_string()
        } else {
            format!("{base}_{attempt}")
        };
        let marker = incoming.join(format!(".{name}.reserve"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
        {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
        let reservation = StagingReservation {
            marker,
            released: AtomicBool::new(false),
        };
        if path_occupied(&incoming.join(&name))?
            || (has_video_destination && path_occupied(&output.join(&name))?)
        {
            continue;
        }
        return Ok((name, reservation));
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        format!("没有可用的 staging 名称（{base}）"),
    ))
}

/// 备份目标目录名（纯函数）：`<safeLabel>_<YYYYMMDD-HHmmss>`。
pub(crate) fn backup_destination_name(
    disc_label: Option<&str>,
    disc_kind: DiscKind,
    timestamp_iso: &str,
) -> String {
    let label = sanitize_backup_label(disc_label)
        .unwrap_or_else(|| backup_fallback_label(disc_kind).to_string());
    format!("{label}_{}", backup_timestamp_token(timestamp_iso))
}

/// 卷标签清洗（纯函数）：非法字符 → `_`，去首尾空白/点，限制长度；无可用字符 → `None`。
fn sanitize_backup_label(raw: Option<&str>) -> Option<String> {
    raw.and_then(|raw| sanitize_path_component(raw, BACKUP_LABEL_MAX_CHARS))
}

/// 文件系统安全名（纯函数）：非法字符 → `_`，去首尾空白/点，限制长度。
fn sanitize_path_component(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    let mut out = String::with_capacity(trimmed.len().min(max_chars * 4));
    let mut chars = 0usize;
    for ch in trimmed.chars() {
        if chars >= max_chars {
            break;
        }
        let safe = if ch.is_control()
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            '_'
        } else {
            ch
        };
        out.push(safe);
        chars += 1;
    }
    let cleaned = out.trim().trim_matches(|ch| ch == '.' || ch == ' ').trim();
    if cleaned.is_empty() {
        return None;
    }
    if is_reserved_windows_name(cleaned) {
        return Some(format!("_{cleaned}"));
    }
    Some(cleaned.to_string())
}

/// 是否是 Windows 保留设备名（不区分大小写；取点号前的主名）。
///
/// 与 `blushift_core::headless::staging` 的保留设备名规则（`CON`/`PRN`/`AUX`/`NUL`/
/// `COM1..9`/`LPT1..9`，带扩展名同样命中）保持一致，统一前缀 `_`。core 未导出该
/// 纯函数，因此保留本地实现，避免依赖并行 Wave 可能新增/重命名的符号。
fn is_reserved_windows_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4
        && (base.starts_with("COM") || base.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

/// 卷标缺失时的稳定兜底名（按盘类型，避免把 BD/UHD 备份误标成 DVD）。
fn backup_fallback_label(kind: DiscKind) -> &'static str {
    match kind {
        DiscKind::Dvd => "DVD",
        DiscKind::BluRay => "BD",
        DiscKind::UhdBluRay => "UHD",
        _ => "DISC",
    }
}

/// 从 ISO-8601 时间戳取 `YYYYMMDD-HHmmss`（纯函数；非法时 [`BACKUP_UNKNOWN_TIME`]）。
fn backup_timestamp_token(timestamp_iso: &str) -> String {
    let bytes = timestamp_iso.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> bool {
        range.clone().all(|index| bytes[index].is_ascii_digit())
    };
    let valid = bytes.len() >= 19
        && digits(0..4)
        && bytes[4] == b'-'
        && digits(5..7)
        && bytes[7] == b'-'
        && digits(8..10)
        && matches!(bytes[10], b'T' | b' ')
        && digits(11..13)
        && bytes[13] == b':'
        && digits(14..16)
        && bytes[16] == b':'
        && digits(17..19);
    if !valid {
        return BACKUP_UNKNOWN_TIME.to_string();
    }
    format!(
        "{}{}{}-{}{}{}",
        &timestamp_iso[0..4],
        &timestamp_iso[5..7],
        &timestamp_iso[8..10],
        &timestamp_iso[11..13],
        &timestamp_iso[14..16],
        &timestamp_iso[17..19]
    )
}

/// 从 ISO-8601 时间戳取 `YYYY-MM-DD`（纯函数；格式不符回退 [`CD_UNKNOWN_DATE`]）。
fn cd_session_date(timestamp_iso: &str) -> String {
    let date: String = timestamp_iso.chars().take(10).collect();
    let bytes = date.as_bytes();
    let looks_like_date = bytes.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-';
    if looks_like_date
        && date.chars().enumerate().all(|(index, ch)| {
            if index == 4 || index == 7 {
                ch == '-'
            } else {
                ch.is_ascii_digit()
            }
        })
    {
        date
    } else {
        CD_UNKNOWN_DATE.to_string()
    }
}

/// 从 ISO-8601 时间戳取 `HHMMSS`（CD 默认专辑名；非法时 `000000`）。
fn cd_time_token(timestamp_iso: &str) -> String {
    let bytes = timestamp_iso.as_bytes();
    if bytes.len() >= 19
        && bytes[11..13].iter().all(u8::is_ascii_digit)
        && bytes[14..16].iter().all(u8::is_ascii_digit)
        && bytes[17..19].iter().all(u8::is_ascii_digit)
    {
        format!(
            "{}{}{}",
            &timestamp_iso[11..13],
            &timestamp_iso[14..16],
            &timestamp_iso[17..19]
        )
    } else {
        "000000".to_string()
    }
}

/// 单个目录是否非空（不存在/不可读 → `false`）。
fn dir_has_entries(path: &Path) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

/// 递归复制（跨设备回退用）。
fn copy_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_path(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst).map(|_| ())
    }
}

/// 原子移动：优先 `fs::rename`；跨设备失败时退化为递归复制 + 删除源。
///
/// 返回 `(最终路径, 是否使用了复制回退)`。
fn move_path(src: &Path, dst: &Path) -> Result<(PathBuf, bool), String> {
    if !src.exists() {
        return Err(format!("源路径不存在：{}", src.display()));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目标父目录失败（{}）：{error}", parent.display()))?;
    }
    let destination_occupied = || {
        path_occupied(dst)
            .map_err(|error| format!("无法检查目标路径（{}）：{error}", dst.display()))
    };
    if destination_occupied()? {
        return Err(format!("目标已存在（{}）", dst.display()));
    }
    match std::fs::rename(src, dst) {
        Ok(()) => Ok((dst.to_path_buf(), false)),
        Err(rename_error) => {
            if destination_occupied()? {
                return Err(format!("目标已存在（{}）：{rename_error}", dst.display()));
            }
            copy_path(src, dst)
                .map_err(|error| format!("复制 staging 失败（{}）：{error}", src.display()))?;
            let removed = if src.is_dir() {
                std::fs::remove_dir_all(src)
            } else {
                std::fs::remove_file(src)
            };
            removed
                .map_err(|error| format!("复制完成但删除源失败（{}）：{error}", src.display()))?;
            Ok((dst.to_path_buf(), true))
        }
    }
}

/// 清理空目录（不存在/非空时不做任何事）。
fn remove_dir_if_empty(path: &Path) {
    if let Ok(mut entries) = std::fs::read_dir(path) {
        if entries.next().is_none() {
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// 成功：把 staging 原子转正到最终目录（目标已存在时用 `_2`…`_100` 避让）。
fn move_staging_to_final(staging: &Path, destination: &Path) -> Result<(PathBuf, bool), String> {
    let destination = unique_path(destination)?;
    move_path(staging, &destination)
}

/// 失败/取消：把非空 staging 移到 `<outputDir>/_failed/<name>`；空目录删除。
fn quarantine_staging(output: &Path, staging: &Path) -> Result<Option<PathBuf>, String> {
    let metadata = match std::fs::symlink_metadata(staging) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "无法检查 staging（{}）：{error}",
                staging.display()
            ));
        }
    };
    if !metadata.is_dir() {
        return Err(format!(
            "staging 路径已被其它文件占用（{}）",
            staging.display()
        ));
    }
    let empty = std::fs::read_dir(staging)
        .map_err(|error| format!("无法读取 staging（{}）：{error}", staging.display()))?
        .next()
        .is_none();
    if empty {
        std::fs::remove_dir(staging)
            .map_err(|error| format!("无法清理空 staging（{}）：{error}", staging.display()))?;
        return Ok(None);
    }
    let name = staging
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "failed-job".to_string());
    let target = unique_path(&failed_root(output).join(name))?;
    let (moved, _) = move_path(staging, &target)?;
    Ok(Some(moved))
}

/// 预占本次任务的 staging 名称，整盘备份的目标目录留给 MakeMKV 创建。
fn prepare_staging(plan: &mut RunPlan) -> Result<StagingReservation, String> {
    let video = plan.run != RunKind::Cd;
    let base = if video {
        backup_destination_name(
            plan.disc_label.as_deref(),
            plan.disc_kind,
            &plan.timestamp_iso,
        )
    } else {
        format!("CD_{}", backup_timestamp_token(&plan.timestamp_iso))
    };
    let (name, reservation) =
        reserve_staging_name(&plan.output_root, &base, video).map_err(|error| {
            format!(
                "[HEADLESS_OUTPUT_CREATE_FAILED] 无法预占 staging 名称（{}）：{error}\
                 （请检查路径/磁盘空间/写权限）",
                incoming_root(&plan.output_root).display()
            )
        })?;
    let staging = incoming_root(&plan.output_root).join(&name);
    if plan.run != RunKind::Backup {
        std::fs::create_dir(&staging).map_err(|error| {
            format!(
                "[HEADLESS_OUTPUT_CREATE_FAILED] 无法创建 staging 目录（{}）：{error}",
                staging.display()
            )
        })?;
    }
    plan.destination = video.then(|| plan.output_root.join(name));
    plan.staging = Some(staging);
    Ok(reservation)
}

/// 成功：视频 staging → `<outputDir>/<name>`。
fn finalize_video_staging(plan: &RunPlan) -> Result<PathBuf, String> {
    let staging = plan
        .staging
        .as_ref()
        .ok_or_else(|| "内部错误：缺少视频 staging 路径".to_string())?;
    let destination = plan
        .destination
        .as_ref()
        .ok_or_else(|| "内部错误：缺少视频最终目录规划".to_string())?;
    if !dir_has_entries(staging) {
        return Err(format!(
            "staging 不存在或为空（{}）：产物校验失败，不伪造成功",
            staging.display()
        ));
    }
    let (final_path, fallback) = move_staging_to_final(staging, destination)?;
    if fallback {
        logging::record_warn(
            "headless",
            format!(
                "staging 与最终目录跨设备：已退化为复制+删除（{} → {}）",
                staging.display(),
                final_path.display()
            ),
        );
    }
    Ok(final_path)
}

/// 在 CD staging 里定位流水线产出的专辑目录（或 flat staging 本身）。
fn locate_cd_payload(staging: &Path, reported_output_dir: Option<&str>) -> PathBuf {
    if let Some(reported) = reported_output_dir {
        let reported = PathBuf::from(reported);
        if reported.exists() && reported.is_dir() && reported.starts_with(staging) {
            return reported;
        }
    }
    let Ok(read_dir) = std::fs::read_dir(staging) else {
        return staging.to_path_buf();
    };
    let entries: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
    if entries.len() == 1 && entries[0].is_dir() {
        entries[0].clone()
    } else {
        staging.to_path_buf()
    }
}

/// 成功：CD staging 内专辑目录/平铺产物 → `<outputDir>/CD/<YYYY-MM-DD>/<albumName>`。
fn finalize_cd_staging(
    plan: &RunPlan,
    reported_output_dir: Option<&str>,
    album_title: Option<&str>,
    outputs: &[CdOutputFileDto],
) -> Result<PathBuf, String> {
    let staging = plan
        .staging
        .as_ref()
        .ok_or_else(|| "内部错误：缺少 CD staging 路径".to_string())?;
    if !outputs
        .iter()
        .any(|file| matches!(file.kind.as_str(), "image" | "track"))
    {
        return Err("CD 抓轨结果缺少音频产物".to_string());
    }
    let payload = locate_cd_payload(staging, reported_output_dir);
    let staging_dir = staging
        .canonicalize()
        .map_err(|error| format!("无法定位 CD staging（{}）：{error}", staging.display()))?;
    let payload_dir = payload
        .canonicalize()
        .map_err(|error| format!("无法定位 CD 专辑目录（{}）：{error}", payload.display()))?;
    if !payload_dir.starts_with(&staging_dir)
        || !std::fs::symlink_metadata(&payload).is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(format!(
            "CD 专辑路径不是 staging 内的目录（{}）",
            payload.display()
        ));
    }
    for output in outputs {
        let file = Path::new(&output.path);
        let metadata = std::fs::symlink_metadata(file)
            .map_err(|error| format!("无法检查 CD 产物（{}）：{error}", file.display()))?;
        if !metadata.is_file() || metadata.len() == 0 || output.size_bytes == 0 {
            return Err(format!("CD 产物为空或不是普通文件（{}）", file.display()));
        }
        if !file
            .canonicalize()
            .is_ok_and(|path| path.starts_with(&payload_dir))
        {
            return Err(format!("CD 产物无法定位到专辑目录（{}）", file.display()));
        }
    }
    let album_name = album_title
        .and_then(|title| sanitize_path_component(title, CD_ALBUM_MAX_CHARS))
        .or_else(|| {
            payload
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .and_then(|name| sanitize_path_component(&name, CD_ALBUM_MAX_CHARS))
        })
        .unwrap_or_else(|| format!("CD_{}", cd_time_token(&plan.timestamp_iso)));
    let date = cd_session_date(&plan.timestamp_iso);
    let destination_dir = plan.output_root.join("CD").join(date);
    std::fs::create_dir_all(&destination_dir).map_err(|error| {
        format!(
            "创建 CD 最终目录失败（{}）：{error}",
            destination_dir.display()
        )
    })?;
    let destination = unique_path(&destination_dir.join(album_name))?;
    let (final_path, fallback) = move_path(&payload, &destination)?;
    if fallback {
        logging::record_warn(
            "headless",
            format!(
                "CD staging 与最终目录跨设备：已退化为复制+删除（{} → {}）",
                payload.display(),
                final_path.display()
            ),
        );
    }
    // 专辑目录已移走；staging 包装目录若已空则删除。
    if payload != *staging {
        remove_dir_if_empty(staging);
    }
    Ok(final_path)
}

// ─────────────────────────────────────────────────────────────────────────────
// 磁盘空间预检（Windows GetDiskFreeSpaceExW / Linux statvfs）
// ─────────────────────────────────────────────────────────────────────────────

/// 从 `path` 向上找到最近的已存在祖先目录。
fn closest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if candidate.as_os_str().is_empty() {
            break;
        }
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        current = candidate.parent();
    }
    None
}

/// 文件系统可用空间（字节）。
///
/// - 路径不存在时向上取最近的已存在祖先；
/// - Windows 使用 `GetDiskFreeSpaceExW` 的 `lpFreeBytesAvailableToCaller`；
/// - Linux 使用 `statvfs` 的 `f_bavail * f_frsize`；
/// - 无法读取（权限/不支持的平台）返回 `None`（调用方 fail-open 并记录 warning）。
#[cfg(windows)]
pub(crate) fn available_space_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[allow(non_snake_case)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let ancestor = closest_existing_ancestor(path)?;
    let wide: Vec<u16> = ancestor
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    // SAFETY: wide 是 NUL 结尾的 UTF-16 路径；三个输出指针指向本栈变量。
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available_to_caller,
            &mut total,
            &mut free,
        )
    };
    (ok != 0).then_some(available_to_caller)
}

/// 文件系统可用空间（Linux `statvfs`；见公共函数文档）。
#[cfg(target_os = "linux")]
pub(crate) fn available_space_bytes(path: &Path) -> Option<u64> {
    let ancestor = closest_existing_ancestor(path)?;
    crate::linux_hw::statvfs_capacity(&ancestor).map(|(_total, available)| available)
}

/// 非 Windows / 非 Linux：无法读取文件系统统计（调用方 fail-open）。
#[cfg(all(not(windows), not(target_os = "linux")))]
pub(crate) fn available_space_bytes(_path: &Path) -> Option<u64> {
    None
}

/// 启动真实任务前要求的最小可用字节数（纯函数）。
///
/// - `min_free_space_gb > 0`：显式下限（1 GB = 1_000_000_000 B，用户输入的十进制 GB）；
/// - `0`（自动）：委托 [`blushift_core::headless::staging::auto_min_free_bytes`]
///   （CD 2 GiB / DVD 10 GiB / BD 55 GiB / UHD 100 GiB），与 Linux headless daemon 同源。
pub(crate) fn required_free_bytes(
    disc_kind: DiscKind,
    run: RunKind,
    min_free_space_gb: u32,
) -> u64 {
    if min_free_space_gb > 0 {
        return u64::from(min_free_space_gb) * GB_BYTES;
    }
    let kind = if run == RunKind::Cd || disc_kind == DiscKind::AudioCd {
        blushift_core::headless::staging::DiscKind::Cd
    } else {
        match disc_kind {
            DiscKind::Dvd => blushift_core::headless::staging::DiscKind::Dvd,
            DiscKind::UhdBluRay => blushift_core::headless::staging::DiscKind::Uhd,
            _ => blushift_core::headless::staging::DiscKind::BluRay,
        }
    };
    blushift_core::headless::staging::auto_min_free_bytes(kind)
}

/// 磁盘空间阈值比较（纯函数；`None` = 无法读取 → fail-open 继续）。
pub(crate) fn disk_space_ok(available_bytes: Option<u64>, required_bytes: u64) -> bool {
    match available_bytes {
        Some(available) => available >= required_bytes,
        None => true,
    }
}

/// 人类可读 GB（日志/错误信息）。
fn describe_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / GB_BYTES as f64)
}

// ─────────────────────────────────────────────────────────────────────────────
// ScreenPass / mkvScope 纯函数
// ─────────────────────────────────────────────────────────────────────────────

/// MakeMKV 的 all 不接受排除列表。有明确假标题时，按探测时的编号逐条抓取。
/// 返回计划编号与是否可直接走一次 all。不能以空编号列表代表「没有符合条件的标题」。
pub(super) fn select_all_eligible_titles(
    titles: &[(u32, Option<u32>, bool)],
    minimum: u32,
) -> Result<(Vec<u32>, bool), String> {
    // 显式编号会关闭 MakeMKV 的最短时长过滤，必须先在这里完成同等检查。
    let explicit = titles.iter().any(|(_, _, fake)| *fake);
    let eligible: Vec<_> = titles
        .iter()
        .filter(|(_, duration, fake)| {
            !fake && duration.map_or(!explicit || minimum == 0, |seconds| seconds >= minimum)
        })
        .map(|(id, _, _)| *id)
        .collect();
    if eligible.is_empty() {
        return Err("[HEADLESS_NO_ELIGIBLE_TITLE] 没有符合时长要求且未标记为疑似假轨的视频".into());
    }
    Ok((eligible, !explicit))
}

/// `mkvScope=main` 选择：最长、未被标记为假标题、且时长 ≥ `min_length_seconds` 的标题；
/// 同长度取较小 id（确定性）。
pub(crate) fn select_main_feature_title(
    titles: &[(u32, u64, bool)],
    min_length_seconds: u32,
) -> Option<u32> {
    let minimum = u64::from(min_length_seconds);
    let mut best: Option<(u32, u64)> = None;
    for (id, duration, suspected_fake) in titles {
        if *suspected_fake || *duration == 0 || *duration < minimum {
            continue;
        }
        match best {
            None => best = Some((*id, *duration)),
            Some((best_id, best_duration)) => {
                if *duration > best_duration || (*duration == best_duration && *id < best_id) {
                    best = Some((*id, *duration));
                }
            }
        }
    }
    best.map(|(id, _)| id)
}

// ─────────────────────────────────────────────────────────────────────────────
// Audio CD 自动元数据（最佳努力；失败降级）
// ─────────────────────────────────────────────────────────────────────────────

/// 把「单条自信 MusicBrainz release」映射为既有 `CdRipMetadataDto`。
///
/// 只接受：恰好一个候选，或所有候选都指向同一个 release；且曲目数必须与 TOC 音频轨数
/// 一致。否则返回 `None`（绝不猜测/拼凑元数据）。
fn metadata_from_report(
    report: &crate::cd::online::DiscMetadataReport,
    expected_tracks: usize,
) -> Option<CdRipMetadataDto> {
    let selected = report.selected.as_ref()?;
    if expected_tracks == 0 || selected.tracks.len() != expected_tracks {
        return None;
    }
    let unique: BTreeSet<(&'static str, &str)> = report
        .candidates
        .iter()
        .map(|candidate| (candidate.source.id(), candidate.id.as_str()))
        .collect();
    if unique.len() != 1 {
        return None;
    }
    let candidate = &selected.candidate;
    let source_id = match candidate.source {
        crate::cd::online::MetadataSource::MusicBrainz => "musicBrainz",
        crate::cd::online::MetadataSource::Discogs => "discogs",
        crate::cd::online::MetadataSource::Itunes => "itunes",
        crate::cd::online::MetadataSource::AppleMusic => "appleMusic",
        crate::cd::online::MetadataSource::Spotify => "spotify",
        crate::cd::online::MetadataSource::Netease => "netease",
    };
    let album = Some(candidate.title.clone()).filter(|title| !title.trim().is_empty());
    let tracks = selected
        .tracks
        .iter()
        .map(|track| {
            Some(CdRipTrackMetadataDto {
                number: u8::try_from(track.number).ok()?,
                title: track.title.clone(),
                artist: track.artist.clone(),
                isrc: track.isrc.clone(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(CdRipMetadataDto {
        album,
        album_artist: candidate.artist.clone(),
        date: candidate.date.clone(),
        catalog: candidate
            .barcode
            .as_ref()
            .filter(|barcode| barcode.chars().all(|ch| ch.is_ascii_digit()))
            .cloned(),
        musicbrainz_album_id: (candidate.source == crate::cd::online::MetadataSource::MusicBrainz)
            .then(|| candidate.id.clone()),
        metadata_source: Some(CdMetadataSourceLogDto {
            source: source_id.to_string(),
            id: candidate.id.clone(),
            label: candidate.source.label().to_string(),
            url: candidate.source_url.clone(),
        }),
        tracks,
    })
}

/// 读取 TOC → MusicBrainz DiscID 查询（6s 预算，`fetchCover=false`）。
///
/// **绝不阻断抓轨**：设备租约/读 TOC/联网任何一步失败只记录并返回 `None`。
fn try_cd_metadata(drive: char, cancelled: &dyn Fn() -> bool) -> Option<CdRipMetadataDto> {
    use crate::cd::online::{HttpGate, MetadataLookupOptions, OnlineClient, OnlineConfig};

    static CLIENT: LazyLock<OnlineClient> = LazyLock::new(|| {
        OnlineClient::with_config(OnlineConfig {
            connect_timeout: CD_METADATA_TIMEOUT,
            request_timeout: CD_METADATA_TIMEOUT,
            check_budget: CD_METADATA_TIMEOUT,
            ..OnlineConfig::default()
        })
    });

    let lease =
        match DriveLeaseManager::global().acquire(drive, LeaseKind::Probe, LeasePolicy::reject()) {
            Ok(lease) => lease,
            Err(error) => {
                logging::record_debug(
                    "headless",
                    format!("CD 元数据：光驱 {drive}: 忙，跳过 DiscID 查询（{error}）"),
                );
                return None;
            }
        };
    lease.set_note("Headless CD 自动元数据：只读 TOC 读取（不抓轨/不弹仓）");
    let readout = read_standard_toc_with_fallback(drive);
    drop(lease);
    let readout = match readout {
        Ok(readout) => readout,
        Err(error) => {
            logging::record_warn(
                "headless",
                format!("CD 元数据：读取 TOC 失败（降级继续抓轨）：{error}"),
            );
            return None;
        }
    };
    let expected_tracks = readout.data.audio_track_count();
    if expected_tracks == 0 {
        return None;
    }
    let toc = match standard_toc_to_toc(&readout.data) {
        Ok(toc) => toc,
        Err(error) => {
            logging::record_warn(
                "headless",
                format!("CD 元数据：TOC 结构非法（降级继续抓轨）：{error}"),
            );
            return None;
        }
    };
    let options = MetadataLookupOptions {
        fetch_cover: false,
        include_discogs: false,
        include_itunes: false,
        ..MetadataLookupOptions::default()
    };
    let deadline = Instant::now()
        .checked_add(CD_METADATA_TIMEOUT)
        .unwrap_or_else(Instant::now);
    let gate = HttpGate::new(cancelled, Some(deadline));
    let report = CLIENT.lookup_metadata(&toc, &options, &gate);
    match metadata_from_report(&report, expected_tracks) {
        Some(metadata) => {
            logging::record_info(
                "headless",
                format!(
                    "CD 元数据：MusicBrainz 命中单条 release（{} 轨）",
                    expected_tracks
                ),
            );
            Some(metadata)
        }
        None => {
            logging::record_info(
                "headless",
                "CD 元数据：无单条自信匹配（离线/未收录/多压片），继续无元数据抓轨",
            );
            None
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Webhook（可选；失败只记录）
// ─────────────────────────────────────────────────────────────────────────────

/// 构造 Linux Headless V2 同字段的 Webhook JSON。
pub(crate) fn build_webhook_payload(
    plan: &RunPlan,
    result: &HeadlessRunResultDto,
    elapsed_secs: u64,
) -> Value {
    let error = match result.outcome.as_str() {
        "failed" => Some(result.message.clone()),
        "cancelled" => Some(format!("[CANCELLED] {}", result.message)),
        _ => None,
    };
    serde_json::json!({
        "event": "headless_job_finished",
        "platform": if cfg!(windows) { "windows" } else { std::env::consts::OS },
        "drive": format_drive_display(plan.drive),
        "discKind": plan.disc_kind.as_str(),
        "label": plan.disc_label,
        "mode": plan.run.as_str(),
        "outcome": result.outcome,
        "destination": result.destination,
        "ejected": result.ejected,
        "error": error,
        "elapsedSeconds": elapsed_secs,
        "finishedAt": result.finished_at,
    })
}

/// 日志里使用的 Webhook 脱敏 URL（委托 core；不输出 path/query/凭据）。
fn redact_webhook_url(url: &str) -> String {
    blushift_core::headless::webhook::redact_webhook_url(url)
}

/// 终态异步 POST Webhook（独立线程；失败只 warning，绝不失败任务）。
fn spawn_webhook(
    settings: &HeadlessSettings,
    plan: &RunPlan,
    result: &HeadlessRunResultDto,
    elapsed_secs: u64,
    completion: Option<Sender<()>>,
) {
    let url = settings.webhook_url.trim();
    if url.is_empty() {
        return;
    }
    let url = url.to_string();
    let display = redact_webhook_url(&url);
    let payload = build_webhook_payload(plan, result, elapsed_secs);
    let body = match serde_json::to_string(&payload) {
        Ok(body) => body,
        Err(error) => {
            logging::record_warn(
                "headless",
                format!("Webhook JSON 序列化失败（忽略，不影响任务）：{error}"),
            );
            return;
        }
    };
    let drive = plan.drive;
    let spawn = std::thread::Builder::new()
        .name("blushift-headless-webhook".to_string())
        .spawn(move || {
            // 发送线程结束（含超时）时，关闭单轮等待端。常驻模式没有等待端。
            let _completion = completion;
            let config = ureq::Agent::config_builder()
                .timeout_connect(Some(WEBHOOK_CONNECT_TIMEOUT))
                .timeout_global(Some(WEBHOOK_REQUEST_TIMEOUT))
                .build();
            let agent: ureq::Agent = config.into();
            match agent
                .post(&url)
                .header("Content-Type", "application/json")
                .send(body.as_bytes())
            {
                Ok(response) if response.status().is_success() => {
                    logging::record_debug(
                        "headless",
                        format!(
                            "光驱 {}: Webhook 已发送：{display}",
                            crate::commands::format_drive_display(drive)
                        ),
                    );
                }
                Ok(response) => {
                    logging::record_warn(
                        "headless",
                        format!(
                            "光驱 {}: Webhook 返回 HTTP {}（不影响任务）：{display}",
                            crate::commands::format_drive_display(drive),
                            response.status().as_u16()
                        ),
                    );
                }
                Err(error) => {
                    logging::record_warn(
                        "headless",
                        format!(
                            "光驱 {}: Webhook 发送失败（不影响任务）：{display}：{error}",
                            crate::commands::format_drive_display(drive)
                        ),
                    );
                }
            }
        });
    if let Err(error) = spawn {
        logging::record_warn(
            "headless",
            format!("无法启动 Webhook 线程（忽略）：{error}"),
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 运行计划（mod.rs 的 pending/queue 持有；只含数据 + 不可变设置快照）
// ─────────────────────────────────────────────────────────────────────────────

/// 一次自动/手动运行的计划。
#[derive(Debug, Clone)]
pub(crate) struct RunPlan {
    /// 全局单调世代号（取消/迟到线程隔离）。
    pub(crate) generation: u64,
    /// 光驱盘符（大写）。
    pub(crate) drive: char,
    /// 盘类型（磁盘阈值/staging 名/Webhook 用）。
    pub(crate) disc_kind: DiscKind,
    /// 任务种类。
    pub(crate) run: RunKind,
    /// 调度时的实际策略，只有设备匹配或人工选片才需记录匿名身份。
    pub(super) binding: DriveBinding,
    /// MKV 抓取实际编号，人工确认的请求必须再核对光盘布局。
    pub(super) selection: Option<mkv::Selection>,
    /// 输出根（CD 会拼 `<root>/CD/<日期>`；视频最终目录在根下）。
    pub(crate) output_root: PathBuf,
    /// staging（准备后写入）。
    pub(crate) staging: Option<PathBuf>,
    /// 在发布终态之前释放，确保单轮退出时标记已清理。
    reservation: Option<Arc<StagingReservation>>,
    /// 视频最终目录（准备后写入；CD 成功后由 finalize 写入）。
    pub(crate) destination: Option<PathBuf>,
    /// 视频盘卷标（staging 名的安全来源）。
    pub(crate) disc_label: Option<String>,
    /// 来源。
    pub(crate) origin: RunOrigin,
    /// 仅 CD 任务有值。
    pub(crate) cd: Option<CdRunOptions>,
    /// 本次运行的时间戳（`run_plan` 真正开始时写入；排队等待不占用旧时间戳）。
    pub(crate) timestamp_iso: String,
}

impl RunPlan {
    fn review_deadline(&self) -> Option<Instant> {
        self.selection.as_ref().and_then(|choice| choice.expires_at)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 运行时：插盘触发
// ─────────────────────────────────────────────────────────────────────────────

/// 目标光驱忙提示（同盘活动/等待/排队 + 设备租约；纯内存/短锁）。
fn busy_reason(state: &HeadlessDaemonState, drive: char) -> Option<String> {
    if state.active_info_for_drive(drive).is_some() {
        return Some("该光驱已有 Headless 活动任务".to_string());
    }
    if state.pending_remaining_seconds(drive).is_some() {
        return Some("该光驱已有等待中的 Headless 自动任务".to_string());
    }
    if state.is_drive_queued(drive) {
        return Some("该光驱已有排队中的 Headless 自动任务".to_string());
    }
    if state.has_review(drive) {
        return Some("该光驱已有等待人工选片的任务".to_string());
    }
    lease_owner_reason(drive)
}

/// 目标光驱已被其它任务持有租约时的说明。
fn lease_owner_reason(drive: char) -> Option<String> {
    DriveLeaseManager::global().owner(drive).map(|owner| {
        format!(
            "该光驱当前被「{}」占用：{}",
            owner.kind().label_zh(),
            owner.describe(Instant::now())
        )
    })
}

fn probe_mounted_ps3_marker(drive: char) -> Option<Ps3Marker> {
    let _lease = DriveLeaseManager::global()
        .acquire(drive, LeaseKind::Probe, LeasePolicy::reject())
        .ok()?;
    mounted_ps3_marker(drive)
}

fn record_ps3_skip(state: &HeadlessDaemonState, drive: char, reason: &str) {
    state.record_skip(PS3_SKIP_CODE, reason.to_string(), drive);
    logging::record_info("headless", format!("{reason}（{PS3_SKIP_CODE}）"));
}

/// watcher `Inserted` 回调：读设置 → 决策 → 起后台线程（不阻塞 watcher 轮询）。
pub(crate) fn on_disc_inserted(runtime: &Arc<EngineRuntime>, event: &DiscChangeEvent) {
    let state = &runtime.headless;
    let state_handle = state.clone();
    invalidate_media(runtime, event.drive);
    state_handle.record_inserted(
        event.drive,
        event.disc_kind.unwrap_or(DiscKind::Unknown),
        event.label.clone(),
        event.at.clone(),
    );
    // 类型未识别的插入先挂起：慢挂载盘的第一次 `Updated` 补全类型时只补发一次触发。
    if matches!(event.disc_kind, None | Some(DiscKind::Unknown)) {
        state_handle.mark_unresolved_insert(event.drive);
    } else {
        state_handle.clear_unresolved_insert(event.drive);
    }

    let loaded = config::load_settings(&ProbeEnv::from_process());
    if let Some(warning) = &loaded.warning {
        logging::record_warn("headless", format!("Headless 设置读取警告：{warning}"));
    }
    dispatch_insert_event(
        runtime,
        &state_handle,
        &loaded.settings,
        event,
        probe_mounted_ps3_marker,
    );
}

/// 一次「已插入」判断（真实 `Inserted`，或慢挂载盘第一次补全类型时合成的 `Inserted`）。
fn dispatch_insert_event(
    runtime: &Arc<EngineRuntime>,
    state_handle: &HeadlessDaemonState,
    settings: &HeadlessSettings,
    event: &DiscChangeEvent,
    inspect_ps3: impl FnOnce(char) -> Option<Ps3Marker>,
) {
    let busy = busy_reason(state_handle, event.drive);
    let binding =
        if busy.is_none() && settings.enabled && (settings.video_enabled || settings.cd_enabled) {
            DriveBinding::resolve(settings, event.drive)
        } else {
            DriveBinding::default()
        };
    if binding.policy == DrivePolicy::Observe {
        state_handle.record_skip(OBSERVE_CODE, observe_reason(event.drive), event.drive);
        return;
    }

    // watcher 的数据盘事件没有识别详情。复核 PS3 标记后才进入 CD 候选判断。
    if event.disc_kind == Some(DiscKind::Data)
        && busy.is_none()
        && let Some(marker) = inspect_ps3(event.drive)
    {
        record_ps3_skip(
            state_handle,
            event.drive,
            &ps3_skip_reason(event.drive, marker),
        );
        return;
    }

    // Audio CD 走独立的「CD 自动抓轨」决策：cdEnabled 默认关闭，且只处理 Audio CD。
    if event.disc_kind == Some(DiscKind::AudioCd) {
        match decide_cd_insert(
            settings,
            DiscChangeKind::Inserted,
            event.disc_kind,
            event.drive,
            busy.as_deref(),
        ) {
            CdInsertTrigger::Skip { code, reason } => {
                state_handle.record_skip(code, reason.clone(), event.drive);
                logging::record_info("headless", format!("CD 自动抓轨跳过：{reason}（{code}）"));
            }
            CdInsertTrigger::Proceed { delay, options } => {
                let generation = state_handle.allocate_generation();
                let plan = RunPlan {
                    generation,
                    drive: event.drive,
                    disc_kind: DiscKind::AudioCd,
                    run: RunKind::Cd,
                    binding,
                    selection: None,
                    output_root: settings.output_path().unwrap_or_default(),
                    staging: None,
                    reservation: None,
                    destination: None,
                    disc_label: event.label.clone(),
                    origin: RunOrigin::Insert,
                    cd: Some(options),
                    timestamp_iso: String::new(),
                };
                schedule_auto_run(runtime, state_handle, settings.clone(), plan, delay, None);
            }
        }
        return;
    }

    // Windows 上 Audio CD 可能被挂成 CDFS（Data）或尚未挂载（None/Unknown）：异步读一次
    // 免提权 TOC 复核，避免把 Audio CD 当数据盘跳过（不阻塞 watcher 线程）。
    if should_recheck_audio_cd_on_insert(settings, event.disc_kind) && busy.is_none() {
        spawn_audio_cd_recheck(runtime, state_handle, event);
        return;
    }

    let trigger = decide_insert(
        settings,
        DiscChangeKind::Inserted,
        event.disc_kind,
        event.drive,
        busy.as_deref(),
    );
    match trigger {
        InsertTrigger::Skip { code, reason } => {
            state_handle.record_skip(code, reason.clone(), event.drive);
            logging::record_info("headless", format!("插盘自动抓取跳过：{reason}（{code}）"));
        }
        InsertTrigger::Proceed { delay } => {
            let generation = state_handle.allocate_generation();
            let plan = RunPlan {
                generation,
                drive: event.drive,
                disc_kind: event.disc_kind.unwrap_or(DiscKind::Unknown),
                run: binding.policy.video_run(settings),
                binding,
                selection: None,
                output_root: settings.output_path().unwrap_or_default(),
                staging: None,
                reservation: None,
                destination: None,
                disc_label: event.label.clone(),
                origin: RunOrigin::Insert,
                cd: None,
                timestamp_iso: String::new(),
            };
            schedule_auto_run(runtime, state_handle, settings.clone(), plan, delay, None);
        }
    }
}

/// 起一个轻量后台线程复核插入介质是否为 Audio CD（读取 TOC 不阻塞 watcher）。
fn spawn_audio_cd_recheck(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    event: &DiscChangeEvent,
) {
    let runtime = Arc::clone(runtime);
    let worker_state = state.clone();
    let drive = event.drive;
    let original_kind = event.disc_kind;
    let label = event.label.clone();
    let at = event.at.clone();
    let spawn = std::thread::Builder::new()
        .name("blushift-headless-cd-recheck".to_string())
        .spawn(move || {
            recheck_audio_cd_on_insert(runtime, worker_state, drive, original_kind, label, at);
        });
    if let Err(error) = spawn {
        logging::record_debug(
            "headless",
            format!("无法启动 Audio CD 复核线程（仅影响本次识别）：{error}"),
        );
    }
}

/// 复核插入介质：免提权 READ TOC 有音频轨 → 按 Audio CD 走 CD 自动抓轨决策；
/// 无音频轨 → 数据盘按视频决策记录跳过，未识别盘保留标记等待 `Updated`。
fn recheck_audio_cd_on_insert(
    runtime: Arc<EngineRuntime>,
    state: HeadlessDaemonState,
    drive: char,
    original_kind: Option<DiscKind>,
    label: Option<String>,
    at: String,
) {
    if state.is_shutdown() {
        return;
    }
    let lease =
        match DriveLeaseManager::global().acquire(drive, LeaseKind::Probe, LeasePolicy::reject()) {
            Ok(lease) => lease,
            Err(error) => {
                logging::record_debug(
                    "headless",
                    format!("光驱 {drive}: Audio CD 复核跳过（设备忙）：{error}"),
                );
                return;
            }
        };
    let readout = read_standard_toc_with_fallback(drive);
    drop(lease);
    if state.is_shutdown() {
        return;
    }
    // 复核期间弹盘/换盘/Updated 已改写记录 → 不再按旧事件处理。
    let still_current = state
        .insert_for_drive(drive)
        .is_some_and(|last| last.at == at);
    if !still_current {
        logging::record_debug(
            "headless",
            format!("光驱 {drive}: Audio CD 复核结果已过期（期间有新的插盘/识别/弹盘），忽略"),
        );
        return;
    }
    let audio_tracks = match &readout {
        Ok(readout) => readout.data.audio_track_count(),
        Err(error) => {
            logging::record_debug(
                "headless",
                format!("光驱 {drive}: 免提权 READ TOC 复核失败（按原识别继续）：{error}"),
            );
            0
        }
    };
    let fresh = config::load_settings(&ProbeEnv::from_process());
    if let Some(warning) = &fresh.warning {
        logging::record_warn("headless", format!("Headless 设置读取警告：{warning}"));
    }
    let resolved = startup_kind_from_toc(original_kind.unwrap_or(DiscKind::Unknown), audio_tracks);
    if audio_tracks > 0 && resolved == DiscKind::AudioCd {
        state.clear_unresolved_insert(drive);
        state.record_inserted(drive, DiscKind::AudioCd, label.clone(), at);
        if state.is_shutdown() {
            return;
        }
        let busy = busy_reason(&state, drive);
        match decide_cd_insert(
            &fresh.settings,
            DiscChangeKind::Inserted,
            Some(DiscKind::AudioCd),
            drive,
            busy.as_deref(),
        ) {
            CdInsertTrigger::Skip { code, reason } => {
                state.record_skip(code, reason.clone(), drive);
                logging::record_info("headless", format!("CD 自动抓轨跳过：{reason}（{code}）"));
            }
            CdInsertTrigger::Proceed { delay, options } => {
                // TOC 读取可能耗时。复核新设置，避免绕过刚启用的 observe。
                let binding = DriveBinding::resolve(&fresh.settings, drive);
                if binding.policy == DrivePolicy::Observe {
                    state.record_skip(OBSERVE_CODE, observe_reason(drive), drive);
                    return;
                }
                let generation = state.allocate_generation();
                let plan = RunPlan {
                    generation,
                    drive,
                    disc_kind: DiscKind::AudioCd,
                    run: RunKind::Cd,
                    binding,
                    selection: None,
                    output_root: fresh.settings.output_path().unwrap_or_default(),
                    staging: None,
                    reservation: None,
                    destination: None,
                    disc_label: label,
                    origin: RunOrigin::Insert,
                    cd: Some(options),
                    timestamp_iso: String::new(),
                };
                schedule_auto_run(&runtime, &state, fresh.settings, plan, delay, None);
            }
        }
        return;
    }
    // 无音频轨：数据盘按视频决策记录跳过；未识别盘保留标记，等待慢挂载盘的 `Updated`。
    if original_kind == Some(DiscKind::Data) {
        let busy = busy_reason(&state, drive);
        if let InsertTrigger::Skip { code, reason } = decide_insert(
            &fresh.settings,
            DiscChangeKind::Inserted,
            Some(DiscKind::Data),
            drive,
            busy.as_deref(),
        ) {
            state.record_skip(code, reason.clone(), drive);
            logging::record_info("headless", format!("插盘自动抓取跳过：{reason}（{code}）"));
        }
    } else {
        state.record_skip(
            "HEADLESS_UNKNOWN_KIND",
            format!("光驱 {drive}: 盘类型未识别（TOC 无音频轨），等待识别补全"),
            drive,
        );
        logging::record_info(
            "headless",
            format!("光驱 {drive}: 未识别到音频轨，保留待识别标记（等待 Updated 补全）"),
        );
    }
}

/// 统一登记等待计划 + 记录日志 + 起后台线程（视频/CD 共用；调用方已分配 generation）。
fn schedule_auto_run(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    settings: HeadlessSettings,
    plan: RunPlan,
    delay: Duration,
    startup_generation: Option<u64>,
) -> bool {
    let delay_seconds = u32::try_from(delay.as_secs()).unwrap_or(u32::MAX);
    if !state.set_pending(
        plan.generation,
        plan.drive,
        plan.run,
        delay_seconds,
        startup_generation,
    ) {
        logging::record_debug(
            "headless",
            format!(
                "光驱 {}: 无法登记等待计划（已取消/退出或同盘已有任务），本次忽略",
                plan.drive
            ),
        );
        return false;
    }
    logging::record_with_context(
        logging::LogLevel::Info,
        "headless",
        format!(
            "检测到可自动处理的{}：光驱 {}:；{} 秒后开始自动任务",
            plan.run.disc_label(),
            plan.drive,
            delay_seconds
        ),
        format!(
            "mode={}；discKind={:?}；output={}",
            plan.run.as_str(),
            plan.disc_kind,
            display_output(&plan.output_root)
        ),
    );
    spawn_auto_worker(Arc::clone(runtime), state.clone(), settings, plan, delay);
    true
}

/// watcher `Updated` 回调：同一张盘识别结果补全（例如插入时类型未知、随后结构可读）。
pub(crate) fn on_disc_updated(runtime: &Arc<EngineRuntime>, event: &DiscChangeEvent) {
    let Some(kind) = event.disc_kind else {
        return;
    };
    if matches!(kind, DiscKind::Unknown | DiscKind::BlankMedia) {
        return;
    }
    let state = &runtime.headless;
    let state_handle = state.clone();
    if kind.is_video_disc() || kind == DiscKind::AudioCd {
        state_handle.record_inserted(event.drive, kind, event.label.clone(), event.at.clone());
    }
    if !state_handle.take_unresolved_insert(event.drive) {
        return;
    }
    let loaded = config::load_settings(&ProbeEnv::from_process());
    if let Some(warning) = &loaded.warning {
        logging::record_warn("headless", format!("Headless 设置读取警告：{warning}"));
    }
    logging::record_info(
        "headless",
        format!(
            "光驱 {}: 慢挂载光盘识别为{}，补发一次自动处理判断",
            event.drive,
            kind.label_zh()
        ),
    );
    state_handle.record_event(
        "info",
        "waiting",
        format!(
            "光驱 {}: 光盘类型补全为{}，补发自动处理判断",
            event.drive,
            kind.label_zh()
        ),
        Some(event.drive),
        None,
    );
    let trigger_event = DiscChangeEvent {
        kind: DiscChangeKind::Inserted,
        ..event.clone()
    };
    dispatch_insert_event(
        runtime,
        &state_handle,
        &loaded.settings,
        &trigger_event,
        probe_mounted_ps3_marker,
    );
}

/// 同一临界区内作废旧盘等待、排队、选片和启动中的世代。后台取消命令在锁外执行。
fn invalidate_media(runtime: &Arc<EngineRuntime>, drive: char) {
    let state = &runtime.headless;
    let cancelled = state.cancel_matching(Some(drive), true);
    if cancelled.pending + cancelled.queued + cancelled.reviews > 0 || !cancelled.actives.is_empty()
    {
        state.record_event(
            "info",
            "cancelling",
            format!(
                "光驱 {} 的介质已变更，取消原光盘的任务和待选片请求",
                format_drive_display(drive)
            ),
            Some(drive),
            None,
        );
    }
    for active in cancelled.actives {
        if let Some(id) = active.job_id.as_deref() {
            // watcher 或后端可能已先中止该任务。这里只取消精确的旧 job id。
            let _ = cancel_backend(runtime, active.mode, id);
        }
    }
}

/// watcher 弹盘/移除只清理当前光驱。
pub(crate) fn on_disc_ejected(runtime: &Arc<EngineRuntime>, event: &DiscChangeEvent) {
    invalidate_media(runtime, event.drive);
    runtime.headless.clear_last_insert_for_drive(event.drive);
    runtime.headless.clear_unresolved_insert(event.drive);
}

// ─────────────────────────────────────────────────────────────────────────────
// 运行时：启动扫描（processExistingOnLaunch；默认关闭）
// ─────────────────────────────────────────────────────────────────────────────

/// 启动扫描的进程级一次性闸门。
static STARTUP_SCAN_CLAIMED: AtomicBool = AtomicBool::new(false);

/// 启动扫描入口（watcher 接线后调用一次；Headless 统一入口同源）。
pub(crate) fn on_app_startup(runtime: &Arc<EngineRuntime>) {
    let state = &runtime.headless;
    let state_handle = state.clone();
    let loaded = config::load_settings(&ProbeEnv::from_process());
    if let Some(warning) = &loaded.warning {
        logging::record_warn("headless", format!("Headless 设置读取警告：{warning}"));
    }
    if let Some(reason) = startup_scan_disabled_reason(&loaded.settings) {
        logging::record_debug("headless", format!("启动扫描跳过：{reason}"));
        return;
    }
    if !claim_startup_scan_once(&STARTUP_SCAN_CLAIMED) {
        logging::record_debug(
            "headless",
            "启动扫描已执行过（本进程最多扫描一次），忽略重复调用",
        );
        return;
    }
    let settings = loaded.settings;
    let delay = startup_scan_delay(&settings);
    let Some((generation, deadline)) = state.begin_startup_scan(delay) else {
        return;
    };
    let runtime = Arc::clone(runtime);
    let spawn = std::thread::Builder::new()
        .name("blushift-headless-startup-scan".to_string())
        .spawn(move || {
            startup_scan_worker(&runtime, &state_handle, generation, deadline, delay);
            state_handle.finish_startup_scan(generation);
        });
    if let Err(error) = spawn {
        state.finish_startup_scan(generation);
        // 线程没起来：放开闸门便于下一次真正执行（当前 setup 只调用一次，属防御）。
        STARTUP_SCAN_CLAIMED.store(false, Ordering::SeqCst);
        logging::record_error(
            "headless",
            format!("无法启动 Headless 启动扫描线程：{error}"),
        );
    }
}

/// `--once` 的预演和真实模式共用同一次只读识别与决策。真实模式立即登记任务。
pub(crate) fn run_once_scan(
    runtime: &Arc<EngineRuntime>,
    settings: &HeadlessSettings,
    preview: bool,
) -> io::Result<ScanReport> {
    let mode = if preview {
        ScanMode::Preview
    } else {
        runtime.headless.track_once();
        ScanMode::Once
    };
    scan_existing_discs(runtime, settings, mode)
}

/// 扫描线程主流程：延迟 → 重新读设置 → 枚举/识别/决策（所有可处理盘都登记）。
fn startup_scan_worker(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    generation: u64,
    deadline: Instant,
    delay: Duration,
) {
    if !wait_for_startup_scan_delay(state, generation, deadline) {
        return;
    }
    // 启动延迟期间用户可能改了设置：重新读取并重新检查闸门，后续扫描/决策都用新设置。
    let loaded = config::load_settings(&ProbeEnv::from_process());
    if let Some(warning) = &loaded.warning {
        logging::record_warn("headless", format!("Headless 设置读取警告：{warning}"));
    }
    if let Some(reason) = startup_scan_disabled_reason(&loaded.settings) {
        logging::record_debug(
            "headless",
            format!("启动扫描跳过（延迟期间设置已更改）：{reason}"),
        );
        return;
    }
    let settings = loaded.settings;
    if !state.startup_scan_allows(generation, None) {
        return;
    }
    logging::record_info(
        "headless",
        format!(
            "启动扫描：已等待 {} 秒，开始检查启动前已放入的光盘（processExistingOnLaunch=true；本进程只处理一次）",
            delay.as_secs()
        ),
    );
    state.record_event(
        "info",
        "starting",
        format!(
            "启动扫描：正在检查启动前已放入的光盘（延迟 {} 秒后；只处理一次）",
            delay.as_secs()
        ),
        None,
        None,
    );
    let report = match scan_existing_discs(runtime, &settings, ScanMode::Startup(generation)) {
        Ok(report) => report,
        Err(error) => {
            let message = format!("启动扫描：枚举光驱失败：{error}");
            logging::record_warn("headless", message.clone());
            state.record_event("warn", "skipped", message, None, None);
            return;
        }
    };
    if !state.startup_scan_allows(generation, None) {
        return;
    }
    let checked = report.drives.len();
    let scheduled = report.scheduled;
    let message = if scheduled > 0 {
        format!(
            "启动扫描完成：检查了 {checked} 个光驱，已登记 {scheduled} 个可自动处理的任务（processExistingOnLaunch）"
        )
    } else {
        format!(
            "启动扫描完成：检查了 {checked} 个光驱，未发现可自动处理的已插入盘（processExistingOnLaunch）"
        )
    };
    logging::record_info("headless", message.clone());
    state.record_event("info", "starting", message, None, None);
}

/// 枚举、识别并决策，按扫描模式登记任务。
fn scan_existing_discs(
    runtime: &Arc<EngineRuntime>,
    settings: &HeadlessSettings,
    mode: ScanMode,
) -> io::Result<ScanReport> {
    let state = &runtime.headless;
    if !scan_allows(state, mode, None) {
        return Ok(ScanReport::default());
    }
    // 单测仅通过合成光驱列表覆盖识别和调度。
    let drives = if cfg!(test) {
        Vec::new()
    } else {
        enumerate_drives()?
    };
    Ok(scan_existing_drives(
        state,
        settings,
        mode,
        drives,
        classify_startup_drive,
        |disc, run, options, binding| {
            schedule_scanned_disc(runtime, settings, mode, disc, run, options, binding)
        },
    ))
}

fn scan_allows(state: &HeadlessDaemonState, mode: ScanMode, drive: Option<char>) -> bool {
    match mode {
        ScanMode::Startup(generation) => state.startup_scan_allows(generation, drive),
        ScanMode::Once => !state.is_shutdown() && !crate::headless_runner::stop_requested(),
        ScanMode::Preview => true,
    }
}

fn stopping(state: &HeadlessDaemonState) -> bool {
    state.is_shutdown() || crate::headless_runner::stop_requested()
}

fn scan_existing_drives(
    state: &HeadlessDaemonState,
    settings: &HeadlessSettings,
    mode: ScanMode,
    drives: Vec<char>,
    mut classify: impl FnMut(char) -> Result<StartupDisc, DriveLeaseError>,
    mut schedule: impl FnMut(&StartupDisc, RunKind, Option<CdRunOptions>, DriveBinding) -> bool,
) -> ScanReport {
    let mut report = ScanReport::default();
    for drive in drives {
        if !scan_allows(state, mode, Some(drive)) {
            if !scan_allows(state, mode, None) {
                break;
            }
            continue;
        }
        let uninspected = |code, reason: String| ScannedDrive {
            disc: DiscInfo::new(drive, DiscKind::Unknown)
                .with_detail(reason.clone())
                .into(),
            decision: StartupDecision::Skip { code, reason },
        };
        let busy = busy_reason(state, drive);
        let binding = if busy.is_none()
            && settings.enabled
            && (settings.video_enabled || settings.cd_enabled)
        {
            DriveBinding::resolve(settings, drive)
        } else {
            DriveBinding::default()
        };
        let mut entry = if let Some(reason) = busy {
            uninspected("HEADLESS_BUSY", reason)
        } else if binding.policy == DrivePolicy::Observe {
            uninspected(OBSERVE_CODE, observe_reason(drive))
        } else {
            match classify(drive) {
                Ok(disc) => {
                    let busy = busy_reason(state, drive);
                    let decision = decide_startup_disc_for_policy(
                        settings,
                        &disc,
                        busy.as_deref(),
                        binding.policy,
                    );
                    ScannedDrive { disc, decision }
                }
                Err(error) => {
                    let code = match error {
                        DriveLeaseError::Busy(_) | DriveLeaseError::BusyCrossProcess(_) => {
                            "HEADLESS_BUSY"
                        }
                        DriveLeaseError::InvalidDrive(_) => error.code(),
                    };
                    uninspected(code, error.to_string())
                }
            }
        };
        if mode == ScanMode::Preview {
            // 预演不运行 MakeMKV，但逐盘确认策略已知不可能在 --once 自动执行。
            if binding.policy == DrivePolicy::Review
                && matches!(
                    entry.decision,
                    StartupDecision::Proceed {
                        run: RunKind::Mkv,
                        ..
                    }
                )
            {
                entry.decision = StartupDecision::Skip {
                    code: REVIEW_CODE,
                    reason: once_review_message(ReviewReason::Manual),
                };
            }
        } else {
            if let StartupDecision::Proceed { run, options } = entry.decision {
                // 识别期间可取消扫描，释放 Probe 租约后仍需检查。
                if !scan_allows(state, mode, Some(drive)) {
                    entry.decision = StartupDecision::Skip {
                        code: "HEADLESS_CANCELLED",
                        reason: "扫描已取消，未登记任务".to_string(),
                    };
                } else if schedule(&entry.disc, run, options, binding) {
                    report.scheduled += 1;
                } else {
                    entry.decision = StartupDecision::Skip {
                        code: "HEADLESS_BUSY",
                        reason: "光驱已有任务或扫描已取消，无法登记任务".to_string(),
                    };
                }
            }
            match &entry.decision {
                StartupDecision::Ignore { code, reason } => {
                    logging::record_debug("headless", format!("扫描跳过：{reason}（{code}）"));
                }
                StartupDecision::Skip { code, reason } => {
                    state.record_skip(code, reason.clone(), drive);
                    logging::record_info("headless", format!("扫描跳过：{reason}（{code}）"));
                }
                StartupDecision::Proceed { .. } => {}
            }
        }
        report.drives.push(entry);
    }
    report
}

fn schedule_scanned_disc(
    runtime: &Arc<EngineRuntime>,
    settings: &HeadlessSettings,
    mode: ScanMode,
    disc: &StartupDisc,
    run: RunKind,
    cd: Option<CdRunOptions>,
    binding: DriveBinding,
) -> bool {
    let state = &runtime.headless;
    let startup_generation = match mode {
        ScanMode::Startup(generation) => Some(generation),
        _ => None,
    };
    let plan = RunPlan {
        generation: state.allocate_generation(),
        drive: disc.drive,
        disc_kind: disc.kind,
        run,
        binding,
        selection: None,
        output_root: settings.output_path().unwrap_or_default(),
        staging: None,
        reservation: None,
        destination: None,
        disc_label: disc.label.clone(),
        origin: RunOrigin::Startup,
        cd,
        timestamp_iso: String::new(),
    };
    // 启动扫描已等待过配置的延迟，--once 直接登记。
    if !schedule_auto_run(
        runtime,
        state,
        settings.clone(),
        plan,
        Duration::ZERO,
        startup_generation,
    ) {
        return false;
    }
    state.record_inserted(disc.drive, disc.kind, disc.label.clone(), now_iso());
    let message = format!(
        "扫描：光驱 {} 已放入{}，按设置自动处理（origin=startup）",
        crate::commands::format_drive_display(disc.drive),
        disc.kind.label_zh()
    );
    state.record_event("info", "starting", message.clone(), Some(disc.drive), None);
    logging::record_with_context(
        logging::LogLevel::Info,
        "headless",
        message,
        format!(
            "mode={}；discKind={:?}；detail={}",
            run.as_str(),
            disc.kind,
            disc.detail
        ),
    );
    true
}

/// 启动扫描等待（每 [`DELAY_POLL`] 检查取消/退出）。
fn wait_for_startup_scan_delay(
    state: &HeadlessDaemonState,
    generation: u64,
    deadline: Instant,
) -> bool {
    loop {
        if !state.startup_scan_allows(generation, None) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep(deadline.saturating_duration_since(now).min(DELAY_POLL));
    }
}

/// 卷信息回退可能把 Audio CD 判成数据盘（Windows 把 Audio CD 挂成只读 **CDFS**），
/// 启动扫描用免提权标准 TOC 复核：有音频轨且原判定不是视频盘/非 AudioCd 时覆盖为 Audio CD。
fn startup_kind_from_toc(info_kind: DiscKind, audio_track_count: usize) -> DiscKind {
    if audio_track_count > 0 && !info_kind.is_video_disc() && info_kind != DiscKind::AudioCd {
        DiscKind::AudioCd
    } else {
        info_kind
    }
}

fn classify_startup_drive(drive: char) -> Result<StartupDisc, DriveLeaseError> {
    probe_startup_drive(
        DriveLeaseManager::global(),
        drive,
        |drive| {
            let (info, ps3) = classify_with_ps3_marker(&RealFsBackend::default(), drive);
            StartupDisc { ps3, ..info.into() }
        },
        |drive| {
            read_standard_toc_with_fallback(drive)
                .map(|readout| (readout.data.audio_track_count(), readout.source.label_zh()))
                .map_err(|error| error.to_string())
        },
    )
}

/// 卷信息和 TOC 复核共用同一个 Probe 租约。
fn probe_startup_drive(
    leases: &DriveLeaseManager,
    drive: char,
    classify: impl FnOnce(char) -> StartupDisc,
    read_toc: impl FnOnce(char) -> Result<(usize, &'static str), String>,
) -> Result<StartupDisc, DriveLeaseError> {
    let lease = leases.acquire(drive, LeaseKind::Probe, LeasePolicy::reject())?;
    lease.set_note("Headless 扫描已放入的光盘（只读）");
    let mut disc = classify(drive);
    if disc.ps3.is_some() || disc.kind.is_video_disc() || disc.kind == DiscKind::AudioCd {
        return Ok(disc);
    }
    match read_toc(drive) {
        Ok((audio_tracks, source)) => {
            let before = disc.kind;
            disc.kind = startup_kind_from_toc(before, audio_tracks);
            if disc.kind != before {
                disc.detail.push_str(&format!(
                    "；免提权 READ TOC（{source}）读到 {audio_tracks} 个音频轨，修正「{}」判定为 Audio CD",
                    before.label_zh()
                ));
                disc.detection = format!("免提权 READ TOC（{source}）");
            } else {
                disc.detail
                    .push_str(&format!("；免提权 READ TOC（{source}）未发现音频轨"));
            }
        }
        Err(error) => disc
            .detail
            .push_str(&format!("；免提权 READ TOC 复核失败（{error}）")),
    }
    Ok(disc)
}

// ─────────────────────────────────────────────────────────────────────────────
// 运行时：等待延迟 / 补位 / 启动 / 监视 / 收尾
// ─────────────────────────────────────────────────────────────────────────────

/// 等待每盘独立延迟（每 [`DELAY_POLL`] 检查取消/退出/新插入）。
fn spawn_auto_worker(
    runtime: Arc<EngineRuntime>,
    state: HeadlessDaemonState,
    settings: HeadlessSettings,
    plan: RunPlan,
    delay: Duration,
) {
    let worker_state = state.clone();
    let worker_plan = plan.clone();
    let worker_settings = settings.clone();
    let spawn = std::thread::Builder::new()
        .name("blushift-headless-auto".to_string())
        .spawn(move || {
            if !wait_for_delay(&worker_state, worker_plan.generation, delay) {
                return;
            }
            let plan_for_run = worker_plan.clone();
            match worker_state.begin_active_or_enqueue(worker_plan, settings) {
                BeginOutcome::Started => {
                    let _ = run_plan(
                        &runtime,
                        &worker_state,
                        &worker_settings,
                        plan_for_run,
                        probe_mounted_ps3_marker,
                    );
                }
                BeginOutcome::Queued => {
                    logging::record_info(
                        "headless",
                        format!(
                            "光驱 {} 已进入 FIFO 队列（等待补位）",
                            format_drive_display(plan_for_run.drive)
                        ),
                    );
                }
                BeginOutcome::Rejected => {}
            }
        });
    if let Err(error) = spawn {
        let message = format!("无法启动 Headless 自动任务线程：{error}");
        state.fail_pending(plan.generation, message.clone());
        logging::record_error("headless", message);
    }
}

/// 从 FIFO 队列补位并启动任务（活动任务结束/失败后由 `finish_active` 调用）。
pub(super) fn dispatch_queued_runs(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    settings: &HeadlessSettings,
) {
    if stopping(state) {
        return;
    }
    let max_concurrent = if state.is_once() {
        settings.effective_max_concurrent()
    } else {
        config::load_settings(&ProbeEnv::from_process())
            .settings
            .effective_max_concurrent()
    };
    let ready = state.dequeue_ready(max_concurrent);
    for queued in ready {
        let settings = queued.settings;
        let plan = queued.plan;
        state.record_event(
            "info",
            "starting",
            format!(
                "队列补位：光驱 {}: 开始{}（并发上限 {}）",
                plan.drive,
                plan.run.label_zh(),
                max_concurrent
            ),
            Some(plan.drive),
            None,
        );
        logging::record_info(
            "headless",
            format!(
                "FIFO 队列补位：光驱 {}:，模式 {}",
                plan.drive,
                plan.run.as_str()
            ),
        );
        let thread_runtime = Arc::clone(runtime);
        let thread_state = state.clone();
        let thread_plan = plan.clone();
        let thread_settings = settings.clone();
        let spawn = std::thread::Builder::new()
            .name(format!("blushift-headless-queued-{}", plan.drive))
            .spawn(move || {
                let _ = run_plan(
                    &thread_runtime,
                    &thread_state,
                    &thread_settings,
                    thread_plan,
                    probe_mounted_ps3_marker,
                );
            });
        if let Err(error) = spawn {
            let message = format!("无法启动队列补位线程：{error}（已尽力收尾该任务）");
            logging::record_error("headless", message.clone());
            finish_terminal(
                runtime,
                state,
                &settings,
                &plan,
                None,
                TerminalInfo::new(RunOutcome::Failed, message),
                Instant::now(),
            );
        }
    }
}

/// 等待延迟（每 [`DELAY_POLL`] 检查一次取消/退出/同盘新插入）。
fn wait_for_delay(state: &HeadlessDaemonState, generation: u64, delay: Duration) -> bool {
    let deadline = Instant::now()
        .checked_add(delay)
        .unwrap_or_else(Instant::now);
    loop {
        if !state.pending_is_current(generation) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep(deadline.saturating_duration_since(now).min(DELAY_POLL));
    }
}

fn all_video_kinds_allowed(settings: &HeadlessSettings) -> bool {
    [DiscKind::BluRay, DiscKind::UhdBluRay, DiscKind::Dvd]
        .into_iter()
        .all(|kind| config::disc_kind_allowed(settings, kind))
}

/// 只用当前权限判断旧计划是否仍可执行。显式 run_now 保留手动试运行的既有语义。
pub(super) fn check_permissions(
    settings: &HeadlessSettings,
    plan: &RunPlan,
    once: bool,
) -> Result<(), String> {
    if plan.origin != RunOrigin::Manual {
        if !settings.enabled {
            return Err("[HEADLESS_DISABLED] 已关闭自动抓取".into());
        }
        if plan.origin == RunOrigin::Startup && !once && !settings.process_existing_on_launch {
            return Err("[HEADLESS_AUTO_OFF] 已关闭启动扫描".into());
        }
        if plan.binding.policy == DrivePolicy::Observe {
            return Err(format!("[{OBSERVE_CODE}] {}", observe_reason(plan.drive)));
        }
        if plan.run == RunKind::Cd {
            if !settings.cd_enabled || (!settings.cd_whole_image && !settings.cd_split_tracks) {
                return Err("[HEADLESS_CD_AUTO_OFF] CD 自动抓轨已关闭或没有输出格式".into());
            }
        } else if !settings.video_enabled {
            return Err("[HEADLESS_AUTO_OFF] 视频盘自动抓取已关闭".into());
        }
    }
    if plan.run != RunKind::Cd {
        let allowed = config::disc_kind_allowed(settings, plan.disc_kind)
            || (plan.disc_kind == DiscKind::Unknown
                && plan.origin == RunOrigin::Manual
                && all_video_kinds_allowed(settings));
        if !allowed {
            return Err("[HEADLESS_KIND_NOT_ALLOWED] 该视频盘类型未获允许".into());
        }
        if plan.binding.policy.video_run(settings) != plan.run {
            return Err("[HEADLESS_POLICY_CHANGED] 视频处理方式已变更，请重新启动任务".into());
        }
    }
    if settings.output_path().as_deref() != Some(plan.output_root.as_path()) {
        return Err("[HEADLESS_OUTPUT_CHANGED] 输出目录已变更，请重新启动任务".into());
    }
    Ok(())
}

fn check_live_plan(
    state: &HeadlessDaemonState,
    settings: &HeadlessSettings,
    plan: &RunPlan,
) -> Result<(), String> {
    if stopping(state) || !state.can_start(plan) {
        return Err("[HEADLESS_CANCELLED] 任务在启动前已被取消".into());
    }
    let once = state.is_once();
    let loaded;
    let current = if once {
        settings
    } else {
        loaded = config::read_settings(&ProbeEnv::from_process());
        &loaded.settings
    };
    check_permissions(current, plan, once)?;
    // 等待补位或读盘期间，范围、时长门槛可能已改变。旧的自动选择不能越过新规则；
    // 已明确确认的标题则始终以用户选择为准。
    let deadline = plan.review_deadline();
    if plan.run == RunKind::Mkv
        && deadline.is_none()
        && (settings.min_length_seconds != current.min_length_seconds
            || plan.binding.policy.scope(settings) != plan.binding.policy.scope(current))
    {
        return Err("[HEADLESS_POLICY_CHANGED] MKV 选片设置已变更，请重新探测光盘".into());
    }
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(stale_review());
    }
    if !plan.binding.matches(current, plan.drive, plan.run) {
        return Err(if deadline.is_some() {
            stale_review()
        } else {
            "[HEADLESS_POLICY_CHANGED] 设备或光驱策略已变更，跳过原任务".into()
        });
    }
    // 身份读取可能等待设备响应。等待期间经过有效期的票据不得继续启动。
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(stale_review());
    }
    if stopping(state) || !state.can_start(plan) {
        return Err("[HEADLESS_CANCELLED] 光盘已变更或任务已取消".into());
    }
    Ok(())
}

/// 真实启动前的安全跳过不执行失败弹仓、Webhook 或历史写入。
fn skip_before_start(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    settings: &HeadlessSettings,
    plan: &RunPlan,
    message: String,
) -> Result<(), String> {
    // 网络目录的预占也可能阻塞到票据过期。只清理由我们创建且仍为空的暂存目录。
    if let Some(reservation) = &plan.reservation {
        if plan.run != RunKind::Backup
            && let Some(staging) = &plan.staging
        {
            remove_dir_if_empty(staging);
        }
        reservation.release();
    }
    let outcome = if stopping(state) || !state.can_start(plan) {
        RunOutcome::Cancelled
    } else {
        RunOutcome::Skipped
    };
    let result = run_result(plan, None, outcome, message.clone(), None, false, None);
    if state.finish_active(plan.generation, result, None) {
        dispatch_queued_runs(runtime, state, settings);
    }
    Err(message)
}

fn once_review_message(reason: ReviewReason) -> String {
    format!(
        "[{REVIEW_CODE}] {}，--once 已跳过此盘。请在抓取页手动选片，或使用常驻服务确认",
        reason.description()
    )
}

fn probe_mkv(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    settings: &HeadlessSettings,
    plan: &mut RunPlan,
) -> Result<Option<(ReviewReason, crate::makemkv::DiscTitlesDto)>, String> {
    let titles = crate::commands::headless_probe_disc_titles_blocking(
        runtime,
        plan.drive,
        settings.cache_mb,
    )
    .map_err(|error| format!("[HEADLESS_MKV_PROBE_FAILED] 无法读取标题列表：{error}"))?;
    if stopping(state) || !state.can_start(plan) {
        return Err("[HEADLESS_CANCELLED] 标题探测期间光盘已变更或任务已取消".into());
    }
    if titles.cached
        || titles.kill_unconfirmed
        || titles.drive.as_deref().and_then(parse_headless_drive) != Some(plan.drive)
    {
        return Err(stale_review());
    }
    match mkv::decide(
        settings,
        plan.binding.policy,
        &titles,
        plan.selection.as_ref(),
        crate::capture_history::saved_job_id,
    )? {
        mkv::Decision::Start(selection) => {
            plan.selection = Some(selection);
            Ok(None)
        }
        mkv::Decision::Review(reason) => Ok(Some((reason, titles))),
    }
}

/// 选片前后都不保留设备租约。确认后的执行在真正占槽时重新探测，即使曾在 FIFO 排队。
pub(super) fn resolve_review(
    runtime: &Arc<EngineRuntime>,
    review_id: &str,
    title_ids: Option<Vec<u32>>,
) -> Result<(), String> {
    let state = &runtime.headless;
    let Some(ids) = title_ids else {
        return state.dismiss_review(review_id);
    };
    if stopping(state) {
        return Err(stale_review());
    }
    let waiting = state.find_review(review_id)?;
    let selection = waiting.selection(ids)?;
    let settings = config::read_settings(&ProbeEnv::from_process()).settings;
    check_permissions(&settings, &waiting.plan, false)?;
    if let Some(reason) = lease_owner_reason(waiting.plan.drive) {
        return Err(format!("[HEADLESS_DRIVE_BUSY] {reason}"));
    }
    if stopping(state) {
        return Err(stale_review());
    }
    // 票据作废与入队原子完成。设备核验、强制重探测由队列工作线程完成，IPC 不等待读盘。
    state.take_review(&waiting, selection, &settings)?;
    dispatch_queued_runs(runtime, state, &settings);
    Ok(())
}

/// 启动前先判断权限与选片。只有确定要抓取的任务才创建 staging。
fn run_plan(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    settings: &HeadlessSettings,
    mut plan: RunPlan,
    inspect_ps3: impl FnOnce(char) -> Option<Ps3Marker>,
) -> Result<(), String> {
    let started = Instant::now();
    plan.timestamp_iso = now_iso();

    if stopping(state) || !state.can_start(&plan) {
        return skip_before_start(
            runtime,
            state,
            settings,
            &plan,
            "[HEADLESS_CANCELLED] 已在启动前取消".into(),
        );
    }

    // 1) 输出根/磁盘预检（不创建任何 staging）。
    if plan.output_root.as_os_str().is_empty() {
        let message =
            "[HEADLESS_OUTPUT_MISSING] 真实模式需要先设置输出目录（高级页 → Headless 自动抓取 \
                       → 「选择目录」→ 保存）"
                .to_string();
        finish_terminal(
            runtime,
            state,
            settings,
            &plan,
            None,
            TerminalInfo::new(RunOutcome::Failed, message),
            started,
        );
        return Ok(());
    }
    // 等待或排队时卷可能刚挂载。确认 PS3 后直接释放任务槽位。
    if plan.run != RunKind::Cd
        && let Some(marker) = inspect_ps3(plan.drive)
    {
        let reason = ps3_skip_reason(plan.drive, marker);
        let result = run_result(
            &plan,
            None,
            RunOutcome::Cancelled,
            format!("[{PS3_SKIP_CODE}] {reason}"),
            None,
            false,
            None,
        );
        if state.finish_active(plan.generation, result, None) {
            record_ps3_skip(state, plan.drive, &reason);
            dispatch_queued_runs(runtime, state, settings);
        }
        return Ok(());
    }
    if let Err(message) = check_live_plan(state, settings, &plan) {
        return skip_before_start(runtime, state, settings, &plan, message);
    }
    if plan.run == RunKind::Mkv {
        // 指定逐盘确认时，单轮无需调用 MakeMKV 也能给出明确的跳过原因。
        if state.is_once() && plan.binding.policy == DrivePolicy::Review {
            return skip_before_start(
                runtime,
                state,
                settings,
                &plan,
                once_review_message(ReviewReason::Manual),
            );
        }
        let confirmed = plan.selection.is_some();
        let probed = probe_mkv(runtime, state, settings, &mut plan);
        // 标题探测可持续数分钟。期间可能关闭全局开关、切换设备、取消或换盘。
        if let Err(message) = check_live_plan(state, settings, &plan) {
            return skip_before_start(runtime, state, settings, &plan, message);
        }
        match probed {
            Ok(Some((reason, titles))) => {
                if state.is_once() {
                    return skip_before_start(
                        runtime,
                        state,
                        settings,
                        &plan,
                        once_review_message(reason),
                    );
                }
                plan.binding
                    .device_key
                    .get_or_insert_with(|| crate::commands::drive_policy_key(plan.drive));
                let parked = WaitingReview::new(plan.clone(), reason, titles)
                    .and_then(|waiting| state.park_review(waiting));
                if let Err(message) = parked {
                    return skip_before_start(runtime, state, settings, &plan, message);
                }
                dispatch_queued_runs(runtime, state, settings);
                return Ok(());
            }
            Ok(None) => {}
            Err(error) if confirmed || error.starts_with("[HEADLESS_REVIEW_STALE]") => {
                return skip_before_start(runtime, state, settings, &plan, error);
            }
            Err(error) => {
                finish_terminal(
                    runtime,
                    state,
                    settings,
                    &plan,
                    None,
                    TerminalInfo::new(RunOutcome::Failed, error),
                    started,
                );
                return Ok(());
            }
        }
    }
    if let Err(message) = check_disk_space(settings, &plan) {
        logging::record_error("headless", message.clone());
        finish_terminal(
            runtime,
            state,
            settings,
            &plan,
            None,
            TerminalInfo::new(RunOutcome::Failed, message),
            started,
        );
        return Ok(());
    }

    // CD 查元数据也会等待设备和网络。查询期间若已取消、换盘或禁用，不创建 staging。
    let cd_metadata = if plan.run == RunKind::Cd && settings.cd_auto_metadata {
        let metadata = try_cd_metadata(plan.drive, &|| stopping(state) || !state.can_start(&plan));
        if let Err(message) = check_live_plan(state, settings, &plan) {
            return skip_before_start(runtime, state, settings, &plan, message);
        }
        metadata
    } else {
        None
    };

    // 2) staging 准备。
    match prepare_staging(&mut plan) {
        Ok(reservation) => plan.reservation = Some(Arc::new(reservation)),
        Err(error) => {
            finish_terminal(
                runtime,
                state,
                settings,
                &plan,
                None,
                TerminalInfo::new(RunOutcome::Failed, error),
                started,
            );
            return Ok(());
        }
    }
    if let Some(destination) = plan
        .destination
        .as_ref()
        .or(plan.staging.as_ref())
        .map(|path| path.display().to_string())
    {
        state.set_active_destination(plan.generation, destination.clone());
        state.record_event(
            "info",
            "starting",
            format!("本次输出位置：{destination}"),
            Some(plan.drive),
            None,
        );
    }

    // 3) 真实启动。人工授权有时限，在输出目录预占后再次核对，避免慢速存储延长有效期。
    if plan.review_deadline().is_some()
        && let Err(message) = check_live_plan(state, settings, &plan)
    {
        return skip_before_start(runtime, state, settings, &plan, message);
    }
    if stopping(state) || !state.can_start(&plan) {
        finish_terminal(
            runtime,
            state,
            settings,
            &plan,
            None,
            TerminalInfo::new(RunOutcome::Cancelled, "任务已在启动抓取前取消".to_string()),
            started,
        );
        return Ok(());
    }
    crate::capture_history::mark_automatic(plan.staging.as_deref());
    let started_job = match plan.run {
        RunKind::Backup => start_backup(runtime, settings, &plan),
        RunKind::Mkv => start_mkv(runtime, settings, &plan),
        RunKind::Cd => start_cd(runtime, &plan, cd_metadata),
    };
    match started_job {
        Ok(job_id) => {
            state.set_active_job(plan.generation, job_id.clone());
            state.record_event(
                "info",
                "running",
                format!(
                    "已启动{}（光驱 {}:，job={job_id}）",
                    plan.run.label_zh(),
                    plan.drive
                ),
                Some(plan.drive),
                Some(&job_id),
            );
            logging::record_with_context(
                logging::LogLevel::Info,
                "headless",
                format!(
                    "Headless 任务已启动：光驱 {}:，模式 {}，job={job_id}",
                    plan.drive,
                    plan.run.as_str()
                ),
                format!(
                    "origin={}；output={}",
                    plan.origin.as_str(),
                    display_output(&plan.output_root)
                ),
            );
            spawn_monitor(
                Arc::clone(runtime),
                state.clone(),
                settings.clone(),
                plan,
                job_id,
                started,
            );
        }
        Err(error) => {
            let message = format!("{}启动失败：{error}", plan.run.label_zh());
            logging::record_error("headless", message.clone());
            finish_terminal(
                runtime,
                state,
                settings,
                &plan,
                None,
                TerminalInfo::new(RunOutcome::Failed, message),
                started,
            );
        }
    }
    Ok(())
}

/// 启动前磁盘空间预检（失败 `[HEADLESS_DISK_SPACE_LOW]`；无法读取时 fail-open）。
fn check_disk_space(settings: &HeadlessSettings, plan: &RunPlan) -> Result<(), String> {
    let required = required_free_bytes(plan.disc_kind, plan.run, settings.min_free_space_gb);
    let available = available_space_bytes(&plan.output_root);
    if !disk_space_ok(available, required) {
        return Err(format!(
            "[HEADLESS_DISK_SPACE_LOW] 输出目录可用空间不足：需要 {}（盘型 {}，minFreeSpaceGb={}），\
             实际可用 {}；未启动任务，避免写爆磁盘",
            describe_gb(required),
            plan.disc_kind.as_str(),
            settings.min_free_space_gb,
            describe_gb(available.unwrap_or(0))
        ));
    }
    match available {
        Some(available) => logging::record_debug(
            "headless",
            format!(
                "光驱 {}: 磁盘检查通过：需要 {}，可用 {}",
                plan.drive,
                describe_gb(required),
                describe_gb(available)
            ),
        ),
        None => logging::record_warn(
            "headless",
            format!(
                "光驱 {}: 无法读取输出目录文件系统统计（{}）：继续执行，请自行确保容量充足",
                plan.drive,
                plan.output_root.display()
            ),
        ),
    }
    Ok(())
}

/// 复用既有整盘备份命令的阻塞实现；staging 由 MakeMKV 自己创建。
fn start_backup(
    runtime: &Arc<EngineRuntime>,
    settings: &HeadlessSettings,
    plan: &RunPlan,
) -> Result<String, String> {
    let staging = plan
        .staging
        .as_ref()
        .ok_or_else(|| "[HEADLESS_INTERNAL] 备份缺少 staging 路径（内部错误）".to_string())?;
    let request = MakemkvBackupRequestDto {
        drive: Some(format_drive_id(plan.drive)),
        destination: staging.display().to_string(),
        decrypt: Some(settings.decrypt),
        cache_mb: Some(settings.cache_mb),
        ..MakemkvBackupRequestDto::default()
    };
    let started = crate::commands::makemkv_backup_start_blocking(runtime, request)?;
    Ok(started.job_id)
}

/// 选片已在创建 staging 前完成。显式编号绝不能回退为 all。
fn start_mkv(
    runtime: &Arc<EngineRuntime>,
    settings: &HeadlessSettings,
    plan: &RunPlan,
) -> Result<String, String> {
    let staging = plan
        .staging
        .as_ref()
        .ok_or_else(|| "[HEADLESS_INTERNAL] MKV 缺少 staging 路径".to_string())?;
    let choice = plan
        .selection
        .as_ref()
        .filter(|selection| !selection.ids.is_empty())
        .ok_or_else(|| "[HEADLESS_NO_ELIGIBLE_TITLE] 必须先确认要抓取的标题".to_string())?;
    let request = BdRipRequestDto {
        drive: Some(format_drive_id(plan.drive)),
        expected_layout_key: Some(choice.layout_key.clone()),
        title_ids: (!choice.all).then(|| choice.ids.clone()),
        all: Some(choice.all),
        output_dir: staging.display().to_string(),
        minlength: Some(if choice.all {
            settings.min_length_seconds
        } else {
            0
        }),
        cache_mb: Some(settings.cache_mb),
        all_title_count: Some(choice.ids.len() as u32),
        ..BdRipRequestDto::default()
    };
    let started = crate::commands::makemkv_rip_start_blocking(runtime, request)?;
    Ok(started.job_id)
}

/// 复用既有 CD 抓轨命令的阻塞实现；staging 作为输出根，成功后由 headless 转正。
fn start_cd(
    runtime: &Arc<EngineRuntime>,
    plan: &RunPlan,
    metadata: Option<CdRipMetadataDto>,
) -> Result<String, String> {
    let cd = plan
        .cd
        .ok_or_else(|| "[HEADLESS_INTERNAL] CD 自动抓轨缺少运行参数（内部错误）".to_string())?;
    let staging = plan.staging.as_ref().ok_or_else(|| {
        "[HEADLESS_INTERNAL] CD 自动抓轨缺少 staging 路径（内部错误）".to_string()
    })?;
    let preset: CdVerifyPreset = config::cd_verify_preset(cd.audio_mode);
    logging::record_info(
        "headless",
        format!(
            "CD 自动抓轨音质档位：{}（{}）",
            cd.audio_mode.as_str(),
            cd.audio_mode.label_zh()
        ),
    );
    let request = CdRipRequestDto {
        drive: format_drive_id(plan.drive),
        output_dir: staging.display().to_string(),
        whole_image: cd.whole_image,
        split_tracks: cd.split_tracks,
        keep_htoa: CD_KEEP_HTOA,
        flac_level: CD_DEFAULT_FLAC_LEVEL,
        parallel_jobs: Some(CD_DEFAULT_PARALLEL_JOBS),
        offset_override: None,
        accurate_rip: preset.accurate_rip,
        paranoia_level: Some(preset.paranoia_level),
        max_retries: Some(preset.max_retries),
        repeat_rips: Some(preset.repeat_rips),
        max_retry_rounds: Some(preset.max_retry_rounds),
        ctdb: preset.ctdb,
        ctdb_repair: None,
        cover_path: None,
        metadata,
        lyrics: None,
        generate_sha256_manifest: Some(true),
    };
    let started = crate::commands::cd_rip_start_blocking(runtime, request)?;
    Ok(started.job_id)
}

/// 启动终态轮询线程（失败只记录并取消任务，不 panic）。
fn spawn_monitor(
    runtime: Arc<EngineRuntime>,
    state: HeadlessDaemonState,
    settings: HeadlessSettings,
    plan: RunPlan,
    job_id: String,
    started: Instant,
) {
    let monitor_state = state.clone();
    let monitor_plan = plan.clone();
    let monitor_job_id = job_id.clone();
    let monitor_runtime = Arc::clone(&runtime);
    let monitor_settings = settings.clone();
    let spawn = std::thread::Builder::new()
        .name("blushift-headless-monitor".to_string())
        .spawn(move || {
            monitor_job(
                monitor_runtime,
                monitor_state,
                monitor_settings,
                monitor_plan,
                monitor_job_id,
                started,
            )
        });
    if let Err(error) = spawn {
        state.mark_cancel_requested(plan.generation);
        logging::record_error(
            "headless",
            format!("无法启动 Headless 任务监视线程：{error}（在当前线程取消并等待收尾）"),
        );
        monitor_job(runtime, state, settings, plan, job_id, started);
    }
}

/// 监视一次真实任务直到终态；退出/取消不走 panic，只尽力终止并记录。
fn monitor_job(
    runtime: Arc<EngineRuntime>,
    state: HeadlessDaemonState,
    settings: HeadlessSettings,
    plan: RunPlan,
    job_id: String,
    started: Instant,
) {
    let mut missing_polls: u8 = 0;
    let mut cancel_sent = false;
    let info = loop {
        if stopping(&state) {
            let _ = cancel_backend(&runtime, plan.run, &job_id);
            break TerminalInfo::shutdown();
        }
        if state.cancel_requested(plan.generation) && !cancel_sent {
            if let Err(error) = cancel_backend(&runtime, plan.run, &job_id) {
                state.record_event(
                    "warn",
                    "cancelling",
                    format!("取消请求未生效（可能任务已收尾）：{error}"),
                    Some(plan.drive),
                    Some(&job_id),
                );
            }
            cancel_sent = true;
            state.update_active_progress(
                plan.generation,
                "cancelling",
                0.0,
                "已请求取消，等待抓取任务收尾…".to_string(),
            );
        }

        std::thread::sleep(super::JOB_POLL_INTERVAL);
        if stopping(&state) {
            continue;
        }

        match poll_job_status(&runtime, plan.run, &job_id) {
            PollOutcome::Active {
                phase,
                percent,
                message,
            } => {
                missing_polls = 0;
                let detail = if message.trim().is_empty() {
                    format!("{phase}（{percent:.0}%）")
                } else {
                    format!("{}（{percent:.0}%）", message.trim_end_matches('…'))
                };
                state.update_active_progress(plan.generation, "running", percent, detail);
            }
            PollOutcome::Terminal(info) => break info,
            PollOutcome::Missing => {
                missing_polls = missing_polls.saturating_add(1);
                if missing_polls >= MISSING_POLL_LIMIT {
                    let message = format!(
                        "任务 {job_id} 已从状态列表消失，且未找到匹配终态（可能被其它任务覆盖）；\
                         为避免误弹仓/误移动仍在写入的 staging，本次不自动弹仓、不移动 staging；\
                         产物请以抓取页状态为准"
                    );
                    break TerminalInfo {
                        keep_staging: true,
                        ..TerminalInfo::new(RunOutcome::Failed, message)
                    };
                }
            }
        }
    };
    finish_terminal(
        &runtime,
        &state,
        &settings,
        &plan,
        Some(&job_id),
        info,
        started,
    );
}

/// 终态信息（成功/失败/取消 + 中文说明 + CD 专辑线索）。
struct TerminalInfo {
    outcome: RunOutcome,
    message: String,
    /// CD 成功结果里的专辑名（用于最终目录名）。
    cd_album: Option<String>,
    /// CD 成功结果里的实际输出目录（staging 内专辑目录）。
    cd_output_dir: Option<String>,
    cd_outputs: Vec<CdOutputFileDto>,
    /// 无法确认终态时保留 staging（可能仍在写入），不移动。
    keep_staging: bool,
}

impl TerminalInfo {
    fn new(outcome: RunOutcome, message: String) -> Self {
        Self {
            outcome,
            message,
            cd_album: None,
            cd_output_dir: None,
            cd_outputs: Vec::new(),
            keep_staging: false,
        }
    }

    fn shutdown() -> Self {
        Self {
            keep_staging: true,
            ..Self::new(
                RunOutcome::Cancelled,
                "应用退出：已停止 Headless 任务监视".to_string(),
            )
        }
    }

    fn with_unconfirmed_exit(mut self, unconfirmed: bool) -> Self {
        if unconfirmed {
            self.keep_staging = true;
            self.message.push_str("，未确认后端进程已退出");
        }
        self
    }
}

fn settle_staging(plan: &RunPlan, info: &mut TerminalInfo) -> Option<PathBuf> {
    if info.keep_staging {
        if info.outcome.is_success() {
            info.outcome = RunOutcome::Failed;
        }
        if let Some(staging) = plan.staging.as_ref() {
            info.message = format!("{}，staging 保留在 {}", info.message, staging.display());
        }
        return None;
    }

    if info.outcome.is_success() {
        let finalized = match plan.run {
            RunKind::Backup | RunKind::Mkv => finalize_video_staging(plan),
            RunKind::Cd => finalize_cd_staging(
                plan,
                info.cd_output_dir.as_deref(),
                info.cd_album.as_deref(),
                &info.cd_outputs,
            ),
        };
        match finalized {
            Ok(final_path) => {
                info.message = format!("{}，已转正到 {}", info.message, final_path.display());
                return Some(final_path);
            }
            Err(error) => {
                info.outcome = RunOutcome::Failed;
                info.message =
                    format!("[HEADLESS_STAGING_MOVE_FAILED] 产物校验或转正失败：{error}");
            }
        }
    }
    if let Some(staging) = plan.staging.as_ref() {
        match quarantine_staging(&plan.output_root, staging) {
            Ok(Some(failed)) => {
                info.message = format!("{}，未完成产物已移到 {}", info.message, failed.display());
            }
            Ok(None) => {}
            Err(error) => logging::record_warn(
                "headless",
                format!(
                    "光驱 {} 隔离 staging 失败：{error}",
                    format_drive_display(plan.drive)
                ),
            ),
        }
    }
    None
}

/// 终态收尾：staging 转正/隔离 → 按策略弹仓 → 写最近结果 → Webhook → 队列补位。
fn finish_terminal(
    runtime: &Arc<EngineRuntime>,
    state: &HeadlessDaemonState,
    settings: &HeadlessSettings,
    plan: &RunPlan,
    job_id: Option<&str>,
    mut info: TerminalInfo,
    started: Instant,
) {
    // 已启动的后端可能与退出交叠。退出期间跳过转正和隔离。
    if job_id.is_some() && stopping(state) {
        info = TerminalInfo::shutdown();
    }
    let final_destination = settle_staging(plan, &mut info);
    if let Some(path) = &final_destination {
        // WebUI 外部播放器交接：加入 Headless 最终产物目录或文件父目录。
        let media_root = if path.is_dir() {
            path.as_path()
        } else {
            path.parent().unwrap_or(path)
        };
        crate::webui::register_media_root(media_root);
    }
    let outcome = info.outcome;
    let message = info.message;

    // 弹仓（应用退出闸门置位后绝不弹仓）。
    let mut ejected = false;
    let mut eject_error = None;
    let cd_eject_on_complete = plan
        .cd
        .map(|cd| cd.eject_on_complete)
        .unwrap_or(settings.cd_eject_on_complete);
    let eject_allowed = !info.keep_staging
        && !(job_id.is_none() && outcome == RunOutcome::Cancelled)
        && decide_eject(settings, plan.run, outcome, cd_eject_on_complete);
    if eject_allowed && !stopping(state) && state.can_eject(plan) {
        let lease_kind = match plan.run {
            RunKind::Backup => LeaseKind::Backup,
            RunKind::Mkv => LeaseKind::BdRip,
            RunKind::Cd => LeaseKind::CdRip,
        };
        let ejection = DriveLeaseManager::global()
            .acquire(plan.drive, lease_kind, LeasePolicy::reject())
            .map_err(|error| error.to_string())
            .and_then(|lease| {
                lease.set_note("Headless 任务完成后弹仓");
                if stopping(state) || !state.can_eject(plan) {
                    return Err("光盘已变更或应用正在退出，取消弹仓".to_string());
                }
                eject::eject_drive(plan.drive)
            });
        match ejection {
            Ok(()) => {
                ejected = true;
                state.record_event(
                    "info",
                    "ejected",
                    format!("任务已结束，已弹仓：光驱 {}:", plan.drive),
                    Some(plan.drive),
                    job_id,
                );
                logging::record_info(
                    "headless",
                    format!(
                        "Headless 完成：已弹仓光驱 {}:（job={}）",
                        plan.drive,
                        job_id.unwrap_or("无")
                    ),
                );
            }
            Err(error) => {
                eject_error = Some(error.clone());
                state.record_event(
                    "warn",
                    "ejectFailed",
                    format!("任务已结束，但弹仓失败（不影响产物）：{error}"),
                    Some(plan.drive),
                    job_id,
                );
                logging::record_warn(
                    "headless",
                    format!("Headless 弹仓失败（只记录，不影响产物）：{error}"),
                );
            }
        }
    }

    let destination = final_destination.map(|path| path.display().to_string());
    let result = run_result(
        plan,
        job_id,
        outcome,
        message.clone(),
        destination,
        ejected,
        eject_error,
    );
    if let Some(reservation) = &plan.reservation {
        reservation.release();
    }
    // 单轮观察到 finish_active 后即可退出，必须在此之前将暂存路径替换为最终路径。
    if job_id.is_some() {
        let selection = plan.selection.as_ref();
        crate::capture_history::record_finalized_capture(
            &result,
            selection.map(|choice| choice.layout_key.as_str()),
            selection.map_or(&[], |choice| choice.ids.as_slice()),
            plan.staging.as_deref(),
        );
    }
    let (completion, receipt) = if state.is_once() && !settings.webhook_url.trim().is_empty() {
        let (completion, receipt) = mpsc::channel();
        (Some(completion), Some(receipt))
    } else {
        (None, None)
    };
    let webhook_copy = result.clone();
    let finished = state.finish_active(plan.generation, result, receipt);
    if finished {
        spawn_webhook(
            settings,
            plan,
            &webhook_copy,
            started.elapsed().as_secs(),
            completion,
        );
        dispatch_queued_runs(runtime, state, settings);
    }
    logging::record_with_context(
        if outcome.is_success() {
            logging::LogLevel::Info
        } else if outcome == RunOutcome::Cancelled {
            logging::LogLevel::Warn
        } else {
            logging::LogLevel::Error
        },
        "headless",
        format!(
            "Headless 任务结束：光驱 {}:，模式 {}，结果 {}，弹仓={}",
            plan.drive,
            plan.run.as_str(),
            outcome.as_str(),
            if ejected { "是" } else { "否" }
        ),
        format!(
            "job={}；output={}",
            job_id.unwrap_or("无"),
            display_output(&plan.output_root)
        ),
    );
}

/// 统一构造运行结果 DTO。
#[allow(clippy::too_many_arguments)]
fn run_result(
    plan: &RunPlan,
    job_id: Option<&str>,
    outcome: RunOutcome,
    message: String,
    destination: Option<String>,
    ejected: bool,
    eject_error: Option<String>,
) -> HeadlessRunResultDto {
    HeadlessRunResultDto {
        job_id: job_id.map(str::to_string),
        drive: format_drive_id(plan.drive),
        mode: plan.run.as_str().to_string(),
        origin: plan.origin.as_str().to_string(),
        outcome: outcome.as_str().to_string(),
        message,
        destination,
        ejected,
        eject_error,
        finished_at: now_iso(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 运行时：状态轮询（复用既有 status 命令）
// ─────────────────────────────────────────────────────────────────────────────

/// 单次轮询结果。
enum PollOutcome {
    /// 仍在运行。
    Active {
        phase: String,
        percent: f64,
        message: String,
    },
    /// 已终态。
    Terminal(TerminalInfo),
    /// 既不在运行也没有本次任务的终态（可能状态被后续任务覆盖）。
    Missing,
}

fn backend_error_message(code: &str, message: &str) -> String {
    let prefix = format!("[{code}]");
    if message.starts_with(&prefix) {
        message.to_string()
    } else {
        format!("{prefix} {message}")
    }
}

/// 轮询既有 status 命令（`makemkv_backup_status` / `makemkv_rip_status` / `cd_job_status`；
/// 纯内存读取）。
fn poll_job_status(runtime: &Arc<EngineRuntime>, run: RunKind, job_id: &str) -> PollOutcome {
    match run {
        RunKind::Backup => {
            let (active, last) = crate::commands::backup_job_state(runtime, job_id);
            if let Some(active) = active {
                return PollOutcome::Active {
                    phase: active.phase,
                    percent: active.percent,
                    message: active.message,
                };
            }
            if let Some(last) = last {
                let status_text = last
                    .result
                    .as_ref()
                    .map(|result| result.status.clone())
                    .unwrap_or_default();
                let error_code = last.error.as_ref().map(|error| error.code.as_str());
                let message = last
                    .error
                    .as_ref()
                    .map(|error| backend_error_message(&error.code, &error.message))
                    .unwrap_or_else(|| {
                        format!(
                            "整盘备份结束（{}）",
                            if status_text.is_empty() {
                                "未知状态"
                            } else {
                                status_text.as_str()
                            }
                        )
                    });
                let unconfirmed = last
                    .result
                    .as_ref()
                    .is_some_and(|result| result.kill_unconfirmed);
                return PollOutcome::Terminal(
                    TerminalInfo::new(
                        classify_job_outcome(last.ok, &status_text, error_code),
                        message,
                    )
                    .with_unconfirmed_exit(unconfirmed),
                );
            }
            PollOutcome::Missing
        }
        RunKind::Mkv => {
            let status = crate::commands::makemkv_rip_status(runtime);
            if let Some(active) = status.active.iter().find(|active| active.job_id == job_id) {
                return PollOutcome::Active {
                    phase: active.phase.clone(),
                    percent: active.percent,
                    message: active.message.clone(),
                };
            }
            if let Some(last) = status.last.iter().find(|last| last.job_id == job_id) {
                let status_text = last
                    .result
                    .as_ref()
                    .map(|result| result.status.clone())
                    .unwrap_or_default();
                let error_code = last.error.as_ref().map(|error| error.code.as_str());
                let message = last
                    .error
                    .as_ref()
                    .map(|error| backend_error_message(&error.code, &error.message))
                    .unwrap_or_else(|| {
                        let completed = last
                            .result
                            .as_ref()
                            .map(|result| (result.titles_completed, result.titles_total))
                            .unwrap_or((0, 0));
                        format!(
                            "MKV 抓取结束（{}；{}/{} 个标题完成）",
                            if status_text.is_empty() {
                                "未知状态"
                            } else {
                                status_text.as_str()
                            },
                            completed.0,
                            completed.1
                        )
                    });
                let unconfirmed = last
                    .result
                    .as_ref()
                    .is_some_and(|result| result.kill_unconfirmed);
                return PollOutcome::Terminal(
                    TerminalInfo::new(
                        classify_job_outcome(last.ok, &status_text, error_code),
                        message,
                    )
                    .with_unconfirmed_exit(unconfirmed),
                );
            }
            PollOutcome::Missing
        }
        RunKind::Cd => {
            let status = crate::commands::cd_job_status(runtime);
            if let Some(active) = status.active.iter().find(|active| active.job_id == job_id) {
                return PollOutcome::Active {
                    phase: active.phase.clone(),
                    percent: active.percent,
                    message: active.message.clone(),
                };
            }
            if let Some(last) = status.last.into_iter().find(|last| last.job_id == job_id) {
                let error_code = last.error.as_ref().map(|error| error.code.as_str());
                let error_kind = last
                    .error
                    .as_ref()
                    .and_then(|error| error.error_kind.as_deref());
                let message = last
                    .error
                    .as_ref()
                    .map(|error| backend_error_message(&error.code, &error.message))
                    .unwrap_or_else(|| {
                        let (album, files) = last
                            .result
                            .as_ref()
                            .map(|result| {
                                (
                                    result.album_title.clone().unwrap_or_default(),
                                    result.outputs.len(),
                                )
                            })
                            .unwrap_or_default();
                        let album = if album.trim().is_empty() {
                            "Audio CD".to_string()
                        } else {
                            album
                        };
                        format!("CD 抓取结束（{album}；{files} 个产物）")
                    });
                let outcome = classify_cd_outcome(last.ok, error_code, error_kind);
                let unconfirmed = last
                    .error
                    .as_ref()
                    .and_then(|error| error.stall.as_ref())
                    .is_some_and(|stall| !stall.kill_confirmed)
                    // CD_CANCELLED 不带停滞详情，未确认退出的 cyanrip 会保留登记。
                    || (!last.ok && child_registry::snapshot().iter().any(|child| {
                        child.kind == ChildKind::CdRip && child.job_id.as_deref() == Some(job_id)
                    }));
                let (cd_album, cd_output_dir, cd_outputs) = last
                    .result
                    .map(|result| (result.album_title, Some(result.output_dir), result.outputs))
                    .unwrap_or_default();
                return PollOutcome::Terminal(
                    TerminalInfo {
                        cd_album,
                        cd_output_dir,
                        cd_outputs,
                        ..TerminalInfo::new(outcome, message)
                    }
                    .with_unconfirmed_exit(unconfirmed),
                );
            }
            PollOutcome::Missing
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 运行时：手动试运行 / 取消 / 退出
// ─────────────────────────────────────────────────────────────────────────────

/// 解析手动试运行目标：显式 `drive` 优先，否则用最近一次 Inserted 记录。
fn resolve_manual_target(
    state: &HeadlessDaemonState,
    requested: Option<&str>,
    inspect_ps3: impl FnOnce(char) -> Option<Ps3Marker>,
) -> Result<(char, DiscKind), String> {
    let requested = requested.filter(|value| !value.trim().is_empty());
    let (drive, kind) = if let Some(raw) = requested {
        let drive = parse_headless_drive(raw)
            .ok_or_else(|| format!("[HEADLESS_INVALID_DRIVE] 光驱标识无效：{raw:?}"))?;
        (
            drive,
            state.last_insert_kind(drive).unwrap_or(DiscKind::Unknown),
        )
    } else {
        let last = state.last_insert().ok_or_else(|| {
            "[HEADLESS_NO_DISC] 尚未记录到已插入的光盘：请先放入 BD/DVD/UHD 视频盘或 Audio CD，\
             或显式传入 drive 参数"
                .to_string()
        })?;
        (last.drive, last.kind)
    };

    if let Some(marker) = inspect_ps3(drive) {
        let reason = ps3_skip_reason(drive, marker);
        record_ps3_skip(state, drive, &reason);
        return Err(format!("[{PS3_SKIP_CODE}] {reason}"));
    }
    if requested.is_some() && matches!(kind, DiscKind::Data | DiscKind::BlankMedia) {
        return Err(format!(
            "[HEADLESS_NON_VIDEO] 光驱 {} 最近识别为{}：不启动 MakeMKV 抓取；\
             请放入 BD/DVD/UHD 视频盘或 Audio CD",
            format_drive_display(drive),
            kind.label_zh()
        ));
    }
    if requested.is_none() && !kind.is_video_disc() && kind != DiscKind::AudioCd {
        return Err(format!(
            "[HEADLESS_NON_VIDEO] 最近插入的是{}（光驱 {}）；手动试运行只支持 BD/DVD/UHD 视频盘与 Audio CD",
            kind.label_zh(),
            format_drive_display(drive)
        ));
    }
    Ok((drive, kind))
}

/// 手动运行和按盘取消共用平台盘符解析，保留单字符带冒号的输入。
fn parse_headless_drive(raw: &str) -> Option<char> {
    let trimmed = raw.trim();
    let token = trimmed.strip_suffix(':').unwrap_or(trimmed).trim();
    if token.len() == 1 {
        return crate::scsi::parse_drive_letter(token);
    }
    #[cfg(target_os = "linux")]
    {
        crate::scsi::parse_drive_letter(trimmed)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// 「立即试运行」：不走 enabled/videoEnabled/cdEnabled 判定（用户显式操作），其余安全边界不变。
pub(crate) fn run_now(
    runtime: &Arc<EngineRuntime>,
    drive: Option<&str>,
) -> Result<super::HeadlessStatusDto, String> {
    let state = &runtime.headless;
    let state_handle = state.clone();
    let loaded = config::load_settings(&ProbeEnv::from_process());
    let settings = loaded.settings;
    let (drive, mut disc_kind) =
        resolve_manual_target(&state_handle, drive, probe_mounted_ps3_marker)?;
    let label = format_drive_display(drive);
    if let Some(reason) = lease_owner_reason(drive) {
        return Err(format!(
            "[HEADLESS_DRIVE_BUSY] 光驱 {label} 当前被其它任务占用，无法立即试运行：{reason}"
        ));
    }
    let output_dir = settings.output_path().unwrap_or_default();
    if output_dir.as_os_str().is_empty() {
        return Err(
            "[HEADLESS_OUTPUT_MISSING] 真实模式需要先设置输出目录（高级页 → Headless 自动抓取 → \
             「选择目录」→ 保存）"
                .to_string(),
        );
    }
    let binding = DriveBinding::resolve(&settings, drive);
    if disc_kind == DiscKind::Unknown
        && (binding.policy != DrivePolicy::Inherit || !all_video_kinds_allowed(&settings))
    {
        // 只有无法从事件确定类型且需要按盘种限制时，才增加一次只读识别。
        let disc = classify_startup_drive(drive).map_err(|error| error.to_string())?;
        if let Some(marker) = disc.ps3 {
            return Err(format!(
                "[{PS3_SKIP_CODE}] {}",
                ps3_skip_reason(drive, marker)
            ));
        }
        if !disc.kind.is_video_disc() && disc.kind != DiscKind::AudioCd {
            return Err("[HEADLESS_UNKNOWN_KIND] 无法确认光盘类型，请在识别完成后重试".into());
        }
        disc_kind = disc.kind;
    }
    if disc_kind.is_video_disc() && !config::disc_kind_allowed(&settings, disc_kind) {
        return Err("[HEADLESS_KIND_NOT_ALLOWED] 该视频盘类型未获允许".into());
    }
    if disc_kind == DiscKind::AudioCd && !settings.cd_whole_image && !settings.cd_split_tracks {
        return Err(
            "[HEADLESS_CD_NO_OUTPUT_MODE] Audio CD 未选择输出格式：请在 Headless 设置中勾选整轨 FLAC \
             或分轨 FLAC 后重试"
                .to_string(),
        );
    }
    let generation = state_handle.allocate_generation();
    let (run, cd) = if disc_kind == DiscKind::AudioCd {
        (
            RunKind::Cd,
            Some(CdRunOptions {
                audio_mode: settings.cd_audio_mode(),
                whole_image: settings.cd_whole_image,
                split_tracks: settings.cd_split_tracks,
                eject_on_complete: settings.cd_eject_on_complete,
            }),
        )
    } else {
        (binding.policy.video_run(&settings), None)
    };
    let disc_label = state_handle
        .insert_for_drive(drive)
        .and_then(|last| last.label);
    let plan = RunPlan {
        generation,
        drive,
        disc_kind,
        run,
        binding,
        selection: None,
        output_root: output_dir,
        staging: None,
        reservation: None,
        destination: None,
        disc_label,
        origin: RunOrigin::Manual,
        cd,
        timestamp_iso: String::new(),
    };
    state_handle.begin_manual(&plan, settings.effective_max_concurrent())?;
    state_handle.record_event(
        "info",
        "starting",
        format!(
            "手动立即试运行：光驱 {label}，模式 {}，输出 {}",
            run.as_str(),
            display_output(&plan.output_root)
        ),
        Some(drive),
        None,
    );
    logging::record_info(
        "headless",
        format!("手动立即试运行：光驱 {label}，模式 {}", run.as_str()),
    );
    run_plan(
        runtime,
        &state_handle,
        &settings,
        plan,
        probe_mounted_ps3_marker,
    )?;
    Ok(super::status_for_runtime(runtime))
}

/// 取消（V2：`drive=None` = 全部；`Some("F")` = 仅光驱 F）。
pub(crate) fn cancel(
    runtime: &Arc<EngineRuntime>,
    drive: Option<&str>,
) -> Result<super::HeadlessStatusDto, String> {
    let target = match drive.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => Some(
            parse_headless_drive(raw)
                .ok_or_else(|| format!("[HEADLESS_INVALID_DRIVE] 光驱标识无效：{raw:?}"))?,
        ),
        None => None,
    };
    cancel_work(runtime, target)?;
    Ok(super::status_for_runtime(runtime))
}

fn cancel_work(runtime: &Arc<EngineRuntime>, target: Option<char>) -> Result<(), String> {
    let state = &runtime.headless;
    let cancelled = state.cancel_work(target);
    if !cancelled.startup_scan
        && cancelled.pending == 0
        && cancelled.queued == 0
        && cancelled.reviews == 0
        && cancelled.actives.is_empty()
    {
        return Err(match target {
            Some(drive) => format!(
                "[HEADLESS_NO_ACTIVE_JOB] 光驱 {} 当前没有等待中、排队中或运行中的 Headless 任务可取消",
                format_drive_display(drive)
            ),
            None => {
                "[HEADLESS_NO_ACTIVE_JOB] 当前没有等待中、排队中或运行中的 Headless 自动任务可取消"
                    .to_string()
            }
        });
    }
    if cancelled.startup_scan {
        let message = match target {
            Some(drive) => format!(
                "已取消光驱 {} 在本次启动扫描中的自动处理",
                format_drive_display(drive)
            ),
            None => "已取消 Headless 启动扫描".to_string(),
        };
        state.record_event("info", "cancelling", message.clone(), target, None);
        logging::record_info("headless", message);
    }
    if cancelled.pending > 0 || cancelled.queued > 0 || cancelled.reviews > 0 {
        let message = format!(
            "已取消 Headless 任务（等待 {}，排队 {}，待选片 {}）",
            cancelled.pending, cancelled.queued, cancelled.reviews
        );
        state.record_event("info", "cancelling", message.clone(), target, None);
        logging::record_info("headless", message);
    }
    for active in cancelled.actives {
        match active.job_id.as_deref() {
            Some(job_id) => match cancel_backend(runtime, active.mode, job_id) {
                Ok(()) => {
                    state.record_event(
                        "warn",
                        "cancelling",
                        format!("已请求取消 Headless 任务 {job_id}（等待抓取任务收尾）"),
                        Some(active.drive),
                        Some(job_id),
                    );
                    logging::record_info("headless", format!("已请求取消 Headless 任务 {job_id}"));
                }
                Err(error) => {
                    // 任务可能刚好结束；状态已在锁内标记取消。
                    state.record_event(
                        "warn",
                        "cancelling",
                        format!("取消请求未生效（可能任务已收尾）：{error}"),
                        Some(active.drive),
                        Some(job_id),
                    );
                }
            },
            None => {
                state.record_event(
                    "warn",
                    "cancelling",
                    format!(
                        "光驱 {}: 任务正在启动中：已标记取消，启动完成后会立即请求抓取任务取消",
                        active.drive
                    ),
                    Some(active.drive),
                    None,
                );
            }
        }
    }
    Ok(())
}

/// 取消既有的抓取任务（按任务种类走对应命令；幂等失败返回可读错误）。
pub(crate) fn cancel_backend(
    runtime: &Arc<EngineRuntime>,
    run: RunKind,
    job_id: &str,
) -> Result<(), String> {
    match run {
        RunKind::Backup => crate::commands::makemkv_backup_cancel(runtime, job_id.to_string()),
        RunKind::Mkv => {
            crate::commands::makemkv_rip_cancel(runtime, Some(job_id.to_string()), None)
        }
        RunKind::Cd => crate::commands::cd_rip_cancel(runtime, Some(job_id.to_string()), None),
    }
}

fn display_output(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        "（未设置输出目录）".to_string()
    } else {
        path.display().to_string()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（纯函数 / 临时目录；不访问光驱、不启动 MakeMKV、不联网）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "review_tests.rs"]
mod review_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless_daemon::test_support::TempDir;

    pub(super) fn auto_settings() -> HeadlessSettings {
        let mut settings = HeadlessSettings::default();
        settings.enabled = true;
        settings.output_dir = std::env::temp_dir().display().to_string();
        settings
    }

    fn cd_settings() -> HeadlessSettings {
        let mut settings = auto_settings();
        settings.cd_enabled = true;
        settings
    }

    fn skip_code(trigger: &InsertTrigger) -> &'static str {
        match trigger {
            InsertTrigger::Skip { code, .. } => code,
            InsertTrigger::Proceed { .. } => panic!("期望 Skip，实际 Proceed：{trigger:?}"),
        }
    }

    fn cd_skip_code(trigger: &CdInsertTrigger) -> &'static str {
        match trigger {
            CdInsertTrigger::Skip { code, .. } => code,
            CdInsertTrigger::Proceed { .. } => panic!("期望 Skip，实际 Proceed：{trigger:?}"),
        }
    }

    pub(super) fn test_plan(drive: char, run: RunKind, generation: u64) -> RunPlan {
        RunPlan {
            generation,
            drive,
            disc_kind: DiscKind::BluRay,
            run,
            binding: DriveBinding::default(),
            selection: None,
            output_root: std::env::temp_dir(),
            staging: None,
            reservation: None,
            destination: None,
            disc_label: Some("DISC".to_string()),
            origin: RunOrigin::Manual,
            cd: None,
            timestamp_iso: String::new(),
        }
    }

    fn cd_output(kind: &str, path: &Path, size_bytes: u64) -> CdOutputFileDto {
        CdOutputFileDto {
            kind: kind.to_string(),
            path: path.display().to_string(),
            file_name: path.file_name().unwrap().to_string_lossy().into_owned(),
            track_number: None,
            size_bytes,
            sha256: None,
        }
    }

    #[test]
    fn insert_decision_requires_enabled_video_switch_and_output() {
        let defaults = HeadlessSettings::default();
        let trigger = decide_insert(
            &defaults,
            DiscChangeKind::Inserted,
            Some(DiscKind::BluRay),
            'F',
            None,
        );
        assert_eq!(skip_code(&trigger), "HEADLESS_DISABLED");

        let mut only_enabled = defaults.clone();
        only_enabled.enabled = true;
        let trigger = decide_insert(
            &only_enabled,
            DiscChangeKind::Inserted,
            Some(DiscKind::BluRay),
            'F',
            None,
        );
        assert_eq!(skip_code(&trigger), "HEADLESS_OUTPUT_MISSING");

        let mut no_video = auto_settings();
        no_video.video_enabled = false;
        let trigger = decide_insert(
            &no_video,
            DiscChangeKind::Inserted,
            Some(DiscKind::BluRay),
            'F',
            None,
        );
        assert_eq!(skip_code(&trigger), "HEADLESS_AUTO_OFF");

        let trigger = decide_insert(
            &auto_settings(),
            DiscChangeKind::Inserted,
            Some(DiscKind::BluRay),
            'F',
            None,
        );
        assert_eq!(
            trigger,
            InsertTrigger::Proceed {
                delay: Duration::from_secs(8),
            }
        );
        assert!(trigger.is_proceed());
    }

    #[test]
    fn insert_decision_only_triggers_on_inserted() {
        for kind in [DiscChangeKind::Ejected, DiscChangeKind::Updated] {
            let trigger = decide_insert(&auto_settings(), kind, Some(DiscKind::BluRay), 'F', None);
            assert_eq!(skip_code(&trigger), "HEADLESS_NOT_INSERTED");
        }
    }

    #[test]
    fn insert_decision_skips_unknown_non_video_and_disallowed_kinds() {
        let settings = auto_settings();
        let trigger = decide_insert(&settings, DiscChangeKind::Inserted, None, 'F', None);
        assert_eq!(skip_code(&trigger), "HEADLESS_UNKNOWN_KIND");

        let trigger = decide_insert(
            &settings,
            DiscChangeKind::Inserted,
            Some(DiscKind::AudioCd),
            'F',
            None,
        );
        assert_eq!(skip_code(&trigger), "HEADLESS_NON_VIDEO");

        let mut dvd_only = settings.clone();
        dvd_only.allowed_disc_kinds = vec!["dvd".to_string()];
        let trigger = decide_insert(
            &dvd_only,
            DiscChangeKind::Inserted,
            Some(DiscKind::UhdBluRay),
            'F',
            None,
        );
        assert_eq!(skip_code(&trigger), "HEADLESS_KIND_NOT_ALLOWED");

        let trigger = decide_insert(
            &settings,
            DiscChangeKind::Inserted,
            Some(DiscKind::Dvd),
            'F',
            Some("该光驱当前被「播放」占用"),
        );
        assert_eq!(skip_code(&trigger), "HEADLESS_BUSY");
    }

    #[test]
    fn insert_decision_uses_configured_delay() {
        let mut settings = auto_settings();
        settings.start_delay_seconds = 25;
        let trigger = decide_insert(
            &settings,
            DiscChangeKind::Inserted,
            Some(DiscKind::Dvd),
            'D',
            None,
        );
        assert_eq!(
            trigger,
            InsertTrigger::Proceed {
                delay: Duration::from_secs(25),
            }
        );
    }

    #[test]
    fn cd_insert_decision_defaults_off_and_requires_output_format() {
        let defaults = HeadlessSettings::default();
        let trigger = decide_cd_insert(
            &defaults,
            DiscChangeKind::Inserted,
            Some(DiscKind::AudioCd),
            'F',
            None,
        );
        assert_eq!(cd_skip_code(&trigger), "HEADLESS_DISABLED");

        let mut only_enabled = defaults.clone();
        only_enabled.enabled = true;
        let trigger = decide_cd_insert(
            &only_enabled,
            DiscChangeKind::Inserted,
            Some(DiscKind::AudioCd),
            'F',
            None,
        );
        assert_eq!(cd_skip_code(&trigger), "HEADLESS_CD_AUTO_OFF");

        let mut no_output = cd_settings();
        no_output.output_dir = String::new();
        let trigger = decide_cd_insert(
            &no_output,
            DiscChangeKind::Inserted,
            Some(DiscKind::AudioCd),
            'F',
            None,
        );
        assert_eq!(cd_skip_code(&trigger), "HEADLESS_OUTPUT_MISSING");

        let mut no_format = cd_settings();
        no_format.cd_whole_image = false;
        no_format.cd_split_tracks = false;
        let trigger = decide_cd_insert(
            &no_format,
            DiscChangeKind::Inserted,
            Some(DiscKind::AudioCd),
            'F',
            None,
        );
        assert_eq!(cd_skip_code(&trigger), "HEADLESS_CD_NO_OUTPUT_MODE");

        let trigger = decide_cd_insert(
            &cd_settings(),
            DiscChangeKind::Inserted,
            Some(DiscKind::AudioCd),
            'F',
            None,
        );
        assert!(trigger.is_proceed(), "{trigger:?}");
    }

    #[test]
    fn cd_insert_decision_never_touches_non_audio_or_non_insert_events() {
        let settings = cd_settings();
        for kind in [DiscChangeKind::Ejected, DiscChangeKind::Updated] {
            let trigger = decide_cd_insert(&settings, kind, Some(DiscKind::AudioCd), 'F', None);
            assert_eq!(cd_skip_code(&trigger), "HEADLESS_CD_NOT_INSERTED");
        }
        for kind in [
            DiscKind::BluRay,
            DiscKind::UhdBluRay,
            DiscKind::Dvd,
            DiscKind::Data,
        ] {
            let trigger =
                decide_cd_insert(&settings, DiscChangeKind::Inserted, Some(kind), 'F', None);
            assert_eq!(cd_skip_code(&trigger), "HEADLESS_CD_NOT_AUDIO");
        }
    }

    #[test]
    fn eject_policy_follows_success_failure_and_cd_switch() {
        let defaults = HeadlessSettings::default();
        assert!(decide_eject(
            &defaults,
            RunKind::Backup,
            RunOutcome::Success,
            true
        ));
        assert!(!decide_eject(
            &defaults,
            RunKind::Backup,
            RunOutcome::Failed,
            true
        ));
        assert!(!decide_eject(
            &defaults,
            RunKind::Cd,
            RunOutcome::Success,
            false
        ));
        assert!(decide_eject(
            &defaults,
            RunKind::Cd,
            RunOutcome::Success,
            true
        ));

        let mut always = defaults.clone();
        always.eject_on_failure = true;
        assert!(decide_eject(
            &always,
            RunKind::Backup,
            RunOutcome::Failed,
            true
        ));
        assert!(decide_eject(
            &always,
            RunKind::Cd,
            RunOutcome::Cancelled,
            false
        ));

        let mut no_video = defaults.clone();
        no_video.eject_on_complete = false;
        assert!(!decide_eject(
            &no_video,
            RunKind::Backup,
            RunOutcome::Success,
            true
        ));
        assert!(decide_eject(
            &no_video,
            RunKind::Cd,
            RunOutcome::Success,
            true
        ));
    }

    #[test]
    fn terminal_status_classification_covers_all_terminal_statuses() {
        assert_eq!(
            classify_job_outcome(true, "success", None),
            RunOutcome::Success
        );
        assert_eq!(
            classify_job_outcome(false, "cancelled", Some("MAKEMKV_CANCELLED")),
            RunOutcome::Cancelled
        );
        assert_eq!(
            classify_job_outcome(false, "failed", Some("MAKEMKV_STALLED")),
            RunOutcome::Failed
        );
        assert_eq!(classify_cd_outcome(true, None, None), RunOutcome::Success);
        assert_eq!(
            classify_cd_outcome(false, Some("CD_CANCELLED"), None),
            RunOutcome::Cancelled
        );
        assert_eq!(
            classify_cd_outcome(false, Some("CD_READ_ERRORS"), Some("cancelled")),
            RunOutcome::Cancelled
        );
        assert_eq!(
            classify_cd_outcome(false, Some("CD_READ_ERRORS"), Some("readError")),
            RunOutcome::Failed
        );
    }

    #[test]
    fn backup_destination_name_sanitizes_illegal_chars_and_falls_back() {
        assert_eq!(
            backup_destination_name(Some("My:Movie?"), DiscKind::BluRay, "2026-12-03T02:28:33Z"),
            "My_Movie__20261203-022833"
        );
        assert_eq!(
            backup_destination_name(None, DiscKind::UhdBluRay, "2026-12-03T02:28:33Z"),
            "UHD_20261203-022833"
        );
        assert!(backup_destination_name(Some("CON"), DiscKind::Dvd, "bad").starts_with("_CON_"));
        assert!(backup_destination_name(None, DiscKind::Dvd, "bad").ends_with(BACKUP_UNKNOWN_TIME));
    }

    #[test]
    fn backup_label_cap_matches_core_and_reserved_names_are_prefixed() {
        // 与 blushift_core::headless::staging 的 staging 标签上限保持一致（48 字符）。
        assert_eq!(BACKUP_LABEL_MAX_CHARS, 48);
        let long = "A".repeat(80);
        let sanitized = sanitize_backup_label(Some(&long)).expect("长标签应有安全名");
        assert_eq!(
            sanitized.chars().count(),
            BACKUP_LABEL_MAX_CHARS,
            "卷标必须截断到 48 字符"
        );

        // Windows 保留设备名（含点号扩展名/大小写变体）统一加 `_` 前缀。
        for reserved in ["CON", "con", "PRN", "AUX", "NUL", "COM1", "LPT9", "CON.txt"] {
            assert_eq!(
                sanitize_backup_label(Some(reserved)),
                Some(format!("_{reserved}")),
                "保留设备名必须前缀下划线：{reserved}"
            );
        }
        for allowed in ["COM0", "COM10", "LPT0", "LPT10", "CONSOLE", "CONTRACT"] {
            assert_eq!(
                sanitize_backup_label(Some(allowed)),
                Some(allowed.to_string()),
                "非保留名不得被改写：{allowed}"
            );
        }
    }

    #[test]
    fn reserve_staging_preserves_existing_paths_and_markers() {
        let root = TempDir::new("headless-staging-paths");
        let output = root.path().join("out");
        let incoming = incoming_root(&output);
        let base = "DISC_20261203-022833";
        std::fs::create_dir_all(&incoming).unwrap();
        let final_file = output.join(base);
        let staging_file = incoming.join(format!("{base}_2"));
        let existing_marker = incoming.join(format!(".{base}_3.reserve"));
        for path in [&final_file, &staging_file, &existing_marker] {
            std::fs::write(path, b"user content").unwrap();
        }

        let (name, reservation) = reserve_staging_name(&output, base, true).unwrap();
        assert_eq!(name, format!("{base}_4"));
        let own_marker = incoming.join(format!(".{name}.reserve"));
        assert!(own_marker.exists());
        drop(reservation);
        assert!(!own_marker.exists());
        assert_eq!(std::fs::read_dir(&incoming).unwrap().count(), 2);
        for path in [final_file, staging_file, existing_marker] {
            assert_eq!(std::fs::read(path).unwrap(), b"user content");
        }
    }

    #[test]
    fn two_unlabelled_backups_in_the_same_second_get_distinct_staging() {
        let root = TempDir::new("headless-concurrent-staging");
        let output = root.path().join("out");
        let start = std::sync::Barrier::new(2);
        let [(first, first_reservation), (second, second_reservation)] =
            std::thread::scope(|scope| {
                let workers = [('F', 1), ('G', 2)].map(|(drive, generation)| {
                    let mut plan = test_plan(drive, RunKind::Backup, generation);
                    plan.output_root = output.clone();
                    plan.disc_label = None;
                    plan.timestamp_iso = "2026-12-03T02:28:33Z".to_string();
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        let reservation = prepare_staging(&mut plan).unwrap();
                        (plan, reservation)
                    })
                });
                workers.map(|worker| worker.join().unwrap())
            });
        assert_ne!(first.staging, second.staging);
        assert_ne!(first.destination, second.destination);

        for (plan, reservation) in [(first, first_reservation), (second, second_reservation)] {
            let staging = plan.staging.as_ref().unwrap();
            // 模拟 MakeMKV backup：后端创建目标目录，向自己的 staging 写入产物。
            std::fs::create_dir(staging).unwrap();
            std::fs::write(staging.join("disc.txt"), plan.drive.to_string()).unwrap();
            let destination = finalize_video_staging(&plan).unwrap();
            assert_eq!(
                std::fs::read_to_string(destination.join("disc.txt")).unwrap(),
                plan.drive.to_string()
            );
            drop(reservation);
        }
        assert_eq!(
            std::fs::read_dir(incoming_root(&output)).unwrap().count(),
            0
        );
    }

    #[test]
    fn staging_name_exhaustion_keeps_existing_user_entries() {
        let root = TempDir::new("headless-staging-name-exhaustion");
        let incoming = incoming_root(root.path());
        std::fs::create_dir(&incoming).unwrap();
        let base = "BD_20261203-022833";
        std::fs::write(incoming.join(base), b"existing").unwrap();
        for index in 2..=BACKUP_NAME_MAX_ATTEMPTS {
            std::fs::create_dir(incoming.join(format!("{base}_{index}"))).unwrap();
        }
        let fallback = incoming.join(format!("{base}_fallback"));
        std::fs::write(&fallback, b"existing fallback").unwrap();
        assert!(reserve_staging_name(root.path(), base, true).is_err());
        assert_eq!(std::fs::read(incoming.join(base)).unwrap(), b"existing");
        assert_eq!(std::fs::read(fallback).unwrap(), b"existing fallback");
        assert_eq!(
            std::fs::read_dir(&incoming).unwrap().count(),
            BACKUP_NAME_MAX_ATTEMPTS as usize + 1
        );
    }

    #[test]
    fn staging_success_rename_and_collision_suffix() {
        let root = TempDir::new("headless-staging-move");
        let output = root.path().join("out");
        let staging = incoming_root(&output).join("Movie_20261203-022833");
        std::fs::create_dir_all(&staging).expect("创建 staging");
        std::fs::write(staging.join("BDMV"), b"video").expect("写产物");
        let destination = output.join("Movie_20261203-022833");
        std::fs::create_dir_all(&destination).expect("创建已有最终目录");
        std::fs::write(destination.join("keep.txt"), b"keep").expect("写已有文件");

        let (final_path, fallback) =
            move_staging_to_final(&staging, &destination).expect("转正成功");
        assert!(!fallback, "同卷应使用 rename");
        assert_eq!(
            final_path.file_name().and_then(|name| name.to_str()),
            Some("Movie_20261203-022833_2")
        );
        assert!(final_path.join("BDMV").exists());
        assert!(destination.join("keep.txt").exists(), "不得覆盖旧产物");
        assert!(!staging.exists());
    }

    #[test]
    fn quarantine_staging_moves_non_empty_and_removes_empty() {
        let root = TempDir::new("headless-staging-quarantine");
        let output = root.path().join("out");
        let staging = incoming_root(&output).join("Failed_20261203-022833");
        std::fs::create_dir_all(&staging).expect("创建 staging");
        std::fs::write(staging.join("partial.mkv"), b"partial").expect("写半成品");
        let failed = quarantine_staging(&output, &staging)
            .expect("隔离成功")
            .expect("应有失败产物");
        assert!(failed.starts_with(failed_root(&output)));
        assert!(failed.join("partial.mkv").exists());
        assert!(!staging.exists());

        let empty = incoming_root(&output).join("Empty_20261203-022833");
        std::fs::create_dir_all(&empty).expect("创建空 staging");
        assert_eq!(
            quarantine_staging(&output, &empty).expect("空目录清理成功"),
            None
        );
        assert!(!empty.exists());

        let foreign_file = incoming_root(&output).join("UnexpectedFile_20261203-022833");
        std::fs::write(&foreign_file, b"user content").unwrap();
        assert!(quarantine_staging(&output, &foreign_file).is_err());
        assert_eq!(std::fs::read(foreign_file).unwrap(), b"user content");
    }

    #[test]
    fn finalize_cd_staging_moves_album_into_dated_cd_dir() {
        let root = TempDir::new("headless-cd-finalize");
        let output = root.path().join("out");
        let mut plan = test_plan('F', RunKind::Cd, 1);
        plan.output_root = output.clone();
        plan.timestamp_iso = "2026-12-03T02:28:33Z".to_string();
        plan.staging = Some(incoming_root(&output).join("CD_20261203-022833"));
        let staging = plan.staging.clone().expect("staging");
        let album = staging.join("My Album");
        std::fs::create_dir_all(&album).expect("创建专辑目录");
        let audio = album.join("01.flac");
        std::fs::write(&audio, b"flac").expect("写 FLAC");

        let final_path = finalize_cd_staging(
            &plan,
            Some(&album.display().to_string()),
            Some("My Album"),
            &[cd_output("track", &audio, 4)],
        )
        .expect("CD 转正成功");
        assert!(final_path.ends_with(Path::new("CD").join("2026-12-03").join("My Album")));
        assert!(final_path.join("01.flac").exists());
        assert!(!staging.exists(), "空 staging 包装目录应删除");
    }

    #[test]
    fn finalize_cd_staging_accepts_a_flat_image_result() {
        let root = TempDir::new("headless-cd-flat");
        let mut plan = test_plan('F', RunKind::Cd, 1);
        plan.output_root = root.path().to_path_buf();
        let staging = incoming_root(&plan.output_root).join("flat");
        plan.staging = Some(staging.clone());
        std::fs::create_dir_all(&staging).unwrap();
        let audio = staging.join("album.flac");
        std::fs::write(&audio, b"flac").unwrap();

        let destination = finalize_cd_staging(
            &plan,
            Some(&staging.display().to_string()),
            None,
            &[cd_output("image", &audio, 4)],
        )
        .unwrap();
        assert_eq!(
            std::fs::read(destination.join("album.flac")).unwrap(),
            b"flac"
        );
        assert!(!staging.exists());
    }

    #[test]
    fn finalize_cd_staging_rejects_incomplete_or_misplaced_results() {
        let root = TempDir::new("headless-cd-invalid");
        let mut plan = test_plan('F', RunKind::Cd, 1);
        plan.output_root = root.path().to_path_buf();
        let staging = incoming_root(&plan.output_root).join("album");
        plan.staging = Some(staging.clone());
        std::fs::create_dir_all(&staging).unwrap();
        let audio = staging.join("01.flac");
        let empty = staging.join("02.flac");
        let log = staging.join("rip.log");
        let outside = root.path().join("outside.flac");
        std::fs::write(&audio, b"flac").unwrap();
        std::fs::write(&empty, b"").unwrap();
        std::fs::write(&log, b"log").unwrap();
        std::fs::write(&outside, b"flac").unwrap();

        for outputs in [
            vec![],
            vec![cd_output("log", &log, 3)],
            vec![cd_output("track", &staging.join("missing.flac"), 4)],
            vec![cd_output("track", &audio, 4), cd_output("track", &empty, 4)],
            vec![cd_output("track", &audio, 0)],
            vec![cd_output("track", &outside, 4)],
        ] {
            assert!(
                finalize_cd_staging(&plan, Some(&staging.display().to_string()), None, &outputs)
                    .is_err(),
                "{outputs:?}"
            );
            assert!(audio.is_file());
            assert!(!plan.output_root.join("CD").exists());
        }
    }

    #[test]
    fn shutdown_preserves_staging_even_if_a_terminal_poll_already_returned() {
        let root = TempDir::new("headless-shutdown-staging");
        let settings = HeadlessSettings {
            eject_on_complete: false,
            eject_on_failure: false,
            webhook_url: String::new(),
            ..HeadlessSettings::default()
        };
        for outcome in [RunOutcome::Success, RunOutcome::Cancelled] {
            let runtime = EngineRuntime::new();
            let state = &runtime.headless;
            let mut plan = test_plan('F', RunKind::Mkv, state.allocate_generation());
            plan.output_root = root.path().to_path_buf();
            let staging = incoming_root(&plan.output_root).join(outcome.as_str());
            let destination = plan.output_root.join("movie");
            plan.staging = Some(staging.clone());
            plan.destination = Some(destination.clone());
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::write(staging.join("movie.mkv"), b"video").unwrap();
            state.begin_manual(&plan, 1).unwrap();
            let job_id = "test-job";
            state.set_active_job(plan.generation, job_id.to_string());
            let terminal = TerminalInfo::new(outcome, "模拟后端终态".to_string());
            state.begin_shutdown();
            finish_terminal(
                &runtime,
                state,
                &settings,
                &plan,
                Some(job_id),
                terminal,
                Instant::now(),
            );
            assert!(staging.join("movie.mkv").is_file());
            assert!(!destination.exists());
            assert!(!failed_root(&plan.output_root).exists());
            let result = state.snapshot().last_result.unwrap();
            assert_eq!(result.outcome, "cancelled");
            assert!(result.destination.is_none());
        }
    }

    #[test]
    fn only_confirmed_backend_exit_allows_staging_cleanup() {
        let root = TempDir::new("headless-unconfirmed-staging");
        let mut plan = test_plan('F', RunKind::Backup, 1);
        plan.output_root = root.path().to_path_buf();
        let staging = incoming_root(&plan.output_root).join("album");
        plan.staging = Some(staging.clone());
        plan.destination = Some(plan.output_root.join("album"));
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("partial"), b"partial").unwrap();

        for outcome in [RunOutcome::Success, RunOutcome::Cancelled] {
            let mut terminal =
                TerminalInfo::new(outcome, String::new()).with_unconfirmed_exit(true);
            assert!(settle_staging(&plan, &mut terminal).is_none());
            assert!(!terminal.outcome.is_success());
            assert!(staging.join("partial").is_file());
            assert!(!failed_root(&plan.output_root).exists());
        }

        let mut terminal = TerminalInfo::new(RunOutcome::Cancelled, String::new());
        assert!(settle_staging(&plan, &mut terminal).is_none());
        assert_eq!(terminal.outcome, RunOutcome::Cancelled);
        assert!(!staging.exists());
        assert!(
            failed_root(&plan.output_root)
                .join("album")
                .join("partial")
                .is_file()
        );
    }

    #[test]
    fn required_free_bytes_uses_explicit_minimum_and_kind_defaults() {
        use blushift_core::headless::staging::{
            AUTO_BD_BYTES, AUTO_CD_BYTES, AUTO_DVD_BYTES, AUTO_UHD_BYTES,
        };
        assert_eq!(
            required_free_bytes(DiscKind::Dvd, RunKind::Backup, 25),
            25 * GB_BYTES
        );
        assert_eq!(
            required_free_bytes(DiscKind::AudioCd, RunKind::Cd, 0),
            AUTO_CD_BYTES
        );
        assert_eq!(
            required_free_bytes(DiscKind::Dvd, RunKind::Backup, 0),
            AUTO_DVD_BYTES
        );
        assert_eq!(
            required_free_bytes(DiscKind::BluRay, RunKind::Mkv, 0),
            AUTO_BD_BYTES
        );
        assert_eq!(
            required_free_bytes(DiscKind::UhdBluRay, RunKind::Backup, 0),
            AUTO_UHD_BYTES
        );
    }

    #[test]
    fn disk_space_threshold_comparison_is_inclusive_and_fail_open() {
        assert!(!disk_space_ok(Some(99), 100));
        assert!(disk_space_ok(Some(100), 100));
        assert!(disk_space_ok(Some(101), 100));
        assert!(disk_space_ok(None, 100), "无法读取时 fail-open");
    }

    #[test]
    fn all_mode_excludes_marked_titles_from_the_command_not_just_the_counter() {
        let titles = [
            (1, Some(7200), true),
            (3, Some(4000), false),
            (4, Some(10), false),
        ];
        assert_eq!(
            select_all_eligible_titles(&titles, 120),
            Ok((vec![3], false))
        );
        assert_eq!(
            select_all_eligible_titles(&titles[1..], 120),
            Ok((vec![3], true))
        );
        assert!(select_all_eligible_titles(&titles[..1], 0).is_err());
        assert!(select_all_eligible_titles(&titles, 5000).is_err());
        let unknown = [(1, Some(900), true), (2, None, false)];
        assert!(select_all_eligible_titles(&unknown, 120).is_err());
        assert_eq!(
            select_all_eligible_titles(&unknown, 0),
            Ok((vec![2], false))
        );
    }

    #[test]
    fn screenpass_detection_requires_twenty_clustered_long_titles() {
        let detect_screenpass_obfuscation = |durations: &[u64]| {
            blushift_core::headless::detect_screenpass(durations).map(|d| d.clustered_titles)
        };
        let nineteen = vec![3000u64; 19];
        assert_eq!(detect_screenpass_obfuscation(&nineteen), None);
        assert_eq!(detect_screenpass_obfuscation(&vec![3000u64; 20]), Some(20));
        let mut split = vec![3000u64; 10];
        split.extend(vec![9000u64; 10]);
        assert_eq!(detect_screenpass_obfuscation(&split), None);
        let mut clustered = vec![3000u64; 20];
        clustered.push(3100);
        assert_eq!(detect_screenpass_obfuscation(&clustered), Some(21));
        let short = vec![1200u64; 100];
        assert_eq!(detect_screenpass_obfuscation(&short), None);
    }

    #[test]
    fn select_main_feature_title_skips_fake_and_short_titles() {
        let titles = vec![
            (0, 7000, false),
            (1, 7200, false),
            (2, 9000, true),
            (3, 100, false),
        ];
        assert_eq!(select_main_feature_title(&titles, 120), Some(1));
        assert_eq!(select_main_feature_title(&titles, 7300), None);
        assert_eq!(
            select_main_feature_title(&[(5, 7000, false), (3, 7000, false)], 0),
            Some(3),
            "同长度取较小 id"
        );
        assert_eq!(select_main_feature_title(&[(1, 9000, true)], 0), None);
        assert_eq!(select_main_feature_title(&[(1, 0, false)], 0), None);
    }

    #[test]
    fn webhook_payload_matches_linux_v2_field_names() {
        let mut plan = test_plan('F', RunKind::Backup, 1);
        plan.disc_kind = DiscKind::BluRay;
        plan.disc_label = Some("My Disc".to_string());
        let result = HeadlessRunResultDto {
            job_id: Some("mkvbackup-1".to_string()),
            drive: "F".to_string(),
            mode: "backup".to_string(),
            origin: "insert".to_string(),
            outcome: "success".to_string(),
            message: "完成".to_string(),
            destination: Some("D:\\Rips\\My Disc_20261203-022833".to_string()),
            ejected: true,
            eject_error: None,
            finished_at: "2026-12-03T02:28:33Z".to_string(),
        };
        let payload = build_webhook_payload(&plan, &result, 321);
        assert_eq!(payload["event"], "headless_job_finished");
        assert_eq!(payload["drive"], "F:");
        assert_eq!(payload["discKind"], "blu_ray");
        assert_eq!(payload["label"], "My Disc");
        assert_eq!(payload["mode"], "backup");
        assert_eq!(payload["outcome"], "success");
        assert_eq!(payload["ejected"], true);
        assert_eq!(payload["elapsedSeconds"], 321);
        assert_eq!(payload["finishedAt"], "2026-12-03T02:28:33Z");
        assert!(payload["error"].is_null());

        let failed = HeadlessRunResultDto {
            outcome: "failed".to_string(),
            message: "boom".to_string(),
            ejected: false,
            destination: None,
            ..result
        };
        let payload = build_webhook_payload(&plan, &failed, 5);
        assert_eq!(payload["error"], "boom");
        assert!(payload["destination"].is_null());
    }

    #[test]
    fn webhook_url_redaction_hides_path_and_query() {
        assert_eq!(
            redact_webhook_url("https://example.test/hook?token=secret"),
            "https://example.test/<redacted>"
        );
        assert_eq!(
            redact_webhook_url("http://user:pass@host:8080/a/b"),
            "http://host:8080/<redacted>"
        );
        assert_eq!(redact_webhook_url("not-a-url"), "<invalid-url>");
    }

    #[test]
    fn multi_drive_pending_is_scoped_per_drive() {
        let state = HeadlessDaemonState::default();
        let f_gen = state.allocate_generation();
        let g_gen = state.allocate_generation();
        assert!(state.set_pending(f_gen, 'F', RunKind::Backup, 8, None));
        assert!(state.set_pending(g_gen, 'G', RunKind::Mkv, 8, None));
        let snapshot = state.snapshot();
        assert_eq!(snapshot.pending_drives.len(), 2);
        assert!(state.cancel_pending_for_drive('F'));
        assert!(!state.cancel_pending_for_drive('F'));
        let snapshot = state.snapshot();
        assert_eq!(snapshot.pending_drives.len(), 1);
        assert_eq!(snapshot.pending_drives[0].drive, "G");
        assert!(state.pending_is_current(g_gen));
        assert!(!state.pending_is_current(f_gen));
    }

    #[test]
    fn active_slots_queue_fifo_and_dequeue_refills() {
        let state = HeadlessDaemonState::default();
        let mut settings = HeadlessSettings::default();
        settings.max_concurrent = 1;

        let f_gen = state.allocate_generation();
        assert!(state.set_pending(f_gen, 'F', RunKind::Backup, 0, None));
        let f_plan = test_plan('F', RunKind::Backup, f_gen);
        assert_eq!(
            state.begin_active_or_enqueue(f_plan, settings.clone()),
            BeginOutcome::Started
        );

        let g_gen = state.allocate_generation();
        assert!(state.set_pending(g_gen, 'G', RunKind::Mkv, 0, None));
        let g_plan = test_plan('G', RunKind::Mkv, g_gen);
        assert_eq!(
            state.begin_active_or_enqueue(g_plan, settings.clone()),
            BeginOutcome::Queued
        );
        let snapshot = state.snapshot();
        assert_eq!(snapshot.active_runs.len(), 1);
        assert_eq!(snapshot.queued_drives.len(), 1);
        assert_eq!(snapshot.queued_drives[0].drive, "G");
        assert!(state.is_drive_queued('G'));

        assert_eq!(state.dequeue_ready(1).len(), 0, "活动槽位已满时不得补位");
        assert!(state.remove_active_for_test('F'));
        let ready = state.dequeue_ready(1);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].plan.drive, 'G');
        assert!(!state.is_drive_queued('G'));
        assert!(
            state
                .snapshot()
                .active_runs
                .iter()
                .any(|run| run.drive == "G")
        );
    }

    #[test]
    fn begin_active_or_enqueue_rejects_without_pending() {
        let state = HeadlessDaemonState::default();
        let plan = test_plan('F', RunKind::Backup, state.allocate_generation());
        assert_eq!(
            state.begin_active_or_enqueue(plan, HeadlessSettings::default()),
            BeginOutcome::Rejected
        );
    }

    #[test]
    fn manual_start_failure_preserves_the_automatic_plan() {
        let state = HeadlessDaemonState::default();
        let settings = HeadlessSettings {
            max_concurrent: 2,
            ..HeadlessSettings::default()
        };
        let auto_generation = state.allocate_generation();
        let mut automatic = test_plan('F', RunKind::Backup, auto_generation);
        automatic.origin = RunOrigin::Insert;
        assert!(state.set_pending(auto_generation, 'F', RunKind::Backup, 0, None));
        let manual = test_plan('F', RunKind::Mkv, state.allocate_generation());
        let other = test_plan('G', RunKind::Mkv, state.allocate_generation());
        state.begin_manual(&other, 1).unwrap();
        assert!(state.begin_manual(&manual, 1).is_err());
        assert!(state.pending_is_current(auto_generation));
        assert!(state.remove_active_for_test('G'));

        state.begin_manual(&manual, 2).unwrap();
        assert!(state.pending_is_current(auto_generation));
        assert_eq!(
            state.begin_active_or_enqueue(automatic, settings),
            BeginOutcome::Queued
        );
        assert!(state.dequeue_ready(2).is_empty());
        assert!(state.is_drive_queued('F'));
        let failure = run_result(
            &manual,
            None,
            RunOutcome::Failed,
            "模拟后端启动失败".to_string(),
            None,
            false,
            None,
        );
        assert!(state.finish_active(manual.generation, failure, None));
        let ready = state.dequeue_ready(2);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].plan.generation, auto_generation);
    }

    #[test]
    fn successful_manual_start_supersedes_only_its_own_automatic_work() {
        for queue_before_start in [false, true] {
            let state = HeadlessDaemonState::default();
            let settings = HeadlessSettings {
                max_concurrent: 2,
                ..HeadlessSettings::default()
            };
            let auto_generation = state.allocate_generation();
            let other_generation = state.allocate_generation();
            assert!(state.set_pending(auto_generation, 'F', RunKind::Backup, 0, None));
            assert!(state.set_pending(other_generation, 'G', RunKind::Backup, 30, None));
            let manual = test_plan('F', RunKind::Mkv, state.allocate_generation());
            state.begin_manual(&manual, 2).unwrap();
            if queue_before_start {
                let automatic = test_plan('F', RunKind::Backup, auto_generation);
                assert_eq!(
                    state.begin_active_or_enqueue(automatic, settings),
                    BeginOutcome::Queued
                );
            }
            state.set_active_job(manual.generation, "test-job".to_string());
            assert!(!state.pending_is_current(auto_generation));
            assert!(!state.is_drive_queued('F'));
            assert!(state.pending_is_current(other_generation));
        }
    }

    #[test]
    fn shutdown_returns_all_active_and_clears_pending_queue() {
        let state = HeadlessDaemonState::default();
        let (scan, _) = state.begin_startup_scan(Duration::ZERO).unwrap();
        let mut settings = HeadlessSettings::default();
        settings.max_concurrent = 2;

        for (drive, run) in [('F', RunKind::Backup), ('G', RunKind::Mkv)] {
            let generation = state.allocate_generation();
            assert!(state.set_pending(generation, drive, run, 0, None));
            let plan = test_plan(drive, run, generation);
            assert_eq!(
                state.begin_active_or_enqueue(plan, settings.clone()),
                BeginOutcome::Started
            );
        }
        let h_generation = state.allocate_generation();
        assert!(state.set_pending(h_generation, 'H', RunKind::Cd, 0, None));
        let h_plan = test_plan('H', RunKind::Cd, h_generation);
        assert_eq!(
            state.begin_active_or_enqueue(h_plan, settings),
            BeginOutcome::Queued
        );
        assert!(state.has_pending() || state.has_queued());

        let actives = state.begin_shutdown();
        assert_eq!(actives.len(), 2);
        assert!(!state.has_pending());
        assert!(!state.has_queued());
        assert!(state.is_shutdown());
        assert!(!state.startup_scan_allows(scan, None));
    }

    #[test]
    fn last_insert_clear_and_unresolved_marker_are_scoped_per_drive() {
        let state = HeadlessDaemonState::default();
        state.record_inserted('F', DiscKind::BluRay, None, "t1".to_string());
        state.record_inserted('G', DiscKind::Dvd, None, "t2".to_string());
        state.mark_unresolved_insert('F');
        state.clear_last_insert_for_drive('F');
        let last = state.last_insert().expect("G 的记录必须保留");
        assert_eq!(last.drive, 'G');
        assert!(state.take_unresolved_insert('F'));
        assert!(!state.take_unresolved_insert('F'));
    }

    #[test]
    fn manual_target_accepts_audio_cd_and_rejects_data_or_blank() {
        let state = HeadlessDaemonState::default();
        let no_ps3 = |_| None;
        assert!(resolve_manual_target(&state, None, no_ps3).is_err());
        state.record_inserted('F', DiscKind::AudioCd, None, "t".to_string());
        assert_eq!(
            resolve_manual_target(&state, None, no_ps3).expect("CD"),
            ('F', DiscKind::AudioCd)
        );
        state.record_inserted('G', DiscKind::Data, None, "t".to_string());
        assert!(resolve_manual_target(&state, Some("G"), no_ps3).is_err());
        state.record_inserted('H', DiscKind::BlankMedia, None, "t".to_string());
        assert!(resolve_manual_target(&state, Some("H"), no_ps3).is_err());
        assert!(resolve_manual_target(&state, Some("bad"), no_ps3).is_err());
    }

    #[test]
    fn manual_target_skips_confirmed_ps3_with_or_without_cached_kind() {
        let state = HeadlessDaemonState::default();
        let confirm_ps3 = |drive| {
            assert_eq!(drive, 'F');
            Some(Ps3Marker::DiscSfb)
        };
        let assert_skipped = |requested| {
            let error = resolve_manual_target(&state, requested, confirm_ps3).unwrap_err();
            assert!(error.starts_with("[HEADLESS_PS3_GAME_DISC]"));
            assert!(error.contains("PS3_DISC.SFB"));
        };
        assert_skipped(Some("F"));
        for cached_kind in [DiscKind::BluRay, DiscKind::Data, DiscKind::AudioCd] {
            state.record_inserted('F', cached_kind, None, "t".to_string());
            assert_skipped(None);
        }
    }

    #[test]
    fn inserted_game_disc_records_ps3_skip() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        let event = DiscChangeEvent::inserted('F', Some(DiscKind::Data), None, "t".to_string());
        dispatch_insert_event(&runtime, state, &auto_settings(), &event, |drive| {
            assert_eq!(drive, 'F');
            Some(Ps3Marker::GameDirectory)
        });
        let snapshot = state.snapshot();
        assert!(snapshot.events.iter().any(|event| {
            event.phase == "skipped"
                && event.message.contains(PS3_SKIP_CODE)
                && event.message.contains("PS3_GAME/")
        }));
        assert!(!state.has_pending() && !snapshot.active);
    }

    #[test]
    fn drive_letter_parser_is_strict() {
        assert_eq!(parse_headless_drive(" F: "), Some('F'));
        for invalid in ["FG", "", "F::", "sr36", "../sr10"] {
            assert_eq!(parse_headless_drive(invalid), None);
        }
        #[cfg(target_os = "linux")]
        {
            for (input, slot) in [
                ("1", '1'),
                ("f:", 'f'),
                ("sr10", 'a'),
                ("/dev/sr15", 'f'),
                ("SR35", 'z'),
            ] {
                assert_eq!(parse_headless_drive(input), Some(slot));
                assert_eq!(parse_headless_drive(&format_drive_id(slot)), Some(slot));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(parse_headless_drive("f"), Some('F'));
            assert_eq!(parse_headless_drive("1"), None);
            assert_eq!(parse_headless_drive("sr10"), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_slots_keep_the_same_identity_in_status_and_eject_cleanup() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        state.track_once();
        let settings = HeadlessSettings {
            max_concurrent: 1,
            ..HeadlessSettings::default()
        };
        let active = test_plan('b', RunKind::Mkv, state.allocate_generation());
        let queued = test_plan('a', RunKind::Cd, state.allocate_generation());
        let unrelated = state.allocate_generation();
        assert!(state.set_pending(active.generation, active.drive, active.run, 0, None));
        assert!(state.set_pending(queued.generation, queued.drive, queued.run, 0, None));
        assert!(state.set_pending(unrelated, 'A', RunKind::Backup, 30, None));
        assert!(
            state
                .snapshot()
                .pending_drives
                .iter()
                .any(|item| item.drive == "sr10")
        );
        state.record_inserted('a', DiscKind::AudioCd, None, String::new());
        state.mark_unresolved_insert('a');
        state.mark_unresolved_insert('A');
        assert_eq!(
            resolve_manual_target(state, Some("/dev/sr10"), |_| None).unwrap(),
            ('a', DiscKind::AudioCd)
        );

        assert_eq!(
            state.begin_active_or_enqueue(active.clone(), settings.clone()),
            BeginOutcome::Started
        );
        assert_eq!(
            state.begin_active_or_enqueue(queued, settings.clone()),
            BeginOutcome::Queued
        );
        let loaded = config::LoadedSettings {
            settings,
            path: PathBuf::new(),
            warning: None,
        };
        let status = super::super::status_dto(&loaded, state.snapshot());
        assert_eq!(status.drive.as_deref(), Some("sr11"));
        assert_eq!(status.active_runs[0].drive, "sr11");
        assert_eq!(status.last_insert.unwrap().drive, "sr10");
        assert_eq!(status.queued_drives[0].drive, "sr10");
        assert!(state.is_drive_queued('a'));
        assert!(state.active_info_for_drive('b').is_some());
        assert!(!state.once_progress(false).is_complete());

        on_disc_ejected(&runtime, &DiscChangeEvent::ejected('a', String::new()));
        assert!(!state.is_drive_queued('a'));
        assert!(state.last_insert().is_none());
        assert!(!state.take_unresolved_insert('a'));
        assert!(state.take_unresolved_insert('A'));
        assert!(state.pending_is_current(unrelated));
        assert!(!state.cancel_requested(active.generation));
        let cancelled = state.once_progress(false).results;
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].drive, "sr10");
        assert_eq!(cancelled[0].outcome, "cancelled");

        on_disc_ejected(&runtime, &DiscChangeEvent::ejected('b', String::new()));
        assert!(state.cancel_requested(active.generation));
        let result = run_result(
            &active,
            None,
            RunOutcome::Cancelled,
            String::new(),
            None,
            false,
            None,
        );
        assert!(state.finish_active(active.generation, result, None));
        let snapshot = state.snapshot();
        assert_eq!(snapshot.last_result.unwrap().drive, "sr11");
        assert_eq!(snapshot.events[0].drive.as_deref(), Some("sr11"));
    }

    #[test]
    fn startup_scan_is_disabled_by_default_and_requires_both_switches() {
        let mut settings = HeadlessSettings::default();
        assert!(startup_scan_disabled_reason(&settings).is_some());
        settings.process_existing_on_launch = true;
        assert!(startup_scan_disabled_reason(&settings).is_some());
        settings.enabled = true;
        assert_eq!(startup_scan_disabled_reason(&settings), None);
        assert_eq!(startup_scan_delay(&settings), Duration::from_secs(8));
    }

    #[test]
    fn startup_countdown_is_visible_and_cancellable_before_any_probe() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        let (scan, deadline) = state.begin_startup_scan(Duration::from_secs(600)).unwrap();
        let snapshot = state.snapshot();
        assert_eq!(snapshot.phase, "waiting");
        assert!(
            snapshot
                .pending_delay_seconds
                .is_some_and(|seconds| (1..=600).contains(&seconds))
        );
        assert!(snapshot.pending_drives.is_empty());

        cancel_work(&runtime, None).unwrap();
        assert!(!wait_for_startup_scan_delay(
            state,
            scan,
            deadline.min(Instant::now())
        ));
        assert_eq!(state.snapshot().pending_delay_seconds, None);
        let generation = state.allocate_generation();
        assert!(!state.set_pending(generation, 'F', RunKind::Backup, 0, Some(scan)));
        assert!(!state.has_pending() && !state.has_queued());
        assert!(
            cancel_work(&runtime, None)
                .unwrap_err()
                .starts_with("[HEADLESS_NO_ACTIVE_JOB]")
        );
    }

    #[test]
    fn startup_scoped_cancel_keeps_other_drives_and_ordinary_insert_runs() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        let (scan, _) = state.begin_startup_scan(Duration::ZERO).unwrap();
        cancel_work(&runtime, Some('F')).unwrap();

        let f = state.allocate_generation();
        let g = state.allocate_generation();
        assert!(!state.set_pending(f, 'F', RunKind::Backup, 0, Some(scan)));
        assert!(state.set_pending(g, 'G', RunKind::Backup, 0, Some(scan)));
        assert!(state.set_pending(f, 'F', RunKind::Backup, 0, None));
        state.finish_startup_scan(scan);

        let mut settings = auto_settings();
        settings.max_concurrent = 2;
        for (drive, generation) in [('F', f), ('G', g)] {
            assert_eq!(
                state.begin_active_or_enqueue(
                    test_plan(drive, RunKind::Backup, generation),
                    settings.clone(),
                ),
                BeginOutcome::Started
            );
        }
        assert_eq!(state.snapshot().active_runs.len(), 2);
        cancel_work(&runtime, Some('F')).unwrap();
        assert!(state.cancel_requested(f));
        assert!(!state.cancel_requested(g));
    }

    #[test]
    fn cancelling_during_mock_probe_releases_lease_and_never_schedules_scanned_disc() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        let (scan, _) = state.begin_startup_scan(Duration::ZERO).unwrap();
        let leases = DriveLeaseManager::new();
        let mut probes = Vec::new();
        let result = scan_existing_drives(
            state,
            &auto_settings(),
            ScanMode::Startup(scan),
            vec!['F', 'G'],
            |drive| {
                probes.push(drive);
                let _probe = leases
                    .acquire(drive, LeaseKind::Probe, LeasePolicy::reject())
                    .unwrap();
                cancel_work(&runtime, None).unwrap();
                Ok(DiscInfo::new(drive, DiscKind::BluRay).into())
            },
            |_, _, _, _| panic!("已取消的扫描不应登记任务"),
        );
        assert_eq!(probes, ['F']);
        assert_eq!(result.drives.len(), 1);
        assert_eq!(result.scheduled, 0);
        assert!(matches!(
            result.drives[0].decision,
            StartupDecision::Skip {
                code: "HEADLESS_CANCELLED",
                ..
            }
        ));
        assert!(leases.owner('F').is_none());
        assert!(!state.has_pending() && !state.has_queued());
        assert!(!state.snapshot().active);
    }

    #[test]
    fn cancelling_queued_startup_drive_prevents_slot_refill() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        let (scan, _) = state.begin_startup_scan(Duration::ZERO).unwrap();
        let mut settings = auto_settings();
        settings.max_concurrent = 1;
        for (drive, expected) in [('F', BeginOutcome::Started), ('G', BeginOutcome::Queued)] {
            let generation = state.allocate_generation();
            assert!(state.set_pending(generation, drive, RunKind::Backup, 0, Some(scan)));
            assert_eq!(
                state.begin_active_or_enqueue(
                    test_plan(drive, RunKind::Backup, generation),
                    settings.clone(),
                ),
                expected
            );
        }
        cancel_work(&runtime, Some('G')).unwrap();
        assert_eq!(state.snapshot().active_runs[0].drive, "F");
        assert!(!state.has_queued());
        assert!(state.remove_active_for_test('F'));
        assert!(state.dequeue_ready(1).is_empty());
    }

    #[test]
    fn startup_decision_handles_all_disc_kinds() {
        let mut settings = auto_settings();
        settings.cd_enabled = true;
        let cd = DiscInfo::new('F', DiscKind::AudioCd).into();
        assert!(matches!(
            decide_startup_disc(&settings, &cd, None),
            StartupDecision::Proceed {
                run: RunKind::Cd,
                ..
            }
        ));
        let video = DiscInfo::new('G', DiscKind::UhdBluRay)
            .with_label("Movie")
            .into();
        assert!(matches!(
            decide_startup_disc(&settings, &video, None),
            StartupDecision::Proceed {
                run: RunKind::Backup,
                ..
            }
        ));
        let data = DiscInfo::new('H', DiscKind::Data).into();
        assert!(matches!(
            decide_startup_disc(&settings, &data, None),
            StartupDecision::Ignore { .. }
        ));
        let busy = decide_startup_disc(&settings, &video, Some("busy"));
        assert!(matches!(
            busy,
            StartupDecision::Skip {
                code: "HEADLESS_BUSY",
                ..
            }
        ));
    }

    #[test]
    fn scans_skip_confirmed_ps3_before_toc_or_scheduling() {
        let leases = DriveLeaseManager::new();
        let state = HeadlessDaemonState::default();
        let (startup, _) = state.begin_startup_scan(Duration::ZERO).unwrap();
        for mode in [
            ScanMode::Preview,
            ScanMode::Once,
            ScanMode::Startup(startup),
        ] {
            let report = scan_existing_drives(
                &state,
                &auto_settings(),
                mode,
                vec!['F'],
                |drive| {
                    probe_startup_drive(
                        &leases,
                        drive,
                        |drive| StartupDisc {
                            ps3: Some(Ps3Marker::GameDirectory),
                            ..DiscInfo::new(drive, DiscKind::Data).into()
                        },
                        |_| panic!("已确认的游戏盘无需复核 TOC"),
                    )
                },
                |_, _, _, _| panic!("游戏盘不应登记抓取任务"),
            );
            assert_eq!(report.scheduled, 0);
            assert!(matches!(
                &report.drives[0].decision,
                StartupDecision::Skip { code: PS3_SKIP_CODE, reason }
                    if reason.contains("PS3_GAME/")
            ));
            assert!(leases.owner('F').is_none());
        }
    }

    #[test]
    fn once_preview_and_execution_share_toc_decisions_and_skip_busy_drives() {
        let state = HeadlessDaemonState::default();
        let leases = DriveLeaseManager::new();
        let _busy = leases
            .acquire('G', LeaseKind::Playback, LeasePolicy::reject())
            .unwrap();
        let mut settings = cd_settings();
        settings.start_delay_seconds = 25;
        assert!(!settings.process_existing_on_launch);

        for mode in [ScanMode::Preview, ScanMode::Once] {
            let mut classifications = Vec::new();
            let mut toc_reads = Vec::new();
            let mut scheduled = Vec::new();
            let report = scan_existing_drives(
                &state,
                &settings,
                mode,
                vec!['H', 'G', 'D'],
                |drive| {
                    probe_startup_drive(
                        &leases,
                        drive,
                        |drive| {
                            assert_eq!(leases.owner(drive).unwrap().kind(), LeaseKind::Probe);
                            classifications.push(drive);
                            DiscInfo::new(drive, DiscKind::Data)
                                .with_label(" AUDIO ")
                                .with_size(Some(1234))
                                .with_detail("CDFS 卷信息")
                                .into()
                        },
                        |drive| {
                            assert_eq!(leases.owner(drive).unwrap().kind(), LeaseKind::Probe);
                            toc_reads.push(drive);
                            if drive == 'H' {
                                Ok((12, "READ_TOC_EX(Format 0)"))
                            } else {
                                Err("模拟 TOC 失败".to_string())
                            }
                        },
                    )
                },
                |disc, run, cd, _| {
                    assert!(leases.owner(disc.drive).is_none());
                    assert!(cd.is_some());
                    scheduled.push((disc.drive, run));
                    true
                },
            );
            assert_eq!(classifications, ['H', 'D']);
            assert_eq!(toc_reads, ['H', 'D']);
            let [audio, busy, data] = report.drives.as_slice() else {
                panic!("缺少扫描结果");
            };
            assert_eq!(audio.disc.kind, DiscKind::AudioCd);
            assert_eq!(audio.disc.label.as_deref(), Some("AUDIO"));
            assert_eq!(audio.disc.size_bytes, Some(1234));
            assert!(audio.disc.detail.contains("CDFS") && audio.disc.detail.contains("12"));
            assert!(audio.disc.detection.contains("READ_TOC_EX"));
            assert!(matches!(
                audio.decision,
                StartupDecision::Proceed {
                    run: RunKind::Cd,
                    ..
                }
            ));
            assert!(matches!(
                busy.decision,
                StartupDecision::Skip {
                    code: "HEADLESS_BUSY",
                    ..
                }
            ));
            assert!(busy.disc.detail.contains("[DRIVE_BUSY]"));
            assert!(data.disc.detail.contains("模拟 TOC 失败"));
            assert!(matches!(
                data.decision,
                StartupDecision::Ignore {
                    code: "HEADLESS_NON_VIDEO",
                    ..
                }
            ));
            if mode == ScanMode::Once {
                assert_eq!(report.scheduled, 1);
                assert_eq!(scheduled, [('H', RunKind::Cd)]);
            } else {
                assert_eq!(report.scheduled, 0);
                assert!(scheduled.is_empty());
            }
        }
    }

    #[test]
    fn once_progress_keeps_early_failure_and_waits_for_queue_and_webhook() {
        let state = HeadlessDaemonState::default();
        state.track_once();
        let mut settings = auto_settings();
        settings.max_concurrent = 1;
        let f = state.allocate_generation();
        let g = state.allocate_generation();
        let h = state.allocate_generation();
        for (drive, generation) in [('F', f), ('G', g), ('H', h)] {
            assert!(state.set_pending(generation, drive, RunKind::Backup, 0, None));
        }
        let first = test_plan('F', RunKind::Backup, f);
        let next = test_plan('G', RunKind::Backup, g);
        assert_eq!(
            state.begin_active_or_enqueue(first.clone(), settings.clone()),
            BeginOutcome::Started
        );
        assert_eq!(
            state.begin_active_or_enqueue(next.clone(), settings),
            BeginOutcome::Queued
        );
        state.fail_pending(h, "[HEADLESS_START_FAILED] 模拟线程启动失败".to_string());
        let (completion, receipt) = mpsc::channel();
        let failed = run_result(
            &first,
            None,
            RunOutcome::Failed,
            "模拟预检失败".to_string(),
            None,
            false,
            None,
        );
        assert!(state.finish_active(f, failed.clone(), Some(receipt)));
        assert!(!state.finish_active(f, failed, None));
        assert!(!state.snapshot().active);
        assert!(!state.once_progress(false).is_complete());
        assert!(state.once_webhooks_pending());

        assert_eq!(state.dequeue_ready(1)[0].plan.generation, g);
        state.set_active_job(g, "fake-job-id".to_string());
        let success = run_result(
            &next,
            Some("fake-job-id"),
            RunOutcome::Success,
            "完成".to_string(),
            None,
            false,
            None,
        );
        assert!(state.finish_active(g, success, None));
        let progress = state.once_progress(false);
        assert!(progress.is_complete());
        assert_eq!(progress.scheduled, 3);
        assert_eq!(progress.started, 1);
        assert_eq!(progress.results[0].outcome, "failed");
        assert_eq!(progress.results[1].outcome, "success");
        assert!(progress.results[2].message.contains("模拟线程启动失败"));
        assert_eq!(progress.last_result.unwrap().outcome, "success");
        assert!(state.once_webhooks_pending());
        drop(completion);
        assert!(!state.once_webhooks_pending());
    }

    #[test]
    fn once_queue_dispatches_to_terminal_preflight_without_a_device() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        state.track_once();
        let settings = HeadlessSettings {
            max_concurrent: 1,
            eject_on_failure: false,
            ..HeadlessSettings::default()
        };
        let [active, queued] = ['F', 'G'].map(|drive| {
            let generation = state.allocate_generation();
            assert!(state.set_pending(generation, drive, RunKind::Backup, 0, None));
            let mut plan = test_plan(drive, RunKind::Backup, generation);
            plan.output_root.clear();
            plan
        });
        assert_eq!(
            state.begin_active_or_enqueue(active.clone(), settings.clone()),
            BeginOutcome::Started
        );
        assert_eq!(
            state.begin_active_or_enqueue(queued, settings.clone()),
            BeginOutcome::Queued
        );

        run_plan(&runtime, state, &settings, active, |_| None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let progress = state.once_progress(false);
            if progress.is_complete() {
                assert_eq!(progress.started, 0);
                assert_eq!(progress.results.len(), 2);
                assert!(progress.results.iter().all(|result| {
                    result.outcome == "failed"
                        && result.message.contains("[HEADLESS_OUTPUT_MISSING]")
                }));
                break;
            }
            assert!(Instant::now() < deadline, "队列补位未产生终态");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn late_ps3_marker_releases_scheduled_video_without_starting_it() {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        state.track_once();
        let temp = TempDir::new("ps3-before-start");
        let generation = state.allocate_generation();
        let mut plan = test_plan('F', RunKind::Backup, generation);
        plan.output_root = temp.path().join("file");
        // 即使预检回归，此输出路径也无法准备 staging 或启动后端。
        std::fs::write(&plan.output_root, b"").unwrap();
        let settings = auto_settings();
        assert!(state.set_pending(generation, plan.drive, plan.run, 0, None));
        assert_eq!(
            state.begin_active_or_enqueue(plan.clone(), settings.clone()),
            BeginOutcome::Started
        );

        run_plan(&runtime, state, &settings, plan, |_| {
            Some(Ps3Marker::DiscSfb)
        })
        .unwrap();
        let result = state.snapshot().last_result.unwrap();
        assert_eq!(result.outcome, "cancelled");
        assert!(result.message.contains("PS3_DISC.SFB"));
        assert!(result.job_id.is_none());
        assert!(!result.ejected);
        assert!(state.once_progress(false).is_complete());
    }

    #[test]
    fn once_progress_reports_a_cancelled_pending_job_and_an_interrupted_active_job() {
        let state = HeadlessDaemonState::default();
        state.track_once();
        let active = state.allocate_generation();
        let pending = state.allocate_generation();
        assert!(state.set_pending(active, 'F', RunKind::Backup, 0, None));
        assert!(state.set_pending(pending, 'G', RunKind::Backup, 0, None));
        assert_eq!(
            state.begin_active_or_enqueue(test_plan('F', RunKind::Backup, active), auto_settings()),
            BeginOutcome::Started
        );
        state.set_active_job(active, "fake-job-id".to_string());
        assert!(state.cancel_pending_for_drive('G'));
        let progress = state.once_progress(false);
        assert!(!progress.is_complete());
        assert_eq!(progress.results[0].outcome, "cancelled");

        let interrupted = state.once_progress(true);
        assert!(interrupted.is_complete());
        assert!(
            interrupted
                .results
                .iter()
                .all(|result| result.outcome == "cancelled")
        );
        assert_eq!(interrupted.started, 1);
        assert_eq!(
            interrupted.results[0].job_id.as_deref(),
            Some("fake-job-id")
        );
    }
}
