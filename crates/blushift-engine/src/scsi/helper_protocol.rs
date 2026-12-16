//! SCSI 提权 helper 的**命名管道协议层**：DTO / 命令白名单 / 请求校验（纯数据 + 纯函数）。
//!
//! 本模块**不打开设备、不创建进程、不运行命名管道服务器**；它只定义
//! `blushift-drive-helper.exe`（管理员）与主程序（asInvoker）之间的 JSON 单行请求/响应契约，
//! 以及所有在**触碰设备之前**必须完成的校验。设备执行层见 [`super::helper`]。
//!
//! # 进程模型
//!
//! - 主程序 asInvoker，直接 SPTI 通常得到 `ERROR_ACCESS_DENIED`；
//! - 提权 `blushift-drive-helper.exe`（UAC `requireAdministrator`）通过命名管道接收
//!   **有限命令白名单**，只发 SCSI 直通（`IOCTL_SCSI_PASS_THROUGH_DIRECT`），
//!   抓轨/播放期间不持有设备句柄；
//! - helper 进程启动 flag `--allow-nv-write` 是 NV 写入的**进程级**门禁（默认关闭），
//!   与请求级 `allowNvWrite: true` 构成双重门禁（见 [`super::helper::HelperConfig`]）。
//!
//! # 请求 / 响应契约（wire JSON，UTF-8 单行，无 BOM）
//!
//! ```text
//! 请求：{"requestId":"req-1","op":"probe","drive":"F","params":{}}
//! 成功：{"requestId":"req-1","ok":true,"data":{"kind":"probe",...}}
//! 失败：{"requestId":"req-1","ok":false,"error":{"code":"invalid_drive","message":"..."}}
//! ```
//!
//! ## op 白名单（其他任何字符串 → `unknown_op` 结构化错误）
//!
//! | op | params | 设备命令 | NV 写入 | 默认超时 |
//! |---|---|---|---|---|
//! | `probe` | `{}` / `null` | INQUIRY + VPD 0x80 +（仅 Pioneer）READ BUFFER F1/F4 | 否 | 10s |
//! | `query_standard` | `{}` / `null` | INQUIRY + GET CONFIG（0x108/0x10C/0x10D）+ READ CAPACITY + READ DISC STRUCTURE 0x00 + READ(10) UDF VDS +（诊断）RDISC 0x83 | 否 | 15s |
//! | `drive_self_test` | `{}` / `null` | INQUIRY + SEND DIAGNOSTIC(6) `1D 04 00 00 00 00`（default self-test；有界 120s）+ 必要时 REQUEST SENSE(6)/轮询；不支持是正常结果（`supported=false`） | 否 | 150s |
//! | `read_settings` | `{}` / `null` | 身份门禁（光驱 + Pioneer）+ READ BUFFER F4 | 否 | 10s |
//! | `set_quiet` | `{"profile":"standard"\|"performance"\|"quiet","persist":false,"allowNvWrite":false}` | `BB 04`（transient）；`persist=true` 时为 `BB 0C`（NV） | 仅 `persist=true` | 20s |
//! | `set_pure_read` | `{"mode":"off"\|"perfect"\|"master","allowNvWrite":true}` | WRITE BUFFER `3B 01 FA`（NV）+ readback-first + 写后 F4 读回强校验 | **是** | 30s |
//!
//! ## 校验顺序（任何一步失败都不触碰设备）
//!
//! 1. 请求字节数 ≤ [`MAX_REQUEST_BYTES`]（否则 `request_too_large`）；
//! 2. JSON 合法且**无未知顶层字段**（否则 `invalid_json` / `invalid_request`）；
//! 3. `requestId` 非空、≤ [`MAX_REQUEST_ID_BYTES`]、仅 `[A-Za-z0-9-_.:/@+=]`
//!    （否则 `invalid_request`；响应无法回显时 `requestId` 为空串）；
//! 4. `op` 必须在白名单（否则 `unknown_op`）；
//! 5. `drive` 必须是**单个 A-Z 字母**（大小写归一；`F:`、`\\.\F:`、`FF`、`1`、空白、Unicode
//!    一律 `invalid_drive`）；
//! 6. 各 op 的 `params` 形状 + 未知字段（`invalid_params`）；
//! 7. NV 写入的**请求级**门禁：`set_pure_read` 必须显式 `allowNvWrite:true`；
//!    `set_quiet` 只有 `persist=true` 才要求 `allowNvWrite:true`
//!    （`persist=false` 时出现 `allowNvWrite:true` 视为矛盾 → `invalid_params`）。
//!    缺失则 `nv_write_not_allowed`；helper 进程 flag 关闭则 `nv_write_disabled`（见 `helper`）。
//!
//! # 为什么 `op` 先按字符串解析
//!
//! 若直接把 `op` 定义成 serde 枚举，未知 op 会退化成“JSON 解析失败”，客户端拿不到稳定
//! 错误码。本模块先解析 `RawRequest`（`op: String`），再人工映射到 [`HelperOp`]，
//! 因此未知 op / 非法盘符 / 非法参数都能返回**带 `requestId` 回显的结构化错误**。
//!
//! # 传输层（本模块不实现 I/O）
//!
//! 请求/响应各一条 UTF-8 JSON；帧边界由命名管道消息模式（或长度前缀）保证。
//! 客户端/服务端分别见 [`super::helper::HelperClient`] / [`super::helper::HelperServer`]；
//! 命名管道通信实现在 `helper_pipe` 模块。

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::time::Duration;

use super::pioneer::PureReadSupport;
use super::{PureReadMode, SpeedProfile};

// ─────────────────────────────────────────────────────────────────────────────
// 限制常量
// ─────────────────────────────────────────────────────────────────────────────

/// 协议版本（请求/响应都不带版本字段；握手设计见研究文档，进程内版本必须一致）。
pub const PROTOCOL_VERSION: u16 = 1;

/// 单条请求 JSON 的最大字节数（合法请求实测 < 300 字节；4 KiB 留足余量）。
pub const MAX_REQUEST_BYTES: usize = 4 * 1024;

/// 单条响应 JSON 的最大字节数（`probe`/`write` 响应含 F4 rawHex，实测 < 4 KiB）。
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// `requestId` 最大字节数（同时限制其字符集，见 [`validate_request_id`]）。
pub const MAX_REQUEST_ID_BYTES: usize = 128;

/// `probe` 请求超时（只读；空托盘也可探测）。
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// `query_standard` 请求超时（只读；INQUIRY + GET CONFIG + RDISC + READ CAPACITY）。
pub const QUERY_STANDARD_TIMEOUT: Duration = Duration::from_secs(15);
/// R135 `drive_self_test` 请求超时：必须**大于**设备侧有界超时（默认 120s），
/// 给 INQUIRY/REQUEST SENSE/传输留出余量；客户端超时代表 helper 无响应。
pub const DRIVE_SELF_TEST_TIMEOUT: Duration = Duration::from_secs(150);
/// `read_settings` 请求超时（只读）。
pub const READ_SETTINGS_TIMEOUT: Duration = Duration::from_secs(10);
/// `set_quiet` 请求超时（transient 写入 + readback 读回）。
pub const SET_QUIET_TIMEOUT: Duration = Duration::from_secs(20);
/// `set_pure_read` 请求超时（NV 写入 + readback-first + 写后读回校验）。
pub const SET_PURE_READ_TIMEOUT: Duration = Duration::from_secs(30);

// ─────────────────────────────────────────────────────────────────────────────
// op 白名单 + 已校验命令
// ─────────────────────────────────────────────────────────────────────────────

/// helper 支持的**全部**操作（白名单；wire 字符串为 snake_case）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperOp {
    /// 只读探测：INQUIRY + VPD 0x80 +（仅 Pioneer）F1/F4。
    Probe,
    /// R132 只读标准 SCSI/MMC 查询：INQUIRY + GET CONFIG + READ DISC STRUCTURE + READ CAPACITY。
    QueryStandard,
    /// R135 只读诊断：INQUIRY + SEND DIAGNOSTIC(6) default self-test（有界超时）。
    DriveSelfTest,
    /// 只读：身份门禁（光驱 + Pioneer）+ 读 F4 设置页。
    ReadSettings,
    /// Quiet/Performance：默认 transient（`BB 04`，不写 NV）；`persist=true` 才写 NV。
    SetQuiet,
    /// PureRead：`3B 01 FA` **NV 写入**（必须显式 `allowNvWrite:true` + readback 校验）。
    SetPureRead,
}

impl HelperOp {
    /// 白名单（顺序固定：错误信息/日志稳定）。
    pub const ALL: [Self; 6] = [
        Self::Probe,
        Self::QueryStandard,
        Self::DriveSelfTest,
        Self::ReadSettings,
        Self::SetQuiet,
        Self::SetPureRead,
    ];

    /// wire 字符串（与 serde 的 snake_case 一致，单测强制校验两者一致）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::QueryStandard => "query_standard",
            Self::DriveSelfTest => "drive_self_test",
            Self::ReadSettings => "read_settings",
            Self::SetQuiet => "set_quiet",
            Self::SetPureRead => "set_pure_read",
        }
    }

    /// 解析 wire 字符串（**严格**：大小写/空白/多余字符都不接受）。
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.as_str() == raw)
    }

    /// 是否只读操作（不发任何写命令，不触碰 NV）。
    pub const fn is_read_only(self) -> bool {
        matches!(
            self,
            Self::Probe | Self::QueryStandard | Self::DriveSelfTest | Self::ReadSettings
        )
    }

    /// 该操作的默认客户端超时。
    pub const fn timeout(self) -> Duration {
        match self {
            Self::Probe => PROBE_TIMEOUT,
            Self::QueryStandard => QUERY_STANDARD_TIMEOUT,
            Self::DriveSelfTest => DRIVE_SELF_TEST_TIMEOUT,
            Self::ReadSettings => READ_SETTINGS_TIMEOUT,
            Self::SetQuiet => SET_QUIET_TIMEOUT,
            Self::SetPureRead => SET_PURE_READ_TIMEOUT,
        }
    }
}

/// 通过全部校验的命令（服务端唯一可执行形态；盘符已归一为大写字母）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperCommand {
    /// 只读探测。
    Probe {
        /// 已校验的大写盘符（A-Z）。
        drive: char,
    },
    /// R132 只读标准 SCSI/MMC 查询。
    QueryStandard {
        /// 已校验的大写盘符（A-Z）。
        drive: char,
    },
    /// R135 只读 SCSI 自检（SEND DIAGNOSTIC default self-test；有界超时）。
    DriveSelfTest {
        /// 已校验的大写盘符（A-Z）。
        drive: char,
    },
    /// 只读：身份门禁 + F4 设置页。
    ReadSettings {
        /// 已校验的大写盘符（A-Z）。
        drive: char,
    },
    /// Quiet/Performance（`persist=true` 为 NV 写入）。
    SetQuiet {
        /// 已校验的大写盘符（A-Z）。
        drive: char,
        /// 目标 profile。
        profile: SpeedProfile,
        /// `true` = 持久化（`BB 0C`，写 NV）；`false` = transient（`BB 04`）。
        persist: bool,
    },
    /// PureRead NV 写入。
    SetPureRead {
        /// 已校验的大写盘符（A-Z）。
        drive: char,
        /// 目标模式。
        mode: PureReadMode,
    },
}

impl HelperCommand {
    /// 对应的 wire op。
    pub const fn op(self) -> HelperOp {
        match self {
            Self::Probe { .. } => HelperOp::Probe,
            Self::QueryStandard { .. } => HelperOp::QueryStandard,
            Self::DriveSelfTest { .. } => HelperOp::DriveSelfTest,
            Self::ReadSettings { .. } => HelperOp::ReadSettings,
            Self::SetQuiet { .. } => HelperOp::SetQuiet,
            Self::SetPureRead { .. } => HelperOp::SetPureRead,
        }
    }

    /// 已校验的大写盘符。
    pub const fn drive(self) -> char {
        match self {
            Self::Probe { drive }
            | Self::QueryStandard { drive }
            | Self::DriveSelfTest { drive }
            | Self::ReadSettings { drive }
            | Self::SetQuiet { drive, .. }
            | Self::SetPureRead { drive, .. } => drive,
        }
    }

    /// 该命令是否需要写光驱 NV（触发请求级 + 进程级双重门禁）。
    pub const fn requires_nv_write(self) -> bool {
        match self {
            Self::Probe { .. }
            | Self::QueryStandard { .. }
            | Self::DriveSelfTest { .. }
            | Self::ReadSettings { .. } => false,
            Self::SetQuiet { persist, .. } => persist,
            Self::SetPureRead { .. } => true,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 结构化错误
// ─────────────────────────────────────────────────────────────────────────────

/// 稳定错误码（wire 字符串 snake_case；客户端/UI 可据此分流处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperErrorCode {
    /// 请求 JSON 语法错误 / 截断 / 非 UTF-8。
    InvalidJson,
    /// 请求超过 [`MAX_REQUEST_BYTES`]。
    RequestTooLarge,
    /// 请求合法 JSON 但形状非法（缺字段、未知顶层字段、类型错误）。
    InvalidRequest,
    /// 未知 op（不在白名单）。
    UnknownOp,
    /// 盘符非法（不是单个 A-Z 字母）。
    InvalidDrive,
    /// params 缺失/未知字段/类型错误/参数矛盾。
    InvalidParams,
    /// NV 操作没有显式 `allowNvWrite: true`（请求级门禁拒绝）。
    NvWriteNotAllowed,
    /// helper 进程未以 `--allow-nv-write` 启动（进程级门禁拒绝）。
    NvWriteDisabled,
    /// INQUIRY 报告目标不是光驱。
    NotOpticalDrive,
    /// 目标是光驱但不是 Pioneer（厂商写命令前门禁拒绝）。
    NotPioneerDrive,
    /// 打开设备被拒绝（`ERROR_ACCESS_DENIED`；需要管理员权限的 helper）。
    AccessDenied,
    /// 设备未就绪（无此盘符/无设备/介质更换/设备移除）。
    DeviceNotReady,
    /// 设备被占用（`ERROR_SHARING_VIOLATION`）。
    DeviceBusy,
    /// 设备不支持 SCSI 直通（`ERROR_INVALID_FUNCTION` / `ERROR_NOT_SUPPORTED`）。
    InvalidFunction,
    /// 其它 Win32 I/O 错误。
    IoError,
    /// SCSI 命令返回非 0 状态（Sense 详情在 `detail`）。
    BadStatus,
    /// 短传输（设备返回数据不足）。
    ShortTransfer,
    /// 写后读回校验不匹配（固件静默忽略/改写；`set_pure_read` 常见于不支持机型）。
    ReadbackMismatch,
    /// 光驱不支持 PureRead（F4 字段未初始化/非规范；**写前门禁拒绝，零写 CDB**）。
    PureReadUnsupported,
    /// 客户端请求超时（传输层）。
    Timeout,
    /// 传输层其它错误（管道断开/协议帧错误）。
    TransportError,
    /// helper 内部错误（分配失败、响应编码失败等）。
    Internal,
    /// 响应超过 [`MAX_RESPONSE_BYTES`]（编码失败时的兜底错误码）。
    ResponseTooLarge,
}

impl HelperErrorCode {
    /// wire 字符串（与 serde snake_case 一致，单测强制校验）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "invalid_json",
            Self::RequestTooLarge => "request_too_large",
            Self::InvalidRequest => "invalid_request",
            Self::UnknownOp => "unknown_op",
            Self::InvalidDrive => "invalid_drive",
            Self::InvalidParams => "invalid_params",
            Self::NvWriteNotAllowed => "nv_write_not_allowed",
            Self::NvWriteDisabled => "nv_write_disabled",
            Self::NotOpticalDrive => "not_optical_drive",
            Self::NotPioneerDrive => "not_pioneer_drive",
            Self::AccessDenied => "access_denied",
            Self::DeviceNotReady => "device_not_ready",
            Self::DeviceBusy => "device_busy",
            Self::InvalidFunction => "invalid_function",
            Self::IoError => "io_error",
            Self::BadStatus => "bad_status",
            Self::ShortTransfer => "short_transfer",
            Self::ReadbackMismatch => "readback_mismatch",
            Self::PureReadUnsupported => "pure_read_unsupported",
            Self::Timeout => "timeout",
            Self::TransportError => "transport_error",
            Self::Internal => "internal",
            Self::ResponseTooLarge => "response_too_large",
        }
    }
}

/// 结构化错误体（响应 `error` 字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperErrorInfo {
    /// 稳定错误码。
    pub code: HelperErrorCode,
    /// 中文可读原因（可直接展示给用户）。
    pub message: String,
    /// 诊断详情（Sense 字节、Win32 错误码等；可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl HelperErrorInfo {
    /// 构造结构化错误。
    pub fn new(code: HelperErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// 附加诊断详情。
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

impl fmt::Display for HelperErrorInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.detail {
            Some(detail) => write!(formatter, "{}（{detail}）", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for HelperErrorInfo {}

// ─────────────────────────────────────────────────────────────────────────────
// 请求 DTO（客户端构造；字段私有 → 只能经构造器产生合法请求）
// ─────────────────────────────────────────────────────────────────────────────

/// 客户端请求 DTO（序列化即 wire 请求；构造器已校验 `requestId`/盘符）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperRequest {
    request_id: String,
    op: HelperOp,
    drive: String,
    params: Value,
}

impl HelperRequest {
    /// `probe`（只读；params `{}`）。
    pub fn probe(request_id: impl Into<String>, drive: char) -> Result<Self, HelperErrorInfo> {
        Self::new(request_id, HelperOp::Probe, drive, json!({}))
    }

    /// `query_standard`（R132 只读；params `{}`）。
    pub fn query_standard(
        request_id: impl Into<String>,
        drive: char,
    ) -> Result<Self, HelperErrorInfo> {
        Self::new(request_id, HelperOp::QueryStandard, drive, json!({}))
    }

    /// `drive_self_test`（R135 只读诊断；params `{}`）。
    pub fn drive_self_test(
        request_id: impl Into<String>,
        drive: char,
    ) -> Result<Self, HelperErrorInfo> {
        Self::new(request_id, HelperOp::DriveSelfTest, drive, json!({}))
    }

    /// `read_settings`（只读；params `{}`）。
    pub fn read_settings(
        request_id: impl Into<String>,
        drive: char,
    ) -> Result<Self, HelperErrorInfo> {
        Self::new(request_id, HelperOp::ReadSettings, drive, json!({}))
    }

    /// `set_quiet`：`persist=false` 默认 transient（不写 NV）；`persist=true` 需 `allow_nv_write`。
    pub fn set_quiet(
        request_id: impl Into<String>,
        drive: char,
        profile: SpeedProfile,
        persist: bool,
        allow_nv_write: bool,
    ) -> Result<Self, HelperErrorInfo> {
        let params = json!({
            "profile": profile_token(profile),
            "persist": persist,
            "allowNvWrite": allow_nv_write,
        });
        Self::new(request_id, HelperOp::SetQuiet, drive, params)
    }

    /// `set_pure_read`（**NV 写入**；必须传 `allow_nv_write=true` 才能通过服务端门禁）。
    pub fn set_pure_read(
        request_id: impl Into<String>,
        drive: char,
        mode: PureReadMode,
        allow_nv_write: bool,
    ) -> Result<Self, HelperErrorInfo> {
        let params = json!({
            "mode": pure_read_mode_token(mode),
            "allowNvWrite": allow_nv_write,
        });
        Self::new(request_id, HelperOp::SetPureRead, drive, params)
    }

    fn new(
        request_id: impl Into<String>,
        op: HelperOp,
        drive: char,
        params: Value,
    ) -> Result<Self, HelperErrorInfo> {
        let request_id = request_id.into();
        validate_request_id(&request_id)?;
        let drive = normalize_drive_char(drive)?;
        Ok(Self {
            request_id,
            op,
            drive: drive.to_string(),
            params,
        })
    }

    /// 请求 id（响应必须原样回显）。
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// 操作（白名单）。
    pub fn op(&self) -> HelperOp {
        self.op
    }

    /// 盘符（已归一为大写字母字符串）。
    pub fn drive(&self) -> &str {
        &self.drive
    }

    /// params 原文（诊断用；服务端会重新做严格校验，客户端值不受信）。
    pub fn params(&self) -> &Value {
        &self.params
    }

    /// 序列化为 wire JSON 字节（校验 id + 大小上限）。
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        validate_request_id(&self.request_id).map_err(|error| ProtocolError::InvalidRequestId {
            message: error.message,
        })?;
        let bytes = serde_json::to_vec(self).map_err(|error| ProtocolError::InvalidJson {
            message: error.to_string(),
        })?;
        if bytes.len() > MAX_REQUEST_BYTES {
            return Err(ProtocolError::RequestTooLarge {
                max: MAX_REQUEST_BYTES,
                actual: bytes.len(),
            });
        }
        Ok(bytes)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 服务端解码（严格校验；失败返回可直接回给客户端的结构化错误）
// ─────────────────────────────────────────────────────────────────────────────

/// 通过全部校验的请求（服务端执行入口输入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRequest {
    /// 请求 id（响应原样回显）。
    pub request_id: String,
    /// 已校验命令。
    pub command: HelperCommand,
}

impl DecodedRequest {
    /// 操作。
    pub fn op(&self) -> HelperOp {
        self.command.op()
    }

    /// 已校验的大写盘符。
    pub fn drive(&self) -> char {
        self.command.drive()
    }
}

/// 请求解码失败（**始终**携带可回显的 `requestId`；unsafe 无法解析时为空串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestDecodeError {
    /// 可回显的 requestId（无法解析/非法时为空串，客户端应以空串表示“不知道”）。
    pub request_id: String,
    /// 结构化错误。
    pub error: HelperErrorInfo,
}

impl RequestDecodeError {
    fn new(
        request_id: impl Into<String>,
        code: HelperErrorCode,
        message: impl Into<String>,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            error: HelperErrorInfo::new(code, message),
        }
    }
}

impl fmt::Display for RequestDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{:?}] {}", self.error.code, self.error)
    }
}

impl std::error::Error for RequestDecodeError {}

/// 解码并校验一条 wire 请求（尺寸 → JSON → id → op → 盘符 → params → NV 请求级门禁）。
///
/// 纯函数：不打开设备、不访问文件/网络；返回的 [`DecodedRequest`] 可安全交给执行层。
pub fn decode_request(wire: &[u8]) -> Result<DecodedRequest, RequestDecodeError> {
    if wire.len() > MAX_REQUEST_BYTES {
        return Err(RequestDecodeError::new(
            "",
            HelperErrorCode::RequestTooLarge,
            format!("请求 {} 字节超过上限 {MAX_REQUEST_BYTES} 字节", wire.len()),
        ));
    }

    // 语法/形状错误时也尽量回显合法 requestId（便于客户端匹配在途请求）。
    let echoed_id = peek_request_id(wire).unwrap_or_default();
    let raw: RawRequest = match serde_json::from_slice(wire) {
        Ok(raw) => raw,
        Err(error) => {
            let code = if error.is_syntax() || error.is_eof() {
                HelperErrorCode::InvalidJson
            } else {
                HelperErrorCode::InvalidRequest
            };
            return Err(RequestDecodeError::new(
                echoed_id,
                code,
                format!("请求 JSON 解析失败：{error}"),
            ));
        }
    };

    let request_id = match raw.request_id {
        Some(request_id) => {
            validate_request_id(&request_id)
                .map_err(|error| RequestDecodeError::new(echoed_id, error.code, error.message))?;
            request_id
        }
        None => {
            return Err(RequestDecodeError::new(
                echoed_id,
                HelperErrorCode::InvalidRequest,
                "缺少 requestId 字段",
            ));
        }
    };

    let op = match raw.op.as_deref() {
        Some(raw_op) => HelperOp::parse(raw_op).ok_or_else(|| {
            RequestDecodeError::new(
                request_id.clone(),
                HelperErrorCode::UnknownOp,
                format!(
                    "未知 op {raw_op:?}；允许：{}",
                    HelperOp::ALL
                        .iter()
                        .map(|op| op.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
        })?,
        None => {
            return Err(RequestDecodeError::new(
                request_id,
                HelperErrorCode::InvalidRequest,
                "缺少 op 字段",
            ));
        }
    };

    let drive = match raw.drive.as_deref() {
        Some(raw_drive) => validate_drive(raw_drive).map_err(|error| {
            RequestDecodeError::new(request_id.clone(), error.code, error.message)
        })?,
        None => {
            return Err(RequestDecodeError::new(
                request_id,
                HelperErrorCode::InvalidRequest,
                "缺少 drive 字段",
            ));
        }
    };

    let command = decode_command(op, drive, raw.params)
        .map_err(|error| RequestDecodeError::new(request_id.clone(), error.code, error.message))?;
    Ok(DecodedRequest {
        request_id,
        command,
    })
}

/// 请求信封（严格：未知顶层字段直接拒绝；`Option` 用于产生“缺字段”结构化错误）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawRequest {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    drive: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

fn decode_command(
    op: HelperOp,
    drive: char,
    params: Option<Value>,
) -> Result<HelperCommand, HelperErrorInfo> {
    match op {
        HelperOp::Probe => {
            expect_no_params(&params, op)?;
            Ok(HelperCommand::Probe { drive })
        }
        HelperOp::QueryStandard => {
            expect_no_params(&params, op)?;
            Ok(HelperCommand::QueryStandard { drive })
        }
        HelperOp::DriveSelfTest => {
            expect_no_params(&params, op)?;
            Ok(HelperCommand::DriveSelfTest { drive })
        }
        HelperOp::ReadSettings => {
            expect_no_params(&params, op)?;
            Ok(HelperCommand::ReadSettings { drive })
        }
        HelperOp::SetQuiet => {
            let quiet: QuietParams = parse_params(&params, op)?;
            let profile = parse_profile_token(&quiet.profile).ok_or_else(|| {
                HelperErrorInfo::new(
                    HelperErrorCode::InvalidParams,
                    format!(
                        "非法 profile {:?}；允许：standard / performance / quiet",
                        quiet.profile
                    ),
                )
            })?;
            if quiet.persist && !quiet.allow_nv_write {
                return Err(nv_write_not_allowed(
                    "set_quiet(persist=true) 会写入光驱 NV，必须显式 allowNvWrite: true",
                ));
            }
            if !quiet.persist && quiet.allow_nv_write {
                return Err(HelperErrorInfo::new(
                    HelperErrorCode::InvalidParams,
                    "set_quiet(persist=false) 是 transient 写入（不写 NV），\
                     不允许同时传 allowNvWrite: true；若想持久化请显式传 persist: true",
                ));
            }
            Ok(HelperCommand::SetQuiet {
                drive,
                profile,
                persist: quiet.persist,
            })
        }
        HelperOp::SetPureRead => {
            let pure_read: PureReadParams = parse_params(&params, op)?;
            let mode = parse_pure_read_mode_token(&pure_read.mode).ok_or_else(|| {
                HelperErrorInfo::new(
                    HelperErrorCode::InvalidParams,
                    format!(
                        "非法 mode {:?}；允许：off / perfect / master",
                        pure_read.mode
                    ),
                )
            })?;
            if !pure_read.allow_nv_write {
                return Err(nv_write_not_allowed(
                    "set_pure_read 会立即写入光驱非易失配置（NV），必须显式 allowNvWrite: true",
                ));
            }
            Ok(HelperCommand::SetPureRead { drive, mode })
        }
    }
}

/// `probe` / `read_settings`：params 必须省略、`null` 或空对象。
fn expect_no_params(params: &Option<Value>, op: HelperOp) -> Result<(), HelperErrorInfo> {
    match params {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(map)) if map.is_empty() => Ok(()),
        _ => Err(HelperErrorInfo::new(
            HelperErrorCode::InvalidParams,
            format!(
                "{} 不接受参数；params 必须省略、null 或空对象 {{}}",
                op.as_str()
            ),
        )),
    }
}

/// 把非空 params 对象反序列化为严格结构（未知字段 → `invalid_params`）。
fn parse_params<T: DeserializeOwned>(
    params: &Option<Value>,
    op: HelperOp,
) -> Result<T, HelperErrorInfo> {
    let object = match params {
        Some(Value::Object(map)) if !map.is_empty() => map.clone(),
        Some(Value::Null) | None => {
            return Err(HelperErrorInfo::new(
                HelperErrorCode::InvalidParams,
                format!("{} 缺少 params 对象", op.as_str()),
            ));
        }
        Some(Value::Object(_)) => {
            return Err(HelperErrorInfo::new(
                HelperErrorCode::InvalidParams,
                format!("{} 的 params 为空对象，缺少必填字段", op.as_str()),
            ));
        }
        Some(_) => {
            return Err(HelperErrorInfo::new(
                HelperErrorCode::InvalidParams,
                format!("{} 的 params 必须是 JSON 对象", op.as_str()),
            ));
        }
    };
    serde_json::from_value(Value::Object(object)).map_err(|error| {
        HelperErrorInfo::new(
            HelperErrorCode::InvalidParams,
            format!("{} 的 params 非法：{error}", op.as_str()),
        )
    })
}

/// `set_quiet` 的 params（严格：未知字段拒绝）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuietParams {
    /// `standard` / `performance` / `quiet`（小写，严格匹配）。
    profile: String,
    /// 是否持久化（默认 `false` = transient，不写 NV）。
    #[serde(default)]
    persist: bool,
    /// 请求级 NV 写入许可（`persist=true` 时必须显式 `true`）。
    #[serde(default)]
    allow_nv_write: bool,
}

/// `set_pure_read` 的 params（严格：未知字段拒绝）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PureReadParams {
    /// `off` / `perfect` / `master`（小写，严格匹配）。
    mode: String,
    /// 请求级 NV 写入许可（**必须**显式 `true`）。
    #[serde(default)]
    allow_nv_write: bool,
}

fn nv_write_not_allowed(message: &'static str) -> HelperErrorInfo {
    HelperErrorInfo::new(HelperErrorCode::NvWriteNotAllowed, message)
}

/// 从任意 JSON 中提取**合法**的 `requestId` 用于错误回显；非法/缺失返回 `None`。
fn peek_request_id(wire: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Peek {
        #[serde(default, rename = "requestId")]
        request_id: Option<String>,
    }
    let peek: Peek = serde_json::from_slice(wire).ok()?;
    let request_id = peek.request_id?;
    validate_request_id(&request_id).ok()?;
    Some(request_id)
}

// ─────────────────────────────────────────────────────────────────────────────
// 盘符 / 请求 id / 枚举 token 校验（全部纯函数）
// ─────────────────────────────────────────────────────────────────────────────

/// 校验并归一化盘符/槽位：`raw` 必须**恰好**是一个字符。
///
/// helper 协议是 Windows 风格的跨平台 wire 契约：ASCII 字母统一归一为大写
/// （Linux 生产环境不使用 helper，而是进程内 `SG_IO`）；Linux 额外接受数字槽位
/// `'0'..='9'`（`sr0..sr9`）。
///
/// 刻意**不**接受 `F:`、`\\.\F:`、`FF`、前导/尾随空白、Unicode——helper 只接受
/// 裸盘符/槽位，设备路径由 helper 侧自行拼接（避免把任意路径塞进 `CreateFileW`）。
pub fn validate_drive(raw: &str) -> Result<char, HelperErrorInfo> {
    let mut characters = raw.chars();
    let Some(drive) = characters.next() else {
        return Err(HelperErrorInfo::new(
            HelperErrorCode::InvalidDrive,
            "drive 为空；必须是单个盘符/槽位字符（如 \"F\" / \"0\"）",
        ));
    };
    if characters.next().is_some() {
        return Err(HelperErrorInfo::new(
            HelperErrorCode::InvalidDrive,
            format!("drive {raw:?} 非法；必须是**单个**盘符/槽位字符（不接受 F: / \\\\.\\F: / FF）"),
        ));
    }
    if drive.is_ascii_alphabetic() {
        return Ok(drive.to_ascii_uppercase());
    }
    #[cfg(target_os = "linux")]
    if drive.is_ascii_digit() {
        return Ok(drive);
    }
    Err(HelperErrorInfo::new(
        HelperErrorCode::InvalidDrive,
        format!("drive {raw:?} 非法；只接受 A-Z 字母或 Linux 数字槽位"),
    ))
}

/// 校验请求 id：非空、≤ [`MAX_REQUEST_ID_BYTES`]、仅 `[A-Za-z0-9-_.:/@+=]`。
///
/// 限制字符集是为了防止日志注入/控制字符进入响应回显；id 只用于匹配在途请求。
pub fn validate_request_id(request_id: &str) -> Result<(), HelperErrorInfo> {
    if request_id.is_empty() {
        return Err(HelperErrorInfo::new(
            HelperErrorCode::InvalidRequest,
            "requestId 不能为空",
        ));
    }
    if request_id.len() > MAX_REQUEST_ID_BYTES {
        return Err(HelperErrorInfo::new(
            HelperErrorCode::InvalidRequest,
            format!(
                "requestId 长度 {} 字节超过上限 {MAX_REQUEST_ID_BYTES} 字节",
                request_id.len()
            ),
        ));
    }
    if !request_id.bytes().all(is_request_id_byte) {
        return Err(HelperErrorInfo::new(
            HelperErrorCode::InvalidRequest,
            "requestId 只允许 ASCII 字母/数字与 - _ . : / @ + =（不允许空白/控制字符/Unicode）",
        ));
    }
    Ok(())
}

fn is_request_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/' | b'@' | b'+' | b'=')
}

fn normalize_drive_char(drive: char) -> Result<char, HelperErrorInfo> {
    if drive.is_ascii_alphabetic() {
        return Ok(drive.to_ascii_uppercase());
    }
    #[cfg(target_os = "linux")]
    if drive.is_ascii_digit() {
        return Ok(drive);
    }
    Err(HelperErrorInfo::new(
        HelperErrorCode::InvalidDrive,
        format!("非法光驱盘符/槽位 {drive:?}（只接受 A-Z 字母或 Linux 数字槽位）"),
    ))
}

/// Quiet/Performance profile → wire 字符串（小写，稳定契约）。
pub const fn profile_token(profile: SpeedProfile) -> &'static str {
    match profile {
        SpeedProfile::Standard => "standard",
        SpeedProfile::Performance => "performance",
        SpeedProfile::Quiet => "quiet",
    }
}

/// wire 字符串 → Quiet/Performance profile（严格小写）。
pub fn parse_profile_token(raw: &str) -> Option<SpeedProfile> {
    match raw {
        "standard" => Some(SpeedProfile::Standard),
        "performance" => Some(SpeedProfile::Performance),
        "quiet" => Some(SpeedProfile::Quiet),
        _ => None,
    }
}

/// PureRead 模式 → wire 字符串（小写，稳定契约）。
pub const fn pure_read_mode_token(mode: PureReadMode) -> &'static str {
    match mode {
        PureReadMode::Off => "off",
        PureReadMode::Perfect => "perfect",
        PureReadMode::Master => "master",
    }
}

/// wire 字符串 → PureRead 模式（严格小写）。
pub fn parse_pure_read_mode_token(raw: &str) -> Option<PureReadMode> {
    match raw {
        "off" => Some(PureReadMode::Off),
        "perfect" => Some(PureReadMode::Perfect),
        "master" => Some(PureReadMode::Master),
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 响应 DTO
// ─────────────────────────────────────────────────────────────────────────────

/// helper 响应（wire 形如 `{requestId, ok, data?, error?}`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperResponse {
    /// 原样回显的 requestId（无法解析请求时为空串）。
    pub request_id: String,
    /// 成功标志。
    pub ok: bool,
    /// 成功时的数据（`ok=true` 必有、`ok=false` 必无）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<HelperData>,
    /// 失败时的结构化错误（`ok=false` 必有、`ok=true` 必无）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<HelperErrorInfo>,
}

impl HelperResponse {
    /// 成功响应。
    pub fn success(request_id: impl Into<String>, data: HelperData) -> Self {
        Self {
            request_id: request_id.into(),
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    /// 失败响应。
    pub fn error(request_id: impl Into<String>, error: HelperErrorInfo) -> Self {
        Self {
            request_id: request_id.into(),
            ok: false,
            data: None,
            error: Some(error),
        }
    }

    /// 校验 `ok`/`data`/`error` 的一致性（客户端解析后必做，服务端编码前也做）。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match (self.ok, &self.data, &self.error) {
            (true, Some(_), None) | (false, None, Some(_)) => Ok(()),
            _ => Err(ProtocolError::Malformed {
                message: format!(
                    "响应 ok/data/error 不一致：ok={} data={} error={}",
                    self.ok,
                    self.data.is_some(),
                    self.error.is_some()
                ),
            }),
        }
    }

    /// 序列化为 wire JSON 字节（校验一致性 + 大小上限）。
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|error| ProtocolError::InvalidJson {
            message: error.to_string(),
        })?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(ProtocolError::ResponseTooLarge {
                max: MAX_RESPONSE_BYTES,
                actual: bytes.len(),
            });
        }
        Ok(bytes)
    }
}

/// 解码一条 wire 响应（尺寸 → JSON → 一致性）。
pub fn decode_response(wire: &[u8]) -> Result<HelperResponse, ProtocolError> {
    if wire.len() > MAX_RESPONSE_BYTES {
        return Err(ProtocolError::ResponseTooLarge {
            max: MAX_RESPONSE_BYTES,
            actual: wire.len(),
        });
    }
    let response: HelperResponse = serde_json::from_slice(wire).map_err(|error| {
        if error.is_syntax() || error.is_eof() {
            ProtocolError::InvalidJson {
                message: error.to_string(),
            }
        } else {
            ProtocolError::Malformed {
                message: error.to_string(),
            }
        }
    })?;
    response.validate()?;
    Ok(response)
}

/// 响应 `data`（带 `kind` 标签，避免不同 op 的数据结构歧义）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HelperData {
    /// `probe` 结果（只读探测）。
    Probe(ProbeData),
    /// `query_standard` 结果（R132 标准 SCSI/MMC 只读查询：驱动/盘片/UDF 详情）。
    Standard(super::standard::StandardScsiInfo),
    /// `drive_self_test` 结果（R135 SCSI 自检：supported/status/sense/elapsed/raw）。
    SelfTest(super::drive_self_test::DriveSelfTestInfo),
    /// `read_settings` 结果（只读）。
    Settings(SettingsData),
    /// `set_quiet` / `set_pure_read` 结果（含写入前后设置与 readback 状态）。
    Write(WriteData),
}

/// `probe` 数据：INQUIRY + 可选 VPD 0x80 + 可选 Pioneer F1/F4（非 Pioneer 时后两者为 `null`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeData {
    /// 归一化大写盘符（单个字母）。
    pub drive: String,
    /// 设备路径（`\\.\F:`；helper 侧拼接，客户端不应自行拼设备路径）。
    pub device_path: String,
    /// 是否 Pioneer（决定 `capability`/`settings` 是否有值）。
    pub is_pioneer: bool,
    /// 标准序列号（VPD 0x80 → F1 回退；都没有为 `null`）。
    pub serial: Option<String>,
    /// INQUIRY 数据（所有光驱都有）。
    pub inquiry: InquiryView,
    /// F1 身份页（仅 Pioneer）。
    pub capability: Option<CapabilityView>,
    /// F4 设置页（仅 Pioneer）。
    pub settings: Option<SettingsView>,
}

/// INQUIRY 数据视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InquiryView {
    /// INQUIRY[0] 低 5 位（0x05 = 光驱）。
    pub peripheral: u8,
    /// 厂商 ID（8 字节字段，已 trim）。
    pub vendor: String,
    /// 型号（16 字节字段，保留制造商内嵌空格）。
    pub model: String,
    /// 固件版本（4 字节字段）。
    pub revision: String,
    /// 展示名（`vendor model revision`）。
    pub display_name: String,
    /// INQUIRY[36..] 厂商自定义区（已 trim；**不是序列号**）。
    pub vendor_specific: Option<String>,
    /// 是否报告为光驱（外设类型 0x05）。
    pub is_optical: bool,
    /// vendor 是否为 PIONEER。
    pub is_pioneer: bool,
}

/// F1 身份页视图（**不是能力页**）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityView {
    /// F1[0..16]：驱动器序列号。
    pub serial: String,
    /// F1[16..24]：平台码（如 `SAT 8801`）。
    pub platform: String,
    /// F1[24..32]：内核/固件 ID。
    pub kernel_id: String,
    /// F1[32..40]：主固件 ID。
    pub firmware_id: String,
    /// F1[40..44]：版本/型号组。
    pub version: String,
    /// 平台码是否形如 `SAT xxxx`（Pioneer SATA 平台启发式）。
    pub is_pioneer_platform: bool,
}

/// F4 设置页视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    /// F4[0]：speed limit 标志（实测 0xFF = 不限制）。
    pub speed_limit_flag: u8,
    /// F4 原始 256 字节的十六进制（大写、无分隔；写 NV 前的恢复点备份）。
    pub raw_hex: String,
    /// PureRead 字段。
    pub pure_read: PureReadView,
    /// R129：PureRead 能力判定（由 F4 字段纯派生，与写前门禁同一判定）。
    ///
    /// `#[serde(default)]` 只用于兼容“升级瞬间仍连着的旧 helper”响应缺失该字段：
    /// 默认按**不支持**保守处理（UI 禁用 NV 控件、app 预检拒绝），绝不默认放行写 NV。
    #[serde(default)]
    pub capability: PureReadCapabilityView,
    /// Quiet/Performance profile 字段。
    pub quiet_profile: QuietProfileView,
}

/// R129：PureRead 能力视图（**由 F4 字段纯派生**；helper 的 `read_settings`/`probe`
/// 响应与主程序 DTO 都携带，UI 据此显示“支持/不支持 + 原因”并禁用 NV 控件）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PureReadCapabilityView {
    /// 是否支持 PureRead（= 模式已知且使能字节规范）。
    pub supported: bool,
    /// 稳定原因码：`SUPPORTED` / `PURE_READ_UNSUPPORTED`。
    pub reason_code: String,
    /// 中文原因（可直接展示）。
    pub reason: String,
    /// 模式字段是否已初始化（`0xFFFF` → false）。
    pub initialized: bool,
    /// 模式字段是否为已知三种值之一。
    pub mode_known: bool,
    /// F4[4] 原始使能字节。
    pub enabled_raw: u8,
    /// F4[5..7] 模式原始值。
    pub mode_value: u16,
}

impl PureReadCapabilityView {
    /// 缺失 capability 字段时的保守默认：**不支持**（绝不默认放行 NV 写入）。
    fn conservative_default() -> Self {
        Self {
            supported: false,
            reason_code: "PURE_READ_UNSUPPORTED".to_string(),
            reason: "驱动模式助手未返回 PureRead 能力字段：按不支持保守处理（请重启驱动模式助手）"
                .to_string(),
            initialized: false,
            mode_known: false,
            enabled_raw: 0xFF,
            mode_value: 0xFFFF,
        }
    }

    /// 由写前门禁的同一判定 [`PureReadSupport`] 构造（保证 UI 与设备门禁同源）。
    pub fn from_support(support: &PureReadSupport) -> Self {
        Self {
            supported: support.supported,
            reason_code: support.status_code().to_string(),
            reason: support.reason.clone(),
            initialized: support.initialized,
            mode_known: support.mode_known,
            enabled_raw: support.enabled_raw,
            mode_value: support.mode_value(),
        }
    }

    /// 一行摘要（日志/错误 detail）。
    pub fn summary(&self) -> String {
        format!(
            "capability: supported={} reason_code={} mode=0x{:04X} enabled_raw=0x{:02X} \
             initialized={} ({})",
            self.supported,
            self.reason_code,
            self.mode_value,
            self.enabled_raw,
            self.initialized,
            self.reason,
        )
    }
}

impl Default for PureReadCapabilityView {
    /// serde 缺字段时的保守默认：不支持（见 [`PureReadCapabilityView::conservative_default`]）。
    fn default() -> Self {
        Self::conservative_default()
    }
}

/// F4 的 PureRead 字段视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PureReadView {
    /// 是否启用（严格等于 F4[4] == 0x01；未初始化 0xFF → false）。
    pub enabled: bool,
    /// F4[4] 原始字节（保留 0x00/0x01/0xFF 的区分）。
    pub enabled_raw: u8,
    /// F4[5..7] 模式原始值（`0x01FE`=Perfect / `0x4008`=Master / `0x2000`=Off）。
    pub mode_value: u16,
    /// 模式名（`Perfect` / `Master` / `Off` / `Unknown`）。
    pub mode_name: String,
    /// 模式字段是否已被固件初始化（`0xFFFF` → false）。
    pub initialized: bool,
}

/// F4 的 Quiet/Performance profile 视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuietProfileView {
    /// F4[2] 原始值（0=Standard / 1=Performance / 2=Quiet）。
    pub value: u8,
    /// profile 名称（`Standard` / `Performance` / `Quiet` / `Unknown`）。
    pub name: String,
}

/// `read_settings` 数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsData {
    /// 归一化大写盘符（单个字母）。
    pub drive: String,
    /// 当前 F4 设置。
    pub settings: SettingsView,
}

/// `set_quiet` / `set_pure_read` 数据（写入前后设置 + readback 状态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteData {
    /// 归一化大写盘符（单个字母）。
    pub drive: String,
    /// 被执行的操作。
    pub op: HelperOp,
    /// 本次是否真的发出了写命令（`false` = readback-first 命中，零写入）。
    pub wrote: bool,
    /// 是否 NV 持久化写入（`set_pure_read` 恒为 `true`；`set_quiet` 取决于 `persist`）。
    pub nv: bool,
    /// 写后（或零写入时的现状）是否已通过 F4 读回强校验（`true` 表示 readback 验证通过）。
    pub readback_verified: bool,
    /// 写入前 F4（恢复点；`wrote=false` 时等于当前设置）。
    pub before: SettingsView,
    /// 写入后（+校验通过）的 F4；`wrote=false` 时等于 `before`。
    pub after: SettingsView,
}

// ─────────────────────────────────────────────────────────────────────────────
// 协议错误（客户端/服务端本地错误，不是 helper 业务错误）
// ─────────────────────────────────────────────────────────────────────────────

/// 编码/解码本地协议错误（进不了 [`HelperErrorInfo`] 的情形：请求/响应本身不合法）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// 请求 id 非法（编码前校验）。
    InvalidRequestId {
        /// 人类可读原因。
        message: String,
    },
    /// 请求超过 [`MAX_REQUEST_BYTES`]。
    RequestTooLarge {
        /// 上限。
        max: usize,
        /// 实际字节数。
        actual: usize,
    },
    /// 响应超过 [`MAX_RESPONSE_BYTES`]。
    ResponseTooLarge {
        /// 上限。
        max: usize,
        /// 实际字节数。
        actual: usize,
    },
    /// JSON 语法错误。
    InvalidJson {
        /// serde 错误文本。
        message: String,
    },
    /// JSON 合法但结构/一致性不合法。
    Malformed {
        /// 人类可读原因。
        message: String,
    },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequestId { message } => {
                write!(formatter, "请求 requestId 非法：{message}")
            }
            Self::RequestTooLarge { max, actual } => {
                write!(formatter, "请求 {actual} 字节超过上限 {max} 字节")
            }
            Self::ResponseTooLarge { max, actual } => {
                write!(formatter, "响应 {actual} 字节超过上限 {max} 字节")
            }
            Self::InvalidJson { message } => write!(formatter, "JSON 语法错误：{message}"),
            Self::Malformed { message } => write!(formatter, "协议消息结构非法：{message}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（全部离线：只测纯函数/DTO，不打开设备、不建进程、不联网）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn error_code_of(decode: Result<DecodedRequest, RequestDecodeError>) -> HelperErrorCode {
        decode.expect_err("期望解码失败").error.code
    }

    fn decode_json(json_text: &str) -> Result<DecodedRequest, RequestDecodeError> {
        decode_request(json_text.as_bytes())
    }

    // ── op 白名单 ─────────────────────────────────────────────────────────

    #[test]
    fn op_whitelist_parse_and_wire_strings_are_stable() {
        assert_eq!(HelperOp::ALL.len(), 6);
        for op in HelperOp::ALL {
            assert_eq!(HelperOp::parse(op.as_str()), Some(op));
            let wire = serde_json::to_value(op).expect("op serde");
            assert_eq!(wire, Value::String(op.as_str().to_string()));
        }
        let mut expected = [
            "probe",
            "query_standard",
            "drive_self_test",
            "read_settings",
            "set_quiet",
            "set_pure_read",
        ];
        let mut actual: Vec<&str> = HelperOp::ALL.iter().map(|op| op.as_str()).collect();
        assert_eq!(actual, expected);
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        // 严格匹配：大小写/空白/相似字符串都不接受。
        for raw in [
            "",
            " ",
            "PROBE",
            "Probe",
            " probe",
            "probe ",
            "set_voltage",
            "set_quiet ",
            "readsettings",
            "set_pure_read_hack",
            "DriveSelfTest",
            "drive_self_test ",
        ] {
            assert_eq!(HelperOp::parse(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn op_characteristics_match_security_policy() {
        assert!(HelperOp::Probe.is_read_only());
        assert!(HelperOp::QueryStandard.is_read_only());
        assert!(HelperOp::DriveSelfTest.is_read_only());
        assert!(HelperOp::ReadSettings.is_read_only());
        assert!(!HelperOp::SetQuiet.is_read_only());
        assert!(!HelperOp::SetPureRead.is_read_only());
        // 超时单调：只读最短，NV 写入最长；自检比标准查询长但小于 NV 写入。
        assert!(HelperOp::Probe.timeout() <= HelperOp::SetPureRead.timeout());
        assert_eq!(HelperOp::Probe.timeout(), PROBE_TIMEOUT);
        assert_eq!(HelperOp::QueryStandard.timeout(), QUERY_STANDARD_TIMEOUT);
        assert_eq!(
            HelperOp::DriveSelfTest.timeout(),
            DRIVE_SELF_TEST_TIMEOUT
        );
        assert!(DRIVE_SELF_TEST_TIMEOUT > crate::scsi::drive_self_test::SelfTestOptions::default().timeout);
        assert_eq!(HelperOp::ReadSettings.timeout(), READ_SETTINGS_TIMEOUT);
        assert_eq!(HelperOp::SetQuiet.timeout(), SET_QUIET_TIMEOUT);
        assert_eq!(HelperOp::SetPureRead.timeout(), SET_PURE_READ_TIMEOUT);
        for op in HelperOp::ALL {
            assert!(!op.timeout().is_zero(), "{op:?}");
        }
    }

    #[test]
    fn command_nv_flags_are_exact() {
        assert!(!HelperCommand::Probe { drive: 'F' }.requires_nv_write());
        assert!(!HelperCommand::QueryStandard { drive: 'F' }.requires_nv_write());
        assert!(!HelperCommand::DriveSelfTest { drive: 'F' }.requires_nv_write());
        assert!(!HelperCommand::ReadSettings { drive: 'F' }.requires_nv_write());
        assert!(
            !HelperCommand::SetQuiet {
                drive: 'F',
                profile: SpeedProfile::Quiet,
                persist: false,
            }
            .requires_nv_write()
        );
        assert!(
            HelperCommand::SetQuiet {
                drive: 'F',
                profile: SpeedProfile::Quiet,
                persist: true,
            }
            .requires_nv_write()
        );
        assert!(
            HelperCommand::SetPureRead {
                drive: 'F',
                mode: PureReadMode::Perfect,
            }
            .requires_nv_write()
        );
        // op/drive 访问器。
        let command = HelperCommand::SetQuiet {
            drive: 'f'.to_ascii_uppercase(),
            profile: SpeedProfile::Performance,
            persist: true,
        };
        assert_eq!(command.op(), HelperOp::SetQuiet);
        assert_eq!(command.drive(), 'F');
    }

    // ── 请求 DTO / 序列化 ─────────────────────────────────────────────────

    #[test]
    fn request_serialization_matches_wire_contract() {
        let request = HelperRequest::probe("req-1", 'F').expect("probe request");
        let bytes = request.encode().expect("encode");
        assert_eq!(
            std::str::from_utf8(&bytes).expect("UTF-8"),
            r#"{"requestId":"req-1","op":"probe","drive":"F","params":{}}"#
        );

        let quiet = HelperRequest::set_quiet("req-2", 'f', SpeedProfile::Quiet, true, true)
            .expect("set_quiet request");
        let value: Value = serde_json::from_slice(&quiet.encode().expect("encode")).expect("json");
        assert_eq!(value["requestId"], json!("req-2"));
        assert_eq!(value["op"], json!("set_quiet"));
        assert_eq!(value["drive"], json!("F"), "盘符必须归一化为大写");
        assert_eq!(value["params"]["profile"], json!("quiet"));
        assert_eq!(value["params"]["persist"], json!(true));
        assert_eq!(value["params"]["allowNvWrite"], json!(true));

        let pure_read =
            HelperRequest::set_pure_read("req-3", 'E', PureReadMode::Master, true).expect("req");
        let value: Value =
            serde_json::from_slice(&pure_read.encode().expect("encode")).expect("json");
        assert_eq!(value["op"], json!("set_pure_read"));
        assert_eq!(value["params"]["mode"], json!("master"));
        assert_eq!(value["params"]["allowNvWrite"], json!(true));
    }

    #[test]
    fn request_constructors_reject_invalid_ids_and_drives() {
        assert_eq!(
            HelperRequest::probe("", 'F').expect_err("empty id").code,
            HelperErrorCode::InvalidRequest
        );
        assert_eq!(
            HelperRequest::probe("bad id", 'F').expect_err("space").code,
            HelperErrorCode::InvalidRequest
        );
        assert_eq!(
            HelperRequest::probe("req-1", '!').expect_err("punctuation").code,
            HelperErrorCode::InvalidDrive
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(
            HelperRequest::probe("req-1", '1').expect_err("digit").code,
            HelperErrorCode::InvalidDrive
        );
        #[cfg(target_os = "linux")]
        assert!(
            HelperRequest::probe("req-1", '1').is_ok(),
            "Linux 数字槽位是合法单字符"
        );
        assert_eq!(
            HelperRequest::probe("req-1", '中')
                .expect_err("unicode")
                .code,
            HelperErrorCode::InvalidDrive
        );
        // 小写盘符在构造时归一化为大写。
        let request = HelperRequest::probe("req-1", 'g').expect("lowercase drive");
        assert_eq!(request.drive(), "G");
        assert_eq!(request.op(), HelperOp::Probe);
        assert_eq!(request.params(), &json!({}));
    }

    #[test]
    fn decode_roundtrip_for_every_op() {
        let requests = [
            HelperRequest::probe("r-probe", 'F').expect("req"),
            HelperRequest::query_standard("r-standard", 'F').expect("req"),
            HelperRequest::drive_self_test("r-self-test", 'F').expect("req"),
            HelperRequest::read_settings("r-read", 'D').expect("req"),
            HelperRequest::set_quiet("r-quiet", 'E', SpeedProfile::Performance, false, false)
                .expect("req"),
            HelperRequest::set_quiet("r-quiet-p", 'E', SpeedProfile::Quiet, true, true)
                .expect("req"),
            HelperRequest::set_pure_read("r-pure", 'E', PureReadMode::Perfect, true).expect("req"),
        ];
        let expected = [
            HelperCommand::Probe { drive: 'F' },
            HelperCommand::QueryStandard { drive: 'F' },
            HelperCommand::DriveSelfTest { drive: 'F' },
            HelperCommand::ReadSettings { drive: 'D' },
            HelperCommand::SetQuiet {
                drive: 'E',
                profile: SpeedProfile::Performance,
                persist: false,
            },
            HelperCommand::SetQuiet {
                drive: 'E',
                profile: SpeedProfile::Quiet,
                persist: true,
            },
            HelperCommand::SetPureRead {
                drive: 'E',
                mode: PureReadMode::Perfect,
            },
        ];
        for (request, expected_command) in requests.iter().zip(expected) {
            let decoded = decode_request(&request.encode().expect("encode")).expect("decode");
            assert_eq!(decoded.request_id, request.request_id());
            assert_eq!(decoded.command, expected_command);
            assert_eq!(decoded.op(), expected_command.op());
            assert_eq!(decoded.drive(), expected_command.drive());
        }
    }

    // ── 解码：错误路径（结构化错误码）─────────────────────────────────────

    #[test]
    fn decode_rejects_unknown_op_with_structured_error_and_echo() {
        let error =
            decode_json(r#"{"requestId":"req-9","op":"set_voltage","drive":"F","params":{}}"#)
                .expect_err("unknown op");
        assert_eq!(error.request_id, "req-9");
        assert_eq!(error.error.code, HelperErrorCode::UnknownOp);
        assert!(
            error.error.message.contains("set_voltage"),
            "{}",
            error.error
        );
        for allowed in [
            "probe",
            "query_standard",
            "drive_self_test",
            "read_settings",
            "set_quiet",
            "set_pure_read",
        ] {
            assert!(error.error.message.contains(allowed), "{}", error.error);
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn decode_rejects_invalid_drive_forms() {
        for drive in [
            "",
            "1",
            "F:",
            "FF",
            "\\\\.\\F:",
            " F",
            "F ",
            "F\t",
            "中",
            "？",
            "f:",
        ] {
            let wire = json!({
                "requestId": "r",
                "op": "probe",
                "drive": drive,
                "params": {},
            })
            .to_string();
            let error = decode_json(&wire).expect_err(drive);
            assert_eq!(error.error.code, HelperErrorCode::InvalidDrive, "{drive:?}");
            assert_eq!(error.request_id, "r", "{drive:?}");
        }
        // 小写单字母是合法输入（归一化为大写）。
        let decoded = decode_json(r#"{"requestId":"r","op":"probe","drive":"f","params":{}}"#)
            .expect("lowercase drive");
        assert_eq!(decoded.drive(), 'F');
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_helper_drive_validation_accepts_digits_and_normalizes_letters() {
        // helper wire 是 Windows 风格契约：字母统一大写；Linux 额外保留数字槽位。
        for (raw, expected) in [
            ("0", '0'),
            ("9", '9'),
            ("a", 'A'),
            ("z", 'Z'),
            ("A", 'A'),
            ("f", 'F'),
        ] {
            assert_eq!(validate_drive(raw).expect(raw), expected);
        }
        for invalid in ["", "/dev/sr0", "sr0", "00", "sr36", "中", "F:", "!", "\\\\"] {
            assert_eq!(
                validate_drive(invalid).unwrap_err().code,
                HelperErrorCode::InvalidDrive,
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn decode_rejects_malformed_json_with_empty_request_id() {
        for wire in [b"".as_slice(), b"{", b"not json", b"[]", b"null"] {
            let error = decode_request(wire).expect_err("malformed");
            assert_eq!(error.request_id, "");
            assert!(
                matches!(
                    error.error.code,
                    HelperErrorCode::InvalidJson | HelperErrorCode::InvalidRequest
                ),
                "{wire:?} → {:?}",
                error.error.code
            );
        }
    }

    #[test]
    fn decode_rejects_unknown_top_level_field_strictly() {
        let error = decode_json(
            r#"{"requestId":"r1","op":"probe","drive":"F","params":{},"allowNvWrite":true}"#,
        )
        .expect_err("unknown field");
        assert_eq!(error.request_id, "r1");
        assert_eq!(error.error.code, HelperErrorCode::InvalidRequest);
        assert!(
            error.error.message.contains("unknown field"),
            "{}",
            error.error
        );
    }

    #[test]
    fn decode_rejects_missing_or_invalid_request_id() {
        let error =
            decode_json(r#"{"op":"probe","drive":"F","params":{}}"#).expect_err("missing id");
        assert_eq!(error.request_id, "");
        assert_eq!(error.error.code, HelperErrorCode::InvalidRequest);

        for id in ["bad id", "id\n", "编号", "id\"quote"] {
            let wire = json!({
                "requestId": id,
                "op": "probe",
                "drive": "F",
                "params": {},
            })
            .to_string();
            let error = decode_json(&wire).expect_err(id);
            assert_eq!(error.error.code, HelperErrorCode::InvalidRequest, "{id:?}");
            assert_eq!(error.request_id, "", "非法 id 不能回显：{id:?}");
        }

        let too_long = "a".repeat(MAX_REQUEST_ID_BYTES + 1);
        let wire = json!({
            "requestId": too_long,
            "op": "probe",
            "drive": "F",
            "params": {},
        })
        .to_string();
        let error = decode_json(&wire).expect_err("too long");
        assert_eq!(error.error.code, HelperErrorCode::InvalidRequest);
        assert_eq!(error.request_id, "");
        assert!(error.error.message.contains("上限"), "{}", error.error);
    }

    #[test]
    fn decode_accepts_all_valid_request_id_characters() {
        let id = "A-Z_0.9:/@+=";
        let wire = format!(r#"{{"requestId":"{id}","op":"probe","drive":"F","params":{{}}}}"#);
        let decoded = decode_json(&wire).expect("valid id");
        assert_eq!(decoded.request_id, id);
    }

    #[test]
    fn decode_rejects_unknown_or_malformed_params_per_op() {
        // probe/read_settings 不接受参数。
        let error = decode_json(r#"{"requestId":"r","op":"probe","drive":"F","params":{"x":1}}"#)
            .expect_err("probe params");
        assert_eq!(error.error.code, HelperErrorCode::InvalidParams);

        let error =
            decode_json(r#"{"requestId":"r","op":"read_settings","drive":"F","params":[]}"#)
                .expect_err("read params");
        assert_eq!(error.error.code, HelperErrorCode::InvalidParams);

        // R135：drive_self_test 与 probe 一样不接受参数。
        let error = decode_json(
            r#"{"requestId":"r","op":"drive_self_test","drive":"F","params":{"timeout":60}}"#,
        )
        .expect_err("self-test params");
        assert_eq!(error.error.code, HelperErrorCode::InvalidParams);

        // set_quiet：缺 profile / 未知 profile / 未知字段 / 类型错误。
        for params in [
            json!({}),
            json!({"profile": "turbo"}),
            json!({"profile": "quiet", "speedLimit": 10}),
            json!({"profile": 3}),
            json!([1, 2]),
        ] {
            let wire = json!({
                "requestId": "r",
                "op": "set_quiet",
                "drive": "F",
                "params": params,
            })
            .to_string();
            let error = decode_json(&wire).expect_err("bad quiet params");
            assert_eq!(error.error.code, HelperErrorCode::InvalidParams, "{wire}");
        }

        // set_pure_read：缺 mode / 未知 mode / 未知字段。
        for params in [
            json!({}),
            json!({"mode": "ultra"}),
            json!({"mode": "perfect", "force": true}),
        ] {
            let wire = json!({
                "requestId": "r",
                "op": "set_pure_read",
                "drive": "F",
                "params": params,
            })
            .to_string();
            let error = decode_json(&wire).expect_err("bad pure read params");
            assert_eq!(error.error.code, HelperErrorCode::InvalidParams, "{wire}");
        }
    }

    // ── NV 请求级门禁 ─────────────────────────────────────────────────────

    #[test]
    fn decode_pure_read_requires_explicit_allow_nv_write() {
        for params in [
            json!({"mode": "perfect"}),
            json!({"mode": "perfect", "allowNvWrite": false}),
        ] {
            let wire = json!({
                "requestId": "r",
                "op": "set_pure_read",
                "drive": "F",
                "params": params,
            })
            .to_string();
            let error = decode_json(&wire).expect_err("nv gate");
            assert_eq!(
                error.error.code,
                HelperErrorCode::NvWriteNotAllowed,
                "{params}"
            );
            assert_eq!(error.request_id, "r");
            assert!(
                error.error.message.contains("allowNvWrite"),
                "{}",
                error.error
            );
        }
        // 显式 true 才通过（执行层还会检查 helper 进程 flag）。
        let decoded = decode_json(
            r#"{"requestId":"r","op":"set_pure_read","drive":"F","params":{"mode":"off","allowNvWrite":true}}"#,
        )
        .expect("explicit allow");
        assert_eq!(
            decoded.command,
            HelperCommand::SetPureRead {
                drive: 'F',
                mode: PureReadMode::Off,
            }
        );
    }

    #[test]
    fn decode_persist_quiet_requires_explicit_allow_nv_write() {
        for params in [
            json!({"profile": "quiet", "persist": true}),
            json!({"profile": "quiet", "persist": true, "allowNvWrite": false}),
        ] {
            let wire = json!({
                "requestId": "r",
                "op": "set_quiet",
                "drive": "F",
                "params": params,
            })
            .to_string();
            let error = decode_json(&wire).expect_err("nv gate");
            assert_eq!(error.error.code, HelperErrorCode::NvWriteNotAllowed);
            assert!(error.error.message.contains("persist"), "{}", error.error);
        }
        // transient 默认不需要许可。
        let decoded = decode_json(
            r#"{"requestId":"r","op":"set_quiet","drive":"F","params":{"profile":"standard"}}"#,
        )
        .expect("transient quiet");
        assert_eq!(
            decoded.command,
            HelperCommand::SetQuiet {
                drive: 'F',
                profile: SpeedProfile::Standard,
                persist: false,
            }
        );
    }

    #[test]
    fn decode_rejects_contradictory_transient_quiet_with_allow_flag() {
        let wire = r#"{"requestId":"r","op":"set_quiet","drive":"F","params":{"profile":"quiet","persist":false,"allowNvWrite":true}}"#;
        let error = decode_json(wire).expect_err("contradiction");
        assert_eq!(error.error.code, HelperErrorCode::InvalidParams);
        assert!(error.error.message.contains("persist"), "{}", error.error);
    }

    // ── 尺寸上限 ─────────────────────────────────────────────────────────

    #[test]
    fn decode_enforces_request_size_limit_with_exact_boundary() {
        let mut wire = HelperRequest::probe("req-size", 'F')
            .expect("req")
            .encode()
            .expect("encode");
        // 尾部空白是合法 JSON：填充到恰好上限应被接受。
        wire.resize(MAX_REQUEST_BYTES, b' ');
        let decoded = decode_request(&wire).expect("boundary accepted");
        assert_eq!(decoded.request_id, "req-size");

        wire.push(b' ');
        let error = decode_request(&wire).expect_err("over limit");
        assert_eq!(error.error.code, HelperErrorCode::RequestTooLarge);
        assert_eq!(error.request_id, "");
        assert!(error.error.message.contains(&MAX_REQUEST_BYTES.to_string()));
    }

    #[test]
    fn decode_rejects_oversized_before_json_parsing() {
        let wire = vec![b'x'; MAX_REQUEST_BYTES + 1];
        let error = decode_request(&wire).expect_err("oversized");
        assert_eq!(error.error.code, HelperErrorCode::RequestTooLarge);
    }

    // ── 响应 DTO ─────────────────────────────────────────────────────────

    fn sample_settings() -> SettingsView {
        SettingsView {
            speed_limit_flag: 0xFF,
            raw_hex: "FFFF0101".to_string(),
            pure_read: PureReadView {
                enabled: true,
                enabled_raw: 1,
                mode_value: 0x01FE,
                mode_name: "Perfect".to_string(),
                initialized: true,
            },
            capability: PureReadCapabilityView::from_support(
                &super::super::pioneer::pure_read_support(
                    0x01,
                    super::super::pioneer::RawMode::PERFECT,
                ),
            ),
            quiet_profile: QuietProfileView {
                value: 1,
                name: "Performance".to_string(),
            },
        }
    }

    fn sample_probe() -> ProbeData {
        ProbeData {
            drive: "F".to_string(),
            device_path: "\\\\.\\F:".to_string(),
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

    fn sample_write() -> WriteData {
        WriteData {
            drive: "F".to_string(),
            op: HelperOp::SetPureRead,
            wrote: true,
            nv: true,
            readback_verified: true,
            before: sample_settings(),
            after: sample_settings(),
        }
    }

    /// R135 自检 DTO 样例（GOOD；真实 UD04 CDB/Sense 语义）。
    fn sample_self_test() -> crate::scsi::drive_self_test::DriveSelfTestInfo {
        use crate::scsi::drive_self_test::DriveSelfTestInfo;
        let mut info = DriveSelfTestInfo::synthetic('F', "GOOD", 321, "mock 自检通过");
        info.supported = Some(true);
        info.sense_key = Some(0);
        info.sense_code = Some("0x00/0x00/0x00".to_string());
        info.scsi_status = Some(0);
        info.raw.send_diagnostic_cdb = "1D 04 00 00 00 00".to_string();
        info.raw.request_sense_hex =
            Some("700000000000000E00000000000000000000".to_string());
        info
    }

    #[test]
    fn response_serialization_matches_wire_contract() {
        let response = HelperResponse::success("req-1", HelperData::Probe(sample_probe()));
        let value: Value =
            serde_json::from_slice(&response.encode().expect("encode")).expect("response json");
        assert_eq!(value["requestId"], json!("req-1"));
        assert_eq!(value["ok"], json!(true));
        assert!(value.get("error").is_none(), "成功响应不应含 error 字段");
        assert_eq!(value["data"]["kind"], json!("probe"));
        assert_eq!(value["data"]["drive"], json!("F"));
        assert_eq!(value["data"]["inquiry"]["vendor"], json!("PIONEER"));
        assert_eq!(
            value["data"]["settings"]["pureRead"]["modeValue"],
            json!(0x01FE)
        );
        assert_eq!(
            value["data"]["settings"]["quietProfile"]["name"],
            json!("Performance")
        );
        // R129：能力判定随 F4 设置一起下发（UI 显示支持/不支持 + 原因）。
        assert_eq!(
            value["data"]["settings"]["capability"]["supported"],
            json!(true)
        );
        assert_eq!(
            value["data"]["settings"]["capability"]["reasonCode"],
            json!("SUPPORTED")
        );
        assert_eq!(value["data"]["inquiry"]["isOptical"], json!(true));

        let response = HelperResponse::error(
            "req-2",
            HelperErrorInfo::new(HelperErrorCode::InvalidDrive, "非法盘符")
                .with_detail("detail-text"),
        );
        let value: Value =
            serde_json::from_slice(&response.encode().expect("encode")).expect("response json");
        assert_eq!(value["requestId"], json!("req-2"));
        assert_eq!(value["ok"], json!(false));
        assert!(value.get("data").is_none(), "失败响应不应含 data 字段");
        assert_eq!(value["error"]["code"], json!("invalid_drive"));
        assert_eq!(value["error"]["message"], json!("非法盘符"));
        assert_eq!(value["error"]["detail"], json!("detail-text"));
    }

    #[test]
    fn response_data_kind_tags_are_stable() {
        let settings = HelperResponse::success(
            "r",
            HelperData::Settings(SettingsData {
                drive: "F".to_string(),
                settings: sample_settings(),
            }),
        );
        let value: Value =
            serde_json::from_slice(&settings.encode().expect("encode")).expect("json");
        assert_eq!(value["data"]["kind"], json!("settings"));

        let write = HelperResponse::success("r", HelperData::Write(sample_write()));
        let value: Value = serde_json::from_slice(&write.encode().expect("encode")).expect("json");
        assert_eq!(value["data"]["kind"], json!("write"));
        assert_eq!(value["data"]["op"], json!("set_pure_read"));
        assert_eq!(value["data"]["readbackVerified"], json!(true));

        // R135：自检数据使用 `self_test` kind，supported/status/senseKey/senseCode/
        // elapsed/raw 全部下发。
        let self_test = HelperResponse::success("r", HelperData::SelfTest(sample_self_test()));
        let value: Value =
            serde_json::from_slice(&self_test.encode().expect("encode")).expect("json");
        assert_eq!(value["data"]["kind"], json!("self_test"));
        assert_eq!(value["data"]["supported"], json!(true));
        assert_eq!(value["data"]["status"], json!("GOOD"));
        assert_eq!(value["data"]["senseKey"], json!(0));
        assert_eq!(value["data"]["senseCode"], json!("0x00/0x00/0x00"));
        assert_eq!(value["data"]["elapsedMs"], json!(321));
        assert_eq!(
            value["data"]["raw"]["sendDiagnosticCdb"],
            json!("1D 04 00 00 00 00")
        );
    }

    #[test]
    fn response_dto_roundtrips_through_serde() {
        let data_list = [
            HelperData::Probe(sample_probe()),
            HelperData::SelfTest(sample_self_test()),
            HelperData::Settings(SettingsData {
                drive: "F".to_string(),
                settings: sample_settings(),
            }),
            HelperData::Write(sample_write()),
        ];
        for data in data_list {
            let response = HelperResponse::success("req", data.clone());
            let wire = response.encode().expect("encode");
            let decoded = decode_response(&wire).expect("decode response");
            assert_eq!(decoded.request_id, "req");
            assert!(decoded.ok);
            assert_eq!(decoded.data, Some(data));
            assert!(decoded.error.is_none());
        }
    }

    #[test]
    fn settings_view_carries_derived_pure_read_capability() {
        let view = sample_settings();
        assert!(view.capability.supported);
        assert_eq!(view.capability.reason_code, "SUPPORTED");
        assert_eq!(view.capability.mode_value, 0x01FE);
        let value = serde_json::to_value(&view).expect("serialize settings");
        assert_eq!(value["capability"]["supported"], json!(true));
        assert_eq!(value["capability"]["reasonCode"], json!("SUPPORTED"));
        assert_eq!(value["capability"]["modeValue"], json!(0x01FE));

        // UD04 未初始化 F4（0xFFFF/0xFF）→ 不支持，原因码稳定。
        let unsupported = PureReadCapabilityView::from_support(
            &super::super::pioneer::pure_read_support(0xFF, super::super::pioneer::RawMode(0xFFFF)),
        );
        assert!(!unsupported.supported);
        assert_eq!(unsupported.reason_code, "PURE_READ_UNSUPPORTED");
        assert!(!unsupported.initialized);
        assert!(!unsupported.mode_known);
        assert!(unsupported.reason.contains("0xFFFF"));
        assert!(unsupported.summary().contains("PURE_READ_UNSUPPORTED"));

        // 与写前门禁同源：门禁判定 == DTO 判定。
        let gate =
            super::super::pioneer::pure_read_support(0xFF, super::super::pioneer::RawMode(0xFFFF));
        assert_eq!(gate.supported, unsupported.supported);
        assert_eq!(gate.status_code(), unsupported.reason_code);
    }

    #[test]
    fn missing_capability_decodes_conservatively_as_unsupported() {
        // 升级瞬间旧 helper 响应可能没有 capability：必须按“不支持”解码（绝不默认放行 NV）。
        let mut value = serde_json::to_value(sample_settings()).expect("serialize settings");
        value
            .as_object_mut()
            .expect("settings 是对象")
            .remove("capability");
        let decoded: SettingsView = serde_json::from_value(value).expect("缺字段仍可解码");
        assert!(!decoded.capability.supported);
        assert_eq!(decoded.capability.reason_code, "PURE_READ_UNSUPPORTED");
        assert!(!decoded.capability.initialized);
    }

    #[test]
    fn response_decode_rejects_inconsistent_ok_data_error() {
        for wire in [
            r#"{"requestId":"r","ok":true}"#,
            r#"{"requestId":"r","ok":true,"error":{"code":"internal","message":"x"}}"#,
            r#"{"requestId":"r","ok":false}"#,
            r#"{"requestId":"r","ok":false,"data":{"kind":"write","drive":"F","op":"set_quiet","wrote":false,"nv":false,"readbackVerified":true,"before":{"speedLimitFlag":0,"rawHex":"","pureRead":{"enabled":false,"enabledRaw":0,"modeValue":0,"modeName":"","initialized":false},"quietProfile":{"value":0,"name":""}},"after":{"speedLimitFlag":0,"rawHex":"","pureRead":{"enabled":false,"enabledRaw":0,"modeValue":0,"modeName":"","initialized":false},"quietProfile":{"value":0,"name":""}}}}"#,
        ] {
            let error = decode_response(wire.as_bytes()).expect_err("inconsistent response");
            assert!(
                matches!(error, ProtocolError::Malformed { .. }),
                "{wire} → {error:?}"
            );
        }
    }

    #[test]
    fn response_decode_rejects_oversized_or_malformed_wire() {
        let oversized = vec![b' '; MAX_RESPONSE_BYTES + 1];
        assert!(matches!(
            decode_response(&oversized),
            Err(ProtocolError::ResponseTooLarge { .. })
        ));
        assert!(matches!(
            decode_response(b"not json"),
            Err(ProtocolError::InvalidJson { .. })
        ));
    }

    #[test]
    fn response_encode_enforces_size_limit() {
        let mut probe = sample_probe();
        probe.serial = Some("x".repeat(MAX_RESPONSE_BYTES));
        let response = HelperResponse::success("r", HelperData::Probe(probe));
        assert!(matches!(
            response.encode(),
            Err(ProtocolError::ResponseTooLarge { .. })
        ));
    }

    // ── 错误码 / token 稳定性 ─────────────────────────────────────────────

    #[test]
    fn error_code_wire_strings_are_stable_snake_case() {
        let codes = [
            (HelperErrorCode::InvalidJson, "invalid_json"),
            (HelperErrorCode::RequestTooLarge, "request_too_large"),
            (HelperErrorCode::InvalidRequest, "invalid_request"),
            (HelperErrorCode::UnknownOp, "unknown_op"),
            (HelperErrorCode::InvalidDrive, "invalid_drive"),
            (HelperErrorCode::InvalidParams, "invalid_params"),
            (HelperErrorCode::NvWriteNotAllowed, "nv_write_not_allowed"),
            (HelperErrorCode::NvWriteDisabled, "nv_write_disabled"),
            (HelperErrorCode::NotOpticalDrive, "not_optical_drive"),
            (HelperErrorCode::NotPioneerDrive, "not_pioneer_drive"),
            (HelperErrorCode::AccessDenied, "access_denied"),
            (HelperErrorCode::DeviceNotReady, "device_not_ready"),
            (HelperErrorCode::DeviceBusy, "device_busy"),
            (HelperErrorCode::InvalidFunction, "invalid_function"),
            (HelperErrorCode::IoError, "io_error"),
            (HelperErrorCode::BadStatus, "bad_status"),
            (HelperErrorCode::ShortTransfer, "short_transfer"),
            (HelperErrorCode::ReadbackMismatch, "readback_mismatch"),
            (
                HelperErrorCode::PureReadUnsupported,
                "pure_read_unsupported",
            ),
            (HelperErrorCode::Timeout, "timeout"),
            (HelperErrorCode::TransportError, "transport_error"),
            (HelperErrorCode::Internal, "internal"),
            (HelperErrorCode::ResponseTooLarge, "response_too_large"),
        ];
        for (code, wire) in codes {
            assert_eq!(code.as_str(), wire);
            assert_eq!(serde_json::to_value(code).expect("code serde"), json!(wire));
            assert_eq!(
                serde_json::from_value::<HelperErrorCode>(json!(wire)).expect("code de"),
                code
            );
        }
    }

    #[test]
    fn profile_and_mode_tokens_are_stable_and_parseable() {
        for (profile, wire) in [
            (SpeedProfile::Standard, "standard"),
            (SpeedProfile::Performance, "performance"),
            (SpeedProfile::Quiet, "quiet"),
        ] {
            assert_eq!(profile_token(profile), wire);
            assert_eq!(parse_profile_token(wire), Some(profile));
        }
        for (mode, wire) in [
            (PureReadMode::Off, "off"),
            (PureReadMode::Perfect, "perfect"),
            (PureReadMode::Master, "master"),
        ] {
            assert_eq!(pure_read_mode_token(mode), wire);
            assert_eq!(parse_pure_read_mode_token(wire), Some(mode));
        }
        for raw in ["", "Quiet", "QUIET", " performance", "turbo", "快速"] {
            assert_eq!(parse_profile_token(raw), None, "{raw:?}");
        }
        for raw in ["", "Perfect", "OFF", " perfect", "auto", "完美"] {
            assert_eq!(parse_pure_read_mode_token(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn decode_error_helper_codes_are_used_consistently() {
        // 缺 op / 缺 drive → invalid_request（不是 unknown_op/invalid_drive）。
        assert_eq!(
            error_code_of(decode_json(r#"{"requestId":"r","drive":"F"}"#)),
            HelperErrorCode::InvalidRequest
        );
        assert_eq!(
            error_code_of(decode_json(r#"{"requestId":"r","op":"probe"}"#)),
            HelperErrorCode::InvalidRequest
        );
        // 字段类型错误 → invalid_request（JSON 合法但数据形状错）。
        assert_eq!(
            error_code_of(decode_json(r#"{"requestId":5,"op":"probe","drive":"F"}"#)),
            HelperErrorCode::InvalidRequest
        );
    }
}
