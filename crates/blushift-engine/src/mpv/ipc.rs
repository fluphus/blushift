//! mpv JSON IPC 客户端（Windows 命名管道）。
//!
//! 协议：mpv `--input-ipc-server=\\.\pipe\<name>` 暴露**行分隔 JSON** 双向通道：
//! - 客户端 → mpv：`{"command": [...], "request_id": N, "async": bool?}`；
//! - mpv → 客户端：响应 `{"request_id": N, "error": "...", "data": ...}`，
//!   以及事件 `{"event": "...", ...}`（`property-change` / `start-file` / `file-loaded` /
//!   `end-file` / `shutdown` / `log-message` / ...）。
//!
//! 并发读写：
//! - 直接用 `std::fs::File` 打开命名管道后，若读线程**阻塞**在 `ReadFile` 上，同一连接的
//!   `WriteFile` 会被排在其后（Windows 同步 I/O 对同一 pipe 文件对象串行化）——
//!   表现为：前 1~2 个请求正常，之后写请求卡在 `write_all`，等响应死锁。
//!   （Python `open(pipe,"r+b",buffering=0)` 也会因 CRT fd 锁出现同样现象，但那是另一层原因。）
//! - 解决：读侧不用阻塞读，改用 `PeekNamedPipe` 轮询 + **只在有数据时**调用 `ReadFile`
//!   （此时一定立即返回），因此写路径永远不会被挂起的读操作卡住；**无需新增 crate**，
//!   也无需 overlapped I/O。代价是事件/响应最多 `READ_POLL_INTERVAL`（2ms）的延迟。
//! - 备选方案（未采用）：`windows`/`windows-sys` crate + `FILE_FLAG_OVERLAPPED` 重叠 I/O；
//!   或多开一个管道实例（mpv 只接受一个 IPC 客户端，实测第二个连接写不进命令）。
//!
//! 设计要点：
//! - [`PendingRequests`]：`request_id` 自增 + 每请求独立 `SyncSender`，响应行精确匹配、超时清理；
//! - [`EventHub`]：mpsc 订阅者，`property-change` 可按属性名过滤；订阅者掉线自动剔除；
//! - 读线程把 `property-change`/`start-file`/`file-loaded`/`end-file`/`shutdown` 转成
//!   [`MpvEvent`]；EOF/IO 错误时置断连、失败所有 pending 请求、广播 `Disconnected`；
//! - Windows 专属（Unix 下可编译但不能连接）。

use std::collections::HashMap;
#[cfg(windows)]
use std::fs::File;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(windows)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{MpvError, MpvResult};

/// 默认 IPC 请求超时。`loadfile` 等名义上立即返回；慢命令（截图/属性树）可传更长超时。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 管道连接重试间隔（`MpvIpc::connect` 独立使用时的轮询）。
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// 读线程轮询间隔：`PeekNamedPipe` 无数据时的休眠（决定事件/响应最大延迟）。
#[cfg(windows)]
const READ_POLL_INTERVAL: Duration = Duration::from_millis(2);
/// 单次读取缓冲大小（行被拆分时由行缓冲拼接）。Windows = `ReadFile` 单次；Unix = socket 读块。
const READ_BUFFER_SIZE: usize = 16 * 1024;
/// 单行入站 JSON 上限（4MB）：超过即视为协议损坏/无鉴权管道遭异常写入，
/// 读线程断连，避免无 `\n` 的异常流无限吃内存。
const MAX_IPC_LINE_BYTES: usize = 4 * 1024 * 1024;

/// IPC 传输句柄：Windows 为命名管道 `File`，Unix 为 `UnixStream`。
///
/// 传输层差异只在本模块内：协议（行分隔 JSON）、请求/响应匹配、事件分发全部共用。
#[cfg(windows)]
pub type IpcEndpoint = File;
/// Unix：mpv `--input-ipc-server=/run/user/<uid>/blushift-<rand>.sock`。
#[cfg(unix)]
pub type IpcEndpoint = UnixStream;

#[cfg(windows)]
type IpcTransport = File;
#[cfg(unix)]
type IpcTransport = UnixStream;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // 业务上不应中毒；中毒时取回数据继续（避免一次 panic 让后续请求全部不可用）。
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// 计算连接截止时刻：`Instant` 与 `Duration` 相加溢出（如 `Duration::MAX`）时返回 `None`，
/// 语义为“永不超时”——绝不 panic（release `panic = "abort"` 下会直接中止整个应用）。
fn connect_deadline(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

/// 是否已到连接截止时刻；`None`（无法表示的超大超时）视为永不超时。
fn connect_deadline_reached(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// `end-file` 事件的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndFileReason {
    /// 正常播完（`eof-reached` 相关）。
    Eof,
    /// 被 `stop`/新 `loadfile` 打断。
    Stop,
    /// 用户退出。
    Quit,
    /// 加载/播放失败（`file_error` 可提供原因）。
    Error,
    /// 播放列表重定向。
    Redirect,
    /// 其它/未知原因（保留原始字符串）。
    Unknown(String),
}

impl EndFileReason {
    pub fn as_str(&self) -> &str {
        match self {
            EndFileReason::Eof => "eof",
            EndFileReason::Stop => "stop",
            EndFileReason::Quit => "quit",
            EndFileReason::Error => "error",
            EndFileReason::Redirect => "redirect",
            EndFileReason::Unknown(raw) => raw,
        }
    }

    fn from_raw(raw: &str) -> Self {
        match raw {
            "eof" => EndFileReason::Eof,
            "stop" => EndFileReason::Stop,
            "quit" => EndFileReason::Quit,
            "error" => EndFileReason::Error,
            "redirect" => EndFileReason::Redirect,
            other => EndFileReason::Unknown(other.to_string()),
        }
    }
}

/// 播放器事件（IPC `event` 行的强类型表示）。
///
/// `property-change` 的 `data` 在属性**当前不可用**时缺失（如无光盘时的
/// `disc-menu-active`），这里统一为 [`Value::Null`]；观察会在属性变为可用时继续推送。
#[derive(Debug, Clone, PartialEq)]
pub enum MpvEvent {
    PropertyChange {
        /// `observe_property` 时分配的观察 id（不同客户端/重复观察可能不同）。
        id: u64,
        /// 属性名，如 `disc-menu-active` / `time-pos` / `path`。
        name: String,
        /// 新值；属性不可用时为 `Value::Null`。
        data: Value,
    },
    StartFile {
        playlist_entry_id: Option<u64>,
    },
    FileLoaded {
        playlist_entry_id: Option<u64>,
    },
    EndFile {
        reason: EndFileReason,
        playlist_entry_id: Option<u64>,
        file_error: Option<String>,
    },
    Shutdown,
    LogMessage {
        prefix: String,
        level: String,
        text: String,
    },
    ClientMessage {
        args: Value,
    },
    /// 未建模的事件（如启动期 `idle`、`video-reconfig` 等），保留原始 JSON 以便前向兼容。
    Other {
        name: String,
        raw: Value,
    },
    /// IPC 连接断开（mpv 退出或管道被关闭）；订阅者收到该事件后不应再请求。
    Disconnected,
}

impl MpvEvent {
    /// 事件名（mpv IPC 的 `event` 字段）。
    pub fn name(&self) -> &str {
        match self {
            MpvEvent::PropertyChange { .. } => "property-change",
            MpvEvent::StartFile { .. } => "start-file",
            MpvEvent::FileLoaded { .. } => "file-loaded",
            MpvEvent::EndFile { .. } => "end-file",
            MpvEvent::Shutdown => "shutdown",
            MpvEvent::LogMessage { .. } => "log-message",
            MpvEvent::ClientMessage { .. } => "client-message",
            MpvEvent::Other { name, .. } => name,
            MpvEvent::Disconnected => "disconnected",
        }
    }

    /// `property-change` 的属性名。
    pub fn property_name(&self) -> Option<&str> {
        match self {
            MpvEvent::PropertyChange { name, .. } => Some(name),
            _ => None,
        }
    }

    /// `property-change` 的新值；非属性事件/不可用属性返回 `None`。
    ///
    /// 注意：属性不可用时事件本身**没有** `data` 字段，与显式 `null` 同义；UI 应把它当作
    /// “当前不可用”，等后续事件（例如插盘后 `disc-menu-active=false`）再更新。
    pub fn property_data(&self) -> Option<&Value> {
        match self {
            MpvEvent::PropertyChange { data, .. } if !data.is_null() => Some(data),
            _ => None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, MpvEvent::Shutdown | MpvEvent::Disconnected)
    }

    /// 从 mpv IPC 行解析事件；非事件返回 `None`。
    pub fn from_json(value: &Value) -> Option<Self> {
        let event = value.get("event").and_then(Value::as_str)?;
        Some(match event {
            "property-change" => {
                let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
                let name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let data = value.get("data").cloned().unwrap_or(Value::Null);
                MpvEvent::PropertyChange { id, name, data }
            }
            "start-file" => MpvEvent::StartFile {
                playlist_entry_id: value.get("playlist_entry_id").and_then(Value::as_u64),
            },
            "file-loaded" => MpvEvent::FileLoaded {
                playlist_entry_id: value.get("playlist_entry_id").and_then(Value::as_u64),
            },
            "end-file" => MpvEvent::EndFile {
                reason: EndFileReason::from_raw(
                    value
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
                playlist_entry_id: value.get("playlist_entry_id").and_then(Value::as_u64),
                file_error: value
                    .get("file_error")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
            "shutdown" => MpvEvent::Shutdown,
            "log-message" => MpvEvent::LogMessage {
                prefix: value
                    .get("prefix")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                level: value
                    .get("level")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                text: value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            },
            "client-message" => MpvEvent::ClientMessage {
                args: value.get("args").cloned().unwrap_or(Value::Null),
            },
            other => MpvEvent::Other {
                name: other.to_string(),
                raw: value.clone(),
            },
        })
    }
}

/// 一行入站消息的分类结果。
#[derive(Debug)]
pub(crate) enum Incoming {
    Response {
        request_id: u64,
        error: String,
        data: Value,
    },
    Event(MpvEvent),
    /// 既非响应也非事件（理论上 mpv 不会发；忽略，保证协议噪声不打断读线程）。
    Unknown(Value),
}

pub(crate) fn classify(value: &Value) -> Incoming {
    if let Some(request_id) = value.get("request_id").and_then(Value::as_u64) {
        return Incoming::Response {
            request_id,
            error: value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            data: value.get("data").cloned().unwrap_or(Value::Null),
        };
    }
    if let Some(event) = MpvEvent::from_json(value) {
        return Incoming::Event(event);
    }
    Incoming::Unknown(value.clone())
}

type PendingResult = Result<Value, MpvError>;

struct PendingEntry {
    /// 命令的紧凑 JSON 表示，用于错误/超时信息（`["get_property","path"]`）。
    command: String,
    sender: SyncSender<PendingResult>,
}

#[derive(Default)]
struct PendingState {
    entries: HashMap<u64, PendingEntry>,
    /// 连接已断开；与待响应表同锁，保证“登记”与“断连清空”原子串行化。
    disconnected: bool,
}

/// 请求-响应关联表：`request_id -> 一次性响应通道`。
///
/// 断连标记与待响应表共用同一把互斥锁：`begin()` 在锁内判状态，与
/// `mark_disconnected()` 的“置位 + 全部失败”串行化，消除“先查已连接 → 再登记”
/// 之间恰好断连、请求无人唤醒而白等完整超时的竞态。
pub(crate) struct PendingRequests {
    state: Mutex<PendingState>,
}

impl Default for PendingRequests {
    fn default() -> Self {
        Self {
            state: Mutex::new(PendingState::default()),
        }
    }
}

impl PendingRequests {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 登记一个待响应请求，返回接收端（由调用方带超时等待）。
    ///
    /// 连接已断开时立即返回 [`MpvError::Disconnected`]，不会登记后白等超时。
    pub(crate) fn begin(
        &self,
        request_id: u64,
        command: String,
    ) -> Result<Receiver<PendingResult>, MpvError> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut state = lock(&self.state);
        if state.disconnected {
            return Err(MpvError::Disconnected);
        }
        state
            .entries
            .insert(request_id, PendingEntry { command, sender });
        Ok(receiver)
    }

    /// 收到响应行：匹配并完成请求。返回是否命中（未见过的 id 属于协议噪声，忽略）。
    pub(crate) fn complete(&self, request_id: u64, error: &str, data: Value) -> bool {
        let entry = lock(&self.state).entries.remove(&request_id);
        let Some(entry) = entry else {
            return false;
        };
        let result = if error == "success" {
            Ok(data)
        } else {
            Err(MpvError::Command {
                command: entry.command,
                error: error.to_string(),
            })
        };
        entry.sender.send(result).is_ok()
    }

    /// 请求超时/写入失败时清理登记（防止 map 泄漏）。
    pub(crate) fn remove(&self, request_id: u64) {
        lock(&self.state).entries.remove(&request_id);
    }

    pub(crate) fn len(&self) -> usize {
        lock(&self.state).entries.len()
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        lock(&self.state).disconnected
    }

    /// 连接断开：置断连标记并让所有 pending 请求立即失败（不让调用方白等超时）。
    /// 返回是否首次置位（只有首次需要广播 `Disconnected` 事件）。
    pub(crate) fn mark_disconnected(&self) -> bool {
        let drained: Vec<PendingEntry> = {
            let mut state = lock(&self.state);
            if state.disconnected {
                return false;
            }
            state.disconnected = true;
            state.entries.drain().map(|(_, entry)| entry).collect()
        };
        // 在锁外完成发送：sync_channel(1) 每个请求一帧，发送不会阻塞；
        // 避免持表锁调用方回调/分配。
        for entry in drained {
            let _ = entry.sender.send(Err(MpvError::Disconnected));
        }
        true
    }
}

/// 订阅者过滤条件。
#[derive(Debug, Clone, PartialEq, Eq)]
enum EventFilter {
    /// 全部事件（全局事件流）。
    All,
    /// 属性订阅：只收匹配属性的 `property-change`（可精确到 `observe_id`），
    /// 以及生命周期事件（`start-file`/`file-loaded`/`end-file`/`shutdown`/`Disconnected`）。
    Property {
        name: String,
        /// `None` = 按属性名匹配任意观察；`Some(id)` = 只收该次 `observe_property` 的事件。
        observe_id: Option<u64>,
    },
}

impl EventFilter {
    fn matches(&self, event: &MpvEvent) -> bool {
        match self {
            EventFilter::All => true,
            EventFilter::Property { name, observe_id } => match event {
                MpvEvent::PropertyChange {
                    id,
                    name: event_name,
                    ..
                } => event_name == name && observe_id.is_none_or(|wanted| wanted == *id),
                // 生命周期事件始终投给属性订阅者。
                MpvEvent::StartFile { .. }
                | MpvEvent::FileLoaded { .. }
                | MpvEvent::EndFile { .. }
                | MpvEvent::Shutdown
                | MpvEvent::Disconnected => true,
                // 其它事件（log-message/client-message/未建模事件）不投给属性订阅者，
                // 避免高频无关事件把“只关心一个属性”的通道撑爆。
                _ => false,
            },
        }
    }
}

struct Subscriber {
    subscription_id: u64,
    filter: EventFilter,
    sender: Sender<MpvEvent>,
}

/// 事件分发中心：每个订阅者一个 mpsc 通道。
///
/// - `subscribe(EventFilter::All)`：收到所有事件（全局事件流）；
/// - `subscribe(EventFilter::Property { .. })`：只收该属性的 `property-change`
///   （可按 `observe_id` 精确过滤，消除同一属性多次 `observe` 导致的 N² 重复投递），
///   以及生命周期事件（`start-file`/`file-loaded`/`end-file`/`shutdown`/`Disconnected`）。
#[derive(Default)]
pub(crate) struct EventHub {
    subscribers: Mutex<Vec<Subscriber>>,
    next_subscription_id: AtomicU64,
}

impl EventHub {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 注册订阅者，返回接收端 + 订阅 id（用于失败回滚或提前注销）。
    fn subscribe(&self, filter: EventFilter) -> (Receiver<MpvEvent>, u64) {
        let (sender, receiver) = mpsc::channel();
        let subscription_id = self.next_subscription_id.fetch_add(1, Ordering::SeqCst) + 1;
        lock(&self.subscribers).push(Subscriber {
            subscription_id,
            filter,
            sender,
        });
        (receiver, subscription_id)
    }

    /// 注销订阅（如 `observe_property` 发送失败时回滚过滤订阅）。
    fn unsubscribe(&self, subscription_id: u64) {
        lock(&self.subscribers).retain(|subscriber| subscriber.subscription_id != subscription_id);
    }

    fn subscriber_count(&self) -> usize {
        lock(&self.subscribers).len()
    }

    fn publish(&self, event: MpvEvent) {
        let mut subscribers = lock(&self.subscribers);
        subscribers.retain_mut(|subscriber| {
            if !subscriber.filter.matches(&event) {
                return true;
            }
            // 接收端已 drop：静默剔除。
            subscriber.sender.send(event.clone()).is_ok()
        });
    }
}

struct Shared {
    /// IPC 传输句柄：读线程轮询/阻塞读 + 写路径写，二者共用同一同步句柄。
    ///
    /// Windows 命名管道：不能简单用 `try_clone` 出两个句柄后“读线程阻塞读 + 主线程写”：
    /// Windows 同步命名管道在同一连接上若有挂起的 `ReadFile`，`WriteFile` 会排队等待
    /// （本机实测连续第 3 个请求即卡死在 `write_all`，等响应互锁）。因此读侧用
    /// `PeekNamedPipe` 轮询，仅在数据可用时才 `ReadFile`（不会阻塞），写路径因此始终能推进。
    ///
    /// Unix domain socket：全双工，读线程阻塞读不会阻塞写；`Drop` 用 `shutdown` 唤醒读线程。
    file: Arc<IpcTransport>,
    /// 串行化写入，保证多线程同时 `command` 时 JSON 行不交错。
    write_lock: Mutex<()>,
    pending: PendingRequests,
    hub: EventHub,
    next_request_id: AtomicU64,
    observed: Mutex<HashMap<String, Vec<u64>>>,
    next_observe_id: AtomicU64,
    /// 读线程停止信号：`MpvIpc::Drop` 置位后读线程退出并释放 `Arc<IpcTransport>`。
    stop: AtomicBool,
}

impl Shared {
    /// 读线程结束（EOF/管道关闭/写失败）：置断连、失败所有 pending、广播断连事件。
    /// 只有首次置位会广播，避免多次调用重复投递。
    fn mark_disconnected(&self) {
        if self.pending.mark_disconnected() {
            self.hub.publish(MpvEvent::Disconnected);
        }
    }
}

/// mpv JSON IPC 客户端（单连接、全双工）。
///
/// 线程模型：
/// - 调用线程：`request*` 写一行 → 等待匹配 `request_id` 的响应（带超时）；
/// - 读线程：`PeekNamedPipe` 轮询读行（有数据才 `ReadFile`，避免阻塞写）→ 响应交给
///   [`PendingRequests`]、事件交给 [`EventHub`]；
/// - 断开（EOF/IO 错误）：置断连、失败所有 pending、广播 [`MpvEvent::Disconnected`]。
pub struct MpvIpc {
    shared: Arc<Shared>,
    /// 读线程句柄（`Drop` 置停止信号后 join，回收线程与管道句柄）。
    ///
    /// 仅在构造时写入、`Drop(&mut self)` 时取走，`Option<JoinHandle<()>>` 本身已
    /// `Send + Sync`，无需外层 `Mutex`（旧实现的 `Mutex` 完全冗余）。
    reader: Option<JoinHandle<()>>,
}

impl MpvIpc {
    /// 在一条**已连接**的 Windows 命名管道 `File` 上启动 IPC 客户端。
    ///
    /// `file` 应为 `OpenOptions::new().read(true).write(true).open(r"\\.\pipe\...")` 的结果。
    /// 该句柄由读线程（`PeekNamedPipe` 轮询）与写路径共用；`Arc` 保证读线程不会用到
    /// 已关闭的句柄。
    #[cfg(windows)]
    pub fn from_file(file: File) -> MpvResult<Self> {
        Self::from_transport(file)
    }

    /// 在一条**已连接**的 Unix domain socket 上启动 IPC 客户端。
    #[cfg(unix)]
    pub fn from_unix_stream(stream: UnixStream) -> MpvResult<Self> {
        Self::from_transport(stream)
    }

    /// 按平台类型构造（`MpvProcess::connect` 的统一出口）。
    pub fn from_endpoint(endpoint: IpcEndpoint) -> MpvResult<Self> {
        #[cfg(windows)]
        {
            Self::from_file(endpoint)
        }
        #[cfg(unix)]
        {
            Self::from_unix_stream(endpoint)
        }
    }

    fn from_transport(file: IpcTransport) -> MpvResult<Self> {
        let shared = Arc::new(Shared {
            file: Arc::new(file),
            write_lock: Mutex::new(()),
            pending: PendingRequests::new(),
            hub: EventHub::new(),
            next_request_id: AtomicU64::new(0),
            observed: Mutex::new(HashMap::new()),
            next_observe_id: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let reader_shared = Arc::clone(&shared);
        let reader = thread::Builder::new()
            .name("mpv-ipc-reader".to_string())
            .spawn(move || read_loop(reader_shared))
            .map_err(|err| MpvError::Io(format!("启动 mpv IPC 读线程失败: {err}")))?;
        Ok(Self {
            shared,
            reader: Some(reader),
        })
    }

    /// 直接连接 IPC 端点（轮询到超时）。一般由 `MpvController::spawn` 使用
    /// `MpvProcess::connect` 后再 [`MpvIpc::from_endpoint`]；此方法供独立使用/测试。
    ///
    /// - Windows：`pipe_path` 为 `\\.\pipe\<name>`；
    /// - Unix：`pipe_path` 为 Unix socket 路径（`UnixStream::connect`）。
    ///
    /// 先尝试连接一次再判超时：`timeout = 0` 时也会尝试一次（而非零次尝试即报超时）。
    /// 超大超时（无法与 `Instant` 相加，如 `Duration::MAX`）按“无限等待”处理，不 panic。
    pub fn connect(pipe_path: &str, timeout: Duration) -> MpvResult<Self> {
        let deadline = connect_deadline(timeout);
        loop {
            #[cfg(windows)]
            let attempt = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe_path)
                .map_err(|err| err.to_string());
            #[cfg(unix)]
            let attempt = UnixStream::connect(pipe_path).map_err(|err| err.to_string());
            match attempt {
                Ok(endpoint) => return Self::from_endpoint(endpoint),
                Err(last_error) => {
                    if connect_deadline_reached(deadline) {
                        return Err(MpvError::PipeConnectTimeout {
                            pipe_path: pipe_path.to_string(),
                            timeout,
                            last_error,
                        });
                    }
                }
            }
            thread::sleep(CONNECT_POLL_INTERVAL);
        }
    }

    pub fn is_connected(&self) -> bool {
        !self.shared.pending.is_disconnected()
    }

    /// 发送一条命令并等待响应（默认超时 [`DEFAULT_REQUEST_TIMEOUT`]）。
    ///
    /// `command` 可为：
    /// - 命令数组：`["get_property", "mpv-version"]`；
    /// - 完整请求对象：`{"command": [...], "async": true}`（保留 `async` 等字段）。
    ///
    /// 成功返回 mpv 的 `data` 字段（无 data 时为 `Value::Null`）；mpv 返回错误字符串时
    /// 转成 [`MpvError::Command`]。
    pub fn request(&self, command: Value) -> MpvResult<Value> {
        self.request_with_timeout(command, DEFAULT_REQUEST_TIMEOUT)
    }

    pub fn request_with_timeout(&self, command: Value, timeout: Duration) -> MpvResult<Value> {
        let mut request = normalize_command(command)?;
        let request_id = self.shared.next_request_id.fetch_add(1, Ordering::SeqCst) + 1;
        request["request_id"] = json!(request_id);
        let command_repr = request
            .get("command")
            .map(|command| command.to_string())
            .unwrap_or_default();

        // 登记与断连标记由 `PendingRequests` 同一把锁串行化：若登记前已断连直接失败，
        // 若登记后才断连则 `mark_disconnected` 会立即唤醒本请求（不会白等完整超时）。
        let receiver = self
            .shared
            .pending
            .begin(request_id, command_repr.clone())?;
        if let Err(err) = self.write_json_line(&request) {
            // 写失败 ⇒ 连接不可用：唤醒所有 pending（含自己），后续请求立即 Disconnected。
            self.shared.mark_disconnected();
            self.shared.pending.remove(request_id);
            return Err(err);
        }

        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                self.shared.pending.remove(request_id);
                Err(MpvError::Timeout {
                    command: command_repr,
                    timeout,
                })
            }
            Err(RecvTimeoutError::Disconnected) => Err(MpvError::Disconnected),
        }
    }

    /// `get_property`，返回原始 JSON 值。
    ///
    /// 属性不存在/当前不可用时 mpv 返回 `"property not found"` / `"property unavailable"`，
    /// 这里统一转成 [`MpvError::Property`]。
    pub fn get_property(&self, name: &str) -> MpvResult<Value> {
        self.request(json!(["get_property", name]))
            .map_err(|err| match err {
                MpvError::Command { error, .. } => MpvError::Property {
                    name: name.to_string(),
                    error,
                },
                other => other,
            })
    }

    pub fn set_property(&self, name: &str, value: Value) -> MpvResult<()> {
        self.request(json!(["set_property", name, value]))?;
        Ok(())
    }

    fn next_observe_id(&self) -> u64 {
        self.shared.next_observe_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 发送 `observe_property` 并把 id 记入登记表（供 `unobserve_property` 注销）。
    fn send_observe(&self, name: &str, observe_id: u64) -> MpvResult<()> {
        self.request(json!(["observe_property", observe_id, name]))?;
        lock(&self.shared.observed)
            .entry(name.to_string())
            .or_default()
            .push(observe_id);
        Ok(())
    }

    /// 订阅属性。返回 mpv 的观察 id（同一属性可多次观察，各自独立推送）。
    ///
    /// 观察在**连接保持期间**有效（mpv 规定连接关闭即注销）；按 `observe_id` 精确过滤的
    /// 事件通道用 [`MpvIpc::observe_property_events`]，按属性名过滤用
    /// [`MpvIpc::subscribe_property`]。
    pub fn observe_property(&self, name: &str) -> MpvResult<u64> {
        let observe_id = self.next_observe_id();
        self.send_observe(name, observe_id)?;
        Ok(observe_id)
    }

    /// 订阅属性并**先建过滤通道再发 IPC `observe_property`**（避免漏掉 mpv 立即补发的首帧）。
    ///
    /// 通道按本次 `observe_id` 精确过滤：同一属性被多次观察时，每个订阅者只收到自己那次
    /// 观察的事件，不会互相污染、也不会 N² 重复投递。
    pub fn observe_property_events(&self, name: &str) -> MpvResult<Receiver<MpvEvent>> {
        let observe_id = self.next_observe_id();
        let (receiver, subscription_id) = self.shared.hub.subscribe(EventFilter::Property {
            name: name.to_string(),
            observe_id: Some(observe_id),
        });
        if let Err(err) = self.send_observe(name, observe_id) {
            // 回滚过滤订阅：observe 未生效，不应留下永远收不到事件的订阅者。
            self.shared.hub.unsubscribe(subscription_id);
            return Err(err);
        }
        Ok(receiver)
    }

    /// 注销某属性的**全部**观察（按属性名）。
    ///
    /// 只移除成功注销的 observe id；中途失败（超时/断连/命令错误）的 id 会写回登记表并
    /// 返回首个错误，避免剩余 id 因一次失败而永久失踪。
    ///
    /// 连接级错误（[`MpvError::Timeout`] / [`MpvError::Disconnected`] / [`MpvError::Io`]）
    /// 会**短路**：同一连接上后续 `unobserve_property` 必然同样失败，继续逐个发送会让
    /// 卡死的 mpv 拖住 `N × DEFAULT_REQUEST_TIMEOUT`（如 5 个 id 白等 50s）。
    pub fn unobserve_property(&self, name: &str) -> MpvResult<()> {
        let observe_ids = lock(&self.shared.observed).remove(name).unwrap_or_default();
        if observe_ids.is_empty() {
            return Ok(());
        }
        let (failed, first_error) = unobserve_ids(observe_ids, |observe_id| {
            self.request(json!(["unobserve_property", observe_id]))
                .map(|_| ())
        });
        if !failed.is_empty() {
            // 只移除成功注销的 id；失败项写回，下次可重试。
            restore_observed_ids(&self.shared.observed, name, failed);
            if let Some(err) = first_error {
                return Err(err);
            }
        }
        Ok(())
    }

    /// 订阅全部事件。
    pub fn subscribe(&self) -> Receiver<MpvEvent> {
        self.shared.hub.subscribe(EventFilter::All).0
    }

    /// 订阅（按属性名过滤）某属性的 `property-change`；生命周期事件始终会推送。
    ///
    /// 同一属性多次 `observe_property` 时，本订阅会收到该属性**所有**观察的事件；
    /// 只想收某一次观察的事件请用 [`MpvIpc::observe_property_events`]。
    pub fn subscribe_property(&self, name: &str) -> Receiver<MpvEvent> {
        self.shared
            .hub
            .subscribe(EventFilter::Property {
                name: name.to_string(),
                observe_id: None,
            })
            .0
    }

    fn write_json_line(&self, request: &Value) -> MpvResult<()> {
        let mut payload = serde_json::to_string(request)
            .map_err(|err| MpvError::Json(format!("序列化 IPC 请求失败: {err}")))?;
        payload.push('\n');
        // 写失败的错误处理（标记断连/唤醒 pending）留给调用方在**释放写锁后**执行，
        // 避免持写锁回调 `PendingRequests` 造成不必要的锁嵌套。
        let write_result = {
            let _write_guard = lock(&self.shared.write_lock);
            let mut writer: &IpcTransport = self.shared.file.as_ref();
            writer
                .write_all(payload.as_bytes())
                .and_then(|()| writer.flush())
        };
        write_result.map_err(|err| MpvError::Io(format!("写入 mpv IPC 失败: {err}")))
    }
}

/// 注销失败时把 observe_id 写回登记表（避免 ID 因一次失败永久失踪）。
fn restore_observed_ids(
    observed: &Mutex<HashMap<String, Vec<u64>>>,
    name: &str,
    observe_ids: Vec<u64>,
) {
    if observe_ids.is_empty() {
        return;
    }
    lock(observed)
        .entry(name.to_string())
        .or_default()
        .extend(observe_ids);
}

/// 判断错误是否属于“连接级失败”：同一连接上的后续请求必然同样失败，可立即短路。
fn is_connection_fatal(error: &MpvError) -> bool {
    matches!(
        error,
        MpvError::Timeout { .. } | MpvError::Disconnected | MpvError::Io(_)
    )
}

/// 逐个注销 observe id，返回 `(失败 id 列表, 首个错误)`。
///
/// 连接级错误（超时/断连/I/O）时把当前及剩余全部 id 计入失败并立即停止：mpv 卡死时
/// 继续逐个发送只会串行等待 `N × DEFAULT_REQUEST_TIMEOUT`。命令级错误（如
/// `property unavailable`）不影响后续 id，继续尝试。
fn unobserve_ids<F>(observe_ids: Vec<u64>, mut request: F) -> (Vec<u64>, Option<MpvError>)
where
    F: FnMut(u64) -> MpvResult<()>,
{
    let mut failed: Vec<u64> = Vec::new();
    let mut first_error: Option<MpvError> = None;
    let mut remaining = observe_ids.into_iter();
    while let Some(observe_id) = remaining.next() {
        let Err(err) = request(observe_id) else {
            continue;
        };
        let fatal = is_connection_fatal(&err);
        failed.push(observe_id);
        if first_error.is_none() {
            first_error = Some(err);
        }
        if fatal {
            failed.extend(remaining.by_ref());
            break;
        }
    }
    (failed, first_error)
}

impl Drop for MpvIpc {
    fn drop(&mut self) {
        // 置停止信号并 join 读线程，释放 Arc<IpcTransport>（关闭管道/socket），
        // 不再泄漏读线程/句柄占住 mpv 唯一 IPC 槽位。
        self.shared.stop.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            // Windows 读线程是 2ms 轮询，置位后自行退出，可以安全 join。
            if let Some(handle) = self.reader.take() {
                let _ = handle.join();
            }
        }
        #[cfg(unix)]
        {
            // Unix 读线程阻塞在 read 上：先 shutdown 让对端看到 EOF/唤醒本地读，再 join。
            // shutdown 失败（对端已断开）无副作用。
            let _ = self.shared.file.shutdown(std::net::Shutdown::Both);
            if let Some(handle) = self.reader.take() {
                let _ = handle.join();
            }
        }
        #[cfg(all(not(windows), not(unix)))]
        {
            // 其它目标（不在发布范围）：无法唤醒阻塞读，只能 detach。
            self.reader.take();
        }
    }
}

/// 命令规范化：数组包装成 `{"command": [...]}`，对象原样保留（要求含 `command`）。
pub(crate) fn normalize_command(command: Value) -> MpvResult<Value> {
    match command {
        Value::Array(_) => Ok(json!({ "command": command })),
        Value::Object(map) => {
            if map.contains_key("command") {
                Ok(Value::Object(map))
            } else {
                Err(MpvError::Protocol(
                    "IPC 命令对象缺少 `command` 字段".to_string(),
                ))
            }
        }
        _ => Err(MpvError::Protocol(
            "IPC 命令必须是数组（如 [\"get_property\",\"path\"]）或含 `command` 的对象".to_string(),
        )),
    }
}

/// 解析一行入站 JSON 并分发（响应 → pending；事件 → hub；噪声 → 忽略）。
fn dispatch_line(line: &str, shared: &Shared) {
    if line.is_empty() {
        return;
    }
    match serde_json::from_str::<Value>(line) {
        Ok(value) => dispatch_incoming(&value, &shared.pending, &shared.hub),
        // mpv 只发 JSON 行；非 JSON 行属于协议噪声，跳过而不是打死读线程。
        Err(_) => {}
    }
}

/// 带单行上限的行缓冲：把读到的字节块切成完整行（跨块拼接）。
#[cfg(any(windows, unix))]
#[derive(Debug)]
struct LineAccumulator {
    pending: Vec<u8>,
    limit: usize,
}

#[cfg(any(windows, unix))]
impl LineAccumulator {
    fn new(limit: usize) -> Self {
        Self {
            pending: Vec::new(),
            limit: limit.max(1),
        }
    }

    /// 追加一块入站字节，返回其中已完整的行（保留最后一个未完成行的前缀）。
    ///
    /// 单行累计超过上限时返回 `Err(())`（调用方应视为协议损坏并断开连接），
    /// 避免无 `\n` 的异常流无限吃内存。
    ///
    /// 注意：上限校验必须覆盖**已带换行的完整行**。旧实现只在切出所有完整行后检查
    /// 剩余 `pending` 长度，导致 `limit=8` 时 `b"0123456789\n"` 这类超限行被正常返回。
    fn feed(&mut self, chunk: &[u8]) -> Result<Vec<String>, ()> {
        self.pending.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut start = 0usize;
        while let Some(relative) = self.pending[start..].iter().position(|byte| *byte == b'\n') {
            let end = start + relative + 1;
            // 单行内容长度（不含换行符）不得超过上限。
            if end - start - 1 > self.limit {
                self.pending.clear();
                return Err(());
            }
            let line = String::from_utf8_lossy(&self.pending[start..end])
                .trim()
                .to_string();
            lines.push(line);
            start = end;
        }
        if start > 0 {
            self.pending.drain(..start);
        }
        if self.pending.len() > self.limit {
            self.pending.clear();
            return Err(());
        }
        Ok(lines)
    }
}

/// Windows 读线程：`PeekNamedPipe` 轮询 + 仅在有数据时 `ReadFile`（永不阻塞）。
///
/// 关键：**绝不能**在这里挂一个阻塞 `ReadFile`，否则同一连接的 `WriteFile` 会被串行化
/// 排在其后，形成“等响应 ↔ 写不出请求”死锁（见模块文档与研究报告）。
///
/// 句柄直接取自 `shared.file`（读线程持有 `Arc<Shared>`，无需再传一份 `Arc<File>`）；
/// `shared.stop` 置位后 ≤ [`READ_POLL_INTERVAL`] 退出，`MpvIpc::Drop` 可安全 join。
#[cfg(windows)]
fn read_loop(shared: Arc<Shared>) {
    use std::os::windows::io::AsRawHandle;

    let handle = shared.file.as_raw_handle() as win::Handle;
    let mut buffer = vec![0u8; READ_BUFFER_SIZE];
    let mut lines = LineAccumulator::new(MAX_IPC_LINE_BYTES);
    loop {
        if shared.stop.load(Ordering::Acquire) {
            // 上层主动关闭（MpvIpc::drop）：不是 mpv 断连，不广播 Disconnected。
            return;
        }
        let mut available: u32 = 0;
        // SAFETY: handle 由 shared.file 持有且在本线程存活期间有效；缓冲区/计数指针均有效。
        let ok = unsafe {
            win::peek_named_pipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // 管道已关闭（mpv 退出/崩溃）。
            break;
        }
        if available == 0 {
            thread::sleep(READ_POLL_INTERVAL);
            continue;
        }
        let want = (available as usize).min(buffer.len()) as u32;
        let mut bytes_read: u32 = 0;
        // SAFETY: 同上；PeekNamedPipe 已报告有 available 字节，ReadFile 会立即返回。
        let ok = unsafe {
            win::read_file(
                handle,
                buffer.as_mut_ptr(),
                want,
                &mut bytes_read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || bytes_read == 0 {
            break;
        }
        // 生产态边界检查（不能只靠 debug_assert!：release 下 panic=abort 会直接杀进程）。
        // FFI 返回的计数不可信（异常钩子/驱动可能返回越界值），越界一律按断连处理。
        let read_len = bytes_read as usize;
        if read_len > want as usize || read_len > buffer.len() {
            break;
        }
        match lines.feed(&buffer[..read_len]) {
            Ok(complete) => {
                for line in complete {
                    dispatch_line(&line, &shared);
                    if shared.stop.load(Ordering::Acquire) {
                        return;
                    }
                }
            }
            // 单行超过上限：按协议损坏处理，断开连接（mark_disconnected 在循环外）。
            Err(()) => break,
        }
    }
    shared.mark_disconnected();
}

/// Unix 读线程：阻塞 `read` + 行缓冲上限（`LineAccumulator`）。
///
/// Unix domain socket 是全双工：读线程阻塞读**不会**像 Windows 命名管道那样让同连接的写入
/// 排队，因此不需要 `PeekNamedPipe` 式轮询。`MpvIpc::Drop` 通过
/// `UnixStream::shutdown(Shutdown::Both)` 唤醒阻塞读后 join，不泄漏线程/句柄。
#[cfg(unix)]
fn read_loop(shared: Arc<Shared>) {
    let mut reader: &IpcTransport = shared.file.as_ref();
    let mut buffer = vec![0u8; READ_BUFFER_SIZE];
    let mut lines = LineAccumulator::new(MAX_IPC_LINE_BYTES);
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read_len) => {
                // 生产态边界检查：不信任一次 read 的返回长度（防御异常实现）。
                if read_len > buffer.len() {
                    break;
                }
                match lines.feed(&buffer[..read_len]) {
                    Ok(complete) => {
                        for line in complete {
                            dispatch_line(&line, &shared);
                            if shared.stop.load(Ordering::Acquire) {
                                return;
                            }
                        }
                    }
                    // 单行超过上限：按协议损坏处理，断开连接。
                    Err(()) => break,
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            // EOF/连接重置/被 `shutdown` 唤醒：按断连处理。
            Err(_) => break,
        }
    }
    shared.mark_disconnected();
}

/// 最小 Win32 FFI（`kernel32`）：仅 PeekNamedPipe / ReadFile，避免新增 `windows` crate 依赖。
#[cfg(windows)]
mod win {
    pub type Handle = *mut std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// 返回 0 表示失败（`GetLastError` 为 `ERROR_BROKEN_PIPE` 等）。
        #[link_name = "PeekNamedPipe"]
        pub fn peek_named_pipe(
            pipe: Handle,
            buffer: *mut u8,
            buffer_size: u32,
            bytes_read: *mut u32,
            total_bytes_avail: *mut u32,
            bytes_left: *mut u32,
        ) -> i32;

        #[link_name = "ReadFile"]
        pub fn read_file(
            file: Handle,
            buffer: *mut u8,
            bytes_to_read: u32,
            bytes_read: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
}

pub(crate) fn dispatch_incoming(value: &Value, pending: &PendingRequests, hub: &EventHub) {
    match classify(value) {
        Incoming::Response {
            request_id,
            error,
            data,
        } => {
            pending.complete(request_id, &error, data);
        }
        Incoming::Event(event) => hub.publish(event),
        Incoming::Unknown(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn drain(receiver: &Receiver<MpvEvent>) -> Vec<MpvEvent> {
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn parses_property_change_event() {
        let line = json!({"event":"property-change","id":10,"name":"disc-menu-active","data":true});
        let event = MpvEvent::from_json(&line).expect("should parse");
        assert_eq!(
            event,
            MpvEvent::PropertyChange {
                id: 10,
                name: "disc-menu-active".to_string(),
                data: json!(true),
            }
        );
        assert_eq!(event.property_name(), Some("disc-menu-active"));
        assert_eq!(event.property_data(), Some(&json!(true)));
    }

    #[test]
    fn parses_unavailable_property_change_without_data() {
        // 实测：无光盘时 observe_property disc-menu-active 成功，但首帧事件没有 data 字段。
        let line = json!({"event":"property-change","id":10,"name":"disc-menu-active"});
        let event = MpvEvent::from_json(&line).expect("should parse");
        match &event {
            MpvEvent::PropertyChange { data, .. } => assert!(data.is_null()),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(event.property_data(), None);
    }

    #[test]
    fn parses_lifecycle_events() {
        assert_eq!(
            MpvEvent::from_json(&json!({"event":"start-file","playlist_entry_id":3})),
            Some(MpvEvent::StartFile {
                playlist_entry_id: Some(3)
            })
        );
        assert_eq!(
            MpvEvent::from_json(&json!({"event":"file-loaded"})),
            Some(MpvEvent::FileLoaded {
                playlist_entry_id: None
            })
        );
        assert_eq!(
            MpvEvent::from_json(&json!({"event":"end-file","reason":"eof","playlist_entry_id":3})),
            Some(MpvEvent::EndFile {
                reason: EndFileReason::Eof,
                playlist_entry_id: Some(3),
                file_error: None,
            })
        );
        assert_eq!(
            MpvEvent::from_json(&json!({
                "event":"end-file","reason":"error","file_error":"Failed to open"
            })),
            Some(MpvEvent::EndFile {
                reason: EndFileReason::Error,
                playlist_entry_id: None,
                file_error: Some("Failed to open".to_string()),
            })
        );
        assert_eq!(
            MpvEvent::from_json(&json!({"event":"shutdown"})),
            Some(MpvEvent::Shutdown)
        );
        assert_eq!(
            MpvEvent::from_json(&json!({
                "event":"log-message","prefix":"cplayer","level":"info","text":"hello"
            })),
            Some(MpvEvent::LogMessage {
                prefix: "cplayer".to_string(),
                level: "info".to_string(),
                text: "hello".to_string(),
            })
        );
    }

    #[test]
    fn maps_unknown_end_file_reason() {
        let event =
            MpvEvent::from_json(&json!({"event":"end-file","reason":"weird"})).expect("parse");
        match event {
            MpvEvent::EndFile { reason, .. } => {
                assert_eq!(reason, EndFileReason::Unknown("weird".to_string()));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn non_event_json_is_not_an_event() {
        assert_eq!(
            MpvEvent::from_json(&json!({"request_id":1,"error":"success"})),
            None
        );
        assert_eq!(MpvEvent::from_json(&json!({"foo":"bar"})), None);
    }

    #[test]
    fn classifies_responses_and_events() {
        match classify(&json!({"request_id":7,"error":"success","data":"mpv v0.42.0"})) {
            Incoming::Response {
                request_id,
                error,
                data,
            } => {
                assert_eq!(request_id, 7);
                assert_eq!(error, "success");
                assert_eq!(data, json!("mpv v0.42.0"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match classify(&json!({"event":"shutdown"})) {
            Incoming::Event(MpvEvent::Shutdown) => {}
            other => panic!("unexpected: {other:?}"),
        }
        match classify(&json!({"id":1,"name":"x"})) {
            Incoming::Unknown(_) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn request_response_matching_is_by_id() {
        let pending = PendingRequests::new();
        let hub = EventHub::new();
        let receiver = pending
            .begin(7, r#"["get_property","path"]"#.to_string())
            .expect("begin");

        // 非本请求 id 的响应/事件不应完成该请求。
        dispatch_incoming(
            &json!({"request_id":8,"error":"success","data":"other"}),
            &pending,
            &hub,
        );
        assert_eq!(receiver.try_recv().unwrap_err(), mpsc::TryRecvError::Empty);
        assert_eq!(pending.len(), 1);

        dispatch_incoming(
            &json!({"request_id":7,"error":"success","data":42}),
            &pending,
            &hub,
        );
        match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(value)) => assert_eq!(value, json!(42)),
            other => panic!("unexpected response: {other:?}"),
        }
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn command_error_response_becomes_command_error() {
        let pending = PendingRequests::new();
        let hub = EventHub::new();
        let receiver = pending
            .begin(3, r#"["discnav","up"]"#.to_string())
            .expect("begin");
        dispatch_incoming(
            &json!({"request_id":3,"error":"error running command"}),
            &pending,
            &hub,
        );
        match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(Err(MpvError::Command { command, error })) => {
                assert_eq!(command, r#"["discnav","up"]"#);
                assert_eq!(error, "error running command");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn disconnect_fails_pending_requests() {
        let pending = PendingRequests::new();
        let first = pending
            .begin(1, r#"["get_property","path"]"#.to_string())
            .expect("begin");
        let second = pending.begin(2, r#"["quit"]"#.to_string()).expect("begin");
        // 首次标记成功并唤醒全部 pending；重复标记不再广播。
        assert!(pending.mark_disconnected());
        assert!(!pending.mark_disconnected());
        assert_eq!(pending.len(), 0);
        assert!(pending.is_disconnected());
        assert!(matches!(
            first.recv_timeout(Duration::from_secs(1)),
            Ok(Err(MpvError::Disconnected))
        ));
        assert!(matches!(
            second.recv_timeout(Duration::from_secs(1)),
            Ok(Err(MpvError::Disconnected))
        ));
    }

    #[test]
    fn begin_after_disconnect_fails_fast_instead_of_waiting_for_timeout() {
        // 回归 Major：旧实现先 `is_connected()` 再 `begin()`，中间断连会白等 10s；
        // 现在登记与断连标记同锁串行化，断连后登记立即返回 Disconnected。
        let pending = PendingRequests::new();
        pending.mark_disconnected();
        let started = std::time::Instant::now();
        match pending.begin(1, r#"["quit"]"#.to_string()) {
            Err(MpvError::Disconnected) => {}
            other => panic!("expected Disconnected, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "断连后登记不应等待"
        );
    }

    #[test]
    fn event_hub_filters_property_changes_by_name() {
        let hub = EventHub::new();
        let (disc_rx, _) = hub.subscribe(EventFilter::Property {
            name: "disc-menu-active".to_string(),
            observe_id: None,
        });
        let (all_rx, _) = hub.subscribe(EventFilter::All);

        hub.publish(MpvEvent::PropertyChange {
            id: 1,
            name: "time-pos".to_string(),
            data: json!(1.5),
        });
        hub.publish(MpvEvent::PropertyChange {
            id: 2,
            name: "disc-menu-active".to_string(),
            data: json!(true),
        });
        hub.publish(MpvEvent::FileLoaded {
            playlist_entry_id: None,
        });

        // 属性订阅：只有匹配属性的 property-change + 生命周期事件。
        let disc_events = drain(&disc_rx);
        assert_eq!(disc_events.len(), 2, "got {disc_events:?}");
        assert!(matches!(
            &disc_events[0],
            MpvEvent::PropertyChange { name, .. } if name == "disc-menu-active"
        ));
        assert!(matches!(&disc_events[1], MpvEvent::FileLoaded { .. }));

        // 全量订阅：全部事件。
        let all_events = drain(&all_rx);
        assert_eq!(all_events.len(), 3, "got {all_events:?}");
    }

    #[test]
    fn event_hub_filters_by_observe_id_no_duplicate_delivery() {
        // 回归 Major：同一属性两次 observe 时，mpv 每次变更按 observe_id 各推一帧，
        // 旧实现按属性名广播 → 每个订阅者收到 N 帧（N² 投递）；现在按 id 精确过滤。
        let hub = EventHub::new();
        let (first_rx, _) = hub.subscribe(EventFilter::Property {
            name: "disc-menu-active".to_string(),
            observe_id: Some(1),
        });
        let (second_rx, _) = hub.subscribe(EventFilter::Property {
            name: "disc-menu-active".to_string(),
            observe_id: Some(2),
        });
        for id in [1u64, 2] {
            hub.publish(MpvEvent::PropertyChange {
                id,
                name: "disc-menu-active".to_string(),
                data: json!(true),
            });
        }
        let first_events = drain(&first_rx);
        let second_events = drain(&second_rx);
        assert_eq!(first_events.len(), 1, "got {first_events:?}");
        assert_eq!(second_events.len(), 1, "got {second_events:?}");
        assert!(matches!(
            &first_events[0],
            MpvEvent::PropertyChange { id: 1, .. }
        ));
        assert!(matches!(
            &second_events[0],
            MpvEvent::PropertyChange { id: 2, .. }
        ));
    }

    #[test]
    fn property_subscribers_only_get_matching_property_and_lifecycle_events() {
        // 回归 Minor：`log-message`/`client-message`/未建模事件不再投给属性订阅者。
        let hub = EventHub::new();
        let (rx, _) = hub.subscribe(EventFilter::Property {
            name: "disc-menu-active".to_string(),
            observe_id: Some(1),
        });
        hub.publish(MpvEvent::LogMessage {
            prefix: "cplayer".to_string(),
            level: "info".to_string(),
            text: "hello".to_string(),
        });
        hub.publish(MpvEvent::ClientMessage { args: json!([1]) });
        hub.publish(MpvEvent::Other {
            name: "idle".to_string(),
            raw: json!({"event":"idle"}),
        });
        hub.publish(MpvEvent::PropertyChange {
            id: 1,
            name: "time-pos".to_string(),
            data: json!(1.0),
        });
        hub.publish(MpvEvent::StartFile {
            playlist_entry_id: None,
        });
        hub.publish(MpvEvent::FileLoaded {
            playlist_entry_id: None,
        });
        hub.publish(MpvEvent::EndFile {
            reason: EndFileReason::Eof,
            playlist_entry_id: None,
            file_error: None,
        });
        hub.publish(MpvEvent::Shutdown);
        hub.publish(MpvEvent::Disconnected);

        let events = drain(&rx);
        assert_eq!(events.len(), 5, "got {events:?}");
        for event in &events {
            assert!(
                !matches!(
                    event,
                    MpvEvent::LogMessage { .. }
                        | MpvEvent::ClientMessage { .. }
                        | MpvEvent::Other { .. }
                        | MpvEvent::PropertyChange { .. }
                ),
                "unexpected event for property subscriber: {event:?}"
            );
        }
    }

    #[test]
    fn event_hub_unsubscribe_removes_subscriber_immediately() {
        let hub = EventHub::new();
        let (rx, subscription_id) = hub.subscribe(EventFilter::All);
        assert_eq!(hub.subscriber_count(), 1);
        hub.unsubscribe(subscription_id);
        assert_eq!(hub.subscriber_count(), 0);
        hub.publish(MpvEvent::Shutdown);
        assert!(drain(&rx).is_empty());
    }

    #[test]
    fn event_hub_prunes_dropped_subscribers() {
        let hub = EventHub::new();
        {
            let (_receiver, _) = hub.subscribe(EventFilter::All);
            assert_eq!(hub.subscriber_count(), 1);
        }
        // 接收端 drop 后，下一次 publish 应剔除该订阅者。
        hub.publish(MpvEvent::Shutdown);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn failed_unobserve_ids_are_restored_for_retry() {
        // 回归 Major：`unobserve_property` 中途失败时，失败 id 不得永久失踪。
        let observed: Mutex<HashMap<String, Vec<u64>>> = Mutex::new(HashMap::new());
        restore_observed_ids(&observed, "disc-menu-active", vec![2, 3]);
        assert_eq!(
            lock(&observed).get("disc-menu-active"),
            Some(&vec![2, 3]),
            "失败 id 应写回登记表"
        );
        restore_observed_ids(&observed, "disc-menu-active", vec![4]);
        assert_eq!(
            lock(&observed).get("disc-menu-active"),
            Some(&vec![2, 3, 4]),
            "重试失败 id 应追加而非覆盖"
        );
        // 空列表不产生新条目。
        restore_observed_ids(&observed, "other", Vec::new());
        assert!(!lock(&observed).contains_key("other"));
    }

    #[test]
    fn line_accumulator_splits_across_chunks_and_caps_line_bytes() {
        let mut lines = LineAccumulator::new(8);
        assert!(lines.feed(b"abc").expect("feed").is_empty());
        assert_eq!(
            lines.feed(b"\ndef\n").expect("feed"),
            vec!["abc".to_string(), "def".to_string()]
        );
        assert!(lines.feed(b"gh").expect("feed").is_empty());
        assert_eq!(lines.feed(b"i\n").expect("feed"), vec!["ghi".to_string()]);
        // 无换行且超过单行上限：报错（调用方断连）。
        assert!(lines.feed(b"0123456789").is_err());
        // 超限后缓冲已清空，可继续使用。
        assert_eq!(lines.feed(b"ok\n").expect("feed"), vec!["ok".to_string()]);
        assert_eq!(lines.feed(b"\n").expect("feed"), vec![String::new()]);
    }

    #[test]
    fn normalize_command_accepts_array_and_object() {
        assert_eq!(
            normalize_command(json!(["get_property", "path"])).unwrap(),
            json!({"command": ["get_property", "path"]})
        );
        assert_eq!(
            normalize_command(json!({"command": ["quit"], "async": true})).unwrap(),
            json!({"command": ["quit"], "async": true})
        );
        assert!(matches!(
            normalize_command(json!({"async": true})),
            Err(MpvError::Protocol(_))
        ));
        assert!(matches!(
            normalize_command(json!("get_property path")),
            Err(MpvError::Protocol(_))
        ));
    }

    #[test]
    fn end_file_reason_roundtrip() {
        for raw in ["eof", "stop", "quit", "error", "redirect"] {
            assert_eq!(EndFileReason::from_raw(raw).as_str(), raw);
        }
        assert_eq!(EndFileReason::Unknown("x".to_string()).as_str(), "x");
    }

    #[test]
    fn connect_zero_timeout_attempts_once_and_reports_last_error() {
        // 补齐 R15 报告声称的 `connect(ZERO)` 回归：timeout=0 也要尝试一次 open，
        // 返回 PipeConnectTimeout 且 last_error 非空（证明真的尝试过连接）。
        let started = std::time::Instant::now();
        match MpvIpc::connect(r"\\.\pipe\blushift-r25-nonexistent", Duration::ZERO) {
            Err(MpvError::PipeConnectTimeout {
                timeout,
                last_error,
                ..
            }) => {
                assert_eq!(timeout, Duration::ZERO);
                assert!(!last_error.is_empty(), "last_error 应说明真实失败原因");
            }
            // `MpvIpc` 未实现 `Debug`（不打印内部句柄），单独处理成功分支。
            Ok(_) => panic!("expected PipeConnectTimeout, but a client was created"),
            Err(other) => panic!("expected PipeConnectTimeout, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout=0 不应长时间阻塞"
        );
    }

    #[test]
    fn connect_deadline_handles_duration_overflow_without_panic() {
        // 回归 Minor：`Instant::now() + Duration::MAX` 会 panic（release `panic = "abort"`
        // 直接中止进程）；`checked_add` 溢出时按“永不超时”处理。
        assert!(
            connect_deadline(Duration::MAX).is_none(),
            "Duration::MAX 应视为无截止时刻而不是 panic"
        );
        assert!(!connect_deadline_reached(None), "无截止时刻 → 永不超时");
        assert!(!connect_deadline_reached(connect_deadline(
            Duration::from_secs(60)
        )));
        assert!(connect_deadline_reached(connect_deadline(Duration::ZERO)));
    }

    #[test]
    fn line_accumulator_rejects_over_limit_line_even_with_newline() {
        // 回归 Minor：完整行（带 `\n`）超过上限时旧实现不会报错（只在剩余未完成行上检查）。
        let mut lines = LineAccumulator::new(8);
        assert!(lines.feed(b"0123456789\n").is_err(), "单块超限行应拒绝");
        // 超限后缓冲已清空，可继续使用。
        assert_eq!(lines.feed(b"ok\n").expect("feed"), vec!["ok".to_string()]);

        // 跨块拼接：先到上限（8 字节，无换行）不报错，再补 2 字节 + 换行触发超限。
        let mut lines = LineAccumulator::new(8);
        assert!(lines.feed(b"01234567").expect("feed").is_empty());
        assert!(lines.feed(b"89\n").is_err(), "拼接后超限行应拒绝");

        // 恰好等于上限的行仍接受（边界不误杀）。
        let mut lines = LineAccumulator::new(8);
        assert_eq!(
            lines.feed(b"01234567\n").expect("feed"),
            vec!["01234567".to_string()]
        );
        // 多行中只要有一行超限，整块按协议损坏处理。
        let mut lines = LineAccumulator::new(8);
        assert!(lines.feed(b"ok\n0123456789\nok\n").is_err());
    }

    #[test]
    fn connection_level_errors_are_classified_for_short_circuit() {
        assert!(is_connection_fatal(&MpvError::Disconnected));
        assert!(is_connection_fatal(&MpvError::Io(
            "pipe broken".to_string()
        )));
        assert!(is_connection_fatal(&MpvError::Timeout {
            command: r#"["unobserve_property",1]"#.to_string(),
            timeout: Duration::from_secs(10),
        }));
        // 命令级错误不影响后续 id：不应短路。
        assert!(!is_connection_fatal(&MpvError::Command {
            command: r#"["unobserve_property",1]"#.to_string(),
            error: "property unavailable".to_string(),
        }));
        assert!(!is_connection_fatal(&MpvError::InvalidArgument(
            "x".to_string()
        )));
    }

    #[test]
    fn unobserve_ids_short_circuits_on_connection_error() {
        use std::cell::Cell;

        let calls = Cell::new(0usize);
        let (failed, error) = unobserve_ids(vec![1, 2, 3, 4], |observe_id| {
            calls.set(calls.get() + 1);
            if observe_id == 2 {
                Err(MpvError::Timeout {
                    command: format!(r#"["unobserve_property",{observe_id}]"#),
                    timeout: Duration::from_secs(10),
                })
            } else {
                Ok(())
            }
        });
        assert_eq!(calls.get(), 2, "连接级错误后不应继续请求剩余 id");
        assert_eq!(failed, vec![2, 3, 4], "当前与剩余 id 都应写回重试");
        assert!(matches!(error, Some(MpvError::Timeout { .. })));
    }

    #[test]
    fn unobserve_ids_keeps_going_after_command_level_error() {
        use std::cell::Cell;

        let calls = Cell::new(0usize);
        let (failed, error) = unobserve_ids(vec![1, 2], |_| {
            calls.set(calls.get() + 1);
            Err(MpvError::Command {
                command: r#"["unobserve_property",1]"#.to_string(),
                error: "property unavailable".to_string(),
            })
        });
        assert_eq!(calls.get(), 2, "命令级错误不应短路");
        assert_eq!(failed, vec![1, 2]);
        assert!(matches!(error, Some(MpvError::Command { .. })));
    }

    #[test]
    fn unobserve_ids_all_success_has_no_failed_ids() {
        let (failed, error) = unobserve_ids(vec![1, 2, 3], |_| Ok(()));
        assert!(failed.is_empty());
        assert!(error.is_none());
    }
}
