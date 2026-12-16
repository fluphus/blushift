//! Windows SPTI（SCSI Pass-Through Interface）传输层：kernel32 raw FFI，不新增 crate。
//!
//! 链路与官方 Pioneer BD Drive Utility / `PioneerPureReadTool.ps1` 完全一致：
//!
//! ```text
//! CreateFileW("\\\\.\\<盘符>:", GENERIC_READ|GENERIC_WRITE, FILE_SHARE_READ|FILE_SHARE_WRITE)
//!   → IOCTL_STORAGE_QUERY_PROPERTY（查询 HBA AlignmentMask，仅用于 DataBuffer 对齐）
//!   → DeviceIoControl(h, IOCTL_SCSI_PASS_THROUGH_DIRECT (0x0004D014), SPTD + Sense)
//!   → CloseHandle(h)
//! ```
//!
//! # `SCSI_PASS_THROUGH_DIRECT` 布局（`ntddscsi.h`）
//!
//! | 偏移(x64) | 字段 | 说明 |
//! |---|---|---|
//! | 0 | `Length` | 结构体自身长度：x64=56（0x38）、x86=44（0x2C） |
//! | 2 | `ScsiStatus` | 传出：SCSI 状态字节（0=成功） |
//! | 3..8 | `PathId`/`TargetId`/`Lun`/`CdbLength`/`SenseInfoLength`/`DataIn` | CDB 长度≤16；`DataIn` 0=OUT/1=IN/2=无数据 |
//! | 12 | `DataTransferLength` | 传入：请求字节数；传出：驱动上报的实际传输字节数 |
//! | 16 | `TimeOutValue` | 秒；官方工具用 360 |
//! | 24 | `DataBuffer` | 数据缓冲指针（x64 指针 8 字节，故 20..24 为填充） |
//! | 32 | `SenseInfoOffset` | 相对 IO 缓冲起始的 Sense 偏移；本项目 = 结构体长度 |
//! | 36 | `Cdb[16]` | 12 字节 CDB 用前 12 字节，其余为 0 |
//!
//! 结构体之后必须紧跟 Sense 缓冲（本模块用 `#[repr(C, align(8))] SptiBuffer`
//! 保证两者连续且指针按 8 字节对齐）。**布局错误会让 `DeviceIoControl` 返回
//! Win32 5/1306**，因此本文件用 `const` 断言 + 单测双重锁定布局。
//!
//! # `DataBuffer` 对齐（bounce buffer）
//!
//! `IOCTL_SCSI_PASS_THROUGH_DIRECT` 直接使用调用方 `DataBuffer` 指针，Windows 要求它满足
//! 底层 HBA 的 `STORAGE_ADAPTER_DESCRIPTOR.AlignmentMask`（常见 4/8/16/512 字节，部分
//! RAID/USB-SATA 桥更高）。Rust 切片不保证任何对齐，因此 [`SptiDevice::open_path`] 会通过
//! `IOCTL_STORAGE_QUERY_PROPERTY(StorageAdapterProperty)` 查询 `AlignmentMask`，得到
//! `max(mask+1, 512)` 作为要求；[`SptiTransport::transfer`] 在调用方缓冲不满足对齐时自动
//! 走内部**页对齐 bounce buffer**，DATA-IN 完成后拷回，调用方无需关心对齐。
//! `DataDirection::None` 且数据非空属于请求矛盾，直接拒绝（[`SptiError::InvalidRequest`]）。
//!
//! # 并发安全
//!
//! [`SptiDevice`] **不是 `Sync`**（内部 `PhantomData<Cell<()>>` 限定，见编译期断言）：
//! 底层句柄以同步模式打开，多线程共享 `&SptiDevice` 会静默串行化并可能把
//! `write → readback` 的原子序列打断。所有 I/O 方法同时要求 `&mut self`，因此一次
//! 写后读回序列持有独占借用，不会被其它线程穿插。
//!
//! # 错误映射（[`SptiError`]）
//!
//! - `ERROR_ACCESS_DENIED (5)` → [`SptiError::AccessDenied`]：SPTI 需要管理员权限，
//!   主程序 asInvoker，只有提权后的 `blushift-drive-helper.exe` 可以发这些命令；
//! - `ERROR_INVALID_FUNCTION (1)` / `ERROR_NOT_SUPPORTED (50)` → [`SptiError::InvalidFunction`]：
//!   设备不支持 SCSI 直通（虚拟光驱/非 CD 设备/被过滤驱动拦截）；
//! - `ERROR_FILE_NOT_FOUND (2)` / `ERROR_PATH_NOT_FOUND (3)` / `ERROR_INVALID_DRIVE (15)` /
//!   `ERROR_NOT_READY (21)` 等 → [`SptiError::DeviceNotReady`]（无此盘符/已拔出/未就绪）；
//! - `ERROR_SHARING_VIOLATION (32)` → [`SptiError::DeviceBusy`]（被其它程序/服务占用）；
//! - `ScsiStatus != 0`（通常同时伴随 `ERROR_IO_DEVICE 1117`）→ [`SptiError::BadStatus`]，
//!   携带 sense key / ASC / ASCQ 与原始 32 字节 Sense；
//! - 其它 Win32 错误 → [`SptiError::Io`]。
//!
//! # 安全与风险
//!
//! 本模块是**通用 CDB 通道**，不自带策略：读取型命令（INQUIRY / READ BUFFER）只读安全；
//! WRITE BUFFER / SET CD SPEED 等写命令是否执行由上层（[`super::pioneer`]）决定并标注风险。
//! 单元测试**不打开任何真实设备**；真实设备 I/O 只在 [`super::probe::probe_drive`] 与
//! 显式写入 API 中发生，`#[ignore]` 只读测试需要环境变量 `BLUSHIFT_SCSI_TEST_DRIVE`。

use core::cell::Cell;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::mem::{offset_of, size_of};
#[cfg(any(windows, test))]
use core::ptr;
use std::alloc::Layout;

/// `IOCTL_SCSI_PASS_THROUGH_DIRECT`：`CTL_CODE(FILE_DEVICE_CONTROLLER(0x04), 0x405,
/// METHOD_BUFFERED(0), FILE_READ_ACCESS|FILE_WRITE_ACCESS(3))`。
pub const IOCTL_SCSI_PASS_THROUGH_DIRECT: u32 = 0x0004_D014;

/// `IOCTL_STORAGE_QUERY_PROPERTY`：`CTL_CODE(FILE_DEVICE_MASS_STORAGE(0x2D), 0x0500,
/// METHOD_BUFFERED(0), FILE_ANY_ACCESS(0))`；用于查询 HBA `AlignmentMask`。
pub const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;

/// `SCSI_PASS_THROUGH_DIRECT` 结构体长度（x64=56 / x86=44），由 `size_of` 计算，不手写魔数。
pub const SCSI_PASS_THROUGH_DIRECT_SIZE: usize = size_of::<ScsiPassThroughDirect>();

/// Sense 缓冲长度（字节）。官方工具用 18，PowerShell 参考实现用 32；本模块用 32
/// （可覆盖 SPC-4 固定/描述符 Sense 格式，且 32 字节保证 x64 下结构与 Sense 连续对齐）。
pub const SENSE_BUFFER_LENGTH: usize = 32;

/// SPTI 超时（秒）。与官方 Pioneer 工具反汇编得到的 0x168（360 秒）一致。
pub const DEFAULT_TIMEOUT_SECONDS: u32 = 360;

/// `DataBuffer` 最小对齐字节数：即使 HBA 未声明对齐要求（`AlignmentMask == 0`），也按
/// 512 字节页对齐分配 bounce buffer，覆盖常见 SATA/USB-SATA 桥要求。
pub const MIN_BUFFER_ALIGNMENT: usize = 512;
/// 可信的 `DataBuffer` 对齐上限（4 KiB）：存储适配器的 `AlignmentMask` 实际不会超过
/// 0xFFF；更大的 mask 视为驱动/桥接芯片异常，保守回退 [`MIN_BUFFER_ALIGNMENT`]。
const MAX_SANE_BUFFER_ALIGNMENT: usize = 4096;

const FILE_DEVICE_CONTROLLER: u32 = 0x0000_0004;
const FILE_DEVICE_MASS_STORAGE: u32 = 0x0000_002D;
const IOCTL_FUNCTION_SCSI_PASS_THROUGH_DIRECT: u32 = 0x0405;
const IOCTL_FUNCTION_STORAGE_QUERY_PROPERTY: u32 = 0x0500;
const METHOD_BUFFERED: u32 = 0;
const FILE_READ_AND_WRITE_ACCESS: u32 = 0x3;
const FILE_ANY_ACCESS: u32 = 0;

/// `STORAGE_PROPERTY_ID::StorageAdapterProperty`（`STORAGE_ADAPTER_DESCRIPTOR`）。
const STORAGE_ADAPTER_PROPERTY: u32 = 1;
/// `STORAGE_QUERY_TYPE::PropertyStandardQuery`。
const PROPERTY_STANDARD_QUERY: u32 = 0;
/// `STORAGE_ADAPTER_DESCRIPTOR.AlignmentMask` 偏移（Version[0] Size[4] MaximumTransferLength[8]
/// MaximumPhysicalPages[12] AlignmentMask[16]）。
const STORAGE_ADAPTER_ALIGNMENT_MASK_OFFSET: usize = 16;
/// 至少要读到 `AlignmentMask` 的 20 字节才算有效响应。
const STORAGE_ADAPTER_DESCRIPTOR_MIN_SIZE: usize = 20;
/// `IOCTL_STORAGE_QUERY_PROPERTY` 输出缓冲长度（足够容纳 x64 `STORAGE_ADAPTER_DESCRIPTOR`）。
const STORAGE_DESCRIPTOR_BUFFER_LENGTH: usize = 64;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;

/// `INVALID_HANDLE_VALUE`（`(HANDLE)-1`）。
const INVALID_HANDLE_VALUE: isize = -1;

/// `SCSI_IOCTL_DATA_OUT`：数据由 host 发往设备（WRITE BUFFER / 写 CDB）。
pub const SCSI_IOCTL_DATA_OUT: u8 = 0;
/// `SCSI_IOCTL_DATA_IN`：数据由设备发往 host（INQUIRY / READ BUFFER）。
pub const SCSI_IOCTL_DATA_IN: u8 = 1;
/// `SCSI_IOCTL_DATA_UNSPECIFIED`：无数据阶段（SET CD SPEED）。
pub const SCSI_IOCTL_DATA_UNSPECIFIED: u8 = 2;

// Win32 错误码（`GetLastError()`）。
/// `ERROR_INVALID_FUNCTION`：设备不支持该 IOCTL（非光驱/虚拟光驱/被拦截）。
pub const ERROR_INVALID_FUNCTION: u32 = 1;
/// `ERROR_FILE_NOT_FOUND`：盘符对应设备不存在（常见于已拔出的 USB 光驱）。
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
/// `ERROR_PATH_NOT_FOUND`：设备路径不存在。
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
/// `ERROR_ACCESS_DENIED`：权限不足（SPTI 需要管理员）。
pub const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_INVALID_DRIVE`：盘符不存在。
pub const ERROR_INVALID_DRIVE: u32 = 15;
/// `ERROR_NOT_READY`：设备未就绪。
pub const ERROR_NOT_READY: u32 = 21;
/// `ERROR_SHARING_VIOLATION`：设备已被其它进程以独占方式占用。
pub const ERROR_SHARING_VIOLATION: u32 = 32;
/// `ERROR_NOT_SUPPORTED`：不支持的操作（如对非 SCSI 设备发直通）。
pub const ERROR_NOT_SUPPORTED: u32 = 50;
/// `ERROR_CALL_NOT_IMPLEMENTED`：未实现（非 Windows 构建的桩）。
pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
/// `ERROR_SEM_TIMEOUT`：SCSI 直通/信号量等待超时（SPTI `TimeOutValue` 到期的常见上报）。
pub const ERROR_SEM_TIMEOUT: u32 = 121;
/// `ERROR_IO_DEVICE`：通用设备 I/O 错误（Linux SG_IO 传输错误沿用同一稳定诊断码）。
pub const ERROR_IO_DEVICE: u32 = 1117;
/// `ERROR_MEDIA_CHANGED`：介质已更换。
pub const ERROR_MEDIA_CHANGED: u32 = 1110;
/// `ERROR_DEVICE_NOT_CONNECTED`：设备已移除。
pub const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
/// `ERROR_TIMEOUT`：I/O 操作超时（通用超时错误）。
pub const ERROR_TIMEOUT: u32 = 1460;

/// 按 Windows SDK `CTL_CODE` 宏计算 IOCTL 控制码（纯函数，单测用）。
pub const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

// 编译期锁定：IOCTL 常量必须等于 Windows SDK 的 CTL_CODE 组合。
const _: () = assert!(
    IOCTL_SCSI_PASS_THROUGH_DIRECT
        == ctl_code(
            FILE_DEVICE_CONTROLLER,
            IOCTL_FUNCTION_SCSI_PASS_THROUGH_DIRECT,
            METHOD_BUFFERED,
            FILE_READ_AND_WRITE_ACCESS,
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

/// 数据方向（对应 `SCSI_PASS_THROUGH_DIRECT.DataIn`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirection {
    /// host → device（`SCSI_IOCTL_DATA_OUT`）。
    Out,
    /// device → host（`SCSI_IOCTL_DATA_IN`）。
    In,
    /// 无数据阶段（`SCSI_IOCTL_DATA_UNSPECIFIED`）。
    None,
}

impl DataDirection {
    /// 映射为 `SCSI_PASS_THROUGH_DIRECT.DataIn` 的原始值。
    pub const fn raw(self) -> u8 {
        match self {
            Self::Out => SCSI_IOCTL_DATA_OUT,
            Self::In => SCSI_IOCTL_DATA_IN,
            Self::None => SCSI_IOCTL_DATA_UNSPECIFIED,
        }
    }
}

/// `SCSI_PASS_THROUGH_DIRECT`（Windows SDK `ntddscsi.h`，字段名改为 Rust 风格）。
///
/// x64 布局（56 字节）：`DataBuffer` 在偏移 24、`SenseInfoOffset` 32、`Cdb` 36；
/// x86 布局（44 字节）：`DataBuffer` 在偏移 20、`SenseInfoOffset` 24、`Cdb` 28。
/// 字段顺序/类型必须与头文件逐字节一致，**不要重排**。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ScsiPassThroughDirect {
    /// `Length`：本结构体长度（x64=56 / x86=44）。
    length: u16,
    /// `ScsiStatus`：传出，SCSI 状态字节。
    scsi_status: u8,
    /// `PathId`：SCSI 路径 ID（光驱固定 0）。
    path_id: u8,
    /// `TargetId`：SCSI 目标 ID（光驱固定 0）。
    target_id: u8,
    /// `Lun`：逻辑单元号（光驱固定 0）。
    lun: u8,
    /// `CdbLength`：CDB 有效长度（本项目统一 12）。
    cdb_length: u8,
    /// `SenseInfoLength`：Sense 缓冲长度（本项目 32）。
    sense_info_length: u8,
    /// `DataIn`：方向，见 [`DataDirection`]。
    data_in: u8,
    /// `DataTransferLength`：传入为请求字节数，传出为实际传输字节数。
    data_transfer_length: u32,
    /// `TimeOutValue`：超时秒数。
    time_out_value: u32,
    /// `DataBuffer`：数据缓冲指针（无数据阶段为 null）。
    data_buffer: *mut c_void,
    /// `SenseInfoOffset`：Sense 相对 IO 缓冲起始偏移。
    sense_info_offset: u32,
    /// `Cdb`：SCSI CDB（12 字节命令用前 12 字节，其余 0）。
    cdb: [u8; 16],
}

// 编译期锁定 x64 布局（Windows SDK `ntddscsi.h`）。
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ScsiPassThroughDirect>() == 56);
    assert!(offset_of!(ScsiPassThroughDirect, length) == 0);
    assert!(offset_of!(ScsiPassThroughDirect, scsi_status) == 2);
    assert!(offset_of!(ScsiPassThroughDirect, cdb_length) == 6);
    assert!(offset_of!(ScsiPassThroughDirect, sense_info_length) == 7);
    assert!(offset_of!(ScsiPassThroughDirect, data_in) == 8);
    assert!(offset_of!(ScsiPassThroughDirect, data_transfer_length) == 12);
    assert!(offset_of!(ScsiPassThroughDirect, time_out_value) == 16);
    assert!(offset_of!(ScsiPassThroughDirect, data_buffer) == 24);
    assert!(offset_of!(ScsiPassThroughDirect, sense_info_offset) == 32);
    assert!(offset_of!(ScsiPassThroughDirect, cdb) == 36);
};

// 编译期锁定 x86 布局（Windows SDK `ntddscsi.h`）。
#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(size_of::<ScsiPassThroughDirect>() == 44);
    assert!(offset_of!(ScsiPassThroughDirect, data_transfer_length) == 12);
    assert!(offset_of!(ScsiPassThroughDirect, time_out_value) == 16);
    assert!(offset_of!(ScsiPassThroughDirect, data_buffer) == 20);
    assert!(offset_of!(ScsiPassThroughDirect, sense_info_offset) == 24);
    assert!(offset_of!(ScsiPassThroughDirect, cdb) == 28);
};

/// `STORAGE_PROPERTY_QUERY`（Windows SDK `ntddstor.h`）：
/// `PropertyId`、`QueryType` 与 1 字节 `AdditionalParameters`（隐式填充到 12 字节）。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct StoragePropertyQuery {
    /// `STORAGE_PROPERTY_ID`（本项目只用 `StorageAdapterProperty`）。
    property_id: u32,
    /// `STORAGE_QUERY_TYPE`（本项目只用 `PropertyStandardQuery`）。
    query_type: u32,
    /// `AdditionalParameters[1]`（隐式填充 3 字节）。
    additional_parameters: [u8; 1],
}

impl StoragePropertyQuery {
    /// 查询 `STORAGE_ADAPTER_DESCRIPTOR` 的标准查询（纯构造）。
    const fn adapter_descriptor() -> Self {
        Self {
            property_id: STORAGE_ADAPTER_PROPERTY,
            query_type: PROPERTY_STANDARD_QUERY,
            additional_parameters: [0],
        }
    }
}

// 编译期锁定 `STORAGE_PROPERTY_QUERY` 布局（x64/x86 均为 12 字节，AdditionalParameters@8）。
const _: () = {
    assert!(size_of::<StoragePropertyQuery>() == 12);
    assert!(offset_of!(StoragePropertyQuery, property_id) == 0);
    assert!(offset_of!(StoragePropertyQuery, query_type) == 4);
    assert!(offset_of!(StoragePropertyQuery, additional_parameters) == 8);
};

/// IO 缓冲：`SCSI_PASS_THROUGH_DIRECT` + 紧随其后的 Sense 缓冲。
///
/// `align(8)` 保证 x64/x86 下 `DataBuffer` 指针字段按 8 字节对齐（结构体含指针，
/// 裸 `Vec<u8>` 的对齐只有 1，不能直接转型）；也是 `DeviceIoControl` 输入/输出缓冲。
#[repr(C, align(8))]
struct SptiBuffer {
    sptd: ScsiPassThroughDirect,
    sense: [u8; SENSE_BUFFER_LENGTH],
}

impl SptiBuffer {
    /// 全 0 的合法 SPTD 缓冲（空指针/零字段都是合法值）。
    fn zeroed() -> Self {
        // SAFETY: 结构体仅含整数、数组与裸指针，全 0 是合法位模式（空指针合法）。
        unsafe { core::mem::zeroed() }
    }
}

/// 构造一次 SPTI 请求缓冲（纯函数，单测可直接检查字段/布局，**不访问设备**）。
fn build_request(
    cdb: &[u8],
    direction: DataDirection,
    data_transfer_length: u32,
    data_buffer: *mut c_void,
    timeout_seconds: u32,
) -> Box<SptiBuffer> {
    debug_assert!(valid_cdb_length(cdb.len()));
    let mut buffer = Box::new(SptiBuffer::zeroed());
    buffer.sptd.length = SCSI_PASS_THROUGH_DIRECT_SIZE as u16;
    buffer.sptd.cdb_length = cdb.len() as u8;
    buffer.sptd.sense_info_length = SENSE_BUFFER_LENGTH as u8;
    buffer.sptd.data_in = direction.raw();
    buffer.sptd.data_transfer_length = data_transfer_length;
    buffer.sptd.time_out_value = timeout_seconds;
    buffer.sptd.data_buffer = data_buffer;
    buffer.sptd.sense_info_offset = offset_of!(SptiBuffer, sense) as u32;
    buffer.sptd.cdb[..cdb.len()].copy_from_slice(cdb);
    buffer
}

/// CDB 合法长度（SPT 只接受 6/10/12/16 字节）。
const fn valid_cdb_length(length: usize) -> bool {
    matches!(length, 6 | 10 | 12 | 16)
}

/// SCSI Sense 关键字段。固定格式（0x70/0x71）与描述符格式（0x72/0x73）都支持。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenseData {
    /// 低 7 位响应码：0x70/0x71=固定格式，0x72/0x73=描述符格式。
    pub response_code: u8,
    /// Sense Key（0=NO SENSE、3=MEDIUM ERROR、5=ILLEGAL REQUEST …）。
    pub sense_key: u8,
    /// Additional Sense Code。
    pub asc: u8,
    /// Additional Sense Code Qualifier。
    pub ascq: u8,
}

/// 解析 32 字节 Sense 缓冲；全 0（无 Sense）或未知格式返回 `None`。
pub fn parse_sense(sense: &[u8; SENSE_BUFFER_LENGTH]) -> Option<SenseData> {
    let response_code = sense[0] & 0x7F;
    match response_code {
        // 固定格式：Sense Key 在 [2] 低 4 位，ASC/ASCQ 在 [12]/[13]。
        0x70 | 0x71 => Some(SenseData {
            response_code,
            sense_key: sense[2] & 0x0F,
            asc: sense[12],
            ascq: sense[13],
        }),
        // 描述符格式：Sense Key 在 [1] 低 4 位，ASC/ASCQ 在 [2]/[3]。
        0x72 | 0x73 => Some(SenseData {
            response_code,
            sense_key: sense[1] & 0x0F,
            asc: sense[2],
            ascq: sense[3],
        }),
        _ => None,
    }
}

/// 把 `0x4D014` / `0x2D1400` 类调用失败映射为强类型错误；`operation` 用于诊断。
pub fn map_win32_error(win32: u32, operation: &'static str) -> SptiError {
    match win32 {
        ERROR_ACCESS_DENIED => SptiError::AccessDenied,
        ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED => {
            SptiError::InvalidFunction { win32, operation }
        }
        ERROR_FILE_NOT_FOUND
        | ERROR_PATH_NOT_FOUND
        | ERROR_INVALID_DRIVE
        | ERROR_NOT_READY
        | ERROR_MEDIA_CHANGED
        | ERROR_DEVICE_NOT_CONNECTED => SptiError::DeviceNotReady { win32, operation },
        ERROR_SHARING_VIOLATION => SptiError::DeviceBusy { win32, operation },
        ERROR_SEM_TIMEOUT | ERROR_TIMEOUT => SptiError::Timeout { win32, operation },
        _ => SptiError::Io { win32, operation },
    }
}

/// 由「SCSI 状态非 0 + Sense 缓冲」构造 [`SptiError::BadStatus`]。
pub fn bad_status_error(scsi_status: u8, sense: [u8; SENSE_BUFFER_LENGTH]) -> SptiError {
    let parsed = parse_sense(&sense);
    SptiError::BadStatus {
        scsi_status,
        sense_key: parsed.map(|data| data.sense_key).unwrap_or(0),
        asc: parsed.map(|data| data.asc).unwrap_or(0),
        ascq: parsed.map(|data| data.ascq).unwrap_or(0),
        sense,
    }
}

/// SPTI 传输错误（按类型区分，便于 helper 给 UI 不同提示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SptiError {
    /// 盘符非法（不是 A-Z 字母）。
    InvalidDriveLetter(char),
    /// 打开设备被拒绝：需要管理员权限的 `blushift-drive-helper.exe`。
    AccessDenied,
    /// 设备不支持 SCSI 直通（`ERROR_INVALID_FUNCTION` / `ERROR_NOT_SUPPORTED`）。
    InvalidFunction {
        /// 原始 Win32 错误码。
        win32: u32,
        /// 失败的操作名。
        operation: &'static str,
    },
    /// 设备未就绪（无此盘符/无设备/介质更换/设备移除）。
    DeviceNotReady {
        /// 原始 Win32 错误码。
        win32: u32,
        /// 失败的操作名。
        operation: &'static str,
    },
    /// 设备被其它进程/服务占用（`ERROR_SHARING_VIOLATION`）。
    DeviceBusy {
        /// 原始 Win32 错误码。
        win32: u32,
        /// 失败的操作名。
        operation: &'static str,
    },
    /// 设备命令超时（`ERROR_SEM_TIMEOUT` / `ERROR_TIMEOUT`）。
    ///
    /// **不是**“设备不支持”的证据：超时可能只是自检/读盘耗时长或 USB 桥响应慢；
    /// 上层必须按超时展示/重试，不能映射成 `SELF_TEST_UNSUPPORTED`。
    Timeout {
        /// 原始 Win32 错误码。
        win32: u32,
        /// 失败的操作名。
        operation: &'static str,
    },
    /// SCSI 命令返回非 0 状态（携带 Sense）。
    BadStatus {
        /// SCSI 状态字节（通常 0x02 = CHECK CONDITION）。
        scsi_status: u8,
        /// Sense Key。
        sense_key: u8,
        /// ASC。
        asc: u8,
        /// ASCQ。
        ascq: u8,
        /// 原始 32 字节 Sense 缓冲。
        sense: [u8; SENSE_BUFFER_LENGTH],
    },
    /// 其它 Win32 I/O 错误。
    Io {
        /// 原始 Win32 错误码。
        win32: u32,
        /// 失败的操作名。
        operation: &'static str,
    },
    /// 构造的请求非法（CDB 长度/方向与缓冲矛盾/设备路径为空/含 NUL 等编程错误）。
    InvalidRequest {
        /// 人类可读原因。
        detail: &'static str,
    },
    /// 设备返回的数据长度不足。
    ShortTransfer {
        /// 期望字节数。
        expected: usize,
        /// 实际字节数。
        actual: usize,
    },
    /// INQUIRY 显示目标不是光盘驱动器（拒绝发送厂商专用命令）。
    NotOpticalDrive {
        /// INQUIRY[0] 的外设类型低 5 位（0x05=光驱）。
        peripheral: u8,
        /// INQUIRY[8..16] 厂商字符串。
        vendor: String,
        /// INQUIRY[16..32] 型号字符串。
        model: String,
    },
    /// 目标是光驱但不是 Pioneer（F1/F4/PureRead/Quiet 都是 Pioneer 厂商专用协议）。
    NotPioneerDrive {
        /// INQUIRY[8..16] 厂商字符串。
        vendor: String,
        /// INQUIRY[16..32] 型号字符串。
        model: String,
    },
    /// 光驱不支持 PureRead（F4 字段未初始化/非规范值）：**写前强门禁**拒绝，
    /// 不发送任何写 CDB（稳定错误码 `PURE_READ_UNSUPPORTED`，见
    /// [`crate::scsi::pioneer::PURE_READ_UNSUPPORTED_CODE`]）。
    PureReadUnsupported {
        /// INQUIRY 展示名（如 `PIONEER BD-RW   BDR-UD04 1.14`）。
        drive: String,
        /// F4 模式原始值（UD04 未初始化为 `0xFFFF`）。
        mode_value: u16,
        /// F4[4] 原始使能字节（UD04 未初始化为 `0xFF`）。
        enabled_raw: u8,
        /// 中文能力判定原因。
        reason: String,
    },
    /// 内部对齐 bounce buffer 分配失败。
    AllocationFailed {
        /// 请求的字节数。
        bytes: usize,
    },
}

impl SptiError {
    /// 是否属于「需要提权」类错误。
    pub const fn needs_elevation(&self) -> bool {
        matches!(self, Self::AccessDenied)
    }
}

impl core::fmt::Display for SptiError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidDriveLetter(letter) => {
                write!(formatter, "非法光驱盘符 {letter:?}（只接受 A-Z 字母）")
            }
            Self::AccessDenied => {
                #[cfg(windows)]
                {
                    write!(
                        formatter,
                        "打开光驱设备被拒绝（ERROR_ACCESS_DENIED=5）：SPTI 需要管理员权限；\
                         主程序 asInvoker，必须由提权后的 blushift-drive-helper.exe 执行"
                    )
                }
                #[cfg(target_os = "linux")]
                {
                    write!(
                        formatter,
                        "打开光驱设备被拒绝（EACCES/EPERM）：需要 /dev/sr* 权限\
                         （可加入 cdrom/optical 组：sudo usermod -aG cdrom $USER），\
                         或把当前用户加入对应组后重新登录"
                    )
                }
                #[cfg(not(any(windows, target_os = "linux")))]
                {
                    write!(
                        formatter,
                        "打开光驱设备被拒绝：当前平台没有可用的 SCSI 直通权限路径"
                    )
                }
            }
            Self::InvalidFunction { win32, operation } => write!(
                formatter,
                "{operation} 失败：设备不支持 SCSI 直通（Win32 {win32}），\
                 可能不是光驱、是虚拟光驱或被过滤驱动拦截"
            ),
            Self::DeviceNotReady { win32, operation } => write!(
                formatter,
                "{operation} 失败：光驱未就绪（Win32 {win32}；盘符不存在/无设备/介质更换/设备已移除）"
            ),
            Self::DeviceBusy { win32, operation } => write!(
                formatter,
                "{operation} 失败：光驱被占用（Win32 {win32}=ERROR_SHARING_VIOLATION）；\
                 请关闭正在使用该光驱的其它程序后重试"
            ),
            Self::Timeout { win32, operation } => write!(
                formatter,
                "{operation} 超时（Win32 {win32}）：设备在 SPTI 超时时间内未完成命令；\
                 可能是设备忙/自检耗时较长/USB 桥无响应，**不能据此判定设备不支持该命令**"
            ),
            Self::BadStatus {
                scsi_status,
                sense_key,
                asc,
                ascq,
                ..
            } => write!(
                formatter,
                "SCSI 命令失败：status=0x{scsi_status:02X}，sense key=0x{sense_key:X}，\
                 ASC=0x{asc:02X} ASCQ=0x{ascq:02X}"
            ),
            Self::Io { win32, operation } => {
                write!(formatter, "{operation} 失败：Win32 错误 {win32}")
            }
            Self::InvalidRequest { detail } => write!(formatter, "SCSI 请求构造非法：{detail}"),
            Self::ShortTransfer { expected, actual } => write!(
                formatter,
                "SCSI 传输数据不足：需要 {expected} 字节，实际只有 {actual} 字节"
            ),
            Self::NotOpticalDrive {
                peripheral,
                vendor,
                model,
            } => write!(
                formatter,
                "目标设备不是光盘驱动器（INQUIRY peripheral=0x{peripheral:02X}，\
                 vendor={vendor:?}，model={model:?}）；拒绝发送光驱厂商专用 SCSI 命令"
            ),
            Self::NotPioneerDrive { vendor, model } => write!(
                formatter,
                "目标光驱不是 Pioneer（vendor={vendor:?}，model={model:?}）；\
                 F1/F4/PureRead/Quiet 均为 Pioneer 厂商专用协议，拒绝发送"
            ),
            Self::PureReadUnsupported {
                drive,
                mode_value,
                enabled_raw,
                reason,
            } => write!(
                formatter,
                "光驱 {drive} 不支持 PureRead（{reason}；F4 mode=0x{mode_value:04X}，\
                 enabled_raw=0x{enabled_raw:02X}）；拒绝发送任何 NV 写命令（PURE_READ_UNSUPPORTED）"
            ),
            Self::AllocationFailed { bytes } => {
                write!(formatter, "内部对齐缓冲分配失败（{bytes} 字节）")
            }
        }
    }
}

impl std::error::Error for SptiError {}

/// 一次成功 SPTI 调用的结果（SCSI 状态为 0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SptiTransfer {
    /// SCSI 状态字节（成功为 0）。
    pub scsi_status: u8,
    /// `DataTransferLength` 传出值：驱动上报的实际传输字节数（0 表示驱动未上报）。
    pub data_transfer_length: u32,
    /// `DeviceIoControl` 的 `lpBytesReturned`。
    pub bytes_returned: u32,
    /// 原始 Sense 缓冲（成功时通常全 0）。
    pub sense: [u8; SENSE_BUFFER_LENGTH],
}

impl SptiTransfer {
    /// 解析本次传输的 Sense（无 Sense 返回 `None`）。
    pub fn sense_data(&self) -> Option<SenseData> {
        parse_sense(&self.sense)
    }
}

struct IoctlOutcome {
    ok: bool,
    win32_error: u32,
    bytes_returned: u32,
}

/// SPTI 传输抽象：真实设备（[`SptiDevice`]）与离线单测 mock 都实现它。
///
/// 高层协议（INQUIRY / READ BUFFER / PureRead / Quiet）只依赖本 trait，因此可以
/// **不打开任何真实设备**覆盖身份分流、短传输、readback-first 等分支。
pub trait SptiTransport {
    /// 打开的设备路径（如 `\\.\F:`；mock 返回伪路径）。
    fn device_path(&self) -> &str;

    /// 同步 SPTI 传输：写 CDB、按方向收发数据、检查 SCSI 状态。
    ///
    /// **真实设备 I/O**（对 [`SptiDevice`] 而言）。只读命令（INQUIRY/READ BUFFER）安全；
    /// 写命令由上层显式风险 API 调用。`&mut self` 保证一次请求独占传输通道。
    fn transfer(
        &mut self,
        cdb: &[u8],
        direction: DataDirection,
        data: &mut [u8],
    ) -> Result<SptiTransfer, SptiError>;

    /// 读取型 CDB（DATA-IN）：分配 `size` 字节缓冲并返回（未截断，调用方按
    /// [`SptiTransfer::data_transfer_length`] 判断实际长度）。
    fn read(&mut self, cdb: &[u8], size: usize) -> Result<(Vec<u8>, SptiTransfer), SptiError> {
        let mut data = vec![0u8; size];
        let transfer = self.transfer(cdb, DataDirection::In, &mut data)?;
        Ok((data, transfer))
    }

    /// 写入型 CDB（DATA-OUT）：发送 payload。
    ///
    /// **风险**：是否修改光驱 NV/固件取决于 CDB；本函数不做策略检查。
    fn write(&mut self, cdb: &[u8], payload: &[u8]) -> Result<SptiTransfer, SptiError> {
        let mut data = payload.to_vec();
        self.transfer(cdb, DataDirection::Out, &mut data)
    }

    /// 无数据阶段的 CDB（如 `0xBB` SET CD SPEED）。
    ///
    /// **风险**：是否修改光驱 NV 取决于 CDB 的 persist 位。
    fn execute(&mut self, cdb: &[u8]) -> Result<SptiTransfer, SptiError> {
        self.transfer(cdb, DataDirection::None, &mut [])
    }

    /// 带**显式有界超时**的无数据阶段 CDB（R135：SEND DIAGNOSTIC 自检）。
    ///
    /// 默认实现忽略 `timeout_seconds`（离线 Mock 用，不等待）；真实
    /// [`SptiDevice`] 把它写入 `SCSI_PASS_THROUGH_DIRECT.TimeOutValue`（秒），由
    /// 内核在超时后让 `DeviceIoControl` 返回失败（[`SptiError::Timeout`] 或
    /// `Io`），**不会创建额外进程/线程**，因此不产生残留子进程。
    ///
    /// 调用方必须传入有界值（本模块自身不做业务钳制）。
    fn execute_with_timeout(
        &mut self,
        cdb: &[u8],
        timeout_seconds: u32,
    ) -> Result<SptiTransfer, SptiError> {
        let _ = timeout_seconds;
        self.execute(cdb)
    }
}

/// 打开 SCSI 直通设备句柄（如 `\\.\F:`）。
///
/// **真实设备调用**：只在提权 helper / `#[ignore]` 只读测试中发生；普通单测禁止调用。
///
/// 打开时会额外查询 HBA `AlignmentMask`（失败则回退 [`MIN_BUFFER_ALIGNMENT`]）；
/// 该查询是只读 IOCTL，不发送任何 SCSI 命令。
pub struct SptiDevice {
    /// Windows：`CreateFileW` 句柄；Linux：`/dev/srN` 的原始 fd（`-1` = 未打开）。
    handle: isize,
    /// Linux：设备是否以 `O_RDWR` 打开（写命令前置校验；Windows 恒不使用）。
    #[cfg(target_os = "linux")]
    writable: bool,
    path: String,
    /// `DataBuffer` 要求对齐（`max(AlignmentMask+1, 512)`，始终为 2 的幂）。
    required_alignment: usize,
    /// `Cell` 是 `Send + !Sync`：让 `SptiDevice: !Sync`，禁止跨线程共享 I/O 句柄。
    _not_sync: PhantomData<Cell<()>>,
}

impl core::fmt::Debug for SptiDevice {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("SptiDevice")
            .field("path", &self.path)
            .field("required_alignment", &self.required_alignment)
            .finish_non_exhaustive()
    }
}

impl SptiDevice {
    /// 用完整设备路径打开（如 `\\.\F:` 或 Linux `/dev/srN`）；**会打开真实设备**。
    pub fn open_path(path: &str) -> Result<Self, SptiError> {
        if path.is_empty() {
            return Err(SptiError::InvalidRequest {
                detail: "设备路径为空",
            });
        }
        // CreateFileW 会在首个 NUL 处截断路径，而 self.path 仍保留原串 → 前后不一致。
        if path.contains('\0') {
            return Err(SptiError::InvalidRequest {
                detail: "设备路径包含内部 NUL 字节",
            });
        }
        let path_string = path.to_string();

        #[cfg(windows)]
        {
            let handle = open_device_handle(path)?;
            let required_alignment = query_required_alignment(handle);
            Ok(Self {
                handle,
                path: path_string,
                required_alignment,
                _not_sync: PhantomData,
            })
        }
        #[cfg(target_os = "linux")]
        {
            let (handle, writable) = open_device_handle(path)?;
            // SG_IO 使用进程内普通内存做 DMA 映射，内核会自行处理缓存/对齐；仍保留
            // 512 字节 bounce buffer 以与 Windows 语义一致（部分 USB 桥很挑对齐）。
            let required_alignment = MIN_BUFFER_ALIGNMENT;
            Ok(Self {
                handle,
                writable,
                path: path_string,
                required_alignment,
                _not_sync: PhantomData,
            })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = path_string;
            Err(SptiError::InvalidFunction {
                win32: ERROR_CALL_NOT_IMPLEMENTED,
                operation: "open_device_handle（当前平台无 SCSI 直通）",
            })
        }
    }

    /// 打开的设备路径（如 `\\.\F:`）。
    pub fn device_path(&self) -> &str {
        &self.path
    }

    /// 当前设备 `DataBuffer` 要求的对齐字节数（2 的幂，≥ [`MIN_BUFFER_ALIGNMENT`]）。
    pub fn required_alignment(&self) -> usize {
        self.required_alignment
    }

    /// 单测专用：构造一个「句柄无效」的 SptiDevice，用于验证参数校验分支**不触达设备**。
    /// 真实路径必须走 [`SptiDevice::open_path`]。
    #[cfg(test)]
    pub(crate) fn test_invalid_handle() -> Self {
        #[cfg(windows)]
        {
            Self {
                handle: 0,
                path: "\\\\.\\TEST:".to_string(),
                required_alignment: MIN_BUFFER_ALIGNMENT,
                _not_sync: PhantomData,
            }
        }
        #[cfg(target_os = "linux")]
        {
            Self {
                handle: -1,
                writable: false,
                path: "\\\\.\\TEST:".to_string(),
                required_alignment: MIN_BUFFER_ALIGNMENT,
                _not_sync: PhantomData,
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Self {
                handle: 0,
                path: "\\\\.\\TEST:".to_string(),
                required_alignment: MIN_BUFFER_ALIGNMENT,
                _not_sync: PhantomData,
            }
        }
    }
}

#[cfg(windows)]
impl SptiDevice {
    /// 带显式超时的传输实现（`TimeOutValue` 秒；调用方负责钳制有界值）。
    ///
    /// 真实设备 I/O：只在提权 helper / `#[ignore]` 只读测试中发生。
    fn transfer_with_timeout(
        &mut self,
        cdb: &[u8],
        direction: DataDirection,
        data: &mut [u8],
        timeout_seconds: u32,
    ) -> Result<SptiTransfer, SptiError> {
        // 1) 纯参数校验（在触碰设备句柄之前完成，便于离线单测覆盖）。
        if !valid_cdb_length(cdb.len()) {
            return Err(SptiError::InvalidRequest {
                detail: "CDB 长度必须是 6/10/12/16 字节",
            });
        }
        if direction == DataDirection::None && !data.is_empty() {
            return Err(SptiError::InvalidRequest {
                detail: "DataDirection::None 不允许携带数据缓冲",
            });
        }
        let Ok(data_length) = u32::try_from(data.len()) else {
            return Err(SptiError::InvalidRequest {
                detail: "数据传输长度超出 Win32 DWORD",
            });
        };
        if self.handle == 0 || self.handle == INVALID_HANDLE_VALUE {
            return Err(SptiError::InvalidRequest {
                detail: "设备句柄无效（尚未成功打开设备）",
            });
        }

        // 2) DataBuffer 对齐：调用方切片不满足 HBA AlignmentMask 时走内部对齐 bounce buffer。
        let needs_bounce = !data.is_empty()
            && needs_bounce_buffer(data.as_mut_ptr() as usize, self.required_alignment);
        let mut bounce = if needs_bounce {
            let mut buffer = AlignedBounceBuffer::zeroed(data.len(), self.required_alignment)?;
            if direction == DataDirection::Out {
                buffer.as_mut_slice().copy_from_slice(data);
            }
            Some(buffer)
        } else {
            None
        };
        let data_buffer = match bounce.as_mut() {
            Some(buffer) => buffer.as_mut_ptr().cast::<c_void>(),
            None if data.is_empty() => ptr::null_mut(),
            None => data.as_mut_ptr().cast::<c_void>(),
        };

        // 3) 发送 SPTD。
        let mut buffer = build_request(cdb, direction, data_length, data_buffer, timeout_seconds);
        let size = size_of::<SptiBuffer>() as u32;
        let outcome = device_io_control(self.handle, buffer.as_mut(), size);

        let scsi_status = buffer.sptd.scsi_status;
        let transfer = SptiTransfer {
            scsi_status,
            data_transfer_length: buffer.sptd.data_transfer_length,
            bytes_returned: outcome.bytes_returned,
            sense: buffer.sense,
        };
        if !outcome.ok {
            // CHECK CONDITION 时 DeviceIoControl 返回 FALSE（常伴 ERROR_IO_DEVICE=1117），
            // 真实原因在 SCSI 状态 + Sense 里，而不是 Win32 错误码。
            if scsi_status != 0 {
                return Err(bad_status_error(scsi_status, transfer.sense));
            }
            return Err(map_win32_error(outcome.win32_error, "DeviceIoControl"));
        }
        if scsi_status != 0 {
            return Err(bad_status_error(scsi_status, transfer.sense));
        }

        // 4) bounce buffer 读回：仅按驱动上报的实际长度拷回（0 表示驱动未上报 → 不拷）。
        if let (Some(buffer), DataDirection::In) = (bounce.as_ref(), direction) {
            let actual = transfer.data_transfer_length as usize;
            let copy_length = actual.min(data.len());
            data[..copy_length].copy_from_slice(&buffer.as_slice()[..copy_length]);
        }
        Ok(transfer)
    }
}

/// Linux：把 `SG_IO` 的 Sense 字节复制成固定 32 字节缓冲（SPTI 错误类型保持不变）。
#[cfg(target_os = "linux")]
fn linux_sense_array(sense: &[u8]) -> [u8; SENSE_BUFFER_LENGTH] {
    let mut raw = [0u8; SENSE_BUFFER_LENGTH];
    let length = sense.len().min(SENSE_BUFFER_LENGTH);
    raw[..length].copy_from_slice(&sense[..length]);
    raw
}

/// Linux：`SG_IO` 传输错误 → [`SptiError`]（权限/未就绪/占用/超时/不支持分型）。
#[cfg(target_os = "linux")]
fn map_linux_io_error(error: crate::linux_hw::SgIoError, operation: &'static str) -> SptiError {
    use crate::linux_hw::SgIoError;
    match error {
        SgIoError::PermissionDenied => SptiError::AccessDenied,
        SgIoError::NotReady => SptiError::DeviceNotReady {
            win32: ERROR_NOT_READY,
            operation,
        },
        SgIoError::Io(error) => match error.raw_os_error() {
            // EPERM/EACCES
            Some(1 | 13) => SptiError::AccessDenied,
            // EBUSY
            Some(16) => SptiError::DeviceBusy {
                win32: ERROR_SHARING_VIOLATION,
                operation,
            },
            // ENOMEDIUM/ENXIO/ENODEV/ENOENT
            Some(123 | 6 | 19 | 2) => SptiError::DeviceNotReady {
                win32: ERROR_NOT_READY,
                operation,
            },
            // ETIMEDOUT
            Some(110) => SptiError::Timeout {
                win32: ERROR_TIMEOUT,
                operation,
            },
            // ENOTTY/ENOSYS
            Some(25 | 38) => SptiError::InvalidFunction {
                win32: ERROR_NOT_SUPPORTED,
                operation,
            },
            Some(raw) => SptiError::Io {
                win32: u32::try_from(raw).unwrap_or(ERROR_IO_DEVICE),
                operation,
            },
            None => SptiError::Io {
                win32: ERROR_IO_DEVICE,
                operation,
            },
        },
    }
}

/// Linux：把 `SptiDevice::open_path` 的输入解析成 `/dev/srN`。
///
/// 接受 `/dev/srN` 直接路径，也接受命令层历史使用的 `F` / `F:` / `\\.\F:` 单盘符
/// （按 Linux 槽位归一：`F` → `f` → `/dev/sr15`）。
#[cfg(target_os = "linux")]
fn linux_device_path(raw: &str) -> Result<std::path::PathBuf, SptiError> {
    let trimmed = raw.trim();
    if trimmed.starts_with("/dev/") {
        return Ok(std::path::PathBuf::from(trimmed));
    }
    let body = trimmed.strip_prefix("\\\\.\\").unwrap_or(trimmed);
    let body = body.strip_suffix(':').unwrap_or(body);
    let mut characters = body.chars();
    let Some(drive) = characters.next() else {
        return Err(SptiError::InvalidRequest {
            detail: "Linux 设备路径为空",
        });
    };
    if characters.next().is_some() {
        return Err(SptiError::InvalidRequest {
            detail: "Linux 设备路径必须是 /dev/srN 或单盘符（F / F: / \\\\.\\F:）",
        });
    }
    let Some(path) = crate::linux_hw::slot_device_path(drive) else {
        return Err(SptiError::InvalidDriveLetter(drive));
    };
    Ok(std::path::PathBuf::from(path))
}

#[cfg(target_os = "linux")]
impl SptiDevice {
    /// 带显式超时的传输实现（`sg_io_hdr.timeout` 毫秒；由内核执行，无额外线程/进程）。
    fn transfer_with_timeout(
        &mut self,
        cdb: &[u8],
        direction: DataDirection,
        data: &mut [u8],
        timeout_seconds: u32,
    ) -> Result<SptiTransfer, SptiError> {
        // 1) 纯参数校验（在触碰设备 fd 之前完成，便于离线单测覆盖）。
        if !valid_cdb_length(cdb.len()) {
            return Err(SptiError::InvalidRequest {
                detail: "CDB 长度必须是 6/10/12/16 字节",
            });
        }
        if direction == DataDirection::None && !data.is_empty() {
            return Err(SptiError::InvalidRequest {
                detail: "DataDirection::None 不允许携带数据缓冲",
            });
        }
        if u32::try_from(data.len()).is_err() {
            return Err(SptiError::InvalidRequest {
                detail: "数据传输长度超出 SG_IO u32 上限",
            });
        }
        if self.handle < 0 {
            return Err(SptiError::InvalidRequest {
                detail: "设备句柄无效（尚未成功打开设备）",
            });
        }
        // 写命令必须使用 O_RDWR 打开的 fd；只读句柄给出可行动的权限提示。
        if direction == DataDirection::Out && !self.writable {
            return Err(SptiError::AccessDenied);
        }

        // 2) DataBuffer 对齐：与 Windows 相同的 bounce buffer 策略（SG_IO 本身不要求，
        // 但部分 USB 桥/驱动对 DMA 对齐敏感；统一走一条经过验证的路径）。
        let needs_bounce = !data.is_empty()
            && needs_bounce_buffer(data.as_mut_ptr() as usize, self.required_alignment);
        let mut bounce = if needs_bounce {
            let mut buffer = AlignedBounceBuffer::zeroed(data.len(), self.required_alignment)?;
            if direction == DataDirection::Out {
                buffer.as_mut_slice().copy_from_slice(data);
            }
            Some(buffer)
        } else {
            None
        };

        // 3) SG_IO。
        let sg_direction = match direction {
            DataDirection::In => crate::linux_hw::SgDirection::FromDevice,
            DataDirection::Out => crate::linux_hw::SgDirection::ToDevice,
            DataDirection::None => crate::linux_hw::SgDirection::None,
        };
        let timeout_ms = timeout_seconds.saturating_mul(1000).max(1);
        let outcome = match bounce.as_mut() {
            Some(buffer) => crate::linux_hw::execute_sg_io_on_fd(
                self.handle as std::os::fd::RawFd,
                cdb,
                sg_direction,
                buffer.as_mut_slice(),
                timeout_ms,
            ),
            None => crate::linux_hw::execute_sg_io_on_fd(
                self.handle as std::os::fd::RawFd,
                cdb,
                sg_direction,
                &mut *data,
                timeout_ms,
            ),
        }
        .map_err(|error| map_linux_io_error(error, "SG_IO"))?;

        let sense = linux_sense_array(&outcome.sense);
        let transferred = u32::try_from(outcome.transferred).unwrap_or(u32::MAX);
        let transfer = SptiTransfer {
            scsi_status: outcome.scsi_status,
            data_transfer_length: transferred,
            bytes_returned: transferred,
            sense,
        };

        // 4) SCSI CHECK CONDITION：Sense 是真实原因。
        if outcome.scsi_status != 0 {
            return Err(bad_status_error(outcome.scsi_status, transfer.sense));
        }
        // 5) host/driver 传输错误（超时/断开/总线忙）→ 明确错误类型。
        if outcome.host_status != crate::linux_hw::DID_OK
            || (outcome.driver_status & !crate::linux_hw::DRIVER_SENSE)
                != crate::linux_hw::DRIVER_OK
        {
            if outcome.is_timeout() {
                return Err(SptiError::Timeout {
                    win32: ERROR_TIMEOUT,
                    operation: "SG_IO",
                });
            }
            if matches!(
                outcome.host_status,
                crate::linux_hw::DID_NO_CONNECT | crate::linux_hw::DID_BAD_TARGET
            ) {
                return Err(SptiError::DeviceNotReady {
                    win32: ERROR_NOT_READY,
                    operation: "SG_IO",
                });
            }
            if outcome.host_status == crate::linux_hw::DID_BUS_BUSY {
                return Err(SptiError::DeviceBusy {
                    win32: ERROR_SHARING_VIOLATION,
                    operation: "SG_IO",
                });
            }
            return Err(SptiError::Io {
                win32: ERROR_IO_DEVICE,
                operation: "SG_IO",
            });
        }

        // 6) bounce buffer 读回：仅按实际传输长度拷回。
        if let (Some(buffer), DataDirection::In) = (bounce.as_ref(), direction) {
            let copy_length = outcome.transferred.min(data.len());
            data[..copy_length].copy_from_slice(&buffer.as_slice()[..copy_length]);
        }
        Ok(transfer)
    }
}

impl SptiTransport for SptiDevice {
    fn device_path(&self) -> &str {
        &self.path
    }

    fn transfer(
        &mut self,
        cdb: &[u8],
        direction: DataDirection,
        data: &mut [u8],
    ) -> Result<SptiTransfer, SptiError> {
        self.transfer_with_timeout(cdb, direction, data, DEFAULT_TIMEOUT_SECONDS)
    }

    fn execute_with_timeout(
        &mut self,
        cdb: &[u8],
        timeout_seconds: u32,
    ) -> Result<SptiTransfer, SptiError> {
        self.transfer_with_timeout(cdb, DataDirection::None, &mut [], timeout_seconds)
    }
}

impl Drop for SptiDevice {
    fn drop(&mut self) {
        close_device_handle(self.handle);
    }
}

// 编译期断言：`SptiDevice` 必须 **不是** `Sync`（底层同步句柄 + write→readback 序列，
// 禁止跨线程共享 `&SptiDevice`）。若将来有人去掉 `PhantomData<Cell<()>>` 或给
// `SptiDevice` 加了 `unsafe impl Sync`，下面这行会因 impl 歧义而编译失败。
const _: fn() = || {
    trait AmbiguousIfSync<A> {
        fn some_item() {}
    }
    impl<T: ?Sized> AmbiguousIfSync<()> for T {}
    impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for T {}
    let _ = <SptiDevice as AmbiguousIfSync<_>>::some_item;
};

/// 判断 `DataBuffer` 指针是否需要走 bounce buffer。
fn needs_bounce_buffer(pointer: usize, required_alignment: usize) -> bool {
    debug_assert!(required_alignment.is_power_of_two());
    pointer % required_alignment != 0
}

/// 由 HBA `AlignmentMask`（`STORAGE_ADAPTER_DESCRIPTOR.AlignmentMask`）计算要求的
/// `DataBuffer` 对齐字节数：`max(mask+1, 512)`；mask 非法（非 2 的幂 - 1）或超过
/// 4 KiB（视为驱动异常）时保守回退 512。
fn required_alignment(alignment_mask: u32) -> usize {
    let alignment = (alignment_mask as u64).saturating_add(1);
    let alignment = usize::try_from(alignment.min(usize::MAX as u64)).unwrap_or(usize::MAX);
    if alignment.is_power_of_two()
        && alignment > MIN_BUFFER_ALIGNMENT
        && alignment <= MAX_SANE_BUFFER_ALIGNMENT
    {
        alignment
    } else {
        MIN_BUFFER_ALIGNMENT
    }
}

/// 内部页对齐临时缓冲（bounce buffer）：保证 `DataBuffer` 满足 HBA 对齐要求。
///
/// 只在调用方切片不满足对齐时分配，DATA-OUT 前拷入、DATA-IN 成功后按实际长度拷回。
struct AlignedBounceBuffer {
    pointer: *mut u8,
    layout: Layout,
}

impl AlignedBounceBuffer {
    /// 分配 `length` 字节、按 `alignment` 对齐的**全 0** 缓冲。
    fn zeroed(length: usize, alignment: usize) -> Result<Self, SptiError> {
        debug_assert!(length > 0);
        let layout =
            Layout::from_size_align(length, alignment).map_err(|_| SptiError::InvalidRequest {
                detail: "bounce buffer 尺寸/对齐非法",
            })?;
        // SAFETY: layout 尺寸非 0（length > 0）且对齐为 2 的幂（Layout 已校验）；
        // alloc_zeroed 返回的内存由本结构独占，Drop 时用同一 layout 释放。
        let pointer = unsafe { std::alloc::alloc_zeroed(layout) };
        if pointer.is_null() {
            return Err(SptiError::AllocationFailed { bytes: length });
        }
        Ok(Self { pointer, layout })
    }

    /// 缓冲起始指针（按构造时对齐要求对齐）。
    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.pointer
    }

    /// 可写切片视图（长度 = 分配长度）。
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: pointer 由 alloc_zeroed 分配、长度 = layout.size()、由 &mut self 独占。
        unsafe { core::slice::from_raw_parts_mut(self.pointer, self.layout.size()) }
    }

    /// 只读切片视图（长度 = 分配长度）。
    fn as_slice(&self) -> &[u8] {
        // SAFETY: 同上；只读视图与 &self 独占不冲突。
        unsafe { core::slice::from_raw_parts(self.pointer, self.layout.size()) }
    }
}

impl Drop for AlignedBounceBuffer {
    fn drop(&mut self) {
        // SAFETY: pointer/layout 来自 alloc_zeroed(Layout)，只在此处释放一次。
        unsafe {
            std::alloc::dealloc(self.pointer, self.layout);
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    /// 打开设备句柄（`\\\\.\\F:`）。
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *const c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: *mut c_void,
    ) -> *mut c_void;
    /// 同步设备 I/O 控制（SPTD 与 STORAGE_QUERY_PROPERTY 共用）。
    fn DeviceIoControl(
        device: *mut c_void,
        io_control_code: u32,
        in_buffer: *mut c_void,
        in_buffer_size: u32,
        out_buffer: *mut c_void,
        out_buffer_size: u32,
        bytes_returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    /// 关闭句柄。
    fn CloseHandle(object: *mut c_void) -> i32;
    /// 取当前线程最近一次 Win32 错误码。
    fn GetLastError() -> u32;
}

#[cfg(windows)]
fn open_device_handle(path: &str) -> Result<isize, SptiError> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` 以 NUL 结尾且在本调用期间存活；其余参数按 Win32 语义传入
    // （设备句柄不需要 SECURITY_ATTRIBUTES / 模板文件）。
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle as isize == INVALID_HANDLE_VALUE {
        // SAFETY: 紧跟在失败的 CreateFileW 之后调用，取到的是本次调用的错误码。
        let win32 = unsafe { GetLastError() };
        return Err(map_win32_error(win32, "CreateFileW"));
    }
    Ok(handle as isize)
}

#[cfg(target_os = "linux")]
fn open_device_handle(path: &str) -> Result<(isize, bool), SptiError> {
    let device = linux_device_path(path)?;
    let handle = crate::linux_hw::open_sr_nonblock(&device, true)
        .map_err(|error| map_linux_io_error(crate::linux_hw::SgIoError::from_io(error), "open"))?;
    let writable = handle.is_writable();
    Ok((handle.into_raw_fd() as isize, writable))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn open_device_handle(path: &str) -> Result<isize, SptiError> {
    let _ = path;
    Err(SptiError::InvalidFunction {
        win32: ERROR_CALL_NOT_IMPLEMENTED,
        operation: "open（当前平台无 SCSI 直通）",
    })
}

#[cfg(windows)]
fn close_device_handle(handle: isize) {
    if handle != 0 && handle != INVALID_HANDLE_VALUE {
        // SAFETY: handle 由 CreateFileW 返回、归 SptiDevice 所有，Drop 只调用一次。
        unsafe {
            CloseHandle(handle as *mut c_void);
        }
    }
}

#[cfg(target_os = "linux")]
fn close_device_handle(handle: isize) {
    // fd 由 open_device_handle 转移所有权；负值（未打开/测试替身）不关闭。
    if handle >= 0 {
        crate::linux_hw::close_raw_fd(handle as std::os::fd::RawFd);
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn close_device_handle(handle: isize) {
    let _ = handle;
}

#[cfg(windows)]
fn device_io_control(handle: isize, buffer: &mut SptiBuffer, size: u32) -> IoctlOutcome {
    let mut bytes_returned: u32 = 0;
    let pointer = ptr::from_mut(buffer).cast::<c_void>();
    // SAFETY: handle 来自 CreateFileW 且存活；buffer 是连续、按 8 字节对齐的
    // SPTD+Sense 内存，`size` 为其长度；同步（无 OVERLAPPED）调用，参数指针在调用期间有效。
    let ok = unsafe {
        DeviceIoControl(
            handle as *mut c_void,
            IOCTL_SCSI_PASS_THROUGH_DIRECT,
            pointer,
            size,
            pointer,
            size,
            &mut bytes_returned,
            ptr::null_mut(),
        )
    } != 0;
    let win32_error = if ok {
        0
    } else {
        // SAFETY: 紧跟在失败的 DeviceIoControl 之后，取本次调用的错误码。
        unsafe { GetLastError() }
    };
    IoctlOutcome {
        ok,
        win32_error,
        bytes_returned,
    }
}

#[cfg(not(windows))]
fn device_io_control(_handle: isize, _buffer: &mut SptiBuffer, _size: u32) -> IoctlOutcome {
    IoctlOutcome {
        ok: false,
        win32_error: ERROR_CALL_NOT_IMPLEMENTED,
        bytes_returned: 0,
    }
}

/// 打开设备后查询 HBA 要求的 `DataBuffer` 对齐（只读 IOCTL；失败回退 [`MIN_BUFFER_ALIGNMENT`]）。
#[cfg(windows)]
fn query_required_alignment(handle: isize) -> usize {
    match query_storage_alignment_mask(handle) {
        Some(mask) => required_alignment(mask),
        None => MIN_BUFFER_ALIGNMENT,
    }
}

#[cfg(not(windows))]
fn query_required_alignment(_handle: isize) -> usize {
    MIN_BUFFER_ALIGNMENT
}

/// `IOCTL_STORAGE_QUERY_PROPERTY(StorageAdapterProperty)` → `STORAGE_ADAPTER_DESCRIPTOR.AlignmentMask`。
#[cfg(windows)]
fn query_storage_alignment_mask(handle: isize) -> Option<u32> {
    let query = StoragePropertyQuery::adapter_descriptor();
    let mut descriptor = [0u8; STORAGE_DESCRIPTOR_BUFFER_LENGTH];
    let mut returned: u32 = 0;
    // SAFETY: handle 有效且存活；query 在调用期间有效；descriptor 是 64 字节可写缓冲；
    // 同步 METHOD_BUFFERED 调用，参数无需额外对齐。
    let ok = unsafe {
        DeviceIoControl(
            handle as *mut c_void,
            IOCTL_STORAGE_QUERY_PROPERTY,
            ptr::from_ref(&query).cast::<c_void>() as *mut c_void,
            size_of::<StoragePropertyQuery>() as u32,
            descriptor.as_mut_ptr().cast::<c_void>(),
            descriptor.len() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    } != 0;
    if !ok || (returned as usize) < STORAGE_ADAPTER_DESCRIPTOR_MIN_SIZE {
        return None;
    }
    // STORAGE_ADAPTER_DESCRIPTOR.Version[0..4] / Size[4..8] 校验（x64/x86 布局相同）。
    let version = u32::from_ne_bytes([descriptor[0], descriptor[1], descriptor[2], descriptor[3]]);
    let size = u32::from_ne_bytes([descriptor[4], descriptor[5], descriptor[6], descriptor[7]]);
    if version == 0 || (size as usize) < STORAGE_ADAPTER_DESCRIPTOR_MIN_SIZE {
        return None;
    }
    let offset = STORAGE_ADAPTER_ALIGNMENT_MASK_OFFSET;
    Some(u32::from_ne_bytes([
        descriptor[offset],
        descriptor[offset + 1],
        descriptor[offset + 2],
        descriptor[offset + 3],
    ]))
}

#[cfg(not(windows))]
fn query_storage_alignment_mask(_handle: isize) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_CDB: [u8; 12] = [
        0x3C, 0x01, 0xF4, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn sptd_layout_matches_windows_sdk() {
        // ntddscsi.h 的 SCSI_PASS_THROUGH_DIRECT 精确布局（本项目只支持 Windows x64/x86）。
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<ScsiPassThroughDirect>(), 56);
            assert_eq!(SCSI_PASS_THROUGH_DIRECT_SIZE, 56);
            assert_eq!(offset_of!(ScsiPassThroughDirect, length), 0);
            assert_eq!(offset_of!(ScsiPassThroughDirect, scsi_status), 2);
            assert_eq!(offset_of!(ScsiPassThroughDirect, path_id), 3);
            assert_eq!(offset_of!(ScsiPassThroughDirect, target_id), 4);
            assert_eq!(offset_of!(ScsiPassThroughDirect, lun), 5);
            assert_eq!(offset_of!(ScsiPassThroughDirect, cdb_length), 6);
            assert_eq!(offset_of!(ScsiPassThroughDirect, sense_info_length), 7);
            assert_eq!(offset_of!(ScsiPassThroughDirect, data_in), 8);
            assert_eq!(offset_of!(ScsiPassThroughDirect, data_transfer_length), 12);
            assert_eq!(offset_of!(ScsiPassThroughDirect, time_out_value), 16);
            assert_eq!(offset_of!(ScsiPassThroughDirect, data_buffer), 24);
            assert_eq!(offset_of!(ScsiPassThroughDirect, sense_info_offset), 32);
            assert_eq!(offset_of!(ScsiPassThroughDirect, cdb), 36);
            assert_eq!(core::mem::align_of::<ScsiPassThroughDirect>(), 8);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(size_of::<ScsiPassThroughDirect>(), 44);
            assert_eq!(SCSI_PASS_THROUGH_DIRECT_SIZE, 44);
            assert_eq!(offset_of!(ScsiPassThroughDirect, data_transfer_length), 12);
            assert_eq!(offset_of!(ScsiPassThroughDirect, time_out_value), 16);
            assert_eq!(offset_of!(ScsiPassThroughDirect, data_buffer), 20);
            assert_eq!(offset_of!(ScsiPassThroughDirect, sense_info_offset), 24);
            assert_eq!(offset_of!(ScsiPassThroughDirect, cdb), 28);
        }
    }

    #[test]
    fn storage_property_query_layout_matches_windows_sdk() {
        // ntddstor.h 的 STORAGE_PROPERTY_QUERY（AdditionalParameters[1] 后隐式填充）。
        assert_eq!(size_of::<StoragePropertyQuery>(), 12);
        assert_eq!(offset_of!(StoragePropertyQuery, property_id), 0);
        assert_eq!(offset_of!(StoragePropertyQuery, query_type), 4);
        assert_eq!(offset_of!(StoragePropertyQuery, additional_parameters), 8);
        let query = StoragePropertyQuery::adapter_descriptor();
        assert_eq!(query.property_id, 1); // StorageAdapterProperty
        assert_eq!(query.query_type, 0); // PropertyStandardQuery
    }

    #[test]
    fn spti_buffer_keeps_sense_contiguous_and_aligned() {
        let buffer = build_request(
            &TEST_CDB,
            DataDirection::In,
            256,
            ptr::null_mut(),
            DEFAULT_TIMEOUT_SECONDS,
        );
        // Sense 必须紧跟结构体，其偏移就是 Structure 的 Length 字段值。
        assert_eq!(
            offset_of!(SptiBuffer, sense) as u32,
            buffer.sptd.sense_info_offset
        );
        assert_eq!(
            offset_of!(SptiBuffer, sense),
            size_of::<ScsiPassThroughDirect>()
        );
        assert_eq!(
            buffer.sptd.sense_info_offset as usize,
            SCSI_PASS_THROUGH_DIRECT_SIZE
        );
        // IO 缓冲总长至少覆盖「结构体 + Sense」，且对齐不小于结构体（含指针）。
        assert!(
            size_of::<SptiBuffer>() >= size_of::<ScsiPassThroughDirect>() + SENSE_BUFFER_LENGTH
        );
        assert!(
            core::mem::align_of::<SptiBuffer>() >= core::mem::align_of::<ScsiPassThroughDirect>()
        );
        // SPTD 长度字段与结构体一致（官方 32 位工具用 0x2C=44，x64 必须 0x38=56）。
        assert_eq!(
            buffer.sptd.length as usize,
            size_of::<ScsiPassThroughDirect>()
        );
    }

    #[test]
    fn request_encodes_cdb_direction_and_sense() {
        // DATA-IN 读请求。
        let read = build_request(
            &TEST_CDB,
            DataDirection::In,
            256,
            ptr::null_mut(),
            DEFAULT_TIMEOUT_SECONDS,
        );
        assert_eq!(read.sptd.cdb_length, 12);
        assert_eq!(read.sptd.sense_info_length, SENSE_BUFFER_LENGTH as u8);
        assert_eq!(read.sptd.data_in, SCSI_IOCTL_DATA_IN);
        assert_eq!(read.sptd.data_transfer_length, 256);
        assert_eq!(read.sptd.time_out_value, DEFAULT_TIMEOUT_SECONDS);
        assert_eq!(read.sptd.time_out_value, 360);
        assert_eq!(&read.sptd.cdb[..12], &TEST_CDB);
        assert_eq!(&read.sptd.cdb[12..], &[0u8; 4]);

        // DATA-OUT 写请求：Cdb 长度按实际传入（本项目统一 12）。
        let write = build_request(
            &TEST_CDB,
            DataDirection::Out,
            256,
            ptr::null_mut(),
            DEFAULT_TIMEOUT_SECONDS,
        );
        assert_eq!(write.sptd.data_in, SCSI_IOCTL_DATA_OUT);
        assert!(write.sptd.data_buffer.is_null());

        // 无数据阶段。
        let no_data = build_request(
            &TEST_CDB,
            DataDirection::None,
            0,
            ptr::null_mut(),
            DEFAULT_TIMEOUT_SECONDS,
        );
        assert_eq!(no_data.sptd.data_in, SCSI_IOCTL_DATA_UNSPECIFIED);
        assert_eq!(no_data.sptd.data_transfer_length, 0);
    }

    #[test]
    fn request_accepts_6_10_12_16_byte_cdbs() {
        for length in [6usize, 10, 12, 16] {
            let cdb = vec![0x12u8; length];
            let request = build_request(
                &cdb,
                DataDirection::In,
                0,
                ptr::null_mut(),
                DEFAULT_TIMEOUT_SECONDS,
            );
            assert_eq!(request.sptd.cdb_length, length as u8);
            assert_eq!(&request.sptd.cdb[..length], &cdb[..]);
        }
        // 其它长度不是合法 SCSI CDB（SPT 只接受 6/10/12/16）。
        for length in [0usize, 1, 5, 7, 11, 13, 15, 17, 32] {
            assert!(!valid_cdb_length(length), "{length} 不应被接受");
        }
        assert!(valid_cdb_length(6));
        assert!(valid_cdb_length(10));
        assert!(valid_cdb_length(12));
        assert!(valid_cdb_length(16));
    }

    #[test]
    fn ioctl_control_codes_match_windows_sdk() {
        assert_eq!(IOCTL_SCSI_PASS_THROUGH_DIRECT, 0x0004_D014);
        assert_eq!(
            ctl_code(
                FILE_DEVICE_CONTROLLER,
                IOCTL_FUNCTION_SCSI_PASS_THROUGH_DIRECT,
                METHOD_BUFFERED,
                FILE_READ_AND_WRITE_ACCESS,
            ),
            0x0004_D014
        );
        // 与官方工具反汇编/PS1 参考实现一致的字面量。
        assert_eq!(IOCTL_SCSI_PASS_THROUGH_DIRECT, 0x4D014);

        assert_eq!(IOCTL_STORAGE_QUERY_PROPERTY, 0x002D_1400);
        assert_eq!(
            ctl_code(
                FILE_DEVICE_MASS_STORAGE,
                IOCTL_FUNCTION_STORAGE_QUERY_PROPERTY,
                METHOD_BUFFERED,
                FILE_ANY_ACCESS,
            ),
            0x002D_1400
        );
        assert_eq!(IOCTL_STORAGE_QUERY_PROPERTY, 0x2D1400);
    }

    #[test]
    fn data_direction_maps_to_scsi_ioctl_values() {
        assert_eq!(DataDirection::Out.raw(), 0);
        assert_eq!(DataDirection::In.raw(), 1);
        assert_eq!(DataDirection::None.raw(), 2);
        assert_eq!(SCSI_IOCTL_DATA_OUT, 0);
        assert_eq!(SCSI_IOCTL_DATA_IN, 1);
        assert_eq!(SCSI_IOCTL_DATA_UNSPECIFIED, 2);
    }

    #[test]
    fn win32_errors_split_into_distinct_classes() {
        assert_eq!(map_win32_error(5, "CreateFileW"), SptiError::AccessDenied);
        assert!(map_win32_error(5, "x").needs_elevation());

        // 1/50 → 不支持直通。
        for code in [1, 50] {
            assert!(matches!(
                map_win32_error(code, "DeviceIoControl"),
                SptiError::InvalidFunction { win32, .. } if win32 == code
            ));
        }
        // 2/3/15（盘符不存在/已拔出）+ 21/1110/1167（未就绪/换盘/移除）→ DeviceNotReady。
        for code in [2, 3, 15, 21, 1110, 1167] {
            assert!(matches!(
                map_win32_error(code, "read"),
                SptiError::DeviceNotReady { win32, .. } if win32 == code
            ));
        }
        // 32（被独占）→ DeviceBusy，提示关闭占用程序。
        let busy = map_win32_error(32, "CreateFileW");
        assert!(matches!(busy, SptiError::DeviceBusy { win32: 32, .. }));
        assert!(busy.to_string().contains("占用"), "{busy}");
        // 121（ERROR_SEM_TIMEOUT）/1460（ERROR_TIMEOUT）→ Timeout（R135：自检超时）。
        for code in [121, 1460] {
            let timeout = map_win32_error(code, "SEND DIAGNOSTIC");
            assert!(matches!(
                timeout,
                SptiError::Timeout { win32, .. } if win32 == code
            ));
            let message = timeout.to_string();
            assert!(message.contains("超时"), "{message}");
            assert!(
                message.contains("不能据此判定设备不支持"),
                "超时不得被说成不支持：{message}"
            );
        }
        // 其余仍是泛化 Io。
        for code in [31, 87, 1117] {
            assert!(matches!(
                map_win32_error(code, "ioctl"),
                SptiError::Io { win32, .. } if win32 == code
            ));
        }
    }

    #[test]
    fn request_with_explicit_timeout_encodes_bounded_time_out_value() {
        // R135：SEND DIAGNOSTIC 自检必须使用调用方给定的有界超时（秒），
        // 而不是固定 360s；超时由内核执行，不产生额外进程/线程。
        let request = build_request(&TEST_CDB, DataDirection::None, 0, ptr::null_mut(), 120);
        assert_eq!(request.sptd.time_out_value, 120);
        let short = build_request(&TEST_CDB, DataDirection::None, 0, ptr::null_mut(), 1);
        assert_eq!(short.sptd.time_out_value, 1);
    }

    #[test]
    fn access_denied_message_explains_platform_privilege_path() {
        let message = SptiError::AccessDenied.to_string();
        #[cfg(not(target_os = "linux"))]
        {
            assert!(message.contains("管理员"), "{message}");
            assert!(message.contains("blushift-drive-helper"), "{message}");
        }
        #[cfg(target_os = "linux")]
        {
            assert!(message.contains("/dev/sr*"), "{message}");
            assert!(message.contains("cdrom"), "{message}");
            assert!(!message.contains("blushift-drive-helper"), "{message}");
        }
    }

    #[test]
    fn identity_errors_explain_refusal() {
        let not_optical = SptiError::NotOpticalDrive {
            peripheral: 0x00,
            vendor: "HL-DT-ST".to_string(),
            model: "DVDRAM GH24NSD1".to_string(),
        };
        let message = not_optical.to_string();
        assert!(message.contains("不是光盘驱动器"), "{message}");
        assert!(message.contains("0x00"), "{message}");

        let not_pioneer = SptiError::NotPioneerDrive {
            vendor: "HL-DT-ST".to_string(),
            model: "BD-RE WH16NS60".to_string(),
        };
        let message = not_pioneer.to_string();
        assert!(message.contains("不是 Pioneer"), "{message}");
        assert!(message.contains("拒绝发送"), "{message}");
        assert!(!not_pioneer.needs_elevation());
    }

    #[test]
    fn sense_parsing_handles_fixed_and_descriptor_formats() {
        // 固定格式：key=MEDIUM ERROR(3)、ASC=0x11、ASCQ=0x00。
        let mut fixed = [0u8; SENSE_BUFFER_LENGTH];
        fixed[0] = 0x70;
        fixed[2] = 0x03;
        fixed[7] = 0x0B;
        fixed[12] = 0x11;
        fixed[13] = 0x00;
        let parsed = parse_sense(&fixed).unwrap();
        assert_eq!(parsed.sense_key, 3);
        assert_eq!(parsed.asc, 0x11);
        assert_eq!(parsed.ascq, 0x00);
        assert_eq!(parsed.response_code, 0x70);

        // 描述符格式：key=5、ASC=0x24、ASCQ=0x00。
        let mut descriptor = [0u8; SENSE_BUFFER_LENGTH];
        descriptor[0] = 0x72;
        descriptor[1] = 0x05;
        descriptor[2] = 0x24;
        descriptor[3] = 0x00;
        let parsed = parse_sense(&descriptor).unwrap();
        assert_eq!(parsed.sense_key, 5);
        assert_eq!(parsed.asc, 0x24);

        // 全 0 = 无 Sense；未知响应码返回 None。
        assert!(parse_sense(&[0u8; SENSE_BUFFER_LENGTH]).is_none());
        let mut unknown = [0u8; SENSE_BUFFER_LENGTH];
        unknown[0] = 0x40;
        assert!(parse_sense(&unknown).is_none());
    }

    #[test]
    fn bad_status_error_carries_sense_and_formats_status() {
        let mut sense = [0u8; SENSE_BUFFER_LENGTH];
        sense[0] = 0x70;
        sense[2] = 0x03;
        sense[12] = 0x11;
        let error = bad_status_error(0x02, sense);
        match &error {
            SptiError::BadStatus {
                scsi_status,
                sense_key,
                asc,
                ascq,
                sense: raw,
            } => {
                assert_eq!(*scsi_status, 0x02);
                assert_eq!(*sense_key, 3);
                assert_eq!(*asc, 0x11);
                assert_eq!(*ascq, 0);
                assert_eq!(*raw, sense);
            }
            other => panic!("期望 BadStatus，得到 {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains("status=0x02"), "{message}");
        assert!(message.contains("sense key=0x3"), "{message}");
        assert!(!error.needs_elevation());
    }

    #[test]
    fn invalid_request_and_short_transfer_messages() {
        let invalid = SptiError::InvalidRequest {
            detail: "测试细节"
        };
        assert!(invalid.to_string().contains("测试细节"));
        let short = SptiError::ShortTransfer {
            expected: 48,
            actual: 16,
        };
        let message = short.to_string();
        assert!(
            message.contains("48") && message.contains("16"),
            "{message}"
        );
        let allocation = SptiError::AllocationFailed { bytes: 4096 };
        assert!(allocation.to_string().contains("4096"));
    }

    #[test]
    fn opening_empty_path_is_rejected_without_touching_device() {
        let error = SptiDevice::open_path("").unwrap_err();
        assert_eq!(
            error,
            SptiError::InvalidRequest {
                detail: "设备路径为空"
            }
        );
    }

    #[test]
    fn opening_path_with_internal_nul_is_rejected_without_touching_device() {
        // 内部 NUL 会让 CreateFileW 截断路径，必须在打开前拒绝。
        let error = SptiDevice::open_path("\\\\.\\F:\0bad").unwrap_err();
        assert_eq!(
            error,
            SptiError::InvalidRequest {
                detail: "设备路径包含内部 NUL 字节"
            }
        );
        assert!(SptiDevice::open_path("\\\\.\\F:\0").is_err());
    }

    #[test]
    fn required_alignment_is_at_least_512_and_power_of_two() {
        // mask=0（对齐无要求）/小 mask → 至少 512。
        for mask in [0u32, 1, 3, 7, 0xF, 0x3F, 0x7F, 0xFF, 0x1FF] {
            assert_eq!(required_alignment(mask), 512, "mask=0x{mask:X}");
        }
        // 更大的 HBA 要求按 mask+1 提升。
        assert_eq!(required_alignment(0x3FF), 1024);
        assert_eq!(required_alignment(0x7FF), 2048);
        assert_eq!(required_alignment(0xFFF), 4096);
        // 非法 mask（非 2^n-1）→ 保守回退 512。
        for mask in [0x1234u32, 0xAAAA_AAAA, 0xFFFF_FFFF] {
            let alignment = required_alignment(mask);
            assert!(alignment.is_power_of_two(), "mask=0x{mask:X}");
            assert_eq!(alignment, 512, "mask=0x{mask:X}");
        }
    }

    #[test]
    fn bounce_decision_uses_pointer_modulo_alignment() {
        assert!(!needs_bounce_buffer(0, 512));
        assert!(!needs_bounce_buffer(512, 512));
        assert!(!needs_bounce_buffer(4096, 512));
        assert!(needs_bounce_buffer(1, 512));
        assert!(needs_bounce_buffer(16, 512));
        assert!(needs_bounce_buffer(0x7FF, 512));
        assert!(needs_bounce_buffer(512, 4096));
    }

    #[test]
    fn aligned_bounce_buffer_is_aligned_zeroed_and_copies_both_ways() {
        for alignment in [MIN_BUFFER_ALIGNMENT, 1024, 4096] {
            let mut buffer = AlignedBounceBuffer::zeroed(256, alignment).unwrap();
            assert_eq!(
                buffer.as_mut_ptr() as usize % alignment,
                0,
                "alignment={alignment}"
            );
            assert_eq!(buffer.as_slice().len(), 256);
            assert!(buffer.as_slice().iter().all(|byte| *byte == 0));
            buffer.as_mut_slice().fill(0xAB);
            assert!(buffer.as_slice().iter().all(|byte| *byte == 0xAB));
            assert_eq!(buffer.as_slice().as_ptr() as usize % alignment, 0);
            buffer.as_mut_slice()[255] = 0x5A;
            assert_eq!(buffer.as_slice()[255], 0x5A);
        }
        // 1 字节、非 2 的幂长度也必须可用。
        let mut odd = AlignedBounceBuffer::zeroed(1, MIN_BUFFER_ALIGNMENT).unwrap();
        assert_eq!(odd.as_slice().len(), 1);
        odd.as_mut_slice()[0] = 7;
        assert_eq!(odd.as_slice(), &[7]);
    }

    #[test]
    fn transfer_rejects_data_direction_none_with_payload_before_device_io() {
        // 句柄无效也不会掩盖参数错误：方向/缓冲矛盾必须在触碰设备前拒绝。
        let mut device = SptiDevice::test_invalid_handle();
        let mut payload = [0u8; 8];
        let error = device
            .transfer(&TEST_CDB, DataDirection::None, &mut payload)
            .unwrap_err();
        assert_eq!(
            error,
            SptiError::InvalidRequest {
                detail: "DataDirection::None 不允许携带数据缓冲"
            }
        );
        // None + 空数据通过参数校验，只因「句柄无效」失败（没有发生设备 I/O）。
        let error = device
            .transfer(&TEST_CDB, DataDirection::None, &mut [])
            .unwrap_err();
        assert!(
            matches!(error, SptiError::InvalidRequest { detail } if detail.contains("句柄无效"))
        );
    }

    #[test]
    fn transfer_rejects_invalid_cdb_length_before_device_io() {
        let mut device = SptiDevice::test_invalid_handle();
        for length in [0usize, 5, 11, 13, 32] {
            let cdb = vec![0u8; length];
            let error = device
                .transfer(&cdb, DataDirection::In, &mut [0u8; 4])
                .unwrap_err();
            assert_eq!(
                error,
                SptiError::InvalidRequest {
                    detail: "CDB 长度必须是 6/10/12/16 字节"
                },
                "length={length}"
            );
        }
    }

    #[test]
    fn spti_device_is_send_but_not_sync() {
        // !Sync 由文件内编译期断言保证（write→readback 序列禁止跨线程穿插）；
        // 这里再确认设备可以移动到工作线程里使用。
        fn assert_send<T: Send>() {}
        assert_send::<SptiDevice>();
    }

    #[test]
    fn test_invalid_handle_device_is_debug_printable() {
        let device = SptiDevice::test_invalid_handle();
        let debug = format!("{device:?}");
        assert!(debug.contains("TEST"), "{debug}");
        assert!(debug.contains("required_alignment"), "{debug}");
        assert_eq!(device.device_path(), "\\\\.\\TEST:");
        assert_eq!(device.required_alignment(), MIN_BUFFER_ALIGNMENT);
    }
}
