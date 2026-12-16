//! R126：本应用自有子进程 **PID → 光驱/操作类型** 注册表 + 安全残留清理 API。
//!
//! ## 为什么需要
//!
//! R119 审计 P0-2：preflight 想「清理本应用在目标光驱上的残留子进程」时，只有租约里的
//! `pid`（[`crate::drive_lease`]），无法区分：
//! - 该 PID 是否**本应用创建**（PID 复用后可能已是用户自己的 MakeMKV GUI / 其它程序）；
//! - 它属于哪台光驱、什么操作（探测/抓取/播放/预览/缩略图…）；
//! - kill 已发出但进程卡在内核驱动 IRP（未确认退出）时，下一轮还能不能识别它。
//!
//! 本模块是**唯一**记录「本应用 spawn 了哪些子进程」的地方。安全边界：
//!
//! 1. **只按 PID 白名单操作**：清理只遍历注册表里的条目；用户自己的进程从未注册 →
//!    永远不在 `terminate_owned` / `cleanup_stale_for_drive` 的候选集里。
//! 2. **注册 & 终止都做 OS 身份复核**：PID + 创建时间 + 映像路径三者都必须匹配注册时
//!    记录的值；任一不匹配（PID 复用 / 不是当初那个进程）→ 拒绝注册、拒绝终止
//!    （Windows 用 `GetProcessTimes` + `QueryFullProcessImageNameW`，Linux 等价见
//!    「跨平台后端」）。
//! 3. **失败保守**：后端查询失败（`OpenProcess` 失败、权限不足、无法读取创建时间/路径）、
//!    `kill` 后有界等待未确认 → 一律视为「未确认」：`owned_alive` 返回 `false`
//!    （不谎报存活），但清理报告里计入 `unconfirmed`，调用方**不得**据此放行（见
//!    [`CleanupReport::verified_clear`]）。
//! 4. **drive 必须可映射**：spawn 点无法映射光驱（ISO/目录/`disc:N` 显式索引/`list`
//!    枚举等）时不注册；`drive: None`
//!    的条目不会匹配任何 `cleanup_stale_for_drive` 目标，绝不跨盘误杀。R4：确实可能卡在
//!    光驱 I/O 的无盘 CLI 命令用 [`register_spawned`] 显式登记 `drive=None`，只由
//!    [`cleanup_stale_for_kinds`] 按操作类型（[`ChildKind::Cli`]）做同类 preflight 清理。
//!
//! ## 分层
//!
//! - [`OwnedChildKey`] / [`OwnedChild`] / [`ChildKind`]：数据模型；
//! - [`ProcessBackend`]：**平台后端抽象（R127）**——Windows = `WindowsProcessBackend`
//!   （raw `kernel32` FFI）/ Linux = `LinuxProcBackend`（真实 `/proc` 查询与
//!   `SIGTERM`→`SIGKILL`）/ 其它非 Windows = `StubProcessBackend`（明确返回
//!   [`ProcessState::Unsupported`]）/ 单测 = fake（不 spawn 真实进程、不访问光驱）；
//! - [`ChildRegistry`]：线程安全 `Mutex<HashMap<u32, OwnedChild>>` + 注册/注销/快照/
//!   按盘查询/存活判定/按身份终止/残留清理；
//! - **全局单例** [`global`] + 便捷函数 [`register_spawned`] / [`unregister`] /
//!   [`unregister_if_exited`] / [`cleanup_stale_for_drive`] 等：spawn 点一行接入。
//!
//! ## 跨平台后端（R127）
//!
//! 核心数据与并发逻辑（[`OwnedChildKey`] 到 [`ChildRegistry`] 的全部方法）**平台无关**：
//! 只有 `ChildRegistry::new()` 经 `platform_backend()` 选择后端；Windows 专属代码全部收敛
//! 在 `#[cfg(windows)] mod win`，非 Windows 使用 `StubProcessBackend`。因此租约/并行调度/
//! 前端 DTO 中不会出现 `cfg(windows)`，也不会泄漏 `HANDLE`/`FILETIME` 等平台类型
//! （[`ProcessState`] 只含 `SystemTime`/`PathBuf`/数值错误码）。
//!
//! Linux 移植时的等价实现（未来新增 `LinuxProcessBackend`，核心逻辑零改动）：
//! - **创建时间防 PID 复用**：读 `/proc/<pid>/stat` 第 22 字段 `starttime`（自开机起的
//!   clock ticks，`sysconf(_SC_CLK_TCK)` 换算），与 `/proc/stat` 的 `btime` 相加得到绝对
//!   时间。为避免精度损失，后端内部应按原始 tick 精确比较，或统一用同一转换函数换算成
//!   [`SystemTime`]（本模块的 `OwnedChildKey.matches_identity` 依赖精确相等）。
//! - **映像路径**：`readlink("/proc/<pid>/exe")` → 绝对路径；进程退出后返回 `ENOENT`
//!   （映射为 [`ProcessState::Exited`]）；deleted 映像可能带 `" (deleted)"` 后缀，比较前
//!   应剥离。
//! - **存活/终止（无 PID 复用竞态）**：`kill(pid, 0)` 探活只是初筛；终止应在身份确认后
//!   `pidfd_open(2)`（Linux 5.3+）拿到绑定到该进程的 pidfd，再用 `pidfd_send_signal(2)`
//!   （Linux 5.1+）发 `SIGKILL`，最后 `poll(2)` 有界等待退出——pidfd 在打开时绑定进程，
//!   天然消除「复核后 PID 被复用」的 TOCTOU 窗口。老内核回退：`/proc/<pid>/stat` 复核后
//!   `kill`，接受与 Windows 同级的窄竞态。
//! - **权限失败**：`EPERM`/`EACCES` → [`ProcessState::Unknown`]（保守不杀）。
//!
//! ## 接入约定（调用方）
//!
//! - spawn 成功后立刻 `register_spawned(pid, Some(drive), kind, job_id)`；失败只记诊断，
//!   **不阻断** spawn（注册表是安全兜底，不是功能前提）。无法映射光驱、但可能卡在光驱
//!   I/O 的 CLI 命令（`list`/`f`/`reg`/`raw`）登记 `drive=None` + [`ChildKind::Cli`]，
//!   由下一轮同类命令的 [`cleanup_stale_for_kinds`] 清理。
//! - 进程确认退出（正常结束 / kill 确认 / 取消）/ `Drop` 兜底时调用
//!   [`unregister_if_exited`]：确认退出或 PID 已被复用 → 移除登记；仍存活且身份匹配 →
//!   **保留**（kill 未确认的孤儿留给下一轮 preflight 再清理，不能提前遗忘）。
//! - preflight 用 [`cleanup_stale_for_drive`]：只处理 drive 匹配且身份复核通过的 own child；
//!   报告 `unconfirmed > 0` 时不得放行目标光驱。
//!
//! ## 测试边界
//!
//! 逻辑单测全部走 fake [`ProcessBackend`]（虚拟时间/PID 状态），**不启动真实 MakeMKV、
//! 不访问光驱**；另有 trait 路由测试（fake 后端的 capture/inspect/terminate 调用计数）、
//! Unsupported 桩的 cfg/fake 测试；以及 1 个 `#[cfg(windows)]` 真机 FFI 冒烟测试只
//! spawn 一个短命 `powershell Start-Sleep`（可被 `TerminateProcess` 立即回收），验证创建
//! 时间/映像路径/终止/等待的真实行为。

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime};

/// 终止后「确认退出」的有界等待预算（与 makemkv runner 的 `KILL_REAP_BUDGET` 同量级）。
///
/// Windows 上 `TerminateProcess` 异步生效；进程可能卡在内核驱动 IRP 上永不退出。
/// 本模块**绝不无界等待**：超时即返回 [`TerminateOutcome::Unconfirmed`] 并保留登记。
pub const TERMINATE_WAIT_BUDGET: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

/// 本应用创建的子进程用途（preflight 诊断/日志用；不参与安全判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChildKind {
    /// makemkvcon 标题探测（`info disc:N` / DRV 扫描）。
    Probe,
    /// makemkvcon 抓取（`mkv`）。
    Rip,
    /// makemkvcon 备份（`backup --decrypt`）。
    Backup,
    /// mpv 播放（含来自抓取页的标题预览，二者共用 `player_start`）。
    Play,
    /// mpv 预览（保留：当前与 [`Self::Play`] 共用 `player_start`，接入点见报告）。
    Preview,
    /// mpv 缩略图抽帧（`disc::thumbnail`，尚未接入）。
    Thumbnail,
    /// CD 抓轨后端（cyanrip，尚未接入）。
    CdRip,
    /// CD 读偏移校准（cyanrip，尚未接入）。
    CdCalibration,
    /// makemkvcon 其它 CLI 子命令（`list`/`f`/`reg`/`raw`/驱动详情）。
    ///
    /// 这些命令无法映射到单台光驱（`list` 枚举全部光驱、`f`/`reg`/`raw` 可访问任意盘），
    /// 因此登记为 `drive=None`，由 [`ChildRegistry::cleanup_stale_for_kinds`] 在下一轮
    /// 同类 CLI 启动前做无盘 preflight 清理。
    Cli,
    /// UAC 提权 helper（尚未接入）。
    Helper,
    /// 其它本应用子进程（预留）。
    Other,
}

impl ChildKind {
    /// 稳定小写标签（日志/诊断用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Rip => "rip",
            Self::Backup => "backup",
            Self::Play => "play",
            Self::Preview => "preview",
            Self::Thumbnail => "thumbnail",
            Self::CdRip => "cd_rip",
            Self::CdCalibration => "cd_calibration",
            Self::Cli => "cli",
            Self::Helper => "helper",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for ChildKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 子进程身份键：PID + 创建时间 + 映像路径。
///
/// **创建时间**是防 PID 复用的核心：Windows 的 PID 会被回收复用，但两个进程的
/// `GetProcessTimes` 创建时间（FILETIME，100ns 精度）完全相同只可能是同一进程。
/// **映像路径**再加一道防线（同名 exe 也必须是同一绝对路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedChildKey {
    /// 进程 ID。
    pub pid: u32,
    /// `GetProcessTimes` 创建时间（`SYSTEMTIME`/`FILETIME` → `SystemTime`，100ns 精度）。
    pub created_at: SystemTime,
    /// `QueryFullProcessImageNameW` 返回的映像绝对路径。
    pub exe: PathBuf,
}

impl OwnedChildKey {
    /// 构造身份键（测试/诊断用；生产请用 [`ChildRegistry::capture_key`] /
    /// [`register_spawned`] 从 OS 直接读取，避免手写时间戳）。
    pub fn new(pid: u32, created_at: SystemTime, exe: impl Into<PathBuf>) -> Self {
        Self {
            pid,
            created_at,
            exe: exe.into(),
        }
    }

    /// 与 OS 当前观测到的身份是否一致（创建时间精确相等 + 映像路径大小写不敏感相等）。
    ///
    /// 创建时间由本模块同一转换函数产生（100ns 精度），因此精确比较不会误判；PID 复用
    /// 的进程创建时间必然不同。映像路径用大小写不敏感比较（Windows 路径语义），
    /// 避免 `C:\Windows\System32` 与 `C:\WINDOWS\system32` 形式差异误报。
    pub fn matches_identity(&self, identity: &ProcessIdentity) -> bool {
        self.created_at == identity.created_at && same_exe_path(&self.exe, &identity.exe)
    }
}

/// 注册表条目：本应用创建、仍在（或曾）持有的子进程。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedChild {
    /// 身份键（PID + 创建时间 + 映像路径）。
    pub key: OwnedChildKey,
    /// 所属光驱（`None` = 本应用创建但无法映射光驱；不会匹配任何按盘清理）。
    pub drive: Option<char>,
    /// 操作类型。
    pub kind: ChildKind,
    /// 任务/槽位 id（探测 id / job id 等，诊断用）。
    pub job_id: Option<String>,
    /// 注册时刻（墙钟；诊断用）。
    pub registered_at: SystemTime,
}

impl OwnedChild {
    /// 构造条目（测试/诊断用）。
    pub fn new(
        key: OwnedChildKey,
        drive: Option<char>,
        kind: ChildKind,
        job_id: Option<String>,
    ) -> Self {
        Self {
            key,
            drive: normalize_drive(drive),
            kind,
            job_id,
            registered_at: SystemTime::now(),
        }
    }
}

/// OS 观测到的进程身份（[`ProcessState::Alive`] 携带；平台无关 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    /// 创建时间（Windows `GetProcessTimes`；Linux 为 `/proc/<pid>/stat` starttime 换算）。
    pub created_at: SystemTime,
    /// 映像绝对路径（Windows `QueryFullProcessImageNameW`；Linux 为 `/proc/<pid>/exe`）。
    pub exe: PathBuf,
}

/// 只读 OS 探测/终止失败（无法判定，**不代表**进程已退出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectError {
    /// 失败的操作名（Windows：`OpenProcess` / `GetProcessTimes` / `QueryFullProcessImageNameW` …；
    /// Linux 后端：`readlink` / `pidfd_open` …）。
    pub operation: &'static str,
    /// 平台错误码（若有；Windows 为 Win32 `GetLastError`，Linux 后端为 errno）。
    pub code: Option<u32>,
    /// 可展示的中文说明。
    pub message: String,
}

impl InspectError {
    /// 构造错误。
    pub fn new(operation: &'static str, code: Option<u32>, message: impl Into<String>) -> Self {
        Self {
            operation,
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for InspectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            Some(code) => write!(
                f,
                "{} 失败（{} {code}）：{}",
                self.operation,
                if cfg!(windows) { "Win32" } else { "errno" },
                self.message
            ),
            None => write!(f, "{} 失败：{}", self.operation, self.message),
        }
    }
}

impl std::error::Error for InspectError {}

/// 注册失败原因（spawn 点应忽略/记诊断，不阻断进程启动）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    /// PID 0 非法。
    InvalidPid,
    /// 光驱字符非法（Windows 只接受 A-Z；Linux 还接受 `0-9` / `a-z` 槽位）。
    InvalidDrive(char),
    /// 身份键的 PID 与参数 PID 不一致（调用方写错）。
    KeyPidMismatch {
        /// 注册调用传入的 PID。
        pid: u32,
        /// 身份键里的 PID。
        key_pid: u32,
    },
    /// 进程已退出/不存在（spawn 后立即崩溃也会走到这里）。
    NotRunning,
    /// 当前平台不支持身份复核（非 Windows 目标；保守拒绝注册）。
    UnsupportedPlatform,
    /// OS 探测失败，无法复核身份。
    Unverified(InspectError),
    /// 身份不匹配：PID 已被复用，或该 PID 不是调用方声称的那个进程（**拒绝注册**）。
    IdentityMismatch {
        /// 调用方提供的期望身份。
        expected: OwnedChildKey,
        /// OS 当前观测到的身份。
        actual: ProcessIdentity,
    },
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPid => write!(f, "PID 0 非法"),
            Self::InvalidDrive(drive) => {
                #[cfg(windows)]
                let accepted = "只接受 A-Z";
                #[cfg(not(windows))]
                let accepted = "只接受 A-Z 或 Linux 槽位 0-9 / a-z";
                write!(f, "非法光驱字符 {drive:?}（{accepted}）")
            }
            Self::KeyPidMismatch { pid, key_pid } => {
                write!(f, "身份键 PID {key_pid} 与注册 PID {pid} 不一致")
            }
            Self::NotRunning => write!(f, "进程已退出/不存在，无法注册"),
            Self::UnsupportedPlatform => write!(f, "当前平台不支持进程身份复核，拒绝注册"),
            Self::Unverified(error) => write!(f, "无法复核进程身份：{error}"),
            Self::IdentityMismatch { expected, actual } => write!(
                f,
                "进程身份不匹配（PID 复用/非本应用进程）：期望 pid={} created={:?} exe={}，\
                 实际 created={:?} exe={}；拒绝注册",
                expected.pid,
                expected.created_at,
                expected.exe.display(),
                actual.created_at,
                actual.exe.display()
            ),
        }
    }
}

impl std::error::Error for RegisterError {}

/// 终止结果（`TerminateProcess` 已发出后的有界确认）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateOutcome {
    /// 已终止并确认退出。
    Killed,
    /// 进程在终止前已退出（幂等）。
    AlreadyExited,
    /// 终止请求已发出，但 [`TERMINATE_WAIT_BUDGET`] 内未确认退出（可能卡内核 IRP）。
    /// 登记**保留**，下一轮 preflight 可再清理。
    Unconfirmed,
}

/// 平台后端终止失败（[`ProcessBackend::terminate`] 内部错误）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminateFailure {
    /// 进程已不存在（幂等成功）。
    Gone,
    /// 身份不匹配：打开的 PID 已不是注册的那个进程（PID 复用）→ 绝不终止。
    IdentityMismatch {
        /// 注册时记录的身份。
        expected: OwnedChildKey,
        /// 打开句柄后观测到的身份。
        actual: ProcessIdentity,
    },
    /// 无法复核身份/无法终止（权限等）→ 保守不杀。
    Unverified(InspectError),
    /// 当前平台没有进程后端（桩实现）→ 保守不杀，登记保留。
    Unsupported,
}

/// [`ChildRegistry::terminate_owned`] 失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminateError {
    /// PID 不在注册表中（非本应用子进程 / 已注销）→ 绝不终止。
    NotOwned,
    /// 调用方期望的 exe 与注册记录不一致（额外防线）→ 拒绝终止。
    ExpectedExeMismatch {
        /// 调用方期望的 exe。
        expected: PathBuf,
        /// 注册记录中的 exe。
        registered: PathBuf,
    },
    /// 身份复核失败（PID 已复用 / 不是当初那个进程）→ 拒绝终止；登记已按陈旧安全移除。
    IdentityMismatch {
        /// 被复核的 PID。
        pid: u32,
    },
    /// 无法复核/无法终止（权限等）→ 保守不杀；登记保留。
    Unverified {
        /// 被复核的 PID。
        pid: u32,
        /// OS 层错误。
        error: InspectError,
    },
    /// 当前平台没有可用的进程后端（非 Windows 桩实现）→ 保守不杀；登记保留。
    ///
    /// 与 [`Self::Unverified`] 分开，便于日志/诊断明确区分「平台未实现」与
    /// 「平台已实现但本次查询被拒绝」。
    UnsupportedPlatform {
        /// 被复核的 PID。
        pid: u32,
    },
}

impl fmt::Display for TerminateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOwned => write!(f, "PID 不在本应用子进程注册表中，拒绝终止"),
            Self::ExpectedExeMismatch {
                expected,
                registered,
            } => write!(
                f,
                "期望 exe {} 与注册记录 {} 不一致，拒绝终止",
                expected.display(),
                registered.display()
            ),
            Self::IdentityMismatch { pid } => write!(
                f,
                "PID {pid} 身份复核失败（PID 复用/非本应用进程），拒绝终止"
            ),
            Self::Unverified { pid, error } => {
                write!(f, "PID {pid} 无法复核身份/终止（保守不杀）：{error}")
            }
            Self::UnsupportedPlatform { pid } => write!(
                f,
                "PID {pid}：当前平台没有进程后端（Stub），无法复核/终止（保守不杀）"
            ),
        }
    }
}

impl std::error::Error for TerminateError {}

/// [`ChildRegistry::cleanup_stale_for_drive`] 结果。
///
/// 安全约定：调用方只有在 [`Self::verified_clear`] 为 `true` 时才能放行该光驱；
/// `unconfirmed > 0`（kill 未确认 / 无法复核）必须按「可能仍有残留」处理。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// 与目标光驱匹配、实际检查的登记数。
    pub checked: usize,
    /// 已终止并确认退出的进程数。
    pub killed: usize,
    /// 检查时已退出/不存在的登记数（已安全移除）。
    pub already_exited: usize,
    /// 已发出终止但未确认退出、或无法复核的进程数（**阻止放行**）。
    pub unconfirmed: usize,
    /// drive 不匹配（其它光驱 / 无盘）的登记数——从未触碰。
    pub skipped_foreign: usize,
    /// R125：drive 匹配但**操作类型不在本次清理白名单**的登记数——从未触碰
    /// （例如抓取 preflight 只清 makemkvcon 类残留，不动同盘正在播放的 mpv）。
    pub skipped_kind: usize,
    /// PID 已被复用的陈旧登记数：只移除登记，**绝不**终止新进程。
    pub identity_mismatches: usize,
    /// 未确认/无法复核的诊断文本（逐条，便于日志）。
    pub errors: Vec<String>,
}

impl CleanupReport {
    /// 是否可以确认「目标光驱上没有本应用残留子进程」。
    ///
    /// `identity_mismatches` 不影响放行：那些 PID 已属于其它进程，本应用对其无所有权，
    /// 登记只是陈旧数据（已安全移除）。`unconfirmed > 0` 时必须视为未清理干净。
    pub fn verified_clear(&self) -> bool {
        self.unconfirmed == 0
    }
}

impl fmt::Display for CleanupReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "checked={} killed={} alreadyExited={} unconfirmed={} skippedForeign={} \
             skippedKind={} identityMismatches={}",
            self.checked,
            self.killed,
            self.already_exited,
            self.unconfirmed,
            self.skipped_foreign,
            self.skipped_kind,
            self.identity_mismatches
        )
    }
}

// ---------------------------------------------------------------------------
// drive 规范化
// ---------------------------------------------------------------------------

/// 规范化光驱字符/槽位（`'f'` → `'F'`；非 A-Z 返回 `None`）。
///
/// Linux 还接受 `'0'..='9'` / `'a'..='z'` 的 `srN` 槽位字符（大小写敏感，`'a'` = sr10），
/// 与 [`crate::drive_lease::normalize_drive`] 语义一致。
pub fn normalize_drive(drive: Option<char>) -> Option<char> {
    drive.and_then(|drive| {
        #[cfg(windows)]
        {
            let upper = drive.to_ascii_uppercase();
            upper.is_ascii_uppercase().then_some(upper)
        }
        #[cfg(not(windows))]
        {
            match drive {
                'A'..='Z' | '0'..='9' | 'a'..='z' => Some(drive),
                _ => None,
            }
        }
    })
}

/// Linux：把 `/dev/srN` / `srN` / 裸槽位字符解析为 Linux 槽位字符。
#[cfg(not(windows))]
fn linux_slot_from_drive_value(value: &str) -> Option<char> {
    let trimmed = value.trim().strip_suffix('/').unwrap_or(value.trim());
    if let Some(index) = blushift_core::linux_sys::sr_index_from_name(trimmed) {
        return blushift_core::linux_sys::slot_char_for_sr(index);
    }
    let mut chars = trimmed.chars();
    match (chars.next(), chars.next()) {
        (Some(slot), None) => blushift_core::linux_sys::sr_index_from_slot(slot).map(|_| slot),
        _ => None,
    }
}

/// 解析盘符/槽位文本（`"F"` / `"f:"` / Linux `"0"` / `"a"` / `"sr10"` / `"/dev/sr10"` / 前后
/// 空白）；目录/文件路径（`"F:\\"`、`"F:\\dir"`）或非法文本返回 `None`。
///
/// 只接受「盘符/槽位本身」：调用方必须自己确认这是光驱（例如来自租约/设备参数解析），
/// 本函数不做设备类型查询（不访问光驱）。
pub fn parse_drive_letter(value: &str) -> Option<char> {
    #[cfg(not(windows))]
    if let Some(slot) = linux_slot_from_drive_value(value) {
        return Some(slot);
    }
    let trimmed = value.trim();
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    let upper = first.to_ascii_uppercase();
    if !upper.is_ascii_uppercase() {
        return None;
    }
    match chars.next() {
        None => Some(upper),
        Some(':') if chars.next().is_none() => Some(upper),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 跨平台进程后端抽象（R127）
// ---------------------------------------------------------------------------

/// 平台后端对单个进程的观测结果。
///
/// **纯数据 DTO**：不携带任何 OS 句柄/平台类型（Windows `HANDLE`/`FILETIME`、Linux fd
/// 都只存在于后端私有实现里），可以自由跨模块/跨线程传递，也不进入前端 DTO。
///
/// 状态语义（调用方一律按保守方向处理：`Unsupported`/`Unknown` = 无法判定）：
/// - [`Self::Alive`]：进程存活且身份可读（按身份键观测时同时要求身份匹配）；
/// - [`Self::Exited`]：已退出/不存在（幂等成功状态）；
/// - [`Self::IdentityMismatch`]：进程存活但身份与注册记录不符（PID 已被复用）；
/// - [`Self::Unsupported`]：当前平台没有进程后端（桩实现）；
/// - [`Self::Unknown`]：OS 查询失败（权限/竞态），无法判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessState {
    /// 进程存活；`ProcessIdentity` 为 OS 观测到的身份。
    ///
    /// 按身份键 [`ProcessBackend::inspect`] 观测时，只有「创建时间 + 映像路径」都与
    /// 键匹配才会返回本变体（不匹配见 [`Self::IdentityMismatch`]）。
    Alive(ProcessIdentity),
    /// 进程已退出/不存在（幂等安全状态）。
    Exited,
    /// PID 已被复用：进程存活，但 OS 观测身份与注册记录不一致。
    ///
    /// 只允许移除陈旧登记，**绝不**终止（该 PID 现在属于其它进程）。
    IdentityMismatch(ProcessIdentity),
    /// 当前平台没有可用的进程后端（非 Windows 的桩实现）。
    ///
    /// 语义是「无法判定」：调用方必须保守处理（拒绝注册、不终止、清理计为未确认）。
    Unsupported,
    /// OS 查询失败（权限/参数/竞态），无法判定；同样按保守处理。
    Unknown(InspectError),
}

impl ProcessState {
    /// 是否已确认退出/不存在（幂等成功状态）。
    pub fn is_exited(&self) -> bool {
        matches!(self, Self::Exited)
    }

    /// 是否无法判定（桩后端或 OS 查询失败）；调用方必须保守处理。
    pub fn is_indeterminate(&self) -> bool {
        matches!(self, Self::Unsupported | Self::Unknown(_))
    }
}

/// 进程探测/终止的**平台后端**（R127 跨平台桩）。
///
/// 生产实现：
/// - Windows：`WindowsProcessBackend`（raw `kernel32` FFI：`OpenProcess` /
///   `GetProcessTimes` / `QueryFullProcessImageNameW` / `GetExitCodeProcess` /
///   `TerminateProcess`）；
/// - 非 Windows：`StubProcessBackend`（本模块对非 Windows 目标的保守桩，全部返回
///   [`ProcessState::Unsupported`]）。
///
/// 单测：tests 内的 fake 后端用虚拟 PID/时间戳/路径驱动，**不访问真实进程**。
///
/// 实现约定：
/// - [`Self::inspect`] 必须**基于同一份 OS 观测**同时给出存活与身份（避免
///   「先查存活、再查身份」的竞态），并自行完成身份键比对；
/// - [`Self::terminate`] **必须**在打开进程句柄/获取 pidfd 后再次复核身份（PID +
///   创建时间 + 映像路径），不匹配返回 [`TerminateFailure::IdentityMismatch`] 且**不得**
///   终止；终止等待必须**有界**（不使用无界 wait）；
/// - 后端只暴露平台无关 DTO（[`ProcessState`] / [`ProcessIdentity`] /
///   [`InspectError`]），不得把平台句柄/类型泄漏到注册表、租约或前端 DTO。
///
/// 与 R126 草图的差异：R126 曾把接口写作 `inspect(OwnedChildKey) -> ProcessState` /
/// `terminate(OwnedChildKey) -> Result<(), String>`。本实现保留 `inspect` 的草图形态，
/// 但 `terminate` 返回结构化的 `Result<TerminateOutcome, TerminateFailure>`：安全语义必须
/// 区分「已确认退出（Killed/AlreadyExited）」与「kill 已发出但预算内未确认退出
/// （Unconfirmed，登记保留、preflight 不得放行）」，`String` 会丢失该区分并引入行为变化。
pub trait ProcessBackend: Send + Sync + 'static {
    /// 从 OS 读取 PID 的当前状态（注册前捕获身份用；调用方此时还没有身份键）。
    ///
    /// 实现不应返回 [`ProcessState::IdentityMismatch`]（没有可比对的期望身份）；
    /// 若返回，注册表按「无法判定」保守处理。
    fn capture(&self, pid: u32) -> ProcessState;

    /// 按注册时记录的身份键观测进程。
    ///
    /// 返回 [`ProcessState::Alive`] 仅当进程存活且身份（创建时间 + 映像路径）匹配；
    /// 存活但不匹配 → [`ProcessState::IdentityMismatch`]；已退出 → [`ProcessState::Exited`]。
    fn inspect(&self, key: &OwnedChildKey) -> ProcessState;

    /// 复核 `key` 身份后终止进程，并有界等待退出（`wait` 为等待预算）。
    ///
    /// 返回 `Ok(Killed / AlreadyExited / Unconfirmed)`；`Unconfirmed` 表示终止请求已发出
    /// 但预算内未确认退出（可能卡内核 IRP），登记**必须保留**，下一轮 preflight 再清理。
    fn terminate(
        &self,
        key: &OwnedChildKey,
        wait: Duration,
    ) -> Result<TerminateOutcome, TerminateFailure>;
}

// ---------------------------------------------------------------------------
// Linux /proc 进程后端
// ---------------------------------------------------------------------------

/// Linux 生产后端：直接读 `/proc/<pid>/stat` 与 `/proc/<pid>/exe`，用 **starttime（启动
/// tick）** 作为 PID 复用的稳定身份（与 Windows `FILETIME` 的 100ns 语义等价：只要求
/// 「同一转换函数 → 精确相等」，不依赖墙钟）。
///
/// - `capture`/`inspect`：僵尸态（`Z`/`X`）视为已退出；`/proc/<pid>/exe` 的
///   `" (deleted)"` 后缀会被剥离（升级/重装后的可执行文件仍按原路径比较）；
/// - `terminate`：先复核身份 → `SIGTERM` → 在预算内轮询 `/proc` → 仍存活则再次复核后
///   `SIGKILL` → 再用 `kill(pid, 0)` + `/proc/<pid>/stat` 确认；任何一步无法判定都保守
///   返回「未确认」，绝不谎报已清理；
/// - 权限失败（`EPERM`/`EACCES`）→ [`ProcessState::Unknown`]（保守不杀）。
///
/// 只使用 `std` + 两个 libc 符号（`kill`/`geteuid` 等），不新增 crate。
#[cfg(target_os = "linux")]
mod linux_proc {
    use std::io;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use blushift_core::linux_sys;

    use super::{
        InspectError, OwnedChildKey, ProcessBackend, ProcessIdentity, ProcessState,
        TerminateFailure, TerminateOutcome,
    };

    unsafe extern "C" {
        /// 向进程（或进程组）发送信号（`signal.h`）。
        fn kill(pid: i32, signal: i32) -> i32;
    }

    /// `SIGTERM`：优先优雅终止。
    const SIGTERM: i32 = 15;
    /// `SIGKILL`：预算内未退出时的强制兜底。
    const SIGKILL: i32 = 9;
    /// `ESRCH`：进程不存在（幂等成功）。
    const ESRCH: i32 = 3;
    /// 轮询间隔（足够短以保证 500ms 预算内确认普通进程退出）。
    const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
    /// `SIGKILL` 后的确认预算上限（即使调用方给 0/极短预算，也给内核一个调度窗口）。
    const KILL_CONFIRM_BUDGET: Duration = Duration::from_millis(250);

    /// 一次成功观测到的进程信息。
    struct LinuxProcess {
        identity: ProcessIdentity,
    }

    /// `/proc` 查询错误：已退出（幂等）或无法判定（保守）。
    enum QueryError {
        Gone,
        Unknown(InspectError),
    }

    fn inspect_error(operation: &'static str, error: &io::Error) -> InspectError {
        InspectError::new(
            operation,
            error.raw_os_error().map(|code| code as u32),
            error.to_string(),
        )
    }

    /// 读取 `/proc/<pid>/stat` 的原始文本；不存在 → `Gone`。
    fn read_stat_text(pid: u32) -> Result<String, QueryError> {
        let path = PathBuf::from(format!("/proc/{pid}/stat"));
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(QueryError::Gone),
            Err(error) => Err(QueryError::Unknown(inspect_error(
                "读取 /proc/<pid>/stat",
                &error,
            ))),
        }
    }

    /// 剥离 `/proc/<pid>/exe` 的 `" (deleted)"` 后缀（按字节处理，保留非 UTF-8 路径）。
    fn strip_deleted(path: PathBuf) -> PathBuf {
        const DELETED: &[u8] = b" (deleted)";
        let bytes = path.as_os_str().as_bytes();
        match bytes.strip_suffix(DELETED) {
            Some(stripped) => PathBuf::from(std::ffi::OsString::from_vec(stripped.to_vec())),
            None => path,
        }
    }

    /// 读取 `/proc/<pid>/exe`；不存在 → `Gone`。
    fn read_exe(pid: u32) -> Result<PathBuf, QueryError> {
        let path = PathBuf::from(format!("/proc/{pid}/exe"));
        match std::fs::read_link(&path) {
            Ok(target) => Ok(strip_deleted(target)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(QueryError::Gone),
            Err(error) => Err(QueryError::Unknown(inspect_error(
                "读取 /proc/<pid>/exe",
                &error,
            ))),
        }
    }

    /// 把内核启动 tick 映射为稳定的 `SystemTime` 身份值。
    ///
    /// 该值不是墙钟时间，只用于「同一进程的两次观测精确相等」；PID 复用后启动 tick 必然
    /// 不同，因此 [`OwnedChildKey::matches_identity`] 能可靠拒绝新进程。
    fn start_time_from_ticks(starttime_ticks: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_nanos(starttime_ticks)
    }

    /// `query_process(pid)`：同一份 `/proc` 快照内完成存活/身份/僵尸判定。
    fn query_process(pid: u32) -> Result<LinuxProcess, QueryError> {
        let text = read_stat_text(pid)?;
        let stat = linux_sys::parse_proc_pid_stat(&text).ok_or_else(|| {
            QueryError::Unknown(InspectError::new(
                "解析 /proc/<pid>/stat",
                None,
                format!("/proc/{pid}/stat 格式无法解析"),
            ))
        })?;
        if stat.pid != pid {
            return Err(QueryError::Unknown(InspectError::new(
                "校验 /proc/<pid>/stat",
                None,
                format!(
                    "/proc/{pid}/stat 报告 pid={}（PID 复用竞态/内核格式异常）",
                    stat.pid
                ),
            )));
        }
        // 僵尸/已死亡：不再视为存活（僵尸仍能被 kill(pid, 0) 命中，不能据此判活）。
        if matches!(stat.state, 'Z' | 'X' | 'x') {
            return Err(QueryError::Gone);
        }
        let exe = read_exe(pid)?;

        // 竞态收口：读 exe 期间进程可能退出并让 PID 被复用；重新读一次 stat 确认启动 tick
        // 未变。变化 → 保守按「无法判定」处理，绝不把新进程当成 own child。
        let confirm = read_stat_text(pid)?;
        let confirm = linux_sys::parse_proc_pid_stat(&confirm).ok_or_else(|| {
            QueryError::Unknown(InspectError::new(
                "复核 /proc/<pid>/stat",
                None,
                format!("/proc/{pid}/stat 复核时格式无法解析"),
            ))
        })?;
        if confirm.pid != pid || confirm.starttime_ticks != stat.starttime_ticks {
            return Err(QueryError::Unknown(InspectError::new(
                "复核 /proc/<pid>/stat",
                None,
                format!("/proc/{pid}/stat 在读取 exe 期间发生变化（可能已退出/PID 复用）"),
            )));
        }
        if matches!(confirm.state, 'Z' | 'X' | 'x') {
            return Err(QueryError::Gone);
        }

        Ok(LinuxProcess {
            identity: ProcessIdentity {
                created_at: start_time_from_ticks(stat.starttime_ticks),
                exe,
            },
        })
    }

    /// 发送信号并区分「已退出（ESRCH）」与「无法判定」。
    fn send_signal(pid: u32, signal: i32) -> Result<(), QueryError> {
        // SAFETY: kill 只接收 pid/signal 整数，不访问 Rust 内存。
        let rc = unsafe { kill(pid as i32, signal) };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ESRCH) {
            return Err(QueryError::Gone);
        }
        Err(QueryError::Unknown(inspect_error("kill", &error)))
    }

    /// `kill(pid, 0)` 探活：`true` = 进程表项仍存在（可能是僵尸；需结合 `/proc/stat`）。
    fn process_table_entry_exists(pid: u32) -> bool {
        // SAFETY: kill(pid, 0) 只做存在性/权限检查，不发送信号。
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() != Some(ESRCH)
    }

    /// 以 `key` 观测：存活且身份匹配 → `Alive`；存活但不匹配 → `IdentityMismatch`。
    fn inspect_key(key: &OwnedChildKey) -> ProcessState {
        match query_process(key.pid) {
            Ok(process) if key.matches_identity(&process.identity) => {
                ProcessState::Alive(process.identity)
            }
            Ok(process) => ProcessState::IdentityMismatch(process.identity),
            Err(QueryError::Gone) => ProcessState::Exited,
            Err(QueryError::Unknown(error)) => ProcessState::Unknown(error),
        }
    }

    /// Linux 生产后端（零新增 crate）。
    pub struct LinuxProcBackend;

    impl ProcessBackend for LinuxProcBackend {
        fn capture(&self, pid: u32) -> ProcessState {
            match query_process(pid) {
                Ok(process) => ProcessState::Alive(process.identity),
                Err(QueryError::Gone) => ProcessState::Exited,
                Err(QueryError::Unknown(error)) => ProcessState::Unknown(error),
            }
        }

        fn inspect(&self, key: &OwnedChildKey) -> ProcessState {
            inspect_key(key)
        }

        fn terminate(
            &self,
            key: &OwnedChildKey,
            wait: Duration,
        ) -> Result<TerminateOutcome, TerminateFailure> {
            // 1) 复核身份：绝不按 PID 盲杀（PID 复用/非本应用进程 → 拒绝）。
            match inspect_key(key) {
                ProcessState::Alive(_) => {}
                ProcessState::Exited => return Ok(TerminateOutcome::AlreadyExited),
                ProcessState::IdentityMismatch(actual) => {
                    return Err(TerminateFailure::IdentityMismatch {
                        expected: key.clone(),
                        actual,
                    });
                }
                ProcessState::Unknown(error) => {
                    return Err(TerminateFailure::Unverified(error));
                }
                ProcessState::Unsupported => {
                    return Err(TerminateFailure::Unverified(unsupported_backend_error()));
                }
            }

            // 2) SIGTERM + 有界轮询（普通 mpv/makemkvcon 会立即退出）。
            match send_signal(key.pid, SIGTERM) {
                Ok(()) => {}
                Err(QueryError::Gone) => return Ok(TerminateOutcome::AlreadyExited),
                Err(QueryError::Unknown(error)) => {
                    return Err(TerminateFailure::Unverified(error));
                }
            }
            let deadline = Instant::now()
                .checked_add(wait)
                .unwrap_or_else(Instant::now);
            loop {
                match inspect_key(key) {
                    ProcessState::Exited | ProcessState::IdentityMismatch(_) => {
                        return Ok(TerminateOutcome::Killed);
                    }
                    ProcessState::Alive(_) => {}
                    ProcessState::Unknown(_) | ProcessState::Unsupported => {}
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(EXIT_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
            }

            // 3) 升级 SIGKILL 前再次复核身份（避免在等待期间 PID 被复用后误杀新进程）。
            match inspect_key(key) {
                ProcessState::Exited | ProcessState::IdentityMismatch(_) => {
                    return Ok(TerminateOutcome::Killed);
                }
                ProcessState::Alive(_) => {}
                ProcessState::Unknown(error) => {
                    return Err(TerminateFailure::Unverified(error));
                }
                ProcessState::Unsupported => {
                    return Err(TerminateFailure::Unverified(unsupported_backend_error()));
                }
            }
            match send_signal(key.pid, SIGKILL) {
                Ok(()) => {}
                Err(QueryError::Gone) => return Ok(TerminateOutcome::Killed),
                Err(QueryError::Unknown(error)) => {
                    return Err(TerminateFailure::Unverified(error));
                }
            }

            // 4) 有界确认：`/proc/<pid>/stat`（僵尸=退出）优先，`kill(pid, 0)` 收口。
            let confirm_deadline = Instant::now()
                .checked_add(KILL_CONFIRM_BUDGET)
                .unwrap_or_else(Instant::now);
            loop {
                match inspect_key(key) {
                    ProcessState::Exited | ProcessState::IdentityMismatch(_) => {
                        return Ok(TerminateOutcome::Killed);
                    }
                    ProcessState::Alive(_) => {
                        if !process_table_entry_exists(key.pid) {
                            return Ok(TerminateOutcome::Killed);
                        }
                    }
                    ProcessState::Unknown(_) | ProcessState::Unsupported => {}
                }
                if Instant::now() >= confirm_deadline {
                    return Ok(TerminateOutcome::Unconfirmed);
                }
                std::thread::sleep(EXIT_POLL_INTERVAL);
            }
        }
    }

    /// 防御：Linux 后端不应该返回 `Unsupported`；收到时按保守的「无法判定」处理。
    fn unsupported_backend_error() -> InspectError {
        InspectError::new(
            "linux_proc",
            None,
            "Linux /proc 后端返回了 Unsupported（后端契约异常）",
        )
    }
}

#[cfg(target_os = "linux")]
pub use linux_proc::LinuxProcBackend;

/// 非 Windows 平台的保守桩后端：明确返回 [`ProcessState::Unsupported`]。
///
/// 目的：让注册表/租约/并行调度等**核心逻辑保持平台无关**，未来移植 Linux 时只需新增
/// 一个 `ProcessBackend` 实现（见模块文档「跨平台后端」），
/// 不需要在核心逻辑里散落 `#[cfg(windows)]`。
///
/// 安全语义：桩后端不探测、不终止任何进程；所有操作按「无法判定」处理（拒绝注册、
/// 保留登记、清理计入 `unconfirmed`），绝不谎报成功。
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, Default)]
pub struct StubProcessBackend;

#[cfg(not(windows))]
impl StubProcessBackend {
    /// 构造桩后端（可注入 [`ChildRegistry::with_backend`] 做平台无关测试）。
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(not(windows))]
impl ProcessBackend for StubProcessBackend {
    fn capture(&self, _pid: u32) -> ProcessState {
        ProcessState::Unsupported
    }

    fn inspect(&self, _key: &OwnedChildKey) -> ProcessState {
        ProcessState::Unsupported
    }

    fn terminate(
        &self,
        _key: &OwnedChildKey,
        _wait: Duration,
    ) -> Result<TerminateOutcome, TerminateFailure> {
        Err(TerminateFailure::Unsupported)
    }
}

/// 选择当前平台的生产后端（**本模块唯一**按平台分派的构造函数）。
///
/// Windows → raw `kernel32` FFI；Linux → [`LinuxProcBackend`]（`/proc`）；其它平台 →
/// [`StubProcessBackend`]。注册表本身不包含任何 `cfg`，因此租约/并行调度等调用方无需感知平台。
#[cfg(windows)]
fn platform_backend() -> Arc<dyn ProcessBackend> {
    Arc::new(WindowsProcessBackend)
}

/// 选择当前平台的生产后端（Linux：真实 `/proc` 后端）。
#[cfg(target_os = "linux")]
fn platform_backend() -> Arc<dyn ProcessBackend> {
    Arc::new(LinuxProcBackend)
}

/// 选择当前平台的生产后端（其它非 Windows 平台：保守桩）。
#[cfg(all(not(windows), not(target_os = "linux")))]
fn platform_backend() -> Arc<dyn ProcessBackend> {
    Arc::new(StubProcessBackend)
}

// ---------------------------------------------------------------------------
// Windows kernel32 raw FFI 实现
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::{
        InspectError, OwnedChildKey, ProcessBackend, ProcessIdentity, ProcessState,
        TerminateFailure, TerminateOutcome,
    };
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    // ---- 常量（Windows SDK winnt.h / processthreadsapi.h）----
    /// `PROCESS_TERMINATE`。
    const PROCESS_TERMINATE: u32 = 0x0000_0001;
    /// `PROCESS_QUERY_LIMITED_INFORMATION`（Vista+，跨完整性级别只读查询）。
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x0000_1000;
    /// `SYNCHRONIZE`（`WaitForSingleObject` 所需）。
    const SYNCHRONIZE: u32 = 0x0010_0000;
    /// `WAIT_OBJECT_0`。
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    /// `WAIT_TIMEOUT`。
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    /// `STILL_ACTIVE`。
    const STILL_ACTIVE: u32 = 259;
    /// `ERROR_INVALID_PARAMETER`（PID 不存在）。
    const ERROR_INVALID_PARAMETER: u32 = 87;
    /// `PROCESS_NAME_WIN32`（`QueryFullProcessImageNameW` 的 flags）。
    const PROCESS_NAME_WIN32: u32 = 0;
    /// 映像路径缓冲上限（NT 路径上限 32767 字符 + NUL）。
    const IMAGE_PATH_CAPACITY: usize = 32768;

    /// `FILETIME`（100ns 自 1601-01-01 UTC）。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        /// 组合为 64 位 tick 数。
        fn ticks(self) -> u64 {
            (u64::from(self.high) << 32) | u64::from(self.low)
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn GetProcessTimes(
            process: *mut c_void,
            creation_time: *mut FileTime,
            exit_time: *mut FileTime,
            kernel_time: *mut FileTime,
            user_time: *mut FileTime,
        ) -> i32;
        fn QueryFullProcessImageNameW(
            process: *mut c_void,
            flags: u32,
            exe_name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn TerminateProcess(process: *mut c_void, exit_code: u32) -> i32;
        fn GetLastError() -> u32;
    }

    /// 进程句柄 RAII 包装（只关闭一次）。
    struct Handle(*mut c_void);

    impl Handle {
        /// 原始句柄（非空）。
        fn raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 句柄来自成功的 OpenProcess，归本包装独占；close 只调用一次。
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// `OpenProcess` 失败分类：`Gone`（确定不存在，幂等）/ `Unverified`（无法判定）。
    enum OpenFailure {
        Gone,
        Unverified(InspectError),
    }

    /// 打开进程句柄；PID 不存在 → `Gone`，其它失败 → `Unverified`（保守）。
    fn open_process(pid: u32, access: u32) -> Result<Handle, OpenFailure> {
        // SAFETY: OpenProcess 只按 PID 打开句柄，不访问 Rust 内存；不继承句柄。
        let raw = unsafe { OpenProcess(access, 0, pid) };
        if raw.is_null() {
            // SAFETY: 紧跟在失败的 OpenProcess 之后读取本次调用错误码。
            let code = unsafe { GetLastError() };
            if code == ERROR_INVALID_PARAMETER {
                return Err(OpenFailure::Gone);
            }
            return Err(OpenFailure::Unverified(InspectError::new(
                "OpenProcess",
                Some(code),
                std::io::Error::from_raw_os_error(code as i32).to_string(),
            )));
        }
        Ok(Handle(raw))
    }

    /// 由已打开的进程句柄读取身份；`Ok(None)` = 进程已退出。
    fn identity_from_handle(handle: &Handle) -> Result<Option<ProcessIdentity>, InspectError> {
        // 先确认存活：WaitForSingleObject(0) 比 GetExitCodeProcess 可靠——进程以
        // STILL_ACTIVE(259) 为退出码退出时，后者会误判为存活。
        // SAFETY: handle 是合法进程句柄（含 SYNCHRONIZE）；零超时只查询状态。
        match unsafe { WaitForSingleObject(handle.raw(), 0) } {
            WAIT_TIMEOUT => {}
            WAIT_OBJECT_0 => return Ok(None),
            _ => {
                // SAFETY: 紧跟在失败的 WaitForSingleObject 之后。
                let code = unsafe { GetLastError() };
                return Err(InspectError::new(
                    "WaitForSingleObject",
                    Some(code),
                    std::io::Error::from_raw_os_error(code as i32).to_string(),
                ));
            }
        }

        // 创建时间（防 PID 复用的核心）。
        let mut creation = FileTime::default();
        let mut exit_time = FileTime::default();
        let mut kernel_time = FileTime::default();
        let mut user_time = FileTime::default();
        // SAFETY: handle 是合法查询句柄；四个 FILETIME 都是栈上可写缓冲，调用不保留指针。
        let times_ok = unsafe {
            GetProcessTimes(
                handle.raw(),
                &mut creation,
                &mut exit_time,
                &mut kernel_time,
                &mut user_time,
            )
        };
        if times_ok == 0 {
            // SAFETY: 紧跟在失败的 GetProcessTimes 之后。
            let code = unsafe { GetLastError() };
            return Err(InspectError::new(
                "GetProcessTimes",
                Some(code),
                std::io::Error::from_raw_os_error(code as i32).to_string(),
            ));
        }

        // 映像路径（第二道防线：同名 exe 也必须是同一绝对路径）。
        let mut buffer = vec![0u16; IMAGE_PATH_CAPACITY];
        let mut size = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        // SAFETY: handle 是合法查询句柄；buffer 容量为 size 个 u16，调用期间有效；
        // QueryFullProcessImageNameW 成功时把 size 写回实际字符数（不含 NUL）。
        let image_ok = unsafe {
            QueryFullProcessImageNameW(
                handle.raw(),
                PROCESS_NAME_WIN32,
                buffer.as_mut_ptr(),
                &mut size,
            )
        };
        if image_ok == 0 {
            // SAFETY: 紧跟在失败的 QueryFullProcessImageNameW 之后。
            let code = unsafe { GetLastError() };
            return Err(InspectError::new(
                "QueryFullProcessImageNameW",
                Some(code),
                std::io::Error::from_raw_os_error(code as i32).to_string(),
            ));
        }
        let chars = usize::try_from(size).unwrap_or(0).min(buffer.len());
        let exe = PathBuf::from(String::from_utf16_lossy(&buffer[..chars]));

        // 竞态收口：读取创建时间/路径期间进程可能已退出，再用同步句柄确认一次；
        // 同时用 `GetExitCodeProcess` 交叉校验（非 STILL_ACTIVE → 已退出）。
        // SAFETY: handle 合法且带 SYNCHRONIZE；零超时只查询状态。
        if unsafe { WaitForSingleObject(handle.raw(), 0) } == WAIT_OBJECT_0 {
            return Ok(None);
        }
        let mut exit_code = 0u32;
        // SAFETY: handle 是合法查询句柄；exit_code 为栈上可写缓冲。
        let exit_ok = unsafe { GetExitCodeProcess(handle.raw(), &mut exit_code) };
        if exit_ok == 0 {
            // SAFETY: 紧跟在失败的 GetExitCodeProcess 之后。
            let code = unsafe { GetLastError() };
            return Err(InspectError::new(
                "GetExitCodeProcess",
                Some(code),
                std::io::Error::from_raw_os_error(code as i32).to_string(),
            ));
        }
        if exit_code != STILL_ACTIVE {
            return Ok(None);
        }

        Ok(Some(ProcessIdentity {
            created_at: filetime_to_system_time(creation.ticks()),
            exe,
        }))
    }

    /// FILETIME（1601-01-01 起的 100ns）→ `SystemTime`。
    ///
    /// 与 [`OwnedChildKey::created_at`] 使用同一转换，保证「同一 FILETIME → 相同
    /// `SystemTime`」，可精确比较。1970 年之前的时间在 Windows 子进程上不可能出现，
    /// 这里仍做安全回退（返回 `UNIX_EPOCH`）而不 panic。
    fn filetime_to_system_time(filetime: u64) -> SystemTime {
        /// 每秒的 FILETIME tick 数。
        const TICKS_PER_SECOND: u64 = 10_000_000;
        /// 1601-01-01 → 1970-01-01 的秒数。
        const EPOCH_DIFFERENCE_SECONDS: u64 = 11_644_473_600;
        let seconds = filetime / TICKS_PER_SECOND;
        let nanos = (filetime % TICKS_PER_SECOND) * 100;
        match seconds.checked_sub(EPOCH_DIFFERENCE_SECONDS) {
            Some(unix_seconds) => {
                UNIX_EPOCH + Duration::new(unix_seconds, u32::try_from(nanos).unwrap_or(0))
            }
            None => UNIX_EPOCH
                .checked_sub(Duration::from_secs(EPOCH_DIFFERENCE_SECONDS - seconds))
                .unwrap_or(UNIX_EPOCH),
        }
    }

    /// 有界等待超时（ms；至少 1ms，避免 0 被解释为立即轮询以外的语义）。
    fn wait_timeout_ms(wait: Duration) -> u32 {
        let millis = wait.as_millis();
        u32::try_from(millis).unwrap_or(u32::MAX).max(1)
    }

    /// Windows 生产后端（raw `kernel32`，不新增依赖）。
    ///
    /// 现 Windows 专属逻辑全部收敛在这里：`OpenProcess` / `GetProcessTimes` /
    /// `QueryFullProcessImageNameW` / `GetExitCodeProcess` / `TerminateProcess`。
    /// 对外只暴露 [`ProcessBackend`] 的平台无关 DTO。
    pub struct WindowsProcessBackend;

    impl ProcessBackend for WindowsProcessBackend {
        fn capture(&self, pid: u32) -> ProcessState {
            let handle = match open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE) {
                Ok(handle) => handle,
                Err(OpenFailure::Gone) => return ProcessState::Exited,
                Err(OpenFailure::Unverified(error)) => return ProcessState::Unknown(error),
            };
            match identity_from_handle(&handle) {
                Ok(Some(identity)) => ProcessState::Alive(identity),
                Ok(None) => ProcessState::Exited,
                Err(error) => ProcessState::Unknown(error),
            }
        }

        fn inspect(&self, key: &OwnedChildKey) -> ProcessState {
            // 与 compare 在同一个句柄/同一次观测上完成：先取身份，再在括号内比对，
            // 避免「先查存活、再查身份」拆成两次 OpenProcess 的竞态窗口。
            let handle =
                match open_process(key.pid, PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE) {
                    Ok(handle) => handle,
                    Err(OpenFailure::Gone) => return ProcessState::Exited,
                    Err(OpenFailure::Unverified(error)) => return ProcessState::Unknown(error),
                };
            match identity_from_handle(&handle) {
                Ok(Some(identity)) if key.matches_identity(&identity) => {
                    ProcessState::Alive(identity)
                }
                Ok(Some(identity)) => ProcessState::IdentityMismatch(identity),
                Ok(None) => ProcessState::Exited,
                Err(error) => ProcessState::Unknown(error),
            }
        }

        fn terminate(
            &self,
            key: &OwnedChildKey,
            wait: Duration,
        ) -> Result<TerminateOutcome, TerminateFailure> {
            // 打开句柄时一次性申请「查询 + 同步 + 终止」权限；后续身份复核与终止都基于
            // **同一个句柄**，不存在「复核用 PID、终止时 PID 已被复用」的 TOCTOU 窗口。
            let handle = match open_process(
                key.pid,
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            ) {
                Ok(handle) => handle,
                Err(OpenFailure::Gone) => return Ok(TerminateOutcome::AlreadyExited),
                Err(OpenFailure::Unverified(error)) => {
                    return Err(TerminateFailure::Unverified(error));
                }
            };
            match identity_from_handle(&handle) {
                Ok(None) => return Ok(TerminateOutcome::AlreadyExited),
                Ok(Some(actual)) => {
                    if !key.matches_identity(&actual) {
                        return Err(TerminateFailure::IdentityMismatch {
                            expected: key.clone(),
                            actual,
                        });
                    }
                }
                Err(error) => return Err(TerminateFailure::Unverified(error)),
            }

            // SAFETY: handle 已确认是目标进程的合法句柄（含 PROCESS_TERMINATE）；
            // TerminateProcess 只置终止请求，不保留指针。
            let terminated = unsafe { TerminateProcess(handle.raw(), 1) };
            if terminated == 0 {
                // SAFETY: 紧跟在失败的 TerminateProcess 之后。
                let code = unsafe { GetLastError() };
                // 竞态：复核后进程自行退出 → 句柄不可再终止，按已退出处理（幂等）。
                // SAFETY: handle 合法且带 SYNCHRONIZE。
                if unsafe { WaitForSingleObject(handle.raw(), 0) } == WAIT_OBJECT_0 {
                    return Ok(TerminateOutcome::AlreadyExited);
                }
                return Err(TerminateFailure::Unverified(InspectError::new(
                    "TerminateProcess",
                    Some(code),
                    std::io::Error::from_raw_os_error(code as i32).to_string(),
                )));
            }

            // 有界等待进程退出；超时（可能卡内核 IRP）→ 未确认，登记保留。
            // SAFETY: handle 合法且带 SYNCHRONIZE；有界毫秒超时。
            match unsafe { WaitForSingleObject(handle.raw(), wait_timeout_ms(wait)) } {
                WAIT_OBJECT_0 => Ok(TerminateOutcome::Killed),
                _ => Ok(TerminateOutcome::Unconfirmed),
            }
        }
    }
}

#[cfg(windows)]
pub use win::WindowsProcessBackend;

// ---------------------------------------------------------------------------
// 注册表
// ---------------------------------------------------------------------------

/// 线程安全的自有子进程注册表。
///
/// **平台无关**：不包含任何 `#[cfg]`，只依赖 [`ProcessBackend`] 的 DTO。内部只有一把
/// 短锁保护 `HashMap`：所有 OS 调用都委托给后端并在锁外执行，避免持锁做阻塞 IO；
/// 并发注册/注销安全。
pub struct ChildRegistry {
    children: Mutex<HashMap<u32, OwnedChild>>,
    backend: Arc<dyn ProcessBackend>,
}

impl fmt::Debug for ChildRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self.lock().len();
        f.debug_struct("ChildRegistry")
            .field("registered", &len)
            .finish_non_exhaustive()
    }
}

impl Default for ChildRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ChildRegistry {
    /// 生产注册表：Windows = raw FFI 后端；非 Windows = 明确返回 `Unsupported` 的桩。
    ///
    /// 平台分派只发生在 [`platform_backend`]；本类型与所有核心方法保持平台无关。
    pub fn new() -> Self {
        Self::with_backend(platform_backend())
    }

    /// 注入平台后端（单测/诊断；未来 Linux 实现也走这里注入）。
    pub fn with_backend(backend: Arc<dyn ProcessBackend>) -> Self {
        Self {
            children: Mutex::new(HashMap::new()),
            backend,
        }
    }

    /// 锁内表（容忍 poison：注册表只是诊断/安全兜底，panic 不应让后续清理永久失效）。
    fn lock(&self) -> MutexGuard<'_, HashMap<u32, OwnedChild>> {
        self.children
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// 读取 PID 当前身份（[`ProcessState`] → [`RegisterError`] 的统一映射）。
    ///
    /// 这是所有注册入口（[`Self::capture_key`] / [`Self::register`] /
    /// [`Self::register_spawned`]）唯一的平台后端调用点；`Unsupported` 明确映射为
    /// [`RegisterError::UnsupportedPlatform`]，不再依赖错误文本匹配。
    fn capture_identity(&self, pid: u32) -> Result<ProcessIdentity, RegisterError> {
        match self.backend.capture(pid) {
            ProcessState::Alive(identity) => Ok(identity),
            ProcessState::Exited => Err(RegisterError::NotRunning),
            ProcessState::Unsupported => Err(RegisterError::UnsupportedPlatform),
            ProcessState::Unknown(error) => Err(RegisterError::Unverified(error)),
            // 契约上 capture 无可比对的身份；防御性按「无法判定」保守处理。
            ProcessState::IdentityMismatch(_) => Err(RegisterError::Unverified(InspectError::new(
                "capture",
                None,
                "平台后端 capture 返回了身份不匹配（后端契约错误）",
            ))),
        }
    }

    /// 从 OS 读取指定 PID 的身份键（`created_at`/`exe` 由系统提供，调用方不能伪造）。
    pub fn capture_key(&self, pid: u32) -> Result<OwnedChildKey, RegisterError> {
        if pid == 0 {
            return Err(RegisterError::InvalidPid);
        }
        let identity = self.capture_identity(pid)?;
        Ok(OwnedChildKey {
            pid,
            created_at: identity.created_at,
            exe: identity.exe,
        })
    }

    /// 注册一个子进程（**复核 OS 身份**：PID + 创建时间 + 映像路径都必须与 `key` 一致）。
    ///
    /// 覆盖语义：同一 PID 已有登记时**总是覆盖**（PID 复用后新进程重新注册；陈旧条目
    /// 不阻塞新任务）。身份不匹配（PID 复用 / 非本应用进程）→ [`RegisterError::IdentityMismatch`]。
    pub fn register(
        &self,
        pid: u32,
        key: OwnedChildKey,
        drive: Option<char>,
        kind: ChildKind,
        job_id: Option<String>,
    ) -> Result<OwnedChild, RegisterError> {
        if pid == 0 {
            return Err(RegisterError::InvalidPid);
        }
        if key.pid != pid {
            return Err(RegisterError::KeyPidMismatch {
                pid,
                key_pid: key.pid,
            });
        }
        let drive = match normalize_drive(drive) {
            Some(drive) => Some(drive),
            None => {
                if let Some(raw) = drive {
                    return Err(RegisterError::InvalidDrive(raw));
                }
                None
            }
        };
        let actual = self.capture_identity(pid)?;
        if !key.matches_identity(&actual) {
            return Err(RegisterError::IdentityMismatch {
                expected: key,
                actual,
            });
        }
        let child = OwnedChild {
            key,
            drive,
            kind,
            job_id: normalize_job_id(job_id),
            registered_at: SystemTime::now(),
        };
        self.lock().insert(pid, child.clone());
        Ok(child)
    }

    /// 注册刚 spawn 的子进程：身份键由 OS 直接读取（推荐的生产入口）。
    ///
    /// 进程在 spawn 后立即退出 → [`RegisterError::NotRunning`]（调用方忽略即可）。
    pub fn register_spawned(
        &self,
        pid: u32,
        drive: Option<char>,
        kind: ChildKind,
        job_id: Option<String>,
    ) -> Result<OwnedChild, RegisterError> {
        if pid == 0 {
            return Err(RegisterError::InvalidPid);
        }
        let drive = match normalize_drive(drive) {
            Some(drive) => Some(drive),
            None => {
                if let Some(raw) = drive {
                    return Err(RegisterError::InvalidDrive(raw));
                }
                None
            }
        };
        let identity = self.capture_identity(pid)?;
        let child = OwnedChild {
            key: OwnedChildKey {
                pid,
                created_at: identity.created_at,
                exe: identity.exe,
            },
            drive,
            kind,
            job_id: normalize_job_id(job_id),
            registered_at: SystemTime::now(),
        };
        self.lock().insert(pid, child.clone());
        Ok(child)
    }

    /// 无条件注销 PID（正常退出/取消路径用；返回被移除的条目）。
    pub fn unregister(&self, pid: u32) -> Option<OwnedChild> {
        self.lock().remove(&pid)
    }

    /// 注销「已确认退出」或「PID 已被复用」的登记；仍存活且身份匹配时**保留**。
    ///
    /// 返回 `true` = 登记已被移除。用于 spawn 点 `Drop`/退出回调：
    /// - 正常退出 → [`ProcessState::Exited`] → 移除；
    /// - kill 未确认（进程仍卡在内核 IRP）→ [`ProcessState::Alive`] → **保留**，
    ///   下一轮 preflight 可再清理；
    /// - PID 已被复用 → [`ProcessState::IdentityMismatch`] → 移除陈旧登记
    ///   （绝不把新进程当成自己的）；
    /// - 无法判定（[`ProcessState::Unsupported`]/[`ProcessState::Unknown`]）→ 保守保留
    ///   （由清理报告计入 unconfirmed）。
    pub fn unregister_if_exited(&self, pid: u32) -> bool {
        let Some(entry) = self.lookup(pid) else {
            return false;
        };
        match self.backend.inspect(&entry.key) {
            ProcessState::Alive(_) => false,
            ProcessState::IdentityMismatch(_) => {
                // PID 已被复用：旧子进程必然已退出。只移除陈旧登记，不终止新进程。
                self.unregister(pid);
                true
            }
            ProcessState::Exited => {
                self.unregister(pid);
                true
            }
            ProcessState::Unsupported | ProcessState::Unknown(_) => false,
        }
    }

    /// 取某 PID 的登记副本。
    pub fn lookup(&self, pid: u32) -> Option<OwnedChild> {
        self.lock().get(&pid).cloned()
    }

    /// 全部登记（按 PID 升序，便于诊断/测试稳定）。
    pub fn snapshot(&self) -> Vec<OwnedChild> {
        let mut children = self.lock().values().cloned().collect::<Vec<_>>();
        children.sort_by_key(|child| child.key.pid);
        children
    }

    /// 按光驱查询登记（大小写不敏感；`None`/非法字符返回空）。
    pub fn lookup_drive(&self, drive: char) -> Vec<OwnedChild> {
        let Some(target) = normalize_drive(Some(drive)) else {
            return Vec::new();
        };
        let mut children = self
            .lock()
            .values()
            .filter(|child| child.drive == Some(target))
            .cloned()
            .collect::<Vec<_>>();
        children.sort_by_key(|child| child.key.pid);
        children
    }

    /// 是否仍存活且**身份匹配**（PID 复用/已退出/无法判定一律 `false`；失败保守）。
    pub fn owned_alive(&self, pid: u32) -> bool {
        let Some(entry) = self.lookup(pid) else {
            return false;
        };
        matches!(self.backend.inspect(&entry.key), ProcessState::Alive(_))
    }

    /// 清理「已退出/不存在/PID 已复用」的陈旧登记（不终止任何进程）。
    pub fn prune_exited(&self) -> Vec<OwnedChild> {
        let mut removed = Vec::new();
        for child in self.snapshot() {
            if self.unregister_if_exited(child.key.pid) {
                removed.push(child);
            }
        }
        removed
    }

    /// 终止本应用自有子进程（后端先复核身份，再终止 + 有界等待）。
    ///
    /// 安全规则：
    /// - 不在注册表 → [`TerminateError::NotOwned`]（绝不按 PID 盲杀）；
    /// - 可选 `expected_exe` 与登记不符 → [`TerminateError::ExpectedExeMismatch`]；
    /// - 后端观测身份（创建时间/映像路径）不匹配 → [`TerminateError::IdentityMismatch`]，
    ///   只移除陈旧登记、**不终止**；
    /// - 无法复核/无法终止 → [`TerminateError::Unverified`]，登记保留（保守）；
    /// - 当前平台无后端（Stub）→ [`TerminateError::UnsupportedPlatform`]，登记保留。
    pub fn terminate_owned(
        &self,
        pid: u32,
        expected_exe: Option<&Path>,
    ) -> Result<TerminateOutcome, TerminateError> {
        let Some(entry) = self.lookup(pid) else {
            return Err(TerminateError::NotOwned);
        };
        if let Some(expected) = expected_exe {
            if !same_exe_path(expected, &entry.key.exe) {
                return Err(TerminateError::ExpectedExeMismatch {
                    expected: expected.to_path_buf(),
                    registered: entry.key.exe.clone(),
                });
            }
        }
        match self.backend.terminate(&entry.key, TERMINATE_WAIT_BUDGET) {
            Ok(TerminateOutcome::Unconfirmed) => Ok(TerminateOutcome::Unconfirmed),
            Ok(outcome) => {
                self.unregister(pid);
                Ok(outcome)
            }
            Err(TerminateFailure::Gone) => {
                self.unregister(pid);
                Ok(TerminateOutcome::AlreadyExited)
            }
            Err(TerminateFailure::IdentityMismatch { .. }) => {
                // 该 PID 现在属于其它进程：移除陈旧登记，且**绝不**终止。
                self.unregister(pid);
                Err(TerminateError::IdentityMismatch { pid })
            }
            Err(TerminateFailure::Unverified(error)) => {
                Err(TerminateError::Unverified { pid, error })
            }
            Err(TerminateFailure::Unsupported) => {
                Err(TerminateError::UnsupportedPlatform { pid })
            }
        }
    }

    /// 清理指定光驱上的本应用残留子进程（preflight 安全入口）。
    ///
    /// **只处理** `drive == drive` 且身份复核通过的 own child：
    /// - 其它光驱 / `drive: None` 的登记一律 `skipped_foreign`，绝不触碰；
    /// - 已退出 → 移除登记（`already_exited`）；
    /// - 已确认终止 → `killed`；
    /// - kill 未确认 / 无法复核 → `unconfirmed`（[`CleanupReport::verified_clear`] 为
    ///   `false`，调用方不得放行）；
    /// - PID 已复用（非本应用进程）→ `identity_mismatches`，只移除陈旧登记、不终止。
    pub fn cleanup_stale_for_drive(&self, drive: char) -> CleanupReport {
        self.cleanup_for_drive(drive, None)
    }

    /// R125：按光驱 + **操作类型白名单**清理本应用残留子进程（更窄的 preflight）。
    ///
    /// 与 [`Self::cleanup_stale_for_drive`] 相同，但只处理 `kind` 在 `kinds` 里的登记；
    /// 其它 kind（例如同盘正在播放的 mpv）一律计入 `skipped_kind`，**绝不触碰**。
    ///
    /// 用途：抓取/探测 preflight 只清理对应任务族的残留（MakeMKV 类 / cyanrip 类），
    /// 避免在租约尚未获取时误杀同盘用户可见的播放进程。
    pub fn cleanup_stale_for_drive_kinds(&self, drive: char, kinds: &[ChildKind]) -> CleanupReport {
        self.cleanup_for_drive(drive, Some(kinds))
    }

    /// R4：清理 **无盘（`drive: None`）+ 指定操作类型** 的本应用残留子进程（CLI preflight）。
    ///
    /// 与 [`Self::cleanup_stale_for_drive_kinds`] 的安全语义完全一致（OS 身份复核 +
    /// 有界终止 + 未确认统计），区别只在筛选条件：
    /// - **只处理** `drive.is_none()` 且 `kind` 在 `kinds` 里的登记；
    /// - `drive: Some(_)` 的按盘登记一律计入 `skipped_foreign`，**绝不触碰**
    ///   （按盘清理由 [`Self::cleanup_stale_for_drive_kinds`] 负责）；
    /// - 其它 kind 计入 `skipped_kind`，同样**绝不触碰**。
    ///
    /// 用途：`makemkvcon` CLI 原样命令（`list`/`f`/`reg`/`raw`/驱动详情）无法映射到具体
    /// 光驱，却仍会卡在光驱 I/O 上；下一次 CLI 启动前的 preflight 用本方法确认没有上一轮
    /// 未确认退出的 CLI 子进程，避免多轮调用堆叠孤儿进程争抢同一个光驱。
    pub fn cleanup_stale_for_kinds(&self, kinds: &[ChildKind]) -> CleanupReport {
        let mut report = CleanupReport::default();
        for child in self.snapshot() {
            // 按盘登记绝不由本入口处理（跨盘误杀防线）。
            if child.drive.is_some() {
                report.skipped_foreign += 1;
                continue;
            }
            if !kinds.contains(&child.kind) {
                report.skipped_kind += 1;
                continue;
            }
            report.checked += 1;
            self.cleanup_one(&child, &mut report);
        }
        report
    }

    fn cleanup_for_drive(&self, drive: char, kinds: Option<&[ChildKind]>) -> CleanupReport {
        let mut report = CleanupReport::default();
        let Some(target) = normalize_drive(Some(drive)) else {
            report.skipped_foreign = self.lock().len();
            return report;
        };
        for child in self.snapshot() {
            if child.drive != Some(target) {
                report.skipped_foreign += 1;
                continue;
            }
            if let Some(kinds) = kinds {
                if !kinds.contains(&child.kind) {
                    report.skipped_kind += 1;
                    continue;
                }
            }
            report.checked += 1;
            self.cleanup_one(&child, &mut report);
        }
        report
    }

    /// 对**已通过筛选**的单个登记执行身份复核 + 有界终止 + 报告累计（两个清理入口共用，
    /// 避免安全规则各写一份后漂移）。
    fn cleanup_one(&self, child: &OwnedChild, report: &mut CleanupReport) {
        match self.terminate_owned(child.key.pid, None) {
            Ok(TerminateOutcome::Killed) => report.killed += 1,
            Ok(TerminateOutcome::AlreadyExited) => report.already_exited += 1,
            Ok(TerminateOutcome::Unconfirmed) => {
                report.unconfirmed += 1;
                report.errors.push(format!(
                    "PID {}（{}）已发出终止但 {}ms 内未确认退出（可能卡内核驱动 IRP）",
                    child.key.pid,
                    child.kind,
                    TERMINATE_WAIT_BUDGET.as_millis()
                ));
            }
            Err(TerminateError::NotOwned) => {
                // 与注销竞态：本轮开始后已被其它线程注销，按已退出处理。
                report.already_exited += 1;
            }
            Err(TerminateError::IdentityMismatch { pid }) => {
                report.identity_mismatches += 1;
                report.errors.push(format!(
                    "PID {pid} 身份不匹配（PID 已被复用）：已移除陈旧登记，未终止任何进程"
                ));
            }
            Err(TerminateError::ExpectedExeMismatch {
                expected,
                registered,
            }) => {
                // cleanup 不传 expected_exe，理论上不可达；保守计入未确认。
                report.unconfirmed += 1;
                report.errors.push(format!(
                    "PID {} 期望 exe {} 与登记 {} 不一致",
                    child.key.pid,
                    expected.display(),
                    registered.display()
                ));
            }
            Err(TerminateError::Unverified { pid, error }) => {
                report.unconfirmed += 1;
                report
                    .errors
                    .push(format!("PID {pid}（{}）无法复核/终止：{error}", child.kind));
            }
            Err(TerminateError::UnsupportedPlatform { pid }) => {
                // 当前平台无进程后端（Stub）：kill 未发出，按未确认处理，绝不放行光驱。
                report.unconfirmed += 1;
                report.errors.push(format!(
                    "PID {pid}（{}）当前平台没有进程后端（Stub），无法清理/确认",
                    child.kind
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 全局单例 + spawn 点便捷函数
// ---------------------------------------------------------------------------

/// 进程级全局注册表（spawn 点/清理入口共用；首次调用时选择平台后端：
/// Windows = raw FFI，非 Windows = `StubProcessBackend`）。
pub fn global() -> &'static ChildRegistry {
    static GLOBAL: OnceLock<ChildRegistry> = OnceLock::new();
    GLOBAL.get_or_init(ChildRegistry::new)
}

/// 注册刚 spawn 的子进程（全局注册表；spawn 点一行接入）。
pub fn register_spawned(
    pid: u32,
    drive: Option<char>,
    kind: ChildKind,
    job_id: Option<String>,
) -> Result<OwnedChild, RegisterError> {
    global().register_spawned(pid, drive, kind, job_id)
}

/// 无条件注销（全局注册表）。
pub fn unregister(pid: u32) -> Option<OwnedChild> {
    global().unregister(pid)
}

/// 注销已确认退出/PID 已复用的登记；仍存活且身份匹配时保留（全局注册表）。
pub fn unregister_if_exited(pid: u32) -> bool {
    global().unregister_if_exited(pid)
}

/// 全局快照（按 PID 升序）。
pub fn snapshot() -> Vec<OwnedChild> {
    global().snapshot()
}

/// 按光驱查询（全局注册表）。
pub fn lookup_drive(drive: char) -> Vec<OwnedChild> {
    global().lookup_drive(drive)
}

/// 是否存活且身份匹配（全局注册表；失败保守 `false`）。
pub fn owned_alive(pid: u32) -> bool {
    global().owned_alive(pid)
}

/// 终止自有子进程（全局注册表；先复核身份）。
pub fn terminate_owned(
    pid: u32,
    expected_exe: Option<&Path>,
) -> Result<TerminateOutcome, TerminateError> {
    global().terminate_owned(pid, expected_exe)
}

/// 清理指定光驱上的本应用残留（全局注册表）。
pub fn cleanup_stale_for_drive(drive: char) -> CleanupReport {
    global().cleanup_stale_for_drive(drive)
}

/// R125：按光驱 + 操作类型白名单清理本应用残留（全局注册表；preflight 窄清理）。
pub fn cleanup_stale_for_drive_kinds(drive: char, kinds: &[ChildKind]) -> CleanupReport {
    global().cleanup_stale_for_drive_kinds(drive, kinds)
}

/// R4：清理**无盘 + 指定操作类型**的本应用残留（全局注册表；MakeMKV CLI preflight）。
pub fn cleanup_stale_for_kinds(kinds: &[ChildKind]) -> CleanupReport {
    global().cleanup_stale_for_kinds(kinds)
}

/// 清理「已退出/不存在/PID 已复用」的陈旧登记（全局注册表；不终止任何进程）。
pub fn prune_exited() -> Vec<OwnedChild> {
    global().prune_exited()
}

// ---------------------------------------------------------------------------
// 内部小工具
// ---------------------------------------------------------------------------

/// 映像路径身份比较（不做 canonicalize，避免访问文件系统/设备）。
///
/// 路径大小写语义由平台决定：Windows 大小写不敏感；其它平台（未来 Linux 后端）
/// 大小写敏感。这是本模块核心辅助函数里**唯一**的平台差异（路径语义而非注册表逻辑），
/// 注册表/清理/租约仍完全平台无关。
fn same_exe_path(expected: &Path, actual: &Path) -> bool {
    let expected = expected.as_os_str().to_string_lossy();
    let actual = actual.as_os_str().to_string_lossy();
    #[cfg(windows)]
    {
        expected.eq_ignore_ascii_case(&actual)
    }
    #[cfg(not(windows))]
    {
        expected == actual
    }
}

/// 规范化 job id：空串视为 `None`（诊断更干净）。
fn normalize_job_id(job_id: Option<String>) -> Option<String> {
    job_id.and_then(|job_id| {
        let trimmed = job_id.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::UNIX_EPOCH;

    /// 测试基准时间（固定，不依赖墙钟）。
    fn base() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn at(millis: u64) -> SystemTime {
        base() + Duration::from_millis(millis)
    }

    fn key(pid: u32, millis: u64, exe: &str) -> OwnedChildKey {
        OwnedChildKey::new(pid, at(millis), exe)
    }

    /// 假进程状态：OS 侧「真实存在」的进程（与注册表无关）。
    struct FakeProcess {
        created_at: SystemTime,
        exe: PathBuf,
        alive: bool,
    }

    /// fake OS：可以模拟存活/退出/PID 复用/权限拒绝/不可确认终止。
    struct FakeBackend {
        state: Mutex<FakeState>,
    }

    #[derive(Default)]
    struct FakeState {
        processes: HashMap<u32, FakeProcess>,
        /// 查询/终止一律失败（模拟 ACCESS_DENIED / 无法判定）。
        denied: HashSet<u32>,
        /// 终止请求已发出但永不确认退出（模拟卡内核 IRP）。
        unconfirmed: HashSet<u32>,
        /// 桩模式：模拟非 Windows 的 [`StubProcessBackend`]（全部 Unsupported）。
        unsupported: bool,
        /// 平台后端调用计数（验证注册表确实经 trait 路由）。
        capture_calls: u32,
        inspect_calls: u32,
        /// 收到终止请求的 PID 顺序（验证「foreign 从未被触碰」）。
        terminate_calls: Vec<u32>,
    }

    impl FakeBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeState::default()),
            })
        }

        fn lock(&self) -> MutexGuard<'_, FakeState> {
            self.state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
        }

        /// 在 fake OS 中创建存活进程。
        fn spawn(&self, pid: u32, created_at: SystemTime, exe: &str) {
            self.lock().processes.insert(
                pid,
                FakeProcess {
                    created_at,
                    exe: PathBuf::from(exe),
                    alive: true,
                },
            );
        }

        /// 标记进程已退出（身份查询返回 `None`）。
        fn mark_exited(&self, pid: u32) {
            if let Some(process) = self.lock().processes.get_mut(&pid) {
                process.alive = false;
            }
        }

        /// 模拟 PID 复用：同一 PID 变成「另一个创建时间/映像路径」的进程。
        fn replace_pid(&self, pid: u32, created_at: SystemTime, exe: &str) {
            self.lock().processes.insert(
                pid,
                FakeProcess {
                    created_at,
                    exe: PathBuf::from(exe),
                    alive: true,
                },
            );
        }

        /// 让该 PID 的身份查询/终止一律失败。
        fn deny(&self, pid: u32) {
            self.lock().denied.insert(pid);
        }

        /// 让该 PID 的终止请求永不确认。
        fn set_unconfirmed(&self, pid: u32) {
            self.lock().unconfirmed.insert(pid);
        }

        /// 切换「平台无后端」桩模式（模拟非 Windows 的 [`StubProcessBackend`]）。
        fn set_unsupported(&self, unsupported: bool) {
            self.lock().unsupported = unsupported;
        }

        /// 平台后端调用计数 `(capture, inspect)`。
        fn call_counts(&self) -> (u32, u32) {
            let state = self.lock();
            (state.capture_calls, state.inspect_calls)
        }

        fn terminate_calls(&self) -> Vec<u32> {
            self.lock().terminate_calls.clone()
        }

        fn is_alive(&self, pid: u32) -> bool {
            self.lock()
                .processes
                .get(&pid)
                .is_some_and(|process| process.alive)
        }
    }

    impl ProcessBackend for FakeBackend {
        fn capture(&self, pid: u32) -> ProcessState {
            let mut state = self.lock();
            state.capture_calls += 1;
            if state.unsupported {
                return ProcessState::Unsupported;
            }
            if state.denied.contains(&pid) {
                return ProcessState::Unknown(InspectError::new(
                    "OpenProcess",
                    Some(5),
                    "模拟拒绝访问".to_string(),
                ));
            }
            match state.processes.get(&pid) {
                Some(process) if process.alive => ProcessState::Alive(ProcessIdentity {
                    created_at: process.created_at,
                    exe: process.exe.clone(),
                }),
                _ => ProcessState::Exited,
            }
        }

        fn inspect(&self, key: &OwnedChildKey) -> ProcessState {
            let mut state = self.lock();
            state.inspect_calls += 1;
            if state.unsupported {
                return ProcessState::Unsupported;
            }
            if state.denied.contains(&key.pid) {
                return ProcessState::Unknown(InspectError::new(
                    "OpenProcess",
                    Some(5),
                    "模拟拒绝访问".to_string(),
                ));
            }
            match state.processes.get(&key.pid) {
                Some(process) if process.alive => {
                    let actual = ProcessIdentity {
                        created_at: process.created_at,
                        exe: process.exe.clone(),
                    };
                    if key.matches_identity(&actual) {
                        ProcessState::Alive(actual)
                    } else {
                        ProcessState::IdentityMismatch(actual)
                    }
                }
                _ => ProcessState::Exited,
            }
        }

        fn terminate(
            &self,
            key: &OwnedChildKey,
            _wait: Duration,
        ) -> Result<TerminateOutcome, TerminateFailure> {
            let mut state = self.lock();
            state.terminate_calls.push(key.pid);
            if state.unsupported {
                return Err(TerminateFailure::Unsupported);
            }
            if state.denied.contains(&key.pid) {
                return Err(TerminateFailure::Unverified(InspectError::new(
                    "OpenProcess",
                    Some(5),
                    "模拟拒绝访问".to_string(),
                )));
            }
            let unconfirmed = state.unconfirmed.contains(&key.pid);
            let Some(process) = state.processes.get_mut(&key.pid) else {
                return Err(TerminateFailure::Gone);
            };
            if !process.alive {
                return Ok(TerminateOutcome::AlreadyExited);
            }
            let actual = ProcessIdentity {
                created_at: process.created_at,
                exe: process.exe.clone(),
            };
            if !key.matches_identity(&actual) {
                return Err(TerminateFailure::IdentityMismatch {
                    expected: key.clone(),
                    actual,
                });
            }
            if unconfirmed {
                return Ok(TerminateOutcome::Unconfirmed);
            }
            process.alive = false;
            Ok(TerminateOutcome::Killed)
        }
    }

    /// 建一个「fake OS 里已有存活进程 + 已注册」的注册表。
    fn registry_with_child(
        child: &OwnedChildKey,
        drive: Option<char>,
        kind: ChildKind,
    ) -> (Arc<FakeBackend>, ChildRegistry) {
        let backend = FakeBackend::new();
        backend.spawn(child.pid, child.created_at, &child.exe.to_string_lossy());
        let registry = ChildRegistry::with_backend(backend.clone());
        registry
            .register(
                child.pid,
                child.clone(),
                drive,
                kind,
                Some("job-1".to_string()),
            )
            .expect("fake 身份匹配必须注册成功");
        (backend, registry)
    }

    #[test]
    fn capture_key_reads_os_identity_and_snapshot_sorts_by_pid() {
        let backend = FakeBackend::new();
        backend.spawn(303, at(330), r"C:\mpv\mpv.exe");
        backend.spawn(301, at(310), r"C:\m\makemkvcon64.exe");
        backend.spawn(302, at(320), r"C:\m\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend.clone());

        let captured = registry.capture_key(303).expect("存活进程必须能捕获身份键");
        assert_eq!(captured.pid, 303);
        assert_eq!(captured.created_at, at(330));
        assert_eq!(captured.exe, PathBuf::from(r"C:\mpv\mpv.exe"));

        // 乱序注册 → 快照必须按 PID 升序（诊断/日志稳定）。
        for pid in [302u32, 301, 303] {
            let key = registry.capture_key(pid).expect("存活进程必须能捕获身份键");
            registry
                .register(pid, key, Some('F'), ChildKind::Rip, None)
                .unwrap();
        }
        assert_eq!(
            registry
                .snapshot()
                .iter()
                .map(|child| child.key.pid)
                .collect::<Vec<_>>(),
            vec![301, 302, 303]
        );

        // 已退出进程无法捕获身份键（spawn 后立即崩溃的保守路径）。
        backend.mark_exited(301);
        assert_eq!(registry.capture_key(301), Err(RegisterError::NotRunning));
        assert_eq!(registry.capture_key(0), Err(RegisterError::InvalidPid));
    }

    #[test]
    fn register_and_snapshot_roundtrip() {
        let child = key(101, 10, r"C:\MakeMKV\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('f'), ChildKind::Probe);
        assert!(backend.is_alive(101));

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].key, child);
        // Windows 归一为大写盘符；Linux 的 'f' 是 sr15 槽位，保持小写。
        assert_eq!(
            snapshot[0].drive,
            Some(if cfg!(windows) { 'F' } else { 'f' }),
            "光驱字符按平台归一"
        );
        assert_eq!(snapshot[0].kind, ChildKind::Probe);
        assert_eq!(snapshot[0].job_id.as_deref(), Some("job-1"));
        assert_eq!(registry.lookup(101).as_ref(), Some(&snapshot[0]));
        assert!(registry.lookup(999).is_none());
    }

    #[test]
    fn unregister_removes_entry_and_is_idempotent() {
        let child = key(102, 20, r"C:\m\makemkvcon64.exe");
        let (_backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        assert_eq!(registry.unregister(102).map(|child| child.key), Some(child));
        assert!(registry.unregister(102).is_none());
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn register_overwrites_stale_entry_after_pid_reuse() {
        let first = key(103, 30, r"C:\m\makemkvcon64.exe");
        let backend = FakeBackend::new();
        backend.spawn(103, at(30), r"C:\m\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend.clone());
        registry
            .register(103, first.clone(), Some('F'), ChildKind::Rip, None)
            .unwrap();

        // 旧进程退出、PID 被复用为另一个本应用子进程（新创建时间/路径）。
        backend.replace_pid(103, at(99), r"C:\mpv\mpv.exe");
        let second = key(103, 99, r"C:\mpv\mpv.exe");
        registry
            .register(103, second.clone(), Some('G'), ChildKind::Play, None)
            .expect("新进程身份匹配 → 覆盖旧登记");

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1, "同一 PID 只能有一条登记");
        assert_eq!(snapshot[0].key, second);
        assert_eq!(snapshot[0].drive, Some('G'));
        assert_eq!(snapshot[0].kind, ChildKind::Play);

        // 旧身份在 PID 复用后必须被拒绝（同一 fake OS 中旧进程已不存在）。
        assert!(matches!(
            registry.register(103, first, Some('F'), ChildKind::Rip, None),
            Err(RegisterError::IdentityMismatch { .. })
        ));
    }

    #[test]
    fn register_rejects_pid_reuse_with_different_creation_time() {
        let stale = key(104, 40, r"C:\m\makemkvcon64.exe");
        let backend = FakeBackend::new();
        backend.spawn(104, at(41), r"C:\m\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend);
        match registry.register(104, stale, Some('F'), ChildKind::Probe, None) {
            Err(RegisterError::IdentityMismatch { expected, actual }) => {
                assert_eq!(expected.pid, 104);
                assert_eq!(expected.created_at, at(40));
                assert_eq!(actual.created_at, at(41));
            }
            other => panic!("创建时间不匹配必须拒绝注册，实际 {other:?}"),
        }
        assert!(registry.snapshot().is_empty(), "被拒绝的注册不得入表");
    }

    #[test]
    fn register_rejects_mismatched_image_path() {
        let stale = key(105, 50, r"C:\evil\makemkvcon64.exe");
        let backend = FakeBackend::new();
        backend.spawn(105, at(50), r"C:\MakeMKV\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend);
        assert!(matches!(
            registry.register(105, stale, Some('F'), ChildKind::Probe, None),
            Err(RegisterError::IdentityMismatch { .. })
        ));
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn register_rejects_exited_process_and_pid_mismatch() {
        let child = key(106, 60, r"C:\m\makemkvcon64.exe");
        let backend = FakeBackend::new();
        backend.spawn(106, at(60), r"C:\m\makemkvcon64.exe");
        backend.mark_exited(106);
        let registry = ChildRegistry::with_backend(backend);
        assert_eq!(
            registry.register(106, child.clone(), Some('F'), ChildKind::Probe, None),
            Err(RegisterError::NotRunning)
        );

        // key.pid 与参数 pid 不一致（调用方写错）→ 直接拒绝。
        let wrong = key(107, 60, r"C:\m\makemkvcon64.exe");
        assert_eq!(
            registry.register(106, wrong, Some('F'), ChildKind::Probe, None),
            Err(RegisterError::KeyPidMismatch {
                pid: 106,
                key_pid: 107
            })
        );

        // PID 0 非法。
        assert_eq!(
            registry.register(0, key(0, 0, "x"), Some('F'), ChildKind::Probe, None),
            Err(RegisterError::InvalidPid)
        );
        // 非法盘符（Linux 的 `'1'` 是合法 sr0 槽位；用两平台都非法的字符）。
        #[cfg(windows)]
        assert!(matches!(
            registry.register(106, child, Some('1'), ChildKind::Probe, None),
            Err(RegisterError::InvalidDrive('1'))
        ));
        #[cfg(not(windows))]
        assert!(matches!(
            registry.register(106, child, Some('?'), ChildKind::Probe, None),
            Err(RegisterError::InvalidDrive('?'))
        ));
    }

    #[test]
    fn register_spawned_captures_identity_from_os() {
        let backend = FakeBackend::new();
        backend.spawn(108, at(80), r"C:\MakeMKV\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend);
        let child = registry
            .register_spawned(108, Some('f'), ChildKind::Rip, Some("  ".to_string()))
            .expect("存活进程必须注册成功");
        assert_eq!(child.key.pid, 108);
        assert_eq!(child.key.created_at, at(80));
        assert_eq!(child.key.exe, PathBuf::from(r"C:\MakeMKV\makemkvcon64.exe"));
        assert_eq!(child.drive, Some(if cfg!(windows) { 'F' } else { 'f' }));
        assert_eq!(child.job_id, None, "空白 job id 规范化为 None");
    }

    #[test]
    fn lookup_drive_filters_cross_drive_and_never_returns_unmapped() {
        let backend = FakeBackend::new();
        for (pid, exe) in [
            (201u32, r"C:\m\makemkvcon64.exe"),
            (202, r"C:\mpv\mpv.exe"),
            (203, r"C:\mpv\mpv.exe"),
        ] {
            backend.spawn(pid, at(u64::from(pid)), exe);
        }
        let registry = ChildRegistry::with_backend(backend);
        registry
            .register(
                201,
                key(201, 201, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Probe,
                None,
            )
            .unwrap();
        registry
            .register(
                202,
                key(202, 202, r"C:\mpv\mpv.exe"),
                Some('G'),
                ChildKind::Rip,
                None,
            )
            .unwrap();
        registry
            .register(
                203,
                key(203, 203, r"C:\mpv\mpv.exe"),
                None,
                ChildKind::Play,
                None,
            )
            .unwrap();

        // Windows：小写盘符匹配大写登记；Linux：'f' 是 sr15 槽位，按 'F' 精确匹配。
        let lookup = if cfg!(windows) { 'f' } else { 'F' };
        assert_eq!(
            registry
                .lookup_drive(lookup)
                .iter()
                .map(|child| child.key.pid)
                .collect::<Vec<_>>(),
            vec![201],
            "盘符按平台归一后匹配；空盘条目不匹配"
        );
        assert_eq!(
            registry
                .lookup_drive('G')
                .iter()
                .map(|child| child.key.pid)
                .collect::<Vec<_>>(),
            vec![202]
        );
        assert!(registry.lookup_drive('Z').is_empty());
        assert!(registry.lookup_drive('1').is_empty(), "非法盘符返回空");
    }

    #[test]
    fn owned_alive_is_conservative_on_exit_reuse_and_denied() {
        let child = key(301, 310, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        assert!(registry.owned_alive(301));

        backend.mark_exited(301);
        assert!(!registry.owned_alive(301), "已退出必须 false");

        backend.replace_pid(301, at(999), r"C:\other.exe");
        assert!(
            !registry.owned_alive(301),
            "PID 复用（身份不匹配）必须 false"
        );

        backend.deny(301);
        assert!(!registry.owned_alive(301), "无法判定必须保守 false");

        assert!(!registry.owned_alive(9999), "未注册 PID 必须 false");
    }

    #[test]
    fn unregister_if_exited_keeps_live_child_and_removes_stale() {
        let child = key(401, 410, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Probe);

        // 仍存活且身份匹配（例如 kill 未确认的孤儿）→ 保留。
        assert!(!registry.unregister_if_exited(401));
        assert!(registry.lookup(401).is_some());

        // 已退出 → 移除。
        backend.mark_exited(401);
        assert!(registry.unregister_if_exited(401));
        assert!(registry.lookup(401).is_none());

        // PID 复用 → 移除陈旧登记。
        let child = key(402, 420, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Probe);
        backend.replace_pid(402, at(888), r"C:\other.exe");
        assert!(registry.unregister_if_exited(402));
        assert!(registry.lookup(402).is_none());
        assert!(backend.is_alive(402), "绝不终止复用后的新进程");

        // 无法判定 → 保守保留。
        let child = key(403, 430, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Probe);
        backend.deny(403);
        assert!(!registry.unregister_if_exited(403));
        assert!(registry.lookup(403).is_some());
    }

    #[test]
    fn terminate_owned_rejects_unowned_and_wrong_exe() {
        let child = key(501, 510, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);

        assert_eq!(
            registry.terminate_owned(9999, None),
            Err(TerminateError::NotOwned)
        );
        match registry.terminate_owned(501, Some(Path::new(r"C:\other.exe"))) {
            Err(TerminateError::ExpectedExeMismatch {
                expected,
                registered,
            }) => {
                assert_eq!(expected, PathBuf::from(r"C:\other.exe"));
                assert_eq!(registered, PathBuf::from(r"C:\m\makemkvcon64.exe"));
            }
            other => panic!("exe 不匹配必须拒绝，实际 {other:?}"),
        }
        assert!(backend.is_alive(501), "拒绝路径不得终止进程");
        assert!(registry.lookup(501).is_some(), "拒绝路径不得移除登记");
        assert!(
            backend.terminate_calls().is_empty(),
            "已拒绝，不应收到终止调用"
        );
    }

    #[test]
    fn terminate_owned_kills_verified_child_and_unregisters() {
        let child = key(502, 520, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        #[cfg(windows)]
        let expected_path = Path::new(r"C:\M\MakeMKVCON64.EXE");
        #[cfg(not(windows))]
        let expected_path = Path::new(r"C:\m\makemkvcon64.exe");
        assert_eq!(
            registry.terminate_owned(502, Some(expected_path)),
            Ok(TerminateOutcome::Killed),
            "Windows 大小写不敏感 / Unix 精确路径应匹配"
        );
        assert!(!backend.is_alive(502));
        assert!(registry.lookup(502).is_none(), "确认退出后应注销");
        assert_eq!(backend.terminate_calls(), vec![502]);
    }

    #[test]
    fn terminate_owned_handles_already_exited_and_unconfirmed() {
        let child = key(503, 530, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        backend.mark_exited(503);
        assert_eq!(
            registry.terminate_owned(503, None),
            Ok(TerminateOutcome::AlreadyExited)
        );
        assert!(registry.lookup(503).is_none());

        // kill 未确认：登记保留，下一轮还能识别残留。
        let child = key(504, 540, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        backend.set_unconfirmed(504);
        assert_eq!(
            registry.terminate_owned(504, None),
            Ok(TerminateOutcome::Unconfirmed)
        );
        assert!(registry.lookup(504).is_some(), "未确认必须保留登记");
        assert!(backend.is_alive(504));
    }

    #[test]
    fn terminate_owned_refuses_pid_reuse_and_unverified() {
        let child = key(505, 550, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        backend.replace_pid(505, at(777), r"C:\other.exe");
        assert_eq!(
            registry.terminate_owned(505, None),
            Err(TerminateError::IdentityMismatch { pid: 505 })
        );
        assert!(backend.is_alive(505), "PID 复用后的新进程绝不能被杀");
        assert!(registry.lookup(505).is_none(), "陈旧登记应安全移除");

        let child = key(506, 560, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        backend.deny(506);
        match registry.terminate_owned(506, None) {
            Err(TerminateError::Unverified { pid: 506, error }) => {
                assert_eq!(error.code, Some(5));
            }
            other => panic!("无法复核必须保守拒绝，实际 {other:?}"),
        }
        assert!(registry.lookup(506).is_some(), "无法判定时必须保留登记");
    }

    #[test]
    fn cleanup_stale_for_drive_only_touches_matching_verified_children() {
        let backend = FakeBackend::new();
        // F 盘：存活（应杀）、已退出（应移除）、kill 未确认（保留 + 报告）。
        backend.spawn(601, at(610), r"C:\m\makemkvcon64.exe");
        backend.spawn(602, at(620), r"C:\m\makemkvcon64.exe");
        backend.spawn(603, at(630), r"C:\mpv\mpv.exe");
        // G 盘 / 无盘 / 用户自己的进程（未注册）——都不许碰。
        backend.spawn(604, at(640), r"C:\m\makemkvcon64.exe");
        backend.spawn(605, at(650), r"C:\mpv\mpv.exe");
        backend.spawn(9000, at(1), r"C:\Program Files\MakeMKV\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend.clone());
        registry
            .register(
                601,
                key(601, 610, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Rip,
                None,
            )
            .unwrap();
        registry
            .register(
                602,
                key(602, 620, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Probe,
                None,
            )
            .unwrap();
        registry
            .register(
                603,
                key(603, 630, r"C:\mpv\mpv.exe"),
                Some('F'),
                ChildKind::Play,
                None,
            )
            .unwrap();
        registry
            .register(
                604,
                key(604, 640, r"C:\m\makemkvcon64.exe"),
                Some('G'),
                ChildKind::Rip,
                None,
            )
            .unwrap();
        registry
            .register(
                605,
                key(605, 650, r"C:\mpv\mpv.exe"),
                None,
                ChildKind::Play,
                None,
            )
            .unwrap();
        backend.mark_exited(602);
        backend.set_unconfirmed(603);
        backend.deny(605);

        // Windows 小写匹配大写登记；Linux 的 'f' 是 sr15，必须用 'F' 匹配。
        let report = registry.cleanup_stale_for_drive(if cfg!(windows) { 'f' } else { 'F' });
        assert_eq!(report.checked, 3);
        assert_eq!(report.killed, 1);
        assert_eq!(report.already_exited, 1);
        assert_eq!(report.unconfirmed, 1);
        assert_eq!(
            report.skipped_foreign, 2,
            "G 盘 + 无盘登记一律跳过（不检查、不计数为 checked）"
        );
        assert!(!report.verified_clear(), "kill 未确认不得放行");
        assert_eq!(report.errors.len(), 1);

        assert!(!backend.is_alive(601));
        assert!(backend.is_alive(603), "未确认条目进程仍在（模拟卡内核）");
        assert!(backend.is_alive(604), "G 盘进程绝不能被杀");
        assert!(backend.is_alive(605), "无盘进程绝不能被杀");
        assert!(backend.is_alive(9000), "未注册的用户进程绝不能被杀");
        assert!(!backend.terminate_calls().contains(&604));
        assert!(!backend.terminate_calls().contains(&605));
        assert!(!backend.terminate_calls().contains(&9000));

        let remaining = registry
            .snapshot()
            .iter()
            .map(|child| child.key.pid)
            .collect::<Vec<_>>();
        assert_eq!(remaining, vec![603, 604, 605], "未确认/G/无盘登记都保留");

        // 下一轮：卡住的进程终于退出 → 清理并放行。
        backend.mark_exited(603);
        let report = registry.cleanup_stale_for_drive('F');
        assert_eq!(report.checked, 1);
        assert_eq!(report.already_exited, 1);
        assert!(report.verified_clear(), "所有 own child 已确认清理");
    }

    #[test]
    fn cleanup_removes_pid_reuse_entry_without_killing_new_process() {
        let child = key(701, 710, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        backend.replace_pid(701, at(999), r"C:\other.exe");

        let report = registry.cleanup_stale_for_drive('F');
        assert_eq!(report.checked, 1);
        assert_eq!(report.killed, 0);
        assert_eq!(report.identity_mismatches, 1);
        assert_eq!(report.unconfirmed, 0);
        assert!(report.verified_clear());
        assert!(backend.is_alive(701), "PID 复用后的进程绝不能被杀");
        assert!(registry.lookup(701).is_none());
    }

    #[test]
    fn cleanup_unverified_entry_blocks_release_and_keeps_registration() {
        let child = key(702, 720, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        backend.deny(702);
        let report = registry.cleanup_stale_for_drive('F');
        assert_eq!(report.checked, 1);
        assert_eq!(report.unconfirmed, 1);
        assert!(!report.verified_clear());
        assert_eq!(report.errors.len(), 1);
        assert!(registry.lookup(702).is_some(), "无法复核必须保留登记");
    }

    #[test]
    fn cleanup_kind_filter_cleans_only_matching_task_family() {
        // R125：preflight 只清本任务族残留；同盘其它 kind（正在播放的 mpv 等）绝不触碰。
        let backend = FakeBackend::new();
        backend.spawn(811, at(820), r"C:\m\makemkvcon64.exe");
        backend.spawn(812, at(821), r"C:\m\makemkvcon64.exe");
        backend.spawn(813, at(822), r"C:\mpv\mpv.exe");
        let registry = ChildRegistry::with_backend(backend.clone());
        registry
            .register(
                811,
                key(811, 820, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Rip,
                Some("job-F".to_string()),
            )
            .unwrap();
        registry
            .register(
                812,
                key(812, 821, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Probe,
                None,
            )
            .unwrap();
        registry
            .register(
                813,
                key(813, 822, r"C:\mpv\mpv.exe"),
                Some('F'),
                ChildKind::Play,
                None,
            )
            .unwrap();

        let report =
            registry.cleanup_stale_for_drive_kinds('F', &[ChildKind::Rip, ChildKind::Backup]);
        assert_eq!(report.checked, 1, "只检查 Rip/Backup 白名单");
        assert_eq!(report.killed, 1);
        assert_eq!(report.skipped_kind, 2, "Probe/Play 同盘但不在白名单");
        assert_eq!(report.skipped_foreign, 0);
        assert!(report.verified_clear());
        assert!(!backend.is_alive(811));
        assert!(backend.is_alive(812), "同盘 Probe 不在白名单：不得触碰");
        assert!(backend.is_alive(813), "同盘 Play 不在白名单：不得触碰");
        assert!(!backend.terminate_calls().contains(&812));
        assert!(!backend.terminate_calls().contains(&813));
        assert_eq!(
            registry
                .snapshot()
                .iter()
                .map(|child| child.key.pid)
                .collect::<Vec<_>>(),
            vec![812, 813]
        );

        // 全白名单（含 Probe/Play）→ 同盘残留全部确认清理。
        let report = registry.cleanup_stale_for_drive_kinds(
            'F',
            &[ChildKind::Rip, ChildKind::Probe, ChildKind::Play],
        );
        assert_eq!(report.checked, 2);
        assert_eq!(report.killed, 2);
        assert!(report.verified_clear());
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn cleanup_kind_filter_unconfirmed_still_blocks_release() {
        // R125：白名单命中的残留 kill 未确认 → unconfirmed，调用方必须拒绝启动。
        let backend = FakeBackend::new();
        backend.spawn(821, at(830), r"C:\m\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend.clone());
        registry
            .register(
                821,
                key(821, 830, r"C:\m\makemkvcon64.exe"),
                Some('G'),
                ChildKind::CdRip,
                None,
            )
            .unwrap();
        backend.set_unconfirmed(821);
        let report = registry.cleanup_stale_for_drive_kinds(
            'G',
            &[ChildKind::CdRip, ChildKind::CdCalibration],
        );
        assert_eq!(report.checked, 1);
        assert_eq!(report.unconfirmed, 1);
        assert!(!report.verified_clear());
        assert!(registry.lookup(821).is_some());
    }

    #[test]
    fn cleanup_stale_for_kinds_cleans_unscoped_cli_entries_only() {
        // R4：CLI 原样命令无法映射光驱 → 只清理 drive=None + kind=Cli 的残留。
        let backend = FakeBackend::new();
        // 无盘 CLI：存活（应杀）、已退出（应移除）、kill 未确认（保留 + 报告）。
        backend.spawn(861, at(870), r"C:\m\makemkvcon64.exe");
        backend.spawn(862, at(871), r"C:\m\makemkvcon64.exe");
        backend.spawn(863, at(872), r"C:\m\makemkvcon64.exe");
        // 无盘但其它 kind / 有盘 CLI / 用户自己的进程（未注册）——都不许碰。
        backend.spawn(864, at(873), r"C:\m\makemkvcon64.exe");
        backend.spawn(865, at(874), r"C:\m\makemkvcon64.exe");
        backend.spawn(9000, at(1), r"C:\Program Files\MakeMKV\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend.clone());
        // 用生产入口 register_spawned 验证 drive=None 是合法登记。
        let cli_job_id = "mkvcli-list-861";
        let spawned = registry
            .register_spawned(861, None, ChildKind::Cli, Some(cli_job_id.to_string()))
            .expect("drive=None 的 CLI 子进程必须允许登记");
        assert_eq!(spawned.drive, None);
        for (pid, drive, kind) in [
            (862u32, None, ChildKind::Cli),
            (863, None, ChildKind::Cli),
            (864, None, ChildKind::Probe),
            (865, Some('F'), ChildKind::Cli),
        ] {
            let exe = r"C:\m\makemkvcon64.exe";
            registry
                .register(pid, key(pid, u64::from(pid) + 9, exe), drive, kind, None)
                .expect("fake 身份匹配必须注册成功");
        }
        backend.mark_exited(862);
        backend.set_unconfirmed(863);

        let report = registry.cleanup_stale_for_kinds(&[ChildKind::Cli]);
        assert_eq!(report.checked, 3, "只检查无盘 CLI 登记");
        assert_eq!(report.killed, 1);
        assert_eq!(report.already_exited, 1);
        assert_eq!(report.unconfirmed, 1);
        assert_eq!(report.skipped_foreign, 1, "有盘 CLI 登记绝不触碰");
        assert_eq!(report.skipped_kind, 1, "无盘 Probe 登记绝不触碰");
        assert!(!report.verified_clear(), "kill 未确认不得放行");
        assert_eq!(report.errors.len(), 1);

        assert!(!backend.is_alive(861));
        assert!(backend.is_alive(863), "未确认进程仍在（模拟卡内核 IRP）");
        assert!(backend.is_alive(864), "无盘但非 CLI 的进程绝不能被杀");
        assert!(backend.is_alive(865), "有盘 CLI 进程绝不能由本入口清理");
        assert!(backend.is_alive(9000), "未注册的用户进程绝不能被杀");
        for pid in [864, 865, 9000] {
            assert!(
                !backend.terminate_calls().contains(&pid),
                "PID {pid} 不得收到终止调用"
            );
        }
        assert_eq!(
            registry
                .snapshot()
                .iter()
                .map(|child| child.key.pid)
                .collect::<Vec<_>>(),
            vec![863, 864, 865],
            "未确认/其它 kind/有盘登记都保留"
        );

        // 下一轮：卡住的 CLI 终于退出 → 清理并放行。
        backend.mark_exited(863);
        let report = registry.cleanup_stale_for_kinds(&[ChildKind::Cli]);
        assert_eq!(report.checked, 1);
        assert_eq!(report.already_exited, 1);
        assert!(report.verified_clear(), "所有无盘 CLI 残留已确认清理");
    }

    #[test]
    fn cleanup_invalid_drive_skips_everything() {
        let backend = FakeBackend::new();
        backend.spawn(801, at(810), r"C:\m\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend.clone());
        registry
            .register(
                801,
                key(801, 810, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Rip,
                None,
            )
            .unwrap();
        let report = registry.cleanup_stale_for_drive('1');
        assert_eq!(report.checked, 0);
        assert_eq!(report.skipped_foreign, 1);
        assert!(backend.terminate_calls().is_empty());
        assert!(backend.is_alive(801));
    }

    #[test]
    fn prune_exited_removes_only_stale_registrations() {
        let backend = FakeBackend::new();
        backend.spawn(901, at(910), r"C:\m\makemkvcon64.exe");
        backend.spawn(902, at(920), r"C:\m\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(backend.clone());
        registry
            .register(
                901,
                key(901, 910, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Rip,
                None,
            )
            .unwrap();
        registry
            .register(
                902,
                key(902, 920, r"C:\m\makemkvcon64.exe"),
                Some('F'),
                ChildKind::Rip,
                None,
            )
            .unwrap();

        // 存活条目保留；已退出的移除。
        assert!(registry.prune_exited().is_empty());
        assert_eq!(registry.snapshot().len(), 2);
        backend.mark_exited(901);
        let removed = registry.prune_exited();
        assert_eq!(
            removed
                .iter()
                .map(|child| child.key.pid)
                .collect::<Vec<_>>(),
            vec![901]
        );
        assert_eq!(
            registry
                .snapshot()
                .iter()
                .map(|child| child.key.pid)
                .collect::<Vec<_>>(),
            vec![902]
        );
        assert!(
            backend.terminate_calls().is_empty(),
            "prune 绝不终止任何进程"
        );
    }

    #[test]
    fn concurrent_register_and_unregister_is_thread_safe() {
        let backend = FakeBackend::new();
        let registry = Arc::new(ChildRegistry::with_backend(backend.clone()));
        let base_pid = 10_000u32;
        let registered = Arc::new(AtomicU64::new(0));

        let mut handles = Vec::new();
        for thread_index in 0..8u32 {
            let registry = Arc::clone(&registry);
            let backend = Arc::clone(&backend);
            let registered = Arc::clone(&registered);
            handles.push(thread::spawn(move || {
                for offset in 0..50u32 {
                    let pid = base_pid + thread_index * 100 + offset;
                    let created = at(u64::from(offset));
                    let exe = r"C:\m\makemkvcon64.exe";
                    backend.spawn(pid, created, exe);
                    registry
                        .register(
                            pid,
                            key(pid, u64::from(offset), exe),
                            Some('F'),
                            ChildKind::Rip,
                            None,
                        )
                        .expect("并发注册必须成功");
                    registered.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("注册线程不得 panic");
        }
        assert_eq!(registered.load(Ordering::SeqCst), 400);
        assert_eq!(registry.snapshot().len(), 400);
        assert_eq!(registry.lookup_drive('F').len(), 400);

        let mut handles = Vec::new();
        for thread_index in 0..8u32 {
            let registry = Arc::clone(&registry);
            handles.push(thread::spawn(move || {
                for offset in 0..50u32 {
                    let pid = base_pid + thread_index * 100 + offset;
                    registry.unregister(pid);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("注销线程不得 panic");
        }
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn drive_helpers_normalize_strictly() {
        assert_eq!(parse_drive_letter("F"), Some('F'));
        assert_eq!(parse_drive_letter("f:"), Some('F'));
        assert_eq!(parse_drive_letter("  G  "), Some('G'));
        assert_eq!(parse_drive_letter(""), None);
        assert_eq!(parse_drive_letter("FF"), None);
        assert_eq!(parse_drive_letter("F:\\"), None, "目录路径不是盘符");
        assert_eq!(parse_drive_letter("F:\\dir"), None);
        #[cfg(windows)]
        {
            assert_eq!(parse_drive_letter("1"), None);
            assert_eq!(normalize_drive(Some('f')), Some('F'));
            assert_eq!(normalize_drive(Some('1')), None);
        }
        #[cfg(not(windows))]
        {
            // Linux：数字/小写字母是 srN 槽位，不能折叠成 Windows 大写盘符。
            assert_eq!(parse_drive_letter("0"), Some('0'));
            assert_eq!(parse_drive_letter("a"), Some('a'));
            assert_eq!(parse_drive_letter("sr10"), Some('a'));
            assert_eq!(parse_drive_letter("/dev/sr0"), Some('0'));
            assert_eq!(parse_drive_letter("sr36"), None);
            assert_eq!(normalize_drive(Some('f')), Some('f'));
            assert_eq!(normalize_drive(Some('1')), Some('1'));
            assert_eq!(normalize_drive(Some('0')), Some('0'));
        }
        assert_eq!(normalize_drive(None), None);
    }

    #[test]
    fn kinds_have_stable_labels() {
        assert_eq!(ChildKind::Probe.as_str(), "probe");
        assert_eq!(ChildKind::Rip.as_str(), "rip");
        assert_eq!(ChildKind::Play.as_str(), "play");
        assert_eq!(ChildKind::Preview.as_str(), "preview");
        assert_eq!(ChildKind::Thumbnail.as_str(), "thumbnail");
        assert_eq!(ChildKind::CdRip.as_str(), "cd_rip");
        assert_eq!(ChildKind::Helper.as_str(), "helper");
        assert!(CleanupReport::default().verified_clear());
    }

    // ---- R127：ProcessBackend trait 路由 / Stub 的 cfg + fake 测试 ----

    #[test]
    fn registry_routes_all_operations_through_process_backend() {
        let child = key(1101, 1110, r"C:\m\makemkvcon64.exe");
        let (backend, registry) = registry_with_child(&child, Some('F'), ChildKind::Rip);
        // registry_with_child 内部注册只走 capture，不走 inspect。
        assert_eq!(backend.call_counts(), (1, 0));

        assert!(registry.owned_alive(1101), "存活 + 身份匹配 → true");
        assert_eq!(backend.call_counts(), (1, 1));

        assert!(!registry.unregister_if_exited(1101), "存活登记必须保留");
        assert_eq!(backend.call_counts(), (1, 2));

        assert_eq!(
            registry.terminate_owned(1101, None),
            Ok(TerminateOutcome::Killed)
        );
        assert_eq!(backend.terminate_calls(), vec![1101]);
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn unsupported_backend_is_conservative_and_keeps_registrations() {
        // 1) 平台无后端：注册入口必须明确报 UnsupportedPlatform，且不写入登记。
        let unsupported = FakeBackend::new();
        unsupported.spawn(1201, at(1210), r"C:\m\makemkvcon64.exe");
        unsupported.set_unsupported(true);
        let registry = ChildRegistry::with_backend(unsupported.clone());
        assert_eq!(
            registry.capture_key(1201),
            Err(RegisterError::UnsupportedPlatform)
        );
        let attempted = key(1201, 1210, r"C:\m\makemkvcon64.exe");
        assert_eq!(
            registry.register(1201, attempted, Some('F'), ChildKind::Rip, None),
            Err(RegisterError::UnsupportedPlatform)
        );
        assert_eq!(
            registry.register_spawned(1201, Some('F'), ChildKind::Rip, None),
            Err(RegisterError::UnsupportedPlatform)
        );
        assert!(registry.snapshot().is_empty(), "Unsupported 不得写入登记");

        // 2) 先注册成功、随后后端变为 Unsupported（平台后端不可用）：
        //    存活/注销/终止/清理都必须保守，不能谎报已清理。
        let supported = FakeBackend::new();
        supported.spawn(1202, at(1220), r"C:\m\makemkvcon64.exe");
        let registry = ChildRegistry::with_backend(supported.clone());
        registry
            .register_spawned(1202, Some('F'), ChildKind::Rip, None)
            .unwrap();
        supported.set_unsupported(true);

        assert!(!registry.owned_alive(1202), "无法判定 → false，不谎报存活");
        assert!(!registry.unregister_if_exited(1202), "无法判定 → 保守保留");
        assert_eq!(
            registry.terminate_owned(1202, None),
            Err(TerminateError::UnsupportedPlatform { pid: 1202 })
        );
        assert!(supported.is_alive(1202), "桩后端绝不终止进程");
        assert!(registry.lookup(1202).is_some(), "未确认必须保留登记");

        let report = registry.cleanup_stale_for_drive('F');
        assert_eq!(report.checked, 1);
        assert_eq!(report.unconfirmed, 1);
        assert!(!report.verified_clear(), "桩后端不得放行光驱");
        assert!(registry.lookup(1202).is_some());
    }

    #[test]
    fn process_state_helpers_are_conservative() {
        assert!(ProcessState::Exited.is_exited());
        assert!(!ProcessState::Exited.is_indeterminate());
        assert!(ProcessState::Unsupported.is_indeterminate());
        assert!(!ProcessState::Unsupported.is_exited());
        let unknown = ProcessState::Unknown(InspectError::new("OpenProcess", Some(5), "拒绝访问"));
        assert!(unknown.is_indeterminate());
        let alive = ProcessState::Alive(ProcessIdentity {
            created_at: at(1),
            exe: PathBuf::from(r"C:\m\makemkvcon64.exe"),
        });
        assert!(!alive.is_indeterminate());
        assert!(!alive.is_exited());
    }

    #[cfg(not(windows))]
    #[test]
    fn stub_backend_reports_unsupported_on_non_windows() {
        // Stub 仍保留为可注入的保守后端（Linux 默认已切换为 LinuxProcBackend）。
        let stub = StubProcessBackend::new();
        let child = key(1, 10, "/usr/bin/makemkvcon");
        assert_eq!(stub.capture(1), ProcessState::Unsupported);
        assert_eq!(stub.inspect(&child), ProcessState::Unsupported);
        assert_eq!(
            stub.terminate(&child, TERMINATE_WAIT_BUDGET),
            Err(TerminateFailure::Unsupported)
        );
    }

    #[cfg(windows)]
    #[test]
    fn production_registry_routes_to_windows_backend_for_current_process() {
        // 生产构造必须选中 WindowsProcessBackend（raw FFI），且只观测、不终止。
        let registry = ChildRegistry::new();
        let captured = registry
            .capture_key(std::process::id())
            .expect("当前测试进程必须能被 Windows 生产后端捕获");
        assert_eq!(captured.pid, std::process::id());
        assert!(
            captured.exe.to_string_lossy().to_lowercase().ends_with(".exe"),
            "Windows 映像路径应以 .exe 结尾：{}",
            captured.exe.display()
        );

        registry
            .register_spawned(
                std::process::id(),
                Some('Z'),
                ChildKind::Other,
                Some("r127-routing".to_string()),
            )
            .expect("自身进程必须能以真实 OS 身份注册");
        assert!(registry.owned_alive(std::process::id()));
        assert!(
            !registry.unregister_if_exited(std::process::id()),
            "自身进程存活 → 不得注销"
        );
        assert!(registry.unregister(std::process::id()).is_some());
    }

    // ---- Windows 真机 FFI 冒烟（只 spawn 一个短命 powershell，不碰光驱）----

    #[cfg(windows)]
    #[test]
    fn real_backend_captures_verifies_and_terminates_live_child() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("测试环境应能启动 powershell.exe（仅 Start-Sleep，不访问光驱）");
        let pid = child.id();
        // 走生产构造：验证 `ChildRegistry::new()` 在 Windows 上确实路由到
        // `WindowsProcessBackend`（而不是 Stub），从而回归 R126 的全部真实行为。
        let registry = ChildRegistry::new();
        let registered = registry
            .register_spawned(
                pid,
                Some('F'),
                ChildKind::Play,
                Some("real-test".to_string()),
            )
            .expect("刚 spawn 的进程必须能被真实 OS 身份复核注册");
        assert_eq!(registered.key.pid, pid);
        assert!(
            registered
                .key
                .exe
                .to_string_lossy()
                .to_lowercase()
                .contains("powershell")
        );
        assert!(registry.owned_alive(pid));

        // PID 复用防线：创建时间 +1s 的伪造 key 必须被拒绝。
        let mut forged = registered.key.clone();
        forged.created_at += Duration::from_secs(1);
        assert!(matches!(
            registry.register(pid, forged, Some('F'), ChildKind::Play, None),
            Err(RegisterError::IdentityMismatch { .. })
        ));

        // exe 不匹配：拒绝终止。
        assert!(matches!(
            registry.terminate_owned(pid, Some(Path::new(r"C:\Windows\notepad.exe"))),
            Err(TerminateError::ExpectedExeMismatch { .. })
        ));

        // 真终止：Killed 并注销（bounded wait 由实现保证）。
        assert_eq!(
            registry.terminate_owned(pid, None),
            Ok(TerminateOutcome::Killed)
        );
        assert!(registry.lookup(pid).is_none());
        let _ = child.wait();
        assert!(!registry.owned_alive(pid), "退出后 owned_alive 必须 false");
    }

    // ---- Linux /proc 真机冒烟（只 spawn `/bin/sh -c "sleep 30"`，不碰光驱）----

    #[cfg(target_os = "linux")]
    #[test]
    fn real_linux_proc_backend_captures_verifies_and_terminates_live_child() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("测试环境应能启动 /bin/sh（仅 sleep，不访问光驱）");
        let pid = child.id();
        // 生产构造必须路由到 LinuxProcBackend（而不是 Stub）。
        let registry = ChildRegistry::new();
        let registered = registry
            .register_spawned(
                pid,
                Some('0'),
                ChildKind::Play,
                Some("real-linux-test".to_string()),
            )
            .expect("刚 spawn 的进程必须能被 /proc 身份复核注册");
        assert_eq!(registered.key.pid, pid);
        assert!(
            registered.key.exe.is_absolute(),
            "Linux 映像路径必须是绝对路径：{}",
            registered.key.exe.display()
        );
        assert!(registry.owned_alive(pid));

        // PID 复用防线：启动 tick 身份 +1s 的伪造 key 必须被拒绝。
        let mut forged = registered.key.clone();
        forged.created_at += Duration::from_secs(1);
        assert!(matches!(
            registry.register(pid, forged, Some('0'), ChildKind::Play, None),
            Err(RegisterError::IdentityMismatch { .. })
        ));

        // 期望 exe 不匹配：拒绝终止，且进程仍存活。
        assert!(matches!(
            registry.terminate_owned(pid, Some(Path::new("/bin/not-the-same-sh"))),
            Err(TerminateError::ExpectedExeMismatch { .. })
        ));
        assert!(registry.owned_alive(pid));

        // 真终止：SIGTERM → 有界轮询 → 确认退出并注销。
        assert_eq!(
            registry.terminate_owned(pid, None),
            Ok(TerminateOutcome::Killed)
        );
        assert!(registry.lookup(pid).is_none());
        let _ = child.wait();
        assert!(!registry.owned_alive(pid), "退出后 owned_alive 必须 false");
        assert!(
            !Path::new(&format!("/proc/{pid}/stat")).exists(),
            "确认退出后 /proc/{pid}/stat 必须消失"
        );
    }
}
