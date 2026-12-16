//! H1：Headless 完成后弹仓 / 收回托盘（Windows `IOCTL_STORAGE_*`；Linux
//! `CDROMEJECT`/`CDROMCLOSETRAY`）。
//!
//! 安全边界：
//! - **只在任务终态且策略允许时调用**（决策在 `controller::decide_eject` 纯函数里，单测覆盖）；
//! - 打开设备只用于发一条**标准媒体弹出/装载控制码**：不读扇区、不改写媒体、不操作文件系统；
//! - 打开/发送失败只返回可读错误（调用方只记录到状态/事件，绝不让任务失败或 panic）；
//! - 不支持的平台明确返回「不支持自动弹仓」，不做任何设备操作。
//!
//! 路径约定：Windows 设备名 `\\.\X:`（X 为盘符大写字母）；Linux 为 `/dev/srN`。
//! 这里只接受单盘符/槽位字符，拒绝路径分隔符等任意字符串拼进设备名。

/// `IOCTL_STORAGE_EJECT_MEDIA`（`CTL_CODE(IOCTL_STORAGE_BASE=0x2D, 0x0202, METHOD_BUFFERED, FILE_ANY_ACCESS)`）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;

/// `IOCTL_STORAGE_LOAD_MEDIA`（`CTL_CODE(IOCTL_STORAGE_BASE=0x2D, 0x0203, METHOD_BUFFERED, FILE_ANY_ACCESS)`）：
/// Windows 上用于马达托盘/吸入式光驱的**收回/装载**介质。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const IOCTL_STORAGE_LOAD_MEDIA: u32 = 0x002D_480C;

/// 当前平台是否支持自动弹仓/收回（Windows + Linux）。
pub(crate) const fn eject_platform_supported() -> bool {
    cfg!(any(windows, target_os = "linux"))
}

/// 构造设备路径：Windows `f`/`F`/`F:` → `\\.\F:`；Linux → `/dev/srN`。
pub(crate) fn eject_device_path(drive: char) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        crate::linux_hw::slot_device_path(drive)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let letter = drive.to_ascii_uppercase();
        if !letter.is_ascii_uppercase() {
            return None;
        }
        Some(format!(r"\\.\{letter}:"))
    }
}

/// 不支持平台的明确错误文案（也用于 UI 说明）。
///
/// Windows/Linux 构建里只在单测/文档中使用（真实实现不会走到这里）。
#[cfg_attr(any(windows, target_os = "linux"), allow(dead_code))]
pub(crate) fn unsupported_eject_message(drive: char) -> String {
    let letter = drive.to_ascii_uppercase();
    format!(
        "[HEADLESS_EJECT_UNSUPPORTED] 当前平台不支持自动弹仓（仅 Windows/Linux 支持；光驱 {letter}: 保持原状）。\
         抓取产物不受影响，可手动按光驱面板按钮弹出。"
    )
}

/// 弹出指定光驱介质（阻塞、很短；失败返回可读错误）。
///
/// 调用方保证：只在任务终态、且该盘已不被本应用其它任务持有时调用；错误只记录。
pub(crate) fn eject_drive(drive: char) -> Result<(), String> {
    if !eject_platform_supported() {
        return Err(unsupported_eject_message(drive));
    }
    #[cfg(windows)]
    {
        tray_control_windows(
            drive,
            IOCTL_STORAGE_EJECT_MEDIA,
            "弹出",
            "HEADLESS_EJECT",
        )
    }
    #[cfg(target_os = "linux")]
    {
        tray_control_linux(drive, false)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(unsupported_eject_message(drive))
    }
}

/// 收回（装载）指定光驱托盘（Windows `IOCTL_STORAGE_LOAD_MEDIA`；Linux `CDROMCLOSETRAY`）。
///
/// 用于马达托盘/吸入式光驱：抓取完成后可按策略自动收回，避免托盘长期伸出。
#[allow(dead_code)] // 公开给后续 headless 策略接线；当前只由单测/诊断使用。
pub(crate) fn close_tray(drive: char) -> Result<(), String> {
    if !eject_platform_supported() {
        return Err(unsupported_eject_message(drive));
    }
    #[cfg(windows)]
    {
        tray_control_windows(
            drive,
            IOCTL_STORAGE_LOAD_MEDIA,
            "收回",
            "HEADLESS_CLOSE_TRAY",
        )
    }
    #[cfg(target_os = "linux")]
    {
        tray_control_linux(drive, true)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(unsupported_eject_message(drive))
    }
}

#[cfg(target_os = "linux")]
fn tray_control_linux(drive: char, close: bool) -> Result<(), String> {
    let path = eject_device_path(drive).ok_or_else(|| {
        format!("[HEADLESS_EJECT_INVALID_DRIVE] 光驱槽位非法（需要 '0'..='9' / 'a'..='z'）：{drive:?}")
    })?;
    let device = std::path::Path::new(&path);
    if close {
        crate::linux_hw::close_tray(device)
    } else {
        crate::linux_hw::eject_tray(device)
    }
}

#[cfg(windows)]
fn tray_control_windows(
    drive: char,
    ioctl_code: u32,
    action: &str,
    error_prefix: &str,
) -> Result<(), String> {
    use std::ffi::c_void;
    use std::ptr;

    // Win32 基础常量（`winnt.h` / `fileapi.h` / `winioctl.h`）。
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    let path = eject_device_path(drive).ok_or_else(|| {
        format!("[HEADLESS_EJECT_INVALID_DRIVE] 光驱盘符非法（需要 A-Z 单字母）：{drive:?}")
    })?;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;

    // 先按读写打开；部分系统/驱动只允许只读句柄发弹仓控制码，失败再降级只读重试。
    let mut last_open_error = 0u32;
    for access in [GENERIC_READ | GENERIC_WRITE, GENERIC_READ] {
        // SAFETY: `wide` 是以 NUL 结尾的宽字符串；其余指针为空/指向本次调用的有效变量。
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                share,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // SAFETY: GetLastError 无参数、线程局部，随时可调用。
            last_open_error = unsafe { GetLastError() };
            continue;
        }
        let mut returned: u32 = 0;
        // SAFETY: handle 是刚打开的有效设备句柄；输入/输出缓冲均为空（该 IOCTL 不需要缓冲）。
        let ok = unsafe {
            DeviceIoControl(
                handle,
                ioctl_code,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        // SAFETY: GetLastError 仅在失败后调用；CloseHandle 关闭本次打开的句柄，失败无副作用。
        let ioctl_error = (ok == 0).then(|| unsafe { GetLastError() });
        unsafe {
            CloseHandle(handle);
        }
        return match ioctl_error {
            None => Ok(()),
            Some(code) => Err(format!(
                "[{error_prefix}_FAILED] {action}控制码发送失败（光驱 {drive}，Win32 错误码 {code}）；\
                 产物不受影响，可手动按光驱面板按钮操作"
            )),
        };
    }
    Err(format!(
        "[{error_prefix}_OPEN_FAILED] 无法打开光驱 {drive}: 的独占设备句柄（Win32 错误码 {last_open_error}）；\
         可能有其它程序正在占用该光驱，产物不受影响，可手动操作"
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（绝不调用 eject_drive：这里只验证纯路径构造/错误文案/常量；真实弹仓无法在单测验证）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn device_path_uses_single_uppercase_drive_letter() {
        assert_eq!(eject_device_path('f').as_deref(), Some(r"\\.\F:"));
        assert_eq!(eject_device_path('F').as_deref(), Some(r"\\.\F:"));
        assert_eq!(eject_device_path('z').as_deref(), Some(r"\\.\Z:"));
        assert!(eject_device_path('1').is_none());
        assert!(eject_device_path('\\').is_none());
        assert!(eject_device_path(':').is_none());
        assert!(eject_device_path(' ').is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_device_path_uses_sr_node() {
        // 纯路径映射：不发送任何 ioctl。
        assert_eq!(eject_device_path('0').as_deref(), Some("/dev/sr0"));
        assert_eq!(eject_device_path('9').as_deref(), Some("/dev/sr9"));
        assert_eq!(eject_device_path('a').as_deref(), Some("/dev/sr10"));
        assert_eq!(eject_device_path('f').as_deref(), Some("/dev/sr15"));
        // 大写 'F' 是 Windows 盘符，绝不能误当成 sr15。
        assert_eq!(eject_device_path('F'), None);
        assert!(eject_device_path('\\').is_none());
        assert!(eject_device_path(':').is_none());
        assert!(eject_device_path(' ').is_none());
    }

    #[test]
    fn ioctl_constant_matches_ctl_code() {
        // CTL_CODE(0x2D, 0x0202, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0) = 0x2D<<16 | 0x0202<<2。
        assert_eq!(IOCTL_STORAGE_EJECT_MEDIA, 0x002D_4808);
        // CTL_CODE(0x2D, 0x0203, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0)。
        assert_eq!(IOCTL_STORAGE_LOAD_MEDIA, 0x002D_480C);
    }

    #[test]
    fn unsupported_message_is_actionable_and_coded() {
        let message = unsupported_eject_message('f');
        assert!(message.contains("HEADLESS_EJECT_UNSUPPORTED"), "{message}");
        assert!(message.contains("仅 Windows"), "{message}");
        assert!(message.contains("F:"), "{message}");
        assert!(message.contains("手动"), "{message}");
    }

    #[test]
    fn platform_flag_matches_compile_target() {
        assert_eq!(
            eject_platform_supported(),
            cfg!(any(windows, target_os = "linux"))
        );
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    #[test]
    fn unsupported_platform_returns_explicit_error() {
        let error = eject_drive('F').expect_err("不支持平台必须返回不支持");
        assert!(error.contains("HEADLESS_EJECT_UNSUPPORTED"), "{error}");
        let error = close_tray('F').expect_err("不支持平台必须返回不支持");
        assert!(error.contains("HEADLESS_EJECT_UNSUPPORTED"), "{error}");
    }
}
