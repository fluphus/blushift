//! mpv 控制：独立进程 + Windows 命名管道 JSON IPC。
//!
//! 方案：
//! - mpv.exe 以**独立进程**运行（GPL 边界外，只调命令行，不链接 libmpv、不注入）；
//! - 默认 `--vo=gpu-next --gpu-api=d3d11 --hwdec=auto-safe`（D3D11 / HDR / DV P7 需要）；
//! - 控制面走 `\\.\pipe\blushift-<随机>` 上的行分隔 JSON IPC；
//! - 菜单交互用 IPC `discnav`，菜单状态用属性 `disc-menu-active`（DVD/BD 通用）；
//! - IPC **无鉴权**：管道名随机、仅本机、不写入日志/不暴露给不可信方。
//!
//! 模块结构：
//! - [`process`]：mpv 子进程（启动参数、随机管道名、子进程 env、stdout/stderr 环形缓冲、
//!   退出监控/Drop 兜底、管道就绪轮询）；
//! - [`ipc`]：命名管道 JSON 客户端（request_id 匹配、事件分发、属性订阅）。
//!
//! 对上层（M1 `commands`）的最小用法：
//! ```text
//! let ctl = MpvController::spawn(mpv_exe, &per_file_args, &env)?;
//! let version: String = ctl.get_property("mpv-version")?;
//! let events = ctl.observe("disc-menu-active")?;   // 首帧事件给出当前值（无盘时 data 缺失→Null）
//! ctl.loadfile("bd://menu", Some(json!({"bluray-device": "D:"})))?;
//! ctl.discnav("down", None, None)?;                 // 或 discnav("mouse-click", Some(0.5), Some(0.4))
//! ctl.screenshot("out.png")?;
//! ctl.quit()?;
//! ```
//!
//! 注意：本模块已由 `lib.rs` / `player.rs` / `commands.rs` 接线（M1）。保留
//! `#![allow(dead_code)]` 仅因对外 API 面较宽（含为 M1 命令层预留的高级接口，
//! 如自定义超时/原始事件流/独立 `MpvProcess`/`MpvIpc`），逐项标注收益低且易漏；
//! 消息/命令构造等内部实现仍应保持无死代码。

#![allow(dead_code)]

pub mod ipc;
pub mod process;

#[cfg(test)]
mod integration_tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

pub use ipc::{MpvEvent, MpvIpc};
pub use process::{MpvProcess, SpawnOptions, WaitOutcome};

/// `MpvController::spawn` 默认等待命名管道就绪的时间。
pub const DEFAULT_PIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// `quit` 等待 mpv 正常退出的时间，超时后强杀。
pub const DEFAULT_QUIT_TIMEOUT: Duration = Duration::from_secs(5);
/// 向 mpv 发 IPC `quit` 的等待时间（mpv 会先回响应再退出）。
const IPC_QUIT_TIMEOUT: Duration = Duration::from_secs(2);
/// 强杀后的回收时间。
const KILL_GRACE: Duration = Duration::from_secs(2);

/// `discnav` 的合法动作（mpv 0.42 文档全集；BD/DVD 各自可用子集由上层按盘型过滤）。
///
/// - 导航：`up`/`down`/`left`/`right`/`select`/`prev`；
/// - 菜单域：`menu`/`title-menu`/`popup`/`audio-menu`/`sub-menu`/`angle-menu`/`up-menu`；
/// - BD 遥控键：`red`/`green`/`yellow`/`blue`；
/// - 鼠标：`mouse-move`/`mouse-click`（可带归一化 0..1 坐标；不带时 mpv 用 `mouse-pos`）。
pub const DISCNAV_ACTIONS: &[&str] = &[
    "up",
    "down",
    "left",
    "right",
    "select",
    "menu",
    "title-menu",
    "popup",
    "audio-menu",
    "sub-menu",
    "angle-menu",
    "up-menu",
    "prev",
    "red",
    "green",
    "yellow",
    "blue",
    "mouse-move",
    "mouse-click",
];

/// mpv 控制模块错误。
///
/// 不引入 `thiserror`（项目依赖最小化），手写 `Display`/`Error`。
#[derive(Debug, Clone)]
pub enum MpvError {
    /// mpv 可执行文件不存在。
    ExeNotFound { path: PathBuf },
    /// 子进程启动失败。
    Spawn { exe: PathBuf, message: String },
    /// 等待命名管道就绪超时。
    PipeConnectTimeout {
        /// 随机管道路径：仅内部诊断用，**不参与 `Display`**（IPC 无鉴权，管道名不落用户可见日志）。
        #[allow(dead_code)]
        pipe_path: String,
        timeout: Duration,
        last_error: String,
    },
    /// mpv 在管道就绪前退出（崩溃/缺依赖）；附 stdout/stderr 日志尾巴便于诊断。
    ProcessExited {
        code: Option<i32>,
        log_tail: Vec<String>,
    },
    /// IPC 连接已断开（mpv 退出/管道关闭）。
    Disconnected,
    /// IPC I/O 错误（消息内联，便于 `Clone` 与日志）。
    Io(String),
    /// JSON 序列化/反序列化错误。
    Json(String),
    /// 协议层错误（命令形状、行解析等）。
    Protocol(String),
    /// mpv 命令返回错误（`"error": "..."`，如 `"property unavailable"`）。
    Command { command: String, error: String },
    /// 属性读取失败（`get_property` 的错误细分）。
    Property { name: String, error: String },
    /// 命令响应超时。
    Timeout { command: String, timeout: Duration },
    /// 参数校验失败（discnav action/坐标、loadfile per-file 选项等）。
    InvalidArgument(String),
}

impl std::fmt::Display for MpvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MpvError::ExeNotFound { path } => {
                write!(f, "找不到 mpv 可执行文件: {}", path.display())
            }
            MpvError::Spawn { exe, message } => {
                write!(f, "启动 mpv 失败（{}）: {message}", exe.display())
            }
            // 管道名/IPC 无鉴权：Display 有意不输出 `pipe_path`（仅内部诊断字段）。
            MpvError::PipeConnectTimeout {
                pipe_path: _,
                timeout,
                last_error,
            } => write!(
                f,
                "连接 mpv 命名管道超时（{timeout:?}；最后错误: {last_error}）"
            ),
            MpvError::ProcessExited { code, log_tail } => {
                write!(f, "mpv 进程已退出（exit code {code:?}）")?;
                if !log_tail.is_empty() {
                    write!(f, "；日志末尾: {}", log_tail.join(" | "))?;
                }
                Ok(())
            }
            MpvError::Disconnected => {
                write!(f, "mpv IPC 连接已断开（mpv 退出或命名管道关闭）")
            }
            MpvError::Io(message) => write!(f, "mpv IPC I/O 错误: {message}"),
            MpvError::Json(message) => write!(f, "mpv IPC JSON 错误: {message}"),
            MpvError::Protocol(message) => write!(f, "mpv IPC 协议错误: {message}"),
            MpvError::Command { command, error } => {
                write!(f, "mpv 命令执行失败（{command}）: {error}")
            }
            MpvError::Property { name, error } => {
                write!(f, "读取属性 `{name}` 失败: {error}")
            }
            MpvError::Timeout { command, timeout } => {
                write!(f, "mpv 命令响应超时（{command}，{timeout:?}）")
            }
            MpvError::InvalidArgument(message) => write!(f, "无效参数: {message}"),
        }
    }
}

impl std::error::Error for MpvError {}

impl From<std::io::Error> for MpvError {
    fn from(err: std::io::Error) -> Self {
        MpvError::Io(err.to_string())
    }
}

impl From<serde_json::Error> for MpvError {
    fn from(err: serde_json::Error) -> Self {
        MpvError::Json(err.to_string())
    }
}

/// `Result<T, MpvError>` 简写。
pub type MpvResult<T> = Result<T, MpvError>;

/// mpv 播放控制器的对外句柄（进程 + IPC）。
///
/// 线程安全：`MpvProcess` 内部用 `Arc<ProcessShared>` + 短临界区锁同步，`MpvIpc` 用
/// `Arc<Shared>` + 原子/通道，二者本身就是 `Send + Sync`；**外层不再套 `Mutex`**
/// （避免 `on_exit` 回调查询状态时自死锁，也避免 `quit` 长时间持锁阻塞查询线程）。
///
/// 生命周期：`Drop` 会 `quit()`（IPC quit → 等待 → 强杀兜底），避免 orphan。
/// 注意：`on_exit` 回调在退出监控线程中执行，**不得阻塞或重入上层业务锁**
/// （回调内可安全调用 `logs()`/`exit_code()`/`is_running()` 等本控制器方法）。
pub struct MpvController {
    process: MpvProcess,
    ipc: MpvIpc,
    quit_called: AtomicBool,
}

impl MpvController {
    /// 启动 mpv 并连接 IPC（默认管道连接超时 [`DEFAULT_PIPE_CONNECT_TIMEOUT`]）。
    ///
    /// - `exe`：mpv.exe 路径（`.scratch/mpv-full/mpv.exe` 或部署后的 `deps\mpv\<ver>\mpv.exe`）；
    /// - `extra_args`：追加在基础参数之后（如 `--disc-menu=yes` / `--bluray-key-file=...`）；
    ///   CLI 参数后者覆盖前者，可用于测试环境覆盖 `--vo=null`；
    /// - `env`：**只对 mpv 子进程注入**（`JAVA_HOME` / `LIBBLURAY_CP` / `LIBAACS_PATH` 等）。
    pub fn spawn(
        exe: impl AsRef<Path>,
        extra_args: &[String],
        env: &HashMap<String, String>,
    ) -> MpvResult<Self> {
        Self::spawn_with_options(
            exe,
            extra_args,
            env,
            SpawnOptions::default(),
            DEFAULT_PIPE_CONNECT_TIMEOUT,
        )
    }

    /// 可配置日志容量/连接超时的 [`MpvController::spawn`]。
    pub fn spawn_with_options(
        exe: impl AsRef<Path>,
        extra_args: &[String],
        env: &HashMap<String, String>,
        options: SpawnOptions,
        connect_timeout: Duration,
    ) -> MpvResult<Self> {
        let process = MpvProcess::spawn_with_options(exe, extra_args, env, options)?;
        let endpoint = match process.connect(connect_timeout) {
            Ok(endpoint) => endpoint,
            Err(err) => {
                // 连接失败：确保不留下 mpv 进程（stderr 尾巴已在 err 里）。
                process.kill_and_wait(KILL_GRACE);
                return Err(err);
            }
        };
        let ipc = match MpvIpc::from_endpoint(endpoint) {
            Ok(ipc) => ipc,
            Err(err) => {
                process.kill_and_wait(KILL_GRACE);
                return Err(err);
            }
        };
        Ok(Self {
            process,
            ipc,
            quit_called: AtomicBool::new(false),
        })
    }

    /// 发送原始 IPC 命令（数组如 `["get_property","path"]`，或含 `command` 的对象）。
    ///
    /// 成功返回 mpv 响应中的 `data`（无 data 时为 `Value::Null`）。
    pub fn command(&self, command: Value) -> MpvResult<Value> {
        self.ipc.request(command)
    }

    /// 发送命令并指定超时。
    pub fn command_with_timeout(&self, command: Value, timeout: Duration) -> MpvResult<Value> {
        self.ipc.request_with_timeout(command, timeout)
    }

    /// 读取属性并反序列化为 `T`（如 `String` / `bool` / `f64` / 自定义结构）。
    pub fn get_property<T: DeserializeOwned>(&self, name: &str) -> MpvResult<T> {
        let value = self.ipc.get_property(name)?;
        serde_json::from_value(value)
            .map_err(|err| MpvError::Json(format!("属性 `{name}` 反序列化失败: {err}")))
    }

    /// 读取属性原始 JSON（属性不可用时返回 [`MpvError::Property`]）。
    pub fn get_property_raw(&self, name: &str) -> MpvResult<Value> {
        self.ipc.get_property(name)
    }

    /// 设置属性（`pause` / `volume` / `sid` / `aid` / `angle` ...）。
    pub fn set_property(&self, name: &str, value: Value) -> MpvResult<()> {
        self.ipc.set_property(name, value)
    }

    /// 订阅属性变化，返回事件通道。
    ///
    /// mpv 在 `observe_property` 后**立即**补发一帧当前值（属性不可用时该事件没有 `data`，
    /// 即 [`MpvEvent::property_data`] 返回 `None`；无盘时 `disc-menu-active` 属于这种情况）。
    /// 内部先建按 `observe_id` 精确过滤的订阅再发 IPC 观察：不漏首帧，同一属性多次观察时
    /// 各订阅者只收到自己那次观察的事件（无 N² 重复投递/首帧污染）。
    pub fn observe(&self, name: &str) -> MpvResult<Receiver<MpvEvent>> {
        self.ipc.observe_property_events(name)
    }

    /// 注销某属性的全部观察。
    pub fn unobserve(&self, name: &str) -> MpvResult<()> {
        self.ipc.unobserve_property(name)
    }

    /// 订阅全部事件（`start-file`/`file-loaded`/`end-file`/`shutdown`/所有属性变化）。
    pub fn events(&self) -> Receiver<MpvEvent> {
        self.ipc.subscribe()
    }

    /// 加载媒体（`loadfile`）。
    ///
    /// - 纯 URL：`ctl.loadfile("D:\\a.mkv", None)?`；
    /// - per-file 选项（mpv 0.42 要求第三参数 `-1`，第四参数为**字符串值**选项表）：
    ///   `ctl.loadfile("bd://menu", Some(json!({"bluray-device": "D:"})))?`。
    ///
    /// 数值/布尔选项值会自动转成 mpv 期望的字符串（`true`→`"yes"`，`1.0`→`"1"`）。
    pub fn loadfile(&self, url: &str, per_file_opts: Option<Value>) -> MpvResult<()> {
        let command = loadfile_command(url, per_file_opts)?;
        self.ipc.request(command)?;
        Ok(())
    }

    /// 光盘菜单导航。`x`/`y` 为归一化坐标（0..1，左上角 `0,0`），仅 `mouse-*` 动作使用；
    /// 不传坐标时 `mouse-*` 用 mpv `mouse-pos` 属性映射。
    pub fn discnav(&self, action: &str, x: Option<f64>, y: Option<f64>) -> MpvResult<()> {
        let command = discnav_command(action, x, y)?;
        self.ipc.request(command)?;
        Ok(())
    }

    /// 截图到指定文件（mpv `screenshot-to-file`，默认 `video` 标志）。
    pub fn screenshot(&self, path: impl AsRef<Path>) -> MpvResult<()> {
        self.screenshot_with_flags(path, "video")
    }

    /// 截图并指定 mpv flags（`video` / `subtitles` / `window`，可组合如 `"subtitles+osd"`；
    /// 光盘菜单画面建议 `window`，BD 菜单 overlay 不一定在纯 video 帧里）。
    pub fn screenshot_with_flags(&self, path: impl AsRef<Path>, flags: &str) -> MpvResult<()> {
        let path = path.as_ref();
        let path_str = path
            .to_str()
            .ok_or_else(|| MpvError::InvalidArgument("截图路径不是有效 UTF-8".to_string()))?;
        let command = screenshot_command(path_str, flags)?;
        self.ipc.request(command)?;
        Ok(())
    }

    /// 停止播放器：先 IPC `quit`，超时后强杀；可重复调用（幂等）。
    ///
    /// 不再持任何外层锁：等待/强杀期间其它线程可正常查询状态/日志。
    ///
    /// 并发安全：只有“已确认退出”或“强杀确认无效（进程卡在内核态、无法回收）”才跳过
    /// 等待并返回；仅仅“已发起强杀”**不**等于已回收（`TerminateProcess` 异步生效），
    /// 并发 `quit()`（如 `RunEvent::Exit` 与命令层同时触发）都必须等到进程真正退出。
    pub fn quit(&self) -> MpvResult<()> {
        if !self.quit_called.swap(true, Ordering::SeqCst) {
            // mpv 正常退出会先回响应；连接已断/超时都继续走强杀兜底。
            let _ = self
                .ipc
                .request_with_timeout(json!(["quit"]), IPC_QUIT_TIMEOUT);
        }
        if self.process.has_exited() || self.process.kill_unresponsive() {
            return Ok(());
        }
        if let WaitOutcome::TimedOut = self.process.wait_timeout(DEFAULT_QUIT_TIMEOUT) {
            // 强杀兜底：等待回收；若仍有界超时则标记“不可回收”，后续 quit/Drop 不再长等。
            let _ = self.process.kill_and_wait(KILL_GRACE);
        }
        Ok(())
    }

    /// mpv 进程是否仍在运行。
    pub fn is_running(&self) -> bool {
        self.process.is_running()
    }

    /// IPC 是否仍连通。
    pub fn is_connected(&self) -> bool {
        self.ipc.is_connected()
    }

    /// mpv 退出码（仍在运行时为 `None`）。
    pub fn exit_code(&self) -> Option<i32> {
        self.process.exit_code()
    }

    /// mpv 进程 id。
    pub fn process_id(&self) -> u32 {
        self.process.pid()
    }

    /// 本次实例的随机管道名（仅诊断/日志；**不要**输出到面向用户的可复制字段）。
    pub fn pipe_name(&self) -> String {
        self.process.pipe_name().to_string()
    }

    /// 命名管道路径（`\\.\pipe\blushift-...`；仅诊断，不落用户可见日志）。
    pub fn pipe_path(&self) -> String {
        self.process.pipe_path().to_string()
    }

    /// 最近 N 行 mpv stdout/stderr（`[out]`/`[err]` 前缀；环形缓冲已截断旧行）。
    pub fn logs(&self) -> Vec<String> {
        self.process.logs()
    }

    pub fn log_text(&self) -> String {
        self.process.log_text()
    }

    /// 注册进程退出回调（mpv 崩溃/正常退出时触发一次，含 exit code）。
    ///
    /// 回调在退出监控线程中执行，**不得阻塞或重入上层业务锁**；可安全查询本控制器状态。
    pub fn on_exit(&self, callback: process::ExitCallback) {
        self.process.on_exit(callback);
    }

    /// 底层 IPC 客户端（高级用法：自定义超时/原始事件订阅）。
    pub fn ipc(&self) -> &MpvIpc {
        &self.ipc
    }
}

impl Drop for MpvController {
    fn drop(&mut self) {
        let _ = self.quit();
    }
}

/// 构造 `loadfile` 命令；per-file 选项值规范化为 mpv 期望的字符串形式。
pub(crate) fn loadfile_command(url: &str, per_file_opts: Option<Value>) -> MpvResult<Value> {
    if url.is_empty() {
        return Err(MpvError::InvalidArgument(
            "loadfile url 不能为空".to_string(),
        ));
    }
    match per_file_opts {
        None | Some(Value::Null) => Ok(json!(["loadfile", url])),
        Some(Value::Object(options)) => {
            let mut normalized = Map::new();
            for (key, value) in options {
                let value = normalize_per_file_value(&key, value)?;
                normalized.insert(key, value);
            }
            // mpv 0.38+：第三参数（插入位置）必须显式给 -1 才能传第四参数（per-file 选项）。
            Ok(json!([
                "loadfile",
                url,
                "replace",
                -1,
                Value::Object(normalized)
            ]))
        }
        Some(_) => Err(MpvError::InvalidArgument(
            "per_file_opts 必须是 JSON 对象，如 {\"bluray-device\":\"D:\\\\backup\"}".to_string(),
        )),
    }
}

/// per-file 选项值：mpv 目前只接受字符串（`bluray-device=D:\backup` 形式）。
/// 为方便 TS 侧传布尔/数值，这里把标量规范化成字符串。
fn normalize_per_file_value(key: &str, value: Value) -> MpvResult<Value> {
    match value {
        Value::String(text) => Ok(Value::String(text)),
        Value::Bool(flag) => Ok(Value::String(if flag { "yes" } else { "no" }.to_string())),
        Value::Number(number) => Ok(Value::String(number.to_string())),
        Value::Null | Value::Array(_) | Value::Object(_) => Err(MpvError::InvalidArgument(
            format!("per-file 选项 `{key}` 的值必须是字符串/数字/布尔（mpv 目前只接受字符串值）"),
        )),
    }
}

/// 构造 `discnav` 命令并校验参数（动作白名单、鼠标坐标范围 0..1 且成对出现）。
pub(crate) fn discnav_command(action: &str, x: Option<f64>, y: Option<f64>) -> MpvResult<Value> {
    if !DISCNAV_ACTIONS.contains(&action) {
        return Err(MpvError::InvalidArgument(format!(
            "未知 discnav action `{action}`（合法值: {}）",
            DISCNAV_ACTIONS.join("/")
        )));
    }
    match (x, y) {
        (None, None) => Ok(json!(["discnav", action])),
        (Some(x), Some(y)) => {
            if !action.starts_with("mouse-") {
                return Err(MpvError::InvalidArgument(format!(
                    "只有 mouse-move/mouse-click 支持坐标，`{action}` 不接受 x/y"
                )));
            }
            if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
                return Err(MpvError::InvalidArgument(format!(
                    "discnav 归一化坐标必须在 0..1：({x}, {y})"
                )));
            }
            Ok(json!(["discnav", action, x, y]))
        }
        _ => Err(MpvError::InvalidArgument(
            "discnav 坐标必须同时提供 x 和 y（或都不提供）".to_string(),
        )),
    }
}

/// 构造 `screenshot-to-file` 命令。
pub(crate) fn screenshot_command(path: &str, flags: &str) -> MpvResult<Value> {
    if path.is_empty() {
        return Err(MpvError::InvalidArgument("截图路径不能为空".to_string()));
    }
    let flags = if flags.is_empty() { "video" } else { flags };
    Ok(json!(["screenshot-to-file", path, flags]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn controller_and_error_are_send_sync() {
        // Tauri State 共享要求；编译期断言。
        assert_send_sync::<MpvController>();
        assert_send_sync::<MpvError>();
        assert_send_sync::<MpvEvent>();
    }

    #[test]
    fn error_display_is_human_readable() {
        let cases = [
            MpvError::ExeNotFound {
                path: PathBuf::from(r"C:\x\mpv.exe"),
            },
            MpvError::Spawn {
                exe: PathBuf::from(r"C:\x\mpv.exe"),
                message: "拒绝访问".to_string(),
            },
            MpvError::PipeConnectTimeout {
                pipe_path: r"\\.\pipe\blushift-1".to_string(),
                timeout: Duration::from_secs(15),
                last_error: "系统找不到指定的文件。".to_string(),
            },
            MpvError::ProcessExited {
                code: Some(1),
                log_tail: vec!["[err] boom".to_string()],
            },
            MpvError::Disconnected,
            MpvError::Io("pipe broken".to_string()),
            MpvError::Json("bad json".to_string()),
            MpvError::Protocol("bad".to_string()),
            MpvError::Command {
                command: r#"["discnav","up"]"#.to_string(),
                error: "error running command".to_string(),
            },
            MpvError::Property {
                name: "disc-menu-active".to_string(),
                error: "property unavailable".to_string(),
            },
            MpvError::Timeout {
                command: r#"["get_property","path"]"#.to_string(),
                timeout: Duration::from_secs(10),
            },
            MpvError::InvalidArgument("bad".to_string()),
        ];
        for error in cases {
            let text = error.to_string();
            assert!(!text.is_empty(), "empty display for {error:?}");
        }
    }

    #[test]
    fn pipe_connect_timeout_display_does_not_leak_pipe_name() {
        // 回归 Minor：IPC 无鉴权，随机管道名不得出现在面向用户/日志的 Display 里。
        let error = MpvError::PipeConnectTimeout {
            pipe_path: r"\\.\pipe\blushift-deadbeefcafe0001-abcd".to_string(),
            timeout: Duration::from_secs(15),
            last_error: "系统找不到指定的文件。".to_string(),
        };
        let text = error.to_string();
        assert!(
            !text.contains("blushift-"),
            "display leaked pipe name: {text}"
        );
        assert!(
            !text.contains(r"\\.\pipe"),
            "display leaked pipe path: {text}"
        );
        assert!(text.contains("15s"), "display should keep timeout: {text}");
        assert!(
            text.contains("系统找不到指定的文件。"),
            "display should keep last_error: {text}"
        );
    }

    #[test]
    fn process_exited_display_mentions_log_tail_from_both_streams() {
        let error = MpvError::ProcessExited {
            code: Some(1),
            log_tail: vec![
                "[out] Error parsing option foo".to_string(),
                "[err] boom".to_string(),
            ],
        };
        let text = error.to_string();
        assert!(text.contains("日志末尾"), "got: {text}");
        assert!(
            text.contains("[out] Error parsing option foo"),
            "got: {text}"
        );
        assert!(text.contains("[err] boom"), "got: {text}");
    }

    #[test]
    fn loadfile_without_options() {
        assert_eq!(
            loadfile_command(r"D:\a.mkv", None).unwrap(),
            json!(["loadfile", r"D:\a.mkv"])
        );
        assert_eq!(
            loadfile_command("bd://menu", Some(Value::Null)).unwrap(),
            json!(["loadfile", "bd://menu"])
        );
    }

    #[test]
    fn loadfile_with_per_file_options_uses_index_minus_one() {
        let command = loadfile_command(
            "bd://menu",
            Some(json!({"bluray-device": r"D:\backup", "disc-menu": true, "start": 60})),
        )
        .unwrap();
        assert_eq!(
            command,
            json!([
                "loadfile",
                "bd://menu",
                "replace",
                -1,
                {"bluray-device": r"D:\backup", "disc-menu": "yes", "start": "60"}
            ])
        );
    }

    #[test]
    fn loadfile_rejects_non_object_options_and_empty_url() {
        assert!(matches!(
            loadfile_command("a.mkv", Some(json!("bluray-device=D:"))),
            Err(MpvError::InvalidArgument(_))
        ));
        assert!(matches!(
            loadfile_command("", None),
            Err(MpvError::InvalidArgument(_))
        ));
        assert!(matches!(
            loadfile_command("a.mkv", Some(json!({"x": [1]}))),
            Err(MpvError::InvalidArgument(_))
        ));
    }

    #[test]
    fn discnav_plain_action() {
        assert_eq!(
            discnav_command("down", None, None).unwrap(),
            json!(["discnav", "down"])
        );
        for action in DISCNAV_ACTIONS {
            assert!(discnav_command(action, None, None).is_ok(), "{action}");
        }
    }

    #[test]
    fn discnav_mouse_with_normalized_coordinates() {
        assert_eq!(
            discnav_command("mouse-move", Some(0.25), Some(0.75)).unwrap(),
            json!(["discnav", "mouse-move", 0.25, 0.75])
        );
        assert_eq!(
            discnav_command("mouse-click", Some(0.0), Some(1.0)).unwrap(),
            json!(["discnav", "mouse-click", 0.0, 1.0])
        );
    }

    #[test]
    fn discnav_validates_action_and_coordinates() {
        assert!(matches!(
            discnav_command("teleport", None, None),
            Err(MpvError::InvalidArgument(_))
        ));
        assert!(matches!(
            discnav_command("down", Some(0.5), Some(0.5)),
            Err(MpvError::InvalidArgument(_))
        ));
        assert!(matches!(
            discnav_command("mouse-move", Some(1.5), Some(0.5)),
            Err(MpvError::InvalidArgument(_))
        ));
        assert!(matches!(
            discnav_command("mouse-move", Some(0.5), None),
            Err(MpvError::InvalidArgument(_))
        ));
    }

    #[test]
    fn screenshot_command_shape() {
        assert_eq!(
            screenshot_command(r"D:\out\shot.png", "video").unwrap(),
            json!(["screenshot-to-file", r"D:\out\shot.png", "video"])
        );
        assert_eq!(
            screenshot_command("shot.png", "").unwrap(),
            json!(["screenshot-to-file", "shot.png", "video"])
        );
        assert!(matches!(
            screenshot_command("", "video"),
            Err(MpvError::InvalidArgument(_))
        ));
    }

    #[test]
    fn default_base_args_via_controller_are_exported() {
        // 让 process::base_args 的契约在模块层也被引用（防回归）。
        let args = process::base_args(r"\\.\pipe\blushift-x");
        assert_eq!(args.len(), 8);
        assert!(args[7].starts_with("--input-ipc-server="));
    }

    /// 构造不依赖 mpv.exe 的控制器：用普通文件冒充管道句柄（读线程 `PeekNamedPipe`
    /// 立即失败 → 断连），只用于验证进程回收路径（测试替身进程不碰光驱、不联网）。
    #[cfg(windows)]
    fn dummy_controller(process: MpvProcess) -> MpvController {
        let path = std::env::temp_dir().join(format!(
            "blushift-mpv-dummy-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("创建测试临时文件失败");
        let _ = std::fs::remove_file(&path);
        let ipc = MpvIpc::from_file(file).expect("MpvIpc::from_file");
        MpvController {
            process,
            ipc,
            quit_called: AtomicBool::new(false),
        }
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_quit_waits_until_process_reclaimed() {
        // 回归 Major：旧实现把“已请求强杀”当成“已终止”，并发 quit() 会在进程尚未回收时
        // 直接返回 Ok（宿主进程退出后遗留 mpv.exe）。现在只有已确认退出/强杀确认无效才返回。
        let process = process::test_support::spawn_long_running();
        // 关掉 25ms 轮询的退出监控线程：让 has_exited 只能由 quit() 的等待路径更新，
        // 避免监控线程“碰巧”先记录退出而掩盖回归。
        process.stop_exit_watcher_for_test();
        let controller = std::sync::Arc::new(dummy_controller(process));
        // 模拟另一条线程（如 lib.rs `RunEvent::Exit`）已发起强杀但尚未等待回收。
        controller.process.kill();

        let mut handles = Vec::new();
        for _ in 0..4 {
            let controller = std::sync::Arc::clone(&controller);
            handles.push(std::thread::spawn(move || controller.quit()));
        }
        for handle in handles {
            handle.join().expect("join quit thread").expect("quit");
        }
        assert!(
            controller.process.has_exited(),
            "所有 quit() 返回时进程必须已真正回收（旧实现会提前返回）"
        );
        assert!(!controller.is_running());
    }
}
