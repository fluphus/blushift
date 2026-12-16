//! 提权 helper 的**进程侧支持**：启动参数 / 单实例 / 父进程看门狗 / 日志 / UAC 启动 / 服务器主循环。
//!
//! `src/bin/blushift-drive-helper.rs` 只是薄入口，真正的逻辑在这里（因此 `cargo check
//! --lib` / `cargo test --lib` 能覆盖除真实 UAC/光驱之外的全部代码）：
//!
//! ```text
//! main() → run_helper(args) → parse_helper_args
//!                           → current_user_sid_string → helper_pipe_name
//!                           → 单实例互斥 → 父进程看门狗线程
//!                           → PipeServer::accept → accept_hello（token/版本）
//!                           → HelperServer<RealScsiBackend>::handle_wire（逐条 JSON）
//! ```
//!
//! # 退出码（稳定契约，便于排障/安装器判断）
//!
//! | 码 | 含义 |
//! |---|---|
//! | 0 | 正常退出（收到已认证连接上的 `shutdown` 控制帧，或已认证连接断开后单次服务结束） |
//! | 2 | 已有实例在运行（单实例互斥命中），新实例立即退出 |
//! | 3 | 启动参数非法（缺 `--session-token`/`--parent-pid`、token 格式错、未知参数） |
//! | 4 | 环境不可用（取不到父进程/自身用户 SID / 无法创建管道 / 父进程已不存在） |
//! | 5 | 父进程已退出（看门狗触发，helper 自行结束，避免管理员进程常驻） |
//! | 6 | 致命错误（连续管道错误、同名管道被冒名占用等） |
//!
//! # 跨 UAC 边界的退出协议
//!
//! 主程序通过 `ShellExecuteExW("runas")` 启动的 helper 进程句柄只有
//! `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION` 权限，**没有** `PROCESS_TERMINATE`，
//! `TerminateProcess` 必然 `ERROR_ACCESS_DENIED`。因此受控重启/应用退出统一走：
//!
//! 1. 主程序在已认证连接上发送 `{"control":"shutdown"}`；
//! 2. helper 写 ack 并 `FlushFileBuffers` 后以 [`HELPER_EXIT_OK`] 退出（见
//!    [`serve_connection`]）；
//! 3. 主程序有界等待进程句柄；只有 `TerminateProcess` 真的返回非 0 时才再等待（旧实现
//!    无条件等 5s 是退出卡顿/重启死锁的根因）。
//!
//! 为避免“旧 helper 持有单实例互斥 + 管道、新 helper 以退出码 2 立即退出”的死锁，
//! helper 只服务**一次**已认证连接：连接结束（ack 后退出、或客户端断开）即退出 0。
//!
//! # 安全边界
//!
//! - `--allow-nv-write` 是**进程级** NV 写入门禁（默认关闭；与请求级 `allowNvWrite`
//!   构成双门禁，见 [`super::helper::HelperConfig`]）；
//! - `--session-token` 必须由主程序在启动前随机生成并传入；helper 只接受携带该 token 的
//!   连接（[`super::helper_pipe::validate_hello`]）；
//! - 管道名与 DACL 以**父进程用户 SID** 为准（[`helper_pipe::process_user_sid_string`]），
//!   标准用户 OTS 提权（输入管理员凭据）时 helper 自身令牌用户是管理员而主程序是标准
//!   用户，只有按父进程 SID 才能互连；
//! - helper **不主动**打开光驱：只在收到已通过白名单/门禁/身份校验的请求时由
//!   [`RealScsiBackend`] 打开设备，处理完立即关闭；
//! - 父进程退出即自杀（看门狗），避免 UAC 提权进程长期残留；
//! - 本模块的单测不启动 helper、不弹 UAC、不访问设备（`run_helper` 只在真实进程里调用）。
//!
//! # 未实现（见 R45 报告「未决」）
//!
//! helper exe 的 `requireAdministrator` manifest 需要 `build.rs`/资源脚本在链接期嵌入，
//! 而本任务文件范围不含 `Cargo.toml`/`build.rs`；当前由主程序 `ShellExecuteExW` +
//! `"runas"` 显式提权（用户仍会看到 UAC 提示），manifest 加固留待打包阶段。

use std::fmt;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::helper::{HelperServer, NV_WRITE_FLAG, RealScsiBackend};
#[cfg(windows)]
use super::helper::HelperConfig;
use super::helper_pipe::{
    self, HELPER_EXE_NAME, HelperPipeError, SERVER_IDLE_TIMEOUT,
};
#[cfg(any(debug_assertions, test))]
use super::helper_pipe::HELPER_EXE_ENV;
#[cfg(windows)]
use super::helper_pipe::{HELLO_TIMEOUT, PipeServer};

// ─────────────────────────────────────────────────────────────────────────────
// 退出码 / 常量
// ─────────────────────────────────────────────────────────────────────────────

/// 正常退出。
pub const HELPER_EXIT_OK: i32 = 0;
/// 已有实例在运行。
pub const HELPER_EXIT_ALREADY_RUNNING: i32 = 2;
/// 启动参数非法。
pub const HELPER_EXIT_INVALID_ARGS: i32 = 3;
/// 环境不可用（SID/管道/父进程）。
pub const HELPER_EXIT_ENVIRONMENT: i32 = 4;
/// 父进程已退出（看门狗）。
pub const HELPER_EXIT_PARENT_EXITED: i32 = 5;
/// 致命错误。
pub const HELPER_EXIT_FATAL: i32 = 6;

/// helper 日志文件名（`%LOCALAPPDATA%\Blushift\logs\` 下）。
pub const HELPER_LOG_FILE: &str = "drive-helper.log";
/// 日志超过该字节数时滚动为 `.1`（保留一份旧日志，避免无限增长）。
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// 连续管道 accept 错误达到该次数后 fatal 退出（避免热循环）。
const MAX_CONSECUTIVE_ACCEPT_ERRORS: u32 = 10;

/// 主程序发出 `shutdown` 控制帧后，等待 helper 进程退出的上限。
///
/// helper 正常情况下会立即自退出；该上限只用于兜底判断“是否还需要强杀”（跨 UAC 边界
/// `TerminateProcess` 通常无权，因此**不能**无条件等待 5s，否则退出卡顿/重启死锁）。
pub const HELPER_SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// helper 启动后等待**首个已认证连接**的宽限期；超时以 [`HELPER_EXIT_OK`] 自退出。
///
/// 防“主程序启动 helper 后连接失败/放弃”留下孤儿 helper 长期占用单实例互斥与管道
/// （否则新 helper 因 `ERROR_ALREADY_EXISTS` 以退出码 2 退出，主程序永久 `HELPER_AUTH_FAILED`）。
pub const HELPER_FIRST_CONNECT_GRACE: Duration = Duration::from_secs(60);

// ─────────────────────────────────────────────────────────────────────────────
// 启动参数
// ─────────────────────────────────────────────────────────────────────────────

/// 已解析的 helper 启动参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperArgs {
    /// 进程级 NV 写入门禁（`--allow-nv-write` 精确 token）。
    pub allow_nv_write: bool,
    /// 一次性会话 token（32..=64 个十六进制字符）。
    pub session_token: String,
    /// 主程序进程 id（父进程看门狗；父进程退出则 helper 退出）。
    pub parent_pid: u32,
}

/// 启动参数错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperArgsError {
    /// 人类可读原因。
    pub message: String,
}

impl fmt::Display for HelperArgsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HelperArgsError {}

/// 解析 helper 启动参数（严格：未知参数/重复参数/缺字段一律报错，不做“尽力而为”）。
///
/// 用法：`parse_helper_args(std::env::args().skip(1))`。
pub fn parse_helper_args<I, S>(args: I) -> Result<HelperArgs, HelperArgsError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut allow_nv_write = false;
    let mut session_token: Option<String> = None;
    let mut parent_pid: Option<u32> = None;

    let mut iterator = args.into_iter();
    while let Some(argument) = iterator.next() {
        let argument = argument.as_ref();
        match argument {
            NV_WRITE_FLAG => {
                if allow_nv_write {
                    return Err(HelperArgsError {
                        message: format!("重复参数 {NV_WRITE_FLAG}"),
                    });
                }
                allow_nv_write = true;
            }
            "--session-token" => {
                if session_token.is_some() {
                    return Err(HelperArgsError {
                        message: "重复参数 --session-token".to_string(),
                    });
                }
                let value = iterator.next().ok_or_else(|| HelperArgsError {
                    message: "--session-token 缺少取值".to_string(),
                })?;
                let value = value.as_ref().to_string();
                if !helper_pipe::is_valid_session_token(&value) {
                    return Err(HelperArgsError {
                        message: "--session-token 格式非法（需要 32..=64 个十六进制字符）"
                            .to_string(),
                    });
                }
                session_token = Some(value);
            }
            "--parent-pid" => {
                if parent_pid.is_some() {
                    return Err(HelperArgsError {
                        message: "重复参数 --parent-pid".to_string(),
                    });
                }
                let value = iterator.next().ok_or_else(|| HelperArgsError {
                    message: "--parent-pid 缺少取值".to_string(),
                })?;
                let value = value.as_ref();
                let parsed = value.parse::<u32>().map_err(|_| HelperArgsError {
                    message: format!("--parent-pid {value:?} 不是合法进程 id"),
                })?;
                if parsed == 0 {
                    return Err(HelperArgsError {
                        message: "--parent-pid 不能为 0".to_string(),
                    });
                }
                parent_pid = Some(parsed);
            }
            other => {
                return Err(HelperArgsError {
                    message: format!(
                        "未知参数 {other:?}；允许：{NV_WRITE_FLAG} / --session-token <hex> / --parent-pid <pid>"
                    ),
                });
            }
        }
    }

    let session_token = session_token.ok_or_else(|| HelperArgsError {
        message:
            "缺少 --session-token <hex>（必须由启动 helper 的主程序随机生成并传入，防本机冒用）"
                .to_string(),
    })?;
    let parent_pid = parent_pid.ok_or_else(|| HelperArgsError {
        message: "缺少 --parent-pid <pid>（父进程退出后 helper 必须自行结束）".to_string(),
    })?;
    Ok(HelperArgs {
        allow_nv_write,
        session_token,
        parent_pid,
    })
}

/// 构造 helper 命令行参数（与 [`parse_helper_args`] 严格互逆；供启动侧/单测共用）。
pub fn build_helper_arguments(
    allow_nv_write: bool,
    session_token: &str,
    parent_pid: u32,
) -> String {
    let mut arguments = format!("--session-token {session_token} --parent-pid {parent_pid}");
    if allow_nv_write {
        arguments.push(' ');
        arguments.push_str(NV_WRITE_FLAG);
    }
    arguments
}

// ─────────────────────────────────────────────────────────────────────────────
// 路径（helper exe / 日志）
// ─────────────────────────────────────────────────────────────────────────────

/// 在给定应用 exe 目录中查找 helper exe（同目录发布；不访问设备）。
pub fn helper_exe_path_in(application_dir: &Path) -> Option<PathBuf> {
    let candidate = application_dir.join(HELPER_EXE_NAME);
    candidate.is_file().then_some(candidate)
}

/// 解析 helper exe 路径：`BLUSHIFT_HELPER_EXE` 覆盖（**仅 debug/测试构建**）→ 当前 exe 同目录。
///
/// Release 构建**忽略**环境变量：`helper_exe_path()` 是 `ShellExecuteExW("runas")` 的提权目标
/// 来源，若允许 Release 读取用户环境变量，非提权进程就能诱导主程序对任意 exe 弹 UAC
/// （与 `COMMAND-CONTRACT.md` §11.7「仅供开发期覆盖」不符，审查 Major）。
///
/// 返回 `None` = 未部署/未构建（主程序应报 `[HELPER_EXE_NOT_FOUND]`）。
pub fn helper_exe_path() -> Option<PathBuf> {
    #[cfg(any(debug_assertions, test))]
    {
        if let Some(raw) = std::env::var_os(HELPER_EXE_ENV) {
            if !raw.is_empty() {
                let override_path = PathBuf::from(raw);
                if override_path.is_file() {
                    return Some(override_path);
                }
            }
        }
    }
    let current = std::env::current_exe().ok()?;
    helper_exe_path_in(current.parent()?)
}

/// `%LOCALAPPDATA%\Blushift\logs`（helper 日志目录；缺失 `LOCALAPPDATA` 为 `None`）。
pub fn helper_log_dir_for(local_app_data: Option<&Path>) -> Option<PathBuf> {
    let root = local_app_data?;
    (!root.as_os_str().is_empty()).then(|| root.join("Blushift").join("logs"))
}

/// 当前用户的 helper 日志目录。
pub fn helper_log_dir() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    helper_log_dir_for(local_app_data.as_deref())
}

/// helper 日志文件路径。
pub fn helper_log_path() -> Option<PathBuf> {
    helper_log_dir().map(|dir| dir.join(HELPER_LOG_FILE))
}

// ─────────────────────────────────────────────────────────────────────────────
// 日志（追加写；超限滚动一份 .1；失败退化为 eprintln）
// ─────────────────────────────────────────────────────────────────────────────

/// helper 文件日志（**线程安全**：文件打开/滚动/写入在进程内互斥，避免并发滚动与
/// 交错写；helper 内并发写来自主线程与看门狗/连接宽限线程）。
#[derive(Debug, Clone)]
pub struct HelperLogger {
    path: Option<PathBuf>,
    write_lock: std::sync::Arc<std::sync::Mutex<()>>,
}

impl HelperLogger {
    /// 使用当前用户日志路径（无 `%LOCALAPPDATA%` 时退化为 stderr）。
    pub fn new() -> Self {
        Self::with_path(helper_log_path())
    }

    /// 指定路径（单测用临时目录）。
    pub fn with_path(path: Option<PathBuf>) -> Self {
        Self {
            path,
            write_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }

    /// 日志文件路径（诊断/测试）。
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 追加一条日志（`[epoch秒] [LEVEL] pid=… 消息`）。
    ///
    /// 滚动 + 写入在同一把锁内完成，并发线程不会交错半行或重复滚动。
    pub fn log(&self, level: &str, message: impl AsRef<str>) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let line = format!(
            "[{timestamp}] [{level}] pid={} {}\n",
            std::process::id(),
            message.as_ref()
        );
        let Some(path) = &self.path else {
            eprint!("{line}");
            return;
        };
        // 中毒恢复：日志互斥中毒不应让 helper 停止服务。
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                eprintln!("helper 日志目录创建失败（{error}）：{line}");
                return;
            }
        }
        // 超过上限时滚动为 .1（尽力而为；失败不阻塞 helper）。
        if let Ok(metadata) = std::fs::metadata(path) {
            if metadata.len() > MAX_LOG_BYTES {
                let rotated = path.with_extension("log.1");
                let _ = std::fs::remove_file(&rotated);
                let _ = std::fs::rename(path, &rotated);
            }
        }
        use std::io::Write as _;
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            Ok(mut file) => {
                let _ = file.write_all(line.as_bytes());
            }
            Err(error) => eprintln!("helper 日志写入失败（{error}）：{line}"),
        }
    }
}

impl Default for HelperLogger {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 单实例 / 进程句柄 / UAC 启动
// ─────────────────────────────────────────────────────────────────────────────

/// 单实例互斥名（`Local\` 命名空间 = 当前登录会话；跨会话同名管道仍由管道独占兜底）。
pub fn single_instance_name(sid: &str) -> String {
    format!("Local\\BlushiftDriveHelper-{sid}")
}

/// 已启动的 helper 进程（持有 `ShellExecuteEx` 返回的进程句柄；父进程退出后由看门狗兜底）。
#[derive(Debug)]
pub struct HelperProc {
    /// helper 进程 id。
    pub pid: u32,
    /// 进程句柄（`ShellExecuteEx` + `SEE_MASK_NOCLOSEPROCESS` 返回；`None` = 测试替身）。
    pub(crate) process_handle: Option<ProcessHandle>,
}

impl HelperProc {
    /// 进程是否仍存活（`WaitForSingleObject(handle, 0)`；无句柄的测试替身视为存活）。
    pub fn is_alive(&self) -> bool {
        match &self.process_handle {
            Some(handle) => handle.is_signaled() == Some(false),
            None => true,
        }
    }

    /// 有界等待进程退出；`true` = 已在 `timeout` 内退出（测试替身视为已退出）。
    pub fn wait_for_exit(&self, timeout: Duration) -> bool {
        match &self.process_handle {
            Some(handle) => handle.wait_for_exit(timeout),
            None => true,
        }
    }

    /// 优雅退出后的兜底清理：先有界等待自退出，超时后才尝试 `TerminateProcess`。
    ///
    /// 跨 UAC 边界 `TerminateProcess` 通常以 `ERROR_ACCESS_DENIED` 失败——**只有成功时**
    /// 才再等待，避免旧实现无条件 `WaitForSingleObject(5s)` 造成的退出卡顿/重启死锁。
    pub fn terminate(&self) {
        if self.wait_for_exit(HELPER_SHUTDOWN_WAIT) {
            return;
        }
        if let Some(handle) = &self.process_handle {
            if handle.force_terminate() {
                handle.wait_for_exit(HELPER_SHUTDOWN_WAIT);
            }
        }
    }
}

/// Windows 进程句柄（`Drop` 时 `CloseHandle`）。
#[derive(Debug)]
pub(crate) struct ProcessHandle {
    raw: usize,
}

impl ProcessHandle {
    /// 从原始句柄接管所有权（非空）。
    fn from_raw(raw: *mut core::ffi::c_void) -> Self {
        Self { raw: raw as usize }
    }

    fn as_raw(&self) -> *mut core::ffi::c_void {
        self.raw as *mut core::ffi::c_void
    }

    /// `WaitForSingleObject(handle, 0)`：`Some(true)` = 已退出/signaled。
    fn is_signaled(&self) -> Option<bool> {
        self.wait(Duration::ZERO)
    }

    /// `WaitForSingleObject(handle, ms)` → `Some(true)` = 已退出；`Some(false)` = 超时。
    fn wait(&self, timeout: Duration) -> Option<bool> {
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn WaitForSingleObject(handle: *mut core::ffi::c_void, milliseconds: u32) -> u32;
            }
            /// `WAIT_OBJECT_0`。
            const WAIT_OBJECT_0: u32 = 0;
            /// `WAIT_TIMEOUT`。
            const WAIT_TIMEOUT: u32 = 258;
            // `u32::MAX` 是 `INFINITE`（无限等待）：超时 clamp 必须留 1 的余量，避免调用方
            // 传入超大 Duration 时把有界等待变成无限等待（审查 Nit）。
            let milliseconds = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
            // SAFETY: raw 是 ShellExecuteEx 返回（或 OpenProcess 打开）的合法进程句柄，
            // 本结构持有所有权；WaitForSingleObject 不保留指针。
            match unsafe { WaitForSingleObject(self.as_raw(), milliseconds) } {
                WAIT_OBJECT_0 => Some(true),
                WAIT_TIMEOUT => Some(false),
                _ => None,
            }
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            None
        }
    }

    fn wait_for_exit(&self, timeout: Duration) -> bool {
        self.wait(timeout) == Some(true)
    }

    /// `TerminateProcess`；返回 `true` 仅当调用成功（跨完整性级别通常 `false`）。
    fn force_terminate(&self) -> bool {
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn TerminateProcess(handle: *mut core::ffi::c_void, exit_code: u32) -> i32;
            }
            // SAFETY: raw 是合法进程句柄；TerminateProcess 不保留指针。
            unsafe { TerminateProcess(self.as_raw(), 1) != 0 }
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
            }
            if self.raw != 0 {
                // SAFETY: raw 由本结构独占，Drop 时关闭一次。
                unsafe {
                    CloseHandle(self.as_raw());
                }
            }
        }
    }
}

/// COM 单线程套间守卫（`CoInitializeEx(COINIT_APARTMENTTHREADED)` / `CoUninitialize`）。
///
/// `ShellExecuteExW` 在 `SEE_MASK_NOASYNC` 下可能使用 COM 代理，调用线程应先初始化 COM；
/// 已初始化（`S_FALSE`）时按引用计数配对 `CoUninitialize`，`RPC_E_CHANGED_MODE`（线程已是
/// MTA）则沿用现有套间且不做反初始化。
#[cfg(windows)]
#[derive(Debug)]
struct ComApartment {
    uninitialize: bool,
}

#[cfg(windows)]
impl ComApartment {
    fn init() -> Self {
        use core::ffi::c_void;

        #[link(name = "ole32")]
        unsafe extern "system" {
            fn CoInitializeEx(reserved: *mut c_void, co_init: u32) -> i32;
        }
        /// `COINIT_APARTMENTTHREADED`。
        const COINIT_APARTMENTTHREADED: u32 = 0x0000_0002;

        // SAFETY: CoInitializeEx 只初始化当前线程的 COM 套间，不保留指针。
        let hr = unsafe { CoInitializeEx(core::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
        // S_OK(0)/S_FALSE(1) 都表示本次调用成功（后者为已初始化，仍配对 CoUninitialize）；
        // 负数（含 RPC_E_CHANGED_MODE = 0x80010106）表示未获得初始化计数，不能反初始化。
        Self {
            uninitialize: hr >= 0,
        }
    }
}

#[cfg(windows)]
impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.uninitialize {
            #[link(name = "ole32")]
            unsafe extern "system" {
                fn CoUninitialize();
            }
            // SAFETY: 仅在 CoInitializeEx 返回成功（含 S_FALSE）时配对调用。
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// helper 启动失败（UAC 取消/拒绝/未找到 exe）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperLaunchError {
    /// 未找到 helper 可执行文件（未构建/未随应用部署）。
    ExeNotFound,
    /// 用户在 UAC 提示中取消（`ERROR_CANCELLED=1223`）。
    UacCancelled,
    /// 提权被系统策略拒绝（`ERROR_ACCESS_DENIED=5` 等）。
    AccessDenied {
        /// Win32 错误码。
        win32: Option<u32>,
        /// 人类可读原因。
        message: String,
    },
    /// 其它 ShellExecute 失败。
    ShellFailure {
        /// Win32 错误码。
        win32: Option<u32>,
        /// 人类可读原因。
        message: String,
    },
    /// 会话 token 格式非法：拒绝把它拼进提权 helper 的命令行（参数注入防护）。
    InvalidSessionToken {
        /// 人类可读原因（不含 token 原文）。
        message: String,
    },
}

impl fmt::Display for HelperLaunchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExeNotFound => formatter.write_str(
                "未找到驱动模式助手可执行文件（blushift-drive-helper.exe）：请确认与主程序同目录",
            ),
            Self::UacCancelled => formatter
                .write_str("用户在 UAC 提示中取消了提权请求：驱动模式需要管理员权限；可稍后重试"),
            Self::AccessDenied { win32, message } => match win32 {
                Some(code) => write!(formatter, "提权被拒绝（Win32 {code}）：{message}"),
                None => write!(formatter, "提权被拒绝：{message}"),
            },
            Self::ShellFailure { win32, message } => match win32 {
                Some(code) => write!(formatter, "启动驱动模式助手失败（Win32 {code}）：{message}"),
                None => write!(formatter, "启动驱动模式助手失败：{message}"),
            },
            Self::InvalidSessionToken { message } => {
                write!(
                    formatter,
                    "拒绝启动驱动模式助手（会话 token 非法）：{message}"
                )
            }
        }
    }
}

impl std::error::Error for HelperLaunchError {}

/// 用 `ShellExecuteExW` + `lpVerb = "runas"` 启动提权 helper（会触发系统 UAC 提示）。
///
/// - 成功返回 [`HelperProc`]（含进程句柄，可检测存活/终止）；
/// - 用户取消 → [`HelperLaunchError::UacCancelled`]；
/// - 不在单测中调用（会弹真实 UAC；单测只覆盖参数构造/错误映射的纯逻辑）。
#[cfg(windows)]
pub fn launch_helper(
    allow_nv_write: bool,
    session_token: &str,
) -> Result<HelperProc, HelperLaunchError> {
    use core::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteExW(execute_info: *mut ShellExecuteInfoW) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetProcessId(process: *mut c_void) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// `SHELLEXECUTEINFOW`（`shellapi.h`，x64）。
    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: u32,
        h_icon_or_monitor: *mut c_void,
        h_process: *mut c_void,
    }

    /// `SEE_MASK_NOCLOSEPROCESS`。
    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    /// `SEE_MASK_NOASYNC`（调用线程保持到操作完成，UAC 对话框期间不会丢上下文）。
    const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
    /// `SW_HIDE`（helper 无窗口）。
    const SW_HIDE: i32 = 0;
    /// `ERROR_CANCELLED`。
    const ERROR_CANCELLED: i32 = 1223;
    /// `ERROR_ACCESS_DENIED`。
    const ERROR_ACCESS_DENIED: i32 = 5;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// `OsStr` → NUL 结尾 UTF-16（**无损**；`Path::display().to_string()` 对非法 UTF-16
    /// 文件名会替换字符，导致启动路径错误）。
    fn wide_os(value: &std::ffi::OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    // COM 初始化（ShellExecuteEx 可能在内部走 COM 代理；blocking 线程池线程通常未初始化）。
    // `SEE_MASK_NOASYNC` 下仍应在 STA 里调用，避免偶发 `CO_E_NOTINITIALIZED`。
    let _com = ComApartment::init();

    // 防命令行参数注入：token 由主程序随机生成，但入口仍严格校验格式，绝不把任意文本
    // 拼进 `ShellExecuteExW` 的 lpParameters（审查 Nit）。
    if !helper_pipe::is_valid_session_token(session_token) {
        return Err(HelperLaunchError::InvalidSessionToken {
            message: format!(
                "必须为 32..=64 个十六进制字符（当前长度 {}）",
                session_token.len()
            ),
        });
    }

    let exe = helper_exe_path().ok_or(HelperLaunchError::ExeNotFound)?;
    let parent_dir = exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let arguments = build_helper_arguments(allow_nv_write, session_token, std::process::id());
    let verb = wide("runas");
    let file = wide_os(exe.as_os_str());
    let parameters = wide(&arguments);
    let directory = wide_os(parent_dir.as_os_str());

    let mut info = ShellExecuteInfoW {
        cb_size: core::mem::size_of::<ShellExecuteInfoW>() as u32,
        f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        hwnd: std::ptr::null_mut(),
        lp_verb: verb.as_ptr(),
        lp_file: file.as_ptr(),
        lp_parameters: parameters.as_ptr(),
        lp_directory: directory.as_ptr(),
        n_show: SW_HIDE,
        h_inst_app: std::ptr::null_mut(),
        lp_id_list: std::ptr::null_mut(),
        lp_class: std::ptr::null(),
        hkey_class: std::ptr::null_mut(),
        dw_hot_key: 0,
        h_icon_or_monitor: std::ptr::null_mut(),
        h_process: std::ptr::null_mut(),
    };
    // SAFETY: info 的字符串指针都指向本函数栈上存活的 Vec<u16>；ShellExecuteExW 不保留它们。
    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        let win32 = error.raw_os_error();
        return Err(match win32 {
            Some(ERROR_CANCELLED) => HelperLaunchError::UacCancelled,
            Some(ERROR_ACCESS_DENIED) => HelperLaunchError::AccessDenied {
                win32: win32.map(|code| code as u32),
                message: error.to_string(),
            },
            _ => HelperLaunchError::ShellFailure {
                win32: win32.map(|code| code as u32),
                message: error.to_string(),
            },
        });
    }
    if info.h_process.is_null() {
        return Err(HelperLaunchError::ShellFailure {
            win32: None,
            message: "ShellExecuteExW 成功但未返回进程句柄".to_string(),
        });
    }
    // SAFETY: h_process 是 ShellExecuteEx 创建的进程句柄（SEE_MASK_NOCLOSEPROCESS）；所有权转移给
    // ProcessHandle（Drop 时 CloseHandle）。
    let pid = unsafe { GetProcessId(info.h_process) };
    if pid == 0 {
        // 先捕获错误码再 CloseHandle（CloseHandle 会覆盖 GetLastError）。
        let error = std::io::Error::last_os_error();
        // SAFETY: 句柄归属尚未转移，本分支关闭它，避免泄漏。
        unsafe {
            CloseHandle(info.h_process);
        }
        return Err(HelperLaunchError::ShellFailure {
            win32: error.raw_os_error().map(|code| code as u32),
            message: "无法获取 helper 进程 id".to_string(),
        });
    }
    Ok(HelperProc {
        pid,
        process_handle: Some(ProcessHandle::from_raw(info.h_process)),
    })
}

/// 非 Windows：不支持 UAC 启动。
#[cfg(not(windows))]
pub fn launch_helper(
    _allow_nv_write: bool,
    _session_token: &str,
) -> Result<HelperProc, HelperLaunchError> {
    Err(HelperLaunchError::ShellFailure {
        win32: None,
        message: "仅 Windows 支持 ShellExecuteExW runas".to_string(),
    })
}

#[cfg(test)]
impl HelperProc {
    /// 测试替身（无进程句柄；`is_alive` 恒为 true，`terminate` 由 mock launcher 记录）。
    pub(crate) fn for_test(pid: u32) -> Self {
        Self {
            pid,
            process_handle: None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// helper 主循环（仅由 bin 调用；单测不执行）
// ─────────────────────────────────────────────────────────────────────────────

/// helper 进程入口（bin 的 `main` 调用）：返回进程退出码。
pub fn run_helper<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    #[cfg(not(windows))]
    {
        let _ = args;
        eprintln!("驱动模式助手仅支持 Windows");
        HELPER_EXIT_ENVIRONMENT
    }
    #[cfg(windows)]
    {
        run_helper_windows(args)
    }
}

#[cfg(windows)]
fn run_helper_windows<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let parsed = match parse_helper_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("驱动模式助手启动参数非法：{error}");
            return HELPER_EXIT_INVALID_ARGS;
        }
    };
    let logger = HelperLogger::new();
    logger.log("INFO", "驱动模式助手启动");
    logger.log(
        "INFO",
        format!(
            "NV 写入门禁：{}；父进程 pid：{}",
            if parsed.allow_nv_write {
                "允许（--allow-nv-write）"
            } else {
                "只读"
            },
            parsed.parent_pid
        ),
    );

    let logger_handle = std::sync::Arc::new(logger);

    // 管道名/DACL 以**父进程用户 SID** 为准：标准用户 OTS 提权（输入管理员凭据）时 helper
    // 自身令牌用户是管理员 SID，只有父进程 SID 才与主程序一致（否则 15s 后必 CONNECT_TIMEOUT）。
    let own_sid = match helper_pipe::current_user_sid_string() {
        Ok(sid) => sid,
        Err(error) => {
            logger_handle.log("ERROR", format!("获取自身用户 SID 失败：{error}"));
            return HELPER_EXIT_ENVIRONMENT;
        }
    };
    let sid = match helper_pipe::process_user_sid_string(parsed.parent_pid) {
        Ok(sid) => sid,
        Err(error) => {
            logger_handle.log(
                "ERROR",
                format!(
                    "获取父进程用户 SID 失败（pid={}）：{error}",
                    parsed.parent_pid
                ),
            );
            return HELPER_EXIT_ENVIRONMENT;
        }
    };
    if sid != own_sid {
        logger_handle.log(
            "INFO",
            format!("检测到 OTS 提权：主程序用户 SID {sid}，helper 令牌用户 SID {own_sid}"),
        );
    }
    let pipe_name = match helper_pipe::helper_pipe_name(&sid) {
        Ok(name) => name,
        Err(error) => {
            logger_handle.log("ERROR", format!("构造管道名失败：{error}"));
            return HELPER_EXIT_ENVIRONMENT;
        }
    };

    // 单实例：已有 helper 在跑时立即退出（主程序重连旧实例；正常路径由主程序按需重启）。
    let _instance = match SingleInstance::acquire(&single_instance_name(&sid)) {
        Ok(Some(instance)) => instance,
        Ok(None) => {
            logger_handle.log("INFO", "已有驱动模式助手实例在运行，本实例退出");
            return HELPER_EXIT_ALREADY_RUNNING;
        }
        Err(error) => {
            logger_handle.log("ERROR", format!("创建单实例互斥失败：{error}"));
            return HELPER_EXIT_ENVIRONMENT;
        }
    };

    if let Err(error) =
        spawn_parent_watchdog(parsed.parent_pid, std::sync::Arc::clone(&logger_handle))
    {
        logger_handle.log("ERROR", format!("父进程看门狗启动失败：{error}"));
        return HELPER_EXIT_ENVIRONMENT;
    }
    let first_connect_grace =
        spawn_first_connect_grace_watchdog(std::sync::Arc::clone(&logger_handle));

    let mut pipe_server = match PipeServer::new(&pipe_name, &sid) {
        Ok(server) => server,
        Err(error) => {
            logger_handle.log("ERROR", format!("创建命名管道服务器失败：{error}"));
            return HELPER_EXIT_ENVIRONMENT;
        }
    };
    logger_handle.log(
        "INFO",
        format!("监听命名管道：{pipe_name}（显式 DACL 已应用；父进程用户 SID 授权）"),
    );

    let mut server = HelperServer::new(
        RealScsiBackend::new(),
        HelperConfig::new(parsed.allow_nv_write),
    );
    let mut consecutive_accept_errors: u32 = 0;
    loop {
        let mut connection = match pipe_server.accept() {
            Ok(connection) => {
                consecutive_accept_errors = 0;
                connection
            }
            Err(error) => {
                consecutive_accept_errors += 1;
                logger_handle.log("ERROR", format!("accept 客户端失败：{error}"));
                if consecutive_accept_errors >= MAX_CONSECUTIVE_ACCEPT_ERRORS {
                    logger_handle.log("ERROR", "连续 accept 失败过多，helper 退出");
                    return HELPER_EXIT_FATAL;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        };

        match connection.accept_hello(&parsed.session_token, HELLO_TIMEOUT, parsed.allow_nv_write) {
            Ok(()) => {
                // 已认证连接：单次服务后退出，防旧 helper 长期占用单实例互斥/管道导致
                // “新 helper 退出码 2 + 旧 helper token 不符”的永久不可用。
                first_connect_grace.mark_connected();
                logger_handle.log("INFO", "客户端握手通过，开始处理请求");
                let outcome = serve_connection(&mut connection, &mut server, &logger_handle);
                match outcome {
                    ServeOutcome::ShutdownRequested(exit_code) => {
                        logger_handle.log("INFO", format!("收到优雅退出请求，退出码 {exit_code}"));
                        drop(connection);
                        return exit_code;
                    }
                    ServeOutcome::ClientDisconnected => {
                        logger_handle.log(
                            "INFO",
                            "已认证连接结束（客户端断开/空闲超时），helper 退出以释放单实例",
                        );
                        drop(connection);
                        return HELPER_EXIT_OK;
                    }
                }
            }
            Err(error) => {
                logger_handle.log("WARN", format!("拒绝未认证连接：{error}"));
                // 连接守卫在此 Drop：DisconnectNamedPipe 后继续接受下一个连接（允许真正主程序重试）。
            }
        }
    }
}

/// 单次已认证连接的服务结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServeOutcome {
    /// 收到 `shutdown` 控制帧（ack 已**有界刷盘**）；携带 helper 退出码。
    ShutdownRequested(i32),
    /// 客户端断开/空闲超时/协议端子结束。
    ClientDisconnected,
}

/// 单连接请求循环：逐行读取 → 控制帧或 [`HelperServer::handle_wire`] → 逐行写回。
///
/// 控制帧只在**握手成功后的连接**上处理；遇到 `shutdown` 时写 ack 并做**有界刷盘**
/// （[`helper_pipe::PipeServerConnection::flush`] 自带超时看门狗，不会因客户端不读 ack
/// 而永久阻塞），返回 [`ServeOutcome::ShutdownRequested`]。
/// 设备 I/O 只在 `handle_wire` 内部发生（真实后端）；单测不会调用本函数。
fn serve_connection(
    connection: &mut helper_pipe::PipeServerConnection<'_>,
    server: &mut HelperServer<RealScsiBackend>,
    logger: &HelperLogger,
) -> ServeOutcome {
    loop {
        match connection.read_line(SERVER_IDLE_TIMEOUT) {
            Ok(line) => {
                if line.is_empty() {
                    logger.log("WARN", "收到空请求行，断开连接");
                    return ServeOutcome::ClientDisconnected;
                }
                // 控制帧优先识别（业务请求的 deny_unknown_fields 会拒绝 control 字段）。
                match helper_pipe::try_decode_control(&line) {
                    Ok(Some(control)) => {
                        if !control.is_supported() {
                            logger
                                .log("WARN", format!("收到不支持的控制帧：{:?}", control.control));
                            let ack = helper_pipe::PipeControlAck::rejected(
                                &control.control,
                                "不支持的控制帧",
                            );
                            if let Ok(encoded) = helper_pipe::encode_control_ack(&ack) {
                                let _ = connection.write_line(&encoded);
                                let _ = connection.flush();
                            }
                            return ServeOutcome::ClientDisconnected;
                        }
                        logger.log("INFO", format!("收到控制帧：{:?}", control.control));
                        let ack = helper_pipe::PipeControlAck::shutdown_ok(HELPER_EXIT_OK);
                        let encoded = match helper_pipe::encode_control_ack(&ack) {
                            Ok(encoded) => encoded,
                            Err(error) => {
                                logger.log("ERROR", format!("shutdown ack 编码失败：{error}"));
                                return ServeOutcome::ClientDisconnected;
                            }
                        };
                        if let Err(error) = connection.write_line(&encoded) {
                            logger.log("WARN", format!("写 shutdown ack 失败：{error}"));
                            return ServeOutcome::ClientDisconnected;
                        }
                        if let Err(error) = connection.flush() {
                            logger.log("WARN", format!("shutdown ack 刷盘失败：{error}"));
                            return ServeOutcome::ClientDisconnected;
                        }
                        return ServeOutcome::ShutdownRequested(HELPER_EXIT_OK);
                    }
                    Ok(None) => {
                        let response = server.handle_wire(&line);
                        if let Err(error) = connection.write_line(&response) {
                            logger.log("WARN", format!("写响应失败，断开连接：{error}"));
                            return ServeOutcome::ClientDisconnected;
                        }
                    }
                    Err(error) => {
                        logger.log("WARN", format!("控制帧非法，断开连接：{error}"));
                        return ServeOutcome::ClientDisconnected;
                    }
                }
            }
            Err(HelperPipeError::Timeout { .. }) => {
                logger.log("INFO", "连接空闲超时，断开");
                return ServeOutcome::ClientDisconnected;
            }
            Err(error) => {
                logger.log("INFO", format!("读取请求结束（{}），断开连接", error));
                return ServeOutcome::ClientDisconnected;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Windows 单实例互斥 / 父进程看门狗 / 首连宽限看门狗
// ─────────────────────────────────────────────────────────────────────────────

/// 首个已认证连接标记（[`spawn_first_connect_grace_watchdog`] 返回）。
#[cfg(windows)]
#[derive(Debug, Clone)]
struct FirstConnectGrace {
    connected: std::sync::Arc<AtomicBool>,
}

#[cfg(windows)]
impl FirstConnectGrace {
    /// 标记已有客户端通过握手（看门狗随后不再触发退出）。
    fn mark_connected(&self) {
        self.connected.store(true, Ordering::SeqCst);
    }
}

/// 启动“首个已认证连接”宽限看门狗：在 [`HELPER_FIRST_CONNECT_GRACE`] 内没有任何客户端
/// 完成握手时，helper 以 [`HELPER_EXIT_OK`] 自行退出。
///
/// 场景：主程序启动 helper 后连接失败/放弃（超时、崩溃、用户过早关窗），若 helper 继续
/// 占用单实例互斥与管道，新 helper 会以退出码 2 立即退出，主程序连旧 helper 又因 token
/// 不同 `HELPER_AUTH_FAILED` —— 形成“重启前永久不可用”。宽限退出保证孤儿最多存活 60s。
///
/// 线程创建失败只记日志（helper 仍可服务，父进程看门狗兜底）。
#[cfg(windows)]
fn spawn_first_connect_grace_watchdog(logger: std::sync::Arc<HelperLogger>) -> FirstConnectGrace {
    let connected = std::sync::Arc::new(AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&connected);
    let thread_logger = std::sync::Arc::clone(&logger);
    let spawn_result = std::thread::Builder::new()
        .name("blushift-helper-first-connect".to_string())
        .spawn(move || {
            std::thread::sleep(HELPER_FIRST_CONNECT_GRACE);
            if !flag.load(Ordering::SeqCst) {
                thread_logger.log(
                    "WARN",
                    "启动宽限期内没有已认证连接，helper 自行退出以释放单实例互斥/管道",
                );
                std::process::exit(HELPER_EXIT_OK);
            }
        });
    if let Err(error) = spawn_result {
        logger.log(
            "WARN",
            format!("首连宽限看门狗线程创建失败（不影响主流程）：{error}"),
        );
    }
    FirstConnectGrace { connected }
}

#[cfg(windows)]
#[derive(Debug)]
struct SingleInstance {
    handle: *mut core::ffi::c_void,
}

#[cfg(windows)]
impl SingleInstance {
    /// 创建命名互斥；`Ok(None)` = 已有实例（`ERROR_ALREADY_EXISTS`）。
    fn acquire(name: &str) -> Result<Option<Self>, std::io::Error> {
        use core::ffi::c_void;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(
                attributes: *mut c_void,
                initial_owner: i32,
                name: *const u16,
            ) -> *mut c_void;
            fn CloseHandle(handle: *mut c_void) -> i32;
            fn SetLastError(error: u32);
        }
        /// `ERROR_ALREADY_EXISTS`。
        const ERROR_ALREADY_EXISTS: i32 = 183;

        let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // 先清零 last error：CreateMutexW 在“新建成功”时可能不写 last error，若沿用旧值
        // （其它 Win32 调用残留的 ERROR_ALREADY_EXISTS）会误判“已有实例”。
        // SAFETY: SetLastError 只写当前线程的 last error，无指针。
        unsafe {
            SetLastError(0);
        }
        // SAFETY: wide_name 以 NUL 结尾且在本调用期间存活；返回句柄由本结构 Drop 关闭。
        let handle = unsafe { CreateMutexW(core::ptr::null_mut(), 0, wide_name.as_ptr()) };
        let create_error = std::io::Error::last_os_error();
        if handle.is_null() {
            return Err(create_error);
        }
        if create_error.raw_os_error() == Some(ERROR_ALREADY_EXISTS) {
            // SAFETY: 句柄由本分支独占，立即关闭。
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self { handle }))
    }
}

#[cfg(windows)]
impl Drop for SingleInstance {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        if !self.handle.is_null() {
            // SAFETY: 句柄由本结构独占，Drop 时关闭一次。
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(windows)]
fn spawn_parent_watchdog(
    parent_pid: u32,
    logger: std::sync::Arc<HelperLogger>,
) -> Result<(), String> {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
    }
    /// `SYNCHRONIZE`。
    const SYNCHRONIZE: u32 = 0x0010_0000;
    /// `INFINITE`。
    const INFINITE: u32 = 0xFFFF_FFFF;

    // SAFETY: OpenProcess 只按 pid 打开句柄；句柄交给看门狗线程并在线程结束时关闭。
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, parent_pid) };
    if handle.is_null() {
        return Err(format!(
            "无法打开父进程 pid={parent_pid}（可能已退出）：{}",
            std::io::Error::last_os_error()
        ));
    }
    // 用 ProcessHandle 承担所有权：线程创建失败时闭包被丢弃 → 句柄随之关闭（不泄漏）。
    let guard = ProcessHandle::from_raw(handle);
    let spawn_result = std::thread::Builder::new()
        .name("blushift-helper-parent-watchdog".to_string())
        .spawn(move || {
            // SAFETY: guard 是 OpenProcess 返回的合法句柄，由本线程独占；WaitForSingleObject
            // 不保留指针。
            unsafe {
                WaitForSingleObject(guard.as_raw(), INFINITE);
            }
            drop(guard);
            logger.log("INFO", "父进程已退出，helper 自行结束");
            // 直接从看门狗线程结束进程：主线程可能阻塞在 ConnectNamedPipe/ReadFile，
            // 没有安全的方式让它立即返回（见 R38 §9 风险 1）。
            std::process::exit(HELPER_EXIT_PARENT_EXITED);
        });
    spawn_result
        .map(|_| ())
        .map_err(|error| format!("创建看门狗线程失败：{error}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（全部离线：不启动 helper、不弹 UAC、不访问设备）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── 启动参数 ─────────────────────────────────────────────────────────

    #[test]
    fn parse_helper_args_accepts_full_and_minimal_forms() {
        let token = helper_pipe::generate_session_token();
        let parsed = parse_helper_args([
            "--session-token".to_string(),
            token.clone(),
            "--parent-pid".to_string(),
            "4321".to_string(),
            NV_WRITE_FLAG.to_string(),
        ])
        .expect("完整参数");
        assert_eq!(
            parsed,
            HelperArgs {
                allow_nv_write: true,
                session_token: token.clone(),
                parent_pid: 4321,
            }
        );

        // 参数顺序不敏感；默认只读。
        let parsed = parse_helper_args(["--parent-pid", "1", "--session-token", token.as_str()])
            .expect("最小参数");
        assert!(!parsed.allow_nv_write);
        assert_eq!(parsed.parent_pid, 1);

        // 构造 ↔ 解析互逆（含/不含 NV flag）。
        let arguments = build_helper_arguments(true, &token, 99);
        let parsed = parse_helper_args(arguments.split_whitespace()).expect("互逆解析");
        assert!(parsed.allow_nv_write);
        assert_eq!(parsed.session_token, token);
        assert_eq!(parsed.parent_pid, 99);
        let arguments = build_helper_arguments(false, &token, 7);
        assert!(!arguments.contains(NV_WRITE_FLAG));
        assert!(
            !parse_helper_args(arguments.split_whitespace())
                .expect("互逆解析")
                .allow_nv_write
        );
    }

    #[test]
    fn parse_helper_args_rejects_invalid_forms() {
        let token = helper_pipe::generate_session_token();
        let cases: Vec<Vec<String>> = vec![
            vec![],
            vec!["--session-token".to_string(), token.clone()],
            vec!["--parent-pid".to_string(), "1".to_string()],
            vec![
                "--session-token".to_string(),
                token.clone(),
                "--parent-pid".to_string(),
                "0".to_string(),
            ],
            vec![
                "--session-token".to_string(),
                "bad-token".to_string(),
                "--parent-pid".to_string(),
                "1".to_string(),
            ],
            vec![
                "--session-token".to_string(),
                token.clone(),
                "--session-token".to_string(),
                token.clone(),
                "--parent-pid".to_string(),
                "1".to_string(),
            ],
            vec![
                "--session-token".to_string(),
                token.clone(),
                "--parent-pid".to_string(),
                "1".to_string(),
                "--session-token".to_string(),
            ],
            vec![
                "--session-token".to_string(),
                token.clone(),
                "--parent-pid".to_string(),
                "abc".to_string(),
            ],
            vec![
                "--session-token".to_string(),
                token.clone(),
                "--parent-pid".to_string(),
                "1".to_string(),
                "--unknown".to_string(),
            ],
            vec![
                "--session-token".to_string(),
                token,
                "--parent-pid".to_string(),
                "1".to_string(),
                NV_WRITE_FLAG.to_string(),
                NV_WRITE_FLAG.to_string(),
            ],
        ];
        for (index, arguments) in cases.iter().enumerate() {
            assert!(
                parse_helper_args(arguments.iter()).is_err(),
                "第 {index} 组应拒绝：{arguments:?}"
            );
        }
        // 单独 --session-token 缺值。
        assert!(parse_helper_args(["--session-token"]).is_err());
        // 单独 --parent-pid 缺值。
        assert!(parse_helper_args(["--parent-pid"]).is_err());
    }

    #[test]
    fn nv_flag_is_only_recognized_as_exact_token() {
        let token = helper_pipe::generate_session_token();
        for variant in [
            "--allow-nv-write=true",
            "--allow-nv-write=false",
            "allow-nv-write",
        ] {
            let parsed = parse_helper_args([
                "--session-token",
                token.as_str(),
                "--parent-pid",
                "1",
                variant,
            ]);
            assert!(parsed.is_err(), "{variant:?} 应作为未知参数拒绝");
        }
        let parsed = parse_helper_args([
            "--session-token",
            token.as_str(),
            "--parent-pid",
            "1",
            NV_WRITE_FLAG,
        ])
        .expect("精确 token");
        assert!(parsed.allow_nv_write);
    }

    // ── 路径 / 日志 ─────────────────────────────────────────────────────

    /// 测试用临时目录（Drop 清理）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "blushift-helper-process-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("创建临时目录");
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

    #[test]
    fn helper_exe_path_in_requires_same_directory_binary() {
        let root = TempDir::new("exe");
        assert_eq!(helper_exe_path_in(root.path()), None);
        let exe = root.path().join(HELPER_EXE_NAME);
        std::fs::write(&exe, b"stub").expect("写 helper stub");
        assert_eq!(helper_exe_path_in(root.path()), Some(exe));
    }

    #[test]
    fn helper_log_path_builds_localappdata_layout() {
        assert_eq!(helper_log_dir_for(None), None);
        let root = Path::new(r"C:\Users\Test\AppData\Local");
        let dir = helper_log_dir_for(Some(root)).expect("日志目录");
        assert_eq!(dir, root.join("Blushift").join("logs"));
        let path = dir.join(HELPER_LOG_FILE);
        assert!(path.ends_with(HELPER_LOG_FILE));
    }

    #[test]
    fn logger_appends_lines_and_rotates_when_oversized() {
        let root = TempDir::new("log");
        let log_path = root.path().join("nested").join(HELPER_LOG_FILE);
        let logger = HelperLogger::with_path(Some(log_path.clone()));
        assert_eq!(logger.path(), Some(log_path.as_path()));
        logger.log("INFO", "第一条");
        logger.log("WARN", "第二条");
        let contents = std::fs::read_to_string(&log_path).expect("读取日志");
        assert_eq!(contents.lines().count(), 2, "{contents}");
        assert!(contents.contains("第一条") && contents.contains("第二条"));
        assert!(contents.contains("[INFO]") && contents.contains("[WARN]"));
        assert!(contents.contains(&format!("pid={}", std::process::id())));

        // 超过上限 → 滚动为 .1，新日志只包含新行。
        std::fs::write(&log_path, vec![b'x'; MAX_LOG_BYTES as usize + 1]).expect("写大日志");
        logger.log("INFO", "滚动后");
        let rotated = log_path.with_extension("log.1");
        assert!(rotated.is_file(), "应生成滚动日志 {rotated:?}");
        let fresh = std::fs::read_to_string(&log_path).expect("读取新日志");
        assert_eq!(fresh.lines().count(), 1, "{fresh}");
        assert!(fresh.contains("滚动后"));

        // 无路径时退化为 stderr（不 panic）。
        HelperLogger::with_path(None).log("INFO", "只写 stderr");
    }

    #[test]
    fn single_instance_name_is_per_user_and_session_local() {
        let name = single_instance_name("S-1-5-21-1-2-3-1001");
        assert!(name.starts_with(r"Local\BlushiftDriveHelper-"), "{name}");
        assert!(name.ends_with("S-1-5-21-1-2-3-1001"));
    }

    #[test]
    fn exit_codes_are_stable_and_distinct() {
        let codes = [
            HELPER_EXIT_OK,
            HELPER_EXIT_ALREADY_RUNNING,
            HELPER_EXIT_INVALID_ARGS,
            HELPER_EXIT_ENVIRONMENT,
            HELPER_EXIT_PARENT_EXITED,
            HELPER_EXIT_FATAL,
        ];
        let unique: std::collections::BTreeSet<i32> = codes.iter().copied().collect();
        assert_eq!(unique.len(), codes.len(), "退出码必须互不相同：{codes:?}");
        assert_eq!(HELPER_EXIT_ALREADY_RUNNING, 2);
        assert_eq!(HELPER_EXIT_INVALID_ARGS, 3);
        assert_eq!(HELPER_EXIT_ENVIRONMENT, 4);
        assert_eq!(HELPER_EXIT_PARENT_EXITED, 5);
        assert_eq!(HELPER_EXIT_FATAL, 6);
    }

    #[test]
    fn helper_proc_test_double_lives_until_terminated_by_owner() {
        let proc = HelperProc::for_test(1234);
        assert_eq!(proc.pid, 1234);
        assert!(proc.is_alive());
        assert!(
            proc.wait_for_exit(Duration::from_millis(1)),
            "无句柄替身视为已退出"
        );
        proc.terminate(); // 无句柄替身：no-op，不 panic
        assert!(proc.is_alive());
    }

    #[cfg(windows)]
    #[test]
    fn process_user_sid_matches_current_user_and_rejects_bad_pid() {
        let own = helper_pipe::current_user_sid_string().expect("取当前用户 SID");
        assert!(helper_pipe::is_valid_user_sid(&own), "{own}");
        // helper 按父进程令牌取 SID：对当前进程（PT 的父进程等价）必须一致。
        let parent = helper_pipe::process_user_sid_string(std::process::id()).expect("父进程 SID");
        assert_eq!(parent, own, "进程令牌用户 SID 应与自身一致");
        // pid 0 非法 → OpenProcess 失败（不 panic、不静默返回空 SID）。
        assert!(helper_pipe::process_user_sid_string(0).is_err());
    }

    #[test]
    fn logger_serializes_concurrent_writers() {
        let root = TempDir::new("log-threads");
        let log_path = root.path().join(HELPER_LOG_FILE);
        let logger = HelperLogger::with_path(Some(log_path.clone()));
        let mut handles = Vec::new();
        for thread_index in 0..4 {
            let logger = logger.clone();
            handles.push(std::thread::spawn(move || {
                for line_index in 0..25 {
                    logger.log("INFO", format!("线程{thread_index}-行{line_index}"));
                }
            }));
        }
        for handle in handles {
            handle.join().expect("日志线程");
        }
        let contents = std::fs::read_to_string(&log_path).expect("读取日志");
        assert_eq!(
            contents.lines().count(),
            100,
            "并发写不得交错/丢行：{}",
            contents
        );
        for line in contents.lines() {
            assert!(
                line.starts_with('[') && line.contains("[INFO]") && line.contains("pid="),
                "日志行格式损坏：{line}"
            );
        }
    }

    #[test]
    fn launch_error_messages_are_actionable() {
        let not_found = HelperLaunchError::ExeNotFound.to_string();
        assert!(
            not_found.contains("blushift-drive-helper.exe"),
            "{not_found}"
        );
        let cancelled = HelperLaunchError::UacCancelled.to_string();
        assert!(cancelled.contains("UAC"), "{cancelled}");
        assert!(cancelled.contains("取消"), "{cancelled}");
        let invalid = HelperLaunchError::InvalidSessionToken {
            message: "必须为 32..=64 个十六进制字符".to_string(),
        }
        .to_string();
        assert!(invalid.contains("token"), "{invalid}");
    }

    /// 入口 token 校验必须发生在 `ShellExecuteExW` 之前：非法 token 直接拒绝，不弹 UAC，
    /// 也绝不把任意文本拼进提权命令行（审查 Nit 的参数注入防护）。
    #[cfg(windows)]
    #[test]
    fn launch_helper_rejects_invalid_session_token_without_uac() {
        for invalid in [
            "",
            "short",
            "not-hex!!",
            "0123456789abcdef0123456789abcdef0\n",
        ] {
            let error =
                launch_helper(true, invalid).expect_err("非法 token 必须在启动前提权前拒绝");
            assert!(
                matches!(error, HelperLaunchError::InvalidSessionToken { .. }),
                "{invalid:?} → {error:?}"
            );
        }
        let too_long = "a".repeat(65);
        let error = launch_helper(false, &too_long).expect_err("超长 token 拒绝");
        assert!(matches!(
            error,
            HelperLaunchError::InvalidSessionToken { .. }
        ));
    }
}
