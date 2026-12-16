//! 档案盒 A0：抓取历史归档（JSON schema v1 + 平面档案卡 UI 的后端命令）。
//!
//! 本模块是**独立的小模块**（不修改 `commands.rs` 的抓取/播放逻辑），只在抓取/备份/CD
//! 终态由前端调用 `archive_record` 落库：
//!
//! | 命令 | 说明 |
//! |---|---|
//! | `archive_list` | 列表摘要（index + 封面 data URL）；损坏/缺失索引自动从单条记录重建 |
//! | `archive_get` | 单条完整档案（含 `captures[]` 历史/标题表/曲目/哈希清单） |
//! | `archive_record` | 抓取终态落库（同一 `jobId` 幂等；同一强键归并 capture，不新增卡） |
//! | `archive_update` | 编辑标题/侧脊/备注/标签（持久化；侧脊编辑后不再被默认规则覆盖） |
//! | `archive_set_cover` | 导入/替换/移除封面（复制到 `covers/`，≤8 MiB，仅 JPEG/PNG/WebP） |
//! | `archive_refresh_cover` | 从最近抓取产物目录重新发现海报并导入封面（默认不覆盖用户手动封面） |
//! | `archive_delete` | 删除档案记录（**不动抓取产物**；A0 不接受 `deleteFiles=true`） |
//! | `archive_seed_demo` | **仅 debug 构建**：写入一条/一组演示记录，便于无盘验证页面 |
//!
//! # 存储位置
//!
//! `%LOCALAPPDATA%\Blushift\archive\`；`LOCALAPPDATA` 不可用时跟随便携布局
//! `<exe>\data\archive\`（由 [`blushift_engine::deps::env::ProbeEnv`] 决定）。
//!
//! # 安全边界
//!
//! - 不联网、不访问光驱、不启动外部进程；
//! - 档案写失败只把错误返回给 UI（前端只 toast 警告，不阻断抓取结果）；
//! - 删除记录只删 `entries/`、`index.json` 摘要与 `covers/` 缓存；产物路径只读展示；
//! - 封面只接受绝对路径；用户手动导入或从产物目录发现的海报都会按文件内容校验并复制到
//!   档案目录（不引用/不修改输出目录，不联网）。

pub mod store;

use std::time::SystemTime;
#[cfg(any(debug_assertions, test))]
use std::time::{Duration, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

use blushift_engine::webui::ipc::DispatchError;
use blushift_engine::{ArchiveHook, ArchiveRestResponse};

use store::{
    ARCHIVE_SCHEMA_VERSION, ArchiveDeleteOutcome, ArchiveEntry, ArchiveIndexEntry,
    ArchiveListSnapshot, ArchiveRecordInput, ArchiveRecordOutcome, ArchiveStore,
    ArchiveUpdatePatch,
};

/// `archive_list` 返回的列表项（索引摘要 + 封面 data URL）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveSummaryDto {
    #[serde(flatten)]
    pub summary: ArchiveIndexEntry,
    /// `data:<mime>;base64,…`（无封面/过大/读取失败为 null）。
    pub cover_data_url: Option<String>,
}

/// `archive_list` 返回。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveListDto {
    /// 档案 schema 版本。
    pub schema_version: u32,
    /// archive 根目录绝对路径（UI 页头展示，只读）。
    pub archive_root: String,
    /// 索引最近写入时间。
    pub updated_at: Option<String>,
    /// 卡片数量。
    pub total_entries: usize,
    /// 所有卡最近一次抓取的产物字节数合计。
    pub total_bytes: u64,
    /// 卡片摘要（按最近抓取时间倒序）。
    pub entries: Vec<ArchiveSummaryDto>,
    /// 索引修复/单条记录隔离等非致命提示。
    pub warnings: Vec<String>,
}

/// `archive_get` / 编辑类命令返回的单条档案。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntryDto {
    #[serde(flatten)]
    pub entry: ArchiveEntry,
    /// `data:<mime>;base64,…`（无封面为 null）。
    pub cover_data_url: Option<String>,
}

/// `archive_record` 返回。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveRecordResultDto {
    pub entry: ArchiveEntryDto,
    /// 是否新建卡。
    pub created: bool,
    /// 是否追加了一次抓取（重复 jobId 为 false）。
    pub added_capture: bool,
    /// 同一 `jobId` 重复落库（幂等命中）。
    pub duplicate: bool,
    pub warnings: Vec<String>,
}

/// `archive_delete` 返回。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveDeleteResultDto {
    pub id: String,
    pub title: String,
    pub deleted: bool,
    /// 是否清理了档案自己的封面缓存（产物文件永远不受影响）。
    pub cover_removed: bool,
    /// 记录中出现过的输出目录（原样保留，未做任何删除）。
    pub outputs_preserved: Vec<String>,
    pub warnings: Vec<String>,
}

/// `archive_refresh_cover` 返回（从产物目录重新发现封面）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveCoverRefreshDto {
    pub entry: ArchiveEntryDto,
    /// 是否写入了新封面（未找到/受保护/内容一致为 false）。
    pub updated: bool,
    /// 发现的海报原始绝对路径（未找到为 null）。
    pub source_path: Option<String>,
    /// 档案内封面副本相对路径（`covers/...`；无封面为 null）。
    pub cached_file: Option<String>,
    /// 本次搜索过的产物目录（只读展示/排障）。
    pub searched_dirs: Vec<String>,
    /// 非命令级失败：未找到 / 用户封面受保护 / 导入失败。
    pub error: Option<String>,
    /// 候选被跳过的原因（坏图/超大/符号链接等）。
    pub warnings: Vec<String>,
}

impl ArchiveEntryDto {
    fn new(entry: ArchiveEntry, cover_data_url: Option<String>) -> Self {
        Self {
            entry,
            cover_data_url,
        }
    }
}

fn entry_dto(store: &ArchiveStore, entry: ArchiveEntry) -> ArchiveEntryDto {
    let cover_data_url = store.cover_data_url(&entry);
    ArchiveEntryDto::new(entry, cover_data_url)
}

fn list_dto_for_store(store: &ArchiveStore) -> Result<ArchiveListDto, String> {
    let snapshot: ArchiveListSnapshot = store.list()?;
    let mut total_bytes = 0u64;
    let mut entries = Vec::with_capacity(snapshot.entries.len());
    for summary in snapshot.entries {
        total_bytes = total_bytes.saturating_add(summary.total_bytes);
        let cover_data_url =
            store.cover_data_url_for(summary.cover_file.as_deref(), summary.cover_mime.as_deref());
        entries.push(ArchiveSummaryDto {
            summary,
            cover_data_url,
        });
    }
    Ok(ArchiveListDto {
        schema_version: ARCHIVE_SCHEMA_VERSION,
        archive_root: store.root().display().to_string(),
        updated_at: snapshot.updated_at,
        total_entries: entries.len(),
        total_bytes,
        entries,
        warnings: snapshot.warnings,
    })
}

fn record_dto_for_store(
    store: &ArchiveStore,
    input: &ArchiveRecordInput,
    now: SystemTime,
) -> Result<ArchiveRecordResultDto, String> {
    let outcome: ArchiveRecordOutcome = store.record(input, now)?;
    let cover_data_url = store.cover_data_url(&outcome.entry);
    Ok(ArchiveRecordResultDto {
        entry: ArchiveEntryDto::new(outcome.entry, cover_data_url),
        created: outcome.created,
        added_capture: outcome.added_capture,
        duplicate: outcome.duplicate,
        warnings: outcome.warnings,
    })
}

fn delete_dto_for_store(
    store: &ArchiveStore,
    id: &str,
    delete_files: bool,
    now: SystemTime,
) -> Result<ArchiveDeleteResultDto, String> {
    if delete_files {
        return Err(
            "[ARCHIVE_DELETE_FILES_UNSUPPORTED] A0 只支持删除档案记录：不会删除抓取产物文件"
                .to_string(),
        );
    }
    let outcome: ArchiveDeleteOutcome = store.delete(id, now)?;
    Ok(ArchiveDeleteResultDto {
        id: outcome.id,
        title: outcome.title,
        deleted: outcome.deleted,
        cover_removed: outcome.cover_removed,
        outputs_preserved: outcome.outputs_preserved,
        warnings: outcome.warnings,
    })
}

fn refresh_cover_dto_for_store(
    store: &ArchiveStore,
    id: &str,
    force: bool,
    now: SystemTime,
) -> Result<ArchiveCoverRefreshDto, String> {
    let outcome = store.refresh_cover(id, force, now)?;
    let cover_data_url = store.cover_data_url(&outcome.entry);
    Ok(ArchiveCoverRefreshDto {
        entry: ArchiveEntryDto::new(outcome.entry, cover_data_url),
        updated: outcome.updated,
        source_path: outcome.source_path,
        cached_file: outcome.cached_file,
        searched_dirs: outcome.searched_dirs,
        error: outcome.error,
        warnings: outcome.warnings,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 同步内核入口（Tauri 包装层 / WebUI ArchiveHook / 单测共用）
// ─────────────────────────────────────────────────────────────────────────────

fn get_entry_dto(store: &ArchiveStore, id: &str) -> Result<ArchiveEntryDto, String> {
    let entry = store
        .get(id)?
        .ok_or_else(|| format!("[ARCHIVE_NOT_FOUND] 档案记录不存在：{id}"))?;
    Ok(entry_dto(store, entry))
}

fn update_entry_dto(
    store: &ArchiveStore,
    id: &str,
    patch: &ArchiveUpdatePatch,
) -> Result<ArchiveEntryDto, String> {
    let entry = store.update(id, patch, SystemTime::now())?;
    Ok(entry_dto(store, entry))
}

fn set_cover_dto(
    store: &ArchiveStore,
    id: &str,
    source_path: Option<&str>,
) -> Result<ArchiveEntryDto, String> {
    let entry = store.set_cover(id, source_path, SystemTime::now())?;
    Ok(entry_dto(store, entry))
}

/// 读取档案盒列表（index 摘要 + 封面 data URL；损坏/缺失索引自动重建）。
pub fn list_for_process() -> Result<ArchiveListDto, String> {
    list_dto_for_store(&ArchiveStore::for_process())
}

/// 读取单条档案详情（不存在 → `[ARCHIVE_NOT_FOUND]`）。
pub fn get_for_process(id: &str) -> Result<ArchiveEntryDto, String> {
    get_entry_dto(&ArchiveStore::for_process(), id)
}

/// 抓取终态落库（前端在 DiscRipPanel / CdPanel 终态调用；失败不影响抓取结果）。
pub fn record_for_process(record: &ArchiveRecordInput) -> Result<ArchiveRecordResultDto, String> {
    record_dto_for_store(&ArchiveStore::for_process(), record, SystemTime::now())
}

/// 编辑标题/侧脊/备注/标签（`None` = 保持原值；侧脊显式编辑后不再被默认规则覆盖）。
pub fn update_for_process(
    id: &str,
    patch: &ArchiveUpdatePatch,
) -> Result<ArchiveEntryDto, String> {
    update_entry_dto(&ArchiveStore::for_process(), id, patch)
}

/// 导入/替换/移除封面（`sourcePath=None` = 移除；只复制到 `covers/`，不引用输出目录）。
pub fn set_cover_for_process(
    id: &str,
    source_path: Option<&str>,
) -> Result<ArchiveEntryDto, String> {
    set_cover_dto(&ArchiveStore::for_process(), id, source_path)
}

/// 删除档案记录（默认 `deleteFiles=false`：**不删除产物**；A0 不接受 `true`）。
pub fn delete_for_process(
    id: &str,
    delete_files: bool,
) -> Result<ArchiveDeleteResultDto, String> {
    delete_dto_for_store(
        &ArchiveStore::for_process(),
        id,
        delete_files,
        SystemTime::now(),
    )
}

/// 从最近抓取的产物目录重新发现海报并导入封面（半自动；`force=false` 时保护用户封面）。
pub fn refresh_cover_for_process(
    id: &str,
    force: bool,
) -> Result<ArchiveCoverRefreshDto, String> {
    refresh_cover_dto_for_store(&ArchiveStore::for_process(), id, force, SystemTime::now())
}

/// **仅 debug 构建**：写入演示记录，便于没有光盘时验证「05 档案盒」页面。
///
/// - 第一次调用：创建一条 UHD BD 演示卡；
/// - 第二次调用：创建一条 CD 演示卡；
/// - 之后每次：交替给对应演示卡追加一次 capture（验证「同一盘重抓不新增卡」）。
///
/// 演示数据明确标注「演示记录 / 不包含真实产物」，不含哈希（`hashStatus=unavailable`）。
#[cfg(debug_assertions)]
pub fn seed_demo_for_process() -> Result<ArchiveRecordResultDto, String> {
    let now = SystemTime::now();
    let sequence = demo_sequence();
    let input = demo_record_input(sequence % 2 == 0, sequence, now);
    record_dto_for_store(&ArchiveStore::for_process(), &input, now)
}

#[cfg(debug_assertions)]
fn demo_sequence() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static DEMO_SEQ: AtomicU64 = AtomicU64::new(0);
    DEMO_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 演示记录夹具：debug 构建的命令与测试共用（release 正式构建不包含）。
#[cfg(any(debug_assertions, test))]
fn demo_record_input(bd: bool, sequence: u64, now: SystemTime) -> ArchiveRecordInput {
    let started = now
        .checked_sub(Duration::from_secs(3_600))
        .unwrap_or(UNIX_EPOCH);
    let started_at = blushift_engine::deps::manifest::system_time_to_iso8601(started);
    let finished_at = blushift_engine::deps::manifest::system_time_to_iso8601(now);
    let job_id = format!("demo-job-{sequence}");
    if bd {
        ArchiveRecordInput {
            job_id,
            kind: "uhdBluRay".to_string(),
            mode: "mkv".to_string(),
            status: "success".to_string(),
            title: Some("演示档案 · 蓝色星球（示例）".to_string()),
            volume_label: Some("DEMO_UHD_01".to_string()),
            disc_id: Some("DEMO-DISC-A0".to_string()),
            disc_id_source: Some("makemkvCinfo32".to_string()),
            match_key: Some("disc:DEMO-DISC-A0".to_string()),
            is_uhd: Some(true),
            title_count: Some(3),
            size_bytes: Some(18_000_000_000),
            drive: Some("F".to_string()),
            drive_model: Some("BD-RW BDR-211M（演示）".to_string()),
            started_at: Some(started_at),
            finished_at: Some(finished_at),
            elapsed_ms: Some(3_600_000),
            source_kind: Some("disc".to_string()),
            source_path: None,
            output_dir: Some(r"C:\Blushift-Demo\UHD_DEMO".to_string()),
            titles: vec![
                store::ArchiveTitle {
                    title_id: 0,
                    name: Some("主影片".to_string()),
                    duration_seconds: Some(5_400),
                    size_bytes: Some(18_000_000_000),
                    chapters: Some(12),
                    source_mpls: Some(800),
                    suspected_fake: false,
                },
                store::ArchiveTitle {
                    title_id: 1,
                    name: Some("花絮".to_string()),
                    duration_seconds: Some(600),
                    size_bytes: Some(900_000_000),
                    chapters: Some(4),
                    source_mpls: Some(801),
                    suspected_fake: false,
                },
            ],
            tracks: Vec::new(),
            cue_path: None,
            outputs: vec![store::ArchiveOutput {
                kind: "mkv".to_string(),
                path: r"C:\Blushift-Demo\UHD_DEMO\title_t00.mkv".to_string(),
                file_name: "title_t00.mkv".to_string(),
                size_bytes: Some(18_000_000_000),
                sha256: None,
            }],
            manifest_path: None,
            manifest_files: None,
            manifest_skipped_reason: None,
            manifest_error: None,
            warnings: vec![
                "演示记录：不包含真实产物/Hash，仅用于验证「05 档案盒」页面".to_string(),
            ],
            error: None,
            titles_completed: Some(2),
            titles_total: Some(2),
            verification: None,
            cover_path: None,
        }
    } else {
        ArchiveRecordInput {
            job_id,
            kind: "cd".to_string(),
            mode: "cdFlac".to_string(),
            status: "success".to_string(),
            title: Some("演示档案 · 城市夜晚（示例 CD）".to_string()),
            volume_label: Some("DEMO_CD_01".to_string()),
            disc_id: None,
            disc_id_source: Some("tocHash".to_string()),
            match_key: Some("cd:toc:demo0001".to_string()),
            is_uhd: None,
            title_count: Some(3),
            size_bytes: Some(320_000_000),
            drive: Some("E".to_string()),
            drive_model: Some("PIONEER BD-RW（演示）".to_string()),
            started_at: Some(started_at),
            finished_at: Some(finished_at),
            elapsed_ms: Some(420_000),
            source_kind: Some("disc".to_string()),
            source_path: None,
            output_dir: Some(r"C:\Blushift-Demo\CD_DEMO".to_string()),
            titles: Vec::new(),
            tracks: vec![
                store::ArchiveTrack {
                    number: 1,
                    title: Some("城市夜晚".to_string()),
                    duration_seconds: Some(245),
                    ar_v1: Some("A1B2C3D4".to_string()),
                    ar_v2: Some("11223344".to_string()),
                    eac_crc: Some("9ABCDEF0".to_string()),
                    copy_ok: true,
                },
                store::ArchiveTrack {
                    number: 2,
                    title: Some("霓虹雨".to_string()),
                    duration_seconds: Some(198),
                    ar_v1: Some("55667788".to_string()),
                    ar_v2: Some("99AABBCC".to_string()),
                    eac_crc: Some("01020304".to_string()),
                    copy_ok: true,
                },
            ],
            cue_path: Some(r"C:\Blushift-Demo\CD_DEMO\album.cue".to_string()),
            outputs: vec![store::ArchiveOutput {
                kind: "track".to_string(),
                path: r"C:\Blushift-Demo\CD_DEMO\01 - 城市夜晚.flac".to_string(),
                file_name: "01 - 城市夜晚.flac".to_string(),
                size_bytes: Some(180_000_000),
                sha256: None,
            }],
            manifest_path: None,
            manifest_files: None,
            manifest_skipped_reason: Some("[disabled] 演示数据未生成清单".to_string()),
            manifest_error: None,
            warnings: vec![
                "演示记录：不包含真实产物/Hash，仅用于验证「05 档案盒」页面".to_string(),
            ],
            error: None,
            titles_completed: None,
            titles_total: None,
            verification: Some("AR：verified 2/2（演示数据）".to_string()),
            cover_path: None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Desktop ArchiveHook：桌面 shell 把 quarantine 的档案盒能力注入统一引擎
// （WebUI `GET/POST /api/v1/archive...` 与 `/api/v1/ipc` 的 archive_* 白名单命令）。
//
// 该适配器只存在于桌面 crate：`blushift-engine` / headless / CLI 永远不依赖档案盒。
// REST 响应格式与依赖同一份 store 的历史实现完全一致（最小摘要：不暴露本机绝对
// 路径/封面二进制/产物清单）；IPC 直接返回既有 `archive_*` 命令 DTO。
// ─────────────────────────────────────────────────────────────────────────────

/// 档案 REST 路由前缀（`http.rs` 已做鉴权/方法/ID 门禁后转发）。
const ARCHIVE_REST_PREFIX: &str = "/api/v1/archive/";

/// 档案 ID 白名单（与 [`ArchiveStore`] 内部校验一致：字母/数字/`-`/`_`，≤128）。
fn is_valid_archive_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// 桌面进程档案适配器（持有 store 根路径；无 Tauri 依赖，可单测）。
pub struct DesktopArchiveHook {
    store: ArchiveStore,
}

impl std::fmt::Debug for DesktopArchiveHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DesktopArchiveHook")
            .field("root", &self.store.root())
            .finish()
    }
}

impl DesktopArchiveHook {
    /// 生产入口：`%LOCALAPPDATA%\Blushift\archive`（便携布局跟 `<exe>\data\archive`）。
    pub fn for_process() -> Self {
        Self {
            store: ArchiveStore::for_process(),
        }
    }

    #[cfg(test)]
    fn with_store(store: ArchiveStore) -> Self {
        Self { store }
    }

    fn rest_list(&self) -> ArchiveRestResponse {
        match rest_list_response(&self.store) {
            Ok(response) => rest_json(200, &response),
            Err(error) => rest_error(500, "archive_error", &error),
        }
    }

    fn rest_get(&self, id: &str) -> ArchiveRestResponse {
        match self.store.get(id) {
            Ok(Some(entry)) => rest_json(200, &RestArchiveDetailResponse::from_entry(&entry)),
            Ok(None) => rest_error(404, "not_found", "档案记录不存在"),
            Err(error) => rest_error(500, "archive_error", &error),
        }
    }

    fn rest_update(&self, id: &str, body: &[u8]) -> ArchiveRestResponse {
        let Some(patch) = parse_rest_body::<ArchiveUpdatePatch>(body) else {
            return rest_bad_body(body);
        };
        let patch = match patch {
            Ok(patch) => patch,
            Err(error) => {
                return rest_error(400, "invalid_arguments", &format!("档案编辑参数非法：{error}"));
            }
        };
        match update_entry_dto(&self.store, id, &patch) {
            Ok(dto) => match serde_json::to_value(dto) {
                Ok(value) => rest_ok(value),
                Err(error) => rest_rejected(format!(
                    "[ARCHIVE_SERIALIZE] 档案响应序列化失败：{error}"
                )),
            },
            Err(error) => rest_rejected(error),
        }
    }

    fn rest_set_cover(&self, id: &str, body: &[u8]) -> ArchiveRestResponse {
        let Some(source_path) = parse_rest_body::<Value>(body) else {
            return rest_bad_body(body);
        };
        let source_path = match source_path {
            Ok(value) => match value.get("sourcePath") {
                None | Some(Value::Null) => None,
                Some(Value::String(path)) => Some(path.clone()),
                Some(_) => {
                    return rest_error(400, "invalid_arguments", "sourcePath 必须是字符串或 null");
                }
            },
            Err(_) => {
                return rest_error(400, "invalid_arguments", "请求体必须是 JSON 对象");
            }
        };
        match set_cover_dto(&self.store, id, source_path.as_deref()) {
            Ok(dto) => match serde_json::to_value(dto) {
                Ok(value) => rest_ok(value),
                Err(error) => rest_rejected(format!(
                    "[ARCHIVE_SERIALIZE] 档案响应序列化失败：{error}"
                )),
            },
            Err(error) => rest_rejected(error),
        }
    }
}

/// 解析 REST JSON body：外层 `None` = 空/非法 JSON（调用方回 400），`Some(Err)` =
/// 合法 JSON 但类型不符（用于 `sourcePath` 等字段级错误）。
fn parse_rest_body<T: serde::de::DeserializeOwned>(
    body: &[u8],
) -> Option<Result<T, serde_json::Error>> {
    if body.is_empty() {
        return None;
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(value) => Some(serde_json::from_value(value)),
        Err(_) => None,
    }
}

fn rest_bad_body(body: &[u8]) -> ArchiveRestResponse {
    if body.is_empty() {
        rest_error(400, "invalid_json", "请求体不能为空")
    } else {
        rest_error(400, "invalid_json", "请求体必须是合法 JSON")
    }
}

fn rest_json(status: u16, value: &impl serde::Serialize) -> ArchiveRestResponse {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| {
        br#"{"ok":false,"error":{"code":"serialize_failed","message":"response serialization failed"}}"#
            .to_vec()
    });
    ArchiveRestResponse {
        status,
        content_type: "application/json; charset=utf-8".to_string(),
        body,
    }
}

fn rest_error(status: u16, code: &str, message: &str) -> ArchiveRestResponse {
    rest_json(
        status,
        &serde_json::json!({
            "ok": false,
            "error": { "code": code, "message": message },
        }),
    )
}

fn rest_ok(data: Value) -> ArchiveRestResponse {
    rest_json(200, &serde_json::json!({ "ok": true, "data": data }))
}

/// 业务错误 → 与历史 `dispatch_value` 完全一致的 JSON（HTTP 200 + `[CODE]` 拆分）。
fn rest_rejected(message: String) -> ArchiveRestResponse {
    let (code, text) = split_error_code(&message);
    rest_json(
        200,
        &serde_json::json!({
            "ok": false,
            "error": { "code": code, "message": text },
        }),
    )
}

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

impl ArchiveHook for DesktopArchiveHook {
    fn handle_rest(
        &self,
        method: &str,
        path: &str,
        _query: Option<&str>,
        body: &[u8],
    ) -> Option<ArchiveRestResponse> {
        if method == "GET" && path == "/api/v1/archive" {
            return Some(self.rest_list());
        }
        if !path.starts_with(ARCHIVE_REST_PREFIX) {
            return None;
        }
        let suffix = &path[ARCHIVE_REST_PREFIX.len()..];
        match method {
            "GET" => {
                if !is_valid_archive_id(suffix) {
                    return Some(rest_error(404, "not_found", "档案 ID 非法或不存在"));
                }
                Some(self.rest_get(suffix))
            }
            "POST" => {
                if let Some(id) = suffix.strip_suffix("/cover") {
                    if !is_valid_archive_id(id) {
                        return Some(rest_error(404, "not_found", "档案 ID 非法或不存在"));
                    }
                    return Some(self.rest_set_cover(id, body));
                }
                if !is_valid_archive_id(suffix) {
                    return Some(rest_error(404, "not_found", "档案 ID 非法或不存在"));
                }
                Some(self.rest_update(suffix, body))
            }
            _ => None,
        }
    }

    fn handle_ipc(&self, command: &str, args: &Value) -> Option<Result<Value, DispatchError>> {
        match command {
            "archive_list" => Some(
                list_dto_for_store(&self.store)
                    .map_err(DispatchError::Rejected)
                    .and_then(ipc_value),
            ),
            "archive_get" => Some((|| {
                let id = required_string_arg(args, "id")?;
                let entry = self
                    .store
                    .get(id)
                    .map_err(DispatchError::Rejected)?
                    .ok_or_else(|| {
                        DispatchError::Rejected(format!(
                            "[ARCHIVE_NOT_FOUND] 档案记录不存在：{id}"
                        ))
                    })?;
                ipc_value(entry_dto(&self.store, entry))
            })()),
            "archive_update" => Some((|| {
                let id = required_string_arg(args, "id")?;
                let patch_value = args.get("patch").cloned().ok_or_else(|| {
                    invalid_arguments("参数 patch 必须是对象")
                })?;
                let patch: ArchiveUpdatePatch = serde_json::from_value(patch_value).map_err(
                    |error| invalid_arguments(format!("参数 patch 非法：{error}")),
                )?;
                ipc_value(update_entry_dto(&self.store, id, &patch).map_err(DispatchError::Rejected)?)
            })()),
            "archive_set_cover" => Some((|| {
                let id = required_string_arg(args, "id")?;
                let source_path = match args.get("sourcePath") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(path)) => Some(path.as_str()),
                    Some(_) => {
                        return Err(invalid_arguments("参数 sourcePath 必须是字符串或 null"));
                    }
                };
                ipc_value(set_cover_dto(&self.store, id, source_path).map_err(DispatchError::Rejected)?)
            })()),
            "archive_refresh_cover" => Some((|| {
                let id = required_string_arg(args, "id")?;
                let force = optional_bool_arg(args, "force")?.unwrap_or(false);
                ipc_value(
                    refresh_cover_dto_for_store(&self.store, id, force, SystemTime::now())
                        .map_err(DispatchError::Rejected)?,
                )
            })()),
            "archive_record" => Some((|| {
                let record_value = args.get("record").cloned().ok_or_else(|| {
                    invalid_arguments("参数 record 必须是对象")
                })?;
                let record: ArchiveRecordInput = serde_json::from_value(record_value).map_err(
                    |error| invalid_arguments(format!("参数 record 非法：{error}")),
                )?;
                ipc_value(record_dto_for_store(&self.store, &record, SystemTime::now()).map_err(DispatchError::Rejected)?)
            })()),
            _ => None,
        }
    }
}

fn invalid_arguments(message: impl Into<String>) -> DispatchError {
    DispatchError::InvalidArguments(format!("[WEBUI_INVALID_ARGUMENTS] {}", message.into()))
}

fn required_string_arg<'a>(args: &'a Value, field: &str) -> Result<&'a str, DispatchError> {
    args.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_arguments(format!("参数 {field} 必须是非空字符串")))
}

fn optional_bool_arg(args: &Value, field: &str) -> Result<Option<bool>, DispatchError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_arguments(format!("参数 {field} 必须是布尔值"))),
    }
}

fn ipc_value(value: impl serde::Serialize) -> Result<Value, DispatchError> {
    serde_json::to_value(value)
        .map_err(|error| DispatchError::Rejected(format!("[ARCHIVE_SERIALIZE] 档案响应序列化失败：{error}")))
}

// ─── REST 最小摘要 DTO（与历史 WebUI 实现完全一致）────────────────────────────

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestArchiveListResponse {
    schema_version: u32,
    updated_at: Option<String>,
    total_entries: usize,
    total_bytes: u64,
    entries: Vec<RestArchiveSummary>,
    warnings: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestArchiveSummary {
    id: String,
    created_at: String,
    updated_at: String,
    kind: String,
    volume_label: Option<String>,
    title: String,
    spine_text: String,
    capture_count: u32,
    last_status: Option<String>,
    last_mode: Option<String>,
    last_captured_at: Option<String>,
    total_bytes: u64,
    last_elapsed_ms: Option<u64>,
}

impl RestArchiveSummary {
    fn from_index(entry: store::ArchiveIndexEntry) -> Self {
        Self {
            id: entry.id,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
            kind: entry.kind,
            volume_label: entry.volume_label,
            title: entry.title,
            spine_text: entry.spine_text,
            capture_count: entry.capture_count,
            last_status: entry.last_status,
            last_mode: entry.last_mode,
            last_captured_at: entry.last_captured_at,
            total_bytes: entry.total_bytes,
            last_elapsed_ms: entry.last_elapsed_ms,
        }
    }
}

fn rest_list_response(store: &ArchiveStore) -> Result<RestArchiveListResponse, String> {
    let snapshot = store.list()?;
    let entries: Vec<RestArchiveSummary> = snapshot
        .entries
        .into_iter()
        .map(RestArchiveSummary::from_index)
        .collect();
    let total_bytes = entries
        .iter()
        .fold(0u64, |sum, entry| sum.saturating_add(entry.total_bytes));
    Ok(RestArchiveListResponse {
        schema_version: ARCHIVE_SCHEMA_VERSION,
        updated_at: snapshot.updated_at,
        total_entries: entries.len(),
        total_bytes,
        entries,
        warnings: snapshot.warnings,
    })
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestArchiveDetailResponse {
    schema_version: u32,
    id: String,
    created_at: String,
    updated_at: String,
    disc: RestArchiveDiscSummary,
    display: RestArchiveDisplaySummary,
    stats: RestArchiveStatsSummary,
    captures: Vec<RestArchiveCaptureSummary>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestArchiveDiscSummary {
    kind: String,
    volume_label: Option<String>,
    disc_id: Option<String>,
    size_bytes: Option<u64>,
    title_count: Option<u32>,
    is_uhd: Option<bool>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestArchiveDisplaySummary {
    title: String,
    spine_text: String,
    notes: String,
    tags: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestArchiveStatsSummary {
    last_status: Option<String>,
    last_mode: Option<String>,
    capture_count: u32,
    total_bytes: u64,
    last_captured_at: Option<String>,
    last_elapsed_ms: Option<u64>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestArchiveCaptureSummary {
    mode: String,
    status: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    recorded_at: String,
    elapsed_ms: Option<u64>,
    source_kind: Option<String>,
    title_count: usize,
    track_count: usize,
    error: Option<String>,
}

impl RestArchiveDetailResponse {
    fn from_entry(entry: &store::ArchiveEntry) -> Self {
        Self {
            schema_version: entry.schema_version,
            id: entry.id.clone(),
            created_at: entry.created_at.clone(),
            updated_at: entry.updated_at.clone(),
            disc: RestArchiveDiscSummary {
                kind: entry.disc.kind.clone(),
                volume_label: entry.disc.volume_label.clone(),
                disc_id: entry.disc.disc_id.clone(),
                size_bytes: entry.disc.size_bytes,
                title_count: entry.disc.title_count,
                is_uhd: entry.disc.is_uhd,
            },
            display: RestArchiveDisplaySummary {
                title: entry.display.title.clone(),
                spine_text: entry.display.spine_text.clone(),
                notes: entry.display.notes.clone(),
                tags: entry.display.tags.clone(),
            },
            stats: RestArchiveStatsSummary {
                last_status: entry.stats.last_status.clone(),
                last_mode: entry.stats.last_mode.clone(),
                capture_count: entry.stats.capture_count,
                total_bytes: entry.stats.total_bytes,
                last_captured_at: entry.stats.last_captured_at.clone(),
                last_elapsed_ms: entry.stats.last_elapsed_ms,
            },
            captures: entry
                .captures
                .iter()
                .map(RestArchiveCaptureSummary::from_capture)
                .collect(),
        }
    }
}

impl RestArchiveCaptureSummary {
    fn from_capture(capture: &store::ArchiveCapture) -> Self {
        Self {
            mode: capture.mode.clone(),
            status: capture.status.clone(),
            started_at: capture.started_at.clone(),
            finished_at: capture.finished_at.clone(),
            recorded_at: capture.recorded_at.clone(),
            elapsed_ms: capture.elapsed_ms,
            source_kind: capture.source_kind.clone(),
            title_count: capture.titles.len(),
            track_count: capture.tracks.len(),
            error: capture.error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn store(temp: &TempDir) -> ArchiveStore {
        ArchiveStore::new(temp.path().join("archive"))
    }

    #[test]
    fn record_input_accepts_frontend_camel_case_json_and_dto_is_camel_case() {
        // 与 DiscRipPanel/CdPanel 构造的 `ArchiveRecordInput` 同形（camelCase + null 可空）。
        let json = r#"{
            "jobId":"job-json-1","kind":"uhdBluRay","mode":"mkv","status":"partial",
            "title":"示例标题","volumeLabel":"LABEL","discId":"DISC-JSON","discIdSource":"makemkvCinfo32",
            "matchKey":"disc:DISC-JSON","isUhd":true,"titleCount":2,"sizeBytes":120,
            "drive":"F","driveModel":"BD-RW","startedAt":"2026-12-02T07:00:00Z",
            "finishedAt":"2026-12-02T07:30:00Z","elapsedMs":1800000,
            "sourceKind":"disc","sourcePath":null,"outputDir":"C:\\out",
            "titles":[{"titleId":0,"name":"主影片","durationSeconds":5400,"sizeBytes":120,
                       "chapters":12,"sourceMpls":800,"suspectedFake":false}],
            "tracks":[],"cuePath":null,
            "outputs":[{"kind":"mkv","path":"C:\\out\\a.mkv","fileName":"a.mkv","sizeBytes":120,"sha256":null}],
            "manifestPath":null,"manifestFiles":0,"manifestSkippedReason":null,"manifestError":null,
            "warnings":["warning"],"error":null,"titlesCompleted":1,"titlesTotal":2,
            "verification":null,"coverPath":null
        }"#;
        let input: ArchiveRecordInput =
            serde_json::from_str(json).expect("frontend JSON 可反序列化");
        let temp = TempDir::new("archive-json-dto");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let dto = record_dto_for_store(&store, &input, now).unwrap();
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["entry"]["schemaVersion"], 1);
        assert_eq!(value["entry"]["display"]["title"], "示例标题");
        assert_eq!(value["entry"]["display"]["spineText"], "示例标题");
        assert_eq!(value["entry"]["disc"]["kind"], "uhdBluRay");
        assert_eq!(value["entry"]["disc"]["volumeLabel"], "LABEL");
        assert_eq!(value["entry"]["stats"]["captureCount"], 1);
        assert_eq!(value["entry"]["stats"]["lastStatus"], "partial");
        assert_eq!(value["entry"]["captures"][0]["jobId"], "job-json-1");
        assert_eq!(value["entry"]["captures"][0]["hashStatus"], "unavailable");
        assert!(value["coverDataUrl"].is_null());
        assert_eq!(value["addedCapture"], true);
        assert_eq!(value["duplicate"], false);
    }

    #[test]
    fn update_patch_accepts_nullable_camel_case_fields() {
        let patch: ArchiveUpdatePatch = serde_json::from_str(
            r#"{"title":"新标题","spineText":null,"notes":"备注","tags":null}"#,
        )
        .expect("编辑补丁可反序列化");
        assert_eq!(patch.title.as_deref(), Some("新标题"));
        assert!(patch.spine_text.is_none());
        assert_eq!(patch.notes.as_deref(), Some("备注"));
        assert!(patch.tags.is_none());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn demo_records_are_listed_and_alternate_dedupe() {
        let temp = TempDir::new("archive-demo");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let first = record_dto_for_store(&store, &demo_record_input(true, 0, now), now).unwrap();
        assert!(first.created);
        let second = record_dto_for_store(&store, &demo_record_input(false, 1, now), now).unwrap();
        assert!(second.created, "不同演示盘应各自建卡");
        let third = record_dto_for_store(&store, &demo_record_input(true, 2, now), now).unwrap();
        assert!(!third.created, "同一演示盘重抓不新增卡");
        assert_eq!(third.entry.entry.captures.len(), 2);
        let list = list_dto_for_store(&store).unwrap();
        assert_eq!(list.total_entries, 2);
        assert_eq!(list.entries.len(), 2);
        assert!(list.total_bytes > 0);
        assert!(list.archive_root.ends_with("archive"));
        assert!(
            list.entries
                .iter()
                .all(|entry| entry.cover_data_url.is_none())
        );
    }

    #[test]
    fn list_dto_reports_cover_data_url_after_import() {
        let temp = TempDir::new("archive-list-dto");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        // 最小 JPEG 头，只需通过内容校验。
        let cover = temp.write("cover.jpg", &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0]);
        let mut input = demo_record_input(true, 0, now);
        input.cover_path = Some(cover.display().to_string());
        let recorded = record_dto_for_store(&store, &input, now).unwrap();
        assert!(recorded.entry.entry.cover.cached_file.is_some());
        assert!(
            recorded
                .entry
                .cover_data_url
                .as_deref()
                .unwrap_or_default()
                .starts_with("data:image/jpeg;base64,")
        );
        let list = list_dto_for_store(&store).unwrap();
        assert!(list.entries[0].cover_data_url.is_some());
    }

    #[test]
    fn delete_refuses_delete_files_true() {
        let temp = TempDir::new("archive-delete-refuse");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let recorded = record_dto_for_store(&store, &demo_record_input(true, 0, now), now).unwrap();
        let error = delete_dto_for_store(&store, &recorded.entry.entry.id, true, now).unwrap_err();
        assert!(
            error.contains("ARCHIVE_DELETE_FILES_UNSUPPORTED"),
            "{error}"
        );
        assert!(store.get(&recorded.entry.entry.id).unwrap().is_some());
    }

    #[test]
    fn update_dto_persists_and_delete_keeps_artifacts() {
        let temp = TempDir::new("archive-mod-delete");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let artifact = temp.write("out/title_t00.mkv", b"artifact");
        let mut input = demo_record_input(true, 0, now);
        input.output_dir = Some(temp.path().join("out").display().to_string());
        input.outputs = vec![store::ArchiveOutput {
            kind: "mkv".to_string(),
            path: artifact.display().to_string(),
            file_name: "title_t00.mkv".to_string(),
            size_bytes: Some(8),
            sha256: None,
        }];
        let recorded = record_dto_for_store(&store, &input, now).unwrap();
        let id = recorded.entry.entry.id.clone();
        let updated = store
            .update(
                &id,
                &ArchiveUpdatePatch {
                    title: Some("改名后的档案".to_string()),
                    spine_text: Some("改名".to_string()),
                    notes: Some("备注".to_string()),
                    tags: Some(vec!["demo".to_string()]),
                },
                now,
            )
            .unwrap();
        assert_eq!(updated.display.title, "改名后的档案");
        assert!(store.entries_dir().join(format!("{id}.json")).is_file());
        let deleted = delete_dto_for_store(&store, &id, false, now).unwrap();
        assert!(deleted.deleted);
        assert!(artifact.is_file(), "删除记录后抓取产物必须保留");
        assert!(store.get(&id).unwrap().is_none());
    }

    /// 最小 JPEG 头（只用于通过内容魔数校验；不是可渲染图片）。
    const JPEG_HEAD: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0];

    /// 演示输入改为「产物在 `out` 目录」：outputDir 与文件产物父目录都指向同一目录（去重）。
    fn demo_input_in_dir(
        mut input: ArchiveRecordInput,
        out: &std::path::Path,
    ) -> ArchiveRecordInput {
        input.output_dir = Some(out.display().to_string());
        input.outputs = vec![store::ArchiveOutput {
            kind: "mkv".to_string(),
            path: out.join("title_t00.mkv").display().to_string(),
            file_name: "title_t00.mkv".to_string(),
            size_bytes: Some(8),
            sha256: None,
        }];
        input.cover_path = None;
        input
    }

    #[test]
    fn record_dto_auto_discovers_poster_from_output_dir() {
        let temp = TempDir::new("archive-auto-cover-dto");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        temp.write("out/poster.jpg", JPEG_HEAD);
        let input = demo_input_in_dir(demo_record_input(true, 0, now), &out);
        let recorded = record_dto_for_store(&store, &input, now).unwrap();
        assert_eq!(recorded.entry.entry.cover.source, "outputDir");
        assert!(recorded.entry.entry.cover.cached_file.is_some());
        assert!(
            recorded
                .entry
                .cover_data_url
                .as_deref()
                .unwrap_or_default()
                .starts_with("data:image/jpeg;base64,")
        );
        assert!(
            recorded
                .warnings
                .iter()
                .all(|warning| !warning.contains("ARCHIVE_COVER")),
            "{:?}",
            recorded.warnings
        );
    }

    #[test]
    fn refresh_cover_dto_returns_camel_case_updated_entry() {
        let temp = TempDir::new("archive-refresh-dto");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        // 先落库（产物目录尚无海报）→ 再放 poster.jpg → 刷新发现并导入。
        let input = demo_input_in_dir(demo_record_input(true, 0, now), &out);
        let recorded = record_dto_for_store(&store, &input, now).unwrap();
        assert!(recorded.entry.entry.cover.cached_file.is_none());
        temp.write("out/poster.jpg", JPEG_HEAD);
        let dto =
            refresh_cover_dto_for_store(&store, &recorded.entry.entry.id, false, now).unwrap();
        assert!(dto.updated);
        assert!(dto.error.is_none());
        assert_eq!(dto.entry.entry.cover.source, "outputDir");
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["updated"], true);
        assert_eq!(value["entry"]["cover"]["source"], "outputDir");
        assert!(
            value["sourcePath"]
                .as_str()
                .unwrap_or_default()
                .ends_with("poster.jpg")
        );
        assert_eq!(value["searchedDirs"].as_array().unwrap().len(), 1);
        assert!(value["error"].is_null());
        assert!(
            value["entry"]["coverDataUrl"]
                .as_str()
                .unwrap_or_default()
                .starts_with("data:image/jpeg;base64,")
        );
    }

    #[test]
    fn refresh_cover_dto_protects_user_cover_and_reports_not_found() {
        let temp = TempDir::new("archive-refresh-protect");
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        let user_cover = temp.write("user/cover.jpg", JPEG_HEAD);
        let mut input = demo_input_in_dir(demo_record_input(true, 0, now), &out);
        input.cover_path = Some(user_cover.display().to_string());
        let recorded = record_dto_for_store(&store, &input, now).unwrap();
        let id = recorded.entry.entry.id.clone();
        assert_eq!(recorded.entry.entry.cover.source, "user");

        temp.write("out/poster.jpg", JPEG_HEAD);
        let protected = refresh_cover_dto_for_store(&store, &id, false, now).unwrap();
        assert!(!protected.updated);
        assert!(
            protected
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("ARCHIVE_COVER_PROTECTED"),
            "{:?}",
            protected.error
        );
        assert_eq!(
            store.get(&id).unwrap().unwrap().cover.source,
            "user",
            "force=false 不得覆盖用户封面"
        );

        // 删掉海报 → 即使 force=true 也返回「未找到」而不是命令错误。
        std::fs::remove_file(out.join("poster.jpg")).unwrap();
        let missing = refresh_cover_dto_for_store(&store, &id, true, now).unwrap();
        assert!(!missing.updated);
        assert!(
            missing
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("ARCHIVE_COVER_NOT_FOUND"),
            "{:?}",
            missing.error
        );
        assert_eq!(missing.searched_dirs.len(), 1);
    }

    // ─── DesktopArchiveHook（W1 档案 REST/IPC 适配器）────────────────────────

    fn hook_with_recorded_entry(
        label: &str,
    ) -> (TempDir, ArchiveStore, DesktopArchiveHook, String) {
        let temp = TempDir::new(label);
        let store = store(&temp);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let recorded = record_dto_for_store(&store, &demo_record_input(true, 0, now), now).unwrap();
        let id = recorded.entry.entry.id.clone();
        let hook = DesktopArchiveHook::with_store(store.clone());
        (temp, store, hook, id)
    }

    #[test]
    fn desktop_archive_hook_rest_list_and_detail_are_minimal_summaries() {
        let (_temp, _store, hook, id) = hook_with_recorded_entry("archive-hook-rest-read");

        let list = hook
            .handle_rest("GET", "/api/v1/archive", None, b"")
            .expect("GET /api/v1/archive 必须由 hook 处理");
        assert_eq!(list.status, 200);
        assert_eq!(list.content_type, "application/json; charset=utf-8");
        let list_json: Value = serde_json::from_slice(&list.body).unwrap();
        assert_eq!(list_json["schemaVersion"], serde_json::json!(1));
        assert_eq!(list_json["totalEntries"], serde_json::json!(1));
        assert!(list_json["totalBytes"].as_u64().unwrap_or_default() > 0);
        assert_eq!(list_json["entries"][0]["id"], id);
        assert_eq!(
            list_json["entries"][0]["kind"],
            serde_json::json!("uhdBluRay")
        );
        // 最小摘要：不暴露本机绝对路径 / 封面二进制。
        assert!(list_json["entries"][0].get("archiveRoot").is_none());
        assert!(list_json["entries"][0].get("coverDataUrl").is_none());

        let detail = hook
            .handle_rest("GET", &format!("/api/v1/archive/{id}"), None, b"")
            .expect("GET /api/v1/archive/:id 必须由 hook 处理");
        assert_eq!(detail.status, 200);
        let detail_json: Value = serde_json::from_slice(&detail.body).unwrap();
        assert_eq!(detail_json["id"], id);
        assert_eq!(
            detail_json["disc"]["kind"],
            serde_json::json!("uhdBluRay")
        );
        assert_eq!(
            detail_json["display"]["title"],
            serde_json::json!("演示档案 · 蓝色星球（示例）")
        );
        assert_eq!(
            detail_json["captures"].as_array().map(Vec::len),
            Some(1)
        );
        assert!(detail_json.get("coverDataUrl").is_none());
        assert!(detail_json.get("archiveRoot").is_none());

        // 非法 ID / 不存在 ID：与历史路由一致的 404 JSON。
        let invalid = hook
            .handle_rest("GET", "/api/v1/archive/bad!id", None, b"")
            .expect("非法 ID 由 hook 返回 404");
        assert_eq!(invalid.status, 404);
        let invalid_json: Value = serde_json::from_slice(&invalid.body).unwrap();
        assert_eq!(invalid_json["ok"], serde_json::json!(false));
        assert_eq!(
            invalid_json["error"]["code"],
            serde_json::json!("not_found")
        );

        let missing = hook
            .handle_rest("GET", "/api/v1/archive/arc-missing", None, b"")
            .expect("不存在的 ID 由 hook 返回 404");
        assert_eq!(missing.status, 404);
        let missing_json: Value = serde_json::from_slice(&missing.body).unwrap();
        assert_eq!(
            missing_json["error"]["message"],
            serde_json::json!("档案记录不存在")
        );
    }

    #[test]
    fn desktop_archive_hook_rest_update_and_cover_return_ok_data() {
        let (temp, _store, hook, id) = hook_with_recorded_entry("archive-hook-rest-write");

        let updated = hook
            .handle_rest(
                "POST",
                &format!("/api/v1/archive/{id}"),
                None,
                r#"{"title":"REST 新标题","tags":["rest"]}"#.as_bytes(),
            )
            .expect("POST /api/v1/archive/:id 必须由 hook 处理");
        assert_eq!(updated.status, 200);
        let updated_json: Value = serde_json::from_slice(&updated.body).unwrap();
        assert_eq!(updated_json["ok"], serde_json::json!(true));
        assert_eq!(
            updated_json["data"]["display"]["title"],
            serde_json::json!("REST 新标题")
        );

        let cover = temp.write("cover.jpg", JPEG_HEAD);
        let cover_body = serde_json::to_vec(&serde_json::json!({
            "sourcePath": cover.display().to_string(),
        }))
        .unwrap();
        let covered = hook
            .handle_rest(
                "POST",
                &format!("/api/v1/archive/{id}/cover"),
                None,
                &cover_body,
            )
            .expect("POST /api/v1/archive/:id/cover 必须由 hook 处理");
        assert_eq!(covered.status, 200);
        let covered_json: Value = serde_json::from_slice(&covered.body).unwrap();
        assert_eq!(covered_json["ok"], serde_json::json!(true));
        assert_eq!(
            covered_json["data"]["cover"]["source"],
            serde_json::json!("user")
        );

        // 空 body / 非合法 JSON：400 invalid_json（与历史 json_body 一致）。
        let empty = hook
            .handle_rest("POST", &format!("/api/v1/archive/{id}"), None, b"")
            .unwrap();
        assert_eq!(empty.status, 400);
        let empty_json: Value = serde_json::from_slice(&empty.body).unwrap();
        assert_eq!(
            empty_json["error"]["code"],
            serde_json::json!("invalid_json")
        );
        let broken = hook
            .handle_rest(
                "POST",
                &format!("/api/v1/archive/{id}"),
                None,
                b"{ not json",
            )
            .unwrap();
        assert_eq!(broken.status, 400);

        // 业务错误（不存在 ID）→ HTTP 200 + ok:false + [CODE] 拆分。
        let rejected = hook
            .handle_rest(
                "POST",
                "/api/v1/archive/arc-missing",
                None,
                br#"{"title":"x"}"#,
            )
            .unwrap();
        assert_eq!(rejected.status, 200);
        let rejected_json: Value = serde_json::from_slice(&rejected.body).unwrap();
        assert_eq!(rejected_json["ok"], serde_json::json!(false));
        assert_eq!(
            rejected_json["error"]["code"],
            serde_json::json!("archive_not_found")
        );
    }

    #[test]
    fn desktop_archive_hook_ipc_forwards_archive_commands() {
        let (temp, _store, hook, id) = hook_with_recorded_entry("archive-hook-ipc");

        let list = hook
            .handle_ipc("archive_list", &serde_json::json!({}))
            .expect("archive_list 必须由 hook 处理")
            .expect("archive_list 成功");
        assert_eq!(list["totalEntries"], serde_json::json!(1));

        let detail = hook
            .handle_ipc("archive_get", &serde_json::json!({ "id": id }))
            .expect("archive_get 必须由 hook 处理")
            .expect("archive_get 成功");
        assert_eq!(detail["id"], id);
        assert_eq!(detail["display"]["title"], serde_json::json!("演示档案 · 蓝色星球（示例）"));

        let updated = hook
            .handle_ipc(
                "archive_update",
                &serde_json::json!({
                    "id": id,
                    "patch": { "title": "IPC 新标题", "notes": "ipc" },
                }),
            )
            .expect("archive_update 必须由 hook 处理")
            .expect("archive_update 成功");
        assert_eq!(updated["display"]["title"], serde_json::json!("IPC 新标题"));

        let cover = temp.write("ipc-cover.jpg", JPEG_HEAD);
        let covered = hook
            .handle_ipc(
                "archive_set_cover",
                &serde_json::json!({ "id": id, "sourcePath": cover.display().to_string() }),
            )
            .expect("archive_set_cover 必须由 hook 处理")
            .expect("archive_set_cover 成功");
        assert_eq!(covered["cover"]["source"], serde_json::json!("user"));

        let refreshed = hook
            .handle_ipc(
                "archive_refresh_cover",
                &serde_json::json!({ "id": id, "force": false }),
            )
            .expect("archive_refresh_cover 必须由 hook 处理")
            .expect("archive_refresh_cover 成功");
        assert_eq!(refreshed["updated"], serde_json::json!(false));

        let recorded = hook
            .handle_ipc(
                "archive_record",
                &serde_json::json!({
                    "record": {
                        "jobId": "ipc-job-1",
                        "kind": "cd",
                        "mode": "cdFlac",
                        "status": "success",
                        "matchKey": "cd:toc:ipc0001",
                    },
                }),
            )
            .expect("archive_record 必须由 hook 处理")
            .expect("archive_record 成功");
        assert_eq!(recorded["created"], serde_json::json!(true));

        // 未接线的命令（archive_delete 等）→ None，由 ipc 层映射为 Unavailable。
        assert!(
            hook.handle_ipc("archive_delete", &serde_json::json!({ "id": id }))
                .is_none()
        );
    }

    #[test]
    fn desktop_archive_hook_rejects_invalid_ipc_arguments() {
        let (_temp, _store, hook, id) = hook_with_recorded_entry("archive-hook-ipc-invalid");

        match hook.handle_ipc("archive_get", &serde_json::json!({ "id": 42 })) {
            Some(Err(DispatchError::InvalidArguments(message))) => {
                assert!(message.contains("WEBUI_INVALID_ARGUMENTS"), "{message}");
            }
            other => panic!("id 类型错误必须映射为 InvalidArguments：{other:?}"),
        }
        assert!(matches!(
            hook.handle_ipc("archive_update", &serde_json::json!({ "id": id })),
            Some(Err(DispatchError::InvalidArguments(_)))
        ));
        assert!(matches!(
            hook.handle_ipc(
                "archive_record",
                &serde_json::json!({ "record": { "kind": "cd" } })
            ),
            Some(Err(DispatchError::InvalidArguments(_)))
        ));
    }

}
