//! Single-source-of-truth capability registry.
//!
//! One table decides whether a command exists for the desktop GUI, the WebUI, the CLI and
//! the headless daemon. GUI-only abilities are marked unavailable with an actionable Chinese
//! reason instead of failing at call time with `command_not_allowed`.

use std::collections::BTreeMap;

use serde::Serialize;

/// Host that serves a capability snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostKind {
    /// Desktop GUI host.
    DesktopGui,
    /// Browser WebUI host.
    WebUi,
    /// One-shot command line.
    Cli,
    /// Long-running headless daemon.
    HeadlessDaemon,
}

impl HostKind {
    /// Stable string id (JSON / logs).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DesktopGui => "desktop_gui",
            Self::WebUi => "webui",
            Self::Cli => "cli",
            Self::HeadlessDaemon => "headless_daemon",
        }
    }
}

/// One capability row (`&'static` fields, so the registry can be a constant slice).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilitySpec {
    pub id: &'static str,
    pub group: &'static str,
    pub desktop_gui: bool,
    pub webui: bool,
    pub cli: bool,
    pub headless: bool,
    pub mutating: bool,
    pub confirm_required: bool,
    pub unavailable_reason: &'static str,
}

const fn cap(
    id: &'static str,
    group: &'static str,
    desktop_gui: bool,
    webui: bool,
    cli: bool,
    headless: bool,
    mutating: bool,
    confirm_required: bool,
    unavailable_reason: &'static str,
) -> CapabilitySpec {
    CapabilitySpec {
        id,
        group,
        desktop_gui,
        webui,
        cli,
        headless,
        mutating,
        confirm_required,
        unavailable_reason,
    }
}

const PLAYER_GUI_ONLY: &str = "播放器仅桌面 GUI 可用（需要本地 mpv 进程）";
const PREVIEW_GUI_ONLY: &str = "菜单对照窗口仅供桌面应用使用，浏览器直接预览已有截图";
const CAPTURE_GUI_ONLY: &str = "菜单截图仅桌面 GUI 可用（需要本地播放器画面）";
const OCR_INSTALL_GUI_ONLY: &str = "OCR 模型安装仅桌面 GUI 可用";
const DRIVE_GUI_ONLY: &str = "驱动控制仅 Windows 桌面 GUI 可用";
const MAKEMKV_GUI_ONLY: &str = "MakeMKV 固件/注册/raw 操作仅桌面 GUI 可用";
const DEPS_GUI_ONLY: &str = "依赖安装仅桌面 GUI 可用（需要本地文件写入/提权）";
const DIALOG_GUI_ONLY: &str = "原生文件对话框仅桌面 GUI 可用";
const OPEN_DIR_GUI_ONLY: &str = "打开本地目录仅桌面 GUI 可用";
const LOGS_GUI_ONLY: &str = "日志导出/清理仅桌面 GUI 可用（本地文件操作）";
const WEBUI_HOST_GUI_ONLY: &str = "WebUI 宿主控制仅桌面 GUI 可用";
const ARCHIVE_DELETE_GUI_ONLY: &str = "归档删除仅桌面 GUI 可用";
const PS3_GUI_ONLY: &str = "此 PlayStation IPC 仅桌面 GUI 可用";
const CD_CALIBRATION_GUI_ONLY: &str = "CD 校准向导仅桌面 GUI 可用";
const SCSI_GUI_ONLY: &str = "SCSI 直通探测仅 Windows 桌面 GUI 可用";
const DRIVE_SELF_TEST_GUI_ONLY: &str = "光驱自检仅 Windows 桌面 GUI 可用";
// ---- P1-7：补齐 build_app! 注册的桌面专用 Tauri 命令 ---------------------------------
const AUTO_UPDATE_GUI_ONLY: &str =
    "自动更新（KEYDB/DriveOffsets）仅桌面 GUI 可用（需要本机文件写入与设置状态）";
const CD_METADATA_GUI_ONLY: &str =
    "CD 元数据查询/设置仅桌面 GUI 可用（需要本地抓轨会话、外网请求与设置文件）";
const CD_LYRICS_GUI_ONLY: &str = "歌词查询/导入/设置仅桌面 GUI 可用（需要读取本机文件与写设置）";
const DEPS_UPDATE_GUI_ONLY: &str =
    "依赖更新检查/KEYDB 状态仅桌面 GUI 可用（需要本机文件写入与后台任务）";
const VENDOR_LINK_GUI_ONLY: &str = "官方获取入口仅桌面 GUI 可用（需要交给本机默认浏览器打开）";
const MPV_CUSTOM_GUI_ONLY: &str =
    "mpv 自定义设置/导入/冒烟测试仅桌面 GUI 可用（需要本机 mpv 进程与配置目录）";
const MAKEMKV_DETAILS_GUI_ONLY: &str =
    "MakeMKV 驱动器详情仅桌面 GUI 可用（需要本机 makemkvcon 进程）";
const PLATFORM_CONFIG_GUI_ONLY: &str =
    "平台支持配置/路径扫描仅桌面 GUI 可用（需要本机文件系统与设置文件）";
const WEBUI_STATUS_GUI_ONLY: &str = "WebUI 宿主设置/状态仅桌面 GUI 可用（监听器运行在桌面进程内）";
const TMDB_SETTINGS_GUI_ONLY: &str =
    "TMDB 设置写入仅桌面 GUI 可用（密钥本机 DPAPI 加密保存，不回传明文）";
const APP_RESOLVE_GUI_ONLY: &str = "本机路径/环境解析仅桌面 GUI 可用（返回桌面进程的安装路径）";
const DRIVE_INFO_GUI_ONLY: &str =
    "光驱标准信息/驱动器详情仅 Windows 桌面 GUI 可用（需要本机 SCSI 设备访问）";

/// The complete capability registry. Order is stable and used by CLI listings.
pub const REGISTRY: &[CapabilitySpec] = &[
    // ---- WebUI read / shared commands -------------------------------------------------
    cap("app_info", "app", true, true, false, true, false, false, ""),
    cap(
        "probe_environment",
        "app",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "deps_status",
        "deps",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "disc_list_drives",
        "disc",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "disc_lease_snapshot",
        "disc",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "makemkv_cli_drives",
        "makemkv",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "cd_list_drives",
        "cd",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "cd_tool_status",
        "cd",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "cd_probe_toc",
        "cd",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "disc_probe_drive",
        "disc",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "disc_list_titles",
        "disc",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "disc_probe_status",
        "disc",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "makemkv_rip_status",
        "makemkv",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "cd_job_status",
        "cd",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "makemkv_backup_status",
        "makemkv",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "headless_settings_get",
        "headless",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "capture_history_list",
        "history",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "capture_history_check",
        "history",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "headless_status",
        "headless",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "drive_mode_settings_get",
        "drive",
        true,
        true,
        false,
        false,
        false,
        false,
        "",
    ),
    cap(
        "makemkv_cli_settings_get",
        "makemkv",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "player_status",
        "player",
        true,
        true,
        false,
        false,
        false,
        false,
        "",
    ),
    cap(
        "logs_tail",
        "logs",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "archive_list",
        "archive",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "archive_get",
        "archive",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "host_capabilities",
        "app",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "chapter_scan",
        "chapter",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "chapter_ocr",
        "chapter",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "chapter_preview",
        "chapter",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "chapter_tool_status",
        "chapter",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "chapter_ocr_engine_status",
        "chapter",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "bgm_search",
        "bgm",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "bgm_subject",
        "bgm",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "bgm_episodes",
        "bgm",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "tmdb_settings_get",
        "tmdb",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "tmdb_search",
        "tmdb",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "tmdb_movie",
        "tmdb",
        true,
        true,
        false,
        true,
        false,
        false,
        "",
    ),
    cap(
        "tmdb_tv_search",
        "tmdb",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "tmdb_tv_details",
        "tmdb",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "tmdb_tv_season",
        "tmdb",
        true,
        true,
        true,
        true,
        false,
        false,
        "",
    ),
    cap(
        "webui_media_handoff",
        "webui",
        true,
        true,
        false,
        false,
        false,
        false,
        "",
    ),
    // ---- WebUI write (mutating, explicit confirmation) --------------------------------
    cap(
        "makemkv_rip_start",
        "makemkv",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "makemkv_rip_cancel",
        "makemkv",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "makemkv_backup_start",
        "makemkv",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "makemkv_backup_cancel",
        "makemkv",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "disc_probe_cancel",
        "disc",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "disc_eject_tray",
        "disc",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "disc_close_tray",
        "disc",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "cd_rip_start",
        "cd",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "cd_rip_cancel",
        "cd",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "headless_settings_set",
        "headless",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "headless_resolve_review",
        "headless",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "capture_history_write_nfos",
        "history",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "capture_history_forget",
        "history",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "headless_run_now",
        "headless",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "headless_cancel",
        "headless",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "archive_update",
        "archive",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "archive_set_cover",
        "archive",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "archive_refresh_cover",
        "archive",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "archive_record",
        "archive",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "chapter_ai_save_key",
        "chapter",
        true,
        true,
        false,
        false,
        true,
        true,
        "仅限用户主动操作",
    ),
    cap(
        "chapter_ai_forget_key",
        "chapter",
        true,
        true,
        false,
        false,
        true,
        true,
        "仅限用户主动操作",
    ),
    cap(
        "chapter_ai_models",
        "chapter",
        true,
        true,
        true,
        false,
        true,
        true,
        "仅限用户主动操作",
    ),
    cap(
        "chapter_ai_ocr",
        "chapter",
        true,
        true,
        true,
        false,
        true,
        true,
        "仅限用户主动操作",
    ),
    cap(
        "chapter_apply",
        "chapter",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "chapter_mkv_split",
        "chapter",
        true,
        true,
        true,
        true,
        true,
        true,
        "",
    ),
    cap(
        "chapter_mkv_split_cancel",
        "chapter",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "bgm_write_sidecar",
        "bgm",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    cap(
        "tmdb_apply",
        "tmdb",
        true,
        true,
        false,
        true,
        true,
        true,
        "",
    ),
    // ---- Desktop GUI only ------------------------------------------------------------
    cap(
        "player_start",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "player_stop",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "player_discnav",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "player_get_property",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "player_set_property",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "player_loadfile",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "player_screenshot",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "player_plan_local_media",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        PLAYER_GUI_ONLY,
    ),
    cap(
        "chapter_capture_menu",
        "chapter",
        true,
        false,
        false,
        false,
        false,
        false,
        CAPTURE_GUI_ONLY,
    ),
    cap(
        "chapter_preview_window",
        "chapter",
        true,
        false,
        false,
        false,
        false,
        false,
        PREVIEW_GUI_ONLY,
    ),
    cap(
        "chapter_preview_current",
        "chapter",
        true,
        false,
        false,
        false,
        false,
        false,
        PREVIEW_GUI_ONLY,
    ),
    cap(
        "chapter_ocr_install_models",
        "chapter",
        true,
        false,
        false,
        false,
        false,
        false,
        OCR_INSTALL_GUI_ONLY,
    ),
    cap(
        "chapter_ocr_cancel_install",
        "chapter",
        true,
        false,
        false,
        false,
        false,
        false,
        OCR_INSTALL_GUI_ONLY,
    ),
    cap(
        "drive_helper_status",
        "drive",
        true,
        false,
        false,
        false,
        false,
        false,
        DRIVE_GUI_ONLY,
    ),
    cap(
        "drive_mode_probe",
        "drive",
        true,
        false,
        false,
        false,
        false,
        false,
        DRIVE_GUI_ONLY,
    ),
    cap(
        "drive_mode_apply",
        "drive",
        true,
        false,
        false,
        false,
        false,
        false,
        DRIVE_GUI_ONLY,
    ),
    cap(
        "drive_mode_settings_set",
        "drive",
        true,
        false,
        false,
        false,
        false,
        false,
        DRIVE_GUI_ONLY,
    ),
    cap(
        "makemkv_firmware_run",
        "makemkv",
        true,
        false,
        false,
        false,
        false,
        false,
        MAKEMKV_GUI_ONLY,
    ),
    cap(
        "makemkv_reg",
        "makemkv",
        true,
        false,
        false,
        false,
        false,
        false,
        MAKEMKV_GUI_ONLY,
    ),
    cap(
        "makemkv_raw",
        "makemkv",
        true,
        false,
        false,
        false,
        false,
        false,
        MAKEMKV_GUI_ONLY,
    ),
    cap(
        "makemkv_cli_settings_set",
        "makemkv",
        true,
        false,
        false,
        false,
        false,
        false,
        MAKEMKV_GUI_ONLY,
    ),
    cap(
        "makemkv_cli_run_cancel",
        "makemkv",
        true,
        false,
        false,
        false,
        false,
        false,
        MAKEMKV_GUI_ONLY,
    ),
    cap(
        "chapter_set_tool_directory",
        "chapter",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_install",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_cancel_install",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_deploy_libmmbd",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_keydb_update",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_keydb_restore",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_set_update_channel",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_install_latest",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "deps_rollback",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_GUI_ONLY,
    ),
    cap(
        "shell_set_language",
        "app",
        true,
        false,
        false,
        false,
        false,
        false,
        "仅桌面主窗口可更改托盘和预览窗口语言",
    ),
    cap(
        "dialog_pick_file",
        "dialog",
        true,
        false,
        false,
        false,
        false,
        false,
        DIALOG_GUI_ONLY,
    ),
    cap(
        "dialog_pick_folder",
        "dialog",
        true,
        false,
        false,
        false,
        false,
        false,
        DIALOG_GUI_ONLY,
    ),
    cap(
        "open_output_dir",
        "dialog",
        true,
        false,
        false,
        false,
        false,
        false,
        OPEN_DIR_GUI_ONLY,
    ),
    cap(
        "logs_export",
        "logs",
        true,
        false,
        false,
        false,
        false,
        false,
        LOGS_GUI_ONLY,
    ),
    cap(
        "logs_clear",
        "logs",
        true,
        false,
        false,
        false,
        false,
        false,
        LOGS_GUI_ONLY,
    ),
    cap(
        "logs_open_dir",
        "logs",
        true,
        false,
        false,
        false,
        false,
        false,
        LOGS_GUI_ONLY,
    ),
    cap(
        "webui_settings_set",
        "webui",
        true,
        false,
        false,
        false,
        false,
        false,
        WEBUI_HOST_GUI_ONLY,
    ),
    cap(
        "webui_start",
        "webui",
        true,
        false,
        false,
        false,
        false,
        false,
        WEBUI_HOST_GUI_ONLY,
    ),
    cap(
        "webui_stop",
        "webui",
        true,
        false,
        false,
        false,
        false,
        false,
        WEBUI_HOST_GUI_ONLY,
    ),
    cap(
        "webui_open_panel",
        "webui",
        true,
        false,
        false,
        false,
        false,
        false,
        WEBUI_HOST_GUI_ONLY,
    ),
    cap(
        "archive_delete",
        "archive",
        true,
        false,
        false,
        false,
        false,
        false,
        ARCHIVE_DELETE_GUI_ONLY,
    ),
    cap(
        "ps_disc_probe",
        "ps",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "ps_disc_workflow_run",
        "ps",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "ps3_probe_drive",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "ps3_workflow_run",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "ps3_decrypt_iso",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "ps3_export_game",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "ps3_task_cancel",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "cd_calibration_start",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_CALIBRATION_GUI_ONLY,
    ),
    cap(
        "cd_calibration_apply",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_CALIBRATION_GUI_ONLY,
    ),
    cap(
        "cd_calibration_clear",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_CALIBRATION_GUI_ONLY,
    ),
    cap(
        "cd_auto_calibrate",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_CALIBRATION_GUI_ONLY,
    ),
    cap(
        "disc_title_thumbnails",
        "disc",
        true,
        true,
        false,
        false,
        false,
        false,
        "",
    ),
    cap(
        "disc_title_thumbnail_cancel",
        "disc",
        true,
        true,
        false,
        false,
        false,
        false,
        "",
    ),
    cap(
        "scsi_probe_drive",
        "scsi",
        true,
        false,
        false,
        false,
        false,
        false,
        SCSI_GUI_ONLY,
    ),
    cap(
        "drive_self_test",
        "scsi",
        true,
        false,
        false,
        false,
        false,
        false,
        DRIVE_SELF_TEST_GUI_ONLY,
    ),
    // ---- P1-7：build_app! generate_handler! 中此前漏登记的桌面命令 ---------------------
    cap(
        "auto_update",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        AUTO_UPDATE_GUI_ONLY,
    ),
    cap(
        "cd_calibration_cancel",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_CALIBRATION_GUI_ONLY,
    ),
    cap(
        "cd_calibration_result",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_CALIBRATION_GUI_ONLY,
    ),
    cap(
        "cd_calibration_status",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_CALIBRATION_GUI_ONLY,
    ),
    cap(
        "cd_lookup_metadata",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_METADATA_GUI_ONLY,
    ),
    cap(
        "cd_lookup_metadata_candidate",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_METADATA_GUI_ONLY,
    ),
    cap(
        "cd_lookup_metadata_platform_url",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_METADATA_GUI_ONLY,
    ),
    cap(
        "cd_lookup_metadata_release",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_METADATA_GUI_ONLY,
    ),
    cap(
        "cd_lyrics_import",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_LYRICS_GUI_ONLY,
    ),
    cap(
        "cd_lyrics_lookup",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_LYRICS_GUI_ONLY,
    ),
    cap(
        "cd_lyrics_settings_get",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_LYRICS_GUI_ONLY,
    ),
    cap(
        "cd_lyrics_settings_set",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_LYRICS_GUI_ONLY,
    ),
    cap(
        "cd_metadata_settings_get",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_METADATA_GUI_ONLY,
    ),
    cap(
        "cd_metadata_settings_set",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_METADATA_GUI_ONLY,
    ),
    cap(
        "cd_search_metadata",
        "cd",
        true,
        false,
        false,
        false,
        false,
        false,
        CD_METADATA_GUI_ONLY,
    ),
    cap(
        "deps_check_updates",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_UPDATE_GUI_ONLY,
    ),
    cap(
        "deps_keydb_status",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        DEPS_UPDATE_GUI_ONLY,
    ),
    cap(
        "drive_standard_info",
        "drive",
        true,
        false,
        false,
        false,
        false,
        false,
        DRIVE_INFO_GUI_ONLY,
    ),
    cap(
        "makemkv_drive_details",
        "makemkv",
        true,
        false,
        false,
        false,
        false,
        false,
        MAKEMKV_DETAILS_GUI_ONLY,
    ),
    cap(
        "mpv_custom_import_config",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        MPV_CUSTOM_GUI_ONLY,
    ),
    cap(
        "mpv_custom_settings_get",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        MPV_CUSTOM_GUI_ONLY,
    ),
    cap(
        "mpv_custom_settings_set",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        MPV_CUSTOM_GUI_ONLY,
    ),
    cap(
        "mpv_custom_smoke_test",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        MPV_CUSTOM_GUI_ONLY,
    ),
    cap(
        "open_vendor_link",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        VENDOR_LINK_GUI_ONLY,
    ),
    cap(
        "platform_support_config_get",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PLATFORM_CONFIG_GUI_ONLY,
    ),
    cap(
        "platform_support_config_set",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PLATFORM_CONFIG_GUI_ONLY,
    ),
    cap(
        "probe_environment_lines",
        "app",
        true,
        false,
        false,
        false,
        false,
        false,
        APP_RESOLVE_GUI_ONLY,
    ),
    cap(
        "ps3_scan_path",
        "ps3",
        true,
        false,
        false,
        false,
        false,
        false,
        PS3_GUI_ONLY,
    ),
    cap(
        "resolve_jre_home",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        APP_RESOLVE_GUI_ONLY,
    ),
    cap(
        "resolve_mpv_path",
        "player",
        true,
        false,
        false,
        false,
        false,
        false,
        APP_RESOLVE_GUI_ONLY,
    ),
    cap(
        "episode_write_nfos",
        "metadata",
        true,
        false,
        false,
        false,
        false,
        false,
        "请在桌面端核对剧集并写入分集 NFO。",
    ),
    cap(
        "tmdb_settings_set",
        "tmdb",
        true,
        false,
        false,
        false,
        false,
        false,
        TMDB_SETTINGS_GUI_ONLY,
    ),
    cap(
        "vendor_links",
        "deps",
        true,
        false,
        false,
        false,
        false,
        false,
        VENDOR_LINK_GUI_ONLY,
    ),
    cap(
        "webui_settings_get",
        "webui",
        true,
        false,
        false,
        false,
        false,
        false,
        WEBUI_STATUS_GUI_ONLY,
    ),
    cap(
        "webui_status",
        "webui",
        true,
        false,
        false,
        false,
        false,
        false,
        WEBUI_STATUS_GUI_ONLY,
    ),
    // ---- CLI capabilities ------------------------------------------------------------
    cap("probe", "probe", false, false, true, true, false, false, ""),
    cap("rip", "makemkv", false, false, true, true, true, true, ""),
    cap("export", "export", false, false, true, true, true, true, ""),
    cap("tools", "app", false, false, true, true, false, false, ""),
    cap("paths", "app", false, false, true, true, false, false, ""),
    cap(
        "capabilities",
        "app",
        false,
        false,
        true,
        true,
        false,
        false,
        "",
    ),
    cap("schema", "app", false, false, true, true, false, false, ""),
    cap(
        "config_validate",
        "headless",
        false,
        false,
        true,
        true,
        false,
        false,
        "",
    ),
];

/// Find a capability by id.
pub fn find(id: &str) -> Option<&'static CapabilitySpec> {
    REGISTRY.iter().find(|spec| spec.id == id)
}

/// Whether the WebUI may call this command at all.
pub fn is_webui_allowed(id: &str) -> bool {
    find(id).is_some_and(|spec| spec.webui)
}

/// Whether this is a mutating WebUI command.
pub fn is_webui_mutating(id: &str) -> bool {
    find(id).is_some_and(|spec| spec.webui && spec.mutating)
}

/// Whether the WebUI business layer must explicitly confirm this write command (page dialog).
///
/// This is not the HTTP transport header: every WebUI IPC POST (including read-only commands)
/// still requires `X-Blushift-Confirm: true`.
pub fn is_webui_confirm_required(id: &str) -> bool {
    find(id).is_some_and(|spec| spec.webui && spec.confirm_required)
}

/// Serialisable per-command availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandAvailabilityDto {
    pub id: &'static str,
    pub group: &'static str,
    pub available: bool,
    pub mutating: bool,
    pub confirm_required: bool,
    pub unavailable_reason: Option<&'static str>,
}

/// Convenience feature flags derived from the registry for a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostFeatureFlagsDto {
    pub playback: bool,
    pub menu_capture: bool,
    pub drive_control: bool,
    pub deps_install: bool,
    pub native_dialog: bool,
    pub external_media_handoff: bool,
    /// Read-only title thumbnails rendered by the host from headless frames (`thumb://event`).
    pub title_thumbnails: bool,
    pub chapter_tools: bool,
    pub mkv_split: bool,
    /// Host implements these split modes. Actual tool availability is per installation.
    pub mkv_split_flac: bool,
    pub mkv_split_subtitles: bool,
    pub mkv_split_true_hd_preroll: bool,
    pub metadata_scrape: bool,
}

/// Capability snapshot for a host (camelCase JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostCapabilitiesDto {
    pub host: &'static str,
    pub commands: BTreeMap<String, CommandAvailabilityDto>,
    pub features: HostFeatureFlagsDto,
}

fn fallback_reason(host: HostKind) -> &'static str {
    match host {
        HostKind::DesktopGui => "此能力不适用于桌面 GUI",
        HostKind::WebUi => "此能力未对 WebUI 开放（桌面端专用或 CLI 专用）",
        HostKind::Cli => "此能力不适用于 CLI（交互式桌面功能）",
        HostKind::HeadlessDaemon => "此能力不适用于 headless daemon",
    }
}

fn available_for(spec: &CapabilitySpec, host: HostKind) -> bool {
    match host {
        HostKind::DesktopGui => spec.desktop_gui,
        HostKind::WebUi => spec.webui,
        HostKind::Cli => spec.cli,
        HostKind::HeadlessDaemon => spec.headless,
    }
}

fn features_for(host: HostKind) -> HostFeatureFlagsDto {
    let desktop = matches!(host, HostKind::DesktopGui);
    let webui = matches!(host, HostKind::WebUi);
    HostFeatureFlagsDto {
        playback: desktop,
        menu_capture: desktop,
        drive_control: desktop,
        deps_install: desktop,
        native_dialog: desktop,
        external_media_handoff: desktop || webui,
        // Server-rendered headless frame thumbnails are read-only and safe for browsers.
        title_thumbnails: desktop || webui,
        // Chapter scan/apply and MKV split are available on every host.
        chapter_tools: true,
        mkv_split: true,
        mkv_split_flac: true,
        mkv_split_subtitles: true,
        mkv_split_true_hd_preroll: true,
        metadata_scrape: desktop || webui || matches!(host, HostKind::HeadlessDaemon),
    }
}

/// Build the capability snapshot for one host.
pub fn snapshot_for_host(host: HostKind) -> HostCapabilitiesDto {
    let mut commands = BTreeMap::new();
    for spec in REGISTRY {
        let available = available_for(spec, host);
        commands.insert(
            spec.id.to_string(),
            CommandAvailabilityDto {
                id: spec.id,
                group: spec.group,
                available,
                mutating: spec.mutating,
                confirm_required: spec.confirm_required,
                unavailable_reason: if available {
                    None
                } else if spec.unavailable_reason.is_empty() {
                    Some(fallback_reason(host))
                } else {
                    Some(spec.unavailable_reason)
                },
            },
        );
    }
    HostCapabilitiesDto {
        host: host.as_str(),
        commands,
        features: features_for(host),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEBUI_READ_IDS: &[&str] = &[
        "app_info",
        "probe_environment",
        "deps_status",
        "disc_list_drives",
        "disc_lease_snapshot",
        "makemkv_cli_drives",
        "cd_list_drives",
        "cd_tool_status",
        "cd_probe_toc",
        "disc_probe_drive",
        "disc_list_titles",
        "disc_probe_status",
        "disc_title_thumbnails",
        "disc_title_thumbnail_cancel",
        "makemkv_rip_status",
        "cd_job_status",
        "makemkv_backup_status",
        "headless_settings_get",
        "headless_status",
        "capture_history_list",
        "capture_history_check",
        "drive_mode_settings_get",
        "makemkv_cli_settings_get",
        "player_status",
        "logs_tail",
        "archive_list",
        "archive_get",
        "host_capabilities",
        "chapter_scan",
        "chapter_ocr",
        "chapter_preview",
        "chapter_tool_status",
        "chapter_ocr_engine_status",
        "bgm_search",
        "bgm_subject",
        "bgm_episodes",
        "tmdb_settings_get",
        "tmdb_search",
        "tmdb_movie",
        "tmdb_tv_search",
        "tmdb_tv_details",
        "tmdb_tv_season",
        "webui_media_handoff",
    ];

    const WEBUI_WRITE_IDS: &[&str] = &[
        "makemkv_rip_start",
        "makemkv_rip_cancel",
        "makemkv_backup_start",
        "makemkv_backup_cancel",
        "disc_probe_cancel",
        "disc_eject_tray",
        "disc_close_tray",
        "cd_rip_start",
        "cd_rip_cancel",
        "headless_settings_set",
        "headless_run_now",
        "headless_resolve_review",
        "capture_history_forget",
        "capture_history_write_nfos",
        "headless_cancel",
        "archive_update",
        "archive_set_cover",
        "archive_refresh_cover",
        "archive_record",
        "chapter_ai_save_key",
        "chapter_ai_forget_key",
        "chapter_ai_models",
        "chapter_ai_ocr",
        "chapter_apply",
        "chapter_mkv_split",
        "chapter_mkv_split_cancel",
        "bgm_write_sidecar",
        "tmdb_apply",
    ];

    #[test]
    fn registry_ids_are_unique() {
        let mut ids: Vec<&str> = REGISTRY.iter().map(|spec| spec.id).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total, "duplicate capability id in REGISTRY");
        assert!(total > 100, "registry unexpectedly small: {total}");
    }

    #[test]
    fn webui_read_set_is_consistent() {
        for spec in REGISTRY.iter().filter(|spec| spec.webui && !spec.mutating) {
            assert!(
                WEBUI_READ_IDS.contains(&spec.id),
                "{} is a WebUI read command but missing from the read set",
                spec.id
            );
        }
        for id in WEBUI_READ_IDS {
            let spec = find(id).unwrap_or_else(|| panic!("missing WebUI read capability {id}"));
            assert!(spec.webui, "{id} must be WebUI-visible");
            assert!(!spec.mutating, "{id} is a read command and must not mutate");
        }
    }

    #[test]
    fn webui_write_set_is_consistent_and_requires_confirmation() {
        for spec in REGISTRY.iter().filter(|spec| spec.webui && spec.mutating) {
            assert!(
                WEBUI_WRITE_IDS.contains(&spec.id),
                "{} is a WebUI write command but missing from the write set",
                spec.id
            );
            assert!(
                spec.confirm_required,
                "{} is a WebUI write command and must require confirmation",
                spec.id
            );
        }
        for id in WEBUI_WRITE_IDS {
            let spec = find(id).unwrap_or_else(|| panic!("missing WebUI write capability {id}"));
            assert!(spec.webui, "{id} must be WebUI-visible");
            assert!(spec.mutating, "{id} must be mutating");
            assert!(spec.confirm_required, "{id} must require confirmation");
        }
    }

    #[test]
    fn desktop_only_commands_have_actionable_reasons() {
        for spec in REGISTRY
            .iter()
            .filter(|spec| spec.desktop_gui && !spec.webui)
        {
            assert!(
                !spec.unavailable_reason.is_empty(),
                "desktop-only command {} must explain why WebUI cannot use it",
                spec.id
            );
            assert!(
                !spec.mutating,
                "desktop-only {} must not be WebUI mutating",
                spec.id
            );
            assert!(
                !is_webui_allowed(spec.id),
                "desktop-only {} must not be WebUI allowed",
                spec.id
            );
            assert!(!is_webui_confirm_required(spec.id));
        }
    }

    #[test]
    fn gui_only_commands_are_not_cli_or_headless() {
        for spec in REGISTRY
            .iter()
            .filter(|spec| spec.desktop_gui && !spec.webui && spec.id.starts_with("player_"))
        {
            assert!(!spec.cli, "{} must not be a CLI command", spec.id);
            assert!(!spec.headless, "{} must not be a headless command", spec.id);
        }
    }

    #[test]
    fn cli_capabilities_exist() {
        for id in [
            "probe",
            "rip",
            "export",
            "chapter_scan",
            "chapter_apply",
            "chapter_mkv_split",
            "tools",
            "paths",
            "capabilities",
            "schema",
            "config_validate",
        ] {
            let spec = find(id).unwrap_or_else(|| panic!("missing CLI capability {id}"));
            assert!(spec.cli, "{id} must be a CLI command");
        }
        assert!(is_webui_mutating("chapter_mkv_split"));
        assert!(is_webui_confirm_required("chapter_apply"));
        assert!(!is_webui_allowed("player_start"));
        assert!(!is_webui_mutating("chapter_scan"));
    }

    /// P1-7：`app/src-tauri/src/lib.rs` 的 `build_app!`/`generate_handler!` 已注册、
    /// 但此前未进入 REGISTRY 的 34 个桌面命令。
    const DESKTOP_TAURI_COMMANDS_ADDED_BY_P1_7: &[&str] = &[
        "auto_update",
        "cd_calibration_cancel",
        "cd_calibration_result",
        "cd_calibration_status",
        "cd_lookup_metadata",
        "cd_lookup_metadata_candidate",
        "cd_lookup_metadata_platform_url",
        "cd_lookup_metadata_release",
        "cd_lyrics_import",
        "cd_lyrics_lookup",
        "cd_lyrics_settings_get",
        "cd_lyrics_settings_set",
        "cd_metadata_settings_get",
        "cd_metadata_settings_set",
        "cd_search_metadata",
        "deps_check_updates",
        "deps_keydb_status",
        "drive_standard_info",
        "makemkv_drive_details",
        "mpv_custom_import_config",
        "mpv_custom_settings_get",
        "mpv_custom_settings_set",
        "mpv_custom_smoke_test",
        "open_vendor_link",
        "platform_support_config_get",
        "platform_support_config_set",
        "probe_environment_lines",
        "ps3_scan_path",
        "resolve_jre_home",
        "resolve_mpv_path",
        "tmdb_settings_set",
        "vendor_links",
        "webui_settings_get",
        "webui_status",
    ];

    #[test]
    fn desktop_tauri_commands_are_registered_as_desktop_only() {
        assert_eq!(DESKTOP_TAURI_COMMANDS_ADDED_BY_P1_7.len(), 34);
        for id in DESKTOP_TAURI_COMMANDS_ADDED_BY_P1_7 {
            let spec = find(id).unwrap_or_else(|| panic!("missing Tauri capability {id}"));
            assert!(
                spec.desktop_gui,
                "{id} must be available on the desktop GUI"
            );
            assert!(!spec.webui, "{id} must stay WebUI-unavailable");
            assert!(!spec.cli, "{id} is not a one-shot CLI command");
            assert!(!spec.headless, "{id} is not a headless daemon command");
            assert!(
                !spec.unavailable_reason.is_empty(),
                "{id} must explain why WebUI/CLI/headless cannot use it"
            );
        }
    }

    #[test]
    fn shell_language_never_changes_a_remote_session() {
        let spec = find("shell_set_language").expect("desktop language command");
        assert!(spec.desktop_gui && !spec.webui && !spec.cli && !spec.headless);
        assert!(!is_webui_allowed(spec.id));
    }

    #[test]
    fn vision_calls_require_explicit_user_actions_and_never_run_in_automation() {
        for id in [
            "chapter_ai_save_key",
            "chapter_ai_forget_key",
            "chapter_ai_models",
            "chapter_ai_ocr",
        ] {
            let spec = find(id).unwrap();
            assert!(spec.desktop_gui && spec.webui && !spec.headless);
            assert!(is_webui_mutating(id) && is_webui_confirm_required(id));
            assert_eq!(
                spec.cli,
                matches!(id, "chapter_ai_models" | "chapter_ai_ocr")
            );
        }
    }

    #[test]
    fn detached_chapter_preview_does_not_expand_webui_access() {
        for id in ["chapter_preview_window", "chapter_preview_current"] {
            let spec = find(id).expect("desktop preview command");
            assert!(spec.desktop_gui);
            assert!(!spec.webui && !spec.cli && !spec.headless && !spec.mutating);
            assert!(!is_webui_allowed(id));
        }
        assert!(is_webui_allowed("chapter_preview"));
    }

    #[test]
    fn playstation_workflows_and_cancel_stay_desktop_only() {
        for id in [
            "ps_disc_probe",
            "ps_disc_workflow_run",
            "ps3_probe_drive",
            "ps3_workflow_run",
            "ps3_task_cancel",
        ] {
            let spec = find(id).expect("PlayStation desktop command");
            assert!(spec.desktop_gui);
            assert!(!spec.webui && !spec.cli && !spec.headless);
            assert!(!is_webui_allowed(id));
        }
    }

    #[test]
    fn webui_title_thumbnails_are_read_only_and_enabled() {
        for id in ["disc_title_thumbnails", "disc_title_thumbnail_cancel"] {
            let spec = find(id).unwrap_or_else(|| panic!("missing capability {id}"));
            assert!(
                spec.desktop_gui,
                "{id} must stay available on the desktop GUI"
            );
            assert!(spec.webui, "{id} must be available to the WebUI");
            assert!(!spec.cli, "{id} is a GUI/WebUI command");
            assert!(!spec.headless, "{id} is not a headless daemon command");
            assert!(!spec.mutating, "{id} only renders read-only frames");
            assert!(!spec.confirm_required, "{id} must not require confirmation");
            assert!(spec.unavailable_reason.is_empty());
            assert!(is_webui_allowed(id));
            assert!(!is_webui_mutating(id));
            assert!(!is_webui_confirm_required(id));
        }
    }

    #[test]
    fn disc_tray_commands_are_mutating_confirmed_and_shared() {
        for id in ["disc_eject_tray", "disc_close_tray"] {
            let spec = find(id).unwrap_or_else(|| panic!("missing capability {id}"));
            assert_eq!(spec.group, "disc");
            assert!(
                spec.desktop_gui,
                "{id} must be available on the desktop GUI"
            );
            assert!(spec.webui, "{id} must be available to the WebUI");
            assert!(!spec.cli, "{id} must not be a one-shot CLI command");
            assert!(
                spec.headless,
                "{id} must be available to the headless daemon"
            );
            assert!(spec.mutating, "{id} changes drive state");
            assert!(spec.confirm_required, "{id} must require confirmation");
            assert!(spec.unavailable_reason.is_empty());
            assert!(is_webui_allowed(id));
            assert!(is_webui_mutating(id));
            assert!(is_webui_confirm_required(id));
        }

        let desktop = snapshot_for_host(HostKind::DesktopGui);
        assert!(desktop.commands["disc_eject_tray"].available);
        assert!(desktop.commands["disc_close_tray"].available);
        let webui = snapshot_for_host(HostKind::WebUi);
        assert!(webui.commands["disc_eject_tray"].confirm_required);
        assert!(webui.commands["disc_close_tray"].confirm_required);
        let cli = snapshot_for_host(HostKind::Cli);
        assert!(!cli.commands["disc_eject_tray"].available);
        assert!(!cli.commands["disc_close_tray"].available);
    }

    #[test]
    fn snapshot_is_camel_case_and_matches_host_flags() {
        let snapshot = snapshot_for_host(HostKind::WebUi);
        assert_eq!(snapshot.host, "webui");
        assert!(snapshot.features.playback == false);
        assert!(snapshot.features.external_media_handoff);
        assert!(snapshot.features.title_thumbnails);
        assert!(snapshot.features.chapter_tools);
        assert!(snapshot.features.mkv_split);

        let value = serde_json::to_value(&snapshot).expect("serialize snapshot");
        assert_eq!(value["host"], "webui");
        assert_eq!(value["features"]["titleThumbnails"], true);
        assert!(value["commands"]["disc_title_thumbnails"]["available"].as_bool() == Some(true));
        assert!(value["commands"]["disc_title_thumbnails"]["confirmRequired"].is_boolean());
        assert!(value["commands"]["app_info"]["available"].as_bool() == Some(true));
        assert!(value["commands"]["app_info"]["confirmRequired"].is_boolean());
        assert!(
            value["commands"]["player_start"]["unavailableReason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())
        );
        assert!(value["features"]["menuCapture"].is_boolean());

        let cli = snapshot_for_host(HostKind::Cli);
        assert!(cli.commands["probe"].available);
        assert!(cli.commands["schema"].available);
        assert!(cli.commands["config_validate"].available);
        assert!(!cli.commands["makemkv_rip_start"].available);
        assert_eq!(cli.host, "cli");
        assert!(!cli.features.playback);
        assert!(!cli.features.title_thumbnails);
        assert!(
            snapshot_for_host(HostKind::DesktopGui)
                .features
                .title_thumbnails
        );
        assert!(
            !snapshot_for_host(HostKind::HeadlessDaemon)
                .features
                .title_thumbnails
        );
        assert_eq!(HostKind::DesktopGui.as_str(), "desktop_gui");
        assert_eq!(HostKind::HeadlessDaemon.as_str(), "headless_daemon");
    }
}
