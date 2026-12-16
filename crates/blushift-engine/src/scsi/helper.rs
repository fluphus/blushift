//! SCSI 提权 helper 的**执行层**：设备后端抽象 / 请求分发 / 同盘串行化 / 传输与客户端抽象。
//!
//! 本模块**不创建可执行文件、不运行命名管道服务器、不在测试中打开真实设备**；
//! 它把 [`super::helper_protocol`] 校验过的命令接到既有 SCSI API
//! （[`super::probe::probe_drive`]、[`super::pioneer::read_settings_f4`]、
//! [`super::pioneer::set_quiet_profile`]、[`super::pioneer::nv_persist_quiet_profile`]、
//! [`super::pioneer::nv_write_pure_read_mode`]），并提供可离线单测的 Mock 边界。
//!
//! # 安全边界（进程 asInvoker + 提权 helper 模型）
//!
//! 1. **请求级门禁在协议层**：未知 op/参数、非法盘符、NV 写入缺 `allowNvWrite:true`
//!    在 [`super::helper_protocol::decode_request`] 阶段即被拒绝，不会进入本模块；
//! 2. **进程级门禁在本模块**：[`HelperConfig::allow_nv_write`] 只能由 helper 启动 flag
//!    `--allow-nv-write` 置真（默认关闭）；即使请求显式 `allowNvWrite:true`，
//!    flag 关闭时 `set_pure_read` / `set_quiet(persist=true)` 仍返回
//!    `nv_write_disabled` 且**不触碰设备**；
//! 3. **身份门禁在设备 API 内**：`probe_drive` 只读且先验证光驱；写入口
//!    （`nv_write_pure_read_mode` / `set_quiet_profile` / `nv_persist_quiet_profile`）
//!    在发任何厂商命令前再次 INQUIRY 验证光驱 + Pioneer；`read_settings` 在本模块
//!    本地做同样的身份门禁（F4 是 Pioneer 厂商页）；服务器不单独信任客户端“这是光驱”；
//! 4. **NV 确认令牌**：只有 [`RealScsiBackend`] 在 `ScsiBackend::set_pure_read` /
//!    `set_quiet(persist=true)` 内构造 [`NvWriteToken::user_confirmed`]；这两个方法只应
//!    由 [`HelperServer::handle_request`] 在双重门禁之后调用（trait 文档公开此约定，
//!    crate 内没有其它调用者）；
//! 5. **同盘串行化**：[`DriveLocks`] 为每个盘符持有一把互斥锁；同一盘符的第二个请求
//!    阻塞等待（不同盘符互不影响），避免 write→readback 序列被穿插；
//! 6. **超时/尺寸**：请求/响应大小和每 op 超时见协议层常量；客户端超时由
//!    [`HelperTransport`] 实现执行（本模块只把超时传给传输层）。注意：服务端阻塞中的
//!    `DeviceIoControl` 无法被本模块打断（SPTI 自身使用 `DEFAULT_TIMEOUT_SECONDS`），
//!    命名管道实现需要靠连接断开/进程级看门狗兜底，见研究文档。
//!
//! # 命名管道接线（R45 已实现）
//!
//! 设计：helper 侧 `PipeServer` 逐条读取 UTF-8 JSON 请求 → [`HelperServer::handle_wire`]
//! → 写回单条 JSON 响应；客户端 [`HelperClient`] 通过实现 [`HelperTransport`] 的
//! `NamedPipeTransport`（`CreateFileW` + 读写各一条消息，超时传 [`HelperOp::timeout`]）
//! 接入。R45 落地：管道/握手/分帧见 [`super::helper_pipe`]，helper 进程与 UAC 启动见
//! [`super::helper_process`]，主程序侧会话管理见 [`super::app_helper`]，
//! 可执行文件为 `src/bin/blushift-drive-helper.rs`。

use std::collections::HashSet;
use std::fmt;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use super::helper_protocol::{
    CapabilityView, DecodedRequest, HelperCommand, HelperData, HelperErrorCode, HelperErrorInfo,
    HelperOp, HelperRequest, HelperResponse, InquiryView, ProbeData, ProtocolError,
    PureReadCapabilityView, PureReadView, QuietProfileView, SettingsData, SettingsView, WriteData,
    decode_request, decode_response,
};
use super::pioneer::{
    self, CapabilityPage, PureReadSettings, ReadbackError, WriteError, WriteOutcome,
};
use super::probe::{self, DriveScsiInfo};
use super::spti::{SptiError, SptiTransport};
use super::{NvWriteToken, PureReadMode, SpeedProfile};

// ─────────────────────────────────────────────────────────────────────────────
// 设备后端抽象
// ─────────────────────────────────────────────────────────────────────────────

/// helper 的设备执行后端（真实设备 / 离线单测 Mock 的共同边界）。
///
/// # 实现约定（安全关键）
///
/// - 实现者**只能**执行已通过 [`super::helper_protocol::decode_request`] 校验的命令；
/// - [`ScsiBackend::set_pure_read`] 与 `set_quiet(persist=true)` 会写光驱 NV：实现者
///   必须使用 [`NvWriteToken::user_confirmed`] 调用既有 write API，且**不得**绕过
///   [`HelperServer`] 的双重门禁直接暴露给外部；
/// - 读操作也必须自行做设备身份校验（[`RealScsiBackend`] 对 F4 做光驱 + Pioneer 门禁），
///   不信任客户端声称的设备类型。
pub trait ScsiBackend {
    /// 只读探测（INQUIRY + VPD 0x80 + 仅 Pioneer 的 F1/F4）。
    fn probe(&mut self, drive_letter: char) -> Result<ProbeData, HelperErrorInfo>;

    /// R132：只读标准 SCSI/MMC 查询（INQUIRY + GET CONFIG + READ CAPACITY +
    /// READ DISC STRUCTURE + READ(10) UDF VDS；绝不写 NV）。
    fn query_standard(
        &mut self,
        drive_letter: char,
    ) -> Result<super::standard::StandardScsiInfo, HelperErrorInfo>;

    /// R135：只读 SCSI 自检（INQUIRY + SEND DIAGNOSTIC(6) default self-test +
    /// 必要时 REQUEST SENSE；不支持的机型返回 `supported=false` 的正常结果，绝不写 NV）。
    fn self_test(
        &mut self,
        drive_letter: char,
    ) -> Result<super::drive_self_test::DriveSelfTestInfo, HelperErrorInfo>;

    /// 只读：身份门禁（光驱 + Pioneer）+ 读 F4 设置页。
    fn read_settings(&mut self, drive_letter: char) -> Result<SettingsData, HelperErrorInfo>;

    /// Quiet/Performance：`persist=false` transient（不写 NV），`true` 为 NV 持久化。
    fn set_quiet(
        &mut self,
        drive_letter: char,
        profile: SpeedProfile,
        persist: bool,
    ) -> Result<WriteData, HelperErrorInfo>;

    /// PureRead **NV 写入**（readback-first + 写后 F4 读回强校验）。
    fn set_pure_read(
        &mut self,
        drive_letter: char,
        mode: PureReadMode,
    ) -> Result<WriteData, HelperErrorInfo>;
}

/// 真实 SCSI 后端：每次请求打开设备、执行、关闭（**不常驻持有设备句柄**）。
///
/// 只在 helper 进程（管理员）或 `#[ignore]` 门禁测试中才会真正打开设备；普通单测使用
/// Mock 后端，零设备访问。所有方法内部复用既有 `scsi` API，从而保留其身份门禁、
/// readback-first 与写后读回校验语义。
#[derive(Debug, Clone, Copy, Default)]
pub struct RealScsiBackend;

impl RealScsiBackend {
    /// 构造真实后端（无状态）。
    pub const fn new() -> Self {
        Self
    }
}

impl ScsiBackend for RealScsiBackend {
    fn probe(&mut self, drive_letter: char) -> Result<ProbeData, HelperErrorInfo> {
        let info = probe::probe_drive(drive_letter).map_err(spti_error_info)?;
        Ok(probe_data_from_info(&info))
    }

    fn query_standard(
        &mut self,
        drive_letter: char,
    ) -> Result<super::standard::StandardScsiInfo, HelperErrorInfo> {
        let mut device = probe::open_drive(drive_letter).map_err(spti_error_info)?;
        // 只读标准命令：查询内部自行做 INQUIRY 光驱身份门禁；没有任何写 CDB。
        super::standard::query_standard_info(&mut device, drive_letter)
            .map_err(spti_error_info)
    }

    fn self_test(
        &mut self,
        drive_letter: char,
    ) -> Result<super::drive_self_test::DriveSelfTestInfo, HelperErrorInfo> {
        let mut device = probe::open_drive(drive_letter).map_err(spti_error_info)?;
        // R135：只读诊断（INQUIRY + SEND DIAGNOSTIC + REQUEST SENSE），同步 SPTI 执行，
        // 有界 120s；不创建子进程/线程，不会残留进程。
        super::drive_self_test::run_self_test(
            &mut device,
            drive_letter,
            super::drive_self_test::SelfTestOptions::default(),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .map_err(spti_error_info)
    }

    fn read_settings(&mut self, drive_letter: char) -> Result<SettingsData, HelperErrorInfo> {
        let mut device = probe::open_drive(drive_letter).map_err(spti_error_info)?;
        // F4 是 Pioneer 厂商 READ BUFFER 页：读之前必须确认光驱 + Pioneer。
        // （probe_drive 内部已做同样门禁，但这里不重复跑一遍探测，只发一次 INQUIRY。）
        ensure_pioneer_optical(&mut device).map_err(spti_error_info)?;
        let settings = pioneer::read_settings_f4(&mut device).map_err(spti_error_info)?;
        Ok(SettingsData {
            drive: drive_letter.to_ascii_uppercase().to_string(),
            settings: settings_view(&settings),
        })
    }

    fn set_quiet(
        &mut self,
        drive_letter: char,
        profile: SpeedProfile,
        persist: bool,
    ) -> Result<WriteData, HelperErrorInfo> {
        let mut device = probe::open_drive(drive_letter).map_err(spti_error_info)?;
        // 既有写 API 内部已完成身份门禁 + readback-first + 写后读回强校验。
        let outcome: WriteOutcome = if persist {
            pioneer::nv_persist_quiet_profile(&mut device, profile, NvWriteToken::user_confirmed())
        } else {
            pioneer::set_quiet_profile(&mut device, profile)
        }
        .map_err(write_error_info)?;
        Ok(write_data(
            HelperOp::SetQuiet,
            drive_letter,
            persist,
            &outcome,
        ))
    }

    fn set_pure_read(
        &mut self,
        drive_letter: char,
        mode: PureReadMode,
    ) -> Result<WriteData, HelperErrorInfo> {
        let mut device = probe::open_drive(drive_letter).map_err(spti_error_info)?;
        let outcome =
            pioneer::nv_write_pure_read_mode(&mut device, mode, NvWriteToken::user_confirmed())
                .map_err(write_error_info)?;
        Ok(write_data(
            HelperOp::SetPureRead,
            drive_letter,
            true,
            &outcome,
        ))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 设备结果 → 协议 DTO 的纯映射
// ─────────────────────────────────────────────────────────────────────────────

fn probe_data_from_info(info: &DriveScsiInfo) -> ProbeData {
    ProbeData {
        drive: info.drive_letter.to_string(),
        device_path: info.device_path.clone(),
        is_pioneer: info.is_pioneer(),
        serial: info.serial().map(str::to_string),
        inquiry: InquiryView {
            peripheral: info.inquiry.peripheral,
            vendor: info.inquiry.vendor.clone(),
            model: info.inquiry.model.clone(),
            revision: info.inquiry.revision.clone(),
            display_name: info.inquiry.display_name(),
            vendor_specific: info.inquiry.vendor_specific.clone(),
            is_optical: info.inquiry.is_optical(),
            is_pioneer: info.inquiry.is_pioneer(),
        },
        capability: info.capability.as_ref().map(capability_view),
        settings: info.settings.as_ref().map(settings_view),
    }
}

fn capability_view(capability: &CapabilityPage) -> CapabilityView {
    CapabilityView {
        serial: capability.serial.clone(),
        platform: capability.platform.clone(),
        kernel_id: capability.kernel_id.clone(),
        firmware_id: capability.firmware_id.clone(),
        version: capability.version.clone(),
        is_pioneer_platform: capability.is_pioneer_platform(),
    }
}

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
        // R129：能力判定与写前门禁同源（`PureReadSettings::pure_read_support`）。
        capability: PureReadCapabilityView::from_support(&settings.pure_read_support()),
        quiet_profile: QuietProfileView {
            value: settings.quiet_profile,
            name: settings.quiet_profile_name().to_string(),
        },
    }
}

/// [`WriteOutcome`] → [`WriteData`]。
///
/// `readback_verified` 恒为 `true`：唯一产生该结果的写 API（`set_quiet_profile` /
/// `nv_persist_quiet_profile` / `nv_write_pure_read_mode`）都内建 readback-first 与
/// 写后 F4 读回强校验，失败会返回 [`WriteError::Readback`]（不会走到这里）。
fn write_data(op: HelperOp, drive: char, nv: bool, outcome: &WriteOutcome) -> WriteData {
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

/// 大写无分隔十六进制（日志/DTO 用）。
fn hex_upper(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // 写入 String 不会失败。
        let _ = write!(output, "{byte:02X}");
    }
    output
}

// ─────────────────────────────────────────────────────────────────────────────
// 设备错误 → 结构化错误
// ─────────────────────────────────────────────────────────────────────────────

fn spti_error_info(error: SptiError) -> HelperErrorInfo {
    match error {
        SptiError::InvalidDriveLetter(letter) => HelperErrorInfo::new(
            HelperErrorCode::InvalidDrive,
            format!("非法光驱盘符 {letter:?}（只接受 A-Z 字母）"),
        ),
        SptiError::AccessDenied => HelperErrorInfo::new(
            HelperErrorCode::AccessDenied,
            "打开光驱设备被拒绝（ERROR_ACCESS_DENIED=5）：SPTI 需要管理员权限，\
             必须由提权后的 blushift-drive-helper.exe 执行",
        ),
        SptiError::InvalidFunction { win32, operation } => HelperErrorInfo::new(
            HelperErrorCode::InvalidFunction,
            format!(
                "{operation} 失败：设备不支持 SCSI 直通（Win32 {win32}），\
                 可能不是光驱、是虚拟光驱或被过滤驱动拦截"
            ),
        ),
        SptiError::DeviceNotReady { win32, operation } => HelperErrorInfo::new(
            HelperErrorCode::DeviceNotReady,
            format!(
                "{operation} 失败：光驱未就绪（Win32 {win32}；盘符不存在/无设备/介质更换/设备已移除）"
            ),
        ),
        SptiError::DeviceBusy { win32, operation } => HelperErrorInfo::new(
            HelperErrorCode::DeviceBusy,
            format!(
                "{operation} 失败：光驱被占用（Win32 {win32}=ERROR_SHARING_VIOLATION）；\
                 请关闭正在使用该光驱的其它程序后重试"
            ),
        ),
        SptiError::Timeout { win32, operation } => HelperErrorInfo::new(
            HelperErrorCode::Timeout,
            format!(
                "{operation} 超时（Win32 {win32}）：设备在有界超时内未完成命令；\
                 超时不是“设备不支持”，可稍后重试"
            ),
        ),
        SptiError::BadStatus {
            scsi_status,
            sense_key,
            asc,
            ascq,
            sense,
        } => HelperErrorInfo::new(
            HelperErrorCode::BadStatus,
            format!(
                "SCSI 命令失败：status=0x{scsi_status:02X}，sense key=0x{sense_key:X}，\
                 ASC=0x{asc:02X} ASCQ=0x{ascq:02X}"
            ),
        )
        .with_detail(format!("sense={}", hex_upper(&sense))),
        SptiError::Io { win32, operation } => HelperErrorInfo::new(
            HelperErrorCode::IoError,
            format!("{operation} 失败：Win32 错误 {win32}"),
        ),
        SptiError::InvalidRequest { detail } => HelperErrorInfo::new(
            HelperErrorCode::InvalidRequest,
            format!("SCSI 请求构造非法：{detail}"),
        ),
        SptiError::ShortTransfer { expected, actual } => HelperErrorInfo::new(
            HelperErrorCode::ShortTransfer,
            format!("SCSI 传输数据不足：需要 {expected} 字节，实际只有 {actual} 字节"),
        ),
        SptiError::NotOpticalDrive {
            peripheral,
            vendor,
            model,
        } => HelperErrorInfo::new(
            HelperErrorCode::NotOpticalDrive,
            format!(
                "目标设备不是光盘驱动器（INQUIRY peripheral=0x{peripheral:02X}，\
                 vendor={vendor:?}，model={model:?}）；拒绝发送光驱厂商专用 SCSI 命令"
            ),
        ),
        SptiError::NotPioneerDrive { vendor, model } => HelperErrorInfo::new(
            HelperErrorCode::NotPioneerDrive,
            format!(
                "目标光驱不是 Pioneer（vendor={vendor:?}，model={model:?}）；\
                 F1/F4/PureRead/Quiet 均为 Pioneer 厂商专用协议，拒绝发送"
            ),
        ),
        // R129：写前能力门禁拒绝（零写 CDB）；详情带 F4 字段，便于 UI/日志展示。
        SptiError::PureReadUnsupported {
            drive,
            mode_value,
            enabled_raw,
            reason,
        } => HelperErrorInfo::new(
            HelperErrorCode::PureReadUnsupported,
            format!(
                "光驱 {drive} 不支持 PureRead（{reason}）；拒绝发送任何 NV 写命令\
                 （未发送 WRITE BUFFER；F4 mode=0x{mode_value:04X}、enabled_raw=0x{enabled_raw:02X}）"
            ),
        )
        .with_detail(format!(
            "capability=unsupported; mode=0x{mode_value:04X}; enabled_raw=0x{enabled_raw:02X}; \
             initialized=false"
        )),
        SptiError::AllocationFailed { bytes } => HelperErrorInfo::new(
            HelperErrorCode::Internal,
            format!("内部对齐缓冲分配失败（{bytes} 字节）"),
        ),
    }
}

fn write_error_info(error: WriteError) -> HelperErrorInfo {
    match error {
        WriteError::Spti(error) => spti_error_info(error),
        WriteError::Readback(
            ReadbackError::PureRead { .. } | ReadbackError::QuietProfile { .. },
        ) => {
            // Display 已包含期望/实际值，直接作为可读原因；客户端可据 code 判定“未生效”。
            HelperErrorInfo::new(HelperErrorCode::ReadbackMismatch, error.to_string())
        }
    }
}

/// 本地身份门禁（读 F4 前）：INQUIRY 必须是光驱 + Pioneer。
///
/// 说明：`pioneer::ensure_pioneer_optical` 与 `probe::probe_transport` 目前是私有的，
/// 本模块不改范围外文件，因此用公开 API（[`pioneer::inquiry`] +
/// [`super::pioneer::InquiryData`] 的方法）就地复刻同一门禁；后续可把两者
/// `pub(crate)` 化以消除重复（见 R38 研究文档）。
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

// ─────────────────────────────────────────────────────────────────────────────
// helper 配置（进程启动 flag = NV 写入的进程级门禁）
// ─────────────────────────────────────────────────────────────────────────────

/// helper 进程启动 flag：显式允许 NV 写入（默认**不允许**）。
pub const NV_WRITE_FLAG: &str = "--allow-nv-write";

/// 命名管道名前缀（`NamedPipeTransport`/pipe server 共用；实际路径追加当前用户 SID 后缀，
/// 防止其它用户会话连接，具体格式见 `helper_pipe::helper_pipe_name`）。
pub const HELPER_PIPE_NAME_PREFIX: &str = r"\\.\pipe\blushift-drive-helper";

/// helper 进程配置（由可执行文件入口构造后注入 [`HelperServer`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelperConfig {
    /// 是否允许 NV 写入（只有启动参数含 [`NV_WRITE_FLAG`] 时为 `true`）。
    pub allow_nv_write: bool,
}

impl HelperConfig {
    /// 显式配置（测试/嵌入用）。
    pub const fn new(allow_nv_write: bool) -> Self {
        Self { allow_nv_write }
    }

    /// 只读模式（默认；**不写 NV**）。
    pub const fn read_only() -> Self {
        Self {
            allow_nv_write: false,
        }
    }

    /// 从启动参数解析（严格匹配完整 token [`NV_WRITE_FLAG`]；`--allow-nv-write=true`
    /// 等变体一律视为**未开启**，避免拼写变体产生歧义）。
    ///
    /// 可执行文件入口应传 `std::env::args().skip(1)`。
    pub fn from_startup_args<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            allow_nv_write: args
                .into_iter()
                .any(|argument| argument.as_ref() == NV_WRITE_FLAG),
        }
    }
}

impl Default for HelperConfig {
    fn default() -> Self {
        Self::read_only()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 同盘串行化
// ─────────────────────────────────────────────────────────────────────────────

/// 按盘符持有的互斥锁表：同一盘符的请求**串行**执行，不同盘符互不阻塞。
///
/// 目的：`SptiDevice` 不是 `Sync`，且 PureRead/Quiet 的 write→readback 序列必须独占；
/// 同一盘符上并发两个请求会让读回校验读到另一请求写入的中间状态。
#[derive(Debug, Default)]
pub struct DriveLocks {
    locked: Mutex<HashSet<char>>,
    available: Condvar,
}

impl DriveLocks {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, HashSet<char>> {
        // 中毒恢复：后端 panic 不应让整个 helper 永久拒绝该盘符。
        self.locked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 阻塞获取盘符锁（同盘其它请求会等待；按请求顺序不保证 FIFO）。
    pub fn acquire(&self, drive: char) -> DriveLockGuard<'_> {
        let mut locked = self.lock_state();
        while locked.contains(&drive) {
            locked = self
                .available
                .wait(locked)
                .unwrap_or_else(PoisonError::into_inner);
        }
        locked.insert(drive);
        DriveLockGuard { locks: self, drive }
    }

    /// 非阻塞尝试获取盘符锁；已被占用返回 `None`。
    pub fn try_acquire(&self, drive: char) -> Option<DriveLockGuard<'_>> {
        let mut locked = self.lock_state();
        if locked.contains(&drive) {
            None
        } else {
            locked.insert(drive);
            Some(DriveLockGuard { locks: self, drive })
        }
    }
}

/// [`DriveLocks`] 的 RAII 守卫（Drop 时释放并唤醒等待者）。
#[derive(Debug)]
pub struct DriveLockGuard<'a> {
    locks: &'a DriveLocks,
    drive: char,
}

impl DriveLockGuard<'_> {
    /// 本次守卫覆盖的盘符。
    pub const fn drive(&self) -> char {
        self.drive
    }
}

impl Drop for DriveLockGuard<'_> {
    fn drop(&mut self) {
        let mut locked = self.locks.lock_state();
        locked.remove(&self.drive);
        drop(locked);
        // 必须 notify_all：Condvar 与所有盘符共用，"notify_one" 可能唤醒的是另一盘符的
        // 等待者（它重新检查后继续睡），导致本盘符等待者错过唤醒。唤醒者只是重新查表，
        // 多唤醒的开销可忽略。
        self.locks.available.notify_all();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// helper 服务器（请求分发；命名管道服务器只需调用 handle_wire）
// ─────────────────────────────────────────────────────────────────────────────

/// 响应编码失败时的兜底（保证管道上仍是一条合法错误 JSON；ASCII-only 便于字节字面量，
/// 客户端 UI 按 `code` 展示本地化文案即可）。
const FALLBACK_ERROR_RESPONSE: &[u8] = br#"{"requestId":"","ok":false,"error":{"code":"response_too_large","message":"helper response encoding failed"}}"#;

/// helper 请求处理器（与传输/进程解耦，便于离线单测）。
///
/// 典型用法（未来可执行文件入口）：
///
/// ```text
/// let config = HelperConfig::from_startup_args(std::env::args().skip(1));
/// let mut server = HelperServer::new(RealScsiBackend::new(), config);
/// loop {
///     let request = pipe.read_message()?;
///     let response = server.handle_wire(&request);
///     pipe.write_message(&response)?;
/// }
/// ```
///
/// `B` 可以是 [`RealScsiBackend`]（生产）或测试 Mock；本类型不持有设备句柄。
#[derive(Debug)]
pub struct HelperServer<B> {
    backend: B,
    config: HelperConfig,
    drive_locks: DriveLocks,
}

impl<B: ScsiBackend> HelperServer<B> {
    /// 构造服务器（`config` 决定进程级 NV 门禁）。
    pub fn new(backend: B, config: HelperConfig) -> Self {
        Self {
            backend,
            config,
            drive_locks: DriveLocks::default(),
        }
    }

    /// 当前配置（进程级 NV 门禁状态）。
    pub fn config(&self) -> HelperConfig {
        self.config
    }

    /// 只读后端引用（诊断/测试）。
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// 可写后端引用（测试注入脚本用）。
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// 处理一条 wire JSON 请求，返回 wire JSON 响应（**管道服务器唯一需要的入口**）。
    ///
    /// 任何编码/解码失败都转换为结构化响应；本函数不会 panic（后端 panic 不在此兜底，
    /// 由进程级边界处理）。
    pub fn handle_wire(&mut self, wire: &[u8]) -> Vec<u8> {
        let response = match decode_request(wire) {
            Ok(decoded) => self.handle_request(decoded),
            Err(error) => HelperResponse::error(error.request_id, error.error),
        };
        let request_id = response.request_id.clone();
        match response.encode() {
            Ok(bytes) => bytes,
            Err(encode_error) => {
                // 现实数据远小于上限；兜底仍返回结构化错误，避免管道无响应导致客户端超时。
                let fallback = HelperResponse::error(
                    request_id,
                    HelperErrorInfo::new(
                        HelperErrorCode::ResponseTooLarge,
                        format!("helper 响应编码失败：{encode_error}"),
                    ),
                );
                fallback
                    .encode()
                    .unwrap_or_else(|_| FALLBACK_ERROR_RESPONSE.to_vec())
            }
        }
    }

    /// 分发已校验请求（NV 进程级门禁 → 同盘加锁 → 设备后端）。
    ///
    /// **顺序**：先查 NV 进程门禁再取盘锁——被门禁拒绝的请求不占用盘符锁，也不会打开设备。
    pub fn handle_request(&mut self, decoded: DecodedRequest) -> HelperResponse {
        let DecodedRequest {
            request_id,
            command,
        } = decoded;

        if command.requires_nv_write() && !self.config.allow_nv_write {
            return HelperResponse::error(
                request_id,
                HelperErrorInfo::new(
                    HelperErrorCode::NvWriteDisabled,
                    "helper 进程未以 --allow-nv-write 启动：拒绝 NV 写入；\
                     请求级 allowNvWrite:true 不能单独绕过进程级门禁",
                ),
            );
        }

        let drive = command.drive();
        // 同一盘符串行（不同盘符可并行）；守卫在本次请求处理结束时释放。
        let _drive_guard = self.drive_locks.acquire(drive);

        let result: Result<HelperData, HelperErrorInfo> = match command {
            HelperCommand::Probe { .. } => self.backend.probe(drive).map(HelperData::Probe),
            HelperCommand::QueryStandard { .. } => self
                .backend
                .query_standard(drive)
                .map(HelperData::Standard),
            HelperCommand::DriveSelfTest { .. } => {
                self.backend.self_test(drive).map(HelperData::SelfTest)
            }
            HelperCommand::ReadSettings { .. } => {
                self.backend.read_settings(drive).map(HelperData::Settings)
            }
            HelperCommand::SetQuiet {
                profile, persist, ..
            } => self
                .backend
                .set_quiet(drive, profile, persist)
                .map(HelperData::Write),
            HelperCommand::SetPureRead { mode, .. } => self
                .backend
                .set_pure_read(drive, mode)
                .map(HelperData::Write),
        };

        match result {
            Ok(data) => HelperResponse::success(request_id, data),
            Err(error) => HelperResponse::error(request_id, error),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 传输抽象 + 客户端（R45 生产实现见 super::helper_pipe；单测用 Mock 传输）
// ─────────────────────────────────────────────────────────────────────────────

/// 传输层错误（管道断开/超时/帧错误；与 helper 业务错误区分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperTransportError {
    /// 等待响应超时（`timeout` 由客户端按 op 传入）。
    Timeout {
        /// 本次超时值。
        timeout: Duration,
    },
    /// 连接断开/helper 退出（管道已关闭且无响应）。
    Disconnected,
    /// 其它 I/O 错误（Win32 错误等）。
    Io {
        /// 人类可读原因。
        message: String,
    },
    /// 帧/协议错误（如响应不是单条 JSON）。
    Protocol {
        /// 人类可读原因。
        message: String,
    },
}

impl fmt::Display for HelperTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { timeout } => write!(formatter, "等待 helper 响应超时（{timeout:?}）"),
            Self::Disconnected => write!(formatter, "与 helper 的连接已断开"),
            Self::Io { message } => write!(formatter, "helper 传输 I/O 错误：{message}"),
            Self::Protocol { message } => write!(formatter, "helper 传输协议错误：{message}"),
        }
    }
}

impl std::error::Error for HelperTransportError {}

/// 传输抽象：发送一条已编码 JSON 请求，读取一条 JSON 响应。
///
/// 单测用内存 Mock；生产用命名管道实现（`CreateFileW` + 单条消息读写，超时必须
/// 强制实施，例如 `WaitNamedPipeW` / `PeekNamedPipe` 轮询 + 总截止时间）。
pub trait HelperTransport {
    /// 发送 `request` 并返回响应字节（实现负责 framing 与超时）。
    fn request(
        &mut self,
        request: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, HelperTransportError>;

    /// 请求对端**优雅退出**（仅已认证连接；用于受控重启/应用退出清理）。
    ///
    /// 跨 UAC 边界主程序无权 `TerminateProcess` 提权 helper，因此生产实现（命名管道）
    /// 在已认证连接上发送 `{"control":"shutdown"}` 控制帧并等 ack，helper 收到后以
    /// 退出码 0 自行退出。内存 Mock/不可用传输的默认实现是 no-op（返回 `Ok(())`）。
    fn shutdown(&mut self) -> Result<(), HelperTransportError> {
        Ok(())
    }
}

/// 客户端：构造/编码请求 → 传输 → 解码校验响应（requestId 必须匹配）。
#[derive(Debug)]
pub struct HelperClient<T> {
    transport: T,
}

impl<T: HelperTransport> HelperClient<T> {
    /// 包装一个传输实现。
    pub const fn new(transport: T) -> Self {
        Self { transport }
    }

    /// 传输层只读引用（诊断/测试）。
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// 传输层可写引用。
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// 发送请求并等待响应。
    ///
    /// 编码/传输/解码/`requestId` 不匹配 → `Err`；helper 业务失败是 `Ok(HelperResponse)`
    /// 且 `ok=false`（客户端应检查 `ok`/`error` 并展示 `error.message`）。
    pub fn send(&mut self, request: &HelperRequest) -> Result<HelperResponse, HelperClientError> {
        let encoded = request.encode().map_err(HelperClientError::Protocol)?;
        let timeout = request.op().timeout();
        let raw = self
            .transport
            .request(&encoded, timeout)
            .map_err(HelperClientError::Transport)?;
        let response = decode_response(&raw).map_err(HelperClientError::Protocol)?;
        if response.request_id != request.request_id() {
            return Err(HelperClientError::RequestIdMismatch {
                expected: request.request_id().to_string(),
                actual: response.request_id.clone(),
            });
        }
        Ok(response)
    }
}

/// 客户端错误（本地协议/传输问题；helper 业务失败见 [`HelperResponse::error`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperClientError {
    /// 请求编码或响应解码失败。
    Protocol(ProtocolError),
    /// 传输层失败。
    Transport(HelperTransportError),
    /// 响应 `requestId` 与请求不一致（多路复用/串包保护）。
    RequestIdMismatch {
        /// 期望的 requestId。
        expected: String,
        /// 响应携带的 requestId。
        actual: String,
    },
}

impl fmt::Display for HelperClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(error) => write!(formatter, "helper 协议错误：{error}"),
            Self::Transport(error) => write!(formatter, "helper 传输失败：{error}"),
            Self::RequestIdMismatch { expected, actual } => write!(
                formatter,
                "helper 响应 requestId 不匹配：期望 {expected:?}，实际 {actual:?}"
            ),
        }
    }
}

impl std::error::Error for HelperClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Protocol(error) => Some(error),
            Self::Transport(error) => Some(error),
            Self::RequestIdMismatch { .. } => None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（离线：Mock 后端/传输，不打开设备；唯一真机测试 #[ignore] + 环境变量门禁）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::helper_protocol::{
        MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, PROBE_TIMEOUT, SET_PURE_READ_TIMEOUT,
        decode_request, decode_response,
    };
    use crate::scsi::spti::SENSE_BUFFER_LENGTH;
    use std::collections::VecDeque;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;

    // ── 夹具（与协议层单测一致，纯内存）──────────────────────────────────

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
            capability: Some(CapabilityView {
                serial: "FAKE00000001".to_string(),
                platform: "SAT 8801".to_string(),
                kernel_id: "ID60".to_string(),
                firmware_id: "ID60".to_string(),
                version: "0000".to_string(),
                is_pioneer_platform: true,
            }),
            settings: Some(sample_settings()),
        }
    }

    fn sample_write(drive: char, op: HelperOp, nv: bool) -> WriteData {
        WriteData {
            drive: drive.to_string(),
            op,
            wrote: true,
            nv,
            readback_verified: true,
            before: sample_settings(),
            after: sample_settings(),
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

    /// R135：真实 UD04 语义的自检结果（GOOD）。
    fn sample_self_test_info(drive: char) -> crate::scsi::drive_self_test::DriveSelfTestInfo {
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
        info.inquiry = Some(crate::scsi::drive_self_test::SelfTestInquiry {
            vendor: "PIONEER".to_string(),
            model: "BD-RW   BDR-UD04".to_string(),
            revision: "1.14".to_string(),
            display_name: "PIONEER BD-RW   BDR-UD04 1.14".to_string(),
            is_optical: true,
        });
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

    /// 记录调用并返回固定夹具体的离线后端。
    #[derive(Debug, Default)]
    struct MockBackend {
        calls: Vec<BackendCall>,
        failure: Option<HelperErrorInfo>,
    }

    impl MockBackend {
        fn failing(error: HelperErrorInfo) -> Self {
            Self {
                calls: Vec::new(),
                failure: Some(error),
            }
        }
    }

    impl ScsiBackend for MockBackend {
        fn probe(&mut self, drive_letter: char) -> Result<ProbeData, HelperErrorInfo> {
            self.calls.push(BackendCall::Probe(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_probe(drive_letter)),
            }
        }

        fn query_standard(
            &mut self,
            drive_letter: char,
        ) -> Result<crate::scsi::standard::StandardScsiInfo, HelperErrorInfo> {
            self.calls.push(BackendCall::QueryStandard(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_standard_info(drive_letter)),
            }
        }

        fn self_test(
            &mut self,
            drive_letter: char,
        ) -> Result<crate::scsi::drive_self_test::DriveSelfTestInfo, HelperErrorInfo> {
            self.calls.push(BackendCall::SelfTest(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_self_test_info(drive_letter)),
            }
        }

        fn read_settings(&mut self, drive_letter: char) -> Result<SettingsData, HelperErrorInfo> {
            self.calls.push(BackendCall::ReadSettings(drive_letter));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(SettingsData {
                    drive: drive_letter.to_string(),
                    settings: sample_settings(),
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
                .push(BackendCall::SetQuiet(drive_letter, profile, persist));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_write(drive_letter, HelperOp::SetQuiet, persist)),
            }
        }

        fn set_pure_read(
            &mut self,
            drive_letter: char,
            mode: PureReadMode,
        ) -> Result<WriteData, HelperErrorInfo> {
            self.calls
                .push(BackendCall::SetPureRead(drive_letter, mode));
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(sample_write(drive_letter, HelperOp::SetPureRead, true)),
            }
        }
    }

    fn server(allow_nv_write: bool) -> HelperServer<MockBackend> {
        HelperServer::new(MockBackend::default(), HelperConfig::new(allow_nv_write))
    }

    fn run<B: ScsiBackend>(
        server_instance: &mut HelperServer<B>,
        request: &HelperRequest,
    ) -> HelperResponse {
        let wire = server_instance.handle_wire(&request.encode().expect("encode request"));
        decode_response(&wire).expect("decode response")
    }

    fn run_wire<B: ScsiBackend>(
        server_instance: &mut HelperServer<B>,
        wire: &[u8],
    ) -> HelperResponse {
        decode_response(&server_instance.handle_wire(wire)).expect("decode response")
    }

    fn response_probe(response: &HelperResponse) -> &ProbeData {
        match response.data.as_ref().expect("data") {
            HelperData::Probe(data) => data,
            other => panic!("期望 Probe 数据，实际 {other:?}"),
        }
    }

    fn response_write(response: &HelperResponse) -> &WriteData {
        match response.data.as_ref().expect("data") {
            HelperData::Write(data) => data,
            other => panic!("期望 Write 数据，实际 {other:?}"),
        }
    }

    fn error_code(response: &HelperResponse) -> HelperErrorCode {
        response.error.as_ref().expect("错误响应必须带 error").code
    }

    // ── 分发：只读 op ─────────────────────────────────────────────────────

    #[test]
    fn server_probe_dispatches_to_backend_and_returns_probe_data() {
        let mut server_instance = server(false);
        let response = run(
            &mut server_instance,
            &HelperRequest::probe("r1", 'f').unwrap(),
        );
        assert!(response.ok);
        assert_eq!(response.request_id, "r1");
        assert_eq!(response.error, None);
        let data = response_probe(&response);
        assert_eq!(data.drive, "F", "盘符必须是大写");
        assert!(data.is_pioneer);
        assert_eq!(
            server_instance.backend().calls,
            vec![BackendCall::Probe('F')]
        );
    }

    #[test]
    fn server_query_standard_is_read_only_and_returns_standard_data() {
        let mut server_instance = server(false);
        let response = run(
            &mut server_instance,
            &HelperRequest::query_standard("r2", 'f').unwrap(),
        );
        assert!(response.ok);
        assert_eq!(response.request_id, "r2");
        let data = match response.data.as_ref().expect("data") {
            HelperData::Standard(data) => data,
            other => panic!("期望 Standard 数据，实际 {other:?}"),
        };
        assert_eq!(data.drive, "F");
        assert_eq!(data.serial.as_deref(), Some("FAKE00000001"));
        assert_eq!(
            data.aacs.as_ref().and_then(|aacs| aacs.bus_encryption_flags),
            Some(0x13)
        );
        assert_eq!(data.layer_count, Some(3));
        assert_eq!(data.capacity_bytes, Some(100_085_661_696));
        assert_eq!(
            data.udf
                .as_ref()
                .and_then(|udf| udf.recording_timestamp.as_deref()),
            Some("2024-09-05 12:21:00")
        );
        assert_eq!(
            server_instance.backend().calls,
            vec![BackendCall::QueryStandard('F')]
        );
        // 只读 op 不携带 NV 许可也不写 NV。
        assert!(!HelperCommand::QueryStandard { drive: 'F' }.requires_nv_write());
        assert!(HelperOp::QueryStandard.is_read_only());
    }

    #[test]
    fn server_drive_self_test_is_read_only_and_returns_dto() {
        let mut server_instance = server(false);
        let response = run(
            &mut server_instance,
            &HelperRequest::drive_self_test("r-self", 'f').unwrap(),
        );
        assert!(response.ok);
        assert_eq!(response.request_id, "r-self");
        let data = match response.data.as_ref().expect("data") {
            HelperData::SelfTest(data) => data,
            other => panic!("期望 SelfTest 数据，实际 {other:?}"),
        };
        assert_eq!(data.drive, "F");
        assert_eq!(data.status, "GOOD");
        assert_eq!(data.supported, Some(true));
        assert_eq!(data.raw.send_diagnostic_cdb, "1D 04 00 00 00 00");
        assert_eq!(
            server_instance.backend().calls,
            vec![BackendCall::SelfTest('F')]
        );
        // 只读 op：不触发 NV 门禁。
        assert!(!HelperCommand::DriveSelfTest { drive: 'F' }.requires_nv_write());
        assert!(HelperOp::DriveSelfTest.is_read_only());
    }

    #[test]
    fn server_read_settings_dispatches_to_backend() {
        let mut server_instance = server(false);
        let response = run(
            &mut server_instance,
            &HelperRequest::read_settings("r2", 'D').unwrap(),
        );
        assert!(response.ok);
        match response.data.as_ref().expect("data") {
            HelperData::Settings(data) => {
                assert_eq!(data.drive, "D");
                assert_eq!(data.settings.pure_read.mode_name, "Perfect");
            }
            other => panic!("期望 Settings 数据，实际 {other:?}"),
        }
        assert_eq!(
            server_instance.backend().calls,
            vec![BackendCall::ReadSettings('D')]
        );
    }

    // ── 分发：NV 双重门禁 ─────────────────────────────────────────────────

    #[test]
    fn transient_quiet_is_allowed_without_any_nv_permission() {
        let mut server_instance = server(false);
        let request =
            HelperRequest::set_quiet("r3", 'E', SpeedProfile::Quiet, false, false).unwrap();
        let response = run(&mut server_instance, &request);
        assert!(response.ok);
        let data = response_write(&response);
        assert_eq!(data.op, HelperOp::SetQuiet);
        assert!(!data.nv, "transient 写不是 NV 写入");
        assert!(data.readback_verified);
        assert_eq!(
            server_instance.backend().calls,
            vec![BackendCall::SetQuiet('E', SpeedProfile::Quiet, false)]
        );
    }

    #[test]
    fn persist_quiet_requires_request_level_allow() {
        let mut server_instance = server(true);
        let request =
            HelperRequest::set_quiet("r4", 'E', SpeedProfile::Quiet, true, false).unwrap();
        let response = run(&mut server_instance, &request);
        assert!(!response.ok);
        assert_eq!(error_code(&response), HelperErrorCode::NvWriteNotAllowed);
        assert!(
            server_instance.backend().calls.is_empty(),
            "请求级门禁拒绝时不得触碰设备后端"
        );
    }

    #[test]
    fn persist_quiet_requires_helper_process_flag() {
        let mut server_instance = server(false);
        let request = HelperRequest::set_quiet("r5", 'E', SpeedProfile::Quiet, true, true).unwrap();
        let response = run(&mut server_instance, &request);
        assert!(!response.ok);
        assert_eq!(error_code(&response), HelperErrorCode::NvWriteDisabled);
        assert!(server_instance.backend().calls.is_empty());
    }

    #[test]
    fn persist_quiet_passes_double_gate_and_reports_nv_write() {
        let mut server_instance = server(true);
        let request = HelperRequest::set_quiet("r6", 'e', SpeedProfile::Quiet, true, true).unwrap();
        let response = run(&mut server_instance, &request);
        assert!(response.ok);
        let data = response_write(&response);
        assert_eq!(data.drive, "E");
        assert_eq!(data.op, HelperOp::SetQuiet);
        assert!(data.nv, "persist=true 是 NV 写入");
        assert!(data.wrote);
        assert!(data.readback_verified);
        assert_eq!(
            server_instance.backend().calls,
            vec![BackendCall::SetQuiet('E', SpeedProfile::Quiet, true)]
        );
    }

    #[test]
    fn set_pure_read_requires_both_gates_in_order() {
        // 1) 进程 flag 关闭 + 请求 allow → nv_write_disabled（进程级优先）。
        let mut process_off = server(false);
        let allowed = HelperRequest::set_pure_read("r7", 'F', PureReadMode::Perfect, true).unwrap();
        let response = run(&mut process_off, &allowed);
        assert_eq!(error_code(&response), HelperErrorCode::NvWriteDisabled);
        assert!(process_off.backend().calls.is_empty());

        // 2) 进程 flag 开启 + 请求未 allow → 协议层 nv_write_not_allowed（后端零调用）。
        let mut request_denied = server(true);
        let denied = HelperRequest::set_pure_read("r8", 'F', PureReadMode::Perfect, false).unwrap();
        let response = run(&mut request_denied, &denied);
        assert_eq!(error_code(&response), HelperErrorCode::NvWriteNotAllowed);
        assert!(request_denied.backend().calls.is_empty());

        // 3) 双重门禁都通过 → 执行，并回报 readback 验证。
        let mut both_allowed = server(true);
        let response = run(&mut both_allowed, &allowed);
        assert!(response.ok);
        let data = response_write(&response);
        assert_eq!(data.op, HelperOp::SetPureRead);
        assert!(data.nv);
        assert!(data.readback_verified, "NV 写入必须经 readback 校验");
        assert_eq!(
            both_allowed.backend().calls,
            vec![BackendCall::SetPureRead('F', PureReadMode::Perfect)]
        );
    }

    // ── 分发：结构化拒绝（不触碰后端）────────────────────────────────────

    #[test]
    fn server_rejects_unknown_op_with_echoed_request_id() {
        let mut server_instance = server(true);
        let response = run_wire(
            &mut server_instance,
            br#"{"requestId":"r-unknown","op":"set_voltage","drive":"F","params":{}}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.request_id, "r-unknown");
        assert_eq!(error_code(&response), HelperErrorCode::UnknownOp);
        assert!(server_instance.backend().calls.is_empty());
    }

    #[test]
    fn server_rejects_invalid_json_with_empty_request_id() {
        let mut server_instance = server(true);
        let response = run_wire(&mut server_instance, b"{not json");
        assert!(!response.ok);
        assert_eq!(response.request_id, "");
        assert_eq!(error_code(&response), HelperErrorCode::InvalidJson);
        assert!(server_instance.backend().calls.is_empty());
    }

    #[test]
    fn server_rejects_oversized_request_without_touching_backend() {
        let mut server_instance = server(true);
        let oversized = vec![b'{'; MAX_REQUEST_BYTES + 1];
        let response = run_wire(&mut server_instance, &oversized);
        assert!(!response.ok);
        assert_eq!(error_code(&response), HelperErrorCode::RequestTooLarge);
        assert!(server_instance.backend().calls.is_empty());
    }

    #[test]
    fn server_rejects_invalid_drive_without_touching_backend() {
        let mut server_instance = server(true);
        // '1' 是 Linux 合法数字槽位（sr1），只在 Windows 下作为非法输入覆盖。
        let invalids = ["F:", "\\\\.\\F:", "FF", "中", "!", " ", "sr99"];
        #[cfg(not(target_os = "linux"))]
        let invalids = {
            let mut values = invalids.to_vec();
            values.push("1");
            values
        };
        for drive in invalids {
            let wire = serde_json::json!({
                "requestId": "r-drive",
                "op": "probe",
                "drive": drive,
                "params": {},
            })
            .to_string();
            let response = run_wire(&mut server_instance, wire.as_bytes());
            assert!(!response.ok, "{drive:?}");
            assert_eq!(
                error_code(&response),
                HelperErrorCode::InvalidDrive,
                "{drive:?}"
            );
            assert_eq!(response.request_id, "r-drive");
        }
        assert!(server_instance.backend().calls.is_empty());
    }

    #[test]
    fn server_rejects_unknown_params_without_touching_backend() {
        let mut server_instance = server(true);
        let response = run_wire(
            &mut server_instance,
            br#"{"requestId":"r-param","op":"probe","drive":"F","params":{"extra":1}}"#,
        );
        assert!(!response.ok);
        assert_eq!(error_code(&response), HelperErrorCode::InvalidParams);
        assert!(server_instance.backend().calls.is_empty());
    }

    #[test]
    fn server_maps_backend_failure_to_structured_error() {
        let mut server_instance = HelperServer::new(
            MockBackend::failing(HelperErrorInfo::new(
                HelperErrorCode::DeviceBusy,
                "光驱被占用",
            )),
            HelperConfig::new(true),
        );
        let response = run(
            &mut server_instance,
            &HelperRequest::probe("r-busy", 'F').unwrap(),
        );
        assert!(!response.ok);
        assert_eq!(response.request_id, "r-busy");
        assert_eq!(error_code(&response), HelperErrorCode::DeviceBusy);
        assert_eq!(
            response.error.as_ref().expect("error").message,
            "光驱被占用"
        );
        // 后端确实被调用了一次，然后错误被结构化返回。
        assert_eq!(
            server_instance.backend().calls,
            vec![BackendCall::Probe('F')]
        );
    }

    #[test]
    fn server_responses_are_single_line_utf8_json() {
        let mut server_instance = server(true);
        let requests = [
            HelperRequest::probe("r-line-probe", 'F').unwrap(),
            HelperRequest::set_pure_read("r-line-pure", 'F', PureReadMode::Perfect, true).unwrap(),
        ];
        for request in requests {
            let wire = server_instance.handle_wire(&request.encode().expect("encode"));
            assert!(
                !wire.iter().any(|byte| matches!(byte, b'\n' | b'\r')),
                "响应必须是单行 JSON（命名管道消息/长度前缀 framing）"
            );
            assert!(std::str::from_utf8(&wire).is_ok(), "响应必须是 UTF-8 JSON");
            let _: serde_json::Value = serde_json::from_slice(&wire).expect("响应是合法 JSON");
        }
    }

    // ── 配置 / 启动 flag ─────────────────────────────────────────────────

    #[test]
    fn helper_config_reads_startup_flag_exactly() {
        assert!(!HelperConfig::default().allow_nv_write);
        assert!(!HelperConfig::read_only().allow_nv_write);
        assert!(HelperConfig::new(true).allow_nv_write);
        assert!(!HelperConfig::from_startup_args(Vec::<String>::new()).allow_nv_write);
        assert!(
            !HelperConfig::from_startup_args(["--allow-nv-write=false"]).allow_nv_write,
            "变体不得开启 NV（严格完整 token）"
        );
        assert!(
            !HelperConfig::from_startup_args(["--allow-nv-write=true"]).allow_nv_write,
            "变体不得开启 NV（严格完整 token）"
        );
        assert!(!HelperConfig::from_startup_args(["allow-nv-write"]).allow_nv_write);
        assert!(HelperConfig::from_startup_args(["helper.exe", "--allow-nv-write"]).allow_nv_write);
        assert!(HelperConfig::from_startup_args(["--allow-nv-write", "--other"]).allow_nv_write);
    }

    // ── 同盘串行化 ────────────────────────────────────────────────────────

    #[test]
    fn drive_locks_are_exclusive_per_drive_and_independent_across_drives() {
        let locks = DriveLocks::default();
        {
            let guard = locks.acquire('F');
            assert_eq!(guard.drive(), 'F');
            assert!(locks.try_acquire('F').is_none(), "同盘必须互斥");
            let other = locks.try_acquire('G').expect("不同盘符不应互相阻塞");
            assert_eq!(other.drive(), 'G');
            drop(other);
            assert!(locks.try_acquire('F').is_none(), "守卫未释放前仍互斥");
            drop(guard);
        }
        let after_release = locks.try_acquire('F').expect("释放后可再次获取");
        assert_eq!(after_release.drive(), 'F');
    }

    #[test]
    fn drive_locks_serialize_same_drive_across_threads() {
        let locks = DriveLocks::default();
        let (entered_tx, entered_rx) = mpsc::channel();
        thread::scope(|scope| {
            let guard = locks.acquire('F');
            let sender = entered_tx.clone();
            let locks_ref = &locks;
            scope.spawn(move || {
                // 主线程仍持有 'F'：此调用会阻塞，直到主线程释放。
                let _second = locks_ref.acquire('F');
                sender.send(()).expect("发送进入信号");
            });
            // 等待窗口内不应进入（弱断言：不因调度偶发失败；强断言在释放后）。
            let early = entered_rx.recv_timeout(Duration::from_millis(100));
            assert!(
                matches!(early, Err(RecvTimeoutError::Timeout)),
                "同盘第二个请求在锁释放前进入了临界区"
            );
            drop(guard);
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("锁释放后第二个线程必须获得锁");
        });
    }

    // ── 客户端 / 传输 ─────────────────────────────────────────────────────

    /// 内存回环传输：客户端 → 真实 [`HelperServer`] → 客户端（零管道/零设备）。
    struct LoopbackTransport {
        server: HelperServer<MockBackend>,
        sent: Vec<Vec<u8>>,
        timeouts: Vec<Duration>,
    }

    impl LoopbackTransport {
        fn new(allow_nv_write: bool) -> Self {
            Self {
                server: server(allow_nv_write),
                sent: Vec::new(),
                timeouts: Vec::new(),
            }
        }
    }

    impl HelperTransport for LoopbackTransport {
        fn request(
            &mut self,
            request: &[u8],
            timeout: Duration,
        ) -> Result<Vec<u8>, HelperTransportError> {
            self.sent.push(request.to_vec());
            self.timeouts.push(timeout);
            Ok(self.server.handle_wire(request))
        }
    }

    #[test]
    fn client_roundtrip_through_server_uses_per_op_timeout() {
        let mut client = HelperClient::new(LoopbackTransport::new(true));
        let probe = HelperRequest::probe("r-client-probe", 'F').unwrap();
        let response = client.send(&probe).expect("probe roundtrip");
        assert!(response.ok);
        assert_eq!(response.request_id, "r-client-probe");
        assert_eq!(client.transport().timeouts, vec![PROBE_TIMEOUT]);

        // 发出去的是可解码的合法请求（服务端侧同款解码）。
        let decoded =
            decode_request(client.transport().sent.last().expect("sent")).expect("decode sent");
        assert_eq!(decoded.drive(), 'F');
        assert_eq!(decoded.op(), HelperOp::Probe);

        // NV 写请求：超时更长，且双重门禁放行后返回 Write 数据。
        let pure_read =
            HelperRequest::set_pure_read("r-client-pure", 'E', PureReadMode::Master, true).unwrap();
        let response = client.send(&pure_read).expect("pure read roundtrip");
        assert!(response.ok);
        assert_eq!(
            client.transport().timeouts,
            vec![PROBE_TIMEOUT, SET_PURE_READ_TIMEOUT]
        );
        let data = response_write(&response);
        assert_eq!(data.op, HelperOp::SetPureRead);
        assert!(data.nv);
        assert!(data.readback_verified);
    }

    #[test]
    fn client_surfaces_helper_business_errors_as_ok_response() {
        let mut client = HelperClient::new(LoopbackTransport::new(false));
        let request =
            HelperRequest::set_pure_read("r-client-denied", 'F', PureReadMode::Perfect, true)
                .unwrap();
        let response = client.send(&request).expect("transport OK");
        assert!(!response.ok);
        assert_eq!(error_code(&response), HelperErrorCode::NvWriteDisabled);
    }

    /// 脚本化传输（每条请求返回预设响应；用于客户端错误路径）。
    struct ScriptedTransport {
        responses: VecDeque<Result<Vec<u8>, HelperTransportError>>,
        sent: Vec<Vec<u8>>,
        timeouts: Vec<Duration>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<Result<Vec<u8>, HelperTransportError>>) -> Self {
            Self {
                responses: responses.into(),
                sent: Vec::new(),
                timeouts: Vec::new(),
            }
        }
    }

    impl HelperTransport for ScriptedTransport {
        fn request(
            &mut self,
            request: &[u8],
            timeout: Duration,
        ) -> Result<Vec<u8>, HelperTransportError> {
            self.sent.push(request.to_vec());
            self.timeouts.push(timeout);
            self.responses
                .pop_front()
                .expect("ScriptedTransport 脚本已耗尽")
        }
    }

    #[test]
    fn client_detects_response_request_id_mismatch() {
        let mismatched = HelperResponse::success("other-id", HelperData::Probe(sample_probe('F')))
            .encode()
            .expect("encode response");
        let mut client = HelperClient::new(ScriptedTransport::new(vec![Ok(mismatched)]));
        let request = HelperRequest::probe("expected-id", 'F').unwrap();
        match client.send(&request) {
            Err(HelperClientError::RequestIdMismatch { expected, actual }) => {
                assert_eq!(expected, "expected-id");
                assert_eq!(actual, "other-id");
            }
            other => panic!("期望 RequestIdMismatch，实际 {other:?}"),
        }
    }

    #[test]
    fn client_detects_malformed_and_oversized_responses() {
        let malformed = HelperClient::new(ScriptedTransport::new(vec![Ok(b"not json".to_vec())]));
        let request = HelperRequest::probe("r", 'F').unwrap();
        assert!(matches!(
            malformed_send(malformed, &request),
            Err(HelperClientError::Protocol(
                ProtocolError::InvalidJson { .. }
            ))
        ));

        let oversized = HelperClient::new(ScriptedTransport::new(vec![Ok(vec![
            b' ';
            MAX_RESPONSE_BYTES
                + 1
        ])]));
        assert!(matches!(
            malformed_send(oversized, &request),
            Err(HelperClientError::Protocol(
                ProtocolError::ResponseTooLarge { .. }
            ))
        ));
    }

    fn malformed_send(
        mut client: HelperClient<ScriptedTransport>,
        request: &HelperRequest,
    ) -> Result<HelperResponse, HelperClientError> {
        client.send(request)
    }

    #[test]
    fn client_propagates_transport_timeout_and_io_errors() {
        let timeout = Duration::from_millis(5);
        let mut client = HelperClient::new(ScriptedTransport::new(vec![Err(
            HelperTransportError::Timeout { timeout },
        )]));
        let request = HelperRequest::probe("r", 'F').unwrap();
        match client.send(&request) {
            Err(HelperClientError::Transport(HelperTransportError::Timeout { timeout: seen })) => {
                assert_eq!(seen, timeout);
            }
            other => panic!("期望 Timeout，实际 {other:?}"),
        }

        let mut client = HelperClient::new(ScriptedTransport::new(vec![Err(
            HelperTransportError::Disconnected,
        )]));
        assert!(matches!(
            client.send(&request),
            Err(HelperClientError::Transport(
                HelperTransportError::Disconnected
            ))
        ));
    }

    // ── 错误映射 ──────────────────────────────────────────────────────────

    #[test]
    fn spti_error_mapping_codes_are_stable() {
        let cases = [
            (SptiError::AccessDenied, HelperErrorCode::AccessDenied),
            (
                SptiError::InvalidDriveLetter('1'),
                HelperErrorCode::InvalidDrive,
            ),
            (
                SptiError::DeviceBusy {
                    win32: 32,
                    operation: "DeviceIoControl",
                },
                HelperErrorCode::DeviceBusy,
            ),
            (
                SptiError::DeviceNotReady {
                    win32: 2,
                    operation: "CreateFileW",
                },
                HelperErrorCode::DeviceNotReady,
            ),
            (
                // R135：自检超时映射 Timeout（不是 BadStatus/不支持）。
                SptiError::Timeout {
                    win32: 121,
                    operation: "SEND DIAGNOSTIC",
                },
                HelperErrorCode::Timeout,
            ),
            (
                SptiError::InvalidFunction {
                    win32: 1,
                    operation: "DeviceIoControl",
                },
                HelperErrorCode::InvalidFunction,
            ),
            (
                SptiError::Io {
                    win32: 1117,
                    operation: "DeviceIoControl",
                },
                HelperErrorCode::IoError,
            ),
            (
                SptiError::InvalidRequest { detail: "bad" },
                HelperErrorCode::InvalidRequest,
            ),
            (
                SptiError::ShortTransfer {
                    expected: 256,
                    actual: 8,
                },
                HelperErrorCode::ShortTransfer,
            ),
            (
                SptiError::NotOpticalDrive {
                    peripheral: 0,
                    vendor: "ATA".to_string(),
                    model: "SSD".to_string(),
                },
                HelperErrorCode::NotOpticalDrive,
            ),
            (
                SptiError::NotPioneerDrive {
                    vendor: "HL-DT-ST".to_string(),
                    model: "BD-RE".to_string(),
                },
                HelperErrorCode::NotPioneerDrive,
            ),
            (
                SptiError::PureReadUnsupported {
                    drive: "PIONEER BD-RW   BDR-UD04 1.14".to_string(),
                    mode_value: 0xFFFF,
                    enabled_raw: 0xFF,
                    reason: "F4 PureRead 模式字段未初始化（mode=0xFFFF）".to_string(),
                },
                HelperErrorCode::PureReadUnsupported,
            ),
            (
                SptiError::AllocationFailed { bytes: 256 },
                HelperErrorCode::Internal,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(spti_error_info(error).code, expected);
        }

        // 能力门禁错误的文案必须说明“未发送写命令”，detail 带 capability 字段。
        let unsupported = spti_error_info(SptiError::PureReadUnsupported {
            drive: "PIONEER BD-RW   BDR-UD04 1.14".to_string(),
            mode_value: 0xFFFF,
            enabled_raw: 0xFF,
            reason: "F4 PureRead 模式字段未初始化（mode=0xFFFF）".to_string(),
        });
        assert!(
            unsupported.message.contains("不支持 PureRead"),
            "{}",
            unsupported.message
        );
        assert!(
            unsupported.message.contains("未发送 WRITE BUFFER"),
            "{}",
            unsupported.message
        );
        assert!(
            unsupported
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("capability=unsupported"),
            "{:?}",
            unsupported.detail
        );

        let bad_status = spti_error_info(SptiError::BadStatus {
            scsi_status: 0x02,
            sense_key: 0x05,
            asc: 0x24,
            ascq: 0x00,
            sense: [0u8; SENSE_BUFFER_LENGTH],
        });
        assert_eq!(bad_status.code, HelperErrorCode::BadStatus);
        assert!(bad_status.message.contains("ASC=0x24"), "{}", bad_status);
        assert!(
            bad_status
                .detail
                .as_deref()
                .unwrap_or_default()
                .starts_with("sense="),
            "{:?}",
            bad_status.detail
        );
    }

    #[test]
    fn write_error_mapping_distinguishes_transport_and_readback() {
        let transport = write_error_info(WriteError::Spti(SptiError::AccessDenied));
        assert_eq!(transport.code, HelperErrorCode::AccessDenied);

        let readback = write_error_info(WriteError::Readback(ReadbackError::QuietProfile {
            expected: 2,
            actual: 0,
        }));
        assert_eq!(readback.code, HelperErrorCode::ReadbackMismatch);
        assert!(
            readback.message.contains("读回不匹配"),
            "{}",
            readback.message
        );

        let quiet_readback = write_error_info(WriteError::Readback(ReadbackError::PureRead {
            expected_enabled: true,
            expected_enabled_raw: 0x01,
            expected_mode: pioneer::RawMode::PERFECT,
            actual_enabled_raw: 0xFF,
            actual_mode: pioneer::RawMode(0xFFFF),
        }));
        assert_eq!(quiet_readback.code, HelperErrorCode::ReadbackMismatch);
    }

    #[test]
    fn settings_view_includes_raw_page_for_recovery_point() {
        let raw = [0u8; pioneer::SETTINGS_PAGE_LENGTH];
        let settings = PureReadSettings::from_f4_page(raw);
        let view = settings_view(&settings);
        assert_eq!(view.raw_hex.len(), pioneer::SETTINGS_PAGE_LENGTH * 2);
        assert!(
            view.raw_hex
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        );
        assert_eq!(view.speed_limit_flag, 0);
        // 全 0 页：mode=0x0000 不是已知模式 → "Unknown"；enabled=false 但仍须保留原始字节。
        assert_eq!(view.pure_read.mode_value, 0);
        assert_eq!(view.pure_read.mode_name, "Unknown");
        assert!(!view.pure_read.enabled);
        assert!(!view.pure_read.initialized);
        assert_eq!(view.quiet_profile.name, "Standard");
        // 全 0 页：能力判定也必须明确“不支持”（模式 0x0000 未初始化）。
        assert!(!view.capability.supported);
        assert_eq!(view.capability.reason_code, "PURE_READ_UNSUPPORTED");
        assert!(
            view.capability.reason.contains("0x0000"),
            "{}",
            view.capability.reason
        );
    }

    #[test]
    fn settings_view_carries_ud04_unsupported_capability() {
        // BDR-UD04 真机 F4 头部：enabled_raw=0xFF、mode=0xFFFF。
        let mut raw = [0u8; pioneer::SETTINGS_PAGE_LENGTH];
        raw[4] = 0xFF;
        raw[5..7].copy_from_slice(&pioneer::RawMode(0xFFFF).to_le_bytes());
        let view = settings_view(&PureReadSettings::from_f4_page(raw));
        assert!(!view.capability.supported);
        assert!(!view.capability.initialized);
        assert!(!view.capability.mode_known);
        assert_eq!(view.capability.enabled_raw, 0xFF);
        assert_eq!(view.capability.mode_value, 0xFFFF);
        assert_eq!(view.capability.reason_code, "PURE_READ_UNSUPPORTED");
        assert!(view.capability.reason.contains("0xFFFF"));
        // 与 pioneer 写前门禁同源。
        assert_eq!(
            view.capability.supported,
            pioneer::pure_read_support(0xFF, pioneer::RawMode(0xFFFF)).supported
        );
    }

    // ── 真机只读门禁测试（默认 ignore；无设备/无管理员权限时不运行）─────────

    /// **只读**真机验证：helper 协议在真实光驱上只发 `probe` / `read_settings`，并验证
    /// NV 进程级门禁在真机环境下拒绝 `set_pure_read`（该拒绝发生在打开设备之前）。
    ///
    /// 仅在设置 `BLUSHIFT_SCSI_TEST_DRIVE` 时打开设备（通常需要管理员权限）；
    /// 绝不发送任何写命令。手动运行：
    ///
    /// ```powershell
    /// $env:BLUSHIFT_SCSI_TEST_DRIVE = "F"
    /// cd app/src-tauri
    /// cargo test --lib real_drive_readonly_via_helper_server -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "真实光驱只读探测：设置 BLUSHIFT_SCSI_TEST_DRIVE=F 后手动 cargo test -- --ignored"]
    fn real_drive_readonly_via_helper_server() {
        let specification = match std::env::var("BLUSHIFT_SCSI_TEST_DRIVE") {
            Ok(value) if !value.trim().is_empty() => value,
            _ => {
                eprintln!("SKIP: 环境变量 BLUSHIFT_SCSI_TEST_DRIVE 未设置 → 不打开任何真实设备");
                return;
            }
        };
        let drive = crate::scsi::probe::parse_drive_letter(&specification).unwrap_or_else(|| {
            panic!("BLUSHIFT_SCSI_TEST_DRIVE={specification:?} 不是合法盘符（示例：F / F: / \\\\.\\F:）")
        });
        let config = HelperConfig::read_only();
        assert!(!config.allow_nv_write);
        let mut server_instance = HelperServer::new(RealScsiBackend::new(), config);

        // 1) 只读 probe。
        let probe = HelperRequest::probe("real-probe", drive).expect("probe request");
        let probe_response = run(&mut server_instance, &probe);
        if probe_response.ok {
            let data = response_probe(&probe_response);
            println!(
                "probe: drive={} path={} vendor={:?} model={:?} pioneer={} serial={:?}",
                data.drive,
                data.device_path,
                data.inquiry.vendor,
                data.inquiry.model,
                data.is_pioneer,
                data.serial,
            );
            assert!(data.inquiry.is_optical, "INQUIRY 必须报告光驱");
        } else {
            let error = probe_response.error.as_ref().expect("probe error");
            println!(
                "probe 失败（asInvoker 下预期 access_denied）：{:?}",
                error.code
            );
        }

        // 2) 只读 read_settings（非 Pioneer 是正常结果：not_pioneer_drive）。
        let read = HelperRequest::read_settings("real-read", drive).expect("read request");
        let read_response = run(&mut server_instance, &read);
        match read_response.data.as_ref() {
            Some(HelperData::Settings(data)) => {
                println!("read_settings: {}", data.settings.raw_hex);
                println!(
                    "  pureRead={} (raw=0x{:02X}, mode={}), quiet={}",
                    data.settings.pure_read.enabled,
                    data.settings.pure_read.enabled_raw,
                    data.settings.pure_read.mode_name,
                    data.settings.quiet_profile.name,
                );
            }
            Some(other) => panic!("read_settings 返回了非 Settings 数据：{other:?}"),
            None => println!(
                "read_settings 失败（非 Pioneer 光驱为正常结果）：{:?}",
                read_response.error.as_ref().map(|error| error.code)
            ),
        }

        // 3) NV 进程级门禁：read_only 配置下 set_pure_read 必须被拒绝且不打开设备。
        let nv_attempt =
            HelperRequest::set_pure_read("real-nv-denied", drive, PureReadMode::Perfect, true)
                .expect("nv request");
        let nv_response = run(&mut server_instance, &nv_attempt);
        assert!(!nv_response.ok, "read_only helper 不得执行 NV 写入");
        assert_eq!(error_code(&nv_response), HelperErrorCode::NvWriteDisabled);
        println!("NV 进程级门禁 OK：set_pure_read 被拒绝（未打开设备）");
    }
}
