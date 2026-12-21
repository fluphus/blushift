//! Unified Headless V2：Headless 自动抓取守护
//!（插盘 → 延迟 → 备份/MKV/CD 抓轨 → 原子转正 → 完成弹仓/Webhook）。
//!
//! 范围（V2）：
//! - 视频盘：BD / DVD / UHD，按 `mode`（`backup` / `mkv`）与 `mkvScope`（`all` / `main` / `smart`）
//!   自动抓取；`backup` 默认 `--decrypt`；
//! - Audio CD：`cdEnabled` 打开时按 `cdAudioMode`（`perfect` / `master`）自动 CD 抓轨，
//!   可选 MusicBrainz DiscID 元数据（`cdAutoMetadata`）；
//! - 多光驱并发：`pending`（每盘延迟计数）/ `queue`（FIFO 排队）/ `active`（最多
//!   `maxConcurrent` 个并行任务）；任一任务结束立即从队列补位；
//! - `processExistingOnLaunch=true` 时启动扫描**所有**可处理光驱（不是只处理第一张）；
//! - 触发来自 `disc://event` 的 `Inserted`；插入时类型未识别的慢挂载盘第一次补全类型时
//!   补发一次触发；`Ejected` 只清理该光驱的状态/任务，绝不影响其它光驱；
//! - 原子 staging（媒体服务器安全）：所有产物先写 `<outputDir>/_incoming/`，成功后
//!   rename 到最终目录；失败/取消移到 `<outputDir>/_failed/`（空目录删除）；
//! - 真实任务启动前做磁盘空间预检（`[HEADLESS_DISK_SPACE_LOW]`）；
//! - 可选 Webhook（`webhookUrl`）在终态发送，失败只记录；
//! - 所有错误只写入状态/事件/全局日志，不 panic、不弹窗。
//!
//! Headless 设置持久化见 [`config`]（`%LOCALAPPDATA%\Blushift\headless-settings.json`），弹仓实现见
//! [`eject`]，触发决策与运行时监视见 [`controller`]。
//!
//! 线程模型：watcher 回调只做「读设置 + 决策 + 登记等待」；后台线程负责延迟等待、占用活动
//! 槽位/排队、启动抓取、轮询既有 status 命令直到终态、按策略弹仓/发 Webhook。状态由
//! [`crate::runtime::EngineRuntime`] 的进程级 [`HeadlessDaemonState`] 保存（一把短锁；不持锁
//! 访问设备/不持锁调用命令）。
//!
//! 零 GUI 依赖：触发入口统一接收 `&Arc<EngineRuntime>`，桌面 shell 适配层负责事件转发。

// Headless V2 设置模型/读写入口公开给桌面 shell（桌面 crate 需要构造
// `HeadlessSettings` 并调用 `headless_settings_set`）与 WebUI；内部实现仍是 crate 私有。
pub mod config;
pub(crate) mod controller;
pub(crate) mod eject;
mod mkv;
pub(crate) use mkv::smart_ids;
mod policy;
use self::policy::PolicyActions;
mod review;

pub use review::HeadlessReviewDto;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use crate::commands::{format_drive_display, format_drive_id};
use crate::deps::env::ProbeEnv;
use crate::disc::DiscKind;
use crate::disc::watcher::DiscChangeEvent;
use crate::drive_lease::normalize_drive;
use crate::logging;
use crate::runtime::EngineRuntime;

use config::HeadlessSettings;

/// 最近事件最多保留条数（状态卡展示；旧事件丢弃，避免内存无界增长）。
const MAX_EVENTS: usize = 40;
/// 任务终态轮询间隔（既有 `makemkv_*_status` 只读内存，调用很廉价）。
const JOB_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 测试临时目录（仅 `cfg(test)`）：放在 `<crate>/target/test-tmp`（工作区内可写），
/// `Drop` 时递归清理。
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 进程内唯一测试目录；`Drop` 时递归删除。
    pub(crate) struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        /// 创建 `<crate>/target/test-tmp/headless-daemon/<label>-<pid>-<seq>`。
        pub(crate) fn new(label: &str) -> Self {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("test-tmp")
                .join("headless-daemon")
                .join(format!("{label}-{}-{sequence}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path)
                .expect("创建 Headless 测试临时目录失败（检查 <crate>/target/test-tmp 写权限）");
            Self { path }
        }

        /// 临时目录根。
        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IPC DTO
// ─────────────────────────────────────────────────────────────────────────────

/// 最近一次插盘记录（供「立即试运行」定位目标光驱；watcher 每次 Inserted 都更新）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastInsert {
    pub drive: char,
    pub kind: DiscKind,
    pub label: Option<String>,
    pub at: String,
}

/// 运行来源：插盘自动触发 / 手动「立即试运行」/ 应用启动扫描。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunOrigin {
    /// `disc://event` 的 Inserted 自动触发。
    Insert,
    /// 高级页「立即试运行」显式触发。
    Manual,
    /// 应用启动完成后扫描「启动前已放入」的盘（`processExistingOnLaunch=true`）。
    Startup,
}

impl RunOrigin {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Manual => "manual",
            Self::Startup => "startup",
        }
    }
}

/// 运行时任务种类：视频整盘备份 / 视频 MKV 抓取 / Audio CD 抓轨。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunKind {
    /// MakeMKV `backup`（整盘备份）。
    Backup,
    /// MakeMKV `mkv`（全部、最长正片、智能推荐或人工选片）。
    Mkv,
    /// cyanrip CD 抓轨（仅 Audio CD；默认关闭）。
    Cd,
}

impl RunKind {
    /// 稳定字符串（状态/结果 DTO 共用）。
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Mkv => "mkv",
            Self::Cd => "cd",
        }
    }

    /// 中文标签（状态/日志/界面用）。
    pub(crate) fn label_zh(self) -> &'static str {
        match self {
            Self::Backup => "整盘备份",
            Self::Mkv => "MKV 抓取",
            Self::Cd => "CD 自动抓轨",
        }
    }

    /// 触发/等待文案里使用的介质描述。
    pub(crate) fn disc_label(self) -> &'static str {
        match self {
            Self::Cd => "Audio CD",
            Self::Backup | Self::Mkv => "视频盘",
        }
    }

    /// 设置里的视频模式 → 运行时任务种类。
    pub(crate) fn from_headless(mode: config::HeadlessMode) -> Self {
        match mode {
            config::HeadlessMode::Backup => Self::Backup,
            config::HeadlessMode::Mkv => Self::Mkv,
        }
    }
}

/// Headless 最近事件（状态卡「最近事件」列表；最新在前）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessEventDto {
    /// 事件时间（UTC ISO-8601）。
    pub at: String,
    /// 级别：`info` / `warn` / `error`。
    pub level: String,
    /// 阶段：`waiting` / `queued` / `starting` / `running` / `cancelling` / `completed` /
    /// `failed` / `cancelled` / `skipped` / `ejected` / `ejectFailed`。
    pub phase: String,
    /// 中文说明（可直接展示）。
    pub message: String,
    /// 相关光驱盘符（无则 `null`）。
    pub drive: Option<String>,
    /// 相关 MakeMKV 任务 id（无则 `null`）。
    pub job_id: Option<String>,
}

/// 最近一次 Headless 运行结果（成功/失败/取消都记录）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessRunResultDto {
    /// MakeMKV 任务 id（启动失败为 `null`）。
    pub job_id: Option<String>,
    /// 光驱盘符（大写字母）。
    pub drive: String,
    /// 任务种类：`backup` / `mkv` / `cd`。
    pub mode: String,
    /// 来源：`insert` / `manual` / `startup`。
    pub origin: String,
    /// 结果：`success` / `failed` / `cancelled` / `skipped`（单轮需要选片）。
    pub outcome: String,
    /// 中文说明（可直接展示）。
    pub message: String,
    /// 成功后的**最终**输出位置（staging 转正后的路径；失败/取消为 `null`）。
    pub destination: Option<String>,
    /// 是否成功调用弹仓。
    pub ejected: bool,
    /// 弹仓失败原因（只记录；不影响抓取产物/任务成功判定）。
    pub eject_error: Option<String>,
    /// 结束时间（UTC ISO-8601）。
    pub finished_at: String,
}

/// 活动任务摘要（V2 多光驱；`HeadlessStatusDto.activeRuns`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessActiveRunDto {
    /// 光驱盘符（大写字母）。
    pub drive: String,
    /// 任务种类：`backup` / `mkv` / `cd`。
    pub mode: String,
    /// 任务 id（启动中为 `null`）。
    pub job_id: Option<String>,
    /// 计划/实际输出位置（staging 或最终目录；无则 `null`）。
    pub destination: Option<String>,
    /// 阶段（`starting` / `running` / `cancelling`）。
    pub phase: String,
    /// 进度百分比（0..=100）。
    pub percent: f64,
    /// 阶段说明。
    pub message: String,
}

/// FIFO 排队中的光驱（V2 多光驱；`HeadlessStatusDto.queuedDrives`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessQueuedDriveDto {
    /// 光驱盘符（大写字母）。
    pub drive: String,
    /// 任务种类：`backup` / `mkv` / `cd`。
    pub mode: String,
    /// 盘类型稳定标识（`dvd` / `blu_ray` / `uhd_blu_ray` / `audio_cd`）。
    pub disc_kind: String,
    /// 卷标（无则 `null`）。
    pub label: Option<String>,
}

/// 延迟等待中的光驱（V2 每盘独立倒计时；`HeadlessStatusDto.pendingDrives`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessPendingDriveDto {
    /// 光驱盘符（大写字母）。
    pub drive: String,
    /// 任务种类：`backup` / `mkv` / `cd`。
    pub mode: String,
    /// 剩余秒数（向上取整）。
    pub remaining_seconds: u32,
}

/// Runtime state of the insertion trigger. Saving settings cannot override
/// a WebUI-only launch or repair a watcher that failed to start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TriggerState {
    #[default]
    Disabled,
    Ready,
    Unavailable,
}

/// `headless_settings_get` / `headless_settings_set` / `headless_status` /
/// `headless_run_now` / `headless_cancel` 共用的状态载荷。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessStatusDto {
    pub trigger_state: TriggerState,
    /// 当前生效设置（已规范化）。
    pub settings: HeadlessSettings,
    /// 客户端可在保存时带回，拒绝覆盖更新的设置。
    pub settings_revision: String,
    /// 设置文件绝对路径（展示/排障用）。
    pub settings_path: String,
    /// 设置读取/修复警告（`null` = 无）。
    pub warning: Option<String>,
    /// 顶层阶段：`idle` / `waiting` / `queued` / `starting` / `running` / `cancelling` /
    /// `completed` / `failed` / `cancelled` / `skipped` / `review`。
    pub phase: String,
    /// 阶段说明（可直接展示；多任务时为汇总）。
    pub message: String,
    /// 是否有真实任务在运行（`waiting`/`queued` 阶段为 `false`）。
    pub active: bool,
    /// 最近到期的等待剩余秒数，包含启动扫描（`null` = 无等待）。
    pub pending_delay_seconds: Option<u32>,
    /// 代表性光驱（活动 > 等待 > 排队）。
    pub drive: Option<String>,
    /// 代表性任务种类（`backup` / `mkv` / `cd`）。
    pub mode: Option<String>,
    /// 代表性 MakeMKV 任务 id（启动完成后才有）。
    pub job_id: Option<String>,
    /// 代表性输出位置（最终目录；staging 阶段可能为计划目录）。
    pub destination: Option<String>,
    /// 最近一次错误（任务失败/启动失败/弹仓失败；成功且无异常为 `null`）。
    pub last_error: Option<String>,
    /// 最近一次运行结果。
    pub last_result: Option<HeadlessRunResultDto>,
    /// 最近一次插盘记录（供「立即试运行」定位目标光驱）。
    pub last_insert: Option<HeadlessDiscDto>,
    /// 最近事件（最新在前，最多 [`MAX_EVENTS`] 条）。
    pub events: Vec<HeadlessEventDto>,
    /// V2：所有活动任务（按盘符排序）。
    pub active_runs: Vec<HeadlessActiveRunDto>,
    /// V2：FIFO 排队中的光驱。
    pub queued_drives: Vec<HeadlessQueuedDriveDto>,
    /// V2：每盘延迟倒计时。
    pub pending_drives: Vec<HeadlessPendingDriveDto>,
    /// 等待人工选片的光驱，按槽位排序。等待期间不占用并发槽或设备租约。
    pub reviews: Vec<HeadlessReviewDto>,
}

/// 最近一次插盘记录（IPC 展示用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessDiscDto {
    /// 光驱盘符（大写字母）。
    pub drive: String,
    /// 盘类型稳定标识（`dvd` / `blu_ray` / `uhd_blu_ray` / `audio_cd` / …）。
    pub disc_kind: String,
    /// 盘类型中文标签。
    pub disc_kind_label: String,
    /// 卷标（无则 `null`）。
    pub label: Option<String>,
    /// 插入事件时间（UTC ISO-8601）。
    pub at: String,
}

// ─────────────────────────────────────────────────────────────────────────────
// 进程级状态
// ─────────────────────────────────────────────────────────────────────────────

/// 等待自动开始的计划（每盘独立倒计时；延迟期间可被取消/被新插入事件取代）。
#[derive(Debug, Clone)]
struct PendingStart {
    generation: u64,
    drive: char,
    mode: RunKind,
    due_at: Instant,
}

/// 扫描可能在识别首张盘前被取消；按盘取消只屏蔽该盘在本次扫描中的计划。
#[derive(Debug)]
struct StartupScan {
    generation: u64,
    due_at: Instant,
    cancelled_drives: BTreeSet<char>,
}

impl StartupScan {
    fn allows(&self, generation: u64, drive: Option<char>) -> bool {
        self.generation == generation
            && drive.is_none_or(|drive| !self.cancelled_drives.contains(&drive))
    }

    fn message(&self) -> String {
        let seconds = remaining_seconds(self.due_at);
        if seconds > 0 {
            format!("启动扫描将在 {seconds} 秒后检查已放入的光盘（可取消）")
        } else {
            "启动扫描正在检查已放入的光盘（可取消）".to_string()
        }
    }
}

/// FIFO 队列条目：已到期但活动槽位不足；保存完整运行计划与设置快照。
#[derive(Debug, Clone)]
pub(crate) struct QueuedRun {
    pub(crate) plan: controller::RunPlan,
    pub(crate) settings: HeadlessSettings,
}

/// 正在运行的自动任务（启动中 `job_id` 为 `None`）。
#[derive(Debug, Clone)]
struct ActiveRun {
    generation: u64,
    drive: char,
    mode: RunKind,
    origin: RunOrigin,
    job_id: Option<String>,
    /// 计划/实际输出位置（启动前由 controller 写入）。
    destination: Option<String>,
    cancel_requested: bool,
    /// 已收到弹盘或换盘事件，旧任务收尾不得再碰新盘。
    media_changed: bool,
    phase: String,
    percent: f64,
    message: String,
}

impl ActiveRun {
    fn request_cancel(&mut self) {
        self.cancel_requested = true;
        self.phase = "cancelling".to_string();
        self.message = format!("已请求取消当前{}任务，等待收尾…", self.mode.label_zh());
    }
}

/// 单轮只跟踪已登记的世代，包含在开始前失败或取消的任务。
#[derive(Debug, Default)]
struct OnceRun {
    jobs: BTreeMap<u64, OnceJob>,
    last_finished: Option<u64>,
    webhooks: Vec<Receiver<()>>,
}

impl OnceRun {
    fn finish(
        &mut self,
        generation: u64,
        result: &HeadlessRunResultDto,
        webhook: Option<Receiver<()>>,
    ) {
        if let Some(job) = self.jobs.get_mut(&generation) {
            job.result = Some(result.clone());
            self.last_finished = Some(generation);
            self.webhooks.extend(webhook);
        }
    }
}

#[derive(Debug)]
struct OnceJob {
    drive: char,
    mode: RunKind,
    job_id: Option<String>,
    result: Option<HeadlessRunResultDto>,
}

impl OnceJob {
    fn unconfirmed_result(
        &self,
        outcome: controller::RunOutcome,
        message: String,
    ) -> HeadlessRunResultDto {
        HeadlessRunResultDto {
            job_id: self.job_id.clone(),
            drive: format_drive_id(self.drive),
            mode: self.mode.as_str().to_string(),
            origin: RunOrigin::Startup.as_str().to_string(),
            outcome: outcome.as_str().to_string(),
            message,
            destination: None,
            ejected: false,
            eject_error: None,
            finished_at: now_iso(),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct OnceProgress {
    pub scheduled: usize,
    pub started: usize,
    pub results: Vec<HeadlessRunResultDto>,
    pub last_result: Option<HeadlessRunResultDto>,
}

impl OnceProgress {
    pub(crate) fn is_complete(&self) -> bool {
        self.results.len() == self.scheduled
    }
}

#[derive(Debug, Default)]
struct HeadlessInner {
    trigger_state: TriggerState,
    /// 应用退出闸门：置位后不再接受等待/排队/启动，监视线程不再弹仓。
    shutdown: bool,
    /// 世代号：只作为单调 id（每盘等待/活动用各自世代校验，互不影响）。
    generation: u64,
    /// 每盘延迟倒计时。
    pending: BTreeMap<char, PendingStart>,
    startup_scan: Option<StartupScan>,
    /// 已到期但等待活动槽位的 FIFO 队列。
    queue: VecDeque<QueuedRun>,
    reviews: BTreeMap<char, review::WaitingReview>,
    /// 活动任务（每盘最多一个；最多 `maxConcurrent` 个）。
    active: BTreeMap<char, ActiveRun>,
    once: Option<OnceRun>,
    last_insert: Option<LastInsert>,
    /// 其它光驱插盘不应改变显式 run_now 的介质类型，或使未完成的 CD 复核丢失。
    inserts: BTreeMap<char, LastInsert>,
    /// 插入时类型未识别（None/Unknown）的光驱：第一次补全类型的 `Updated` 只补发一次触发。
    unresolved_inserts: BTreeSet<char>,
    last_result: Option<HeadlessRunResultDto>,
    last_error: Option<String>,
    phase: String,
    message: String,
    events: VecDeque<HeadlessEventDto>,
}

/// 状态快照（锁外组装 DTO，避免长时间持锁）。
#[derive(Debug, Clone)]
pub(crate) struct HeadlessSnapshot {
    pub trigger_state: TriggerState,
    pub phase: String,
    pub message: String,
    pub active: bool,
    pub pending_delay_seconds: Option<u32>,
    pub drive: Option<char>,
    pub mode: Option<RunKind>,
    pub job_id: Option<String>,
    pub destination: Option<String>,
    pub last_error: Option<String>,
    pub last_result: Option<HeadlessRunResultDto>,
    pub last_insert: Option<LastInsert>,
    pub events: Vec<HeadlessEventDto>,
    pub active_runs: Vec<HeadlessActiveRunDto>,
    pub queued_drives: Vec<HeadlessQueuedDriveDto>,
    pub pending_drives: Vec<HeadlessPendingDriveDto>,
    // 只在锁外复制可能很大的标题表。
    pub reviews: Vec<Arc<HeadlessReviewDto>>,
}

/// 取消命令/退出路径需要的活动任务信息。
#[derive(Debug, Clone)]
pub(crate) struct ActiveRunInfo {
    pub drive: char,
    pub mode: RunKind,
    pub job_id: Option<String>,
}

impl ActiveRunInfo {
    fn from_active(active: &ActiveRun) -> Self {
        Self {
            drive: active.drive,
            mode: active.mode,
            job_id: active.job_id.clone(),
        }
    }
}

pub(crate) struct CancelledWork {
    pub(crate) pending: usize,
    pub(crate) queued: usize,
    pub(crate) reviews: usize,
    pub(crate) startup_scan: bool,
    pub(crate) actives: Vec<ActiveRunInfo>,
}

/// `begin_active_or_enqueue` 结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BeginOutcome {
    /// 已占用活动槽位，调用方应立即 `run_plan`。
    Started,
    /// 活动槽位已满：已进入 FIFO 队列，调用方线程结束（由 dispatch 补位）。
    Queued,
    /// 已退出/世代失效/同盘已有任务：调用方放弃。
    Rejected,
}

/// Headless 守护进程状态（`EngineRuntime.headless` 的进程级内存状态）。
///
/// 只存内存状态，不访问设备/不启动进程；`Default` 构造是纯内存操作。
#[derive(Debug, Clone, Default)]
pub struct HeadlessDaemonState {
    inner: Arc<Mutex<HeadlessInner>>,
}

impl HeadlessDaemonState {
    pub(crate) fn set_watcher_state(&self, automatic: bool, available: bool) {
        self.lock().trigger_state = match (automatic, available) {
            (false, _) => TriggerState::Disabled,
            (true, true) => TriggerState::Ready,
            (true, false) => TriggerState::Unavailable,
        };
    }

    fn lock(&self) -> MutexGuard<'_, HeadlessInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 分配新世代号（插盘/手动运行前调用）。
    pub(crate) fn allocate_generation(&self) -> u64 {
        let mut inner = self.lock();
        inner.generation = inner.generation.wrapping_add(1);
        inner.generation
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.lock().shutdown
    }

    pub(crate) fn track_once(&self) {
        self.lock().once.get_or_insert_with(OnceRun::default);
    }

    pub(crate) fn is_once(&self) -> bool {
        self.lock().once.is_some()
    }

    pub(crate) fn once_progress(&self, interrupted: bool) -> OnceProgress {
        let inner = self.lock();
        let Some(once) = &inner.once else {
            return OnceProgress::default();
        };
        let mut results = Vec::new();
        for (&generation, job) in &once.jobs {
            if let Some(result) = &job.result {
                results.push(result.clone());
                continue;
            }
            let drive = job.drive;
            let registered = inner
                .pending
                .get(&drive)
                .is_some_and(|pending| pending.generation == generation)
                || inner
                    .queue
                    .iter()
                    .any(|queued| queued.plan.generation == generation)
                || inner
                    .active
                    .get(&drive)
                    .is_some_and(|active| active.generation == generation);
            if interrupted || !registered {
                let message = if interrupted {
                    "收到退出信号，已请求取消任务"
                } else {
                    "等待或排队中的任务已取消"
                };
                results.push(
                    job.unconfirmed_result(controller::RunOutcome::Cancelled, message.to_string()),
                );
            }
        }
        let last_result = once
            .last_finished
            .and_then(|generation| once.jobs.get(&generation))
            .and_then(|job| job.result.clone())
            .or_else(|| results.last().cloned());
        OnceProgress {
            scheduled: once.jobs.len(),
            started: once
                .jobs
                .values()
                .filter(|job| job.job_id.is_some())
                .count(),
            results,
            last_result,
        }
    }

    /// 收尾在同一把锁下登记 Webhook，单轮才能在观测到完整结果后安全检查投递。
    pub(crate) fn once_webhooks_pending(&self) -> bool {
        let mut inner = self.lock();
        let Some(once) = &mut inner.once else {
            return false;
        };
        once.webhooks
            .retain(|receipt| matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        !once.webhooks.is_empty()
    }

    /// 是否有等待中的自动开始（单测/诊断用）。
    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        let inner = self.lock();
        !inner.pending.is_empty() || inner.startup_scan.is_some()
    }

    /// 是否有排队任务（单测/诊断用）。
    #[cfg(test)]
    pub(crate) fn has_queued(&self) -> bool {
        !self.lock().queue.is_empty()
    }

    /// 记录最近一次插盘（即使设置未启用也记录，供手动「立即试运行」定位光驱）。
    pub(crate) fn record_inserted(
        &self,
        drive: char,
        kind: DiscKind,
        label: Option<String>,
        at: String,
    ) {
        let mut inner = self.lock();
        let insert = LastInsert {
            drive: drive_key(drive),
            kind,
            label,
            at,
        };
        inner.inserts.insert(insert.drive, insert.clone());
        inner.last_insert = Some(insert);
    }

    pub(crate) fn last_insert(&self) -> Option<LastInsert> {
        self.lock().last_insert.clone()
    }

    pub(crate) fn last_insert_kind(&self, drive: char) -> Option<DiscKind> {
        self.lock()
            .inserts
            .get(&drive_key(drive))
            .map(|last| last.kind)
    }

    fn insert_for_drive(&self, drive: char) -> Option<LastInsert> {
        self.lock().inserts.get(&drive_key(drive)).cloned()
    }

    /// 仅当最近插盘记录属于该光驱时清掉（弹盘时调用；不影响其它光驱的记录）。
    pub(crate) fn clear_last_insert_for_drive(&self, drive: char) {
        let drive = drive_key(drive);
        let mut inner = self.lock();
        inner.inserts.remove(&drive);
        if inner
            .last_insert
            .as_ref()
            .is_some_and(|last| last.drive == drive)
        {
            inner.last_insert = None;
        }
    }

    /// 标记「该光驱的插入事件类型尚未识别」，等待第一次补全类型的 `Updated`。
    pub(crate) fn mark_unresolved_insert(&self, drive: char) {
        self.lock().unresolved_inserts.insert(drive_key(drive));
    }

    /// 清除该光驱的未识别标记（已识别/弹盘/重新插入时调用）。
    pub(crate) fn clear_unresolved_insert(&self, drive: char) {
        self.lock().unresolved_inserts.remove(&drive_key(drive));
    }

    /// 消费该光驱的未识别标记（返回 `true` = 本次是第一次补全类型，只触发一次）。
    pub(crate) fn take_unresolved_insert(&self, drive: char) -> bool {
        self.lock().unresolved_inserts.remove(&drive_key(drive))
    }

    /// 在线程启动前登记进程级扫描倒计时。倒计时结束后继续保留条目，直到扫描收尾。
    pub(crate) fn begin_startup_scan(&self, delay: Duration) -> Option<(u64, Instant)> {
        let mut inner = self.lock();
        if inner.shutdown || inner.startup_scan.is_some() {
            return None;
        }
        inner.generation = inner.generation.wrapping_add(1);
        let generation = inner.generation;
        let due_at = Instant::now()
            .checked_add(delay)
            .unwrap_or_else(Instant::now);
        inner.startup_scan = Some(StartupScan {
            generation,
            due_at,
            cancelled_drives: BTreeSet::new(),
        });
        refresh_summary_locked(&mut inner);
        Some((generation, due_at))
    }

    pub(crate) fn startup_scan_allows(&self, generation: u64, drive: Option<char>) -> bool {
        let drive = drive.map(drive_key);
        self.lock()
            .startup_scan
            .as_ref()
            .is_some_and(|scan| scan.allows(generation, drive))
    }

    pub(crate) fn finish_startup_scan(&self, generation: u64) {
        let mut inner = self.lock();
        if inner
            .startup_scan
            .as_ref()
            .is_some_and(|scan| scan.generation == generation)
        {
            inner.startup_scan = None;
            mark_cancelled_summary_locked(&mut inner, "启动扫描已结束");
        }
    }

    /// 登记等待中的自动开始；启动扫描须在同一把锁内检查世代和指定光驱的取消状态。
    pub(crate) fn set_pending(
        &self,
        generation: u64,
        drive: char,
        mode: RunKind,
        delay_seconds: u32,
        startup_generation: Option<u64>,
    ) -> bool {
        let drive = drive_key(drive);
        let mut inner = self.lock();
        review::expire_locked(&mut inner);
        if inner.shutdown
            || inner.active.contains_key(&drive)
            || inner.reviews.contains_key(&drive)
            || inner
                .queue
                .iter()
                .any(|entry| entry.plan.drive == drive && entry.plan.selection.is_some())
            || ((startup_generation.is_some() || inner.once.is_some())
                && (inner.pending.contains_key(&drive)
                    || inner.queue.iter().any(|queued| queued.plan.drive == drive)))
            || startup_generation.is_some_and(|generation| {
                !inner
                    .startup_scan
                    .as_ref()
                    .is_some_and(|scan| scan.allows(generation, Some(drive)))
            })
        {
            return false;
        }
        inner.pending.insert(
            drive,
            PendingStart {
                generation,
                drive,
                mode,
                due_at: Instant::now()
                    .checked_add(Duration::from_secs(u64::from(delay_seconds)))
                    .unwrap_or_else(Instant::now),
            },
        );
        if let Some(once) = &mut inner.once {
            once.jobs.insert(
                generation,
                OnceJob {
                    drive,
                    mode,
                    job_id: None,
                    result: None,
                },
            );
        }
        refresh_summary_locked(&mut inner);
        true
    }

    /// 等待计划是否仍有效（未被取消/退出/被同盘新插入事件取代）。
    pub(crate) fn pending_is_current(&self, generation: u64) -> bool {
        let inner = self.lock();
        !inner.shutdown
            && inner
                .pending
                .values()
                .any(|pending| pending.generation == generation)
    }

    /// 该光驱的等待剩余秒数（无等待为 `None`）。
    pub(crate) fn pending_remaining_seconds(&self, drive: char) -> Option<u32> {
        let inner = self.lock();
        inner
            .pending
            .get(&drive_key(drive))
            .map(|pending| remaining_seconds(pending.due_at))
    }

    /// 全局设置变化沿用原有的倒计时取消行为。仅修改光驱策略时，保留其它盘的工作。
    fn settings_changed(
        &self,
        before: &HeadlessSettings,
        after: &HeadlessSettings,
        lookup: impl Fn(char) -> String,
    ) -> bool {
        let mut previous = before.clone();
        previous.drive_policies.clone_from(&after.drive_policies);
        let reset_delays = &previous != after;
        let (generation, drives) = {
            let inner = self.lock();
            let drives: BTreeSet<_> = inner
                .pending
                .keys()
                .copied()
                .chain(inner.queue.iter().map(|entry| entry.plan.drive))
                .chain(inner.reviews.keys().copied())
                .collect();
            (inner.generation, drives)
        };
        // 不在状态锁内查询设备；查询期间新登记的计划由各自的启动前复核负责。
        let changed: BTreeMap<_, _> = drives
            .into_iter()
            .filter_map(|drive| {
                policy::changed_policy(before, after, drive, &lookup).map(|change| (drive, change))
            })
            .collect();
        let affected = |drive: char, run: RunKind| {
            changed
                .get(&drive)
                .is_some_and(|(old, new)| old.for_task(run) != new.for_task(run))
        };
        let mut inner = self.lock();
        let once = inner.once.is_some();
        let keep = |plan: &controller::RunPlan| {
            plan.generation > generation
                || (!affected(plan.drive, plan.run)
                    && controller::check_permissions(after, plan, once).is_ok())
        };
        let count = inner.pending.len() + inner.queue.len() + inner.reviews.len();
        inner.pending.retain(|drive, pending| {
            pending.generation > generation || (!reset_delays && !affected(*drive, pending.mode))
        });
        inner.queue.retain(|entry| keep(&entry.plan));
        inner.reviews.retain(|_, item| keep(&item.plan));
        let removed = count != inner.pending.len() + inner.queue.len() + inner.reviews.len();
        if removed {
            mark_cancelled_summary_locked(&mut inner, "设置已变更，已移除受影响的待处理任务");
        }
        removed
    }

    /// 只取消指定光驱的等待计划（其它光驱的等待保持不变）。
    #[cfg(test)]
    pub(crate) fn cancel_pending_for_drive(&self, drive: char) -> bool {
        let drive = drive_key(drive);
        let mut inner = self.lock();
        if inner.pending.remove(&drive).is_none() {
            return false;
        }
        mark_cancelled_summary_locked(
            &mut inner,
            &format!(
                "光驱 {} 等待中的自动任务已取消（尚未启动任何任务）",
                format_drive_display(drive)
            ),
        );
        true
    }

    /// 在同一把锁内处理扫描、等待、队列和活动槽，避免取消与补位同时漏掉同一个计划。
    pub(crate) fn cancel_work(&self, target: Option<char>) -> CancelledWork {
        self.cancel_matching(target, false)
    }

    fn cancel_matching(&self, target: Option<char>, media_changed: bool) -> CancelledWork {
        let target = target.map(drive_key);
        let matches_drive = |drive: char| target.is_none_or(|target| target == drive);
        let mut inner = self.lock();
        let startup_scan = if let Some(drive) = target {
            inner
                .startup_scan
                .as_mut()
                .is_some_and(|scan| scan.cancelled_drives.insert(drive))
        } else {
            inner.startup_scan.take().is_some()
        };
        let pending_before = inner.pending.len();
        inner.pending.retain(|drive, _| !matches_drive(*drive));
        let pending = pending_before - inner.pending.len();
        let queue_before = inner.queue.len();
        inner
            .queue
            .retain(|queued| !matches_drive(queued.plan.drive));
        let queued = queue_before - inner.queue.len();
        let reviews_before = inner.reviews.len();
        inner.reviews.retain(|drive, _| !matches_drive(*drive));
        let reviews = reviews_before - inner.reviews.len();
        let actives: Vec<_> = inner
            .active
            .values_mut()
            .filter(|active| matches_drive(active.drive))
            .map(|active| {
                active.request_cancel();
                active.media_changed |= media_changed;
                ActiveRunInfo::from_active(active)
            })
            .collect();
        if startup_scan || pending > 0 || queued > 0 || reviews > 0 {
            mark_cancelled_summary_locked(&mut inner, "等待或排队中的 Headless 工作已取消");
        } else if !actives.is_empty() {
            refresh_summary_locked(&mut inner);
        }
        CancelledWork {
            pending,
            queued,
            reviews,
            startup_scan,
            actives,
        }
    }

    /// 等待线程失败收尾（仅当该世代仍是当前等待计划时生效）。
    pub(crate) fn fail_pending(&self, generation: u64, message: String) {
        let mut inner = self.lock();
        let Some(drive) = inner
            .pending
            .iter()
            .find(|(_, pending)| pending.generation == generation)
            .map(|(drive, _)| *drive)
        else {
            return;
        };
        inner.pending.remove(&drive);
        if let Some(once) = &mut inner.once {
            if let Some(job) = once.jobs.get(&generation) {
                let result =
                    job.unconfirmed_result(controller::RunOutcome::Failed, message.clone());
                once.finish(generation, &result, None);
            }
        }
        inner.phase = "failed".to_string();
        inner.message = message.clone();
        inner.last_error = Some(message.clone());
        push_event_locked(&mut inner, "error", "failed", message, Some(drive), None);
        refresh_summary_locked(&mut inner);
    }

    /// 从等待态进入活动态；活动槽位不足时进入 FIFO 队列。
    pub(crate) fn begin_active_or_enqueue(
        &self,
        mut plan: controller::RunPlan,
        settings: HeadlessSettings,
    ) -> BeginOutcome {
        let drive = drive_key(plan.drive);
        plan.drive = drive;
        let mut inner = self.lock();
        if inner.shutdown {
            return BeginOutcome::Rejected;
        }
        let pending_matches = inner
            .pending
            .get(&drive)
            .is_some_and(|pending| pending.generation == plan.generation);
        if !pending_matches {
            return BeginOutcome::Rejected;
        }
        inner.pending.remove(&drive);
        let waiting_for_manual = match inner.active.get(&drive) {
            Some(active) if active.origin == RunOrigin::Manual && active.job_id.is_none() => true,
            Some(_) => return BeginOutcome::Rejected,
            None => false,
        };
        let max_concurrent = settings.effective_max_concurrent() as usize;
        // 释放活动槽和补位分两次持锁。此时到期的新任务仍须排在旧任务之后。
        let older_ready = inner
            .queue
            .iter()
            .any(|entry| !inner.active.contains_key(&entry.plan.drive));
        if waiting_for_manual || inner.active.len() >= max_concurrent || older_ready {
            // 同一光驱不得重复排队（防御性去重）。
            inner.queue.retain(|queued| queued.plan.drive != drive);
            inner.queue.push_back(QueuedRun { plan, settings });
            refresh_summary_locked(&mut inner);
            let reason = if waiting_for_manual {
                "同盘手动任务正在启动".to_string()
            } else if inner.active.len() >= max_concurrent {
                format!("活动槽位已满（{max_concurrent}）")
            } else {
                "正在等待前序任务补位".to_string()
            };
            push_event_locked(
                &mut inner,
                "info",
                "queued",
                format!(
                    "光驱 {} {reason}，已进入 FIFO 队列等待补位",
                    format_drive_display(drive)
                ),
                Some(drive),
                None,
            );
            return BeginOutcome::Queued;
        }
        insert_active_locked(&mut inner, &plan);
        refresh_summary_locked(&mut inner);
        BeginOutcome::Started
    }

    /// 手动「立即试运行」占槽位。后端实际启动前保留同盘等待/排队计划。
    pub(crate) fn begin_manual(
        &self,
        plan: &controller::RunPlan,
        max_concurrent: u32,
    ) -> Result<(), String> {
        let drive = drive_key(plan.drive);
        let mut inner = self.lock();
        if inner.shutdown {
            return Err("[HEADLESS_BUSY] 应用正在退出：不再接受新的 Headless 任务".to_string());
        }
        review::expire_locked(&mut inner);
        if inner.reviews.contains_key(&drive) {
            return Err("[HEADLESS_REVIEW_PENDING] 该光驱已有待选片任务，请先选片或忽略".into());
        }
        if inner
            .queue
            .iter()
            .any(|item| item.plan.drive == drive && item.plan.selection.is_some())
        {
            return Err("[HEADLESS_BUSY] 该光驱已有确认选片的任务在排队".into());
        }
        if inner.active.contains_key(&drive) {
            return Err(format!(
                "[HEADLESS_BUSY] 光驱 {} 已有 Headless 活动任务",
                format_drive_display(drive)
            ));
        }
        let max_concurrent = max_concurrent.clamp(1, config::MAX_CONCURRENT) as usize;
        let reserved = inner
            .queue
            .iter()
            .filter(|entry| {
                entry.plan.drive != drive && !inner.active.contains_key(&entry.plan.drive)
            })
            .count();
        if inner.active.len() + reserved >= max_concurrent {
            return Err(format!(
                "[HEADLESS_BUSY] 已达到最大并发数 {max_concurrent}：请等待其它任务完成或先取消"
            ));
        }
        insert_active_locked(&mut inner, plan);
        refresh_summary_locked(&mut inner);
        Ok(())
    }

    /// 从 FIFO 队列补位：按 `max_concurrent` 取出并登记为活动任务。
    ///
    /// 调用方（[`controller::dispatch_queued_runs`]）负责为返回条目起工作线程。
    pub(crate) fn dequeue_ready(&self, max_concurrent: u32) -> Vec<QueuedRun> {
        let mut inner = self.lock();
        let mut ready = Vec::new();
        if inner.shutdown {
            inner.queue.clear();
            return ready;
        }
        let max_concurrent = max_concurrent.clamp(1, config::MAX_CONCURRENT) as usize;
        while inner.active.len() < max_concurrent {
            // 手动启动期间保留同盘自动计划，补位时先处理其它空闲光驱。
            let index = inner
                .queue
                .iter()
                .position(|entry| !inner.active.contains_key(&entry.plan.drive));
            let Some(entry) = index.and_then(|index| inner.queue.remove(index)) else {
                break;
            };
            insert_active_locked(&mut inner, &entry.plan);
            ready.push(entry);
        }
        if !ready.is_empty() {
            refresh_summary_locked(&mut inner);
        }
        ready
    }

    /// 记录后端任务 id。手动任务成功启动后才取代同盘自动计划。
    pub(crate) fn set_active_job(&self, generation: u64, job_id: String) {
        let mut inner = self.lock();
        if let Some(active) = inner
            .active
            .values_mut()
            .find(|active| active.generation == generation)
        {
            let drive = active.drive;
            let manual = active.origin == RunOrigin::Manual;
            active.job_id = Some(job_id.clone());
            if active.cancel_requested {
                active.phase = "cancelling".to_string();
                active.message = format!("任务 {job_id} 已启动；正在取消（用户/弹盘请求）…");
            } else {
                active.phase = "running".to_string();
                active.message = format!("任务 {job_id} 已启动，等待完成…");
            }
            if let Some(job) = inner
                .once
                .as_mut()
                .and_then(|once| once.jobs.get_mut(&generation))
            {
                job.job_id = Some(job_id);
            }
            if manual {
                let label = format_drive_display(drive);
                if inner.pending.remove(&drive).is_some() {
                    push_event_locked(
                        &mut inner,
                        "info",
                        "waiting",
                        format!("手动立即试运行：已放弃光驱 {label} 等待中的自动开始"),
                        Some(drive),
                        None,
                    );
                }
                let before = inner.queue.len();
                inner.queue.retain(|queued| queued.plan.drive != drive);
                if inner.queue.len() != before {
                    push_event_locked(
                        &mut inner,
                        "info",
                        "queued",
                        format!("手动立即试运行：已移除光驱 {label} 排队中的任务"),
                        Some(drive),
                        None,
                    );
                }
            }
            refresh_summary_locked(&mut inner);
        }
    }

    /// 记录活动任务的实际输出位置（同一世代才生效）。
    pub(crate) fn set_active_destination(&self, generation: u64, destination: String) {
        let mut inner = self.lock();
        if let Some(active) = inner
            .active
            .values_mut()
            .find(|active| active.generation == generation)
        {
            active.destination = Some(destination);
        }
    }

    /// 更新活动阶段/说明/进度（监视轮询用；同一世代才生效）。
    pub(crate) fn update_active_progress(
        &self,
        generation: u64,
        phase: &str,
        percent: f64,
        message: String,
    ) {
        let mut inner = self.lock();
        if let Some(active) = inner
            .active
            .values_mut()
            .find(|active| active.generation == generation)
        {
            active.phase = phase.to_string();
            active.percent = percent.clamp(0.0, 100.0);
            active.message = message;
            refresh_summary_locked(&mut inner);
        }
    }

    /// 请求取消指定世代的活动任务（返回是否找到）。
    pub(crate) fn mark_cancel_requested(&self, generation: u64) -> bool {
        let mut inner = self.lock();
        if let Some(active) = inner
            .active
            .values_mut()
            .find(|active| active.generation == generation)
        {
            active.request_cancel();
            refresh_summary_locked(&mut inner);
            true
        } else {
            false
        }
    }

    pub(crate) fn cancel_requested(&self, generation: u64) -> bool {
        self.lock()
            .active
            .values()
            .any(|active| active.generation == generation && active.cancel_requested)
    }

    fn can_start(&self, plan: &controller::RunPlan) -> bool {
        let inner = self.lock();
        !inner.shutdown
            && inner
                .active
                .get(&drive_key(plan.drive))
                .is_some_and(|active| {
                    active.generation == plan.generation
                        && !active.cancel_requested
                        && active.job_id.is_none()
                })
    }

    fn can_eject(&self, plan: &controller::RunPlan) -> bool {
        let inner = self.lock();
        !inner.shutdown
            && inner
                .active
                .get(&drive_key(plan.drive))
                .is_some_and(|active| active.generation == plan.generation && !active.media_changed)
    }

    /// 指定光驱的活动任务信息。
    pub(crate) fn active_info_for_drive(&self, drive: char) -> Option<ActiveRunInfo> {
        self.lock()
            .active
            .get(&drive_key(drive))
            .map(ActiveRunInfo::from_active)
    }

    /// 队列里是否包含该光驱。
    pub(crate) fn is_drive_queued(&self, drive: char) -> bool {
        let drive = drive_key(drive);
        self.lock()
            .queue
            .iter()
            .any(|queued| queued.plan.drive == drive)
    }

    /// 测试辅助：移除活动任务（不触发 dispatch/Webhook）。
    #[cfg(test)]
    pub(crate) fn remove_active_for_test(&self, drive: char) -> bool {
        self.lock().active.remove(&drive_key(drive)).is_some()
    }

    /// 终态收尾：写最近结果/错误并释放活动槽位。
    ///
    /// 返回 `true` = 确实收尾了该世代（用于避免迟到/重复收尾路径发两次 Webhook）。
    pub(crate) fn finish_active(
        &self,
        generation: u64,
        result: HeadlessRunResultDto,
        webhook: Option<Receiver<()>>,
    ) -> bool {
        let mut inner = self.lock();
        let Some(drive) = inner
            .active
            .iter()
            .find(|(_, active)| active.generation == generation)
            .map(|(drive, _)| *drive)
        else {
            return false;
        };
        inner.active.remove(&drive);
        if let Some(once) = &mut inner.once {
            once.finish(generation, &result, webhook);
        }
        let (terminal_phase, level) = match result.outcome.as_str() {
            "success" if result.eject_error.is_some() => ("completed", "warn"),
            "success" => ("completed", "info"),
            "skipped" => ("skipped", "info"),
            "cancelled" => ("cancelled", "warn"),
            _ => ("failed", "error"),
        };
        inner.last_error = if matches!(result.outcome.as_str(), "success" | "skipped") {
            result.eject_error.clone()
        } else {
            Some(result.message.clone())
        };
        push_event_locked(
            &mut inner,
            level,
            terminal_phase,
            result.message.clone(),
            Some(drive),
            result.job_id.as_deref(),
        );
        inner.phase = terminal_phase.to_string();
        inner.message = result.message.clone();
        inner.last_result = Some(result);
        refresh_summary_locked(&mut inner);
        true
    }

    /// 记录一次跳过（插盘触发条件不满足；不改写正在运行/等待/排队的任务状态）。
    pub(crate) fn record_skip(&self, code: &str, reason: String, drive: char) {
        let mut inner = self.lock();
        if inner.active.is_empty()
            && inner.pending.is_empty()
            && inner.startup_scan.is_none()
            && inner.queue.is_empty()
            && inner.reviews.is_empty()
        {
            inner.phase = "skipped".to_string();
            inner.message = reason.clone();
        }
        push_event_locked(
            &mut inner,
            "info",
            "skipped",
            format!("{reason}（{code}）"),
            Some(drive),
            None,
        );
    }

    /// 记录一条事件（状态卡「最近事件」；不改变阶段）。
    pub(crate) fn record_event(
        &self,
        level: &str,
        phase: &str,
        message: String,
        drive: Option<char>,
        job_id: Option<&str>,
    ) {
        push_event_locked(&mut self.lock(), level, phase, message, drive, job_id);
    }

    /// 应用退出：置闸门、丢弃等待/排队计划、返回仍在运行的任务（调用方负责请求取消）。
    pub(crate) fn begin_shutdown(&self) -> Vec<ActiveRunInfo> {
        let mut inner = self.lock();
        inner.shutdown = true;
        inner.pending.clear();
        inner.startup_scan = None;
        inner.queue.clear();
        inner.reviews.clear();
        inner.generation = inner.generation.wrapping_add(1);
        let actives: Vec<ActiveRunInfo> = inner
            .active
            .values()
            .map(ActiveRunInfo::from_active)
            .collect();
        if actives.is_empty() {
            inner.phase = "idle".to_string();
            inner.message = "应用退出：Headless 已停止".to_string();
        } else {
            inner.phase = "cancelling".to_string();
            inner.message = format!("应用退出：正在停止 {} 个 Headless 任务", actives.len());
        }
        actives
    }

    /// 组装状态快照（锁内只做内存拷贝）。
    pub(crate) fn snapshot(&self) -> HeadlessSnapshot {
        let mut inner = self.lock();
        review::expire_locked(&mut inner);
        let active_runs: Vec<HeadlessActiveRunDto> = inner
            .active
            .values()
            .map(|active| HeadlessActiveRunDto {
                drive: format_drive_id(active.drive),
                mode: active.mode.as_str().to_string(),
                job_id: active.job_id.clone(),
                destination: active.destination.clone(),
                phase: active.phase.clone(),
                percent: active.percent,
                message: active.message.clone(),
            })
            .collect();
        let queued_drives: Vec<HeadlessQueuedDriveDto> = inner
            .queue
            .iter()
            .map(|queued| HeadlessQueuedDriveDto {
                drive: format_drive_id(queued.plan.drive),
                mode: queued.plan.run.as_str().to_string(),
                disc_kind: queued.plan.disc_kind.as_str().to_string(),
                label: queued.plan.disc_label.clone(),
            })
            .collect();
        let pending_drives: Vec<HeadlessPendingDriveDto> = inner
            .pending
            .values()
            .map(|pending| HeadlessPendingDriveDto {
                drive: format_drive_id(pending.drive),
                mode: pending.mode.as_str().to_string(),
                remaining_seconds: remaining_seconds(pending.due_at),
            })
            .collect();
        let pending_delay_seconds = inner
            .pending
            .values()
            .map(|pending| remaining_seconds(pending.due_at))
            .chain(
                inner
                    .startup_scan
                    .iter()
                    .map(|scan| remaining_seconds(scan.due_at)),
            )
            .min();

        let first_active = inner.active.values().next();
        let first_pending = inner.pending.values().next();
        let first_queued = inner.queue.front();
        let first_review = inner.reviews.keys().next().copied();
        let startup_message = inner
            .startup_scan
            .as_ref()
            .filter(|_| first_active.is_none() && first_pending.is_none())
            .map(StartupScan::message);
        let drive = first_active
            .map(|active| active.drive)
            .or_else(|| first_pending.map(|pending| pending.drive))
            .or_else(|| first_queued.map(|queued| queued.plan.drive))
            .or(first_review);
        let mode = first_active
            .map(|active| active.mode)
            .or_else(|| first_pending.map(|pending| pending.mode))
            .or_else(|| first_queued.map(|queued| queued.plan.run))
            .or_else(|| first_review.map(|_| RunKind::Mkv));
        let job_id = first_active.and_then(|active| active.job_id.clone());
        let destination = first_active
            .and_then(|active| active.destination.clone())
            .or_else(|| {
                inner
                    .last_result
                    .as_ref()
                    .and_then(|result| result.destination.clone())
            });
        HeadlessSnapshot {
            trigger_state: inner.trigger_state,
            phase: if inner.phase.is_empty() {
                "idle".to_string()
            } else {
                inner.phase.clone()
            },
            message: startup_message.unwrap_or_else(|| {
                if inner.message.is_empty() {
                    "空闲：未在等待或运行自动任务".to_string()
                } else {
                    inner.message.clone()
                }
            }),
            active: !inner.active.is_empty(),
            pending_delay_seconds,
            drive,
            mode,
            job_id,
            destination,
            last_error: inner.last_error.clone(),
            last_result: inner.last_result.clone(),
            last_insert: inner.last_insert.clone(),
            events: inner.events.iter().cloned().collect(),
            active_runs,
            queued_drives,
            pending_drives,
            reviews: inner
                .reviews
                .values()
                .map(|review| Arc::clone(&review.dto))
                .collect(),
        }
    }
}

/// 等待剩余秒数（向上取整）。
fn remaining_seconds(due_at: Instant) -> u32 {
    let remaining = due_at.saturating_duration_since(Instant::now());
    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
    seconds.min(u64::from(u32::MAX)) as u32
}

fn drive_key(drive: char) -> char {
    normalize_drive(drive).unwrap_or(drive)
}

/// 登记活动任务（调用方已持锁）。
fn insert_active_locked(inner: &mut HeadlessInner, plan: &controller::RunPlan) {
    let drive = drive_key(plan.drive);
    inner.active.insert(
        drive,
        ActiveRun {
            generation: plan.generation,
            drive,
            mode: plan.run,
            origin: plan.origin,
            job_id: None,
            destination: None,
            cancel_requested: false,
            media_changed: false,
            phase: "starting".to_string(),
            percent: 0.0,
            message: format!(
                "正在启动{}（光驱 {}）…",
                plan.run.label_zh(),
                format_drive_display(drive)
            ),
        },
    );
}

/// 取消等待/排队后的顶层摘要：仍有活动/其它等待/排队时刷新汇总，否则显示取消说明。
fn mark_cancelled_summary_locked(inner: &mut HeadlessInner, message: &str) {
    if inner.active.is_empty()
        && inner.pending.is_empty()
        && inner.startup_scan.is_none()
        && inner.queue.is_empty()
        && inner.reviews.is_empty()
    {
        inner.phase = "idle".to_string();
        inner.message = message.to_string();
    } else {
        refresh_summary_locked(inner);
    }
}

/// 汇总顶层 phase/message（有活动 → 运行汇总；否则等待/排队；全空时保留终态）。
fn refresh_summary_locked(inner: &mut HeadlessInner) {
    if !inner.active.is_empty() {
        let any_cancelling = inner
            .active
            .values()
            .any(|active| active.cancel_requested || active.phase == "cancelling");
        let any_starting = inner
            .active
            .values()
            .any(|active| active.phase == "starting");
        inner.phase = if any_cancelling {
            "cancelling"
        } else if any_starting {
            "starting"
        } else {
            "running"
        }
        .to_string();
        let labels: Vec<String> = inner
            .active
            .values()
            .map(|active| {
                format!(
                    "{} {}",
                    format_drive_display(active.drive),
                    active.mode.label_zh()
                )
            })
            .collect();
        inner.message = format!(
            "{} 个任务进行中（{}）",
            inner.active.len(),
            labels.join("；")
        );
        return;
    }
    if let Some(pending) = inner.pending.values().next() {
        let seconds = remaining_seconds(pending.due_at);
        inner.phase = "waiting".to_string();
        inner.message = if inner.pending.len() == 1 {
            format!(
                "光驱 {} 检测到可自动处理的{}，{seconds} 秒后开始自动任务（等待中可取消）",
                format_drive_display(pending.drive),
                pending.mode.disc_label()
            )
        } else {
            format!(
                "{} 个光驱等待延迟结束（光驱 {} 最先在 {seconds} 秒后开始）",
                inner.pending.len(),
                format_drive_display(pending.drive)
            )
        };
        return;
    }
    if let Some(scan) = &inner.startup_scan {
        inner.phase = "waiting".to_string();
        inner.message = scan.message();
        return;
    }
    if let Some(queued) = inner.queue.front() {
        inner.phase = "queued".to_string();
        inner.message = format!(
            "{} 个光驱在 FIFO 队列等待活动槽位（下一个：光驱 {}，{}）",
            inner.queue.len(),
            format_drive_display(queued.plan.drive),
            queued.plan.run.label_zh()
        );
    } else if !inner.reviews.is_empty() {
        inner.phase = "review".to_string();
        inner.message = format!(
            "{} 个光驱等待人工选片，请选择标题或忽略本次抓取",
            inner.reviews.len()
        );
    }
}

/// 追加事件并裁剪长度（最新在前）。
fn push_event_locked(
    inner: &mut HeadlessInner,
    level: &str,
    phase: &str,
    message: String,
    drive: Option<char>,
    job_id: Option<&str>,
) {
    inner.events.push_front(HeadlessEventDto {
        at: now_iso(),
        level: level.to_string(),
        phase: phase.to_string(),
        message,
        drive: drive.map(format_drive_id),
        job_id: job_id.map(str::to_string),
    });
    while inner.events.len() > MAX_EVENTS {
        inner.events.pop_back();
    }
}

/// 当前时间（UTC ISO-8601；与其它模块一致）。
pub(crate) fn now_iso() -> String {
    crate::deps::manifest::system_time_to_iso8601(SystemTime::now())
}

// ─────────────────────────────────────────────────────────────────────────────
// DTO 组装 / 触发入口
// ─────────────────────────────────────────────────────────────────────────────

fn status_dto(loaded: &config::LoadedSettings, snapshot: HeadlessSnapshot) -> HeadlessStatusDto {
    HeadlessStatusDto {
        trigger_state: snapshot.trigger_state,
        settings: loaded.settings.clone(),
        settings_revision: config::settings_revision(&loaded.settings),
        settings_path: loaded.path.display().to_string(),
        warning: loaded.warning.clone(),
        phase: snapshot.phase,
        message: snapshot.message,
        active: snapshot.active,
        pending_delay_seconds: snapshot.pending_delay_seconds,
        drive: snapshot.drive.map(format_drive_id),
        mode: snapshot.mode.map(|mode| mode.as_str().to_string()),
        job_id: snapshot.job_id,
        destination: snapshot.destination,
        last_error: snapshot.last_error,
        last_result: snapshot.last_result,
        last_insert: snapshot.last_insert.map(|last| HeadlessDiscDto {
            drive: format_drive_id(last.drive),
            disc_kind: last.kind.as_str().to_string(),
            disc_kind_label: last.kind.label_zh().to_string(),
            label: last.label,
            at: last.at,
        }),
        events: snapshot.events,
        active_runs: snapshot.active_runs,
        queued_drives: snapshot.queued_drives,
        pending_drives: snapshot.pending_drives,
        reviews: snapshot
            .reviews
            .into_iter()
            .map(Arc::unwrap_or_clone)
            .collect(),
    }
}

/// 读取设置 + 运行状态（统一入口/控制器共用）。
pub(crate) fn status_for_runtime(runtime: &Arc<EngineRuntime>) -> HeadlessStatusDto {
    let loaded = config::read_settings(&ProbeEnv::from_process());
    status_dto(&loaded, runtime.headless.snapshot())
}

/// watcher 插盘回调入口（`runtime::start_disc_watcher` 接线；内部只做廉价判断并起后台线程）。
pub fn on_disc_inserted(runtime: &Arc<EngineRuntime>, event: &DiscChangeEvent) {
    controller::on_disc_inserted(runtime, event);
}

/// watcher 识别更新回调入口：刷新最近插盘记录；插入时类型未识别的盘第一次补全类型时
/// 补发一次自动处理判断（一次性，避免同一张盘重复启动）。
pub fn on_disc_updated(runtime: &Arc<EngineRuntime>, event: &DiscChangeEvent) {
    controller::on_disc_updated(runtime, event);
}

/// watcher 弹盘回调入口：作废该光驱的待选片请求、等待、排队和活动任务，并清理插盘记录。
pub fn on_disc_ejected(runtime: &Arc<EngineRuntime>, event: &DiscChangeEvent) {
    controller::on_disc_ejected(runtime, event);
}

/// 应用启动扫描入口（`processExistingOnLaunch`，默认关闭）。
///
/// 在 watcher 接线之后调用一次：立即返回，延迟/介质扫描/决策都在后台线程完成；开关关闭或
/// 进程内已扫描过时只写 debug 日志，不访问光驱。
pub fn on_app_startup(runtime: &Arc<EngineRuntime>) {
    controller::on_app_startup(runtime);
}

/// 应用退出：停止所有等待/排队/活动任务（幂等；由 `EngineRuntime::shutdown` 调用）。
pub fn shutdown(runtime: &Arc<EngineRuntime>) {
    let state = &runtime.headless;
    let actives = state.begin_shutdown();
    if actives.is_empty() {
        logging::record_debug("headless", "应用退出：Headless 无活动任务");
        return;
    }
    for active in &actives {
        if let Some(job_id) = active.job_id.as_deref() {
            if let Err(error) = controller::cancel_backend(runtime, active.mode, job_id) {
                logging::record_debug(
                    "headless",
                    format!("应用退出：请求取消 Headless 任务失败（可能已收尾）：{error}"),
                );
            }
        }
        logging::record_info(
            "headless",
            format!(
                "应用退出：Headless 自动任务已停止（光驱 {}:，{}；不再弹仓）",
                active.drive,
                active.mode.label_zh()
            ),
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 统一入口（WebUI IPC / CLI / 桌面 shell 共用；无 GUI 依赖）
// ─────────────────────────────────────────────────────────────────────────────

/// 读取 Headless 设置 + 当前状态（不访问光驱、不启动任何任务）。
pub fn headless_settings_get(runtime: &Arc<EngineRuntime>) -> Result<HeadlessStatusDto, String> {
    Ok(status_for_runtime(runtime))
}

/// 保存 Headless 设置（整体替换）。
///
/// - 保存全局设置会取消已识别盘的延迟倒计时。单独修改光驱策略只取消受影响的待处理任务。
///   活动任务继续运行，队列按新并发设置补位，
///   启动扫描和后续触发使用新设置。
/// - `mode` / `mkvScope` / `cdAudioMode` / `webhookUrl` 非法或输出目录为相对路径
///   → `[HEADLESS_INVALID]`；数值越界按字段钳制并在 `warning` 中说明。
/// - 桌面 shell 通过 [`crate::runtime::HostHooks`] 注入的 hook 立即同步 close-to-tray /
///   start-on-login；失败只写入 warning/日志（不阻断保存）。Headless/CLI 没有 hook，保持纯数据保存。
pub fn headless_settings_set(
    runtime: &Arc<EngineRuntime>,
    settings: HeadlessSettings,
) -> Result<HeadlessStatusDto, String> {
    headless_settings_set_checked(runtime, settings, None, false)
}

/// Save the complete settings snapshot. Older WebUI clients omit the per-drive
/// map, so merge that field from disk while holding the writer lock.
pub fn headless_settings_set_checked(
    runtime: &Arc<EngineRuntime>,
    settings: HeadlessSettings,
    expected_revision: Option<&str>,
    preserve_policies: bool,
) -> Result<HeadlessStatusDto, String> {
    let env = ProbeEnv::from_process();
    let (previous, mut loaded) =
        config::save_settings_checked(&env, &settings, expected_revision, preserve_policies)?;
    let state = &runtime.headless;
    if state.settings_changed(
        &previous,
        &loaded.settings,
        crate::commands::drive_policy_key,
    ) {
        state.record_event(
            "warn",
            "cancelling",
            "设置已保存，已取消受影响的等待、排队或待选片任务".to_string(),
            None,
            None,
        );
        logging::record_info("headless", "Headless 设置已保存，已取消受影响的待处理任务");
    }
    if loaded.settings.effective_max_concurrent() > previous.effective_max_concurrent() {
        controller::dispatch_queued_runs(runtime, state, &loaded.settings);
    }
    if let Some(shell_warning) = runtime
        .host_hooks
        .notify_headless_settings_saved(&loaded.settings)
    {
        logging::record_warn("shell", shell_warning.clone());
        loaded.warning = Some(match loaded.warning.take() {
            Some(existing) => format!("{existing}；{shell_warning}"),
            None => shell_warning,
        });
    }
    Ok(status_dto(&loaded, state.snapshot()))
}

/// 当前 Headless 状态（设置 + 阶段 + 最近结果/事件；纯内存读取 + 设置文件读取）。
pub fn headless_status(runtime: &Arc<EngineRuntime>) -> HeadlessStatusDto {
    status_for_runtime(runtime)
}

/// 立即试运行一次（真实启动一次 MakeMKV/cyanrip；V2 无 dry-run）。
///
/// - 不要求 `enabled` / `videoEnabled` / `cdEnabled`（这是用户显式操作），但仍受盘类型设置、
///   输出目录、最大并发、设备租约与同盘互斥约束；
/// - `drive` 省略时使用最近一次 Inserted 记录的光驱（watcher 内存状态）；
/// - 启动成功后立即返回，后续进度/终态/弹仓/Webhook 由后台线程继续，`headless_status` 可轮询。
pub fn headless_run_now(
    runtime: &Arc<EngineRuntime>,
    drive: Option<String>,
) -> Result<HeadlessStatusDto, String> {
    controller::run_now(runtime, drive.as_deref())
}

/// 提交待确认光盘的显式标题编号。`None` 表示忽略本次抓取，空列表无效。
pub fn headless_resolve_review(
    runtime: &Arc<EngineRuntime>,
    review_id: String,
    title_ids: Option<Vec<u32>>,
) -> Result<HeadlessStatusDto, String> {
    controller::resolve_review(runtime, &review_id, title_ids)?;
    Ok(status_for_runtime(runtime))
}

/// 取消 Headless 自动任务（V2：可选 `drive`）。
///
/// - `drive = None`：取消启动扫描和所有等待、待选片、排队及活动任务；
/// - `drive = Some("F")`：取消光驱 `F` 的上述工作，并将其排除在当前启动扫描之外。
///
/// 没有匹配任务 → `[HEADLESS_NO_ACTIVE_JOB]`。
pub fn headless_cancel(
    runtime: &Arc<EngineRuntime>,
    drive: Option<String>,
) -> Result<HeadlessStatusDto, String> {
    controller::cancel(runtime, drive.as_deref())
}
