//! 播放器会话状态（M1）：持有唯一的 [`MpvController`]，供宿主命令层调用。
//!
//! 设计原则：
//! - 同一时间最多一个 mpv 会话；重新 `start` 会先优雅关闭旧会话。
//! - 所有命令只做参数转发与错误转字符串，播放逻辑留在 `mpv` 模块。
//! - 本模块**不自行启动 mpv**；`mpv_exe` 由前端/依赖探测提供（部署后来自 `deps\mpv\...`），
//!   命令层做路径白名单兜底（见 [`resolve_mpv_exe`]）。
//! - 不访问光驱；`url` 可以是 `bd://menu` / `bd://mpls/N` / 本地文件，由调用方决定。
//!
//! # 锁模型（R20 审查 Major 4 / R31 审查 Major 1）
//!
//! `MpvController` 自身是 `Send + Sync` 且内部细粒度加锁，本模块**不再用一把锁覆盖整个
//! 调用过程**：
//! - `session`: 只用于取/换 [`Session`] 槽位，持锁时间仅够 `Arc::clone` / `take`，**绝不**
//!   跨 `spawn` / 旧会话 `quit` / IPC 持锁（唯一例外：换会话时在锁内先停旧事件线程，只做
//!   有界 join，不碰 mpv IPC）；
//! - `start_lock`: 只串行化并发 `start`（防止双实例），`stop`/IPC/status 不参与；
//! - `epoch`: 会话世代计数。`stop()` 先递增世代再取槽位；`start()` 在**任何慢操作之前**
//!   捕获世代、拿到 `start_lock` 后立即复核（排队中的 start 因此可被 stop 取消，不会出现
//!   “stop 返回后又被装入”），并在关闭旧会话/`spawn`/挂回调/入槽前多次复核；
//! - `in_flight`: 在途控制器槽位。`start()` 在取走旧会话前先登记在途启动，并在**持
//!   `session` 短锁期间**把旧控制器挂进去：`stop()`（含 `RunEvent::Exit`）因此在「旧会话
//!   已换出、新会话未入槽」的整个窗口内都能取到控制器并回收进程，不存在 `session` 与
//!   `in_flight` 同时为空的孤儿窗口（R31 审查 Major 2）；
//! - `shutting_down`: 宿主退出标志（仅 `RunEvent::Exit` 置位）。置位后 `start()` 立即拒绝、
//!   已开始的启动在各复核点放弃并回收：宿主退出走 `std::process::exit`，之后再没有线程
//!   能执行 `quit`/`Drop`，因此必须抢在退出前把启动流程挡掉。
//!
//! 因此：任何卡住的 IPC（10s 超时）/ `start` 里的旧会话 `quit` / 新进程 `spawn` 都不会
//! 阻塞 `player_stop`（`stop` 只做「短锁取槽位 + 锁外 quit」）。
//!
//! # 前后端事件契约（R20 审查 Major 6）
//!
//! `start()` 成功后会启动轻量事件转发线程（单通道 `recv_timeout(25ms)`，不占主线程），
//! 订阅 mpv 全局事件并用 `observe_id` 过滤 `disc-menu-active` 属性，再通过 引擎事件总线
//! [`PLAYER_EVENT`]（事件名 `player://event`）推给前端；mpv 进程退出另经 `on_exit` 推送
//! `exit` 事件。所有事件 payload 都是 [`PlaybackEvent`]（`#[serde(tag = "kind")]`，字段
//! camelCase），当前 `kind` 取值：
//!
//! | kind | 附加字段 | 说明 |
//! |---|---|---|
//! | `startFile` | `playlistEntryId?`, `pid` | 开始加载媒体 |
//! | `fileLoaded` | `playlistEntryId?`, `pid` | 媒体加载完成（可开始 discnav/seek） |
//! | `endFile` | `reason`, `playlistEntryId?`, `fileError?`, `pid` | 播放结束；`reason` 为 `eof`/`stop`/`quit`/`error`/`redirect`/原样字符串 |
//! | `discMenuActive` | `active`, `pid` | `disc-menu-active` 变化；`active: null` = 当前源不可用（无盘/idle），UI 应显示“未进入菜单” |
//! | `exit` | `code?`, `pid` | mpv 进程退出（正常关窗/崩溃都可区分 `code`） |
//! | `shutdown` | `pid` | 收到 mpv `shutdown` 事件（随后通常还有 `exit`） |
//! | `disconnected` | `pid` | IPC 断开（管道关闭/mpv 退出） |
//!
//! 会话被 `stop`/新 `start` 替换时事件线程会先退出，避免旧会话事件污染新会话。
//! `player_status` 仍可作为兜底轮询：`version` 为启动时缓存的静态值（不每轮发 IPC），
//! 并新增 `exitCode` 以便前端区分正常关窗与异常崩溃。
//!
//! # 命令层输入白名单（R20 审查 Blocking 3 / R27 审查 Blocking 1）
//!
//! - `mpv_exe`：空串由后端 [`resolve_mpv_exe`] 经 `deps::mpv::locate` 解析；显式传入时必须是
//!   依赖目录（`%LOCALAPPDATA%\Blushift\deps\mpv\*` / `<exe>\data\deps\mpv\*`）、`locate`
//!   命中的 PATH 位置或 debug 构建的开发期 `.scratch/mpv-full/mpv.exe`，其它路径一律拒绝。
//!   解析顺序：先 `canonicalize`（解析符号链接/8.3 短名）再校验「文件名为 `mpv.exe` + 位于
//!   允许目录」，最后把普通盘符的 `\\?\` verbatim 前缀剥离成普通路径再交给 `Command`；
//! - `extra_args`：**白名单优先（默认拒绝）**。只允许 [`ALLOWED_EXTRA_OPTION_NAMES`] 里的
//!   `--选项[=值]`；选项名先按 mpv 规则规范化（小写、`_`→`-`、剥离 `--no-` 前缀、识别
//!   `-append/-add/-pre/-set/-toggle/-del/-remove/-clr` 列表修饰符与 `--{`/`--}` 分组标记），
//!   再与危险选项黑名单（IPC 管道/配置/脚本/写文件类）比对——后者只用于给出稳定的显式
//!   拒绝错误（白名单才是权威门）。同时拒绝 NUL、单 `-` 前缀、位置参数与 `--` 终止符
//!   （媒体 URL 由后端追加 `--` 分隔，见 `url`）；列表动作后缀只对真实列表选项
//!   （[`LIST_EXTRA_OPTION_NAMES`]）放行，其余只允许精确基名（R31 审查 Minor 5）；
//!   布尔选项的否定形式另由 [`ALLOWED_NEGATED_OPTION_NAMES`] 单独登记（如 `--no-config`
//!   收紧配置加载、`--no-osc` 关闭 OSC，见 R105）；
//! - `env`：只允许 `JAVA_HOME` / `LIBBLURAY_CP` / `LIBAACS_PATH` / `LIBBDPLUS_PATH` /
//!   `AACS_NO_CACHE`（大小写不敏感，规范化后只注入 mpv 子进程）；
//! - `url`：追加在 `--` 之后，`-` 开头的文件名不会被 mpv 当 CLI 选项解析；
//! - `per_file_opts`（`player_loadfile`）：键必须命中 [`ALLOWED_PER_FILE_OPTION_NAMES`]
//!   （白名单优先，写文件/脚本/配置/IPC 类显式拒绝），值只允许字符串/数字/布尔；`url` 同样
//!   做 NUL/长度校验（R31 审查 Major 3）；
//! - `player_set_property` 的属性名：归一后循环剥离 `options/` 与 `file-local-options/`
//!   前缀，再按危险属性表拒绝 IPC/日志/码流/脚本/配置类（R31 审查 Major 3）。
//!
//! # R82：自定义 mpv / 自定义配置目录（设置 → 启动前冒烟 → 失败回退）
//!
//! 随包 mpv 保持默认与兜底；`player_start` 在启动前调用 [`resolve_playback_launch`] 读取
//! `%LOCALAPPDATA%\Blushift\mpv-settings.json`（类型/持久化/冒烟在 [`deps::mpv_custom`]）：
//! - `useCustomMpv=false`（默认）→ 完全走 [`resolve_mpv_exe`] 的随包/依赖探测路径；
//! - `useCustomMpv=true` → **启动前**冒烟（路径/PE x64/`--no-config --version` 可执行且可解析/
//!   full 构建 jar 版本）；通过才用自定义 mpv，失败**回退随包**并写 `mpvFallbackWarning`，
//!   播放不阻断（设置页另有 `mpv_custom_smoke_test` 可单独测试并复制完整报告）；
//! - `mpvConfigDir` 独立于自定义 mpv：目录存在时启动参数加 `--config=yes --config-dir=<dir>`
//!   （配置设置先加载，本模块生成的 `base_args` 与请求级参数随后覆盖，关键参数不会被配置
//!   覆盖）；目录不存在只告警并回退默认（不传该参数）；
//! - `mpvExtraArgs` 仅在自定义 mpv 生效，且拒绝 IPC/配置/脚本/写文件/设备租约类选项；
//! - `player_status` 透出 `mpvExe` / `mpvSource` / `mpvVerified` / `mpvConfigDir` /
//!   `mpvFallbackWarning`（停止后保留最近一次启动的诊断）。
//!
//! `mpv_exe` 白名单仍然生效：自定义 mpv 路径只能通过**设置文件**（显式开关）进入，前端
//! `player_start` 的 `mpvExe` 参数不能指向任意程序。
//!
//! # 事件线程与取消（R27 审查 Major 2/3）
//!
//! 事件转发只用一个 `controller.events()` 全局通道 + 一个 `disc-menu-active` 属性订阅
//! （`observe_id` 过滤）：不再有「双通道竞态」可能静默吞掉 `Shutdown`/`Disconnected`。
//! 事件线程在会话**成功入槽前不转发任何事件**（arm 门控），避免被取消的 `start` 污染事件流；
//! 在途 `start` 拉起的控制器登记到 `in_flight` 槽位，`stop()`（含 `RunEvent::Exit`）可直接
//! 取消尚未入槽的进程；换会话时旧控制器也在 `session` 短锁内登记进同一槽位，因此「旧会话已
//! 换出、新会话未入槽」的窗口同样可回收（R31 审查 Major 2）。宿主在 `MpvController::spawn`
//! **进行中**被强杀仍有孤儿窗口，彻底兜底需 mpv 模块的 Windows Job Object（见 r20 §5.1 与
//! 本任务报告）。
//!
//! 所有阻塞调用（spawn/IPC/quit）都是同步函数，由宿主包装层放入其 blocking 线程池执行，
//! WebView2 UI 主线程不会被冻结（R20 审查 Blocking 2）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Serialize;

use crate::deps;
#[cfg(windows)]
use crate::disc::drives;
use crate::drive_lease::DriveLease;
use crate::mpv::{MpvController, MpvEvent};
use crate::runtime::{EngineRuntime, EventBus};

/// 播放器事件名（后端 push → 前端 `listen("player://event")`）。
pub const PLAYER_EVENT: &str = "player://event";

/// 事件转发线程单次等待事件的超时（也是 `EventPump` 停机/会话关闭的最大延迟）。
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// `disc-menu-active` 属性名（事件线程按对应的 `observe_id` 过滤）。
const DISC_MENU_PROPERTY: &str = "disc-menu-active";
/// `player_status` 返回的日志尾部行数。
const LOG_TAIL_LINES: usize = 20;
/// `extra_args` 数量上限（防止前端一次塞入过多参数）。
const MAX_EXTRA_ARGS: usize = 64;
/// 单个 `extra_args` 长度上限。
const MAX_ARG_LEN: usize = 4096;
/// `url` 长度上限（Windows 长路径上限级别）。
const MAX_URL_LEN: usize = 32 * 1024;
/// `env` 条目数上限。
const MAX_ENV_ENTRIES: usize = 16;
/// `env` 单值长度上限。
const MAX_ENV_VALUE_LEN: usize = 8 * 1024;
/// `env` 键+值总长度上限。
const MAX_ENV_TOTAL_LEN: usize = 16 * 1024;
/// `loadfile` per-file 选项数量上限（防止前端塞入整张配置表）。
const MAX_PER_FILE_OPTS: usize = 16;
/// `start()` 期间收到 `stop()` 时返回的统一错误（测试/前端可按前缀识别）。
const START_CANCELLED_ERROR: &str = "播放器启动已取消：启动期间收到停止请求";
/// 宿主已进入退出流程（`RunEvent::Exit` 已触发）时 `start()` 的拒绝错误。
///
/// 与 [`START_CANCELLED_ERROR`] 分开：这是「以后也不会再有会话」的终态，前端不必重试。
const SHUTTING_DOWN_ERROR: &str = "播放器正在退出：不再启动新的 mpv 会话";

/// `player_start` 允许注入 mpv 子进程的环境变量白名单（大小写不敏感）。
///
/// 这些都是 mpv / libbluray / AACS 运行时需要的路径或开关；`PATH`/`LD_PRELOAD` 等会改变
/// 子进程加载行为或任意注入的键一律拒绝。
pub(crate) const ALLOWED_PLAYER_ENV_KEYS: [&str; 5] = [
    "JAVA_HOME",
    "LIBBLURAY_CP",
    "LIBAACS_PATH",
    "LIBBDPLUS_PATH",
    "AACS_NO_CACHE",
];

/// `extra_args` 允许的选项名（规范化后比较：小写、`_`→`-`、已剥离 `--no-` 前缀）。
///
/// **白名单优先（默认拒绝）**：不在本表的 `--选项` 一律拒绝，新增前端能力需在此显式登记。
/// 覆盖现有前端契约（`--disc-menu` / `--bluray-device` / `--vo` / `--audio` 等）与无头测试
/// 参数（`--vo=null` / `--audio=no` / `--video=no`）；`--config` 只允许 `--no-config` 收紧
/// 形式（见 [`ALLOWED_NEGATED_OPTION_NAMES`]），避免重新加载用户配置/脚本。
const ALLOWED_EXTRA_OPTION_NAMES: [&str; 22] = [
    "disc-menu",
    "bluray-device",
    "dvd-device",
    "cdrom-device",
    "start",
    "vo",
    "ao",
    "audio",
    "video",
    "hwdec",
    "gpu-api",
    "aid",
    "sid",
    "vid",
    "alang",
    "slang",
    "volume",
    "mute",
    "pause",
    "fullscreen",
    "audio-exclusive",
    "audio-spdif",
];

/// 仅允许以「否定形式」出现的选项（`--no-<name>` 不带 `=值`）。
///
/// - `config`：`--no-config` 是安全收紧（禁止加载用户配置）；`--config=...` 会加载任意
///   配置/脚本，一律拒绝；
/// - 其余是白名单里的布尔选项：`--no-audio` 等价 `--audio=no`，无安全影响；
/// - `osc`（R105）：光盘/BDMV 菜单播放显式传 `--no-osc`，关闭 mpv 的屏幕控制器（OSC），
///   避免鼠标移动在菜单画面上弹出进度条/控制条。只放行否定形式（`--no-osc`）；
///   `--osc=no` / `--osc` 未登记在 [`ALLOWED_EXTRA_OPTION_NAMES`]，仍按未知参数拒绝。
const ALLOWED_NEGATED_OPTION_NAMES: [&str; 8] = [
    "config",
    "audio",
    "video",
    "mute",
    "pause",
    "fullscreen",
    "osc",
    "osd-bar",
];

/// mpv 列表选项的动作后缀（mpv CLI：列表选项支持 `-append/-add/-pre/-set/...`）。
///
/// 危险选项名即使带这些后缀也必须被识别（如 `--scripts-append=...`、`--input-ipc-server-add=`），
/// 不能只做完整名精确匹配（R27 审查 Blocking 1）。
const LIST_OPTION_SUFFIXES: [&str; 8] = [
    "-append", "-add", "-pre", "-set", "-toggle", "-del", "-remove", "-clr",
];

/// 真正的 mpv **列表选项**：只有它们接受 [`LIST_OPTION_SUFFIXES`] 动作后缀。
///
/// R31 审查 Minor 5：旧实现让全部白名单项都匹配去后缀根名，`--bluray-device-clr` /
/// `--volume-add=1` 这类对非列表选项无意义的形式也能通过；现在除本表外的白名单项只允许
/// 精确基名，列表动作还必须带 `=值`（`validate_extra_arg` 校验）。
const LIST_EXTRA_OPTION_NAMES: [&str; 4] = ["alang", "slang", "vo", "ao"];

/// `extra_args` 禁止的选项名（规范化后比较；白名单之外的兜底显式拒绝，含明确错误信息）。
///
/// - `input-ipc-server` / `input-ipc-client`：会覆盖 mpv 模块生成的随机无鉴权管道；
/// - `config` / `config-file` / `config-dir` / `include` / `use-filedir-conf`：从任意路径
///   加载配置（配置里又能 `script=`，等价任意代码执行）；
/// - `script` / `scripts` / `script-opts` / `load-scripts`：直接执行 Lua 脚本；
/// - `input-conf`：输入配置可绑定 `run` 命令，等价任意命令执行；
/// - `log-file` / `stream-dump` / `stream-record` / `dump-stats`：把日志/码流/统计数据写到
///   任意路径（任意写入）；
/// - `o`：mpv 的 `--log-file` 短别名（同样可写任意路径）；
/// - `watch-later-directory`：指定 watch-later 目录（mpv 会在其中写 resume 文件）。
///
/// 本表是**唯一**权威黑名单：`--no-<name>` 形式与 [`FORBIDDEN_PROPERTY_NAMES`] 都由它派生
/// （R31 审查 Minor 5：原先 `FORBIDDEN_NO_OPTION_NAMES` 是手工维护的第二张表，漏了 4 项）。
const FORBIDDEN_OPTION_NAMES: [&str; 18] = [
    "input-ipc-server",
    "input-ipc-client",
    "config",
    "config-file",
    "config-dir",
    "include",
    "use-filedir-conf",
    "script",
    "scripts",
    "script-opts",
    "load-scripts",
    "input-conf",
    "log-file",
    "stream-dump",
    "stream-record",
    "dump-stats",
    "watch-later-directory",
    "o",
];

/// 判断规范化后的选项名是否命中危险黑名单（`extra_args` 与 `loadfile` per-file 选项共用）。
///
/// `--no-<name>` 与普通形式共用同一张表，唯一例外是 `config`：`--no-config` 是**安全**的
/// 收紧形式（禁止加载用户配置），而 `--no-input-ipc-server` 会让 IPC 失效（start 白等 15s
/// 后超时），照常拒绝。
fn is_forbidden_option_name(negated: bool, name: &str) -> bool {
    FORBIDDEN_OPTION_NAMES.contains(&name) && !(negated && name == "config")
}

/// `player_set_property` 拒绝的属性名（规范化后比较：小写、去可选 `options/` /
/// `file-local-options/` 前缀、`_`→`-`）。
///
/// 启动期与 [`FORBIDDEN_OPTION_NAMES`] 共用同一张危险名表（R31 审查 Major 3：补上
/// `file-local-options/` 前缀改写路径）。IPC 管道无鉴权，运行期改写 `input-ipc-server` 会让
/// 启动期白名单失效；日志/码流落盘属性等价任意文件写入；脚本/配置类属性等价任意代码执行。
const FORBIDDEN_PROPERTY_NAMES: [&str; 18] = FORBIDDEN_OPTION_NAMES;

/// `loadfile` per-file 选项（mpv 第四参数）白名单（R31 审查 Major 3）。
///
/// per-file 选项在整个文件生命周期内覆盖对应全局选项，安全边界与 `set_property` 同级：
/// 只允许播放/光盘设备相关选项；白名单之外的键（含 `script-opts`/`stream-record` 等脚本、
/// 配置、写文件类）一律显式拒绝。值只允许字符串/数字/布尔（mpv 只接受字符串值，`mpv`
/// 模块负责把标量规范化）。
const ALLOWED_PER_FILE_OPTION_NAMES: [&str; 10] = [
    "bluray-device",
    "dvd-device",
    "cdrom-device",
    "disc-menu",
    "start",
    "aid",
    "sid",
    "vid",
    "alang",
    "slang",
];

/// 允许的 mpv 可执行文件名（大小写不敏感；Unix 系统 mpv 无 `.exe` 后缀）。
#[cfg(windows)]
const MPV_EXE_NAME: &str = "mpv.exe";
#[cfg(not(windows))]
const MPV_EXE_NAME: &str = "mpv";
/// `mpv_exe` 路径长度上限。
const MAX_MPV_EXE_PATH_LEN: usize = 4096;
/// 普通（非 `\\?\` 前缀）Windows 路径长度上限（MAX_PATH）。超过时保留 verbatim 前缀。
#[cfg(windows)]
const MAX_PLAIN_PATH_LEN: usize = 260;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // 业务上不应中毒；中毒时取回数据继续（避免一次 panic 让后续状态查询全部不可用）。
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// 播放器事件推送出口（生产实现为 [`EnginePlaybackEventSink`]；测试可注入空/记录实现）。
pub trait PlaybackEventSink: Send + Sync + 'static {
    fn emit(&self, event: PlaybackEvent);
}

/// 引擎事件总线推送实现：统一事件名 [`PLAYER_EVENT`]，payload 为 [`PlaybackEvent`]。
pub struct EnginePlaybackEventSink {
    events: Arc<EventBus>,
}

impl EnginePlaybackEventSink {
    pub fn new(events: Arc<EventBus>) -> Self {
        Self { events }
    }
}

impl PlaybackEventSink for EnginePlaybackEventSink {
    fn emit(&self, event: PlaybackEvent) {
        // 推送失败不致命（窗口已关闭/前端未监听）；不写日志避免事件刷屏。
        self.events.emit(PLAYER_EVENT, &event);
    }
}

/// 推给前端的播放器事件（`#[serde(tag = "kind")]`，字段 camelCase）。
///
/// 契约见模块文档；`pid` 用于前端在“旧会话退出事件”到达时判断是否属于当前会话。
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PlaybackEvent {
    /// 开始加载媒体。
    StartFile {
        playlist_entry_id: Option<u64>,
        pid: u32,
    },
    /// 媒体加载完成。
    FileLoaded {
        playlist_entry_id: Option<u64>,
        pid: u32,
    },
    /// 播放结束（`reason` 为 mpv `end-file` 原因字符串）。
    EndFile {
        reason: String,
        playlist_entry_id: Option<u64>,
        file_error: Option<String>,
        pid: u32,
    },
    /// `disc-menu-active` 属性变化；`active: None` = 当前源不可用（无盘/idle）。
    DiscMenuActive { active: Option<bool>, pid: u32 },
    /// mpv 进程退出（含 exit code；正常关窗与异常崩溃可区分）。
    Exit { code: Option<i32>, pid: u32 },
    /// 收到 mpv `shutdown` 事件。
    Shutdown { pid: u32 },
    /// mpv IPC 断开。
    Disconnected { pid: u32 },
}

/// 播放器当前状态快照（前端轮询/事件推送）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerStatus {
    /// mpv 进程是否存活。
    pub running: bool,
    /// IPC 是否仍连通。
    pub connected: bool,
    /// mpv 进程 id（未运行时 None）。
    pub pid: Option<u32>,
    /// mpv 版本（`start` 成功时读一次并缓存，轮询不再发 IPC）。
    pub version: Option<String>,
    /// mpv 退出码（仍在运行/尚无会话时 None；进程退出后保留最后值）。
    pub exit_code: Option<i32>,
    /// 最近日志尾部（最多 20 行，`[out]`/`[err]` 前缀）。
    pub log_tail: Vec<String>,
    /// 当前会话持有的光驱盘符（R56 设备租约；本地文件/无盘播放为 `None`）。
    ///
    /// 前端据此判断「弹盘时是否正在播放该盘」，并展示占用中的光驱。
    pub media_drive: Option<char>,
    /// R82：实际使用的 `mpv.exe` 路径（自定义 mpv / 随包解析结果；停止后保留最近一次）。
    pub mpv_exe: Option<String>,
    /// R82：mpv 来源：`bundled`（随包/依赖探测）或 `custom`（用户自定义）。
    pub mpv_source: Option<String>,
    /// R82：自定义 mpv 兼容性冒烟是否通过。
    ///
    /// `None` = 使用随包 mpv（不适用）；`Some(true)` = 自定义 mpv 冒烟通过；
    /// `Some(false)` = 自定义 mpv 冒烟失败/设置无效，**已回退随包**（见 `mpvFallbackWarning`）。
    pub mpv_verified: Option<bool>,
    /// R82：实际生效的自定义配置目录（`None` = 未使用；目录不存在时回退默认且不传该参数）。
    pub mpv_config_dir: Option<String>,
    /// R82：自定义 mpv 失败回退随包、或设置读取失败时的警告（`None` = 无）。
    pub mpv_fallback_warning: Option<String>,
}

impl PlayerStatus {
    fn stopped() -> Self {
        Self {
            running: false,
            connected: false,
            pid: None,
            version: None,
            exit_code: None,
            log_tail: Vec::new(),
            media_drive: None,
            mpv_exe: None,
            mpv_source: None,
            mpv_verified: None,
            mpv_config_dir: None,
            mpv_fallback_warning: None,
        }
    }
}

/// R82：mpv 来源（启动诊断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchSource {
    /// 随包/依赖探测解析到的 mpv（默认与兜底路径）。
    Bundled,
    /// 用户显式启用的自定义 mpv（冒烟通过后才会出现）。
    Custom,
}

impl LaunchSource {
    /// 稳定小写标签（`player_status.mpvSource` 契约）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::Custom => "custom",
        }
    }
}

/// R82：一次启动实际使用的 mpv 与附加参数（[`resolve_playback_launch_with`] 解析结果）。
///
/// 该结构是「命令层 → 播放会话」的唯一启动规格：`exe` 已通过冒烟/白名单校验，
/// `config_dir` 已确认存在（否则为 `None` 并带 `config_warning`），`extra_args` 仅自定义
/// mpv 生效且已通过附加参数白名单校验。
#[derive(Debug, Clone)]
pub struct ResolvedLaunch {
    /// 实际要启动的 `mpv.exe`（自定义路径或随包解析路径）。
    pub exe: PathBuf,
    /// mpv 来源。
    pub source: LaunchSource,
    /// 自定义 mpv 冒烟是否通过；随包为 `None`。
    pub verified: Option<bool>,
    /// 实际生效的自定义配置目录（存在才生效）。
    pub config_dir: Option<PathBuf>,
    /// 配置目录被忽略/不存在时的警告。
    pub config_warning: Option<String>,
    /// 自定义 mpv 附加参数（仅 [`LaunchSource::Custom`] 生效）。
    pub extra_args: Vec<String>,
    /// 自定义 mpv 失败回退随包、或设置读取失败时的警告。
    pub fallback_warning: Option<String>,
    /// 自定义 mpv 冒烟记录的版本（自定义成功时；随包为 `None`，运行期版本以 IPC 读取为准）。
    pub custom_version: Option<String>,
}

impl ResolvedLaunch {
    /// 自定义 mpv / 配置目录相关的**附加命令行参数**（追加在 mpv 模块 `base_args` 之后、
    /// 请求级 `extra_args` 之前）。
    ///
    /// - 配置目录：`--config=yes --config-dir=<dir>`（`base_args` 默认 `--config=no`，后者
    ///   覆盖前者；配置文件的设置仍会被随后的命令行参数覆盖，见 `docs/COMMAND-CONTRACT.md`）；
    /// - 自定义 mpv 附加参数：仅自定义来源生效（随包兜底保持默认，最大化启动成功率）。
    fn cli_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(dir) = &self.config_dir {
            args.push("--config=yes".to_string());
            args.push(format!("--config-dir={}", dir.display()));
        }
        if self.source == LaunchSource::Custom {
            args.extend(self.extra_args.iter().cloned());
        }
        args
    }

    /// 转成可序列化诊断快照（写入 `player_status` 与最近一次启动记录）。
    fn info(&self) -> LaunchInfo {
        LaunchInfo {
            mpv_exe: self.exe.display().to_string(),
            mpv_source: self.source.as_str().to_string(),
            mpv_verified: self.verified,
            mpv_config_dir: self
                .config_dir
                .as_ref()
                .map(|dir| dir.display().to_string()),
            mpv_fallback_warning: compose_launch_warning(self),
        }
    }
}

/// 把「回退警告 + 配置目录警告」合并成一条可展示/复制的诊断警告。
fn compose_launch_warning(launch: &ResolvedLaunch) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(warning) = launch.fallback_warning.as_deref() {
        parts.push(warning.to_string());
    }
    if let Some(warning) = launch.config_warning.as_deref() {
        parts.push(warning.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("；"))
    }
}

/// 会话/最近一次启动的 mpv 诊断信息（`player_status` 直接透出）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LaunchInfo {
    mpv_exe: String,
    mpv_source: String,
    mpv_verified: Option<bool>,
    mpv_config_dir: Option<String>,
    mpv_fallback_warning: Option<String>,
}

impl LaunchInfo {
    /// 写入状态快照的 R82 字段。
    fn apply_to(&self, status: &mut PlayerStatus) {
        status.mpv_exe = Some(self.mpv_exe.clone());
        status.mpv_source = Some(self.mpv_source.clone());
        status.mpv_verified = self.mpv_verified;
        status.mpv_config_dir = self.mpv_config_dir.clone();
        status.mpv_fallback_warning = self.mpv_fallback_warning.clone();
    }
}

/// 一个播放会话：控制器 + 缓存的静态版本 + R82 启动诊断 + 事件转发线程。
struct Session {
    /// 单调会话 id（与 `media_lease` 槽位里的租约绑定；旧会话的退出回调据此避免误删新租约）。
    session_id: u64,
    /// 本会话启动时捕获的会话世代（R84 WARN2：`stop()` 只释放「不晚于本次 stop 起点的
    /// 世代」的租约，stop 期间由新代次 `start` 安装的租约不受旧 stop 影响）。
    epoch: u64,
    controller: Arc<MpvController>,
    version: Option<String>,
    /// R82：本次会话实际使用的 mpv 路径/来源/配置目录/冒烟结果。
    launch: LaunchInfo,
    events: EventPump,
}

impl Session {
    fn status(&self, media_drive: Option<char>) -> PlayerStatus {
        snapshot(
            &self.controller,
            self.version.clone(),
            media_drive,
            Some(&self.launch),
        )
    }

    /// 先停止事件转发（保证 `stop` 返回后不再有新事件投递），再关闭 mpv 进程。
    fn shutdown(self) -> Result<(), String> {
        let Session {
            controller, events, ..
        } = self;
        // `EventPump::Drop`：置停止信号（未 arm 时直接放行线程）+ 有界 join。
        drop(events);
        controller.quit().map_err(|err| err.to_string())
    }
}

/// 事件转发线程：停止信号 + arm 门控 + 句柄。
///
/// R27 审查 Major 2：事件源收敛为**单个** `MpvEvent` 通道（[`MpvController::events`] 全局事件
/// 流），`disc-menu-active` 通过 `observe_id` 在同一通道里过滤——不存在「两条通道各收一份
/// 终态事件、先读的通道还来得及转发就被另一条 return 吞掉」的竞态。
///
/// R27 审查 Major 3：线程启动后先等 `arm` 信号，会话成功入槽前不转发任何事件：被取消的
/// `start` 不会把 `DiscMenuActive`/`StartFile`/`Exit` 推给前端；入槽前已到达的事件仍在
/// mpsc 队列里，arm 后按序补发（不丢 `disc-menu-active` 首帧）。
struct EventPump {
    stop: Arc<AtomicBool>,
    /// 解除事件转发门控的发送端；`None` = 已 arm 或已中止。
    arm: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl EventPump {
    fn spawn(
        controller: &Arc<MpvController>,
        sink: Arc<dyn PlaybackEventSink>,
    ) -> Result<Self, String> {
        // 先建全局订阅再发 `observe_property`：不漏 mpv 立即补发的 `disc-menu-active` 首帧。
        let lifecycle = controller.events();
        // 属性观察失败（理论上不会）不阻塞播放：仍可用全局事件流 + `player_status` 轮询兜底。
        let observe_id = controller.ipc().observe_property(DISC_MENU_PROPERTY).ok();
        let pid = controller.process_id();
        // R122???????? disc-menu-active ???? OSC?
        let osc_controller = Arc::clone(controller);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let (arm, armed) = std::sync::mpsc::channel();
        let thread = thread::Builder::new()
            .name("player-events".to_string())
            .spawn(move || {
                play_event_pump_loop(
                    lifecycle,
                    observe_id,
                    sink,
                    thread_stop,
                    armed,
                    pid,
                    Some(osc_controller),
                )
            })
            .map_err(|err| format!("启动播放器事件转发线程失败: {err}"))?;
        Ok(Self {
            stop,
            arm: Some(arm),
            thread: Some(thread),
        })
    }

    /// 会话成功入槽后解除事件转发门控（此前到达的事件在通道里排队，不向外推送）。
    fn arm(&mut self) {
        if let Some(sender) = self.arm.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for EventPump {
    fn drop(&mut self) {
        // 1) 置停止信号；2) 丢弃 arm 发送端（未 arm 的线程从 recv 立即返回并退出）；
        // 3) 有界 join（事件循环最多阻塞 EVENT_POLL_INTERVAL）。Drop 只执行一次，天然幂等。
        self.stop.store(true, Ordering::Release);
        self.arm = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 事件转发主循环（独立线程；只做事件转换/推送，不访问播放器锁）。
///
/// 输入是**单一**全局事件流：生命周期事件直接转发，`disc-menu-active` 的
/// `PropertyChange` 用 `observe_id` 精确过滤；`Shutdown`/`Disconnected` 一定先 `emit` 再退出。
/// R122??? disc-menu-active ???? OSC ????
///
/// - true?????/???? ? ?? OSC??????????
/// - false ????? true???/???? ? ?? OSC?
/// - false ????? true?menu ?????? ? ?? None????????????????
fn osc_visibility_after_menu_event(menu_active: bool, menu_ever_active: &mut bool) -> Option<bool> {
    if menu_active {
        *menu_ever_active = true;
        Some(false)
    } else if *menu_ever_active {
        Some(true)
    } else {
        None
    }
}

fn play_event_pump_loop(
    lifecycle: Receiver<MpvEvent>,
    observe_id: Option<u64>,
    sink: Arc<dyn PlaybackEventSink>,
    stop: Arc<AtomicBool>,
    arm: Receiver<()>,
    pid: u32,
    osc_controller: Option<Arc<MpvController>>,
) {
    // 门控：会话入槽前不转发；若 `EventPump` 在 arm 前被 Drop（会话被取消），
    // 发送端被丢弃 → recv 返回 Err → 线程直接退出，前端不会收到任何会话事件。
    match arm.recv() {
        Ok(()) => {}
        Err(_) => return,
    }
    // R122?menu ??? disc-menu-active ?? false??????? true???????
    // ??????? true ?? false????????/??????? false ???? OSC ???
    let mut menu_ever_active = false;

    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match lifecycle.recv_timeout(EVENT_POLL_INTERVAL) {
            Ok(MpvEvent::StartFile { playlist_entry_id }) => {
                sink.emit(PlaybackEvent::StartFile {
                    playlist_entry_id,
                    pid,
                });
            }
            Ok(MpvEvent::FileLoaded { playlist_entry_id }) => {
                sink.emit(PlaybackEvent::FileLoaded {
                    playlist_entry_id,
                    pid,
                });
            }
            Ok(MpvEvent::EndFile {
                reason,
                playlist_entry_id,
                file_error,
            }) => {
                // R116：mpv 报文件级错误（解码/网络/BD-J 等）时入全局日志；正常结束不刷日志。
                if let Some(error) = &file_error {
                    crate::logging::record_warn(
                        "player",
                        format!("mpv end-file 报错（reason={}）：{error}", reason.as_str()),
                    );
                }
                sink.emit(PlaybackEvent::EndFile {
                    reason: reason.as_str().to_string(),
                    playlist_entry_id,
                    file_error,
                    pid,
                });
            }
            Ok(MpvEvent::Shutdown) => {
                // 先转发终态事件再退出（R27 Major 2：终态事件不得被静默吞掉）。
                sink.emit(PlaybackEvent::Shutdown { pid });
                return;
            }
            Ok(MpvEvent::Disconnected) => {
                sink.emit(PlaybackEvent::Disconnected { pid });
                return;
            }
            Ok(MpvEvent::PropertyChange {
                id,
                name: event_name,
                data,
            }) if event_name == DISC_MENU_PROPERTY
                && observe_id.is_none_or(|wanted| wanted == id) =>
            {
                let active = flag_value(&data);
                // R122???????? OSC????????/????/???????????
                // ???????????????????? null ?? flag_value ????
                if let Some(menu_active) = active {
                    if let Some(controller) = osc_controller.as_ref() {
                        if let Some(want_osc) =
                            osc_visibility_after_menu_event(menu_active, &mut menu_ever_active)
                        {
                            let _ = controller.command_with_timeout(
                                serde_json::json!(["set_property", "osc", want_osc]),
                                Duration::from_millis(500),
                            );
                            // ????/?? mpv ? OSD ??????????????????
                            let _ = controller.command_with_timeout(
                                serde_json::json!(["set_property", "osd-bar", want_osc]),
                                Duration::from_millis(500),
                            );
                            crate::logging::record_debug(
                                "player",
                                format!(
                                    "disc-menu-active={menu_active}?menuEverActive={menu_ever_active}?? OSC {}",
                                    if want_osc { "??" } else { "??" }
                                ),
                            );
                        } else {
                            crate::logging::record_debug(
                                "player",
                                "disc-menu-active=false?????????????? ?? OSC ??",
                            );
                        }
                    }
                }
                sink.emit(PlaybackEvent::DiscMenuActive { active, pid });
            }
            Ok(_) => {
                // property-change（非本会话观察）/log-message/未建模事件不推前端，
                // 避免高频日志事件刷爆 WebView 通道。
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// 把 mpv 属性值解释为布尔标志：缺省/null → `None`（当前不可用），也兼容 `"yes"`/数字。
fn flag_value(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Bool(flag) => Some(*flag),
        serde_json::Value::Null => None,
        serde_json::Value::Number(number) => number.as_i64().map(|number| number != 0),
        serde_json::Value::String(text) => match text.as_str() {
            "yes" | "true" => Some(true),
            "no" | "false" => Some(false),
            _ => None,
        },
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => None,
    }
}

/// 播放器状态（`EngineRuntime`）：可廉价 clone，内部共享同一份会话槽位。
#[derive(Clone, Default)]
pub struct PlayerState {
    inner: Arc<PlayerInner>,
}

/// 会话绑定的播放设备租约（R60 Blocking 1）。
///
/// `session_id` 单调递增并与 [`Session::session_id`] 绑定：mpv **自主退出**（用户关窗/按 `q`/
/// 崩溃）时，退出回调只释放「本会话」的租约，不会误删随后新会话在同一光驱上复用的租约。
///
/// R84 WARN2：额外记录启动世代 `epoch`——`stop()` 只释放「本次 stop 开始前就已存在的世代」
/// 的租约；若新 `start` 在旧 `stop` 的 quit/取消窗口内完成安装（读到 stop 递增后的新世代），
/// 其租约 `epoch` 更新，旧 stop 结尾的清理不得把它一起取走（否则 mpv 仍在跑却放行同盘抓取）。
struct SessionLease {
    session_id: u64,
    /// 租约所属会话的启动世代（`start()` 第 0 步捕获；同盘 Reuse 改绑时同步更新）。
    epoch: u64,
    lease: DriveLease,
}

impl SessionLease {
    fn drive(&self) -> char {
        self.lease.drive()
    }
}

/// 取走指定会话的播放租约（只短锁 `media_lease`，**不碰 `session` 锁**）。
///
/// 返回的槽位在锁外 Drop 即释放；`session_id` 不匹配（旧会话回调/已被新会话复用）时不动。
fn take_session_lease(slot: &Mutex<Option<SessionLease>>, session_id: u64) -> Option<SessionLease> {
    let mut guard = lock(slot);
    let matched = guard
        .as_ref()
        .is_some_and(|current| current.session_id == session_id);
    if matched { guard.take() } else { None }
}

/// 释放指定会话的播放租约（锁外 Drop；幂等）。
fn release_session_lease(slot: &Mutex<Option<SessionLease>>, session_id: u64) {
    let taken = take_session_lease(slot, session_id);
    drop(taken);
}

/// 取走「启动世代不晚于 `max_epoch`」的旧会话播放租约（R84 WARN2；锁外 Drop）。
///
/// `stop()` 开始时记下递增前的世代 `max_epoch`：槽位里 `epoch <= max_epoch` 的租约都属于本次
/// stop 要收尾的旧会话/旧代次启动；而 stop 进行期间**新代次** `start`（读到递增后的世代）
/// 安装的租约 `epoch = max_epoch + 1` 必须原样保留，否则 mpv 仍在播放而光驱已被放行给抓取。
fn take_stale_session_lease(
    slot: &Mutex<Option<SessionLease>>,
    max_epoch: u64,
) -> Option<SessionLease> {
    let mut guard = lock(slot);
    let stale = guard
        .as_ref()
        .is_some_and(|current| current.epoch <= max_epoch);
    if stale { guard.take() } else { None }
}

/// 同盘 `Reuse` 重启前把租约绑定改到**新会话 id/世代**（R63 lease Major 1 / R84 WARN2）。
///
/// 必须在 `previous.quit()` 之前调用：旧 mpv 退出时 `on_exit` 会按旧 id 调
/// [`release_session_lease`]；若槽位仍是旧 id，就会把即将复用的租约提前释放，产生
/// 「`previous.quit()` → 步骤 4.5 重新 take」之间的无锁空窗（并发抓取/探测可抢占光驱）。
/// 返回是否真的改绑（盘符不匹配/槽位为空时不动，交由步骤 4.5 的防御分支处理）。
fn rebind_reuse_lease(
    slot: &Mutex<Option<SessionLease>>,
    session_id: u64,
    epoch: u64,
    drive: Option<char>,
) -> bool {
    let mut guard = lock(slot);
    if let Some(current) = guard.as_mut() {
        if current.session_id != session_id && drive == Some(current.drive()) {
            current.session_id = session_id;
            // R84 WARN2：世代一并改绑——新代次 start 复用的租约不得被旧代次 stop 的收尾释放。
            current.epoch = epoch;
            return true;
        }
    }
    false
}

/// R63 lease Major 1：同盘 `Reuse` 重启的租约早退守卫。
///
/// 重启时会在 `previous.quit()` **之前**把 `media_lease` 槽位的 `session_id` 改绑到新会话
/// （使旧会话迟到的 `on_exit` 不再命中该租约）；若启动随后在步骤 4.5 `take()` 之前提前
/// 返回（`stop()`/退出竞态），本守卫在 Drop 中取走并释放槽位里的租约，避免「无会话但仍占
/// 光驱」；正常流程在 `take()` 前 `disarm()`。
struct ReuseLeaseRollback<'a> {
    slot: &'a Mutex<Option<SessionLease>>,
    armed: bool,
}

impl ReuseLeaseRollback<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReuseLeaseRollback<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let taken = lock(self.slot).take();
        drop(taken);
    }
}

#[derive(Default)]
struct PlayerInner {
    /// 当前会话槽位：只在切换/取句柄时短暂持锁，**绝不**跨 spawn/quit/IPC 持锁。
    session: Mutex<Option<Session>>,
    /// 并发 `start` 串行锁（后一次 start 覆盖前一次）；`stop`/IPC/status 不参与。
    start_lock: Mutex<()>,
    /// 会话世代：`stop()` 递增，`start()` 安装会话前复核（见模块锁模型）。
    epoch: AtomicU64,
    /// 在途控制器槽位：从「换出旧会话」到「新会话入槽」全程持有可取消句柄（旧控制器 / 新
    /// 控制器），`stop()` 可据此回收进程（防宿主退出时孤儿 mpv，R27 Major 3 / R31 Major 2）。
    in_flight: Arc<InFlightStartSlot>,
    /// 宿主已进入退出流程（`RunEvent::Exit` 在 `stop()` 之前置位）。
    ///
    /// 单独于 `epoch` 存在：`RunEvent::Exit` 与排队中的 `start` 竞争时，若 start 在 `stop()`
    /// 递增世代**之后**才读取世代，仅靠 epoch 无法识别该次退出（R31 审查 Major 2）。
    shutting_down: AtomicBool,
    /// R56：当前会话持有的光驱设备租约（`None` = 本次播放不占光驱/未播放）。
    ///
    /// RAII：`stop()`/退出/会话被替换时移出并 Drop 释放；`start()` 安装新会话时在同一把
    /// 短锁内换入。锁序固定为 `session → media_lease`（`start` 入槽时先持 `session` 再取
    /// 本锁；`stop` 先取 `session` 槽位、释放后再取本锁），不会与 `start` 互锁。
    ///
    /// R60 Blocking 1：槽位内带 `session_id`；mpv 自主退出（关窗/`q`/崩溃）时 `on_exit`
    /// 回调与安装后补偿路径都会比对 `session_id` 并释放本会话租约，避免已死 PID 永久锁死
    /// 光驱。用 `Arc<Mutex<..>>` 是为了把槽位克隆进 `on_exit` 的 `'static` 回调。
    media_lease: Arc<Mutex<Option<SessionLease>>>,
    /// 单调会话 id（每次 `start()` 递增；绑定 [`SessionLease::session_id`]）。
    next_session_id: AtomicU64,
    /// R82：最近一次启动的 mpv 诊断（路径/来源/配置目录/冒烟结果）。
    ///
    /// 会话存在时以会话内快照为准；`stop()` 后保留最后值，便于播放页诊断「上一次实际用的
    /// 是哪个 mpv」而无需重新读设置。只在短锁内读写，不跨 spawn/quit。
    last_launch: Mutex<Option<LaunchInfo>>,
}

impl PlayerInner {
    /// 获取 `start_lock` 并复核「锁前捕获的世代」（R31 审查 Major 1）。
    ///
    /// 必须**先读世代再排队**：否则排队中的 start 拿到锁后读到的是 `stop()` 递增后的新
    /// 世代，会无视那次 stop 继续拉起 mpv。并发 start（无 stop）世代不变，保持「后者覆盖
    /// 前者」语义。
    fn acquire_start_serialization(&self, epoch: u64) -> Result<MutexGuard<'_, ()>, String> {
        let guard = lock(&self.start_lock);
        // 拿到锁后立即复核：排队期间可能收到 stop()，也可能宿主已开始退出。
        if self.start_cancelled(epoch) {
            return Err(self.cancelled_error());
        }
        Ok(guard)
    }

    /// `start()` 的取消条件：宿主已进入退出流程，或世代已被 `stop()` 递增。
    fn start_cancelled(&self, epoch: u64) -> bool {
        self.shutting_down.load(Ordering::SeqCst) || self.epoch.load(Ordering::SeqCst) != epoch
    }

    /// 退出流程已开始则拒绝启动（宿主即将 `std::process::exit`，新 spawn 的 mpv 没有回收机会）。
    fn ensure_not_shutting_down(&self) -> Result<(), String> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(SHUTTING_DOWN_ERROR.to_string());
        }
        Ok(())
    }

    /// 取消错误：退出流程中返回 [`SHUTTING_DOWN_ERROR`]，否则返回 [`START_CANCELLED_ERROR`]。
    fn cancelled_error(&self) -> String {
        if self.shutting_down.load(Ordering::SeqCst) {
            SHUTTING_DOWN_ERROR.to_string()
        } else {
            START_CANCELLED_ERROR.to_string()
        }
    }
}

// ─── 在途 start 取消登记（R27 审查 Major 3）─────────────────────────────────

/// `stop()` 可取消的在途会话句柄（生产实现为 [`MpvController`]；测试注入记录桩）。
trait InFlightSession: Send + Sync {
    /// 回收「尚未入槽 / 已被换出」的控制器（幂等；`quit` 内部有有界强杀兜底）。
    fn cancel_in_flight(&self);
}

impl InFlightSession for MpvController {
    fn cancel_in_flight(&self) {
        // 与 `Session::shutdown` 的区别：事件线程还没建/没入槽，这里只需回收进程本身。
        let _ = self.quit();
    }
}

/// 在途 `start` 的登记项（`stop()` 取走它并取消已拉起的控制器）。
struct PendingStart {
    epoch: u64,
    handle: Option<Arc<dyn InFlightSession>>,
}

/// 在途 `start` 登记槽位：持仓时间仅够读写一个 `Option`，**绝不**跨 spawn/quit 持锁。
#[derive(Default)]
struct InFlightStartSlot {
    current: Mutex<Option<PendingStart>>,
}

impl InFlightStartSlot {
    /// 登记本次在途启动；世代已变（`stop()` 先到）则拒绝。
    ///
    /// 登记在**取走旧会话之前**：`start()` 随后在 `session` 短锁内把旧控制器 `attach` 进来，
    /// 于是从「旧会话换出」到「新会话入槽」的整个窗口里 `stop()`（含 `RunEvent::Exit`）都能
    /// 取走句柄并回收进程，不存在 `session` 与 `in_flight` 同时为空的孤儿窗口（R31 Major 2）。
    fn register(
        self: &Arc<Self>,
        epoch: u64,
        epoch_counter: &AtomicU64,
    ) -> Result<PendingStartGuard, String> {
        let mut current = lock(&self.current);
        if epoch_counter.load(Ordering::SeqCst) != epoch {
            return Err(START_CANCELLED_ERROR.to_string());
        }
        // `start_lock` 保证同一时间只有一个在途 start；防御性清理异常残留。
        *current = Some(PendingStart {
            epoch,
            handle: None,
        });
        Ok(PendingStartGuard {
            slot: Arc::clone(self),
            epoch,
        })
    }

    /// 取走登记并返回控制器句柄（`stop()` 用；尚未登记到控制器时返回 `None`）。
    fn take_handle(self: &Arc<Self>) -> Option<Arc<dyn InFlightSession>> {
        lock(&self.current)
            .take()
            .and_then(|pending| pending.handle)
    }
}

/// 在途登记守卫：`start()` 成功入槽/失败返回时注销本次登记（Drop 覆盖所有退出路径）。
struct PendingStartGuard {
    slot: Arc<InFlightStartSlot>,
    epoch: u64,
}

impl PendingStartGuard {
    /// 把要由 `stop()` 兜底回收的控制器挂到本次登记（换会话时先挂旧控制器，spawn 后换成新
    /// 控制器）；返回 false = 登记已被 `stop()` 取走（启动应立即取消并自行回收控制器）。
    fn attach(&self, handle: Arc<dyn InFlightSession>) -> bool {
        let mut current = lock(&self.slot.current);
        match current.as_mut() {
            Some(pending) if pending.epoch == self.epoch => {
                pending.handle = Some(handle);
                true
            }
            _ => false,
        }
    }
}

impl Drop for PendingStartGuard {
    fn drop(&mut self) {
        let mut current = lock(&self.slot.current);
        // 只清理本次登记：不能被后续 start 的新登记顶掉。
        if current
            .as_ref()
            .is_some_and(|pending| pending.epoch == self.epoch)
        {
            *current = None;
        }
    }
}

// ─── `exit` 事件门控（R27 审查 Major 3）─────────────────────────────────────

/// `exit` 事件门控：仅在会话成功入槽后允许推送，且最多一次。
///
/// - `installed`：`start()` 在会话入槽（与 `stop()` 共用短锁）后打开；
/// - `emitted`：保证 `on_exit` 回调与「安装前已退出」的补偿推送只发一次。
///
/// 被取消/失败的 `start` 所拉起的 mpv 退出时不会污染前端事件流。
#[derive(Default)]
struct ExitEventGate {
    installed: AtomicBool,
    emitted: AtomicBool,
}

impl ExitEventGate {
    fn mark_installed(&self) {
        self.installed.store(true, Ordering::Release);
    }

    /// `on_exit` 回调路径：会话已入槽才推送（且只推一次）。
    fn emit_if_installed(&self, sink: &dyn PlaybackEventSink, code: Option<i32>, pid: u32) {
        if !self.installed.load(Ordering::Acquire) {
            return;
        }
        self.emit_once(sink, code, pid);
    }

    /// 安装后补偿：进程若在门控打开前已退出（`on_exit` 被吞），补发一次 `exit`。
    fn emit_if_already_exited(
        &self,
        sink: &dyn PlaybackEventSink,
        controller: &MpvController,
        pid: u32,
    ) {
        if controller.is_running() {
            return;
        }
        self.emit_once(sink, controller.exit_code(), pid);
    }

    fn emit_once(&self, sink: &dyn PlaybackEventSink, code: Option<i32>, pid: u32) {
        if self.emitted.swap(true, Ordering::AcqRel) {
            return;
        }
        // R116：mpv 进程退出入全局日志（非零退出码为 warn，便于播放失败排查）。
        match code {
            Some(0) => crate::logging::record_info(
                "player",
                format!("mpv 进程已退出（pid={pid}，退出码 0）"),
            ),
            Some(code) => crate::logging::record_warn(
                "player",
                format!("mpv 进程异常退出（pid={pid}，退出码 {code}）"),
            ),
            None => crate::logging::record_warn(
                "player",
                format!("mpv 进程已退出（pid={pid}，退出码未知）"),
            ),
        }
        sink.emit(PlaybackEvent::Exit { code, pid });
    }
}

/// 快照运行态归一（R27 审查 Nit 9）：只要已观察到退出码就不再报告运行中，
/// 避免前端收到 `running: true` + `exitCode: Some(..)` 并存的矛盾状态。
fn effective_running(detected_running: bool, exit_code: Option<i32>) -> bool {
    detected_running && exit_code.is_none()
}

/// 从控制器取状态快照（纯本地读取，不发 IPC；`is_running`/日志都是内存/短临界区）。
fn snapshot(
    controller: &MpvController,
    version: Option<String>,
    media_drive: Option<char>,
    launch: Option<&LaunchInfo>,
) -> PlayerStatus {
    let exit_code = controller.exit_code();
    // R27 审查 Nit 9：`is_running` 与 `exit_code` 是两次读取，中间存在「读 running 时还活着、
    // 读 exit_code 时已退出」的窗口。只要已观察到退出码就归一为未运行/无 pid。
    let running = effective_running(controller.is_running(), exit_code);
    let connected = running && controller.is_connected();
    let pid = running.then(|| controller.process_id());
    let mut status = PlayerStatus {
        running,
        connected,
        pid,
        version,
        exit_code,
        log_tail: log_tail(controller, LOG_TAIL_LINES),
        // R60 Blocking 1：仅在 `running == true` 时透出 `media_drive`——mpv 已退出但租约尚未
        // 回收（回调竞态）时，前端不得看到「已停止播放却仍占着 F:」的矛盾状态。
        media_drive: if running { media_drive } else { None },
        mpv_exe: None,
        mpv_source: None,
        mpv_verified: None,
        mpv_config_dir: None,
        mpv_fallback_warning: None,
    };
    if let Some(launch) = launch {
        launch.apply_to(&mut status);
    }
    status
}

/// 最近 `count` 行日志（`[out]`/`[err]` 前缀）。
///
/// 说明（R20 审查 Nit 11）：mpv 模块目前只暴露 `MpvController::logs()`（返回全部已格式化行），
/// 本模块文件范围不允许改 `mpv/`，因此仍只能「取全量再截尾」。已把独立 API 建议写进修复
/// 报告：在 `MpvController` 暴露 `log_tail(n)`（内部调已有 `LogBuffer::tail(n, None)`），
/// 即可零多余格式化/克隆；本函数届时只需换一行。
fn log_tail(controller: &MpvController, count: usize) -> Vec<String> {
    controller
        .logs()
        .into_iter()
        .rev()
        .take(count)
        .rev()
        .collect()
}

// ─── R56：播放设备解析与设备租约计划 ────────────────────────────────────────

/// `start()` 中的播放租约计划（R56）。
enum PlaybackLeasePlan {
    /// 本次启动不占光驱（本地文件/无盘 URL/idle）。
    None,
    /// 同一光驱的播放重启：沿用已持有的租约（不释放再申请，避免自我冲突窗口）。
    Reuse,
    /// 新申请的光驱租约（首次播放/换盘）。
    Fresh(DriveLease),
}

/// Windows 盘符解析（纯函数；所有平台编译，供 Linux 兼容回退）。
///
/// - `F` / `F:` / `F:\` / `F:/`（光驱根）；
/// - `F:\BDMV\index.bdmv` / `F:\backup\a.iso`（光驱上的子路径：mpv 仍会访问该盘设备，
///   与 `url = "F:\\a.mkv"` 同口径，必须占租约）；
/// - `\\.\F:` / `\\?\F:\...`（Win32 设备/verbatim 路径）；
/// - 拒绝相对路径/UNC/非字母盘符（HDD 上的路径即使能解析出盘符，也由调用方用
///   `is_optical` 过滤——只有光驱才申请设备租约）。
fn windows_drive_letter_from_path(value: &str) -> Option<char> {
    let trimmed = value.trim();
    let trimmed = trimmed
        .strip_prefix(r"\\.\")
        .or_else(|| trimmed.strip_prefix(r"\\?\"))
        .unwrap_or(trimmed);
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let rest = chars.as_str();
    if rest.is_empty() {
        return Some(first.to_ascii_uppercase());
    }
    let after_colon = rest.strip_prefix(':')?;
    if !after_colon.is_empty() && !after_colon.starts_with('\\') && !after_colon.starts_with('/') {
        return None;
    }
    Some(first.to_ascii_uppercase())
}

/// 从路径/设备值解析盘符（纯函数）：接受光驱根与**光驱上的子路径**。
///
/// Windows 语义见 [`windows_drive_letter_from_path`]。Linux 额外接受：
/// - `/dev/srN`（可带尾部 `/`）→ Linux 槽位字符（`'0'..='9'` / `'a'..='z'`）；
/// - `srN` / 裸槽位字符 `'0'..='9'` / `'a'..='z'`；
/// - 兼容回退：`F` / `F:` 等 Windows 盘符写法仍解析为 `'F'`（Linux GUI 兼容旧契约）。
///
/// 拒绝 Linux 设备上的子路径：`/dev/sr0/BDMV/...` 是目录/ISO 类播放，不占整设备租约。
fn drive_letter_from_path(value: &str) -> Option<char> {
    let trimmed = value.trim();
    #[cfg(not(windows))]
    {
        let root = trimmed.strip_suffix('/').unwrap_or(trimmed);
        let name = root.strip_prefix("/dev/").unwrap_or(root);
        if !name.starts_with('/') {
            if let Some(index) = blushift_core::linux_sys::sr_index_from_name(name) {
                return blushift_core::linux_sys::slot_char_for_sr(index);
            }
        }
        // 裸槽位字符（`0` / `a`）；`F` 等大写字母留给 Windows 兼容解析。
        let mut chars = root.chars();
        if let (Some(slot), None) = (chars.next(), chars.next()) {
            if blushift_core::linux_sys::sr_index_from_slot(slot).is_some() {
                return Some(slot);
            }
        }
    }
    windows_drive_letter_from_path(trimmed)
}

/// 从 `player_start` 的 `url`/`extra_args` 解析本次播放占用的光驱盘符（纯函数，测试注入
/// `is_optical`）。
///
/// 规则（R60 Major 4 修订）：
/// 1. `--bluray-device=…` / `--dvd-device=…`：**扫描全部参数取最后一个**（mpv 命令行里后者
///    覆盖前者；旧实现首个命中即返回会错租），值可为光驱根、光驱上的子路径（ISO/BDMV）或
///    `\\.\F:` 设备路径；仅当解析出的盘符确实是光驱（`GetDriveTypeW`）时占用租约；
/// 2. `url` 是本地绝对路径（`F:\BDMV\…` / `F:\`）时取盘符首段，同样要求是光驱；
///    普通硬盘上的视频/ISO 不占设备租约；
/// 3. `bd://`/`dvd://` 等协议 URL 且未显式给 `--*-device` 时无法确定具体光驱（mpv 自选默认
///    设备）→ 不申请租约；契约要求前端显式传设备参数（`DiscPanel` 已如此）。
fn playback_drive_with(
    url: &str,
    extra_args: Option<&[String]>,
    mut is_optical: impl FnMut(char) -> bool,
) -> Option<char> {
    // 1) 显式设备参数（最高优先级）：取**最后一个** `--bluray-device`/`--dvd-device`。
    if let Some(args) = extra_args {
        let mut explicit: Option<Option<char>> = None;
        for arg in args {
            let Some(rest) = arg.strip_prefix("--") else {
                continue;
            };
            let Some((name, value)) = rest.split_once('=') else {
                continue;
            };
            let normalized = name.to_ascii_lowercase().replace('_', "-");
            if normalized != "bluray-device" && normalized != "dvd-device" {
                continue;
            }
            explicit = Some(drive_letter_from_path(value));
        }
        if let Some(Some(drive)) = explicit {
            if is_optical(drive) {
                return Some(drive);
            }
            // 显式设备不是光驱（如 HDD 上的 ISO/BDMV 目录）：不占租约，继续按 url 兜底。
        }
    }

    // 2) 本地绝对路径（含光驱上的子路径）：取盘符首段，仅光驱才申请租约。
    let drive = drive_letter_from_path(url)?;
    is_optical(drive).then_some(drive)
}

/// 生产路径：解析播放设备盘符/槽位（只读设备类型/存在性，不访问介质，空托盘安全）。
pub(crate) fn playback_drive(url: &str, extra_args: Option<&[String]>) -> Option<char> {
    playback_drive_with(url, extra_args, is_optical_drive)
}

/// 槽位/盘符是否对应本机物理光驱（只读查询，不打开设备、不读盘）。
#[cfg(windows)]
fn is_optical_drive(drive: char) -> bool {
    drives::real_drive_type(drive) == drives::DRIVE_CDROM
}

/// Linux：槽位 → `/dev/srN` 存在性检查（只读 metadata，不打开设备/不读盘）。
/// Windows 兼容盘符（`A`..`Z`）没有对应 Linux 槽位 → 不申请整设备租约。
#[cfg(not(windows))]
fn is_optical_drive(drive: char) -> bool {
    blushift_core::linux_sys::device_path_for_slot(drive)
        .is_some_and(|path| Path::new(&path).exists())
}

/// `player_loadfile` 需要执行的设备租约动作（R63 lease Major 2；纯函数便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadfileLeaseAction {
    /// 目标与当前持有租约同盘，或双方都不占光驱：无需变更。
    Keep,
    /// 目标换到另一台光驱：先申请新租约（冲突则不发 IPC），成功后替换旧租约。
    Acquire(char),
    /// 目标切到不占光驱的媒体（本地文件/idle）：IPC 成功后释放当前会话租约。
    Release,
}

/// 由「目标盘符 / 当前会话已持有盘符」决定 loadfile 的租约动作。
fn loadfile_lease_action(
    target_drive: Option<char>,
    held_drive: Option<char>,
) -> LoadfileLeaseAction {
    match (target_drive, held_drive) {
        (Some(target), Some(held)) if target == held => LoadfileLeaseAction::Keep,
        (Some(target), _) => LoadfileLeaseAction::Acquire(target),
        (None, Some(_)) => LoadfileLeaseAction::Release,
        (None, None) => LoadfileLeaseAction::Keep,
    }
}

/// 解析 `player_loadfile` 目标占用的光驱盘符。
///
/// R63 lease Major 2：url 与 per-file 选项里的 `bluray-device`/`dvd-device` 一起按
/// [`playback_drive`] 同口径解析（显式设备优先、仅当解析结果是光驱时才申请租约）。
fn loadfile_target_drive(url: &str, per_file_opts: Option<&serde_json::Value>) -> Option<char> {
    loadfile_target_drive_with(url, per_file_opts, is_optical_drive)
}

/// [`loadfile_target_drive`] 的可注入实现（单测用 `is_optical` 桩，不查真实设备）。
fn loadfile_target_drive_with(
    url: &str,
    per_file_opts: Option<&serde_json::Value>,
    is_optical: impl FnMut(char) -> bool,
) -> Option<char> {
    let extra = per_file_opts
        .and_then(|value| value.as_object())
        .map(|options| {
            options
                .iter()
                .filter_map(|(key, value)| {
                    let normalized = key.trim().to_ascii_lowercase().replace('_', "-");
                    if normalized != "bluray-device" && normalized != "dvd-device" {
                        return None;
                    }
                    let text = value.as_str()?.trim();
                    if text.is_empty() {
                        return None;
                    }
                    Some(format!("--{normalized}={text}"))
                })
                .collect::<Vec<String>>()
        });
    playback_drive_with(url, extra.as_deref(), is_optical)
}

impl PlayerState {
    /// 当前状态快照（不发 IPC，不阻塞）。
    pub fn status(&self) -> PlayerStatus {
        let current = {
            let guard = lock(&self.inner.session);
            guard.as_ref().map(|session| {
                (
                    Arc::clone(&session.controller),
                    session.version.clone(),
                    session.session_id,
                    session.launch.clone(),
                )
            })
        };
        match current {
            Some((controller, version, session_id, launch)) => {
                // 会话存在：带上当前播放租约的光驱盘符（无租约的本地文件播放为 None）。
                // 只透出**本会话**的租约（旧会话退出回调尚未取走的槽位不会串台）。
                let media_drive = lock(&self.inner.media_lease)
                    .as_ref()
                    .filter(|slot| slot.session_id == session_id)
                    .map(SessionLease::drive);
                let status = snapshot(&controller, version, media_drive, Some(&launch));
                // R60 Blocking 1 兜底：若观察到的 mpv 已退出、而退出回调尚未抢到租约槽位，
                // 状态轮询也按 `session_id` 精确释放（幂等，不误删新会话的租约）。
                if !status.running {
                    release_session_lease(&self.inner.media_lease, session_id);
                }
                status
            }
            None => {
                // R82：无会话时仍透出最近一次启动的 mpv 诊断（路径/来源/配置目录/冒烟结果），
                // 播放页在未启动时也能回答「会用哪个 mpv、上一次为什么回退随包」。
                let mut status = PlayerStatus::stopped();
                if let Some(launch) = lock(&self.inner.last_launch).clone() {
                    launch.apply_to(&mut status);
                }
                status
            }
        }
    }

    /// 启动 mpv 会话；若已有会话则先优雅关闭。
    ///
    /// 该入口**只使用随包/依赖探测的 mpv**（不读用户自定义设置，保证单测/内部调用不触碰
    /// 真实用户目录）。产品命令 `player_start` 走 [`Self::start_with_launch`]：由
    /// [`resolve_playback_launch`] 读取自定义 mpv 设置、做兼容性冒烟，失败时回退随包 mpv。
    ///
    /// - `mpv_exe`：空串由后端探测解析；显式传入必须是白名单路径（见模块文档）；
    /// - `url`：媒体 URL（`bd://menu` / 本地文件 / 空串 = 仅启动 idle 播放器）；
    /// - `extra_args`：追加在 mpv 基础参数之后、`--` 与 `url` 之前（如 `--disc-menu=yes`、
    ///   `--bluray-device=F:`）；**白名单优先**（见 [`ALLOWED_EXTRA_OPTION_NAMES`]）；
    /// - `env`：只注入 mpv 子进程，键必须在 [`ALLOWED_PLAYER_ENV_KEYS`] 白名单内。
    ///
    /// 取消语义（R31 审查 Major 1/2）：
    /// 1. **任何慢操作之前**捕获世代：排队等 `start_lock`、解析参数/探测 mpv 期间收到的
    ///    `stop()` 都会在拿到锁后立即取消本次启动（旧实现拿到锁后才读世代，排队 start 会
    ///    无视那次 stop 继续拉起 mpv）；
    /// 2. 取走旧会话**之前**登记 `in_flight`，并在 `session` 短锁内先停旧事件线程、把旧控制器
    ///    挂进 `in_flight`：`stop()`（含 `RunEvent::Exit`）在「旧会话换出、新会话未入槽」的
    ///    整个窗口内都能回收旧 mpv，不存在 `session` + `in_flight` 同时为空的孤儿窗口；
    /// 3. `RunEvent::Exit` 会先置 `shutting_down`：之后的启动立即拒绝，已开始的启动在各复核
    ///    点放弃并回收已拉起进程；
    /// 4. 入槽安装与 `stop()` 的 `take()` 共用 `session` 短锁，锁内复核世代/退出标志、arm
    ///    事件线程、打开 `exit` 门控，并在**释放锁之前**注销 `in_flight` 登记。
    ///
    /// 事件线程在入槽前处于 arm 门控，被取消的启动不会向前端推送任何会话事件；`on_exit`
    /// 同样在入槽后才允许推送 `exit`。
    ///
    /// `sink` 为事件推送出口：命令层传 [`EnginePlaybackEventSink`]，测试可传空实现。
    ///
    /// 产品命令 `player_start` 使用 [`Self::start_with_launch`]（R82 自定义 mpv）；本方法保留
    /// 给单测/内部调用（不读真实用户设置，保持测试隔离），测试外暂无调用方。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn start(
        &self,
        sink: Arc<dyn PlaybackEventSink>,
        mpv_exe: &str,
        url: &str,
        extra_args: Option<Vec<String>>,
        env: Option<HashMap<String, String>>,
    ) -> Result<PlayerStatus, String> {
        self.start_with(sink, url, extra_args, env, |probe_env| {
            resolve_playback_launch_with(
                mpv_exe,
                probe_env,
                &deps::mpv_custom::MpvCustomSettings::default(),
                &deps::smoke::SystemCommandRunner,
            )
        })
    }

    /// 用命令层已解析的启动规格启动会话（R82：自定义 mpv / 配置目录 / 附加参数）。
    ///
    /// `launch` 由 [`resolve_playback_launch`] 解析：自定义 mpv 已做兼容性冒烟，失败时该函数
    /// 已回退随包 mpv 并在 `fallback_warning` 里给出原因；参数校验顺序与 [`Self::start`]
    /// 完全一致（纯参数校验先于任何文件系统/进程操作）。
    pub(crate) fn start_with_launch(
        &self,
        sink: Arc<dyn PlaybackEventSink>,
        launch: ResolvedLaunch,
        url: &str,
        extra_args: Option<Vec<String>>,
        env: Option<HashMap<String, String>>,
    ) -> Result<PlayerStatus, String> {
        self.start_with(sink, url, extra_args, env, |_| Ok(launch))
    }

    /// [`Self::start`] / [`Self::start_with_launch`] 的公共实现。
    ///
    /// `resolve` 在**纯参数校验之后**调用（非法 extra_args/url 不触发自定义 mpv 冒烟/路径探测）；
    /// 它可能读设置文件并执行一次 `mpv --version` 冒烟（生产 [`resolve_playback_launch`]）。
    fn start_with<F>(
        &self,
        sink: Arc<dyn PlaybackEventSink>,
        url: &str,
        extra_args: Option<Vec<String>>,
        env: Option<HashMap<String, String>>,
        resolve: F,
    ) -> Result<PlayerStatus, String>
    where
        F: FnOnce(&deps::env::ProbeEnv) -> Result<ResolvedLaunch, String>,
    {
        // 0) 锁前捕获世代：后续排队/参数解析/依赖探测期间收到的 stop() 必须能取消本次启动
        //    （R31 Major 1：旧实现拿到 start_lock 之后才读世代，排队 start 会漏掉 stop）。
        let epoch = self.inner.epoch.load(Ordering::SeqCst);
        self.inner.ensure_not_shutting_down()?;

        // 1) 命令层纯参数校验（不碰文件系统/进程），再解析 mpv。
        //    R60 Major 4：设备解析（Win32 `GetDriveTypeW`，只读设备类型）必须放在纯参数校验
        //    之后——非法的 extra_args/url 不应先触发设备查询。
        //    R82：自定义 mpv 的兼容性冒烟/失败回退也在这里完成（失败不阻断，回退随包 mpv）。
        let request_args = build_start_args(extra_args.clone(), url)?;
        let env = validate_start_env(env)?;
        let playback_drive = playback_drive(url, extra_args.as_deref());
        let probe_env = deps::env::ProbeEnv::from_process();
        let launch = resolve(&probe_env)?;
        if !launch.exe.is_file() {
            return Err(format!(
                "mpv 可执行文件不存在或不可访问: {}",
                launch.exe.display()
            ));
        }
        // R82 参数顺序（mpv 命令行「后者覆盖前者」）：
        //   mpv 模块 base_args → 自定义配置目录（--config=yes --config-dir=…）/自定义附加参数
        //   → 请求级 extra_args → `--` → url。
        // 请求级参数在最后，因此**关键参数（IPC 管道由 base_args 独占、请求参数白名单）与
        // 请求级覆盖始终优先于配置文件**；配置文件设置无法覆盖本模块生成的命令行参数。
        let args = compose_start_args(&launch, request_args);
        // Linux：物理光驱播放（bd:// / dvd:// / cdda://）未显式给设备参数时，按 URL 协议
        // 补 `--bluray-device=/dev/srN` / `--dvd-device=/dev/srN` / `--cdrom-device=/dev/srN`，
        // 不再沿用 Windows `G:\` 盘符路径。
        #[cfg(not(windows))]
        let args = add_linux_physical_device_arg(args, playback_drive, url);
        let launch_info = launch.info();

        // 2) 串行化并发 start：拿到锁后用锁前捕获的世代立即复核（stop 不参与该锁）。
        let _start_guard = self.inner.acquire_start_serialization(epoch)?;

        // R60 Blocking 1：本次会话 id（绑定播放租约；mpv 自主退出时按 id 精确释放）。
        let session_id = self.inner.next_session_id.fetch_add(1, Ordering::SeqCst);

        // 2.5) R56 设备租约：访问光驱前申请该盘独占租约。同盘并发会让 mpv + libmmbd 与
        //      MakeMKV/cyanrip 互相挂起（有过 300 秒以上的等待），因此冲突
        //      必须在拉起任何进程之前以 `[DRIVE_BUSY]` 立即失败；不同盘互不影响，可并发。
        //      同一光驱的播放重启（换 URL/换菜单）复用已持有租约，避免释放-再申请的自我冲突。
        let existing_media_drive = lock(&self.inner.media_lease)
            .as_ref()
            .map(SessionLease::drive);
        let lease_plan: PlaybackLeasePlan = match playback_drive {
            None => PlaybackLeasePlan::None,
            Some(drive) if existing_media_drive == Some(drive) => PlaybackLeasePlan::Reuse,
            Some(drive) => {
                PlaybackLeasePlan::Fresh(crate::drive_session::acquire_drive_session_logged(
                    drive,
                    crate::drive_session::DriveSessionKind::Playback,
                )?)
            }
        };

        // 3) 先登记在途启动（handle 暂空），再动旧会话：此后直到新会话入槽，`in_flight`
        //    始终非空，stop()/RunEvent::Exit 不会遇到「双空」窗口。
        let pending = self.inner.in_flight.register(epoch, &self.inner.epoch)?;
        if self.inner.start_cancelled(epoch) {
            return Err(self.inner.cancelled_error());
        }

        // 4) 换出旧会话：`session` 短锁内先停旧事件线程（有界 join，不碰 mpv IPC），再把旧
        //    控制器挂进 `in_flight`——锁内转移保证 stop()（锁序 session → in_flight）不会
        //    插进「旧会话已换出、控制器尚未登记」的窗口（R31 Major 2）。
        //
        //    R63 lease Major 1：同盘 `Reuse` 时还要在 `previous.quit()` **之前**把租约槽位的
        //    `session_id` 改绑到新会话（锁序 session → media_lease）。否则旧 mpv 退出时
        //    `on_exit` 会按旧 id 命中并提前释放即将复用的租约：`previous.quit()` 到步骤 4.5
        //    之间出现无租约空窗（并发抓取/探测可抢占），步骤 4.5 的 `clear_pid` 复用分支也
        //    变得不可达。
        let mut reuse_lease_rebound = false;
        let previous = {
            let mut slot = lock(&self.inner.session);
            match slot.take() {
                Some(Session {
                    controller, events, ..
                }) => {
                    // 先停事件线程再允许 stop() quit：旧会话已 arm，先 quit 会推送终态事件。
                    drop(events);
                    if matches!(lease_plan, PlaybackLeasePlan::Reuse) {
                        reuse_lease_rebound = rebind_reuse_lease(
                            &self.inner.media_lease,
                            session_id,
                            epoch,
                            playback_drive,
                        );
                    }
                    let controller_handle = Arc::clone(&controller);
                    let handle: Arc<dyn InFlightSession> = controller_handle;
                    if !pending.attach(handle) {
                        // 防御路径：登记已被 stop() 取走且旧会话仍由本线程持有，直接回收。
                        drop(slot);
                        let _ = controller.quit();
                        return Err(self.inner.cancelled_error());
                    }
                    Some(controller)
                }
                None => None,
            }
        };
        // 提前改绑后的租约在步骤 4.5 `take()` 前若提前返回，由守卫释放（正常流程见 4.5）。
        let mut reuse_lease_guard = reuse_lease_rebound.then(|| ReuseLeaseRollback {
            slot: &self.inner.media_lease,
            armed: true,
        });
        // 旧会话 quit 在锁外（最长约 7s）；stop() 可能已通过 `in_flight` 并发 quit 同一控制器，
        // `MpvController::quit` 并发安全且幂等。
        if let Some(previous) = previous {
            let _ = previous.quit();
        }
        // 关闭旧会话期间可能收到 stop()/退出：复核世代与退出标志，不再拉起无用进程。
        if self.inner.start_cancelled(epoch) {
            return Err(self.inner.cancelled_error());
        }

        // 4.5) R56：旧 mpv 已退出（quit 有界，内部有强杀兜底），此时才释放/转移旧播放租约——
        //      租约必须覆盖旧进程实际占用光驱的整个生命周期，否则新抓取任务可能抢到仍在用的
        //      光驱；同一光驱重启则直接把旧租约转给新会话（不产生无锁窗口）。
        //      之后的任何失败路径都由局部 `pending_lease` 的 Drop 自动释放。
        if let Some(guard) = reuse_lease_guard.as_mut() {
            guard.disarm();
        }
        let previous_lease = { lock(&self.inner.media_lease).take() };
        let mut pending_lease = match lease_plan {
            PlaybackLeasePlan::None => {
                drop(previous_lease);
                None
            }
            PlaybackLeasePlan::Reuse => match previous_lease {
                // R60 Nit 3：同盘 Reuse 重启期间旧 mpv 已退出、新 mpv 尚未拉起，先清掉旧
                // PID，冲突文案不会显示一个已经不存在的进程。
                Some(slot) => {
                    slot.lease.clear_pid();
                    Some(slot.lease)
                }
                // 防御：stop() 与本 start 并发，旧租约已被 stop() 释放 → 按新租约重新申请。
                None => match playback_drive {
                    Some(drive) => Some(crate::drive_session::acquire_drive_session_logged(
                        drive,
                        crate::drive_session::DriveSessionKind::Playback,
                    )?),
                    None => None,
                },
            },
            PlaybackLeasePlan::Fresh(lease) => {
                drop(previous_lease);
                Some(lease)
            }
        };

        // 5) spawn 在锁外执行（命名管道就绪最长 15s）；拉起后立刻把取消句柄交给 in_flight，
        //    stop() 从此刻起可以直接回收它（覆盖 RunEvent::Exit 的在途 start 窗口）。
        //    R82：spawn 前记录本次实际使用的 mpv（spawn 失败时诊断也能看到 attempted 路径）。
        *lock(&self.inner.last_launch) = Some(launch_info.clone());
        let controller = Arc::new(
            MpvController::spawn(&launch.exe, &args, &env).map_err(|err| err.to_string())?,
        );
        let controller_handle = Arc::clone(&controller);
        let handle: Arc<dyn InFlightSession> = controller_handle;
        if !pending.attach(handle) || self.inner.start_cancelled(epoch) {
            // spawn 期间收到 stop()/退出：关闭新进程，不读版本/不挂回调/不起事件线程。
            let _ = controller.quit();
            return Err(self.inner.cancelled_error());
        }

        // 6) 静态版本只读一次并缓存（R20 Major 5：轮询不再每帧发 IPC）。
        //    R82：IPC 读取失败时回退到自定义 mpv 冒烟记录的版本（诊断仍能显示实际版本）。
        let version = controller
            .get_property::<String>("mpv-version")
            .ok()
            .or_else(|| launch.custom_version.clone());
        let pid = controller.process_id();
        // R56：把真实 mpv pid 写进租约，冲突错误（`[DRIVE_BUSY]`）能直接定位占用进程。
        if let Some(lease) = pending_lease.as_ref() {
            lease.set_pid(pid);
        }

        // 7) 进程退出回调（门控：会话入槽前不推送，被取消的启动不会污染 `exit` 事件）。
        //
        //    R60 Blocking 1：mpv **自主退出**（用户关窗/按 `q`/崩溃）不会经过 `stop()`，
        //    必须在这里同步释放本会话的播放设备租约——否则光驱被已死亡 PID 永久占用，
        //    同盘 `cd_probe_toc`/`cd_rip_start`/`scsi_probe_drive` 会持续 `[DRIVE_BUSY]`。
        //    只短锁 `media_lease`（不碰 `session` 锁），并按单调 `session_id` 比对，绝不误删
        //    随后新会话在同一光驱上复用的租约。
        let exit_gate = Arc::new(ExitEventGate::default());
        let exit_sink = Arc::clone(&sink);
        let gate = Arc::clone(&exit_gate);
        let lease_slot = Arc::clone(&self.inner.media_lease);
        controller.on_exit(Box::new(move |code| {
            // R126：mpv 确认退出/PID 已被复用 → 注销自有子进程登记（正常退出、quit、
            // 用户关窗/崩溃都走这里；kill 未确认的孤儿登记保留，交给 preflight 再清理）。
            crate::child_registry::unregister_if_exited(pid);
            release_session_lease(&lease_slot, session_id);
            gate.emit_if_installed(exit_sink.as_ref(), code, pid);
        }));

        // 7.5) R126：把本会话 mpv 进程登记到自有子进程注册表（drive 可映射时；ISO/BDMV
        //      目录等不占设备的播放不登记——无法映射光驱时宁可不登记，也不误归属/跨盘
        //      误杀）。登记失败只影响 preflight 残留清理能力，**不影响**播放本身。
        if let Some(drive) = playback_drive {
            match crate::child_registry::register_spawned(
                pid,
                Some(drive),
                crate::child_registry::ChildKind::Play,
                None,
            ) {
                Ok(_) => {
                    // 竞态收口：若 mpv 恰好在 `on_exit` 回调执行完之后才完成登记（回调先跑、
                    // 登记后插入），这里补一次确认；进程已退出/PID 已复用 → 立即移除登记。
                    let _ = crate::child_registry::unregister_if_exited(pid);
                }
                Err(error) => {
                    eprintln!(
                        "[player][child-registry][warn] mpv 进程登记失败（pid={pid}，\
                         drive={drive}）：{error}"
                    );
                }
            }
        }

        // 8) 注册回调后再复核一次（版本读取/回调注册都可能耗时）。
        if self.inner.start_cancelled(epoch) {
            let _ = controller.quit();
            return Err(self.inner.cancelled_error());
        }
        // 事件线程先等 arm 门控；入槽成功后才开始转发，取消路径直接 Drop（不发任何事件）。
        let events = match EventPump::spawn(&controller, Arc::clone(&sink)) {
            Ok(events) => events,
            Err(err) => {
                let _ = controller.quit();
                return Err(err);
            }
        };
        let session = Session {
            session_id,
            epoch,
            controller: Arc::clone(&controller),
            version,
            launch: launch_info,
            events,
        };
        // 返回给前端的快照带上本次播放占用的光驱（此时租约尚未入槽，用局部值）。
        let status = session.status(pending_lease.as_ref().map(DriveLease::drive));

        // 9) 安装会话：与 stop 的 take() 共用短锁；锁内复核世代/退出标志 + arm 事件线程 +
        //    打开 exit 门控，并在**释放锁之前**注销在途登记（R31 Minor 4：锁外注销会让 stop()
        //    在窗口内先取消 in_flight 的同一控制器，而 session 已入槽、事件线程已 arm，违背
        //    「先停事件线程再 quit」契约）。
        let mut slot = lock(&self.inner.session);
        if self.inner.start_cancelled(epoch) {
            drop(slot);
            let _ = session.shutdown();
            return Err(self.inner.cancelled_error());
        }
        *slot = Some(session);
        if let Some(installed) = slot.as_mut() {
            installed.events.arm();
        }
        exit_gate.mark_installed();
        // R56：新会话入槽后安装播放租约（持有到 stop()/下一次 start 替换/进程退出）。
        // R84 WARN2：租约带启动世代 `epoch`，旧代次 stop 的收尾只释放 `epoch <= 递增前世代`
        // 的租约，不会误删本会话（新代次）刚安装的租约。
        // 锁序 session → media_lease 与 stop() 一致。
        *lock(&self.inner.media_lease) = pending_lease.take().map(|lease| SessionLease {
            session_id,
            epoch,
            lease,
        });
        // 锁序 session → in_flight；stop() 的锁序一致（session 取槽位 → in_flight 取消残留）。
        drop(pending);
        drop(slot);

        // 10) 安装前 mpv 已退出：`on_exit` 回调被门控吞掉，这里补发一次 `exit`（只发一次）；
        //     同时释放本会话租约——进程已死，不能让光驱被死 PID 锁死（R60 Blocking 1）。
        exit_gate.emit_if_already_exited(sink.as_ref(), &controller, pid);
        if !controller.is_running() {
            release_session_lease(&self.inner.media_lease, session_id);
        }
        Ok(status)
    }

    /// 停止会话（幂等；不等待正在进行的 `start`，随时可调用）。
    ///
    /// 顺序固定为「世代递增 → 取会话槽位并 [`Session::shutdown`]（先停事件线程再 quit）→
    /// 取消可能残留的在途控制器 → **最后**释放播放设备租约」：
    /// - 与 `start()` 的锁序（session → in_flight）一致，不会在 session 已入槽、事件线程已
    ///   arm 的窗口里先 quit 控制器（R31 审查 Minor 4）；
    /// - R60 Major 3：租约必须等 `in_flight` 的在途控制器**确认退出后**才释放。旧实现先解锁
    ///   再取消，`start()` 换会话的 ~7s `previous.quit()` 窗口内 `stop()` 会提前放行抓取，
    ///   造成 mpv 尚未退出就发生物理设备争用；
    /// - R84 WARN2：只释放「本次 stop 开始前就已存在的世代」（`epoch <= 递增前值`）的租约。
    ///   旧实现结尾无条件 `take()`：若新 `start()` 在 `epoch++` 之后进入（读到新世代，不会被
    ///   本次 stop 取消）并在 `shutdown()`/`cancel_in_flight()` 窗口内完成安装，旧 stop 会把
    ///   **新会话的租约**取走释放——mpv 仍在跑却放行同盘抓取/探测（互斥失效）。按世代过滤后，
    ///   新代次安装的租约保留，由新会话自己的 stop/exit 释放。
    pub fn stop(&self) -> Result<(), String> {
        // 先递增世代：让在途 start 在安装前放弃，避免“stop 之后又被装入新会话”。
        // 记录递增前的值：本次 stop 只负责 `epoch <= previous_epoch` 的旧代次租约收尾。
        let previous_epoch = self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        // 先取会话槽位并 shutdown（`Session::shutdown` 保证「先停事件线程再 quit」）。
        let current = { lock(&self.inner.session).take() };
        let result = match current {
            Some(session) => session.shutdown(),
            None => Ok(()),
        };
        // 再取消在途 start 已拉起但尚未入槽的控制器：即使 session 槽位为空（换会话/宿主退出
        // 窗口）也要把已经 spawn 的 mpv 回收，避免孤儿进程继续占用光驱。`cancel_in_flight`
        // 内部的 `quit` 是**有界**的（内部有强杀兜底），返回时在途 mpv 已终止。
        if let Some(in_flight) = self.inner.in_flight.take_handle() {
            in_flight.cancel_in_flight();
        }
        // R56/R60：在途控制器确认退出后才释放播放设备租约（见方法文档的提前解锁窗口）。
        // R84 WARN2：只取旧世代（含会话槽位已被并发 start 换出、只剩旧租约的窗口），
        // stop 期间新代次 start 安装的租约原样保留。
        let media_lease = take_stale_session_lease(&self.inner.media_lease, previous_epoch);
        drop(media_lease);
        result
    }

    /// 标记宿主进入退出流程（`lib.rs` 的 `RunEvent::Exit` 在 `stop()` **之前**调用）。
    ///
    /// 置位后所有新 `start()` 立即以 [`SHUTTING_DOWN_ERROR`] 拒绝，正在进行的 `start()` 在
    /// 各复核点放弃并回收已拉起进程：宿主退出会在 `RunEvent::Exit` 回调返回后
    /// `std::process::exit`，此时已没有线程能再执行 `quit`/`Drop`（R31 审查 Major 2）。
    pub fn begin_shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
    }

    /// 取当前控制器句柄（克隆 `Arc` 后立即释放槽位锁，IPC 在锁外发）。
    fn controller(&self) -> Result<Arc<MpvController>, String> {
        lock(&self.inner.session)
            .as_ref()
            .map(|session| Arc::clone(&session.controller))
            .ok_or_else(|| "mpv 未启动".to_string())
    }

    /// 发送 `discnav`（BD/DVD 菜单导航；`x`/`y` 为 0..1 归一化坐标，仅 mouse-* 使用）。
    pub fn discnav(&self, action: &str, x: Option<f64>, y: Option<f64>) -> Result<(), String> {
        let controller = self.controller()?;
        controller
            .discnav(action, x, y)
            .map_err(|err| err.to_string())
    }

    /// 读取 mpv 属性原始 JSON。
    pub fn get_property(&self, name: &str) -> Result<serde_json::Value, String> {
        let controller = self.controller()?;
        controller
            .get_property_raw(name)
            .map_err(|err| err.to_string())
    }

    /// 设置 mpv 属性。
    ///
    /// R27 Minor 5 / R31 Major 3：运行期改写 `input-ipc-server` 会让启动期白名单失效（IPC
    /// 无鉴权），日志/码流/脚本/配置类属性等价任意文件写入或代码执行——统一由
    /// [`validate_property_name`] 在发 IPC 前拒绝；`options/<name>` 与
    /// `file-local-options/<name>` 两种可写路径都会被归一识别。
    ///
    /// R63 lease Major 2：`bluray-device`/`dvd-device` 运行期改写会绕过设备租约切换到另一台
    /// 光驱（见 [`reject_disc_device_property`]）。
    pub fn set_property(&self, name: &str, value: serde_json::Value) -> Result<(), String> {
        validate_property_name(name)?;
        reject_disc_device_property(name)?;
        let controller = self.controller()?;
        controller
            .set_property(name, value)
            .map_err(|err| err.to_string())
    }

    /// 加载媒体（`loadfile`），可带 per-file 选项（第三参数 `-1` 由 mpv 模块处理）。
    ///
    /// 运行期入口同样走白名单（R31 Major 3）：`url` 做 NUL/长度/空值校验；`per_file_opts`
    /// 的每个键必须命中 [`ALLOWED_PER_FILE_OPTION_NAMES`]（`stream-record`/`script-opts` 等
    /// 写文件、脚本、配置类键一律拒绝），值只允许标量。参数校验先于「无会话」检查。
    ///
    /// R63 lease Major 2：加载前按 url/per-file 设备参数解析目标光驱并同步设备租约——
    /// 换到另一台光驱时**先申请租约、失败则不发 IPC**；IPC 成功后才替换/释放旧租约
    /// （失败时保留旧租约，不误释仍在播放的光盘）。
    pub fn loadfile(
        &self,
        url: &str,
        per_file_opts: Option<serde_json::Value>,
    ) -> Result<(), String> {
        validate_url(url)?;
        if url.trim().is_empty() {
            return Err("loadfile url 不能为空".to_string());
        }
        match per_file_opts.as_ref() {
            None | Some(serde_json::Value::Null) => {}
            Some(options) => validate_per_file_opts(options)?,
        }
        // Linux：per-file 设备值（`--bluray-device`/`--dvd-device`/`--cdrom-device` 的槽位
        // 写法）规范为 `/dev/srN`；Windows 原样返回（零行为变化）。
        let per_file_opts = normalize_linux_per_file_opts(per_file_opts);
        let session = {
            lock(&self.inner.session)
                .as_ref()
                .map(|session| (session.session_id, session.epoch))
        };
        let Some((session_id, session_epoch)) = session else {
            return Err("mpv 未启动".to_string());
        };
        let held_drive = lock(&self.inner.media_lease)
            .as_ref()
            .filter(|slot| slot.session_id == session_id)
            .map(SessionLease::drive);
        let action = loadfile_lease_action(
            loadfile_target_drive(url, per_file_opts.as_ref()),
            held_drive,
        );
        // 先在发 IPC 前申请新租约（冲突立即以 [DRIVE_BUSY] 失败，绝不无租约访问光驱）。
        let acquired = match action {
            LoadfileLeaseAction::Acquire(drive) => {
                Some(crate::drive_session::acquire_drive_session_logged(
                    drive,
                    crate::drive_session::DriveSessionKind::Playback,
                )?)
            }
            LoadfileLeaseAction::Keep | LoadfileLeaseAction::Release => None,
        };
        let controller = self.controller()?;
        controller
            .loadfile(url, per_file_opts)
            .map_err(|err| err.to_string())?;
        // IPC 成功后才同步槽位：Acquire → 换入新租约（旧租约随替换 Drop 释放）；
        // Release → 取走并释放（切换为本地文件/idle）。
        match action {
            LoadfileLeaseAction::Acquire(_) => {
                let Some(lease) = acquired else {
                    return Ok(());
                };
                // R84 WARN2：沿用当前会话的启动世代，旧代次 stop 的收尾才会把它当作可释放
                // 的旧租约（当前会话若随后被新代次 stop 关闭，租约由新 stop 正确释放）。
                let previous = {
                    lock(&self.inner.media_lease).replace(SessionLease {
                        session_id,
                        epoch: session_epoch,
                        lease,
                    })
                };
                drop(previous);
            }
            LoadfileLeaseAction::Release => {
                let previous = { lock(&self.inner.media_lease).take() };
                drop(previous);
            }
            LoadfileLeaseAction::Keep => {}
        }
        Ok(())
    }

    /// 截图到指定文件（默认 `video` 标志；菜单画面可用 `window`/`subtitles+osd`）。
    pub fn screenshot(&self, path: &str, flags: Option<&str>) -> Result<(), String> {
        let controller = self.controller()?;
        match flags {
            Some(flags) => controller.screenshot_with_flags(path, flags),
            None => controller.screenshot(path),
        }
        .map_err(|err| err.to_string())
    }
}

// ─── 命令层输入白名单 ──────────────────────────────────────────────────────

// ─── Linux 物理光驱设备映射 ──────────────────────────────────────────────

/// Linux：把 `--bluray-device` / `--dvd-device` / `--cdrom-device` 的**槽位写法**规范为
/// `/dev/srN`（Windows 固有写法 `F:` 在 Linux 上没有对应槽位，保持原值交给 mpv/用户）。
#[cfg(not(windows))]
fn linux_device_path_for_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let root = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let name = root.strip_prefix("/dev/").unwrap_or(root);
    if name.starts_with('/') {
        return None;
    }
    if let Some(index) = blushift_core::linux_sys::sr_index_from_name(name) {
        return Some(blushift_core::linux_sys::device_path_for_sr(index));
    }
    let mut chars = root.chars();
    if let (Some(slot), None) = (chars.next(), chars.next()) {
        if let Some(index) = blushift_core::linux_sys::sr_index_from_slot(slot) {
            return Some(blushift_core::linux_sys::device_path_for_sr(index));
        }
    }
    None
}

/// Linux：把请求级设备参数改写成 `/dev/srN`（其它参数原样返回）。
#[cfg(not(windows))]
fn canonicalize_linux_device_arg(arg: &str) -> Option<String> {
    let rest = arg.strip_prefix("--")?;
    let (name, value) = rest.split_once('=')?;
    let normalized = name.to_ascii_lowercase().replace('_', "-");
    if !matches!(
        normalized.as_str(),
        "bluray-device" | "dvd-device" | "cdrom-device"
    ) {
        return None;
    }
    let device = linux_device_path_for_value(value)?;
    Some(format!("--{normalized}={device}"))
}

/// Linux：URL 协议 → mpv 物理设备选项名。
#[cfg(not(windows))]
fn linux_device_option_for_url(url: &str) -> Option<&'static str> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("bd://") || lower.starts_with("bluray://") {
        Some("bluray-device")
    } else if lower.starts_with("dvd://") {
        Some("dvd-device")
    } else if lower.starts_with("cdda://") || lower.starts_with("cd://") {
        Some("cdrom-device")
    } else {
        None
    }
}

/// Linux：请求未显式给设备参数时，按 URL 协议补 `--{bluray,dvd,cdrom}-device=/dev/srN`。
#[cfg(not(windows))]
fn add_linux_physical_device_arg(
    mut args: Vec<String>,
    drive: Option<char>,
    url: &str,
) -> Vec<String> {
    let Some(drive) = drive else {
        return args;
    };
    let Some(device) = blushift_core::linux_sys::device_path_for_slot(drive) else {
        return args;
    };
    let Some(option) = linux_device_option_for_url(url) else {
        return args;
    };
    let explicit = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            let normalized = arg
                .strip_prefix("--")
                .and_then(|rest| rest.split('=').next())
                .map(|name| name.to_ascii_lowercase().replace('_', "-"));
            matches!(
                normalized.as_deref(),
                Some("bluray-device" | "dvd-device" | "cdrom-device")
            )
        });
    if explicit {
        return args;
    }
    let device_arg = format!("--{option}={device}");
    match args.iter().position(|arg| arg == "--") {
        Some(index) => args.insert(index, device_arg),
        None => args.push(device_arg),
    }
    args
}

/// Linux：`player_loadfile` 的 per-file 设备值也规范为 `/dev/srN`（Windows 原样返回）。
#[cfg(not(windows))]
fn normalize_linux_per_file_opts(options: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let value = options?;
    let Some(object) = value.as_object() else {
        return Some(value);
    };
    let mut normalized = serde_json::Map::with_capacity(object.len());
    for (key, value) in object {
        let canonical = key.trim().to_ascii_lowercase().replace('_', "-");
        if matches!(
            canonical.as_str(),
            "bluray-device" | "dvd-device" | "cdrom-device"
        ) {
            if let Some(text) = value.as_str() {
                if let Some(device) = linux_device_path_for_value(text) {
                    normalized.insert(key.clone(), serde_json::Value::String(device));
                    continue;
                }
            }
        }
        normalized.insert(key.clone(), value.clone());
    }
    Some(serde_json::Value::Object(normalized))
}

/// Windows：保留原有 per-file 选项（无 Linux 设备路径概念）。
#[cfg(windows)]
fn normalize_linux_per_file_opts(options: Option<serde_json::Value>) -> Option<serde_json::Value> {
    options
}

/// 构造 `MpvController::spawn` 的追加参数：白名单校验选项，并在 `url` 前插入 `--`。
///
/// `--` 之后 mpv 不再解析 CLI 选项，因此 `-` 开头的文件名/输入只会被当作位置参数。
pub(crate) fn build_start_args(
    extra_args: Option<Vec<String>>,
    url: &str,
) -> Result<Vec<String>, String> {
    let extra_args = extra_args.unwrap_or_default();
    if extra_args.len() > MAX_EXTRA_ARGS {
        return Err(format!("extra_args 数量超限（最多 {MAX_EXTRA_ARGS} 个）"));
    }
    // 黑名单/白名单统一在逐项 `validate_extra_arg` 内校验（R31 审查 Minor 5：原先这里还有
    // 一次 `find_forbidden_option_override` 预扫描，与逐项校验重复维护同一张黑名单）。
    let mut args = Vec::with_capacity(extra_args.len() + 2);
    for arg in &extra_args {
        validate_extra_arg(arg)?;
        // Linux：物理光驱槽位/`srN` 写法 → `/dev/srN`（Windows 参数保持原样）。
        #[cfg(not(windows))]
        let arg = canonicalize_linux_device_arg(arg).unwrap_or_else(|| arg.clone());
        #[cfg(windows)]
        let arg = arg.clone();
        args.push(arg);
    }
    if !url.is_empty() {
        validate_url(url)?;
        // `--` 结束选项解析：即使 url 以 `-` 开头也不会被当成 CLI 选项。
        args.push("--".to_string());
        args.push(url.to_string());
    }
    Ok(args)
}

/// 组装 `MpvController::spawn` 的追加参数（R82）：启动规格附加参数 + 请求级参数。
///
/// 顺序（mpv CLI 后出现的选项覆盖先出现的，配置文件设置总是先于命令行应用）：
/// 1. [`ResolvedLaunch::cli_args`]：`--config=yes --config-dir=<dir>` 与自定义 mpv 附加参数；
/// 2. 请求级 `request_args`（白名单校验后的 `extra_args` + `--` + url，见 [`build_start_args`]）。
///
/// 因此**关键命令行参数不会被配置文件覆盖**：配置目录里的设置先加载，命令行（含本模块
/// `base_args` 生成的 IPC 管道/渲染参数与这里的请求参数）随后覆盖；`--` 与 url 永远在最后。
fn compose_start_args(launch: &ResolvedLaunch, request_args: Vec<String>) -> Vec<String> {
    let mut args = launch.cli_args();
    args.extend(request_args);
    args
}

/// 规范化后的 `extra_args` 选项（按 mpv CLI 规则）。
///
/// R27 审查 Blocking 1：mpv 对选项名做 `_`→`-` 归一、flag 选项支持 `no-` 否定前缀、列表
/// 选项支持 `-append/-add/-pre/-set/-toggle/-del/-remove/-clr` 动作后缀。只按字面量精确
/// 匹配黑名单会被 `--scripts-append=...` / `--input_ipc_server=...` /
/// `--no-input-ipc-server` 绕过，因此统一规范化后再比对。
#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedOptionName {
    /// 剥离 `--no-` 后的完整基名（小写、`_`→`-`）。
    base: String,
    /// 再剥掉列表动作后缀的根名（用于命中 `scripts-append` 这类绕过）。
    root: String,
    /// 是否 `--no-<base>` 否定形式。
    negated: bool,
    /// 是否带 `=值`。
    has_value: bool,
}

/// 规范化单个参数里的选项名；非选项（URL/普通位置参数）、`--`/`-` 终止符返回 `None`。
///
/// 与 `mpv` 模块 R25 的 `reject_reserved_ipc_args` 规范化规则一致：仅处理 `-` 开头的参数 →
/// 取 `=` 前的名称 → 小写 → `_`→`-` → 剥离可选 `no-` 前缀。URL/普通参数在扫描中放行。
fn normalize_option_name(arg: &str) -> Option<NormalizedOptionName> {
    if !arg.starts_with('-') {
        return None;
    }
    let trimmed = arg.trim_start_matches('-');
    let (name_part, has_value) = match trimmed.split_once('=') {
        Some((name, _)) => (name, true),
        None => (trimmed, false),
    };
    if name_part.is_empty() {
        return None;
    }
    let normalized = name_part.to_ascii_lowercase().replace('_', "-");
    let (negated, base) = match normalized.strip_prefix("no-") {
        Some(base) => (true, base.to_string()),
        None => (false, normalized),
    };
    let root = strip_list_action_suffix(&base).to_string();
    Some(NormalizedOptionName {
        base,
        root,
        negated,
        has_value,
    })
}

/// 去掉一个列表动作后缀（`-append` 等）；没有后缀时返回原基名。
fn strip_list_action_suffix(name: &str) -> &str {
    LIST_OPTION_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name)
}

/// 校验选项**形态**（严格 `--选项[=值]`），返回规范化选项名供白名单/黑名单判定。
///
/// `label` 只用于错误文案（`extra_args` / `mpvExtraArgs`）。规则：
/// - 只接受 `--` 前缀（单 `-` 是 MPlayer 兼容语法、值可能来自下一个位置参数；`---x` 非法）；
/// - 拒绝 `--` 终止符与位置参数（媒体 URL 由后端追加并自动分隔）；
/// - 选项名只允许 ASCII 字母/数字/`-`/`_`（`--{`/`--}` 分组标记因此被拒绝）；
/// - `--no-<flag>` 不允许带 `=值`（语义混乱且可能绕过白名单比对）。
fn validate_option_shape(arg: &str, label: &str) -> Result<NormalizedOptionName, String> {
    if arg == "--" {
        return Err(format!(
            "{label} 不允许包含 `--`（媒体 URL 由后端追加并自动分隔）"
        ));
    }
    if arg.is_empty() {
        return Err(format!("{label} 不能包含空字符串"));
    }
    if arg.contains('\0') {
        return Err(format!("{label} 包含非法字符（NUL）"));
    }
    if arg.len() > MAX_ARG_LEN {
        return Err(format!("{label} 单项过长（上限 {MAX_ARG_LEN} 字节）"));
    }
    if !arg.starts_with("--") || arg.starts_with("---") {
        return Err(format!(
            "{label} 只接受 `--选项[=值]` 形式（收到 `{arg}`；媒体 URL/位置参数请用 url 参数传入）"
        ));
    }
    let name_part = arg[2..].split('=').next().unwrap_or_default();
    if name_part.is_empty() {
        return Err(format!("{label} 选项名不能为空: `{arg}`"));
    }
    if !name_part
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(format!(
            "{label} 选项名含不受支持的字符（`--{{`/`--}}` 分组标记等不允许）: `{arg}`"
        ));
    }
    let Some(option) = normalize_option_name(arg) else {
        return Err(format!("{label} 选项名不能为空: `{arg}`"));
    };
    if option.negated && option.has_value {
        return Err(format!(
            "{label} 不允许 `--no-*` 选项带 `=值`：`{arg}`（已是收紧形式，请去掉值）"
        ));
    }
    Ok(option)
}

/// 校验单个 `extra_args` 项：严格 `--选项[=值]` + 白名单优先（未知/危险一律拒绝）。
fn validate_extra_arg(arg: &str) -> Result<(), String> {
    let option = validate_option_shape(arg, "extra_args")?;
    // 危险选项黑名单（即便误加进白名单也显式拒绝，错误信息稳定可测）：普通形式与
    // `--no-*` 形式共用一张表，`--no-config` 是唯一放行的安全收紧形式。
    if is_forbidden_option_name(option.negated, &option.base)
        || is_forbidden_option_name(option.negated, &option.root)
    {
        return Err(format!(
            "extra_args 不允许 `{arg}`（IPC 管道/配置/脚本/写文件类选项由播放器模块独占管理）"
        ));
    }
    // 白名单（默认拒绝）：否定形式只允许布尔收紧项；普通形式则区分「精确选项名」与
    // 「列表动作」（R31 Minor 5）——只有真实列表选项允许 `-append/-add/...` 后缀，且必须带
    // `=值`，避免 `--bluray-device-clr`/`--volume-add=1` 这类无意义形式混入。
    let allowed = if option.negated {
        ALLOWED_NEGATED_OPTION_NAMES.contains(&option.base.as_str())
    } else if option.root != option.base {
        option.has_value && LIST_EXTRA_OPTION_NAMES.contains(&option.root.as_str())
    } else {
        ALLOWED_EXTRA_OPTION_NAMES.contains(&option.base.as_str())
    };
    if !allowed {
        return Err(format!(
            "extra_args 选项 `{arg}` 不在允许白名单（允许: {}；列表动作仅限 {}）",
            ALLOWED_EXTRA_OPTION_NAMES.join("/"),
            LIST_EXTRA_OPTION_NAMES.join("/")
        ));
    }
    Ok(())
}

/// R82：校验自定义 mpv 的附加参数（设置项 `mpvExtraArgs`）。
///
/// 与请求级 [`build_start_args`] 的差别（有意为之）：
/// - **不是**白名单优先：高级用户可给自定义 mpv 传任意播放参数（如新版专属选项），不影响
///   随包路径（这些参数只在自定义 mpv 生效）；
/// - 但危险选项（IPC 管道/配置/脚本/写文件/watch-later 类，见 [`FORBIDDEN_OPTION_NAMES`]）
///   一律拒绝：它们等价任意代码执行 / 任意写文件 / 劫持本模块生成的随机 IPC 管道；
/// - `config` 与 `--no-config` 一律拒绝：配置加载由 `mpvConfigDir` 独占管理，避免两者冲突；
/// - `bluray-device` / `dvd-device` 拒绝：播放设备必须走请求级入口（`player_start` 的
///   `extra_args` 或 `player_loadfile` 的 per-file 选项），否则会绕过光驱设备租约。
///
/// 严格形态规则（`--选项[=值]`、无 NUL、长度/数量上限）与请求级一致。
pub fn validate_custom_mpv_extra_args(args: &[String]) -> Result<(), String> {
    let code = deps::mpv_custom::INVALID_CODE;
    if args.len() > deps::mpv_custom::MAX_EXTRA_ARGS {
        return Err(format!(
            "[{code}] mpvExtraArgs 数量超限（最多 {} 个）",
            deps::mpv_custom::MAX_EXTRA_ARGS
        ));
    }
    for arg in args {
        validate_custom_extra_arg(arg)?;
        // 独立上限：自定义参数可能比请求级参数更长（如 --profile=... 组合），仍设硬上限。
        if arg.len() > deps::mpv_custom::MAX_EXTRA_ARG_LEN {
            return Err(format!(
                "[{code}] mpvExtraArgs 单项过长（上限 {} 字节）",
                deps::mpv_custom::MAX_EXTRA_ARG_LEN
            ));
        }
    }
    Ok(())
}

/// 校验单个自定义 mpv 附加参数（规则见 [`validate_custom_mpv_extra_args`]）。
fn validate_custom_extra_arg(arg: &str) -> Result<(), String> {
    let code = deps::mpv_custom::INVALID_CODE;
    let option = validate_option_shape(arg, "mpvExtraArgs")?;
    if option.base == "config" {
        return Err(format!(
            "[{code}] mpvExtraArgs 不允许 `{arg}`（配置加载由播放器模块独占管理：\
             自定义配置目录请使用设置项 mpvConfigDir）"
        ));
    }
    if is_forbidden_option_name(option.negated, &option.base)
        || is_forbidden_option_name(option.negated, &option.root)
    {
        return Err(format!(
            "[{code}] mpvExtraArgs 不允许 `{arg}`（IPC 管道/配置/脚本/写文件类选项由播放器模块独占管理）"
        ));
    }
    if matches!(
        option.base.as_str(),
        "bluray-device" | "dvd-device" | "cdrom-device"
    ) {
        return Err(format!(
            "[{code}] mpvExtraArgs 不允许 `{arg}`（播放设备参数必须走播放请求，以便申请光驱设备租约）"
        ));
    }
    Ok(())
}

/// 把属性/选项名归一为 mpv 的规范形式（小写、`_`→`-`），并循环剥离可写选项路径前缀
/// （`options/`、mpv 0.38+ 的 `file-local-options/`）与 `no-` 前缀。
///
/// R63 lease Major 2：`validate_property_name` 与「禁止运行期改写播放设备」共用同一套归一，
/// 防止 `options/bluray-device` / `no-dvd-device` 等写法绕过。
fn normalized_property_path(name: &str) -> String {
    let mut normalized = name.trim().to_ascii_lowercase().replace('_', "-");
    loop {
        let stripped = ["options/", "file-local-options/"]
            .iter()
            .find_map(|prefix| normalized.strip_prefix(prefix));
        match stripped {
            Some(rest) => normalized = rest.to_string(),
            None => break,
        }
    }
    if let Some(stripped) = normalized.strip_prefix("no-") {
        normalized = stripped.to_string();
    }
    normalized
}

/// 校验 `player_set_property` 的属性名（R27 Minor 5 / R31 Major 3）。
///
/// 先做 mpv 名称归一（小写、`_`→`-`），再**循环**剥离可写的选项路径前缀
/// （`options/`、mpv 0.38+ 的 `file-local-options/`）与 `no-` 前缀，最后与危险属性表比对：
/// IPC 管道（无鉴权）、日志/码流落盘、脚本/配置加载类全部拒绝。循环剥离保证
/// `options/file-local-options/<name>` 这类嵌套写法也无法绕过。
fn validate_property_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("属性名不能为空".to_string());
    }
    if name.contains('\0') {
        return Err("属性名包含非法字符（NUL）".to_string());
    }
    let normalized = normalized_property_path(name);
    let forbidden = FORBIDDEN_PROPERTY_NAMES.iter().any(|forbidden| {
        normalized == *forbidden
            || normalized
                .strip_prefix(forbidden)
                .is_some_and(|rest| rest.starts_with('/'))
    });
    if forbidden {
        return Err(format!(
            "属性 `{name}` 不允许在运行期改写（IPC 管道/日志/脚本/配置类属性由播放器模块独占管理）"
        ));
    }
    Ok(())
}

/// R63 lease Major 2：运行期改写 `bluray-device`/`dvd-device` 会绕过光驱设备租约切换到另一台
/// 光驱（可能同盘并发播放 + MakeMKV/cyanrip → 物理争用挂起），因此一律拒绝。
///
/// 播放设备的合法入口：`player_start` 的 `extra_args`（启动前申请租约）或 `player_loadfile`
/// 的 per-file 选项（加载前申请/同步租约，见 [`LoadfileLeaseAction`]）。
fn reject_disc_device_property(name: &str) -> Result<(), String> {
    let normalized = normalized_property_path(name);
    if matches!(
        normalized.as_str(),
        "bluray-device" | "dvd-device" | "cdrom-device"
    ) {
        return Err(format!(
            "属性 `{name}` 不允许在运行期改写（会绕过光驱设备租约）：请在 player_start 的 \
             extra_args 或 player_loadfile 的 per_file_opts 中用 --bluray-device=… / \
             --dvd-device=… / --cdrom-device=… 指定，由那些入口申请/同步设备租约"
        ));
    }
    Ok(())
}

/// 校验 `loadfile` 的 per-file 选项表（mpv `loadfile` 第四参数；R31 审查 Major 3）。
///
/// 键按 mpv 选项名规则归一（小写、`_`→`-`）后**白名单优先**：只允许
/// [`ALLOWED_PER_FILE_OPTION_NAMES`]，危险名（写文件/脚本/配置/IPC 类）额外给出显式错误。
/// 值允许字符串/数字/布尔——mpv 只接受字符串值，`mpv` 模块负责把标量规范化；对象/数组/null
/// 在 `mpv` 模块会被拒绝，这里提前给出参数层错误。
fn validate_per_file_opts(per_file_opts: &serde_json::Value) -> Result<(), String> {
    let Some(options) = per_file_opts.as_object() else {
        return Err("per_file_opts 必须是 JSON 对象，如 {\"bluray-device\":\"F:\"}".to_string());
    };
    if options.len() > MAX_PER_FILE_OPTS {
        return Err(format!(
            "per_file_opts 条目过多（最多 {MAX_PER_FILE_OPTS} 个）"
        ));
    }
    let allowed = ALLOWED_PER_FILE_OPTION_NAMES.join("/");
    for (key, value) in options {
        if key.contains('\0') {
            return Err(format!("per_file_opts 选项名包含非法字符（NUL）: `{key}`"));
        }
        if key.len() > MAX_ARG_LEN {
            return Err(format!(
                "per_file_opts 选项名过长（上限 {MAX_ARG_LEN} 字节）: `{key}`"
            ));
        }
        let normalized = key.trim().to_ascii_lowercase().replace('_', "-");
        if normalized.is_empty() {
            return Err("per_file_opts 选项名不能为空".to_string());
        }
        if is_forbidden_option_name(false, &normalized) {
            return Err(format!(
                "per_file_opts 不允许 `{key}`（IPC 管道/配置/脚本/写文件类选项由播放器模块独占管理）"
            ));
        }
        if !ALLOWED_PER_FILE_OPTION_NAMES.contains(&normalized.as_str()) {
            return Err(format!(
                "per_file_opts 选项 `{key}` 不在允许白名单（允许: {allowed}）"
            ));
        }
        match value {
            serde_json::Value::String(text) => {
                if text.contains('\0') {
                    return Err(format!("per_file_opts `{key}` 值包含非法字符（NUL）"));
                }
                if text.len() > MAX_ARG_LEN {
                    return Err(format!(
                        "per_file_opts `{key}` 值过长（上限 {MAX_ARG_LEN} 字节）"
                    ));
                }
            }
            serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
            _ => {
                return Err(format!(
                    "per_file_opts `{key}` 的值必须是字符串/数字/布尔（mpv 只接受字符串值）"
                ));
            }
        }
    }
    Ok(())
}

/// 校验 `url`：只做长度/非法字符检查（分隔由 [`build_start_args`] 的 `--` 保证）。
fn validate_url(url: &str) -> Result<(), String> {
    if url.contains('\0') {
        return Err("url 包含非法字符（NUL）".to_string());
    }
    if url.len() > MAX_URL_LEN {
        return Err(format!("url 过长（上限 {MAX_URL_LEN} 字节）"));
    }
    Ok(())
}

/// 白名单过滤 `env`：未知键/超长/重复一律拒绝，键名归一化为大写标准形式。
pub(crate) fn validate_start_env(
    env: Option<HashMap<String, String>>,
) -> Result<HashMap<String, String>, String> {
    let env = env.unwrap_or_default();
    if env.is_empty() {
        return Ok(env);
    }
    if env.len() > MAX_ENV_ENTRIES {
        return Err(format!("env 条目过多（最多 {MAX_ENV_ENTRIES} 个）"));
    }
    let allowed = ALLOWED_PLAYER_ENV_KEYS.join("/");
    let mut filtered = HashMap::with_capacity(env.len());
    let mut total = 0usize;
    for (key, value) in env {
        let Some(canonical) = ALLOWED_PLAYER_ENV_KEYS
            .iter()
            .copied()
            .find(|allowed_key| allowed_key.eq_ignore_ascii_case(&key))
        else {
            return Err(format!("env 键 `{key}` 不在白名单（允许: {allowed}）"));
        };
        if value.contains('\0') {
            return Err(format!("env `{key}` 值包含非法字符（NUL）"));
        }
        if value.len() > MAX_ENV_VALUE_LEN {
            return Err(format!(
                "env `{key}` 值过长（上限 {MAX_ENV_VALUE_LEN} 字节）"
            ));
        }
        total += key.len() + value.len();
        if total > MAX_ENV_TOTAL_LEN {
            return Err(format!("env 总大小超限（上限 {MAX_ENV_TOTAL_LEN} 字节）"));
        }
        if filtered.insert(canonical.to_string(), value).is_some() {
            return Err(format!("env 键 `{key}` 重复（大小写不敏感）"));
        }
    }
    Ok(filtered)
}

/// 解析/校验 `mpv_exe`（R20 Blocking 3 ① / R27 Major 4 / R31 Nit 8）。
///
/// - 空串：走 `deps::mpv::locate`（依赖目录 → 便携目录 → PATH → debug 开发期 hint）；
/// - 非空：先做长度检查，再 `canonicalize`（解析符号链接/8.3 短名）后校验文件名必须是
///   `mpv.exe` 且位于依赖目录、`locate` 命中的位置或 debug 构建的开发期 hint，否则拒绝。
///   显式路径先只做**零探测**的「依赖/便携目录 + dev hint」校验，只有这些静态位置未命中时
///   才懒调用 `locate` 比对 PATH 命中项（旧实现无条件扫一遍 PATH；R31 审查 Nit 8）。
///
/// 校验顺序（R27 Major 4）：**先 canonicalize 再校验文件名**，否则白名单目录内一个名为
/// `mpv.exe`、实际指向同目录其它 `.exe` 的符号链接会绕过文件名校验。
///
/// 返回**普通盘符路径**：Windows `canonicalize` 固定带 `\\?\` verbatim 前缀，直接交给
/// `Command` 会让 mpv 的 `GetModuleFileNameW` 也带前缀，BD-J 的 JRE8 `URLClassPath` 处理
/// 该前缀易失败；安全校验通过后在路径 < `MAX_PATH` 时剥离前缀（超长路径必须保留才能访问）。
pub fn resolve_mpv_exe(requested: &str, env: &deps::env::ProbeEnv) -> Result<PathBuf, String> {
    let requested = requested.trim();
    // 空串必须探测一次（候选与允许位置共用）；显式路径先不探测，见下方惰性 locate。
    let located = if requested.is_empty() {
        Some(deps::mpv::locate(env).ok_or_else(|| {
            "未提供 mpv_exe，且依赖探测未找到 mpv（已查依赖目录/PATH/开发期 .scratch）".to_string()
        })?)
    } else {
        None
    };
    let candidate = match &located {
        Some(location) => location.exe.clone(),
        None => {
            if requested.len() > MAX_MPV_EXE_PATH_LEN {
                return Err(format!(
                    "mpv_exe 路径过长（上限 {MAX_MPV_EXE_PATH_LEN} 字节）"
                ));
            }
            PathBuf::from(requested)
        }
    };

    if !candidate.is_file() {
        return Err(format!(
            "mpv 可执行文件不存在或不可访问: {}",
            candidate.display()
        ));
    }
    // 先 canonicalize（解析符号链接/短名），再做文件名与允许目录校验。
    let canonical = candidate
        .canonicalize()
        .map_err(|err| format!("无法解析 mpv 路径 {}: {err}", candidate.display()))?;
    if !canonical.is_file() {
        return Err(format!(
            "mpv 可执行文件不存在或不可访问: {}",
            canonical.display()
        ));
    }
    let file_name_ok = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(MPV_EXE_NAME));
    if !file_name_ok {
        return Err(format!(
            "mpv_exe 必须指向 {MPV_EXE_NAME}: {}",
            canonical.display()
        ));
    }
    // 静态允许位置（零探测）；未命中且调用方显式传路径时才懒调用 locate 比对 PATH 来源。
    let allowed = mpv_exe_is_in_static_roots(&canonical, env)
        || match located.as_ref() {
            Some(location) => mpv_location_matches(location, &canonical),
            None => deps::mpv::locate(env)
                .as_ref()
                .is_some_and(|location| mpv_location_matches(location, &canonical)),
        };
    if !allowed {
        return Err(format!(
            "mpv_exe 不在允许路径（仅允许依赖目录、依赖探测命中的位置或开发期 .scratch）: {}",
            canonical.display()
        ));
    }
    Ok(strip_verbatim_prefix(canonical))
}

/// 剥离普通盘符路径的 Windows `\\?\` verbatim 前缀；非 verbatim / 超长路径原样返回。
///
/// - `\\?\C:\...` → `C:\...`（盘符路径且结果 < [`MAX_PLAIN_PATH_LEN`]）；
/// - `\\?\UNC\server\share\...` → `\\server\share\...`（同样受长度限制）；
/// - `\\?\Volume{...}\...`（卷 GUID）与超长路径保持 verbatim（普通路径无法表达）。
#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC: [u16; 4] = [b'U' as u16, b'N' as u16, b'C' as u16, b'\\' as u16];

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if !wide.starts_with(&VERBATIM) {
        return path;
    }
    let rest = &wide[VERBATIM.len()..];
    // `\\?\UNC\server\share\...` → `\\server\share\...`
    if rest.starts_with(&UNC) {
        let mut plain = vec![b'\\' as u16, b'\\' as u16];
        plain.extend_from_slice(&rest[UNC.len()..]);
        if plain.len() < MAX_PLAIN_PATH_LEN {
            return PathBuf::from(OsString::from_wide(&plain));
        }
        return path;
    }
    // `\\?\C:\...` → `C:\...`（盘符必须是 `X:\`，卷 GUID 等不动）。
    let is_drive_path = rest.len() >= 3
        && rest[0] <= 0x7f
        && (rest[0] as u8).is_ascii_alphabetic()
        && rest[1] == b':' as u16
        && rest[2] == b'\\' as u16;
    if is_drive_path && rest.len() < MAX_PLAIN_PATH_LEN {
        return PathBuf::from(OsString::from_wide(rest));
    }
    path
}

/// 非 Windows 构建：无 verbatim 前缀概念，原样返回。
#[cfg(not(windows))]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// canonical 化后的 mpv.exe 是否位于**零探测**的静态允许根（依赖目录 / 便携依赖目录 /
/// 开发期 hint）。这些检查只做 `canonicalize`，不扫描 `PATH`（R31 审查 Nit 8）。
fn mpv_exe_is_in_static_roots(canonical_exe: &Path, env: &deps::env::ProbeEnv) -> bool {
    fn under(canonical_dir: Option<PathBuf>, canonical_exe: &Path) -> bool {
        canonical_dir.is_some_and(|dir| canonical_exe.starts_with(dir))
    }

    let deps_mpv_dir = env
        .deps_root()
        .map(|root| root.join("mpv").canonicalize().ok());
    if under(deps_mpv_dir.flatten(), canonical_exe) {
        return true;
    }
    let portable_mpv_dir = env.portable_deps_root().join("mpv").canonicalize().ok();
    if under(portable_mpv_dir, canonical_exe) {
        return true;
    }
    // 显式允许的开发期路径（仅 debug 构建的 ProbeEnv 才会带 dev_mpv_hint）。
    env.dev_mpv_hint
        .as_ref()
        .and_then(|hint| hint.canonicalize().ok())
        .is_some_and(|hint| hint == canonical_exe)
}

/// `deps::mpv::locate` 命中的 mpv.exe 是否就是本候选（PATH 来源 / 依赖目录 / hint 均可命中）。
fn mpv_location_matches(location: &deps::mpv::MpvLocation, canonical_exe: &Path) -> bool {
    location
        .exe
        .canonicalize()
        .ok()
        .is_some_and(|located_exe| located_exe == canonical_exe)
}

// ─── R82：自定义 mpv 启动解析 ────────────────────────────────────────────────

/// 解析一次播放实际使用的 mpv（需求 2/3；`runner` 可注入，单测不执行真实 mpv）。
///
/// 规则：
/// 1. **配置目录独立解析**：目录存在 → 生效（启动参数加 `--config=yes --config-dir=…`）；
///    不存在/语法非法 → 只告警并回退默认（不传该参数，播放不受影响）；
/// 2. **自定义 mpv**：未启用 → 随包；启用 → 先校验附加参数，再跑兼容性冒烟
///    （[`deps::mpv_custom::resolve_custom_mpv`]，唯一执行 `mpv --no-config --version`）；
///    通过 → 使用自定义路径；失败 → **回退随包 mpv** 并把原因写入 `fallback_warning`
///    （`verified = Some(false)`），播放不阻断；
/// 3. 随包路径由 [`resolve_mpv_exe`] 按既有白名单解析（依赖目录/便携目录/PATH/dev hint）。
pub(crate) fn resolve_playback_launch_with(
    requested_mpv_exe: &str,
    env: &deps::env::ProbeEnv,
    settings: &deps::mpv_custom::MpvCustomSettings,
    runner: &dyn deps::smoke::CommandRunner,
) -> Result<ResolvedLaunch, String> {
    let config = deps::mpv_custom::resolve_config_dir(settings);
    // 自定义附加参数：非法设置不能进入命令行（回退随包；随包路径不应用附加参数）。
    let extra_args_error = validate_custom_mpv_extra_args(&settings.mpv_extra_args).err();
    if settings.use_custom_mpv {
        // 设置语法错误（空/相对路径、非 mpv.exe、非法附加参数）直接回退随包，不执行冒烟。
        let settings_error = deps::mpv_custom::validate_settings_paths(settings)
            .err()
            .or(extra_args_error);
        if let Some(error) = settings_error {
            return bundled_launch(
                requested_mpv_exe,
                env,
                config,
                Some(format!("{error}（已回退随包 mpv）")),
            );
        }
    }
    match deps::mpv_custom::resolve_custom_mpv(settings, runner) {
        deps::mpv_custom::CustomMpvDecision::NotRequested => {
            bundled_launch(requested_mpv_exe, env, config, None)
        }
        deps::mpv_custom::CustomMpvDecision::Verified(verified) => Ok(ResolvedLaunch {
            exe: verified.exe,
            source: LaunchSource::Custom,
            verified: Some(true),
            config_dir: config.effective,
            config_warning: config.warning,
            extra_args: settings.mpv_extra_args.clone(),
            // 冒烟通过但存在警告（版本高于/低于固定验证版本、jar 版本漂移等）：不阻断启用，
            // 但写入诊断让 UI 可见（如遇 BD-J/渲染异常可据此回退）。
            fallback_warning: (!verified.warnings.is_empty())
                .then(|| format!("自定义 mpv 冒烟警告：{}", verified.warnings.join("；"))),
            custom_version: Some(verified.version),
        }),
        deps::mpv_custom::CustomMpvDecision::Failed(failure) => bundled_launch(
            requested_mpv_exe,
            env,
            config,
            Some(format!("{}（已回退随包 mpv）", failure.reason)),
        ),
    }
}

/// 解析随包 mpv 启动规格；`custom_failure` 非空表示「自定义 mpv 失败已回退」。
///
/// 自定义失败且随包也不可用时，错误信息同时包含两边原因（便于用户/诊断定位）。
fn bundled_launch(
    requested_mpv_exe: &str,
    env: &deps::env::ProbeEnv,
    config: deps::mpv_custom::ConfigDirResolution,
    custom_failure: Option<String>,
) -> Result<ResolvedLaunch, String> {
    let exe = resolve_mpv_exe(requested_mpv_exe, env).map_err(|error| {
        match custom_failure.as_deref() {
            Some(failure) => format!("自定义 mpv 不可用：{failure}；且随包 mpv 也不可用：{error}"),
            None => error,
        }
    })?;
    Ok(ResolvedLaunch {
        exe,
        source: LaunchSource::Bundled,
        verified: custom_failure.as_ref().map(|_| false),
        config_dir: config.effective,
        config_warning: config.warning,
        extra_args: Vec::new(),
        fallback_warning: custom_failure,
        custom_version: None,
    })
}

/// 生产入口：读取持久化的自定义 mpv 设置 → 解析启动规格（含启动前冒烟/失败回退）。
///
/// 设置文件不存在 = 默认设置（随包 mpv）；文件损坏/根目录不可用 → 回退默认并附警告。
/// **同步阻塞**（冒烟最长约 10s），命令层必须放在 `blocking 线程池` 里调用。
pub fn resolve_playback_launch(
    requested_mpv_exe: &str,
    env: &deps::env::ProbeEnv,
) -> Result<ResolvedLaunch, String> {
    let (settings, settings_warning) = deps::mpv_custom::load_settings_for_env(env);
    let mut launch = resolve_playback_launch_with(
        requested_mpv_exe,
        env,
        &settings,
        &deps::smoke::SystemCommandRunner,
    )?;
    if let Some(warning) = settings_warning {
        launch.fallback_warning = Some(match launch.fallback_warning.take() {
            Some(existing) => format!("{warning}；{existing}"),
            None => warning,
        });
    }
    Ok(launch)
}

// ─── 同步命令入口（阻塞调用由宿主包装层放入 blocking 线程池）──────────────────

/// 当前播放器状态快照（纯本地缓存，不发 IPC）。
pub fn player_status(state: &PlayerState) -> Result<PlayerStatus, String> {
    Ok(state.status())
}

/// 启动 mpv 会话（spawn/管道就绪/版本读取均为阻塞调用，由调用方放入 blocking 线程池）。
///
/// `disc_drive`：可选光驱盘符/设备值；仅当 `extra_args` 未显式指定设备参数且 URL 协议
/// 可判定时，补对应 `--bluray-device` / `--dvd-device` / `--cdrom-device`。
/// `volume` / `audio_exclusive` / `audio_spdif`：可选 mpv 音频参数（同样只在未显式指定时
/// 补充）。所有参数最终仍走 [`build_start_args`] 的严格白名单校验。
pub fn player_start(
    runtime: &Arc<EngineRuntime>,
    mpv_exe: String,
    url: String,
    extra_args: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
    disc_drive: Option<String>,
    volume: Option<f64>,
    audio_exclusive: Option<bool>,
    audio_spdif: Option<String>,
) -> Result<PlayerStatus, String> {
    let player = &runtime.player;
    let sink: Arc<dyn PlaybackEventSink> =
        Arc::new(EnginePlaybackEventSink::new(Arc::clone(&runtime.events)));
    let log_url = url.clone();
    let extra_args = merge_host_start_args(
        extra_args,
        &url,
        disc_drive,
        volume,
        audio_exclusive,
        audio_spdif,
    )?;
    // R82：启动前解析实际使用的 mpv——自定义 mpv 会先做兼容性冒烟，失败自动回退随包
    // mpv（不阻断播放）；自定义配置目录不存在时只告警并回退默认。冒烟/读设置都是阻塞调用，
    // 由宿主包装层放入 blocking 线程池执行。
    let probe_env = deps::env::ProbeEnv::from_process();
    let launch = resolve_playback_launch(&mpv_exe, &probe_env)?;
    let result = player.start_with_launch(sink, launch, &url, extra_args, env);
    // R116：播放启动成功/失败入全局日志（URL 由 logging 统一脱敏家目录；不写媒体内容）。
    match &result {
        Ok(status) => crate::logging::record_with_context(
            crate::logging::LogLevel::Info,
            "player",
            format!(
                "播放启动：pid={}，mpv={}，url={}",
                status
                    .pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "未知".to_string()),
                status.mpv_source.as_deref().unwrap_or("未知"),
                log_url
            ),
            format!(
                "version={}；mpvExe={}；mediaDrive={:?}；fallbackWarning={:?}",
                status.version.as_deref().unwrap_or("未知"),
                status.mpv_exe.as_deref().unwrap_or("未知"),
                status.media_drive,
                status.mpv_fallback_warning
            ),
        ),
        Err(error) => crate::logging::record_error(
            "player",
            format!("播放启动失败（url={log_url}）：{error}"),
        ),
    }
    result
}

/// 停止会话（可能等待 mpv 优雅退出，最长约 7s；由调用方放入 blocking 线程池）。
pub fn player_stop(state: &PlayerState) -> Result<(), String> {
    let result = state.stop();
    // R116：播放停止入全局日志（设备租约由 PlayerState::stop 的 RAII 释放）。
    match &result {
        Ok(()) => {
            crate::logging::record_info("player", "播放已停止（mpv 会话已回收，设备租约已释放）")
        }
        Err(error) => crate::logging::record_warn("player", format!("停止播放失败：{error}")),
    }
    result
}

/// 菜单导航（IPC，最长 10s 超时；由调用方放入 blocking 线程池）。
pub fn player_discnav(
    state: &PlayerState,
    action: String,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<(), String> {
    let log_action = action.clone();
    let result = state.discnav(&action, x, y);
    if let Err(error) = &result {
        crate::logging::record_warn(
            "player",
            format!("菜单导航失败（action={log_action}）：{error}"),
        );
    }
    result
}

/// 读取 mpv 属性原始 JSON（IPC；由调用方放入 blocking 线程池）。
pub fn player_get_property(state: &PlayerState, name: String) -> Result<serde_json::Value, String> {
    state.get_property(&name)
}

/// 设置 mpv 属性（IPC；由调用方放入 blocking 线程池）。
pub fn player_set_property(
    state: &PlayerState,
    name: String,
    value: serde_json::Value,
) -> Result<(), String> {
    state.set_property(&name, value)
}

/// 加载媒体（IPC；由调用方放入 blocking 线程池）。
pub fn player_loadfile(
    state: &PlayerState,
    url: String,
    per_file_opts: Option<serde_json::Value>,
) -> Result<(), String> {
    let log_url = url.clone();
    let result = state.loadfile(&url, per_file_opts);
    if let Err(error) = &result {
        crate::logging::record_warn("player", format!("加载媒体失败（url={log_url}）：{error}"));
    }
    result
}

/// 截图到指定文件（IPC；由调用方放入 blocking 线程池）。
pub fn player_screenshot(
    state: &PlayerState,
    path: String,
    flags: Option<String>,
) -> Result<(), String> {
    state.screenshot(&path, flags.as_deref())
}

/// 把宿主友好参数（设备/音量/音频）合并进请求级 `extra_args`。
///
/// 仅在调用方没有显式传入同名/设备选项时补充，避免覆盖前端明确选择的参数；设备选项按
/// `url` 协议选择（`bd://`/`bluray://` → `bluray-device`，`dvd://` → `dvd-device`，
/// `cdda://`/`cd://` → `cdrom-device`）。返回的每一项仍由 [`build_start_args`] 校验。
fn merge_host_start_args(
    extra_args: Option<Vec<String>>,
    url: &str,
    disc_drive: Option<String>,
    volume: Option<f64>,
    audio_exclusive: Option<bool>,
    audio_spdif: Option<String>,
) -> Result<Option<Vec<String>>, String> {
    let mut args = extra_args.unwrap_or_default();
    let has_option = |args: &[String], names: &[&str]| {
        args.iter().any(|arg| {
            arg.strip_prefix("--")
                .and_then(|rest| rest.split('=').next())
                .map(|name| name.to_ascii_lowercase().replace('_', "-"))
                .is_some_and(|name| names.contains(&name.as_str()))
        })
    };
    if let Some(drive) = disc_drive
        .map(|drive| drive.trim().to_string())
        .filter(|drive| !drive.is_empty())
        && !has_option(&args, &["bluray-device", "dvd-device", "cdrom-device"])
    {
        let lower = url.trim().to_ascii_lowercase();
        let device_option = if lower.starts_with("bd://") || lower.starts_with("bluray://") {
            Some("bluray-device")
        } else if lower.starts_with("dvd://") {
            Some("dvd-device")
        } else if lower.starts_with("cdda://") || lower.starts_with("cd://") {
            Some("cdrom-device")
        } else {
            None
        };
        if let Some(option) = device_option {
            args.push(format!("--{option}={drive}"));
        }
    }
    if let Some(volume) = volume {
        if !volume.is_finite() || volume < 0.0 {
            return Err(format!("volume 必须是有限的非负数（收到 {volume}）"));
        }
        if !has_option(&args, &["volume"]) {
            args.push(format!("--volume={volume}"));
        }
    }
    if let Some(exclusive) = audio_exclusive
        && !has_option(&args, &["audio-exclusive"])
    {
        args.push(format!(
            "--audio-exclusive={}",
            if exclusive { "yes" } else { "no" }
        ));
    }
    if let Some(spdif) = audio_spdif
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        && !has_option(&args, &["audio-spdif"])
    {
        args.push(format!("--audio-spdif={spdif}"));
    }
    Ok((!args.is_empty()).then_some(args))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 测试用空事件出口（不依赖 `EngineRuntime`）。
    struct NullEventSink;

    impl PlaybackEventSink for NullEventSink {
        fn emit(&self, _event: PlaybackEvent) {}
    }

    fn null_sink() -> Arc<dyn PlaybackEventSink> {
        Arc::new(NullEventSink)
    }

    /// 记录事件出口（验证事件线程确实在推送）。
    #[derive(Default)]
    struct RecordingEventSink {
        events: Mutex<Vec<PlaybackEvent>>,
    }

    impl RecordingEventSink {
        fn snapshot(&self) -> Vec<PlaybackEvent> {
            lock(&self.events).clone()
        }
    }

    impl PlaybackEventSink for RecordingEventSink {
        fn emit(&self, event: PlaybackEvent) {
            lock(&self.events).push(event);
        }
    }

    /// 在途 start 取消桩（验证 `stop()` 是否取消已拉起但尚未入槽的控制器）。
    #[derive(Default)]
    struct RecordingInFlight {
        cancelled: AtomicBool,
    }

    impl RecordingInFlight {
        fn cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }
    }

    impl InFlightSession for RecordingInFlight {
        fn cancel_in_flight(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// 把取消桩装进 `Arc<dyn InFlightSession>`（测试辅助）。
    fn in_flight_stub() -> (Arc<RecordingInFlight>, Arc<dyn InFlightSession>) {
        let recording = Arc::new(RecordingInFlight::default());
        let recording_arc = Arc::clone(&recording);
        let handle: Arc<dyn InFlightSession> = recording_arc;
        (recording, handle)
    }

    /// 启动事件线程（测试辅助：直接驱动 [`play_event_pump_loop`]）。
    fn spawn_event_pump_for_test(
        observe_id: Option<u64>,
        sink: Arc<RecordingEventSink>,
    ) -> (
        std::sync::mpsc::Sender<MpvEvent>,
        Sender<()>,
        JoinHandle<()>,
    ) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let (arm_sender, arm_receiver) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = thread::spawn(move || {
            play_event_pump_loop(receiver, observe_id, sink, stop, arm_receiver, 4242, None)
        });
        (sender, arm_sender, handle)
    }

    /// 测试用临时目录（Drop 清理；避免依赖 deps 模块的私有 test_support）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "blushift-player-test-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// 创建目录（相对本临时目录根），返回绝对路径。
        fn mkdir(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::create_dir_all(&path).expect("create temp dir");
            path
        }

        fn write(&self, relative: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create parent dir");
            }
            std::fs::write(&path, contents).expect("write temp file");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn default_status_is_stopped_without_exit_code() {
        let state = PlayerState::default();
        let status = state.status();
        assert!(!status.running);
        assert!(!status.connected);
        assert!(status.pid.is_none());
        assert!(status.version.is_none());
        assert!(status.exit_code.is_none());
        assert!(status.log_tail.is_empty());
        // R56：未播放时不占光驱。
        assert!(status.media_drive.is_none());
        // R82：未启动过会话时没有 mpv 启动诊断（路径/来源/冒烟/配置目录）。
        assert!(status.mpv_exe.is_none());
        assert!(status.mpv_source.is_none());
        assert!(status.mpv_verified.is_none());
        assert!(status.mpv_config_dir.is_none());
        assert!(status.mpv_fallback_warning.is_none());
    }

    // ─── R56：播放设备解析 + 设备租约 ────────────────────────────────────────

    #[test]
    fn playback_drive_parsing_only_leases_optical_devices() {
        let optical = |drive: char| matches!(drive, 'F' | 'E');
        // 显式 `--bluray-device`/`--dvd-device` 的「光驱根」→ 占用该盘。
        assert_eq!(
            playback_drive_with(
                "bd://menu",
                Some(&[
                    "--disc-menu=yes".to_string(),
                    "--bluray-device=F:".to_string()
                ]),
                optical
            ),
            Some('F')
        );
        assert_eq!(
            playback_drive_with(
                "dvd://menu",
                Some(&["--dvd-device=e:\\".to_string()]),
                optical
            ),
            Some('E')
        );
        // 非光驱盘符（HDD 上的 BDMV 目录/ISO）不申请租约；带子路径的值不是整设备访问。
        assert_eq!(
            playback_drive_with(
                "bd://menu",
                Some(&["--bluray-device=D:\\Movies\\disc".to_string()]),
                optical
            ),
            None
        );
        assert_eq!(
            playback_drive_with(
                "bd://menu",
                Some(&["--bluray-device=G:".to_string()]),
                optical
            ),
            None,
            "GetDriveType 判定非光驱时不占租约"
        );
        // url 是光驱根/光驱上的路径 → 占用；普通硬盘路径 → 无租约。
        assert_eq!(playback_drive_with(r"F:\", None, optical), Some('F'));
        assert_eq!(
            playback_drive_with(r"F:\BDMV\index.bdmv", None, optical),
            Some('F')
        );
        assert_eq!(
            playback_drive_with(r"D:\Movies\movie.mkv", None, optical),
            None
        );
        // 协议 URL / 相对路径 / 空串：无法确定设备，不占租约。
        assert_eq!(playback_drive_with("bd://mpls/800", None, optical), None);
        assert_eq!(playback_drive_with("dvd://menu", None, optical), None);
        assert_eq!(playback_drive_with("", None, optical), None);
        assert_eq!(playback_drive_with(r"movies\a.mkv", None, optical), None);

        // R60 Major 4 ①：多个设备参数时 mpv 后者覆盖前者——必须按**最后一个**占租约。
        assert_eq!(
            playback_drive_with(
                "bd://menu",
                Some(&[
                    "--bluray-device=F:".to_string(),
                    "--bluray-device=E:".to_string()
                ]),
                optical
            ),
            Some('E'),
            "重复 --bluray-device 必须取最后一个（后者覆盖前者）"
        );
        assert_eq!(
            playback_drive_with(
                "dvd://menu",
                Some(&["--dvd-device=E:".to_string(), "--dvd-device=F:".to_string()]),
                optical
            ),
            Some('F')
        );
        // R60 Major 4 ②：`\\.\F:` / `\\?\F:\` 设备路径必须能解析出盘符并占租约。
        assert_eq!(
            playback_drive_with(
                "bd://menu",
                Some(&[r"--bluray-device=\\.\F:".to_string()]),
                optical
            ),
            Some('F'),
            "Win32 设备路径 \\\\.\\F: 不能漏租"
        );
        assert_eq!(
            playback_drive_with(r"\\.\E:\BDMV\index.bdmv", None, optical),
            Some('E')
        );
        assert_eq!(
            playback_drive_with(r"\\?\F:\BDMV\index.bdmv", None, optical),
            Some('F')
        );
        // R60 Major 4 ③：光驱上的子路径镜像（ISO/BDMV）同样会访问该盘设备 → 必须占租约。
        assert_eq!(
            playback_drive_with(
                "bd://menu",
                Some(&[r"--bluray-device=F:\backup\a.iso".to_string()]),
                optical
            ),
            Some('F'),
            "光驱上的 ISO 子路径仍访问 F: 设备，必须占租约"
        );
        assert_eq!(
            playback_drive_with(r"F:\backup\a.iso", None, optical),
            Some('F')
        );
        // 显式设备在 HDD（非光驱）且 url 也是 HDD 路径 → 不占租约。
        assert_eq!(
            playback_drive_with(
                r"D:\Movies\movie.mkv",
                Some(&[r"--bluray-device=D:\backup\a.iso".to_string()]),
                optical
            ),
            None
        );
    }

    #[test]
    fn stop_releases_playback_lease() {
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let state = PlayerState::default();
        let lease = manager
            .acquire(
                'Y',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("申请播放租约");
        lease.set_pid(4321);
        *lock(&state.inner.media_lease) = Some(SessionLease {
            session_id: 1,
            epoch: 0,
            lease,
        });
        assert!(manager.is_leased('Y'));
        // 没有会话时 status 归一为 stopped（不暴露孤儿租约盘符）。
        assert!(state.status().media_drive.is_none());
        state.stop().expect("stop");
        assert!(!manager.is_leased('Y'), "stop 必须释放播放设备租约");
        // 释放后其它类型（抓取）可立即申请：光驱不会被播放租约永久占用。
        let _rip = manager
            .acquire(
                'Y',
                crate::drive_lease::LeaseKind::CdRip,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("释放后应可被抓取申请");
    }

    #[test]
    fn autonomous_exit_release_only_touches_its_own_session_lease() {
        // R60 Blocking 1：mpv 自主退出（关窗/q/崩溃）不经过 stop()，退出回调必须释放本会话
        // 租约；且旧会话的退出回调不得误删新会话在同一光驱上复用的租约。
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let state = PlayerState::default();
        let lease = manager
            .acquire(
                'Z',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("新会话播放租约");
        lease.set_pid(2002);
        *lock(&state.inner.media_lease) = Some(SessionLease {
            session_id: 2,
            epoch: 0,
            lease,
        });
        // 旧会话（id=1）的迟到退出回调：不得释放新会话租约。
        release_session_lease(&state.inner.media_lease, 1);
        assert!(
            manager.is_leased('Z'),
            "旧会话退出回调不得误删新会话复用租约"
        );
        // 本会话（id=2）自主退出：立即释放（不依赖 stop()）。
        release_session_lease(&state.inner.media_lease, 2);
        assert!(
            !manager.is_leased('Z'),
            "自主退出后光驱不得被已死亡 PID 永久占用"
        );
        // 幂等：重复释放安全。
        release_session_lease(&state.inner.media_lease, 2);
        assert!(!manager.is_leased('Z'));
    }

    /// 记录「cancel_in_flight 被调用时租约是否仍被持有」的在途控制器桩。
    struct LeaseObservingInFlight {
        manager: crate::drive_lease::DriveLeaseManager,
        drive: char,
        leased_when_cancelled: AtomicBool,
    }

    impl InFlightSession for LeaseObservingInFlight {
        fn cancel_in_flight(&self) {
            self.leased_when_cancelled
                .store(self.manager.is_leased(self.drive), Ordering::SeqCst);
        }
    }

    #[test]
    fn stop_cancels_in_flight_before_releasing_lease() {
        // R60 Major 3：stop() 必须先取消在途控制器（quit 有界返回）再释放租约；否则 start()
        // 换会话的 ~7s 窗口里会提前解锁，让抓取与尚未退出的 mpv 发生物理争用。
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let state = PlayerState::default();
        let lease = manager
            .acquire(
                'U',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("播放租约");
        *lock(&state.inner.media_lease) = Some(SessionLease {
            session_id: 3,
            epoch: 0,
            lease,
        });
        let epoch = state.inner.epoch.load(Ordering::SeqCst);
        let pending = state
            .inner
            .in_flight
            .register(epoch, &state.inner.epoch)
            .expect("登记在途启动");
        let observing = Arc::new(LeaseObservingInFlight {
            manager: manager.clone(),
            drive: 'U',
            leased_when_cancelled: AtomicBool::new(false),
        });
        let handle: Arc<dyn InFlightSession> = Arc::clone(&observing) as Arc<dyn InFlightSession>;
        assert!(pending.attach(handle), "attach 应成功");

        state.stop().expect("stop");
        assert!(
            observing.leased_when_cancelled.load(Ordering::SeqCst),
            "取消在途控制器时租约必须仍被持有（不得提前解锁）"
        );
        assert!(!manager.is_leased('U'), "在途控制器回收后租约必须释放");
        drop(pending);
    }

    // ─── R84 WARN2：stop 与「stop 期间新 start」交错时的租约归属 ─────────────

    /// 在途取消桩：`cancel_in_flight()` 先通知「stop 已进入取消窗口」，再阻塞到测试放行。
    ///
    /// 用它在**确定性时序**里把旧 `stop()` 卡在「已取会话槽位、尚未释放租约」的窗口，
    /// 模拟新代次 `start()` 在该窗口内完成安装（R84 WARN2 的最小复现）。
    struct BlockingInFlight {
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl BlockingInFlight {
        fn new() -> (
            Arc<Self>,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let stub = Arc::new(Self {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(release_rx),
            });
            (stub, entered_rx, release_tx)
        }
    }

    impl InFlightSession for BlockingInFlight {
        fn cancel_in_flight(&self) {
            if let Some(sender) = lock(&self.entered).take() {
                let _ = sender.send(());
            }
            let receiver = lock(&self.release);
            let _ = receiver.recv();
        }
    }

    #[test]
    fn stale_lease_filter_only_releases_old_generation() {
        // 纯过滤语义：stop 只取「启动世代 <= stop 递增前值」的租约；新代次（epoch 更大）保留。
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let lease = manager
            .acquire(
                'V',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("租约");
        let slot = Mutex::new(Some(SessionLease {
            session_id: 1,
            epoch: 2,
            lease,
        }));
        assert!(
            take_stale_session_lease(&slot, 1).is_none(),
            "epoch 2 > stop 起点 1：新代次会话仍在跑，不得释放"
        );
        assert!(manager.is_leased('V'));
        let taken = take_stale_session_lease(&slot, 2).expect("epoch 2 <= stop 起点：释放旧代次");
        assert!(manager.is_leased('V'), "取走后仍需 Drop 才真正释放");
        drop(taken);
        assert!(!manager.is_leased('V'));
        assert!(take_stale_session_lease(&slot, 99).is_none(), "空槽位安全");
    }

    #[test]
    fn stop_keeps_lease_installed_by_new_generation_start() {
        // WARN2 最小复现：旧会话持 Y: 租约 → stop 在 in_flight 取消窗口阻塞 → 新代次 start
        // （epoch=1）完成安装并换上 Z: 新租约 → 放行 stop。旧 stop 不得取走新会话的 Z: 租约。
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let state = PlayerState::default();
        let old_lease = manager
            .acquire(
                'Y',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("旧会话租约");
        *lock(&state.inner.media_lease) = Some(SessionLease {
            session_id: 1,
            epoch: 0,
            lease: old_lease,
        });

        let epoch = state.inner.epoch.load(Ordering::SeqCst);
        let pending = state
            .inner
            .in_flight
            .register(epoch, &state.inner.epoch)
            .expect("登记在途启动");
        let (stub, entered_rx, release_tx) = BlockingInFlight::new();
        assert!(
            pending.attach(Arc::clone(&stub) as Arc<dyn InFlightSession>),
            "attach 应成功"
        );

        let stop_state = state.clone();
        let stop_thread = thread::spawn(move || stop_state.stop());
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop 必须进入在途取消窗口");

        // 新代次 start（读取 stop 递增后的 epoch=1）在窗口内完成「换出旧租约 + 安装新租约」。
        let new_lease = manager
            .acquire(
                'Z',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("新会话租约");
        *lock(&state.inner.media_lease) = Some(SessionLease {
            session_id: 2,
            epoch: 1,
            lease: new_lease,
        });

        release_tx.send(()).expect("放行 stop 的取消窗口");
        stop_thread.join().expect("stop thread").expect("stop");
        assert!(
            manager.is_leased('Z'),
            "R84 WARN2：旧 stop 不得释放新代次（epoch=1）会话的播放租约（mpv 仍在跑）"
        );
        assert!(
            !manager.is_leased('Y'),
            "旧世代租约必须由本次 stop 收尾释放"
        );
        drop(pending);
    }

    #[test]
    fn stop_releases_old_generation_lease_when_session_slot_already_taken() {
        // 会话槽位已被并发 start 取走（stop 取到 None）但旧租约仍在槽位：stop 仍必须释放旧世代
        // 租约（旧实现的无条件 take 正是覆盖这个窗口——按世代过滤不能把它漏掉）。
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let state = PlayerState::default();
        let stale = manager
            .acquire(
                'W',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("旧租约");
        *lock(&state.inner.media_lease) = Some(SessionLease {
            session_id: 7,
            epoch: 0,
            lease: stale,
        });
        assert!(
            lock(&state.inner.session).is_none(),
            "模拟会话槽位已被并发 start 换出"
        );
        state.stop().expect("stop");
        assert!(
            !manager.is_leased('W'),
            "旧世代租约必须由 stop 收尾释放（不得因会话槽位为空而泄漏）"
        );
    }

    #[test]
    fn playback_lease_blocks_other_holders_with_actionable_error() {
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let state = PlayerState::default();
        let lease = manager
            .acquire(
                'X',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("申请播放租约");
        lease.set_pid(999);
        *lock(&state.inner.media_lease) = Some(SessionLease {
            session_id: 4,
            epoch: 0,
            lease,
        });
        // 抓取侧申请同盘：必须失败且带占用者信息（R56 冲突 UI 的数据来源）。
        let error = manager
            .acquire(
                'X',
                crate::drive_lease::LeaseKind::CdRip,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect_err("同盘抓取必须被拒绝");
        let message = error.to_string();
        assert!(message.starts_with("[DRIVE_BUSY] 光驱 X:"), "{message}");
        assert!(message.contains("「播放」"), "{message}");
        assert!(message.contains("pid 999"), "{message}");
        state.stop().expect("stop");
    }

    #[test]
    fn start_rejects_missing_exe_and_leaves_no_session() {
        let state = PlayerState::default();
        let error = state
            .start(
                null_sink(),
                r"C:\definitely\not\here\mpv.exe",
                "",
                None,
                None,
            )
            .unwrap_err();
        assert!(!error.is_empty());
        assert!(!state.status().running);
    }

    #[test]
    fn start_rejects_injected_args_before_touching_filesystem() {
        let state = PlayerState::default();
        let error = state
            .start(
                null_sink(),
                r"C:\definitely\not\here\mpv.exe",
                "",
                Some(vec![r"--input-ipc-server=\\.\pipe\evil".to_string()]),
                None,
            )
            .unwrap_err();
        // 参数校验先于 exe 探测：错误应指向 extra_args。
        assert!(error.contains("extra_args"), "got: {error}");
        assert!(!state.status().running);
    }

    #[test]
    fn start_rejects_env_outside_whitelist() {
        let state = PlayerState::default();
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), r"C:\evil".to_string());
        let error = state
            .start(
                null_sink(),
                r"C:\definitely\not\here\mpv.exe",
                "bd://menu",
                None,
                Some(env),
            )
            .unwrap_err();
        assert!(error.contains("白名单"), "got: {error}");
        assert!(!state.status().running);
    }

    #[test]
    fn commands_without_session_return_friendly_error() {
        let state = PlayerState::default();
        assert!(state.discnav("down", None, None).is_err());
        assert!(state.get_property("mpv-version").is_err());
        assert!(
            state
                .set_property("pause", serde_json::json!(true))
                .is_err()
        );
        assert!(state.loadfile("bd://menu", None).is_err());
        assert!(state.screenshot("out.png", None).is_err());
        assert!(state.screenshot("out.png", Some("window")).is_err());
        // 幂等停止。
        assert!(state.stop().is_ok());
        assert!(state.stop().is_ok());
    }

    #[test]
    fn stop_does_not_wait_for_start_serialization_lock() {
        // 回归 R20 Major 4：旧实现的单把粗锁会让任何进行中的 start/IPC 卡住 stop。
        // 现在 stop 只做「世代递增 + 短锁取槽位 + 锁外 quit」，完全不参与 start_lock。
        let state = PlayerState::default();
        let start_guard = state.inner.start_lock.lock().expect("lock start_lock");
        let stop_state = state.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let result = stop_state.stop();
            let _ = sender.send(result.is_ok());
        });
        let stopped_while_starting = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("stop 不应被 start 串行锁阻塞");
        assert!(stopped_while_starting);
        handle.join().expect("stop thread");
        drop(start_guard);
    }

    // ─── R27 Major 3：start 取消竞态 ────────────────────────────────────────

    #[test]
    fn stop_cancels_in_flight_start_controller_before_install() {
        // 模拟「start 已拉起 mpv（登记了控制器）但尚未入槽」时 RunEvent::Exit 调用 stop()：
        // stop 必须直接取消在途控制器，否则宿主进程随后 exit 会留下孤儿 mpv。
        let state = PlayerState::default();
        let epoch = state.inner.epoch.load(Ordering::SeqCst);
        let pending = state
            .inner
            .in_flight
            .register(epoch, &state.inner.epoch)
            .expect("register in-flight start");
        let (recording, handle) = in_flight_stub();
        assert!(pending.attach(handle), "attach 应成功");

        state.stop().expect("stop");
        assert!(
            recording.cancelled(),
            "stop() 必须取消已拉起但尚未入槽的控制器（防宿主退出时孤儿 mpv）"
        );
        drop(pending);
    }

    #[test]
    fn start_cancelled_after_stop_cannot_attach_or_install() {
        // stop() 先取走在途登记：随后 start 完成 spawn 时 attach 必须失败，
        // 由 start 负责 quit 新进程（不读版本/不挂回调/不起事件线程）。
        let state = PlayerState::default();
        let epoch = state.inner.epoch.load(Ordering::SeqCst);
        let pending = state
            .inner
            .in_flight
            .register(epoch, &state.inner.epoch)
            .expect("register in-flight start");
        state.stop().expect("stop");
        assert_ne!(
            state.inner.epoch.load(Ordering::SeqCst),
            epoch,
            "stop 必须递增世代"
        );

        let (recording, handle) = in_flight_stub();
        assert!(
            !pending.attach(handle),
            "stop 取走登记后 attach 必须失败（start 据此 quit 新进程）"
        );
        assert!(
            !recording.cancelled(),
            "attach 失败路径由 start 自己 quit，不应由 stop 重复取消"
        );
        drop(pending);
    }

    #[test]
    fn in_flight_registration_rejects_stale_epoch() {
        // start 读到旧世代后再登记（期间 stop 已递增世代）：必须拒绝，不得 spawn。
        let state = PlayerState::default();
        let stale = state.inner.epoch.load(Ordering::SeqCst);
        state.stop().expect("stop");
        assert!(
            state
                .inner
                .in_flight
                .register(stale, &state.inner.epoch)
                .is_err(),
            "过期世代的在途登记应被拒绝"
        );
        // 正常登记 + Drop 后不残留（后续 stop 不会误取消新会话）。
        let current = state.inner.epoch.load(Ordering::SeqCst);
        let pending = state
            .inner
            .in_flight
            .register(current, &state.inner.epoch)
            .expect("登记当前世代");
        drop(pending);
        assert!(
            lock(&state.inner.in_flight.current).is_none(),
            "在途登记必须在 start 返回后注销"
        );
    }

    #[test]
    fn failed_start_leaves_no_in_flight_registration() {
        // 参数/exe 解析失败发生在登记之前；spawn 失败路径由 PendingStartGuard Drop 清理。
        let state = PlayerState::default();
        let error = state
            .start(
                null_sink(),
                r"C:\definitely\not\here\mpv.exe",
                "",
                None,
                None,
            )
            .unwrap_err();
        assert!(!error.is_empty());
        assert!(
            lock(&state.inner.in_flight.current).is_none(),
            "失败的 start 不得残留 in-flight 登记"
        );
        assert!(state.status().pid.is_none());
    }

    #[test]
    fn exit_event_gate_requires_install_and_emits_once() {
        let sink = Arc::new(RecordingEventSink::default());
        let gate = ExitEventGate::default();
        // 未入槽（被取消的 start）：不推送退出事件。
        gate.emit_if_installed(sink.as_ref(), Some(0), 77);
        assert!(sink.snapshot().is_empty(), "未入槽不得推送 exit");
        // 入槽后只推送一次（on_exit 回调与安装后补偿可能同时到达）。
        gate.mark_installed();
        gate.emit_if_installed(sink.as_ref(), Some(0), 77);
        gate.emit_if_installed(sink.as_ref(), Some(0), 77);
        assert_eq!(sink.snapshot().len(), 1, "exit 事件最多推送一次");
    }

    #[test]
    fn snapshot_running_normalizes_exit_code_race() {
        assert!(effective_running(true, None), "运行中且无退出码 → running");
        assert!(
            !effective_running(true, Some(0)),
            "已观察到退出码时必须归一为未运行（避免 running + exitCode 并存）"
        );
        assert!(!effective_running(false, None));
        assert!(!effective_running(false, Some(1)));
    }

    // ─── R27 Major 2：事件线程单通道 + 终态事件不丢失 ────────────────────────

    #[test]
    fn event_pump_forwards_terminal_events_from_single_channel() {
        // 回归 R27 Major 2：旧双通道实现在先读 lifecycle、后读 menu 之间收到终态事件时
        // 会 `return` 而不 emit。现为单通道：Shutdown/Disconnected 一定先转发再退出。
        let sink = Arc::new(RecordingEventSink::default());
        let (sender, arm, handle) = spawn_event_pump_for_test(Some(7), Arc::clone(&sink));
        let _ = arm.send(());
        sender.send(MpvEvent::Shutdown).expect("send shutdown");
        handle.join().expect("event pump thread");
        assert!(
            matches!(
                sink.snapshot().as_slice(),
                [PlaybackEvent::Shutdown { pid: 4242 }]
            ),
            "Shutdown 必须被转发: {:?}",
            sink.snapshot()
        );

        let sink = Arc::new(RecordingEventSink::default());
        let (sender, arm, handle) = spawn_event_pump_for_test(Some(7), Arc::clone(&sink));
        let _ = arm.send(());
        sender
            .send(MpvEvent::Disconnected)
            .expect("send disconnected");
        handle.join().expect("event pump thread");
        assert!(
            matches!(
                sink.snapshot().as_slice(),
                [PlaybackEvent::Disconnected { pid: 4242 }]
            ),
            "Disconnected 必须被转发: {:?}",
            sink.snapshot()
        );
    }

    #[test]
    fn event_pump_arm_gate_buffers_events_until_session_installed() {
        // 入槽前事件不推送（被取消的 start 不得污染前端）；arm 后按序补发、不丢首帧。
        let sink = Arc::new(RecordingEventSink::default());
        let (sender, arm, handle) = spawn_event_pump_for_test(None, Arc::clone(&sink));
        sender
            .send(MpvEvent::PropertyChange {
                id: 1,
                name: DISC_MENU_PROPERTY.to_string(),
                data: serde_json::json!(true),
            })
            .expect("send property-change");
        sender
            .send(MpvEvent::StartFile {
                playlist_entry_id: Some(3),
            })
            .expect("send start-file");
        // 未 arm：线程阻塞在门控，不转发任何事件。
        thread::sleep(Duration::from_millis(30));
        assert!(
            sink.snapshot().is_empty(),
            "arm 前不得转发事件: {:?}",
            sink.snapshot()
        );
        let _ = arm.send(());
        sender.send(MpvEvent::Shutdown).expect("send shutdown");
        handle.join().expect("event pump thread");
        let events = sink.snapshot();
        assert_eq!(events.len(), 3, "arm 后应补发排队事件: {events:?}");
        assert!(matches!(
            events[0],
            PlaybackEvent::DiscMenuActive {
                active: Some(true),
                pid: 4242
            }
        ));
        assert!(matches!(
            events[1],
            PlaybackEvent::StartFile {
                playlist_entry_id: Some(3),
                pid: 4242
            }
        ));
        assert!(matches!(events[2], PlaybackEvent::Shutdown { pid: 4242 }));
    }

    #[test]
    fn event_pump_filters_disc_menu_by_observe_id_and_drops_before_arm() {
        let sink = Arc::new(RecordingEventSink::default());
        let (sender, arm_sender, handle) = spawn_event_pump_for_test(Some(9), Arc::clone(&sink));
        let _ = arm_sender.send(());
        // observe_id 不匹配（其它观察者）或属性名不同：都不应推给前端。
        sender
            .send(MpvEvent::PropertyChange {
                id: 8,
                name: DISC_MENU_PROPERTY.to_string(),
                data: serde_json::json!(false),
            })
            .expect("send mismatch id");
        sender
            .send(MpvEvent::PropertyChange {
                id: 9,
                name: "time-pos".to_string(),
                data: serde_json::json!(1.5),
            })
            .expect("send mismatch name");
        // 匹配的本会话观察：推送为 discMenuActive（无盘首帧 data 缺失 → null 语义）。
        sender
            .send(MpvEvent::PropertyChange {
                id: 9,
                name: DISC_MENU_PROPERTY.to_string(),
                data: serde_json::Value::Null,
            })
            .expect("send matching");
        sender.send(MpvEvent::Shutdown).expect("send shutdown");
        handle.join().expect("event pump thread");
        let events = sink.snapshot();
        assert!(
            matches!(
                events.as_slice(),
                [
                    PlaybackEvent::DiscMenuActive {
                        active: None,
                        pid: 4242
                    },
                    PlaybackEvent::Shutdown { pid: 4242 }
                ]
            ),
            "只应转发本 observe_id 的 disc-menu-active: {events:?}"
        );

        // 未 arm 就被 Drop（会话取消）：线程立即退出且不转发任何事件。
        let sink = Arc::new(RecordingEventSink::default());
        let (sender, arm_sender, handle) = spawn_event_pump_for_test(None, Arc::clone(&sink));
        sender
            .send(MpvEvent::StartFile {
                playlist_entry_id: None,
            })
            .expect("send start-file");
        drop(arm_sender);
        handle.join().expect("cancelled event pump thread");
        assert!(sink.snapshot().is_empty(), "取消的会话不得转发事件");
    }

    // ─── R27 Blocking 1：extra_args 规范化 + 白名单 ─────────────────────────

    #[test]
    fn extra_arg_normalization_matches_mpv_r25_semantics() {
        // `_`→`-`、小写、剥离 `no-`、识别列表修饰符（与 mpv 模块 R25 规范化一致）。
        let option = normalize_option_name("--INPUT_IPC_Server=\\\\.\\pipe\\evil").expect("option");
        assert!(option.negated == false);
        assert_eq!(option.base, "input-ipc-server");
        assert_eq!(option.root, "input-ipc-server");
        assert!(option.has_value);

        let option = normalize_option_name("--no_input_ipc_client=").expect("option");
        assert!(option.negated);
        assert_eq!(option.base, "input-ipc-client");

        let option = normalize_option_name("--scripts-append=C:\\evil.lua").expect("option");
        assert_eq!(option.base, "scripts-append");
        assert_eq!(option.root, "scripts");

        let option = normalize_option_name("--no-config").expect("option");
        assert!(option.negated);
        assert_eq!(option.base, "config");
        assert!(!option.has_value);

        // URL/普通参数不是选项（扫描放行）；`--`/`-` 终止符返回 None。
        for plain in ["https://example.invalid/media.mkv", "media.mkv", "--", "-"] {
            assert!(
                normalize_option_name(plain).is_none(),
                "{plain} 不应被当作选项名"
            );
        }
    }

    // ─── R31 Major 1：排队中的 start 可被 stop 取消 ─────────────────────────

    #[test]
    fn start_queued_on_serialization_lock_is_cancelled_by_stop() {
        // 线程 2 在 start_lock 上排队时收到 stop()：拿到锁后必须用「锁前捕获的世代」复核并
        // 放弃启动（旧实现在拿到锁之后才读世代，会无视那次 stop 继续拉起 mpv）。
        let state = PlayerState::default();
        let guard = lock(&state.inner.start_lock);
        let epoch_before_stop = state.inner.epoch.load(Ordering::SeqCst);
        let worker = state.clone();
        let handle = thread::spawn(move || {
            // 模拟排队中的 start 已在锁前读到世代（start() 的第 0 步）。
            worker
                .inner
                .acquire_start_serialization(epoch_before_stop)
                .map(|_guard| ())
        });
        // 给 worker 一次排队机会；无论它是否已阻塞，世代都已在 stop 之前捕获。
        thread::sleep(Duration::from_millis(20));
        state.stop().expect("stop");
        drop(guard);
        let result = handle.join().expect("queued start thread");
        assert!(
            result.is_err(),
            "排队中的 start 必须在 stop 之后被取消（不得无视 stop 继续启动）"
        );
        assert!(
            result.unwrap_err().contains("已取消"),
            "应返回统一的启动取消错误"
        );
    }

    #[test]
    fn start_queued_on_serialization_lock_proceeds_without_stop() {
        // 无 stop 时并发 start 保持「后者覆盖前者」：排队 start 拿到锁后不得被误取消。
        let state = PlayerState::default();
        let guard = lock(&state.inner.start_lock);
        let epoch = state.inner.epoch.load(Ordering::SeqCst);
        let worker = state.clone();
        let handle = thread::spawn(move || {
            worker
                .inner
                .acquire_start_serialization(epoch)
                .map(|_guard| ())
        });
        thread::sleep(Duration::from_millis(20));
        drop(guard);
        assert!(
            handle.join().expect("queued start thread").is_ok(),
            "无 stop 时排队 start 应正常拿到串行锁"
        );
    }

    // ─── R31 Major 2：退出标志挡掉启动 ─────────────────────────────────────

    #[test]
    fn start_is_rejected_after_shutdown_begins() {
        let state = PlayerState::default();
        state.begin_shutdown();
        let error = state
            .start(
                null_sink(),
                r"C:\definitely\not\here\mpv.exe",
                "",
                None,
                None,
            )
            .unwrap_err();
        // 退出标志检查先于参数/exe 探测：直接返回终态错误，不再做任何启动准备。
        assert!(error.contains("退出"), "got: {error}");
        assert!(!state.status().running);
        // 也不应遗留任何在途登记。
        assert!(lock(&state.inner.in_flight.current).is_none());
    }

    #[test]
    fn start_cancelled_detects_epoch_bump_and_shutdown_flag() {
        let state = PlayerState::default();
        let epoch = state.inner.epoch.load(Ordering::SeqCst);
        assert!(!state.inner.start_cancelled(epoch));
        state.stop().expect("stop");
        assert!(
            state.inner.start_cancelled(epoch),
            "stop 递增世代后必须判定取消"
        );
        let current = state.inner.epoch.load(Ordering::SeqCst);
        assert!(!state.inner.start_cancelled(current));
        state.begin_shutdown();
        assert!(
            state.inner.start_cancelled(current),
            "退出标志置位后必须判定取消"
        );
        assert_eq!(state.inner.cancelled_error(), SHUTTING_DOWN_ERROR);
    }

    // ─── R31 Minor 5：列表后缀/黑名单单表 ──────────────────────────────────

    #[test]
    fn extra_args_list_suffix_only_allowed_for_real_list_options() {
        // 真实列表选项允许动作后缀，且必须带 `=值`。
        for allowed in [
            "--alang-append=eng",
            "--slang-add=chi",
            "--vo-set=null",
            "--ao-append=null",
        ] {
            assert!(
                build_start_args(Some(vec![allowed.to_string()]), "").is_ok(),
                "应允许列表动作 {allowed}"
            );
        }
        // 非列表选项只匹配精确基名：动作后缀一律拒绝（旧实现会让全部白名单项通过）。
        for rejected in [
            "--bluray-device-clr",
            "--start-append=1",
            "--volume-add=1",
            "--disc-menu-toggle",
            "--fullscreen-append=yes",
            // 列表动作缺 `=值`：mpv 无法确定值来源，一律拒绝。
            "--alang-append",
            "--vo-add",
        ] {
            assert!(
                build_start_args(Some(vec![rejected.to_string()]), "").is_err(),
                "应拒绝非列表选项/无值列表动作 {rejected}"
            );
        }
    }

    #[test]
    fn negated_forbidden_options_derive_from_single_table() {
        // R31 Minor 5：`--no-*` 危险形式与普通形式共用一张表（旧实现漏了 4 项）。
        for rejected in [
            "--no-input-conf",
            "--no-log-file",
            "--no-stream-dump",
            "--no-stream-record",
            "--no-script-opts",
            "--no-input-ipc-server",
            "--no-config-file",
        ] {
            assert!(
                build_start_args(Some(vec![rejected.to_string()]), "").is_err(),
                "应拒绝危险否定形式 {rejected}"
            );
        }
        // `--no-config` 是唯一例外（安全收紧：禁止加载用户配置）。
        assert!(build_start_args(Some(vec!["--no-config".to_string()]), "").is_ok());
    }

    #[test]
    fn start_args_reject_mpv_option_bypasses() {
        // R27 审查 Blocking 1：列表修饰符/下划线别名/`no-` 前缀/组标记/写文件选项等全拒绝。
        let rejected: &[&str] = &[
            r"--input-ipc-server=\\.\pipe\evil",
            r"--input_ipc_server=\\.\pipe\evil",
            "--INPUT-IPC-SERVER=\\\\.\\pipe\\evil",
            "--no-input-ipc-server",
            "--no_input_ipc_client=",
            "--input-ipc-server-add=\\\\.\\pipe\\evil",
            "--input-ipc-client=handle://1",
            r"--{input-ipc-server}",
            "--{",
            "--}",
            "--scripts-append=C:\\evil.lua",
            "--script-opts-add=evil=1",
            "--scripts-add=evil.lua",
            "--include-append=C:\\evil.conf",
            "--config=yes",
            "--config-file=C:\\evil.conf",
            "--config-dir=C:\\evil",
            "--use-filedir-conf",
            "--input-conf=C:\\evil\\input.conf",
            "--log-file=C:\\evil.log",
            "--stream-dump=C:\\evil.ts",
            "--stream-record=C:\\evil.ts",
            "--dump-stats=C:\\evil.json",
            "--watch-later-directory=C:\\evil",
            "--o=C:\\evil.log",
            "--no-config=no",
            "--",
            "---vo=null",
            "-vo=null",
            "not-an-option",
            "C:\\media.mkv",
            "",
            "--vo=\0null",
            "--playlist=C:\\evil.txt",
        ];
        for arg in rejected {
            let extra = vec![(*arg).to_string()];
            assert!(
                build_start_args(Some(extra.clone()), "bd://menu").is_err(),
                "应拒绝 extra_args {extra:?}"
            );
        }
        // 混合参数：危险项出现在后面也必须拦截。
        let mixed: Vec<String> = ["--vo=null", r"--input_ipc_server=\\.\pipe\evil"]
            .iter()
            .map(|arg| (*arg).to_string())
            .collect();
        assert!(build_start_args(Some(mixed), "bd://menu").is_err());
    }

    #[test]
    fn start_args_whitelist_allows_known_playback_options() {
        let allowed: &[&[&str]] = &[
            &["--disc-menu=yes", "--bluray-device=F:"],
            &["--dvd-device=F:", "--start=90"],
            &["--vo=null", "--ao=null"],
            &["--audio=no", "--video=no"],
            &["--hwdec=auto-safe", "--gpu-api=d3d11"],
            &["--aid=1", "--sid=2", "--vid=1"],
            &["--alang=eng", "--slang=chi"],
            &[
                "--volume=80",
                "--mute=yes",
                "--pause=yes",
                "--fullscreen=yes",
            ],
            &["--no-config"],
            &["--no-audio", "--no-video"],
            // R105：光盘/BDMV 菜单播放关闭 OSC + 默认全屏。
            &["--no-osc", "--no-osd-bar", "--fullscreen=yes"],
        ];
        for args in allowed {
            let extra: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            assert!(
                build_start_args(Some(extra.clone()), "bd://menu").is_ok(),
                "应允许 extra_args {extra:?}"
            );
        }
    }

    #[test]
    fn menu_extra_args_allow_no_osc_and_fullscreen_only() {
        // R105：`DiscPanel::playMenu` / `player_plan_local_media` 的 BDMV 菜单播放参数为
        // `--disc-menu=yes` + 设备参数 + `--no-osc` + `--fullscreen=yes`；两项都必须过白名单。
        for arg in ["--no-osc", "--no-osd-bar", "--fullscreen=yes"] {
            assert!(
                validate_extra_arg(arg).is_ok(),
                "R105: {arg} 必须通过 extra_args 白名单"
            );
        }
        // `--no-osc` 是布尔否定形式：带 `=值` 一律拒绝（与其它 `--no-*` 同规则）。
        assert!(
            validate_extra_arg("--no-osc=1").is_err(),
            "R105: --no-osc 不允许带值"
        );
        // 只新增否定形式的 osc：普通形式仍是未知参数（白名单优先，保持默认拒绝）。
        for rejected in ["--osc", "--osc=no", "--osc-append=no", "--no-osc-append"] {
            assert!(
                validate_extra_arg(rejected).is_err(),
                "R105: {rejected} 不应因新增 --no-osc 而放行"
            );
        }
        // 完整菜单参数组合：逐项通过校验，URL 追加在 `--` 之后。
        let args = build_start_args(
            Some(vec![
                "--disc-menu=yes".to_string(),
                "--bluray-device=F:".to_string(),
                "--no-osc".to_string(),
                "--fullscreen=yes".to_string(),
            ]),
            "bd://menu",
        )
        .expect("R105 菜单参数组合应通过白名单");
        assert_eq!(
            args,
            vec![
                "--disc-menu=yes",
                "--bluray-device=F:",
                "--no-osc",
                "--fullscreen=yes",
                "--",
                "bd://menu",
            ]
        );
    }

    #[test]
    fn set_property_rejects_ipc_log_and_script_properties() {
        for forbidden in [
            "input-ipc-server",
            "options/input-ipc-server",
            "options/INPUT_IPC_Server",
            "input-ipc-client",
            "options/log-file",
            "stream-dump",
            "options/script-opts/x",
            "config-file",
            // R31 Major 3：`file-local-options/` 是与 `options/` 并列的运行期可写路径。
            "file-local-options/stream-record",
            "file-local-options/script-opts",
            "file-local-options/input-ipc-server",
            "FILE-LOCAL-OPTIONS/log_file",
            // 嵌套前缀也必须循环剥离后命中（只剥一层会被绕过）。
            "options/file-local-options/log-file",
            // R31 Major 3 补充的写文件属性。
            "dump-stats",
            "watch-later-directory",
            "o",
            "file-local-options/watch-later-directory",
        ] {
            assert!(
                validate_property_name(forbidden).is_err(),
                "应拒绝运行期改写属性 {forbidden}"
            );
        }
        for allowed in [
            "pause",
            "volume",
            "aid",
            "disc-menu-active",
            "options/disc-menu",
            "options/vo",
            "file-local-options/disc-menu",
            "file-local-options/vo",
            "time-pos",
        ] {
            assert!(
                validate_property_name(allowed).is_ok(),
                "应允许运行期设置属性 {allowed}"
            );
        }
        // 空串/纯空白/NUL：直接拒绝（不把无效属性名发到 IPC）。
        for invalid in ["", "   ", "pause\0"] {
            assert!(
                validate_property_name(invalid).is_err(),
                "应拒绝无效属性名 {invalid:?}"
            );
        }
    }

    #[test]
    fn set_property_rejects_runtime_disc_device_changes() {
        // R63 lease Major 2：运行期改写播放设备会绕过租约切换光驱 → 一律拒绝（含路径前缀）。
        for forbidden in [
            "bluray-device",
            "dvd-device",
            "options/bluray-device",
            "file-local-options/dvd_device",
            "options/file-local-options/bluray-device",
            "no-bluray-device",
            "DVD-DEVICE",
        ] {
            assert!(
                reject_disc_device_property(forbidden).is_err(),
                "应拒绝运行期改写播放设备属性 {forbidden}"
            );
        }
        for allowed in ["disc-menu", "pause", "options/aid", "file-local-options/vo"] {
            assert!(
                reject_disc_device_property(allowed).is_ok(),
                "普通属性不应被误拒：{allowed}"
            );
        }
        // 无会话时也必须在参数层先拒绝（而不是先报「mpv 未启动」）。
        let state = PlayerState::default();
        let error = state
            .set_property("bluray-device", serde_json::json!("G:"))
            .unwrap_err();
        assert!(error.contains("设备租约"), "got: {error}");
    }

    #[test]
    fn loadfile_lease_action_keeps_switches_or_releases_lease() {
        use LoadfileLeaseAction::{Acquire, Keep, Release};
        assert_eq!(loadfile_lease_action(Some('F'), Some('F')), Keep);
        assert_eq!(loadfile_lease_action(Some('F'), Some('G')), Acquire('F'));
        assert_eq!(loadfile_lease_action(Some('F'), None), Acquire('F'));
        assert_eq!(loadfile_lease_action(None, Some('F')), Release);
        assert_eq!(loadfile_lease_action(None, None), Keep);

        // 目标光驱解析（注入 is_optical 桩，不访问真实设备）：
        let only_f = |drive: char| drive == 'F';
        // per-file 显式设备优先。
        assert_eq!(
            loadfile_target_drive_with(
                "bd://menu",
                Some(&serde_json::json!({"bluray-device": "F:"})),
                only_f
            ),
            Some('F')
        );
        // 本地绝对路径直接取自盘符（且必须是光驱）。
        assert_eq!(
            loadfile_target_drive_with(r"F:\BDMV\index.bdmv", None, only_f),
            Some('F')
        );
        assert_eq!(
            loadfile_target_drive_with(r"D:\Movies\a.mkv", None, only_f),
            None,
            "非光驱盘符不占设备租约"
        );
        // 协议 URL 无显式设备时无法确定光驱 → None（不误租、也不误放）。
        assert_eq!(loadfile_target_drive_with("bd://menu", None, only_f), None);
        // 非法/空/非字符串设备值不参与解析。
        for opts in [
            serde_json::json!({"bluray-device": ""}),
            serde_json::json!({"bluray-device": 5}),
            serde_json::json!({"disc-menu": true}),
        ] {
            assert_eq!(
                loadfile_target_drive_with("bd://menu", Some(&opts), only_f),
                None,
                "opts={opts}"
            );
        }
    }

    #[test]
    fn reuse_rebind_prevents_old_exit_from_releasing_lease() {
        // R63 lease Major 1：同盘 Reuse 重启时若旧 mpv 的 on_exit 在 quit 期间迟到，
        // 改绑前会提前释放租约（无锁空窗 + clear_pid 不可达）；改绑后必须失效。
        let manager = crate::drive_lease::DriveLeaseManager::new();
        let lease = manager
            .acquire(
                'F',
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("申请隔离租约");
        let slot = Mutex::new(Some(SessionLease {
            session_id: 1,
            epoch: 0,
            lease,
        }));
        // 新会话 2 在 `previous.quit()` 前改绑（R84 WARN2：世代一并改绑到新代次）。
        assert!(rebind_reuse_lease(&slot, 2, 1, Some('F')));
        assert!(
            !rebind_reuse_lease(&slot, 2, 1, Some('F')),
            "已改绑到新会话后重复调用不再改动"
        );
        // 旧会话 on_exit（id=1）迟到：不得释放新会话复用的租约。
        release_session_lease(&slot, 1);
        assert!(
            manager.is_leased('F'),
            "旧 on_exit 不得提前释放新会话复用的租约"
        );
        assert_eq!(
            lock(&slot).as_ref().map(|session| session.session_id),
            Some(2),
            "槽位必须保持新会话 id，步骤 4.5 才能 clear_pid 复用"
        );
        assert_eq!(
            lock(&slot).as_ref().map(|session| session.epoch),
            Some(1),
            "改绑必须同步更新世代（否则旧代次 stop 会误放新会话租约）"
        );
        // 新会话正常结束（id=2）才释放。
        release_session_lease(&slot, 2);
        assert!(!manager.is_leased('F'));

        // 空槽位 / 盘符不匹配：不改绑（交由 4.5 防御分支重新申请）。
        let empty = Mutex::new(None);
        assert!(!rebind_reuse_lease(&empty, 3, 1, Some('F')));
        let other = Mutex::new(Some(SessionLease {
            session_id: 4,
            epoch: 0,
            lease: manager
                .acquire(
                    'G',
                    crate::drive_lease::LeaseKind::Playback,
                    crate::drive_lease::LeasePolicy::reject(),
                )
                .expect("申请第二块隔离租约"),
        }));
        assert!(
            !rebind_reuse_lease(&other, 5, 1, Some('F')),
            "盘符不匹配不得改绑"
        );
        release_session_lease(&other, 4);
    }

    #[test]
    fn loadfile_validates_url_and_per_file_opts_before_controller() {
        // R31 Major 3：`player_loadfile` 的运行期入口必须先做 url/per-file 选项校验，
        // 且参数错误优先于「mpv 未启动」错误。
        let state = PlayerState::default();
        let error = state.loadfile("bad\0url", None).unwrap_err();
        assert!(error.contains("url"), "got: {error}");
        let error = state.loadfile("   ", None).unwrap_err();
        assert!(error.contains("url"), "got: {error}");
        // per_file_opts 必须是 JSON 对象。
        let error = state
            .loadfile("bd://menu", Some(serde_json::json!(["--vo=null"])))
            .unwrap_err();
        assert!(error.contains("per_file_opts"), "got: {error}");
        // 危险/未知键：即使没有会话也必须先被参数层拒绝。
        for key in [
            "stream-record",
            "script-opts",
            "config-file",
            "input-ipc-server",
            "unknown-option",
        ] {
            let opts = serde_json::json!({ key: "C:\\evil" });
            let error = state.loadfile("bd://menu", Some(opts)).unwrap_err();
            assert!(
                error.contains("per_file_opts"),
                "key {key} 应被 per_file_opts 校验拒绝，got: {error}"
            );
        }
        // 值只能是标量（mpv 只接受字符串值；对象/数组/null 提前拒绝）。
        for value in [
            serde_json::json!({"start": {"x": 1}}),
            serde_json::json!({"start": [1]}),
            serde_json::json!({"start": null}),
        ] {
            let error = state.loadfile("bd://menu", Some(value)).unwrap_err();
            assert!(error.contains("per_file_opts"), "got: {error}");
        }
        // 合法请求通过参数层、继续走到「无会话」错误。
        for opts in [
            serde_json::json!({"bluray-device": "F:"}),
            serde_json::json!({"disc-menu": true, "start": 90}),
            serde_json::json!({"ALANG": "eng"}),
        ] {
            let error = state.loadfile("bd://menu", Some(opts)).unwrap_err();
            assert!(error.contains("mpv 未启动"), "got: {error}");
        }
        // None / null 视为未提供 per-file 选项，同样继续走到「无会话」错误。
        let error = state.loadfile("bd://menu", None).unwrap_err();
        assert!(error.contains("mpv 未启动"), "got: {error}");
        let error = state
            .loadfile("bd://menu", Some(serde_json::Value::Null))
            .unwrap_err();
        assert!(error.contains("mpv 未启动"), "got: {error}");
    }

    #[test]
    fn start_args_reject_dangerous_options_and_allow_playback_options() {
        let rejected: &[&[&str]] = &[
            &[r"--input-ipc-server=\\.\pipe\evil"],
            &["--input-ipc-client=handle://1234"],
            &["--no-input-ipc-server"],
            &[r"--INPUT-IPC-SERVER=\\.\pipe\Evil"],
            &[r"--config-file=C:\evil\mpv.conf"],
            &["--config=yes"],
            &[r"--include=C:\evil\mpv.conf"],
            &[r"--script=C:\evil\evil.lua"],
            &["--script-opts=evil=1"],
            &[r"--input-conf=C:\evil\input.conf"],
            &["--use-filedir-conf"],
            &["--"],
            &["not-an-option"],
            &[""],
        ];
        for args in rejected {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            assert!(
                build_start_args(Some(args.clone()), "bd://menu").is_err(),
                "应拒绝 extra_args {args:?}"
            );
        }

        let allowed: &[&[&str]] = &[
            &["--disc-menu=yes", "--bluray-device=F:"],
            &["--vo=null", "--audio=no", "--video=no"],
            &["--no-config"],
            &["--start=90"],
        ];
        for args in allowed {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            assert!(
                build_start_args(Some(args.clone()), "bd://menu").is_ok(),
                "应允许 extra_args {args:?}"
            );
        }
    }

    #[test]
    fn start_args_append_url_after_double_dash_separator() {
        // 回归 R20 Blocking 3 ③：`-` 开头的输入不得被 mpv 解析成 CLI 选项。
        let args =
            build_start_args(Some(vec!["--vo=null".to_string()]), "-strange-input.mkv").unwrap();
        assert_eq!(args, vec!["--vo=null", "--", "-strange-input.mkv"]);
        // 空 url：只启动 idle 播放器，不追加位置参数。
        assert_eq!(build_start_args(None, "").unwrap(), Vec::<String>::new());
        assert!(build_start_args(None, "bd://menu").is_ok());
    }

    #[test]
    fn start_env_is_whitelisted_and_normalized() {
        let mut env = HashMap::new();
        env.insert("java_home".to_string(), r"C:\JRE8".to_string());
        env.insert("AACS_NO_CACHE".to_string(), "1".to_string());
        let filtered = validate_start_env(Some(env)).expect("whitelisted env");
        assert_eq!(
            filtered.get("JAVA_HOME").map(String::as_str),
            Some(r"C:\JRE8")
        );
        assert_eq!(filtered.get("AACS_NO_CACHE").map(String::as_str), Some("1"));

        for (key, value) in [
            ("PATH", r"C:\evil"),
            ("MPV_HOME", "x"),
            ("LD_PRELOAD", "evil.dll"),
        ] {
            let mut env = HashMap::new();
            env.insert(key.to_string(), value.to_string());
            assert!(
                validate_start_env(Some(env)).is_err(),
                "应拒绝 env 键 {key}"
            );
        }

        // 大小写不同的重复键拒绝（避免 Windows 大小写不敏感环境块行为不确定）。
        let mut duplicate = HashMap::new();
        duplicate.insert("JAVA_HOME".to_string(), "a".to_string());
        duplicate.insert("java_home".to_string(), "b".to_string());
        assert!(validate_start_env(Some(duplicate)).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn strip_verbatim_prefix_converts_plain_windows_paths() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\deps\mpv\0.42.0\mpv.exe")),
            PathBuf::from(r"C:\deps\mpv\0.42.0\mpv.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\mpv.exe")),
            PathBuf::from(r"\\server\share\mpv.exe")
        );
        // 卷 GUID / 超长路径必须保留 verbatim 前缀（普通路径无法表达）。
        let volume = PathBuf::from(r"\\?\Volume{11111111-2222-3333-4444-555555555555}\mpv.exe");
        assert_eq!(strip_verbatim_prefix(volume.clone()), volume);
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(&long)),
            PathBuf::from(&long)
        );
        // 非 verbatim 路径原样返回。
        let plain = PathBuf::from(r"C:\deps\mpv\mpv.exe");
        assert_eq!(strip_verbatim_prefix(plain.clone()), plain);
    }

    #[test]
    fn resolve_mpv_exe_allows_deps_layout_and_rejects_arbitrary_paths() {
        let root = TempDir::new("mpv-exe");
        let deps_exe = root.write("local/Blushift/deps/mpv/0.42.0/mpv.exe", b"stub");
        let env = deps::env::ProbeEnv::for_test(root.path());
        let expected =
            strip_verbatim_prefix(deps_exe.canonicalize().expect("canonicalize deps exe"));

        // 显式传入依赖目录内的 mpv.exe：允许，且返回普通盘符路径（不带 `\\?\` 前缀）。
        let resolved = resolve_mpv_exe(deps_exe.to_str().expect("utf-8 path"), &env)
            .expect("deps layout should be allowed");
        assert_eq!(resolved, expected);
        assert!(resolved.is_file(), "返回路径必须可直接启动");
        #[cfg(windows)]
        assert!(
            !resolved.to_string_lossy().starts_with(r"\\?\"),
            "不得返回 verbatim 路径: {}",
            resolved.display()
        );

        // 空串：由依赖探测自动定位到同一路径（普通路径）。
        let located = resolve_mpv_exe("", &env).expect("locate from deps");
        assert_eq!(located, expected);

        // 显式传入 canonical（verbatim）路径同样返回普通路径。
        #[cfg(windows)]
        {
            let verbatim = deps_exe
                .canonicalize()
                .expect("canonicalize")
                .display()
                .to_string();
            let resolved = resolve_mpv_exe(&verbatim, &env).expect("verbatim input allowed");
            assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
        }

        // 任意路径 / 非 mpv.exe 文件：拒绝。
        let outside = root.write("outside/evil/mpv.exe", b"stub");
        assert!(resolve_mpv_exe(outside.to_str().expect("utf-8"), &env).is_err());
        let not_mpv = root.write("local/Blushift/deps/mpv/0.42.0/evil.exe", b"stub");
        assert!(resolve_mpv_exe(not_mpv.to_str().expect("utf-8"), &env).is_err());
        assert!(
            resolve_mpv_exe(
                "",
                &deps::env::ProbeEnv::for_test(root.path().join("empty").as_path())
            )
            .is_err()
        );
    }

    #[test]
    fn resolve_mpv_exe_allows_explicit_dev_hint() {
        let root = TempDir::new("dev-hint");
        let hint = root.write(".scratch/mpv-full/mpv.exe", b"stub");
        let mut env = deps::env::ProbeEnv::for_test(root.path());
        env.dev_mpv_hint = Some(hint.clone());
        let resolved = resolve_mpv_exe(hint.to_str().expect("utf-8"), &env)
            .expect("dev hint should be allowed");
        assert_eq!(
            resolved,
            strip_verbatim_prefix(hint.canonicalize().expect("canonicalize"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_mpv_exe_rejects_symlinked_mpv_exe_pointing_to_other_program() {
        // R27 Major 4：先 canonicalize 再校验文件名——白名单目录内名为 mpv.exe 的符号链接
        // 若指向其它 exe，必须按真实目标名拒绝（旧实现先查链接名会绕过）。
        let root = TempDir::new("mpv-symlink");
        let deps_dir = "local/Blushift/deps/mpv/0.42.0";
        let target = root.write(&format!("{deps_dir}/evil.exe"), b"stub");
        let link = root.path().join(deps_dir).join("mpv.exe");
        match std::os::windows::fs::symlink_file(&target, &link) {
            Ok(()) => {}
            Err(err) => {
                // 创建符号链接需要 SeCreateSymbolicLinkPrivilege（管理员/开发者模式）；
                // 无权限时跳过（不把环境限制误报为测试失败）。
                eprintln!("[skip] 无法创建符号链接（{err}）；需要管理员或开发者模式");
                return;
            }
        }
        let env = deps::env::ProbeEnv::for_test(root.path());
        let error = resolve_mpv_exe(link.to_str().expect("utf-8 link"), &env)
            .expect_err("指向 evil.exe 的 mpv.exe 符号链接必须被拒绝");
        assert!(
            error.contains("mpv.exe") || error.contains("必须指向"),
            "错误应指向文件名校验: {error}"
        );
    }

    #[test]
    fn playback_event_serializes_with_kind_and_camel_case() {
        let event = PlaybackEvent::EndFile {
            reason: "eof".to_string(),
            playlist_entry_id: Some(3),
            file_error: None,
            pid: 42,
        };
        let value = serde_json::to_value(&event).expect("serialize end-file");
        assert_eq!(value["kind"], "endFile");
        assert_eq!(value["reason"], "eof");
        assert_eq!(value["playlistEntryId"], 3);
        assert_eq!(value["pid"], 42);

        let menu = PlaybackEvent::DiscMenuActive {
            active: None,
            pid: 7,
        };
        let value = serde_json::to_value(&menu).expect("serialize disc-menu-active");
        assert_eq!(value["kind"], "discMenuActive");
        assert!(value["active"].is_null(), "无盘时应为 null 语义");
    }

    #[test]
    fn player_event_name_is_forwarder_compatible() {
        assert!(PLAYER_EVENT.len() <= 64);
        assert!(
            PLAYER_EVENT
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '/' | ':' | '_'))
        );
    }

    #[test]
    fn disc_menu_flag_parses_mpv_shapes() {
        assert_eq!(flag_value(&serde_json::json!(true)), Some(true));
        assert_eq!(flag_value(&serde_json::json!(false)), Some(false));
        assert_eq!(flag_value(&serde_json::json!("yes")), Some(true));
        assert_eq!(flag_value(&serde_json::json!("no")), Some(false));
        assert_eq!(flag_value(&serde_json::json!(1)), Some(true));
        assert_eq!(flag_value(&serde_json::Value::Null), None);
        assert_eq!(flag_value(&serde_json::json!({"x": 1})), None);
    }

    #[test]
    #[ignore = "需要本机 mpv.exe（开发期 .scratch/mpv-full，--idle 无盘、--vo=null 无窗口）；用 --ignored 运行"]
    fn real_mpv_session_lifecycle_and_event_pump() {
        // 与 mpv/integration_tests.rs 一致的查找/跳过约定：无 mpv 的开发机直接 skip。
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")); // app/src-tauri
        let Some(workspace) = manifest.parent().and_then(Path::parent) else {
            eprintln!("[skip] 无法定位仓库根目录");
            return;
        };
        if !workspace
            .join(".scratch")
            .join("mpv-full")
            .join("mpv.exe")
            .is_file()
        {
            eprintln!("[skip] 未找到 .scratch/mpv-full/mpv.exe（或依赖探测可用的 mpv）");
            return;
        }

        // 端到端验证（真实 mpv，无光驱/无窗口）：start 缓存版本 → status 不发 IPC 仍健康 →
        // 事件线程推送 disc-menu-active 首帧 → stop 不挂住 → on_exit 推送 exit code。
        let state = PlayerState::default();
        let sink = Arc::new(RecordingEventSink::default());
        let headless: Vec<String> = ["--vo=null", "--audio=no", "--video=no"]
            .iter()
            .map(|arg| (*arg).to_string())
            .collect();

        let status = state
            .start(sink.clone(), "", "", Some(headless), None)
            .expect("start real mpv (idle, headless)");
        assert!(status.running, "mpv should be running");
        assert!(status.pid.is_some());
        assert!(
            status.version.as_deref().unwrap_or("").contains("mpv"),
            "version should be cached at start: {:?}",
            status.version
        );
        assert!(status.exit_code.is_none());

        // 事件线程已启动且不影响会话健康（无盘时 disc-menu-active 首帧为 null）。
        std::thread::sleep(Duration::from_millis(300));
        let status = state.status();
        assert!(status.running, "session should stay healthy");
        assert!(
            sink.snapshot()
                .iter()
                .any(|event| matches!(event, PlaybackEvent::DiscMenuActive { .. })),
            "disc-menu-active event should be forwarded: {:?}",
            sink.snapshot()
        );

        // stop：先停事件线程再 quit；不应被自身事件线程/旧会话等待卡住。
        let started = std::time::Instant::now();
        state.stop().expect("stop real mpv");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "stop took {:?}",
            started.elapsed()
        );
        assert!(state.stop().is_ok(), "stop must stay idempotent");
        let status = state.status();
        assert!(!status.running);
        assert!(!status.connected);

        // on_exit 在退出监控线程异步触发：有界等待 exit 事件并校验正常退出码。
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut exit_code = None;
        while std::time::Instant::now() < deadline {
            if let Some(event) = sink
                .snapshot()
                .into_iter()
                .find(|event| matches!(event, PlaybackEvent::Exit { .. }))
            {
                if let PlaybackEvent::Exit { code, .. } = event {
                    exit_code = Some(code);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            exit_code,
            Some(Some(0)),
            "normal quit should forward exit code 0"
        );
    }

    // ─── R82：自定义 mpv / 自定义配置目录 ──────────────────────────────────

    use crate::deps::smoke::{CommandOutput, CommandRunner};
    use crate::deps::test_support::{MACHINE_X64, fake_pe};

    /// 记录调用参数的 Mock 版本命令执行器（**绝不执行真实 mpv**）。
    struct MockMpvRunner {
        output: Result<CommandOutput, String>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl MockMpvRunner {
        fn ok(stdout: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                }),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            lock(&self.calls).clone()
        }
    }

    impl CommandRunner for MockMpvRunner {
        fn run_version(
            &self,
            _exe: &Path,
            args: &[&str],
            _timeout: Duration,
        ) -> std::io::Result<CommandOutput> {
            lock(&self.calls).push(args.iter().map(|arg| arg.to_string()).collect());
            self.output.clone().map_err(std::io::Error::other)
        }
    }

    /// 构造 `mpv --version` 的模拟输出；`full_build=false` 时故意不含 libbluray。
    fn mpv_version_text(full_build: bool) -> String {
        if full_build {
            "mpv 0.42.0 Copyright © 2000-2025 mpv/MPlayer/mplayer2 projects\n\
             libbluray 1.5.1\nFFmpeg version: n7.1.1\n"
                .to_string()
        } else {
            "mpv 0.42.0 Copyright © 2000-2025 mpv/MPlayer/mplayer2 projects\n\
             FFmpeg version: n7.1.1\n"
                .to_string()
        }
    }

    /// 在临时环境里写一套「随包 mpv」依赖布局，返回 `(env, mpv.exe 路径)`。
    fn write_bundled_mpv(root: &TempDir) -> (deps::env::ProbeEnv, PathBuf) {
        let exe = root.write(
            "local/Blushift/deps/mpv/0.42.0/mpv.exe",
            &fake_pe(MACHINE_X64),
        );
        for jar in ["libbluray-j2se-1.5.1.jar", "libbluray-awt-j2se-1.5.1.jar"] {
            root.write(&format!("local/Blushift/deps/mpv/0.42.0/{jar}"), b"jar");
        }
        (deps::env::ProbeEnv::for_test(root.path()), exe)
    }

    /// 写一套「自定义 mpv full 包」目录，返回 `mpv.exe` 路径（在依赖目录之外，模拟用户自装）。
    fn write_custom_mpv(root: &TempDir) -> PathBuf {
        let exe = root.write("custom-mpv/mpv.exe", &fake_pe(MACHINE_X64));
        for jar in ["libbluray-j2se-1.5.1.jar", "libbluray-awt-j2se-1.5.1.jar"] {
            root.write(&format!("custom-mpv/{jar}"), b"jar");
        }
        exe
    }

    fn canonical_plain(path: &Path) -> PathBuf {
        strip_verbatim_prefix(path.canonicalize().expect("canonicalize"))
    }

    #[test]
    fn custom_extra_args_allow_general_options_but_reject_dangerous() {
        for allowed in [
            vec!["--vo=gpu-next".to_string(), "--hwdec=auto-safe".to_string()],
            vec!["--profile=fast".to_string(), "--no-audio".to_string()],
            vec!["--alang=eng".to_string()],
        ] {
            assert!(
                validate_custom_mpv_extra_args(&allowed).is_ok(),
                "应允许一般播放参数: {allowed:?}"
            );
        }
        for rejected in [
            r"--input-ipc-server=\\.\pipe\evil",
            "--config=yes",
            "--no-config",
            r"--script=C:\evil.lua",
            r"--log-file=C:\evil.log",
            "--bluray-device=F:",
            "--dvd-device=F:",
            "--",
            "positional",
            "",
            "--vo=\u{0}null",
        ] {
            assert!(
                validate_custom_mpv_extra_args(&[rejected.to_string()]).is_err(),
                "应拒绝危险/非法参数: {rejected:?}"
            );
        }
        // 数量上限（超过 MAX_EXTRA_ARGS 立即拒绝）。
        let too_many: Vec<String> = (0..=deps::mpv_custom::MAX_EXTRA_ARGS)
            .map(|_| "--vo=null".to_string())
            .collect();
        assert!(validate_custom_mpv_extra_args(&too_many).is_err());
    }

    #[test]
    fn custom_disabled_uses_bundled_without_running_smoke() {
        let root = TempDir::new("player-r82-disabled");
        let (env, bundled) = write_bundled_mpv(&root);
        let runner = MockMpvRunner::ok(&mpv_version_text(true));
        let launch = resolve_playback_launch_with(
            "",
            &env,
            &deps::mpv_custom::MpvCustomSettings::default(),
            &runner,
        )
        .expect("解析随包 mpv");
        assert_eq!(launch.source, LaunchSource::Bundled);
        assert_eq!(launch.verified, None);
        assert!(launch.fallback_warning.is_none());
        assert!(launch.config_dir.is_none());
        assert_eq!(launch.exe, canonical_plain(&bundled));
        assert!(
            runner.calls().is_empty(),
            "未启用自定义 mpv 时不得执行任何 mpv 冒烟命令"
        );
    }

    #[test]
    fn custom_mpv_is_used_only_after_smoke_passes() {
        let root = TempDir::new("player-r82-custom");
        let (env, bundled) = write_bundled_mpv(&root);
        let custom_exe = write_custom_mpv(&root);
        let config_dir = root.mkdir("custom-config");
        let runner = MockMpvRunner::ok(&mpv_version_text(true));
        let settings = deps::mpv_custom::MpvCustomSettings {
            use_custom_mpv: true,
            mpv_path: custom_exe.display().to_string(),
            mpv_config_dir: config_dir.display().to_string(),
            mpv_extra_args: vec!["--vo=gpu-next".to_string()],
        };
        // 即使前端显式传了随包 mpv 路径，启用自定义后也必须使用自定义 mpv。
        let launch =
            resolve_playback_launch_with(&bundled.display().to_string(), &env, &settings, &runner)
                .expect("解析自定义 mpv");
        assert_eq!(launch.source, LaunchSource::Custom);
        assert_eq!(launch.verified, Some(true));
        assert_eq!(launch.exe, custom_exe);
        assert_eq!(launch.custom_version.as_deref(), Some("0.42.0"));
        assert_eq!(launch.config_dir, Some(config_dir.clone()));
        assert!(launch.config_warning.is_none());
        assert!(launch.fallback_warning.is_none());
        // 冒烟只执行一次 `--no-config --version`。
        assert_eq!(
            runner.calls(),
            vec![vec!["--no-config".to_string(), "--version".to_string()]]
        );
        // 配置目录参数在前（配置文件先加载），自定义附加参数随后，请求级参数在最后。
        let request =
            build_start_args(Some(vec!["--vo=null".to_string()]), "bd://menu").expect("请求参数");
        let args = compose_start_args(&launch, request);
        assert_eq!(
            args,
            vec![
                "--config=yes".to_string(),
                format!("--config-dir={}", config_dir.display()),
                "--vo=gpu-next".to_string(),
                "--vo=null".to_string(),
                "--".to_string(),
                "bd://menu".to_string(),
            ]
        );
        // 关键参数（IPC 管道等）不在自定义附加参数中；状态诊断带来源/版本。
        assert!(!args.iter().any(|arg| arg.contains("input-ipc-server")));
        assert_eq!(launch.info().mpv_source, "custom");
        assert_eq!(launch.info().mpv_verified, Some(true));
    }

    #[test]
    fn custom_mpv_smoke_warnings_are_exposed_but_still_verified() {
        let root = TempDir::new("player-r82-warnings");
        let (env, _bundled) = write_bundled_mpv(&root);
        let custom_exe = write_custom_mpv(&root);
        // 版本高于固定验证版本：冒烟通过（仅警告），仍启用自定义 mpv，但诊断带警告。
        let runner = MockMpvRunner::ok("mpv 0.43.0\nlibbluray 1.5.1\n");
        let settings = deps::mpv_custom::MpvCustomSettings {
            use_custom_mpv: true,
            mpv_path: custom_exe.display().to_string(),
            ..deps::mpv_custom::MpvCustomSettings::default()
        };
        let launch =
            resolve_playback_launch_with("", &env, &settings, &runner).expect("版本漂移不应回退");
        assert_eq!(launch.source, LaunchSource::Custom);
        assert_eq!(launch.verified, Some(true));
        assert_eq!(launch.custom_version.as_deref(), Some("0.43.0"));
        let warning = launch.fallback_warning.as_deref().unwrap_or("");
        assert!(
            warning.contains("冒烟警告") && warning.contains("0.42.0"),
            "{warning}"
        );
    }

    #[test]
    fn custom_mpv_smoke_failure_falls_back_to_bundled_with_warning() {
        let root = TempDir::new("player-r82-fallback");
        let (env, bundled) = write_bundled_mpv(&root);
        // 自定义目录只有 mpv.exe、无 jar/DLL；--version 也不暴露 libbluray → 非 full 构建。
        let custom_exe = root.write("custom-mpv/mpv.exe", &fake_pe(MACHINE_X64));
        let runner = MockMpvRunner::ok(&mpv_version_text(false));
        let settings = deps::mpv_custom::MpvCustomSettings {
            use_custom_mpv: true,
            mpv_path: custom_exe.display().to_string(),
            ..deps::mpv_custom::MpvCustomSettings::default()
        };
        let launch =
            resolve_playback_launch_with("", &env, &settings, &runner).expect("应回退随包 mpv");
        assert_eq!(launch.source, LaunchSource::Bundled);
        assert_eq!(launch.verified, Some(false));
        assert_eq!(launch.exe, canonical_plain(&bundled));
        assert_eq!(runner.calls().len(), 1, "冒烟应执行一次");
        let warning = launch.fallback_warning.clone().expect("必须有回退警告");
        assert!(warning.contains("full 构建"), "{warning}");
        assert!(warning.contains("已回退随包"), "{warning}");
        // 随包路径不应用自定义附加参数（最大化兜底成功率）。
        assert!(launch.extra_args.is_empty());
        // 状态诊断透出「已回退」原因，UI 可复制。
        let mut status = PlayerStatus::stopped();
        launch.info().apply_to(&mut status);
        assert_eq!(status.mpv_source.as_deref(), Some("bundled"));
        assert_eq!(status.mpv_verified, Some(false));
        assert!(
            status
                .mpv_fallback_warning
                .as_deref()
                .unwrap_or("")
                .contains("full 构建")
        );
    }

    #[test]
    fn invalid_custom_extra_args_fall_back_without_running_smoke() {
        let root = TempDir::new("player-r82-invalid-args");
        let (env, bundled) = write_bundled_mpv(&root);
        let custom_exe = write_custom_mpv(&root);
        let runner = MockMpvRunner::ok(&mpv_version_text(true));
        let settings = deps::mpv_custom::MpvCustomSettings {
            use_custom_mpv: true,
            mpv_path: custom_exe.display().to_string(),
            // 危险参数：等价劫持本模块生成的 IPC 管道 → 整体回退随包，绝不进入命令行。
            mpv_extra_args: vec![
                r"--input-ipc-server=\\.\pipe\evil".to_string(),
                "--vo=null".to_string(),
            ],
            ..deps::mpv_custom::MpvCustomSettings::default()
        };
        let launch =
            resolve_playback_launch_with("", &env, &settings, &runner).expect("应回退随包 mpv");
        assert_eq!(launch.source, LaunchSource::Bundled);
        assert_eq!(launch.verified, Some(false));
        assert_eq!(launch.exe, canonical_plain(&bundled));
        assert!(launch.extra_args.is_empty());
        let warning = launch.fallback_warning.as_deref().unwrap_or("");
        assert!(warning.contains("mpvExtraArgs"), "{warning}");
        assert!(runner.calls().is_empty(), "设置非法时不应执行冒烟");
        let args = compose_start_args(&launch, Vec::new());
        assert!(!args.iter().any(|arg| arg.contains("input-ipc-server")));
    }

    #[test]
    fn missing_config_dir_only_warns_and_keeps_default_args() {
        let root = TempDir::new("player-r82-config");
        let (env, bundled) = write_bundled_mpv(&root);
        let runner = MockMpvRunner::ok(&mpv_version_text(true));
        let missing = root.path().join("no-such-config");
        let settings = deps::mpv_custom::MpvCustomSettings {
            mpv_config_dir: missing.display().to_string(),
            ..deps::mpv_custom::MpvCustomSettings::default()
        };
        let launch = resolve_playback_launch_with("", &env, &settings, &runner)
            .expect("配置目录缺失不应阻断启动");
        assert_eq!(launch.source, LaunchSource::Bundled);
        assert_eq!(launch.exe, canonical_plain(&bundled));
        assert!(
            launch.config_dir.is_none(),
            "目录不存在时不得传 --config-dir"
        );
        let warning = launch.config_warning.as_deref().unwrap_or("");
        assert!(warning.contains("不存在"), "{warning}");
        // 回退后不追加任何配置参数（保持 `base_args` 的 `--config=no` 默认行为）。
        assert!(compose_start_args(&launch, Vec::new()).is_empty());
    }

    #[test]
    fn player_status_serializes_r82_launch_fields_as_camel_case() {
        let mut status = PlayerStatus::stopped();
        LaunchInfo {
            mpv_exe: r"C:\Tools\mpv-full\mpv.exe".to_string(),
            mpv_source: "custom".to_string(),
            mpv_verified: Some(true),
            mpv_config_dir: Some(r"C:\Tools\mpv-full\config".to_string()),
            mpv_fallback_warning: None,
        }
        .apply_to(&mut status);
        let value = serde_json::to_value(&status).expect("序列化状态");
        assert_eq!(value["mpvExe"], r"C:\Tools\mpv-full\mpv.exe");
        assert_eq!(value["mpvSource"], "custom");
        assert_eq!(value["mpvVerified"], true);
        assert_eq!(value["mpvConfigDir"], r"C:\Tools\mpv-full\config");
        assert!(value["mpvFallbackWarning"].is_null());
    }

    #[test]
    fn launch_args_keep_critical_parameters_after_config_dir() {
        // 「命令行优先于配置」回归：配置目录参数必须出现在请求级参数（含 `--`/url）之前，
        // 这样 mpv 先加载配置文件、再用命令行覆盖；关键参数由 base_args（IPC 管道等）
        // 和请求级白名单参数保证，配置无法覆盖。
        let root = TempDir::new("player-r82-order");
        let config_dir = root.mkdir("config");
        let launch = ResolvedLaunch {
            exe: PathBuf::from(r"C:\deps\mpv\0.42.0\mpv.exe"),
            source: LaunchSource::Bundled,
            verified: None,
            config_dir: Some(config_dir.clone()),
            config_warning: None,
            extra_args: Vec::new(),
            fallback_warning: None,
            custom_version: None,
        };
        let request = build_start_args(
            Some(vec![
                "--disc-menu=yes".to_string(),
                r"--bluray-device=F:".to_string(),
            ]),
            "bd://menu",
        )
        .expect("请求参数");
        let args = compose_start_args(&launch, request);
        assert_eq!(
            args,
            vec![
                "--config=yes".to_string(),
                format!("--config-dir={}", config_dir.display()),
                "--disc-menu=yes".to_string(),
                r"--bluray-device=F:".to_string(),
                "--".to_string(),
                "bd://menu".to_string(),
            ]
        );
        // 请求级参数（含设备租约参数）位于 `--` 之前、最后覆盖；url 永远在最后。
        assert_eq!(args.last().map(String::as_str), Some("bd://menu"));
    }

    #[test]
    fn osc_visibility_distinguishes_menu_loading_from_playback() {
        let mut seen = false;
        assert_eq!(
            osc_visibility_after_menu_event(false, &mut seen),
            None,
            "?? false ????????????"
        );
        assert_eq!(
            osc_visibility_after_menu_event(true, &mut seen),
            Some(false),
            "????????"
        );
        assert_eq!(
            osc_visibility_after_menu_event(false, &mut seen),
            Some(true),
            "?????? false ????/????????"
        );
        assert_eq!(
            osc_visibility_after_menu_event(true, &mut seen),
            Some(false),
            "??????????"
        );
    }
}

/// Linux 专属：物理光驱槽位 → `/dev/srN` 的设备参数映射（纯函数，不启动 mpv/不访问设备）。
#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn linux_drive_values_map_slots_to_device_nodes() {
        assert_eq!(drive_letter_from_path("/dev/sr0"), Some('0'));
        assert_eq!(drive_letter_from_path("/dev/sr10"), Some('a'));
        assert_eq!(drive_letter_from_path("sr0"), Some('0'));
        assert_eq!(drive_letter_from_path("a"), Some('a'));
        assert_eq!(drive_letter_from_path("/dev/sr0/BDMV/index.bdmv"), None);
        assert_eq!(
            linux_device_path_for_value("0").as_deref(),
            Some("/dev/sr0")
        );
        assert_eq!(
            linux_device_path_for_value("/dev/sr10").as_deref(),
            Some("/dev/sr10")
        );
    }

    #[test]
    fn linux_build_args_rewrite_device_slots_to_dev_nodes() {
        let args = build_start_args(
            Some(vec![
                "--disc-menu=yes".to_string(),
                "--bluray-device=0".to_string(),
            ]),
            "bd://menu",
        )
        .expect("Linux 槽位设备参数应通过白名单");
        assert!(
            args.contains(&"--bluray-device=/dev/sr0".to_string()),
            "{args:?}"
        );

        // URL 协议未显式给设备时，按协议补 `/dev/srN`（插在 `--` 之前）。
        let args = add_linux_physical_device_arg(
            vec![
                "--no-osc".to_string(),
                "--".to_string(),
                "cdda://".to_string(),
            ],
            Some('a'),
            "cdda://",
        );
        assert_eq!(
            args,
            vec![
                "--no-osc".to_string(),
                "--cdrom-device=/dev/sr10".to_string(),
                "--".to_string(),
                "cdda://".to_string()
            ]
        );
    }
}
