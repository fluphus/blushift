//! W1：浏览器 ↔ 后端命令网关（`POST /api/v1/ipc`）。
//!
//! WebUI 复用应用自己的 React 页面；页面里的 `invoke(cmd, args)`（浏览器桥模拟的桌面 API）被
//! 浏览器桥改写成同源 HTTP 请求。本模块只做三件事：
//!
//! 1. **白名单**：直接由 [`blushift_core::capability`] 的**能力注册表**决定（
//!    `is_webui_allowed` / `is_webui_mutating`）——桌面 GUI、WebUI、CLI、headless 共用
//!    同一张表，不再在本文件手写第二份 Read/Write 清单；
//! 2. **参数校验**：输出目录、源镜像、章节 MKV、截图、BGM/TMDB 输出等必须是**服务器
//!    本机绝对路径**（WebUI 运行在 NAS 主机上，相对路径会相对服务进程工作目录，行为不
//!    可预期）；
//! 3. **转发**：直接调用统一内核的 `commands::*` / `headless_daemon::*` /
//!    `chapter_menu::*` / `video_meta::tmdb::*` / `player::player_status` 函数——不复制、
//!    不重写业务逻辑。Archive 是宿主可选能力：只有宿主注入 `ArchiveHook` 时才转发，
//!    否则返回 [`DispatchError::Unavailable`]（WebUI HTTP 层映射为 501/503）。
//!
//! 鉴权、Host/Origin、JSON Content-Type、请求体上限、`X-Blushift-Confirm` 传输门禁由
//! `http.rs` 的路由层统一校验（**所有** IPC POST，包括只读命令，都必须携带）；本模块只处理
//! 已授权请求。

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use blushift_core::capability::{HostKind, is_webui_allowed, is_webui_mutating};

use crate::chapter_menu::ChapterInputDto;
use crate::chapter_menu::split::MkvSplitRequestDto;
use crate::commands::{
    BdRipRequestDto, CdRipRequestDto, DiscListTitlesRequest, MakemkvBackupRequestDto,
};
use crate::headless_daemon::config::HeadlessSettings;
use crate::runtime::EngineRuntime;

/// 一个 IPC 请求的解析/执行错误类型（HTTP 层：传输/参数错误用 4xx/5xx；命令业务错误用
/// HTTP 200 的 `ok=false`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// 命令不在能力注册表的 WebUI 白名单内（含 raw / firmware / 播放器等桌面能力）。
    UnknownCommand,
    /// `--dry-run` 禁止执行写命令。
    DryRun,
    /// 没有可用的运行期宿主（`EngineRuntime` 或 Archive hook 未注入）。
    Unavailable,
    /// JSON 参数缺失/类型错误。
    InvalidArguments(String),
    /// 路径不是服务器本机绝对路径（或含非法字符）。
    InvalidPath(String),
    /// 既有命令返回的业务错误（`[CODE] 中文说明`；HTTP 层返回 200 `ok=false`，不是 4xx）。
    Rejected(String),
}

/// 命令是否在 WebUI 白名单内（能力注册表单一真值源）。
pub(crate) fn is_allowed(command: &str) -> bool {
    is_webui_allowed(command)
}

/// 命令是否属于写操作（能力注册表驱动的**业务分类**；用于能力快照/写路径审核）。
///
/// 注意：它**不**决定 HTTP 传输头——所有 IPC POST（含只读命令）都必须携带
/// `X-Blushift-Confirm: true`；也不代表页面一定弹窗（浏览器桥只对高风险写操作做业务确认）。
pub(crate) fn is_mutating(command: &str) -> bool {
    is_webui_mutating(command)
}

/// 执行一条白名单命令；`runtime = None` 时进程类命令返回 [`DispatchError::Unavailable`]。
pub fn dispatch(
    runtime: Option<&Arc<EngineRuntime>>,
    command: &str,
    args: &Value,
) -> Result<Value, DispatchError> {
    dispatch_for_run(runtime, command, args, false, None)
}

pub(super) fn dispatch_for_run(
    runtime: Option<&Arc<EngineRuntime>>,
    command: &str,
    args: &Value,
    dry_run: bool,
    ai_session: Option<&str>,
) -> Result<Value, DispatchError> {
    if !is_allowed(command) {
        return Err(DispatchError::UnknownCommand);
    }
    if dry_run && is_mutating(command) {
        return Err(DispatchError::DryRun);
    }
    match command {
        // ── 只读：应用/环境/能力 ─────────────────────────────────────────
        "app_info" => to_value(crate::commands::app_info()),
        "host_capabilities" => {
            let mut capabilities = crate::webui::capabilities_for_env(
                HostKind::WebUi,
                &crate::deps::env::ProbeEnv::from_process(),
                runtime.is_some_and(|rt| rt.host_hooks.has_archive()),
            );
            if ai_session.is_none() || runtime.is_none() {
                for (id, entry) in &mut capabilities.capabilities.commands {
                    if id.starts_with("chapter_ai_") {
                        entry.available = false;
                        entry.unavailable_reason = Some("请通过本机回环地址或同机 HTTPS 反向代理使用 AI");
                    }
                }
            }
            if dry_run {
                capabilities.restrict_to_read_only();
            }
            to_value(capabilities)
        }
        "probe_environment" => to_value(
            crate::commands::probe_environment().map_err(DispatchError::Rejected)?,
        ),
        "deps_status" => to_value(
            crate::commands::deps_status(need_runtime(runtime)?)
                .map_err(DispatchError::Rejected)?,
        ),

        // ── 只读：光驱 / 盘片 ────────────────────────────────────────────
        "disc_list_drives" => to_value(
            crate::commands::disc_list_drives().map_err(DispatchError::Rejected)?,
        ),
        "disc_lease_snapshot" => {
            to_value(crate::commands::disc_lease_snapshot(need_runtime(runtime)?))
        }
        "makemkv_cli_drives" => to_value(
            crate::commands::makemkv_cli_drives(need_runtime(runtime)?)
                .map_err(DispatchError::Rejected)?,
        ),
        "cd_list_drives" => to_value(
            crate::commands::cd_list_drives().map_err(DispatchError::Rejected)?,
        ),
        "cd_tool_status" => to_value(
            crate::commands::cd_tool_status().map_err(DispatchError::Rejected)?,
        ),
        "cd_probe_toc" => {
            let letter = required_string(args, "letter")?;
            to_value(crate::commands::cd_probe_toc(letter).map_err(DispatchError::Rejected)?)
        }
        "disc_probe_drive" => {
            let letter = required_string(args, "letter")?;
            // 安全：WebUI 绝不触发 UAC/提权 helper；只允许免提权文件系统识别（allowSpti=false）。
            to_value(
                crate::commands::disc_probe_drive(need_runtime(runtime)?, letter, Some(false))
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "disc_list_titles" => {
            let request: DiscListTitlesRequest = typed_arg(args, "request")?;
            require_absolute_optional("光盘镜像路径", request.iso_path.as_deref())?;
            require_absolute_optional("BDMV/VIDEO_TS 目录", request.file_path.as_deref())?;
            to_value(
                crate::commands::disc_list_titles(need_runtime(runtime)?, Some(request))
                    .map_err(DispatchError::Rejected)?,
            )
        }
        // 场景 ①：抓取前标题画面预览（只读抽帧；物理盘抽帧期间持有 playback 租约）。
        "disc_title_thumbnails" => {
            let request: crate::disc::thumbnail::TitleThumbnailsRequest =
                typed_arg(args, "request")?;
            if let Some(path) = request.path.as_deref().filter(|path| !path.trim().is_empty()) {
                require_absolute_path("缩略图来源", path)?;
            }
            to_value(
                crate::commands::disc_title_thumbnails(need_runtime(runtime)?, request)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "disc_title_thumbnail_cancel" => {
            crate::commands::disc_title_thumbnail_cancel(need_runtime(runtime)?)
                .map(|()| Value::Null)
                .map_err(DispatchError::Rejected)
        }

        // ── 只读：任务状态 / 设置 / 日志 / 档案 ─────────────────────────
        "disc_probe_status" => {
            to_value(crate::commands::disc_probe_status(need_runtime(runtime)?))
        }
        "makemkv_rip_status" => {
            to_value(crate::commands::makemkv_rip_status(need_runtime(runtime)?))
        }
        "cd_job_status" => to_value(crate::commands::cd_job_status(need_runtime(runtime)?)),
        "makemkv_backup_status" => {
            to_value(crate::commands::makemkv_backup_status(need_runtime(runtime)?))
        }
        "headless_settings_get" => to_value(
            crate::headless_daemon::headless_settings_get(need_runtime(runtime)?)
                .map_err(DispatchError::Rejected)?,
        ),
        "capture_history_check" => {
            let query = required_typed::<crate::capture_history::CaptureQuery>(args, "query")?;
            need_runtime(runtime)?;
            to_value(crate::capture_history::check(query).map_err(DispatchError::Rejected)?)
        }
        "capture_history_list" => {
            need_runtime(runtime)?;
            to_value(crate::capture_history::list().map_err(DispatchError::Rejected)?)
        }
        "headless_status" => {
            to_value(crate::headless_daemon::headless_status(need_runtime(runtime)?))
        }
        "drive_mode_settings_get" => to_value(crate::commands::drive_mode_settings_get()),
        "makemkv_cli_settings_get" => to_value(crate::commands::makemkv_cli_settings_get()),
        "player_status" => {
            let rt = need_runtime(runtime)?;
            to_value(crate::player::player_status(&rt.player).map_err(DispatchError::Rejected)?)
        }
        "logs_tail" => {
            let limit = optional_typed::<usize>(args, "limit")?;
            let level = optional_string(args, "level")?;
            let query = optional_string(args, "query")?;
            crate::commands::logs_tail(limit, level, query)
                .map_err(DispatchError::Rejected)
                .and_then(to_value)
        }
        "archive_list" => archive_dispatch(runtime, command, args),
        "archive_get" => {
            required_string(args, "id")?;
            archive_dispatch(runtime, command, args)
        }

        // ── 只读：章节扫描 / OCR / 预览 / 工具状态 ───────────────────────
        "chapter_scan" => {
            let source = required_string(args, "source")?;
            require_chapter_scan_source("章节扫描来源", &source)?;
            let mpls_id = args.get("mplsId").cloned();
            let for_split = optional_typed::<bool>(args, "forSplit")?;
            to_value(
                crate::chapter_menu::chapter_scan_for_ipc(source, mpls_id, for_split)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "chapter_ocr" => {
            let image_path = required_string(args, "imagePath")?;
            require_absolute_path("菜单截图", &image_path)?;
            let count = required_typed::<u32>(args, "count")?;
            let language = optional_string(args, "language")?;
            let engine = optional_string(args, "engine")?;
            let (canonical, _) = crate::chapter_menu::validated_menu_screenshot(&image_path)
                .map_err(DispatchError::Rejected)?;
            let image_path = canonical.to_string_lossy().into_owned();
            to_value(
                crate::chapter_menu::chapter_ocr(image_path, count, language, engine)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "chapter_preview" => {
            let image_path = required_string(args, "imagePath")?;
            require_absolute_path("菜单截图", &image_path)?;
            to_value(
                crate::chapter_menu::chapter_preview(image_path)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "chapter_tool_status" => to_value(
            crate::chapter_menu::chapter_tool_status().map_err(DispatchError::Rejected)?,
        ),
        "chapter_ocr_engine_status" => to_value(
            crate::chapter_menu::chapter_ocr_engine_status().map_err(DispatchError::Rejected)?,
        ),

        // ── 只读：BGM / TMDB 搜索与详情（用户显式触发才联网）────────────
        "bgm_search" => {
            let keyword = required_string(args, "keyword")?;
            let type_filter = optional_string(args, "typeFilter")?;
            to_value(
                crate::commands::bgm_search(keyword, type_filter)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "bgm_subject" => {
            let id = required_typed::<u32>(args, "id")?;
            to_value(crate::commands::bgm_subject(id).map_err(DispatchError::Rejected)?)
        }
        "bgm_episodes" => {
            let subject_id = required_typed::<u32>(args, "subjectId")?;
            let specials = optional_typed::<bool>(args, "specials")?.unwrap_or(false);
            to_value(
                crate::commands::bgm_episodes(subject_id, specials).map_err(DispatchError::Rejected)?,
            )
        }
        "tmdb_settings_get" => to_value(
            crate::video_meta::tmdb::tmdb_settings_get().map_err(DispatchError::Rejected)?,
        ),
        "tmdb_search" => {
            let keyword = required_string(args, "keyword")?;
            let year = optional_typed::<u32>(args, "year")?;
            let language = optional_string(args, "language")?;
            let api_key = optional_string(args, "apiKey")?;
            to_value(
                crate::video_meta::tmdb::tmdb_search(keyword, year, language, api_key)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "tmdb_movie" => {
            let id = required_typed::<u64>(args, "id")?;
            let language = optional_string(args, "language")?;
            let api_key = optional_string(args, "apiKey")?;
            to_value(
                crate::video_meta::tmdb::tmdb_movie(id, language, api_key)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "tmdb_tv_search" => {
            let keyword = required_string(args, "keyword")?;
            let year = optional_typed::<u32>(args, "year")?;
            let language = optional_string(args, "language")?;
            to_value(
                crate::video_meta::tmdb::tmdb_tv_search(keyword, year, language)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "tmdb_tv_details" => {
            let tv_id = required_typed::<u32>(args, "tvId")?;
            let language = optional_string(args, "language")?;
            to_value(
                crate::video_meta::tmdb::tmdb_tv_details(tv_id, language)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "tmdb_tv_season" => {
            let tv_id = required_typed::<u32>(args, "tvId")?;
            let season_number = required_typed::<u32>(args, "seasonNumber")?;
            let language = optional_string(args, "language")?;
            to_value(
                crate::video_meta::tmdb::tmdb_tv_season(tv_id, season_number, language)
                    .map_err(DispatchError::Rejected)?,
            )
        }

        // ── 只读：外部播放器交接（票据 + HTTP Range + .m3u）────────────
        "webui_media_handoff" => {
            let path = required_string(args, "path")?;
            // 先做绝对路径校验（不触碰文件系统）；允许根/扩展名由 media 层复核。
            require_absolute_path("媒体路径", &path)?;
            let rt = need_runtime(runtime)?;
            crate::webui::media_handoff_for_env(
                &crate::deps::env::ProbeEnv::from_process(),
                Some(rt),
                &path,
            )
            .map_err(DispatchError::Rejected)
            .and_then(to_value)
        }

        // ── 写：抓取 / 备份 / 探测取消 ───────────────────────────────────
        "makemkv_rip_start" => {
            let request: BdRipRequestDto = typed_arg(args, "request")?;
            require_non_root_output_path("输出目录", &request.output_dir)?;
            require_absolute_optional("光盘镜像路径", request.iso_path.as_deref())?;
            require_absolute_optional("BDMV/VIDEO_TS 目录", request.file_path.as_deref())?;
            to_value(
                crate::commands::makemkv_rip_start(need_runtime(runtime)?, request)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "makemkv_rip_cancel" => {
            let job_id = optional_string(args, "jobId")?;
            let drive = optional_string(args, "drive")?;
            crate::commands::makemkv_rip_cancel(need_runtime(runtime)?, job_id, drive)
                .map(|()| Value::Null)
                .map_err(DispatchError::Rejected)
        }
        "makemkv_backup_start" => {
            let request: MakemkvBackupRequestDto = typed_arg(args, "request")?;
            require_non_root_output_path("备份目标目录", &request.destination)?;
            require_absolute_optional("光盘镜像路径", request.iso_path.as_deref())?;
            require_absolute_optional("BDMV/VIDEO_TS 目录", request.file_path.as_deref())?;
            to_value(
                crate::commands::makemkv_backup_start(need_runtime(runtime)?, request)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "makemkv_backup_cancel" => {
            let job_id = required_string(args, "jobId")?;
            crate::commands::makemkv_backup_cancel(need_runtime(runtime)?, job_id)
                .map(|()| Value::Null)
                .map_err(DispatchError::Rejected)
        }
        "disc_probe_cancel" => {
            let probe_id = optional_string(args, "probeId")?;
            crate::commands::disc_probe_cancel(need_runtime(runtime)?, probe_id)
                .map(Value::String)
                .map_err(DispatchError::Rejected)
        }
        "disc_eject_tray" => {
            let letter = required_string(args, "letter")?;
            to_value(
                crate::commands::disc_eject_tray(need_runtime(runtime)?, letter)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "disc_close_tray" => {
            let letter = required_string(args, "letter")?;
            to_value(
                crate::commands::disc_close_tray(need_runtime(runtime)?, letter)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "cd_rip_start" => {
            let request: CdRipRequestDto = typed_arg(args, "request")?;
            require_non_root_output_path("CD 抓轨输出目录", &request.output_dir)?;
            to_value(
                crate::commands::cd_rip_start(need_runtime(runtime)?, request)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "cd_rip_cancel" => {
            let job_id = optional_string(args, "jobId")?;
            let drive = optional_string(args, "drive")?;
            crate::commands::cd_rip_cancel(need_runtime(runtime)?, job_id, drive)
                .map(|()| Value::Null)
                .map_err(DispatchError::Rejected)
        }

        // ── 写：Headless 自动抓取 ────────────────────────────────────────
        "capture_history_write_nfos" => {
            let id = required_string(args, "jobId")?;
            let entries = required_typed(args, "entries")?;
            need_runtime(runtime)?;
            to_value(
                crate::capture_history::write_nfos(&id, entries)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "capture_history_forget" => {
            let id = required_string(args, "jobId")?;
            need_runtime(runtime)?;
            crate::capture_history::forget(&id).map_err(DispatchError::Rejected)?;
            Ok(Value::Null)
        }
        "headless_resolve_review" => {
            let id = required_string(args, "reviewId")?;
            let ids = required_typed::<Option<Vec<u32>>>(args, "titleIds")?;
            to_value(
                crate::headless_daemon::headless_resolve_review(need_runtime(runtime)?, id, ids)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "headless_settings_set" => {
            let settings: HeadlessSettings =
                serde_json::from_value(complete_headless_settings_payload(args)?).map_err(
                    |error| {
                        DispatchError::InvalidArguments(format!(
                            "[WEBUI_INVALID_ARGUMENTS] 参数 settings 格式非法：{error}"
                        ))
                    },
                )?;
            // 空串 = 未设置（dry-run 允许）；非空必须是服务器本机绝对路径（既有命令同样校验）。
            if !settings.output_dir.trim().is_empty() {
                require_non_root_output_path("Headless 输出目录", &settings.output_dir)?;
            }
            let revision = optional_string(args, "expectedRevision")?;
            let preserve_policies = args["settings"].get("drivePolicies").is_none();
            to_value(
                crate::headless_daemon::headless_settings_set_checked(
                    need_runtime(runtime)?,
                    settings,
                    revision.as_deref(),
                    preserve_policies,
                )
                .map_err(DispatchError::Rejected)?,
            )
        }
        "headless_run_now" => {
            let drive = optional_string(args, "drive")?;
            to_value(
                crate::headless_daemon::headless_run_now(need_runtime(runtime)?, drive)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "headless_cancel" => {
            // V2：可选 `drive`（省略 = 取消全部；`"F"`/`"F:"` = 只取消该光驱）。
            let drive = optional_string(args, "drive")?;
            to_value(
                crate::headless_daemon::headless_cancel(need_runtime(runtime)?, drive)
                    .map_err(DispatchError::Rejected)?,
            )
        }

        // ── 写：章节应用 / MKV 无损拆集 ─────────────────────────────────
        "chapter_ai_save_key" | "chapter_ai_forget_key" | "chapter_ai_models" | "chapter_ai_ocr" => {
            let token = ai_session.ok_or(DispatchError::UnknownCommand)?;
            need_runtime(runtime)?;
            super::chapter_ai::dispatch(command, args, token)
        }
        "chapter_apply" => {
            let mkv_path = required_string(args, "mkvPath")?;
            require_non_root_output_path("MKV 文件", &mkv_path)?;
            let chapters: Vec<ChapterInputDto> = typed_arg(args, "chapters")?;
            to_value(
                crate::chapter_menu::chapter_apply(mkv_path, chapters)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "chapter_mkv_split" => {
            let request: MkvSplitRequestDto = typed_arg(args, "request")?;
            require_absolute_path("源 MKV", &request.source_mkv)?;
            require_non_root_output_path("输出目录", &request.output_dir)?;
            to_value(
                crate::chapter_menu::chapter_mkv_split(need_runtime(runtime)?, request)
                    .map_err(DispatchError::Rejected)?,
            )
        }
        "chapter_mkv_split_cancel" => to_value(
            crate::chapter_menu::chapter_mkv_split_cancel().map_err(DispatchError::Rejected)?,
        ),

        // ── 写：BGM / TMDB sidecar（写 NFO/JSON/poster，不重新封装媒体）──
        "bgm_write_sidecar" => {
            let output_path = required_string(args, "outputPath")?;
            require_non_root_output_path("BGM 输出路径", &output_path)?;
            let subject_id = required_typed::<u32>(args, "subjectId")?;
            let write_cover = optional_typed::<bool>(args, "writeCover")?.unwrap_or(false);
            let media_kind = optional_string(args, "mediaKind")?;
            to_value(
                crate::commands::bgm_write_sidecar(
                    output_path,
                    subject_id,
                    write_cover,
                    media_kind,
                )
                .map_err(DispatchError::Rejected)?,
            )
        }
        "tmdb_apply" => {
            let output_path = required_string(args, "outputPath")?;
            require_non_root_output_path("TMDB 输出路径", &output_path)?;
            let movie_id = required_typed::<u64>(args, "movieId")?;
            let write_poster = optional_typed::<bool>(args, "writePoster")?.unwrap_or(false);
            let language = optional_string(args, "language")?;
            let api_key = optional_string(args, "apiKey")?;
            to_value(
                crate::video_meta::tmdb::tmdb_apply(
                    output_path,
                    movie_id,
                    write_poster,
                    language,
                    api_key,
                )
                .map_err(DispatchError::Rejected)?,
            )
        }

        // ── 写：档案编辑（宿主 Archive hook；未启用时 Unavailable）────────
        "archive_update" => {
            required_string(args, "id")?;
            // `patch` 的字段级校验由宿主 Archive hook 负责；这里只保证参数形态。
            require_object_arg(args, "patch")?;
            archive_dispatch(runtime, command, args)
        }
        "archive_set_cover" => {
            required_string(args, "id")?;
            let source_path = optional_string(args, "sourcePath")?;
            if let Some(path) = source_path.as_deref() {
                require_absolute_path("封面源文件", path)?;
            }
            archive_dispatch(runtime, command, args)
        }
        // 与 `archive_set_cover` 同级的档案写操作：只读扫描产物目录 → 复制到档案 `covers/`。
        // 无本机路径参数（`force` 只是“是否覆盖用户手动封面”的开关），因此不需要路径校验；
        // 未找到/受保护属于非命令级失败（`updated=false` + `error`），命令本身仍成功。
        "archive_refresh_cover" => {
            required_string(args, "id")?;
            optional_typed::<bool>(args, "force")?;
            archive_dispatch(runtime, command, args)
        }
        "archive_record" => {
            require_object_arg(args, "record")?;
            archive_dispatch(runtime, command, args)
        }

        // 能力注册表已在上方 `is_allowed` 过滤；未知命令（表里有但未接线）明确拒绝。
        _ => Err(DispatchError::UnknownCommand),
    }
}

/// 取运行期宿主；没有注入 `EngineRuntime` 时进程类命令一律 `Unavailable`。
fn need_runtime(
    runtime: Option<&Arc<EngineRuntime>>,
) -> Result<&Arc<EngineRuntime>, DispatchError> {
    runtime.ok_or(DispatchError::Unavailable)
}

/// Archive 命令 → 宿主注入的 [`crate::runtime::ArchiveHook`]；未启用/未接线返回 `Unavailable`。
fn archive_dispatch(
    runtime: Option<&Arc<EngineRuntime>>,
    command: &str,
    args: &Value,
) -> Result<Value, DispatchError> {
    let runtime = need_runtime(runtime)?;
    let hook = runtime
        .host_hooks
        .archive_hook()
        .ok_or(DispatchError::Unavailable)?;
    hook.handle_ipc(command, args)
        .unwrap_or(Err(DispatchError::Unavailable))
}

/// 要求某个参数必须是 JSON 对象（字段级校验由业务/hook 完成）。
fn require_object_arg(args: &Value, field: &str) -> Result<(), DispatchError> {
    if args.get(field).is_some_and(Value::is_object) {
        Ok(())
    } else {
        Err(DispatchError::InvalidArguments(format!(
            "[WEBUI_INVALID_ARGUMENTS] 参数 {field} 必须是对象"
        )))
    }
}

/// 旧客户端字段名 → 当前字段名（与 `HeadlessSettings` 的 serde alias 一致）。
const HEADLESS_SETTINGS_ALIASES: &[(&str, &str)] = &[
    ("videoEnabled", "autoStartOnInsert"),
    ("cdEnabled", "autoRipCd"),
    ("ejectOnFailure", "failureEject"),
];

/// 校验 Headless 设置保存请求是完整对象（GET 返回的 `data.settings`），并迁移旧字段。
///
/// 设置文件读取允许缺省字段（旧配置兼容），但保存是整体替换：缺字段会被 serde 默认值
/// 静默重置。因此 IPC 与 REST 都要求客户端提交完整对象；为兼容旧完整配置，仍接受
/// `autoStartOnInsert` / `autoRipCd` / `failureEject` 等旧字段及额外的已移除字段。
fn complete_headless_settings_payload(args: &Value) -> Result<Value, DispatchError> {
    let mut value = args.get("settings").cloned().ok_or_else(|| {
        DispatchError::InvalidArguments(
            "[WEBUI_INVALID_ARGUMENTS] 缺少参数 settings".to_string(),
        )
    })?;
    let Some(object) = value.as_object_mut() else {
        return Err(DispatchError::InvalidArguments(
            "[WEBUI_INVALID_ARGUMENTS] 参数 settings 必须是 GET 返回的完整设置对象".to_string(),
        ));
    };
    // 旧三态 failureEject → ejectOnFailure（显式 ejectOnFailure 优先，与设置文件解析一致）。
    if !object.contains_key("ejectOnFailure") {
        if let Some(legacy) = object.get("failureEject").and_then(Value::as_str) {
            object.insert(
                "ejectOnFailure".to_string(),
                Value::Bool(legacy.trim().eq_ignore_ascii_case("always")),
            );
        }
    }
    // 旧 dryRun=true 与设置文件解析一致：强制关闭自动抓取，避免升级后误触发真实任务。
    if object.get("dryRun").and_then(Value::as_bool) == Some(true) {
        object.insert("enabled".to_string(), Value::Bool(false));
    }
    let fields = serde_json::to_value(HeadlessSettings::default()).map_err(|error| {
        DispatchError::InvalidArguments(format!(
            "[WEBUI_INVALID_ARGUMENTS] Headless 设置字段清单生成失败：{error}"
        ))
    })?;
    let fields = fields.as_object().ok_or_else(|| {
        DispatchError::InvalidArguments(
            "[WEBUI_INVALID_ARGUMENTS] Headless 设置字段清单格式非法".to_string(),
        )
    })?;
    let missing: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|field| {
            *field != "drivePolicies"
                && !object.contains_key(*field)
                && !HEADLESS_SETTINGS_ALIASES
                    .iter()
                    .any(|(canonical, alias)| *canonical == *field && object.contains_key(*alias))
        })
        .collect();
    if missing.is_empty() {
        Ok(value)
    } else {
        Err(DispatchError::InvalidArguments(format!(
            "[WEBUI_INVALID_ARGUMENTS] 参数 settings 缺少字段 {missing:?}（保存是整体替换，必须提交 GET 返回的完整对象；旧字段 autoStartOnInsert/autoRipCd/failureEject 仍兼容）"
        )))
    }
}

/// 校验 `chapter_scan` 的来源路径：兼容 `iso:<绝对路径>` 与 `file:<绝对路径>` 前缀
/// （与 `chapter_menu::mpls` 一致）。统一 CLI 在本机运行、允许相对当前工作目录；WebUI 运行在
/// NAS 主机上，去前缀后仍强制服务器绝对路径且禁止 `..`。
fn require_chapter_scan_source(label: &str, raw: &str) -> Result<(), DispatchError> {
    let trimmed = raw.trim();
    let path_part = strip_prefix_ignore_ascii_case(trimmed, "iso:")
        .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "file:"))
        .unwrap_or(trimmed);
    require_absolute_path(label, path_part)
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// 空白/缺省字段校验：必须是服务器本机绝对路径，且不得包含 `..` 路径穿越。
fn require_absolute_path(label: &str, path: &str) -> Result<(), DispatchError> {
    let trimmed = path.trim();
    let parsed = std::path::Path::new(trimmed);
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('\r')
        || trimmed.contains('\n')
        || !parsed.is_absolute()
        || parsed
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(DispatchError::InvalidPath(format!(
            "[WEBUI_INVALID_PATH] {label}必须是服务器（NAS 主机）上的绝对路径（且不能包含 \
             `..` 路径穿越），例如 D:\\\\Rips\\\\Movie 或 /mnt/rips/movie；收到 {path:?}"
        )));
    }
    Ok(())
}

/// 写操作输出/目标路径：在绝对路径/无 `..` 基础上再拒绝文件系统根目录。
///
/// 避免 WebUI 写命令把整个盘符（`C:\`、`G:\`）或 `/` 当成输出目录。
/// 只用于会创建/改写的路径；`chapter_scan`/缩略图等只读来源仍允许光驱根（`G:\`）。
fn require_non_root_output_path(label: &str, path: &str) -> Result<(), DispatchError> {
    require_absolute_path(label, path)?;
    let trimmed = path.trim();
    if std::path::Path::new(trimmed).parent().is_none() {
        return Err(DispatchError::InvalidPath(format!(
            "[WEBUI_INVALID_PATH] {label}不能是文件系统根目录（如 C:\\\\ 或 /），\
             请指定具体目录/文件；收到 {path:?}"
        )));
    }
    Ok(())
}

fn require_absolute_optional(label: &str, path: Option<&str>) -> Result<(), DispatchError> {
    match path {
        Some(path) => require_absolute_path(label, path),
        None => Ok(()),
    }
}

fn typed_arg<T: DeserializeOwned>(args: &Value, field: &str) -> Result<T, DispatchError> {
    let value = args.get(field).ok_or_else(|| {
        DispatchError::InvalidArguments(format!("[WEBUI_INVALID_ARGUMENTS] 缺少参数 {field}"))
    })?;
    serde_json::from_value(value.clone()).map_err(|error| {
        DispatchError::InvalidArguments(format!(
            "[WEBUI_INVALID_ARGUMENTS] 参数 {field} 格式非法：{error}"
        ))
    })
}

fn required_typed<T: DeserializeOwned>(args: &Value, field: &str) -> Result<T, DispatchError> {
    typed_arg(args, field)
}

fn optional_typed<T: DeserializeOwned>(
    args: &Value,
    field: &str,
) -> Result<Option<T>, DispatchError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| {
                DispatchError::InvalidArguments(format!(
                    "[WEBUI_INVALID_ARGUMENTS] 参数 {field} 格式非法：{error}"
                ))
            }),
    }
}

fn required_string(args: &Value, field: &str) -> Result<String, DispatchError> {
    optional_string(args, field)?.ok_or_else(|| {
        DispatchError::InvalidArguments(format!("[WEBUI_INVALID_ARGUMENTS] 缺少参数 {field}"))
    })
}

fn optional_string(args: &Value, field: &str) -> Result<Option<String>, DispatchError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(DispatchError::InvalidArguments(format!(
            "[WEBUI_INVALID_ARGUMENTS] 参数 {field} 必须是字符串或 null"
        ))),
    }
}

fn to_value<T: Serialize>(value: T) -> Result<Value, DispatchError> {
    serde_json::to_value(value).map_err(|error| {
        DispatchError::Rejected(format!(
            "[WEBUI_SERIALIZE_FAILED] 命令结果序列化失败：{error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 服务器本机绝对路径夹具（Windows/Linux 都必须是绝对路径，测试才能跑到命令层）。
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

    /// 完整 Headless 设置对象（默认值 + 覆盖字段）；保存接口要求完整 GET 对象。
    fn complete_headless_settings(overrides: Value) -> Value {
        let mut settings =
            serde_json::to_value(HeadlessSettings::default()).expect("默认设置可序列化");
        if let (Some(settings), Some(overrides)) = (settings.as_object_mut(), overrides.as_object())
        {
            for (key, value) in overrides {
                settings.insert(key.clone(), value.clone());
            }
        }
        settings
    }

    #[test]
    fn whitelist_covers_nas_operations_and_excludes_dangerous_surfaces() {
        for command in [
            "disc_list_drives",
            "disc_eject_tray",
            "disc_close_tray",
            "makemkv_rip_start",
            "makemkv_backup_start",
            "archive_update",
            "archive_set_cover",
            "archive_refresh_cover",
            "headless_settings_set",
            "logs_tail",
            // 新增 WebUI 能力（按能力注册表驱动）：
            "host_capabilities",
            "disc_title_thumbnails",
            "disc_title_thumbnail_cancel",
            "chapter_scan",
            "chapter_ocr",
            "chapter_preview",
            "chapter_apply",
            "chapter_tool_status",
            "chapter_ocr_engine_status",
            "chapter_mkv_split",
            "chapter_mkv_split_cancel",
            "bgm_search",
            "bgm_subject",
            "bgm_episodes",
            "bgm_write_sidecar",
            "tmdb_settings_get",
            "tmdb_search",
            "tmdb_movie",
            "tmdb_tv_search",
            "tmdb_tv_details",
            "tmdb_tv_season",
            "tmdb_apply",
            "webui_media_handoff",
        ] {
            assert!(is_allowed(command), "应开放：{command}");
        }
        for command in [
            "makemkv_raw",
            "makemkv_firmware_run",
            "makemkv_reg",
            "drive_mode_apply",
            "drive_mode_probe",
            "scsi_probe_drive",
            "drive_helper_status",
            "deps_install",
            "deps_install_latest",
            "deps_keydb_update",
            "player_start",
            "player_loadfile",
            "mpv_custom_smoke_test",
            "dialog_pick_file",
            "logs_export",
            "logs_clear",
            "logs_open_dir",
            "archive_delete",
            "archive_seed_demo",
            "webui_settings_get",
            "webui_start",
            "webui_open_panel",
            "auto_update",
            "cd_lookup_metadata",
        ] {
            assert!(!is_allowed(command), "不得开放：{command}");
            assert_eq!(
                dispatch(None, command, &json!({})).unwrap_err(),
                DispatchError::UnknownCommand
            );
        }
    }

    #[test]
    fn capability_registry_drives_allow_and_deny_decisions() {
        // 单一真值源：白名单必须与 core 注册表逐项一致（含标题缩略图开放、播放器拒绝）。
        assert!(is_allowed("disc_title_thumbnails"));
        assert!(is_allowed("disc_title_thumbnail_cancel"));
        assert!(!is_allowed("player_start"));
        assert!(!is_mutating("disc_title_thumbnails"));
        // 托盘弹出/收回：能力注册表已登记，WebUI 必须允许且归为写操作（二次确认）。
        for command in ["disc_eject_tray", "disc_close_tray"] {
            assert!(is_allowed(command), "{command} 必须在 WebUI 白名单");
            assert!(is_mutating(command), "{command} 必须标记为写操作");
        }
        assert!(is_allowed("chapter_mkv_split"));
        assert!(is_mutating("chapter_mkv_split"));
        for spec in blushift_core::capability::REGISTRY {
            assert_eq!(
                is_allowed(spec.id),
                spec.webui,
                "WebUI 白名单与能力注册表不一致：{}",
                spec.id
            );
            assert_eq!(
                is_mutating(spec.id),
                spec.webui && spec.mutating,
                "WebUI 写分类与能力注册表不一致：{}",
                spec.id
            );
        }
    }

    #[test]
    fn host_capabilities_snapshot_is_webui_host_without_side_effects() {
        let response = crate::webui::capabilities_for(HostKind::WebUi, "smb://nas/media");
        let value = serde_json::to_value(&response).expect("serialize");
        assert_eq!(value["host"], "webui");
        assert_eq!(value["smbBaseUrl"], "smb://nas/media");
        assert_eq!(value["commands"]["disc_title_thumbnails"]["available"], true);
        assert_eq!(value["commands"]["player_start"]["available"], false);
        assert_eq!(value["features"]["titleThumbnails"], true);
        assert_eq!(value["features"]["playback"], false);
        // Desktop GUI 快照仍标记桌面专属能力可用。
        let desktop = crate::webui::capabilities_for(HostKind::DesktopGui, "");
        let value = serde_json::to_value(&desktop).expect("serialize");
        assert_eq!(value["host"], "desktop_gui");
        assert_eq!(value["commands"]["player_start"]["available"], true);
    }

    #[test]
    fn mutating_classification_is_explicit() {
        for command in [
            "makemkv_rip_start",
            "disc_eject_tray",
            "disc_close_tray",
            "archive_update",
            "archive_set_cover",
            "archive_refresh_cover",
            "headless_run_now",
            "chapter_apply",
            "chapter_mkv_split",
            "chapter_mkv_split_cancel",
            "bgm_write_sidecar",
            "tmdb_apply",
        ] {
            assert!(is_mutating(command), "{command} 应视为写操作");
            assert!(is_allowed(command));
        }
        for command in ["disc_list_drives", "makemkv_rip_status", "logs_tail"] {
            assert!(!is_mutating(command), "{command} 应视为只读");
        }
    }

    #[test]
    fn archive_refresh_cover_arguments_are_validated_before_any_side_effect() {
        // 缺 id / id 类型错误 / force 类型错误：在触达档案存储前返回参数错误。
        for args in [
            json!({}),
            json!({ "id": 42 }),
            json!({ "id": "arc-1", "force": "yes" }),
            json!({ "id": "arc-1", "force": 1 }),
        ] {
            match dispatch(None, "archive_refresh_cover", &args).unwrap_err() {
                DispatchError::InvalidArguments(message) => {
                    assert!(
                        message.contains("WEBUI_INVALID_ARGUMENTS"),
                        "{message}"
                    );
                }
                other => panic!("应为参数校验错误，实际 {other:?}（args={args}）"),
            }
        }
        // 缺 id 的错误信息必须点名缺的是 id（而不是走到命令层）。
        match dispatch(None, "archive_refresh_cover", &json!({})).unwrap_err() {
            DispatchError::InvalidArguments(message) => assert!(message.contains("id"), "{message}"),
            other => panic!("应为参数校验错误，实际 {other:?}"),
        }
    }

    #[test]
    fn process_commands_without_runtime_are_unavailable() {
        // 这些命令需要进程内 BdRipState/CdRipState/HeadlessDaemonState（或设备/子进程），
        // 没有 EngineRuntime 时必须停在 Unavailable——绝不会去碰真实光驱。
        for command in [
            "makemkv_rip_status",
            "makemkv_backup_status",
            "disc_probe_status",
            "headless_status",
            "capture_history_list",
            "makemkv_cli_drives",
            "player_status",
            "disc_title_thumbnail_cancel",
        ] {
            assert_eq!(
                dispatch(None, command, &json!({})).unwrap_err(),
                DispatchError::Unavailable,
                "{command} 在无 EngineRuntime 时必须 Unavailable"
            );
        }
    }

    #[test]
    fn tray_commands_require_letter_and_runtime() {
        for command in ["disc_eject_tray", "disc_close_tray"] {
            // 缺 letter：参数校验先失败（不会触达命令/设备）。
            assert!(matches!(
                dispatch(None, command, &json!({})).unwrap_err(),
                DispatchError::InvalidArguments(_)
            ));
            // 有 letter 但无 EngineRuntime：必须 Unavailable——绝不触达真实光驱。
            assert_eq!(
                dispatch(None, command, &json!({ "letter": "F" })).unwrap_err(),
                DispatchError::Unavailable,
                "{command}"
            );
        }
    }

    #[test]
    fn app_info_works_without_app_handle() {
        let value =
            dispatch(None, "app_info", &json!({})).expect("app_info 应在无 EngineRuntime 时可用");
        assert_eq!(value["name"], "Blushift");
        assert!(value["version"].as_str().is_some_and(|v| !v.is_empty()));
    }

    #[test]
    fn chapter_and_thumbnail_arguments_are_validated_before_side_effects() {
        // 章节扫描/OCR/写入/拆集：相对路径必须在触达文件系统/进程前拒绝。
        for (command, args) in [
            ("chapter_scan", json!({ "source": "relative.mpls" })),
            ("chapter_ocr", json!({ "imagePath": "menu.png", "count": 3 })),
            ("chapter_preview", json!({ "imagePath": "menu.png" })),
            (
                "chapter_apply",
                json!({ "mkvPath": "movie.mkv", "chapters": [] }),
            ),
            (
                "chapter_mkv_split",
                json!({
                    "request": {
                        "sourceMkv": "relative.mkv",
                        "outputDir": "out",
                        "segments": []
                    }
                }),
            ),
            (
                "bgm_write_sidecar",
                json!({ "outputPath": "relative.mkv", "subjectId": 1 }),
            ),
            (
                "tmdb_apply",
                json!({ "outputPath": "relative.mkv", "movieId": 1 }),
            ),
        ] {
            match dispatch(None, command, &args).unwrap_err() {
                DispatchError::InvalidPath(message) => {
                    assert!(message.contains("WEBUI_INVALID_PATH"), "{command}: {message}");
                }
                other => panic!("{command} 应为路径校验错误，实际 {other:?}（args={args}）"),
            }
        }

        // 绝对路径的拆集请求通过路径校验后，缺 EngineRuntime → Unavailable（不启动 mkvmerge）。
        let error = dispatch(
            None,
            "chapter_mkv_split",
            &json!({
                "request": {
                    "sourceMkv": if cfg!(windows) { "D:\\\\Rips\\\\a.mkv" } else { "/mnt/rips/a.mkv" },
                    "outputDir": if cfg!(windows) { "D:\\\\Rips\\\\out" } else { "/mnt/rips/out" },
                    "segments": []
                }
            }),
        )
        .unwrap_err();
        assert_eq!(error, DispatchError::Unavailable);

        // 缩略图来源同样必须是绝对路径；缺 request 时是参数错误。
        assert!(matches!(
            dispatch(None, "disc_title_thumbnails", &json!({})).unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
        assert!(matches!(
            dispatch(
                None,
                "disc_title_thumbnails",
                &json!({ "request": { "path": "relative.iso", "items": [] } })
            )
            .unwrap_err(),
            DispatchError::InvalidPath(_)
        ));
    }

    #[test]
    fn media_handoff_requires_absolute_server_path() {
        let error = dispatch(
            None,
            "webui_media_handoff",
            &json!({ "path": "relative/movie.mkv" }),
        )
        .unwrap_err();
        assert!(matches!(error, DispatchError::InvalidPath(_)));
        let error = dispatch(None, "webui_media_handoff", &json!({})).unwrap_err();
        assert!(matches!(error, DispatchError::InvalidArguments(_)));
    }

    #[test]
    fn relative_output_paths_are_rejected_before_any_side_effect() {
        let error = dispatch(
            None,
            "makemkv_rip_start",
            &json!({ "request": { "outputDir": "relative/out" } }),
        )
        .unwrap_err();
        match error {
            DispatchError::InvalidPath(message) => {
                assert!(message.contains("WEBUI_INVALID_PATH"), "{message}");
                assert!(message.contains("绝对路径"), "{message}");
            }
            other => panic!("应为路径校验错误，实际 {other:?}"),
        }

        let error = dispatch(
            None,
            "makemkv_backup_start",
            &json!({ "request": { "destination": "" } }),
        )
        .unwrap_err();
        assert!(matches!(error, DispatchError::InvalidPath(_)));

        let error = dispatch(
            None,
            "archive_set_cover",
            &json!({ "id": "card-1", "sourcePath": "cover.jpg" }),
        )
        .unwrap_err();
        assert!(matches!(error, DispatchError::InvalidPath(_)));

        let error = dispatch(
            None,
            "headless_settings_set",
            &json!({
                "settings": complete_headless_settings(json!({ "outputDir": "rips/relative" }))
            }),
        )
        .unwrap_err();
        assert!(matches!(error, DispatchError::InvalidPath(_)));
    }

    #[test]
    fn absolute_paths_pass_validation_then_hit_unavailable() {
        // 绝对路径通过校验后，没有 EngineRuntime 时应停在 Unavailable（不会执行任何命令）。
        let error = dispatch(
            None,
            "makemkv_rip_start",
            &json!({ "request": { "outputDir": test_abs_path("Movie") } }),
        )
        .unwrap_err();
        assert_eq!(error, DispatchError::Unavailable);

        let error = dispatch(
            None,
            "headless_settings_set",
            &json!({
                "settings": complete_headless_settings(json!({ "outputDir": test_abs_path("") }))
            }),
        )
        .unwrap_err();
        assert_eq!(error, DispatchError::Unavailable);
    }

    #[test]
    fn malformed_arguments_are_rejected_without_panicking() {
        assert!(matches!(
            dispatch(None, "logs_tail", &json!({ "limit": "many" })).unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
        assert!(matches!(
            dispatch(None, "archive_get", &json!({ "id": 42 })).unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
        assert!(matches!(
            dispatch(
                None,
                "makemkv_rip_start",
                &json!({ "request": "not-an-object" })
            )
            .unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
        assert!(matches!(
            dispatch(None, "makemkv_backup_cancel", &json!({})).unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
        assert!(matches!(
            dispatch(None, "bgm_subject", &json!({ "id": "x" })).unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
        assert!(matches!(
            dispatch(None, "tmdb_tv_season", &json!({ "tvId": 1 })).unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
    }

    #[test]
    fn path_validation_helpers_reject_controls_and_relative() {
        assert!(require_absolute_path("X", &test_abs_path("a")).is_ok());
        for bad in ["", "  ", "relative", "D:\\a\nb", "D:\\a\0b"] {
            assert!(
                require_absolute_path("输出目录", bad).is_err(),
                "非法路径被放行：{bad:?}"
            );
        }
        assert!(require_absolute_optional("X", None).is_ok());
    }

    #[test]
    fn write_outputs_reject_roots_and_parent_traversal_before_any_command() {
        #[cfg(windows)]
        let root = r"C:\";
        #[cfg(not(windows))]
        let root = "/";
        #[cfg(windows)]
        let traversal = r"D:\Rips\..\Escape";
        #[cfg(not(windows))]
        let traversal = "/mnt/rips/../escape";

        // 两个文件系统根写法都必须被写路径辅助函数拒绝。
        assert!(require_non_root_output_path("输出目录", r"C:\").is_err());
        assert!(require_non_root_output_path("输出目录", "/").is_err());
        assert!(require_absolute_path("输出目录", traversal).is_err(), "绝对路径中的 .. 也必须拒绝");

        let cases_for = |output: &str| -> Vec<(&'static str, Value)> {
            vec![
                (
                    "makemkv_rip_start",
                    json!({ "request": { "outputDir": output } }),
                ),
                (
                    "makemkv_backup_start",
                    json!({ "request": { "destination": output } }),
                ),
                (
                    "cd_rip_start",
                    json!({
                        "request": {
                            "drive": "F",
                            "outputDir": output,
                            "wholeImage": false,
                            "splitTracks": false,
                            "keepHtoa": false,
                            "flacLevel": 5,
                            "accurateRip": false,
                            "ctdb": false
                        }
                    }),
                ),
                (
                    "headless_settings_set",
                    json!({
                        "settings": complete_headless_settings(json!({ "outputDir": output }))
                    }),
                ),
                (
                    "chapter_apply",
                    json!({ "mkvPath": output, "chapters": [] }),
                ),
                (
                    "chapter_mkv_split",
                    json!({
                        "request": {
                            "sourceMkv": test_abs_path("a.mkv"),
                            "outputDir": output,
                            "segments": []
                        }
                    }),
                ),
                (
                    "bgm_write_sidecar",
                    json!({ "outputPath": output, "subjectId": 1 }),
                ),
                (
                    "tmdb_apply",
                    json!({ "outputPath": output, "movieId": 1 }),
                ),
            ]
        };

        for path in [root, traversal] {
            for (command, args) in cases_for(path) {
                match dispatch(None, command, &args).unwrap_err() {
                    DispatchError::InvalidPath(message) => assert!(
                        message.contains("WEBUI_INVALID_PATH"),
                        "{command}: {message}"
                    ),
                    other => panic!(
                        "{command} 应在触达命令前拒绝路径 {path:?}，实际 {other:?}（args={args}）"
                    ),
                }
            }
        }

        // 只读路径同样拒绝 `..`；这些命令在参数校验失败时不会触达文件系统/光驱。
        for (command, args) in [
            ("chapter_scan", json!({ "source": traversal })),
            (
                "chapter_ocr",
                json!({ "imagePath": traversal, "count": 1 }),
            ),
            ("chapter_preview", json!({ "imagePath": traversal })),
            (
                "disc_title_thumbnails",
                json!({ "request": { "path": traversal, "items": [] } }),
            ),
            ("webui_media_handoff", json!({ "path": traversal })),
            (
                "archive_set_cover",
                json!({ "id": "card-1", "sourcePath": traversal }),
            ),
        ] {
            match dispatch(None, command, &args).unwrap_err() {
                DispatchError::InvalidPath(message) => {
                    assert!(message.contains("WEBUI_INVALID_PATH"), "{command}: {message}");
                }
                other => panic!(
                    "{command} 应拒绝含 .. 的路径 {traversal:?}，实际 {other:?}（args={args}）"
                ),
            }
        }
    }

    #[test]
    fn read_only_optical_roots_still_pass_scan_validation() {
        // `chapter_scan` / `disc_title_thumbnails` 分支直接复用 require_absolute_path；
        // 这里只调用同一校验函数，不调用命令本身（绝不探测/读取物理光驱）。
        #[cfg(windows)]
        {
            assert_eq!(
                require_absolute_path("章节扫描来源", r"G:\"),
                Ok(()),
                "只读章节扫描必须允许挂载的光驱根"
            );
            assert_eq!(require_absolute_path("缩略图来源", r"G:\"), Ok(()));
            assert!(require_non_root_output_path("输出目录", r"G:\").is_err());
            assert!(require_non_root_output_path("输出目录", r"C:\").is_err());
        }
        #[cfg(not(windows))]
        {
            assert_eq!(require_absolute_path("章节扫描来源", "/"), Ok(()));
            assert!(require_non_root_output_path("输出目录", "/").is_err());
        }
    }

    #[test]
    fn chapter_scan_for_split_requires_a_boolean_and_a_local_absolute_source() {
        for flag in [json!("true"), json!(1), json!([]), json!({})] {
            let args = json!({ "source": test_abs_path("movie.mkv"), "forSplit": flag });
            assert!(matches!(
                dispatch(None, "chapter_scan", &args),
                Err(DispatchError::InvalidArguments(message)) if message.contains("forSplit")
            ));
        }
        for source in ["relative.mkv".to_string(), test_abs_path("../movie.mkv")] {
            let args = json!({ "source": source, "forSplit": true });
            assert!(matches!(
                dispatch(None, "chapter_scan", &args),
                Err(DispatchError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn chapter_scan_source_accepts_iso_and_file_prefixes_and_rejects_relative_or_traversal() {
        #[cfg(windows)]
        {
            assert_eq!(
                require_chapter_scan_source("章节扫描来源", r"iso:C:\Temp\disc.iso"),
                Ok(())
            );
            assert_eq!(
                require_chapter_scan_source("章节扫描来源", r"ISO:G:\"),
                Ok(())
            );
            assert_eq!(
                require_chapter_scan_source("章节扫描来源", r"file:D:\sample-disc-backup"),
                Ok(())
            );
            assert!(require_chapter_scan_source("章节扫描来源", r"iso:relative.iso").is_err());
            assert!(
                require_chapter_scan_source("章节扫描来源", r"iso:C:\Temp\..\evil.iso").is_err()
            );
            assert!(require_chapter_scan_source("章节扫描来源", "iso:").is_err());
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                require_chapter_scan_source("章节扫描来源", "iso:/mnt/c/Temp/disc.iso"),
                Ok(())
            );
            assert_eq!(
                require_chapter_scan_source("章节扫描来源", "file:/mnt/d/sample-disc-backup"),
                Ok(())
            );
            assert!(require_chapter_scan_source("章节扫描来源", "iso:relative.iso").is_err());
            assert!(
                require_chapter_scan_source("章节扫描来源", "iso:/mnt/c/../evil.iso").is_err()
            );
            assert!(require_chapter_scan_source("章节扫描来源", "iso:").is_err());
        }
    }

    #[test]
    fn headless_settings_set_requires_complete_get_object_and_keeps_legacy_complete_configs() {
        let complete = serde_json::to_value(HeadlessSettings::default()).expect("默认设置可序列化");

        // 完整 GET 对象通过参数校验；测试没有 EngineRuntime，因此停在 Unavailable（不会写盘）。
        assert_eq!(
            dispatch(
                None,
                "headless_settings_set",
                &json!({ "settings": complete.clone() })
            )
            .unwrap_err(),
            DispatchError::Unavailable
        );

        // 部分对象在触达运行期/设置文件前拒绝，避免缺字段被 serde 默认值静默重置。
        for args in [
            json!({}),
            json!({ "settings": null }),
            json!({ "settings": [] }),
            json!({ "settings": { "startOnLogin": true } }),
            json!({ "settings": { "enabled": true, "outputDir": "" } }),
        ] {
            match dispatch(None, "headless_settings_set", &args).unwrap_err() {
                DispatchError::InvalidArguments(message) => {
                    assert!(message.contains("WEBUI_INVALID_ARGUMENTS"), "{message}");
                }
                other => panic!(
                    "缺字段的 Headless 设置必须在命令前拒绝，实际 {other:?}（args={args}）"
                ),
            }
        }

        // 完整当前对象外的旧字段/别名仍兼容（旧客户端可继续使用完整旧配置）。
        let mut legacy = complete.clone();
        let object = legacy.as_object_mut().expect("默认设置必须是对象");
        object.remove("drivePolicies");
        let video = object.remove("videoEnabled").expect("videoEnabled");
        object.insert("autoStartOnInsert".to_string(), video);
        let cd = object.remove("cdEnabled").expect("cdEnabled");
        object.insert("autoRipCd".to_string(), cd);
        object.remove("ejectOnFailure");
        object.insert("failureEject".to_string(), json!("always"));
        object.insert("dryRun".to_string(), json!(false));
        object.insert("schemaVersion".to_string(), json!(2));
        let legacy_payload = complete_headless_settings_payload(&json!({ "settings": legacy }))
            .expect("旧完整配置应通过完整性校验");
        assert_eq!(legacy_payload["ejectOnFailure"].as_bool(), Some(true));
        assert_eq!(
            dispatch(
                None,
                "headless_settings_set",
                &json!({ "settings": legacy_payload })
            )
            .unwrap_err(),
            DispatchError::Unavailable
        );

        // 旧 dryRun=true 仍强制关闭自动抓取（与设置文件解析一致），不会误开真实任务。
        let mut legacy_dry_run = complete.clone();
        legacy_dry_run["enabled"] = json!(true);
        legacy_dry_run["dryRun"] = json!(true);
        let normalized =
            complete_headless_settings_payload(&json!({ "settings": legacy_dry_run }))
                .expect("旧 dryRun 完整配置应通过完整性校验");
        assert_eq!(normalized["enabled"].as_bool(), Some(false));

        // 类型错误仍按参数错误拒绝（不会走到设置文件）。
        let mut wrong_type = complete;
        wrong_type["maxConcurrent"] = Value::Null;
        assert!(matches!(
            dispatch(
                None,
                "headless_settings_set",
                &json!({ "settings": wrong_type })
            )
            .unwrap_err(),
            DispatchError::InvalidArguments(_)
        ));
    }
}
