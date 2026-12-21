//! Unified CLI entrypoint shared by `blushift-cli` (Windows/Linux) and
//! `blushift-linux-headless` (Linux).
//!
//! 统一入口复用核心 CLI，并提供 Headless V2、光驱枚举、Audio CD、PlayStation 和章节 OCR 命令。
//! `schema` 与 `capabilities` 描述这个入口可调用的命令。
//!
//! `--json` 时 stdout 始终是单个 JSON 文档（成功含 `ok: true` + `command`；失败为结构化
//! `{ ok:false, error:{code,message,exit_code,hint} }`），人类错误写 stderr。
//!
//! 退出码：0 成功 / 2 用法或配置无效 / 3 来源/设备/配置错误 / 4 外部工具缺失 /
//! 5 操作失败 / 6 导出失败 / 7 backup 不支持 iso:/file: 来源（与 `blushift_core` 完全一致）。

use std::io::Write;

use serde_json::{json, Value};

use blushift_core::cli as core_cli;
pub use blushift_core::cli::{
    CliContext, CliOutcome, EXIT_BACKUP_UNSUPPORTED, EXIT_EXPORT_FAILED, EXIT_OK,
    EXIT_OPERATION_FAILED, EXIT_SOURCE, EXIT_TOOL_MISSING, EXIT_USAGE,
};

use crate::commands::{
    CD_PROBE_STAGE_CYANRIP, CdOffsetSuggestionDto, CdProbeDiagnosticDto, CdProbeDto, DriveSummary,
};
use crate::headless_runner::{
    self, EntryArgs, HeadlessEntryMode, HeadlessRunOptions, HeadlessUsageError, InfoRequest,
};

mod cd_rip;
mod chapter_ai;
mod chapter_review;
mod config;
mod control;
mod disc;
mod discovery;
mod ocr;
mod playstation;

/// 统一引擎命令的 JSON schema 版本。
pub const REPORT_SCHEMA_VERSION: u32 = 1;

const CHAPTER_OCR_USAGE: &str = "chapter ocr --image PATH --count N [--language TAG] [--engine auto|windows|paddle] [--order row-ltr|row-rtl|column-ltr|column-rtl] [--json]";
const CHAPTER_OCR_STATUS_USAGE: &str = "chapter ocr-status [--json]";
const CD_RIP_USAGE: &str = cd_rip::USAGE;

// ─────────────────────────────────────────────────────────────────────────────
// 入口
// ─────────────────────────────────────────────────────────────────────────────

/// 生产入口：读取进程 argv（不含 argv[0] 的语义由 `std::env::args_os().skip(1)` 保证），
/// 执行并打印结果，返回进程退出码。
pub fn main_from_env(program_name: &str) -> i32 {
    let context = CliContext::from_process(program_name);
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.first().is_some_and(|arg| arg == "split") {
        headless_runner::install_signal_handlers();
    }
    let outcome = run_with_stdin(program_name, args, &context, None);
    core_cli::print_outcome(&outcome)
}

/// 纯函数入口 + 可注入 stdin（测试/嵌入方用，避免读真实进程 stdin）。
pub fn run_with_stdin<I: IntoIterator<Item = String>>(
    program_name: &str,
    args: I,
    context: &CliContext,
    stdin: Option<&str>,
) -> CliOutcome {
    let argv: Vec<String> = args.into_iter().collect();
    let args = match argv.as_slice() {
        [flag, request, ..]
            if flag == "--json"
                && matches!(
                    request.as_str(),
                    "--help" | "-h" | "help" | "--version" | "-V" | "version"
                ) =>
        {
            &argv[1..]
        }
        _ => argv.as_slice(),
    };
    let json_info = requests_json(&argv);
    let outcome = match args.first().map(String::as_str) {
        None | Some("--help" | "-h" | "help") => CliOutcome::ok(help_text(program_name)),
        Some("--version" | "-V" | "version") => version_outcome(context, "version", json_info),
        Some(command @ ("serve" | "daemon")) => {
            let mode = if command == "daemon" {
                HeadlessEntryMode::Daemon
            } else {
                HeadlessEntryMode::Serve
            };
            let args = &args[1..];
            let entry = EntryArgs::scan(args);
            match entry.info {
                Some(InfoRequest::Help) => {
                    CliOutcome::ok(headless_runner::help_text(program_name, mode))
                }
                Some(InfoRequest::Version) => version_outcome(context, command, json_info),
                Some(InfoRequest::IncompleteOptions) | None => run_headless_entry(
                    program_name,
                    entry.run_options(mode, args, program_name, None),
                ),
            }
        }
        Some("drives") => run_drives(program_name, &args[1..]),
        Some("history")
            if !group_help_requested(&args[1..])
                && args[1..]
                    .iter()
                    .find(|s| s.as_str() != "--json")
                    .is_some_and(|s| !s.starts_with('-')) =>
        {
            control::run(program_name, "history", &args[1..], stdin)
        }
        Some("history") => run_history(program_name, &args[1..]),
        Some(group @ ("automation" | "episodes")) => {
            control::run(program_name, group, &args[1..], stdin)
        }
        Some("disc") => disc::run(program_name, &args[1..]),
        Some("cd") => run_cd(program_name, &args[1..], stdin),
        Some(group @ ("ps" | "ps3")) => playstation::run(program_name, group, &args[1..], stdin),
        Some("chapter") => run_chapter(program_name, args, context, stdin),
        Some("split") => core_cli::split_with(
            &args[1..],
            context,
            stdin,
            headless_runner::stop_flag(),
            crate::chapter_menu::tool_directory::verify_managed,
            |result| {
                crate::capture_history::finish_split(
                    &result.job_id,
                    &result.source_mkv,
                    &result.output_dir,
                    &result.outputs,
                );
            },
        ),
        Some("config") if group_help_requested(&args[1..]) => {
            core_cli::run(&["config".to_string(), "--help".to_string()], context)
        }
        Some("config") => config::run(args, context, stdin),
        Some("schema") => discovery::run_schema(args, context),
        Some("capabilities") => discovery::run_capabilities(args, context),
        Some(_) => core_cli::run_with_stdin(args, context, stdin),
    };
    // Wrap help after dispatch so each parser keeps its existing option precedence.
    if json_info
        && outcome.exit_code == EXIT_OK
        && let Some(command) = help_command(args)
        && serde_json::from_str::<Value>(&outcome.stdout).is_err()
    {
        return CliOutcome::ok(pretty_json(&json!({
            "ok": true,
            "schema_version": REPORT_SCHEMA_VERSION,
            "command": command,
            "program": program_name,
            "help": outcome.stdout,
        })));
    }
    outcome
}

fn version_outcome(context: &CliContext, command: &str, json: bool) -> CliOutcome {
    let outcome = core_cli::run(&["--version".to_string()], context);
    if !json {
        return outcome;
    }
    CliOutcome::ok(pretty_json(&json!({
        "ok": true,
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": command,
        "program": context.program_name,
        "version": core_cli::CLI_VERSION,
        "text": outcome.stdout,
    })))
}

fn group_help_requested(args: &[String]) -> bool {
    let args = if args.first().is_some_and(|arg| arg == "--json") {
        &args[1..]
    } else {
        args
    };
    matches!(args.first().map(String::as_str), Some("-h" | "--help" | "help"))
}

fn help_command(args: &[String]) -> Option<String> {
    let (command, options) = args.split_first()?;
    if matches!(command.as_str(), "-h" | "--help" | "help") {
        return Some("help".to_string());
    }
    let grouped = matches!(
        command.as_str(),
        "cd" | "disc" | "ps" | "ps3" | "chapter" | "config" | "history" | "automation" | "episodes"
    );
    if matches!(command.as_str(), "automation" | "episodes")
        && matches!(options, [flag] if flag == "--json")
    {
        return Some(command.clone());
    }
    if grouped && group_help_requested(options) {
        return Some(command.clone());
    }
    let has_help = options
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg.as_str(), "-h" | "--help") || arg.starts_with("--help="));
    if !has_help {
        return None;
    }
    match options.iter().find(|arg| arg.as_str() != "--json") {
        Some(subcommand) if grouped && !subcommand.starts_with('-') => {
            Some(format!("{command} {subcommand}"))
        }
        _ => Some(command.clone()),
    }
}

/// 统一入口的人类可读帮助。
pub fn help_text(program_name: &str) -> String {
    let mut text = core_cli::help_text(program_name);
    let review_usage = chapter_review::USAGE;
    let models_usage = chapter_ai::MODELS_USAGE;
    let vision_usage = chapter_ai::VISION_USAGE;
    let disc_usage = disc::usage(program_name);
    let control_usage = control::usage(program_name, "");
    let playstation_usage = playstation::usage(program_name);
    // 续行只能使用纯缩进（`\x20` 是因为 Rust 的 `\`-换行会吞掉源码缩进）：
    // 绝不能在续行重复程序名再接裸标志，否则用户会误以为
    // `blushift-linux-headless --once` 是合法命令。
    let usage = format!(
        "{program_name} serve [--config 路径] [--bind local|lan|public] [--port 端口] [--web-dir 目录]\n\
         \x20\x20\x20\x20\x20\x20[--max-cycles N] [--no-daemon] [--no-webui] [--once] [--dry-run] [--json]\n\
         \x20\x20\x20\x20\x20\x20[--log-file 路径] [--verbose]\n\
         {program_name} daemon [--config 路径] [--max-cycles N] [--once] [--dry-run] [--json]\n\
         \x20\x20\x20\x20\x20\x20[--bind local|lan|public] [--port 端口] [--web-dir 目录] [--no-webui]\n\
         \x20\x20\x20\x20\x20\x20[--log-file 路径] [--verbose]\n\
         {program_name} drives [--json]\n\
         {program_name} history [--json]\n\
         {control_usage}\
         {disc_usage}\
         {program_name} cd probe --drive <D|/dev/sr0> [--json]\n\
         {program_name} {CD_RIP_USAGE}\n\
         {playstation_usage}\
         {program_name} {CHAPTER_OCR_USAGE}\n\
         {program_name} {models_usage}\n\
         {program_name} {vision_usage}\n\
         {program_name} {review_usage}\n\
         {program_name} {CHAPTER_OCR_STATUS_USAGE}\n"
    );
    let version_marker = format!("{program_name} --help | --version\n");
    if let Some(index) = text.find(&version_marker) {
        text.replace_range(
            index..index + version_marker.len(),
            &format!("{usage}{program_name} (--help | --version) [--json]\n"),
        );
    } else {
        text.push_str(&usage);
    }
    text = text.replace(
        "`--chapters`、`--plan`、`--file`",
        "`--chapters`、`--plan`、`--file`、`--request`、`--entries`、`--query`、`--patch`、`--catalog`",
    );
    let note = format!(
        "- `{program_name} serve|daemon` 运行统一 Headless V2 + WebUI（默认 WebUI 开启；\
         `--once --dry-run --json` 为只读验收契约，`--config` 与桌面/WebUI 共用同一份 V2 配置）；\n\
         - `{program_name} drives` / `{program_name} cd probe` 为只读硬件查询（`--json` 结构化输出，\
         只在用户显式调用时访问设备）；\n\
         - `{program_name} disc titles|rip` 支持指定光驱、ISO 和目录。disc probe|backup 仅限指定光驱。\n\
         - `{program_name} history` 可核对抓取结果、写入分集 NFO 或移除记录。忘记记录会保留媒体文件。\n\
         - `{program_name} episodes` 可联网搜索剧集、读取分集资料，或离线匹配已保存的 MKV。\n\
         - `{program_name} automation` 连接本机运行中的 WebUI，查看队列、设置逐驱规则和提交选片。\n\
         - `{program_name} cd rip` 接受显式抓轨请求。可用 `--dry-run` 检查请求。\n\
         - `{program_name} ps probe` 识别 PS1/PS2 镜像，`ps run` 用 redumper 从光驱备份原盘。\n\
         - `{program_name} ps3 probe` 只读探测，`ps3 run` 支持备份、解密和导出。预演不读光驱、不写输出。\n\
         - `{program_name} chapter ocr` 只返回候选。用 `chapter ocr-status` 查看 Paddle 状态。\n\
         - `{program_name} chapter ai-models` 查询可用模型，`chapter ai-ocr` 将单张截图发给指定服务识别，可能计费。\n\
         - `{program_name} chapter review` 支持抓取记录、MKV、MPLS 和菜单截图，可核对盘表章名与拆分建议，不写文件。\n"
    );
    let anchor = "- 不提供 GUI 专属功能";
    if let Some(index) = text.find(anchor) {
        text.insert_str(index, &note);
    } else {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&note);
    }
    text
}

fn run_history(program: &str, args: &[String]) -> CliOutcome {
    let json_mode = args_json_mode(args);
    if group_help_requested(args) {
        return CliOutcome::ok(format!(
            "{program} history [--json]\n查看本机最近的抓取记录。不会读取光驱或打开输出文件。\n{}",
            control::usage(program, "history")
        ));
    }
    if args.len() > 1 || args.first().is_some_and(|a| a != "--json") {
        return usage_error(program, "history", json_mode, "只支持一次 --json");
    }
    match crate::capture_history::list() {
        Ok(records) if json_mode => CliOutcome::ok(pretty_json(&json!({
            "ok":true, "command":"history", "schema_version":REPORT_SCHEMA_VERSION, "records":records,
        }))),
        Ok(records) => {
            use std::fmt::Write as _;
            let mut text = format!("抓取记录（{}）\n", records.len());
            for row in records {
                let _ = writeln!(
                    text,
                    "{}  {}  {}  {}  {}  {}  {}",
                    row.job_id,
                    row.finished_at,
                    row.drive.as_deref().unwrap_or("-"),
                    row.mode,
                    row.outcome,
                    row.name,
                    row.destination.as_deref().unwrap_or("-")
                );
            }
            CliOutcome::ok(text)
        }
        Err(error) => command_failure(program, "history", json_mode, EXIT_SOURCE, &error),
    }
}

fn scan_chapters(
    source: &str,
    mpls: Option<&str>,
) -> Result<crate::chapter_menu::ChapterScanDto, String> {
    let source = source.trim();
    let local = source
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("file:"))
        .map_or(source, |_| source[5..].trim());
    let path = std::path::Path::new(local);
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
    {
        return core_cli::scan_chapters(source, mpls);
    }
    if mpls.is_some() {
        return Err("[CLI_INVALID_ARGUMENT] MKV 内嵌章节不接受 --mpls".into());
    }
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("[CHAPTER_IO_FAILED] {e}"))?
            .join(path)
    };
    crate::chapter_menu::chapter_scan(
        absolute
            .into_os_string()
            .into_string()
            .map_err(|_| "[MKV_INPUT_INVALID] 请使用 UTF-8 路径")?,
        None,
    )
}

fn run_chapter(
    program_name: &str,
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
) -> CliOutcome {
    let options = &args[1..];
    if group_help_requested(options) {
        let core_help = core_cli::run(&["chapter".to_string(), "--help".to_string()], context);
        return CliOutcome::ok(format!(
            "{}  {CHAPTER_OCR_USAGE}\n  {CHAPTER_OCR_STATUS_USAGE}\n  {}\n  {}\n  {}\n",
            core_help.stdout, chapter_ai::MODELS_USAGE, chapter_ai::VISION_USAGE, chapter_review::USAGE
        ));
    }
    match options.first().map(String::as_str) {
        Some("ocr") => ocr::run_ocr(program_name, &options[1..]),
        Some("ocr-status") => ocr::run_status(program_name, &options[1..]),
        Some(name @ ("ai-models" | "ai-ocr")) => {
            chapter_ai::run(program_name, name, &options[1..], stdin)
        }
        Some("review") => chapter_review::run(program_name, &options[1..]),
        Some("scan") => core_cli::chapter_scan_with(
            &options[1..],
            program_name,
            scan_chapters,
            "也支持读取本机 MKV 的内嵌章节和章名。读取 MKV 时省略 --mpls。\n",
        ),
        Some("apply") => {
            core_cli::chapter_apply_with(&options[1..], context, stdin, |path, chapters, env| {
                crate::capture_history::track_chapter_edit(path, || {
                    blushift_core::chapter::apply::apply_chapters(
                        path,
                        chapters,
                        env,
                        &blushift_core::chapter::SystemCommandRunner,
                    )
                })
            })
        }
        other => {
            let command = other
                .filter(|name| !name.starts_with('-'))
                .map_or_else(|| "chapter".to_string(), |name| format!("chapter {name}"));
            let message = match other {
                Some(name) => format!(
                    "用法错误：未知 chapter 子命令 `{name}`（支持 scan|apply|ocr|ocr-status|ai-models|ai-ocr|review）"
                ),
                None => "用法错误：chapter 需要子命令 scan|apply|ocr|ocr-status|ai-models|ai-ocr|review。".to_string(),
            };
            command_failure(
                program_name,
                &command,
                args_json_mode(args),
                EXIT_USAGE,
                &message,
            )
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// serve / daemon
// ─────────────────────────────────────────────────────────────────────────────

/// 运行已解析的无头入口，桌面与 CLI 共用用法错误格式。
pub fn run_headless_entry(
    program_name: &str,
    options: Result<HeadlessRunOptions, HeadlessUsageError>,
) -> CliOutcome {
    match options {
        Ok(options) => headless_runner::run_headless_server(&options),
        Err(error) => usage_error(
            program_name,
            error.mode.as_str(),
            error.json,
            &error.message,
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// drives
// ─────────────────────────────────────────────────────────────────────────────

fn run_drives(program_name: &str, args: &[String]) -> CliOutcome {
    let json_mode = args_json_mode(args);
    let mut json_output = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return CliOutcome::ok(drives_help(program_name)),
            "--json" => json_output = true,
            other => {
                return usage_error(
                    program_name,
                    "drives",
                    json_mode,
                    &format!("未知参数 `{other}`（只支持 --json）"),
                )
            }
        }
    }
    match crate::commands::disc_list_drives() {
        Ok(drives) => {
            if json_output {
                CliOutcome::ok(pretty_json(&drives_json_value(&drives)))
            } else {
                CliOutcome::ok(format_drives_human(&drives))
            }
        }
        Err(message) => command_failure(
            program_name,
            "drives",
            json_mode,
            EXIT_SOURCE,
            &message,
        ),
    }
}

/// `drives --help`。
fn drives_help(program_name: &str) -> String {
    format!(
        "{program_name} drives — 只读枚举本机光驱与卷摘要（不打开 SCSI、不读盘数据）\n\
         \n\
         用法：\n\
         \x20 {program_name} drives [--json]\n\
         \n\
         输出（--json）：\n\
         \x20 {{ \"ok\": true, \"schema_version\": {REPORT_SCHEMA_VERSION}, \"command\": \"drives\",\n\
         \x20   \"drives\": [{{ \"drive\": \"F\", \"ready\": true, \"label\": \"DISC\", \"policyKey\": \"slot:F\" }}] }}\n"
    )
}

fn drives_json_value(drives: &[DriveSummary]) -> Value {
    json!({
        "ok": true,
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": "drives",
        "drives": drives,
    })
}

/// 人类可读光驱表（纯函数；单测不访问设备）。
fn format_drives_human(drives: &[DriveSummary]) -> String {
    if drives.is_empty() {
        return "未发现光驱（只读枚举；不代表没有可用光驱，见系统设备管理器）\n".to_string();
    }
    let mut text = format!("光驱（{} 个）：\n", drives.len());
    for drive in drives {
        text.push_str(&format!(
            "  {}  ready={}  卷标={}  policyKey={}\n",
            drive.drive,
            drive.ready,
            drive.label.as_deref().unwrap_or("<无>"),
            drive.policy_key
        ));
    }
    text
}

// ─────────────────────────────────────────────────────────────────────────────
// cd probe
// ─────────────────────────────────────────────────────────────────────────────

fn run_cd(program_name: &str, args: &[String], stdin: Option<&str>) -> CliOutcome {
    if args.is_empty() || group_help_requested(args) {
        return CliOutcome::ok(cd_help(program_name));
    }
    let json_mode = args_json_mode(args);
    match args[0].as_str() {
        "probe" => run_cd_probe(program_name, &args[1..], json_mode),
        "rip" => cd_rip::run(program_name, args, stdin),
        other => usage_error(
            program_name,
            "cd",
            json_mode,
            &format!("未知 `cd` 子命令 `{other}`（支持 probe|rip）"),
        ),
    }
}

fn cd_help(program_name: &str) -> String {
    format!(
        "{program_name} cd — Audio CD 命令\n\
         \n\
         用法：\n\
         \x20 {program_name} cd probe --drive <D|/dev/sr0> [--json]\n\
         \x20 {program_name} {CD_RIP_USAGE}\n\
         \x20 {program_name} cd --help [--json]\n\
         \n\
         说明：`cd probe` 只读取 TOC/驱动身份/偏移建议（不读音频数据、不抓轨、不弹仓）。\n\
         `cd rip` 接受显式抓轨请求。使用 `--dry-run` 检查请求，`--request -` 从 stdin 读取 JSON。\n\
         \n\
         输出（--json）：\n\
         \x20 {{ \"ok\": true, \"schema_version\": {REPORT_SCHEMA_VERSION}, \"command\": \"cd probe\",\n\
         \x20   \"drive\": \"F\", \"toc\": {{ \"leadoutLba\": 0, \"audioTrackCount\": 12, ... }} }}\n"
    )
}

fn cd_probe_help(program_name: &str) -> String {
    format!(
        "{program_name} cd probe — 只读探测 Audio CD 的 TOC / 驱动身份 / 读偏移建议\n\
         \n\
         用法：\n\
         \x20 {program_name} cd probe --drive <D|/dev/sr0> [--json]\n\
         \n\
         参数：\n\
         \x20 --drive D|/dev/sr0  必填：显式光驱（不会自动选择光驱）\n\
         \x20 --json              输出结构化 JSON\n"
    )
}

fn run_cd_probe(program_name: &str, args: &[String], json_mode: bool) -> CliOutcome {
    let mut drive: Option<String> = None;
    let mut json_output = false;
    let mut index = 0;
    while index < args.len() {
        let token = args[index].as_str();
        let (arg, inline) = match token.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (token, None),
        };
        match arg {
            "-h" | "--help" => {
                if inline.is_some() {
                    return usage_error(
                        program_name,
                        "cd probe",
                        json_mode,
                        "`--help` 不接受值",
                    );
                }
                return CliOutcome::ok(cd_probe_help(program_name));
            }
            "--json" => {
                if inline.is_some() {
                    return usage_error(
                        program_name,
                        "cd probe",
                        json_mode,
                        "`--json` 不接受值",
                    );
                }
                json_output = true;
            }
            "--drive" => {
                let value = match inline {
                    Some(value) if !value.is_empty() => value.to_string(),
                    Some(_) => {
                        return usage_error(
                            program_name,
                            "cd probe",
                            json_mode,
                            "`--drive` 的值不能为空",
                        )
                    }
                    None => {
                        index += 1;
                        let value = match args.get(index) {
                            Some(value) => value.clone(),
                            None => {
                                return usage_error(
                                    program_name,
                                    "cd probe",
                                    json_mode,
                                    "`--drive` 缺少值（例如 `--drive F` 或 `--drive /dev/sr0`）",
                                )
                            }
                        };
                        if value.starts_with("--") {
                            return usage_error(
                                program_name,
                                "cd probe",
                                json_mode,
                                &format!("`--drive` 缺少值（收到了另一个参数 `{value}`）"),
                            );
                        }
                        value
                    }
                };
                if value.trim().is_empty() {
                    return usage_error(
                        program_name,
                        "cd probe",
                        json_mode,
                        "`--drive` 的值不能为空",
                    );
                }
                drive = Some(value);
            }
            other => {
                return usage_error(
                    program_name,
                    "cd probe",
                    json_mode,
                    &format!("未知参数 `{other}`（只支持 --drive / --json / --help）"),
                )
            }
        }
        index += 1;
    }
    let Some(drive) = drive else {
        return usage_error(
            program_name,
            "cd probe",
            json_mode,
            "缺少 `--drive`：`cd probe` 只读探测必须显式指定光驱（不会自动选择）",
        );
    };
    match crate::commands::cd_probe_toc(drive) {
        Ok(dto) => {
            if json_output {
                CliOutcome::ok(pretty_json(&cd_probe_json_value(&dto)))
            } else {
                CliOutcome::ok(format_cd_probe_human(&dto))
            }
        }
        Err(message) => command_failure(
            program_name,
            "cd probe",
            json_mode,
            EXIT_SOURCE,
            &message,
        ),
    }
}

fn cd_probe_json_value(dto: &CdProbeDto) -> Value {
    let mut value = serde_json::to_value(dto).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_string(), Value::Bool(true));
        object.insert(
            "schema_version".to_string(),
            json!(REPORT_SCHEMA_VERSION),
        );
        object.insert("command".to_string(), Value::String("cd probe".to_string()));
    }
    value
}

/// 读偏移建议的人类可读验证状态。
///
/// `exact=false` 是接口前缀/厂商别名等容错回退，**不得**显示为「官方表验证」；
/// 即使上游误把 `verified` 置 true，也以 `exact` 为准拒绝官方验证文案。
fn cd_offset_verification_label(offset: &CdOffsetSuggestionDto) -> &'static str {
    match (offset.exact, offset.verified) {
        (Some(true), true) => "（已由官方表验证）",
        _ => "（未验证）",
    }
}

/// stock cyanrip 抓取限制的人类可读提示（JSON 仍保留完整 `diagnostics`）。
fn format_cd_probe_cyanrip_limits(diagnostics: &[CdProbeDiagnosticDto]) -> String {
    let messages: Vec<&str> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.stage == CD_PROBE_STAGE_CYANRIP)
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    if messages.is_empty() {
        return String::new();
    }
    let mut text = String::from("  ⚠ stock cyanrip 抓取限制：\n");
    for message in messages {
        text.push_str(&format!("    - {message}\n"));
    }
    text
}

/// 人类可读 TOC 摘要（纯函数）。
fn format_cd_probe_human(dto: &CdProbeDto) -> String {
    let mut text = String::new();
    text.push_str(&format!(
        "Audio CD TOC：光驱 {}\n\
         \x20 音频轨={}，数据轨={}，总帧={}，lead-out LBA={}\n",
        dto.drive,
        dto.toc.audio_track_count,
        dto.toc.data_track_count,
        dto.toc.total_frames,
        dto.toc.leadout_lba
    ));
    text.push_str(&format_cd_probe_cyanrip_limits(&dto.diagnostics));
    if let Some(identity) = dto.identity.as_ref() {
        text.push_str(&format!(
            "  光驱型号：{}{}\n",
            identity.model,
            identity
                .revision
                .trim()
                .is_empty()
                .then(String::new)
                .unwrap_or_else(|| format!("（固件 {}）", identity.revision.trim()))
        ));
    }
    if dto.offset.available {
        text.push_str(&format!(
            "  读偏移建议：{}{}\n",
            dto.offset
                .offset
                .map(|offset| offset.to_string())
                .unwrap_or_else(|| "<未知>".to_string()),
            cd_offset_verification_label(&dto.offset)
        ));
    } else {
        text.push_str(&format!("  读偏移建议：未匹配官方表（{}）\n", dto.offset.note));
    }
    if let Some(frames) = dto.htoa_candidate_frames {
        text.push_str(&format!("  HTOA 候选：{frames} 帧\n"));
    }
    if let Some(mb_discid) = dto.disc_ids.mb_discid.as_deref() {
        text.push_str(&format!("  MusicBrainz DiscID：{mb_discid}\n"));
    }
    if !dto.toc.tracks.is_empty() {
        text.push_str("  轨道：\n");
        for track in dto.toc.tracks.iter().take(20) {
            text.push_str(&format!(
                "    {:>2}  {}  LBA {}{}\n",
                track.number,
                track.kind,
                track.start_lba,
                if track.pregap_frames > 0 {
                    format!("（pregap {} 帧）", track.pregap_frames)
                } else {
                    String::new()
                }
            ));
        }
        if dto.toc.tracks.len() > 20 {
            text.push_str(&format!("    … 其余 {} 轨省略\n", dto.toc.tracks.len() - 20));
        }
    }
    if !dto.diagnostics.is_empty() {
        text.push_str(&format!("  诊断：{} 条（--json 查看详情）\n", dto.diagnostics.len()));
    }
    text
}

// ─────────────────────────────────────────────────────────────────────────────
// 错误 / JSON 输出
// ─────────────────────────────────────────────────────────────────────────────

fn args_json_mode(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="))
}

/// Recognize the standalone JSON flag before the end of options.
fn requests_json(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json")
}

fn pretty_json(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    text.push('\n');
    text
}

/// 从 `[CODE] message` 提取稳定错误码（无前缀 → `CLI_ERROR`）。
fn error_code_from_message(message: &str) -> String {
    let trimmed = message.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((code, _)) = rest.split_once(']') {
            if !code.is_empty()
                && code
                    .chars()
                    .all(|character| {
                        character.is_ascii_uppercase()
                            || character.is_ascii_digit()
                            || character == '_'
                    })
            {
                return code.to_string();
            }
        }
    }
    "CLI_ERROR".to_string()
}

fn usage_error(
    program_name: &str,
    command: &str,
    json_mode: bool,
    message: &str,
) -> CliOutcome {
    let hint = format!("运行 `{program_name} {command} --help` 查看可用参数与安全默认值。");
    let human = format!("[CLI_INVALID_ARGUMENT] {message}\n{hint}\n");
    if !json_mode {
        return CliOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: human,
        };
    }
    let value = json!({
        "ok": false,
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": command,
        "error": {
            "code": "CLI_INVALID_ARGUMENT",
            "message": message,
            "exit_code": EXIT_USAGE,
            "hint": hint,
        },
    });
    CliOutcome {
        exit_code: EXIT_USAGE,
        stdout: pretty_json(&value),
        stderr: human,
    }
}

fn command_failure(
    program_name: &str,
    command: &str,
    json_mode: bool,
    exit_code: i32,
    message: &str,
) -> CliOutcome {
    let mut stderr: String = message.trim().to_string();
    if !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    if !json_mode {
        return CliOutcome {
            exit_code,
            stdout: String::new(),
            stderr,
        };
    }
    let code = error_code_from_message(message);
    let hint = format!("运行 `{program_name} {command} --help` 查看参数与排障建议。");
    let value = json!({
        "ok": false,
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": command,
        "error": {
            "code": code,
            "message": message.trim(),
            "exit_code": exit_code,
            "hint": hint,
        },
    });
    CliOutcome {
        exit_code,
        stdout: pretty_json(&value),
        stderr,
    }
}

/// flush stdout/stderr（生产入口可选调用；保持与核心 CLI 一致的输出顺序）。
pub fn flush_stdio() {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（离线：不打开光驱、不启动 HTTP）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use blushift_core::platform::paths::{EnvMap, OsFamily, PlatformPaths};

    use super::*;
    use crate::headless_daemon::config::HeadlessSettings;
    use crate::headless_daemon::test_support::TempDir;

    fn test_context() -> CliContext {
        let env = EnvMap::from_pairs([
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
            ("XDG_STATE_HOME", "/home/tester/.local/state"),
            ("XDG_DATA_HOME", "/home/tester/.local/share"),
            ("XDG_CACHE_HOME", "/home/tester/.cache"),
            ("PATH", ""),
        ]);
        let paths = PlatformPaths::resolve(OsFamily::Linux, &env, Path::new("/opt/blushift"));
        CliContext::for_test_with_env("blushift", paths, env)
    }

    fn run(context: &CliContext, args: &[&str]) -> CliOutcome {
        run_with_stdin(
            "blushift",
            args.iter().map(|arg| (*arg).to_string()),
            context,
            None,
        )
    }

    fn parse_json(outcome: &CliOutcome) -> Value {
        serde_json::from_str(&outcome.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout 必须是单个 JSON 文档：{error}\nstdout={}\nstderr={}",
                outcome.stdout, outcome.stderr
            )
        })
    }

    fn temp_config(root: &TempDir) -> PathBuf {
        let path = root.path().join("headless.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&HeadlessSettings::default()).expect("序列化设置"),
        )
        .expect("写入临时配置");
        path
    }

    #[test]
    fn top_level_help_lists_unified_engine_commands() {
        let outcome = run(&test_context(), &["--help"]);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        for expected in [
            "serve",
            "daemon",
            "drives",
            "history",
            "cd probe",
            "probe --source",
            "--version",
        ] {
            assert!(
                outcome.stdout.contains(expected),
                "统一帮助缺少 {expected}：{}",
                outcome.stdout
            );
        }
        // 无参数与 `help` 等价。
        for args in [&[][..], &["help"][..]] {
            let outcome = run(&test_context(), args);
            assert_eq!(outcome.exit_code, EXIT_OK);
            assert!(outcome.stdout.contains("serve"));
        }
    }

    #[test]
    fn top_level_help_continuation_lines_never_repeat_program_name_before_flags() {
        let text = help_text("blushift-linux-headless");
        assert!(
            text.contains("--max-cycles"),
            "统一帮助必须提到 --max-cycles：\n{text}"
        );
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("blushift-linux-headless") else {
                continue;
            };
            assert!(
                !rest.trim_start().starts_with("[--"),
                "帮助续行不得重复程序名后接裸标志（会被误读为可执行命令）：{line:?}\n{text}"
            );
        }
    }

    #[test]
    fn serve_daemon_and_cd_help_are_successful() {
        let context = test_context();
        for args in [
            &["serve", "--help"][..],
            &["daemon", "--help"][..],
            &["cd", "--help"][..],
            &["cd", "probe", "--help"][..],
            &["drives", "--help"][..],
            &["history", "--help"][..],
        ] {
            let outcome = run(&context, args);
            assert_eq!(outcome.exit_code, EXIT_OK, "{args:?} → {}", outcome.stderr);
            assert!(!outcome.stdout.trim().is_empty(), "{args:?} 帮助不能为空");
        }
        let serve = run(&context, &["serve", "--help"]);
        assert!(serve.stdout.contains("--no-daemon"), "{}", serve.stdout);
        let daemon = run(&context, &["daemon", "--help"]);
        assert!(daemon.stdout.contains("webui-settings.json"), "{}", daemon.stdout);
        assert!(daemon.stdout.contains("--max-cycles"), "{}", daemon.stdout);
    }

    #[test]
    fn invalid_serve_args_are_usage_errors_and_json_is_structured() {
        let context = test_context();
        for args in [
            &["serve", "--port", "80"][..],
            &["serve", "--port", "abc"][..],
            &["serve", "--bind", "0.0.0.0"][..],
            &["daemon", "--bind", "wan"][..],
        ] {
            let outcome = run(&context, args);
            assert_eq!(outcome.exit_code, EXIT_USAGE, "{args:?} → {}", outcome.stderr);
            assert!(outcome.stdout.is_empty(), "无 --json 时 stdout 应为空");
            assert!(outcome.stderr.contains("CLI_INVALID_ARGUMENT"));
        }
        let outcome = run(&context, &["serve", "--port", "80", "--json"]);
        assert_eq!(outcome.exit_code, EXIT_USAGE);
        let value = parse_json(&outcome);
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "serve");
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);
    }

    #[test]
    fn headless_info_requests_use_the_shared_option_boundaries() {
        let context = test_context();
        let version = run(&context, &["--version"]);
        assert_eq!(version.exit_code, EXIT_OK, "{}", version.stderr);
        for command in ["serve", "daemon"] {
            let help = run(&context, &[command, "--help"]);
            assert_eq!(run(&context, &[command, "--bogus", "-V", "-h"]), help);
            assert_eq!(
                run(&context, &[command, "--config", "serve", "-V"]),
                version
            );
            let invalid = run(&context, &[command, "--config", "--version", "--json"]);
            assert_eq!(invalid.exit_code, EXIT_USAGE);
            let envelope: serde_json::Value = serde_json::from_str(&invalid.stdout).unwrap();
            assert_eq!(envelope["error"]["code"], "CLI_INVALID_ARGUMENT");
            assert!(
                envelope["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("--config")
            );
        }
        for args in [
            &["serve", "--max-cycles=--version"][..],
            &["serve", "--version=1"][..],
            &["daemon", "--config", "--", "--version", "--json"][..],
        ] {
            let outcome = run(&context, args);
            assert_eq!(
                outcome.exit_code, EXIT_USAGE,
                "{args:?} → {}",
                outcome.stderr
            );
            assert!(outcome.stdout.is_empty(), "{args:?}");
        }
    }

    #[test]
    fn daemon_missing_explicit_config_exits_3_with_config_io_json() {
        let root = TempDir::new("blushift-cli-config-missing");
        let missing = root.path().join("missing.json");
        let outcome = run(
            &test_context(),
            &[
                "daemon",
                "--once",
                "--dry-run",
                "--json",
                "--config",
                &missing.display().to_string(),
            ],
        );
        assert_eq!(
            outcome.exit_code,
            headless_runner::EXIT_CONFIG_ERROR,
            "{}",
            outcome.stderr
        );
        let value = parse_json(&outcome);
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "daemon");
        assert_eq!(value["error"]["code"], "HEADLESS_CONFIG_IO");
        assert!(outcome.stderr.contains("HEADLESS_CONFIG_IO"));
    }

    #[test]
    fn daemon_once_dry_run_json_with_temp_config_exits_0_without_hardware() {
        let root = TempDir::new("blushift-cli-once-dry-run");
        let config = temp_config(&root);
        let outcome = run(
            &test_context(),
            &[
                "daemon",
                "--once",
                "--dry-run",
                "--json",
                "--config",
                &config.display().to_string(),
            ],
        );
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value = parse_json(&outcome);
        assert_eq!(value["ok"], true);
        assert_eq!(value["mode"], "once");
        assert_eq!(value["command"], "daemon");
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["enabled"], false);
        assert_eq!(value["webui"], false);
        assert!(value["drives"].as_array().is_some_and(Vec::is_empty));
        assert!(value["actions"].as_array().is_some_and(Vec::is_empty));
    }

    #[test]
    fn drives_formatting_helpers_are_offline_and_structured() {
        let drives = vec![
            DriveSummary {
                policy_key: "slot:F".into(),
                drive: "F".to_string(),
                identity: None,
                ready: true,
                media_present: Some(true),
                label: Some("MOVIE".to_string()),
            },
            DriveSummary {
                policy_key: "slot:G".into(),
                drive: "G".to_string(),
                identity: None,
                ready: false,
                media_present: Some(false),
                label: None,
            },
        ];
        let value = drives_json_value(&drives);
        assert_eq!(value["ok"], true);
        assert_eq!(value["schema_version"], REPORT_SCHEMA_VERSION);
        assert_eq!(value["command"], "drives");
        assert_eq!(value["drives"].as_array().map(Vec::len), Some(2));
        assert_eq!(value["drives"][0]["drive"], "F");
        assert_eq!(value["drives"][0]["label"], "MOVIE");
        assert_eq!(value["drives"][1]["ready"], false);

        let human = format_drives_human(&drives);
        assert!(human.contains("光驱（2 个）"), "{human}");
        assert!(human.contains("F  ready=true  卷标=MOVIE"), "{human}");
        assert!(human.contains("G  ready=false  卷标=<无>"), "{human}");
        assert_eq!(
            format_drives_human(&[]),
            "未发现光驱（只读枚举；不代表没有可用光驱，见系统设备管理器）\n"
        );
    }

    fn cd_offset_suggestion(exact: Option<bool>, verified: bool) -> CdOffsetSuggestionDto {
        CdOffsetSuggestionDto {
            available: true,
            offset: Some(667),
            submissions: Some(255),
            percent: None,
            matched_name: Some("PIONEER  - BD-RW   BDR-UD04".to_string()),
            exact,
            table_source: Some("bundled".to_string()),
            table_records: Some(1),
            table_date: None,
            verified,
            note: String::new(),
        }
    }

    #[test]
    fn cd_probe_offset_label_never_calls_fuzzy_match_official_verified() {
        assert_eq!(
            cd_offset_verification_label(&cd_offset_suggestion(Some(true), true)),
            "（已由官方表验证）"
        );
        // exact=false 容错命中：即使 verified 误为 true，也不得称“官方表验证”。
        for verified in [false, true] {
            let label = cd_offset_verification_label(&cd_offset_suggestion(Some(false), verified));
            assert_eq!(label, "（未验证）");
            assert!(!label.contains("官方表验证"), "{label}");
        }
        assert_eq!(
            cd_offset_verification_label(&cd_offset_suggestion(None, false)),
            "（未验证）"
        );
    }

    #[test]
    fn cd_probe_requires_explicit_drive_before_touching_devices() {
        let context = test_context();
        let outcome = run(&context, &["cd", "probe"]);
        assert_eq!(outcome.exit_code, EXIT_USAGE);
        assert!(outcome.stderr.contains("--drive"), "{}", outcome.stderr);

        let outcome = run(&context, &["cd", "probe", "--drive", "--json"]);
        assert_eq!(outcome.exit_code, EXIT_USAGE);
        assert!(outcome.stderr.contains("缺少值"), "{}", outcome.stderr);
    }

    #[test]
    fn cd_probe_error_formatting_has_single_cd_invalid_drive_prefix() {
        let context = test_context();
        // "AA" 在 Windows/Linux 上都不是合法盘符/槽位：在触碰设备前失败。
        let outcome = run(&context, &["cd", "probe", "--drive", "AA", "--json"]);
        assert_eq!(outcome.exit_code, EXIT_SOURCE, "{}", outcome.stderr);
        let value = parse_json(&outcome);
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "cd probe");
        assert_eq!(value["error"]["code"], "CD_INVALID_DRIVE");
        let message = value["error"]["message"].as_str().unwrap_or_default();
        assert_eq!(
            message.matches("[CD_INVALID_DRIVE]").count(),
            1,
            "只允许单层 [CD_INVALID_DRIVE]：{message}"
        );
        assert!(!message.contains("[INVALID_DRIVE]"), "{message}");

        // Linux 上 'Z'（Windows 盘符）会走到 CD 探测层：旧实现会拼出
        // `[CD_INVALID_DRIVE] CD 探测失败 [CD_INVALID_DRIVE]：...` 双层前缀。
        #[cfg(target_os = "linux")]
        {
            let outcome = run(&context, &["cd", "probe", "--drive", "Z", "--json"]);
            assert_eq!(outcome.exit_code, EXIT_SOURCE, "{}", outcome.stderr);
            let value = parse_json(&outcome);
            assert_eq!(value["error"]["code"], "CD_INVALID_DRIVE");
            let message = value["error"]["message"].as_str().unwrap_or_default();
            assert_eq!(
                message.matches("[CD_INVALID_DRIVE]").count(),
                1,
                "只允许单层 [CD_INVALID_DRIVE]：{message}"
            );
            assert!(!message.contains("[INVALID_DRIVE]"), "{message}");
            assert!(
                !message.contains("Win32"),
                "Linux 不得泄漏 Win32 文案：{message}"
            );
        }
    }

    #[test]
    fn cd_probe_human_surfaces_stock_cyanrip_limits() {
        let diagnostics = vec![
            CdProbeDiagnosticDto {
                stage: "fullToc".to_string(),
                message: "普通 Full TOC 诊断".to_string(),
            },
            CdProbeDiagnosticDto {
                stage: CD_PROBE_STAGE_CYANRIP.to_string(),
                message: "stock cyanrip 0.9.3.1 无法按当前 TOC 整盘抓取末音频轨 2".to_string(),
            },
        ];
        let text = format_cd_probe_cyanrip_limits(&diagnostics);
        assert!(text.contains("stock cyanrip 抓取限制"), "{text}");
        assert!(text.contains("无法按当前 TOC 整盘抓取"), "{text}");
        assert!(
            !text.contains("普通 Full TOC 诊断"),
            "只展示 cyanrip stage：{text}"
        );
        assert!(format_cd_probe_cyanrip_limits(&[]).is_empty());
    }

    #[test]
    fn version_and_unknown_commands_forward_to_the_core_cli() {
        let context = test_context();
        let version = run(&context, &["--version"]);
        assert_eq!(version.exit_code, EXIT_OK, "{}", version.stderr);
        assert!(version.stdout.contains("blushift"), "{}", version.stdout);

        let unknown = run(&context, &["definitely-not-a-command"]);
        assert_eq!(unknown.exit_code, EXIT_USAGE);
        assert!(
            unknown.stderr.contains("未知命令"),
            "核心 CLI 用法错误应保留：{}",
            unknown.stderr
        );
    }

    #[test]
    fn json_command_labels_are_stable() {
        assert_eq!(HeadlessEntryMode::Serve.as_str(), "serve");
        assert_eq!(HeadlessEntryMode::Daemon.as_str(), "daemon");
        assert_eq!(error_code_from_message("[HEADLESS_CONFIG_IO] boom"), "HEADLESS_CONFIG_IO");
        assert_eq!(error_code_from_message("plain failure"), "CLI_ERROR");
    }
}
