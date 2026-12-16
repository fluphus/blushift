//! Unified long-running headless + WebUI server (`serve` / `daemon` / desktop `--headless`).
//!
//! 三种入口共用同一实现（零 GUI/GTK/WebKit 依赖）：
//! - `blushift --headless`（以及 Linux 无 `DISPLAY`/`WAYLAND_DISPLAY` 时的自动 headless）；
//! - `blushift-linux-headless serve` / `blushift-linux-headless daemon`；
//! - `blushift-cli serve` / `blushift-cli daemon`。
//!
//! 行为契约（与既有 `blushift-linux-headless daemon` 保持一致并统一扩展 WebUI）：
//! - `--config PATH`（或 `BLUSHIFT_HEADLESS_CONFIG`）使用与桌面/WebUI 完全相同的
//!   Headless V2 配置解析器与 legacy 迁移；显式路径缺失/不可读/JSON 非法 → 退出码 3；
//! - `--once` 扫描一次并立即登记可执行任务，等待全部任务收尾。任务失败或取消时非零退出。
//!   `--dry-run` 或 `enabled=false` 时只读探测和报告。
//! - `--dry-run` 禁止自动抓取和自动更新，WebUI 只开放查询并拒绝写请求；
//! - `--json` 时 stdout 始终是一个 JSON 文档（日志写 stderr）；
//! - SIGINT/SIGTERM（Windows 控制台 Ctrl+C/Ctrl+Break/关闭）→ 优雅退出。
//!
//! WebUI 默认开启（`serve` 与长期运行的 `daemon`）：监听地址/token 存储位置会在启动时
//! 打印，方便 NAS/无头用户立刻用浏览器打开面板。`--once` 不启动 WebUI。

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use blushift_core::cli::{CliOutcome, EXIT_OPERATION_FAILED};

use crate::deps::env::ProbeEnv;
use crate::headless_daemon::config;
use crate::headless_daemon::controller::{
    ONCE_WEBHOOK_WAIT, ScanReport, StartupDecision, run_once_scan,
};
use crate::headless_daemon::{self, HeadlessDaemonState, HeadlessSnapshot, OnceProgress};
use crate::logging;
use crate::runtime::EngineRuntime;
use crate::webui::BindMode;

/// 配置/来源错误（与 `blushift-linux-headless daemon` 一致）。
pub const EXIT_CONFIG_ERROR: i32 = 3;
/// 设备枚举/WebUI 绑定等运行前错误。
pub const EXIT_RUNTIME_ERROR: i32 = 3;
/// 用法错误。
pub const EXIT_USAGE: i32 = blushift_core::cli::EXIT_USAGE;
/// 正常退出（含「已有实例」）。
pub const EXIT_OK: i32 = 0;

/// WebUI 允许的最小端口（1024 以下为系统保留/需管理员）。
const MIN_WEBUI_PORT: u16 = 1024;
/// WebUI 允许的最大端口。
const MAX_WEBUI_PORT: u16 = 65535;

/// `--max-cycles` 的硬上限（P1-4）。
///
/// 上限存在的意义：`--max-cycles` 会按 1s 周期长期占用进程/单实例锁；没有上限时
/// `4294967295` 之类的输入会让运维误以为“很快结束”，实际相当于永久驻留。10000 个
/// 周期 ≈ 2.8 小时，足以覆盖正常验收/排障窗口；更大的批量任务应使用长期 daemon。
pub const MAX_CYCLES_LIMIT: u32 = 10_000;

/// 真实 `--max-cycles` 时每个轮询周期的时长（期间每 150ms 检查退出信号）。
const BOUNDED_CYCLE_INTERVAL: Duration = Duration::from_secs(1);
/// 有界轮询周期内检查 `STOP_REQUESTED` 的粒度。
const BOUNDED_STOP_CHECK: Duration = Duration::from_millis(150);
/// `--max-cycles --dry-run` 的只读周期间隔：必须足够短，CI/测试不能睡分钟。
const DRY_RUN_CYCLE_INTERVAL: Duration = Duration::from_millis(50);

/// 单次扫描/长期运行共用的进程退出信号。
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 是否已收到 SIGINT/SIGTERM（或 Windows 控制台控制事件）。
pub fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::SeqCst)
}

/// 安装跨平台退出信号处理器（幂等；零外部 crate）。
///
/// - Unix：`signal(SIGINT=2)` / `signal(SIGTERM=15)`；
/// - Windows：`SetConsoleCtrlHandler`（Ctrl+C / Ctrl+Break / 关闭控制台）。
pub fn install_signal_handlers() {
    #[cfg(unix)]
    {
        extern "C" fn handle_stop_signal(_signal: i32) {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
        }
        #[link(name = "c")]
        unsafe extern "C" {
            fn signal(signal: i32, handler: usize) -> usize;
        }
        const SIGINT: i32 = 2;
        const SIGTERM: i32 = 15;
        let handler = (handle_stop_signal as extern "C" fn(i32)) as usize;
        // SAFETY: `handle_stop_signal` 是符合 C ABI 的信号处理器；只写一个 AtomicBool
        // （异步信号安全）。忽略返回值（SIG_ERR 时仍会保留默认行为）。
        unsafe {
            let _ = signal(SIGINT, handler);
            let _ = signal(SIGTERM, handler);
        }
    }
    #[cfg(windows)]
    {
        unsafe extern "system" fn handle_ctrl_event(_ctrl_type: u32) -> i32 {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            1 // TRUE：事件已处理（不执行默认的立即终止）
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        // SAFETY: 处理器只写 AtomicBool；SetConsoleCtrlHandler 允许注册进程级处理器。
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(handle_ctrl_event), 1);
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        // 其它平台：没有可用信号；CLI 仍可被 Ctrl+C 以默认方式终止。
    }
}

/// 入口形态：`serve` = WebUI 常开 + 可选 daemon；`daemon` = daemon + 默认 WebUI。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeadlessEntryMode {
    /// `serve` / 桌面 `--headless`。
    #[default]
    Serve,
    /// `daemon`。
    Daemon,
}

impl HeadlessEntryMode {
    /// 稳定命令名（JSON `command` / 帮助文本）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serve => "serve",
            Self::Daemon => "daemon",
        }
    }

    /// 是否是 daemon 入口（决定 `--no-daemon` 是否合法）。
    pub fn is_daemon(self) -> bool {
        matches!(self, Self::Daemon)
    }
}

/// 统一 long-running headless + WebUI 选项。
#[derive(Debug, Clone, Default)]
pub struct HeadlessRunOptions {
    /// `serve`（WebUI 常开 + 可选 daemon）或 `daemon`。
    pub mode: HeadlessEntryMode,
    /// `--config PATH` 显式配置文件（优先于 `BLUSHIFT_HEADLESS_CONFIG`）。
    pub config_path: Option<PathBuf>,
    /// `--bind local|lan|public` 覆盖 `webui-settings.json` 的绑定模式。
    pub bind_override: Option<BindMode>,
    /// `--port N` 覆盖监听端口（1024..=65535）。
    pub port_override: Option<u16>,
    /// `--web-dir DIR` 使用外部 Web 前端目录（默认内嵌资源）。
    pub web_dir_override: Option<PathBuf>,
    /// 是否启动 WebUI（`serve`/长期 `daemon` 默认 true；`--no-webui`/`--once` 为 false）。
    pub enable_webui: bool,
    /// 是否启用 Headless V2 自动抓取（`serve --no-daemon` 为 false）。
    pub enable_daemon: bool,
    /// `--once`：单次扫描/决策报告后退出。
    pub once: bool,
    /// `--max-cycles N`：只运行 N 个轮询周期后优雅退出（`--once` 优先，按 1 个周期）。
    pub max_cycles: Option<u32>,
    /// `--dry-run`：只读检查，禁用自动任务和 WebUI 写请求。
    pub dry_run: bool,
    /// `--json`：stdout 只输出一个 JSON 文档。
    pub json: bool,
    /// `--log-file PATH` 额外写日志文件。
    pub log_file: Option<PathBuf>,
    /// `--verbose` 输出调试日志。
    pub verbose: bool,
    /// 展示用程序名（帮助/错误）。
    pub program_name: String,
}

impl HeadlessRunOptions {
    /// 指定入口的默认选项（WebUI + daemon 默认开启）。
    fn for_mode(mode: HeadlessEntryMode, program_name: impl Into<String>) -> Self {
        Self {
            mode,
            program_name: program_name.into(),
            enable_webui: true,
            enable_daemon: true,
            ..Self::default()
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 参数解析
// ─────────────────────────────────────────────────────────────────────────────

/// 入口扫描与运行参数解析共用取值规则。以选项名作为路径时可用 `--flag=value`。
fn entry_takes_value(token: &str) -> bool {
    matches!(
        token,
        "--config" | "--log-file" | "--web-dir" | "--port" | "--bind" | "--max-cycles"
    )
}

fn entry_tokens(args: &[String]) -> impl Iterator<Item = (usize, &str, Option<&str>)> {
    let mut args = args.iter().enumerate().peekable();
    std::iter::from_fn(move || {
        let (index, token) = args.next()?;
        let value = match token.as_str() {
            flag if entry_takes_value(flag) => args
                .next_if(|(_, next)| {
                    !next.starts_with("--") && !matches!(next.as_str(), "-h" | "-V")
                })
                .map(|(_, value)| value.as_str()),
            _ => None,
        };
        Some((index, token.as_str(), value))
    })
}

#[derive(Clone, Copy)]
pub(crate) enum InfoRequest {
    Help,
    Version,
    IncompleteOptions,
}

#[derive(Default)]
pub(crate) struct EntryArgs {
    pub(crate) info: Option<InfoRequest>,
    headless: Option<(usize, HeadlessEntryMode)>,
    force_gui: bool,
    json: bool,
}

impl EntryArgs {
    pub(crate) fn scan(args: &[String]) -> Self {
        let mut entry = Self::default();
        let mut incomplete = false;
        for (index, token, value) in entry_tokens(args) {
            match token {
                "--" => break,
                "-h" | "--help" => {
                    entry.info = Some(InfoRequest::Help);
                    break;
                }
                "-V" | "--version" => {
                    entry.info.get_or_insert(if incomplete {
                        InfoRequest::IncompleteOptions
                    } else {
                        InfoRequest::Version
                    });
                }
                flag if entry_takes_value(flag) => incomplete |= value.is_none_or(str::is_empty),
                flag if flag.strip_suffix('=').is_some_and(entry_takes_value) => incomplete = true,
                "--headless" | "serve" => {
                    entry
                        .headless
                        .get_or_insert((index, HeadlessEntryMode::Serve));
                }
                "daemon" => {
                    entry
                        .headless
                        .get_or_insert((index, HeadlessEntryMode::Daemon));
                }
                "--force-gui" => entry.force_gui = true,
                token if token == "--json" || token.starts_with("--json=") => entry.json = true,
                _ => {}
            }
        }
        entry
    }

    pub(crate) fn run_options(
        &self,
        mode: HeadlessEntryMode,
        args: &[String],
        program_name: &str,
        command_at: Option<usize>,
    ) -> Result<HeadlessRunOptions, HeadlessUsageError> {
        parse_options(mode, args, program_name, command_at).map_err(|message| HeadlessUsageError {
            mode,
            json: self.json,
            message,
        })
    }
}

#[derive(Debug)]
pub struct HeadlessUsageError {
    pub(crate) mode: HeadlessEntryMode,
    pub(crate) json: bool,
    pub(crate) message: String,
}

const ONCE_REQUIRES_DAEMON: &str = "`--once` 需要启用自动抓取，不能与 `--no-daemon` 同用";

/// 跳过桌面命令标记时保留原 argv 的取值边界与顺序。
fn parse_options(
    mode: HeadlessEntryMode,
    args: &[String],
    program_name: &str,
    command_at: Option<usize>,
) -> Result<HeadlessRunOptions, String> {
    let mut options = HeadlessRunOptions::for_mode(mode, program_name);
    for (index, token, separate) in entry_tokens(args) {
        if command_at == Some(index) {
            continue;
        }
        let (arg, inline) = match token.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (token, None),
        };
        let required_value = || match inline {
            Some("") => Err(format!("`{arg}` 的值不能为空")),
            Some(value) => Ok(value),
            None => separate
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("`{arg}` 缺少值")),
        };
        match arg {
            "--once" | "--dry-run" | "--json" | "--verbose" | "--no-webui" | "--no-daemon"
            | "--force-gui" => {
                if inline.is_some() {
                    return Err(format!("`{arg}` 不接受值"));
                }
                match arg {
                    "--once" => options.once = true,
                    "--dry-run" => options.dry_run = true,
                    "--json" => options.json = true,
                    "--verbose" => options.verbose = true,
                    "--no-webui" => options.enable_webui = false,
                    "--no-daemon" => {
                        if mode.is_daemon() {
                            return Err(
                                "`daemon` 不接受 `--no-daemon`（需要 WebUI-only 请用 `serve --no-daemon`）"
                                    .to_string(),
                            );
                        }
                        options.enable_daemon = false;
                    }
                    // 桌面二进制用于强制 GUI；headless CLI 接受并忽略，便于 `--headless --force-gui` 组合。
                    _ => {}
                }
            }
            "--max-cycles" => {
                let value = required_value().map_err(|message| {
                    format!("{message}（必须是 1..={MAX_CYCLES_LIMIT} 的正整数）")
                })?;
                let parsed = value
                    .parse::<u32>()
                    .ok()
                    .filter(|cycles| (1..=MAX_CYCLES_LIMIT).contains(cycles));
                let Some(cycles) = parsed else {
                    return Err(format!(
                        "`--max-cycles` 必须是 1..={MAX_CYCLES_LIMIT} 的正整数（收到 {value:?}）"
                    ));
                };
                options.max_cycles = Some(cycles);
            }
            "--config" | "--log-file" | "--web-dir" | "--port" | "--bind" => {
                let value = required_value()?;
                match arg {
                    "--config" => options.config_path = Some(PathBuf::from(value)),
                    "--log-file" => options.log_file = Some(PathBuf::from(value)),
                    "--web-dir" => options.web_dir_override = Some(PathBuf::from(value)),
                    "--port" => {
                        let port = value
                            .parse::<u16>()
                            .map_err(|_| format!("`--port` 不是 1024..=65535 的整数：{value}"))?;
                        if !(MIN_WEBUI_PORT..=MAX_WEBUI_PORT).contains(&port) {
                            return Err(format!(
                                "`--port` 必须在 {MIN_WEBUI_PORT}-{MAX_WEBUI_PORT} 之间（收到 {port}；1024 以下为系统保留端口）"
                            ));
                        }
                        options.port_override = Some(port);
                    }
                    _ => {
                        options.bind_override =
                            Some(match value.trim().to_ascii_lowercase().as_str() {
                                "local" => BindMode::Local,
                                "lan" => BindMode::Lan,
                                "public" => BindMode::Public,
                                _ => {
                                    return Err(format!(
                                        "`--bind` 只接受 local|lan|public（收到 {value:?}）"
                                    ))
                                }
                            });
                    }
                }
            }
            "--help" | "--version" if inline.is_some() => {
                return Err(format!("`{arg}` 不接受值"));
            }
            other => return Err(format!("未知参数 `{other}`")),
        }
    }
    if options.once {
        if !options.enable_daemon {
            return Err(ONCE_REQUIRES_DAEMON.to_string());
        }
        options.enable_webui = false;
    }
    Ok(options)
}

/// `serve --help` / `daemon --help` 文本。
pub fn help_text(program_name: &str, mode: HeadlessEntryMode) -> String {
    let command = mode.as_str();
    let webui_line = if mode.is_daemon() {
        "  --no-webui        不启动 WebUI（仅 Headless daemon）"
    } else {
        "  --no-webui        不启动 WebUI\n  --no-daemon        只启动 WebUI（不启用 Headless 自动抓取；与 --once 互斥）"
    };
    format!(
        "{program_name} {command} — Blushift 统一 Headless + WebUI（长期运行）\n\
         \n\
         用法：\n\
         \x20 {program_name} {command} [--config 路径] [--max-cycles N] [--once] [--dry-run] [--json]\n\
         \x20 {program_name} {command} [--bind 模式] [--port 端口] [--web-dir 目录] [--no-webui]\n\
         \x20                  [--log-file 路径] [--verbose]\n\
         \n\
         参数：\n\
         \x20 --config 路径    显式 Headless V2 配置（默认 <Blushift 数据目录>/headless-settings.json；\n\
         \x20                  Windows: %LOCALAPPDATA%\\Blushift；Linux: $XDG_DATA_HOME/Blushift；\n\
         \x20                  也可用 BLUSHIFT_HEADLESS_CONFIG 指定；--config 优先）\n\
         \x20 --once           扫描一次（真实模式立即登记任务，等待全部任务收尾）\n\
         \x20 --max-cycles N   只运行 N 个轮询周期后优雅退出（1..=10000；--once 优先，按 1 个周期）\n\
         \x20 --dry-run        只读模式（WebUI 保留查询，写接口返回 403），不启动抓取、不建输出目录、不弹仓\n\
         \x20 --json           stdout 只输出一个 JSON 文档（日志写 stderr）\n\
         \x20 --bind 模式      覆盖 WebUI 绑定：local（默认）/ lan / public\n\
         \x20 --port 端口      覆盖 WebUI 端口（1024–65535）\n\
         \x20 --web-dir 目录   使用外部 Web 前端目录（默认内嵌资源）\n\
         {webui_line}\n\
         \x20 --log-file 路径  额外写日志文件\n\
         \x20 --verbose        输出调试日志\n\
         \x20 -h, --help       显示本帮助\n\
         \x20 -V, --version    显示版本并退出\n\
         \n\
         行为（长期运行）：\n\
         \x20 1. 获取单实例锁（已有实例时退出码 0，不干扰现有服务）；\n\
         \x20 2. 启动 WebUI（默认开启；Bearer token 存储在 webui-settings.json）；\n\
         \x20 3. 启动光驱 watcher 与 Headless V2（插盘 → 延迟 → 备份/MKV/CD 抓轨 → 原子转正\n\
         \x20    → 弹仓/Webhook）。enabled=false 时服务继续常驻，自动抓取关闭。\n\
         \x20    --dry-run 时不触发任何真实任务。\n\
         \x20 4. --max-cycles N 运行至 N 个轮询周期完成或收到退出信号。与 --dry-run\n\
         \x20    组合时只做只读轮询，不启动 WebUI、不访问光驱。\n\
         \x20 5. SIGINT/SIGTERM（Windows Ctrl+C/Ctrl+Break）触发优雅退出，取消任务并释放设备租约。\n\
         \n\
         退出码\n\
         \x20 0  正常退出（含常驻或限轮运行收到退出信号、已有实例、禁用时完成 --once 只读报告）\n\
         \x20 2  用法错误\n\
         \x20 3  配置错误、设备枚举失败、致命 WebUI 启动错误或 --once 单实例锁错误\n\
         \x20 5  --once 执行失败或取消\n"
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 桌面自动 headless 判定
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum DesktopLaunch {
    Help(Option<HeadlessEntryMode>),
    Version,
    Headless {
        automatic: bool,
        options: Result<HeadlessRunOptions, HeadlessUsageError>,
    },
    ForceGuiUnavailable,
    Gui,
}

/// 在创建 GUI 前判定桌面入口。`args` 不含 argv[0]。
pub fn detect_desktop_headless_launch(args: &[String]) -> DesktopLaunch {
    detect_desktop_headless_launch_with_env(
        args,
        cfg!(target_os = "linux"),
        has_graphical_display(),
    )
}

/// 注入平台和显示环境的桌面入口判定。
pub fn detect_desktop_headless_launch_with_env(
    args: &[String],
    is_linux: bool,
    has_display: bool,
) -> DesktopLaunch {
    let entry = EntryArgs::scan(args);
    match entry.info {
        Some(InfoRequest::Help) => {
            return DesktopLaunch::Help(entry.headless.map(|(_, mode)| mode));
        }
        Some(InfoRequest::Version) => return DesktopLaunch::Version,
        Some(InfoRequest::IncompleteOptions) => {
            let (index, mode) = entry.headless.unzip();
            return DesktopLaunch::Headless {
                automatic: false,
                options: entry.run_options(mode.unwrap_or_default(), args, "blushift", index),
            };
        }
        None => {}
    }
    let (command_at, mode) = match entry.headless {
        Some((index, mode)) => (Some(index), mode),
        None if !is_linux || has_display => return DesktopLaunch::Gui,
        None if entry.force_gui => return DesktopLaunch::ForceGuiUnavailable,
        None => (None, HeadlessEntryMode::Serve),
    };
    DesktopLaunch::Headless {
        automatic: command_at.is_none(),
        options: entry.run_options(mode, args, "blushift", command_at),
    }
}

/// 当前进程是否存在图形显示（Linux：`DISPLAY`/`WAYLAND_DISPLAY`）。
fn has_graphical_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

// ─────────────────────────────────────────────────────────────────────────────
// 日志（JSON 模式写 stderr；可选日志文件）
// ─────────────────────────────────────────────────────────────────────────────

fn write_log_line(mut output: impl Write, line: impl std::fmt::Display) {
    // 无控制台或重定向管道失效时，仍须继续文件日志和退出流程。
    let _ = writeln!(output, "{line}");
}

/// runner 日志（stdout 在 `--json` 时保持纯 JSON）。
struct RunLogger {
    json_mode: bool,
    verbose: bool,
    file: Option<Mutex<std::fs::File>>,
}

impl RunLogger {
    fn new(options: &HeadlessRunOptions) -> Self {
        let file = options.log_file.as_deref().and_then(|path| {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                Ok(file) => Some(Mutex::new(file)),
                Err(error) => {
                    write_log_line(
                        io::stderr().lock(),
                        format_args!(
                            "[blushift-headless] [warn] 无法打开日志文件 {}：{error}",
                            path.display()
                        ),
                    );
                    None
                }
            }
        });
        Self {
            json_mode: options.json,
            verbose: options.verbose,
            file,
        }
    }

    fn write(&self, level: &str, message: impl AsRef<str>) {
        if level == "debug" && !self.verbose {
            return;
        }
        let line = format!(
            "[{}] [{level}] {}",
            crate::headless_daemon::now_iso(),
            message.as_ref()
        );
        if self.json_mode || level == "error" || level == "warn" {
            write_log_line(io::stderr().lock(), &line);
        } else {
            write_log_line(io::stdout().lock(), &line);
        }
        if let Some(file) = &self.file {
            if let Ok(mut file) = file.lock() {
                let _ = writeln!(file, "{line}");
                let _ = file.flush();
            }
        }
    }

    /// 只写日志文件（不写 stdout/stderr）。
    ///
    /// 用于 `--once --dry-run` / `--max-cycles --dry-run` 等「stdout 必须是纯 JSON
    /// 报告」的路径：既不污染 JSON，也不改变人类可读 stdout 的既定格式，但
    /// `--log-file` 必须留下内容，自动化流水线才能事后取证（P2-A）。
    fn log_file_only(&self, level: &str, message: impl AsRef<str>) {
        let Some(file) = &self.file else {
            return;
        };
        let line = format!(
            "[{}] [{level}] {}",
            crate::headless_daemon::now_iso(),
            message.as_ref()
        );
        if let Ok(mut file) = file.lock() {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }

    fn info(&self, message: impl AsRef<str>) {
        self.write("info", message);
    }

    fn warn(&self, message: impl AsRef<str>) {
        self.write("warn", message);
    }

    fn error(&self, message: impl AsRef<str>) {
        self.write("error", message);
    }

    fn debug(&self, message: impl AsRef<str>) {
        self.write("debug", message);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 配置加载 / 错误输出
// ─────────────────────────────────────────────────────────────────────────────

/// 显式配置路径：`--config` 优先，其次 `BLUSHIFT_HEADLESS_CONFIG`（空值忽略）。
fn explicit_config_path(options: &HeadlessRunOptions) -> Option<PathBuf> {
    options.config_path.clone().or_else(|| {
        std::env::var_os("BLUSHIFT_HEADLESS_CONFIG")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
}

fn load_configuration(
    options: &HeadlessRunOptions,
    explicit: Option<&PathBuf>,
) -> Result<config::LoadedSettings, CliOutcome> {
    match explicit {
        Some(path) => config::load_settings_strict(path)
            .map_err(|error| fail_outcome(options, EXIT_CONFIG_ERROR, error.code, &error.message)),
        None if options.dry_run => Ok(config::read_settings(&ProbeEnv::from_process())),
        None => Ok(config::load_settings(&ProbeEnv::from_process())),
    }
}

fn split_warnings(loaded: &config::LoadedSettings) -> Vec<String> {
    loaded
        .warning
        .as_deref()
        .map(|warning| {
            warning
                .split('；')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn pretty_json(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    text.push('\n');
    text
}

fn error_hint(code: &str) -> String {
    match code {
        "HEADLESS_CONFIG_IO" => {
            "检查 `--config`/`BLUSHIFT_HEADLESS_CONFIG` 指向的 JSON 文件是否存在且可读。".to_string()
        }
        "HEADLESS_CONFIG_PARSE" => {
            "修复 JSON 语法/字段类型；可与桌面/WebUI 使用同一份 Headless V2 配置。".to_string()
        }
        "HEADLESS_CONFIG_INVALID" => {
            "根据报错中的版本或字段问题修正 Headless V2 配置后重试。".to_string()
        }
        "WEBUI_BIND_FAILED" => {
            "端口可能被占用或需要更高权限：换 `--port`，或关闭 WebUI（`--no-webui`）。".to_string()
        }
        "WEBUI_WEB_DIR_INVALID" => "`--web-dir` 必须指向包含 index.html 的目录。".to_string(),
        "HEADLESS_DEVICE_ENUM_FAILED" => "检查系统的光驱列表和设备访问权限。".to_string(),
        "HEADLESS_ONCE_FAILED" | "HEADLESS_ONCE_CANCELLED" => {
            "查看 results 中的逐盘结果和错误详情。".to_string()
        }
        "HEADLESS_LOCK_FAILED" => "单实例锁文件/命名对象不可用；检查权限或退出其它实例。".to_string(),
        _ => "运行 `--help` 查看参数与安全默认值。".to_string(),
    }
}

/// 统一失败输出：人类错误写 stderr；`--json` 时 stdout 为结构化错误 envelope。
fn fail_outcome(
    options: &HeadlessRunOptions,
    exit_code: i32,
    code: &str,
    message: &str,
) -> CliOutcome {
    let mut stderr = message.trim().to_string();
    if !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    if !options.json {
        return CliOutcome {
            exit_code,
            stdout: String::new(),
            stderr,
        };
    }
    let value = json!({
        "ok": false,
        "schema_version": 1,
        "command": options.mode.as_str(),
        "error": {
            "code": code,
            "message": message.trim(),
            "exit_code": exit_code,
            "hint": error_hint(code),
        },
    });
    CliOutcome {
        exit_code,
        stdout: pretty_json(&value),
        stderr,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 单次扫描（--once）
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DriveReport {
    drive: String,
    disc_kind: String,
    disc_kind_label: String,
    label: Option<String>,
    size_bytes: Option<u64>,
    detail: String,
    detection: String,
    decision: DecisionReport,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DecisionReport {
    process: bool,
    run: Option<String>,
    delay_seconds: Option<u32>,
    code: Option<String>,
    reason: String,
}

impl From<&StartupDecision> for DecisionReport {
    fn from(decision: &StartupDecision) -> Self {
        match decision {
            StartupDecision::Proceed { run, .. } => Self {
                process: true,
                run: Some(run.as_str().to_string()),
                delay_seconds: Some(0),
                code: None,
                reason: format!("满足{}条件，立即登记任务", run.label_zh()),
            },
            StartupDecision::Skip { code, reason } | StartupDecision::Ignore { code, reason } => {
                Self {
                    process: false,
                    run: None,
                    delay_seconds: None,
                    code: Some((*code).to_string()),
                    reason: reason.clone(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ActionReport {
    drive: String,
    run: String,
    delay_seconds: u32,
    reason: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct WebUiReport {
    running: bool,
    url: Option<String>,
    local_url: Option<String>,
    lan_urls: Vec<String>,
    bind_mode: Option<String>,
    bind_address: Option<String>,
    port: Option<u16>,
    token_path: String,
    token_hint: Option<String>,
}

fn once_report(
    options: &HeadlessRunOptions,
    loaded: &config::LoadedSettings,
    report: &ScanReport,
) -> Value {
    let drives: Vec<DriveReport> = report
        .drives
        .iter()
        .map(|entry| DriveReport {
            drive: crate::commands::format_drive_id(entry.disc.drive),
            disc_kind: entry.disc.kind.as_str().to_string(),
            disc_kind_label: entry.disc.kind.label_zh().to_string(),
            label: entry.disc.label.clone(),
            size_bytes: entry.disc.size_bytes,
            detail: entry.disc.detail.clone(),
            detection: entry.disc.detection.clone(),
            decision: DecisionReport::from(&entry.decision),
        })
        .collect();
    let planned: Vec<ActionReport> = drives
        .iter()
        .filter_map(|drive| {
            let run = drive.decision.run.clone()?;
            Some(ActionReport {
                drive: drive.drive.clone(),
                run,
                delay_seconds: drive.decision.delay_seconds.unwrap_or(0),
                reason: drive.decision.reason.clone(),
            })
        })
        .collect();
    let mut value = json!({
        "ok": true,
        "schema_version": 1,
        "command": options.mode.as_str(),
        "mode": "once",
        "dryRun": options.dry_run,
        "enabled": loaded.settings.enabled,
        "configPath": loaded.path.display().to_string(),
        "configWarnings": split_warnings(loaded),
        "drives": drives,
        "actions": planned,
        "webui": false,
        "executesExternal": false,
        "checkedDrives": report.drives.len(),
        "scheduledJobs": report.scheduled,
        "startedJobs": 0,
        "note": if options.dry_run {
            "--dry-run --once 只做一次只读探测/决策：不执行 MakeMKV/cyanrip、不创建输出目录、不弹仓"
        } else if !loaded.settings.enabled {
            "enabled=false：不会启动任何自动任务；真实抓取需在设置中启用 Headless"
        } else {
            "--once 真实模式只登记一次扫描；任务由后台 worker 执行，完成/取消后退出"
        },
    });
    // `--once` 优先于 `--max-cycles`：即使同时传入，也只算 1 个周期。
    if let Some(limit) = options.max_cycles {
        if let Some(object) = value.as_object_mut() {
            object.insert("maxCycles".to_string(), json!(limit));
            object.insert("cyclesCompleted".to_string(), json!(1));
            // P2-B：同时传 `--once` 与 `--max-cycles` 时明确标注 `--once` 覆盖了周期数，
            // 避免调用方误以为真的跑了 N 个周期。
            object.insert("onceOverridesMaxCycles".to_string(), json!(true));
        }
    }
    value
}

fn human_once_summary(
    options: &HeadlessRunOptions,
    loaded: &config::LoadedSettings,
    report: &ScanReport,
) -> String {
    let mut text = String::new();
    text.push_str(&format!(
        "{} --once（mode=once，dryRun={}，enabled={}，config={}）\n",
        options.mode.as_str(),
        options.dry_run,
        loaded.settings.enabled,
        loaded.path.display()
    ));
    let output = loaded.settings.output_dir.trim();
    text.push_str(&format!(
        "WebUI：未启动（--once）；输出目录：{}\n",
        if output.is_empty() { "<未设置>" } else { output }
    ));
    for warning in split_warnings(loaded) {
        text.push_str(&format!("警告：{warning}\n"));
    }
    if report.drives.is_empty() {
        text.push_str("未发现光驱（只读枚举；不代表没有可用光驱，见日志/系统设备管理器）\n");
    }
    for entry in &report.drives {
        let inspection = &entry.disc;
        let action = DecisionReport::from(&entry.decision);
        text.push_str(&format!(
            "\n[{}] {}（卷标={}，大小={}，识别={}，依据={}）\n",
            crate::commands::format_drive_display(inspection.drive),
            inspection.kind.label_zh(),
            inspection.label.as_deref().unwrap_or("<无>"),
            inspection
                .size_bytes
                .map(|size| format!("{size} B"))
                .unwrap_or_else(|| "<未知>".to_string()),
            if inspection.detail.trim().is_empty() {
                "<无>"
            } else {
                inspection.detail.as_str()
            },
            inspection.detection
        ));
        if action.process {
            text.push_str(&format!(
                "  决策：将自动处理 {}（立即登记）——{}\n",
                action.run.as_deref().unwrap_or("backup"),
                action.reason
            ));
        } else {
            text.push_str(&format!(
                "  决策：不自动处理（{}）——{}\n",
                action.code.as_deref().unwrap_or("SKIPPED"),
                action.reason
            ));
        }
    }
    text.push_str("\n说明：");
    if options.dry_run {
        text.push_str(
            "--dry-run 只读：不执行 MakeMKV/cyanrip/flac、不创建输出目录、不弹仓；可安全在活动服务旁运行\n",
        );
    } else if !loaded.settings.enabled {
        text.push_str("enabled=false：不会启动任何自动任务；请在设置中启用 Headless\n");
    } else {
        text.push_str("真实 --once 已登记一次扫描；任务完成/取消后退出（SIGINT 可提前中止）\n");
    }
    text
}

fn run_once(
    options: &HeadlessRunOptions,
    loaded: &config::LoadedSettings,
    explicit: Option<&PathBuf>,
    logger: &RunLogger,
) -> CliOutcome {
    let dry = options.dry_run || !loaded.settings.enabled;

    // 真实 --once：先拿单实例锁（--dry-run / enabled=false 绝不干扰活动服务，也不碰锁）。
    let guard = if dry {
        None
    } else {
        match crate::single_instance::try_acquire() {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => return already_running_outcome(options, logger),
            Err(error) => {
                let message = format!("[HEADLESS_LOCK_FAILED] 无法获取单实例锁：{error}");
                logger.error(message.clone());
                return fail_outcome(options, EXIT_CONFIG_ERROR, "HEADLESS_LOCK_FAILED", &message);
            }
        }
    };

    let runtime = EngineRuntime::new();
    let state = &runtime.headless;
    if !dry {
        config::set_settings_path_override(explicit.cloned());
        let logs = logging::init_global();
        logger.debug(format!(
            "日志已初始化：{}",
            logs.log_dir.as_deref().unwrap_or("<内存>")
        ));
        install_signal_handlers();
    }

    let report = match run_once_scan(&runtime, &loaded.settings, dry) {
        Ok(report) => report,
        Err(error) => {
            let message = format!("[HEADLESS_DEVICE_ENUM_FAILED] 枚举光驱失败：{error}");
            logger.error(message.clone());
            return fail_outcome(
                options,
                EXIT_RUNTIME_ERROR,
                "HEADLESS_DEVICE_ENUM_FAILED",
                &message,
            );
        }
    };
    if dry {
        // P2-A：`--log-file` 在只读/禁用路径也必须有内容（只写文件，stdout/JSON 保持纯净）。
        logger.log_file_only(
            "info",
            format!(
                "--once 报告完成（mode=once，maxCycles={}，dryRun={}，enabled={}，drives={}，actions={}，executesExternal=false）",
                options
                    .max_cycles
                    .map(|limit| limit.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                options.dry_run,
                loaded.settings.enabled,
                report.drives.len(),
                report.drives.iter().filter(|entry| matches!(entry.decision, StartupDecision::Proceed { .. })).count()
            ),
        );
        let stdout = if options.json {
            pretty_json(&once_report(options, loaded, &report))
        } else {
            human_once_summary(options, loaded, &report)
        };
        return CliOutcome {
            exit_code: EXIT_OK,
            stdout,
            stderr: String::new(),
        };
    }

    let checked = report.drives.len();
    let scheduled = report.scheduled;
    logger.info(format!(
        "单次扫描：检查 {checked} 个光驱，登记 {scheduled} 个任务（dryRun=false）"
    ));
    let interrupted = wait_for_jobs_to_settle(state);
    if interrupted {
        // 先关闭任务入口，避免清理其它子系统时队列补位。
        let _ = state.begin_shutdown();
    } else if !wait_for_once_webhooks(
        ONCE_WEBHOOK_WAIT,
        || state.once_webhooks_pending(),
        stop_requested,
    ) {
        logger.warn("单次任务已收尾，Webhook 投递等待超时");
    }
    // 运行时清理会重置阶段，提前保留任务和跳过诊断。
    let snapshot = state.snapshot();
    runtime.shutdown();
    let progress = state.once_progress(interrupted);
    drop(guard);
    once_execution_outcome(options, loaded, &report, &snapshot, progress, interrupted)
}

fn once_execution_outcome(
    options: &HeadlessRunOptions,
    loaded: &config::LoadedSettings,
    report: &ScanReport,
    snapshot: &HeadlessSnapshot,
    progress: OnceProgress,
    interrupted: bool,
) -> CliOutcome {
    let failed = progress
        .results
        .iter()
        .find(|result| result.outcome == "failed");
    let cancelled = progress
        .results
        .iter()
        .find(|result| result.outcome == "cancelled");
    let (phase, code) = if failed.is_some() {
        ("failed", Some("HEADLESS_ONCE_FAILED"))
    } else if cancelled.is_some() || interrupted {
        ("cancelled", Some("HEADLESS_ONCE_CANCELLED"))
    } else if !progress.results.is_empty() {
        ("completed", None)
    } else {
        (snapshot.phase.as_str(), None)
    };
    let detail = failed
        .or(cancelled)
        .map(|result| format!("光驱 {}，{}：{}", result.drive, result.mode, result.message))
        .or_else(|| interrupted.then(|| "收到退出信号，单次执行已取消".to_string()));
    let message = detail
        .as_deref()
        .or_else(|| {
            progress
                .last_result
                .as_ref()
                .map(|result| result.message.as_str())
        })
        .unwrap_or(&snapshot.message);
    let exit_code = if code.is_some() {
        EXIT_OPERATION_FAILED
    } else {
        EXIT_OK
    };
    let mut value = once_report(options, loaded, report);
    value["ok"] = json!(code.is_none());
    value["executesExternal"] = json!(progress.started > 0);
    value["startedJobs"] = json!(progress.started);
    value["lastResult"] = json!(progress.last_result);
    value["results"] = json!(progress.results);
    value["phase"] = json!(phase);
    value["message"] = json!(message);
    value["lastError"] = json!(detail.as_ref().or(snapshot.last_error.as_ref()));
    value["interrupted"] = json!(interrupted);
    let mut stderr = String::new();
    if let Some(code) = code {
        value["error"] = json!({
            "code": code,
            "message": message,
            "exit_code": exit_code,
            "hint": error_hint(code),
        });
        stderr = format!("[{code}] {message}\n");
    }
    let stdout = if options.json {
        pretty_json(&value)
    } else {
        let mut text = human_once_summary(options, loaded, report);
        text.push_str(&format!(
            "\n检查 {} 个光驱，登记 {} 个任务，启动 {} 个。phase={phase}，{message}\n",
            report.drives.len(),
            report.scheduled,
            progress.started
        ));
        for result in &progress.results {
            text.push_str(&format!(
                "光驱 {}，{}，结果 {}，{}（弹仓={}）\n",
                result.drive,
                result.mode,
                result.outcome,
                result.message,
                if result.ejected { "是" } else { "否" }
            ));
        }
        text
    };
    CliOutcome {
        exit_code,
        stdout,
        stderr,
    }
}

/// 等待已登记的每个任务终态。进程退出信号会中止等待。
fn wait_for_jobs_to_settle(state: &HeadlessDaemonState) -> bool {
    while !stop_requested() {
        if state.once_progress(false).is_complete() {
            return false;
        }
        std::thread::sleep(BOUNDED_STOP_CHECK);
    }
    true
}

fn wait_for_once_webhooks(
    budget: Duration,
    pending: impl Fn() -> bool,
    stop: impl Fn() -> bool,
) -> bool {
    let deadline = Instant::now() + budget;
    while !stop() && pending() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(BOUNDED_STOP_CHECK));
    }
    true
}

fn already_running_outcome(options: &HeadlessRunOptions, logger: &RunLogger) -> CliOutcome {
    let message =
        "[HEADLESS_ALREADY_RUNNING] 已有 Blushift/Headless 实例在运行；本实例退出（退出码 0，不干扰现有服务）";
    logger.info(message);
    if options.json {
        // P2-C：第二个实例必须明确「没有执行任何周期」，否则 `daemon --once --json`
        // 与 `daemon --max-cycles N --json` 的调用方会把「已有实例，退出 0」误读成
        // 「我执行了 1/N 个周期」。
        let mut value = json!({
            "ok": true,
            "schema_version": 1,
            "command": options.mode.as_str(),
            "alreadyRunning": true,
            "webui": false,
            "mode": "alreadyRunning",
            "executed": false,
            "cyclesCompleted": 0,
            "note": message,
        });
        if let (Some(limit), Some(object)) = (options.max_cycles, value.as_object_mut()) {
            object.insert("maxCycles".to_string(), json!(limit));
        }
        CliOutcome {
            exit_code: EXIT_OK,
            stdout: pretty_json(&value),
            stderr: String::new(),
        }
    } else {
        CliOutcome {
            exit_code: EXIT_OK,
            stdout: format!("{message}\n"),
            stderr: String::new(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WebUI 启动信息
// ─────────────────────────────────────────────────────────────────────────────

fn webui_settings_path(env: &ProbeEnv) -> PathBuf {
    match env.blushift_root() {
        Some(root) => root.join("webui-settings.json"),
        None => env.portable_data_dir().join("webui-settings.json"),
    }
}

fn token_hint(env: &ProbeEnv) -> (String, Option<String>) {
    let path = webui_settings_path(env);
    let token = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| {
            value
                .get("token")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let preview = token.and_then(|token| {
        if token.len() >= 8 && token.is_ascii() {
            Some(format!("{}…{}", &token[..4], &token[token.len() - 4..]))
        } else if token.is_empty() {
            None
        } else {
            Some(token)
        }
    });
    (path.display().to_string(), preview)
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string)
}

fn webui_report(status: &Value, options: &HeadlessRunOptions) -> WebUiReport {
    let (token_path, token_hint) = token_hint(&ProbeEnv::from_process());
    let lan_urls: Vec<String> = status
        .get("lanUrls")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    WebUiReport {
        running: status
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        url: string_field(status, "url"),
        local_url: string_field(status, "localUrl"),
        lan_urls,
        bind_mode: string_field(status, "bindMode").or_else(|| {
            options.bind_override.map(|mode| match mode {
                BindMode::Local => "local".to_string(),
                BindMode::Lan => "lan".to_string(),
                BindMode::Public => "public".to_string(),
            })
        }),
        bind_address: string_field(status, "bindAddress"),
        port: status
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .or(options.port_override),
        token_path,
        token_hint,
    }
}

fn print_webui_report(report: &WebUiReport, logger: &RunLogger) {
    logger.info("WebUI 已启动（HTTP + 内嵌前端；Bearer token 鉴权）");
    if let Some(url) = report.url.as_deref() {
        logger.info(format!("  面板地址：{url}"));
    }
    if let Some(local) = report.local_url.as_deref() {
        if Some(local) != report.url.as_deref() {
            logger.info(format!("  本机地址：{local}"));
        }
    }
    for lan in &report.lan_urls {
        logger.info(format!("  局域网地址：{lan}"));
    }
    logger.info(format!(
        "  绑定：{}{}{}",
        report.bind_mode.as_deref().unwrap_or("local"),
        report
            .bind_address
            .as_deref()
            .map(|address| format!("（{address}）"))
            .unwrap_or_default(),
        report
            .port
            .map(|port| format!("，端口 {port}"))
            .unwrap_or_default()
    ));
    logger.info(format!(
        "  Bearer token 存储：{}（webui-settings.json；可复制到浏览器请求头）",
        report.token_path
    ));
    match report.token_hint.as_deref() {
        Some(hint) => logger.info(format!(
            "  token 提示：{hint}（完整值见上面的 webui-settings.json；桌面设置卡也可复制）"
        )),
        None => logger.warn(
            "  暂未读取到 token（首次 HTTP 请求/设置保存后会生成）；见 webui-settings.json",
        ),
    }
    if matches!(report.bind_mode.as_deref(), Some("lan") | Some("public")) {
        logger.warn(
            "  曝光提示：非 local 绑定会监听 0.0.0.0，请只在可信局域网/已配置反向代理或加密隧道时使用；token 仍为必需",
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 轮询与有界只读运行（--max-cycles --dry-run）
// ─────────────────────────────────────────────────────────────────────────────

/// 只计入完整周期，并在开始清理前返回退出信号状态。
fn poll_cycles(
    max_cycles: Option<u32>,
    stop: impl Fn() -> bool,
    mut wait_cycle: impl FnMut(),
) -> (u32, bool) {
    let mut cycles_completed = 0u32;
    while !stop() && max_cycles.is_none_or(|limit| cycles_completed < limit) {
        wait_cycle();
        if stop() {
            return (cycles_completed, true);
        }
        cycles_completed = cycles_completed.saturating_add(1);
    }
    (cycles_completed, stop())
}

/// `--max-cycles N --dry-run`：只做 N 个**只读**轮询周期后退出。
///
/// 不枚举/打开光驱、不启动 WebUI、不获取单实例锁、不执行外部程序。
/// 多轮运行时每轮等待 50ms，显式 --log-file 仍写日志。
fn run_bounded_dry_run(
    options: &HeadlessRunOptions,
    loaded: &config::LoadedSettings,
    logger: &RunLogger,
    stop: impl Fn() -> bool,
) -> CliOutcome {
    let limit = options.max_cycles.unwrap_or(1).max(1);
    let (cycles_completed, interrupted) = poll_cycles(Some(limit), stop, || {
        if limit > 1 {
            std::thread::sleep(DRY_RUN_CYCLE_INTERVAL);
        }
    });
    let completed = !interrupted && cycles_completed >= limit;
    // P2-A：`--log-file` 在只读有界轮询路径也必须有内容（只写文件，不污染 stdout/JSON）。
    logger.log_file_only(
        "info",
        format!(
            "--max-cycles {limit} --dry-run 结束（mode=maxCycles，dryRun=true，cyclesCompleted={cycles_completed}/{limit}，enabled={}，completed={completed}，interrupted={interrupted}）",
            loaded.settings.enabled
        ),
    );
    let note = "--max-cycles --dry-run：只做有界只读轮询周期；\
                不枚举/打开光驱、不执行 MakeMKV/cyanrip、不创建输出目录、不弹仓";
    if options.json {
        let value = json!({
            "ok": true,
            "schema_version": 1,
            "command": options.mode.as_str(),
            "mode": "maxCycles",
            "dryRun": true,
            "maxCycles": limit,
            "cyclesCompleted": cycles_completed,
            "enabled": loaded.settings.enabled,
            "configPath": loaded.path.display().to_string(),
            "configWarnings": split_warnings(loaded),
            "webui": false,
            "executesExternal": false,
            "completed": completed,
            "interrupted": interrupted,
            "note": note,
        });
        CliOutcome {
            exit_code: EXIT_OK,
            stdout: pretty_json(&value),
            stderr: String::new(),
        }
    } else {
        let mut text = format!(
            "{} --max-cycles {limit} --dry-run：完成 {cycles_completed}/{limit} 个只读轮询周期\
             （未访问光驱、未执行外部程序、未弹仓）\n",
            options.mode.as_str()
        );
        if interrupted {
            text.push_str("（收到退出信号提前中断）\n");
        }
        text.push_str(&format!(
            "配置：{}（enabled={}）\n",
            loaded.path.display(),
            loaded.settings.enabled
        ));
        for warning in split_warnings(loaded) {
            text.push_str(&format!("警告：{warning}\n"));
        }
        text.push_str(&format!("说明：{note}\n"));
        CliOutcome {
            exit_code: EXIT_OK,
            stdout: text,
            stderr: String::new(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 长期运行（serve / daemon）
// ─────────────────────────────────────────────────────────────────────────────

fn run_long_running(
    options: &HeadlessRunOptions,
    loaded: &config::LoadedSettings,
    explicit: Option<&PathBuf>,
    logger: &RunLogger,
) -> CliOutcome {
    let guard = match crate::single_instance::try_acquire() {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => return already_running_outcome(options, logger),
        Err(error) => {
            // 无法创建命名对象：降级为「只允许本进程」启动（与桌面策略一致），避免把用户挡在门外。
            logger.warn(format!(
                "[HEADLESS_LOCK_FAILED] 无法创建单实例锁（{error}）；降级启动，请勿再开第二个实例"
            ));
            None
        }
    };

    config::set_settings_path_override(explicit.cloned());
    let logs = logging::init_global();
    logger.debug(format!(
        "日志已初始化：{}",
        logs.log_dir.as_deref().unwrap_or("<内存>")
    ));

    let runtime = EngineRuntime::new();

    let mut webui = WebUiReport::default();
    if options.enable_webui {
        match crate::webui::start_for_headless(
            Arc::clone(&runtime),
            options.bind_override,
            options.port_override,
            options.web_dir_override.clone(),
            options.dry_run,
        ) {
            Ok(status) => {
                let value = serde_json::to_value(&status).unwrap_or(Value::Null);
                webui = webui_report(&value, options);
                print_webui_report(&webui, logger);
                if options.dry_run {
                    logger.info("WebUI 以 --dry-run 只读模式运行，写接口返回 HTTP 403");
                }
            }
            Err(error) => {
                let message = format!("[WEBUI_BIND_FAILED] WebUI 启动失败：{error}");
                logger.error(message.clone());
                // serve 一定要有 WebUI；daemon 仅在显式 --port 时把绑定失败当致命错误。
                if options.mode == HeadlessEntryMode::Serve || options.port_override.is_some() {
                    runtime.shutdown();
                    drop(guard);
                    return fail_outcome(
                        options,
                        EXIT_RUNTIME_ERROR,
                        "WEBUI_BIND_FAILED",
                        &message,
                    );
                }
                logger.warn(
                    "daemon 模式继续运行（仅 Headless 抓取）；可用 --port 指定端口或后续修复后重启 WebUI",
                );
            }
        }
    } else {
        logger.info("WebUI 已关闭（--no-webui 或 --once）");
    }

    let automate = options.enable_daemon && !options.dry_run;
    runtime.start_disc_watcher(automate);
    if automate {
        headless_daemon::on_app_startup(&runtime);
        EngineRuntime::start_auto_update_background();
        logger.info(
            "Headless V2 已启用：插盘 → 延迟 → 自动备份/MKV/CD → 原子转正 → 弹仓/Webhook",
        );
    } else if options.enable_daemon {
        logger.info("Headless V2 处于 --dry-run：watcher 不触发任何真实任务");
    } else {
        logger.info("Headless daemon 已关闭（serve --no-daemon）：仅提供 WebUI");
    }

    install_signal_handlers();
    logger.info(format!(
        "{} 已就绪（config={}，dryRun={}，pid={}）；SIGINT/SIGTERM 优雅退出",
        options.mode.as_str(),
        loaded.path.display(),
        options.dry_run,
        std::process::id()
    ));
    if automate && !loaded.settings.enabled {
        logger.warn(
            "Headless enabled=false：当前不会自动抓取；可在 WebUI/桌面设置中启用（保存后立即生效）",
        );
    }
    if automate && loaded.settings.output_dir.trim().is_empty() {
        logger.warn(
            "outputDir 为空：即使 enabled=true，触发真实任务也会被拒绝（[HEADLESS_OUTPUT_MISSING]）",
        );
    }

    // 无界：直到 SIGINT/SIGTERM；有界（--max-cycles N）：N 个 1s 轮询周期后退出。
    // 每个周期内每 150ms 检查一次 STOP_REQUESTED，保证信号响应不被周期长度拖慢。
    let max_cycles = options.max_cycles;
    let (cycles_completed, interrupted) = poll_cycles(max_cycles, stop_requested, || {
        let mut remaining = BOUNDED_CYCLE_INTERVAL;
        while remaining > Duration::ZERO && !stop_requested() {
            let slice = remaining.min(BOUNDED_STOP_CHECK);
            std::thread::sleep(slice);
            remaining = remaining.saturating_sub(slice);
        }
    });
    finish_long_running(
        options,
        &webui,
        &runtime.headless,
        cycles_completed,
        interrupted,
        || {
            match max_cycles {
                Some(limit) if !interrupted => logger.info(format!(
                    "--max-cycles {limit} 已完成（{cycles_completed}/{limit} 个轮询周期）：\
                     停止 watcher / 取消任务 / 释放设备租约…"
                )),
                _ => logger.info("收到退出信号：停止 watcher / 取消任务 / 释放设备租约…"),
            }
            runtime.shutdown();
            drop(guard);
        },
    )
}

fn finish_long_running(
    options: &HeadlessRunOptions,
    webui: &WebUiReport,
    state: &HeadlessDaemonState,
    cycles_completed: u32,
    interrupted: bool,
    shutdown: impl FnOnce(),
) -> CliOutcome {
    let max_cycles = options.max_cycles;
    // 限轮 JSON 保留轮询结束时的状态，清理会改写 Headless 的阶段和消息。
    let exit_snapshot = (options.json && max_cycles.is_some()).then(|| state.snapshot());
    shutdown();
    let snapshot = exit_snapshot.unwrap_or_else(|| state.snapshot());

    if options.json {
        let completed = !interrupted && max_cycles.is_none_or(|limit| cycles_completed >= limit);
        let mut value = json!({
            "ok": true,
            "schema_version": 1,
            "command": options.mode.as_str(),
            "mode": "longRunning",
            "exited": true,
            "dryRun": options.dry_run,
            "webui": webui,
            "interrupted": interrupted,
            "completed": completed,
            "headless": {
                "phase": snapshot.phase,
                "message": snapshot.message,
                "active": snapshot.active,
            },
        });
        if let Some(limit) = max_cycles {
            value["mode"] = json!("maxCycles");
            value["maxCycles"] = json!(limit);
            value["cyclesCompleted"] = json!(cycles_completed);
        }
        CliOutcome {
            exit_code: EXIT_OK,
            stdout: pretty_json(&value),
            stderr: String::new(),
        }
    } else {
        let interruption = if interrupted {
            "（收到退出信号提前中断）"
        } else {
            ""
        };
        let summary = match max_cycles {
            Some(limit) => format!(
                "{} 已退出（maxCycles={cycles_completed}/{limit}；phase={}，{}）{interruption}\n",
                options.mode.as_str(),
                snapshot.phase,
                snapshot.message
            ),
            None => format!(
                "{} 已退出（phase={}，{}）{interruption}\n",
                options.mode.as_str(),
                snapshot.phase,
                snapshot.message
            ),
        };
        CliOutcome {
            exit_code: EXIT_OK,
            stdout: summary,
            stderr: String::new(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 统一入口
// ─────────────────────────────────────────────────────────────────────────────

/// 执行统一 long-running headless + WebUI 入口。
///
/// 返回 [`CliOutcome`]（不直接终止进程；由 `cli::main_from_env` / 桌面 shell 打印并退出）。
pub fn run_headless_server(options: &HeadlessRunOptions) -> CliOutcome {
    if options.once && !options.enable_daemon {
        return fail_outcome(
            options,
            EXIT_USAGE,
            "CLI_INVALID_ARGUMENT",
            ONCE_REQUIRES_DAEMON,
        );
    }
    let logger = RunLogger::new(options);

    // `--max-cycles N --dry-run` 只做有界只读轮询，不启动 WebUI/daemon，因此
    // 不受「serve 至少启用一个服务」的限制（该限制只针对真正长期运行的入口）。
    let bounded_dry_run = !options.once && options.max_cycles.is_some() && options.dry_run;
    if !options.once && !bounded_dry_run && !options.enable_webui && !options.enable_daemon {
        let message = "[CLI_INVALID_ARGUMENT] `serve --no-webui --no-daemon` 没有任何可运行的服务：\
                       至少启用 WebUI 或 Headless daemon 之一";
        return fail_outcome(options, EXIT_USAGE, "CLI_INVALID_ARGUMENT", message);
    }

    let explicit = explicit_config_path(options);
    let loaded = match load_configuration(options, explicit.as_ref()) {
        Ok(loaded) => loaded,
        Err(outcome) => return outcome,
    };
    if let Some(directory) = options.web_dir_override.as_deref() {
        if !directory.is_dir() {
            let message = format!(
                "[WEBUI_WEB_DIR_INVALID] `--web-dir` 不是可读目录：{}",
                directory.display()
            );
            return fail_outcome(options, EXIT_CONFIG_ERROR, "WEBUI_WEB_DIR_INVALID", &message);
        }
    }
    if let Some(warning) = &loaded.warning {
        logger.warn(format!("配置警告：{warning}"));
    }
    logger.debug(format!("配置来源：{}", loaded.path.display()));

    if options.once {
        // `--once` 优先于 `--max-cycles`：始终只算 1 个周期。
        run_once(options, &loaded, explicit.as_ref(), &logger)
    } else if bounded_dry_run {
        // `--max-cycles N --dry-run`：有界只读轮询，不碰光驱/WebUI/外部程序。
        install_signal_handlers();
        run_bounded_dry_run(options, &loaded, &logger, stop_requested)
    } else {
        run_long_running(options, &loaded, explicit.as_ref(), &logger)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（离线：不打开光驱、不启动 HTTP、不读写真实用户配置）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::disc::{DiscInfo, DiscKind};
    use crate::headless_daemon::config::HeadlessSettings;
    use crate::headless_daemon::controller::{ScannedDrive, decide_startup_disc};
    use crate::headless_daemon::test_support::TempDir;
    use crate::headless_daemon::{HeadlessRunResultDto, RunKind};

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn parse_serve_defaults_enable_webui_and_daemon() {
        let options =
            parse_options(HeadlessEntryMode::Serve, &[], "blushift", None).expect("空参数应成功");
        assert_eq!(options.mode, HeadlessEntryMode::Serve);
        assert!(options.enable_webui);
        assert!(options.enable_daemon);
        assert!(!options.once && !options.dry_run && !options.json);
        assert_eq!(options.program_name, "blushift");
        assert!(options.config_path.is_none());
        assert!(options.bind_override.is_none());
        assert!(options.port_override.is_none());
    }

    #[test]
    fn parse_serve_supports_all_flags_and_inline_values() {
        let options = parse_options(
            HeadlessEntryMode::Serve,
            &args(&[
                "--config=/tmp/headless.json",
                "--bind",
                "lan",
                "--port=19090",
                "--web-dir",
                "/srv/webui",
                "--once",
                "--dry-run",
                "--json",
                "--log-file",
                "/tmp/headless.log",
                "--verbose",
            ]),
            "blushift",
            None,
        )
        .expect("解析成功");
        assert_eq!(
            options.config_path,
            Some(PathBuf::from("/tmp/headless.json"))
        );
        assert!(matches!(options.bind_override, Some(BindMode::Lan)));
        assert_eq!(options.port_override, Some(19090));
        assert_eq!(options.web_dir_override, Some(PathBuf::from("/srv/webui")));
        assert!(options.enable_daemon);
        assert!(options.once);
        assert!(options.dry_run);
        assert!(options.json);
        assert!(!options.enable_webui, "--once 必须关闭 WebUI");
        assert_eq!(options.log_file, Some(PathBuf::from("/tmp/headless.log")));
        assert!(options.verbose);
    }

    #[test]
    fn webui_only_never_executes_one_shot_automation() {
        let parse = |flags: &[&str]| parse_options(HeadlessEntryMode::Serve, &args(flags), "x", None);
        let mut options = parse(&["--no-daemon", "--json"]).unwrap();
        assert!(!options.enable_daemon && options.enable_webui);
        for flags in [
            &["--no-daemon", "--once"][..],
            &["--once", "--no-daemon", "--dry-run"],
        ] {
            assert_eq!(parse(flags).unwrap_err(), ONCE_REQUIRES_DAEMON);
        }
        options.once = true;
        options.dry_run = true;
        let outcome = run_headless_server(&options);
        assert_eq!(outcome.exit_code, EXIT_USAGE);
        assert!(outcome.stdout.contains("CLI_INVALID_ARGUMENT"));
    }

    #[test]
    fn parse_daemon_rejects_no_daemon_and_unknown_flags() {
        for (item, expected) in [("--no-daemon", "--no-daemon"), ("--nope", "未知参数")] {
            let error = parse_options(HeadlessEntryMode::Daemon, &args(&[item]), "x", None)
                .expect_err("非法参数必须拒绝");
            assert!(error.contains(expected), "{error}");
        }
        let daemon = parse_options(HeadlessEntryMode::Daemon, &args(&["--no-webui"]), "x", None)
            .expect("解析成功");
        assert!(!daemon.enable_webui);
        assert!(daemon.enable_daemon, "daemon 永远启用 Headless");
    }

    #[test]
    fn parse_rejects_invalid_port_bind_and_missing_values() {
        for (items, expected) in [
            (&["--port", "80"][..], "1024"),
            (&["--port", "abc"][..], "整数"),
            (&["--bind", "0.0.0.0"][..], "local|lan|public"),
            (&["--config"][..], "缺少值"),
            (&["--config", "--json"][..], "缺少值"),
        ] {
            let error = parse_options(HeadlessEntryMode::Serve, &args(items), "x", None)
                .expect_err("非法参数必须拒绝");
            assert!(error.contains(expected), "{items:?}: {error}");
        }
    }

    #[test]
    fn parse_max_cycles_accepts_positive_values_and_inline_form() {
        for (arguments, expected) in [
            (args(&["--max-cycles", "3"]), 3),
            (args(&["--max-cycles=1"]), 1),
            (args(&["--max-cycles", "9999"]), 9999),
            (args(&["--max-cycles", "10000"]), MAX_CYCLES_LIMIT),
        ] {
            let options =
                parse_options(HeadlessEntryMode::Daemon, &arguments, "x", None).expect("解析成功");
            assert_eq!(options.max_cycles, Some(expected), "{arguments:?}");
        }
    }

    #[test]
    fn parse_max_cycles_rejects_values_above_the_limit() {
        for value in ["10001", "65536", "4294967295"] {
            let arguments = args(&["--max-cycles", value]);
            let error = parse_options(HeadlessEntryMode::Daemon, &arguments, "x", None)
                .expect_err("超过 1..=10000 上限必须拒绝");
            assert!(error.contains("--max-cycles"), "{value} → {error}");
            assert!(error.contains("1..=10000"), "{value} → {error}");
            assert!(error.contains("正整数"), "{value} → {error}");
        }
    }

    #[test]
    fn parse_max_cycles_rejects_zero_negative_non_integer_and_missing() {
        for arguments in [
            args(&["--max-cycles", "0"]),
            args(&["--max-cycles=0"]),
            args(&["--max-cycles", "-1"]),
            args(&["--max-cycles", "abc"]),
            args(&["--max-cycles"]),
            args(&["--max-cycles="]),
            args(&["--max-cycles", "--json"]),
        ] {
            let error = parse_options(HeadlessEntryMode::Daemon, &arguments, "x", None)
                .expect_err("非法 --max-cycles 必须拒绝");
            assert!(error.contains("--max-cycles"), "{arguments:?} → {error}");
            assert!(error.contains("正整数"), "{arguments:?} → {error}");
        }
    }

    #[test]
    fn max_cycles_dry_run_reports_cycles_without_touching_hardware() {
        let root = TempDir::new("headless-runner-max-cycles-dry-run");
        let config_path = valid_temp_config(&root);
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            config_path: Some(config_path),
            max_cycles: Some(2),
            dry_run: true,
            json: true,
            program_name: "blushift".to_string(),
            ..HeadlessRunOptions::default()
        };
        let started = std::time::Instant::now();
        let outcome = run_headless_server(&options);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "有界 dry-run 必须快速完成（不能睡分钟）"
        );
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是合法 JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "daemon");
        assert_eq!(value["mode"], "maxCycles");
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["maxCycles"], 2);
        assert_eq!(value["cyclesCompleted"], 2);
        assert_eq!(value["webui"], false);
        assert_eq!(value["executesExternal"], false);

        // `--once` 优先于 `--max-cycles`：始终只算 1 个周期。
        let once = HeadlessRunOptions {
            once: true,
            enable_daemon: true,
            json: true,
            ..options.clone()
        };
        let outcome = run_headless_server(&once);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是合法 JSON");
        assert_eq!(value["mode"], "once");
        assert_eq!(value["cyclesCompleted"], 1);
    }

    #[test]
    fn headless_help_lists_options() {
        let text = help_text("blushift", HeadlessEntryMode::Daemon);
        for expected in [
            "--config",
            "--max-cycles",
            "1..=10000",
            "--once",
            "--dry-run",
            "写接口返回 403",
            "--json",
            "--bind",
            "--port",
            "--no-webui",
            "--version",
            "退出码",
            "0  正常退出",
            "2  用法错误",
            "3  配置错误",
            "5  --once 执行失败或取消",
            "enabled=false 时服务继续常驻",
            "webui-settings.json",
        ] {
            assert!(text.contains(expected), "帮助缺少 {expected}：{text}");
        }
    }

    #[test]
    fn invalid_config_hint_refers_to_the_reported_problem() {
        let options = HeadlessRunOptions {
            json: true,
            ..HeadlessRunOptions::default()
        };
        let message = "[HEADLESS_CONFIG_INVALID] 不支持配置版本 99";
        let outcome = fail_outcome(
            &options,
            EXIT_CONFIG_ERROR,
            "HEADLESS_CONFIG_INVALID",
            message,
        );
        assert_eq!(outcome.exit_code, EXIT_CONFIG_ERROR);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是单个 JSON");
        assert_eq!(value["error"]["message"], message);
        let hint = value["error"]["hint"].as_str().expect("错误提示");
        assert!(hint.contains("版本或字段"), "{hint}");
        assert!(!hint.contains("warnings"), "{hint}");
    }

    fn desktop_launch(items: &[&str], is_linux: bool, has_display: bool) -> DesktopLaunch {
        detect_desktop_headless_launch_with_env(&args(items), is_linux, has_display)
    }

    #[test]
    fn desktop_queries_win_before_gui_or_headless() {
        for (items, expected_mode) in [
            (&["-h", "--headless"][..], None),
            (&["--force-gui", "--help"][..], None),
            (&["--config", "serve", "--help"][..], None),
            (
                &["--headless", "--version", "--help"][..],
                Some(HeadlessEntryMode::Serve),
            ),
            (
                &["daemon", "--config", "-h"][..],
                Some(HeadlessEntryMode::Daemon),
            ),
        ] {
            assert!(
                matches!(desktop_launch(items, true, false), DesktopLaunch::Help(mode) if mode == expected_mode),
                "{items:?}"
            );
        }
        assert!(matches!(
            desktop_launch(&["--force-gui", "--headless", "-V"], true, false),
            DesktopLaunch::Version
        ));
    }

    #[test]
    fn version_does_not_hide_missing_option_values_or_launch_gui() {
        for items in [
            &["--config", "--version", "--json"][..],
            &["--headless", "--json", "--log-file", "-V"][..],
            &["daemon", "--bind=", "-V", "--json"][..],
        ] {
            let DesktopLaunch::Headless {
                options: Err(error), ..
            } = desktop_launch(items, false, true)
            else {
                panic!("{items:?}");
            };
            assert!(error.json && error.message.contains("值"), "{error:?}");
        }
    }

    #[test]
    fn desktop_explicit_headless_preserves_options_around_command() {
        let launch = desktop_launch(
            &[
                "--json",
                "--config",
                "serve",
                "--dry-run",
                "--force-gui",
                "daemon",
                "--once",
                "--log-file=-h",
            ],
            true,
            false,
        );
        let DesktopLaunch::Headless {
            automatic: false,
            options: Ok(options),
        } = launch
        else {
            panic!("显式 daemon 应优先：{launch:?}");
        };
        assert_eq!(options.mode, HeadlessEntryMode::Daemon);
        assert_eq!(options.config_path, Some(PathBuf::from("serve")));
        assert_eq!(options.log_file, Some(PathBuf::from("-h")));
        assert!(options.once && options.dry_run && options.json);

        for (items, expected, json) in [
            (&["--bogus", "--json", "--headless"][..], "--bogus", true),
            (&["--config", "--headless", "file"][..], "缺少值", false),
            (
                &["--headless", "--", "--help", "--json"][..],
                "未知参数",
                false,
            ),
        ] {
            let launch = desktop_launch(items, true, false);
            let DesktopLaunch::Headless {
                automatic: false,
                options: Err(error),
            } = launch
            else {
                panic!("{items:?} 应报用法错误：{launch:?}");
            };
            assert!(error.message.contains(expected), "{error:?}");
            assert_eq!(error.json, json);
        }
    }

    #[test]
    fn desktop_display_fallback_keeps_options_and_respects_force_gui() {
        let launch = desktop_launch(&["--config", "serve", "--dry-run"], true, false);
        let DesktopLaunch::Headless {
            automatic: true,
            options: Ok(options),
        } = launch
        else {
            panic!("Linux 无显示时应自动进入无头模式：{launch:?}");
        };
        assert_eq!(options.mode, HeadlessEntryMode::Serve);
        assert!(options.enable_webui && options.enable_daemon);
        assert_eq!(options.config_path, Some(PathBuf::from("serve")));
        assert!(options.dry_run);
        assert!(matches!(
            desktop_launch(&["--bogus"], true, false),
            DesktopLaunch::Headless {
                automatic: true,
                options: Err(_),
            }
        ));
        assert!(matches!(
            desktop_launch(&["--force-gui"], true, false),
            DesktopLaunch::ForceGuiUnavailable
        ));
        for (items, is_linux, has_display) in [
            (&["--force-gui"][..], true, true),
            (&[][..], false, false),
            (&["--", "daemon", "--help"][..], true, true),
        ] {
            assert!(matches!(
                desktop_launch(items, is_linux, has_display),
                DesktopLaunch::Gui
            ));
        }
    }

    fn valid_temp_config(root: &TempDir) -> PathBuf {
        let path = root.path().join("headless.json");
        let settings = HeadlessSettings::default();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&settings).expect("序列化设置"),
        )
        .expect("写入临时配置");
        path
    }

    #[test]
    fn once_dry_run_json_reports_without_touching_hardware() {
        let root = TempDir::new("headless-runner-once-dry-run");
        let config_path = valid_temp_config(&root);
        let mut options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            config_path: Some(config_path.clone()),
            once: true,
            enable_daemon: true,
            dry_run: true,
            json: true,
            program_name: "blushift".to_string(),
            ..HeadlessRunOptions::default()
        };
        let outcome = run_headless_server(&options);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是合法 JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["mode"], "once");
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["enabled"], false);
        assert_eq!(value["webui"], false);
        assert!(value["drives"].as_array().is_some_and(Vec::is_empty));
        assert!(value["actions"].as_array().is_some_and(Vec::is_empty));
        assert_eq!(value["command"], "daemon");
        assert!(value["configPath"]
            .as_str()
            .is_some_and(|path| path.ends_with("headless.json")));

        // 人类模式同样零硬件：只打印摘要。
        options.json = false;
        let human = run_headless_server(&options);
        assert_eq!(human.exit_code, EXIT_OK, "{}", human.stderr);
        assert!(human.stdout.contains("dryRun=true"), "{}", human.stdout);
        assert!(human.stdout.contains("不执行 MakeMKV"), "{}", human.stdout);
    }

    #[test]
    fn once_missing_explicit_config_fails_with_config_io_and_json_envelope() {
        let root = TempDir::new("headless-runner-config-missing");
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            config_path: Some(root.path().join("missing.json")),
            once: true,
            enable_daemon: true,
            dry_run: true,
            json: true,
            program_name: "blushift".to_string(),
            ..HeadlessRunOptions::default()
        };
        let outcome = run_headless_server(&options);
        assert_eq!(outcome.exit_code, EXIT_CONFIG_ERROR, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("结构错误必须是 JSON");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "HEADLESS_CONFIG_IO");
        assert_eq!(value["error"]["exit_code"], EXIT_CONFIG_ERROR);
        assert!(outcome.stderr.contains("HEADLESS_CONFIG_IO"));
    }

    #[test]
    fn webui_report_extracts_urls_and_is_robust_to_empty_status() {
        let report = webui_report(
            &json!({
                "running": true,
                "url": "http://127.0.0.1:17890/",
                "localUrl": "http://127.0.0.1:17890/",
                "lanUrls": ["http://192.168.1.10:17890/"],
                "bindMode": "lan",
                "bindAddress": "0.0.0.0",
                "port": 17890,
            }),
            &HeadlessRunOptions::default(),
        );
        assert!(report.running);
        assert_eq!(report.url.as_deref(), Some("http://127.0.0.1:17890/"));
        assert_eq!(report.lan_urls.len(), 1);
        assert_eq!(report.bind_mode.as_deref(), Some("lan"));
        assert_eq!(report.port, Some(17890));
        assert!(report.token_path.ends_with("webui-settings.json"));

        let empty = webui_report(&Value::Null, &HeadlessRunOptions::default());
        assert!(empty.running, "未知状态时按已启动展示（避免误报未运行）");
        assert!(empty.url.is_none());
        assert!(empty.lan_urls.is_empty());
    }

    #[test]
    fn already_running_outcome_reports_no_cycles_executed() {
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            max_cycles: Some(3),
            json: true,
            ..HeadlessRunOptions::default()
        };
        let logger = RunLogger::new(&options);
        let outcome = already_running_outcome(&options, &logger);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是 JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["alreadyRunning"], true);
        assert_eq!(value["mode"], "alreadyRunning");
        assert_eq!(value["executed"], false);
        assert_eq!(value["cyclesCompleted"], 0);
        assert_eq!(value["maxCycles"], 3);
        assert_eq!(value["webui"], false);
    }

    #[test]
    fn once_report_marks_once_overrides_max_cycles() {
        let root = TempDir::new("headless-runner-once-max-cycles-report");
        let config_path = valid_temp_config(&root);
        let loaded = config::load_settings_strict(&config_path).expect("加载临时配置");
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            once: true,
            max_cycles: Some(5),
            ..HeadlessRunOptions::default()
        };
        let value = once_report(&options, &loaded, &ScanReport::default());
        assert_eq!(value["mode"], "once");
        assert_eq!(value["maxCycles"], 5);
        assert_eq!(value["cyclesCompleted"], 1);
        assert_eq!(value["onceOverridesMaxCycles"], true);
    }

    #[test]
    fn once_report_shows_immediate_actions_and_busy_drive_diagnostics() {
        let options = HeadlessRunOptions {
            once: true,
            dry_run: true,
            ..HeadlessRunOptions::default()
        };
        let settings = HeadlessSettings {
            enabled: true,
            cd_enabled: true,
            output_dir: std::env::temp_dir().display().to_string(),
            start_delay_seconds: 25,
            ..HeadlessSettings::default()
        };
        let loaded = config::LoadedSettings {
            settings,
            path: "synthetic.json".into(),
            warning: None,
        };
        let disc = DiscInfo::new('H', DiscKind::AudioCd)
            .with_size(Some(1234))
            .with_detail("CDFS，已用 READ TOC 复核")
            .into();
        let report = ScanReport {
            drives: vec![
                ScannedDrive {
                    decision: decide_startup_disc(&loaded.settings, &disc, None),
                    disc,
                },
                ScannedDrive {
                    disc: DiscInfo::new('G', DiscKind::Unknown).into(),
                    decision: StartupDecision::Skip {
                        code: "HEADLESS_BUSY",
                        reason: "已有设备租约".to_string(),
                    },
                },
            ],
            scheduled: 0,
        };
        let value = once_report(&options, &loaded, &report);
        assert_eq!(value["drives"][0]["discKind"], "audio_cd");
        assert_eq!(value["drives"][0]["sizeBytes"], 1234);
        assert_eq!(value["drives"][0]["decision"]["delaySeconds"], 0);
        assert_eq!(value["drives"][1]["decision"]["code"], "HEADLESS_BUSY");
        assert_eq!(value["actions"].as_array().unwrap().len(), 1);
        assert_eq!(value["actions"][0]["run"], RunKind::Cd.as_str());
        assert_eq!(value["actions"][0]["delaySeconds"], 0);
        assert_eq!(value["scheduledJobs"], 0);
        assert_eq!(value["executesExternal"], false);
        assert!(human_once_summary(&options, &loaded, &report).contains("立即登记"));
    }

    #[test]
    fn once_exit_status_uses_all_job_results_and_reports_actual_starts() {
        let options = HeadlessRunOptions {
            once: true,
            json: true,
            ..HeadlessRunOptions::default()
        };
        let loaded = config::LoadedSettings {
            settings: HeadlessSettings {
                enabled: true,
                ..HeadlessSettings::default()
            },
            path: "synthetic.json".into(),
            warning: None,
        };
        let snapshot = HeadlessDaemonState::default().snapshot();
        let result = |drive: char, outcome: &str, message: &str, job_id: Option<&str>| {
            HeadlessRunResultDto {
                job_id: job_id.map(str::to_string),
                drive: drive.to_string(),
                mode: "backup".to_string(),
                origin: "startup".to_string(),
                outcome: outcome.to_string(),
                message: message.to_string(),
                destination: None,
                ejected: false,
                eject_error: None,
                finished_at: "2026-12-12T00:00:00Z".to_string(),
            }
        };
        let failure = result(
            'F',
            "failed",
            "[HEADLESS_DISK_SPACE_LOW] 模拟错误详情",
            None,
        );
        let success = result('G', "success", "完成", Some("fake-job-id"));
        let cancellation = result('H', "cancelled", "已取消", None);
        for (results, started, code) in [
            (
                vec![failure, success.clone()],
                1,
                Some("HEADLESS_ONCE_FAILED"),
            ),
            (vec![success], 1, None),
            (vec![cancellation], 0, Some("HEADLESS_ONCE_CANCELLED")),
        ] {
            let last = results.last().unwrap().clone();
            let report = ScanReport {
                scheduled: results.len(),
                drives: results
                    .iter()
                    .map(|result| ScannedDrive {
                        disc: DiscInfo::new(result.drive.chars().next().unwrap(), DiscKind::BluRay)
                            .into(),
                        decision: StartupDecision::Proceed {
                            run: RunKind::Backup,
                            options: None,
                        },
                    })
                    .collect(),
            };
            let outcome = once_execution_outcome(
                &options,
                &loaded,
                &report,
                &snapshot,
                OnceProgress {
                    scheduled: report.scheduled,
                    started,
                    results,
                    last_result: Some(last.clone()),
                },
                false,
            );
            let value: Value = serde_json::from_str(&outcome.stdout).expect("单个完整 JSON 文档");
            assert_eq!(value["ok"], code.is_none());
            assert_eq!(value["scheduledJobs"], report.scheduled);
            assert_eq!(value["results"].as_array().unwrap().len(), report.scheduled);
            assert_eq!(value["startedJobs"], started);
            assert_eq!(value["executesExternal"], started > 0);
            assert_eq!(value["error"]["code"], json!(code));
            assert_eq!(value["lastResult"]["outcome"], last.outcome);
            if code == Some("HEADLESS_ONCE_FAILED") {
                assert_eq!(value["phase"], "failed");
                assert!(
                    value["lastError"]
                        .as_str()
                        .unwrap()
                        .contains("[HEADLESS_DISK_SPACE_LOW]")
                );
            }
            let expected_exit = if code.is_some() {
                EXIT_OPERATION_FAILED
            } else {
                EXIT_OK
            };
            assert_eq!(outcome.exit_code, expected_exit);
        }
    }

    #[test]
    fn once_webhook_wait_obeys_a_shared_deadline_and_stop_signal() {
        assert!(!wait_for_once_webhooks(Duration::ZERO, || true, || false));
        assert!(wait_for_once_webhooks(Duration::ZERO, || false, || false));
        assert!(wait_for_once_webhooks(
            Duration::ZERO,
            || panic!("退出信号优先"),
            || true
        ));
    }

    #[test]
    fn log_line_tolerates_unavailable_output() {
        struct UnavailableOutput(io::ErrorKind);

        impl Write for UnavailableOutput {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(self.0.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(self.0.into())
            }
        }

        for error in [io::ErrorKind::BrokenPipe, io::ErrorKind::InvalidInput] {
            write_log_line(UnavailableOutput(error), "停止轮询");
        }
        let mut log = Vec::new();
        write_log_line(&mut log, "停止轮询");
        assert_eq!(log.as_slice(), "停止轮询\n".as_bytes());
    }

    #[test]
    fn poll_cycles_counts_only_completed_waits() {
        for (limit, stop_after, expected_cycles, expected_waits) in [
            (Some(3), None, 3, 3),
            (Some(3), Some(0), 0, 0),
            (Some(3), Some(3), 2, 3),
            (None, Some(2), 1, 2),
        ] {
            let waits = Cell::new(0);
            let (cycles_completed, interrupted) = poll_cycles(
                limit,
                || stop_after == Some(waits.get()),
                || {
                    assert!(waits.get() < expected_waits);
                    waits.set(waits.get() + 1);
                },
            );
            assert_eq!(waits.get(), expected_waits);
            assert_eq!(cycles_completed, expected_cycles);
            assert_eq!(interrupted, stop_after.is_some());
        }
    }

    #[test]
    fn bounded_dry_run_reports_interruption_without_counting_the_cycle() {
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            max_cycles: Some(1),
            dry_run: true,
            json: true,
            ..HeadlessRunOptions::default()
        };
        let loaded = config::LoadedSettings {
            settings: HeadlessSettings::default(),
            path: PathBuf::from("headless-settings.json"),
            warning: None,
        };
        let logger = RunLogger::new(&options);
        let checked_stop = Cell::new(false);
        let outcome =
            run_bounded_dry_run(&options, &loaded, &logger, || checked_stop.replace(true));
        assert_eq!(outcome.exit_code, EXIT_OK);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是单个 JSON");
        assert_eq!(value["mode"], "maxCycles");
        assert_eq!(value["maxCycles"], 1);
        assert_eq!(value["cyclesCompleted"], 0);
        assert_eq!(value["completed"], false);
        assert_eq!(value["interrupted"], true);
    }

    #[test]
    fn bounded_json_keeps_the_snapshot_from_before_shutdown() {
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            max_cycles: Some(3),
            json: true,
            ..HeadlessRunOptions::default()
        };
        let webui = WebUiReport::default();
        for (cycles_completed, interrupted) in [(3, false), (1, true)] {
            let state = HeadlessDaemonState::default();
            let before = state.snapshot();
            let outcome = finish_long_running(
                &options,
                &webui,
                &state,
                cycles_completed,
                interrupted,
                || {
                    let _ = state.begin_shutdown();
                },
            );
            assert_eq!(outcome.exit_code, EXIT_OK);
            assert!(state.is_shutdown());
            assert_ne!(before.message, state.snapshot().message);
            let value: Value =
                serde_json::from_str(&outcome.stdout).expect("stdout 必须是单个 JSON");
            assert_eq!(value["mode"], "maxCycles");
            assert_eq!(value["maxCycles"], 3);
            assert_eq!(value["cyclesCompleted"], cycles_completed);
            assert_eq!(value["completed"], !interrupted);
            assert_eq!(value["interrupted"], interrupted);
            assert_eq!(value["exited"], true);
            assert_eq!(
                value["headless"],
                json!({"phase": before.phase, "message": before.message, "active": before.active})
            );
        }
    }

    #[test]
    fn once_dry_run_with_log_file_writes_nonempty_log_and_keeps_json_stdout_clean() {
        let root = TempDir::new("headless-runner-once-log-file");
        let config_path = valid_temp_config(&root);
        let log_path = root.path().join("once.log");
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            config_path: Some(config_path),
            once: true,
            enable_daemon: true,
            dry_run: true,
            json: true,
            log_file: Some(log_path.clone()),
            ..HeadlessRunOptions::default()
        };
        let outcome = run_headless_server(&options);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        // P2-A：stdout 必须仍是**单个** JSON 文档（日志行不得混入 stdout）。
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是单个 JSON");
        assert_eq!(value["mode"], "once");
        assert_eq!(value["dryRun"], true);

        let logged = std::fs::read_to_string(&log_path).expect("读取 --log-file 内容");
        assert!(!logged.trim().is_empty(), "--log-file 不得是 0 字节");
        assert!(logged.contains("mode=once"), "{logged}");
        assert!(logged.contains("dryRun=true"), "{logged}");
        assert!(logged.contains("enabled=false"), "{logged}");
        assert!(logged.contains("drives=0"), "{logged}");
    }

    #[test]
    fn bounded_dry_run_with_log_file_writes_nonempty_log() {
        let root = TempDir::new("headless-runner-max-cycles-log-file");
        let config_path = valid_temp_config(&root);
        let log_path = root.path().join("cycles.log");
        let options = HeadlessRunOptions {
            mode: HeadlessEntryMode::Daemon,
            config_path: Some(config_path),
            max_cycles: Some(2),
            dry_run: true,
            json: true,
            log_file: Some(log_path.clone()),
            ..HeadlessRunOptions::default()
        };
        let outcome = run_headless_server(&options);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("stdout 必须是单个 JSON");
        assert_eq!(value["cyclesCompleted"], 2);
        assert_eq!(value["completed"], true);
        assert_eq!(value["interrupted"], false);

        let logged = std::fs::read_to_string(&log_path).expect("读取 --log-file 内容");
        assert!(!logged.trim().is_empty(), "--log-file 不得是 0 字节");
        assert!(logged.contains("cyclesCompleted=2/2"), "{logged}");
    }
}
