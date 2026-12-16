//! 免管理员 Win32 CD 目录（TOC）/驱动身份探测（R53）。
//!
//! ## 背景与边界
//!
//! 抓轨前必须知道「盘里有什么、光驱是哪台」，但 `READ CD`（SPTI `0x4D014`）在
//! Windows 上需要 `GENERIC_WRITE` 句柄（管理员权限）。本模块只做**免提权**
//! （`asInvoker` + `GENERIC_READ`）的只读探测：
//!
//! ```text
//! CreateFileW("\\\\.\\F:", GENERIC_READ, FILE_SHARE_READ|FILE_SHARE_WRITE)
//!   ├─ DeviceIoControl(IOCTL_CDROM_READ_TOC_EX=0x00024054, Format=0x00)
//!   │    → 标准 TOC（首/末轨、每轨 LBA、control/adr、lead-out）→ cd::toc::Toc
//!   ├─ DeviceIoControl(IOCTL_CDROM_READ_TOC_EX, Format=0x02)
//!   │    → Full TOC（多 session 诊断 / 轨与 lead-out 交叉校验；不含 INDEX 00）
//!   ├─ DeviceIoControl(IOCTL_CDROM_READ_TOC_EX, Format=0x05)
//!   │    → CD-TEXT（离线元数据兜底，**失败不致命**）
//!   └─ DeviceIoControl(IOCTL_STORAGE_QUERY_PROPERTY=0x002D1400, StorageDeviceProperty)
//!        → STORAGE_DEVICE_DESCRIPTOR：vendor/product/revision/serial/bus type
//!          （喂给 cd::offsets 匹配 DriveOffsets.bin，如 BDR-UD04 → +667）
//! ```
//!
//! **不读扇区数据、不发送 SCSI 直通命令、不要求管理员权限**。真实设备入口只有
//! [`Win32CdProbe::probe`]（由未来命令层 `cd_probe` 在用户显式操作时调用）；
//! 单元测试全部注入 [`CdromIoctlFactory`] Mock，**绝不打开任何真实设备**。
//!
//! ## TOC 坐标系
//!
//! 与 [`crate::cd::toc`] 一致：LBA 0 = 程序区第一个扇区（MSF `00:02:00`）。
//! Format 0 的 `Address` 字段在 `Msf=0` 时就是 LBA（大端 u32），
//! [`standard_toc_to_toc`] 直接构造 [`Toc`]（Track 01 的 INDEX 00 由 [`Toc::new`]
//! 按 `[0, start)` 归一化，HTOA 判定不会漏检）。
//!
//! ## Full TOC（Format 2）的字段语义
//!
//! Format 2 的 11 字节描述符（`ntddcdrm.h` 的 `CDROM_TOC_FULL_TOC_DATA_BLOCK`）：
//!
//! | 偏移 | 字段 | 语义 |
//! |---|---|---|
//! | 0 | `SessionNumber` | session 号（二进制） |
//! | 1 | `ADR/CONTROL` | ADR=1 才是 CD-DA 位置信息（其它值跳过） |
//! | 2 | `TNO` | 保留字段 |
//! | 3 | `POINT` | 01h..63h = 轨道号；A0h/A1h = 首/末轨；A2h = lead-out |
//! | 4..7 | `MsfExtra` | Lead-in Q 子通道的 `ATIME`（记录时间，可为 0）——**不是 INDEX 00** |
//! | 8..11 | `Msf` | TOC 内容：轨道 INDEX 01 / lead-out 的绝对 MSF；A0h/A1h 时首字节是轨号 |
//!
//! 所有字段都是**二进制整数**（MMC-3 §5.19.3.3），不是 BCD；只有 `Msf` 需要按
//! `MM:SS:FF` 换算（SS<60、FF<75）。CD Lead-in TOC **不包含 Track 02+ 的
//! INDEX 00**：Track 01 的 pregap 已由 Format 0 的 `start_lba > 0` 归一化成
//! INDEX 00（`Toc::htoa_candidate`），Track 02+ pregap 只能扫描程序区 Q 子通道
//! 获得（本模块不做）。因此 Full TOC 只用于**多 session 诊断**、「轨/lead-out
//! LBA 和 Format 0 交叉校验」以及尾随数据轨光盘的**音频区 lead-out 精确覆盖**
//! （[`Toc::with_audio_leadout_override`]；轨道起点/INDEX 00 仍保持 Format 0 口径）。
//!
//! 驱动对 `Msf` 的基准仍可能是「绝对 MSF（`00:02:00` = LBA 0）」或「程序区
//! 相对」两种实现，本模块用 Format 0 的精确轨起点/lead-out 自校准：只有
//! session 1 全部轨道与 lead-out 都精确命中且零失配才接受，否则丢弃换算结果并
//! 在 [`FullTocInfo::warnings`] 中说明（`Toc` 保持 Format 0 口径）。
//!
//! ## 多 session（Enhanced CD / CD-Extra）
//!
//! Format 0（`SessionTrack = 0`）通常包含全部 session 的轨道与末 session 的
//! lead-out。用首 session 同名轨起点及对应 session 的 0xA2 校准 Full TOC。
//! 当末音频轨与后续数据轨属于同一 session 时取数据轨 INDEX 01。跨 session
//! 时取末音频轨所在 session 的 0xA2。证据不足时保留未知的音频区边界。
//!
//! ## 错误分类（稳定码，给命令层/UI）
//!
//! 关键区分：**设备/盘符不存在**（`CD_INVALID_DRIVE`）不得被误报成「无盘」
//! （`CD_NO_DISC`）或「权限不足」（`CD_ACCESS_DENIED`）；**真实存在的光驱未就绪**
//! （初始化/换盘/设备已移除）保留 `CD_DEVICE_NOT_READY`，不能被判成非法盘符。
//!
//! | Win32 / 场景 | [`ProbeErrorKind`] | `[CODE]` |
//! |---|---|---|
//! | 盘符非 A-Z / 设备路径不存在 | `InvalidDrive` | `CD_INVALID_DRIVE` |
//! | `ERROR_NO_MEDIA_IN_DRIVE(1112)`（明确的「驱动器中没有介质」） | `NoMedia` | `CD_NO_DISC` |
//! | `ERROR_NOT_READY(21)` / `ERROR_MEDIA_CHANGED(1110)` / `ERROR_DEVICE_NOT_CONNECTED(1167)`（未就绪/换盘/设备已移除） | `DeviceNotReady` | `CD_DEVICE_NOT_READY` |
//! | `ERROR_FILE_NOT_FOUND(2)` / `PATH_NOT_FOUND(3)` / `INVALID_DRIVE(15)`（盘符/设备不存在） | `InvalidDrive` | `CD_INVALID_DRIVE` |
//! | `ERROR_ACCESS_DENIED(5)`（不应出现，出现即异常） | `AccessDenied` | `CD_ACCESS_DENIED` |
//! | `ERROR_SHARING_VIOLATION(32)` | `DeviceBusy` | `CD_DEVICE_BUSY` |
//! | `ERROR_INVALID_FUNCTION(1)` / `ERROR_NOT_SUPPORTED(50)` / 120 | `IoctlUnsupported` | `CD_IOCTL_UNSUPPORTED` |
//! | `ERROR_UNRECOGNIZED_VOLUME(1005)` | `UdfNotMounted` | `CD_UDF_NOT_MOUNTED` |
//! | TOC 可读但全部是数据轨 | `DataDisc` | `CD_DATA_DISC` |
//! | TOC 可读但无音频轨（其它形态） | `NotAudioCd` | `CD_NOT_AUDIO` |
//! | 驱动返回结构非法/长度不足 | `MalformedResponse` | `CD_MALFORMED_RESPONSE` |
//! | 其它 | `Io` | `CD_IO_ERROR` |
//!
//! SCSI 回退（`READ TOC/PMA/ATIP`）沿用同一分类：SPTI 内部的 Win32 2/3/15 还原为
//! `InvalidDrive`，21/1110/1167 保持 `DeviceNotReady`；Sense Key 2/ASC 3Ah
//! （Medium Not Present）为 `NoMedia`，Sense Key 2/6 为 `DeviceNotReady`。只有真正的
//! `ERROR_INVALID_FUNCTION` / `ERROR_NOT_SUPPORTED` / Sense 5/20h 才归
//! `IoctlUnsupported`；其余回退失败不得被末尾的「全部不支持」覆盖。
//!
//! ## 真实设备验证清单（无盘无法覆盖，留给真机验收）
//!
//! 1. 空托盘 → `CD_NO_DISC`（明确 `ERROR_NO_MEDIA_IN_DRIVE`）或
//!    `CD_DEVICE_NOT_READY`（Windows 常上报 `ERROR_NOT_READY`）；两者都不得是
//!    `CD_INVALID_DRIVE`，且不弹系统「驱动器中没有磁盘」对话框：用
//!    `SetThreadErrorMode(SEM_FAILCRITICALERRORS)` 抑制；
//! 2. 纯音频 CD → Track 列表/lead-out 与 EAC/XLD 一致；
//! 3. HTOA 盘 → `toc.htoa_candidate()` 非空（Track 01 INDEX 00 由 Format 0 归一化）；
//! 4. CD-Extra → `full_toc.is_multi_session()` 为真、`full_toc.sessions[1]` 为数据
//!    session，`toc.audio_leadout_lba()` 取音频 session 的 0xA2；
//! 5. `identity` 的 vendor/product 能命中 `DriveOffsets.bin`（BDR-UD04 = +667）。

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use crate::cd::offsets::{DriveOffsetTable, MatchedOffset};
use crate::cd::toc::{Toc, Track, TrackKind};

// ─── IOCTL / 结构常量 ────────────────────────────────────────────────────────

/// `IOCTL_CDROM_READ_TOC_EX` = `CTL_CODE(FILE_DEVICE_CD_ROM=0x02, 0x15,
/// METHOD_BUFFERED=0, FILE_READ_ACCESS=1)`。
pub const IOCTL_CDROM_READ_TOC_EX: u32 = 0x0002_4054;
/// 传统 `IOCTL_CDROM_READ_TOC` = `CTL_CODE(FILE_DEVICE_CD_ROM=0x02, 0x00,
/// METHOD_BUFFERED=0, FILE_READ_ACCESS=1)`。
///
/// R78：部分 USB 桥（真机 ASUS SDRW-08U7M-U）不实现 `READ_TOC_EX`（`ERROR_INVALID_FUNCTION`），
/// 但实现传统 `READ TOC`；输出结构同为 `CDROM_TOC`，但其 `Address[4]` 恒为
/// **二进制 MSF**（`[0, M, S, F]`），必须用 [`parse_standard_toc_response_msf`]
/// 解码，不能按 Format 0 的大端 LBA 解析。
pub const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
/// `IOCTL_STORAGE_QUERY_PROPERTY` = `CTL_CODE(FILE_DEVICE_MASS_STORAGE=0x2D,
/// 0x500, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0)`（与 `scsi::spti` 同值）。
pub const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;

const FILE_DEVICE_CD_ROM: u32 = 0x0000_0002;
const IOCTL_FUNCTION_READ_TOC: u32 = 0x0000;
const IOCTL_FUNCTION_READ_TOC_EX: u32 = 0x0015;
const METHOD_BUFFERED: u32 = 0;
const FILE_READ_ACCESS: u32 = 1;
const FILE_DEVICE_MASS_STORAGE: u32 = 0x0000_002D;
const IOCTL_FUNCTION_STORAGE_QUERY_PROPERTY: u32 = 0x0500;
const FILE_ANY_ACCESS: u32 = 0;

/// `READ_TOC_EX` 输入格式：标准 TOC（首 session、INDEX 01、LBA 地址）。
pub const TOC_FORMAT_STANDARD: u8 = 0x00;
/// `READ_TOC_EX` 输入格式：多 session 信息（`CDROM_TOC_SESSION_DATA`）。
pub const TOC_FORMAT_SESSION: u8 = 0x01;
/// `READ_TOC_EX` 输入格式：Full TOC（全 session 的轨起点/lead-out；不含 INDEX 00）。
pub const TOC_FORMAT_FULL: u8 = 0x02;
/// `READ_TOC_EX` 输入格式：CD-TEXT。
pub const TOC_FORMAT_CD_TEXT: u8 = 0x05;

/// `CDROM_TOC` 固定头长度：`Length[2] + FirstTrack + LastTrack`。
const TOC_HEADER_BYTES: usize = 4;
/// Format 0 单个轨道描述符长度（Reserved/AdrControl/TrackNumber/Reserved/Address[4]）。
const STANDARD_TOC_DESCRIPTOR_BYTES: usize = 8;
/// Format 2 单个描述符长度（MMC 11 字节）。
const FULL_TOC_DESCRIPTOR_BYTES: usize = 11;
/// Format 5 单个 CD-TEXT pack 长度。
const CD_TEXT_PACK_BYTES: usize = 18;
/// Lead-out 伪轨号（Format 0 最后一个描述符）。
pub const LEADOUT_TRACK_NUMBER: u8 = 0xAA;
/// Full TOC 伪轨：首 session 首轨。
const POINT_FIRST_TRACK: u8 = 0xA0;
/// Full TOC 伪轨：首 session 末轨。
const POINT_LAST_TRACK: u8 = 0xA1;
/// Full TOC 伪轨：首 session lead-out。
const POINT_LEADOUT: u8 = 0xA2;
/// control 字节的「数据轨」位（0x04 = data track；为 0 = 音频）。
const CONTROL_DATA_TRACK: u8 = 0x04;
/// 绝对 MSF 基准：MSF `00:02:00` ↔ LBA 0（Red Book 2 秒 lead-in）。
const MSF_LBA_ORIGIN_FRAMES: u32 = 150;

/// Format 0 响应缓冲（4 + 100×8 字节封顶，留余量）。
const STANDARD_TOC_OUTPUT_BYTES: usize = 1024;
/// Format 1（会话信息）响应缓冲（4 + 100×8 字节）。
const SESSION_INFO_OUTPUT_BYTES: usize = 1024;
/// Format 2 响应缓冲（11 字节×N 描述符；覆盖 99 轨 + 多 session）。
const FULL_TOC_OUTPUT_BYTES: usize = 4096;
/// Format 5 响应缓冲（CD-TEXT pack 18 字节×N；只取 block 0，通常 1–4 KiB）。
const CD_TEXT_OUTPUT_BYTES: usize = 8192;
/// `STORAGE_DEVICE_DESCRIPTOR` + 字符串区缓冲。
const STORAGE_DESCRIPTOR_OUTPUT_BYTES: usize = 1024;
/// `STORAGE_DEVICE_DESCRIPTOR` 二次读取上限（防御异常驱动）。
const STORAGE_DESCRIPTOR_MAX_BYTES: usize = 64 * 1024;
/// `STORAGE_PROPERTY_QUERY` 结构长度（PropertyId/QueryType/AdditionalParameters[1]）。
const STORAGE_PROPERTY_QUERY_BYTES: usize = 12;
/// `STORAGE_DEVICE_DESCRIPTOR` 最小长度（到 `RawPropertiesLength` 为止）。
const STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES: usize = 36;
/// `STORAGE_PROPERTY_ID::StorageDeviceProperty`。
const STORAGE_DEVICE_PROPERTY: u32 = 0;
/// `STORAGE_QUERY_TYPE::PropertyStandardQuery`。
const PROPERTY_STANDARD_QUERY: u32 = 0;
/// SCSI 外围设备类型：CD-ROM（`STORAGE_DEVICE_DESCRIPTOR.DeviceType`）。
const SCSI_PERIPHERAL_CDROM: u8 = 0x05;

// Win32 常量（kernel32）。
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE_VALUE: isize = -1;
/// `SEM_FAILCRITICALERRORS`：抑制空光驱/坏介质触发的系统模态对话框。
const SEM_FAILCRITICALERRORS: u32 = 0x0001;

// Win32 错误码（与 `scsi::spti`/`disc::fs_backend` 同值）。
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_DRIVE: u32 = 15;
const ERROR_NOT_READY: u32 = 21;
const ERROR_SHARING_VIOLATION: u32 = 32;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
const ERROR_UNRECOGNIZED_VOLUME: u32 = 1005;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_MEDIA_CHANGED: u32 = 1110;
const ERROR_NO_MEDIA_IN_DRIVE: u32 = 1112;
const ERROR_IO_DEVICE: u32 = 1117;
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;

/// 按 Windows SDK `CTL_CODE` 宏计算 IOCTL 控制码（纯函数，单测用）。
pub const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

// 编译期锁定 IOCTL 常量与 CTL_CODE 组合一致。
const _: () = assert!(
    IOCTL_CDROM_READ_TOC_EX
        == ctl_code(
            FILE_DEVICE_CD_ROM,
            IOCTL_FUNCTION_READ_TOC_EX,
            METHOD_BUFFERED,
            FILE_READ_ACCESS,
        )
);
const _: () = assert!(
    IOCTL_CDROM_READ_TOC
        == ctl_code(
            FILE_DEVICE_CD_ROM,
            IOCTL_FUNCTION_READ_TOC,
            METHOD_BUFFERED,
            FILE_READ_ACCESS,
        )
);
const _: () = assert!(
    IOCTL_STORAGE_QUERY_PROPERTY
        == ctl_code(
            FILE_DEVICE_MASS_STORAGE,
            IOCTL_FUNCTION_STORAGE_QUERY_PROPERTY,
            METHOD_BUFFERED,
            FILE_ANY_ACCESS,
        )
);

// ─── 错误 ───────────────────────────────────────────────────────────────────

/// CD 探测错误分类（稳定；命令层映射成 `[CODE]` 给前端）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProbeErrorKind {
    /// 盘符/设备不存在或非法（不含真实存在但未就绪的光驱）。
    InvalidDrive,
    /// 明确的「没有介质」（空托盘；Win32 `ERROR_NO_MEDIA_IN_DRIVE`）。
    NoMedia,
    /// 设备未就绪（初始化/换盘/托盘动作中/设备已移除；不等于非法盘符）。
    DeviceNotReady,
    /// 打开设备被拒绝（权限不足/被独占；权限提示只在这种情况给出）。
    AccessDenied,
    /// 设备被其它程序占用。
    DeviceBusy,
    /// 设备不支持该 IOCTL（非光驱/虚拟光驱/过滤驱动）。
    IoctlUnsupported,
    /// 有介质但卷未挂载/未识别（UDF 未挂载等）。
    UdfNotMounted,
    /// TOC 可读但全部是数据轨（纯数据 CD）。
    DataDisc,
    /// TOC 可读但没有音频轨。
    NotAudioCd,
    /// TOC 为空/无轨道：空白可写介质或尚未写入音轨的盘（R78）。
    BlankWritable,
    /// 介质是 DVD/蓝光/UHD 等视频盘（不是 CD；R78）。
    VideoDisc,
    /// 驱动返回的结构非法/长度不足。
    MalformedResponse,
    /// 其它 IO 错误。
    Io,
}

impl ProbeErrorKind {
    /// 稳定错误码（`[CODE]` 前缀）。
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidDrive => "CD_INVALID_DRIVE",
            Self::NoMedia => "CD_NO_DISC",
            Self::DeviceNotReady => "CD_DEVICE_NOT_READY",
            Self::AccessDenied => "CD_ACCESS_DENIED",
            Self::DeviceBusy => "CD_DEVICE_BUSY",
            Self::IoctlUnsupported => "CD_IOCTL_UNSUPPORTED",
            Self::UdfNotMounted => "CD_UDF_NOT_MOUNTED",
            Self::DataDisc => "CD_DATA_DISC",
            Self::NotAudioCd => "CD_NOT_AUDIO",
            // R78：空白可写介质（无音轨）与视频光盘（DVD/BD/UHD）分开报，均给出可行动作。
            Self::BlankWritable => "CD_NO_AUDIO_TRACKS",
            Self::VideoDisc => "CD_VIDEO_DISC",
            Self::MalformedResponse => "CD_MALFORMED_RESPONSE",
            Self::Io => "CD_IO_ERROR",
        }
    }

    /// 中文标签（日志/UI 兜底文案）。
    pub fn label(self) -> &'static str {
        match self {
            Self::InvalidDrive => "盘符/设备不存在或非法",
            Self::NoMedia => "无介质（空托盘/驱动器中没有光盘）",
            Self::DeviceNotReady => "设备未就绪（初始化/换盘/设备已移除）",
            Self::AccessDenied => "拒绝访问（权限不足/被占用）",
            Self::DeviceBusy => "光驱被其它程序占用",
            Self::IoctlUnsupported => "设备不支持 CDROM IOCTL（可能不是光驱/虚拟光驱）",
            Self::UdfNotMounted => "介质已插入但卷未识别（UDF 未挂载）",
            Self::DataDisc => "纯数据 CD（没有音频轨）",
            Self::NotAudioCd => "不是音频 CD（TOC 中没有音频轨）",
            Self::BlankWritable => "空白可写介质（TOC 无音轨）",
            Self::VideoDisc => "视频光盘（DVD/蓝光/UHD，不是 CD）",
            Self::MalformedResponse => "驱动返回的 TOC/设备信息非法",
            Self::Io => "设备 IO 错误",
        }
    }
}

/// CD 探测错误（分类 + 可展示消息 + 可选 Win32 错误码）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeError {
    /// 稳定分类。
    pub kind: ProbeErrorKind,
    /// 人类可读描述。
    pub message: String,
    /// 原始 Win32 错误码（有则记录）。
    pub win32: Option<u32>,
    /// 失败的操作名（`CreateFileW` / `DeviceIoControl` / 解析阶段）。
    pub operation: Option<&'static str>,
}

/// Win32 错误码 → 稳定分类（纯函数；单测直接覆盖）。
///
/// - `2/3/15` 是「盘符/设备路径不存在」，必须与「无介质」「未就绪」分开；
/// - `21/1110/1167` 是真实设备未就绪/换盘/移除，**不得**判成非法盘符；
/// - `1112` 才是明确的「驱动器中没有介质」。
fn win32_error_kind(code: u32) -> ProbeErrorKind {
    match code {
        ERROR_ACCESS_DENIED => ProbeErrorKind::AccessDenied,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_INVALID_DRIVE => {
            ProbeErrorKind::InvalidDrive
        }
        ERROR_NO_MEDIA_IN_DRIVE => ProbeErrorKind::NoMedia,
        ERROR_NOT_READY | ERROR_MEDIA_CHANGED | ERROR_DEVICE_NOT_CONNECTED => {
            ProbeErrorKind::DeviceNotReady
        }
        ERROR_SHARING_VIOLATION => ProbeErrorKind::DeviceBusy,
        ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_CALL_NOT_IMPLEMENTED => {
            ProbeErrorKind::IoctlUnsupported
        }
        ERROR_UNRECOGNIZED_VOLUME => ProbeErrorKind::UdfNotMounted,
        ERROR_INVALID_PARAMETER | ERROR_IO_DEVICE => ProbeErrorKind::Io,
        _ => ProbeErrorKind::Io,
    }
}

impl ProbeError {
    /// 构造错误。
    pub fn new(kind: ProbeErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            win32: None,
            operation: None,
        }
    }

    /// 由 Win32 错误码构造（按 [`win32_error_kind`] 分类表映射）。
    ///
    /// 注意：Windows 空托盘可能上报 `ERROR_NOT_READY(21)` 或
    /// `ERROR_NO_MEDIA_IN_DRIVE(1112)`；前者是「设备未就绪」、后者才是明确的
    /// 「无介质」。两者都不是 `CD_INVALID_DRIVE`，权限提示也只在 `ACCESS_DENIED` 出现。
    pub fn from_win32(code: u32, operation: &'static str) -> Self {
        let kind = win32_error_kind(code);
        let mut error = Self::new(
            kind,
            format!(
                "{operation} 失败：Win32 错误 {code}（{}）",
                win32_error_text(code)
            ),
        );
        if kind == ProbeErrorKind::InvalidDrive {
            // 盘符/设备不存在是排障动作明确的错误；不要混入「无盘/权限」提示。
            error
                .message
                .push_str("；该盘符/设备不存在（未连接或未分配盘符）");
        }
        error.win32 = Some(code);
        error.operation = Some(operation);
        error
    }

    /// 由一次失败的 [`CdromIoctl`] 调用构造错误（保留分类/错误码）。
    ///
    /// Windows 与 [`ProbeError::from_win32`] 完全一致；Linux 上的底层是 `SG_IO` /
    /// 内核 CDROM ioctl，并不是 Win32，因此错误文案不得出现 `Win32 错误` 或
    /// `ERROR_*` 字样（P2-E：Linux CD-TEXT / Full TOC 诊断曾泄漏
    /// “Win32 错误 1117（ERROR_IO_DEVICE：设备 IO 错误）”）。
    pub fn from_ioctl_error(error: Win32Error) -> Self {
        #[cfg(target_os = "linux")]
        {
            let mut probe = Self::from_win32(error.code, error.operation);
            probe.message = format!(
                "{} 失败：{}（错误码 {}）",
                error.operation,
                linux_error_text(error.code),
                error.code
            );
            probe
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::from_win32(error.code, error.operation)
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "CD 探测失败 [{}]：{}",
            self.kind.code(),
            self.message
        )
    }
}

impl Error for ProbeError {}

/// Win32 错误码的中文说明（排障用；纯函数）。
pub fn win32_error_text(code: u32) -> &'static str {
    match code {
        ERROR_INVALID_FUNCTION => "ERROR_INVALID_FUNCTION：设备不支持该 IOCTL（非光驱/虚拟光驱）",
        ERROR_FILE_NOT_FOUND => "ERROR_FILE_NOT_FOUND：设备路径不存在",
        ERROR_PATH_NOT_FOUND => "ERROR_PATH_NOT_FOUND：设备路径不存在",
        ERROR_ACCESS_DENIED => "ERROR_ACCESS_DENIED：拒绝访问（权限不足或设备被占用）",
        ERROR_INVALID_DRIVE => "ERROR_INVALID_DRIVE：盘符不存在",
        ERROR_NOT_READY => "ERROR_NOT_READY：设备未就绪（初始化/换盘/托盘动作中）",
        ERROR_SHARING_VIOLATION => "ERROR_SHARING_VIOLATION：设备被占用",
        ERROR_NOT_SUPPORTED => "ERROR_NOT_SUPPORTED：不支持该请求",
        ERROR_INVALID_PARAMETER => "ERROR_INVALID_PARAMETER：请求参数非法",
        ERROR_CALL_NOT_IMPLEMENTED => "ERROR_CALL_NOT_IMPLEMENTED：未实现（非 Windows 构建）",
        ERROR_UNRECOGNIZED_VOLUME => "ERROR_UNRECOGNIZED_VOLUME：无法识别的卷（UDF 未挂载）",
        ERROR_MEDIA_CHANGED => "ERROR_MEDIA_CHANGED：介质已更换（请稍后重试）",
        ERROR_NO_MEDIA_IN_DRIVE => "ERROR_NO_MEDIA_IN_DRIVE：驱动器中没有介质",
        ERROR_IO_DEVICE => "ERROR_IO_DEVICE：设备 IO 错误",
        ERROR_DEVICE_NOT_CONNECTED => "ERROR_DEVICE_NOT_CONNECTED：设备未连接/已移除",
        _ => "未知 Win32 错误",
    }
}

/// Linux ioctl/SCSI 错误的纯中文说明（**禁止**出现 `Win32` / `ERROR_*` 字样）。
///
/// 底层的 `linux_device_io_control` 仍以 [`Win32Error`] 表达错误码（与 Windows 共用
/// 分类表），但 Linux 用户的诊断/错误里展示 Win32 术语会误导排障方向。
#[cfg(target_os = "linux")]
fn linux_error_text(code: u32) -> &'static str {
    match code {
        ERROR_INVALID_FUNCTION => "设备不支持该 IOCTL（非光驱/虚拟光驱）",
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => "设备路径不存在",
        ERROR_ACCESS_DENIED => "拒绝访问（权限不足或设备被占用）",
        ERROR_INVALID_DRIVE => "盘符/设备不存在",
        ERROR_NOT_READY => "设备未就绪（初始化/换盘/托盘动作中）",
        ERROR_SHARING_VIOLATION => "设备被其它程序占用",
        ERROR_NOT_SUPPORTED => "设备不支持该请求",
        ERROR_INVALID_PARAMETER => "请求参数非法",
        ERROR_CALL_NOT_IMPLEMENTED => "当前平台未实现该请求",
        ERROR_UNRECOGNIZED_VOLUME => "无法识别的卷（UDF 未挂载）",
        ERROR_MEDIA_CHANGED => "介质已更换（请稍后重试）",
        ERROR_NO_MEDIA_IN_DRIVE => "驱动器中没有介质",
        ERROR_IO_DEVICE => "设备 I/O 错误",
        ERROR_DEVICE_NOT_CONNECTED => "设备未连接/已移除",
        _ => "未知设备错误",
    }
}

// ─── 盘符 / 设备路径 ────────────────────────────────────────────────────────

/// 盘符/槽位 → 设备路径。
///
/// - Windows：`\\.\F:`（非 ASCII 字母返回 `None`）；
/// - Linux：Linux 槽位 `'0'..='9'` / `'a'..='z'` → `/dev/srN`；大写 `'A'..='Z'`
///   是 Windows 盘符 → `\\.\X:`（**绝不**折叠成小写槽位，`'F'` ≠ `sr15`）。
pub fn device_path(drive_letter: char) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Some(path) = crate::linux_hw::slot_device_path(drive_letter) {
            return Some(path);
        }
        if drive_letter.is_ascii_uppercase() {
            return Some(format!("\\\\.\\{drive_letter}:"));
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let upper = drive_letter.to_ascii_uppercase();
        if !upper.is_ascii_alphabetic() {
            return None;
        }
        Some(format!("\\\\.\\{upper}:"))
    }
}

/// 非法盘符/槽位错误文案（**按平台保留输入语法**；Linux 明确 0..=35 范围）。
fn invalid_drive_message(drive_letter: char) -> String {
    #[cfg(target_os = "linux")]
    {
        format!(
            "非法光驱标识 {drive_letter:?}：Linux 仅接受 /dev/sr0..sr35、sr0..sr35、\
             dev:/dev/srN 或 dev:srN，或槽位字符 '0'..='9' / 'a'..='z'（0..=35；\
             不支持 Windows 盘符路径）"
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        format!("非法盘符 {drive_letter:?}（只接受 A-Z 字母）")
    }
}

/// 探测入口的盘符归一化：Windows 大写；Linux 保留槽位（大写 Windows 盘符也保留）。
fn normalize_probe_letter(letter: char) -> char {
    #[cfg(target_os = "linux")]
    {
        crate::linux_hw::normalize_slot_char(letter).unwrap_or(letter)
    }
    #[cfg(not(target_os = "linux"))]
    {
        letter.to_ascii_uppercase()
    }
}

// ─── 传输层抽象（真实设备 / Mock）───────────────────────────────────────────

/// 一次失败的 Win32 调用（`GetLastError()` + 操作名）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Win32Error {
    /// Win32 错误码。
    pub code: u32,
    /// 失败的操作名。
    pub operation: &'static str,
}

/// CDROM 设备 IOCTL 抽象：生产实现 = [`Win32CdromDevice`]；单测 = Mock
/// （**不打开真实设备**）。
pub trait CdromIoctl {
    /// 设备路径（`\\.\F:`；Mock 返回伪路径）。
    fn device_path(&self) -> &str;

    /// 同步 `DeviceIoControl`：发送 `input`，返回 `output_size` 字节的输出
    /// （按驱动上报的实际长度截断）。
    fn ioctl(&mut self, code: u32, input: &[u8], output_size: usize)
    -> Result<Vec<u8>, Win32Error>;
}

/// 打开 CDROM 设备的工厂抽象（每次 `probe` 打开一次、结束即关）。
pub trait CdromIoctlFactory: Send + Sync {
    /// 打开盘符对应设备（Mock 返回脚本化设备）。
    fn open(&self, drive_letter: char) -> Result<Box<dyn CdromIoctl>, ProbeError>;
}

/// 生产工厂：`CreateFileW` 打开 `\\.\X:`（`GENERIC_READ` + 共享读写，免管理员）。
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32Cdrom;

impl CdromIoctlFactory for Win32Cdrom {
    fn open(&self, drive_letter: char) -> Result<Box<dyn CdromIoctl>, ProbeError> {
        Ok(Box::new(Win32CdromDevice::open(drive_letter)?))
    }
}

/// 真实 CDROM 设备句柄（Windows `CreateFileW` / Linux `/dev/srN`；**测试禁止构造**）。
pub struct Win32CdromDevice {
    #[cfg(windows)]
    handle: isize,
    #[cfg(target_os = "linux")]
    handle: crate::linux_hw::SrHandle,
    #[cfg(not(any(windows, target_os = "linux")))]
    handle: isize,
    path: String,
}

impl fmt::Debug for Win32CdromDevice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Win32CdromDevice")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Win32CdromDevice {
    /// 打开盘符对应的 CDROM 设备（真实设备调用；只在生产 `probe` 路径使用）。
    pub fn open(drive_letter: char) -> Result<Self, ProbeError> {
        let path = device_path(drive_letter).ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::InvalidDrive,
                invalid_drive_message(drive_letter),
            )
        })?;
        // P2-4：Linux 上大写字母（如 `cd probe --drive Z`）会被 `device_path`
        // 映射成 Windows 设备路径 `\\.\Z:`。Linux 没有这种设备节点，若直接
        // `File::open`，错误消息会误导性地展示 Windows 路径；必须在打开前用
        // Linux 原生语义拒绝，并给出可行动的槽位说明。
        #[cfg(target_os = "linux")]
        {
            if !path.starts_with("/dev/") {
                return Err(ProbeError::new(
                    ProbeErrorKind::InvalidDrive,
                    format!(
                        "无效的 Linux 光驱设备标识（收到 \"{drive_letter}\"）：Linux 仅接受 \
                         /dev/sr0..sr35、sr0..sr35（0..=35）或槽位 0-9/a-z，\
                         不支持 Windows 盘符路径"
                    ),
                ));
            }
        }
        let handle = open_device_handle(&path)?;
        Ok(Self { handle, path })
    }
}

impl CdromIoctl for Win32CdromDevice {
    fn device_path(&self) -> &str {
        &self.path
    }

    fn ioctl(
        &mut self,
        code: u32,
        input: &[u8],
        output_size: usize,
    ) -> Result<Vec<u8>, Win32Error> {
        #[cfg(windows)]
        {
            device_io_control(self.handle, code, input, output_size)
        }
        #[cfg(target_os = "linux")]
        {
            linux_device_io_control(&self.handle, code, input, output_size)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (code, input, output_size);
            Err(Win32Error {
                code: ERROR_CALL_NOT_IMPLEMENTED,
                operation: "CDROM ioctl（当前平台未实现）",
            })
        }
    }
}

impl Drop for Win32CdromDevice {
    fn drop(&mut self) {
        #[cfg(windows)]
        close_device_handle(self.handle);
    }
}

// ─── 纯解析：标准 TOC（Format 0）────────────────────────────────────────────

/// Format 0 的单个轨道描述符（含 lead-out 伪轨）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandardTocEntry {
    /// 轨道号（0xAA = lead-out 伪轨）。
    pub track_number: u8,
    /// ADR（高 4 位；1 = CD-DA 位置信息）。
    pub adr: u8,
    /// CONTROL（低 4 位；bit2 = 数据轨）。
    pub control: u8,
    /// 是否数据轨（`control & 0x04 != 0`）。
    pub is_data: bool,
    /// 绝对 LBA（`Msf=0` 时驱动直接返回 LBA；LBA 0 = 程序区起点）。
    pub lba: u32,
}

impl StandardTocEntry {
    /// 是否 lead-out 伪轨。
    pub fn is_leadout(&self) -> bool {
        self.track_number == LEADOUT_TRACK_NUMBER
    }

    /// 轨道类型。
    pub fn kind(&self) -> TrackKind {
        if self.is_data {
            TrackKind::Data
        } else {
            TrackKind::Audio
        }
    }
}

/// Format 0 标准 TOC 的解析结果（**首 session**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandardTocData {
    /// 头里的首个轨道号（正常恒为 1）。
    pub first_track: u8,
    /// 头里的最后轨道号。
    pub last_track: u8,
    /// 轨道描述符（按驱动返回顺序，**不含** lead-out 伪轨：0xAA 的 LBA 单独存
    /// [`StandardTocData::leadout_lba`]，不进入 `entries`）。
    pub entries: Vec<StandardTocEntry>,
    /// lead-out LBA（最后一个 0xAA 描述符）。
    pub leadout_lba: Option<u32>,
}

impl StandardTocData {
    /// 真实轨道（不含 lead-out 伪轨）。
    pub fn tracks(&self) -> impl Iterator<Item = &StandardTocEntry> {
        self.entries.iter().filter(|entry| !entry.is_leadout())
    }

    /// 音频轨数量。
    pub fn audio_track_count(&self) -> usize {
        self.tracks().filter(|entry| !entry.is_data).count()
    }

    /// 数据轨数量。
    pub fn data_track_count(&self) -> usize {
        self.tracks().filter(|entry| entry.is_data).count()
    }

    /// 是否「空 TOC」（没有任何真实轨道：空白可写介质或未写入音轨的盘）。
    ///
    /// R78：部分驱动/桥对空白 CD-RW 返回 `FirstTrack=1 LastTrack=0` 或
    /// 长度为 2（无描述符）的合法响应；旧实现一律判 `CD_MALFORMED_RESPONSE`，
    /// 用户只看到「驱动返回的 TOC 结构非法」而拿不到「空白盘」的可行动作。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.leadout_lba.is_none() && self.last_track == 0
    }
}

/// 解析 `IOCTL_CDROM_READ_TOC_EX(Format 0)` 的响应字节（纯函数；`Address` = 大端 LBA）。
///
/// 结构（`ntddcdrm.h` 的 `CDROM_TOC`）：
/// `Length[2]`（大端，**不含**自身 2 字节）、`FirstTrack`、`LastTrack`，
/// 之后是 8 字节轨道描述符序列（最后一个为 0xAA lead-out）。
pub fn parse_standard_toc_response(bytes: &[u8]) -> Result<StandardTocData, ProbeError> {
    parse_standard_toc_with_address(bytes, "标准 TOC", |address| {
        Ok(u32::from_be_bytes([
            address[0], address[1], address[2], address[3],
        ]))
    })
}

/// 解析传统 `IOCTL_CDROM_READ_TOC` 的响应字节（纯函数；`Address` 是二进制 MSF）。
///
/// Windows WDK 规定传统 `IOCTL_CDROM_READ_TOC` 的 `CDROM_TOC.TrackData[].Address`
/// 恒为 `[0, M, S, F]` 二进制 MSF（**不是**大端 LBA）：`[0, 0, 2, 0]` = 绝对
/// `00:02:00` = LBA 0，`[0, 3, 20, 15]` = 绝对帧 15015 = LBA 14865。若按大端
/// LBA 解码，会分别读成 512 与 201743（轨道整体错位）。
pub fn parse_standard_toc_response_msf(bytes: &[u8]) -> Result<StandardTocData, ProbeError> {
    parse_standard_toc_with_address(bytes, "传统 TOC", decode_absolute_msf_lba)
}

/// 传统 `CDROM_TOC` 的 `Address[4]` = `[0, M, S, F]` 二进制 MSF → 程序区 LBA。
///
/// LBA 0 = 绝对 MSF `00:02:00`，因此必须减去 2 秒 lead-in 的 150 帧；`Address[0]`
/// 是保留字节（Windows `cdrom.sys` 恒填 0），`SS < 60`、`FF < 75`。
fn decode_absolute_msf_lba(address: &[u8]) -> Result<u32, ProbeError> {
    debug_assert_eq!(address.len(), 4);
    let reserved = address[0];
    let minutes = u32::from(address[1]);
    let seconds = u32::from(address[2]);
    let frames = u32::from(address[3]);
    if reserved != 0 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!("传统 TOC 的 MSF 地址首字节必须为 0（实际 {reserved}）"),
        ));
    }
    if seconds >= 60 || frames >= 75 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "传统 TOC 的 MSF 地址越界：{minutes:02}:{seconds:02}:{frames:02}\
                 （SS<60、FF<75）"
            ),
        ));
    }
    let absolute_frames = minutes
        .checked_mul(60 * 75)
        .and_then(|value| value.checked_add(seconds * 75 + frames))
        .ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::MalformedResponse,
                "传统 TOC 的 MSF 地址超出 u32 帧数范围",
            )
        })?;
    absolute_frames
        .checked_sub(MSF_LBA_ORIGIN_FRAMES)
        .ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::MalformedResponse,
                format!(
                    "传统 TOC 的 MSF 地址 {minutes:02}:{seconds:02}:{frames:02} \
                     早于程序区起点 00:02:00（绝对帧 {absolute_frames} < 150）"
                ),
            )
        })
}

/// 共享的 `CDROM_TOC` 头/描述符解析；`Address[4]` 由 `decode_address` 解释。
fn parse_standard_toc_with_address(
    bytes: &[u8],
    what: &'static str,
    decode_address: impl Fn(&[u8]) -> Result<u32, ProbeError>,
) -> Result<StandardTocData, ProbeError> {
    if bytes.len() < TOC_HEADER_BYTES {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "{what} 响应只有 {} 字节（至少需要 {TOC_HEADER_BYTES} 字节头）",
                bytes.len()
            ),
        ));
    }
    let declared = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    // Length = 头部剩余（FirstTrack/LastTrack）+ 描述符；总长 = 2 + Length。
    let end = declared
        .checked_add(2)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::MalformedResponse,
                format!(
                    "{what} 声明长度 {} 超出实际响应 {} 字节",
                    declared,
                    bytes.len()
                ),
            )
        })?;
    if declared < 2 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!("{what} 声明长度 {declared} 小于头部字段长度 2"),
        ));
    }
    let first_track = bytes[2];
    let last_track = bytes[3];
    // R78：`LastTrack == 0`（TOC 无轨道）是空白/未写入介质在部分驱动上的合法响应
    // （ASUS USB 桥实测分支），不再误报为「结构非法」。其它越界仍按结构非法处理。
    if last_track == 0 {
        return Ok(StandardTocData {
            first_track,
            last_track: 0,
            entries: Vec::new(),
            leadout_lba: None,
        });
    }
    if first_track == 0 || first_track > last_track || last_track > 99 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!("{what} 头非法：FirstTrack={first_track} LastTrack={last_track}"),
        ));
    }

    let body = &bytes[TOC_HEADER_BYTES..end];
    let mut entries = Vec::new();
    let mut leadout_lba = None;
    for descriptor in body.chunks_exact(STANDARD_TOC_DESCRIPTOR_BYTES) {
        let adr_control = descriptor[1];
        let track_number = descriptor[2];
        let is_leadout = track_number == LEADOUT_TRACK_NUMBER;
        // 0 = 驱动填充的空描述符；A0/A1/A2 伪轨（个别驱动在 Format 0 里也返回）：
        // 都不进入轨道列表。必须在解释 Address 之前跳过——伪轨的地址字段不是
        // 合法 MSF（例如 A0 的首轨号），按 MSF 解码会误拒整张 TOC。
        if !is_leadout
            && (track_number == 0 || (POINT_FIRST_TRACK..=POINT_LEADOUT).contains(&track_number))
        {
            continue;
        }
        let entry = StandardTocEntry {
            track_number,
            adr: adr_control >> 4,
            control: adr_control & 0x0F,
            is_data: adr_control & CONTROL_DATA_TRACK != 0,
            lba: decode_address(&descriptor[4..8])?,
        };
        if is_leadout {
            leadout_lba = Some(entry.lba);
        } else {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        // R78：合法头 + 无轨道描述符 = 空白/无音轨介质（不是结构非法）。
        return Ok(StandardTocData {
            first_track,
            last_track: 0,
            entries: Vec::new(),
            leadout_lba,
        });
    }
    Ok(StandardTocData {
        first_track,
        last_track,
        entries,
        leadout_lba,
    })
}

/// 由标准 TOC 构造 [`Toc`]（纯函数）。
///
/// - 轨道号必须 1..=N 连续（首 session 恒从 1 开始）；
/// - lead-out 必须存在且大于所有轨起点；
/// - Track 01 的 INDEX 00 由 [`Toc::new`] 按 `[0, start_lba)` 归一化。
pub fn standard_toc_to_toc(data: &StandardTocData) -> Result<Toc, ProbeError> {
    // 公开函数：先校验头声明的轨号范围，避免 `last - first` 下溢 panic。
    if data.first_track != 1 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "标准 TOC 首 session 首轨为 {}（音频 CD 首 session 必须从轨道 1 开始）",
                data.first_track
            ),
        ));
    }
    if data.first_track > data.last_track || data.last_track > 99 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "标准 TOC 头轨号范围非法：FirstTrack={} LastTrack={}（必须 1 <= first <= last <= 99）",
                data.first_track, data.last_track
            ),
        ));
    }
    let leadout_lba = data.leadout_lba.ok_or_else(|| {
        ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            "标准 TOC 缺少 lead-out（0xAA）描述符",
        )
    })?;
    let mut tracks: Vec<Track> = data
        .tracks()
        .map(|entry| {
            let track = if entry.is_data {
                Track::data(entry.track_number, entry.lba)
            } else {
                Track::audio(entry.track_number, entry.lba)
            };
            // M10①：PRE（0x01）/ DCP（0x02）/ 4CH（0x08）等 Control 位不能丢。
            track.with_control(entry.control)
        })
        .collect();
    // 防御：驱动偶发重复/乱序描述符 → 按轨号稳定排序（同号保留第一个）。
    tracks.sort_by_key(|track| track.number);
    tracks.dedup_by_key(|track| track.number);
    if tracks.len() != (data.last_track - data.first_track + 1) as usize {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "标准 TOC 轨道数 {} 与头声明 {first}..={last} 不一致",
                tracks.len(),
                first = data.first_track,
                last = data.last_track
            ),
        ));
    }
    Toc::new(tracks, leadout_lba).map_err(|error| {
        ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!("标准 TOC 无法构造合法 TOC：{error}"),
        )
    })
}

// ─── R78：TOC 逐级回退 / 介质类型提示（真机双驱 + USB 桥兼容）──────────────
//
// 真机（2026-11-29，ASUS SDRW-08U7M-U USB DVD Writer + 空白 CD-RW）实测：
// `IOCTL_CDROM_READ_TOC_EX(Format 0)` 返回 `ERROR_INVALID_FUNCTION`（USB 桥不实现），
// 但同盘 `scsi_probe_drive`（SPTI INQUIRY）可用 → 必须逐级回退，而不是把「设备不支持
// 该 IOCTL」当成最终结论，更不得把空白 CD-RW 说成「可能是 Audio CD」。
//
// 回退顺序（从免提权、最便宜到需要提权的只读兜底）：
// 1. `IOCTL_CDROM_READ_TOC_EX(Format 0)`（标准 TOC；`Msf=0`，Address = 大端 LBA）；
// 2. 传统 `IOCTL_CDROM_READ_TOC`（同结构；Address = `[0, M, S, F]` 二进制 MSF，
//    部分只实现传统版的桥）；
// 3. `IOCTL_CDROM_READ_TOC_EX(Format 1)`（多 session 信息；可判「无 session」= 空白）；
// 4. `IOCTL_CDROM_READ_TOC_EX(Format 2)`（Full TOC；`Msf=1`，重建标准 TOC 口径）；
// 5. SCSI `READ TOC/PMA/ATIP (0x43)` Format 0（只读；经 SPTI，需提权/或进程已提权）。
//
// 介质类型提示（[`MediaHint`]）供 `disc` 分类层（免提权文件系统回退）区分
// Audio CD / 数据 CD / 空白可写介质 / DVD-蓝光视频盘 / 未知；只读、不读扇区数据。

use crate::disc::classify::{ProfileFamily, family_from_profile, profiles};
use std::sync::Arc;

/// TOC 读取来源（诊断/UI 用：证明走了哪一级回退）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TocReadSource {
    /// `IOCTL_CDROM_READ_TOC_EX(Format 0)`（标准路径）。
    ReadTocEx,
    /// 传统 `IOCTL_CDROM_READ_TOC`（Address = 二进制 MSF）。
    LegacyReadToc,
    /// `READ_TOC_EX(Format 1)` 会话信息（仅用于判定「无 session」= 空白）。
    SessionInfo,
    /// `READ_TOC_EX(Format 2)` Full TOC 重建的标准 TOC。
    FullToc,
    /// SCSI `READ TOC/PMA/ATIP (0x43)` Format 0。
    ScsiReadToc,
}

impl TocReadSource {
    /// 稳定小写标识（诊断/日志）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadTocEx => "readTocEx",
            Self::LegacyReadToc => "legacyReadToc",
            Self::SessionInfo => "sessionInfo",
            Self::FullToc => "fullToc",
            Self::ScsiReadToc => "scsiReadToc",
        }
    }

    /// 中文标签（探测诊断展示）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::ReadTocEx => "READ_TOC_EX(Format 0)",
            Self::LegacyReadToc => "传统 READ_TOC",
            Self::SessionInfo => "READ_TOC_EX(Format 1) 会话信息",
            Self::FullToc => "READ_TOC_EX(Format 2) Full TOC 重建",
            Self::ScsiReadToc => "SCSI READ TOC(0x43) 回退",
        }
    }
}

/// 一次成功读取的标准 TOC（含来源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocReadout {
    /// 首 session 标准 TOC 口径（可能为空 TOC = 空白/无音轨介质）。
    pub data: StandardTocData,
    /// 实际生效的读取路径。
    pub source: TocReadSource,
}

/// 介质类型提示（免提权回退链的结论；不读扇区数据）。
///
/// 供 `disc::fs_backend` 在「有介质但 Windows 未挂载文件系统」时细化分类：
/// 空白 CD-RW 不再被笼统说成「可能是 Audio CD」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaHint {
    /// 有音频轨（Audio CD / Enhanced CD）。
    AudioCd,
    /// 只有数据轨的 CD（数据 CD；不是 Audio CD）。
    DataCd,
    /// 空白/无可读轨道的可写介质（CD-RW 等）。
    BlankWritable {
        /// GET CONFIGURATION 当前 profile（拿不到为 `None`）。
        profile: Option<u16>,
    },
    /// DVD/蓝光/UHD 视频家族（不是 CD）。
    VideoDisc {
        /// GET CONFIGURATION 当前 profile（拿不到为 `None`）。
        profile: Option<u16>,
    },
    /// 无法判定（不猜测）。
    Unknown,
}

impl MediaHint {
    /// 中文标签（诊断/detail 展示）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::AudioCd => "Audio CD",
            Self::DataCd => "数据 CD",
            Self::BlankWritable { .. } => "空白可写介质",
            Self::VideoDisc { .. } => "DVD/蓝光视频盘",
            Self::Unknown => "未知",
        }
    }
}

/// GET CONFIGURATION profile 是否可写介质（空白/可录制盘；纯函数）。
pub fn profile_is_writable(profile: u16) -> bool {
    use profiles::*;
    matches!(
        profile,
        CD_R | CD_RW
            | DVD_R
            | DVD_RAM
            | DVD_RW_RO
            | DVD_RW_SEQ
            | DVD_R_DL_SEQ
            | DVD_R_DL_JUMP
            | DVD_RW_DL
            | DVD_PLUS_RW
            | DVD_PLUS_R
            | DVD_PLUS_RW_DL
            | DVD_PLUS_R_DL
            | BD_R_SRM
            | BD_R_RRM
            | BD_RE
    )
}

/// TOC 读取结果 + profile → 介质类型提示（**纯函数**，单测直接喂数据）。
pub fn media_hint_from_toc_and_profile(
    toc: Option<&StandardTocData>,
    profile: Option<u16>,
) -> MediaHint {
    let family = profile.map(family_from_profile);
    if let Some(data) = toc {
        if data.is_empty() {
            return match family {
                Some(ProfileFamily::Dvd | ProfileFamily::BluRay) => {
                    MediaHint::VideoDisc { profile }
                }
                // 无轨道 + CD 家族（含可写 CD）/未知 profile：空白可写介质。
                _ => MediaHint::BlankWritable { profile },
            };
        }
        if data.audio_track_count() > 0 {
            return MediaHint::AudioCd;
        }
        // 只有数据轨：视频家族 → 视频盘；否则数据 CD。
        return match family {
            Some(ProfileFamily::Dvd | ProfileFamily::BluRay) => MediaHint::VideoDisc { profile },
            _ => MediaHint::DataCd,
        };
    }
    match family {
        Some(ProfileFamily::Dvd | ProfileFamily::BluRay) => MediaHint::VideoDisc { profile },
        Some(ProfileFamily::Cd) if profile.is_some_and(profile_is_writable) => {
            MediaHint::BlankWritable { profile }
        }
        _ => MediaHint::Unknown,
    }
}

/// TOC 回退链中的「终态错误」：无介质/设备未就绪/被占用/非法盘符不重试其它路径
/// （否则会把 `CD_NO_DISC` 之类的明确错误改写成「IOCTL 不支持」）。
fn toc_error_is_fatal(error: &ProbeError) -> bool {
    matches!(
        error.kind,
        ProbeErrorKind::NoMedia
            | ProbeErrorKind::DeviceNotReady
            | ProbeErrorKind::DeviceBusy
            | ProbeErrorKind::InvalidDrive
            | ProbeErrorKind::AccessDenied
    )
}

/// 把已尝试的路径附到终态错误上（只改文案，**不改分类**）。
fn annotate_toc_attempts(mut error: ProbeError, attempts: &[String]) -> ProbeError {
    if !attempts.is_empty() {
        error.message = format!("{}；已尝试：{}", error.message, attempts.join("；"));
    }
    error
}

/// 用**已打开的设备**读取 TOC（免提权 IOCTL 逐级回退；不碰 SCSI）。
///
/// 返回 `Err` 时错误信息包含已尝试的路径（便于 UI 给出可行动作）；
/// 全部路径都不支持时 `kind` 为 [`ProbeErrorKind::IoctlUnsupported`]。
pub fn read_standard_toc_ioctl_with_fallback(
    device: &mut dyn CdromIoctl,
) -> Result<TocReadout, ProbeError> {
    let mut attempts: Vec<String> = Vec::new();
    let mut first_error: Option<ProbeError> = None;

    // 1) READ_TOC_EX Format 0。
    let read_toc_ex = request_standard_toc(device).and_then(|bytes| {
        parse_standard_toc_response(&bytes).map(|data| TocReadout {
            data,
            source: TocReadSource::ReadTocEx,
        })
    });
    match read_toc_ex {
        Ok(readout) => return Ok(readout),
        Err(error) => {
            // 无介质/设备未就绪/被占用等是终态：回退没有意义，直接上抛（保留稳定错误码）。
            if toc_error_is_fatal(&error) {
                return Err(error);
            }
            attempts.push(format!("READ_TOC_EX(Format 0)：{}", error.message));
            first_error.get_or_insert(error);
        }
    }

    // 2) 传统 IOCTL_CDROM_READ_TOC（结构同为 CDROM_TOC，无输入缓冲）。
    //
    // 传统 IOCTL 的 `Address[4]` 恒为二进制 MSF（`[0, M, S, F]`），必须用
    // `parse_standard_toc_response_msf` 解码；按大端 LBA 解码会整体错位。
    let legacy = device
        .ioctl(IOCTL_CDROM_READ_TOC, &[], STANDARD_TOC_OUTPUT_BYTES)
        .map_err(|error| ioctl_error(error, "IOCTL_CDROM_READ_TOC"))
        .and_then(|bytes| {
            parse_standard_toc_response_msf(&bytes).map(|data| TocReadout {
                data,
                source: TocReadSource::LegacyReadToc,
            })
        });
    match legacy {
        Ok(readout) => return Ok(readout),
        Err(error) => {
            // 传统 READ_TOC 也可能直接报「未就绪/无盘/权限/盘符不存在」；
            // 这些是终态，继续走 Format 1/2 只会把真实原因覆盖成「不支持」。
            if toc_error_is_fatal(&error) {
                return Err(annotate_toc_attempts(error, &attempts));
            }
            attempts.push(format!("传统 READ_TOC：{}", error.message));
            first_error.get_or_insert(error);
        }
    }

    // 3) READ_TOC_EX Format 1（会话信息）：可判「没有 session」= 空白介质。
    let session =
        request_session_info(device).and_then(|bytes| parse_session_info_response(&bytes));
    match session {
        Ok(Some((_first, _last))) => {
            // 有 session 不代表有轨道：继续走 Full TOC 重建。
            attempts.push("READ_TOC_EX(Format 1)：有 session，继续尝试 Full TOC".to_string());
        }
        Ok(None) => {
            // 没有任何完整 session：空白/未写入介质。
            return Ok(TocReadout {
                data: StandardTocData {
                    first_track: 1,
                    last_track: 0,
                    entries: Vec::new(),
                    leadout_lba: None,
                },
                source: TocReadSource::SessionInfo,
            });
        }
        Err(error) => {
            if toc_error_is_fatal(&error) {
                return Err(annotate_toc_attempts(error, &attempts));
            }
            attempts.push(format!("READ_TOC_EX(Format 1)：{}", error.message));
            first_error.get_or_insert(error);
        }
    }

    // 4) READ_TOC_EX Format 2（Full TOC）重建首 session 标准 TOC。
    let full = request_full_toc(device)
        .and_then(|bytes| parse_full_toc_response(&bytes))
        .and_then(|data| full_toc_to_standard_toc(&data))
        .map(|data| TocReadout {
            data,
            source: TocReadSource::FullToc,
        });
    match full {
        Ok(readout) => return Ok(readout),
        Err(error) => {
            if toc_error_is_fatal(&error) {
                return Err(annotate_toc_attempts(error, &attempts));
            }
            attempts.push(format!("READ_TOC_EX(Format 2)：{}", error.message));
            first_error.get_or_insert(error);
        }
    }

    let mut error = first_error.unwrap_or_else(|| {
        ProbeError::new(
            ProbeErrorKind::IoctlUnsupported,
            "该光驱不支持任何 READ TOC 路径（USB 桥/虚拟光驱常见）",
        )
    });
    if error.kind == ProbeErrorKind::IoctlUnsupported {
        error.message = format!(
            "无法读取 CD TOC：{}；已依次尝试 READ_TOC_EX(Format 0) / 传统 READ_TOC / \
             READ_TOC_EX(Format 1/2)，该光驱的 USB 桥或过滤驱动未实现这些只读 IOCTL",
            attempts.join("；")
        );
    } else {
        // 非「不支持」的 IO 错误（设备 I/O、结构非法等）不能被回退链末尾
        // 覆盖成 CD_IOCTL_UNSUPPORTED；保留实际分类并附上已尝试路径。
        error.message = format!(
            "无法读取 CD TOC：{}；已依次尝试 {}",
            error.message,
            attempts.join("；")
        );
    }
    Err(error)
}

/// Full TOC 的 LBA 口径是否为**绝对 MSF**（`00:02:00` = LBA 0，需扣 150 帧）。
///
/// 与 [`full_toc_to_standard_toc`] 的判定完全一致：全部轨道（`POINT` = 01h..63h，
/// 忽略无 `Msf` 的描述符）以及 `leadout_session` 的 0xA2 原始帧都 `>= 150` 时才是
/// 绝对 MSF；只要有一帧 < 150（例：Track 1 = 0），说明驱动已返回程序区相对 LBA，
/// 绝不能对后续轨/lead-out 再扣 150。
fn full_toc_uses_absolute_msf(data: &FullTocData, leadout_session: u8) -> bool {
    let mut saw_track = false;
    let tracks_absolute = data
        .descriptors
        .iter()
        .filter(|descriptor| descriptor.session != 0 && (1..=99).contains(&descriptor.point))
        .filter_map(|descriptor| descriptor.msf_frames)
        .all(|frames| {
            saw_track = true;
            frames >= MSF_LBA_ORIGIN_FRAMES
        });
    let leadout_absolute = data
        .leadout_frames_of(leadout_session)
        .is_none_or(|frames| frames >= MSF_LBA_ORIGIN_FRAMES);
    saw_track && tracks_absolute && leadout_absolute
}

/// 轨号、起点及轨道类型必须与标准 TOC 一致，重复描述符必须指向同一个 session。
fn matched_full_toc_track_session(data: &FullTocData, track: &Track, origin: u32) -> Option<u8> {
    let mut positions = data
        .descriptors
        .iter()
        .filter(|descriptor| descriptor.point == track.number);
    let first = positions.next()?;
    let session = first.session;
    if !(data.first_complete_session..=data.last_complete_session).contains(&session)
        || data
            .first_track_of(session)
            .is_some_and(|first| track.number < first)
        || data
            .last_track_of(session)
            .is_some_and(|last| track.number > last)
    {
        return None;
    }
    let raw_start = track.start_lba.checked_add(origin)?;
    std::iter::once(first)
        .chain(positions)
        .all(|position| {
            position.session == session
                && position.is_data() == !track.kind.is_audio()
                && position.msf_frames == Some(raw_start)
        })
        .then_some(session)
}

/// 用已对齐的 Full TOC 确认末音频轨与下一数据轨的 session 边界。
fn full_toc_audio_leadout_override(
    data: &FullTocData,
    toc: &Toc,
    info: &FullTocInfo,
) -> Option<u32> {
    let last_audio = toc.last_audio_index()?;
    let audio = toc.tracks().get(last_audio)?;
    let next = toc.tracks().get(last_audio + 1)?;
    let origin = info.calibration?.msf_origin_frames;
    let audio_session = matched_full_toc_track_session(data, audio, origin)?;
    let audio_session_last = data.last_track_of(audio_session);
    match matched_full_toc_track_session(data, next, origin) {
        Some(session) if session == audio_session => return Some(next.start_lba),
        Some(session) if session > audio_session => {}
        // 有些设备只回首 session 描述符。完整 session 头和 A1 仍可确定下一轨在后续会话。
        None if audio_session < data.last_complete_session
            && audio_session_last == Some(audio.number)
            && !data
                .descriptors
                .iter()
                .any(|descriptor| descriptor.point == next.number) => {}
        _ => return None,
    }
    if data.descriptors.iter().any(|descriptor| {
        descriptor.session == audio_session
            && ((descriptor.point == POINT_LAST_TRACK
                && descriptor.first_or_last_track != Some(audio.number))
                || (next.number..=99).contains(&descriptor.point))
    }) {
        return None;
    }
    let mut leadouts = data
        .descriptors
        .iter()
        .filter(|descriptor| {
            descriptor.session == audio_session && descriptor.point == POINT_LEADOUT
        })
        .map(|descriptor| descriptor.msf_frames);
    let frames = leadouts.next()??;
    let leadout = frames.checked_sub(origin)?;
    (leadout > audio.start_lba
        && leadout < next.start_lba
        && leadouts.all(|value| value == Some(frames)))
    .then_some(leadout)
}

/// Full TOC（Format 2）→ 标准 TOC 口径（纯函数；**LBA 按 MMC 绝对 MSF 口径**）。
///
/// 仅在 Format 0 / 传统 READ_TOC 都不可用时作为回退。MMC 规定 ADR=1 的地址是绝对 MSF
/// （`00:02:00` = LBA 0），因此 `lba = msf_frames - 150`。
///
/// 多 session（CD-Extra：Session 1 音频 + Session 2 数据）：
/// - 轨道点 `01h..63h` 聚合**所有非零 session**（不能只看首 session）；
/// - `first_track` 取首 session（最小 session 号）的 A0h；
/// - `last_track` 取所有 session A1h 的最大值；
/// - `leadout_frames` 取**末 session**（最大 session 号）的 A2h。
///
/// LBA 口径判定：只有**全部轨道**以及 lead-out 的原始帧都 `>= 150` 才按绝对
/// MSF 扣减 150；只要有任何一轨 < 150（例如 Track 1 = 0），说明驱动返回的已经
/// 是程序区相对 LBA，绝不能对 Track 2+ 再扣 150。
pub fn full_toc_to_standard_toc(data: &FullTocData) -> Result<StandardTocData, ProbeError> {
    let min_session = data
        .descriptors
        .iter()
        .map(|descriptor| descriptor.session)
        .filter(|session| *session != 0)
        .min()
        .ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::MalformedResponse,
                "Full TOC 没有任何 session 描述符，无法重建标准 TOC",
            )
        })?;
    let max_session = data
        .descriptors
        .iter()
        .map(|descriptor| descriptor.session)
        .filter(|session| *session != 0)
        .max()
        .unwrap_or(min_session);

    let mut first_track = None;
    let mut last_track: Option<u8> = None;
    let mut tracks: Vec<StandardTocEntry> = Vec::new();
    for descriptor in data
        .descriptors
        .iter()
        .filter(|descriptor| descriptor.session != 0)
    {
        match descriptor.point {
            POINT_FIRST_TRACK => {
                // 首轨号只取首 session 的 A0h。
                if descriptor.session == min_session {
                    first_track = descriptor.first_or_last_track;
                }
            }
            POINT_LAST_TRACK => {
                // 末轨号是全部 session 的最大值（CD-Extra 的轨道跨 session 连续编号）。
                if let Some(track) = descriptor.first_or_last_track {
                    last_track = Some(last_track.map_or(track, |existing| existing.max(track)));
                }
            }
            POINT_LEADOUT => {}
            point if (1..=99).contains(&point) => {
                let Some(frames) = descriptor.msf_frames else {
                    continue;
                };
                tracks.push(StandardTocEntry {
                    track_number: point,
                    adr: descriptor.adr,
                    control: descriptor.control,
                    is_data: descriptor.is_data(),
                    lba: frames,
                });
            }
            _ => {}
        }
    }
    if tracks.is_empty() {
        // 无轨道：空白介质；仍返回空 TOC（调用方据此给「空白」提示）。
        return Ok(StandardTocData {
            first_track: first_track.unwrap_or(1),
            last_track: 0,
            entries: Vec::new(),
            leadout_lba: None,
        });
    }
    // 末 session 的 lead-out（Format 0 的 lead-out 也是末 session 口径）。
    let leadout_frames = data
        .descriptors
        .iter()
        .find(|descriptor| descriptor.session == max_session && descriptor.point == POINT_LEADOUT)
        .and_then(|descriptor| descriptor.msf_frames);
    // 绝对 MSF 口径：全部轨道与 lead-out 都 >= 150；任何一轨 < 150 都说明驱动
    // 已返回程序区相对 LBA（例：Track 1 = 0），不能再对后续轨扣 150。
    let absolute = full_toc_uses_absolute_msf(data, max_session);
    let to_lba = |frames: u32| {
        if absolute {
            frames.saturating_sub(MSF_LBA_ORIGIN_FRAMES)
        } else {
            frames
        }
    };
    for track in &mut tracks {
        track.lba = to_lba(track.lba);
    }
    let first = first_track.unwrap_or(1);
    let last = last_track.unwrap_or_else(|| {
        tracks
            .iter()
            .map(|entry| entry.track_number)
            .max()
            .unwrap_or(0)
    });
    tracks.sort_by_key(|entry| entry.track_number);
    tracks.dedup_by_key(|entry| entry.track_number);
    Ok(StandardTocData {
        first_track: first,
        last_track: last,
        entries: tracks,
        leadout_lba: leadout_frames.map(to_lba),
    })
}

/// `CDROM_TOC_SESSION_DATA` 解析：返回 `Ok(None)` = 没有任何完整 session（空白介质）。
///
/// 结构：`Length[2]`（大端）、`FirstCompleteSession`、`LastCompleteSession`，
/// 之后是 8 字节 session 描述符（本函数不需要描述符内容）。
pub fn parse_session_info_response(bytes: &[u8]) -> Result<Option<(u8, u8)>, ProbeError> {
    if bytes.len() < TOC_HEADER_BYTES {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!("会话信息响应只有 {} 字节（至少 4 字节头）", bytes.len()),
        ));
    }
    let declared = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    let _end = declared
        .checked_add(2)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::MalformedResponse,
                format!(
                    "会话信息声明长度 {declared} 超出实际响应 {} 字节",
                    bytes.len()
                ),
            )
        })?;
    let first = bytes[2];
    let last = bytes[3];
    if first == 0 || last == 0 || first > last {
        return Ok(None);
    }
    Ok(Some((first, last)))
}

/// SCSI `READ TOC/PMA/ATIP (0x43)` Format 0 CDB（10 字节；纯函数）。
pub fn scsi_read_toc_cdb(allocation_length: u16) -> [u8; 10] {
    let [high, low] = allocation_length.to_be_bytes();
    // opcode / flags / format=0 / reserved×3 / starting track=0 / allocation / control。
    [0x43, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, high, low, 0x00]
}

/// SCSI `GET CONFIGURATION (0x46)` RT=0x02（只返回当前 profile）CDB（10 字节；纯函数）。
pub fn scsi_get_configuration_cdb(allocation_length: u16) -> [u8; 10] {
    let [high, low] = allocation_length.to_be_bytes();
    // RT=0b10 = Current Profile；starting feature=0。
    [0x46, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, high, low, 0x00]
}

/// `GET CONFIGURATION` RT=2 响应 → 当前 profile（纯解析；8 字节头）。
pub fn parse_current_profile_response(bytes: &[u8]) -> Result<u16, ProbeError> {
    if bytes.len() < 8 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "GET CONFIGURATION 响应只有 {} 字节（至少 8 字节头）",
                bytes.len()
            ),
        ));
    }
    Ok(u16::from_be_bytes([bytes[6], bytes[7]]))
}

/// SCSI Sense → CD 探测分类（纯函数）。
///
/// - Sense Key 2（NOT READY）且 ASC 3Ah（MEDIUM NOT PRESENT）是明确的「无介质」；
/// - 其它 NOT READY 与 UNIT ATTENTION（6，换盘/复位）是设备未就绪，**不能**判成非法盘符；
/// - ILLEGAL REQUEST / ASC 20h（Invalid Command Operation Code）是命令不受支持，
///   保留回退链的 `CD_IOCTL_UNSUPPORTED`；
/// - 其它介质/硬件错误保持 `CD_IO_ERROR`。
fn scsi_status_kind(sense_key: u8, asc: u8) -> ProbeErrorKind {
    match (sense_key, asc) {
        (0x02, 0x3A) => ProbeErrorKind::NoMedia,
        (0x02 | 0x06, _) => ProbeErrorKind::DeviceNotReady,
        (0x05, 0x20) => ProbeErrorKind::IoctlUnsupported,
        _ => ProbeErrorKind::Io,
    }
}

/// 由 SPTI 错误携带的 Win32 码还原 CD 分类。
///
/// `SptiError::DeviceNotReady` 同时承载 2/3/15（盘符/设备不存在）与
/// 21/1110/1167（真实未就绪/换盘/移除）；必须按原始码拆分，不能全部留在
/// 泛化 `CD_IO_ERROR`，也不能把 21 等瞬态错误报成 `CD_INVALID_DRIVE`。
fn scsi_win32_probe_error(win32: u32, operation: &'static str) -> ProbeError {
    let kind = win32_error_kind(win32);
    let mut probe = ProbeError::from_win32(win32, operation);
    if kind == ProbeErrorKind::DeviceNotReady {
        if win32 == ERROR_DEVICE_NOT_CONNECTED {
            probe
                .message
                .push_str("；设备已移除/暂时未就绪，请重新连接后重试");
        } else {
            probe.message.push_str("；设备存在但暂时未就绪，请稍后重试");
        }
    }
    probe
}

/// SCSI 错误 → CD 探测错误（回退链的通用映射；AccessDenied 单独保留原因）。
fn scsi_probe_error(error: &crate::scsi::SptiError) -> ProbeError {
    use crate::scsi::SptiError;

    match error {
        SptiError::AccessDenied => ProbeError::new(
            ProbeErrorKind::AccessDenied,
            format!("SCSI 只读直通被拒绝（需要管理员权限或进程已提权）：{error}"),
        ),
        SptiError::InvalidFunction { .. } => ProbeError::new(
            ProbeErrorKind::IoctlUnsupported,
            format!("SCSI 只读直通不受支持：{error}"),
        ),
        SptiError::InvalidDriveLetter(_) => ProbeError::new(
            ProbeErrorKind::InvalidDrive,
            format!("SCSI 只读直通使用了非法盘符：{error}"),
        ),
        SptiError::DeviceBusy { .. } => ProbeError::new(
            ProbeErrorKind::DeviceBusy,
            format!("SCSI 只读直通设备被占用：{error}"),
        ),
        SptiError::DeviceNotReady { win32, operation } => {
            scsi_win32_probe_error(*win32, *operation)
        }
        SptiError::BadStatus {
            sense_key, asc, ..
        } => ProbeError::new(
            scsi_status_kind(*sense_key, *asc),
            format!("SCSI 只读命令返回失败状态：{error}"),
        ),
        SptiError::Io { win32, operation } => {
            let kind = win32_error_kind(*win32);
            if kind == ProbeErrorKind::Io {
                ProbeError::new(ProbeErrorKind::Io, format!("SCSI 只读命令失败：{error}"))
            } else {
                scsi_win32_probe_error(*win32, *operation)
            }
        }
        _ => ProbeError::new(ProbeErrorKind::Io, format!("SCSI 只读命令失败：{error}")),
    }
}

/// 用 SCSI READ TOC 读取标准 TOC（只读；Windows `\\.\X:` / Linux `/dev/srN` + SG_IO）。
#[cfg(any(windows, target_os = "linux"))]
pub fn scsi_read_standard_toc(letter: char) -> Result<StandardTocData, ProbeError> {
    use crate::scsi::SptiTransport;

    let path = device_path(letter).ok_or_else(|| {
        ProbeError::new(
            ProbeErrorKind::InvalidDrive,
            invalid_drive_message(letter),
        )
    })?;
    // Linux 上大写字母会被 `device_path` 映射成 `\\.\X:`；这里与
    // `Win32CdromDevice::open` 同口径拒绝，避免 SCSI 回退把 Windows 路径当成
    // Linux 设备（并保留平台语法）。
    #[cfg(target_os = "linux")]
    {
        if !path.starts_with("/dev/") {
            return Err(ProbeError::new(
                ProbeErrorKind::InvalidDrive,
                invalid_drive_message(letter),
            ));
        }
    }
    let mut device =
        crate::scsi::SptiDevice::open_path(&path).map_err(|error| scsi_probe_error(&error))?;
    let cdb = scsi_read_toc_cdb(STANDARD_TOC_OUTPUT_BYTES as u16);
    let (mut bytes, transfer) = device
        .read(&cdb, STANDARD_TOC_OUTPUT_BYTES)
        .map_err(|error| scsi_probe_error(&error))?;
    if transfer.data_transfer_length > 0 {
        let length = (transfer.data_transfer_length as usize).min(bytes.len());
        bytes.truncate(length);
    }
    parse_standard_toc_response(&bytes)
}

/// 无 SCSI 直通平台：明确返回「不支持」（回退链会给出可读错误）。
#[cfg(not(any(windows, target_os = "linux")))]
pub fn scsi_read_standard_toc(letter: char) -> Result<StandardTocData, ProbeError> {
    let _ = letter;
    Err(ProbeError::new(
        ProbeErrorKind::IoctlUnsupported,
        "当前平台没有 SCSI 直通",
    ))
}

/// 用 SCSI GET CONFIGURATION（RT=2）读取当前 profile（只读；失败返回 `None` 由调用方降级）。
pub fn scsi_get_configuration_profile(letter: char) -> Option<u16> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        use crate::scsi::SptiTransport;
        let path = device_path(letter)?;
        let mut device = crate::scsi::SptiDevice::open_path(&path).ok()?;
        let cdb = scsi_get_configuration_cdb(8);
        let (mut bytes, transfer) = device.read(&cdb, 8).ok()?;
        if transfer.data_transfer_length > 0 {
            let length = (transfer.data_transfer_length as usize).min(bytes.len());
            bytes.truncate(length);
        }
        parse_current_profile_response(&bytes).ok()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = letter;
        None
    }
}

/// SCSI READ TOC 回退入口（含来源标注）。
pub fn read_standard_toc_scsi(letter: char) -> Result<TocReadout, ProbeError> {
    scsi_read_standard_toc(letter).map(|data| TocReadout {
        data,
        source: TocReadSource::ScsiReadToc,
    })
}

/// 完整 TOC 回退链：打开 CDROM 句柄 → 免提权 IOCTL 链；失败则关闭句柄 → SCSI 只读回退。
///
/// 句柄顺序很重要：SPTI 打开 `\\.\X:` 需要 `GENERIC_READ|GENERIC_WRITE`，与已打开的
/// CDROM 只读句柄同时存在时部分驱动会返回共享冲突，因此 SCSI 回退前必须 drop 设备句柄。
pub fn read_standard_toc_with_fallback(letter: char) -> Result<TocReadout, ProbeError> {
    let letter = normalize_probe_letter(letter);
    let open_error = match Win32CdromDevice::open(letter) {
        Ok(mut device) => match read_standard_toc_ioctl_with_fallback(&mut device) {
            Ok(readout) => {
                drop(device);
                return Ok(readout);
            }
            Err(error) => {
                drop(device);
                Some(error)
            }
        },
        Err(error) => Some(error),
    };
    match read_standard_toc_scsi(letter) {
        Ok(readout) => Ok(readout),
        Err(scsi_error) => Err(match open_error {
            Some(mut error) => {
                // 不能无条件保留 IOCTL 侧错误：SCSI 回退的终态/具体错误
                // （未就绪、无介质、权限、盘符不存在）比「IOCTL 不支持」更准确。
                if toc_error_is_fatal(&error)
                    || scsi_error.kind == ProbeErrorKind::IoctlUnsupported
                {
                    error.message = format!(
                        "{}；SCSI READ TOC 回退也失败（{}）",
                        error.message, scsi_error.message
                    );
                    error
                } else {
                    let mut scsi_error = scsi_error;
                    scsi_error.message = format!(
                        "{}；SCSI READ TOC 回退也失败（{}）",
                        error.message, scsi_error.message
                    );
                    scsi_error
                }
            }
            None => scsi_error,
        }),
    }
}

/// 免提权/SPTI 回退链判定介质类型（供 `disc` 分类层使用；只读、不读扇区数据）。
pub fn probe_media_hint(letter: char) -> MediaHint {
    let letter = normalize_probe_letter(letter);
    match read_standard_toc_with_fallback(letter) {
        Ok(readout) => {
            // 数据轨 / 空 TOC 需要 profile 才能区分数据 CD、空白与视频盘。
            let profile = if readout.data.audio_track_count() > 0 {
                None
            } else {
                scsi_get_configuration_profile(letter)
            };
            media_hint_from_toc_and_profile(Some(&readout.data), profile)
        }
        Err(_) => {
            // TOC 读不到：只能靠 GET CONFIGURATION 的 profile 推断「空白可写 / 视频盘」。
            let profile = scsi_get_configuration_profile(letter);
            media_hint_from_toc_and_profile(None, profile)
        }
    }
}

// ─── 纯解析：Full TOC（Format 2）────────────────────────────────────────────

/// Full TOC 的单个原始描述符（MMC / `CDROM_TOC_FULL_TOC_DATA_BLOCK`，11 字节）。
///
/// 布局：`SessionNumber`、`ADR/CONTROL`、`TNO`、`POINT`、`MsfExtra[3]`、`Zero`、
/// `Msf[3]`。**所有字段都是二进制整数（不是 BCD）**。
///
/// - `MsfExtra` 是 Lead-in Q 子通道记录的 **ATIME**（该 TOC 条目在 lead-in 内的
///   记录时间，部分驱动填 0），**不是**轨道 INDEX 00；CD Lead-in TOC 里根本不存在
///   Track 02+ 的 INDEX 00。
/// - `Msf` 才是 TOC 内容：`POINT` = 01h..63h 时为轨道 INDEX 01 的绝对 MSF 地址，
///   `POINT` = A2h 时为 lead-out 起点；`POINT` = A0h/A1h 时该字段首字节是首/末轨号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullTocDescriptor {
    /// session 号。
    pub session: u8,
    /// ADR（高 4 位；1 = CD-DA 位置信息）。
    pub adr: u8,
    /// CONTROL（低 4 位；bit2 = 数据轨）。
    pub control: u8,
    /// TNO 字段（保留，通常为 0）。
    pub tno: u8,
    /// POINT 字段（A0h/A1h/A2h 或轨道号 01h..63h）。
    pub point: u8,
    /// `POINT` = A0h/A1h 时的首/末轨号（取自 `Msf` 首字节，二进制）。
    pub first_or_last_track: Option<u8>,
    /// `Msf` 解码出的绝对帧数（`POINT` = 01h..63h/A2h 且 ADR=1 时；二进制 MSF）。
    pub msf_frames: Option<u32>,
}

impl FullTocDescriptor {
    /// 是否数据轨（只看 control 位；A0/A1/A2 伪轨无意义）。
    pub fn is_data(&self) -> bool {
        self.control & CONTROL_DATA_TRACK != 0
    }
}

/// Format 2 Full TOC 的原始解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullTocData {
    /// 头：首个完整 session 号。
    pub first_complete_session: u8,
    /// 头：末个完整 session 号。
    pub last_complete_session: u8,
    /// 时间相关描述符（已跳过 ADR != 1 与 `POINT >= 0xB0h` 的非时间项）。
    pub descriptors: Vec<FullTocDescriptor>,
}

impl FullTocData {
    /// 某 session 的首轨号（`POINT` = A0h 的 `Msf` 首字节，二进制）。
    fn first_track_of(&self, session: u8) -> Option<u8> {
        self.descriptors
            .iter()
            .find(|descriptor| {
                descriptor.session == session && descriptor.point == POINT_FIRST_TRACK
            })
            .and_then(|descriptor| descriptor.first_or_last_track)
            .filter(|track| *track != 0)
    }

    /// 某 session 的末轨号（`POINT` = A1h 的 `Msf` 首字节，二进制）。
    fn last_track_of(&self, session: u8) -> Option<u8> {
        self.descriptors
            .iter()
            .find(|descriptor| {
                descriptor.session == session && descriptor.point == POINT_LAST_TRACK
            })
            .and_then(|descriptor| descriptor.first_or_last_track)
            .filter(|track| *track != 0)
    }

    /// 某 session 的 lead-out 原始绝对帧数（`POINT` = A2h 的 `Msf`）。
    fn leadout_frames_of(&self, session: u8) -> Option<u32> {
        self.descriptors
            .iter()
            .find(|descriptor| descriptor.session == session && descriptor.point == POINT_LEADOUT)
            .and_then(|descriptor| descriptor.msf_frames)
    }
}

/// 解析 `IOCTL_CDROM_READ_TOC_EX(Format 2)` 的响应字节（纯函数）。
///
/// 结构（`ntddcdrm.h` 的 `CDROM_TOC_FULL_TOC_DATA`）：`Length[2]`、
/// `FirstCompleteSession`、`LastCompleteSession`，之后是 11 字节描述符
/// `CDROM_TOC_FULL_TOC_DATA_BLOCK`。MSF 字段是**二进制整数**（不是 BCD）。
///
/// `ADR != 1`（非 CD-DA 位置信息）与 `POINT >= 0xB0h`（非时间描述符）的条目
/// 一律跳过，不按时间/BCD 解释。
pub fn parse_full_toc_response(bytes: &[u8]) -> Result<FullTocData, ProbeError> {
    if bytes.len() < TOC_HEADER_BYTES {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "Full TOC 响应只有 {} 字节（至少需要 {TOC_HEADER_BYTES} 字节头）",
                bytes.len()
            ),
        ));
    }
    let declared = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    let end = declared
        .checked_add(2)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::MalformedResponse,
                format!(
                    "Full TOC 声明长度 {} 超出实际响应 {} 字节",
                    declared,
                    bytes.len()
                ),
            )
        })?;
    if declared < 2 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!("Full TOC 声明长度 {declared} 小于头部字段长度 2"),
        ));
    }
    let first_complete_session = bytes[2];
    let last_complete_session = bytes[3];
    if first_complete_session == 0
        || last_complete_session == 0
        || first_complete_session > last_complete_session
    {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "Full TOC 头非法：FirstCompleteSession={first_complete_session} \
                 LastCompleteSession={last_complete_session}"
            ),
        ));
    }

    let body = &bytes[TOC_HEADER_BYTES..end];
    let mut descriptors = Vec::with_capacity(body.len() / FULL_TOC_DESCRIPTOR_BYTES);
    for raw in body.chunks_exact(FULL_TOC_DESCRIPTOR_BYTES) {
        let adr_control = raw[1];
        let adr = adr_control >> 4;
        // ADR != 1 的条目不是 CD-DA 位置信息（UPC/ISRC、CD-TEXT 定位等），没有
        // MSF/轨号语义：跳过，绝不当 BCD 或时间解释。
        if adr != 1 {
            continue;
        }
        let session = raw[0];
        let point = raw[3];
        let base = FullTocDescriptor {
            session,
            adr,
            control: adr_control & 0x0F,
            tno: raw[2],
            point,
            first_or_last_track: None,
            msf_frames: None,
        };
        if point == POINT_FIRST_TRACK || point == POINT_LAST_TRACK {
            // A0h/A1h：首/末轨号在 `Msf` 首字节（二进制），其余字节无时间语义。
            descriptors.push(FullTocDescriptor {
                first_or_last_track: Some(raw[8]),
                ..base
            });
            continue;
        }
        if point != POINT_LEADOUT && !(1..=99).contains(&point) {
            // POINT >= 0xB0h 等非时间描述符：不承载 MSF/轨道信息。
            continue;
        }
        let msf_frames = decode_binary_msf([raw[8], raw[9], raw[10]])?;
        descriptors.push(FullTocDescriptor {
            msf_frames: Some(msf_frames),
            ..base
        });
    }
    if descriptors.is_empty() {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            "Full TOC 没有任何时间描述符（ADR=1 的轨/lead-out/A0/A1 项）",
        ));
    }
    Ok(FullTocData {
        first_complete_session,
        last_complete_session,
        descriptors,
    })
}

/// Full TOC MSF ↔ LBA 自校准结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullTocCalibration {
    /// 从绝对 MSF 帧数减去该值得到 LBA（150 = 绝对 MSF 口径；0 = 程序区相对）。
    pub msf_origin_frames: u32,
    /// 命中的 session 1 轨道数（不含 lead-out）。
    pub matched_tracks: usize,
}

/// Full TOC 单 session 信息（多 session 诊断用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullTocSession {
    /// session 号。
    pub number: u8,
    /// 首轨号（POINT=A0h；缺失时取描述符最小轨号）。
    pub first_track: u8,
    /// 末轨号（POINT=A1h；缺失时取描述符最大轨号）。
    pub last_track: u8,
    /// session lead-out LBA（POINT=A2h；未校准/缺失为 `None`）。
    pub leadout_lba: Option<u32>,
    /// 本 session 的轨道（index01 仅在自校准成功时有值）。
    pub tracks: Vec<FullTocTrack>,
    /// 是否数据 session（任一道为数据轨）。
    pub is_data_session: bool,
}

/// Full TOC 中的一轨。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullTocTrack {
    /// 轨道号。
    pub number: u8,
    /// INDEX 01 LBA（未校准为 `None`）。
    pub index01_lba: Option<u32>,
    /// 原始 control 字节。
    pub control: u8,
    /// 是否数据轨。
    pub is_data: bool,
}

/// Full TOC 的聚合信息（供 `CdProbeReport` 多 session 诊断）。
///
/// Full TOC **不提供** Track 02+ 的 INDEX 00（Lead-in TOC 无此信息），因此本结构
/// 用于诊断和交叉校验，也可为 [`Toc`] 提供音频区边界证据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FullTocInfo {
    /// 头：首个完整 session。
    pub first_complete_session: u8,
    /// 头：末个完整 session。
    pub last_complete_session: u8,
    /// 各 session（按 session 号升序）。
    pub sessions: Vec<FullTocSession>,
    /// 自校准结果（`None` = 口径无法与标准 TOC 对齐，session 轨 LBA 不会给出）。
    pub calibration: Option<FullTocCalibration>,
    /// 解析/校准告警（不致命；供 UI/日志展示）。
    pub warnings: Vec<String>,
}

impl FullTocInfo {
    /// 是否多 session 盘（Enhanced CD / CD-Extra）。
    pub fn is_multi_session(&self) -> bool {
        self.sessions.len() > 1
    }

    /// session 数量。
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }
}

/// 由 Full TOC 原始数据 + 标准 TOC 构造 [`FullTocInfo`]（纯函数，自校准见模块文档）。
///
/// 校准口径：
/// - 枚举「绝对 MSF（偏移 150）/ 程序区相对（偏移 0）」两种基准；
/// - session 1 的**每一个**轨道起点都必须与 Format 0 同名轨精确相等；
/// - lead-out 交叉校验：多 session 盘 Format 0 的 lead-out 是**末 session** 的
///   lead-out，故优先核对末 session 的 0xA2；若 Format 0 实际只含首 session，
///   回退核对首 session 的 0xA2；
/// - 打分按「零失配优先，其次命中数多者优先」，只有零失配且全部命中才接受。
pub fn build_full_toc_info(data: &FullTocData, standard: &StandardTocData) -> FullTocInfo {
    let mut info = FullTocInfo {
        first_complete_session: data.first_complete_session,
        last_complete_session: data.last_complete_session,
        ..FullTocInfo::default()
    };

    // 收集 session 号（跳过 0：0 只用于 CD-TEXT/当前 session 的请求参数）。
    let mut session_numbers: Vec<u8> = data
        .descriptors
        .iter()
        .map(|descriptor| descriptor.session)
        .filter(|session| *session != 0)
        .collect();
    session_numbers.sort_unstable();
    session_numbers.dedup();
    if session_numbers.is_empty() {
        session_numbers.push(data.first_complete_session);
    }

    // ── 自校准：用 Format 0 的精确轨起点/lead-out 反推 MSF 基准 ──
    let standard_starts: BTreeMap<u8, u32> = standard
        .tracks()
        .map(|entry| (entry.track_number, entry.lba))
        .collect();
    let session1_tracks: Vec<&FullTocDescriptor> = data
        .descriptors
        .iter()
        .filter(|descriptor| {
            descriptor.session == data.first_complete_session
                && (1..=99).contains(&descriptor.point)
        })
        .collect();

    if session1_tracks.is_empty() || standard_starts.is_empty() {
        info.warnings
            .push("Full TOC 或标准 TOC 缺少可用轨道，跳过 Full TOC 校准".to_string());
    } else {
        // Format 0 的 lead-out 口径：多 session 盘 = 末 session 的 lead-out；
        // 部分驱动/协议栈只返回首 session 时 = 首 session 的 lead-out。
        let standard_ends_in_first_session = data
            .last_track_of(data.first_complete_session)
            .is_some_and(|last| standard.last_track <= last);
        let leadout_sessions: &[u8] = if data.first_complete_session != data.last_complete_session
            && standard_ends_in_first_session
        {
            &[data.last_complete_session, data.first_complete_session]
        } else {
            std::slice::from_ref(&data.last_complete_session)
        };
        let mut best: Option<(FullTocCalibration, usize, usize)> = None; // (cal, hits, misses)
        for origin in [MSF_LBA_ORIGIN_FRAMES, 0] {
            let candidate = FullTocCalibration {
                msf_origin_frames: origin,
                matched_tracks: 0,
            };
            let mut track_hits = 0usize;
            let mut misses = 0usize;
            for descriptor in &session1_tracks {
                // session 1 的每一轨都必须在 Format 0 里（Format 0 可能追加后续
                // session 轨道，但绝不能缺 session 1 的轨）。
                let expected = standard_starts.get(&descriptor.point);
                let actual = descriptor
                    .msf_frames
                    .map(|frames| frames as i64 - origin as i64);
                match (expected, actual) {
                    (Some(expected), Some(actual)) if actual == *expected as i64 => track_hits += 1,
                    _ => misses += 1,
                }
            }
            // lead-out 交叉校验（存在标准 lead-out 且 Full TOC 给出 A2 时才计分）。
            let mut leadout_checked = false;
            let mut leadout_hit = false;
            if let Some(expected_leadout) = standard.leadout_lba {
                for session in leadout_sessions {
                    let Some(frames) = data.leadout_frames_of(*session) else {
                        continue;
                    };
                    leadout_checked = true;
                    if frames as i64 - origin as i64 == expected_leadout as i64 {
                        leadout_hit = true;
                        break;
                    }
                }
            }
            if leadout_checked && !leadout_hit {
                // lead-out 是判别「绝对 MSF / 程序区相对」的强信号：不匹配即失配。
                misses += 1;
            }
            let matches = track_hits + usize::from(leadout_hit);
            let better = match &best {
                None => true,
                // 零失配优先；同为「有失配」时按命中数多者优先。
                Some((_, best_matches, best_misses)) => {
                    let new_key = (misses == 0, matches, usize::MAX - misses);
                    let best_key = (*best_misses == 0, *best_matches, usize::MAX - *best_misses);
                    new_key > best_key
                }
            };
            if better {
                best = Some((candidate, matches, misses));
            }
        }
        if let Some((candidate, matches, misses)) = best {
            let leadout_checked = standard.leadout_lba.is_some()
                && leadout_sessions
                    .iter()
                    .any(|session| data.leadout_frames_of(*session).is_some());
            let expected_matches = session1_tracks.len() + usize::from(leadout_checked);
            if misses == 0 && matches == expected_matches {
                info.calibration = Some(FullTocCalibration {
                    msf_origin_frames: candidate.msf_origin_frames,
                    matched_tracks: session1_tracks.len(),
                });
                if !leadout_checked {
                    info.warnings.push(
                        "Full TOC 缺少 session lead-out（0xA2），calibration 未经 lead-out 交叉校验"
                            .to_string(),
                    );
                }
            } else {
                info.warnings.push(format!(
                    "Full TOC 的 MSF 基准无法与标准 TOC 对齐（命中 {matches}、\
                     失配 {misses}、期望 {expected_matches}），仅保留 session 诊断信息"
                ));
            }
        }
    }

    // ── 各 session 的轨列表（诊断用；校准失败时 index 字段为 None）──
    for number in &session_numbers {
        let descriptors: Vec<&FullTocDescriptor> = data
            .descriptors
            .iter()
            .filter(|descriptor| {
                descriptor.session == *number && (1..=99).contains(&descriptor.point)
            })
            .collect();
        let mut tracks = Vec::new();
        for descriptor in &descriptors {
            let index01_lba = match (info.calibration, descriptor.msf_frames) {
                (Some(calibration), Some(frames)) => {
                    Some(frames as i64 - calibration.msf_origin_frames as i64)
                        .filter(|value| *value >= 0)
                        .map(|value| value as u32)
                }
                _ => None,
            };
            tracks.push(FullTocTrack {
                number: descriptor.point,
                index01_lba,
                control: descriptor.control,
                is_data: descriptor.is_data(),
            });
        }
        // 驱动偶发重复描述符（与 `standard_toc_to_toc` 同口径）：按轨号稳定排序、
        // 同号只保留第一个，避免 session 轨列表出现重复轨。
        tracks.sort_by_key(|track| track.number);
        tracks.dedup_by_key(|track| track.number);
        let first_track = data
            .first_track_of(*number)
            .or_else(|| tracks.first().map(|track| track.number))
            .unwrap_or(0);
        let last_track = data
            .last_track_of(*number)
            .or_else(|| tracks.last().map(|track| track.number))
            .unwrap_or(0);
        let leadout_lba = info
            .calibration
            .zip(data.leadout_frames_of(*number))
            .map(|(calibration, frames)| frames as i64 - calibration.msf_origin_frames as i64)
            .filter(|value| *value >= 0)
            .map(|value| value as u32);
        let is_data_session = !tracks.is_empty() && tracks.iter().any(|track| track.is_data);
        info.sessions.push(FullTocSession {
            number: *number,
            first_track,
            last_track,
            leadout_lba,
            tracks,
            is_data_session,
        });
    }
    info.sessions.sort_by_key(|session| session.number);
    info
}

// ─── 纯解析：CD-TEXT（Format 5）─────────────────────────────────────────────

/// CD-TEXT 中的一轨元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CdTextTrack {
    /// 轨道号。
    pub number: u8,
    /// `TITLE`（pack 0x80）。
    pub title: Option<String>,
    /// `PERFORMER`（pack 0x81）。
    pub performer: Option<String>,
    /// `ISRC`（pack 0x8E，逐轨 ASCII 12 字符）。
    pub isrc: Option<String>,
}

/// CD-TEXT 解析结果（离线元数据兜底）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CdTextInfo {
    /// 采用的 block 号（本模块只请求 block 0）。
    pub block_number: u8,
    /// 文本是否 Unicode（UTF-16BE）；false = ISO-8859-1。
    pub is_unicode: bool,
    /// 专辑 `TITLE`。
    pub title: Option<String>,
    /// 专辑 `PERFORMER`。
    pub performer: Option<String>,
    /// `UPC/EAN`（pack 0x8E 的 track 0，NUL 终止的单字节 ASCII 流）。
    pub upc_ean: Option<String>,
    /// 逐轨元数据（按轨道号升序，仅含有内容的轨）。
    pub tracks: Vec<CdTextTrack>,
    /// 解析到的 pack 数（仅统计采用的 block）。
    pub pack_count: usize,
    /// 响应尾部是否存在不完整的 18 字节 pack（截断；已解析部分仍可用）。
    pub truncated: bool,
}

impl CdTextInfo {
    /// 是否没有任何可用文本。
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.performer.is_none()
            && self.upc_ean.is_none()
            && self.tracks.is_empty()
    }
}

/// 解析 `IOCTL_CDROM_READ_TOC_EX(Format 5)` 的响应字节（纯函数；宽容，坏 pack 跳过）。
///
/// 结构：`Length[2]`、`Reserved[2]`，之后是 18 字节 CD-TEXT pack：
/// `PackType`、`TrackNumber:7 | ExtensionFlag:1`、`SequenceNumber`、
/// `CharacterPosition:4 | BlockNumber:3 | Unicode:1`、`Text[12]`、`CRC[2]`。
///
/// `TrackNumber`/`SequenceNumber` 是**二进制整数**（不是 BCD）。文本按
/// `(pack_type, block)` 以 `SequenceNumber` 升序拼接成完整字节流，再按 NUL
/// 终止符切分：TITLE/PERFORMER 首串是专辑（track 0），之后依次是 track 1、2、…
/// （商业盘常把两轨文本紧凑打进同一个 12 字节 pack，因此**不能**按
/// `(pack_type, track)` 分组截断）。
///
/// `is_unicode`（DBCC）是 **pack 级**标志：多字节盘只有 0x80/0x81 文本 pack 置位，
/// `0x8E`（MCN/ISRC）恒为单字节 ASCII，因此按 pack_type 分别解码。`0x86` 是
/// `DISC_ID`（厂牌目录号等自由文本），**不是** UPC/EAN。
pub fn parse_cd_text_response(bytes: &[u8]) -> Result<CdTextInfo, ProbeError> {
    if bytes.len() < TOC_HEADER_BYTES {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!("CD-TEXT 响应只有 {} 字节（缺少头部）", bytes.len()),
        ));
    }
    let declared = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    let end = declared
        .checked_add(2)
        .filter(|end| *end <= bytes.len())
        .unwrap_or(bytes.len());
    if end <= TOC_HEADER_BYTES {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            "CD-TEXT 响应没有 pack 数据",
        ));
    }

    /// 一个已解码的 CD-TEXT pack。
    #[derive(Debug, Clone)]
    struct Pack {
        pack_type: u8,
        track: u8,
        sequence: u8,
        block: u8,
        unicode: bool,
        payload: [u8; 12],
    }

    let body = &bytes[TOC_HEADER_BYTES..end];
    let truncated = body.len() % CD_TEXT_PACK_BYTES != 0;
    let mut packs: Vec<Pack> = Vec::new();
    for raw in body.chunks_exact(CD_TEXT_PACK_BYTES) {
        // TrackNumber 是二进制；bit7 = ExtensionFlag（扩展 pack 不是独立文本，跳过）。
        if raw[1] & 0x80 != 0 {
            continue;
        }
        let flags = raw[3];
        let mut payload = [0u8; 12];
        payload.copy_from_slice(&raw[4..16]);
        packs.push(Pack {
            pack_type: raw[0],
            track: raw[1] & 0x7F,
            sequence: raw[2],
            block: (flags >> 4) & 0x07,
            unicode: flags & 0x80 != 0,
            payload,
        });
    }
    if packs.is_empty() {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            "CD-TEXT 没有可解析的 pack（响应被截断或无 pack 数据）",
        ));
    }

    // 只取一个 block：优先 block 0（本模块请求的 block），否则取最小 block 号。
    // `is_unicode` 必须只按采用的 block 判定，不能被其它语言 block 污染。
    let block_number = if packs.iter().any(|pack| pack.block == 0) {
        0
    } else {
        packs
            .iter()
            .map(|pack| pack.block)
            .min()
            .unwrap_or_default()
    };
    let selected: Vec<&Pack> = packs
        .iter()
        .filter(|pack| pack.block == block_number)
        .collect();
    // `is_unicode`（DBCC）是 pack 级标志：多字节盘只有 0x80/0x81 标题/艺术家 pack
    // 置位，不能拿整个 block 的「任一 pack 是 Unicode」去解码 0x8E（ISRC/MCN 恒为
    // 单字节 ASCII，否则会按 UTF-16BE 解成乱码）。没有标题类 pack 时退回旧口径，
    // 仅用于诊断。
    let has_title_pack = selected
        .iter()
        .any(|pack| matches!(pack.pack_type, 0x80 | 0x81));
    let is_unicode = if has_title_pack {
        selected
            .iter()
            .filter(|pack| matches!(pack.pack_type, 0x80 | 0x81))
            .any(|pack| pack.unicode)
    } else {
        selected.iter().any(|pack| pack.unicode)
    };
    let pack_count = selected.len();

    // 某 pack_type 的完整字节流（按 sequence 升序拼接 12 字节负载）与首串起始轨号：
    // 文本 pack 的 TrackNumber 是「该 pack 第一段文本所属轨」。正常盘首个 0x80/0x81
    // pack 是 track 0（专辑），但极端盘可能没有专辑文本、首个 pack 就是 track 1，
    // 首串不能假设恒为 track 0。
    let stream = |pack_type: u8| -> (Vec<u8>, u8) {
        let mut fragments: Vec<&Pack> = selected
            .iter()
            .copied()
            .filter(|pack| pack.pack_type == pack_type)
            .collect();
        fragments.sort_by_key(|pack| pack.sequence);
        let base_track = fragments.first().map(|pack| pack.track).unwrap_or(0);
        let mut payload = Vec::with_capacity(fragments.len() * 12);
        for fragment in fragments {
            payload.extend_from_slice(&fragment.payload);
        }
        (payload, base_track)
    };

    // TITLE/PERFORMER：整条字节流按 NUL 切分，第 i 个串属于 `base_track + i`
    // （正常 base=0：第 0 个串 = 专辑，之后 = track 1..N）。
    let (title_stream, title_base) = stream(0x80);
    let (performer_stream, performer_base) = stream(0x81);
    let titles = cd_text_stream_by_track(&title_stream, is_unicode, title_base);
    let performers = cd_text_stream_by_track(&performer_stream, is_unicode, performer_base);

    // UPC/EAN（track 0）与逐轨 ISRC（track 1..=99）同在 pack 0x8E（MMC-3 Table 493
    // "UPC/EAN & ISRC"）：它是**单字节 ASCII + NUL 流**（13 位 UPC/EAN + NUL = 14B、
    // 12 位 ISRC + NUL = 13B，必然跨 12 字节 pack 边界），必须按 sequence 拼流后按
    // NUL 切分；不能按 pack.track 分组，也不能套用标题流的 Unicode 判断。
    // `0x86` 是 DISC_ID 自由文本（厂牌目录号等），不是 UPC/EAN，不参与解析。
    let (disc_id_stream, disc_id_base) = stream(0x8E);
    let disc_id_text = cd_text_stream_by_track(&disc_id_stream, false, disc_id_base);
    let mut upc_ean: Option<String> = None;
    let mut isrcs: BTreeMap<u8, String> = BTreeMap::new();
    for (number, text) in &disc_id_text {
        let value = ascii_prefix(text.as_bytes());
        if value.is_empty() {
            continue;
        }
        if *number == 0 {
            upc_ean = Some(value);
        } else {
            isrcs.insert(*number, value);
        }
    }

    let mut numbers: BTreeMap<u8, ()> = BTreeMap::new();
    for (number, text) in &titles {
        if *number != 0 && !text.is_empty() {
            numbers.insert(*number, ());
        }
    }
    for (number, text) in &performers {
        if *number != 0 && !text.is_empty() {
            numbers.insert(*number, ());
        }
    }
    for number in isrcs.keys() {
        numbers.insert(*number, ());
    }
    let tracks = numbers
        .keys()
        .map(|number| CdTextTrack {
            number: *number,
            title: titles.get(number).filter(|text| !text.is_empty()).cloned(),
            performer: performers
                .get(number)
                .filter(|text| !text.is_empty())
                .cloned(),
            isrc: isrcs.get(number).cloned(),
        })
        .collect();
    let info = CdTextInfo {
        block_number,
        is_unicode,
        title: titles.get(&0).filter(|text| !text.is_empty()).cloned(),
        performer: performers.get(&0).filter(|text| !text.is_empty()).cloned(),
        upc_ean,
        tracks,
        pack_count,
        truncated,
    };
    if info.is_empty() {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            "CD-TEXT pack 中没有标题/艺术家/ISRC 文本",
        ));
    }
    Ok(info)
}

/// 把「NUL 分隔的文本流」解码成「轨道号 → 文本」映射（0 = 专辑）。
///
/// 按顺序切分：第 i 个串属于 `base_track + i`（正常 base=0：0 = 专辑、1..=99 =
/// 轨道）。空串保留为占位（表示该轨文本为空），但不会写入映射。
fn cd_text_stream_by_track(payload: &[u8], unicode: bool, base_track: u8) -> BTreeMap<u8, String> {
    let mut result = BTreeMap::new();
    for (offset, text) in decode_cd_text_stream(payload, unicode)
        .into_iter()
        .enumerate()
    {
        let number = u64::from(base_track) + offset as u64;
        if number > 99 {
            break;
        }
        if !text.is_empty() {
            result.insert(number as u8, text);
        }
    }
    result
}

/// NUL 分隔文本流 → 字符串序列（Latin-1 单字节 NUL / UTF-16BE 双字节 NUL）。
fn decode_cd_text_stream(payload: &[u8], unicode: bool) -> Vec<String> {
    if unicode {
        let mut segments = Vec::new();
        let mut current: Vec<u8> = Vec::new();
        for pair in payload.chunks_exact(2) {
            if pair == [0, 0] {
                segments.push(decode_utf16be(&current));
                current.clear();
            } else {
                current.extend_from_slice(pair);
            }
        }
        if !current.is_empty() {
            segments.push(decode_utf16be(&current));
        }
        segments
    } else {
        let mut segments: Vec<String> = payload
            .split(|byte| *byte == 0)
            .map(decode_latin1)
            .collect();
        // `split` 对以 NUL 结尾的流会给出一个尾部空串（流结束标记），丢弃它；
        // 中间的连续 NUL 则是有意义的空标题占位，必须保留。
        if payload.last() == Some(&0) {
            segments.pop();
        }
        segments
    }
}

/// UTF-16BE 字节 → String（截断在首个 NUL）。
fn decode_utf16be(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
        .trim_end_matches(['\0', ' '])
        .to_string()
}

/// ISO-8859-1 字节 → String（截断在首个 NUL）。
fn decode_latin1(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    bytes[..end]
        .iter()
        .map(|byte| char::from(*byte))
        .collect::<String>()
        .trim_end_matches(['\0', ' '])
        .to_string()
}

/// 取 NUL 终止的 ASCII 前缀（ISRC 用；非 ASCII 字符丢弃）。
fn ascii_prefix(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    bytes[..end]
        .iter()
        .filter(|byte| byte.is_ascii_graphic() || **byte == b' ')
        .map(|byte| char::from(*byte))
        .collect::<String>()
        .trim()
        .to_string()
}

// ─── 纯解析：STORAGE_DEVICE_DESCRIPTOR ─────────────────────────────────────

/// 光驱身份（来自 `IOCTL_STORAGE_QUERY_PROPERTY(StorageDeviceProperty)`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriveIdentity {
    /// INQUIRY vendor（如 `PIONEER `，右侧补空格，已 trim）。
    pub vendor: String,
    /// INQUIRY product（如 `BD-RW   BDR-UD04`，已 trim）。
    pub product: String,
    /// 固件版本（如 `1.00`）。
    pub revision: String,
    /// 序列号（部分光驱/USB 桥不提供）。
    pub serial_number: Option<String>,
    /// 总线类型文本（如 `SATA`/`USB`；来自 `STORAGE_BUS_TYPE`）。
    pub bus_type: Option<String>,
    /// SCSI 外围设备类型（0x05 = CD-ROM）。
    pub device_type: Option<u8>,
    /// 是否 CD-ROM 设备（`device_type == 0x05`）。
    pub is_optical: bool,
}

impl DriveIdentity {
    /// 规范化后的型号文本（vendor + product，供日志/UI 展示）。
    pub fn model(&self) -> String {
        format!("{} {}", self.vendor, self.product)
            .trim()
            .to_string()
    }
}

/// 解析 `STORAGE_DEVICE_DESCRIPTOR` 输出缓冲（纯函数；结构非法返回 `None`）。
///
/// 布局（`ntddstor.h`，全部小端）：
/// `Version@0`、`Size@4`、`DeviceType@8`、`DeviceTypeModifier@9`、`RemovableMedia@10`、
/// `CommandQueueing@11`、`VendorIdOffset@12`、`ProductIdOffset@16`、
/// `ProductRevisionOffset@20`、`SerialNumberOffset@24`、`BusType@28`、
/// `RawPropertiesLength@32`；字符串区紧随其后，offset 相对结构起点、0 = 不可用。
pub fn parse_device_descriptor(bytes: &[u8]) -> Option<DriveIdentity> {
    if bytes.len() < STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES {
        return None;
    }
    let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if size < STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES || size > bytes.len() {
        // Size 大于缓冲长度时无法完整解析；调用方（`read_device_identity`）会用
        // `storage_device_descriptor_size` 读到声明大小后重试。
        return None;
    }
    // 以 Size 截界：字符串区绝不能越界读到结构之外的多余字节。
    let effective = &bytes[..size.min(bytes.len())];
    let read_offset = |index: usize| -> u32 {
        u32::from_le_bytes([
            effective[index],
            effective[index + 1],
            effective[index + 2],
            effective[index + 3],
        ])
    };
    let read_string = |offset: u32| -> Option<String> {
        let offset = offset as usize;
        // offset 必须指向字符串区（>= 结构头）且在 Size 声明的范围内。
        if offset < STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES || offset >= effective.len() {
            return None;
        }
        let end = effective[offset..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|position| offset + position)
            .unwrap_or(effective.len());
        let text = String::from_utf8_lossy(&effective[offset..end])
            .trim()
            .to_string();
        (!text.is_empty()).then_some(text)
    };
    let device_type = effective[8];
    Some(DriveIdentity {
        vendor: read_string(read_offset(12)).unwrap_or_default(),
        product: read_string(read_offset(16)).unwrap_or_default(),
        revision: read_string(read_offset(20)).unwrap_or_default(),
        serial_number: read_string(read_offset(24)),
        bus_type: storage_bus_type_label(read_offset(28)),
        device_type: Some(device_type),
        is_optical: device_type == SCSI_PERIPHERAL_CDROM,
    })
}

/// `STORAGE_DEVICE_DESCRIPTOR.Size` 声明的结构总长（含字符串区）。
///
/// 供 [`read_device_identity`] 在首次缓冲不足时按声明大小二次 IOCTL 使用；
/// 上限 [`STORAGE_DESCRIPTOR_MAX_BYTES`]（64 KiB，防御恶意/异常驱动）。
fn storage_device_descriptor_size(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES {
        return None;
    }
    let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    (STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES..=STORAGE_DESCRIPTOR_MAX_BYTES)
        .contains(&size)
        .then_some(size)
}

/// `STORAGE_BUS_TYPE` → 文本（未知值返回 `None`）。
pub fn storage_bus_type_label(bus_type: u32) -> Option<String> {
    let label = match bus_type {
        1 => "SCSI",
        2 => "ATAPI",
        3 => "ATA",
        4 => "IEEE1394",
        5 => "SSA",
        6 => "Fibre",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 => "Virtual",
        15 => "FileBackedVirtual",
        16 => "Spaces",
        17 => "NVMe",
        18 => "SCM",
        19 => "UFS",
        _ => return None,
    };
    Some(label.to_string())
}

/// 用光驱身份匹配官方读偏移表（`cd::offsets`；如 BDR-UD04 → +667）。
///
/// 未收录返回 `None`（调用方应回退到手动 offset 并明确标注「不精确」）；
/// 本函数**不猜测**偏移。
pub fn match_drive_offset(
    table: &DriveOffsetTable,
    identity: &DriveIdentity,
) -> Option<MatchedOffset> {
    table.match_drive(&identity.vendor, &identity.product)
}

// ─── 报告 / 选项 / 后端 trait ──────────────────────────────────────────────

/// 探测选项（CD-TEXT 可选、失败不致命）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOptions {
    /// 读取 `StorageDeviceProperty`（vendor/product/revision；失败非致命）。
    pub read_drive_identity: bool,
    /// 读取 Full TOC（多 session 诊断 / 轨与 lead-out 交叉校验；失败非致命）。
    pub read_full_toc: bool,
    /// 读取 CD-TEXT（离线元数据兜底；失败非致命）。
    pub read_cd_text: bool,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            read_drive_identity: true,
            read_full_toc: true,
            read_cd_text: true,
        }
    }
}

/// 探测阶段诊断（非致命问题的原因记录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeDiagnostic {
    /// 阶段（`identity` / `fullToc` / `cdText` / `toc`）。
    pub stage: &'static str,
    /// 说明文本。
    pub message: String,
}

/// 一次 CD 探测的完整结果。
#[derive(Debug, Clone)]
pub struct CdProbeReport {
    /// 盘符（大写）。
    pub drive_letter: char,
    /// 光驱身份（读取失败/未请求时为 `None`）。
    pub identity: Option<DriveIdentity>,
    /// 由 Format 0 构造的 TOC（多 session 盘含后续数据轨；音频区长度按
    /// [`Toc::audio_leadout_lba`] 计算）。
    pub toc: Toc,
    /// 标准 TOC 原始解析结果。
    pub standard_toc: StandardTocData,
    /// Full TOC 聚合信息（未请求/失败时为 `None`）。
    pub full_toc: Option<FullTocInfo>,
    /// CD-TEXT（未请求/失败/无文本时为 `None`）。
    pub cd_text: Option<CdTextInfo>,
    /// 非致命诊断（按产生顺序）。
    pub diagnostics: Vec<ProbeDiagnostic>,
}

impl CdProbeReport {
    /// 是否有真实 HTOA 候选（Track 01 INDEX 00 > 150 帧；真实判定仍需 PCM）。
    pub fn htoa_candidate_frames(&self) -> Option<u32> {
        self.toc.htoa_candidate().map(|region| region.frames)
    }

    /// 是否多 session 盘（Full TOC 可用时）。
    pub fn is_multi_session(&self) -> bool {
        self.full_toc
            .as_ref()
            .is_some_and(FullTocInfo::is_multi_session)
    }

    /// 用身份匹配官方读偏移（`DriveOffsets.bin`）。
    pub fn match_offset(&self, table: &DriveOffsetTable) -> Option<MatchedOffset> {
        self.identity
            .as_ref()
            .and_then(|identity| match_drive_offset(table, identity))
    }
}

/// CD 探测后端抽象：生产 = [`Win32CdProbe`]；测试可用 Mock（不访问设备）。
pub trait CdProbeBackend: Send + Sync {
    /// 探测一个光驱盘符。
    ///
    /// 纯数据/无音频轨的 CD 返回 [`ProbeErrorKind::DataDisc`] /
    /// [`ProbeErrorKind::NotAudioCd`]；无介质返回 [`ProbeErrorKind::NoMedia`]。
    fn probe(
        &self,
        drive_letter: char,
        options: &ProbeOptions,
    ) -> Result<CdProbeReport, ProbeError>;
}

/// 免管理员 Win32 CD 探测后端（真实设备；可注入 Mock 工厂做离线单测）。
///
/// 泛型参数 `F` 带默认值 [`Win32Cdrom`]：生产 `Win32CdProbe::new()`；
/// 单测 `Win32CdProbe::with_factory(mock)`（**不打开真实设备**，SCSI 回退/profile
/// 查询默认禁用，防止单测触碰真实 SPTI）。
pub struct Win32CdProbe<F: CdromIoctlFactory = Win32Cdrom> {
    factory: F,
    /// SCSI READ TOC 回退（生产 = 真实 SPTI；单测注入 Mock 或 `None`）。
    scsi_toc: Option<Arc<dyn Fn(char) -> Result<StandardTocData, ProbeError> + Send + Sync>>,
    /// GET CONFIGURATION profile（生产 = 真实 SPTI；单测注入 Mock 或 `None`）。
    scsi_profile: Option<Arc<dyn Fn(char) -> Option<u16> + Send + Sync>>,
}

impl Win32CdProbe<Win32Cdrom> {
    /// 生产后端（IOCTL 回退链 + 真实 SCSI READ TOC/profile 兜底）。
    pub fn new() -> Self {
        Self {
            factory: Win32Cdrom,
            scsi_toc: Some(Arc::new(scsi_read_standard_toc)),
            scsi_profile: Some(Arc::new(scsi_get_configuration_profile)),
        }
    }
}

impl Default for Win32CdProbe<Win32Cdrom> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: CdromIoctlFactory> Win32CdProbe<F> {
    /// 注入自定义设备工厂（单测/未来替换实现；**禁用真实 SCSI**，不触碰硬件）。
    pub fn with_factory(factory: F) -> Self {
        Self {
            factory,
            scsi_toc: None,
            scsi_profile: None,
        }
    }

    /// 注入设备工厂 + SCSI 回退/profile（单测用 Mock；绝不传真实实现进单测）。
    pub fn with_factory_and_scsi(
        factory: F,
        scsi_toc: Arc<dyn Fn(char) -> Result<StandardTocData, ProbeError> + Send + Sync>,
        scsi_profile: Arc<dyn Fn(char) -> Option<u16> + Send + Sync>,
    ) -> Self {
        Self {
            factory,
            scsi_toc: Some(scsi_toc),
            scsi_profile: Some(scsi_profile),
        }
    }

    /// 只读访问注入的工厂（诊断用）。
    pub fn factory(&self) -> &F {
        &self.factory
    }

    /// SCSI READ TOC 回退（未注入时返回「不支持该回退」；单测安全）。
    fn scsi_toc_fallback(&self, letter: char) -> Result<StandardTocData, ProbeError> {
        match &self.scsi_toc {
            Some(read) => read(letter),
            None => Err(ProbeError::new(
                ProbeErrorKind::IoctlUnsupported,
                "SCSI READ TOC 回退未启用",
            )),
        }
    }

    /// GET CONFIGURATION profile 查询（未注入时返回 `None`；单测安全）。
    fn scsi_profile_hint(&self, letter: char) -> Option<u16> {
        self.scsi_profile.as_ref().and_then(|read| read(letter))
    }

    /// R114：**只读光驱身份**（`StorageDeviceProperty`；不读 TOC、不读音频数据）。
    ///
    /// `cd_auto_calibrate` 用它实现「DriveOffsets 表命中不读盘」：先按身份查官方表/
    /// 已保存校准，命中即返回；只有需要 AR/EAC 实时校准时才再探测 TOC。
    ///
    /// 语义：非法盘符 → `Err(InvalidDrive)`；设备打不开 → 对应 `ProbeError`；
    /// 身份读取失败（部分 USB 桥）→ `Ok(None)`（非致命，调用方退化为按盘符匹配）。
    pub fn probe_identity(&self, drive_letter: char) -> Result<Option<DriveIdentity>, ProbeError> {
        // C9：Linux 槽位 'a'（/dev/sr10）绝不能被折叠成 Windows 盘符 'A'。
        let letter = normalize_probe_letter(drive_letter);
        if device_path(letter).is_none() {
            return Err(ProbeError::new(
                ProbeErrorKind::InvalidDrive,
                invalid_drive_message(drive_letter),
            ));
        }
        let mut device = self.factory.open(letter)?;
        match read_device_identity(&mut *device) {
            Ok(identity) => Ok(identity),
            Err(_) => Ok(None),
        }
    }
}

impl<F: CdromIoctlFactory> CdProbeBackend for Win32CdProbe<F> {
    fn probe(
        &self,
        drive_letter: char,
        options: &ProbeOptions,
    ) -> Result<CdProbeReport, ProbeError> {
        // C9：Linux 槽位 'a'（/dev/sr10..35）必须原样保留；只有 Windows 才大写。
        let letter = normalize_probe_letter(drive_letter);
        if device_path(letter).is_none() {
            return Err(ProbeError::new(
                ProbeErrorKind::InvalidDrive,
                invalid_drive_message(drive_letter),
            ));
        }
        let mut diagnostics = Vec::new();

        // 打开设备：整个探测只打开一次，结束即关闭（Drop）。
        let mut device = self.factory.open(letter)?;

        // 1) 光驱身份（非致命：拿不到就只影响 offset 自动匹配）。
        let identity = if options.read_drive_identity {
            match read_device_identity(&mut *device) {
                Ok(identity) => identity,
                Err(error) => {
                    diagnostics.push(ProbeDiagnostic {
                        stage: "identity",
                        message: format!(
                            "读取光驱身份失败（非致命，offset 自动匹配不可用）：{error}"
                        ),
                    });
                    None
                }
            }
        } else {
            None
        };

        // 2) 标准 TOC：逐级回退（R78：USB 桥可能不实现 READ_TOC_EX Format 0）。
        let ioctl_result = read_standard_toc_ioctl_with_fallback(&mut *device);
        let toc_readout = match ioctl_result {
            Ok(readout) => readout,
            Err(ioctl_error) => {
                // 免提权 IOCTL 链全部不可用：关闭 CDROM 句柄后再走 SCSI 只读回退
                // （SPTI 需要 GENERIC_READ|GENERIC_WRITE，避免与已打开句柄共享冲突）。
                drop(device);
                if toc_error_is_fatal(&ioctl_error) {
                    // 无介质/设备被占用等：不得改写成「IOCTL 不支持」。
                    return Err(ioctl_error);
                }
                let data = match self.scsi_toc_fallback(letter) {
                    Ok(data) => data,
                    Err(scsi_error) => {
                        let profile = self.scsi_profile_hint(letter);
                        return Err(toc_failure_error(
                            letter,
                            &ioctl_error,
                            &scsi_error,
                            profile,
                        ));
                    }
                };
                // SCSI 回退路径没有 CDROM 句柄：Full TOC/CD-TEXT 跳过（非致命）。
                diagnostics.push(ProbeDiagnostic {
                    stage: "toc",
                    message: "SCSI READ TOC(0x43) 回退成功；已关闭 CDROM 句柄，\
                             跳过 Full TOC/CD-TEXT 读取（非致命）"
                        .to_string(),
                });
                if data.is_empty() {
                    let profile = self.scsi_profile_hint(letter);
                    return Err(blank_media_error(letter, profile));
                }
                let toc = standard_toc_to_toc(&data)?;
                if toc.audio_track_count() == 0 {
                    let profile = self.scsi_profile_hint(letter);
                    return Err(no_audio_error(&toc, None, profile));
                }
                return Ok(CdProbeReport {
                    drive_letter: letter,
                    identity,
                    toc,
                    standard_toc: data,
                    full_toc: None,
                    cd_text: None,
                    diagnostics,
                });
            }
        };
        if toc_readout.source != TocReadSource::ReadTocEx {
            diagnostics.push(ProbeDiagnostic {
                stage: "toc",
                message: format!(
                    "标准 TOC 由回退路径读取：{}（该光驱不支持 READ_TOC_EX Format 0）",
                    toc_readout.source.label_zh()
                ),
            });
        }
        let standard_toc = toc_readout.data;
        // 空白/无音轨介质：TOC 为空 → 明确的「空白可写介质」错误，而不是 IOCTL 不支持
        // 或「可能是 Audio CD」（真机 ASUS USB DVD Writer + 空白 CD-RW）。
        if standard_toc.is_empty() {
            drop(device);
            let profile = self.scsi_profile_hint(letter);
            return Err(blank_media_error(letter, profile));
        }
        let mut toc = standard_toc_to_toc(&standard_toc)?;
        // Full TOC 成功且能精确定位音频区结尾时，覆盖 `audio_leadout_lba`（仅
        // 尾随数据轨光盘；轨道起点/INDEX 00 仍来自 Format 0）。
        let mut audio_leadout_override = None;

        // 3) Full TOC（非致命：多 session 诊断 / 轨与 lead-out 交叉校验）。
        let full_toc = if options.read_full_toc {
            match request_full_toc(&mut *device).and_then(|bytes| {
                let data = parse_full_toc_response(&bytes)?;
                let info = build_full_toc_info(&data, &standard_toc);
                audio_leadout_override =
                    full_toc_audio_leadout_override(&data, &toc, &info);
                Ok(info)
            }) {
                Ok(info) => {
                    // Full TOC 不含 INDEX 00（Lead-in TOC 无此信息），只做诊断、
                    // 交叉校验与音频区 lead-out 覆盖：`Toc` 的轨道起点/INDEX 00
                    // 保持 Format 0 口径，绝不被 Full TOC 改写。
                    for warning in &info.warnings {
                        diagnostics.push(ProbeDiagnostic {
                            stage: "fullToc",
                            message: warning.clone(),
                        });
                    }
                    Some(info)
                }
                Err(error) => {
                    diagnostics.push(ProbeDiagnostic {
                        stage: "fullToc",
                        message: format!("读取 Full TOC 失败（非致命）：{error}"),
                    });
                    None
                }
            }
        } else {
            None
        };

        if let Some(leadout) = audio_leadout_override {
            match toc.clone().with_audio_leadout_override(leadout) {
                Ok(updated) => {
                    toc = updated;
                    diagnostics.push(ProbeDiagnostic {
                        stage: "fullToc",
                        message: format!("尾随数据轨光盘音频区 lead-out 由 Full TOC 确认为 {leadout}"),
                    });
                }
                Err(error) => diagnostics.push(ProbeDiagnostic {
                    stage: "fullToc",
                    message: format!("Full TOC 音频区 lead-out 无法确认：{error}"),
                }),
            }
        } else if toc
            .last_audio_index()
            .is_some_and(|index| index + 1 < toc.len())
        {
            diagnostics.push(ProbeDiagnostic {
                stage: "fullToc",
                message: "尾随数据轨的 Full TOC 证据不足，无法确定末音频轨的结束位置".to_string(),
            });
        }

        // 4) CD-TEXT（非致命：离线元数据兜底）。
        let cd_text = if options.read_cd_text {
            match request_cd_text(&mut *device).and_then(|bytes| parse_cd_text_response(&bytes)) {
                Ok(info) => Some(info),
                Err(error) => {
                    diagnostics.push(ProbeDiagnostic {
                        stage: "cdText",
                        message: format!("读取 CD-TEXT 失败（非致命）：{error}"),
                    });
                    None
                }
            }
        } else {
            None
        };

        // 5) 只有数据轨 → 明确的分类错误（不把数据盘/视频盘当音频 CD 交给抓轨）。
        if toc.audio_track_count() == 0 {
            drop(device);
            let profile = self.scsi_profile_hint(letter);
            return Err(no_audio_error(&toc, full_toc.as_ref(), profile));
        }

        // 设备句柄在报告返回前关闭（避免探测后仍占用光驱）。
        drop(device);

        Ok(CdProbeReport {
            drive_letter: letter,
            identity,
            toc,
            standard_toc,
            full_toc,
            cd_text,
            diagnostics,
        })
    }
}

/// 空白/无音轨介质错误（真机 ASUS USB DVD Writer + 空白 CD-RW 的核心可行动作）。
fn blank_media_error(letter: char, profile: Option<u16>) -> ProbeError {
    let profile_text = match profile {
        Some(profile) => format!(
            "GET CONFIGURATION profile 0x{profile:04X}{}",
            if profile_is_writable(profile) {
                "（可写介质）"
            } else {
                ""
            }
        ),
        None => "profile 未知（免提权路径拿不到 GET CONFIGURATION）".to_string(),
    };
    ProbeError::new(
        ProbeErrorKind::BlankWritable,
        format!(
            "光驱 {letter}: 中的光盘是**空白可写介质**（{profile_text}）：TOC 中没有任何轨道，\
             没有音轨，不是 Audio CD。可将音频刻录到该盘后再抓轨，或换入音乐 CD；\
             该盘可用于刻录（本应用不提供刻录功能）"
        ),
    )
}

/// TOC 所有路径都不可用时的错误：把「USB 桥不支持 READ TOC」转成**可行动作**，
/// 并尽量用 GET CONFIGURATION profile 给出「视频盘 / 空白可写介质」的确定结论。
fn toc_failure_error(
    letter: char,
    ioctl_error: &ProbeError,
    scsi_error: &ProbeError,
    profile: Option<u16>,
) -> ProbeError {
    // IOCTL 侧已经是终态（真实未就绪/无介质/权限/占用/无效盘符）时直接保留，
    // 不能被后续 profile 猜测或泛化的「不支持」覆盖。
    if toc_error_is_fatal(ioctl_error) {
        return ioctl_error.clone();
    }
    if let Some(profile) = profile {
        match family_from_profile(profile) {
            ProfileFamily::Dvd | ProfileFamily::BluRay => {
                return ProbeError::new(
                    ProbeErrorKind::VideoDisc,
                    format!(
                        "光驱 {letter}: 中是 DVD/蓝光/UHD 视频光盘（GET CONFIGURATION profile \
                         0x{profile:04X}），不是 Audio CD：请到「光盘」页播放或在「抓取」页处理；\
                         CD 抓轨仅支持音乐 CD"
                    ),
                );
            }
            ProfileFamily::Cd if profile_is_writable(profile) => {
                return ProbeError::new(
                    ProbeErrorKind::BlankWritable,
                    format!(
                        "光驱 {letter}: 中是可写 CD 介质（GET CONFIGURATION profile 0x{profile:04X}），\
                         且无法读取 TOC（{scsi}）：多为空白可写 CD-RW，不是 Audio CD；\
                         可写入音频后重试或换入音乐 CD",
                        scsi = scsi_error.message
                    ),
                );
            }
            _ => {}
        }
    }
    if scsi_error.kind != ProbeErrorKind::IoctlUnsupported {
        // SCSI 回退侧的 DeviceNotReady/InvalidDrive/AccessDenied/Io 等比笼统的
        // 「IOCTL 不支持」更准确；profile 无法判型时保留该分类，不能覆盖成
        // CD_IOCTL_UNSUPPORTED。
        let mut error = scsi_error.clone();
        error.message = format!(
            "无法读取光驱 {letter}: 的 CD TOC：{ioctl}；SCSI READ TOC 回退也失败（{scsi}）",
            ioctl = ioctl_error.message,
            scsi = scsi_error.message
        );
        return error;
    }
    ProbeError::new(
        ProbeErrorKind::IoctlUnsupported,
        format!(
            "无法读取光驱 {letter}: 的 CD TOC：{ioctl}；SCSI READ TOC 回退也失败（{scsi}）。\
             该 USB 桥/过滤驱动可能不实现任何 READ TOC 路径：请换用内置光驱或支持 TOC 的光驱重试；\
             若为空白可写 CD-RW，请先写入音频 CD；若为 DVD/蓝光视频盘，请到「光盘」/「抓取」页处理",
            ioctl = ioctl_error.message,
            scsi = scsi_error.message
        ),
    )
}

/// 无音频轨时的分类错误：视频家族 → [`ProbeErrorKind::VideoDisc`]；全部数据轨 →
/// [`ProbeErrorKind::DataDisc`]；否则 [`ProbeErrorKind::NotAudioCd`]。
fn no_audio_error(toc: &Toc, full_toc: Option<&FullTocInfo>, profile: Option<u16>) -> ProbeError {
    // 视频盘（DVD/BD/UHD）：READ TOC 会把 BD/DVD 的视频轨报成数据轨，若直接说
    // 「纯数据 CD」会误导用户（真机 F: UHD 盘实测）；profile 是权威区分依据。
    if let Some(profile) = profile {
        if matches!(
            family_from_profile(profile),
            ProfileFamily::Dvd | ProfileFamily::BluRay
        ) {
            return ProbeError::new(
                ProbeErrorKind::VideoDisc,
                format!(
                    "这是 DVD/蓝光/UHD 视频光盘（GET CONFIGURATION profile 0x{profile:04X}），\
                     不是 Audio CD：请到「光盘」页播放或在「抓取」页处理；CD 抓轨仅支持音乐 CD"
                ),
            );
        }
    }
    let data_tracks = toc.data_track_count();
    let multi_session = full_toc.is_some_and(FullTocInfo::is_multi_session);
    if data_tracks > 0 && data_tracks == toc.len() {
        ProbeError::new(
            ProbeErrorKind::DataDisc,
            format!(
                "这是纯数据 CD（TOC 中 {data_tracks} 个轨道全部是数据轨，没有音频轨{}）",
                if multi_session {
                    "；Full TOC 显示多 session"
                } else {
                    ""
                }
            ),
        )
    } else {
        ProbeError::new(
            ProbeErrorKind::NotAudioCd,
            format!("TOC 中没有音频轨（数据轨 {data_tracks} 个），无法作为音频 CD 抓轨"),
        )
    }
}

// ─── IOCTL 请求（真实设备；Mock 注入时走同一逻辑）──────────────────────────

/// `READ_TOC_EX` 输入缓冲（Windows SDK `CDROM_READ_TOC_EX` 严格 4 字节）。
///
/// 字节 0：`Format:4 | Reserved1:3 | Msf:1`（`Msf` 是**最高位** `0x80`）；
/// 字节 1：`SessionTrack`（0 = 当前/全部 session）；
/// 字节 2/3：保留（`Reserved2`/`Reserved3`）。
///
/// `cdrom.sys` 对 `CDROM_READ_TOC_EX_FORMAT_FULL_TOC`（0x02）与
/// `CDROM_READ_TOC_EX_FORMAT_CDTEXT`（0x05）**要求 `Msf = 1`**（否则返回
/// `ERROR_INVALID_PARAMETER` 87）；Format 0/1 必须 `Msf = 0` 以直接拿 LBA。
///
/// **没有第 5 字节**：CD-TEXT 的 block 号由输出缓冲里的 pack 决定，输入结构体
/// 里不存在 `BlockNumber` 字段；多传 1 字节会被严格校验 `InputBufferLength == 4`
/// 的过滤驱动/虚拟光驱拒绝（`ERROR_INVALID_PARAMETER`）。
fn read_toc_ex_input(format: u8, session: u8, msf: bool) -> [u8; 4] {
    let msf_bit = if msf { 0x80 } else { 0x00 };
    [(format & 0x0F) | msf_bit, session, 0, 0]
}

/// 读取标准 TOC（Format 0；首 session，`Msf = 0` → 返回 LBA）。
fn request_standard_toc(device: &mut dyn CdromIoctl) -> Result<Vec<u8>, ProbeError> {
    let input = read_toc_ex_input(TOC_FORMAT_STANDARD, 0, false);
    device
        .ioctl(IOCTL_CDROM_READ_TOC_EX, &input, STANDARD_TOC_OUTPUT_BYTES)
        .map_err(|error| ioctl_error(error, "IOCTL_CDROM_READ_TOC_EX(Format 0)"))
}

/// 读取 Full TOC（Format 2；全部 session，`Msf = 1` → Windows 强制要求）。
fn request_full_toc(device: &mut dyn CdromIoctl) -> Result<Vec<u8>, ProbeError> {
    let input = read_toc_ex_input(TOC_FORMAT_FULL, 0, true);
    device
        .ioctl(IOCTL_CDROM_READ_TOC_EX, &input, FULL_TOC_OUTPUT_BYTES)
        .map_err(|error| ioctl_error(error, "IOCTL_CDROM_READ_TOC_EX(Format 2)"))
}

/// 读取会话信息（Format 1；`CDROM_TOC_SESSION_DATA`；`Msf = 0`）。
fn request_session_info(device: &mut dyn CdromIoctl) -> Result<Vec<u8>, ProbeError> {
    let input = read_toc_ex_input(TOC_FORMAT_SESSION, 0, false);
    device
        .ioctl(IOCTL_CDROM_READ_TOC_EX, &input, SESSION_INFO_OUTPUT_BYTES)
        .map_err(|error| ioctl_error(error, "IOCTL_CDROM_READ_TOC_EX(Format 1)"))
}

/// 读取 CD-TEXT（Format 5；block 0，`Msf = 1` → Windows 强制要求）。
fn request_cd_text(device: &mut dyn CdromIoctl) -> Result<Vec<u8>, ProbeError> {
    let input = read_toc_ex_input(TOC_FORMAT_CD_TEXT, 0, true);
    device
        .ioctl(IOCTL_CDROM_READ_TOC_EX, &input, CD_TEXT_OUTPUT_BYTES)
        .map_err(|error| ioctl_error(error, "IOCTL_CDROM_READ_TOC_EX(Format 5)"))
}

/// `STORAGE_PROPERTY_QUERY` 输入缓冲（12 字节：PropertyId/QueryType/保留）。
fn storage_property_query_input(
    property_id: u32,
    query_type: u32,
) -> [u8; STORAGE_PROPERTY_QUERY_BYTES] {
    let mut input = [0u8; STORAGE_PROPERTY_QUERY_BYTES];
    input[0..4].copy_from_slice(&property_id.to_le_bytes());
    input[4..8].copy_from_slice(&query_type.to_le_bytes());
    input
}

/// 读取 `StorageDeviceProperty` 并解析光驱身份。
///
/// 缓冲不足时按需重试（不丢弃身份）：
/// 1. 首次请求 [`STORAGE_DESCRIPTOR_OUTPUT_BYTES`]；
/// 2. 驱动返回 `ERROR_INSUFFICIENT_BUFFER` → 以 [`STORAGE_DESCRIPTOR_MAX_BYTES`] 重试；
/// 3. 响应里声明的 `Size > 实际字节`（部分虚拟光驱/过滤驱动）→ 以声明的 `Size`
///    二次 IOCTL（上限 64 KiB）。
fn read_device_identity(device: &mut dyn CdromIoctl) -> Result<Option<DriveIdentity>, ProbeError> {
    const OPERATION: &str = "IOCTL_STORAGE_QUERY_PROPERTY(StorageDeviceProperty)";
    let input = storage_property_query_input(STORAGE_DEVICE_PROPERTY, PROPERTY_STANDARD_QUERY);
    let first = device.ioctl(
        IOCTL_STORAGE_QUERY_PROPERTY,
        &input,
        STORAGE_DESCRIPTOR_OUTPUT_BYTES,
    );
    let bytes = match first {
        Ok(bytes) => bytes,
        Err(error) if error.code == ERROR_INSUFFICIENT_BUFFER => device
            .ioctl(
                IOCTL_STORAGE_QUERY_PROPERTY,
                &input,
                STORAGE_DESCRIPTOR_MAX_BYTES,
            )
            .map_err(|error| ioctl_error(error, OPERATION))?,
        Err(error) => return Err(ioctl_error(error, OPERATION)),
    };
    if let Some(identity) = parse_device_descriptor(&bytes) {
        return Ok(Some(identity));
    }
    // Size > 缓冲：按声明大小再读一次（上限 64 KiB）。
    let Some(declared) = storage_device_descriptor_size(&bytes) else {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "STORAGE_DEVICE_DESCRIPTOR 解析失败（响应 {} 字节）",
                bytes.len()
            ),
        ));
    };
    if declared <= bytes.len() {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "STORAGE_DEVICE_DESCRIPTOR 解析失败（响应 {} 字节，声明 {declared} 字节）",
                bytes.len()
            ),
        ));
    }
    let bytes = device
        .ioctl(IOCTL_STORAGE_QUERY_PROPERTY, &input, declared)
        .map_err(|error| ioctl_error(error, OPERATION))?;
    parse_device_descriptor(&bytes).map(Some).ok_or_else(|| {
        ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "STORAGE_DEVICE_DESCRIPTOR 二次读取后仍解析失败（响应 {} 字节，声明 {declared} 字节）",
                bytes.len()
            ),
        )
    })
}

/// 一次失败的 ioctl → [`ProbeError`]（保留调用点操作名/错误码；Linux 不泄漏 Win32 文案）。
fn ioctl_error(error: Win32Error, operation: &'static str) -> ProbeError {
    let mut probe = ProbeError::from_ioctl_error(error);
    // 调用点的上下文通常比驱动层 operation 更具体（如 READ_TOC_EX Format 5）；
    // 只有操作名不同才追加，避免同一操作名重复出现两遍。
    if probe.operation != Some(operation) {
        probe.message = format!("{operation} 失败：{}", probe.message);
    }
    probe
}

// ─── Win32 FFI（真实设备；测试禁止触达）────────────────────────────────────

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    /// 打开设备句柄（`\\\\.\\F:`）。
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *const core::ffi::c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: *mut core::ffi::c_void,
    ) -> *mut core::ffi::c_void;
    /// 同步设备 I/O 控制。
    fn DeviceIoControl(
        device: *mut core::ffi::c_void,
        io_control_code: u32,
        in_buffer: *mut core::ffi::c_void,
        in_buffer_size: u32,
        out_buffer: *mut core::ffi::c_void,
        out_buffer_size: u32,
        bytes_returned: *mut u32,
        overlapped: *mut core::ffi::c_void,
    ) -> i32;
    /// 关闭句柄。
    fn CloseHandle(object: *mut core::ffi::c_void) -> i32;
    /// 取当前线程最近一次 Win32 错误码。
    fn GetLastError() -> u32;
    /// 设置当前线程 Win32 错误模式（抑制「驱动器中没有磁盘」系统弹窗）。
    fn SetThreadErrorMode(new_mode: u32, old_mode: *mut u32) -> i32;
    /// 读取当前线程 Win32 错误模式。
    fn GetThreadErrorMode() -> u32;
}

/// 线程错误模式 RAII 守卫：仅本线程生效，Drop 恢复原值（与 `disc::fs_backend` 同款）。
#[cfg(windows)]
struct ThreadErrorModeGuard {
    previous: u32,
    active: bool,
}

#[cfg(windows)]
impl ThreadErrorModeGuard {
    fn suppress_critical_errors() -> Self {
        // SAFETY: GetThreadErrorMode 无参数；SetThreadErrorMode 的 out 指针指向本函数
        // 栈变量且不被保留。
        let current = unsafe { GetThreadErrorMode() };
        let mut previous = 0u32;
        let ok = unsafe { SetThreadErrorMode(current | SEM_FAILCRITICALERRORS, &mut previous) };
        Self {
            previous,
            active: ok != 0,
        }
    }
}

#[cfg(windows)]
impl Drop for ThreadErrorModeGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // SAFETY: 恢复调用前保存的线程错误模式；old_mode 传 null。
        unsafe {
            SetThreadErrorMode(self.previous, std::ptr::null_mut());
        }
    }
}

#[cfg(windows)]
fn open_device_handle(path: &str) -> Result<isize, ProbeError> {
    open_device_handle_with_access(path, GENERIC_READ)
}

/// 枚举时只取 Windows 存储设备描述符。该属性允许零访问权限句柄，
/// 空托盘也不需要请求卷的读权限。失败时不重试读盘或走 SPTI。
#[cfg(windows)]
pub(crate) fn optical_device_identity(letter: char) -> Option<DriveIdentity> {
    let path = device_path(letter)?;
    let handle = open_device_handle_with_access(&path, 0).ok()?;
    let mut device = Win32CdromDevice { handle, path };
    read_device_identity(&mut device)
        .ok()
        .flatten()
        .filter(|identity| identity.is_optical)
}

#[cfg(windows)]
fn open_device_handle_with_access(path: &str, access: u32) -> Result<isize, ProbeError> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let _error_mode = ThreadErrorModeGuard::suppress_critical_errors();
    // SAFETY: wide 以 NUL 结尾且在本调用期间存活；其余参数按 Win32 语义传入
    // （设备句柄不需要 SECURITY_ATTRIBUTES/模板文件）。
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle as isize == INVALID_HANDLE_VALUE {
        // SAFETY: 紧跟失败的 CreateFileW，取到本次调用的错误码。
        let win32 = unsafe { GetLastError() };
        return Err(ProbeError::from_win32(win32, "CreateFileW"));
    }
    Ok(handle as isize)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn open_device_handle(_path: &str) -> Result<isize, ProbeError> {
    Err(ProbeError::from_win32(
        ERROR_CALL_NOT_IMPLEMENTED,
        "CreateFileW（非 Windows 构建没有 CDROM IOCTL）",
    ))
}

#[cfg(windows)]
fn close_device_handle(handle: isize) {
    if handle != 0 && handle != INVALID_HANDLE_VALUE {
        // SAFETY: handle 由 CreateFileW 返回、归 Win32CdromDevice 所有，Drop 只调一次。
        unsafe {
            CloseHandle(handle as *mut core::ffi::c_void);
        }
    }
}

#[cfg(not(windows))]
fn close_device_handle(_handle: isize) {}

/// IOCTL 缓冲区指针：**空缓冲必须传 `NULL`**。
///
/// `Vec::as_mut_ptr()` 对空 `Vec` 返回的是 `NonNull::dangling()`（常见值 `0x1`）
/// 而非 `NULL`；部分内核/过滤驱动会对非 `NULL` 的 `lpInBuffer`/`lpOutBuffer`
/// 做地址校验并直接失败。`Win32CdromDevice`/`CdromIoctl` 均为 `pub`，调用方
/// 完全可能传空 input。
fn ioctl_buffer_ptr(buffer: &mut [u8]) -> *mut core::ffi::c_void {
    if buffer.is_empty() {
        std::ptr::null_mut()
    } else {
        buffer.as_mut_ptr().cast::<core::ffi::c_void>()
    }
}

#[cfg(windows)]
fn device_io_control(
    handle: isize,
    code: u32,
    input: &[u8],
    output_size: usize,
) -> Result<Vec<u8>, Win32Error> {
    /// 超过 `u32::MAX` 的长度不可能出现在真实 IOCTL 里；显式报错而不是静默截断。
    fn length_u32(length: usize, what: &'static str) -> Result<u32, Win32Error> {
        u32::try_from(length).map_err(|_| Win32Error {
            code: ERROR_INVALID_PARAMETER,
            operation: what,
        })
    }

    let _error_mode = ThreadErrorModeGuard::suppress_critical_errors();
    let input_length = length_u32(input.len(), "DeviceIoControl(输入缓冲超过 u32)")?;
    let output_length = length_u32(output_size, "DeviceIoControl(输出缓冲超过 u32)")?;
    let mut input = input.to_vec();
    // 空缓冲一律传 null + 0（DeviceIoControl 语义允许；非空 dangling 指针不安全）。
    let mut output = vec![0u8; output_size];
    let input_ptr = ioctl_buffer_ptr(&mut input);
    let output_ptr = ioctl_buffer_ptr(&mut output);
    let mut bytes_returned: u32 = 0;
    // SAFETY: handle 来自 CreateFileW 且存活；input/output 都是本函数独占的连续
    // Vec 缓冲，长度与传入参数一致（空缓冲时指针为 null 且长度 0）；
    // 同步（无 OVERLAPPED）调用，指针在调用期间有效。
    let ok = unsafe {
        DeviceIoControl(
            handle as *mut core::ffi::c_void,
            code,
            input_ptr,
            input_length,
            output_ptr,
            output_length,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    } != 0;
    if !ok {
        // SAFETY: 紧跟失败的 DeviceIoControl，取本次调用错误码。
        let win32 = unsafe { GetLastError() };
        return Err(Win32Error {
            code: win32,
            operation: "DeviceIoControl",
        });
    }
    let returned = (bytes_returned as usize).min(output.len());
    output.truncate(returned);
    Ok(output)
}

#[cfg(not(windows))]
fn device_io_control(
    _handle: isize,
    _code: u32,
    _input: &[u8],
    _output_size: usize,
) -> Result<Vec<u8>, Win32Error> {
    Err(Win32Error {
        code: ERROR_CALL_NOT_IMPLEMENTED,
        operation: "DeviceIoControl（非 Windows 构建）",
    })
}

// ─── Linux 实现：把 CDROM IOCTL 翻译成 SCSI SG_IO / 内核 CDROM ioctl ─────────────
//
// Windows 的 CDROM IOCTL 在 Linux 上不存在；但两者的**响应结构**是同一套 MMC
// 定义（`CDROM_TOC` / `CDROM_TOC_FULL_TOC_DATA` / `CDROM_TOC_CD_TEXT_DATA`），因此
// 这里只翻译请求：
// - `IOCTL_CDROM_READ_TOC_EX` → SCSI `READ TOC/PMA/ATIP (0x43)` Format 0/1/2/5；
//   驱动不支持 SG_IO 时 Format 0 回退内核 `CDROMREADTOCHDR/ENTRY`；
// - `IOCTL_CDROM_READ_TOC` → SCSI READ TOC Format 0（同样回退内核 ioctl）；
// - `IOCTL_STORAGE_QUERY_PROPERTY(StorageDeviceProperty)` → SCSI `INQUIRY (0x12)`；
//   INQUIRY 不可用时回退 `/sys/block/srN/device/{vendor,model,rev}`。
//
// 这样上层 `parse_*` / `Win32CdProbe` / TOC 回退链在 Linux 上原样复用，不复制判型
// 逻辑。所有命令都是只读的，且设备句柄由 `Win32CdromDevice` 以 O_NONBLOCK 持有。

/// Linux SG_IO 只读命令超时（毫秒）；TOC/INQUIRY 都是短命令。
#[cfg(target_os = "linux")]
const LINUX_SG_TIMEOUT_MS: u32 = 5_000;

// Linux errno（只在本模块把 Linux 错误映射到 CD 探测分类时使用；测试在其它平台
// 也可直接覆盖纯函数，避免为了测分类而去打开真实设备）。
#[cfg(any(target_os = "linux", test))]
const LINUX_EPERM: i32 = 1;
#[cfg(any(target_os = "linux", test))]
const LINUX_ENOENT: i32 = 2;
#[cfg(any(target_os = "linux", test))]
const LINUX_ENXIO: i32 = 6;
#[cfg(any(target_os = "linux", test))]
const LINUX_EACCES: i32 = 13;
#[cfg(any(target_os = "linux", test))]
const LINUX_EBUSY: i32 = 16;
#[cfg(any(target_os = "linux", test))]
const LINUX_ENODEV: i32 = 19;
#[cfg(any(target_os = "linux", test))]
const LINUX_ENOTTY: i32 = 25;
#[cfg(any(target_os = "linux", test))]
const LINUX_ENOSYS: i32 = 38;
#[cfg(any(target_os = "linux", test))]
const LINUX_ETIMEDOUT: i32 = 110;
#[cfg(any(target_os = "linux", test))]
const LINUX_ENOMEDIUM: i32 = 123;

/// Linux `open(/dev/srN)` 错误 → 稳定分类（纯函数）。
///
/// - `ENOENT`：设备节点不存在 → `CD_INVALID_DRIVE`（不是无盘，也不给权限提示）；
/// - `ENOMEDIUM`：明确没有介质 → `CD_NO_DISC`；
/// - `ENXIO`/`ENODEV`：节点在但设备未就绪/已移除 → `CD_DEVICE_NOT_READY`；
/// - `EACCES`/`EPERM`：只有这里才是权限问题 → `CD_ACCESS_DENIED`。
#[cfg(any(target_os = "linux", test))]
fn linux_open_error_kind(raw_os_error: Option<i32>) -> ProbeErrorKind {
    match raw_os_error {
        Some(LINUX_EPERM | LINUX_EACCES) => ProbeErrorKind::AccessDenied,
        Some(LINUX_ENOENT) => ProbeErrorKind::InvalidDrive,
        Some(LINUX_ENOMEDIUM) => ProbeErrorKind::NoMedia,
        Some(LINUX_ENXIO | LINUX_ENODEV) => ProbeErrorKind::DeviceNotReady,
        Some(LINUX_EBUSY) => ProbeErrorKind::DeviceBusy,
        _ => ProbeErrorKind::Io,
    }
}

/// 打开光驱失败时按分类给出**针对性**提示（权限提示只用于权限错误）。
#[cfg(any(target_os = "linux", test))]
fn linux_open_error_hint(kind: ProbeErrorKind) -> &'static str {
    match kind {
        ProbeErrorKind::AccessDenied => {
            "Linux 需要 /dev/sr* 读权限（可加入 cdrom/optical 组：sudo usermod -aG cdrom $USER）"
        }
        ProbeErrorKind::InvalidDrive => {
            "该设备节点不存在（Linux 只支持 /dev/sr0..sr35，即槽位 0..=35）；\
             请确认光驱已连接"
        }
        ProbeErrorKind::NoMedia => "光驱中没有介质（空托盘/托盘未关闭）",
        ProbeErrorKind::DeviceNotReady => {
            "设备未就绪（初始化/换盘/托盘动作中/已移除），请稍后重试"
        }
        ProbeErrorKind::DeviceBusy => "设备被其它程序占用，请关闭占用后重试",
        _ => "",
    }
}

/// Linux errno → 内部 [`Win32Error`] 码（纯函数；保持各错误类别不再互相混淆）。
#[cfg(any(target_os = "linux", test))]
fn linux_errno_to_win32(raw_os_error: Option<i32>) -> u32 {
    match raw_os_error {
        Some(LINUX_EPERM | LINUX_EACCES) => ERROR_ACCESS_DENIED,
        Some(LINUX_EBUSY) => ERROR_SHARING_VIOLATION,
        Some(LINUX_ENOENT) => ERROR_FILE_NOT_FOUND,
        Some(LINUX_ENOMEDIUM) => ERROR_NO_MEDIA_IN_DRIVE,
        Some(LINUX_ENXIO | LINUX_ENODEV) => ERROR_NOT_READY,
        Some(LINUX_ENOTTY | LINUX_ENOSYS) => ERROR_NOT_SUPPORTED,
        Some(LINUX_ETIMEDOUT) => ERROR_IO_DEVICE,
        _ => ERROR_IO_DEVICE,
    }
}

/// Linux：打开 `/dev/srN`（只读、`O_NONBLOCK`；免管理员）。
#[cfg(target_os = "linux")]
fn open_device_handle(path: &str) -> Result<crate::linux_hw::SrHandle, ProbeError> {
    let device = std::path::Path::new(path);
    crate::linux_hw::open_sr_nonblock(device, false).map_err(|error| {
        let kind = linux_open_error_kind(error.raw_os_error());
        let hint = linux_open_error_hint(kind);
        let mut message = format!("打开光驱设备 {path} 失败：{error}");
        if !hint.is_empty() {
            message.push_str("；");
            message.push_str(hint);
        }
        ProbeError::new(kind, message)
    })
}

/// Linux：`io::Error` → CD 探测的 Win32 风格错误（保留既有稳定错误码映射）。
#[cfg(target_os = "linux")]
fn linux_io_error_to_win32(error: &std::io::Error) -> Win32Error {
    Win32Error {
        code: linux_errno_to_win32(error.raw_os_error()),
        operation: "Linux CDROM ioctl",
    }
}

/// Linux：`SG_IO` 打开/传输错误 → Win32 风格错误。
#[cfg(target_os = "linux")]
fn linux_sg_error_to_win32(error: crate::linux_hw::SgIoError) -> Win32Error {
    use crate::linux_hw::SgIoError;
    let code = match error {
        SgIoError::PermissionDenied => ERROR_ACCESS_DENIED,
        // `SgIoError::NotReady` 已合并 ENOMEDIUM/ENXIO/ENODEV/ENOENT，无法再区分
        // 「无介质」与「节点消失」；报「未就绪」比误报非法盘符更安全。
        SgIoError::NotReady => ERROR_NOT_READY,
        SgIoError::Io(error) => linux_errno_to_win32(error.raw_os_error()),
    };
    Win32Error {
        code,
        operation: "SG_IO",
    }
}

/// Linux：SCSI CHECK CONDITION / host / driver 错误 → Win32 风格错误。
#[cfg(target_os = "linux")]
fn linux_sg_status_to_win32(outcome: &crate::linux_hw::SgIoOutcome) -> Win32Error {
    use crate::linux_hw::{
        DID_BAD_TARGET, DID_BUS_BUSY, DID_NO_CONNECT, DID_OK, DRIVER_OK, DRIVER_SENSE,
    };

    let code = if outcome.is_medium_not_present() {
        // 明确的 MEDIUM NOT PRESENT 是「无介质」，不是泛化的未就绪。
        ERROR_NO_MEDIA_IN_DRIVE
    } else if outcome.host_status != DID_OK
        || (outcome.driver_status & !DRIVER_SENSE) != DRIVER_OK
    {
        if outcome.is_timeout() {
            ERROR_IO_DEVICE
        } else if matches!(outcome.host_status, DID_NO_CONNECT | DID_BAD_TARGET) {
            ERROR_NOT_READY
        } else if outcome.host_status == DID_BUS_BUSY {
            ERROR_SHARING_VIOLATION
        } else {
            ERROR_IO_DEVICE
        }
    } else {
        match outcome.sense_key() {
            // NOT READY
            Some(0x02) => ERROR_NOT_READY,
            // ILLEGAL REQUEST（USB 桥不支持该 TOC 格式）
            Some(0x05) => ERROR_INVALID_FUNCTION,
            // UNIT ATTENTION（换盘）
            Some(0x06) => ERROR_MEDIA_CHANGED,
            // MEDIUM ERROR / HARDWARE ERROR
            Some(0x03 | 0x04) => ERROR_IO_DEVICE,
            _ => ERROR_IO_DEVICE,
        }
    };
    Win32Error {
        code,
        operation: "SG_IO",
    }
}

/// Linux：SCSI `READ TOC/PMA/ATIP (0x43)` CDB。
///
/// MMC-3 Table 429：CDB 字节 1 的 bit1（`0x02`）是 TIME（MSF）位，只在 Format
/// 0/1 有意义；Format 2（Full TOC）与 5（CD-TEXT）该位保留为 0。字节 2 = Format；
/// 字节 6 = Starting Track / Session Number；字节 7/8 = 分配长度（大端）。
#[cfg(target_os = "linux")]
fn linux_read_toc_cdb(format: u8, session: u8, output_size: usize, msf: bool) -> [u8; 10] {
    let allocation = u16::try_from(output_size).unwrap_or(u16::MAX);
    let [high, low] = allocation.to_be_bytes();
    let format = format & 0x0F;
    [
        0x43,
        if msf && format <= TOC_FORMAT_SESSION {
            0x02
        } else {
            0x00
        },
        format,
        0x00,
        0x00,
        0x00,
        session,
        high,
        low,
        0x00,
    ]
}

/// Linux：通过 SG_IO 读取一段 SCSI DATA-IN 数据。
#[cfg(target_os = "linux")]
fn linux_sg_read(
    handle: &crate::linux_hw::SrHandle,
    cdb: &[u8],
    output_size: usize,
) -> Result<Vec<u8>, Win32Error> {
    if output_size == 0 {
        return Err(Win32Error {
            code: ERROR_INVALID_PARAMETER,
            operation: "SG_IO(输出长度 0)",
        });
    }
    let mut data = vec![0u8; output_size];
    let outcome = crate::linux_hw::execute_sg_io_on_fd(
        handle.as_raw_fd(),
        cdb,
        crate::linux_hw::SgDirection::FromDevice,
        &mut data,
        LINUX_SG_TIMEOUT_MS,
    )
    .map_err(linux_sg_error_to_win32)?;
    if !outcome.is_success() {
        return Err(linux_sg_status_to_win32(&outcome));
    }
    // 部分 USB 桥不填 resid（transferred=0）：这种情况下返回完整缓冲，让上层按
    // 响应内部声明的 Length 判界；真正的错误会以 CHECK CONDITION 上报。
    let length = if outcome.transferred == 0 {
        data.len()
    } else {
        outcome.transferred.min(data.len())
    };
    data.truncate(length);
    Ok(data)
}

/// Linux：内核 TOC 的 LBA → `CDROM_TOC.Address[4]`。
///
/// - `msf = false`：大端 LBA（`READ_TOC_EX Format 0` 的 `Msf=0` 口径）；
/// - `msf = true`：传统 `IOCTL_CDROM_READ_TOC` 的 `[0, M, S, F]`，并加回
///   2 秒 lead-in（绝对 MSF；LBA 0 = `00:02:00`）。
#[cfg(target_os = "linux")]
fn linux_toc_descriptor_address(lba: u32, msf: bool) -> [u8; 4] {
    if !msf {
        return lba.to_be_bytes();
    }
    let absolute = lba.saturating_add(MSF_LBA_ORIGIN_FRAMES);
    let minutes = u8::try_from(absolute / (60 * 75)).unwrap_or(u8::MAX);
    let seconds = ((absolute / 75) % 60) as u8;
    let frames = (absolute % 75) as u8;
    [0, minutes, seconds, frames]
}

/// Linux：`LinuxCdToc` → Windows `CDROM_TOC` 字节（纯函数，供单测）。
///
/// 内核 `cdrom_tocentry` 的 CONTROL 位（PRE/DCP/4CH/Data）必须完整写入
/// `ADR/CONTROL` 字节的低 4 位，不能只保留数据轨标志。
#[cfg(target_os = "linux")]
fn linux_toc_response_bytes(toc: &crate::linux_hw::LinuxCdToc, msf: bool) -> Vec<u8> {
    let mut descriptors: Vec<u8> = Vec::new();
    for entry in &toc.entries {
        let mut descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
        descriptor[1] = ((entry.adr & 0x0F) << 4) | (entry.control & 0x0F);
        descriptor[2] = entry.number;
        descriptor[4..8].copy_from_slice(&linux_toc_descriptor_address(entry.lba, msf));
        descriptors.extend_from_slice(&descriptor);
    }
    if let Some(leadout_lba) = toc.leadout_lba {
        let mut descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
        // ADR=1 + CONTROL=0（音频）；上层只读取 lead-out 的地址。
        descriptor[1] = 0x10;
        descriptor[2] = LEADOUT_TRACK_NUMBER;
        descriptor[4..8].copy_from_slice(&linux_toc_descriptor_address(leadout_lba, msf));
        descriptors.extend_from_slice(&descriptor);
    }
    let body_length = descriptors.len() + 2;
    let declared = u16::try_from(body_length).unwrap_or(u16::MAX);
    let mut output = Vec::with_capacity(2 + body_length);
    output.extend_from_slice(&declared.to_be_bytes());
    output.push(toc.first_track);
    output.push(if toc.entries.is_empty() {
        0
    } else {
        toc.last_track
    });
    output.extend_from_slice(&descriptors);
    output
}

/// Linux：内核 `CDROMREADTOCHDR/ENTRY` 回退 → `CDROM_TOC` 字节（Windows 结构）。
#[cfg(target_os = "linux")]
fn linux_read_toc_fallback(
    handle: &crate::linux_hw::SrHandle,
    output_size: usize,
    msf: bool,
) -> Result<Vec<u8>, Win32Error> {
    let toc = crate::linux_hw::read_cd_toc(handle.path())
        .map_err(|error| linux_io_error_to_win32(&error))?;
    let mut output = linux_toc_response_bytes(&toc, msf);
    if output_size > 0 {
        output.truncate(output_size);
    }
    Ok(output)
}

/// Linux：`STORAGE_DEVICE_DESCRIPTOR` 由 INQUIRY 响应合成（与 `ntddstor.h` 同布局）。
#[cfg(target_os = "linux")]
fn linux_storage_device_descriptor(
    handle: &crate::linux_hw::SrHandle,
    output_size: usize,
) -> Result<Vec<u8>, Win32Error> {
    // 先尝试标准 INQUIRY（96 字节足够 vendor/model/revision）。
    if let Ok(mut inquiry) = linux_sg_read(handle, &[0x12, 0x00, 0x00, 0x00, 96, 0x00], 96) {
        inquiry.resize(96, 0);
        let vendor = ascii_prefix(&inquiry[8..16]);
        let product = ascii_prefix(&inquiry[16..32]);
        let revision = ascii_prefix(&inquiry[32..36]);
        let device_type = inquiry[0] & 0x1F;
        if !vendor.is_empty() || !product.is_empty() {
            let descriptor =
                linux_build_storage_descriptor(device_type, &vendor, &product, &revision);
            return Ok(truncate_descriptor(descriptor, output_size));
        }
    }

    // 回退 sysfs 身份（部分 USB 桥拒绝 INQUIRY，但 sysfs 仍有 vendor/model/rev）。
    let Some(sr_index) = crate::linux_hw::sr_index_from_device_path(handle.path()) else {
        return Err(Win32Error {
            code: ERROR_IO_DEVICE,
            operation: "INQUIRY(无法从设备路径解析 srN)",
        });
    };
    let Some(identity) = crate::linux_hw::read_sysfs_identity(sr_index) else {
        return Err(Win32Error {
            code: ERROR_IO_DEVICE,
            operation: "INQUIRY/sysfs 光驱身份",
        });
    };
    let descriptor = linux_build_storage_descriptor(
        SCSI_PERIPHERAL_CDROM,
        &identity.vendor,
        &identity.model,
        &identity.revision,
    );
    Ok(truncate_descriptor(descriptor, output_size))
}

/// 截断到调用方请求的输出缓冲（`DeviceIoControl` 语义）。
#[cfg(target_os = "linux")]
fn truncate_descriptor(mut descriptor: Vec<u8>, output_size: usize) -> Vec<u8> {
    if output_size > 0 {
        descriptor.truncate(output_size);
    }
    descriptor
}

/// 合成 `STORAGE_DEVICE_DESCRIPTOR`（小端；字符串区紧随 36 字节头）。
#[cfg(target_os = "linux")]
fn linux_build_storage_descriptor(
    device_type: u8,
    vendor: &str,
    product: &str,
    revision: &str,
) -> Vec<u8> {
    const HEADER: usize = STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES;
    let mut strings: Vec<u8> = Vec::new();
    let mut push = |value: &str| -> u32 {
        if value.is_empty() {
            0
        } else {
            let offset = u32::try_from(HEADER + strings.len()).unwrap_or(0);
            strings.extend_from_slice(value.as_bytes());
            strings.push(0);
            offset
        }
    };
    let vendor_offset = push(vendor);
    let product_offset = push(product);
    let revision_offset = push(revision);
    drop(push);
    let size = u32::try_from(HEADER + strings.len()).unwrap_or(u32::MAX);

    let mut descriptor = vec![0u8; HEADER];
    descriptor[0..4].copy_from_slice(&1u32.to_le_bytes()); // Version
    descriptor[4..8].copy_from_slice(&size.to_le_bytes()); // Size
    descriptor[8] = device_type & 0x1F;
    descriptor[9] = 0; // DeviceTypeModifier
    descriptor[10] = 1; // RemovableMedia
    descriptor[11] = 1; // CommandQueueing
    descriptor[12..16].copy_from_slice(&vendor_offset.to_le_bytes());
    descriptor[16..20].copy_from_slice(&product_offset.to_le_bytes());
    descriptor[20..24].copy_from_slice(&revision_offset.to_le_bytes());
    descriptor[24..28].copy_from_slice(&0u32.to_le_bytes()); // SerialNumberOffset
    descriptor[28..32].copy_from_slice(&0u32.to_le_bytes()); // BusType
    descriptor[32..36].copy_from_slice(&0u32.to_le_bytes()); // RawPropertiesLength
    descriptor.extend_from_slice(&strings);
    descriptor
}

/// Linux：CDROM IOCTL → SCSI/内核实现。
#[cfg(target_os = "linux")]
fn linux_device_io_control(
    handle: &crate::linux_hw::SrHandle,
    code: u32,
    input: &[u8],
    output_size: usize,
) -> Result<Vec<u8>, Win32Error> {
    match code {
        IOCTL_CDROM_READ_TOC_EX => {
            if input.len() < 4 {
                return Err(Win32Error {
                    code: ERROR_INVALID_PARAMETER,
                    operation: "READ_TOC_EX(输入缓冲少于 4 字节)",
                });
            }
            let format = input[0] & 0x0F;
            // C7：bit7 = Msf。Windows 对 Format 2/5 强制 Msf=1；Linux 翻译
            // SCSI 0x43 CDB 时只有 Format 0/1 才允许置 CDB[1] 的 TIME 位。
            let msf = (input[0] & 0x80) != 0;
            let session = input[1];
            let cdb = linux_read_toc_cdb(format, session, output_size, msf);
            match linux_sg_read(handle, &cdb, output_size) {
                Ok(bytes) => Ok(bytes),
                // 仅 Format 0 有内核 CDROM 回退；Full TOC/CD-TEXT 不支持时由上层作为
                // 非致命诊断跳过（不会误报盘片类型）。
                Err(error)
                    if format == TOC_FORMAT_STANDARD
                        && matches!(error.code, ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) =>
                {
                    linux_read_toc_fallback(handle, output_size, msf)
                }
                Err(error) => Err(error),
            }
        }
        IOCTL_CDROM_READ_TOC => {
            // C8：传统 IOCTL 的 `Address[4]` 恒为二进制 MSF（`[0, M, S, F]`，
            // LBA 0 = 00:02:00）；SG_IO 请求 MSF、内核回退也编码 MSF。
            let cdb = linux_read_toc_cdb(TOC_FORMAT_STANDARD, 0, output_size, true);
            match linux_sg_read(handle, &cdb, output_size) {
                Ok(bytes) => Ok(bytes),
                Err(error)
                    if matches!(error.code, ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) =>
                {
                    linux_read_toc_fallback(handle, output_size, true)
                }
                Err(error) => Err(error),
            }
        }
        IOCTL_STORAGE_QUERY_PROPERTY => {
            if input.len() < 4
                || u32::from_le_bytes([input[0], input[1], input[2], input[3]])
                    != STORAGE_DEVICE_PROPERTY
            {
                return Err(Win32Error {
                    code: ERROR_INVALID_PARAMETER,
                    operation: "IOCTL_STORAGE_QUERY_PROPERTY(只支持 StorageDeviceProperty)",
                });
            }
            linux_storage_device_descriptor(handle, output_size)
        }
        _ => Err(Win32Error {
            code: ERROR_INVALID_FUNCTION,
            operation: "Linux CDROM ioctl(未知控制码)",
        }),
    }
}

// ─── 底层字节工具 ──────────────────────────────────────────────────────────

/// 二进制 `MM:SS:FF` → 帧数（Full TOC Format 2 的 MSF 字段是二进制，不是 BCD）。
fn decode_binary_msf(bytes: [u8; 3]) -> Result<u32, ProbeError> {
    let minutes = bytes[0] as u32;
    let seconds = bytes[1] as u32;
    let frames = bytes[2] as u32;
    if seconds >= 60 || frames >= 75 {
        return Err(ProbeError::new(
            ProbeErrorKind::MalformedResponse,
            format!(
                "Full TOC 的二进制 MSF 越界：{minutes:02}:{seconds:02}:{frames:02}（SS<60、FF<75）"
            ),
        ));
    }
    minutes
        .checked_mul(60 * 75)
        .and_then(|value| value.checked_add(seconds * 75 + frames))
        .ok_or_else(|| {
            ProbeError::new(
                ProbeErrorKind::MalformedResponse,
                "Full TOC 的 MSF 超出 u32 帧数范围",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    // ─── 夹具构造（纯字节，不访问设备）──────────────────────────────

    /// 构造 Format 0 响应：`tracks` = (轨号, LBA, 是否数据轨)，`leadout` = lead-out LBA。
    fn standard_toc_bytes(tracks: &[(u8, u32, bool)], leadout: u32) -> Vec<u8> {
        let mut descriptors = Vec::new();
        for (number, lba, is_data) in tracks {
            let control = if *is_data { 0x04 } else { 0x00 };
            let mut descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
            descriptor[1] = 0x10 | control; // ADR=1（CD-DA 位置信息）
            descriptor[2] = *number;
            descriptor[4..8].copy_from_slice(&lba.to_be_bytes());
            descriptors.extend_from_slice(&descriptor);
        }
        let mut leadout_descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
        leadout_descriptor[1] = 0x14; // ADR=1 + 数据轨位
        leadout_descriptor[2] = LEADOUT_TRACK_NUMBER;
        leadout_descriptor[4..8].copy_from_slice(&leadout.to_be_bytes());
        descriptors.extend_from_slice(&leadout_descriptor);

        let declared = (2 + descriptors.len()) as u16;
        let first = tracks.first().map(|(number, _, _)| *number).unwrap_or(1);
        let last = tracks.last().map(|(number, _, _)| *number).unwrap_or(1);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&declared.to_be_bytes());
        bytes.push(first);
        bytes.push(last);
        bytes.extend_from_slice(&descriptors);
        bytes
    }

    /// 构造传统 `IOCTL_CDROM_READ_TOC` 响应：`Address[4]` = `[0, M, S, F]`
    /// 二进制 MSF（绝对 MSF；LBA 0 = 00:02:00，即 LBA + 150 帧）。
    fn standard_toc_msf_bytes(tracks: &[(u8, u32, bool)], leadout: u32) -> Vec<u8> {
        let address = |lba: u32| -> [u8; 4] {
            let absolute = lba.saturating_add(MSF_LBA_ORIGIN_FRAMES);
            [
                0,
                (absolute / (60 * 75)) as u8,
                ((absolute / 75) % 60) as u8,
                (absolute % 75) as u8,
            ]
        };
        let mut descriptors = Vec::new();
        for (number, lba, is_data) in tracks {
            let control = if *is_data { 0x04 } else { 0x00 };
            let mut descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
            descriptor[1] = 0x10 | control; // ADR=1（CD-DA 位置信息）
            descriptor[2] = *number;
            descriptor[4..8].copy_from_slice(&address(*lba));
            descriptors.extend_from_slice(&descriptor);
        }
        let mut leadout_descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
        leadout_descriptor[1] = 0x14; // ADR=1 + 数据轨位
        leadout_descriptor[2] = LEADOUT_TRACK_NUMBER;
        leadout_descriptor[4..8].copy_from_slice(&address(leadout));
        descriptors.extend_from_slice(&leadout_descriptor);
        let declared = (2 + descriptors.len()) as u16;
        let first = tracks.first().map(|(number, _, _)| *number).unwrap_or(1);
        let last = tracks.last().map(|(number, _, _)| *number).unwrap_or(1);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&declared.to_be_bytes());
        bytes.push(first);
        bytes.push(last);
        bytes.extend_from_slice(&descriptors);
        bytes
    }

    /// 构造带自定义 CONTROL 的 Format 0 响应（`tracks` = (轨号, LBA, control)）。
    fn standard_toc_control_bytes(tracks: &[(u8, u32, u8)], leadout: u32) -> Vec<u8> {
        let mut descriptors = Vec::new();
        for (number, lba, control) in tracks {
            let mut descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
            descriptor[1] = 0x10 | (control & 0x0F); // ADR=1
            descriptor[2] = *number;
            descriptor[4..8].copy_from_slice(&lba.to_be_bytes());
            descriptors.extend_from_slice(&descriptor);
        }
        let mut leadout_descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
        leadout_descriptor[1] = 0x14;
        leadout_descriptor[2] = LEADOUT_TRACK_NUMBER;
        leadout_descriptor[4..8].copy_from_slice(&leadout.to_be_bytes());
        descriptors.extend_from_slice(&leadout_descriptor);
        let declared = (2 + descriptors.len()) as u16;
        let first = tracks.first().map(|(number, _, _)| *number).unwrap_or(1);
        let last = tracks.last().map(|(number, _, _)| *number).unwrap_or(1);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&declared.to_be_bytes());
        bytes.push(first);
        bytes.push(last);
        bytes.extend_from_slice(&descriptors);
        bytes
    }

    #[derive(Clone, Copy)]
    enum MsfConvention {
        /// 绝对 MSF（帧数 + 150）。
        Absolute,
        /// 程序区相对（帧数本身）。
        ProgramRelative,
    }

    /// Full TOC 的一轨规格（**不含 INDEX 00**：Lead-in TOC 没有该信息）。
    #[derive(Clone, Copy)]
    struct FullTrackSpec {
        number: u8,
        index01_lba: u32,
        is_data: bool,
    }

    /// 帧数 → 二进制 `MM:SS:FF` 三字节（Format 2 的 MSF 字段是二进制，不是 BCD）。
    fn msf_bytes(frames: u32) -> [u8; 3] {
        let minutes = frames / (60 * 75);
        let seconds = (frames / 75) % 60;
        let frame = frames % 75;
        [minutes as u8, seconds as u8, frame as u8]
    }

    /// 构造 Full TOC 响应（单/多 session；A0/A1 首末轨号在 `Msf` 首字节、二进制）。
    ///
    /// 轨道描述符的 `MsfExtra`（Lead-in ATIME）故意填**非零**合法二进制值：
    /// 解析器必须忽略它（既不能当 INDEX 00，也不能按 BCD 校验失败）。
    fn full_toc_bytes(
        sessions: &[(u8, Vec<FullTrackSpec>)],
        leadouts: &[(u8, u32)],
        convention: MsfConvention,
    ) -> Vec<u8> {
        let origin = match convention {
            MsfConvention::Absolute => MSF_LBA_ORIGIN_FRAMES,
            MsfConvention::ProgramRelative => 0,
        };
        let zero = [0u8; 3];
        // Lead-in Q 子通道 ATIME（真实盘常为非零时间）：12:34:05。
        let atime = [12u8, 34u8, 5u8];
        let mut descriptors: Vec<[u8; FULL_TOC_DESCRIPTOR_BYTES]> = Vec::new();
        for (session, tracks) in sessions {
            let first = tracks.first().map(|track| track.number).unwrap_or(1);
            let last = tracks.last().map(|track| track.number).unwrap_or(1);
            let push = |descriptors: &mut Vec<[u8; FULL_TOC_DESCRIPTOR_BYTES]>,
                        control: u8,
                        tno: u8,
                        point: u8,
                        extra: [u8; 3],
                        msf: [u8; 3]| {
                let mut descriptor = [0u8; FULL_TOC_DESCRIPTOR_BYTES];
                descriptor[0] = *session;
                descriptor[1] = 0x10 | control;
                descriptor[2] = tno;
                descriptor[3] = point;
                descriptor[4..7].copy_from_slice(&extra);
                descriptor[8..11].copy_from_slice(&msf);
                descriptors.push(descriptor);
            };
            // A0/A1：首/末轨号在 `Msf` 首字节（二进制）。
            push(
                &mut descriptors,
                0x00,
                0x00,
                POINT_FIRST_TRACK,
                zero,
                [first, 0, 0],
            );
            push(
                &mut descriptors,
                0x00,
                0x00,
                POINT_LAST_TRACK,
                zero,
                [last, 0, 0],
            );
            let leadout = leadouts
                .iter()
                .find(|(number, _)| number == session)
                .map(|(_, lba)| *lba)
                .unwrap_or(0);
            push(
                &mut descriptors,
                0x00,
                0x00,
                POINT_LEADOUT,
                zero,
                msf_bytes(leadout + origin),
            );
            for track in tracks {
                let control = if track.is_data { 0x04 } else { 0x00 };
                push(
                    &mut descriptors,
                    control,
                    track.number,
                    track.number,
                    atime,
                    msf_bytes(track.index01_lba + origin),
                );
            }
        }
        let mut body = Vec::new();
        for descriptor in &descriptors {
            body.extend_from_slice(descriptor);
        }
        let declared = (2 + body.len()) as u16;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&declared.to_be_bytes());
        bytes.push(sessions.first().map(|(number, _)| *number).unwrap_or(1));
        bytes.push(sessions.last().map(|(number, _)| *number).unwrap_or(1));
        bytes.extend_from_slice(&body);
        bytes
    }

    /// 构造 `STORAGE_DEVICE_DESCRIPTOR` 响应。
    fn storage_descriptor_bytes(
        vendor: &str,
        product: &str,
        revision: &str,
        serial: Option<&str>,
        bus_type: u32,
        device_type: u8,
    ) -> Vec<u8> {
        let strings_start = STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES;
        let mut strings = Vec::new();
        let mut offsets = [0u32; 4];
        for (index, text) in [Some(vendor), Some(product), Some(revision), serial]
            .into_iter()
            .enumerate()
        {
            if let Some(text) = text {
                offsets[index] = (strings_start + strings.len()) as u32;
                strings.extend_from_slice(text.as_bytes());
                strings.push(0);
            }
        }
        let size = strings_start + strings.len();
        let mut bytes = vec![0u8; size];
        bytes[0..4].copy_from_slice(&1u32.to_le_bytes()); // Version
        bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        bytes[8] = device_type;
        bytes[12..16].copy_from_slice(&offsets[0].to_le_bytes());
        bytes[16..20].copy_from_slice(&offsets[1].to_le_bytes());
        bytes[20..24].copy_from_slice(&offsets[2].to_le_bytes());
        bytes[24..28].copy_from_slice(&offsets[3].to_le_bytes());
        bytes[28..32].copy_from_slice(&bus_type.to_le_bytes());
        bytes[32..36].copy_from_slice(&(strings.len() as u32).to_le_bytes());
        bytes[strings_start..].copy_from_slice(&strings);
        bytes
    }

    /// 构造 CD-TEXT 响应：`packs` = (pack_type, track, sequence, payload)，
    /// `track`/`sequence` 均为**二进制**（不是 BCD）。
    fn cd_text_bytes(packs: &[(u8, u8, u8, Vec<u8>)], unicode: bool, block: u8) -> Vec<u8> {
        let mut descriptors = Vec::new();
        for (pack_type, track, sequence, payload) in packs {
            let mut descriptor = [0u8; CD_TEXT_PACK_BYTES];
            descriptor[0] = *pack_type;
            // TrackNumber 二进制（bit7 = ExtensionFlag，0 = 普通文本 pack）。
            descriptor[1] = track & 0x7F;
            descriptor[2] = *sequence;
            descriptor[3] = (block << 4) | if unicode { 0x80 } else { 0x00 };
            let copy = payload.len().min(12);
            descriptor[4..4 + copy].copy_from_slice(&payload[..copy]);
            descriptors.extend_from_slice(&descriptor);
        }
        let declared = (2 + descriptors.len()) as u16;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&declared.to_be_bytes());
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&descriptors);
        bytes
    }

    /// 构造 CD-TEXT 响应并**逐 pack** 指定 Unicode 位（混合编码盘：0x80 标题为
    /// UTF-16BE、0x8E UPC/ISRC 为单字节 ASCII）。`packs` 与 `unicode_flags` 等长。
    fn cd_text_bytes_per_pack_unicode(
        packs: &[(u8, u8, u8, Vec<u8>)],
        unicode_flags: &[bool],
        block: u8,
    ) -> Vec<u8> {
        assert_eq!(
            packs.len(),
            unicode_flags.len(),
            "每个 pack 一个 Unicode 位"
        );
        let mut bytes = cd_text_bytes(packs, false, block);
        for (index, unicode) in unicode_flags.iter().enumerate() {
            if *unicode {
                let flags_offset = TOC_HEADER_BYTES + index * CD_TEXT_PACK_BYTES + 3;
                bytes[flags_offset] |= 0x80;
            }
        }
        bytes
    }

    /// NUL 分隔文本流（首串 = 专辑，其后 = track 1..N；Unicode 用 UTF-16BE + 双字节 NUL）。
    fn cd_text_stream(segments: &[&str], unicode: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        for segment in segments {
            if unicode {
                for unit in segment.encode_utf16() {
                    bytes.extend_from_slice(&unit.to_be_bytes());
                }
                bytes.extend_from_slice(&[0, 0]);
            } else {
                // ISO-8859-1：每个字符必须是单字节（不能把 UTF-8 字节流塞进来）。
                for character in segment.chars() {
                    bytes.push(u8::try_from(u32::from(character)).unwrap_or(b'?'));
                }
                bytes.push(0);
            }
        }
        bytes
    }

    /// 把文本流按 12 字节装进 pack（`sequence` 从 `start_sequence` 递增）。
    fn cd_text_stream_packs(
        pack_type: u8,
        stream: &[u8],
        start_sequence: u8,
        track: u8,
    ) -> Vec<(u8, u8, u8, Vec<u8>)> {
        stream
            .chunks(12)
            .enumerate()
            .map(|(index, chunk)| {
                (
                    pack_type,
                    track,
                    start_sequence.wrapping_add(index as u8),
                    chunk.to_vec(),
                )
            })
            .collect()
    }

    /// 标准 happy 夹具的 Format 0 字节（3 轨 + HTOA + leadout 90000）。
    fn standard_fixture_bytes() -> Vec<u8> {
        standard_toc_bytes(
            &[(1, 15_220, false), (2, 34_869, false), (3, 60_000, false)],
            90_000,
        )
    }

    fn standard_fixture() -> StandardTocData {
        parse_standard_toc_response(&standard_fixture_bytes()).unwrap()
    }

    /// happy 夹具的 Full TOC（session 1、3 轨；Lead-in TOC 无 INDEX 00）。
    fn full_fixture_bytes(convention: MsfConvention) -> Vec<u8> {
        full_toc_bytes(
            &[(
                1,
                vec![
                    FullTrackSpec {
                        number: 1,
                        index01_lba: 15_220,
                        is_data: false,
                    },
                    FullTrackSpec {
                        number: 2,
                        index01_lba: 34_869,
                        is_data: false,
                    },
                    FullTrackSpec {
                        number: 3,
                        index01_lba: 60_000,
                        is_data: false,
                    },
                ],
            )],
            &[(1, 90_000)],
            convention,
        )
    }

    fn full_fixture(convention: MsfConvention) -> FullTocData {
        parse_full_toc_response(&full_fixture_bytes(convention)).unwrap()
    }

    /// `CDROM_TOC_SESSION_DATA` 头（长度 + 首/末完整 session；无描述符）。
    fn session_info_bytes(first: u8, last: u8) -> Vec<u8> {
        // declared = FirstCompleteSession/LastCompleteSession 共 2 字节（+ 描述符 0）。
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&2u16.to_be_bytes());
        bytes.push(first);
        bytes.push(last);
        bytes
    }

    fn identity_fixture() -> Vec<u8> {
        storage_descriptor_bytes(
            "PIONEER ",
            "BD-RW   BDR-UD04",
            "1.00",
            Some("SER123"),
            7, // USB
            0x05,
        )
    }

    fn cd_text_fixture() -> Vec<u8> {
        // Unicode 文本流：专辑标题 5 个 UTF-16 码元（10 字节）+ NUL，track 1 标题
        // 紧随其后（同一流里跨 pack 紧凑拼接，覆盖「跨轨共享 pack」）。
        let title_stream = cd_text_stream(&["久保田利伸", "Track One"], true);
        let performer_stream = cd_text_stream(&["期間生産限定盤", "久保田利伸"], true);
        // sequence 从 10/20 开始：集中覆盖「二进制 SequenceNumber >= 10」
        // （旧代码按 BCD 解析会把 0x0A 当非法值丢弃 pack）。
        let mut packs = cd_text_stream_packs(0x80, &title_stream, 10, 0);
        packs.extend(cd_text_stream_packs(0x81, &performer_stream, 20, 0));
        cd_text_bytes(&packs, true, 0)
    }

    // ─── Mock 传输层（脚本化 IOCTL，按 Format 区分 READ_TOC_EX）────────

    #[derive(Clone)]
    struct MockResponses {
        standard: Result<Vec<u8>, Win32Error>,
        legacy: Result<Vec<u8>, Win32Error>,
        session: Result<Vec<u8>, Win32Error>,
        full: Result<Vec<u8>, Win32Error>,
        cd_text: Result<Vec<u8>, Win32Error>,
        storage: Result<Vec<u8>, Win32Error>,
    }

    impl Default for MockResponses {
        fn default() -> Self {
            let unavailable = || -> Result<Vec<u8>, Win32Error> {
                Err(Win32Error {
                    code: ERROR_INVALID_FUNCTION,
                    operation: "mock",
                })
            };
            Self {
                standard: unavailable(),
                legacy: unavailable(),
                session: unavailable(),
                full: unavailable(),
                cd_text: unavailable(),
                storage: unavailable(),
            }
        }
    }

    #[derive(Clone)]
    struct MockDevice {
        responses: MockResponses,
        path: String,
        formats: Arc<Mutex<Vec<u8>>>,
        ioctl_codes: Arc<Mutex<Vec<u32>>>,
    }

    impl CdromIoctl for MockDevice {
        fn device_path(&self) -> &str {
            &self.path
        }

        fn ioctl(
            &mut self,
            code: u32,
            input: &[u8],
            _output_size: usize,
        ) -> Result<Vec<u8>, Win32Error> {
            self.ioctl_codes.lock().unwrap().push(code);
            match code {
                IOCTL_CDROM_READ_TOC_EX => {
                    let format = input.first().copied().unwrap_or(0) & 0x0F;
                    self.formats.lock().unwrap().push(format);
                    match format {
                        TOC_FORMAT_STANDARD => self.responses.standard.clone(),
                        TOC_FORMAT_SESSION => self.responses.session.clone(),
                        TOC_FORMAT_FULL => self.responses.full.clone(),
                        TOC_FORMAT_CD_TEXT => self.responses.cd_text.clone(),
                        _ => Err(Win32Error {
                            code: ERROR_INVALID_PARAMETER,
                            operation: "mock",
                        }),
                    }
                }
                IOCTL_CDROM_READ_TOC => self.responses.legacy.clone(),
                IOCTL_STORAGE_QUERY_PROPERTY => self.responses.storage.clone(),
                _ => Err(Win32Error {
                    code: ERROR_INVALID_FUNCTION,
                    operation: "mock",
                }),
            }
        }
    }

    /// 直接构造一个只读 TOC 回退链用的 Mock 设备（不经过工厂，便于逐级断言）。
    fn mock_toc_device(responses: MockResponses) -> MockDevice {
        MockDevice {
            responses,
            path: r"\\.\G:".to_string(),
            formats: Arc::new(Mutex::new(Vec::new())),
            ioctl_codes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    struct FormatAwareMockFactory {
        responses: MockResponses,
        open_error: Option<ProbeError>,
        opened: Arc<Mutex<Vec<char>>>,
        formats: Arc<Mutex<Vec<u8>>>,
        ioctl_codes: Arc<Mutex<Vec<u32>>>,
    }

    impl FormatAwareMockFactory {
        fn new() -> Self {
            Self {
                responses: MockResponses::default(),
                open_error: None,
                opened: Arc::new(Mutex::new(Vec::new())),
                formats: Arc::new(Mutex::new(Vec::new())),
                ioctl_codes: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_standard(mut self, response: Result<Vec<u8>, Win32Error>) -> Self {
            self.responses.standard = response;
            self
        }

        fn with_legacy(mut self, response: Result<Vec<u8>, Win32Error>) -> Self {
            self.responses.legacy = response;
            self
        }

        fn with_session(mut self, response: Result<Vec<u8>, Win32Error>) -> Self {
            self.responses.session = response;
            self
        }

        fn with_full(mut self, response: Result<Vec<u8>, Win32Error>) -> Self {
            self.responses.full = response;
            self
        }

        fn with_cd_text(mut self, response: Result<Vec<u8>, Win32Error>) -> Self {
            self.responses.cd_text = response;
            self
        }

        fn with_storage(mut self, response: Result<Vec<u8>, Win32Error>) -> Self {
            self.responses.storage = response;
            self
        }

        fn with_open_error(mut self, error: ProbeError) -> Self {
            self.open_error = Some(error);
            self
        }

        fn opened_letters(&self) -> Vec<char> {
            self.opened.lock().unwrap().clone()
        }

        fn read_toc_formats(&self) -> Vec<u8> {
            self.formats.lock().unwrap().clone()
        }

        fn ioctl_codes(&self) -> Vec<u32> {
            self.ioctl_codes.lock().unwrap().clone()
        }
    }

    impl CdromIoctlFactory for FormatAwareMockFactory {
        fn open(&self, drive_letter: char) -> Result<Box<dyn CdromIoctl>, ProbeError> {
            self.opened.lock().unwrap().push(drive_letter);
            if let Some(error) = &self.open_error {
                return Err(error.clone());
            }
            Ok(Box::new(MockDevice {
                responses: self.responses.clone(),
                path: device_path(drive_letter).unwrap_or_default(),
                formats: self.formats.clone(),
                ioctl_codes: self.ioctl_codes.clone(),
            }))
        }
    }

    fn happy_factory() -> FormatAwareMockFactory {
        FormatAwareMockFactory::new()
            .with_standard(Ok(standard_fixture_bytes()))
            .with_full(Ok(full_fixture_bytes(MsfConvention::Absolute)))
            .with_cd_text(Ok(cd_text_fixture()))
            .with_storage(Ok(identity_fixture()))
    }

    // ─── 常量 / 盘符 ────────────────────────────────────────────────

    #[test]
    fn constants_match_windows_sdk() {
        assert_eq!(IOCTL_CDROM_READ_TOC_EX, 0x0002_4054);
        assert_eq!(IOCTL_STORAGE_QUERY_PROPERTY, 0x002D_1400);
        assert_eq!(
            ctl_code(
                FILE_DEVICE_CD_ROM,
                IOCTL_FUNCTION_READ_TOC_EX,
                METHOD_BUFFERED,
                FILE_READ_ACCESS
            ),
            0x24054
        );
        assert_eq!(TOC_FORMAT_STANDARD, 0);
        assert_eq!(TOC_FORMAT_FULL, 2);
        assert_eq!(TOC_FORMAT_CD_TEXT, 5);
        assert_eq!(LEADOUT_TRACK_NUMBER, 0xAA);
        // READ_TOC_EX 输入：4 字节；Msf 是 byte0 的 bit7（0x80）。
        let input = read_toc_ex_input(TOC_FORMAT_STANDARD, 0, false);
        assert_eq!(input.len(), 4);
        assert_eq!(input, [0x00, 0x00, 0x00, 0x00]);
        // Windows cdrom.sys 要求 Full TOC(0x02)/CD-TEXT(0x05) 必须 Msf=1，
        // 否则真实光驱返回 ERROR_INVALID_PARAMETER(87)。
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_FULL, 0, true),
            [0x82, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_CD_TEXT, 0, true),
            [0x85, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_STANDARD, 0, true),
            [0x80, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_SESSION, 0, true),
            [0x81, 0x00, 0x00, 0x00]
        );
        // Standard/Session 默认 Msf=0（返回 LBA）：0x00 / 0x01。
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_SESSION, 0, false),
            [0x01, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_FULL, 0, false),
            [0x02, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_STANDARD, 3, false),
            [0x00, 0x03, 0x00, 0x00]
        );
        assert_eq!(
            read_toc_ex_input(TOC_FORMAT_CD_TEXT, 3, true),
            [0x85, 0x03, 0x00, 0x00]
        );
        // Win32 错误码必须与 winerror.h 一致（1001 是 ERROR_STACK_OVERFLOW）。
        assert_eq!(ERROR_UNRECOGNIZED_VOLUME, 1005);
        assert_eq!(ERROR_INSUFFICIENT_BUFFER, 122);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn device_path_validation() {
        assert_eq!(device_path('f').as_deref(), Some("\\\\.\\F:"));
        assert_eq!(device_path('E').as_deref(), Some("\\\\.\\E:"));
        assert_eq!(device_path('1'), None);
        assert_eq!(device_path('中'), None);
        assert_eq!(device_path('\\'), None);
        assert_eq!(device_path('\0'), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_device_path_validation() {
        // 纯路径映射：不打开设备。
        assert_eq!(device_path('0').as_deref(), Some("/dev/sr0"));
        assert_eq!(device_path('9').as_deref(), Some("/dev/sr9"));
        assert_eq!(device_path('a').as_deref(), Some("/dev/sr10"));
        assert_eq!(device_path('f').as_deref(), Some("/dev/sr15"));
        // 大写是 Windows 盘符：绝不折叠成 /dev/sr15。
        assert_eq!(device_path('F').as_deref(), Some("\\\\.\\F:"));
        assert_eq!(device_path('中'), None);
        assert_eq!(device_path('\\'), None);
        assert_eq!(device_path('\0'), None);
        // CDB 编码：Format 0/1/2/5，分配长度大端在 7/8。
        let cdb = linux_read_toc_cdb(TOC_FORMAT_STANDARD, 0, 1024, false);
        assert_eq!(cdb[0], 0x43);
        assert_eq!(cdb[1] & 0x02, 0, "MSF=0（LBA）");
        assert_eq!(cdb[2], 0);
        assert_eq!(cdb[6], 0);
        assert_eq!(&cdb[7..9], &1024u16.to_be_bytes());
        // MMC-3 Table 429：CDB[1] bit1（TIME/MSF）只在 msf && Format 0/1 时置位；
        // Format 2（Full TOC）/5（CD-TEXT）该位保留为 0。
        assert_eq!(
            linux_read_toc_cdb(TOC_FORMAT_STANDARD, 0, 1024, true)[1] & 0x02,
            0x02
        );
        let session = linux_read_toc_cdb(TOC_FORMAT_SESSION, 2, 1024, true);
        assert_eq!(session[1] & 0x02, 0x02);
        assert_eq!(session[6], 2);
        for format in [TOC_FORMAT_FULL, TOC_FORMAT_CD_TEXT] {
            let cdb = linux_read_toc_cdb(format, 0, 4096, true);
            assert_eq!(
                cdb[1] & 0x02,
                0,
                "Format {format} 的 CDB[1] TIME 位必须为 0"
            );
            assert_eq!(cdb[2], format);
        }
        assert_eq!(
            linux_read_toc_cdb(TOC_FORMAT_FULL, 0, 4096, false)[1] & 0x02,
            0
        );
    }

    // ─── 标准 TOC（Format 0）────────────────────────────────────────

    #[test]
    fn parses_standard_toc_and_builds_toc() {
        let bytes = standard_toc_bytes(
            &[(1, 0, false), (2, 15_000, false), (3, 30_000, false)],
            45_000,
        );
        let data = parse_standard_toc_response(&bytes).unwrap();
        assert_eq!(data.first_track, 1);
        assert_eq!(data.last_track, 3);
        assert_eq!(data.tracks().count(), 3);
        assert_eq!(data.leadout_lba, Some(45_000));
        assert_eq!(data.audio_track_count(), 3);
        assert_eq!(data.data_track_count(), 0);
        let toc = standard_toc_to_toc(&data).unwrap();
        assert_eq!(toc.len(), 3);
        assert_eq!(toc.leadout_lba(), 45_000);
        assert!(
            toc.tracks()
                .iter()
                .all(|track| track.kind == TrackKind::Audio)
        );
        assert_eq!(toc.audio_leadout_lba(), Some(45_000));
        assert_eq!(toc.audio_track_length_frames(2), Some(15_000));
    }

    #[test]
    fn legacy_ioctl_msf_address_decodes_to_relative_lba() {
        // C8：传统 IOCTL_CDROM_READ_TOC 的 Address 是 [0, M, S, F] 二进制 MSF。
        // [0,0,2,0] = 绝对 00:02:00 = LBA 0；[0,3,20,15] = 绝对帧 15015 = LBA 14865。
        let bytes = standard_toc_msf_bytes(&[(1, 0, false), (2, 14_865, false)], 50_000);
        let first_address = TOC_HEADER_BYTES + 4;
        assert_eq!(
            &bytes[first_address..first_address + 4],
            &[0, 0, 2, 0],
            "第一轨 Address 必须是绝对 MSF 00:02:00"
        );
        let second_address = TOC_HEADER_BYTES + STANDARD_TOC_DESCRIPTOR_BYTES + 4;
        assert_eq!(
            &bytes[second_address..second_address + 4],
            &[0, 3, 20, 15],
            "第二轨 Address 必须是绝对 MSF 00:03:20:15"
        );
        let data = parse_standard_toc_response_msf(&bytes).unwrap();
        let lbas: Vec<u32> = data.tracks().map(|entry| entry.lba).collect();
        assert_eq!(lbas, vec![0, 14_865]);
        assert_eq!(data.leadout_lba, Some(50_000));
        // 回归对照：按大端 LBA 解码会得到 512 / 201743（旧 bug）。
        assert_eq!(u32::from_be_bytes([0, 0, 2, 0]), 512);
        assert_eq!(u32::from_be_bytes([0, 3, 20, 15]), 201_743);
    }

    #[test]
    fn legacy_ioctl_msf_rejects_malformed_addresses() {
        let base = standard_toc_msf_bytes(&[(1, 0, false)], 50_000);
        let address = TOC_HEADER_BYTES + 4;
        let malformed = |bytes: &[u8]| {
            let error = parse_standard_toc_response_msf(bytes).unwrap_err();
            assert_eq!(error.kind, ProbeErrorKind::MalformedResponse);
            assert!(error.message.contains("MSF"), "{}", error.message);
        };
        // Address[0]（保留字节）必须为 0。
        let mut reserved = base.clone();
        reserved[address] = 1;
        malformed(&reserved);
        // S = 60 / F = 75 越界。
        let mut bad_seconds = base.clone();
        bad_seconds[address + 2] = 60;
        malformed(&bad_seconds);
        let mut bad_frames = base.clone();
        bad_frames[address + 3] = 75;
        malformed(&bad_frames);
        // 绝对帧 < 150（早于程序区起点 00:02:00）。
        for msf in [[0u8, 0, 0], [0u8, 1, 74]] {
            let mut early = base.clone();
            early[address + 1..address + 4].copy_from_slice(&msf);
            malformed(&early);
        }
        // 空白 TOC（LastTrack = 0）仍是合法响应。
        let mut empty = base.clone();
        empty[3] = 0;
        assert!(parse_standard_toc_response_msf(&empty).unwrap().is_empty());
    }

    #[test]
    fn standard_toc_control_bits_flow_into_toc() {
        // M10①：Track 1 = PRE(0x01)|DCP(0x02)|4CH(0x08) = 0x0B；
        // Track 2 = DCP(0x02)|Data(0x04) = 0x06。
        let bytes = standard_toc_control_bytes(&[(1, 15_000, 0x0B), (2, 30_000, 0x06)], 60_000);
        let data = parse_standard_toc_response(&bytes).unwrap();
        let toc = standard_toc_to_toc(&data).unwrap();
        let first = toc.track(1).unwrap();
        assert_eq!(first.control, 0x0B);
        assert_eq!(first.kind, TrackKind::Audio);
        assert!(first.has_pre_emphasis());
        assert!(first.copy_permitted());
        assert!(first.is_four_channel());
        let second = toc.track(2).unwrap();
        assert_eq!(second.control, 0x06);
        assert_eq!(second.kind, TrackKind::Data);
        assert!(!second.has_pre_emphasis());
        assert!(second.copy_permitted());
        assert!(!second.is_four_channel());
        // control 与 INDEX 00 归一化互不干扰。
        assert_eq!(first.index00_lba, Some(0));
        assert_eq!(
            first.control,
            data.tracks().next().map(|entry| entry.control).unwrap()
        );
    }

    #[test]
    fn standard_toc_enhanced_cd_includes_later_session_tracks() {
        // Format 0 保留末 session 的轨道与 lead-out。它不提供音频 session 边界。
        let bytes = standard_toc_bytes(
            &[(1, 0, false), (2, 15_000, false), (3, 100_000, true)],
            200_000,
        );
        let data = parse_standard_toc_response(&bytes).unwrap();
        assert_eq!(data.tracks().count(), 3);
        assert_eq!(data.last_track, 3);
        let toc = standard_toc_to_toc(&data).unwrap();
        assert_eq!(toc.audio_track_count(), 2);
        assert_eq!(toc.data_track_count(), 1);
        assert_eq!(toc.leadout_lba(), 200_000);
        assert_eq!(toc.audio_leadout_lba(), None);
        assert_eq!(toc.audio_track_length_frames_by_number(2), None);
    }

    #[test]
    fn standard_toc_to_toc_rejects_inverted_range_without_panic() {
        // 公开函数：first > last 时不得因减法下溢 panic。
        let data = parse_standard_toc_response(&standard_toc_bytes(&[(1, 0, false)], 100)).unwrap();
        let mut inverted = data.clone();
        inverted.first_track = 5;
        inverted.last_track = 2;
        assert_eq!(
            standard_toc_to_toc(&inverted).unwrap_err().kind,
            ProbeErrorKind::MalformedResponse
        );
        let mut not_first = data;
        not_first.first_track = 2;
        not_first.last_track = 1;
        assert!(standard_toc_to_toc(&not_first).is_err());
    }

    #[test]
    fn standard_toc_classifies_mixed_mode_and_data_only() {
        // 混合模式（数据 + 音频）允许构造 Toc（cue 层会按首部数据轨/尾部数据轨处理）。
        let mixed = standard_toc_bytes(&[(1, 0, true), (2, 30_000, false)], 60_000);
        let toc = standard_toc_to_toc(&parse_standard_toc_response(&mixed).unwrap()).unwrap();
        assert_eq!(toc.audio_track_count(), 1);
        assert_eq!(toc.data_track_count(), 1);
        assert_eq!(toc.track(1).map(|track| track.kind), Some(TrackKind::Data));
        // 纯数据盘：no_audio_error → DataDisc / CD_DATA_DISC。
        let data_only = standard_toc_bytes(&[(1, 0, true), (2, 30_000, true)], 60_000);
        let toc = standard_toc_to_toc(&parse_standard_toc_response(&data_only).unwrap()).unwrap();
        assert_eq!(toc.audio_track_count(), 0);
        let error = no_audio_error(&toc, None, None);
        assert_eq!(error.kind, ProbeErrorKind::DataDisc);
        assert_eq!(error.code(), "CD_DATA_DISC");
        assert!(error.message.contains("纯数据 CD"));
        assert_eq!(ProbeErrorKind::NotAudioCd.code(), "CD_NOT_AUDIO");
    }

    #[test]
    fn standard_toc_rejects_malformed_responses() {
        assert_eq!(
            parse_standard_toc_response(&[]).unwrap_err().kind,
            ProbeErrorKind::MalformedResponse
        );
        // 声明长度超出实际缓冲。
        let mut bytes = standard_toc_bytes(&[(1, 0, false)], 100);
        bytes[0] = 0xFF;
        bytes[1] = 0xFF;
        assert_eq!(
            parse_standard_toc_response(&bytes).unwrap_err().kind,
            ProbeErrorKind::MalformedResponse
        );
        // 头非法（首轨 0 / 末轨 0）。
        let mut bad = standard_toc_bytes(&[(1, 0, false)], 100);
        bad[2] = 0;
        assert!(parse_standard_toc_response(&bad).is_err());
        // 缺 lead-out：把最后一个描述符清零（轨号 0 被跳过）。
        let mut bytes = standard_toc_bytes(&[(1, 0, false)], 100);
        let leadout_start = bytes.len() - STANDARD_TOC_DESCRIPTOR_BYTES;
        bytes[leadout_start..].fill(0);
        let parsed = parse_standard_toc_response(&bytes).unwrap();
        assert_eq!(parsed.leadout_lba, None);
        assert_eq!(parsed.tracks().count(), 1);
        assert_eq!(
            standard_toc_to_toc(&parsed).unwrap_err().kind,
            ProbeErrorKind::MalformedResponse
        );
    }

    #[test]
    fn standard_toc_skips_pseudo_and_empty_descriptors() {
        // 在正常描述符后插入 A0/A1/A2 与全 0 描述符：解析器必须跳过它们。
        let mut bytes = standard_toc_bytes(&[(1, 0, false), (2, 15_000, false)], 30_000);
        let mut extra = Vec::new();
        for pseudo in [POINT_FIRST_TRACK, POINT_LAST_TRACK, POINT_LEADOUT] {
            let mut descriptor = [0u8; STANDARD_TOC_DESCRIPTOR_BYTES];
            descriptor[1] = 0x10;
            descriptor[2] = pseudo;
            extra.extend_from_slice(&descriptor);
        }
        extra.extend_from_slice(&[0u8; STANDARD_TOC_DESCRIPTOR_BYTES]);
        // 插到 lead-out 描述符之前。
        let leadout_start = bytes.len() - STANDARD_TOC_DESCRIPTOR_BYTES;
        bytes.splice(leadout_start..leadout_start, extra);
        let declared = (bytes.len() - 2) as u16;
        bytes[0..2].copy_from_slice(&declared.to_be_bytes());
        let data = parse_standard_toc_response(&bytes).unwrap();
        assert_eq!(data.tracks().count(), 2);
        assert_eq!(data.leadout_lba, Some(30_000));
        let toc = standard_toc_to_toc(&data).unwrap();
        assert_eq!(toc.len(), 2);
    }

    #[test]
    fn standard_toc_track01_pregap_is_normalized() {
        // Track 01 start = 15220（HTOA 候选），Format 0 不提供 INDEX 00 →
        // Toc::new 归一化 [0, 15220) 为 pregap，htoa_candidate 命中。
        let bytes = standard_toc_bytes(&[(1, 15_220, false), (2, 34_869, false)], 243_216);
        let toc = standard_toc_to_toc(&parse_standard_toc_response(&bytes).unwrap()).unwrap();
        let region = toc.htoa_candidate().expect("15220 帧应成为 HTOA 候选");
        assert_eq!(region.start_lba, 0);
        assert_eq!(region.frames, 15_220);
    }

    // ─── Full TOC（Format 2）解析与自校准 ───────────────────────────

    #[test]
    fn full_toc_parses_binary_msf_and_calibrates_absolute_convention() {
        let standard = standard_fixture();
        let info = build_full_toc_info(&full_fixture(MsfConvention::Absolute), &standard);
        let calibration = info.calibration.expect("绝对 MSF 基准应校准成功");
        assert_eq!(calibration.msf_origin_frames, 150);
        assert_eq!(calibration.matched_tracks, 3);
        assert!(info.warnings.is_empty(), "{:?}", info.warnings);
        assert!(!info.is_multi_session());
        assert_eq!(info.session_count(), 1);
        assert_eq!(info.sessions[0].first_track, 1);
        assert_eq!(info.sessions[0].last_track, 3);
        assert_eq!(info.sessions[0].leadout_lba, Some(90_000));
        assert_eq!(info.sessions[0].tracks.len(), 3);
        assert_eq!(info.sessions[0].tracks[1].index01_lba, Some(34_869));
        assert!(info.sessions[0].tracks.iter().all(|track| !track.is_data));
    }

    #[test]
    fn full_toc_calibrates_program_relative_convention() {
        let standard = standard_fixture();
        let info = build_full_toc_info(&full_fixture(MsfConvention::ProgramRelative), &standard);
        let calibration = info.calibration.expect("程序区相对基准也应自动校准");
        assert_eq!(calibration.msf_origin_frames, 0);
        assert_eq!(calibration.matched_tracks, 3);
        assert_eq!(info.sessions[0].leadout_lba, Some(90_000));
    }

    #[test]
    fn full_toc_atime_is_not_treated_as_index00() {
        // `MsfExtra`（Lead-in ATIME）= 12:34:05：解析必须忽略它，既不能当 INDEX 00，
        // 也不能因「12/34/05 不是合法 BCD 时间」而失败。
        let standard = standard_fixture();
        let data = full_fixture(MsfConvention::Absolute);
        assert!(
            data.descriptors
                .iter()
                .any(|descriptor| (1..=99).contains(&descriptor.point))
        );
        let info = build_full_toc_info(&data, &standard);
        assert!(info.calibration.is_some());
        // Toc 由 Format 0 构造：Track 01 INDEX 00 = [0, start)，Track 02+ 无 INDEX 00。
        let toc = standard_toc_to_toc(&standard).unwrap();
        assert_eq!(toc.tracks()[0].index00_lba, Some(0));
        assert_eq!(toc.tracks()[1].index00_lba, None);
        assert_eq!(toc.tracks()[2].index00_lba, None);
        assert_eq!(
            toc.htoa_candidate().map(|region| region.frames),
            Some(15_220)
        );
    }

    #[test]
    fn full_toc_uncalibratable_is_dropped_with_warning() {
        let standard = standard_fixture();
        let mut data = full_fixture(MsfConvention::Absolute);
        for descriptor in &mut data.descriptors {
            if (1..=99).contains(&descriptor.point) {
                descriptor.msf_frames = descriptor.msf_frames.map(|frames| frames + 1);
            }
        }
        let info = build_full_toc_info(&data, &standard);
        assert!(info.calibration.is_none());
        assert!(!info.warnings.is_empty());
        assert!(
            info.sessions[0]
                .tracks
                .iter()
                .all(|track| track.index01_lba.is_none())
        );
    }

    #[test]
    fn full_toc_enhanced_cd_uses_last_session_leadout() {
        // Format 0 在 Enhanced CD 上返回全部 session 轨道 + 末 session lead-out。
        let standard = parse_standard_toc_response(&standard_toc_bytes(
            &[(1, 15_220, false), (2, 34_869, false), (3, 100_000, true)],
            200_000,
        ))
        .unwrap();
        let full = full_toc_bytes(
            &[
                (
                    1,
                    vec![
                        FullTrackSpec {
                            number: 1,
                            index01_lba: 15_220,
                            is_data: false,
                        },
                        FullTrackSpec {
                            number: 2,
                            index01_lba: 34_869,
                            is_data: false,
                        },
                    ],
                ),
                (
                    2,
                    vec![FullTrackSpec {
                        number: 3,
                        index01_lba: 100_000,
                        is_data: true,
                    }],
                ),
            ],
            &[(1, 90_000), (2, 200_000)],
            MsfConvention::Absolute,
        );
        let info = build_full_toc_info(&parse_full_toc_response(&full).unwrap(), &standard);
        let calibration = info
            .calibration
            .expect("首 session 轨 + 末 session lead-out 应校准成功");
        assert_eq!(calibration.msf_origin_frames, 150);
        assert_eq!(calibration.matched_tracks, 2);
        assert!(info.is_multi_session());
        assert_eq!(info.session_count(), 2);
        assert_eq!(info.sessions[0].leadout_lba, Some(90_000));
        assert_eq!(info.sessions[1].leadout_lba, Some(200_000));
        assert!(info.sessions[1].is_data_session);
        assert_eq!(info.sessions[1].first_track, 3);
        assert_eq!(info.sessions[1].last_track, 3);
    }

    #[test]
    fn full_toc_enhanced_cd_falls_back_to_first_session_leadout() {
        // 部分驱动 Format 0 只给首 session：末 session A2 不匹配时回退核对首 session A2。
        let standard = parse_standard_toc_response(&standard_toc_bytes(
            &[(1, 15_220, false), (2, 34_869, false)],
            90_000,
        ))
        .unwrap();
        let full = full_toc_bytes(
            &[
                (
                    1,
                    vec![
                        FullTrackSpec {
                            number: 1,
                            index01_lba: 15_220,
                            is_data: false,
                        },
                        FullTrackSpec {
                            number: 2,
                            index01_lba: 34_869,
                            is_data: false,
                        },
                    ],
                ),
                (
                    2,
                    vec![FullTrackSpec {
                        number: 3,
                        index01_lba: 100_000,
                        is_data: true,
                    }],
                ),
            ],
            &[(1, 90_000), (2, 200_000)],
            MsfConvention::Absolute,
        );
        let info = build_full_toc_info(&parse_full_toc_response(&full).unwrap(), &standard);
        assert!(info.calibration.is_some(), "{:?}", info.warnings);
        assert_eq!(info.sessions[0].leadout_lba, Some(90_000));
    }

    #[test]
    fn full_toc_skips_non_position_descriptors() {
        let mut bytes = full_fixture_bytes(MsfConvention::Absolute);
        // 追加 ADR=0（非 CD-DA 位置信息）与 POINT=0xB0 描述符：都必须跳过，
        // 且不得引起 BCD/MSF 解析错误。
        let mut quad = [0u8; FULL_TOC_DESCRIPTOR_BYTES];
        quad[0] = 1;
        quad[1] = 0x02; // ADR=0, CONTROL=2
        quad[3] = 0xB0;
        quad[8..11].copy_from_slice(&[0xFA, 0xFB, 0xFC]);
        let mut b0 = [0u8; FULL_TOC_DESCRIPTOR_BYTES];
        b0[0] = 1;
        b0[1] = 0x10;
        b0[3] = 0xB0;
        b0[8..11].copy_from_slice(&[0xFA, 0xFB, 0xFC]);
        bytes.extend_from_slice(&quad);
        bytes.extend_from_slice(&b0);
        let declared = (bytes.len() - 2) as u16;
        bytes[0..2].copy_from_slice(&declared.to_be_bytes());
        let parsed = parse_full_toc_response(&bytes).expect("非位置描述符应被跳过");
        assert!(
            parsed
                .descriptors
                .iter()
                .all(|descriptor| descriptor.adr == 1)
        );
        assert!(
            parsed
                .descriptors
                .iter()
                .all(|descriptor| descriptor.point < 0xB0)
        );
        assert!(
            build_full_toc_info(&parsed, &standard_fixture())
                .calibration
                .is_some()
        );
    }

    #[test]
    fn full_toc_descriptor_with_bad_binary_msf_is_rejected() {
        let mut bytes = full_fixture_bytes(MsfConvention::Absolute);
        // 第一个轨道描述符在 A0/A1/A2 之后；把它的 SEC 字段填 60（二进制越界）。
        let track_descriptor = 4 + 3 * FULL_TOC_DESCRIPTOR_BYTES;
        bytes[track_descriptor + 9] = 60;
        let error = parse_full_toc_response(&bytes).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::MalformedResponse);
        assert!(error.message.contains("MSF"));
        // 空 Full TOC / 声明长度超界。
        assert!(parse_full_toc_response(&[]).is_err());
        let mut short = full_fixture_bytes(MsfConvention::Absolute);
        short[0] = 0xFF;
        short[1] = 0xFF;
        assert!(parse_full_toc_response(&short).is_err());
        // A0/A1 首末轨号取自 `Msf` 首字节（二进制 3，而非 BCD 组合）。
        let parsed = parse_full_toc_response(&full_fixture_bytes(MsfConvention::Absolute)).unwrap();
        assert_eq!(parsed.first_track_of(1), Some(1));
        assert_eq!(parsed.last_track_of(1), Some(3));
    }

    #[test]
    fn full_toc_duplicate_track_descriptors_are_deduplicated() {
        let mut bytes = full_fixture_bytes(MsfConvention::Absolute);
        // 定位 session 1 / POINT=2 的描述符并追加一份重复（驱动偶发重复描述符）。
        let duplicate = bytes[TOC_HEADER_BYTES..]
            .chunks_exact(FULL_TOC_DESCRIPTOR_BYTES)
            .find(|descriptor| descriptor[0] == 1 && descriptor[3] == 2)
            .map(|descriptor| descriptor.to_vec())
            .expect("fixture 应含 track 2 描述符");
        bytes.extend_from_slice(&duplicate);
        let declared = (bytes.len() - 2) as u16;
        bytes[0..2].copy_from_slice(&declared.to_be_bytes());
        let data = parse_full_toc_response(&bytes).unwrap();
        assert_eq!(
            data.descriptors
                .iter()
                .filter(|descriptor| descriptor.session == 1 && descriptor.point == 2)
                .count(),
            2,
            "解析层保留原始描述符（去重在 build_full_toc_info）"
        );
        let info = build_full_toc_info(&data, &standard_fixture());
        assert_eq!(info.sessions.len(), 1);
        let numbers: Vec<u8> = info.sessions[0]
            .tracks
            .iter()
            .map(|track| track.number)
            .collect();
        assert_eq!(numbers, vec![1, 2, 3], "同一 session 内重复轨号必须去重");
        assert_eq!(info.sessions[0].first_track, 1);
        assert_eq!(info.sessions[0].last_track, 3);
    }

    #[test]
    fn ioctl_buffer_pointer_is_null_for_empty_input() {
        let mut empty: Vec<u8> = Vec::new();
        assert!(
            ioctl_buffer_ptr(&mut empty).is_null(),
            "空 input 必须传 NULL（Vec 的 dangling 指针 0x1 会被部分驱动地址校验拒绝）"
        );
        let mut bytes = vec![0u8; 4];
        let pointer = ioctl_buffer_ptr(&mut bytes);
        assert!(!pointer.is_null());
        assert_eq!(pointer, bytes.as_mut_ptr().cast::<core::ffi::c_void>());
    }

    // ─── CD-TEXT（Format 5）─────────────────────────────────────────

    #[test]
    fn parses_cd_text_unicode_stream_with_binary_track_and_sequence() {
        let info = parse_cd_text_response(&cd_text_fixture()).unwrap();
        assert!(info.is_unicode);
        assert_eq!(info.block_number, 0);
        assert_eq!(info.title.as_deref(), Some("久保田利伸"));
        assert_eq!(info.performer.as_deref(), Some("期間生産限定盤"));
        assert_eq!(info.tracks.len(), 1);
        assert_eq!(info.tracks[0].number, 1);
        assert_eq!(info.tracks[0].title.as_deref(), Some("Track One"));
        assert_eq!(info.tracks[0].performer.as_deref(), Some("久保田利伸"));
        assert_eq!(info.pack_count, 6);
        assert!(!info.truncated);
        assert!(!info.is_empty());
    }

    #[test]
    fn cd_text_compact_packs_share_tracks_and_split_on_nul() {
        // 专辑 + 两轨标题连续打包（NUL 分隔）：单个 12 字节 pack 里可能既有上一轨
        // 结尾又有下一轨开头，必须按 NUL 流顺序切分，不能按 track 字段截断。
        let stream = cd_text_stream(&["Album", "One", "Two"], false);
        let packs = cd_text_stream_packs(0x80, &stream, 0, 0);
        assert_eq!(packs.len(), 2, "14 字节应装进 2 个 pack");
        let info = parse_cd_text_response(&cd_text_bytes(&packs, false, 0)).unwrap();
        assert_eq!(info.title.as_deref(), Some("Album"));
        assert_eq!(info.tracks.len(), 2);
        assert_eq!(info.tracks[0].number, 1);
        assert_eq!(info.tracks[0].title.as_deref(), Some("One"));
        assert_eq!(info.tracks[1].number, 2);
        assert_eq!(info.tracks[1].title.as_deref(), Some("Two"));
    }

    #[test]
    fn cd_text_latin1_with_upc_and_isrc_across_pack_boundaries() {
        let mut packs = cd_text_stream_packs(0x80, &cd_text_stream(&["Café", "Song"], false), 0, 0);
        packs.extend(cd_text_stream_packs(
            0x81,
            &cd_text_stream(&["Artist", "Singer"], false),
            4,
            0,
        ));
        // 0x8E：13 位 UPC + NUL（14B）+ 两条 12 位 ISRC + NUL（各 13B）= 40B，
        // 必然跨 12 字节 pack 边界（旧实现按 pack.track 分组 + 12B 截断会错位）。
        let disc_stream = cd_text_stream(&["0123456789012", "USABC1234567", "USABC7654321"], false);
        packs.extend(cd_text_stream_packs(0x8E, &disc_stream, 8, 0));
        let info = parse_cd_text_response(&cd_text_bytes(&packs, false, 0)).unwrap();
        assert!(!info.is_unicode);
        assert_eq!(info.title.as_deref(), Some("Café"));
        assert_eq!(info.performer.as_deref(), Some("Artist"));
        assert_eq!(info.upc_ean.as_deref(), Some("0123456789012"));
        assert_eq!(info.tracks.len(), 2);
        assert_eq!(info.tracks[0].title.as_deref(), Some("Song"));
        assert_eq!(info.tracks[0].isrc.as_deref(), Some("USABC1234567"));
        assert_eq!(info.tracks[1].isrc.as_deref(), Some("USABC7654321"));
    }

    #[test]
    fn cd_text_upc_isrc_stream_ignores_pack_track_number() {
        // 0x8E 的 TrackNumber 是「本 pack 首段数据所属轨」：13B UPC+NUL 与 13B
        // ISRC+NUL 跨 12B pack 时，tail pack 的 track 字段属于下一轨。按 track
        // 分组会错位/截断，必须只按 sequence 拼流、按单字节 NUL 切分。
        let serial = cd_text_stream(&["4006381333931", "JPU902503122", "USABC7654321"], false);
        let mut packs = Vec::new();
        for (chunk_index, chunk) in serial.chunks(12).enumerate() {
            let start_offset = chunk_index * 12;
            let track = if start_offset < 14 {
                0 // UPC/EAN
            } else if start_offset < 27 {
                1 // ISRC track 1
            } else {
                2 // ISRC track 2
            };
            packs.push((0x8E, track, 8 + chunk_index as u8, chunk.to_vec()));
        }
        let info = parse_cd_text_response(&cd_text_bytes(&packs, false, 0)).unwrap();
        assert_eq!(info.upc_ean.as_deref(), Some("4006381333931"));
        assert_eq!(info.tracks.len(), 2);
        assert_eq!(info.tracks[0].isrc.as_deref(), Some("JPU902503122"));
        assert_eq!(info.tracks[1].isrc.as_deref(), Some("USABC7654321"));
    }

    #[test]
    fn cd_text_unicode_titles_with_ascii_upc_isrc_are_not_garbled() {
        // 多字节盘：0x80 标题置 Unicode 位（UTF-16BE），0x8E UPC/ISRC 恒为单字节
        // ASCII。旧实现把整个 block 的 `is_unicode` 传给 0x8E/0x86 解码 → 乱码。
        let mut packs = cd_text_stream_packs(
            0x80,
            &cd_text_stream(&["久保田利伸", "Track One"], true),
            10,
            0,
        );
        packs.extend(cd_text_stream_packs(
            0x8E,
            &cd_text_stream(&["4006381333931", "JPU902503122"], false),
            30,
            0,
        ));
        let unicode_flags: Vec<bool> = packs
            .iter()
            .map(|(pack_type, _, _, _)| *pack_type == 0x80)
            .collect();
        let bytes = cd_text_bytes_per_pack_unicode(&packs, &unicode_flags, 0);
        let info = parse_cd_text_response(&bytes).unwrap();
        assert!(info.is_unicode, "0x80 标题流是 Unicode");
        assert_eq!(info.title.as_deref(), Some("久保田利伸"));
        assert_eq!(info.tracks[0].title.as_deref(), Some("Track One"));
        assert_eq!(
            info.upc_ean.as_deref(),
            Some("4006381333931"),
            "0x8E 必须按单字节 ASCII 解码"
        );
        assert_eq!(info.tracks[0].isrc.as_deref(), Some("JPU902503122"));
    }

    #[test]
    fn cd_text_disc_id_pack_0x86_is_not_upc() {
        // MMC-3 Table 493：0x86 是 DISC_ID（厂牌目录号等自由文本），UPC/EAN 只在
        // 0x8E 的 track 0。
        let mut packs = cd_text_stream_packs(0x80, &cd_text_stream(&["Album"], false), 0, 0);
        packs.extend(cd_text_stream_packs(0x86, b"WPCL-10234\0", 4, 0));
        let info = parse_cd_text_response(&cd_text_bytes(&packs, false, 0)).unwrap();
        assert_eq!(info.title.as_deref(), Some("Album"));
        assert_eq!(info.upc_ean, None, "0x86 不得被当作 UPC/EAN");
    }

    #[test]
    fn cd_text_stream_uses_first_pack_track_as_base() {
        // 极端盘没有专辑文本：首个文本 pack 就是 track 3，首串不能假设是 track 0。
        let packs = cd_text_stream_packs(
            0x80,
            &cd_text_stream(&["Third Track", "Fourth Track"], false),
            0,
            3,
        );
        let info = parse_cd_text_response(&cd_text_bytes(&packs, false, 0)).unwrap();
        assert_eq!(info.title, None, "没有专辑文本时不得把 track 3 标题当专辑");
        assert_eq!(info.tracks.len(), 2);
        assert_eq!(info.tracks[0].number, 3);
        assert_eq!(info.tracks[0].title.as_deref(), Some("Third Track"));
        assert_eq!(info.tracks[1].number, 4);
    }

    #[test]
    fn cd_text_filters_block_before_unicode_detection() {
        // block 0 = Latin-1、block 1 = Unicode：只取 block 0，is_unicode 不得被
        // block 1 的 Unicode 位污染（否则 block 0 会被错按 UTF-16BE 解码成乱码）。
        let latin_packs = cd_text_stream_packs(
            0x80,
            &cd_text_stream(&["Latin Album", "Latin Track"], false),
            0,
            0,
        );
        let mut bytes = cd_text_bytes(&latin_packs, false, 0);
        let unicode_tail = cd_text_bytes(
            &cd_text_stream_packs(0x80, &cd_text_stream(&["ユニコード"], true), 0, 0),
            true,
            1,
        );
        bytes.extend_from_slice(&unicode_tail[TOC_HEADER_BYTES..]);
        let declared = (bytes.len() - 2) as u16;
        bytes[0..2].copy_from_slice(&declared.to_be_bytes());
        let info = parse_cd_text_response(&bytes).unwrap();
        assert_eq!(info.block_number, 0);
        assert!(!info.is_unicode, "block 1 的 Unicode 位不能污染 block 0");
        assert_eq!(info.title.as_deref(), Some("Latin Album"));
        assert_eq!(info.tracks[0].title.as_deref(), Some("Latin Track"));
    }

    #[test]
    fn cd_text_skips_extension_packs() {
        let mut bytes = cd_text_bytes(&cd_text_stream_packs(0x80, b"Album\0", 0, 0), false, 0);
        // 追加 ExtensionFlag=1 的 pack（raw[1] bit7）：必须跳过。
        let mut extension = [0u8; CD_TEXT_PACK_BYTES];
        extension[0] = 0x80;
        extension[1] = 0x81 | 0x80;
        extension[2] = 20;
        bytes.extend_from_slice(&extension);
        let declared = (bytes.len() - 2) as u16;
        bytes[0..2].copy_from_slice(&declared.to_be_bytes());
        let info = parse_cd_text_response(&bytes).unwrap();
        assert_eq!(info.title.as_deref(), Some("Album"));
        assert_eq!(info.pack_count, 1);
    }

    #[test]
    fn cd_text_rejects_garbage_and_reports_truncation() {
        assert_eq!(
            parse_cd_text_response(&[]).unwrap_err().kind,
            ProbeErrorKind::MalformedResponse
        );
        let mut empty = vec![0u8; 8];
        empty[1] = 4;
        assert!(parse_cd_text_response(&empty).is_err());
        // 截断的响应：完整解析第一个 pack，尾部不足 18 字节 → truncated=true。
        let mut bytes = cd_text_bytes(&cd_text_stream_packs(0x80, b"Album\0", 0, 0), false, 0);
        bytes.extend_from_slice(&[0x80, 0x00, 0x01]);
        let declared = (bytes.len() - 2) as u16;
        bytes[0..2].copy_from_slice(&declared.to_be_bytes());
        let info = parse_cd_text_response(&bytes).unwrap();
        assert!(info.truncated);
        assert_eq!(info.title.as_deref(), Some("Album"));
    }

    // ─── 设备身份 / offset 匹配 ─────────────────────────────────────

    #[test]
    fn parses_storage_device_descriptor_identity() {
        let identity = parse_device_descriptor(&identity_fixture()).expect("合法描述符");
        assert_eq!(identity.vendor, "PIONEER");
        assert_eq!(identity.product, "BD-RW   BDR-UD04");
        assert_eq!(identity.revision, "1.00");
        assert_eq!(identity.serial_number.as_deref(), Some("SER123"));
        assert_eq!(identity.bus_type.as_deref(), Some("USB"));
        assert_eq!(identity.device_type, Some(0x05));
        assert!(identity.is_optical);
        assert!(identity.model().contains("BDR-UD04"));
        // 长度不足 / Size 字段非法 / Size > 缓冲 → None（非致命；后者由
        // read_device_identity 按声明大小扩容重读）。
        let bytes = identity_fixture();
        assert!(parse_device_descriptor(&bytes[..20]).is_none());
        let mut bad = bytes.clone();
        bad[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_device_descriptor(&bad).is_none());
        let mut oversized = bytes.clone();
        oversized[4..8].copy_from_slice(&((bytes.len() as u32) + 10).to_le_bytes());
        assert!(parse_device_descriptor(&oversized).is_none());
        assert_eq!(
            storage_device_descriptor_size(&oversized),
            Some(bytes.len() + 10)
        );
        // 字符串 offset 指向结构头之前 → 必须拒绝，不能越界读出垃圾。
        let mut bad_offset = bytes.clone();
        bad_offset[12..16].copy_from_slice(&4u32.to_le_bytes());
        let identity = parse_device_descriptor(&bad_offset).unwrap();
        assert!(identity.vendor.is_empty());
        // 非光驱类型：is_optical=false（不拒绝解析，交给上层判断）。
        let non_cdrom = storage_descriptor_bytes("X", "Y", "1", None, 3, 0x00);
        let identity = parse_device_descriptor(&non_cdrom).unwrap();
        assert!(!identity.is_optical);
        assert_eq!(identity.bus_type.as_deref(), Some("ATA"));
    }

    #[test]
    fn storage_bus_type_labels_are_stable() {
        assert_eq!(storage_bus_type_label(7).as_deref(), Some("USB"));
        assert_eq!(storage_bus_type_label(11).as_deref(), Some("SATA"));
        assert_eq!(storage_bus_type_label(0), None);
        assert_eq!(storage_bus_type_label(999), None);
    }

    #[test]
    fn drive_identity_matches_bdr_ud04_offset_667() {
        // 构造一条官方 DriveOffsets.bin 记录：+667 / PIONEER - BD-RW BDR-UD04 / 255 次提交。
        let mut record = vec![0u8; crate::cd::offsets::RECORD_SIZE];
        record[0..2].copy_from_slice(&667i16.to_le_bytes());
        let name = b"PIONEER  - BD-RW   BDR-UD04";
        record[2..2 + name.len()].copy_from_slice(name);
        let misc_offset = 2 + crate::cd::offsets::NAME_SIZE;
        record[misc_offset..misc_offset + 4].copy_from_slice(&255u32.to_le_bytes());
        let table = DriveOffsetTable::parse(&record).unwrap();
        let identity = parse_device_descriptor(&identity_fixture()).unwrap();
        let matched = match_drive_offset(&table, &identity).expect("BDR-UD04 应命中 +667");
        assert_eq!(matched.offset, 667);
        assert_eq!(matched.submissions, 255);
        assert!(matched.matched_name.contains("BDR-UD04"));
        // 未收录型号 → None（绝不猜偏移）。
        let unknown = parse_device_descriptor(&storage_descriptor_bytes(
            "PIONEER ",
            "BD-RW   BDR-XXXX",
            "1.00",
            None,
            11,
            0x05,
        ))
        .unwrap();
        assert!(match_drive_offset(&table, &unknown).is_none());
    }

    #[test]
    fn storage_property_query_input_is_12_bytes() {
        let input = storage_property_query_input(STORAGE_DEVICE_PROPERTY, PROPERTY_STANDARD_QUERY);
        assert_eq!(input.len(), STORAGE_PROPERTY_QUERY_BYTES);
        assert_eq!(&input[..], &[0u8; STORAGE_PROPERTY_QUERY_BYTES]);
        let input = storage_property_query_input(1, 0);
        assert_eq!(input[0], 1);
    }

    /// 脚本化 `StorageDeviceProperty` 设备：记录每次请求的 output_size，
    /// 可模拟「首次截断/首次 INSUFFICIENT_BUFFER → 二次扩容成功」。
    struct ScriptedStorageDevice {
        path: String,
        calls: Arc<Mutex<Vec<usize>>>,
        full: Vec<u8>,
        truncate_first: bool,
        insufficient_first: bool,
    }

    impl CdromIoctl for ScriptedStorageDevice {
        fn device_path(&self) -> &str {
            &self.path
        }

        fn ioctl(
            &mut self,
            _code: u32,
            _input: &[u8],
            output_size: usize,
        ) -> Result<Vec<u8>, Win32Error> {
            let first = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(output_size);
                calls.len() == 1
            };
            if first && self.insufficient_first {
                return Err(Win32Error {
                    code: ERROR_INSUFFICIENT_BUFFER,
                    operation: "mock",
                });
            }
            if first && self.truncate_first {
                return Ok(self.full[..STORAGE_DEVICE_DESCRIPTOR_MIN_BYTES].to_vec());
            }
            Ok(self.full.clone())
        }
    }

    #[test]
    fn read_device_identity_expands_buffer_when_declared_size_exceeds_response() {
        let full = identity_fixture();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut device = ScriptedStorageDevice {
            path: r"\\.\E:".to_string(),
            calls: calls.clone(),
            full: full.clone(),
            truncate_first: true,
            insufficient_first: false,
        };
        let identity = read_device_identity(&mut device)
            .unwrap()
            .expect("按 Size 扩容后应解析出身份");
        assert_eq!(identity.product, "BD-RW   BDR-UD04");
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[STORAGE_DESCRIPTOR_OUTPUT_BYTES, full.len()]
        );
    }

    #[test]
    fn read_device_identity_retries_on_insufficient_buffer() {
        let full = identity_fixture();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut device = ScriptedStorageDevice {
            path: r"\\.\E:".to_string(),
            calls: calls.clone(),
            full,
            truncate_first: false,
            insufficient_first: true,
        };
        let identity = read_device_identity(&mut device).unwrap().unwrap();
        assert_eq!(identity.vendor, "PIONEER");
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[
                STORAGE_DESCRIPTOR_OUTPUT_BYTES,
                STORAGE_DESCRIPTOR_MAX_BYTES
            ]
        );
    }

    // ─── Win32 错误分类 ─────────────────────────────────────────────

    #[test]
    fn win32_errors_map_to_stable_kinds_and_codes() {
        let cases = [
            (
                ERROR_ACCESS_DENIED,
                ProbeErrorKind::AccessDenied,
                "CD_ACCESS_DENIED",
            ),
            (ERROR_NOT_READY, ProbeErrorKind::DeviceNotReady, "CD_DEVICE_NOT_READY"),
            (
                ERROR_NO_MEDIA_IN_DRIVE,
                ProbeErrorKind::NoMedia,
                "CD_NO_DISC",
            ),
            (
                ERROR_MEDIA_CHANGED,
                ProbeErrorKind::DeviceNotReady,
                "CD_DEVICE_NOT_READY",
            ),
            (
                ERROR_DEVICE_NOT_CONNECTED,
                ProbeErrorKind::DeviceNotReady,
                "CD_DEVICE_NOT_READY",
            ),
            (
                ERROR_FILE_NOT_FOUND,
                ProbeErrorKind::InvalidDrive,
                "CD_INVALID_DRIVE",
            ),
            (
                ERROR_PATH_NOT_FOUND,
                ProbeErrorKind::InvalidDrive,
                "CD_INVALID_DRIVE",
            ),
            (
                ERROR_INVALID_DRIVE,
                ProbeErrorKind::InvalidDrive,
                "CD_INVALID_DRIVE",
            ),
            (
                ERROR_SHARING_VIOLATION,
                ProbeErrorKind::DeviceBusy,
                "CD_DEVICE_BUSY",
            ),
            (
                ERROR_INVALID_FUNCTION,
                ProbeErrorKind::IoctlUnsupported,
                "CD_IOCTL_UNSUPPORTED",
            ),
            (
                ERROR_NOT_SUPPORTED,
                ProbeErrorKind::IoctlUnsupported,
                "CD_IOCTL_UNSUPPORTED",
            ),
            (
                ERROR_UNRECOGNIZED_VOLUME,
                ProbeErrorKind::UdfNotMounted,
                "CD_UDF_NOT_MOUNTED",
            ),
            (ERROR_INVALID_PARAMETER, ProbeErrorKind::Io, "CD_IO_ERROR"),
        ];
        for (code, kind, expected_code) in cases {
            let error = ProbeError::from_win32(code, "DeviceIoControl");
            assert_eq!(error.kind, kind, "Win32 {code}");
            assert_eq!(error.code(), expected_code, "Win32 {code}");
            assert_eq!(error.win32, Some(code));
            assert!(error.to_string().contains(expected_code));
        }
        // 所有分类码都有稳定 `[CODE]` 文案。
        for kind in [
            ProbeErrorKind::InvalidDrive,
            ProbeErrorKind::NoMedia,
            ProbeErrorKind::DeviceNotReady,
            ProbeErrorKind::AccessDenied,
            ProbeErrorKind::DeviceBusy,
            ProbeErrorKind::IoctlUnsupported,
            ProbeErrorKind::UdfNotMounted,
            ProbeErrorKind::DataDisc,
            ProbeErrorKind::NotAudioCd,
            ProbeErrorKind::MalformedResponse,
            ProbeErrorKind::Io,
        ] {
            assert!(kind.code().starts_with("CD_"));
            assert!(!kind.label().is_empty());
        }
        assert!(win32_error_text(ERROR_NOT_READY).contains("未就绪"));
    }

    #[test]
    fn missing_device_is_invalid_drive_not_no_media_or_permission() {
        for code in [
            ERROR_FILE_NOT_FOUND,
            ERROR_PATH_NOT_FOUND,
            ERROR_INVALID_DRIVE,
        ] {
            let error = ProbeError::from_win32(code, "CreateFileW");
            assert_eq!(error.kind, ProbeErrorKind::InvalidDrive, "Win32 {code}");
            assert_eq!(error.code(), "CD_INVALID_DRIVE", "Win32 {code}");
            assert!(
                error.message.contains("不存在"),
                "盘符不存在要说清楚：{}",
                error.message
            );
            assert!(
                !error.message.contains("无介质") && !error.message.contains("权限"),
                "设备不存在不得误报无盘/权限：{}",
                error.message
            );
        }
    }

    #[test]
    fn genuine_not_ready_is_not_treated_as_invalid_drive() {
        for code in [
            ERROR_NOT_READY,
            ERROR_MEDIA_CHANGED,
            ERROR_DEVICE_NOT_CONNECTED,
        ] {
            let error = ProbeError::from_win32(code, "DeviceIoControl");
            assert_eq!(error.kind, ProbeErrorKind::DeviceNotReady, "Win32 {code}");
            assert_eq!(error.code(), "CD_DEVICE_NOT_READY", "Win32 {code}");
        }
        // 只有明确的 NO_MEDIA_IN_DRIVE 才是「无盘」。
        let error = ProbeError::from_win32(ERROR_NO_MEDIA_IN_DRIVE, "DeviceIoControl");
        assert_eq!(error.kind, ProbeErrorKind::NoMedia);
        assert_eq!(error.code(), "CD_NO_DISC");
        // 权限错误保持独立。
        let error = ProbeError::from_win32(ERROR_ACCESS_DENIED, "CreateFileW");
        assert_eq!(error.kind, ProbeErrorKind::AccessDenied);
        assert_eq!(error.code(), "CD_ACCESS_DENIED");
    }

    fn spti_device_not_ready(win32: u32) -> crate::scsi::SptiError {
        crate::scsi::SptiError::DeviceNotReady {
            win32,
            operation: "CreateFileW",
        }
    }

    fn spti_bad_status(sense_key: u8, asc: u8) -> crate::scsi::SptiError {
        crate::scsi::SptiError::BadStatus {
            scsi_status: 0x02,
            sense_key,
            asc,
            ascq: 0,
            sense: [0u8; crate::scsi::SENSE_BUFFER_LENGTH],
        }
    }

    #[test]
    fn scsi_win32_errors_split_invalid_drive_from_not_ready() {
        for code in [
            ERROR_FILE_NOT_FOUND,
            ERROR_PATH_NOT_FOUND,
            ERROR_INVALID_DRIVE,
        ] {
            let error = scsi_probe_error(&spti_device_not_ready(code));
            assert_eq!(error.kind, ProbeErrorKind::InvalidDrive, "Win32 {code}");
            assert_eq!(error.code(), "CD_INVALID_DRIVE", "Win32 {code}");
        }
        for code in [
            ERROR_NOT_READY,
            ERROR_MEDIA_CHANGED,
            ERROR_DEVICE_NOT_CONNECTED,
        ] {
            let error = scsi_probe_error(&spti_device_not_ready(code));
            assert_eq!(error.kind, ProbeErrorKind::DeviceNotReady, "Win32 {code}");
            assert_eq!(error.code(), "CD_DEVICE_NOT_READY", "Win32 {code}");
            assert!(error.message.contains("未就绪"), "{}", error.message);
            assert!(
                !error.message.contains("盘符不存在"),
                "暂时未就绪不得说成盘符不存在：{}",
                error.message
            );
        }
        // SPTI 层未把 1112 单独分类时，CD 回退层仍必须识别为明确无介质。
        let error = scsi_probe_error(&crate::scsi::SptiError::Io {
            win32: ERROR_NO_MEDIA_IN_DRIVE,
            operation: "DeviceIoControl",
        });
        assert_eq!(error.kind, ProbeErrorKind::NoMedia);
        assert_eq!(error.code(), "CD_NO_DISC");
    }

    #[test]
    fn scsi_access_denied_busy_and_unsupported_keep_their_classes() {
        let denied = scsi_probe_error(&crate::scsi::SptiError::AccessDenied);
        assert_eq!(denied.kind, ProbeErrorKind::AccessDenied);
        assert_eq!(denied.code(), "CD_ACCESS_DENIED");

        let busy = scsi_probe_error(&crate::scsi::SptiError::DeviceBusy {
            win32: ERROR_SHARING_VIOLATION,
            operation: "CreateFileW",
        });
        assert_eq!(busy.kind, ProbeErrorKind::DeviceBusy);
        assert_eq!(busy.code(), "CD_DEVICE_BUSY");

        let unsupported = scsi_probe_error(&crate::scsi::SptiError::InvalidFunction {
            win32: ERROR_INVALID_FUNCTION,
            operation: "DeviceIoControl",
        });
        assert_eq!(unsupported.kind, ProbeErrorKind::IoctlUnsupported);
        assert_eq!(unsupported.code(), "CD_IOCTL_UNSUPPORTED");
    }

    #[test]
    fn scsi_sense_classifies_not_ready_no_media_and_unsupported() {
        let no_media = scsi_probe_error(&spti_bad_status(0x02, 0x3A));
        assert_eq!(no_media.kind, ProbeErrorKind::NoMedia);
        assert_eq!(no_media.code(), "CD_NO_DISC");

        let not_ready = scsi_probe_error(&spti_bad_status(0x02, 0x04));
        assert_eq!(not_ready.kind, ProbeErrorKind::DeviceNotReady);
        assert_eq!(not_ready.code(), "CD_DEVICE_NOT_READY");

        let unit_attention = scsi_probe_error(&spti_bad_status(0x06, 0x28));
        assert_eq!(unit_attention.kind, ProbeErrorKind::DeviceNotReady);

        let unsupported = scsi_probe_error(&spti_bad_status(0x05, 0x20));
        assert_eq!(unsupported.kind, ProbeErrorKind::IoctlUnsupported);
        assert_eq!(unsupported.code(), "CD_IOCTL_UNSUPPORTED");

        let medium_error = scsi_probe_error(&spti_bad_status(0x03, 0x11));
        assert_eq!(medium_error.kind, ProbeErrorKind::Io);
        assert_eq!(medium_error.code(), "CD_IO_ERROR");
    }

    #[cfg(any(target_os = "linux", test))]
    #[test]
    fn linux_open_errno_classification_keeps_error_classes_distinct() {
        assert_eq!(
            linux_open_error_kind(Some(LINUX_ENOENT)),
            ProbeErrorKind::InvalidDrive
        );
        assert_eq!(
            linux_open_error_kind(Some(LINUX_ENOMEDIUM)),
            ProbeErrorKind::NoMedia
        );
        assert_eq!(
            linux_open_error_kind(Some(LINUX_ENXIO)),
            ProbeErrorKind::DeviceNotReady
        );
        assert_eq!(
            linux_open_error_kind(Some(LINUX_ENODEV)),
            ProbeErrorKind::DeviceNotReady
        );
        assert_eq!(
            linux_open_error_kind(Some(LINUX_EACCES)),
            ProbeErrorKind::AccessDenied
        );
        assert_eq!(
            linux_open_error_kind(Some(LINUX_EPERM)),
            ProbeErrorKind::AccessDenied
        );
        assert_eq!(
            linux_open_error_kind(Some(LINUX_EBUSY)),
            ProbeErrorKind::DeviceBusy
        );
        assert_eq!(linux_open_error_kind(Some(5)), ProbeErrorKind::Io);
        assert_eq!(linux_open_error_kind(None), ProbeErrorKind::Io);
    }

    #[cfg(any(target_os = "linux", test))]
    #[test]
    fn linux_open_hints_only_mention_permissions_for_permission_errors() {
        let missing = linux_open_error_hint(ProbeErrorKind::InvalidDrive);
        assert!(
            missing.contains("sr0..sr35") || missing.contains("0..=35"),
            "设备不存在提示必须给出 Linux 槽位范围：{missing}"
        );
        assert!(!missing.contains("权限"), "ENOENT 不得提示权限：{missing}");
        for kind in [ProbeErrorKind::NoMedia, ProbeErrorKind::DeviceNotReady] {
            let hint = linux_open_error_hint(kind);
            assert!(!hint.contains("权限"), "{kind:?} 不得提示权限：{hint}");
        }
        assert!(linux_open_error_hint(ProbeErrorKind::AccessDenied).contains("权限"));
    }

    #[cfg(any(target_os = "linux", test))]
    #[test]
    fn linux_errno_mapping_preserves_distinct_error_codes() {
        assert_eq!(
            linux_errno_to_win32(Some(LINUX_ENOENT)),
            ERROR_FILE_NOT_FOUND
        );
        assert_eq!(
            linux_errno_to_win32(Some(LINUX_ENOMEDIUM)),
            ERROR_NO_MEDIA_IN_DRIVE
        );
        assert_eq!(
            linux_errno_to_win32(Some(LINUX_ENXIO)),
            ERROR_NOT_READY
        );
        assert_eq!(
            linux_errno_to_win32(Some(LINUX_ENODEV)),
            ERROR_NOT_READY
        );
        assert_eq!(
            linux_errno_to_win32(Some(LINUX_EACCES)),
            ERROR_ACCESS_DENIED
        );
        assert_eq!(
            linux_errno_to_win32(Some(LINUX_EBUSY)),
            ERROR_SHARING_VIOLATION
        );
        assert_eq!(
            linux_errno_to_win32(Some(LINUX_ENOTTY)),
            ERROR_NOT_SUPPORTED
        );
    }

    #[test]
    fn invalid_drive_message_is_platform_specific_and_states_linux_range() {
        let message = invalid_drive_message('!');
        #[cfg(target_os = "linux")]
        {
            assert!(message.contains("sr0..sr35"), "{message}");
            assert!(message.contains("0..=35"), "{message}");
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert!(message.contains("A-Z"), "{message}");
        }
    }

    #[test]
    fn ioctl_errors_use_linux_wording_on_linux_and_win32_elsewhere() {
        let error = ProbeError::from_ioctl_error(Win32Error {
            code: ERROR_IO_DEVICE,
            operation: "IOCTL_CDROM_READ_TOC_EX(Format 5)",
        });
        assert_eq!(error.kind, ProbeErrorKind::Io);
        assert_eq!(error.code(), "CD_IO_ERROR");
        assert_eq!(error.win32, Some(ERROR_IO_DEVICE));
        #[cfg(target_os = "linux")]
        {
            assert!(!error.message.contains("Win32"), "{}", error.message);
            assert!(
                !error.message.contains("ERROR_IO_DEVICE"),
                "Linux 诊断不得泄漏 ERROR_* 名称：{}",
                error.message
            );
            assert!(error.message.contains("错误码 1117"), "{}", error.message);
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(
                error.message,
                ProbeError::from_win32(ERROR_IO_DEVICE, "IOCTL_CDROM_READ_TOC_EX(Format 5)")
                    .message
            );
        }
    }

    // ─── 后端 Mock 端到端（全程不碰真实设备）────────────────────────

    #[test]
    fn probe_happy_path_uses_mock_and_reads_all_stages() {
        let factory = happy_factory();
        let backend = Win32CdProbe::with_factory(factory);
        // C9：Windows 把 'f' 归一化为 'F'；Linux 槽位 'f' 必须保持 'f'（/dev/sr15）。
        #[cfg(target_os = "linux")]
        let expected_letter = 'f';
        #[cfg(not(target_os = "linux"))]
        let expected_letter = 'F';
        let report = backend.probe('f', &ProbeOptions::default()).unwrap();
        assert_eq!(report.drive_letter, expected_letter);
        assert_eq!(report.toc.len(), 3);
        assert_eq!(report.toc.audio_track_count(), 3);
        // 身份 + offset（BDR-UD04 → +667）。
        let identity = report.identity.as_ref().unwrap();
        assert_eq!(identity.vendor, "PIONEER");
        assert_eq!(identity.product, "BD-RW   BDR-UD04");
        assert!(identity.is_optical);
        // Full TOC 只做诊断/交叉校验：Toc 的 INDEX 00 仅来自 Format 0 归一化。
        let full = report.full_toc.as_ref().unwrap();
        let calibration = full.calibration.expect("绝对 MSF 应校准成功");
        assert_eq!(calibration.matched_tracks, 3);
        assert_eq!(report.toc.tracks()[0].index00_lba, Some(0));
        assert_eq!(report.toc.tracks()[1].index00_lba, None);
        assert_eq!(report.htoa_candidate_frames(), Some(15_220));
        assert_eq!(report.toc.htoa_candidate().unwrap().frames, 15_220);
        assert!(!report.is_multi_session());
        // CD-TEXT 中文元数据。
        assert_eq!(
            report
                .cd_text
                .as_ref()
                .and_then(|text| text.title.as_deref()),
            Some("久保田利伸")
        );
        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        // offset 匹配。
        let mut record = vec![0u8; crate::cd::offsets::RECORD_SIZE];
        record[0..2].copy_from_slice(&667i16.to_le_bytes());
        let name = b"PIONEER  - BD-RW   BDR-UD04";
        record[2..2 + name.len()].copy_from_slice(name);
        let table = DriveOffsetTable::parse(&record).unwrap();
        assert_eq!(report.match_offset(&table).unwrap().offset, 667);
        // 打开过盘符但从未访问真实设备（MockFactory 记录）。
        assert_eq!(backend.factory().opened_letters(), vec![expected_letter]);
        // 三类 IOCTL 都发过：READ_TOC_EX(0/2/5) + STORAGE_QUERY_PROPERTY。
        assert_eq!(
            backend.factory().read_toc_formats(),
            vec![TOC_FORMAT_STANDARD, TOC_FORMAT_FULL, TOC_FORMAT_CD_TEXT]
        );
        assert!(
            backend
                .factory()
                .ioctl_codes()
                .contains(&IOCTL_STORAGE_QUERY_PROPERTY)
        );
    }

    #[test]
    fn probe_optional_stages_fail_non_fatally() {
        let unavailable = || {
            Err(Win32Error {
                code: ERROR_INVALID_FUNCTION,
                operation: "DeviceIoControl",
            })
        };
        let factory = FormatAwareMockFactory::new()
            .with_standard(Ok(standard_fixture_bytes()))
            .with_full(unavailable())
            .with_cd_text(unavailable())
            .with_storage(Err(Win32Error {
                code: ERROR_IO_DEVICE,
                operation: "DeviceIoControl",
            }));
        let backend = Win32CdProbe::with_factory(factory);
        let report = backend.probe('E', &ProbeOptions::default()).unwrap();
        assert_eq!(report.toc.len(), 3);
        assert!(report.identity.is_none());
        assert!(report.full_toc.is_none());
        assert!(report.cd_text.is_none());
        assert_eq!(report.diagnostics.len(), 3, "{:?}", report.diagnostics);
        let stages: Vec<&str> = report
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.stage)
            .collect();
        assert!(stages.contains(&"identity"));
        assert!(stages.contains(&"fullToc"));
        assert!(stages.contains(&"cdText"));
        // 失败后仍能给出 TOC（HTOA 候选来自 Format 0 归一化）。
        assert_eq!(report.htoa_candidate_frames(), Some(15_220));
    }

    #[test]
    fn probe_malformed_full_toc_and_cd_text_are_non_fatal() {
        let factory = FormatAwareMockFactory::new()
            .with_standard(Ok(standard_fixture_bytes()))
            .with_full(Ok(vec![0xFF; 8]))
            .with_cd_text(Ok(vec![0u8; 6]))
            .with_storage(Ok(vec![0u8; 4]));
        let backend = Win32CdProbe::with_factory(factory);
        let report = backend.probe('E', &ProbeOptions::default()).unwrap();
        assert_eq!(report.toc.len(), 3);
        assert_eq!(report.diagnostics.len(), 3, "{:?}", report.diagnostics);
    }

    #[test]
    fn probe_standard_toc_failure_is_fatal() {
        let factory = FormatAwareMockFactory::new().with_standard(Err(Win32Error {
            code: ERROR_NOT_READY,
            operation: "DeviceIoControl",
        }));
        let backend = Win32CdProbe::with_factory(factory);
        let error = backend.probe('E', &ProbeOptions::default()).unwrap_err();
        // 设备已打开后 IOCTL 报 ERROR_NOT_READY：是真实未就绪，不是无盘/非法盘符。
        assert_eq!(error.kind, ProbeErrorKind::DeviceNotReady);
        assert_eq!(error.code(), "CD_DEVICE_NOT_READY");
    }

    #[test]
    fn probe_open_failure_is_reported() {
        let factory = FormatAwareMockFactory::new()
            .with_open_error(ProbeError::from_win32(ERROR_ACCESS_DENIED, "CreateFileW"));
        let backend = Win32CdProbe::with_factory(factory);
        let error = backend.probe('E', &ProbeOptions::default()).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::AccessDenied);
        assert!(error.message.contains("CreateFileW"));
        assert_eq!(error.code(), "CD_ACCESS_DENIED");
    }

    #[test]
    fn probe_data_disc_is_rejected_with_data_disc_code() {
        let standard = standard_toc_bytes(&[(1, 0, true), (2, 30_000, true)], 60_000);
        let factory = FormatAwareMockFactory::new().with_standard(Ok(standard));
        let backend = Win32CdProbe::with_factory(factory);
        let error = backend.probe('E', &ProbeOptions::default()).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::DataDisc);
        assert_eq!(error.code(), "CD_DATA_DISC");
    }

    #[test]
    fn probe_mixed_mode_with_audio_succeeds() {
        let standard = standard_toc_bytes(&[(1, 0, true), (2, 30_000, false)], 60_000);
        let factory = FormatAwareMockFactory::new().with_standard(Ok(standard));
        let backend = Win32CdProbe::with_factory(factory);
        let report = backend.probe('E', &ProbeOptions::default()).unwrap();
        assert_eq!(report.toc.audio_track_count(), 1);
        assert_eq!(report.toc.data_track_count(), 1);
        assert_eq!(
            report.toc.track(1).map(|track| track.kind),
            Some(TrackKind::Data)
        );
    }

    #[test]
    fn probe_invalid_drive_letter_never_opens_device() {
        let factory = FormatAwareMockFactory::new();
        let backend = Win32CdProbe::with_factory(factory);
        // '1' 是 Linux 合法数字槽位（sr1）；用两平台都非法的 '!' 做主断言。
        let error = backend.probe('!', &ProbeOptions::default()).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::InvalidDrive);
        #[cfg(not(target_os = "linux"))]
        {
            let error = backend.probe('1', &ProbeOptions::default()).unwrap_err();
            assert_eq!(error.kind, ProbeErrorKind::InvalidDrive);
        }
        assert!(backend.factory().opened_letters().is_empty());
        assert_eq!(error.code(), "CD_INVALID_DRIVE");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_probe_and_identity_preserve_lowercase_slot() {
        // C9：/dev/sr10 的槽位是 'a'，绝不能折叠成 Windows 盘符 'A'。
        let factory = FormatAwareMockFactory::new()
            .with_standard(Ok(standard_fixture_bytes()))
            .with_storage(Err(invalid_function()));
        let backend = Win32CdProbe::with_factory(factory);
        let options = ProbeOptions {
            read_drive_identity: false,
            read_full_toc: false,
            read_cd_text: false,
        };
        let report = backend.probe('a', &options).unwrap();
        assert_eq!(report.drive_letter, 'a');
        assert_eq!(backend.factory().opened_letters(), vec!['a']);
        // probe_identity 也必须用 /dev/sr10 打开（'a'），而不是 'A'。
        assert!(backend.probe_identity('a').unwrap().is_none());
        assert_eq!(backend.factory().opened_letters(), vec!['a', 'a']);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_windows_drive_letter_reports_dev_sr_without_windows_path() {
        // P2-4：`cd probe --drive Z` 在 Linux 上不得显示 Windows 路径 `\\.\Z:`；
        // 必须在打开前以 Linux 原生标识错误拒绝（稳定 CD_INVALID_DRIVE，且给出 sr 范围）。
        let error = Win32CdromDevice::open('Z').expect_err("Linux 不接受 Windows 盘符");
        assert_eq!(
            error.kind,
            ProbeErrorKind::InvalidDrive,
            "Windows 盘符不是 Linux 设备节点：{error:?}"
        );
        assert_eq!(error.code(), "CD_INVALID_DRIVE");
        assert!(
            error.message.contains("/dev/sr"),
            "必须给出 Linux 原生设备说明：{}",
            error.message
        );
        assert!(
            error.message.contains("sr0..sr35") || error.message.contains("0..=35"),
            "必须说明 Linux 槽位范围：{}",
            error.message
        );
        assert!(
            !error.message.contains("权限"),
            "非法/不存在设备不得提示权限：{}",
            error.message
        );
        assert!(
            !error.message.contains("\\\\.\\"),
            "错误消息不得包含 Windows 设备路径：{}",
            error.message
        );
        assert!(
            !error.to_string().contains("\\\\.\\"),
            "Display 输出不得包含 Windows 设备路径：{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_toc_conversion_preserves_control_bits_and_msf_contract() {
        use crate::linux_hw::{LinuxCdToc, LinuxTocEntry};
        let toc = LinuxCdToc {
            first_track: 1,
            last_track: 2,
            entries: vec![
                LinuxTocEntry {
                    number: 1,
                    adr: 1,
                    control: 0x0B, // PRE | DCP | 4CH
                    is_data: false,
                    lba: 0,
                },
                LinuxTocEntry {
                    number: 2,
                    adr: 1,
                    control: 0x06, // DCP | Data
                    is_data: true,
                    lba: 15_000,
                },
            ],
            leadout_lba: Some(50_000),
        };
        // READ_TOC_EX Format 0（Msf=0）：大端 LBA，control 全量保留。
        let lba_bytes = linux_toc_response_bytes(&toc, false);
        let parsed = parse_standard_toc_response(&lba_bytes).unwrap();
        assert_eq!(
            parsed
                .tracks()
                .map(|entry| entry.control)
                .collect::<Vec<_>>(),
            vec![0x0B, 0x06]
        );
        let rebuilt = standard_toc_to_toc(&parsed).unwrap();
        assert!(rebuilt.track(1).unwrap().has_pre_emphasis());
        assert!(rebuilt.track(1).unwrap().is_four_channel());
        assert!(rebuilt.track(2).unwrap().copy_permitted());
        assert_eq!(rebuilt.track(2).unwrap().kind, TrackKind::Data);

        // 传统 IOCTL（Msf=1）：地址必须是 [0, M, S, F]（含 +150 lead-in）。
        let msf_bytes = linux_toc_response_bytes(&toc, true);
        let address = TOC_HEADER_BYTES + 4;
        assert_eq!(&msf_bytes[address..address + 4], &[0, 0, 2, 0]);
        let parsed_msf = parse_standard_toc_response_msf(&msf_bytes).unwrap();
        assert_eq!(
            parsed_msf
                .tracks()
                .map(|entry| entry.lba)
                .collect::<Vec<_>>(),
            vec![0, 15_000]
        );
        assert_eq!(parsed_msf.leadout_lba, Some(50_000));
    }

    #[test]
    fn probe_options_can_skip_optional_stages() {
        let factory = FormatAwareMockFactory::new().with_standard(Ok(standard_fixture_bytes()));
        let backend = Win32CdProbe::with_factory(factory);
        let options = ProbeOptions {
            read_drive_identity: false,
            read_full_toc: false,
            read_cd_text: false,
        };
        let report = backend.probe('E', &options).unwrap();
        assert!(report.identity.is_none());
        assert!(report.full_toc.is_none());
        assert!(report.cd_text.is_none());
        assert!(report.diagnostics.is_empty());
        assert_eq!(
            backend.factory().read_toc_formats(),
            vec![TOC_FORMAT_STANDARD]
        );
        assert_eq!(
            backend.factory().ioctl_codes(),
            vec![IOCTL_CDROM_READ_TOC_EX]
        );
    }

    #[test]
    fn probe_backend_is_object_safe() {
        let backend: Box<dyn CdProbeBackend> =
            Box::new(Win32CdProbe::with_factory(happy_factory()));
        let report = backend.probe('F', &ProbeOptions::default()).unwrap();
        assert_eq!(report.toc.len(), 3);
        assert!(report.identity.is_some());
        // 直接经 `&dyn CdProbeBackend` 调用（命令层接入路径）。
        let dynamic: &dyn CdProbeBackend = backend.as_ref();
        assert!(dynamic.probe('F', &ProbeOptions::default()).is_ok());
    }

    // ─── R78：TOC 回退链 / 空白可写 / 视频盘 ─────────────────────────

    fn invalid_function() -> Win32Error {
        Win32Error {
            code: ERROR_INVALID_FUNCTION,
            operation: "mock",
        }
    }

    #[test]
    fn constants_for_legacy_toc_session_cdb_are_stable() {
        assert_eq!(IOCTL_CDROM_READ_TOC, 0x0002_4000);
        assert_eq!(TOC_FORMAT_SESSION, 1);
        assert_eq!(
            scsi_read_toc_cdb(0x0400),
            [0x43, 0, 0, 0, 0, 0, 0, 0x04, 0x00, 0]
        );
        assert_eq!(
            scsi_get_configuration_cdb(8),
            [0x46, 0x02, 0, 0, 0, 0, 0, 0, 8, 0]
        );
        // 8 字节 GET CONFIGURATION 头：DataLength(4) + Reserved(2) + CurrentProfile(2)。
        assert_eq!(
            parse_current_profile_response(&[0, 0, 0, 4, 0, 0, 0x00, 0x0A]).unwrap(),
            0x000A
        );
        assert!(parse_current_profile_response(&[0, 0, 0]).is_err());
    }

    #[test]
    fn legacy_read_toc_is_used_when_format0_unsupported() {
        // 真机 ASUS USB 桥：READ_TOC_EX(Format 0) → ERROR_INVALID_FUNCTION，
        // 必须自动回退到传统 IOCTL_CDROM_READ_TOC 而不是直接报「不支持」。
        // C8：传统 IOCTL 的 Address 是二进制 MSF，不是大端 LBA。
        let factory = FormatAwareMockFactory::new()
            .with_standard(Err(invalid_function()))
            .with_legacy(Ok(standard_toc_msf_bytes(
                &[(1, 15_220, false), (2, 34_869, false), (3, 60_000, false)],
                90_000,
            )))
            .with_full(Ok(full_fixture_bytes(MsfConvention::Absolute)))
            .with_cd_text(Ok(cd_text_fixture()))
            .with_storage(Ok(identity_fixture()));
        let backend = Win32CdProbe::with_factory(factory);
        let report = backend
            .probe('G', &ProbeOptions::default())
            .expect("传统 READ_TOC 回退应成功");
        assert_eq!(report.toc.len(), 3);
        assert_eq!(report.toc.audio_track_count(), 3);
        // MSF 正确解码：Track 1 = LBA 15220，Track 2 = LBA 34869。
        assert_eq!(
            report.toc.track(1).map(|track| track.start_lba),
            Some(15_220)
        );
        assert_eq!(
            report.toc.track(2).map(|track| track.start_lba),
            Some(34_869)
        );
        assert_eq!(report.toc.leadout_lba(), 90_000);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.stage == "toc"
                    && diagnostic.message.contains("传统 READ_TOC")),
            "{:?}",
            report.diagnostics
        );
        // 已实际尝试过传统 IOCTL（顺序：身份查询 → Format 0 → 传统）。
        assert_eq!(
            backend.factory().ioctl_codes()[..3],
            [
                IOCTL_STORAGE_QUERY_PROPERTY,
                IOCTL_CDROM_READ_TOC_EX,
                IOCTL_CDROM_READ_TOC
            ]
        );
    }

    #[test]
    fn legacy_not_ready_after_format0_unsupported_is_not_overwritten_as_unsupported() {
        let mut device = mock_toc_device(MockResponses {
            standard: Err(invalid_function()),
            legacy: Err(Win32Error {
                code: ERROR_NOT_READY,
                operation: "IOCTL_CDROM_READ_TOC",
            }),
            ..MockResponses::default()
        });
        let error = read_standard_toc_ioctl_with_fallback(&mut device).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::DeviceNotReady);
        assert_eq!(error.code(), "CD_DEVICE_NOT_READY");
        assert_ne!(error.code(), "CD_IOCTL_UNSUPPORTED");
        assert!(
            error.message.contains("READ_TOC_EX(Format 0)"),
            "终态错误仍应说明此前的回退尝试：{}",
            error.message
        );
        // 传统 READ_TOC 的 NOT_READY 是终态，不再尝试 Format 1/2。
        assert_eq!(*device.formats.lock().unwrap(), vec![TOC_FORMAT_STANDARD]);
        assert_eq!(
            *device.ioctl_codes.lock().unwrap(),
            vec![IOCTL_CDROM_READ_TOC_EX, IOCTL_CDROM_READ_TOC]
        );
    }

    #[test]
    fn session_not_ready_after_unsupported_standard_routes_is_not_overwritten() {
        let mut device = mock_toc_device(MockResponses {
            standard: Err(invalid_function()),
            legacy: Err(invalid_function()),
            session: Err(Win32Error {
                code: ERROR_NOT_READY,
                operation: "mock session info",
            }),
            ..MockResponses::default()
        });
        let error = read_standard_toc_ioctl_with_fallback(&mut device).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::DeviceNotReady);
        assert_eq!(error.code(), "CD_DEVICE_NOT_READY");
        assert_eq!(
            *device.formats.lock().unwrap(),
            vec![TOC_FORMAT_STANDARD, TOC_FORMAT_SESSION]
        );
    }

    #[test]
    fn full_toc_not_ready_after_unsupported_standard_routes_is_not_overwritten() {
        let mut device = mock_toc_device(MockResponses {
            standard: Err(invalid_function()),
            legacy: Err(invalid_function()),
            session: Ok(session_info_bytes(1, 1)),
            full: Err(Win32Error {
                code: ERROR_NOT_READY,
                operation: "mock full toc",
            }),
            ..MockResponses::default()
        });
        let error = read_standard_toc_ioctl_with_fallback(&mut device).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::DeviceNotReady);
        assert_eq!(error.code(), "CD_DEVICE_NOT_READY");
        assert_eq!(
            *device.formats.lock().unwrap(),
            vec![
                TOC_FORMAT_STANDARD,
                TOC_FORMAT_SESSION,
                TOC_FORMAT_FULL
            ]
        );
    }

    #[test]
    fn all_toc_routes_io_error_preserves_cd_io_error() {
        let io_error = || Win32Error {
            code: ERROR_IO_DEVICE,
            operation: "mock ioctl",
        };
        let mut device = mock_toc_device(MockResponses {
            standard: Err(io_error()),
            legacy: Err(io_error()),
            session: Err(io_error()),
            full: Err(io_error()),
            ..MockResponses::default()
        });
        let error = read_standard_toc_ioctl_with_fallback(&mut device).unwrap_err();
        assert_eq!(error.kind, ProbeErrorKind::Io);
        assert_eq!(error.code(), "CD_IO_ERROR");
        assert_ne!(error.code(), "CD_IOCTL_UNSUPPORTED");
        assert!(error.message.contains("已依次尝试"), "{}", error.message);
    }

    #[test]
    fn scsi_fallback_fatal_error_is_not_overwritten_as_ioctl_unsupported() {
        for (kind, code) in [
            (ProbeErrorKind::InvalidDrive, "CD_INVALID_DRIVE"),
            (ProbeErrorKind::NoMedia, "CD_NO_DISC"),
            (ProbeErrorKind::DeviceNotReady, "CD_DEVICE_NOT_READY"),
            (ProbeErrorKind::AccessDenied, "CD_ACCESS_DENIED"),
            (ProbeErrorKind::DeviceBusy, "CD_DEVICE_BUSY"),
            (ProbeErrorKind::Io, "CD_IO_ERROR"),
        ] {
            let backend = Win32CdProbe::with_factory_and_scsi(
                FormatAwareMockFactory::new(),
                Arc::new(move |_letter| {
                    Err(ProbeError::new(kind, "mock SCSI READ TOC 失败"))
                }),
                Arc::new(|_letter| None),
            );
            let error = backend.probe('G', &ProbeOptions::default()).unwrap_err();
            assert_eq!(error.kind, kind);
            assert_eq!(error.code(), code);
            assert_ne!(error.code(), "CD_IOCTL_UNSUPPORTED");
        }
    }

    #[test]
    fn full_toc_rebuild_is_used_when_standard_routes_unsupported() {
        let factory = FormatAwareMockFactory::new()
            .with_standard(Err(invalid_function()))
            .with_legacy(Err(invalid_function()))
            .with_session(Ok(session_info_bytes(1, 1)))
            .with_full(Ok(full_fixture_bytes(MsfConvention::Absolute)))
            .with_cd_text(Err(invalid_function()))
            .with_storage(Err(invalid_function()));
        let backend = Win32CdProbe::with_factory(factory);
        let report = backend
            .probe('G', &ProbeOptions::default())
            .expect("Full TOC 回退重建应成功");
        assert!(report.toc.audio_track_count() >= 1);
        assert!(report.toc.leadout_lba() > 0);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.stage == "toc"
                    && diagnostic.message.contains("Full TOC 重建")),
            "{:?}",
            report.diagnostics
        );
        assert_eq!(report.toc.len(), standard_fixture().tracks().count());
    }

    #[test]
    fn full_toc_to_standard_rebuilds_absolute_lba_and_tracks() {
        let rebuilt = full_toc_to_standard_toc(&full_fixture(MsfConvention::Absolute)).unwrap();
        assert_eq!(rebuilt.first_track, 1);
        assert!(!rebuilt.is_empty());
        assert_eq!(rebuilt.audio_track_count(), rebuilt.tracks().count());
        let toc = standard_toc_to_toc(&rebuilt).unwrap();
        let expected = standard_fixture();
        assert_eq!(toc.len(), expected.tracks().count());
        assert_eq!(Some(toc.leadout_lba()), expected.leadout_lba);
    }

    /// CD-Extra Full TOC：Session 1 音频 + Session 2 数据。
    fn cd_extra_full_toc(convention: MsfConvention) -> FullTocData {
        let bytes = full_toc_bytes(
            &[
                (
                    1,
                    vec![
                        FullTrackSpec {
                            number: 1,
                            index01_lba: 0,
                            is_data: false,
                        },
                        FullTrackSpec {
                            number: 2,
                            index01_lba: 15_000,
                            is_data: false,
                        },
                    ],
                ),
                (
                    2,
                    vec![FullTrackSpec {
                        number: 3,
                        index01_lba: 100_000,
                        is_data: true,
                    }],
                ),
            ],
            &[(1, 45_000), (2, 200_000)],
            convention,
        );
        parse_full_toc_response(&bytes).unwrap()
    }

    #[test]
    fn full_toc_to_standard_aggregates_all_sessions_for_cd_extra() {
        // M7：不能只看首 session——CD-Extra 的 Session 2 数据轨必须保留，
        // lead-out 取末 session（200000），last_track 取跨 session 最大值 3。
        let rebuilt =
            full_toc_to_standard_toc(&cd_extra_full_toc(MsfConvention::Absolute)).unwrap();
        assert_eq!(rebuilt.first_track, 1);
        assert_eq!(rebuilt.last_track, 3);
        let numbers: Vec<u8> = rebuilt.tracks().map(|entry| entry.track_number).collect();
        assert_eq!(numbers, vec![1, 2, 3]);
        let lbas: Vec<u32> = rebuilt.tracks().map(|entry| entry.lba).collect();
        assert_eq!(lbas, vec![0, 15_000, 100_000]);
        assert_eq!(rebuilt.leadout_lba, Some(200_000));
        assert_eq!(rebuilt.audio_track_count(), 2);
        assert_eq!(rebuilt.data_track_count(), 1);
        // 数据轨 control（bit2）不能丢；构造 Toc 后仍可区分音轨/数据轨。
        let toc = standard_toc_to_toc(&rebuilt).unwrap();
        assert_eq!(toc.track(3).map(|track| track.kind), Some(TrackKind::Data));
        assert_eq!(toc.track(3).map(|track| track.control), Some(0x04));
        assert_eq!(toc.leadout_lba(), 200_000);
    }

    #[test]
    fn full_toc_to_standard_keeps_relative_lba_when_any_track_below_origin() {
        // M7 口径修复：只要有一轨原始帧 < 150（Track 1 = 0，程序区相对口径），
        // 就绝不能对 Track 2+ 再扣 150。
        let rebuilt =
            full_toc_to_standard_toc(&cd_extra_full_toc(MsfConvention::ProgramRelative)).unwrap();
        let lbas: Vec<u32> = rebuilt.tracks().map(|entry| entry.lba).collect();
        assert_eq!(lbas, vec![0, 15_000, 100_000]);
        assert_eq!(rebuilt.leadout_lba, Some(200_000));
        assert_eq!(rebuilt.last_track, 3);
    }

    #[test]
    fn single_session_mixed_disc_audio_leadout_uses_data_track_start() {
        // 单 session 混合盘：Audio Track 1 (0) + Data Track 2 (15000, Session 1)，
        // 无 11400 帧多会话间隙 → 音频区 lead-out 必须是 15000，而不是 3600。
        let standard = parse_standard_toc_response(&standard_toc_bytes(
            &[(1, 0, false), (2, 15_000, true)],
            20_000,
        ))
        .unwrap();
        let toc = standard_toc_to_toc(&standard).unwrap();
        assert_eq!(toc.audio_leadout_lba(), None);

        let full = parse_full_toc_response(&full_toc_bytes(
            &[(
                1,
                vec![
                    FullTrackSpec {
                        number: 1,
                        index01_lba: 0,
                        is_data: false,
                    },
                    FullTrackSpec {
                        number: 2,
                        index01_lba: 15_000,
                        is_data: true,
                    },
                ],
            )],
            &[(1, 20_000)],
            MsfConvention::Absolute,
        ))
        .unwrap();
        let info = build_full_toc_info(&full, &standard);
        assert!(!info.is_multi_session());
        assert_eq!(
            full_toc_audio_leadout_override(&full, &toc, &info),
            Some(15_000)
        );
        let toc = toc.with_audio_leadout_override(15_000).unwrap();
        assert_eq!(toc.audio_leadout_lba(), Some(15_000));
        assert_eq!(toc.audio_track_length_frames(0), Some(15_000));
    }

    #[test]
    fn probe_single_session_mixed_disc_sets_exact_audio_leadout() {
        let factory = FormatAwareMockFactory::new()
            .with_standard(Ok(standard_toc_bytes(
                &[(1, 0, false), (2, 15_000, true)],
                20_000,
            )))
            .with_full(Ok(full_toc_bytes(
                &[(
                    1,
                    vec![
                        FullTrackSpec {
                            number: 1,
                            index01_lba: 0,
                            is_data: false,
                        },
                        FullTrackSpec {
                            number: 2,
                            index01_lba: 15_000,
                            is_data: true,
                        },
                    ],
                )],
                &[(1, 20_000)],
                MsfConvention::Absolute,
            )));
        let backend = Win32CdProbe::with_factory(factory);
        let report = backend.probe('G', &ProbeOptions::default()).unwrap();
        assert_eq!(report.toc.audio_leadout_lba(), Some(15_000));
        assert_eq!(report.toc.audio_track_length_frames(0), Some(15_000));
        assert!(
            report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.stage == "fullToc"
                    && diagnostic.message.contains("音频区 lead-out")
                    && diagnostic.message.contains("15000")),
            "{:?}",
            report.diagnostics
        );
    }

    /// 构造 CD-Extra Full TOC（Session 1 音频 + Session 2 数据）。
    fn cd_extra_audio_leadout_full_toc(session1_leadout: u32) -> FullTocData {
        parse_full_toc_response(&full_toc_bytes(
            &[
                (
                    1,
                    vec![FullTrackSpec {
                        number: 1,
                        index01_lba: 0,
                        is_data: false,
                    }],
                ),
                (
                    2,
                    vec![FullTrackSpec {
                        number: 2,
                        index01_lba: 26_400,
                        is_data: true,
                    }],
                ),
            ],
            &[(1, session1_leadout), (2, 50_000)],
            MsfConvention::Absolute,
        ))
        .unwrap()
    }

    fn cd_extra_standard_toc() -> StandardTocData {
        parse_standard_toc_response(&standard_toc_bytes(
            &[(1, 0, false), (2, 26_400, true)],
            50_000,
        ))
        .unwrap()
    }

    #[test]
    fn cd_extra_session1_leadout_a2_sets_audio_leadout() {
        // Session 1 0xA2 = 15000（MSF 15150）→ 音频区 lead-out 15000；
        // 但 15000 == 26400 − 11400，单看相等无法证明 override 生效，因此再用
        // 14500（与经验回推不同）证明真的采用 Session 1 0xA2。
        let standard = cd_extra_standard_toc();
        let toc = standard_toc_to_toc(&standard).unwrap();
        let full = cd_extra_audio_leadout_full_toc(15_000);
        let info = build_full_toc_info(&full, &standard);
        assert!(info.is_multi_session());
        assert_eq!(
            full_toc_audio_leadout_override(&full, &toc, &info),
            Some(15_000)
        );
        assert_eq!(
            toc.clone()
                .with_audio_leadout_override(15_000)
                .unwrap()
                .audio_leadout_lba(),
            Some(15_000)
        );
        let full = cd_extra_audio_leadout_full_toc(14_500);
        let info = build_full_toc_info(&full, &standard);
        assert_eq!(
            full_toc_audio_leadout_override(&full, &toc, &info),
            Some(14_500),
            "多 session 盘必须用 Session 1 0xA2，而不是 下一轨 − 11400"
        );

        let factory = FormatAwareMockFactory::new()
            .with_standard(Ok(standard_toc_bytes(
                &[(1, 0, false), (2, 26_400, true)],
                50_000,
            )))
            .with_full(Ok(full_toc_bytes(
                &[
                    (
                        1,
                        vec![FullTrackSpec {
                            number: 1,
                            index01_lba: 0,
                            is_data: false,
                        }],
                    ),
                    (
                        2,
                        vec![FullTrackSpec {
                            number: 2,
                            index01_lba: 26_400,
                            is_data: true,
                        }],
                    ),
                ],
                &[(1, 15_000), (2, 50_000)],
                MsfConvention::Absolute,
            )));
        let report = Win32CdProbe::with_factory(factory)
            .probe('G', &ProbeOptions::default())
            .unwrap();
        assert_eq!(report.toc.audio_leadout_lba(), Some(15_000));
        assert_eq!(report.toc.audio_track_length_frames(0), Some(15_000));
        assert!(report.full_toc.as_ref().unwrap().is_multi_session());
    }

    #[test]
    fn trailing_data_probe_without_full_toc_keeps_audio_boundary_unknown() {
        let factory = FormatAwareMockFactory::new().with_standard(Ok(standard_toc_bytes(
            &[(1, 0, false), (2, 15_000, true)],
            20_000,
        )));
        let report = Win32CdProbe::with_factory(factory)
            .probe('G', &ProbeOptions::default())
            .unwrap();
        assert!(report.full_toc.is_none());
        assert_eq!(report.toc.audio_leadout_lba(), None);
        assert_eq!(report.toc.audio_track_length_frames_by_number(1), None);
    }

    #[test]
    fn partial_full_toc_can_prove_the_audio_session_boundary() {
        let standard = cd_extra_standard_toc();
        let toc = standard_toc_to_toc(&standard).unwrap();
        let mut full = cd_extra_audio_leadout_full_toc(15_000);
        full.descriptors.retain(|descriptor| descriptor.session == 1);
        let info = build_full_toc_info(&full, &standard);
        assert_eq!(
            full_toc_audio_leadout_override(&full, &toc, &info),
            Some(15_000)
        );
        full.descriptors
            .retain(|descriptor| descriptor.point != POINT_LAST_TRACK);
        let info = build_full_toc_info(&full, &standard);
        assert_eq!(full_toc_audio_leadout_override(&full, &toc, &info), None);
    }

    #[test]
    fn cd_extra_requires_full_toc_positions_to_match_standard_toc() {
        let standard = cd_extra_standard_toc();
        let toc = standard_toc_to_toc(&standard).unwrap();
        let mut full = cd_extra_audio_leadout_full_toc(15_000);
        let data_track = full
            .descriptors
            .iter_mut()
            .find(|descriptor| descriptor.point == 2)
            .unwrap();
        data_track.msf_frames = Some(26_401 + MSF_LBA_ORIGIN_FRAMES);
        let info = build_full_toc_info(&full, &standard);
        assert!(info.calibration.is_some());
        assert_eq!(full_toc_audio_leadout_override(&full, &toc, &info), None);
    }

    #[test]
    fn full_toc_to_standard_rejects_empty_full_toc() {
        let data = FullTocData {
            first_complete_session: 0,
            last_complete_session: 0,
            descriptors: Vec::new(),
        };
        assert_eq!(
            full_toc_to_standard_toc(&data).unwrap_err().kind,
            ProbeErrorKind::MalformedResponse
        );
    }

    #[test]
    fn session_info_without_sessions_is_blank_media() {
        // Format 1 明确没有完整 session → 空白/未写入介质。
        let factory = FormatAwareMockFactory::new()
            .with_standard(Err(invalid_function()))
            .with_legacy(Err(invalid_function()))
            .with_session(Ok(session_info_bytes(0, 0)));
        let backend = Win32CdProbe::with_factory(factory);
        let error = backend
            .probe('G', &ProbeOptions::default())
            .expect_err("无 session 应报空白可写介质");
        assert_eq!(error.kind, ProbeErrorKind::BlankWritable);
        assert_eq!(error.code(), "CD_NO_AUDIO_TRACKS");
        assert!(error.message.contains("空白可写介质"), "{}", error.message);
        assert!(error.message.contains("不是 Audio CD"), "{}", error.message);
    }

    #[test]
    fn all_toc_routes_unsupported_reports_actionable_ioctl_error() {
        let factory = FormatAwareMockFactory::new()
            .with_standard(Err(invalid_function()))
            .with_legacy(Err(invalid_function()))
            .with_session(Err(invalid_function()))
            .with_full(Err(invalid_function()));
        let backend = Win32CdProbe::with_factory(factory);
        let error = backend
            .probe('G', &ProbeOptions::default())
            .expect_err("所有路径不支持应报错");
        assert_eq!(error.kind, ProbeErrorKind::IoctlUnsupported);
        assert_eq!(error.code(), "CD_IOCTL_UNSUPPORTED");
        assert!(error.message.contains("已依次尝试"), "{}", error.message);
        assert!(
            error.message.contains("空白可写 CD-RW"),
            "错误必须给可行动作：{}",
            error.message
        );
    }

    #[test]
    fn blank_cd_rw_via_scsi_fallback_is_blank_not_audio_candidate() {
        // 真机分支：IOCTL 全部不支持；SCSI READ TOC 返回空 TOC；
        // SCSI GET CONFIGURATION profile = CD-RW(0x000A) → 空白可写 CD-RW。
        let factory = FormatAwareMockFactory::new()
            .with_standard(Err(invalid_function()))
            .with_legacy(Err(invalid_function()))
            .with_session(Err(invalid_function()))
            .with_full(Err(invalid_function()));
        let backend = Win32CdProbe::with_factory_and_scsi(
            factory,
            Arc::new(|_letter| {
                Ok(StandardTocData {
                    first_track: 1,
                    last_track: 0,
                    entries: Vec::new(),
                    leadout_lba: None,
                })
            }),
            Arc::new(|_letter| Some(0x000A)),
        );
        let error = backend
            .probe('G', &ProbeOptions::default())
            .expect_err("空白 CD-RW 应报 CD_NO_AUDIO_TRACKS");
        assert_eq!(error.kind, ProbeErrorKind::BlankWritable);
        assert_eq!(error.code(), "CD_NO_AUDIO_TRACKS");
        assert!(error.message.contains("空白可写介质"), "{}", error.message);
        assert!(error.message.contains("0x000A"), "{}", error.message);
        assert!(
            !error.message.contains("可能是 Audio CD"),
            "不得把空白 CD-RW 说成 Audio CD 候选：{}",
            error.message
        );
    }

    #[test]
    fn video_disc_is_reported_as_cd_video_disc_not_data_cd() {
        // 真机 F: UHD 盘：READ TOC 把视频轨报成数据轨；profile = BD-ROM(0x0040)。
        let data_only = standard_toc_bytes(&[(1, 0, true), (2, 30_000, true)], 60_000);
        let factory = FormatAwareMockFactory::new()
            .with_standard(Ok(data_only))
            .with_full(Err(invalid_function()))
            .with_cd_text(Err(invalid_function()))
            .with_storage(Err(invalid_function()));
        let backend = Win32CdProbe::with_factory_and_scsi(
            factory,
            Arc::new(|_letter| Err(ProbeError::new(ProbeErrorKind::IoctlUnsupported, "mock"))),
            Arc::new(|_letter| Some(0x0040)),
        );
        let error = backend
            .probe('F', &ProbeOptions::default())
            .expect_err("视频盘应报 CD_VIDEO_DISC");
        assert_eq!(error.kind, ProbeErrorKind::VideoDisc);
        assert_eq!(error.code(), "CD_VIDEO_DISC");
        assert!(error.message.contains("不是 Audio CD"), "{}", error.message);
        assert!(
            error.message.contains("0x0040"),
            "文案应包含 profile：{}",
            error.message
        );
    }

    #[test]
    fn data_cd_still_reports_data_disc_with_cd_profile() {
        let data_only = standard_toc_bytes(&[(1, 0, true), (2, 30_000, true)], 60_000);
        let factory = FormatAwareMockFactory::new()
            .with_standard(Ok(data_only))
            .with_full(Err(invalid_function()))
            .with_cd_text(Err(invalid_function()))
            .with_storage(Err(invalid_function()));
        let backend = Win32CdProbe::with_factory_and_scsi(
            factory,
            Arc::new(|_letter| Err(ProbeError::new(ProbeErrorKind::IoctlUnsupported, "mock"))),
            Arc::new(|_letter| Some(0x0008)),
        );
        let error = backend
            .probe('G', &ProbeOptions::default())
            .expect_err("数据 CD 应报 CD_DATA_DISC");
        assert_eq!(error.code(), "CD_DATA_DISC");
    }

    #[test]
    fn media_hint_separates_audio_data_blank_and_video() {
        let audio = parse_standard_toc_response(&standard_fixture_bytes()).unwrap();
        assert_eq!(
            media_hint_from_toc_and_profile(Some(&audio), None),
            MediaHint::AudioCd
        );
        let data_only =
            parse_standard_toc_response(&standard_toc_bytes(&[(1, 0, true)], 30_000)).unwrap();
        assert_eq!(
            media_hint_from_toc_and_profile(Some(&data_only), Some(0x0008)),
            MediaHint::DataCd
        );
        assert_eq!(
            media_hint_from_toc_and_profile(Some(&data_only), Some(0x0040)),
            MediaHint::VideoDisc {
                profile: Some(0x0040)
            }
        );
        let empty = StandardTocData {
            first_track: 1,
            last_track: 0,
            entries: Vec::new(),
            leadout_lba: None,
        };
        assert_eq!(
            media_hint_from_toc_and_profile(Some(&empty), Some(0x000A)),
            MediaHint::BlankWritable {
                profile: Some(0x000A)
            }
        );
        assert_eq!(
            media_hint_from_toc_and_profile(None, Some(0x000A)),
            MediaHint::BlankWritable {
                profile: Some(0x000A)
            }
        );
        assert_eq!(
            media_hint_from_toc_and_profile(None, None),
            MediaHint::Unknown
        );
        assert_eq!(
            media_hint_from_toc_and_profile(None, Some(0x0008)),
            MediaHint::Unknown
        );
        assert!(profile_is_writable(0x000A));
        assert!(!profile_is_writable(0x0008));
        assert_eq!(
            MediaHint::BlankWritable { profile: None }.label_zh(),
            "空白可写介质"
        );
        assert_eq!(TocReadSource::LegacyReadToc.as_str(), "legacyReadToc");
        assert_eq!(
            TocReadSource::ScsiReadToc.label_zh(),
            "SCSI READ TOC(0x43) 回退"
        );
    }

    #[test]
    fn parse_session_info_detects_no_sessions_and_valid_sessions() {
        assert_eq!(
            parse_session_info_response(&session_info_bytes(1, 2)).unwrap(),
            Some((1, 2))
        );
        assert_eq!(
            parse_session_info_response(&session_info_bytes(0, 0)).unwrap(),
            None
        );
        assert_eq!(
            parse_session_info_response(&session_info_bytes(2, 1)).unwrap(),
            None
        );
        assert!(parse_session_info_response(&[]).is_err());
    }
}
