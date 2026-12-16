// Prevents additional console window on Windows in release, DO NOT REMOVE!!
// Linux/L0：`windows_subsystem` 属性只在 Windows 目标生效（非 Windows 上不发出该属性）。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::io::{self, Write};

use blushift_engine::cli::run_headless_entry;
use blushift_engine::headless_runner::{
    DesktopLaunch, EXIT_RUNTIME_ERROR, detect_desktop_headless_launch, help_text,
};

const DESKTOP_HELP: &str = "\
blushift — Blushift 桌面应用 + 统一 Headless/WebUI

用法：
  blushift                        启动桌面 GUI（Tauri 2）
  blushift --headless [选项]      无头 + 内置 WebUI（等同 serve）
  blushift serve [选项]           无头 + 内置 WebUI
  blushift daemon [选项]          Headless V2 daemon + 内置 WebUI
  blushift --force-gui            强制桌面模式（Linux 需要 DISPLAY 或 WAYLAND_DISPLAY）
  blushift --version, -V          显示版本
  blushift --help, -h             显示本帮助

运行 blushift --headless --help 查看无头选项。
运行 blushift-cli --help 查看统一 Agent-first CLI 用法。
";

fn write_stdout(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

// Windows release 使用 GUI 子系统，输出句柄可能不可用。
fn print_info(text: &str) {
    if write_stdout(text).is_err() {
        let _ = io::stderr().write_all(text.as_bytes());
    }
}

#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console_if_needed() {
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }

    let handles = [io::stdout().as_raw_handle(), io::stderr().as_raw_handle()];
    if handles
        .iter()
        .all(|handle| handle.is_null() || *handle as isize == -1)
    {
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let launch = detect_desktop_headless_launch(&args);
    #[cfg(all(windows, not(debug_assertions)))]
    if !matches!(launch, DesktopLaunch::Gui) {
        attach_parent_console_if_needed();
    }
    match launch {
        DesktopLaunch::Help(None) => print_info(DESKTOP_HELP),
        DesktopLaunch::Help(Some(mode)) => print_info(&help_text("blushift", mode)),
        DesktopLaunch::Version => print_info(concat!("blushift ", env!("CARGO_PKG_VERSION"), "\n")),
        DesktopLaunch::ForceGuiUnavailable => {
            let _ = writeln!(
                io::stderr(),
                "[GUI_DISPLAY_UNAVAILABLE] Linux 上 --force-gui 需要 DISPLAY 或 WAYLAND_DISPLAY。\n\
                 请设置图形显示环境后重试，或使用 --headless。"
            );
            std::process::exit(EXIT_RUNTIME_ERROR);
        }
        DesktopLaunch::Headless { automatic, options } => {
            if automatic && options.is_ok() {
                let _ = writeln!(
                    io::stderr(),
                    "[blushift] 未检测到 DISPLAY/WAYLAND_DISPLAY，自动进入无头 + WebUI 模式"
                );
            }
            let outcome = run_headless_entry("blushift", options);
            let _ = write_stdout(&outcome.stdout);
            let _ = io::stderr().write_all(outcome.stderr.as_bytes());
            std::process::exit(outcome.exit_code);
        }
        DesktopLaunch::Gui => blushift_lib::run(),
    }
}
