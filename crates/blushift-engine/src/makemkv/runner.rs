//! makemkvcon 进程编排原语（R58，R61 修复超时/取消阻塞）：可注入时钟/进程/取消，离线 fake 单测。
//!
//! ## 分层
//!
//! - **本模块**：命令执行泵 [`run_command`]（robot 行解析 → HK 跟踪 → 进度/超时/取消/
//!   Job Object 清理）+ 可注入的 [`Clock`]/[`MakemkvProcess`]/[`ProcessSpawner`] 抽象；
//! - **生产实现**：[`RealSpawner`] 真正 spawn `makemkvcon64.exe`（stdout/stderr 各一个
//!   读线程 → mpsc 行通道），子进程加入 [`crate::cd::job_guard::ProcessJob`]（宿主崩溃/取消
//!   时内核回收）；Windows 下用 `CREATE_NO_WINDOW` 避免闪控制台窗口；
//! - **[`crate::makemkv::probe`]**（R61）：标题探测编排（`info disc:9999` 短超时扫描 →
//!   `info disc:N` 实时 HK/超时/取消）；**[`crate::makemkv::rip`]**：多标题抓取计划编排；
//!   **[`crate::makemkv::titles`]**：`info` 日志 → 标题列表 DTO。
//!
//! ## 超时/取消策略（R61 修复真机缺陷）
//!
//! 真机现象（2026-11-28）：点「探测标题」后 `makemkvcon64` 卡死 >4 分钟，UI 无进度/无
//! 取消；手动 kill 进程后 app 才立刻报 `[MAKEMKV_TIMEOUT] 标题探测超过 90s`。根因：
//! 旧实现 deadline 到点先 `kill()` 再 `child.wait()`（无界等待）；MakeMKV 卡在内核态
//! 驱动 IRP（SCSI 直通/HK 网络等待）时 `TerminateProcess` 只是标记，`wait()` 会一直阻塞
//! 到 IRP 返回——超时判断因此被「等待回收子进程」阻塞。
//!
//! 现在的契约：**到点主动杀 + 有界回收**
//! - deadline（整体/空闲/HK 硬失败/用户取消）命中 → 立即 [`MakemkvProcess::kill`]
//!   （Job Object `TerminateJobObject` + `TerminateProcess`，两者都不阻塞）；
//! - 随后用 [`MakemkvProcess::try_wait`] **有界轮询**（[`KILL_REAP_BUDGET`]，默认 300ms）
//!   确认退出；**绝不调用 `wait()`**。确认不了（进程仍卡在内核）就返回并在
//!   [`CommandRun::kill_unconfirmed`] 标记，后台由 Job/句柄关闭兜底，UI 立即得到错误码；
//! - 再用 [`MakemkvProcess::try_line`] 有界 drain（[`KILL_DRAIN_BUDGET`]，默认 100ms）
//!   回收已缓冲输出（错误诊断尾部），总体保证 deadline 后 ≤500ms 返回；
//! - **HK 卡死优先**：3338 后判定停滞且配置了 `hk_abort_after` 时，整体 deadline 至少
//!   延到「最后一次活动 + hk_abort_after」再触发，保证错误码是 `[MAKEMKV_HK_UNAVAILABLE]`
//!   而不是通用 `[MAKEMKV_TIMEOUT]`（否则默认 90s < 120s 时 HK 码永远不可达）。
//! - **通用停滞 watchdog（R64）**：与 HK 无关的另一条安全网——进程存活但连续
//!   `stall_after`（抓取默认 35s）**没有任何新输出**（无论进度是否已到 100%）→ 发
//!   [`HkSignal::SilenceStalled`] 横幅；继续静默到 `stall_abort_after`（`hkFailTimeout`，
//!   抓取默认 120s）→ **主动 kill** 并以 [`AbortReason::Stalled`] 返回（命令层映射
//!   `[MAKEMKV_STALLED]`）。HK 下载进行中时该 watchdog 避让（由 HK 状态机负责 HK 文案与
//!   `[MAKEMKV_HK_UNAVAILABLE]`）。
//! - **启动阶段停滞（R117）**：`info` 探测没有首条输出时用更短的
//!   `startup_stall_abort_after`（探测默认 20s；首条输出后 25s）判定 [`AbortReason::Stalled`]，
//!   由 [`crate::makemkv::probe`] 在同一探测槽位/租约内自动重试（不重试 HK 硬失败/取消/
//!   弹盘/槽位失效，见该模块文档）。
//!
//! ## 测试边界
//!
//! 单测使用 `fake_runner`（虚拟时钟 + 脚本化进程），**不 spawn 任何真实进程、不访问光驱**；
//! [`RealSpawner`] 的生产路径由真机验证清单覆盖。

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use crate::cd::job_guard::ProcessJob;
use crate::child_registry::{self, ChildKind};
use crate::makemkv::command::MakemkvCommand;
use crate::makemkv::hk::{HkSignal, HkSnapshot, HkTracker};
use crate::makemkv::parser::{RobotEvent, RobotParser};

/// 默认轮询间隔：决定取消/超时的响应粒度，也决定 fake 时钟推进步长。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 单条命令最多保留的日志字节数（info 日志通常 < 1MB；rip 日志可能很长，只用于错误诊断）。
pub const MAX_CAPTURED_LOG_BYTES: usize = 4 * 1024 * 1024;

/// rip 默认空闲超时：600s 内没有任何 robot 输出即视为挂死（非 HK 场景的安全网）。
pub const DEFAULT_RIP_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// 终止后「确认退出」的有界预算：到点不再等（Windows 上进程可能卡在内核驱动 IRP，
/// `wait()`/`WaitForSingleObject` 会无限阻塞；这里只轮询 `try_wait`）。
pub const KILL_REAP_BUDGET: Duration = Duration::from_millis(300);

/// 终止后回收已缓冲输出的有界预算（拿回最后几行错误/诊断文本）。
pub const KILL_DRAIN_BUDGET: Duration = Duration::from_millis(100);

/// 终止/回收阶段的轮询间隔（真实时间；与注入的虚拟时钟无关）。
pub const KILL_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 读通道 EOF 后确认退出码的有界预算（进程应已退出，只补一次退出码）。
pub const EOF_REAP_BUDGET: Duration = Duration::from_millis(200);

/// R86 W7：结果 `warnings` / `kill_unconfirmed` 标志的稳定标记前缀。
///
/// 调用方（rip/backup）把 runner 的 [`CommandRun::kill_unconfirmed`] 透传到各自结果：
/// - 结果结构新增 `kill_unconfirmed: bool`（命令层再映射到前端 DTO）；
/// - 同时在 `warnings` 里追加一条带本标记的提示，现有 warnings→UI 通道即可展示。
pub const KILL_UNCONFIRMED_MARKER: &str = "[MAKEMKV_KILL_UNCONFIRMED]";

/// 「kill 已发出但未能确认退出」的结果警告文本（rip/backup 共用，R86 W7）。
///
/// **语义**：终止请求已发出，但进程在 [`KILL_REAP_BUDGET`] 内仍未确认退出（Windows 上
/// 可能卡在内核驱动 IRP）。进程最终由 Job Object/句柄关闭兜底回收；本次结果状态仍按
/// 已捕获输出与产物双校验判定（Success/Partial 表示产物已确认），但终止前最后一刻的
/// 输出可能未被回收，日志/证据可能不完整。
pub fn kill_unconfirmed_warning() -> String {
    format!(
        "{KILL_UNCONFIRMED_MARKER} 已向 makemkvcon 发出终止请求，但未能在 {}ms 内确认进程退出\
         （可能卡在内核驱动 IRP / 驱动层等待）：进程由 Job Object/句柄关闭兜底回收，请勿重复\
         启动同一任务；本次结果按已捕获输出与已确认产物判定，终止前最后一刻的输出可能缺失。",
        KILL_REAP_BUDGET.as_millis()
    )
}

/// 把「kill 未确认」警告写入结果 warnings（**幂等**：多标题 rip / backup 只保留一条）。
pub fn note_kill_unconfirmed(warnings: &mut Vec<String>) {
    if !warnings
        .iter()
        .any(|warning| warning.starts_with(KILL_UNCONFIRMED_MARKER))
    {
        warnings.push(kill_unconfirmed_warning());
    }
}

/// 终止后 drain 时最多再追加的行数（防止输出洪峰拖延返回）。
const MAX_DRAINED_LINES: usize = 512;

/// 读线程**单行**最大字节数（R70 Nit 10）：超过即截断并丢弃该行剩余部分。
///
/// robot 协议单行是「几个字段 + 一句文本」，正常 < 10 KiB；旧实现用无界
/// `read_until(b'\n')`，若 makemkvcon/驱动吐出无换行的大块数据会无限吃内存。
const MAX_READER_LINE_BYTES: usize = 1024 * 1024;

/// 行通道容量（R70 Nit 10）：有界 `sync_channel` 提供背压，避免读线程无限缓冲。
///
/// 读取端每轮只取一行，容量需覆盖正常 info 输出（数千行）的突发；满了读线程阻塞
/// （背压到 OS 管道），不会丢行；接收端 Drop 后 `send` 失败自动退出。
const READER_CHANNEL_CAPACITY: usize = 4096;

// ---------------------------------------------------------------------------
// 时钟 / 取消
// ---------------------------------------------------------------------------

/// 可注入时钟（单测用虚拟时钟构造 30–45s 时间线而不真的等待）。
pub trait Clock: Send + Sync {
    /// 当前时刻。
    fn now(&self) -> Instant;
}

/// 生产时钟（`Instant::now()`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct RealClock;

impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// 取消标志（命令层持有一个 clone，取消命令置位；工作线程轮询）。
#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    cancelled: Arc<AtomicBool>,
}

impl CancelFlag {
    /// 新建未取消标志。
    pub fn new() -> Self {
        Self::default()
    }

    /// 置位（幂等；取消命令/应用退出时调用）。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// 是否已请求取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// 进程抽象
// ---------------------------------------------------------------------------

/// 输出流类别（R79：CLI 原样捕获需要区分 stdout/stderr；robot 模式两路合流）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RawStream {
    /// 子进程 stdout。
    Stdout,
    /// 子进程 stderr。
    Stderr,
}

impl RawStream {
    /// 稳定小写标签（DTO/日志用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// 子进程读一行等待的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessWait {
    /// 读到一行（已去行尾换行）。
    Line(String),
    /// 超时（无输出）。
    Timeout,
    /// 进程输出结束。
    Eof,
}

/// 非阻塞 drain 一行输出的结果（终止后回收输出用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineDrain {
    /// 读到一行（已去行尾换行）。
    Line(String),
    /// 当前没有缓冲行，但读通道仍打开（可以稍后再试）。
    Empty,
    /// 读通道已结束（不会再有输出）。
    Eof,
}

/// 非阻塞进程状态（终止后确认退出用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    /// 进程仍可能在运行（或尚未确认退出）。
    Running,
    /// 已确认退出；`None` = 无可用退出码（被 kill / 被 Job 终止）。
    Exited(Option<i32>),
}

/// 可注入的子进程接口（生产实现：[`ChildProcess`]；单测：`fake_runner::FakeProcess`）。
///
/// 设计约束（R61）：`kill` **禁止阻塞**；确认退出走 [`MakemkvProcess::try_wait`]，
/// 回收输出走 [`MakemkvProcess::try_line`]——调用方用真实时间做有界轮询。
pub trait MakemkvProcess: Send {
    /// 最多等待 `timeout` 读下一行。
    fn next_line(&mut self, timeout: Duration) -> ProcessWait;
    /// 非阻塞读取一行（终止后回收缓冲输出；不得阻塞）。
    fn try_line(&mut self) -> LineDrain;
    /// 非阻塞查询是否已退出（不得阻塞；不得调用 `wait()`）。
    fn try_wait(&mut self) -> ProcessState;
    /// 立即请求终止（Job Object / TerminateProcess；幂等且**不等待**）。
    fn kill(&mut self);
    /// R4：有界回收窗口过半仍 `Running` 时的**第二次**终止请求（幂等且不等待）。
    ///
    /// 默认空实现：离线 fake 用它保持「一次终止请求」的计数语义（既有
    /// `kill_calls()==1` 断言仍成立）。生产 [`ChildProcess`] 覆盖本方法，重新发
    /// `TerminateJobObject` + `TerminateProcess`，给刚好卡在 IRP 返回边界的进程补一次
    /// 内核终止请求，提高有界回收窗口内确认退出的概率。
    fn reissue_kill(&mut self) {}
    /// 退出码（仅在已确认退出后可读；未退出为 `None`）。
    fn exit_code(&mut self) -> Option<i32>;
}

/// spawn 失败（命令层映射 `[MAKEMKV_SPAWN_FAILED]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnFailure {
    /// 可展示的中文原因。
    pub message: String,
}

impl SpawnFailure {
    /// 构造失败原因。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// 可注入的进程工厂（生产：[`RealSpawner`]；单测：`fake_runner::FakeSpawner`）。
pub trait ProcessSpawner: Send + Sync {
    /// 按命令行启动进程；参数顺序由 [`MakemkvCommand::build`] 保证。
    fn spawn(&self, command: &MakemkvCommand) -> Result<Box<dyn MakemkvProcess>, SpawnFailure>;
}

// ---------------------------------------------------------------------------
// 运行限制与结果
// ---------------------------------------------------------------------------

/// 一次 robot 命令执行的限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLimits {
    /// 轮询间隔。
    pub poll_interval: Duration,
    /// 整体超时（`None` = 不限制）。
    pub overall_timeout: Option<Duration>,
    /// 空闲超时（连续无输出达到该时长即终止；`None` = 不限制）。
    pub idle_timeout: Option<Duration>,
    /// HK 停滞阈值（3338 后无输出）。
    pub hk_stall_after: Duration,
    /// HK 硬失败超时（`None` = 只标记不失败）。
    pub hk_abort_after: Option<Duration>,
    /// **通用停滞**横幅阈值（R64）：进程存活但连续无任何新输出达到该时长 → 发
    /// [`HkSignal::SilenceStalled`]（`None` = 不检测）。
    ///
    /// 与 `hk_stall_after` 分离：HK 停滞只在 3338 后触发 HK 文案；本项覆盖任意阶段，
    /// 包括「进度已到 100% 但进程不退出」（真机 R64 冒烟挂死场景）。
    pub stall_after: Option<Duration>,
    /// **通用停滞**硬失败阈值（R64，`hkFailTimeout`）：无任何新输出达到该时长 →
    /// 主动 kill 并以 [`AbortReason::Stalled`] 结束（`None` = 不主动失败）。
    pub stall_abort_after: Option<Duration>,
    /// **启动阶段**通用停滞硬失败阈值（R117）：从 spawn 起**尚未收到任何 robot 输出**时，
    /// 连续无输出达到该时长 → 主动 kill 并以 [`AbortReason::Stalled`] 结束。
    ///
    /// 「启动阶段」只到首条输出为止；之后改用 `stall_abort_after`（与 R64 同义）。
    /// `None` = 回退到 `stall_abort_after`，保持 R64 行为不变。
    ///
    /// 为什么单独给启动阶段更短的阈值（探测默认 20s vs 25s）：`info` 正常启动几秒内
    /// 必有 `MSG/DRV/CINFO` 输出；连首条输出都没有更像「spawn 后就没跑起来/驱动层 hang」，
    /// 早一点判定可以更快自动重试。
    pub startup_stall_abort_after: Option<Duration>,
}

impl RunLimits {
    /// `info`（标题列表）默认：90s 整体超时；HK 35s 标记 / 120s 硬失败。
    ///
    /// HK 硬失败与整体超时并存时，停滞期间整体 deadline 会延到 HK 硬失败时刻，
    /// 保证错误码是 `[MAKEMKV_HK_UNAVAILABLE]`（见模块文档）。R64：info 阶段没有
    /// 通用停滞 watchdog（整体 90s 超时已兜底，避免与 HK 横幅重复/误分类）。
    pub fn info_defaults() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            overall_timeout: Some(crate::makemkv::titles::DEFAULT_INFO_TIMEOUT),
            idle_timeout: None,
            hk_stall_after: crate::makemkv::hk::DEFAULT_STALL_THRESHOLD,
            hk_abort_after: Some(crate::makemkv::hk::DEFAULT_ABORT_AFTER),
            stall_after: None,
            stall_abort_after: None,
            startup_stall_abort_after: None,
        }
    }

    /// `mkv`（抓取）默认：无整体超时；35s 通用停滞横幅 / 120s 主动 kill（hkFailTimeout），
    /// HK 35s 标记 / 120s 硬失败；600s 空闲超时作为最后安全网。
    pub fn rip_defaults() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            overall_timeout: None,
            idle_timeout: Some(DEFAULT_RIP_IDLE_TIMEOUT),
            hk_stall_after: crate::makemkv::hk::DEFAULT_STALL_THRESHOLD,
            hk_abort_after: Some(crate::makemkv::hk::DEFAULT_ABORT_AFTER),
            stall_after: Some(crate::makemkv::hk::DEFAULT_STALL_THRESHOLD),
            // R64 N3：hkFailTimeout 默认 120s；真机「PRGV 100% 后不退出」必须在 120s 内
            // 主动失败，不能依赖 600s 空闲超时。
            stall_abort_after: Some(crate::makemkv::hk::DEFAULT_HK_FAIL_TIMEOUT),
            startup_stall_abort_after: None,
        }
    }

    /// 探测前置的 `info disc:9999` DRV 扫描：独立超时（60s 整体 / 45s 空闲）。
    ///
    /// R4：真机 `G:`（BD-RE）+ `H:`（USB Audio CD）上 MakeMKV 重试不可读数据扇区时，
    /// 扫描合法耗时约 30s（其中约 26s 完全静默）；旧的 20s/15s 会让每次 `makemkv_cli_drives`
    /// 都在 ~17s 被误杀。60s/45s 覆盖该真机时间线，同时仍有界。
    pub fn drive_scan_defaults() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            overall_timeout: Some(crate::makemkv::probe::DEFAULT_DRIVE_SCAN_TIMEOUT),
            idle_timeout: Some(crate::makemkv::probe::DEFAULT_DRIVE_SCAN_IDLE_TIMEOUT),
            hk_stall_after: crate::makemkv::hk::DEFAULT_STALL_THRESHOLD,
            hk_abort_after: None,
            stall_after: None,
            stall_abort_after: None,
            startup_stall_abort_after: None,
        }
    }
}

/// 命令被提前终止的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    /// 用户取消。
    Cancelled,
    /// 整体/空闲超时。
    Timeout,
    /// HK 下载停滞超过硬失败阈值。
    HkUnavailable,
    /// 通用停滞超过硬失败阈值（R64）：进程存活但长期无任何输出，与 HK 无关
    /// （例如「进度 100% 后不退出」）。
    Stalled,
    /// R118/R117：robot 输出**已完整**、但进程在短静默窗口后仍未退出（收尾阻塞）。
    ///
    /// 由 [`run_command_with_salvage`] 在「输出完整 + [`SalvageHooks::after`] 内无新输出」时
    /// 主动 kill 并返回；探测命令层据此**回收已解析标题**（`[MAKEMKV_SALVAGED]`），
    /// 不当作读盘失败。kill 未确认时不得 salvage 成功（见命令层门禁）。
    Salvaged,
}

impl AbortReason {
    /// 稳定短标签（日志用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::HkUnavailable => "hk_unavailable",
            Self::Stalled => "stalled",
            Self::Salvaged => "salvaged",
        }
    }
}

/// R118/R117：salvage（「输出完整但退出阻塞」回收）钩子。
///
/// 只在探测路径使用：`info` 的 robot 输出（TCOUNT/TINFO/SINFO）已完整后，若在短窗口
/// （默认 2.5s，**与 25s 静默重试阈值分开**）内没有新输出，就认为 MakeMKV 卡在退出前
/// 光驱收尾（真机审计：hung/成功输出逐字节相同、末行 `SINFO:0,12,42`），主动 kill 并
/// 以 [`AbortReason::Salvaged`] 结束，让命令层把已解析标题列表返回给用户。
#[derive(Clone, Copy)]
pub struct SalvageHooks<'a> {
    /// 输出判完整后允许的短静默窗口。
    pub after: Duration,
    /// 输出是否已完整（调用方必须用 parser 硬条件：TCOUNT 已知 + 全部 title 的
    /// TINFO/SINFO 已到；**不得**仅凭「一段时间没输出」判断）。
    pub is_complete: &'a dyn Fn(&[RobotEvent]) -> bool,
}

/// 一次命令执行的结果（终止原因/退出码/HK 快照/日志）。
#[derive(Debug, Clone)]
pub struct CommandRun {
    /// 进程退出码（超时/取消被 kill 时可能为 `None` 或非 0）。
    pub exit_code: Option<i32>,
    /// 从 spawn 到结束的耗时。
    pub elapsed: Duration,
    /// 提前终止原因（正常 EOF 为 `None`）。
    pub abort: Option<AbortReason>,
    /// 终止请求已发出、但在 [`KILL_REAP_BUDGET`] 内未确认退出
    /// （Windows 内核驱动 IRP 挂起场景；进程由 Job/句柄关闭继续兜底终止，
    /// 调用方**不得**再次同步等待）。
    pub kill_unconfirmed: bool,
    /// HK 状态快照（以结束时刻计）。
    pub hk: HkSnapshot,
    /// 捕获的 robot 输出（最多 [`MAX_CAPTURED_LOG_BYTES`]；终止后还会回收已缓冲输出）。
    pub log: String,
    /// 日志是否因超长被截断。
    pub log_truncated: bool,
    /// R117：结束时刻距**最后一条 robot 输出**的静默时长（从未收到任何输出 = 全程耗时）。
    ///
    /// 与 `elapsed` 区分：长探测尾部静默时 `silent_for ≪ elapsed`；探测/抓取失败错误
    /// 文案用它如实报告「最后一条输出后静默多久」，避免把总耗时说成静默时长。
    pub silent_for: Duration,
    /// R117：本命令是否收到过至少一条 robot 输出（区分启动静默 / 输出后静默）。
    pub first_output_seen: bool,
    /// R117：最后一条 `MSG` 事件的 robot code（诊断用；无 MSG 输出为 `None`）。
    ///
    /// 只保留 code（语言无关、不含盘片内容/路径），用于 `[MAKEMKV_STALLED]` 诊断与日志。
    pub last_message_code: Option<u32>,
}

impl CommandRun {
    /// 是否正常跑完（未取消/未超时）。
    pub fn completed(&self) -> bool {
        self.abort.is_none()
    }
}

// ---------------------------------------------------------------------------
// 执行泵
// ---------------------------------------------------------------------------

/// 该 robot 事件是否**明确表示已越过 HK 下载阶段**（进入盘片解析/抓取/落盘）。
///
/// R63 Blocking A 判据：`MSG:3338` 只是「开始下载 HK」，没有 3339 时旧状态机会永久停在
/// `Downloading`；一旦出现下面的进度/盘片信息/落盘类事件，说明 HK 阶段已经过去（MakeMKV
/// 在开始解析盘片/写文件前必须完成或放弃 HK 下载），必须转入 `Completed`，否则抓盘中途
/// 正常的 35s+ 静默（划痕重试/复用刷盘）会被误判为 HK 停滞甚至被 kill。
fn event_marks_hk_completed(event: &RobotEvent) -> bool {
    use crate::makemkv::message as msg;
    match event {
        RobotEvent::Progress { .. } | RobotEvent::ProgressStage { .. } => true,
        RobotEvent::TitleCount(_)
        | RobotEvent::CInfo { .. }
        | RobotEvent::TInfo { .. }
        | RobotEvent::SInfo { .. } => true,
        RobotEvent::Msg { code, .. } => matches!(
            *code,
            msg::MSG_DIRECT_DISC_ACCESS
                | msg::MSG_FILE_ADDED
                | msg::MSG_HASH_TABLE_LOADED
                | msg::MSG_RIP_SUMMARY_BEFORE
                | msg::MSG_RIP_TITLES_SAVED
                | msg::MSG_RIP_COMPLETED
                | msg::MSG_RIP_SUMMARY_AFTER
                | msg::MSG_RIP_COPY_COMPLETED
                | msg::MSG_OPERATION_COMPLETED
        ),
        // DRV 是扫描阶段的行（`info disc:9999`），不代表已越过 HK。
        RobotEvent::Drive(_) => false,
    }
}

/// 执行一条 makemkvcon 命令，把 robot 事件逐条交给回调（HK 信号单独回调）。
///
/// - 每行先解析为 [`RobotEvent`]；无法解析的行也计入「活动」（避免误判 HK 停滞）；
/// - `on_event` 收到每条解析成功的事件（命令层可据此累计 [`crate::makemkv::model::DiscInfo`]
///   或抓取监控状态）；
/// - `on_hk` 收到 HK 状态变化（开始/失败/停滞/恢复）**与该时刻的完整快照**（含
///   `last_message`/`silent_for`），UI 据此实时展示横幅（R61：探测阶段不再等命令结束）；
/// - **到点主动杀**：整体/空闲/HK 硬失败/取消任一命中 → 立即 kill + 有界回收后返回，
///   不等子进程自己退出（见模块文档）；
/// - 终止原因见 [`CommandRun::abort`]；**本函数不 panic**，spawn 失败通过 `Err` 返回。
pub fn run_command(
    command: &MakemkvCommand,
    spawner: &dyn ProcessSpawner,
    limits: &RunLimits,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    on_event: &mut dyn FnMut(&RobotEvent, Instant),
    on_hk: &mut dyn FnMut(HkSignal, HkSnapshot),
) -> Result<CommandRun, SpawnFailure> {
    run_command_inner(
        command, spawner, limits, clock, cancel, on_event, on_hk, None,
    )
}

/// R118/R117：同 [`run_command`]，额外启用 **salvage**（输出完整但退出阻塞）回收钩子。
///
/// 探测命令层用它实现「robot 输出已完整（TCOUNT + 全部 title 的 TINFO/SINFO 到齐）后，
/// 短窗口（默认 2.5s）无新输出 → 判定收尾阻塞 → kill 并回收已解析标题」；输出不完整时
/// 不会触发（继续按整体超时/静默重试处理）。kill 未确认时调用方不得把结果当作 salvage 成功。
#[allow(clippy::too_many_arguments)]
pub fn run_command_with_salvage(
    command: &MakemkvCommand,
    spawner: &dyn ProcessSpawner,
    limits: &RunLimits,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    on_event: &mut dyn FnMut(&RobotEvent, Instant),
    on_hk: &mut dyn FnMut(HkSignal, HkSnapshot),
    salvage: &SalvageHooks<'_>,
) -> Result<CommandRun, SpawnFailure> {
    run_command_inner(
        command,
        spawner,
        limits,
        clock,
        cancel,
        on_event,
        on_hk,
        Some(salvage),
    )
}

/// [`run_command`]/[`run_command_with_salvage`] 的共同实现（避免重复执行泵逻辑）。
#[allow(clippy::too_many_arguments)]
fn run_command_inner(
    command: &MakemkvCommand,
    spawner: &dyn ProcessSpawner,
    limits: &RunLimits,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    on_event: &mut dyn FnMut(&RobotEvent, Instant),
    on_hk: &mut dyn FnMut(HkSignal, HkSnapshot),
    salvage: Option<&SalvageHooks<'_>>,
) -> Result<CommandRun, SpawnFailure> {
    let mut process = spawner.spawn(command)?;
    let start = clock.now();
    let mut last_activity = start;
    let mut parser = RobotParser::new();
    let mut hk = HkTracker::new(limits.hk_stall_after, limits.hk_abort_after);
    let mut log = String::new();
    let mut log_truncated = false;
    let mut abort = None;
    let mut exit_code = None;
    let poll = limits.poll_interval;
    // R64：通用停滞 watchdog 是否已报过横幅（只报一次；恢复输出时清除）。
    let mut silence_stalled = false;
    // R117：是否已收到过任何 robot 输出（含无法解析的行）；用于区分启动阶段静默。
    let mut first_output_seen = false;
    // R117：最后一条 MSG 的 robot code（仅诊断，不含文本/盘片内容）。
    let mut last_message_code: Option<u32> = None;
    // R118：salvage 需要按 parser 硬条件判断「robot 输出是否已完整」，仅在启用时保留事件。
    let mut seen_events: Vec<RobotEvent> = Vec::new();

    loop {
        if cancel.is_cancelled() {
            abort = Some(AbortReason::Cancelled);
            break;
        }
        let now = clock.now();
        // R70 Major 3：**先** poll 再判定 abort。`abort_due` 依赖 `poll` 置位的
        // `stall_reported`（`observe_activity` 不会在长静默时补置位）；旧实现只在
        // `ProcessWait::Timeout` 分支 poll，休眠唤醒/调度抖动导致时钟一次跨过 HK 硬失败
        // 阈值时，`abort_due` 会先看到「未停滞」而绕过 HK 分类，被通用停滞误杀
        // （丢失 HK 指引/workaround）。这里保证每轮判定前 HK 状态机已推进到 `now`。
        if let Some(signal) = hk.poll(now) {
            on_hk(signal, hk.snapshot(now));
        }
        // R118/R117：salvage——robot 输出已完整（parser 硬条件：TCOUNT + 全部 title 的
        // TINFO/SINFO 到齐）但短窗口内没有新输出 → 判定退出前光驱收尾阻塞，主动 kill 并
        // 以 `Salvaged` 结束（命令层回收已解析标题，不当作读盘失败）。
        // 只在 HK 未下载中启用：HK 阶段的静默/失败仍由 HK 状态机与整体超时负责。
        if let Some(salvage) = salvage {
            if !hk.is_downloading()
                && now.saturating_duration_since(last_activity) >= salvage.after
                && (salvage.is_complete)(&seen_events)
            {
                abort = Some(AbortReason::Salvaged);
                break;
            }
        }
        // HK 硬失败优先于通用超时（错误码分类更准确；见模块文档）。
        if hk.abort_due(now) {
            abort = Some(AbortReason::HkUnavailable);
            break;
        }
        // R64：通用停滞硬失败（hkFailTimeout，默认 120s）——进程存活但长期无任何新输出
        // （含「进度 100% 后不退出」）；主动 kill，不等 600s 空闲超时。
        // R70 Major 3：HK 下载进行中必须避让（与 `stall_after` 横幅口径一致）：该阶段由
        // HK 状态机负责 `[MAKEMKV_HK_UNAVAILABLE]`，否则配置 `hk_abort_after=None` 时
        // 通用停滞会把 HK 卡死误杀成 `[MAKEMKV_STALLED]`。
        // R117：启动阶段（尚无首条输出）可用更短阈值 `startup_stall_abort_after`；
        // 首条输出之后一律用 `stall_abort_after`（`None` = 回退，保持 R64 语义）。
        let stall_limit = if first_output_seen {
            limits.stall_abort_after
        } else {
            limits
                .startup_stall_abort_after
                .or(limits.stall_abort_after)
        };
        if let Some(limit) = stall_limit {
            if !hk.is_downloading() && now.saturating_duration_since(last_activity) >= limit {
                abort = Some(AbortReason::Stalled);
                break;
            }
        }
        if let Some(limit) = limits.idle_timeout {
            if now.saturating_duration_since(last_activity) >= limit {
                abort = Some(AbortReason::Timeout);
                break;
            }
        }
        if let Some(deadline) = effective_overall_deadline(start, limits, &hk) {
            if now >= deadline {
                abort = Some(AbortReason::Timeout);
                break;
            }
        }
        match process.next_line(poll) {
            ProcessWait::Line(line) => {
                let now = clock.now();
                // R64：通用停滞后重新有输出 → 发一次恢复信号清掉 UI 横幅。
                if silence_stalled {
                    silence_stalled = false;
                    let silent_for = now.saturating_duration_since(last_activity);
                    on_hk(HkSignal::SilenceRecovered { silent_for }, hk.snapshot(now));
                }
                last_activity = now;
                first_output_seen = true;
                append_log(&mut log, &mut log_truncated, &line);
                let events = parser.push_line(&line);
                if events.is_empty() {
                    // 未知/畸形行也是「有输出」，必须刷新 HK 活动时间（否则误报停滞）。
                    if let Some(signal) = hk.observe_activity(now) {
                        on_hk(signal, hk.snapshot(now));
                    }
                    continue;
                }
                for event in events {
                    if let RobotEvent::Msg { code, .. } = &event {
                        last_message_code = Some(*code);
                    }
                    if salvage.is_some() {
                        seen_events.push(event.clone());
                    }
                    let signal = match &event {
                        RobotEvent::Msg { code, text, .. } => hk.on_message(*code, text, now),
                        _ => hk.observe_activity(now),
                    };
                    // R63 Blocking A：明确进入盘片解析/抓取/落盘阶段 → HK 阶段已越过，
                    // 转入 Completed 后不再判定停滞/硬失败（否则 3338 成功后正常抓盘的
                    // 长静默会被误杀）。R70 Major 3：转换前若已报过停滞，`mark_completed`
                    // 会返回一次 `Recovered`——**必须转发**给 UI 清横幅（旧实现丢弃返回值，
                    // 已恢复的 HK 停滞横幅会一直留到任务结束）。
                    if event_marks_hk_completed(&event) {
                        if let Some(signal) = hk.mark_completed(now) {
                            on_hk(signal, hk.snapshot(now));
                        }
                    }
                    if let Some(signal) = signal {
                        on_hk(signal, hk.snapshot(now));
                    }
                    on_event(&event, now);
                }
            }
            ProcessWait::Timeout => {
                let now = clock.now();
                if let Some(signal) = hk.poll(now) {
                    on_hk(signal, hk.snapshot(now));
                }
                // R64：通用停滞横幅（35s 无任何新输出）。HK 下载进行中时避让：该阶段由
                // HK 状态机发 HK 文案（避免同一段静默两条横幅）。
                if !silence_stalled && !hk.is_downloading() {
                    if let Some(threshold) = limits.stall_after {
                        let silent_for = now.saturating_duration_since(last_activity);
                        if silent_for >= threshold {
                            silence_stalled = true;
                            on_hk(HkSignal::SilenceStalled { silent_for }, hk.snapshot(now));
                        }
                    }
                }
            }
            ProcessWait::Eof => {
                // 外部（取消命令/Job Object）终止时读通道先 EOF，取消原因必须如实上报。
                if cancel.is_cancelled() {
                    abort = Some(AbortReason::Cancelled);
                } else {
                    exit_code = process.exit_code();
                }
                break;
            }
        }
    }

    let mut kill_unconfirmed = false;
    if abort.is_some() {
        // 到点主动杀：kill 不阻塞；随后有界 try_wait + 有界 drain，绝不 wait()。
        let reclaimed = terminate_and_reclaim(&mut *process, &mut log, &mut log_truncated);
        kill_unconfirmed = reclaimed.kill_unconfirmed;
        if exit_code.is_none() {
            exit_code = reclaimed.exit_code;
        }
    }

    // R63：正常 EOF（未取消/未超时/未 HK 硬失败）表示命令已跑完，HK 阶段必然已越过；
    // 清掉可能残留的 `Downloading`，避免 info/rip 结束后 DTO 仍显示「正在下载 HK」。
    // R70 Major 3：正常 EOF 也**必须**清掉两类停滞横幅：
    // - 通用停滞（35s 静默横幅）若在 EOF 前没有新输出，旧实现不发恢复信号，前端横幅会
    //   一直留到整个任务结束（多标题抓取时第 2/3 个标题每条 Progress 都带 stalled=true）；
    // - HK 陈旧停滞经 `mark_completed` 的 `Recovered` 返回值同样要转发（不是丢弃）。
    let end = clock.now();
    // R117：静默时长以「最后一条输出」为基准（从未输出 = 全程），供探测错误诊断使用。
    let silent_for = end.saturating_duration_since(last_activity);
    if abort.is_none() {
        if silence_stalled {
            let silent_for = end.saturating_duration_since(last_activity);
            on_hk(HkSignal::SilenceRecovered { silent_for }, hk.snapshot(end));
        }
        if let Some(signal) = hk.mark_completed(end) {
            on_hk(signal, hk.snapshot(end));
        }
    }

    Ok(CommandRun {
        exit_code,
        elapsed: end.saturating_duration_since(start),
        abort,
        kill_unconfirmed,
        hk: hk.snapshot(end),
        log,
        log_truncated,
        silent_for,
        first_output_seen,
        last_message_code,
    })
}

/// 生效的整体 deadline：HK 停滞（且配置硬失败）时至少延到「最后活动 + hk_abort_after」，
/// 让 HK 硬失败错误码可达（默认整体 90s < HK 120s）。
fn effective_overall_deadline(
    start: Instant,
    limits: &RunLimits,
    hk: &HkTracker,
) -> Option<Instant> {
    let base = limits
        .overall_timeout
        .and_then(|limit| start.checked_add(limit));
    let Some(abort_after) = limits.hk_abort_after else {
        return base;
    };
    if !hk.is_stalled() {
        return base;
    }
    let Some(hk_deadline) = hk
        .last_activity()
        .and_then(|last| last.checked_add(abort_after))
    else {
        return base;
    };
    Some(match base {
        Some(base) => base.max(hk_deadline),
        None => hk_deadline,
    })
}

/// 追加一行到捕获日志（超过上限只标记截断）。
fn append_log(log: &mut String, truncated: &mut bool, line: &str) {
    if log.len() < MAX_CAPTURED_LOG_BYTES {
        log.push_str(line);
        log.push('\n');
    } else {
        *truncated = true;
    }
}

/// 终止结果（kill 后的有界回收）。
struct Reclaimed {
    exit_code: Option<i32>,
    kill_unconfirmed: bool,
}

/// 立即终止并做**有界**输出回收：任何情况下都不会无限阻塞。
///
/// 关键点（真机缺陷根因）：Windows 上进程若卡在内核态驱动 IRP（SCSI 直通/HK 网络等待），
/// `TerminateProcess` 只是置终止标记，`Child::wait()` 会一直阻塞到 IRP 返回——旧实现
/// 因此在 deadline 后卡了 4+ 分钟。这里只 `try_wait` 轮询 [`KILL_REAP_BUDGET`]。
fn terminate_and_reclaim(
    process: &mut dyn MakemkvProcess,
    log: &mut String,
    log_truncated: &mut bool,
) -> Reclaimed {
    process.kill();
    let mut exit_code = None;
    let mut exited = false;
    let reap_started = Instant::now();
    let reap_deadline = reap_started + KILL_REAP_BUDGET;
    // R4：预算过半仍未退出时补一次终止请求（卡在 IRP 返回边界的进程常能被第二次
    // TerminateProcess 命中）；整个回收窗口最多补一次，绝不无界重试。
    let reissue_at = reap_started + KILL_REAP_BUDGET / 2;
    let mut kill_reissued = false;
    loop {
        match process.try_wait() {
            ProcessState::Exited(code) => {
                exit_code = code;
                exited = true;
                break;
            }
            ProcessState::Running => {
                let now = Instant::now();
                if now >= reap_deadline {
                    break;
                }
                if !kill_reissued && now >= reissue_at {
                    kill_reissued = true;
                    process.reissue_kill();
                }
                std::thread::sleep(KILL_POLL_INTERVAL);
            }
        }
    }
    let kill_unconfirmed = !exited;

    // 回收读线程已缓冲的最后几行（错误码/失败消息常在进程被杀前一刻输出）。
    let drain_deadline = Instant::now() + KILL_DRAIN_BUDGET;
    let mut drained = 0usize;
    loop {
        match process.try_line() {
            LineDrain::Line(line) => {
                append_log(log, log_truncated, &line);
                drained += 1;
                if drained >= MAX_DRAINED_LINES {
                    break;
                }
            }
            LineDrain::Eof => break,
            LineDrain::Empty => {
                if Instant::now() >= drain_deadline {
                    break;
                }
                std::thread::sleep(KILL_POLL_INTERVAL);
            }
        }
    }

    Reclaimed {
        exit_code,
        kill_unconfirmed,
    }
}

// ---------------------------------------------------------------------------
// 生产进程实现
// ---------------------------------------------------------------------------

/// 真正的 makemkvcon 进程工厂（**单测禁止使用**；只由命令层在用户显式抓取/探测时构造）。
pub struct RealSpawner {
    exe: PathBuf,
    job: Option<Arc<ProcessJob>>,
    /// R126：spawn 后登记到自有子进程注册表的上下文（`None` = 本 spawn 点无法映射光驱，
    /// 不登记）。
    owned: Option<OwnedChildSpec>,
}

/// R126/R4：一次 spawn 的登记上下文。
///
/// `drive` 为 `None` 表示「本应用创建但无法映射到具体光驱」（CLI 原样命令/`list` 等）：
/// 这类登记**不会**被按盘清理命中，只由 [`child_registry::cleanup_stale_for_kinds`]
/// 在同类任务启动前的 preflight 处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedChildSpec {
    /// 所属光驱（大写盘符；`None` = 无法映射，只做无盘 preflight 清理）。
    pub drive: Option<char>,
    /// 操作类型（probe/rip/backup/cli）。
    pub kind: ChildKind,
    /// 任务/探测槽位 id（诊断用）。
    pub job_id: Option<String>,
}

impl RealSpawner {
    /// 用已解析的 `makemkvcon64.exe` 路径与可选 Job Object 构造。
    pub fn new(exe: impl Into<PathBuf>, job: Option<Arc<ProcessJob>>) -> Self {
        Self {
            exe: exe.into(),
            job,
            owned: None,
        }
    }

    /// R126：登记本 spawner 启动的子进程（pid + OS 创建时间/映像路径）到自有子进程注册表。
    ///
    /// `drive = None`（ISO/目录/`disc:N` 显式索引/list 枚举等无法映射到具体光驱的调用）
    /// → **不登记**：按盘清理只处理能映射光驱的 own child，宁可不登记也不误归属/跨盘误杀。
    /// 登记失败只影响残留清理能力，**绝不阻断**抓取/探测本身。
    ///
    /// R4：无法映射光驱、但仍可能卡在光驱 I/O 上的命令请改用
    /// [`Self::with_owned_unscoped_child`]（登记 `drive=None`，由
    /// [`child_registry::cleanup_stale_for_kinds`] 做同类 preflight 清理）。
    pub fn with_owned_child(
        mut self,
        drive: Option<char>,
        kind: ChildKind,
        job_id: Option<String>,
    ) -> Self {
        self.owned = drive.map(|drive| OwnedChildSpec {
            drive: Some(drive),
            kind,
            job_id,
        });
        self
    }

    /// R4：登记**无盘（`drive=None`）**的自有子进程（CLI `list` 等无法映射光驱的命令）。
    ///
    /// 与 [`Self::with_owned_child`] 的区别：这里即使无法映射光驱也登记，让下一轮同类
    /// 命令的 preflight（[`child_registry::cleanup_stale_for_kinds`]）能识别并清理上一轮
    /// 卡在内核 IRP 的残留，避免多次调用堆叠孤儿 `makemkvcon64.exe` 争抢光驱。
    /// 按盘清理入口**永不**触碰本类登记（跨盘误杀防线）。
    pub fn with_owned_unscoped_child(
        mut self,
        kind: ChildKind,
        job_id: Option<String>,
    ) -> Self {
        self.owned = Some(OwnedChildSpec {
            drive: None,
            kind,
            job_id,
        });
        self
    }

    /// 可执行文件路径。
    pub fn exe(&self) -> &std::path::Path {
        &self.exe
    }
}

impl ProcessSpawner for RealSpawner {
    fn spawn(&self, command: &MakemkvCommand) -> Result<Box<dyn MakemkvProcess>, SpawnFailure> {
        // build() 的第一个元素是 program 名；真实执行统一用 resolver 解析出的绝对路径。
        let args = command.build().into_iter().skip(1).collect::<Vec<String>>();
        let mut process = Command::new(&self.exe);
        process
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // R4：零竞态绑定 Job（Windows x64：CREATE_SUSPENDED + assign + NtResumeProcess；
        // Linux：独立进程组 + PDEATHSIG）。assign 失败只告警，不阻断任务。
        let mut child = crate::cd::job_guard::spawn_in_job(&mut process, self.job.as_deref())
            .map_err(|error| {
                SpawnFailure::new(format!(
                    "启动 {} 失败：{error}（请确认 MakeMKV 安装完整且未被安全软件拦截）",
                    self.exe.display()
                ))
            })?;
        // R126/R4：登记本应用自有子进程（drive 可映射或显式无盘登记）。
        // 失败只影响残留清理能力，不阻断任务。
        let registered_pid = match &self.owned {
            Some(spec) => {
                let pid = child.id();
                match child_registry::register_spawned(
                    pid,
                    spec.drive,
                    spec.kind,
                    spec.job_id.clone(),
                ) {
                    Ok(_) => Some(pid),
                    Err(error) => {
                        eprintln!(
                            "[makemkv][child-registry][warn] 子进程登记失败（pid={pid}，\
                             drive={:?}，kind={}）：{error}",
                            spec.drive, spec.kind
                        );
                        None
                    }
                }
            }
            None => None,
        };
        let (sender, receiver) =
            std::sync::mpsc::sync_channel::<(RawStream, String)>(READER_CHANNEL_CAPACITY);
        if let Some(stdout) = child.stdout.take() {
            spawn_stream_line_reader(stdout, RawStream::Stdout, sender.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_stream_line_reader(stderr, RawStream::Stderr, sender);
        }
        Ok(Box::new(ChildProcess {
            child,
            receiver,
            job: self.job.clone(),
            exit_code: None,
            reaped: false,
            eof: false,
            registered_pid,
        }))
    }
}

/// 读线程：按 `\n` 切行（UTF-8 容错），把「流标签 + 去掉行尾的文本」发回主线程。
///
/// R79：`RealSpawner`（robot 模式，两路合流交给解析器）与 `cli::RealRawSpawner`
/// （原样捕获，区分 stdout/stderr）共用本实现。
///
/// R70 Nit 10：与 [`RobotParser::MAX_PENDING_BYTES`] 同口径加**单行上限**
/// （[`MAX_READER_LINE_BYTES`]）：超长行截断为前缀 + 说明后缀，且持续丢弃到下一个
/// 换行，避免无换行大块数据把内存吃满；通道使用有界 `sync_channel`（背压）。
pub(crate) fn spawn_stream_line_reader<R: Read + Send + 'static>(
    reader: R,
    stream: RawStream,
    sender: SyncSender<(RawStream, String)>,
) {
    let _ = std::thread::Builder::new()
        .name("bluray-makemkv-reader".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                let mut truncated = false;
                let mut eof = false;
                // 读满一整行（不含行尾换行）或到 EOF；超长部分只保留前缀但继续消费。
                'line: loop {
                    let chunk = match reader.fill_buf() {
                        Ok(chunk) => chunk,
                        Err(_) => return,
                    };
                    if chunk.is_empty() {
                        eof = true;
                        break 'line;
                    }
                    match chunk.iter().position(|&byte| byte == b'\n') {
                        Some(index) => {
                            let end = index + 1;
                            if buffer.len() + end > MAX_READER_LINE_BYTES {
                                truncated = true;
                                let room = MAX_READER_LINE_BYTES.saturating_sub(buffer.len());
                                buffer.extend_from_slice(&chunk[..room]);
                            } else {
                                buffer.extend_from_slice(&chunk[..end]);
                            }
                            reader.consume(end);
                            break 'line;
                        }
                        None => {
                            if buffer.len() + chunk.len() > MAX_READER_LINE_BYTES {
                                truncated = true;
                                let room = MAX_READER_LINE_BYTES.saturating_sub(buffer.len());
                                buffer.extend_from_slice(&chunk[..room]);
                            } else {
                                buffer.extend_from_slice(chunk);
                            }
                            let consumed = chunk.len();
                            reader.consume(consumed);
                        }
                    }
                }
                if buffer.is_empty() && !truncated && eof {
                    break;
                }
                let mut text = String::from_utf8_lossy(&buffer)
                    .trim_end_matches(['\r', '\n'])
                    .to_string();
                if truncated {
                    text.push_str("…（单行超限已截断）");
                }
                if sender.send((stream, text)).is_err() {
                    break;
                }
                if eof {
                    break;
                }
            }
        });
}

/// 生产 [`MakemkvProcess`] 实现：stdout/stderr 两路行通道 + 进程句柄 + Job Object。
struct ChildProcess {
    child: Child,
    receiver: Receiver<(RawStream, String)>,
    job: Option<Arc<ProcessJob>>,
    exit_code: Option<i32>,
    /// 已确认退出（`try_wait`/读通道 EOF 后）。
    reaped: bool,
    /// 读通道已结束（不会再有输出）。
    eof: bool,
    /// R126：已登记到自有子进程注册表的 PID（`None` = 未登记/登记失败）。
    registered_pid: Option<u32>,
}

impl ChildProcess {
    /// 有界确认退出码：只 `try_wait` 轮询，**绝不 `wait()`**（内核 IRP 挂起时会无限阻塞）。
    fn reap_bounded(&mut self) {
        if self.reaped {
            return;
        }
        let deadline = Instant::now() + EOF_REAP_BUDGET;
        loop {
            match self.try_wait() {
                ProcessState::Exited(_) => return,
                ProcessState::Running => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(KILL_POLL_INTERVAL);
                }
            }
        }
    }
}

impl MakemkvProcess for ChildProcess {
    fn next_line(&mut self, timeout: Duration) -> ProcessWait {
        // R70 Blocking 1：**只**看读通道是否结束（`eof`）。子进程已确认退出（`reaped`）
        // 不代表两个读线程已把管道里缓冲的行消费完——旧实现因此会提前返回 Eof 丢行。
        if self.eof {
            return ProcessWait::Eof;
        }
        match self.receiver.recv_timeout(timeout) {
            Ok((_stream, line)) => ProcessWait::Line(line),
            Err(RecvTimeoutError::Timeout) => ProcessWait::Timeout,
            Err(RecvTimeoutError::Disconnected) => {
                self.eof = true;
                self.reap_bounded();
                ProcessWait::Eof
            }
        }
    }

    fn try_line(&mut self) -> LineDrain {
        // R70 Blocking 1：终止后 drain 只以读通道 EOF 为界——`terminate_and_reclaim`
        // 先 `try_wait()` 确认退出（置 `reaped`）再 drain，旧实现在这里因 `reaped`
        // 立即返回 Eof，管道/mpsc 缓冲中的 `MSG:5005`/错误尾部行全部丢失，
        // R65 的 `saved_titles_claim_from_log(&run.log)` 兜底在生产路径上失效。
        if self.eof {
            return LineDrain::Eof;
        }
        match self.receiver.try_recv() {
            Ok((_stream, line)) => LineDrain::Line(line),
            Err(std::sync::mpsc::TryRecvError::Empty) => LineDrain::Empty,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.eof = true;
                LineDrain::Eof
            }
        }
    }

    fn try_wait(&mut self) -> ProcessState {
        if self.reaped {
            return ProcessState::Exited(self.exit_code);
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.reaped = true;
                self.exit_code = status.code();
                ProcessState::Exited(self.exit_code)
            }
            Ok(None) => ProcessState::Running,
            Err(_) => {
                // 句柄异常：无法确认退出，按「已结束但无退出码」处理，避免死循环。
                self.reaped = true;
                self.exit_code = None;
                ProcessState::Exited(None)
            }
        }
    }

    fn kill(&mut self) {
        // 两个调用都不阻塞：Job Object 终止会连带子孙进程；child.kill 是 Job 不可用时的兜底。
        if let Some(job) = &self.job {
            let _ = job.terminate();
        }
        let _ = self.child.kill();
        // 非阻塞回收：已退出时立即同步 `reaped`/`exit_code`（供上层与 Drop 复用），
        // 未退出时交给终止路径有界轮询。
        if let Ok(Some(status)) = self.child.try_wait() {
            self.reaped = true;
            self.exit_code = status.code();
        }
    }

    fn reissue_kill(&mut self) {
        // R4：预算过半仍 Running 时的第二次内核终止请求（幂等、不等待）。
        if let Some(job) = &self.job {
            let _ = job.terminate();
        }
        let _ = self.child.kill();
    }

    fn exit_code(&mut self) -> Option<i32> {
        match self.try_wait() {
            ProcessState::Exited(code) => code,
            ProcessState::Running => None,
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        // 兜底：调用方提前 return/panic 时也不能留下 makemkvcon 孤儿（占用光驱）。
        // 注意：这里同样**不能 wait()**——进程可能卡在内核驱动 IRP，wait 会阻塞线程。
        if !self.reaped {
            if let Some(job) = &self.job {
                let _ = job.terminate();
            }
            let _ = self.child.kill();
            let _ = self.child.try_wait();
            self.reaped = true;
        }
        // R126：确认退出/PID 已被复用 → 注销登记；仍存活（kill 未确认、卡内核 IRP 的孤儿）
        // → 保留登记，交给后续 preflight 的 `cleanup_stale_for_drive` 识别并再清理。
        if let Some(pid) = self.registered_pid {
            child_registry::unregister_if_exited(pid);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::makemkv::command::DiscSource;
    use crate::makemkv::fake_runner::{FakeScript, FakeSpawner, VirtualClock, lines, secs};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn command() -> MakemkvCommand {
        MakemkvCommand::default_program()
            .robot_io()
            .info(DiscSource::disc(0))
    }

    fn limits(overall: Duration, stall: Duration, abort: Option<Duration>) -> RunLimits {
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

    fn run_script(
        script: FakeScript,
        limits: RunLimits,
    ) -> (
        Result<CommandRun, SpawnFailure>,
        Arc<VirtualClock>,
        Arc<FakeSpawner>,
        Vec<HkSignal>,
    ) {
        let clock = Arc::new(VirtualClock::new());
        let spawner = Arc::new(FakeSpawner::new(clock.clone(), vec![script]));
        let cancel = CancelFlag::new();
        let mut hk_signals = Vec::new();
        let run = run_command(
            &command(),
            spawner.as_ref(),
            &limits,
            clock.as_ref(),
            &cancel,
            &mut |_, _| {},
            &mut |signal, _snapshot| hk_signals.push(signal),
        );
        (run, clock, spawner, hk_signals)
    }

    #[test]
    fn cancel_flag_is_cloneable_and_sticky() {
        let flag = CancelFlag::new();
        let clone = flag.clone();
        assert!(!flag.is_cancelled());
        clone.cancel();
        assert!(flag.is_cancelled());
        flag.cancel();
        assert!(flag.is_cancelled());
    }

    #[test]
    fn real_spawner_reports_missing_executable_without_panicking() {
        // 不存在的可执行文件：spawn 失败 → 错误而不是 panic（测试不运行真实 makemkvcon）。
        let spawner = RealSpawner::new(
            PathBuf::from(r"Z:\definitely-missing\makemkvcon64.exe"),
            None,
        );
        let error = match spawner.spawn(&command()) {
            Ok(_) => panic!("不存在的可执行文件必须失败"),
            Err(error) => error,
        };
        assert!(error.message.contains("makemkvcon64.exe"));
        assert!(spawner.exe().ends_with("makemkvcon64.exe"));
    }

    #[test]
    fn run_limits_defaults_are_documented() {
        let info = RunLimits::info_defaults();
        assert_eq!(info.overall_timeout, Some(Duration::from_secs(90)));
        assert_eq!(info.hk_stall_after, Duration::from_secs(35));
        assert_eq!(
            info.hk_abort_after,
            Some(Duration::from_secs(120)),
            "探测默认必须在 120s HK 硬失败终止"
        );
        assert_eq!(info.idle_timeout, None);
        assert_eq!(
            info.stall_after, None,
            "info 阶段不启用通用停滞 watchdog（整体 90s 已兜底）"
        );
        assert_eq!(info.stall_abort_after, None);

        let rip = RunLimits::rip_defaults();
        assert_eq!(rip.overall_timeout, None);
        assert_eq!(
            rip.idle_timeout,
            Some(Duration::from_secs(600)),
            "600s 空闲超时只是最后安全网"
        );
        assert_eq!(rip.hk_stall_after, Duration::from_secs(35));
        assert_eq!(rip.hk_abort_after, Some(Duration::from_secs(120)));
        // R64：35s 通用停滞横幅 / 120s（hkFailTimeout）主动 kill —— 真机「PRGV 到 100%
        // 后挂死」必须在 120s 内主动失败，而不是等 600s 空闲超时。
        assert_eq!(rip.stall_after, Some(Duration::from_secs(35)));
        assert_eq!(rip.stall_abort_after, Some(Duration::from_secs(120)));
        assert_eq!(
            crate::makemkv::hk::DEFAULT_HK_FAIL_TIMEOUT,
            Duration::from_secs(120)
        );
        assert_eq!(AbortReason::Cancelled.as_str(), "cancelled");
        assert_eq!(AbortReason::Timeout.as_str(), "timeout");
        assert_eq!(AbortReason::HkUnavailable.as_str(), "hk_unavailable");
        assert_eq!(AbortReason::Stalled.as_str(), "stalled");

        let scan = RunLimits::drive_scan_defaults();
        // R4：真机 30s 扫描（含 ~26s 静默）必须在 60s/45s 内成功，不再被 20s/15s 误杀。
        assert_eq!(scan.overall_timeout, Some(Duration::from_secs(60)));
        assert_eq!(scan.idle_timeout, Some(Duration::from_secs(45)));
    }

    #[test]
    fn overall_deadline_actively_kills_and_returns_timeout() {
        // 完全无输出挂死：到 2s deadline 必须主动 kill 并在有界回收后返回。
        let (run, _clock, spawner, _) = run_script(
            FakeScript::new().hang(),
            limits(secs(2), secs(35), Some(secs(120))),
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(run.abort, Some(AbortReason::Timeout));
        assert_eq!(run.elapsed, secs(2), "应在注入时钟的 deadline 到点返回");
        assert_eq!(spawner.kill_calls(), 1, "deadline 到点必须主动 kill");
        assert!(!run.kill_unconfirmed, "fake 进程 kill 后立即确认退出");
        assert!(run.log.is_empty());
    }

    #[test]
    fn unresponsive_process_never_blocks_the_runner() {
        // 模拟 Windows 上「TerminateProcess 已发出但进程卡在内核 IRP、wait 会阻塞」：
        // kill 被忽略。run_command 仍必须在有界预算内返回（不能等它退出）。
        let started = Instant::now();
        let (run, _clock, spawner, _) = run_script(
            FakeScript::new().hang().ignore_kill(),
            limits(secs(1), secs(35), Some(secs(120))),
        );
        let wall = started.elapsed();
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(run.abort, Some(AbortReason::Timeout));
        assert_eq!(
            spawner.kill_calls(),
            1,
            "生产 kill() 只发一次；预算过半的补杀走 reissue_kill（fake 默认空实现）"
        );
        assert!(
            run.kill_unconfirmed,
            "忽略 kill 的进程必须在预算内标记为未确认退出"
        );
        assert!(
            wall < Duration::from_secs(2),
            "kill 后不得阻塞：实际 {wall:?}"
        );
    }

    #[test]
    fn hk_stall_emits_live_signal_then_aborts_with_hk_unavailable() {
        // 3338 后挂死：1s 停滞横幅信号；2s HK 硬失败主动 kill。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .hang(),
            limits(secs(5), secs(1), Some(secs(2))),
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(run.abort, Some(AbortReason::HkUnavailable));
        assert_eq!(run.elapsed, secs(2));
        assert_eq!(spawner.kill_calls(), 1);
        assert!(run.hk.attempted);
        assert!(run.hk.stall_seen);
        let stalled = signals
            .iter()
            .find_map(|signal| match signal {
                HkSignal::Stalled { silent_for } => Some(*silent_for),
                _ => None,
            })
            .expect("必须实时发出 Stalled 信号（UI 横幅）");
        assert_eq!(stalled, secs(1));
    }

    #[test]
    fn hk_stall_defers_generic_overall_timeout_until_hk_abort() {
        // 整体 2s、HK 硬失败 3s：停滞期间整体 deadline 延后，错误码必须是 HK_UNAVAILABLE
        // 而不是通用 TIMEOUT（真机默认 90s < 120s 时必须可达）。
        let (run, _clock, spawner, _) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .hang(),
            RunLimits {
                poll_interval: secs(1),
                overall_timeout: Some(secs(2)),
                idle_timeout: None,
                hk_stall_after: secs(1),
                hk_abort_after: Some(secs(3)),
                stall_after: None,
                stall_abort_after: None,
                startup_stall_abort_after: None,
            },
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(
            run.abort,
            Some(AbortReason::HkUnavailable),
            "HK 硬失败必须优先于通用超时"
        );
        assert_eq!(run.elapsed, secs(3));
        assert_eq!(spawner.kill_calls(), 1);
    }

    #[test]
    fn progress_after_3338_completes_hk_and_prevents_false_abort() {
        // R63 Blocking A：3338 成功后出现盘片进度 = HK 已越过；之后长时间静默（正常抓盘的
        // 划痕重试/刷盘）不得触发 HK 停滞/硬失败，只能按通用超时终止。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .line(secs(1), lines::prgv(1000, 0, 65535))
                .hang(),
            limits(secs(10), secs(1), Some(secs(2))),
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(
            run.abort,
            Some(AbortReason::Timeout),
            "HK 已越过后必须按通用超时处理，绝不能误报 HK_UNAVAILABLE"
        );
        assert_eq!(run.elapsed, secs(10));
        assert_eq!(
            run.hk.state,
            crate::makemkv::hk::HkState::Completed,
            "出现 PRGV 后 HK 状态必须转入 Completed"
        );
        assert!(!run.hk.stalled);
        assert!(!run.hk.stall_seen, "HK 越过后不得留下停滞标记");
        // 从未发出停滞横幅信号。
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Stalled { .. })),
            "{signals:?}"
        );
        assert_eq!(spawner.kill_calls(), 1);
    }

    /// R64：抓取默认限制（35s 横幅 / 120s hkFailTimeout kill），无整体超时/无 HK。
    fn rip_watchdog_limits() -> RunLimits {
        RunLimits {
            poll_interval: secs(1),
            overall_timeout: None,
            idle_timeout: Some(secs(600)),
            hk_stall_after: secs(35),
            hk_abort_after: Some(secs(120)),
            stall_after: Some(secs(35)),
            stall_abort_after: Some(secs(120)),
            startup_stall_abort_after: None,
        }
    }

    #[test]
    fn generic_stall_after_100_percent_emits_banner_then_kills_at_fail_timeout() {
        // R64 真机冒烟根因回归：PRGV 到 100% 后进程不退出（无任何新输出）。
        // 35s → 通用停滞横幅；120s（hkFailTimeout）→ 主动 kill + AbortReason::Stalled，
        // 绝不能挂到 600s 空闲超时。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(1), lines::prgv(65535, 65535, 65535))
                .hang(),
            rip_watchdog_limits(),
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(
            run.abort,
            Some(AbortReason::Stalled),
            "100% 后无输出必须按通用停滞主动失败"
        );
        assert_eq!(
            run.elapsed,
            secs(121),
            "最后一次输出（1s）+ hkFailTimeout（120s）到点 kill"
        );
        assert_eq!(spawner.kill_calls(), 1);
        let stalled = signals
            .iter()
            .find_map(|signal| match signal {
                HkSignal::SilenceStalled { silent_for } => Some(*silent_for),
                _ => None,
            })
            .expect("必须发出通用停滞横幅信号");
        assert_eq!(stalled, secs(35));
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Stalled { .. })),
            "无 3338 时不得误报 HK 停滞：{signals:?}"
        );
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::SilenceRecovered { .. })),
            "未恢复输出不得发恢复信号"
        );
    }

    #[test]
    fn generic_stall_recovers_when_output_resumes() {
        // 停滞横幅后重新出现输出（正常抓盘的划痕重试/刷盘）→ 发恢复信号并继续，不 kill。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::prgv(1000, 0, 65535))
                .line(secs(40), lines::prgv(65535, 65535, 65535))
                .exit(0),
            rip_watchdog_limits(),
        );
        let run = run.expect("fake spawn 不应失败");
        assert!(run.completed(), "{:?}", run.abort);
        assert_eq!(spawner.kill_calls(), 0, "恢复后正常完成不得 kill");
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::SilenceStalled { .. })),
            "35s 无输出应发通用停滞横幅：{signals:?}"
        );
        let recovered = signals
            .iter()
            .find_map(|signal| match signal {
                HkSignal::SilenceRecovered { silent_for } => Some(*silent_for),
                _ => None,
            })
            .expect("恢复输出必须发恢复信号清横幅");
        assert_eq!(recovered, secs(40));
    }

    #[test]
    fn hk_download_silence_uses_hk_wording_not_generic_watchdog() {
        // 3338 后静默：由 HK 状态机负责 HK 文案 + HK_UNAVAILABLE，通用 watchdog 避让。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .hang(),
            rip_watchdog_limits(),
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(run.abort, Some(AbortReason::HkUnavailable));
        assert_eq!(run.elapsed, secs(120));
        assert_eq!(spawner.kill_calls(), 1);
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Stalled { .. })),
            "HK 停滞横幅必须发出：{signals:?}"
        );
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::SilenceStalled { .. })),
            "HK 下载中不得重复发通用停滞横幅：{signals:?}"
        );
    }

    #[test]
    fn generic_stall_after_hk_completed_is_not_hk_unavailable() {
        // 3338 → PRGV（HK 已越过）→ 100% 后挂死：属于通用停滞（HK 文案不适用）。
        let (run, _clock, _spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .line(secs(1), lines::prgv(65535, 65535, 65535))
                .hang(),
            rip_watchdog_limits(),
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(
            run.abort,
            Some(AbortReason::Stalled),
            "HK 已越过后应归类通用停滞"
        );
        assert_eq!(run.hk.state, crate::makemkv::hk::HkState::Completed);
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::SilenceStalled { .. })),
            "{signals:?}"
        );
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Stalled { .. })),
            "HK 已越过不得再发 HK 停滞：{signals:?}"
        );
    }

    #[test]
    fn hk_stall_then_progress_emits_recovery_and_clears_stall() {
        // R63：3338 → 停滞（横幅）→ 进度到达 → Recovered + Completed；之后正常完成。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .line(secs(3), lines::prgv(65535, 65535, 65535))
                .exit(0),
            RunLimits {
                poll_interval: secs(1),
                overall_timeout: Some(secs(30)),
                idle_timeout: None,
                hk_stall_after: secs(1),
                hk_abort_after: Some(secs(60)),
                stall_after: None,
                stall_abort_after: None,
                startup_stall_abort_after: None,
            },
        );
        let run = run.expect("fake spawn 不应失败");
        assert!(run.completed(), "{:?}", run.abort);
        assert!(run.hk.stall_seen, "曾停滞标记保留");
        assert!(!run.hk.stalled, "恢复后当前停滞必须清除");
        assert_eq!(run.hk.state, crate::makemkv::hk::HkState::Completed);
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Stalled { .. })),
            "停滞横幅信号应实时发出：{signals:?}"
        );
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Recovered { .. })),
            "恢复信号必须发出以清除横幅：{signals:?}"
        );
        assert_eq!(spawner.kill_calls(), 0, "恢复后正常退出不得 kill");
    }

    #[test]
    fn idle_timeout_kills_process_without_output() {
        let clock = Arc::new(VirtualClock::new());
        let spawner = Arc::new(FakeSpawner::new(
            clock.clone(),
            vec![FakeScript::new().hang()],
        ));
        let cancel = CancelFlag::new();
        let limits = RunLimits {
            poll_interval: secs(1),
            overall_timeout: None,
            idle_timeout: Some(secs(2)),
            hk_stall_after: secs(35),
            hk_abort_after: None,
            stall_after: None,
            stall_abort_after: None,
            startup_stall_abort_after: None,
        };
        let run = run_command(
            &command(),
            spawner.as_ref(),
            &limits,
            clock.as_ref(),
            &cancel,
            &mut |_, _| {},
            &mut |_, _| {},
        )
        .expect("fake spawn 不应失败");
        assert_eq!(run.abort, Some(AbortReason::Timeout));
        assert_eq!(run.elapsed, secs(2));
        assert_eq!(spawner.kill_calls(), 1);
    }

    #[test]
    fn cancel_requested_from_event_callback_stops_next_poll() {
        let clock = Arc::new(VirtualClock::new());
        let spawner = Arc::new(FakeSpawner::new(
            clock.clone(),
            vec![
                FakeScript::new()
                    .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                    .hang(),
            ],
        ));
        let cancel = CancelFlag::new();
        let limits = RunLimits {
            poll_interval: secs(1),
            overall_timeout: None,
            idle_timeout: None,
            hk_stall_after: secs(35),
            hk_abort_after: None,
            stall_after: None,
            stall_abort_after: None,
            startup_stall_abort_after: None,
        };
        let mut events = 0usize;
        let cancel_in_callback = cancel.clone();
        let run = run_command(
            &command(),
            spawner.as_ref(),
            &limits,
            clock.as_ref(),
            &cancel,
            &mut |_, _| {
                events += 1;
                cancel_in_callback.cancel();
            },
            &mut |_, _| {},
        )
        .expect("fake spawn 不应失败");
        assert_eq!(events, 1);
        assert_eq!(run.abort, Some(AbortReason::Cancelled));
        assert_eq!(spawner.kill_calls(), 1);
    }

    #[test]
    fn cancel_returns_within_bounded_budget_even_if_process_ignores_kill() {
        // 取消路径同样不得阻塞在子进程回收上（rip 侧「kill 后 ≤1s 返回」契约）。
        let started = Instant::now();
        let clock = Arc::new(VirtualClock::new());
        let spawner = Arc::new(FakeSpawner::new(
            clock.clone(),
            vec![FakeScript::new().hang().ignore_kill()],
        ));
        let cancel = CancelFlag::new();
        cancel.cancel();
        let limits = RunLimits {
            poll_interval: secs(1),
            overall_timeout: None,
            idle_timeout: None,
            hk_stall_after: secs(35),
            hk_abort_after: None,
            stall_after: None,
            stall_abort_after: None,
            startup_stall_abort_after: None,
        };
        let run = run_command(
            &command(),
            spawner.as_ref(),
            &limits,
            clock.as_ref(),
            &cancel,
            &mut |_, _| {},
            &mut |_, _| {},
        )
        .expect("fake spawn 不应失败");
        let wall = started.elapsed();
        assert_eq!(run.abort, Some(AbortReason::Cancelled));
        assert_eq!(
            spawner.kill_calls(),
            1,
            "生产 kill() 只发一次；预算过半的补杀走 reissue_kill（fake 默认空实现）"
        );
        assert!(run.kill_unconfirmed);
        assert!(
            wall < Duration::from_secs(1),
            "取消后必须在 1s 内有界返回：实际 {wall:?}"
        );
    }

    #[test]
    fn normal_eof_completes_with_exit_code_and_log() {
        let (run, _clock, spawner, _) = run_script(
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .line(secs(1), lines::prgv(100, 100, 100))
                .exit(0),
            limits(secs(30), secs(35), Some(secs(120))),
        );
        let run = run.expect("fake spawn 不应失败");
        assert!(run.completed());
        assert_eq!(run.exit_code, Some(0));
        assert_eq!(spawner.kill_calls(), 0, "正常完成不得 kill");
        assert!(run.log.contains("MakeMKV started"));
        assert!(run.log.contains("PRGV:100,100,100"));
    }

    // ─── R70：最终复审修复回归（Blocking 1 / Major 3 / Major 6 / Nit 10）──────────

    #[test]
    fn terminate_drain_keeps_buffered_lines_after_try_wait_confirms_exit() {
        // R70 Blocking 1：`terminate_and_reclaim` 先 `try_wait()`（置 reaped=true）再 drain；
        // 旧 `ChildProcess::try_line`/`FakeProcess::try_line` 因 reaped/ended 立即返回 Eof，
        // 管道里缓冲的 `MSG:5036`（保存完成消息）被丢弃，R65 日志兜底在生产路径上失效。
        // 这里让两条行同处 1s 偏移：第一条在到点前被消费，第二条在 abort 后由 drain 补回。
        let (run, _clock, spawner, _) = run_script(
            FakeScript::new()
                .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
                .line(secs(1), lines::prgv(65535, 65535, 65535))
                .line(secs(1), lines::msg(5036, 0, &["1"], "复制完成"))
                .hang(),
            limits(secs(1), secs(35), Some(secs(120))),
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(run.abort, Some(AbortReason::Timeout));
        assert_eq!(spawner.kill_calls(), 1);
        assert!(
            run.log.contains("MSG:5036"),
            "kill 后必须 drain 缓冲中的保存完成消息（Blocking 1）：{:?}",
            run.log
        );
    }

    #[test]
    fn loop_top_hk_poll_prevents_sleep_wake_misclassifying_hk_stall_as_generic() {
        // R70 Major 3/6：休眠唤醒或调度抖动让一次轮询跨过 HK 硬失败阈值（120s）时，
        // 旧实现只在 Timeout 分支 poll，循环顶 `abort_due` 看到「未停滞」→ 误判通用停滞。
        // poll_interval=200s 模拟一次跨 200s 的时钟跳跃，必须仍归类 HK_UNAVAILABLE。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .hang(),
            RunLimits {
                poll_interval: secs(200),
                overall_timeout: None,
                idle_timeout: None,
                hk_stall_after: secs(35),
                hk_abort_after: Some(secs(120)),
                stall_after: Some(secs(35)),
                stall_abort_after: Some(secs(120)),
                startup_stall_abort_after: None,
            },
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(
            run.abort,
            Some(AbortReason::HkUnavailable),
            "时钟跳变跨过阈值时必须先 poll HK 再判 abort（保留 HK 指引）：{signals:?}"
        );
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Stalled { .. })),
            "必须发出 HK 停滞信号：{signals:?}"
        );
        assert_eq!(spawner.kill_calls(), 1);
    }

    #[test]
    fn generic_stall_abort_does_not_kill_during_hk_download_when_hk_abort_disabled() {
        // R70 Major 6：`hk_abort_after=None` + `stall_abort_after=Some(...)` 时，HK 下载阶段
        // 不得被通用停滞 watchdog 误杀（与 35s 横幅的 `!hk.is_downloading()` 避让一致）。
        // 无 HK 硬失败时由 600s 空闲超时兜底为通用 TIMEOUT（而不是 STALLED）。
        let (run, _clock, _spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::hk_download_started())
                .hang(),
            RunLimits {
                poll_interval: secs(200),
                overall_timeout: None,
                idle_timeout: Some(secs(300)),
                hk_stall_after: secs(35),
                hk_abort_after: None,
                stall_after: Some(secs(35)),
                stall_abort_after: Some(secs(120)),
                startup_stall_abort_after: None,
            },
        );
        let run = run.expect("fake spawn 不应失败");
        assert_eq!(
            run.abort,
            Some(AbortReason::Timeout),
            "HK 下载中不得被通用停滞误杀：{signals:?}"
        );
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::Stalled { .. })),
            "HK 停滞横幅仍应发出：{signals:?}"
        );
    }

    #[test]
    fn silence_stall_banner_is_recovered_on_normal_eof() {
        // R70 Major 3：第 1 个标题静默 ≥35s（横幅）后进程**正常 EOF**（未被 kill）时，
        // runner 必须发一次 `SilenceRecovered` 清横幅；否则多标题抓取后续每条 Progress
        // 都带 stalled=true，前端横幅永久无法关闭。
        let (run, _clock, spawner, signals) = run_script(
            FakeScript::new()
                .line(secs(0), lines::prgv(1000, 0, 65535))
                .exit_after(secs(40), 0),
            rip_watchdog_limits(),
        );
        let run = run.expect("fake spawn 不应失败");
        assert!(run.completed(), "{:?}", run.abort);
        assert_eq!(run.exit_code, Some(0));
        assert_eq!(spawner.kill_calls(), 0, "正常 EOF 不得 kill");
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, HkSignal::SilenceStalled { .. })),
            "35s 静默必须先发通用停滞横幅：{signals:?}"
        );
        let recovered = signals
            .iter()
            .find_map(|signal| match signal {
                HkSignal::SilenceRecovered { silent_for } => Some(*silent_for),
                _ => None,
            })
            .expect("正常 EOF 必须发通用停滞恢复信号清横幅");
        assert_eq!(recovered, secs(40), "{signals:?}");
    }

    #[test]
    fn line_reader_truncates_oversized_lines_and_finishes_at_eof() {
        // R70 Nit 10：单行上限 + 有界通道；超长行（无换行大块数据）截断但不无限吃内存，
        // 末尾无换行的残行仍会投递，随后通道 EOF。
        let (sender, receiver) = std::sync::mpsc::sync_channel::<(RawStream, String)>(16);
        let mut input = Vec::new();
        input.extend_from_slice(b"SHORT\r\n");
        input.extend_from_slice(&vec![b'X'; MAX_READER_LINE_BYTES + 4096]);
        input.push(b'\n');
        input.extend_from_slice(b"TAIL");
        spawn_stream_line_reader(std::io::Cursor::new(input), RawStream::Stdout, sender);
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)).unwrap().1,
            "SHORT"
        );
        let truncated = receiver.recv_timeout(Duration::from_secs(5)).unwrap().1;
        assert!(
            truncated.ends_with("…（单行超限已截断）"),
            "超长行必须截断并标注：{}",
            truncated.len()
        );
        assert!(
            truncated.len() <= MAX_READER_LINE_BYTES + "…（单行超限已截断）".len(),
            "截断后长度必须有界：{}",
            truncated.len()
        );
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)).unwrap().1,
            "TAIL"
        );
        assert!(
            matches!(
                receiver.recv_timeout(Duration::from_secs(5)),
                Err(RecvTimeoutError::Disconnected)
            ),
            "EOF 后通道必须关闭"
        );
    }
}

/// R4：终止再补杀/驱动扫描超时的**跨平台**离线单测（不 spawn 真实进程）。
#[cfg(test)]
mod kill_budget_tests {
    use super::*;

    /// 直接驱动 [`terminate_and_reclaim`] 的最小进程假体（不启动任何真实进程）。
    struct ReapProbe {
        kill_calls: usize,
        reissue_calls: usize,
        /// 补杀是否真的生效（模拟第二次 `TerminateProcess` 后进程退出）。
        exit_on_reissue: bool,
        exited: bool,
    }

    impl ReapProbe {
        fn new(exit_on_reissue: bool) -> Self {
            Self {
                kill_calls: 0,
                reissue_calls: 0,
                exit_on_reissue,
                exited: false,
            }
        }
    }

    impl MakemkvProcess for ReapProbe {
        fn next_line(&mut self, _timeout: Duration) -> ProcessWait {
            ProcessWait::Eof
        }

        fn try_line(&mut self) -> LineDrain {
            LineDrain::Eof
        }

        fn try_wait(&mut self) -> ProcessState {
            if self.exited {
                ProcessState::Exited(Some(0))
            } else {
                ProcessState::Running
            }
        }

        fn kill(&mut self) {
            self.kill_calls += 1;
        }

        fn reissue_kill(&mut self) {
            self.reissue_calls += 1;
            if self.exit_on_reissue {
                self.exited = true;
            }
        }

        fn exit_code(&mut self) -> Option<i32> {
            self.exited.then_some(0)
        }
    }

    #[test]
    fn drive_scan_defaults_cover_real_world_30s_scan_with_26s_silence() {
        // R4 真机时间线：G: BD-RE + H: USB Audio CD 的 `info disc:9999` 合法耗时 ~30s，
        // 其中 ~26s 完全静默（MakeMKV 重试不可读数据扇区）。旧默认 20s/15s 必然误杀。
        let limits = RunLimits::drive_scan_defaults();
        assert_eq!(limits.overall_timeout, Some(Duration::from_secs(60)));
        assert_eq!(limits.idle_timeout, Some(Duration::from_secs(45)));
        assert!(
            limits.idle_timeout.expect("空闲超时必须启用") > Duration::from_secs(26),
            "26s 静默不得触发空闲超时"
        );
        assert!(
            limits.overall_timeout.expect("整体超时必须启用") > Duration::from_secs(30),
            "30s 扫描不得触发整体超时"
        );
    }

    #[test]
    fn terminate_and_reclaim_reissues_kill_mid_reap_when_still_running() {
        let mut probe = ReapProbe::new(true);
        let mut log = String::new();
        let mut truncated = false;
        let started = Instant::now();
        let reclaimed = terminate_and_reclaim(&mut probe, &mut log, &mut truncated);
        let wall = started.elapsed();
        assert_eq!(probe.kill_calls, 1, "首次 kill 只发一次");
        assert_eq!(
            probe.reissue_calls, 1,
            "回收预算过半仍 Running 时必须补一次终止请求"
        );
        assert!(
            !reclaimed.kill_unconfirmed,
            "补杀后确认退出，不得标记未确认"
        );
        assert_eq!(reclaimed.exit_code, Some(0));
        assert!(
            wall >= KILL_REAP_BUDGET / 2,
            "补杀必须发生在预算过半之后：{wall:?}"
        );
    }

    #[test]
    fn terminate_and_reclaim_marks_unconfirmed_when_still_running_at_deadline() {
        let mut probe = ReapProbe::new(false);
        let mut log = String::new();
        let mut truncated = false;
        let started = Instant::now();
        let reclaimed = terminate_and_reclaim(&mut probe, &mut log, &mut truncated);
        let wall = started.elapsed();
        assert_eq!(probe.kill_calls, 1);
        assert_eq!(probe.reissue_calls, 1, "整个回收窗口最多补杀一次");
        assert!(
            reclaimed.kill_unconfirmed,
            "到 deadline 仍 Running 必须如实标记 kill 未确认"
        );
        assert_eq!(reclaimed.exit_code, None);
        assert!(
            wall >= KILL_REAP_BUDGET,
            "必须等到回收预算耗尽才判定未确认：{wall:?}"
        );
        assert!(
            wall < Duration::from_secs(2),
            "未确认判定也必须有界：{wall:?}"
        );
    }
}
