//! Lossless MKV splitting. Video and regular audio stay in mkvmerge. For embedded FLAC,
//! the shared runner cuts decoded samples once on actual media boundaries and re-encodes
//! losslessly. Timed subtitles spanning a cut are clipped to both local timelines.
//!
//! Paths and ranges are validated before any tool starts. A known source duration
//! bounds the plan, with tolerance for the final playlist end. The source is never
//! an output. Windows path comparisons ignore case, while POSIX retains it.
//!
//! Tools work inside a private directory next to the targets. A guard cleans up
//! intermediate files on completion, cancellation or failure. All parts are checked
//! before publication. Each rename is atomic on the output volume. An explicit
//! overwrite backs up that file first and attempts restoration if the move fails.

mod audio;
mod matroska;
mod pgs;
mod pipeline;
mod sidecar;
mod subtitles;
mod timeline;
mod truehd;
mod vlc;

pub use vlc::vlc_start_for_mkv;

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::platform::paths::{EnvMap, OsFamily, PlatformPaths};
use crate::platform::tools::{self, Tool, ToolEnv, ToolSource};

use super::apply;
use super::{coded, codes};

pub use super::apply::MkvpropeditSource as MkvmergeSource;
pub use crate::platform::tools::MKVMERGE_ENV_OVERRIDE;

/// mkvmerge executable name (Windows).
#[cfg(windows)]
pub const MKVMERGE_EXE: &str = "mkvmerge.exe";
/// mkvmerge executable name (Linux distribution package).
#[cfg(not(windows))]
pub const MKVMERGE_EXE: &str = "mkvmerge";
/// Alternate spelling for the explicit override.
pub const MKVMERGE_ENV_OVERRIDE_PATH: &str = Tool::MkvMerge.env_override();
/// Maximum output segments per split (protects against accidental huge arrays).
pub const MAX_SPLIT_SEGMENTS: usize = 200;
/// Maximum ranges per segment (non-contiguous ranges are joined with `+`).
pub const MAX_SPLIT_RANGES_PER_SEGMENT: usize = 64;
/// mkvmerge timeout: a 40 GB remux on a slow HDD can take minutes; one hour is generous.
pub const MKVMERGE_TIMEOUT: Duration = Duration::from_secs(3600);
/// Progress event name (payload = [`MkvSplitProgressDto`]).
pub const MKV_SPLIT_PROGRESS_EVENT: &str = "mkvsplit://progress";
/// EOF tolerance for the final range end relative to the source MKV duration.
pub const EOF_TOLERANCE_NS: u64 = 500_000_000;

const MAX_FILE_NAME_CHARS: usize = 200;
/// Windows `CreateProcess` command line limit is ~32767 UTF-16 units; keep a safe budget for
/// the `parts:` spec so it fails clearly instead of with an obscure OS error 206.
const MAX_PARTS_SPEC_CHARS: usize = 20_000;
const MAX_WARNING_LINES: usize = 100;
const MAX_WARNING_CHARS: usize = 500;
const MAX_STREAM_CAPTURE_BYTES: usize = 64 * 1024;
const MAX_STREAM_LINE_BYTES: usize = 16 * 1024;
const STREAM_DRAIN_GRACE: Duration = Duration::from_secs(2);
const MAX_ERROR_EXCERPT_CHARS: usize = 2000;

// ---------------------------------------------------------------------------
// Tool discovery
// ---------------------------------------------------------------------------

/// A located mkvmerge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkvmergeLocation {
    pub path: PathBuf,
    pub source: MkvmergeSource,
}

/// mkvmerge discovery environment (injectable; unit tests never touch real installs).
#[derive(Debug, Clone)]
pub struct MkvmergeEnv {
    pub override_path: Option<PathBuf>,
    pub configured_directory: Option<PathBuf>,
    pub program_dirs: Vec<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    pub deps_roots: Vec<(PathBuf, MkvmergeSource)>,
    /// MKVToolNix installer directories from the Windows registry (last fallback).
    pub registry_dirs: Vec<PathBuf>,
    /// Resolved by the same environment as CD tools. Only required for FLAC.
    pub flac_path: Option<PathBuf>,
}

impl MkvmergeEnv {
    /// Production environment (includes Windows installer registry candidates).
    pub fn from_process() -> Self {
        let paths = PlatformPaths::from_process();
        let env = EnvMap::from_process();
        let mut snapshot = Self::from_platform_paths(&paths, &env);
        if snapshot.override_path.is_none() {
            snapshot.registry_dirs = tools::windows_registry_install_dirs(Tool::MkvMerge);
        }
        snapshot
    }

    /// Build from an existing [`PlatformPaths`] + env snapshot without reading the registry.
    pub fn from_platform_paths(paths: &PlatformPaths, env: &EnvMap) -> Self {
        let tools = ToolEnv::from_platform_paths(paths, env);
        let search = tools.mkvtoolnix_search(Tool::MkvMerge);
        let flac_path = tools::find_tool(Tool::Flac, &tools).map(|tool| tool.path);
        Self {
            flac_path,
            override_path: search.override_path,
            configured_directory: search.configured_directory,
            program_dirs: search.program_dirs,
            path_dirs: search.path_dirs,
            deps_roots: search.deps_roots,
            registry_dirs: Vec::new(),
        }
    }

    /// Derive from an existing mkvpropedit environment (same MKVToolNix install layout).
    ///
    /// An explicit override only reuses the directory: a `...\mkvpropedit.exe` override maps
    /// to the sibling `mkvmerge.exe` and never mistakes mkvpropedit for mkvmerge.
    pub fn from_propedit_env(env: &apply::MkvpropeditEnv) -> Self {
        Self {
            override_path: env
                .override_path
                .as_ref()
                .map(|path| path.with_file_name(MKVMERGE_EXE)),
            configured_directory: env.configured_directory.clone(),
            program_dirs: env.program_dirs.clone(),
            path_dirs: env.path_dirs.clone(),
            deps_roots: env.deps_roots.clone(),
            registry_dirs: env.registry_dirs.clone(),
            flac_path: tools::find_in_path(
                &Tool::Flac.exe_names(OsFamily::current()),
                &env.path_dirs,
            ),
        }
    }

    /// Test / injection environment (no real env vars).
    pub fn for_test(program_dirs: Vec<PathBuf>, path_dirs: Vec<PathBuf>) -> Self {
        Self {
            flac_path: tools::find_in_path(&Tool::Flac.exe_names(OsFamily::current()), &path_dirs),
            override_path: None,
            configured_directory: None,
            program_dirs,
            path_dirs,
            deps_roots: Vec::new(),
            registry_dirs: Vec::new(),
        }
    }
}

/// Header-only inspection for dry runs. Actual subtitle overlap and video
/// boundaries are checked when the split starts.
pub fn split_track_ids(source: &Path) -> Result<(Vec<usize>, Vec<usize>), String> {
    pipeline::ids(source)
}

/// Inspect the payload of an already bounded Matroska Tracks element. A
/// missing/unsupported table must not prevent reading the file's chapters.
pub fn split_track_ids_from_table(table: &[u8]) -> Option<(Vec<usize>, Vec<usize>)> {
    matroska::parse_tracks(table)
        .ok()
        .map(|tracks| pipeline::selected(&tracks))
}

/// Read the three groups from one bounded track table. A_TRUEHD does not
/// identify whether the stream carries Atmos extensions.
pub struct SplitTracks {
    pub flac: Vec<usize>,
    pub subtitles: Vec<usize>,
    pub true_hd: Vec<usize>,
}

impl SplitTracks {
    fn collect(tracks: &[matroska::Track]) -> Self {
        let (flac, subtitles) = pipeline::selected(tracks);
        let true_hd = tracks
            .iter()
            .filter(|t| t.true_hd())
            .map(|t| t.id)
            .collect();
        Self {
            flac,
            subtitles,
            true_hd,
        }
    }

    pub fn inspect(source: &Path) -> Result<Self, String> {
        Ok(Self::collect(&matroska::header(source)?.tracks))
    }

    pub fn from_table(table: &[u8]) -> Option<Self> {
        matroska::parse_tracks(table)
            .ok()
            .map(|tracks| Self::collect(&tracks))
    }
}

/// Use only the selected MKVToolNix installation, including the root launcher
/// on managed Linux. Never search next to a user-supplied movie.
pub fn mkvextract_for(merge: &Path) -> Option<PathBuf> {
    let path = merge.with_file_name(if cfg!(windows) {
        "mkvextract.exe"
    } else {
        "mkvextract"
    });
    (path.is_absolute()
        && tools::is_executable(&path)
        && path.metadata().is_ok_and(|m| m.len() > 0))
    .then_some(path)
}

/// Locate mkvmerge; returns a structured error with install hints when missing.
pub fn resolve_mkvmerge(env: &MkvmergeEnv) -> Result<MkvmergeLocation, String> {
    if let Some((path, source, _)) = tools::find_mkvtoolnix(
        (Tool::MkvMerge, OsFamily::current()),
        env.override_path.as_deref(),
        env.configured_directory.as_deref(),
        &env.program_dirs,
        &env.path_dirs,
        &env.deps_roots,
        || tools::find_in_path(&[MKVMERGE_EXE], &env.registry_dirs),
    ) {
        return Ok(MkvmergeLocation { path, source });
    }
    if let Some(override_path) = env.override_path.as_ref() {
        return Err(coded(
            codes::MKVMERGE_NOT_FOUND,
            format!(
                "{MKVMERGE_ENV_OVERRIDE} / {MKVMERGE_ENV_OVERRIDE_PATH}={} 不存在、不是文件或（Unix）没有执行位：配置错误时不静默回退",
                override_path.display()
            ),
        ));
    }
    let mut searched: Vec<String> = Vec::new();
    for program_dir in &env.program_dirs {
        searched.push(
            program_dir
                .join("MKVToolNix")
                .join(MKVMERGE_EXE)
                .display()
                .to_string(),
        );
    }
    searched.push(format!("PATH 中的 {MKVMERGE_EXE}"));
    if cfg!(not(windows)) {
        for raw in apply::LINUX_BIN_DIRS {
            searched.push(PathBuf::from(raw).join(MKVMERGE_EXE).display().to_string());
        }
    }
    for (deps_root, _) in &env.deps_roots {
        searched.push(
            deps_root
                .join("mkvtoolnix")
                .join(MKVMERGE_EXE)
                .display()
                .to_string(),
        );
    }
    if !env.registry_dirs.is_empty() {
        searched.push(ToolSource::Registry.label().to_string());
    }
    #[cfg(windows)]
    let deps_hint = "或把 mkvmerge.exe 放到 deps\\mkvtoolnix\\ 后重试";
    #[cfg(not(windows))]
    let deps_hint =
        "或把 mkvmerge 放到 deps/mkvtoolnix/ 后重试（Debian/Ubuntu: `sudo apt install mkvtoolnix`）";
    Err(coded(
        codes::MKVMERGE_NOT_FOUND,
        format!(
            "未找到 {MKVMERGE_EXE}（已查：{}）。请安装 MKVToolNix（{}），{deps_hint}；\
             MKV 无损按时间分割需要 mkvmerge",
            searched.join("；"),
            apply::MKVTOOLNIX_DOWNLOAD_URL
        ),
    ))
}

// ---------------------------------------------------------------------------
// DTOs (camelCase; compatible with existing frontend command contracts)
// ---------------------------------------------------------------------------

/// One split time range (`end_ns = None` = until end-of-file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitRangeInputDto {
    pub start_ns: u64,
    pub end_ns: Option<u64>,
}

/// One output segment: file name + one or more (`+`-merged) ranges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitSegmentInputDto {
    pub file_name: String,
    pub ranges: Vec<SplitRangeInputDto>,
}

/// Shared by older plans with no field, direct CLI cuts and chapter review.
/// Only a detected TrueHD track can trigger the extra processing.
pub const fn default_true_hd_preroll() -> bool {
    true
}

/// `chapter_mkv_split` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvSplitRequestDto {
    pub source_mkv: String,
    pub output_dir: String,
    pub segments: Vec<SplitSegmentInputDto>,
    /// Optional MPLS playlist duration for diagnostics.
    #[serde(default)]
    pub total_duration_ns: Option<u64>,
    #[serde(default)]
    pub overwrite: bool,
    /// Copy the preceding TrueHD restart interval for decoder warm-up only.
    #[serde(default = "default_true_hd_preroll")]
    pub true_hd_preroll: bool,
}

/// One generated segment file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvSplitOutputFileDto {
    pub index: usize,
    pub file_name: String,
    pub path: String,
    pub size_bytes: u64,
    pub start_ns: u64,
    pub end_ns: Option<u64>,
    /// Planned duration from the requested source ranges, before keyframe alignment.
    pub duration_ns: Option<u64>,
    /// Segment Info from the generated MKV. Older results may only have the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_duration_ns: Option<u64>,
    /// Extra lead-in before the first picture. Omitted on ordinary splits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_hd_lead_ns: Option<u64>,
    /// VLC's seek target, just before the first picture. Do not apply to mpv.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vlc_start_ns: Option<u64>,
}

/// `chapter_mkv_split` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvSplitResultDto {
    pub job_id: String,
    pub source_mkv: String,
    pub output_dir: String,
    pub tool_path: String,
    pub tool_source: String,
    pub parts_spec: String,
    pub outputs: Vec<MkvSplitOutputFileDto>,
    /// Relative entries, in split order. Never counted as an episode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vlc_playlist_path: Option<String>,
    /// Number of separately cut FLAC tracks and rebuilt subtitle tracks.
    #[serde(default)]
    pub flac_track_count: usize,
    #[serde(default)]
    pub subtitle_track_count: usize,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
    pub message: String,
}

/// Split progress event (`mkvsplit://progress`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvSplitProgressDto {
    pub job_id: String,
    /// `preparing` / `splitting` / `finalizing` / `done` / `cancelled` / `error`.
    pub phase: String,
    /// 0.0..=100.0.
    pub percent: f64,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Pure validation / plan
// ---------------------------------------------------------------------------

/// Validated and normalised time range (adjacent contiguous ranges merged).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSplitRange {
    pub start_ns: u64,
    pub end_ns: Option<u64>,
}

/// Validated segment plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSplitSegment {
    pub index: usize,
    pub file_name: String,
    pub target_path: PathBuf,
    pub ranges: Vec<PlannedSplitRange>,
}

impl PlannedSplitSegment {
    pub fn start_ns(&self) -> u64 {
        self.ranges.first().map(|range| range.start_ns).unwrap_or(0)
    }

    pub fn end_ns(&self) -> Option<u64> {
        self.ranges.last().and_then(|range| range.end_ns)
    }
}

/// Validated split plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkvSplitPlan {
    pub source_mkv: PathBuf,
    pub output_dir: PathBuf,
    pub segments: Vec<PlannedSplitSegment>,
    pub parts_spec: String,
    /// Playlist duration hint from the request.
    pub total_duration_ns: Option<u64>,
    pub source_duration_ns: Option<u64>,
    pub true_hd_preroll: bool,
}

/// Validate a request and build the `--split parts:` spec using read-only file access.
pub fn validate_and_build_plan(request: &MkvSplitRequestDto) -> Result<MkvSplitPlan, String> {
    let source_mkv = apply::validate_mkv_path(&request.source_mkv)?;
    let output_dir = validate_output_dir(&request.output_dir)?;

    if request.segments.is_empty() {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            "分段列表为空：至少需要一个输出分段",
        ));
    }
    if request.segments.len() > MAX_SPLIT_SEGMENTS {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!(
                "分段数量超限：{}（最多 {MAX_SPLIT_SEGMENTS}）",
                request.segments.len()
            ),
        ));
    }

    let source_duration_ns = read_mkv_duration_ns(&source_mkv);
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let mut existing_targets: Vec<String> = Vec::new();
    let mut planned_segments: Vec<PlannedSplitSegment> = Vec::with_capacity(request.segments.len());
    let mut previous_end: Option<u64> = None;
    let mut open_ended_seen = false;

    for (segment_index, segment) in request.segments.iter().enumerate() {
        let file_name = validate_file_name(&segment.file_name, segment_index)?;
        if !seen_names.insert(file_name.to_lowercase()) {
            return Err(coded(
                codes::MKV_SPLIT_INPUT_INVALID,
                format!(
                    "第 {} 个分段的文件名与其他分段重复（大小写不敏感）：{file_name}",
                    segment_index + 1
                ),
            ));
        }
        let target_path = output_dir.join(&file_name);
        if paths_conflict(&source_mkv, &target_path) {
            return Err(coded(
                codes::MKV_SPLIT_INPUT_INVALID,
                format!(
                    "输出文件与源 MKV 相同（绝不覆盖源文件）：{}",
                    target_path.display()
                ),
            ));
        }
        if existing_output(&target_path)? && !request.overwrite {
            existing_targets.push(file_name.clone());
        }

        if segment.ranges.is_empty() {
            return Err(coded(
                codes::MKV_SPLIT_INPUT_INVALID,
                format!("第 {} 个分段没有任何时间范围", segment_index + 1),
            ));
        }
        if segment.ranges.len() > MAX_SPLIT_RANGES_PER_SEGMENT {
            return Err(coded(
                codes::MKV_SPLIT_INPUT_INVALID,
                format!(
                    "第 {} 个分段的时间范围过多：{}（每段最多 {MAX_SPLIT_RANGES_PER_SEGMENT}）",
                    segment_index + 1,
                    segment.ranges.len()
                ),
            ));
        }

        let mut coalesced: Vec<PlannedSplitRange> = Vec::with_capacity(segment.ranges.len());
        for (range_index, range) in segment.ranges.iter().enumerate() {
            let label = format!("第 {} 段第 {} 个范围", segment_index + 1, range_index + 1);
            if open_ended_seen {
                return Err(coded(
                    codes::MKV_SPLIT_INPUT_INVALID,
                    format!("{label} 位于开放式结尾（endNs=null）之后：开放式范围必须是最后一个"),
                ));
            }
            if range.start_ns > apply::MAX_CHAPTER_START_NS {
                return Err(coded(
                    codes::MKV_SPLIT_INPUT_INVALID,
                    format!(
                        "{label} 起点超限（{} ns，上限 {} ns）",
                        range.start_ns,
                        apply::MAX_CHAPTER_START_NS
                    ),
                ));
            }
            if let Some(end_ns) = range.end_ns {
                if end_ns <= range.start_ns {
                    return Err(coded(
                        codes::MKV_SPLIT_INPUT_INVALID,
                        format!(
                            "{label} 终点必须大于起点（{} ns ≤ {} ns）",
                            end_ns, range.start_ns
                        ),
                    ));
                }
                if end_ns > apply::MAX_CHAPTER_START_NS {
                    return Err(coded(
                        codes::MKV_SPLIT_INPUT_INVALID,
                        format!(
                            "{label} 终点超限（{} ns，上限 {} ns）",
                            end_ns,
                            apply::MAX_CHAPTER_START_NS
                        ),
                    ));
                }
            }
            let is_last_range = segment_index + 1 == request.segments.len()
                && range_index + 1 == segment.ranges.len();
            validate_source_range(
                &label,
                range.start_ns,
                range.end_ns,
                source_duration_ns,
                is_last_range,
            )?;
            if let Some(previous) = previous_end {
                if range.start_ns < previous {
                    return Err(coded(
                        codes::MKV_SPLIT_INPUT_INVALID,
                        format!(
                            "{label} 与上一范围重叠/顺序错误（起点 {} ns < 上一终点 {} ns）",
                            range.start_ns, previous
                        ),
                    ));
                }
            }
            // Adjacent contiguous ranges inside one segment are merged.
            match coalesced.last_mut() {
                Some(last) if last.end_ns.is_some() && last.end_ns == Some(range.start_ns) => {
                    last.end_ns = range.end_ns;
                }
                _ => coalesced.push(PlannedSplitRange {
                    start_ns: range.start_ns,
                    end_ns: range.end_ns,
                }),
            }
            previous_end = range.end_ns;
            if range.end_ns.is_none() {
                open_ended_seen = true;
            }
        }

        planned_segments.push(PlannedSplitSegment {
            index: segment_index,
            file_name,
            target_path,
            ranges: coalesced,
        });
    }

    if !existing_targets.is_empty() {
        return Err(coded(
            codes::MKV_SPLIT_EXISTS,
            format!(
                "目标文件已存在（overwrite=false）：{}；如需覆盖请显式设置 overwrite=true",
                existing_targets.join("、")
            ),
        ));
    }

    let video_scale = matroska::header(&source_mkv)
        .ok()
        .filter(|h| h.tracks.iter().any(|t| t.kind == 1))
        .map_or(1, |h| h.scale);
    let parts_spec = build_parts_spec(&planned_segments, source_duration_ns, video_scale)?;

    // Single segment with open start and open end == whole-file copy: reject as a no-op.
    if parts_spec == "-" {
        return Err(coded(
            codes::MKV_SPLIT_NOOP,
            "单段分割覆盖整个文件（首尾均为开放式）：不做无意义的整文件复制；请提供至少一个明确终点或拆成多段",
        ));
    }

    Ok(MkvSplitPlan {
        source_mkv,
        output_dir,
        segments: planned_segments,
        parts_spec,
        total_duration_ns: request.total_duration_ns,
        true_hd_preroll: request.true_hd_preroll,
        source_duration_ns,
    })
}

fn validate_output_dir(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            "输出目录为空：请选择分割结果的保存目录",
        ));
    }
    if trimmed.contains('\0') {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            "输出目录包含 NUL：已拒绝",
        ));
    }
    if trimmed.chars().count() > apply::MAX_MKV_PATH_CHARS {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("输出目录过长（上限 {} 字符）", apply::MAX_MKV_PATH_CHARS),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("输出目录不能以 '-' 开头：{trimmed:?}"),
        ));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("输出目录必须是绝对路径：{trimmed:?}"),
        ));
    }
    if path.exists() {
        let metadata = std::fs::metadata(&path).map_err(|error| {
            coded(
                codes::MKV_SPLIT_INPUT_INVALID,
                format!("输出目录不可访问（{}）：{error}", path.display()),
            )
        })?;
        if !metadata.is_dir() {
            return Err(coded(
                codes::MKV_SPLIT_INPUT_INVALID,
                format!("输出目录已存在但不是目录：{}", path.display()),
            ));
        }
    }
    Ok(path)
}

fn validate_file_name(raw: &str, segment_index: usize) -> Result<String, String> {
    let label = format!("第 {} 个分段的文件名", segment_index + 1);
    let name = raw.trim();
    if name.is_empty() {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("{label}为空：请为每个分段指定输出文件名"),
        ));
    }
    if name.chars().count() > MAX_FILE_NAME_CHARS {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!(
                "{label}过长（{} 字符，上限 {MAX_FILE_NAME_CHARS}）：{name}",
                name.chars().count()
            ),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("{label}包含控制字符/NUL：已拒绝"),
        ));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("{label}不能包含路径分隔符（/ 或 \\）：{name}"),
        ));
    }
    if name == "." || name == ".." {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("{label}不能是 . 或 ..：{name}"),
        ));
    }
    if name
        .chars()
        .any(|character| matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("{label}包含 Windows 非法字符（< > : \" | ? *）：{name}"),
        ));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("{label}不能以点或空格结尾：{name:?}"),
        ));
    }
    if !name.to_ascii_lowercase().ends_with(".mkv") {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("{label}必须以 .mkv 结尾：{name}"),
        ));
    }
    Ok(name.to_string())
}

/// Read the duration advertised by the source MKV's Segment Info. This read is limited to
/// the file prefix so planning can stay local and process-free, even for large remuxes.
/// Missing, invalid, or later metadata leaves the source duration unknown.
pub fn read_mkv_duration_ns(source_mkv: &Path) -> Option<u64> {
    const HEADER_LIMIT: u64 = 256 * 1024;
    let mut header = Vec::new();
    std::fs::File::open(source_mkv)
        .ok()?
        .take(HEADER_LIMIT)
        .read_to_end(&mut header)
        .ok()?;

    let mut header = header.as_slice();
    let (id, ebml) = take_ebml_element(&mut header)?;
    if id != 0x1a45_dfa3 {
        return None;
    }
    let doc_type = find_ebml_element(ebml, 0x4282)?;
    if doc_type != b"matroska" && doc_type != b"webm" {
        return None;
    }
    let segment = find_ebml_element(header, 0x1853_8067)?;
    let mut info = find_ebml_element(segment, 0x1549_a966)?;
    let mut timestamp_scale = 1_000_000u64;
    let mut duration = None;
    while !info.is_empty() {
        let (id, data) = take_ebml_element(&mut info)?;
        match id {
            0x002a_d7b1 => {
                if data.is_empty() || data.len() > 8 {
                    return None;
                }
                timestamp_scale = data
                    .iter()
                    .fold(0, |value, &byte| (value << 8) | u64::from(byte));
            }
            0x4489 => {
                duration = Some(match data.len() {
                    4 => f64::from(f32::from_be_bytes(data.try_into().ok()?)),
                    8 => f64::from_be_bytes(data.try_into().ok()?),
                    _ => return None,
                });
            }
            _ => {}
        }
    }
    let duration_ns = (duration? * timestamp_scale as f64).round();
    (1.0..u64::MAX as f64)
        .contains(&duration_ns)
        .then_some(duration_ns as u64)
}

fn find_ebml_element(mut bytes: &[u8], wanted_id: u64) -> Option<&[u8]> {
    while let Some((id, data)) = take_ebml_element(&mut bytes) {
        if id == wanted_id {
            return Some(data);
        }
    }
    None
}

fn take_ebml_element<'a>(bytes: &mut &'a [u8]) -> Option<(u64, &'a [u8])> {
    let id = take_ebml_number(bytes, true)?;
    let mut size = take_ebml_number(bytes, false)?;
    // The Segment may extend past this prefix or use the EBML unknown-size marker.
    if id == 0x1853_8067 {
        size = size.min(bytes.len() as u64);
    }
    let (data, remainder) = bytes.split_at_checked(usize::try_from(size).ok()?)?;
    *bytes = remainder;
    Some((id, data))
}

fn take_ebml_number(bytes: &mut &[u8], is_id: bool) -> Option<u64> {
    let first = *bytes.first()?;
    let width = first.leading_zeros() as usize + 1;
    if width > (if is_id { 4 } else { 8 }) {
        return None;
    }
    let (encoded, remainder) = bytes.split_at_checked(width)?;
    *bytes = remainder;
    let marker = 0x80 >> (width - 1);
    let high = if is_id { first } else { first & (marker - 1) };
    let value = encoded[1..].iter().fold(u64::from(high), |value, &byte| {
        (value << 8) | u64::from(byte)
    });
    if !is_id && value == (1 << (7 * width)) - 1 {
        return Some(u64::MAX);
    }
    Some(value)
}

/// End passed to mkvmerge. A final end within the source's EOF tolerance can remain open.
pub fn split_parts_range_end(
    end_ns: Option<u64>,
    source_duration_ns: Option<u64>,
    is_last_range: bool,
) -> Option<u64> {
    end_ns.filter(|end| {
        !is_last_range
            || !source_duration_ns.is_some_and(|total| total.abs_diff(*end) <= EOF_TOLERANCE_NS)
    })
}

/// Check a range against the source MKV duration when its header provides one.
pub fn validate_source_range(
    label: &str,
    start_ns: u64,
    end_ns: Option<u64>,
    source_duration_ns: Option<u64>,
    is_last_range: bool,
) -> Result<(), String> {
    let Some(duration_ns) = source_duration_ns else {
        return Ok(());
    };
    let (boundary, time, reason) = if start_ns >= duration_ns {
        ("起点", start_ns, "已达到或超过")
    } else if let Some(end) = split_parts_range_end(end_ns, source_duration_ns, is_last_range)
        .filter(|end| *end > duration_ns)
    {
        ("终点", end, "超过")
    } else {
        return Ok(());
    };
    Err(coded(
        codes::MKV_SPLIT_INPUT_INVALID,
        format!(
            "{label}{boundary} {} {reason}源 MKV 时长 {}。请核对分割范围和源文件。",
            apply::format_chapter_time_ns(time),
            apply::format_chapter_time_ns(duration_ns),
        ),
    ))
}

/// Estimate the segment duration from the ranges passed to mkvmerge and the source EOF.
pub fn split_segment_duration_ns(
    ranges: impl IntoIterator<Item = (u64, Option<u64>)>,
    source_duration_ns: Option<u64>,
    is_last_segment: bool,
) -> Option<u64> {
    let mut ranges = ranges.into_iter().peekable();
    let mut duration_ns = 0u64;
    while let Some((start_ns, end_ns)) = ranges.next() {
        let is_last_range = is_last_segment && ranges.peek().is_none();
        let end_ns = split_parts_range_end(end_ns, source_duration_ns, is_last_range)
            .or(source_duration_ns)?;
        duration_ns = duration_ns.checked_add(end_ns.checked_sub(start_ns)?)?;
    }
    Some(duration_ns)
}

/// Identify the requested ranges and tool exit status when mkvmerge emitted no usable data.
pub fn split_output_diagnostic(
    segment_index: usize,
    ranges: impl IntoIterator<Item = (u64, Option<u64>)>,
    source_duration_ns: Option<u64>,
    playlist_duration_ns: Option<u64>,
    status_code: Option<i32>,
) -> String {
    let mut ranges = ranges.into_iter();
    let mut ranges_text = ranges
        .by_ref()
        .take(3)
        .map(|(start, end)| {
            let start = apply::format_chapter_time_ns(start);
            match end {
                Some(end) => format!("{start}-{}", apply::format_chapter_time_ns(end)),
                None => format!("{start} 至文件末尾"),
            }
        })
        .collect::<Vec<_>>()
        .join("、");
    if ranges.next().is_some() {
        ranges_text.push_str("…");
    }
    let status = status_code.map_or_else(|| "未知".to_string(), |code| code.to_string());
    let source_duration = source_duration_ns.map_or_else(
        || "，源 MKV 时长未知".to_string(),
        |total| format!("，源 MKV 时长 {}", apply::format_chapter_time_ns(total)),
    );
    let playlist_duration = playlist_duration_ns
        .filter(|total| *total > 0)
        .map(|total| {
            let time = apply::format_chapter_time_ns(total);
            format!("，播放列表时长提示 {time}")
        })
        .unwrap_or_default();
    format!(
        "mkvmerge 退出码 {status}。第 {} 段范围为 {ranges_text}{source_duration}{playlist_duration}。请检查范围是否超出源文件实际时长、范围内是否有关键帧，以及源文件与播放列表的时间轴是否一致。",
        segment_index + 1
    )
}

/// Build the `--split parts:` spec (without the `parts:` prefix).
fn build_parts_spec(
    segments: &[PlannedSplitSegment],
    source_duration_ns: Option<u64>,
    video_scale: u64,
) -> Result<String, String> {
    let mut spec = String::new();
    let segment_count = segments.len();
    for (segment_index, segment) in segments.iter().enumerate() {
        for (range_index, range) in segment.ranges.iter().enumerate() {
            let is_last_range =
                segment_index + 1 == segment_count && range_index + 1 == segment.ranges.len();
            let start = timeline::video_boundary(range.start_ns, video_scale);
            let end = split_parts_range_end(range.end_ns, source_duration_ns, is_last_range)
                .map(|ns| timeline::video_boundary(ns, video_scale));
            if end.is_some_and(|stop| stop <= start) {
                return Err(coded(
                    codes::MKV_SPLIT_INPUT_INVALID,
                    format!("第 {} 段的范围小于视频时间戳精度", segment_index + 1),
                ));
            }
            let start_text = if start == 0 {
                String::new()
            } else {
                apply::format_chapter_time_ns(start)
            };
            let end_text = end.map(apply::format_chapter_time_ns).unwrap_or_default();
            if !spec.is_empty() {
                spec.push(',');
            }
            if range_index > 0 {
                spec.push('+');
            }
            spec.push_str(&start_text);
            spec.push('-');
            spec.push_str(&end_text);
        }
    }
    let spec_chars = spec.chars().count();
    if spec_chars > MAX_PARTS_SPEC_CHARS {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!(
                "分割范围过多：parts 参数长度 {spec_chars} 超过安全上限 {MAX_PARTS_SPEC_CHARS} 字符\
                 （保守预算，兼容 Windows 命令行上限），请减少分段/范围数量"
            ),
        ));
    }
    Ok(spec)
}

/// Windows comparison form (lowercase, `\`, no `\\?\`, no trailing separator).
#[cfg(windows)]
fn normalize_path_for_compare(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(text.as_str());
    stripped.trim_end_matches('\\').to_lowercase()
}

/// POSIX comparison form (case preserved; only trailing `/` removed).
#[cfg(not(windows))]
fn normalize_path_for_compare(path: &Path) -> String {
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Whether two paths point at the same file (lexical normalisation + canonicalisation).
fn paths_conflict(left: &Path, right: &Path) -> bool {
    if normalize_path_for_compare(left) == normalize_path_for_compare(right) {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => {
            normalize_path_for_compare(&left) == normalize_path_for_compare(&right)
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Progress parsing
// ---------------------------------------------------------------------------

/// Parse a mkvmerge progress line (`Progress: 42%` / `进度: 42%` / carriage-return lines).
pub fn parse_mkvmerge_progress(line: &str) -> Option<u8> {
    let mut found: Option<u8> = None;
    for part in line.split(['\r', '\n']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let rest = if let Some(index) = lower.find("progress:") {
            Some(&trimmed[index + "progress:".len()..])
        } else if let Some(index) = trimmed.find("进度:") {
            Some(&trimmed[index + "进度:".len()..])
        } else if let Some(index) = trimmed.find("进度：") {
            Some(&trimmed[index + "进度：".len()..])
        } else {
            None
        };
        let Some(rest) = rest else {
            continue;
        };
        let rest = rest.trim_start();
        let digits: String = rest
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            continue;
        }
        let after_digits = &rest[digits.len()..];
        let mut consumed_percent = false;
        for character in after_digits.chars() {
            if character.is_whitespace() {
                continue;
            }
            if character == '%' {
                consumed_percent = true;
            }
            break;
        }
        if !consumed_percent {
            continue;
        }
        let value = digits
            .parse::<u64>()
            .map(|value| value.min(100) as u8)
            .unwrap_or(100);
        found = Some(value);
    }
    found
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// One mkvmerge run result.
struct MkvmergeRun {
    status_code: Option<i32>,
    warnings: Vec<String>,
    stdout: String,
    stderr: String,
}

enum StreamLine {
    Stdout(String),
    Stderr(String),
}

/// Progress callback throttle (emits only when the percentage changes).
struct ProgressSink<'a> {
    job_id: String,
    percent: f64,
    last_split_percent: Option<u8>,
    stage: (&'static str, f64, f64, &'static str),
    callback: &'a mut dyn FnMut(MkvSplitProgressDto),
}

impl<'a> ProgressSink<'a> {
    fn new(job_id: String, callback: &'a mut dyn FnMut(MkvSplitProgressDto)) -> Self {
        Self {
            job_id,
            percent: 0.0,
            last_split_percent: None,
            stage: ("splitting", 0., 100., "正在分割"),
            callback,
        }
    }

    fn emit(&mut self, phase: &str, percent: f64, message: impl Into<String>) {
        self.percent = percent.clamp(self.percent, 100.0);
        (self.callback)(MkvSplitProgressDto {
            job_id: self.job_id.clone(),
            phase: phase.to_string(),
            percent: self.percent,
            message: message.into(),
        });
    }

    fn stage(&mut self, phase: &'static str, from: f64, to: f64, message: &'static str) {
        self.stage = (phase, from, to, message);
        self.last_split_percent = None;
        self.emit(phase, from, message);
    }
    fn splitting(&mut self, percent: u8) {
        if self.last_split_percent == Some(percent) {
            return;
        }
        self.last_split_percent = Some(percent);
        let (phase, start, end, message) = self.stage;
        self.emit(
            phase,
            start + (end - start) * f64::from(percent) / 100.,
            message,
        );
    }
}

/// Staging directory RAII guard (removed on success/failure/cancel/timeout/panic).
struct StagingDirGuard {
    path: PathBuf,
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// RAII guard for the `mkvmerge` child: kill + reap it if the split returns early, panics or
/// is cancelled before the normal completion path disarms the guard. Pure safe Rust.
struct ChildKillGuard(Option<Child>);

impl ChildKillGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn child_mut(&mut self) -> &mut Child {
        self.0
            .as_mut()
            .expect("child guard is armed until the normal completion path")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn new_job_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!(
        "mkvsplit-{}-{}-{}",
        std::process::id(),
        nanos,
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn create_staging_dir(output_dir: &Path) -> Result<PathBuf, String> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = output_dir.join(format!(
            ".blushift-split-{}-{}",
            std::process::id(),
            sequence
        ));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut private = builder;
            private.mode(0o700);
            private
        };
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(coded(
                    codes::CHAPTER_IO_FAILED,
                    format!(
                        "创建分割临时目录失败（{}）：{error}；请检查输出目录是否可写",
                        candidate.display()
                    ),
                ));
            }
        }
    }
    Err(coded(
        codes::CHAPTER_IO_FAILED,
        "创建分割临时目录失败：同名临时目录过多，请重试",
    ))
}

/// Run a full split (validate → resolve tool → mkvmerge → verify outputs → atomic rename).
pub fn run_mkv_split(
    request: &MkvSplitRequestDto,
    env: &MkvmergeEnv,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(MkvSplitProgressDto),
) -> Result<MkvSplitResultDto, String> {
    run_mkv_split_guarded(request, env, cancel, progress, |_, _| Ok(()))
}

/// Let the host check its managed binaries and reserve targets after validation and
/// before any worker starts. The caller retains its reservation through finalization.
pub fn run_mkv_split_guarded(
    request: &MkvSplitRequestDto,
    env: &MkvmergeEnv,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(MkvSplitProgressDto),
    guard: impl FnOnce(&MkvSplitPlan, &MkvmergeLocation) -> Result<(), String>,
) -> Result<MkvSplitResultDto, String> {
    let started = Instant::now();
    let job_id = new_job_id();
    let mut sink = ProgressSink::new(job_id.clone(), progress);
    sink.emit("preparing", 0.0, "正在校验分割请求…");

    let outcome = execute_split(request, env, cancel, &mut sink, &job_id, started, guard);
    match outcome {
        Ok(result) => {
            sink.emit("done", 100.0, result.message.clone());
            Ok(result)
        }
        Err(error) => {
            let percent = sink.percent;
            if error.starts_with(&format!("[{}]", codes::MKV_SPLIT_CANCELLED)) {
                sink.emit("cancelled", percent, "分割已取消：临时文件已清理");
            } else {
                sink.emit("error", percent, "分割失败");
            }
            Err(error)
        }
    }
}

/// Whether `mkvmerge` should be passed `--ui-language en` on the current platform.
///
/// Windows MKVToolNix bundles an `en` translation table and needs `--ui-language en` to keep
/// progress/warning messages English on non-English Windows locales. On Linux (e.g. Ubuntu
/// MKVToolNix 97+), `en` is the built-in default rather than a separate `.mo` translation file,
/// so passing `--ui-language en` fails with `There is no translation available for 'en'.` (exit 2).
/// On Unix use the UTF-8 C locale and English tool messages.
pub const MKVMERGE_USES_UI_LANGUAGE_EN: bool = cfg!(windows);

/// Configure deterministic English output for a `mkvmerge` child process across platforms.
pub fn configure_mkvmerge_locale(command: &mut Command) {
    #[cfg(windows)]
    {
        command.arg("--ui-language").arg("en");
    }
    #[cfg(not(windows))]
    {
        super::configure_mkvtoolnix_locale(command);
    }
}

/// mkvmerge has no capability flag for splittable tracks. Only classify an
/// explicit refusal from the tool, whose output language we set above. Do not
/// predict support from the codec name or drop a track to retry the split.
pub fn mkvmerge_split_failure(status: Option<i32>, stdout: &str, stderr: &str) -> String {
    if status == Some(2) {
        for line in stdout.lines().chain(stderr.lines()) {
            let Some((track, source)) = line
                .trim()
                .strip_prefix("Error: The track ID ")
                .and_then(|s| s.split_once(" from the file "))
            else {
                continue;
            };
            let Ok(id) = track.parse::<u32>() else {
                continue;
            };
            if source.ends_with(" cannot be split. Splitting tracks of this type is not supported.")
            {
                return coded(
                    codes::MKV_SPLIT_UNSUPPORTED_TRACK,
                    format!("mkvmerge 不支持拆分轨道 {id}。原文件未改动，可保留整片并用章节导航。"),
                );
            }
        }
    }
    coded(
        codes::MKVMERGE_FAILED,
        format!(
            "mkvmerge 分割失败（退出码 {status:?}）：{}",
            combined_excerpt(stdout, stderr)
        ),
    )
}

/// Build the `mkvmerge` split argument list matching [`configure_mkvmerge_locale`] + split args.
pub fn build_mkvmerge_split_argv(
    staging_output: &Path,
    parts_argument: &str,
    source_mkv: &Path,
) -> Vec<String> {
    let mut argv = Vec::with_capacity(7);
    if MKVMERGE_USES_UI_LANGUAGE_EN {
        argv.push("--ui-language".to_string());
        argv.push("en".to_string());
    }
    argv.push("-o".to_string());
    argv.push(staging_output.display().to_string());
    argv.push("--split".to_string());
    argv.push(parts_argument.to_string());
    if let Ok(header) = matroska::header(source_mkv) {
        argv.extend(
            pipeline::packetizer_args(&header)
                .iter()
                .map(|s| s.to_string()),
        );
    }
    argv.push(source_mkv.display().to_string());
    argv
}

fn cancelled(flag: &AtomicBool) -> Result<(), String> {
    if flag.load(Ordering::Relaxed) {
        return Err(coded(codes::MKV_SPLIT_CANCELLED, "分割已取消"));
    }
    Ok(())
}

fn hidden(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _command.creation_flags(CREATE_NO_WINDOW);
    }
}

fn run_tool(
    command: &mut Command,
    name: &str,
    cancel: &AtomicBool,
    sink: &mut ProgressSink<'_>,
) -> Result<MkvmergeRun, String> {
    cancelled(cancel)?;
    let extract = name == "mkvextract";
    let code = if extract {
        codes::MKV_SPLIT_AUDIO_FAILED
    } else {
        codes::MKVMERGE_FAILED
    };
    hidden(command);
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| coded(code, format!("无法启动 {name}：{e}")))?;
    let mut guard = ChildKillGuard::new(child);
    let mut run = watch_tool(guard.child_mut(), name, code, cancel, sink)?;
    guard.disarm();
    match run.status_code {
        Some(0) => {}
        _ if extract => {
            return Err(coded(
                code,
                format!(
                    "mkvextract 提取失败：{}",
                    combined_excerpt(&run.stdout, &run.stderr)
                ),
            ))
        }
        Some(1) => {
            if run.warnings.is_empty() {
                run.warnings
                    .push("mkvmerge 返回警告，请检查输出文件。".into())
            }
        }
        status => return Err(mkvmerge_split_failure(status, &run.stdout, &run.stderr)),
    }
    Ok(run)
}

fn execute_split(
    request: &MkvSplitRequestDto,
    env: &MkvmergeEnv,
    cancel: &AtomicBool,
    sink: &mut ProgressSink<'_>,
    job_id: &str,
    started: Instant,
    guard: impl FnOnce(&MkvSplitPlan, &MkvmergeLocation) -> Result<(), String>,
) -> Result<MkvSplitResultDto, String> {
    // 1) All validation before creating directories / starting processes.
    let plan = validate_and_build_plan(request)?;
    let tool = resolve_mkvmerge(env)?;
    guard(&plan, &tool)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(coded(
            codes::MKV_SPLIT_CANCELLED,
            "分割已取消（尚未启动 mkvmerge）",
        ));
    }

    let mut pipeline = pipeline::Pipeline::inspect(&plan, &tool, env)?;
    // 2) Output directory is created only after validation.
    std::fs::create_dir_all(&plan.output_dir).map_err(|error| {
        coded(
            codes::CHAPTER_IO_FAILED,
            format!(
                "创建输出目录失败（{}）：{error}；请检查路径是否可写",
                plan.output_dir.display()
            ),
        )
    })?;
    if !plan.output_dir.is_dir() {
        return Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("输出目录不可用：{}", plan.output_dir.display()),
        ));
    }

    let staging_dir = create_staging_dir(&plan.output_dir)?;
    let _staging_guard = StagingDirGuard {
        path: staging_dir.clone(),
    };
    let staging_output = staging_dir.join("part.mkv");
    pipeline.prepare(&plan, &staging_dir, cancel, sink)?;
    let parts_argument = format!("parts:{}", pipeline.split_spec(&plan));
    let mut command = Command::new(&tool.path);
    configure_mkvmerge_locale(&mut command);
    command
        .arg("-o")
        .arg(&staging_output)
        .arg("--split")
        .arg(&parts_argument);
    pipeline.configure_split(&mut command, &plan, &staging_dir);
    if pipeline.analyzing() {
        sink.stage("splitting", 45., 70., "正在分割视频和其他轨道…");
    } else {
        sink.stage("splitting", sink.percent, 99., "正在分割…");
    }
    let run = run_tool(&mut command, "mkvmerge", cancel, sink)?;
    let mut warnings = run.warnings;
    // Verify every expected staging artifact before publishing any part.
    let mut staged: Vec<(&PlannedSplitSegment, PathBuf, u64)> =
        Vec::with_capacity(plan.segments.len());
    let mut staged_index = 0;
    for segment in &plan.segments {
        let diagnostic = || {
            split_output_diagnostic(
                segment.index,
                segment
                    .ranges
                    .iter()
                    .map(|range| (range.start_ns, range.end_ns)),
                plan.source_duration_ns,
                plan.total_duration_ns,
                run.status_code,
            )
        };
        let count = pipeline.files_per_part(segment.index);
        let mut inputs = Vec::with_capacity(count);
        for _ in 0..count {
            staged_index += 1;
            let numbered = staging_dir.join(format!("part-{staged_index:03}.mkv"));
            let candidate = if numbered.is_file() {
                numbered
            } else if count == 1 && plan.segments.len() == 1 && staging_output.is_file() {
                // mkvmerge does not add the `-001` suffix for a single output (v103 behaviour).
                staging_output.clone()
            } else {
                return Err(coded(
                    codes::MKV_SPLIT_OUTPUT_MISSING,
                    format!(
                        "mkvmerge 未生成分段文件（预期 {}）。{} mkvmerge 输出为 {}",
                        numbered.display(),
                        diagnostic(),
                        combined_excerpt(&run.stdout, &run.stderr)
                    ),
                ));
            };
            inputs.push(candidate);
        }
        let candidate = pipeline.finish(&tool.path, inputs, segment.index, cancel, sink)?;
        let metadata = std::fs::metadata(&candidate).map_err(|error| {
            coded(
                codes::MKV_SPLIT_OUTPUT_MISSING,
                format!(
                    "分段文件不可读（{}，{error}）。{}",
                    candidate.display(),
                    diagnostic(),
                ),
            )
        })?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(coded(
                codes::MKV_SPLIT_OUTPUT_MISSING,
                format!(
                    "分段文件为空或不是普通文件（{}）。{}",
                    candidate.display(),
                    diagnostic(),
                ),
            ));
        }
        staged.push((segment, candidate, metadata.len()));
    }

    matroska::chapter_edges::clean(&plan, &staged, cancel, |n| {
        (
            pipeline.aligned_range(n),
            pipeline.true_hd_lead(n).unwrap_or(0),
        )
    })?;

    // Publish one file at a time on the same volume, retaining its backup until moved.
    warnings.extend(pipeline.warnings());
    sink.emit("finalizing", 99.0, "正在整理输出文件…");
    cancelled(cancel)?;
    // A long encode gives other applications time to populate the output
    // directory. Recheck the entire batch before publishing the first file.
    for (segment, _, _) in &staged {
        if existing_output(&segment.target_path)? && !request.overwrite {
            return Err(coded(
                codes::MKV_SPLIT_EXISTS,
                format!(
                    "拆分期间已出现同名文件：{}，未覆盖任何文件",
                    segment.target_path.display()
                ),
            ));
        }
    }
    cancelled(cancel)?;
    let mut outputs = Vec::with_capacity(staged.len());
    for (segment, staging_file, size_bytes) in staged {
        let measured_duration_ns = read_mkv_duration_ns(&staging_file);
        let commit = commit_staged_output(&staging_file, &segment.target_path, request.overwrite)?;
        if let (Some(backup), false) = (commit.backup_path.as_ref(), commit.backup_removed) {
            warnings.push(format!(
                "覆盖成功，但旧文件备份未能删除（可手动删除）：{}",
                backup.display()
            ));
        }
        let duration_ns = split_segment_duration_ns(
            segment
                .ranges
                .iter()
                .map(|range| (range.start_ns, range.end_ns)),
            plan.source_duration_ns,
            segment.index + 1 == plan.segments.len(),
        );
        outputs.push(MkvSplitOutputFileDto {
            index: segment.index,
            file_name: segment.file_name.clone(),
            path: segment.target_path.display().to_string(),
            size_bytes,
            start_ns: segment.start_ns(),
            end_ns: segment.end_ns(),
            duration_ns,
            measured_duration_ns,
            true_hd_lead_ns: pipeline.true_hd_lead(segment.index),
            vlc_start_ns: pipeline
                .true_hd_lead(segment.index)
                .and_then(vlc::seek_target),
        });
    }

    let vlc_playlist_path = vlc::publish(&plan.output_dir, &outputs, &mut warnings);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let message = format!(
        "已无损分割为 {} 个 MKV（工具：mkvmerge；来源：{}；耗时 {elapsed_ms} ms）",
        outputs.len(),
        tool.source.label()
    );
    Ok(MkvSplitResultDto {
        job_id: job_id.to_string(),
        source_mkv: plan.source_mkv.display().to_string(),
        output_dir: plan.output_dir.display().to_string(),
        tool_path: tool.path.display().to_string(),
        tool_source: tool.source.as_str().to_string(),
        parts_spec: plan.parts_spec,
        vlc_playlist_path,
        flac_track_count: pipeline.audio.len(),
        subtitle_track_count: pipeline.subs.len(),
        outputs,
        warnings,
        elapsed_ms,
        message,
    })
}

/// Result of committing one staged output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOutcome {
    /// Backup path when an existing target was moved aside.
    pub backup_path: Option<PathBuf>,
    /// Whether the backup was deleted after a successful rename.
    pub backup_removed: bool,
}

/// An overwrite may only move aside a regular file. In particular, a directory
/// named "Episode.mkv" or a dangling link must never be renamed as a backup.
fn existing_output(target: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(coded(
            codes::MKV_SPLIT_INPUT_INVALID,
            format!("目标已存在且不是普通文件：{}", target.display()),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(coded(
            codes::CHAPTER_IO_FAILED,
            format!("无法检查输出文件 {}：{e}", target.display()),
        )),
    }
}

/// Pick `<target>.blushift-bak-<seq>` (never an existing path).
fn next_backup_path(target: &Path) -> Result<PathBuf, String> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    for _ in 0..1000 {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut name = target.as_os_str().to_os_string();
        name.push(format!(".blushift-bak-{sequence}"));
        let candidate = PathBuf::from(name);
        if std::fs::symlink_metadata(&candidate)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(candidate);
        }
    }
    Err(coded(
        codes::CHAPTER_IO_FAILED,
        "找不到可用的旧文件备份路径",
    ))
}

/// Move a staged output into `target`, backing up an existing target first.
///
/// WP7 hardening: the old target is moved to `<target>.blushift-bak-<seq>` and is only
/// removed after the staged file has been renamed successfully. If the rename fails, the
/// backup is restored; if restoring also fails, the backup path is reported so user data is
/// never silently lost.
pub fn commit_staged_output(
    staging: &Path,
    target: &Path,
    overwrite: bool,
) -> Result<CommitOutcome, String> {
    let target_existed = existing_output(target)?;
    if target_existed && !overwrite {
        return Err(coded(
            codes::MKV_SPLIT_EXISTS,
            format!(
                "目标文件已存在（overwrite=false）：{}；未覆盖任何文件",
                target.display()
            ),
        ));
    }
    if !target_existed {
        std::fs::rename(staging, target).map_err(|error| {
            coded(
                codes::CHAPTER_IO_FAILED,
                format!(
                    "移动分段文件失败（{} → {}）：{error}；请检查目标是否被占用/磁盘空间",
                    staging.display(),
                    target.display()
                ),
            )
        })?;
        return Ok(CommitOutcome {
            backup_path: None,
            backup_removed: false,
        });
    }

    let backup = next_backup_path(target)?;
    std::fs::rename(target, &backup).map_err(|error| {
        coded(
            codes::CHAPTER_IO_FAILED,
            format!(
                "无法备份已存在的输出文件（{} → {}）：{error}；未修改任何文件",
                target.display(),
                backup.display()
            ),
        )
    })?;
    match std::fs::rename(staging, target) {
        Ok(()) => {
            let removed = std::fs::remove_file(&backup).is_ok();
            Ok(CommitOutcome {
                backup_path: Some(backup),
                backup_removed: removed,
            })
        }
        Err(rename_error) => {
            // Roll the original file back into place. Never leave the target missing when a
            // simple rollback can prevent it.
            match std::fs::rename(&backup, target) {
                Ok(()) => Err(coded(
                    codes::CHAPTER_IO_FAILED,
                    format!(
                        "移动分段文件失败（{} → {}）：{rename_error}；已回滚旧文件，用户数据未丢失",
                        staging.display(),
                        target.display()
                    ),
                )),
                Err(rollback_error) => Err(coded(
                    codes::CHAPTER_IO_FAILED,
                    format!(
                        "移动分段文件失败（{} → {}）：{rename_error}；旧文件回滚失败（{rollback_error}），\
                         原文件仍保存在 {}（未丢失）",
                        staging.display(),
                        target.display(),
                        backup.display()
                    ),
                )),
            }
        }
    }
}

/// Read mkvmerge stdout/stderr until exit; handles cancellation and timeout.
fn watch_tool(
    child: &mut Child,
    name: &str,
    code: &str,
    cancel: &AtomicBool,
    sink: &mut ProgressSink<'_>,
) -> Result<MkvmergeRun, String> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (sender, receiver) = mpsc::sync_channel::<StreamLine>(128);
    // If a reader thread cannot start, reap the child first so mkvmerge cannot keep writing
    // into staging (the guard removes it afterwards).
    if let Err(error) = spawn_line_reader(stdout, sender.clone(), true) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    if let Err(error) = spawn_line_reader(stderr, sender.clone(), false) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    drop(sender);

    let deadline = Instant::now() + MKVMERGE_TIMEOUT;
    let mut stdout_capture = String::new();
    let mut stderr_capture = String::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut status_code: Option<Option<i32>> = None;
    let mut drain_deadline: Option<Instant> = None;
    let mut streams_closed = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(coded(
                codes::MKV_SPLIT_CANCELLED,
                format!("分割已取消，{name} 已停止"),
            ));
        }
        if status_code.is_none() && Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(coded(
                code,
                format!("{name} 超时（{}s），已停止", MKVMERGE_TIMEOUT.as_secs()),
            ));
        }
        if status_code.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    status_code = Some(status.code());
                    drain_deadline = Some(Instant::now() + STREAM_DRAIN_GRACE);
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(coded(code, format!("等待 {name} 退出失败：{error}")));
                }
            }
        }

        match receiver.recv_timeout(Duration::from_millis(40)) {
            Ok(StreamLine::Stdout(line)) => handle_stream_line(
                &line,
                true,
                &mut stdout_capture,
                &mut stderr_capture,
                &mut warnings,
                sink,
            ),
            Ok(StreamLine::Stderr(line)) => handle_stream_line(
                &line,
                false,
                &mut stdout_capture,
                &mut stderr_capture,
                &mut warnings,
                sink,
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                streams_closed = true;
            }
        }

        if streams_closed && status_code.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(drain_deadline) = drain_deadline {
            if streams_closed || Instant::now() >= drain_deadline {
                break;
            }
        }
    }

    Ok(MkvmergeRun {
        status_code: status_code.unwrap_or(None),
        warnings,
        stdout: stdout_capture,
        stderr: stderr_capture,
    })
}

fn handle_stream_line(
    line: &str,
    is_stdout: bool,
    stdout_capture: &mut String,
    stderr_capture: &mut String,
    warnings: &mut Vec<String>,
    sink: &mut ProgressSink<'_>,
) {
    if let Some(percent) = parse_mkvmerge_progress(line) {
        sink.splitting(percent);
    }
    if let Some(warning) = warning_text(line) {
        if warnings.len() < MAX_WARNING_LINES && !warnings.iter().any(|seen| seen == &warning) {
            warnings.push(warning);
        }
    }
    let capture = if is_stdout {
        stdout_capture
    } else {
        stderr_capture
    };
    append_bounded(capture, line, MAX_STREAM_CAPTURE_BYTES);
}

fn spawn_line_reader(
    pipe: Option<impl Read + Send + 'static>,
    sender: mpsc::SyncSender<StreamLine>,
    is_stdout: bool,
) -> Result<(), String> {
    let Some(mut pipe) = pipe else {
        return Ok(());
    };
    std::thread::Builder::new()
        .name(if is_stdout {
            "blushift-mkvsplit-stdout".to_string()
        } else {
            "blushift-mkvsplit-stderr".to_string()
        })
        .spawn(move || {
            let mut buffer = [0u8; 4096];
            let mut pending: Vec<u8> = Vec::new();
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        for &byte in &buffer[..read] {
                            if byte == b'\r' || byte == b'\n' {
                                if !pending.is_empty() {
                                    let line = String::from_utf8_lossy(&pending).into_owned();
                                    pending.clear();
                                    if sender.send(to_stream_line(line, is_stdout)).is_err() {
                                        return;
                                    }
                                }
                            } else if pending.len() < MAX_STREAM_LINE_BYTES {
                                pending.push(byte);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            if !pending.is_empty() {
                let line = String::from_utf8_lossy(&pending).into_owned();
                let _ = sender.send(to_stream_line(line, is_stdout));
            }
        })
        .map(|_handle| ())
        .map_err(|error| {
            coded(
                codes::MKVMERGE_FAILED,
                format!("启动 mkvmerge 输出读取线程失败：{error}"),
            )
        })
}

fn to_stream_line(line: String, is_stdout: bool) -> StreamLine {
    if is_stdout {
        StreamLine::Stdout(line)
    } else {
        StreamLine::Stderr(line)
    }
}

fn warning_text(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_warning = lower.starts_with("warning:")
        || lower.starts_with("warnung:")
        || trimmed.starts_with("警告");
    if !is_warning {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_WARNING_CHARS))
}

fn append_bounded(buffer: &mut String, line: &str, limit: usize) {
    if line.len() >= limit {
        let mut start = line.len() - limit;
        while start < line.len() && !line.is_char_boundary(start) {
            start += 1;
        }
        buffer.clear();
        buffer.push_str(&line[start..]);
        buffer.push('\n');
        return;
    }
    trim_front(buffer, limit.saturating_sub(line.len() + 1));
    buffer.push_str(line);
    buffer.push('\n');
}

fn trim_front(buffer: &mut String, keep_at_most: usize) {
    if buffer.len() <= keep_at_most {
        return;
    }
    let mut cut = buffer.len() - keep_at_most;
    while cut < buffer.len() && !buffer.is_char_boundary(cut) {
        cut += 1;
    }
    if cut >= buffer.len() {
        buffer.clear();
    } else {
        buffer.drain(..cut);
    }
}

fn combined_excerpt(stdout: &str, stderr: &str) -> String {
    let mut parts = Vec::new();
    if !stdout.trim().is_empty() {
        parts.push(format!(
            "stdout：{}",
            truncate_chars(stdout.trim(), MAX_ERROR_EXCERPT_CHARS)
        ));
    }
    if !stderr.trim().is_empty() {
        parts.push(format!(
            "stderr：{}",
            truncate_chars(stderr.trim(), MAX_ERROR_EXCERPT_CHARS)
        ));
    }
    if parts.is_empty() {
        "（无输出）".to_string()
    } else {
        parts.join("；")
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max).collect();
    format!("{truncated}…（截断）")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::temp_root;

    fn ns(seconds: u64) -> u64 {
        seconds * 1_000_000_000
    }

    fn range(start_s: u64, end_s: Option<u64>) -> SplitRangeInputDto {
        SplitRangeInputDto {
            start_ns: ns(start_s),
            end_ns: end_s.map(ns),
        }
    }

    fn segment(file_name: &str, ranges: Vec<SplitRangeInputDto>) -> SplitSegmentInputDto {
        SplitSegmentInputDto {
            file_name: file_name.to_string(),
            ranges,
        }
    }

    /// Source MKV at `<root>/source.mkv`, output dir `<root>/out`.
    fn fixture(root: &Path, segments: Vec<SplitSegmentInputDto>) -> MkvSplitRequestDto {
        std::fs::create_dir_all(root.join("out")).expect("out");
        std::fs::write(root.join("source.mkv"), b"matroska-stub").expect("source");
        MkvSplitRequestDto {
            source_mkv: root.join("source.mkv").display().to_string(),
            output_dir: root.join("out").display().to_string(),
            segments,
            total_duration_ns: None,
            true_hd_preroll: false,
            overwrite: false,
        }
    }

    fn mkv_with_info(info: &[u8]) -> Vec<u8> {
        // EBML DocType, unknown-size Segment, and a short Info element.
        assert!(info.len() < 127);
        let mut header = vec![0x1a, 0x45, 0xdf, 0xa3, 0x8b, 0x42, 0x82, 0x88];
        header.extend_from_slice(b"matroska");
        header.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0xff, 0x15, 0x49, 0xa9, 0x66]);
        header.push(0x80 | info.len() as u8);
        header.extend_from_slice(info);
        header
    }

    fn write_mkv_duration_ms(path: impl AsRef<Path>, duration_ms: f64) {
        let mut info = vec![0x44, 0x89, 0x88];
        info.extend_from_slice(&duration_ms.to_be_bytes());
        std::fs::write(path, mkv_with_info(&info)).expect("source duration");
    }

    #[test]
    fn source_duration_reads_timestamp_scale_and_ignores_incomplete_info() {
        let root = temp_root("split-source-duration");
        std::fs::create_dir_all(&root).expect("source directory");
        let source = root.join("source.mkv");
        let mut info = vec![0x44, 0x89, 0x84];
        info.extend_from_slice(&30_000.0f32.to_be_bytes());
        // TimestampScale = 2,000,000 ns per tick.
        info.extend_from_slice(&[0x2a, 0xd7, 0xb1, 0x83, 0x1e, 0x84, 0x80]);
        let mut header = mkv_with_info(&info);
        std::fs::write(&source, &header).expect("source");
        assert_eq!(read_mkv_duration_ns(&source), Some(ns(60)));

        header.pop();
        std::fs::write(&source, &header).expect("truncated source");
        assert_eq!(read_mkv_duration_ns(&source), None);
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            write_mkv_duration_ms(&source, invalid);
            assert_eq!(read_mkv_duration_ns(&source), None);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn path_normalization_matches_platform_case_semantics() {
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_path_for_compare(Path::new(r"C:\Media\Movie.MKV")),
                r"c:\media\movie.mkv"
            );
            assert_eq!(
                normalize_path_for_compare(Path::new(r"\\?\C:\Media\")),
                r"c:\media"
            );
            assert_eq!(
                normalize_path_for_compare(Path::new("C:/Media")),
                r"c:\media"
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                normalize_path_for_compare(Path::new("/home/me/Movie.MKV")),
                "/home/me/Movie.MKV"
            );
            assert_eq!(
                normalize_path_for_compare(Path::new("/home/me/")),
                "/home/me"
            );
            assert_eq!(normalize_path_for_compare(Path::new("/")), "/");
            assert_ne!(
                normalize_path_for_compare(Path::new("/home/me/a.mkv")),
                normalize_path_for_compare(Path::new("/home/me/A.mkv"))
            );
        }
    }

    #[test]
    fn progress_parser_handles_english_chinese_and_carriage_returns() {
        assert_eq!(parse_mkvmerge_progress("Progress: 42%"), Some(42));
        assert_eq!(parse_mkvmerge_progress("Progress: 0%"), Some(0));
        assert_eq!(parse_mkvmerge_progress("Progress: 100%"), Some(100));
        assert_eq!(parse_mkvmerge_progress("进度: 7%"), Some(7));
        assert_eq!(parse_mkvmerge_progress("进度：7%"), Some(7));
        assert_eq!(parse_mkvmerge_progress("\rProgress: 100%"), Some(100));
        assert_eq!(
            parse_mkvmerge_progress("Progress: 5%\rProgress: 42%\r"),
            Some(42)
        );
        assert_eq!(parse_mkvmerge_progress("Progress: 150%"), Some(100));
        assert_eq!(parse_mkvmerge_progress("Progress: 99999999999%"), Some(100));
        assert_eq!(
            parse_mkvmerge_progress("Multiplexing took 2 seconds."),
            None
        );
        assert_eq!(parse_mkvmerge_progress("Progress: 42"), None);
        assert_eq!(parse_mkvmerge_progress("Progress: %"), None);
        assert_eq!(parse_mkvmerge_progress(""), None);
        assert_eq!(parse_mkvmerge_progress("进度 42%"), None);
    }

    fn touch_tool(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(path, b"stub").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
    }

    #[cfg(unix)]
    #[test]
    fn temporary_track_files_are_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("split-private");
        let dir = create_staging_dir(&root).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extract_only_uses_a_nonempty_sibling_of_the_selected_merge() {
        let root = temp_root("split-extract");
        let merge = root.join("suite").join(MKVMERGE_EXE);
        let bin = if cfg!(windows) {
            "mkvextract.exe"
        } else {
            "mkvextract"
        };
        let extract = merge.with_file_name(bin);
        touch_tool(&merge);
        touch_tool(&root.join(bin));
        assert!(mkvextract_for(&merge).is_none());
        assert!(mkvextract_for(Path::new(MKVMERGE_EXE)).is_none());
        touch_tool(&extract);
        assert_eq!(mkvextract_for(&merge).as_ref(), Some(&extract));
        std::fs::write(&extract, b"").unwrap();
        assert!(mkvextract_for(&merge).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mkvmerge_discovery_respects_priority_and_reports_install_hint() {
        let root = temp_root("split-discovery");
        let program_files = root.join("programfiles");
        let tool = program_files.join("MKVToolNix").join(MKVMERGE_EXE);
        touch_tool(&tool);
        let path_dir = root.join("bin");
        touch_tool(&path_dir.join(MKVMERGE_EXE));
        let deps_root = root.join("deps");
        touch_tool(&deps_root.join("mkvtoolnix").join("90.0").join(MKVMERGE_EXE));
        let registry_dir = root.join("Custom MKVToolNix");
        let registry_tool = registry_dir.join(MKVMERGE_EXE);
        touch_tool(&registry_tool);
        let mut env = MkvmergeEnv::for_test(vec![program_files], vec![path_dir]);
        env.deps_roots = vec![(deps_root, MkvmergeSource::AppDeps)];
        env.registry_dirs.push(registry_dir);

        let location = resolve_mkvmerge(&env).expect("program files");
        assert_eq!(location.path, tool);
        assert_eq!(location.source, MkvmergeSource::ProgramFiles);

        env.program_dirs.clear();
        let location = resolve_mkvmerge(&env).expect("path");
        assert_eq!(location.source, MkvmergeSource::Path);

        env.path_dirs.clear();
        let location = resolve_mkvmerge(&env).expect("deps");
        assert_eq!(location.source, MkvmergeSource::AppDeps);

        env.deps_roots.clear();
        let location = resolve_mkvmerge(&env).expect("registry");
        assert_eq!(location.path, registry_tool);
        assert_eq!(location.source, MkvmergeSource::Registry);

        env.override_path = Some(root.join("missing").join(MKVMERGE_EXE));
        let error = resolve_mkvmerge(&env).unwrap_err();
        assert!(error.starts_with("[MKVMERGE_NOT_FOUND]"), "got: {error}");
        assert!(error.contains(MKVMERGE_ENV_OVERRIDE));

        let empty = MkvmergeEnv::for_test(vec![], vec![]);
        let error = resolve_mkvmerge(&empty).unwrap_err();
        assert!(error.starts_with("[MKVMERGE_NOT_FOUND]"), "got: {error}");
        assert!(error.contains(apply::MKVTOOLNIX_DOWNLOAD_URL));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mkvmerge_env_derived_from_propedit_env_maps_sibling_exe() {
        let root = temp_root("split-derived-env");
        let mut propedit_env = apply::MkvpropeditEnv::for_test(vec![], vec![]);
        propedit_env.override_path = Some(root.join("MKVToolNix").join(apply::MKVPROPEDIT_EXE));
        let merge_env = MkvmergeEnv::from_propedit_env(&propedit_env);
        assert_eq!(
            merge_env.override_path,
            Some(root.join("MKVToolNix").join(MKVMERGE_EXE))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_resolution_requires_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("split-exec-bit");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let tool = bin.join(MKVMERGE_EXE);
        std::fs::write(&tool, b"stub").expect("write");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let env = MkvmergeEnv::for_test(vec![], vec![bin.clone()]);
        assert!(resolve_mkvmerge(&env).is_err());
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(resolve_mkvmerge(&env).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_builds_open_start_and_multi_segment_parts_spec() {
        let root = temp_root("split-plan-parts");
        let request = fixture(
            &root,
            vec![
                segment(
                    "Frieren - E01.mkv",
                    vec![range(0, Some(10)), range(20, Some(30))],
                ),
                segment("Frieren - E02.mkv", vec![range(40, Some(50))]),
            ],
        );
        let plan = validate_and_build_plan(&request).expect("plan");
        assert_eq!(plan.segments.len(), 2);
        assert_eq!(plan.segments[0].ranges.len(), 2);
        assert_eq!(
            plan.parts_spec,
            "-00:00:10.000000000,+00:00:20.000000000-00:00:30.000000000,\
             00:00:40.000000000-00:00:50.000000000"
        );
        assert_eq!(plan.segments[0].start_ns(), 0);
        assert_eq!(plan.segments[0].end_ns(), Some(ns(30)));
        assert_eq!(plan.segments[1].start_ns(), ns(40));
        assert_eq!(
            plan.segments[0].target_path,
            plan.output_dir.join("Frieren - E01.mkv")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_coalesces_contiguous_ranges_and_promotes_eof_end() {
        let root = temp_root("split-plan-coalesce");
        let request = fixture(
            &root,
            vec![segment(
                "E01.mkv",
                vec![range(1, Some(10)), range(10, Some(20))],
            )],
        );
        write_mkv_duration_ms(&request.source_mkv, 20_500.0);
        let plan = validate_and_build_plan(&request).expect("plan");
        assert_eq!(plan.segments[0].ranges.len(), 1);
        assert_eq!(plan.segments[0].ranges[0].start_ns, ns(1));
        assert_eq!(plan.segments[0].ranges[0].end_ns, Some(ns(20)));
        assert_eq!(plan.parts_spec, "00:00:01.000000000-");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_rejects_invalid_requests() {
        let root = temp_root("split-plan-invalid");
        let mut request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);
        request.segments.clear();
        assert!(validate_and_build_plan(&request)
            .unwrap_err()
            .starts_with("[MKV_SPLIT_INPUT_INVALID]"));

        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("e01.MKV", vec![range(10, Some(20))]),
            ],
        );
        request.overwrite = true;
        assert!(validate_and_build_plan(&request)
            .unwrap_err()
            .contains("重复"));

        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(5, Some(8))]),
            ],
        );
        request.overwrite = true;
        assert!(validate_and_build_plan(&request)
            .unwrap_err()
            .contains("重叠"));

        let request = fixture(&root, vec![segment("E01.mkv", vec![range(0, None)])]);
        assert!(validate_and_build_plan(&request)
            .unwrap_err()
            .starts_with("[MKV_SPLIT_NOOP]"));

        // Existing target + overwrite=false.
        let existing = root.join("out").join("E01.mkv");
        std::fs::write(&existing, b"old").expect("existing");
        let request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);
        assert!(validate_and_build_plan(&request)
            .unwrap_err()
            .starts_with("[MKV_SPLIT_EXISTS]"));

        let mut request = fixture(&root, vec![segment("source.mkv", vec![range(0, Some(10))])]);
        request.overwrite = true;
        request.output_dir = root.display().to_string();
        assert!(validate_and_build_plan(&request)
            .unwrap_err()
            .contains("源 MKV"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn split_rejects_out_of_bounds_source_ranges_before_spawning() {
        let root = temp_root("split-plan-beyond-duration");
        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(60, None)]),
            ],
        );
        write_mkv_duration_ms(&request.source_mkv, 60_000.0);
        request.total_duration_ns = Some(ns(100));
        request.output_dir = root.join("new-out").display().to_string();
        let error = run_mkv_split(
            &request,
            &MkvmergeEnv::for_test(vec![], vec![]),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("第 2 段第 1 个范围起点 00:01:00.000000000"));
        assert!(error.contains("源 MKV 时长 00:01:00.000000000"));
        assert!(!root.join("new-out").exists());

        request.total_duration_ns = Some(ns(60));
        request.segments = vec![segment("E03.mkv", vec![range(0, Some(5000))])];
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_INPUT_INVALID]"));
        assert!(error.contains("第 1 段第 1 个范围终点 01:23:20.000000000"));
        assert!(error.contains("源 MKV 时长 00:01:00.000000000"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_accepts_open_and_near_eof_ends_beyond_a_shorter_playlist_hint() {
        let root = temp_root("split-plan-eof");
        let mut request = fixture(&root, vec![segment("E01.mkv", vec![range(50, None)])]);
        write_mkv_duration_ms(&request.source_mkv, 60_000.0);
        request.total_duration_ns = Some(ns(30));

        for end in [
            None,
            Some(ns(60) - EOF_TOLERANCE_NS),
            Some(ns(60)),
            Some(ns(60) + EOF_TOLERANCE_NS),
        ] {
            request.segments[0].ranges[0].end_ns = end;
            let plan = validate_and_build_plan(&request).expect("final range");
            assert_eq!(plan.parts_spec, "00:00:50.000000000-");
            assert_eq!(plan.source_duration_ns, Some(ns(60)));
            assert_eq!(plan.segments[0].end_ns(), end);
        }

        request.segments[0].ranges[0].end_ns = Some(ns(60) + EOF_TOLERANCE_NS + 1);
        assert!(validate_and_build_plan(&request)
            .unwrap_err()
            .contains("终点"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_preserves_explicit_ranges_when_source_duration_is_unknown() {
        let root = temp_root("split-unknown-duration");
        let mut request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(60))])]);
        for hint in [None, Some(0), Some(ns(30)), Some(ns(60))] {
            request.total_duration_ns = hint;
            let plan = validate_and_build_plan(&request).expect("explicit end");
            assert_eq!(plan.parts_spec, "-00:01:00.000000000");
            assert_eq!(plan.source_duration_ns, None);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn split_segment_duration_uses_source_for_ranges_ending_at_eof() {
        let ranges = [
            (ns(1), Some(ns(10))),
            (ns(40), Some(ns(60) + EOF_TOLERANCE_NS)),
        ];
        assert_eq!(
            split_segment_duration_ns(ranges, Some(ns(60)), true),
            Some(ns(29))
        );
        assert_eq!(
            split_segment_duration_ns([(ns(30), None)], None, true),
            None
        );
    }

    #[test]
    fn split_output_diagnostic_lists_ranges_without_asserting_out_of_bounds() {
        let known = split_output_diagnostic(
            0,
            [(0, Some(ns(10))), (ns(20), None)],
            Some(ns(30)),
            Some(ns(60)),
            Some(1),
        );
        assert!(known.contains("第 1 段范围"), "got: {known}");
        assert!(
            known.contains("00:00:00.000000000-00:00:10.000000000"),
            "got: {known}"
        );
        assert!(
            known.contains("00:00:20.000000000 至文件末尾"),
            "got: {known}"
        );
        assert!(known.contains("退出码 1"), "got: {known}");
        assert!(known.contains("源 MKV 时长 00:00:30.000000000"));
        assert!(known.contains("播放列表时长提示 00:01:00.000000000"));
        assert!(known.contains("关键帧"), "got: {known}");
        assert!(known.contains("是否超出源文件实际时长"), "got: {known}");

        let many = split_output_diagnostic(
            0,
            (0..64).map(|index| (ns(index), None)),
            None,
            Some(0),
            Some(0),
        );
        assert!(many.contains("…"));
        assert_eq!(many.matches("至文件末尾").count(), 3);
        assert!(many.contains("源 MKV 时长未知"));
        assert!(!many.contains("播放列表时长提示"));
    }

    #[test]
    fn split_missing_output_reports_exit_code_when_source_duration_is_unknown() {
        let root = temp_root("split-missing-output");
        let mut request = fixture(&root, vec![segment("E01.mkv", vec![range(5000, None)])]);
        request.total_duration_ns = Some(ns(60));
        #[cfg(windows)]
        let (tool_name, script) = (
            "mkvmerge-stub.cmd",
            "@echo fixture warning 1>&2\r\n@exit /b 1\r\n",
        );
        #[cfg(not(windows))]
        let (tool_name, script) = (
            "mkvmerge-stub",
            "#!/bin/sh\nprintf '%s\\n' 'fixture warning' >&2\nexit 1\n",
        );
        let tool = root.join(tool_name);
        touch_tool(&tool);
        std::fs::write(&tool, script).expect("mkvmerge test stub");
        let mut env = MkvmergeEnv::for_test(vec![], vec![]);
        env.override_path = Some(tool);
        let error =
            run_mkv_split(&request, &env, &AtomicBool::new(false), &mut |_| {}).unwrap_err();

        assert!(error.starts_with("[MKV_SPLIT_OUTPUT_MISSING]"), "{error}");
        assert!(error.contains("退出码 1"), "{error}");
        assert!(error.contains("01:23:20.000000000 至文件末尾"), "{error}");
        assert!(error.contains("源 MKV 时长未知"), "{error}");
        assert!(
            error.contains("播放列表时长提示 00:01:00.000000000"),
            "{error}"
        );
        assert!(error.contains("fixture warning"), "{error}");
        assert!(std::fs::read_dir(root.join("out"))
            .unwrap()
            .next()
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_overwrite_never_replaces_a_directory_or_dangling_link() {
        let root = temp_root("split-non-file");
        let request = MkvSplitRequestDto {
            overwrite: true,
            ..fixture(&root, vec![segment("Episode.mkv", vec![range(0, Some(3))])])
        };
        let path = root.join("out").join("Episode.mkv");
        let staged = root.join("staged");
        std::fs::write(&staged, b"new video").unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("original"), b"keep").unwrap();
        assert!(validate_and_build_plan(&request).is_err());
        assert!(commit_staged_output(&staged, &path, true).is_err());
        assert_eq!(std::fs::read(path.join("original")).unwrap(), b"keep");
        #[cfg(unix)]
        {
            let link = root.join("missing.mkv");
            std::os::unix::fs::symlink("absent", &link).unwrap();
            assert!(commit_staged_output(&staged, &link, true).is_err());
            assert!(link.is_symlink());
        }
        assert!(staged.is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn commit_staged_output_overwrites_with_backup_removed() {
        let root = temp_root("split-commit");
        let target = root.join("E01.mkv");
        let staging = root.join("part-001.mkv");
        std::fs::write(&target, b"old-data").expect("old");
        std::fs::write(&staging, b"new-data").expect("new");
        let outcome = commit_staged_output(&staging, &target, true).expect("commit");
        assert_eq!(std::fs::read(&target).expect("target"), b"new-data");
        assert!(!staging.exists());
        assert!(outcome.backup_path.is_some());
        assert!(outcome.backup_removed);
        let leftovers = std::fs::read_dir(&root)
            .expect("dir")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".blushift-bak-")
            })
            .count();
        assert_eq!(leftovers, 0, "backup must be removed only after success");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_staged_output_rolls_back_when_move_fails() {
        let root = temp_root("split-rollback");
        let target = root.join("E01.mkv");
        let staging = root.join("missing-stage.mkv");
        std::fs::write(&target, b"original-user-data").expect("old");
        let error = commit_staged_output(&staging, &target, true).unwrap_err();
        assert!(error.starts_with("[CHAPTER_IO_FAILED]"), "got: {error}");
        assert!(error.contains("回滚"));
        assert_eq!(
            std::fs::read(&target).expect("target"),
            b"original-user-data",
            "user data must never be lost"
        );
        let leftovers = std::fs::read_dir(&root)
            .expect("dir")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".blushift-bak-")
            })
            .count();
        assert_eq!(leftovers, 0, "rollback must restore the original name");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_staged_output_refuses_overwrite_when_disabled() {
        let root = temp_root("split-no-overwrite");
        let target = root.join("E01.mkv");
        let staging = root.join("part-001.mkv");
        std::fs::write(&target, b"old").expect("old");
        std::fs::write(&staging, b"new").expect("new");
        let error = commit_staged_output(&staging, &target, false).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_EXISTS]"), "got: {error}");
        assert_eq!(std::fs::read(&target).expect("target"), b"old");
        assert!(staging.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn omitted_preroll_defaults_on_and_an_explicit_opt_out_round_trips() {
        let mut input = serde_json::json!({
            "sourceMkv": "film.mkv", "outputDir": "out", "segments": []
        });
        let read = |v| serde_json::from_value::<MkvSplitRequestDto>(v).unwrap();
        assert!(read(input.clone()).true_hd_preroll);
        input["trueHdPreroll"] = false.into();
        let off = read(input.clone());
        assert!(!off.true_hd_preroll);
        let encoded = serde_json::to_value(&off).unwrap();
        assert_eq!(encoded["trueHdPreroll"], false);
        assert_eq!(read(encoded), off);
        for invalid in [serde_json::Value::Null, "false".into(), 1.into()] {
            input["trueHdPreroll"] = invalid;
            assert!(serde_json::from_value::<MkvSplitRequestDto>(input.clone()).is_err());
        }
    }

    #[test]
    fn dto_serialization_is_camel_case() {
        let request = MkvSplitRequestDto {
            source_mkv: "/m/source.mkv".to_string(),
            output_dir: "/m/out".to_string(),
            segments: vec![SplitSegmentInputDto {
                file_name: "E01.mkv".to_string(),
                ranges: vec![SplitRangeInputDto {
                    start_ns: 0,
                    end_ns: Some(1),
                }],
            }],
            total_duration_ns: Some(2),
            true_hd_preroll: true,
            overwrite: true,
        };
        let value = serde_json::to_value(&request).expect("serialize");
        assert_eq!(value["sourceMkv"], "/m/source.mkv");
        assert_eq!(value["segments"][0]["ranges"][0]["endNs"], 1);
        assert_eq!(value["totalDurationNs"], 2);
        assert_eq!(value["trueHdPreroll"], true);
        assert!(value.get("source_mkv").is_none());
        let round_trip: MkvSplitRequestDto = serde_json::from_value(value).expect("deserialize");
        assert_eq!(round_trip, request);
    }

    #[test]
    fn unsupported_track_is_distinct_from_other_mkvmerge_errors() {
        let line = "Error: The track ID 12 from the file '演唱会.mkv' cannot be split. Splitting tracks of this type is not supported.";
        for (stdout, stderr) in [
            (format!("progress\r\n{line}\r\n"), ""),
            (String::new(), line),
        ] {
            let error = mkvmerge_split_failure(Some(2), &stdout, stderr);
            assert!(error.starts_with("[MKV_SPLIT_UNSUPPORTED_TRACK]"));
            assert!(error.contains("12"));
            assert!(!error.contains("演唱会.mkv"));
        }
        for (status, text) in [
            (None, line),
            (Some(2), "Error: cannot open the file 'cannot be split.mkv'"),
            (
                Some(2),
                "Error: The track ID 0 from the file 'test.mkv' is not valid.",
            ),
        ] {
            assert!(mkvmerge_split_failure(status, text, "").starts_with("[MKVMERGE_FAILED]"));
        }
    }

    #[test]
    fn mkvmerge_locale_and_argv_omit_ui_language_on_non_windows() {
        let staging = Path::new("/tmp/part.mkv");
        let source = Path::new("/tmp/source.mkv");
        let argv = build_mkvmerge_split_argv(staging, "parts:-00:01:00.000000000", source);
        let mut command = Command::new(MKVMERGE_EXE);
        configure_mkvmerge_locale(&mut command);
        let cmd_args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        #[cfg(windows)]
        {
            assert!(MKVMERGE_USES_UI_LANGUAGE_EN);
            assert_eq!(cmd_args, vec!["--ui-language", "en"]);
            assert_eq!(argv[0], "--ui-language");
            assert_eq!(argv[1], "en");
            assert_eq!(argv[2], "-o");
            assert_eq!(argv[4], "--split");
        }
        #[cfg(not(windows))]
        {
            assert!(!MKVMERGE_USES_UI_LANGUAGE_EN);
            assert!(
                cmd_args.is_empty(),
                "Linux/Unix 不得传 --ui-language en，实际：{cmd_args:?}"
            );
            assert!(
                !argv.iter().any(|arg| arg == "--ui-language"),
                "Linux/Unix argv 不得包含 --ui-language：{argv:?}"
            );
            assert_eq!(argv[0], "-o");
            assert_eq!(argv[2], "--split");
            let envs: Vec<(String, Option<String>)> = command
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|val| val.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert!(envs.contains(&("LC_ALL".to_string(), Some("C.UTF-8".to_string()))));
            assert!(envs.contains(&("LANG".to_string(), Some("C.UTF-8".to_string()))));
            assert!(envs.contains(&("LANGUAGE".to_string(), Some("C".to_string()))));
        }
    }
}
