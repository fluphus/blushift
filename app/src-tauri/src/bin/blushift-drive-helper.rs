//! Blushift 驱动模式提权助手（UAC helper）可执行文件入口。
//!
//! 这是一个**薄入口**：真正的参数解析、单实例、父进程看门狗、命名管道服务器与请求
//! 分发都在 `blushift_engine::scsi::helper_process::run_helper`（因此 `cargo check --lib` /
//! `cargo test --lib` 覆盖除真实 UAC/光驱之外的全部逻辑）。
//!
//! 启动方式（只由主程序通过 `ShellExecuteExW` + `"runas"` 启动；不要手工常驻）：
//!
//! ```text
//! blushift-drive-helper.exe --session-token <32位hex> --parent-pid <主程序pid> [--allow-nv-write]
//! ```
//!
//! 退出码见 `scsi::helper_process` 文档（2=已有实例，3=参数非法，4=环境不可用，
//! 5=父进程退出，6=致命错误）。日志写到 `%LOCALAPPDATA%\Blushift\logs\drive-helper.log`。

// release 构建不弹控制台窗口（helper 由主程序以 SW_HIDE 启动，本身无 UI）。
// Linux/L0：`windows_subsystem` 只在 Windows 目标生效；非 Windows 上不给该属性。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
fn main() {
    // 直接使用统一内核的 helper 实现（桌面 crate 仅 re-export 同一模块，便于旧引用/测试）。
    let exit_code =
        blushift_engine::scsi::helper_process::run_helper(std::env::args().skip(1));
    std::process::exit(exit_code);
}

/// Linux/macOS：UAC 提权 helper 不存在等价物（无 UAC；Linux L2 计划 polkit/udev ACL）。
/// 明确返回“不支持”和稳定退出码，而不是 panic/静默成功。
#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!(
        "[blushift-drive-helper] 不支持当前平台：驱动模式提权 helper 仅适用于 Windows（UAC）。\
         Linux 上不启动提权进程（见 docs/LINUX-BUILD.md 的平台能力矩阵）"
    );
    // 2 = 环境不可用（与 scsi::helper_process 的“已有实例”分开：这里是平台不支持）。
    std::process::exit(2);
}
