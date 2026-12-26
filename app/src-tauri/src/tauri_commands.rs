//! 桌面 Tauri 命令适配层（薄包装）。
//!
//! 统一内核 [`blushift_engine`] 的命令层是**同步 `pub fn`**（不依赖 Tauri），桌面 shell
//! 在这里只做两件事：
//!
//! 1. 保留**完全一致**的 Tauri 命令名与 Rust 参数名（Tauri 默认把 snake_case 参数映射为
//!    camelCase，`app/src/lib/ipc.ts` 的 JS IPC 契约因此 100% 不变）；
//! 2. 把可能阻塞的命令放进 `tauri::async_runtime::spawn_blocking`，避免冻结 WebView2 主线程；
//!    纯内存/快速命令保持同步，直接读取 managed `Arc<EngineRuntime>`。
//!
//! 事件（`disc://event`、`cd://event`、`bdrip://event` 等）由 `lib.rs` 把
//! `EngineRuntime.events` 桥接到 Tauri `Emitter`，命令层不再持有 `AppHandle`。

use std::collections::HashMap;
use std::sync::Arc;

use blushift_engine::EngineRuntime;
use blushift_engine::chapter_menu;
use blushift_engine::commands;
use blushift_engine::deps::mpv_custom::MpvCustomSettings;
use blushift_engine::disc::thumbnail;
use blushift_engine::headless_daemon;
use blushift_engine::headless_daemon::config::HeadlessSettings;
use blushift_engine::makemkv::cli::MakemkvCliSettings;
use blushift_engine::metadata::bangumi;
use blushift_engine::platforms;
use blushift_engine::player;
use blushift_engine::video_meta::{episodes, tmdb};
use blushift_engine::webui;

use crate::archive;
use crate::dialog;

/// 在 Tauri blocking 线程池执行同步内核命令；join 失败统一映射为稳定错误码。
async fn run_blocking<T, F, E>(operation: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<String> + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(|error| format!("[INTERNAL_JOIN] 后台任务异常：{error}"))?
}

// ─────────────────────────────────────────────────────────────────────────────
// 应用 / 环境 / 原生对话框
// ─────────────────────────────────────────────────────────────────────────────

/// 应用信息（纯内存，同步）。
#[tauri::command]
pub fn app_info() -> commands::AppInfo {
    commands::app_info()
}

/// 原生文件选择器（Win32 通用对话框；取消返回 null；不执行命令/不读写文件）。
#[tauri::command]
pub async fn dialog_pick_file(
    options: Option<dialog::PickFileOptions>,
) -> Result<Option<String>, String> {
    dialog::dialog_pick_file(options).await
}

/// 原生目录选择器（Win32 通用对话框；取消返回 null）。
#[tauri::command]
pub async fn dialog_pick_folder(
    options: Option<dialog::PickFolderOptions>,
) -> Result<Option<String>, String> {
    dialog::dialog_pick_folder(options).await
}

#[tauri::command]
pub async fn probe_environment() -> Result<Vec<blushift_engine::deps::ProbeResult>, String> {
    run_blocking(commands::probe_environment).await
}

#[tauri::command]
pub async fn probe_environment_lines() -> Result<Vec<String>, String> {
    run_blocking(commands::probe_environment_lines).await
}

#[tauri::command]
pub async fn resolve_mpv_path() -> Option<String> {
    tauri::async_runtime::spawn_blocking(commands::resolve_mpv_path)
        .await
        .ok()
        .flatten()
}

#[tauri::command]
pub async fn resolve_jre_home() -> Option<String> {
    tauri::async_runtime::spawn_blocking(commands::resolve_jre_home)
        .await
        .ok()
        .flatten()
}

// ─────────────────────────────────────────────────────────────────────────────
// mpv 自定义能力
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn mpv_custom_settings_get() -> Result<commands::MpvCustomSettingsResultDto, String> {
    run_blocking(commands::mpv_custom_settings_get).await
}

#[tauri::command]
pub async fn mpv_custom_settings_set(
    settings: MpvCustomSettings,
) -> Result<commands::MpvCustomSettingsResultDto, String> {
    run_blocking(move || commands::mpv_custom_settings_set(settings)).await
}

#[tauri::command]
pub async fn mpv_custom_smoke_test(
    settings: Option<MpvCustomSettings>,
) -> Result<commands::MpvCustomSmokeResultDto, String> {
    run_blocking(move || commands::mpv_custom_smoke_test(settings)).await
}

#[tauri::command]
pub async fn mpv_custom_import_config(
    source_path: String,
) -> Result<commands::MpvConfigImportResultDto, String> {
    run_blocking(move || commands::mpv_custom_import_config(source_path)).await
}

/// 仅 debug 构建注册（release 不暴露进程启动类诊断命令）。
#[cfg(debug_assertions)]
#[tauri::command]
pub async fn mpv_smoke_test(mpv_exe: Option<String>) -> Result<String, String> {
    run_blocking(move || commands::mpv_smoke_test(mpv_exe)).await
}

// ─────────────────────────────────────────────────────────────────────────────
// 依赖安装 / 更新
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn deps_status(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<commands::DepsStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::deps_status(&runtime)).await
}

#[tauri::command]
pub async fn deps_install(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    component_id: String,
    offline_zip: Option<String>,
    override_sha256: Option<String>,
) -> Result<commands::DepsInstallResultDto, commands::DepsInstallFailure> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || {
        commands::deps_install(&runtime, component_id, offline_zip, override_sha256)
    })
    .await
}

#[tauri::command]
pub fn deps_cancel_install(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    component_id: String,
) -> Result<commands::DepsCancelResultDto, String> {
    commands::deps_cancel_install(runtime.inner(), component_id)
}

#[tauri::command]
pub async fn deps_deploy_libmmbd(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<commands::DepsDeployResultDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::deps_deploy_libmmbd(&runtime)).await
}

#[tauri::command]
pub async fn deps_check_updates(
    force: Option<bool>,
) -> Result<blushift_engine::deps::updates::DepsUpdatesDto, String> {
    run_blocking(move || commands::deps_check_updates(force)).await
}

#[tauri::command]
pub async fn deps_set_update_channel(
    channel: String,
    confirmed: bool,
) -> Result<commands::DepsUpdateChannelDto, String> {
    run_blocking(move || commands::deps_set_update_channel(channel, confirmed)).await
}

#[tauri::command]
pub async fn deps_install_latest(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    component_id: String,
    trust_sha256: Option<String>,
) -> Result<commands::DepsLatestInstallResultDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::deps_install_latest(&runtime, component_id, trust_sha256)).await
}

#[tauri::command]
pub async fn deps_rollback(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    component_id: String,
) -> Result<commands::DepsRollbackResultDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::deps_rollback(&runtime, component_id)).await
}

#[tauri::command]
pub async fn deps_keydb_status(
) -> Result<blushift_engine::deps::keydb::KeyDbStatusDto, String> {
    run_blocking(commands::deps_keydb_status).await
}

#[tauri::command]
pub async fn deps_keydb_update(
    offline_zip: Option<String>,
) -> Result<blushift_engine::deps::keydb::KeyDbUpdateOutcome, String> {
    run_blocking(move || commands::deps_keydb_update(offline_zip)).await
}

#[tauri::command]
pub async fn deps_keydb_restore(
) -> Result<blushift_engine::deps::keydb::KeyDbUpdateOutcome, String> {
    run_blocking(commands::deps_keydb_restore).await
}

#[tauri::command]
pub fn vendor_links() -> Vec<blushift_engine::deps::vendor::VendorLinksEntry> {
    commands::vendor_links()
}

#[tauri::command]
pub fn open_vendor_link(
    component_id: String,
    kind: String,
) -> Result<commands::VendorLinkOpenDto, String> {
    commands::open_vendor_link(component_id, kind)
}

// ─────────────────────────────────────────────────────────────────────────────
// 日志 / 输出目录
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub fn logs_tail(
    limit: Option<usize>,
    level: Option<String>,
    query: Option<String>,
) -> Result<blushift_engine::logging::LogsTailDto, String> {
    commands::logs_tail(limit, level, query)
}

#[tauri::command]
pub async fn logs_export(
    path: String,
) -> Result<blushift_engine::logging::LogsExportDto, String> {
    run_blocking(move || commands::logs_export(path)).await
}

#[tauri::command]
pub async fn logs_clear() -> Result<blushift_engine::logging::LogsClearDto, String> {
    run_blocking(commands::logs_clear).await
}

#[tauri::command]
pub fn logs_open_dir() -> Result<blushift_engine::logging::LogsOpenDirDto, String> {
    commands::logs_open_dir()
}

#[tauri::command]
pub async fn open_output_dir(path: String) -> Result<String, String> {
    run_blocking(move || commands::open_output_dir(path)).await
}

// ─────────────────────────────────────────────────────────────────────────────
// 光驱 / SCSI / 驱动模式
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn disc_list_drives() -> Result<Vec<commands::DriveSummary>, String> {
    run_blocking(commands::disc_list_drives).await
}

#[tauri::command]
pub async fn disc_eject_tray(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    letter: String,
) -> Result<String, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::disc_eject_tray(&runtime, letter)).await
}

#[tauri::command]
pub async fn disc_close_tray(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    letter: String,
) -> Result<String, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::disc_close_tray(&runtime, letter)).await
}

#[tauri::command]
pub fn disc_lease_snapshot(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Vec<commands::DriveLeaseDto> {
    commands::disc_lease_snapshot(runtime.inner())
}

#[tauri::command]
pub async fn disc_probe_drive(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    letter: String,
    allow_spti: Option<bool>,
) -> Result<commands::DiscInfoDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::disc_probe_drive(&runtime, letter, allow_spti)).await
}

#[tauri::command]
pub async fn scsi_probe_drive(letter: String) -> Result<commands::ScsiDriveDto, String> {
    run_blocking(move || commands::scsi_probe_drive(letter)).await
}

#[tauri::command]
pub async fn drive_helper_status(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    start: Option<bool>,
) -> Result<commands::DriveHelperStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::drive_helper_status(&runtime, start)).await
}

#[tauri::command]
pub async fn drive_mode_probe(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    letter: String,
) -> Result<commands::DriveModeProbeDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::drive_mode_probe(&runtime, letter)).await
}

#[tauri::command]
pub async fn drive_mode_apply(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    letter: String,
    scenario: String,
    confirm: Option<bool>,
) -> Result<commands::DriveModeApplyDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::drive_mode_apply(&runtime, letter, scenario, confirm)).await
}

#[tauri::command]
pub fn drive_mode_settings_get() -> commands::DriveModeSettingsDto {
    commands::drive_mode_settings_get()
}

#[tauri::command]
pub fn drive_mode_settings_set(
    update: commands::DriveModeSettingsUpdateDto,
) -> Result<commands::DriveModeSettingsDto, String> {
    commands::drive_mode_settings_set(update)
}

// ─────────────────────────────────────────────────────────────────────────────
// 本地媒体规划 / CD 抓轨与元数据
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn player_plan_local_media(
    path: String,
) -> Result<commands::LocalMediaPlanDto, String> {
    run_blocking(move || commands::player_plan_local_media(path)).await
}

#[tauri::command]
pub async fn cd_list_drives() -> Result<Vec<commands::CdDriveDto>, String> {
    run_blocking(commands::cd_list_drives).await
}

#[tauri::command]
pub async fn cd_probe_toc(letter: String) -> Result<commands::CdProbeDto, String> {
    run_blocking(move || commands::cd_probe_toc(letter)).await
}

#[tauri::command]
pub async fn cd_lookup_metadata(
    toc: commands::CdTocDto,
    fetch_cover: bool,
    timeout_ms: Option<u64>,
    search_query: Option<String>,
) -> Result<commands::CdMetadataDto, String> {
    run_blocking(move || commands::cd_lookup_metadata(toc, fetch_cover, timeout_ms, search_query))
        .await
}

#[tauri::command]
pub async fn cd_lookup_metadata_release(
    toc: commands::CdTocDto,
    release_mbid: String,
    fetch_cover: bool,
    timeout_ms: Option<u64>,
) -> Result<commands::CdMetadataDto, String> {
    run_blocking(move || {
        commands::cd_lookup_metadata_release(toc, release_mbid, fetch_cover, timeout_ms)
    })
    .await
}

#[tauri::command]
pub async fn cd_lookup_metadata_candidate(
    toc: commands::CdTocDto,
    source: String,
    candidate_id: String,
    kind: Option<String>,
    fetch_cover: bool,
    timeout_ms: Option<u64>,
    search_query: Option<String>,
) -> Result<commands::CdMetadataDto, String> {
    run_blocking(move || {
        commands::cd_lookup_metadata_candidate(
            toc,
            source,
            candidate_id,
            kind,
            fetch_cover,
            timeout_ms,
            search_query,
        )
    })
    .await
}

#[tauri::command]
pub async fn cd_search_metadata(
    query: String,
    entity: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<commands::CdMetadataSearchDto, String> {
    run_blocking(move || commands::cd_search_metadata(query, entity, timeout_ms)).await
}

#[tauri::command]
pub async fn cd_lookup_metadata_platform_url(
    toc: commands::CdTocDto,
    url: String,
    fetch_cover: bool,
    timeout_ms: Option<u64>,
    confirm_risk: bool,
) -> Result<commands::CdMetadataDto, String> {
    run_blocking(move || {
        commands::cd_lookup_metadata_platform_url(
            toc,
            url,
            fetch_cover,
            timeout_ms,
            confirm_risk,
        )
    })
    .await
}

#[tauri::command]
pub async fn cd_metadata_settings_get() -> Result<commands::CdMetadataSettingsDto, String> {
    run_blocking(commands::cd_metadata_settings_get).await
}

#[tauri::command]
pub async fn cd_metadata_settings_set(
    settings: commands::CdMetadataSettingsUpdateDto,
) -> Result<commands::CdMetadataSettingsDto, String> {
    run_blocking(move || commands::cd_metadata_settings_set(settings)).await
}

#[tauri::command]
pub async fn cd_lyrics_settings_get() -> Result<commands::CdLyricsSettingsDto, String> {
    run_blocking(commands::cd_lyrics_settings_get).await
}

#[tauri::command]
pub async fn cd_lyrics_settings_set(
    settings: commands::CdLyricsSettingsUpdateDto,
) -> Result<commands::CdLyricsSettingsDto, String> {
    run_blocking(move || commands::cd_lyrics_settings_set(settings)).await
}

#[tauri::command]
pub async fn cd_lyrics_lookup(
    request: commands::CdLyricsLookupRequestDto,
) -> Result<commands::CdLyricsLookupDto, String> {
    run_blocking(move || commands::cd_lyrics_lookup(request)).await
}

#[tauri::command]
pub async fn cd_lyrics_import(path: String) -> Result<commands::CdLyricsImportDto, String> {
    run_blocking(move || commands::cd_lyrics_import(path)).await
}

#[tauri::command]
pub async fn cd_tool_status() -> Result<commands::CdToolStatusDto, String> {
    run_blocking(commands::cd_tool_status).await
}

#[tauri::command]
pub async fn bgm_search(
    keyword: String,
    type_filter: Option<String>,
) -> Result<bangumi::BgmSearchDto, String> {
    run_blocking(move || commands::bgm_search(keyword, type_filter)).await
}

#[tauri::command]
pub async fn bgm_subject(id: u32) -> Result<bangumi::BgmSubjectReportDto, String> {
    run_blocking(move || commands::bgm_subject(id)).await
}

#[tauri::command]
pub async fn bgm_episodes(
    subject_id: u32,
    specials: Option<bool>,
) -> Result<bangumi::BgmEpisodesReportDto, String> {
    run_blocking(move || commands::bgm_episodes(subject_id, specials.unwrap_or(false))).await
}

#[tauri::command]
pub async fn bgm_write_sidecar(
    output_path: String,
    subject_id: u32,
    write_cover: bool,
    media_kind: Option<String>,
) -> Result<bangumi::BgmSidecarDto, String> {
    run_blocking(move || {
        commands::bgm_write_sidecar(output_path, subject_id, write_cover, media_kind)
    })
    .await
}

// ─────────────────────────────────────────────────────────────────────────────
// TMDB 影视刮削（BD/DVD；用户显式搜索/应用才联网）
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn tmdb_settings_get() -> Result<tmdb::TmdbSettingsDto, String> {
    run_blocking(tmdb::tmdb_settings_get).await
}

#[tauri::command]
pub async fn tmdb_settings_set(
    update: tmdb::TmdbSettingsUpdateDto,
) -> Result<tmdb::TmdbSettingsDto, String> {
    run_blocking(move || tmdb::tmdb_settings_set(update)).await
}

#[tauri::command]
pub async fn tmdb_search(
    keyword: String,
    year: Option<u32>,
    language: Option<String>,
    api_key: Option<String>,
) -> Result<tmdb::TmdbSearchDto, String> {
    run_blocking(move || tmdb::tmdb_search(keyword, year, language, api_key)).await
}

#[tauri::command]
pub async fn tmdb_movie(
    id: u64,
    language: Option<String>,
    api_key: Option<String>,
) -> Result<tmdb::TmdbMovieReportDto, String> {
    run_blocking(move || tmdb::tmdb_movie(id, language, api_key)).await
}

#[tauri::command]
pub async fn tmdb_apply(
    output_path: String,
    movie_id: u64,
    write_poster: bool,
    language: Option<String>,
    api_key: Option<String>,
) -> Result<tmdb::TmdbApplyReportDto, String> {
    run_blocking(move || tmdb::tmdb_apply(output_path, movie_id, write_poster, language, api_key))
        .await
}

#[tauri::command]
pub async fn tmdb_tv_search(
    keyword: String,
    year: Option<u32>,
    language: Option<String>,
) -> Result<tmdb::TmdbTvSearchDto, String> {
    run_blocking(move || tmdb::tmdb_tv_search(keyword, year, language)).await
}

#[tauri::command]
pub async fn tmdb_tv_details(
    tv_id: u32,
    language: Option<String>,
) -> Result<tmdb::TmdbTvDetailsDto, String> {
    run_blocking(move || tmdb::tmdb_tv_details(tv_id, language)).await
}

#[tauri::command]
pub async fn tmdb_tv_season(
    tv_id: u32,
    season_number: u32,
    language: Option<String>,
) -> Result<tmdb::TmdbTvSeasonDto, String> {
    run_blocking(move || tmdb::tmdb_tv_season(tv_id, season_number, language)).await
}

#[tauri::command]
pub async fn episode_write_nfos(
    entries: Vec<episodes::EpisodeEntry>,
) -> Result<Vec<String>, String> {
    run_blocking(move || episodes::write_nfos(entries)).await
}

#[tauri::command]
pub async fn auto_update(
    request: commands::AutoUpdateRequestDto,
) -> Result<commands::AutoUpdateResponseDto, String> {
    run_blocking(move || commands::auto_update(request)).await
}

#[tauri::command]
pub async fn cd_rip_start(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    request: commands::CdRipRequestDto,
) -> Result<commands::CdRipStartedDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::cd_rip_start(&runtime, request)).await
}

#[tauri::command]
pub fn cd_rip_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    job_id: Option<String>,
    drive: Option<String>,
) -> Result<(), String> {
    commands::cd_rip_cancel(runtime.inner(), job_id, drive)
}

#[tauri::command]
pub fn cd_job_status(runtime: tauri::State<'_, Arc<EngineRuntime>>) -> commands::CdJobStatusDto {
    commands::cd_job_status(runtime.inner())
}

#[tauri::command]
pub async fn cd_calibration_start(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    drive: String,
    options: Option<commands::CdCalibrationOptionsDto>,
    reference_disc: Option<String>,
    method: Option<String>,
) -> Result<commands::CdCalibrationStartedDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || {
        commands::cd_calibration_start(&runtime, drive, options, reference_disc, method)
    })
    .await
}

#[tauri::command]
pub fn cd_calibration_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    job_id: String,
) -> Result<(), String> {
    commands::cd_calibration_cancel(runtime.inner(), job_id)
}

#[tauri::command]
pub fn cd_calibration_result(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> commands::CdCalibrationJobStatusDto {
    commands::cd_calibration_result(runtime.inner())
}

#[tauri::command]
pub async fn cd_calibration_status(
    drive: String,
) -> Result<commands::CdCalibrationStatusDto, String> {
    run_blocking(move || commands::cd_calibration_status(drive)).await
}

#[tauri::command]
pub async fn cd_calibration_apply(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    drive: String,
    offset: i32,
    origin: String,
    confirm: bool,
    identity: Option<commands::CdCalibrationIdentityDto>,
) -> Result<commands::CdCalibrationRecordDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || {
        commands::cd_calibration_apply(&runtime, drive, offset, origin, confirm, identity)
    })
    .await
}

#[tauri::command]
pub async fn cd_calibration_clear(
    drive: Option<String>,
    clear_all: Option<bool>,
) -> Result<usize, String> {
    run_blocking(move || commands::cd_calibration_clear(drive, clear_all)).await
}

#[tauri::command]
pub async fn cd_auto_calibrate(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    drive: String,
    fixed_offset: Option<i32>,
    force: Option<bool>,
) -> Result<commands::CdCalibrationStartedDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::cd_auto_calibrate(&runtime, drive, fixed_offset, force)).await
}

// ─────────────────────────────────────────────────────────────────────────────
// BD/DVD 探测 / MakeMKV
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn disc_list_titles(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    request: Option<commands::DiscListTitlesRequest>,
) -> Result<blushift_engine::makemkv::titles::DiscTitlesDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::disc_list_titles(&runtime, request)).await
}

#[tauri::command]
pub fn disc_probe_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    probe_id: Option<String>,
) -> Result<String, String> {
    commands::disc_probe_cancel(runtime.inner(), probe_id)
}

#[tauri::command]
pub fn disc_probe_status(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> commands::DiscProbeStatusDto {
    commands::disc_probe_status(runtime.inner())
}

#[tauri::command]
pub async fn disc_title_thumbnails(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    request: thumbnail::TitleThumbnailsRequest,
) -> Result<commands::TitleThumbnailsDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::disc_title_thumbnails(&runtime, request)).await
}

#[tauri::command]
pub fn disc_title_thumbnail_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<(), String> {
    commands::disc_title_thumbnail_cancel(runtime.inner())
}

#[tauri::command]
pub async fn makemkv_rip_start(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    request: commands::BdRipRequestDto,
) -> Result<commands::BdRipStartedDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::makemkv_rip_start(&runtime, request)).await
}

#[tauri::command]
pub fn makemkv_rip_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    job_id: Option<String>,
    drive: Option<String>,
) -> Result<(), String> {
    commands::makemkv_rip_cancel(runtime.inner(), job_id, drive)
}

#[tauri::command]
pub fn makemkv_rip_status(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> commands::BdRipJobStatusDto {
    commands::makemkv_rip_status(runtime.inner())
}

#[tauri::command]
pub async fn makemkv_cli_drives(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<commands::MakemkvCliDrivesDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::makemkv_cli_drives(&runtime)).await
}

#[tauri::command]
pub async fn makemkv_drive_details(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    drive: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<commands::MakemkvDriveDetailsDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::makemkv_drive_details(&runtime, drive, timeout_ms)).await
}

#[tauri::command]
pub async fn drive_standard_info(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    letter: String,
) -> Result<commands::DriveStandardInfoDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::drive_standard_info(&runtime, letter)).await
}

#[tauri::command]
pub async fn drive_self_test(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    letter: String,
) -> Result<commands::DriveSelfTestDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::drive_self_test(&runtime, letter)).await
}

#[tauri::command]
pub fn makemkv_cli_settings_get() -> commands::MakemkvCliSettingsResultDto {
    commands::makemkv_cli_settings_get()
}

#[tauri::command]
pub fn makemkv_cli_settings_set(
    settings: MakemkvCliSettings,
) -> Result<commands::MakemkvCliSettingsResultDto, String> {
    commands::makemkv_cli_settings_set(settings)
}

#[tauri::command]
pub fn makemkv_cli_run_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    job_id: Option<String>,
) -> Result<String, String> {
    commands::makemkv_cli_run_cancel(runtime.inner(), job_id)
}

#[tauri::command]
pub async fn makemkv_firmware_run(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    request: commands::MakemkvFirmwareRequestDto,
) -> Result<commands::MakemkvCliRawResultDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::makemkv_firmware_run(&runtime, request)).await
}

#[tauri::command]
pub async fn makemkv_reg(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    key: String,
    confirm_risk: Option<bool>,
    timeout_ms: Option<u64>,
) -> Result<commands::MakemkvCliRawResultDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::makemkv_reg(&runtime, key, confirm_risk, timeout_ms)).await
}

#[tauri::command]
pub async fn makemkv_raw(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    args: Vec<String>,
    confirm_risk: Option<bool>,
    timeout_ms: Option<u64>,
) -> Result<commands::MakemkvCliRawResultDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::makemkv_raw(&runtime, args, confirm_risk, timeout_ms)).await
}

#[tauri::command]
pub async fn makemkv_backup_start(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    request: commands::MakemkvBackupRequestDto,
) -> Result<commands::MakemkvBackupStartedDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || commands::makemkv_backup_start(&runtime, request)).await
}

#[tauri::command]
pub fn makemkv_backup_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    job_id: String,
) -> Result<(), String> {
    commands::makemkv_backup_cancel(runtime.inner(), job_id)
}

#[tauri::command]
pub fn makemkv_backup_status(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> commands::MakemkvBackupJobStatusDto {
    commands::makemkv_backup_status(runtime.inner())
}

// ─────────────────────────────────────────────────────────────────────────────
// Headless V2
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn headless_settings_get(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<headless_daemon::HeadlessStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || headless_daemon::headless_settings_get(&runtime)).await
}

#[tauri::command]
pub async fn headless_settings_set(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    settings: HeadlessSettings,
    expected_revision: Option<String>,
) -> Result<headless_daemon::HeadlessStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || {
        headless_daemon::headless_settings_set_checked(
            &runtime,
            settings,
            expected_revision.as_deref(),
            false,
        )
    })
    .await
}

#[tauri::command]
pub fn headless_status(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> headless_daemon::HeadlessStatusDto {
    headless_daemon::headless_status(runtime.inner())
}

#[tauri::command]
pub async fn headless_run_now(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    drive: Option<String>,
) -> Result<headless_daemon::HeadlessStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || headless_daemon::headless_run_now(&runtime, drive)).await
}

#[tauri::command]
pub async fn capture_history_list() -> Result<Vec<blushift_engine::capture_history::Capture>, String>
{
    run_blocking(blushift_engine::capture_history::list).await
}

#[tauri::command]
pub async fn capture_history_check(
    query: blushift_engine::capture_history::CaptureQuery,
) -> Result<Option<blushift_engine::capture_history::CheckedCapture>, String> {
    run_blocking(move || blushift_engine::capture_history::check(query)).await
}

#[tauri::command]
pub async fn capture_history_write_nfos(
    job_id: String,
    entries: Vec<episodes::RecordedEpisode>,
) -> Result<Vec<String>, String> {
    run_blocking(move || blushift_engine::capture_history::write_nfos(&job_id, entries)).await
}

#[tauri::command]
pub async fn capture_history_forget(job_id: String) -> Result<(), String> {
    run_blocking(move || blushift_engine::capture_history::forget(&job_id)).await
}

#[tauri::command]
pub async fn headless_resolve_review(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    review_id: String,
    title_ids: Option<Vec<u32>>,
) -> Result<headless_daemon::HeadlessStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || headless_daemon::headless_resolve_review(&runtime, review_id, title_ids))
        .await
}

#[tauri::command]
pub async fn headless_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    drive: Option<String>,
) -> Result<headless_daemon::HeadlessStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || headless_daemon::headless_cancel(&runtime, drive)).await
}

// ─────────────────────────────────────────────────────────────────────────────
// 档案盒（quarantine 在桌面 crate；WebUI 通过 ArchiveHook 复用同一实现）
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn archive_list() -> Result<archive::ArchiveListDto, String> {
    run_blocking(archive::list_for_process).await
}

#[tauri::command]
pub async fn archive_get(id: String) -> Result<archive::ArchiveEntryDto, String> {
    run_blocking(move || archive::get_for_process(&id)).await
}

#[tauri::command]
pub async fn archive_record(
    record: archive::store::ArchiveRecordInput,
) -> Result<archive::ArchiveRecordResultDto, String> {
    run_blocking(move || archive::record_for_process(&record)).await
}

#[tauri::command]
pub async fn archive_update(
    id: String,
    patch: archive::store::ArchiveUpdatePatch,
) -> Result<archive::ArchiveEntryDto, String> {
    run_blocking(move || archive::update_for_process(&id, &patch)).await
}

#[tauri::command]
pub async fn archive_set_cover(
    id: String,
    source_path: Option<String>,
) -> Result<archive::ArchiveEntryDto, String> {
    run_blocking(move || archive::set_cover_for_process(&id, source_path.as_deref())).await
}

#[tauri::command]
pub async fn archive_delete(
    id: String,
    delete_files: Option<bool>,
) -> Result<archive::ArchiveDeleteResultDto, String> {
    run_blocking(move || archive::delete_for_process(&id, delete_files.unwrap_or(false))).await
}

#[tauri::command]
pub async fn archive_refresh_cover(
    id: String,
    force: Option<bool>,
) -> Result<archive::ArchiveCoverRefreshDto, String> {
    run_blocking(move || archive::refresh_cover_for_process(&id, force.unwrap_or(false))).await
}

/// **仅 debug 构建**：写入演示档案记录（无盘验证档案盒页面）。
#[cfg(debug_assertions)]
#[tauri::command]
pub async fn archive_seed_demo() -> Result<archive::ArchiveRecordResultDto, String> {
    run_blocking(archive::seed_demo_for_process).await
}

// ─────────────────────────────────────────────────────────────────────────────
// 平台扩展（PS3）
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn ps3_scan_path(path: String) -> Result<platforms::PlatformScan, String> {
    run_blocking(move || platforms::ps3_scan_path(path)).await
}

#[tauri::command]
pub async fn platform_support_config_get() -> Result<platforms::PlatformSupportConfigDto, String> {
    run_blocking(platforms::platform_support_config_get).await
}

#[tauri::command]
pub async fn platform_support_config_set(
    settings: platforms::PlatformSupportSettings,
) -> Result<platforms::PlatformSupportConfigDto, String> {
    run_blocking(move || platforms::platform_support_config_set(settings)).await
}

#[tauri::command]
pub async fn ps_disc_probe(path: String) -> Result<serde_json::Value, String> {
    run_blocking(move || platforms::ps_disc::probe(std::path::Path::new(&path))).await
}

#[tauri::command]
pub async fn ps_disc_workflow_run(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    task_id: String,
    request: platforms::ps_disc::Request,
    dry_run: bool,
) -> Result<serde_json::Value, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || platforms::ps_disc_workflow_run(&runtime, task_id, request, dry_run)).await
}

#[tauri::command]
pub async fn ps3_probe_drive(drive: String) -> Result<serde_json::Value, String> {
    run_blocking(move || platforms::ps3_workflow::probe(Some(&drive), None)).await
}

#[tauri::command]
pub async fn ps3_workflow_run(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    task_id: String,
    request: platforms::ps3_workflow::Request,
    dry_run: bool,
) -> Result<serde_json::Value, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || platforms::ps3_workflow_run(&runtime, task_id, request, dry_run)).await
}

#[tauri::command]
pub async fn ps3_decrypt_iso(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    task_id: String,
    input_path: String,
    output_dir: String,
    key_path: String,
    confirm_owned_disc: bool,
) -> Result<platforms::ps3_decrypt::DecryptReport, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || {
        platforms::ps3_decrypt_iso(
            &runtime,
            task_id,
            input_path,
            output_dir,
            key_path,
            confirm_owned_disc,
        )
    })
    .await
}

#[tauri::command]
pub async fn ps3_export_game(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    task_id: String,
    source_path: String,
    output_dir: String,
    confirm_owned_disc: bool,
) -> Result<platforms::ps3_export::ExportReport, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || {
        platforms::ps3_export_game(&runtime, task_id, source_path, output_dir, confirm_owned_disc)
    })
    .await
}

#[tauri::command]
pub fn ps3_task_cancel(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    task_id: String,
) -> Result<bool, String> {
    platforms::ps3_task_cancel(&runtime.platform_task, task_id)
}

// ─────────────────────────────────────────────────────────────────────────────
// WebUI / 能力注册表 / 媒体交接
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn webui_settings_get() -> Result<webui::WebUiSettingsDto, String> {
    run_blocking(webui::webui_settings_get).await
}

#[tauri::command]
pub async fn webui_settings_set(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    update: webui::WebUiSettingsUpdateDto,
) -> Result<webui::WebUiSettingsDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || webui::webui_settings_set(&runtime, update)).await
}

#[tauri::command]
pub async fn webui_start(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<webui::WebUiStatusDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || webui::webui_start(&runtime)).await
}

#[tauri::command]
pub async fn webui_stop() -> Result<webui::WebUiStatusDto, String> {
    run_blocking(webui::webui_stop).await
}

#[tauri::command]
pub async fn webui_status() -> Result<webui::WebUiStatusDto, String> {
    run_blocking(webui::webui_status).await
}

#[tauri::command]
pub async fn webui_open_panel() -> Result<webui::WebUiOpenResultDto, String> {
    run_blocking(webui::webui_open_panel).await
}

#[tauri::command]
pub async fn host_capabilities(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<webui::HostCapabilitiesResponse, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || webui::host_capabilities(&runtime)).await
}

#[tauri::command]
pub async fn webui_media_handoff(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    path: String,
) -> Result<webui::MediaHandoffDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || webui::webui_media_handoff(&runtime, path)).await
}

// ─────────────────────────────────────────────────────────────────────────────
// 播放器
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub fn player_status(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<player::PlayerStatus, String> {
    player::player_status(&runtime.player)
}

#[tauri::command]
pub async fn player_start(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    mpv_exe: String,
    url: String,
    extra_args: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
    disc_drive: Option<String>,
    volume: Option<f64>,
    audio_exclusive: Option<bool>,
    audio_spdif: Option<String>,
) -> Result<player::PlayerStatus, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || {
        player::player_start(
            &runtime,
            mpv_exe,
            url,
            extra_args,
            env,
            disc_drive,
            volume,
            audio_exclusive,
            audio_spdif,
        )
    })
    .await
}

#[tauri::command]
pub async fn player_stop(runtime: tauri::State<'_, Arc<EngineRuntime>>) -> Result<(), String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || player::player_stop(&runtime.player)).await
}

#[tauri::command]
pub async fn player_discnav(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    action: String,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<(), String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || player::player_discnav(&runtime.player, action, x, y)).await
}

#[tauri::command]
pub async fn player_get_property(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    name: String,
) -> Result<serde_json::Value, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || player::player_get_property(&runtime.player, name)).await
}

#[tauri::command]
pub async fn player_set_property(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    name: String,
    value: serde_json::Value,
) -> Result<(), String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || player::player_set_property(&runtime.player, name, value)).await
}

#[tauri::command]
pub async fn player_loadfile(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    url: String,
    per_file_opts: Option<serde_json::Value>,
) -> Result<(), String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || player::player_loadfile(&runtime.player, url, per_file_opts)).await
}

#[tauri::command]
pub async fn player_screenshot(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    path: String,
    flags: Option<String>,
) -> Result<(), String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || player::player_screenshot(&runtime.player, path, flags)).await
}

// ─────────────────────────────────────────────────────────────────────────────
// 章节名 OCR / MKV 分割
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn chapter_scan(
    source: String,
    mpls_id: Option<serde_json::Value>,
    for_split: Option<bool>,
) -> Result<chapter_menu::ChapterScanResponse, String> {
    run_blocking(move || chapter_menu::chapter_scan_for_ipc(source, mpls_id, for_split)).await
}

#[tauri::command]
pub async fn chapter_ocr(
    image_path: String,
    count: u32,
    language: Option<String>,
    engine: Option<String>,
) -> Result<chapter_menu::ChapterOcrDto, String> {
    run_blocking(move || chapter_menu::chapter_ocr(image_path, count, language, engine)).await
}

fn require_ai_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("[OCR_AI_CONFIG] Only the main window may use a provider".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn chapter_ai_save_key(
    window: tauri::WebviewWindow,
    provider: chapter_menu::vision::Provider,
) -> Result<String, String> {
    require_ai_window(&window)?;
    run_blocking(move || crate::chapter_credentials::save(provider)).await
}

#[tauri::command]
pub async fn chapter_ai_forget_key(
    window: tauri::WebviewWindow,
    provider: chapter_menu::vision::Provider,
    key_ref: String,
) -> Result<(), String> {
    require_ai_window(&window)?;
    run_blocking(move || crate::chapter_credentials::forget(provider, key_ref)).await
}

/// Listing models never reads a capture or a playlist.
#[tauri::command]
pub async fn chapter_ai_models(
    window: tauri::WebviewWindow,
    provider: chapter_menu::vision::Provider,
    key_ref: Option<String>,
) -> Result<Vec<chapter_menu::vision::Model>, String> {
    require_ai_window(&window)?;
    run_blocking(move || {
        let provider = crate::chapter_credentials::resolve(provider, key_ref)?;
        chapter_menu::vision::list_models(provider)
    })
    .await
}

/// Only an explicit desktop action can supply a provider or a picture.
#[tauri::command]
pub async fn chapter_ai_ocr(
    window: tauri::WebviewWindow,
    provider: chapter_menu::vision::Provider,
    model: String,
    preview: String,
    count: usize,
    key_ref: Option<String>,
) -> Result<chapter_menu::vision::MenuPage, String> {
    require_ai_window(&window)?;
    run_blocking(move || {
        let provider = crate::chapter_credentials::resolve(provider, key_ref)?;
        chapter_menu::vision::recognize(provider, model, preview, count)
    })
    .await
}

#[tauri::command]
pub async fn chapter_ocr_engine_status(
) -> Result<chapter_menu::paddle_ocr::PaddleOcrStatusDto, String> {
    run_blocking(chapter_menu::chapter_ocr_engine_status).await
}

#[tauri::command]
pub async fn chapter_ocr_install_models(
) -> Result<chapter_menu::paddle_ocr::PaddleOcrInstallDto, String> {
    run_blocking(chapter_menu::chapter_ocr_install_models).await
}

#[tauri::command]
pub fn chapter_ocr_cancel_install() -> Result<bool, String> {
    chapter_menu::chapter_ocr_cancel_install()
}

#[tauri::command]
pub async fn chapter_capture_menu(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
) -> Result<chapter_menu::ChapterCaptureDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || chapter_menu::chapter_capture_menu(&runtime.player)).await
}

#[tauri::command]
pub async fn chapter_preview(image_path: String) -> Result<String, String> {
    run_blocking(move || chapter_menu::chapter_preview(image_path)).await
}

#[tauri::command]
pub async fn chapter_apply(
    mkv_path: String,
    chapters: Vec<chapter_menu::ChapterInputDto>,
) -> Result<chapter_menu::ChapterApplyDto, String> {
    run_blocking(move || chapter_menu::chapter_apply(mkv_path, chapters)).await
}

#[tauri::command]
pub async fn chapter_tool_status() -> Result<chapter_menu::ChapterToolStatusDto, String> {
    run_blocking(chapter_menu::chapter_tool_status).await
}

#[tauri::command]
pub async fn chapter_set_tool_directory(
    directory: Option<String>,
) -> Result<chapter_menu::ChapterToolStatusDto, String> {
    run_blocking(move || chapter_menu::chapter_set_tool_directory(directory)).await
}

#[tauri::command]
pub async fn chapter_mkv_split(
    runtime: tauri::State<'_, Arc<EngineRuntime>>,
    request: chapter_menu::split::MkvSplitRequestDto,
) -> Result<chapter_menu::split::MkvSplitResultDto, String> {
    let runtime = Arc::clone(runtime.inner());
    run_blocking(move || chapter_menu::chapter_mkv_split(&runtime, request)).await
}

#[tauri::command]
pub fn chapter_mkv_split_cancel() -> Result<bool, String> {
    chapter_menu::chapter_mkv_split_cancel()
}
