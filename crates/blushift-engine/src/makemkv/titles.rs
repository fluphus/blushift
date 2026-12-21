//! `makemkvcon -r --minlength=0 info` 日志 → 「抓取」页标题列表 DTO（R58）。
//!
//! 光盘信息 + 标题表（时长/大小/章节/源 mpls/假轨道徽标/原始诊断）+ HK 下载异常摘要。
//!
//! ## 约束
//!
//! - 本模块**只做解析/映射**，不启动进程、不访问光驱；命令层（`commands.rs`）负责
//!   resolver/超时/缓存与错误码；
//! - 假轨道标记**直接复用 MakeMKV 的判定**（[`crate::makemkv::fake`]），不重写算法；
//!   原始 `MSG` 文本完整保留（可能已本地化），前端可展开诊断；
//! - 时长/大小为 `None` 时前端显示「未知」，**不伪造**任何数值；
//! - HK 摘要只用 `MSG:3338/3339` code 与命令是否超时判定（见 [`crate::makemkv::hk`]），
//!   不联网、不猜测。

use std::time::Duration;

use serde::Serialize;

use crate::makemkv::fake::FakeReport;
use crate::makemkv::hk::{self, HkSnapshot};
use crate::makemkv::message::{MessageInfo, MsgSeverity};
use crate::makemkv::model::{DiscInfo, MediaKind, TitleInfo};
use crate::makemkv::parser::{RobotEvent, RobotParser};

/// `disc_list_titles` 默认整体超时（90s；HK 卡死时 info 也会长时间无输出）。
pub const DEFAULT_INFO_TIMEOUT: Duration = Duration::from_secs(90);
/// `disc_list_titles` 默认读缓存（MB）：info 只读元数据，128MB 足够且不会长时间占盘。
pub const DEFAULT_INFO_CACHE_MB: u32 = 128;
/// info 命令默认 `--minlength`（0 = 列出全部标题，含短标题/花絮）。
pub const DEFAULT_MINLENGTH_SECONDS: u32 = 0;
/// 标题列表结果缓存 TTL（同一张盘短时间重复进入抓取页不重复读盘）。
pub const TITLES_CACHE_TTL: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// DTO
// ---------------------------------------------------------------------------

/// `disc_list_titles` 返回：光盘信息 + 标题列表 + 假轨道诊断 + HK 摘要。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscTitlesDto {
    /// 物理光驱盘符（大写字母，不含冒号）；ISO/目录源为 `null`。
    pub drive: Option<String>,
    /// MakeMKV disc index（`disc:<index>`；ISO/目录源为 `null`）。
    pub disc_index: Option<u32>,
    /// 实际使用的 robot source（`disc:0` / `iso:D:\a.iso` / `file:...`）。
    pub source: String,
    /// 是否命中缓存（`true` 时 DTO 为原始探测结果，仅本字段被命令层覆写；
    /// `elapsedMs` 仍是原始探测耗时）。
    pub cached: bool,
    /// 本次探测耗时（毫秒；含 DRV 映射 + info 两步）。
    pub elapsed_ms: u64,
    /// 光盘级信息。
    pub disc: DiscHeaderDto,
    /// 标题列表（按 title id 升序）。
    pub titles: Vec<DiscTitleDto>,
    /// Offline suggestions only. Title IDs and the complete title list are preserved.
    pub guide: crate::disc_guide::DiscGuide,
    /// 盘级假轨道判定记录（含无法归属到标题的记录）。
    pub fake_diagnostics: Vec<FakeDiagnosticDto>,
    /// 盘级相近时长警告，不能用来断言某个标题是假轨。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub similar_long_titles: Option<usize>,
    /// HK（在线解密密钥）下载状态与产品提示。
    pub hk: HkDownloadDto,
    /// 失败/警告级 `MSG`（诊断用；信息级不返回避免噪声）。
    pub messages: Vec<MakemkvMessageDto>,
    /// 人类可读诊断（解析异常/超时/空标题等）。
    pub diagnostics: Vec<String>,
    /// robot 解析器统计（未知行提示版本差异）。
    pub parser: ParserStatsDto,
    /// R117/R118：是否至少有一次 kill 已发出但未能在有界预算内确认 makemkvcon 退出
    /// （探测路径的 `[MAKEMKV_KILL_UNCONFIRMED]` 门禁依据；成功结果通常为 false）。
    pub kill_unconfirmed: bool,
    /// R117：本次探测实际执行的 `info` 尝试次数（1 = 首轮成功/失败，未重试）。
    pub probe_attempts: u8,
    /// R117：自动静默重试轮数（= `probe_attempts - 1`）。
    pub probe_retry_rounds: u8,
    /// R118：是否为 salvage 成功（robot 输出完整、进程退出阻塞，已 kill 并回收标题；
    /// 诊断会附 `[MAKEMKV_SALVAGED]` 警告，产物/标题有效）。
    pub salvaged: bool,
}

/// 光盘级信息（来自 CINFO/DRV/TCOUNT）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscHeaderDto {
    /// 盘名/卷标（CINFO:2）。
    pub name: Option<String>,
    /// 盘类型文本（CINFO:1，可能被本地化）。
    pub disc_type: Option<String>,
    /// 判定后的媒体类型（`blu_ray` / `dvd` / `cd` / `unknown`）。
    pub media_kind: MediaKind,
    /// disc id（CINFO:32）。
    pub disc_id: Option<String>,
    /// 盘语言短码/长名。
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    /// MakeMKV 声明的标题数（TCOUNT）。
    pub titles_count: Option<u32>,
    /// 匹配到的驱动器名（DRV 第 5 字段；`None` = 未在 DRV 列表命中）。
    pub drive_name: Option<String>,
    /// 是否有可抓取标题。
    pub has_titles: bool,
}

/// 单个标题（标题表一行 + 可展开诊断）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscTitleDto {
    /// title id（`makemkv_rip_start` 的 `titleIds` 用它；`all` 时忽略）。
    pub id: u32,
    /// 标题名（TINFO:2）。
    pub name: Option<String>,
    /// 时长（秒；`None` = MakeMKV 未给出/无法解析）。
    pub duration_seconds: Option<u32>,
    /// 时长原始串（`H:MM:SS`）。
    pub duration_raw: Option<String>,
    /// 展示用时长（原始串优先；否则由秒格式化；都没有为「未知」）。
    pub duration_label: String,
    /// 字节数（TINFO:11）。
    pub size_bytes: Option<u64>,
    /// MakeMKV 的大小文本（TINFO:10，如 `71.8 GB`）。
    pub size_string: Option<String>,
    /// 章节数（TINFO:8）。
    pub chapters: Option<u32>,
    /// 源 playlist 编号（TINFO:16，`00001.mpls` → 1）。
    pub source_mpls: Option<u32>,
    /// 源 playlist 原始串。
    pub source_mpls_raw: Option<String>,
    /// 段映射（TINFO:26）。
    pub segment_map: Option<String>,
    /// 输出文件名（TINFO:27，如 `title_t00.mkv`）。
    pub output_name: Option<String>,
    /// 是否被 MakeMKV 判定为假标题（假轨道/playlist 混淆）。
    pub suspected_fake: bool,
    /// 假轨道判定原因（中文短句，徽标 tooltip/行内展示用）。
    pub fake_reasons: Vec<String>,
    /// 假轨道判定原始记录（含 MakeMKV 原消息）。
    pub fake_reports: Vec<FakeDiagnosticDto>,
    /// 流数量（视频/音频/字幕）。
    pub video_streams: u32,
    pub audio_streams: u32,
    pub subtitle_streams: u32,
    /// 首个视频流分辨率（如 `3840x2160`）/codec（如 `V_MPEGH/ISO/HEVC`）。
    pub video_resolution: Option<String>,
    pub video_codec: Option<String>,
}

/// 一条假轨道判定记录（MakeMKV 原消息 + 结构化字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FakeDiagnosticDto {
    /// 归属 title id（无法归属为 `null`）。
    pub title_id: Option<u32>,
    /// `declared_length_mismatch` / `fake_cells` / `other`。
    pub kind: String,
    /// MakeMKV 原始消息（可能已本地化）。
    pub message: String,
    /// `declared length is %2` 的原始值。
    pub declared_length: Option<String>,
    /// `real length is %3` 的原始值。
    pub real_length: Option<String>,
    /// `Fake cells occupy N%` 的百分比。
    pub fake_cells_percent: Option<u32>,
}

/// HK（在线解密密钥）下载状态 + 产品提示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HkDownloadDto {
    /// 是否出现过 `MSG:3338`（MakeMKV 尝试下载 HK）。
    pub attempted: bool,
    /// 是否确认自动下载失败/被禁用（`MSG:3339`）。
    pub failed: bool,
    /// 是否长时间无进展（3338 后静默 ≥ 阈值）。
    pub stalled: bool,
    /// 是否曾经停滞（恢复后仍为 true，便于 UI 持续提示）。
    pub stall_seen: bool,
    /// 是否正在下载（attempted 且未失败/未停滞）。
    pub downloading: bool,
    /// 已静默秒数（仅 stalled 时有意义）。
    pub silent_seconds: Option<u64>,
    /// MakeMKV 原始消息（可能本地化）。
    pub message: Option<String>,
    /// 产品提示/workaround 指引（应用不会自行改 hosts/网络）。
    pub guidance: Option<String>,
    /// 手动 hosts fail-fast workaround 片段（供用户复制；**不会自动应用**）。
    pub workaround_hosts: Option<String>,
}

impl HkDownloadDto {
    /// 由 HK 快照映射为前端 DTO。
    pub fn from_snapshot(snapshot: &HkSnapshot) -> Self {
        let attempted = snapshot.attempted;
        let failed = snapshot.failed;
        let stalled = snapshot.stalled;
        // R63：只有仍处于 `Downloading` 才是「正在下载」；进入 `Completed`（越过 HK 阶段）
        // 或 `Failed` 后不再误显「正在下载 HK」。
        let downloading =
            attempted && !failed && !stalled && snapshot.state == hk::HkState::Downloading;
        Self {
            attempted,
            failed,
            stalled,
            stall_seen: snapshot.stall_seen,
            downloading,
            silent_seconds: snapshot
                .silent_for
                .map(|duration| duration.as_secs())
                .filter(|_| stalled),
            message: snapshot.message.clone(),
            guidance: hk::guidance_for(snapshot),
            workaround_hosts: (attempted && (failed || stalled))
                .then(|| hk::HOSTS_WORKAROUND.to_string()),
        }
    }
}

impl Default for HkDownloadDto {
    fn default() -> Self {
        Self::from_snapshot(&HkSnapshot::default())
    }
}

/// 失败/警告级 `MSG`（诊断展示；按 code 判别，文本可能本地化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MakemkvMessageDto {
    /// robot `MSG` code。
    pub code: u32,
    /// `info` / `warning` / `error` / `fatal`。
    pub severity: String,
    /// 已知 code 的语义短名。
    pub label: Option<String>,
    /// 已格式化文本（可能本地化）。
    pub text: String,
}

/// robot 解析器统计（未知行 = MakeMKV 版本差异/新行类型）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParserStatsDto {
    /// 成功解析行数。
    pub parsed_lines: u64,
    /// 未知/畸形行数（容错计数，不 panic）。
    pub unknown_lines: u64,
    /// 最后一条未知行（截断展示）。
    pub last_unknown: Option<String>,
}

// ---------------------------------------------------------------------------
// 构建
// ---------------------------------------------------------------------------

/// 构建上下文（命令层提供来源/耗时/缓存标记）。
#[derive(Debug, Clone)]
pub struct TitlesContext {
    /// 物理光驱盘符（大写字母）。
    pub drive: Option<char>,
    /// MakeMKV disc index（物理盘）。
    pub disc_index: Option<u32>,
    /// 实际 robot source 字符串。
    pub source: String,
    /// 是否命中缓存。
    pub cached: bool,
    /// 本次耗时。
    pub elapsed: Duration,
    /// 命令是否超时被终止（影响诊断与 HK stalled 判定）。
    pub timed_out: bool,
    /// HK 快照（由命令层根据是否超时构造）。
    pub hk: HkSnapshot,
    /// R117：探测信息命令是否至少一次 kill 未确认（kill 门禁字段透传）。
    pub kill_unconfirmed: bool,
    /// R117：实际 `info` 尝试次数（1 = 首轮成功/失败，未重试）。
    pub probe_attempts: u8,
    /// R117：自动静默重试轮数。
    pub probe_retry_rounds: u8,
    /// R118：是否 salvage 成功（robot 输出完整、进程退出阻塞，已 kill 并回收标题）。
    pub salvaged: bool,
}

/// 由**未截断**的 robot 事件构建 [`DiscInfo`]（R63 Major 7：`disc_list_titles` 直接复用
/// 流式收集的事件，不再重解析可能被 4MiB 上限截断的 `run.log`——多假轨大碟的尾部标题
/// 不会因日志截断而静默丢失）。
pub fn analyze_info_events(events: &[RobotEvent]) -> DiscInfo {
    DiscInfo::from_events(events)
}

/// 由原始日志统计 robot 解析行数（诊断用）。
///
/// R63：捕获日志仍有 [`crate::makemkv::runner::MAX_CAPTURED_LOG_BYTES`] 上限，所以只把
/// 它用于「未知行/解析行数」这类诊断统计；标题数据一律来自未截断的事件流
/// （[`analyze_info_events`]）。日志截断时统计可能偏小，但不会伪造/丢标题。
pub fn parser_stats_from_log(log: &str) -> ParserStatsDto {
    let mut parser = RobotParser::new();
    for line in log.split('\n') {
        let _ = parser.push_line(line);
    }
    ParserStatsDto {
        parsed_lines: parser.parsed_lines(),
        unknown_lines: parser.unknown_lines(),
        last_unknown: parser.last_unknown_line().map(|line| truncate(line, 300)),
    }
}

/// 由完整 `info` 日志解析 [`DiscInfo`] 与解析器统计（纯函数，不启动进程；单测/诊断用）。
pub fn analyze_info_log(log: &str) -> (DiscInfo, ParserStatsDto) {
    let mut parser = RobotParser::new();
    let mut events = Vec::new();
    for line in log.split('\n') {
        events.extend(parser.push_line(line));
    }
    let disc = analyze_info_events(&events);
    let stats = ParserStatsDto {
        parsed_lines: parser.parsed_lines(),
        unknown_lines: parser.unknown_lines(),
        last_unknown: parser.last_unknown_line().map(|line| truncate(line, 300)),
    };
    (disc, stats)
}

/// 把 [`DiscInfo`] + 解析统计 + 上下文映射为前端 DTO（纯函数）。
pub fn build_titles_dto(
    disc: &DiscInfo,
    parser: &ParserStatsDto,
    context: &TitlesContext,
) -> DiscTitlesDto {
    let media_kind = disc.media_kind();
    let drive_entry = context
        .drive
        .and_then(|letter| {
            disc.drives
                .iter()
                .find(|drive| drive.matches_letter(letter))
        })
        .or_else(|| context.disc_index.and_then(|index| disc.drive(index)));

    let titles = disc.titles.iter().map(build_title_dto).collect::<Vec<_>>();
    let durations: Vec<u64> = titles
        .iter()
        .filter_map(|title| title.duration_seconds.map(u64::from))
        .collect();
    let similar_long_titles = blushift_core::headless::detect_screenpass(&durations)
        .map(|detection| detection.clustered_titles);
    let fake_diagnostics = disc
        .fake_reports
        .iter()
        .map(|report| build_fake_dto(report.clone(), report.title_id))
        .collect::<Vec<_>>();

    let messages = disc
        .messages
        .iter()
        .filter(|message| message.severity >= MsgSeverity::Warning)
        .map(build_message_dto)
        .collect::<Vec<_>>();

    let mut diagnostics = Vec::new();
    if context.timed_out {
        diagnostics.push(format!(
            "makemkvcon 超过 {}s 未完成，已被强制终止（见下方 HK/错误提示）",
            context.elapsed.as_secs()
        ));
    }
    if parser.unknown_lines > 0 {
        diagnostics.push(format!(
            "有 {} 行 robot 输出无法解析（可能是 MakeMKV 版本差异）；最后一条：{}",
            parser.unknown_lines,
            parser.last_unknown.as_deref().unwrap_or("（不可用）")
        ));
    }
    if disc.disc_open_failed() {
        diagnostics.push(
            "MakeMKV 报告「打开光盘失败」（MSG:5010）：空托盘、盘片识别中或光驱被其它程序占用"
                .to_string(),
        );
    }
    if titles.is_empty() {
        diagnostics.push(
            "未发现任何标题：可能是空托盘/无盘、该盘没有视频标题，或 MakeMKV 读盘失败".to_string(),
        );
    }
    let suspected_fake = titles.iter().filter(|title| title.suspected_fake).count();
    if suspected_fake > 0 {
        diagnostics.push(format!(
            "MakeMKV 将 {suspected_fake} 个标题判定为疑似假标题（playlist 混淆/假 cell）；\
             默认不建议勾选，可展开行内诊断查看原始消息"
        ));
    }
    if !context.hk.attempted {
        diagnostics
            .push("本次未出现 HK 下载（MakeMKV 未请求在线解密密钥，或该盘不需要）".to_string());
    }
    // R117/R118：静默重试/kill 确认/salvage 诊断（供 UI 与「复制错误」反馈）。
    if context.probe_retry_rounds > 0 {
        diagnostics.push(format!(
            "[MAKEMKV_STALL_RETRIED] 探测期间 MakeMKV 曾静默卡死，已自动重试 {} 次后成功（共 {} 次尝试）",
            context.probe_retry_rounds, context.probe_attempts
        ));
    }
    if context.salvaged {
        diagnostics.push(
            "[MAKEMKV_SALVAGED] MakeMKV robot 输出已完整但进程退出阻塞（光驱收尾），\
             已终止残留进程并回收以下标题列表；产物标题有效，可正常抓取"
                .to_string(),
        );
    }
    if context.kill_unconfirmed {
        diagnostics.push(
            "[MAKEMKV_KILL_UNCONFIRMED] 探测期间曾未能确认 makemkvcon 进程退出（可能卡在内核驱动 \
             IRP）；本结果由已解析输出构建，若出现读盘异常请重启应用/断电光驱后重试"
                .to_string(),
        );
    }

    let mut guide = crate::disc_guide::analyze(
        media_kind,
        disc.disc_id.as_deref(),
        &titles,
        similar_long_titles.is_some(),
    );
    if context.salvaged
        || context.timed_out
        || context.kill_unconfirmed
        || disc
            .titles_count
            .is_some_and(|count| count as usize != titles.len())
    {
        guide.needs_review = true;
        guide.strategy = crate::disc_guide::Selection::Review;
    }

    DiscTitlesDto {
        drive: context.drive.map(|letter| letter.to_string()),
        disc_index: context.disc_index,
        source: context.source.clone(),
        cached: context.cached,
        elapsed_ms: u64::try_from(context.elapsed.as_millis()).unwrap_or(u64::MAX),
        disc: DiscHeaderDto {
            name: disc.name.clone(),
            disc_type: disc.disc_type.clone(),
            media_kind,
            disc_id: disc.disc_id.clone(),
            language_code: disc.language_code.clone(),
            language_name: disc.language_name.clone(),
            titles_count: disc.titles_count,
            drive_name: drive_entry.map(|drive| drive.drive_name.clone()),
            has_titles: disc.has_titles(),
        },
        guide,
        titles,
        fake_diagnostics,
        similar_long_titles,
        hk: HkDownloadDto::from_snapshot(&context.hk),
        messages,
        diagnostics,
        parser: parser.clone(),
        kill_unconfirmed: context.kill_unconfirmed,
        probe_attempts: context.probe_attempts,
        probe_retry_rounds: context.probe_retry_rounds,
        salvaged: context.salvaged,
    }
}

fn build_title_dto(title: &TitleInfo) -> DiscTitleDto {
    // R63 Nit：流列表只取一次（旧实现对 `video_streams()` 重复调用 3 次，每次都重新过滤）。
    let video_streams = title.video_streams();
    let audio_streams = title.audio_streams();
    let subtitle_streams = title.subtitle_streams();
    let video = video_streams.first();
    DiscTitleDto {
        id: title.id,
        name: title.name.clone(),
        duration_seconds: title.duration_seconds,
        duration_raw: title.duration_raw.clone(),
        duration_label: duration_label(title),
        size_bytes: title.size_bytes,
        size_string: title.size_string.clone(),
        chapters: title.chapters,
        source_mpls: title.source_mpls,
        source_mpls_raw: title.source_mpls_raw.clone(),
        segment_map: title.segment_map.clone(),
        output_name: title.output_name.clone(),
        suspected_fake: title.suspected_fake,
        fake_reasons: title.fake_reports.iter().map(fake_reason).collect(),
        fake_reports: title
            .fake_reports
            .iter()
            .map(|report| build_fake_dto(report.clone(), report.title_id.or(Some(title.id))))
            .collect(),
        video_streams: u32::try_from(video_streams.len()).unwrap_or(u32::MAX),
        audio_streams: u32::try_from(audio_streams.len()).unwrap_or(u32::MAX),
        subtitle_streams: u32::try_from(subtitle_streams.len()).unwrap_or(u32::MAX),
        video_resolution: video.and_then(|stream| stream.resolution.clone()),
        video_codec: video.and_then(|stream| stream.codec_id.clone()),
    }
}

fn build_fake_dto(report: FakeReport, title_id: Option<u32>) -> FakeDiagnosticDto {
    FakeDiagnosticDto {
        title_id,
        kind: report.kind.label().to_string(),
        message: report.message,
        declared_length: report.declared_length,
        real_length: report.real_length,
        fake_cells_percent: report.fake_cells_percent,
    }
}

fn build_message_dto(message: &MessageInfo) -> MakemkvMessageDto {
    MakemkvMessageDto {
        code: message.code,
        severity: message.severity.label().to_string(),
        label: message.label.clone(),
        text: message.text.clone(),
    }
}

/// 假轨道判定原因（中文短句；原始消息保留在 `fake_reports`）。
fn fake_reason(report: &FakeReport) -> String {
    match report.kind {
        crate::makemkv::fake::FakeKind::DeclaredLengthMismatch => format!(
            "MakeMKV 判定假标题：声明时长 {} ≠ 实际时长 {}",
            report.declared_length.as_deref().unwrap_or("未知"),
            report.real_length.as_deref().unwrap_or("未知")
        ),
        crate::makemkv::fake::FakeKind::FakeCells => format!(
            "MakeMKV 判定假标题：假 cell 占 {}%",
            report
                .fake_cells_percent
                .map(|percent| percent.to_string())
                .unwrap_or_else(|| "未知".to_string())
        ),
        crate::makemkv::fake::FakeKind::Other => "MakeMKV 判定假标题（原始消息见诊断）".to_string(),
    }
}

/// 展示用时长：原始 `H:MM:SS` 优先，否则秒 → `H:MM:SS`，都没有为「未知」。
fn duration_label(title: &TitleInfo) -> String {
    if let Some(raw) = title
        .duration_raw
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        return raw.to_string();
    }
    match title.duration_seconds {
        Some(seconds) => format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            (seconds % 3600) / 60,
            seconds % 60
        ),
        None => "未知".to_string(),
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut truncated: String = value.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(drive: Option<char>, disc_index: Option<u32>, source: &str) -> TitlesContext {
        TitlesContext {
            drive,
            disc_index,
            source: source.to_string(),
            cached: false,
            elapsed: Duration::from_secs(12),
            timed_out: false,
            hk: HkSnapshot::default(),
            kill_unconfirmed: false,
            probe_attempts: 1,
            probe_retry_rounds: 0,
            salvaged: false,
        }
    }

    fn build(log: &str, context: &TitlesContext) -> DiscTitlesDto {
        let (disc, parser) = analyze_info_log(log);
        build_titles_dto(&disc, &parser, context)
    }

    #[test]
    fn robot_title_attributes_feed_the_same_guide_used_by_automation() {
        let log = r#"TCOUNT:1
CINFO:1,6209,"Blu-ray disc"
TINFO:0,8,0,"41"
TINFO:0,9,0,"2:18:31"
TINFO:0,11,0,"42959732736"
TINFO:0,16,0,"00000.mpls"
TINFO:0,26,0,"0"
TINFO:0,27,0,"concert_t00.mkv""#;
        let mut ctx = context(Some('F'), Some(0), "disc:0");
        let dto = build(log, &ctx);
        assert_eq!(dto.guide.recommended_ids, [0]);
        assert_eq!(dto.guide.matches[0].chapter_names.len(), 41);
        assert!(!dto.guide.needs_review);
        assert_eq!(dto.titles[0].segment_map.as_deref(), Some("0"));
        assert!(
            build(&log.replace("TCOUNT:1", "TCOUNT:2"), &ctx)
                .guide
                .needs_review
        );
        ctx.salvaged = true;
        assert!(build(log, &ctx).guide.needs_review);
    }

    #[test]
    fn similar_long_titles_prompt_selection_without_marking_individual_titles() {
        let mut log = String::from("TCOUNT:20\n");
        for id in 0..20 {
            log.push_str(&format!("TINFO:{id},9,0,\"1:45:00\"\n"));
        }
        let dto = build(&log, &context(Some('F'), Some(0), "disc:0"));
        assert_eq!(dto.similar_long_titles, Some(20));
        assert!(dto.titles.iter().all(|title| !title.suspected_fake));
        assert_eq!(serde_json::to_value(dto).unwrap()["similarLongTitles"], 20);
    }

    #[test]
    fn analyzes_uhd_info_with_hk_failure() {
        let log = r#"DRV:0,2,999,12,"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001","DEMO_UHD","F:"
MSG:3338,0,0,"Starting HK download","Starting HK download"
MSG:3339,0,0,"HK download failed","HK download failed"
TCOUNT:1
CINFO:1,6209,"Blu-ray disc"
CINFO:2,0,"Demo UHD"
CINFO:32,0,"DEMO_UHD"
TINFO:0,8,0,"34"
TINFO:0,9,0,"1:39:17"
TINFO:0,10,0,"71.8 GB"
TINFO:0,11,0,"77095766016"
TINFO:0,16,0,"00001.mpls"
TINFO:0,27,0,"title_t00.mkv"
SINFO:0,0,1,6201,"Video"
SINFO:0,0,5,0,"V_MPEGH/ISO/HEVC"
SINFO:0,0,19,0,"3840x2160"
SINFO:0,1,1,6202,"Audio"
SINFO:0,2,1,6202,"Audio"
SINFO:0,3,1,6202,"Audio"
SINFO:0,4,1,6202,"Audio"
SINFO:0,5,1,6203,"Subtitles"
SINFO:0,6,1,6203,"Subtitles"
SINFO:0,7,1,6203,"Subtitles"
SINFO:0,8,1,6203,"Subtitles"
SINFO:0,9,1,6203,"Subtitles"
SINFO:0,10,1,6203,"Subtitles"
SINFO:0,11,1,6203,"Subtitles"
SINFO:0,12,1,6203,"Subtitles""#;
        let (disc, parser) = analyze_info_log(log);
        assert_eq!(parser.unknown_lines, 0);
        assert_eq!(disc.media_kind(), MediaKind::BluRay);
        assert_eq!(disc.name.as_deref(), Some("Demo UHD"));
        assert_eq!(disc.disc_id.as_deref(), Some("DEMO_UHD"));
        assert_eq!(disc.titles_count, Some(1));
        let hk = hk::summarize_messages(
            &disc.messages,
            false,
            Duration::from_secs(9),
            hk::DEFAULT_STALL_THRESHOLD,
        );
        assert!(hk.attempted);
        assert!(hk.failed);
        assert!(!hk.stalled);

        let dto = build(
            log,
            &TitlesContext {
                hk,
                elapsed: Duration::from_secs(9),
                ..context(Some('F'), Some(0), "disc:0")
            },
        );
        assert_eq!(dto.drive.as_deref(), Some("F"));
        assert_eq!(dto.disc_index, Some(0));
        assert_eq!(dto.source, "disc:0");
        assert_eq!(dto.disc.media_kind, MediaKind::BluRay);
        assert_eq!(dto.disc.titles_count, Some(1));
        assert_eq!(
            dto.disc.drive_name.as_deref(),
            Some("BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001")
        );
        assert!(dto.titles.iter().all(|title| !title.suspected_fake));
        let title = &dto.titles[0];
        assert_eq!(title.id, 0);
        assert_eq!(title.duration_seconds, Some(5957));
        assert_eq!(title.duration_label, "1:39:17");
        assert_eq!(title.size_bytes, Some(77_095_766_016));
        assert_eq!(title.size_string.as_deref(), Some("71.8 GB"));
        assert_eq!(title.chapters, Some(34));
        assert_eq!(title.source_mpls, Some(1));
        assert_eq!(title.source_mpls_raw.as_deref(), Some("00001.mpls"));
        assert_eq!(title.output_name.as_deref(), Some("title_t00.mkv"));
        assert_eq!(title.video_streams, 1);
        assert_eq!(title.audio_streams, 4);
        assert_eq!(title.subtitle_streams, 8);
        assert_eq!(title.video_resolution.as_deref(), Some("3840x2160"));
        assert_eq!(title.video_codec.as_deref(), Some("V_MPEGH/ISO/HEVC"));
        // HK 失败摘要 + 手动 workaround 片段（产品不自动改 hosts）。
        assert!(dto.hk.attempted && dto.hk.failed);
        assert!(dto.hk.workaround_hosts.unwrap().contains("127.0.0.1"));
        assert!(dto.hk.guidance.unwrap().contains("不会自行修改 hosts"));
        // 3339（警告）应出现在诊断消息里。
        assert!(
            dto.messages
                .iter()
                .any(|message| message.code == 3339 && message.severity == "warning")
        );
    }

    #[test]
    fn analyzes_minlength0_with_short_titles() {
        let log = r#"MSG:3338,0,0,"Starting HK download","Starting HK download"
TCOUNT:4
CINFO:1,6209,"Blu-ray disc"
TINFO:0,9,0,"1:39:17"
TINFO:1,9,0,"0:00:07"
TINFO:1,16,0,"00002.mpls"
TINFO:2,11,0,"11704320"
TINFO:3,9,0,"0:00:02""#;
        let (disc, _) = analyze_info_log(log);
        assert_eq!(disc.titles_count, Some(4));
        assert_eq!(disc.title_ids(), vec![0, 1, 2, 3]);
        let hk = hk::summarize_messages(
            &disc.messages,
            false,
            Duration::from_secs(6),
            hk::DEFAULT_STALL_THRESHOLD,
        );
        // 该夹具只有 3338、没有 3339：MakeMKV 可能仍在下载或没走到失败分支。
        assert!(hk.attempted);
        assert!(!hk.failed);

        let dto = build(
            log,
            &TitlesContext {
                hk,
                ..context(Some('F'), Some(0), "disc:0")
            },
        );
        assert_eq!(dto.titles.len(), 4);
        assert_eq!(dto.titles[1].duration_seconds, Some(7));
        assert_eq!(dto.titles[1].source_mpls, Some(2));
        assert_eq!(dto.titles[2].size_bytes, Some(11_704_320));
        assert_eq!(dto.titles[3].duration_seconds, Some(2));
        // 只有 3338、没有 3339，但 info 正常结束（未超时）→ R63：HK 阶段已越过，
        // 不得再显示「正在下载 HK」。
        assert!(
            !dto.hk.downloading,
            "命令正常结束 = HK 阶段已越过，downloading 必须为 false"
        );
        assert!(!dto.hk.failed);
        assert!(!dto.hk.stalled);
        assert!(
            dto.hk.workaround_hosts.is_none(),
            "未确认失败时不给 workaround"
        );
    }

    #[test]
    fn marks_fake_titles_with_reasons_and_raw_messages() {
        use crate::makemkv::fixtures::BD_INFO;
        let dto = build(BD_INFO, &context(Some('F'), Some(0), "disc:0"));
        assert_eq!(dto.titles.len(), 3);
        assert_eq!(dto.titles[0].audio_streams, 2);
        assert_eq!(dto.titles[0].subtitle_streams, 1);
        assert_eq!(dto.disc.media_kind, MediaKind::BluRay);
        let fake = &dto.titles[2];
        assert!(fake.suspected_fake);
        assert!(
            fake.fake_reasons
                .iter()
                .any(|reason| reason.contains("假标题"))
        );
        assert_eq!(fake.fake_reports.len(), 1);
        let report = &fake.fake_reports[0];
        assert_eq!(report.kind, "declared_length_mismatch");
        assert_eq!(report.declared_length.as_deref(), Some("0:02:11"));
        assert_eq!(report.real_length.as_deref(), Some("1:47:23"));
        // 盘级记录还包含「Fake cells occupy 78%」那条（无法从文本归属 title id）。
        assert_eq!(dto.fake_diagnostics.len(), 2);
        assert!(
            dto.fake_diagnostics
                .iter()
                .any(|report| report.kind == "fake_cells" && report.fake_cells_percent == Some(78))
        );
        assert!(
            dto.diagnostics
                .iter()
                .any(|line| line.contains("疑似假标题"))
        );
    }

    #[test]
    fn timed_out_with_hk_message_is_marked_stalled_and_explained() {
        // 构造「3338 后挂死」：只有 3338，info 在 90s 超时被终止。
        let log = "MSG:1005,0,1,\"MakeMKV v2.0.0 win(x64-release) 已启动\",\"%1 已启动\",\"MakeMKV v2.0.0 win(x64-release)\"\n\
                   DRV:0,2,999,12,\"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001\",\"UHD_DISC\",\"F:\"\n\
                   MSG:3338,0,2,\"正在下载最新 HK 至 C:\\\\Users\\\\ExampleUser/.MakeMKV ...\",\"正在下载最新 %1 至 %2 ...\",\"HK\",\"C:\\\\Users\\\\ExampleUser/.MakeMKV\"\n";
        let (disc, parser) = analyze_info_log(log);
        let hk = hk::summarize_messages(
            &disc.messages,
            true,
            Duration::from_secs(90),
            hk::DEFAULT_STALL_THRESHOLD,
        );
        assert!(hk.stalled);
        let dto = build_titles_dto(
            &disc,
            &parser,
            &TitlesContext {
                timed_out: true,
                hk,
                ..context(Some('F'), Some(0), "disc:0")
            },
        );
        assert!(dto.hk.stalled);
        assert_eq!(dto.hk.silent_seconds, Some(90));
        assert!(dto.hk.guidance.unwrap().contains("hosts"));
        assert!(dto.diagnostics.iter().any(|line| line.contains("强制终止")));
        assert!(
            dto.diagnostics
                .iter()
                .any(|line| line.contains("未发现任何标题"))
        );
    }

    #[test]
    fn analyze_info_events_uses_untruncated_stream_not_captured_log() {
        // R63 Major 7：标题数据必须来自**未截断**的流式事件；捕获日志（4 MiB 上限）只做统计。
        use crate::makemkv::fixtures::BD_INFO;
        let mut parser = RobotParser::new();
        let mut events = Vec::new();
        for line in BD_INFO.split('\n') {
            events.extend(parser.push_line(line));
        }
        let disc_from_events = analyze_info_events(&events);
        let (disc_from_log, log_stats) = analyze_info_log(BD_INFO);
        assert_eq!(disc_from_events.titles.len(), disc_from_log.titles.len());
        assert_eq!(disc_from_events.titles_count, disc_from_log.titles_count);
        assert_eq!(
            parser_stats_from_log(BD_INFO).parsed_lines,
            log_stats.parsed_lines
        );

        // 模拟捕获日志被截断（只留前几行）但事件流完整：标题仍由事件完整给出。
        let truncated_log = BD_INFO.lines().take(4).collect::<Vec<_>>().join("\n");
        let truncated_stats = parser_stats_from_log(&truncated_log);
        assert!(truncated_stats.parsed_lines < log_stats.parsed_lines);
        assert_eq!(
            disc_from_events.titles.len(),
            disc_from_log.titles.len(),
            "日志截断不得影响标题数据（标题来自事件流）"
        );
    }

    #[test]
    fn unknown_lines_and_empty_titles_are_reported_honestly() {
        let log = "TCOUNT:0\nCINFO:1,6209,\"蓝光光盘\"\nBOGUS:1,2,3\n";
        let dto = build(log, &context(Some('F'), Some(0), "disc:0"));
        assert!(dto.titles.is_empty());
        assert!(!dto.disc.has_titles);
        assert_eq!(dto.parser.unknown_lines, 1);
        assert!(
            dto.diagnostics
                .iter()
                .any(|line| line.contains("无法解析") && line.contains("BOGUS"))
        );
        assert!(
            dto.diagnostics
                .iter()
                .any(|line| line.contains("未发现任何标题"))
        );
    }

    #[test]
    fn dto_serializes_to_camel_case_contract_keys() {
        use crate::makemkv::fixtures::BD_INFO;
        let dto = build(BD_INFO, &context(Some('F'), Some(0), "disc:0"));
        let value = serde_json::to_value(&dto).expect("DTO 应可序列化");
        // 顶层契约键。
        for key in [
            "drive",
            "discIndex",
            "source",
            "cached",
            "elapsedMs",
            "disc",
            "titles",
            "fakeDiagnostics",
            "hk",
            "messages",
            "diagnostics",
            "parser",
        ] {
            assert!(value.get(key).is_some(), "缺少契约键 {key}");
        }
        // 顶层不得泄漏 snake_case 字段（serde camelCase 契约）。
        for key in [
            "disc_index",
            "elapsed_ms",
            "fake_diagnostics",
            "has_titles",
            "silent_seconds",
            "parser_stats",
        ] {
            assert!(value.get(key).is_none(), "不应出现 snake_case 键 {key}");
        }
        // disc 嵌套键。
        assert!(value["disc"].get("titlesCount").is_some());
        assert!(value["disc"].get("mediaKind").is_some());
        assert!(value["disc"].get("hasTitles").is_some());
        // hk 嵌套键（stalled/guidance/workaroundHosts 是前端横幅的关键）。
        for key in [
            "attempted",
            "failed",
            "stalled",
            "stallSeen",
            "downloading",
            "silentSeconds",
            "message",
            "guidance",
            "workaroundHosts",
        ] {
            assert!(value["hk"].get(key).is_some(), "缺少 hk 契约键 {key}");
        }
        // 标题表项也必须是 camelCase。
        let title = &value["titles"][0];
        for key in [
            "durationSeconds",
            "durationLabel",
            "durationRaw",
            "sourceMpls",
            "sourceMplsRaw",
            "suspectedFake",
            "fakeReasons",
            "fakeReports",
            "videoStreams",
            "audioStreams",
            "subtitleStreams",
            "videoResolution",
            "videoCodec",
        ] {
            assert!(title.get(key).is_some(), "缺少标题契约键 {key}");
        }
        // 媒体类型沿用 MediaKind 的 snake_case 字面值。
        assert_eq!(value["disc"]["mediaKind"], "blu_ray");
    }

    #[test]
    fn duration_label_falls_back_to_seconds() {
        let mut title = TitleInfo::new(0);
        assert_eq!(duration_label(&title), "未知");
        title.duration_seconds = Some(5957);
        assert_eq!(duration_label(&title), "1:39:17");
        title.duration_raw = Some(" 2:16:18 ".to_string());
        assert_eq!(duration_label(&title), "2:16:18");
        title.duration_raw = Some("   ".to_string());
        assert_eq!(duration_label(&title), "1:39:17");
    }

    #[test]
    fn dvd_iso_fixture_is_recognized_as_dvd() {
        let log = r#"TCOUNT:1
CINFO:1,6206,"DVD"
TINFO:0,9,0,"0:03:16"
TINFO:0,27,0,"A1_t00.mkv""#;
        let dto = build(log, &context(None, None, r"iso:D:\sample.iso"));
        assert_eq!(dto.disc.media_kind, MediaKind::Dvd);
        assert_eq!(dto.drive, None);
        assert_eq!(dto.disc.titles_count, Some(1));
        assert_eq!(dto.titles[0].duration_seconds, Some(196));
        assert_eq!(dto.titles[0].output_name.as_deref(), Some("A1_t00.mkv"));
        // ISO 源没有物理光驱：discIndex 为 null。
        assert_eq!(dto.disc_index, None);
    }

    #[test]
    fn truncates_last_unknown_line_for_diagnostics() {
        let long = format!("BOGUS:{}", "x".repeat(2000));
        let log = format!("TCOUNT:0\n{long}\n");
        let dto = build(&log, &context(Some('F'), Some(0), "disc:0"));
        let line = dto
            .parser
            .last_unknown
            .as_deref()
            .expect("应有最后一条未知行");
        assert!(line.chars().count() <= 301, "未知行应截断到 300 字符");
        assert!(line.ends_with('…'));
    }
}
