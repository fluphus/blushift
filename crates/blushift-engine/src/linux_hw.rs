#![cfg(target_os = "linux")]
// 本模块按「完整平台硬件 API」实现（枚举/状态/TOC/托盘/SG_IO/sysfs/mount/statvfs），
// 部分诊断辅助（如 `is_device_busy`、`LinuxCdToc::audio_track_count`、`SgIoOutcome::remaining`）
// 当前调用方尚未全部使用；保留它们是为了把内核 ABI 与错误分类集中在一个可审计位置，
// 而不是让调用方各自复制。模块是 `pub(crate)`，这些项不会进入公开 API。
#![allow(dead_code)]
//! Linux 光驱硬件层：把**全部** Linux 内核光学设备 FFI（`open`/`close`/`ioctl`/
//! `statvfs`）集中在本模块，供 `disc` / `scsi` / `cd` / `headless_daemon` 共用。
//!
//! # 边界
//!
//! - 纯字段解析/常量/`/sys`/`/proc` 文本协议复用
//!   [`blushift_core::linux_sys`]（零 `unsafe`），本模块只保留系统调用与内核 ABI；
//! - 不依赖任何新 crate（无 `libc`/`nix`）：FFI 声明是手写的最小集合；
//! - 所有设备句柄用 RAII（[`SrHandle`]）持有，`Drop` 关闭；打开一律带
//!   `O_NONBLOCK`，空托盘/坏盘不会把调用线程永久挂起；
//! - 写操作（`SG_IO` DATA-OUT）只在调用方显式要求可写时使用 `O_RDWR`；
//!   只读查询/`INQUIRY` 用 `O_RDONLY`；
//! - **单元测试绝不发送真实 `CDROMEJECT`/`SG_IO`**：测试只覆盖常量、ABI 布局、
//!   槽位映射与纯错误映射。
//!
//! # 关键内核常量（`linux/cdrom.h`、`linux/sg.h`）
//!
//! | 名称 | 值 | 用途 |
//! |---|---|---|
//! | `CDROMREADTOCHDR` | `0x5305` | 读 TOC 头（首/末轨） |
//! | `CDROMREADTOCENTRY` | `0x5306` | 读单条 TOC 项（LBA） |
//! | `CDROMEJECT` | `0x5309` | 托盘弹出 |
//! | `CDROMCLOSETRAY` | `0x5319` | 托盘收回 |
//! | `CDROM_DRIVE_STATUS` | `0x5326` | 驱动器/托盘状态 |
//! | `CDROM_DISC_STATUS` | `0x5327` | 盘片类型（Audio/Mixed/Data） |
//! | `SG_IO` | `0x2285` | SCSI 命令直通 |
//!
//! 这些常量不在这里重复定义，直接复用 `blushift_core::linux_sys` 的单一真值源。

use std::ffi::CString;
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::raw::{c_char, c_int, c_ulong, c_void};
use std::path::{Path, PathBuf};

use blushift_core::linux_sys::{
    CDROMCLOSETRAY, CDROMEJECT, CDROMREADTOCENTRY, CDROMREADTOCHDR, CDROM_DISC_STATUS,
    CDROM_DRIVE_STATUS, LinuxMountInfo, SG_IO, SysfsDriveIdentity, device_path_for_slot,
    device_path_for_sr, find_mount_for_device, parse_sysfs_drive_identity, slot_char_for_sr,
    sr_index_from_name, sr_index_from_slot,
};

// ─── Linux 常量（`asm-generic/fcntl.h` / `errno.h`）────────────────────────────

/// `O_RDONLY`。
const O_RDONLY: c_int = 0;
/// `O_RDWR`。
const O_RDWR: c_int = 2;
/// `O_NONBLOCK`（`asm-generic/fcntl.h` 为 `00004000`）。
const O_NONBLOCK: c_int = 0o4000;
/// `O_CLOEXEC`：避免 fork/exec 的子进程继承光驱句柄（cyranip/flac 不持有设备）。
const O_CLOEXEC: c_int = 0o2000000;

/// `EPERM`。
const EPERM: i32 = 1;
/// `EACCES`。
const EACCES: i32 = 13;
/// `EBUSY`。
const EBUSY: i32 = 16;
/// `ENODEV`。
const ENODEV: i32 = 19;
/// `EINVAL`。
const EINVAL: i32 = 22;
/// `ENOTTY`（"inappropriate ioctl"）。
const ENOTTY: i32 = 25;
/// `ENOSYS`。
const ENOSYS: i32 = 38;
/// `ETIMEDOUT`。
const ETIMEDOUT: i32 = 110;
/// `ENOMEDIUM`（没有介质）。
const ENOMEDIUM: i32 = 123;
/// `ENXIO`。
const ENXIO: i32 = 6;
/// `ENOENT`。
const ENOENT: i32 = 2;

/// `CDROM_LBA`：TOC 地址按 LBA 返回（`linux/cdrom.h`）。
pub const CDROM_LBA: u8 = 0x01;
/// `CDROM_LEADOUT`：lead-out 伪轨号。
pub const CDROM_LEADOUT: u8 = 0xAA;
/// `CDROM_DATA_TRACK`：control 位 2（数据轨）。
pub const CDROM_DATA_TRACK: u8 = 0x04;

/// `SG_DXFER_NONE`：无数据阶段。
pub const SG_DXFER_NONE: i32 = -1;
/// `SG_DXFER_TO_DEV`：host → device。
pub const SG_DXFER_TO_DEV: i32 = -2;
/// `SG_DXFER_FROM_DEV`：device → host。
pub const SG_DXFER_FROM_DEV: i32 = -3;

/// SCSI 状态：命令成功。
pub const SCSI_STATUS_GOOD: u8 = 0x00;
/// SCSI 状态：CHECK CONDITION（Sense 有效）。
pub const SCSI_STATUS_CHECK_CONDITION: u8 = 0x02;

/// SCSI host byte：成功。
pub const DID_OK: u16 = 0x00;
/// SCSI host byte：设备未连接。
pub const DID_NO_CONNECT: u16 = 0x01;
/// SCSI host byte：总线忙。
pub const DID_BUS_BUSY: u16 = 0x02;
/// SCSI host byte：超时。
pub const DID_TIME_OUT: u16 = 0x03;
/// SCSI host byte：目标不存在。
pub const DID_BAD_TARGET: u16 = 0x04;
/// SCSI host byte：命令被中止。
pub const DID_ABORT: u16 = 0x05;
/// SCSI host byte：传输错误。
pub const DID_ERROR: u16 = 0x07;

/// SCSI driver byte：成功。
pub const DRIVER_OK: u16 = 0x00;
/// SCSI driver byte：驱动忙。
pub const DRIVER_BUSY: u16 = 0x01;
/// SCSI driver byte：超时。
pub const DRIVER_TIMEOUT: u16 = 0x06;
/// SCSI driver byte：硬错误。
pub const DRIVER_HARD: u16 = 0x07;
/// SCSI driver byte：Sense 有效（与状态位或运算）。
pub const DRIVER_SENSE: u16 = 0x08;

/// 单条 `SG_IO` 命令允许的最大 Sense 字节（调用方最多读取 32 字节）。
pub const SG_MAX_SENSE: usize = 32;

// ─── 最小 FFI（无 libc 依赖）────────────────────────────────────────────────────

unsafe extern "C" {
    /// `int open(const char *pathname, int flags, ...)`：第三个参数只在 `O_CREAT` 时使用。
    ///
    /// 必须声明为 C 可变参数：`std` 运行时在该 target 上以 variadic 签名定义 `open`
    /// 包装符号，固定三参数声明会触发 `invalid_runtime_symbol_definitions`。
    fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
    /// `int close(int fd)`。
    fn close(fd: c_int) -> c_int;
    /// `int ioctl(int fd, unsigned long request, ...)`。
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    /// `int statvfs(const char *restrict path, struct statvfs *restrict buf)`。
    fn statvfs(path: *const c_char, buf: *mut StatVfs) -> c_int;
}

/// 只读取前 5 个字段（glibc/x86_64 稳定布局），其余用尾随缓冲吸收不同 libc 版本
/// 的 `f_fsid`/`f_type`/spare 差异。`statvfs` 只会写入自己结构体的大小，因此传入
/// **更大**的缓冲是安全的；本结构体前 5 个字段的顺序/类型在所有 Linux 架构一致。
#[repr(C)]
struct StatVfs {
    f_bsize: c_ulong,
    f_frsize: c_ulong,
    f_blocks: c_ulong,
    f_bfree: c_ulong,
    f_bavail: c_ulong,
    /// 吸收后续字段与未来 libc 扩展（实际 `struct statvfs` 远小于该值）。
    _tail: [u8; 192],
}

// 前 5 个字段必须是连续、无填充的整数；保证我们读取的偏移与内核/glibc 一致。
const _: () = assert!(size_of::<StatVfs>() == 5 * size_of::<c_ulong>() + 192);

/// 把路径转成 `CString`（含内部 NUL 时返回 `InvalidInput`）。
fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "设备路径包含内部 NUL 字节"))
}

/// 把错误号映射成「权限被拒绝」。
fn is_permission_error(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(EPERM | EACCES))
}

/// 把错误号映射成「没有介质/设备不存在」。
fn is_not_ready_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ENOMEDIUM | ENXIO | ENODEV | ENOENT)
    )
}

// ─── 光驱槽位映射 ──────────────────────────────────────────────────────────────

/// 把盘符字符严格规范化为 Linux 槽位（`'0'..='9'`、`'a'..='z'`）。
///
/// Linux 槽位与 Windows 盘符空间**严格不相交**：`'A'..='Z'` 是 Windows 盘符，
/// **绝不**折叠成小写槽位（`'F'` 不是 `sr15`；要 `sr15` 请显式使用 `'f'` 或
/// `/dev/sr15`）。只有 [`sr_index_from_slot`] 接受的字符才返回 `Some`。
pub fn normalize_slot_char(drive: char) -> Option<char> {
    sr_index_from_slot(drive).map(|_| drive)
}

/// 盘符字符 → Linux `/dev/srN` 节点路径。
pub fn slot_device_path(drive: char) -> Option<String> {
    let slot = normalize_slot_char(drive)?;
    device_path_for_slot(slot)
}

/// `/dev/srN` 节点是否存在（只读 `stat`，不打开设备）。
pub fn device_node_exists(drive: char) -> bool {
    slot_device_path(drive).is_some_and(|path| Path::new(&path).exists())
}

/// 盘符字符 → `srN` 索引。
pub fn sr_index_for_drive(drive: char) -> Option<u8> {
    normalize_slot_char(drive).and_then(sr_index_from_slot)
}

// ─── 设备句柄（RAII）────────────────────────────────────────────────────────────

/// 打开的 `/dev/srN` 句柄：`Drop` 关闭 fd；`writable` 记录实际打开模式。
#[derive(Debug)]
pub struct SrHandle {
    fd: OwnedFd,
    writable: bool,
    path: PathBuf,
}

impl SrHandle {
    /// 原始 fd（仅在调用期间有效；句柄 Drop 后失效）。
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// 是否以可写模式打开（`O_RDWR` 成功）。
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// 打开的设备路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 转移 fd 所有权（调用方负责关闭；本模块内部用于 `SptiDevice` 持有 fd）。
    pub fn into_raw_fd(self) -> RawFd {
        self.fd.into_raw_fd()
    }
}

/// 关闭裸 fd（与 [`SrHandle::into_raw_fd`] 配对；重复关闭/负 fd 是安全的）。
pub fn close_raw_fd(fd: RawFd) {
    if fd >= 0 {
        // SAFETY: fd 由 open(2) 返回且归调用方所有；本函数只关闭一次，调用方保证
        // 转移所有权后不再使用该 fd。close 失败（EINTR/EIO）不重试，避免关闭别人
        // 复用后的 fd（POSIX close 语义）。
        unsafe {
            close(fd);
        }
    }
}

/// 打开光驱节点（**总是** `O_NONBLOCK`，空托盘不会阻塞）。
///
/// `writable=true` 时先尝试 `O_RDWR`，被拒绝（普通用户通常不在 `cdrom` 组）则降级为
/// `O_RDONLY` 并在 [`SrHandle::is_writable`] 中如实返回 `false`；只读命令仍可用，
/// 写命令由上层根据可写标志给出权限提示。
pub fn open_sr_nonblock(path: &Path, writable: bool) -> io::Result<SrHandle> {
    let c_path = c_path(path)?;
    let flags = O_NONBLOCK | O_CLOEXEC;
    let mut writable = writable;
    let fd = if writable {
        // SAFETY: c_path 以 NUL 结尾且在本调用期间存活；`open` 不保留指针。
        let fd = unsafe { open(c_path.as_ptr(), O_RDWR | flags, 0o666) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if is_permission_error(&error) {
                writable = false;
                // SAFETY: 同上。
                unsafe { open(c_path.as_ptr(), O_RDONLY | flags, 0o666) }
            } else {
                return Err(error);
            }
        } else {
            fd
        }
    } else {
        // SAFETY: 同上。
        unsafe { open(c_path.as_ptr(), O_RDONLY | flags, 0o666) }
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd 由成功的 open(2) 返回，所有权转移给 OwnedFd，Drop 时 close。
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    Ok(SrHandle {
        fd,
        writable,
        path: path.to_path_buf(),
    })
}

// ─── sr 槽位枚举 ───────────────────────────────────────────────────────────────

/// 扫描一个目录里的 `srN` 条目（返回索引，不排序）。
fn sr_indexes_in(dir: &Path) -> io::Result<Vec<u8>> {
    let mut indexes = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Some(index) = sr_index_from_name(&name) {
            indexes.push(index);
        }
    }
    Ok(indexes)
}

/// 枚举本机 `srN` 光驱槽位（`'0'..='9'`、`'a'..='z'`）。
///
/// 优先扫描 `/sys/class/block`（稳定、无需打开设备）；`/sys` 不可用或不含光驱时
/// 回退 `/dev/sr*`。结果按 `srN` 数字索引升序去重。
pub fn enumerate_sr_slots() -> io::Result<Vec<char>> {
    let mut indexes = match sr_indexes_in(Path::new("/sys/class/block")) {
        Ok(indexes) if !indexes.is_empty() => indexes,
        Ok(_) => Vec::new(),
        Err(_) => Vec::new(),
    };
    if indexes.is_empty() {
        indexes = sr_indexes_in(Path::new("/dev"))?;
    }
    indexes.sort_unstable();
    indexes.dedup();
    Ok(indexes
        .into_iter()
        .filter_map(slot_char_for_sr)
        .collect())
}

// ─── `/sys` / `/proc` 观测 ─────────────────────────────────────────────────────

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
}

/// 读取 `/sys/block/srN/device/{vendor,model,rev}` 并解析光驱身份。
///
/// 只读 sysfs，不打开设备；任一字段缺失按空串处理（部分 USB 桥不提供 `rev`）。
pub fn read_sysfs_identity(sr_index: u8) -> Option<SysfsDriveIdentity> {
    let base = PathBuf::from(format!("/sys/block/sr{sr_index}/device"));
    if !base.is_dir() {
        return None;
    }
    let vendor = read_trimmed(&base.join("vendor"));
    let model = read_trimmed(&base.join("model"));
    let revision = read_trimmed(&base.join("rev"));
    if vendor.is_none() && model.is_none() && revision.is_none() {
        return None;
    }
    Some(parse_sysfs_drive_identity(
        vendor.as_deref(),
        model.as_deref(),
        revision.as_deref(),
    ))
}

/// 读取 `/sys/block/srN/size`（512 字节扇区）换算成字节。
///
/// 空托盘通常为 `0`；本函数不打开设备、不读盘（只读 sysfs）。
pub fn read_sysfs_capacity_bytes(sr_index: u8) -> Option<u64> {
    let raw = read_trimmed(&PathBuf::from(format!("/sys/block/sr{sr_index}/size")))?;
    let sectors = raw.parse::<u64>().ok()?;
    if sectors == 0 {
        return None;
    }
    sectors.checked_mul(512)
}

/// 读取 `/proc/self/mounts`（回退 `/proc/mounts`）并查找设备挂载点。
pub fn find_mount_info(device: &Path) -> Option<LinuxMountInfo> {
    let device = device.to_string_lossy();
    for path in ["/proc/self/mounts", "/proc/mounts"] {
        if let Ok(content) = fs::read_to_string(path) {
            if let Some(info) = find_mount_for_device(&content, &device) {
                return Some(info);
            }
        }
    }
    None
}

/// 读取挂载点容量 `(total_bytes, available_bytes)`。
///
/// 使用 `statvfs(2)`；只读文件系统元数据，不读盘片内容。失败/无容量返回 `None`。
pub fn statvfs_capacity(mount_point: &Path) -> Option<(u64, u64)> {
    let c_path = c_path(mount_point).ok()?;
    // SAFETY: 结构体全 0 是合法位模式；`statvfs` 只写自己的结构体（小于本缓冲）。
    let mut buf: StatVfs = unsafe { core::mem::zeroed() };
    // SAFETY: c_path 以 NUL 结尾且在本调用期间存活；buf 指向本函数栈上、足够大的缓冲。
    let rc = unsafe { statvfs(c_path.as_ptr(), &mut buf) };
    if rc != 0 {
        return None;
    }
    let block_size = if buf.f_frsize != 0 {
        buf.f_frsize as u64
    } else {
        buf.f_bsize as u64
    };
    let total = (buf.f_blocks as u64).saturating_mul(block_size);
    let available = (buf.f_bavail as u64).saturating_mul(block_size);
    Some((total, available))
}

// ─── 托盘/盘片状态 ioctl ────────────────────────────────────────────────────────

/// `ioctl(fd, request)`（无参数）。
fn ioctl_no_arg(fd: RawFd, request: u64) -> io::Result<i32> {
    // SAFETY: fd 来自 open(2) 且在本调用期间有效；该 ioctl 不需要参数指针。
    let rc = unsafe { ioctl(fd, request as c_ulong) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// `ioctl(fd, request, pointer)`（有单个指针参数）。
fn ioctl_ptr<T>(fd: RawFd, request: u64, arg: &mut T) -> io::Result<c_int> {
    // SAFETY: fd 有效；arg 指向本调用期间存活的、布局正确的内核结构体。
    let rc = unsafe { ioctl(fd, request as c_ulong, arg as *mut T) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// 查询驱动器/托盘状态（`CDROM_DRIVE_STATUS` → `CDS_*`）。
pub fn query_drive_status(device: &Path) -> io::Result<i32> {
    let handle = open_sr_nonblock(device, false)?;
    ioctl_no_arg(handle.as_raw_fd(), CDROM_DRIVE_STATUS)
}

/// 查询盘片类型（`CDROM_DISC_STATUS` → `CDS_*`）。
pub fn query_disc_status(device: &Path) -> io::Result<i32> {
    let handle = open_sr_nonblock(device, false)?;
    ioctl_no_arg(handle.as_raw_fd(), CDROM_DISC_STATUS)
}

/// 弹出托盘（`CDROMEJECT`；标准、非强制）。
pub fn eject_tray(device: &Path) -> Result<(), String> {
    tray_control(device, CDROMEJECT, "弹出")
}

/// 收回托盘（`CDROMCLOSETRAY`；马达托盘/吸入式）。
pub fn close_tray(device: &Path) -> Result<(), String> {
    tray_control(device, CDROMCLOSETRAY, "收回")
}

fn tray_control(device: &Path, request: u64, action: &str) -> Result<(), String> {
    let handle = open_sr_nonblock(device, false).map_err(|error| {
        if is_permission_error(&error) {
            format!(
                "[LINUX_OPTICAL_PERMISSION] 无法打开光驱设备 {}（{error}）：需要 /dev/sr* 权限\
                 （可加入 cdrom/optical 组：sudo usermod -aG cdrom $USER）",
                device.display()
            )
        } else {
            format!(
                "[LINUX_OPTICAL_OPEN_FAILED] 无法打开光驱设备 {}：{error}；\
                 产物不受影响，可手动按光驱面板按钮操作",
                device.display()
            )
        }
    })?;
    ioctl_no_arg(handle.as_raw_fd(), request).map(|_| ()).map_err(|error| {
        format!(
            "[LINUX_OPTICAL_TRAY_FAILED] 托盘{action}控制码发送失败（{}，Linux errno {:?}）：{error}；\
             产物不受影响，可手动按光驱面板按钮操作",
            device.display(),
            error.raw_os_error()
        )
    })
}

// ─── CD TOC（CDROMREADTOCHDR / CDROMREADTOCENTRY）─────────────────────────────

/// `struct cdrom_tochdr`（`linux/cdrom.h`）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CdromTocHeader {
    first_track: u8,
    last_track: u8,
}

/// `struct cdrom_tocentry`（`linux/cdrom.h`，x86_64 布局为 12 字节）。
///
/// 内核 UAPI 原文（已在本机 WSL 的 `/usr/include/linux/cdrom.h` 核实）：
///
/// ```c
/// struct cdrom_tocentry {
///     __u8 cdte_track;
///     __u8 cdte_adr : 4;
///     __u8 cdte_ctrl : 4;
///     __u8 cdte_format;
///     union cdrom_addr cdte_addr;
///     __u8 cdte_datamode;
/// };
/// ```
///
/// GCC/Clang 位域 ABI 按目标字节序分配：**小端**（x86_64/aarch64）从最低位开始，
/// 因此 `cdte_adr` = 低 4 位、`cdte_ctrl` = 高 4 位；大端相反。内核字节绝不能
/// 直接当 Windows `ADR/CONTROL` 使用（Windows 的 ADR 在高 4 位）——统一经
/// [`decode_adr_ctrl`] 转换。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CdromTocEntry {
    track: u8,
    adr_ctrl: u8,
    format: u8,
    _reserved: u8,
    lba: u32,
    data_mode: u8,
    _padding: [u8; 3],
}

const _: () = assert!(size_of::<CdromTocEntry>() == 12);

/// 内核 `cdrom_tocentry.adr_ctrl` 字节 → `(adr, control)`。
///
/// `/usr/include/linux/cdrom.h` 中 `cdte_adr:4` 在前、`cdte_ctrl:4` 在后：
/// - little-endian：`adr` = 低 4 位（`& 0x0F`），`control` = 高 4 位（`>> 4`）；
/// - big-endian：位域从高字节开始分配，`adr` = 高 4 位，`control` = 低 4 位。
const fn decode_adr_ctrl(adr_ctrl: u8) -> (u8, u8) {
    #[cfg(target_endian = "little")]
    {
        (adr_ctrl & 0x0F, (adr_ctrl >> 4) & 0x0F)
    }
    #[cfg(target_endian = "big")]
    {
        ((adr_ctrl >> 4) & 0x0F, adr_ctrl & 0x0F)
    }
}

/// 单条 TOC 轨道。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxTocEntry {
    /// 轨道号（1–99）。
    pub number: u8,
    /// ADR（1 = 位置信息）。
    pub adr: u8,
    /// CONTROL（bit2 = 数据轨）。
    pub control: u8,
    /// 是否数据轨。
    pub is_data: bool,
    /// 轨道起始 LBA。
    pub lba: u32,
}

/// 内核 `CDROMREADTOCHDR`/`CDROMREADTOCENTRY` 读出的 TOC。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxCdToc {
    /// 首轨号。
    pub first_track: u8,
    /// 末轨号。
    pub last_track: u8,
    /// 轨道列表（不含 lead-out）。
    pub entries: Vec<LinuxTocEntry>,
    /// lead-out 起始 LBA（读取失败时为 `None`）。
    pub leadout_lba: Option<u32>,
}

impl LinuxCdToc {
    /// 是否没有任何轨道（空白/未写入介质）。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 音频轨数量。
    pub fn audio_track_count(&self) -> usize {
        self.entries.iter().filter(|entry| !entry.is_data).count()
    }

    /// 数据轨数量。
    pub fn data_track_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_data).count()
    }
}

/// 校验 `CDROMREADTOCHDR` 头并返回要枚举的轨号范围。
///
/// `first == 0 && last == 0` 是空白/未写入介质的合法响应（部分 USB 桥/虚拟光驱），
/// 返回 `Ok(None)`；调用方直接返回空 [`LinuxCdToc`]（不读取必然失败的 lead-out）。
/// 其它 `first == 0` / `first > last` / `last > 99` 仍是非法头。
fn toc_track_range(first_track: u8, last_track: u8) -> io::Result<Option<(u8, u8)>> {
    if first_track == 0 && last_track == 0 {
        return Ok(None);
    }
    if first_track == 0 || first_track > last_track || last_track > 99 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("内核返回非法 TOC 头：first={first_track} last={last_track}"),
        ));
    }
    Ok(Some((first_track, last_track)))
}

/// 用内核 `CDROMREADTOCHDR`/`CDROMREADTOCENTRY` 读取 CD TOC（只读）。
///
/// `CDROMREADTOCENTRY` 以 LBA 口径读取（`cdte_format = CDROM_LBA`）；lead-out 读取
/// 失败不致命（部分 USB 桥不返回 AAh 伪轨），留给调用方按空 TOC 处理。
/// 空白介质（首末轨均为 0）返回空的 [`LinuxCdToc`]，不 loop/不误报错误。
pub fn read_cd_toc(device: &Path) -> io::Result<LinuxCdToc> {
    let handle = open_sr_nonblock(device, false)?;
    let fd = handle.as_raw_fd();
    let mut header = CdromTocHeader::default();
    ioctl_ptr(fd, CDROMREADTOCHDR, &mut header)?;
    let Some((first_track, last_track)) = toc_track_range(header.first_track, header.last_track)?
    else {
        return Ok(LinuxCdToc {
            first_track: 0,
            last_track: 0,
            entries: Vec::new(),
            leadout_lba: None,
        });
    };

    let read_entry = |track: u8| -> io::Result<CdromTocEntry> {
        let mut entry = CdromTocEntry {
            track,
            format: CDROM_LBA,
            ..CdromTocEntry::default()
        };
        ioctl_ptr(fd, CDROMREADTOCENTRY, &mut entry)?;
        Ok(entry)
    };

    let mut entries = Vec::with_capacity(usize::from(last_track));
    for number in first_track..=last_track {
        let entry = read_entry(number)?;
        let (adr, control) = decode_adr_ctrl(entry.adr_ctrl);
        entries.push(LinuxTocEntry {
            number,
            adr,
            control,
            is_data: control & CDROM_DATA_TRACK != 0,
            lba: entry.lba,
        });
    }
    let leadout_lba = read_entry(CDROM_LEADOUT).ok().map(|entry| entry.lba);
    Ok(LinuxCdToc {
        first_track,
        last_track,
        entries,
        leadout_lba,
    })
}

// ─── SG_IO（SCSI 直通）──────────────────────────────────────────────────────────

/// 数据方向（映射 `SG_DXFER_*`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SgDirection {
    /// device → host（INQUIRY / READ TOC / READ CAPACITY）。
    FromDevice,
    /// host → device（WRITE BUFFER 等写命令）。
    ToDevice,
    /// 无数据阶段（SEND DIAGNOSTIC / SET CD SPEED）。
    None,
}

impl SgDirection {
    /// 映射为 `sg_io_hdr.dxfer_direction`。
    pub const fn raw(self) -> i32 {
        match self {
            Self::FromDevice => SG_DXFER_FROM_DEV,
            Self::ToDevice => SG_DXFER_TO_DEV,
            Self::None => SG_DXFER_NONE,
        }
    }
}

/// 内核 `struct sg_io_hdr`（`linux/sg.h`）的 **x86_64 精确 ABI**，88 字节。
///
/// 字段顺序/类型必须与内核 UAPI 逐字节一致；`resid` 是 `__s32`（可为负），
/// `usr_ptr` 是 8 字节指针。布局由单测锁定（`size_of == 88`）。
#[repr(C)]
#[derive(Debug)]
pub struct SgIoHdr {
    /// `'S'`（0x53）。
    pub interface_id: i32,
    /// `SG_DXFER_*`。
    pub dxfer_direction: i32,
    /// CDB 长度（字节）。
    pub cmd_len: u8,
    /// Sense 缓冲最大长度。
    pub mx_sb_len: u8,
    /// iovec 数量（本项目恒 0）。
    pub iovec_count: u16,
    /// 数据阶段长度（字节）。
    pub dxfer_len: u32,
    /// 数据缓冲指针。
    pub dxferp: *mut c_void,
    /// CDB 指针。
    pub cmdp: *mut u8,
    /// Sense 缓冲指针。
    pub sbp: *mut u8,
    /// 毫秒超时。
    pub timeout: u32,
    /// 标志（恒 0）。
    pub flags: u32,
    /// 调用方私有 id（恒 0）。
    pub pack_id: i32,
    /// 用户指针（恒 null）。
    pub usr_ptr: *mut c_void,
    /// SCSI 状态字节。
    pub status: u8,
    /// 屏蔽后的状态（驱动使用）。
    pub masked_status: u8,
    /// 消息状态。
    pub msg_status: u8,
    /// 实际写入的 Sense 字节数。
    pub sb_len_wr: u8,
    /// host byte（`DID_*`）。
    pub host_status: u16,
    /// driver byte（`DRIVER_*`）。
    pub driver_status: u16,
    /// 剩余未传输字节。
    pub resid: i32,
    /// 命令耗时（毫秒，驱动可能填 0）。
    pub duration: u32,
    /// 杂项信息（驱动使用）。
    pub info: u32,
}

// 编译期锁定 x86_64 Linux 内核 ABI。
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<SgIoHdr>() == 88);
    assert!(core::mem::offset_of!(SgIoHdr, interface_id) == 0);
    assert!(core::mem::offset_of!(SgIoHdr, dxfer_direction) == 4);
    assert!(core::mem::offset_of!(SgIoHdr, cmd_len) == 8);
    assert!(core::mem::offset_of!(SgIoHdr, mx_sb_len) == 9);
    assert!(core::mem::offset_of!(SgIoHdr, iovec_count) == 10);
    assert!(core::mem::offset_of!(SgIoHdr, dxfer_len) == 12);
    assert!(core::mem::offset_of!(SgIoHdr, dxferp) == 16);
    assert!(core::mem::offset_of!(SgIoHdr, cmdp) == 24);
    assert!(core::mem::offset_of!(SgIoHdr, sbp) == 32);
    assert!(core::mem::offset_of!(SgIoHdr, timeout) == 40);
    assert!(core::mem::offset_of!(SgIoHdr, flags) == 44);
    assert!(core::mem::offset_of!(SgIoHdr, pack_id) == 48);
    assert!(core::mem::offset_of!(SgIoHdr, usr_ptr) == 56);
    assert!(core::mem::offset_of!(SgIoHdr, status) == 64);
    assert!(core::mem::offset_of!(SgIoHdr, masked_status) == 65);
    assert!(core::mem::offset_of!(SgIoHdr, msg_status) == 66);
    assert!(core::mem::offset_of!(SgIoHdr, sb_len_wr) == 67);
    assert!(core::mem::offset_of!(SgIoHdr, host_status) == 68);
    assert!(core::mem::offset_of!(SgIoHdr, driver_status) == 70);
    assert!(core::mem::offset_of!(SgIoHdr, resid) == 72);
    assert!(core::mem::offset_of!(SgIoHdr, duration) == 76);
    assert!(core::mem::offset_of!(SgIoHdr, info) == 80);
};

/// 一次 `SG_IO` 的内核返回值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SgIoOutcome {
    /// SCSI 状态字节（0 = GOOD）。
    pub scsi_status: u8,
    /// host byte（`DID_*`）。
    pub host_status: u16,
    /// driver byte（`DRIVER_*`，可能含 `DRIVER_SENSE` 位）。
    pub driver_status: u16,
    /// 驱动上报的剩余未传输字节（可为负 = 未定义）。
    pub resid: i32,
    /// 实际传输的字节数（`dxfer_len - max(resid, 0)`）。
    pub transferred: usize,
    /// 实际 Sense 字节（最多 32 字节；无 Sense 为空）。
    pub sense: Vec<u8>,
    /// 驱动上报的耗时（毫秒；可能为 0）。
    pub duration_ms: u32,
}

impl SgIoOutcome {
    /// 命令是否成功（SCSI GOOD 且无 host/driver 传输错误）。
    pub fn is_success(&self) -> bool {
        self.scsi_status == SCSI_STATUS_GOOD
            && self.host_status == DID_OK
            && (self.driver_status & !DRIVER_SENSE) == DRIVER_OK
    }

    /// 是否有 Sense（`DRIVER_SENSE` 或非空 sense 缓冲）。
    pub fn has_sense(&self) -> bool {
        (self.driver_status & DRIVER_SENSE) != 0 || !self.sense.is_empty()
    }

    /// Sense Key（固定/描述符格式均可；无 Sense/未知格式返回 `None`）。
    pub fn sense_key(&self) -> Option<u8> {
        let first = *self.sense.first()?;
        match first & 0x7F {
            0x70 | 0x71 => self.sense.get(2).map(|byte| byte & 0x0F),
            0x72 | 0x73 => self.sense.get(1).map(|byte| byte & 0x0F),
            _ => None,
        }
    }

    /// `(sense_key, asc, ascq)`；无 Sense 返回 `None`。
    pub fn sense_triplet(&self) -> Option<(u8, u8, u8)> {
        let first = *self.sense.first()?;
        match first & 0x7F {
            0x70 | 0x71 => Some((self.sense[2] & 0x0F, *self.sense.get(12)?, *self.sense.get(13)?)),
            0x72 | 0x73 => Some((self.sense[1] & 0x0F, *self.sense.get(2)?, *self.sense.get(3)?)),
            _ => None,
        }
    }

    /// 是否「没有介质」（sense 2/3A/00 或 2/04/01）。
    pub fn is_medium_not_present(&self) -> bool {
        matches!(self.sense_triplet(), Some((2, 0x3A, 0x00) | (2, 0x04, 0x01)))
    }

    /// 是否超时（driver/host byte 或 SCSI sense 均未给出明确错误时由调用方判断）。
    pub fn is_timeout(&self) -> bool {
        self.host_status == DID_TIME_OUT
            || (self.driver_status & !DRIVER_SENSE) == DRIVER_TIMEOUT
    }

    /// 剩余未传输字节的绝对值（负值按 0 处理）。
    pub fn remaining(&self) -> usize {
        usize::try_from(self.resid.max(0)).unwrap_or(0)
    }
}

/// `execute_sg_io` 的错误分类。
#[derive(Debug)]
pub enum SgIoError {
    /// `open`/`ioctl` 返回 `EACCES`/`EPERM`：需要 `/dev/sr*` 权限。
    PermissionDenied,
    /// 没有介质/设备不存在/未就绪（`ENOMEDIUM`/`ENXIO`/`ENODEV`/`ENOENT`）。
    NotReady,
    /// 其它 I/O 错误（保留原始 `io::Error`，便于上层区分 `ENOTTY`/`EBUSY` 等）。
    Io(io::Error),
}

impl SgIoError {
    /// 由 `io::Error` 分类。
    pub fn from_io(error: io::Error) -> Self {
        if is_permission_error(&error) {
            Self::PermissionDenied
        } else if is_not_ready_error(&error) {
            Self::NotReady
        } else {
            Self::Io(error)
        }
    }

    /// 原始 errno（`None` = 非 OS 错误）。
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::PermissionDenied => Some(EACCES),
            Self::NotReady => Some(ENOMEDIUM),
            Self::Io(error) => error.raw_os_error(),
        }
    }
}

impl fmt::Display for SgIoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied => write!(
                formatter,
                "打开/操作光驱设备被拒绝（EACCES/EPERM）：需要 /dev/sr* 权限\
                 （可加入 cdrom/optical 组：sudo usermod -aG cdrom $USER）"
            ),
            Self::NotReady => write!(formatter, "光驱未就绪/没有介质（ENOMEDIUM/ENXIO）"),
            Self::Io(error) => write!(formatter, "SG_IO 失败：{error}"),
        }
    }
}

impl std::error::Error for SgIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// 对已打开的 fd 执行一次 `SG_IO`（不接管 fd 所有权）。
///
/// `timeout_ms` 直接写入 `sg_io_hdr.timeout`（毫秒），由内核执行；本函数不创建
/// 线程/进程。`data` 必须与 `direction` 一致（`None` 只允许空切片）。
pub(crate) fn execute_sg_io_on_fd(
    fd: RawFd,
    cdb: &[u8],
    direction: SgDirection,
    data: &mut [u8],
    timeout_ms: u32,
) -> Result<SgIoOutcome, SgIoError> {
    if cdb.is_empty() || cdb.len() > u8::MAX as usize {
        return Err(SgIoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SCSI CDB 长度必须在 1..=255 字节",
        )));
    }
    if direction == SgDirection::None && !data.is_empty() {
        return Err(SgIoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SgDirection::None 不允许携带数据缓冲",
        )));
    }
    let dxfer_len = u32::try_from(data.len()).map_err(|_| {
        SgIoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "数据传输长度超出 SG_IO u32 上限",
        ))
    })?;
    if fd < 0 {
        return Err(SgIoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "设备 fd 无效",
        )));
    }

    let mut sense = [0u8; SG_MAX_SENSE];
    let dxferp = if data.is_empty() {
        std::ptr::null_mut()
    } else {
        data.as_mut_ptr().cast::<c_void>()
    };
    let mut hdr = SgIoHdr {
        interface_id: i32::from(b'S'),
        dxfer_direction: direction.raw(),
        cmd_len: cdb.len() as u8,
        mx_sb_len: sense.len() as u8,
        iovec_count: 0,
        dxfer_len,
        dxferp,
        cmdp: cdb.as_ptr().cast_mut(),
        sbp: sense.as_mut_ptr(),
        timeout: timeout_ms.max(1),
        flags: 0,
        pack_id: 0,
        usr_ptr: std::ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };

    // SAFETY: fd 由调用方保证在本次调用期间有效；hdr 按内核 `sg_io_hdr` 精确布局
    // 初始化，`cmdp`/`sbp`/`dxferp` 均指向本调用期间存活的缓冲。
    let rc = unsafe { ioctl(fd, SG_IO as c_ulong, &mut hdr as *mut SgIoHdr) };
    if rc < 0 {
        return Err(SgIoError::from_io(io::Error::last_os_error()));
    }

    let sense_len = usize::from(hdr.sb_len_wr).min(SG_MAX_SENSE);
    let remaining = usize::try_from(hdr.resid.max(0)).unwrap_or(0);
    let transferred = (dxfer_len as usize).saturating_sub(remaining.min(dxfer_len as usize));
    Ok(SgIoOutcome {
        scsi_status: hdr.status,
        host_status: hdr.host_status,
        driver_status: hdr.driver_status,
        resid: hdr.resid,
        transferred,
        sense: sense[..sense_len].to_vec(),
        duration_ms: hdr.duration,
    })
}

/// 打开 `device` 并执行一次 `SG_IO`（RAII 关闭）。
///
/// `writable=true` 时尝试 `O_RDWR`（被拒绝则降级只读，写命令随后会得到明确的
/// 权限错误）；`writable=false` 只用 `O_RDONLY`。
pub fn execute_sg_io(
    device: &Path,
    cdb: &[u8],
    direction: SgDirection,
    data: &mut [u8],
    timeout_ms: u32,
    writable: bool,
) -> Result<SgIoOutcome, SgIoError> {
    let handle = open_sr_nonblock(device, writable).map_err(SgIoError::from_io)?;
    execute_sg_io_on_fd(handle.as_raw_fd(), cdb, direction, data, timeout_ms)
}

// ─── 错误映射（供 `scsi`/`cd` 层共享）────────────────────────────────────────

/// 把 `SG_IO` 的错误号映射成「SCSI 直通不支持」的 errno（`ENOTTY` 语义）。
pub fn unsupported_ioctl_error() -> io::Error {
    io::Error::from_raw_os_error(ENOTTY)
}

/// 是否为 `ENOTTY`/`ENOSYS`（ioctl 不被该驱动支持）。
pub fn is_unsupported_ioctl(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(ENOTTY | ENOSYS))
}

/// 是否为 `EINVAL`（部分 USB 桥对不支持的 CDB 返回该错误）。
pub fn is_invalid_argument(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(EINVAL))
}

/// 是否为设备忙（`EBUSY`）。
pub fn is_device_busy(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(EBUSY))
}

/// 是否为超时（`ETIMEDOUT`）。
pub fn is_timeout(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(ETIMEDOUT))
}

/// 由 `path` 推断 `srN` 索引（支持 `/dev/sr0`、`/sys/class/block/sr0`、`sr0`）。
pub fn sr_index_from_device_path(path: &Path) -> Option<u8> {
    path.to_str().and_then(sr_index_from_name)
}

/// 由 `path` 推断光驱槽位字符。
pub fn slot_char_from_device_path(path: &Path) -> Option<char> {
    sr_index_from_device_path(path).and_then(slot_char_for_sr)
}

/// `/dev/srN` 节点是否存在（索引版）。
pub fn sr_node_exists(sr_index: u8) -> bool {
    Path::new(&device_path_for_sr(sr_index)).exists()
}

// ─── 测试（绝不发送真实 ioctl）─────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use blushift_core::linux_sys::{CDS_AUDIO, CDS_DISC_OK, CDS_MIXED, CDS_NO_DISC, CDS_TRAY_OPEN};

    #[test]
    fn sg_io_header_layout_matches_linux_uapi() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<SgIoHdr>(), 88);
            assert_eq!(core::mem::align_of::<SgIoHdr>(), 8);
        }
        assert_eq!(i32::from(b'S'), 0x53);
        assert_eq!(SG_IO, 0x2285);
    }

    #[test]
    fn cdrom_toc_entry_layout_is_twelve_bytes() {
        assert_eq!(size_of::<CdromTocEntry>(), 12);
        assert_eq!(size_of::<CdromTocHeader>(), 2);
        assert_eq!(CDROM_LBA, 1);
        assert_eq!(CDROM_LEADOUT, 0xAA);
        assert_eq!(CDROM_DATA_TRACK, 0x04);
    }

    #[test]
    fn cdrom_tocentry_adr_ctrl_bitfields_match_kernel_header() {
        // /usr/include/linux/cdrom.h: `cdte_adr : 4; cdte_ctrl : 4;`。
        // 小端：adr = 低 4 位、control = 高 4 位。内核字节 0x41 = ADR 1 + CONTROL 4
        // （数据轨）；Windows ADR/CONTROL 字节恰好相反（0x14）。
        #[cfg(target_endian = "little")]
        {
            assert_eq!(decode_adr_ctrl(0x41), (1, 4));
            assert_eq!(decode_adr_ctrl(0x14), (4, 1));
            assert_eq!(decode_adr_ctrl(0x00), (0, 0));
            assert_eq!(decode_adr_ctrl(0x1B), (0xB, 1));
        }
        #[cfg(target_endian = "big")]
        {
            assert_eq!(decode_adr_ctrl(0x14), (1, 4));
            assert_eq!(decode_adr_ctrl(0x41), (4, 1));
        }
        // CONTROL 全 4 位（PRE/DCP/Data/4CH）都必须原样保留。
        let (adr, control) = decode_adr_ctrl(0xF1);
        assert_eq!(adr, 1);
        assert_eq!(control, 0x0F);
        assert_eq!(control & CDROM_DATA_TRACK, CDROM_DATA_TRACK);
        assert_eq!(control & 0x08, 0x08); // 4CH
        assert_eq!(control & 0x02, 0x02); // DCP
        assert_eq!(control & 0x01, 0x01); // PRE
    }

    #[test]
    fn blank_disc_toc_header_returns_empty_without_looping() {
        // first=last=0：空白/未写入介质 → 空 TOC（不读 0 号轨/lead-out）。
        assert_eq!(toc_track_range(0, 0).unwrap(), None);
        let toc = LinuxCdToc {
            first_track: 0,
            last_track: 0,
            entries: Vec::new(),
            leadout_lba: None,
        };
        assert!(toc.is_empty());
        assert_eq!(toc.audio_track_count(), 0);
        assert_eq!(toc.data_track_count(), 0);
        // 正常范围。
        assert_eq!(toc_track_range(1, 2).unwrap(), Some((1, 2)));
        assert_eq!(toc_track_range(2, 2).unwrap(), Some((2, 2)));
        // 其它非法组合仍报 InvalidData。
        for (first, last) in [(0, 1), (2, 1), (1, 100)] {
            let error = toc_track_range(first, last).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn slot_normalization_covers_linux_slots_without_uppercase_folding() {
        for (index, slot) in (0u8..=35).filter_map(|index| slot_char_for_sr(index).map(|s| (index, s))) {
            assert_eq!(normalize_slot_char(slot), Some(slot));
            assert_eq!(
                slot_device_path(slot),
                Some(format!("/dev/sr{index}")),
                "槽位 {slot:?}"
            );
            assert_eq!(sr_index_for_drive(slot), Some(index));
            if slot.is_ascii_lowercase() {
                let uppercase = slot.to_ascii_uppercase();
                // Windows 盘符与 Linux 槽位严格不相交：绝不能把 'F' 当成 sr15。
                assert_eq!(normalize_slot_char(uppercase), None, "'{uppercase}' 是 Windows 盘符");
                assert_eq!(slot_device_path(uppercase), None);
                assert_eq!(sr_index_for_drive(uppercase), None);
            }
        }
        assert_eq!(normalize_slot_char('F'), None);
        assert_eq!(slot_device_path('F'), None);
        assert_eq!(normalize_slot_char('f'), Some('f'));
        assert_eq!(slot_device_path('f'), Some("/dev/sr15".to_string()));
        for invalid in ['-', ':', '/', ' ', '\0', 'é', '中', '\n'] {
            assert_eq!(normalize_slot_char(invalid), None, "必须拒绝 {invalid:?}");
            assert_eq!(slot_device_path(invalid), None);
        }
    }

    #[test]
    fn device_path_parser_recognizes_sys_dev_and_bare_names() {
        assert_eq!(sr_index_from_device_path(Path::new("/dev/sr0")), Some(0));
        assert_eq!(
            sr_index_from_device_path(Path::new("/sys/class/block/sr12")),
            Some(12)
        );
        assert_eq!(sr_index_from_device_path(Path::new("sr35")), Some(35));
        assert_eq!(sr_index_from_device_path(Path::new("/dev/sr36")), None);
        assert_eq!(
            slot_char_from_device_path(Path::new("/dev/sr10")),
            Some('a')
        );
        assert_eq!(
            slot_char_from_device_path(Path::new("/dev/sr9")),
            Some('9')
        );
    }

    #[test]
    fn sg_direction_maps_to_kernel_constants() {
        assert_eq!(SgDirection::None.raw(), -1);
        assert_eq!(SgDirection::ToDevice.raw(), -2);
        assert_eq!(SgDirection::FromDevice.raw(), -3);
        assert_eq!(SG_DXFER_NONE, -1);
        assert_eq!(SG_DXFER_TO_DEV, -2);
        assert_eq!(SG_DXFER_FROM_DEV, -3);
    }

    #[test]
    fn sg_errors_map_permission_not_ready_and_other() {
        assert!(matches!(
            SgIoError::from_io(io::Error::from_raw_os_error(EACCES)),
            SgIoError::PermissionDenied
        ));
        assert!(matches!(
            SgIoError::from_io(io::Error::from_raw_os_error(EPERM)),
            SgIoError::PermissionDenied
        ));
        for code in [ENOMEDIUM, ENXIO, ENODEV, ENOENT] {
            assert!(
                matches!(
                    SgIoError::from_io(io::Error::from_raw_os_error(code)),
                    SgIoError::NotReady
                ),
                "errno {code}"
            );
        }
        assert!(matches!(
            SgIoError::from_io(io::Error::from_raw_os_error(EIO_PLACEHOLDER)),
            SgIoError::Io(_)
        ));
    }

    /// `EIO` 在 Linux 为 5；单独命名避免与其它平台混淆。
    const EIO_PLACEHOLDER: i32 = 5;

    #[test]
    fn sg_outcome_reports_sense_and_timeout() {
        let mut sense = vec![0u8; SG_MAX_SENSE];
        sense[0] = 0x70;
        sense[2] = 0x02;
        sense[12] = 0x3A;
        let outcome = SgIoOutcome {
            scsi_status: SCSI_STATUS_CHECK_CONDITION,
            host_status: DID_OK,
            driver_status: DRIVER_SENSE,
            resid: 0,
            transferred: 0,
            sense,
            duration_ms: 1,
        };
        assert_eq!(outcome.sense_key(), Some(2));
        assert_eq!(outcome.sense_triplet(), Some((2, 0x3A, 0x00)));
        assert!(outcome.is_medium_not_present());
        assert!(!outcome.is_success());

        let timeout = SgIoOutcome {
            scsi_status: 0,
            host_status: DID_TIME_OUT,
            driver_status: DRIVER_TIMEOUT,
            resid: -5,
            transferred: 0,
            sense: Vec::new(),
            duration_ms: 5000,
        };
        assert!(timeout.is_timeout());
        assert_eq!(timeout.remaining(), 0);
        assert_eq!(timeout.duration_ms, 5000);
    }

    #[test]
    fn sg_outcome_parses_descriptor_sense_format() {
        let outcome = SgIoOutcome {
            scsi_status: SCSI_STATUS_CHECK_CONDITION,
            host_status: DID_OK,
            driver_status: DRIVER_SENSE,
            resid: 0,
            transferred: 0,
            sense: vec![0x72, 0x05, 0x24, 0x00],
            duration_ms: 0,
        };
        assert_eq!(outcome.sense_key(), Some(5));
        assert_eq!(outcome.sense_triplet(), Some((5, 0x24, 0x00)));
        assert!(!outcome.is_medium_not_present());
    }

    #[test]
    fn error_classification_helpers_match_errno() {
        assert!(is_unsupported_ioctl(&io::Error::from_raw_os_error(ENOTTY)));
        assert!(is_unsupported_ioctl(&io::Error::from_raw_os_error(ENOSYS)));
        assert!(is_invalid_argument(&io::Error::from_raw_os_error(EINVAL)));
        assert!(is_device_busy(&io::Error::from_raw_os_error(EBUSY)));
        assert!(is_timeout(&io::Error::from_raw_os_error(ETIMEDOUT)));
        assert!(!is_permission_error(&io::Error::from_raw_os_error(EINVAL)));
    }

    #[test]
    fn drive_and_disc_status_constants_are_the_kernel_values() {
        // 只锁定常量语义，不触碰任何设备。
        assert_eq!(CDROM_DRIVE_STATUS, 0x5326);
        assert_eq!(CDROM_DISC_STATUS, 0x5327);
        assert_eq!(CDS_NO_DISC, 1);
        assert_eq!(CDS_TRAY_OPEN, 2);
        assert_eq!(CDS_DISC_OK, 4);
        assert_eq!(CDS_AUDIO, 100);
        assert_eq!(CDS_MIXED, 105);
    }

    #[test]
    fn capacity_from_invalid_sysfs_index_is_none() {
        // sr255 不存在：只读 sysfs，返回 None（不打开设备）。
        assert_eq!(read_sysfs_capacity_bytes(255), None);
        assert!(!sr_node_exists(255));
    }

    #[test]
    fn statvfs_capacity_works_for_a_regular_directory() {
        // 非光驱路径：只验证 statvfs 结构读取正确，不涉及任何硬件。
        let current = std::env::current_dir().expect("cwd");
        let (total, available) = statvfs_capacity(&current).expect("statvfs(cwd)");
        assert!(total > 0, "total={total}");
        assert!(available <= total, "available={available} total={total}");
    }

    #[test]
    fn c_path_rejects_internal_nul() {
        let error = c_path(Path::new("/dev/sr0\0bad")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn empty_enumerate_is_safe_on_any_host() {
        // 只读 /sys 或 /dev；没有光驱的 CI 主机应得到空列表而非错误/panic。
        let slots = enumerate_sr_slots().unwrap_or_default();
        for slot in slots {
            assert!(sr_index_from_slot(slot).is_some());
        }
    }
}
