//! 档案盒 A0：JSON 存储（schema v1、原子写、损坏重建、强去重、封面缓存）。
//!
//! # 布局（`<Blushift 根>/archive/`）
//!
//! ```text
//! archive/
//! ├─ index.json              # 列表摘要（id/标题/侧脊/封面相对路径/最近抓取统计）
//! ├─ index.json.bak          # 上一次成功 index 的滚动备份（尽力而为）
//! ├─ entries/<id>.json       # 单张档案卡（含 captures[] 历史）
//! ├─ covers/<id>-<sha8>.<ext># 用户导入封面的本机副本（不引用输出目录）
//! └─ backups/<时间戳>-<seq>/ # 损坏的 index/entry、被删除记录的备份
//! ```
//!
//! # 语义
//!
//! - **原子写**：同目录临时文件 + rename；失败清理临时文件，不留下半截 JSON。
//! - **损坏重建**：index 损坏/缺失/过期时，从 `entries/*.json` 重建；损坏的单条 entry
//!   备份到 `backups/` 后跳过（只丢一条，不影响其它卡）。
//! - **去重**：同一 `jobId` 幂等（不新增 capture）；同一强键（`matchKey` 或
//!   `disc.discId`）归并到既有卡，只追加 capture。弱键（卷标/大小）**不自动合并**。
//! - **删除记录**：`delete` 只删除档案记录（entry/index/封面缓存），从不触碰
//!   `outputDir` 与抓取产物。
//! - **并发**：进程内单写者互斥（静态 `Mutex`）；应用本身已有单实例守卫，
//!   A0 不引入跨进程 `.lock` 文件（P1 若 headless/WebUI 并发再迁移）。
//!
//! 本模块只做文件系统与纯数据操作：不访问光驱、不联网、不启动进程。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use blushift_engine::deps::env::ProbeEnv;
use blushift_engine::deps::manifest::system_time_to_iso8601;
use blushift_engine::hash_manifest::MANIFEST_FILE_NAME;

/// 档案库 schema 版本（不兼容变更时递增；读到未知版本按不可迁移处理并隔离）。
pub const ARCHIVE_SCHEMA_VERSION: u32 = 1;
/// 索引文件名（位于 archive 根）。
pub const INDEX_FILE_NAME: &str = "index.json";
/// 索引滚动备份文件名。
pub const INDEX_BACKUP_FILE_NAME: &str = "index.json.bak";
/// 单条记录目录名。
pub const ENTRIES_DIR_NAME: &str = "entries";
/// 封面缓存目录名。
pub const COVERS_DIR_NAME: &str = "covers";
/// 隔离备份目录名。
pub const BACKUPS_DIR_NAME: &str = "backups";

/// 单张封面导入上限（与路线图 §6.3 一致）。
pub const MAX_COVER_BYTES: u64 = 8 * 1024 * 1024;
/// 单次列表内联封面 data URL 的上限（与导入上限一致；超过则卡片显示占位，避免异常文件）。
pub const MAX_COVER_DATA_URL_BYTES: u64 = MAX_COVER_BYTES;
/// 封面发现：单次扫描顶层目录的条目上限（不递归；防御异常大目录）。
pub const MAX_COVER_SCAN_ENTRIES: usize = 512;
/// 封面发现：一次最多搜索的产物目录数（`outputDir` + 产物父目录，去重后）。
pub const MAX_COVER_SEARCH_DIRS: usize = 16;
/// 封面发现：通用 `*.jpg/png` 兜底最多尝试的候选数（按文件名排序取前若干）。
pub const MAX_COVER_GENERIC_CANDIDATES: usize = 8;
/// 封面发现：单次返回的候选拒绝警告上限（避免一目录坏图刷屏）。
const MAX_COVER_DISCOVERY_WARNINGS: usize = 6;
/// 封面来源：用户手动导入（`archive_set_cover`）。
pub const COVER_SOURCE_USER: &str = "user";
/// 封面来源：从抓取产物目录自动发现（仍复制到 `covers/`，不引用原文件）。
pub const COVER_SOURCE_OUTPUT_DIR: &str = "outputDir";
const COVER_ATTRIBUTION_USER: &str = "用户导入图片（仅本机档案使用，版权归原权利人）";
const COVER_ATTRIBUTION_OUTPUT_DIR: &str =
    "从抓取产物目录发现的封面（仅本机档案使用，版权归原权利人）";
/// 索引文件合理上限（超过视为损坏，避免把超大文件读进内存）。
pub const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
/// `SHA256SUMS.txt` 解析上限（只读文本清单，不读媒体产物）。
pub const MAX_MANIFEST_BYTES: u64 = 512 * 1024;
/// 侧脊文字上限（字符数）。
pub const MAX_SPINE_CHARS: usize = 48;
/// 标题上限（字符数）。
pub const MAX_TITLE_CHARS: usize = 200;
/// 备注上限（字符数）。
pub const MAX_NOTES_CHARS: usize = 4000;
/// 标签数量上限。
pub const MAX_TAGS: usize = 20;
/// 单个标签字符数上限。
pub const MAX_TAG_CHARS: usize = 40;
/// 单次记录保存的 BD/DVD 标题快照上限（防止异常数据撑大 JSON）。
pub const MAX_TITLES: usize = 300;
/// 单次记录保存的 CD 曲目上限。
pub const MAX_TRACKS: usize = 200;
/// 单次记录保存的产物上限。
pub const MAX_OUTPUTS: usize = 500;
/// 单次记录保存的清单哈希条目上限。
pub const MAX_HASH_ENTRIES: usize = 512;
/// 单次记录保存的警告文本上限。
pub const MAX_WARNINGS: usize = 50;
/// 目录产物递归统计的深度上限（BDMV 目录通常 ≤ 4 层；防御异常目录树）。
pub const MAX_SIZE_WALK_DEPTH: usize = 32;
/// 目录产物递归统计的条目上限（防止异常大目录阻塞档案写入）。
pub const MAX_SIZE_WALK_ENTRIES: usize = 100_000;
/// 目录产物递归统计的时间预算（防止慢盘/网络盘把 `archive_record` 拖死）。
pub const SIZE_WALK_BUDGET: Duration = Duration::from_secs(5);
/// 单次产物大小统计最多保留的警告条数（异常目录只报告前若干条）。
pub const MAX_SIZE_WARNINGS: usize = 20;

/// 进程内写互斥（应用已有单实例守卫；这里只防同进程命令并发读改写）。
static STORE_LOCK: Mutex<()> = Mutex::new(());
/// 临时文件/备份目录唯一序号。
static SEQ: AtomicU64 = AtomicU64::new(0);

fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn lock_store() -> std::sync::MutexGuard<'static, ()> {
    STORE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ─────────────────────────────────────────────────────────────────────────────
// 持久化数据模型（schema v1，camelCase；未知字段忽略，不做 deny_unknown_fields）
// ─────────────────────────────────────────────────────────────────────────────

/// 一张档案卡（推荐粒度：一个光盘身份一张卡，`captures[]` 保留每次抓取）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntry {
    /// schema 版本（写入时固定为 [`ARCHIVE_SCHEMA_VERSION`]）。
    #[serde(default)]
    pub schema_version: u32,
    /// 稳定 ID（`arc-YYYYMMDD-HHMMSS-xxxxxx`；不依赖 uuid crate）。
    #[serde(default)]
    pub id: String,
    /// 创建时间（UTC ISO-8601）。
    #[serde(default)]
    pub created_at: String,
    /// 最近更新时间（UTC ISO-8601）。
    #[serde(default)]
    pub updated_at: String,
    /// 强去重键（`disc:<discId>` / `cd:toc:<hash>`；A0 由抓取终态 DTO 提供）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_key: Option<String>,
    /// 光盘信息快照。
    #[serde(default)]
    pub disc: ArchiveDisc,
    /// 展示字段（用户可编辑）。
    #[serde(default)]
    pub display: ArchiveDisplay,
    /// 封面（用户导入的本机副本）。
    #[serde(default)]
    pub cover: ArchiveCover,
    /// 抓取历史（按时间顺序追加）。
    #[serde(default)]
    pub captures: Vec<ArchiveCapture>,
    /// 汇总统计（最近一次抓取 + 累计次数）。
    #[serde(default)]
    pub stats: ArchiveStats,
}

impl Default for ArchiveEntry {
    fn default() -> Self {
        Self {
            schema_version: ARCHIVE_SCHEMA_VERSION,
            id: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
            match_key: None,
            disc: ArchiveDisc::default(),
            display: ArchiveDisplay::default(),
            cover: ArchiveCover::default(),
            captures: Vec::new(),
            stats: ArchiveStats::default(),
        }
    }
}

/// 光盘信息快照（无则明确为 `unknown`/`null`，不伪造）。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveDisc {
    /// `bd` / `uhdBluRay` / `dvd` / `cd` / `data` / `unknown`。
    #[serde(default)]
    pub kind: String,
    /// 卷标（可能为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_label: Option<String>,
    /// 稳定光盘 ID（MakeMKV CINFO 32 / CD TOC hash 等；无则 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_id: Option<String>,
    /// ID 来源：`makemkvCinfo32` / `tocHash` / `fallback` / `unavailable`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_id_source: Option<String>,
    /// 光盘/产物容量字节（未知为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// 标题/轨道数量（未知为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_count: Option<u32>,
    /// 是否 UHD（未知为 null，不猜测）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_uhd: Option<bool>,
    /// 内容平台（`ps3` / `saturn` / `ps2` / `xbox`；**旧记录缺省 = None**，serde default）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// 平台内标题 ID（如 `BCES-01584`；与 `discId` 区分，后者可来自 MakeMKV CINFO）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_title_id: Option<String>,
    /// 区域提示（仅展示；由平台字段推导）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// 元数据状态：`readable` / `partial` / `locked` / `unknown`（如实记录，不猜测）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_status: Option<String>,
    /// 加密状态：`sectorMap` / `none` / `unknown`（**不存 key/密钥材料**）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<String>,
    /// 原始 ISO 路径（只读展示；删除档案不动产物）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_iso_path: Option<String>,
}

/// 用户可编辑的展示字段。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveDisplay {
    /// 卡片标题（默认由标题/卷标生成）。
    #[serde(default)]
    pub title: String,
    /// 侧脊文字（默认由标题生成，≤48 字符）。
    #[serde(default)]
    pub spine_text: String,
    /// 用户改过侧脊后不再自动覆盖。
    #[serde(default)]
    pub spine_edited: bool,
    /// 备注。
    #[serde(default)]
    pub notes: String,
    /// 标签。
    #[serde(default)]
    pub tags: Vec<String>,
}

/// 封面缓存信息（只存本地相对路径；不存远程 URL/直链）。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveCover {
    /// `none` / `user`（用户手动导入）/ `outputDir`（从抓取产物目录自动发现）。
    #[serde(default)]
    pub source: String,
    /// 相对 archive 根的文件路径（如 `covers/arc-...-a1b2c3.jpg`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_file: Option<String>,
    /// MIME（`image/jpeg` / `image/png` / `image/webp`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// 字节数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// SHA-256（小写十六进制）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 导入时间（UTC ISO-8601）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_at: Option<String>,
    /// 版权提示（仅本机个人使用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
}

/// 一次抓取（MKV / BDMV 备份 / CD FLAC）。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveCapture {
    /// capture ID（`cap-YYYYMMDD-HHMMSS-xxxxxx`）。
    #[serde(default)]
    pub id: String,
    /// 后端抓取任务 ID（幂等键）。
    #[serde(default)]
    pub job_id: String,
    /// `mkv` / `bdmvBackup` / `cdFlac`。
    #[serde(default)]
    pub mode: String,
    /// `success` / `partial` / `failed` / `cancelled`。
    #[serde(default)]
    pub status: String,
    /// 开始时间（UTC ISO-8601；未知为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// 结束时间（UTC ISO-8601；未知为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// 本机记录的归档时间（UTC ISO-8601）。
    #[serde(default)]
    pub recorded_at: String,
    /// 耗时毫秒（未知为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// `disc` / `iso` / `file` / `dev`（未知为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    /// ISO/目录/设备来源路径（物理光盘为 null；不做脱敏）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    /// 驱动器身份（物理盘）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<ArchiveDrive>,
    /// 输出目录（产物所在根；删除记录不会删除它）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// BD/DVD 标题表快照。
    #[serde(default)]
    pub titles: Vec<ArchiveTitle>,
    /// CD 曲目表快照。
    #[serde(default)]
    pub tracks: Vec<ArchiveTrack>,
    /// CUE 文件路径（CD）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cue_path: Option<String>,
    /// 产物清单。
    #[serde(default)]
    pub outputs: Vec<ArchiveOutput>,
    /// `SHA256SUMS.txt` 清单信息。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ArchiveManifest>,
    /// 产物 SHA-256（来自现有 manifest / 结果 DTO；取不到则为空并标注）。
    #[serde(default)]
    pub artifact_hashes: Vec<ArchiveArtifactHash>,
    /// 哈希来源：`manifest` / `outputs` / `unavailable`。
    #[serde(default)]
    pub hash_status: String,
    /// 产品级警告文本（不存完整抓取日志）。
    #[serde(default)]
    pub warnings: Vec<String>,
    /// 失败/取消原因（成功为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// BD/DVD 已完成标题数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub titles_completed: Option<u32>,
    /// BD/DVD 计划标题数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub titles_total: Option<u32>,
    /// 校验摘要（CD AR/CTDB；无则 null，不伪造）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
}

/// 驱动器身份快照。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveDrive {
    /// Windows 盘符（`F`）或设备名。
    #[serde(default)]
    pub id: String,
    /// 型号（未知为 null）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// BD/DVD 标题一行。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveTitle {
    #[serde(default)]
    pub title_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapters: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mpls: Option<u32>,
    #[serde(default)]
    pub suspected_fake: bool,
}

/// CD 曲目一行。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveTrack {
    #[serde(default)]
    pub number: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ar_v1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ar_v2: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eac_crc: Option<String>,
    #[serde(default)]
    pub copy_ok: bool,
}

/// 单个产物。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveOutput {
    /// `mkv` / `image` / `track` / `cue` / `cover` / `log` / `json` / `backupEntry` 等。
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub file_name: String,
    /// 字节数（结果 DTO 未提供时由 store 只读 stat 补全；目录为递归汇总值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// `SHA256SUMS.txt` 清单信息。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub files: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 产物哈希一行。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveArtifactHash {
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub sha256: String,
}

/// 汇总统计。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveStats {
    /// 最近一次抓取状态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// 最近一次抓取模式。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_mode: Option<String>,
    /// capture 数量。
    #[serde(default)]
    pub capture_count: u32,
    /// 最近一次抓取的产物字节数。
    #[serde(default)]
    pub total_bytes: u64,
    /// 最近一次抓取的完成时间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_captured_at: Option<String>,
    /// 最近一次抓取耗时毫秒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_elapsed_ms: Option<u64>,
}

/// 索引文件（只存摘要；单条 entry 独立 JSON，损坏只丢一条）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveIndex {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub entries: Vec<ArchiveIndexEntry>,
}

/// 索引里的单卡摘要。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveIndexEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_label: Option<String>,
    /// 内容平台（`ps3` 等；旧索引缺省 = None）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// 平台内标题 ID（如 `BCES-01584`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_title_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub spine_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_source: Option<String>,
    #[serde(default)]
    pub capture_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_captured_at: Option<String>,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_elapsed_ms: Option<u64>,
}

// ─────────────────────────────────────────────────────────────────────────────
// 命令层输入/输出（store 只接受已收紧的输入）
// ─────────────────────────────────────────────────────────────────────────────

/// `archive_record` 的输入（抓取终态 hook 构造；全部字段可缺省，服务端收紧）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveRecordInput {
    pub job_id: String,
    pub kind: String,
    pub mode: String,
    pub status: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub volume_label: Option<String>,
    #[serde(default)]
    pub disc_id: Option<String>,
    #[serde(default)]
    pub disc_id_source: Option<String>,
    /// 强去重键（BD：`disc:<discId>`；CD：`cd:toc:<hash>`）；缺省时回退到 discId。
    #[serde(default)]
    pub match_key: Option<String>,
    #[serde(default)]
    pub is_uhd: Option<bool>,
    #[serde(default)]
    pub title_count: Option<u32>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub drive: Option<String>,
    #[serde(default)]
    pub drive_model: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub titles: Vec<ArchiveTitle>,
    #[serde(default)]
    pub tracks: Vec<ArchiveTrack>,
    #[serde(default)]
    pub cue_path: Option<String>,
    #[serde(default)]
    pub outputs: Vec<ArchiveOutput>,
    #[serde(default)]
    pub manifest_path: Option<String>,
    #[serde(default)]
    pub manifest_files: Option<u32>,
    #[serde(default)]
    pub manifest_skipped_reason: Option<String>,
    #[serde(default)]
    pub manifest_error: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub titles_completed: Option<u32>,
    #[serde(default)]
    pub titles_total: Option<u32>,
    #[serde(default)]
    pub verification: Option<String>,
    /// 本次抓取已存在/生成的封面路径（可空；导入失败只记警告，不影响记录）。
    #[serde(default)]
    pub cover_path: Option<String>,
}

/// `archive_update` 的编辑补丁（`None` = 保持原值）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveUpdatePatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub spine_text: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

/// `archive_record` 的结果。
#[derive(Debug, Clone)]
pub struct ArchiveRecordOutcome {
    pub entry: ArchiveEntry,
    pub created: bool,
    pub added_capture: bool,
    pub duplicate: bool,
    pub warnings: Vec<String>,
}

/// `archive_delete` 的结果（只删记录，不删产物）。
#[derive(Debug, Clone)]
pub struct ArchiveDeleteOutcome {
    pub id: String,
    pub title: String,
    pub deleted: bool,
    pub cover_removed: bool,
    /// 记录里出现过的输出目录（原样保留，未做任何删除）。
    pub outputs_preserved: Vec<String>,
    pub warnings: Vec<String>,
}

/// `archive_refresh_cover` 的结果（从产物目录只读发现 → 复制到 `covers/`）。
#[derive(Debug, Clone)]
pub struct ArchiveCoverRefreshOutcome {
    /// 刷新后的记录（未更新时原样返回）。
    pub entry: ArchiveEntry,
    /// 是否真正写入了新封面。
    pub updated: bool,
    /// 发现的海报原始绝对路径（未找到为 `None`）。
    pub source_path: Option<String>,
    /// 档案内封面副本的相对路径（`covers/...`；无封面为 `None`）。
    pub cached_file: Option<String>,
    /// 本次搜索过的产物目录（只读展示/排障；不做删除）。
    pub searched_dirs: Vec<String>,
    /// 非命令级失败：未找到海报 / 用户封面受保护 / 导入失败。
    pub error: Option<String>,
    /// 候选被跳过的原因（坏图/超大/符号链接等）。
    pub warnings: Vec<String>,
}

/// `archive_list` 的存储快照（命令层补 cover data URL）。
#[derive(Debug, Clone, Default)]
pub struct ArchiveListSnapshot {
    pub entries: Vec<ArchiveIndexEntry>,
    pub updated_at: Option<String>,
    pub warnings: Vec<String>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Store
// ─────────────────────────────────────────────────────────────────────────────

/// 档案库文件存储。
#[derive(Debug, Clone)]
pub struct ArchiveStore {
    root: PathBuf,
}

impl ArchiveStore {
    /// 以 archive 根目录构造（不触碰磁盘；首次读写时创建目录）。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 生产路径：`%LOCALAPPDATA%\Blushift\archive`；`%LOCALAPPDATA%` 不可用时
    /// 跟随便携布局 `<exe>\data\archive`（与 [`ProbeEnv`] 同源）。
    pub fn for_env(env: &ProbeEnv) -> Self {
        let root = match env.blushift_root() {
            Some(root) => root.join("archive"),
            None => env.portable_data_dir().join("archive"),
        };
        Self::new(root)
    }

    /// 生产入口：从当前进程环境构造。
    pub fn for_process() -> Self {
        Self::for_env(&ProbeEnv::from_process())
    }

    /// archive 根目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `index.json` 路径。
    pub fn index_path(&self) -> PathBuf {
        self.root.join(INDEX_FILE_NAME)
    }

    fn index_backup_path(&self) -> PathBuf {
        self.root.join(INDEX_BACKUP_FILE_NAME)
    }

    /// `entries/` 路径。
    pub fn entries_dir(&self) -> PathBuf {
        self.root.join(ENTRIES_DIR_NAME)
    }

    /// `covers/` 路径。
    pub fn covers_dir(&self) -> PathBuf {
        self.root.join(COVERS_DIR_NAME)
    }

    /// `backups/` 路径。
    pub fn backups_dir(&self) -> PathBuf {
        self.root.join(BACKUPS_DIR_NAME)
    }

    fn entry_path(&self, id: &str) -> Result<PathBuf, String> {
        let id = id.trim();
        validate_id(id)?;
        Ok(self.entries_dir().join(format!("{id}.json")))
    }

    fn ensure_dirs(&self) -> Result<(), String> {
        for dir in [
            self.root.clone(),
            self.entries_dir(),
            self.covers_dir(),
            self.backups_dir(),
        ] {
            fs::create_dir_all(&dir).map_err(|error| {
                format!(
                    "[ARCHIVE_UNAVAILABLE] 无法创建档案目录（{}）：{error}",
                    dir.display()
                )
            })?;
        }
        Ok(())
    }

    /// 读取列表摘要（index 损坏/缺失/过期时从 entries 重建）。
    pub fn list(&self) -> Result<ArchiveListSnapshot, String> {
        let _guard = lock_store();
        self.list_locked(SystemTime::now())
    }

    fn list_locked(&self, now: SystemTime) -> Result<ArchiveListSnapshot, String> {
        self.ensure_dirs()?;
        let (mut index, mut warnings) = self.load_index_or_rebuild(now)?;
        // index 与 entries 目录一致性：多/少文件都重建（崩溃时 entry 已写但 index 未写）。
        let disk_ids = self.entry_ids_on_disk()?;
        let index_ids: BTreeSet<String> =
            index.entries.iter().map(|entry| entry.id.clone()).collect();
        if disk_ids != index_ids {
            let (rebuilt, rebuild_warnings) = self.rebuild_index(now)?;
            index = rebuilt;
            warnings.extend(rebuild_warnings);
            warnings.push(
                "[ARCHIVE_INDEX_STALE] 索引与单条记录目录不一致，已从 entries 重建索引".to_string(),
            );
        }
        let mut entries = index.entries;
        entries.sort_by(|left, right| {
            index_sort_key(right)
                .cmp(&index_sort_key(left))
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(ArchiveListSnapshot {
            entries,
            updated_at: index.updated_at,
            warnings,
        })
    }

    /// 读取单条完整记录（不存在返回 `Ok(None)`）。
    pub fn get(&self, id: &str) -> Result<Option<ArchiveEntry>, String> {
        let _guard = lock_store();
        self.get_locked(id)
    }

    fn get_locked(&self, id: &str) -> Result<Option<ArchiveEntry>, String> {
        let path = self.entry_path(id)?;
        match fs::read(&path) {
            Ok(bytes) => {
                let entry: ArchiveEntry = serde_json::from_slice(&bytes).map_err(|error| {
                    format!(
                        "[ARCHIVE_ENTRY_CORRUPT] 档案记录损坏（{}）：{error}",
                        path.display()
                    )
                })?;
                self.validate_loaded_entry(&entry, &path)?;
                Ok(Some(entry))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!(
                "[ARCHIVE_UNAVAILABLE] 读取档案记录失败（{}）：{error}",
                path.display()
            )),
        }
    }

    /// 抓取终态落库：同 jobId 幂等；同强键归并 capture；否则新建卡。
    pub fn record(
        &self,
        input: &ArchiveRecordInput,
        now: SystemTime,
    ) -> Result<ArchiveRecordOutcome, String> {
        // 归一化包含只读 stat 与清单解析（目录产物可能递归扫描）；放在进程内写锁之外，
        // 避免慢盘上的大目录扫描阻塞 `archive_list` / `archive_get`。
        let normalized = NormalizedRecord::try_from_input(input, now)?;
        let _guard = lock_store();
        self.record_locked(normalized, now)
    }

    fn record_locked(
        &self,
        normalized: NormalizedRecord,
        now: SystemTime,
    ) -> Result<ArchiveRecordOutcome, String> {
        self.ensure_dirs()?;
        let (mut entries, mut warnings) = self.load_all_entries(now)?;
        let now_iso = system_time_to_iso8601(now);

        // 同一 jobId 幂等：不新增 capture，返回既有卡。
        if let Some(entry) = entries.iter().find(|entry| {
            entry
                .captures
                .iter()
                .any(|capture| capture.job_id == normalized.job_id)
        }) {
            return Ok(ArchiveRecordOutcome {
                entry: entry.clone(),
                created: false,
                added_capture: false,
                duplicate: true,
                warnings,
            });
        }

        let matcher = EntryMatcher::new(&normalized);
        let matched_index = entries.iter().position(|entry| matcher.matches(entry));
        let created = matched_index.is_none();
        // 自动发现封面只记非致命提示（坏图/超大/相对目录等），不阻断落库。
        warnings.extend(normalized.auto_cover_warnings.iter().cloned());
        let saved_entry = if let Some(index) = matched_index {
            let entry = &mut entries[index];
            merge_disc_snapshot(&mut entry.disc, &normalized);
            entry.captures.push(normalized.capture.clone());
            recompute_stats(entry);
            if entry.display.title.trim().is_empty() || entry.display.title == DEFAULT_TITLE {
                entry.display.title = normalized.title.clone();
            }
            if !entry.display.spine_edited {
                entry.display.spine_text = default_spine(&entry.display.title);
            }
            entry.updated_at = now_iso.clone();
            warnings.extend(self.import_cover_if_any(entry, normalized.cover_path.as_deref(), now));
            warnings.extend(self.import_discovered_cover_if_any(
                entry,
                normalized.auto_cover_path.as_deref(),
                now,
            ));
            self.persist_entry(entry)?;
            entry.clone()
        } else {
            let mut entry = ArchiveEntry {
                schema_version: ARCHIVE_SCHEMA_VERSION,
                id: new_id("arc", now),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                match_key: normalized.match_key.clone(),
                disc: normalized.disc.clone(),
                display: ArchiveDisplay {
                    title: normalized.title.clone(),
                    spine_text: default_spine(&normalized.title),
                    spine_edited: false,
                    notes: String::new(),
                    tags: Vec::new(),
                },
                cover: ArchiveCover::default(),
                captures: vec![normalized.capture.clone()],
                stats: ArchiveStats::default(),
            };
            recompute_stats(&mut entry);
            warnings.extend(self.import_cover_if_any(
                &mut entry,
                normalized.cover_path.as_deref(),
                now,
            ));
            warnings.extend(self.import_discovered_cover_if_any(
                &mut entry,
                normalized.auto_cover_path.as_deref(),
                now,
            ));
            self.persist_entry(&entry)?;
            entries.push(entry.clone());
            entry
        };

        // 统一重建 index（记录过程中可能修复了损坏/缺失索引）。
        let index = index_from_entries(&entries, now);
        self.persist_index(&index, now)?;
        Ok(ArchiveRecordOutcome {
            entry: saved_entry,
            created,
            added_capture: true,
            duplicate: false,
            warnings,
        })
    }

    /// 用户编辑标题/侧脊/备注/标签（持久化，返回更新后的记录）。
    pub fn update(
        &self,
        id: &str,
        patch: &ArchiveUpdatePatch,
        now: SystemTime,
    ) -> Result<ArchiveEntry, String> {
        let _guard = lock_store();
        self.ensure_dirs()?;
        let mut entry = self
            .get_locked(id)?
            .ok_or_else(|| format!("[ARCHIVE_NOT_FOUND] 档案记录不存在：{id}"))?;

        if let Some(title) = &patch.title {
            let title = title.trim();
            if title.is_empty() {
                return Err("[ARCHIVE_INVALID] 标题不能为空".to_string());
            }
            if char_count(title) > MAX_TITLE_CHARS {
                return Err(format!(
                    "[ARCHIVE_INVALID] 标题最多 {MAX_TITLE_CHARS} 个字符（收到 {}）",
                    char_count(title)
                ));
            }
            entry.display.title = title.to_string();
            if !entry.display.spine_edited {
                entry.display.spine_text = default_spine(title);
            }
        }
        if let Some(spine) = &patch.spine_text {
            let spine = spine.trim();
            if char_count(spine) > MAX_SPINE_CHARS {
                return Err(format!(
                    "[ARCHIVE_INVALID] 侧脊文字最多 {MAX_SPINE_CHARS} 个字符（收到 {}）",
                    char_count(spine)
                ));
            }
            entry.display.spine_text = spine.to_string();
            // 明确编辑过侧脊 → 不再被默认规则覆盖（清空也保留该选择）。
            entry.display.spine_edited = true;
        }
        if let Some(notes) = &patch.notes {
            let notes = notes.trim();
            if char_count(notes) > MAX_NOTES_CHARS {
                return Err(format!(
                    "[ARCHIVE_INVALID] 备注最多 {MAX_NOTES_CHARS} 个字符（收到 {}）",
                    char_count(notes)
                ));
            }
            entry.display.notes = notes.to_string();
        }
        if let Some(tags) = &patch.tags {
            entry.display.tags = normalize_tags(tags)?;
        }
        entry.updated_at = system_time_to_iso8601(now);
        self.persist_entry(&entry)?;
        self.refresh_index_entry(&entry, now)?;
        Ok(entry)
    }

    /// 导入/替换/移除封面（`source` 为 `None` 或空串 = 移除）。
    ///
    /// 只复制用户选中的图片到 `covers/`（≤8 MiB，JPEG/PNG/WebP），不引用原输出目录。
    pub fn set_cover(
        &self,
        id: &str,
        source: Option<&str>,
        now: SystemTime,
    ) -> Result<ArchiveEntry, String> {
        let _guard = lock_store();
        self.ensure_dirs()?;
        let mut entry = self
            .get_locked(id)?
            .ok_or_else(|| format!("[ARCHIVE_NOT_FOUND] 档案记录不存在：{id}"))?;
        let previous = entry.cover.cached_file.clone();
        match source.map(str::trim).filter(|value| !value.is_empty()) {
            None => {
                entry.cover = ArchiveCover::default();
                self.remove_cover_file(previous.as_deref());
            }
            Some(source) => {
                let cover = self.import_cover(&entry.id, Path::new(source), now)?;
                entry.cover = cover;
                if previous.as_deref() != entry.cover.cached_file.as_deref() {
                    self.remove_cover_file(previous.as_deref());
                }
            }
        }
        entry.updated_at = system_time_to_iso8601(now);
        self.persist_entry(&entry)?;
        self.refresh_index_entry(&entry, now)?;
        Ok(entry)
    }

    /// 从档案最近抓取的产物目录重新发现海报并导入封面（半自动刷新）。
    ///
    /// - 只读扫描最近 capture 的 `outputDir` 与产物父目录（按新→旧、去重、有界）；
    /// - 海报按优先级发现并校验（普通文件/非空/≤8 MiB/图片魔数；不跟随符号链接）；
    /// - `force=false` 时**不覆盖用户手动导入的封面**（返回 `[ARCHIVE_COVER_PROTECTED]`）；
    /// - 未找到/导入失败不返回 `Err`，而是 `updated=false` + `error`，由 UI 提示；只有
    ///   档案不存在/存储损坏等命令级错误才返回 `Err`。
    pub fn refresh_cover(
        &self,
        id: &str,
        force: bool,
        now: SystemTime,
    ) -> Result<ArchiveCoverRefreshOutcome, String> {
        let _guard = lock_store();
        self.ensure_dirs()?;
        let mut entry = self
            .get_locked(id)?
            .ok_or_else(|| format!("[ARCHIVE_NOT_FOUND] 档案记录不存在：{id}"))?;
        let search_dirs = cover_search_dirs_for_captures(&entry.captures);
        let searched_dirs: Vec<String> = search_dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect();
        if search_dirs.is_empty() {
            return Ok(ArchiveCoverRefreshOutcome {
                entry,
                updated: false,
                source_path: None,
                cached_file: None,
                searched_dirs,
                error: Some(
                    "[ARCHIVE_COVER_NOT_FOUND] 该档案没有可搜索的产物目录（capture 未记录 \
                     outputDir 且文件产物路径为空）"
                        .to_string(),
                ),
                warnings: Vec::new(),
            });
        }

        let mut warnings = Vec::new();
        let mut discovered: Option<PathBuf> = None;
        for dir in &search_dirs {
            let discovery = discover_cover_in_output_dir(dir);
            warnings.extend(discovery.warnings);
            if let Some(path) = discovery.path {
                discovered = Some(path);
                break;
            }
        }
        let Some(source_path) = discovered else {
            return Ok(ArchiveCoverRefreshOutcome {
                entry,
                updated: false,
                source_path: None,
                cached_file: None,
                searched_dirs,
                error: Some(
                    "[ARCHIVE_COVER_NOT_FOUND] 未在产物目录找到可用封面（支持 poster.jpg / \
                     poster.png / folder.jpg / cover.jpg / <文件名>-poster.jpg 等，≤8 MiB 的 \
                     JPEG/PNG/WebP）"
                        .to_string(),
                ),
                warnings,
            });
        };
        let source_display = source_path.display().to_string();
        let cached_file = entry.cover.cached_file.clone();

        if !force && entry.cover.source == COVER_SOURCE_USER && cached_file.is_some() {
            return Ok(ArchiveCoverRefreshOutcome {
                entry,
                updated: false,
                source_path: Some(source_display),
                cached_file,
                searched_dirs,
                error: Some(
                    "[ARCHIVE_COVER_PROTECTED] 当前封面为用户手动导入，默认不覆盖；如确认替换请使用 \
                     force=true"
                        .to_string(),
                ),
                warnings,
            });
        }

        let previous = entry.cover.cached_file.clone();
        let imported = match self.import_cover_with_origin(
            &entry.id,
            &source_path,
            COVER_SOURCE_OUTPUT_DIR,
            COVER_ATTRIBUTION_OUTPUT_DIR,
            now,
        ) {
            Ok(cover) => cover,
            Err(error) => {
                return Ok(ArchiveCoverRefreshOutcome {
                    entry,
                    updated: false,
                    source_path: Some(source_display),
                    cached_file,
                    searched_dirs,
                    error: Some(format!(
                        "[ARCHIVE_COVER_IMPORT_FAILED] 已在产物目录发现封面但导入失败：{error}"
                    )),
                    warnings,
                });
            }
        };
        // 内容与缓存都未变化：不写 updated_at、不重写 entry（导入本身幂等）。
        let unchanged = self.cover_cache_present(&entry.cover)
            && entry.cover.cached_file.as_deref() == imported.cached_file.as_deref()
            && entry.cover.sha256 == imported.sha256;
        if unchanged {
            warnings
                .push("[ARCHIVE_COVER_UNCHANGED] 产物目录海报与当前封面一致（未改变）".to_string());
            return Ok(ArchiveCoverRefreshOutcome {
                entry,
                updated: false,
                source_path: Some(source_display),
                cached_file,
                searched_dirs,
                error: None,
                warnings,
            });
        }
        entry.cover = imported;
        if previous.as_deref() != entry.cover.cached_file.as_deref() {
            self.remove_cover_file(previous.as_deref());
        }
        entry.updated_at = system_time_to_iso8601(now);
        self.persist_entry(&entry)?;
        self.refresh_index_entry(&entry, now)?;
        let cached_file = entry.cover.cached_file.clone();
        Ok(ArchiveCoverRefreshOutcome {
            entry,
            updated: true,
            source_path: Some(source_display),
            cached_file,
            searched_dirs,
            error: None,
            warnings,
        })
    }

    /// 删除档案记录（**不删产物**）：entry JSON 备份到 `backups/` 后移除；封面缓存一并清理。
    pub fn delete(&self, id: &str, now: SystemTime) -> Result<ArchiveDeleteOutcome, String> {
        let _guard = lock_store();
        self.ensure_dirs()?;
        let entry = self
            .get_locked(id)?
            .ok_or_else(|| format!("[ARCHIVE_NOT_FOUND] 档案记录不存在：{id}"))?;
        let mut warnings = Vec::new();
        let backup = self.backup_file(&self.entry_path(id)?, &format!("deleted-{id}.json"), now);
        if backup.is_none() {
            warnings.push(format!("[ARCHIVE_BACKUP_SKIPPED] 无法备份待删除记录：{id}"));
        }
        match fs::remove_file(self.entry_path(id)?) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "[ARCHIVE_UNAVAILABLE] 删除档案记录失败（{id}）：{error}"
                ));
            }
        }
        let cover_removed = self.remove_cover_file(entry.cover.cached_file.as_deref());
        // index 从剩余 entries 重建，避免旧摘要残留。
        let (_index, rebuild_warnings) = self.rebuild_index(now)?;
        warnings.extend(rebuild_warnings);
        let mut outputs_preserved: Vec<String> = Vec::new();
        for capture in &entry.captures {
            if let Some(dir) = &capture.output_dir {
                if !outputs_preserved.iter().any(|existing| existing == dir) {
                    outputs_preserved.push(dir.clone());
                }
            }
            for output in &capture.outputs {
                let parent = Path::new(&output.path)
                    .parent()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                if !parent.is_empty()
                    && !outputs_preserved.iter().any(|existing| existing == &parent)
                {
                    outputs_preserved.push(parent);
                }
            }
        }
        Ok(ArchiveDeleteOutcome {
            id: entry.id.clone(),
            title: entry.display.title.clone(),
            deleted: true,
            cover_removed,
            outputs_preserved,
            warnings,
        })
    }

    /// 读取封面为 `data:<mime>;base64,…`（供 WebView `<img>` 在 CSP `img-src data:` 下显示）。
    pub fn cover_data_url(&self, entry: &ArchiveEntry) -> Option<String> {
        self.cover_data_url_for(
            entry.cover.cached_file.as_deref(),
            entry.cover.mime.as_deref(),
        )
    }

    /// 读取索引摘要对应的封面 data URL（列表用）。
    pub fn cover_data_url_for(
        &self,
        cached_file: Option<&str>,
        mime: Option<&str>,
    ) -> Option<String> {
        let relative = safe_relative_path(cached_file?)?;
        let path = self.root.join(&relative);
        let metadata = fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_COVER_DATA_URL_BYTES {
            return None;
        }
        let bytes = fs::read(&path).ok()?;
        let mime = mime
            .map(str::to_string)
            .or_else(|| detect_image(&bytes).map(|(_, mime)| mime.to_string()))?;
        Some(data_url(&mime, &bytes))
    }

    // ─── 内部：索引 / 重建 ────────────────────────────────────────────────

    fn load_index_or_rebuild(
        &self,
        now: SystemTime,
    ) -> Result<(ArchiveIndex, Vec<String>), String> {
        let path = self.index_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.rebuild_index(now);
            }
            Err(error) => {
                return Err(format!(
                    "[ARCHIVE_UNAVAILABLE] 读取档案索引失败（{}）：{error}",
                    path.display()
                ));
            }
        };
        let mut warnings = Vec::new();
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            self.quarantine_index();
            let (index, rebuild_warnings) = self.rebuild_index(now)?;
            warnings.extend(rebuild_warnings);
            warnings.push(
                "[ARCHIVE_INDEX_CORRUPT] 档案索引异常过大，已备份并通单条记录重建".to_string(),
            );
            return Ok((index, warnings));
        }
        match serde_json::from_slice::<ArchiveIndex>(&bytes) {
            Ok(index)
                if index.schema_version == 0 || index.schema_version == ARCHIVE_SCHEMA_VERSION =>
            {
                if index.entries.iter().any(|entry| entry.id.trim().is_empty()) {
                    self.quarantine_index();
                    let (index, rebuild_warnings) = self.rebuild_index(now)?;
                    warnings.extend(rebuild_warnings);
                    warnings.push(
                        "[ARCHIVE_INDEX_CORRUPT] 索引含空 id 条目，已从单条记录重建".to_string(),
                    );
                    return Ok((index, warnings));
                }
                Ok((index, warnings))
            }
            Ok(unsupported) => {
                self.quarantine_index();
                let (index, rebuild_warnings) = self.rebuild_index(now)?;
                warnings.extend(rebuild_warnings);
                warnings.push(format!(
                    "[ARCHIVE_INDEX_CORRUPT] 索引 schema={} 不受支持，已备份并重建",
                    unsupported.schema_version
                ));
                Ok((index, warnings))
            }
            Err(error) => {
                self.quarantine_index();
                let (index, rebuild_warnings) = self.rebuild_index(now)?;
                warnings.extend(rebuild_warnings);
                warnings.push(format!(
                    "[ARCHIVE_INDEX_CORRUPT] 索引 JSON 损坏（{error}），已备份并重建"
                ));
                Ok((index, warnings))
            }
        }
    }

    /// 从 `entries/*.json` 重建 index；损坏条目备份到 `backups/` 后移除。
    fn rebuild_index(&self, now: SystemTime) -> Result<(ArchiveIndex, Vec<String>), String> {
        self.ensure_dirs()?;
        let mut warnings = Vec::new();
        let mut entries = Vec::new();
        let paths = self.sorted_entry_paths()?;
        for path in paths {
            match fs::read(&path) {
                Ok(bytes) => match serde_json::from_slice::<ArchiveEntry>(&bytes) {
                    Ok(entry)
                        if !entry.id.trim().is_empty()
                            && (entry.schema_version == 0
                                || entry.schema_version == ARCHIVE_SCHEMA_VERSION) =>
                    {
                        entries.push(entry);
                    }
                    Ok(entry) => {
                        self.quarantine_entry(&path, now);
                        warnings.push(format!(
                            "[ARCHIVE_ENTRY_SKIPPED] 单条档案 schema={} 不受支持，已备份并跳过（{}）",
                            entry.schema_version,
                            path.display()
                        ));
                    }
                    Err(error) => {
                        self.quarantine_entry(&path, now);
                        warnings.push(format!(
                            "[ARCHIVE_ENTRY_CORRUPT] 单条档案 JSON 损坏，已备份并跳过（{}）：{error}",
                            path.display()
                        ));
                    }
                },
                Err(error) => warnings.push(format!(
                    "[ARCHIVE_ENTRY_CORRUPT] 读取单条档案失败，已跳过（{}）：{error}",
                    path.display()
                )),
            }
        }
        let index = index_from_entries(&entries, now);
        self.persist_index(&index, now)?;
        Ok((index, warnings))
    }

    /// 全量扫描 entries（抓取落库的去重需要跨卡判断；A0 卡片量小，可接受）。
    fn load_all_entries(
        &self,
        now: SystemTime,
    ) -> Result<(Vec<ArchiveEntry>, Vec<String>), String> {
        self.ensure_dirs()?;
        let mut warnings = Vec::new();
        let mut entries = Vec::new();
        for path in self.sorted_entry_paths()? {
            match fs::read(&path) {
                Ok(bytes) => match serde_json::from_slice::<ArchiveEntry>(&bytes) {
                    Ok(entry)
                        if !entry.id.trim().is_empty()
                            && (entry.schema_version == 0
                                || entry.schema_version == ARCHIVE_SCHEMA_VERSION) =>
                    {
                        entries.push(entry);
                    }
                    Ok(entry) => {
                        self.quarantine_entry(&path, now);
                        warnings.push(format!(
                            "[ARCHIVE_ENTRY_SKIPPED] 单条档案 schema={} 不受支持，已备份并跳过",
                            entry.schema_version
                        ));
                    }
                    Err(error) => {
                        self.quarantine_entry(&path, now);
                        warnings.push(format!(
                            "[ARCHIVE_ENTRY_CORRUPT] 单条档案 JSON 损坏，已备份并跳过：{error}"
                        ));
                    }
                },
                Err(error) => warnings.push(format!(
                    "[ARCHIVE_ENTRY_CORRUPT] 读取单条档案失败，已跳过：{error}"
                )),
            }
        }
        Ok((entries, warnings))
    }

    fn sorted_entry_paths(&self) -> Result<Vec<PathBuf>, String> {
        let dir = self.entries_dir();
        let read = fs::read_dir(&dir).map_err(|error| {
            format!(
                "[ARCHIVE_UNAVAILABLE] 读取档案目录失败（{}）：{error}",
                dir.display()
            )
        })?;
        let mut paths: Vec<PathBuf> = read
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            })
            .collect();
        paths.sort();
        Ok(paths)
    }

    fn entry_ids_on_disk(&self) -> Result<BTreeSet<String>, String> {
        let mut ids = BTreeSet::new();
        for path in self.sorted_entry_paths()? {
            if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                ids.insert(stem.to_string());
            }
        }
        Ok(ids)
    }

    fn persist_index(&self, index: &ArchiveIndex, now: SystemTime) -> Result<(), String> {
        let mut persisted = index.clone();
        persisted.schema_version = ARCHIVE_SCHEMA_VERSION;
        persisted.updated_at = Some(system_time_to_iso8601(now));
        let bytes = serde_json::to_vec_pretty(&persisted)
            .map_err(|error| format!("[ARCHIVE_INTERNAL_ERROR] 序列化档案索引失败：{error}"))?;
        // 滚动备份上一次成功 index（尽力而为；不阻塞写入）。
        let path = self.index_path();
        if path.is_file() {
            let _ = fs::copy(&path, self.index_backup_path());
        }
        write_atomic(&path, &bytes_with_newline(bytes))
            .map_err(|error| format!("[ARCHIVE_UNAVAILABLE] 写入档案索引失败：{error}"))
    }

    fn persist_entry(&self, entry: &ArchiveEntry) -> Result<(), String> {
        let path = self.entry_path(&entry.id)?;
        let bytes = serde_json::to_vec_pretty(entry)
            .map_err(|error| format!("[ARCHIVE_INTERNAL_ERROR] 序列化档案记录失败：{error}"))?;
        write_atomic(&path, &bytes_with_newline(bytes))
            .map_err(|error| format!("[ARCHIVE_UNAVAILABLE] 写入档案记录失败：{error}"))
    }

    fn refresh_index_entry(&self, entry: &ArchiveEntry, now: SystemTime) -> Result<(), String> {
        let (mut index, _warnings) = self.load_index_or_rebuild(now)?;
        index.entries.retain(|item| item.id != entry.id);
        index.entries.push(summary_from_entry(entry));
        index.entries.sort_by(|left, right| {
            index_sort_key(right)
                .cmp(&index_sort_key(left))
                .then_with(|| right.id.cmp(&left.id))
        });
        self.persist_index(&index, now)
    }

    fn validate_loaded_entry(&self, entry: &ArchiveEntry, path: &Path) -> Result<(), String> {
        if entry.id.trim().is_empty() {
            return Err(format!(
                "[ARCHIVE_ENTRY_CORRUPT] 档案记录缺少 id：{}",
                path.display()
            ));
        }
        if entry.schema_version != 0 && entry.schema_version != ARCHIVE_SCHEMA_VERSION {
            return Err(format!(
                "[ARCHIVE_ENTRY_SKIPPED] 档案记录 schema={} 不受支持：{}",
                entry.schema_version,
                path.display()
            ));
        }
        Ok(())
    }

    // ─── 内部：封面 ────────────────────────────────────────────────────────

    fn import_cover_if_any(
        &self,
        entry: &mut ArchiveEntry,
        source: Option<&str>,
        now: SystemTime,
    ) -> Vec<String> {
        let Some(source) = source.map(str::trim).filter(|value| !value.is_empty()) else {
            return Vec::new();
        };
        match self.import_cover(&entry.id, Path::new(source), now) {
            Ok(cover) => {
                entry.cover = cover;
                Vec::new()
            }
            Err(error) => vec![format!("封面未导入（记录已保存）：{error}")],
        }
    }

    /// 自动发现的封面：仅在记录当前没有封面时导入（**不覆盖用户/既有封面**）。
    fn import_discovered_cover_if_any(
        &self,
        entry: &mut ArchiveEntry,
        source: Option<&Path>,
        now: SystemTime,
    ) -> Vec<String> {
        let Some(source) = source else {
            return Vec::new();
        };
        if entry.cover.cached_file.is_some() {
            return Vec::new();
        }
        match self.import_cover_with_origin(
            &entry.id,
            source,
            COVER_SOURCE_OUTPUT_DIR,
            COVER_ATTRIBUTION_OUTPUT_DIR,
            now,
        ) {
            Ok(cover) => {
                entry.cover = cover;
                Vec::new()
            }
            Err(error) => vec![format!(
                "[ARCHIVE_COVER_AUTO_SKIPPED] 产物目录封面未导入（记录已保存）：{error}"
            )],
        }
    }

    /// 封面缓存文件是否仍存在（用于刷新时判断「内容未变化」）。
    fn cover_cache_present(&self, cover: &ArchiveCover) -> bool {
        cover
            .cached_file
            .as_deref()
            .and_then(safe_relative_path)
            .is_some_and(|relative| self.root.join(relative).is_file())
    }

    fn import_cover(
        &self,
        id: &str,
        source: &Path,
        now: SystemTime,
    ) -> Result<ArchiveCover, String> {
        self.import_cover_with_origin(id, source, COVER_SOURCE_USER, COVER_ATTRIBUTION_USER, now)
    }

    fn import_cover_with_origin(
        &self,
        id: &str,
        source: &Path,
        origin: &str,
        attribution: &str,
        now: SystemTime,
    ) -> Result<ArchiveCover, String> {
        if !source.is_absolute() {
            return Err(format!(
                "[ARCHIVE_COVER_INVALID] 封面必须是绝对路径（收到 {}）",
                source.display()
            ));
        }
        let metadata = fs::metadata(source).map_err(|error| {
            format!(
                "[ARCHIVE_COVER_INVALID] 无法读取封面文件（{}）：{error}",
                source.display()
            )
        })?;
        if !metadata.is_file() {
            return Err(format!(
                "[ARCHIVE_COVER_INVALID] 封面不是普通文件（{}）",
                source.display()
            ));
        }
        if metadata.len() == 0 {
            return Err("[ARCHIVE_COVER_INVALID] 封面文件为空".to_string());
        }
        if metadata.len() > MAX_COVER_BYTES {
            return Err(format!(
                "[ARCHIVE_COVER_INVALID] 封面超过 {} MiB 上限（{} MiB）",
                MAX_COVER_BYTES / (1024 * 1024),
                metadata.len() / (1024 * 1024)
            ));
        }
        let bytes = fs::read(source).map_err(|error| {
            format!(
                "[ARCHIVE_COVER_INVALID] 读取封面失败（{}）：{error}",
                source.display()
            )
        })?;
        let (ext, mime) = detect_image(&bytes).ok_or_else(|| {
            "[ARCHIVE_COVER_INVALID] 只支持 JPEG/PNG/WebP 图片（按文件内容校验，不信任扩展名）"
                .to_string()
        })?;
        let sha256 = sha256_hex(&bytes);
        let short = &sha256[..8];
        let file_name = format!("{id}-{short}.{ext}");
        let relative = format!("{COVERS_DIR_NAME}/{file_name}");
        let target = self.covers_dir().join(&file_name);
        write_atomic(&target, &bytes).map_err(|error| {
            format!(
                "[ARCHIVE_UNAVAILABLE] 写入封面缓存失败（{}）：{error}",
                target.display()
            )
        })?;
        Ok(ArchiveCover {
            source: origin.to_string(),
            cached_file: Some(relative),
            mime: Some(mime.to_string()),
            bytes: Some(bytes.len() as u64),
            sha256: Some(sha256),
            imported_at: Some(system_time_to_iso8601(now)),
            attribution: Some(attribution.to_string()),
        })
    }

    /// 删除封面缓存文件（只允许 `covers/` 下的安全相对路径；返回是否实际删除）。
    fn remove_cover_file(&self, cached_file: Option<&str>) -> bool {
        let Some(relative) = cached_file.and_then(safe_relative_path) else {
            return false;
        };
        if !relative.starts_with(COVERS_DIR_NAME) {
            return false;
        }
        let target = self.root.join(relative);
        match fs::remove_file(&target) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(_) => false,
        }
    }

    // ─── 内部：备份/隔离 ──────────────────────────────────────────────────

    fn new_backup_dir(&self, now: SystemTime) -> Option<PathBuf> {
        let dir = self
            .backups_dir()
            .join(format!("{}-{}", timestamp_token(now), unique_suffix()));
        fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }

    fn backup_file(&self, path: &Path, label: &str, now: SystemTime) -> Option<PathBuf> {
        if !path.is_file() {
            return None;
        }
        let dir = self.new_backup_dir(now)?;
        let target = dir.join(label);
        fs::copy(path, &target).ok()?;
        Some(target)
    }

    fn quarantine_index(&self) {
        // 滚动备份之外，把损坏 index 也复制到 backups（尽力而为，不覆盖写入流程）。
        let _ = self.backup_file(&self.index_path(), "index.corrupt.json", SystemTime::now());
    }

    fn quarantine_entry(&self, path: &Path, now: SystemTime) {
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("entry.corrupt.json");
        if self.backup_file(path, label, now).is_some() {
            let _ = fs::remove_file(path);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 去重 / 归一化
// ─────────────────────────────────────────────────────────────────────────────

/// 归一化后的记录（所有字段已收紧，落库/合并只使用它）。
struct NormalizedRecord {
    job_id: String,
    match_key: Option<String>,
    title: String,
    disc: ArchiveDisc,
    capture: ArchiveCapture,
    cover_path: Option<String>,
    /// 输入未给 `coverPath` 时，从产物目录只读发现的海报（尚未复制）。
    auto_cover_path: Option<PathBuf>,
    /// 自动发现时跳过的候选原因（坏图/超大/符号链接等，只记 warning）。
    auto_cover_warnings: Vec<String>,
}

impl NormalizedRecord {
    fn try_from_input(input: &ArchiveRecordInput, now: SystemTime) -> Result<Self, String> {
        let job_id = input.job_id.trim().to_string();
        if job_id.is_empty() {
            return Err("[ARCHIVE_INVALID] jobId 不能为空".to_string());
        }
        if job_id.len() > 200 {
            return Err("[ARCHIVE_INVALID] jobId 过长（>200 字节）".to_string());
        }
        let kind = normalize_kind(&input.kind);
        let mode = normalize_mode(&input.mode)?;
        let status = normalize_status(&input.status)?;
        let volume_label = normalize_optional_text(input.volume_label.as_deref(), 200);
        let disc_id = normalize_optional_text(input.disc_id.as_deref(), 256);
        let title = normalize_optional_text(input.title.as_deref(), MAX_TITLE_CHARS)
            .or_else(|| volume_label.clone())
            .unwrap_or_else(|| DEFAULT_TITLE.to_string());
        let match_key = derive_match_key(input, disc_id.as_deref());
        // 产物大小：结果 DTO 通常不带目录/单文件大小（MakeMKV backup 不报告字节总量），
        // 这里只读 stat 补全；目录递归汇总有深度/条目数/时间预算，失败只记 warning。
        // 不改变抓取/备份行为，也不为超大媒体文件现场计算哈希。
        let mut outputs = normalize_outputs(&input.outputs);
        let size_warnings = fill_output_sizes(&mut outputs);
        let HashCollection {
            hashes: artifact_hashes,
            warnings: hash_warnings,
            from_manifest: hash_from_manifest,
            discovered_manifest,
        } = collect_artifact_hashes(
            &outputs,
            input.manifest_path.as_deref(),
            input.output_dir.as_deref(),
        );
        let hash_status = if hash_from_manifest {
            "manifest"
        } else if !artifact_hashes.is_empty() {
            "outputs"
        } else {
            "unavailable"
        }
        .to_string();
        let mut warnings = normalize_warnings(&input.warnings);
        warnings.extend(size_warnings);
        warnings.extend(hash_warnings);
        warnings.truncate(MAX_WARNINGS);
        let manifest = build_manifest(input, discovered_manifest.as_ref());
        let captured_bytes: u64 = outputs
            .iter()
            .filter_map(|output| output.size_bytes)
            .fold(0u64, u64::saturating_add);
        let size_bytes = input
            .size_bytes
            .filter(|value| *value > 0)
            .or(Some(captured_bytes));
        let drive = input
            .drive
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|id| ArchiveDrive {
                id: id.to_string(),
                model: normalize_optional_text(input.drive_model.as_deref(), 200),
            });
        let capture = ArchiveCapture {
            id: new_id("cap", now),
            job_id: job_id.clone(),
            mode: mode.to_string(),
            status: status.to_string(),
            started_at: normalize_optional_text(input.started_at.as_deref(), 64),
            finished_at: normalize_optional_text(input.finished_at.as_deref(), 64),
            recorded_at: system_time_to_iso8601(now),
            elapsed_ms: input.elapsed_ms,
            source_kind: normalize_optional_text(input.source_kind.as_deref(), 16),
            source_path: normalize_optional_text(input.source_path.as_deref(), 2048),
            drive,
            output_dir: normalize_optional_text(input.output_dir.as_deref(), 2048),
            titles: normalize_titles(&input.titles),
            tracks: normalize_tracks(&input.tracks),
            cue_path: normalize_optional_text(input.cue_path.as_deref(), 2048),
            outputs,
            manifest,
            artifact_hashes,
            hash_status,
            warnings,
            error: normalize_optional_text(input.error.as_deref(), 2000),
            titles_completed: input.titles_completed,
            titles_total: input.titles_total,
            verification: normalize_optional_text(input.verification.as_deref(), 500),
        };
        let disc = ArchiveDisc {
            kind: kind.to_string(),
            volume_label,
            disc_id,
            disc_id_source: normalize_optional_text(input.disc_id_source.as_deref(), 64)
                .or_else(|| {
                    input
                        .disc_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|_| "makemkvCinfo32".to_string())
                })
                .or_else(|| Some("unavailable".to_string())),
            size_bytes,
            title_count: input
                .title_count
                .or_else(|| (!input.titles.is_empty()).then_some(input.titles.len() as u32)),
            is_uhd: input.is_uhd,
            // PS3 平台字段由后续抓取/归档接线填充；未知一律 None（旧行为不变）。
            platform: None,
            platform_title_id: None,
            region: None,
            metadata_status: None,
            encryption: None,
            raw_iso_path: None,
        };
        let cover_path = normalize_optional_text(input.cover_path.as_deref(), 2048);
        // 输入没有显式 coverPath 时，只读发现产物目录中的刮削海报（不复制、不改文件）；
        // 真正的导入在写锁内进行，且只在记录当前没有封面时生效（不覆盖既有封面）。
        let (auto_cover_path, auto_cover_warnings) = if cover_path.is_some() {
            (None, Vec::new())
        } else {
            let dirs = cover_search_dirs(capture.output_dir.as_deref(), &capture.outputs);
            let mut discovered: Option<PathBuf> = None;
            let mut cover_warnings = Vec::new();
            for dir in &dirs {
                let discovery = discover_cover_in_output_dir(dir);
                cover_warnings.extend(discovery.warnings);
                if let Some(path) = discovery.path {
                    discovered = Some(path);
                    break;
                }
            }
            cover_warnings.truncate(MAX_WARNINGS);
            (discovered, cover_warnings)
        };
        Ok(Self {
            job_id,
            match_key,
            title,
            disc,
            capture,
            cover_path,
            auto_cover_path,
            auto_cover_warnings,
        })
    }
}

/// 强键匹配器：`matchKey` 优先；无 matchKey 时退到非空 `discId`。
struct EntryMatcher {
    match_key: Option<String>,
    disc_id: Option<String>,
}

impl EntryMatcher {
    fn new(record: &NormalizedRecord) -> Self {
        Self {
            match_key: record.match_key.clone(),
            disc_id: record.disc.disc_id.clone(),
        }
    }

    fn matches(&self, entry: &ArchiveEntry) -> bool {
        if let Some(key) = &self.match_key {
            if entry.match_key.as_deref() == Some(key.as_str()) {
                return true;
            }
        }
        if let Some(disc_id) = &self.disc_id {
            if entry.disc.disc_id.as_deref() == Some(disc_id.as_str()) {
                return true;
            }
        }
        false
    }
}

fn derive_match_key(input: &ArchiveRecordInput, disc_id: Option<&str>) -> Option<String> {
    if let Some(key) = input
        .match_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(truncate_chars(key, 512));
    }
    disc_id.map(|id| format!("disc:{id}"))
}

fn merge_disc_snapshot(target: &mut ArchiveDisc, record: &NormalizedRecord) {
    let source = &record.disc;
    if target.kind == "unknown" && source.kind != "unknown" {
        target.kind = source.kind.clone();
    }
    if target.volume_label.is_none() {
        target.volume_label = source.volume_label.clone();
    }
    if target.disc_id.is_none() {
        target.disc_id = source.disc_id.clone();
    }
    if target.disc_id_source.is_none() || target.disc_id_source.as_deref() == Some("unavailable") {
        if let Some(source_value) = &source.disc_id_source {
            target.disc_id_source = Some(source_value.clone());
        }
    }
    if target.size_bytes.unwrap_or(0) == 0 {
        target.size_bytes = source.size_bytes;
    }
    if target.title_count.is_none() {
        target.title_count = source.title_count;
    }
    if target.is_uhd.is_none() {
        target.is_uhd = source.is_uhd;
    }
}

const DEFAULT_TITLE: &str = "未命名光盘";

fn recompute_stats(entry: &mut ArchiveEntry) {
    let Some(last) = entry.captures.last() else {
        entry.stats = ArchiveStats::default();
        return;
    };
    entry.stats = ArchiveStats {
        last_status: non_empty(&last.status),
        last_mode: non_empty(&last.mode),
        capture_count: entry.captures.len() as u32,
        total_bytes: capture_bytes(last),
        last_captured_at: last
            .finished_at
            .clone()
            .or_else(|| non_empty(&last.recorded_at)),
        last_elapsed_ms: last.elapsed_ms,
    };
}

fn capture_bytes(capture: &ArchiveCapture) -> u64 {
    capture
        .outputs
        .iter()
        .filter_map(|output| output.size_bytes)
        .fold(0u64, u64::saturating_add)
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn summary_from_entry(entry: &ArchiveEntry) -> ArchiveIndexEntry {
    ArchiveIndexEntry {
        id: entry.id.clone(),
        created_at: entry.created_at.clone(),
        updated_at: entry.updated_at.clone(),
        kind: entry.disc.kind.clone(),
        volume_label: entry.disc.volume_label.clone(),
        platform: entry.disc.platform.clone(),
        platform_title_id: entry.disc.platform_title_id.clone(),
        title: entry.display.title.clone(),
        spine_text: entry.display.spine_text.clone(),
        cover_file: entry.cover.cached_file.clone(),
        cover_mime: entry.cover.mime.clone(),
        cover_source: non_empty(&entry.cover.source),
        capture_count: entry.stats.capture_count,
        last_status: entry.stats.last_status.clone(),
        last_mode: entry.stats.last_mode.clone(),
        last_captured_at: entry.stats.last_captured_at.clone(),
        total_bytes: entry.stats.total_bytes,
        last_elapsed_ms: entry.stats.last_elapsed_ms,
    }
}

fn index_from_entries(entries: &[ArchiveEntry], now: SystemTime) -> ArchiveIndex {
    let mut summaries: Vec<ArchiveIndexEntry> = entries.iter().map(summary_from_entry).collect();
    summaries.sort_by(|left, right| {
        index_sort_key(right)
            .cmp(&index_sort_key(left))
            .then_with(|| right.id.cmp(&left.id))
    });
    ArchiveIndex {
        schema_version: ARCHIVE_SCHEMA_VERSION,
        updated_at: Some(system_time_to_iso8601(now)),
        entries: summaries,
    }
}

fn index_sort_key(entry: &ArchiveIndexEntry) -> (&str, &str) {
    (
        entry.last_captured_at.as_deref().unwrap_or(""),
        entry.updated_at.as_str(),
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 归一化/校验辅助
// ─────────────────────────────────────────────────────────────────────────────

fn normalize_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bd" | "blu_ray" | "bluray" | "bluraydisc" => "bd",
        "uhd" | "uhdbluray" | "uhd_blu_ray" | "uhd-bd" => "uhdBluRay",
        "dvd" | "dvdvideo" | "dvd_video" => "dvd",
        "cd" | "audiocd" | "audio_cd" => "cd",
        "data" => "data",
        _ => "unknown",
    }
}

fn normalize_mode(raw: &str) -> Result<&'static str, String> {
    match raw.trim() {
        "mkv" => Ok("mkv"),
        "bdmvBackup" | "backup" | "bdmv_backup" => Ok("bdmvBackup"),
        "cdFlac" | "cdFlacRip" | "cd_flac" => Ok("cdFlac"),
        other => Err(format!(
            "[ARCHIVE_INVALID] mode 取值非法：只接受 mkv / bdmvBackup / cdFlac（收到 {other:?}）"
        )),
    }
}

fn normalize_status(raw: &str) -> Result<&'static str, String> {
    match raw.trim() {
        "success" => Ok("success"),
        "partial" => Ok("partial"),
        "failed" => Ok("failed"),
        "cancelled" | "canceled" => Ok("cancelled"),
        other => Err(format!(
            "[ARCHIVE_INVALID] status 取值非法：只接受 success / partial / failed / cancelled（收到 {other:?}）"
        )),
    }
}

fn normalize_optional_text(value: Option<&str>, max_chars: usize) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    Some(truncate_chars(value, max_chars))
}

fn normalize_outputs(outputs: &[ArchiveOutput]) -> Vec<ArchiveOutput> {
    outputs
        .iter()
        .take(MAX_OUTPUTS)
        .filter(|output| !output.path.trim().is_empty())
        .map(|output| ArchiveOutput {
            kind: truncate_chars(output.kind.trim(), 32),
            path: truncate_chars(output.path.trim(), 2048),
            file_name: truncate_chars(
                if output.file_name.trim().is_empty() {
                    Path::new(output.path.trim())
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("")
                } else {
                    output.file_name.trim()
                },
                500,
            ),
            size_bytes: output.size_bytes,
            sha256: output
                .sha256
                .as_deref()
                .map(str::trim)
                .filter(|value| is_sha256_hex(value))
                .map(str::to_ascii_lowercase),
        })
        .collect()
}

fn normalize_titles(titles: &[ArchiveTitle]) -> Vec<ArchiveTitle> {
    titles
        .iter()
        .take(MAX_TITLES)
        .map(|title| ArchiveTitle {
            title_id: title.title_id,
            name: normalize_optional_text(title.name.as_deref(), 300),
            duration_seconds: title.duration_seconds,
            size_bytes: title.size_bytes,
            chapters: title.chapters,
            source_mpls: title.source_mpls,
            suspected_fake: title.suspected_fake,
        })
        .collect()
}

fn normalize_tracks(tracks: &[ArchiveTrack]) -> Vec<ArchiveTrack> {
    tracks
        .iter()
        .take(MAX_TRACKS)
        .map(|track| ArchiveTrack {
            number: track.number,
            title: normalize_optional_text(track.title.as_deref(), 300),
            duration_seconds: track.duration_seconds,
            ar_v1: normalize_optional_text(track.ar_v1.as_deref(), 64),
            ar_v2: normalize_optional_text(track.ar_v2.as_deref(), 64),
            eac_crc: normalize_optional_text(track.eac_crc.as_deref(), 64),
            copy_ok: track.copy_ok,
        })
        .collect()
}

fn normalize_warnings(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .take(MAX_WARNINGS)
        .map(|warning| truncate_chars(warning.trim(), 1000))
        .filter(|warning| !warning.is_empty())
        .collect()
}

fn normalize_tags(tags: &[String]) -> Result<Vec<String>, String> {
    let mut normalized: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() {
            continue;
        }
        if char_count(tag) > MAX_TAG_CHARS {
            return Err(format!(
                "[ARCHIVE_INVALID] 单个标签最多 {MAX_TAG_CHARS} 个字符（收到 {tag:?}）"
            ));
        }
        if normalized.iter().any(|existing| existing == tag) {
            continue;
        }
        normalized.push(tag.to_string());
    }
    if normalized.len() > MAX_TAGS {
        return Err(format!(
            "[ARCHIVE_INVALID] 标签最多 {MAX_TAGS} 个（收到 {}）",
            normalized.len()
        ));
    }
    Ok(normalized)
}

fn build_manifest(
    input: &ArchiveRecordInput,
    discovered: Option<&DiscoveredManifest>,
) -> Option<ArchiveManifest> {
    let mut path = normalize_optional_text(input.manifest_path.as_deref(), 2048);
    let skipped_reason = normalize_optional_text(input.manifest_skipped_reason.as_deref(), 500);
    let error = normalize_optional_text(input.manifest_error.as_deref(), 500);
    let mut files = input.manifest_files.unwrap_or(0);
    // 结果 DTO 没给清单路径时，用只读扫到的同目录/产物目录 `SHA256SUMS.txt` 补展示信息。
    if path.is_none() {
        if let Some(discovered) = discovered {
            path = Some(discovered.path.clone());
            if files == 0 {
                files = discovered.files;
            }
        }
    }
    if path.is_none() && skipped_reason.is_none() && error.is_none() && files == 0 {
        return None;
    }
    Some(ArchiveManifest {
        path,
        files,
        skipped_reason,
        error,
    })
}

/// 产物大小补全：只读 `stat`（不读媒体内容、不计算哈希）。
///
/// - 结果 DTO 已给出正数 `sizeBytes` 时直接信任（避免重复递归扫描）；
/// - 普通文件取 `metadata.len()`；目录做有界递归汇总（深度/条目数/时间预算）；
/// - 符号链接不跟随；不存在/权限/瞬时 IO 错误跳过并记 warning，不让档案写入失败。
fn fill_output_sizes(outputs: &mut [ArchiveOutput]) -> Vec<String> {
    // 整个 capture 共用一份总时间预算：多个大目录不会把 `archive_record` 无限拖长。
    let deadline = Instant::now().checked_add(SIZE_WALK_BUDGET);
    let mut warnings: Vec<String> = Vec::new();
    for (index, output) in outputs.iter_mut().enumerate() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            push_size_warning(
                &mut warnings,
                format!(
                    "[ARCHIVE_SIZE_PARTIAL] 产物大小统计超过 {} 秒总预算，其余 {} 个产物未统计",
                    SIZE_WALK_BUDGET.as_secs(),
                    outputs.len() - index
                ),
            );
            break;
        }
        if output.size_bytes.is_some_and(|value| value > 0) {
            continue;
        }
        let raw = output.path.trim();
        if raw.is_empty() {
            continue;
        }
        let path = Path::new(raw);
        if !path.is_absolute() {
            push_size_warning(
                &mut warnings,
                format!("[ARCHIVE_SIZE_SKIPPED] 产物路径不是绝对路径，未统计大小：{raw}"),
            );
            continue;
        }
        match stat_output_size(path) {
            Ok(size) => {
                output.size_bytes = Some(size.bytes);
                for warning in size.warnings {
                    push_size_warning(&mut warnings, warning);
                }
            }
            Err(warning) => {
                // 明确写 0 但路径不可读时不要伪装成「已知 0 字节」。
                output.size_bytes = None;
                push_size_warning(&mut warnings, warning);
            }
        }
    }
    warnings
}

/// 单次 stat/目录递归结果。
struct OutputSize {
    bytes: u64,
    warnings: Vec<String>,
}

/// 只读读取单个产物大小（符号链接不跟随）。
fn stat_output_size(path: &Path) -> Result<OutputSize, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        format!(
            "[ARCHIVE_SIZE_UNKNOWN] 无法读取产物大小（{}）：{error}",
            path.display()
        )
    })?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(format!(
            "[ARCHIVE_SIZE_SKIPPED] 产物是符号链接，不跟随统计大小：{}",
            path.display()
        ));
    }
    if file_type.is_file() {
        return Ok(OutputSize {
            bytes: metadata.len(),
            warnings: Vec::new(),
        });
    }
    if file_type.is_dir() {
        return Ok(directory_size(path));
    }
    Err(format!(
        "[ARCHIVE_SIZE_SKIPPED] 产物既不是普通文件也不是目录，未统计大小：{}",
        path.display()
    ))
}

/// 目录产物递归汇总（生产上限：深度/条目数/时间预算见 `MAX_SIZE_WALK_*`/`SIZE_WALK_BUDGET`）。
fn directory_size(root: &Path) -> OutputSize {
    directory_size_with_limits(
        root,
        MAX_SIZE_WALK_ENTRIES,
        MAX_SIZE_WALK_DEPTH,
        SIZE_WALK_BUDGET,
    )
}

/// 目录产物递归汇总（限制可注入，便于测试超限路径）。
///
/// 不跟随符号链接；单个目录/条目读取失败只跳过并 warning；达到任一上限时返回已统计部分
/// 并追加 `[ARCHIVE_SIZE_PARTIAL]` 说明（`sizeBytes` 是部分值，不是伪造值）。
fn directory_size_with_limits(
    root: &Path,
    max_entries: usize,
    max_depth: usize,
    budget: Duration,
) -> OutputSize {
    let deadline = Instant::now().checked_add(budget);
    let mut bytes: u64 = 0;
    let mut warnings: Vec<String> = Vec::new();
    let mut scanned: usize = 0;
    let mut truncated = false;
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            truncated = true;
            break;
        }
        let read = match fs::read_dir(&dir) {
            Ok(read) => read,
            Err(error) => {
                push_size_warning(
                    &mut warnings,
                    format!(
                        "[ARCHIVE_SIZE_SKIPPED] 无法读取产物子目录（{}）：{error}",
                        dir.display()
                    ),
                );
                continue;
            }
        };
        for entry in read {
            if truncated {
                break;
            }
            if scanned >= max_entries || deadline.is_some_and(|deadline| Instant::now() >= deadline)
            {
                truncated = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    push_size_warning(
                        &mut warnings,
                        format!(
                            "[ARCHIVE_SIZE_SKIPPED] 读取产物目录项失败（{}）：{error}",
                            dir.display()
                        ),
                    );
                    continue;
                }
            };
            scanned += 1;
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    push_size_warning(
                        &mut warnings,
                        format!(
                            "[ARCHIVE_SIZE_SKIPPED] 无法读取产物条目（{}）：{error}",
                            path.display()
                        ),
                    );
                    continue;
                }
            };
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                push_size_warning(
                    &mut warnings,
                    format!(
                        "[ARCHIVE_SIZE_SKIPPED] 产物目录中的符号链接不跟随：{}",
                        path.display()
                    ),
                );
            } else if file_type.is_file() {
                bytes = bytes.saturating_add(metadata.len());
            } else if file_type.is_dir() {
                if depth + 1 > max_depth {
                    push_size_warning(
                        &mut warnings,
                        format!(
                            "[ARCHIVE_SIZE_SKIPPED] 产物目录超过 {max_depth} 层，未继续统计：{}",
                            path.display()
                        ),
                    );
                } else {
                    stack.push((path, depth + 1));
                }
            }
        }
    }
    if truncated {
        push_size_warning(
            &mut warnings,
            format!(
                "[ARCHIVE_SIZE_PARTIAL] 产物目录大小统计达到上限（{max_entries} 条目 / {max_depth} 层 / {} 秒），sizeBytes 为已统计部分：{}",
                budget.as_secs(),
                root.display()
            ),
        );
    }
    OutputSize { bytes, warnings }
}

fn push_size_warning(warnings: &mut Vec<String>, message: String) {
    if warnings.len() < MAX_SIZE_WARNINGS {
        warnings.push(message);
    } else if warnings.len() == MAX_SIZE_WARNINGS {
        warnings.push("…（更多产物大小统计警告已省略）".to_string());
    }
}

/// 收集现有哈希：优先解析显式 `SHA256SUMS.txt` 路径（文本清单，≤512 KiB），再尝试只读发现
/// 产物目录内/同目录/输出目录的 `SHA256SUMS.txt`，最后才用结果 DTO 自带的产物 SHA-256。
/// 两者都没有 → 空 + `hashStatus=unavailable`（不伪造、不现场重算大文件）。
///
/// 自动发现规则：
/// - 目录产物（BDMV/整盘备份目录）里的清单 → 全量条目都属于该产物；
/// - 文件产物同目录清单 / 输出目录清单 → 只取文件名匹配本 capture 产物文件名的条目；
/// - 清单不存在不产生 warning；存在但不可读/超限/非 UTF-8 才 warning（不阻塞记录）。
fn collect_artifact_hashes(
    outputs: &[ArchiveOutput],
    manifest_path: Option<&str>,
    output_dir: Option<&str>,
) -> HashCollection {
    let mut hashes: Vec<ArchiveArtifactHash> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut from_manifest = false;
    let mut discovered_manifest: Option<DiscoveredManifest> = None;
    let mut examined: Vec<PathBuf> = Vec::new();

    if let Some(manifest_path) = manifest_path
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let path = PathBuf::from(manifest_path);
        if path.is_absolute() {
            examined.push(path.clone());
        }
        match parse_manifest_hashes(&path) {
            Ok(entries) => {
                from_manifest = true;
                extend_unique_hashes(&mut hashes, entries);
            }
            Err(error) => warnings.push(format!("SHA256SUMS.txt 未解析：{error}")),
        }
    }

    for (candidate, scope) in discover_manifest_candidates(outputs, output_dir) {
        if examined.iter().any(|existing| existing == &candidate) {
            continue;
        }
        examined.push(candidate.clone());
        // 清单不存在是常态（MakeMKV backup 默认不生成），不产生 warning。
        if !candidate.is_file() {
            continue;
        }
        match parse_manifest_hashes(&candidate) {
            Ok(entries) => {
                let selected = select_discovered_manifest_entries(&entries, &scope);
                if selected.is_empty() {
                    continue;
                }
                from_manifest = true;
                let files = selected.len() as u32;
                extend_unique_hashes(&mut hashes, selected);
                if discovered_manifest.is_none() {
                    discovered_manifest = Some(DiscoveredManifest {
                        path: candidate.display().to_string(),
                        files,
                    });
                }
            }
            Err(error) => warnings.push(format!(
                "发现 SHA256SUMS.txt 但未解析（{}）：{error}",
                candidate.display()
            )),
        }
    }

    for output in outputs {
        if let Some(sha256) = &output.sha256 {
            if !hashes.iter().any(|existing| {
                existing.file_name == output.file_name && existing.sha256 == *sha256
            }) {
                if hashes.len() >= MAX_HASH_ENTRIES {
                    break;
                }
                hashes.push(ArchiveArtifactHash {
                    file_name: output.file_name.clone(),
                    sha256: sha256.clone(),
                });
            }
        }
    }
    HashCollection {
        hashes,
        warnings,
        from_manifest,
        discovered_manifest,
    }
}

/// 哈希收集结果（清单来源/自动发现清单信息一并返回，供 capture 落库）。
struct HashCollection {
    hashes: Vec<ArchiveArtifactHash>,
    warnings: Vec<String>,
    from_manifest: bool,
    discovered_manifest: Option<DiscoveredManifest>,
}

/// 自动发现的清单（回填 `capture.manifest` 展示字段）。
struct DiscoveredManifest {
    path: String,
    files: u32,
}

/// 自动发现清单条目的使用范围。
enum ManifestScope {
    /// 整个清单都属于该目录产物。
    DirectoryOutput,
    /// 只取文件名匹配这些产物的清单条目（同目录/输出目录中的文件产物）。
    FileOutputs(Vec<String>),
}

fn discover_manifest_candidates(
    outputs: &[ArchiveOutput],
    output_dir: Option<&str>,
) -> Vec<(PathBuf, ManifestScope)> {
    let mut candidates: Vec<(PathBuf, ManifestScope)> = Vec::new();
    for output in outputs {
        let raw = output.path.trim();
        let path = Path::new(raw);
        if raw.is_empty() || !path.is_absolute() {
            continue;
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            push_manifest_candidate(
                &mut candidates,
                path.join(MANIFEST_FILE_NAME),
                ManifestScope::DirectoryOutput,
            );
        } else if file_type.is_file() {
            if let Some(parent) = path.parent() {
                push_manifest_candidate(
                    &mut candidates,
                    parent.join(MANIFEST_FILE_NAME),
                    ManifestScope::FileOutputs(vec![output_file_name(output)]),
                );
            }
        }
    }
    let Some(output_dir) = output_dir
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .filter(|path| path.is_absolute())
    else {
        return candidates;
    };
    let has_directory_output = outputs.iter().any(is_directory_output);
    let scope = if has_directory_output {
        // 目录备份的输出目录清单通常覆盖整个备份树；全量采用（仍受 MAX_HASH_ENTRIES 上限）。
        ManifestScope::DirectoryOutput
    } else {
        ManifestScope::FileOutputs(outputs.iter().map(output_file_name).collect())
    };
    push_manifest_candidate(&mut candidates, output_dir.join(MANIFEST_FILE_NAME), scope);
    candidates
}

fn push_manifest_candidate(
    candidates: &mut Vec<(PathBuf, ManifestScope)>,
    path: PathBuf,
    scope: ManifestScope,
) {
    if let Some((_existing_path, existing_scope)) = candidates
        .iter_mut()
        .find(|(existing, _)| *existing == path)
    {
        match scope {
            // 目录产物权重大于文件名过滤：已按全量采用就不再退化。
            ManifestScope::DirectoryOutput => *existing_scope = ManifestScope::DirectoryOutput,
            ManifestScope::FileOutputs(more) => {
                if let ManifestScope::FileOutputs(names) = existing_scope {
                    for name in more {
                        if !names.iter().any(|existing| names_match(existing, &name)) {
                            names.push(name);
                        }
                    }
                }
            }
        }
        return;
    }
    candidates.push((path, scope));
}

fn select_discovered_manifest_entries(
    entries: &[ArchiveArtifactHash],
    scope: &ManifestScope,
) -> Vec<ArchiveArtifactHash> {
    match scope {
        ManifestScope::DirectoryOutput => entries.to_vec(),
        ManifestScope::FileOutputs(names) => entries
            .iter()
            .filter(|entry| {
                let base = manifest_base_name(&entry.file_name);
                names.iter().any(|name| names_match(base, name))
            })
            .cloned()
            .collect(),
    }
}

fn extend_unique_hashes(target: &mut Vec<ArchiveArtifactHash>, entries: Vec<ArchiveArtifactHash>) {
    for entry in entries {
        if target.len() >= MAX_HASH_ENTRIES {
            break;
        }
        if target.iter().any(|existing| {
            existing.file_name == entry.file_name && existing.sha256 == entry.sha256
        }) {
            continue;
        }
        target.push(entry);
    }
}

fn output_file_name(output: &ArchiveOutput) -> String {
    let trimmed = output.file_name.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    Path::new(&output.path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_string()
}

fn is_directory_output(output: &ArchiveOutput) -> bool {
    let path = Path::new(output.path.trim());
    if !path.is_absolute() {
        return false;
    }
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false)
}

fn manifest_base_name(name: &str) -> &str {
    name.rsplit(|ch| ch == '/' || ch == '\\')
        .next()
        .unwrap_or(name)
}

fn names_match(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn parse_manifest_hashes(path: &Path) -> Result<Vec<ArchiveArtifactHash>, String> {
    if !path.is_absolute() {
        return Err("清单路径必须是绝对路径".to_string());
    }
    let metadata = fs::metadata(path).map_err(|error| format!("无法读取清单：{error}"))?;
    if !metadata.is_file() {
        return Err("清单不是普通文件".to_string());
    }
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err(format!("清单超过 {} KiB 上限", MAX_MANIFEST_BYTES / 1024));
    }
    let text = fs::read_to_string(path).map_err(|error| format!("清单不是有效 UTF-8：{error}"))?;
    let mut entries = Vec::new();
    for line in text.lines() {
        if entries.len() >= MAX_HASH_ENTRIES {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let hash = hash.trim();
        if hash.len() != 64 || !hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
            continue;
        }
        let name = name.trim().trim_start_matches('*').trim();
        if name.is_empty() {
            continue;
        }
        entries.push(ArchiveArtifactHash {
            file_name: truncate_chars(name, 500),
            sha256: hash.to_ascii_lowercase(),
        });
    }
    Ok(entries)
}

// ─────────────────────────────────────────────────────────────────────────────
// 封面/哈希/路径/时间辅助
// ─────────────────────────────────────────────────────────────────────────────

/// 封面发现：固定优先级文件名（小写；文件系统实际大小写不敏感，按小写匹配）。
const COVER_PRIORITY_NAMES: [&str; 4] = ["poster.jpg", "poster.png", "folder.jpg", "cover.jpg"];

/// 产物目录自动发现封面的结果（只读扫描；不复制/不改文件）。
#[derive(Debug, Default)]
struct CoverDiscovery {
    /// 第一个通过校验的海报绝对路径。
    path: Option<PathBuf>,
    /// 被跳过的候选（坏图/超大/非普通文件/符号链接等）。
    warnings: Vec<String>,
}

/// 只读发现产物目录顶层的刮削海报（不复制、不修改任何文件）。
///
/// 优先级：`poster.jpg` → `poster.png` → `folder.jpg` → `cover.jpg` → 顶层任一 `.mkv`
/// 的 `<stem>-poster.jpg/png` → `<目录名>-poster.jpg/png` → 其余 `*.jpg/png`（按文件名
/// 排序，排除 fanart/backdrop/logo 等非海报图）。
///
/// 只扫 `dir` 顶层（不递归），候选必须是绝对路径下的普通文件、非空、≤8 MiB，且文件头
/// 是 JPEG/PNG/WebP 魔数；符号链接一律不跟随/不采用。目录不存在/不是目录返回 `None`。
#[cfg_attr(not(test), allow(dead_code))]
pub fn find_cover_in_output_dir(dir: &Path) -> Option<PathBuf> {
    discover_cover_in_output_dir(dir).path
}

/// 待搜索的产物目录：`outputDir` 优先，其次每个产物的父目录（路径本身是目录则用它）。
/// 只接受绝对路径；去重保序；最多 [`MAX_COVER_SEARCH_DIRS`] 个。
fn cover_search_dirs(output_dir: Option<&str>, outputs: &[ArchiveOutput]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = output_dir.map(str::trim).filter(|value| !value.is_empty()) {
        push_cover_search_dir(&mut dirs, PathBuf::from(dir));
    }
    for output in outputs {
        if dirs.len() >= MAX_COVER_SEARCH_DIRS {
            break;
        }
        let path = Path::new(output.path.trim());
        if !path.is_absolute() {
            continue;
        }
        let dir = if path.is_dir() {
            path.to_path_buf()
        } else if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            parent.to_path_buf()
        } else {
            continue;
        };
        push_cover_search_dir(&mut dirs, dir);
    }
    dirs
}

fn push_cover_search_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if dirs.len() >= MAX_COVER_SEARCH_DIRS || !dir.is_absolute() {
        return;
    }
    if !dirs.iter().any(|existing| existing == &dir) {
        dirs.push(dir);
    }
}

/// 档案的产物目录（最近 capture 优先；旧 capture 仅作补充，全部去重后有界）。
fn cover_search_dirs_for_captures(captures: &[ArchiveCapture]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for capture in captures.iter().rev() {
        for dir in cover_search_dirs(capture.output_dir.as_deref(), &capture.outputs) {
            push_cover_search_dir(&mut dirs, dir);
            if dirs.len() >= MAX_COVER_SEARCH_DIRS {
                return dirs;
            }
        }
    }
    dirs
}

fn discover_cover_in_output_dir(dir: &Path) -> CoverDiscovery {
    let mut discovery = CoverDiscovery::default();
    if !dir.is_absolute() {
        push_cover_discovery_warning(
            &mut discovery,
            format!(
                "[ARCHIVE_COVER_DISCOVERY] 产物目录不是绝对路径，已跳过：{}",
                dir.display()
            ),
        );
        return discovery;
    }
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        // 产物目录不存在/不可读很常见（已删除/网络盘离线）：静默返回，不阻断档案写入。
        Err(_) => return discovery,
    };
    if metadata.file_type().is_symlink() {
        push_cover_discovery_warning(
            &mut discovery,
            format!(
                "[ARCHIVE_COVER_DISCOVERY] 产物目录是符号链接，不跟随：{}",
                dir.display()
            ),
        );
        return discovery;
    }
    if !metadata.is_dir() {
        push_cover_discovery_warning(
            &mut discovery,
            format!(
                "[ARCHIVE_COVER_DISCOVERY] 产物路径不是目录，已跳过：{}",
                dir.display()
            ),
        );
        return discovery;
    }
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) => {
            push_cover_discovery_warning(
                &mut discovery,
                format!(
                    "[ARCHIVE_COVER_DISCOVERY] 无法读取产物目录（{}）：{error}",
                    dir.display()
                ),
            );
            return discovery;
        }
    };

    // 只收集顶层普通文件（小写文件名 → 实际路径）；符号链接/目录不参与（仅对命名像封面的
    // 非普通文件给出提示，避免普通子目录刷屏）。
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (count, entry) in read.enumerate() {
        if count >= MAX_COVER_SCAN_ENTRIES {
            push_cover_discovery_warning(
                &mut discovery,
                format!(
                    "[ARCHIVE_COVER_DISCOVERY] 产物目录条目超过 {MAX_COVER_SCAN_ENTRIES} 个，只扫描前部"
                ),
            );
            break;
        }
        let Ok(entry) = entry else { continue };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        if file_type.is_symlink() {
            if is_known_cover_file_name(&lower) {
                push_cover_discovery_warning(
                    &mut discovery,
                    format!("[ARCHIVE_COVER_DISCOVERY] 跳过符号链接候选（{name}）：不跟随符号链接"),
                );
            }
            continue;
        }
        if !file_type.is_file() {
            if is_known_cover_file_name(&lower) {
                push_cover_discovery_warning(
                    &mut discovery,
                    format!("[ARCHIVE_COVER_DISCOVERY] 跳过非普通文件候选（{name}）"),
                );
            }
            continue;
        }
        files.entry(lower).or_insert_with(|| entry.path());
    }

    // 文件名主干（`.mkv`）：用于 `<stem>-poster.jpg/png`（刮削器对文件目标写这种名字）。
    let mkv_stems: Vec<String> = files
        .keys()
        .filter_map(|name| name.strip_suffix(".mkv").map(str::to_string))
        .collect();
    let dir_stem = dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_ascii_lowercase())
        .filter(|name| !name.is_empty());

    let mut candidates: Vec<PathBuf> = Vec::new();
    let push_candidate = |candidates: &mut Vec<PathBuf>, path: PathBuf| {
        if !candidates.iter().any(|existing| existing == &path) {
            candidates.push(path);
        }
    };
    for name in COVER_PRIORITY_NAMES {
        if let Some(path) = files.get(name) {
            push_candidate(&mut candidates, path.clone());
        }
    }
    for stem in &mkv_stems {
        for suffix in ["-poster.jpg", "-poster.png"] {
            if let Some(path) = files.get(&format!("{stem}{suffix}")) {
                push_candidate(&mut candidates, path.clone());
            }
        }
    }
    if let Some(stem) = dir_stem.as_deref() {
        for suffix in ["-poster.jpg", "-poster.png"] {
            if let Some(path) = files.get(&format!("{stem}{suffix}")) {
                push_candidate(&mut candidates, path.clone());
            }
        }
    }
    // 通用兜底：按文件名排序的 `*.jpg/png` 中最小的合理集合（排除 fanart/backdrop 等）。
    let mut generic = 0usize;
    for (name, path) in &files {
        if generic >= MAX_COVER_GENERIC_CANDIDATES {
            break;
        }
        if candidates.iter().any(|existing| existing == path) {
            continue;
        }
        let Some((_, extension)) = name.rsplit_once('.') else {
            continue;
        };
        if !matches!(extension, "jpg" | "jpeg" | "png") || is_non_poster_image_name(name) {
            continue;
        }
        push_candidate(&mut candidates, path.clone());
        generic += 1;
    }

    for candidate in candidates {
        match validate_cover_candidate(&candidate) {
            Ok(()) => {
                discovery.path = Some(candidate);
                return discovery;
            }
            Err(reason) => {
                let name = candidate
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| candidate.display().to_string());
                push_cover_discovery_warning(
                    &mut discovery,
                    format!("[ARCHIVE_COVER_DISCOVERY] 跳过无效封面候选（{name}）：{reason}"),
                );
            }
        }
    }
    discovery
}

fn push_cover_discovery_warning(discovery: &mut CoverDiscovery, message: String) {
    if discovery.warnings.len() < MAX_COVER_DISCOVERY_WARNINGS {
        discovery.warnings.push(message);
    }
}

/// 命名像固定海报（用于对「目录/符号链接同名候选」给出提示）。
fn is_known_cover_file_name(lower: &str) -> bool {
    COVER_PRIORITY_NAMES.contains(&lower)
        || lower.ends_with("-poster.jpg")
        || lower.ends_with("-poster.png")
}

/// 通用兜底时排除非海报美术图（fanart/backdrop/logo 等；避免抓错图）。
fn is_non_poster_image_name(lower: &str) -> bool {
    const NON_POSTER_TOKENS: [&str; 11] = [
        "fanart",
        "backdrop",
        "background",
        "banner",
        "logo",
        "clearlogo",
        "clearart",
        "landscape",
        "thumb",
        "discart",
        "cdart",
    ];
    let stem = lower
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(lower);
    NON_POSTER_TOKENS.iter().any(|token| {
        stem == *token
            || stem.ends_with(&format!("-{token}"))
            || stem.ends_with(&format!("_{token}"))
            || stem.ends_with(&format!(".{token}"))
            || stem.ends_with(&format!(" {token}"))
    })
}

/// 封面候选只读校验：普通文件/非空/≤8 MiB/图片魔数（不信任扩展名）。
fn validate_cover_candidate(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| format!("无法读取（{error}）"))?;
    if metadata.file_type().is_symlink() {
        return Err("符号链接（不跟随）".to_string());
    }
    if !metadata.is_file() {
        return Err("不是普通文件".to_string());
    }
    if metadata.len() == 0 {
        return Err("文件为空".to_string());
    }
    if metadata.len() > MAX_COVER_BYTES {
        return Err(format!("超过 {} MiB 上限", MAX_COVER_BYTES / (1024 * 1024)));
    }
    let head = read_file_head(path, 12)?;
    if detect_image(&head).is_none() {
        return Err("不是 JPEG/PNG/WebP 图片（按内容检测）".to_string());
    }
    Ok(())
}

fn read_file_head(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut file = fs::File::open(path).map_err(|error| format!("无法读取（{error}）"))?;
    let mut head = vec![0u8; max];
    let read = file
        .read(&mut head)
        .map_err(|error| format!("读取文件头失败（{error}）"))?;
    head.truncate(read);
    Ok(head)
}

fn detect_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(("jpg", "image/jpeg"));
    }
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(("png", "image/png"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("webp", "image/webp"));
    }
    None
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{mime};base64,{encoded}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.iter() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// 只接受 `covers/...` 一类的普通相对路径（拒绝绝对路径/`..`/盘符前缀）。
fn safe_relative_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    if path.is_absolute() {
        return None;
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            _ => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

fn validate_id(id: &str) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() || id.len() > 128 {
        return Err("[ARCHIVE_INVALID_ID] 档案 ID 长度非法".to_string());
    }
    if !id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err("[ARCHIVE_INVALID_ID] 档案 ID 只允许字母/数字/-/_".to_string());
    }
    Ok(())
}

fn default_spine(title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(collapsed.trim(), MAX_SPINE_CHARS)
}

fn char_count(value: &str) -> usize {
    value.chars().count()
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if char_count(value) <= max_chars {
        return value.to_string();
    }
    value.chars().take(max_chars).collect()
}

fn new_id(prefix: &str, now: SystemTime) -> String {
    let iso = system_time_to_iso8601(now);
    let digits: String = iso.chars().filter(|ch| ch.is_ascii_digit()).collect();
    let (date, time) = if digits.len() >= 14 {
        (&digits[0..8], &digits[8..14])
    } else {
        ("00000000", "000000")
    };
    let nanos = now
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u64)
        .unwrap_or(0);
    let seed = nanos ^ (next_seq().wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ std::process::id() as u64;
    format!("{prefix}-{date}-{time}-{:06x}", seed & 0xFF_FFFF)
}

fn timestamp_token(now: SystemTime) -> String {
    let iso = system_time_to_iso8601(now);
    iso.chars()
        .filter(|ch| ch.is_ascii_digit())
        .take(14)
        .collect()
}

/// Local unique suffix (backup dir names; pid + sequence).
fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{sequence}", std::process::id())
}

fn bytes_with_newline(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.push(b'\n');
    bytes
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("archive.json");
    let temp = path.with_file_name(format!("{name}.tmp-{}-{}", std::process::id(), next_seq()));
    let result = (|| -> io::Result<()> {
        fs::write(&temp, bytes)?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

// `#[cfg(test)]` 测试需要的最小 PNG 头等夹具由调用方构造，本文件不生成图片。

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn store(temp: &TempDir) -> ArchiveStore {
        ArchiveStore::new(temp.path().join("archive"))
    }

    /// 最小 JPEG 头（只需通过内容魔数校验；不是可渲染图片）。
    const COVER_JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0];
    /// 最小 PNG 头（同上）。
    const COVER_PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

    fn write_cover_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        fs::create_dir_all(dir).expect("创建产物目录失败");
        let path = dir.join(name);
        fs::write(&path, bytes).expect("写入封面文件失败");
        path
    }

    fn cover_record_input(
        job_id: &str,
        disc_id: &str,
        output_dir: Option<&Path>,
    ) -> ArchiveRecordInput {
        let mut input = record_input(job_id, Some(disc_id));
        input.outputs = match output_dir {
            Some(dir) => vec![ArchiveOutput {
                kind: "mkv".to_string(),
                path: dir.join("title_t00.mkv").display().to_string(),
                file_name: "title_t00.mkv".to_string(),
                size_bytes: Some(8),
                sha256: None,
            }],
            None => Vec::new(),
        };
        input.output_dir = output_dir.map(|dir| dir.display().to_string());
        input.cover_path = None;
        input
    }

    #[cfg(windows)]
    fn try_symlink_file(original: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_file(original, link).is_ok()
    }

    #[cfg(unix)]
    fn try_symlink_file(original: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(original, link).is_ok()
    }

    fn record_input(job_id: &str, disc_id: Option<&str>) -> ArchiveRecordInput {
        ArchiveRecordInput {
            job_id: job_id.to_string(),
            kind: "bd".to_string(),
            mode: "mkv".to_string(),
            status: "success".to_string(),
            title: Some("示例影片".to_string()),
            volume_label: Some("DEMO_DISC".to_string()),
            disc_id: disc_id.map(str::to_string),
            disc_id_source: disc_id.map(|_| "makemkvCinfo32".to_string()),
            match_key: disc_id.map(|id| format!("disc:{id}")),
            is_uhd: Some(false),
            title_count: Some(2),
            size_bytes: Some(25_000_000_000),
            drive: Some("F".to_string()),
            drive_model: Some("BD-RW BDR-211M".to_string()),
            started_at: Some("2026-12-02T07:00:00Z".to_string()),
            finished_at: Some("2026-12-02T07:30:00Z".to_string()),
            elapsed_ms: Some(1_800_000),
            source_kind: Some("disc".to_string()),
            source_path: None,
            output_dir: Some(temp_output_dir().display().to_string()),
            titles: vec![ArchiveTitle {
                title_id: 0,
                name: Some("主影片".to_string()),
                duration_seconds: Some(5400),
                size_bytes: Some(25_000_000_000),
                chapters: Some(12),
                source_mpls: Some(800),
                suspected_fake: false,
            }],
            tracks: Vec::new(),
            cue_path: None,
            outputs: vec![ArchiveOutput {
                kind: "mkv".to_string(),
                path: format!("{}", temp_output_dir().join("title_t00.mkv").display()),
                file_name: "title_t00.mkv".to_string(),
                size_bytes: Some(25_000_000_000),
                sha256: None,
            }],
            manifest_path: None,
            manifest_files: None,
            manifest_skipped_reason: None,
            manifest_error: None,
            warnings: vec![],
            error: None,
            titles_completed: Some(1),
            titles_total: Some(1),
            verification: None,
            cover_path: None,
        }
    }

    fn temp_output_dir() -> PathBuf {
        std::env::temp_dir().join("blushift-archive-demo-output")
    }

    #[test]
    fn atomic_write_failure_cleans_temp_and_keeps_existing_path() {
        let temp = TempDir::new("archive-atomic-failure");
        // 目标同名目录 → rename 覆盖失败；应清理临时文件且不改动既有路径。
        let target = temp.mkdir("target.json");
        let error = write_atomic(&target, b"{}\n").unwrap_err();
        assert!(!error.to_string().is_empty());
        assert!(target.is_dir(), "失败时既有路径必须保留");
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "失败时必须清理临时文件");
    }

    #[test]
    fn schema_v1_record_creates_entry_and_index() {
        let temp = TempDir::new("archive-record");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let outcome = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .expect("record");
        assert!(outcome.created);
        assert!(outcome.added_capture);
        assert!(!outcome.duplicate);
        assert_eq!(outcome.entry.schema_version, ARCHIVE_SCHEMA_VERSION);
        assert!(outcome.entry.id.starts_with("arc-"));
        assert_eq!(outcome.entry.display.title, "示例影片");
        assert!(!outcome.entry.display.spine_edited);
        assert_eq!(outcome.entry.stats.capture_count, 1);
        assert_eq!(outcome.entry.stats.total_bytes, 25_000_000_000);

        assert!(store.entry_path(&outcome.entry.id).unwrap().is_file());
        assert!(store.index_path().is_file());
        let listed = store.list().expect("list");
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].title, "示例影片");
        assert_eq!(listed.entries[0].capture_count, 1);
        assert!(listed.warnings.is_empty());
        // 原子写不留下临时文件。
        let leftovers: Vec<_> = fs::read_dir(store.entries_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn same_job_id_is_idempotent() {
        let temp = TempDir::new("archive-idempotent");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let first = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap();
        let second = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap();
        assert!(!second.created);
        assert!(!second.added_capture);
        assert!(second.duplicate);
        assert_eq!(second.entry.id, first.entry.id);
        assert_eq!(second.entry.captures.len(), 1);
        assert_eq!(store.list().unwrap().entries.len(), 1);
    }

    #[test]
    fn same_disc_merges_capture_without_new_card() {
        let temp = TempDir::new("archive-merge");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let first = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap();
        let mut second_input = record_input("job-2", Some("DISC-1"));
        second_input.mode = "bdmvBackup".to_string();
        second_input.title = Some("被忽略的第二个标题".to_string());
        second_input.status = "partial".to_string();
        let second = store.record(&second_input, now).unwrap();
        assert!(!second.created, "同一 discId 不应新增卡");
        assert!(second.added_capture);
        assert_eq!(second.entry.id, first.entry.id);
        assert_eq!(second.entry.captures.len(), 2);
        assert_eq!(second.entry.display.title, "示例影片", "首次标题保留");
        assert_eq!(second.entry.stats.capture_count, 2);
        assert_eq!(second.entry.stats.last_status.as_deref(), Some("partial"));
        assert_eq!(second.entry.stats.last_mode.as_deref(), Some("bdmvBackup"));
    }

    #[test]
    fn no_strong_key_creates_separate_cards() {
        let temp = TempDir::new("archive-no-key");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        store.record(&record_input("job-1", None), now).unwrap();
        store
            .record(
                &record_input("job-2", None),
                now + std::time::Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(store.list().unwrap().entries.len(), 2, "弱键不自动合并");
    }

    #[test]
    fn update_persists_edits_across_reloads() {
        let temp = TempDir::new("archive-update");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap()
            .entry;
        let patch = ArchiveUpdatePatch {
            title: Some("新标题".to_string()),
            spine_text: Some("新侧脊".to_string()),
            notes: Some("备注内容".to_string()),
            tags: Some(vec![
                "movie".to_string(),
                "电影".to_string(),
                "movie".to_string(),
            ]),
        };
        let updated = store
            .update(&entry.id, &patch, now + std::time::Duration::from_secs(10))
            .unwrap();
        assert_eq!(updated.display.title, "新标题");
        assert_eq!(updated.display.spine_text, "新侧脊");
        assert!(updated.display.spine_edited);
        assert_eq!(updated.display.notes, "备注内容");
        assert_eq!(updated.display.tags, vec!["movie", "电影"]);

        let reloaded = ArchiveStore::new(store.root())
            .get(&entry.id)
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.display.title, "新标题");
        assert_eq!(reloaded.display.spine_text, "新侧脊");
        let listed = store.list().unwrap();
        assert_eq!(listed.entries[0].title, "新标题");
        assert_eq!(listed.entries[0].spine_text, "新侧脊");
    }

    #[test]
    fn update_rejects_too_long_spine_and_empty_title() {
        let temp = TempDir::new("archive-update-invalid");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap()
            .entry;
        let long_spine: String = "侧".repeat(MAX_SPINE_CHARS + 1);
        let error = store
            .update(
                &entry.id,
                &ArchiveUpdatePatch {
                    spine_text: Some(long_spine),
                    ..ArchiveUpdatePatch::default()
                },
                now,
            )
            .unwrap_err();
        assert!(error.contains("ARCHIVE_INVALID"), "{error}");
        let empty_title = store
            .update(
                &entry.id,
                &ArchiveUpdatePatch {
                    title: Some("   ".to_string()),
                    ..ArchiveUpdatePatch::default()
                },
                now,
            )
            .unwrap_err();
        assert!(empty_title.contains("标题不能为空"), "{empty_title}");
    }

    #[test]
    fn cover_import_copies_bytes_and_remove_clears() {
        let temp = TempDir::new("archive-cover");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap()
            .entry;
        // 最小 PNG 头（只需通过内容校验；不是可渲染 PNG，但 cover 导入只校验 magick 头）。
        let source = temp.write(
            "user/poster.png",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0],
        );
        let updated = store
            .set_cover(&entry.id, Some(source.to_str().unwrap()), now)
            .expect("set cover");
        assert_eq!(updated.cover.source, "user");
        assert_eq!(updated.cover.mime.as_deref(), Some("image/png"));
        assert_eq!(updated.cover.bytes, Some(12));
        let cached = updated.cover.cached_file.clone().expect("cached file");
        assert!(cached.starts_with("covers/"));
        let cached_path = store.root().join(&cached);
        assert!(cached_path.is_file());
        let data_url = store.cover_data_url(&updated).expect("data url");
        assert!(data_url.starts_with("data:image/png;base64,"));

        let reloaded = ArchiveStore::new(store.root())
            .get(&entry.id)
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.cover.mime.as_deref(), Some("image/png"));

        let removed = store.set_cover(&entry.id, None, now).expect("remove cover");
        assert_eq!(removed.cover.source, "");
        assert!(!cached_path.exists());
        assert!(store.cover_data_url(&removed).is_none());
    }

    #[test]
    fn cover_import_rejects_non_image_and_relative_path() {
        let temp = TempDir::new("archive-cover-invalid");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap()
            .entry;
        let text = temp.write("user/not-image.jpg", b"hello");
        let error = store
            .set_cover(&entry.id, Some(text.to_str().unwrap()), now)
            .unwrap_err();
        assert!(error.contains("ARCHIVE_COVER_INVALID"), "{error}");
        let error = store
            .set_cover(&entry.id, Some("relative/path.jpg"), now)
            .unwrap_err();
        assert!(error.contains("绝对路径"), "{error}");
        assert_eq!(
            store.get(&entry.id).unwrap().unwrap().cover.source,
            "",
            "失败不应改动现有封面"
        );
    }

    #[test]
    fn find_cover_in_output_dir_prefers_poster_folder_cover() {
        let temp = TempDir::new("archive-discover-priority");
        let out = temp.mkdir("out");
        write_cover_file(&out, "poster.png", COVER_PNG);
        write_cover_file(&out, "folder.jpg", COVER_JPEG);
        write_cover_file(&out, "cover.jpg", COVER_JPEG);
        write_cover_file(&out, "zzz.jpg", COVER_JPEG);
        assert_eq!(
            find_cover_in_output_dir(&out),
            Some(out.join("poster.png")),
            "poster.png 优先于 folder/cover/通用图片"
        );
        write_cover_file(&out, "poster.jpg", COVER_JPEG);
        assert_eq!(
            find_cover_in_output_dir(&out),
            Some(out.join("poster.jpg")),
            "poster.jpg 优先于 poster.png"
        );
        fs::remove_file(out.join("poster.jpg")).unwrap();
        fs::remove_file(out.join("poster.png")).unwrap();
        assert_eq!(find_cover_in_output_dir(&out), Some(out.join("folder.jpg")));
        fs::remove_file(out.join("folder.jpg")).unwrap();
        assert_eq!(find_cover_in_output_dir(&out), Some(out.join("cover.jpg")));
        // 大小写不敏感（Windows 常见：Poster.JPG）。
        fs::remove_file(out.join("cover.jpg")).unwrap();
        write_cover_file(&out, "Poster.JPG", COVER_JPEG);
        assert_eq!(find_cover_in_output_dir(&out), Some(out.join("Poster.JPG")));
    }

    #[test]
    fn find_cover_in_output_dir_uses_media_and_directory_stem() {
        let temp = TempDir::new("archive-discover-stem");
        let out = temp.mkdir("Movie");
        write_cover_file(&out, "Feature.mkv", b"not-a-real-mkv");
        write_cover_file(&out, "Feature-poster.png", COVER_PNG);
        write_cover_file(&out, "aaa.jpg", COVER_JPEG);
        assert_eq!(
            find_cover_in_output_dir(&out),
            Some(out.join("Feature-poster.png")),
            "<mkv stem>-poster 优先于通用图片"
        );

        // 目录目标（刮削器把 `<目录名>-poster` 写在目录内）也能发现。
        let dir = temp.mkdir("MyMovie");
        write_cover_file(&dir, "MyMovie-poster.jpg", COVER_JPEG);
        write_cover_file(&dir, "aaa.jpg", COVER_JPEG);
        assert_eq!(
            find_cover_in_output_dir(&dir),
            Some(dir.join("MyMovie-poster.jpg"))
        );
    }

    #[test]
    fn find_cover_in_output_dir_skips_bad_and_oversized_candidates() {
        let temp = TempDir::new("archive-discover-bad");
        let out = temp.mkdir("out");
        write_cover_file(&out, "poster.jpg", b"not an image");
        write_cover_file(&out, "fallback.png", COVER_PNG);
        assert_eq!(
            find_cover_in_output_dir(&out),
            Some(out.join("fallback.png")),
            "坏图跳过，继续找下一优先级"
        );

        // 超大 poster.png（稀疏文件，无需真的写 8 MiB）→ 跳过并记录警告。
        let big = out.join("poster.png");
        let file = fs::File::create(&big).unwrap();
        file.set_len(MAX_COVER_BYTES + 1).unwrap();
        let discovery = discover_cover_in_output_dir(&out);
        assert_eq!(discovery.path, Some(out.join("fallback.png")));
        assert!(
            discovery
                .warnings
                .iter()
                .any(|warning| warning.contains("超过") && warning.contains("poster.png")),
            "{:?}",
            discovery.warnings
        );

        fs::remove_file(out.join("fallback.png")).unwrap();
        fs::remove_file(out.join("poster.jpg")).unwrap();
        assert_eq!(
            find_cover_in_output_dir(&out),
            None,
            "只有超大候选时应返回 None"
        );
    }

    #[test]
    fn find_cover_in_output_dir_rejects_missing_file_and_relative_paths() {
        let temp = TempDir::new("archive-discover-missing");
        assert_eq!(
            find_cover_in_output_dir(&temp.path().join("nope")),
            None,
            "产物目录不存在时静默返回 None"
        );
        let file = temp.write("not-a-dir.mkv", b"x");
        assert_eq!(find_cover_in_output_dir(&file), None, "传入文件而不是目录");
        assert_eq!(
            find_cover_in_output_dir(Path::new("relative-dir")),
            None,
            "相对路径不参与发现"
        );
    }

    #[test]
    fn find_cover_in_output_dir_does_not_recurse_and_skips_directory_candidate() {
        let temp = TempDir::new("archive-discover-recursion");
        let out = temp.mkdir("out");
        write_cover_file(&out.join("sub"), "poster.jpg", COVER_JPEG);
        assert_eq!(
            find_cover_in_output_dir(&out),
            None,
            "只扫顶层：子目录中的 poster.jpg 不参与"
        );

        // 顶层同名目录（poster.jpg 是目录）→ 跳过，继续 folder.jpg。
        temp.mkdir("out/poster.jpg");
        write_cover_file(&out, "folder.jpg", COVER_JPEG);
        assert_eq!(
            find_cover_in_output_dir(&out),
            Some(out.join("folder.jpg")),
            "目录候选不是普通文件，必须跳过"
        );
    }

    #[test]
    fn find_cover_in_output_dir_generic_fallback_skips_fanart() {
        let temp = TempDir::new("archive-discover-generic");
        let out = temp.mkdir("out");
        write_cover_file(&out, "fanart.jpg", COVER_JPEG);
        write_cover_file(&out, "backdrop.png", COVER_PNG);
        assert_eq!(
            find_cover_in_output_dir(&out),
            None,
            "fanart/backdrop 等非海报图不作为封面"
        );
        write_cover_file(&out, "Movie.jpg", COVER_JPEG);
        assert_eq!(find_cover_in_output_dir(&out), Some(out.join("Movie.jpg")));
    }

    #[test]
    fn find_cover_in_output_dir_does_not_follow_symlinks() {
        let temp = TempDir::new("archive-discover-symlink");
        let out = temp.mkdir("out");
        let target = temp.write("elsewhere/poster.jpg", COVER_JPEG);
        let link = out.join("poster.jpg");
        if !try_symlink_file(&target, &link) {
            // Windows 非开发者模式/无符号链接权限：创建失败时跳过该断言（不影响其它测试）。
            return;
        }
        assert_eq!(find_cover_in_output_dir(&out), None, "符号链接候选不得采用");
        let discovery = discover_cover_in_output_dir(&out);
        assert!(
            discovery
                .warnings
                .iter()
                .any(|warning| warning.contains("符号链接")),
            "{:?}",
            discovery.warnings
        );
    }

    #[test]
    fn record_auto_discovers_cover_from_output_dir() {
        let temp = TempDir::new("archive-auto-cover");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("rips/Movie");
        write_cover_file(&out, "poster.jpg", COVER_JPEG);
        let mut input = cover_record_input("job-auto", "DISC-AUTO", Some(&out));
        input.outputs = vec![ArchiveOutput {
            kind: "mkv".to_string(),
            path: out.join("Feature.mkv").display().to_string(),
            file_name: "Feature.mkv".to_string(),
            size_bytes: Some(8),
            sha256: None,
        }];
        let outcome = store.record(&input, now).unwrap();
        assert_eq!(outcome.entry.cover.source, COVER_SOURCE_OUTPUT_DIR);
        assert_eq!(outcome.entry.cover.mime.as_deref(), Some("image/jpeg"));
        assert_eq!(outcome.entry.cover.bytes, Some(COVER_JPEG.len() as u64));
        assert!(
            outcome
                .entry
                .cover
                .attribution
                .as_deref()
                .unwrap_or_default()
                .contains("产物目录")
        );
        let cached = outcome.entry.cover.cached_file.clone().unwrap();
        assert!(cached.starts_with("covers/"));
        assert!(
            store.root().join(&cached).is_file(),
            "封面必须复制到 covers/"
        );
        assert!(store.cover_data_url(&outcome.entry).is_some());
        assert!(
            outcome
                .warnings
                .iter()
                .all(|warning| !warning.contains("ARCHIVE_COVER")),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn record_auto_discovers_cover_from_file_output_parent() {
        let temp = TempDir::new("archive-auto-cover-file");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("rips/Feature");
        write_cover_file(&out, "Feature-poster.png", COVER_PNG);
        // outputDir 缺省：从文件产物父目录发现 `<stem>-poster.png`。
        let mut input = cover_record_input("job-file", "DISC-FILE", None);
        input.outputs = vec![ArchiveOutput {
            kind: "mkv".to_string(),
            path: out.join("Feature.mkv").display().to_string(),
            file_name: "Feature.mkv".to_string(),
            size_bytes: Some(8),
            sha256: None,
        }];
        let outcome = store.record(&input, now).unwrap();
        assert_eq!(outcome.entry.cover.source, COVER_SOURCE_OUTPUT_DIR);
        assert_eq!(outcome.entry.cover.mime.as_deref(), Some("image/png"));
    }

    #[test]
    fn record_auto_discovery_does_not_overwrite_existing_cover() {
        let temp = TempDir::new("archive-auto-cover-protect");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let user_cover = temp.write("user/cover.png", COVER_PNG);
        let mut first = cover_record_input("job-1", "DISC-PROTECT", None);
        first.cover_path = Some(user_cover.display().to_string());
        let first = store.record(&first, now).unwrap();
        let cover_sha = first.entry.cover.sha256.clone().unwrap();
        assert_eq!(first.entry.cover.source, COVER_SOURCE_USER);

        let out = temp.mkdir("out");
        write_cover_file(&out, "poster.jpg", COVER_JPEG);
        let second = store
            .record(
                &cover_record_input("job-2", "DISC-PROTECT", Some(&out)),
                now,
            )
            .unwrap();
        assert_eq!(second.entry.id, first.entry.id, "同盘归并 capture");
        assert_eq!(
            second.entry.cover.source, COVER_SOURCE_USER,
            "已有用户封面不得被自动发现覆盖"
        );
        assert_eq!(
            second.entry.cover.sha256.as_deref(),
            Some(cover_sha.as_str())
        );
        assert_eq!(second.entry.cover.mime.as_deref(), Some("image/png"));
    }

    #[test]
    fn record_explicit_cover_path_wins_over_auto_discovery() {
        let temp = TempDir::new("archive-historical-cover");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        write_cover_file(&out, "poster.jpg", COVER_JPEG);
        let explicit = temp.write("user/explicit.png", COVER_PNG);
        let mut input = cover_record_input("job-explicit", "DISC-EXPLICIT", Some(&out));
        input.cover_path = Some(explicit.display().to_string());
        let outcome = store.record(&input, now).unwrap();
        assert_eq!(outcome.entry.cover.source, COVER_SOURCE_USER);
        assert_eq!(outcome.entry.cover.mime.as_deref(), Some("image/png"));
    }

    #[test]
    fn record_auto_discovery_bad_poster_only_warns() {
        let temp = TempDir::new("archive-auto-cover-bad");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        write_cover_file(&out, "poster.jpg", b"broken-image");
        let outcome = store
            .record(&cover_record_input("job-bad", "DISC-BAD", Some(&out)), now)
            .unwrap();
        assert!(outcome.added_capture, "自动发现失败不得阻断落库");
        assert!(outcome.entry.cover.cached_file.is_none());
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("ARCHIVE_COVER_DISCOVERY")),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn refresh_cover_imports_discovered_poster_and_is_idempotent() {
        let temp = TempDir::new("archive-refresh-cover");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        let recorded = store
            .record(
                &cover_record_input("job-refresh", "DISC-REFRESH", Some(&out)),
                now,
            )
            .unwrap();
        assert!(recorded.entry.cover.cached_file.is_none());
        write_cover_file(&out, "poster.jpg", COVER_JPEG);

        let refreshed = store.refresh_cover(&recorded.entry.id, false, now).unwrap();
        assert!(refreshed.updated);
        assert!(refreshed.error.is_none());
        assert_eq!(refreshed.entry.cover.source, COVER_SOURCE_OUTPUT_DIR);
        assert_eq!(
            refreshed.source_path.as_deref(),
            Some(out.join("poster.jpg").to_str().unwrap())
        );
        assert_eq!(refreshed.searched_dirs.len(), 1);
        let cover_sha = refreshed.entry.cover.sha256.clone().unwrap();
        assert!(
            store
                .root()
                .join(refreshed.cached_file.clone().unwrap())
                .is_file()
        );
        assert!(store.cover_data_url(&refreshed.entry).is_some());

        let again = store.refresh_cover(&recorded.entry.id, false, now).unwrap();
        assert!(!again.updated, "同一海报再次刷新不应重复写入");
        assert!(again.error.is_none());
        assert_eq!(
            again.entry.cover.sha256.as_deref(),
            Some(cover_sha.as_str())
        );
        assert!(
            again
                .warnings
                .iter()
                .any(|warning| warning.contains("ARCHIVE_COVER_UNCHANGED")),
            "{:?}",
            again.warnings
        );
    }

    #[test]
    fn refresh_cover_replaces_auto_cover_and_removes_old_cache() {
        let temp = TempDir::new("archive-refresh-replace");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        let recorded = store
            .record(
                &cover_record_input("job-replace", "DISC-REPLACE", Some(&out)),
                now,
            )
            .unwrap();
        write_cover_file(&out, "poster.jpg", COVER_JPEG);
        let first = store.refresh_cover(&recorded.entry.id, false, now).unwrap();
        assert!(first.updated);
        let first_file = first.cached_file.clone().unwrap();

        // 刮削器更新海报（内容变化）→ 强制刷新应替换缓存并清理旧文件。
        write_cover_file(&out, "poster.jpg", COVER_PNG);
        let second = store.refresh_cover(&recorded.entry.id, true, now).unwrap();
        assert!(second.updated);
        assert_eq!(second.entry.cover.mime.as_deref(), Some("image/png"));
        assert_ne!(second.cached_file.as_deref(), Some(first_file.as_str()));
        assert!(
            !store.root().join(&first_file).exists(),
            "旧封面缓存应被清理"
        );
        let cover_files = fs::read_dir(store.covers_dir())
            .unwrap()
            .filter_map(Result::ok)
            .count();
        assert_eq!(cover_files, 1);
    }

    #[test]
    fn refresh_cover_protects_user_cover_unless_forced() {
        let temp = TempDir::new("archive-refresh-protect");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let out = temp.mkdir("out");
        let recorded = store
            .record(
                &cover_record_input("job-protect", "DISC-PROTECT", Some(&out)),
                now,
            )
            .unwrap();
        let user_cover = temp.write("user/cover.png", COVER_PNG);
        let with_user = store
            .set_cover(&recorded.entry.id, Some(user_cover.to_str().unwrap()), now)
            .unwrap();
        let user_sha = with_user.cover.sha256.clone().unwrap();
        write_cover_file(&out, "poster.jpg", COVER_JPEG);

        let blocked = store.refresh_cover(&recorded.entry.id, false, now).unwrap();
        assert!(!blocked.updated);
        assert!(
            blocked
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("ARCHIVE_COVER_PROTECTED"),
            "{:?}",
            blocked.error
        );
        assert_eq!(blocked.entry.cover.source, COVER_SOURCE_USER);
        assert_eq!(
            blocked.entry.cover.sha256.as_deref(),
            Some(user_sha.as_str())
        );

        let forced = store.refresh_cover(&recorded.entry.id, true, now).unwrap();
        assert!(forced.updated, "force=true 应允许替换用户封面");
        assert_eq!(forced.entry.cover.source, COVER_SOURCE_OUTPUT_DIR);
        assert_eq!(forced.entry.cover.mime.as_deref(), Some("image/jpeg"));
    }

    #[test]
    fn refresh_cover_without_output_dirs_reports_not_found() {
        let temp = TempDir::new("archive-refresh-no-dirs");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let input = cover_record_input("job-no-dirs", "DISC-NO-DIRS", None);
        let recorded = store.record(&input, now).unwrap();
        let outcome = store.refresh_cover(&recorded.entry.id, false, now).unwrap();
        assert!(!outcome.updated);
        assert!(outcome.searched_dirs.is_empty());
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("ARCHIVE_COVER_NOT_FOUND"),
            "{:?}",
            outcome.error
        );
        let error = store
            .refresh_cover("arc-does-not-exist", false, now)
            .unwrap_err();
        assert!(error.contains("ARCHIVE_NOT_FOUND"), "{error}");
    }

    #[test]
    fn delete_removes_record_but_keeps_artifacts() {
        let temp = TempDir::new("archive-delete");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let artifact = temp.write("output/title_t00.mkv", b"video-bytes");
        let mut input = record_input("job-1", Some("DISC-1"));
        input.output_dir = Some(temp.path().join("output").display().to_string());
        input.outputs = vec![ArchiveOutput {
            kind: "mkv".to_string(),
            path: artifact.display().to_string(),
            file_name: "title_t00.mkv".to_string(),
            size_bytes: Some(11),
            sha256: None,
        }];
        let entry = store.record(&input, now).unwrap().entry;
        let outcome = store.delete(&entry.id, now).expect("delete");
        assert!(outcome.deleted);
        assert_eq!(outcome.title, "示例影片");
        assert!(
            outcome
                .outputs_preserved
                .iter()
                .any(|path| path.contains("output"))
        );
        assert!(artifact.is_file(), "删除记录不得删除抓取产物");
        assert!(store.get(&entry.id).unwrap().is_none());
        assert!(store.list().unwrap().entries.is_empty());
        // 删除前有备份（可追溯），且索引仍可正常读取。
        let backups = fs::read_dir(store.backups_dir()).unwrap().count();
        assert!(backups > 0, "删除记录应留下备份");
        assert!(store.index_path().is_file());
    }

    #[test]
    fn corrupt_index_is_backed_up_and_rebuilt_from_entries() {
        let temp = TempDir::new("archive-index-corrupt");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap()
            .entry;
        fs::write(store.index_path(), b"{ not valid json").unwrap();
        let listed = store.list().expect("list after corrupt index");
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].id, entry.id);
        assert!(
            listed
                .warnings
                .iter()
                .any(|warning| warning.contains("ARCHIVE_INDEX_CORRUPT"))
        );
        let repaired: ArchiveIndex =
            serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(repaired.schema_version, ARCHIVE_SCHEMA_VERSION);
        assert_eq!(repaired.entries.len(), 1);
        // 损坏 index 已备份。
        let mut found = false;
        for dir in fs::read_dir(store.backups_dir())
            .unwrap()
            .filter_map(Result::ok)
        {
            if dir.path().join("index.corrupt.json").is_file() {
                found = true;
            }
        }
        assert!(found, "损坏 index 应备份到 backups/");
    }

    #[test]
    fn missing_index_is_rebuilt_from_entries() {
        let temp = TempDir::new("archive-index-missing");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap()
            .entry;
        fs::remove_file(store.index_path()).unwrap();
        let listed = store.list().expect("list after missing index");
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].id, entry.id);
        assert!(store.index_path().is_file(), "缺失 index 应被重建");
    }

    #[test]
    fn corrupt_entry_is_quarantined_and_other_entries_survive() {
        let temp = TempDir::new("archive-entry-corrupt");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let first = store
            .record(&record_input("job-1", Some("DISC-1")), now)
            .unwrap()
            .entry;
        let second = store
            .record(&record_input("job-2", Some("DISC-2")), now)
            .unwrap()
            .entry;
        fs::write(store.entry_path(&first.id).unwrap(), b"not json").unwrap();
        // 索引缺失/损坏时才会扫描单条记录；这里删掉索引模拟重启后的重建路径。
        fs::remove_file(store.index_path()).unwrap();
        let listed = store.list().expect("list after corrupt entry");
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].id, second.id);
        assert!(
            listed
                .warnings
                .iter()
                .any(|warning| warning.contains("ARCHIVE_ENTRY_CORRUPT"))
        );
        assert!(
            !store.entry_path(&first.id).unwrap().is_file(),
            "损坏条目已隔离"
        );
        assert!(store.get(&first.id).unwrap().is_none());
        let backups = fs::read_dir(store.backups_dir()).unwrap().count();
        assert!(backups > 0);
    }

    #[test]
    fn manifest_hashes_are_parsed_without_hashing_media() {
        let temp = TempDir::new("archive-manifest");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let hash = "a".repeat(64);
        let manifest = temp.write(
            "output/SHA256SUMS.txt",
            format!("{hash}  title_t00.mkv\nnot-a-hash  ignored.mkv\n").as_bytes(),
        );
        let mut input = record_input("job-1", Some("DISC-1"));
        input.manifest_path = Some(manifest.display().to_string());
        input.manifest_files = Some(1);
        let entry = store.record(&input, now).unwrap().entry;
        let capture = &entry.captures[0];
        assert_eq!(capture.hash_status, "manifest");
        assert_eq!(capture.artifact_hashes.len(), 1);
        assert_eq!(capture.artifact_hashes[0].file_name, "title_t00.mkv");
        assert_eq!(capture.artifact_hashes[0].sha256, hash);
        assert_eq!(capture.manifest.as_ref().unwrap().files, 1);
    }

    #[test]
    fn unavailable_hashes_are_marked_not_faked() {
        let temp = TempDir::new("archive-hash-unavailable");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let mut input = record_input("job-1", Some("DISC-1"));
        // 输出路径放在本测试专属临时目录，避免依赖宿主 `%TEMP%` 里可能存在的清单。
        input.outputs[0].path = temp
            .path()
            .join("output")
            .join("title_t00.mkv")
            .display()
            .to_string();
        let entry = store.record(&input, now).unwrap().entry;
        let capture = &entry.captures[0];
        assert_eq!(capture.hash_status, "unavailable");
        assert!(capture.artifact_hashes.is_empty());
    }

    // ─── 产物大小（只读 stat）──────────────────────────────────────────────

    #[test]
    fn file_output_size_is_filled_from_readonly_stat() {
        let temp = TempDir::new("archive-size-file");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let payload = b"fake iso payload";
        let iso = temp.write("backup/DVD_VIDEO_20261202-233840", payload);
        let mut input = record_input("job-1", Some("DISC-1"));
        // 真实 bug 形态：backup DTO 没有 sizeBytes，输入与产物都为空。
        input.size_bytes = None;
        input.output_dir = Some(temp.path().join("backup").display().to_string());
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: iso.display().to_string(),
            file_name: "DVD_VIDEO_20261202-233840".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        let expected = payload.len() as u64;
        assert_eq!(capture.outputs[0].size_bytes, Some(expected));
        assert_eq!(
            outcome.entry.stats.total_bytes, expected,
            "stats 必须重新汇总"
        );
        assert_eq!(
            outcome.entry.disc.size_bytes,
            Some(expected),
            "disc 大小回退到产物汇总"
        );
        assert_eq!(outcome.entry.stats.capture_count, 1);
        let listed = store.list().unwrap();
        assert_eq!(
            listed.entries[0].total_bytes, expected,
            "索引摘要同步真实字节数"
        );
    }

    #[test]
    fn directory_output_size_is_summed_recursively() {
        let temp = TempDir::new("archive-size-dir");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let root = temp.mkdir("backup/BDMV");
        fs::write(root.join("MovieObject.bdmv"), b"movie-object").unwrap();
        fs::create_dir_all(root.join("STREAM")).unwrap();
        fs::write(root.join("STREAM").join("00000.m2ts"), b"stream-payload!").unwrap();
        fs::create_dir_all(root.join("PLAYLIST")).unwrap();
        fs::write(root.join("PLAYLIST").join("00000.mpls"), b"pls").unwrap();
        let expected = (b"movie-object".len() + b"stream-payload!".len() + b"pls".len()) as u64;
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.output_dir = Some(temp.path().join("backup").display().to_string());
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: root.display().to_string(),
            file_name: "BDMV".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        assert_eq!(capture.outputs[0].size_bytes, Some(expected));
        assert_eq!(outcome.entry.stats.total_bytes, expected);
        assert!(
            capture
                .warnings
                .iter()
                .all(|warning| !warning.contains("ARCHIVE_SIZE_PARTIAL")),
            "小目录不应触发部分统计：{:?}",
            capture.warnings
        );
    }

    #[test]
    fn empty_directory_output_is_zero_bytes() {
        let temp = TempDir::new("archive-size-empty-dir");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let root = temp.mkdir("backup/EMPTY");
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: root.display().to_string(),
            file_name: "EMPTY".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store.record(&input, now).expect("record");
        assert_eq!(outcome.entry.captures[0].outputs[0].size_bytes, Some(0));
        assert_eq!(outcome.entry.stats.total_bytes, 0);
    }

    #[test]
    fn empty_file_output_is_zero_bytes() {
        let temp = TempDir::new("archive-size-empty-file");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let file = temp.write("backup/empty.iso", b"");
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: file.display().to_string(),
            file_name: "empty.iso".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        assert_eq!(
            capture.outputs[0].size_bytes,
            Some(0),
            "空文件是已知 0 字节"
        );
        assert_eq!(outcome.entry.stats.total_bytes, 0);
        assert!(
            capture
                .warnings
                .iter()
                .all(|warning| !warning.contains("ARCHIVE_SIZE_UNKNOWN")),
            "{:?}",
            capture.warnings
        );
    }

    #[test]
    fn multiple_outputs_are_summed_and_missing_path_is_skipped() {
        let temp = TempDir::new("archive-size-multi");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let first = temp.write("out/a.mkv", b"12345");
        let second = temp.write("out/b.mkv", b"1234567");
        let missing = temp.path().join("out").join("missing.mkv");
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.output_dir = Some(temp.path().join("out").display().to_string());
        input.outputs = vec![
            ArchiveOutput {
                kind: "mkv".to_string(),
                path: first.display().to_string(),
                file_name: "a.mkv".to_string(),
                size_bytes: None,
                sha256: None,
            },
            ArchiveOutput {
                kind: "mkv".to_string(),
                path: second.display().to_string(),
                file_name: "b.mkv".to_string(),
                size_bytes: None,
                sha256: None,
            },
            ArchiveOutput {
                kind: "mkv".to_string(),
                path: missing.display().to_string(),
                file_name: "missing.mkv".to_string(),
                size_bytes: None,
                sha256: None,
            },
        ];
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        assert_eq!(capture.outputs[0].size_bytes, Some(5));
        assert_eq!(capture.outputs[1].size_bytes, Some(7));
        assert_eq!(capture.outputs[2].size_bytes, None, "缺失路径不伪造大小");
        assert_eq!(
            outcome.entry.stats.total_bytes, 12,
            "缺失产物不阻塞其余产物汇总"
        );
        assert!(
            capture
                .warnings
                .iter()
                .any(|warning| warning.contains("ARCHIVE_SIZE_UNKNOWN")),
            "缺失路径必须留下 warning：{:?}",
            capture.warnings
        );
    }

    #[test]
    fn output_path_below_a_file_is_skipped_with_warning() {
        // 「文件/子路径」必定 stat 失败（错误分支与权限拒绝同路径：跳过 + warning）。
        let temp = TempDir::new("archive-size-bad-path");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let file = temp.write("backup/iso.bin", b"x");
        let invalid = file.join("nested.iso");
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: invalid.display().to_string(),
            file_name: "nested.iso".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store
            .record(&input, now)
            .expect("stat 失败不应阻塞档案写入");
        let capture = &outcome.entry.captures[0];
        assert_eq!(capture.outputs[0].size_bytes, None);
        assert_eq!(outcome.entry.stats.total_bytes, 0);
        assert!(
            capture
                .warnings
                .iter()
                .any(|warning| warning.contains("ARCHIVE_SIZE_UNKNOWN")),
            "{:?}",
            capture.warnings
        );
    }

    #[test]
    fn provided_output_size_is_trusted_without_stat() {
        let temp = TempDir::new("archive-size-provided");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.outputs[0].path = temp
            .path()
            .join("not-created")
            .join("title_t00.mkv")
            .display()
            .to_string();
        input.outputs[0].size_bytes = Some(42);
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        assert_eq!(capture.outputs[0].size_bytes, Some(42));
        assert_eq!(outcome.entry.stats.total_bytes, 42);
        assert!(
            capture
                .warnings
                .iter()
                .all(|warning| !warning.contains("ARCHIVE_SIZE_UNKNOWN")),
            "已提供的大小不应再 stat：{:?}",
            capture.warnings
        );
    }

    #[test]
    fn directory_size_walk_reports_partial_when_entry_budget_hit() {
        let temp = TempDir::new("archive-size-budget");
        let dir = temp.mkdir("many");
        for index in 0..5 {
            fs::write(dir.join(format!("f{index}.bin")), vec![b'x'; 10]).unwrap();
        }
        let result = directory_size_with_limits(&dir, 2, MAX_SIZE_WALK_DEPTH, SIZE_WALK_BUDGET);
        assert_eq!(result.bytes, 20, "达到条目预算后只累加已扫描文件");
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("ARCHIVE_SIZE_PARTIAL")),
            "{:?}",
            result.warnings
        );
    }

    #[test]
    fn directory_size_walk_respects_depth_budget() {
        let temp = TempDir::new("archive-size-depth");
        let root = temp.mkdir("root");
        fs::write(root.join("top.bin"), b"top").unwrap();
        let nested = temp.mkdir("root/nested");
        fs::write(nested.join("deep.bin"), b"deep!").unwrap();
        let result = directory_size_with_limits(&root, MAX_SIZE_WALK_ENTRIES, 0, SIZE_WALK_BUDGET);
        assert_eq!(result.bytes, 3, "超过深度预算的子目录不统计");
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("超过 0 层")),
            "{:?}",
            result.warnings
        );
    }

    // ─── 清单自动发现（复用既有 SHA256SUMS 解析，不现场哈希）────────────────

    #[test]
    fn sibling_manifest_is_discovered_for_file_output() {
        let temp = TempDir::new("archive-manifest-discover-file");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let payload = b"fake iso bytes";
        let iso = temp.write("backup/DVD_VIDEO.iso", payload);
        let iso_hash = "b".repeat(64);
        let other_hash = "c".repeat(64);
        let manifest = temp.write(
            "backup/SHA256SUMS.txt",
            format!("{iso_hash} *DVD_VIDEO.iso\n{other_hash}  other.mkv\n").as_bytes(),
        );
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.manifest_path = None;
        input.output_dir = Some(temp.path().join("backup").display().to_string());
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: iso.display().to_string(),
            file_name: "DVD_VIDEO.iso".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        assert_eq!(capture.outputs[0].size_bytes, Some(payload.len() as u64));
        assert_eq!(outcome.entry.stats.total_bytes, payload.len() as u64);
        assert_eq!(capture.hash_status, "manifest");
        assert_eq!(
            capture.artifact_hashes.len(),
            1,
            "只取与该文件产物匹配的清单条目：{:?}",
            capture.artifact_hashes
        );
        assert_eq!(capture.artifact_hashes[0].file_name, "DVD_VIDEO.iso");
        assert_eq!(capture.artifact_hashes[0].sha256, iso_hash);
        let discovered = capture.manifest.as_ref().expect("发现清单应回填 manifest");
        assert_eq!(
            discovered.path.as_deref(),
            Some(manifest.display().to_string().as_str())
        );
        assert_eq!(discovered.files, 1);
    }

    #[test]
    fn manifest_inside_directory_output_uses_all_entries() {
        let temp = TempDir::new("archive-manifest-discover-dir");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let root = temp.mkdir("backup/BDMV");
        fs::create_dir_all(root.join("STREAM")).unwrap();
        fs::write(root.join("STREAM").join("00000.m2ts"), vec![b's'; 100]).unwrap();
        fs::create_dir_all(root.join("PLAYLIST")).unwrap();
        fs::write(root.join("PLAYLIST").join("00000.mpls"), vec![b'p'; 20]).unwrap();
        let stream_hash = "d".repeat(64);
        let playlist_hash = "e".repeat(64);
        let manifest_text =
            format!("{stream_hash}  STREAM/00000.m2ts\n{playlist_hash}  PLAYLIST/00000.mpls\n");
        let manifest = temp.write("backup/BDMV/SHA256SUMS.txt", manifest_text.as_bytes());
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.manifest_path = None;
        input.output_dir = Some(temp.path().join("backup").display().to_string());
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: root.display().to_string(),
            file_name: "BDMV".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        let expected = 120 + manifest_text.len() as u64;
        assert_eq!(capture.outputs[0].size_bytes, Some(expected));
        assert_eq!(outcome.entry.stats.total_bytes, expected);
        assert_eq!(capture.hash_status, "manifest");
        assert_eq!(capture.artifact_hashes.len(), 2, "目录产物清单全量采用");
        assert_eq!(
            capture.artifact_hashes[0].file_name,
            "STREAM/00000.m2ts".to_string()
        );
        assert_eq!(capture.artifact_hashes[0].sha256, stream_hash);
        assert_eq!(
            capture.manifest.as_ref().unwrap().path.as_deref(),
            Some(manifest.display().to_string().as_str())
        );
    }

    #[test]
    fn manifest_at_output_dir_is_used_for_directory_output() {
        // BD 备份形态：输出目录里的清单覆盖 BDMV 树；顶层条目是目录，清单按全量采用。
        let temp = TempDir::new("archive-manifest-output-dir");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let destination = temp.mkdir("backup");
        let bdmv = destination.join("BDMV");
        fs::create_dir_all(bdmv.join("STREAM")).unwrap();
        fs::write(bdmv.join("STREAM").join("00000.m2ts"), vec![b's'; 64]).unwrap();
        let stream_hash = "f".repeat(64);
        temp.write(
            "backup/SHA256SUMS.txt",
            format!("{stream_hash}  BDMV/STREAM/00000.m2ts\n").as_bytes(),
        );
        let mut input = record_input("job-1", Some("DISC-1"));
        input.size_bytes = None;
        input.manifest_path = None;
        input.output_dir = Some(destination.display().to_string());
        input.outputs = vec![ArchiveOutput {
            kind: "backupEntry".to_string(),
            path: bdmv.display().to_string(),
            file_name: "BDMV".to_string(),
            size_bytes: None,
            sha256: None,
        }];
        let outcome = store.record(&input, now).expect("record");
        let capture = &outcome.entry.captures[0];
        assert_eq!(capture.outputs[0].size_bytes, Some(64));
        assert_eq!(capture.hash_status, "manifest");
        assert_eq!(capture.artifact_hashes.len(), 1);
        assert_eq!(capture.artifact_hashes[0].sha256, stream_hash);
    }

    #[test]
    fn legacy_capture_without_output_sizes_still_deserializes() {
        // 旧记录保持原样（不迁移、不猜测）：没有尺寸仍可读，totalBytes 可显示 0。
        let old = serde_json::json!({
            "schemaVersion": 1,
            "id": "arc-old",
            "createdAt": "2026-12-01T00:00:00Z",
            "updatedAt": "2026-12-01T00:00:00Z",
            "disc": {"kind": "dvd"},
            "display": {"title": "旧备份", "spineText": "旧备份"},
            "cover": {"source": "none"},
            "captures": [{
                "id": "cap-old",
                "jobId": "job-old",
                "mode": "bdmvBackup",
                "status": "success",
                "recordedAt": "2026-12-01T00:00:00Z",
                "outputs": [{
                    "kind": "backupEntry",
                    "path": "D:\\Backup\\DVD_VIDEO",
                    "fileName": "DVD_VIDEO"
                }],
                "artifactHashes": [],
                "hashStatus": "unavailable"
            }],
            "stats": {"captureCount": 1, "totalBytes": 0}
        });
        let entry: ArchiveEntry = serde_json::from_value(old).expect("旧 JSON 必须兼容");
        assert!(entry.captures[0].outputs[0].size_bytes.is_none());
        assert_eq!(entry.stats.total_bytes, 0);
        // 回写后仍是合法 schema v1（只补已知字段，不改旧语义）。
        let json = serde_json::to_value(&entry).expect("序列化");
        assert_eq!(json["schemaVersion"], 1);
        assert_eq!(json["captures"][0]["outputs"][0]["kind"], "backupEntry");
    }

    #[test]
    fn store_falls_back_to_portable_data_dir_without_local_app_data() {
        let temp = TempDir::new("archive-env");
        let mut env = ProbeEnv::for_test(temp.path());
        let store = ArchiveStore::for_env(&env);
        assert_eq!(
            store.root(),
            temp.path().join("local").join("Blushift").join("archive")
        );
        env.local_app_data = None;
        let portable = ArchiveStore::for_env(&env);
        assert_eq!(
            portable.root(),
            temp.path().join("app").join("data").join("archive")
        );
    }

    #[test]
    fn list_sorted_by_last_capture_desc() {
        let temp = TempDir::new("archive-sort");
        let store = store(&temp);
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let mut first = record_input("job-1", Some("DISC-1"));
        first.finished_at = Some("2026-12-01T00:00:00Z".to_string());
        let mut second = record_input("job-2", Some("DISC-2"));
        second.finished_at = Some("2026-12-02T00:00:00Z".to_string());
        let first_entry = store.record(&first, now).unwrap().entry;
        let second_entry = store.record(&second, now).unwrap().entry;
        let listed = store.list().unwrap();
        assert_eq!(listed.entries[0].id, second_entry.id);
        assert_eq!(listed.entries[1].id, first_entry.id);
    }

    #[test]
    fn platform_fields_are_serde_default_and_roundtrip() {
        // 旧 schema v1 JSON（无平台字段）必须可读，且平台字段全部为 None。
        let old = serde_json::json!({
            "schemaVersion": 1,
            "id": "arc-old",
            "createdAt": "2026-12-01T00:00:00Z",
            "updatedAt": "2026-12-01T00:00:00Z",
            "matchKey": "disc:OLD",
            "disc": {"kind": "bluRay", "volumeLabel": "OLD", "discId": "OLD", "isUhd": false},
            "display": {"title": "旧记录", "spineText": "旧记录", "spineEdited": false, "notes": "", "tags": []},
            "cover": {"source": "none"},
            "captures": [],
            "stats": {"captureCount": 0, "totalBytes": 0}
        });
        let mut entry: ArchiveEntry = serde_json::from_value(old).expect("旧 JSON 必须兼容");
        assert!(entry.disc.platform.is_none());
        assert!(entry.disc.platform_title_id.is_none());
        assert!(entry.disc.region.is_none());
        assert!(entry.disc.metadata_status.is_none());
        assert!(entry.disc.encryption.is_none());
        assert!(entry.disc.raw_iso_path.is_none());

        entry.disc.platform = Some("ps3".to_string());
        entry.disc.platform_title_id = Some("BCES-01584".to_string());
        entry.disc.region = Some("EU".to_string());
        entry.disc.metadata_status = Some("partial".to_string());
        entry.disc.encryption = Some("sectorMap".to_string());
        entry.disc.raw_iso_path = Some("D:\\Rips\\PS3\\game.iso".to_string());
        let json = serde_json::to_value(&entry).expect("序列化");
        assert_eq!(json["disc"]["platform"], "ps3");
        assert_eq!(json["disc"]["platformTitleId"], "BCES-01584");
        assert_eq!(json["disc"]["metadataStatus"], "partial");
        assert_eq!(json["disc"]["encryption"], "sectorMap");
        assert_eq!(json["disc"]["rawIsoPath"], "D:\\Rips\\PS3\\game.iso");
        let roundtripped: ArchiveEntry = serde_json::from_value(json).expect("回读");
        assert_eq!(roundtripped.disc, entry.disc);
    }

    #[test]
    fn index_summary_carries_platform_fields_and_stays_backward_compatible() {
        let mut entry = ArchiveEntry {
            id: "arc-platform".to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-01T00:00:00Z".to_string(),
            disc: ArchiveDisc {
                kind: "bluRay".to_string(),
                platform: Some("ps3".to_string()),
                platform_title_id: Some("BCES-01584".to_string()),
                ..ArchiveDisc::default()
            },
            ..ArchiveEntry::default()
        };
        entry.display.title = "PS3 测试".to_string();
        let index = index_from_entries(&[entry], UNIX_EPOCH);
        assert_eq!(index.entries[0].platform.as_deref(), Some("ps3"));
        assert_eq!(
            index.entries[0].platform_title_id.as_deref(),
            Some("BCES-01584")
        );
        // 旧索引 JSON（无平台字段）也必须可读。
        let old_index: ArchiveIndex = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "updatedAt": null,
            "entries": [{"id": "arc-old", "createdAt": "", "updatedAt": "", "kind": "bluRay",
                         "title": "旧", "spineText": "旧", "captureCount": 0, "totalBytes": 0}]
        }))
        .expect("旧索引必须兼容");
        assert!(old_index.entries[0].platform.is_none());
        assert!(old_index.entries[0].platform_title_id.is_none());
    }
}
