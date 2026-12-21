//! Blushift —— Blu-ray / UHD / DVD playback + ripping, CD audio ripping.
//!
//! 桌面 shell 只保留 Tauri/GTK/WebView2 适配层：
//! - [`tauri_commands`]：统一内核 `blushift_engine::commands` / `player` / `chapter_menu` /
//!   `video_meta` / `platforms` / `headless_daemon` / `webui` 的**薄命令包装**（命令名与参数名
//!   与历史 Tauri IPC 完全一致；阻塞命令进 blocking 线程池）；
//! - [`shell`]：托盘 / 关闭到托盘 / 开机自启 / `--autostart`（含 Wave G1 的 Windows 幽灵
//!   托盘图标跨进程清理）；
//! - [`dialog`]：原生文件/目录选择器；
//! - [`archive`]：quarantine 的档案盒（只存在于桌面 crate，通过 `ArchiveHook` 注入 WebUI，
//!   **绝不**进入 `blushift-engine` / headless / CLI）。
//!
//! 运行期由 [`blushift_engine::EngineRuntime`] 统一持有播放器、抓取、CD、Headless、平台任务
//! 与事件总线；本文件只负责：
//! 1. 创建 Tauri app、管理 `Arc<EngineRuntime>` 与桌面 [`shell::ShellState`]；
//! 2. 把引擎事件桥接到 Tauri `Emitter`（前端 `listen` 契约不变）；
//! 3. 注入桌面 `HostHooks`（档案盒 + 托盘/自启设置联动）；
//! 4. 在 `RunEvent::Exit` 先调用运行时统一 shutdown，**最后**删除托盘图标（Wave G1 顺序）。
//!
//! 退出清理：Tauri 2 退出事件循环走 `std::process::exit`，不会执行 `State` 的 `Drop`；因此
//! 必须在 `RunEvent::Exit` 里同步停止 mpv / helper / watcher / WebUI 并释放设备租约。

mod archive;
mod chapter_credentials;
mod chapter_preview;
mod dialog;
mod language;
mod shell;
mod tauri_commands;

#[cfg(test)]
mod test_support;

// R45：提权 helper 可执行文件（`src/bin/blushift-drive-helper.rs`）与后续 preflight 需要复用
// 同一套 scsi 协议；统一内核已成为唯一实现，这里保留 crate 级 re-export 兼容旧引用。
pub use blushift_engine::platform;
pub use blushift_engine::scsi;

use std::sync::Arc;

use blushift_engine::EngineRuntime;
use blushift_engine::headless_daemon;
use blushift_engine::logging;
use blushift_engine::webui;
use tauri::{Emitter, Manager};

/// 构建 Tauri app 的宏：公共命令清单只写一份（debug/release 共用），可选追加构建专属命令
/// （如仅 debug 注册的 `mpv_smoke_test`、`archive_seed_demo`），避免两份 `generate_handler!`
/// 列表漂移。`generate_handler!` 的返回类型无法写成 `let handler = ...` 绑定，必须直接作为
/// `invoke_handler` 实参（闭包类型推断），因此宏里一次完成整条构建链。
macro_rules! build_app {
    ($builder:expr $(, $extra:path)* $(,)?) => {
        $builder
            .invoke_handler(tauri::generate_handler![
                tauri_commands::app_info,
                language::shell_set_language,
                // 原生文件/目录选择器（Win32 通用对话框；取消返回 null；不执行命令/不读写文件）
                tauri_commands::dialog_pick_file,
                tauri_commands::dialog_pick_folder,
                tauri_commands::probe_environment,
                tauri_commands::probe_environment_lines,
                tauri_commands::resolve_mpv_path,
                tauri_commands::resolve_jre_home,
                // R82：mpv 自定义能力（自定义 mpv 路径 + 配置目录 + 附加参数；启动前冒烟/
                // 失败回退，设置持久化到 %LOCALAPPDATA%\Blushift\mpv-settings.json）
                tauri_commands::mpv_custom_settings_get,
                tauri_commands::mpv_custom_settings_set,
                tauri_commands::mpv_custom_smoke_test,
                // 导入用户 mpv.conf 到 %LOCALAPPDATA%\Blushift\mpv-config\mpv.conf
                // （只复制文件；覆盖前备份 .bak-<时间>；不执行/不解析脚本）
                tauri_commands::mpv_custom_import_config,
                tauri_commands::disc_list_drives,
                // 托盘弹出/收回（显式盘符 + 每盘 probe 租约；Windows/Linux 标准控制码）
                tauri_commands::disc_eject_tray,
                tauri_commands::disc_close_tray,
                tauri_commands::disc_probe_drive,
                // R78：多驱并发状态（每盘设备租约快照；纯内存、不访问设备）
                tauri_commands::disc_lease_snapshot,
                tauri_commands::scsi_probe_drive,
                tauri_commands::deps_status,
                tauri_commands::deps_install,
                tauri_commands::deps_cancel_install,
                tauri_commands::deps_deploy_libmmbd,
                // R68：依赖更新检查 + 可选 latest 实验频道（显式确认/兼容性冒烟/回滚）
                tauri_commands::deps_check_updates,
                tauri_commands::deps_set_update_channel,
                tauri_commands::deps_install_latest,
                tauri_commands::deps_rollback,
                // R74：KEYDB 一键更新（在线社区库/本地 zip 导入/恢复备份；只写 %APPDATA%\aacs）
                tauri_commands::deps_keydb_status,
                tauri_commands::deps_keydb_update,
                tauri_commands::deps_keydb_restore,
                // R75：非随包分发依赖的官方获取入口（deps-lock 单一 URL 真值源；
                // 只允许 HTTPS + 域名白名单，交给系统默认浏览器；不下载/不静默安装）
                tauri_commands::vendor_links,
                tauri_commands::open_vendor_link,
                // R116：全局日志页（环形内存 + JSONL 持久化；导出/清空/打开目录）。
                tauri_commands::logs_tail,
                tauri_commands::logs_export,
                tauri_commands::logs_clear,
                tauri_commands::logs_open_dir,
                // 通用「用资源管理器打开输出目录」：只接受已存在的目录（拒绝文件/可执行文件），
                // 分段结果/导出目录等复用；打开失败返回 [OPEN_DIR_FAILED]。
                tauri_commands::open_output_dir,
                // R45：驱动模式（UAC helper 会话；status/probe 只读、apply 需显式 confirm）
                tauri_commands::drive_helper_status,
                tauri_commands::drive_mode_probe,
                tauri_commands::drive_mode_apply,
                // R115：驱动模式设置（播放档/抓取档/PureRead；默认=当前策略；
                // 持久化到 %LOCALAPPDATA%\Blushift\drive-mode-settings.json，原子写/损坏回退）
                tauri_commands::drive_mode_settings_get,
                tauri_commands::drive_mode_settings_set,
                // R48：本地文件/ISO/BDMV 播放规划（只读路径校验，不启动 mpv；参数交给 player_start）
                tauri_commands::player_plan_local_media,
                // R55：CD 抓轨（探测/元数据/抓轨/取消/状态/工具检查；进度走 cd://event）
                tauri_commands::cd_list_drives,
                tauri_commands::cd_probe_toc,
                tauri_commands::cd_lookup_metadata,
                // R89：MusicBrainz 多候选 release 选择 + CD 元数据源设置
                // （候选/选择重取曲目/自动查询开关；设置持久化到
                // %LOCALAPPDATA%\Blushift\cd-metadata-settings.json）
                tauri_commands::cd_lookup_metadata_release,
                // R90/R91：其他来源候选详情 + 按名称搜索（iTunes album/song；Discogs）
                tauri_commands::cd_lookup_metadata_candidate,
                tauri_commands::cd_search_metadata,
                // R92：实验性平台 URL 源（默认关 + 每次解析风险确认；只公开 GET）
                tauri_commands::cd_lookup_metadata_platform_url,
                tauri_commands::cd_metadata_settings_get,
                tauri_commands::cd_metadata_settings_set,
                // R107：可选歌词源 LRCLIB（默认关闭；仅个人使用，不内置歌词库）
                tauri_commands::cd_lyrics_settings_get,
                tauri_commands::cd_lyrics_settings_set,
                tauri_commands::cd_lyrics_lookup,
                tauri_commands::cd_lyrics_import,
                // R108：Bangumi（bgm.tv）单源刮削（用户显式搜索/应用才联网；封面有界
                // 下载 dataUrl 预览 + NFO/JSON/poster sidecar；不重新封装 MKV）
                tauri_commands::bgm_search,
                tauri_commands::bgm_subject,
                tauri_commands::bgm_write_sidecar,
                // R108/E1：动画本篇章节列表（/v0/episodes?type=0；最多 2 页 200 话）
                tauri_commands::bgm_episodes,
                // R136：TMDB 影视刮削（BD/DVD；用户显式搜索/应用才联网；密钥本机
                // DPAPI 加密保存、不回传明文；有界下载海报 dataUrl + Kodi movie NFO）
                tauri_commands::tmdb_search,
                tauri_commands::tmdb_movie,
                tauri_commands::tmdb_apply,
                tauri_commands::tmdb_settings_get,
                tauri_commands::tmdb_settings_set,
                // E1：TMDB 电视剧搜索/详情/单季集列表（复用同一 DPAPI 密钥与限流；
                // 不下载封面，轻量快速）
                tauri_commands::tmdb_tv_search,
                tauri_commands::tmdb_tv_details,
                tauri_commands::tmdb_tv_season,
                tauri_commands::episode_write_nfos,
                tauri_commands::cd_tool_status,
                // R93：KEYDB / DriveOffsets 自动更新框架（默认 off；设置/状态/立即检查/
                // 导入官方 bin/回滚；后台 blocking，失败保留旧数据）
                tauri_commands::auto_update,
                tauri_commands::cd_rip_start,
                tauri_commands::cd_rip_cancel,
                tauri_commands::cd_job_status,
                // R94：读偏移校准向导（实验性；AccurateRip 参考盘半自动 + 手动候选；
                // 进度走 cdcal://event；结果永不自动应用，写设置需 confirm=true）
                tauri_commands::cd_calibration_start,
                tauri_commands::cd_calibration_cancel,
                tauri_commands::cd_calibration_result,
                tauri_commands::cd_calibration_status,
                tauri_commands::cd_calibration_apply,
                tauri_commands::cd_calibration_clear,
                // R114：读偏移自动校准（优先级 fallback + 落盘缓存）
                tauri_commands::cd_auto_calibrate,
                // R58：BD/DVD 抓取（MakeMKV 标题探测/抓取/取消/状态；进度走 bdrip://event）
                tauri_commands::disc_list_titles,
                // R61：探测取消（进度走 discprobe://event）
                tauri_commands::disc_probe_cancel,
                // R124：多盘并行标题探测状态（活动 probes 列表；纯内存、不访问设备）
                tauri_commands::disc_probe_status,
                // R110：抓取页逐轨画面缩略图（单 mpv 会话抽帧 + 缓存 + 设备租约；
                // 进度走 thumb://event；物理盘抽帧期间持有 playback 租约）
                tauri_commands::disc_title_thumbnails,
                tauri_commands::disc_title_thumbnail_cancel,
                tauri_commands::makemkv_rip_start,
                tauri_commands::makemkv_rip_cancel,
                tauri_commands::makemkv_rip_status,
                // R79：MakeMKV 全 CLI 能力（隐藏 list / backup / f=sdftool / reg / raw /
                // 全局开关设置；f/reg/raw 必须 confirmRisk=true；备份进度走
                // makemkvbackup://event）
                tauri_commands::makemkv_cli_drives,
                // R130：MakeMKV CLI 驱动器详情（只读 f -l + f -d <drive> --info）
                tauri_commands::makemkv_drive_details,
                tauri_commands::drive_standard_info,
                // R135：SCSI SEND DIAGNOSTIC 驱动器自检（只读；有界超时；不支持是正常分支）
                tauri_commands::drive_self_test,
                tauri_commands::makemkv_cli_settings_get,
                tauri_commands::makemkv_cli_settings_set,
                tauri_commands::makemkv_cli_run_cancel,
                tauri_commands::makemkv_firmware_run,
                tauri_commands::makemkv_reg,
                tauri_commands::makemkv_raw,
                tauri_commands::makemkv_backup_start,
                tauri_commands::makemkv_backup_cancel,
                tauri_commands::makemkv_backup_status,
                // H1：Headless 自动抓取（设置/状态/立即试运行/取消；插盘由 watcher 触发，
                // 默认 dryRun=true：只记录不启动；真实模式需用户在高级页显式关闭 dry-run）。
                tauri_commands::headless_settings_get,
                tauri_commands::headless_settings_set,
                tauri_commands::headless_status,
                tauri_commands::headless_run_now,
                tauri_commands::headless_resolve_review,
                tauri_commands::capture_history_list,
                tauri_commands::capture_history_check,
                tauri_commands::capture_history_forget,
                tauri_commands::capture_history_write_nfos,
                tauri_commands::headless_cancel,
                // A0 档案盒：抓取终态落库（同 jobId 幂等、同盘归并 capture）+ 列表/详情/编辑/
                // 封面/删除（删除只删记录不动产物）。存储为 JSON schema v1，损坏索引可重建。
                tauri_commands::archive_list,
                tauri_commands::archive_get,
                tauri_commands::archive_record,
                tauri_commands::archive_update,
                tauri_commands::archive_set_cover,
                tauri_commands::archive_refresh_cover,
                tauri_commands::archive_delete,
                tauri_commands::ps3_scan_path,
                tauri_commands::platform_support_config_get,
                tauri_commands::platform_support_config_set,
                tauri_commands::ps3_probe_drive,
                tauri_commands::ps3_workflow_run,
                tauri_commands::ps_disc_probe,
                tauri_commands::ps_disc_workflow_run,
                tauri_commands::ps3_decrypt_iso,
                tauri_commands::ps3_export_game,
                tauri_commands::ps3_task_cancel,
                // W0 本机只读 WebUI：设置/启动/停止/状态/打开浏览器。只监听 127.0.0.1，
                // API 需 Bearer token；只读档案摘要，不提供任何写/播放/控制接口。
                tauri_commands::webui_settings_get,
                tauri_commands::webui_settings_set,
                tauri_commands::webui_start,
                tauri_commands::webui_stop,
                tauri_commands::webui_status,
                tauri_commands::webui_open_panel,
                // W2：能力注册表快照（桌面/WebUI 同一份注册表）+ 外部播放器交接
                // （单文件 15 分钟票据 → HTTP Range 流 / .m3u；只读允许媒体根）。
                tauri_commands::host_capabilities,
                tauri_commands::webui_media_handoff,
                tauri_commands::player_status,
                tauri_commands::player_start,
                tauri_commands::player_stop,
                tauri_commands::player_discnav,
                tauri_commands::player_get_property,
                tauri_commands::player_set_property,
                tauri_commands::player_loadfile,
                tauri_commands::player_screenshot,
                // 章节名 OCR：MPLS 时间戳扫描 / 菜单截图 OCR / 当前 mpv 画面截图 / 写入 MKV
                // （时间只来自 .mpls PlayListMark；OCR 只提供名称；mkvpropedit 缺失有安装提示）
                tauri_commands::chapter_scan,
                tauri_commands::chapter_ocr,
                tauri_commands::chapter_ai_save_key,
                tauri_commands::chapter_ai_forget_key,
                tauri_commands::chapter_ai_models,
                tauri_commands::chapter_ai_ocr,
                // 可选增强 OCR（PaddleOCR PP-OCRv6 small ONNX）：状态 / 显式安装 / 取消安装
                // （本地识别不联网。下载模型和发送菜单截图给自选 AI 服务均需显式操作）
                tauri_commands::chapter_ocr_engine_status,
                tauri_commands::chapter_ocr_install_models,
                tauri_commands::chapter_ocr_cancel_install,
                tauri_commands::chapter_capture_menu,
                tauri_commands::chapter_preview,
                chapter_preview::chapter_preview_window,
                chapter_preview::chapter_preview_current,
                tauri_commands::chapter_apply,
                // 只读工具状态：mkvpropedit / mkvmerge 是否可用（不执行进程、不联网）
                tauri_commands::chapter_tool_status,
                // 仅桌面端允许保存或清除 MKVToolNix 目录。
                tauri_commands::chapter_set_tool_directory,
                // MPLS 时间轴无损分割（mkvmerge --split parts:；单任务互斥 + 可取消 +
                // staging 隔离；进度走 mkvsplit://progress）
                tauri_commands::chapter_mkv_split,
                tauri_commands::chapter_mkv_split_cancel
                $(, $extra)*
            ])
            .build(tauri::generate_context!())
            .expect("error while building tauri application")
    };
}

/// 应用入口：构建 Tauri app，并在退出事件中调用统一运行时的有序 shutdown。
///
/// R120 P0-4：**在创建任何 Tauri state/窗口之前**先获取单实例命名互斥
/// （`Local\Blushift.SingleInstance`）；已有实例时提示并直接退出，避免两个进程各自持
/// 进程内设备租约、同时操作同一光驱。异常无法创建互斥时降级为允许启动（只记 warning）。
pub fn run() {
    // R120 P0-4：单实例守卫必须存活到进程退出（Drop = 关闭命名对象句柄；进程退出时内核
    // 自动关闭 → 不会留下永久锁）。已有实例 → 不初始化 Tauri/日志之外任何东西，提示后退出。
    let _single_instance_guard: Option<blushift_engine::single_instance::SingleInstanceGuard> =
        match blushift_engine::single_instance::try_acquire() {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => {
                // 第二实例：写一条持久日志便于事后排查（GUI 无控制台），再弹原生提示框退出。
                logging::init_global();
                logging::record_warn(
                    "app",
                    "检测到另一个 Blushift 实例正在运行：本次启动已取消（单实例互斥 \
                     Local\\Blushift.SingleInstance；避免双实例各自持有设备租约导致同盘并发）",
                );
                blushift_engine::single_instance::notify_already_running();
                return;
            }
            Err(error) => {
                // 降级：命名互斥创建失败（权限/系统限制等异常）时仍允许启动，只记录警告。
                // 此时跨进程保护退化为没有单实例保护；进程内租约语义不受影响。
                logging::init_global();
                logging::record_warn(
                    "app",
                    format!(
                        "单实例命名互斥创建失败（降级为允许多开）：{error}；\
                         若同时运行两个实例仍可能同盘并发，请手动关闭多余实例"
                    ),
                );
                eprintln!("[Blushift] 单实例命名互斥创建失败（降级为允许多开）：{error}");
                None
            }
        };

    // 统一运行期：播放器 / 依赖 / CD / 抓取 / Headless / 平台任务 / 事件总线全部在引擎内；
    // Tauri 只管理这一个 Arc，并把事件桥接到 WebView。
    let runtime = EngineRuntime::new();
    let setup_runtime = Arc::clone(&runtime);

    let language = language::system();
    let builder = tauri::Builder::default()
        .append_invoke_initialization_script(language.initialization_script())
        .manage(std::sync::Mutex::new(language))
        .plugin(tauri_plugin_opener::init())
        // H1 完整化：closeToTray=true 时拦截主窗口关闭并隐藏（托盘可恢复/退出）；
        // false（默认）完全不改变既有「无边框窗口关闭按钮退出应用」行为。
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                chapter_preview::close(window.app_handle());
                if shell::handle_close_requested(window) {
                    api.prevent_close();
                }
            } else if matches!(event, tauri::WindowEvent::Destroyed) {
                chapter_preview::close(window.app_handle());
            }
        })
        // 统一运行期（命令层通过 `tauri::State<'_, Arc<EngineRuntime>>` 读取）。
        .manage(chapter_preview::PreviewState::default())
        .manage(Arc::clone(&runtime))
        // H1 完整化：托盘/关闭到托盘/开机自启的进程内状态（关闭回调热路径只读原子布尔）。
        .manage(shell::ShellState::default())
        .setup(move |app| {
            // 诊断：panic=abort 下 WER 只记录 0xc0000409/FAST_FAIL_FATAL_APP_EXIT，
            // 没有 Rust 消息/位置。安装 hook 把 panic 文本写入应用日志与 stderr，
            // 再调用默认 hook（最终仍 abort，不改变发布语义）。
            let previous_panic_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let message = format!("panic: {info}");
                logging::record_error("panic", message.clone());
                eprintln!("[blushift] {message}");
                previous_panic_hook(info);
            }));
            // R116：启动时显式初始化全局日志（失败非致命：降级内存日志并在 `logs_tail.warning`
            // 里告知 UI）。先记录启动信息，后续依赖探测/自动更新等关键路径才能带上上下文。
            let logging_status = logging::init_global();
            logging::record_info(
                "app",
                format!(
                    "应用启动：Blushift v{}（{}-{}）；日志目录={}；内存上限 {} 条",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    logging_status.log_dir.as_deref().unwrap_or("(仅内存日志)"),
                    logging_status.max_entries
                ),
            );

            // 引擎事件 → Tauri `emit`（前端 `listen("disc://event" | "cd://event" | …)` 契约不变）。
            let emit_handle = app.handle().clone();
            let event_sub = setup_runtime.events.subscribe(move |name, payload| {
                let _ = emit_handle.emit(name, payload);
            });
            app.manage(event_sub);

            // 桌面宿主钩子：档案盒（quarantine）与 Headless 设置保存后的托盘/自启联动。
            setup_runtime
                .host_hooks
                .set_archive_hook(Arc::new(archive::DesktopArchiveHook::for_process()));
            let shell_handle = app.handle().clone();
            setup_runtime
                .host_hooks
                .set_shell_settings_hook(Arc::new(move |settings| {
                    shell::apply_saved_settings(&shell_handle, settings);
                    shell::sync_start_on_login(settings.start_on_login).err()
                }));

            let handle = app.handle().clone();
            // H1 完整化：托盘 / 关闭到托盘 / 开机自启（HKCU Run）/ `--autostart`。
            // 设置读取失败回退安全默认（dryRun=true、closeToTray/startOnLogin/autoRipCd=false）；
            // 全部失败只记录日志，不阻断启动。
            let headless_settings = headless_daemon::config::load_settings(
                &blushift_engine::deps::env::ProbeEnv::from_process(),
            );
            if let Some(warning) = &headless_settings.warning {
                logging::record_warn("headless", format!("Headless 设置读取警告：{warning}"));
            }
            let shell_init = shell::init(&handle, &headless_settings.settings);
            if let Some(warning) = &shell_init.warning {
                logging::record_warn("shell", warning.clone());
            }
            if shell::is_autostart_launch() {
                if shell_init.tray_ready {
                    shell::hide_main_window(&handle);
                    logging::record_info(
                        "shell",
                        "--autostart 启动：已隐藏主窗口（托盘菜单可显示主窗口/退出）",
                    );
                } else {
                    logging::record_warn(
                        "shell",
                        "--autostart 启动：托盘不可用，保留主窗口显示以便操作",
                    );
                }
            }

            // W1：应用同款 UI 的 WebUI（默认关闭；enabled=true 时随应用启动自动监听）。
            // 失败只写日志、不阻断启动（绑定端口失败/端口冲突都可稍后在高级页手动重试）。
            webui::autostart_if_enabled(Arc::clone(&setup_runtime));

            // 插/弹盘 watcher：引擎统一接线（弹盘中止抓取/备份/CD、缓存失效、事件推送、
            // Headless V2 触发）；桌面 shell 不再自己维护 watcher 状态。
            setup_runtime.start_disc_watcher(true);

            // H1 完整化：应用启动时处理「启动前已放入」的光盘（`processExistingOnLaunch`，
            // 默认关闭；打开后延迟 startDelaySeconds 扫描一次）。
            headless_daemon::on_app_startup(&setup_runtime);

            // R106：启动后台自动检查（KEYDB/DriveOffsets 默认 Auto、每 7 天）。
            // 独立线程 + `run_startup_auto_update_once` 进程内幂等：不阻塞启动、未到期/全 off
            // 不联网、失败只记录 store 状态（不弹窗/不阻断 UI）。
            EngineRuntime::start_auto_update_background();
            drop(tauri::async_runtime::spawn_blocking(
                blushift_engine::commands::cd_sweep_discogs_covers_on_startup,
            ));

            Ok(())
        });

    // `mpv_smoke_test` 仅在 debug 构建注册（release 不暴露进程启动类诊断命令）。
    // `archive_seed_demo` 同理：只在 debug 构建提供「无盘演示档案」，方便验证档案盒页面。
    #[cfg(debug_assertions)]
    let app = build_app!(
        builder,
        tauri_commands::mpv_smoke_test,
        tauri_commands::archive_seed_demo
    );
    #[cfg(not(debug_assertions))]
    let app = build_app!(builder);

    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            // 统一运行时有序收尾：先置退出标志，再停止 mpv / helper / 后台任务 / watcher /
            // WebUI 并释放设备租约（顺序与 headless SIGINT/SIGTERM 完全一致）。
            let runtime = app_handle.state::<Arc<EngineRuntime>>();
            runtime.inner().shutdown();
            // G1 / P1-3①：托盘删除必须放在清理链**最后**（不是最前）：
            // - 清理期间托盘保持可见，进程不会处于「无窗口、无托盘」的不可见状态；
            // - 清理完成后立刻 NIM_DELETE，赶在 ExitProcess 前删除图标，避免通知区域残留
            //   死图标（Windows 不会在进程退出时自动清理）。幂等。
            shell::shutdown(app_handle);
        }
    });
}
