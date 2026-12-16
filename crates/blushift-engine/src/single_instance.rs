//! 应用单实例（R120 P0-4）——防止两个 Blushift 进程各自持租约、同时操作同一光驱。
//!
//! ## 背景（审计 R119 §4.3 / §7-P0-4）
//! 应用此前**没有任何单实例保护**（`Cargo.toml` 无 `tauri-plugin-single-instance`、
//! `lib.rs` 只注册 `tauri-plugin-opener`），而设备租约是纯进程内表：用户双击两次就能得到
//! 两个实例，各自认为光驱空闲 → 同盘并发 → mpv/MakeMKV 静默挂起。
//!
//! ## 方案（不新增依赖，离线可构建）
//! 启动时在**创建任何 Tauri state/窗口之前**获取命名互斥
//! [`APP_SINGLE_INSTANCE_LOCK`]（`Local\Blushift.SingleInstance`）：
//! - 首次实例：创建命名对象成功 → 正常启动，并持有句柄直到进程退出（内核随进程退出自动
//!   关闭句柄、销毁对象，崩溃/强杀也不会留下永久锁）；
//! - 已有实例：`ERROR_ALREADY_EXISTS` → **不初始化 Tauri/窗口/state**，弹一个原生提示框
//!   （GUI 进程无控制台）后直接退出；日志里留一条可查记录；
//! - 创建失败（权限/系统限制等异常）：降级为允许启动并记录 warning（不把用户挡在门外）。
//!
//! 与安装器/自动更新/托盘启动的兼容性：
//! - NSIS 安装器/卸载器是**独立进程**，不创建本命名对象 → 不受影响；安装完成后启动新版本
//!   时旧进程已退出、命名对象已销毁 → 正常启动；
//! - 自动更新（R106/R93）是**本进程内的数据更新**，不产生第二个 app 进程；
//! - 应用当前无托盘/无「关窗留在后台」形态（关窗即退出，命名对象随进程销毁）；未来若加托盘，
//!   只要进程不退出，再次双击会被本互斥拦下并提示（不会出现第二个主窗口）。
//! - 不做「聚焦已运行窗口」的跨进程 IPC（需要额外单实例插件/自定义协议）；当前策略与审计
//!   建议一致：**提示 + 拒绝启动**。
//!
//! ## 测试
//! 不启动 UI：单测「同进程第二次获取失败 / Drop 后成功」；跨进程用测试二进制自身作为
//! 「持有单实例互斥的子进程」helper（[`crate::win_named_lock::test_support`]），验证
//! 「已有实例在运行」判定与「子进程退出后内核自动释放」。

use std::io;

use crate::win_named_lock::{NamedLock, APP_SINGLE_INSTANCE_LOCK};

/// 已持有的单实例守卫（RAII）：`Drop` 时关闭命名对象句柄；进程退出时内核兜底。
#[derive(Debug)]
pub struct SingleInstanceGuard {
    _lock: NamedLock,
}

/// 尝试获取**生产单实例**（`Local\Blushift.SingleInstance`）。
///
/// - `Ok(Some(guard))`：本进程是唯一实例（guard 必须存活到进程退出）；
/// - `Ok(None)`：已有实例在运行 → 调用方应提示并退出，**不得创建 Tauri state/窗口**；
/// - `Err`：创建命名互斥失败（异常）→ 调用方可降级启动并记录 warning。
pub fn try_acquire() -> io::Result<Option<SingleInstanceGuard>> {
    try_acquire_named(APP_SINGLE_INSTANCE_LOCK)
}

/// 按指定名称尝试获取单实例守卫（单测注入隔离名称；生产用 [`try_acquire`]）。
pub fn try_acquire_named(name: &str) -> io::Result<Option<SingleInstanceGuard>> {
    Ok(NamedLock::try_acquire(name)?.map(|lock| SingleInstanceGuard { _lock: lock }))
}

/// 已有实例时给用户的提示文案（纯文本；单测可断言关键语义）。
pub fn conflict_message() -> String {
    "Blushift 已经在运行。\n\n\
     为避免两个实例同时占用光驱（可能造成播放/抓取挂起），本次启动已取消。\n\
     请切换到已经打开的 Blushift 窗口，或点击系统托盘图标显示主窗口。"
        .to_string()
}

/// 已有实例时弹原生提示框（GUI 进程通常无控制台；失败忽略，不影响退出）。
pub fn notify_already_running() {
    #[cfg(windows)]
    {
        use core::ffi::c_void;

        #[link(name = "user32")]
        unsafe extern "system" {
            fn MessageBoxW(
                hwnd: *mut c_void,
                text: *const u16,
                caption: *const u16,
                flags: u32,
            ) -> i32;
        }
        /// `MB_OK`。
        const MB_OK: u32 = 0x0000_0000;
        /// `MB_ICONINFORMATION`。
        const MB_ICONINFORMATION: u32 = 0x0000_0040;
        /// `MB_SETFOREGROUND`：提示框置于前台，避免用户看不到。
        const MB_SETFOREGROUND: u32 = 0x0001_0000;
        /// `MB_TOPMOST`：置于最前（紧接启动的提示不应被其它窗口盖住）。
        const MB_TOPMOST: u32 = 0x0004_0000;

        let text: Vec<u16> = conflict_message()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let caption: Vec<u16> = "Blushift"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: text/caption 均以 NUL 结尾且在本调用期间存活；MessageBoxW 不保留指针；
        // hwnd=null 表示无父窗口的顶层提示框。
        unsafe {
            MessageBoxW(
                core::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
            );
        }
    }
    #[cfg(not(windows))]
    {
        // 非 Windows 构建仅打印（本项目 Windows-only；保证交叉编译不引用 user32）。
        eprintln!("{}", conflict_message());
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod tests {
    use super::*;
    use crate::win_named_lock::test_support::{
        HolderProcess, run_with_watchdog, unique_lock_name,
    };
    use std::time::Duration;

    fn unique_name() -> String {
        unique_lock_name(r"Local\BlushiftTest.SingleInstance.")
    }

    #[test]
    fn second_instance_in_process_is_rejected_and_guard_drop_allows_relaunch() {
        let name = unique_name();
        let first = try_acquire_named(&name)
            .expect("创建单实例互斥不应报错")
            .expect("首次启动应获得单实例守卫");
        // 第二个「启动」：命名对象已存在 → None（调用方据此提示并退出）。
        assert!(
            try_acquire_named(&name)
                .expect("第二次调用不应报错")
                .is_none(),
            "已有实例时必须判定为已在运行"
        );
        drop(first);
        // 第一个实例退出（守卫 Drop）→ 命名对象销毁 → 新实例可正常启动。
        assert!(
            try_acquire_named(&name)
                .expect("重启不应报错")
                .is_some(),
            "前一实例退出后应可重新启动"
        );
    }

    #[test]
    fn another_process_holding_the_instance_lock_is_detected() {
        let name = unique_name();
        {
            let _holder = HolderProcess::spawn(&name);
            // 另一个进程持有单实例互斥期间：本进程必须判定「已有实例」。
            assert!(
                try_acquire_named(&name)
                    .expect("检测不应报错")
                    .is_none(),
                "其它进程持有单实例互斥时必须拒绝启动"
            );
        }
        // 子进程退出（或被杀）→ 内核关闭句柄 → 自动释放 → 新实例可启动。
        assert!(
            try_acquire_named(&name)
                .expect("子进程退出后检测不应报错")
                .is_some(),
            "持有进程退出后必须可重新启动（无永久残留锁）"
        );
    }

    #[test]
    fn conflict_message_is_actionable_and_mentions_why() {
        let message = conflict_message();
        assert!(message.contains("已经在运行"), "{message}");
        assert!(message.contains("光驱"), "必须说明为何不允许双开：{message}");
        assert!(
            message.contains("切换到"),
            "必须给出可操作提示：{message}"
        );
        assert!(
            message.contains("系统托盘"),
            "托盘模式必须提示点击托盘图标：{message}"
        );
    }

    // ── R121 边界：同时启动 / 强杀残留 / 创建失败（均带 watchdog，防测试挂死）──

    #[test]
    fn simultaneous_launch_attempts_have_exactly_one_winner() {
        use std::sync::{Arc, Barrier};
        let name = unique_name();
        let attempts = 8usize;
        let attempts_to_launch = test_support_attempts(attempts);
        let results = run_with_watchdog(
            "单实例同时启动（8 线程）",
            Duration::from_secs(60),
            move || {
                let name = Arc::new(name);
                let barrier = Arc::new(Barrier::new(attempts_to_launch));
                let release_barrier = Arc::new(Barrier::new(attempts_to_launch));
                let mut handles = Vec::new();
                for _ in 0..attempts_to_launch {
                    let name = Arc::clone(&name);
                    let barrier = Arc::clone(&barrier);
                    let release_barrier = Arc::clone(&release_barrier);
                    handles.push(std::thread::spawn(move || {
                        barrier.wait();
                        // 成功者的守卫必须存活到所有尝试都结束（否则「获取+立即释放」会让
                        // 后续线程顺序再成功，测不出并发互斥）。
                        let guard = try_acquire_named(&name).expect("同时启动不应报错");
                        let won = guard.is_some();
                        release_barrier.wait();
                        drop(guard);
                        won
                    }));
                }
                handles
                    .into_iter()
                    .map(|handle| handle.join().expect("thread"))
                    .collect::<Vec<bool>>()
            },
        );
        assert_eq!(
            results.iter().filter(|won| **won).count(),
            1,
            "同时启动必须恰好一个实例成功：{results:?}"
        );
    }

    fn test_support_attempts(attempts: usize) -> usize {
        attempts
    }

    #[test]
    fn abrupt_exit_of_running_instance_allows_relaunch() {
        // 首实例被强杀（崩溃/Task Manager）→ 命名对象句柄随进程终止由内核关闭 →
        // 新实例必须能正常启动（不会永久锁死单实例）。
        let name = unique_name();
        {
            let mut holder = HolderProcess::spawn(&name);
            assert!(
                try_acquire_named(&name)
                    .expect("检测不应报错")
                    .is_none(),
                "首实例运行中必须拒绝启动"
            );
            holder.kill_abrupt();
        }
        let relaunched = run_with_watchdog(
            "强杀首实例后重新启动",
            Duration::from_secs(60),
            move || {
                try_acquire_named(&name)
                    .expect("重新启动不应报错")
                    .expect("首实例强杀后应可重新启动")
            },
        );
        drop(relaunched);
    }

    #[test]
    fn creation_failure_is_reported_quickly_for_degraded_startup() {
        // 边界⑤：命名互斥创建失败（非法名称模拟权限/系统异常）→ 快速返回 Err；
        // `lib.rs::run` 对该 Err 的策略是「降级启动 + 记录 warning」，不会挂起/阻止用户。
        let error = run_with_watchdog(
            "单实例创建失败快速返回",
            Duration::from_secs(60),
            || {
                try_acquire_named(r"BlushiftTest\Bad\InstanceName")
                    .expect_err("非法名称必须返回错误而不是挂起")
            },
        );
        assert_ne!(error.raw_os_error(), None, "应携带 Win32 错误码：{error}");
    }
}
