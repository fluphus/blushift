//! R135：SCSI **SEND DIAGNOSTIC(6)** 驱动器自检（标准 `0x1D`，default self-test）。
//!
//! # 事实与边界（真机证据）
//!
//! - 真机 **F: PIONEER BD-RW BDR-UD04 1.14**（CD 已加载）：`INQUIRY` 正常；CDB
//!   `1D 04 00 00 00 00` → SCSI status **GOOD**；随后 `REQUEST SENSE(6)`
//!   `70 00 00 00 00 00 00 0E 00 ...`（sense key 0 / ASC 0）→ 设备接受该命令。
//! - **跨品牌/USB 桥不保证支持**：`SEND DIAGNOSTIC` 是 SPC 标准命令，但光驱固件/桥接
//!   芯片可以合法返回 `CHECK CONDITION`（`ILLEGAL REQUEST / INVALID COMMAND OPERATION
//!   CODE`、`INVALID FIELD IN CDB` 等）。这些是**正常分支**，映射为
//!   [`status::SELF_TEST_UNSUPPORTED`]（`supported=false`），**不得**当作传输故障，
//!   也**不得**声称所有光驱都支持。
//! - 设备忙（`BUSY` / `NOT READY` / Win32 占用）与超时**不得**误报“不支持”：分别映射
//!   [`status::SELF_TEST_BUSY`] / [`status::SELF_TEST_NOT_READY`] /
//!   [`status::SELF_TEST_TIMEOUT`]，`supported=null`（未判定）。
//!
//! # 命令序列
//!
//! 1. `INQUIRY`（只读）：先证明目标是光驱（`peripheral==0x05`），否则不发送诊断命令；
//! 2. `SEND DIAGNOSTIC(6)` = `1D 04 00 00 00 00`（default self-test），`TimeOutValue`
//!    使用**有界超时**（默认 120s，[`SelfTestOptions`] 可配置，钳制 1–600s）；
//! 3. 成功后发 `REQUEST SENSE(6)`（`03 00 00 00 12 00`，18 字节）读取残留 Sense：
//!    - sense key 0 / 无 Sense → **GOOD**；
//!    - `NOT READY 0x04/0x09`（self-test in progress）→ 按 `poll_interval` **轮询**
//!      `REQUEST SENSE` 直到完成或到达截止时间；
//! 4. 若第 2 步返回 `CHECK CONDITION`：
//!    - `ILLEGAL REQUEST(5)` → **SELF_TEST_UNSUPPORTED**；
//!    - `NOT READY 0x04/0x09` → 等待后**重发** `SEND DIAGNOSTIC`（自检进行中）；
//!    - `UNIT ATTENTION(6)` → 消费 Sense 后**重试一次**（有界）；
//!    - 其它（HARDWARE/MEDIUM ERROR 等）→ **SELF_TEST_FAILED**；
//!    - 超时/占用/未就绪 → 各自的**非“不支持”**状态。
//!
//! # 只读与资源边界
//!
//! - 只发 `INQUIRY` / `SEND DIAGNOSTIC` / `REQUEST SENSE` 三个**只读诊断命令**；
//!   **不发送任何 DATA-OUT、不写 NV/固件、不改盘**；
//! - 全部执行在**当前进程内同步 SPTI**（提权 helper 进程）：不创建子进程/线程，
//!   因此不会产生残留进程；超时由内核 `TimeOutValue` 有界，轮询截止时间由本模块强制；
//! - 上层（Tauri 命令）在调用前检查**每盘租约**：播放/探测/抓取/CD 任务进行中 →
//!   `DRIVE_BUSY`，绝不并发干扰正在读盘的进程；
//! - 自检可能占用光驱较长时间并可能复位设备（厂商固件行为，标准未承诺），UI 必须
//!   明确警告「勿在抓取/播放时执行」；本模块不自动执行。
//!
//! # 测试
//!
//! 单测全部离线（[`super::mock::MockTransport`] 脚本化应答），包含真实 UD04 响应
//! fixture（INQUIRY + `REQUEST SENSE` `70 00 ... 0E`）、GOOD、`CHECK CONDITION`
//! ILLEGAL REQUEST、超时、忙、非光驱、取消、UNIT ATTENTION 重试、自检进行中轮询，
//! **不打开任何真实设备**。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::pioneer::{
    INQUIRY_ALLOCATION_LENGTH, InquiryData, build_inquiry_cdb, parse_inquiry_response,
};
use super::spti::{SENSE_BUFFER_LENGTH, SenseData, SptiError, SptiTransport, parse_sense};

// ─────────────────────────────────────────────────────────────────────────────
// 常量 / CDB 构造
// ─────────────────────────────────────────────────────────────────────────────

/// `SEND DIAGNOSTIC(6)` opcode。
pub const SEND_DIAGNOSTIC_OPCODE: u8 = 0x1D;
/// SEND DIAGNOSTIC byte1 的 self-test 位（真机 UD04 接受值，即 default self-test）。
pub const SEND_DIAGNOSTIC_SELF_TEST_BYTE: u8 = 0x04;
/// `REQUEST SENSE(6)` opcode。
pub const REQUEST_SENSE_OPCODE: u8 = 0x03;

/// 默认有界超时（秒）：自检可能较慢，但必须有界；1–600s 之间钳制。
pub const DEFAULT_TIMEOUT_SECONDS: u32 = 120;
/// 允许的最小超时（秒）。
pub const MIN_TIMEOUT_SECONDS: u32 = 1;
/// 允许的最大超时（秒）：避免把 helper/管道阻塞到客户端超时。
pub const MAX_TIMEOUT_SECONDS: u32 = 600;

/// `REQUEST SENSE(6)` 分配长度：固定格式 \[7\]=additional length(0x0E)+4 = 18 字节，
/// 与 UD04 真机响应 `70 00 00 00 00 00 00 0E ...` 一致。
pub const REQUEST_SENSE_ALLOCATION: usize = 18;

/// 默认轮询间隔（自检进行中时）。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// `SEND DIAGNOSTIC` 最大发送次数（含 UNIT ATTENTION 重试与“进行中”重发；
/// 只是防失控的硬上限，正常路径由截止时间约束）。
pub const MAX_SEND_DIAGNOSTIC_ATTEMPTS: u32 = 256;

/// `REQUEST SENSE` 轮询最大轮数（防失控；正常路径由截止时间约束）。
pub const MAX_SENSE_POLL_ROUNDS: u32 = 1024;

/// 构造 `SEND DIAGNOSTIC(6)` default self-test CDB：`1D 04 00 00 00 00`。
pub const fn build_self_test_cdb() -> [u8; 6] {
    [
        SEND_DIAGNOSTIC_OPCODE,
        SEND_DIAGNOSTIC_SELF_TEST_BYTE,
        0,
        0,
        0,
        0,
    ]
}

/// 构造 `REQUEST SENSE(6)` CDB：`03 00 00 00 12 00`（分配 18 字节）。
pub const fn build_request_sense_cdb() -> [u8; 6] {
    [
        REQUEST_SENSE_OPCODE,
        0,
        0,
        0,
        REQUEST_SENSE_ALLOCATION as u8,
        0,
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// 稳定状态码 / 中文文案
// ─────────────────────────────────────────────────────────────────────────────

/// 自检结果状态（wire 稳定大写 token；UI 按 token 分流，不解析中文）。
pub mod status {
    /// SCSI GOOD + 无错误 Sense：设备完成自检且未报告失败。
    pub const GOOD: &str = "GOOD";
    /// 设备以 `ILLEGAL REQUEST`（含 INVALID FIELD/OPCODE）拒绝：该机型/桥**不支持**自检。
    pub const SELF_TEST_UNSUPPORTED: &str = "SELF_TEST_UNSUPPORTED";
    /// 设备接受命令但报告诊断/硬件失败（HARDWARE ERROR、MEDIUM ERROR 等）。
    pub const SELF_TEST_FAILED: &str = "SELF_TEST_FAILED";
    /// 设备忙（SCSI BUSY / Win32 占用），未能判定是否支持。
    pub const SELF_TEST_BUSY: &str = "SELF_TEST_BUSY";
    /// 有界超时内未完成；**不是**“不支持”。
    pub const SELF_TEST_TIMEOUT: &str = "SELF_TEST_TIMEOUT";
    /// 设备未就绪（无盘/托盘/初始化中），未能判定是否支持。
    pub const SELF_TEST_NOT_READY: &str = "SELF_TEST_NOT_READY";
    /// UNIT ATTENTION（复位/换盘等），重试后仍未确认结果。
    pub const SELF_TEST_UNIT_ATTENTION: &str = "SELF_TEST_UNIT_ATTENTION";
    /// INQUIRY 显示目标不是光驱：不发送诊断命令。
    pub const NOT_OPTICAL_DRIVE: &str = "NOT_OPTICAL_DRIVE";
    /// 调用方取消（截止前检查到取消标志）：未发送/未完成 SEND DIAGNOSTIC。
    pub const CANCELLED: &str = "CANCELLED";
    /// 其它未分类错误（helper 不可用、IO 错误等；详情见 `message`/`error`）。
    pub const ERROR: &str = "ERROR";
}

/// 状态 token → 中文可读标签（UI 直接展示；未知 token 回退为原 token）。
pub fn status_label(status: &str) -> &'static str {
    match status {
        status::GOOD => "自检通过（SCSI GOOD，无错误 Sense）",
        status::SELF_TEST_UNSUPPORTED => {
            "设备不支持该自检命令（ILLEGAL REQUEST/INVALID FIELD；跨品牌/USB 桥属正常分支）"
        }
        status::SELF_TEST_FAILED => "设备报告自检失败（SENSE 错误）",
        status::SELF_TEST_BUSY => "设备忙，未能完成自检（不是“不支持”）",
        status::SELF_TEST_TIMEOUT => "自检超时（有界超时内未完成；不是“不支持”）",
        status::SELF_TEST_NOT_READY => "设备未就绪（无盘/托盘未关/初始化中）",
        status::SELF_TEST_UNIT_ATTENTION => "设备状态已变化（UNIT ATTENTION），未确认自检结果",
        status::NOT_OPTICAL_DRIVE => "目标不是光驱（INQUIRY 外设类型非 0x05）",
        status::CANCELLED => "已取消（未完成 SEND DIAGNOSTIC）",
        status::ERROR => "自检未执行或执行失败",
        _ => "未知状态",
    }
}

/// 状态 token → 是否支持（`None` = 本次未能判定，不能当作“不支持”）。
pub fn supported_for(status: &str) -> Option<bool> {
    match status {
        // 明确通过；设备接受命令并执行后报告失败也证明“命令被支持”。
        status::GOOD | status::SELF_TEST_FAILED => Some(true),
        status::SELF_TEST_UNSUPPORTED | status::NOT_OPTICAL_DRIVE => Some(false),
        // 忙/超时/未就绪/UNIT ATTENTION/未执行：未判定，**绝不**默认 false。
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 选项
// ─────────────────────────────────────────────────────────────────────────────

/// 自检选项（默认 120s 有界超时 + 500ms 轮询间隔）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfTestOptions {
    /// 整体有界超时（同时写入 SPTI `TimeOutValue` 并作为轮询截止时间）。
    pub timeout: Duration,
    /// “自检进行中”时的轮询间隔（测试可传 0，不等待）。
    pub poll_interval: Duration,
}

impl Default for SelfTestOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(u64::from(DEFAULT_TIMEOUT_SECONDS)),
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

impl SelfTestOptions {
    /// 按秒构造（钳制到 1–600s；轮询间隔取默认值）。
    pub fn with_timeout_seconds(seconds: u32) -> Self {
        Self {
            timeout: Duration::from_secs(u64::from(seconds.clamp(
                MIN_TIMEOUT_SECONDS,
                MAX_TIMEOUT_SECONDS,
            ))),
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }

    /// 写入 SPTI `TimeOutValue` 的秒数（有界 1–600s）。
    pub fn timeout_seconds(self) -> u32 {
        let seconds = self.timeout.as_secs().min(u64::from(u32::MAX)) as u32;
        seconds.clamp(MIN_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DTO
// ─────────────────────────────────────────────────────────────────────────────

/// INQUIRY 视图（自检前身份证明；非光驱时也如实返回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfTestInquiry {
    /// INQUIRY[8..16] 厂商。
    pub vendor: String,
    /// INQUIRY[16..32] 型号。
    pub model: String,
    /// INQUIRY[32..36] 固件版本。
    pub revision: String,
    /// 展示名（`vendor model revision`）。
    pub display_name: String,
    /// INQUIRY[0] 低 5 位是否 0x05（光驱）。
    pub is_optical: bool,
}

impl SelfTestInquiry {
    fn from_inquiry(inquiry: &InquiryData) -> Self {
        Self {
            vendor: inquiry.vendor.clone(),
            model: inquiry.model.clone(),
            revision: inquiry.revision.clone(),
            display_name: inquiry.display_name(),
            is_optical: inquiry.is_optical(),
        }
    }
}

/// 原始证据（HEX；可复制诊断）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveSelfTestRaw {
    /// INQUIRY 实际响应 HEX（未 trim）。
    pub inquiry_hex: String,
    /// 发送的 SEND DIAGNOSTIC CDB（空格分隔 `1D 04 00 00 00 00`）。
    pub send_diagnostic_cdb: String,
    /// CHECK CONDITION 时 SPTI 返回的 32 字节 Sense HEX。
    pub send_diagnostic_sense_hex: Option<String>,
    /// REQUEST SENSE 实际响应 HEX（成功路径）。
    pub request_sense_hex: Option<String>,
}

/// 一条诊断说明（降级/重试/轮询等，不静默）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfTestNote {
    /// 稳定说明码。
    pub code: String,
    /// 中文可读说明。
    pub message: String,
}

impl SelfTestNote {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// 驱动器 SCSI 自检结果（helper `drive_self_test` 响应数据 / Tauri DTO 同构）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveSelfTestInfo {
    /// 归一化大写盘符（单字母）。
    pub drive: String,
    /// 设备路径（`\\.\F:`）。
    pub device_path: String,
    /// 是否支持：`true`=明确支持，`false`=明确不支持，`null`=本次未判定（忙/超时等）。
    pub supported: Option<bool>,
    /// 稳定状态 token（见 [`status`]）。
    pub status: String,
    /// 中文状态标签（[`status_label`]）。
    pub status_label: String,
    /// Sense Key（无 Sense/未取到时为 `null`）。
    pub sense_key: Option<u8>,
    /// Sense 组合（`0x05/0x24/0x00` 形式；无 Sense 为 `null`）。
    pub sense_code: Option<String>,
    /// 最近一次 SCSI status 字节（GOOD=0x00；CHECK CONDITION=0x02）。
    pub scsi_status: Option<u8>,
    /// 实际耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 本次使用的有界超时（秒）。
    pub timeout_seconds: u32,
    /// INQUIRY 视图（取消/helper 不可用时为 `null`）。
    pub inquiry: Option<SelfTestInquiry>,
    /// 原始证据。
    pub raw: DriveSelfTestRaw,
    /// 中文结论/原因（可直接展示）。
    pub message: String,
    /// 诊断说明（重试/轮询/降级等）。
    pub notes: Vec<SelfTestNote>,
}

impl DriveSelfTestInfo {
    /// 未执行/未判定结果的合成 DTO（命令层在 helper 不可用、租约冲突、取消时用）。
    ///
    /// `supported` 恒为 `null`（**绝不**把“没执行”当成“不支持”）；时长按毫秒计。
    pub fn synthetic(
        drive: char,
        status_token: &str,
        elapsed_ms: u64,
        message: impl Into<String>,
    ) -> Self {
        let status = status_token.to_string();
        let label = status_label(&status);
        let supported = supported_for(&status);
        let drive_letter = drive.to_ascii_uppercase();
        Self {
            device_path: format!("\\\\.\\{drive_letter}:"),
            drive: drive_letter.to_string(),
            supported,
            status_label: label.to_string(),
            status,
            sense_key: None,
            sense_code: None,
            scsi_status: None,
            elapsed_ms,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            inquiry: None,
            raw: DriveSelfTestRaw::default(),
            message: message.into(),
            notes: Vec::new(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 只读 API
// ─────────────────────────────────────────────────────────────────────────────

/// 执行一次 SCSI `SEND DIAGNOSTIC` 自检（**只读诊断**；不写 NV/固件）。
///
/// - `cancelled`：协作式取消标志（每个命令/轮询前检查）；helper 当前不设置它
///   （同步 SPTI 无法打断内核 I/O），但 API 与测试覆盖“取消 → 不发诊断命令”分支；
/// - 只有 **INQUIRY 读取/解析失败** 或**非预期传输错误**返回 `Err`（helper 映射为稳定
///   错误码）；设备拒绝/忙/超时/自检失败都是 **`Ok` + 状态 token**，便于 UI 展示
///   elapsed/raw；
/// - 成功与设备判定分支都不会产生子进程（纯同步 SPTI）。
pub fn run_self_test(
    device: &mut dyn SptiTransport,
    drive_letter: char,
    options: SelfTestOptions,
    cancelled: &AtomicBool,
) -> Result<DriveSelfTestInfo, SptiError> {
    let drive = drive_letter.to_ascii_uppercase();
    let timeout_seconds = options.timeout_seconds();
    let started = Instant::now();
    let deadline = started + options.timeout;
    let mut state = RunState {
        drive: drive.to_string(),
        device_path: device.device_path().to_string(),
        started,
        timeout_seconds,
        inquiry: None,
        raw: DriveSelfTestRaw {
            send_diagnostic_cdb: hex_spaced(&build_self_test_cdb()),
            ..DriveSelfTestRaw::default()
        },
        notes: Vec::new(),
        last_scsi_status: None,
        last_sense: None,
    };

    if cancelled.load(Ordering::SeqCst) {
        return Ok(state.finish(
            status::CANCELLED,
            "已取消：未发送 INQUIRY/SEND DIAGNOSTIC（设备未被触碰）",
        ));
    }

    // ── 1) INQUIRY 前置：先证明是光驱 ──
    let (inquiry_bytes, inquiry_transfer) =
        device.read(&build_inquiry_cdb(), INQUIRY_ALLOCATION_LENGTH)?;
    let actual = inquiry_transfer.data_transfer_length as usize;
    let length = if actual == 0 {
        inquiry_bytes.len()
    } else {
        actual.min(inquiry_bytes.len())
    };
    state.raw.inquiry_hex = hex_compact(&inquiry_bytes[..length]);
    let inquiry = parse_inquiry_response(&inquiry_bytes[..length])?;
    state.inquiry = Some(SelfTestInquiry::from_inquiry(&inquiry));
    if !inquiry.is_optical() {
        return Ok(state.finish(
            status::NOT_OPTICAL_DRIVE,
            format!(
                "目标设备不是光驱（INQUIRY peripheral=0x{:02X}，vendor={:?}，model={:?}）：\
                 未发送 SEND DIAGNOSTIC",
                inquiry.peripheral, inquiry.vendor, inquiry.model
            ),
        ));
    }

    if cancelled.load(Ordering::SeqCst) {
        return Ok(state.finish(
            status::CANCELLED,
            "已取消：INQUIRY 后、SEND DIAGNOSTIC 前检测到取消（未发送诊断命令）",
        ));
    }

    // ── 2) SEND DIAGNOSTIC + REQUEST SENSE / 重试 / 轮询 ──
    let mut sends = 0u32;
    let mut unit_attention_retries = 0u32;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Ok(state.finish(
                status::CANCELLED,
                "已取消：SEND DIAGNOSTIC 未完成（设备可能仍在执行上一次自检）",
            ));
        }
        if sends >= MAX_SEND_DIAGNOSTIC_ATTEMPTS || Instant::now() >= deadline {
            return Ok(state.finish(
                status::SELF_TEST_TIMEOUT,
                format!(
                    "自检在 {}s 有界超时内未完成（已发送 {} 次 SEND DIAGNOSTIC）；\
                     超时不是“不支持”，可稍后重试",
                    timeout_seconds, sends
                ),
            ));
        }
        sends += 1;

        match device.execute_with_timeout(&build_self_test_cdb(), timeout_seconds) {
            Ok(transfer) => {
                state.last_scsi_status = Some(transfer.scsi_status);
                // 真机 UD04 同序：GOOD 后再发 REQUEST SENSE 读取残留 Sense。
                match issue_request_sense(device, &mut state) {
                    Ok(None) => {
                        return Ok(state.finish(
                            status::GOOD,
                            "SEND DIAGNOSTIC 返回 SCSI GOOD；REQUEST SENSE 无 Sense（默认自检通过）",
                        ));
                    }
                    Ok(Some(sense)) => match classify_sense(Some(sense)) {
                        Verdict::Good => {
                            return Ok(state.finish(
                                status::GOOD,
                                format!(
                                    "SEND DIAGNOSTIC 返回 SCSI GOOD；REQUEST SENSE sense key 0 \
                                     （ASC/ASCQ=0x{:02X}/0x{:02X}）：默认自检通过",
                                    sense.asc, sense.ascq
                                ),
                            ));
                        }
                        Verdict::InProgress => {
                            match poll_sense_until_done(
                                device,
                                &mut state,
                                options.poll_interval,
                                deadline,
                                cancelled,
                            ) {
                                PollOutcome::Done => {
                                    return Ok(state.finish(
                                        status::GOOD,
                                        "自检进行中：轮询 REQUEST SENSE 后完成（sense key 0）",
                                    ));
                                }
                                PollOutcome::Verdict(verdict) => {
                                    if let Some((token, message)) = verdict.terminal() {
                                        return Ok(state.finish(token, message));
                                    }
                                    // 只剩 UNIT ATTENTION：回到主循环重发（有界）。
                                    if unit_attention_retries >= 1 {
                                        return Ok(state.finish(
                                            status::SELF_TEST_UNIT_ATTENTION,
                                            "轮询中仍收到 UNIT ATTENTION，未能确认自检结果",
                                        ));
                                    }
                                    unit_attention_retries += 1;
                                }
                                PollOutcome::TimedOut => {
                                    return Ok(state.finish(
                                        status::SELF_TEST_TIMEOUT,
                                        format!(
                                            "自检进行中，但 {}s 有界超时内未完成轮询；\
                                             超时不是“不支持”",
                                            timeout_seconds
                                        ),
                                    ));
                                }
                                PollOutcome::Cancelled => {
                                    return Ok(state.finish(
                                        status::CANCELLED,
                                        "已取消：轮询 REQUEST SENSE 期间取消",
                                    ));
                                }
                                PollOutcome::TransportFailed(error) => return Err(error),
                            }
                        }
                        Verdict::UnitAttention => {
                            if unit_attention_retries >= 1 {
                                return Ok(state.finish(
                                    status::SELF_TEST_UNIT_ATTENTION,
                                    "重试后仍收到 UNIT ATTENTION，未能确认自检结果",
                                ));
                            }
                            unit_attention_retries += 1;
                            state.notes.push(SelfTestNote::new(
                                "unit_attention_retry",
                                "收到 UNIT ATTENTION：消费 Sense 后重试一次 SEND DIAGNOSTIC",
                            ));
                        }
                        verdict => {
                            // Unsupported / Failed / Busy / NotReady：终止性结论。
                            if let Some((token, message)) = verdict.terminal() {
                                return Ok(state.finish(token, message));
                            }
                        }
                    },
                    Err(SptiError::Timeout { .. }) => {
                        // SEND DIAGNOSTIC 已 GOOD：自检命令本身成功，REQUEST SENSE 超时只影响
                        // 残留错误读取，不推翻 GOOD，也不误报“不支持”。
                        state.notes.push(SelfTestNote::new(
                            "request_sense_timeout",
                            "SEND DIAGNOSTIC 已返回 GOOD，但 REQUEST SENSE 超时：按 GOOD 处理",
                        ));
                        return Ok(state.finish(
                            status::GOOD,
                            "SEND DIAGNOSTIC 返回 SCSI GOOD；REQUEST SENSE 超时（不改变 GOOD 结论）",
                        ));
                    }
                    Err(error) => {
                        state.notes.push(SelfTestNote::new(
                            "request_sense_failed",
                            format!("REQUEST SENSE 失败（不影响 GOOD 结论）：{error}"),
                        ));
                        return Ok(state.finish(
                            status::GOOD,
                            "SEND DIAGNOSTIC 返回 SCSI GOOD；REQUEST SENSE 失败（不改变 GOOD 结论）",
                        ));
                    }
                }
            }
            Err(SptiError::Timeout { .. }) => {
                // 内核 TimeOutValue 到期：有界超时结论；**不是**“不支持”。
                return Ok(state.finish(
                    status::SELF_TEST_TIMEOUT,
                    format!(
                        "SEND DIAGNOSTIC 在 {}s 有界超时内未完成（设备可能仍在校验）；\
                         超时不是“不支持”，可稍后重试",
                        timeout_seconds
                    ),
                ));
            }
            Err(error) => match classify_send_error(&error, &mut state) {
                SendVerdict::InProgress => {
                    state.notes.push(SelfTestNote::new(
                        "self_test_in_progress",
                        format!(
                            "设备报告自检进行中（NOT READY 0x04/0x09）：等待 {:?} 后重发 \
                             SEND DIAGNOSTIC",
                            options.poll_interval
                        ),
                    ));
                    if Instant::now() + options.poll_interval >= deadline {
                        return Ok(state.finish(
                            status::SELF_TEST_TIMEOUT,
                            format!(
                                "自检进行中，但已达 {}s 有界超时；超时不是“不支持”",
                                timeout_seconds
                            ),
                        ));
                    }
                    std::thread::sleep(options.poll_interval);
                }
                SendVerdict::UnitAttention => {
                    if unit_attention_retries >= 1 {
                        return Ok(state.finish(
                            status::SELF_TEST_UNIT_ATTENTION,
                            "重试后仍收到 UNIT ATTENTION，未能确认自检结果",
                        ));
                    }
                    unit_attention_retries += 1;
                    state.notes.push(SelfTestNote::new(
                        "unit_attention_retry",
                        "收到 UNIT ATTENTION：消费 Sense 后重试一次 SEND DIAGNOSTIC",
                    ));
                }
                SendVerdict::Terminal(verdict) => {
                    if let Some((token, message)) = verdict.terminal() {
                        return Ok(state.finish(token, message));
                    }
                }
                SendVerdict::TransportFailed(passthrough) => return Err(passthrough),
            },
        }
    }
}

/// 命令执行状态（内部）。
struct RunState {
    drive: String,
    device_path: String,
    started: Instant,
    timeout_seconds: u32,
    inquiry: Option<SelfTestInquiry>,
    raw: DriveSelfTestRaw,
    notes: Vec<SelfTestNote>,
    last_scsi_status: Option<u8>,
    last_sense: Option<SenseData>,
}

impl RunState {
    fn finish(self, status_token: &str, message: impl Into<String>) -> DriveSelfTestInfo {
        let status = status_token.to_string();
        let label = status_label(&status);
        let supported = supported_for(&status);
        DriveSelfTestInfo {
            drive: self.drive,
            device_path: self.device_path,
            supported,
            status_label: label.to_string(),
            status,
            sense_key: self.last_sense.map(|sense| sense.sense_key),
            sense_code: self.last_sense.map(|sense| {
                format!(
                    "0x{:02X}/0x{:02X}/0x{:02X}",
                    sense.sense_key, sense.asc, sense.ascq
                )
            }),
            scsi_status: self.last_scsi_status,
            elapsed_ms: elapsed_ms(self.started),
            timeout_seconds: self.timeout_seconds,
            inquiry: self.inquiry,
            raw: self.raw,
            message: message.into(),
            notes: self.notes,
        }
    }
}

/// 读取一次 `REQUEST SENSE(6)`；返回 `None` = 无 Sense（全 0/全零键）。
fn issue_request_sense(
    device: &mut dyn SptiTransport,
    state: &mut RunState,
) -> Result<Option<SenseData>, SptiError> {
    let (bytes, transfer) = device.read(&build_request_sense_cdb(), SENSE_BUFFER_LENGTH)?;
    let actual = transfer.data_transfer_length as usize;
    let length = if actual == 0 {
        bytes.len()
    } else {
        actual.min(bytes.len())
    };
    if length > 0 {
        state.raw.request_sense_hex = Some(hex_compact(&bytes[..length]));
    }
    let mut buffer = [0u8; SENSE_BUFFER_LENGTH];
    buffer[..length].copy_from_slice(&bytes[..length]);
    let sense = parse_sense(&buffer);
    if let Some(sense) = sense {
        state.last_sense = Some(sense);
    }
    Ok(sense)
}

/// 自检进行中：按固定间隔轮询 `REQUEST SENSE` 直到完成/判定/超时。
fn poll_sense_until_done(
    device: &mut dyn SptiTransport,
    state: &mut RunState,
    poll_interval: Duration,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> PollOutcome {
    let mut rounds = 0u32;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return PollOutcome::Cancelled;
        }
        if rounds >= MAX_SENSE_POLL_ROUNDS || Instant::now() >= deadline {
            return PollOutcome::TimedOut;
        }
        rounds += 1;
        std::thread::sleep(poll_interval);
        match issue_request_sense(device, state) {
            Ok(None) => return PollOutcome::Done,
            Ok(Some(sense)) => match classify_sense(Some(sense)) {
                Verdict::Good => return PollOutcome::Done,
                Verdict::InProgress => continue,
                verdict => return PollOutcome::Verdict(verdict),
            },
            Err(error) => return PollOutcome::TransportFailed(error),
        }
    }
}

enum PollOutcome {
    Done,
    Verdict(Verdict),
    TimedOut,
    Cancelled,
    TransportFailed(SptiError),
}

/// 单次 Sense 判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Good,
    InProgress,
    Unsupported,
    Failed,
    Busy,
    NotReady,
    UnitAttention,
}

impl Verdict {
    /// 终止性判定 → `(状态 token, 中文说明)`；`Good/InProgress/UnitAttention` 返回 `None`
    /// （UnitAttention 由调用方按重试预算处理）。
    fn terminal(self) -> Option<(&'static str, String)> {
        match self {
            Verdict::Unsupported => Some((
                status::SELF_TEST_UNSUPPORTED,
                "设备以 ILLEGAL REQUEST/INVALID FIELD 拒绝自检命令。这是**正常分支**：\
                 不是该品牌/USB 桥都支持 SEND DIAGNOSTIC 自检，不代表驱动器故障"
                    .to_string(),
            )),
            Verdict::Failed => Some((
                status::SELF_TEST_FAILED,
                "设备报告自检失败/硬件错误（见 Sense）".to_string(),
            )),
            Verdict::Busy => Some((
                status::SELF_TEST_BUSY,
                "设备忙（BUSY），未能完成自检；这不是“不支持”，可稍后重试".to_string(),
            )),
            Verdict::NotReady => Some((
                status::SELF_TEST_NOT_READY,
                "设备未就绪（无盘/托盘未关/初始化中）；未能判定是否支持，可稍后重试".to_string(),
            )),
            Verdict::Good | Verdict::InProgress | Verdict::UnitAttention => None,
        }
    }
}

/// SCSI status / Sense → 判定（`scsi_status` 只对非 CHECK CONDITION 生效）。
fn classify_sense(sense: Option<SenseData>) -> Verdict {
    let Some(sense) = sense else {
        return Verdict::Good;
    };
    match sense.sense_key {
        // NO SENSE：GOOD；仅当 ASC/ASCQ 也是 0 时才算干净通过。
        0x0 => {
            if sense.asc == 0x00 && sense.ascq == 0x00 {
                Verdict::Good
            } else {
                Verdict::Failed
            }
        }
        // NOT READY：0x04/0x09 = “logical unit not ready, self-test in progress”。
        0x2 => {
            if sense.asc == 0x04 && sense.ascq == 0x09 {
                Verdict::InProgress
            } else {
                Verdict::NotReady
            }
        }
        // ILLEGAL REQUEST：不支持该命令/字段（跨品牌/USB 桥的正常分支）。
        0x5 => Verdict::Unsupported,
        // UNIT ATTENTION：复位/换盘/电源状态变化；有界重试。
        0x6 => Verdict::UnitAttention,
        // 其余（RECOVERED/HARDWARE/MEDIUM ERROR、ABORTED COMMAND、VOLUME OVERFLOW…）→ 失败。
        _ => Verdict::Failed,
    }
}

/// SEND DIAGNOSTIC 传输错误 → 下一步动作。
enum SendVerdict {
    InProgress,
    UnitAttention,
    Terminal(Verdict),
    TransportFailed(SptiError),
}

fn classify_send_error(error: &SptiError, state: &mut RunState) -> SendVerdict {
    match error {
        SptiError::BadStatus {
            scsi_status,
            sense_key,
            asc,
            ascq,
            sense,
        } => {
            state.last_scsi_status = Some(*scsi_status);
            state.raw.send_diagnostic_sense_hex = Some(hex_compact(sense));
            let parsed = parse_sense(sense).unwrap_or(SenseData {
                response_code: sense[0] & 0x7F,
                sense_key: *sense_key,
                asc: *asc,
                ascq: *ascq,
            });
            state.last_sense = Some(parsed);
            match *scsi_status {
                // SCSI BUSY / RESERVATION CONFLICT / TASK SET FULL：设备忙，不是不支持。
                0x08 | 0x18 | 0x28 => SendVerdict::Terminal(Verdict::Busy),
                0x02 => match classify_sense(Some(parsed)) {
                    Verdict::Good => SendVerdict::Terminal(Verdict::Failed),
                    Verdict::InProgress => SendVerdict::InProgress,
                    Verdict::UnitAttention => SendVerdict::UnitAttention,
                    verdict => SendVerdict::Terminal(verdict),
                },
                _ => SendVerdict::Terminal(Verdict::Failed),
            }
        }
        SptiError::DeviceBusy { .. } => SendVerdict::Terminal(Verdict::Busy),
        SptiError::DeviceNotReady { .. } => SendVerdict::Terminal(Verdict::NotReady),
        other => SendVerdict::TransportFailed(other.clone()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 小工具
// ─────────────────────────────────────────────────────────────────────────────

fn elapsed_ms(started: Instant) -> u64 {
    let millis = started.elapsed().as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

/// 大写无分隔 HEX。
pub fn hex_compact(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02X}");
    }
    output
}

/// 大写空格分隔 HEX（CDB 展示）。
pub fn hex_spaced(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 3);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            output.push(' ');
        }
        let _ = write!(output, "{byte:02X}");
    }
    output
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（全部离线：MockTransport 脚本化，不打开真实设备）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::mock::{MockTransport, Scripted};
    use crate::scsi::spti::{SENSE_BUFFER_LENGTH, bad_status_error};

    const SELF_TEST_CDB: [u8; 6] = [0x1D, 0x04, 0x00, 0x00, 0x00, 0x00];
    const REQUEST_SENSE_CDB: [u8; 6] = [0x03, 0x00, 0x00, 0x00, 0x12, 0x00];

    fn parse_hex(text: &str) -> Vec<u8> {
        text.split_whitespace()
            .map(|token| u8::from_str_radix(token, 16).expect("fixture HEX"))
            .collect()
    }

    /// 真实 UD04 INQUIRY 字段（厂商/型号/固件版本来自真机；不含未采集的厂商自定义区）。
    fn ud04_inquiry() -> Vec<u8> {
        let bytes = parse_hex(include_str!("testdata/r135_ud04_inquiry_36.hex"));
        assert_eq!(bytes.len(), 36);
        bytes
    }

    /// 真实 UD04 `REQUEST SENSE` 响应：`70 00 00 00 00 00 00 0E ...`（key 0/ASC 0）。
    fn ud04_request_sense_good() -> Vec<u8> {
        let bytes = parse_hex(include_str!("testdata/r135_ud04_request_sense_good.hex"));
        assert_eq!(bytes.len(), REQUEST_SENSE_ALLOCATION);
        bytes
    }

    fn inquiry_cdb() -> Vec<u8> {
        build_inquiry_cdb().to_vec()
    }

    /// 30ms 有界超时（测试不等待；GOOD 路径不会 sleep） + 0 轮询间隔。
    fn options_no_wait() -> SelfTestOptions {
        SelfTestOptions {
            timeout: Duration::from_secs(120),
            poll_interval: Duration::ZERO,
        }
    }

    fn sense_bytes(key: u8, asc: u8, ascq: u8) -> [u8; SENSE_BUFFER_LENGTH] {
        let mut sense = [0u8; SENSE_BUFFER_LENGTH];
        sense[0] = 0x70;
        sense[2] = key;
        sense[7] = 0x0A;
        sense[12] = asc;
        sense[13] = ascq;
        sense
    }

    fn check_condition(key: u8, asc: u8, ascq: u8) -> SptiError {
        bad_status_error(0x02, sense_bytes(key, asc, ascq))
    }

    fn run_with(
        mock: &mut MockTransport,
        options: SelfTestOptions,
    ) -> DriveSelfTestInfo {
        let cancelled = AtomicBool::new(false);
        run_self_test(mock, 'f', options, &cancelled).expect("自检不应返回传输错误")
    }

    fn run(mock: &mut MockTransport) -> DriveSelfTestInfo {
        run_with(mock, options_no_wait())
    }

    // ── 真实 UD04 fixture / GOOD ────────────────────────────────────────────

    #[test]
    fn ud04_fixture_good_path_is_fully_reported() {
        // 真机顺序：INQUIRY → SEND DIAGNOSTIC → REQUEST SENSE（GOOD）。
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::none(&SELF_TEST_CDB),
            Scripted::in_data(&REQUEST_SENSE_CDB, ud04_request_sense_good()),
        ]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.drive, "F");
        assert_eq!(info.status, status::GOOD);
        assert_eq!(info.supported, Some(true));
        assert_eq!(info.status_label, status_label(status::GOOD));
        assert_eq!(info.sense_key, Some(0));
        assert_eq!(info.sense_code.as_deref(), Some("0x00/0x00/0x00"));
        assert_eq!(info.scsi_status, Some(0));
        assert_eq!(info.timeout_seconds, DEFAULT_TIMEOUT_SECONDS);
        let inquiry = info.inquiry.as_ref().expect("UD04 INQUIRY");
        assert_eq!(inquiry.vendor, "PIONEER");
        assert_eq!(inquiry.model, "BD-RW   BDR-UD04");
        assert_eq!(inquiry.revision, "1.14");
        assert!(inquiry.is_optical);
        // 原始证据：CDB 与 UD04 真机 REQUEST SENSE 0x0E 长度。
        assert_eq!(info.raw.send_diagnostic_cdb, "1D 04 00 00 00 00");
        assert_eq!(
            info.raw.inquiry_hex,
            "058000321F00000050494F4E4545522042442D52572020204244522D55443034312E3134"
        );
        assert_eq!(
            info.raw.request_sense_hex.as_deref(),
            Some("700000000000000E00000000000000000000")
        );
        // 只读：无 DATA-OUT；SEND DIAGNOSTIC 记录为无数据阶段。
        assert!(mock.writes.is_empty(), "自检不得发送 DATA-OUT");
        assert_eq!(mock.none_calls, vec![SELF_TEST_CDB.to_vec()]);
        assert_eq!(mock.calls.len(), 3, "INQUIRY + SEND DIAGNOSTIC + REQUEST SENSE");
    }

    #[test]
    fn request_sense_all_zero_means_good_without_sense() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::none(&SELF_TEST_CDB),
            Scripted::in_data(&REQUEST_SENSE_CDB, vec![0u8; REQUEST_SENSE_ALLOCATION]),
        ]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.status, status::GOOD);
        assert_eq!(info.supported, Some(true));
        assert_eq!(info.sense_key, None);
    }

    // ── 不支持（正常分支） ─────────────────────────────────────────────────

    #[test]
    fn illegal_request_invalid_field_maps_to_unsupported() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(check_condition(0x05, 0x24, 0x00)),
        ]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.status, status::SELF_TEST_UNSUPPORTED);
        assert_eq!(info.supported, Some(false));
        assert_eq!(info.sense_key, Some(0x05));
        assert_eq!(info.sense_code.as_deref(), Some("0x05/0x24/0x00"));
        assert_eq!(info.scsi_status, Some(0x02));
        assert!(info.message.contains("正常分支"), "{}", info.message);
        assert!(info.status_label.contains("不支持"), "{}", info.status_label);
        // CHECK CONDITION 的 32B Sense 原始字节保留。
        assert_eq!(
            info.raw.send_diagnostic_sense_hex.as_deref().map(str::len),
            Some(SENSE_BUFFER_LENGTH * 2)
        );
    }

    #[test]
    fn illegal_request_invalid_opcode_maps_to_unsupported() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(check_condition(0x05, 0x20, 0x00)),
        ]);
        let info = run(&mut mock);
        assert_eq!(info.status, status::SELF_TEST_UNSUPPORTED);
        assert_eq!(info.supported, Some(false));
        assert_eq!(info.sense_code.as_deref(), Some("0x05/0x20/0x00"));
    }

    // ── 忙 / 超时：绝不误报不支持 ────────────────────────────────────────────

    #[test]
    fn device_busy_is_not_unsupported() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(SptiError::DeviceBusy {
                win32: 32,
                operation: "SEND DIAGNOSTIC",
            }),
        ]);
        let info = run(&mut mock);
        assert_eq!(info.status, status::SELF_TEST_BUSY);
        assert_eq!(info.supported, None);
        assert!(info.message.contains("不是“不支持”"), "{}", info.message);
    }

    #[test]
    fn scsi_busy_status_is_busy_not_unsupported() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(bad_status_error(0x08, [0u8; SENSE_BUFFER_LENGTH])),
        ]);
        let info = run(&mut mock);
        assert_eq!(info.status, status::SELF_TEST_BUSY);
        assert_eq!(info.supported, None);
        assert_eq!(info.scsi_status, Some(0x08));
    }

    #[test]
    fn timeout_is_not_unsupported() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(SptiError::Timeout {
                win32: 121,
                operation: "SEND DIAGNOSTIC",
            }),
        ]);
        let info = run(&mut mock);
        assert_eq!(info.status, status::SELF_TEST_TIMEOUT);
        assert_eq!(info.supported, None);
        assert_eq!(info.timeout_seconds, DEFAULT_TIMEOUT_SECONDS);
        assert!(info.message.contains("不是“不支持”"), "{}", info.message);
    }

    #[test]
    fn request_sense_timeout_after_good_keeps_good() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::none(&SELF_TEST_CDB),
            Scripted::error(SptiError::Timeout {
                win32: 121,
                operation: "REQUEST SENSE",
            }),
        ]);
        let info = run(&mut mock);
        assert_eq!(info.status, status::GOOD, "GOOD 后 REQUEST SENSE 超时不得推翻 GOOD");
        assert_eq!(info.supported, Some(true));
        assert!(
            info.notes.iter().any(|note| note.code == "request_sense_timeout"),
            "{:?}",
            info.notes
        );
    }

    #[test]
    fn not_ready_is_not_unsupported() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(check_condition(0x02, 0x3A, 0x00)),
        ]);
        let info = run(&mut mock);
        assert_eq!(info.status, status::SELF_TEST_NOT_READY);
        assert_eq!(info.supported, None);
    }

    #[test]
    fn hardware_error_is_failed_and_supported() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(check_condition(0x04, 0x40, 0x00)),
        ]);
        let info = run(&mut mock);
        assert_eq!(info.status, status::SELF_TEST_FAILED);
        assert_eq!(info.supported, Some(true), "设备接受并执行了命令");
        assert_eq!(info.sense_key, Some(0x04));
    }

    // ── UNIT ATTENTION / 自检进行中轮询 ─────────────────────────────────────

    #[test]
    fn unit_attention_retries_once_then_good() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(check_condition(0x06, 0x29, 0x00)),
            Scripted::none(&SELF_TEST_CDB),
            Scripted::in_data(&REQUEST_SENSE_CDB, ud04_request_sense_good()),
        ]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.status, status::GOOD);
        assert!(
            info.notes.iter().any(|note| note.code == "unit_attention_retry"),
            "{:?}",
            info.notes
        );
        // 第一次 SEND DIAGNOSTIC 被 CHECK CONDITION 拒绝；UA 后重发一次（第二次成功）。
        assert_eq!(
            mock.calls.iter().filter(|cdb| cdb.as_slice() == SELF_TEST_CDB).count(),
            2,
            "UA 后必须重发一次 SEND DIAGNOSTIC"
        );
        assert_eq!(mock.none_calls.len(), 1, "只有成功的 SEND DIAGNOSTIC 进入无数据阶段记录");
    }

    #[test]
    fn unit_attention_twice_is_reported_without_claiming_support() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(check_condition(0x06, 0x29, 0x00)),
            Scripted::error(check_condition(0x06, 0x29, 0x00)),
        ]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.status, status::SELF_TEST_UNIT_ATTENTION);
        assert_eq!(info.supported, None);
    }

    #[test]
    fn self_test_in_progress_polls_request_sense() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::none(&SELF_TEST_CDB),
            // 第一次 REQUEST SENSE：NOT READY / self-test in progress（2/0x04/0x09）。
            Scripted::in_data(&REQUEST_SENSE_CDB, sense_bytes(0x02, 0x04, 0x09).to_vec()),
            // 轮询后完成：Sense 归零。
            Scripted::in_data(&REQUEST_SENSE_CDB, ud04_request_sense_good()),
        ]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.status, status::GOOD);
        assert_eq!(info.supported, Some(true));
        assert!(info.message.contains("轮询"), "{}", info.message);
        assert_eq!(mock.none_calls, vec![SELF_TEST_CDB.to_vec()]);
    }

    #[test]
    fn check_condition_self_test_in_progress_retries_send() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), ud04_inquiry()),
            Scripted::error(check_condition(0x02, 0x04, 0x09)),
            Scripted::none(&SELF_TEST_CDB),
            Scripted::in_data(&REQUEST_SENSE_CDB, ud04_request_sense_good()),
        ]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.status, status::GOOD);
        assert!(
            info.notes.iter().any(|note| note.code == "self_test_in_progress"),
            "{:?}",
            info.notes
        );
        assert_eq!(
            mock.calls.iter().filter(|cdb| cdb.as_slice() == SELF_TEST_CDB).count(),
            2,
            "进行中应重发一次 SEND DIAGNOSTIC"
        );
        assert_eq!(mock.none_calls.len(), 1);
    }

    // ── 非光驱 / 取消 ──────────────────────────────────────────────────────

    #[test]
    fn non_optical_drive_sends_no_diagnostic_command() {
        let mut inquiry = ud04_inquiry();
        inquiry[0] = 0x00; // 直接存取块设备，不是光驱。
        let mut mock = MockTransport::new(vec![Scripted::in_data(&inquiry_cdb(), inquiry)]);
        let info = run(&mut mock);
        mock.assert_finished();
        assert_eq!(info.status, status::NOT_OPTICAL_DRIVE);
        assert_eq!(info.supported, Some(false));
        assert!(info.inquiry.as_ref().is_some_and(|value| !value.is_optical));
        assert!(mock.none_calls.is_empty(), "非光驱不得收到 SEND DIAGNOSTIC");
        assert_eq!(mock.calls.len(), 1);
    }

    #[test]
    fn cancelled_before_any_command_touches_nothing() {
        let mut mock = MockTransport::new(Vec::new());
        let cancelled = AtomicBool::new(true);
        let info = run_self_test(&mut mock, 'F', options_no_wait(), &cancelled)
            .expect("取消是正常结果");
        assert_eq!(info.status, status::CANCELLED);
        assert_eq!(info.supported, None);
        assert!(info.inquiry.is_none());
        assert!(mock.calls.is_empty(), "取消时不得触碰设备");
    }

    // ── 选项 / 纯函数 / DTO 语义 ────────────────────────────────────────────

    #[test]
    fn timeout_option_is_bounded() {
        assert_eq!(
            SelfTestOptions::default().timeout_seconds(),
            DEFAULT_TIMEOUT_SECONDS
        );
        assert_eq!(SelfTestOptions::with_timeout_seconds(0).timeout_seconds(), 1);
        assert_eq!(
            SelfTestOptions::with_timeout_seconds(9999).timeout_seconds(),
            MAX_TIMEOUT_SECONDS
        );
        assert_eq!(
            SelfTestOptions {
                timeout: Duration::from_millis(1),
                poll_interval: Duration::ZERO,
            }
            .timeout_seconds(),
            1
        );
    }

    #[test]
    fn cdb_bytes_match_real_device_test() {
        assert_eq!(build_self_test_cdb(), [0x1D, 0x04, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(
            hex_spaced(&build_self_test_cdb()),
            "1D 04 00 00 00 00"
        );
        assert_eq!(
            build_request_sense_cdb(),
            [0x03, 0x00, 0x00, 0x00, 0x12, 0x00]
        );
    }

    #[test]
    fn supported_mapping_never_guesses_on_busy_or_timeout() {
        assert_eq!(supported_for(status::GOOD), Some(true));
        assert_eq!(supported_for(status::SELF_TEST_FAILED), Some(true));
        assert_eq!(supported_for(status::SELF_TEST_UNSUPPORTED), Some(false));
        assert_eq!(supported_for(status::NOT_OPTICAL_DRIVE), Some(false));
        for token in [
            status::SELF_TEST_BUSY,
            status::SELF_TEST_TIMEOUT,
            status::SELF_TEST_NOT_READY,
            status::SELF_TEST_UNIT_ATTENTION,
            status::CANCELLED,
            status::ERROR,
        ] {
            assert_eq!(supported_for(token), None, "{token} 不得判定为支持/不支持");
        }
    }

    #[test]
    fn every_status_has_chinese_label() {
        for token in [
            status::GOOD,
            status::SELF_TEST_UNSUPPORTED,
            status::SELF_TEST_FAILED,
            status::SELF_TEST_BUSY,
            status::SELF_TEST_TIMEOUT,
            status::SELF_TEST_NOT_READY,
            status::SELF_TEST_UNIT_ATTENTION,
            status::NOT_OPTICAL_DRIVE,
            status::CANCELLED,
            status::ERROR,
        ] {
            let label = status_label(token);
            assert_ne!(label, "未知状态", "{token}");
            assert!(!label.is_empty());
        }
        assert_eq!(status_label("NOT_A_STATUS"), "未知状态");
    }

    #[test]
    fn synthetic_result_never_claims_unsupported_for_unexecuted() {
        let info = DriveSelfTestInfo::synthetic(
            'f',
            status::ERROR,
            12,
            "helper 未运行：未执行自检",
        );
        assert_eq!(info.drive, "F");
        assert_eq!(info.status, status::ERROR);
        assert_eq!(info.supported, None);
        assert_eq!(info.elapsed_ms, 12);
        assert!(info.raw.request_sense_hex.is_none());
        let unsupported =
            DriveSelfTestInfo::synthetic('f', status::SELF_TEST_UNSUPPORTED, 0, "不支持");
        assert_eq!(unsupported.supported, Some(false));
    }
}

