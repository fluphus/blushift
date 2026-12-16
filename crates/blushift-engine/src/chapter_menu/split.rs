//! MPLS 时间轴无损 MKV 分割：调用 **mkvmerge** 的 `--split parts:` 按时间范围切分。
//!
//! # 为什么用 mkvmerge（而不是重新封装/转码）
//!
//! `mkvmerge --split parts:start-end[,[+]start2-end2,...]` 只做 **Matroska 层重封装**：
//! 不重新编码音视频、不丢轨道、不改变编码参数；每个 `parts:` 项生成一个输出文件，
//! 以 `+` 开头的项**追加**到前一个输出文件（用于把不连续的章节范围合并进同一集）。
//! 因此它可以精确按 MPLS PlayListMark 时间轴把一张盘切成多集，同时保持无损。
//!
//! 工具发现顺序与 `tools --json` 和核心章节命令一致，由 `blushift_core` 统一解析。
//!
//! 发现过程只读取目录设置、文件元数据和 Windows 注册表。找不到时返回
//! `[MKVMERGE_NOT_FOUND]` 并附 MKVToolNix 官方下载页。
//!
//! # 安全/一致性边界
//!
//! - **先校验后执行**：源 MKV（绝对路径/普通文件/`.mkv`/非空）、输出目录、
//!   全部分段文件名、全部时间范围的顺序/上限都在启动 mkvmerge **之前**完成；任何校验
//!   失败都不会创建目录、不会启动进程、不会触碰磁盘上的目标文件；
//! - **源时长校验**：用 MKV 头部时长校验起点和终点，末段终点保留 EOF 容差。
//!   `totalDurationNs` 用于提示播放列表时长。源时长未知时按请求范围交给 mkvmerge；
//! - **绝不覆盖源文件**：目标路径与源 MKV 做大小写不敏感（含 canonicalize）比较；
//! - 目标文件已存在且 `overwrite=false` → `[MKV_SPLIT_EXISTS]`（列出已存在文件名），
//!   在启动 mkvmerge 之前拒绝；`overwrite=true` 才会先删除旧目标再原子 rename；
//! - **开放式端点**（关键）：`startNs == 0` 写成空起点（`-HH:MM:SS.nnnnnnnnn`），避免
//!   mkvmerge 因首帧 PTS > 0 丢掉初始关键帧；最后一段最后一个范围若 `endNs` 缺省、
//!   或与 MPLS 总时长相差 ≤ 0.5s，写成空终点（`HH:MM:SS.nnnnnnnnn-`），避免结尾几帧
//!   被裁掉；单段且首尾全开（等于整文件复制）直接 `[MKV_SPLIT_NOOP]` 拒绝；
//! - **隔离 staging**：mkvmerge 只写 `<输出目录>\.blushift-split-<pid>-<seq>\part.mkv`，
//!   RAII 守卫在成功/失败/取消/超时后都会删除 staging（含未 rename 的中间文件）；
//! - **有界执行**：1 小时超时强杀、stdout/stderr 有界捕获、进度事件按百分比变化节流；
//!   `mkvmerge` 退出码 `0`=成功、`1`=成功但有警告、其它=`[MKVMERGE_FAILED]`（不伪造成功）；
//! - 取消：命令层单任务槽位 + [`CancelToken`]；取消时 kill + wait 并清理 staging，
//!   返回 `[MKV_SPLIT_CANCELLED]`。

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use blushift_core::chapter::split as core_split;
use blushift_core::platform::paths::{EnvMap, PlatformPaths};
use blushift_core::platform::tools::{self, Tool};

use crate::deps::CancelToken;

use super::apply;
use super::{coded, codes};

pub use super::apply::MkvpropeditSource as MkvmergeSource;

pub use core_split::{
    MKVMERGE_ENV_OVERRIDE, MKVMERGE_ENV_OVERRIDE_PATH, MKVMERGE_EXE, MkvSplitOutputFileDto,
    MkvmergeLocation,
};
/// 单次分割最多输出分段数（防止误传大数组把任务拖死）。
pub const MAX_SPLIT_SEGMENTS: usize = 200;
/// 单个分段最多时间范围数（多个不连续范围用 `+` 合并进同一文件）。
pub const MAX_SPLIT_RANGES_PER_SEGMENT: usize = 64;
/// mkvmerge 超时：40 GB 蓝光 remux 在慢速 HDD 上也可能需要数分钟，留足 1 小时。
pub const MKVMERGE_TIMEOUT: Duration = Duration::from_secs(3600);
/// 进度事件名（payload = [`MkvSplitProgressDto`]）。
pub const MKV_SPLIT_PROGRESS_EVENT: &str = "mkvsplit://progress";
pub use core_split::EOF_TOLERANCE_NS;

/// 分段文件名字符数上限。
const MAX_FILE_NAME_CHARS: usize = 200;
/// `--split parts:` 参数长度上限。
///
/// Windows `CreateProcess` 命令行上限约 32767 个 UTF-16 单元，还要容纳 exe 路径、
/// staging 路径与源 MKV 路径；这里给 spec 留 20000 字符预算，超出时在启动进程前
/// 明确拒绝（否则会得到难以理解的 OS error 206）。Linux 的 ARG_MAX 更大，但同样的
/// 保守预算可避免跨平台产物/脚本在 Windows 上失效。
const MAX_PARTS_SPEC_CHARS: usize = 20_000;
/// 最多收集的警告行数（防止异常输出撑爆内存/UI）。
const MAX_WARNING_LINES: usize = 100;
/// 单条警告文本字符数上限。
const MAX_WARNING_CHARS: usize = 500;
/// stdout/stderr 有界捕获上限（保留尾部，错误通常在最后）。
const MAX_STREAM_CAPTURE_BYTES: usize = 64 * 1024;
/// 单行长度上限（超出视为垃圾行丢弃，避免无限增长）。
const MAX_STREAM_LINE_BYTES: usize = 16 * 1024;
/// 进程退出后等待管道关闭的宽限期（防孙进程继承管道句柄导致永久阻塞）。
const STREAM_DRAIN_GRACE: Duration = Duration::from_secs(2);
/// 失败信息里输出摘要的字符上限。
const MAX_ERROR_EXCERPT_CHARS: usize = 2000;

// ─── 工具发现 ────────────────────────────────────────────────────────────────

/// mkvmerge 发现环境（可注入；单测不触碰真实安装目录）。
#[derive(Debug, Clone)]
pub struct MkvmergeEnv {
    /// 显式覆盖（设置后必须存在）。
    pub override_path: Option<PathBuf>,
    /// 桌面端选定的目录，失效时自动查找。
    pub configured_directory: Option<PathBuf>,
    /// `%ProgramFiles%` / `%ProgramFiles(x86)%`（按顺序检查 `<dir>\MKVToolNix\mkvmerge.exe`）。
    pub program_dirs: Vec<PathBuf>,
    /// `PATH` 目录（只查文件，不执行）。
    pub path_dirs: Vec<PathBuf>,
    /// 依赖根（按顺序检查 `<root>\mkvtoolnix\mkvmerge.exe` 与版本子目录）。
    pub deps_roots: Vec<(PathBuf, MkvmergeSource)>,
    /// Windows 注册表中的 MKVToolNix 安装目录（最后检查）。
    pub registry_dirs: Vec<PathBuf>,
}

impl MkvmergeEnv {
    /// 生产环境（包含 Windows 安装程序的注册表候选目录）。
    pub fn from_process() -> Self {
        let paths = PlatformPaths::from_process();
        let env = EnvMap::from_process();
        let snapshot = core_split::MkvmergeEnv::from_platform_paths(&paths, &env);
        Self {
            registry_dirs: if cfg!(all(windows, not(test))) && snapshot.override_path.is_none() {
                tools::windows_registry_install_dirs(Tool::MkvMerge)
            } else {
                Vec::new()
            },
            override_path: snapshot.override_path,
            configured_directory: snapshot.configured_directory,
            program_dirs: snapshot.program_dirs,
            path_dirs: snapshot.path_dirs,
            deps_roots: snapshot.deps_roots,
        }
    }

    /// 从既有 mkvpropedit 发现环境派生（同一 MKVToolNix 安装布局）。
    ///
    /// 显式覆盖只沿用目录：覆盖项 `...\mkvpropedit.exe` 会映射成同目录的
    /// `mkvmerge.exe`，绝不把 mkvpropedit 自身误当成 mkvmerge。
    // 保留给单环境状态查询/单测；生产 `chapter_tool_status` 直接用 `from_process`
    // 独立读取 `BLUSHIFT_MKVMERGE`。
    #[allow(dead_code)]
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
        }
    }

    /// 测试/注入用环境（不读真实环境变量）。
    #[cfg(test)]
    pub fn for_test(program_dirs: Vec<PathBuf>, path_dirs: Vec<PathBuf>) -> Self {
        Self {
            override_path: None,
            configured_directory: None,
            program_dirs,
            path_dirs,
            deps_roots: Vec::new(),
            registry_dirs: Vec::new(),
        }
    }
}

/// 定位 mkvmerge；找不到返回结构化错误（含安装提示）。
pub fn resolve_mkvmerge(env: &MkvmergeEnv) -> Result<MkvmergeLocation, String> {
    let location = core_split::resolve_mkvmerge(&core_split::MkvmergeEnv {
        override_path: env.override_path.clone(),
        configured_directory: env.configured_directory.clone(),
        program_dirs: env.program_dirs.clone(),
        path_dirs: env.path_dirs.clone(),
        deps_roots: env.deps_roots.clone(),
        registry_dirs: env.registry_dirs.clone(),
    })?;
    super::tool_directory::verify_managed(&location.path, &env.deps_roots)?;
    Ok(location)
}

// ─── DTO ─────────────────────────────────────────────────────────────────────

/// 一个待切割时间范围（`endNs = null` = 到文件末尾）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitRangeInputDto {
    pub start_ns: u64,
    pub end_ns: Option<u64>,
}

/// 一个输出分段：文件名 + 一个或多个（用 `+` 合并的）时间范围。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitSegmentInputDto {
    /// 目标文件名（如 `Frieren - E01.mkv`；不允许路径分隔符）。
    pub file_name: String,
    pub ranges: Vec<SplitRangeInputDto>,
}

/// `chapter_mkv_split` 请求。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvSplitRequestDto {
    /// 源 MKV 绝对路径（必须是已存在的非空 `.mkv` 文件）。
    pub source_mkv: String,
    /// 输出目录（不存在时在执行阶段 `create_dir_all`；已存在则必须是目录）。
    pub output_dir: String,
    pub segments: Vec<SplitSegmentInputDto>,
    /// MPLS 播放列表时长提示。
    pub total_duration_ns: Option<u64>,
    /// 目标文件已存在时是否覆盖（默认 false，先校验再执行）。
    #[serde(default)]
    pub overwrite: bool,
}

/// `chapter_mkv_split` 返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvSplitResultDto {
    pub job_id: String,
    pub source_mkv: String,
    pub output_dir: String,
    pub tool_path: String,
    pub tool_source: String,
    /// 实际传给 mkvmerge 的 `--split parts:...` 规格（诊断用）。
    pub parts_spec: String,
    pub outputs: Vec<MkvSplitOutputFileDto>,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
    pub message: String,
}

/// 分割进度事件（`mkvsplit://progress`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvSplitProgressDto {
    pub job_id: String,
    /// `preparing` / `splitting` / `finalizing` / `done` / `cancelled` / `error`。
    pub phase: String,
    /// 0.0..=100.0。
    pub percent: f64,
    pub message: String,
}

// ─── 纯校验 / 计划 ───────────────────────────────────────────────────────────

/// 已校验并规整的时间范围（相邻连续范围已合并）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSplitRange {
    pub start_ns: u64,
    pub end_ns: Option<u64>,
}

/// 已校验的分段计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSplitSegment {
    pub index: usize,
    pub file_name: String,
    pub target_path: PathBuf,
    pub ranges: Vec<PlannedSplitRange>,
}

impl PlannedSplitSegment {
    /// 分段起点（第一个范围的起点）。
    pub fn start_ns(&self) -> u64 {
        self.ranges.first().map(|range| range.start_ns).unwrap_or(0)
    }

    /// 分段终点（最后一个范围的终点；开放式结尾为 `None`）。
    pub fn end_ns(&self) -> Option<u64> {
        self.ranges.last().and_then(|range| range.end_ns)
    }
}

/// 已校验的完整分割计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkvSplitPlan {
    pub source_mkv: PathBuf,
    pub output_dir: PathBuf,
    pub segments: Vec<PlannedSplitSegment>,
    pub parts_spec: String,
    /// 请求中的播放列表时长提示。
    pub total_duration_ns: Option<u64>,
    pub source_duration_ns: Option<u64>,
}

/// 以只读方式校验请求并生成 `--split parts:` 规格。
///
/// 校验顺序：源 MKV → 输出目录 → 分段数量 → 每个分段的文件名/目标路径/范围；
/// 目标文件已存在（`overwrite=false`）会在全部分段校验完成后统一报出（列出所有冲突文件名）。
pub fn validate_and_build_plan(request: &MkvSplitRequestDto) -> Result<MkvSplitPlan, String> {
    let source_mkv = apply::validate_mkv_path(&request.source_mkv)?;
    build_plan(request, source_mkv)
}

fn build_plan(request: &MkvSplitRequestDto, source_mkv: PathBuf) -> Result<MkvSplitPlan, String> {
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

    let source_duration_ns = core_split::read_mkv_duration_ns(&source_mkv);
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
        if !request.overwrite && target_path.exists() {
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
            core_split::validate_source_range(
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
            // 同一分段内相邻连续范围合并（r0.end == r1.start → 一个范围）。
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

    let parts_spec = build_parts_spec(&planned_segments, source_duration_ns)?;

    // 单段且首尾全开 == 整文件复制：不是「分割」，明确拒绝（不做无意义的长耗时复制）。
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
        source_duration_ns,
    })
}

/// 校验输出目录：trim 非空、无 NUL、长度 ≤ 4096、绝对路径、不以 `-` 开头、已存在时必须是目录。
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
            format!(
                "输出目录过长（上限 {} 字符）",
                apply::MAX_MKV_PATH_CHARS
            ),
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

/// 校验单个输出文件名（Windows 安全 + 必须 `.mkv`）；返回 trim 后的名称。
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

/// 构造 `--split parts:` 规格（不含 `parts:` 前缀）。
///
/// - 每段第一个范围：`start-end`；同段后续不连续范围：`+start-end`（追加到同一输出文件）；
/// - 范围之间用 `,` 连接；
/// - `start == 0` → 空起点（`-end`）；最后一段最后一个范围的终点缺省或贴近 EOF → 空终点
///   （`start-`）。
fn build_parts_spec(
    segments: &[PlannedSplitSegment],
    source_duration_ns: Option<u64>,
) -> Result<String, String> {
    let mut spec = String::new();
    let segment_count = segments.len();
    for (segment_index, segment) in segments.iter().enumerate() {
        for (range_index, range) in segment.ranges.iter().enumerate() {
            let is_last_range =
                segment_index + 1 == segment_count && range_index + 1 == segment.ranges.len();
            let start_text = if range.start_ns == 0 {
                String::new()
            } else {
                apply::format_chapter_time_ns(range.start_ns)
            };
            let end_text =
                core_split::split_parts_range_end(range.end_ns, source_duration_ns, is_last_range)
                    .map(apply::format_chapter_time_ns)
                    .unwrap_or_default();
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

/// Windows 路径比较用的规范化文本（小写、统一 `\`、去 `\\?\` 前缀、去尾部分隔符）。
#[cfg(windows)]
fn normalize_path_for_compare(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(text.as_str());
    stripped.trim_end_matches('\\').to_lowercase()
}

/// POSIX 路径比较用的规范化文本：**保留大小写**（Linux 文件系统区分大小写），只去掉结尾 `/`
/// （根目录 `/` 保留）。
///
/// 不能沿用 Windows 的 `to_lowercase()`：`/home/me/A.mkv` 与 `/home/me/a.mkv` 在 Linux 上是
/// 两个不同文件，误判相同会把合法的输出文件名当成「覆盖源文件」拒绝。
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

/// 两个路径是否指向同一文件（词法规范化 + 双方可 canonicalize 时的真实路径比较）。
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

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum MkvFileKey {
    Path(String),
    Identity(u64, u128),
}

const MKV_BUSY: &str = "MKV_BUSY";
static ACTIVE_MKV_FILES: Mutex<BTreeSet<MkvFileKey>> = Mutex::new(BTreeSet::new());

/// Reserve MKV paths for one engine operation without holding the mutex during file I/O.
pub(super) struct MkvOperationGuard(BTreeSet<MkvFileKey>);

impl MkvOperationGuard {
    pub(super) fn try_acquire(path: &Path) -> Result<Self, String> {
        let mut guard = Self(BTreeSet::new());
        guard.reserve([path])?;
        Ok(guard)
    }

    fn reserve<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) -> Result<(), String> {
        let paths: Vec<_> = paths
            .into_iter()
            .map(|path| (path, mkv_file_keys(path)))
            .collect();
        let mut active = ACTIVE_MKV_FILES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (path, keys) in &paths {
            if keys
                .iter()
                .any(|key| active.contains(key) && !self.0.contains(key))
            {
                return Err(coded(
                    MKV_BUSY,
                    format!(
                        "MKV 正在写入章节或分割（{}）。请等待当前任务完成后重试。",
                        path.display()
                    ),
                ));
            }
        }
        self.0.extend(paths.into_iter().flat_map(|(_, keys)| keys));
        active.extend(self.0.iter().cloned());
        Ok(())
    }
}

impl Drop for MkvOperationGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE_MKV_FILES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for key in &self.0 {
            active.remove(key);
        }
    }
}

fn mkv_file_keys(path: &Path) -> Vec<MkvFileKey> {
    let mut keys = vec![MkvFileKey::Path(normalize_path_for_compare(path))];
    // The directory entry stays reserved when a split creates or replaces it.
    if let Some((parent, name)) = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(path.file_name())
    {
        keys.push(MkvFileKey::Path(normalize_path_for_compare(
            &parent.join(name),
        )));
    }
    if let Ok(canonical) = path.canonicalize() {
        keys.push(MkvFileKey::Path(normalize_path_for_compare(&canonical)));
    }
    keys.extend(mkv_file_identity(path));
    keys
}

#[cfg(unix)]
fn mkv_file_identity(path: &Path) -> Option<MkvFileKey> {
    use std::os::unix::fs::MetadataExt;

    let metadata = path.metadata().ok()?;
    Some(MkvFileKey::Identity(
        metadata.dev(),
        u128::from(metadata.ino()),
    ))
}

#[cfg(windows)]
fn mkv_file_identity(path: &Path) -> Option<MkvFileKey> {
    use std::ffi::c_void;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[repr(C)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: [u8; 16],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: RawHandle,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
    }

    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_ID_INFO_CLASS: i32 = 18;
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    let mut info = FileIdInfo {
        volume_serial_number: 0,
        file_id: [0; 16],
    };
    // SAFETY: the open handle and writable FILE_ID_INFO buffer live through this call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            (&mut info as *mut FileIdInfo).cast(),
            std::mem::size_of::<FileIdInfo>() as u32,
        )
    };
    (ok != 0 && info.file_id != [0; 16]).then_some(MkvFileKey::Identity(
        info.volume_serial_number,
        u128::from_le_bytes(info.file_id),
    ))
}

#[cfg(not(any(unix, windows)))]
fn mkv_file_identity(_path: &Path) -> Option<MkvFileKey> {
    None
}

// ─── 进度解析 ────────────────────────────────────────────────────────────────

/// 解析 mkvmerge 进度行（`Progress: 42%` / `进度: 42%` / 带 `\r`）。
///
/// 纯函数；返回夹在 `0..=100` 的值。一行里出现多次进度时取最后一次。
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

// ─── 执行 ────────────────────────────────────────────────────────────────────

/// 单次 mkvmerge 运行结果（已确认退出码与输出摘要）。
struct MkvmergeRun {
    status_code: Option<i32>,
    warnings: Vec<String>,
    stdout: String,
    stderr: String,
}

/// mkvmerge 输出的一行（区分 stdout/stderr，便于解析与错误摘要）。
enum StreamLine {
    Stdout(String),
    Stderr(String),
}

/// 进度回调节流器（仅在百分比变化时发事件）。
struct ProgressSink<'a> {
    job_id: String,
    percent: f64,
    last_split_percent: Option<u8>,
    callback: &'a mut dyn FnMut(MkvSplitProgressDto),
}

impl<'a> ProgressSink<'a> {
    fn new(job_id: String, callback: &'a mut dyn FnMut(MkvSplitProgressDto)) -> Self {
        Self {
            job_id,
            percent: 0.0,
            last_split_percent: None,
            callback,
        }
    }

    fn emit(&mut self, phase: &str, percent: f64, message: impl Into<String>) {
        self.percent = percent.clamp(0.0, 100.0);
        (self.callback)(MkvSplitProgressDto {
            job_id: self.job_id.clone(),
            phase: phase.to_string(),
            percent: self.percent,
            message: message.into(),
        });
    }

    fn splitting(&mut self, percent: u8) {
        if self.last_split_percent == Some(percent) {
            return;
        }
        self.last_split_percent = Some(percent);
        self.emit("splitting", f64::from(percent), format!("正在分割：{percent}%"));
    }
}

/// staging 目录 RAII 守卫：成功/失败/取消/超时/panic 都会删除整个 staging 目录。
struct StagingDirGuard {
    path: PathBuf,
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 生成任务 id（`mkvsplit-<pid>-<nanos>-<seq>`）。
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

/// 在输出目录内创建唯一 staging 子目录。
fn create_staging_dir(output_dir: &Path) -> Result<PathBuf, String> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = output_dir.join(format!(
            ".blushift-split-{}-{}",
            std::process::id(),
            sequence
        ));
        match std::fs::create_dir(&candidate) {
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

/// 执行一次完整分割（校验 → 发现工具 → mkvmerge → 校验产物 → rename）。
///
/// `env` 可注入（单测零真实安装目录）；`cancel` 由命令层单任务槽位持有；
/// `progress` 接收阶段/百分比事件。任何失败都返回 `[CODE] 中文说明`，不伪造成功。
pub fn run_mkv_split(
    request: &MkvSplitRequestDto,
    env: &MkvmergeEnv,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(MkvSplitProgressDto),
) -> Result<MkvSplitResultDto, String> {
    let started = Instant::now();
    let job_id = new_job_id();
    let mut sink = ProgressSink::new(job_id.clone(), progress);
    sink.emit("preparing", 0.0, "正在校验分割请求…");

    let outcome = execute_split(request, env, cancel, &mut sink, &job_id, started);
    match outcome {
        Ok(result) => {
            sink.emit("done", 100.0, result.message.clone());
            Ok(result)
        }
        Err(error) => {
            let percent = sink.percent;
            if is_cancelled_error(&error) {
                sink.emit("cancelled", percent, "分割已取消：临时文件已清理");
            } else {
                sink.emit("error", percent, "分割失败");
            }
            Err(error)
        }
    }
}

fn is_cancelled_error(error: &str) -> bool {
    error.starts_with(&format!("[{}]", codes::MKV_SPLIT_CANCELLED))
}

fn execute_split(
    request: &MkvSplitRequestDto,
    env: &MkvmergeEnv,
    cancel: &CancelToken,
    sink: &mut ProgressSink<'_>,
    job_id: &str,
    started: Instant,
) -> Result<MkvSplitResultDto, String> {
    // 1) 全部输入校验先于任何目录创建/进程启动。
    let source_mkv = apply::validate_mkv_path(&request.source_mkv)?;
    let mut mkv_guard = MkvOperationGuard::try_acquire(&source_mkv)?;
    let plan = build_plan(request, source_mkv)?;
    let tool = resolve_mkvmerge(env)?;
    if cancel.is_cancelled() {
        return Err(coded(
            codes::MKV_SPLIT_CANCELLED,
            "分割已取消（尚未启动 mkvmerge）",
        ));
    }

    // 2) 输出目录只在执行阶段创建（校验已通过）。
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

    mkv_guard.reserve(
        plan.segments
            .iter()
            .map(|segment| segment.target_path.as_path()),
    )?;
    let staging_dir = create_staging_dir(&plan.output_dir)?;
    let _staging_guard = StagingDirGuard {
        path: staging_dir.clone(),
    };
    let staging_output = staging_dir.join("part.mkv");
    let parts_argument = format!("parts:{}", plan.parts_spec);

    // 3) 启动 mkvmerge（固定参数、无 shell、Windows 下 CREATE_NO_WINDOW）。
    // 源路径已校验为绝对路径（盘符/UNC 开头），永远不会被 mkvmerge 当成选项，
    // 因此不需要 `--`（`--` 在部分 mkvmerge 版本上语义不同，直接省略更安全）。
    sink.emit(
        "splitting",
        0.0,
        format!("已启动 mkvmerge，正在切割 {} 个分段…", plan.segments.len()),
    );
    let mut command = Command::new(&tool.path);
    // 统一复用 core 的平台化语言配置：Windows 传 `--ui-language en`；Linux/Unix 用
    // `LC_ALL=C`/`LANG=C`，避免 Ubuntu MKVToolNix 97+ 因无 'en' 翻译文件而退出码 2。
    blushift_core::chapter::split::configure_mkvmerge_locale(&mut command);
    command
        .arg("-o")
        .arg(&staging_output)
        .arg("--split")
        .arg(&parts_argument)
        .arg(&plan.source_mkv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        /// Win32 `CREATE_NO_WINDOW`：GUI 进程启动 console 程序时不闪黑窗。
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|error| {
        coded(
            codes::MKVMERGE_FAILED,
            format!(
                "无法启动 mkvmerge（{}）：{error}；请确认文件未被安全软件拦截且版本可执行",
                tool.path.display()
            ),
        )
    })?;

    let run = watch_mkvmerge(&mut child, cancel, sink)?;

    // 4) 退出码：0 = 成功；1 = 成功但有警告；其它 = 失败（mkvmerge 约定）。
    let mut warnings = run.warnings;
    match run.status_code {
        Some(0) => {}
        Some(1) => {
            if warnings.is_empty() {
                warnings.push(
                    "mkvmerge 退出码 1（有警告，但未捕获到警告文本）：请检查输出文件是否完整"
                        .to_string(),
                );
            }
        }
        other => {
            return Err(coded(
                codes::MKVMERGE_FAILED,
                format!(
                    "mkvmerge 分割失败（退出码 {other:?}）：{}",
                    combined_excerpt(&run.stdout, &run.stderr)
                ),
            ));
        }
    }

    // 5) 先确认全部预期 staging 产物存在且非空，再移动（避免部分移动后才报缺文件）。
    let mut staged: Vec<(&PlannedSplitSegment, PathBuf, u64)> =
        Vec::with_capacity(plan.segments.len());
    for segment in &plan.segments {
        let diagnostic = || {
            core_split::split_output_diagnostic(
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
        let numbered = staging_dir.join(format!("part-{:03}.mkv", segment.index + 1));
        let candidate = if numbered.is_file() {
            numbered
        } else if plan.segments.len() == 1 && staging_output.is_file() {
            // mkvmerge 只产生一个输出文件时不会加 `-001` 后缀（实测 v103）。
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

    // 6) 移动到最终目标（staging 与目标同一目录，rename 原子且不跨卷）。
    //    WP7 #3：复用 core 的 commit_staged_output —— 覆盖前把旧文件移到
    //    `<target>.blushift-bak-<seq>`，rename 失败时回滚旧文件；成功后才删除备份。
    //    这样 GUI/WebUI/CLI 三个宿主共享同一套原子覆盖语义，绝不会静默丢用户数据。
    sink.emit("finalizing", 100.0, "正在整理输出文件…");
    let mut outputs = Vec::with_capacity(staged.len());
    for (segment, staging_file, size_bytes) in staged {
        // 不重启外部工具。仅读取成品的 MKV 文件头，保留原始请求区间用于比对。
        let measured_duration_ns = core_split::read_mkv_duration_ns(&staging_file);
        let commit = blushift_core::chapter::split::commit_staged_output(
            &staging_file,
            &segment.target_path,
            request.overwrite,
        )?;
        if let (Some(backup), false) = (commit.backup_path.as_ref(), commit.backup_removed) {
            warnings.push(format!(
                "覆盖成功，但旧文件备份未能删除（可手动删除）：{}",
                backup.display()
            ));
        }
        let duration_ns = core_split::split_segment_duration_ns(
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
        });
    }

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
        outputs,
        warnings,
        elapsed_ms,
        message,
    })
}

/// 读取 mkvmerge stdout/stderr，直到进程退出；处理取消与超时。
fn watch_mkvmerge(
    child: &mut Child,
    cancel: &CancelToken,
    sink: &mut ProgressSink<'_>,
) -> Result<MkvmergeRun, String> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (sender, receiver) = mpsc::channel::<StreamLine>();
    // 读线程启动失败时必须先回收子进程，否则 mkvmerge 会继续写 staging（随后被守卫删除）。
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
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(coded(
                codes::MKV_SPLIT_CANCELLED,
                "分割已取消：mkvmerge 已终止，staging 临时文件已清理",
            ));
        }
        if status_code.is_none() && Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(coded(
                codes::MKVMERGE_FAILED,
                format!(
                    "mkvmerge 超时（{}s），已强制结束并清理 staging 临时文件",
                    MKVMERGE_TIMEOUT.as_secs()
                ),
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
                    return Err(coded(
                        codes::MKVMERGE_FAILED,
                        format!("等待 mkvmerge 退出失败：{error}"),
                    ));
                }
            }
        }

        match receiver.recv_timeout(Duration::from_millis(40)) {
            Ok(StreamLine::Stdout(line)) => {
                handle_stream_line(
                    &line,
                    true,
                    &mut stdout_capture,
                    &mut stderr_capture,
                    &mut warnings,
                    sink,
                );
            }
            Ok(StreamLine::Stderr(line)) => {
                handle_stream_line(
                    &line,
                    false,
                    &mut stdout_capture,
                    &mut stderr_capture,
                    &mut warnings,
                    sink,
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                streams_closed = true;
            }
        }

        if streams_closed && status_code.is_none() {
            // 管道已关闭但进程尚未退出：短暂让出 CPU，避免忙等。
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

/// 处理一行 stdout/stderr：进度、警告、有界摘要。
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

/// 启动后台读线程：按 `\r`/`\n` 拆行（mkvmerge 用 `\r` 刷新 `Progress:`）。
fn spawn_line_reader(
    pipe: Option<impl Read + Send + 'static>,
    sender: mpsc::Sender<StreamLine>,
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

/// 识别 mkvmerge 警告行（英文 `Warning:` / 德文 `Warnung:` / 中文 `警告`）。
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

/// 有界追加一行（保留尾部；错误通常出现在输出末尾）。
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

/// 裁掉文本前部，使剩余长度 ≤ `keep_at_most` 字节（对齐 UTF-8 边界）。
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

// ─── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapter_menu::apply::MAX_CHAPTER_START_NS;
    use crate::deps::smoke::{CommandRunner, SystemCommandRunner};
    use crate::deps::test_support::TempDir;

    fn ns(seconds: u64) -> u64 {
        seconds * 1_000_000_000
    }

    /// 测试夹具：Unix 上给假 mkvmerge 加可执行位（core 的可执行检查要求 `0o111`）。
    #[allow(dead_code)]
    fn make_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
            permissions.set_mode(permissions.mode() | 0o755);
            std::fs::set_permissions(path, permissions).expect("chmod");
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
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

    /// 源 MKV 在 `<root>/source.mkv`，输出目录 `<root>/out`。
    fn fixture(root: &TempDir, segments: Vec<SplitSegmentInputDto>) -> MkvSplitRequestDto {
        let source = root.write("source.mkv", b"matroska-stub");
        let output = root.mkdir("out");
        MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output.to_string_lossy().into_owned(),
            segments,
            total_duration_ns: None,
            overwrite: false,
        }
    }

    fn write_mkv_duration_ms(root: &TempDir, duration_ms: f32) {
        // EBML DocType, unknown-size Segment, and Info with a float Duration.
        let mut header = vec![0x1a, 0x45, 0xdf, 0xa3, 0x8b, 0x42, 0x82, 0x88];
        header.extend_from_slice(b"matroska");
        header.extend_from_slice(&[
            0x18, 0x53, 0x80, 0x67, 0xff, 0x15, 0x49, 0xa9, 0x66, 0x87, 0x44, 0x89, 0x84,
        ]);
        header.extend_from_slice(&duration_ms.to_be_bytes());
        root.write("source.mkv", &header);
    }

    // ── 进度解析 ──────────────────────────────────────────────────────────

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
            // POSIX 区分大小写：不能把 A.mkv 与 a.mkv 当成同一文件。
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
        // 夹紧上限，绝不返回 > 100。
        assert_eq!(parse_mkvmerge_progress("Progress: 150%"), Some(100));
        assert_eq!(parse_mkvmerge_progress("Progress: 99999999999%"), Some(100));
        // 非进度行 / 缺 % / 缺数字 → None。
        assert_eq!(parse_mkvmerge_progress("Multiplexing took 2 seconds."), None);
        assert_eq!(parse_mkvmerge_progress("Progress: 42"), None);
        assert_eq!(parse_mkvmerge_progress("Progress: %"), None);
        assert_eq!(parse_mkvmerge_progress(""), None);
        assert_eq!(parse_mkvmerge_progress("进度 42%"), None);
    }

    // ── 工具发现 ──────────────────────────────────────────────────────────

    #[test]
    fn mkvmerge_discovery_respects_priority_and_reports_install_hint() {
        let root = TempDir::new("split-discovery");
        let program_files = root.mkdir("programfiles");
        let tool = root.write(&format!("programfiles/MKVToolNix/{MKVMERGE_EXE}"), b"stub");
        make_executable(&tool);
        let path_dir = root.mkdir("bin");
        let path_tool = root.write(&format!("bin/{MKVMERGE_EXE}"), b"stub");
        make_executable(&path_tool);
        let deps_root = root.path().join("deps");
        let deps_tool = root.write(&format!("deps/mkvtoolnix/90.0/{MKVMERGE_EXE}"), b"stub");
        make_executable(&deps_tool);
        let registry_tool = root.write(&format!("registry/{MKVMERGE_EXE}"), b"stub");
        make_executable(&registry_tool);
        let mut env = MkvmergeEnv::for_test(vec![program_files], vec![path_dir]);
        env.deps_roots.push((deps_root, MkvmergeSource::AppDeps));
        env.registry_dirs.push(root.path().join("registry"));

        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, tool);
        assert_eq!(location.source, MkvmergeSource::ProgramFiles);

        env.program_dirs.clear();
        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, path_tool);
        assert_eq!(location.source, MkvmergeSource::Path);

        env.path_dirs.clear();
        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, deps_tool);
        assert_eq!(location.source, MkvmergeSource::AppDeps);

        env.deps_roots.clear();
        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, registry_tool);
        assert_eq!(location.source, MkvmergeSource::Registry);

        // 找不到 → 明确 NOT_FOUND + 安装提示。
        let empty = MkvmergeEnv::for_test(vec![], vec![]);
        let error = resolve_mkvmerge(&empty).unwrap_err();
        assert!(error.starts_with("[MKVMERGE_NOT_FOUND]"), "got: {error}");
        assert!(
            error.contains(apply::MKVTOOLNIX_DOWNLOAD_URL),
            "got: {error}"
        );

        // 显式覆盖不存在：不静默回退到 PATH。
        let mut override_env = MkvmergeEnv::for_test(vec![], vec![root.path().join("bin")]);
        override_env.override_path = Some(root.path().join("missing").join(MKVMERGE_EXE));
        let error = resolve_mkvmerge(&override_env).unwrap_err();
        assert!(error.starts_with("[MKVMERGE_NOT_FOUND]"), "got: {error}");
        assert!(error.contains(MKVMERGE_ENV_OVERRIDE), "got: {error}");
    }

    #[test]
    fn mkvmerge_env_derived_from_propedit_env_maps_sibling_exe() {
        let root = TempDir::new("split-derived-env");
        let mut propedit_env = apply::MkvpropeditEnv::for_test(vec![], vec![]);
        propedit_env.override_path =
            Some(root.path().join(format!("MKVToolNix/{}", apply::MKVPROPEDIT_EXE)));
        let merge_env = MkvmergeEnv::from_propedit_env(&propedit_env);
        assert_eq!(
            merge_env.override_path,
            Some(root.path().join(format!("MKVToolNix/{MKVMERGE_EXE}")))
        );
    }

    // ── 计划构建 ──────────────────────────────────────────────────────────

    #[test]
    fn plan_builds_open_start_and_multi_segment_parts_spec() {
        let root = TempDir::new("split-plan-parts");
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
    }

    #[test]
    fn plan_coalesces_contiguous_ranges_and_promotes_eof_end() {
        let root = TempDir::new("split-plan-coalesce");
        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10)), range(10, Some(20))]),
                segment("E02.mkv", vec![range(30, Some(60))]),
            ],
        );
        write_mkv_duration_ms(&root, 60_300.0);
        request.total_duration_ns = Some(ns(120));
        let plan = validate_and_build_plan(&request).expect("plan");
        // 同段相邻连续范围合并为一个。
        assert_eq!(plan.segments[0].ranges.len(), 1);
        assert_eq!(
            plan.segments[0].ranges[0],
            PlannedSplitRange {
                start_ns: 0,
                end_ns: Some(ns(20)),
            }
        );
        // 最后一段终点距源 MKV 时长 0.3s，按开放式结尾处理。
        assert_eq!(plan.parts_spec, "-00:00:20.000000000,00:00:30.000000000-");
    }

    #[test]
    fn plan_keeps_explicit_end_when_only_playlist_is_near_eof() {
        let root = TempDir::new("split-plan-explicit-end");
        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(30, Some(60))]),
            ],
        );
        write_mkv_duration_ms(&root, 120_000.0);
        request.total_duration_ns = Some(ns(60));
        let plan = validate_and_build_plan(&request).expect("plan");
        assert_eq!(
            plan.parts_spec,
            "-00:00:10.000000000,00:00:30.000000000-00:01:00.000000000"
        );
    }

    #[test]
    fn plan_treats_open_end_range_as_final_and_adjacent_boundary_is_allowed() {
        let root = TempDir::new("split-plan-open-end");
        let request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(10, None)]),
            ],
        );
        let plan = validate_and_build_plan(&request).expect("plan");
        assert_eq!(plan.segments[1].end_ns(), None);
        assert_eq!(plan.parts_spec, "-00:00:10.000000000,00:00:10.000000000-");
    }

    #[test]
    fn plan_rejects_noop_full_file_single_segment() {
        let root = TempDir::new("split-plan-noop");
        let request = fixture(&root, vec![segment("whole.mkv", vec![range(0, None)])]);
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_NOOP]"), "got: {error}");

        // 与源 MKV 时长相差 0.5s 以内的终点会按整文件复制处理。
        let near_total = fixture(&root, vec![segment("whole2.mkv", vec![range(0, Some(60))])]);
        write_mkv_duration_ms(&root, 60_200.0);
        let error = validate_and_build_plan(&near_total).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_NOOP]"), "got: {error}");

        // 终点远离总时长 → 是真正的裁剪，允许。
        let mut trimmed = fixture(&root, vec![segment("trim.mkv", vec![range(0, Some(10))])]);
        trimmed.total_duration_ns = Some(ns(120));
        assert!(validate_and_build_plan(&trimmed).is_ok());
    }

    #[test]
    fn plan_rejects_overlapping_or_out_of_order_ranges() {
        let root = TempDir::new("split-plan-order");
        let overlap = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(5, Some(15))]),
            ],
        );
        let error = validate_and_build_plan(&overlap).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("重叠"), "got: {error}");

        let after_open_end = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, None)]),
                segment("E02.mkv", vec![range(10, Some(20))]),
            ],
        );
        let error = validate_and_build_plan(&after_open_end).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("开放式"), "got: {error}");

        let zero_length = fixture(&root, vec![segment("E01.mkv", vec![range(10, Some(10))])]);
        assert!(
            validate_and_build_plan(&zero_length)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        let beyond_limit = fixture(
            &root,
            vec![segment(
                "E01.mkv",
                vec![SplitRangeInputDto {
                    start_ns: MAX_CHAPTER_START_NS + 1,
                    end_ns: None,
                }],
            )],
        );
        assert!(
            validate_and_build_plan(&beyond_limit)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );
    }

    #[test]
    fn plan_bounds_start_and_end_using_source_duration() {
        let root = TempDir::new("split-plan-beyond-duration");
        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(60, None)]),
            ],
        );
        write_mkv_duration_ms(&root, 60_000.0);
        request.total_duration_ns = Some(ns(100));
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("第 2 段第 1 个范围起点 00:01:00.000000000"));
        assert!(error.contains("源 MKV 时长 00:01:00.000000000"));

        request.total_duration_ns = Some(ns(60));
        request.segments = vec![segment("E03.mkv", vec![range(0, Some(5000))])];
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_INPUT_INVALID]"));
        assert!(error.contains("第 1 段第 1 个范围终点 01:23:20.000000000"));

        request.total_duration_ns = Some(ns(30));
        request.segments = vec![segment("E04.mkv", vec![range(59, None)])];
        let plan = validate_and_build_plan(&request).expect("open-ended final segment");
        assert_eq!(plan.source_duration_ns, Some(ns(60)));
        assert_eq!(plan.segments[0].end_ns(), None);
        assert_eq!(plan.parts_spec, "00:00:59.000000000-");

        root.write("source.mkv", b"matroska-stub");
        let plan = validate_and_build_plan(&request).expect("unknown source duration");
        assert_eq!(plan.source_duration_ns, None);
        assert_eq!(plan.parts_spec, "00:00:59.000000000-");
    }

    #[test]
    fn plan_rejects_invalid_file_names_and_duplicates() {
        let root = TempDir::new("split-plan-names");
        let request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);

        for bad_name in [
            "",
            "   ",
            "E01",
            "E01.mkv\\E02.mkv",
            "E01/E02.mkv",
            "E01?.mkv",
            "E01*.mkv",
            "E01:2.mkv",
            "E01\".mkv",
            "E01<.mkv",
            "E01>.mkv",
            "E01|.mkv",
            ".",
            "..",
            "E01.mkv.",
            "E01\n.mkv",
        ] {
            let mut candidate = request.clone();
            candidate.segments[0].file_name = bad_name.to_string();
            let error = validate_and_build_plan(&candidate).unwrap_err();
            assert!(
                error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
                "bad name {bad_name:?} got: {error}"
            );
        }

        // > 200 字符。
        let mut long_name = request.clone();
        long_name.segments[0].file_name = format!("{}.mkv", "a".repeat(197));
        assert!(
            validate_and_build_plan(&long_name)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 大小写不敏感重复。
        let mut duplicate = request.clone();
        duplicate
            .segments
            .push(segment("e01.MKV", vec![range(10, Some(20))]));
        let error = validate_and_build_plan(&duplicate).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("重复"), "got: {error}");

        // trim 后合法名称按 trim 后的名字落盘。
        let mut padded = request.clone();
        padded.segments[0].file_name = "  E01.mkv  ".to_string();
        let plan = validate_and_build_plan(&padded).expect("trimmed name");
        assert_eq!(plan.segments[0].file_name, "E01.mkv");
    }

    #[test]
    fn plan_never_targets_the_source_mkv() {
        let root = TempDir::new("split-plan-source");
        let output_dir = root.mkdir("out");
        let source = root.write("out/Movie.mkv", b"matroska-stub");
        let request = MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            segments: vec![segment("Movie.mkv", vec![range(0, Some(10))])],
            total_duration_ns: None,
            overwrite: false,
        };
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("源文件"), "got: {error}");
    }

    #[test]
    fn plan_rejects_existing_targets_without_overwrite() {
        let root = TempDir::new("split-plan-exists");
        let request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(10, Some(20))]),
            ],
        );
        root.write("out/E01.mkv", b"old");
        root.write("out/E02.mkv", b"old");
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_EXISTS]"), "got: {error}");
        assert!(error.contains("E01.mkv"), "got: {error}");
        assert!(error.contains("E02.mkv"), "got: {error}");

        let mut overwrite = request.clone();
        overwrite.overwrite = true;
        assert!(validate_and_build_plan(&overwrite).is_ok());
    }

    #[test]
    fn plan_validates_output_dir_and_counts() {
        let root = TempDir::new("split-plan-counts");
        let base = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);

        for bad_dir in [
            "",
            "   ",
            "relative\\out",
            "C:\\temp\\bad\0dir",
            "-C:\\temp\\out",
        ] {
            let mut candidate = base.clone();
            candidate.output_dir = bad_dir.to_string();
            let error = validate_and_build_plan(&candidate).unwrap_err();
            assert!(
                error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
                "bad dir {bad_dir:?} got: {error}"
            );
        }
        // 已存在但不是目录。
        let file_as_dir = root.write("out-file", b"x");
        let mut candidate = base.clone();
        candidate.output_dir = file_as_dir.to_string_lossy().into_owned();
        assert!(
            validate_and_build_plan(&candidate)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 0 段。
        let mut empty = base.clone();
        empty.segments.clear();
        assert!(
            validate_and_build_plan(&empty)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 超过 MAX_SPLIT_SEGMENTS。
        let mut too_many = base.clone();
        too_many.segments = (0..=MAX_SPLIT_SEGMENTS)
            .map(|index| {
                segment(
                    &format!("seg-{index}.mkv"),
                    vec![range(index as u64 * 2, Some(index as u64 * 2 + 1))],
                )
            })
            .collect();
        assert!(
            validate_and_build_plan(&too_many)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 分段无范围。
        let mut no_ranges = base.clone();
        no_ranges.segments[0].ranges.clear();
        assert!(
            validate_and_build_plan(&no_ranges)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 单段范围数 > 64。
        let mut too_many_ranges = base.clone();
        too_many_ranges.segments = vec![segment(
            "E01.mkv",
            (0..=MAX_SPLIT_RANGES_PER_SEGMENT)
                .map(|index| range(index as u64 * 2, Some(index as u64 * 2 + 1)))
                .collect(),
        )];
        assert!(
            validate_and_build_plan(&too_many_ranges)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 64 个范围允许（用 `+` 合并进同一文件）。
        let mut max_ranges = too_many_ranges;
        max_ranges.segments[0].ranges.pop();
        let plan = validate_and_build_plan(&max_ranges).expect("64 ranges");
        assert_eq!(plan.segments[0].ranges.len(), 64);
        assert_eq!(plan.parts_spec.matches('+').count(), 63);
    }

    #[test]
    fn plan_rejects_parts_spec_over_command_line_budget() {
        let root = TempDir::new("split-plan-spec-budget");
        let mut request = fixture(&root, vec![segment("E00.mkv", vec![range(0, Some(1))])]);
        // 200 段 × 3 个范围 ≈ 23k 字符（> 20k 预算）。
        let mut segments = Vec::new();
        for segment_index in 0..MAX_SPLIT_SEGMENTS {
            let ranges = (0..3)
                .map(|range_index| {
                    let index = segment_index * 3 + range_index;
                    range(index as u64 * 2, Some(index as u64 * 2 + 1))
                })
                .collect();
            segments.push(segment(&format!("E{segment_index:03}.mkv"), ranges));
        }
        request.segments = segments;
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("parts 参数长度"), "got: {error}");
    }

    #[test]
    fn plan_reports_missing_or_relative_source_with_existing_codes() {
        let root = TempDir::new("split-plan-source-errors");
        let request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);

        let mut missing = request.clone();
        missing.source_mkv = root
            .path()
            .join("missing.mkv")
            .to_string_lossy()
            .into_owned();
        assert!(
            validate_and_build_plan(&missing)
                .unwrap_err()
                .starts_with("[MKV_NOT_FOUND]")
        );

        let mut relative = request;
        relative.source_mkv = "relative/source.mkv".to_string();
        assert!(
            validate_and_build_plan(&relative)
                .unwrap_err()
                .starts_with("[MKV_INPUT_INVALID]")
        );
    }

    #[test]
    fn split_rejects_reserved_source_or_overwrite_target() {
        let root = TempDir::new("split-busy");
        let mut request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);
        request.overwrite = true;
        let source = Path::new(&request.source_mkv);
        let output = root.write("out/E01.mkv", b"existing MKV");
        let tool = root.write(MKVMERGE_EXE, b"stub");
        make_executable(&tool);
        let mut env = MkvmergeEnv::for_test(vec![], vec![]);
        env.override_path = Some(tool);
        let cancel = CancelToken::new();

        for busy in [source, output.as_path()] {
            let _guard = MkvOperationGuard::try_acquire(busy).unwrap();
            let error = run_mkv_split(&request, &env, &cancel, &mut |_| {}).unwrap_err();
            assert!(error.starts_with("[MKV_BUSY]"), "got: {error}");
        }

        assert!(MkvOperationGuard::try_acquire(source).is_ok());
        assert_eq!(std::fs::read(&output).unwrap(), b"existing MKV");
        assert_eq!(std::fs::read_dir(&request.output_dir).unwrap().count(), 1);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn mkv_reservation_conflicts_with_hard_links() {
        let root = TempDir::new("mkv-busy-alias");
        let source = root.write("source.mkv", b"matroska-stub");
        let alias = root.path().join("alias.mkv");
        std::fs::hard_link(&source, &alias).unwrap();
        let _guard = MkvOperationGuard::try_acquire(&source).unwrap();

        let conflict = MkvOperationGuard::try_acquire(&alias);
        assert!(matches!(conflict, Err(error) if error.starts_with("[MKV_BUSY]")));
        let unrelated = root.write("unrelated.mkv", b"matroska-stub");
        assert!(MkvOperationGuard::try_acquire(&unrelated).is_ok());
    }

    // ── 真实 mkvmerge 集成（默认 ignore） ─────────────────────────────────

    /// 真实 mkvmerge 分割（默认 ignore；设置 `BLUSHIFT_MKVSPLIT_INTEGRATION=1`）。
    ///
    /// 用最小 WAV 造一个 3 秒 Matroska，验证：
    /// - 两段输出按 `part-001/002.mkv` 生成并 rename 到目标；
    /// - 单段输出走 `part.mkv` 回退（mkvmerge 单输出不加 `-001` 后缀）；
    /// - 开放式结尾可正常切到 EOF；进度事件覆盖 splitting/done；staging 已清理。
    #[test]
    #[ignore = "需要已安装 MKVToolNix（mkvmerge）；默认不随测试运行"]
    fn real_mkvmerge_split_roundtrip_when_enabled() {
        if std::env::var("BLUSHIFT_MKVSPLIT_INTEGRATION")
            .ok()
            .as_deref()
            != Some("1")
        {
            eprintln!("跳过：未设置 BLUSHIFT_MKVSPLIT_INTEGRATION=1");
            return;
        }
        let env = MkvmergeEnv::from_process();
        let tool = match resolve_mkvmerge(&env) {
            Ok(tool) => tool,
            Err(error) => {
                eprintln!("跳过：{error}");
                return;
            }
        };
        let root = TempDir::new("split-live");
        // 3 秒 8 kHz 8-bit mono PCM WAV（仅用于生成合法 Matroska）。
        let samples = vec![0u8; 24_000];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(&samples);
        let wav_path = root.write("silence.wav", &wav);
        let source = root.path().join("source.mkv");
        let runner = SystemCommandRunner;
        let mut merge_args: Vec<&str> = Vec::new();
        if blushift_core::chapter::split::MKVMERGE_USES_UI_LANGUAGE_EN {
            merge_args.extend(["--ui-language", "en"]);
        }
        merge_args.extend([
            "-o",
            source.to_str().unwrap(),
            "--no-date",
            wav_path.to_str().unwrap(),
        ]);
        let merge = runner
            .run_version(&tool.path, &merge_args, Duration::from_secs(60))
            .expect("mkvmerge spawn");
        assert_eq!(
            merge.status_code,
            Some(0),
            "mkvmerge 造源失败：{}",
            merge.combined()
        );

        let output_dir = root.mkdir("out");
        let request = MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            segments: vec![
                segment("E01.mkv", vec![range(0, Some(1))]),
                segment("E02.mkv", vec![range(2, None)]),
            ],
            total_duration_ns: Some(ns(3)),
            overwrite: false,
        };
        let mut events: Vec<MkvSplitProgressDto> = Vec::new();
        let result = run_mkv_split(&request, &env, &CancelToken::new(), &mut |event| {
            events.push(event);
        })
        .expect("run split");
        assert_eq!(result.outputs.len(), 2, "{result:?}");
        assert_eq!(result.parts_spec, "-00:00:01.000000000,00:00:02.000000000-");
        for output in &result.outputs {
            let path = output_dir.join(&output.file_name);
            assert!(path.is_file(), "缺少输出：{}", path.display());
            assert!(output.size_bytes > 0);
            assert_eq!(path.metadata().unwrap().len(), output.size_bytes);
            assert!(output.measured_duration_ns.is_some());
            assert_eq!(
                output.measured_duration_ns,
                core_split::read_mkv_duration_ns(&path)
            );
        }
        assert_eq!(result.outputs[0].start_ns, 0);
        assert_eq!(result.outputs[0].end_ns, Some(ns(1)));
        assert_eq!(result.outputs[0].duration_ns, Some(ns(1)));
        assert_eq!(result.outputs[1].end_ns, None);
        let source_ns = core_split::read_mkv_duration_ns(&source).expect("源 MKV 时长");
        assert!(source_ns.abs_diff(ns(3)) <= 1_000_000, "{source_ns}");
        assert_eq!(result.outputs[1].duration_ns, Some(source_ns - ns(2)));
        assert!(events.iter().any(|event| event.phase == "splitting"));
        assert!(events.last().is_some_and(|event| event.phase == "done"));
        // staging 已清理，只剩两个输出。
        let leftovers: Vec<String> = std::fs::read_dir(&output_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers.len(), 2, "staging 未清理：{leftovers:?}");
        assert!(
            leftovers
                .iter()
                .all(|name| !name.starts_with(".blushift-split-")),
            "staging 未清理：{leftovers:?}"
        );

        // 单段单输出：mkvmerge 不产生 `-001` 后缀，必须回退到 `part.mkv`。
        let single_request = MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            segments: vec![segment("E03.mkv", vec![range(0, Some(1))])],
            total_duration_ns: Some(ns(3)),
            overwrite: false,
        };
        let single =
            run_mkv_split(&single_request, &env, &CancelToken::new(), &mut |_event| {})
                .expect("single split");
        assert_eq!(single.outputs.len(), 1);
        assert!(output_dir.join("E03.mkv").is_file());
    }
}
