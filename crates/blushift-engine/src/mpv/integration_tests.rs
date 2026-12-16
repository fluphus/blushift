//! 真实 mpv.exe 集成测试（无光驱、`--idle` 场景）。
//!
//! 默认 `#[ignore]`（避免每次 `cargo test` 都拉起 mpv），手动运行：
//!
//! ```text
//! # 需要 app/src-tauri 下有已构建的 lib（cargo test 会先编译）
//! cargo test --lib mpv::integration_tests -- --ignored --nocapture
//! ```
//!
//! mpv.exe 查找顺序：
//! 1. 环境变量 `BLUSHIFT_MPV_EXE`；
//! 2. 仓库内 `.scratch/mpv-full/mpv.exe`（M0 下载的 mpv v0.42.0 full，gitignore）。
//!
//! 未找到时测试打印 skip 并直接返回（不失败），便于无 mpv 的开发机/CI。
//! 所有测试只用 `--idle` + `--vo=null --audio=no --video=no`：不建窗口、不碰光驱、不读盘。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::{MpvController, MpvError, MpvEvent, MpvIpc, MpvProcess};

/// 覆盖基础参数：无窗口/无 GPU/无声音，只验证进程 + IPC 控制面。
fn headless_args() -> Vec<String> {
    vec![
        "--vo=null".to_string(),
        "--audio=no".to_string(),
        "--video=no".to_string(),
    ]
}

fn find_mpv_exe() -> Option<PathBuf> {
    if let Ok(from_env) = std::env::var("BLUSHIFT_MPV_EXE") {
        let path = PathBuf::from(from_env);
        if path.is_file() {
            return Some(path);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")); // app/src-tauri
    let workspace = manifest.parent()?.parent()?; // bluray-suite
    let candidate = workspace.join(".scratch").join("mpv-full").join("mpv.exe");
    candidate.is_file().then_some(candidate)
}

fn spawn_idle_controller() -> Option<MpvController> {
    let Some(exe) = find_mpv_exe() else {
        eprintln!("[skip] 未找到 mpv.exe（BLUSHIFT_MPV_EXE 或 .scratch/mpv-full/mpv.exe）");
        return None;
    };
    eprintln!("[info] mpv exe: {}", exe.display());
    let env = HashMap::new();
    match MpvController::spawn(&exe, &headless_args(), &env) {
        Ok(controller) => Some(controller),
        Err(err) => {
            // 环境问题（缺 VC 运行库/被安全软件拦截）不应伪装成通过。
            panic!("启动 mpv 失败: {err}");
        }
    }
}

#[test]
#[ignore = "需要本机 mpv.exe（--idle 无盘场景）；用 --ignored 运行"]
fn idle_mpv_version_observe_discnav_quit() {
    let Some(controller) = spawn_idle_controller() else {
        return;
    };
    assert!(controller.is_running(), "spawn 后 mpv 应仍在运行");
    assert!(controller.is_connected(), "spawn 返回时应已连上 IPC");
    assert!(
        controller.pipe_name().starts_with("blushift-"),
        "管道名应为随机前缀: {}",
        controller.pipe_name()
    );

    // 1) 基础 properties：字符串与布尔反序列化。
    let version: String = controller
        .get_property("mpv-version")
        .expect("get_property mpv-version");
    eprintln!("[info] mpv-version = {version}");
    assert!(
        version.starts_with("mpv v0.42"),
        "unexpected version: {version}"
    );
    let keep_open: bool = controller
        .get_property("keep-open")
        .expect("get_property keep-open");
    assert!(keep_open, "--keep-open=yes 应反映为 keep-open=yes");

    // 2) 无盘时 path/disc-menu-active 不可用 → 属性错误（实测 "property unavailable"）。
    match controller.get_property_raw("path") {
        Err(MpvError::Property { name, error }) => {
            assert_eq!(name, "path");
            assert!(
                error.contains("unavailable"),
                "unexpected path error: {error}"
            );
        }
        other => panic!("idle 时 path 应不可用，got {other:?}"),
    }

    // 3) observe disc-menu-active：idle 时 observe 本身成功，并立即补发一帧无数值事件。
    let observed = controller
        .observe("disc-menu-active")
        .expect("observe disc-menu-active");
    let first = observed
        .recv_timeout(Duration::from_secs(5))
        .expect("observe 后应收到首帧 property-change");
    match &first {
        MpvEvent::PropertyChange { name, data, .. } => {
            assert_eq!(name, "disc-menu-active");
            assert!(data.is_null(), "无盘时首帧无 data（实测），got {data:?}");
        }
        other => panic!("unexpected first event: {other:?}"),
    }

    // 4) discnav：idle 无光盘时命令执行失败（实测 "error running command"），
    //    验证错误字符串被正确映射为 MpvError::Command。
    match controller.discnav("up", None, None) {
        Err(MpvError::Command { command, error }) => {
            assert!(command.contains("discnav"), "command repr: {command}");
            assert!(
                !error.is_empty(),
                "discnav 错误信息不应为空（实际: {error:?}）"
            );
        }
        other => panic!("idle 时 discnav 应失败，got {other:?}"),
    }

    // 5) 原始 command 通道。
    let data = controller
        .command(json!(["get_property", "mpv-version"]))
        .expect("raw command get_property");
    assert_eq!(data.as_str(), Some(version.as_str()));

    // 6) 退出：quit 幂等 + 进程确实退出 + 日志有输出。
    controller.quit().expect("quit");
    assert!(!controller.is_running(), "quit 后 mpv 应退出");
    assert!(controller.exit_code().is_some(), "quit 后应记录退出码");
    controller.quit().expect("重复 quit 应幂等成功");
    std::thread::sleep(Duration::from_millis(300)); // 等日志读线程收尾
    let logs = controller.logs();
    eprintln!("[info] mpv logs ({} lines)", logs.len());
    for line in logs.iter().take(10) {
        eprintln!("[mpv] {line}");
    }
    assert!(!logs.is_empty(), "mpv stdout/stderr 环形缓冲应至少有一行");
}

#[test]
#[ignore = "需要本机 mpv.exe（--idle 无盘场景）；用 --ignored 运行"]
fn loadfile_bad_path_emits_end_file_event() {
    let Some(controller) = spawn_idle_controller() else {
        return;
    };
    // 先订阅全部事件，避免漏掉 loadfile 触发的 start-file/end-file。
    let events = controller.events();

    let missing = std::env::temp_dir().join("blushift-does-not-exist-9f4c2b.mkv");
    let _ = std::fs::remove_file(&missing);
    controller
        .loadfile(&missing.to_string_lossy(), None)
        .expect("loadfile 命令本身应成功（加载失败是异步的）");

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut saw_start = false;
    let mut end_file = None;
    while std::time::Instant::now() < deadline && end_file.is_none() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match events.recv_timeout(remaining) {
            Ok(event) => match event {
                MpvEvent::StartFile { .. } => saw_start = true,
                MpvEvent::EndFile {
                    reason, file_error, ..
                } => {
                    end_file = Some((reason, file_error));
                    break;
                }
                _ => {}
            },
            Err(err) => panic!("等待 end-file 事件超时/断开: {err}"),
        }
    }

    let (reason, file_error) = end_file.expect("加载不存在的文件应产生 end-file 事件");
    eprintln!(
        "[info] end-file reason={:?} file_error={file_error:?}",
        reason
    );
    assert!(saw_start, "应先收到 start-file 再 end-file");
    // 不同 mpv/FFmpeg 版本 reason 可能是 error 或 eof（探测失败后立即结束），二者都接受。
    assert!(
        matches!(
            reason,
            super::ipc::EndFileReason::Error | super::ipc::EndFileReason::Eof
        ),
        "unexpected end-file reason: {reason:?}"
    );

    controller.quit().expect("quit");
}

#[test]
#[ignore = "需要本机 mpv.exe（--idle 无盘场景）；用 --ignored 运行"]
fn two_controllers_use_distinct_pipes_and_quit_cleanly() {
    let Some(first) = spawn_idle_controller() else {
        return;
    };
    let Some(second) = spawn_idle_controller() else {
        return;
    };
    assert_ne!(
        first.pipe_name(),
        second.pipe_name(),
        "两个 mpv 实例必须使用不同随机管道名"
    );
    assert_ne!(first.process_id(), second.process_id());
    let first_version: String = first.get_property("mpv-version").expect("first version");
    let second_version: String = second.get_property("mpv-version").expect("second version");
    assert_eq!(first_version, second_version);

    first.quit().expect("first quit");
    assert!(!first.is_running());
    assert!(second.is_running(), "第一个实例退出不应影响第二个");
    second.quit().expect("second quit");
    assert!(!second.is_running());
}

#[test]
#[ignore = "需要本机 mpv.exe（--idle 无盘场景）；用 --ignored 运行"]
fn startup_early_exit_reports_stdout_log_tail() {
    // 回归 Major（启动早退日志竞态）：mpv 参数错误打在 **stdout**，且错误分支要等日志线程
    // 排空后再汇总尾巴；旧实现只取 stderr 且立即读取，log_tail 往往为空。
    let Some(exe) = find_mpv_exe() else {
        eprintln!("[skip] 未找到 mpv.exe（BLUSHIFT_MPV_EXE 或 .scratch/mpv-full/mpv.exe）");
        return;
    };
    let env = HashMap::new();
    let args = vec!["--definitely-not-a-real-mpv-option=1".to_string()];
    match MpvController::spawn(&exe, &args, &env) {
        Err(MpvError::ProcessExited { log_tail, .. }) => {
            assert!(
                !log_tail.is_empty(),
                "启动早退错误应带 stdout/stderr 日志尾巴（实测 stdout 有错误行）"
            );
            assert!(
                log_tail.iter().any(|line| line.starts_with("[out]")),
                "mpv 参数错误打在 stdout，尾巴应包含 [out]：{log_tail:?}"
            );
            assert!(
                log_tail
                    .iter()
                    .any(|line| line.contains("not-a-real-mpv-option")),
                "日志尾巴应包含具体错误行: {log_tail:?}"
            );
        }
        Err(other) => panic!("expected ProcessExited, got error {other:?}"),
        Ok(_) => panic!("expected ProcessExited, but mpv started successfully"),
    }
}

#[test]
#[ignore = "需要本机 mpv.exe（--idle 无盘场景）；用 --ignored 运行"]
fn extra_args_cannot_override_input_ipc_server() {
    // 回归 Major：额外参数不得覆盖 --input-ipc-server（先校验，不启动进程）。
    let Some(exe) = find_mpv_exe() else {
        eprintln!("[skip] 未找到 mpv.exe（BLUSHIFT_MPV_EXE 或 .scratch/mpv-full/mpv.exe）");
        return;
    };
    for arg in [
        r"--input-ipc-server=\\.\pipe\hijack".to_string(),
        "--input-ipc-client=handle://1".to_string(),
        "--input-ipc-server".to_string(),
    ] {
        match MpvController::spawn(&exe, std::slice::from_ref(&arg), &HashMap::new()) {
            Err(MpvError::InvalidArgument(message)) => {
                assert!(message.contains("input-ipc"), "message: {message}");
            }
            Err(other) => panic!("expected InvalidArgument for {arg}, got error {other:?}"),
            Ok(_) => panic!("expected InvalidArgument for {arg}, but mpv started"),
        }
    }
}

#[test]
#[ignore = "需要本机 mpv.exe（--idle 无盘场景）；用 --ignored 运行"]
fn on_exit_callback_can_query_controller_state_without_deadlock() {
    // 回归 Blocking #1：旧实现 `MpvController` 外层 Mutex 在 on_exit 回调里查询
    // `logs()`/`exit_code()`/`is_running()` 会立即自死锁；现在无外层锁。
    let Some(controller) = spawn_idle_controller() else {
        return;
    };
    let controller = Arc::new(controller);
    let weak = Arc::downgrade(&controller);
    let (sender, receiver) = std::sync::mpsc::channel();
    controller.on_exit(Box::new(move |code| {
        let observed = weak.upgrade().map(|controller| {
            (
                controller.logs().len(),
                controller.exit_code(),
                controller.is_running(),
                controller.process_id(),
            )
        });
        let _ = sender.send((code, observed));
    }));

    controller.quit().expect("quit");
    let (code, observed) = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("on_exit 回调应触发（若自死锁会在此超时）");
    assert_eq!(code, Some(0), "正常 IPC quit 的退出码应为 0");
    let (log_len, exit_code, running, pid) =
        observed.expect("回调内应能通过 Weak 访问控制器（自死锁回归）");
    assert!(pid > 0);
    assert!(log_len > 0, "回调内应能读到日志");
    assert_eq!(exit_code, Some(0), "回调内应能读到退出码");
    assert!(!running, "回调内应看到进程已退出");
}

#[test]
#[ignore = "需要本机 mpv.exe（--idle 无盘场景）；用 --ignored 运行"]
fn ipc_drop_stops_reader_and_releases_pipe_slot() {
    // 回归 Major：`MpvIpc::drop` 置停止信号并 join 读线程、释放管道句柄；
    // 旧实现 detach 读线程会永久占住 mpv 唯一 IPC 客户端槽位。
    let Some(exe) = find_mpv_exe() else {
        eprintln!("[skip] 未找到 mpv.exe（BLUSHIFT_MPV_EXE 或 .scratch/mpv-full/mpv.exe）");
        return;
    };
    let process = MpvProcess::spawn(&exe, &headless_args(), &HashMap::new()).expect("spawn mpv");
    let pipe_path = process.pipe_path().to_string();
    let endpoint = process
        .connect(Duration::from_secs(10))
        .expect("连接 IPC 端点");
    let ipc = MpvIpc::from_endpoint(endpoint).expect("from_endpoint");
    let version = ipc.get_property("mpv-version").expect("mpv-version");
    assert!(
        version
            .as_str()
            .unwrap_or_default()
            .starts_with("mpv v0.42")
    );

    let started = std::time::Instant::now();
    drop(ipc);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "MpvIpc::drop 应在 500ms 内回收读线程，实际 {elapsed:?}"
    );

    // 句柄已释放：mpv 可以接受新的 IPC 客户端（旧实现会一直占住槽位导致重连失败）。
    let reconnected = MpvIpc::connect(&pipe_path, Duration::from_secs(5)).expect("重连旧管道");
    let _ = reconnected.request(json!(["quit"]));
    drop(reconnected);
    let _ = process.wait_timeout(Duration::from_secs(5));
}
