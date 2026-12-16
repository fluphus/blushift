//! H1 完整化：托盘 / 关闭到托盘 / Windows 开机自启 / `--autostart` 启动参数。
//!
//! 设计约束（与任务书 H1 一致）：
//! - **托盘**：Tauri 2 `tray-icon` feature + 程序化创建（`Cargo.toml` 开启 feature，无需
//!   `tauri.conf.json` 静态 `trayIcon` 配置），菜单只有「显示主窗口 / 退出」；
//! - **关闭到托盘**：`closeToTray` **默认 false**；开启后关闭主窗口只隐藏（进程、播放器、
//!   Headless 继续运行），退出必须走托盘菜单；托盘创建失败时**回退为正常关闭**，避免把用户
//!   困在无窗口/无托盘的进程里；未开启时完全保持既有「无边框窗口关闭按钮」行为；
//! - **开机自启**：只写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`（无需管理员），
//!   值名 [`RUN_KEY_NAME`]，命令为 `<exe> --autostart`；关闭时删除该值；
//!   **失败只记录日志**（保存设置不因此失败、启动不因此失败）；
//! - **`--autostart`**：启动时隐藏主窗口（托盘可恢复）；托盘不可用时保留窗口显示；
//! - **退出顺序（P1-3①）**：托盘「退出」只调用 `AppHandle::exit(0)`，触发既有
//!   `RunEvent::Exit` 清理（WebUI / Headless / mpv / helper / watcher）。[`shutdown`] 被放在
//!   清理链**最后**：清理期间托盘保持可见，进程不会变成「无窗口、无托盘」的不可见状态；
//!   清理完成后立即 `Shell_NotifyIconW(NIM_DELETE)`（幂等），赶在退出前删除图标。
//! - **幽灵图标永久清理（G1）**：Windows 通知区域以 `(HWND, uID)` 为键，进程被强杀/崩溃时
//!   `RunEvent::Exit` 不执行，死图标会永久残留。托盘创建成功后把 `(pid, hwnd, uid)` 写入
//!   `<data_dir>/data/tray-handles.json`（最多 16 条）；下次启动在创建新托盘前用
//!   `IsWindow + Shell_NotifyIconW(NIM_DELETE)` 跨进程删除死窗口图标（活窗口图标绝不删除）。
//!   本模块不新增任何设备/网络操作。
//!
//! 单元测试只覆盖纯逻辑（命令拼装 / 参数识别 / 注入的 mock 注册表 / 托盘记录存储），
//! **不读写真实注册表、不触碰真实 `%LOCALAPPDATA%\Blushift`**。

use std::path::Path;
#[cfg(any(target_os = "linux", windows, test))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(any(windows, test))]
use serde::{Deserialize, Serialize};
use tauri::Manager;

use blushift_engine::headless_daemon::config::HeadlessSettings;
use blushift_engine::logging;

/// 启动参数：由开机自启项写入，进程启动时识别。
pub(crate) const AUTOSTART_FLAG: &str = "--autostart";
/// HKCU Run 下的值名（同一用户只保留一条 Blushift 启动项）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const RUN_KEY_NAME: &str = "Blushift";
/// HKCU Run 注册表路径。
#[cfg_attr(not(windows), allow(dead_code))]
const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Linux XDG autostart 文件名（`$XDG_CONFIG_HOME/autostart/blushift.desktop`）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const XDG_DESKTOP_FILE_NAME: &str = "blushift.desktop";
/// 托盘图标稳定 id（便于排障；程序只创建一个托盘）。
const TRAY_ID: &str = "blushift-main-tray";
/// 托盘菜单项 id。
pub(crate) const TRAY_SHOW_ID: &str = "blushift-tray-show";
/// 托盘菜单项 id。
pub(crate) const TRAY_QUIT_ID: &str = "blushift-tray-quit";

/// Windows 托盘句柄记录文件的文件名（`%LOCALAPPDATA%\Blushift\data\tray-handles.json`）。
#[cfg(any(windows, test))]
const TRAY_HANDLE_FILE_NAME: &str = "tray-handles.json";
/// 持久化的托盘句柄记录上限（旧记录丢弃；文件被手工塞入超大数组时同样截断）。
#[cfg(any(windows, test))]
const MAX_TRAY_HANDLE_RECORDS: usize = 16;

/// 一条「托盘图标身份」记录：进程崩溃/被强杀后，下一次启动用 `(hwnd, uid)` 跨进程
/// `NIM_DELETE` 老图标（Windows 不会自动清理通知区域图标）。
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TrayHandleRecord {
    pid: u32,
    hwnd: u64,
    uid: u32,
}

/// 进程内 shell 状态（由 `lib.rs` 注册为 Tauri managed state）。
///
/// 原子布尔存热路径标志（窗口关闭回调不读设置文件/磁盘）；托盘句柄只在 Windows 有意义。
#[derive(Debug, Default)]
pub(crate) struct ShellState {
    /// `closeToTray` 当前值（保存设置时立即更新）。
    close_to_tray: AtomicBool,
    /// 托盘是否创建成功（失败时关闭到托盘自动退化为普通关闭）。
    tray_ready: AtomicBool,
    /// 是否已进入退出流程（P1-3①：托盘「退出」只触发一次，清理期间不再拦截窗口关闭）。
    exiting: AtomicBool,
    /// 本进程托盘图标的 Windows `(HWND, uID)`（崩溃后由下一进程清理；退出时防御性删除）。
    #[cfg(windows)]
    live_tray_handle: std::sync::Mutex<Option<(u64, u32)>>,
}

impl ShellState {
    pub(crate) fn set_close_to_tray(&self, enabled: bool) {
        self.close_to_tray.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn close_to_tray(&self) -> bool {
        self.close_to_tray.load(Ordering::Relaxed)
    }

    fn set_tray_ready(&self, ready: bool) {
        self.tray_ready.store(ready, Ordering::Relaxed);
    }

    pub(crate) fn tray_ready(&self) -> bool {
        self.tray_ready.load(Ordering::Relaxed)
    }

    /// 标记「开始退出」；返回 `true` 表示本次是第一个退出请求（重复点击返回 `false`）。
    ///
    /// 用 `swap` 而不是先 `load` 再 `store`：并发点「退出」/关闭窗口时只有一个调用者继续，
    /// 避免清理链被重复触发。`AcqRel` 保证后续 `is_exiting()` 读到标志后也能看到标记前
    /// 的写入（清理阶段的状态）。
    pub(crate) fn begin_exit(&self) -> bool {
        !self.exiting.swap(true, Ordering::AcqRel)
    }

    /// 是否已进入退出流程。
    pub(crate) fn is_exiting(&self) -> bool {
        self.exiting.load(Ordering::Acquire)
    }

    /// 记录本进程托盘图标的 Windows `(HWND, uID)`。
    #[cfg(windows)]
    fn set_live_tray_handle(&self, handle: Option<(u64, u32)>) {
        *self
            .live_tray_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle;
    }

    /// 取出（并清空）托盘句柄：退出清理只删除一次，重复调用返回 `None`。
    #[cfg(windows)]
    fn take_live_tray_handle(&self) -> Option<(u64, u32)> {
        self.live_tray_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// 启动时应用设置（托盘创建 + 关闭到托盘 + 自启同步）的结果。
#[derive(Debug, Clone, Default)]
pub(crate) struct ShellInit {
    /// 托盘是否创建成功（决定 `--autostart` 是否隐藏窗口）。
    pub tray_ready: bool,
    /// 非致命警告（托盘失败 / 注册表失败；调用方只记录日志）。
    pub warning: Option<String>,
}

/// 应用启动：读取设置后初始化托盘/关闭到托盘/自启注册表（全部失败只记录，不阻断启动）。
pub(crate) fn init(app: &tauri::AppHandle, settings: &HeadlessSettings) -> ShellInit {
    let state = app.state::<ShellState>();
    state.set_close_to_tray(settings.close_to_tray);

    let mut warnings: Vec<String> = Vec::new();
    let tray_ready = match setup_tray(app) {
        Ok(()) => {
            state.set_tray_ready(true);
            logging::record_info(
                "shell",
                format!(
                    "托盘已创建（菜单：显示主窗口 / 退出；closeToTray={}）",
                    settings.close_to_tray
                ),
            );
            true
        }
        Err(error) => {
            state.set_tray_ready(false);
            warnings.push(format!(
                "托盘创建失败（关闭到托盘将退化为普通关闭）：{error}"
            ));
            false
        }
    };

    // 启动时只在「启用」状态下修复/刷新 HKCU Run（例如 exe 路径变更）；关闭状态由保存设置时
    // 删除，避免每次普通启动都写注册表，也避免开发调试时把启动项指到临时构建路径。
    if settings.start_on_login {
        if let Err(error) = sync_start_on_login(true) {
            warnings.push(format!("开机自启同步失败（仅记录）：{error}"));
        }
    }

    ShellInit {
        tray_ready,
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    }
}

/// 保存设置后立即生效的部分：`closeToTray`（自启由 `headless_settings_set` 单独同步）。
pub(crate) fn apply_saved_settings(app: &tauri::AppHandle, settings: &HeadlessSettings) {
    let state = app.state::<ShellState>();
    let before = state.close_to_tray();
    state.set_close_to_tray(settings.close_to_tray);
    if before != settings.close_to_tray {
        logging::record_info(
            "shell",
            format!(
                "关闭到托盘已{}（{}）",
                if settings.close_to_tray {
                    "开启"
                } else {
                    "关闭"
                },
                if settings.close_to_tray {
                    "关闭主窗口只隐藏，退出请用托盘菜单「退出」"
                } else {
                    "关闭主窗口按既有行为退出应用"
                }
            ),
        );
    }
}

/// 是否以 `--autostart` 启动（只接受精确参数；`--autostart=1` 不生效）。
pub(crate) fn is_autostart_launch() -> bool {
    let args: Vec<String> = std::env::args().collect();
    has_autostart_flag(args.iter().map(String::as_str))
}

/// 参数列表是否包含 `--autostart`（纯函数；单测覆盖）。
fn has_autostart_flag<'a, I: IntoIterator<Item = &'a str>>(args: I) -> bool {
    args.into_iter().any(|arg| arg.trim() == AUTOSTART_FLAG)
}

/// 窗口关闭事件：`closeToTray` 且托盘可用时阻止关闭并隐藏窗口；否则交给默认行为。
///
/// 返回是否拦截了关闭（便于测试/日志；生产路径由 Tauri 事件分发调用）。
pub(crate) fn handle_close_requested(window: &tauri::Window) -> bool {
    let app = window.app_handle();
    let state = app.state::<ShellState>();
    // P1-3①：退出清理期间绝不能再把窗口隐藏到托盘——此时托盘会在清理末尾删除，
    // 否则用户会得到一个「无窗口、无托盘」的不可见进程，且关闭事件会拖住退出流程。
    if state.is_exiting() {
        return false;
    }
    if !state.close_to_tray() {
        // 默认 false：完全不改变既有窗口关闭行为（无边框窗口按钮照旧退出）。
        return false;
    }
    if !state.tray_ready() {
        // 托盘不可用时隐藏窗口会让用户无法恢复/退出：回退普通关闭并记录。
        logging::record_warn(
            "shell",
            "closeToTray=true 但托盘不可用：本次关闭按正常退出处理（避免无法恢复窗口）",
        );
        return false;
    }
    if let Err(error) = window.hide() {
        logging::record_warn("shell", format!("关闭到托盘失败（按正常关闭处理）：{error}"));
        return false;
    }
    logging::record_info(
        "shell",
        "关闭主窗口：已最小化到托盘（进程/播放器/Headless 继续运行；退出请用托盘菜单「退出」）",
    );
    true
}

/// 显示主窗口（托盘左键/菜单「显示主窗口」）。
pub(crate) fn show_main_window(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        logging::record_warn("shell", "显示主窗口失败：找不到 label=main 的窗口");
        return;
    };
    if let Err(error) = window.show() {
        logging::record_warn("shell", format!("显示主窗口失败：{error}"));
        return;
    }
    let _ = window.unminimize();
    let _ = window.set_focus();
}

/// 隐藏主窗口（`--autostart` 启动时；失败只记录）。
pub(crate) fn hide_main_window(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if let Err(error) = window.hide() {
        logging::record_warn("shell", format!("隐藏主窗口失败：{error}"));
    }
}

/// 退出时显式销毁托盘图标（触发 Windows `Shell_NotifyIconW(NIM_DELETE)`），
/// 防止进程退出后通知区域残留大量死图标直到用户划过托盘才消失。
///
/// 调用时机：**清理链的最后**（`lib.rs` 的 `RunEvent::Exit` 末尾）。清理期间托盘保持可见，
/// 用户不会看到「无窗口、无托盘」的不可见进程；清理完成后立即删除，赶在 `ExitProcess` 前。
///
/// 幂等：第二次调用时内部表中已无该图标，只重复把 `tray_ready` 置 false（无副作用）。
pub(crate) fn shutdown(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<ShellState>() {
        state.set_tray_ready(false);
    }
    // 1) 从 Tauri 内部表摘除并 drop 最后一个引用 → `tray_icon` 的 Drop 执行 NIM_DELETE
    //    （并销毁托盘自己的隐藏 HWND）。`set_visible(false)` 先隐藏，避免删除前短暂闪烁。
    if let Some(tray) = app.remove_tray_by_id(TRAY_ID) {
        let _ = tray.set_visible(false);
        drop(tray);
    }
    // 2) G1：防御性再删一次并清掉持久化记录（Tauri 的 Drop 已删过 → 幂等 no-op）。
    #[cfg(windows)]
    win_tray::delete_recorded_tray_icon(app);
}

/// 创建托盘图标与菜单（只含「显示主窗口 / 退出」；失败返回可读错误，由调用方降级）。
fn setup_tray(app: &tauri::AppHandle) -> Result<(), String> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    // G1：先清理上次异常退出（taskkill /F、Stop-Process -Force、panic=abort、NSIS
    // RmShutdown）留下的幽灵托盘图标：Windows 只在 `NIM_DELETE` 时移除通知区域图标，
    // 进程被强杀时 RunEvent::Exit 不会执行，Explorer 会一直保留死 (hWnd, uID) 直到悬停。
    // 记录中的活窗口图标绝不删除；损坏/缺失的记录文件只按空集合处理，不阻断启动。
    #[cfg(windows)]
    win_tray::purge_dead_tray_icons_from_store();

    let (show_label, quit_label) = crate::language::current(app).tray();
    let show = MenuItem::with_id(app, TRAY_SHOW_ID, show_label, true, None::<&str>)
        .map_err(|error| format!("创建「显示主窗口」菜单项失败：{error}"))?;
    let quit = MenuItem::with_id(app, TRAY_QUIT_ID, quit_label, true, None::<&str>)
        .map_err(|error| format!("创建「退出」菜单项失败：{error}"))?;
    let menu = Menu::with_items(app, &[&show, &quit])
        .map_err(|error| format!("创建托盘菜单失败：{error}"))?;

    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or_else(|| "应用缺少默认窗口图标（tauri.conf bundle.icon），无法创建托盘".to_string())?;

    // 防御：先摘除同 id 的旧托盘（重复初始化/热重启路径），保证同一进程内永远只有一个
    // 托盘图标；drop 时触发 `NIM_DELETE`，不会在通知区域留下重复图标。
    if let Some(existing) = app.remove_tray_by_id(TRAY_ID) {
        let _ = existing.set_visible(false);
        drop(existing);
    }

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("Blushift")
        .menu(&menu)
        // 左键直接显示主窗口；右键/菜单键打开菜单（Windows 习惯）。
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            TRAY_SHOW_ID => show_main_window(app),
            TRAY_QUIT_ID => {
                // P1-3①：退出清理可能持续数秒（PlayerState::stop 最长约 7s、DriveHelper
                // shutdown、watcher 有界等待…）。这里**不先删托盘再 exit**：那会让进程在
                // 清理期间处于「无窗口、无托盘」的不可见状态，用户会以为应用已退出并再次
                // 点托盘（但图标已不在）。托盘保持可见，由 `RunEvent::Exit` 清理链末尾的
                // `shutdown` 统一删除。
                if !app.state::<ShellState>().begin_exit() {
                    logging::record_debug("shell", "托盘菜单：退出已在进行中，忽略重复点击");
                    return;
                }
                logging::record_info(
                    "shell",
                    "托盘菜单：退出应用（将停止 WebUI/Headless/mpv 并释放设备租约）",
                );
                // 触发 RunEvent::ExitRequested/Exit → lib.rs 既有退出清理链。
                app.exit(0);
            }
            other => {
                logging::record_debug("shell", format!("未知托盘菜单项：{other}"));
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)
        .map_err(|error| format!("创建托盘图标失败：{error}"))?;

    app.manage(crate::language::TrayItems(show, quit));

    // G1：记录本进程的托盘身份 (hwnd, uid)。Windows 通知区域图标以 `(hWnd, uID)` 为键；
    // tray-icon 0.25.1 不使用 NIF_GUID，进程被强杀后 Explorer 仍保留该键对应的死图标。
    // 下一次启动先 purge 本文件中的死记录，即可永久消除「多开/强杀后残留多个幽灵图标」。
    #[cfg(windows)]
    win_tray::record_own_tray_handle(app);
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// G1：托盘句柄持久化 + 跨进程幽灵图标清理（纯函数可离线测试；生产仅 Windows 使用）
// ─────────────────────────────────────────────────────────────────────────────

/// 按 `(hwnd, uid)` 删除死窗口的托盘图标，保留活窗口（**绝不**删除活窗口的图标）。
///
/// - `hwnd == 0`：无有效身份，直接丢弃（不算 purge，因为从未注册成功过）；
/// - `is_window_alive(hwnd)`：窗口仍存在 → 保留记录（可能是另一实例/本进程正在运行的托盘）；
/// - 否则调用 `delete_icon(hwnd, uid)` 跨进程 `NIM_DELETE` 并丢弃记录，`purged += 1`
///   （删除失败也丢弃：死图标无法恢复，记录重试只会永久占用上限）。
///
/// 返回 `(保留的记录, 实际清理的死图标数量)`。
#[cfg(any(windows, test))]
fn purge_dead_tray_records(
    records: Vec<TrayHandleRecord>,
    is_window_alive: &dyn Fn(u64) -> bool,
    delete_icon: &mut dyn FnMut(u64, u32) -> bool,
) -> (Vec<TrayHandleRecord>, usize) {
    let mut remaining = Vec::with_capacity(records.len());
    let mut purged = 0usize;
    for record in records {
        if record.hwnd == 0 {
            continue;
        }
        if is_window_alive(record.hwnd) {
            remaining.push(record);
            continue;
        }
        let _ = delete_icon(record.hwnd, record.uid);
        purged += 1;
    }
    (remaining, purged)
}

/// 读取托盘句柄记录（缺失/损坏/权限错误 → 空集合；损坏只记录日志，绝不阻断启动）。
#[cfg(any(windows, test))]
fn load_tray_handle_records(path: &Path) -> Vec<TrayHandleRecord> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            logging::record_debug(
                "shell",
                format!("读取托盘句柄记录失败（按空处理）：{error}"),
            );
            return Vec::new();
        }
    };
    match serde_json::from_slice::<Vec<TrayHandleRecord>>(&bytes) {
        Ok(records) => {
            let mut records = records;
            truncate_oldest_tray_records(&mut records);
            records
        }
        Err(error) => {
            logging::record_warn(
                "shell",
                format!(
                    "托盘句柄记录损坏（按空集合恢复，下次写入会覆盖）：{}；{error}",
                    path.display()
                ),
            );
            Vec::new()
        }
    }
}

/// 只保留最新的 `MAX_TRAY_HANDLE_RECORDS` 条（数组尾部为最新；最旧的先丢弃）。
#[cfg(any(windows, test))]
fn truncate_oldest_tray_records(records: &mut Vec<TrayHandleRecord>) {
    let excess = records.len().saturating_sub(MAX_TRAY_HANDLE_RECORDS);
    if excess > 0 {
        records.drain(0..excess);
    }
}

/// 原子写入托盘句柄记录（同目录临时文件 + `sync_all` + `rename`；失败只记录日志）。
#[cfg(any(windows, test))]
fn write_tray_handle_records(path: &Path, records: &[TrayHandleRecord]) -> Result<(), String> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .ok_or_else(|| format!("托盘句柄记录路径没有父目录：{}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("创建托盘句柄记录目录 {} 失败：{error}", parent.display()))?;
    let json =
        serde_json::to_vec(records).map_err(|error| format!("序列化托盘句柄记录失败：{error}"))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp_path = parent.join(format!(
        ".{TRAY_HANDLE_FILE_NAME}.tmp-{}-{nanos}",
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp_path)?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result.map_err(|error| format!("写入托盘句柄记录 {} 失败：{error}", path.display()))
}

/// 记录一条活托盘的 `(hwnd, uid)`：加载 → 按 `(hwnd, uid)` 去重 → 追加 → 截断 → 原子写。
///
/// 最佳努力：任何错误只记录日志，绝不阻断托盘创建/应用启动。
#[cfg(any(windows, test))]
fn record_live_tray_handle(path: &Path, record: TrayHandleRecord) {
    let mut records = load_tray_handle_records(path);
    records.retain(|existing| !(existing.hwnd == record.hwnd && existing.uid == record.uid));
    records.push(record);
    truncate_oldest_tray_records(&mut records);
    if let Err(error) = write_tray_handle_records(path, &records) {
        logging::record_warn(
            "shell",
            format!("保存托盘句柄记录失败（仅记录，不影响托盘）：{error}"),
        );
    }
}

/// 删除匹配 `(hwnd, uid)` 的记录；命中时原子写回（清空后写 `[]`），未命中不碰文件。
#[cfg(any(windows, test))]
fn remove_tray_handle_record(path: &Path, hwnd: u64, uid: u32) {
    let mut records = load_tray_handle_records(path);
    let before = records.len();
    records.retain(|record| !(record.hwnd == hwnd && record.uid == uid));
    if records.len() == before {
        return;
    }
    if let Err(error) = write_tray_handle_records(path, &records) {
        logging::record_warn("shell", format!("删除托盘句柄记录失败（仅记录）：{error}"));
    }
}

/// 生产路径：`%LOCALAPPDATA%\Blushift\data\tray-handles.json`
/// （便携布局回退由 `PlatformPaths::from_process` 的 `data_dir` 决定；无法解析时为 `None`）。
#[cfg(windows)]
fn tray_handle_store_path() -> Option<PathBuf> {
    blushift_engine::platform::paths::PlatformPaths::from_process()
        .data_dir
        .map(|root| root.join("data").join(TRAY_HANDLE_FILE_NAME))
}

/// G1：Windows 托盘图标跨进程清理（直接 Win32 FFI，不新增 crate 依赖）。
///
/// 只做四件事：
/// 1. `IsWindow` 判断记录里的窗口是否还活着；
/// 2. `Shell_NotifyIconW(NIM_DELETE)` 删除死窗口对应的通知区域图标；
/// 3. `EnumWindows + GetWindowThreadProcessId + GetClassNameW("tray_icon_app")` 找到本进程
///    tray-icon 创建的隐藏窗口；
/// 4. `Shell_NotifyIconGetRect` 在 `uID = 1..=8` 中探测实际 id（tray-icon 0.25.1 的
///    `COUNTER` 从 1 开始；正常只建一个托盘，探测窗口足够覆盖重复初始化）。
#[cfg(windows)]
mod win_tray {
    use std::mem::size_of;

    use tauri::Manager;

    use super::{
        ShellState, TrayHandleRecord, load_tray_handle_records, logging, purge_dead_tray_records,
        record_live_tray_handle, remove_tray_handle_record, tray_handle_store_path,
        write_tray_handle_records,
    };

    /// `Shell_NotifyIconW` 的删除命令。
    const NIM_DELETE: u32 = 2;
    /// `Shell_NotifyIconGetRect` 成功（HRESULT = S_OK）。
    const S_OK: i32 = 0;
    /// tray-icon 0.25.1 创建的隐藏窗口类名（见其 `platform_impl/windows/mod.rs`）。
    const TRAY_WINDOW_CLASS: &str = "tray_icon_app";
    /// `uID` 探测上限（tray-icon 的内部 id 从 1 开始；单托盘应用 8 个足够）。
    const MAX_TRAY_UID_PROBE: u32 = 8;

    /// Windows SDK `NOTIFYICONDATAW` 的 `W`（Unicode）布局。
    ///
    /// 字段名与顺序严格对齐 `shellapi.h`；x86_64 下 `size_of == 976`（Windows 单测断言）。
    #[repr(C)]
    #[allow(non_snake_case, non_camel_case_types)]
    pub(super) struct NOTIFYICONDATAW {
        pub(super) cbSize: u32,
        pub(super) hWnd: isize,
        pub(super) uID: u32,
        pub(super) uFlags: u32,
        pub(super) uCallbackMessage: u32,
        pub(super) hIcon: isize,
        pub(super) szTip: [u16; 128],
        pub(super) dwState: u32,
        pub(super) dwStateMask: u32,
        pub(super) szInfo: [u16; 256],
        pub(super) uTimeoutOrVersion: u32,
        pub(super) szInfoTitle: [u16; 64],
        pub(super) dwInfoFlags: u32,
        pub(super) guidItem: [u8; 16],
        pub(super) hBalloonIcon: isize,
    }

    /// Windows SDK `NOTIFYICONIDENTIFIER`（`Shell_NotifyIconGetRect` 的入参）。
    #[repr(C)]
    #[allow(non_snake_case, non_camel_case_types)]
    pub(super) struct NOTIFYICONIDENTIFIER {
        pub(super) cbSize: u32,
        pub(super) hWnd: isize,
        pub(super) uID: u32,
        pub(super) guidItem: [u8; 16],
    }

    /// Windows SDK `RECT`。
    #[repr(C)]
    #[allow(non_snake_case, non_camel_case_types)]
    pub(super) struct RECT {
        pub(super) left: i32,
        pub(super) top: i32,
        pub(super) right: i32,
        pub(super) bottom: i32,
    }

    #[allow(non_snake_case)]
    mod user32 {
        #[link(name = "user32")]
        unsafe extern "system" {
            pub(super) fn IsWindow(hwnd: isize) -> i32;
            pub(super) fn EnumWindows(
                callback: Option<unsafe extern "system" fn(isize, isize) -> i32>,
                lparam: isize,
            ) -> i32;
            pub(super) fn GetWindowThreadProcessId(hwnd: isize, process_id: *mut u32) -> u32;
            pub(super) fn GetClassNameW(hwnd: isize, class_name: *mut u16, max_count: i32) -> i32;
        }
    }

    #[allow(non_snake_case)]
    mod kernel32 {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            pub(super) fn GetCurrentProcessId() -> u32;
        }
    }

    #[allow(non_snake_case)]
    mod shell32 {
        use super::{NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, RECT};

        #[link(name = "shell32")]
        unsafe extern "system" {
            pub(super) fn Shell_NotifyIconW(message: u32, data: *const NOTIFYICONDATAW) -> i32;
            pub(super) fn Shell_NotifyIconGetRect(
                identifier: *const NOTIFYICONIDENTIFIER,
                icon_rect: *mut RECT,
            ) -> i32;
        }
    }

    /// 窗口句柄是否仍有效（`0` 永远无效：不能拿 `NULL` 去调 `IsWindow` 后误判）。
    pub(super) fn is_window_alive(hwnd: u64) -> bool {
        if hwnd == 0 {
            return false;
        }
        let hwnd = hwnd as usize as isize;
        // SAFETY: IsWindow 接受任意句柄值（无效句柄只返回 FALSE，不解引用）。
        unsafe { user32::IsWindow(hwnd) != 0 }
    }

    /// 跨进程删除通知区域图标：`Shell_NotifyIconW(NIM_DELETE, (hWnd, uID))`。
    ///
    /// 对已删除/无效图标是幂等 no-op（返回 `false`），绝不 panic。
    pub(super) fn delete_notify_icon(hwnd: u64, uid: u32) -> bool {
        if hwnd == 0 {
            return false;
        }
        let mut data: NOTIFYICONDATAW =
            // SAFETY: NOTIFYICONDATAW 是 POD（整数字段 + u16/u8 数组），全零是合法初值；
            // 随后写入 SDK 要求的 cbSize/hWnd/uID。
            unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd as usize as isize;
        data.uID = uid;
        // NIM_DELETE 只用 cbSize/hWnd/uID 定位图标；uFlags 保持 0。
        // SAFETY: data 已按 Windows SDK 布局初始化，cbSize 正确，且调用期间有效。
        unsafe { shell32::Shell_NotifyIconW(NIM_DELETE, &data) != 0 }
    }

    /// 找到本进程由 tray-icon 创建的隐藏窗口（类名 `tray_icon_app`）。
    ///
    /// 只接受 `GetWindowThreadProcessId == GetCurrentProcessId()` 的窗口，绝不误删其它进程
    /// （例如另一用户会话/另一实例）的托盘。
    pub(super) fn find_own_tray_hwnd() -> Option<u64> {
        struct Search {
            process_id: u32,
            found: Option<u64>,
        }

        unsafe extern "system" fn callback(hwnd: isize, lparam: isize) -> i32 {
            // SAFETY: lparam 是 `find_own_tray_hwnd` 传入的 &mut Search，存活到 EnumWindows
            // 同步返回；回调不会跨线程。
            let search = unsafe { &mut *(lparam as *mut Search) };
            let mut process_id = 0u32;
            // SAFETY: process_id 是有效可写指针；hwnd 由系统传入。
            unsafe {
                user32::GetWindowThreadProcessId(hwnd, &mut process_id);
            }
            if process_id != search.process_id {
                return 1;
            }
            let mut class_name = [0u16; 64];
            // SAFETY: 缓冲区指针有效，长度与传入上限一致。
            let len = unsafe {
                user32::GetClassNameW(hwnd, class_name.as_mut_ptr(), class_name.len() as i32)
            };
            if len <= 0 {
                return 1;
            }
            let name = String::from_utf16_lossy(&class_name[..len as usize]);
            if name == TRAY_WINDOW_CLASS {
                search.found = Some(hwnd as usize as u64);
                return 0;
            }
            1
        }

        // SAFETY: GetCurrentProcessId 无参数、无副作用。
        let mut search = Search {
            process_id: unsafe { kernel32::GetCurrentProcessId() },
            found: None,
        };
        // SAFETY: 回调与 Search 在调用期间有效；EnumWindows 同步枚举顶层窗口。
        unsafe {
            user32::EnumWindows(Some(callback), &mut search as *mut Search as isize);
        }
        search.found
    }

    /// 在 `uID = 1..=8` 中探测本进程托盘图标的实际 id（`Shell_NotifyIconGetRect == S_OK`）。
    ///
    /// 探测失败（Explorer 未就绪/图标尚未注册时也可能返回失败）默认 `1`：tray-icon 的
    /// `COUNTER` 从 1 开始，单托盘应用的首个 id 几乎总是 1。
    pub(super) fn detect_tray_uid(hwnd: u64) -> u32 {
        if hwnd == 0 {
            return 1;
        }
        for uid in 1..=MAX_TRAY_UID_PROBE {
            let identifier = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: hwnd as usize as isize,
                uID: uid,
                guidItem: [0u8; 16],
            };
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: identifier/rect 均按 SDK 布局初始化，调用期间有效。
            let result = unsafe { shell32::Shell_NotifyIconGetRect(&identifier, &mut rect) };
            if result == S_OK {
                return uid;
            }
        }
        1
    }

    /// 托盘创建成功后记录本进程身份（内存 + 持久化），供退出/下次启动清理。
    pub(super) fn record_own_tray_handle(app: &tauri::AppHandle) {
        let Some(hwnd) = find_own_tray_hwnd() else {
            logging::record_warn(
                "shell",
                "托盘已创建但未找到 tray_icon_app 窗口：本次无法登记句柄（崩溃后可能残留幽灵图标）",
            );
            return;
        };
        let uid = detect_tray_uid(hwnd);
        if let Some(state) = app.try_state::<ShellState>() {
            state.set_live_tray_handle(Some((hwnd, uid)));
        }
        if let Some(path) = tray_handle_store_path() {
            record_live_tray_handle(
                &path,
                TrayHandleRecord {
                    pid: std::process::id(),
                    hwnd,
                    uid,
                },
            );
        }
        logging::record_debug(
            "shell",
            format!("托盘图标已登记（崩溃后可由下一进程清理）：hwnd=0x{hwnd:x} uid={uid}"),
        );
    }

    /// 退出时防御性删除已登记的托盘图标，并移除持久化记录。
    ///
    /// `remove_tray_by_id` 的 `Drop` 通常已经 `NIM_DELETE` 过；这里重复删除是幂等 no-op，
    /// 覆盖 Tauri 内部表/图标状态异常导致 Drop 未执行的情况。
    pub(super) fn delete_recorded_tray_icon(app: &tauri::AppHandle) {
        let Some(state) = app.try_state::<ShellState>() else {
            return;
        };
        let Some((hwnd, uid)) = state.take_live_tray_handle() else {
            return;
        };
        let deleted = delete_notify_icon(hwnd, uid);
        if let Some(path) = tray_handle_store_path() {
            remove_tray_handle_record(&path, hwnd, uid);
        }
        logging::record_debug(
            "shell",
            format!("托盘退出清理：NIM_DELETE hwnd=0x{hwnd:x} uid={uid} deleted={deleted}"),
        );
    }

    /// 启动时清理上次异常退出留下的死托盘图标；保留活窗口记录并写回剩余记录。
    pub(super) fn purge_dead_tray_icons_from_store() {
        let Some(path) = tray_handle_store_path() else {
            return;
        };
        let records = load_tray_handle_records(&path);
        let original_len = records.len();
        if original_len == 0 {
            return;
        }
        let (remaining, purged) =
            purge_dead_tray_records(records, &|hwnd| is_window_alive(hwnd), &mut |hwnd, uid| {
                delete_notify_icon(hwnd, uid)
            });
        if remaining.len() != original_len {
            if let Err(error) = write_tray_handle_records(&path, &remaining) {
                logging::record_debug(
                    "shell",
                    format!("写回托盘句柄记录失败（忽略，不影响启动）：{error}"),
                );
            }
        }
        if purged > 0 {
            logging::record_info(
                "shell",
                format!(
                    "启动清理：已跨进程删除 {purged} 个上次异常退出残留的幽灵托盘图标\
                     （taskkill /F、崩溃、NSIS RmShutdown 等未走 RunEvent::Exit 的场景）"
                ),
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 开机自启（Windows HKCU Run）
// ─────────────────────────────────────────────────────────────────────────────

/// 自启命令：`"<exe 绝对路径>" --autostart`（带引号，路径含空格也安全）。
pub(crate) fn autostart_command(exe: &Path) -> String {
    format!("\"{}\" {AUTOSTART_FLAG}", exe.display())
}

/// 注册表读写抽象（生产 = HKCU Run；单测 = 内存 mock，**绝不触碰真实注册表**）。
#[cfg_attr(all(target_os = "linux", not(test)), allow(dead_code))]
pub(crate) trait RunKeyStore {
    /// 读取当前值（不存在 → `Ok(None)`）。
    fn read(&self) -> Result<Option<String>, String>;
    /// 写入/覆盖值。
    fn write(&self, command: &str) -> Result<(), String>;
    /// 删除值（不存在视为成功）。
    fn delete(&self) -> Result<(), String>;
}

/// 真实 Windows HKCU Run 实现（非 Windows/Linux 平台返回明确错误，不写任何位置）。
#[cfg(not(target_os = "linux"))]
struct WindowsRunKey;

#[cfg(windows)]
impl RunKeyStore for WindowsRunKey {
    fn read(&self) -> Result<Option<String>, String> {
        use winreg::RegKey;
        use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE};
        match RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY_PATH, KEY_QUERY_VALUE) {
            Ok(key) => Ok(key.get_value::<String, _>(RUN_KEY_NAME).ok()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("无法打开 HKCU Run 注册表项：{error}")),
        }
    }

    fn write(&self, command: &str) -> Result<(), String> {
        use winreg::RegKey;
        use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY_PATH, KEY_SET_VALUE)
            .map_err(|error| format!("无法打开 HKCU Run 注册表项（写入）：{error}"))?;
        key.set_value(RUN_KEY_NAME, &command.to_string())
            .map_err(|error| format!("写入 HKCU Run 启动项失败：{error}"))
    }

    fn delete(&self) -> Result<(), String> {
        use winreg::RegKey;
        use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY_PATH, KEY_SET_VALUE)
            .map_err(|error| format!("无法打开 HKCU Run 注册表项（删除）：{error}"))?;
        match key.delete_value(RUN_KEY_NAME) {
            Ok(()) => Ok(()),
            // 不存在 → 目标状态已满足（关闭自启幂等）。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("删除 HKCU Run 启动项失败：{error}")),
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
impl RunKeyStore for WindowsRunKey {
    fn read(&self) -> Result<Option<String>, String> {
        Err("[SHELL_AUTOSTART_UNSUPPORTED] 当前平台不支持 HKCU Run 开机自启（仅 Windows）".to_string())
    }

    fn write(&self, _command: &str) -> Result<(), String> {
        Err("[SHELL_AUTOSTART_UNSUPPORTED] 当前平台不支持 HKCU Run 开机自启（仅 Windows）".to_string())
    }

    fn delete(&self) -> Result<(), String> {
        Err("[SHELL_AUTOSTART_UNSUPPORTED] 当前平台不支持 HKCU Run 开机自启（仅 Windows）".to_string())
    }
}

/// 按 `startOnLogin` 同步注册表（纯编排，可注入 store；单测不触碰真实注册表）。
///
/// 启用时先读当前值：已是同一命令则**不重复写**（幂等，减少注册表写）；关闭时删除（不存在视为成功）。
#[cfg(any(not(target_os = "linux"), test))]
fn apply_start_on_login_with(
    store: &dyn RunKeyStore,
    enabled: bool,
    exe: &Path,
) -> Result<(), String> {
    if enabled {
        let command = autostart_command(exe);
        if matches!(store.read(), Ok(Some(existing)) if existing == command) {
            return Ok(());
        }
        store.write(&command)
    } else {
        store.delete()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Linux XDG 自动启动（`$XDG_CONFIG_HOME/autostart/blushift.desktop`）
// ─────────────────────────────────────────────────────────────────────────────

/// 解析 Linux autostart 路径（纯函数，便于单测；不读真实环境）。
///
/// 规则（XDG Base Directory Specification）：
/// - `XDG_CONFIG_HOME` 必须是非空**绝对路径**；相对路径/空值忽略；
/// - 否则 `$HOME/.config`；`HOME` 也缺失时返回 `None`；
/// - 文件名固定 `autostart/blushift.desktop`（同一用户只保留一条）。
#[cfg(target_os = "linux")]
fn xdg_autostart_path(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let base = xdg_config_home
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty() && path.is_absolute())
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty() && path.is_absolute())
                .map(|path| path.join(".config"))
        })?;
    Some(base.join("autostart").join(XDG_DESKTOP_FILE_NAME))
}

/// 从环境解析 Linux autostart 路径（生产路径）。
#[cfg(target_os = "linux")]
fn xdg_autostart_path_from_env() -> Result<PathBuf, String> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    xdg_autostart_path(xdg.as_deref(), home.as_deref()).ok_or_else(|| {
        "[SHELL_AUTOSTART_ENV] 无法确定 XDG autostart 路径：XDG_CONFIG_HOME 与 HOME 都未设置\
         （请设置 XDG_CONFIG_HOME=/home/<user>/.config）"
            .to_string()
    })
}

/// `.desktop` 文件内容（Desktop Entry 规范；`Exec=` 值由 [`autostart_command`] 生成）。
#[cfg(target_os = "linux")]
fn desktop_entry_contents(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Blushift\nExec={}\nX-GNOME-Autostart-enabled=true\n",
        autostart_command(exe)
    )
}

/// XDG autostart 存储：把 `RunKeyStore` 语义映射到 `blushift.desktop` 文件。
#[cfg(target_os = "linux")]
struct XdgAutostartStore {
    path: PathBuf,
}

#[cfg(target_os = "linux")]
impl XdgAutostartStore {
    /// 读取 `Exec=` 值（文件缺失 → `Ok(None)`）。
    #[cfg_attr(not(test), allow(dead_code))]
    fn read_exec(&self) -> Result<Option<String>, String> {
        let content = match std::fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "读取 XDG autostart 文件 {} 失败：{error}",
                    self.path.display()
                ));
            }
        };
        Ok(content.lines().find_map(|line| {
            line.strip_prefix("Exec=")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        }))
    }

    /// 原子写入：先写同目录临时文件（`fsync`），再 `rename` 覆盖目标。
    fn write_desktop(&self, exe: &Path) -> Result<(), String> {
        let parent = self.path.parent().ok_or_else(|| {
            format!(
                "[SHELL_AUTOSTART_PATH] autostart 路径没有父目录：{}",
                self.path.display()
            )
        })?;
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "创建 XDG autostart 目录 {} 失败：{error}",
                parent.display()
            )
        })?;
        atomic_write(&self.path, desktop_entry_contents(exe).as_bytes()).map_err(|error| {
            format!(
                "写入 XDG autostart 文件 {} 失败：{error}",
                self.path.display()
            )
        })
    }
}

#[cfg(target_os = "linux")]
impl RunKeyStore for XdgAutostartStore {
    fn read(&self) -> Result<Option<String>, String> {
        self.read_exec()
    }

    fn write(&self, command: &str) -> Result<(), String> {
        // `apply_start_on_login_with` 只传 `autostart_command(exe)`；这里需要从命令反推
        // 可执行文件路径不可靠，因此写接口改为由调用方直接走 `write_desktop`。
        // 兼容 trait 的最小语义：写入一条只含 Exec 的合法 desktop 文件。
        let parent = self.path.parent().ok_or_else(|| {
            format!("autostart 路径没有父目录：{}", self.path.display())
        })?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建 XDG autostart 目录失败：{error}"))?;
        let contents = format!(
            "[Desktop Entry]\nType=Application\nName=Blushift\nExec={command}\n\
             X-GNOME-Autostart-enabled=true\n"
        );
        atomic_write(&self.path, contents.as_bytes())
            .map_err(|error| format!("写入 XDG autostart 文件失败：{error}"))
    }

    fn delete(&self) -> Result<(), String> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "删除 XDG autostart 文件 {} 失败：{error}",
                self.path.display()
            )),
        }
    }
}

/// 原子写文本文件（同目录临时文件 + `fsync` + `rename`）。
#[cfg(target_os = "linux")]
fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp_path = parent.join(format!(
        ".{XDG_DESKTOP_FILE_NAME}.tmp-{}-{nanos}",
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// 同步开机自启（启用写 `<exe> --autostart`，关闭删除）。失败返回可读错误，调用方只记录。
pub(crate) fn sync_start_on_login(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("[SHELL_AUTOSTART] 无法获取当前可执行文件路径：{error}"))?;

    #[cfg(target_os = "linux")]
    {
        let store = XdgAutostartStore {
            path: xdg_autostart_path_from_env()?,
        };
        let result = if enabled {
            store.write_desktop(&exe)
        } else {
            store.delete()
        };
        match &result {
            Ok(()) => {
                if enabled {
                    logging::record_info(
                        "shell",
                        format!(
                            "开机自启已写入 XDG autostart（{} = {:?}；无需管理员）",
                            store.path.display(),
                            autostart_command(&exe)
                        ),
                    );
                } else {
                    logging::record_debug("shell", "开机自启已确保移除（XDG autostart）");
                }
            }
            Err(error) => {
                logging::record_warn("shell", format!("开机自启同步失败（仅记录）：{error}"));
            }
        }
        return result;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let result = apply_start_on_login_with(&WindowsRunKey, enabled, &exe);
        match &result {
            Ok(()) => {
                if enabled {
                    logging::record_info(
                        "shell",
                        format!(
                            "开机自启已写入 HKCU Run（{} = {:?}；无需管理员）",
                            RUN_KEY_NAME,
                            autostart_command(&exe)
                        ),
                    );
                } else {
                    logging::record_debug("shell", "开机自启已确保移除（HKCU Run）");
                }
            }
            Err(error) => {
                logging::record_warn("shell", format!("开机自启同步失败（仅记录）：{error}"));
            }
        }
        result
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（纯函数 / mock 注册表；不创建托盘、不访问真实注册表、不显示窗口）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// 内存注册表（记录最后一次写/删；绝不影响真实 HKCU）。
    #[derive(Default)]
    struct MemoryRunKey {
        value: Mutex<Option<String>>,
        writes: Mutex<u32>,
        deletes: Mutex<u32>,
    }

    impl RunKeyStore for MemoryRunKey {
        fn read(&self) -> Result<Option<String>, String> {
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, command: &str) -> Result<(), String> {
            *self.value.lock().unwrap() = Some(command.to_string());
            *self.writes.lock().unwrap() += 1;
            Ok(())
        }

        fn delete(&self) -> Result<(), String> {
            *self.value.lock().unwrap() = None;
            *self.deletes.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[test]
    fn autostart_command_quotes_exe_and_appends_flag() {
        assert_eq!(
            autostart_command(Path::new(r"C:\Program Files\Blushift\Blushift.exe")),
            r#""C:\Program Files\Blushift\Blushift.exe" --autostart"#
        );
        assert_eq!(
            autostart_command(Path::new(r"D:\apps\blushift.exe")),
            r#""D:\apps\blushift.exe" --autostart"#
        );
    }

    #[test]
    fn autostart_flag_matching_is_exact() {
        assert!(has_autostart_flag(["blushift.exe", "--autostart"]));
        assert!(has_autostart_flag(["--autostart"]));
        assert!(has_autostart_flag([" --autostart "])); // 前导/尾随空白被 trim
        assert!(!has_autostart_flag(["blushift.exe"]));
        assert!(!has_autostart_flag(["--autostart=1"]));
        assert!(!has_autostart_flag(["--autostart-extra"]));
    }

    #[test]
    fn enabling_writes_exe_with_flag_and_disabling_deletes() {
        let store = MemoryRunKey::default();
        let exe = Path::new(r"C:\Program Files\Blushift\Blushift.exe");

        apply_start_on_login_with(&store, true, exe).expect("启用应成功");
        assert_eq!(
            store.read().unwrap().as_deref(),
            Some(r#""C:\Program Files\Blushift\Blushift.exe" --autostart"#)
        );
        assert_eq!(*store.writes.lock().unwrap(), 1);

        // 再次启用幂等：已是同一命令 → 不重复写注册表。
        apply_start_on_login_with(&store, true, exe).expect("重复启用应成功");
        assert_eq!(*store.writes.lock().unwrap(), 1, "相同命令不应重复写");

        apply_start_on_login_with(&store, false, exe).expect("关闭应成功");
        assert!(store.read().unwrap().is_none());
        assert_eq!(*store.deletes.lock().unwrap(), 1);

        // 关闭（不存在）也幂等。
        apply_start_on_login_with(&store, false, exe).expect("重复关闭应成功");
        assert_eq!(*store.deletes.lock().unwrap(), 2);
    }

    #[test]
    fn shell_state_tracks_close_to_tray_and_tray_ready() {
        let state = ShellState::default();
        assert!(!state.close_to_tray(), "默认不拦截关闭");
        assert!(!state.tray_ready(), "默认无托盘");
        state.set_close_to_tray(true);
        state.set_tray_ready(true);
        assert!(state.close_to_tray());
        assert!(state.tray_ready());
        state.set_close_to_tray(false);
        assert!(!state.close_to_tray());
    }

    #[test]
    fn shell_state_begin_exit_is_idempotent() {
        let state = ShellState::default();
        assert!(!state.is_exiting(), "默认不在退出流程");
        assert!(state.begin_exit(), "第一次退出请求必须返回 true");
        assert!(state.is_exiting());
        // 清理期间重复点击「退出」/关闭窗口：只能有一个调用者继续，避免重复触发清理链。
        assert!(!state.begin_exit(), "重复退出请求必须返回 false");
        assert!(!state.begin_exit());
        assert!(state.is_exiting(), "重复请求不得清除退出标志");
    }

    #[test]
    fn purge_dead_tray_records_deletes_only_dead_windows_and_preserves_live() {
        let records = vec![
            // hwnd=0：从未成功注册过的残缺记录 → 直接丢弃，不调用删除。
            TrayHandleRecord {
                pid: 1,
                hwnd: 0,
                uid: 1,
            },
            // 活窗口：必须原样保留，且**绝不**删除它的图标（可能属于另一个实例）。
            TrayHandleRecord {
                pid: 2,
                hwnd: 0x100,
                uid: 7,
            },
            // 死窗口：跨进程 NIM_DELETE 后丢弃。
            TrayHandleRecord {
                pid: 3,
                hwnd: 0x200,
                uid: 9,
            },
        ];
        let is_alive = |hwnd: u64| hwnd == 0x100;
        let mut deleted: Vec<(u64, u32)> = Vec::new();
        let mut delete_icon = |hwnd: u64, uid: u32| {
            deleted.push((hwnd, uid));
            true
        };
        let (remaining, purged) = purge_dead_tray_records(records, &is_alive, &mut delete_icon);
        assert_eq!(
            remaining,
            vec![TrayHandleRecord {
                pid: 2,
                hwnd: 0x100,
                uid: 7,
            }],
            "活窗口记录必须保留"
        );
        assert_eq!(purged, 1, "只统计真正清理的死图标");
        assert_eq!(
            deleted,
            vec![(0x200, 9)],
            "只删除死窗口图标；活窗口与 hwnd=0 都不得调用删除"
        );
    }

    #[test]
    fn tray_handle_store_roundtrip_caps_size_and_recovers_corrupt_json() {
        use crate::test_support::TempDir;

        let temp = TempDir::new("shell-tray-handles");
        let path = temp.path().join("data").join(TRAY_HANDLE_FILE_NAME);

        // 缺失文件 → 空集合（不创建、不报错）。
        assert!(load_tray_handle_records(&path).is_empty());

        // 写入超过上限 → 只保留最新 MAX 条，最旧的被丢弃。
        for index in 0..(MAX_TRAY_HANDLE_RECORDS + 4) {
            record_live_tray_handle(
                &path,
                TrayHandleRecord {
                    pid: 1_000 + index as u32,
                    hwnd: 0x1000 + index as u64,
                    uid: 1,
                },
            );
        }
        let records = load_tray_handle_records(&path);
        assert_eq!(
            records.len(),
            MAX_TRAY_HANDLE_RECORDS,
            "持久化记录必须有上限"
        );
        assert_eq!(
            records.first().map(|record| record.hwnd),
            Some(0x1000 + 4),
            "最旧的记录先被截断"
        );
        assert_eq!(
            records.last().map(|record| record.hwnd),
            Some(0x1000 + 19),
            "最新记录保留"
        );

        // 相同 (hwnd, uid) 去重：不重复增长，并移动到数组末尾（最新）。
        record_live_tray_handle(
            &path,
            TrayHandleRecord {
                pid: 42,
                hwnd: 0x1000 + 5,
                uid: 1,
            },
        );
        let records = load_tray_handle_records(&path);
        assert_eq!(records.len(), MAX_TRAY_HANDLE_RECORDS);
        assert_eq!(
            records
                .iter()
                .filter(|record| record.hwnd == 0x1000 + 5)
                .count(),
            1,
            "相同 (hwnd, uid) 只能有一条记录"
        );
        assert_eq!(records.last().map(|record| record.pid), Some(42));

        // 删除匹配项；不存在的 (hwnd, uid) 不改文件。
        remove_tray_handle_record(&path, 0x1000 + 5, 1);
        let records = load_tray_handle_records(&path);
        assert_eq!(records.len(), MAX_TRAY_HANDLE_RECORDS - 1);
        assert!(records.iter().all(|record| record.hwnd != 0x1000 + 5));
        remove_tray_handle_record(&path, 0xDEAD_BEEF, 99);
        assert_eq!(
            load_tray_handle_records(&path).len(),
            MAX_TRAY_HANDLE_RECORDS - 1,
            "未命中的删除不得改写文件"
        );

        // 删到空 → 写入 `[]`（而不是留下旧内容/损坏文件）。
        for record in load_tray_handle_records(&path) {
            remove_tray_handle_record(&path, record.hwnd, record.uid);
        }
        assert!(load_tray_handle_records(&path).is_empty());
        assert_eq!(
            std::fs::read_to_string(&path).expect("读取空记录文件"),
            "[]"
        );

        // 损坏 JSON → 视为空集合；下一次写入自动恢复为合法数组。
        std::fs::write(&path, b"{ not valid json").expect("写入损坏 JSON");
        assert!(load_tray_handle_records(&path).is_empty());
        record_live_tray_handle(
            &path,
            TrayHandleRecord {
                pid: 7,
                hwnd: 0xCAFE,
                uid: 3,
            },
        );
        assert_eq!(
            load_tray_handle_records(&path),
            vec![TrayHandleRecord {
                pid: 7,
                hwnd: 0xCAFE,
                uid: 3,
            }]
        );

        // 原子写（临时文件 + rename）不得在目标目录留下 `.tmp` 残留。
        let leftovers: Vec<String> = std::fs::read_dir(path.parent().expect("记录目录"))
            .expect("读取记录目录")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "临时文件残留：{leftovers:?}");
    }

    /// G1 Windows 实测：`NOTIFYICONDATAW` 必须与 SDK 的 x86_64 布局一致（cbSize 是
    /// `Shell_NotifyIconW` 的 ABI 约定，错误会被 Explorer 直接拒绝）；空句柄不得误删图标。
    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn win_tray_notifyicondata_layout_and_null_hwnd_check() {
        assert_eq!(
            std::mem::size_of::<win_tray::NOTIFYICONDATAW>(),
            976,
            "NOTIFYICONDATAW 必须匹配 Windows SDK x86_64 布局"
        );
        assert_eq!(
            std::mem::size_of::<win_tray::NOTIFYICONIDENTIFIER>(),
            40,
            "NOTIFYICONIDENTIFIER 必须匹配 Windows SDK x86_64 布局"
        );
        assert!(
            !win_tray::is_window_alive(0),
            "NULL 句柄永远不是有效窗口（禁止误判为活窗口）"
        );
        assert!(
            !win_tray::delete_notify_icon(0, 1),
            "NULL 句柄不得调用/成功执行 NIM_DELETE"
        );
    }

    // ─── Linux XDG autostart（临时目录；绝不触碰真实 $HOME）────────────────────

    #[cfg(target_os = "linux")]
    #[test]
    fn xdg_autostart_path_follows_spec_and_rejects_relative_paths() {
        use std::ffi::OsStr;

        assert_eq!(
            xdg_autostart_path(
                Some(OsStr::new("/tmp/xdg-config")),
                Some(OsStr::new("/home/user"))
            ),
            Some(PathBuf::from("/tmp/xdg-config/autostart/blushift.desktop"))
        );
        // XDG_CONFIG_HOME 为空/相对路径 → 回退 $HOME/.config。
        for invalid in ["", "relative/config"] {
            assert_eq!(
                xdg_autostart_path(Some(OsStr::new(invalid)), Some(OsStr::new("/home/user"))),
                Some(PathBuf::from("/home/user/.config/autostart/blushift.desktop")),
                "XDG_CONFIG_HOME={invalid:?}"
            );
        }
        assert_eq!(xdg_autostart_path(None, None), None);
        assert_eq!(xdg_autostart_path(Some(OsStr::new("")), None), None);
        assert_eq!(
            xdg_autostart_path(None, Some(OsStr::new("relative-home"))),
            None,
            "HOME 也必须是绝对路径"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xdg_store_writes_atomically_and_removes_idempotently() {
        use crate::test_support::TempDir;

        let temp = TempDir::new("shell-xdg");
        let autostart = temp.path().join("autostart");
        let store = XdgAutostartStore {
            path: autostart.join(XDG_DESKTOP_FILE_NAME),
        };
        let exe = Path::new("/opt/Blushift/blushift");

        store.write_desktop(exe).expect("写入 XDG autostart");
        let contents = std::fs::read_to_string(&store.path).expect("读取 desktop 文件");
        assert_eq!(contents, desktop_entry_contents(exe));
        assert!(contents.starts_with("[Desktop Entry]\n"), "{contents}");
        assert!(contents.contains("Type=Application\n"), "{contents}");
        assert!(contents.contains("Name=Blushift\n"), "{contents}");
        assert!(
            contents.contains("Exec=\"/opt/Blushift/blushift\" --autostart\n"),
            "{contents}"
        );
        assert!(
            contents.contains("X-GNOME-Autostart-enabled=true\n"),
            "{contents}"
        );
        assert_eq!(
            store.read().expect("读取 Exec"),
            Some("\"/opt/Blushift/blushift\" --autostart".to_string())
        );
        // 原子写（临时文件 + rename）不得在目标目录留下 .tmp 残留。
        let leftovers: Vec<String> = std::fs::read_dir(&autostart)
            .expect("autostart 目录")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "临时文件残留：{leftovers:?}");

        store.delete().expect("删除 desktop 文件");
        assert!(!store.path.exists());
        store.delete().expect("重复删除必须幂等");
        assert_eq!(store.read().expect("缺失文件读取"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xdg_store_apply_start_on_login_is_idempotent() {
        use crate::test_support::TempDir;

        let temp = TempDir::new("shell-xdg-apply");
        let store = XdgAutostartStore {
            path: temp.path().join(XDG_DESKTOP_FILE_NAME),
        };
        let exe = Path::new("/usr/bin/blushift");
        apply_start_on_login_with(&store, true, exe).expect("启用自启");
        let first = std::fs::read_to_string(&store.path).expect("desktop 文件");
        apply_start_on_login_with(&store, true, exe).expect("重复启用应幂等");
        assert_eq!(
            std::fs::read_to_string(&store.path).expect("desktop 文件"),
            first,
            "相同命令不得重写为不同内容"
        );
        apply_start_on_login_with(&store, false, exe).expect("关闭自启");
        assert!(!store.path.exists());
    }
}
