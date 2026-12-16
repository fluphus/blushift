//! Pioneer 厂商 SCSI 页协议：INQUIRY / READ BUFFER `0xF1` / `0xF4` 解析，
//! PureRead / Quiet 写入命令构造与「写后读回」校验。
//!
//! 全部字节级事实来自用户实测 + 官方工具反汇编（`Pioneer-PureRead-Technical-Report.md`）：
//!
//! # 只读命令（安全）
//!
//! | 目的 | CDB（12 字节） | 方向/长度 | 说明 |
//! |---|---|---|---|
//! | INQUIRY | `12 00 00 00 FE 00 00 00 00 00 00 00` | IN 254 | vendor[8..16] / model[16..32] / rev[32..36] |
//! | INQUIRY VPD 0x80 | `12 01 80 00 FF 00 00 00 00 00 00 00` | IN 255 | 标准 SCSI「序列号」页（非 Pioneer 专属） |
//! | 身份页 F1 | `3C 02 F1 00 00 00 00 00 30 00 00 00` | IN 48 | READ BUFFER(10) mode=2 id=0xF1（**Pioneer 专属**） |
//! | 设置页 F4 | `3C 01 F4 00 00 00 00 01 00 00 00 00` | IN 256 | READ BUFFER(10) mode=1 id=0xF4（**Pioneer 专属**） |
//!
//! 注：READ/WRITE BUFFER(10) 的缓冲偏移是 bytes 3..6、分配长度/参数长度是 bytes 6..9
//! （24 位大端）；256 字节 = `00 01 00`，48 字节 = `00 00 30`，与实测 CDB 完全一致。
//!
//! # INQUIRY 厂商自定义区不是序列号
//!
//! 标准 INQUIRY 的 `[36..]` 是 SPC-4 **厂商自定义区**（`vendor_specific`），不是序列号。
//! BDR-211M 实测返回 `" 20/08/03"`——这是固件日期，示例序列号是 `FAKE00000001`（在 F1 页）。
//! 因此 [`InquiryData`] 不再提供 `serial`：标准序列号用 VPD Page `0x80`
//! （[`read_serial_number`]），Pioneer 机型也可用 F1 页的 [`CapabilityPage::serial`]。
//!
//! # F4 设置页字段（BDR-211M fw1.53 实测 dump：`FF FF 01 01 01 FE 01 00 …`）
//!
//! | 偏移 | 含义 | 取值 |
//! |---|---|---|
//! | 0 | speed limit 标志 | 0xFF=不限制（QPxTool 读取） |
//! | 2 | Quiet/Performance profile | 0=Standard / 1=Performance / 2=Quiet |
//! | 4 | PureRead enable 原始字节 | 0x01=ON / 0x00=OFF（UD04 未初始化 0xFF，**不算 ON**） |
//! | 5..7 | PureRead mode（LE16） | `0x01FE`=Perfect / `0x4008`=Master / `0x2000`=Off |
//!
//! [`PureReadSettings`] 同时保留 `enabled_raw: u8` 与严格的 `enabled: bool`
//! （`enabled_raw == 0x01`），避免把 UD04 未初始化值 `0xFF` 误报为 ON。
//!
//! # 写入命令（显式风险，默认不执行）
//!
//! | 目的 | CDB | 数据 | 生效范围 |
//! |---|---|---|---|
//! | PureRead 设置 | `3B 01 FA 00 00 00 00 01 00 00 00 00` | OUT 256：`01 80 <en> <lo> <hi> 00…` | **立即写入光驱非易失配置（NV）** |
//! | Quiet/Performance（临时） | `BB 04 FF FF 00 00 00 00 00 00 80\|profile 00` | 无 | RAM（不写 NV，默认推荐） |
//! | Quiet/Performance（持久） | `BB 0C FF FF 00 00 00 00 00 00 C0\|profile 00` | 无 | **写光驱 NV** |
//!
//! **重要**：PureRead 的 `0x3B/0xFA` 记录写没有找到 Volatile 变体，写入即落非易失配置；
//! 而 BDR-UD04 固件没有 PureRead 实现，会「SCSI 成功但静默忽略」。因此写入口遵循：
//!
//! 1. **身份门禁**：先 INQUIRY，非光驱 → [`SptiError::NotOpticalDrive`]，
//!    非 Pioneer 光驱 → [`SptiError::NotPioneerDrive`]，**绝不发任何厂商写命令**；
//! 2. **能力门禁（R129）**：读 F4 后用 [`pure_read_support`] 判定是否支持 PureRead；
//!    未初始化/非规范（UD04 `mode=0xFFFF`、`enabled_raw=0xFF`）→
//!    [`SptiError::PureReadUnsupported`]（`PURE_READ_UNSUPPORTED`，**零写 CDB**）。
//!    读 F4 失败/设备忙不会被误判为“不支持”，按真实错误返回；
//! 3. **readback-first**：先 [`read_settings_f4`]；目标已生效则零写入，返回
//!    [`WriteOutcome::Unchanged`]；
//! 4. **写后强校验**：写完立刻读回 F4 精确比对，不匹配返回 [`WriteError::Readback`]；
//! 5. 返回 [`WriteOutcome::Changed`] 携带写前 `before`（恢复点）与写后 `after`；
//! 6. NV 写入口必须传入 [`NvWriteToken`]（用户明确确认的语义令牌；替代原 `unsafe fn`），
//!    不再公开任意 `RawMode` 的裸写函数。
//!
//! 另注：Quiet 命令（`0xBB`）的 bytes 2..4 固定为 `FF FF`（不限制读速），因此
//! **任何一次 Quiet/Performance 设置都会把读速限制重置为「无限制」**（与本模块
//! 提供的 `build_quiet_cdb_with_speed_limit` 的 speed-limit 变体相反）。
//!
//! 所有测试只覆盖纯构造/解析/校验与脚本化 mock；不打开任何真实设备。

use super::spti::{SptiError, SptiTransport};
use super::{PureReadMode, SpeedProfile};

/// INQUIRY opcode。
pub const INQUIRY_OPCODE: u8 = 0x12;
/// READ BUFFER(10) opcode。
pub const READ_BUFFER_OPCODE: u8 = 0x3C;
/// WRITE BUFFER(10) opcode。
pub const WRITE_BUFFER_OPCODE: u8 = 0x3B;
/// SET CD SPEED（Pioneer 扩展 Quiet/Performance）opcode。
pub const SET_CD_SPEED_OPCODE: u8 = 0xBB;

/// INQUIRY 分配长度（与官方工具一致，0xFE=254；部分光驱会返回 36 字节）。
pub const INQUIRY_ALLOCATION_LENGTH: usize = 254;
/// INQUIRY 标准响应最小长度（SPC-4）：
/// peripheral[0] / additional length[4] / vendor[8..16] / model[16..32] / revision[32..36]。
pub const MIN_INQUIRY_LENGTH: usize = 36;

/// VPD Page `0x80`（Serial Number）。
pub const VPD_SERIAL_NUMBER_PAGE: u8 = 0x80;
/// VPD Page 0x80 的 INQUIRY 分配长度（1 字节字段，0xFF=255）。
pub const VPD_SERIAL_ALLOCATION_LENGTH: u8 = 0xFF;

/// 身份页（F1）缓冲 ID。
pub const CAPABILITY_PAGE_ID: u8 = 0xF1;
/// 身份页读取模式（READ BUFFER mode 2 = Data）。
pub const CAPABILITY_PAGE_MODE: u8 = 0x02;
/// 身份页长度（48 字节）。
pub const CAPABILITY_PAGE_LENGTH: usize = 48;

/// 设置页（F4）缓冲 ID。
pub const SETTINGS_PAGE_ID: u8 = 0xF4;
/// 设置页读取模式（READ BUFFER mode 1 = Vendor specific）。
pub const SETTINGS_PAGE_MODE: u8 = 0x01;
/// 设置页长度（256 字节）。
pub const SETTINGS_PAGE_LENGTH: usize = 256;

/// READ BUFFER CDB byte 1 的 mode 上限（SPC-4 高 3 位为保留位）。
pub const MAX_READ_BUFFER_MODE: u8 = 0x1F;

/// PureRead 记录写入的缓冲 ID（WRITE BUFFER mode 1，buffer id 0xFA）。
pub const PURE_READ_RECORD_BUFFER_ID: u8 = 0xFA;
/// PureRead 记录写入模式（WRITE BUFFER mode 1）。
pub const PURE_READ_RECORD_MODE: u8 = 0x01;
/// PureRead 记录 tag：payload[0..2] 小端 = `01 80`，即 0x8001。
pub const PURE_READ_RECORD_TAG: u16 = 0x8001;

/// READ BUFFER 单次分配长度上限（24 位字段）。
pub const MAX_READ_BUFFER_ALLOCATION: usize = 0xFF_FFFF;

/// F4[4] 的规范「PureRead ON」字节（0x01；其它值如 UD04 的 0xFF 不算 ON）。
pub const PURE_READ_ENABLED_ON: u8 = 0x01;

/// PureRead 能力判定为「支持」的稳定原因码（DTO/日志；与错误码区分）。
pub const PURE_READ_SUPPORTED_CODE: &str = "SUPPORTED";
/// PureRead 能力判定为「不支持」的稳定错误码（写前强门禁拒绝，零写 CDB）。
pub const PURE_READ_UNSUPPORTED_CODE: &str = "PURE_READ_UNSUPPORTED";

/// Quiet profile 值：Standard（QPxTool `PIO_SILENT_STD`）。
pub const QUIET_PROFILE_STANDARD: u8 = 0x00;
/// Quiet profile 值：Performance（QPxTool `PIO_SILENT_PERF`）。
pub const QUIET_PROFILE_PERFORMANCE: u8 = 0x01;
/// Quiet profile 值：Quiet（QPxTool `PIO_SILENT_QUIET`）。
pub const QUIET_PROFILE_QUIET: u8 = 0x02;

/// SET CD SPEED CDB 的 transient 字节 1（不写 NV）。
pub const SET_CD_SPEED_TRANSIENT: u8 = 0x04;
/// SET CD SPEED CDB 的 persist 字节 1（写 NV）。
pub const SET_CD_SPEED_PERSIST: u8 = 0x0C;
/// SET CD SPEED byte 10 的 transient 基值。
pub const SET_CD_SPEED_TRANSIENT_FLAG: u8 = 0x80;
/// SET CD SPEED byte 10 的 persist 基值。
pub const SET_CD_SPEED_PERSIST_FLAG: u8 = 0xC0;

/// PureRead 模式的原始 16 位编码（F4[5..7] 小端 / 写入 payload[3..5] 小端）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RawMode(pub u16);

impl RawMode {
    /// Perfect Mode：`0x01FE`（payload `FE 01`）。
    pub const PERFECT: Self = Self(0x01FE);
    /// Master Mode：`0x4008`（payload `08 40`）。
    pub const MASTER: Self = Self(0x4008);
    /// 关闭（写记录 `00 20`，读回 `00 20` → `0x2000`）。
    pub const OFF: Self = Self(0x2000);

    /// 原始 16 位值。
    pub const fn value(self) -> u16 {
        self.0
    }

    /// 小端字节（写入 payload 与 F4[5..7] 的顺序）。
    pub const fn to_le_bytes(self) -> [u8; 2] {
        self.0.to_le_bytes()
    }

    /// 从小端字节构造。
    pub const fn from_le_bytes(bytes: [u8; 2]) -> Self {
        Self(u16::from_le_bytes(bytes))
    }

    /// 是否为已知的三种值（UD04 未初始化页读出 `0xFFFF` → false）。
    pub const fn is_known(self) -> bool {
        self.0 == Self::PERFECT.0 || self.0 == Self::MASTER.0 || self.0 == Self::OFF.0
    }

    /// 人类可读名称（日志/UI）。
    pub const fn name(self) -> &'static str {
        if self.0 == Self::PERFECT.0 {
            "Perfect"
        } else if self.0 == Self::MASTER.0 {
            "Master"
        } else if self.0 == Self::OFF.0 {
            "Off"
        } else {
            "Unknown"
        }
    }
}

/// 解析后的 F4 设置页（保留原始 256 字节，便于备份/恢复/诊断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PureReadSettings {
    /// F4 原始 256 字节（写 NV 前必须保存为恢复点）。
    pub raw: [u8; SETTINGS_PAGE_LENGTH],
    /// F4[0]：speed limit 标志（QPxTool 读取；实测 0xFF=不限制）。
    pub speed_limit_flag: u8,
    /// F4[2]：Quiet/Performance profile（0=Standard / 1=Performance / 2=Quiet）。
    pub quiet_profile: u8,
    /// F4[4] 的**原始**使能字节（保留 0x00/0x01/0xFF 的区分）。
    pub enabled_raw: u8,
    /// F4[4] 是否严格等于规范值 `0x01`（UD04 未初始化的 0xFF → false）。
    pub enabled: bool,
    /// F4[5..7]：PureRead 模式 LE16。
    pub mode: RawMode,
}

impl PureReadSettings {
    /// 从 F4 原始页解析（纯函数）。
    pub fn from_f4_page(raw: [u8; SETTINGS_PAGE_LENGTH]) -> Self {
        let enabled_raw = raw[4];
        Self {
            speed_limit_flag: raw[0],
            quiet_profile: raw[2],
            enabled_raw,
            enabled: enabled_raw == PURE_READ_ENABLED_ON,
            mode: RawMode::from_le_bytes([raw[5], raw[6]]),
            raw,
        }
    }

    /// PureRead 模式原始值。
    pub const fn mode_value(&self) -> u16 {
        self.mode.0
    }

    /// 模式名（Perfect/Master/Off/Unknown）。
    pub const fn mode_name(&self) -> &'static str {
        self.mode.name()
    }

    /// 该页的 PureRead 模式字段是否已被固件初始化（UD04 的 `0xFFFF` → false）。
    pub const fn is_initialized(&self) -> bool {
        self.mode.is_known()
    }

    /// Quiet profile 名称（0/1/2；其它值 Unknown）。
    pub const fn quiet_profile_name(&self) -> &'static str {
        match self.quiet_profile {
            QUIET_PROFILE_STANDARD => "Standard",
            QUIET_PROFILE_PERFORMANCE => "Performance",
            QUIET_PROFILE_QUIET => "Quiet",
            _ => "Unknown",
        }
    }

    /// 日志/UI 摘要（不解析未知字段；保留 `enabled_raw` 十六进制以区分 0x01/0xFF）。
    pub fn summary(&self) -> String {
        format!(
            "PureRead={} (enabled_raw=0x{:02X}, mode={}, 0x{:04X}), QuietProfile={} (0x{:02X}), SpeedLimit=0x{:02X}, initialized={}",
            if self.enabled { "ON" } else { "OFF" },
            self.enabled_raw,
            self.mode_name(),
            self.mode_value(),
            self.quiet_profile_name(),
            self.quiet_profile,
            self.speed_limit_flag,
            self.is_initialized(),
        )
    }
}

/// **PureRead 能力判定（纯函数）**：只基于成功读取的 F4 字段，不发送任何设备命令。
///
/// 判定规则（R129）：
///
/// 1. `mode_known`：`F4[5..7]` 必须是已知三种值之一（Perfect `0x01FE` / Master `0x4008` /
///    Off `0x2000`）。UD04 未初始化读出 `0xFFFF` → **不支持**；
/// 2. `enabled_raw`：`F4[4]` 必须是 `0x00` 或 `0x01`。UD04 未初始化读出 `0xFF` → **不支持**；
/// 3. 两者都成立 → 支持（当前模式可为 Perfect/Master/Off 任意一种）。
///
/// 「读 F4 失败/设备忙」不会产生本结构：调用方必须先把读错误如实返回，不能误判为不支持。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PureReadSupport {
    /// 是否支持 PureRead（= 模式已知且使能字节规范）。
    pub supported: bool,
    /// 中文原因（日志/UI 直接展示）。
    pub reason: String,
    /// 模式字段是否已初始化（等同 [`Self::mode_known`]，保留给 DTO 逐字段展示）。
    pub initialized: bool,
    /// 模式字段是否为已知三种值之一。
    pub mode_known: bool,
    /// F4[4] 原始使能字节（保留 0x00/0x01/0xFF 的区分）。
    pub enabled_raw: u8,
    /// F4[5..7] 解析出的模式原始值（未初始化时通常是 `RawMode(0xFFFF)`）。
    pub mode: RawMode,
}

impl PureReadSupport {
    /// 稳定原因码：支持 → `SUPPORTED`；不支持 → `PURE_READ_UNSUPPORTED`。
    pub const fn status_code(&self) -> &'static str {
        if self.supported {
            PURE_READ_SUPPORTED_CODE
        } else {
            PURE_READ_UNSUPPORTED_CODE
        }
    }

    /// F4 模式原始值（`0xFFFF` = 未初始化）。
    pub const fn mode_value(&self) -> u16 {
        self.mode.value()
    }

    /// 一行摘要（日志/错误 detail）。
    pub fn summary(&self) -> String {
        format!(
            "supported={} reason_code={} mode=0x{:04X} ({}) enabled_raw=0x{:02X} initialized={}",
            self.supported,
            self.status_code(),
            self.mode_value(),
            self.mode.name(),
            self.enabled_raw,
            self.initialized,
        )
    }
}

impl PureReadSettings {
    /// 当前 F4 设置是否支持 PureRead（纯能力判定；不发送命令）。
    pub fn pure_read_support(&self) -> PureReadSupport {
        pure_read_support(self.enabled_raw, self.mode)
    }
}

/// 由 F4 字段判定 PureRead 能力（纯函数，零 I/O）。
///
/// 供 [`PureReadSettings::pure_read_support`] 与 helper/app 两侧的 DTO 派生共用，
/// 保证「写前门禁」和「UI 展示」是**同一套判定**。
pub fn pure_read_support(enabled_raw: u8, mode: RawMode) -> PureReadSupport {
    let mode_known = mode.is_known();
    let enabled_raw_known = enabled_raw == 0x00 || enabled_raw == PURE_READ_ENABLED_ON;
    let supported = mode_known && enabled_raw_known;
    let reason = if !mode_known {
        format!(
            "F4 PureRead 模式字段未初始化（mode=0x{:04X}）：固件未实现 PureRead（如 BDR-UD04）",
            mode.value(),
        )
    } else if !enabled_raw_known {
        format!("F4[4] 使能字节为非规范值 0x{enabled_raw:02X}（期望 0x00/0x01）：PureRead 未初始化")
    } else {
        format!(
            "F4 PureRead 字段已初始化（mode={}，0x{:04X}；enabled_raw=0x{enabled_raw:02X}）",
            mode.name(),
            mode.value(),
        )
    };
    PureReadSupport {
        supported,
        reason,
        initialized: mode_known,
        mode_known,
        enabled_raw,
        mode,
    }
}

///
/// 说明：PureRead 没有专门的能力页；第三方工具是「读 F4 + 写记录 + 读回校验」判断支持，
/// 本结构只提供身份/平台信息用于诊断与机型清单匹配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityPage {
    /// F1 原始 48 字节。
    pub raw: [u8; CAPABILITY_PAGE_LENGTH],
    /// F1[0..16]：驱动器序列号（如 `FAKE00000001`）。
    pub serial: String,
    /// F1[16..24]：平台码（如 `SAT 8801` / UD04 的 `SAT 8A10`）。
    pub platform: String,
    /// F1[24..32]：内核/固件 ID（如 `ID60` / UD04 的 `GENERAL`）。
    pub kernel_id: String,
    /// F1[32..40]：主固件 ID（如 `ID60` / UD04 的 `GENERAL`）。
    pub firmware_id: String,
    /// F1[40..44]：版本/型号组（实测 `0000`）。
    pub version: String,
}

impl CapabilityPage {
    /// 平台码看起来是 Pioneer SATA 平台（`SAT xxxx`）。
    pub fn is_pioneer_platform(&self) -> bool {
        self.platform.starts_with("SAT ")
    }

    /// 日志/UI 摘要。
    pub fn summary(&self) -> String {
        format!(
            "serial={}, platform={}, kernel={}, firmware={}, version={}",
            self.serial, self.platform, self.kernel_id, self.firmware_id, self.version
        )
    }
}

/// 解析后的 INQUIRY 数据（vendor 8B / model 16B / revision 4B + 厂商自定义区）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InquiryData {
    /// INQUIRY[0] 低 5 位：外设类型（0x05=CD/DVD/BD 光驱）。
    pub peripheral: u8,
    /// INQUIRY[8..16]：厂商 ID（如 `PIONEER`）。
    pub vendor: String,
    /// INQUIRY[16..32]：型号（如 `BD-RW   BDR-211M`，保留制造商内嵌空格）。
    pub model: String,
    /// INQUIRY[32..36]：固件版本（如 `1.53`）。
    pub revision: String,
    /// INQUIRY[36..]：**厂商自定义区**（SPC-4 vendor specific；已 trim）。
    ///
    /// 不是序列号！BDR-211M 返回 `" 20/08/03"`（trim 后 `20/08/03`），是厂商区里的
    /// 固件日期；标准序列号请用 [`read_serial_number`]（VPD Page 0x80）或
    /// Pioneer F1 页的 [`CapabilityPage::serial`]。
    pub vendor_specific: Option<String>,
}

impl InquiryData {
    /// 光驱外设类型。
    pub const PERIPHERAL_CDROM: u8 = 0x05;

    /// 是否光驱（外设类型 0x05）。
    pub const fn is_optical(&self) -> bool {
        self.peripheral == Self::PERIPHERAL_CDROM
    }

    /// 是否 Pioneer（vendor 忽略大小写等于 `PIONEER`）。
    pub fn is_pioneer(&self) -> bool {
        self.vendor.eq_ignore_ascii_case("PIONEER")
    }

    /// 展示名（`PIONEER BD-RW   BDR-211M 1.53`）。
    pub fn display_name(&self) -> String {
        format!("{} {} {}", self.vendor, self.model, self.revision)
            .trim()
            .to_string()
    }
}

/// 构造 INQUIRY CDB（分配长度 0xFE=254）。
pub const fn build_inquiry_cdb() -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = INQUIRY_OPCODE;
    // INQUIRY 的分配长度只有 1 字节（byte 4）。
    cdb[4] = INQUIRY_ALLOCATION_LENGTH as u8;
    cdb
}

/// 构造标准 INQUIRY VPD Page `0x80`（Serial Number）CDB：
/// `12 01 80 00 FF 00 00 00 00 00 00 00`。
pub const fn build_vpd_serial_cdb() -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = INQUIRY_OPCODE;
    // byte 1 bit0 = EVPD（Enable Vital Product Data）。
    cdb[1] = 0x01;
    cdb[2] = VPD_SERIAL_NUMBER_PAGE;
    cdb[4] = VPD_SERIAL_ALLOCATION_LENGTH;
    cdb
}

/// 构造 READ BUFFER(10) CDB（`buffer_id` + `mode` + 24 位大端分配长度）。
///
/// 返回 `None` 表示参数非法：分配长度必须 1..=0xFFFFFF，`mode` 必须 <= 0x1F
/// （SPC-4 中 byte 1 高 3 位为保留位）。
pub fn build_read_buffer_cdb(
    buffer_id: u8,
    mode: u8,
    allocation_length: usize,
) -> Option<[u8; 12]> {
    if allocation_length == 0 || allocation_length > MAX_READ_BUFFER_ALLOCATION {
        return None;
    }
    if mode > MAX_READ_BUFFER_MODE {
        return None;
    }
    let length = allocation_length as u32;
    let mut cdb = [0u8; 12];
    cdb[0] = READ_BUFFER_OPCODE;
    cdb[1] = mode;
    cdb[2] = buffer_id;
    // bytes 3..6 = buffer offset（0）；bytes 6..9 = allocation length（24 位大端）。
    cdb[6] = ((length >> 16) & 0xFF) as u8;
    cdb[7] = ((length >> 8) & 0xFF) as u8;
    cdb[8] = (length & 0xFF) as u8;
    Some(cdb)
}

/// 构造 PureRead 记录写入 CDB：`3B 01 FA 00 00 00 00 01 00 00 00 00`（OUT 256）。
///
/// **这是 NV 写入命令的 CDB**；数据由 [`build_pure_read_record_payload`] 构造。
/// 只允许经由收窄后的 [`nv_write_pure_read_mode`] 使用。
pub const fn build_pure_read_write_cdb() -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = WRITE_BUFFER_OPCODE;
    cdb[1] = PURE_READ_RECORD_MODE;
    cdb[2] = PURE_READ_RECORD_BUFFER_ID;
    // bytes 6..9 = parameter list length = 0x000100 = 256（24 位大端）。
    cdb[7] = 0x01;
    cdb
}

/// 构造 PureRead 记录写入 payload（256 字节）：
/// `[0]=0x01, [1]=0x80（tag 0x8001 LE）, [2]=enable, [3..5]=mode LE16, 其余 0`。
pub fn build_pure_read_record_payload(enabled: bool, mode: RawMode) -> [u8; SETTINGS_PAGE_LENGTH] {
    let mut payload = [0u8; SETTINGS_PAGE_LENGTH];
    payload[0] = (PURE_READ_RECORD_TAG & 0xFF) as u8;
    payload[1] = (PURE_READ_RECORD_TAG >> 8) as u8;
    payload[2] = u8::from(enabled);
    let [mode_lo, mode_hi] = mode.to_le_bytes();
    payload[3] = mode_lo;
    payload[4] = mode_hi;
    payload
}

/// 构造 Pioneer Quiet/Performance 的 SET CD SPEED CDB（0xBB 扩展）。
///
/// - `persist=false`（默认推荐）：`BB 04 FF FF … 80|profile 00`，**不写 NV**（RAM 生效）；
/// - `persist=true`：`BB 0C FF FF … C0|profile 00`，**写光驱 NV**。
///
/// 注意：bytes 2..4 固定 `FF FF` = 不限制读速，所以这条命令会把读速限制重置为无限制。
pub fn build_quiet_cdb(profile: SpeedProfile, persist: bool) -> [u8; 12] {
    build_quiet_cdb_with_speed_limit(profile, persist, false)
}

/// 同 [`build_quiet_cdb`]，额外控制读速限制（`speed_limit=true` 时 bytes 2..4 = `00 00`）。
pub fn build_quiet_cdb_with_speed_limit(
    profile: SpeedProfile,
    persist: bool,
    speed_limit: bool,
) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = SET_CD_SPEED_OPCODE;
    cdb[1] = if persist {
        SET_CD_SPEED_PERSIST
    } else {
        SET_CD_SPEED_TRANSIENT
    };
    // QPxTool：limit ? 0x00 : 0xFF；0xFFFF = 不限制读速。
    let speed_field = if speed_limit { 0x00 } else { 0xFF };
    cdb[2] = speed_field;
    cdb[3] = speed_field;
    let persist_flag = if persist {
        SET_CD_SPEED_PERSIST_FLAG
    } else {
        SET_CD_SPEED_TRANSIENT_FLAG
    };
    cdb[10] = persist_flag | profile.raw_value();
    cdb
}

/// [`PureReadMode`] → 写入记录用的 `(enable, RawMode)`。
pub const fn pure_read_record(mode: PureReadMode) -> (bool, RawMode) {
    match mode {
        PureReadMode::Off => (false, RawMode::OFF),
        PureReadMode::Perfect => (true, RawMode::PERFECT),
        PureReadMode::Master => (true, RawMode::MASTER),
    }
}

impl PureReadMode {
    /// 写入记录时 enable 字节。
    pub const fn enabled(self) -> bool {
        pure_read_record(self).0
    }

    /// 写入记录时 mode 字节。
    pub const fn raw_mode(self) -> RawMode {
        pure_read_record(self).1
    }

    /// 从 F4 设置页反推模式（未初始化/不一致时返回 `None`；`enabled` 采用严格 0x01 语义）。
    pub fn from_settings(settings: &PureReadSettings) -> Option<Self> {
        match (settings.enabled, settings.mode_value()) {
            (true, 0x01FE) => Some(Self::Perfect),
            (true, 0x4008) => Some(Self::Master),
            (false, 0x2000) => Some(Self::Off),
            _ => None,
        }
    }
}

impl SpeedProfile {
    /// QPxTool `silent` 原始值：Standard=0 / Performance=1 / Quiet=2。
    pub const fn raw_value(self) -> u8 {
        match self {
            Self::Standard => QUIET_PROFILE_STANDARD,
            Self::Performance => QUIET_PROFILE_PERFORMANCE,
            Self::Quiet => QUIET_PROFILE_QUIET,
        }
    }

    /// 名称（日志/UI）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Performance => "Performance",
            Self::Quiet => "Quiet",
        }
    }
}

// ---------------------------------------------------------------------------
// 纯解析函数（无设备 I/O）
// ---------------------------------------------------------------------------

/// 固定长度 SCSI ASCII 字段：截到首个 NUL，去**尾部**空白，保留内部空格。
fn ascii_field(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end])
        .trim_end()
        .to_string()
}

/// 同 [`ascii_field`]，但去掉**首尾**空白（INQUIRY 厂商区/VPD 序列号常有前导空格）。
fn ascii_field_trimmed(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

/// 解析 254/36 字节 INQUIRY 响应（纯函数，不访问设备）。
///
/// `bytes` 必须是按驱动上报的实际长度裁剪后的切片：`[4]` 的 `Additional Length`
/// 只对实际返回的字节有意义，传入零填充缓冲会把厂商区误解析成垃圾。
pub fn parse_inquiry_response(bytes: &[u8]) -> Result<InquiryData, SptiError> {
    if bytes.len() < MIN_INQUIRY_LENGTH {
        return Err(SptiError::ShortTransfer {
            expected: MIN_INQUIRY_LENGTH,
            actual: bytes.len(),
        });
    }
    Ok(InquiryData {
        peripheral: bytes[0] & 0x1F,
        vendor: ascii_field(&bytes[8..16]),
        model: ascii_field(&bytes[16..32]),
        revision: ascii_field(&bytes[32..36]),
        vendor_specific: parse_inquiry_vendor_specific(bytes),
    })
}

/// 解析 INQUIRY 厂商自定义区 `[36..]`（SPC-4 vendor specific；BDR-211M = 固件日期）。
///
/// SPC-4 的 `Additional Length`（byte 4）表示 byte 4 之后的字节数；`5 + additional`
/// 超过标准 36 字节才认为存在厂商区。内容为空或非可打印 ASCII 时返回 `None`。
fn parse_inquiry_vendor_specific(bytes: &[u8]) -> Option<String> {
    let additional = *bytes.get(4)? as usize;
    let declared_total = 5usize.saturating_add(additional);
    if declared_total <= MIN_INQUIRY_LENGTH || bytes.len() <= MIN_INQUIRY_LENGTH {
        return None;
    }
    let end = declared_total.min(bytes.len());
    let candidate = ascii_field_trimmed(&bytes[MIN_INQUIRY_LENGTH..end]);
    if candidate.is_empty()
        || !candidate
            .chars()
            .all(|character| character.is_ascii_graphic() || character == ' ')
    {
        return None;
    }
    Some(candidate)
}

/// 解析标准 VPD Page `0x80`（Serial Number）响应（纯函数）。
///
/// 页头：peripheral[0] / page code[1] / 页长度 BE u16 [2..4] / serial ASCII [4..]。
/// 页码不匹配、长度为 0、内容为空或非可打印 ASCII 时返回 `None`。
pub fn parse_vpd_serial_number(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 || bytes[1] != VPD_SERIAL_NUMBER_PAGE {
        return None;
    }
    let page_length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
    if page_length == 0 {
        return None;
    }
    let end = 4 + page_length.min(bytes.len() - 4);
    let candidate = ascii_field_trimmed(&bytes[4..end]);
    if candidate.is_empty()
        || !candidate
            .chars()
            .all(|character| character.is_ascii_graphic() || character == ' ')
    {
        return None;
    }
    Some(candidate)
}

/// 解析 F1 身份页（纯函数）。
pub fn parse_capability_f1(raw: &[u8; CAPABILITY_PAGE_LENGTH]) -> CapabilityPage {
    CapabilityPage {
        raw: *raw,
        serial: ascii_field(&raw[0..16]),
        platform: ascii_field(&raw[16..24]),
        kernel_id: ascii_field(&raw[24..32]),
        firmware_id: ascii_field(&raw[32..40]),
        version: ascii_field(&raw[40..44]),
    }
}

// ---------------------------------------------------------------------------
// 设备读类 API（只读；真实设备 I/O 经 SptiTransport）
// ---------------------------------------------------------------------------

/// 发送 INQUIRY 并解析（**只读命令**）。
///
/// 按 `DataTransferLength`（驱动上报的实际长度）裁剪后再解析；驱动上报 0 时
/// （部分桥接芯片不填该字段）回退为信任整个缓冲，与 PS1 参考实现行为一致。
pub fn inquiry(device: &mut dyn SptiTransport) -> Result<InquiryData, SptiError> {
    let cdb = build_inquiry_cdb();
    let (data, transfer) = device.read(&cdb, INQUIRY_ALLOCATION_LENGTH)?;
    let actual = transfer.data_transfer_length as usize;
    if actual != 0 && actual < MIN_INQUIRY_LENGTH {
        return Err(SptiError::ShortTransfer {
            expected: MIN_INQUIRY_LENGTH,
            actual,
        });
    }
    let slice_length = if actual == 0 {
        data.len()
    } else {
        actual.min(data.len())
    };
    parse_inquiry_response(&data[..slice_length])
}

/// 读 READ BUFFER 页（只读）：`3C <mode> <buffer_id> 00 00 00 <len24>`。
///
/// 用 `DataTransferLength` 做**短传输检测**：驱动上报 0 或小于请求长度都返回
/// [`SptiError::ShortTransfer`]，绝不把零填充缓冲当作合法页（否则 F4[2]==0 会让
/// `verify_quiet_profile(Standard)` 误判成功、写前备份也会保存全 0 废页）。
pub fn read_buffer_page(
    device: &mut dyn SptiTransport,
    buffer_id: u8,
    mode: u8,
    size: usize,
) -> Result<Vec<u8>, SptiError> {
    let Some(cdb) = build_read_buffer_cdb(buffer_id, mode, size) else {
        return Err(SptiError::InvalidRequest {
            detail: "READ BUFFER 分配长度必须在 1..=0xFFFFFF 之间且 mode<=0x1F",
        });
    };
    let (mut data, transfer) = device.read(&cdb, size)?;
    let actual = transfer.data_transfer_length as usize;
    if actual == 0 || actual < size {
        return Err(SptiError::ShortTransfer {
            expected: size,
            actual,
        });
    }
    data.truncate(size);
    Ok(data)
}

/// 读身份页 F1（48 字节，只读；**Pioneer 厂商专用**）。
///
/// 调用方必须先确认目标是 Pioneer 光驱（[`super::probe::probe_drive`] 已做）；
/// 本函数不做身份检查，以免在探测路径重复发 INQUIRY。
pub fn read_capability_f1(device: &mut dyn SptiTransport) -> Result<CapabilityPage, SptiError> {
    let data = read_buffer_page(
        device,
        CAPABILITY_PAGE_ID,
        CAPABILITY_PAGE_MODE,
        CAPABILITY_PAGE_LENGTH,
    )?;
    let page: [u8; CAPABILITY_PAGE_LENGTH] =
        data.as_slice()
            .try_into()
            .map_err(|_| SptiError::ShortTransfer {
                expected: CAPABILITY_PAGE_LENGTH,
                actual: data.len(),
            })?;
    Ok(parse_capability_f1(&page))
}

/// 读设置页 F4（256 字节，只读；**Pioneer 厂商专用**）。
pub fn read_settings_f4(device: &mut dyn SptiTransport) -> Result<PureReadSettings, SptiError> {
    let data = read_buffer_page(
        device,
        SETTINGS_PAGE_ID,
        SETTINGS_PAGE_MODE,
        SETTINGS_PAGE_LENGTH,
    )?;
    let page: [u8; SETTINGS_PAGE_LENGTH] =
        data.as_slice()
            .try_into()
            .map_err(|_| SptiError::ShortTransfer {
                expected: SETTINGS_PAGE_LENGTH,
                actual: data.len(),
            })?;
    Ok(PureReadSettings::from_f4_page(page))
}

/// 读标准 SCSI 序列号（VPD Page `0x80`，只读；非 Pioneer 专属）。
///
/// 返回 `Ok(None)` 表示设备不支持该页/页为空；传输失败返回 `Err`（探测路径可按
/// best-effort 忽略，例如 [`super::probe::probe_drive`]）。
pub fn read_serial_number(device: &mut dyn SptiTransport) -> Result<Option<String>, SptiError> {
    let cdb = build_vpd_serial_cdb();
    let (data, transfer) = device.read(&cdb, VPD_SERIAL_ALLOCATION_LENGTH as usize)?;
    let actual = transfer.data_transfer_length as usize;
    if actual < 4 {
        return Ok(None);
    }
    let slice_length = actual.min(data.len());
    Ok(parse_vpd_serial_number(&data[..slice_length]))
}

/// 写入口身份门禁：INQUIRY 必须是**光驱**且厂商为 **PIONEER**，否则拒绝。
///
/// 任何厂商写命令（PureRead `0x3B`、Quiet `0xBB`）发送前都必须先过这一关：
/// 对 SSD/HDD 或 LG/ASUS 光驱发 `0x3B`/`0xBB` 可能触发未定义行为或直接失败。
///
/// 返回 INQUIRY 数据，供写前能力门禁在错误信息里带上机型（不重复发 INQUIRY）。
fn ensure_pioneer_optical(device: &mut dyn SptiTransport) -> Result<InquiryData, SptiError> {
    let inquiry = inquiry(device)?;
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
    Ok(inquiry)
}

// ---------------------------------------------------------------------------
// 写后读回校验（纯函数）
// ---------------------------------------------------------------------------

/// 读回不匹配错误（写后校验失败；通常意味着固件静默忽略或字段被改写）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadbackError {
    /// PureRead 记录写后 `0xF4` 不匹配（如 BDR-UD04 静默忽略）。
    PureRead {
        /// 期望的 enable 状态。
        expected_enabled: bool,
        /// 期望的 `F4[4]` 原始字节（`u8::from(expected_enabled)`）。
        expected_enabled_raw: u8,
        /// 期望的 mode。
        expected_mode: RawMode,
        /// 读回的实际 `F4[4]` 原始字节。
        actual_enabled_raw: u8,
        /// 读回的实际 mode。
        actual_mode: RawMode,
    },
    /// Quiet/Performance 写后 `F4[2]` 不匹配。
    QuietProfile {
        /// 期望 profile。
        expected: u8,
        /// 实际 profile。
        actual: u8,
    },
}

impl core::fmt::Display for ReadbackError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::PureRead {
                expected_enabled,
                expected_enabled_raw,
                expected_mode,
                actual_enabled_raw,
                actual_mode,
            } => write!(
                formatter,
                "PureRead 写后读回不匹配：期望 enabled={}（F4[4]=0x{:02X}）mode=0x{:04X}（{}），\
                 实际 F4[4]=0x{:02X}、mode=0x{:04X}（{}）；\
                 光驱可能静默忽略该记录（如 BDR-UD04 固件无 PureRead 实现），不能当作已生效",
                u8::from(*expected_enabled),
                expected_enabled_raw,
                expected_mode.value(),
                expected_mode.name(),
                actual_enabled_raw,
                actual_mode.value(),
                actual_mode.name(),
            ),
            Self::QuietProfile { expected, actual } => write!(
                formatter,
                "Quiet/Performance 写后读回不匹配：期望 profile=0x{expected:02X}，实际 0x{actual:02X}；\
                 光驱可能不支持该命令或被忽略"
            ),
        }
    }
}

impl std::error::Error for ReadbackError {}

/// 当前 F4 设置是否**已经精确等于**目标 PureRead 模式（readback-first 免写判断）。
///
/// 精确比对 `F4[4]` 原始字节（必须是 0x00/0x01）与 mode；UD04 的 0xFF 未初始化值
/// 不会匹配任何目标，从而走「写入 + 读回不匹配」路径如实报告不支持。
pub fn pure_read_matches(settings: &PureReadSettings, mode: PureReadMode) -> bool {
    let (enabled, raw_mode) = pure_read_record(mode);
    settings.enabled_raw == u8::from(enabled) && settings.mode == raw_mode
}

/// 当前 F4 设置是否已经是目标 Quiet profile（免写判断）。
pub fn quiet_matches(settings: &PureReadSettings, profile: SpeedProfile) -> bool {
    settings.quiet_profile == profile.raw_value()
}

/// 校验 PureRead 写入是否生效（精确比对 `F4[4]` 原始字节与 mode）。
pub fn verify_pure_read_record(
    settings: &PureReadSettings,
    enabled: bool,
    mode: RawMode,
) -> Result<(), ReadbackError> {
    let expected_enabled_raw = u8::from(enabled);
    if settings.enabled_raw == expected_enabled_raw && settings.mode == mode {
        Ok(())
    } else {
        Err(ReadbackError::PureRead {
            expected_enabled: enabled,
            expected_enabled_raw,
            expected_mode: mode,
            actual_enabled_raw: settings.enabled_raw,
            actual_mode: settings.mode,
        })
    }
}

/// 校验 Quiet profile 写入是否生效（精确比对 `F4[2]`）。
pub fn verify_quiet_profile(
    settings: &PureReadSettings,
    profile: SpeedProfile,
) -> Result<(), ReadbackError> {
    let expected = profile.raw_value();
    if settings.quiet_profile == expected {
        Ok(())
    } else {
        Err(ReadbackError::QuietProfile {
            expected,
            actual: settings.quiet_profile,
        })
    }
}

// ---------------------------------------------------------------------------
// 写 API：确认令牌 + readback-first + 写后强校验
// ---------------------------------------------------------------------------

/// NV 写入确认令牌：语义上证明调用方（提权 `blushift-drive-helper.exe`）已获得用户
/// 对「写入光驱非易失配置」的**明确同意**。
///
/// 这是对设备状态副作用的授权，不是内存安全契约——因此不再使用 `unsafe fn`
/// （Rust 的 `unsafe` 只应表达内存安全约定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvWriteToken {
    /// 私有字段：构造只能通过 [`NvWriteToken::user_confirmed`]。
    _private: (),
}

impl NvWriteToken {
    /// 在用户明确确认「将写入光驱 NV 配置」之后构造。
    pub const fn user_confirmed() -> Self {
        Self { _private: () }
    }
}

/// 写操作结果：readback-first 免写，或实际写入并携带 before/after。
///
/// `before` 是写入前读到的 F4 页（**恢复点**，调用方应保存）；`after` 是写后读回
/// 并通过强校验的 F4 页。`Unchanged` 表示目标已生效、本次**零写入**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// 目标已生效：本次零写入（readback-first 命中）。
    Unchanged(PureReadSettings),
    /// 实际发送了写命令，且写后读回校验通过。
    Changed {
        /// 写前读到的 F4（恢复点）。
        before: PureReadSettings,
        /// 写后读回并通过校验的 F4。
        after: PureReadSettings,
    },
}

impl WriteOutcome {
    /// 本次是否真的发出了写命令。
    pub fn wrote(&self) -> bool {
        matches!(self, Self::Changed { .. })
    }

    /// 写前设置（`Unchanged` 时即当前设置）。
    pub fn before(&self) -> &PureReadSettings {
        match self {
            Self::Unchanged(settings) => settings,
            Self::Changed { before, .. } => before,
        }
    }

    /// 写后设置（`Unchanged` 时即当前设置）。
    pub fn after(&self) -> &PureReadSettings {
        match self {
            Self::Unchanged(settings) => settings,
            Self::Changed { after, .. } => after,
        }
    }
}

/// 写入流程错误：传输/身份失败（[`SptiError`]）或写后读回不匹配（[`ReadbackError`]）。
#[derive(Debug)]
pub enum WriteError {
    /// SCSI 传输/设备/身份错误（含权限不足、非光驱、非 Pioneer）。
    Spti(SptiError),
    /// 写后读回校验失败。
    Readback(ReadbackError),
}

impl From<SptiError> for WriteError {
    fn from(error: SptiError) -> Self {
        Self::Spti(error)
    }
}

impl From<ReadbackError> for WriteError {
    fn from(error: ReadbackError) -> Self {
        Self::Readback(error)
    }
}

impl core::fmt::Display for WriteError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Spti(error) => write!(formatter, "{error}"),
            Self::Readback(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spti(error) => Some(error),
            Self::Readback(error) => Some(error),
        }
    }
}

/// 发送 PureRead 记录写（NV）——**私有**，只允许经 [`nv_write_pure_read_mode`] 调用。
fn write_pure_read_record(
    device: &mut dyn SptiTransport,
    enabled: bool,
    mode: RawMode,
) -> Result<(), SptiError> {
    let cdb = build_pure_read_write_cdb();
    let payload = build_pure_read_record_payload(enabled, mode);
    device.write(&cdb, &payload)?;
    Ok(())
}

/// **NV 写入**：把 PureRead 设置为指定 [`PureReadMode`]（能力门禁 + readback-first + 写后强校验）。
///
/// # 行为
///
/// 1. INQUIRY 身份门禁：非光驱 → [`SptiError::NotOpticalDrive`]，
///    非 Pioneer → [`SptiError::NotPioneerDrive`]（**不会发出任何写命令**）；
/// 2. 读 F4 `before`；**能力门禁**：F4 PureRead 字段未初始化/非规范（如 BDR-UD04
///    `mode=0xFFFF`、`enabled_raw=0xFF`）→ [`SptiError::PureReadUnsupported`]
///    （稳定码 `PURE_READ_UNSUPPORTED`，**不发送任何写 CDB**）。
///    读 F4 失败/设备忙按真实 [`SptiError`] 返回，**不会**被误判为“不支持”；
/// 3. 若已精确匹配目标 → 返回 [`WriteOutcome::Unchanged`]（零写入）；
/// 4. 发送 `3B 01 FA` + 256B payload（**立即写光驱非易失配置**）；
/// 5. 读 F4 `after` 并强校验，不匹配 → [`WriteError::Readback`]；
/// 6. 成功返回 [`WriteOutcome::Changed { before, after }`]。
///
/// # 风险
///
/// 写入落 NV，没有找到 Volatile 变体；调用方必须已获用户确认（[`NvWriteToken`]），
/// 保存 `before.raw` 作为恢复点，且不做自动回滚。
pub fn nv_write_pure_read_mode(
    device: &mut dyn SptiTransport,
    mode: PureReadMode,
    _token: NvWriteToken,
) -> Result<WriteOutcome, WriteError> {
    let inquiry = ensure_pioneer_optical(device)?;
    let before = read_settings_f4(device)?;
    // R129：**写前强门禁**——F4 字段未初始化/非规范 = 该盘不支持 PureRead。
    // 这一步必须在 readback-first 之前，且绝不回退为“先写再靠读回发现不支持”。
    let support = before.pure_read_support();
    if !support.supported {
        return Err(WriteError::Spti(SptiError::PureReadUnsupported {
            drive: inquiry.display_name(),
            mode_value: support.mode_value(),
            enabled_raw: support.enabled_raw,
            reason: support.reason,
        }));
    }
    if pure_read_matches(&before, mode) {
        return Ok(WriteOutcome::Unchanged(before));
    }
    let (enabled, raw_mode) = pure_read_record(mode);
    write_pure_read_record(device, enabled, raw_mode)?;
    let after = read_settings_f4(device)?;
    verify_pure_read_record(&after, enabled, raw_mode)?;
    Ok(WriteOutcome::Changed { before, after })
}

/// Quiet/Performance 写入的公共流程（身份门禁 + readback-first + 写后强校验）。
fn write_quiet_profile(
    device: &mut dyn SptiTransport,
    profile: SpeedProfile,
    persist: bool,
) -> Result<WriteOutcome, WriteError> {
    ensure_pioneer_optical(device)?;
    let before = read_settings_f4(device)?;
    if quiet_matches(&before, profile) {
        return Ok(WriteOutcome::Unchanged(before));
    }
    let cdb = build_quiet_cdb(profile, persist);
    device.execute(&cdb)?;
    let after = read_settings_f4(device)?;
    verify_quiet_profile(&after, profile)?;
    Ok(WriteOutcome::Changed { before, after })
}

/// 设置 Pioneer Quiet/Performance profile（**transient，默认推荐**）。
///
/// `BB 04` 临时生效，**不写 NV**。仍会先做 Pioneer 光驱身份门禁、readback-first
/// （已是目标 profile 则零写入）与写后读回校验。注意该命令会把读速限制重置为
/// 无限制（CDB bytes 2..4 = `FF FF`）。
pub fn set_quiet_profile(
    device: &mut dyn SptiTransport,
    profile: SpeedProfile,
) -> Result<WriteOutcome, WriteError> {
    write_quiet_profile(device, profile, false)
}

/// **NV 写入**：持久化 Pioneer Quiet/Performance profile（`BB 0C`，写光驱非易失配置）。
///
/// 需要 [`NvWriteToken`]；其余行为（身份门禁/readback-first/写后校验/返回 before+after）
/// 与 [`set_quiet_profile`] 相同。
pub fn nv_persist_quiet_profile(
    device: &mut dyn SptiTransport,
    profile: SpeedProfile,
    _token: NvWriteToken,
) -> Result<WriteOutcome, WriteError> {
    write_quiet_profile(device, profile, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::mock::{MockTransport, Scripted};

    // ------------------------------------------------------------------
    // 夹具：全部是离线字节，不打开设备
    // ------------------------------------------------------------------

    /// 把带空格/换行的 hex 文本解析为字节。
    fn hex_bytes(source: &str) -> Vec<u8> {
        let cleaned: String = source
            .chars()
            .filter(|character| !character.is_whitespace() && *character != '_')
            .collect();
        assert!(cleaned.len() % 2 == 0, "hex 长度必须是偶数");
        (0..cleaned.len() / 2)
            .map(|index| {
                u8::from_str_radix(&cleaned[index * 2..index * 2 + 2], 16)
                    .unwrap_or_else(|_| panic!("非法 hex: {}", &cleaned[index * 2..index * 2 + 2]))
            })
            .collect()
    }

    /// BDR-211M fw1.53 的真实 F4 dump（Perfect Mode）。
    /// 非零区到 0x31，其余 256 字节为 0。
    fn f4_211m_page() -> [u8; SETTINGS_PAGE_LENGTH] {
        const HEAD_HEX: &str = "\
            FFFF 0101 01FE 0100 0101 00FF FFFF FF00 \
            0100 0000 FFFF FFFF FFFF FFFF 0000 00FF \
            FFFF FFFF FFFF FF00 FFFF FF00 0001 0100 \
            0003 0000 0000 0000 0000 0000 0000 0000";
        let head = hex_bytes(HEAD_HEX);
        assert_eq!(head.len(), 0x40);
        let mut page = [0u8; SETTINGS_PAGE_LENGTH];
        page[..head.len()].copy_from_slice(&head);
        page
    }

    /// 构造指定 enable 原始字节 + mode 的 F4 页。
    fn f4_with(enabled_raw: u8, mode: RawMode) -> Vec<u8> {
        let mut page = f4_211m_page();
        page[4] = enabled_raw;
        page[5..7].copy_from_slice(&mode.to_le_bytes());
        page.to_vec()
    }

    /// `f4_with(0, RawMode::OFF)`：PureRead 关闭的 F4 页。
    fn f4_off() -> Vec<u8> {
        f4_with(0x00, RawMode::OFF)
    }

    /// BDR-UD04 真机 F4 dump（`dump_UD04/F4_settings.bin`，256 B）：
    /// `F4[4]=0xFF`、`F4[5..7]=FF FF`（= `0xFFFF`，固件未实现 PureRead 的实锤）。
    fn f4_ud04() -> Vec<u8> {
        const HEAD_HEX: &str = "\
            FFFF0101FFFFFF00000000FFFFFFFF0000FFFF00FFFFFFFFFFFFFFFF000000FF \
            FFFFFFFFFFFFFF00FFFFFF000000000000000000000000000000000000000000 \
            0000000000000000000000000000000000000000000000000000000000000000 \
            0000000000000000000000000000000000000000000000000000000000000000 \
            0000000000000000000000000000000000000000000000000000000000000000 \
            0000000000000000000000000000000000000000000000000000000000000000 \
            0000000000000000000000000000000000000000000000000000000000000000 \
            0000000000000000000000000000000000000000000000000000000000000000";
        let page = hex_bytes(HEAD_HEX);
        assert_eq!(page.len(), SETTINGS_PAGE_LENGTH);
        page
    }

    /// BDR-UD04 真机 INQUIRY（`PIONEER BD-RW   BDR-UD04 1.14`）。
    fn inquiry_ud04_full() -> Vec<u8> {
        let mut response = inquiry_211m_full();
        response[16..32].copy_from_slice(b"BD-RW   BDR-UD04");
        response[32..36].copy_from_slice(b"1.14");
        response
    }

    /// BDR-211M 的 INQUIRY 标准 36 字节响应（Additional Length=31，无厂商区）。
    fn inquiry_211m_standard() -> Vec<u8> {
        let mut response = vec![0u8; MIN_INQUIRY_LENGTH];
        response[0] = 0x05;
        response[1] = 0x80;
        response[2] = 0x06;
        response[3] = 0x02;
        response[4] = (MIN_INQUIRY_LENGTH - 5) as u8;
        response[8..16].copy_from_slice(b"PIONEER ");
        response[16..32].copy_from_slice(b"BD-RW   BDR-211M");
        response[32..36].copy_from_slice(b"1.53");
        response
    }

    /// BDR-211M 真机 INQUIRY（254 字节分配、驱动上报实际 254 字节）：
    /// 厂商自定义区 `[36..]` 是固件日期 `" 20/08/03"`（**不是序列号**）。
    fn inquiry_211m_full() -> Vec<u8> {
        let mut response = vec![0u8; INQUIRY_ALLOCATION_LENGTH];
        response[..MIN_INQUIRY_LENGTH].copy_from_slice(&inquiry_211m_standard());
        response[4] = (INQUIRY_ALLOCATION_LENGTH - 5) as u8; // Additional Length = 249
        response[36..45].copy_from_slice(b" 20/08/03");
        response
    }

    /// 构造标准 VPD Page 0x80 响应。
    fn vpd_serial_page(serial: &[u8]) -> Vec<u8> {
        let mut page = vec![0u8; 4 + serial.len()];
        page[0] = 0x05;
        page[1] = VPD_SERIAL_NUMBER_PAGE;
        page[2..4].copy_from_slice(&(serial.len() as u16).to_be_bytes());
        page[4..].copy_from_slice(serial);
        page
    }

    /// BDR-211M 的脱敏 F1 身份页（`FAKE00000001` / `SAT 8801` / `ID60` / `ID60` / `0000`）。
    const F1_211M: &[u8; CAPABILITY_PAGE_LENGTH] =
        b"FAKE00000001    SAT 8801ID60    ID60    0000    ";
    /// BDR-UD04 的脱敏 F1 身份页（`FAKE00000002` / `SAT 8A10` / `GENERAL` / `GENERAL` / `0000`）。
    const F1_UD04: &[u8; CAPABILITY_PAGE_LENGTH] =
        b"FAKE00000002    SAT 8A10GENERAL GENERAL 0000    ";

    /// 常用 CDB（mock 脚本期望值）。
    fn inquiry_cdb() -> Vec<u8> {
        build_inquiry_cdb().to_vec()
    }
    fn vpd_cdb() -> Vec<u8> {
        build_vpd_serial_cdb().to_vec()
    }
    fn f1_cdb() -> Vec<u8> {
        build_read_buffer_cdb(
            CAPABILITY_PAGE_ID,
            CAPABILITY_PAGE_MODE,
            CAPABILITY_PAGE_LENGTH,
        )
        .expect("F1 CDB")
        .to_vec()
    }
    fn f4_cdb() -> Vec<u8> {
        build_read_buffer_cdb(SETTINGS_PAGE_ID, SETTINGS_PAGE_MODE, SETTINGS_PAGE_LENGTH)
            .expect("F4 CDB")
            .to_vec()
    }

    /// Pioneer 光驱的 INQUIRY mock 步骤（write API 测试前缀）。
    fn pioneer_inquiry_step() -> Scripted {
        Scripted::in_data(&inquiry_cdb(), inquiry_211m_full())
    }

    fn f4_read_step(page: Vec<u8>) -> Scripted {
        Scripted::in_data(&f4_cdb(), page)
    }

    // ------------------------------------------------------------------
    // CDB / payload 构造
    // ------------------------------------------------------------------

    #[test]
    fn inquiry_cdb_matches_capture() {
        assert_eq!(
            build_inquiry_cdb(),
            [
                0x12, 0x00, 0x00, 0x00, 0xFE, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00
            ]
        );
    }

    #[test]
    fn vpd_serial_cdb_is_standard_inquiry_evpd_page_0x80() {
        assert_eq!(
            build_vpd_serial_cdb(),
            [
                0x12, 0x01, 0x80, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00
            ]
        );
        assert_eq!(VPD_SERIAL_NUMBER_PAGE, 0x80);
    }

    #[test]
    fn read_buffer_cdb_f1_and_f4_match_capture() {
        // M0 实测 CDB：F1 = 48B, mode 2；F4 = 256B, mode 1。
        assert_eq!(
            build_read_buffer_cdb(CAPABILITY_PAGE_ID, CAPABILITY_PAGE_MODE, 48).unwrap(),
            [
                0x3C, 0x02, 0xF1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x00, 0x00, 0x00
            ]
        );
        assert_eq!(
            build_read_buffer_cdb(SETTINGS_PAGE_ID, SETTINGS_PAGE_MODE, 256).unwrap(),
            [
                0x3C, 0x01, 0xF4, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00
            ]
        );
    }

    #[test]
    fn read_buffer_cdb_encodes_24_bit_allocation_length() {
        // 24 位大端：1..=0xFFFFFF 合法。
        let one = build_read_buffer_cdb(0xF4, 0x01, 1).unwrap();
        assert_eq!(&one[6..9], &[0x00, 0x00, 0x01]);
        let max = build_read_buffer_cdb(0xF4, 0x01, MAX_READ_BUFFER_ALLOCATION).unwrap();
        assert_eq!(&max[6..9], &[0xFF, 0xFF, 0xFF]);
        let mid = build_read_buffer_cdb(0xF4, 0x01, 0x01_2345).unwrap();
        assert_eq!(&mid[6..9], &[0x01, 0x23, 0x45]);
        assert!(build_read_buffer_cdb(0xF4, 0x01, 0).is_none());
        assert!(build_read_buffer_cdb(0xF4, 0x01, MAX_READ_BUFFER_ALLOCATION + 1).is_none());
    }

    #[test]
    fn read_buffer_cdb_rejects_reserved_mode_bits() {
        // byte 1 高 3 位是保留位：mode <= 0x1F。
        assert!(build_read_buffer_cdb(0xF4, MAX_READ_BUFFER_MODE, 256).is_some());
        assert!(build_read_buffer_cdb(0xF4, 0x20, 256).is_none());
        assert!(build_read_buffer_cdb(0xF4, 0x80, 256).is_none());
        assert!(build_read_buffer_cdb(0xF4, 0xFF, 256).is_none());
        assert_eq!(MAX_READ_BUFFER_MODE, 0x1F);
        // 错误 detail 提示 mode 约束。
        let error = read_buffer_page(&mut MockTransport::new(Vec::new()), 0xF4, 0x20, 256)
            .expect_err("mode 0x20 必须被拒绝（不会触达任何传输）");
        assert!(error.to_string().contains("mode<=0x1F"), "{error}");
    }

    #[test]
    fn pure_read_write_cdb_matches_protocol() {
        assert_eq!(
            build_pure_read_write_cdb(),
            [
                0x3B, 0x01, 0xFA, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00
            ]
        );
    }

    #[test]
    fn pure_read_record_payload_perfect_master_off() {
        // 报告 §3.4 的三条已验证 wire payload。
        let cases = [
            (true, RawMode::PERFECT, [0x01, 0x80, 0x01, 0xFE, 0x01]),
            (true, RawMode::MASTER, [0x01, 0x80, 0x01, 0x08, 0x40]),
            (false, RawMode::OFF, [0x01, 0x80, 0x00, 0x00, 0x20]),
        ];
        for (enabled, mode, expected_head) in cases {
            let payload = build_pure_read_record_payload(enabled, mode);
            assert_eq!(payload.len(), SETTINGS_PAGE_LENGTH);
            assert_eq!(&payload[..5], &expected_head);
            assert!(payload[5..].iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn pure_read_record_tag_is_0x8001_little_endian() {
        assert_eq!(PURE_READ_RECORD_TAG, 0x8001);
        let payload = build_pure_read_record_payload(true, RawMode::PERFECT);
        assert_eq!(u16::from_le_bytes([payload[0], payload[1]]), 0x8001);
        // mode 以小端写入 [3..5]。
        assert_eq!(u16::from_le_bytes([payload[3], payload[4]]), 0x01FE);
    }

    #[test]
    fn quiet_cdb_transient_and_persistent_match_protocol() {
        // 报告 §3.5 的 wire examples（quiet transient / quiet persistent）。
        assert_eq!(
            build_quiet_cdb(SpeedProfile::Quiet, false),
            [
                0xBB, 0x04, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x82, 0x00
            ]
        );
        assert_eq!(
            build_quiet_cdb(SpeedProfile::Quiet, true),
            [
                0xBB, 0x0C, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC2, 0x00
            ]
        );
    }

    #[test]
    fn quiet_cdb_profiles_encode_byte10() {
        assert_eq!(build_quiet_cdb(SpeedProfile::Standard, false)[10], 0x80);
        assert_eq!(build_quiet_cdb(SpeedProfile::Performance, false)[10], 0x81);
        assert_eq!(build_quiet_cdb(SpeedProfile::Quiet, false)[10], 0x82);
        assert_eq!(build_quiet_cdb(SpeedProfile::Standard, true)[10], 0xC0);
        assert_eq!(build_quiet_cdb(SpeedProfile::Quiet, true)[10], 0xC2);
        // persist 只改 byte1 与 byte10 的 bit6。
        let transient = build_quiet_cdb(SpeedProfile::Performance, false);
        let persistent = build_quiet_cdb(SpeedProfile::Performance, true);
        assert_eq!(transient[1], SET_CD_SPEED_TRANSIENT);
        assert_eq!(persistent[1], SET_CD_SPEED_PERSIST);
        assert_eq!(persistent[10] - transient[10], 0x40);
        for cdb in [transient, persistent] {
            assert_eq!(cdb[0], 0xBB);
            assert_eq!(&cdb[2..4], &[0xFF, 0xFF]);
            assert_eq!(&cdb[4..10], &[0u8; 6]);
            assert_eq!(cdb[11], 0x00);
        }
    }

    #[test]
    fn quiet_cdb_speed_limit_variant() {
        // 报告 §3.5：speed limit ON → BB 04 00 00 … 80 00。
        assert_eq!(
            build_quiet_cdb_with_speed_limit(SpeedProfile::Standard, false, true),
            [
                0xBB, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00
            ]
        );
        // 默认（不 limit）保持 0xFF 0xFF：Quiet 设置会重置读速限制为无限制。
        assert_eq!(
            &build_quiet_cdb(SpeedProfile::Standard, false)[2..4],
            &[0xFF, 0xFF]
        );
    }

    // ------------------------------------------------------------------
    // 解析
    // ------------------------------------------------------------------

    #[test]
    fn inquiry_parses_real_bdr211m_fixture() {
        let info = parse_inquiry_response(&inquiry_211m_standard()).unwrap();
        assert_eq!(info.peripheral, 0x05);
        assert!(info.is_optical());
        assert!(info.is_pioneer());
        assert_eq!(info.vendor, "PIONEER");
        assert_eq!(info.model, "BD-RW   BDR-211M");
        assert_eq!(info.revision, "1.53");
        // 标准 36 字节响应：Additional Length=31，无厂商自定义区。
        assert_eq!(info.vendor_specific, None);
        assert_eq!(info.display_name(), "PIONEER BD-RW   BDR-211M 1.53");
    }

    #[test]
    fn inquiry_vendor_specific_is_firmware_date_not_serial() {
        // 真机回环（review Major 2）：254B 响应厂商区是 " 20/08/03"（固件日期），
        // 示例序列号 FAKE00000001 在 F1 页；绝不能再把厂商区当 serial。
        let info = parse_inquiry_response(&inquiry_211m_full()).unwrap();
        assert_eq!(info.vendor_specific.as_deref(), Some("20/08/03"));
        // 与 F1 序列号不同：验证二者语义不混用。
        let capability = parse_capability_f1(F1_211M);
        assert_eq!(capability.serial, "FAKE00000001");
        assert_ne!(info.vendor_specific.as_deref(), Some("FAKE00000001"));
    }

    #[test]
    fn inquiry_vendor_specific_rejects_binary_extension() {
        let mut binary = inquiry_211m_full();
        binary[4] = 63; // 5 + 63 = 68 > 36 → 声明存在厂商区
        for byte in &mut binary[36..68] {
            *byte = 0x9F;
        }
        assert_eq!(
            parse_inquiry_response(&binary).unwrap().vendor_specific,
            None
        );
    }

    #[test]
    fn inquiry_short_response_errors_without_device() {
        let error = parse_inquiry_response(&[0u8; 20]).unwrap_err();
        assert_eq!(
            error,
            SptiError::ShortTransfer {
                expected: MIN_INQUIRY_LENGTH,
                actual: 20
            }
        );
    }

    #[test]
    fn inquiry_tolerates_nul_padding() {
        let mut response = inquiry_211m_standard();
        response[8] = 0; // vendor 以 NUL 提前结束
        response[15] = 0;
        let info = parse_inquiry_response(&response).unwrap();
        assert_eq!(info.vendor, "");
        assert_eq!(info.model, "BD-RW   BDR-211M");
    }

    #[test]
    fn vpd_serial_page_parses_serial() {
        let page = vpd_serial_page(b"FAKE00000001    ");
        assert_eq!(
            parse_vpd_serial_number(&page).as_deref(),
            Some("FAKE00000001")
        );
        // 前导空格也 trim。
        let padded = vpd_serial_page(b"  FAKE00000001  ");
        assert_eq!(
            parse_vpd_serial_number(&padded).as_deref(),
            Some("FAKE00000001")
        );
    }

    #[test]
    fn vpd_serial_page_rejects_other_page_and_empty_payload() {
        // 页码不是 0x80。
        let mut wrong_page = vpd_serial_page(b"ABC");
        wrong_page[1] = 0x83;
        assert_eq!(parse_vpd_serial_number(&wrong_page), None);
        // 页长度为 0。
        let mut empty = vpd_serial_page(b"");
        empty[2..4].copy_from_slice(&0u16.to_be_bytes());
        assert_eq!(parse_vpd_serial_number(&empty), None);
        // 页头都不完整。
        assert_eq!(parse_vpd_serial_number(&[0x05, 0x80, 0x00]), None);
        // 二进制垃圾。
        let binary = vpd_serial_page(&[0x9F; 8]);
        assert_eq!(parse_vpd_serial_number(&binary), None);
    }

    #[test]
    fn capability_f1_parses_real_bdr211m_fixture() {
        let page = parse_capability_f1(F1_211M);
        assert_eq!(page.serial, "FAKE00000001");
        assert_eq!(page.platform, "SAT 8801");
        assert_eq!(page.kernel_id, "ID60");
        assert_eq!(page.firmware_id, "ID60");
        assert_eq!(page.version, "0000");
        assert!(page.is_pioneer_platform());
        assert_eq!(page.raw, *F1_211M);
    }

    #[test]
    fn capability_f1_parses_bdr_ud04_fixture() {
        let page = parse_capability_f1(F1_UD04);
        assert_eq!(page.serial, "FAKE00000002");
        assert_eq!(page.platform, "SAT 8A10");
        assert_eq!(page.kernel_id, "GENERAL");
        assert_eq!(page.firmware_id, "GENERAL");
        assert_eq!(page.version, "0000");
        assert!(page.is_pioneer_platform());
    }

    #[test]
    fn f4_settings_parses_real_bdr211m_perfect_dump() {
        let page = f4_211m_page();
        let settings = PureReadSettings::from_f4_page(page);
        assert_eq!(settings.raw, page);
        assert_eq!(settings.speed_limit_flag, 0xFF);
        assert_eq!(settings.quiet_profile, 1);
        assert_eq!(settings.quiet_profile_name(), "Performance");
        assert_eq!(settings.enabled_raw, 0x01);
        assert!(settings.enabled);
        assert_eq!(settings.mode, RawMode::PERFECT);
        assert_eq!(settings.mode_value(), 0x01FE);
        assert_eq!(settings.mode_name(), "Perfect");
        assert!(settings.is_initialized());
        // 与 M0 报告一致：F4[0..8] = FF FF 01 01 01 FE 01 00。
        assert_eq!(
            &settings.raw[..8],
            &[0xFF, 0xFF, 0x01, 0x01, 0x01, 0xFE, 0x01, 0x00]
        );
        let summary = settings.summary();
        assert!(summary.contains("Perfect"), "{summary}");
        assert!(summary.contains("Performance"), "{summary}");
        assert!(summary.contains("enabled_raw=0x01"), "{summary}");
    }

    #[test]
    fn f4_settings_parses_master_and_off_variants() {
        let master =
            PureReadSettings::from_f4_page(f4_with(0x01, RawMode::MASTER).try_into().unwrap());
        assert!(master.enabled);
        assert_eq!(master.mode, RawMode::MASTER);
        assert_eq!(master.mode_name(), "Master");

        let off = PureReadSettings::from_f4_page(f4_with(0x00, RawMode::OFF).try_into().unwrap());
        assert!(!off.enabled);
        assert_eq!(off.enabled_raw, 0x00);
        assert_eq!(off.mode, RawMode::OFF);
        assert_eq!(off.mode_name(), "Off");
        assert!(off.is_initialized());
    }

    #[test]
    fn f4_settings_ud04_uninitialized_mode_is_detected() {
        // 报告 §0/§4：UD04 的 F4[4..7] = FF FF FF 00 → mode=0xFFFF 未初始化。
        let mut page = f4_211m_page();
        page[4..8].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0x00]);
        let settings = PureReadSettings::from_f4_page(page);
        assert_eq!(settings.mode, RawMode(0xFFFF));
        assert!(!settings.mode.is_known());
        assert!(!settings.is_initialized());
        assert_eq!(settings.mode_name(), "Unknown");
        // 关键修复（review Minor 2）：0xFF 不是规范 ON 值 → enabled=false，但原始字节保留。
        assert_eq!(settings.enabled_raw, 0xFF);
        assert!(!settings.enabled);
        assert_eq!(PureReadMode::from_settings(&settings), None);
        let summary = settings.summary();
        assert!(summary.contains("enabled_raw=0xFF"), "{summary}");
        assert!(summary.contains("PureRead=OFF"), "{summary}");
    }

    #[test]
    fn quiet_profile_names_cover_known_and_unknown_values() {
        for (value, expected) in [
            (0u8, "Standard"),
            (1u8, "Performance"),
            (2u8, "Quiet"),
            (7u8, "Unknown"),
            (0xFEu8, "Unknown"),
        ] {
            let mut page = f4_211m_page();
            page[2] = value;
            assert_eq!(
                PureReadSettings::from_f4_page(page).quiet_profile_name(),
                expected
            );
        }
    }

    #[test]
    fn raw_mode_known_values_and_names() {
        assert_eq!(RawMode::PERFECT.value(), 0x01FE);
        assert_eq!(RawMode::MASTER.value(), 0x4008);
        assert_eq!(RawMode::OFF.value(), 0x2000);
        assert_eq!(RawMode::PERFECT.to_le_bytes(), [0xFE, 0x01]);
        assert_eq!(RawMode::MASTER.to_le_bytes(), [0x08, 0x40]);
        assert_eq!(RawMode::from_le_bytes([0xFE, 0x01]), RawMode::PERFECT);
        assert_eq!(RawMode(0x2001).to_le_bytes(), [0x01, 0x20]);
        for mode in [RawMode::PERFECT, RawMode::MASTER, RawMode::OFF] {
            assert!(mode.is_known());
        }
        assert!(!RawMode(0xFFFF).is_known());
        assert_eq!(RawMode::PERFECT.name(), "Perfect");
        assert_eq!(RawMode::MASTER.name(), "Master");
        assert_eq!(RawMode::OFF.name(), "Off");
        assert_eq!(RawMode(0).name(), "Unknown");
    }

    #[test]
    fn pure_read_mode_conversions_roundtrip() {
        assert_eq!(pure_read_record(PureReadMode::Off), (false, RawMode::OFF));
        assert_eq!(
            pure_read_record(PureReadMode::Perfect),
            (true, RawMode::PERFECT)
        );
        assert_eq!(
            pure_read_record(PureReadMode::Master),
            (true, RawMode::MASTER)
        );
        assert!(!PureReadMode::Off.enabled());
        assert!(PureReadMode::Perfect.enabled());
        assert_eq!(PureReadMode::Master.raw_mode(), RawMode::MASTER);

        for (mode, page_patch) in [
            (PureReadMode::Off, [0x00u8, 0x00, 0x20]),
            (PureReadMode::Perfect, [0x01, 0xFE, 0x01]),
            (PureReadMode::Master, [0x01, 0x08, 0x40]),
        ] {
            let mut page = f4_211m_page();
            page[4..7].copy_from_slice(&page_patch);
            let settings = PureReadSettings::from_f4_page(page);
            assert_eq!(PureReadMode::from_settings(&settings), Some(mode));
            assert!(pure_read_matches(&settings, mode));
        }

        // 不一致组合（enabled=1 + Off mode）不猜。
        let mut inconsistent = f4_211m_page();
        inconsistent[4..7].copy_from_slice(&[0x01, 0x00, 0x20]);
        assert_eq!(
            PureReadMode::from_settings(&PureReadSettings::from_f4_page(inconsistent)),
            None
        );
    }

    #[test]
    fn speed_profile_raw_values() {
        assert_eq!(SpeedProfile::Standard.raw_value(), 0);
        assert_eq!(SpeedProfile::Performance.raw_value(), 1);
        assert_eq!(SpeedProfile::Quiet.raw_value(), 2);
        assert_eq!(SpeedProfile::Standard.label(), "Standard");
        assert_eq!(SpeedProfile::Performance.label(), "Performance");
        assert_eq!(SpeedProfile::Quiet.label(), "Quiet");
        assert_eq!(QUIET_PROFILE_STANDARD, 0);
        assert_eq!(QUIET_PROFILE_PERFORMANCE, 1);
        assert_eq!(QUIET_PROFILE_QUIET, 2);
    }

    // ------------------------------------------------------------------
    // 设备读路径（mock，无真实设备）
    // ------------------------------------------------------------------

    #[test]
    fn inquiry_parses_only_actual_transfer_length() {
        // 缓冲里有 254 字节，但驱动只上报 36 字节：必须按 36 切片，
        // 否则 [4] 声称的厂商区会把零填充/残留缓冲误解析。
        let mut response = inquiry_211m_full();
        response[4] = 63; // 5 + 63 = 68 > 36，若按整块解析会出现 vendor_specific
        response[36..].fill(0);
        let mut mock = MockTransport::new(vec![Scripted::in_with_actual(
            &inquiry_cdb(),
            response,
            MIN_INQUIRY_LENGTH as u32,
        )]);
        let info = inquiry(&mut mock).unwrap();
        assert_eq!(info.vendor, "PIONEER");
        assert_eq!(info.vendor_specific, None);
        mock.assert_finished();
    }

    #[test]
    fn inquiry_reports_short_transfer() {
        let mut mock = MockTransport::new(vec![Scripted::in_with_actual(
            &inquiry_cdb(),
            vec![0u8; 20],
            20,
        )]);
        let error = inquiry(&mut mock).unwrap_err();
        assert_eq!(
            error,
            SptiError::ShortTransfer {
                expected: MIN_INQUIRY_LENGTH,
                actual: 20
            }
        );
    }

    #[test]
    fn inquiry_trusts_buffer_when_driver_reports_zero() {
        // 部分桥接芯片不填 DataTransferLength（0）→ 回退为信任缓冲（PS1 行为）。
        let mut mock = MockTransport::new(vec![Scripted::in_with_actual(
            &inquiry_cdb(),
            inquiry_211m_full(),
            0,
        )]);
        let info = inquiry(&mut mock).unwrap();
        assert_eq!(info.vendor, "PIONEER");
        assert_eq!(info.vendor_specific.as_deref(), Some("20/08/03"));
    }

    #[test]
    fn read_buffer_page_detects_zero_actual_as_short_transfer() {
        // 驱动上报 0 且返回全 0：不能把零填充页当合法 F4（review Major 1）。
        let mut mock = MockTransport::new(vec![Scripted::in_with_actual(
            &f4_cdb(),
            vec![0u8; SETTINGS_PAGE_LENGTH],
            0,
        )]);
        let error =
            read_buffer_page(&mut mock, SETTINGS_PAGE_ID, SETTINGS_PAGE_MODE, 256).unwrap_err();
        assert_eq!(
            error,
            SptiError::ShortTransfer {
                expected: 256,
                actual: 0
            }
        );
    }

    #[test]
    fn read_buffer_page_detects_partial_actual_as_short_transfer() {
        let mut mock =
            MockTransport::new(vec![Scripted::in_with_actual(&f4_cdb(), vec![0u8; 16], 16)]);
        let error =
            read_buffer_page(&mut mock, SETTINGS_PAGE_ID, SETTINGS_PAGE_MODE, 256).unwrap_err();
        assert_eq!(
            error,
            SptiError::ShortTransfer {
                expected: 256,
                actual: 16
            }
        );
    }

    #[test]
    fn read_pages_accepts_exact_transfer_and_parses() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&f1_cdb(), F1_211M.to_vec()),
            Scripted::in_data(&f4_cdb(), f4_211m_page().to_vec()),
        ]);
        let capability = read_capability_f1(&mut mock).unwrap();
        assert_eq!(capability.serial, "FAKE00000001");
        let settings = read_settings_f4(&mut mock).unwrap();
        assert!(settings.enabled);
        assert_eq!(settings.mode, RawMode::PERFECT);
        mock.assert_finished();
    }

    #[test]
    fn read_serial_number_uses_vpd_page_0x80() {
        let page = vpd_serial_page(b"FAKE00000001");
        let mut mock = MockTransport::new(vec![Scripted::in_data(&vpd_cdb(), page)]);
        let serial = read_serial_number(&mut mock).unwrap();
        assert_eq!(serial.as_deref(), Some("FAKE00000001"));
        mock.assert_finished();
    }

    #[test]
    fn read_serial_number_returns_none_for_unsupported_or_short_page() {
        // 页长度为 0（设备不支持该页但返回成功）。
        let mut empty = vpd_serial_page(b"");
        empty[2..4].copy_from_slice(&0u16.to_be_bytes());
        let mut mock = MockTransport::new(vec![Scripted::in_data(&vpd_cdb(), empty)]);
        assert_eq!(read_serial_number(&mut mock).unwrap(), None);

        // 驱动上报少于 4 字节 → 视作没有序列号（best effort）。
        let mut mock = MockTransport::new(vec![Scripted::in_with_actual(&vpd_cdb(), vec![], 0)]);
        assert_eq!(read_serial_number(&mut mock).unwrap(), None);

        // 传输错误如实返回，由调用方决定是否降级。
        let mut mock = MockTransport::new(vec![Scripted::error(SptiError::AccessDenied)]);
        assert_eq!(
            read_serial_number(&mut mock).unwrap_err(),
            SptiError::AccessDenied
        );
    }

    // ------------------------------------------------------------------
    // 写后读回校验（纯函数）
    // ------------------------------------------------------------------

    #[test]
    fn readback_verification_accepts_matching_settings() {
        let settings = PureReadSettings::from_f4_page(f4_211m_page());
        assert!(verify_pure_read_record(&settings, true, RawMode::PERFECT).is_ok());
        assert!(verify_pure_read_record(&settings, false, RawMode::OFF).is_err());
        assert!(verify_quiet_profile(&settings, SpeedProfile::Performance).is_ok());
        assert!(quiet_matches(&settings, SpeedProfile::Performance));
        assert!(!quiet_matches(&settings, SpeedProfile::Quiet));
    }

    #[test]
    fn readback_verification_rejects_pure_read_mismatch() {
        // 模拟「写入 Master 但读回仍是 Perfect」（或 UD04 静默忽略）。
        let settings = PureReadSettings::from_f4_page(f4_211m_page());
        let error = verify_pure_read_record(&settings, true, RawMode::MASTER).unwrap_err();
        assert_eq!(
            error,
            ReadbackError::PureRead {
                expected_enabled: true,
                expected_enabled_raw: 0x01,
                expected_mode: RawMode::MASTER,
                actual_enabled_raw: 0x01,
                actual_mode: RawMode::PERFECT,
            }
        );
        let message = error.to_string();
        assert!(message.contains("BDR-UD04"), "{message}");
        assert!(
            message.contains("0x4008") && message.contains("0x01FE"),
            "{message}"
        );
    }

    #[test]
    fn readback_verification_requires_exact_enabled_byte() {
        // UD04 未初始化 0xFF：即使 mode 意外匹配，也不能当作写成功。
        let settings =
            PureReadSettings::from_f4_page(f4_with(0xFF, RawMode::PERFECT).try_into().unwrap());
        let error = verify_pure_read_record(&settings, true, RawMode::PERFECT).unwrap_err();
        assert_eq!(
            error,
            ReadbackError::PureRead {
                expected_enabled: true,
                expected_enabled_raw: 0x01,
                expected_mode: RawMode::PERFECT,
                actual_enabled_raw: 0xFF,
                actual_mode: RawMode::PERFECT,
            }
        );
        let message = error.to_string();
        assert!(message.contains("0xFF"), "{message}");
        // readback-first 同样严格：0xFF 不匹配任何目标。
        assert!(!pure_read_matches(&settings, PureReadMode::Perfect));
    }

    #[test]
    fn readback_verification_rejects_quiet_mismatch() {
        let settings = PureReadSettings::from_f4_page(f4_211m_page());
        let error = verify_quiet_profile(&settings, SpeedProfile::Quiet).unwrap_err();
        assert_eq!(
            error,
            ReadbackError::QuietProfile {
                expected: 2,
                actual: 1
            }
        );
        let message = error.to_string();
        assert!(
            message.contains("0x02") && message.contains("0x01"),
            "{message}"
        );
    }

    // ------------------------------------------------------------------
    // PureRead 能力判定（R129；真机 F4 dump）
    // ------------------------------------------------------------------

    fn settings_of(page: Vec<u8>) -> PureReadSettings {
        let page: [u8; SETTINGS_PAGE_LENGTH] =
            page.as_slice().try_into().expect("F4 dump 必须是 256 字节");
        PureReadSettings::from_f4_page(page)
    }

    #[test]
    fn pure_read_support_accepts_perfect_master_off_real_dumps() {
        // BDR-211M 真机 dump（Perfect）+ 由同一页构造的 Master/Off（已知模式 + 规范使能字节）。
        let perfect = PureReadSettings::from_f4_page(f4_211m_page());
        let master = settings_of(f4_with(0x01, RawMode::MASTER));
        let off = settings_of(f4_off());
        for (settings, mode) in [
            (perfect, PureReadMode::Perfect),
            (master, PureReadMode::Master),
            (off, PureReadMode::Off),
        ] {
            let support = settings.pure_read_support();
            assert!(support.supported, "{mode:?}: {}", support.reason);
            assert_eq!(support.status_code(), PURE_READ_SUPPORTED_CODE);
            assert!(support.initialized && support.mode_known);
            assert_eq!(support.mode, mode.raw_mode(), "{mode:?}");
            assert!(support.reason.contains("已初始化"), "{}", support.reason);
        }
    }

    #[test]
    fn pure_read_support_rejects_ud04_uninitialized_dump() {
        // BDR-UD04 真机：F4[4]=0xFF、F4[5..7]=0xFFFF（纯能力判定必须明确“不支持”）。
        let support = settings_of(f4_ud04()).pure_read_support();
        assert!(!support.supported);
        assert!(!support.initialized);
        assert!(!support.mode_known);
        assert_eq!(support.enabled_raw, 0xFF);
        assert_eq!(support.mode_value(), 0xFFFF);
        assert_eq!(support.status_code(), PURE_READ_UNSUPPORTED_CODE);
        assert!(support.reason.contains("0xFFFF"), "{}", support.reason);
        assert!(support.reason.contains("未初始化"), "{}", support.reason);
    }

    #[test]
    fn pure_read_support_requires_known_mode_and_enabled_byte() {
        // 模式已知但使能字节 0xFF（UD04 另一未初始化形态）→ 不支持。
        let enabled_invalid = pure_read_support(0xFF, RawMode::PERFECT);
        assert!(!enabled_invalid.supported);
        assert!(enabled_invalid.mode_known);
        assert_eq!(enabled_invalid.status_code(), PURE_READ_UNSUPPORTED_CODE);
        assert!(
            enabled_invalid.reason.contains("0xFF"),
            "{}",
            enabled_invalid.reason
        );

        // 模式未知（非三种规范值）→ 不支持。
        let mode_unknown = pure_read_support(0x01, RawMode(0x1234));
        assert!(!mode_unknown.supported);
        assert!(!mode_unknown.mode_known);
        assert!(
            mode_unknown.reason.contains("0x1234"),
            "{}",
            mode_unknown.reason
        );

        // 支持态：模式已知 + 0x00/0x01 使能字节（即使 OFF 也算支持，可再写 Perfect）。
        assert!(pure_read_support(0x00, RawMode::OFF).supported);
        assert!(pure_read_support(0x01, RawMode::PERFECT).supported);
    }

    // ------------------------------------------------------------------
    // 写 API（mock；验证身份门禁/readback-first/写后强校验）
    // ------------------------------------------------------------------

    #[test]
    fn nv_write_pure_read_mode_unchanged_writes_nothing() {
        // 目标已生效（211M 当前就是 Perfect）：INQUIRY + 读 F4 后零写入。
        let mut mock = MockTransport::new(vec![
            pioneer_inquiry_step(),
            f4_read_step(f4_211m_page().to_vec()),
        ]);
        let outcome = nv_write_pure_read_mode(
            &mut mock,
            PureReadMode::Perfect,
            NvWriteToken::user_confirmed(),
        )
        .unwrap();
        assert!(matches!(outcome, WriteOutcome::Unchanged(_)));
        assert!(!outcome.wrote());
        assert_eq!(outcome.before().mode, RawMode::PERFECT);
        assert_eq!(outcome.after().mode, RawMode::PERFECT);
        assert_eq!(
            mock.write_like_calls(),
            0,
            "readback-first 命中时禁止任何写命令"
        );
        assert_eq!(mock.calls.len(), 2, "只允许 INQUIRY + READ F4");
        mock.assert_finished();
    }

    #[test]
    fn nv_write_pure_read_mode_changes_and_verifies() {
        let mut mock = MockTransport::new(vec![
            pioneer_inquiry_step(),
            f4_read_step(f4_off()),
            Scripted::out(&build_pure_read_write_cdb()),
            f4_read_step(f4_211m_page().to_vec()),
        ]);
        let outcome = nv_write_pure_read_mode(
            &mut mock,
            PureReadMode::Perfect,
            NvWriteToken::user_confirmed(),
        )
        .unwrap();
        match &outcome {
            WriteOutcome::Changed { before, after } => {
                assert_eq!(before.mode, RawMode::OFF);
                assert_eq!(after.mode, RawMode::PERFECT);
            }
            other => panic!("期望 Changed，得到 {other:?}"),
        }
        assert!(outcome.wrote());
        assert_eq!(mock.writes.len(), 1);
        let (cdb, payload) = &mock.writes[0];
        assert_eq!(cdb, &build_pure_read_write_cdb().to_vec());
        assert_eq!(&payload[..5], &[0x01, 0x80, 0x01, 0xFE, 0x01]);
        assert_eq!(payload.len(), SETTINGS_PAGE_LENGTH);
        mock.assert_finished();
    }

    #[test]
    fn nv_write_pure_read_mode_readback_mismatch_is_error() {
        // UD04 场景：写命令成功但读回不变 → Readback 错误（不能当作已生效）。
        let mut mock = MockTransport::new(vec![
            pioneer_inquiry_step(),
            f4_read_step(f4_off()),
            Scripted::out(&build_pure_read_write_cdb()),
            f4_read_step(f4_off()),
        ]);
        let error = nv_write_pure_read_mode(
            &mut mock,
            PureReadMode::Perfect,
            NvWriteToken::user_confirmed(),
        )
        .unwrap_err();
        match error {
            WriteError::Readback(ReadbackError::PureRead {
                expected_mode,
                actual_mode,
                ..
            }) => {
                assert_eq!(expected_mode, RawMode::PERFECT);
                assert_eq!(actual_mode, RawMode::OFF);
            }
            other => panic!("期望 Readback::PureRead，得到 {other:?}"),
        }
        assert_eq!(mock.writes.len(), 1);
        mock.assert_finished();
    }

    #[test]
    fn nv_write_pure_read_mode_rejects_non_pioneer_before_any_write() {
        let mut response = inquiry_211m_full();
        response[8..16].copy_from_slice(b"HL-DT-ST");
        let mut mock = MockTransport::new(vec![Scripted::in_data(&inquiry_cdb(), response)]);
        let error = nv_write_pure_read_mode(
            &mut mock,
            PureReadMode::Perfect,
            NvWriteToken::user_confirmed(),
        )
        .unwrap_err();
        match error {
            WriteError::Spti(SptiError::NotPioneerDrive { vendor, .. }) => {
                assert_eq!(vendor, "HL-DT-ST");
            }
            other => panic!("期望 NotPioneerDrive，得到 {other:?}"),
        }
        // 身份门禁失败：无 F4 读、无任何写命令。
        assert_eq!(mock.calls.len(), 1, "只允许 INQUIRY");
        assert_eq!(mock.write_like_calls(), 0);
        mock.assert_finished();
    }

    #[test]
    fn nv_write_pure_read_mode_rejects_non_optical_before_any_write() {
        let mut response = inquiry_211m_full();
        response[0] = 0x00; // direct-access block device（SSD/HDD）
        let mut mock = MockTransport::new(vec![Scripted::in_data(&inquiry_cdb(), response)]);
        let error = nv_write_pure_read_mode(
            &mut mock,
            PureReadMode::Perfect,
            NvWriteToken::user_confirmed(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            WriteError::Spti(SptiError::NotOpticalDrive { .. })
        ));
        assert_eq!(mock.calls.len(), 1);
        assert_eq!(mock.write_like_calls(), 0);
    }

    #[test]
    fn nv_write_pure_read_mode_rejects_unsupported_ud04_with_zero_writes() {
        // UD04 真机 F4（0xFFFF/0xFF）：能力门禁必须在 readback-first 之前拒绝，
        // 且**绝不**发送任何 WRITE BUFFER（旧实现会发 3B 01 FA 再靠 READBACK_MISMATCH 发现）。
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), inquiry_ud04_full()),
            f4_read_step(f4_ud04()),
        ]);
        let error = nv_write_pure_read_mode(
            &mut mock,
            PureReadMode::Perfect,
            NvWriteToken::user_confirmed(),
        )
        .unwrap_err();
        match error {
            WriteError::Spti(SptiError::PureReadUnsupported {
                drive,
                mode_value,
                enabled_raw,
                reason,
            }) => {
                assert!(drive.contains("BDR-UD04"), "{drive}");
                assert_eq!(mode_value, 0xFFFF);
                assert_eq!(enabled_raw, 0xFF);
                assert!(reason.contains("未初始化"), "{reason}");
            }
            other => panic!("期望 PureReadUnsupported，得到 {other:?}"),
        }
        assert_eq!(mock.calls.len(), 2, "只允许 INQUIRY + READ F4");
        assert_eq!(
            mock.write_like_calls(),
            0,
            "不支持 PureRead 的盘必须零写命令（连 Off 也不写）"
        );
        mock.assert_finished();

        // 目标 Off 同样不得写：不支持设备的“写 Off”没有意义且仍有 NV 风险。
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), inquiry_ud04_full()),
            f4_read_step(f4_ud04()),
        ]);
        let error =
            nv_write_pure_read_mode(&mut mock, PureReadMode::Off, NvWriteToken::user_confirmed())
                .unwrap_err();
        assert!(matches!(
            error,
            WriteError::Spti(SptiError::PureReadUnsupported { .. })
        ));
        assert_eq!(mock.write_like_calls(), 0);
        mock.assert_finished();
    }

    #[test]
    fn nv_write_pure_read_mode_f4_busy_is_real_error_not_unsupported() {
        // 读 F4 失败/设备忙必须按真实错误返回：不能误判为“该盘不支持 PureRead”。
        let mut mock = MockTransport::new(vec![
            pioneer_inquiry_step(),
            Scripted::error(SptiError::DeviceBusy {
                win32: 32,
                operation: "READ F4",
            }),
        ]);
        let error = nv_write_pure_read_mode(
            &mut mock,
            PureReadMode::Perfect,
            NvWriteToken::user_confirmed(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            WriteError::Spti(SptiError::DeviceBusy { win32: 32, .. })
        ));
        assert_eq!(mock.write_like_calls(), 0, "读失败不得升级为写");
        mock.assert_finished();
    }

    #[test]
    fn quiet_transient_unchanged_writes_nothing() {
        // 当前 profile 已是 Quiet（F4[2]=2）→ 零写入。
        let mut page = f4_211m_page();
        page[2] = QUIET_PROFILE_QUIET;
        let mut mock =
            MockTransport::new(vec![pioneer_inquiry_step(), f4_read_step(page.to_vec())]);
        let outcome = set_quiet_profile(&mut mock, SpeedProfile::Quiet).unwrap();
        assert!(matches!(outcome, WriteOutcome::Unchanged(_)));
        assert_eq!(outcome.after().quiet_profile, QUIET_PROFILE_QUIET);
        assert_eq!(mock.write_like_calls(), 0);
        assert_eq!(mock.calls.len(), 2);
        mock.assert_finished();
    }

    #[test]
    fn quiet_transient_changes_and_verifies() {
        // 当前 Performance → 设 Quiet：BB 04 临时命令 + 读回校验。
        let mut after_page = f4_211m_page();
        after_page[2] = QUIET_PROFILE_QUIET;
        let mut mock = MockTransport::new(vec![
            pioneer_inquiry_step(),
            f4_read_step(f4_211m_page().to_vec()),
            Scripted::none(&build_quiet_cdb(SpeedProfile::Quiet, false)),
            f4_read_step(after_page.to_vec()),
        ]);
        let outcome = set_quiet_profile(&mut mock, SpeedProfile::Quiet).unwrap();
        assert!(outcome.wrote());
        assert_eq!(outcome.before().quiet_profile, QUIET_PROFILE_PERFORMANCE);
        assert_eq!(outcome.after().quiet_profile, QUIET_PROFILE_QUIET);
        assert_eq!(mock.none_calls.len(), 1);
        assert_eq!(mock.writes.len(), 0, "transient Quiet 不写数据、不写 NV");
        mock.assert_finished();
    }

    #[test]
    fn nv_persist_quiet_profile_uses_persist_cdb() {
        let mut after_page = f4_211m_page();
        after_page[2] = QUIET_PROFILE_QUIET;
        let mut mock = MockTransport::new(vec![
            pioneer_inquiry_step(),
            f4_read_step(f4_211m_page().to_vec()),
            Scripted::none(&build_quiet_cdb(SpeedProfile::Quiet, true)),
            f4_read_step(after_page.to_vec()),
        ]);
        let outcome = nv_persist_quiet_profile(
            &mut mock,
            SpeedProfile::Quiet,
            NvWriteToken::user_confirmed(),
        )
        .unwrap();
        assert!(outcome.wrote());
        assert_eq!(mock.none_calls.len(), 1);
        assert_eq!(
            mock.none_calls[0],
            build_quiet_cdb(SpeedProfile::Quiet, true).to_vec()
        );
        mock.assert_finished();
    }

    #[test]
    fn quiet_readback_mismatch_is_error() {
        let mut mock = MockTransport::new(vec![
            pioneer_inquiry_step(),
            f4_read_step(f4_211m_page().to_vec()),
            Scripted::none(&build_quiet_cdb(SpeedProfile::Quiet, false)),
            f4_read_step(f4_211m_page().to_vec()), // 读回仍是 Performance
        ]);
        let error = set_quiet_profile(&mut mock, SpeedProfile::Quiet).unwrap_err();
        assert!(matches!(
            error,
            WriteError::Readback(ReadbackError::QuietProfile {
                expected: 2,
                actual: 1
            })
        ));
    }

    #[test]
    fn write_outcome_accessors_and_token() {
        // 令牌可复制、可构造（语义门禁由文档与调用方保证）。
        let token = NvWriteToken::user_confirmed();
        let copied = token;
        assert_eq!(token, copied);

        let settings = PureReadSettings::from_f4_page(f4_211m_page());
        let unchanged = WriteOutcome::Unchanged(settings.clone());
        assert!(!unchanged.wrote());
        assert_eq!(unchanged.before(), &settings);
        assert_eq!(unchanged.after(), &settings);

        let off = PureReadSettings::from_f4_page(f4_off().try_into().unwrap());
        let changed = WriteOutcome::Changed {
            before: off,
            after: settings.clone(),
        };
        assert!(changed.wrote());
        assert_eq!(changed.before().mode, RawMode::OFF);
        assert_eq!(changed.after().mode, RawMode::PERFECT);
    }

    #[test]
    fn write_error_wraps_both_error_kinds() {
        let transport = WriteError::from(SptiError::AccessDenied);
        assert!(matches!(transport, WriteError::Spti(_)));
        #[cfg(not(target_os = "linux"))]
        assert!(transport.to_string().contains("blushift-drive-helper"));
        #[cfg(target_os = "linux")]
        assert!(
            transport.to_string().contains("/dev/sr*"),
            "{}",
            transport
        );

        let mismatch = WriteError::from(ReadbackError::QuietProfile {
            expected: 2,
            actual: 1,
        });
        assert!(matches!(mismatch, WriteError::Readback(_)));
        assert!(mismatch.to_string().contains("Quiet"));
        // std::error::Error::source 可用。
        assert!(std::error::Error::source(&mismatch).is_some());
    }

    #[test]
    fn page_length_constants_match_protocol() {
        assert_eq!(CAPABILITY_PAGE_LENGTH, 48);
        assert_eq!(SETTINGS_PAGE_LENGTH, 256);
        assert_eq!(INQUIRY_ALLOCATION_LENGTH, 254);
        assert_eq!(CAPABILITY_PAGE_ID, 0xF1);
        assert_eq!(SETTINGS_PAGE_ID, 0xF4);
        assert_eq!(PURE_READ_RECORD_BUFFER_ID, 0xFA);
    }
}
