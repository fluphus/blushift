//! 主程序侧「驱动模式」**helper 会话管理器**：UAC 启动 / 复用 / 重启、请求发送、
//! 场景编排（播放/抓取）与错误码映射。
//!
//! # 分层
//!
//! ```text
//! commands.rs（Tauri 命令层，DTO/参数校验）
//!   └─ HelperManager<L: HelperLauncher, C: HelperConnector>   ← 本模块（可注入 Mock）
//!        ├─ HelperLauncher   → helper_process::launch_helper（ShellExecuteExW runas）
//!        ├─ HelperConnector  → helper_pipe::connect_pipe + perform_hello（token/pid 校验）
//!        └─ HelperClient<Box<dyn HelperTransport>>（R38 的客户端；requestId/超时/解码校验）
//!             └─ helper_protocol（op 白名单 + NV 请求级门禁）
//! ```
//!
//! # 会话策略（安全 + UX）
//!
//! - **懒启动**：只读操作（`status(start=true)` / `probe` / 播放场景）启动**只读** helper
//!   （不带 `--allow-nv-write`）；需要 NV 的抓取场景（PureRead Perfect）才以
//!   `--allow-nv-write` 启动——失败/取消都会映射成明确错误码，不重试、不循环弹 UAC；
//! - **显式确认**：抓取场景的 NV 写入必须 `confirm=true`（命令层要求前端复选框），否则
//!   在**启动 helper / 触碰设备之前**返回 `[CONFIRM_REQUIRED]`；
//! - **受控重启**：helper 已以只读模式运行、但本次操作需要 NV 时，先在已认证连接上发送
//!   `shutdown` 控制帧让旧实例**自退出**（跨 UAC 边界主程序无权 `TerminateProcess`），
//!   有界等待进程退出后再重新 UAC 启动（用户会再看到一次 UAC 提示）；不会对只读请求做重启；
//! - **存活检查**：`status` 通过 `ShellExecuteEx` 返回的进程句柄检测 helper 是否退出
//!   （`WaitForSingleObject(handle, 0)`），不打开设备、不影响正在抓盘的其它程序；
//! - **断线清理**：传输层错误（helper 崩溃/管道断开）后立即丢弃会话；下次操作会重新
//!   启动 helper（再次 UAC），而不是在坏连接上重试设备命令；
//! - 同一时间只有一个 helper 会话（命令层用 `Mutex` 串行），helper 内部还有同盘
//!   [`super::helper::DriveLocks`] 第二层保护。
//!
//! # 场景（与 `docs/COMMAND-CONTRACT.md` 一致；R115 起由可配置设置生成）
//!
//! 场景计划来自 [`crate::scsi::drive_mode_settings::DriveModeSettings`]（默认值 = R45–R114
//! 的既有策略：播放 quiet / 抓取 performance / ripPureRead perfect）：
//!
//! | scenario | 档位（transient） | PureRead | NV 写入 | 需要 confirm |
//! |---|---|---|---|---|
//! | `playback` | `playbackSpeed`（默认 quiet） | **永不修改** | 否 | 否 |
//! | `rip` | `ripSpeed`（默认 performance） | `ripPureRead`：`off`→不写 / `master`/`perfect`→NV | `pure_read.is_some()` | `pure_read.is_some()` |
//!
//! 播放场景**不写 NV**（`persist=false`）且**永不**改 PureRead；抓取场景的 PureRead
//! `master`/`perfect` 写后若固件静默忽略，helper 返回 `readback_mismatch`——这是**预期软失败**
//! （如 BDR-UD04），本模块把它作为 `ApplyOutcome.pure_read = Some(Err(...))` 返回，不影响
//! 性能档已生效的事实，也不重试写入；`off` 时 `pure_read=None`、不启动可写 helper、无需确认。
//!
//! # 单测
//!
//! 全部离线：`MockLauncher`（记录启动/终止，不创建进程、不弹 UAC）+ `MockConnector`
//! （内存回环到真实 [`super::helper::HelperServer`] + Mock 设备后端）。不访问光驱。

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::drive_mode_settings::DriveModeSettings;
use super::helper::{HelperClient, HelperClientError, HelperTransport, HelperTransportError};
use super::helper_pipe::{self, CONNECT_TIMEOUT, HelperPipeError};
use super::helper_process::{HelperLaunchError, HelperProc};
use super::helper_protocol::{
    HelperData, HelperErrorCode, HelperErrorInfo, HelperOp, HelperRequest, HelperResponse,
    PureReadCapabilityView, SettingsData, WriteData,
};
use super::{PureReadMode, SpeedProfile};

// ─────────────────────────────────────────────────────────────────────────────
// 稳定错误码（命令层以 `[CODE] 消息` 形式 reject）
// ─────────────────────────────────────────────────────────────────────────────

/// 应用侧 helper 错误码（`[CODE] 中文说明`；与 helper 设备错误码同风格但独立命名空间）。
pub mod codes {
    /// 取不到用户 SID / 平台不支持 / helper 环境不可用。
    pub const HELPER_UNAVAILABLE: &str = "HELPER_UNAVAILABLE";
    /// 未找到 `blushift-drive-helper.exe`（未构建/未随应用部署）。
    pub const HELPER_EXE_NOT_FOUND: &str = "HELPER_EXE_NOT_FOUND";
    /// 用户在 UAC 提示中取消提权。
    pub const UAC_CANCELLED: &str = "UAC_CANCELLED";
    /// helper 启动失败（ShellExecuteEx 其它错误/提权被拒绝）。
    pub const HELPER_LAUNCH_FAILED: &str = "HELPER_LAUNCH_FAILED";
    /// helper 未运行（只读状态查询；不是错误）。
    pub const HELPER_NOT_RUNNING: &str = "HELPER_NOT_RUNNING";
    /// 连接 helper 超时。
    pub const HELPER_CONNECT_TIMEOUT: &str = "HELPER_CONNECT_TIMEOUT";
    /// 连接 helper I/O 失败。
    pub const HELPER_CONNECT_FAILED: &str = "HELPER_CONNECT_FAILED";
    /// 握手失败（token/协议版本/对端身份不符）。
    pub const HELPER_AUTH_FAILED: &str = "HELPER_AUTH_FAILED";
    /// helper 已断开（进程退出/管道关闭）。
    pub const HELPER_DISCONNECTED: &str = "HELPER_DISCONNECTED";
    /// 请求超时（设备/传输层）。
    pub const HELPER_TIMEOUT: &str = "HELPER_TIMEOUT";
    /// 协议/编码错误（响应形状、requestId 不匹配等）。
    pub const HELPER_PROTOCOL: &str = "HELPER_PROTOCOL";
    /// helper 进程未以 `--allow-nv-write` 启动（不写 NV）。
    pub const HELPER_NV_DISABLED: &str = "HELPER_NV_WRITE_DISABLED";
    /// NV 写入缺少用户显式确认（未启动 helper、未触碰设备）。
    pub const CONFIRM_REQUIRED: &str = "CONFIRM_REQUIRED";
    /// scenario 取值非法（只接受 `playback` / `rip`）。
    pub const SCENARIO_INVALID: &str = "SCENARIO_INVALID";
    /// 盘符非法。
    pub const INVALID_DRIVE: &str = "INVALID_DRIVE";
    /// helper I/O 错误（其它 Win32 错误）。
    pub const HELPER_IO_ERROR: &str = "HELPER_IO_ERROR";
    /// 光驱不支持 PureRead（F4 未初始化）：**写前门禁拒绝，未发送 NV 写命令**。
    ///
    /// 与 `READBACK_MISMATCH` 一样属于“机型能力”类结果（不是传输故障），
    /// 保留 transient 档位已生效的事实；不重试写入。
    pub const PURE_READ_UNSUPPORTED: &str = "PURE_READ_UNSUPPORTED";
}

/// PureRead 写入被固件静默忽略（读回不匹配）——**唯一**允许按“预期软失败”展示的错误码。
///
/// 其它错误（`HELPER_TIMEOUT` / `DEVICE_BUSY` / `HELPER_DISCONNECTED` …）是真实的传输/设备
/// 故障，必须按真实错误码提示，不能统一话术成“该机型/固件不支持”。
pub const SOFT_PURE_READ_ERROR_CODE: &str = "READBACK_MISMATCH";

/// 启动 helper 后连接/握手失败的补救连接超时：用同一 token 重连一次并请求 helper 优雅退出
/// （避免“已启动但连不上”的孤儿进程占住单实例互斥/管道）。
const HELPER_CLEANUP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// 应用退出时等待已建立会话完成清理的上限。
const HELPER_APP_EXIT_WAIT: Duration = Duration::from_secs(1);

/// 会话锁之外的应用退出信号，启动/握手完成后仍能检查。
#[derive(Clone, Default)]
pub(crate) struct HelperShutdown(Arc<AtomicBool>);

impl HelperShutdown {
    pub(crate) fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub(crate) fn check(&self) -> Result<(), HelperAppError> {
        if self.is_requested() {
            return Err(HelperAppError::new(
                codes::HELPER_UNAVAILABLE,
                "应用正在退出：驱动模式命令已取消",
            ));
        }
        Ok(())
    }
}

/// 应用侧 helper 错误（实现 `Display` 为 `[CODE] 消息`，命令层直接 `to_string()` reject）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperAppError {
    /// 稳定错误码（见 [`codes`] 或 helper 设备错误码大写形式）。
    pub code: String,
    /// 中文可读原因（可直接展示给用户）。
    pub message: String,
    /// 诊断详情（Sense 字节/Win32 错误码等；可选）。
    pub detail: Option<String>,
}

impl HelperAppError {
    /// 构造错误。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            detail: None,
        }
    }

    /// 附加诊断详情。
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// 是否为“PureRead 被固件静默忽略”的预期软失败（仅 `READBACK_MISMATCH`）。
    pub fn is_soft_pure_read_failure(&self) -> bool {
        self.code == SOFT_PURE_READ_ERROR_CODE
    }

    /// 是否为**能力门禁**类结果（该盘不支持 PureRead；未发送 NV 写命令）。
    pub fn is_pure_read_unsupported(&self) -> bool {
        self.code == codes::PURE_READ_UNSUPPORTED
    }
}

impl fmt::Display for HelperAppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.detail {
            Some(detail) => write!(formatter, "[{}] {}（{detail}）", self.code, self.message),
            None => write!(formatter, "[{}] {}", self.code, self.message),
        }
    }
}

impl std::error::Error for HelperAppError {}

/// helper 设备错误码 → 大写稳定码（如 `readback_mismatch` → `READBACK_MISMATCH`）。
///
/// 保持与 `scsi_probe_drive` 的 `[CODE]` 风格一致，前端可按同一正则提取。
pub fn helper_error_code_upper(code: HelperErrorCode) -> &'static str {
    match code {
        HelperErrorCode::InvalidJson => "INVALID_JSON",
        HelperErrorCode::RequestTooLarge => "REQUEST_TOO_LARGE",
        HelperErrorCode::InvalidRequest => "INVALID_REQUEST",
        HelperErrorCode::UnknownOp => "UNKNOWN_OP",
        HelperErrorCode::InvalidDrive => "INVALID_DRIVE",
        HelperErrorCode::InvalidParams => "INVALID_PARAMS",
        HelperErrorCode::NvWriteNotAllowed => "NV_WRITE_NOT_ALLOWED",
        HelperErrorCode::NvWriteDisabled => "NV_WRITE_DISABLED",
        HelperErrorCode::NotOpticalDrive => "NOT_OPTICAL_DRIVE",
        HelperErrorCode::NotPioneerDrive => "NOT_PIONEER_DRIVE",
        HelperErrorCode::AccessDenied => "ACCESS_DENIED",
        HelperErrorCode::DeviceNotReady => "DEVICE_NOT_READY",
        HelperErrorCode::DeviceBusy => "DEVICE_BUSY",
        HelperErrorCode::InvalidFunction => "UNSUPPORTED_SCSI_PASSTHROUGH",
        HelperErrorCode::IoError => "IO_ERROR",
        HelperErrorCode::BadStatus => "BAD_STATUS",
        HelperErrorCode::ShortTransfer => "SHORT_TRANSFER",
        HelperErrorCode::ReadbackMismatch => "READBACK_MISMATCH",
        HelperErrorCode::PureReadUnsupported => "PURE_READ_UNSUPPORTED",
        HelperErrorCode::Timeout => "TIMEOUT",
        HelperErrorCode::TransportError => "TRANSPORT_ERROR",
        HelperErrorCode::Internal => "INTERNAL",
        HelperErrorCode::ResponseTooLarge => "RESPONSE_TOO_LARGE",
    }
}

/// helper 设备错误 → 应用错误（保留稳定码/详情）。
pub fn helper_error_to_app(error: HelperErrorInfo) -> HelperAppError {
    HelperAppError {
        code: helper_error_code_upper(error.code).to_string(),
        message: error.message,
        detail: error.detail,
    }
}

/// UAC/ShellExecute 启动错误 → 应用错误码。
pub fn map_launch_error(error: HelperLaunchError) -> HelperAppError {
    match error {
        HelperLaunchError::ExeNotFound => HelperAppError::new(
            codes::HELPER_EXE_NOT_FOUND,
            "未找到驱动模式助手可执行文件（blushift-drive-helper.exe）：\
             请确认它与主程序在同一目录（开发期先 cargo build --bin blushift-drive-helper）",
        ),
        HelperLaunchError::UacCancelled => HelperAppError::new(
            codes::UAC_CANCELLED,
            "已取消管理员权限请求（UAC）：驱动模式需要管理员权限；播放/识别不受影响。\
             可稍后重试，或改用「安静」等只读操作（仍需要提权助手读取设置）",
        ),
        HelperLaunchError::AccessDenied { win32, message } => HelperAppError::new(
            codes::HELPER_LAUNCH_FAILED,
            format!("提权被系统策略拒绝：{message}"),
        )
        .with_detail(format!("Win32={win32:?}")),
        HelperLaunchError::ShellFailure { win32, message } => HelperAppError::new(
            codes::HELPER_LAUNCH_FAILED,
            format!("启动驱动模式助手失败：{message}"),
        )
        .with_detail(format!("Win32={win32:?}")),
        HelperLaunchError::InvalidSessionToken { message } => HelperAppError::new(
            codes::HELPER_LAUNCH_FAILED,
            format!("拒绝启动驱动模式助手（会话 token 非法，可能是参数注入）：{message}"),
        ),
    }
}

/// 连接/握手错误 → 应用错误码。
pub fn map_pipe_connect_error(error: HelperPipeError) -> HelperAppError {
    match error {
        HelperPipeError::NotFound => HelperAppError::new(
            codes::HELPER_NOT_RUNNING,
            "驱动模式助手未运行（命名管道不存在）",
        ),
        HelperPipeError::Timeout { timeout } => HelperAppError::new(
            codes::HELPER_CONNECT_TIMEOUT,
            "等待驱动模式助手就绪超时（可能仍在启动，或 UAC 提示未处理）",
        )
        .with_detail(format!("{timeout:?}")),
        HelperPipeError::Disconnected => HelperAppError::new(
            codes::HELPER_DISCONNECTED,
            "与驱动模式助手的连接已断开（helper 可能已退出）",
        ),
        HelperPipeError::Hello(hello) => {
            let code = if hello.code == "protocol_mismatch" {
                codes::HELPER_PROTOCOL
            } else {
                codes::HELPER_AUTH_FAILED
            };
            HelperAppError::new(code, format!("驱动模式助手握手失败：{}", hello.message))
        }
        HelperPipeError::Protocol { message } => HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("驱动模式助手协议错误：{message}"),
        ),
        HelperPipeError::Io {
            operation,
            win32,
            message,
        } => {
            let error = HelperAppError::new(
                codes::HELPER_CONNECT_FAILED,
                format!("连接/使用驱动模式助手失败（{operation}）：{message}"),
            );
            match win32 {
                Some(code) => error.with_detail(format!("Win32={code}")),
                None => error,
            }
        }
        HelperPipeError::InvalidSid { message } => HelperAppError::new(
            codes::HELPER_UNAVAILABLE,
            format!("当前用户 SID 不可用，无法连接驱动模式助手：{message}"),
        ),
        HelperPipeError::Unsupported { feature } => HelperAppError::new(
            codes::HELPER_UNAVAILABLE,
            format!("{feature} 仅支持 Windows"),
        ),
    }
}

/// 客户端本地错误（编码/解码/requestId/传输）→ 应用错误码。
pub fn map_client_error(error: &HelperClientError) -> HelperAppError {
    match error {
        HelperClientError::Transport(HelperTransportError::Timeout { timeout }) => {
            HelperAppError::new(
                codes::HELPER_TIMEOUT,
                "等待驱动模式助手响应超时（设备可能忙/无响应）",
            )
            .with_detail(format!("{timeout:?}"))
        }
        HelperClientError::Transport(HelperTransportError::Disconnected) => HelperAppError::new(
            codes::HELPER_DISCONNECTED,
            "驱动模式助手连接已断开（helper 可能已退出）",
        ),
        HelperClientError::Transport(HelperTransportError::Io { message }) => HelperAppError::new(
            codes::HELPER_IO_ERROR,
            format!("驱动模式助手传输 I/O 错误：{message}"),
        ),
        HelperClientError::Transport(HelperTransportError::Protocol { message }) => {
            HelperAppError::new(
                codes::HELPER_PROTOCOL,
                format!("驱动模式助手传输协议错误：{message}"),
            )
        }
        HelperClientError::Protocol(protocol_error) => HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("驱动模式助手协议错误：{protocol_error}"),
        ),
        HelperClientError::RequestIdMismatch { expected, actual } => HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("驱动模式助手响应 requestId 不匹配：期望 {expected:?}，实际 {actual:?}"),
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 场景 / 计划（纯逻辑）
// ─────────────────────────────────────────────────────────────────────────────

/// 「驱动模式」场景（wire 值见 [`DriveScenario::as_str`]，与契约一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriveScenario {
    /// 播放：档位由 `playbackSpeed` 决定（transient，不写 NV）+ PureRead 永不修改。
    Playback,
    /// 抓取：档位由 `ripSpeed` 决定（transient）；PureRead 由 `ripPureRead` 决定
    /// （`off` = 不写 / `master`/`perfect` = NV 写入且需确认）。
    Rip,
}

impl DriveScenario {
    /// 白名单（顺序固定：错误信息/日志稳定）。
    pub const ALL: [Self; 2] = [Self::Playback, Self::Rip];

    /// wire 字符串（严格小写）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::Rip => "rip",
        }
    }

    /// 解析 wire 字符串（大小写/空白/其它值一律 `None`）。
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|scenario| scenario.as_str() == raw)
    }
}

/// 场景 → 具体命令计划（纯数据；单测锁定行为）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveModePlan {
    /// 场景。
    pub scenario: DriveScenario,
    /// 目标 Quiet/Performance 档（播放用 `playbackSpeed`，抓取用 `ripSpeed`）。
    pub quiet_profile: SpeedProfile,
    /// `true` = NV 持久化（当前两个场景**都不用**：播放/抓取档均 transient）。
    pub quiet_persist: bool,
    /// 需要设置的 PureRead 模式（`None` = 不修改；播放场景恒 `None`）。
    pub pure_read: Option<PureReadMode>,
    /// 是否需要 helper 具备 NV 写入许可（`--allow-nv-write`）。
    pub requires_nv_write: bool,
    /// 是否需要用户显式确认（NV 写入前）。
    pub requires_confirm: bool,
}

impl DriveModePlan {
    /// 目标档 wire token（`quiet` / `performance`；与 helper 协议同源）。
    pub const fn speed_token(&self) -> &'static str {
        super::helper_protocol::profile_token(self.quiet_profile)
    }

    /// 目标 PureRead wire token（`None` = 本场景不修改 PureRead）。
    pub const fn pure_read_token(&self) -> Option<&'static str> {
        match self.pure_read {
            Some(mode) => Some(super::helper_protocol::pure_read_mode_token(mode)),
            None => None,
        }
    }

    /// PureRead 目标模式的中文/英文展示名（`None` = 不修改）。
    pub const fn pure_read_label(&self) -> Option<&'static str> {
        match self.pure_read {
            Some(PureReadMode::Off) => Some("Off"),
            Some(PureReadMode::Master) => Some("Master"),
            Some(PureReadMode::Perfect) => Some("Perfect"),
            None => None,
        }
    }
}

/// 场景计划（R115：按持久化设置生成；默认值 = 播放 quiet / 抓取 performance + PureRead Perfect）。
///
/// - 播放场景**永不**改 PureRead（`pure_read = None`），档位用 `playbackSpeed`；
/// - 抓取场景档位用 `ripSpeed`，PureRead 用 `ripPureRead`：`off` → `None`（不写 NV、无需
///   确认）；`master`/`perfect` → `Some(mode)`（NV 写入 + `requires_confirm`）。
pub fn plan_for_scenario(scenario: DriveScenario, settings: &DriveModeSettings) -> DriveModePlan {
    match scenario {
        DriveScenario::Playback => DriveModePlan {
            scenario,
            quiet_profile: settings.playback_speed.speed_profile(),
            quiet_persist: false,
            // 播放场景仍不写 PureRead（与设置无关：设置只影响抓取场景）。
            pure_read: None,
            requires_nv_write: false,
            requires_confirm: false,
        },
        DriveScenario::Rip => {
            let pure_read = settings.rip_pure_read.pure_read_mode();
            DriveModePlan {
                scenario,
                quiet_profile: settings.rip_speed.speed_profile(),
                quiet_persist: false,
                pure_read,
                // NV/confirm 完全由 PureRead 是否启用决定（off = 不写 NV、无需确认）。
                requires_nv_write: pure_read.is_some(),
                requires_confirm: pure_read.is_some(),
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 启动/连接抽象（生产实现 + 单测 Mock 注入点）
// ─────────────────────────────────────────────────────────────────────────────

/// 已建立连接并通过握手的 helper。
pub struct ConnectedHelper {
    /// 后续请求的传输（每条 JSON 一行；[`HelperClient`] 负责编码/解码/requestId）。
    pub transport: Box<dyn HelperTransport + Send>,
    /// helper 报告的 NV 写入许可（来自握手 ack，不是客户端猜测）。
    pub allow_nv_write: bool,
    /// helper 进程 id（握手 ack 回显，客户端已与启动 pid 比对）。
    pub helper_pid: u32,
}

/// 启动 helper（生产：`ShellExecuteExW` + `runas`；单测：记录并返回测试 pid）。
pub trait HelperLauncher: Send + Sync {
    /// 启动一个 helper 进程（`allow_nv_write` = 是否带 `--allow-nv-write`）。
    fn launch(
        &self,
        allow_nv_write: bool,
        session_token: &str,
    ) -> Result<HelperProc, HelperAppError>;

    /// 尽力终止 helper 进程（重启/退出清理；失败忽略）。
    fn terminate(&self, process: &HelperProc);
}

/// 连接 helper 并完成握手（生产：命名管道 + hello；单测：内存回环）。
pub trait HelperConnector: Send + Sync {
    /// 连接指定管道；`expected_helper_pid` 用于校验对端身份（防同名管道冒名）。
    fn connect(
        &self,
        pipe_name: &str,
        session_token: &str,
        expected_helper_pid: Option<u32>,
        timeout: Duration,
    ) -> Result<ConnectedHelper, HelperAppError>;
}

/// 生产启动器：`ShellExecuteExW` + `"runas"`（真实 UAC 提示）。
#[derive(Debug, Default, Clone, Copy)]
pub struct RealHelperLauncher;

impl HelperLauncher for RealHelperLauncher {
    fn launch(
        &self,
        allow_nv_write: bool,
        session_token: &str,
    ) -> Result<HelperProc, HelperAppError> {
        super::helper_process::launch_helper(allow_nv_write, session_token)
            .map_err(map_launch_error)
    }

    fn terminate(&self, process: &HelperProc) {
        process.terminate();
    }
}

/// 生产连接器：命名管道 + 连接级握手（token / 协议版本 / 对端 pid+exe 校验）。
#[derive(Debug, Default, Clone, Copy)]
pub struct RealHelperConnector;

impl HelperConnector for RealHelperConnector {
    fn connect(
        &self,
        pipe_name: &str,
        session_token: &str,
        expected_helper_pid: Option<u32>,
        timeout: Duration,
    ) -> Result<ConnectedHelper, HelperAppError> {
        // `timeout` 是「连接 + 握手」的整体预算：两段共享同一 deadline，避免各自占满
        // timeout 导致最坏耗时翻倍（审查 Nit：connect_pipe + perform_hello 总耗时可达 30s）。
        let deadline = std::time::Instant::now() + timeout;
        let mut connection =
            helper_pipe::connect_pipe(pipe_name, timeout).map_err(map_pipe_connect_error)?;
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(map_pipe_connect_error(HelperPipeError::Timeout { timeout }));
        }
        let expected_exe = helper_exe_path_string();
        let info = connection
            .perform_hello(
                session_token,
                remaining,
                expected_helper_pid,
                expected_exe.as_deref(),
            )
            .map_err(map_pipe_connect_error)?;
        Ok(ConnectedHelper {
            transport: Box::new(connection),
            allow_nv_write: info.allow_nv_write,
            helper_pid: info.helper_pid,
        })
    }
}

/// helper exe 路径字符串（客户端身份校验用；`None` = 未部署，跳过 exe 比对）。
///
/// 先尽量绝对化/规范化（开发期 `BLUSHIFT_HELPER_EXE` 可能是相对路径，直接与 helper 回显的
/// 绝对路径比较会误判冒名）：`canonicalize` 失败时退回 `std::path::absolute`，
/// 最终仍由 `validate_hello_ack` 的 `normalize_windows_path` 统一分隔符与 `\\?\` 前缀。
///
/// **与服务端对称**：`helper_pipe::PipeServerConnection::accept_hello` 也做同样的
/// `canonicalize().or_else(absolute)`，因此 Junction/符号链接/`subst`/8.3 短路径安装下
/// 两侧解析结果一致，不会因规范化不对称而握手必败（审查 Major）。
fn helper_exe_path_string() -> Option<String> {
    let path: PathBuf = super::helper_process::helper_exe_path()?;
    let resolved = path
        .canonicalize()
        .or_else(|_| std::path::absolute(&path))
        .unwrap_or(path);
    Some(resolved.to_string_lossy().into_owned())
}

// 让 `Box<dyn HelperTransport + Send>` 可以直接作为 [`HelperClient`] 的传输实现。
impl HelperTransport for Box<dyn HelperTransport + Send> {
    fn request(
        &mut self,
        request: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, HelperTransportError> {
        (**self).request(request, timeout)
    }

    fn shutdown(&mut self) -> Result<(), HelperTransportError> {
        (**self).shutdown()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 会话状态 / 管理器
// ─────────────────────────────────────────────────────────────────────────────

/// helper 会话状态快照（`drive_helper_status` 的输入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperStatus {
    /// helper 是否在运行（本应用管理的会话存活）。
    pub running: bool,
    /// 命名管道名（含用户 SID；只用于展示/诊断）。
    pub pipe_name: String,
    /// helper 进程 id（未运行为 `None`）。
    pub helper_pid: Option<u32>,
    /// helper 是否具备 NV 写入许可（未运行为 `false`）。
    pub allow_nv_write: bool,
    /// 中文说明（可直接展示）。
    pub message: String,
}

/// `drive_mode_probe` 的结果（已校验的 F4 设置页）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    /// 归一化大写盘符。
    pub drive: char,
    /// 当前 F4 设置（只读）。
    pub settings: SettingsData,
    /// helper 是否具备 NV 写入许可。
    pub allow_nv_write: bool,
    /// helper 进程 id。
    pub helper_pid: u32,
}

/// R132 `query_standard` 的结果（只读标准 SCSI/MMC 详情）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandardQueryOutcome {
    /// helper 返回的标准查询数据（含原始 HEX/降级 notes）。
    pub info: crate::scsi::standard::StandardScsiInfo,
    /// helper 是否具备 NV 写入许可（只读查询通常为 `false`）。
    pub allow_nv_write: bool,
    /// helper 进程 id。
    pub helper_pid: u32,
}

/// R135 `drive_self_test` 的结果（只读 SCSI 自检）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfTestOutcome {
    /// helper 返回的自检结果（supported/status/sense/elapsed/raw）。
    pub info: crate::scsi::drive_self_test::DriveSelfTestInfo,
    /// helper 是否具备 NV 写入许可（只读自检通常为 `false`）。
    pub allow_nv_write: bool,
    /// helper 进程 id。
    pub helper_pid: u32,
}

/// 一次场景应用的结果（命令层转 DTO）。
#[derive(Debug)]
pub struct ApplyOutcome {
    /// 生效场景计划（由设置生成；命令层 DTO 原样返回来源/档位/PureRead/NV/confirm）。
    pub plan: DriveModePlan,
    /// R129：本次读到的 PureRead 能力（来自 F4；不支持时 PureRead 步骤零写命令）。
    pub pure_read_capability: PureReadCapabilityView,
    /// Quiet/Performance 步骤（已读回校验）。
    pub quiet: WriteData,
    /// PureRead 步骤（`None` = 本场景不修改 PureRead；`Some(Err(..))` = 写入未生效，属软失败）。
    pub pure_read: Option<Result<WriteData, HelperAppError>>,
}

impl ApplyOutcome {
    /// 所有请求的变更是否都已读回验证通过。
    pub fn ok(&self) -> bool {
        matches!(self.pure_read, None | Some(Ok(_)))
    }
}

/// 当前 helper 会话。
struct ServingSession {
    client: HelperClient<Box<dyn HelperTransport + Send>>,
    process: HelperProc,
    allow_nv_write: bool,
}

/// 驱动模式 helper 会话管理器（生产泛型实例：[`RealHelperLauncher`] + [`RealHelperConnector`]）。
pub struct HelperManager<L: HelperLauncher, C: HelperConnector> {
    launcher: L,
    connector: C,
    pipe_name: String,
    session: Option<ServingSession>,
    request_sequence: u64,
    shutdown_signal: HelperShutdown,
    /// Linux 生产实例：进程内 `SG_IO`（无 UAC/helper 进程）；注入依赖的单测/嵌入式实例为
    /// `false`，仍走 helper 协议以便在 Windows 与 Linux 上覆盖 launcher/connector/UAC/
    /// 超时/重连等全部路径。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    direct_linux_sg_io: bool,
}

impl<L: HelperLauncher, C: HelperConnector> HelperManager<L, C> {
    /// 用给定的启动器/连接器与管道名构造（管道名通常由 [`Self::with_current_user`] 推导）。
    ///
    /// Linux 生产构造启用进程内 `SG_IO` 直通；需要注入 mock 的测试请用
    /// [`Self::with_deps`]（它强制关闭直通，让 helper 协议路径可被完整覆盖）。
    pub fn new(launcher: L, connector: C, pipe_name: String) -> Self {
        Self {
            launcher,
            connector,
            pipe_name,
            session: None,
            request_sequence: 0,
            shutdown_signal: HelperShutdown::default(),
            direct_linux_sg_io: cfg!(target_os = "linux"),
        }
    }

    /// 注入依赖构造：**始终**走 helper 协议路径（Linux 上也不启用进程内直通）。
    ///
    /// 供单元测试与需要自定义 launcher/connector 的嵌入式调用方使用；生产 Linux 请用
    /// [`Self::new`] / [`Self::with_current_user`] 以获得无 helper 进程的 `SG_IO` 直通。
    pub fn with_deps(launcher: L, connector: C, pipe_name: String) -> Self {
        Self {
            launcher,
            connector,
            pipe_name,
            session: None,
            request_sequence: 0,
            shutdown_signal: HelperShutdown::default(),
            direct_linux_sg_io: false,
        }
    }

    /// 生产构造：按当前用户 SID 推导管道名（`\\.\pipe\blushift-drive-helper-<SID>`）。
    pub fn with_current_user(launcher: L, connector: C) -> Result<Self, HelperAppError> {
        #[cfg(target_os = "linux")]
        {
            // Linux 不需要 UAC helper：进程内 SG_IO。保留构造签名（commands.rs 零改动）。
            let _ = (&launcher, &connector);
            return Ok(Self::new(
                launcher,
                connector,
                format!("unix:blushift-drive-helper-{}", std::process::id()),
            ));
        }
        #[cfg(not(target_os = "linux"))]
        {
            let sid = helper_pipe::current_user_sid_string().map_err(|error| {
                HelperAppError::new(
                    codes::HELPER_UNAVAILABLE,
                    format!("无法获取当前用户 SID，驱动模式不可用：{error}"),
                )
            })?;
            let pipe_name = helper_pipe::helper_pipe_name(&sid).map_err(|error| {
                HelperAppError::new(
                    codes::HELPER_UNAVAILABLE,
                    format!("无法构造驱动模式助手管道名：{error}"),
                )
            })?;
            Ok(Self::new(launcher, connector, pipe_name))
        }
    }

    /// 当前管道名（诊断/状态展示）。
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub(crate) fn shutdown_signal(&self) -> HelperShutdown {
        self.shutdown_signal.clone()
    }

    /// helper 状态；`start=true` 时若未运行则启动只读 helper（会触发 UAC 提示）。
    pub fn status(&mut self, start: bool) -> Result<HelperStatus, HelperAppError> {
        self.shutdown_signal.check()?;
        #[cfg(target_os = "linux")]
        if self.direct_linux_sg_io {
            let _ = start;
            // 进程内直通始终可用（权限在真正打开设备时校验）。
            return Ok(HelperStatus {
                running: true,
                pipe_name: self.pipe_name.clone(),
                helper_pid: Some(std::process::id()),
                allow_nv_write: true,
                message: "Linux 进程内 SCSI 直通（SG_IO）：无需 UAC/提权助手；\
                           /dev/sr* 权限由 cdrom/optical 组控制"
                    .to_string(),
            });
        }
        self.prune_dead_session();
        if self.session.is_some() {
            return Ok(self.running_status());
        }
        if !start {
            return Ok(self.not_running_status());
        }
        self.connect_session(false)?;
        Ok(self.running_status())
    }

    /// 只读探测：读取 F4 当前设置；Windows 必要时启动只读 helper（UAC）。
    pub fn probe(&mut self, drive: char) -> Result<ProbeOutcome, HelperAppError> {
        self.shutdown_signal.check()?;
        #[cfg(target_os = "linux")]
        if self.direct_linux_sg_io {
            return linux_direct::probe(drive);
        }
        self.ensure_session(false)?;
        let request_id = self.next_request_id();
        let request = HelperRequest::read_settings(request_id, drive)
            .map_err(|error| helper_error_to_app(error))?;
        let response = self.send(&request)?;
        let settings = expect_settings(&response)?;
        let Some(session) = self.session.as_ref() else {
            return Err(HelperAppError::new(
                codes::HELPER_NOT_RUNNING,
                "驱动模式助手会话意外丢失（内部错误），请重试",
            ));
        };
        Ok(ProbeOutcome {
            drive: drive.to_ascii_uppercase(),
            settings,
            allow_nv_write: session.allow_nv_write,
            helper_pid: session.process.pid,
        })
    }

    /// 只读标准 SCSI/MMC 查询（R132；Windows 必要时启动只读 helper，会触发 UAC）。
    pub fn query_standard(
        &mut self,
        drive: char,
    ) -> Result<StandardQueryOutcome, HelperAppError> {
        self.shutdown_signal.check()?;
        #[cfg(target_os = "linux")]
        if self.direct_linux_sg_io {
            return linux_direct::query_standard(drive);
        }
        self.ensure_session(false)?;
        let request_id = self.next_request_id();
        let request = HelperRequest::query_standard(request_id, drive)
            .map_err(helper_error_to_app)?;
        let response = self.send(&request)?;
        let info = expect_standard(&response)?;
        let Some(session) = self.session.as_ref() else {
            return Err(HelperAppError::new(
                codes::HELPER_NOT_RUNNING,
                "驱动模式助手会话意外丢失（内部错误），请重试",
            ));
        };
        Ok(StandardQueryOutcome {
            info,
            allow_nv_write: session.allow_nv_write,
            helper_pid: session.process.pid,
        })
    }

    /// 只读 SCSI 自检（R135；必要时启动只读 helper，会触发 UAC）。
    ///
    /// 只发 INQUIRY + SEND DIAGNOSTIC + REQUEST SENSE；不支持该命令的机型返回
    /// `info.supported=false` 的正常结果（不是错误）。helper 不可用/UAC 取消 → 明确错误码。
    pub fn self_test(&mut self, drive: char) -> Result<SelfTestOutcome, HelperAppError> {
        self.shutdown_signal.check()?;
        #[cfg(target_os = "linux")]
        if self.direct_linux_sg_io {
            return linux_direct::self_test(drive);
        }
        self.ensure_session(false)?;
        let request_id = self.next_request_id();
        let request = HelperRequest::drive_self_test(request_id, drive)
            .map_err(helper_error_to_app)?;
        let response = self.send(&request)?;
        let info = expect_self_test(&response)?;
        let Some(session) = self.session.as_ref() else {
            return Err(HelperAppError::new(
                codes::HELPER_NOT_RUNNING,
                "驱动模式助手会话意外丢失（内部错误），请重试",
            ));
        };
        Ok(SelfTestOutcome {
            info,
            allow_nv_write: session.allow_nv_write,
            helper_pid: session.process.pid,
        })
    }

    /// 应用场景（计划由持久化设置生成：播放档/抓取档/PureRead）。
    ///
    /// `settings` 由命令层从 `drive-mode-settings.json` 读取后传入（`apply` 本身不读文件，
    /// 便于离线单测）。`confirm` 只有计划 `requires_confirm`（抓取 PureRead 启用）时才必需；
    /// 缺失确认时在启动 helper / 触碰设备**之前**拒绝（`[CONFIRM_REQUIRED]`）。
    pub fn apply(
        &mut self,
        drive: char,
        scenario: DriveScenario,
        settings: &DriveModeSettings,
        confirm: bool,
    ) -> Result<ApplyOutcome, HelperAppError> {
        self.shutdown_signal.check()?;
        #[cfg(target_os = "linux")]
        if self.direct_linux_sg_io {
            return linux_direct::apply(drive, scenario, settings, confirm);
        }
        {
            let plan = plan_for_scenario(scenario, settings);
            if plan.requires_confirm && !confirm {
                let mode = plan.pure_read_label().unwrap_or("PureRead");
                return Err(HelperAppError::new(
                    codes::CONFIRM_REQUIRED,
                    format!(
                        "PureRead {mode} 会立即写入光驱非易失（NV）配置且不会自动回滚：\
                         必须由用户显式确认后才能执行（本次未启动助手、未触碰设备）；\
                         若不需要写 NV，可在驱动模式设置中把「抓取 PureRead」改为 Off"
                    ),
                ));
            }
            self.ensure_session(plan.requires_nv_write)?;

            // 0) R129：PureRead 能力预检（**只读** `read_settings`，不写任何页）。
            //
            // 与 helper/pioneer 的写前门禁使用同一判定（`SettingsView.capability` 由
            // `pioneer::pure_read_support` 派生）：不支持/未初始化时**不发送 set_pure_read**
            // （零 NV 写命令）；仍继续应用 transient 档位，并把能力与拒绝原因返回给 UI。
            let probed_capability = match plan.pure_read {
                None => None,
                Some(_) => {
                    let request_id = self.next_request_id();
                    let request = HelperRequest::read_settings(request_id, drive)
                        .map_err(helper_error_to_app)?;
                    let response = self.send(&request)?;
                    let settings = expect_settings(&response)?;
                    Some(settings.settings.capability)
                }
            };

            // 1) Quiet/Performance（transient，不写 NV）。
            let request_id = self.next_request_id();
            let quiet_request = HelperRequest::set_quiet(
                request_id,
                drive,
                plan.quiet_profile,
                plan.quiet_persist,
                false,
            )
            .map_err(helper_error_to_app)?;
            let quiet_response = self.send(&quiet_request)?;
            let quiet = expect_write(&quiet_response, HelperOp::SetQuiet)?;
            // 预检只在本场景要改 PureRead 时执行；否则用 Quiet 步骤读到的 before 设置派生能力
            // （同一份 F4 页，覆盖播放/Off 场景，避免额外设备读）。
            let mut pure_read_capability =
                probed_capability.unwrap_or_else(|| quiet.before.capability.clone());

            // 2) PureRead（仅抓取场景；NV 写入；失败不吞掉性能档结果）。
            //
            // 只有 `READBACK_MISMATCH`（固件静默忽略）与 `PURE_READ_UNSUPPORTED`（能力门禁）
            // 是**预期软失败**，保留性能档已生效的事实；其它错误（HELPER_TIMEOUT / DEVICE_BUSY /
            // HELPER_DISCONNECTED / ACCESS_DENIED …）是真实故障，必须按真实错误码返回。
            let pure_read = match plan.pure_read {
                None => None,
                Some(_) if !pure_read_capability.supported => {
                    let error = HelperAppError::new(
                        codes::PURE_READ_UNSUPPORTED,
                        format!(
                            "该光驱不支持 PureRead（{}）：写前能力门禁已拒绝，未发送任何 NV 写命令；\
                             transient 档位不受影响",
                            pure_read_capability.reason
                        ),
                    )
                    .with_detail(pure_read_capability.summary());
                    Some(Err(error))
                }
                Some(mode) => {
                    let request_id = self.next_request_id();
                    let request = HelperRequest::set_pure_read(request_id, drive, mode, true)
                        .map_err(helper_error_to_app)?;
                    let result = match self.send(&request) {
                        Ok(response) => expect_write(&response, HelperOp::SetPureRead),
                        Err(error) => Err(error),
                    };
                    match result {
                        Ok(write) => Some(Ok(write)),
                        Err(error) if error.is_soft_pure_read_failure() => Some(Err(error)),
                        Err(error) if error.is_pure_read_unsupported() => {
                            // 极少见的竞态：预检时 F4 尚可解析，helper 写入前门禁却判定不支持。
                            // 以更保守的“不支持”为准（错误码稳定；仍保留档位结果）。
                            pure_read_capability.supported = false;
                            pure_read_capability.reason_code =
                                codes::PURE_READ_UNSUPPORTED.to_string();
                            pure_read_capability.reason = error.message.clone();
                            Some(Err(error))
                        }
                        Err(error) => return Err(error),
                    }
                }
            };
            Ok(ApplyOutcome {
                plan,
                pure_read_capability,
                quiet,
                pure_read,
            })
        }
    }

    /// 终止 helper（应用退出/用户显式关闭时调用；幂等）。
    ///
    /// 顺序：**先**在已认证连接上发 `shutdown` 控制帧（跨 UAC 边界唯一可靠的自退出路径），
    /// **再**显式关闭管道句柄，最后有界等待进程退出并（仅在强杀成功时）兜底等待。
    pub fn shutdown(&mut self) {
        if let Some(session) = self.session.take() {
            self.stop_session(session);
        }
    }

    /// 应用退出只等待固定时间，余下清理由线程和父进程看门狗继续处理。
    pub(crate) fn shutdown_on_app_exit(mut self)
    where
        Self: 'static,
    {
        if self.session.is_none() {
            return;
        }
        let (done, completion) = std::sync::mpsc::channel();
        // 线程创建失败时闭包被丢弃，会话管道随之关闭，helper 感知断连后自行退出。
        if std::thread::Builder::new()
            .name("blushift-helper-shutdown".to_string())
            .spawn(move || {
                self.shutdown();
                let _ = done.send(());
            })
            .is_ok()
        {
            let _ = completion.recv_timeout(HELPER_APP_EXIT_WAIT);
        }
    }

    // ── 内部 ────────────────────────────────────────────────────────────

    /// 回收一个会话：优雅 shutdown → 关闭管道句柄 → 有界等待退出（**按值接管**）。
    ///
    /// 先 `drop(client)` 关闭客户端管道句柄：helper 的 `serve_connection` 读取才会返回
    /// 断连并退出；句柄未关时跨 UAC 边界的 `TerminateProcess` 又无权，`wait_for_exit(5s)`
    /// 必然白等满 5 秒（审查 Major）。
    fn stop_session(&self, session: ServingSession) {
        let ServingSession {
            mut client,
            process,
            ..
        } = session;
        // 1) 已认证连接上请求 helper 自退出（连接已断时返回错误，忽略）。
        if let Err(error) = client.transport_mut().shutdown() {
            // 不算失败：可能是连接已断（helper 崩溃/被关闭），仍走下面的有界等待兜底。
            let _ = error;
        }
        // 2) 先关闭管道句柄再 terminate：让 helper 侧的读循环立即感知断连。
        drop(client);
        // 3) 有界等待进程退出；超时后仅在 TerminateProcess 成功时才再等待（避免 5s 卡顿）。
        self.launcher.terminate(&process);
    }

    /// 启动 helper 后应用退出或连接/握手失败的回收（避免孤儿提权进程占住单实例）。
    ///
    /// 失败可能来自“helper 还没建好管道”：先用同一 token 再连一次并请求 shutdown（连接成功
    /// 说明管道已就绪），再走有界等待/强杀兜底。helper 自己还有首连宽限看门狗兜底。
    ///
    /// **明确握手拒绝**（`HELPER_AUTH_FAILED` / `HELPER_PROTOCOL`：token/协议/对端身份不符）
    /// 是确定性结果，重连只会重复同一次拒绝并叠加 `HELPER_CLEANUP_CONNECT_TIMEOUT`，
    /// 因此跳过无效重连直接 terminate（审查 Major）。
    fn cleanup_launched(
        &self,
        process: &HelperProc,
        token: &str,
        connect_error: Option<&HelperAppError>,
    ) {
        let handshake_rejected = connect_error.is_some_and(|error| {
            matches!(
                error.code.as_str(),
                codes::HELPER_AUTH_FAILED | codes::HELPER_PROTOCOL
            )
        });
        if !handshake_rejected && process.is_alive() {
            if let Ok(mut connected) = self.connector.connect(
                &self.pipe_name,
                token,
                Some(process.pid),
                HELPER_CLEANUP_CONNECT_TIMEOUT,
            ) {
                let _ = connected.transport.shutdown();
                // 先关管道句柄，helper 的读循环才能尽快断连退出。
                drop(connected);
            }
        }
        self.launcher.terminate(process);
    }

    fn running_status(&self) -> HelperStatus {
        let Some(session) = self.session.as_ref() else {
            return self.not_running_status();
        };
        HelperStatus {
            running: true,
            pipe_name: self.pipe_name.clone(),
            helper_pid: Some(session.process.pid),
            allow_nv_write: session.allow_nv_write,
            message: format!(
                "驱动模式助手运行中（pid {}；NV 写入许可：{}）",
                session.process.pid,
                if session.allow_nv_write {
                    "允许"
                } else {
                    "只读"
                }
            ),
        }
    }

    fn not_running_status(&self) -> HelperStatus {
        HelperStatus {
            running: false,
            pipe_name: self.pipe_name.clone(),
            helper_pid: None,
            allow_nv_write: false,
            message: "驱动模式助手未运行：首次探测/应用会请求管理员权限（UAC）".to_string(),
        }
    }

    /// 若进程句柄报告 helper 已退出，丢弃会话（不重新启动；由下一次操作按需启动）。
    fn prune_dead_session(&mut self) {
        let dead = self
            .session
            .as_ref()
            .map(|session| !session.process.is_alive())
            .unwrap_or(false);
        if dead {
            self.session = None;
        }
    }

    /// 确保存在满足 NV 需求的会话；需要时启动/重启 helper（受控，最多一次 UAC）。
    fn ensure_session(&mut self, need_nv_write: bool) -> Result<(), HelperAppError> {
        self.prune_dead_session();
        if let Some(session) = &self.session {
            if !need_nv_write || session.allow_nv_write {
                return Ok(());
            }
            // 需要 NV 但当前 helper 只读：受控重启（先让旧实例自退出，再重新 UAC 启动）。
            let old = match self.session.take() {
                Some(old) => old,
                None => {
                    return Err(HelperAppError::new(
                        codes::HELPER_NOT_RUNNING,
                        "驱动模式助手会话意外丢失（内部错误），请重试",
                    ));
                }
            };
            self.stop_session(old);
        }
        self.connect_session(need_nv_write)
    }

    fn connect_session(&mut self, need_nv_write: bool) -> Result<(), HelperAppError> {
        let token = helper_pipe::generate_session_token();
        // UAC 可长时间等待。退出期间获得的进程仅用同一 token / PID 认证后回收。
        self.shutdown_signal.check()?;
        let launched = self.launcher.launch(need_nv_write, &token);
        if let Err(error) = self.shutdown_signal.check() {
            if let Ok(process) = launched {
                self.cleanup_launched(&process, &token, None);
            }
            return Err(error);
        }
        let process = launched?;
        let connected = match self.connector.connect(
            &self.pipe_name,
            &token,
            Some(process.pid),
            CONNECT_TIMEOUT,
        ) {
            Ok(connected) => connected,
            Err(error) => {
                // 启动成功但连接失败（含握手失败）：回收进程，避免孤儿管理员进程。
                self.cleanup_launched(&process, &token, Some(&error));
                self.shutdown_signal.check()?;
                return Err(error);
            }
        };
        let session = ServingSession {
            client: HelperClient::new(connected.transport),
            process,
            allow_nv_write: connected.allow_nv_write,
        };
        if let Err(error) = self.shutdown_signal.check() {
            self.stop_session(session);
            return Err(error);
        }
        if need_nv_write && !session.allow_nv_write {
            self.stop_session(session);
            return Err(HelperAppError::new(
                codes::HELPER_NV_DISABLED,
                "驱动模式助手未以 --allow-nv-write 启动：拒绝 NV 写入（helper 进程级门禁）",
            ));
        }
        self.session = Some(session);
        Ok(())
    }

    fn next_request_id(&mut self) -> String {
        self.request_sequence += 1;
        format!("app-{}-{}", std::process::id(), self.request_sequence)
    }

    /// 发送一条已编码请求：传输/解码错误 → 应用错误；helper 业务失败 → `[CODE]` 错误。
    ///
    /// 任何客户端侧错误（Transport / Protocol / `RequestIdMismatch`）都意味着会话不可信，
    /// 统一废止会话（优雅 shutdown + 有界等待退出），下次操作重新 UAC 启动 helper；
    /// 不在坏连接上重试设备命令，也不让旧 helper 占住单实例。
    fn send(&mut self, request: &HelperRequest) -> Result<HelperResponse, HelperAppError> {
        self.shutdown_signal.check()?;
        let outcome = match self.session.as_mut() {
            Some(session) => session.client.send(request),
            None => {
                return Err(HelperAppError::new(
                    codes::HELPER_NOT_RUNNING,
                    "驱动模式助手未运行",
                ));
            }
        };
        match outcome {
            Ok(response) => {
                if !response.ok {
                    let error = response.error.unwrap_or_else(|| {
                        HelperErrorInfo::new(
                            HelperErrorCode::Internal,
                            "驱动模式助手返回了 ok=false 但缺少 error",
                        )
                    });
                    return Err(helper_error_to_app(error));
                }
                Ok(response)
            }
            Err(error) => {
                let app_error = map_client_error(&error);
                // 全部客户端侧错误都废止会话（含 RequestIdMismatch：错包后继续用会持续错位）。
                if let Some(session) = self.session.take() {
                    self.stop_session(session);
                }
                Err(app_error)
            }
        }
    }
}

impl<L: HelperLauncher, C: HelperConnector> Drop for HelperManager<L, C> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Linux：进程内 SCSI 直通（无需 UAC helper / 命名管道）
// ─────────────────────────────────────────────────────────────────────────────
//
// Linux 没有 Windows 的 asInvoker + UAC 提权模型：`/dev/sr*` 的读权限由
// `cdrom`/`optical` 组控制，SG_IO 由内核直接提供。因此不再启动 helper 可执行文件/
// 命名管道，而是在**当前进程内**复用同一套只读/写入门禁（Pioneer 身份门禁、
// readback-first、写后 F4 读回校验）直接执行 SCSI 命令。
//
// 权限失败（EACCES/EPERM）会返回带 `sudo usermod -aG cdrom $USER` 提示的
// `ACCESS_DENIED`；不会尝试提权、不会弹窗、不会循环重试。

#[cfg(target_os = "linux")]
mod linux_direct {
    use super::*;
    use crate::scsi::helper_protocol::{
        HelperOp, PureReadCapabilityView, PureReadView, QuietProfileView, SettingsData,
        SettingsView, WriteData,
    };
    use crate::scsi::pioneer::{
        self, NvWriteToken, PureReadSettings, ReadbackError, WriteError, WriteOutcome,
    };
    use crate::scsi::spti::{SptiDevice, SptiError, SptiTransport};

    /// Linux 进程内“helper” pid（= 当前进程；仅用于 DTO 诊断字段）。
    fn in_process_pid() -> u32 {
        std::process::id()
    }

    /// 打开槽位对应的 `/dev/srN`（只读；写命令由 `pioneer` 的写 API 自行处理）。
    fn open_drive(drive: char) -> Result<SptiDevice, HelperAppError> {
        let path = crate::linux_hw::slot_device_path(drive).ok_or_else(|| {
            HelperAppError::new(
                codes::INVALID_DRIVE,
                format!("非法 Linux 光驱槽位 {drive:?}（只接受 '0'..='9' / 'a'..='z'）"),
            )
        })?;
        SptiDevice::open_path(&path).map_err(linux_spti_error)
    }

    /// `SptiError` → 应用错误（稳定码 + 可读原因；权限错误带组提示）。
    fn linux_spti_error(error: SptiError) -> HelperAppError {
        let code = match &error {
            SptiError::InvalidDriveLetter(_) => "INVALID_DRIVE",
            SptiError::AccessDenied => "ACCESS_DENIED",
            SptiError::InvalidFunction { .. } => "INVALID_FUNCTION",
            SptiError::DeviceNotReady { .. } => "DEVICE_NOT_READY",
            SptiError::DeviceBusy { .. } => "DEVICE_BUSY",
            SptiError::Timeout { .. } => "TIMEOUT",
            SptiError::BadStatus { .. } => "BAD_STATUS",
            SptiError::Io { .. } => "IO_ERROR",
            SptiError::InvalidRequest { .. } => "INVALID_REQUEST",
            SptiError::ShortTransfer { .. } => "SHORT_TRANSFER",
            SptiError::NotOpticalDrive { .. } => "NOT_OPTICAL_DRIVE",
            SptiError::NotPioneerDrive { .. } => "NOT_PIONEER_DRIVE",
            SptiError::PureReadUnsupported { .. } => "PURE_READ_UNSUPPORTED",
            SptiError::AllocationFailed { .. } => "INTERNAL",
        };
        HelperAppError::new(code, error.to_string())
    }

    /// `WriteError` → 应用错误（读回不匹配是“预期软失败”，不是传输故障）。
    fn linux_write_error(error: WriteError) -> HelperAppError {
        match error {
            WriteError::Spti(error) => linux_spti_error(error),
            WriteError::Readback(
                ReadbackError::PureRead { .. } | ReadbackError::QuietProfile { .. },
            ) => HelperAppError::new(
                super::SOFT_PURE_READ_ERROR_CODE,
                error.to_string(),
            ),
        }
    }

    /// 读 F4 前身份门禁：必须是光驱 + Pioneer（厂商专用 READ BUFFER 页）。
    fn ensure_pioneer_optical(device: &mut dyn SptiTransport) -> Result<(), SptiError> {
        let inquiry = pioneer::inquiry(device)?;
        if !inquiry.is_optical() {
            return Err(SptiError::NotOpticalDrive {
                peripheral: inquiry.peripheral,
                vendor: inquiry.vendor,
                model: inquiry.model,
            });
        }
        if !inquiry.is_pioneer() {
            return Err(SptiError::NotPioneerDrive {
                vendor: inquiry.vendor,
                model: inquiry.model,
            });
        }
        Ok(())
    }

    /// 大写无分隔十六进制（与 helper 的 `SettingsView.raw_hex` 完全一致）。
    fn hex_upper(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut output = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(output, "{byte:02X}");
        }
        output
    }

    /// F4 设置页 → 协议视图（与 helper 的 `settings_view` 逐字段一致）。
    fn settings_view(settings: &PureReadSettings) -> SettingsView {
        SettingsView {
            speed_limit_flag: settings.speed_limit_flag,
            raw_hex: hex_upper(&settings.raw),
            pure_read: PureReadView {
                enabled: settings.enabled,
                enabled_raw: settings.enabled_raw,
                mode_value: settings.mode_value(),
                mode_name: settings.mode_name().to_string(),
                initialized: settings.is_initialized(),
            },
            capability: PureReadCapabilityView::from_support(&settings.pure_read_support()),
            quiet_profile: QuietProfileView {
                value: settings.quiet_profile,
                name: settings.quiet_profile_name().to_string(),
            },
        }
    }

    /// `WriteOutcome` → `WriteData`（readback 校验由写 API 内部完成）。
    fn write_data(
        op: HelperOp,
        drive: char,
        nv: bool,
        outcome: &WriteOutcome,
    ) -> WriteData {
        WriteData {
            drive: drive.to_ascii_uppercase().to_string(),
            op,
            wrote: outcome.wrote(),
            nv,
            readback_verified: true,
            before: settings_view(outcome.before()),
            after: settings_view(outcome.after()),
        }
    }

    /// 只读：身份门禁 + F4 设置页（`drive_mode_probe`）。
    pub(super) fn probe(drive: char) -> Result<ProbeOutcome, HelperAppError> {
        let settings = read_settings(drive)?;
        Ok(ProbeOutcome {
            drive: drive.to_ascii_uppercase(),
            settings,
            allow_nv_write: true,
            helper_pid: in_process_pid(),
        })
    }

    /// 只读：标准 SCSI/MMC 详情（`drive_standard_info`）。
    pub(super) fn query_standard(
        drive: char,
    ) -> Result<StandardQueryOutcome, HelperAppError> {
        let mut device = open_drive(drive)?;
        let info = crate::scsi::standard::query_standard_info(&mut device, drive)
            .map_err(linux_spti_error)?;
        Ok(StandardQueryOutcome {
            info,
            allow_nv_write: true,
            helper_pid: in_process_pid(),
        })
    }

    /// 只读：SCSI SEND DIAGNOSTIC 自检（`drive_self_test`）。
    pub(super) fn self_test(drive: char) -> Result<SelfTestOutcome, HelperAppError> {
        let mut device = open_drive(drive)?;
        let info = crate::scsi::drive_self_test::run_self_test(
            &mut device,
            drive,
            crate::scsi::drive_self_test::SelfTestOptions::default(),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .map_err(linux_spti_error)?;
        Ok(SelfTestOutcome {
            info,
            allow_nv_write: true,
            helper_pid: in_process_pid(),
        })
    }

    /// 只读 F4 设置（内部复用；`probe` 与 PureRead 预检共用）。
    fn read_settings(drive: char) -> Result<SettingsData, HelperAppError> {
        let mut device = open_drive(drive)?;
        ensure_pioneer_optical(&mut device).map_err(linux_spti_error)?;
        let settings = pioneer::read_settings_f4(&mut device).map_err(linux_spti_error)?;
        Ok(SettingsData {
            drive: drive.to_ascii_uppercase().to_string(),
            settings: settings_view(&settings),
        })
    }

    /// 场景应用：与 Windows helper 相同的确认/能力门禁 + transient 档位 + PureRead NV 写。
    pub(super) fn apply(
        drive: char,
        scenario: DriveScenario,
        settings: &DriveModeSettings,
        confirm: bool,
    ) -> Result<ApplyOutcome, HelperAppError> {
        let plan = plan_for_scenario(scenario, settings);
        if plan.requires_confirm && !confirm {
            let mode = plan.pure_read_label().unwrap_or("PureRead");
            return Err(HelperAppError::new(
                codes::CONFIRM_REQUIRED,
                format!(
                    "PureRead {mode} 会立即写入光驱非易失（NV）配置且不会自动回滚：\
                     必须由用户显式确认后才能执行（本次未触碰设备）；\
                     若不需要写 NV，可在驱动模式设置中把「抓取 PureRead」改为 Off"
                ),
            ));
        }

        // 0) PureRead 能力预检（只读 F4；不支持时零 NV 写命令）。
        let probed_capability = match plan.pure_read {
            None => None,
            Some(_) => Some(read_settings(drive)?.settings.capability),
        };

        let mut device = open_drive(drive)?;
        ensure_pioneer_optical(&mut device).map_err(linux_spti_error)?;

        // 1) Quiet/Performance（transient；persist=true 时才走 NV 持久化入口）。
        let quiet_outcome = if plan.quiet_persist {
            pioneer::nv_persist_quiet_profile(
                &mut device,
                plan.quiet_profile,
                NvWriteToken::user_confirmed(),
            )
        } else {
            pioneer::set_quiet_profile(&mut device, plan.quiet_profile)
        }
        .map_err(linux_write_error)?;
        let quiet = write_data(HelperOp::SetQuiet, drive, plan.quiet_persist, &quiet_outcome);

        let mut pure_read_capability =
            probed_capability.unwrap_or_else(|| quiet.before.capability.clone());

        // 2) PureRead（仅抓取场景；NV 写入；软失败保留性能档已生效的事实）。
        let pure_read = match plan.pure_read {
            None => None,
            Some(_) if !pure_read_capability.supported => {
                let error = HelperAppError::new(
                    codes::PURE_READ_UNSUPPORTED,
                    format!(
                        "该光驱不支持 PureRead（{}）：写前能力门禁已拒绝，未发送任何 NV 写命令；\
                         transient 档位不受影响",
                        pure_read_capability.reason
                    ),
                )
                .with_detail(pure_read_capability.summary());
                Some(Err(error))
            }
            Some(mode) => {
                let result = pioneer::nv_write_pure_read_mode(
                    &mut device,
                    mode,
                    NvWriteToken::user_confirmed(),
                )
                .map_err(linux_write_error);
                match result {
                    Ok(write) => Some(Ok(write_data(HelperOp::SetPureRead, drive, true, &write))),
                    Err(error) if error.is_soft_pure_read_failure() => Some(Err(error)),
                    Err(error) if error.is_pure_read_unsupported() => {
                        pure_read_capability.supported = false;
                        pure_read_capability.reason_code =
                            codes::PURE_READ_UNSUPPORTED.to_string();
                        pure_read_capability.reason = error.message.clone();
                        Some(Err(error))
                    }
                    Err(error) => return Err(error),
                }
            }
        };

        Ok(ApplyOutcome {
            plan,
            pure_read_capability,
            quiet,
            pure_read,
        })
    }
}

/// 响应 data 必须是 `Settings`。
fn expect_settings(response: &HelperResponse) -> Result<SettingsData, HelperAppError> {
    match response.data.as_ref() {
        Some(HelperData::Settings(settings)) => Ok(settings.clone()),
        Some(other) => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("read_settings 返回了非 Settings 数据：{other:?}"),
        )),
        None => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            "read_settings 响应缺少 data",
        )),
    }
}

/// 响应 data 必须是 `Standard`（R132 只读标准查询）。
fn expect_standard(
    response: &HelperResponse,
) -> Result<crate::scsi::standard::StandardScsiInfo, HelperAppError> {
    match response.data.as_ref() {
        Some(HelperData::Standard(info)) => Ok(info.clone()),
        Some(other) => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("query_standard 返回了非 Standard 数据：{other:?}"),
        )),
        None => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            "query_standard 响应缺少 data",
        )),
    }
}

/// 响应 data 必须是 `SelfTest`（R135 只读自检）。
fn expect_self_test(
    response: &HelperResponse,
) -> Result<crate::scsi::drive_self_test::DriveSelfTestInfo, HelperAppError> {
    match response.data.as_ref() {
        Some(HelperData::SelfTest(info)) => Ok(info.clone()),
        Some(other) => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("drive_self_test 返回了非 SelfTest 数据：{other:?}"),
        )),
        None => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            "drive_self_test 响应缺少 data",
        )),
    }
}

/// 响应 data 必须是 `Write` 且 op 与请求一致。
fn expect_write(
    response: &HelperResponse,
    expected_op: HelperOp,
) -> Result<WriteData, HelperAppError> {
    match response.data.as_ref() {
        Some(HelperData::Write(write)) if write.op == expected_op => Ok(write.clone()),
        Some(other) => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("{} 返回了非预期数据：{other:?}", expected_op.as_str()),
        )),
        None => Err(HelperAppError::new(
            codes::HELPER_PROTOCOL,
            format!("{} 响应缺少 data", expected_op.as_str()),
        )),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（全部离线：Mock 启动器/连接器 + 内存回环 + Mock 设备后端）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::scsi::drive_mode_settings::{
        DriveModeSettings, PlaybackSpeed, RipPureRead, RipSpeed,
    };
    use crate::scsi::helper::{HelperConfig, HelperServer, ScsiBackend};
    use crate::scsi::helper_protocol::{
        HelperErrorCode, InquiryView, ProbeData, PureReadView, QuietProfileView, SettingsView,
    };
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, mpsc};

    struct PausedCall {
        entered: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }

    impl PausedCall {
        fn new() -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered, entry) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            let call = Self {
                entered,
                resume: Mutex::new(resume),
            };
            (Arc::new(call), entry, release)
        }

        fn wait(&self) {
            self.entered.send(()).expect("通知测试调用已暂停");
            self.resume
                .lock()
                .expect("resume")
                .recv_timeout(Duration::from_secs(5))
                .expect("测试解除暂停");
        }
    }

    // ── 设备夹具（纯内存）────────────────────────────────────────────────

    fn sample_settings() -> SettingsView {
        SettingsView {
            speed_limit_flag: 0xFF,
            raw_hex: "FFFF010101FE0100".to_string(),
            pure_read: PureReadView {
                enabled: true,
                enabled_raw: 0x01,
                mode_value: 0x01FE,
                mode_name: "Perfect".to_string(),
                initialized: true,
            },
            capability: PureReadCapabilityView::from_support(
                &crate::scsi::pioneer::pure_read_support(
                    0x01,
                    crate::scsi::pioneer::RawMode::PERFECT,
                ),
            ),
            quiet_profile: QuietProfileView {
                value: 1,
                name: "Performance".to_string(),
            },
        }
    }

    /// BDR-UD04 真机 F4 字段（未初始化）：能力判定为不支持。
    fn unsupported_settings() -> SettingsView {
        let mut view = sample_settings();
        view.pure_read.enabled = false;
        view.pure_read.enabled_raw = 0xFF;
        view.pure_read.mode_value = 0xFFFF;
        view.pure_read.mode_name = "Unknown".to_string();
        view.pure_read.initialized = false;
        view.raw_hex = "FFFF0101FFFFFF00".to_string();
        view.capability = PureReadCapabilityView::from_support(
            &crate::scsi::pioneer::pure_read_support(0xFF, crate::scsi::pioneer::RawMode(0xFFFF)),
        );
        view
    }

    fn sample_probe(drive: char) -> ProbeData {
        ProbeData {
            drive: drive.to_string(),
            device_path: format!("\\\\.\\{drive}:"),
            is_pioneer: true,
            serial: Some("FAKE00000001".to_string()),
            inquiry: InquiryView {
                peripheral: 0x05,
                vendor: "PIONEER".to_string(),
                model: "BD-RW   BDR-211M".to_string(),
                revision: "1.53".to_string(),
                display_name: "PIONEER BD-RW   BDR-211M 1.53".to_string(),
                vendor_specific: Some("20/08/03".to_string()),
                is_optical: true,
                is_pioneer: true,
            },
            capability: None,
            settings: Some(sample_settings()),
        }
    }

    fn sample_write(op: HelperOp, nv: bool) -> WriteData {
        sample_write_with(op, nv, sample_settings())
    }

    fn sample_write_with(op: HelperOp, nv: bool, settings: SettingsView) -> WriteData {
        WriteData {
            drive: "F".to_string(),
            op,
            wrote: true,
            nv,
            readback_verified: true,
            before: settings.clone(),
            after: settings,
        }
    }

    fn sample_standard_info(drive: char) -> crate::scsi::standard::StandardScsiInfo {
        crate::scsi::standard::StandardScsiInfo {
            drive: drive.to_ascii_uppercase().to_string(),
            device_path: format!("\\\\.\\{drive}:"),
            inquiry: crate::scsi::standard::InquiryInfo {
                peripheral: 0x05,
                vendor: "PIONEER".to_string(),
                product: "BD-RW   BDR-211M".to_string(),
                revision: "1.53".to_string(),
                vendor_specific: Some("20/08/03".to_string()),
                display_name: "PIONEER BD-RW   BDR-211M 1.53".to_string(),
                is_optical: true,
            },
            serial: Some("FAKE00000001".to_string()),
            serial_source: Some("SCSI GET CONFIG feature 0x0108".to_string()),
            firmware_version: Some("1.53".to_string()),
            firmware_date: Some("2020-08-03".to_string()),
            firmware_date_source: Some("SCSI INQUIRY vendor-specific".to_string()),
            aacs: Some(crate::scsi::standard::AacsFeature {
                additional_length: 4,
                descriptor_hex: "010D080413010101".to_string(),
                bus_encryption_flags: Some(0x13),
                bus_encryption_capable: Some(true),
            }),
            current_profile: Some(0x0040),
            current_profile_name: Some("BD-ROM".to_string()),
            disc_type: Some("BD-ROM UHD".to_string()),
            disc_type_identifier: Some("BDU2".to_string()),
            disc_type_code: Some(9),
            layer_count: Some(3),
            capacity_bytes: Some(100_085_661_696),
            last_lba: Some(48_869_951),
            block_length: Some(2048),
            gui_size_label: Some("93.21 Gb".to_string()),
            udf: Some(crate::scsi::standard::UdfDescriptorInfo {
                lba: 32,
                blocks: 16,
                pvd_found: true,
                lvd_found: true,
                recording_timestamp: Some("2024-09-05 12:21:00".to_string()),
                recording_timestamp_hex: Some("E011E80709050C15000C3C00".to_string()),
                volume_label: Some("DemoMedia concert presentation 2024".to_string()),
                pvd_volume_identifier: Some("DemoMedia concert presentation".to_string()),
            }),
            mkb_from_drive: None,
            raw: crate::scsi::standard::StandardRawDumps::default(),
            notes: Vec::new(),
        }
    }

    /// R135：自检结果样例（真实 UD04 语义：GOOD + 0x0E Sense 长度）。
    fn sample_self_test_info(
        drive: char,
    ) -> crate::scsi::drive_self_test::DriveSelfTestInfo {
        let mut info = crate::scsi::drive_self_test::DriveSelfTestInfo::synthetic(
            drive,
            crate::scsi::drive_self_test::status::GOOD,
            42,
            "mock 自检 GOOD",
        );
        info.supported = Some(true);
        info.sense_key = Some(0);
        info.sense_code = Some("0x00/0x00/0x00".to_string());
        info.scsi_status = Some(0);
        info.raw.send_diagnostic_cdb = "1D 04 00 00 00 00".to_string();
        info
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum BackendCall {
        Probe(char),
        QueryStandard(char),
        SelfTest(char),
        ReadSettings(char),
        SetQuiet(char, SpeedProfile, bool),
        SetPureRead(char, PureReadMode),
    }

    /// 内存设备后端（记录调用；可注入失败）。
    #[derive(Debug, Default, Clone)]
    struct MockBackend {
        calls: Arc<Mutex<Vec<BackendCall>>>,
        failure: Option<HelperErrorInfo>,
        pure_read_readback_mismatch: bool,
        set_pure_read_failure: Option<HelperErrorInfo>,
        /// 覆盖 `read_settings` 返回的 F4 视图（如 UD04 未初始化页）。
        settings_override: Option<SettingsView>,
    }

    impl ScsiBackend for MockBackend {
        fn probe(&mut self, drive_letter: char) -> Result<ProbeData, HelperErrorInfo> {
            self.calls
                .lock()
                .expect("calls")
                .push(BackendCall::Probe(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_probe(drive_letter)),
            }
        }

        fn query_standard(
            &mut self,
            drive_letter: char,
        ) -> Result<crate::scsi::standard::StandardScsiInfo, HelperErrorInfo> {
            self.calls
                .lock()
                .expect("calls")
                .push(BackendCall::QueryStandard(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_standard_info(drive_letter)),
            }
        }

        fn self_test(
            &mut self,
            drive_letter: char,
        ) -> Result<crate::scsi::drive_self_test::DriveSelfTestInfo, HelperErrorInfo> {
            self.calls
                .lock()
                .expect("calls")
                .push(BackendCall::SelfTest(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_self_test_info(drive_letter)),
            }
        }

        fn read_settings(&mut self, drive_letter: char) -> Result<SettingsData, HelperErrorInfo> {
            self.calls
                .lock()
                .expect("calls")
                .push(BackendCall::ReadSettings(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(SettingsData {
                    drive: drive_letter.to_string(),
                    settings: self
                        .settings_override
                        .clone()
                        .unwrap_or_else(sample_settings),
                }),
            }
        }

        fn set_quiet(
            &mut self,
            drive_letter: char,
            profile: SpeedProfile,
            persist: bool,
        ) -> Result<WriteData, HelperErrorInfo> {
            self.calls
                .lock()
                .expect("calls")
                .push(BackendCall::SetQuiet(drive_letter, profile, persist));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_write_with(
                    HelperOp::SetQuiet,
                    persist,
                    self.settings_override
                        .clone()
                        .unwrap_or_else(sample_settings),
                )),
            }
        }

        fn set_pure_read(
            &mut self,
            drive_letter: char,
            mode: PureReadMode,
        ) -> Result<WriteData, HelperErrorInfo> {
            self.calls
                .lock()
                .expect("calls")
                .push(BackendCall::SetPureRead(drive_letter, mode));
            if let Some(error) = &self.set_pure_read_failure {
                return Err(error.clone());
            }
            if self.pure_read_readback_mismatch {
                return Err(HelperErrorInfo::new(
                    HelperErrorCode::ReadbackMismatch,
                    "PureRead 写入后 F4 读回不匹配（固件静默忽略；如 BDR-UD04）",
                ));
            }
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_write_with(
                    HelperOp::SetPureRead,
                    true,
                    self.settings_override
                        .clone()
                        .unwrap_or_else(sample_settings),
                )),
            }
        }
    }

    /// 内存回环传输：本地真实 [`HelperServer`] + Mock 后端（零管道/零设备）。
    struct LoopbackTransport {
        server: HelperServer<MockBackend>,
        helper_pid: u32,
        shutdowns: Arc<Mutex<Vec<u32>>>,
    }

    impl HelperTransport for LoopbackTransport {
        fn request(
            &mut self,
            request: &[u8],
            _timeout: Duration,
        ) -> Result<Vec<u8>, HelperTransportError> {
            Ok(self.server.handle_wire(request))
        }

        fn shutdown(&mut self) -> Result<(), HelperTransportError> {
            self.shutdowns
                .lock()
                .expect("shutdowns")
                .push(self.helper_pid);
            Ok(())
        }
    }

    /// 恒返回断线的传输（模拟 helper 崩溃）；shutdown 也返回断线（记录尝试）。
    struct DisconnectingTransport {
        helper_pid: u32,
        shutdowns: Arc<Mutex<Vec<u32>>>,
    }

    impl HelperTransport for DisconnectingTransport {
        fn request(
            &mut self,
            _request: &[u8],
            _timeout: Duration,
        ) -> Result<Vec<u8>, HelperTransportError> {
            Err(HelperTransportError::Disconnected)
        }

        fn shutdown(&mut self) -> Result<(), HelperTransportError> {
            self.shutdowns
                .lock()
                .expect("shutdowns")
                .push(self.helper_pid);
            Err(HelperTransportError::Disconnected)
        }
    }

    /// 返回 requestId 不匹配响应的传输（模拟错包/串包）。
    struct WrongRequestIdTransport {
        helper_pid: u32,
        shutdowns: Arc<Mutex<Vec<u32>>>,
    }

    impl HelperTransport for WrongRequestIdTransport {
        fn request(
            &mut self,
            _request: &[u8],
            _timeout: Duration,
        ) -> Result<Vec<u8>, HelperTransportError> {
            let response = HelperResponse::error(
                "other-request",
                HelperErrorInfo::new(HelperErrorCode::Internal, "错包"),
            );
            response
                .encode()
                .map_err(|error| HelperTransportError::Protocol {
                    message: error.to_string(),
                })
        }

        fn shutdown(&mut self) -> Result<(), HelperTransportError> {
            self.shutdowns
                .lock()
                .expect("shutdowns")
                .push(self.helper_pid);
            Ok(())
        }
    }

    /// 第一个请求正常（走真实 HelperServer），第二个请求超时（模拟 rip 第二步设备无响应）。
    struct TimeoutOnSecondTransport {
        server: HelperServer<MockBackend>,
        helper_pid: u32,
        calls: usize,
        shutdowns: Arc<Mutex<Vec<u32>>>,
    }

    impl HelperTransport for TimeoutOnSecondTransport {
        fn request(
            &mut self,
            request: &[u8],
            timeout: Duration,
        ) -> Result<Vec<u8>, HelperTransportError> {
            self.calls += 1;
            if self.calls == 2 {
                return Err(HelperTransportError::Timeout { timeout });
            }
            Ok(self.server.handle_wire(request))
        }

        fn shutdown(&mut self) -> Result<(), HelperTransportError> {
            self.shutdowns
                .lock()
                .expect("shutdowns")
                .push(self.helper_pid);
            Ok(())
        }
    }

    /// 连接计划：决定下一次 `connect` 的行为。
    #[derive(Clone)]
    enum ConnectPlan {
        Server {
            allow_nv_write: bool,
            backend: MockBackend,
        },
        Fail(HelperAppError),
        DisconnectOnRequest,
        BadRequestId,
        TimeoutOnSecondRequest {
            allow_nv_write: bool,
            backend: MockBackend,
        },
    }

    /// Mock 启动器：记录启动参数/终止，不创建任何进程。
    #[derive(Clone)]
    struct MockLauncher {
        launches: Arc<Mutex<Vec<(bool, String)>>>,
        terminated: Arc<Mutex<Vec<u32>>>,
        next_pid: Arc<Mutex<u32>>,
        fail_with: Arc<Mutex<Option<HelperLaunchError>>>,
        pause_launch: Option<Arc<PausedCall>>,
        pause_terminate: Option<Arc<PausedCall>>,
    }

    impl Default for MockLauncher {
        fn default() -> Self {
            Self {
                launches: Arc::new(Mutex::new(Vec::new())),
                terminated: Arc::new(Mutex::new(Vec::new())),
                next_pid: Arc::new(Mutex::new(6000)),
                fail_with: Arc::new(Mutex::new(None)),
                pause_launch: None,
                pause_terminate: None,
            }
        }
    }

    impl MockLauncher {
        fn launches(&self) -> Vec<(bool, String)> {
            self.launches.lock().expect("launches").clone()
        }

        fn terminated(&self) -> Vec<u32> {
            self.terminated.lock().expect("terminated").clone()
        }
    }

    impl HelperLauncher for MockLauncher {
        fn launch(
            &self,
            allow_nv_write: bool,
            session_token: &str,
        ) -> Result<HelperProc, HelperAppError> {
            if let Some(error) = self.fail_with.lock().expect("fail").take() {
                return Err(map_launch_error(error));
            }
            self.launches
                .lock()
                .expect("launches")
                .push((allow_nv_write, session_token.to_string()));
            if let Some(pause) = &self.pause_launch {
                pause.wait();
            }
            let mut pid = self.next_pid.lock().expect("pid");
            *pid += 1;
            Ok(HelperProc::for_test(*pid))
        }

        fn terminate(&self, process: &HelperProc) {
            self.terminated
                .lock()
                .expect("terminated")
                .push(process.pid);
            if let Some(pause) = &self.pause_terminate {
                pause.wait();
            }
        }
    }

    /// Mock 连接器：按脚本返回内存回环/失败/断线/错包/超时。
    #[derive(Clone, Default)]
    struct MockConnector {
        plans: Arc<Mutex<VecDeque<ConnectPlan>>>,
        connects: Arc<Mutex<Vec<(String, String, Option<u32>)>>>,
        shutdowns: Arc<Mutex<Vec<u32>>>,
        pause_connect: Option<Arc<PausedCall>>,
    }

    impl MockConnector {
        fn with_plans(plans: Vec<ConnectPlan>) -> Self {
            Self {
                plans: Arc::new(Mutex::new(plans.into())),
                connects: Arc::new(Mutex::new(Vec::new())),
                shutdowns: Arc::new(Mutex::new(Vec::new())),
                pause_connect: None,
            }
        }

        fn default_server(allow_nv_write: bool) -> Self {
            Self::with_plans(vec![ConnectPlan::Server {
                allow_nv_write,
                backend: MockBackend::default(),
            }])
        }

        fn connects(&self) -> Vec<(String, String, Option<u32>)> {
            self.connects.lock().expect("connects").clone()
        }

        /// 已收到 shutdown 控制帧的 helper pid 序列（验证优雅退出协议）。
        fn shutdowns(&self) -> Vec<u32> {
            self.shutdowns.lock().expect("shutdowns").clone()
        }
    }

    impl HelperConnector for MockConnector {
        fn connect(
            &self,
            pipe_name: &str,
            session_token: &str,
            expected_helper_pid: Option<u32>,
            _timeout: Duration,
        ) -> Result<ConnectedHelper, HelperAppError> {
            self.connects.lock().expect("connects").push((
                pipe_name.to_string(),
                session_token.to_string(),
                expected_helper_pid,
            ));
            if let Some(pause) = &self.pause_connect {
                pause.wait();
            }
            let plan =
                self.plans
                    .lock()
                    .expect("plans")
                    .pop_front()
                    .unwrap_or(ConnectPlan::Server {
                        allow_nv_write: false,
                        backend: MockBackend::default(),
                    });
            let helper_pid = expected_helper_pid.unwrap_or(7000);
            match plan {
                ConnectPlan::Server {
                    allow_nv_write,
                    backend,
                } => Ok(ConnectedHelper {
                    transport: Box::new(LoopbackTransport {
                        server: HelperServer::new(backend, HelperConfig::new(allow_nv_write)),
                        helper_pid,
                        shutdowns: Arc::clone(&self.shutdowns),
                    }),
                    allow_nv_write,
                    helper_pid,
                }),
                ConnectPlan::Fail(error) => Err(error),
                ConnectPlan::DisconnectOnRequest => Ok(ConnectedHelper {
                    transport: Box::new(DisconnectingTransport {
                        helper_pid,
                        shutdowns: Arc::clone(&self.shutdowns),
                    }),
                    allow_nv_write: false,
                    helper_pid,
                }),
                ConnectPlan::BadRequestId => Ok(ConnectedHelper {
                    transport: Box::new(WrongRequestIdTransport {
                        helper_pid,
                        shutdowns: Arc::clone(&self.shutdowns),
                    }),
                    allow_nv_write: false,
                    helper_pid,
                }),
                ConnectPlan::TimeoutOnSecondRequest {
                    allow_nv_write,
                    backend,
                } => Ok(ConnectedHelper {
                    transport: Box::new(TimeoutOnSecondTransport {
                        server: HelperServer::new(backend, HelperConfig::new(allow_nv_write)),
                        helper_pid,
                        calls: 0,
                        shutdowns: Arc::clone(&self.shutdowns),
                    }),
                    allow_nv_write,
                    helper_pid,
                }),
            }
        }
    }

    /// 构造测试管理器（固定伪管道名；Linux 上强制走 helper 协议而非进程内 SG_IO）。
    fn manager(
        launcher: MockLauncher,
        connector: MockConnector,
    ) -> HelperManager<MockLauncher, MockConnector> {
        HelperManager::with_deps(
            launcher,
            connector,
            r"\\.\pipe\blushift-drive-helper-test".to_string(),
        )
    }

    // ── 场景计划（纯逻辑）───────────────────────────────────────────────

    #[test]
    fn scenario_wire_tokens_are_strict() {
        assert_eq!(
            DriveScenario::ALL,
            [DriveScenario::Playback, DriveScenario::Rip]
        );
        assert_eq!(DriveScenario::Playback.as_str(), "playback");
        assert_eq!(DriveScenario::Rip.as_str(), "rip");
        assert_eq!(
            DriveScenario::parse("playback"),
            Some(DriveScenario::Playback)
        );
        assert_eq!(DriveScenario::parse("rip"), Some(DriveScenario::Rip));
        for invalid in [
            "",
            "PLAYBACK",
            "Rip",
            " playback",
            "rip ",
            "performance",
            "quiet",
        ] {
            assert_eq!(DriveScenario::parse(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn default_settings_plan_matches_previous_hardcoded_policy() {
        // R115：默认设置必须逐字段等于 R45–R114 的硬编码策略（回归保护）。
        let settings = DriveModeSettings::default();
        assert!(settings.is_default());

        let playback = plan_for_scenario(DriveScenario::Playback, &settings);
        assert_eq!(playback.quiet_profile, SpeedProfile::Quiet);
        assert!(!playback.quiet_persist, "播放场景不得写 NV 持久化");
        assert_eq!(playback.pure_read, None, "播放场景不改 PureRead");
        assert!(!playback.requires_nv_write);
        assert!(!playback.requires_confirm);

        let rip = plan_for_scenario(DriveScenario::Rip, &settings);
        assert_eq!(rip.quiet_profile, SpeedProfile::Performance);
        assert!(!rip.quiet_persist, "抓取档也是 transient");
        assert_eq!(rip.pure_read, Some(PureReadMode::Perfect));
        assert!(rip.requires_nv_write);
        assert!(rip.requires_confirm);
    }

    /// 组合设置夹具（其余字段保持默认）。
    fn settings_with(
        playback: PlaybackSpeed,
        rip: RipSpeed,
        pure_read: RipPureRead,
    ) -> DriveModeSettings {
        DriveModeSettings {
            playback_speed: playback,
            rip_speed: rip,
            rip_pure_read: pure_read,
            ..DriveModeSettings::default()
        }
    }

    #[test]
    fn playback_plan_uses_configured_speed_and_never_touches_pure_read() {
        for speed in PlaybackSpeed::ALL {
            for pure_read in RipPureRead::ALL {
                let settings = settings_with(speed, RipSpeed::default(), pure_read);
                let plan = plan_for_scenario(DriveScenario::Playback, &settings);
                assert_eq!(plan.quiet_profile, speed.speed_profile(), "{speed:?}");
                assert_eq!(plan.speed_token(), speed.as_str());
                assert!(!plan.quiet_persist);
                assert_eq!(plan.pure_read, None, "播放场景永不修改 PureRead");
                assert!(!plan.requires_nv_write);
                assert!(!plan.requires_confirm);
            }
        }
    }

    #[test]
    fn rip_plan_derives_nv_and_confirm_from_pure_read_setting() {
        for speed in RipSpeed::ALL {
            for pure_read in RipPureRead::ALL {
                let settings = settings_with(PlaybackSpeed::default(), speed, pure_read);
                let plan = plan_for_scenario(DriveScenario::Rip, &settings);
                assert_eq!(plan.quiet_profile, speed.speed_profile(), "{speed:?}");
                assert_eq!(plan.speed_token(), speed.as_str());
                assert!(!plan.quiet_persist);
                assert_eq!(plan.pure_read, pure_read.pure_read_mode());
                // NV / confirm 完全由 PureRead 是否启用决定。
                assert_eq!(plan.requires_nv_write, pure_read.requires_nv_write());
                assert_eq!(plan.requires_confirm, pure_read.requires_nv_write());
                assert_eq!(
                    plan.pure_read_token(),
                    match pure_read {
                        RipPureRead::Off => None,
                        RipPureRead::Master => Some("master"),
                        RipPureRead::Perfect => Some("perfect"),
                    }
                );
            }
        }
    }

    #[test]
    fn plan_token_helpers_match_wire_contract() {
        let playback = plan_for_scenario(DriveScenario::Playback, &DriveModeSettings::default());
        assert_eq!(playback.speed_token(), "quiet");
        assert_eq!(playback.pure_read_token(), None);
        assert_eq!(playback.pure_read_label(), None);

        let rip = plan_for_scenario(DriveScenario::Rip, &DriveModeSettings::default());
        assert_eq!(rip.speed_token(), "performance");
        assert_eq!(rip.pure_read_token(), Some("perfect"));
        assert_eq!(rip.pure_read_label(), Some("Perfect"));
    }

    // ── 状态 ────────────────────────────────────────────────────────────

    #[test]
    fn status_without_start_never_launches_helper() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::default();
        let mut manager = manager(launcher.clone(), connector.clone());
        let status = manager.status(false).expect("只读状态查询");
        assert!(!status.running);
        assert_eq!(status.helper_pid, None);
        assert!(!status.allow_nv_write);
        assert!(status.pipe_name.contains("blushift-drive-helper"));
        assert!(status.message.contains("未运行"));
        assert!(
            launcher.launches().is_empty(),
            "status(start=false) 不得启动 helper"
        );
        assert!(connector.connects().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_production_manager_reports_direct_sg_io_mode() {
        // 生产 Linux 构造（`new`）必须报告进程内 SG_IO 可用：不启动 helper/UAC。
        let launcher = MockLauncher::default();
        let connector = MockConnector::default();
        let mut manager = HelperManager::new(
            launcher.clone(),
            connector.clone(),
            "unix:blushift-drive-helper-test".to_string(),
        );
        let status = manager.status(false).expect("Linux 直通状态");
        assert!(status.running);
        assert_eq!(status.helper_pid, Some(std::process::id()));
        assert!(status.allow_nv_write);
        assert!(status.message.contains("SG_IO"), "{}", status.message);
        assert!(launcher.launches().is_empty(), "直通模式不得启动 helper");
        assert!(connector.connects().is_empty(), "直通模式不得连接命名管道");
    }

    #[test]
    fn status_start_launches_read_only_helper_and_reports_it() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::default_server(false);
        let mut manager = manager(launcher.clone(), connector.clone());
        let status = manager.status(true).expect("启动只读助手");
        assert!(status.running);
        assert_eq!(status.helper_pid, Some(6001));
        assert!(!status.allow_nv_write);
        let launches = launcher.launches();
        assert_eq!(launches.len(), 1);
        assert!(!launches[0].0, "只读操作不得带 --allow-nv-write");
        assert!(helper_pipe::is_valid_session_token(&launches[0].1));
        // 连接时使用的 token 与启动参数一致，且校验了 helper pid。
        let connects = connector.connects();
        assert_eq!(connects.len(), 1);
        assert_eq!(connects[0].1, launches[0].1);
        assert_eq!(connects[0].2, Some(6001));
        assert_eq!(connects[0].0, status.pipe_name);

        // 再次 status(true) 复用会话，不重复启动/UAC。
        let again = manager.status(true).expect("复用会话");
        assert_eq!(again.helper_pid, Some(6001));
        assert_eq!(launcher.launches().len(), 1);
    }

    #[test]
    fn shutdown_sends_graceful_control_frame_before_terminate() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::default_server(false);
        let mut manager = manager(launcher.clone(), connector.clone());
        manager.status(true).expect("启动");
        manager.shutdown();
        // 跨 UAC 边界 TerminateProcess 不可用：必须先发 shutdown 控制帧让 helper 自退出。
        assert_eq!(
            connector.shutdowns(),
            vec![6001],
            "shutdown 必须先在已认证连接上请求优雅退出"
        );
        assert_eq!(launcher.terminated(), vec![6001]);
        let status = manager.status(false).expect("状态");
        assert!(!status.running);
        manager.shutdown(); // 幂等：不重复 shutdown/terminate
        assert_eq!(connector.shutdowns(), vec![6001]);
        assert_eq!(launcher.terminated(), vec![6001]);
    }

    #[test]
    fn shutdown_during_launch_or_hello_reaps_helper_without_device_requests() {
        for pause_launch in [true, false] {
            let (pause, entered, resume) = PausedCall::new();
            let mut launcher = MockLauncher::default();
            let backend = MockBackend::default();
            let mut connector = MockConnector::with_plans(vec![ConnectPlan::Server {
                allow_nv_write: false,
                backend: backend.clone(),
            }]);
            if pause_launch {
                launcher.pause_launch = Some(pause);
            } else {
                connector.pause_connect = Some(pause);
            }
            let mut manager = manager(launcher.clone(), connector.clone());
            let shutdown = manager.shutdown_signal();
            let worker = std::thread::spawn(move || {
                let error = manager.probe('F').expect_err("退出后取消探测");
                assert!(manager.session.is_none(), "迟到的会话不能被复用");
                assert!(manager.status(true).is_err(), "退出后不再启动");
                manager.shutdown();
                error
            });
            entered.recv_timeout(Duration::from_secs(5)).expect("暂停");
            shutdown.request();
            resume.send(()).expect("恢复启动或握手");

            assert_eq!(
                worker.join().expect("命令结束").code,
                codes::HELPER_UNAVAILABLE
            );
            let launches = launcher.launches();
            let connects = connector.connects();
            assert_eq!(launches.len(), 1);
            assert!(!launches[0].0);
            assert_eq!(connects.len(), 1);
            assert_eq!(connects[0].1, launches[0].1);
            assert_eq!(connects[0].2, Some(6001));
            assert_eq!(connector.shutdowns(), vec![6001]);
            assert_eq!(launcher.terminated(), vec![6001]);
            assert!(backend.calls.lock().expect("calls").is_empty());
        }
    }

    #[test]
    fn shutdown_during_read_only_retirement_prevents_nv_relaunch() {
        let (pause, entered, resume) = PausedCall::new();
        let launcher = MockLauncher {
            pause_terminate: Some(pause),
            ..MockLauncher::default()
        };
        let connector = MockConnector::default_server(false);
        let mut manager = manager(launcher.clone(), connector.clone());
        manager.status(true).expect("先建立只读会话");
        let shutdown = manager.shutdown_signal();
        let worker = std::thread::spawn(move || {
            manager
                .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
                .expect_err("退出后取消 NV 启动")
        });
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("旧会话正在停止");
        shutdown.request();
        resume.send(()).expect("允许旧会话停止");

        assert_eq!(
            worker.join().expect("命令结束").code,
            codes::HELPER_UNAVAILABLE
        );
        assert_eq!(launcher.launches().len(), 1);
        assert_eq!(connector.shutdowns(), vec![6001]);
        assert_eq!(launcher.terminated(), vec![6001]);
    }

    #[test]
    fn app_exit_wait_is_bounded_when_helper_cleanup_is_slow() {
        let (pause, entered, resume) = PausedCall::new();
        let launcher = MockLauncher {
            pause_terminate: Some(pause),
            ..MockLauncher::default()
        };
        let connector = MockConnector::default_server(false);
        let mut manager = manager(launcher.clone(), connector.clone());
        manager.status(true).expect("先建立会话");
        let (done, completion) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            manager.shutdown_on_app_exit();
            done.send(()).expect("通知应用退出可继续");
        });
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("清理调用正在等待");
        let exited = completion.recv_timeout(HELPER_APP_EXIT_WAIT + Duration::from_secs(2));
        resume.send(()).expect("允许清理完成");
        worker.join().expect("应用退出调用结束");

        assert!(exited.is_ok(), "应用退出必须在清理完成前返回");
        assert_eq!(connector.shutdowns(), vec![6001]);
        assert_eq!(launcher.terminated(), vec![6001]);
    }

    // ── 探测 ────────────────────────────────────────────────────────────

    #[test]
    fn probe_auto_launches_read_only_helper_and_returns_settings() {
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager.probe('f').expect("只读探测");
        assert_eq!(outcome.drive, 'F');
        assert_eq!(outcome.settings.drive, "F");
        assert_eq!(outcome.settings.settings.pure_read.mode_name, "Perfect");
        assert!(!outcome.allow_nv_write);
        assert_eq!(outcome.helper_pid, 6001);
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![BackendCall::ReadSettings('F')],
            "probe 只能发只读 read_settings"
        );
        assert!(!launcher.launches()[0].0);
    }

    #[test]
    fn query_standard_auto_launches_read_only_helper_and_returns_standard_info() {
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager.query_standard('f').expect("标准只读查询");
        assert_eq!(outcome.info.drive, "F");
        assert_eq!(outcome.info.serial.as_deref(), Some("FAKE00000001"));
        assert_eq!(outcome.info.layer_count, Some(3));
        assert_eq!(outcome.info.capacity_bytes, Some(100_085_661_696));
        assert!(!outcome.allow_nv_write);
        assert_eq!(outcome.helper_pid, 6001);
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![BackendCall::QueryStandard('F')],
            "query_standard 只能发只读标准查询"
        );
        assert!(!launcher.launches()[0].0, "只读查询不得请求 NV 许可");
    }

    #[test]
    fn self_test_auto_launches_read_only_helper_and_returns_dto() {
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager.self_test('f').expect("只读自检");
        assert_eq!(outcome.info.drive, "F");
        assert_eq!(outcome.info.status, "GOOD");
        assert_eq!(outcome.info.supported, Some(true));
        assert_eq!(outcome.info.raw.send_diagnostic_cdb, "1D 04 00 00 00 00");
        assert!(!outcome.allow_nv_write);
        assert_eq!(outcome.helper_pid, 6001);
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![BackendCall::SelfTest('F')],
            "self_test 只能发只读自检 op"
        );
        assert!(!launcher.launches()[0].0, "自检不得请求 NV 许可");
    }

    #[test]
    fn self_test_maps_timeout_to_uppercase_timeout_code() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: MockBackend {
                failure: Some(HelperErrorInfo::new(
                    HelperErrorCode::Timeout,
                    "SEND DIAGNOSTIC 超时；超时不是“不支持”",
                )),
                ..MockBackend::default()
            },
        }]);
        let mut manager = manager(launcher, connector);
        let error = manager.self_test('F').expect_err("超时");
        assert_eq!(error.code, "TIMEOUT");
        assert!(error.message.contains("不是“不支持”"), "{error}");
    }

    #[test]
    fn probe_maps_helper_business_error_to_uppercase_code() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: MockBackend {
                failure: Some(HelperErrorInfo::new(
                    HelperErrorCode::NotPioneerDrive,
                    "目标光驱不是 Pioneer",
                )),
                ..MockBackend::default()
            },
        }]);
        let mut manager = manager(launcher, connector);
        let error = manager.probe('F').expect_err("非 Pioneer");
        assert_eq!(error.code, "NOT_PIONEER_DRIVE");
        assert!(
            error.to_string().starts_with("[NOT_PIONEER_DRIVE] "),
            "{error}"
        );
    }

    #[test]
    fn transport_disconnect_clears_session_and_maps_error() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![
            ConnectPlan::DisconnectOnRequest,
            ConnectPlan::Server {
                allow_nv_write: false,
                backend: MockBackend::default(),
            },
        ]);
        let mut manager = manager(launcher.clone(), connector.clone());
        let error = manager.probe('F').expect_err("断线");
        assert_eq!(error.code, codes::HELPER_DISCONNECTED);
        // 断线会话必须废止：尝试优雅 shutdown（失败可忽略）+ 有界等待/强杀兜底。
        assert_eq!(connector.shutdowns(), vec![6001], "断线也应尝试 shutdown");
        assert_eq!(
            launcher.terminated(),
            vec![6001],
            "断线后必须回收 helper 进程"
        );
        // 会话已丢弃：只读状态查询显示未运行，且不自动重启（status=false）。
        let status = manager.status(false).expect("状态");
        assert!(!status.running);
        assert_eq!(launcher.launches().len(), 1);
        assert!(!status.running);
    }

    #[test]
    fn request_id_mismatch_takes_down_session_instead_of_reusing() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![
            ConnectPlan::BadRequestId,
            ConnectPlan::Server {
                allow_nv_write: false,
                backend: MockBackend::default(),
            },
        ]);
        let mut manager = manager(launcher.clone(), connector.clone());
        let error = manager.probe('F').expect_err("错包");
        assert_eq!(error.code, codes::HELPER_PROTOCOL);
        assert!(error.message.contains("requestId"), "{error}");
        // 旧实现漏掉 RequestIdMismatch：会话残留会让后续请求持续错位。
        assert_eq!(
            launcher.terminated(),
            vec![6001],
            "错包后必须废止会话并回收 helper"
        );
        assert!(!manager.status(false).expect("状态").running);
    }

    // ── 应用场景 ────────────────────────────────────────────────────────

    #[test]
    fn playback_scenario_is_transient_quiet_without_confirmation() {
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager
            .apply(
                'E',
                DriveScenario::Playback,
                &DriveModeSettings::default(),
                false,
            )
            .expect("播放场景无需 confirm");
        assert_eq!(outcome.plan.scenario, DriveScenario::Playback);
        assert_eq!(outcome.quiet.op, HelperOp::SetQuiet);
        assert!(!outcome.quiet.nv, "播放场景 Quiet 是 transient，不得写 NV");
        assert!(outcome.quiet.readback_verified);
        assert_eq!(outcome.pure_read, None);
        assert!(outcome.ok());
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![BackendCall::SetQuiet('E', SpeedProfile::Quiet, false)]
        );
        let launches = launcher.launches();
        assert_eq!(launches.len(), 1);
        assert!(!launches[0].0, "播放场景只读助手即可");
    }

    #[test]
    fn rip_scenario_without_confirm_fails_before_launch() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::default();
        let mut manager = manager(launcher.clone(), connector.clone());
        let error = manager
            .apply(
                'F',
                DriveScenario::Rip,
                &DriveModeSettings::default(),
                false,
            )
            .expect_err("缺确认必须拒绝");
        assert_eq!(error.code, codes::CONFIRM_REQUIRED);
        assert!(
            launcher.launches().is_empty(),
            "缺确认时不得启动 helper（避免无谓 UAC）"
        );
        assert!(connector.connects().is_empty());
    }

    #[test]
    fn rip_scenario_with_confirm_launches_nv_helper_and_writes_pure_read() {
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: true,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect("抓取场景");
        assert!(outcome.ok());
        assert_eq!(outcome.plan.quiet_profile, SpeedProfile::Performance);
        assert!(!outcome.quiet.nv);
        let pure_read = outcome
            .pure_read
            .as_ref()
            .expect("抓取场景必须尝试 PureRead")
            .as_ref()
            .expect("PureRead 写入成功");
        assert!(pure_read.nv);
        assert!(pure_read.readback_verified);
        let launches = launcher.launches();
        assert_eq!(launches.len(), 1);
        assert!(launches[0].0, "抓取场景必须以 --allow-nv-write 启动 helper");
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![
                // R129：写前先只读 read_settings 计算能力（与 helper 门禁同源）。
                BackendCall::ReadSettings('F'),
                BackendCall::SetQuiet('F', SpeedProfile::Performance, false),
                BackendCall::SetPureRead('F', PureReadMode::Perfect),
            ]
        );
    }

    // ── 应用场景使用持久化设置（R115）───────────────────────────────────

    #[test]
    fn playback_scenario_uses_configured_performance_speed() {
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let settings = settings_with(
            PlaybackSpeed::Performance,
            RipSpeed::Quiet,
            RipPureRead::Off,
        );
        let outcome = manager
            .apply('E', DriveScenario::Playback, &settings, false)
            .expect("播放场景无需 confirm");
        assert_eq!(outcome.plan.quiet_profile, SpeedProfile::Performance);
        assert_eq!(outcome.pure_read, None, "播放场景永不改 PureRead");
        assert!(outcome.ok());
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![BackendCall::SetQuiet('E', SpeedProfile::Performance, false)]
        );
        let launches = launcher.launches();
        assert_eq!(launches.len(), 1);
        assert!(!launches[0].0, "播放场景只读 helper 即可");
    }

    #[test]
    fn rip_with_pure_read_off_needs_no_confirm_and_writes_no_nv() {
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let settings = settings_with(PlaybackSpeed::Quiet, RipSpeed::Quiet, RipPureRead::Off);
        let outcome = manager
            .apply('F', DriveScenario::Rip, &settings, false)
            .expect("PureRead Off 不写 NV：无需 confirm");
        assert!(outcome.ok());
        assert!(!outcome.plan.requires_nv_write);
        assert!(!outcome.plan.requires_confirm);
        assert_eq!(outcome.pure_read, None);
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![BackendCall::SetQuiet('F', SpeedProfile::Quiet, false)]
        );
        let launches = launcher.launches();
        assert_eq!(launches.len(), 1);
        assert!(!launches[0].0, "PureRead Off 只需只读 helper");
    }

    #[test]
    fn rip_with_master_pure_read_requires_confirm_and_writes_master() {
        // 缺确认：不启动 helper、不碰设备；错误文案写明配置的 Master 模式，
        // 不能让用户误以为只有 Perfect 才需要确认。
        let launcher = MockLauncher::default();
        let connector = MockConnector::default();
        let mut denied_manager = manager(launcher.clone(), connector.clone());
        let settings = settings_with(
            PlaybackSpeed::Quiet,
            RipSpeed::Performance,
            RipPureRead::Master,
        );
        let error = denied_manager
            .apply('F', DriveScenario::Rip, &settings, false)
            .expect_err("Master 会写 NV，缺确认必须拒绝");
        assert_eq!(error.code, codes::CONFIRM_REQUIRED);
        assert!(error.message.contains("Master"), "{error}");
        assert!(launcher.launches().is_empty());
        assert!(connector.connects().is_empty());

        // 确认后：NV helper + SetPureRead(Master)，档位用抓取设置。
        let launcher = MockLauncher::default();
        let backend = MockBackend::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: true,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager
            .apply('F', DriveScenario::Rip, &settings, true)
            .expect("Master 写入");
        assert!(outcome.ok());
        assert_eq!(outcome.plan.pure_read_token(), Some("master"));
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![
                BackendCall::ReadSettings('F'),
                BackendCall::SetQuiet('F', SpeedProfile::Performance, false),
                BackendCall::SetPureRead('F', PureReadMode::Master),
            ]
        );
        assert!(launcher.launches()[0].0, "启用 PureRead 必须以 NV 模式启动");
    }

    #[test]
    fn rip_restarts_read_only_helper_with_nv_permissions() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![
            ConnectPlan::Server {
                allow_nv_write: false,
                backend: MockBackend::default(),
            },
            ConnectPlan::Server {
                allow_nv_write: true,
                backend: MockBackend::default(),
            },
        ]);
        let mut manager = manager(launcher.clone(), connector.clone());
        manager.status(true).expect("先启动只读助手");
        assert_eq!(launcher.launches().len(), 1);
        let outcome = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect("需要 NV：受控重启");
        assert!(outcome.ok());
        let launches = launcher.launches();
        assert_eq!(launches.len(), 2, "应重启一次");
        assert!(launches[1].0, "重启后必须带 NV flag");
        assert_eq!(
            connector.shutdowns(),
            vec![6001],
            "受控重启前必须先在旧会话上发 shutdown 控制帧（TerminateProcess 跨 UAC 不可用）"
        );
        assert_eq!(launcher.terminated(), vec![6001], "旧只读实例必须先终止");
        assert_eq!(connector.connects().len(), 2);
    }

    #[test]
    fn pure_read_readback_mismatch_is_soft_failure() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: true,
            backend: MockBackend {
                pure_read_readback_mismatch: true,
                ..MockBackend::default()
            },
        }]);
        let mut manager = manager(launcher, connector);
        let outcome = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect("软失败");
        assert!(!outcome.ok());
        let pure_read = outcome.pure_read.expect("有 PureRead 步骤");
        let error = pure_read.expect_err("firmware 静默忽略 → readback_mismatch");
        assert_eq!(error.code, "READBACK_MISMATCH");
        assert!(error.is_soft_pure_read_failure());
        // 只有 READBACK_MISMATCH 是软失败；其它码按硬错误处理。
        for other in [
            "HELPER_TIMEOUT",
            "DEVICE_BUSY",
            "HELPER_DISCONNECTED",
            "ACCESS_DENIED",
        ] {
            assert!(
                !HelperAppError::new(other, "x").is_soft_pure_read_failure(),
                "{other}"
            );
        }
        // 性能档仍已生效（quiet 步骤成功）。
        assert!(!outcome.quiet.nv);
    }

    #[test]
    fn rip_with_unsupported_pure_read_sends_no_set_pure_read() {
        // UD04 真机形态（F4 mode=0xFFFF/enabled_raw=0xFF）：app_helper 预检必须
        // **不发送 set_pure_read**（零 NV 写命令），但仍应用 transient 档位并返回能力。
        let launcher = MockLauncher::default();
        let backend = MockBackend {
            settings_override: Some(unsupported_settings()),
            ..MockBackend::default()
        };
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: true,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect("能力门禁属软失败，不 reject");
        assert!(!outcome.ok(), "PureRead 未生效时整体 ok=false");
        assert!(!outcome.pure_read_capability.supported);
        assert!(!outcome.pure_read_capability.initialized);
        assert_eq!(outcome.pure_read_capability.enabled_raw, 0xFF);
        assert_eq!(
            outcome.pure_read_capability.reason_code,
            codes::PURE_READ_UNSUPPORTED
        );
        let error = outcome
            .pure_read
            .as_ref()
            .expect("抓取场景有 PureRead 步骤")
            .as_ref()
            .expect_err("不支持必须报错（不得伪造成功）");
        assert_eq!(error.code, codes::PURE_READ_UNSUPPORTED);
        assert!(error.is_pure_read_unsupported());
        assert!(error.message.contains("未发送任何 NV 写命令"), "{error}");
        assert!(
            error
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("capability"),
            "{:?}",
            error.detail
        );
        // 关键：没有 SetPureRead（零写命令），但 transient Quiet 已应用。
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![
                BackendCall::ReadSettings('F'),
                BackendCall::SetQuiet('F', SpeedProfile::Performance, false),
            ]
        );
    }

    #[test]
    fn playback_on_unsupported_drive_keeps_transient_and_reports_capability() {
        // 不支持 PureRead 的盘仍可用播放 transient 档（不写 NV、不碰 PureRead）。
        let launcher = MockLauncher::default();
        let backend = MockBackend {
            settings_override: Some(unsupported_settings()),
            ..MockBackend::default()
        };
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: backend.clone(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let outcome = manager
            .apply(
                'E',
                DriveScenario::Playback,
                &DriveModeSettings::default(),
                false,
            )
            .expect("播放场景不受 PureRead 能力影响");
        assert!(outcome.ok());
        assert_eq!(outcome.pure_read, None);
        assert!(!outcome.pure_read_capability.supported);
        assert_eq!(
            backend.calls.lock().expect("calls").clone(),
            vec![BackendCall::SetQuiet('E', SpeedProfile::Quiet, false)]
        );
        // 播放场景不需要额外 read_settings（能力从 Quiet 步骤的 before F4 派生）。
        assert!(!launcher.launches().is_empty(), "播放场景只需只读 helper");
        assert!(!launcher.launches()[0].0);
    }

    #[test]
    fn helper_pure_read_unsupported_is_capability_failure_not_hard_error() {
        // 竞态/防御：预检读到的 F4 可解析，但 helper 写前门禁返回 PURE_READ_UNSUPPORTED。
        // 必须按能力软失败返回（保留档位结果），不能 reject 成传输故障。
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: true,
            backend: MockBackend {
                set_pure_read_failure: Some(HelperErrorInfo::new(
                    HelperErrorCode::PureReadUnsupported,
                    "光驱不支持 PureRead（F4 未初始化）",
                )),
                ..MockBackend::default()
            },
        }]);
        let mut manager = manager(launcher, connector);
        let outcome = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect("能力门禁失败不是硬错误");
        assert!(!outcome.ok());
        let error = outcome
            .pure_read
            .as_ref()
            .expect("有 PureRead 步骤")
            .as_ref()
            .expect_err("不支持");
        assert_eq!(error.code, "PURE_READ_UNSUPPORTED");
        assert!(!outcome.pure_read_capability.supported);
        assert_eq!(
            outcome.pure_read_capability.reason_code,
            "PURE_READ_UNSUPPORTED"
        );
    }

    #[test]
    fn pure_read_device_busy_is_hard_error_not_unsupported_hardware() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: true,
            backend: MockBackend {
                set_pure_read_failure: Some(HelperErrorInfo::new(
                    HelperErrorCode::DeviceBusy,
                    "光驱被 MakeMKV 占用",
                )),
                ..MockBackend::default()
            },
        }]);
        let mut manager = manager(launcher, connector);
        let error = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect_err("DEVICE_BUSY 必须按真实错误返回");
        assert_eq!(error.code, "DEVICE_BUSY");
        assert!(!error.is_soft_pure_read_failure());
    }

    #[test]
    fn pure_read_transport_timeout_is_hard_error() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::TimeoutOnSecondRequest {
            allow_nv_write: true,
            backend: MockBackend::default(),
        }]);
        let mut manager = manager(launcher.clone(), connector);
        let error = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect_err("第二步超时不是“机型不支持”软失败");
        assert_eq!(error.code, codes::HELPER_TIMEOUT);
        assert_eq!(
            launcher.terminated(),
            vec![6001],
            "传输超时后会话必须废止并回收 helper"
        );
    }

    #[test]
    fn quiet_failure_is_hard_error() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Server {
            allow_nv_write: false,
            backend: MockBackend {
                failure: Some(HelperErrorInfo::new(
                    HelperErrorCode::DeviceBusy,
                    "光驱被 MakeMKV 占用",
                )),
                ..MockBackend::default()
            },
        }]);
        let mut manager = manager(launcher, connector);
        let error = manager
            .apply(
                'F',
                DriveScenario::Playback,
                &DriveModeSettings::default(),
                false,
            )
            .expect_err("SetQuiet 失败");
        assert_eq!(error.code, "DEVICE_BUSY");
        assert!(error.message.contains("MakeMKV"), "{error}");
    }

    // ── 启动错误映射 ────────────────────────────────────────────────────

    #[test]
    fn uac_cancel_maps_to_stable_error_code() {
        let launcher = MockLauncher::default();
        *launcher.fail_with.lock().expect("fail") = Some(HelperLaunchError::UacCancelled);
        let connector = MockConnector::default();
        let mut manager = manager(launcher, connector);
        let error = manager.probe('F').expect_err("UAC 取消");
        assert_eq!(error.code, codes::UAC_CANCELLED);
        assert!(error.message.contains("UAC"), "{error}");
        assert!(error.message.contains("取消"), "{error}");
    }

    #[test]
    fn helper_exe_missing_maps_to_not_found_code() {
        let launcher = MockLauncher::default();
        *launcher.fail_with.lock().expect("fail") = Some(HelperLaunchError::ExeNotFound);
        let connector = MockConnector::default();
        let mut manager = manager(launcher, connector);
        let error = manager.status(true).expect_err("缺 exe");
        assert_eq!(error.code, codes::HELPER_EXE_NOT_FOUND);
        assert!(
            error.message.contains("blushift-drive-helper.exe"),
            "{error}"
        );
    }

    #[test]
    fn connector_failure_terminates_launched_helper() {
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![ConnectPlan::Fail(HelperAppError::new(
            codes::HELPER_AUTH_FAILED,
            "握手失败",
        ))]);
        let mut manager = manager(launcher.clone(), connector.clone());
        let error = manager.probe('F').expect_err("连接失败");
        assert_eq!(error.code, codes::HELPER_AUTH_FAILED);
        assert_eq!(
            launcher.terminated(),
            vec![6001],
            "启动成功后连接失败必须回收 helper，避免孤儿管理员进程"
        );
        // 明确握手拒绝是确定性结果：不得再无效重连一次（旧实现会叠加 cleanup 超时）。
        assert_eq!(connector.connects().len(), 1, "明确握手拒绝不应重复连接");
        assert!(
            connector.shutdowns().is_empty(),
            "无可用连接时不发 shutdown"
        );
        assert!(!manager.status(false).expect("状态").running);
    }

    #[test]
    fn cleanup_reconnects_once_for_transient_connect_failure() {
        // 非握手类失败（管道尚未就绪）：允许同 token 重连一次并请求优雅退出。
        let launcher = MockLauncher::default();
        let connector = MockConnector::with_plans(vec![
            ConnectPlan::Fail(HelperAppError::new(
                codes::HELPER_CONNECT_FAILED,
                "管道尚未就绪",
            )),
            ConnectPlan::Server {
                allow_nv_write: false,
                backend: MockBackend::default(),
            },
        ]);
        let mut manager = manager(launcher.clone(), connector.clone());
        let error = manager.probe('F').expect_err("首次连接失败");
        assert_eq!(error.code, codes::HELPER_CONNECT_FAILED);
        assert_eq!(
            connector.connects().len(),
            2,
            "瞬态连接失败应重连一次以请求 helper 优雅退出"
        );
        assert_eq!(
            connector.shutdowns(),
            vec![6001],
            "重连成功后必须发 shutdown"
        );
        assert_eq!(launcher.terminated(), vec![6001]);
    }

    #[test]
    fn nv_gate_mismatch_sends_shutdown_before_terminate() {
        // 需要 NV 但 helper 只读（进程级门禁不符）：必须先在已认证连接上 shutdown、
        // 关句柄，再 terminate——否则 helper 阻塞在读循环、跨 UAC terminate 无权，5s 白等。
        let launcher = MockLauncher::default();
        let connector = MockConnector::default_server(false);
        let mut manager = manager(launcher.clone(), connector.clone());
        let error = manager
            .apply('F', DriveScenario::Rip, &DriveModeSettings::default(), true)
            .expect_err("NV 门禁不符必须拒绝");
        assert_eq!(error.code, codes::HELPER_NV_DISABLED);
        assert_eq!(launcher.launches().len(), 1);
        assert!(launcher.launches()[0].0, "rip 场景应请求 NV helper");
        assert_eq!(
            connector.shutdowns(),
            vec![6001],
            "门禁不符分支必须先发 shutdown 再 terminate"
        );
        assert_eq!(launcher.terminated(), vec![6001]);
        assert!(!manager.status(false).expect("状态").running);
    }

    #[test]
    fn invalid_session_token_maps_to_launch_failed_code() {
        let launcher = MockLauncher::default();
        *launcher.fail_with.lock().expect("fail") = Some(HelperLaunchError::InvalidSessionToken {
            message: "必须为 32..=64 个十六进制字符（当前长度 3）".to_string(),
        });
        let mut manager = manager(launcher, MockConnector::default());
        let error = manager.status(true).expect_err("非法 token");
        assert_eq!(error.code, codes::HELPER_LAUNCH_FAILED);
        assert!(error.message.contains("token"), "{error}");
    }

    // ── 错误码映射 ──────────────────────────────────────────────────────

    #[test]
    fn helper_error_codes_map_to_uppercase_snake() {
        let cases = [
            (HelperErrorCode::InvalidJson, "INVALID_JSON"),
            (HelperErrorCode::RequestTooLarge, "REQUEST_TOO_LARGE"),
            (HelperErrorCode::InvalidRequest, "INVALID_REQUEST"),
            (HelperErrorCode::UnknownOp, "UNKNOWN_OP"),
            (HelperErrorCode::InvalidDrive, "INVALID_DRIVE"),
            (HelperErrorCode::InvalidParams, "INVALID_PARAMS"),
            (HelperErrorCode::NvWriteNotAllowed, "NV_WRITE_NOT_ALLOWED"),
            (HelperErrorCode::NvWriteDisabled, "NV_WRITE_DISABLED"),
            (HelperErrorCode::NotOpticalDrive, "NOT_OPTICAL_DRIVE"),
            (HelperErrorCode::NotPioneerDrive, "NOT_PIONEER_DRIVE"),
            (HelperErrorCode::AccessDenied, "ACCESS_DENIED"),
            (HelperErrorCode::DeviceNotReady, "DEVICE_NOT_READY"),
            (HelperErrorCode::DeviceBusy, "DEVICE_BUSY"),
            (
                HelperErrorCode::InvalidFunction,
                "UNSUPPORTED_SCSI_PASSTHROUGH",
            ),
            (HelperErrorCode::IoError, "IO_ERROR"),
            (HelperErrorCode::BadStatus, "BAD_STATUS"),
            (HelperErrorCode::ShortTransfer, "SHORT_TRANSFER"),
            (HelperErrorCode::ReadbackMismatch, "READBACK_MISMATCH"),
            (
                HelperErrorCode::PureReadUnsupported,
                "PURE_READ_UNSUPPORTED",
            ),
            (HelperErrorCode::Timeout, "TIMEOUT"),
            (HelperErrorCode::TransportError, "TRANSPORT_ERROR"),
            (HelperErrorCode::Internal, "INTERNAL"),
            (HelperErrorCode::ResponseTooLarge, "RESPONSE_TOO_LARGE"),
        ];
        for (code, expected) in cases {
            assert_eq!(helper_error_code_upper(code), expected, "{code:?}");
            // 每个大写码都应能由 Display 稳定复现。
            let error = helper_error_to_app(HelperErrorInfo::new(code, "测试"));
            assert!(
                error.to_string().starts_with(&format!("[{expected}] ")),
                "{error}"
            );
        }
    }

    #[test]
    fn client_error_mapping_is_stable() {
        let timeout = map_client_error(&HelperClientError::Transport(
            HelperTransportError::Timeout {
                timeout: Duration::from_secs(3),
            },
        ));
        assert_eq!(timeout.code, codes::HELPER_TIMEOUT);
        let disconnected = map_client_error(&HelperClientError::Transport(
            HelperTransportError::Disconnected,
        ));
        assert_eq!(disconnected.code, codes::HELPER_DISCONNECTED);
        let mismatch = map_client_error(&HelperClientError::RequestIdMismatch {
            expected: "a".to_string(),
            actual: "b".to_string(),
        });
        assert_eq!(mismatch.code, codes::HELPER_PROTOCOL);
        assert!(mismatch.message.contains("requestId"), "{mismatch}");
    }
}
