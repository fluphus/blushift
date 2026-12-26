//! 章节名 OCR 后端（电影/演唱会单主轨）：**MPLS / MKV 时间戳 + 菜单 OCR + 写入 MKV**。
//!
//! | 命令 | 说明 |
//! |---|---|
//! | `chapter_scan(source, mplsId?)` | 解析 `BDMV/PLAYLIST/<id>.mpls` 的 PlayListMark，返回章节时间（ns，相对播放列表起点）、PlayItem 数/是否多段、警告；`source` 支持盘符/BDMV 目录/PLAYLIST 目录/**蓝光 ISO**（UDF 只读挂载，兼容 `iso:`/`file:` 前缀），`mplsId` 可直接用抓取页标题表的 `sourceMpls`（数字 `800` 或字符串 `"00800"`/`"00800.mpls"` 均可）；未给 mplsId 时按总时长自动选最长播放列表（单主轨初选） |
//! | `chapter_scan(mkvPath, null)` | 只读本地普通 MKV 的 Chapters / Info，返回内嵌名称与纳秒时间 |
//! | `chapter_ocr(imagePath, count, language?, engine?)` | 菜单 OCR：`engine` = `auto`（默认；优先已就绪的 Paddle，仅在 Windows 可回退内置 OCR）/`windows`（Windows 内置 OCR，嵌入 `tools/ocr/win-ocr.ps1`）/`paddle`（可选增强 PP-OCRv6 small ONNX），返回坐标和 `count` 个章节名候选（不足补 `Chapter N`） |
//! | `chapter_ai_models(provider)` / `chapter_ai_ocr(provider, model, preview, count)` | 桌面端或 CLI 显式查询模型或识别单页菜单，返回页类型与编号、标题，不接收时间和源路径 |
//! | `chapter_ocr_engine_status()` | 可选增强引擎状态：Paddle 模型是否可用、模型/安装目录、缺失/损坏文件、版本、预计下载大小（**只读本地，不联网**） |
//! | `chapter_ocr_install_models()` | 用户**显式触发**下载/校验/原子部署 PP-OCRv6 small det+rec 模型（约 31 MB；阻塞线程池、15 分钟超时、可取消；不自动调用） |
//! | `chapter_ocr_cancel_install()` | 取消正在进行的模型安装（协作式；已下载临时文件清理，旧模型不变） |
//! | `chapter_capture_menu()` | 截取 **PlayerState 当前 mpv 画面**到应用缓存，返回 PNG 路径；播放器未运行返回明确错误 |
//! | `chapter_apply(mkvPath, chapters)` | 校验输入 → 生成 Matroska chapters XML → `mkvpropedit <mkv> --chapters <xml>` 写入章节名/时间 |
//! | `chapter_mkv_split(request)` | 按章节时间轴**无损分割** MKV：`mkvmerge --split parts:`；先校验后执行，隔离 staging，进度走 `mkvsplit://progress` |
//! | `chapter_mkv_split_cancel()` | 取消正在进行的 MKV 分割（协作式取消；kill + 清理 staging，返回 `false` = 当前没有任务） |
//!
//! # 数据流（章节名与时间严格分离）
//!
//! ```text
//! MPLS PlayListMark (45kHz) 或 MKV ChapterTimeStart (ns) ── chapter_scan ──> chapters[].startNs
//! mpv 当前菜单画面 ── chapter_capture_menu ──> PNG
//! PNG ── chapter_ocr 或 chapter_ai_ocr ──> 候选名称（可人工纠错）
//! chapters[].startNs + candidates[].name ── chapter_apply ──> MKV chapters
//! ```
//!
//! **绝不使用菜单/用户输入的时间**：OCR 结果只取名称；菜单画面里若印有时间文案也不会被解析为
//! 章节时间。`chapter_scan` 的 `timestampSource` 标明来源为 `mpls` 或 `mkv`。
//!
//! # 安全边界
//!
//! - 不访问 CD/DVD 光驱设备、不弹盘；ISO 通过 `atlas-udf` **只读挂载 UDF**（不映射盘符、
//!   不调用系统挂载），读镜像内 `BDMV/PLAYLIST/*.mpls`；UDF 挂载失败/镜像内缺 PLAYLIST
//!   返回 `[MPLS_ISO_READ_FAILED]`/`[MPLS_PLAYLIST_NOT_FOUND]`，不猜测也不回退到菜单时间；
//! - 扫描只读 `.mpls` / MKV 元数据，桌面端可显式保存 MKVToolNix 目录，章节操作只写应用缓存和用户指定的 `.mkv`；
//! - 路径必须绝对；长度/章节数/名称长度/时间递增全部严格校验；不执行用户提供的命令参数；
//! - OCR/mkvpropedit 都是外部进程：固定参数、有界超时、无 shell；缺失工具返回可安装提示；
//! - 查询 MKVToolNix 状态和选择目录时不执行工具、不联网。

pub mod apply;
mod mkv_chapters;
pub mod mpls;
pub mod ocr;
pub mod paddle_ocr;
mod reading_order;
pub mod split;
pub(crate) mod tool_directory;
pub mod vision;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::deps::env::ProbeEnv;
use crate::deps::smoke::SystemCommandRunner;
use crate::player::PlayerState;
use crate::runtime::EngineRuntime;

/// 一次写入 MKV 的章节数量上限。
pub const MAX_CHAPTERS: usize = 500;
/// 单个章节名称字符数上限（与 `chapter_apply` 校验一致）。
pub const MAX_CHAPTER_NAME_CHARS: usize = 120;
/// 截图尝试的 mpv screenshot flags（先 window：含 OSD/BD 菜单叠加层；失败回退 video）。
pub const CAPTURE_FLAGS: [&str; 2] = ["window", "video"];

/// 稳定错误码（命令错误统一 `[CODE] 中文说明`）。
pub mod codes {
    // ── MPLS ──
    pub const MPLS_SOURCE_INVALID: &str = "MPLS_SOURCE_INVALID";
    pub const MPLS_SOURCE_NOT_FOUND: &str = "MPLS_SOURCE_NOT_FOUND";
    pub const MPLS_SOURCE_UNSUPPORTED: &str = "MPLS_SOURCE_UNSUPPORTED";
    pub const MPLS_ISO_READ_FAILED: &str = "MPLS_ISO_READ_FAILED";
    pub const MPLS_PLAYLIST_NOT_FOUND: &str = "MPLS_PLAYLIST_NOT_FOUND";
    pub const MPLS_PLAYLIST_ID_INVALID: &str = "MPLS_PLAYLIST_ID_INVALID";
    pub const MPLS_PLAYLIST_ID_MISMATCH: &str = "MPLS_PLAYLIST_ID_MISMATCH";
    pub const MPLS_NO_PLAYLISTS: &str = "MPLS_NO_PLAYLISTS";
    pub const MPLS_TOO_LARGE: &str = "MPLS_TOO_LARGE";
    pub const MPLS_IO_FAILED: &str = "MPLS_IO_FAILED";
    pub const MPLS_TRUNCATED: &str = "MPLS_TRUNCATED";
    pub const MPLS_BAD_MAGIC: &str = "MPLS_BAD_MAGIC";
    pub const MPLS_BAD_VERSION: &str = "MPLS_BAD_VERSION";
    pub const MPLS_BAD_OFFSET: &str = "MPLS_BAD_OFFSET";
    pub const MPLS_TOO_MANY_MARKS: &str = "MPLS_TOO_MANY_MARKS";
    pub const MPLS_TOO_MANY_PLAYITEMS: &str = "MPLS_TOO_MANY_PLAYITEMS";
    // ── OCR ──
    pub const OCR_INPUT_INVALID: &str = "OCR_INPUT_INVALID";
    pub const OCR_IMAGE_NOT_FOUND: &str = "OCR_IMAGE_NOT_FOUND";
    pub const OCR_IMAGE_INVALID: &str = "OCR_IMAGE_INVALID";
    pub const OCR_IMAGE_UNSUPPORTED: &str = "OCR_IMAGE_UNSUPPORTED";
    pub const OCR_IMAGE_TOO_LARGE: &str = "OCR_IMAGE_TOO_LARGE";
    pub const OCR_LANGUAGE_UNSUPPORTED: &str = "OCR_LANGUAGE_UNSUPPORTED";
    pub const OCR_LANGUAGE_UNAVAILABLE: &str = "OCR_LANGUAGE_UNAVAILABLE";
    pub const OCR_WINRT_UNAVAILABLE: &str = "OCR_WINRT_UNAVAILABLE";
    pub const OCR_TIMEOUT: &str = "OCR_TIMEOUT";
    pub const OCR_SCRIPT_NOT_FOUND: &str = "OCR_SCRIPT_NOT_FOUND";
    pub const OCR_SCRIPT_WRITE_FAILED: &str = "OCR_SCRIPT_WRITE_FAILED";
    pub const OCR_POWERSHELL_NOT_FOUND: &str = "OCR_POWERSHELL_NOT_FOUND";
    pub const OCR_PROCESS_FAILED: &str = "OCR_PROCESS_FAILED";
    pub const OCR_RESULT_INVALID: &str = "OCR_RESULT_INVALID";
    pub const OCR_CACHE_UNAVAILABLE: &str = "OCR_CACHE_UNAVAILABLE";
    // ── OCR 引擎选择 / Paddle 可选增强 ──
    pub const OCR_ENGINE_UNSUPPORTED: &str = "OCR_ENGINE_UNSUPPORTED";
    pub const OCR_ENGINE_UNAVAILABLE: &str = "OCR_ENGINE_UNAVAILABLE";
    pub const OCR_PADDLE_MODELS_MISSING: &str = "OCR_PADDLE_MODELS_MISSING";
    pub const OCR_PADDLE_MODELS_INVALID: &str = "OCR_PADDLE_MODELS_INVALID";
    pub const OCR_PADDLE_MODELS_OVERRIDE_INVALID: &str = "OCR_PADDLE_MODELS_OVERRIDE_INVALID";
    pub const OCR_PADDLE_ENGINE_FAILED: &str = "OCR_PADDLE_ENGINE_FAILED";
    pub const OCR_PADDLE_DOWNLOAD_FAILED: &str = "OCR_PADDLE_DOWNLOAD_FAILED";
    pub const OCR_PADDLE_MODEL_INVALID: &str = "OCR_PADDLE_MODEL_INVALID";
    pub const OCR_PADDLE_INSTALL_FAILED: &str = "OCR_PADDLE_INSTALL_FAILED";
    pub const OCR_PADDLE_INSTALL_RUNNING: &str = "OCR_PADDLE_INSTALL_RUNNING";
    pub const OCR_PADDLE_INSTALL_CANCELLED: &str = "OCR_PADDLE_INSTALL_CANCELLED";
    pub const OCR_PADDLE_INSTALL_TIMEOUT: &str = "OCR_PADDLE_INSTALL_TIMEOUT";
    // ── MKV/写入 ──
    pub const MKV_INPUT_INVALID: &str = "MKV_INPUT_INVALID";
    pub const MKV_NOT_FOUND: &str = "MKV_NOT_FOUND";
    pub const MKV_UNSUPPORTED: &str = "MKV_UNSUPPORTED";
    pub const CHAPTERS_EMPTY: &str = "CHAPTERS_EMPTY";
    pub const CHAPTER_TOO_MANY: &str = "CHAPTER_TOO_MANY";
    pub const CHAPTER_NAME_INVALID: &str = "CHAPTER_NAME_INVALID";
    pub const CHAPTER_TIME_INVALID: &str = "CHAPTER_TIME_INVALID";
    pub const CHAPTER_IO_FAILED: &str = "CHAPTER_IO_FAILED";
    pub const MKVTOOLNIX_DAMAGED: &str = "MKVTOOLNIX_DAMAGED";
    pub const MKVTOOLNIX_DIRECTORY_INVALID: &str = "MKVTOOLNIX_DIRECTORY_INVALID";
    pub const MKVPROPEDIT_NOT_FOUND: &str = "MKVPROPEDIT_NOT_FOUND";
    pub const MKVPROPEDIT_FAILED: &str = "MKVPROPEDIT_FAILED";
    pub const MKVPROPEDIT_TIMEOUT: &str = "MKVPROPEDIT_TIMEOUT";
    // ── MKV 无损分割（mkvmerge --split parts:）──
    pub const MKVMERGE_NOT_FOUND: &str = "MKVMERGE_NOT_FOUND";
    pub const MKVMERGE_FAILED: &str = "MKVMERGE_FAILED";
    pub const MKV_SPLIT_INPUT_INVALID: &str = "MKV_SPLIT_INPUT_INVALID";
    pub const MKV_SPLIT_NOOP: &str = "MKV_SPLIT_NOOP";
    pub const MKV_SPLIT_EXISTS: &str = "MKV_SPLIT_EXISTS";
    pub const MKV_SPLIT_RUNNING: &str = "MKV_SPLIT_RUNNING";
    pub const MKV_SPLIT_CANCELLED: &str = "MKV_SPLIT_CANCELLED";
    pub const MKV_SPLIT_OUTPUT_MISSING: &str = "MKV_SPLIT_OUTPUT_MISSING";
    // ── 截图/内部 ──
    pub const CHAPTER_PLAYER_NOT_RUNNING: &str = "CHAPTER_PLAYER_NOT_RUNNING";
    pub const CHAPTER_CAPTURE_FAILED: &str = "CHAPTER_CAPTURE_FAILED";
    pub const CHAPTER_INTERNAL_ERROR: &str = "CHAPTER_INTERNAL_ERROR";
}

/// 统一错误格式：`[CODE] 说明`。
pub(crate) fn coded(code: &str, message: impl Into<String>) -> String {
    format!("[{code}] {}", message.into())
}

/// 章节缓存根：`%LOCALAPPDATA%\Blushift\cache\chapter-menu`（便携回退 `<exe>\data\cache\...`）。
pub(crate) fn cache_dir_for_env(env: &ProbeEnv) -> Option<PathBuf> {
    env.blushift_root()
        .map(|root| root.join("cache").join("chapter-menu"))
        .or_else(|| {
            let dir = env.portable_data_dir().join("cache").join("chapter-menu");
            (!dir.as_os_str().is_empty()).then_some(dir)
        })
}

// ─── DTO ─────────────────────────────────────────────────────────────────────

pub use blushift_core::chapter::{
    ChapterMarkDto, ChapterScanDto, ChapterScanResponse, PlayItemDto, PlaylistCandidateDto,
};

/// `chapter_capture_menu` 返回（当前 mpv 画面截图）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterCaptureDto {
    /// 截图绝对路径（应用缓存）。
    pub path: String,
    pub bytes: u64,
    /// 实际生效的 mpv screenshot flags（`window` / `video`）。
    pub flags: String,
    /// 截图所属 mpv 会话 pid（诊断）。
    pub player_pid: Option<u32>,
    pub captured_at_ms: u64,
}

/// `chapter_ocr` 返回的章节名候选。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterCandidateDto {
    pub index: usize,
    pub name: String,
    /// `number_label`（数字标签）/ `ocr_line`（菜单位置）/ `fallback`（Chapter N）。
    pub source: String,
    pub label: Option<u32>,
    pub line_text: Option<String>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// 是否为 `Chapter N` 兜底名。
    pub padded: bool,
}

impl ChapterCandidateDto {
    fn from_candidate((index, candidate): (usize, ocr::ChapterNameCandidate)) -> Self {
        Self {
            index,
            name: candidate.name,
            source: candidate.source.as_str().to_string(),
            label: candidate.label,
            line_text: candidate.line_text,
            x: candidate.x,
            y: candidate.y,
            width: candidate.width,
            height: candidate.height,
            padded: candidate.padded,
        }
    }
}

pub(crate) const MENU_ORDERS: [&str; 4] = ["row-ltr", "row-rtl", "column-ltr", "column-rtl"];

#[derive(Debug, Clone, Serialize)]
pub struct ChapterLayoutDto {
    pub cells: Vec<ChapterCandidateDto>,
    pub orders: std::collections::BTreeMap<&'static str, Vec<usize>>,
}

/// The warning stays in the existing list for CLI and older clients. UI decisions use
/// the engine and code, never a substring of the localized diagnostic.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrFallbackDto {
    pub from: &'static str,
    pub code: String,
    pub warning_index: usize,
}

/// `chapter_ocr` 返回。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterOcrDto {
    pub image_path: String,
    pub language: String,
    /// 实际生效的引擎：`paddle`（可选增强）或 `windows`（内置）。
    pub engine: String,
    /// 引擎细节（版本/运行时/语言包；UI 可直接展示）。
    pub engine_detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<OcrFallbackDto>,
    pub width: u32,
    pub height: u32,
    pub line_count: usize,
    pub count: usize,
    /// OCR 原始行/词坐标（诊断/覆盖层展示；与脚本输出一致）。
    pub lines: Vec<ocr::OcrLine>,
    pub candidates: Vec<ChapterCandidateDto>,
    pub reading_order: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<ChapterLayoutDto>,
    pub warnings: Vec<String>,
}

impl ChapterOcrDto {
    pub(crate) fn select_order(&mut self, order: &str) {
        let Some(layout) = &self.layout else {
            if self.reading_order == "numbered" {
                self.warnings.push(format!("检测到章节编号，已按编号填入，未使用 {order}。缺号保留对应章位。"));
            }
            return;
        };
        let Some((&key, indices)) = layout.orders.get_key_value(order) else {
            return;
        };
        for (slot, &index) in self.candidates.iter_mut().zip(indices) {
            let chapter_index = slot.index;
            *slot = layout.cells[index].clone();
            slot.index = chapter_index;
        }
        self.reading_order = key;
    }
}

/// `chapter_apply` 的章节输入（UI 把 scan 的 startNs 与 OCR 的 name 合并后传入）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterInputDto {
    pub name: String,
    pub start_ns: u64,
}

/// `chapter_apply` 返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterApplyDto {
    pub mkv_path: String,
    pub tool_path: String,
    pub tool_source: String,
    pub chapters_written: usize,
    pub xml_bytes: usize,
    pub first_start_ns: u64,
    pub last_start_ns: u64,
    pub stdout_excerpt: String,
    pub message: String,
}

/// `chapter_tool_status` 返回：mkvpropedit / mkvmerge 可用性（只读文件和 Windows 注册表）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterToolStatusDto {
    /// 桌面端保存的目录，失效或被环境变量覆盖时仍回显原选择，自动查找时为 null。
    pub configured_directory: Option<String>,
    /// 是否定位到 mkvpropedit.exe。
    pub available: bool,
    /// 工具绝对路径（未找到为 `None`）。
    pub tool_path: Option<String>,
    /// 来源稳定标识（`env_override` / `program_files` / `path` / `registry` 等）。
    pub tool_source: Option<String>,
    /// 来源中文说明（UI 直接展示）。
    pub tool_source_label: Option<String>,
    /// 是否定位到 mkvmerge.exe（MKV 无损分割必需）。
    pub mkvmerge_available: bool,
    /// mkvmerge 绝对路径（未找到为 `None`）。
    pub mkvmerge_path: Option<String>,
    /// mkvmerge 来源稳定标识。
    pub mkvmerge_source: Option<String>,
    /// mkvmerge 来源中文说明。
    pub mkvmerge_source_label: Option<String>,
    /// Only required for cutting embedded FLAC, independent of chapter edits.
    pub mkvextract_available: bool,
    pub mkvextract_path: Option<String>,
    pub flac_available: bool,
    pub flac_path: Option<String>,
    /// MKVToolNix 安装提示 URL（仅文本，不发起网络请求）。
    pub download_url: &'static str,
    /// 可直接展示的中文状态/错误说明。
    pub message: String,
}

// ─── 命令实现（可在单测直接调用的纯函数）────────────────────────────────────

pub(crate) fn scan_dto(
    source: &str,
    mpls_id: Option<serde_json::Value>,
    for_split: bool,
) -> Result<ChapterScanDto, String> {
    let mpls_id = normalize_mpls_param(mpls_id)?;
    if std::path::Path::new(source.trim())
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
    {
        if mpls_id.is_some() {
            return Err(coded(
                codes::MPLS_PLAYLIST_ID_INVALID,
                "读取 MKV 内嵌章节时不能指定播放列表 ID，请清空 mplsId",
            ));
        }
        return mkv_chapters::scan(source, for_split);
    }
    let result = mpls::scan_playlist(source, mpls_id.as_deref())?;
    let playlist = result.playlist;
    let ignored = playlist
        .marks
        .iter()
        .filter(|mark| !mark.is_chapter || mark.start_ns.is_none())
        .count();
    let playitem_count = playlist.playitems.len();
    let multi_segment = playlist.is_multi_segment();
    let seamless_connection = playlist.has_seamless_connection();
    Ok(ChapterScanDto {
        source: source.trim().to_string(),
        playlist_path: result.resolved.display(),
        iso: result.resolved.iso,
        playlist_id: result.resolved.playlist_id,
        playlist_version: playlist.version,
        auto_selected: result.resolved.auto_selected,
        playlists_scanned: result.playlists_scanned,
        playitem_count,
        multi_segment,
        seamless_connection,
        total_duration_ns: playlist.total_duration_ns,
        playitems: playlist
            .playitems
            .into_iter()
            .map(|item| PlayItemDto {
                index: item.index,
                clip_id: item.clip_id,
                start_ns: item.start_ns,
                in_ns: item.in_ns,
                out_ns: item.out_ns,
                duration_ns: item.duration_ns,
                connection_condition: item.connection_condition,
                is_multi_angle: item.is_multi_angle,
            })
            .collect(),
        chapters: playlist
            .chapters
            .into_iter()
            .map(|chapter| ChapterMarkDto {
                index: chapter.index,
                start_ns: chapter.start_ns,
                duration_ns: chapter.duration_ns,
            })
            .collect(),
        embedded_names: Vec::new(),
        flac_track_ids: None,
        true_hd_track_ids: Vec::new(),
        subtitle_track_ids: None,
        marks_total: playlist.marks.len(),
        marks_ignored: ignored,
        candidates: result
            .resolved
            .candidates
            .into_iter()
            .map(|candidate| PlaylistCandidateDto {
                playlist_id: candidate.playlist_id,
                file_name: candidate.file_name,
                total_duration_ns: candidate.total_duration_ns,
                playitem_count: candidate.playitem_count,
                chapter_count: candidate.chapter_count,
            })
            .collect(),
        warnings: playlist.warnings,
        timestamp_source: "mpls",
    })
}

/// OCR 引擎选择（命令层 `engine` 参数；大小写不敏感）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OcrEngineChoice {
    /// 默认：已就绪的 Paddle 优先，Windows 上可回退内置 OCR。
    Auto,
    /// Windows 内置 `Windows.Media.Ocr`。
    Windows,
    /// 可选增强 PaddleOCR（模型缺失时明确报错，不静默换引擎）。
    Paddle,
}

impl OcrEngineChoice {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        let trimmed = raw.map(str::trim).filter(|value| !value.is_empty());
        match trimmed {
            None => Ok(Self::Auto),
            Some(value) if value.eq_ignore_ascii_case("auto") => Ok(Self::Auto),
            Some(value) if value.eq_ignore_ascii_case("windows") => Ok(Self::Windows),
            Some(value) if value.eq_ignore_ascii_case("paddle") => Ok(Self::Paddle),
            Some(other) => Err(coded(
                codes::OCR_ENGINE_UNSUPPORTED,
                format!("不支持的 OCR 引擎：{other:?}（可选：auto / windows / paddle）"),
            )),
        }
    }
}

fn windows_engine_detail(language: &str) -> String {
    format!("Windows.Media.Ocr（PowerShell 5.1/WinRT 投影；语言包：{language}）")
}

pub(crate) fn ocr_dto(
    image_path: &str,
    count: usize,
    language: Option<&str>,
    engine: Option<&str>,
) -> Result<ChapterOcrDto, String> {
    let probe_env = ProbeEnv::from_process();
    let env = ocr::OcrEnv::from_probe_env(&probe_env);
    ocr_dto_with(
        image_path,
        count,
        language,
        engine,
        &env,
        &SystemCommandRunner,
        |language| run_paddle_ocr(image_path, count, language, &probe_env),
    )
}

fn ocr_result_dto(
    image_path: &str,
    count: usize,
    engine: &str,
    engine_detail: String,
    result: ocr::OcrResult,
    candidates: Vec<ocr::ChapterNameCandidate>,
    mut warnings: Vec<String>,
) -> ChapterOcrDto {
    let (reading_order, layout) = if candidates.iter().any(|candidate| candidate.label.is_some()) {
        ("numbered", None)
    } else if candidates.iter().all(|candidate| candidate.padded) {
        ("none", None)
    } else {
        let cells = reading_order::unnumbered(&result.lines);
        if cells.iter().any(|cell| cell.width <= 0.0 || cell.height <= 0.0) {
            warnings.push("部分标题没有可靠坐标，切换顺序时保留其原始位置，请对照菜单核对。".to_owned());
        }
        if cells.len() > count {
            warnings.push(format!("检测到 {} 个无编号标题，按选定布局只取前 {count} 项，请核对是否混入菜单文字。", cells.len()));
        }
        let orders = MENU_ORDERS.into_iter().map(|order| {
            let mut indices = reading_order::indices(&cells, order);
            indices.truncate(count);
            (order, indices)
        }).collect();
        let cells = cells.into_iter().enumerate().map(ChapterCandidateDto::from_candidate).collect();
        ("row-ltr", Some(ChapterLayoutDto { cells, orders }))
    };
    ChapterOcrDto {
        image_path: image_path.trim().to_string(),
        language: result.language,
        engine: engine.to_string(),
        engine_detail,
        fallback: None,
        width: result.width,
        height: result.height,
        line_count: result.lines.len(),
        count,
        lines: result.lines,
        candidates: candidates
            .into_iter()
            .enumerate()
            .map(ChapterCandidateDto::from_candidate)
            .collect(),
        reading_order,
        layout,
        warnings,
    }
}

/// 与 Windows OCR 统一的行/候选/警告 DTO 组装（引擎只影响 `engine*` 字段）。
fn run_windows_ocr(
    image_path: &str,
    count: usize,
    language: &str,
    ocr_env: &ocr::OcrEnv,
    runner: &dyn crate::deps::smoke::CommandRunner,
) -> Result<ChapterOcrDto, String> {
    let (result, candidates, warnings) =
        ocr::ocr_chapter_names(image_path, count, Some(language), ocr_env, runner)?;
    let detail = windows_engine_detail(&result.language);
    Ok(ocr_result_dto(
        image_path,
        count,
        "windows",
        detail,
        result,
        candidates,
        warnings,
    ))
}

fn run_paddle_ocr(
    image_path: &str,
    count: usize,
    language: &str,
    probe_env: &ProbeEnv,
) -> Result<ChapterOcrDto, String> {
    let (result, candidates, warnings) =
        paddle_ocr::ocr_chapter_names(image_path, count, Some(language), probe_env)?;
    Ok(ocr_result_dto(
        image_path,
        count,
        "paddle",
        paddle_ocr::engine_detail(),
        result,
        candidates,
        warnings,
    ))
}

/// 引擎分发（可注入环境/命令运行器，单测零进程、零网络）。
///
/// `auto` 优先 Paddle，Windows 上遇到引擎、模型或推理故障时尝试内置 OCR。
/// 显式指定引擎时直接返回该引擎的结果或错误。
fn ocr_dto_with(
    image_path: &str,
    count: usize,
    language: Option<&str>,
    engine: Option<&str>,
    ocr_env: &ocr::OcrEnv,
    runner: &dyn crate::deps::smoke::CommandRunner,
    run_paddle: impl FnOnce(&str) -> Result<ChapterOcrDto, String>,
) -> Result<ChapterOcrDto, String> {
    let choice = OcrEngineChoice::parse(engine)?;
    // 引擎无关的输入校验先做：非法 count/语言/图片在所有 engine 下错误一致。
    ocr::validate_count(count)?;
    let language = ocr::normalize_language(language)?;
    ocr::validate_image_path(image_path)?;
    let run_windows = || run_windows_ocr(image_path, count, &language, ocr_env, runner);
    match choice {
        OcrEngineChoice::Windows if cfg!(windows) => run_windows(),
        OcrEngineChoice::Windows => {
            let action = if cfg!(feature = "ocr") {
                "请配置 PaddleOCR 模型，选择 engine=auto 或 paddle"
            } else {
                "请更换启用 ocr 特性的构建，配置 PaddleOCR 模型后选择 engine=auto 或 paddle"
            };
            Err(coded(
                codes::OCR_ENGINE_UNAVAILABLE,
                format!("Windows 内置 OCR 需要 Windows 10/11。{action}"),
            ))
        }
        OcrEngineChoice::Paddle => run_paddle(&language),
        OcrEngineChoice::Auto => {
            let paddle_error = match run_paddle(&language) {
                Err(error) if cfg!(windows) => error,
                result => return result,
            };
            let code = paddle_error
                .strip_prefix('[')
                .and_then(|message| message.split_once(']'))
                .map(|(code, _)| code);
            let fallback = match code {
                Some(codes::OCR_ENGINE_UNAVAILABLE | codes::OCR_PADDLE_MODELS_MISSING) => None,
                Some(
                    code @ (codes::OCR_PADDLE_MODELS_INVALID
                    | codes::OCR_PADDLE_MODELS_OVERRIDE_INVALID
                    | codes::OCR_PADDLE_ENGINE_FAILED),
                ) => Some(code),
                _ => return Err(paddle_error),
            };
            let mut dto = run_windows()
                .map_err(|windows_error| format!("{windows_error}。Paddle OCR：{paddle_error}"))?;
            if let Some(code) = fallback {
                dto.fallback = Some(OcrFallbackDto {
                    from: "paddle",
                    code: code.to_owned(),
                    warning_index: 0,
                });
                dto.warnings.insert(
                    0,
                    format!("Paddle OCR 不可用，engine=auto 已回退 Windows OCR：{paddle_error}"),
                );
            }
            Ok(dto)
        }
    }
}

fn apply_dto(mkv_path: &str, chapters: &[ChapterInputDto]) -> Result<ChapterApplyDto, String> {
    let entries: Vec<apply::ChapterEntry> = chapters
        .iter()
        .map(|chapter| apply::ChapterEntry {
            name: chapter.name.clone(),
            start_ns: chapter.start_ns,
        })
        .collect();
    let env = apply::MkvpropeditEnv::from_process();
    let runner = blushift_core::chapter::SystemCommandRunner;
    let outcome = crate::capture_history::track_chapter_edit(mkv_path, || {
        apply::apply_chapters(mkv_path, &entries, &env, &runner)
    })?;
    Ok(ChapterApplyDto {
        mkv_path: outcome.mkv_path.display().to_string(),
        tool_path: outcome.tool_path.display().to_string(),
        tool_source: outcome.tool_source.as_str().to_string(),
        chapters_written: outcome.chapters_written,
        xml_bytes: outcome.xml_bytes,
        first_start_ns: outcome.first_start_ns,
        last_start_ns: outcome.last_start_ns,
        stdout_excerpt: outcome.tool_stdout_excerpt,
        message: format!(
            "已写入 {} 个章节到 {}（工具：{}）",
            outcome.chapters_written,
            outcome.mkv_path.display(),
            outcome.tool_source.label()
        ),
    })
}

/// 根据发现环境查询 mkvpropedit 和 mkvmerge 状态，只读候选工具的文件元数据。
///
/// 单参数版本从同一发现环境派生 mkvmerge 候选（生产入口请用
/// [`tool_status_with_envs`] 独立读取 `BLUSHIFT_MKVMERGE`）。
// 保留给单测/兼容调用：生产 `chapter_tool_status` 必须分别从进程环境读取两个覆盖变量。
#[allow(dead_code)]
pub fn tool_status_with(env: &apply::MkvpropeditEnv) -> ChapterToolStatusDto {
    let merge_env = split::for_propedit(env);
    tool_status_with_envs(env, &merge_env)
}

/// 根据独立的发现环境查询两种工具的状态，只读候选工具的文件元数据。
///
/// `available` / `tool_*` 仍只表示 mkvpropedit（保持旧前端契约）；mkvmerge 用独立字段，
/// `message` 同时给出两者的中文状态（缺失时包含 `[MKVPROPEDIT_NOT_FOUND]` /
/// `[MKVMERGE_NOT_FOUND]` 与安装提示 URL）。
pub fn tool_status_with_envs(
    env: &apply::MkvpropeditEnv,
    merge_env: &split::MkvmergeEnv,
) -> ChapterToolStatusDto {
    let propedit = apply::resolve_mkvpropedit(env);
    let mkvmerge = split::resolve_mkvmerge(merge_env);
    let mkvextract_path = mkvmerge
        .as_ref()
        .ok()
        .and_then(|location| blushift_core::chapter::split::mkvextract_for(&location.path))
        .map(|path| path.display().to_string());
    let flac_path = merge_env
        .flac_path
        .as_ref()
        .map(|path| path.display().to_string());
    let (available, tool_path, tool_source, tool_source_label, mut message) = match &propedit {
        Ok(location) => (
            true,
            Some(location.path.display().to_string()),
            Some(location.source.as_str().to_string()),
            Some(location.source.label().to_string()),
            format!("mkvpropedit 可用（来源：{}）", location.source.label()),
        ),
        Err(error) => (false, None, None, None, error.clone()),
    };
    let (mkvmerge_available, mkvmerge_path, mkvmerge_source, mkvmerge_source_label) =
        match &mkvmerge {
            Ok(location) => (
                true,
                Some(location.path.display().to_string()),
                Some(location.source.as_str().to_string()),
                Some(location.source.label().to_string()),
            ),
            Err(_) => (false, None, None, None),
        };
    match &mkvmerge {
        Ok(location) => message.push_str(&format!(
            "；mkvmerge 可用（来源：{}）：可按章节无损分割",
            location.source.label()
        )),
        Err(error) => message.push_str(&format!("；{error}")),
    }
    let selected = Some(apply::MkvpropeditSource::ConfiguredDirectory.as_str());
    if env.configured_directory.is_some()
        && ((env.override_path.is_none() && tool_source.as_deref() != selected)
            || (merge_env.override_path.is_none() && mkvmerge_source.as_deref() != selected))
    {
        message.push_str("；所选 MKVToolNix 目录已失效，已恢复自动查找，可重新选择或清除该目录");
    }
    ChapterToolStatusDto {
        configured_directory: env
            .configured_directory
            .as_ref()
            .map(|dir| dir.display().to_string()),
        available,
        tool_path,
        tool_source,
        tool_source_label,
        mkvmerge_available,
        mkvmerge_path,
        mkvmerge_source,
        mkvmerge_source_label,
        mkvextract_available: mkvextract_path.is_some(),
        mkvextract_path,
        flac_available: flac_path.is_some(),
        flac_path,
        download_url: apply::MKVTOOLNIX_DOWNLOAD_URL,
        message,
    }
}

/// 尝试按 [`CAPTURE_FLAGS`] 顺序截图；返回实际成功的 flags。
fn capture_with_flags(
    mut screenshot: impl FnMut(&str) -> Result<(), String>,
) -> Result<&'static str, String> {
    let mut errors: Vec<String> = Vec::new();
    for flags in CAPTURE_FLAGS {
        match screenshot(flags) {
            Ok(()) => return Ok(flags),
            Err(error) => errors.push(format!("{flags}: {error}")),
        }
    }
    Err(coded(
        codes::CHAPTER_CAPTURE_FAILED,
        format!(
            "截取当前 mpv 画面失败（{}）：请确认 mpv 窗口正在显示菜单画面且未被最小化；\
             菜单播放中可先按任意键唤出画面后重试",
            errors.join("；")
        ),
    ))
}

/// 用 `PlayerState` 当前 mpv 画面截图到应用缓存（纯函数，便于单测）。
fn capture_menu_frame_with(
    player: &PlayerState,
    env: &ProbeEnv,
) -> Result<ChapterCaptureDto, String> {
    let status = player.status();
    if !status.running {
        return Err(coded(
            codes::CHAPTER_PLAYER_NOT_RUNNING,
            "播放器未运行：请先播放光盘并打开菜单，再截取菜单画面",
        ));
    }
    let dir = cache_dir_for_env(env).ok_or_else(|| {
        coded(
            codes::CHAPTER_CAPTURE_FAILED,
            "无法定位截图缓存目录（%LOCALAPPDATA% 缺失且便携目录不可用）",
        )
    })?;
    std::fs::create_dir_all(&dir).map_err(|error| {
        coded(
            codes::CHAPTER_CAPTURE_FAILED,
            format!("创建截图缓存目录失败（{}）：{error}", dir.display()),
        )
    })?;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let captured_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default();
    let path = dir.join(format!(
        "menu-{}-{}-{}.png",
        std::process::id(),
        captured_at_ms,
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let path_text = path.to_str().ok_or_else(|| {
        coded(
            codes::CHAPTER_CAPTURE_FAILED,
            format!("截图路径不是有效 UTF-8：{}", path.display()),
        )
    })?;
    let flags = capture_with_flags(|flags| player.screenshot(path_text, Some(flags)))?;
    let metadata = std::fs::metadata(&path).map_err(|error| {
        coded(
            codes::CHAPTER_CAPTURE_FAILED,
            format!(
                "mpv 截图标志 {flags} 返回成功但文件不可读（{}）：{error}",
                path.display()
            ),
        )
    })?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(coded(
            codes::CHAPTER_CAPTURE_FAILED,
            format!(
                "mpv 截图文件为空（{}）：请确认当前播放器正在显示菜单画面",
                path.display()
            ),
        ));
    }
    Ok(ChapterCaptureDto {
        path: path.display().to_string(),
        bytes: metadata.len(),
        flags: flags.to_string(),
        player_pid: status.pid,
        captured_at_ms,
    })
}

// ─── 统一内核 API（GUI / WebUI / CLI / headless 共用；同步，阻塞由宿主调度）────

/// 把前端 `mplsId` 参数（抓取页标题表 `sourceMpls` 为 number，也允许 string/null）
/// 统一成字符串；空值等价于未指定（自动选最长播放列表）。
fn normalize_mpls_param(value: Option<serde_json::Value>) -> Result<Option<String>, String> {
    use serde_json::Value;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .map(|value| Some(value.to_string()))
            .ok_or_else(|| {
                coded(
                    codes::MPLS_PLAYLIST_ID_INVALID,
                    format!("播放列表 ID 非法：{number}（期望非负整数，如 800 / 00800）"),
                )
            }),
        Some(other) => Err(coded(
            codes::MPLS_PLAYLIST_ID_INVALID,
            format!("播放列表 ID 类型非法：{other}（期望数字或字符串）"),
        )),
    }
}

/// 扫描 MPLS 或本地 MKV 章节。未指定 `mpls_id` 时，蓝光源自动选最长播放列表，
/// `.mkv` 文件直接读取内嵌章节。
///
/// `mpls_id` 接受整数（抓取页 `sourceMpls: number`）或字符串（`"00800"`/`"00800.mpls"`），
/// 方便抓取结果卡直接接入。
pub fn chapter_scan(
    source: String,
    mpls_id: Option<serde_json::Value>,
) -> Result<ChapterScanDto, String> {
    scan_dto(&source, mpls_id, false)
}

/// 桌面与 WebUI 共用。仅显式指定 forSplit=true 时允许本机 MKV 缺少 Chapters。
pub fn chapter_scan_for_ipc(
    source: String,
    mpls_id: Option<serde_json::Value>,
    for_split: Option<bool>,
) -> Result<ChapterScanResponse, String> {
    scan_dto(&source, mpls_id, for_split.unwrap_or(false)).map(ChapterScanResponse::from)
}

/// 对菜单截图执行 OCR（`engine` = auto/windows/paddle），并按启发式选出 `count` 个章节名候选。
///
/// `engine` 省略等价于 `auto`：已就绪的 Paddle 优先，Windows 上可回退内置 OCR。
pub fn chapter_ocr(
    image_path: String,
    count: u32,
    language: Option<String>,
    engine: Option<String>,
) -> Result<ChapterOcrDto, String> {
    let mut dto = ocr_dto(
        &image_path,
        count as usize,
        language.as_deref(),
        engine.as_deref(),
    )?;
    let padded = dto.candidates.iter().filter(|item| item.padded).count();
    if padded > 0 {
        dto.warnings.push(format!(
            "本图识别出 {} 个章节名，另有 {padded} 个章位未识别到名称",
            dto.candidates.len() - padded
        ));
    }
    Ok(dto)
}

/// 正在运行的 Paddle 模型安装（同一时刻只允许一个；可被 `chapter_ocr_cancel_install` 取消）。
static PADDLE_INSTALL_TOKEN: std::sync::Mutex<Option<Arc<crate::deps::CancelToken>>> =
    std::sync::Mutex::new(None);

fn paddle_install_lock() -> std::sync::MutexGuard<'static, Option<Arc<crate::deps::CancelToken>>> {
    match PADDLE_INSTALL_TOKEN.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 可选增强 OCR 引擎状态：构建是否包含 Paddle、模型是否就绪、版本和预计下载大小。
///
/// **只读本地文件系统，不联网、不自动下载**；安装需要用户显式调用
/// [`chapter_ocr_install_models`]。
pub fn chapter_ocr_engine_status() -> Result<paddle_ocr::PaddleOcrStatusDto, String> {
    Ok(paddle_ocr::status_from_process())
}

/// 显式下载/校验/部署 PaddleOCR PP-OCRv6 small det+rec 模型（约 31 MB）。
///
/// - 同一时刻只允许一个安装（重复调用返回 `[OCR_PADDLE_INSTALL_RUNNING]`）；
/// - 15 分钟总超时 + 下载分块取消检查；取消/失败/超时保留旧模型；
/// - 只有用户显式调用才联网；`engine=auto` 不会触发下载。
pub fn chapter_ocr_install_models() -> Result<paddle_ocr::PaddleOcrInstallDto, String> {
    paddle_ocr::ensure_feature_available()?;
    let token = Arc::new(crate::deps::CancelToken::new());
    {
        let mut state = paddle_install_lock();
        if state.is_some() {
            return Err(coded(
                codes::OCR_PADDLE_INSTALL_RUNNING,
                "Paddle 模型安装已在进行中：请等待完成，或先调用 chapter_ocr_cancel_install 取消",
            ));
        }
        *state = Some(token.clone());
    }

    // 总超时看门狗：到点置取消位（下载器每个分块都会检查）。
    let finished = Arc::new(AtomicBool::new(false));
    let watchdog_token = token.clone();
    let watchdog_finished = Arc::clone(&finished);
    std::thread::spawn(move || {
        let started = Instant::now();
        while !watchdog_finished.load(Ordering::Relaxed) {
            if started.elapsed() >= paddle_ocr::INSTALL_TIMEOUT {
                watchdog_token.cancel();
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });

    let result = {
        let env = ProbeEnv::from_process();
        let fetcher = paddle_ocr::default_fetcher();
        paddle_ocr::install_models_with(
            &env,
            &fetcher,
            Some(token.as_ref()),
            paddle_ocr::INSTALL_TIMEOUT,
        )
    };

    // 无论成功/失败/取消都释放运行标记（否则后续安装永远被拒）。
    {
        let mut state = paddle_install_lock();
        *state = None;
    }
    finished.store(true, Ordering::Relaxed);
    result
}

/// 取消正在进行的 Paddle 模型安装。
///
/// 返回 `true` = 已发出取消请求（下载器会在下一个分块检查点退出并清理 staging）；
/// `false` = 当前没有正在运行的安装。旧模型在取消路径保持不变。
pub fn chapter_ocr_cancel_install() -> Result<bool, String> {
    let state = paddle_install_lock();
    match state.as_ref() {
        Some(token) => Ok(token.cancel()),
        None => Ok(false),
    }
}

/// 截取 `PlayerState` 当前 mpv 画面到应用缓存（播放器未运行返回明确错误）。
pub fn chapter_capture_menu(state: &PlayerState) -> Result<ChapterCaptureDto, String> {
    let env = ProbeEnv::from_process();
    capture_menu_frame_with(state, &env)
}

/// 读取菜单截图并返回 data URL（桌面宿主未启用 asset protocol 时的预览通道）。
pub fn chapter_preview(image_path: String) -> Result<String, String> {
    preview_data_url(&image_path)
}

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn validated_menu_screenshot(
    image_path: &str,
) -> Result<(std::path::PathBuf, &'static str), String> {
    let path = std::path::Path::new(image_path);
    if !path.is_absolute() {
        return Err(coded(codes::OCR_INPUT_INVALID, "截图路径必须是绝对路径"));
    }
    let env = ProbeEnv::from_process();
    let Some(cache_root) = cache_dir_for_env(&env) else {
        return Err(coded(codes::OCR_CACHE_UNAVAILABLE, "截图缓存目录不可用"));
    };
    let canonical = path
        .canonicalize()
        .map_err(|error| coded(codes::OCR_IMAGE_NOT_FOUND, format!("截图不存在：{error}")))?;
    let root = cache_root
        .canonicalize()
        .map_err(|_| coded(codes::OCR_CACHE_UNAVAILABLE, "截图缓存目录不可用"))?;
    if !canonical.starts_with(&root) {
        return Err(coded(codes::OCR_INPUT_INVALID, "只允许读取章节菜单截图缓存"));
    }
    let mime = preview_mime(&canonical)?;
    Ok((canonical, mime))
}

fn preview_mime(path: &std::path::Path) -> Result<&'static str, String> {
    let meta = std::fs::metadata(path)
        .map_err(|error| coded(codes::OCR_IMAGE_NOT_FOUND, format!("截图不存在：{error}")))?;
    if !meta.is_file() {
        return Err(coded(codes::OCR_IMAGE_INVALID, "截图不是普通文件"));
    }
    if meta.len() == 0 || meta.len() > MAX_PREVIEW_BYTES {
        return Err(coded(codes::OCR_IMAGE_TOO_LARGE, "截图为空或超过 16 MiB"));
    }
    let mime = match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => return Err(coded(codes::OCR_IMAGE_UNSUPPORTED, "仅支持 PNG/JPEG/WebP 截图")),
    };
    Ok(mime)
}

fn preview_data_url(image_path: &str) -> Result<String, String> {
    let (canonical, mime) = validated_menu_screenshot(image_path)?;
    read_image_data_url(&canonical, mime)
}

// Only the CLI accepts an explicitly named image outside the menu cache.
pub(crate) fn cli_vision_preview(path: &std::path::Path) -> Result<String, String> {
    read_image_data_url(path, preview_mime(path)?)
}

fn read_image_data_url(canonical: &std::path::Path, mime: &str) -> Result<String, String> {
    use base64::Engine as _;
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(canonical)
        .and_then(|file| file.take(MAX_PREVIEW_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| coded(codes::OCR_IMAGE_INVALID, format!("读取截图失败：{error}")))?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_PREVIEW_BYTES {
        return Err(coded(codes::OCR_IMAGE_TOO_LARGE, "截图为空或超过 16 MiB"));
    }
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// 把章节名/时间写入 MKV（mkvpropedit；先校验后执行）。
pub fn chapter_apply(
    mkv_path: String,
    chapters: Vec<ChapterInputDto>,
) -> Result<ChapterApplyDto, String> {
    let result = apply_dto(&mkv_path, &chapters);
    // 写入成功的 MKV 所在目录加入 WebUI 外部播放器允许根（事件驱动，无需用户再选根）。
    if let Ok(dto) = &result
        && let Some(parent) = std::path::Path::new(&dto.mkv_path).parent()
    {
        crate::webui::register_media_root(parent);
    }
    result
}

/// 正在运行的 MKV 分割任务（同一时刻只允许一个；可被 [`chapter_mkv_split_cancel`] 取消）。
static MKV_SPLIT_TOKEN: std::sync::Mutex<Option<Arc<crate::deps::CancelToken>>> =
    std::sync::Mutex::new(None);

fn mkv_split_lock() -> std::sync::MutexGuard<'static, Option<Arc<crate::deps::CancelToken>>> {
    match MKV_SPLIT_TOKEN.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 请求取消当前 MKV 分割。工作线程负责终止子进程并清理临时文件。
/// 没有任务或已经请求取消时返回 `false`。
pub(crate) fn cancel_active_mkv_split() -> bool {
    let state = mkv_split_lock();
    state
        .as_ref()
        .is_some_and(|running| running.cancel())
}

/// 应用退出时发出取消请求，幂等且不阻塞退出线程。
pub fn begin_shutdown_mkv_split() -> bool {
    cancel_active_mkv_split()
}

/// 按播放列表或 MKV 内嵌章节的时间范围拆分。共享引擎负责校验输入、
/// 对齐视频关键帧、按需处理 FLAC 和字幕，并在发布文件前验证结果。
///
/// 同时只允许一项任务。进度通过 `mkvsplit://progress` 发送
/// [`split::MkvSplitProgressDto`]，可用 [`chapter_mkv_split_cancel`] 取消。
pub fn chapter_mkv_split(
    runtime: &Arc<EngineRuntime>,
    request: split::MkvSplitRequestDto,
) -> Result<split::MkvSplitResultDto, String> {
    let token = Arc::new(crate::deps::CancelToken::new());
    {
        let mut state = mkv_split_lock();
        if state.is_some() {
            return Err(coded(
                codes::MKV_SPLIT_RUNNING,
                "已有 MKV 分割任务在进行中：请等待完成，或先调用 chapter_mkv_split_cancel 取消",
            ));
        }
        *state = Some(token.clone());
    }

    let result = {
        let env = split::MkvmergeEnv::from_process();
        split::run_mkv_split(&request, &env, token.as_ref(), &mut |progress| {
            runtime.emit(split::MKV_SPLIT_PROGRESS_EVENT, &progress);
        })
    };

    // 无论成功/失败/取消都释放运行标记（否则后续分割永远被拒）。
    {
        let mut state = mkv_split_lock();
        if state
            .as_ref()
            .is_some_and(|running| Arc::ptr_eq(running, &token))
        {
            *state = None;
        }
    }
    // 成功产物目录加入 WebUI 外部播放器允许根（拆集结果可立即在播放器打开）。
    if let Ok(dto) = &result {
        crate::capture_history::finish_split(
            &dto.job_id,
            &dto.source_mkv,
            &dto.output_dir,
            &dto.outputs,
        );
        crate::webui::register_media_root(&dto.output_dir);
        for output in &dto.outputs {
            if let Some(parent) = std::path::Path::new(&output.path).parent() {
                crate::webui::register_media_root(parent);
            }
        }
    }
    result
}

/// 取消正在进行的 MKV 分割。
///
/// 返回 `true` = 已发出取消请求（mkvmerge 会被 kill，staging 清理后返回
/// `[MKV_SPLIT_CANCELLED]`）；`false` = 当前没有正在运行的分割。
pub fn chapter_mkv_split_cancel() -> Result<bool, String> {
    Ok(cancel_active_mkv_split())
}

/// 查询 mkvpropedit / mkvmerge 是否可用（只读目录设置、文件元数据和 Windows 注册表）。
///
/// 前端可在进入章节目录前提示安装 MKVToolNix；返回稳定 DTO，未找到时 `message`
/// 就是 `resolve_mkvpropedit` / `resolve_mkvmerge` 的中文安装提示（保留
/// `[MKVPROPEDIT_NOT_FOUND]` / `[MKVMERGE_NOT_FOUND]` 前缀）。
pub fn chapter_tool_status() -> Result<ChapterToolStatusDto, String> {
    let env = apply::MkvpropeditEnv::from_process();
    let mut merge_env = split::MkvmergeEnv::from_process();
    // 两个环境变量独立生效，但同一次查询必须反映同一份目录选择。
    merge_env
        .configured_directory
        .clone_from(&env.configured_directory);
    Ok(tool_status_with_envs(&env, &merge_env))
}

/// 仅桌面端可修改工具目录，清除后沿用原有自动查找顺序。
pub fn chapter_set_tool_directory(
    directory: Option<String>,
) -> Result<ChapterToolStatusDto, String> {
    let paths = blushift_core::platform::paths::PlatformPaths::from_process();
    tool_directory::set(&paths, directory.as_deref())?;
    chapter_tool_status()
}

// ─── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn menu_grid(titles: [&str; 4], count: usize) -> ChapterOcrDto {
        let lines: Vec<_> = titles.into_iter().enumerate().map(|(slot, text)| ocr::OcrLine {
            text: text.into(),
            words: vec![ocr::OcrWord {
                text: text.into(), x: (slot % 2) as f64 * 300.0, y: (slot / 2) as f64 * 80.0,
                width: 140.0, height: 24.0,
            }],
        }).collect();
        let candidates = ocr::select_chapter_names(&lines, count);
        let result = ocr::OcrResult { language: "en-US".into(), width: 640, height: 240, lines };
        ocr_result_dto("menu.png", count, "windows", String::new(), result, candidates, vec![])
    }

    #[test]
    fn menu_layout_orders_before_truncating_and_preserves_slots() {
        let mut dto = menu_grid(["Alpha", "Bravo", "Charlie", "Delta"], 3);
        assert_eq!(dto.reading_order, "row-ltr");
        assert_eq!(dto.layout.as_ref().unwrap().cells.len(), 4);
        for (order, expected) in [
            ("row-rtl", ["Bravo", "Alpha", "Delta"]),
            ("column-rtl", ["Bravo", "Delta", "Alpha"]),
            ("column-ltr", ["Alpha", "Charlie", "Bravo"]),
            ("row-ltr", ["Alpha", "Bravo", "Charlie"]),
        ] {
            dto.select_order(order);
            assert_eq!(dto.reading_order, order);
            for (index, name) in expected.into_iter().enumerate() {
                assert_eq!(dto.candidates[index].index, index);
                assert_eq!(dto.candidates[index].name, name);
            }
        }
        let mut padded = menu_grid(["Alpha", "Bravo", "Charlie", "Delta"], 5);
        padded.select_order("column-rtl");
        assert!(padded.candidates[4].padded);
        assert_eq!(padded.candidates[4].name, "Chapter 5");
    }

    #[test]
    fn valid_menu_numbers_lock_order_and_missing_slots() {
        let mut dto = menu_grid(["02 Bravo", "01 Alpha", "04 Delta", "Uncertain"], 4);
        dto.select_order("column-ltr");
        assert_eq!(dto.reading_order, "numbered");
        assert!(dto.layout.is_none());
        assert_eq!(dto.candidates[0].name, "Alpha");
        assert_eq!(dto.candidates[1].name, "Bravo");
        assert!(dto.candidates[2].padded);
        assert_eq!(dto.candidates[3].name, "Delta");
    }

    /// 测试用服务器本机绝对路径（Windows/Linux 都能通过 `is_absolute`）。
    fn test_abs_path(relative: &str) -> String {
        #[cfg(windows)]
        {
            format!(r"D:\Media\{relative}")
        }
        #[cfg(not(windows))]
        {
            format!("/mnt/media/{relative}")
        }
    }

    #[test]
    fn mpls_param_accepts_frontend_number_and_string_forms() {
        use serde_json::json;
        assert_eq!(normalize_mpls_param(None).unwrap(), None);
        assert_eq!(normalize_mpls_param(Some(json!(null))).unwrap(), None);
        assert_eq!(normalize_mpls_param(Some(json!(""))).unwrap(), None);
        // 抓取页 `sourceMpls: number`（`00001.mpls` → 1）与标题表 raw 字符串都接受。
        assert_eq!(
            normalize_mpls_param(Some(json!(1))).unwrap().as_deref(),
            Some("1")
        );
        assert_eq!(
            normalize_mpls_param(Some(json!(800))).unwrap().as_deref(),
            Some("800")
        );
        assert_eq!(
            normalize_mpls_param(Some(json!("00800.mpls")))
                .unwrap()
                .as_deref(),
            Some("00800.mpls")
        );
        // 负数/小数/对象等非法类型明确拒绝（不猜测）。
        assert!(normalize_mpls_param(Some(json!(-1))).is_err());
        assert!(normalize_mpls_param(Some(json!(1.5))).is_err());
        assert!(normalize_mpls_param(Some(json!({"id": 1}))).is_err());
    }

    #[test]
    fn scan_dto_validates_source_before_touching_disk() {
        let error = scan_dto("relative/path", None, false).unwrap_err();
        assert!(error.starts_with("[MPLS_SOURCE_INVALID]"), "got: {error}");
    }

    #[test]
    fn ocr_dto_validates_count_and_language_before_ocr() {
        let missing_image = test_abs_path("none.png");
        let error = ocr_dto(&missing_image, 0, None, None).unwrap_err();
        assert!(error.starts_with("[OCR_INPUT_INVALID]"), "got: {error}");
        let error = ocr_dto(&missing_image, 3, Some("fr-FR"), None).unwrap_err();
        assert!(
            error.starts_with("[OCR_LANGUAGE_UNSUPPORTED]"),
            "got: {error}"
        );
    }

    #[test]
    fn engine_param_parsing_is_case_insensitive_and_strict() {
        assert_eq!(OcrEngineChoice::parse(None).unwrap(), OcrEngineChoice::Auto);
        assert_eq!(
            OcrEngineChoice::parse(Some("")).unwrap(),
            OcrEngineChoice::Auto
        );
        assert_eq!(
            OcrEngineChoice::parse(Some(" AUTO ")).unwrap(),
            OcrEngineChoice::Auto
        );
        assert_eq!(
            OcrEngineChoice::parse(Some("Windows")).unwrap(),
            OcrEngineChoice::Windows
        );
        assert_eq!(
            OcrEngineChoice::parse(Some("paddle")).unwrap(),
            OcrEngineChoice::Paddle
        );
        let error = OcrEngineChoice::parse(Some("tesseract")).unwrap_err();
        assert!(
            error.starts_with("[OCR_ENGINE_UNSUPPORTED]"),
            "got: {error}"
        );
        assert!(error.contains("auto"), "got: {error}");
        assert!(error.contains("paddle"), "got: {error}");
    }

    struct WindowsOcrStub(Option<&'static str>);

    impl crate::deps::smoke::CommandRunner for WindowsOcrStub {
        fn run_version(
            &self,
            _exe: &std::path::Path,
            args: &[&str],
            _timeout: Duration,
        ) -> std::io::Result<crate::deps::smoke::CommandOutput> {
            let response = self.0.expect("不应启动 Windows OCR");
            let output = args.windows(2).find(|pair| pair[0] == "-OutputPath").unwrap()[1];
            std::fs::write(output, response).unwrap();
            Ok(crate::deps::smoke::CommandOutput {
                status_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn explicit_engines_and_invalid_input_never_fall_back() {
        let root = TempDir::new("chapter-engine-select");
        let mut ocr_env = ocr::OcrEnv::for_test(Some(root.path().join("cache")));
        let image = root.write("menu.png", b"not-a-real-image");
        let image_text = image.to_str().unwrap();

        let error = ocr_dto_with(
            image_text,
            3,
            None,
            Some("paddle"),
            &ocr_env,
            &WindowsOcrStub(None),
            |_| Err(coded(codes::OCR_PADDLE_MODELS_MISSING, "缺少模型")),
        )
        .unwrap_err();
        assert!(error.starts_with("[OCR_PADDLE_MODELS_MISSING]"), "{error}");

        let expected = if cfg!(windows) {
            "[OCR_POWERSHELL_NOT_FOUND]"
        } else {
            ocr_env.powershell_override = Some(root.write("powershell.exe", b"stub"));
            "[OCR_ENGINE_UNAVAILABLE]"
        };
        let error = ocr_dto_with(
            image_text,
            3,
            None,
            Some("windows"),
            &ocr_env,
            &WindowsOcrStub(None),
            |_| panic!("显式 Windows 不应运行 Paddle"),
        )
        .unwrap_err();
        assert!(error.starts_with(expected), "{error}");

        let error = ocr_dto_with(
            &test_abs_path("missing.png"),
            3,
            None,
            Some("bogus"),
            &ocr_env,
            &WindowsOcrStub(None),
            |_| panic!("无效引擎不应运行 Paddle"),
        )
        .unwrap_err();
        assert!(error.starts_with("[OCR_ENGINE_UNSUPPORTED]"), "{error}");
    }

    #[test]
    fn auto_only_falls_back_on_windows_and_only_for_paddle_failures() {
        let root = TempDir::new("chapter-ocr-auto");
        let image = root.write("menu.png", b"stub");
        let mut ocr_env = ocr::OcrEnv::for_test(Some(root.path().join("cache")));
        ocr_env.powershell_override = Some(root.write("powershell.exe", b"stub"));
        ocr_env.script_override = Some(root.write("win-ocr.ps1", b"stub"));
        let response = r#"{"ok":true,"language":"ja","width":640,"height":480,"lines":[{"text":"1 Opening","words":[]}]}"#;

        for (code, can_fallback, warn) in [
            (codes::OCR_ENGINE_UNAVAILABLE, true, false),
            (codes::OCR_PADDLE_MODELS_MISSING, true, false),
            (codes::OCR_PADDLE_MODELS_INVALID, true, true),
            (codes::OCR_PADDLE_MODELS_OVERRIDE_INVALID, true, true),
            (codes::OCR_PADDLE_ENGINE_FAILED, true, true),
            (codes::OCR_IMAGE_INVALID, false, false),
        ] {
            let expected_fallback = cfg!(windows) && can_fallback;
            let runner = WindowsOcrStub(expected_fallback.then_some(response));
            let error = coded(code, "Paddle 诊断");
            let result = ocr_dto_with(
                image.to_str().unwrap(),
                1,
                Some("ja-JP"),
                Some("auto"),
                &ocr_env,
                &runner,
                |language| {
                    assert_eq!(language, "ja");
                    Err(error.clone())
                },
            );
            if expected_fallback {
                let dto = result.unwrap();
                assert_eq!(dto.engine, "windows");
                assert_eq!(dto.candidates[0].name, "Opening");
                let json = serde_json::to_value(&dto).unwrap();
                if warn {
                    let fallback = dto.fallback.as_ref().expect("explicit engine fallback");
                    assert_eq!(fallback.from, "paddle");
                    assert_eq!(fallback.code, code);
                    assert_eq!(json["fallback"]["warningIndex"], fallback.warning_index);
                    assert!(dto.warnings[fallback.warning_index].contains(code));
                } else {
                    assert!(json.get("fallback").is_none());
                }
                assert_eq!(dto.warnings.iter().any(|warning| warning.contains(code)), warn);
            } else {
                assert_eq!(result.unwrap_err(), error);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn auto_reports_both_diagnostics_when_windows_is_unavailable() {
        let root = TempDir::new("chapter-ocr-no-engine");
        let image = root.write("menu.png", b"stub");
        let env = ocr::OcrEnv::for_test(Some(root.path().join("cache")));
        let error = ocr_dto_with(
            image.to_str().unwrap(),
            1,
            None,
            None,
            &env,
            &WindowsOcrStub(None),
            |_| Err(coded(codes::OCR_PADDLE_MODELS_MISSING, "模型未安装")),
        )
        .unwrap_err();
        assert!(error.starts_with("[OCR_POWERSHELL_NOT_FOUND]"), "{error}");
        assert!(error.contains("[OCR_PADDLE_MODELS_MISSING]"), "{error}");
    }

    #[cfg(not(feature = "ocr"))]
    #[test]
    fn disabled_build_rejects_install_before_acquiring_token() {
        let error = chapter_ocr_install_models().unwrap_err();
        assert!(error.starts_with("[OCR_ENGINE_UNAVAILABLE]"), "{error}");
        assert!(paddle_install_lock().is_none());
    }

    #[test]
    fn apply_dto_validates_mkv_and_chapters_before_process() {
        let root = TempDir::new("chapter-apply-dto-missing");
        let missing = root.path().join("movie.mkv");
        let error = apply_dto(
            missing.to_str().unwrap(),
            &[ChapterInputDto {
                name: "Opening".to_string(),
                start_ns: 0,
            }],
        )
        .unwrap_err();
        assert!(error.starts_with("[MKV_NOT_FOUND]"), "got: {error}");

        let root = TempDir::new("chapter-apply-dto");
        let mkv = root.write("movie.mkv", b"stub");
        let error = apply_dto(
            mkv.to_str().unwrap(),
            &[
                ChapterInputDto {
                    name: "Opening".to_string(),
                    start_ns: 10,
                },
                ChapterInputDto {
                    name: "Bad".to_string(),
                    start_ns: 10,
                },
            ],
        )
        .unwrap_err();
        assert!(error.starts_with("[CHAPTER_TIME_INVALID]"), "got: {error}");
    }

    #[cfg(unix)]
    fn mark_executable(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(not(unix))]
    fn mark_executable(_path: &std::path::Path) {}

    #[test]
    fn managed_pair_is_checked_before_discovery_or_execution() {
        let Some(spec) = crate::deps::manifest::mkvtoolnix_spec() else {
            return;
        };
        let root = TempDir::new("chapter-managed");
        let deps = root.mkdir("deps");
        for name in [apply::MKVPROPEDIT_EXE, split::MKVMERGE_EXE] {
            mark_executable(&root.write(&format!("deps/{}/{name}", spec.target), b"corrupt"));
        }
        let mut env = apply::MkvpropeditEnv::for_test(vec![], vec![]);
        env.deps_roots.push((deps, apply::MkvpropeditSource::AppDeps));
        let status = tool_status_with(&env);
        assert!(!status.available && !status.mkvmerge_available);
        assert!(status.message.contains("[MKVTOOLNIX_DAMAGED]"));
        let other = root.mkdir("existing");
        for name in [apply::MKVPROPEDIT_EXE, split::MKVMERGE_EXE] {
            mark_executable(&root.write(&format!("existing/{name}"), b"external"));
        }
        env.configured_directory = Some(other);
        let status = tool_status_with(&env);
        assert!(status.available && status.mkvmerge_available);
    }

    #[test]
    fn tool_directory_persists_rejects_bad_replacements_and_resets() {
        use blushift_core::chapter::apply::MkvpropeditEnv;
        use blushift_core::platform::paths::{EnvMap, OsFamily, PlatformPaths};

        let root = TempDir::new("chapter-tool-directory");
        let vars = EnvMap::default();
        let paths = PlatformPaths::resolve(OsFamily::current(), &vars, root.path());
        let selected = root.mkdir("MKV 工具");
        let status = || {
            let mut env = apply::MkvpropeditEnv::for_test(vec![], vec![]);
            env.configured_directory =
                MkvpropeditEnv::from_platform_paths(&paths, &vars).configured_directory;
            env.deps_roots.push((
                paths.portable_deps_dir(),
                apply::MkvpropeditSource::PortableDeps,
            ));
            tool_status_with(&env)
        };
        for exe in [apply::MKVPROPEDIT_EXE, split::MKVMERGE_EXE] {
            mark_executable(&root.write(&format!("MKV 工具/{exe}"), b"stub"));
            mark_executable(&root.write(&format!("data/deps/mkvtoolnix/99.0/{exe}"), b"stub"));
        }
        tool_directory::set(&paths, selected.to_str()).unwrap();
        let saved = status();
        assert_eq!(saved.configured_directory.as_deref(), selected.to_str());
        assert_eq!(saved.tool_source.as_deref(), Some("configured_directory"));
        assert_eq!(
            saved.mkvmerge_source.as_deref(),
            Some("configured_directory")
        );
        assert_eq!(
            serde_json::to_value(&saved).unwrap()["configuredDirectory"],
            selected.to_str().unwrap()
        );

        let partial = root.mkdir("partial");
        mark_executable(&root.write(&format!("partial/{}", split::MKVMERGE_EXE), b"stub"));
        for invalid in ["", "relative", partial.to_str().unwrap()] {
            let error = tool_directory::set(&paths, Some(invalid)).unwrap_err();
            assert!(error.starts_with("[MKVTOOLNIX_DIRECTORY_INVALID]"));
        }
        mark_executable(&root.write(&format!("partial/{}", apply::MKVPROPEDIT_EXE), b""));
        assert!(tool_directory::set(&paths, partial.to_str()).is_err());
        assert_eq!(status(), saved);

        std::fs::remove_file(selected.join(split::MKVMERGE_EXE)).unwrap();
        let fallback = status();
        assert_eq!(fallback.configured_directory.as_deref(), selected.to_str());
        assert_eq!(fallback.tool_source.as_deref(), Some("portable_deps"));
        assert_eq!(fallback.mkvmerge_source.as_deref(), Some("portable_deps"));
        assert!(fallback.message.contains("已恢复自动查找"));

        mark_executable(&root.write(&format!("partial/{}", apply::MKVPROPEDIT_EXE), b"stub"));
        tool_directory::set(&paths, partial.to_str()).unwrap();
        assert_eq!(status().configured_directory.as_deref(), partial.to_str());
        tool_directory::set(&paths, None).unwrap();
        tool_directory::set(&paths, None).unwrap();
        let automatic = status();
        assert_eq!(automatic.tool_source.as_deref(), Some("portable_deps"));
        let cleared = serde_json::to_value(automatic).unwrap();
        assert_eq!(
            cleared.get("configuredDirectory"),
            Some(&serde_json::Value::Null)
        );
    }

    #[test]
    fn tool_status_reports_found_tool_with_source() {
        let root = TempDir::new("chapter-tool-found");
        let tool = root.write("mkvpropedit.exe", b"stub");
        mark_executable(&tool);
        let mut env = apply::MkvpropeditEnv::for_test(Vec::new(), Vec::new());
        env.override_path = Some(tool.clone());
        let status = tool_status_with(&env);
        assert!(status.available);
        assert_eq!(
            status.tool_path.as_deref(),
            Some(tool.to_str().unwrap()),
            "工具路径应回显"
        );
        assert_eq!(status.tool_source.as_deref(), Some("env_override"));
        assert_eq!(status.tool_source_label.as_deref(), Some("环境变量"));
        assert_eq!(status.download_url, apply::MKVTOOLNIX_DOWNLOAD_URL);
        assert!(status.message.contains("环境变量"), "{}", status.message);
        assert!(!status.message.starts_with('['), "{}", status.message);
    }

    #[test]
    fn tool_status_reports_both_registry_tools() {
        let root = TempDir::new("chapter-tool-registry");
        let propedit = root.write(
            &format!("Custom MKVToolNix/{}", apply::MKVPROPEDIT_EXE),
            b"stub",
        );
        let merge = root.write(
            &format!("Custom MKVToolNix/{}", split::MKVMERGE_EXE),
            b"stub",
        );
        mark_executable(&propedit);
        mark_executable(&merge);
        let mut env = apply::MkvpropeditEnv::for_test(Vec::new(), Vec::new());
        env.registry_dirs
            .push(root.path().join("Custom MKVToolNix"));

        let status = tool_status_with(&env);
        assert!(status.available, "{}", status.message);
        assert!(status.mkvmerge_available, "{}", status.message);
        assert_eq!(status.tool_path.as_deref(), propedit.to_str());
        assert_eq!(status.mkvmerge_path.as_deref(), merge.to_str());
        assert_eq!(status.tool_source.as_deref(), Some("registry"));
        assert_eq!(status.mkvmerge_source.as_deref(), Some("registry"));
        assert_eq!(status.tool_source_label.as_deref(), Some("Windows 注册表"));
        assert_eq!(
            status.mkvmerge_source_label.as_deref(),
            Some("Windows 注册表")
        );
    }

    #[test]
    fn tool_status_reports_missing_tool_with_install_hint() {
        let env = apply::MkvpropeditEnv::for_test(Vec::new(), Vec::new());
        let status = tool_status_with(&env);
        assert!(!status.available);
        assert!(status.tool_path.is_none());
        assert!(status.tool_source.is_none());
        assert!(status.tool_source_label.is_none());
        assert!(!status.mkvmerge_available);
        assert!(status.mkvmerge_path.is_none());
        assert!(status.mkvmerge_source.is_none());
        assert!(status.mkvmerge_source_label.is_none());
        assert_eq!(status.download_url, apply::MKVTOOLNIX_DOWNLOAD_URL);
        assert!(
            status.message.starts_with("[MKVPROPEDIT_NOT_FOUND]"),
            "got: {}",
            status.message
        );
        assert!(
            status.message.contains(apply::MKVTOOLNIX_DOWNLOAD_URL),
            "got: {}",
            status.message
        );
        assert!(
            status.message.contains("[MKVMERGE_NOT_FOUND]"),
            "got: {}",
            status.message
        );
    }

    #[test]
    fn tool_status_reports_mkvmerge_with_source_and_keeps_propedit_contract() {
        let root = TempDir::new("chapter-tool-merge");
        let propedit = root.write("MKVToolNix/mkvpropedit.exe", b"stub");
        let merge = root.write("MKVToolNix/mkvmerge.exe", b"stub");
        mark_executable(&propedit);
        mark_executable(&merge);
        let mut env = apply::MkvpropeditEnv::for_test(Vec::new(), Vec::new());
        env.override_path = Some(propedit);
        let mut merge_env = split::MkvmergeEnv::for_test(Vec::new(), Vec::new());
        merge_env.override_path = Some(merge.clone());
        let status = tool_status_with_envs(&env, &merge_env);
        assert!(status.available, "{}", status.message);
        assert!(status.mkvmerge_available, "{}", status.message);
        assert_eq!(
            status.mkvmerge_path.as_deref(),
            Some(merge.to_str().unwrap())
        );
        assert_eq!(status.mkvmerge_source.as_deref(), Some("env_override"));
        assert_eq!(status.mkvmerge_source_label.as_deref(), Some("环境变量"));
        assert!(
            status.message.contains("mkvmerge 可用"),
            "got: {}",
            status.message
        );
        assert!(!status.message.starts_with('['), "{}", status.message);
    }

    #[test]
    fn tool_status_without_mkvmerge_keeps_propedit_available_and_explains_split_tool() {
        let root = TempDir::new("chapter-tool-merge-missing");
        let propedit = root.write("MKVToolNix/mkvpropedit.exe", b"stub");
        mark_executable(&propedit);
        let mut env = apply::MkvpropeditEnv::for_test(Vec::new(), Vec::new());
        env.override_path = Some(propedit);
        let status = tool_status_with(&env);
        assert!(status.available, "{}", status.message);
        assert!(!status.mkvmerge_available);
        assert!(status.mkvmerge_path.is_none());
        assert!(
            status.message.starts_with("mkvpropedit 可用"),
            "got: {}",
            status.message
        );
        assert!(
            status.message.contains("[MKVMERGE_NOT_FOUND]"),
            "got: {}",
            status.message
        );
    }

    #[test]
    fn mkv_split_slot_holds_cancel_token_and_releases_cleanly() {
        let token = Arc::new(crate::deps::CancelToken::new());
        {
            let mut state = mkv_split_lock();
            assert!(state.is_none(), "测试不应留下未清理的分割槽位");
            *state = Some(token.clone());
        }
        {
            let state = mkv_split_lock();
            assert!(
                state.as_ref().is_some_and(|running| running.cancel()),
                "槽位中的令牌应可取消"
            );
        }
        assert!(token.is_cancelled());
        {
            let mut state = mkv_split_lock();
            *state = None;
        }
    }

    #[test]
    fn capture_without_player_returns_clear_error() {
        let player = PlayerState::default();
        let root = TempDir::new("chapter-capture");
        let env = ProbeEnv::for_test(root.path());
        let error = capture_menu_frame_with(&player, &env).unwrap_err();
        assert!(
            error.starts_with("[CHAPTER_PLAYER_NOT_RUNNING]"),
            "got: {error}"
        );
    }

    #[test]
    fn capture_flags_fall_back_until_one_succeeds() {
        let mut attempts = Vec::new();
        let flags = capture_with_flags(|flags| {
            attempts.push(flags.to_string());
            if flags == "window" {
                Err("error running command".to_string())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(flags, "video");
        assert_eq!(attempts, vec!["window", "video"]);
    }

    #[test]
    fn capture_reports_all_flag_failures() {
        let error =
            capture_with_flags(|_flags| Err("screenshot-to-file 失败".to_string())).unwrap_err();
        assert!(
            error.starts_with("[CHAPTER_CAPTURE_FAILED]"),
            "got: {error}"
        );
        assert!(error.contains("window"), "got: {error}");
        assert!(error.contains("video"), "got: {error}");
    }

    #[test]
    fn cache_dir_follows_env_and_cache_subdir() {
        let root = TempDir::new("chapter-cache");
        let env = ProbeEnv::for_test(root.path());
        assert_eq!(
            cache_dir_for_env(&env).unwrap(),
            root.path()
                .join("local")
                .join("Blushift")
                .join("cache")
                .join("chapter-menu")
        );
        // 便携布局回退。
        let mut portable = ProbeEnv::for_test(root.path());
        portable.local_app_data = None;
        assert_eq!(
            cache_dir_for_env(&portable).unwrap(),
            portable
                .portable_data_dir()
                .join("cache")
                .join("chapter-menu")
        );
    }

    #[test]
    fn scan_dto_returns_mpls_timestamps_only() {
        let root = TempDir::new("chapter-scan-dto");
        let bytes = {
            let mut builder_bytes = Vec::new();
            // 复用 mpls 单测的合成器不公开：这里直接写一个最小的真实结构（1 item/2 marks）。
            let playlist_start = 40u32;
            let item_in: u32 = 45_000; // 1s
            let item_out: u32 = 45_000 * 10; // 10s
            let mut item_payload = Vec::new();
            item_payload.extend_from_slice(b"00003");
            item_payload.extend_from_slice(b"M2TS");
            item_payload.extend_from_slice(&0x0001u16.to_be_bytes());
            item_payload.push(0);
            item_payload.extend_from_slice(&item_in.to_be_bytes());
            item_payload.extend_from_slice(&item_out.to_be_bytes());
            item_payload.extend_from_slice(&[0u8; 8]);
            let mut playlist_section = Vec::new();
            playlist_section
                .extend_from_slice(&((6 + 2 + item_payload.len()) as u32).to_be_bytes());
            playlist_section.extend_from_slice(&0u16.to_be_bytes());
            playlist_section.extend_from_slice(&1u16.to_be_bytes());
            playlist_section.extend_from_slice(&0u16.to_be_bytes());
            playlist_section.extend_from_slice(&(item_payload.len() as u16).to_be_bytes());
            playlist_section.extend_from_slice(&item_payload);
            let mark_start = playlist_start as usize + playlist_section.len();
            let mut marks = Vec::new();
            marks.extend_from_slice(&(2u32 + 2 * 14).to_be_bytes());
            marks.extend_from_slice(&2u16.to_be_bytes());
            for (mark_type, seconds) in [(1u8, 1u32), (1u8, 5u32)] {
                marks.push(0);
                marks.push(mark_type);
                marks.extend_from_slice(&0u16.to_be_bytes());
                marks.extend_from_slice(&(seconds * 45_000).to_be_bytes());
                marks.extend_from_slice(&0xFFFFu16.to_be_bytes());
                marks.extend_from_slice(&0u32.to_be_bytes());
            }
            builder_bytes.extend_from_slice(b"MPLS");
            builder_bytes.extend_from_slice(b"0300");
            builder_bytes.extend_from_slice(&playlist_start.to_be_bytes());
            builder_bytes.extend_from_slice(&(mark_start as u32).to_be_bytes());
            builder_bytes.extend_from_slice(&0u32.to_be_bytes());
            builder_bytes.extend_from_slice(&[0u8; 20]);
            builder_bytes.extend_from_slice(&playlist_section);
            builder_bytes.extend_from_slice(&marks);
            builder_bytes
        };
        root.write("disc/BDMV/PLAYLIST/00800.mpls", &bytes);
        let source = root.path().join("disc");
        let dto = scan_dto(source.to_str().unwrap(), Some("800".into()), false).expect("scan dto");
        assert_eq!(dto.timestamp_source, "mpls");
        assert!(dto.embedded_names.is_empty());
        let expected = serde_json::to_value(&dto).unwrap();
        assert!(expected.get("embeddedNames").is_none());
        assert!(expected.get("trueHdTrackIds").is_none());
        let scan = chapter_scan_for_ipc(
            source.to_str().unwrap().into(),
            Some(800.into()),
            Some(true),
        )
        .unwrap();
        assert_eq!(serde_json::to_value(scan).unwrap(), expected);
        assert_eq!(dto.playlist_id.as_deref(), Some("00800"));
        assert_eq!(dto.playitem_count, 1);
        assert!(!dto.multi_segment);
        assert_eq!(dto.chapters.len(), 2);
        assert_eq!(dto.chapters[0].start_ns, 0);
        assert_eq!(dto.chapters[1].start_ns, 4_000_000_000);
        assert_eq!(dto.total_duration_ns, 9_000_000_000);
        assert_eq!(dto.marks_total, 2);
        assert_eq!(dto.marks_ignored, 0);
    }
}
