//! 提权 helper 的**命名管道传输层 + 连接级握手**（Windows）。
//!
//! 本模块把 R38 的传输抽象（[`super::helper::HelperTransport`]）落成真实实现，并补上
//! 连接级握手（R38 §8.2 建议、R45 要求）与命名管道服务器：
//!
//! | 组成部分 | 说明 |
//! |---|---|
//! | [`helper_pipe_name`] | `\\.\pipe\blushift-drive-helper-<用户 SID>`：按用户隔离，其它用户会话看不到/连不上 |
//! | [`generate_session_token`] / [`validate_hello`] | 一次性会话 token：主程序在启动 helper 前生成，经命令行传给 helper；helper 只用它校验连接的 hello |
//! | [`HelperHello`] / [`HelperHelloAck`] | 连接级握手 DTO（JSON 单行；不进 `helper_protocol` 的 op 白名单） |
//! | [`PipeServer`] / [`connect_pipe`] | `CreateNamedPipeW`/`ConnectNamedPipe`（服务端）与 `WaitNamedPipeW`+`CreateFileW`（客户端） |
//! | [`PipeConnection::read_line`] | 按 `\n` 分帧、`PeekNamedPipe` 轮询实现**读超时**（std 管道读写本身无超时） |
//!
//! # 安全设计
//!
//! 1. **管道名含主程序用户 SID**（helper 用 `OpenProcessToken(parent_pid)` 取**父进程**用户
//!    SID；主程序同样取当前进程 SID 拼名），其它用户会话默认连不上。用父进程而不是 helper
//!    自身令牌，是为了支持**标准用户 OTS 提权**（输入另一管理员凭据时 helper 令牌用户是
//!    管理员，而主程序用户是标准用户，二者 SID 不同；以父进程 SID 为准才能互连）；
//! 2. **显式安全描述符**（SDDL）：DACL 只授予 `SYSTEM` / `Builtin Administrators`
//!    `GENERIC_ALL` + 主程序用户 SID 的**精确访问掩码** `0x0012019b`
//!    （`FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES`；
//!    不含 `FILE_APPEND_DATA`——它在命名管道上等价于 `FILE_CREATE_PIPE_INSTANCE`——也不含
//!    `WRITE_DAC`）；客户端 `CreateFileW` 同样按精确掩码 `FILE_GENERIC_READ | FILE_WRITE_DATA`
//!    请求，不再请求会展开出 `FILE_CREATE_PIPE_INSTANCE` 的 `GENERIC_WRITE`。并设置中等
//!    完整性标签 `S:(ML;;NW;;;ME)`——
//!    否则高完整性 helper 创建的管道默认标签为 High，asInvoker（Medium）主程序**写入会被
//!    MIC 拒绝**（R38 §9 风险 2）。SDDL 转换失败时**直接失败**，不静默退回默认 DACL；
//! 3. **首次实例独占**（`FILE_FLAG_FIRST_PIPE_INSTANCE`）：管道实例在 [`PipeServer::new`]
//!    即创建，之后循环 `ConnectNamedPipe`→服务→`DisconnectNamedPipe` 复用**同一个句柄**，
//!    不存在“销毁-重建”的空窗，避免冒名抢占；
//! 4. **随机 token 握手**：客户端首行必须提交启动时注入的 128-bit 随机 token，否则回
//!    `unauthorized` 并断开（错误 ack 写入后先做**有界刷盘**——`FlushFileBuffers` 在命名
//!    管道上会等待对端读完数据且本身无超时参数，由 [`PIPE_FLUSH_TIMEOUT`] 看门狗封顶——
//!    再断开，保证正常客户端读到结构化错误而不是 `ERROR_BROKEN_PIPE`，未认证/不读数据的
//!    对端也不能把 helper 永久挂起）；token 不在管道里协商，也不写磁盘；
//! 5. **客户端校验 helper 身份**：hello 响应必须回显 `helperPid`/`helperExe`（预期 exe
//!    存在时**不允许对端省略**），路径先规范化再比对，降低“同名管道冒名”风险；
//! 6. **优雅退出控制帧**：已认证连接上可发送 `{"control":"shutdown"}`；helper 回 ack 后以
//!    退出码 0 自行退出。跨 UAC 边界主程序**无权** `TerminateProcess`（句柄只有
//!    `SYNCHRONIZE|PROCESS_QUERY_LIMITED_INFORMATION`），因此这是受控重启/退出清理的
//!    唯一可靠路径；
//! 7. NDJSON 单行协议：请求/响应各一条 UTF-8 JSON（不含内嵌换行；第 2 层由
//!    `helper_protocol` 做尺寸/白名单/参数/NV 门禁校验，本层只负责帧边界）。
//!
//! # 不做什么
//!
//! 本模块**不打开光驱、不创建进程**（UAC 启动见 [`super::helper_process`]）；单测只在
//! 本机创建一条临时命名管道做回环（不访问设备、不触发 UAC）。
//!
//! # 帧格式（wire）
//!
//! ```text
//! 客户端 → {"protocolVersion":1,"token":"<32 hex>","client":"blushift-app/0.1.0","clientPid":1234}\n
//! 服务端 → {"protocolVersion":1,"ok":true,"allowNvWrite":false,"helperPid":5678,"helperExe":"C:\\...\\blushift-drive-helper.exe"}\n
//! 之后：每行一条 helper_protocol 请求/响应（见 `super::helper_protocol`）。
//! 退出：客户端 → {"control":"shutdown"}\n
//!       服务端 → {"control":"shutdown","ok":true,"exitCode":0}\n（有界刷盘后 helper 退出）
//! ```
//!
//! 握手失败的错误响应形如
//! `{"protocolVersion":1,"ok":false,"error":{"code":"unauthorized","message":"…"}}\n`，
//! 服务端**有界刷盘**（≤[`PIPE_FLUSH_TIMEOUT`]）后断开；连续握手失败只影响当前连接，不退出
//! helper（日志记录）。未认证连接本身受 [`HELLO_TIMEOUT`] 约束（等 hello 首行/读帧都有超时），
//! 因此“不读 ack 也不断开”的对端最多让 helper 等一个问候超时 + 一个有界刷盘时间。

use std::fmt;
use std::time::Duration;

use super::helper::HELPER_PIPE_NAME_PREFIX;
use super::helper_protocol::{MAX_RESPONSE_BYTES, PROTOCOL_VERSION};

// ─────────────────────────────────────────────────────────────────────────────
// 常量
// ─────────────────────────────────────────────────────────────────────────────

/// helper 可执行文件名（与 `src/bin/blushift-drive-helper.rs` 一致，Cargo 自动发现 bin）。
pub const HELPER_EXE_NAME: &str = "blushift-drive-helper.exe";

/// helper 可执行文件路径覆盖环境变量（**仅开发/测试构建生效**；Release 构建忽略，防止
/// 非提权进程设置用户环境变量即诱导主程序对任意 exe 弹 `"runas"`）。生产按应用 exe 同目录解析。
pub const HELPER_EXE_ENV: &str = "BLUSHIFT_HELPER_EXE";

/// 客户端自称（握手 `client` 字段，日志/诊断用；服务端不依赖它做鉴权）。
pub const CLIENT_NAME: &str = "blushift-app";

/// 连接级握手超时（服务端等 hello 首行；客户端等 hello ack）。
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// 客户端连接管道的默认超时（启动 UAC 确认后等 helper 建管道）。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 客户端连接管道时的快速探测超时：`connect_pipe` 的 `timeout` 小于等于该值时对
/// “管道不存在”快速失败（只读状态查询不等待 helper 启动）；需要等待 helper 启动时用
/// [`CONNECT_TIMEOUT`]。
pub const STATUS_CONNECT_TIMEOUT: Duration = Duration::from_millis(100);

/// 优雅退出控制帧的 ack 等待超时（已认证连接；helper 写 ack 后即退出）。
pub const SHUTDOWN_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// 命名管道**有界刷盘**上限（断开前等待对端读完已写数据的最长时间）。
///
/// `FlushFileBuffers` 在命名管道上会阻塞到对端读完已写数据，且 Win32 没有超时参数；
/// 未认证/不读数据的对端可以让它永久挂起（进而卡死单线程服务端与 `SingleInstance`），
/// 主程序 `shutdown` 时也可能绕过 ack 超时无限等待。所有刷盘都走
/// [`flush_file`]（看门狗线程 + `CancelSynchronousIo`）封顶到本值。
pub const PIPE_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// 连接级控制帧名称：请求 helper 以退出码 0 自行退出（受控重启/应用退出清理）。
pub const PIPE_CONTROL_SHUTDOWN: &str = "shutdown";

/// 单行 hello 的最大字节数（合法 hello 实测 < 300 字节）。
pub const MAX_HELLO_BYTES: usize = 4 * 1024;

/// 单行请求/响应的硬上限（响应允许 F4 rawHex；与协议层上限一致）。
pub const MAX_LINE_BYTES: usize = MAX_RESPONSE_BYTES;

/// 会话 token 字节数（16 字节 = 32 个十六进制字符；128-bit）。
pub const SESSION_TOKEN_BYTES: usize = 16;

/// 服务端空闲连接超时：客户端长时间不发请求则断开该连接（下次操作由主程序重连/重启 helper）。
pub const SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// 管道名允许的最大 UTF-16 长度（Win32 命名管道名上限约 256 字符）。
const MAX_PIPE_NAME_UTF16: usize = 256;

// ─────────────────────────────────────────────────────────────────────────────
// 错误
// ─────────────────────────────────────────────────────────────────────────────

/// 握手失败的结构化错误（连接级；与设备业务错误 [`super::helper_protocol::HelperErrorInfo`] 区分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloError {
    /// 稳定错误码：`protocol_mismatch` / `unauthorized` / `invalid_hello`。
    pub code: &'static str,
    /// 中文可读原因（只写日志/由客户端映射为应用错误码，不直接展示给终端用户）。
    pub message: String,
}

impl HelloError {
    /// 协议版本不一致（`helper` / `client` 参数顺序即文案顺序，避免客户端/服务端两侧传参反转）。
    pub fn protocol_mismatch(helper: u16, client: u16) -> Self {
        Self {
            code: "protocol_mismatch",
            message: format!("协议版本不匹配：helper={helper}，客户端={client}"),
        }
    }

    /// token 缺失/格式非法/不匹配（统一文案，不泄露服务端 token 的任何信息）。
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            code: "unauthorized",
            message: message.into(),
        }
    }

    /// 首行不是合法 hello JSON。
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_hello",
            message: message.into(),
        }
    }
}

impl fmt::Display for HelloError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

/// 管道传输层错误（连接/分帧/超时；不含设备错误）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperPipeError {
    /// 用户 SID 字符串非法（无法拼管道名）。
    InvalidSid {
        /// 人类可读原因。
        message: String,
    },
    /// 管道不存在/无可连接实例（helper 未运行）。
    NotFound,
    /// 等待连接/等待数据超时。
    Timeout {
        /// 本次超时值。
        timeout: Duration,
    },
    /// 连接已被对端关闭（helper 退出/连接断开）。
    Disconnected,
    /// Win32 I/O 错误（含 `win32` 原始错误码）。
    Io {
        /// 操作名（`CreateNamedPipeW` / `WaitNamedPipeW` / `ReadFile` …）。
        operation: &'static str,
        /// Win32 错误码（未知为 `None`）。
        win32: Option<u32>,
        /// 人类可读原因。
        message: String,
    },
    /// 协议/分帧错误（超长行、空行、内含换行、非法 JSON 等）。
    Protocol {
        /// 人类可读原因。
        message: String,
    },
    /// 连接级握手失败。
    Hello(HelloError),
    /// 平台不支持（非 Windows 构建）。
    Unsupported {
        /// 功能名。
        feature: &'static str,
    },
}

impl fmt::Display for HelperPipeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSid { message } => write!(formatter, "用户 SID 非法：{message}"),
            Self::NotFound => formatter.write_str("驱动模式助手未运行（命名管道不存在）"),
            Self::Timeout { timeout } => write!(formatter, "命名管道操作超时（{timeout:?}）"),
            Self::Disconnected => formatter.write_str("命名管道连接已断开"),
            Self::Io {
                operation,
                win32,
                message,
            } => match win32 {
                Some(code) => write!(formatter, "{operation} 失败（Win32 {code}）：{message}"),
                None => write!(formatter, "{operation} 失败：{message}"),
            },
            Self::Protocol { message } => write!(formatter, "命名管道协议错误：{message}"),
            Self::Hello(error) => write!(formatter, "握手失败：{error}"),
            Self::Unsupported { feature } => write!(formatter, "{feature} 仅支持 Windows"),
        }
    }
}

impl std::error::Error for HelperPipeError {}

// ─────────────────────────────────────────────────────────────────────────────
// 用户 SID / 管道名
// ─────────────────────────────────────────────────────────────────────────────

/// 校验用户 SID 字符串（`S-<rev>-<authority>-<sub>…`，各段必须是十进制数字）。
pub fn is_valid_user_sid(raw: &str) -> bool {
    const MAX_SID_STRING_LEN: usize = 184;
    if raw.is_empty() || raw.len() > MAX_SID_STRING_LEN {
        return false;
    }
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() < 3 || parts[0] != "S" {
        return false;
    }
    parts[1..].iter().all(|part| {
        !part.is_empty() && part.len() <= 10 && part.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// 构造按用户隔离的管道名：`\\.\pipe\blushift-drive-helper-<SID>`。
pub fn helper_pipe_name(sid: &str) -> Result<String, HelperPipeError> {
    if !is_valid_user_sid(sid) {
        return Err(HelperPipeError::InvalidSid {
            message: format!(
                "SID {sid:?} 不是合法的 S-1-… 形式（各段必须是十进制数字，≤184 字符）"
            ),
        });
    }
    Ok(format!("{HELPER_PIPE_NAME_PREFIX}-{sid}"))
}

/// 管道 DACL 中主程序用户 SID 的**精确访问掩码**：`FILE_GENERIC_READ | FILE_WRITE_DATA |
/// FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES`（0x00120089 | 0x0002 | 0x0010 | 0x0100 = 0x0012019b）。
///
/// 等价于 `GRGW`（`GENERIC_READ|GENERIC_WRITE`）**去掉** `FILE_APPEND_DATA`：命名管道上
/// `FILE_APPEND_DATA` 就是 `FILE_CREATE_PIPE_INSTANCE`，授予它等于允许创建新实例（与
/// `FILE_FLAG_FIRST_PIPE_INSTANCE`/单实例设计相悖）。客户端 `CreateFileW` 按
/// [`PIPE_CLIENT_ACCESS`] 请求同一掩码的子集，因此仍然可读写，只是无权创建实例。
pub const OWNER_PIPE_ACCESS_MASK: u32 = 0x0012_019b;

/// 客户端 `CreateFileW` 请求的访问掩码：`FILE_GENERIC_READ | FILE_WRITE_DATA`（0x0012008b）。
///
/// 刻意**不请求** `GENERIC_WRITE`：它在命名管道上会展开出 `FILE_APPEND_DATA`
/// （= `FILE_CREATE_PIPE_INSTANCE`），与服务端 DACL 的显式掩码对齐后请求精确最小权限。
pub const PIPE_CLIENT_ACCESS: u32 = 0x0012_008b;

/// 管道安全描述符 SDDL：仅 `SYSTEM` / `Builtin Administrators` 完全控制 +
/// **主程序用户 SID 精确读写掩码**（[`OWNER_PIPE_ACCESS_MASK`]，不含
/// `FILE_CREATE_PIPE_INSTANCE`/`WRITE_DAC`），并显式声明**中等完整性标签**，允许
/// asInvoker（Medium）主程序读写高完整性 helper 的管道。
pub fn pipe_security_sddl(owner_sid: &str) -> String {
    format!(
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{OWNER_PIPE_ACCESS_MASK:08x};;;{owner_sid})S:(ML;;NW;;;ME)"
    )
}

/// 取指定进程令牌的 `TokenUser` SID 字符串（helper 用于按**父进程**用户构造管道名/DACL，
/// 从而支持标准用户 OTS 提权：输入管理员凭据时 helper 自身令牌用户与主程序用户不同）。
///
/// `process_id` 必须是存活进程的 pid；失败（进程已退出/无权限）返回 [`HelperPipeError::Io`]。
#[cfg(windows)]
pub fn process_user_sid_string(process_id: u32) -> Result<String, HelperPipeError> {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
    }
    /// `PROCESS_QUERY_LIMITED_INFORMATION`（可查询令牌信息的最小权限）。
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    /// `TOKEN_QUERY`。
    const TOKEN_QUERY: u32 = 0x0008;

    // SAFETY: OpenProcess 只按 pid 打开句柄，不保留指针；返回句柄由本函数关闭。
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if process.is_null() {
        return Err(HelperPipeError::Io {
            operation: "OpenProcess",
            win32: std::io::Error::last_os_error()
                .raw_os_error()
                .map(|code| code as u32),
            message: format!("无法打开父进程 pid={process_id}（可能已退出）"),
        });
    }
    let mut token: *mut c_void = core::ptr::null_mut();
    // SAFETY: process 是上面 OpenProcess 返回的合法句柄；token 由本函数关闭。
    let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
    // 先捕获错误再关闭句柄（CloseHandle 会覆盖 GetLastError）。
    let open_error = std::io::Error::last_os_error();
    // SAFETY: process 由本函数打开且只关闭一次。
    unsafe {
        CloseHandle(process);
    }
    if opened == 0 || token.is_null() {
        return Err(HelperPipeError::Io {
            operation: "OpenProcessToken",
            win32: open_error.raw_os_error().map(|code| code as u32),
            message: format!("无法读取父进程 pid={process_id} 的令牌"),
        });
    }
    token_user_sid_string(token)
}

/// 取当前进程用户的 SID 字符串（`OpenProcessToken` + `GetTokenInformation(TokenUser)`）。
#[cfg(windows)]
pub fn current_user_sid_string() -> Result<String, HelperPipeError> {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
    }
    /// `TOKEN_QUERY`。
    const TOKEN_QUERY: u32 = 0x0008;

    let mut token: *mut c_void = core::ptr::null_mut();
    // SAFETY: GetCurrentProcess 返回伪句柄（-1），OpenProcessToken 不保留它；token 由
    // `token_user_sid_string` 关闭。
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 || token.is_null() {
        return Err(HelperPipeError::Io {
            operation: "OpenProcessToken",
            win32: std::io::Error::last_os_error()
                .raw_os_error()
                .map(|code| code as u32),
            message: "无法打开当前进程令牌".to_string(),
        });
    }
    token_user_sid_string(token)
}

/// 从已打开的 `TOKEN_QUERY` 令牌取 `TokenUser` SID 字符串；**接管**令牌句柄（函数内关闭）。
#[cfg(windows)]
fn token_user_sid_string(token: *mut core::ffi::c_void) -> Result<String, HelperPipeError> {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
    }

    /// 关闭令牌句柄（所有返回路径都必须恰好执行一次）。
    fn close_token(token: *mut c_void) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        // SAFETY: token 由调用方移交所有权且非空，只在本函数关闭一次。
        unsafe {
            CloseHandle(token);
        }
    }

    /// `TOKEN_USER` 结构体最小字节数（`SID_AND_ATTRIBUTES = PSID + DWORD + padding`）。
    const TOKEN_USER_MIN_BYTES: usize = core::mem::size_of::<*mut c_void>();
    /// `TOKEN_INFORMATION_CLASS::TokenUser`。
    const TOKEN_USER_CLASS: u32 = 1;
    /// `ERROR_INSUFFICIENT_BUFFER`（第一次查询长度时的预期错误）。
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

    // 先查询所需缓冲长度（预期 ERROR_INSUFFICIENT_BUFFER）。
    let mut needed: u32 = 0;
    // SAFETY: 传 null 缓冲只查询长度，GetTokenInformation 不写任何内存。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            core::ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    // 先捕获错误码：后续 CloseHandle 会覆盖 GetLastError。
    let length_error = std::io::Error::last_os_error();
    let length_error_code = length_error.raw_os_error();
    if ok != 0 || needed == 0 || length_error_code != Some(ERROR_INSUFFICIENT_BUFFER) {
        close_token(token);
        return Err(HelperPipeError::Io {
            operation: "GetTokenInformation",
            win32: length_error_code.map(|code| code as u32),
            message: "查询 TOKEN_USER 长度失败".to_string(),
        });
    }

    // `TOKEN_USER` 内含指针（`SID_AND_ATTRIBUTES.Sid`）；`Vec<u8>` 只保证 1 字节对齐，
    // 改用 `Vec<usize>` 承接以保证指针级对齐（审查 Minor），容量按字节换算。
    let word = core::mem::size_of::<usize>();
    let mut buffer = vec![0usize; (needed as usize).div_ceil(word)];
    let capacity = buffer.len().saturating_mul(word);
    let capacity_u32 = u32::try_from(capacity).unwrap_or(u32::MAX);
    let mut returned: u32 = 0;
    // SAFETY: buffer 至少 needed 字节且在本调用期间存活；返回的 TOKEN_USER.Sid 指向 buffer 内。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            buffer.as_mut_ptr() as *mut c_void,
            capacity_u32,
            &mut returned,
        )
    };
    // 先捕获错误码再关闭令牌句柄（CloseHandle 会覆盖 GetLastError）。
    let read_error = std::io::Error::last_os_error();
    let read_error_code = read_error.raw_os_error();
    close_token(token);
    if ok == 0 {
        return Err(HelperPipeError::Io {
            operation: "GetTokenInformation",
            win32: read_error_code.map(|code| code as u32),
            message: "读取 TOKEN_USER 失败".to_string(),
        });
    }

    // 边界检查：返回长度必须至少容纳 TOKEN_USER.Sid（PSID）指针，且不超过 buffer。
    if (returned as usize) < TOKEN_USER_MIN_BYTES || (returned as usize) > capacity {
        return Err(HelperPipeError::Io {
            operation: "GetTokenInformation",
            win32: None,
            message: format!(
                "TOKEN_USER 返回长度异常：returned={returned}，buffer={capacity}（至少 {TOKEN_USER_MIN_BYTES}）"
            ),
        });
    }

    // TOKEN_USER 的第一个字段是 SID_AND_ATTRIBUTES.Sid（PSID）。buffer 用 `Vec<usize>`
    // 已保证指针对齐；仍用 read_unaligned 读取，避免依赖结构体布局假设。
    // SAFETY: 上面已校验 `returned >= size_of::<*mut c_void>()`，buffer 至少 returned 字节，
    // 因此 buffer 起始处是完整的 PSID 字段；read_unaligned 允许任意对齐。
    let sid_pointer: *mut c_void =
        unsafe { core::ptr::read_unaligned(buffer.as_ptr() as *const *mut c_void) };
    if sid_pointer.is_null() {
        return Err(HelperPipeError::Io {
            operation: "GetTokenInformation",
            win32: None,
            message: "TOKEN_USER.Sid 为空".to_string(),
        });
    }

    let mut string_sid: *mut u16 = core::ptr::null_mut();
    // SAFETY: sid_pointer 指向上面的 buffer；输出字符串由 LocalFree 释放。
    let ok = unsafe { ConvertSidToStringSidW(sid_pointer, &mut string_sid) };
    if ok == 0 || string_sid.is_null() {
        return Err(HelperPipeError::Io {
            operation: "ConvertSidToStringSidW",
            win32: std::io::Error::last_os_error()
                .raw_os_error()
                .map(|code| code as u32),
            message: "SID 转字符串失败".to_string(),
        });
    }

    let mut length = 0usize;
    // SAFETY: ConvertSidToStringSidW 返回 NUL 结尾的宽字符串。
    unsafe {
        while *string_sid.add(length) != 0 {
            length += 1;
        }
        let slice = core::slice::from_raw_parts(string_sid, length);
        let sid = String::from_utf16_lossy(slice);
        LocalFree(string_sid as *mut c_void);
        Ok(sid)
    }
}

/// 非 Windows 构建：不支持取 SID（本项目仅 Windows 发布）。
#[cfg(not(windows))]
pub fn current_user_sid_string() -> Result<String, HelperPipeError> {
    Err(HelperPipeError::Unsupported {
        feature: "用户 SID 查询",
    })
}

/// 非 Windows 构建：不支持取父进程 SID。
#[cfg(not(windows))]
pub fn process_user_sid_string(_process_id: u32) -> Result<String, HelperPipeError> {
    Err(HelperPipeError::Unsupported {
        feature: "父进程用户 SID 查询",
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Linux：Unix domain socket 对端凭据（`SO_PEERCRED`）
// ─────────────────────────────────────────────────────────────────────────────

/// Linux Unix socket 对端凭据（`struct ucred`）。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnixPeerCredentials {
    /// 对端进程 id。
    pub pid: u32,
    /// 对端有效用户 id。
    pub uid: u32,
    /// 对端有效组 id。
    pub gid: u32,
}

/// 读取已连接 Unix domain socket 的对端凭据（`SO_PEERCRED`）。
///
/// 内核保证 pid/uid/gid 由 socket 创建时固化，不会被对端伪造；Linux 上可作为
/// 本地 helper 通道的辅助身份校验（当前 Linux 驱动模式走进程内 SG_IO，本函数供
/// 未来的 Unix transport 复用）。
#[cfg(target_os = "linux")]
pub fn unix_peer_credentials(
    stream: &std::os::unix::net::UnixStream,
) -> std::io::Result<UnixPeerCredentials> {
    use std::os::fd::AsRawFd;
    use std::os::raw::{c_int, c_void};

    /// `struct ucred`（Linux UAPI）。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct UCred {
        pid: i32,
        uid: u32,
        gid: u32,
    }

    const SOL_SOCKET: c_int = 1;
    const SO_PEERCRED: c_int = 17;

    unsafe extern "C" {
        fn getsockopt(
            socket: c_int,
            level: c_int,
            option_name: c_int,
            option_value: *mut c_void,
            option_len: *mut u32,
        ) -> c_int;
    }

    let mut credentials = UCred::default();
    let mut length = u32::try_from(std::mem::size_of::<UCred>()).unwrap_or(u32::MAX);
    // SAFETY: fd 来自存活的 UnixStream；credentials 指向本函数栈上、布局正确的
    // `struct ucred`；length 是大小（内核会在必要时截断写入）。
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast::<c_void>(),
            &mut length,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(UnixPeerCredentials {
        pid: u32::try_from(credentials.pid).unwrap_or(0),
        uid: credentials.uid,
        gid: credentials.gid,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 一次性会话 token
// ─────────────────────────────────────────────────────────────────────────────

/// 生成一次性会话 token（32 个小写十六进制字符 = 128-bit）。
///
/// 随机性来自 `RandomState`（进程级 OS 随机种子 + 每实例递增量）+ 高精度时间 + pid；
/// 用途是**本机一次性会话抗冒用**，不是密码学密钥（真正防线是 SID 管道名 + DACL + 单实例）。
pub fn generate_session_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn mix(seed: u64) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(seed);
        hasher.write_u32(std::process::id());
        hasher.write_u128(now.as_nanos());
        let first = hasher.finish();
        // 再掺一次 RandomState（不同实例的 key 不同），避免单次输出可预测。
        let mut second = RandomState::new().build_hasher();
        second.write_u64(first);
        second.write_u128(now.as_nanos().rotate_left(64));
        second.finish()
    }

    let high = mix(0x9E37_79B9_7F4A_7C15);
    let low = mix(high ^ 0xD1B5_4A32_D192_ED03);
    use std::fmt::Write as _;
    let mut token = String::with_capacity(SESSION_TOKEN_BYTES * 2);
    // 写 String 不会失败。
    let _ = write!(token, "{high:016x}{low:016x}");
    token
}

/// 校验会话 token 格式（32..=64 个十六进制字符）。
pub fn is_valid_session_token(token: &str) -> bool {
    (SESSION_TOKEN_BYTES * 2..=SESSION_TOKEN_BYTES * 4).contains(&token.len())
        && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 常量时间字节比较（避免 token 校验的时序侧信道）。
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right.iter()) {
        difference |= left_byte ^ right_byte;
    }
    difference == 0
}

// ─────────────────────────────────────────────────────────────────────────────
// 连接级握手 DTO
// ─────────────────────────────────────────────────────────────────────────────

/// 客户端握手请求（连接后**第一条** JSON 行）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelperHello {
    /// 协议版本（当前 [`PROTOCOL_VERSION`]）。
    pub protocol_version: u16,
    /// 一次性会话 token（启动 helper 时经命令行注入）。
    pub token: String,
    /// 客户端标识（诊断用，不参与鉴权）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// 客户端进程 id（诊断用，不参与鉴权）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_pid: Option<u32>,
}

impl HelperHello {
    /// 构造客户端 hello。
    pub fn client(token: impl Into<String>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            token: token.into(),
            client: Some(format!("{CLIENT_NAME}/{}", env!("CARGO_PKG_VERSION"))),
            client_pid: Some(std::process::id()),
        }
    }
}

/// 服务端握手响应。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelperHelloAck {
    /// 协议版本。
    pub protocol_version: u16,
    /// 是否成功。
    pub ok: bool,
    /// helper 是否以 `--allow-nv-write` 启动（成功时有值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_nv_write: Option<bool>,
    /// helper 进程 id（成功时有值；客户端与启动返回的 pid 比对）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_pid: Option<u32>,
    /// helper 可执行文件路径（成功时有值；客户端与预期路径比对）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_exe: Option<String>,
    /// 失败原因（`ok=false` 时有值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<HelloErrorBody>,
}

/// 握手错误体（wire：`{code,message}`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelloErrorBody {
    /// 稳定错误码（`protocol_mismatch` / `unauthorized` / `invalid_hello`）。
    pub code: String,
    /// 中文原因。
    pub message: String,
}

impl HelperHelloAck {
    /// 成功响应。
    pub fn success(allow_nv_write: bool, helper_pid: u32, helper_exe: Option<String>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            ok: true,
            allow_nv_write: Some(allow_nv_write),
            helper_pid: Some(helper_pid),
            helper_exe,
            error: None,
        }
    }

    /// 失败响应。
    pub fn failure(error: &HelloError) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            ok: false,
            allow_nv_write: None,
            helper_pid: None,
            helper_exe: None,
            error: Some(HelloErrorBody {
                code: error.code.to_string(),
                message: error.message.clone(),
            }),
        }
    }
}

/// 连接级控制请求（**不是** `helper_protocol` 业务请求；只允许在握手成功的连接上发送）。
///
/// 当前只有 `{"control":"shutdown"}`：请求 helper 写 ack 后以退出码 0 自行退出。
/// 新增控制帧必须继续保持 `deny_unknown_fields`（防参数走私）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PipeControlRequest {
    /// 控制帧名称（当前只有 [`PIPE_CONTROL_SHUTDOWN`]）。
    pub control: String,
}

impl PipeControlRequest {
    /// 请求 helper 优雅退出。
    pub fn shutdown() -> Self {
        Self {
            control: PIPE_CONTROL_SHUTDOWN.to_string(),
        }
    }

    /// 是否受支持的控制帧（未知控制帧一律拒绝，不做“尽力而为”）。
    pub fn is_supported(&self) -> bool {
        self.control == PIPE_CONTROL_SHUTDOWN
    }
}

/// 控制帧 ack（`ok=true` 时 helper 随后退出）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PipeControlAck {
    /// 回显控制帧名称。
    pub control: String,
    /// 是否已接受。
    pub ok: bool,
    /// 接受时 helper 将使用的退出码（当前恒为 0）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 拒绝时的原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl PipeControlAck {
    /// 接受 shutdown。
    pub fn shutdown_ok(exit_code: i32) -> Self {
        Self {
            control: PIPE_CONTROL_SHUTDOWN.to_string(),
            ok: true,
            exit_code: Some(exit_code),
            message: None,
        }
    }

    /// 拒绝控制帧。
    pub fn rejected(control: &str, message: impl Into<String>) -> Self {
        Self {
            control: control.to_string(),
            ok: false,
            exit_code: None,
            message: Some(message.into()),
        }
    }
}

/// 编码控制帧（单行 JSON，不含换行）。
pub fn encode_control(control: &PipeControlRequest) -> Result<Vec<u8>, HelperPipeError> {
    serde_json::to_vec(control).map_err(|error| HelperPipeError::Protocol {
        message: format!("控制帧序列化失败：{error}"),
    })
}

/// 解码控制帧（单行 JSON）。
pub fn decode_control(line: &[u8]) -> Result<PipeControlRequest, HelperPipeError> {
    if line.len() > MAX_HELLO_BYTES {
        return Err(HelperPipeError::Protocol {
            message: format!("控制帧 {} 字节超过上限 {MAX_HELLO_BYTES}", line.len()),
        });
    }
    serde_json::from_slice(line).map_err(|error| HelperPipeError::Protocol {
        message: format!("控制帧 JSON 非法：{error}"),
    })
}

/// 编码控制帧 ack。
pub fn encode_control_ack(ack: &PipeControlAck) -> Result<Vec<u8>, HelperPipeError> {
    serde_json::to_vec(ack).map_err(|error| HelperPipeError::Protocol {
        message: format!("控制帧 ack 序列化失败：{error}"),
    })
}

/// 解码控制帧 ack。
pub fn decode_control_ack(line: &[u8]) -> Result<PipeControlAck, HelperPipeError> {
    if line.len() > MAX_HELLO_BYTES {
        return Err(HelperPipeError::Protocol {
            message: format!("控制帧 ack {} 字节超过上限 {MAX_HELLO_BYTES}", line.len()),
        });
    }
    serde_json::from_slice(line).map_err(|error| HelperPipeError::Protocol {
        message: format!("控制帧 ack JSON 非法：{error}"),
    })
}

/// 从一行 wire 数据判断是否为控制帧：`Ok(Some(..))` = 控制帧；`Ok(None)` = 不是控制帧
/// （交给 `helper_protocol` 业务层）；`Err` = 声明了 `control` 字段但形状非法。
///
/// 判据是 JSON 顶层的 `control` 键；业务请求的 `deny_unknown_fields` 会拒绝该键，因此
/// 两条通道不会混淆。
pub fn try_decode_control(line: &[u8]) -> Result<Option<PipeControlRequest>, HelperPipeError> {
    let value: serde_json::Value = match serde_json::from_slice(line) {
        Ok(value) => value,
        // 非法 JSON：控制层不处理，由业务层返回结构化 invalid_json。
        Err(_) => return Ok(None),
    };
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    if !object.contains_key("control") {
        return Ok(None);
    }
    decode_control(line).map(Some)
}

/// 已校验的握手结果（客户端后续使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAckInfo {
    /// helper 是否允许 NV 写入。
    pub allow_nv_write: bool,
    /// helper 进程 id。
    pub helper_pid: u32,
    /// helper 可执行文件路径（服务端报告的，可能为 `None`）。
    pub helper_exe: Option<String>,
}

/// 校验客户端 hello（服务端）：版本一致 + token 精确匹配（常量时间）。
pub fn validate_hello(
    hello: &HelperHello,
    expected_token: &str,
    server_protocol_version: u16,
) -> Result<(), HelloError> {
    if hello.protocol_version != server_protocol_version {
        return Err(HelloError::protocol_mismatch(
            server_protocol_version,
            hello.protocol_version,
        ));
    }
    if !is_valid_session_token(expected_token) {
        // helper 自身配置错误（不应发生）：拒绝所有连接，避免“空 token 放行”。
        return Err(HelloError::unauthorized(
            "helper 未配置合法的会话 token（启动参数缺失/非法）",
        ));
    }
    if !is_valid_session_token(&hello.token)
        || !constant_time_eq(hello.token.as_bytes(), expected_token.as_bytes())
    {
        return Err(HelloError::unauthorized(
            "会话 token 缺失/格式非法/不匹配；拒绝本连接（只接受启动该 helper 的主程序）",
        ));
    }
    if let Some(client) = &hello.client {
        if client.len() > 128 || client.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(HelloError::invalid(
                "hello.client 非法（>128 字节或含控制字符）",
            ));
        }
    }
    Ok(())
}

/// 校验服务端 hello ack（客户端）：`ok` + 版本 + 身份（pid/exe）比对。
///
/// - `ok=false` 时保留服务端错误码分类（`protocol_mismatch` / `unauthorized` /
///   `invalid_hello`），未知码归为 `handshake_failed`——上层据此区分 `HELPER_PROTOCOL`
///   与 `HELPER_AUTH_FAILED`；
/// - 期望 exe 路径存在时，ack **不得省略** `helperExe`（否则冒名服务端可绕过路径校验）；
/// - 路径先规范化（去 `\\?\` 前缀、统一分隔符、忽略大小写）再比对。
pub fn validate_hello_ack(
    ack: &HelperHelloAck,
    expected_protocol_version: u16,
    expected_helper_pid: Option<u32>,
    expected_helper_exe: Option<&str>,
) -> Result<HelloAckInfo, HelperPipeError> {
    if !ack.ok {
        let body = ack
            .error
            .as_ref()
            .ok_or_else(|| HelperPipeError::Protocol {
                message: "hello ack ok=false 但缺少 error".to_string(),
            })?;
        if body.code == "protocol_mismatch" {
            // 服务端拒绝时 `ack.protocolVersion` 是 helper 版本，`expected` 是客户端版本：
            // 构造器参数顺序是 `(helper, client)`，不能把二者对调（审查 Minor）。
            return Err(HelperPipeError::Hello(HelloError::protocol_mismatch(
                ack.protocol_version,
                expected_protocol_version,
            )));
        }
        let code: &'static str = match body.code.as_str() {
            "unauthorized" => "unauthorized",
            "invalid_hello" => "invalid_hello",
            _ => "handshake_failed",
        };
        return Err(HelperPipeError::Hello(HelloError {
            code,
            message: format!("helper 拒绝连接：[{}] {}", body.code, body.message),
        }));
    }
    if ack.protocol_version != expected_protocol_version {
        // ack.protocolVersion = helper 版本；expected = 客户端版本。
        return Err(HelperPipeError::Hello(HelloError::protocol_mismatch(
            ack.protocol_version,
            expected_protocol_version,
        )));
    }
    let helper_pid = ack.helper_pid.ok_or_else(|| HelperPipeError::Protocol {
        message: "hello ack 缺少 helperPid（无法确认对端身份）".to_string(),
    })?;
    let allow_nv_write = ack
        .allow_nv_write
        .ok_or_else(|| HelperPipeError::Protocol {
            message: "hello ack 缺少 allowNvWrite".to_string(),
        })?;
    if let Some(expected) = expected_helper_pid {
        if helper_pid != expected {
            return Err(HelperPipeError::Hello(HelloError::unauthorized(format!(
                "对端 helper pid 不匹配：期望 {expected}，实际 {helper_pid}（疑似同名管道冒名）"
            ))));
        }
    }
    if let Some(expected) = expected_helper_exe {
        let Some(actual) = ack.helper_exe.as_deref() else {
            return Err(HelperPipeError::Hello(HelloError::unauthorized(
                "对端 helper 未回显可执行文件路径：无法确认身份（疑似同名管道冒名）",
            )));
        };
        if !paths_equal(expected, actual) {
            return Err(HelperPipeError::Hello(HelloError::unauthorized(format!(
                "对端 helper 路径不匹配：期望 {expected:?}，实际 {actual:?}（疑似同名管道冒名）"
            ))));
        }
    }
    Ok(HelloAckInfo {
        allow_nv_write,
        helper_pid,
        helper_exe: ack.helper_exe.clone(),
    })
}

/// 规范化 Windows 路径用于身份比对（不要求文件存在）：
///
/// - 统一分隔符为 `\`；
/// - 去掉 `\\?\` / `\??\` 扩展前缀（`std::fs::canonicalize` 会加 `\\?\`）；
/// - **还原 `\\?\UNC\` / `\??\UNC\` 前缀**为 `\\server\share\…`（不还原会被误判为非 UNC 而
///   与 `\\server\share\…` 比较失败）；
/// - 处理 `.` / `..` 组件并去掉重复/尾部分隔符；`..` **不弹出盘符根**（`C:\..\a` → `C:\a`）
///   与 UNC 共享根（`\\server\share` 是最小根）；
/// - 不改变大小写（比对时用 `eq_ignore_ascii_case`）。
pub fn normalize_windows_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // 先统一分隔符，再剥扩展前缀（两者组合形式都要处理；前缀按 Win32 语义忽略大小写）。
    let unified = trimmed.replace('/', "\\");
    let (without_prefix, had_extended_prefix) =
        if let Some(rest) = strip_prefix_ignore_ascii_case(&unified, r"\\?\") {
            (rest, true)
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(&unified, r"\??\") {
            (rest, true)
        } else {
            (unified.as_str(), false)
        };
    // `\\?\UNC\server\share\…` 的 UNC 语义前缀在剥掉 `\\?\` 后仍是 `UNC\`（忽略大小写），
    // 必须还原成普通 UNC 的两个反斜杠。
    let (body, is_unc) = if had_extended_prefix {
        match strip_prefix_ignore_ascii_case(without_prefix, r"UNC\") {
            Some(rest) => (rest, true),
            None => (without_prefix, without_prefix.starts_with(r"\\")),
        }
    } else {
        (without_prefix, without_prefix.starts_with(r"\\"))
    };

    let mut components: Vec<&str> = Vec::new();
    for component in body.split('\\') {
        match component {
            "" | "." => {}
            ".." => {
                // 根处不回退：盘符根（`C:`）与 UNC 共享根（`server\share`）是路径最小单位，
                // 弹出它们会得到 `foo` / `\\server` 这类错误形态（审查 Major）。
                if can_pop_component(&components, is_unc) {
                    components.pop();
                } else if !is_root_only(&components, is_unc) {
                    // 相对路径开头/尚未到根：保留 `..`（交由比较时区分）。
                    components.push("..");
                }
                // 在根处：`..` 直接忽略（`C:\..` → `C:\`）。
            }
            other => components.push(other),
        }
    }
    let normalized = components.join("\\");
    if is_unc {
        format!(r"\\{normalized}")
    } else {
        normalized
    }
}

/// 忽略 ASCII 大小写剥前缀（`\\?\` / `\??\` / `UNC\`）。
fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// 当前组件栈是否**恰好**表示「路径根」：盘符根（`C:`）或 UNC 共享根（`server\share`）。
///
/// 空栈（相对路径尚未出现根）与普通组件栈都返回 `false`——`..` 在这些位置可被保留/抵消。
fn is_root_only(components: &[&str], is_unc: bool) -> bool {
    if is_unc {
        components.len() == 2 && components.iter().all(|component| *component != "..")
    } else {
        components.len() == 1 && is_drive_component(components[0])
    }
}

/// 是否可安全弹出一个组件（不越过根）。
fn can_pop_component(components: &[&str], is_unc: bool) -> bool {
    match components.last() {
        None => false,
        // `..` 不能再被 `..` 抵消（相对路径 `..\..\a` 必须保留两段）。
        Some(&"..") => false,
        Some(_) => !is_root_only(components, is_unc),
    }
}

/// 盘符根组件（`C:` 这类，不含分隔符）。
fn is_drive_component(component: &str) -> bool {
    let bytes = component.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Windows 路径比较（规范化后大小写不敏感；只用于客户端身份校验，不要求文件存在）。
fn paths_equal(left: &str, right: &str) -> bool {
    normalize_windows_path(left).eq_ignore_ascii_case(&normalize_windows_path(right))
}

// ─────────────────────────────────────────────────────────────────────────────
// 行分帧（纯函数，双端共用）
// ─────────────────────────────────────────────────────────────────────────────

/// [`scan_line`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineScan {
    /// 收到一条完整行：`line` 不含 `\n`（已去掉尾部 `\r`），`consumed` 为含换行的字节数。
    Complete {
        /// 行内容（UTF-8 字节，不含换行）。
        line: Vec<u8>,
        /// 已消费的字节数（含 `\n`）。
        consumed: usize,
    },
    /// 还没收到换行，需要继续读。
    NeedMore,
    /// 单行超过上限（无换行且缓冲已超限，或换行前内容超限）。
    TooLong,
}

/// 在缓冲区中查找一条以 `\n` 结尾的行（去掉行尾 `\r`；空行视为合法帧，由调用方拒绝）。
pub fn scan_line(buffer: &[u8], max_line: usize) -> LineScan {
    match buffer.iter().position(|byte| *byte == b'\n') {
        Some(position) => {
            if position > max_line {
                return LineScan::TooLong;
            }
            let mut line = &buffer[..position];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            LineScan::Complete {
                line: line.to_vec(),
                consumed: position + 1,
            }
        }
        None => {
            if buffer.len() > max_line {
                LineScan::TooLong
            } else {
                LineScan::NeedMore
            }
        }
    }
}

/// 把一行 JSON 编码成 wire 帧（追加单个 `\n`；拒绝空行/内嵌换行/超长）。
pub fn encode_line(payload: &[u8]) -> Result<Vec<u8>, HelperPipeError> {
    if payload.is_empty() {
        return Err(HelperPipeError::Protocol {
            message: "拒绝发送空行帧".to_string(),
        });
    }
    if payload.len() > MAX_LINE_BYTES {
        return Err(HelperPipeError::Protocol {
            message: format!("单行 {} 字节超过上限 {MAX_LINE_BYTES} 字节", payload.len()),
        });
    }
    if payload.iter().any(|byte| matches!(byte, b'\n' | b'\r')) {
        return Err(HelperPipeError::Protocol {
            message: "帧内容不得包含换行符（JSON 字符串内的换行必须转义）".to_string(),
        });
    }
    let mut frame = Vec::with_capacity(payload.len() + 1);
    frame.extend_from_slice(payload);
    frame.push(b'\n');
    Ok(frame)
}

/// 编码 hello 请求为单行 JSON。
pub fn encode_hello(hello: &HelperHello) -> Result<Vec<u8>, HelperPipeError> {
    if hello.token.len() > 256 {
        return Err(HelperPipeError::Protocol {
            message: "hello token 超长".to_string(),
        });
    }
    serde_json::to_vec(hello).map_err(|error| HelperPipeError::Protocol {
        message: format!("hello 序列化失败：{error}"),
    })
}

/// 解码 hello 请求行。
pub fn decode_hello(line: &[u8]) -> Result<HelperHello, HelperPipeError> {
    if line.len() > MAX_HELLO_BYTES {
        return Err(HelperPipeError::Protocol {
            message: format!("hello {} 字节超过上限 {MAX_HELLO_BYTES}", line.len()),
        });
    }
    serde_json::from_slice(line).map_err(|error| HelperPipeError::Protocol {
        message: format!("hello JSON 非法：{error}"),
    })
}

/// 编码 hello ack 为单行 JSON。
pub fn encode_hello_ack(ack: &HelperHelloAck) -> Result<Vec<u8>, HelperPipeError> {
    serde_json::to_vec(ack).map_err(|error| HelperPipeError::Protocol {
        message: format!("hello ack 序列化失败：{error}"),
    })
}

/// 解码 hello ack 行。
pub fn decode_hello_ack(line: &[u8]) -> Result<HelperHelloAck, HelperPipeError> {
    if line.len() > MAX_HELLO_BYTES {
        return Err(HelperPipeError::Protocol {
            message: format!("hello ack {} 字节超过上限 {MAX_HELLO_BYTES}", line.len()),
        });
    }
    serde_json::from_slice(line).map_err(|error| HelperPipeError::Protocol {
        message: format!("hello ack JSON 非法：{error}"),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Windows 命名管道 I/O
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(windows)]
mod win {
    use super::{
        HelloAckInfo, HelloError, HelperHello, HelperHelloAck, HelperPipeError, MAX_LINE_BYTES,
        MAX_PIPE_NAME_UTF16, PIPE_CONTROL_SHUTDOWN, PipeControlRequest, SHUTDOWN_ACK_TIMEOUT,
    };
    use crate::scsi::helper::{HelperTransport, HelperTransportError};
    use core::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::time::{Duration, Instant};

    /// `PIPE_ACCESS_DUPLEX`。
    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    /// `PIPE_TYPE_BYTE` / `PIPE_READMODE_BYTE` / `PIPE_WAIT` 均为 0。
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    /// `PIPE_REJECT_REMOTE_CLIENTS`。
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    /// `FILE_FLAG_FIRST_PIPE_INSTANCE`。
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    /// 管道实例最大数：单实例（同一时间只服务一个连接）。
    const MAX_SINGLE_INSTANCE: u32 = 1;
    /// 管道内核缓冲（SCSI 响应含 F4 rawHex，64 KiB 足够）。
    const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

    /// 客户端 `CreateFileW` 的 SQOS 标志：`SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`
    /// （禁止服务端模拟客户端身份，防提权服务端借模拟做提权）。
    const SECURITY_SQOS_PRESENT_IDENTIFICATION: u32 = 0x0010_0000 | 0x0001_0000;

    /// `ERROR_FILE_NOT_FOUND` / `ERROR_PATH_NOT_FOUND`。
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    /// `ERROR_ACCESS_DENIED`。
    const ERROR_ACCESS_DENIED: i32 = 5;
    /// `ERROR_BROKEN_PIPE`。
    const ERROR_BROKEN_PIPE: i32 = 109;
    /// `ERROR_SEM_TIMEOUT`。
    const ERROR_SEM_TIMEOUT: i32 = 121;
    /// `ERROR_PIPE_BUSY`。
    const ERROR_PIPE_BUSY: i32 = 231;
    /// `ERROR_PIPE_NOT_CONNECTED`。
    const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    /// `ERROR_PIPE_CONNECTED`。
    const ERROR_PIPE_CONNECTED: i32 = 535;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            pipe_name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buffer_size: u32,
            in_buffer_size: u32,
            default_timeout: u32,
            security_attributes: *mut c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut c_void) -> i32;
        fn DisconnectNamedPipe(pipe: *mut c_void) -> i32;
        fn FlushFileBuffers(handle: *mut c_void) -> i32;
        fn PeekNamedPipe(
            pipe: *mut c_void,
            buffer: *mut u8,
            buffer_size: u32,
            bytes_read: *mut u32,
            total_bytes_avail: *mut u32,
            bytes_left_this_message: *mut u32,
        ) -> i32;
        fn WaitNamedPipeW(pipe_name: *const u16, timeout: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
        fn GetCurrentThreadId() -> u32;
        fn OpenThread(desired_access: u32, inherit_handle: i32, thread_id: u32) -> *mut c_void;
        fn CancelSynchronousIo(thread_handle: *mut c_void) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_security_descriptor_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }

    /// `SDDL_REVISION_1`。
    const SDDL_REVISION_1: u32 = 1;

    /// `SECURITY_ATTRIBUTES`（`ntdef.h`）。
    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    /// 把 Rust 字符串编码为 NUL 结尾的 UTF-16。
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Win32 错误 → [`HelperPipeError`]。
    fn win32_error(operation: &'static str, error: std::io::Error) -> HelperPipeError {
        let code = error.raw_os_error().map(|code| code as u32);
        match error.raw_os_error() {
            Some(ERROR_BROKEN_PIPE) | Some(ERROR_PIPE_NOT_CONNECTED) => {
                HelperPipeError::Disconnected
            }
            Some(ERROR_FILE_NOT_FOUND) | Some(ERROR_PATH_NOT_FOUND) => HelperPipeError::NotFound,
            _ => HelperPipeError::Io {
                operation,
                win32: code,
                message: error.to_string(),
            },
        }
    }

    /// 拥有所有权的安全描述符（`LocalFree` 释放）。
    ///
    /// 指针以 `usize` 保存：所有权只在本结构（`Drop` 释放），避免裸指针让 `PipeServer`
    /// 意外失去 `Send`（helper 主线程移动/测试线程使用）。
    #[derive(Debug)]
    struct OwnedSecurityDescriptor {
        pointer: usize,
    }

    impl OwnedSecurityDescriptor {
        /// 由 SDDL 构造。**失败直接返回错误**：高完整性 helper 若退回默认安全描述符，
        /// 管道标签为 High，Medium 主程序会被 MIC 拒绝（且错误被静默吞掉难以排障），
        /// 因此这里不允许降级。
        fn from_sddl(sddl: &str) -> Result<Self, HelperPipeError> {
            let wide_sddl = wide(sddl);
            let mut pointer: *mut c_void = core::ptr::null_mut();
            let mut size: u32 = 0;
            // SAFETY: wide_sddl 以 NUL 结尾且在本调用期间存活；输出指针由 LocalFree 释放。
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide_sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut pointer,
                    &mut size,
                )
            };
            if ok == 0 || pointer.is_null() {
                let error = std::io::Error::last_os_error();
                return Err(HelperPipeError::Io {
                    operation: "ConvertStringSecurityDescriptorToSecurityDescriptorW",
                    win32: error.raw_os_error().map(|code| code as u32),
                    message: format!(
                        "显式管道安全描述符（SDDL）转换失败，拒绝以默认 DACL 运行：{error}"
                    ),
                });
            }
            Ok(Self {
                pointer: pointer as usize,
            })
        }

        fn as_raw(&self) -> *mut c_void {
            self.pointer as *mut c_void
        }
    }

    impl Drop for OwnedSecurityDescriptor {
        fn drop(&mut self) {
            if self.pointer != 0 {
                // SAFETY: pointer 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配，
                // 且只在本 Drop 中释放一次。
                unsafe {
                    LocalFree(self.as_raw());
                }
            }
        }
    }

    // ── 行分帧 I/O（客户端/服务端共用；按 `\n` 分帧）─────────────────────

    /// 写一条帧（自动追加 `\n`；拒绝空/含换行/超长）。
    fn write_frame(file: &mut File, payload: &[u8]) -> Result<(), HelperPipeError> {
        let frame = super::encode_line(payload)?;
        file.write_all(&frame)
            .map_err(|error| win32_error("WriteFile", error))
    }

    /// `FlushFileBuffers` 在命名管道上会**阻塞到对端读完已写数据**，且 Win32 没有超时参数：
    /// 未认证/不读数据的对端可让刷盘永久阻塞（进而卡死单线程服务端与 `SingleInstance`），
    /// 应用退出清理也可能被拖死（审查 Blocking）。
    ///
    /// 这里保留同步刷盘语义（保证结构化 ack 在断开前送达），但另起看门狗线程：超过
    /// [`PIPE_FLUSH_TIMEOUT`] 后对**当前线程**调用 `CancelSynchronousIo` 中止这次同步 I/O，
    /// 使刷盘变成**有界操作**；超时映射为 [`HelperPipeError::Timeout`]（调用方按断连处理）。
    fn flush_file(file: &File) -> Result<(), HelperPipeError> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc::{RecvTimeoutError, channel};

        /// `THREAD_TERMINATE`（`CancelSynchronousIo` 所需的最小线程权限）。
        const THREAD_TERMINATE: u32 = 0x0001;
        /// `ERROR_OPERATION_ABORTED`（被 `CancelSynchronousIo` 中止的同步 I/O）。
        const ERROR_OPERATION_ABORTED: i32 = 995;

        let timeout = super::PIPE_FLUSH_TIMEOUT;
        // SAFETY: OpenThread 只按当前线程 id 打开句柄，不保留指针；句柄由本函数关闭。
        let thread_handle = unsafe { OpenThread(THREAD_TERMINATE, 0, GetCurrentThreadId()) };
        if thread_handle.is_null() {
            return Err(HelperPipeError::Io {
                operation: "OpenThread",
                win32: std::io::Error::last_os_error()
                    .raw_os_error()
                    .map(|code| code as u32),
                message: "无法打开当前线程句柄，拒绝无界同步刷盘".to_string(),
            });
        }
        let thread_handle_raw = thread_handle as usize;
        let finished = Arc::new(AtomicBool::new(false));
        let watchdog_finished = Arc::clone(&finished);
        let (done_sender, done_receiver) = channel::<()>();
        let watchdog = std::thread::Builder::new()
            .name("blushift-pipe-flush-watchdog".to_string())
            .spawn(move || {
                // 用 channel 超时等待主线程完成（不轮询）；超时即中止主线程的同步刷盘。
                if done_receiver.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout)
                    && !watchdog_finished.load(Ordering::SeqCst)
                {
                    // SAFETY: raw 是主线程的合法线程句柄；主线程在 join 本线程**之后**才
                    // CloseHandle，因此这里使用期间句柄始终有效。
                    unsafe {
                        CancelSynchronousIo(thread_handle_raw as *mut c_void);
                    }
                }
            });
        let watchdog = match watchdog {
            Ok(watchdog) => watchdog,
            Err(error) => {
                // SAFETY: 线程句柄尚未交给看门狗，关闭一次；不降级为无界刷盘。
                unsafe {
                    CloseHandle(thread_handle);
                }
                return Err(HelperPipeError::Io {
                    operation: "CreateThread",
                    win32: error.raw_os_error().map(|code| code as u32),
                    message: "无法启动刷盘看门狗线程，拒绝无界同步刷盘".to_string(),
                });
            }
        };
        // SAFETY: file 持有合法的管道句柄；FlushFileBuffers 不保留指针。
        let ok = unsafe { FlushFileBuffers(file.as_raw_handle() as *mut c_void) };
        // 先捕获错误码：后续 CloseHandle/join 会覆盖 GetLastError。
        let flush_error = std::io::Error::last_os_error();
        finished.store(true, Ordering::SeqCst);
        // 唤醒看门狗并等它退出（确保 CancelSynchronousIo 不会落到后续同步 I/O 上）。
        let _ = done_sender.send(());
        let _ = watchdog.join();
        // SAFETY: 看门狗已 join，线程句柄只在这里关闭一次。
        unsafe {
            CloseHandle(thread_handle);
        }
        if ok != 0 {
            return Ok(());
        }
        if flush_error.raw_os_error() == Some(ERROR_OPERATION_ABORTED) {
            return Err(HelperPipeError::Timeout { timeout });
        }
        Err(win32_error("FlushFileBuffers", flush_error))
    }

    /// `PeekNamedPipe` 查询可用字节数（0 = 暂无数据，不阻塞）。
    fn peek_available(file: &File) -> Result<u32, HelperPipeError> {
        let mut available: u32 = 0;
        // SAFETY: 只查询管道可用字节数；buffer 传 null/size 0 是文档允许的。
        let ok = unsafe {
            PeekNamedPipe(
                file.as_raw_handle() as *mut c_void,
                core::ptr::null_mut(),
                0,
                core::ptr::null_mut(),
                &mut available,
                core::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(win32_error(
                "PeekNamedPipe",
                std::io::Error::last_os_error(),
            ))
        } else {
            Ok(available)
        }
    }

    /// 从 pending 取一条完整帧（见 [`super::scan_line`]）。
    fn take_frame(pending: &mut Vec<u8>) -> Result<Option<Vec<u8>>, HelperPipeError> {
        match super::scan_line(pending, MAX_LINE_BYTES) {
            super::LineScan::Complete { line, consumed } => {
                pending.drain(..consumed);
                Ok(Some(line))
            }
            super::LineScan::NeedMore => Ok(None),
            super::LineScan::TooLong => Err(HelperPipeError::Protocol {
                message: format!("单行超过上限 {MAX_LINE_BYTES} 字节"),
            }),
        }
    }

    /// 读一条帧（不含换行），超过 `timeout` 返回 [`HelperPipeError::Timeout`]。
    ///
    /// 实现：**先消费 `pending` 里已凑齐的帧**，再用 `PeekNamedPipe` 轮询可用字节 →
    /// 有数据才 `read`（std 的阻塞读在无数据时会无限阻塞，不能直接把超时交给 `Read`）。
    /// 对端“连写两帧后立刻断开”时，`pending` 中已完整的帧不会被 `PeekNamedPipe` 的
    /// `ERROR_BROKEN_PIPE` 吞掉（每轮循环开头先交付完整帧）。
    ///
    /// 无数据时**指数退避**（5→10→…→100ms）而不是固定 5ms：helper 空闲等待最长 2h，
    /// 固定 5ms 会持续 200 次/秒唤醒（耗电，审查 Minor）；退避上限 100ms 只影响长时间
    /// 空等后的唤醒延迟，正常的请求-响应往返几乎立即有数据。
    fn read_frame(
        file: &File,
        pending: &mut Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, HelperPipeError> {
        /// 空闲轮询起始间隔。
        const IDLE_POLL_MIN: Duration = Duration::from_millis(5);
        /// 空闲轮询上限（100ms ≈ 10 次/秒）。
        const IDLE_POLL_MAX: Duration = Duration::from_millis(100);

        let deadline = Instant::now() + timeout;
        let mut idle_poll = IDLE_POLL_MIN;
        loop {
            // 1) 上一轮/更早读入的完整帧优先交付。
            if let Some(frame) = take_frame(pending)? {
                return Ok(frame);
            }

            // 2) 把内核缓冲里已到达的数据全部读进 pending。
            let available = match peek_available(file) {
                Ok(available) => available,
                // pending 里没有完整帧（上面刚检查过），对端关闭/错误直接上报。
                Err(error) => return Err(error),
            };
            if available > 0 {
                let want = (available as usize).min(MAX_LINE_BYTES + 2);
                let start = pending.len();
                pending.resize(start + want, 0);
                // `Read` 为 `&File` 实现（不消耗 File 所有权）。
                let mut reader = file;
                match reader.read(&mut pending[start..]) {
                    Ok(0) => {
                        pending.truncate(start);
                        return Err(HelperPipeError::Disconnected);
                    }
                    Ok(read) => {
                        pending.truncate(start + read);
                        idle_poll = IDLE_POLL_MIN;
                        continue;
                    }
                    Err(error) => {
                        pending.truncate(start);
                        return Err(win32_error("ReadFile", error));
                    }
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(HelperPipeError::Timeout { timeout });
            }
            std::thread::sleep(idle_poll.min(remaining));
            idle_poll = (idle_poll * 2).min(IDLE_POLL_MAX);
        }
    }

    /// 命名管道**客户端**连接。
    #[derive(Debug)]
    pub struct PipeConnection {
        file: File,
        pending: Vec<u8>,
    }

    impl PipeConnection {
        fn new(file: File) -> Self {
            Self {
                file,
                pending: Vec::new(),
            }
        }

        /// 写一条帧（自动追加 `\n`；拒绝空/含换行/超长）。
        pub fn write_line(&mut self, payload: &[u8]) -> Result<(), HelperPipeError> {
            write_frame(&mut self.file, payload)
        }

        /// 读一条帧（不含换行），超过 `timeout` 返回 [`HelperPipeError::Timeout`]。
        pub fn read_line(&mut self, timeout: Duration) -> Result<Vec<u8>, HelperPipeError> {
            read_frame(&self.file, &mut self.pending, timeout)
        }

        /// 刷盘（等待对端读完已写数据；**有界**，见 [`super::PIPE_FLUSH_TIMEOUT`]）。
        pub fn flush(&mut self) -> Result<(), HelperPipeError> {
            flush_file(&self.file)
        }

        /// 客户端握手：发送 hello → 读 ack → 校验身份。
        pub fn perform_hello(
            &mut self,
            token: &str,
            timeout: Duration,
            expected_helper_pid: Option<u32>,
            expected_helper_exe: Option<&str>,
        ) -> Result<HelloAckInfo, HelperPipeError> {
            let encoded = super::encode_hello(&HelperHello::client(token))?;
            self.write_line(&encoded)?;
            let line = self.read_line(timeout)?;
            let ack = super::decode_hello_ack(&line)?;
            super::validate_hello_ack(
                &ack,
                super::PROTOCOL_VERSION,
                expected_helper_pid,
                expected_helper_exe,
            )
        }

        /// 在已认证连接上请求 helper 优雅退出（`{"control":"shutdown"}` → ack → 自退出）。
        ///
        /// 返回 helper 声明的退出码（当前恒为 0）。跨 UAC 边界 `TerminateProcess` 无权调用，
        /// 这是受控重启/退出清理的可靠路径。
        ///
        /// 这里**不刷盘**：`FlushFileBuffers` 在命名管道上无超时参数，会在对端不读数据时无限
        /// 阻塞（审查 Blocking）；控制帧已由 `WriteFile` 直接写入内核缓冲，随后 `read_line`
        /// 的 ack 等待本身带超时（`timeout`），足够保证受控退出有界返回。
        pub fn request_shutdown(&mut self, timeout: Duration) -> Result<i32, HelperPipeError> {
            let encoded = super::encode_control(&PipeControlRequest::shutdown())?;
            self.write_line(&encoded)?;
            let line = self.read_line(timeout)?;
            let ack = super::decode_control_ack(&line)?;
            if ack.control != PIPE_CONTROL_SHUTDOWN {
                return Err(HelperPipeError::Protocol {
                    message: format!("shutdown ack 回显了意外控制帧：{:?}", ack.control),
                });
            }
            if !ack.ok {
                return Err(HelperPipeError::Protocol {
                    message: format!(
                        "helper 拒绝 shutdown 控制帧：{}",
                        ack.message.unwrap_or_else(|| "（无原因）".to_string())
                    ),
                });
            }
            Ok(ack
                .exit_code
                .unwrap_or(super::super::helper_process::HELPER_EXIT_OK))
        }
    }

    impl HelperTransport for PipeConnection {
        fn request(
            &mut self,
            request: &[u8],
            timeout: Duration,
        ) -> Result<Vec<u8>, HelperTransportError> {
            if let Err(error) = self.write_line(request) {
                return Err(pipe_error_to_transport(error));
            }
            self.read_line(timeout).map_err(pipe_error_to_transport)
        }

        fn shutdown(&mut self) -> Result<(), HelperTransportError> {
            self.request_shutdown(SHUTDOWN_ACK_TIMEOUT)
                .map(|_| ())
                .map_err(pipe_error_to_transport)
        }
    }

    /// [`HelperPipeError`] → 客户端传输层错误（`helper::HelperClient` 使用）。
    pub fn pipe_error_to_transport(error: HelperPipeError) -> HelperTransportError {
        match error {
            HelperPipeError::Timeout { timeout } => HelperTransportError::Timeout { timeout },
            HelperPipeError::Disconnected | HelperPipeError::NotFound => {
                HelperTransportError::Disconnected
            }
            HelperPipeError::Io { message, .. } => HelperTransportError::Io { message },
            HelperPipeError::Protocol { message } => HelperTransportError::Protocol { message },
            HelperPipeError::Hello(error) => HelperTransportError::Protocol {
                message: error.to_string(),
            },
            HelperPipeError::InvalidSid { message } => HelperTransportError::Io { message },
            HelperPipeError::Unsupported { feature } => HelperTransportError::Io {
                message: format!("{feature} 仅支持 Windows"),
            },
        }
    }

    /// 命名管道服务器（单实例；**持有唯一管道句柄**并循环复用）。
    ///
    /// 管道实例在 [`Self::new`] 即以 `FILE_FLAG_FIRST_PIPE_INSTANCE` 创建（防止同名管道被
    /// 冒名抢占），`accept()` 只做 `ConnectNamedPipe`；连接结束由
    /// [`PipeServerConnection`] 的 `Drop` 调 `DisconnectNamedPipe` 后**复用同一句柄**，
    /// 因此不存在“销毁-重建”的空窗与抢占窗口。
    #[derive(Debug)]
    pub struct PipeServer {
        name_wide: Vec<u16>,
        security: OwnedSecurityDescriptor,
        handle: Option<File>,
        first_instance: bool,
    }

    impl PipeServer {
        /// 创建服务器（立即创建首个管道实例；SDDL 失败返回错误，不降级）。
        ///
        /// `owner_sid` 用于显式 DACL（见 [`super::pipe_security_sddl`]）；应为**主程序用户**
        /// SID（helper 通过父进程令牌取得），以支持标准用户 OTS 提权。
        pub fn new(pipe_name: &str, owner_sid: &str) -> Result<Self, HelperPipeError> {
            if pipe_name.is_empty() {
                return Err(HelperPipeError::Protocol {
                    message: "管道名不能为空".to_string(),
                });
            }
            // 入口校验 owner SID：SDDL 是字符串拼接，非法 SID（含 `;`、`)`、空白等）会注入
            // 额外 ACE 或破坏 SDDL 语法，必须在使用前拒绝。
            if !super::is_valid_user_sid(owner_sid) {
                return Err(HelperPipeError::InvalidSid {
                    message: format!(
                        "管道 DACL 的 owner SID {owner_sid:?} 不是合法的 S-1-… 形式（拒绝 SDDL 注入）"
                    ),
                });
            }
            let name_wide = wide(pipe_name);
            if name_wide.len() > MAX_PIPE_NAME_UTF16 {
                return Err(HelperPipeError::Protocol {
                    message: format!(
                        "管道名 {} 字符超过 Win32 上限 {}",
                        name_wide.len().saturating_sub(1),
                        MAX_PIPE_NAME_UTF16
                    ),
                });
            }
            let sddl = super::pipe_security_sddl(owner_sid);
            let security = OwnedSecurityDescriptor::from_sddl(&sddl)?;
            let mut server = Self {
                name_wide,
                security,
                handle: None,
                first_instance: true,
            };
            server.ensure_instance()?;
            Ok(server)
        }

        /// 创建首个管道实例（`accept` 前保证管道已存在，缩小管道不可见窗口）。
        fn ensure_instance(&mut self) -> Result<(), HelperPipeError> {
            if self.handle.is_some() {
                return Ok(());
            }
            let mut open_mode = PIPE_ACCESS_DUPLEX;
            if self.first_instance {
                open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
            }
            let pipe_mode = PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS;
            let mut attributes = SecurityAttributes {
                n_length: core::mem::size_of::<SecurityAttributes>() as u32,
                lp_security_descriptor: self.security.as_raw(),
                b_inherit_handle: 0,
            };
            // SAFETY: name_wide 以 NUL 结尾且在本调用期间存活；attributes 在本次调用期间有效，
            // CreateNamedPipeW 只复制其中的安全描述符。
            let handle = unsafe {
                CreateNamedPipeW(
                    self.name_wide.as_ptr(),
                    open_mode,
                    pipe_mode,
                    MAX_SINGLE_INSTANCE,
                    PIPE_BUFFER_BYTES,
                    PIPE_BUFFER_BYTES,
                    0,
                    &mut attributes as *mut SecurityAttributes as *mut c_void,
                )
            };
            if handle.is_null() || handle as isize == -1 {
                let error = std::io::Error::last_os_error();
                return Err(match error.raw_os_error() {
                    Some(ERROR_ACCESS_DENIED) if self.first_instance => HelperPipeError::Io {
                        operation: "CreateNamedPipeW",
                        win32: Some(ERROR_ACCESS_DENIED as u32),
                        message: "同名管道实例已被占用（可能的冒名服务器）：拒绝启动".to_string(),
                    },
                    _ => win32_error("CreateNamedPipeW", error),
                });
            }
            self.first_instance = false;
            // SAFETY: 句柄所有权转交给 File（Drop 时 CloseHandle）；连接结束只
            // DisconnectNamedPipe，句柄本身保留在服务端复用。
            self.handle = Some(unsafe { File::from_raw_handle(handle as RawHandle) });
            Ok(())
        }

        /// 阻塞等待一个客户端连接；返回借用服务器句柄的连接守卫。
        ///
        /// 连接守卫 Drop 时 `DisconnectNamedPipe`（不关闭句柄），下一次调用继续复用。
        pub fn accept(&mut self) -> Result<PipeServerConnection<'_>, HelperPipeError> {
            self.ensure_instance()?;
            let Some(handle) = self.handle.as_ref() else {
                return Err(HelperPipeError::Protocol {
                    message: "管道实例丢失（内部错误）".to_string(),
                });
            };
            let raw = handle.as_raw_handle() as *mut c_void;
            // SAFETY: raw 是本服务端独占的管道实例句柄；ConnectNamedPipe 不保留额外指针。
            let connected = unsafe { ConnectNamedPipe(raw, core::ptr::null_mut()) };
            if connected == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED) {
                    // 连接失败：断开残留状态，句柄保留供下次重试。
                    // SAFETY: 同上，raw 由本服务端独占。
                    unsafe {
                        DisconnectNamedPipe(raw);
                    }
                    return Err(win32_error("ConnectNamedPipe", error));
                }
            }
            Ok(PipeServerConnection {
                server: self,
                pending: Vec::new(),
            })
        }
    }

    /// 服务端连接守卫：借用 [`PipeServer`] 的**同一管道句柄**读写；Drop 时
    /// `DisconnectNamedPipe`（不关闭句柄）。
    #[derive(Debug)]
    pub struct PipeServerConnection<'a> {
        server: &'a mut PipeServer,
        pending: Vec<u8>,
    }

    impl PipeServerConnection<'_> {
        fn file(&self) -> Result<&File, HelperPipeError> {
            match self.server.handle.as_ref() {
                Some(file) => Ok(file),
                None => Err(HelperPipeError::Protocol {
                    message: "管道实例丢失（内部错误）".to_string(),
                }),
            }
        }

        fn file_mut(&mut self) -> Result<&mut File, HelperPipeError> {
            match self.server.handle.as_mut() {
                Some(file) => Ok(file),
                None => Err(HelperPipeError::Protocol {
                    message: "管道实例丢失（内部错误）".to_string(),
                }),
            }
        }

        /// 写一条帧（自动追加 `\n`；拒绝空/含换行/超长）。
        pub fn write_line(&mut self, payload: &[u8]) -> Result<(), HelperPipeError> {
            write_frame(self.file_mut()?, payload)
        }

        /// 读一条帧（不含换行），超过 `timeout` 返回 [`HelperPipeError::Timeout`]。
        pub fn read_line(&mut self, timeout: Duration) -> Result<Vec<u8>, HelperPipeError> {
            let Some(file) = self.server.handle.as_ref() else {
                return Err(HelperPipeError::Protocol {
                    message: "管道实例丢失（内部错误）".to_string(),
                });
            };
            read_frame(file, &mut self.pending, timeout)
        }

        /// 刷盘：等待客户端读完已写数据（用于结构化 ack 在断开前送达；
        /// **有界**，见 [`super::PIPE_FLUSH_TIMEOUT`]）。
        pub fn flush(&mut self) -> Result<(), HelperPipeError> {
            flush_file(self.file()?)
        }

        /// 服务端握手：读 hello 行 → 校验 → 写结构化 ack（**失败也写**）。
        ///
        /// 只写不清洗：失败 ack 由连接守卫 `Drop` 的**有界刷盘**保证送达（最多等
        /// [`super::PIPE_FLUSH_TIMEOUT`]），未认证/不读 ack 的对端无法把 helper 永久挂起；
        /// 成功路径的 ack 之后紧跟正常请求读取，也无需在这里阻塞等待客户端读完。
        ///
        /// 服务端回报的 `helperExe` 与客户端一样先 `canonicalize`（失败退回
        /// `std::path::absolute`）：否则安装路径经由 Junction/符号链接/`subst`/8.3 短路径时，
        /// 两侧规范化不对称会导致握手永远 `HELPER_AUTH_FAILED`（审查 Major）。
        pub fn accept_hello(
            &mut self,
            expected_token: &str,
            timeout: Duration,
            allow_nv_write: bool,
        ) -> Result<(), HelperPipeError> {
            let line = self.read_line(timeout)?;
            let result = super::decode_hello(&line).and_then(|hello| {
                super::validate_hello(&hello, expected_token, super::PROTOCOL_VERSION)
                    .map_err(HelperPipeError::Hello)
            });
            match result {
                Ok(()) => {
                    let helper_exe = std::env::current_exe().ok().map(|path| {
                        path.canonicalize()
                            .or_else(|_| std::path::absolute(&path))
                            .unwrap_or(path)
                            .display()
                            .to_string()
                    });
                    let ack =
                        HelperHelloAck::success(allow_nv_write, std::process::id(), helper_exe);
                    let encoded = super::encode_hello_ack(&ack)?;
                    self.write_line(&encoded)?;
                    Ok(())
                }
                Err(error) => {
                    let hello_error = match &error {
                        HelperPipeError::Hello(hello) => hello.clone(),
                        other => HelloError::invalid(other.to_string()),
                    };
                    let ack = HelperHelloAck::failure(&hello_error);
                    let encoded = super::encode_hello_ack(&ack)?;
                    // 失败时尽力回结构化 ack：写失败返回写错误（连接已断）；写成功后由
                    // Drop 的有界刷盘负责送达，刷盘超时不影响保留原始握手错误。
                    self.write_line(&encoded)?;
                    Err(error)
                }
            }
        }
    }

    impl Drop for PipeServerConnection<'_> {
        fn drop(&mut self) {
            if let Some(file) = self.server.handle.as_ref() {
                // 断开前**有界**刷盘：FlushFileBuffers 在命名管道上会等待客户端读完已写数据
                // 且无超时参数，未认证/不读数据的对端可让它永久阻塞（审查 Blocking）；
                // [`super::PIPE_FLUSH_TIMEOUT`] 封顶后照常断开，保证“连写多帧后断开”的
                // 正常客户端能读完所有帧，恶意对端也无法挂住单线程服务端。
                let _ = flush_file(file);
                // SAFETY: raw 是本服务端独占的管道实例句柄；DisconnectNamedPipe 只结束本次
                // 连接，不关闭句柄（句柄由 PipeServer 持有复用）。
                unsafe {
                    DisconnectNamedPipe(file.as_raw_handle() as *mut c_void);
                }
            }
        }
    }

    /// 连接既有命名管道（客户端）。`timeout` 覆盖「等待管道出现 + 建立连接」。
    ///
    /// 错误语义（审查 Minor）：
    /// - 长等待到期**统一**返回 [`HelperPipeError::Timeout`]（不再按是否跨过 `sleep` 随机
    ///   返回 `NotFound`，调用方可稳定区分 `HELPER_NOT_RUNNING` / `HELPER_CONNECT_TIMEOUT`）；
    /// - 长等待下 `CreateFileW` 的 `ERROR_FILE_NOT_FOUND`（受控重启窗口内管道实例消失）
    ///   继续重试，不当作永久失败；
    /// - `WaitNamedPipeW` 的 `ERROR_ACCESS_DENIED` 是永久性失败（同名管道被其它用户/
    ///   更严格 DACL 占用），立即返回，不空等完整 `timeout`。
    pub fn connect_pipe(
        pipe_name: &str,
        timeout: Duration,
    ) -> Result<PipeConnection, HelperPipeError> {
        let name_wide = wide(pipe_name);
        let deadline = Instant::now() + timeout;
        // 只读状态查询用短超时快速失败；需要等待 helper 启动的长超时允许重试。
        let long_wait = timeout > super::STATUS_CONNECT_TIMEOUT;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(HelperPipeError::Timeout { timeout });
            }
            let remaining = deadline.saturating_duration_since(now);
            // `WaitNamedPipeW` 的 0 是 NMPWAIT_USE_DEFAULT_WAIT、u32::MAX 是
            // NMPWAIT_WAIT_FOREVER，都不能直接传；时钟粒度可能让 remaining < 1ms，
            // 因此 clamp 到 [1, u32::MAX - 1]。
            let wait_millis = remaining.as_millis().clamp(1, (u32::MAX - 1) as u128) as u32;
            // SAFETY: name_wide 以 NUL 结尾且在本调用期间存活。
            let available = unsafe { WaitNamedPipeW(name_wide.as_ptr(), wait_millis) };
            if available == 0 {
                let error = std::io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(ERROR_FILE_NOT_FOUND) | Some(ERROR_PATH_NOT_FOUND) => {
                        // 管道尚未创建（helper 正在启动/刚被拉起）：短超时（只读状态查询）
                        // 直接快速失败，长超时（启动后等待）继续重试到 deadline。
                        if !long_wait {
                            return Err(HelperPipeError::NotFound);
                        }
                        if Instant::now() >= deadline {
                            return Err(HelperPipeError::Timeout { timeout });
                        }
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Some(ERROR_SEM_TIMEOUT) => {
                        return Err(HelperPipeError::Timeout { timeout });
                    }
                    Some(ERROR_ACCESS_DENIED) => {
                        // 管道存在但 DACL 拒绝：立即失败（轮询只会白等）。
                        return Err(win32_error("WaitNamedPipeW", error));
                    }
                    _ => {
                        if Instant::now() >= deadline {
                            return Err(HelperPipeError::Timeout { timeout });
                        }
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                }
            }
            // SQOS：SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION —— 服务端只能识别
            //（不能模拟）客户端身份，降低高完整性 helper 被诱导模拟/冒用的风险。
            // 访问掩码用精确最小权限（`FILE_GENERIC_READ | FILE_WRITE_DATA`）：不请求
            // `GENERIC_WRITE`（它在命名管道上会展开出 `FILE_CREATE_PIPE_INSTANCE`），
            // 与服务端 DACL 的显式掩码对齐。
            let mut options = OpenOptions::new();
            options
                .read(true)
                .write(true)
                .access_mode(super::PIPE_CLIENT_ACCESS)
                .custom_flags(SECURITY_SQOS_PRESENT_IDENTIFICATION);
            match options.open(pipe_name) {
                Ok(file) => return Ok(PipeConnection::new(file)),
                Err(error) => match error.raw_os_error() {
                    Some(ERROR_PIPE_BUSY) => {
                        if Instant::now() >= deadline {
                            return Err(HelperPipeError::Timeout { timeout });
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Some(ERROR_FILE_NOT_FOUND) | Some(ERROR_PATH_NOT_FOUND) if long_wait => {
                        // 受控重启窗口内实例可能瞬时消失：继续等，直到 deadline。
                        if Instant::now() >= deadline {
                            return Err(HelperPipeError::Timeout { timeout });
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => return Err(win32_error("CreateFileW", error)),
                },
            }
        }
    }
}

#[cfg(windows)]
pub use win::{
    PipeConnection, PipeServer, PipeServerConnection, connect_pipe, pipe_error_to_transport,
};

// 非 Windows 构建：只保留纯逻辑 API，管道 I/O 返回 Unsupported（本项目仅 Windows 发布）。
#[cfg(not(windows))]
#[derive(Debug)]
pub struct PipeServer;

/// 非 Windows：服务端连接占位（不可构造）。
#[cfg(not(windows))]
#[derive(Debug)]
pub struct PipeServerConnection<'a> {
    marker: core::marker::PhantomData<&'a ()>,
}

#[cfg(not(windows))]
impl PipeServer {
    /// 非 Windows：不支持。
    pub fn new(_pipe_name: &str, _owner_sid: &str) -> Result<Self, HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道服务器",
        })
    }

    /// 非 Windows：不支持。
    pub fn accept(&mut self) -> Result<PipeServerConnection<'_>, HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道服务器",
        })
    }
}

#[cfg(not(windows))]
impl PipeServerConnection<'_> {
    /// 非 Windows：不支持（占位类型只为让服务端连接循环保持可类型检查）。
    pub fn write_line(&mut self, _payload: &[u8]) -> Result<(), HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道服务器",
        })
    }

    /// 非 Windows：不支持（占位类型只为让服务端连接循环保持可类型检查）。
    pub fn read_line(&mut self, _timeout: Duration) -> Result<Vec<u8>, HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道服务器",
        })
    }

    /// 非 Windows：不支持（占位类型只为让服务端连接循环保持可类型检查）。
    pub fn flush(&mut self) -> Result<(), HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道服务器",
        })
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
pub struct PipeConnection;

#[cfg(not(windows))]
impl PipeConnection {
    /// 非 Windows：不支持。
    pub fn write_line(&mut self, _payload: &[u8]) -> Result<(), HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道客户端",
        })
    }

    /// 非 Windows：不支持。
    pub fn read_line(&mut self, _timeout: Duration) -> Result<Vec<u8>, HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道客户端",
        })
    }

    /// 非 Windows：不支持。
    pub fn flush(&mut self) -> Result<(), HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道客户端",
        })
    }

    /// 非 Windows：不支持。
    pub fn perform_hello(
        &mut self,
        _token: &str,
        _timeout: Duration,
        _expected_helper_pid: Option<u32>,
        _expected_helper_exe: Option<&str>,
    ) -> Result<HelloAckInfo, HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道客户端",
        })
    }

    /// 非 Windows：不支持。
    pub fn request_shutdown(&mut self, _timeout: Duration) -> Result<i32, HelperPipeError> {
        Err(HelperPipeError::Unsupported {
            feature: "命名管道客户端",
        })
    }
}

/// 非 Windows：占位客户端也得满足 `HelperTransport`（`RealHelperConnector` 在 Linux 上
/// 仍会被编译：连接必然返回 Unsupported，最终映射成传输层错误而不 panic）。
#[cfg(not(windows))]
impl super::helper::HelperTransport for PipeConnection {
    fn request(
        &mut self,
        request: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, super::helper::HelperTransportError> {
        if let Err(error) = self.write_line(request) {
            return Err(pipe_error_to_transport(error));
        }
        self.read_line(timeout).map_err(pipe_error_to_transport)
    }

    fn shutdown(&mut self) -> Result<(), super::helper::HelperTransportError> {
        self.request_shutdown(SHUTDOWN_ACK_TIMEOUT)
            .map(|_| ())
            .map_err(pipe_error_to_transport)
    }
}

/// 非 Windows：连接管道总是失败。
#[cfg(not(windows))]
pub fn connect_pipe(
    _pipe_name: &str,
    _timeout: Duration,
) -> Result<PipeConnection, HelperPipeError> {
    Err(HelperPipeError::Unsupported {
        feature: "命名管道客户端",
    })
}

/// 非 Windows：传输错误映射。
#[cfg(not(windows))]
pub fn pipe_error_to_transport(error: HelperPipeError) -> super::helper::HelperTransportError {
    match error {
        HelperPipeError::Timeout { timeout } => {
            super::helper::HelperTransportError::Timeout { timeout }
        }
        HelperPipeError::Disconnected | HelperPipeError::NotFound => {
            super::helper::HelperTransportError::Disconnected
        }
        other => super::helper::HelperTransportError::Io {
            message: other.to_string(),
        },
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（纯逻辑 + 本机命名管道回环；不访问光驱、不触发 UAC）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::super::helper_protocol::{
        HelperErrorCode, HelperErrorInfo, HelperRequest, HelperResponse, decode_response,
    };
    use super::*;

    const FAKE_SID: &str = "S-1-5-21-1111111111-2222222222-333333333-1001";

    // ── SID / 管道名 ─────────────────────────────────────────────────────

    #[test]
    fn pipe_name_appends_sid_and_validates_sid() {
        let name = helper_pipe_name(FAKE_SID).expect("合法 SID");
        assert!(
            name.starts_with(r"\\.\pipe\blushift-drive-helper-"),
            "{name}"
        );
        assert!(name.ends_with(FAKE_SID), "{name}");

        for invalid in [
            "",
            "S-1-",
            "S-1-5-",
            "S-1-5-21-1\\x",
            "user",
            "S-1-5-21-1 ",
            "S-1-5-21-1\0",
            "S-1-5-abc",
        ] {
            assert!(
                matches!(
                    helper_pipe_name(invalid),
                    Err(HelperPipeError::InvalidSid { .. })
                ),
                "{invalid:?}"
            );
        }
        // 超长（>184）拒绝。
        let too_long = format!("S-1-{}", "1-".repeat(100));
        assert!(matches!(
            helper_pipe_name(&too_long),
            Err(HelperPipeError::InvalidSid { .. })
        ));
    }

    #[test]
    fn pipe_security_sddl_grants_only_system_admins_and_owner_read_write() {
        let sddl = pipe_security_sddl(FAKE_SID);
        // 保护型 DACL + 三类主体 + 中等完整性标签。
        assert!(sddl.starts_with("D:P"), "{sddl}");
        assert!(sddl.contains("(A;;GA;;;SY)"), "{sddl}");
        assert!(sddl.contains("(A;;GA;;;BA)"), "{sddl}");
        // 主程序用户只要读写：显式精确掩码（不再用 GRGW——GENERIC_WRITE 在命名管道上
        // 会展开出 FILE_APPEND_DATA = FILE_CREATE_PIPE_INSTANCE，与单实例设计相悖）。
        assert!(
            sddl.contains(&format!("(A;;0x{OWNER_PIPE_ACCESS_MASK:08x};;;{FAKE_SID})")),
            "{sddl}"
        );
        assert!(
            !sddl.contains("GRGW"),
            "不得再使用会隐含 CREATE_PIPE_INSTANCE 的 GRGW：{sddl}"
        );
        // 掩码本身不得含 FILE_APPEND_DATA（0x4）。
        assert_eq!(
            OWNER_PIPE_ACCESS_MASK & 0x0004,
            0,
            "owner 掩码不得含 APPEND_DATA"
        );
        // 客户端请求最小权限：FILE_READ_DATA(0x1) + FILE_WRITE_DATA(0x2)，无 APPEND_DATA。
        assert_eq!(PIPE_CLIENT_ACCESS & 0x0001, 0x0001);
        assert_eq!(PIPE_CLIENT_ACCESS & 0x0002, 0x0002);
        assert_eq!(PIPE_CLIENT_ACCESS & 0x0004, 0);
        // 客户端请求必须是 DACL 授予掩码的子集（否则 CreateFileW 会被拒）。
        assert_eq!(
            PIPE_CLIENT_ACCESS & OWNER_PIPE_ACCESS_MASK,
            PIPE_CLIENT_ACCESS,
            "客户端权限必须被 DACL 完全覆盖"
        );
        assert!(
            !sddl.contains(&format!("(A;;GA;;;{FAKE_SID})")),
            "owner SID 不得授予 GENERIC_ALL：{sddl}"
        );
        assert!(sddl.contains("S:(ML;;NW;;;ME)"), "{sddl}");
        // 不得授予 Everyone / Users / 匿名。
        for forbidden in ["WD", "BU", "AN", "AU", "IU"] {
            assert!(
                !sddl.contains(&format!(";;;{forbidden})")),
                "SDDL 不得授予 {forbidden}：{sddl}"
            );
        }
    }

    // ── token ───────────────────────────────────────────────────────────

    #[test]
    fn session_token_is_hex_and_unpredictable_between_calls() {
        let first = generate_session_token();
        let second = generate_session_token();
        assert_eq!(first.len(), SESSION_TOKEN_BYTES * 2);
        assert!(is_valid_session_token(&first), "{first}");
        assert!(is_valid_session_token(&second), "{second}");
        assert_ne!(first, second, "连续两次 token 不应相同");
        for _ in 0..32 {
            assert!(is_valid_session_token(&generate_session_token()));
        }
        // 合法范围：32..=64 个十六进制字符。
        assert!(is_valid_session_token(&format!("{first}0")));
        assert!(is_valid_session_token(&format!("{first}{}", &first[..8])));
        // 非法：空、非十六进制、过短、过长。
        for invalid in [
            "",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            "ABCDEF",
            "not-a-token",
            &format!("{first}0"),
        ] {
            if invalid.len() > SESSION_TOKEN_BYTES * 4 {
                assert!(!is_valid_session_token(invalid), "{invalid:?}");
            } else if invalid.len() < SESSION_TOKEN_BYTES * 2 {
                assert!(!is_valid_session_token(invalid), "{invalid:?}");
            }
        }
        assert!(!is_valid_session_token(&first[..31]));
        assert!(!is_valid_session_token(
            &"0".repeat(SESSION_TOKEN_BYTES * 4 + 1)
        ));
    }

    #[test]
    fn constant_time_eq_matches_semantics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    // ── hello ───────────────────────────────────────────────────────────

    #[test]
    fn hello_roundtrip_and_strict_validation() {
        let token = generate_session_token();
        let hello = HelperHello::client(&token);
        let encoded = encode_hello(&hello).expect("encode hello");
        assert!(!encoded.iter().any(|byte| *byte == b'\n'));
        let decoded = decode_hello(&encoded).expect("decode hello");
        assert_eq!(decoded, hello);
        assert_eq!(validate_hello(&decoded, &token, PROTOCOL_VERSION), Ok(()));

        // token 不匹配 / 格式非法。
        let mut wrong = hello.clone();
        wrong.token = generate_session_token();
        assert_eq!(
            validate_hello(&wrong, &token, PROTOCOL_VERSION)
                .expect_err("token 不匹配")
                .code,
            "unauthorized"
        );
        let mut malformed = hello.clone();
        malformed.token = "not-a-token".to_string();
        assert_eq!(
            validate_hello(&malformed, &token, PROTOCOL_VERSION)
                .expect_err("非法 token")
                .code,
            "unauthorized"
        );
        // 协议版本不匹配。
        let mut wrong_version = hello.clone();
        wrong_version.protocol_version = PROTOCOL_VERSION + 1;
        assert_eq!(
            validate_hello(&wrong_version, &token, PROTOCOL_VERSION)
                .expect_err("版本不匹配")
                .code,
            "protocol_mismatch"
        );
        // client 字段携带控制字符 → invalid_hello。
        let mut control = hello.clone();
        control.client = Some("bad\nclient".to_string());
        assert_eq!(
            validate_hello(&control, &token, PROTOCOL_VERSION)
                .expect_err("控制字符")
                .code,
            "invalid_hello"
        );
        // 未知字段拒绝（deny_unknown_fields）。
        let mut value = serde_json::to_value(&hello).expect("hello json");
        value["extra"] = serde_json::json!(1);
        let wire = serde_json::to_vec(&value).expect("json");
        assert!(matches!(
            decode_hello(&wire),
            Err(HelperPipeError::Protocol { .. })
        ));
        // 超长 hello 拒绝。
        let oversized = vec![b'{'; MAX_HELLO_BYTES + 1];
        assert!(matches!(
            decode_hello(&oversized),
            Err(HelperPipeError::Protocol { .. })
        ));
    }

    #[test]
    fn hello_ack_validates_pid_exe_and_error_body() {
        let ack = HelperHelloAck::success(
            false,
            4321,
            Some(r"C:\app\blushift-drive-helper.exe".into()),
        );
        let encoded = encode_hello_ack(&ack).expect("encode ack");
        let decoded = decode_hello_ack(&encoded).expect("decode ack");
        assert_eq!(decoded, ack);
        let info =
            validate_hello_ack(&decoded, PROTOCOL_VERSION, Some(4321), None).expect("ack 校验通过");
        assert!(!info.allow_nv_write);
        assert_eq!(info.helper_pid, 4321);

        // pid 不匹配（冒名管道）。
        let error = validate_hello_ack(&decoded, PROTOCOL_VERSION, Some(9999), None)
            .expect_err("pid 不匹配");
        assert!(matches!(
            error,
            HelperPipeError::Hello(HelloError {
                code: "unauthorized",
                ..
            })
        ));

        // exe 路径不匹配（Windows 大小写不敏感）。
        let mismatch = validate_hello_ack(
            &decoded,
            PROTOCOL_VERSION,
            Some(4321),
            Some(r"c:\other\blushift-drive-helper.exe"),
        )
        .expect_err("路径不匹配");
        assert!(matches!(
            mismatch,
            HelperPipeError::Hello(HelloError {
                code: "unauthorized",
                ..
            })
        ));
        let case_insensitive = validate_hello_ack(
            &decoded,
            PROTOCOL_VERSION,
            Some(4321),
            Some(r"C:\APP\Blushift-Drive-Helper.EXE"),
        )
        .expect("Windows 路径比较大小写不敏感");
        assert_eq!(case_insensitive.helper_pid, 4321);

        // ok=false → 携带 error body。
        let failure = HelperHelloAck::failure(&HelloError::unauthorized("bad token"));
        let decoded = decode_hello_ack(&encode_hello_ack(&failure).unwrap()).unwrap();
        let error = validate_hello_ack(&decoded, PROTOCOL_VERSION, None, None)
            .expect_err("失败 ack 必须 Err");
        assert!(error.to_string().contains("unauthorized"), "{error}");

        // 服务端 protocol_mismatch 分类必须保留（不能被改写成 handshake_failed，
        // 否则 map_pipe_connect_error 无法映射成 HELPER_PROTOCOL）。
        let mismatch = HelperHelloAck::failure(&HelloError::protocol_mismatch(2, 1));
        let decoded = decode_hello_ack(&encode_hello_ack(&mismatch).unwrap()).unwrap();
        let error = validate_hello_ack(&decoded, PROTOCOL_VERSION, None, None)
            .expect_err("协议版本不匹配必须 Err");
        assert!(
            matches!(
                error,
                HelperPipeError::Hello(HelloError {
                    code: "protocol_mismatch",
                    ..
                })
            ),
            "{error:?}"
        );

        // 期望 exe 但 ack 省略 helperExe：必须拒绝（否则冒名服务端可绕过路径校验）。
        let omitted = HelperHelloAck::success(false, 4321, None);
        let error = validate_hello_ack(
            &omitted,
            PROTOCOL_VERSION,
            Some(4321),
            Some(r"C:\app\blushift-drive-helper.exe"),
        )
        .expect_err("省略 helperExe 必须拒绝");
        assert!(
            matches!(
                error,
                HelperPipeError::Hello(HelloError {
                    code: "unauthorized",
                    ..
                })
            ),
            "{error:?}"
        );
    }

    #[test]
    fn normalize_windows_path_handles_prefixes_separators_and_dot_segments() {
        assert_eq!(
            normalize_windows_path(r"\\?\C:\App\blushift-drive-helper.exe"),
            r"C:\App\blushift-drive-helper.exe"
        );
        assert_eq!(
            normalize_windows_path(r"\??\C:\App\blushift-drive-helper.exe"),
            r"C:\App\blushift-drive-helper.exe"
        );
        assert_eq!(
            normalize_windows_path("C:/App//./bin/../blushift-drive-helper.exe"),
            r"C:\App\blushift-drive-helper.exe"
        );
        assert_eq!(
            normalize_windows_path(r"c:\app\blushift-drive-helper.exe\"),
            r"c:\app\blushift-drive-helper.exe"
        );
        assert_eq!(
            normalize_windows_path(r"\\server\share\helper.exe"),
            r"\\server\share\helper.exe"
        );
        // `\\?\UNC\` / `\??\UNC\` 必须还原为普通 UNC（否则 is_unc=false，与
        // `\\server\share\...` 比较永远不相等；审查 Major）。
        assert_eq!(
            normalize_windows_path(r"\\?\UNC\server\share\helper.exe"),
            r"\\server\share\helper.exe"
        );
        assert_eq!(
            normalize_windows_path(r"\??\unc\SERVER\share\helper.exe"),
            r"\\SERVER\share\helper.exe"
        );
        assert_eq!(
            normalize_windows_path(r"\\?\unc\server\share\helper.exe"),
            r"\\server\share\helper.exe"
        );
        // `..` 不得弹出盘符根 / UNC 共享根（审查 Major）。
        assert_eq!(
            normalize_windows_path(r"C:\..\foo\helper.exe"),
            r"C:\foo\helper.exe"
        );
        assert_eq!(normalize_windows_path(r"C:\.."), r"C:");
        assert_eq!(
            normalize_windows_path(r"C:\App\..\..\helper.exe"),
            r"C:\helper.exe"
        );
        assert_eq!(
            normalize_windows_path(r"\\server\share\..\helper.exe"),
            r"\\server\share\helper.exe"
        );
        // 相对路径开头的 `..` 仍保留。
        assert_eq!(
            normalize_windows_path(r"..\..\bin\helper.exe"),
            r"..\..\bin\helper.exe"
        );
        assert_eq!(normalize_windows_path("  "), "");
        // 规范化后大小写不敏感比较；正斜杠/扩展前缀/相对误配不再误报。
        assert!(paths_equal(
            r"C:\App\blushift-drive-helper.exe",
            r"\\?\c:\app\BLUSHIFT-drive-helper.EXE"
        ));
        assert!(paths_equal(
            "C:/App/blushift-drive-helper.exe",
            r"C:\App\.\blushift-drive-helper.exe"
        ));
        assert!(paths_equal(
            r"\\?\UNC\server\share\helper.exe",
            r"\\server\share\helper.exe"
        ));
        assert!(!paths_equal(
            r"C:\App\blushift-drive-helper.exe",
            r"C:\Other\blushift-drive-helper.exe"
        ));
    }

    #[test]
    fn hello_protocol_mismatch_message_assigns_helper_and_client_versions() {
        // 服务端拒绝：ack.protocolVersion 是 helper 版本（1），客户端期望版本是 2。
        let ack = HelperHelloAck::failure(&HelloError::protocol_mismatch(1, 2));
        let decoded = decode_hello_ack(&encode_hello_ack(&ack).expect("encode")).expect("decode");
        let error = validate_hello_ack(&decoded, 2, None, None).expect_err("版本不匹配必须拒绝");
        let HelperPipeError::Hello(hello) = error else {
            panic!("应为握手错误：{error:?}");
        };
        assert_eq!(hello.code, "protocol_mismatch");
        assert!(
            hello.message.contains("helper=1") && hello.message.contains("客户端=2"),
            "文案中 helper/客户端版本归属反转：{}",
            hello.message
        );
    }

    #[cfg(windows)]
    #[test]
    fn pipe_server_rejects_invalid_owner_sid_to_prevent_sddl_injection() {
        // 典型 SDDL 注入载荷：close paren + 追加 Everyone GA ACE。
        let error = PipeServer::new(unique_test_pipe_name().as_str(), "S-1-5-21-1)(A;;GA;;;WD")
            .expect_err("非法 owner SID 必须被拒绝");
        assert!(
            matches!(error, HelperPipeError::InvalidSid { .. }),
            "应报 InvalidSid：{error:?}"
        );
        // 空 SID 同样拒绝（不得生成 `(A;;GRGW;;;)` 这类畸形 ACE）。
        let error = PipeServer::new(unique_test_pipe_name().as_str(), "")
            .expect_err("空 owner SID 必须被拒绝");
        assert!(
            matches!(error, HelperPipeError::InvalidSid { .. }),
            "{error:?}"
        );
    }

    // ── 连接级控制帧 ────────────────────────────────────────────────────

    #[test]
    fn control_frame_roundtrip_and_strict_decode() {
        let encoded = encode_control(&PipeControlRequest::shutdown()).expect("encode control");
        assert!(!encoded.iter().any(|byte| *byte == b'\n'));
        let decoded = decode_control(&encoded).expect("decode control");
        assert!(decoded.is_supported());
        assert_eq!(decoded.control, PIPE_CONTROL_SHUTDOWN);
        // 业务请求（无 control 字段）不被识别为控制帧。
        assert_eq!(
            try_decode_control(br#"{"requestId":"x","op":"probe"}"#).unwrap(),
            None
        );
        // 非法 JSON 也不是控制帧（交给业务层报 invalid_json）。
        assert_eq!(try_decode_control(b"{not json").unwrap(), None);
        // 声明了 control 但形状非法 → 协议错误。
        assert!(try_decode_control(br#"{"control":"shutdown","extra":1}"#).is_err());
        assert!(try_decode_control(br#"{"control":1}"#).is_err());
        // 未知 control 帧可解析但不受支持（由服务端拒绝）。
        let unknown = decode_control(br#"{"control":"reboot"}"#).expect("可解析");
        assert!(!unknown.is_supported());

        let ack = PipeControlAck::shutdown_ok(0);
        let encoded = encode_control_ack(&ack).expect("encode ack");
        let decoded = decode_control_ack(&encoded).expect("decode ack");
        assert!(decoded.ok);
        assert_eq!(decoded.exit_code, Some(0));
        let rejected = PipeControlAck::rejected("reboot", "不支持的控制帧");
        let decoded = decode_control_ack(&encode_control_ack(&rejected).unwrap()).unwrap();
        assert!(!decoded.ok);
        assert_eq!(decoded.message.as_deref(), Some("不支持的控制帧"));
    }

    // ── 行分帧 ──────────────────────────────────────────────────────────

    #[test]
    fn scan_line_handles_complete_need_more_crlf_and_toolong() {
        assert_eq!(
            scan_line(b"{\"a\":1}\nrest", 64),
            LineScan::Complete {
                line: b"{\"a\":1}".to_vec(),
                consumed: 8,
            }
        );
        assert_eq!(scan_line(b"{\"a\"", 64), LineScan::NeedMore);
        assert_eq!(
            scan_line(b"line\r\n", 64),
            LineScan::Complete {
                line: b"line".to_vec(),
                consumed: 6,
            }
        );
        assert_eq!(
            scan_line(b"\n", 64),
            LineScan::Complete {
                line: Vec::new(),
                consumed: 1,
            }
        );
        assert_eq!(scan_line(b"abcdefghij", 4), LineScan::TooLong);
        assert_eq!(scan_line(b"abcde\n", 4), LineScan::TooLong);
        assert_eq!(
            scan_line(b"abcd\n", 4),
            LineScan::Complete {
                line: b"abcd".to_vec(),
                consumed: 5,
            }
        );
    }

    #[test]
    fn encode_line_rejects_empty_embedded_newline_and_oversize() {
        assert_eq!(encode_line(b"{\"a\":1}").unwrap(), b"{\"a\":1}\n");
        assert!(matches!(
            encode_line(b""),
            Err(HelperPipeError::Protocol { .. })
        ));
        assert!(matches!(
            encode_line(b"a\nb"),
            Err(HelperPipeError::Protocol { .. })
        ));
        assert!(matches!(
            encode_line(b"a\rb"),
            Err(HelperPipeError::Protocol { .. })
        ));
        let oversized = vec![b'a'; MAX_LINE_BYTES + 1];
        assert!(matches!(
            encode_line(&oversized),
            Err(HelperPipeError::Protocol { .. })
        ));
    }

    // ── 本机命名管道回环（不访问光驱、不触发 UAC）───────────────────────

    #[cfg(windows)]
    fn unique_test_pipe_name() -> String {
        format!(
            r"\\.\pipe\blushift-drive-helper-test-{}-{}",
            std::process::id(),
            &generate_session_token()[..8]
        )
    }

    #[cfg(windows)]
    #[test]
    fn local_named_pipe_roundtrip_with_hello() {
        let token = generate_session_token();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        assert!(is_valid_user_sid(&sid), "SID 形态：{sid}");
        let pipe_name = unique_test_pipe_name();

        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_token = token.clone();
        let server_thread = std::thread::spawn(move || {
            let mut connection = server.accept().expect("accept 客户端");
            connection
                .accept_hello(&server_token, HELLO_TIMEOUT, false)
                .expect("服务端握手");
            // 之后按 NDJSON 逐条回：用 helper_protocol 的响应 DTO 验证单行约束。
            let line = connection.read_line(HELLO_TIMEOUT).expect("读请求");
            let request = super::super::helper_protocol::decode_request(&line).expect("请求可解码");
            assert_eq!(request.op(), super::super::helper_protocol::HelperOp::Probe);
            let response = HelperResponse::error(
                request.request_id,
                HelperErrorInfo::new(HelperErrorCode::Internal, "local pipe test"),
            );
            let encoded = response.encode().expect("响应编码");
            connection.write_line(&encoded).expect("写响应");
        });

        let mut client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
        let info = client
            .perform_hello(&token, HELLO_TIMEOUT, Some(std::process::id()), None)
            .expect("客户端握手");
        assert!(!info.allow_nv_write);
        assert_eq!(info.helper_pid, std::process::id());

        // 用 HelperTransport::request 发一条 helper_protocol 请求，验证 NDJSON 往返。
        let request = HelperRequest::probe("pipe-req", 'F')
            .expect("构造请求")
            .encode()
            .expect("编码请求");
        let response =
            crate::scsi::helper::HelperTransport::request(&mut client, &request, HELLO_TIMEOUT)
                .expect("请求往返");
        let decoded = decode_response(&response).expect("响应是合法协议 DTO");
        assert!(!decoded.ok);
        assert_eq!(decoded.request_id, "pipe-req");
        server_thread.join().expect("服务端线程结束");

        // 连不存在的管道 → NotFound（快速失败，不等待完整超时）。
        let missing = format!(
            r"\\.\pipe\blushift-drive-helper-missing-{}",
            std::process::id()
        );
        let error = connect_pipe(&missing, Duration::from_millis(50)).expect_err("不存在");
        assert!(
            matches!(
                error,
                HelperPipeError::NotFound | HelperPipeError::Timeout { .. }
            ),
            "{error:?}"
        );
    }

    /// 服务端握手失败：客户端必须读到结构化 `unauthorized`（而不是 Disconnected/
    /// broken pipe），证明失败 ack 在断开前已刷盘。
    #[cfg(windows)]
    #[test]
    fn local_named_pipe_handshake_failure_returns_structured_error() {
        let pipe_name = unique_test_pipe_name();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_thread = std::thread::spawn(move || {
            let mut connection = server.accept().expect("accept 客户端");
            let error = connection
                .accept_hello("00000000000000000000000000000000", HELLO_TIMEOUT, false)
                .expect_err("token 不匹配必须握手失败");
            assert!(
                matches!(
                    error,
                    HelperPipeError::Hello(HelloError {
                        code: "unauthorized",
                        ..
                    })
                ),
                "服务端应判定 unauthorized：{error:?}"
            );
            // 连接守卫 Drop → DisconnectNamedPipe；句柄保留在 server 中可再次 accept。
        });

        let mut client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
        let error = client
            .perform_hello(&generate_session_token(), HELLO_TIMEOUT, None, None)
            .expect_err("对端 token 不匹配");
        assert!(
            matches!(
                error,
                HelperPipeError::Hello(HelloError {
                    code: "unauthorized",
                    ..
                })
            ),
            "客户端应收到结构化 unauthorized，实际：{error:?}"
        );
        server_thread.join().expect("服务端线程结束");
    }

    /// 服务端连写两帧后关闭：客户端必须完整读出两帧（不得被 broken pipe 吞掉）。
    #[cfg(windows)]
    #[test]
    fn local_named_pipe_buffered_frames_survive_disconnect() {
        let pipe_name = unique_test_pipe_name();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_thread = std::thread::spawn(move || {
            let mut connection = server.accept().expect("accept 客户端");
            connection.write_line(b"{\"frame\":1}").expect("写第一帧");
            connection.write_line(b"{\"frame\":2}").expect("写第二帧");
            // 连接守卫 Drop：断开（句柄不关闭，服务端可复用）。
        });

        let mut client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
        let first = client.read_line(HELLO_TIMEOUT).expect("读第一帧");
        assert_eq!(first, b"{\"frame\":1}");
        let second = client.read_line(HELLO_TIMEOUT).expect("读第二帧");
        assert_eq!(second, b"{\"frame\":2}");
        // 之后对端已断开 → Disconnected（不是无限等待）。
        let error = client
            .read_line(Duration::from_millis(200))
            .expect_err("已断开");
        assert!(
            matches!(
                error,
                HelperPipeError::Disconnected | HelperPipeError::Timeout { .. }
            ),
            "{error:?}"
        );
        server_thread.join().expect("服务端线程结束");
    }

    /// shutdown 控制帧闭环：客户端请求 → 服务端 ack（已刷盘）→ 连接断开。
    #[cfg(windows)]
    #[test]
    fn local_named_pipe_shutdown_control_roundtrip() {
        let token = generate_session_token();
        let pipe_name = unique_test_pipe_name();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_token = token.clone();
        let server_thread = std::thread::spawn(move || {
            let mut connection = server.accept().expect("accept 客户端");
            connection
                .accept_hello(&server_token, HELLO_TIMEOUT, false)
                .expect("服务端握手");
            let line = connection.read_line(HELLO_TIMEOUT).expect("读控制帧");
            let control = try_decode_control(&line)
                .expect("控制帧可解析")
                .expect("必须是控制帧");
            assert_eq!(control.control, PIPE_CONTROL_SHUTDOWN);
            let encoded = encode_control_ack(&PipeControlAck::shutdown_ok(0)).expect("编码 ack");
            connection.write_line(&encoded).expect("写 ack");
            connection.flush().expect("ack 刷盘");
        });

        let mut client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
        client
            .perform_hello(&token, HELLO_TIMEOUT, Some(std::process::id()), None)
            .expect("客户端握手");
        let exit_code = client.request_shutdown(HELLO_TIMEOUT).expect("优雅退出");
        assert_eq!(exit_code, 0);
        server_thread.join().expect("服务端线程结束");
    }

    /// 服务端同一句柄可循环 accept：连接守卫 Drop 后再次连接仍可服务（无重建空窗）。
    #[cfg(windows)]
    #[test]
    fn local_named_pipe_server_reuses_single_instance_handle() {
        let pipe_name = unique_test_pipe_name();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_thread = std::thread::spawn(move || {
            for index in 0..2 {
                let mut connection = server.accept().expect("accept 客户端");
                let line = connection.read_line(HELLO_TIMEOUT).expect("读请求");
                assert_eq!(line, format!("ping-{index}").into_bytes());
                connection
                    .write_line(format!("pong-{index}").as_bytes())
                    .expect("写响应");
            }
        });
        for index in 0..2 {
            let mut client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
            client
                .write_line(format!("ping-{index}").as_bytes())
                .expect("写请求");
            let response = client.read_line(HELLO_TIMEOUT).expect("读响应");
            assert_eq!(response, format!("pong-{index}").into_bytes());
            // client Drop 关闭客户端句柄，服务端可复用实例。
        }
        server_thread.join().expect("服务端线程结束");
    }

    // ── 有界刷盘（Blocking 回归测试）─────────────────────────────────────

    /// 回归 Blocking 1：客户端连上后**不读**服务端写入的数据，服务端 Drop 时的刷盘必须
    /// 在 [`PIPE_FLUSH_TIMEOUT`] 附近返回，不得永久阻塞（单线程服务端/单实例不能被挂死）。
    #[cfg(windows)]
    #[test]
    fn server_drop_flush_is_bounded_when_client_never_reads() {
        let pipe_name = unique_test_pipe_name();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_thread = std::thread::spawn(move || {
            let mut connection = server.accept().expect("accept 客户端");
            connection
                .write_line(br#"{"unread":true}"#)
                .expect("写一帧");
            // connection Drop：有界刷盘 + DisconnectNamedPipe。
        });
        let started = std::time::Instant::now();
        let client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
        // 客户端刻意不读且保持句柄打开（未读数据让 FlushFileBuffers 会阻塞）。
        server_thread.join().expect("服务端线程结束");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "有界刷盘最坏应远小于 3s（实际 {elapsed:?}）；无界 FlushFileBuffers 会永久挂起"
        );
        drop(client);
    }

    /// 回归 Blocking 1：对端不读 ack 时，客户端 `request_shutdown` 必须在自己的 timeout
    /// 内返回 `Timeout`（旧实现在 flush 处绕过 ack 超时无限等待）。
    #[cfg(windows)]
    #[test]
    fn request_shutdown_returns_within_timeout_when_server_never_reads() {
        let pipe_name = unique_test_pipe_name();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_thread = std::thread::spawn(move || {
            let _connection = server.accept().expect("accept 客户端");
            // 不读、不写，保持连接直到客户端超时返回。
            std::thread::sleep(Duration::from_millis(600));
        });
        let mut client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
        let started = std::time::Instant::now();
        let error = client
            .request_shutdown(Duration::from_millis(300))
            .expect_err("对端不读 ack 必须超时");
        let elapsed = started.elapsed();
        assert!(
            matches!(error, HelperPipeError::Timeout { .. }),
            "应返回 Timeout：{error:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "request_shutdown 必须在 timeout 附近返回（实际 {elapsed:?}）"
        );
        server_thread.join().expect("服务端线程结束");
    }

    /// 回归 Blocking 1：未认证客户端发错 token 后**不读 ack、不关句柄**，服务端握手失败
    /// 路径 + Drop 必须有界返回，不得永久卡死（旧实现会在失败 ack 的 FlushFileBuffers 处挂死）。
    #[cfg(windows)]
    #[test]
    fn unauthenticated_client_that_never_reads_ack_does_not_block_server() {
        let pipe_name = unique_test_pipe_name();
        let sid = current_user_sid_string().expect("取当前用户 SID");
        let expected_token = generate_session_token();
        let mut server = PipeServer::new(&pipe_name, &sid).expect("创建管道服务器");
        let server_thread = std::thread::spawn(move || {
            let mut connection = server.accept().expect("accept 客户端");
            let error = connection
                .accept_hello(&expected_token, HELLO_TIMEOUT, false)
                .expect_err("错误 token 必须拒绝");
            assert!(
                matches!(
                    error,
                    HelperPipeError::Hello(HelloError {
                        code: "unauthorized",
                        ..
                    })
                ),
                "{error:?}"
            );
            // connection Drop：有界刷盘（客户端不读 ack）+ DisconnectNamedPipe。
        });
        let started = std::time::Instant::now();
        let mut client = connect_pipe(&pipe_name, CONNECT_TIMEOUT).expect("连接管道");
        let wrong =
            encode_hello(&HelperHello::client(&generate_session_token())).expect("编码 hello");
        client.write_line(&wrong).expect("写错误 token 的 hello");
        // 客户端不读 ack、不关句柄：服务端仍必须有界退出。
        server_thread.join().expect("服务端线程结束");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "未认证连接不得永久挂起 helper（实际 {elapsed:?}）"
        );
        drop(client);
    }
}

/// Linux 专属测试：`SO_PEERCRED` 只读取本机 socket 凭据，不涉及设备/UAC。
#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn unix_peer_credentials_report_current_user() {
        use std::os::unix::fs::MetadataExt;

        let (left, right) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let credentials = unix_peer_credentials(&right).expect("SO_PEERCRED");
        let uid = std::fs::metadata("/proc/self").expect("/proc/self").uid();
        assert_eq!(credentials.uid, uid, "SO_PEERCRED uid 必须等于当前进程 uid");
        assert!(credentials.pid > 0, "pid={}", credentials.pid);
        drop((left, right));
    }
}
