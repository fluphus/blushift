//! mpv 子进程生命周期管理。
//!
//! 职责（`mpv_ctl` 的进程侧）：
//! - 以**独立进程**启动 `mpv.exe`（GPL 边界：只调用命令行，不链接/不注入）；
//! - 命名管道名随机化（IPC 无鉴权，管道名不能可预测，也不得外泄给不可信方）；
//! - `JAVA_HOME` / `LIBBLURAY_CP` / `LIBAACS_PATH` 等环境变量**只注入子进程**，不污染本进程；
//! - stdout/stderr 后台线程读入环形缓冲（最近 N 行，供日志/诊断/崩溃归因）；
//! - 管道就绪轮询（带超时；进程提前退出时快速失败并附 stderr 尾巴）；
//! - 退出监控线程 + 退出回调；`wait_timeout` / `kill` / `Drop` 兜底，避免 orphan；
//! - Windows Job Object 兜底（raw `kernel32` FFI，不新增依赖）：**spawn 之前**创建并配置
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的匿名 Job，spawn 成功后只 `assign` 一次；
//!   `MpvProcess` 持有句柄，`Drop` 在强杀并等待 `mpv.exe` 回收**之后**、回收日志读线程
//!   **之前**关闭 Job —— 既能在宿主被强杀（`Drop` 不执行）时由内核终止余下进程，也能在
//!   常规析构时终止仍持有 stdout/stderr 写端的子孙进程，让读线程干净 join 而不是空等/detach。
//!   Job 创建失败在 spawn 前降级；assign 失败降级（child 已早退时静默，见 `job_object::bind`）；
//!   32 位 Windows 构建不启用。
//! - **Unix / Linux 等价兜底**：`pre_exec` 中 `setpgid(0, 0)` 建立独立进程组，Linux 额外
//!   `prctl(PR_SET_PDEATHSIG, SIGTERM)`；`UnixProcessGroup` 在终止/`Drop` 时
//!   `kill(-pgid, SIGKILL)`，宿主崩溃时内核按 PDEATHSIG 终止 mpv，零孤儿进程。

use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use super::ipc::IpcEndpoint;
use super::{MpvError, MpvResult};

/// 默认保留的 mpv 日志行数（`--log-file` 之外的轻量诊断缓冲）。
pub const DEFAULT_LOG_CAPACITY: usize = 200;
/// 轮询命名管道就绪的间隔。
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// 退出监控线程的轮询间隔。
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Windows `CREATE_NO_WINDOW`：mpv.exe 是控制台子系统程序，不隐藏会闪一个黑窗。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 日志单行上限：超长行（如坏盘状态行没有换行）截断并丢弃到下一个换行，避免 OOM。
const MAX_LOG_LINE_BYTES: usize = 64 * 1024;
/// 启动早退时等待日志线程排空的上限（快速崩溃时 stdout/stderr 可能尚未写完缓冲）。
const EARLY_EXIT_LOG_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);
/// `Drop` 首次强杀后的等待上限。
const DROP_KILL_WAIT: Duration = Duration::from_secs(1);
/// `Drop` 回收后台线程的总预算；超时则 detach（析构路径不得永久阻塞）。
const DROP_THREAD_GRACE: Duration = Duration::from_millis(200);
/// `kill_and_wait` 声明“强杀无效（`UNRESPONSIVE`）”所需的最小等待预算。
///
/// 零/极短超时只代表调用方“没耐心探测”，不能据此把进程永久标记为不可回收
/// （否则后续 `quit()`/`Drop()` 会跳过回收等待、遗留 `mpv.exe`）。
const MIN_UNRESPONSIVE_WAIT: Duration = Duration::from_millis(100);
/// `extra_args` 中禁止出现的 IPC 管道参数（会覆盖本模块生成的随机管道）。
const RESERVED_IPC_OPTIONS: [&str; 2] = ["input-ipc-server", "input-ipc-client"];

/// Unix：为 mpv 建立**独立进程组**并（Linux）绑定父进程死亡信号。
///
/// 为什么在 `pre_exec` 里做：
/// - `setpgid(0, 0)` 让子进程成为新进程组组长（pgid == child pid），`Drop`/强杀时可用
///   `kill(-pgid, SIGKILL)` 一次回收 mpv 及其派生的脚本/辅助子进程（Windows Job Object 的
///   Unix 等价物）；
/// - Linux `prctl(PR_SET_PDEATHSIG, SIGTERM)`：宿主进程被强杀/崩溃、`Drop` 不执行时，内核
///   在父进程死亡时给 mpv 发 `SIGTERM`，避免孤儿播放器继续占用光驱；
/// - fork 后、exec 前只调用 async-signal-safe 的系统调用；若父进程在 fork 与 prctl 之间
///   已死亡，`getppid()` 不再等于捕获的父 pid，直接 `_exit(1)`（PDEATHSIG 不会补发）。
///
/// 非 Linux Unix 只做进程组（macOS 等没有 `prctl`）；Windows 由 Job Object 负责。
#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    #[cfg(target_os = "linux")]
    use std::ffi::c_ulong;
    use std::io;
    use std::os::unix::process::CommandExt;

    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    #[cfg(target_os = "linux")]
    unsafe extern "C" {
        fn _exit(status: i32) -> !;
        fn prctl(option: i32, arg2: c_ulong, arg3: c_ulong, arg4: c_ulong, arg5: c_ulong) -> i32;
        fn getppid() -> i32;
    }

    /// 子进程自建进程组。
    const SETPGID: i32 = 0;
    /// `PR_SET_PDEATHSIG`（`linux/prctl.h`）。
    #[cfg(target_os = "linux")]
    const PR_SET_PDEATHSIG: i32 = 1;
    /// 父进程死亡时发送 `SIGTERM`（与 Windows `KILL_ON_JOB_CLOSE` 的「优雅优先」对齐）。
    #[cfg(target_os = "linux")]
    const SIGTERM: i32 = 15;

    #[cfg(target_os = "linux")]
    let parent_pid = std::process::id() as i32;
    // SAFETY: 闭包在 fork 之后的子进程里运行，只调用异步信号安全的内核系统调用；
    // 不分配内存、不持锁、不访问父进程的可变状态。
    unsafe {
        command.pre_exec(move || {
            if setpgid(0, SETPGID) != 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                if prctl(PR_SET_PDEATHSIG, SIGTERM as c_ulong, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if getppid() != parent_pid {
                    // 父进程已死：PDEATHSIG 不会补发；立即退出，避免 exec 成孤儿 mpv。
                    _exit(1);
                }
            }
            Ok(())
        });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // 业务上不应中毒；中毒时取回数据继续（避免一次 panic 让后续状态查询全部不可用）。
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// 计算截止时刻：`Instant` 与 `Duration` 相加溢出（如 `Duration::MAX`）时返回 `None`，
/// 语义为“永不超时”——绝不 panic（release `panic = "abort"` 下会直接中止整个应用）。
fn deadline_after(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

/// 是否已到截止时刻；`None`（无法与 `Instant` 相加的超大超时）视为永不超时。
fn deadline_reached(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// 进程退出回调（在退出监控线程/等待路径中调用一次，参数为 exit code）。
pub type ExitCallback = Box<dyn FnOnce(Option<i32>) + Send + 'static>;

/// 日志来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStream {
    Stdout,
    Stderr,
}

impl LogStream {
    fn prefix(self) -> &'static str {
        match self {
            LogStream::Stdout => "out",
            LogStream::Stderr => "err",
        }
    }
}

/// 一行 mpv 输出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub stream: LogStream,
    pub text: String,
}

/// 环形日志缓冲：容量满后丢弃最旧的行，只保留最近 N 行。
#[derive(Debug)]
pub struct LogBuffer {
    capacity: usize,
    lines: VecDeque<LogLine>,
    dropped: u64,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            lines: VecDeque::new(),
            dropped: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// 被环形缓冲丢弃的行数（诊断时可判断日志是否被截断）。
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn push(&mut self, stream: LogStream, text: impl Into<String>) {
        if self.lines.len() >= self.capacity {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(LogLine {
            stream,
            text: text.into(),
        });
    }

    pub fn snapshot(&self) -> Vec<LogLine> {
        self.lines.iter().cloned().collect()
    }

    /// `[out] ...` / `[err] ...` 形式的行（接 Tauri 日志/诊断面板）。
    pub fn formatted(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|line| format!("[{}] {}", line.stream.prefix(), line.text))
            .collect()
    }

    pub fn text(&self) -> String {
        self.formatted().join("\n")
    }

    pub fn tail(&self, n: usize, stream: Option<LogStream>) -> Vec<String> {
        self.lines
            .iter()
            .filter(|line| stream.is_none_or(|want| want == line.stream))
            .rev()
            .take(n)
            .map(|line| format!("[{}] {}", line.stream.prefix(), line.text))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

/// 启动参数。
#[derive(Debug, Clone)]
pub struct SpawnOptions {
    /// 环形日志缓冲容量（行）。
    pub log_capacity: usize,
    /// 子进程工作目录（`None` = 继承宿主进程 cwd）。
    ///
    /// R110：抽帧会话把 cwd 固定到 mpv.exe 目录，使 `libmmbd64.dll`/`libmakemkv64.dll`
    /// 等裸名 `LoadLibrary` 回退与「从 mpv 目录启动」一致，不依赖宿主进程 cwd。
    pub current_dir: Option<PathBuf>,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            log_capacity: DEFAULT_LOG_CAPACITY,
            current_dir: None,
        }
    }
}

impl SpawnOptions {
    /// 指定子进程工作目录（链式调用）。
    pub fn with_current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(dir.into());
        self
    }
}

/// `MpvProcess::spawn` 的固定基础参数（顺序固定，便于 --list-options 对照）。
///
/// 注意：`--vo=gpu-next --gpu-api=d3d11` 是 Windows 产品默认（D3D11 / HDR / DV P7 需要）；
/// 无显示环境测试时可追加 `--vo=null` 覆盖（CLI 后者覆盖前者）。
///
/// Linux L1：平台化为 `--gpu-api=opengl`（mpv 在 Linux 的 gpu/gpu-next 后端；HDR/DV 行为与
/// Windows 不同，**不承诺**对等）。参数个数保持 8 个，便于现有测试与 UI 展示一致。
pub fn base_args(ipc_path: &str) -> Vec<String> {
    let mut args = vec![
        "--config=no".to_string(),
        "--idle=yes".to_string(),
        "--keep-open=yes".to_string(),
        "--no-input-terminal".to_string(),
        "--vo=gpu-next".to_string(),
    ];
    if cfg!(windows) {
        args.push("--gpu-api=d3d11".to_string());
    } else {
        // Linux/macOS：mpv 的 OpenGL 后端（Wayland/X11 均可）；Vulkan 可后续按用户设置覆盖。
        args.push("--gpu-api=opengl".to_string());
    }
    args.push("--hwdec=auto-safe".to_string());
    args.push(format!("--input-ipc-server={ipc_path}"));
    args
}

/// IPC 端点字符串（Windows 命名管道 `/` Unix domain socket 路径）。
///
/// - Windows：`\\.\pipe\<name>`；
/// - Unix：优先 `$XDG_RUNTIME_DIR/blushift-<name>.sock`（0700 私有目录）；`XDG_RUNTIME_DIR`
///   未设置/非绝对路径时退回系统临时目录并打印一次 warning（安全边界降级：无私有目录隔离，
///   但名字仍是 OS 随机播种的高熵 `blushift-<random>`，不属于可预测路径）。
pub fn pipe_path_for_name(name: &str) -> String {
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\{name}")
    }
    #[cfg(unix)]
    {
        let paths = crate::platform::paths::PlatformPaths::from_process();
        match paths.ipc_endpoint_with_fallback(name) {
            Some((endpoint, used_fallback)) => {
                if used_fallback {
                    eprintln!(
                        "[mpv][warn] XDG_RUNTIME_DIR 未设置/非绝对路径：mpv IPC socket 落到临时目录 \
                         {endpoint}（无私有目录隔离；建议在桌面会话中运行）"
                    );
                }
                endpoint
            }
            None => format!("/tmp/blushift-{name}.sock"),
        }
    }
    #[cfg(all(not(windows), not(unix)))]
    {
        format!("/tmp/blushift-{name}.sock")
    }
}

/// 拒绝 `extra_args` 覆盖 IPC 管道参数。
///
/// mpv CLI 是“后者覆盖前者”：若允许 `--input-ipc-server=` / `--input-ipc-client=` 出现在
/// 追加参数里，会劫持本模块生成的随机管道（连接超时）或把无鉴权 IPC 暴露到可预测路径。
///
/// 校验前按 mpv 的选项名解析规则规范化（见 [`canonical_option_name`]）：
/// - 仅校验以 `-` 开头的参数（URL/文件/`-` 标准输入等位置参数放行，避免误拒）；
/// - `--opt=value` / `--opt value` / 大小写变体均覆盖；
/// - `_` 与 `-` 等价（`--input_ipc_server=...` 不能绕过）；
/// - flag 选项的 `no-` 否定前缀被剥离（`--no-input-ipc-server` 不能绕过）；
/// - mpv 的 `--` 之后是位置参数，不再校验——**除非**它可能是上一项的值。
///
/// `--` 的歧义（回归 Major）：mpv 兼容 `-title` / `--title` 这类**不带 `=` 的选项会把
/// 下一个 argv 当作自己的值**，因此 `["-title", "--", "--input-ipc-server=..."]` 中的
/// `--` 会被 `-title` 消费，第 3 项仍按选项解析。若把该 `--` 当成选项终止符，第 3 项就被
/// 放行并劫持 IPC 管道。这里只在**上一项不可能是“消费下一个 argv 的选项”**时才把 `--`
/// 视为终止符；否则保守地继续校验后续参数（宁可误拒普通位置参数，也不放行 IPC 覆盖）。
fn reject_reserved_ipc_args(extra_args: &[String]) -> MpvResult<()> {
    let mut options_ended = false;
    let mut previous: Option<&str> = None;
    for arg in extra_args {
        if options_ended {
            continue;
        }
        if arg == "--" {
            // 上一项是“可能消费下一个 argv 的选项”时，`--` 可能是它的值而非终止符，
            // 不能借它关闭后续校验（见函数文档的 Major 回归说明）。
            if !previous.is_some_and(may_consume_next_arg) {
                options_ended = true;
            }
            previous = Some(arg.as_str());
            continue;
        }
        // 只有选项（以 `-` 开头）才可能影响 IPC 管道；位置参数一律放行。
        if !arg.starts_with('-') {
            previous = Some(arg.as_str());
            continue;
        }
        let canonical = canonical_option_name(arg);
        if RESERVED_IPC_OPTIONS.contains(&canonical.as_str()) {
            return Err(MpvError::InvalidArgument(format!(
                "extra_args 不允许覆盖 `--{canonical}`（IPC 管道参数由 mpv 模块独占管理）"
            )));
        }
        previous = Some(arg.as_str());
    }
    Ok(())
}

/// 该 token 是否可能消费**紧邻的下一个 argv** 作为其选项值。
///
/// 触发条件（保守）：以 `-` 开头、不是位置参数 `-`、不是终止符 `--`、且自身不含
/// `=`（`--opt=value` 形式自带值，不会再消费下一个 argv）。mpv 同时接受
/// `-opt value`（MPlayer 兼容）与 `--opt value`，故单/双破折号都纳入。
fn may_consume_next_arg(arg: &str) -> bool {
    arg.starts_with('-') && arg != "-" && arg != "--" && !arg.contains('=')
}

/// 把 mpv CLI 选项名规范化为保留集合使用的小写 `-` 分隔形式（已剥离 `no-` 否定前缀）。
///
/// 对齐 mpv `m_option` 的解析规则：`--`/`-` 前导、`=` 前的选项名、`_` 归一化为 `-`、
/// 大小写不敏感；flag 选项支持 `--no-<opt>` 否定。非选项参数（不以 `-` 开头）不参与校验，
/// 由调用方过滤。
fn canonical_option_name(arg: &str) -> String {
    let name = arg
        .trim_start_matches('-')
        .split('=')
        .next()
        .unwrap_or_default();
    let normalized = name.replace('_', "-").to_ascii_lowercase();
    normalized
        .strip_prefix("no-")
        .unwrap_or(normalized.as_str())
        .to_string()
}

/// 生成随机且本次进程内唯一的管道名。
///
/// 不引入 `rand`：用 `RandomState`（每个实例由 OS 随机播种）+ 时间戳 + 进程号 + 原子序号。
fn random_pipe_name() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(seq);
    hasher.write_u32(std::process::id());
    if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.write_u128(now.as_nanos());
    }
    format!("blushift-{:016x}-{:04x}", hasher.finish(), seq & 0xffff)
}

/// 子进程终止状态（与“进程是否已退出”分离）。
///
/// 旧实现用单个 `termination_requested: AtomicBool` 同时表示“已请求强杀”和“强杀无效”，
/// 由此产生两个竞态：
/// - `request_kill()` 在 `kill_child()` **之前**置位 ⇒ `TerminateProcess` 尚未下发时，
///   并发 [`MpvController::quit`](super::MpvController::quit) 就因“已请求终止”提前返回；
/// - `kill()` 已置位 ⇒ `Drop` 跳过回收等待（`TerminateProcess` 异步生效），
///   进程尚未退出就返回并 detach 后台线程。
///
/// 现在用显式状态机区分，且**状态迁移与 `kill_child()` 在同一把 `child` 锁内完成**
/// （见 [`ProcessShared::request_kill`]）：外部观察到 `KILL_ISSUED` 时强杀一定已下发，
/// 不存在“已置位、尚未强杀”的抢占窗口。
/// - [`TerminationState::RUNNING`]：未发起强杀；
/// - [`TerminationState::KILL_ISSUED`]：`kill_child()` 已下发（**不代表进程已退出**）；
/// - [`TerminationState::UNRESPONSIVE`]：强杀 + 有实际等待预算的超时后仍未退出（Windows 上
///   可能卡在内核态 IRP），后续调用方不再重复长等。
///
/// 进程是否真正退出只由 [`ProcessShared::exit`]（`stored_exit`）判定。
struct TerminationState(AtomicU8);

impl TerminationState {
    const RUNNING: u8 = 0;
    const KILL_ISSUED: u8 = 1;
    const UNRESPONSIVE: u8 = 2;

    fn new() -> Self {
        Self(AtomicU8::new(Self::RUNNING))
    }

    /// `RUNNING` → `KILL_ISSUED`。调用方必须**已下发** `TerminateProcess`（且持有
    /// `child` 锁），保证该状态对外可见时强杀一定已发出；已处于其它状态时保持原值
    /// （不把 `UNRESPONSIVE` 终态降级）。
    fn mark_kill_issued(&self) {
        let _ = self.0.compare_exchange(
            Self::RUNNING,
            Self::KILL_ISSUED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// 是否已发起强杀（不代表进程已退出）。
    fn is_kill_issued(&self) -> bool {
        self.0.load(Ordering::Acquire) != Self::RUNNING
    }

    /// `KILL_ISSUED` → `UNRESPONSIVE`：必须先有强杀尝试；返回是否首次标记。
    fn mark_unresponsive(&self) -> bool {
        self.0
            .compare_exchange(
                Self::KILL_ISSUED,
                Self::UNRESPONSIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn is_unresponsive(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::UNRESPONSIVE
    }
}

/// Windows Job Object 兜底：宿主进程被强杀/崩溃（`Drop` 不执行）时，由内核在最后一个
/// Job 句柄关闭时终止 Job 内全部进程，避免 `mpv.exe`（及其派生的脚本/辅助子进程）成为孤儿。
///
/// 设计要点（R42 按审查修正）：
/// - 纯 raw `kernel32` FFI，不新增 `windows` crate 依赖（与 `scsi`/`ipc` 模块一致）；
/// - 匿名 Job（`lpName = NULL`：命名 Job 可被同机进程打开/干扰）+ 默认安全属性（句柄不可
///   继承，mpv 不会继承 Job 句柄而破坏 `KILL_ON_JOB_CLOSE` 语义）+ `JOB_OBJECT_LIMIT_
///   KILL_ON_JOB_CLOSE`；
/// - **Job 创建/配置在 `command.spawn()` 之前完成**（spawn 失败时关闭空 Job 无副作用），
///   spawn 之后只做一次 [`JobObject::assign`]：避免在子进程已运行的临界窗口里再做两次
///   内核创建/配置调用，缩小“已启动、未绑定”竞态窗口（`std::process::Command` 不暴露
///   `CREATE_SUSPENDED`，无法彻底消除该窗口）；
/// - 只用普通用户权限（Job Object 无需管理员）；
/// - 创建失败在 spawn 前即降级；assign 失败降级。若 child 在绑定前已极速退出（参数错误/
///   缺 DLL/quick_exit_command），`AssignProcessToJobObject` 会返回 `ERROR_ACCESS_DENIED`，
///   这是正常竞态而非 Job 不可用 → 静默降级，不打误导性告警（见 [`bind`]）。
///
/// 仅 Windows x64（项目部署目标）：`JOBOBJECT_EXTENDED_LIMIT_INFORMATION` 布局与指针
/// 宽度相关，32 位构建不推断未验证的 ABI，直接降级；非 Windows 构建为空实现。
#[cfg(all(windows, target_pointer_width = "64"))]
mod job_object {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    /// Win32 `HANDLE`（不透明内核表值，指针宽度）。
    ///
    /// 存 `isize` 而非 `*mut c_void`：句柄不是可解引用的内存指针，整数表示可让
    /// `MpvProcess` 保持自动 `Send + Sync`（`MpvController` 有编译期断言），无需
    /// `unsafe impl Send`；句柄本身可跨线程使用/关闭。`0` 表示“无句柄/已关闭”。
    type Handle = isize;

    /// `ERROR_INVALID_HANDLE`（Win32 错误码 6）：[`JobObject::assign`] 对已关闭句柄返回。
    pub(super) const ERROR_INVALID_HANDLE: u32 = 6;

    /// `JOBOBJECTINFOCLASS::JobObjectExtendedLimitInformation`。
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    /// 关闭 Job 最后一个句柄时终止 Job 内全部进程（`JOB_OBJECT_LIMIT_*` 位）。
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    /// `JOBOBJECT_BASIC_LIMIT_INFORMATION`（x64 布局）。
    ///
    /// 不派生 `Default`：该结构在 x64 上有两处 4 字节对齐填充空洞（偏移 20..24、
    /// 44..48），`Default` 不会写入 padding，随后整块跨 FFI 传给内核等于把未初始化栈
    /// 字节传给内核。本模块统一用 `std::mem::zeroed()` 构造（全零位模式合法，padding
    /// 一并清零，符合 Win32 `ZeroMemory` 惯例）。
    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    /// `IO_COUNTERS`（x64 布局：6 × u64）。
    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`（`SetInformationJobObject` 入参）。
    ///
    /// 与 [`BasicLimitInformation`] 相同：含对齐填充，构造时用 `std::mem::zeroed()`
    /// 整体清零，不得用 `Default` 后把未初始化 padding 传给内核。
    #[repr(C)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    // 布局编译期校验：x64 上 Win32 结构为 64 + 48 + 4×8 = 144 字节、8 字节对齐。
    // 字段顺序/宽度写错会让 `SetInformationJobObject` 读到错误内存，宁可编译失败。
    const _: () = assert!(std::mem::size_of::<ExtendedLimitInformation>() == 144);
    const _: () = assert!(std::mem::align_of::<ExtendedLimitInformation>() == 8);
    // 关键字段偏移校验（含编译器实际填充布局）：`limit_flags`@16、`io_info`@64、
    // `process_memory_limit`@112，与 Windows SDK `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`
    // 的 x64 布局逐字段一致。
    const _: () = assert!(std::mem::offset_of!(BasicLimitInformation, limit_flags) == 16);
    const _: () = assert!(std::mem::offset_of!(ExtendedLimitInformation, io_info) == 64);
    const _: () =
        assert!(std::mem::offset_of!(ExtendedLimitInformation, process_memory_limit) == 112);

    // 最小 Win32 FFI（`kernel32`）：Job Object 四个 API + `GetLastError`。
    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// 创建匿名 Job（`lpName = NULL`，默认安全属性 → 句柄不可继承）；失败返回 `NULL`。
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        /// 设置 Job 限制；成功返回非 0。
        fn SetInformationJobObject(
            job: *mut c_void,
            information_class: i32,
            information: *const c_void,
            information_length: u32,
        ) -> i32;
        /// 把进程加入 Job；需要进程句柄的 `PROCESS_SET_QUOTA | PROCESS_TERMINATE` 权限
        /// （std 的 `Child` 句柄来自 `CreateProcessW`，默认全权限，满足要求）。
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        /// 关闭句柄；关闭 Job 的最后一个句柄会触发 `KILL_ON_JOB_CLOSE`。
        fn CloseHandle(object: *mut c_void) -> i32;
        /// 取当前线程最近一次 Win32 错误码。
        fn GetLastError() -> u32;
    }

    /// 匿名 Job Object 句柄的所有者（`Drop` 关闭，重复关闭幂等）。
    ///
    /// `MpvProcess` 在 spawn **之前**创建它，spawn 后 `assign` 一次；析构时在强杀并等待
    /// `mpv.exe` 回收**之后**、回收日志读线程**之前**关闭。`TerminateProcess` 只终止
    /// `mpv.exe` 本身，Job 真正额外兜底的是它派生的**子孙进程**（脚本/辅助进程可能继承
    /// 并持有 stdout/stderr 写端）；关 Job 会让内核终止它们、管道写端随之关闭。
    ///
    /// 语义修正（R42）：若 mpv 卡在**不可取消的内核 IRP** 上，Job 终止同样可能被阻塞，
    /// 此时仍按有界预算 detach 线程；持有 `Child` 句柄本身并不阻止进程退出，它不是
    /// “关 Job 才能回收”的原因。
    pub(super) struct JobObject {
        handle: Handle,
    }

    impl JobObject {
        /// 创建匿名 Job 并设置 `KILL_ON_JOB_CLOSE`；任一步失败返回 Win32 错误码。
        pub(super) fn create() -> Result<Self, u32> {
            // SAFETY: 参数均为空（匿名 Job、默认安全属性、非继承）；`CreateJobObjectW`
            // 不访问 Rust 栈上数据，失败返回空指针。
            let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if raw.is_null() {
                // SAFETY: 紧跟在失败的 CreateJobObjectW 之后，取到本次调用的错误码。
                return Err(unsafe { GetLastError() });
            }
            let job = Self {
                handle: raw as Handle,
            };
            // SAFETY: `ExtendedLimitInformation` 仅由整数/`usize` 字段构成，是
            // `#[repr(C)]` 的 POD，全零位模式合法；显式 `zeroed()` 同时清零字段间的
            // 对齐填充（偏移 20..24、44..48），不把未初始化栈字节跨 FFI 传给内核
            // （Win32 `ZeroMemory` 惯例，也避免 sanitizer 报未初始化读取）。
            let mut information: ExtendedLimitInformation = unsafe { std::mem::zeroed() };
            information.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let length = std::mem::size_of::<ExtendedLimitInformation>() as u32;
            // SAFETY: `information` 是布局经编译期校验的 JOBOBJECT_EXTENDED_LIMIT_
            // INFORMATION，`length` 为其字节数，指针在调用期间有效；job.handle 来自刚
            // 成功的 CreateJobObjectW 且由本类型独占持有。
            let ok = unsafe {
                SetInformationJobObject(
                    job.handle as *mut c_void,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    std::ptr::from_ref(&information).cast(),
                    length,
                )
            };
            if ok == 0 {
                // SAFETY: 紧跟在失败的 SetInformationJobObject 之后（job 在返回前 Drop，
                // 关闭刚创建的句柄）。
                return Err(unsafe { GetLastError() });
            }
            Ok(job)
        }

        /// 把 `child` 加入 Job；成功后 child 及其后续子进程都受 Job 约束。
        ///
        /// 已关闭（`handle == 0`）的 Job 会被直接拒绝（[`ERROR_INVALID_HANDLE`]），
        /// 不向 Win32 传空句柄（`close()` 置 0 后对象仍可能存活，例如测试注入）。
        pub(super) fn assign(&self, child: &Child) -> Result<(), u32> {
            if self.handle == 0 {
                return Err(ERROR_INVALID_HANDLE);
            }
            let process = child.as_raw_handle();
            // SAFETY: job 句柄由 self 独占持有且未关闭（上一行已排除 0）；`process` 是
            // std 持有的 CreateProcessW 进程句柄（全权限），调用期间 child 存活。
            let ok = unsafe { AssignProcessToJobObject(self.handle as *mut c_void, process) };
            if ok == 0 {
                // SAFETY: 紧跟在失败的 AssignProcessToJobObject 之后。
                Err(unsafe { GetLastError() })
            } else {
                Ok(())
            }
        }

        /// 关闭句柄（幂等）：句柄先取出置 0，重复调用是空操作；`Drop` 自动调用。
        pub(super) fn close(&mut self) {
            let handle = std::mem::replace(&mut self.handle, 0);
            if handle == 0 {
                return;
            }
            // SAFETY: handle 来自成功的 CreateJobObjectW，归本类型独占所有；取出后
            // 已置 0，保证只 CloseHandle 一次。
            unsafe {
                CloseHandle(handle as *mut c_void);
            }
        }

        /// 句柄是否已关闭（测试：重复 close/Drop 幂等断言）。
        #[cfg(test)]
        pub(super) fn is_closed(&self) -> bool {
            self.handle == 0
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            self.close();
        }
    }

    /// 创建并配置匿名 Job（`KILL_ON_JOB_CLOSE`）；**在 `command.spawn()` 之前调用**。
    ///
    /// spawn 失败时调用方丢弃这个空 Job（关句柄无副作用）；创建失败只降级，不影响播放。
    pub(super) fn prepare() -> Result<JobObject, u32> {
        JobObject::create()
    }

    /// 创建阶段失败后的降级告警（错误码来自 [`prepare`]）。
    ///
    /// 注意：此时尚未 spawn，告警只说明孤儿兜底不可用；播放照常进行。
    pub(super) fn warn_prepare_failed(win32: u32) {
        warn_degraded(format_args!("创建 Job Object 失败（Win32 错误码 {win32}）"));
    }

    /// spawn 成功后把已创建的 Job 绑定到 `child`（**只调用一次**），失败降级。
    ///
    /// `prepared = None` 表示创建阶段已降级（已告警），直接返回 `None`。
    /// assign 失败时区分两种情形（回归 Major：早退进程不应触发误导性降级告警）：
    /// - child 在绑定前已经退出（`try_wait() == Ok(Some(_))`，如参数错误/缺 DLL 后极速
    ///   退出）：`ERROR_ACCESS_DENIED` 是正常竞态，Job 功能本身可用 → 静默降级；
    /// - child 仍在运行：说明 Job 分配真的不可用（如受父进程老式 Job 限制），告警降级。
    pub(super) fn bind(prepared: Option<JobObject>, child: &mut Child) -> Option<JobObject> {
        let job = prepared?;
        match job.assign(child) {
            Ok(()) => Some(job),
            Err(win32) => {
                if assign_failure_needs_warning(child) {
                    warn_degraded(format_args!(
                        "把 mpv 子进程加入 Job Object 失败（Win32 错误码 {win32}）"
                    ));
                }
                // job 在本函数返回时 Drop → 关闭句柄；未关联任何进程，无副作用。
                None
            }
        }
    }

    /// assign 失败后是否需要降级告警：child 在绑定前已退出时属于早退竞态，静默降级。
    ///
    /// `try_wait` 出错（句柄不可用等）时保守告警。
    pub(super) fn assign_failure_needs_warning(child: &mut Child) -> bool {
        !matches!(child.try_wait(), Ok(Some(_)))
    }

    /// 降级告警（每个 mpv 进程最多一次，噪点可控）：只影响孤儿兜底，不影响播放。
    fn warn_degraded(reason: impl std::fmt::Display) {
        eprintln!(
            "[mpv][warn] {reason}；降级为无 Job Object 模式（宿主被强杀时 mpv 可能残留孤儿，其余行为不变）"
        );
    }
}

/// 32 位 Windows 构建：不启用 Job Object（空实现，始终降级）。
///
/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` 布局与指针宽度相关，项目部署目标是 Win10/11
/// x64；不为未验证的 32 位 ABI 猜测布局（猜错会让 `SetInformationJobObject`
/// 读到错误内存），直接走降级路径。
#[cfg(windows)]
#[cfg(not(target_pointer_width = "64"))]
mod job_object {
    use std::process::Child;

    /// 占位类型（永不构造）。
    pub(super) struct JobObject;

    /// 32 位构建不启用 Job：创建恒失败（`u32::MAX` 哨兵不会拼进告警文案）。
    pub(super) fn prepare() -> Result<JobObject, u32> {
        Err(u32::MAX)
    }

    /// 32 位构建的降级告警（固定文案，不使用错误码）。
    pub(super) fn warn_prepare_failed(_win32: u32) {
        eprintln!("[mpv][warn] 32 位构建不支持 Windows Job Object 兜底；降级为无 Job Object 模式");
    }

    /// 32 位构建恒无 Job（`prepare` 恒失败，`prepared` 恒为 `None`）。
    pub(super) fn bind(_prepared: Option<JobObject>, _child: &mut Child) -> Option<JobObject> {
        None
    }
}

/// Unix 构建：真实 `UnixProcessGroup`（Windows Job Object 的等价物）。
///
/// 子进程在 `pre_exec` 里 `setpgid(0, 0)` 成为新进程组组长（pgid == child pid）；本类型在
/// `Drop`（以及显式 [`UnixProcessGroup::terminate`]）里执行 `kill(-pgid, SIGKILL)`，一次
/// 回收 mpv 及其派生的脚本/辅助子进程。只在内核确认 pgid > 0 时发信号，不阻塞、不等待。
#[cfg(unix)]
mod job_object {
    use std::process::Child;

    unsafe extern "C" {
        /// 发送信号；负 pid 表示进程组。
        fn kill(pid: i32, signal: i32) -> i32;
    }

    /// `SIGKILL`：进程组兜底强杀。
    const SIGKILL: i32 = 9;

    /// Unix 进程组所有者（`pgid == 0` 表示尚未绑定/已释放）。
    pub(super) struct UnixProcessGroup {
        pgid: i32,
    }

    /// 兼容现有 `job_object::JobObject` 命名的内部别名。
    pub(super) type JobObject = UnixProcessGroup;

    impl UnixProcessGroup {
        /// 强杀整个进程组（幂等；组号取出后置 0，重复调用不会重复发信号）。
        pub(super) fn terminate(&mut self) {
            let pgid = std::mem::replace(&mut self.pgid, 0);
            if pgid <= 0 {
                return;
            }
            // SAFETY: pgid 来自子进程自建进程组（`setpgid(0, 0)` → pgid == child pid）；
            // 负 pid 表示「该进程组」，只影响 mpv 进程树。
            unsafe {
                kill(-pgid, SIGKILL);
            }
        }
    }

    impl Drop for UnixProcessGroup {
        fn drop(&mut self) {
            self.terminate();
        }
    }

    /// Unix 不需要 spawn 前的内核对象：进程组在子进程 `pre_exec` 里创建，这里只返回占位。
    pub(super) fn prepare() -> Result<JobObject, u32> {
        Ok(UnixProcessGroup { pgid: 0 })
    }

    /// Unix 没有创建失败路径（`pre_exec` 失败会让 `spawn` 直接返回错误）。
    pub(super) fn warn_prepare_failed(_error: u32) {}

    /// spawn 成功后绑定 pgid（parent 侧也调用 `setpgid` 会引入竞态，使用子进程 pid 即可：
    /// `setpgid(0, 0)` 已保证 pgid == pid）。
    pub(super) fn bind(prepared: Option<UnixProcessGroup>, child: &mut Child) -> Option<UnixProcessGroup> {
        let mut group = prepared?;
        let pid = child.id();
        if pid == 0 || pid > i32::MAX as u32 {
            return None;
        }
        group.pgid = pid as i32;
        Some(group)
    }
}

/// Job 创建策略（生产固定为 [`job_object::prepare`]；测试注入创建失败/已关闭句柄，
/// 确定性覆盖 spawn 前降级与 assign 失败路径）。
type PrepareJob = fn() -> Result<job_object::JobObject, u32>;

struct ProcessShared {
    child: Mutex<Child>,
    log: Mutex<LogBuffer>,
    pipe_name: String,
    pipe_path: String,
    /// `None` = 尚未观察到退出；`Some(status.code())` = 已退出，code 可能为 None。
    exit: Mutex<Option<Option<i32>>>,
    exit_callbacks: Mutex<Vec<ExitCallback>>,
    /// 退出监控线程停止信号（`Release` 写 / `Acquire` 读配对）。
    stop_watcher: AtomicBool,
    /// 强杀/回收状态机（与“是否已退出”分离，见 [`TerminationState`]）。
    termination: TerminationState,
    /// 后台线程完成标志：`Drop` 只 join 已确认结束的线程，超时则 detach。
    stdout_reader_done: AtomicBool,
    stderr_reader_done: AtomicBool,
    exit_watcher_done: AtomicBool,
}

impl ProcessShared {
    /// 记录退出并**只派发一次**退出回调。可在监控线程 / 等待路径并发调用。
    ///
    /// 回调在锁外调用（不持有 `exit`/`exit_callbacks` 锁），因此回调内查询
    /// `MpvController` 状态/日志不会与 `record_exit` 构成锁环。
    fn record_exit(&self, status: ExitStatus) {
        let first = {
            let mut slot = lock(&self.exit);
            if slot.is_some() {
                false
            } else {
                *slot = Some(status.code());
                true
            }
        };
        if !first {
            return;
        }
        let callbacks: Vec<ExitCallback> = {
            let mut callbacks = lock(&self.exit_callbacks);
            std::mem::take(&mut *callbacks)
        };
        let code = status.code();
        for callback in callbacks {
            callback(code);
        }
    }

    fn stored_exit(&self) -> Option<Option<i32>> {
        *lock(&self.exit)
    }

    fn kill_child(&self) {
        let mut child = lock(&self.child);
        Self::kill_child_locked(&mut child);
    }

    /// 在持有 `child` 锁时下发 `TerminateProcess`（已退出时 `kill` 返回 InvalidInput，忽略）。
    fn kill_child_locked(child: &mut Child) {
        match child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let _ = child.kill();
            }
        }
    }

    /// 请求终止子进程（幂等），返回是否**首次**请求。
    ///
    /// 状态迁移与 `kill_child()` 在**同一把 `child` 锁**内完成：无论返回 `true`（本次下发）
    /// 还是 `false`（其它线程已完成下发），返回时 `TerminateProcess` 一定已经发出，
    /// 不存在“只置位、未强杀”的抢占窗口。返回 `true` 只表示本次下发了强杀，
    /// **不代表进程已退出**；调用方必须继续等待回收。
    fn request_kill(&self) -> bool {
        let mut child = lock(&self.child);
        if self.termination.is_kill_issued() {
            // 其它线程已在 `child` 锁内完成强杀下发（或已确认不可回收）：不再重复 kill。
            return false;
        }
        Self::kill_child_locked(&mut child);
        // `TerminateProcess` 已发出后才对外可见 KILL_ISSUED。
        self.termination.mark_kill_issued();
        true
    }

    /// 是否已发起强杀（不代表已退出；退出判定用 [`ProcessShared::stored_exit`]）。
    fn kill_issued(&self) -> bool {
        self.termination.is_kill_issued()
    }

    /// 强杀是否已被确认无效（`kill_child()` + 有界等待均超时）。
    fn kill_unresponsive(&self) -> bool {
        self.termination.is_unresponsive()
    }

    fn mark_kill_unresponsive(&self) {
        self.termination.mark_unresponsive();
    }

    /// 汇总两条日志流的最后 N 行（`[out]`/`[err]` 前缀，早退诊断用）。
    fn log_tail(&self, n: usize) -> Vec<String> {
        lock(&self.log).tail(n, None)
    }

    /// 等待两个日志读线程结束（EOF/停止），最多 `timeout`；不保证一定排空。
    fn wait_log_drain(&self, timeout: Duration) {
        let deadline = deadline_after(timeout);
        while !(self.stdout_reader_done.load(Ordering::Acquire)
            && self.stderr_reader_done.load(Ordering::Acquire))
        {
            if deadline_reached(deadline) {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

/// [`MpvProcess::wait_timeout`] 的结果：明确区分“已退出（退出码可能不可得）”与“超时仍在运行”。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// 进程已退出；`Option<i32>` 为退出码（被强杀/异常终止时可能为 `None`）。
    Exited(Option<i32>),
    /// 到超时时间进程仍在运行。
    TimedOut,
}

impl WaitOutcome {
    pub fn is_exited(self) -> bool {
        matches!(self, WaitOutcome::Exited(_))
    }

    pub fn exit_code(self) -> Option<i32> {
        match self {
            WaitOutcome::Exited(code) => code,
            WaitOutcome::TimedOut => None,
        }
    }
}

/// 一个已启动的 mpv 子进程。
///
/// 生命周期：
/// 1. [`MpvProcess::spawn`] 启动进程并开始收集日志/退出；
/// 2. [`MpvProcess::connect`] 轮询连接命名管道（返回的 `File` 交给 IPC 层）；
/// 3. 正常退出走 IPC `quit`（上层 `MpvController::quit`），本类型提供
///    [`MpvProcess::wait_timeout`] / [`MpvProcess::kill`] 兜底；
/// 4. `Drop` 时**有界**强杀/回收：先强杀并短等 `mpv.exe` 退出，再关闭 Job 句柄终止
///    仍持有 stdout/stderr 写端的子孙进程，最后有界回收后台线程；任何一步等不到就
///    detach，绝不在析构路径上永久挂起。
pub struct MpvProcess {
    shared: Arc<ProcessShared>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    exit_watcher: Option<JoinHandle<()>>,
    /// Windows Job Object 兜底句柄：spawn **之前**创建、spawn 后 assign 一次；`Drop` 在
    /// 强杀并等待 `mpv.exe` 回收**之后**、回收日志读线程**之前**关闭（`KILL_ON_JOB_CLOSE`
    /// 让内核终止残留子孙进程，管道写端随之关闭）。`None` = 降级模式（Job 创建/分配失败、
    /// child 绑定前已早退、32 位 Windows 或非 Windows 构建）。
    job: Option<job_object::JobObject>,
}

impl MpvProcess {
    /// 以默认参数启动 mpv。`env` 只注入子进程。
    pub fn spawn(
        exe: impl AsRef<Path>,
        extra_args: &[String],
        env: &HashMap<String, String>,
    ) -> MpvResult<Self> {
        Self::spawn_with_options(exe, extra_args, env, SpawnOptions::default())
    }

    pub fn spawn_with_options(
        exe: impl AsRef<Path>,
        extra_args: &[String],
        env: &HashMap<String, String>,
        options: SpawnOptions,
    ) -> MpvResult<Self> {
        // 先校验参数再碰文件系统：`extra_args` 不得覆盖 IPC 管道参数。
        reject_reserved_ipc_args(extra_args)?;
        let exe = exe.as_ref();
        if !exe.is_file() {
            return Err(MpvError::ExeNotFound {
                path: exe.to_path_buf(),
            });
        }

        let pipe_name = random_pipe_name();
        let pipe_path = pipe_path_for_name(&pipe_name);

        let mut command = Command::new(exe);
        // R110：可选固定子进程 cwd（抽帧会话 = mpv 目录；主播放器默认继承宿主 cwd）。
        if let Some(dir) = options.current_dir.as_deref() {
            command.current_dir(dir);
        }
        command.args(base_args(&pipe_path));
        command.args(extra_args);
        // 只对子进程注入（JAVA_HOME / LIBBLURAY_CP / LIBAACS_PATH ...）。
        command.envs(env);
        Self::spawn_command(command, pipe_name, pipe_path, options)
    }

    /// 统一从已配置好的 `Command` 启动子进程并建立共享状态/后台线程。
    ///
    /// 真实 mpv（[`MpvProcess::spawn_with_options`]）与测试替身进程
    /// （[`MpvProcess::spawn_for_test`]）复用同一路径，保证生命周期逻辑一致。
    fn spawn_command(
        command: Command,
        pipe_name: String,
        pipe_path: String,
        options: SpawnOptions,
    ) -> MpvResult<Self> {
        Self::spawn_command_inner(
            command,
            pipe_name,
            pipe_path,
            options,
            true,
            job_object::prepare,
        )
    }

    /// [`MpvProcess::spawn_command`] 的实现；`start_exit_watcher = false` 仅测试使用，
    /// 用于确定性构造“`stored_exit` 尚未被退出监控线程更新”的场景（消除时序 flaky）。
    ///
    /// `prepare_job`：Job 创建策略，**在 spawn 之前调用**（只创建/配置内核 Job，不碰子
    /// 进程）。生产固定 [`job_object::prepare`]；测试可注入创建失败或已关闭句柄，确定性
    /// 覆盖 spawn 前降级与 assign 失败路径。
    fn spawn_command_inner(
        mut command: Command,
        pipe_name: String,
        pipe_path: String,
        options: SpawnOptions,
        start_exit_watcher: bool,
        prepare_job: PrepareJob,
    ) -> MpvResult<Self> {
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        // Unix：子进程自建进程组 +（Linux）PR_SET_PDEATHSIG。必须在 spawn 之前注册。
        #[cfg(unix)]
        configure_process_group(&mut command);

        let program = PathBuf::from(command.get_program());

        // ① **spawn 之前**完成 Job 创建/配置（回归 Major）：子进程尚未运行，不存在
        //    “已启动、未入 Job”的额外窗口；创建失败只降级（告警），不影响播放。
        //    spawn 失败时该空 Job 在返回时 Drop → 关句柄无副作用。
        let prepared_job = match prepare_job() {
            Ok(job) => Some(job),
            Err(win32) => {
                job_object::warn_prepare_failed(win32);
                None
            }
        };

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Err(MpvError::Spawn {
                    exe: program,
                    message: err.to_string(),
                });
            }
        };

        // ② spawn 之后只 assign **一次**（回归 Major）：失败降级；若 child 在绑定前已
        //    极速退出（参数错误/缺 DLL/quick_exit_command），静默降级而不打误导性告警。
        let job = job_object::bind(prepared_job, &mut child);

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let shared = Arc::new(ProcessShared {
            child: Mutex::new(child),
            log: Mutex::new(LogBuffer::new(options.log_capacity)),
            pipe_name,
            pipe_path,
            exit: Mutex::new(None),
            exit_callbacks: Mutex::new(Vec::new()),
            stop_watcher: AtomicBool::new(false),
            termination: TerminationState::new(),
            stdout_reader_done: AtomicBool::new(false),
            stderr_reader_done: AtomicBool::new(false),
            exit_watcher_done: AtomicBool::new(false),
        });

        let stdout_reader = match stdout {
            Some(stdout) => {
                match spawn_log_reader(stdout, LogStream::Stdout, Arc::clone(&shared)) {
                    Ok(handle) => Some(handle),
                    Err(err) => {
                        shared.kill_child();
                        return Err(err);
                    }
                }
            }
            None => None,
        };
        let stderr_reader = match stderr {
            Some(stderr) => {
                match spawn_log_reader(stderr, LogStream::Stderr, Arc::clone(&shared)) {
                    Ok(handle) => Some(handle),
                    Err(err) => {
                        shared.kill_child();
                        return Err(err);
                    }
                }
            }
            None => None,
        };
        let exit_watcher = if start_exit_watcher {
            match spawn_exit_watcher(Arc::clone(&shared)) {
                Ok(handle) => Some(handle),
                Err(err) => {
                    shared.kill_child();
                    return Err(err);
                }
            }
        } else {
            None
        };

        Ok(Self {
            shared,
            stdout_reader,
            stderr_reader,
            exit_watcher,
            job,
        })
    }

    pub fn pipe_name(&self) -> &str {
        &self.shared.pipe_name
    }

    pub fn pipe_path(&self) -> &str {
        &self.shared.pipe_path
    }

    pub fn pid(&self) -> u32 {
        lock(&self.shared.child).id()
    }

    /// 是否启用了进程树兜底（Windows Job Object / Unix 进程组；`false` = 降级模式）。
    /// 诊断与测试用。
    pub fn has_job_object(&self) -> bool {
        self.job.is_some()
    }

    /// 最近 N 行日志（`[out]`/`[err]` 前缀）。
    pub fn logs(&self) -> Vec<String> {
        lock(&self.shared.log).formatted()
    }

    pub fn log_lines(&self) -> Vec<LogLine> {
        lock(&self.shared.log).snapshot()
    }

    pub fn log_text(&self) -> String {
        lock(&self.shared.log).text()
    }

    pub fn log_dropped(&self) -> u64 {
        lock(&self.shared.log).dropped()
    }

    /// 注册退出回调；若进程已退出则立即调用（只触发一次）。
    pub fn on_exit(&self, callback: ExitCallback) {
        {
            let mut callbacks = lock(&self.shared.exit_callbacks);
            // 锁内检查 + 入队，避免与 record_exit 的检查/派发交错导致回调丢失。
            match self.shared.stored_exit() {
                Some(code) => {
                    drop(callbacks);
                    callback(code);
                    return;
                }
                None => callbacks.push(callback),
            }
        }
        // 入队后若恰好退出，record_exit 会取走并调用；这里无需额外处理。
    }

    pub fn has_exited(&self) -> bool {
        self.shared.stored_exit().is_some()
    }

    /// 已观察到的退出码（进程仍在运行时为 `None`）。
    pub fn exit_code(&self) -> Option<i32> {
        self.shared.stored_exit().flatten()
    }

    pub fn is_running(&self) -> bool {
        if self.shared.stored_exit().is_some() {
            return false;
        }
        let status = {
            let mut child = lock(&self.shared.child);
            child.try_wait().ok().flatten()
        };
        match status {
            Some(status) => {
                self.shared.record_exit(status);
                false
            }
            None => true,
        }
    }

    /// 轮询连接 IPC 端点，返回传输句柄（交给 IPC 层）。
    ///
    /// Windows：命名管道 `\\.\pipe\...`；Linux/macOS：Unix domain socket。
    ///
    /// 先尝试连接一次再判超时：`timeout = 0` 时也会尝试一次（而非零次尝试即报超时）。
    /// 超大超时（无法与 `Instant` 相加，如 `Duration::MAX`）按“无限等待”处理，不 panic。
    /// 超时前若 mpv 提前退出（崩溃/缺依赖），快速失败并附 **stdout+stderr** 日志尾巴
    /// （mpv 多数参数/初始化错误打在 stdout，只看 stderr 会得到空尾巴）。
    pub fn connect(&self, timeout: Duration) -> MpvResult<IpcEndpoint> {
        let deadline = deadline_after(timeout);
        loop {
            #[cfg(windows)]
            let attempt = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.shared.pipe_path)
                .map_err(|err| err.to_string());
            #[cfg(unix)]
            let attempt = UnixStream::connect(&self.shared.pipe_path).map_err(|err| err.to_string());
            match attempt {
                Ok(endpoint) => return Ok(endpoint),
                Err(last_error) => {
                    // 进程提前退出（崩溃/缺依赖）：短暂等待日志读线程排空后汇总 out/err 尾巴。
                    // 后台 exit_watcher 是 25ms 轮询，短超时（≤ 轮询间隔）下它可能尚未记录退出；
                    // 这里主动 `try_wait()` 一次（`is_running` 内部会 `record_exit`），避免把
                    // 极速崩溃误报成 PipeConnectTimeout。
                    if self.shared.stored_exit().is_none() {
                        let _ = self.is_running();
                    }
                    if let Some(code) = self.shared.stored_exit() {
                        self.shared.wait_log_drain(EARLY_EXIT_LOG_DRAIN_TIMEOUT);
                        return Err(MpvError::ProcessExited {
                            code,
                            log_tail: self.shared.log_tail(12),
                        });
                    }
                    if deadline_reached(deadline) {
                        return Err(MpvError::PipeConnectTimeout {
                            pipe_path: self.shared.pipe_path.clone(),
                            timeout,
                            last_error,
                        });
                    }
                }
            }
            thread::sleep(CONNECT_POLL_INTERVAL);
        }
    }

    /// 等待进程退出（最多 `timeout`）；明确区分“已退出（退出码可能不可得）”与“超时”。
    ///
    /// 超大超时（无法与 `Instant` 相加，如 `Duration::MAX`）按“无限等待”处理，不 panic。
    pub fn wait_timeout(&self, timeout: Duration) -> WaitOutcome {
        let deadline = deadline_after(timeout);
        loop {
            if let Some(code) = self.shared.stored_exit() {
                return WaitOutcome::Exited(code);
            }
            let status = {
                let mut child = lock(&self.shared.child);
                child.try_wait().ok().flatten()
            };
            if let Some(status) = status {
                self.shared.record_exit(status);
                return WaitOutcome::Exited(self.shared.stored_exit().flatten());
            }
            if deadline_reached(deadline) {
                return WaitOutcome::TimedOut;
            }
            thread::sleep(EXIT_POLL_INTERVAL);
        }
    }

    /// 强杀（幂等）：发起 `TerminateProcess` 但**不等待**进程退出。
    ///
    /// 注意：`TerminateProcess` 在 Windows 上异步生效，本方法返回时进程可能仍在运行；
    /// 需要“已回收”语义请用 [`MpvProcess::kill_and_wait`] 或随后
    /// [`MpvProcess::wait_timeout`]。
    pub fn kill(&self) {
        self.shared.request_kill();
    }

    /// 强杀并等待回收。
    ///
    /// 语义（回归 Major）：
    /// - 先确保强杀已下发：`request_kill()` 的状态迁移与 `kill_child()` 在 `child` 锁内
    ///   串行，返回后 `TerminateProcess` 一定已发出（若其它线程已在等待，会先等它下发完）；
    /// - 若已被其它线程确认 `UNRESPONSIVE`，只做一次非阻塞回收确认，**不重复** `kill_child`
    ///   也不长等；
    /// - 只有本次等待确实超时、且调用方给了 ≥ [`MIN_UNRESPONSIVE_WAIT`] 的等待预算时，
    ///   才标记“强杀无效”。零/极短超时（如 `Duration::ZERO` 探测）只如实返回 `TimedOut`，
    ///   不毒化终态——否则后续 `quit()`/`Drop()` 会跳过回收等待、遗留 `mpv.exe`。
    /// - 超时后必做一次非阻塞二次确认（[`confirm_kill_timeout`]）：若进程恰好在超时边界
    ///   退出，返回真实的 `Exited` 而不是旧结果 `TimedOut`（回归 Minor）。
    ///
    /// 返回 `Exited` 表示已确认进程退出；`TimedOut` 只表示在给定预算内未等到退出。
    pub fn kill_and_wait(&self, timeout: Duration) -> WaitOutcome {
        // 与其它线程的 `request_kill` 在 `child` 锁上串行：返回时强杀一定已下发。
        self.shared.request_kill();
        if self.shared.kill_unresponsive() {
            // 终态：另一线程已有界等待超时并确认强杀无效。只做一次非阻塞回收确认
            //（可能刚好已退出），不再重复 kill_child / 长等。
            return self.wait_timeout(Duration::ZERO);
        }
        let outcome = self.wait_timeout(timeout);
        let (outcome, mark_unresponsive) = confirm_kill_timeout(
            outcome,
            || self.wait_timeout(Duration::ZERO),
            timeout >= MIN_UNRESPONSIVE_WAIT,
        );
        if mark_unresponsive {
            self.shared.mark_kill_unresponsive();
        }
        outcome
    }

    /// 是否已发起过强杀（**不代表进程已退出**；退出判定用 [`MpvProcess::has_exited`]）。
    pub fn kill_issued(&self) -> bool {
        self.shared.kill_issued()
    }

    /// 强杀是否已被确认无效（`kill_and_wait` 有界等待超时后置位）。
    ///
    /// 调用方看到 `true` 时不应再重复长等（进程可能卡在内核态 IRP，无法被回收）。
    pub fn kill_unresponsive(&self) -> bool {
        self.shared.kill_unresponsive()
    }
}

/// [`MpvProcess::kill_and_wait`] 超时后的二次确认（纯决策，便于确定性单测）。
///
/// - 首次等待未超时 → 原样返回，不置 `UNRESPONSIVE`；
/// - 首次超时但非阻塞二次确认已退出 → 返回**真实退出结果**（回归 Minor：不得谎报
///   `TimedOut`）；
/// - 二次确认仍未退出 → 保留 `TimedOut`，仅在等待预算 ≥ [`MIN_UNRESPONSIVE_WAIT`]
///   时允许标记“强杀无效”。
///
/// 返回 `(对外结果, 是否标记 UNRESPONSIVE)`；`recheck` 只在首次超时时才被调用。
fn confirm_kill_timeout(
    outcome: WaitOutcome,
    recheck: impl FnOnce() -> WaitOutcome,
    budget_sufficient: bool,
) -> (WaitOutcome, bool) {
    if !matches!(outcome, WaitOutcome::TimedOut) {
        return (outcome, false);
    }
    let recheck = recheck();
    if recheck.is_exited() {
        return (recheck, false);
    }
    (outcome, budget_sufficient)
}

#[cfg(test)]
impl MpvProcess {
    /// 测试用：包装任意已配置的 `Command`（不注入 mpv 基础参数、不校验 `extra_args`）。
    ///
    /// 供无 `mpv.exe` 的测试环境验证进程生命周期/回收逻辑（测试替身进程不碰光驱、不联网）。
    pub(crate) fn spawn_for_test(command: Command) -> MpvResult<Self> {
        let pipe_name = random_pipe_name();
        let pipe_path = pipe_path_for_name(&pipe_name);
        Self::spawn_command_inner(
            command,
            pipe_name,
            pipe_path,
            SpawnOptions::default(),
            true,
            job_object::prepare,
        )
    }

    /// 测试用：与 [`MpvProcess::spawn_for_test`] 相同，但**不启动退出监控线程**。
    ///
    /// 消除“监控线程先一步 `try_wait` 并记录退出”的抢跑竞态：`stored_exit` 只能由
    /// `connect()`/`wait_timeout()` 内的主动 `try_wait` 写入，用于确定性回归测试。
    #[cfg(windows)]
    pub(crate) fn spawn_for_test_without_exit_watcher(command: Command) -> MpvResult<Self> {
        let pipe_name = random_pipe_name();
        let pipe_path = pipe_path_for_name(&pipe_name);
        Self::spawn_command_inner(
            command,
            pipe_name,
            pipe_path,
            SpawnOptions::default(),
            false,
            job_object::prepare,
        )
    }

    /// 停掉 25ms 轮询的退出监控线程并等待其结束（仅测试）。
    ///
    /// 用于构造“`stored_exit` 尚未更新”的确定性场景：否则监控线程可能碰巧先记录退出，
    /// 掩盖“并发 kill 后 Drop/quit 提前返回”的回归。
    #[cfg(windows)]
    pub(crate) fn stop_exit_watcher_for_test(&self) {
        self.shared.stop_watcher.store(true, Ordering::Release);
        let deadline = deadline_after(Duration::from_secs(2));
        while !self.shared.exit_watcher_done.load(Ordering::Acquire) {
            assert!(!deadline_reached(deadline), "退出监控线程未在 2s 内停止");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for MpvProcess {
    fn drop(&mut self) {
        // 1) 通知退出监控线程退出（Release/Acquire 配对，不在析构时持任何业务锁）。
        self.shared.stop_watcher.store(true, Ordering::Release);

        // 2) 只要尚未确认回收就强杀 + 短等。**不能**因为“其它线程已发起过强杀”就跳过
        //    等待：`TerminateProcess` 异步生效，旧实现因此会在并发 `kill(); drop()` 时
        //    进程仍存活就返回并 detach 后台线程。
        if self.shared.stored_exit().is_none() {
            self.shared.request_kill();
            if !self.shared.kill_unresponsive() {
                let _ = self.wait_timeout(DROP_KILL_WAIT);
            }
        }

        // 3) **在回收日志读线程之前**关闭 Job 句柄（回归 Major：旧实现放在线程回收之后）。
        //    `TerminateProcess` 只终止 mpv.exe 本身，不终止它派生的脚本/辅助子进程；
        //    这些子孙进程可能继承并持有 stdout/stderr 写端。若等线程回收后才关 Job，
        //    读线程在这段空等里一直读不到 EOF（旧实现固定空转 200ms 后 detach）。此处
        //    mpv.exe 的常规 quit/强杀回收已完成，提前关 Job 不会丢弃管道内核缓冲里未读
        //    的日志，却能让内核立刻终止残留子孙进程、关闭写端 → 读线程干净 join。
        //
        //    语义修正（R42）：若 mpv 卡在**不可取消的内核 IRP** 上，Job 终止同样可能
        //    受阻，此时仍按有界预算 detach（不在析构路径上永久挂起）；持有 `Child`
        //    句柄本身不会阻止进程退出，Job 在这里真正额外兜底的是**子孙进程**。
        //    降级模式/非 x64 构建为空操作；`JobObject::drop` 自身幂等。
        drop(self.job.take());

        // 4) 有界回收后台线程：只 join 已确认结束的；超时 detach。
        //    BD-J/脚本继承 stdout/stderr 时管道可能永不 EOF，无条件 join 会永久挂起。
        let deadline = Instant::now() + DROP_THREAD_GRACE;
        reap_thread(
            &mut self.stdout_reader,
            &self.shared.stdout_reader_done,
            deadline,
        );
        reap_thread(
            &mut self.stderr_reader,
            &self.shared.stderr_reader_done,
            deadline,
        );
        reap_thread(
            &mut self.exit_watcher,
            &self.shared.exit_watcher_done,
            deadline,
        );
    }
}

/// 回收一个后台线程：完成标志置位后 join；到 `deadline` 仍未结束则 detach（drop JoinHandle）。
fn reap_thread(handle: &mut Option<JoinHandle<()>>, done: &AtomicBool, deadline: Instant) {
    let Some(handle) = handle.take() else {
        return;
    };
    while !done.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            // detach：线程在管道 EOF/停止信号后自行结束；析构路径不能永久阻塞。
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let _ = handle.join();
}

/// 读一行（含换行）到 `line`，单行最多 [`MAX_LOG_LINE_BYTES`] 字节；
/// 超限部分丢弃到下一个换行。返回 `(读取字节数, 是否截断)`，EOF 返回 `(0, false)`。
fn read_capped_line<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<(usize, bool)> {
    line.clear();
    let mut total = 0usize;
    let mut truncated = false;
    loop {
        let (take, ends_with_newline) = {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                return Ok((total, truncated));
            }
            let take = match chunk.iter().position(|byte| *byte == b'\n') {
                Some(index) => index + 1,
                None => chunk.len(),
            };
            let ends_with_newline = chunk[take - 1] == b'\n';
            if !truncated {
                let remaining = MAX_LOG_LINE_BYTES.saturating_sub(line.len());
                if take <= remaining {
                    line.extend_from_slice(&chunk[..take]);
                } else {
                    line.extend_from_slice(&chunk[..remaining]);
                    truncated = true;
                }
            }
            (take, ends_with_newline)
        };
        reader.consume(take);
        total += take;
        if ends_with_newline {
            return Ok((total, truncated));
        }
    }
}

fn spawn_log_reader<R>(
    stream: R,
    kind: LogStream,
    shared: Arc<ProcessShared>,
) -> MpvResult<JoinHandle<()>>
where
    R: Read + Send + 'static,
{
    thread::Builder::new()
        .name(format!("mpv-log-{}", kind.prefix()))
        .spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut line = Vec::new();
            loop {
                match read_capped_line(&mut reader, &mut line) {
                    Ok((0, _)) => break,
                    Ok((_, truncated)) => {
                        let mut text = String::from_utf8_lossy(&line)
                            .trim_end_matches(['\r', '\n'])
                            .to_string();
                        if truncated {
                            text.push_str(" [truncated]");
                        }
                        lock(&shared.log).push(kind, text);
                    }
                    Err(_) => break,
                }
            }
            match kind {
                LogStream::Stdout => shared.stdout_reader_done.store(true, Ordering::Release),
                LogStream::Stderr => shared.stderr_reader_done.store(true, Ordering::Release),
            }
        })
        .map_err(|err| MpvError::Io(format!("启动 mpv 日志读取线程失败: {err}")))
}

fn spawn_exit_watcher(shared: Arc<ProcessShared>) -> MpvResult<JoinHandle<()>> {
    thread::Builder::new()
        .name("mpv-exit-watch".to_string())
        .spawn(move || {
            loop {
                if shared.stop_watcher.load(Ordering::Acquire) {
                    break;
                }
                let status = {
                    let mut child = lock(&shared.child);
                    match child.try_wait() {
                        Ok(Some(status)) => Some(status),
                        Ok(None) => None,
                        Err(_) => break,
                    }
                };
                if let Some(status) = status {
                    shared.record_exit(status);
                    break;
                }
                thread::sleep(EXIT_POLL_INTERVAL);
            }
            shared.exit_watcher_done.store(true, Ordering::Release);
        })
        .map_err(|err| MpvError::Io(format!("启动 mpv 退出监控线程失败: {err}")))
}

/// 测试支持：在未安装 `mpv.exe` 的环境用系统自带程序验证进程生命周期。
///
/// 替身进程只做本地等待/立即退出，不联网、不碰光驱、不写业务文件；所有替身命令都带
/// `CREATE_NO_WINDOW`，测试时不闪控制台窗口。
#[cfg(all(test, windows))]
pub(crate) mod test_support {
    use std::process::{Child, Command, ExitStatus};

    use super::{CREATE_NO_WINDOW, MpvProcess};

    /// 给测试替身 `Command` 加 `CREATE_NO_WINDOW`（与生产 spawn 路径一致，避免弹控制台）。
    fn with_hidden_window(mut command: Command) -> Command {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }

    /// 长时间运行、可被 `TerminateProcess` 立即回收的替身进程（PowerShell 纯睡眠）。
    pub(crate) fn long_running_command() -> Command {
        let mut command = Command::new("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 300",
        ]);
        with_hidden_window(command)
    }

    /// 启动长时间运行的替身进程（模拟仍在运行的 mpv.exe）。
    pub(crate) fn spawn_long_running() -> MpvProcess {
        MpvProcess::spawn_for_test(long_running_command()).expect("启动测试替身进程失败")
    }

    /// 立即退出的替身进程（指定退出码；用于早退检测测试）。
    pub(crate) fn quick_exit_command(code: u8) -> Command {
        let mut command = Command::new("cmd.exe");
        command.arg("/c").arg("exit").arg(code.to_string());
        with_hidden_window(command)
    }

    /// 清理 guard：包住裸 `Child`，即使测试 panic（如 `assign(...).expect(...)` 失败）也会
    /// `kill + wait`，不遗留 300s 的 powershell/cmd 替身进程。
    pub(crate) struct ChildGuard {
        child: Child,
    }

    impl ChildGuard {
        pub(crate) fn new(child: Child) -> Self {
            Self { child }
        }

        pub(crate) fn child(&self) -> &Child {
            &self.child
        }

        pub(crate) fn child_mut(&mut self) -> &mut Child {
            &mut self.child
        }

        pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
            self.child.try_wait()
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            // 已退出时 kill 返回 InvalidInput，忽略；wait 回收句柄/退出状态。
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// 直接 spawn 一个长时间运行的替身子进程（裸 `Child`，供 Job 单测用；已隐藏窗口）。
    pub(crate) fn spawn_long_running_raw() -> Child {
        let mut command = long_running_command();
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn 长运行替身进程失败")
    }

    /// 直接 spawn 一个立即退出的替身子进程（裸 `Child`，供早退竞态单测用）。
    pub(crate) fn spawn_quick_exit_raw(code: u8) -> Child {
        quick_exit_command(code)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn quick-exit 替身进程失败")
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    #[test]
    fn base_args_shape_is_stable() {
        let args = base_args(r"\\.\pipe\blushift-test");
        assert_eq!(args[0], "--config=no");
        assert_eq!(args[1], "--idle=yes");
        assert_eq!(args[2], "--keep-open=yes");
        assert!(args.contains(&"--no-input-terminal".to_string()));
        assert!(args.contains(&"--vo=gpu-next".to_string()));
        assert!(args.contains(&"--gpu-api=d3d11".to_string()));
        assert!(args.contains(&"--hwdec=auto-safe".to_string()));
        assert!(args.contains(&r"--input-ipc-server=\\.\pipe\blushift-test".to_string()));
    }

    #[test]
    fn pipe_path_format() {
        assert_eq!(
            pipe_path_for_name("blushift-abc"),
            r"\\.\pipe\blushift-abc"
        );
    }

    #[test]
    fn random_pipe_names_are_unique_and_safe() {
        let mut seen = HashSet::new();
        for _ in 0..256 {
            let name = random_pipe_name();
            assert!(name.starts_with("blushift-"), "unexpected name: {name}");
            assert!(
                name.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-'),
                "name contains unsafe chars: {name}"
            );
            assert!(seen.insert(name), "duplicate pipe name generated");
        }
    }

    #[test]
    fn log_buffer_keeps_last_n_lines() {
        let mut buffer = LogBuffer::new(3);
        for index in 0..5 {
            buffer.push(LogStream::Stdout, format!("line-{index}"));
        }
        assert_eq!(buffer.len(), 3);
        assert_eq!(buffer.dropped(), 2);
        assert_eq!(
            buffer.formatted(),
            vec!["[out] line-2", "[out] line-3", "[out] line-4"]
        );
    }

    #[test]
    fn log_buffer_zero_capacity_is_clamped_to_one() {
        let mut buffer = LogBuffer::new(0);
        assert_eq!(buffer.capacity(), 1);
        buffer.push(LogStream::Stderr, "a");
        buffer.push(LogStream::Stderr, "b");
        assert_eq!(buffer.formatted(), vec!["[err] b"]);
        assert_eq!(buffer.dropped(), 1);
    }

    #[test]
    fn log_buffer_tail_filters_stream() {
        let mut buffer = LogBuffer::new(10);
        buffer.push(LogStream::Stdout, "o1");
        buffer.push(LogStream::Stderr, "e1");
        buffer.push(LogStream::Stdout, "o2");
        buffer.push(LogStream::Stderr, "e2");
        assert_eq!(buffer.tail(1, Some(LogStream::Stdout)), vec!["[out] o2"]);
        assert_eq!(
            buffer.tail(2, Some(LogStream::Stderr)),
            vec!["[err] e1", "[err] e2"]
        );
        assert_eq!(
            buffer.tail(2, None),
            vec!["[out] o2", "[err] e2"],
            "tail without filter keeps chronological order"
        );
    }

    #[test]
    fn spawn_nonexistent_exe_reports_exe_not_found() {
        let result = MpvProcess::spawn(
            PathBuf::from(r"C:\definitely\missing\mpv.exe"),
            &[],
            &HashMap::new(),
        );
        match result {
            Err(MpvError::ExeNotFound { path }) => {
                assert!(path.to_string_lossy().contains("missing"));
            }
            Err(other) => panic!("expected ExeNotFound, got {other:?}"),
            Ok(_) => panic!("expected ExeNotFound, but a process was spawned"),
        }
    }

    #[test]
    fn canonical_option_name_matches_mpv_aliases() {
        // mpv 选项名：`_`/`-` 等价、大小写不敏感、`no-` 可否定 flag 选项。
        for raw in [
            "--input-ipc-server",
            "-input-ipc-server",
            "--input_ipc_server",
            "--INPUT-IPC-SERVER",
            "--no-input-ipc-server",
            "--no_input_ipc_server",
            "--input-ipc-server=\\\\.\\pipe\\evil",
            "--no_input_ipc_server=\\\\.\\pipe\\evil",
        ] {
            assert_eq!(
                canonical_option_name(raw),
                "input-ipc-server",
                "unexpected canonical name for {raw}"
            );
        }
        assert_eq!(
            canonical_option_name("--input-ipc-client"),
            "input-ipc-client"
        );
        assert_eq!(
            canonical_option_name("--no-input-ipc-client=handle://1"),
            "input-ipc-client"
        );
        assert_eq!(canonical_option_name("--vo=null"), "vo");
        assert_eq!(canonical_option_name("-"), "");
        // 仅前缀匹配保留项不算保留项（避免误拒 `--input-ipc-server-foo`）。
        assert_eq!(
            canonical_option_name("--input-ipc-server-foo=1"),
            "input-ipc-server-foo"
        );
    }

    #[test]
    fn may_consume_next_arg_matches_mpv_value_option_shapes() {
        // 可能消费下一个 argv 的“值选项”：以 `-` 开头、非位置参数 `-`、非终止符 `--`、自身不含 `=`。
        for arg in ["-title", "--title", "-vo", "--input-ipc-server"] {
            assert!(may_consume_next_arg(arg), "{arg:?} 应可能消费下一个 argv");
        }
        for arg in [
            "-",
            "--",
            "--title=foo",
            "-vo=null",
            "file.mkv",
            "bd://menu",
            "",
        ] {
            assert!(!may_consume_next_arg(arg), "{arg:?} 不可能消费下一个 argv");
        }
    }

    #[test]
    fn extra_args_cannot_override_ipc_pipe_options() {
        // 回归 Major：`extra_args` 覆盖 --input-ipc-server/--input-ipc-client 会劫持随机管道。
        let rejected: [&[&str]; 18] = [
            &["--input-ipc-server=\\\\.\\pipe\\evil"],
            &["--input-ipc-server", r"\\.\pipe\evil"],
            &["--input-ipc-client=handle://1234"],
            &["--INPUT-IPC-SERVER=\\\\.\\pipe\\Evil"],
            &["-input-ipc-server=\\\\.\\pipe\\evil"],
            // mpv 别名：`_` 等价 `-`；flag 选项可加 `no-` 否定前缀（旧实现均可绕过）。
            &["--input_ipc_server=\\\\.\\pipe\\evil"],
            &["--no-input-ipc-server"],
            &["--no-input-ipc-client"],
            &["--no_input_ipc_client=handle://1"],
            &["--NO-INPUT-IPC-SERVER"],
            &["--vo=null", "--input-ipc-client", "handle://1"],
            // 回归 Major（R30）：mpv 兼容的“值选项”会消费下一个 argv，紧跟其后的 `--`
            // 可能只是它的值而非终止符；不得借它放行后续 IPC 覆盖参数。
            &["-title", "--", r"--input-ipc-server=\\.\pipe\hijack"],
            &["--title", "--", r"--input-ipc-server=\\.\pipe\hijack"],
            &["-vo", "--", "--input-ipc-client=handle://1234"],
            &["-title", "--", r"-input_ipc_server=\\.\pipe\evil"],
            &["-title", "--", "--NO-INPUT-IPC-SERVER"],
            &["-title", "--", "x", "--input-ipc-server", r"\\.\pipe\evil"],
            &["--disc-menu", "--", r"--input-ipc-server=\\.\pipe\evil"],
        ];
        for args in rejected {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            assert!(
                matches!(
                    reject_reserved_ipc_args(&args),
                    Err(MpvError::InvalidArgument(_))
                ),
                "should reject {args:?}"
            );
        }

        // 非选项参数（URL/文件/`-` 标准输入）与**确定的** `--` 之后的位置参数一律放行；
        // 含 `=` 的选项/位置参数之后的 `--` 不可能被当值消费，仍按终止符处理（不误拒）。
        let allowed: [&[&str]; 11] = [
            &["--vo=null", "--audio=no", "--video=no"],
            &["--disc-menu=yes", "--bluray-device=F:"],
            &["--", "--input-ipc-server"],
            &["input-ipc-server", "--vo=null"],
            &["input_ipc_server=\\\\.\\pipe\\evil"],
            &["bd://menu"],
            &["https://example.invalid/x?input-ipc-server=1", "-"],
            &["--vo=null", "--", "--input-ipc-server"],
            &["D:\\movie.mkv", "--", "--input-ipc-server"],
            // 第一个 `--` 被 `-title` 当值消费，第二个 `--` 才是终止符 → 其后是位置参数。
            &["-title", "--", "--", "--input-ipc-server"],
            // 歧义 `--` 之后不含保留项：保守继续校验也不误拒。
            &["-title", "--", "positional.mkv", "--vo=null"],
        ];
        for args in allowed {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            assert!(
                reject_reserved_ipc_args(&args).is_ok(),
                "should allow {args:?}"
            );
        }
    }

    #[test]
    fn spawn_rejects_ipc_override_before_starting_process() {
        // 校验先于 exe 存在性检查：即便 exe 不存在也返回 InvalidArgument（不启动进程）。
        for arg in [
            r"--input-ipc-server=\\.\pipe\evil",
            "--input_ipc_server=\\\\.\\pipe\\evil",
            "--no-input-ipc-server",
        ] {
            let result = MpvProcess::spawn(
                PathBuf::from(r"C:\definitely\missing\mpv.exe"),
                &[arg.to_string()],
                &HashMap::new(),
            );
            assert!(
                matches!(result, Err(MpvError::InvalidArgument(_))),
                "should reject {arg}"
            );
        }
    }

    #[test]
    fn termination_state_does_not_equate_kill_issued_with_exited() {
        // 回归 Major：把“已发起强杀”当成“已终止”会让并发 quit()/Drop 提前返回；
        // 且 UNRESPONSIVE 只能由 KILL_ISSUED 迁移（必须先有强杀尝试），不能无强杀直接置终态。
        let state = TerminationState::new();
        assert!(!state.is_kill_issued());
        assert!(!state.is_unresponsive());
        assert!(
            !state.mark_unresponsive(),
            "未下发强杀前不得进入 UNRESPONSIVE（否则会跳过后续回收等待）"
        );
        assert!(!state.is_unresponsive());

        state.mark_kill_issued();
        assert!(state.is_kill_issued(), "已下发强杀");
        assert!(
            !state.is_unresponsive(),
            "仅发起强杀 ≠ 强杀无效（进程可能马上退出）"
        );
        state.mark_kill_issued(); // 幂等：不改变已有状态
        assert!(state.is_kill_issued());

        assert!(
            state.mark_unresponsive(),
            "KILL_ISSUED → UNRESPONSIVE 首次标记应返回 true"
        );
        assert!(!state.mark_unresponsive(), "重复标记应返回 false");
        assert!(state.is_unresponsive());
        assert!(state.is_kill_issued());

        // UNRESPONSIVE 是终态：重复 mark_kill_issued 不得把它降级回 KILL_ISSUED。
        state.mark_kill_issued();
        assert!(state.is_unresponsive(), "终态不得被 KILL_ISSUED 覆盖");
    }

    #[test]
    fn capped_log_line_truncates_and_resyncs() {
        let long = vec![b'x'; MAX_LOG_LINE_BYTES + 1024];
        let mut input = long.clone();
        input.extend_from_slice(b"\nnext\npartial");
        let mut reader = BufReader::new(input.as_slice());
        let mut line = Vec::new();

        let (bytes, truncated) = read_capped_line(&mut reader, &mut line).expect("read");
        assert!(truncated, "超长行应标记截断");
        assert_eq!(line.len(), MAX_LOG_LINE_BYTES, "只保留上限内字节");
        assert_eq!(bytes, MAX_LOG_LINE_BYTES + 1024 + 1, "超限部分丢到换行");

        let (_, truncated) = read_capped_line(&mut reader, &mut line).expect("read");
        assert!(!truncated);
        assert_eq!(line, b"next\n");

        let (bytes, _) = read_capped_line(&mut reader, &mut line).expect("read");
        assert_eq!(bytes, b"partial".len());
        assert_eq!(line, b"partial", "EOF 前的半行也要保留");

        let (bytes, _) = read_capped_line(&mut reader, &mut line).expect("read");
        assert_eq!(bytes, 0, "EOF 返回 0");
    }

    #[test]
    fn wait_outcome_distinguishes_exited_without_code_from_timeout() {
        assert!(WaitOutcome::Exited(None).is_exited());
        assert!(!WaitOutcome::TimedOut.is_exited());
        assert_eq!(WaitOutcome::Exited(Some(0)).exit_code(), Some(0));
        assert_eq!(WaitOutcome::Exited(None).exit_code(), None);
        assert_eq!(WaitOutcome::TimedOut.exit_code(), None);
    }

    #[test]
    fn confirm_kill_timeout_reports_late_exit_instead_of_timeout() {
        // 回归 Minor：`wait_timeout` 超时后若非阻塞二次确认已退出，必须返回真实退出结果，
        // 不得继续返回旧的 `TimedOut`（向调用方谎报超时）。
        assert_eq!(
            confirm_kill_timeout(WaitOutcome::TimedOut, || WaitOutcome::Exited(Some(3)), true),
            (WaitOutcome::Exited(Some(3)), false),
            "超时边界已退出 → 返回真实 Exited，且不置 UNRESPONSIVE"
        );
        assert_eq!(
            confirm_kill_timeout(WaitOutcome::TimedOut, || WaitOutcome::Exited(None), false),
            (WaitOutcome::Exited(None), false),
            "退出码不可得也是真实退出，不得标记不可回收"
        );
        assert_eq!(
            confirm_kill_timeout(WaitOutcome::TimedOut, || WaitOutcome::TimedOut, true),
            (WaitOutcome::TimedOut, true),
            "等满预算仍未退出 → 才允许标记 UNRESPONSIVE"
        );
        assert_eq!(
            confirm_kill_timeout(WaitOutcome::TimedOut, || WaitOutcome::TimedOut, false),
            (WaitOutcome::TimedOut, false),
            "短/零超时未退出不得标记 UNRESPONSIVE"
        );
        assert_eq!(
            confirm_kill_timeout(WaitOutcome::Exited(Some(0)), || WaitOutcome::TimedOut, true),
            (WaitOutcome::Exited(Some(0)), false),
            "首次已退出 → 原样返回"
        );
    }

    /// 用系统自带程序验证进程回收路径；不依赖/不启动 mpv.exe，不碰光驱、不联网。
    #[cfg(windows)]
    #[test]
    fn connect_detects_fast_exit_without_exit_watcher_poll() {
        // 回归 Minor（flaky 修复）：旧测试固定 sleep(200ms) + 立即启动 exit_watcher 存在时序
        // 竞态（监控线程可能先记录退出导致断言失败；高负载下 200ms 又可能不够）。
        // 现在用不启动 exit_watcher 的测试入口 + 有限轮询等待子进程真实退出：
        // `stored_exit` 只能由 connect() 内部的主动 try_wait 写入，完全确定。
        let process =
            MpvProcess::spawn_for_test_without_exit_watcher(test_support::quick_exit_command(7))
                .expect("spawn quick-exit dummy");

        // 确定性等待：轮询子进程真实退出（直接 try_wait，不经过 record_exit）。
        let deadline = deadline_after(Duration::from_secs(10));
        loop {
            let exited = {
                let mut child = lock(&process.shared.child);
                child.try_wait().ok().flatten().is_some()
            };
            if exited {
                break;
            }
            assert!(
                !deadline_reached(deadline),
                "quick-exit 子进程未在 10s 内退出"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !process.has_exited(),
            "未启动退出监控线程时 stored_exit 必须仍为空"
        );

        match process.connect(Duration::ZERO) {
            Err(MpvError::ProcessExited { code, .. }) => assert_eq!(code, Some(7)),
            other => panic!("expected ProcessExited, got {other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn drop_waits_for_reclaim_even_when_kill_already_requested() {
        // 回归 Major：旧实现 Drop 见 `request_kill() == false`（其它线程已发起强杀）就跳过
        // 等待；`TerminateProcess` 异步生效，进程仍存活时就返回并 detach 后台线程。
        let process = test_support::spawn_long_running();
        let shared = Arc::clone(&process.shared);
        // 关掉 25ms 轮询的退出监控线程：让 `stored_exit` 只能由回收等待路径更新，
        // 避免监控线程“碰巧”先记录退出而掩盖回归。
        process.stop_exit_watcher_for_test();
        process.kill(); // 模拟并发线程只发起强杀、未等待回收
        assert!(
            shared.stored_exit().is_none(),
            "强杀刚发起时不应已记录退出（监控线程已停止）"
        );

        drop(process);

        assert!(
            shared.stored_exit().is_some(),
            "Drop 返回时进程必须已真正回收（旧实现会在进程存活时提前返回）"
        );
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_kill_and_wait_all_observe_real_exit() {
        // 回归 Major：并发强杀/等待时，每个调用方都必须在进程真正回收后才返回。
        let process = Arc::new(test_support::spawn_long_running());
        process.stop_exit_watcher_for_test();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let process = Arc::clone(&process);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    process.kill_and_wait(Duration::from_secs(5))
                })
            })
            .collect();
        for handle in handles {
            let outcome = handle.join().expect("join kill_and_wait thread");
            assert!(
                matches!(outcome, WaitOutcome::Exited(_)),
                "并发 kill_and_wait 必须观察到真正退出: {outcome:?}"
            );
        }
        assert!(process.has_exited());
        assert!(process.kill_issued());
    }

    #[test]
    fn deadline_helpers_handle_duration_overflow_without_panic() {
        // 回归 Minor：`Instant::now() + Duration::MAX` 会 panic（release `panic = "abort"`
        // 会直接中止整个应用）；`checked_add` 溢出时按“永不超时”处理。
        assert!(
            deadline_after(Duration::MAX).is_none(),
            "Duration::MAX 应视为无截止时刻而不是 panic"
        );
        assert!(!deadline_reached(None), "无截止时刻 → 永不超时");
        assert!(!deadline_reached(deadline_after(Duration::from_secs(60))));
        assert!(deadline_reached(deadline_after(Duration::ZERO)));
    }

    #[cfg(windows)]
    #[test]
    fn wait_timeout_and_connect_accept_duration_max_on_exited_process() {
        // 边界：公开超时 API 收到 Duration::MAX 不得 panic；已退出进程应立即返回。
        let process = MpvProcess::spawn_for_test(test_support::quick_exit_command(9))
            .expect("spawn quick-exit dummy");
        assert!(
            process.wait_timeout(Duration::from_secs(10)).is_exited(),
            "quick-exit 子进程应在 10s 内退出"
        );
        assert_eq!(
            process.wait_timeout(Duration::MAX),
            WaitOutcome::Exited(Some(9)),
            "Duration::MAX 在已退出进程上应直接返回退出码"
        );
        match process.connect(Duration::MAX) {
            Err(MpvError::ProcessExited { code, .. }) => assert_eq!(code, Some(9)),
            other => panic!("expected ProcessExited, got {other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_request_kill_issues_kill_once_before_returning() {
        // 回归 Major：强杀状态迁移与 `kill_child()` 在同一 `child` 锁内完成——
        // 只有一个线程返回 true（真正下发），其余线程返回 false 时强杀一定已下发，
        // 因此随后有限的回收等待必然观察到退出（旧实现可能“已置位但尚未强杀”）。
        let process = Arc::new(test_support::spawn_long_running());
        process.stop_exit_watcher_for_test();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let process = Arc::clone(&process);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    process.shared.request_kill()
                })
            })
            .collect();
        let mut firsts = 0usize;
        for handle in handles {
            if handle.join().expect("join request_kill thread") {
                firsts += 1;
            }
        }
        assert_eq!(firsts, 1, "并发 request_kill 只应有一个线程真正下发强杀");
        assert!(process.kill_issued());
        assert!(
            process.wait_timeout(Duration::from_secs(5)).is_exited(),
            "强杀返回后进程必须能被正常回收"
        );
    }

    #[cfg(windows)]
    #[test]
    fn kill_and_wait_zero_timeout_does_not_poison_unresponsive() {
        // 回归 Major：旧实现对正常进程调用 `kill_and_wait(ZERO)` 会立即超时并永久标记
        // UNRESPONSIVE，导致后续 quit()/Drop() 跳过回收等待、遗留 mpv.exe。
        let process = test_support::spawn_long_running();
        process.stop_exit_watcher_for_test();
        let shared = Arc::clone(&process.shared);

        let started = Instant::now();
        let outcome = process.kill_and_wait(Duration::ZERO);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "零超时不应长等，实际 {:?}",
            started.elapsed()
        );
        assert!(
            !process.kill_unresponsive(),
            "零超时不得把正常进程永久标记为 UNRESPONSIVE"
        );
        assert!(process.kill_issued(), "零超时仍应已下发强杀");
        // `TerminateProcess` 异步生效：零等待可能尚未观察到退出，两种结果都合法。
        assert!(matches!(
            outcome,
            WaitOutcome::TimedOut | WaitOutcome::Exited(_)
        ));

        // 关键回归：Drop 仍必须正常等待回收（旧实现在终态下会跳过等待直接 detach）。
        drop(process);
        assert!(
            shared.stored_exit().is_some(),
            "Drop 返回时进程必须已真正回收（零超时调用不得毒化终态）"
        );
    }

    #[cfg(windows)]
    #[test]
    fn kill_and_wait_short_timeout_does_not_poison_unresponsive() {
        // 回归 Major：低于 MIN_UNRESPONSIVE_WAIT 的极短超时只是调用方“没耐心”，
        // 不能据此确认强杀无效；后续回收等待仍应正常工作。
        let process = test_support::spawn_long_running();
        process.stop_exit_watcher_for_test();

        let started = Instant::now();
        let outcome = process.kill_and_wait(Duration::from_millis(1));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "短超时不应长等，实际 {:?}",
            started.elapsed()
        );
        assert!(
            !process.kill_unresponsive(),
            "短超时（< {:?}）不得毒化 UNRESPONSIVE 终态",
            MIN_UNRESPONSIVE_WAIT
        );
        assert!(matches!(
            outcome,
            WaitOutcome::TimedOut | WaitOutcome::Exited(_)
        ));
        assert!(
            process.wait_timeout(Duration::from_secs(5)).is_exited(),
            "短超时后有限回收等待仍应观察到真正退出"
        );
        assert!(!process.kill_unresponsive());
    }

    #[cfg(windows)]
    #[test]
    fn unresponsive_marker_prevents_repeated_long_waits() {
        // “强杀确认无效”后不应再重复长等：已处于 UNRESPONSIVE 的 kill_and_wait 只做一次
        // 非阻塞回收确认，不重复 kill_child，也不长等。
        // 状态机要求 UNRESPONSIVE 由 KILL_ISSUED 迁移，因此先真正下发强杀再标记。
        let process = test_support::spawn_long_running();
        process.stop_exit_watcher_for_test();
        process.kill();
        assert!(process.kill_issued());
        process.shared.mark_kill_unresponsive();
        assert!(
            process.kill_unresponsive(),
            "UNRESPONSIVE 只能从 KILL_ISSUED 迁移（此处强杀已下发）"
        );

        let started = Instant::now();
        let outcome = process.kill_and_wait(Duration::from_secs(5));
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "不可回收后不应重复长等，实际 {:?}",
            started.elapsed()
        );
        // 终态分支只做非阻塞确认：进程可能刚好已退出，两种结果都合法。
        assert!(matches!(
            outcome,
            WaitOutcome::TimedOut | WaitOutcome::Exited(_)
        ));
        // 清理：直接经过 wait_timeout 做有限回收等待，避免遗留替身进程。
        assert!(process.wait_timeout(Duration::from_secs(5)).is_exited());
    }

    // ---- Windows Job Object 兜底（R36；R42 按审查修复）----
    //
    // 测试只启动系统自带替身进程（powershell/cmd），不依赖/不启动 mpv.exe，不碰光驱、不联网。
    // 裸 `Child` 一律包 `test_support::ChildGuard`（panic 时也 kill+wait，不遗留 300s 替身
    // 进程）；替身命令统一带 `CREATE_NO_WINDOW`（不闪控制台窗口）。

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn job_object_create_close_and_drop_is_idempotent() {
        // “无 mpv / 无子进程时创建 Job 与 drop 不崩溃” + “重复 close/drop 幂等”。
        let mut job =
            job_object::JobObject::create().expect("创建 Job Object 失败（普通用户权限即可）");
        assert!(!job.is_closed());
        job.close();
        assert!(
            job.is_closed(),
            "close 后句柄必须置空（防重复 CloseHandle）"
        );
        job.close(); // 幂等：重复关闭不崩溃
        assert!(job.is_closed());
        drop(job); // Drop 内再次 close：仍应幂等
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn job_object_assign_rejects_closed_handle() {
        // 回归 Minor：`close()` 把句柄置 0 后对象仍存活，`assign` 必须显式拒绝（返回
        // `ERROR_INVALID_HANDLE`），不得把空句柄传给 Win32。旧实现的测试哨兵
        // `INVALID_HANDLE_VALUE(-1)` 在 Win32 上其实是当前进程伪句柄，语义错误且已被移除。
        let mut job = job_object::JobObject::create().expect("创建 Job Object 失败");
        job.close();
        let mut child = test_support::spawn_quick_exit_raw(0);
        assert_eq!(
            job.assign(&child),
            Err(job_object::ERROR_INVALID_HANDLE),
            "已关闭 Job 的 assign 必须返回明确的 ERROR_INVALID_HANDLE"
        );
        let _ = child.wait();
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn job_object_bind_failure_degrades_to_no_job() {
        // assign 失败（已关闭句柄）：仍在运行的子进程属于真实降级 → 告警 + 返回 None。
        let mut job = job_object::JobObject::create().expect("创建 Job Object 失败");
        job.close();
        let mut guard = test_support::ChildGuard::new(test_support::spawn_long_running_raw());
        assert_eq!(
            job.assign(guard.child()),
            Err(job_object::ERROR_INVALID_HANDLE),
            "已关闭句柄的 assign 必须明确失败"
        );
        assert!(
            job_object::assign_failure_needs_warning(guard.child_mut()),
            "子进程仍在运行时的 assign 失败属于真实降级，需要告警"
        );
        assert!(
            job_object::bind(Some(job), guard.child_mut()).is_none(),
            "分配失败必须降级为无 Job 模式"
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn job_object_bind_failure_after_early_exit_is_silent() {
        // 回归 Major：child 在绑定前已极速退出时，`AssignProcessToJobObject` 的
        // `ERROR_ACCESS_DENIED` 是正常竞态而非 Job 不可用 → 不得打误导性降级告警
        //（判定函数为 false），但仍降级返回 None。
        let mut child = test_support::spawn_quick_exit_raw(0);
        assert!(child.wait().is_ok(), "quick-exit 子进程应能正常回收");
        let mut job = job_object::JobObject::create().expect("创建 Job Object 失败");
        job.close();
        assert!(
            !job_object::assign_failure_needs_warning(&mut child),
            "已早退子进程的 assign 失败不得告警（否则误导用户以为 Job 不可用）"
        );
        assert!(
            job_object::bind(Some(job), &mut child).is_none(),
            "早退竞态仍应降级返回 None"
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn kill_on_job_close_terminates_assigned_child() {
        // 验证兜底的核心内核语义：关闭 Job 最后一个句柄（= 宿主被强杀时内核关闭句柄）
        // 会终止 Job 内进程，所以 mpv 不会成为孤儿。
        let mut job = job_object::JobObject::create().expect("创建 Job Object 失败");
        let mut guard = test_support::ChildGuard::new(test_support::spawn_long_running_raw());
        job.assign(guard.child())
            .expect("AssignProcessToJobObject 失败");

        job.close(); // 关闭最后一个 Job 句柄 → KILL_ON_JOB_CLOSE

        let deadline = deadline_after(Duration::from_secs(10));
        let mut exited = false;
        while !deadline_reached(deadline) {
            if guard.try_wait().expect("try_wait").is_some() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // 失败路径由 ChildGuard::drop 兜底 kill+wait，不遗留替身进程。
        assert!(
            exited,
            "关闭 Job 句柄后 assigned 子进程必须被内核终止（KILL_ON_JOB_CLOSE）"
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn drop_closes_job_before_reaping_log_readers_and_kills_descendants() {
        // 回归 Major（Drop 顺序）：mpv 派生的子孙进程会继承 stdout/stderr 写端。
        // 旧顺序「强杀 mpv → 回收读线程（200ms 空等后 detach）→ 最后关 Job」；新顺序
        // 「强杀 mpv → 关 Job（内核终止子孙进程、写端关闭）→ 读线程干净 join」。
        //
        // 替身进程树：cmd.exe（直接子进程，被 spawn_command_inner 加入 Job）→ powershell
        // 孙进程（继承 cmd 的 stdout/stderr = 本模块日志管道写端，先写就绪标记再睡 300s）。
        // 直接子进程被 TerminateProcess 强杀后，孙进程仍持有管道写端——只有 Job 兜底能
        // 终止它。就绪标记经被继承的 stdout 进入本模块日志，证明「孙进程已存在且确实
        // 持有管道写端」。
        let marker = "BLUSHIFT_R42_GRANDCHILD_READY";
        let script = format!("Write-Output '{marker}'; Start-Sleep -Seconds 300");
        let mut command = std::process::Command::new("cmd.exe");
        command.args([
            "/c",
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script.as_str(),
        ]);
        let process = MpvProcess::spawn_for_test(command).expect("spawn 替身进程树");
        assert!(
            process.has_job_object(),
            "spawn 后应持有 Job Object（普通用户权限即可）"
        );

        let deadline = deadline_after(Duration::from_secs(20));
        while !process.log_text().contains(marker) {
            assert!(
                !deadline_reached(deadline),
                "孙进程未在 20s 内写入就绪标记（stdout 未被继承？）"
            );
            thread::sleep(Duration::from_millis(20));
        }

        let shared = Arc::clone(&process.shared);
        drop(process);
        // Job 在回收读线程前关闭 → 残留子孙进程被终止、管道 EOF → 两个读线程在 Drop
        // 内完成 join（而不是被 detach 后仍在阻塞）。
        assert!(
            shared.stdout_reader_done.load(Ordering::Acquire),
            "stdout 读线程必须在 Drop 返回前结束（旧顺序会 200ms 空等后 detach）"
        );
        assert!(
            shared.stderr_reader_done.load(Ordering::Acquire),
            "stderr 读线程必须在 Drop 返回前结束（旧顺序会 200ms 空等后 detach）"
        );
        assert!(
            shared.exit_watcher_done.load(Ordering::Acquire),
            "退出监控线程必须在 Drop 返回前结束"
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn spawned_process_holds_job_object_and_drop_reclaims() {
        // 正常 spawn（替身进程）必须持有 Job 句柄；Drop 仍走强杀/回收（Job 关闭提前到
        // 读线程回收之前，正常无子孙进程时无额外影响）。
        let process = test_support::spawn_long_running();
        assert!(
            process.has_job_object(),
            "正常 spawn 应持有 Job Object（无需管理员权限）"
        );
        let shared = Arc::clone(&process.shared);
        drop(process);
        assert!(
            shared.stored_exit().is_some(),
            "Drop 返回时进程必须已真正回收（强杀/等待在关 Job 之前完成）"
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn spawn_survives_job_creation_failure_degraded_mode() {
        // 端到端：Job 创建（spawn 前）失败只降级（spawn 仍成功），无 Job 模式下 Drop
        // 仍能强杀回收。
        let process = MpvProcess::spawn_command_inner(
            test_support::long_running_command(),
            random_pipe_name(),
            pipe_path_for_name("blushift-degraded-create"),
            SpawnOptions::default(),
            true,
            || Err(5u32),
        )
        .expect("Job 创建失败必须降级而不是让 spawn 失败");
        assert!(!process.has_job_object(), "应处于无 Job 降级模式");
        let shared = Arc::clone(&process.shared);
        process.stop_exit_watcher_for_test();
        drop(process);
        assert!(
            shared.stored_exit().is_some(),
            "降级模式下 Drop 仍必须强杀回收（不影响播放生命周期）"
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn spawn_survives_job_assignment_failure_degraded_mode() {
        // 端到端：assign 失败（注入已关闭句柄 → ERROR_INVALID_HANDLE）只降级，
        // spawn/退出观察不受影响。
        let process = MpvProcess::spawn_command_inner(
            test_support::quick_exit_command(0),
            random_pipe_name(),
            pipe_path_for_name("blushift-degraded-assign"),
            SpawnOptions::default(),
            true,
            || {
                let mut job = job_object::JobObject::create().expect("创建测试 Job 失败");
                job.close();
                Ok(job)
            },
        )
        .expect("Job 分配失败必须降级而不是让 spawn 失败");
        assert!(!process.has_job_object(), "应处于无 Job 降级模式");
        assert!(
            process.wait_timeout(Duration::from_secs(10)).is_exited(),
            "降级模式不影响进程退出观察"
        );
    }
}

/// Linux 专属：Unix 进程组兜底与平台化启动参数（不依赖 mpv）。
#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn base_args_never_pass_windows_only_gpu_api() {
        let args = base_args("/run/user/1000/blushift-test.sock");
        assert!(args.contains(&"--vo=gpu-next".to_string()));
        assert!(args.contains(&"--hwdec=auto-safe".to_string()));
        assert!(
            !args.iter().any(|arg| arg.contains("d3d11")),
            "Linux 不得传 Windows 专用 --gpu-api=d3d11: {args:?}"
        );
        assert!(args.iter().any(|arg| arg.starts_with("--input-ipc-server=")));
    }

    #[test]
    fn unix_process_group_is_bound_and_drop_reclaims_child() {
        if !Path::new("/bin/sh").exists() {
            return; // 极端精简容器：不把缺失 /bin/sh 当成产品回归。
        }
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let process = MpvProcess::spawn_for_test(command).expect("spawn 测试子进程");
        assert!(
            process.has_job_object(),
            "Unix spawn 后必须绑定进程组（Job Object 等价物）"
        );
        let pid = process.pid();
        drop(process);
        // Drop 应强杀并回收；给内核一个短暂窗口（有界等待，测试不永久挂起）。
        let deadline = Instant::now() + Duration::from_secs(5);
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                Instant::now() < deadline,
                "Drop 后子进程仍存在于 /proc/{pid}（进程组兜底失效）"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}
