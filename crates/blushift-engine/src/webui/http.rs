//! W1：应用同款 UI 的 HTTP 服务（静态前端 + `/api/v1/ipc` 命令网关 + 既有只读 API）。
//!
//! # 与 W0 的差异
//!
//! W0 是自带手写 HTML 的只读面板；W1 改为**直接服务应用自己的前端**（编译期内嵌
//! `index.html + /assets/*`，见 [`super::assets`] / [`crate::embedded_dist`]），并注入
//! 浏览器桥（[`super::bridge`]）把 React App 的 `invoke` 转成同源 HTTP。UI/文案/样式与
//! 桌面应用完全一致，不再维护第二套页面。
//!
//! # 协议
//!
//! | 方法与路径 | 鉴权 | 说明 |
//! |---|---|---|
//! | `GET /`、`GET /index.html`、无扩展名深链 | 无 | 应用 shell（注入桥脚本；页面内登录） |
//! | `GET /__webui/bridge.js` | 无 | 浏览器桥（静态脚本，无敏感数据） |
//! | `GET /assets/*`、`/favicon.svg` 等 | 无 | 应用构建产物（只读静态文件） |
//! | `GET /api/v1/health` | Bearer | 健康检查 |
//! | `GET /api/v1/archive`、`/api/v1/archive/:id` | Bearer | 档案只读摘要（W0 兼容） |
//! | `POST /api/v1/ipc` | Bearer + JSON + 传输头 | App 命令网关（白名单，见 [`super::ipc`]） |
//! | `GET /api/v1/drives` | Bearer | 光驱/卷摘要（`disc_list_drives`） |
//! | `GET /api/v1/status` | Bearer | MKV/备份/CD/标题探测状态快照 |
//! | `GET /api/v1/events?after=<seq>` | Bearer | 实时事件轮询（内核事件白名单，≤100 条/次；浏览器桥用） |
//! | `GET /api/v1/logs?limit=&level=&query=` | Bearer | 只读日志尾部 |
//! | `GET/PUT /api/v1/headless/settings` | Bearer（写另需 JSON+传输头） | Headless 设置/状态 |
//! | `POST /api/v1/rips` | Bearer + JSON + 传输头 | 启动 MKV（默认）或 BDMV 备份 |
//! | `POST /api/v1/rips/cancel` | Bearer + JSON + 传输头 | 取消 MKV/备份/CD 任务 |
//! | `POST /api/v1/archive/:id` | Bearer + JSON + 传输头 | 编辑标题/侧脊/备注/标签 |
//! | `POST /api/v1/archive/:id/cover` | Bearer + JSON + 传输头 | 封面（服务器本机绝对路径） |
//! | 其它 | — | 404 JSON |
//!
//! REST 别名与 `/api/v1/ipc` 共用**同一命令白名单**（不复制业务逻辑）：REST 只做参数整形。
//!
//! # 安全边界
//!
//! - **所有 API（含写）都要求 `Authorization: Bearer <32 位 hex token>`**；
//! - `POST /api/v1/ipc` 额外要求 `Content-Type: application/json`、
//!   `X-Blushift-Confirm: true`（**传输门禁**：强制非简单请求，阻断跨站表单/`no-cors`；
//!   **所有 IPC POST，包括只读命令，都必须携带**）与 ≤1 MiB JSON 体；错误码：
//!   401/403/404/405/413/415/428/503；
//! - 能力快照里的 `confirmRequired` 是**业务二次确认**语义（写命令的业务分类；页面只对
//!   高风险子集 `confirm`），与上面的传输头不是同一层：只读命令 `confirmRequired=false`
//!   仍必须携带传输头，但页面不会因此弹窗；
//! - `serve` / `daemon --dry-run` 拒绝通过 IPC 与 REST 发出的写请求（403 `dry_run_read_only`）；
//! - Host：`local` 只接受回环名（防 DNS rebinding）；`lan`/`public` 接受合法 Host；
//! - Origin：存在时必须与 Host 同源，跨站 403；从不返回 `Access-Control-Allow-*`；
//! - 命令白名单在 [`super::ipc`]：raw / firmware / NV / 驱动模式 / UAC helper / 依赖安装 /
//!   播放器 / 任意文件读写 / 删除等桌面能力不可远程调用；
//! - 静态资源不含敏感数据（与安装包内前端相同）；不返回服务器绝对路径给未授权请求；
//! - 响应统一 `Cache-Control: no-store`、`nosniff`、`Referrer-Policy: no-referrer`、
//!   `X-Frame-Options: DENY`；兜底页额外带严格 CSP。
//!
//! # 生命周期
//!
//! [`ServerHandle::start`] 绑定端口并启动 accept 线程；每个连接在独立线程处理（最多
//! [`MAX_CONNECTIONS`] 个并发），慢/长命令（如 MakeMKV 驱动器枚举）不会阻塞页面其它请求。
//! [`ServerHandle::stop`] 置停止标志并 join accept 线程；测试全部使用端口 0。

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::BindMode;
use super::assets::{AssetSource, BRIDGE_URL, inject_bridge};
use super::bridge::BRIDGE_JS;
use super::events::{EventBridge, EventQueue};
use super::ipc::{self, DispatchError};
use super::media::{self, AllowedMediaRoots};
use super::page::PANEL_HTML;
use crate::deps::env::ProbeEnv;
use crate::headless_daemon::config as headless_config;
use crate::runtime::{ArchiveHook, ArchiveRestResponse, EngineRuntime};

/// 请求头（含请求行，不含结尾空行）上限。
const MAX_HEADER_BYTES: usize = 8 * 1024;
/// 请求目标（方法后的 URI）上限。
const MAX_TARGET_BYTES: usize = 2 * 1024;
/// 请求头数量上限。
const MAX_HEADER_COUNT: usize = 64;
/// JSON 请求体上限（命令参数都是小对象；1 MiB 足够，且防内存放大）。
const MAX_BODY_BYTES: u64 = 1024 * 1024;
/// 单连接读超时（长命令本身在独立线程执行，读超时只约束客户端发请求）。
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
/// accept 非阻塞轮询间隔（决定 stop 的响应时延上限）。
const ACCEPT_POLL: Duration = Duration::from_millis(15);
/// 同时处理的连接上限（页面会并发发出多个只读请求）。
const MAX_CONNECTIONS: usize = 32;

/// 启动一次 HTTP 服务所需的快照。
///
/// - `archive_hook`：宿主可选 Archive 适配器（`None` = 档案功能未启用，REST 返回 501）；
/// - `runtime`：统一内核运行期（`None` = 纯静态/测试实例，进程类命令返回 503）；
/// - `assets`：应用前端资源来源（生产为编译期内嵌资源；测试可注入临时目录）。
#[derive(Debug, Clone)]
pub(crate) struct ServerConfig {
    /// 访问 token（32 位小写十六进制；启动来自 `webui-settings.json`）。
    pub token: String,
    /// 宿主注入的 Archive 适配器（`None` = 档案盒功能未启用）。
    pub archive_hook: Option<Arc<dyn ArchiveHook>>,
    /// 统一内核运行期（`None` 时只提供静态前端 + `app_info` 等纯内存命令）。
    pub runtime: Option<Arc<EngineRuntime>>,
    /// `serve` / `daemon` 的只读模式，固定于本次监听。
    pub dry_run: bool,
    /// 前端资源来源（`None` 时 `/` 返回兜底诊断页）。
    pub assets: Option<AssetSource>,
    /// 实时事件队列（内核 `EventBus` 由 [`super::events::EventBridge`] 在启动时写入；
    /// 测试可直接 `push` 注入事件）。
    pub events: Arc<EventQueue>,
    /// 监听端口（0 = 由系统分配，测试用）。
    pub port: u16,
    /// 监听范围（local=127.0.0.1；lan/public=0.0.0.0；**不改变鉴权要求**）。
    pub bind_mode: BindMode,
    /// 未绑定运行期时使用的媒体根快照。
    pub media_roots: Arc<AllowedMediaRoots>,
    /// 未绑定运行期时使用的 SMB 根地址（空 = 不提供 `smbPath`）。
    pub smb_base_url: String,
}

/// 运行中的服务句柄（Drop 时自动停止并 join）。
#[derive(Debug)]
pub(crate) struct ServerHandle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    port: u16,
    /// 内核事件订阅（`None` = 无 runtime 的静态/测试实例）；Drop 时自动退订。
    bridge: Option<EventBridge>,
}

impl ServerHandle {
    /// 按 `bind_mode` 绑定端口并启动服务线程（`port=0` 时返回实际端口）。
    ///
    /// 若配置里带 `runtime`（真实应用实例），同时订阅内核 `EventBus` 并写入
    /// `config.events`；订阅随句柄停止/删除自动注销。
    ///
    /// 失败返回稳定错误码字符串：`[WEBUI_BIND_FAILED]`（端口占用/权限）或
    /// `[WEBUI_START_FAILED]`（线程创建失败）。
    pub(crate) fn start(config: ServerConfig) -> Result<Self, String> {
        let bind_ip = config.bind_mode.bind_ip();
        let listener = TcpListener::bind((bind_ip, config.port)).map_err(|error| {
            format!(
                "[WEBUI_BIND_FAILED] 无法监听 {bind_ip}:{}：{error}；端口可能已被占用，请更换端口后重试",
                config.port
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("[WEBUI_BIND_FAILED] 无法读取监听地址：{error}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("[WEBUI_START_FAILED] 无法设置非阻塞监听：{error}"))?;
        // 把实际端口写回配置：媒体交接 URL/外部播放器地址必须指向真实监听端口。
        let mut config = config;
        config.port = port;
        // 在服务线程启动前完成事件订阅：页面打开后第一次轮询即可拿到最新游标。
        let bridge = config.runtime.as_ref().map(|runtime| {
            EventBridge::subscribe(Arc::clone(&runtime.events), Arc::clone(&config.events))
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("blushift-webui".to_string())
            .spawn(move || accept_loop(listener, stop_thread, config))
            .map_err(|error| format!("[WEBUI_START_FAILED] 无法创建 WebUI 服务线程：{error}"))?;
        Ok(Self {
            stop,
            thread: Some(thread),
            port,
            bridge,
        })
    }

    /// 实际监听端口（`port=0` 启动时为系统分配端口）。
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// 停止服务：先退订内核事件，再置停止标志 + join 服务线程（幂等）。
    pub(crate) fn stop(&mut self) {
        // 丢弃订阅桥（其 Drop 会 unlisten）：停止后不再积累事件。
        drop(self.bridge.take());
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// accept 循环（非阻塞轮询；每个连接独立线程，长命令不阻塞其它请求）。
fn accept_loop(listener: TcpListener, stop: Arc<AtomicBool>, config: ServerConfig) {
    let active = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    // 过载：直接关闭连接（页面本身只发有限并发请求）。
                    drop(stream);
                    continue;
                }
                active.fetch_add(1, Ordering::SeqCst);
                let connection_config = config.clone();
                let connection_active = Arc::clone(&active);
                let _ = std::thread::Builder::new()
                    .name("blushift-webui-conn".to_string())
                    .spawn(move || {
                        let _ = handle_connection(stream, &connection_config);
                        connection_active.fetch_sub(1, Ordering::SeqCst);
                    });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL);
            }
            Err(_) => std::thread::sleep(ACCEPT_POLL),
        }
    }
}

/// 处理单个连接：读请求（有界）→ 路由 → 写响应（`Connection: close`）。
fn handle_connection(mut stream: TcpStream, config: &ServerConfig) -> io::Result<()> {
    // Windows Winsock2 下 `TcpListener::set_nonblocking(true)` 会让 `accept()` 返回的
    // 子 socket 继承非阻塞标志（与 Linux 语义不同）。若不先显式切回阻塞模式，下面的
    // `set_read_timeout`/`set_write_timeout` 在 Windows 上无效，任何慢包、分片请求或大响
    // 应/媒体流发送缓冲区满都会立刻返回 `WouldBlock` 并中止连接（curl: (56)）。
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    let result = match read_request(&mut stream)? {
        ReadOutcome::Closed => return Ok(()),
        ReadOutcome::Rejected(response) => write_response(&mut stream, &response),
        ReadOutcome::Request(mut request) => {
            request.loopback_peer = stream.peer_addr().is_ok_and(|addr| addr.ip().is_loopback());
            let response = route(&request, config);
            write_response(&mut stream, &response)
        }
    };
    // 响应可能只写了一部分（客户端提前断开/超时），或请求体在早期 4xx 拒绝后仍未读；
    // 关闭前做一次很短的有界排空，避免 Windows Winsock 因接收缓冲区仍有未读字节而
    // 把正常的 close 变成 TCP RST（curl: (56) Recv failure: Connection was aborted）。
    drain_before_close(&mut stream);
    result
}

/// 关闭前有界排空未读请求字节（最多 4 KiB，单次读超时 50ms）。
///
/// 只在响应写完/写失败后调用；不改变请求解析或响应内容，纯粹是为了让内核能优雅地
/// 完成 FIN 握手，而不是在仍有未读入站数据时发送 RST。
fn drain_before_close(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut drain = [0u8; 4096];
    let mut drained = 0usize;
    while drained < drain.len() {
        match stream.read(&mut drain[drained..]) {
            Ok(0) => break,
            Ok(read) => drained += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // Winsock 在 FIN 后可能报 ConnectionAborted；排空是 best-effort，绝不向调用方传播。
            Err(_) => break,
        }
    }
}

/// 有界读取一个请求（请求头 + 声明长度的请求体）。
enum ReadOutcome {
    /// 完整请求。
    Request(Request),
    /// 读取阶段即可拒绝的请求（超限/格式错误）。
    Rejected(Response),
    /// 对方关闭或超时，无需响应。
    Closed,
}

/// 解析后的请求。
struct Request {
    loopback_peer: bool,
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> io::Result<ReadOutcome> {
    let mut buffer: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = find_header_end(&buffer) {
            break end;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Ok(ReadOutcome::Rejected(request_too_large()));
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(ReadOutcome::Closed),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                return Ok(ReadOutcome::Closed);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    };
    if header_end > MAX_HEADER_BYTES {
        return Ok(ReadOutcome::Rejected(request_too_large()));
    }
    let mut request = match parse_request(&buffer[..header_end]) {
        Ok(request) => request,
        Err(response) => return Ok(ReadOutcome::Rejected(response)),
    };

    // 请求体：先取已缓冲的剩余字节，再按 Content-Length 读满（拒绝多余的“走私”字节）。
    let content_length = match content_length_of(&request.headers) {
        Ok(length) => length,
        Err(response) => return Ok(ReadOutcome::Rejected(response)),
    };
    let body_start = header_end + 4;
    let mut body = buffer[body_start..].to_vec();
    if body.len() as u64 > content_length {
        return Ok(ReadOutcome::Rejected(Response::error(
            400,
            "bad_request",
            "请求体长度与 Content-Length 不一致",
        )));
    }
    while (body.len() as u64) < content_length {
        let remaining = (content_length - body.len() as u64) as usize;
        let mut body_chunk = [0u8; 4096];
        let want = remaining.min(body_chunk.len());
        match stream.read(&mut body_chunk[..want]) {
            Ok(0) => {
                return Ok(ReadOutcome::Rejected(Response::error(
                    400,
                    "bad_request",
                    "请求体未达到 Content-Length 声明长度",
                )));
            }
            Ok(read) => body.extend_from_slice(&body_chunk[..read]),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                return Ok(ReadOutcome::Closed);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    request.body = body;
    Ok(ReadOutcome::Request(request))
}

/// `\r\n\r\n` 在 buffer 中的起始下标（即请求头长度）。
fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_request(head: &[u8]) -> Result<Request, Response> {
    let text = std::str::from_utf8(head)
        .map_err(|_| Response::error(400, "bad_request", "请求头不是合法 UTF-8/ASCII"))?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if method.is_empty() || target.is_empty() || version.is_empty() || parts.next().is_some() {
        return Err(Response::error(400, "bad_request", "请求行格式非法"));
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(Response::error(400, "bad_request", "只支持 HTTP/1.0 / HTTP/1.1"));
    }
    if target.len() > MAX_TARGET_BYTES {
        return Err(request_too_large());
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(Response::error(400, "bad_request", "请求头格式非法"));
        };
        if headers.len() >= MAX_HEADER_COUNT {
            return Err(request_too_large());
        }
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }

    // Host 只做“基本格式”校验；是否只允许回环名由路由层按绑定模式决定。
    let host = header_value(&headers, "host").unwrap_or("");
    if host.is_empty() {
        return Err(Response::error(400, "bad_request", "缺少 Host 请求头"));
    }
    if !host_is_well_formed(host) {
        return Err(Response::error(400, "bad_request", "Host 请求头格式非法"));
    }
    if header_value(&headers, "transfer-encoding").is_some() {
        return Err(Response::error(400, "bad_request", "不支持 Transfer-Encoding"));
    }
    if let Some(length) = header_value(&headers, "content-length") {
        match length.parse::<u64>() {
            Ok(bytes) if bytes > MAX_BODY_BYTES => return Err(request_too_large()),
            Ok(_) => {}
            Err(_) => return Err(Response::error(400, "bad_request", "Content-Length 非法")),
        }
    }

    Ok(Request {
        loopback_peer: false,
        method: method.to_string(),
        target: target.to_string(),
        headers,
        body: Vec::new(),
    })
}

/// 读取并校验 `Content-Length`（缺省 = 0；方法/路径层面是否需要请求体由路由决定）。
fn content_length_of(headers: &[(String, String)]) -> Result<u64, Response> {
    match header_value(headers, "content-length") {
        None => Ok(0),
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| Response::error(400, "bad_request", "Content-Length 非法")),
    }
}

/// 拆分 `Host: <name>[:port]`（支持 `[IPv6]` 与 `[IPv6]:port`）。
fn split_host_port(host: &str) -> (&str, Option<&str>) {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some((inner, tail)) = rest.split_once(']') {
            if tail.is_empty() {
                return (inner, None);
            }
            if let Some(port) = tail.strip_prefix(':') {
                return (inner, Some(port));
            }
        }
        return (host, None);
    }
    match host.rsplit_once(':') {
        Some((name, port))
            if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) =>
        {
            (name, Some(port))
        }
        _ => (host, None),
    }
}

/// Host 基本格式（非空、无空白/控制字符/路径分隔符、端口为合法数字）。
fn host_is_well_formed(host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() || host.len() > 255 {
        return false;
    }
    if host
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '\\' | '@'))
    {
        return false;
    }
    let (name, port) = split_host_port(host);
    if name.is_empty() {
        return false;
    }
    // IPv6 字面量在 Host 头中必须用方括号；未加括号的 `name:port` 结构已在上面按端口解析。
    if name.contains(':') && !host.starts_with('[') {
        return false;
    }
    if let Some(port) = port {
        if port.parse::<u16>().is_err() {
            return false;
        }
    }
    name.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ':'))
}

/// 回环名（local 模式唯一允许的 Host，防 DNS rebinding）。
fn host_is_loopback(host: &str) -> bool {
    let (name, _) = split_host_port(host.trim());
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1"
}

/// 跨站 `Origin` 校验：存在 Origin 时必须与 Host 同源（不给 CORS 放行，也不接受 `null`）。
fn origin_matches_host(origin: &str, host: &str) -> bool {
    let origin = origin.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty() && authority.eq_ignore_ascii_case(host.trim())
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// 提取 `Authorization: Bearer <token>` 中的 token（方案名大小写不敏感）。
fn bearer_token(headers: &[(String, String)]) -> Option<&str> {
    let value = header_value(headers, "authorization")?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() { None } else { Some(token) }
}

/// 定长常量时间比较（token 固定 32 字节；长度差异直接 false，不构成可利用信息）。
fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 路由：先做 Host/Origin 门禁，再按路径分派（未知路径统一 404，不暴露文件系统映射）。
fn route(request: &Request, config: &ServerConfig) -> Response {
    // Host：local 模式只接受回环名（防 DNS rebinding）；lan/public 已在解析层做基本格式校验。
    let host = header_value(&request.headers, "host").unwrap_or("");
    if config.bind_mode == BindMode::Local && !host_is_loopback(host) {
        return Response::error(
            403,
            "forbidden_host",
            "Host 不是本机回环地址：local 模式只允许通过 127.0.0.1 / localhost 访问",
        );
    }
    // Origin：存在时必须与 Host 同源；跨站请求直接 403（且从不返回 CORS 通配头）。
    if let Some(origin) = header_value(&request.headers, "origin")
        && !origin_matches_host(origin, host)
    {
        return Response::error(
            403,
            "forbidden_origin",
            "跨站 Origin 被拒绝：本面板不开放 CORS；请在浏览器地址栏直接打开面板地址",
        );
    }
    let path = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(path, _)| path);
    if !path.starts_with('/') || path.contains("..") || path.contains('\\') {
        return Response::error(404, "not_found", "路径不存在");
    }
    match path {
        BRIDGE_URL => {
            if request.method != "GET" {
                return method_not_allowed("GET");
            }
            Response::javascript(BRIDGE_JS)
        }
        "/api/v1/ipc" => ipc_route(request, config),
        "/api/v1/drives" => rest_drives(request, config),
        "/api/v1/status" => rest_status(request, config),
        "/api/v1/events" => rest_events(request, config),
        "/api/v1/logs" => rest_logs(request, config),
        "/api/v1/headless/settings" => rest_headless_settings(request, config),
        // 外部播放器交接（W2）：票据制 Range 流 + .m3u；流/播放列表用票据鉴权（无 Bearer），
        // 因为本地 mpv/PotPlayer/VLC/Infuse 无法方便地附加自定义请求头。
        "/api/v1/media/ticket" => rest_media_ticket(request, config),
        "/api/v1/media/stream" => rest_media_stream(request, config),
        "/api/v1/media/playlist.m3u" => rest_media_playlist(request, config),
        "/api/v1/rips" => rest_rips(request, config),
        "/api/v1/rips/cancel" => rest_rips_cancel(request, config),
        "/api/v1/health" => {
            if request.method != "GET" {
                return method_not_allowed("GET");
            }
            if let Err(response) = ensure_authorized(request, config) {
                return response;
            }
            Response::json(
                200,
                &HealthResponse {
                    ok: true,
                    version: env!("CARGO_PKG_VERSION"),
                    platform: std::env::consts::OS,
                    mode: "webui",
                },
            )
        }
        "/api/v1/archive" => {
            if request.method != "GET" {
                return method_not_allowed("GET");
            }
            if let Err(response) = ensure_authorized(request, config) {
                return response;
            }
            rest_archive_forward(request, config, "GET", "/api/v1/archive")
        }
        _ if path.starts_with("/api/v1/archive/") => {
            let suffix = &path["/api/v1/archive/".len()..];
            if let Some(id) = suffix.strip_suffix("/cover") {
                return rest_archive_cover(request, config, id);
            }
            if request.method == "POST" {
                return rest_archive_update(request, config, suffix);
            }
            if request.method != "GET" {
                return method_not_allowed("GET, POST");
            }
            if let Err(response) = ensure_authorized(request, config) {
                return response;
            }
            if !is_valid_archive_id(suffix) {
                return Response::error(404, "not_found", "档案 ID 非法或不存在");
            }
            rest_archive_forward(request, config, "GET", path)
        }
        _ if path.starts_with("/api/") => Response::error(404, "not_found", "路径不存在"),
        _ => static_route(request, config, path),
    }
}

// Only loopback connections (including SSH forwarding or a same-host TLS
// proxy) may carry model credentials. Never trust forwarded headers from LAN.
// Origin/Host equality is verified by route() before this check.
fn model_transport(request: &Request) -> bool {
    if !request.loopback_peer {
        return false;
    }
    let host = header_value(&request.headers, "host").unwrap_or("");
    match header_value(&request.headers, "origin") {
        Some(origin) if origin.starts_with("https://") => true,
        _ => host_is_loopback(host),
    }
}

/// Authenticated JSON IPC with transport and capability checks.
fn ipc_route(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "POST" {
        return method_not_allowed("POST");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Err(response) = ensure_json_content_type(request) {
        return response;
    }
    if let Err(response) = ensure_confirm_header(request) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let envelope: IpcEnvelope = match serde_json::from_value(body) {
        Ok(envelope) => envelope,
        Err(_) => {
            return Response::error(
                400,
                "invalid_json",
                "请求体必须是合法 JSON 对象：{ \"cmd\": \"...\", \"args\": { ... } }",
            );
        }
    };
    if envelope.cmd.trim().is_empty() || envelope.cmd.len() > 64 {
        return Response::error(400, "invalid_json", "cmd 不能为空且长度必须 ≤64");
    }
    let ai_session = model_transport(request).then_some(config.token.as_str());
    match ipc_result(ipc::dispatch_for_run(
        config.runtime.as_ref(),
        envelope.cmd.trim(),
        &envelope.args,
        config.dry_run,
        ai_session,
    )) {
        Ok(data) => ok_json(data),
        Err(response) => response,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// REST 别名（给 NAS 脚本/自动化用；与 IPC 共用同一命令白名单和鉴权/门禁）
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/v1/drives`：交给 `disc_list_drives`（只读枚举）。
fn rest_drives(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "GET" {
        return method_not_allowed("GET");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Some(response) = require_runtime(config) {
        return response;
    }
    match dispatch_value(config, "disc_list_drives", &serde_json::json!({})) {
        Ok(data) => ok_json(data),
        Err(response) => response,
    }
}

/// `GET /api/v1/status`：MKV 抓取 / CD 抓轨 / 整盘备份 / 标题探测的现状快照。
fn rest_status(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "GET" {
        return method_not_allowed("GET");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Some(response) = require_runtime(config) {
        return response;
    }
    let mut data = serde_json::Map::new();
    for (key, command) in [
        ("makemkvRip", "makemkv_rip_status"),
        ("cdJob", "cd_job_status"),
        ("backup", "makemkv_backup_status"),
        ("discProbe", "disc_probe_status"),
    ] {
        match dispatch_value(config, command, &serde_json::json!({})) {
            Ok(value) => {
                data.insert(key.to_string(), value);
            }
            Err(response) => return response,
        }
    }
    ok_json(Value::Object(data))
}

/// `GET /api/v1/events?after=<seq>`：浏览器桥轮询实时事件（内核事件白名单）。
///
/// - 鉴权：Bearer token（与其它 API 相同；未授权 401，不返回任何事件/游标）；
/// - 省略 `after`：只返回当前最新游标（“从现在开始订阅”，不回放页面打开前的历史）；
/// - `after=<seq>`：返回 `seq > after` 的记录，最多 100 条，`more=true` 表示仍有积压；
/// - 无事件不是错误：始终 200 + 空 `events` 数组（1s 短轮询）；`gap=true` 表示游标之后
///   已有记录被有界队列淘汰，客户端应直接跳到 `latestSeq`。
fn rest_events(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "GET" {
        return method_not_allowed("GET");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    let query = request
        .target
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("");
    let mut after: Option<u64> = None;
    for (key, value) in query_pairs(query) {
        if key != "after" {
            continue;
        }
        match value.trim().parse::<u64>() {
            Ok(seq) => after = Some(seq),
            Err(_) => {
                return Response::error(
                    400,
                    "invalid_arguments",
                    "after 必须是事件序号（非负整数；省略则只返回最新游标）",
                );
            }
        }
    }
    let batch = config.events.snapshot(after);
    match serde_json::to_value(&batch) {
        Ok(data) => ok_json(data),
        Err(_) => Response::error(500, "serialize_failed", "事件批次序列化失败"),
    }
}

/// `GET /api/v1/logs?limit=&level=&query=`：只读日志尾部（复用 `logs_tail`）。
fn rest_logs(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "GET" {
        return method_not_allowed("GET");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    let query = request
        .target
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("");
    let mut args = serde_json::Map::new();
    for (key, value) in query_pairs(query) {
        match key.as_str() {
            "limit" => match value.parse::<usize>() {
                Ok(limit) => {
                    args.insert("limit".to_string(), serde_json::json!(limit));
                }
                Err(_) => {
                    return Response::error(400, "invalid_arguments", "limit 必须是正整数");
                }
            },
            "level" => {
                args.insert("level".to_string(), serde_json::json!(value));
            }
            "query" => {
                args.insert("query".to_string(), serde_json::json!(value));
            }
            _ => {}
        }
    }
    match dispatch_value(config, "logs_tail", &Value::Object(args)) {
        Ok(data) => ok_json(data),
        Err(response) => response,
    }
}

/// `POST /api/v1/media/ticket`：Bearer + JSON `{ path }` → 铸票 + 外部播放器地址。
///
/// 只接受允许媒体根内的服务器本机绝对路径；根外/非白名单扩展名 403，路径非法 400。
fn rest_media_ticket(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "POST" {
        return method_not_allowed("POST");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Err(response) = ensure_json_content_type(request) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(path) = body.get("path").and_then(Value::as_str) else {
        return Response::error(
            400,
            "invalid_json",
            "请求体必须是 { \"path\": \"服务器本机绝对媒体路径\" }",
        );
    };
    let env = ProbeEnv::from_process();
    let roots = rest_media_roots(config, &env);
    match media::handoff_for_path(
        &roots,
        path,
        &request_base_url(request, config),
        &rest_smb_base_url(config, &env),
    ) {
        Ok(dto) => Response::json(200, &dto),
        Err(error) => media_error_response(&error),
    }
}

/// `GET /api/v1/media/stream?ticket=<hex>`：128 位单文件票据鉴权的 Range 流。
///
/// - 无 `Range` → `200 OK` + `Accept-Ranges: bytes` + 完整文件；
/// - `Range: bytes=start-end` → `206 Partial Content` + `Content-Range`；
/// - 非法/超界 → `416 Range Not Satisfiable`（仍带 `Accept-Ranges`）。
fn rest_media_stream(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "GET" {
        return method_not_allowed("GET");
    }
    let Some(ticket) = query_param(&request.target, "ticket") else {
        return Response::error(
            401,
            "media_ticket_required",
            "缺少 ticket 查询参数：请先用 POST /api/v1/media/ticket 铸票",
        );
    };
    let roots = rest_media_roots(config, &ProbeEnv::from_process());
    match media::resolve_stream_target(&roots, &ticket) {
        Ok((_, path)) => media_stream_response(&path, header_value(&request.headers, "range")),
        Err(error) => media_error_response(&error),
    }
}

/// `GET /api/v1/media/playlist.m3u?ticket=<hex>`：`#EXTM3U` + 同目录字幕轨道。
fn rest_media_playlist(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "GET" {
        return method_not_allowed("GET");
    }
    let Some(ticket) = query_param(&request.target, "ticket") else {
        return Response::error(
            401,
            "media_ticket_required",
            "缺少 ticket 查询参数：请先用 POST /api/v1/media/ticket 铸票",
        );
    };
    let roots = rest_media_roots(config, &ProbeEnv::from_process());
    match media::playlist_for_ticket(&roots, &ticket, &request_base_url(request, config)) {
        Ok((file_name, playlist)) => {
            let safe_name = content_disposition_name(&file_name);
            Response::asset(playlist.into_bytes(), "audio/x-mpegurl; charset=utf-8").with_header(
                "Content-Disposition",
                &format!("attachment; filename=\"{safe_name}.m3u\""),
            )
        }
        Err(error) => media_error_response(&error),
    }
}

/// 铸票和兑现票据都基于当前设置，仍复用已注册及任务产出目录。
fn rest_media_roots(config: &ServerConfig, env: &ProbeEnv) -> Vec<PathBuf> {
    let Some(runtime) = config.runtime.as_ref() else {
        return media::server_allowed_roots(&config.media_roots, None);
    };
    let roots = AllowedMediaRoots::new();
    // 与 IPC / 桌面共用同一个容错加载器（旧字段迁移、坏字段回退 warning），保证设置热更新
    // 后两条媒体白名单口径一致；`AllowedMediaRoots::register` 仍会拒绝文件系统根目录。
    let loaded = headless_config::read_settings(env);
    roots.register(loaded.settings.output_dir.trim());
    media::server_allowed_roots(&roots, Some(runtime))
}

fn rest_smb_base_url(config: &ServerConfig, env: &ProbeEnv) -> String {
    let base = if config.runtime.is_some() {
        // 设置写入使用原子替换。交接只读 SMB 映射，保留监听时的鉴权 token。
        std::fs::read(super::settings_path(env))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<super::WebUiSettings>(&bytes).ok())
            .map(|settings| media::validated_smb_base(&settings))
            .unwrap_or_default()
    } else {
        config.smb_base_url.clone()
    };
    // 播放器交接地址可以被复制或记录，只提供不含凭据的 SMB 路径。
    let authority = base.strip_prefix("smb://").unwrap_or("").split('/').next();
    if base.contains(['?', '#'])
        || authority.is_some_and(|host| host.contains('@') || host.contains("%40"))
    {
        return String::new();
    }
    base
}

/// 请求 Host → 同源基地址（Host 已在路由层校验；异常时回退本机监听端口）。
fn request_base_url(request: &Request, config: &ServerConfig) -> String {
    let host = header_value(&request.headers, "host").unwrap_or("");
    if host_is_well_formed(host) {
        format!("http://{host}")
    } else {
        format!("http://127.0.0.1:{}", config.port)
    }
}

/// 查询参数（首个同名参数；percent 解码后返回）。
fn query_param(target: &str, name: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    query_pairs(query)
        .into_iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

/// 媒体票据/路径错误 → HTTP 状态（根外/扩展名 403，票据 404，其它 400）。
fn media_error_response(error: &str) -> Response {
    let (code, message) = split_error_code(error);
    let status = if error.contains("MEDIA_ACCESS_OUTSIDE_ROOT")
        || error.contains("MEDIA_ACCESS_EXTENSION")
    {
        403
    } else if error.contains("WEBUI_MEDIA_TICKET_INVALID") {
        404
    } else {
        400
    };
    Response::error(status, &code, &message)
}

/// 构造完整/Range 媒体响应（文件不存在/不可读 → 404）。
fn media_stream_response(path: &std::path::Path, range_header: Option<&str>) -> Response {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => {
            return Response::error(
                404,
                "media_not_found",
                "媒体文件不存在或不是普通文件（可能在铸票后被移动/删除）",
            );
        }
    };
    let total = metadata.len();
    let content_type = media::content_type_for(path);
    match range_header {
        None => Response::media_file(200, content_type, path.to_path_buf(), 0, total)
            .with_header("Accept-Ranges", "bytes"),
        Some(raw) => match media::parse_range_header(raw, total) {
            Ok((start, end)) => {
                let length = end.saturating_sub(start).saturating_add(1);
                Response::media_file(206, content_type, path.to_path_buf(), start, length)
                    .with_header("Accept-Ranges", "bytes")
                    .with_header("Content-Range", &format!("bytes {start}-{end}/{total}"))
            }
            Err(()) => Response::error(
                416,
                "range_not_satisfiable",
                "Range 请求无效或超出文件范围（仅支持单区间 bytes=start-end）",
            )
            .with_header("Accept-Ranges", "bytes")
            .with_header("Content-Range", &format!("bytes */{total}")),
        },
    }
}

/// `Content-Disposition` 文件名净化：去掉引号/反斜杠/控制字符（防响应头注入）。
fn content_disposition_name(file_name: &str) -> String {
    let stem = file_name
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(file_name);
    let cleaned: String = stem
        .chars()
        .map(|character| {
            if character.is_control() || character == '"' || character == '\\' || character == '/'
            {
                '_'
            } else {
                character
            }
        })
        .collect();
    if cleaned.is_empty() {
        "blushift-media".to_string()
    } else {
        cleaned
    }
}

/// PUT（兼容 POST）以 GET 返回的完整 `data.settings` 对象替换设置。
///
/// 完整性校验与旧字段迁移由 [`super::ipc`] 的 `headless_settings_set` 统一执行（IPC 与
/// REST 共用同一契约），避免缺字段时把其它设置静默重置为默认值。
fn rest_headless_settings(request: &Request, config: &ServerConfig) -> Response {
    match request.method.as_str() {
        "GET" => {
            if let Err(response) = ensure_authorized(request, config) {
                return response;
            }
            if let Some(response) = require_runtime(config) {
                return response;
            }
            match dispatch_value(config, "headless_settings_get", &serde_json::json!({})) {
                Ok(data) => ok_json(data),
                Err(response) => response,
            }
        }
        "PUT" | "POST" => {
            if let Err(response) = ensure_authorized(request, config) {
                return response;
            }
            if let Err(response) = ensure_json_content_type(request) {
                return response;
            }
            if let Err(response) = ensure_confirm_header(request) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            if config.dry_run {
                return dry_run_response();
            }
            match dispatch_value(
                config,
                "headless_settings_set",
                &serde_json::json!({ "settings": body }),
            ) {
                Ok(data) => ok_json(data),
                Err(response) => response,
            }
        }
        _ => method_not_allowed("GET, PUT, POST"),
    }
}

/// `POST /api/v1/rips`：`{ mode: "mkv" | "backup", request: {...} }`。
fn rest_rips(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "POST" {
        return method_not_allowed("POST");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Err(response) = ensure_json_content_type(request) {
        return response;
    }
    if let Err(response) = ensure_confirm_header(request) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let mode = body
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("mkv")
        .trim()
        .to_ascii_lowercase();
    let command = match mode.as_str() {
        "" | "mkv" | "rip" => "makemkv_rip_start",
        "backup" | "bdmv" => "makemkv_backup_start",
        _ => {
            return Response::error(
                400,
                "invalid_mode",
                "mode 只接受 mkv（默认）或 backup；BDMV 备份需传 destination/decrypt 等字段",
            );
        }
    };
    let request_body = body.get("request").cloned().unwrap_or(Value::Null);
    match dispatch_value(config, command, &serde_json::json!({ "request": request_body })) {
        Ok(data) => ok_json(data),
        Err(response) => response,
    }
}

/// `POST /api/v1/rips/cancel`：`{ kind?: "mkv"|"backup"|"cd", jobId?, drive? }`。
fn rest_rips_cancel(request: &Request, config: &ServerConfig) -> Response {
    if request.method != "POST" {
        return method_not_allowed("POST");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Err(response) = ensure_json_content_type(request) {
        return response;
    }
    if let Err(response) = ensure_confirm_header(request) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("mkv")
        .trim()
        .to_ascii_lowercase();
    let (command, args) = match kind.as_str() {
        "" | "mkv" | "rip" => (
            "makemkv_rip_cancel",
            serde_json::json!({
                "jobId": body.get("jobId").cloned().unwrap_or(Value::Null),
                "drive": body.get("drive").cloned().unwrap_or(Value::Null),
            }),
        ),
        "backup" | "bdmv" => (
            "makemkv_backup_cancel",
            serde_json::json!({
                "jobId": body.get("jobId").cloned().unwrap_or(Value::Null),
            }),
        ),
        "cd" | "cdrip" => (
            "cd_rip_cancel",
            serde_json::json!({
                "jobId": body.get("jobId").cloned().unwrap_or(Value::Null),
                "drive": body.get("drive").cloned().unwrap_or(Value::Null),
            }),
        ),
        _ => {
            return Response::error(
                400,
                "invalid_kind",
                "kind 只接受 mkv（默认）/ backup / cd",
            );
        }
    };
    match dispatch_value(config, command, &args) {
        Ok(data) => ok_json(data),
        Err(response) => response,
    }
}

/// `POST /api/v1/archive/:id`：编辑标题/侧脊/备注/标签（转发宿主 Archive hook）。
fn rest_archive_update(request: &Request, config: &ServerConfig, id: &str) -> Response {
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Err(response) = ensure_json_content_type(request) {
        return response;
    }
    if let Err(response) = ensure_confirm_header(request) {
        return response;
    }
    if !is_valid_archive_id(id) {
        return Response::error(404, "not_found", "档案 ID 非法或不存在");
    }
    let path = format!("/api/v1/archive/{id}");
    rest_archive_forward(request, config, "POST", &path)
}

/// `POST /api/v1/archive/:id/cover`：`{ sourcePath: "服务器本机绝对路径" }`（转发宿主 hook）。
fn rest_archive_cover(request: &Request, config: &ServerConfig, id: &str) -> Response {
    if request.method != "POST" {
        return method_not_allowed("POST");
    }
    if let Err(response) = ensure_authorized(request, config) {
        return response;
    }
    if let Err(response) = ensure_json_content_type(request) {
        return response;
    }
    if let Err(response) = ensure_confirm_header(request) {
        return response;
    }
    if !is_valid_archive_id(id) {
        return Response::error(404, "not_found", "档案 ID 非法或不存在");
    }
    let path = format!("/api/v1/archive/{id}/cover");
    rest_archive_forward(request, config, "POST", &path)
}

/// 把已通过鉴权/门禁/ID 校验的 Archive REST 请求转发给宿主 hook。
///
/// - hook 缺失：501 `archive_disabled`（稳定 JSON，前端可据此隐藏档案入口）；
/// - hook 返回 `None`：404（该宿主未实现此路由）；
/// - hook 返回响应：状态码/Content-Type/body 原样映射，安全响应头由 [`write_response`] 统一附加。
fn rest_archive_forward(
    request: &Request,
    config: &ServerConfig,
    method: &str,
    path: &str,
) -> Response {
    if config.dry_run && method != "GET" {
        return dry_run_response();
    }
    let Some(hook) = config.archive_hook.as_ref() else {
        return archive_disabled_response();
    };
    let query = request
        .target
        .split_once('?')
        .map(|(_, query)| query)
        .filter(|query| !query.is_empty());
    match hook.handle_rest(method, path, query, &request.body) {
        Some(response) => archive_rest_response(response),
        None => Response::error(404, "not_found", "档案接口不支持该请求"),
    }
}

/// 未注入 Archive hook 时的稳定响应（501 Not Implemented + 固定错误码/文案）。
fn archive_disabled_response() -> Response {
    Response::error(501, "archive_disabled", "档案盒功能未启用")
}

/// 宿主 Archive REST 响应 → HTTP 响应（安全头由 `write_response` 统一附加）。
fn archive_rest_response(response: ArchiveRestResponse) -> Response {
    Response {
        status: response.status,
        reason: reason_for(response.status),
        content_type: normalize_content_type(&response.content_type),
        body: response.body,
        file: None,
        extra_headers: Vec::new(),
        strict_csp: false,
    }
}

// ── 门禁/响应小工具（IPC 与 REST 共用）──────────────────────────────────────

fn require_runtime(config: &ServerConfig) -> Option<Response> {
    config.runtime.is_none().then(|| {
        Response::error(
            503,
            "webui_local_only",
            "当前 WebUI 实例没有绑定应用后端（静态预览/测试），进程类命令不可用",
        )
    })
}

fn ensure_json_content_type(request: &Request) -> Result<(), Response> {
    let content_type = header_value(&request.headers, "content-type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    if content_type.eq_ignore_ascii_case("application/json") {
        Ok(())
    } else {
        Err(Response::error(
            415,
            "unsupported_media_type",
            "命令接口只接受 Content-Type: application/json",
        ))
    }
}

/// 校验 `X-Blushift-Confirm` 传输门禁（**不是**业务二次确认）。
///
/// 该头由浏览器桥对**所有** `POST /api/v1/ipc`（含只读命令）统一携带，REST 写接口也复用
/// 同一门禁：它的作用是让请求变成非简单请求、触发 CORS 预检，从而阻断跨站表单/`no-cors`
/// 写入；能力快照的 `confirmRequired` 只描述写命令是否需要页面业务确认，不能用来跳过本门禁。
///
/// 值只接受文档约定的字面量 `true`（不再接受 `1`）；缺失或其它值一律 428。
fn ensure_confirm_header(request: &Request) -> Result<(), Response> {
    // HTTP 头名在解析层已统一小写；值已 trim。
    if header_value(&request.headers, "x-blushift-confirm") == Some("true") {
        Ok(())
    } else {
        Err(Response::error(
            428,
            "confirm_required",
            "缺少 X-Blushift-Confirm: true：WebUI 的所有 IPC POST（含只读命令）与写接口都必须\
             携带该传输门禁头（仅接受 true），用于强制非简单请求并阻断跨站表单/CSRF；它\
             不是业务二次确认，只读操作也不会因此弹窗",
        ))
    }
}

fn json_body(request: &Request) -> Result<Value, Response> {
    if request.body.is_empty() {
        return Err(Response::error(400, "invalid_json", "请求体不能为空"));
    }
    serde_json::from_slice(&request.body)
        .map_err(|_| Response::error(400, "invalid_json", "请求体必须是合法 JSON"))
}

fn dry_run_response() -> Response {
    Response::error(403, "dry_run_read_only", super::DRY_RUN_WRITE_REASON)
}

fn dispatch_value(
    config: &ServerConfig,
    command: &str,
    args: &Value,
) -> Result<Value, Response> {
    ipc_result(ipc::dispatch_for_run(
        config.runtime.as_ref(),
        command,
        args,
        config.dry_run,
        None,
    ))
}

fn ipc_result(result: Result<Value, DispatchError>) -> Result<Value, Response> {
    result.map_err(|error| match error {
        DispatchError::UnknownCommand => Response::error(
            403,
            "command_not_allowed",
            "该命令未对 WebUI 开放：raw / firmware / NV / 驱动模式 / UAC helper / 依赖安装 / 播放器 / 任意文件读写等桌面能力不可远程调用",
        ),
        DispatchError::DryRun => dry_run_response(),
        DispatchError::Unavailable => Response::error(
            503,
            "webui_local_only",
            "当前 WebUI 实例没有绑定应用后端（静态预览/测试），进程类命令不可用",
        ),
        DispatchError::InvalidArguments(message) => {
            Response::error(400, "invalid_arguments", &message)
        }
        DispatchError::InvalidPath(message) => Response::error(400, "invalid_path", &message),
        DispatchError::Rejected(message) => {
            let (code, text) = split_error_code(&message);
            Response::json(
                200,
                &serde_json::json!({
                    "ok": false,
                    "error": { "code": code, "message": text },
                }),
            )
        }
    })
}

fn ok_json(data: Value) -> Response {
    Response::json(200, &serde_json::json!({ "ok": true, "data": data }))
}

/// 解析 `a=1&b=2`（只做简单的 `%XX` 解码；用于日志查询参数）。
fn query_pairs(query: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        pairs.push((percent_decode(key), percent_decode(value)));
    }
    pairs
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                output.push(((high << 4) | low) as u8);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// 拆分既有命令的 `[CODE] 中文说明` 错误串（无稳定码时兜底 `command_failed`）。
fn split_error_code(message: &str) -> (String, String) {
    let trimmed = message.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(index) = rest.find(']') {
            let code = rest[..index].trim().to_string();
            let text = rest[index + 1..].trim().to_string();
            if !code.is_empty() {
                return (
                    code.to_ascii_lowercase(),
                    if text.is_empty() {
                        trimmed.to_string()
                    } else {
                        text
                    },
                );
            }
        }
    }
    ("command_failed".to_string(), trimmed.to_string())
}

/// 静态资源 / 应用 shell 路由（仅 GET；无扩展名路径回退 `index.html`，支持深链）。
fn static_route(request: &Request, config: &ServerConfig, path: &str) -> Response {
    if request.method != "GET" {
        return method_not_allowed("GET");
    }
    if path == "/" || path == "/index.html" {
        return app_shell(config);
    }
    if let Some(assets) = &config.assets {
        if accepts_gzip(&request.headers)
            && let Some((bytes, mime)) = assets.gzip(path)
        {
            return Response::asset(bytes.to_vec(), mime)
                .with_header("Content-Encoding", "gzip")
                .with_header("Vary", "Accept-Encoding");
        }
        if let Some((bytes, mime)) = assets.get(path) {
            return Response::asset(bytes, &mime).with_header("Vary", "Accept-Encoding");
        }
    }
    // SPA 回退：没有文件扩展名的路径视为应用内深链，返回 shell；带扩展名的按 404。
    if !has_file_extension(path) {
        return app_shell(config);
    }
    Response::error(404, "not_found", "静态资源不存在")
}

/// 应用 shell：注入浏览器桥；资源缺失时返回兜底诊断页。
fn app_shell(config: &ServerConfig) -> Response {
    match config
        .assets
        .as_ref()
        .and_then(AssetSource::index_html)
    {
        Some(html) => Response::app_html(inject_bridge(&html)),
        None => Response::fallback_html(PANEL_HTML),
    }
}

// Prefer gzip when the client advertises it. Explicit exclusions override
// wildcards, including when the client sends multiple Accept-Encoding lines.
fn accepts_gzip(headers: &[(String, String)]) -> bool {
    let mut gzip = None;
    let mut wildcard = None;
    let mut identity = 0.0_f32;
    for item in headers
        .iter()
        .filter(|(name, _)| name == "accept-encoding")
        .flat_map(|(_, value)| value.split(','))
    {
        let (coding, weight) = item.split_once(';').map_or((item, 1.0), |(name, param)| {
            let q = param
                .split_once('=')
                .filter(|(k, _)| k.trim().eq_ignore_ascii_case("q"))
                .and_then(|(_, v)| v.trim().parse::<f32>().ok())
                .filter(|value| (0.0..=1.0).contains(value))
                .unwrap_or(0.0);
            (name, q)
        });
        match coding.trim().to_ascii_lowercase().as_str() {
            "gzip" | "x-gzip" => gzip = Some(weight.min(gzip.unwrap_or(1.0))),
            "*" => wildcard = Some(weight.min(wildcard.unwrap_or(1.0))),
            "identity" => identity = weight,
            _ => {}
        }
    }
    gzip.or(wildcard).is_some_and(|q| q > 0.0 && q >= identity)
}

fn has_file_extension(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .map(|name| name.rsplit_once('.').is_some_and(|(_, extension)| !extension.is_empty()))
        .unwrap_or(false)
}

fn ensure_authorized(request: &Request, config: &ServerConfig) -> Result<(), Response> {
    match bearer_token(&request.headers) {
        Some(token) if constant_time_eq(token, &config.token) => Ok(()),
        _ => Err(Response::error(
            401,
            "unauthorized",
            "需要有效的 Bearer token：请从 Blushift「高级 → WebUI」设置卡复制访问 token",
        )
        .with_header("WWW-Authenticate", "Bearer realm=\"Blushift WebUI\"")),
    }
}

/// 档案 ID 白名单（字母/数字/`-`/`_`，≤128）。
fn is_valid_archive_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

// ─────────────────────────────────────────────────────────────────────────────
// 响应 DTO（最小摘要：不暴露本机绝对路径/封面二进制/产物清单）
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    ok: bool,
    version: &'static str,
    platform: &'static str,
    mode: &'static str,
}

// ─────────────────────────────────────────────────────────────────────────────
// 响应写出
// ─────────────────────────────────────────────────────────────────────────────

/// IPC 请求体（`{cmd, args}`）。
#[derive(Debug, Deserialize)]
struct IpcEnvelope {
    cmd: String,
    #[serde(default)]
    args: Value,
}

struct Response {
    status: u16,
    reason: &'static str,
    content_type: String,
    body: Vec<u8>,
    /// 大文件流（与 `body` 互斥；`Some` 时 `Content-Length` 取 `length`）。
    file: Option<FileBody>,
    extra_headers: Vec<(String, String)>,
    strict_csp: bool,
}

/// 已打开文件的字节区间（闭区间语义在构造时已换算为 offset + length）。
struct FileBody {
    path: std::path::PathBuf,
    offset: u64,
    length: u64,
}

impl Response {
    /// 应用 shell（CSP 由页面自带 `<meta http-equiv="Content-Security-Policy">` 约束；
    /// 本服务不再追加更严格的 header CSP，否则会拦掉应用自己的同源脚本/样式/封面）。
    fn app_html(html: String) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/html; charset=utf-8".to_string(),
            body: html.into_bytes(),
            file: None,
            extra_headers: Vec::new(),
            strict_csp: false,
        }
    }

    /// 兜底诊断页（无脚本；追加严格 CSP）。
    fn fallback_html(html: &'static str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/html; charset=utf-8".to_string(),
            body: html.as_bytes().to_vec(),
            file: None,
            extra_headers: Vec::new(),
            strict_csp: true,
        }
    }

    fn javascript(script: &'static str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/javascript; charset=utf-8".to_string(),
            body: script.as_bytes().to_vec(),
            file: None,
            extra_headers: Vec::new(),
            strict_csp: false,
        }
    }

    fn asset(bytes: Vec<u8>, mime: &str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: normalize_content_type(mime),
            body: bytes,
            file: None,
            extra_headers: Vec::new(),
            strict_csp: false,
        }
    }

    fn json(status: u16, value: &impl Serialize) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| {
            br#"{"ok":false,"error":{"code":"serialize_failed","message":"response serialization failed"}}"#
                .to_vec()
        });
        Self {
            status,
            reason: reason_for(status),
            content_type: "application/json; charset=utf-8".to_string(),
            body,
            file: None,
            extra_headers: Vec::new(),
            strict_csp: false,
        }
    }

    fn error(status: u16, code: &str, message: &str) -> Self {
        Self::json(
            status,
            &serde_json::json!({
                "ok": false,
                "error": { "code": code, "message": message },
            }),
        )
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.extra_headers.push((name.to_string(), value.to_string()));
        self
    }

    /// 媒体文件（完整 200 或 Range 206）；文件在写响应时按 64 KiB 分块读取。
    fn media_file(
        status: u16,
        content_type: &str,
        path: std::path::PathBuf,
        offset: u64,
        length: u64,
    ) -> Self {
        Self {
            status,
            reason: reason_for(status),
            content_type: content_type.to_string(),
            body: Vec::new(),
            file: Some(FileBody {
                path,
                offset,
                length,
            }),
            extra_headers: Vec::new(),
            strict_csp: false,
        }
    }
}

/// 给文本类 MIME 补 `charset=utf-8`（内嵌资源/MIME 由构建期生成）。
fn normalize_content_type(mime: &str) -> String {
    let mime = mime.trim();
    let mime = if mime.is_empty() { "application/octet-stream" } else { mime };
    if mime.contains("charset") {
        return mime.to_string();
    }
    if mime.starts_with("text/")
        || mime == "application/javascript"
        || mime == "application/json"
        || mime == "image/svg+xml"
    {
        return format!("{mime}; charset=utf-8");
    }
    mime.to_string()
}

fn request_too_large() -> Response {
    Response::error(
        413,
        "request_too_large",
        "请求超过 WebUI 的限制（请求头 ≤8 KiB、URL ≤2 KiB、请求体 ≤1 MiB）",
    )
}

fn method_not_allowed(allow: &str) -> Response {
    Response::error(405, "method_not_allowed", "该路径不支持此 HTTP 方法").with_header("Allow", allow)
}

fn reason_for(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        422 => "Unprocessable Entity",
        428 => "Precondition Required",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn write_response(stream: &mut TcpStream, response: &Response) -> io::Result<()> {
    let content_length = response
        .file
        .as_ref()
        .map_or(response.body.len() as u64, |file| file.length);
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {content_length}\r\nConnection: close\r\n\
         Cache-Control: no-store\r\nPragma: no-cache\r\nX-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\n",
        response.status,
        response.reason,
        response.content_type,
    );
    if response.strict_csp {
        head.push_str(
            "Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; \
             style-src 'unsafe-inline'; img-src 'none'; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'\r\n",
        );
    }
    for (name, value) in &response.extra_headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    match &response.file {
        Some(file) => write_file_slice(stream, file)?,
        None => stream.write_all(&response.body)?,
    }
    stream.flush()?;
    // 发送 FIN（半关闭写端），让内核把已缓冲的响应字节完整交给客户端；若直接 drop
    // TcpStream，Windows 可能在仍有未读入站数据时发送 RST，导致 curl (56)。
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

/// 64 KiB 分块写文件区间（有界内存；大 MKV 也不会整体读入内存）。
fn write_file_slice(stream: &mut TcpStream, file: &FileBody) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};

    let mut handle = std::fs::File::open(&file.path)?;
    if file.offset > 0 {
        handle.seek(SeekFrom::Start(file.offset))?;
    }
    let mut remaining = file.length;
    let mut buffer = vec![0u8; media::MEDIA_STREAM_CHUNK_BYTES];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let read = handle.read(&mut buffer[..want])?;
        if read == 0 {
            // 文件在发送途中被截断：只能提前关闭（Content-Length 已写出，无法回滚）。
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "media file truncated while streaming",
            ));
        }
        stream.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（127.0.0.1:0 临时实例 + 临时前端资源 + 测试用 Archive hook；不联网、不打开浏览器）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;
    use crate::headless_daemon::config::HeadlessSettings;
    use crate::webui::WebUiSettings;
    use serde_json::json;
    use std::net::{Shutdown, SocketAddr};
    use std::path::Path;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const APP_MARKER: &str = "APP-SHELL-BLUSHIFT";
    const HEADLESS_SETTINGS: &str = "/api/v1/headless/settings";
    const MEDIA_TICKET: &str = "/api/v1/media/ticket";

    /// 测试用服务器本机绝对路径（Windows/Linux 都能通过 `is_absolute`）。
    fn test_abs_path(relative: &str) -> String {
        #[cfg(windows)]
        {
            if relative.is_empty() {
                r"D:\Rips".to_string()
            } else {
                format!(r"D:\Rips\{relative}")
            }
        }
        #[cfg(not(windows))]
        {
            if relative.is_empty() {
                "/mnt/rips".to_string()
            } else {
                format!("/mnt/rips/{relative}")
            }
        }
    }

    /// 进程级配置路径覆盖只在执行单个用例的子进程中生效。
    fn with_offline_settings(test: &str, run: impl FnOnce(&Path, &ProbeEnv)) {
        const FIXTURE_ROOT: &str = "BLUSHIFT_HTTP_TEST_FIXTURE_ROOT";
        if let Some(root) = std::env::var_os(FIXTURE_ROOT) {
            let root = Path::new(&root);
            let env = ProbeEnv::from_process();
            assert_eq!(
                env.blushift_root(),
                Some(root.join("local").join("Blushift"))
            );
            run(root, &env);
            return;
        }
        let root = TempDir::new("webui-offline-settings");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", &format!("webui::http::tests::{test}")])
            .env(FIXTURE_ROOT, root.path())
            .env("LOCALAPPDATA", root.path().join("local"))
            .env("XDG_DATA_HOME", root.path().join("local"))
            .output()
            .expect("run isolated test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn offline_explicit_config(root: &Path, settings: Value) -> PathBuf {
        let path = root.join("custom-headless.json");
        std::fs::write(&path, settings.to_string()).expect("write explicit config");
        headless_config::set_settings_path_override(Some(path.clone()));
        path
    }

    fn offline_server_config(env: &ProbeEnv, settings: &WebUiSettings) -> ServerConfig {
        crate::webui::save_settings_locked(&crate::webui::settings_path(env), settings)
            .expect("write WebUI fixture");
        // 与 --no-daemon 一样，提供运行期而无自动抓取 watcher。
        ServerConfig {
            token: settings.token.clone(),
            archive_hook: None,
            runtime: Some(EngineRuntime::new()),
            dry_run: false,
            assets: None,
            events: Arc::new(EventQueue::new()),
            port: settings.port,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(media::server_media_roots(env)),
            smb_base_url: media::validated_smb_base(settings),
        }
    }

    fn offline_request(method: &str, target: &str, body: Value) -> Request {
        Request {
            loopback_peer: true,
            method: method.into(),
            target: target.into(),
            headers: vec![
                ("host".into(), "127.0.0.1:17890".into()),
                ("authorization".into(), format!("Bearer {TOKEN}")),
                ("content-type".into(), "application/json".into()),
                ("x-blushift-confirm".into(), "true".into()),
            ],
            body: serde_json::to_vec(&body).expect("encode request"),
        }
    }

    fn offline_response(response: Response, status: u16) -> Value {
        let body: Value = serde_json::from_slice(&response.body).expect("decode response");
        assert_eq!(response.status, status, "{body}");
        body
    }

    #[test]
    fn webui_ai_transport() {
        with_offline_settings("webui_ai_transport", |_, env| {
            let settings = serde_json::from_value(json!({"token": TOKEN})).unwrap();
            let mut config = offline_server_config(env, &settings);
            config.bind_mode = BindMode::Lan;
            let mut req =
                offline_request("POST", "/api/v1/ipc", json!({"cmd":"chapter_ai_models"}));
            assert!(model_transport(&req));
            req.loopback_peer = false;
            req.headers
                .push(("x-forwarded-proto".into(), "https".into()));
            assert!(!model_transport(&req));
            let denied = offline_response(route(&req, &config), 403);
            assert_eq!(denied["error"]["code"], "command_not_allowed");
            req.body = json!({"cmd":"host_capabilities"}).to_string().into_bytes();
            let caps = offline_response(route(&req, &config), 200);
            assert_eq!(
                caps["data"]["commands"]["chapter_ai_ocr"]["available"],
                false
            );
            req.loopback_peer = true;
            req.headers[0].1 = "nas.invalid".into();
            req.headers
                .push(("origin".into(), "http://nas.invalid".into()));
            assert!(!model_transport(&req));
            req.headers.last_mut().unwrap().1 = "https://nas.invalid".into();
            assert!(model_transport(&req));
            let caps = offline_response(route(&req, &config), 200);
            assert_eq!(
                caps["data"]["commands"]["chapter_ai_ocr"]["available"],
                true
            );
            req.headers.last_mut().unwrap().1 = "https://foreign.invalid".into();
            let rejected = offline_response(route(&req, &config), 403);
            assert_eq!(rejected["error"]["code"], "forbidden_origin");
        });
    }

    #[test]
    fn offline_rest_headless_settings() {
        with_offline_settings("offline_rest_headless_settings", |root, env| {
            let path = offline_explicit_config(
                root,
                json!({"mode": "mkv", "maxConcurrent": 3, "outputDir": root.join("rips")}),
            );
            let webui = serde_json::from_value(json!({"token": TOKEN})).unwrap();
            let mut config = offline_server_config(env, &webui);
            let get = offline_request("GET", HEADLESS_SETTINGS, Value::Null);
            let read = offline_response(route(&get, &config), 200);
            assert_eq!(read["data"]["settingsPath"], json!(path));
            let mut settings = read["data"]["settings"].clone();
            assert_eq!(settings["maxConcurrent"], 3);
            assert_eq!(settings["mode"], "mkv");

            let original = std::fs::read(&path).unwrap();
            for body in [
                Value::Null,
                json!([]),
                json!({}),
                json!({"enabled": false}),
                json!({"settings": settings}),
                read["data"].clone(),
                read.clone(),
            ] {
                let put = offline_request("PUT", HEADLESS_SETTINGS, body);
                let rejected = offline_response(route(&put, &config), 400);
                assert_eq!(rejected["error"]["code"], "invalid_arguments");
            }
            let mut put = offline_request("PUT", HEADLESS_SETTINGS, settings.clone());
            put.body.clear();
            let empty = offline_response(route(&put, &config), 400);
            assert_eq!(empty["error"]["code"], "invalid_json");
            let mut wrong_type = settings.clone();
            wrong_type["maxConcurrent"] = Value::Null;
            let put = offline_request("PUT", HEADLESS_SETTINGS, wrong_type);
            let invalid = offline_response(route(&put, &config), 400);
            assert_eq!(invalid["error"]["code"], "invalid_arguments");
            let mut invalid_path = settings.clone();
            invalid_path["outputDir"] = json!("relative/rips");
            let put = offline_request("PUT", HEADLESS_SETTINGS, invalid_path);
            let invalid = offline_response(route(&put, &config), 400);
            assert_eq!(invalid["error"]["code"], "invalid_path");
            assert_eq!(std::fs::read(&path).unwrap(), original);

            // IPC 与 REST 共用同一完整性校验：缺字段的保存必须在写盘前拒绝；完整 GET 对象
            // （以及带旧字段的完整旧配置）仍可保存。
            for partial in [
                json!({"enabled": true}),
                json!({"settings": {"startOnLogin": true}}),
            ] {
                let ipc = offline_request(
                    "POST",
                    "/api/v1/ipc",
                    json!({"cmd": "headless_settings_set", "args": partial}),
                );
                let rejected = offline_response(route(&ipc, &config), 400);
                assert_eq!(rejected["error"]["code"], "invalid_arguments");
            }
            settings["enabled"] = json!(true);
            let put = offline_request("PUT", HEADLESS_SETTINGS, settings.clone());
            config.dry_run = true;
            assert_eq!(offline_response(route(&get, &config), 200), read);
            for (header, expected) in [
                ("authorization", 401),
                ("content-type", 415),
                ("x-blushift-confirm", 428),
            ] {
                let mut request = offline_request("PUT", HEADLESS_SETTINGS, settings.clone());
                request.headers.retain(|(name, _)| name != header);
                assert_eq!(route(&request, &config).status, expected);
            }
            let read_only = offline_response(route(&put, &config), 403);
            assert_eq!(read_only["error"]["code"], "dry_run_read_only");
            assert_eq!(std::fs::read(&path).unwrap(), original);

            config.dry_run = false;
            let ipc_save = offline_request(
                "POST",
                "/api/v1/ipc",
                json!({
                    "cmd": "headless_settings_set",
                    "args": {"settings": settings.clone()},
                }),
            );
            let saved_by_ipc = offline_response(route(&ipc_save, &config), 200);
            assert_eq!(saved_by_ipc["data"]["settings"], settings);
            let saved = offline_response(route(&put, &config), 200);
            assert_eq!(saved["ok"], true);
            assert_eq!(saved["data"]["settingsPath"], json!(path));
            assert_eq!(saved["data"]["settings"], settings);
            assert_eq!(saved["data"]["active"], false);
            assert!(!root.join("rips").exists());
            assert_eq!(offline_response(route(&get, &config), 200), saved);
            assert!(
                !env.blushift_root()
                    .unwrap()
                    .join("headless-settings.json")
                    .exists()
            );

            config.runtime = None;
            let unavailable = offline_response(route(&put, &config), 503);
            assert_eq!(unavailable["error"]["code"], "webui_local_only");
        });
    }

    #[test]
    fn offline_rest_media_settings() {
        with_offline_settings("offline_rest_media_settings", |root, env| {
            let old_dir = root.join("old");
            let new_dir = root.join("new");
            for dir in [&old_dir, &new_dir] {
                std::fs::create_dir(dir).unwrap();
                std::fs::write(dir.join("movie.mkv"), b"fixture").unwrap();
            }
            let path = offline_explicit_config(root, json!({"outputDir": old_dir}));
            let mut webui: WebUiSettings = serde_json::from_value(json!({
                "token": TOKEN,
                "smbBaseUrl": "smb://startup.invalid/movies"
            }))
            .unwrap();
            let config = offline_server_config(env, &webui);
            let ticket_request = |dir: &Path| {
                offline_request("POST", MEDIA_TICKET, json!({"path": dir.join("movie.mkv")}))
            };
            let old_request = ticket_request(&old_dir);
            let old_ticket = offline_response(route(&old_request, &config), 200);
            assert_eq!(
                old_ticket["smbPath"],
                "smb://startup.invalid/movies/movie.mkv"
            );

            let get = offline_request("GET", HEADLESS_SETTINGS, Value::Null);
            let mut settings =
                offline_response(route(&get, &config), 200)["data"]["settings"].clone();
            settings["outputDir"] = json!(new_dir);
            let put = offline_request("PUT", HEADLESS_SETTINGS, settings);
            assert_eq!(offline_response(route(&put, &config), 200)["ok"], true);
            let webui_path = crate::webui::settings_path(env);
            webui.smb_base_url = r"\\current.invalid\library".into();
            crate::webui::save_settings_locked(&webui_path, &webui).unwrap();

            let new_request = ticket_request(&new_dir);
            let new_ticket = offline_response(route(&new_request, &config), 200);
            assert_eq!(
                new_ticket["smbPath"],
                "smb://current.invalid/library/movie.mkv"
            );
            let ipc = offline_request(
                "POST",
                "/api/v1/ipc",
                json!({"cmd": "webui_media_handoff", "args": {"path": new_dir.join("movie.mkv")}}),
            );
            let current_ipc = offline_response(route(&ipc, &config), 200);
            assert_eq!(current_ipc["data"]["smbPath"], new_ticket["smbPath"]);

            let rejected = offline_response(route(&old_request, &config), 403);
            assert_eq!(rejected["error"]["code"], "media_access_outside_root");
            for endpoint in ["stream", "playlist.m3u"] {
                for (ticket, status) in [(&old_ticket, 403), (&new_ticket, 200)] {
                    let ticket = ticket["ticket"].as_str().unwrap();
                    let target = format!("/api/v1/media/{endpoint}?ticket={ticket}");
                    let mut request = offline_request("GET", &target, Value::Null);
                    request.headers.retain(|(name, _)| name != "authorization");
                    assert_eq!(route(&request, &config).status, status);
                }
            }

            for base in ["", "smb://viewer:fixture-secret@current.invalid/library"] {
                webui.smb_base_url = base.into();
                crate::webui::save_settings_locked(&webui_path, &webui).unwrap();
                let response = offline_response(route(&new_request, &config), 200);
                assert_eq!(response["smbPath"], Value::Null);
                assert!(!response.to_string().contains("fixture-secret"));
            }

            let filesystem_root = root.ancestors().last().unwrap();
            std::fs::write(&path, json!({"outputDir": filesystem_root}).to_string()).unwrap();
            assert_eq!(route(&new_request, &config).status, 403);
            media::register_media_root(&new_dir);
            assert_eq!(route(&new_request, &config).status, 200);
        });
    }

    #[test]
    fn offline_ipc_settings_hot_update_reuses_media_roots() {
        with_offline_settings(
            "offline_ipc_settings_hot_update_reuses_media_roots",
            |root, env| {
                let first = root.join("first");
                let second = root.join("second");
                for dir in [&first, &second] {
                    std::fs::create_dir(dir).unwrap();
                    std::fs::write(dir.join("movie.mkv"), b"fixture").unwrap();
                }
                offline_explicit_config(root, json!({"outputDir": first}));
                let webui: WebUiSettings =
                    serde_json::from_value(json!({"token": TOKEN})).unwrap();
                let config = offline_server_config(env, &webui);

                let ipc_handoff = |path: &Path| {
                    offline_request(
                        "POST",
                        "/api/v1/ipc",
                        json!({"cmd": "webui_media_handoff", "args": {"path": path}}),
                    )
                };
                let first_path = first.join("movie.mkv");
                let first_ipc = offline_response(route(&ipc_handoff(&first_path), &config), 200);
                assert_eq!(
                    first_ipc["data"]["fileName"], "movie.mkv",
                    "{first_ipc}"
                );
                let first_ticket = first_ipc["data"]["ticket"].as_str().unwrap().to_string();

                // 通过 IPC 保存新输出目录（完整 GET 对象）后，IPC 与 REST 的媒体白名单都必须
                // 立即使用新设置；两者共用同一票据表，因此旧目录票据应同时失效。
                let get = offline_request("GET", HEADLESS_SETTINGS, Value::Null);
                let mut settings =
                    offline_response(route(&get, &config), 200)["data"]["settings"].clone();
                settings["outputDir"] = json!(second);
                let save = offline_request(
                    "POST",
                    "/api/v1/ipc",
                    json!({"cmd": "headless_settings_set", "args": {"settings": settings}}),
                );
                assert_eq!(
                    offline_response(route(&save, &config), 200)["data"]["settings"]["outputDir"],
                    json!(second)
                );

                let second_path = second.join("movie.mkv");
                let second_ipc = offline_response(route(&ipc_handoff(&second_path), &config), 200);
                assert_eq!(
                    second_ipc["data"]["fileName"], "movie.mkv",
                    "{second_ipc}"
                );
                let second_ticket = second_ipc["data"]["ticket"].as_str().unwrap().to_string();

                let rest_ticket = offline_response(
                    route(
                        &offline_request("POST", MEDIA_TICKET, json!({"path": second_path})),
                        &config,
                    ),
                    200,
                );
                assert_eq!(rest_ticket["fileName"], "movie.mkv");
                let rest_ticket = rest_ticket["ticket"].as_str().unwrap().to_string();

                for (ticket, expected) in [
                    (&first_ticket, 403u16),
                    (&second_ticket, 200u16),
                    (&rest_ticket, 200u16),
                ] {
                    let target = format!("/api/v1/media/stream?ticket={ticket}");
                    let mut request = offline_request("GET", &target, Value::Null);
                    request.headers.retain(|(name, _)| name != "authorization");
                    assert_eq!(route(&request, &config).status, expected);
                }
            },
        );
    }

    fn fixture_assets() -> TempDir {
        let root = TempDir::new("webui-http-assets");
        std::fs::create_dir_all(root.path().join("assets")).expect("创建资源目录失败");
        std::fs::write(
            root.path().join("index.html"),
            format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><!-- {APP_MARKER} -->\
                 <script type=\"module\" src=\"/assets/app.js\"></script></head>\
                 <body><div id=\"root\"></div></body></html>"
            ),
        )
        .expect("写入 index 失败");
        std::fs::write(
            root.path().join("assets/app.js"),
            b"document.title='Blushift';",
        )
        .expect("写入 js 失败");
        std::fs::write(root.path().join("assets/app.css"), b"body{background:#000}").expect("写入 css 失败");
        // 32 KiB 合法 JSON：模拟真实 `host_capabilities` 级别的大响应，验证回环连接不会 RST。
        let payload = format!(
            "{{\"ok\":true,\"padding\":\"{}\"}}",
            "x".repeat(32 * 1024 - 24)
        );
        std::fs::write(root.path().join("assets/large.json"), payload)
            .expect("写入大 JSON 失败");
        root
    }

    /// 测试用 Archive hook（零内置档案存储依赖）：返回稳定的最小摘要 JSON。
    #[derive(Debug, Default)]
    struct MockArchiveHook;

    impl MockArchiveHook {
        fn new() -> Self {
            Self
        }

        fn json(status: u16, value: Value) -> Option<ArchiveRestResponse> {
            Some(ArchiveRestResponse {
                status,
                content_type: "application/json; charset=utf-8".to_string(),
                body: serde_json::to_vec(&value).expect("测试 JSON 序列化失败"),
            })
        }

        fn list_json() -> Value {
            serde_json::json!({
                "schemaVersion": 1,
                "updatedAt": "2026-01-01T00:00:00Z",
                "totalEntries": 1,
                "totalBytes": 123456789u64,
                "entries": [{
                    "id": "card-1",
                    "createdAt": "2026-01-01T00:00:00Z",
                    "updatedAt": "2026-01-01T00:00:00Z",
                    "kind": "bd",
                    "volumeLabel": "TEST_DISC",
                    "title": "测试影片",
                    "spineText": "",
                    "captureCount": 1,
                    "lastStatus": "success",
                    "lastMode": "mkv",
                    "lastCapturedAt": "2026-01-01T00:00:00Z",
                    "totalBytes": 123456789u64,
                    "lastElapsedMs": 1000
                }],
                "warnings": []
            })
        }

        fn detail_json(id: &str) -> Value {
            serde_json::json!({
                "schemaVersion": 1,
                "id": id,
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z",
                "disc": {
                    "kind": "bd",
                    "volumeLabel": "TEST_DISC",
                    "discId": "DISC-WEBUI-1",
                    "sizeBytes": 123456789u64,
                    "titleCount": 1,
                    "isUhd": false
                },
                "display": { "title": "测试影片", "spineText": "", "notes": "", "tags": [] },
                "stats": {
                    "lastStatus": "success",
                    "lastMode": "mkv",
                    "captureCount": 1,
                    "totalBytes": 123456789u64,
                    "lastCapturedAt": "2026-01-01T00:00:00Z",
                    "lastElapsedMs": 1000
                },
                "captures": [{
                    "mode": "mkv",
                    "status": "success",
                    "startedAt": Value::Null,
                    "finishedAt": Value::Null,
                    "recordedAt": "2026-01-01T00:00:00Z",
                    "elapsedMs": 1000,
                    "sourceKind": Value::Null,
                    "titleCount": 1,
                    "trackCount": 0,
                    "error": Value::Null
                }]
            })
        }
    }

    impl ArchiveHook for MockArchiveHook {
        fn handle_rest(
            &self,
            method: &str,
            path: &str,
            _query: Option<&str>,
            body: &[u8],
        ) -> Option<ArchiveRestResponse> {
            if method == "GET" && path == "/api/v1/archive" {
                return Self::json(200, Self::list_json());
            }
            if method == "GET" && path.starts_with("/api/v1/archive/") {
                let id = &path["/api/v1/archive/".len()..];
                if id == "missing-id" {
                    return Self::json(
                        404,
                        serde_json::json!({
                            "ok": false,
                            "error": { "code": "not_found", "message": "档案记录不存在" }
                        }),
                    );
                }
                return Self::json(200, Self::detail_json(id));
            }
            if method == "POST" && path.ends_with("/cover") {
                let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                let source = parsed
                    .get("sourcePath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !std::path::Path::new(source).is_absolute() {
                    return Self::json(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "error": {
                                "code": "invalid_path",
                                "message": "[WEBUI_INVALID_PATH] 封面源文件必须是绝对路径"
                            }
                        }),
                    );
                }
                return Self::json(200, serde_json::json!({ "updated": true }));
            }
            if method == "POST" && path.starts_with("/api/v1/archive/") {
                if serde_json::from_slice::<Value>(body).is_err() {
                    return Self::json(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "error": { "code": "invalid_json", "message": "请求体必须是合法 JSON" }
                        }),
                    );
                }
                return Self::json(200, serde_json::json!({ "updated": true }));
            }
            None
        }

        fn handle_ipc(
            &self,
            command: &str,
            args: &Value,
        ) -> Option<Result<Value, DispatchError>> {
            match command {
                "archive_list" => Some(Ok(Self::list_json())),
                "archive_get" => Some(Ok(Self::detail_json(
                    args.get("id").and_then(Value::as_str).unwrap_or("card-1"),
                ))),
                "archive_update" | "archive_set_cover" => Some(Ok(serde_json::json!({
                    "id": args.get("id").cloned().unwrap_or(Value::Null),
                    "updated": true
                }))),
                "archive_refresh_cover" => Some(Ok(serde_json::json!({
                    "updated": true,
                    "sourcePath": Value::Null,
                    "cachedFile": Value::Null,
                    "searchedDirs": [],
                    "entry": Value::Null
                }))),
                "archive_record" => Some(Ok(serde_json::json!({ "id": "card-1" }))),
                _ => None,
            }
        }
    }

    fn archive_hook() -> Arc<dyn ArchiveHook> {
        Arc::new(MockArchiveHook::new())
    }

    /// 模拟宿主 Archive 后端故障：REST 返回 500，服务本身必须继续可用。
    #[derive(Debug)]
    struct FailingArchiveHook;

    impl ArchiveHook for FailingArchiveHook {
        fn handle_rest(
            &self,
            _method: &str,
            _path: &str,
            _query: Option<&str>,
            _body: &[u8],
        ) -> Option<ArchiveRestResponse> {
            Some(ArchiveRestResponse {
                status: 500,
                content_type: "application/json; charset=utf-8".to_string(),
                body: serde_json::to_vec(&serde_json::json!({
                    "ok": false,
                    "error": { "code": "archive_error", "message": "档案库不可用" }
                }))
                .expect("测试 JSON 序列化失败"),
            })
        }

        fn handle_ipc(
            &self,
            _command: &str,
            _args: &Value,
        ) -> Option<Result<Value, DispatchError>> {
            None
        }
    }

    fn start_with_fixture() -> (TempDir, TempDir, ServerHandle, Arc<dyn ArchiveHook>) {
        start_with_fixture_mode(BindMode::Local)
    }

    fn start_with_fixture_mode(
        mode: BindMode,
    ) -> (TempDir, TempDir, ServerHandle, Arc<dyn ArchiveHook>) {
        let assets = fixture_assets();
        let root = TempDir::new("webui-http-archive");
        let hook = archive_hook();
        let handle = ServerHandle::start(ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: Some(Arc::clone(&hook)),
            runtime: None,
            dry_run: false,
            assets: Some(AssetSource::Dir(assets.path().to_path_buf())),
            events: Arc::new(EventQueue::new()),
            port: 0,
            bind_mode: mode,
            media_roots: Arc::new(AllowedMediaRoots::new()),
            smb_base_url: String::new(),
        })
        .expect("临时端口启动失败");
        (assets, root, handle, hook)
    }

    fn start_without_assets() -> (TempDir, ServerHandle) {
        let root = TempDir::new("webui-http-no-assets");
        let handle = ServerHandle::start(ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: None,
            runtime: None,
            dry_run: false,
            assets: None,
            events: Arc::new(EventQueue::new()),
            port: 0,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(AllowedMediaRoots::new()),
            smb_base_url: String::new(),
        })
        .expect("临时端口启动失败");
        (root, handle)
    }

    /// 无前端资源的最小实例 + 可注入事件的队列（事件接口测试用）。
    fn start_with_events() -> (TempDir, ServerHandle, Arc<EventQueue>) {
        let root = TempDir::new("webui-http-events");
        let events = Arc::new(EventQueue::new());
        let handle = ServerHandle::start(ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: None,
            runtime: None,
            dry_run: false,
            assets: None,
            events: Arc::clone(&events),
            port: 0,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(AllowedMediaRoots::new()),
            smb_base_url: String::new(),
        })
        .expect("临时端口启动失败");
        (root, handle, events)
    }

    /// 媒体交接夹具：允许根内有 `movie.mkv` + 同目录字幕；根外另有一个合法扩展名文件。
    fn start_with_media_fixture() -> (TempDir, TempDir, ServerHandle, String, String) {
        let media_root = TempDir::new("webui-http-media");
        let movie = media_root.path().join("movie.mkv");
        std::fs::write(&movie, b"0123456789abcdef").expect("写媒体失败");
        std::fs::write(media_root.path().join("movie.zh.ass"), b"[Script Info]").expect("写字幕失败");
        let outside = TempDir::new("webui-http-media-outside");
        let escape = outside.path().join("escape.mkv");
        std::fs::write(&escape, b"secret").expect("写根外文件失败");

        let assets = fixture_assets();
        let _root = TempDir::new("webui-http-media-archive");
        let media_roots = AllowedMediaRoots::new();
        media_roots.register(media_root.path());
        let handle = ServerHandle::start(ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: None,
            runtime: None,
            dry_run: false,
            assets: Some(AssetSource::Dir(assets.path().to_path_buf())),
            events: Arc::new(EventQueue::new()),
            port: 0,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(media_roots),
            smb_base_url: "smb://nas/media".to_string(),
        })
        .expect("临时端口启动失败");
        let movie_text = movie.display().to_string();
        let escape_text = escape.display().to_string();
        (media_root, outside, handle, movie_text, escape_text)
    }

    /// 媒体交接接口直接返回 DTO（无 `data` 包装）。
    fn response_data(response: &str) -> Value {
        json_body(response)
    }

    #[test]
    fn media_ticket_requires_bearer_and_returns_stream_and_playlist_urls() {
        let (_media, _outside, handle, movie, escape) = start_with_media_fixture();
        let port = handle.port();
        let body = serde_json::json!({ "path": movie }).to_string();

        let no_token = send_json(
            port,
            "POST",
            "/api/v1/media/ticket",
            None,
            "application/json",
            false,
            &body,
            "",
        );
        assert_eq!(status_code(&no_token), 401);

        let response = send_json(
            port,
            "POST",
            "/api/v1/media/ticket",
            Some(TOKEN),
            "application/json",
            false,
            &body,
            "",
        );
        assert_eq!(status_code(&response), 200, "{response}");
        let data = response_data(&response);
        let ticket = data["ticket"].as_str().expect("ticket");
        assert_eq!(ticket.len(), 32, "票据必须是 32 位十六进制");
        assert_eq!(data["fileName"], "movie.mkv");
        assert_eq!(
            data["smbPath"],
            "smb://nas/media/movie.mkv",
            "配置 smbBaseUrl 后应映射 SMB 路径"
        );
        assert!(data["streamUrl"]
            .as_str()
            .is_some_and(|url| url.contains("/api/v1/media/stream?ticket=")));
        assert!(data["playlistUrl"]
            .as_str()
            .is_some_and(|url| url.contains("/api/v1/media/playlist.m3u?ticket=")));
        assert_eq!(data["isAudio"], false);
        assert_eq!(data["subtitles"].as_array().map(Vec::len), Some(1));
        assert_eq!(data["subtitles"][0]["fileName"], "movie.zh.ass");

        // 根外路径（即使存在且扩展名合法）必须 403，绝不提供任意文件读取。
        let escape_body = serde_json::json!({ "path": escape }).to_string();
        let rejected = send_json(
            port,
            "POST",
            "/api/v1/media/ticket",
            Some(TOKEN),
            "application/json",
            false,
            &escape_body,
            "",
        );
        assert_eq!(status_code(&rejected), 403, "{rejected}");
        assert_eq!(
            json_body(&rejected)["error"]["code"],
            "media_access_outside_root"
        );

        // 相对路径 400（不触碰文件系统）。
        let relative = send_json(
            port,
            "POST",
            "/api/v1/media/ticket",
            Some(TOKEN),
            "application/json",
            false,
            &serde_json::json!({ "path": "relative/movie.mkv" }).to_string(),
            "",
        );
        assert_eq!(status_code(&relative), 400);
        assert_eq!(json_body(&relative)["error"]["code"], "webui_invalid_path");
    }

    #[test]
    fn media_stream_serves_full_body_and_byte_ranges_with_ticket_only_auth() {
        let (_media, _outside, handle, movie, _escape) = start_with_media_fixture();
        let port = handle.port();
        let response = send_json(
            port,
            "POST",
            "/api/v1/media/ticket",
            Some(TOKEN),
            "application/json",
            false,
            &serde_json::json!({ "path": movie }).to_string(),
            "",
        );
        assert_eq!(status_code(&response), 200);
        let ticket = response_data(&response)["ticket"]
            .as_str()
            .expect("ticket")
            .to_string();
        let path = format!("/api/v1/media/stream?ticket={ticket}");

        // 外部播放器不带 Bearer：票据本身就是认证（Host 仍在路由层校验）。
        let full = send(port, "GET", &path, None);
        assert_eq!(status_code(&full), 200, "{full}");
        let headers = header_block(&full).to_ascii_lowercase();
        assert!(headers.contains("accept-ranges: bytes"), "{headers}");
        assert!(headers.contains("content-type: video/x-matroska"), "{headers}");
        assert_eq!(body(&full), "0123456789abcdef");

        // Range 0-9 → 206 Partial Content + Content-Range。
        let ranged = send_with(
            port,
            "GET",
            &path,
            &format!("127.0.0.1:{port}"),
            None,
            "Range: bytes=0-9\r\n",
        );
        assert_eq!(status_code(&ranged), 206, "{ranged}");
        let headers = header_block(&ranged).to_ascii_lowercase();
        assert!(headers.contains("content-range: bytes 0-9/16"), "{headers}");
        assert!(headers.contains("content-length: 10"), "{headers}");
        assert_eq!(body(&ranged), "0123456789");

        // 非法票据 → 404（不泄露路径）。
        let missing = send(port, "GET", "/api/v1/media/stream?ticket=deadbeef", None);
        assert_eq!(status_code(&missing), 404);
        assert_eq!(
            json_body(&missing)["error"]["code"],
            "webui_media_ticket_invalid"
        );

        // 超界 Range → 416（带 Content-Range: bytes */16）。
        let out_of_range = send_with(
            port,
            "GET",
            &path,
            &format!("127.0.0.1:{port}"),
            None,
            "Range: bytes=99-100\r\n",
        );
        assert_eq!(status_code(&out_of_range), 416);
        assert!(header_block(&out_of_range)
            .to_ascii_lowercase()
            .contains("content-range: bytes */16"));
    }

    #[test]
    fn media_playlist_returns_extm3u_with_sibling_subtitles() {
        let (_media, _outside, handle, movie, _escape) = start_with_media_fixture();
        let port = handle.port();
        let response = send_json(
            port,
            "POST",
            "/api/v1/media/ticket",
            Some(TOKEN),
            "application/json",
            false,
            &serde_json::json!({ "path": movie }).to_string(),
            "",
        );
        let ticket = response_data(&response)["ticket"]
            .as_str()
            .expect("ticket")
            .to_string();
        let playlist = send(
            port,
            "GET",
            &format!("/api/v1/media/playlist.m3u?ticket={ticket}"),
            None,
        );
        assert_eq!(status_code(&playlist), 200, "{playlist}");
        let headers = header_block(&playlist).to_ascii_lowercase();
        assert!(
            headers.contains("content-type: audio/x-mpegurl; charset=utf-8"),
            "{headers}"
        );
        assert!(
            headers.contains("content-disposition: attachment"),
            "{headers}"
        );
        let text = body(&playlist);
        assert!(text.starts_with("#EXTM3U\n"), "{text}");
        assert!(text.contains("#EXTINF:-1,movie.mkv"), "{text}");
        assert!(
            text.contains(&format!("/api/v1/media/stream?ticket={ticket}")),
            "播放列表必须指向同一票据的流：{text}"
        );
        assert!(text.contains("#EXTVLCOPT:sub-file="), "{text}");
        assert!(text.contains("movie.zh.ass"), "{text}");
    }

    fn send_raw(port: u16, raw: &[u8]) -> String {
        let mut stream = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(5),
        )
        .expect("连接测试服务失败");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("设置读超时失败");
        stream.write_all(raw).expect("发送请求失败");
        stream.shutdown(Shutdown::Write).expect("关闭写端失败");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("读取响应失败");
        String::from_utf8_lossy(&response).into_owned()
    }

    /// 模拟 curl/浏览器：发送请求后**不半关闭写端**，直接读到 EOF（服务端必须 FIN）。
    /// 任何 `ConnectionReset`/截断都会作为 `Err` 返回，供测试累计而不是立即 panic。
    fn send_without_half_close(port: u16, raw: &[u8]) -> io::Result<Vec<u8>> {
        let mut stream = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(5),
        )?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.write_all(raw)?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        Ok(response)
    }

    /// 拆分完整响应（头/体）；非 UTF-8 头或缺少分隔符返回 `None`。
    fn split_http_response(response: &[u8]) -> Option<(&str, &[u8])> {
        let split = response.windows(4).position(|window| window == b"\r\n\r\n")?;
        let head = std::str::from_utf8(&response[..split]).ok()?;
        Some((head, &response[split + 4..]))
    }

    fn response_content_length(head: &str) -> Option<usize> {
        head.lines().skip(1).find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
    }

    fn send(port: u16, method: &str, path: &str, token: Option<&str>) -> String {
        send_with(port, method, path, &format!("127.0.0.1:{port}"), token, "")
    }

    /// 完整请求构造（可覆写 Host / 追加 Origin 等头；用于 LAN 模式与跨站门禁测试）。
    fn send_with(
        port: u16,
        method: &str,
        path: &str,
        host: &str,
        token: Option<&str>,
        extra_headers: &str,
    ) -> String {
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{auth}{extra_headers}Connection: close\r\n\r\n"
        );
        let _ = port;
        send_raw(port, raw.as_bytes())
    }

    /// JSON 请求（IPC 与 REST 别名共用；默认带传输头；可覆写 Content-Type / Confirm / Origin）。
    fn send_json(
        port: u16,
        method: &str,
        path: &str,
        token: Option<&str>,
        content_type: &str,
        confirm: bool,
        body: &str,
        extra_headers: &str,
    ) -> String {
        let host = format!("127.0.0.1:{port}");
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let confirm_header = if confirm {
            "X-Blushift-Confirm: true\r\n"
        } else {
            ""
        };
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{auth}Content-Type: {content_type}\r\n\
             {confirm_header}Content-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{body}",
            body.len()
        );
        send_raw(port, raw.as_bytes())
    }

    /// JSON IPC 请求（默认带 Confirm；可覆写 Content-Type / Confirm / Origin）。
    fn send_ipc(
        port: u16,
        token: Option<&str>,
        content_type: &str,
        confirm: bool,
        body: &str,
        extra_headers: &str,
    ) -> String {
        send_json(
            port,
            "POST",
            "/api/v1/ipc",
            token,
            content_type,
            confirm,
            body,
            extra_headers,
        )
    }

    fn status_code(response: &str) -> u16 {
        response
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    fn body(response: &str) -> &str {
        response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .unwrap_or("")
    }

    fn json_body(response: &str) -> Value {
        serde_json::from_str(body(response)).expect("响应体应为合法 JSON")
    }

    fn header_block(response: &str) -> &str {
        response.split_once("\r\n\r\n").map(|(head, _)| head).unwrap_or(response)
    }

    #[test]
    fn root_serves_application_shell_with_injected_bridge() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let response = send(handle.port(), "GET", "/", None);
        assert_eq!(status_code(&response), 200);
        assert!(response.contains("text/html; charset=utf-8"));
        assert!(body(&response).contains(APP_MARKER), "必须服务应用自己的前端");
        let bridge_at = body(&response).find("data-blushift-webui=\"bridge\"").expect("必须注入桥");
        let module_at = body(&response).find("type=\"module\"").expect("应用模块应保留");
        assert!(bridge_at < module_at, "桥必须早于应用模块脚本");
        assert!(header_block(&response).contains("Cache-Control: no-store"));
        assert!(header_block(&response).contains("X-Content-Type-Options: nosniff"));
        assert!(header_block(&response).contains("X-Frame-Options: DENY"));
        // 应用自己的 meta CSP 保留；服务端不再追加会拦掉应用资源的严格 CSP。
        assert!(body(&response).contains("<!doctype html>"));
    }

    #[test]
    fn bridge_script_is_served_same_origin() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let response = send(handle.port(), "GET", BRIDGE_URL, None);
        assert_eq!(status_code(&response), 200);
        assert!(response.contains("text/javascript"));
        assert!(body(&response).contains("__TAURI_INTERNALS__"));
        assert!(body(&response).contains("/api/v1/ipc"));
        assert!(!body(&response).contains("http://"));
        assert!(!response.contains("Access-Control-Allow-Origin"));
    }

    #[test]
    fn gzip_negotiation_respects_explicit_exclusions_and_preferences() {
        let accepts = |values: &[&str]| {
            let headers: Vec<_> = values
                .iter()
                .map(|v| ("accept-encoding".to_owned(), v.to_string()))
                .collect();
            accepts_gzip(&headers)
        };
        for value in [
            "gzip",
            "GZIP, br",
            "*",
            "deflate, gzip; q=0.5",
            "gzip, identity;q=0",
        ] {
            assert!(accepts(&[value]), "{value}");
        }
        for value in [
            "",
            "identity",
            "br",
            "not-gzip",
            "*;q=0",
            "gzip;q=0.00",
            "gzip;q=nan",
            "gzip;q=x, *",
            "gzip;Q=0, *",
            "gzip;q=0.1, identity;q=0.9",
        ] {
            assert!(!accepts(&[value]), "{value}");
        }
        assert!(!accepts(&[]));
        assert!(accepts(&["br", "gzip"]));
        assert!(!accepts(&["*", "gzip;q=0"]));
    }

    #[test]
    fn static_assets_are_served_with_mime_types_and_traversal_is_blocked() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        let js = send(port, "GET", "/assets/app.js", None);
        assert_eq!(status_code(&js), 200);
        assert!(js.contains("text/javascript"));
        assert!(body(&js).contains("Blushift"));

        let css = send(port, "GET", "/assets/app.css", None);
        assert_eq!(status_code(&css), 200);
        assert!(css.contains("text/css"));

        // 无扩展名的深链回退到应用 shell（路由全部由应用前端处理）。
        let deep = send(port, "GET", "/archive/card-1", None);
        assert_eq!(status_code(&deep), 200);
        assert!(body(&deep).contains(APP_MARKER));

        // 带扩展名但不存在 → 404；目录遍历 → 404。
        assert_eq!(status_code(&send(port, "GET", "/assets/missing.js", None)), 404);
        assert_eq!(status_code(&send(port, "GET", "/../../C:/Windows/win.ini", None)), 404);
        assert_eq!(
            status_code(&send(port, "GET", "/assets/%2e%2e/app.js", None)),
            404
        );
    }

    #[test]
    fn fallback_page_is_served_when_frontend_assets_are_missing() {
        let (_root, handle) = start_without_assets();
        let response = send(handle.port(), "GET", "/", None);
        assert_eq!(status_code(&response), 200);
        assert!(body(&response).contains("前端资源不可用"));
        assert!(header_block(&response).contains("Content-Security-Policy:"));
    }

    #[test]
    fn health_requires_valid_bearer_token() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        let missing = send(port, "GET", "/api/v1/health", None);
        assert_eq!(status_code(&missing), 401);
        assert_eq!(json_body(&missing)["error"]["code"], "unauthorized");
        assert!(missing.contains("WWW-Authenticate: Bearer"));

        let wrong = send(port, "GET", "/api/v1/health", Some("ffffffffffffffffffffffffffffffff"));
        assert_eq!(status_code(&wrong), 401);

        let malformed = send(port, "GET", "/api/v1/health", Some("not-a-token"));
        assert_eq!(status_code(&malformed), 401);

        let ok = send(port, "GET", "/api/v1/health", Some(TOKEN));
        assert_eq!(status_code(&ok), 200);
        let health = json_body(&ok);
        assert_eq!(health["ok"], true);
        assert_eq!(health["mode"], "webui");
        assert!(health["version"].as_str().is_some_and(|value| !value.is_empty()));
        assert!(health["platform"].as_str().is_some_and(|value| !value.is_empty()));
    }

    #[test]
    fn archive_list_and_detail_are_minimal_read_only_summaries() {
        let (_assets, root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        let list = send(port, "GET", "/api/v1/archive", Some(TOKEN));
        assert_eq!(status_code(&list), 200);
        let list_json = json_body(&list);
        assert_eq!(list_json["totalEntries"], 1);
        assert_eq!(list_json["entries"][0]["title"], "测试影片");
        assert_eq!(list_json["entries"][0]["captureCount"], 1);
        // 列表不暴露本机绝对路径/封面/产物。
        assert!(!body(&list).contains(&root.path().display().to_string()));
        assert!(list_json["entries"][0].get("archiveRoot").is_none());
        assert!(list_json["entries"][0].get("coverDataUrl").is_none());

        let id = list_json["entries"][0]["id"].as_str().expect("列表项必须有 id");
        let detail = send(port, "GET", &format!("/api/v1/archive/{id}"), Some(TOKEN));
        assert_eq!(status_code(&detail), 200);
        let detail_json = json_body(&detail);
        assert_eq!(detail_json["id"], id);
        assert_eq!(detail_json["disc"]["kind"], "bd");
        assert_eq!(detail_json["display"]["title"], "测试影片");
        assert_eq!(detail_json["captures"].as_array().map(Vec::len), Some(1));
        assert!(!body(&detail).contains(&root.path().display().to_string()));
        // 单条摘要不含产物路径/哈希清单。
        assert!(!body(&detail).contains(&test_abs_path("")));
        assert!(!body(&detail).contains("outputs"));
    }

    #[test]
    fn unknown_route_and_bad_archive_id_return_404() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        assert_eq!(status_code(&send(port, "GET", "/api/nope", Some(TOKEN))), 404);
        assert_eq!(
            status_code(&send(port, "GET", "/api/v1/archive/missing-id", Some(TOKEN))),
            404
        );
        assert_eq!(
            status_code(&send(port, "GET", "/api/v1/archive/bad!id", Some(TOKEN))),
            404
        );
        assert_eq!(
            status_code(&send(port, "GET", "/api/v1/archive/%2e%2e/%2e%2e/etc/passwd", Some(TOKEN))),
            404
        );
        // 未授权时未知 API 路径也先 404（不泄露路由/鉴权状态）。
        assert_eq!(status_code(&send(port, "GET", "/api/nope", None)), 404);
    }

    #[test]
    fn ipc_requires_post_bearer_json_confirm_and_valid_json() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        // 方法：GET 不允许。
        let get = send(port, "GET", "/api/v1/ipc", Some(TOKEN));
        assert_eq!(status_code(&get), 405);
        assert!(get.contains("Allow: POST"));

        // 鉴权：缺失/错误 token 都 401。
        let no_token = send_ipc(port, None, "application/json", true, r#"{"cmd":"app_info"}"#, "");
        assert_eq!(status_code(&no_token), 401);
        let wrong_token = send_ipc(
            port,
            Some("ffffffffffffffffffffffffffffffff"),
            "application/json",
            true,
            r#"{"cmd":"app_info"}"#,
            "",
        );
        assert_eq!(status_code(&wrong_token), 401);

        // Content-Type：必须 application/json。
        let text = send_ipc(port, Some(TOKEN), "text/plain", true, r#"{"cmd":"app_info"}"#, "");
        assert_eq!(status_code(&text), 415);
        assert_eq!(json_body(&text)["error"]["code"], "unsupported_media_type");

        // Confirm：所有 IPC POST（含只读）都必须显式携带传输头。
        let unconfirmed = send_ipc(port, Some(TOKEN), "application/json", false, r#"{"cmd":"app_info"}"#, "");
        assert_eq!(status_code(&unconfirmed), 428);
        assert_eq!(json_body(&unconfirmed)["error"]["code"], "confirm_required");
        let unconfirmed_json = json_body(&unconfirmed);
        let message = unconfirmed_json["error"]["message"].as_str().unwrap_or("");
        assert!(message.contains("所有"), "{message}");
        assert!(message.contains("只读"), "{message}");
        assert!(message.contains("传输"), "{message}");
        assert!(!message.contains("写操作必须"), "{message}");

        // 传输头只接受文档约定的 true；数值 1 不是契约（此前会被误接受）。
        let numeric = send_ipc(
            port,
            Some(TOKEN),
            "application/json",
            false,
            r#"{"cmd":"app_info"}"#,
            "X-Blushift-Confirm: 1\r\n",
        );
        assert_eq!(status_code(&numeric), 428);
        assert_eq!(json_body(&numeric)["error"]["code"], "confirm_required");

        // JSON：非法 body 400。
        let invalid = send_ipc(port, Some(TOKEN), "application/json", true, "not-json", "");
        assert_eq!(status_code(&invalid), 400);
        assert_eq!(json_body(&invalid)["error"]["code"], "invalid_json");

        // 空 cmd 400。
        let empty_cmd = send_ipc(port, Some(TOKEN), "application/json", true, r#"{"cmd":"  "}"#, "");
        assert_eq!(status_code(&empty_cmd), 400);
    }

    #[test]
    fn read_only_ipc_needs_transport_header_but_not_business_confirmation() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        // 能力快照：confirmRequired 是业务二次确认语义，只读命令为 false；传输头与它无关。
        let caps = crate::webui::capabilities_for(blushift_core::capability::HostKind::WebUi, "");
        let chapter_scan = caps
            .capabilities
            .commands
            .get("chapter_scan")
            .expect("能力表应包含 chapter_scan");
        assert!(!chapter_scan.mutating);
        assert!(!chapter_scan.confirm_required);
        let chapter_apply = caps
            .capabilities
            .commands
            .get("chapter_apply")
            .expect("能力表应包含 chapter_apply");
        assert!(chapter_apply.mutating);
        assert!(chapter_apply.confirm_required);

        // 只读 chapter_scan 缺传输头：仍必须在参数解析/命令执行前 428，
        // 不能因为 confirmRequired=false 或只读就放宽 CSRF/预检门禁。
        let missing = send_ipc(
            port,
            Some(TOKEN),
            "application/json",
            false,
            r#"{"cmd":"chapter_scan","args":{}}"#,
            "",
        );
        assert_eq!(status_code(&missing), 428);
        assert_eq!(json_body(&missing)["error"]["code"], "confirm_required");

        // 带传输头后才进入参数校验；缺 source 返回 400（不会触达文件系统/光驱）。
        let invalid = send_ipc(
            port,
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"chapter_scan","args":{}}"#,
            "",
        );
        assert_eq!(status_code(&invalid), 400);
        assert_eq!(json_body(&invalid)["error"]["code"], "invalid_arguments");
    }

    #[test]
    fn dry_run_rejects_webui_writes_and_keeps_reads_and_transport_gates() {
        use serde_json::json;

        let mut config = ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: Some(archive_hook()),
            runtime: None,
            dry_run: true,
            assets: None,
            events: Arc::new(EventQueue::new()),
            port: 0,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(AllowedMediaRoots::new()),
            smb_base_url: String::new(),
        };
        let request = |method: &str, target: &str, body: Value| Request {
            loopback_peer: true,
            method: method.to_string(),
            target: target.to_string(),
            headers: vec![
                ("host".into(), "127.0.0.1".into()),
                ("authorization".into(), format!("Bearer {TOKEN}")),
                ("content-type".into(), "application/json".into()),
                ("x-blushift-confirm".into(), "true".into()),
            ],
            body: serde_json::to_vec(&body).expect("encode request"),
        };
        let ipc = |command| request("POST", "/api/v1/ipc", json!({"cmd": command}));
        let assert_read_only = |request: &Request| {
            let response = route(request, &config);
            let data: Value = serde_json::from_slice(&response.body).expect("decode response");
            assert_eq!(response.status, 403, "{}: {data}", request.target);
            assert_eq!(data["error"]["code"], "dry_run_read_only", "{data}");
        };

        for spec in blushift_core::capability::REGISTRY {
            if spec.webui && spec.mutating {
                let call = ipc(spec.id);
                assert_read_only(&call);
            }
        }
        for (method, target, body) in [
            ("PUT", "/api/v1/headless/settings", json!({"enabled": true})),
            ("POST", "/api/v1/headless/settings", json!({"enabled": true})),
            ("POST", "/api/v1/rips", json!({"mode": "mkv"})),
            ("POST", "/api/v1/rips", json!({"mode": "backup"})),
            ("POST", "/api/v1/rips/cancel", json!({"kind": "cd"})),
            ("POST", "/api/v1/archive/card-1", json!({"title": "test"})),
            (
                "POST",
                "/api/v1/archive/card-1/cover",
                json!({"sourcePath": test_abs_path("cover.jpg")}),
            ),
        ] {
            assert_read_only(&request(method, target, body));
        }

        assert_eq!(route(&ipc("app_info"), &config).status, 200);
        let read_archive = request("GET", "/api/v1/archive/card-1", Value::Null);
        assert_eq!(route(&read_archive, &config).status, 200);

        let mut write = request("POST", "/api/v1/archive/card-1", json!({"title": "test"}));
        write.headers.retain(|(name, _)| name != "x-blushift-confirm");
        assert_eq!(route(&write, &config).status, 428);
        write.headers.retain(|(name, _)| name != "content-type");
        assert_eq!(route(&write, &config).status, 415);
        write.headers.retain(|(name, _)| name != "authorization");
        assert_eq!(route(&write, &config).status, 401);

        config.dry_run = false;
        let write = request("POST", "/api/v1/archive/card-1", json!({"title": "test"}));
        assert_eq!(route(&write, &config).status, 200);
        assert_eq!(route(&ipc("headless_run_now"), &config).status, 503);
    }

    #[test]
    fn ipc_executes_allowed_read_command_without_app_handle() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let response = send_ipc(
            handle.port(),
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"app_info","args":{}}"#,
            "",
        );
        assert_eq!(status_code(&response), 200);
        let json = json_body(&response);
        assert_eq!(json["ok"], true);
        assert_eq!(json["data"]["name"], "Blushift");
        assert!(json["data"]["version"].as_str().is_some_and(|v| !v.is_empty()));
    }

    #[test]
    fn ipc_rejects_desktop_only_commands() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        for command in [
            "makemkv_raw",
            "makemkv_firmware_run",
            "drive_mode_apply",
            "scsi_probe_drive",
            "deps_install",
            "player_start",
            "dialog_pick_file",
            "logs_clear",
            "archive_delete",
            "webui_settings_get",
        ] {
            let body = format!(r#"{{"cmd":"{command}","args":{{}}}}"#);
            let response = send_ipc(port, Some(TOKEN), "application/json", true, &body, "");
            assert_eq!(status_code(&response), 403, "{command} 必须被拒绝");
            assert_eq!(
                json_body(&response)["error"]["code"], "command_not_allowed",
                "{command}"
            );
        }
    }

    #[test]
    fn ipc_process_commands_without_app_handle_return_503() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let response = send_ipc(
            handle.port(),
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"makemkv_rip_status","args":{}}"#,
            "",
        );
        assert_eq!(status_code(&response), 503);
        assert_eq!(json_body(&response)["error"]["code"], "webui_local_only");
    }

    #[test]
    fn ipc_rejects_relative_server_paths_before_execution() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        let mut relative_headless =
            serde_json::to_value(HeadlessSettings::default()).expect("默认设置可序列化");
        relative_headless["outputDir"] = json!("relative/rips");
        let relative_headless = format!(
            r#"{{"settings":{}}}"#,
            serde_json::to_string(&relative_headless).expect("设置可序列化")
        );
        for (command, args) in [
            (
                "makemkv_rip_start",
                r#"{"request":{"outputDir":"relative/out"}}"#.to_string(),
            ),
            (
                "makemkv_backup_start",
                r#"{"request":{"destination":"relative/backup"}}"#.to_string(),
            ),
            ("headless_settings_set", relative_headless),
            (
                "archive_set_cover",
                r#"{"id":"card-1","sourcePath":"cover.jpg"}"#.to_string(),
            ),
        ] {
            let body = format!(r#"{{"cmd":"{command}","args":{args}}}"#);
            let response = send_ipc(port, Some(TOKEN), "application/json", true, &body, "");
            assert_eq!(status_code(&response), 400, "{command} 必须拒绝相对路径");
            let json = json_body(&response);
            assert_eq!(json["error"]["code"], "invalid_path", "{command}: {json}");
            assert!(
                json["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("绝对路径")),
                "{command}: {json}"
            );
        }
    }

    #[test]
    fn ipc_business_errors_are_reported_as_ok_false() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        // logs_tail 是不需要运行期宿主的只读命令；非法 level 由既有命令返回 [LOG_*] 业务错误。
        let response = send_ipc(
            handle.port(),
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"logs_tail","args":{"limit":10,"level":"NOT_A_LEVEL"}}"#,
            "",
        );
        assert_eq!(status_code(&response), 200);
        let json = json_body(&response);
        assert_eq!(json["ok"], false);
        assert!(json["error"]["code"].as_str().is_some_and(|code| !code.is_empty()));
        assert!(json["error"]["message"].as_str().is_some_and(|message| !message.is_empty()));
    }

    #[test]
    fn ipc_archive_refresh_cover_requires_token_confirm_and_is_whitelisted() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let body =
            r#"{"cmd":"archive_refresh_cover","args":{"id":"missing-id","force":false}}"#;

        // 无 token → 401（写命令不存在匿名调用）。
        let no_token = send_ipc(port, None, "application/json", true, body, "");
        assert_eq!(status_code(&no_token), 401);
        assert_eq!(json_body(&no_token)["error"]["code"], "unauthorized");

        // 有 token 但缺传输头 → 428（与所有 IPC POST 同一门禁，写命令不例外）。
        let no_confirm = send_ipc(port, Some(TOKEN), "application/json", false, body, "");
        assert_eq!(status_code(&no_confirm), 428);
        assert_eq!(json_body(&no_confirm)["error"]["code"], "confirm_required");

        // 不在白名单的命令仍是 command_not_allowed（新命令不得放宽桌面能力边界）。
        for command in ["archive_delete", "definitely_not_a_command"] {
            let blocked_body = format!(r#"{{"cmd":"{command}","args":{{}}}}"#);
            let blocked = send_ipc(
                port,
                Some(TOKEN),
                "application/json",
                true,
                &blocked_body,
                "",
            );
            assert_eq!(status_code(&blocked), 403, "{command} 必须被拒绝");
            assert_eq!(
                json_body(&blocked)["error"]["code"], "command_not_allowed",
                "{command}"
            );
        }
    }

    #[test]
    fn ipc_archive_commands_dispatch_to_host_hook() {
        // IPC 档案命令只能通过宿主注入的 `ArchiveHook` 执行：runtime 缺失 → 503，
        // hook 存在时把命令原样转发（不再依赖引擎内置档案存储）。
        let assets = fixture_assets();
        let hook = archive_hook();
        let runtime = EngineRuntime::new();
        runtime.host_hooks.set_archive_hook(Arc::clone(&hook));
        let handle = ServerHandle::start(ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: Some(hook),
            runtime: Some(runtime),
            dry_run: false,
            assets: Some(AssetSource::Dir(assets.path().to_path_buf())),
            events: Arc::new(EventQueue::new()),
            port: 0,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(AllowedMediaRoots::new()),
            smb_base_url: String::new(),
        })
        .expect("临时端口启动失败");
        let port = handle.port();

        let list = send_ipc(
            port,
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"archive_list","args":{}}"#,
            "",
        );
        assert_eq!(status_code(&list), 200, "{list}");
        let json = json_body(&list);
        assert_eq!(json["ok"], true);
        assert_eq!(json["data"]["totalEntries"], 1);
        assert_eq!(json["data"]["entries"][0]["title"], "测试影片");

        let detail = send_ipc(
            port,
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"archive_get","args":{"id":"card-1"}}"#,
            "",
        );
        assert_eq!(status_code(&detail), 200);
        assert_eq!(json_body(&detail)["data"]["id"], "card-1");

        let refresh = send_ipc(
            port,
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"archive_refresh_cover","args":{"id":"missing-id-for-webui-test","force":false}}"#,
            "",
        );
        assert_eq!(status_code(&refresh), 200);
        let json = json_body(&refresh);
        assert_eq!(json["ok"], true);
        for field in ["updated", "sourcePath", "cachedFile", "searchedDirs", "entry"] {
            assert!(
                json["data"].get(field).is_some(),
                "缺少 DTO 字段 {field}: {json}"
            );
        }

        // 同一个实例的 REST 路由走 `config.archive_hook` → 列表摘要。
        let rest = send(port, "GET", "/api/v1/archive", Some(TOKEN));
        assert_eq!(status_code(&rest), 200);
        assert_eq!(json_body(&rest)["totalEntries"], 1);
    }

    #[test]
    fn ipc_archive_commands_without_runtime_are_unavailable() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let response = send_ipc(
            handle.port(),
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"archive_list","args":{}}"#,
            "",
        );
        assert_eq!(status_code(&response), 503);
        assert_eq!(json_body(&response)["error"]["code"], "webui_local_only");
    }

    #[test]
    fn ipc_invalid_arguments_return_400_without_panicking() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        for body in [
            r#"{"cmd":"logs_tail","args":{"limit":"many"}}"#,
            r#"{"cmd":"archive_get","args":{"id":42}}"#,
            r#"{"cmd":"makemkv_rip_cancel","args":{"jobId":123}}"#,
            r#"{"cmd":"archive_refresh_cover","args":{"id":"arc-1","force":"yes"}}"#,
        ] {
            let response = send_ipc(port, Some(TOKEN), "application/json", true, body, "");
            assert_eq!(status_code(&response), 400, "{body}");
            assert_eq!(json_body(&response)["error"]["code"], "invalid_arguments");
        }
    }

    #[test]
    fn cross_site_origin_is_rejected_but_same_origin_is_allowed() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let host = format!("127.0.0.1:{port}");

        let cross = send_with(
            port,
            "GET",
            "/api/v1/health",
            &host,
            Some(TOKEN),
            "Origin: http://evil.example\r\n",
        );
        assert_eq!(status_code(&cross), 403);
        assert_eq!(json_body(&cross)["error"]["code"], "forbidden_origin");

        let same = send_with(
            port,
            "GET",
            "/api/v1/health",
            &host,
            Some(TOKEN),
            &format!("Origin: http://{host}\r\n"),
        );
        assert_eq!(status_code(&same), 200);
        assert!(!same.contains("Access-Control-Allow-Origin"));
    }

    #[test]
    fn cross_site_origin_is_rejected_for_ipc_writes() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let response = send_ipc(
            port,
            Some(TOKEN),
            "application/json",
            true,
            r#"{"cmd":"app_info","args":{}}"#,
            "Origin: http://evil.example\r\n",
        );
        assert_eq!(status_code(&response), 403);
        assert_eq!(json_body(&response)["error"]["code"], "forbidden_origin");
    }

    #[test]
    fn local_mode_rejects_non_loopback_host() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let raw = format!(
            "GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        );
        let response = send_raw(port, raw.as_bytes());
        assert_eq!(status_code(&response), 403);
        assert_eq!(json_body(&response)["error"]["code"], "forbidden_host");
    }

    #[test]
    fn lan_mode_accepts_non_loopback_host_but_still_requires_token() {
        let (_assets, _root, handle, _archive) = start_with_fixture_mode(BindMode::Lan);
        let port = handle.port();

        // 经 127.0.0.1 访问 0.0.0.0 监听端口，模拟“同网段设备用本机 LAN IP 访问”的 Host。
        let host = format!("192.168.1.50:{port}");
        let no_token = send_with(port, "GET", "/api/v1/health", &host, None, "");
        assert_eq!(status_code(&no_token), 401, "LAN 模式也不存在无 token 访问");

        let ok = send_with(port, "GET", "/api/v1/health", &host, Some(TOKEN), "");
        assert_eq!(status_code(&ok), 200);
        assert!(!ok.contains("Access-Control-Allow-Origin"), "不得返回 CORS 通配头");
    }

    #[test]
    fn public_mode_requires_token_and_never_opens_cors() {
        let (_assets, _root, handle, _archive) = start_with_fixture_mode(BindMode::Public);
        let port = handle.port();
        let host = format!("203.0.113.7:{port}");

        let no_token = send_with(port, "GET", "/api/v1/archive", &host, None, "");
        assert_eq!(status_code(&no_token), 401);
        assert!(!no_token.contains("Access-Control-Allow-Origin"));

        let ok = send_with(port, "GET", "/api/v1/health", &host, Some(TOKEN), "");
        assert_eq!(status_code(&ok), 200);
        assert!(!ok.contains("Access-Control-Allow-Origin"));

        // 预检/跨站写请求也不会被放行（跨站 Origin 在方法判定前即 403，且无 CORS 头）。
        let preflight = send_with(
            port,
            "OPTIONS",
            "/api/v1/archive",
            &host,
            Some(TOKEN),
            "Origin: http://evil.example\r\nAccess-Control-Request-Method: GET\r\n",
        );
        assert_eq!(status_code(&preflight), 403);
        assert_eq!(json_body(&preflight)["error"]["code"], "forbidden_origin");
        assert!(!preflight.contains("Access-Control-Allow-Origin"));

        // 同源预检（理论上浏览器不会发送）仍按方法拒绝，且不返回 CORS 头。
        let same_origin_preflight = send_with(
            port,
            "OPTIONS",
            "/api/v1/archive",
            &host,
            Some(TOKEN),
            &format!("Origin: http://{host}\r\nAccess-Control-Request-Method: GET\r\n"),
        );
        assert_eq!(status_code(&same_origin_preflight), 405);
        assert!(!same_origin_preflight.contains("Access-Control-Allow-Origin"));
    }

    #[test]
    fn large_loopback_responses_never_reset_connection() {
        let (assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let host = format!("127.0.0.1:{port}");

        // 与 `/api/v1/ipc` 的 `host_capabilities` 相同的快照 JSON（包一层 ok/data）。
        // 不调用命令层：那会经 `ProbeEnv::from_process` 读写真实 %LOCALAPPDATA%\Blushift；
        // 本任务要求测试离线且绝不触碰用户 Blushift 设置目录。
        let snapshot = crate::webui::capabilities_for(
            blushift_core::capability::HostKind::WebUi,
            "",
        );
        let host_payload = serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "data": snapshot,
        }))
        .expect("host_capabilities 快照必须可序列化");
        std::fs::write(
            assets.path().join("assets/host-capabilities.json"),
            &host_payload,
        )
        .expect("写入 host_capabilities 响应夹具失败");

        let large_request = format!(
            "GET /assets/large.json HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        );
        let host_request = format!(
            "GET /assets/host-capabilities.json HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        );

        let mut completed = 0usize;
        let mut largest_body = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for index in 0..20 {
            let (label, raw) = if index % 2 == 0 {
                ("32KiB JSON", large_request.as_str())
            } else {
                ("host_capabilities", host_request.as_str())
            };
            match send_without_half_close(port, raw.as_bytes()) {
                Err(error) => failures.push(format!(
                    "请求 #{index}（{label}）出现连接重置/读取失败：{error}"
                )),
                Ok(response) => {
                    let Some((head, response_body)) = split_http_response(&response) else {
                        failures.push(format!("请求 #{index}（{label}）响应头不完整"));
                        continue;
                    };
                    let status = status_code(head);
                    let declared = response_content_length(head);
                    if status != 200 {
                        failures.push(format!(
                            "请求 #{index}（{label}）HTTP {status}，响应头：{head}"
                        ));
                        continue;
                    }
                    if declared != Some(response_body.len()) {
                        failures.push(format!(
                            "请求 #{index}（{label}）Content-Length {declared:?} 与实际 {} 不一致",
                            response_body.len()
                        ));
                        continue;
                    }
                    let Ok(parsed) = serde_json::from_slice::<Value>(response_body) else {
                        failures.push(format!("请求 #{index}（{label}）响应体不是完整 JSON"));
                        continue;
                    };
                    if label == "host_capabilities" {
                        if parsed["data"]["host"] != "webui" {
                            failures.push(format!(
                                "请求 #{index} 的 host_capabilities 快照 host 字段异常：{}",
                                parsed["data"]["host"]
                            ));
                            continue;
                        }
                        if !parsed["data"]["commands"].is_object() {
                            failures.push(format!(
                                "请求 #{index} 的 host_capabilities 快照缺少 commands 对象"
                            ));
                            continue;
                        }
                    }
                    completed += 1;
                    largest_body = largest_body.max(response_body.len());
                }
            }
        }

        assert!(
            failures.is_empty(),
            "回环大响应出现连接重置/截断（完成 {completed}/20）：{failures:#?}"
        );
        assert_eq!(completed, 20, "20 次请求必须全部收到完整 200 响应");
        assert!(
            largest_body >= 32 * 1024,
            "必须覆盖 ≥32 KiB 的真实大响应，实际最大 {largest_body} 字节"
        );
        assert!(
            host_payload.len() >= 16 * 1024,
            "host_capabilities 快照应是大响应，实际 {} 字节",
            host_payload.len()
        );
    }

    #[test]
    fn oversized_requests_return_413() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let mut raw = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: ").into_bytes();
        raw.extend(std::iter::repeat_n(b'a', 9000));
        let response = send_raw(port, &raw);
        assert_eq!(status_code(&response), 413);
        assert_eq!(json_body(&response)["error"]["code"], "request_too_large");

        // JSON 体上限：仅声明超大 Content-Length 就应 413（不读取 body，避免内存放大）。
        let raw = format!(
            "POST /api/v1/ipc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/json\r\nX-Blushift-Confirm: true\r\n\
             Content-Length: 2000000\r\nConnection: close\r\n\r\n"
        );
        let response = send_raw(port, raw.as_bytes());
        assert_eq!(status_code(&response), 413);
    }

    #[test]
    fn non_get_methods_on_read_endpoints_return_405_with_allow() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        for (method, path) in [
            ("POST", "/"),
            ("PUT", "/api/v1/health"),
            ("DELETE", "/api/v1/archive"),
            ("PATCH", "/api/v1/archive/whatever"),
        ] {
            let response = send(port, method, path, Some(TOKEN));
            assert_eq!(status_code(&response), 405, "{method} {path} 必须 405");
            assert!(response.contains("Allow:"), "{method} {path}");
        }
    }

    #[test]
    fn malformed_host_and_bad_request_line_return_400() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        let bad_host = format!(
            "GET / HTTP/1.1\r\nHost: bad host\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        );
        let response = send_raw(port, bad_host.as_bytes());
        assert_eq!(status_code(&response), 400);
        assert_eq!(json_body(&response)["error"]["code"], "bad_request");

        let broken = format!("BROKEN\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        let response = send_raw(port, broken.as_bytes());
        assert_eq!(status_code(&response), 400);
    }

    #[test]
    fn concurrent_requests_are_handled_on_independent_threads() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let mut threads = Vec::new();
        for _ in 0..8 {
            threads.push(std::thread::spawn(move || {
                let response = send(port, "GET", "/api/v1/health", Some(TOKEN));
                status_code(&response)
            }));
        }
        for thread in threads {
            assert_eq!(thread.join().expect("并发请求线程失败"), 200);
        }
    }

    #[test]
    fn port_conflict_returns_stable_bind_error() {
        // 先占住一个临时端口，再用同一端口启动服务：必须失败且错误码稳定。
        let blocker = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("占用临时端口失败");
        let port = blocker.local_addr().expect("读取临时端口失败").port();
        let _root = TempDir::new("webui-http-conflict");
        let error = match ServerHandle::start(ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: None,
            runtime: None,
            dry_run: false,
            assets: None,
            events: Arc::new(EventQueue::new()),
            port,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(AllowedMediaRoots::new()),
            smb_base_url: String::new(),
        }) {
            Ok(handle) => panic!("端口被占用时不应启动成功（实际监听 {}）", handle.port()),
            Err(error) => error,
        };
        assert!(error.contains("[WEBUI_BIND_FAILED]"), "错误码不稳定：{error}");
        drop(blocker);
    }

    #[test]
    fn stop_releases_port_and_is_idempotent() {
        let (_assets, _root, mut handle, _archive) = start_with_fixture();
        let port = handle.port();
        assert_eq!(status_code(&send(port, "GET", "/", None)), 200);

        handle.stop();
        handle.stop(); // 幂等

        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let refused = TcpStream::connect_timeout(&address, Duration::from_millis(500));
        assert!(refused.is_err(), "停止后端口必须不再接受连接");
    }

    #[test]
    fn archive_hook_errors_do_not_panic_the_server() {
        // 宿主 Archive 后端故障：列表应返回 hook 的 500 JSON，服务继续可用。
        let assets = fixture_assets();
        let handle = ServerHandle::start(ServerConfig {
            token: TOKEN.to_string(),
            archive_hook: Some(Arc::new(FailingArchiveHook)),
            runtime: None,
            dry_run: false,
            assets: Some(AssetSource::Dir(assets.path().to_path_buf())),
            events: Arc::new(EventQueue::new()),
            port: 0,
            bind_mode: BindMode::Local,
            media_roots: Arc::new(AllowedMediaRoots::new()),
            smb_base_url: String::new(),
        })
        .expect("临时端口启动失败");
        let port = handle.port();

        let response = send(port, "GET", "/api/v1/archive", Some(TOKEN));
        assert_eq!(status_code(&response), 500);
        assert_eq!(json_body(&response)["error"]["code"], "archive_error");
        // 安全响应头仍由服务端统一附加。
        assert!(header_block(&response).contains("Cache-Control: no-store"));
        assert!(header_block(&response).contains("X-Frame-Options: DENY"));
        // 服务仍可响应页面/健康检查。
        assert_eq!(status_code(&send(port, "GET", "/", None)), 200);
        assert_eq!(status_code(&send(port, "GET", "/api/v1/health", Some(TOKEN))), 200);
    }

    #[test]
    fn archive_routes_return_501_when_hook_absent() {
        let (_root, handle) = start_without_assets();
        let port = handle.port();

        for (method, path) in [
            ("GET", "/api/v1/archive"),
            ("GET", "/api/v1/archive/card-1"),
        ] {
            let response = send(port, method, path, Some(TOKEN));
            assert_eq!(
                status_code(&response),
                501,
                "{method} {path} 未启用档案时必须是 501"
            );
            let json = json_body(&response);
            assert_eq!(json["ok"], false);
            assert_eq!(json["error"]["code"], "archive_disabled");
            assert_eq!(json["error"]["message"], "档案盒功能未启用");
            assert!(response.contains("Not Implemented"), "{response}");
        }

        // 写路由同样在鉴权/传输头之后返回 501（不是 500/404）。
        let update = send_json(
            port,
            "POST",
            "/api/v1/archive/card-1",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"title":"x"}"#,
            "",
        );
        assert_eq!(status_code(&update), 501);
        assert_eq!(json_body(&update)["error"]["code"], "archive_disabled");
    }

    #[test]
    fn embedded_or_dir_assets_served_without_tauri() {
        // 1) 目录来源：测试/`--web-dir` 路径不依赖任何宿主句柄。
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let shell = send(handle.port(), "GET", "/", None);
        assert_eq!(status_code(&shell), 200);
        assert!(body(&shell).contains(APP_MARKER));

        // 2) 编译期内嵌来源：本仓库构建了 app/dist 时应直接服务同一套 index.html。
        if crate::embedded_dist::has_assets() {
            let embedded = ServerHandle::start(ServerConfig {
                token: TOKEN.to_string(),
                archive_hook: None,
                runtime: None,
                dry_run: false,
                assets: Some(AssetSource::Embedded),
                events: Arc::new(EventQueue::new()),
                port: 0,
                bind_mode: BindMode::Local,
                media_roots: Arc::new(AllowedMediaRoots::new()),
                smb_base_url: String::new(),
            })
            .expect("内嵌资源实例启动失败");
            let response = send(embedded.port(), "GET", "/", None);
            assert_eq!(status_code(&response), 200, "{response}");
            let html = body(&response).to_ascii_lowercase();
            assert!(html.contains("<html"), "必须服务内嵌应用 shell");
            assert!(
                html.contains("data-blushift-webui=\"bridge\""),
                "内嵌 shell 也必须注入浏览器桥"
            );
            assert!(header_block(&response).contains("X-Content-Type-Options: nosniff"));
        }
    }

    #[test]
    fn host_and_origin_helpers_have_expected_semantics() {
        assert!(host_is_well_formed("127.0.0.1:17890"));
        assert!(host_is_well_formed("192.168.1.50:17890"));
        assert!(host_is_well_formed("blushift.local:17890"));
        assert!(host_is_well_formed("[::1]:17890"));
        assert!(!host_is_well_formed("bad host"));
        assert!(!host_is_well_formed("evil.example/.."));
        assert!(!host_is_well_formed("192.168.1.5:not-a-port"));

        assert!(host_is_loopback("127.0.0.1:17890"));
        assert!(host_is_loopback("localhost:17890"));
        assert!(host_is_loopback("[::1]:17890"));
        assert!(!host_is_loopback("192.168.1.5:17890"));

        assert!(origin_matches_host("http://127.0.0.1:17890", "127.0.0.1:17890"));
        assert!(origin_matches_host("https://blushift.local:17890", "Blushift.local:17890"));
        assert!(!origin_matches_host("http://evil.example", "127.0.0.1:17890"));
        assert!(!origin_matches_host("null", "127.0.0.1:17890"));
        assert!(!origin_matches_host("file:///tmp/x", "127.0.0.1:17890"));
    }

    #[test]
    fn error_code_helpers_are_stable() {
        assert_eq!(
            split_error_code("[MAKEMKV_RIP_BUSY] 已有任务"),
            ("makemkv_rip_busy".to_string(), "已有任务".to_string())
        );
        assert_eq!(
            split_error_code("plain failure"),
            ("command_failed".to_string(), "plain failure".to_string())
        );
        assert_eq!(
            normalize_content_type("text/html"),
            "text/html; charset=utf-8"
        );
        assert_eq!(normalize_content_type("image/png"), "image/png");
        assert!(has_file_extension("/assets/app.js"));
        assert!(!has_file_extension("/archive/card-1"));
        assert!(!has_file_extension("/archive/card.1/extra"));
        assert_eq!(
            query_pairs("limit=10&level=warn&query=hello%20world"),
            vec![
                ("limit".to_string(), "10".to_string()),
                ("level".to_string(), "warn".to_string()),
                ("query".to_string(), "hello world".to_string()),
            ]
        );
    }

    #[test]
    fn rest_read_aliases_require_token_and_get_method() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        for path in [
            "/api/v1/drives",
            "/api/v1/status",
            "/api/v1/events",
            "/api/v1/headless/settings",
            "/api/v1/logs",
        ] {
            let unauthorized = send(port, "GET", path, None);
            assert_eq!(status_code(&unauthorized), 401, "{path} 必须要求 token");
        }
        // 方法限制。
        let post_drives = send(port, "POST", "/api/v1/drives", Some(TOKEN));
        assert_eq!(status_code(&post_drives), 405);
        assert!(post_drives.contains("Allow: GET"));
        let get_rips = send(port, "GET", "/api/v1/rips", Some(TOKEN));
        assert_eq!(status_code(&get_rips), 405);
        assert!(get_rips.contains("Allow: POST"));
    }

    #[test]
    fn rest_write_aliases_require_json_confirm_and_token() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let body = serde_json::json!({
            "mode": "mkv",
            "request": { "outputDir": test_abs_path("x") }
        })
        .to_string();

        let no_token = send_json(
            port,
            "POST",
            "/api/v1/rips",
            None,
            "application/json",
            true,
            &body,
            "",
        );
        assert_eq!(status_code(&no_token), 401);

        let wrong_type = send_json(
            port,
            "POST",
            "/api/v1/rips",
            Some(TOKEN),
            "text/plain",
            true,
            &body,
            "",
        );
        assert_eq!(status_code(&wrong_type), 415);

        let no_confirm = send_json(
            port,
            "POST",
            "/api/v1/rips",
            Some(TOKEN),
            "application/json",
            false,
            &body,
            "",
        );
        assert_eq!(status_code(&no_confirm), 428);
        assert_eq!(json_body(&no_confirm)["error"]["code"], "confirm_required");

        let headless_no_confirm = send_json(
            port,
            "PUT",
            "/api/v1/headless/settings",
            Some(TOKEN),
            "application/json",
            false,
            r#"{"enabled":false}"#,
            "",
        );
        assert_eq!(status_code(&headless_no_confirm), 428);
    }

    #[test]
    fn rest_bound_commands_without_app_return_503() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        for path in ["/api/v1/drives", "/api/v1/status", "/api/v1/headless/settings"] {
            let response = send(port, "GET", path, Some(TOKEN));
            assert_eq!(status_code(&response), 503, "{path}");
            assert_eq!(json_body(&response)["error"]["code"], "webui_local_only");
        }

        let backup_body = serde_json::json!({
            "mode": "backup",
            "request": { "destination": test_abs_path("Backup") }
        })
        .to_string();
        let rips = send_json(
            port,
            "POST",
            "/api/v1/rips",
            Some(TOKEN),
            "application/json",
            true,
            &backup_body,
            "",
        );
        assert_eq!(status_code(&rips), 503);

        let cancel = send_json(
            port,
            "POST",
            "/api/v1/rips/cancel",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"kind":"backup","jobId":"job-1"}"#,
            "",
        );
        assert_eq!(status_code(&cancel), 503);
    }

    #[test]
    fn rest_write_validation_rejects_bad_mode_kind_and_relative_paths() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        let bad_mode = send_json(
            port,
            "POST",
            "/api/v1/rips",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"mode":"firmware"}"#,
            "",
        );
        assert_eq!(status_code(&bad_mode), 400);
        assert_eq!(json_body(&bad_mode)["error"]["code"], "invalid_mode");

        let bad_kind = send_json(
            port,
            "POST",
            "/api/v1/rips/cancel",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"kind":"player"}"#,
            "",
        );
        assert_eq!(status_code(&bad_kind), 400);
        assert_eq!(json_body(&bad_kind)["error"]["code"], "invalid_kind");

        let relative_mkv = send_json(
            port,
            "POST",
            "/api/v1/rips",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"mode":"mkv","request":{"outputDir":"relative/out"}}"#,
            "",
        );
        assert_eq!(status_code(&relative_mkv), 400);
        assert_eq!(json_body(&relative_mkv)["error"]["code"], "invalid_path");

        let relative_backup = send_json(
            port,
            "POST",
            "/api/v1/rips",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"mode":"backup","request":{"destination":"backup/relative"}}"#,
            "",
        );
        assert_eq!(status_code(&relative_backup), 400);

        let relative_settings = serde_json::to_string(&HeadlessSettings {
            output_dir: "rips/relative".into(),
            ..HeadlessSettings::default()
        })
        .expect("encode headless settings");
        let relative_headless = send_json(
            port,
            "PUT",
            "/api/v1/headless/settings",
            Some(TOKEN),
            "application/json",
            true,
            &relative_settings,
            "",
        );
        assert_eq!(status_code(&relative_headless), 400);
        assert_eq!(json_body(&relative_headless)["error"]["code"], "invalid_path");

        let relative_cover = send_json(
            port,
            "POST",
            "/api/v1/archive/card-1/cover",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"sourcePath":"cover.jpg"}"#,
            "",
        );
        assert_eq!(status_code(&relative_cover), 400);
        assert_eq!(json_body(&relative_cover)["error"]["code"], "invalid_path");
    }

    #[test]
    fn rest_logs_and_archive_paths_are_validated() {
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();

        let bad_limit = send(port, "GET", "/api/v1/logs?limit=many", Some(TOKEN));
        assert_eq!(status_code(&bad_limit), 400);
        assert_eq!(json_body(&bad_limit)["error"]["code"], "invalid_arguments");

        // 合法 limit：无运行期宿主也可读内存日志（本进程日志为空也是成功响应）。
        let logs = send(port, "GET", "/api/v1/logs?limit=5", Some(TOKEN));
        assert_eq!(status_code(&logs), 200);

        // 档案编辑：非法 ID → 404（不进入 store）。
        let bad_id = send_json(
            port,
            "POST",
            "/api/v1/archive/bad!id",
            Some(TOKEN),
            "application/json",
            true,
            r#"{"title":"x"}"#,
            "",
        );
        assert_eq!(status_code(&bad_id), 404);

        // 封面端点只接受 POST。
        let cover_get = send(port, "GET", "/api/v1/archive/card-1/cover", Some(TOKEN));
        assert_eq!(status_code(&cover_get), 405);
        assert!(cover_get.contains("Allow: POST"));

        // 未授权时 REST 写操作同样 401。
        let unauthorized = send_json(
            port,
            "POST",
            "/api/v1/archive/card-1",
            None,
            "application/json",
            true,
            "{}",
            "",
        );
        assert_eq!(status_code(&unauthorized), 401);
    }

    // ── GET /api/v1/events（浏览器事件轮询）──────────────────────────────────

    #[test]
    fn events_endpoint_requires_bearer_and_get() {
        let (_root, handle, _events) = start_with_events();
        let port = handle.port();

        let missing = send(port, "GET", "/api/v1/events", None);
        assert_eq!(status_code(&missing), 401);
        assert_eq!(json_body(&missing)["error"]["code"], "unauthorized");
        assert!(header_block(&missing).contains("WWW-Authenticate: Bearer"));

        let wrong = send(
            port,
            "GET",
            "/api/v1/events",
            Some("ffffffffffffffffffffffffffffffff"),
        );
        assert_eq!(status_code(&wrong), 401);
        assert_eq!(json_body(&wrong)["data"], Value::Null);

        let post = send(port, "POST", "/api/v1/events", Some(TOKEN));
        assert_eq!(status_code(&post), 405);
        assert!(post.contains("Allow: GET"));
    }

    #[test]
    fn events_endpoint_returns_empty_batch_when_no_events() {
        let (_root, handle, _events) = start_with_events();
        let port = handle.port();

        for path in [
            "/api/v1/events",
            "/api/v1/events?after=0",
            "/api/v1/events?after=42",
        ] {
            let response = send(port, "GET", path, Some(TOKEN));
            assert_eq!(status_code(&response), 200, "{path} 无事件也应 200");
            let body = json_body(&response);
            assert_eq!(body["ok"], true);
            assert_eq!(body["data"]["events"], serde_json::json!([]), "{path}");
            assert_eq!(body["data"]["latestSeq"], 0);
            assert_eq!(body["data"]["oldestSeq"], 0);
            assert_eq!(body["data"]["more"], false);
            assert_eq!(body["data"]["gap"], false);
        }
    }

    #[test]
    fn events_endpoint_filters_by_after_and_hides_non_whitelisted_events() {
        let (_root, handle, events) = start_with_events();
        let port = handle.port();
        assert!(
            events
                .push(
                    "bdrip://event",
                    serde_json::json!({ "jobId": "job-1", "phase": "ripping", "percent": 12.5 }),
                )
                .is_some()
        );
        assert!(
            events
                .push(
                    "evil://event",
                    serde_json::json!({ "secret": "must-not-leak" })
                )
                .is_none(),
            "非白名单事件不得入队"
        );
        assert!(
            events
                .push(
                    "disc://event",
                    serde_json::json!({ "kind": "inserted", "drive": "F" }),
                )
                .is_some()
        );
        assert!(
            events
                .push(
                    "makemkvbackup://event",
                    serde_json::json!({ "jobId": "job-2", "phase": "done", "percent": 100 }),
                )
                .is_some()
        );

        // 省略 after：不回放历史，只给最新游标（页面打开后从“现在”开始）。
        let tail = send(port, "GET", "/api/v1/events", Some(TOKEN));
        let data = json_body(&tail);
        assert_eq!(data["data"]["events"], serde_json::json!([]));
        assert_eq!(data["data"]["latestSeq"], 3);
        assert_eq!(data["data"]["oldestSeq"], 1);

        // after=1：只返回 seq 2/3，且 payload 原样、非白名单事件从未出现。
        let after_one = send(port, "GET", "/api/v1/events?after=1", Some(TOKEN));
        assert_eq!(status_code(&after_one), 200);
        let body = json_body(&after_one);
        assert!(body.to_string().find("must-not-leak").is_none());
        let returned = body["data"]["events"].as_array().expect("events 应为数组");
        assert_eq!(returned.len(), 2);
        assert_eq!(returned[0]["seq"], 2);
        assert_eq!(returned[0]["event"], "disc://event");
        assert_eq!(returned[1]["seq"], 3);
        assert_eq!(returned[1]["event"], "makemkvbackup://event");
        assert_eq!(returned[1]["payload"]["phase"], "done");
        assert_eq!(body["data"]["more"], false);
        assert_eq!(body["data"]["gap"], false);
        assert!(returned[0]["timestamp"].as_str().unwrap().ends_with('Z'));

        // 游标已到最新：空数组（短轮询语义）。
        let up_to_date = send(port, "GET", "/api/v1/events?after=3", Some(TOKEN));
        assert_eq!(
            json_body(&up_to_date)["data"]["events"],
            serde_json::json!([])
        );

        // 非法 after：400 稳定错误码，不返回队列内容。
        let bad = send(port, "GET", "/api/v1/events?after=abc", Some(TOKEN));
        assert_eq!(status_code(&bad), 400);
        assert_eq!(json_body(&bad)["error"]["code"], "invalid_arguments");
        let negative = send(port, "GET", "/api/v1/events?after=-1", Some(TOKEN));
        assert_eq!(status_code(&negative), 400);
    }

    #[test]
    fn events_endpoint_caps_batch_and_reports_gap_after_ring_trim() {
        let (_root, handle, events) = start_with_events();
        let port = handle.port();
        let total = super::super::events::MAX_QUEUED_EVENTS + 5;
        for index in 0..total {
            assert!(
                events
                    .push(
                        "bdrip://event",
                        serde_json::json!({ "jobId": format!("job-{index}"), "percent": index }),
                    )
                    .is_some()
            );
        }
        let response = send(port, "GET", "/api/v1/events?after=0", Some(TOKEN));
        assert_eq!(status_code(&response), 200);
        let body = json_body(&response);
        assert_eq!(
            body["data"]["events"]
                .as_array()
                .expect("events 应为数组")
                .len(),
            100
        );
        assert_eq!(body["data"]["more"], true, "积压超过单次上限应提示 more");
        assert_eq!(body["data"]["gap"], true, "最旧记录被淘汰应提示 gap");
        assert_eq!(body["data"]["oldestSeq"], 6);
        assert_eq!(body["data"]["latestSeq"], total as u64);
    }

    #[test]
    fn delayed_and_split_request_never_triggers_wouldblock_reset() {
        // 回归：Windows 上 non-blocking TcpListener accept 出的子 socket 默认继承
        // non-blocking；若 handle_connection 未调用 set_nonblocking(false)，连接后
        // 哪怕延迟 30ms 发头或在头/体之间分片都会立刻 WouldBlock → 断连 / curl (56)。
        let (_assets, _root, handle, _archive) = start_with_fixture();
        let port = handle.port();
        let host = format!("127.0.0.1:{port}");
        let body = br#"{"cmd":"host_capabilities","args":{}}"#;
        let head = format!(
            "POST /api/v1/ipc HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        for index in 0..5 {
            let mut stream =
                TcpStream::connect(("127.0.0.1", port)).expect("connect loopback failed");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set_read_timeout");
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .expect("set_write_timeout");
            // 故意等待服务端 accept 并进入 read_request 后再分片发送请求头与请求体。
            std::thread::sleep(Duration::from_millis(30));
            stream.write_all(head.as_bytes()).expect("write head");
            stream.flush().expect("flush head");
            std::thread::sleep(Duration::from_millis(30));
            stream.write_all(body).expect("write body");
            stream.flush().expect("flush body");

            let mut response = Vec::new();
            stream
                .read_to_end(&mut response)
                .unwrap_or_else(|e| panic!("分片请求 #{index} 读取失败（不应 WouldBlock 断连）：{e}"));
            let (resp_head, resp_body) =
                split_http_response(&response).expect("应收到完整 HTTP 响应头");
            assert_eq!(
                status_code(resp_head),
                401,
                "未带 Bearer 的延迟分片请求 #{index} 必须稳定返回 401，实际：{resp_head}"
            );
            assert_eq!(response_content_length(resp_head), Some(resp_body.len()));
        }
    }

    #[test]
    fn large_backpressure_response_never_aborts_on_wouldblock() {
        // 回归：响应体远超 Windows 回环默认发送缓冲区（>1 MiB）且客户端慢速读取时，
        // 阻塞模式 socket 必须等待背压写完，绝不可因 WouldBlock 中途截断。
        let (assets, _root, handle, _archive) = start_with_fixture();
        let payload_len = 1536 * 1024; // 1.5 MiB
        let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
        std::fs::write(assets.path().join("assets/backpressure.bin"), &payload)
            .expect("write 1.5MiB fixture");

        let port = handle.port();
        let req = format!(
            "GET /assets/backpressure.bin HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Connection: close\r\n\r\n"
        );
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set_read_timeout");
        stream.write_all(req.as_bytes()).expect("write req");
        stream.flush().expect("flush req");

        let mut received = Vec::with_capacity(payload_len + 1024);
        let mut chunk = [0u8; 32 * 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    received.extend_from_slice(&chunk[..n]);
                    // 轻微背压，迫使服务端 send 缓冲区填满并阻塞等待而不是 WouldBlock 失败。
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("1.5 MiB 背压响应中途出错：{e}"),
            }
        }
        let (resp_head, resp_body) =
            split_http_response(&received).expect("应收到完整 1.5 MiB 响应头");
        assert_eq!(status_code(resp_head), 200);
        assert_eq!(response_content_length(resp_head), Some(payload_len));
        assert_eq!(resp_body.len(), payload_len);
        assert_eq!(resp_body, payload.as_slice());
    }
}
