//! MakeMKV（`makemkvcon64.exe`）robot 输出解析、命令构造与抓取编排。
//!
//! 本模块原本是**纯离线协议层**（parser/model/fake/message/command），R58 起增加
//! 「命令执行 + 抓取页」所需的编排层（仍全部可离线单测：进程/时钟可注入，测试不访问
//! 真实光驱、不运行真实 makemkvcon）：
//!
//! ## robot 契约（三方交叉验证）
//!
//! - 官方 `usage.txt`：行类型与字段顺序；
//! - 本机 MakeMKV v2.0.0 字符串 + 第三方实现核对；
//! - ARM `arm/ripper/makemkv.py` / `arm_wiki/MakeMKV-Codes.md`：长期维护的解析参考。
//!
//! 行类型：`MSG` / `PRGV` / `PRGC` / `PRGT` / `DRV` / `TCOUNT`（官方文档写作
//! `TCOUT`，两者都接受）/ `CINFO` / `TINFO` / `SINFO`。全部行式输出、行末 flush、
//! 字符串加双引号、引号与反斜杠以 `\` 转义。
//!
//! ## 模块划分
//!
//! - [`parser`]：增量行解析器 [`RobotParser`]、事件枚举 [`RobotEvent`]、字段分词器；
//! - [`model`]：事件汇总模型 [`DiscInfo`] / [`TitleInfo`] / [`DriveEntry`]、
//!   盘符匹配 helper、进度百分比计算；假轨归属在 `DiscInfo::finalize` 收尾；
//! - [`fake`]：假轨道 MSG 文本识别（**必须含** `assuming fake title` 公共后缀），
//!   产出 [`fake::FakeReport`] 并在模型上打 `suspected_fake`；
//! - [`message`]：`MSG` code 语义分类（信息/警告/错误/致命；如 `MSG:5010`
//!   打开光盘失败、`MSG:3338/3339` HK 下载）——**必须按 code 而非文本**，因为实测
//!   消息文本会被本地化；`MessageInfo` 保留 `MSG.flags`；
//! - [`command`]：`makemkvcon` 参数构造器 [`command::MakemkvCommand`]
//!   （**只构造 `Vec<String>`，从不执行**）；
//! - [`hk`]（R58）：HK（在线解密密钥）下载异常状态机（3338 后 35s 无进展 → stalled；
//!   可选 120s 硬失败）；
//! - [`titles`]（R58）：`info` 日志 → 「抓取」页标题列表 DTO（时长/大小/章节/源 mpls/
//!   假轨道徽标/原始诊断/HK 摘要）；
//! - [`runner`]（R58）：命令执行泵（robot 行解析 + 进度/HK/超时/取消 + Job Object）
//!   与生产 [`runner::RealSpawner`]（**单测禁止使用**）；R61 起超时/取消到点会主动
//!   kill 并做**有界**回收（绝不 `wait()` 阻塞在卡死的子进程上）；
//! - [`probe`]（R61）：标题探测编排（`info disc:9999` 独立 20s 短超时 → `info` 实时
//!   HK/超时/取消信号），UI 据此显示「探测中… 已 N 秒」/HK 横幅/取消探测；
//! - [`rip`]（R58）：多标题 `mkv` 抓取计划编排（进度信号/产物发现/取消清理/错误码）；
//! - [`cache`]（R58）：标题列表结果缓存（注入时钟，TTL 惰性过期）。
//!
//! ## 与上游文档的字段命名差异
//!
//! robot 行 `TINFO:<title>,<id>,<code>,<value>` 与
//! `SINFO:<title>,<stream>,<id>,<code>,<value>` 里有 **attribute id** 和
//! **常量消息码 code** 两个数字。为不丢失语言无关信息（`code=6201/6202/6203`
//! 分别表示 Video/Audio/Subtitles，值字段可能被本地化），[`RobotEvent`] 的
//! `TInfo`/`SInfo` 变体同时保留 `id`（attribute id）与 `code`（常量消息码）。
//!
//! 说明：协议层先于命令层/UI 接入，部分 API 目前只有测试与后续编排模块使用，
//! 因此在模块入口统一允许 `dead_code`；`pub use` 的便捷重导出在接入前也暂未被
//! 上游引用（`unused_imports`），同样在此放行（与 `cd` 模块的 `dead_code` 处理一致）。

#![allow(dead_code)]
#![allow(unused_imports)]

pub mod backup;
pub mod cache;
pub mod cli;
pub mod command;
pub mod drive_info;
pub mod fake;
pub mod hk;
pub mod message;
pub mod model;
pub mod parser;
pub mod probe;
pub mod rip;
pub mod runner;
pub mod titles;

pub use backup::{
    BackupEntry, BackupEntryKind, BackupFailure, BackupOutcome, BackupPlan, BackupSignal,
    BackupStatus, run_backup,
};
pub use cache::{TitlesCache, titles_cache_key};
pub use cli::{
    CLI_CACHE_MB_MAX, CLI_CACHE_MB_MIN, CliDriveEntry, CliDrivesParse, CliInvocation,
    DEFAULT_RAW_TIMEOUT, DEFAULT_TOOL_TIMEOUT, EffectiveSwitches, FirmwareAction, FirmwareOptions,
    MAX_RAW_ARGS, MakemkvCliOverrides, MakemkvCliSettings, RAW_TIMEOUT_MIN, RawCommandRun,
    RawDrain, RawLimits, RawOutcome, RawProcess, RawProcessSpawner, RawWait, RealRawSpawner,
    SwitchDefaults, TOOL_TIMEOUT_MAX, TOOL_TIMEOUT_MIN, backup_command, build_firmware_invocation,
    build_raw_invocation, build_reg_invocation, cli_drives_command, cli_settings_path,
    default_program, info_command, load_cli_settings, parse_cli_drives, parse_firmware_action,
    require_risk_confirmation, resolve_switches, resolve_timeout, run_raw_command,
    sanitize_settings, save_cli_settings, validate_cli_overrides, validate_cli_settings,
};
pub use command::{
    CACHE_MB_BLURAY, CACHE_MB_DVD, CACHE_MB_SCAN, CACHE_MB_STREAM, DEFAULT_MAKEMKVCON, DiscSource,
    MakemkvCommand, TitleSelection, cache_mb_for, parse_drv_letter,
};
pub use drive_info::{
    DEFAULT_DRIVE_DETAILS_TIMEOUT, DriveDetailsFailure, DriveDetailsRun, SdfField, SdfInfo,
    build_drive_info_invocation, build_drive_list_invocation, drive_labels, parse_drive_list,
    parse_sdf_info, parse_yes_no, requested_drive_matches, run_drive_details,
};
pub use fake::{FakeKind, FakeReport};
pub use hk::{
    DEFAULT_ABORT_AFTER, DEFAULT_STALL_THRESHOLD, HkSignal, HkSnapshot, HkState, HkTracker,
    MSG_HK_DOWNLOAD_FAILED, MSG_HK_DOWNLOAD_STARTED, guidance_for,
};
pub use message::{
    AP_UIMSG_OPERATION_FAILED, AP_UIMSG_OPERATION_SUCCESS, MSG_DISC_OPEN_FAILED, MessageInfo,
    MsgSeverity, severity_of,
};
pub use model::{
    CINFO_DISC_ID, CINFO_DISC_TYPE, CINFO_LANGUAGE_CODE, CINFO_LANGUAGE_NAME, CINFO_NAME, DiscInfo,
    DriveEntry, InfoValue, MediaKind, Progress, StageInfo, StreamAttr, StreamKind, StreamSummary,
    TINFO_CHAPTERS, TINFO_DURATION, TINFO_NAME, TINFO_OUTPUT_NAME, TINFO_SEGMENT_MAP,
    TINFO_SIZE_BYTES, TINFO_SIZE_STRING, TINFO_SOURCE_MPLS, TitleInfo, normalize_drive_letter,
    normalize_drive_name, parse_hms, parse_mpls_id,
};
pub use parser::{ParseError, RobotEvent, RobotParser, StageKind};
pub use probe::{
    DEFAULT_DRIVE_SCAN_IDLE_TIMEOUT, DEFAULT_DRIVE_SCAN_TIMEOUT, ProbeFailure, ProbePhase,
    ProbeReport, ProbeSignal, ScanOutcome, run_probe, run_scan_command,
};
pub use rip::{
    RipCliOptions, RipFailure, RipOutcome, RipPlan, RipSignal, build_mkv_command_with, run_plan,
    run_plan_with,
};
pub use runner::{
    AbortReason, CancelFlag, Clock, CommandRun, LineDrain, MakemkvProcess, ProcessSpawner,
    ProcessState, ProcessWait, RawStream, RealClock, RealSpawner, RunLimits, SpawnFailure,
    run_command,
};
pub use titles::{
    DEFAULT_INFO_CACHE_MB, DEFAULT_INFO_TIMEOUT, DEFAULT_MINLENGTH_SECONDS, DiscHeaderDto,
    DiscTitleDto, DiscTitlesDto, FakeDiagnosticDto, HkDownloadDto, MakemkvMessageDto,
    ParserStatsDto, TitlesContext, analyze_info_log, build_titles_dto,
};

#[cfg(test)]
mod fake_runner;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;
