//! 标题探测编排（R61）：`info disc:9999` 短超时扫描 → `info <source>` 实时进度/HK/超时/取消。
//!
//! ## 为什么需要本模块
//!
//! R58 的探测是「一个阻塞 invoke，全程无事件」：真机点「探测标题」后 `makemkvcon64` 卡死
//! >4 分钟，UI 既没有「探测中… 已 N 秒」、也没有 HK 横幅、更没有取消入口；deadline 的
//! kill 又阻塞在 `child.wait()`（见 [`crate::makemkv::runner`] 模块文档）。本模块把探测
//! 拆成可注入、可离线单测的两阶段编排：
//!
//! 1. **DRV 扫描**（仅物理光驱）：`info disc:9999` 使用**独立超时**
//!    （[`DEFAULT_DRIVE_SCAN_TIMEOUT`] = 60s / [`DEFAULT_DRIVE_SCAN_IDLE_TIMEOUT`] = 45s），
//!    超时/取消立即失败，绝不拖住后面的标题读取；
//! 2. **来源解析**：由命令层注入的 `build_info` 闭包根据扫描事件计算 `disc:N` 并构造
//!    `info` 命令（ISO/目录来源直接构造）；
//! 3. **标题读取**：`info disc:N` 使用 [`RunLimits`] + [`ProbeRetryPolicy`]（默认 90s 整体
//!    超时 / 35s HK 停滞 / 120s HK 硬失败），通过 [`run_command`] 实时把行交给
//!    [`ProbeSignal`]；阶段变化与 HK 状态（`MSG:3338` 后 35s 无新行 → 横幅；120s → kill +
//!    `HkUnavailable`）推给命令层，UI 收到 `discprobe://event` 后可显示「已 N 秒」并取消。
//!
//! ## R117：静默快速检测 + 自动静默重试（替代硬等 90s）
//!
//! 真机实测 UHD 盘 `info` 在输出标题/流信息后完全静默，旧实现只能硬等 90s 整体超时；
//! 另有一次 160s 无输出 hang 前存在**手动残留 makemkvcon PID**。因此 `info` 阶段启用通用静默 watchdog：
//!
//! - 首条输出后 [`DEFAULT_STALL_AFTER_FIRST_OUTPUT`]（25s）/ 启动阶段
//!   [`DEFAULT_STARTUP_STALL`]（20s）无新 robot 输出 → runner kill 整棵进程树
//!   （Job Object）并返回 [`AbortReason::Stalled`]；
//! - 在**同一探测槽位/租约**内自动重试 `info`（[`DEFAULT_PROBE_RETRIES`] = 1、上限
//!   [`MAX_PROBE_RETRIES`] = 2；请求可用 `stallDetectSeconds`/`startupStallSeconds`/
//!   `autoRetryStalls`/`probeTotalBudgetMs` 覆盖），进度事件明确
//!   「MakeMKV 静默 Xs，已自动重试 x/y（无需操作）」；
//! - 不重试：用户取消 / 弹盘（CancelFlag） / 探测槽位或租约失效（`retry_allowed` 为假）/
//!   HK 硬失败（`HkUnavailable`，仍走 HK 专用 35s/120s，不重复触发普通重试）/ kill 未确认
//!   （避免重复占用光驱）/ 整体超时（`[MAKEMKV_TIMEOUT]`）与总预算
//!   [`DEFAULT_PROBE_TOTAL_BUDGET`]（150s，硬上限）耗尽；
//! - 静默/重试/终止事件用 R116 日志中心 target=`makemkv.probe` 记录（不刷屏；
//!   只记秒数/robot code/尝试次数，不写盘片内容与路径）。
//!
//! ## 测试边界
//!
//! 单测用 `fake_runner`（虚拟时钟 + 脚本化进程）注入「3338 后挂死 / 完全无输出挂死 /
//! 静默后重试成功 / 两轮静默 / 正常输出」时间线，**不运行真实 makemkvcon、不访问光驱**。

use std::time::{Duration, Instant};

use crate::makemkv::command::MakemkvCommand;
use crate::makemkv::hk::{HkSignal, HkSnapshot};
use crate::makemkv::parser::RobotEvent;
use crate::makemkv::runner::{
    AbortReason, CancelFlag, Clock, CommandRun, ProcessSpawner, RunLimits, SalvageHooks,
    SpawnFailure, run_command, run_command_with_salvage,
};

/// `info disc:9999`（DRV 盘符映射）的独立整体超时。
///
/// R4：真机 `G:`（BD-RE）+ `H:`（USB Audio CD）上，MakeMKV 重试 Audio CD 的不可读数据
/// 扇区时该命令**合法耗时约 30s**；旧的 20s 会让每次 `makemkv_cli_drives` 都在 ~17s 被
/// 误杀。60s 覆盖该时间线且仍保证有界返回。
pub const DEFAULT_DRIVE_SCAN_TIMEOUT: Duration = Duration::from_secs(60);

/// `info disc:9999` 的空闲超时（长时间无输出视为挂死）。
///
/// R4：真机扫描中段存在约 **26s 完全静默**（驱动层重试数据扇区），旧的 15s 空闲超时
/// 会在合法扫描中途误杀；45s 留出足够余量，同时仍能识别真正挂死的进程。
pub const DEFAULT_DRIVE_SCAN_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// R117：`info` 阶段**首条输出后**的通用静默阈值（25s 无任何新 robot 输出 → 判定卡死）。
///
/// 与 HK 专用 35s/120s 分离：HK 下载进行中由 HK 状态机负责（不触发本阈值）；
/// 该阈值只覆盖「与 HK 无关的静默」以及「HK 阶段已越过后的静默」。
pub const DEFAULT_STALL_AFTER_FIRST_OUTPUT: Duration = Duration::from_secs(25);

/// R117：`info` 阶段**启动阶段**（尚未收到首条输出）的静默阈值（20s → 判定卡死）。
pub const DEFAULT_STARTUP_STALL: Duration = Duration::from_secs(20);

/// R117：请求可覆盖的静默阈值范围（秒；便于真机根因确认后调参）。
pub const MIN_STALL_AFTER_FIRST_OUTPUT: Duration = Duration::from_secs(10);
/// [`MIN_STALL_AFTER_FIRST_OUTPUT`] 的上限。
pub const MAX_STALL_AFTER_FIRST_OUTPUT: Duration = Duration::from_secs(45);
/// 启动阶段静默阈值下限。
pub const MIN_STARTUP_STALL: Duration = Duration::from_secs(5);
/// 启动阶段静默阈值上限。
pub const MAX_STARTUP_STALL: Duration = Duration::from_secs(30);

/// R117：单次探测默认自动静默重试次数（0 = 关闭；只做静默检测后报 `[MAKEMKV_STALLED]`）。
pub const DEFAULT_PROBE_RETRIES: u8 = 1;

/// R117：自动静默重试次数上限（需求：默认 1 次、可配置上限 2）。
pub const MAX_PROBE_RETRIES: u8 = 2;

/// R117：`info` 阶段总时长硬上限（含全部自动重试；默认 150s，仍受单次整体超时保护）。
pub const DEFAULT_PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(150);

/// R118：salvage 短静默窗口（默认 2.5s）：robot 输出已完整后无新输出达到该时长 →
/// 判定「输出完整但退出阻塞」，kill 并回收已解析标题（[`ProbeReport::salvaged`]）。
pub const DEFAULT_SALVAGE_AFTER: Duration = Duration::from_millis(2500);

/// salvage 窗口允许范围（请求可覆盖；避免把正常读盘间隙误判为收尾阻塞）。
pub const MIN_SALVAGE_AFTER: Duration = Duration::from_millis(500);
/// [`MIN_SALVAGE_AFTER`] 的上限。
pub const MAX_SALVAGE_AFTER: Duration = Duration::from_secs(10);

/// R117：总时长硬上限的允许范围（请求可覆盖；诊断/调参用）。
pub const MIN_PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(60);
/// [`MIN_PROBE_TOTAL_BUDGET`] 的上限。
pub const MAX_PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(300);

/// R117：`info` 阶段通用静默 watchdog + 自动静默重试策略。
///
/// **设计要点**：
/// - `info` 阶段启用通用静默检测（替代「硬等 90s」）：首条输出后 25s、启动阶段 20s；
/// - 判定卡死后由 [`run_probe`] kill 当前进程（runner 的 Job Object 整树终止）并在**同一
///   探测槽位/租约**内自动重试（默认 1 次、上限 2）；
/// - HK 下载进行中的静默仍走 HK 专用 35s/120s，**不**触发普通重试；
/// - 用户取消 / 弹盘 / 槽位/租约失效 / HK 硬失败 / kill 未确认 → 不重试；
/// - `total_budget` 是含重试的总时长硬上限（超时由单次 runner 整体超时兜底为
///   `[MAKEMKV_TIMEOUT]`，不会无限重试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeRetryPolicy {
    /// 最大自动重试次数（钳制到 `0..=`[`MAX_PROBE_RETRIES`]）。
    pub max_retries: u8,
    /// 首条输出后的静默判定阈值。
    pub stall_after_first_output: Duration,
    /// 启动阶段（首条输出前）的静默判定阈值。
    pub startup_stall: Duration,
    /// `info` 阶段总时长硬上限（含重试）。
    pub total_budget: Duration,
    /// R118：**salvage** 短静默窗口：robot 输出已完整（TCOUNT + 全部 title 的
    /// TINFO/SINFO 到齐）后，该窗口内无新输出 → 视为「退出前光驱收尾阻塞」，kill 并回收
    /// 已解析标题（`[MAKEMKV_SALVAGED]`）。`None` = 关闭 salvage，只走静默重试。
    ///
    /// 与 `stall_after_first_output` 分开：salvage 只作用于「输出完整」的收尾阻塞
    /// （真机证据：hung/成功输出逐字节相同，末行 `SINFO:0,12,42`），不改变 25s 静默重试。
    pub salvage_after: Option<Duration>,
}

impl Default for ProbeRetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_PROBE_RETRIES,
            stall_after_first_output: DEFAULT_STALL_AFTER_FIRST_OUTPUT,
            startup_stall: DEFAULT_STARTUP_STALL,
            total_budget: DEFAULT_PROBE_TOTAL_BUDGET,
            salvage_after: Some(DEFAULT_SALVAGE_AFTER),
        }
    }
}

impl ProbeRetryPolicy {
    /// 本次探测最多执行几次 `info`（1 = 不重试）。
    pub fn max_attempts(&self) -> u8 {
        self.max_retries.min(MAX_PROBE_RETRIES).saturating_add(1)
    }

    /// 钳制到产品允许范围（请求层解析后再调用一次，防御直接构造的调用方）。
    pub fn clamped(mut self) -> Self {
        self.max_retries = self.max_retries.min(MAX_PROBE_RETRIES);
        self.stall_after_first_output = self
            .stall_after_first_output
            .clamp(MIN_STALL_AFTER_FIRST_OUTPUT, MAX_STALL_AFTER_FIRST_OUTPUT);
        self.startup_stall = self
            .startup_stall
            .clamp(MIN_STARTUP_STALL, MAX_STARTUP_STALL);
        self.total_budget = self
            .total_budget
            .clamp(MIN_PROBE_TOTAL_BUDGET, MAX_PROBE_TOTAL_BUDGET);
        self.salvage_after = self
            .salvage_after
            .map(|after| after.clamp(MIN_SALVAGE_AFTER, MAX_SALVAGE_AFTER));
        self
    }
}

/// 探测阶段（`discprobe://event.phase` 的进度值；终态由命令层追加 done/error/cancelled）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbePhase {
    /// 准备中（校验请求/解析 MakeMKV 路径）。
    Starting,
    /// 枚举 MakeMKV 光驱（`info disc:9999`，物理光驱）。
    DriveScan,
    /// 读取标题列表（`info <source>`）。
    Probing,
    /// R117：通用静默 watchdog 判定疑似卡死（即将终止并自动重试）。
    StallDetected,
    /// R117：已在同一探测槽位/租约内重启 `info`（自动静默重试中）。
    Retrying,
}

impl ProbePhase {
    /// 稳定字符串（前端 `discprobe://event.phase`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::DriveScan => "driveScan",
            Self::Probing => "probing",
            Self::StallDetected => "stallDetected",
            Self::Retrying => "retrying",
        }
    }
}

/// 探测期间实时信号（命令层转成 `discprobe://event`）。
///
/// - [`ProbeSignal::Phase`]：阶段变化（UI 显示「探测中… 已 N 秒」+ 阶段文案）；
/// - [`ProbeSignal::Hk`]：HK 状态变化（下载开始/失败/停滞/恢复），`snapshot` 可直接映射为
///   `HkDownloadDto`（含 guidance/workaroundHosts），只要 `stalled=true` UI 就展示横幅。
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeSignal {
    /// 阶段变化（`message` 为可直接展示的中文说明）。
    Phase {
        /// 新阶段。
        phase: ProbePhase,
        /// 中文说明。
        message: String,
    },
    /// HK 状态变化。
    Hk {
        /// 当前是否处于停滞（UI 横幅依据）。
        stalled: bool,
        /// 已静默秒数（停滞/恢复时）。
        silent_seconds: Option<u64>,
        /// 展示文本（含指引提示，应用不会自动改网络）。
        message: String,
        /// 该时刻的完整 HK 快照（命令层映射 DTO）。
        snapshot: HkSnapshot,
    },
    /// R117：通用静默 watchdog 判定疑似卡死（即将 kill 当前进程；下一事件为 [`Self::Retry`] 或终态）。
    Stall {
        /// 已静默秒数（判定时）。
        silent_seconds: u64,
        /// 本次是第几次 `info` 尝试（1 = 首轮）。
        attempt: u8,
        /// 本次探测最多尝试次数（含重试）。
        max_attempts: u8,
        /// 判定阈值（秒）。
        threshold_seconds: u64,
        /// 是否启动阶段（尚无首条 robot 输出）。
        startup: bool,
        /// 最后一条 robot `MSG` code（诊断；无则 `None`）。
        last_message_code: Option<u32>,
        /// 可直接展示的中文说明。
        message: String,
    },
    /// R117：已在同一探测槽位/租约内重启 `info`（自动静默重试中）。
    Retry {
        /// 本次自动重试是第几轮（1 = 第一次自动重试）。
        attempt: u8,
        /// 最大自动重试次数。
        max_attempts: u8,
        /// 触发重试的静默秒数。
        silent_seconds: u64,
        /// 可直接展示的中文说明（含「无需操作」）。
        message: String,
    },
}

/// `info disc:9999` 的扫描结果（供命令层解析 DRV 行）。
#[derive(Debug, Clone, PartialEq)]
pub struct ScanOutcome {
    /// 解析成功的 robot 事件（按行顺序）。
    pub events: Vec<RobotEvent>,
    /// 原始 robot 输出（诊断用）。
    pub log: String,
    /// 退出码（被 kill 时可能为 `None`）。
    pub exit_code: Option<i32>,
    /// 提前终止原因（正常结束为 `None`）。
    pub abort: Option<AbortReason>,
    /// 耗时。
    pub elapsed: Duration,
}

/// 探测报告（`info` 已完成；`info.abort` 非空表示超时/取消/HK 失败）。
#[derive(Debug, Clone)]
pub struct ProbeReport<T> {
    /// 扫描结果（ISO/目录来源为 `None`）。
    pub scan: Option<ScanOutcome>,
    /// 命令层在 `build_info` 里产出的上下文（来源/盘符/disc index 等）。
    pub context: T,
    /// `info` 解析成功的事件（按行顺序，未截断）。
    pub events: Vec<RobotEvent>,
    /// `info` 命令结果（含 abort/log/hk/exit code）。
    ///
    /// R117：发生自动静默重试时，这里是**最后一次尝试**的结果（失败时为最终失败尝试；
    /// 成功时为成功那次）；`events` 同理。
    pub info: CommandRun,
    /// 探测总耗时（含扫描阶段 + 全部自动重试）。
    pub elapsed: Duration,
    /// R117：实际执行的 `info` 尝试次数（1 = 首轮成功/失败，未重试）。
    pub attempts: u8,
    /// R117：实际执行的自动重试轮数（= `attempts - 1`）。
    pub retry_rounds: u8,
    /// R118：本次是否 **salvage 成功**（robot 输出完整、进程退出阻塞，kill 已确认并回收标题）。
    ///
    /// `false` 但 `info.abort == Salvaged` 表示 kill 未确认（命令层按
    /// `[MAKEMKV_KILL_UNCONFIRMED]` 失败处理，**不得**把结果当成功）。
    pub salvaged: bool,
    /// R118：最后一次尝试的 robot 输出是否已完整（TCOUNT + 全部 title 的 TINFO/SINFO 到齐）。
    pub output_complete: bool,
}

/// 探测失败（阶段早于 `info` 正常结束）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeFailure {
    /// 进程 spawn 失败（`[MAKEMKV_SPAWN_FAILED]`）。
    Spawn(SpawnFailure),
    /// `info disc:9999` 被提前终止（超时/取消/HK 失败）。
    DriveScanTerminated(AbortReason),
    /// 来源解析失败（命令层构造的 `[CODE] 中文说明`，原样透传）。
    Source(String),
}

impl ProbeFailure {
    /// 是否用户取消（命令层映射 `[MAKEMKV_CANCELLED]`，不是失败态）。
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::DriveScanTerminated(AbortReason::Cancelled))
    }
}

/// 运行一条扫描命令并收集事件（`info disc:9999`；也可被抓取启动路径复用）。
pub fn run_scan_command(
    command: &MakemkvCommand,
    spawner: &dyn ProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    limits: &RunLimits,
) -> Result<ScanOutcome, SpawnFailure> {
    let mut events = Vec::new();
    let run = run_command(
        command,
        spawner,
        limits,
        clock,
        cancel,
        &mut |event, _now| events.push(event.clone()),
        &mut |_, _| {},
    )?;
    Ok(ScanOutcome {
        events,
        log: run.log,
        exit_code: run.exit_code,
        abort: run.abort,
        elapsed: run.elapsed,
    })
}

/// 执行一次完整探测：可选 DRV 扫描 → 来源解析 → `info` 标题读取（带实时信号）。
///
/// `build_info` 由命令层注入：收到扫描结果（或 `None`）后校验盘符/构造 `info` 命令，
/// 失败时返回 `[CODE] 中文说明`（原样透传为 [`ProbeFailure::Source`]）。
///
/// R117：`info` 阶段启用**通用静默 watchdog + 自动静默重试**（默认 1 次、上限 2，见
/// [`ProbeRetryPolicy`]）：
/// - 首条输出后 `stall_after_first_output`（默认 25s）/ 启动阶段 `startup_stall`
///   （默认 20s）无任何新 robot 输出 → runner kill 整棵进程树并返回
///   [`AbortReason::Stalled`]；
/// - 若 `attempts < max_attempts` 且 `retry_allowed()` 为真、未被取消、kill 已确认、
///   总预算未耗尽 → **同一探测槽位/租约内**重新 spawn `info`（不重新扫描/不重新申请租约），
///   并通过 [`ProbeSignal::Stall`]/[`ProbeSignal::Retry`] 告知前端「已自动重试 x/y（无需操作）」；
/// - 重试成功正常返回；重试后仍静默 → 返回 [`AbortReason::Stalled`]，命令层映射
///   `[MAKEMKV_STALLED]` 结构化诊断；
/// - HK 硬失败（`HkUnavailable`）、取消、弹盘/槽位失效、总预算/整体超时 → 不重试。
#[allow(clippy::too_many_arguments)]
pub fn run_probe<T>(
    scan_command: Option<&MakemkvCommand>,
    scan_limits: &RunLimits,
    info_limits: &RunLimits,
    retry: &ProbeRetryPolicy,
    spawner: &dyn ProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    retry_allowed: &dyn Fn() -> bool,
    build_info: &mut dyn FnMut(Option<&ScanOutcome>) -> Result<(MakemkvCommand, T), String>,
    on_signal: &mut dyn FnMut(ProbeSignal),
) -> Result<ProbeReport<T>, ProbeFailure> {
    let started = clock.now();
    let retry = retry.clamped();
    on_signal(ProbeSignal::Phase {
        phase: ProbePhase::Starting,
        message: "正在准备探测（校验请求 / 解析 MakeMKV 路径）…".to_string(),
    });

    let scan = match scan_command {
        None => None,
        Some(command) => {
            // R70 Nit 10：进入扫描前先检查取消令牌——旧实现会先 spawn 一个 makemkvcon，
            // 等 runner 第一轮才中止；已取消时直接返回 cancelled，不再无谓拉起进程。
            // （`info` 阶段不做该前置检查：命令层依赖 `info.abort == Cancelled` 归终态，
            // runner 首轮检查即可，且不改变既有终止语义。）
            if cancel.is_cancelled() {
                return Err(ProbeFailure::DriveScanTerminated(AbortReason::Cancelled));
            }
            on_signal(ProbeSignal::Phase {
                phase: ProbePhase::DriveScan,
                message: format!(
                    "正在枚举 MakeMKV 光驱（info disc:9999，{}s 独立超时）…",
                    scan_limits
                        .overall_timeout
                        .map(|limit| limit.as_secs())
                        .unwrap_or(DEFAULT_DRIVE_SCAN_TIMEOUT.as_secs())
                ),
            });
            let outcome = run_scan_command(command, spawner, clock, cancel, scan_limits)
                .map_err(ProbeFailure::Spawn)?;
            if let Some(abort) = outcome.abort {
                return Err(ProbeFailure::DriveScanTerminated(abort));
            }
            Some(outcome)
        }
    };

    let (mut info_command, context) = build_info(scan.as_ref()).map_err(ProbeFailure::Source)?;
    // MakeMKV 2.0.0 在部分 BD+ 光盘上以 `--minlength=0` 探测时会在 BD+ 处理阶段
    // 0xC0000005（实测直接命令可复现）。这不是本应用参数错误，但会让标题列表无法读取；
    // 首次崩溃后自动改用安全的 10s 下限重试一次。10s 以下的花絮会暂时不显示。
    let mut bdplus_crash_fallback_used = false;

    on_signal(ProbeSignal::Phase {
        phase: ProbePhase::Probing,
        message: format!(
            "正在读取标题列表（makemkvcon info；首条输出后静默 {}s / 启动阶段 {}s 将自动重试）…",
            retry.stall_after_first_output.as_secs(),
            retry.startup_stall.as_secs()
        ),
    });

    // R117：总时长硬上限（含全部自动重试）。每次尝试的整体超时取
    // `min(用户配置的超时, 剩余总预算)`，预算耗尽时由 runner 以 `[MAKEMKV_TIMEOUT]` 终止。
    let info_deadline = clock.now().checked_add(retry.total_budget);
    let max_attempts = retry.max_attempts();
    let mut attempts: u8 = 0;
    let mut last_events: Vec<RobotEvent> = Vec::new();
    let mut last_run: Option<CommandRun> = None;

    loop {
        attempts = attempts.saturating_add(1);
        let mut attempt_limits = *info_limits;
        attempt_limits.stall_abort_after = Some(retry.stall_after_first_output);
        attempt_limits.startup_stall_abort_after = Some(retry.startup_stall);
        if let Some(deadline) = info_deadline {
            let remaining = deadline.saturating_duration_since(clock.now());
            attempt_limits.overall_timeout = Some(match info_limits.overall_timeout {
                Some(limit) => limit.min(remaining),
                None => remaining,
            });
            // 剩余预算已不足以拉起一次探测：不再 spawn（交由上一次尝试的 Stalled/Timeout 结论收尾）。
            if remaining <= Duration::from_secs(1) && attempts > 1 {
                log_retry_skipped("总时长硬上限/预算耗尽", &retry, attempts, max_attempts);
                break;
            }
        }

        let (run, attempt_events) = {
            let mut events = Vec::new();
            let mut on_event = |event: &RobotEvent, _now: Instant| events.push(event.clone());
            let mut on_hk = |signal: HkSignal, snapshot: HkSnapshot| {
                on_signal(ProbeSignal::Hk {
                    stalled: snapshot.stalled,
                    silent_seconds: snapshot.silent_for.map(|silent| silent.as_secs()),
                    message: hk_signal_message(signal, &snapshot),
                    snapshot,
                });
            };
            let run = match retry.salvage_after {
                // R118：输出完整但退出阻塞 → 短窗口 salvage（kill 后回收已解析标题）。
                Some(after) => {
                    // 先落成 fn 指针再取引用，避免 fn item → &dyn Fn 的强制转换歧义。
                    let is_complete: fn(&[RobotEvent]) -> bool = robot_output_complete;
                    let hooks = SalvageHooks {
                        after,
                        is_complete: &is_complete,
                    };
                    run_command_with_salvage(
                        &info_command,
                        spawner,
                        &attempt_limits,
                        clock,
                        cancel,
                        &mut on_event,
                        &mut on_hk,
                        &hooks,
                    )
                }
                None => run_command(
                    &info_command,
                    spawner,
                    &attempt_limits,
                    clock,
                    cancel,
                    &mut on_event,
                    &mut on_hk,
                ),
            }
            .map_err(ProbeFailure::Spawn)?;
            (run, events)
        };

        // MakeMKV 2.0.0 + BD+ + `--minlength=0` 的已知崩溃：受控重试一次。
        // 只拦截 0xC0000005，且只在 minlength 确为 0 时；不掩盖其它退出码/取消/停滞。
        const MAKEMKV_BDPLUS_CRASH: i32 = -1073741819;
        if run.exit_code == Some(MAKEMKV_BDPLUS_CRASH)
            && !bdplus_crash_fallback_used
            && info_command.minlength_seconds() == Some(0)
        {
            bdplus_crash_fallback_used = true;
            info_command = info_command.with_minlength(10);
            last_events = attempt_events;
            on_signal(ProbeSignal::Phase {
                phase: ProbePhase::Probing,
                message: "MakeMKV 2.0.0 在 BD+ 处理阶段崩溃（--minlength=0）：已自动改用 --minlength=10 重试一次；10 秒以下花絮可能不显示。".to_string(),
            });
            continue;
        }

        let Some(reason) = run.abort else {
            // 正常结束（重试成功也走这里）：正常返回。
            last_run = Some(run);
            last_events = attempt_events;
            break;
        };

        // R118：salvage——robot 输出已完整、进程退出阻塞，runner 已 kill；
        // kill 未确认时命令层会按 `[MAKEMKV_KILL_UNCONFIRMED]` 失败处理，绝不返回 salvage 成功。
        if reason == AbortReason::Salvaged {
            let output_complete = robot_output_complete(&attempt_events);
            log_salvage(&run, attempts, output_complete);
            on_signal(ProbeSignal::Phase {
                phase: ProbePhase::Probing,
                message: "MakeMKV 输出已完整但进程退出阻塞：已终止残留进程并回收标题列表（无需操作）…"
                    .to_string(),
            });
            last_run = Some(run);
            last_events = attempt_events;
            break;
        }

        last_events = attempt_events;
        let silent_seconds = u64::try_from(run.silent_for.as_secs()).unwrap_or(u64::MAX);
        // R117/R119????????????????????? Stall ??/???
        // ?????????? UI/?????? retry_rounds?????? 2 ??????
        let startup = !run.first_output_seen;
        let threshold_seconds = if startup {
            retry.startup_stall.as_secs()
        } else {
            retry.stall_after_first_output.as_secs()
        };
        if reason == AbortReason::Stalled {
            on_signal(ProbeSignal::Phase {
                phase: ProbePhase::StallDetected,
                message: stall_signal_message(silent_seconds, startup, threshold_seconds),
            });
            on_signal(ProbeSignal::Stall {
                silent_seconds,
                attempt: attempts,
                max_attempts,
                threshold_seconds,
                startup,
                last_message_code: run.last_message_code,
                message: stall_signal_message(silent_seconds, startup, threshold_seconds),
            });
        }
        let planning_retry = reason == AbortReason::Stalled
            && attempts < max_attempts
            && !cancel.is_cancelled()
            && !run.kill_unconfirmed
            && retry_allowed()
            && info_deadline
                .map(|deadline| {
                    deadline.saturating_duration_since(clock.now()) > Duration::from_secs(1)
                })
                .unwrap_or(true);

        if !planning_retry {
            // R117：静默 watchdog 命中但不重试时，写清原因（日志不刷屏：每次探测最多一条）。
            if reason == AbortReason::Stalled {
                let skip = if run.kill_unconfirmed {
                    "kill 未确认（进程可能卡在内核驱动 IRP），跳过自动重试以避免重复占用光驱"
                } else if cancel.is_cancelled() {
                    "用户取消/弹盘/退出，跳过自动重试"
                } else if attempts >= max_attempts {
                    "已达到自动重试上限"
                } else {
                    "重试门禁未通过（探测槽位/租约失效或总预算耗尽），跳过自动重试"
                };
                log_retry_skipped(skip, &retry, attempts, max_attempts);
            }
            last_run = Some(run);
            break;
        }

        // R117：静默判定 → runner 已完成 kill（Job Object 整树）；确认 kill 后再重试。
        log_stall_and_retry(&run, &retry, attempts, max_attempts, silent_seconds);
        on_signal(ProbeSignal::Phase {
            phase: ProbePhase::Retrying,
            message: retry_signal_message(silent_seconds, attempts, max_attempts),
        });
        on_signal(ProbeSignal::Retry {
            attempt: attempts,
            max_attempts: max_attempts.saturating_sub(1),
            silent_seconds,
            message: retry_signal_message(silent_seconds, attempts, max_attempts),
        });
        last_run = Some(run);
        // 下一轮在同一探测槽位/租约内重新 spawn info（不重新扫描、不重新申请租约）。
    }

    let info = last_run.expect("run_probe 至少执行一次 info 尝试");
    let output_complete = robot_output_complete(&last_events);
    let salvaged = info.abort == Some(AbortReason::Salvaged) && !info.kill_unconfirmed;
    Ok(ProbeReport {
        scan,
        context,
        events: last_events,
        info,
        elapsed: clock.now().saturating_duration_since(started),
        attempts,
        retry_rounds: attempts.saturating_sub(1),
        salvaged,
        output_complete,
    })
}

/// R118：robot 输出是否已「完整」（parser 硬条件，不靠时间猜）。
///
/// 判据：`TCOUNT` 已知且 `count > 0`，并且 `0..count` 每个 title 都至少出现过
/// `TINFO`（标题属性块）和 `SINFO`（流信息块）。满足后被判定为「输出已完整」，
/// 后续若只静默不退出，就是退出前光驱收尾阻塞（真机：hung/成功输出逐字节相同，
/// 末行 `SINFO:0,12,42`），可 salvage 回收标题；**输出不完整绝不允许 salvage**。
pub fn robot_output_complete(events: &[RobotEvent]) -> bool {
    use std::collections::BTreeSet;
    let mut title_count: Option<u32> = None;
    let mut tinfo_titles: BTreeSet<u32> = BTreeSet::new();
    let mut sinfo_titles: BTreeSet<u32> = BTreeSet::new();
    for event in events {
        match event {
            RobotEvent::TitleCount(count) => title_count = Some(*count),
            RobotEvent::TInfo { title_id, .. } => {
                tinfo_titles.insert(*title_id);
            }
            RobotEvent::SInfo { title_id, .. } => {
                sinfo_titles.insert(*title_id);
            }
            _ => {}
        }
    }
    let Some(count) = title_count else {
        return false;
    };
    if count == 0 {
        return false;
    }
    (0..count).all(|title| tinfo_titles.contains(&title) && sinfo_titles.contains(&title))
}

/// R118：salvage（输出完整但退出阻塞，已 kill 回收）日志——`[MAKEMKV_SALVAGED]`。
fn log_salvage(run: &CommandRun, attempts: u8, output_complete: bool) {
    crate::logging::record_with_context(
        crate::logging::LogLevel::Warn,
        PROBE_LOG_TARGET,
        "[MAKEMKV_SALVAGED] MakeMKV 输出完整但退出阻塞：已终止残留进程并回收已解析标题列表",
        format!(
            "phase=info；attempts={attempts}；outputComplete={output_complete}；\
             killConfirmed={}；silentFor={}s；robotLines={}；exitCode={:?}",
            !run.kill_unconfirmed,
            run.silent_for.as_secs(),
            run.log.lines().count(),
            run.exit_code
        ),
    );
}

/// R117：静默判定时的进度文案（只在**确认会重试**时发出）。
fn stall_signal_message(silent_seconds: u64, startup: bool, threshold_seconds: u64) -> String {
    format!(
        "MakeMKV 静默 {}s（{}，判定阈值 {}s）：疑似卡死，正在终止当前进程并自动重试（无需操作）…",
        silent_seconds,
        if startup {
            "启动阶段尚无任何输出"
        } else {
            "首条输出后无新输出"
        },
        threshold_seconds
    )
}

/// R117：自动重试开始时的进度文案（需求文案：`MakeMKV 静默 Xs，已自动重试 x/y（无需操作）`）。
fn retry_signal_message(silent_seconds: u64, attempt: u8, max_attempts: u8) -> String {
    let max_retries = max_attempts.saturating_sub(1);
    format!(
        "MakeMKV 静默 {silent_seconds}s，已自动重试 {attempt}/{max_retries}（无需操作）：\
         正在重新读取标题列表（第 {}/{} 次尝试）…",
        attempt.saturating_add(1),
        max_attempts
    )
}

/// R117：R116 日志 target（探测静默/重试/终止事件；不写盘片内容/路径等敏感信息）。
const PROBE_LOG_TARGET: &str = "makemkv.probe";

/// R117：记录「静默判定 + kill + 自动重试」一条日志（每次重试一条，不刷屏）。
fn log_stall_and_retry(
    run: &CommandRun,
    policy: &ProbeRetryPolicy,
    attempts: u8,
    max_attempts: u8,
    silent_seconds: u64,
) {
    let startup = !run.first_output_seen;
    let threshold = if startup {
        policy.startup_stall
    } else {
        policy.stall_after_first_output
    };
    crate::logging::record_with_context(
        crate::logging::LogLevel::Warn,
        PROBE_LOG_TARGET,
        format!(
            "MakeMKV 标题探测静默 {}s（{}，阈值 {}s）：终止当前 makemkvcon 并自动重试 {}/{}（无需操作）",
            silent_seconds,
            if startup {
                "启动阶段尚无输出"
            } else {
                "首条输出后无新输出"
            },
            threshold.as_secs(),
            attempts,
            max_attempts.saturating_sub(1)
        ),
        format!(
            "phase=info；startup={startup}；lastMsgCode={:?}；attempt={attempts}/{max_attempts}；\
             killConfirmed={}",
            run.last_message_code,
            !run.kill_unconfirmed
        ),
    );
}

/// R117：静默判定但决定**不**自动重试时的日志（原因显式，便于真机根因确认）。
fn log_retry_skipped(reason: &str, policy: &ProbeRetryPolicy, attempts: u8, max_attempts: u8) {
    crate::logging::record_with_context(
        crate::logging::LogLevel::Warn,
        PROBE_LOG_TARGET,
        format!("MakeMKV 标题探测静默卡死：跳过自动重试（{reason}）"),
        format!(
            "phase=info；attempt={attempts}/{max_attempts}；stallAfter={}s；startupStall={}s；\
             totalBudget={}s",
            policy.stall_after_first_output.as_secs(),
            policy.startup_stall.as_secs(),
            policy.total_budget.as_secs()
        ),
    );
}

/// HK 信号 → 可直接展示的中文说明（与抓取页文案一致；应用不会自动改网络）。
fn hk_signal_message(signal: HkSignal, _snapshot: &HkSnapshot) -> String {
    match signal {
        HkSignal::DownloadStarted => "MakeMKV 正在下载最新 HK（在线解密密钥）…".to_string(),
        HkSignal::DownloadFailed => {
            "MakeMKV 报告自动 HK 下载已禁用或失败；通常可继续，但 AACS2/UHD 解密可能受影响"
                .to_string()
        }
        HkSignal::Stalled { silent_for } => format!(
            "MakeMKV 在下载 HK 时已 {}s 没有任何进展：可能被网络/代理阻断。\
             应用不会自行修改 hosts/网络设置，请按横幅指引手动排查/workaround",
            silent_for.as_secs()
        ),
        HkSignal::Recovered { silent_for } => format!(
            "HK 下载/读取已恢复输出（此前静默 {}s）",
            silent_for.as_secs()
        ),
        // R64：探测阶段默认不启用通用停滞 watchdog（stall_after=None）；命中时文案保持通用。
        HkSignal::SilenceStalled { silent_for } => format!(
            "MakeMKV 已 {}s 没有任何输出（进程仍在运行）；继续停滞将被自动终止",
            silent_for.as_secs()
        ),
        HkSignal::SilenceRecovered { silent_for } => {
            format!("MakeMKV 已恢复输出（此前静默 {}s）", silent_for.as_secs())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makemkv::command::DiscSource;
    use crate::makemkv::fake_runner::{
        FakeScript, FakeSpawner, TempDir, VirtualClock, lines, secs,
    };
    use std::sync::Arc;

    fn info_command() -> MakemkvCommand {
        MakemkvCommand::default_program()
            .robot_io()
            .info(DiscSource::disc(0))
    }

    fn info_limits(overall: Duration, stall: Duration, abort: Option<Duration>) -> RunLimits {
        RunLimits {
            poll_interval: secs(1),
            overall_timeout: Some(overall),
            idle_timeout: None,
            hk_stall_after: stall,
            hk_abort_after: abort,
            stall_after: None,
            stall_abort_after: None,
            startup_stall_abort_after: None,
        }
    }

    fn scan_limits(overall: Duration) -> RunLimits {
        RunLimits {
            poll_interval: secs(1),
            overall_timeout: Some(overall),
            idle_timeout: Some(secs(1)),
            hk_stall_after: secs(35),
            hk_abort_after: None,
            stall_after: None,
            stall_abort_after: None,
            startup_stall_abort_after: None,
        }
    }

    /// R117：默认静默重试策略（新用例按需覆盖阈值/次数）。
    fn probe_retry_policy() -> ProbeRetryPolicy {
        ProbeRetryPolicy::default()
    }

    /// R117：不自动重试（静默检测仍在，用于保留旧用例语义：整体超时通常更小先触发）。
    fn no_retry_policy() -> ProbeRetryPolicy {
        ProbeRetryPolicy {
            max_retries: 0,
            ..ProbeRetryPolicy::default()
        }
    }

    /// R117：取出 `Stall` 信号（silent 秒数, 尝试号, 最大尝试数, 是否启动阶段）。
    fn stall_signals(signals: &[ProbeSignal]) -> Vec<(u64, u8, u8, bool)> {
        signals
            .iter()
            .filter_map(|signal| match signal {
                ProbeSignal::Stall {
                    silent_seconds,
                    attempt,
                    max_attempts,
                    startup,
                    ..
                } => Some((*silent_seconds, *attempt, *max_attempts, *startup)),
                _ => None,
            })
            .collect()
    }

    /// R117：取出 `Retry` 信号（已重试轮次, 最大重试次数, 文案）。
    fn retry_signals(signals: &[ProbeSignal]) -> Vec<(u8, u8, String)> {
        signals
            .iter()
            .filter_map(|signal| match signal {
                ProbeSignal::Retry {
                    attempt,
                    max_attempts,
                    message,
                    ..
                } => Some((*attempt, *max_attempts, message.clone())),
                _ => None,
            })
            .collect()
    }

    struct Harness {
        clock: Arc<VirtualClock>,
        spawner: Arc<FakeSpawner>,
        cancel: CancelFlag,
        signals: Vec<ProbeSignal>,
    }

    impl Harness {
        fn new(scripts: Vec<FakeScript>) -> Self {
            let clock = Arc::new(VirtualClock::new());
            let spawner = Arc::new(FakeSpawner::new(clock.clone(), scripts));
            Self {
                clock,
                spawner,
                cancel: CancelFlag::new(),
                signals: Vec::new(),
            }
        }
    }

    fn phases(signals: &[ProbeSignal]) -> Vec<ProbePhase> {
        signals
            .iter()
            .filter_map(|signal| match signal {
                ProbeSignal::Phase { phase, .. } => Some(*phase),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn normal_info_timeline_completes_with_events_and_no_abort() {
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .line(secs(1), lines::tcount(1))
                .line(secs(1), lines::tinfo(0, 16, "title #1"))
                .line(secs(2), lines::prgv(100, 100, 100))
                .exit(0),
        ]);
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("探测应正常完成");
        assert!(report.info.completed());
        assert_eq!(report.info.exit_code, Some(0));
        assert!(!report.events.is_empty(), "必须增量收集事件");
        assert!(
            phases(&harness.signals)
                .iter()
                .any(|phase| *phase == ProbePhase::Probing),
            "必须发出 probing 阶段事件"
        );
        // 正常探测不得出现 HK 信号（无 3338）。
        assert!(
            !harness
                .signals
                .iter()
                .any(|signal| matches!(signal, ProbeSignal::Hk { .. }))
        );
        assert_eq!(harness.spawner.kill_calls(), 0);
    }

    #[test]
    fn hk_3338_then_hang_emits_banner_then_aborts_with_hk_unavailable() {
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .hang(),
        ]);
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(5), secs(1), Some(secs(2))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("探测报告应返回，由命令层映射错误码");
        assert_eq!(report.info.abort, Some(AbortReason::HkUnavailable));
        assert_eq!(harness.spawner.kill_calls(), 1);
        let banner = harness
            .signals
            .iter()
            .find_map(|signal| match signal {
                ProbeSignal::Hk {
                    stalled: true,
                    silent_seconds,
                    snapshot,
                    ..
                } => Some((*silent_seconds, snapshot)),
                _ => None,
            })
            .expect("3338 后 1s 停滞必须实时发出 HK 横幅信号");
        assert_eq!(banner.0, Some(1));
        assert_eq!(banner.1.silent_for, Some(secs(1)));
        assert!(report.info.hk.attempted);
        assert!(report.info.hk.stall_seen);
    }

    #[test]
    fn no_output_hang_aborts_with_generic_timeout() {
        let mut harness = Harness::new(vec![FakeScript::new().hang()]);
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(2), secs(1), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("探测报告应返回");
        assert_eq!(report.info.abort, Some(AbortReason::Timeout));
        assert_eq!(report.info.elapsed, secs(2));
        assert_eq!(harness.spawner.kill_calls(), 1);
        assert!(
            !harness
                .signals
                .iter()
                .any(|signal| matches!(signal, ProbeSignal::Hk { stalled: true, .. })),
            "无 3338 不得误报 HK 停滞"
        );
    }

    #[test]
    fn cancel_before_info_aborts_immediately_with_cancelled() {
        let mut harness = Harness::new(vec![FakeScript::new().exit(0)]);
        harness.cancel.cancel();
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("探测报告应返回");
        assert_eq!(report.info.abort, Some(AbortReason::Cancelled));
        assert_eq!(harness.spawner.kill_calls(), 1);
    }

    #[test]
    fn drive_scan_uses_its_own_short_timeout_and_never_reaches_info() {
        let mut harness = Harness::new(vec![FakeScript::new().hang()]);
        let mut built = false;
        let result = run_probe::<()>(
            Some(&crate::makemkv::command::list_drives_command()),
            &scan_limits(secs(1)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| {
                built = true;
                Ok((info_command(), ()))
            },
            &mut |signal| harness.signals.push(signal),
        );
        let error = result.expect_err("扫描超时必须在 info 之前失败");
        assert_eq!(
            error,
            ProbeFailure::DriveScanTerminated(AbortReason::Timeout)
        );
        assert!(!built, "扫描失败后不得再构造/执行 info");
        assert!(!error.is_cancelled());
        assert_eq!(harness.spawner.spawned_commands().len(), 1);
        assert!(
            phases(&harness.signals)
                .iter()
                .any(|phase| *phase == ProbePhase::DriveScan)
        );
    }

    #[test]
    fn drive_scan_defaults_allow_real_world_30s_scan_with_26s_silence() {
        // R4 真机时间线：G:（BD-RE）+ H:（USB Audio CD）的 `info disc:9999` 合法耗时 ~30s，
        // 其中 4s → 30s 之间约 26s 完全静默。旧默认（20s/15s）必然超时误杀；60s/45s 必须成功。
        assert_eq!(DEFAULT_DRIVE_SCAN_TIMEOUT, secs(60));
        assert_eq!(DEFAULT_DRIVE_SCAN_IDLE_TIMEOUT, secs(45));

        let mut harness = Harness::new(vec![
            // 扫描：首条 DRV 后静默 26s，再输出第二台光驱并正常退出。
            FakeScript::new()
                .line(secs(4), lines::drv(0, "BD-RE PIONEER", "G:"))
                .line(secs(30), lines::drv(1, "USB Audio CD", "H:"))
                .exit(0),
            FakeScript::new().line(secs(0), lines::tcount(1)).exit(0),
        ]);
        let scan_limits = RunLimits::drive_scan_defaults();
        let report = run_probe::<()>(
            Some(&crate::makemkv::command::list_drives_command()),
            &scan_limits,
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("30s 扫描（含 26s 静默）必须在 60s/45s 默认下成功");
        let scan = report.scan.as_ref().expect("扫描结果必须保留");
        assert_eq!(scan.abort, None, "合法慢扫描不得被误判超时/停滞");
        assert_eq!(scan.elapsed, secs(30));
        assert_eq!(harness.spawner.kill_calls(), 0, "扫描成功不得 kill");
        assert_eq!(
            scan.events
                .iter()
                .filter(|event| matches!(event, RobotEvent::Drive(_)))
                .count(),
            2,
            "两台光驱的 DRV 行都必须返回"
        );
    }

    #[test]
    fn drive_scan_success_then_info_uses_resolved_disc_index() {
        let mut harness = Harness::new(vec![
            // 扫描：一条 DRV 行 + 正常退出（命令层用事件做盘符映射）。
            FakeScript::new()
                .line(secs(0), lines::drv(0, "BD-RE PIONEER", "F:"))
                .exit(0),
            FakeScript::new().line(secs(0), lines::tcount(1)).exit(0),
        ]);
        let report = run_probe::<String>(
            Some(&crate::makemkv::command::list_drives_command()),
            &scan_limits(secs(20)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |scan| {
                let events = &scan.expect("物理盘必须先扫描").events;
                let has_drv = events
                    .iter()
                    .any(|event| matches!(event, RobotEvent::Drive(_)));
                assert!(has_drv, "扫描事件里必须有 DRV 行");
                Ok((
                    MakemkvCommand::default_program()
                        .robot_io()
                        .info(DiscSource::disc(0)),
                    "disc:0".to_string(),
                ))
            },
            &mut |signal| harness.signals.push(signal),
        )
        .expect("扫描 + info 应完成");
        assert!(report.scan.is_some());
        assert_eq!(report.context, "disc:0");
        assert!(report.info.completed());
        let commands = harness.spawner.spawned_commands();
        assert_eq!(commands.len(), 2, "先扫描后 info，各一次进程");
        assert!(
            commands[0].build()[1..].contains(&"disc:9999".to_string()),
            "第一条命令必须是 disc:9999 扫描"
        );
    }

    #[test]
    fn source_resolution_failure_propagates_without_spawning_info() {
        // 扫描正常完成（需要一个脚本），随后来源解析失败 → 不得再 spawn info。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::drv(0, "DRV", "F:"))
                .exit(0),
        ]);
        let result = run_probe::<()>(
            Some(&crate::makemkv::command::list_drives_command()),
            &scan_limits(secs(1)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Err("[MAKEMKV_NO_DISC] 光驱 F: 中没有可识别的光盘".to_string()),
            &mut |signal| harness.signals.push(signal),
        );
        let error = result.expect_err("来源解析失败必须透传");
        match error {
            ProbeFailure::Source(message) => {
                assert!(message.starts_with("[MAKEMKV_NO_DISC]"), "{message}");
            }
            other => panic!("期望 Source 失败，得到 {other:?}"),
        }
        assert_eq!(
            harness.spawner.spawned_commands().len(),
            1,
            "解析失败后不得再执行 info"
        );
    }

    #[test]
    fn spawn_failure_maps_to_spawn_failure() {
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::failing(clock.clone(), "模拟 spawn 失败");
        let cancel = CancelFlag::new();
        let result = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            &spawner,
            clock.as_ref(),
            &cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |_| {},
        );
        match result.expect_err("spawn 失败必须透传") {
            ProbeFailure::Spawn(failure) => assert!(failure.message.contains("模拟 spawn 失败")),
            other => panic!("期望 Spawn 失败，得到 {other:?}"),
        }
    }

    #[test]
    fn drive_scan_cancel_maps_to_cancelled_failure() {
        let harness = Harness::new(vec![FakeScript::new().exit(0)]);
        harness.cancel.cancel();
        let result = run_probe::<()>(
            Some(&crate::makemkv::command::list_drives_command()),
            &scan_limits(secs(20)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |_| {},
        );
        let error = result.expect_err("取消必须中止扫描");
        assert_eq!(
            error,
            ProbeFailure::DriveScanTerminated(AbortReason::Cancelled)
        );
        assert!(error.is_cancelled());
    }

    #[test]
    fn cancel_before_drive_scan_does_not_spawn_process() {
        // R70 Nit 10：已取消时进入 `info disc:9999` 扫描前就直接返回 cancelled，
        // 不再无谓 spawn 一个 makemkvcon 进程。
        let harness = Harness::new(Vec::new());
        harness.cancel.cancel();
        let mut built = false;
        let error = run_probe::<()>(
            Some(&crate::makemkv::command::list_drives_command()),
            &scan_limits(secs(20)),
            &info_limits(secs(30), secs(35), Some(secs(120))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| {
                built = true;
                Ok((info_command(), ()))
            },
            &mut |_| {},
        )
        .expect_err("已取消必须直接失败");
        assert_eq!(
            error,
            ProbeFailure::DriveScanTerminated(AbortReason::Cancelled)
        );
        assert!(
            harness.spawner.spawned_commands().is_empty(),
            "已取消不得 spawn 扫描进程"
        );
        assert!(!built, "已取消不得构造 info 命令");
    }

    #[test]
    fn hk_failure_after_3339_does_not_turn_into_hk_unavailable() {
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .line(secs(1), lines::hk_download_failed())
                .line(secs(2), lines::tcount(1))
                .exit(0),
        ]);
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(30), secs(1), Some(secs(2))),
            &no_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("3339 后应继续并正常完成");
        assert!(report.info.completed(), "{:?}", report.info.abort);
        assert!(report.info.hk.attempted);
        assert!(report.info.hk.failed);
        assert!(!report.info.hk.stalled);
        assert_eq!(harness.spawner.kill_calls(), 0);
    }

    // ── R117：通用静默 watchdog + 自动静默重试 ─────────────────────────────

    /// 测试用探测日志查询（R116 全局日志中心；测试配置为仅内存日志）。
    fn probe_log_messages() -> Vec<String> {
        crate::logging::logger()
            .tail(
                Some(2000),
                Some(crate::logging::LogLevel::Warn),
                Some("makemkv.probe"),
            )
            .into_iter()
            .filter(|entry| entry.target == "makemkv.probe")
            .map(|entry| {
                format!(
                    "{} | {}",
                    entry.message,
                    entry.context.unwrap_or_default()
                )
            })
            .collect()
    }

    #[test]
    fn silent_after_first_output_retries_once_and_succeeds() {
        // 第一轮：输出一条 MSG 后完全静默 → 25s 静默检测触发 kill + 自动重试；
        // 第二轮：正常输出标题并退出 → 探测成功，attempts=2。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .hang(),
            FakeScript::new()
                .line(secs(0), lines::tcount(1))
                .line(secs(0), lines::tinfo(0, 16, "title #1"))
                .exit(0),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(13),
            startup_stall: secs(20),
            total_budget: secs(150),
            salvage_after: None,
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("重试成功后探测应正常返回");
        assert!(report.info.completed(), "{:?}", report.info.abort);
        assert_eq!(report.attempts, 2);
        assert_eq!(report.retry_rounds, 1);
        assert_eq!(report.events.len(), 2, "必须返回成功那轮的标题事件");
        // 每个静默尝试各 kill 一次（Job Object 整树终止由 runner/RealSpawner 保证）。
        assert_eq!(harness.spawner.kill_calls(), 1);
        assert_eq!(harness.spawner.spawned_commands().len(), 2);
        // 第一轮在 13s 静默后判定；第二轮立即完成。
        assert_eq!(report.elapsed, secs(13));

        let stalls = stall_signals(&harness.signals);
        assert_eq!(stalls.len(), 1, "{:?}", stalls);
        assert_eq!(stalls[0], (13, 1, 2, false));
        let retries = retry_signals(&harness.signals);
        assert_eq!(retries.len(), 1, "{:?}", retries);
        assert_eq!(retries[0].0, 1, "第一次自动重试 = 1/1");
        assert_eq!(retries[0].1, 1);
        assert!(
            retries[0].2.contains("MakeMKV 静默 13s，已自动重试 1/1（无需操作）"),
            "{}",
            retries[0].2
        );
        assert!(
            phases(&harness.signals).contains(&ProbePhase::Retrying),
            "必须发出 retrying 阶段"
        );
        // R116 日志：stall + 自动重试事件（target=makemkv.probe）。
        let logs = probe_log_messages();
        assert!(
            logs.iter()
                .any(|log| log.contains("静默 13s") && log.contains("自动重试 1/1")),
            "{logs:?}"
        );
        assert!(logs.iter().any(|log| log.contains("killConfirmed=true")), "{logs:?}");
    }

    #[test]
    fn second_silence_fails_with_stalled_abort_and_attempt_count() {
        // 两轮都「输出一条后静默」→ 第二次仍静默即失败，attempts=2、kill 两次。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .hang(),
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .hang(),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(11),
            startup_stall: secs(20),
            total_budget: secs(150),
            salvage_after: None,
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("探测报告应返回（由命令层映射 [MAKEMKV_STALLED]）");
        assert_eq!(report.info.abort, Some(AbortReason::Stalled));
        assert!(report.info.first_output_seen);
        assert_eq!(report.info.silent_for, secs(11));
        assert_eq!(report.attempts, 2);
        assert_eq!(report.retry_rounds, 1);
        assert_eq!(report.elapsed, secs(22));
        // 进程树 kill 调用次数 = 每轮一次（第二轮失败后不再重试）。
        assert_eq!(harness.spawner.kill_calls(), 2);
        assert_eq!(harness.spawner.spawned_commands().len(), 2);
        assert_eq!(stall_signals(&harness.signals).len(), 2);
        assert_eq!(retry_signals(&harness.signals).len(), 1);
    }

    #[test]
    fn startup_silence_uses_shorter_threshold_and_can_retry() {
        // 启动阶段（一条输出都没有）：12s 即判定（比首条输出后的 25s 快），重试成功。
        let mut harness = Harness::new(vec![
            FakeScript::new().hang(),
            FakeScript::new()
                .line(secs(0), lines::tcount(1))
                .exit(0),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(25),
            startup_stall: secs(12),
            total_budget: secs(150),
            salvage_after: None,
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("启动静默重试成功应正常返回");
        assert!(report.info.completed());
        assert_eq!(report.attempts, 2);
        assert_eq!(report.elapsed, secs(12));
        let stalls = stall_signals(&harness.signals);
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].3, "必须标记为启动阶段静默");
        assert_eq!(stalls[0].0, 12);
        // 日志里如实区分「启动阶段尚无输出」。
        assert!(
            probe_log_messages()
                .iter()
                .any(|log| log.contains("启动阶段尚无输出")),
            "{:?}",
            probe_log_messages()
        );
    }

    #[test]
    fn cancel_or_slot_invalid_never_retries() {
        // 取消（弹盘/退出同样置 CancelFlag）：即使配置了自动重试也不得重试。
        let mut harness = Harness::new(vec![FakeScript::new().hang()]);
        harness.cancel.cancel();
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &probe_retry_policy(),
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("取消应返回报告");
        assert_eq!(report.info.abort, Some(AbortReason::Cancelled));
        assert_eq!(report.attempts, 1);
        assert_eq!(harness.spawner.spawned_commands().len(), 1);
        assert_eq!(harness.spawner.kill_calls(), 1);
        assert!(retry_signals(&harness.signals).is_empty());

        // 探测槽位/租约失效（retry_allowed=false）：首轮静默后不重试，直接返回 Stalled。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .hang(),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(12),
            ..ProbeRetryPolicy::default()
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| false,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("槽位失效应返回 Stalled 报告");
        assert_eq!(report.info.abort, Some(AbortReason::Stalled));
        assert_eq!(report.attempts, 1);
        assert_eq!(harness.spawner.spawned_commands().len(), 1);
        assert!(retry_signals(&harness.signals).is_empty());
        assert_eq!(harness.spawner.kill_calls(), 1);
    }

    #[test]
    fn hk_download_silence_does_not_trigger_generic_retry() {
        // 3338 后的静默由 HK 专用 35s/120s 状态机负责：即使普通静默阈值更短，
        // 也不得触发普通自动重试（错误码保持 [MAKEMKV_HK_UNAVAILABLE]）。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .hang(),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(10),
            startup_stall: secs(5),
            total_budget: secs(150),
            salvage_after: None,
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(5), secs(1), Some(secs(3))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("HK 卡死应返回报告");
        assert_eq!(report.info.abort, Some(AbortReason::HkUnavailable));
        assert_eq!(report.attempts, 1);
        assert_eq!(harness.spawner.spawned_commands().len(), 1);
        assert_eq!(harness.spawner.kill_calls(), 1);
        assert!(stall_signals(&harness.signals).is_empty(), "HK 静默不得触碰普通 stall 信号");
        assert!(retry_signals(&harness.signals).is_empty(), "HK 卡死不得自动重试");
    }

    #[test]
    fn kill_unconfirmed_skips_retry_to_avoid_double_drive_use() {
        // kill 未确认（模拟内核驱动 IRP 挂起）：不得再 spawn 第二个 makemkvcon（避免重复占盘）。
        let mut harness = Harness::new(vec![FakeScript::new().ignore_kill()]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(25),
            startup_stall: secs(5),
            total_budget: secs(150),
            salvage_after: None,
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("kill 未确认应返回 Stalled 报告");
        assert_eq!(report.info.abort, Some(AbortReason::Stalled));
        assert!(report.info.kill_unconfirmed);
        assert_eq!(report.attempts, 1);
        assert_eq!(harness.spawner.spawned_commands().len(), 1);
        assert!(retry_signals(&harness.signals).is_empty());
        assert!(
            probe_log_messages()
                .iter()
                .any(|log| log.contains("kill 未确认")),
            "{:?}",
            probe_log_messages()
        );
    }

    #[test]
    fn total_budget_hard_cap_stops_retry_spiral_with_timeout() {
        // 总时长硬上限（含重试）：第一轮 45s 静默触发重试，第二轮被剩余预算 15s 的整体
        // 超时终止 → 总耗时 60s、错误码由命令层映射 [MAKEMKV_TIMEOUT]（不再是 STALLED）。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .hang(),
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .hang(),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(45),
            startup_stall: secs(30),
            total_budget: secs(60),
            salvage_after: None,
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("总预算耗尽应返回报告");
        assert_eq!(report.info.abort, Some(AbortReason::Timeout));
        assert_eq!(report.attempts, 2);
        assert_eq!(report.elapsed, secs(60), "总耗时不得超过硬上限");
        assert_eq!(harness.spawner.spawned_commands().len(), 2);
        assert_eq!(harness.spawner.kill_calls(), 2);
        assert_eq!(retry_signals(&harness.signals).len(), 1);
    }

    #[test]
    fn complete_output_then_hang_is_salvaged_without_waiting_stall_timeout() {
        // R118：robot 输出已完整（TCOUNT + title 的 TINFO/SINFO 到齐）但进程不退出 →
        // 短静默窗口（2s）直接 salvage 成功，不等 25s 静默检测、也不触发重试。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::tcount(1))
                .line(secs(0), lines::tinfo(0, 16, "title #1"))
                .line(secs(0), "SINFO:0,0,1,42,\"480p\"".to_string())
                .hang(),
            // 若误触发重试会消费这个脚本；断言未消费（spawn 次数 = 1）。
            FakeScript::new().line(secs(0), lines::tcount(1)).exit(0),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(25),
            startup_stall: secs(20),
            total_budget: secs(150),
            salvage_after: Some(secs(2)),
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("salvage 应正常返回报告");
        assert!(report.salvaged, "输出完整 + 收尾静默必须 salvage");
        assert!(report.output_complete);
        assert_eq!(report.info.abort, Some(AbortReason::Salvaged));
        assert!(!report.info.kill_unconfirmed);
        assert_eq!(report.attempts, 1);
        assert_eq!(report.retry_rounds, 0);
        assert_eq!(report.elapsed, secs(2), "salvage 不应等 25s");
        assert_eq!(report.events.len(), 3);
        assert_eq!(harness.spawner.spawned_commands().len(), 1);
        assert_eq!(harness.spawner.kill_calls(), 1);
        assert!(retry_signals(&harness.signals).is_empty());
        assert!(
            probe_log_messages()
                .iter()
                .any(|log| log.contains("[MAKEMKV_SALVAGED]")),
            "{:?}",
            probe_log_messages()
        );
    }

    #[test]
    fn incomplete_output_then_hang_never_salvages_and_retries() {
        // R118：输出不完整（TINFO 有、SINFO 缺失）绝不允许 salvage → 仍走 25s 静默重试。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::tcount(1))
                .line(secs(0), lines::tinfo(0, 16, "title #1"))
                .hang(),
            FakeScript::new()
                .line(secs(0), lines::tcount(1))
                .line(secs(0), lines::tinfo(0, 16, "title #1"))
                .line(secs(0), "SINFO:0,0,1,42,\"480p\"".to_string())
                .exit(0),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(25),
            startup_stall: secs(20),
            total_budget: secs(150),
            salvage_after: Some(secs(2)),
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("输出不完整应重试后成功");
        assert!(!report.salvaged);
        assert!(report.info.completed());
        assert_eq!(report.attempts, 2, "输出不完整不得 salvage，必须走静默重试");
        assert_eq!(report.elapsed, secs(25));
        assert_eq!(harness.spawner.kill_calls(), 1);
        assert_eq!(retry_signals(&harness.signals).len(), 1);
    }

    #[test]
    fn salvage_kill_unconfirmed_must_not_report_success() {
        // R118：kill 未确认（内核 IRP 挂起）时绝不返回 salvage 成功；命令层报
        // [MAKEMKV_KILL_UNCONFIRMED] 且不自动重试。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::tcount(1))
                .line(secs(0), lines::tinfo(0, 16, "title #1"))
                .line(secs(0), "SINFO:0,0,1,42,\"480p\"".to_string())
                .ignore_kill(),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(25),
            startup_stall: secs(20),
            total_budget: secs(150),
            salvage_after: Some(secs(2)),
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("kill 未确认应返回报告");
        assert_eq!(report.info.abort, Some(AbortReason::Salvaged));
        assert!(report.info.kill_unconfirmed);
        assert!(!report.salvaged, "kill 未确认绝不得 salvage 成功");
        assert_eq!(report.attempts, 1);
        assert_eq!(harness.spawner.spawned_commands().len(), 1);
        assert_eq!(harness.spawner.kill_calls(), 1);
        assert!(retry_signals(&harness.signals).is_empty());
    }

    #[test]
    fn multi_title_complete_output_is_salvaged() {
        // 多标题：TCOUNT=2 且两个 title 的 TINFO/SINFO 都到齐 → 才能 salvage。
        let mut harness = Harness::new(vec![
            FakeScript::new()
                .line(secs(0), lines::tcount(2))
                .line(secs(0), lines::tinfo(0, 16, "title #1"))
                .line(secs(0), "SINFO:0,0,1,42,\"480p\"".to_string())
                .line(secs(0), lines::tinfo(1, 16, "title #2"))
                .line(secs(0), "SINFO:1,0,1,42,\"480p\"".to_string())
                .hang(),
        ]);
        let retry = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(25),
            startup_stall: secs(20),
            total_budget: secs(150),
            salvage_after: Some(secs(2)),
        };
        let report = run_probe::<()>(
            None,
            &scan_limits(secs(20)),
            &info_limits(secs(90), secs(35), Some(secs(120))),
            &retry,
            harness.spawner.as_ref(),
            harness.clock.as_ref(),
            &harness.cancel,
            &|| true,
            &mut |_| Ok((info_command(), ())),
            &mut |signal| harness.signals.push(signal),
        )
        .expect("多标题完整输出应 salvage");
        assert!(report.salvaged);
        assert!(report.output_complete);
        assert_eq!(report.events.len(), 5);
    }

    #[test]
    fn robot_output_complete_requires_tcount_tinfo_and_sinfo_for_every_title() {
        use crate::makemkv::parser::RobotEvent;
        let tinfo = |title_id: u32| RobotEvent::TInfo {
            title_id,
            id: 16,
            code: 0,
            value: "x".to_string(),
        };
        let sinfo = |title_id: u32| RobotEvent::SInfo {
            title_id,
            stream_id: 0,
            id: 1,
            code: 42,
            value: "x".to_string(),
        };
        assert!(!robot_output_complete(&[]));
        assert!(!robot_output_complete(&[RobotEvent::TitleCount(1)]));
        assert!(!robot_output_complete(&[RobotEvent::TitleCount(1), tinfo(0)]));
        assert!(robot_output_complete(&[
            RobotEvent::TitleCount(1),
            tinfo(0),
            sinfo(0)
        ]));
        // 多标题必须每个 title 都有 TINFO+SINFO（缺 title 1 → 不完整）。
        assert!(!robot_output_complete(&[
            RobotEvent::TitleCount(2),
            tinfo(0),
            sinfo(0),
            tinfo(1),
        ]));
        assert!(robot_output_complete(&[
            RobotEvent::TitleCount(2),
            tinfo(0),
            sinfo(0),
            tinfo(1),
            sinfo(1),
        ]));
        // TCOUNT=0（无标题）不算完整，避免 salvage 空结果。
        assert!(!robot_output_complete(&[RobotEvent::TitleCount(0)]));
    }

    #[test]
    fn retry_policy_defaults_and_clamps_are_product_policy() {
        let defaults = ProbeRetryPolicy::default();
        assert_eq!(defaults.max_retries, 1);
        assert_eq!(defaults.stall_after_first_output, secs(25));
        assert_eq!(defaults.startup_stall, secs(20));
        assert_eq!(defaults.total_budget, secs(150));
        assert_eq!(defaults.max_attempts(), 2);

        // 上限 2 次自动重试（总 3 次尝试）。
        let capped = ProbeRetryPolicy {
            max_retries: 9,
            ..defaults
        }
        .clamped();
        assert_eq!(capped.max_retries, MAX_PROBE_RETRIES);
        assert_eq!(capped.max_attempts(), 3);

        // 阈值/预算钳制（便于真机根因确认后安全调参）。
        let clamped = ProbeRetryPolicy {
            max_retries: 1,
            stall_after_first_output: secs(1),
            startup_stall: secs(999),
            total_budget: secs(999),
            salvage_after: None,
        }
        .clamped();
        assert_eq!(clamped.stall_after_first_output, MIN_STALL_AFTER_FIRST_OUTPUT);
        assert_eq!(clamped.startup_stall, MAX_STARTUP_STALL);
        assert_eq!(clamped.total_budget, MAX_PROBE_TOTAL_BUDGET);
    }

    // 避免 TempDir 未使用告警：探测路径不需要临时文件，但保留导入以便后续扩展产物断言。
    #[test]
    fn temp_dir_helper_is_available_for_probe_fixtures() {
        let dir = TempDir::new("r61-probe");
        assert!(dir.path().is_dir());
    }
}
