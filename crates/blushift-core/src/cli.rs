//! One unified, cross-platform CLI engine.
//!
//! The same parser/executor/JSON/exit codes power `blushift-cli` and the Linux headless
//! binary; only the displayed program name differs. GUI-only workflows (menu OCR capture,
//! poster pickers, CD calibration wizard, mpv playback, UAC firmware/raw) are intentionally
//! absent.
//!
//! Supported commands:
//! - `probe --source <iso:...|file:...> [--human] [--sha256] [--json]`
//! - `rip|export --source ... --output DIR --mode mkv|backup [--title all|ID]
//!   [--cache-mb N] [--minlength S] [--makemkv PATH] [--dry-run] [--json]`
//! - `chapter scan --source <PATH|file:...|iso:...> [--mpls ID] [--for-split] [--json]`
//! - `chapter apply --mkv PATH --chapters <JSON_PATH|-> [--mkvpropedit PATH] [--dry-run] [--json]`
//! - `split (--plan <JSON_PATH|-> | --mkv <MKV> --output-dir <DIR> --cut <TIME> [--cut ...])`
//!   `[--truehd-preroll | --no-truehd-preroll] [--mkvmerge PATH] [--flac PATH] [--dry-run] [--json]`
//! - `config validate --file <PATH|-> [--json]`
//! - `tools [--json]`, `paths [--json]`, `capabilities [--json]`, `schema [--json]`
//! - `--help`, `--version`
//!
//! Automation contract:
//! - `--flag value` and `--flag=value` are equivalent.
//! - When `--json` is present, **stdout is always one JSON document**: successes carry
//!   `ok: true` (plus `schema_version`/`command`) and failures carry a structured
//!   `{ ok: false, error: { code, message, exit_code, hint } }` envelope. A concise human
//!   error is still written to stderr, and the process exit code is deterministic.
//! - `-` reads the JSON payload from stdin for `--chapters`, `--plan` and `--file`
//!   (tests inject stdin via [`run_with_stdin`], production reads process stdin).
//! - `--dry-run` validates inputs and shows the command. For `rip|export`, a missing MakeMKV
//!   produces a preview with `<makemkvcon>` and a warning. Execution requires MakeMKV.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::bd_source;
use crate::capability::{self, HostKind};
use crate::chapter::apply::{self as chapter_apply, ChapterEntry, MkvpropeditEnv};
use crate::chapter::mpls::{self, IsoPlaylistProvider};
use crate::chapter::split::{self, MkvmergeEnv};
use crate::chapter::udf_iso;
use crate::chapter::{scan_dto_from_result, ChapterScanDto, SystemCommandRunner};
use crate::headless::codes as headless_codes;
use crate::headless::config::{HeadlessSettings, NormalizedSettings};
use crate::platform::file_source::{
    self, execute_export_captured, plan_export, plan_export_preview, probe_source, ExportMode,
    ExportPlan, ExportRunOutcome, SourceKind,
};
use crate::platform::paths::{EnvMap, OsFamily, PlatformPaths};
use crate::platform::tools::{self, Tool, ToolEnv};

mod split_input;

/// Successful exit code.
pub const EXIT_OK: i32 = 0;
/// Usage / input validation error.
pub const EXIT_USAGE: i32 = 2;
/// Source / probe error.
pub const EXIT_SOURCE: i32 = 3;
/// External tool missing (or not executable).
pub const EXIT_TOOL_MISSING: i32 = 4;
/// Operation failed (chapter write/scan, split, ...).
pub const EXIT_OPERATION_FAILED: i32 = 5;
/// Export/rip process failed.
pub const EXIT_EXPORT_FAILED: i32 = 6;
/// MakeMKV backup does not accept `iso:`/`file:` sources.
pub const EXIT_BACKUP_UNSUPPORTED: i32 = 7;

/// Version reported by the CLI help and discovery commands.
pub const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Injectable CLI context (paths, environment and program name).
#[derive(Debug, Clone)]
pub struct CliContext {
    pub program_name: String,
    pub paths: PlatformPaths,
    pub env: EnvMap,
    pub tool_env: ToolEnv,
}

impl CliContext {
    /// Snapshot the current process environment.
    pub fn from_process(program_name: impl Into<String>) -> Self {
        let env = EnvMap::from_process();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let paths = PlatformPaths::resolve(OsFamily::current(), &env, &exe_dir);
        let tool_env = ToolEnv::from_platform_paths(&paths, &env);
        Self {
            program_name: program_name.into(),
            paths,
            env,
            tool_env,
        }
    }

    /// Test / injection context with the given paths and an empty environment.
    pub fn for_test(program_name: impl Into<String>, paths: PlatformPaths) -> Self {
        Self::for_test_with_env(program_name, paths, EnvMap::default())
    }

    /// Test / injection context with an explicit environment snapshot.
    pub fn for_test_with_env(
        program_name: impl Into<String>,
        paths: PlatformPaths,
        env: EnvMap,
    ) -> Self {
        let mut tool_env = ToolEnv::from_platform_paths(&paths, &env);
        tool_env.windows_registry = false;
        Self {
            program_name: program_name.into(),
            paths,
            env,
            tool_env,
        }
    }
}

/// CLI outcome (the binary prints it; tests assert on it directly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutcome {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_OK,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn fail(exit_code: i32, message: impl Into<String>) -> Self {
        let mut stderr = message.into();
        if !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        Self {
            exit_code,
            stdout: String::new(),
            stderr,
        }
    }
}

/// Print a CLI outcome and return its exit code (production binary adapter).
pub fn print_outcome(outcome: &CliOutcome) -> i32 {
    if !outcome.stdout.is_empty() {
        let _ = std::io::stdout().lock().write_all(outcome.stdout.as_bytes());
    }
    if !outcome.stderr.is_empty() {
        let _ = std::io::stderr().lock().write_all(outcome.stderr.as_bytes());
    }
    outcome.exit_code
}

/// Run the CLI with the current process environment.
pub fn run_with_program(program_name: &str, args: &[String]) -> CliOutcome {
    let context = CliContext::from_process(program_name);
    run(args, &context)
}

/// Production entry point: run, print, return the process exit code.
pub fn main_with_args(program_name: &str, args: impl IntoIterator<Item = String>) -> i32 {
    let args = args.into_iter().collect::<Vec<_>>();
    let outcome = run_with_program(program_name, &args);
    print_outcome(&outcome)
}

/// Execute one CLI invocation (no printing; pure outcome).
///
/// Reads the real process stdin when a command is given `-` as a JSON path. Use
/// [`run_with_stdin`] from tests and embedders to avoid touching process stdin.
pub fn run(args: &[String], context: &CliContext) -> CliOutcome {
    run_with_stdin(args, context, None)
}

/// Execute one CLI invocation with injectable stdin.
///
/// When `stdin` is `Some`, a command that expects `-` reads that string instead of the real
/// process stdin; otherwise `None` reads process stdin at the moment the payload is needed.
pub fn run_with_stdin(args: &[String], context: &CliContext, stdin: Option<&str>) -> CliOutcome {
    run_with_stdin_and_runner(args, context, stdin, &SystemExportRunner)
}

/// [`run_with_stdin`] with an injectable `makemkvcon` runner (unit tests script the
/// process outcome without spawning MakeMKV).
fn run_with_stdin_and_runner(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    export_runner: &dyn ExportCommandRunner,
) -> CliOutcome {
    let json_mode = args
        .iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="));
    let command = command_label(args);
    let outcome = dispatch(args, context, stdin, export_runner);
    finalize_json(outcome, json_mode, &context.program_name, &command)
}

fn dispatch(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    export_runner: &dyn ExportCommandRunner,
) -> CliOutcome {
    if args.is_empty() {
        return CliOutcome::ok(top_help(&context.program_name));
    }
    match args[0].as_str() {
        "--help" | "-h" | "help" => CliOutcome::ok(top_help(&context.program_name)),
        "--version" | "-V" | "version" => CliOutcome::ok(version_text(&context.program_name)),
        "probe" => command_probe(&args[1..], context),
        "rip" | "export" => command_rip(&args[1..], context, export_runner),
        "chapter" => command_chapter(&args[1..], context, stdin),
        "split" => command_split(
            &args[1..],
            context,
            stdin,
            &AtomicBool::new(false),
            |_, _| Ok(()),
            |_| {},
        ),
        "config" => command_config(&args[1..], context, stdin, str::trim, validate_core_config),
        "schema" => command_schema(&args[1..], context),
        "tools" => command_tools(&args[1..], context),
        "paths" => command_paths(&args[1..], context),
        "capabilities" => command_capabilities(&args[1..], context),
        other => CliOutcome::fail(
            EXIT_USAGE,
            format!(
                "用法错误：未知命令 `{other}`。用 `{} --help` 查看可用命令。",
                context.program_name
            ),
        ),
    }
}

// ---------------------------------------------------------------------------
// Option parser
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ParsedOptions {
    values: BTreeMap<String, Vec<String>>,
    flags: BTreeSet<String>,
    positionals: Vec<String>,
}

impl ParsedOptions {
    fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values(name).first().map(String::as_str)
    }

    fn values(&self, name: &str) -> &[String] {
        self.values.get(name).map(Vec::as_slice).unwrap_or_default()
    }

    fn require(&self, name: &str, usage: &str) -> Result<&str, CliOutcome> {
        self.value(name).ok_or_else(|| {
            CliOutcome::fail(EXIT_USAGE, format!("用法错误：缺少 `--{name}`。\n{usage}"))
        })
    }
}

fn parse_options(
    args: &[String],
    value_flags: &[&str],
    flag_names: &[&str],
    usage: &str,
) -> Result<ParsedOptions, CliOutcome> {
    parse_options_with_repeats(args, value_flags, &[], flag_names, usage)
}

fn parse_options_with_repeats(
    args: &[String],
    value_flags: &[&str],
    repeatable_flags: &[&str],
    flag_names: &[&str],
    usage: &str,
) -> Result<ParsedOptions, CliOutcome> {
    let mut parsed = ParsedOptions::default();
    let mut index = 0usize;
    let mut positional_only = false;
    while index < args.len() {
        let arg = &args[index];
        if positional_only {
            parsed.positionals.push(arg.clone());
            index += 1;
            continue;
        }
        if arg == "--" {
            positional_only = true;
            index += 1;
            continue;
        }
        if arg == "-h" {
            parsed.flags.insert("help".to_string());
        } else if let Some(rest) = arg.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (rest, None),
            };
            let repeatable = repeatable_flags.contains(&name);
            if repeatable || value_flags.contains(&name) {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        index += 1;
                        let value = args.get(index).cloned().ok_or_else(|| {
                            CliOutcome::fail(
                                EXIT_USAGE,
                                format!("用法错误：`--{name}` 缺少值。\n{usage}"),
                            )
                        })?;
                        if value.starts_with("--") || value == "-h" {
                            // `--source --json` must not consume the next option as a value
                            // (a single `-` stays valid: it selects stdin for `--file`).
                            return Err(CliOutcome::fail(
                                EXIT_USAGE,
                                format!(
                                    "[CLI_INVALID_ARGUMENT] 用法错误：`--{name}` 缺少值\
                                     （收到了另一个选项 `{value}`）。\n{usage}"
                                ),
                            ));
                        }
                        value
                    }
                };
                let values = parsed.values.entry(name.to_string()).or_default();
                if value.trim().is_empty() || (!repeatable && !values.is_empty()) {
                    let reason = if repeatable {
                        "不能为空"
                    } else {
                        "不能为空或重复指定"
                    };
                    return Err(CliOutcome::fail(
                        EXIT_USAGE,
                        format!("[CLI_INVALID_ARGUMENT] `--{name}` 的值{reason}。\n{usage}"),
                    ));
                }
                values.push(value);
            } else if name == "help" || flag_names.contains(&name) {
                if inline.is_some() {
                    return Err(CliOutcome::fail(
                        EXIT_USAGE,
                        format!("[CLI_INVALID_ARGUMENT] 用法错误：`--{name}` 不接受值。\n{usage}"),
                    ));
                }
                parsed.flags.insert(name.to_string());
            } else {
                return Err(CliOutcome::fail(
                    EXIT_USAGE,
                    format!("用法错误：未知选项 `--{name}`。\n{usage}"),
                ));
            }
        } else if arg.starts_with('-') && arg.len() > 1 {
            return Err(CliOutcome::fail(
                EXIT_USAGE,
                format!("用法错误：未知选项 `{arg}`。\n{usage}"),
            ));
        } else {
            parsed.positionals.push(arg.clone());
        }
        index += 1;
    }
    Ok(parsed)
}

fn no_positionals(parsed: &ParsedOptions, usage: &str) -> Result<(), CliOutcome> {
    if parsed.positionals.is_empty() {
        Ok(())
    } else {
        Err(CliOutcome::fail(
            EXIT_USAGE,
            format!(
                "用法错误：多余的参数 `{}`。\n{usage}",
                parsed.positionals.join(" ")
            ),
        ))
    }
}

fn pretty_json(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    text.push('\n');
    text
}

// ---------------------------------------------------------------------------
// Machine contract: command labels, stdin and the JSON envelope
// ---------------------------------------------------------------------------

/// Maximum JSON payload accepted from stdin (protects an agent pipeline from a runaway feed).
const MAX_STDIN_BYTES: u64 = 16 * 1024 * 1024;

/// Stable label used by the JSON envelope (`chapter apply`, `config validate`, ...).
fn command_label(args: &[String]) -> String {
    let Some(first) = args.first().map(String::as_str) else {
        return "cli".to_string();
    };
    match first {
        "chapter" | "config" => match args.get(1).map(String::as_str) {
            Some(subcommand) if !subcommand.starts_with('-') => format!("{first} {subcommand}"),
            _ => first.to_string(),
        },
        "probe" | "rip" | "export" | "split" | "tools" | "paths" | "capabilities" | "schema" => {
            first.to_string()
        }
        _ => "cli".to_string(),
    }
}

/// Split `[CODE] human message` into a stable code and a human-readable message.
fn error_code_and_message(stderr: &str) -> (String, String) {
    let trimmed = stderr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((code, tail)) = rest.split_once(']') {
            let valid_code = !code.is_empty()
                && code.chars().all(|character| {
                    character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
                });
            if valid_code {
                let message = tail.trim_start().trim_end();
                if !message.is_empty() {
                    return (code.to_string(), message.to_string());
                }
            }
        }
    }
    ("CLI_ERROR".to_string(), trimmed.to_string())
}

/// Optional recovery hint attached to the JSON error envelope.
fn error_hint(code: &str, exit_code: i32, program: &str) -> Option<String> {
    let hint = match code {
        "MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED" => {
            "MakeMKV 不能读取已解密 BDMV：请改用 ISO/原盘，或先用 MakeMKV 备份保留加密结构。"
                .to_string()
        }
        "MKVEXTRACT_NOT_FOUND" | "MKVTOOLNIX_DAMAGED" => {
            "请修复 MKVToolNix，或用 --mkvmerge 指定包含 mkvextract 的同一套安装。".to_string()
        }
        "FLAC_NOT_FOUND" => "请安装 flac，或用 --flac PATH 指定可执行文件。".to_string(),
        "MKV_SPLIT_TRUEHD_FAILED" => TRUE_HD_RETRY_HINT.to_string(),
        "MKVPROPEDIT_NOT_FOUND" | "MKVMERGE_NOT_FOUND" | "MAKEMKV_MISSING" => {
            format!("安装 MKVToolNix/MakeMKV，或用 --mkvpropedit/--mkvmerge/--makemkv 指定可执行文件；`{program} schema --json` 列出了对应 flags。")
        }
        "HEADLESS_CONFIG_PARSE" => {
            format!(
                "修复 JSON 语法或字段类型后重试。可运行 `{program} schema --json` 查看命令契约。"
            )
        }
        "HEADLESS_CONFIG_INVALID" => "按错误提示修正配置字段后重试。".to_string(),
        "MPLS_ISO_READ_FAILED" => {
            format!(
                "`chapter scan` 内置纯 Rust UDF 1.02–2.60（含 Blu-ray metadata partition）\
                 只读解析 `.iso` / `iso:` 来源，无需挂载；若仍失败，请确认镜像是完整蓝光 UDF \
                 （DVD/数据 ISO 或损坏镜像不支持），或先挂载为 BDMV 目录重试。\
                 `{program} schema --json` 列出了 `chapter scan --source` 的契约。"
            )
        }
        _ if exit_code == EXIT_USAGE => {
            format!("运行 `{program} schema --json` 获取完整命令契约，或 `{program} --help` 查看人类说明。")
        }
        _ if exit_code == EXIT_TOOL_MISSING => {
            "安装缺失的外部工具，或用显式工具路径参数重试。".to_string()
        }
        _ if exit_code == EXIT_SOURCE => {
            "检查 --source 指向的路径/ISO 是否存在且可读。".to_string()
        }
        _ => return None,
    };
    Some(hint)
}

fn structured_error_value(program: &str, command: &str, exit_code: i32, stderr: &str) -> Value {
    let (code, message) = error_code_and_message(stderr);
    let message = if message.is_empty() {
        "命令执行失败，但未提供错误文本。".to_string()
    } else {
        message
    };
    let mut error = json!({
        "code": code,
        "message": message,
        "exit_code": exit_code,
    });
    if let Some(hint) = error_hint(&code, exit_code, program) {
        error["hint"] = Value::String(hint);
    }
    json!({
        "ok": false,
        "schema_version": crate::CORE_SCHEMA_VERSION,
        "command": command,
        "error": error,
    })
}

/// Enforce the `--json` contract: `ok: true` on success, structured envelope on failure.
fn finalize_json(
    mut outcome: CliOutcome,
    json_mode: bool,
    program: &str,
    command: &str,
) -> CliOutcome {
    if !json_mode {
        return outcome;
    }
    if outcome.exit_code == EXIT_OK {
        if let Ok(mut value) = serde_json::from_str::<Value>(&outcome.stdout) {
            if let Some(object) = value.as_object_mut() {
                object.insert("ok".to_string(), Value::Bool(true));
                object
                    .entry("schema_version".to_string())
                    .or_insert_with(|| json!(crate::CORE_SCHEMA_VERSION));
                object
                    .entry("command".to_string())
                    .or_insert_with(|| json!(command));
                outcome.stdout = pretty_json(&value);
            }
        }
        return outcome;
    }
    let already_structured = serde_json::from_str::<Value>(&outcome.stdout)
        .ok()
        .is_some_and(|value| value.get("ok").and_then(Value::as_bool) == Some(false));
    if !already_structured {
        outcome.stdout = pretty_json(&structured_error_value(
            program,
            command,
            outcome.exit_code,
            &outcome.stderr,
        ));
    }
    outcome
}

/// Read stdin (or the injected test payload) up to [`MAX_STDIN_BYTES`].
fn read_stdin_bytes(stdin: Option<&str>) -> Result<Vec<u8>, String> {
    if let Some(text) = stdin {
        return Ok(text.as_bytes().to_vec());
    }
    let handle = std::io::stdin();
    let mut reader = handle.lock().take(MAX_STDIN_BYTES + 1);
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_STDIN_BYTES {
        return Err(format!(
            "标准输入超过 {MAX_STDIN_BYTES} 字节上限；请改用文件路径"
        ));
    }
    Ok(bytes)
}

fn read_stdin_text(stdin: Option<&str>) -> Result<String, String> {
    String::from_utf8(read_stdin_bytes(stdin)?).map_err(|error| error.to_string())
}

/// Read a JSON document from `PATH` or from stdin when the path is exactly `-`.
fn read_json_input(
    raw: &str,
    stdin: Option<&str>,
    label: &str,
    io_code: &str,
) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed == "-" {
        return read_stdin_text(stdin)
            .map_err(|error| format!("[{io_code}] 读取{label}（标准输入）失败：{error}"));
    }
    std::fs::read_to_string(trimmed)
        .map_err(|error| format!("[{io_code}] 无法读取{label}（{trimmed}）：{error}"))
}

// ---------------------------------------------------------------------------
// Help / version
// ---------------------------------------------------------------------------

fn version_text(program: &str) -> String {
    format!(
        "{program} {CLI_VERSION} (blushift-core {})\n",
        crate::CORE_SCHEMA_VERSION
    )
}

/// Human-readable help shared by `--help` and the binary help entry points.
pub fn help_text(program: &str) -> String {
    format!(
        "{program} — Blushift 统一 CLI（Windows/Linux 同一实现）\n\
         \n\
         用法：\n\
           {program} probe --source <iso:...|file:...> [--human] [--sha256] [--json]\n\
           {program} rip --source <...> --output DIR [--mode mkv] [--title all|ID] [--cache-mb N] [--dry-run] [--json]\n\
           {program} export --source <...> --output DIR [--mode mkv] [--dry-run] [--json]\n\
           {program} chapter scan --source <PATH|file:...|iso:...> [--mpls ID] [--for-split] [--json]\n\
           {program} chapter apply --mkv PATH --chapters <JSON_PATH|-> [--mkvpropedit PATH] [--dry-run] [--json]\n\
           {program} {SPLIT_PLAN_USAGE} {SPLIT_OPTIONS}\n\
           {program} {SPLIT_CUT_USAGE} {SPLIT_OPTIONS}\n\
           {program} config validate --file <PATH|-> [--json]\n\
           {program} tools [--json]\n\
           {program} paths [--json]\n\
           {program} capabilities [--json]\n\
           {program} schema [--json]\n\
           {program} --help | --version\n\
         \n\
         自动化约定：\n\
         - `--flag value` 与 `--flag=value` 等价；\n\
         - `-` 表示从 stdin 读取 JSON，仅用于 `--chapters`、`--plan`、`--file`；\n\
         - `chapter scan` 直接读取 BDMV 目录、已挂载盘根（如 `G:\\`、`/media/...`），\
           并内置纯 Rust UDF 1.02–2.60（含 Blu-ray metadata partition）读取 `.iso` / `iso:`，\
           无需挂载。{CHAPTER_SCAN_PATH_HELP}\n\
         - `split --cut` 无需内嵌章节。两种拆分模式均默认保留 TrueHD 起音，使用 `--no-truehd-preroll` 关闭，`--truehd-preroll` 开启。{TRUE_HD_PREROLL_HELP}\n\
         - 变更类命令的 `--dry-run` 只校验并显示计划，不执行命令或写入目标文件。\n\
           `rip/export --dry-run` 缺少 MakeMKV 时显示 `<makemkvcon>` 并警告，实际执行返回退出码 4。\n\
         - `--json` 时 stdout 始终是一个 JSON 文档：成功含 `\"ok\": true`，失败为\n\
           `{{\"ok\":false,\"schema_version\":1,\"command\":\"...\",\"error\":{{\"code\":\"...\",\"message\":\"...\",\"exit_code\":N,\"hint\":\"...\"}}}}`；\n\
           简洁的人类错误始终写入 stderr；\n\
         - 退出码：0 成功 / 2 用法或配置无效 / 3 来源错误 / 4 外部工具缺失 /\n\
           5 操作失败 / 6 导出失败 / 7 backup 不支持 iso:/file: 来源；\n\
         - `{program} schema --json` 输出完整机器契约（commands/flags/examples/input_schemas）；\n\
         - 对已解密 BDMV（无 AACS/、无 discatt.dat）的 rip/export 会在启动 MakeMKV 前拒绝；\n\
         - 不提供 GUI 专属功能（播放器、菜单截图、UAC、CD 校准向导）。\n"
    )
}

fn top_help(program: &str) -> String {
    help_text(program)
}

// ---------------------------------------------------------------------------
// probe
// ---------------------------------------------------------------------------

const PROBE_USAGE: &str = "用法：probe --source <iso:...|file:...> [--human] [--sha256] [--json]";

fn command_probe(args: &[String], _context: &CliContext) -> CliOutcome {
    let parsed = match parse_options(
        args,
        &["source"],
        &["human", "sha256", "json", "help"],
        PROBE_USAGE,
    ) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{PROBE_USAGE}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, PROBE_USAGE) {
        return outcome;
    }
    let source = match parsed.require("source", PROBE_USAGE) {
        Ok(source) => source,
        Err(outcome) => return outcome,
    };
    let spec = match file_source::parse_source(source) {
        Ok(spec) => spec,
        Err(error) => {
            return CliOutcome::fail(error.exit_code(), format!("[{0}] {1}", error.code(), error))
        }
    };
    let probe = match probe_source(&spec) {
        Ok(probe) => probe,
        Err(error) => return CliOutcome::fail(error.exit_code(), error.to_string()),
    };
    let sha256 = if parsed.flag("sha256") {
        if spec.kind != SourceKind::Iso {
            return CliOutcome::fail(
                EXIT_USAGE,
                "[PROBE_SHA256_UNSUPPORTED] --sha256 只支持 iso: 文件来源（目录来源没有稳定的文件哈希）",
            );
        }
        match sha256_file(&spec.path) {
            Ok(digest) => Some(digest),
            Err(error) => return CliOutcome::fail(EXIT_SOURCE, error),
        }
    } else {
        None
    };

    let assessment = bd_source::inspect_bd_source(&spec.path);

    if parsed.flag("json") {
        let mut value: Value = match serde_json::from_str(&file_source::probe_json(&probe)) {
            Ok(value) => value,
            Err(error) => {
                return CliOutcome::fail(
                    EXIT_OPERATION_FAILED,
                    format!("[PROBE_JSON_FAILED] 探针 JSON 序列化失败：{error}"),
                )
            }
        };
        if let Some(sha256) = sha256.as_ref() {
            value["sha256"] = Value::String(sha256.clone());
        }
        value["bdSourceWarning"] = match assessment.warning.as_ref() {
            Some(warning) => Value::String(warning.clone()),
            None => Value::Null,
        };
        return CliOutcome::ok(pretty_json(&value));
    }

    let mut text = String::new();
    text.push_str(&format!("来源：{}\n", spec.makemkv_source));
    text.push_str(&format!(
        "类型：{}（{}）\n",
        probe.structure.id(),
        probe.structure.label()
    ));
    if probe.size_bytes > 0 {
        text.push_str(&format!(
            "大小：{} 字节（{}）\n",
            probe.size_bytes,
            human_bytes(probe.size_bytes)
        ));
    }
    text.push_str(&format!(
        "BD 来源：{}；MakeMKV 可读：{}\n",
        assessment.kind.as_str(),
        if assessment.makemkv_readable {
            "是"
        } else {
            "否"
        }
    ));
    if let Some(iso) = probe.iso.as_ref() {
        text.push_str(&format!(
            "ISO9660：{}；UDF：[{}]；卷标：{}\n",
            if iso.has_iso9660 { "是" } else { "否" },
            iso.udf_descriptors.join(", "),
            iso.volume_id.as_deref().unwrap_or("（无）")
        ));
        if !iso.root_entries.is_empty() {
            text.push_str(&format!("根目录：{}\n", iso.root_entries.join(", ")));
        }
    }
    if let Some(bdmv) = probe.bdmv.as_ref() {
        text.push_str(&format!(
            "BDMV：playlists={} streams={}（{}）index={} movieObject={} AACS={} BDSVM={}\n",
            bdmv.playlist_count,
            bdmv.stream_count,
            human_bytes(bdmv.stream_bytes),
            bdmv.has_index,
            bdmv.has_movie_object,
            probe.encryption.has_aacs_dir,
            probe.encryption.has_bdplus_dir
        ));
    }
    if let Some(dvd) = probe.dvd.as_ref() {
        text.push_str(&format!(
            "VIDEO_TS：IFO={} VOB={}（{}）标题集={}\n",
            dvd.ifo_count,
            dvd.vob_count,
            human_bytes(dvd.vob_bytes),
            dvd.title_set_count
        ));
    }
    if let Some(ps3) = probe.ps3.as_ref() {
        text.push_str(&format!(
            "PS3_GAME：PARAM.SFO={} EBOOT.BIN={} USRDIR={}\n",
            ps3.has_param_sfo, ps3.has_eboot, ps3.has_usrdir
        ));
    }
    if let Some(sha256) = sha256.as_ref() {
        text.push_str(&format!("SHA256：{sha256}\n"));
    }
    if let Some(warning) = assessment.warning.as_ref() {
        text.push_str(&format!("警告：{warning}\n"));
    }
    if !probe.warnings.is_empty() {
        text.push_str("提示：\n");
        for warning in &probe.warnings {
            text.push_str(&format!("  - {warning}\n"));
        }
    }
    CliOutcome::ok(text)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|error| {
        format!(
            "[PROBE_SHA256_FAILED] 无法读取 {} 计算 SHA256：{error}",
            path.display()
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            format!(
                "[PROBE_SHA256_FAILED] 读取 {} 计算 SHA256 失败：{error}",
                path.display()
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("TiB", 1024 * 1024 * 1024 * 1024),
        ("GiB", 1024 * 1024 * 1024),
        ("MiB", 1024 * 1024),
        ("KiB", 1024),
    ];
    for (unit, scale) in UNITS {
        if bytes >= scale {
            return format!("{:.2} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

// ---------------------------------------------------------------------------
// rip / export
// ---------------------------------------------------------------------------

const RIP_USAGE: &str = "用法：rip|export --source <iso:...|file:...> --output DIR \
[--mode mkv|backup] [--title all|ID] [--cache-mb N] [--minlength S] [--makemkv PATH] \
[--dry-run] [--json]";
const RIP_DRY_RUN_HELP: &str =
    "只校验并显示计划，不启动工具或创建输出。未找到 MakeMKV 时显示 <makemkvcon> 并警告。";

/// BD+ + `--minlength=0` 崩溃后的安全重试值（MakeMKV 2.0.0 已知问题）。
const BDPLUS_FALLBACK_MINLENGTH: u32 = 10;

/// 崩溃退出码：Windows `0xC0000005`（STATUS_ACCESS_VIOLATION，有符号 i32）、
/// Unix SIGSEGV 的 `139`（shell 口径）与 `-11`（信号号口径）。
const BDPLUS_CRASH_EXIT_CODES: [i32; 3] = [-1_073_741_819, 139, -11];

/// BD+ 崩溃日志标记（大小写不敏感）。
const BDPLUS_CRASH_MARKERS: [&str; 5] = [
    "BD+",
    "3103",
    "BDSVM",
    "0XC0000005",
    "STATUS_ACCESS_VIOLATION",
];

/// `makemkvcon` 执行抽象：生产实现直接调用共享执行层；单测注入脚本化 runner，
/// 不真正启动 MakeMKV。
trait ExportCommandRunner {
    fn run(&self, plan: &ExportPlan) -> Result<ExportRunOutcome, file_source::ExportPlanError>;
}

/// 生产 runner：真实执行 `makemkvcon` 并捕获 stdout/stderr。
struct SystemExportRunner;

impl ExportCommandRunner for SystemExportRunner {
    fn run(&self, plan: &ExportPlan) -> Result<ExportRunOutcome, file_source::ExportPlanError> {
        execute_export_captured(plan)
    }
}

/// 一次 rip/export 的真实执行结果（含 BD+ 回退诊断）。
struct ExportExecution {
    /// 实际执行的计划（触发回退时是 `--minlength=10` 的副本）。
    plan: ExportPlan,
    outcome: ExportRunOutcome,
    /// 首次执行命中 BD+ 崩溃签名并触发了自动重试。
    bdplus_fallback: bool,
    /// 首次执行的退出码（未触发回退时为 `None`）。
    first_exit_code: Option<i32>,
}

/// 判断一次 `makemkvcon` 失败是否像 BD+ 解码崩溃。
///
/// 只有非 0 退出才可能回退：成功输出里出现 `BD+` 文本是正常信息，不应重试。
fn is_bdplus_crash(outcome: &ExportRunOutcome) -> bool {
    if outcome.exit_code == 0 {
        return false;
    }
    if BDPLUS_CRASH_EXIT_CODES.contains(&outcome.exit_code) {
        return true;
    }
    let evidence = format!("{}\n{}", outcome.stdout, outcome.stderr).to_ascii_uppercase();
    BDPLUS_CRASH_MARKERS
        .iter()
        .any(|marker| evidence.contains(marker))
}

/// 复制计划并改写 `--minlength=<seconds>` 参数（不动其它参数顺序）。
fn plan_with_minlength(plan: &ExportPlan, seconds: u32) -> ExportPlan {
    let mut retry = plan.clone();
    retry.minlength_seconds = seconds;
    for arg in &mut retry.args {
        if arg.starts_with("--minlength=") {
            *arg = format!("--minlength={seconds}");
        }
    }
    retry
}

/// 执行 `makemkvcon`；`--minlength=0` 且命中 BD+ 崩溃签名时自动重试一次 `--minlength=10`。
///
/// 重试只发生一次；第二次（重试）的结果无论成功/失败都作为最终结果返回，并通过
/// [`ExportExecution::bdplus_fallback`] 在 JSON 中记录明确 warning。
fn execute_export_with_bdplus_fallback(
    plan: &ExportPlan,
    runner: &dyn ExportCommandRunner,
) -> Result<ExportExecution, file_source::ExportPlanError> {
    let first = runner.run(plan)?;
    if plan.minlength_seconds == 0 && is_bdplus_crash(&first) {
        let retry_plan = plan_with_minlength(plan, BDPLUS_FALLBACK_MINLENGTH);
        let outcome = runner.run(&retry_plan)?;
        return Ok(ExportExecution {
            plan: retry_plan,
            outcome,
            bdplus_fallback: true,
            first_exit_code: Some(first.exit_code),
        });
    }
    Ok(ExportExecution {
        plan: plan.clone(),
        outcome: first,
        bdplus_fallback: false,
        first_exit_code: None,
    })
}

fn resolve_export_tool(
    explicit: Option<&str>,
    env: &ToolEnv,
) -> Result<Option<tools::ToolLocation>, CliOutcome> {
    let tool = Tool::MakeMkvCon;
    let configured = match explicit {
        Some(raw) => Some((PathBuf::from(raw.trim()), "--makemkv")),
        None => env
            .overrides
            .get(tool.id())
            .map(|path| (path.clone(), tool.env_override())),
    };
    let Some((path, setting)) = configured else {
        return Ok(tools::find_tool(tool, env));
    };
    if !tools::is_executable(&path) {
        return Err(CliOutcome::fail(
            EXIT_TOOL_MISSING,
            format!(
                "[MAKEMKV_MISSING] {setting} 指定的路径不是可执行文件：{}",
                path.display()
            ),
        ));
    }
    Ok(Some(tools::ToolLocation {
        tool,
        path,
        source: tools::ToolSource::EnvOverride,
        version_dir: None,
    }))
}

fn command_rip(
    args: &[String],
    context: &CliContext,
    export_runner: &dyn ExportCommandRunner,
) -> CliOutcome {
    let parsed = match parse_options(
        args,
        &[
            "source",
            "output",
            "mode",
            "title",
            "cache-mb",
            "minlength",
            "makemkv",
        ],
        &["dry-run", "json", "help"],
        RIP_USAGE,
    ) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{RIP_USAGE}\n{RIP_DRY_RUN_HELP}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, RIP_USAGE) {
        return outcome;
    }
    let source = match parsed.require("source", RIP_USAGE) {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let output = match parsed.require("output", RIP_USAGE) {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let mode = match parsed.value("mode") {
        Some(raw) => match ExportMode::parse(raw) {
            Some(mode) => mode,
            None => {
                return CliOutcome::fail(
                    EXIT_USAGE,
                    format!("用法错误：--mode 只支持 mkv|backup（收到 `{raw}`）"),
                )
            }
        },
        None => ExportMode::Mkv,
    };
    let title = parsed.value("title").unwrap_or("all");
    let cache_mb = match parse_u32_option(parsed.value("cache-mb"), "cache-mb") {
        Ok(value) => value,
        Err(message) => return CliOutcome::fail(EXIT_USAGE, message),
    };
    let minlength = match parse_u32_option(parsed.value("minlength"), "minlength") {
        Ok(value) => value,
        Err(message) => return CliOutcome::fail(EXIT_USAGE, message),
    };

    let spec = match file_source::parse_source(source) {
        Ok(spec) => spec,
        Err(error) => return CliOutcome::fail(error.exit_code(), error.to_string()),
    };
    // Pre-flight: reject decrypted BDMV before MakeMKV can crash.
    if let Err(error) = bd_source::check_makemkv_readability(&spec.path) {
        return CliOutcome::fail(EXIT_SOURCE, error);
    }
    let probe = match probe_source(&spec) {
        Ok(probe) => probe,
        Err(error) => return CliOutcome::fail(error.exit_code(), error.to_string()),
    };

    let tool_location = match resolve_export_tool(parsed.value("makemkv"), &context.tool_env) {
        Ok(location) => location,
        Err(outcome) => return outcome,
    };
    let dry_run = parsed.flag("dry-run");
    let planner = if dry_run {
        plan_export_preview
    } else {
        plan_export
    };
    let plan = match planner(
        &probe,
        mode,
        Path::new(output.trim()),
        title,
        cache_mb,
        minlength,
        tool_location.as_ref(),
    ) {
        Ok(plan) => plan,
        Err(error) => return CliOutcome::fail(error.exit_code(), error.to_string()),
    };

    if dry_run {
        if parsed.flag("json") {
            let mut value = file_source::plan_value(&plan);
            value["dryRun"] = Value::Bool(true);
            return CliOutcome::ok(pretty_json(&value));
        }
        let mut text = format!(
            "计划（dry-run，不执行）：{}\n来源：{}\n输出目录：{}\n\
             模式：{}；标题：{}；cache={} MB；minlength={} s\n",
            plan.commandline(),
            plan.source,
            plan.output_dir.display(),
            plan.mode.id(),
            plan.title,
            plan.cache_mb,
            plan.minlength_seconds
        );
        for note in &plan.notes {
            text.push_str(&format!("提示：{note}\n"));
        }
        for warning in plan.warnings() {
            text.push_str(&format!("警告：{warning}\n"));
        }
        return CliOutcome::ok(text);
    }

    let execution = match execute_export_with_bdplus_fallback(&plan, export_runner) {
        Ok(execution) => execution,
        Err(error) => return CliOutcome::fail(error.exit_code(), error.to_string()),
    };
    let ExportExecution {
        plan: executed_plan,
        outcome: run,
        bdplus_fallback,
        first_exit_code,
    } = execution;
    let exit_code = if run.exit_code == 0 {
        EXIT_OK
    } else {
        EXIT_EXPORT_FAILED
    };
    let mut warnings: Vec<String> = Vec::new();
    if bdplus_fallback {
        warnings.push(format!(
            "[MAKEMKV_BDPLUS_FALLBACK] `--minlength=0` 触发 MakeMKV BD+ 崩溃（首次退出码 {}）；\
             已自动改用 `--minlength={BDPLUS_FALLBACK_MINLENGTH}` 重试{}",
            first_exit_code.unwrap_or_default(),
            if run.exit_code == 0 {
                "并成功"
            } else {
                "，但仍失败"
            }
        ));
    }

    if parsed.flag("json") {
        let value = json!({
            "dryRun": false,
            "plan": file_source::plan_value(&executed_plan),
            "exitCode": run.exit_code,
            "stdout": run.stdout,
            "stderr": run.stderr,
            "outputCreated": run.output_created,
            "bdplusFallback": bdplus_fallback,
            "warnings": warnings,
        });
        let mut outcome = CliOutcome::ok(pretty_json(&value));
        if exit_code != EXIT_OK {
            outcome.exit_code = exit_code;
            outcome.stderr = format!(
                "[MAKEMKV_FAILED] makemkvcon 退出码 {}；目标输出：{}\n",
                run.exit_code,
                executed_plan.output_dir.display()
            );
            for warning in &warnings {
                outcome.stderr.push_str(warning);
                outcome.stderr.push('\n');
            }
        }
        return outcome;
    }

    let mut outcome = CliOutcome::ok(run.stdout);
    outcome.stderr = run.stderr;
    for warning in &warnings {
        outcome.stderr.push_str(warning);
        outcome.stderr.push('\n');
    }
    if exit_code != EXIT_OK {
        outcome.exit_code = exit_code;
        outcome.stderr.push_str(&format!(
            "[MAKEMKV_FAILED] makemkvcon 退出码 {}；目标输出：{}\n",
            run.exit_code,
            executed_plan.output_dir.display()
        ));
    }
    outcome
}

fn parse_u32_option(value: Option<&str>, flag: &str) -> Result<Option<u32>, String> {
    match value {
        None => Ok(None),
        Some(raw) => raw
            .trim()
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("用法错误：--{flag} 必须是非负整数（收到 `{raw}`）")),
    }
}

// ---------------------------------------------------------------------------
// chapter
// ---------------------------------------------------------------------------

fn command_chapter(args: &[String], context: &CliContext, stdin: Option<&str>) -> CliOutcome {
    let Some(subcommand) = args.first() else {
        return CliOutcome::fail(
            EXIT_USAGE,
            "用法错误：chapter 需要子命令 scan|apply。\n用法：chapter scan --source ... | chapter apply --mkv ... --chapters ...",
        );
    };
    match subcommand.as_str() {
        "scan" => chapter_scan(&args[1..], |source, mpls, _| scan_chapters(source, mpls), ""),
        "apply" => chapter_apply_command(&args[1..], context, stdin, |path, chapters, env| {
            chapter_apply::apply_chapters(path, chapters, env, &SystemCommandRunner)
        }),
        "--help" | "-h" | "help" => CliOutcome::ok(
            "用法：\n  chapter scan --source <PATH|file:...|iso:...> [--mpls ID] [--for-split] [--json]\n  \
             chapter apply --mkv PATH --chapters <JSON_PATH|-> [--mkvpropedit PATH] [--dry-run] [--json]\n",
        ),
        other => CliOutcome::fail(
            EXIT_USAGE,
            format!("用法错误：未知 chapter 子命令 `{other}`（只支持 scan|apply）"),
        ),
    }
}

const CHAPTER_SCAN_USAGE: &str =
    "用法：chapter scan --source <PATH|file:...|iso:...> [--mpls ID] [--for-split] [--json]";
const CHAPTER_SPLIT_HELP: &str =
    "拆分前读取 MKV 时长和轨道信息，允许没有内嵌章节的文件。已有章节仍会校验。";
const CHAPTER_SCAN_PATH_HELP: &str =
    "CLI 支持绝对路径及相对当前工作目录的路径，含 file:/iso: 前缀。WebUI 的 chapter_scan 要求 NAS 主机绝对路径。";

fn validate_chapter_scan_source(source: &str) -> Result<(), String> {
    if let Some((prefix, path)) = source.trim().split_once(':') {
        if path.trim().is_empty()
            && (prefix.eq_ignore_ascii_case("file") || prefix.eq_ignore_ascii_case("iso"))
        {
            return Err(format!(
                "[CLI_INVALID_ARGUMENT] `{prefix}:` 前缀后必须提供路径。"
            ));
        }
    }
    Ok(())
}

pub fn scan_chapters(source: &str, mpls_id: Option<&str>) -> Result<ChapterScanDto, String> {
    validate_chapter_scan_source(source)?;
    let provider = udf_iso::iso_source_path(source)
        .map(|path| udf_iso::open_iso_playlist_provider(&path))
        .transpose()?;
    let provider_ref = provider
        .as_ref()
        .map(|provider| provider as &dyn IsoPlaylistProvider);
    mpls::scan_playlist_with_iso(source, mpls_id, provider_ref).map(scan_dto_from_result)
}

/// The full engine can supply an additional reader without duplicating CLI
/// argument parsing, output formatting, or the structured error envelope.
pub fn chapter_scan_with(
    args: &[String],
    program: &str,
    scan: impl FnOnce(&str, Option<&str>, bool) -> Result<ChapterScanDto, String>,
    extra_help: &str,
) -> CliOutcome {
    let json_mode = args
        .iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="));
    finalize_json(
        chapter_scan(args, scan, extra_help),
        json_mode,
        program,
        "chapter scan",
    )
}

fn chapter_scan(
    args: &[String],
    scan: impl FnOnce(&str, Option<&str>, bool) -> Result<ChapterScanDto, String>,
    extra_help: &str,
) -> CliOutcome {
    let parsed = match parse_options(
        args,
        &["source", "mpls"],
        &["json", "help", "for-split"],
        CHAPTER_SCAN_USAGE,
    ) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!(
            "{CHAPTER_SCAN_USAGE}\n\
             --source 接受 BDMV/PLAYLIST 目录、盘根（如 `G:\\`）或 ISO 镜像。\n\
             省略 --mpls 时自动选择最长标题。\n{CHAPTER_SCAN_PATH_HELP}\n{extra_help}\n--for-split {CHAPTER_SPLIT_HELP}"
        ));
    }
    if let Err(outcome) = no_positionals(&parsed, CHAPTER_SCAN_USAGE) {
        return outcome;
    }
    let source = match parsed.require("source", CHAPTER_SCAN_USAGE) {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let dto = match scan(source, parsed.value("mpls"), parsed.flag("for-split")) {
        Ok(dto) => dto,
        Err(error) if error.starts_with("[CLI_INVALID_ARGUMENT]") => {
            return CliOutcome::fail(EXIT_USAGE, format!("{error}\n{CHAPTER_SCAN_USAGE}"));
        }
        Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
    };
    if parsed.flag("json") {
        let value = match serde_json::to_value(crate::chapter::ChapterScanResponse::from(dto)) {
            Ok(value) => value,
            Err(error) => {
                return CliOutcome::fail(
                    EXIT_OPERATION_FAILED,
                    format!("[CHAPTER_JSON_FAILED] 章节扫描 JSON 序列化失败：{error}"),
                )
            }
        };
        return CliOutcome::ok(pretty_json(&value));
    }
    let mut text = String::new();
    text.push_str(&format!("来源：{}\n", dto.source));
    if dto.timestamp_source == "mkv" {
        text.push_str(&format!(
            "MKV · {} · {} 章\n",
            human_ns(dto.total_duration_ns),
            dto.chapters.len()
        ));
        if parsed.flag("for-split") {
            if let (Some(flac), Some(subtitles)) = (&dto.flac_track_ids, &dto.subtitle_track_ids) {
                text.push_str(&format!(
                    "轨道 ID（从 0 开始） · TrueHD {:?} · FLAC {flac:?} · 字幕 {subtitles:?}\n",
                    dto.true_hd_track_ids
                ));
            } else {
                text.push_str("无法预读轨道表，导出时将重新检查。\n");
            }
            if dto.chapters.is_empty() {
                text.push_str(
                    "可用 split --mkv <MKV> --output-dir <DIR> --cut <时间> 指定切点。\n",
                );
            }
        }
        for (chapter, name) in dto.chapters.iter().zip(&dto.embedded_names) {
            text.push_str(&format!(
                "  {:02}. {}  {}\n",
                chapter.index + 1,
                human_ns(chapter.start_ns),
                name
            ));
        }
        for warning in &dto.warnings {
            text.push_str(&format!("  - {warning}\n"));
        }
        return CliOutcome::ok(text);
    }
    text.push_str(&format!("播放列表：{}\n", dto.playlist_path));
    text.push_str(&format!(
        "ID：{}；版本：{}；自动选择：{}；候选：{}\n",
        dto.playlist_id.as_deref().unwrap_or("（未知）"),
        dto.playlist_version,
        dto.auto_selected,
        dto.playlists_scanned
    ));
    text.push_str(&format!(
        "总时长：{} ns（{}）；PlayItem：{}；多段：{}；无缝：{}\n",
        dto.total_duration_ns,
        human_ns(dto.total_duration_ns),
        dto.playitem_count,
        dto.multi_segment,
        dto.seamless_connection
    ));
    text.push_str(&format!(
        "章节（{}）：时间来源 {}\n",
        dto.chapters.len(),
        dto.timestamp_source
    ));
    for chapter in &dto.chapters {
        text.push_str(&format!(
            "  {:02}. {}\n",
            chapter.index + 1,
            human_ns(chapter.start_ns)
        ));
    }
    if !dto.candidates.is_empty() {
        text.push_str("候选（按时长降序）：\n");
        for candidate in &dto.candidates {
            text.push_str(&format!(
                "  {} {} {} 章 {}\n",
                candidate.playlist_id,
                candidate.file_name,
                candidate.chapter_count,
                human_ns(candidate.total_duration_ns)
            ));
        }
    }
    if !dto.warnings.is_empty() {
        text.push_str("提示：\n");
        for warning in &dto.warnings {
            text.push_str(&format!("  - {warning}\n"));
        }
    }
    CliOutcome::ok(text)
}

const CHAPTER_APPLY_USAGE: &str =
    "用法：chapter apply --mkv PATH --chapters <JSON_PATH|-> [--mkvpropedit PATH] [--dry-run] [--json]";

type ChapterWriter = fn(
    &str,
    &[ChapterEntry],
    &MkvpropeditEnv,
) -> Result<chapter_apply::ChapterApplyOutcome, String>;

/// Allow the engine to track a successful in-place edit in its capture history.
/// Validation, parsing, dry runs and the CLI response stay in the core.
pub fn chapter_apply_with(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    write: ChapterWriter,
) -> CliOutcome {
    let json_mode = args
        .iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="));
    let outcome = chapter_apply_command(args, context, stdin, write);
    finalize_json(outcome, json_mode, &context.program_name, "chapter apply")
}

fn chapter_apply_command(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    write: ChapterWriter,
) -> CliOutcome {
    let parsed = match parse_options(
        args,
        &["mkv", "chapters", "mkvpropedit"],
        &["dry-run", "json", "help"],
        CHAPTER_APPLY_USAGE,
    ) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{CHAPTER_APPLY_USAGE}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, CHAPTER_APPLY_USAGE) {
        return outcome;
    }
    let mkv = match parsed.require("mkv", CHAPTER_APPLY_USAGE) {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let chapters_path = match parsed.require("chapters", CHAPTER_APPLY_USAGE) {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let chapters = match read_chapters_json(chapters_path, stdin) {
        Ok(chapters) => chapters,
        Err(error) => return CliOutcome::fail(EXIT_USAGE, error),
    };
    let mut env = MkvpropeditEnv::from_platform_paths(&context.paths, &context.env);
    if let Some(raw) = parsed.value("mkvpropedit") {
        env.override_path = Some(PathBuf::from(raw.trim()));
    }
    if env.override_path.is_none() && context.tool_env.windows_registry {
        env.registry_dirs = tools::windows_registry_install_dirs(Tool::MkvPropEdit);
    }
    if parsed.flag("dry-run") {
        return chapter_apply_dry_run(mkv, &chapters, &env, parsed.flag("json"));
    }
    let outcome = match write(mkv, &chapters, &env) {
        Ok(outcome) => outcome,
        Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
    };
    if parsed.flag("json") {
        let value = json!({
            "status": "applied",
            "executed": true,
            "mkvPath": outcome.mkv_path.display().to_string(),
            "toolPath": outcome.tool_path.display().to_string(),
            "toolSource": outcome.tool_source.as_str(),
            "chapter_count": outcome.chapters_written,
            "chaptersWritten": outcome.chapters_written,
            "xmlBytes": outcome.xml_bytes,
            "firstStartNs": outcome.first_start_ns,
            "lastStartNs": outcome.last_start_ns,
            "stdoutExcerpt": outcome.tool_stdout_excerpt,
            "message": format!("已写入 {} 个章节", outcome.chapters_written),
        });
        return CliOutcome::ok(pretty_json(&value));
    }
    CliOutcome::ok(format!(
        "已写入 {} 个章节：{}（工具：{}，来源：{}）\n",
        outcome.chapters_written,
        outcome.mkv_path.display(),
        outcome.tool_path.display(),
        outcome.tool_source.label()
    ))
}

/// Validate MKV + chapters + mkvpropedit, emit the XML plan, and never execute the tool.
fn chapter_apply_dry_run(
    mkv_raw: &str,
    chapters: &[ChapterEntry],
    env: &MkvpropeditEnv,
    json_mode: bool,
) -> CliOutcome {
    let mkv_path = match chapter_apply::validate_mkv_path(mkv_raw) {
        Ok(path) => path,
        Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
    };
    let normalized = match chapter_apply::validate_chapters_for_mkv(&mkv_path, chapters) {
        Ok(chapters) => chapters,
        Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
    };
    let xml = match chapter_apply::build_chapters_xml(&normalized) {
        Ok(xml) => xml,
        Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
    };
    let tool = match chapter_apply::resolve_mkvpropedit(env) {
        Ok(tool) => tool,
        Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
    };
    let xml_dir = env.cache_dir.clone().unwrap_or_else(std::env::temp_dir);
    let xml_template = xml_dir.join(format!("chapters-{}-<seq>.xml", std::process::id()));
    let argv = vec![
        mkv_path.display().to_string(),
        "--chapters".to_string(),
        xml_template.display().to_string(),
    ];
    let commandline = format!(
        "\"{}\" {}",
        tool.path.display(),
        argv.iter()
            .map(|argument| format!("\"{argument}\""))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let first_start_ns = normalized
        .first()
        .map(|chapter| chapter.start_ns)
        .unwrap_or(0);
    let last_start_ns = normalized
        .last()
        .map(|chapter| chapter.start_ns)
        .unwrap_or(0);

    if json_mode {
        let value = json!({
            "status": "dry_run",
            "dryRun": true,
            "executed": false,
            "mkvPath": mkv_path.display().to_string(),
            "toolPath": tool.path.display().to_string(),
            "toolSource": tool.source.as_str(),
            "chapter_count": normalized.len(),
            "xml": xml,
            "xmlBytes": xml.len(),
            "firstStartNs": first_start_ns,
            "lastStartNs": last_start_ns,
            "commandline": commandline,
            "argv": argv,
            "chaptersFile": xml_template.display().to_string(),
        });
        return CliOutcome::ok(pretty_json(&value));
    }
    let mut text = String::new();
    text.push_str("章节写入计划（dry-run，不执行、不修改 MKV）：\n");
    text.push_str(&format!("  MKV：{}\n", mkv_path.display()));
    text.push_str(&format!(
        "  工具：{}（来源：{}）\n",
        tool.path.display(),
        tool.source.label()
    ));
    text.push_str(&format!("  章节数：{}\n", normalized.len()));
    text.push_str(&format!("  命令：{commandline}\n"));
    text.push_str(&format!("  XML（{} 字节）：\n{xml}", xml.len()));
    CliOutcome::ok(text)
}

fn read_chapters_json(raw: &str, stdin: Option<&str>) -> Result<Vec<ChapterEntry>, String> {
    let text = read_json_input(raw, stdin, "章节 JSON", "CHAPTER_IO_FAILED")?;
    parse_chapters_json(&text)
}

fn parse_chapters_json(text: &str) -> Result<Vec<ChapterEntry>, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| format!("[CHAPTER_IO_FAILED] 章节 JSON 解析失败：{error}"))?;
    let array = if value.is_array() {
        value
    } else if let Some(chapters) = value.get("chapters") {
        chapters.clone()
    } else {
        return Err(
            "[CHAPTER_IO_FAILED] 章节 JSON 必须是数组或包含 `chapters` 数组的对象".to_string(),
        );
    };
    let inputs: Vec<crate::chapter::ChapterInputDto> = serde_json::from_value(array)
        .map_err(|error| format!("[CHAPTER_IO_FAILED] 章节条目格式非法：{error}"))?;
    Ok(inputs
        .into_iter()
        .map(|input| ChapterEntry {
            name: input.name,
            start_ns: input.start_ns,
        })
        .collect())
}

pub fn chapter_error_code(error: &str) -> i32 {
    if [
        "[MKVPROPEDIT_NOT_FOUND]",
        "[MKVMERGE_NOT_FOUND]",
        "[MKVEXTRACT_NOT_FOUND]",
        "[FLAC_NOT_FOUND]",
        "[MKVTOOLNIX_DAMAGED]",
    ]
    .iter()
    .any(|prefix| error.starts_with(prefix))
    {
        EXIT_TOOL_MISSING
    } else if error.starts_with("[CLI_INVALID_ARGUMENT]")
        || error.contains("[MPLS_SOURCE_INVALID]")
        || error.contains("[MPLS_PLAYLIST_ID_INVALID]")
        || error.contains("[MPLS_PLAYLIST_ID_MISMATCH]")
        || error.contains("[MKV_INPUT_INVALID]")
        || error.contains("[MKV_UNSUPPORTED]")
        || error.contains("[CHAPTER_NAME_INVALID]")
        || error.contains("[CHAPTER_TIME_INVALID]")
        || error.contains("[CHAPTERS_EMPTY]")
        || error.contains("[CHAPTER_TOO_MANY]")
        || error.contains("[MKV_SPLIT_INPUT_INVALID]")
        || error.contains("[MKV_SPLIT_NOOP]")
        || error.contains("[MKV_SPLIT_EXISTS]")
    {
        EXIT_USAGE
    } else if error.contains("[MPLS_SOURCE_NOT_FOUND]")
        || error.contains("[MPLS_SOURCE_UNSUPPORTED]")
        || error.contains("[MPLS_ISO_READ_FAILED]")
        || error.contains("[MPLS_IO_FAILED]")
        || error.contains("[MPLS_PLAYLIST_NOT_FOUND]")
        || error.contains("[MPLS_NO_PLAYLISTS]")
        || error.contains("[MPLS_TRUNCATED]")
        || error.contains("[MPLS_BAD_")
        || error.contains("[MKV_NOT_FOUND]")
    {
        EXIT_SOURCE
    } else {
        EXIT_OPERATION_FAILED
    }
}

fn human_ns(ns: u64) -> String {
    let total_seconds = ns / 1_000_000_000;
    let millis = (ns % 1_000_000_000) / 1_000_000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

// ---------------------------------------------------------------------------
// split
// ---------------------------------------------------------------------------

const SPLIT_PLAN_USAGE: &str = "split --plan <JSON_PATH|->";
const SPLIT_CUT_USAGE: &str =
    "split --mkv <MKV> --output-dir <DIR> --cut <HH:MM:SS[.fffffffff]|seconds> [--cut ...]";
const SPLIT_OPTIONS: &str =
    "[--truehd-preroll | --no-truehd-preroll] [--mkvmerge PATH] [--flac PATH] [--dry-run] [--json]";
const SPLIT_CUT_HELP: &str = "手动切点无需内嵌章节。时间用 HH:MM:SS 或秒数，均可带 1 至 9 位小数。切点须大于 0、严格递增、早于文件末尾且不超过 100 小时。";
const TRUE_HD_RETRY_HINT: &str =
    "加上 --no-truehd-preroll 可按原轨拆分，单独播放时可能听不到开头的声音。";
const TRUE_HD_PREROLL_HELP: &str = "从前一个主同步点补入 TrueHD 原始数据，标记为仅供解码预读。mpv 可直接打开 MKV，VLC 请打开随附的 .m3u8。忽略标记的播放器可能播出前段尾音。视频仍按关键帧切分，保留原有 Atmos 数据，不保证 Atmos 直通。";
const SPLIT_TIMING_HELP: &str =
    "预览列出请求的时间范围。视频按关键帧切分，实际切点和预读时长需在执行时确认。";

fn split_usage() -> String {
    format!("{SPLIT_PLAN_USAGE} {SPLIT_OPTIONS}\n{SPLIT_CUT_USAGE} {SPLIT_OPTIONS}")
}

type CheckSplitInstallation = fn(&Path, &[(PathBuf, split::MkvmergeSource)]) -> Result<(), String>;

/// Publish an output receipt only for a completed, non-preview split.
pub fn split_with(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    cancel: &AtomicBool,
    verify: CheckSplitInstallation,
    published: impl FnOnce(&split::MkvSplitResultDto),
) -> CliOutcome {
    let json_mode = args
        .iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="));
    let outcome = command_split(args, context, stdin, cancel, verify, published);
    finalize_json(outcome, json_mode, &context.program_name, "split")
}

fn command_split(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    cancel: &AtomicBool,
    verify: CheckSplitInstallation,
    published: impl FnOnce(&split::MkvSplitResultDto),
) -> CliOutcome {
    let usage = format!("用法：{}", split_usage());
    let parsed = match parse_options_with_repeats(
        args,
        &["plan", "mkv", "output-dir", "mkvmerge", "flac"],
        &["cut"],
        &[
            "truehd-preroll",
            "no-truehd-preroll",
            "dry-run",
            "json",
            "help",
        ],
        &usage,
    ) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        let help = format!(
            "{usage}\n\n\
             --plan 读取 JSON 文件或标准输入（-），不能与手动切点参数混用。\n\
             {SPLIT_CUT_HELP}最多指定 {} 个 --cut。\n\
             手动模式支持相对路径，从 0 连续切到文件末尾，依次生成 part-001.mkv、part-002.mkv 等，不覆盖已有文件。\n\
             保留 TrueHD 起音默认开启。直接拼回原始音频包时，请用 --no-truehd-preroll 或在计划中设置 \"trueHdPreroll\": false。\n\
             --truehd-preroll 开启，--no-truehd-preroll 关闭。两者互斥，优先于计划设置。{TRUE_HD_PREROLL_HELP}\n\
             --dry-run 只检查计划和工具，不执行或写盘。{SPLIT_TIMING_HELP}\n\
             示例：{} split --mkv movie.mkv --output-dir parts --cut 00:15:30.5 --cut 1800 --dry-run --json\n",
            split::MAX_SPLIT_SEGMENTS - 1,
            context.program_name,
        );
        return if parsed.flag("json") {
            CliOutcome::ok(pretty_json(
                &json!({"program": context.program_name, "help": help}),
            ))
        } else {
            CliOutcome::ok(help)
        };
    }
    if let Err(outcome) = no_positionals(&parsed, &usage) {
        return outcome;
    }
    let request = match split_input::request(&parsed, stdin, &usage) {
        Ok(request) => request,
        Err(outcome) => return outcome,
    };

    let mut env = MkvmergeEnv::from_platform_paths(&context.paths, &context.env);
    env.flac_path = if let Some(raw) = parsed.value("flac") {
        let file = PathBuf::from(raw.trim());
        if !file.is_absolute() || !tools::is_executable(&file) {
            return CliOutcome::fail(
                EXIT_TOOL_MISSING,
                "[FLAC_NOT_FOUND] --flac 必须指向可执行文件的绝对路径",
            );
        }
        Some(file)
    } else {
        tools::find_tool(Tool::Flac, &context.tool_env).map(|v| v.path)
    };
    if let Some(raw) = parsed.value("mkvmerge") {
        env.override_path = Some(PathBuf::from(raw.trim()));
    }
    if env.override_path.is_none() && context.tool_env.windows_registry {
        env.registry_dirs = tools::windows_registry_install_dirs(Tool::MkvMerge);
    }

    if parsed.flag("dry-run") {
        let manual = parsed.value("mkv").is_some();
        let plan = match split::validate_and_build_plan(&request) {
            Ok(plan) => plan,
            Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
        };
        // A dry-run validates the configured mkvmerge when one is available or explicitly
        // requested, but stays usable on machines where MKVToolNix is not installed yet.
        let tool = match split::resolve_mkvmerge(&env) {
            Ok(location) => Some(location),
            Err(error) => {
                if env.override_path.is_some() {
                    return CliOutcome::fail(EXIT_TOOL_MISSING, error);
                }
                None
            }
        };
        if let Some(location) = &tool {
            if let Err(error) = verify(&location.path, &env.deps_roots) {
                return CliOutcome::fail(chapter_error_code(&error), error);
            }
        }
        let split::SplitTracks {
            flac: audio,
            subtitles,
            true_hd,
        } = match split::SplitTracks::inspect(&plan.source_mkv) {
            Ok(ids) => ids,
            Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
        };
        let extract = tool
            .as_ref()
            .and_then(|location| split::mkvextract_for(&location.path));
        let mut required = vec!["mkvmerge"];
        let mut missing = Vec::new();
        if tool.is_none() {
            missing.push("mkvmerge")
        }
        if !audio.is_empty() {
            required.extend(["mkvextract", "flac"]);
            if extract.is_none() {
                missing.push("mkvextract")
            }
            if env.flac_path.is_none() {
                missing.push("flac")
            }
        }
        let media_plan = !audio.is_empty()
            || !subtitles.is_empty()
            || (plan.true_hd_preroll && !true_hd.is_empty());
        let staging_dir = plan
            .output_dir
            .join(format!(".blushift-split-{}-dry-run", std::process::id()));
        let staging_output = staging_dir.join("part.mkv");
        let parts_argument = format!("parts:{}", plan.parts_spec);
        let program = tool
            .as_ref()
            .map(|location| location.path.display().to_string())
            .unwrap_or_else(|| split::MKVMERGE_EXE.to_string());
        // Timeline inspection may change the split arguments or require several
        // passes. Do not build or advertise a one-shot command in that case.
        let argv = (!media_plan).then(|| {
            split::build_mkvmerge_split_argv(&staging_output, &parts_argument, &plan.source_mkv)
        });
        let commandline = argv.as_ref().map(|args| {
            format!(
                "{} {}",
                program,
                args.iter()
                    .map(|argument| format!("\"{argument}\""))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        });
        let expected_outputs: Vec<String> = plan
            .segments
            .iter()
            .map(|segment| segment.target_path.display().to_string())
            .collect();
        let mut warnings = Vec::new();
        if tool.is_none() {
            warnings.push(format!(
                "未找到 {}：dry-run 未校验工具；真实执行会以退出码 {EXIT_TOOL_MISSING} 失败，可用 --mkvmerge 指定路径",
                split::MKVMERGE_EXE
            ));
        }
        if !audio.is_empty() && extract.is_none() {
            warnings
                .push("缺少与 mkvmerge 同目录的 mkvextract，执行前请补齐 MKVToolNix。".to_string())
        }
        if !audio.is_empty() && env.flac_path.is_none() {
            warnings.push("请安装 flac 或传入 --flac PATH。".to_string())
        }
        if manual && plan.source_duration_ns.is_none() {
            warnings.push(
                "文件头未提供可用时长，预览无法确认最后一个切点是否早于文件末尾。".to_string(),
            );
        }
        if plan.true_hd_preroll && !true_hd.is_empty() {
            warnings.push(TRUE_HD_PREROLL_HELP.to_string());
        } else if parsed.flag("truehd-preroll") && true_hd.is_empty() {
            warnings.push("未检测到 TrueHD 音轨，无法应用 --truehd-preroll。".to_string());
        }
        if parsed.flag("json") {
            let segments: Vec<Value> = plan
                .segments
                .iter()
                .map(|segment| {
                    json!({
                        "file": segment.file_name,
                        "target": segment.target_path.display().to_string(),
                        "ranges": segment.ranges.iter().map(|range| json!({
                            "startNs": range.start_ns,
                            "endNs": range.end_ns,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect();
            let value = json!({
                "status": "dry_run",
                "dryRun": true,
                "executed": false,
                "sourceMkv": plan.source_mkv.display().to_string(),
                "outputDir": plan.output_dir.display().to_string(),
                "partsSpec": parts_argument,
                "segments": segments,
                "outputs": expected_outputs,
                "stagingDir": staging_dir.display().to_string(),
                "program": program,
                "toolPath": tool.as_ref().map(|location| location.path.display().to_string()),
                "toolSource": tool.as_ref().map(|location| location.source.as_str()),
                "toolResolved": tool.is_some(),
                "requiredTools":required,
                "missingTools":missing,
                "flacTrackIds":audio,
                "subtitleTrackIds":subtitles,
                "trueHdPreroll": plan.true_hd_preroll,
                "trueHdTrackIds": true_hd,
                "timingNote": SPLIT_TIMING_HELP,
                "mkvextractPath":extract,
                "flacPath":env.flac_path,
                "strategy": if media_plan {"inspectTimeline"} else {"remux"},
                "argv": argv,
                "commandline": commandline,
                "warnings": warnings,
            });
            return CliOutcome::ok(pretty_json(&value));
        }
        let mut text = String::new();
        text.push_str("分割计划（dry-run，不执行、不写盘）：\n");
        text.push_str(&format!("源：{}\n", plan.source_mkv.display()));
        text.push_str(&format!("输出目录：{}\n", plan.output_dir.display()));
        text.push_str(&format!("parts: {}\n", plan.parts_spec));
        if !true_hd.is_empty() {
            text.push_str(&format!(
                "保留 TrueHD 起音：{}，轨道 ID：{true_hd:?}\n",
                if plan.true_hd_preroll {
                    "开启"
                } else {
                    "关闭"
                }
            ));
        }
        text.push_str(&format!("{SPLIT_TIMING_HELP}\n"));
        match tool.as_ref() {
            Some(location) => text.push_str(&format!(
                "工具：{}（来源：{}）\n",
                location.path.display(),
                location.source.label()
            )),
            None => text.push_str(&format!("工具：未找到 {}\n", split::MKVMERGE_EXE)),
        }
        if let Some(commandline) = commandline {
            text.push_str(&format!("命令：{commandline}\n"));
        } else {
            text.push_str(&format!(
                "FLAC 音轨 {} 条，待检查字幕 {} 条。执行时将检查媒体时间轴。\n所需工具：{}\n",
                audio.len(),
                subtitles.len(),
                required.join(", ")
            ));
        }
        text.push_str("预期输出：\n");
        for segment in &plan.segments {
            text.push_str(&format!(
                "  {} → {}\n",
                segment.file_name,
                segment.target_path.display()
            ));
            if manual {
                let start = chapter_apply::format_chapter_time_ns(segment.start_ns());
                let end = segment
                    .end_ns()
                    .map(chapter_apply::format_chapter_time_ns)
                    .unwrap_or_else(|| "文件末尾".to_string());
                text.push_str(&format!("    请求范围 {start} 至 {end}\n"));
            }
        }
        for warning in &warnings {
            text.push_str(&format!("提示：{warning}\n"));
        }
        return CliOutcome::ok(text);
    }

    let mut progress = |_event: split::MkvSplitProgressDto| {};
    let result =
        match split::run_mkv_split_guarded(&request, &env, cancel, &mut progress, |_, tool| {
            verify(&tool.path, &env.deps_roots)
        }) {
            Ok(result) => {
                published(&result);
                result
            }
            Err(error)
                if !parsed.flag("json") && error.starts_with("[MKV_SPLIT_TRUEHD_FAILED]") =>
            {
                return CliOutcome::fail(
                    chapter_error_code(&error),
                    format!("{error}\n{TRUE_HD_RETRY_HINT}"),
                );
            }
            Err(error) => return CliOutcome::fail(chapter_error_code(&error), error),
        };
    if parsed.flag("json") {
        let mut value = match serde_json::to_value(&result) {
            Ok(value) => value,
            Err(error) => {
                return CliOutcome::fail(
                    EXIT_OPERATION_FAILED,
                    format!("[MKV_SPLIT_JSON_FAILED] 分割结果 JSON 序列化失败：{error}"),
                )
            }
        };
        if let Some(object) = value.as_object_mut() {
            object.insert("status".to_string(), json!("success"));
            object.insert("executed".to_string(), json!(true));
        }
        return CliOutcome::ok(pretty_json(&value));
    }
    CliOutcome::ok(human_split_result(&result, request.true_hd_preroll))
}

fn human_split_result(result: &split::MkvSplitResultDto, preroll_requested: bool) -> String {
    let mut text = result.message.clone();
    text.push('\n');
    if preroll_requested {
        let longest = result
            .outputs
            .iter()
            .filter_map(|output| output.true_hd_lead_ns)
            .max();
        if let Some(longest) = longest {
            if longest == 0 {
                text.push_str("各段 TrueHD 起点均无需预读，直接打开 MKV 即可。\n");
            } else {
                text.push_str("已保留 TrueHD 起音和原有 Atmos 数据，不保证 Atmos 直通。mpv 可直接打开 MKV。忽略预读标记的播放器可能播出前段尾音。\n");
            }
        }
    }
    if let Some(path) = &result.vlc_playlist_path {
        text.push_str(&format!("VLC 播放列表：{path}\n"));
    }
    if result.flac_track_count != 0 || result.subtitle_track_count != 0 {
        text.push_str(&format!(
            "无损重编码 FLAC 音轨 {} 条，调整跨段字幕 {} 条。\n",
            result.flac_track_count, result.subtitle_track_count
        ));
    }
    for output in &result.outputs {
        text.push_str(&format!(
            "  {}  {}  {}\n",
            output.file_name,
            human_bytes(output.size_bytes),
            output.path
        ));
        if let Some(ns) = output.true_hd_lead_ns.filter(|&n| n > 0) {
            text.push_str(&format!("    TrueHD 预读 {} ms", ns as f64 / 1_000_000.0));
            if let Some(start) = output.vlc_start_ns {
                text.push_str(&format!("，VLC 起播位置 {:.6} s", start as f64 / 1e9));
            }
            text.push('\n');
        }
    }
    for warning in &result.warnings {
        text.push_str(&format!("提示：{warning}\n"));
    }
    text
}

// ---------------------------------------------------------------------------
// tools / paths / capabilities
// ---------------------------------------------------------------------------

const TOOLS_USAGE: &str = "用法：tools [--json]";

fn command_tools(args: &[String], context: &CliContext) -> CliOutcome {
    let parsed = match parse_options(args, &[], &["json", "help"], TOOLS_USAGE) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{TOOLS_USAGE}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, TOOLS_USAGE) {
        return outcome;
    }
    let mut entries = Vec::new();
    for tool in Tool::all() {
        let found = tools::find_tool(*tool, &context.tool_env);
        if *tool == Tool::MkvMerge {
            let sibling = found.as_ref().and_then(|merge| {
                split::mkvextract_for(&merge.path).map(|path| tools::ToolLocation {
                    path,
                    ..merge.clone()
                })
            });
            entries.push(("mkvextract", "MKVToolNix (mkvextract)", sibling));
        }
        entries.push((tool.id(), tool.display_name(), found));
    }
    if parsed.flag("json") {
        let items: Vec<Value> = entries
            .iter()
            .map(|(id, display, found)| {
                json!({
                    "id": id,
                    "displayName": display,
                    "found": found.is_some(),
                    "path": found.as_ref().map(|location| location.path.display().to_string()),
                    "source": found.as_ref().map(|location| location.source.as_str()),
                    "versionDir": found.as_ref().and_then(|location| location.version_dir.clone()),
                })
            })
            .collect();
        let value = json!({
            "ok": true,
            "schema_version": crate::CORE_SCHEMA_VERSION,
            "command": "tools",
            "executesTools": false,
            "tools": items,
        });
        return CliOutcome::ok(pretty_json(&value));
    }
    let mut text = String::new();
    for (_, display, found) in entries {
        match found {
            Some(location) => text.push_str(&format!(
                "{}：{}（来源：{}）{}\n",
                display,
                location.path.display(),
                location.source.label(),
                location
                    .version_dir
                    .map(|version| format!("版本目录：{version}"))
                    .unwrap_or_default()
            )),
            None => text.push_str(&format!("{display}：未找到\n")),
        }
    }
    CliOutcome::ok(text)
}

const PATHS_USAGE: &str = "用法：paths [--json]";

fn command_paths(args: &[String], context: &CliContext) -> CliOutcome {
    let parsed = match parse_options(args, &[], &["json", "help"], PATHS_USAGE) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{PATHS_USAGE}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, PATHS_USAGE) {
        return outcome;
    }
    let paths = &context.paths;
    if parsed.flag("json") {
        let value = json!({
            "schemaVersion": crate::platform::PLATFORM_SCHEMA_VERSION,
            "os": paths.os.name(),
            "exeDir": paths.exe_dir.display().to_string(),
            "dataDir": paths.data_dir.as_ref().map(|path| path.display().to_string()),
            "configDir": paths.config_dir.as_ref().map(|path| path.display().to_string()),
            "stateDir": paths.state_dir.as_ref().map(|path| path.display().to_string()),
            "cacheDir": paths.cache_dir.as_ref().map(|path| path.display().to_string()),
            "runtimeDir": paths.runtime_dir.as_ref().map(|path| path.display().to_string()),
            "logsDir": paths.logs_dir.as_ref().map(|path| path.display().to_string()),
            "depsDir": paths.deps_dir().map(|path| path.display().to_string()),
            "portableDepsDir": paths.portable_deps_dir().display().to_string(),
            "capabilitySummary": crate::platform::capabilities::summary(paths.os),
        });
        return CliOutcome::ok(pretty_json(&value));
    }
    let mut text = String::new();
    text.push_str(&format!("OS：{}\n", paths.os.name()));
    text.push_str(&format!("可执行目录：{}\n", paths.exe_dir.display()));
    for (label, value) in [
        ("数据目录", paths.data_dir.as_ref()),
        ("配置目录", paths.config_dir.as_ref()),
        ("状态目录", paths.state_dir.as_ref()),
        ("缓存目录", paths.cache_dir.as_ref()),
        ("运行目录", paths.runtime_dir.as_ref()),
        ("日志目录", paths.logs_dir.as_ref()),
    ] {
        text.push_str(&format!(
            "{label}：{}\n",
            value
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "（未设置）".to_string())
        ));
    }
    text.push_str(&format!(
        "依赖目录：{}\n",
        paths.portable_deps_dir().display()
    ));
    CliOutcome::ok(text)
}

const CAPABILITIES_USAGE: &str = "用法：capabilities [--json]";

fn command_capabilities(args: &[String], _context: &CliContext) -> CliOutcome {
    let parsed = match parse_options(args, &[], &["json", "help"], CAPABILITIES_USAGE) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{CAPABILITIES_USAGE}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, CAPABILITIES_USAGE) {
        return outcome;
    }
    let snapshot = capability::snapshot_for_host(HostKind::Cli);
    if parsed.flag("json") {
        let value = match serde_json::to_value(&snapshot) {
            Ok(value) => value,
            Err(error) => {
                return CliOutcome::fail(
                    EXIT_OPERATION_FAILED,
                    format!("[CAPABILITIES_JSON_FAILED] 能力矩阵 JSON 序列化失败：{error}"),
                )
            }
        };
        return CliOutcome::ok(pretty_json(&value));
    }
    let mut available = Vec::new();
    for (id, command) in &snapshot.commands {
        if command.available {
            available.push(id.as_str());
        }
    }
    let mut text = String::new();
    text.push_str(&format!("宿主：{}\n", snapshot.host));
    text.push_str(&format!(
        "可用命令（{}）：{}\n",
        available.len(),
        available.join(", ")
    ));
    text.push_str(&format!(
        "特性：playback={} menuCapture={} driveControl={} depsInstall={} nativeDialog={} \
         externalMediaHandoff={} titleThumbnails={} chapterTools={} mkvSplit={} mkvSplitFlac={} mkvSplitSubtitles={} mkvSplitTrueHdPreroll={} metadataScrape={}\n",
        snapshot.features.playback,
        snapshot.features.menu_capture,
        snapshot.features.drive_control,
        snapshot.features.deps_install,
        snapshot.features.native_dialog,
        snapshot.features.external_media_handoff,
        snapshot.features.title_thumbnails,
        snapshot.features.chapter_tools,
        snapshot.features.mkv_split,
        snapshot.features.mkv_split_flac,
        snapshot.features.mkv_split_subtitles,
        snapshot.features.mkv_split_true_hd_preroll,
        snapshot.features.metadata_scrape,
    ));
    CliOutcome::ok(text)
}

// ---------------------------------------------------------------------------
// config validate
// ---------------------------------------------------------------------------

const CONFIG_USAGE: &str = "用法：config validate --file <PATH|-> [--json]";

/// Input to the host's config validator after parsing `config validate` options.
pub enum ConfigInput<'a> {
    File(&'a Path),
    Stdin(&'a [u8]),
}

/// Read-only preview returned by a host's config validator.
pub struct ConfigValidation {
    pub normalized: Value,
    pub warnings: Vec<String>,
    /// An invalid configuration for which a normalized preview is still available.
    pub invalid_reason: Option<&'static str>,
}

/// Run `config` arguments (including the command name) with the host's settings parser.
pub fn run_config_with_validator(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    validate: impl FnOnce(ConfigInput<'_>) -> Result<ConfigValidation, String>,
) -> CliOutcome {
    let json_mode = args
        .iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="));
    let outcome = command_config(
        args.get(1..).unwrap_or_default(),
        context,
        stdin,
        |path| path,
        validate,
    );
    finalize_json(
        outcome,
        json_mode,
        &context.program_name,
        &command_label(args),
    )
}

fn command_config(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    normalize_file_arg: fn(&str) -> &str,
    validate: impl FnOnce(ConfigInput<'_>) -> Result<ConfigValidation, String>,
) -> CliOutcome {
    let Some(subcommand) = args.first() else {
        return CliOutcome::fail(
            EXIT_USAGE,
            format!("用法错误：config 需要子命令 validate。\n{CONFIG_USAGE}"),
        );
    };
    match subcommand.as_str() {
        "validate" => config_validate(&args[1..], context, stdin, normalize_file_arg, validate),
        "--help" | "-h" | "help" => CliOutcome::ok(format!("{CONFIG_USAGE}\n")),
        other => CliOutcome::fail(
            EXIT_USAGE,
            format!("用法错误：未知 config 子命令 `{other}`（只支持 validate）"),
        ),
    }
}

fn config_validate(
    args: &[String],
    context: &CliContext,
    stdin: Option<&str>,
    normalize_file_arg: fn(&str) -> &str,
    validate: impl FnOnce(ConfigInput<'_>) -> Result<ConfigValidation, String>,
) -> CliOutcome {
    let parsed = match parse_options(args, &["file"], &["json", "help"], CONFIG_USAGE) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{CONFIG_USAGE}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, CONFIG_USAGE) {
        return outcome;
    }
    let file = match parsed.require("file", CONFIG_USAGE) {
        Ok(value) => normalize_file_arg(value),
        Err(outcome) => return outcome,
    };
    let json_mode = parsed.flag("json");
    let (validation, source) = if file == "-" {
        let result = read_stdin_bytes(stdin)
            .map_err(|error| {
                format!(
                    "[{}] 读取 Headless 配置（标准输入）失败：{error}",
                    headless_codes::HEADLESS_CONFIG_IO
                )
            })
            .and_then(|bytes| validate(ConfigInput::Stdin(&bytes)));
        (result, "stdin")
    } else {
        (validate(ConfigInput::File(Path::new(file))), file)
    };
    let ConfigValidation {
        normalized: mut normalized_value,
        warnings,
        invalid_reason,
    } = match validation {
        Ok(report) => report,
        Err(error) => {
            let mut outcome = CliOutcome::fail(EXIT_USAGE, error);
            if json_mode {
                let mut value = structured_error_value(
                    &context.program_name,
                    "config validate",
                    EXIT_USAGE,
                    &outcome.stderr,
                );
                value["valid"] = json!(false);
                value["source"] = json!(source);
                outcome.stdout = pretty_json(&value);
            }
            return outcome;
        }
    };
    if let Some(webhook) = normalized_value.get_mut("webhookUrl") {
        if webhook.as_str().is_some_and(|url| !url.is_empty()) {
            *webhook = json!("<redacted>");
        }
    }

    let Some(message) = invalid_reason else {
        let value = json!({
            "ok": true,
            "schema_version": crate::CORE_SCHEMA_VERSION,
            "command": "config validate",
            "valid": true,
            "source": source,
            "warnings": warnings,
            "normalized": normalized_value,
        });
        if json_mode {
            return CliOutcome::ok(pretty_json(&value));
        }
        return CliOutcome::ok(config_validate_human(true, &warnings, &normalized_value));
    };

    let value = json!({
        "ok": false,
        "schema_version": crate::CORE_SCHEMA_VERSION,
        "command": "config validate",
        "valid": false,
        "source": source,
        "warnings": warnings,
        "normalized": normalized_value,
        "error": {
            "code": headless_codes::HEADLESS_CONFIG_INVALID,
            "message": message,
            "exit_code": EXIT_USAGE,
            "hint": format!("运行 `{} schema --json` 查看契约；修正 warnings 后重试", context.program_name),
        },
    });
    let mut outcome = CliOutcome::fail(
        EXIT_USAGE,
        format!("[{}] {message}", headless_codes::HEADLESS_CONFIG_INVALID),
    );
    if json_mode {
        outcome.stdout = pretty_json(&value);
    } else {
        outcome.stdout = config_validate_human(false, &warnings, &normalized_value);
    }
    outcome
}

fn validate_core_config(input: ConfigInput<'_>) -> Result<ConfigValidation, String> {
    let file_bytes;
    let bytes = match input {
        ConfigInput::Stdin(bytes) => bytes,
        ConfigInput::File(path) => {
            file_bytes = std::fs::read(path).map_err(|error| {
                format!(
                    "[{}] 无法读取 Headless 配置（{}）：{error}",
                    headless_codes::HEADLESS_CONFIG_IO,
                    path.display()
                )
            })?;
            file_bytes.as_slice()
        }
    };
    let raw: HeadlessSettings = serde_json::from_slice(bytes).map_err(|error| {
        let detail = if error.is_data() {
            "字段类型无效".to_string()
        } else {
            error.to_string()
        };
        format!(
            "[{}] 配置 JSON 解析失败：{detail}",
            headless_codes::HEADLESS_CONFIG_PARSE
        )
    })?;
    let mut normalized = raw.normalize();
    for warning in &mut normalized.warnings {
        if warning.starts_with("[HEADLESS_CONFIG_INVALID] webhookUrl") {
            *warning = "[HEADLESS_CONFIG_INVALID] webhookUrl 必须是包含主机名且无空白或控制字符的 http(s) URL".to_string();
        }
    }
    // Keep the standalone core validator's existing exit codes and legacy field support.
    let invalid_reason = normalized
        .warnings
        .iter()
        .any(|warning| is_fatal_config_warning(warning))
        .then_some("配置存在非法字段。outputDir 必须是绝对路径，webhookUrl 必须是 http(s) URL。");
    Ok(ConfigValidation {
        normalized: normalized_settings_json(&normalized),
        warnings: normalized.warnings,
        invalid_reason,
    })
}

fn is_fatal_config_warning(warning: &str) -> bool {
    warning.starts_with("[HEADLESS_CONFIG_INVALID]")
        && (warning.contains("outputDir=") || warning.contains("webhookUrl"))
}

fn config_validate_human(valid: bool, warnings: &[String], normalized: &Value) -> String {
    let mut text = String::new();
    text.push_str(if valid {
        "配置有效。\n"
    } else {
        "配置无效。\n"
    });
    text.push_str(&format!("warnings（{}）：\n", warnings.len()));
    if warnings.is_empty() {
        text.push_str("  （无）\n");
    } else {
        for warning in warnings {
            text.push_str(&format!("  - {warning}\n"));
        }
    }
    text.push_str("只读规范化预览（Webhook URL 已遮蔽）\n");
    text.push_str(&pretty_json(normalized));
    text
}

/// Canonical V2 view after normalization/migration (legacy fields are dropped).
fn normalized_settings_json(normalized: &NormalizedSettings) -> Value {
    let mut raw = normalized.raw.clone();
    raw.enabled = normalized.enabled;
    raw.output_dir = normalized
        .output_dir
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    raw.max_concurrent = normalized.max_concurrent;
    raw.start_delay_seconds = (normalized.start_delay_ms / 1_000) as u32;
    raw.poll_interval_ms = normalized.poll_interval_ms;
    raw.min_length_seconds = normalized.min_length_seconds;
    raw.cache_mb = normalized.cache_mb;
    raw.min_free_space_gb = normalized.min_free_space_gb;
    raw.cd_offset = normalized.cd_offset;
    raw.mode = normalized.mode.as_str().to_string();
    raw.mkv_scope = normalized.mkv_scope.as_str().to_string();
    raw.cd_audio_mode = normalized.cd_audio_mode.as_str().to_string();
    raw.allowed_disc_kinds = normalized
        .allowed_disc_kinds
        .iter()
        .map(|token| token.as_str().to_string())
        .collect();
    raw.video_enabled = Some(normalized.video_enabled);
    raw.cd_enabled = Some(normalized.cd_enabled);
    raw.eject_on_failure = Some(normalized.eject_on_failure);
    raw.webhook_url = normalized.webhook_url.clone().unwrap_or_default();
    raw.auto_start_on_insert = None;
    raw.auto_rip_cd = None;
    raw.failure_eject = None;
    raw.dry_run = None;
    serde_json::to_value(&raw).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// schema
// ---------------------------------------------------------------------------

const SCHEMA_USAGE: &str = "用法：schema [--json]";

fn command_schema(args: &[String], context: &CliContext) -> CliOutcome {
    let parsed = match parse_options(args, &[], &["json", "help"], SCHEMA_USAGE) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if parsed.flag("help") {
        return CliOutcome::ok(format!("{SCHEMA_USAGE}\n"));
    }
    if let Err(outcome) = no_positionals(&parsed, SCHEMA_USAGE) {
        return outcome;
    }
    CliOutcome::ok(pretty_json(&schema_document(&context.program_name)))
}

/// Describe one flag in a CLI discovery document.
pub fn schema_flag(name: &str, required: bool, value_type: &str, description: &str) -> Value {
    json!({
        "name": name,
        "required": required,
        "value_type": value_type,
        "description": description,
    })
}

/// Describe one invocable command in a CLI discovery document.
#[allow(clippy::too_many_arguments)]
pub fn schema_command_entry(
    name: &str,
    usage: &str,
    description: &str,
    mutating: bool,
    supports_dry_run: bool,
    supports_stdin: bool,
    flags: Vec<Value>,
    examples: Vec<String>,
) -> Value {
    json!({
        "name": name,
        "usage": usage,
        "description": description,
        "mutating": mutating,
        "supports_dry_run": supports_dry_run,
        "supports_stdin": supports_stdin,
        "flags": flags,
        "examples": examples,
    })
}

fn chapter_apply_input_schema() -> Value {
    json!({
        "description": "chapter apply --chapters 的文件/stdin JSON；也接受 { \"chapters\": [...] }。",
        "type": "array",
        "maxItems": crate::chapter::MAX_CHAPTERS,
        "items": {
            "type": "object",
            "required": ["name", "startNs"],
            "additionalProperties": false,
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": crate::chapter::MAX_CHAPTER_NAME_CHARS,
                    "description": "章节名称；首尾空白会被去除，禁止控制字符",
                },
                "startNs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": chapter_apply::MAX_CHAPTER_START_NS,
                    "description": "章节起点（纳秒，从播放列表起点算；必须严格递增）",
                },
            },
        },
        "example": [
            {"name": "Opening", "startNs": 0},
            {"name": "Part 2", "startNs": 60_000_000_000u64},
        ],
    })
}

fn split_plan_input_schema() -> Value {
    json!({
        "description": "split --plan 的文件/stdin JSON（MkvSplitRequestDto，camelCase）。",
        "type": "object",
        "required": ["sourceMkv", "outputDir", "segments"],
        "additionalProperties": false,
        "properties": {
            "sourceMkv": {
                "type": "string",
                "description": "源 .mkv 绝对路径（必须存在且非空）",
            },
            "outputDir": {
                "type": "string",
                "description": "输出目录绝对路径；dry-run 不创建，真实执行时创建",
            },
            "segments": {
                "type": "array",
                "minItems": 1,
                "maxItems": split::MAX_SPLIT_SEGMENTS,
                "items": {
                    "type": "object",
                    "required": ["fileName", "ranges"],
                    "additionalProperties": false,
                    "properties": {
                        "fileName": {
                            "type": "string",
                            "pattern": "(?i)\\.mkv$",
                            "description": "输出文件名（不能含路径分隔符或 Windows 非法字符）",
                        },
                        "ranges": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": split::MAX_SPLIT_RANGES_PER_SEGMENT,
                            "items": {
                                "type": "object",
                                "required": ["startNs"],
                                "additionalProperties": false,
                                "properties": {
                                    "startNs": {
                                        "type": "integer",
                                        "minimum": 0,
                                        "description": "范围起点（纳秒）",
                                    },
                                    "endNs": {
                                        "type": ["integer", "null"],
                                        "minimum": 1,
                                        "description": "范围终点（纳秒）；null/省略 = 到文件结尾，且必须是最后一个范围",
                                    },
                                },
                            },
                        },
                    },
                },
            },
            "totalDurationNs": {
                "type": ["integer", "null"],
                "minimum": 0,
                "description": "可选播放列表时长，仅用于诊断。范围校验使用源 MKV 文件头提供的时长。",
            },
            "overwrite": {
                "type": "boolean",
                "default": false,
                "description": "false 时目标已存在会以 MKV_SPLIT_EXISTS 失败",
            },
            "trueHdPreroll": {
                "type": "boolean",
                "default": split::default_true_hd_preroll(),
                "description": TRUE_HD_PREROLL_HELP,
            },
        },
        "example": {
            "sourceMkv": "/media/source.mkv",
            "outputDir": "/media/out",
            "segments": [
                {
                    "fileName": "E01.mkv",
                    "ranges": [{"startNs": 0, "endNs": 60_000_000_000u64}],
                },
                {
                    "fileName": "E02.mkv",
                    "ranges": [{"startNs": 60_000_000_000u64, "endNs": 120_000_000_000u64}],
                },
            ],
            "overwrite": false,
            "trueHdPreroll": split::default_true_hd_preroll(),
        },
    })
}

/// Build the standalone core contract for a front end to extend.
pub fn schema_document(program: &str) -> Value {
    let example = |command: &str| format!("{program} {command}");
    let json_flag = || {
        schema_flag(
            "--json",
            false,
            "boolean",
            "stdout 输出单个 JSON 文档；成功含 ok=true，失败为结构化错误 envelope",
        )
    };
    let help_flag = || schema_flag("--help", false, "boolean", "打印该子命令帮助");
    let export_flags = || {
        vec![
            schema_flag("--source", true, "string", "来源：iso:<PATH> 或 file:<DIR>"),
            schema_flag("--output", true, "path", "输出目录（相对路径以工作目录为准）"),
            schema_flag("--mode", false, "enum", "mkv（默认）；文件源不支持 backup，退出码 7"),
            schema_flag("--title", false, "string", "all（默认）或从 0 开始的 MakeMKV 标题 ID"),
            schema_flag("--cache-mb", false, "integer", "MakeMKV --cache 大小（MB）"),
            schema_flag("--minlength", false, "integer", "标题最短秒数"),
            schema_flag("--makemkv", false, "path", "显式 makemkvcon 可执行文件"),
            schema_flag("--dry-run", false, "boolean", RIP_DRY_RUN_HELP),
            json_flag(),
            help_flag(),
        ]
    };

    let mut cut_flag = schema_flag(
        "--cut",
        false,
        "string",
        &format!(
            "{SPLIT_CUT_HELP}与 --mkv 和 --output-dir 一起使用，需指定 1 至 {} 个切点。",
            split::MAX_SPLIT_SEGMENTS - 1
        ),
    );
    cut_flag["repeatable"] = json!(true);
    let commands = vec![
        schema_command_entry(
            "probe",
            "probe --source <iso:...|file:...> [--human] [--sha256] [--json]",
            "只读探测来源（ISO/目录/BDMV/DVD/PS3）；不执行外部工具、不访问光驱。",
            false,
            false,
            false,
            vec![
                schema_flag("--source", true, "string", "来源：iso:<PATH> 或 file:<DIR>"),
                schema_flag("--human", false, "boolean", "输出人类可读文本而不是 JSON"),
                schema_flag("--sha256", false, "boolean", "对 iso: 文件计算 SHA256"),
                json_flag(),
                help_flag(),
            ],
            vec![example("probe --source iso:/media/disc.iso --json")],
        ),
        schema_command_entry(
            "rip",
            "rip --source <...> --output DIR [--mode mkv|backup] [--title all|ID] [--cache-mb N] [--minlength S] [--makemkv PATH] [--dry-run] [--json]",
            "调用 MakeMKV 导出文件源标题；会写输出目录，--dry-run 只打印计划。",
            true,
            true,
            false,
            export_flags(),
            vec![example(
                "rip --source file:/media/disc --output /media/out --mode mkv --dry-run --json",
            )],
        ),
        schema_command_entry(
            "export",
            "export --source <...> --output DIR [--mode mkv|backup] [--title all|ID] [--cache-mb N] [--minlength S] [--makemkv PATH] [--dry-run] [--json]",
            "rip 的别名，参数完全一致。",
            true,
            true,
            false,
            export_flags(),
            vec![example(
                "export --source iso:/media/disc.iso --output /media/out --dry-run --json",
            )],
        ),
        schema_command_entry(
            "chapter scan",
            "chapter scan --source <PATH|file:...|iso:...> [--mpls ID] [--for-split] [--json]",
            &format!(
                "只读扫描 BDMV 目录、盘根或 ISO 中的 MPLS 章节时间戳。\
                 内置 UDF 1.02–2.60（含 Blu-ray metadata partition）直接读取 `.iso` 镜像。\
                 {CHAPTER_SCAN_PATH_HELP}"
            ),
            false,
            false,
            false,
            vec![
                schema_flag(
                    "--source",
                    true,
                    "string",
                    "BDMV 目录、盘根或 `.iso` 镜像。支持相对路径及 file:/iso: 前缀。",
                ),
                schema_flag("--mpls", false, "string", "指定 playlist ID（默认自动选择最长标题）"),
                schema_flag("--for-split", false, "boolean", CHAPTER_SPLIT_HELP),
                json_flag(),
                help_flag(),
            ],
            vec![
                example("chapter scan --source /media/disc/BDMV --mpls 00001 --json"),
                example("chapter scan --source 'G:\\' --json"),
                example("chapter scan --source /media/movie.iso --json"),
                example("chapter scan --source iso:/media/movie.iso --mpls 00800 --json"),
            ],
        ),
        schema_command_entry(
            "chapter apply",
            "chapter apply --mkv PATH --chapters <JSON_PATH|-> [--mkvpropedit PATH] [--dry-run] [--json]",
            "把章节写入 MKV（mkvpropedit）；--dry-run 只校验并返回 XML/argv，不执行、不修改 MKV。",
            true,
            true,
            true,
            vec![
                schema_flag("--mkv", true, "path", "目标 .mkv 绝对路径（必须存在且非空）"),
                schema_flag(
                    "--chapters",
                    true,
                    "json_file_or_stdin",
                    "章节 JSON 文件路径；`-` 从 stdin 读取（数组或 { chapters: [...] }）",
                ),
                schema_flag("--mkvpropedit", false, "path", "显式 mkvpropedit 可执行文件"),
                schema_flag("--dry-run", false, "boolean", "只校验并生成 XML/命令，不执行"),
                json_flag(),
                help_flag(),
            ],
            vec![
                example("chapter apply --mkv /media/movie.mkv --chapters chapters.json --dry-run --json"),
                example("chapter apply --mkv /media/movie.mkv --chapters - --mkvpropedit /opt/mkvtoolnix/mkvpropedit --dry-run --json"),
            ],
        ),
        schema_command_entry(
            "split",
            &split_usage(),
            "用 --plan 或手动切点分割 MKV，自动处理 FLAC 和跨段字幕。手动模式从 0 连续切到文件末尾，生成 part-001.mkv 等文件，不覆盖已有文件。",
            true,
            true,
            true,
            vec![
                schema_flag(
                    "--plan",
                    false,
                    "json_file_or_stdin",
                    "MkvSplitRequestDto JSON 文件路径，`-` 从 stdin 读取。不能与 --mkv、--output-dir 或 --cut 混用。",
                ),
                schema_flag("--mkv", false, "path", "手动模式必填的源 MKV，支持相对路径"),
                schema_flag("--output-dir", false, "path", "手动模式必填的输出目录，支持相对路径"),
                cut_flag,
                schema_flag(
                    "--truehd-preroll", false, "boolean",
                    &format!("默认开启，可覆盖计划中的 false。与 --no-truehd-preroll 互斥。{TRUE_HD_PREROLL_HELP}执行结果中 outputs[].trueHdLeadNs 表示预读区间，outputs[].vlcStartNs 是仅供 VLC 的起播位置，单位均为纳秒。生成列表后返回 vlcPlaylistPath。"),
                ),
                schema_flag("--no-truehd-preroll", false, "boolean", "关闭 TrueHD 起音保护，保留无重叠的原始音频包。优先于计划设置，与 --truehd-preroll 互斥。"),
                schema_flag("--mkvmerge", false, "path", "显式 mkvmerge 可执行文件"),
                schema_flag("--flac", false, "path", "指定 flac 编解码程序的绝对路径，仅含 FLAC 的文件需要"),
                schema_flag(
                    "--dry-run", false, "boolean",
                    &format!("只检查文件头、所需工具和预期输出。返回 trueHdPreroll 请求值和 trueHdTrackIds，单次封装时另返回 argv。{SPLIT_TIMING_HELP}"),
                ),
                json_flag(),
                help_flag(),
            ],
            vec![
                example("split --plan plan.json --dry-run --json"),
                example("split --plan - --dry-run --json"),
                example("split --mkv movie.mkv --output-dir parts --cut 00:15:30.5 --cut 1800 --dry-run --json"),
                example("split --mkv movie.mkv --output-dir parts --cut 900.25 --no-truehd-preroll --dry-run --json"),
            ],
        ),
        schema_command_entry(
            "config validate",
            "config validate --file <PATH|-> [--json]",
            "只读校验 Headless V2 设置，预览字段规范化与旧字段迁移。预览中的 webhookUrl 已遮蔽。",
            false,
            false,
            true,
            vec![
                schema_flag(
                    "--file",
                    true,
                    "json_file_or_stdin",
                    "Headless V2 设置 JSON 文件路径；`-` 从 stdin 读取",
                ),
                json_flag(),
                help_flag(),
            ],
            vec![
                example("config validate --file headless.json --json"),
                example("config validate --file - --json"),
            ],
        ),
        schema_command_entry(
            "tools",
            "tools [--json]",
            "只读发现外部工具（文件元数据检查，不执行）。",
            false,
            false,
            false,
            vec![json_flag(), help_flag()],
            vec![example("tools --json")],
        ),
        schema_command_entry(
            "paths",
            "paths [--json]",
            "只读输出平台目录（不创建目录）。",
            false,
            false,
            false,
            vec![json_flag(), help_flag()],
            vec![example("paths --json")],
        ),
        schema_command_entry(
            "capabilities",
            "capabilities [--json]",
            "输出 CLI 宿主的命令/特性能力矩阵。",
            false,
            false,
            false,
            vec![json_flag(), help_flag()],
            vec![example("capabilities --json")],
        ),
        schema_command_entry(
            "schema",
            "schema [--json]",
            "输出本机器契约（无需 --json 也输出 pretty JSON）。",
            false,
            false,
            false,
            vec![json_flag(), help_flag()],
            vec![example("schema --json")],
        ),
    ];

    let json_contract = json!({
        "success": {
            "ok": true,
            "schema_version": crate::CORE_SCHEMA_VERSION,
            "command": "<command>",
            "...": "保留该命令原有字段",
        },
        "failure": {
            "ok": false,
            "schema_version": crate::CORE_SCHEMA_VERSION,
            "command": "<command>",
            "error": {
                "code": "<STABLE_CODE>",
                "message": "<human readable>",
                "exit_code": EXIT_USAGE,
                "hint": "<optional recovery hint>",
            },
        },
        "stderr": "失败时 stderr 同时保留简洁人类可读错误；stdout 只含 JSON。",
    });

    let exit_codes = json!({
        "0": "成功",
        "2": "用法/输入/配置校验错误",
        "3": "来源/探测错误（路径不存在、ISO/BDMV 不可读）",
        "4": "外部工具缺失或不可执行（MakeMKV/mkvpropedit/mkvmerge/mkvextract/flac）",
        "5": "操作失败（章节写入/扫描、分割执行等）",
        "6": "导出/抓轨进程失败",
        "7": "MakeMKV backup 不支持 iso:/file: 来源",
    });

    json!({
        "ok": true,
        "schema_version": crate::CORE_SCHEMA_VERSION,
        "command": "schema",
        "program": program,
        "version": CLI_VERSION,
        "description": "Blushift 统一 CLI 的机器可读契约；命令、flags、stdin 与 JSON 输入形状均可从这里自描述。",
        "json_contract": json_contract,
        "exit_codes": exit_codes,
        "commands": commands,
        "input_schemas": {
            "chapter_apply_chapters": chapter_apply_input_schema(),
            "split_plan": split_plan_input_schema(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::Mutex;

    mod split_cases;

    fn test_paths(root: &Path) -> PlatformPaths {
        let env = EnvMap::from_pairs([
            (
                "HOME",
                root.join("home").to_string_lossy().as_ref().to_string(),
            ),
            (
                "LOCALAPPDATA",
                root.join("local").to_string_lossy().as_ref().to_string(),
            ),
        ]);
        PlatformPaths::resolve(OsFamily::current(), &env, &root.join("bin"))
    }

    fn context(name: &str, root: &Path) -> CliContext {
        CliContext::for_test(name, test_paths(root))
    }

    fn run_text(ctx: &CliContext, args: &[&str]) -> CliOutcome {
        let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        run(&args, ctx)
    }

    fn run_stdin(ctx: &CliContext, args: &[&str], stdin: &str) -> CliOutcome {
        let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        run_with_stdin(&args, ctx, Some(stdin))
    }

    fn executable_stub(path: &Path) -> PathBuf {
        write(path, b"stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod stub");
        }
        path.to_path_buf()
    }

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, bytes).expect("write");
    }

    fn build_mpls(playitems: &[(u32, u32)], marks: &[(u8, u16, u32)]) -> Vec<u8> {
        let ticks = |seconds: u32| seconds * 45_000;
        let mut playlist = Vec::new();
        let playlist_len = 6 + playitems.len() * 22;
        playlist.extend_from_slice(&(playlist_len as u32).to_be_bytes());
        playlist.extend_from_slice(&0u16.to_be_bytes());
        playlist.extend_from_slice(&(playitems.len() as u16).to_be_bytes());
        playlist.extend_from_slice(&0u16.to_be_bytes());
        for (index, (start, end)) in playitems.iter().enumerate() {
            playlist.extend_from_slice(&20u16.to_be_bytes());
            playlist.extend_from_slice(format!("{:05}", index + 1).as_bytes());
            playlist.extend_from_slice(b"M2TS");
            playlist.extend_from_slice(&0u16.to_be_bytes());
            playlist.push(0);
            playlist.extend_from_slice(&ticks(*start).to_be_bytes());
            playlist.extend_from_slice(&ticks(*end).to_be_bytes());
        }
        let mut mark_section = Vec::new();
        let mark_len = 2 + marks.len() * 14;
        mark_section.extend_from_slice(&(mark_len as u32).to_be_bytes());
        mark_section.extend_from_slice(&(marks.len() as u16).to_be_bytes());
        for (mark_type, reference, seconds) in marks {
            mark_section.push(0);
            mark_section.push(*mark_type);
            mark_section.extend_from_slice(&reference.to_be_bytes());
            mark_section.extend_from_slice(&ticks(*seconds).to_be_bytes());
            mark_section.extend_from_slice(&0u16.to_be_bytes());
            mark_section.extend_from_slice(&0u32.to_be_bytes());
        }
        let playlist_start = 40u32;
        let mark_start = playlist_start + playlist.len() as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MPLS");
        bytes.extend_from_slice(b"0300");
        bytes.extend_from_slice(&playlist_start.to_be_bytes());
        bytes.extend_from_slice(&mark_start.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 20]);
        bytes.extend_from_slice(&playlist);
        bytes.extend_from_slice(&mark_section);
        bytes
    }

    #[test]
    fn help_and_version_use_the_custom_program_name() {
        let root = crate::platform::test_support::temp_root("cli-help");
        let ctx = context("blushift-linux-headless", &root);
        let help = run_text(&ctx, &["--help"]);
        assert_eq!(help.exit_code, EXIT_OK);
        assert!(help.stdout.contains("blushift-linux-headless"));
        assert!(help.stdout.contains("chapter scan"));
        assert!(help.stdout.contains("chapter apply --mkv"));
        assert!(help.stdout.contains("--chapters <JSON_PATH|->"));
        assert!(help.stdout.contains("--dry-run"));
        assert!(help.stdout.contains("split --plan <JSON_PATH|->"));
        assert!(help
            .stdout
            .contains("split --mkv <MKV> --output-dir <DIR> --cut"));
        assert!(help.stdout.contains("--truehd-preroll"));
        assert!(help.stdout.contains("--no-truehd-preroll"));
        assert!(help.stdout.contains("config validate --file <PATH|->"));
        assert!(help.stdout.contains("schema [--json]"));
        // P1-2：帮助文本必须说明 chapter scan 的原生 .iso UDF 支持。
        assert!(help.stdout.contains(".iso"), "{}", help.stdout);
        assert!(help.stdout.contains("UDF"), "{}", help.stdout);
        assert!(help.stdout.contains("无需挂载"), "{}", help.stdout);
        assert!(help.stdout.contains("相对当前工作目录"), "{}", help.stdout);
        assert!(help.stdout.contains("NAS 主机绝对路径"), "{}", help.stdout);
        assert!(help.stdout.contains("\"ok\": true"));

        let version = run_text(&ctx, &["--version"]);
        assert_eq!(version.exit_code, EXIT_OK);
        assert!(version
            .stdout
            .starts_with(&format!("blushift-linux-headless {CLI_VERSION} ")));
        assert!(version.stdout.contains("blushift-core"));

        let no_args = run(&[], &ctx);
        assert_eq!(no_args.exit_code, EXIT_OK);
        assert!(no_args.stdout.contains("用法"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn both_flag_syntaxes_and_unknown_options() {
        let root = crate::platform::test_support::temp_root("cli-flags");
        let ctx = context("blushift-cli", &root);
        let missing = run_text(&ctx, &["probe", "--source"]);
        assert_eq!(missing.exit_code, EXIT_USAGE);
        assert!(missing.stderr.contains("缺少值"));

        let unknown = run_text(&ctx, &["probe", "--bogus", "x"]);
        assert_eq!(unknown.exit_code, EXIT_USAGE);
        assert!(unknown.stderr.contains("未知选项"));

        let extra = run_text(&ctx, &["tools", "extra"]);
        assert_eq!(extra.exit_code, EXIT_USAGE);
        assert!(extra.stderr.contains("多余的参数"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn option_value_must_not_be_another_flag() {
        let root = crate::platform::test_support::temp_root("cli-flag-value");
        let ctx = context("blushift-cli", &root);

        // `probe --source --json` used to consume `--json` as the source value.
        let probe = run_text(&ctx, &["probe", "--source", "--json"]);
        assert_eq!(probe.exit_code, EXIT_USAGE, "stderr={}", probe.stderr);
        let value: Value = serde_json::from_str(&probe.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "probe");
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);
        let message = value["error"]["message"]
            .as_str()
            .expect("error message string");
        assert!(message.contains("--source"), "{message}");
        assert!(message.contains("--json"), "{message}");
        assert!(probe.stderr.contains("--source"), "{}", probe.stderr);
        assert!(probe.stderr.contains("--json"), "{}", probe.stderr);

        let export = run_text(
            &ctx,
            &["export", "--source", "--output", "/tmp/out", "--json"],
        );
        assert_eq!(export.exit_code, EXIT_USAGE, "stderr={}", export.stderr);
        let value: Value = serde_json::from_str(&export.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "export");
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);

        let chapter = run_text(&ctx, &["chapter", "scan", "--source", "--json"]);
        assert_eq!(chapter.exit_code, EXIT_USAGE, "stderr={}", chapter.stderr);
        let value: Value = serde_json::from_str(&chapter.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "chapter scan");
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);

        // A single dash is still a value: it selects stdin for `--file`.
        let outcome = run_stdin(
            &ctx,
            &["config", "validate", "--file", "-"],
            &json!({
                "enabled": false,
                "outputDir": root.join("out").display().to_string(),
            })
            .to_string(),
        );
        assert_eq!(outcome.exit_code, EXIT_OK, "stderr={}", outcome.stderr);
        assert!(outcome.stdout.contains("配置有效"), "{}", outcome.stdout);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tools_paths_and_capabilities_emit_valid_json() {
        let root = crate::platform::test_support::temp_root("cli-json");
        let ctx = context("blushift-cli", &root);

        for (args, key) in [
            (vec!["tools", "--json"], "tools"),
            (vec!["paths", "--json"], "paths"),
            (vec!["capabilities", "--json"], "capabilities"),
        ] {
            let outcome = run_text(&ctx, &args);
            assert_eq!(
                outcome.exit_code, EXIT_OK,
                "{} failed: {}",
                key, outcome.stderr
            );
            let value: Value = serde_json::from_str(&outcome.stdout).expect("valid json");
            assert_eq!(value["ok"], true, "{key}");
            assert_eq!(value["schema_version"], 1, "{key}");
            assert_eq!(value["command"], key, "{key}");
            match key {
                "tools" => {
                    assert_eq!(value["executesTools"], false);
                    assert!(value["tools"]
                        .as_array()
                        .is_some_and(|items| items.len() == 8));
                }
                "paths" => {
                    assert!(value["os"].is_string());
                    assert!(value["portableDepsDir"].is_string());
                    assert_eq!(value["schemaVersion"], 1);
                }
                "capabilities" => {
                    assert_eq!(value["host"], "cli");
                    assert_eq!(value["commands"]["probe"]["available"], true);
                    assert_eq!(value["commands"]["schema"]["available"], true);
                    assert_eq!(value["commands"]["config_validate"]["available"], true);
                    assert_eq!(value["commands"]["player_start"]["available"], false);
                    assert_eq!(value["features"]["titleThumbnails"], false);
                    assert!(value["features"]["chapterTools"].as_bool().unwrap());
                }
                _ => unreachable!(),
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_directory_emits_friendly_json_with_bd_source_fields() {
        let root = crate::platform::test_support::temp_root("cli-probe");
        fs::create_dir_all(root.join("disc").join("BDMV").join("PLAYLIST")).expect("playlist");
        fs::create_dir_all(root.join("disc").join("BDMV").join("STREAM")).expect("stream");
        write(&root.join("disc").join("BDMV").join("index.bdmv"), b"x");
        write(
            &root
                .join("disc")
                .join("BDMV")
                .join("PLAYLIST")
                .join("00001.mpls"),
            b"x",
        );
        write(
            &root
                .join("disc")
                .join("BDMV")
                .join("STREAM")
                .join("00001.m2ts"),
            b"x",
        );
        let ctx = context("blushift-cli", &root);
        let source = format!("file:{}", root.join("disc").display());
        let outcome = run_text(&ctx, &["probe", "--source", &source, "--json"]);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["command"], "probe");
        assert_eq!(value["source_kind"], "file");
        assert_eq!(value["structure"], "bdmv");
        assert_eq!(value["bd_source_kind"], "decrypted_bdmv");
        assert_eq!(value["makemkv_readable"], false);
        assert!(value["bdSourceWarning"]
            .as_str()
            .is_some_and(|text| text.contains("[MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED]")));

        let human = run_text(&ctx, &["probe", "--source", &source]);
        assert_eq!(human.exit_code, EXIT_OK);
        assert!(human.stdout.contains("BD 来源"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rip_dry_run_accepts_flag_value_and_equals_syntax() {
        let root = crate::platform::test_support::temp_root("cli-rip");
        let disc = root.join("disc");
        fs::create_dir_all(disc.join("BDMV").join("STREAM")).expect("stream");
        fs::create_dir_all(disc.join("AACS")).expect("aacs");
        write(&disc.join("BDMV").join("MovieObject.bdmv"), b"x");
        write(&disc.join("BDMV").join("STREAM").join("00001.m2ts"), b"x");
        let tool = root.join(if cfg!(windows) {
            "makemkvcon.exe"
        } else {
            "makemkvcon"
        });
        write(&tool, b"stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let ctx = context("blushift-cli", &root);
        let output = root.join("out");
        let source = format!("file:{}", disc.display());
        let outcome = run_text(
            &ctx,
            &[
                "rip",
                "--source",
                &source,
                "--output",
                &output.display().to_string(),
                "--mode=mkv",
                "--title",
                "all",
                "--dry-run",
                "--json",
                &format!("--makemkv={}", tool.display()),
            ],
        );
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["mode"], "mkv");
        assert!(value["commandline"]
            .as_str()
            .is_some_and(|line| line.contains("makemkvcon")));
        assert_eq!(value["tool_resolved"], true);
        assert_eq!(value["tool_source"], "env_override");
        assert!(value["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.is_empty()));
        assert!(
            !output.exists(),
            "dry-run must not create output directories"
        );

        // A decrypted BDMV is rejected before MakeMKV would run.
        fs::remove_dir_all(disc.join("AACS")).expect("remove aacs");
        let rejected = run_text(
            &ctx,
            &[
                "rip",
                "--source",
                &source,
                "--output",
                &output.display().to_string(),
                "--makemkv",
                &tool.display().to_string(),
            ],
        );
        assert_eq!(rejected.exit_code, EXIT_SOURCE);
        assert!(rejected
            .stderr
            .contains("[MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED]"));

        let rejected_json = run_text(
            &ctx,
            &[
                "rip",
                "--source",
                &source,
                "--output",
                &output.display().to_string(),
                "--makemkv",
                &tool.display().to_string(),
                "--json",
            ],
        );
        assert_eq!(rejected_json.exit_code, EXIT_SOURCE);
        let envelope: Value = serde_json::from_str(&rejected_json.stdout).expect("json envelope");
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["schema_version"], 1);
        assert_eq!(envelope["command"], "rip");
        assert_eq!(
            envelope["error"]["code"],
            "MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED"
        );
        assert_eq!(envelope["error"]["exit_code"], EXIT_SOURCE);
        assert!(envelope["error"]["hint"]
            .as_str()
            .is_some_and(|hint| !hint.is_empty()));
        assert!(rejected_json
            .stderr
            .contains("[MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED]"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn export_dry_run_without_makemkv_is_a_marked_offline_preview() {
        let root = crate::platform::test_support::temp_root("cli-export-offline");
        let disc = root.join("disc");
        fs::create_dir_all(disc.join("AACS")).expect("aacs");
        write(&disc.join("BDMV/MovieObject.bdmv"), b"x");
        write(&disc.join("BDMV/STREAM/00001.m2ts"), b"x");
        let mut ctx = context("blushift-cli", &root);
        // 避免扫描测试主机的系统工具目录。
        ctx.tool_env.os = OsFamily::OtherUnix;
        let output_dir = root.join("out");
        let output = output_dir.to_str().expect("output path");
        let source = format!("file:{}", disc.display());
        let export = |ctx: &CliContext, options: &[&str]| {
            let mut args = vec!["export", "--source", &source, "--output", output];
            args.extend_from_slice(options);
            let result = run_text(ctx, &args);
            assert!(!output_dir.exists(), "unexpected output for {args:?}");
            result
        };

        for invalid in [
            vec!["--output", ""],
            vec!["--output=  "],
            vec!["--output", "-h"],
            vec!["--output", output, "--output=other"],
            vec!["--help=1"],
        ] {
            let mut args = vec!["export", "--source", &source, "--dry-run", "--json"];
            args.extend(invalid);
            let result = run_text(&ctx, &args);
            assert_eq!(result.exit_code, EXIT_USAGE, "{args:?}");
            let value: Value = serde_json::from_str(&result.stdout).expect("error json");
            assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        }
        assert_eq!(export(&ctx, &["--title", "0", "--dry-run"]).exit_code, EXIT_OK);
        let dry = export(&ctx, &["--dry-run", "--json"]);
        assert_eq!(dry.exit_code, EXIT_OK, "{}", dry.stderr);
        assert!(dry.stderr.is_empty());
        let plan: Value = serde_json::from_str(&dry.stdout).expect("preview json");
        assert_eq!(plan["ok"], true);
        assert_eq!(plan["dryRun"], true);
        assert_eq!(plan["tool_resolved"], false);
        assert_eq!(plan["tool_source"], Value::Null);
        assert_eq!(plan["program"], "<makemkvcon>");
        let commandline = plan["commandline"].as_str().expect("commandline");
        assert!(commandline.starts_with("<makemkvcon> "));
        let warning = plan["warnings"][0].as_str().expect("warning");
        assert!(warning.starts_with("[MAKEMKV_UNRESOLVED]"));

        let human = export(&ctx, &["--dry-run"]);
        assert_eq!(human.exit_code, EXIT_OK, "{}", human.stderr);
        assert!(human.stdout.contains("<makemkvcon>"));
        assert!(human.stdout.contains("警告：[MAKEMKV_UNRESOLVED]"));

        let missing = root.join("missing-makemkv").display().to_string();
        let env_override = Tool::MakeMkvCon.env_override();
        let env_ctx = CliContext::for_test_with_env(
            "blushift-cli",
            ctx.paths.clone(),
            EnvMap::from_pairs([(env_override, missing.clone())]),
        );
        let invalid_flag = ["--dry-run", "--json", "--makemkv", &missing];
        for (ctx, options, detail) in [
            (&ctx, &["--json"][..], "未找到 makemkvcon"),
            (&ctx, &invalid_flag[..], "--makemkv"),
            (&env_ctx, &["--dry-run", "--json"][..], env_override),
        ] {
            let result = export(ctx, options);
            assert_eq!(result.exit_code, EXIT_TOOL_MISSING, "{}", result.stderr);
            let value: Value = serde_json::from_str(&result.stdout).expect("error json");
            assert_eq!(value["ok"], false);
            assert_eq!(value["error"]["code"], "MAKEMKV_MISSING");
            assert!(value["error"]["message"].as_str().unwrap().contains(detail));
        }

        for (flag, value, exit_code) in [
            ("--title", "nope", EXIT_USAGE),
            ("--title", "+1", EXIT_USAGE),
            ("--title", "4294967296", EXIT_USAGE),
            ("--mode", "backup", EXIT_BACKUP_UNSUPPORTED),
        ] {
            let result = export(&ctx, &[flag, value, "--dry-run", "--json"]);
            assert_eq!(result.exit_code, exit_code, "{}", result.stderr);
        }
        let missing_source = run_text(&ctx, &["export", "--output", output, "--dry-run", "--json"]);
        assert_eq!(missing_source.exit_code, EXIT_USAGE);
        assert!(!output_dir.exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// 脚本化 `makemkvcon` runner：按顺序返回预置 outcome 并记录每次调用的计划
    /// （不启动真实进程）。
    struct MockExportRunner {
        outcomes: Mutex<VecDeque<ExportRunOutcome>>,
        calls: Mutex<Vec<ExportPlan>>,
    }

    impl MockExportRunner {
        fn new(outcomes: Vec<ExportRunOutcome>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<ExportPlan> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl ExportCommandRunner for MockExportRunner {
        fn run(&self, plan: &ExportPlan) -> Result<ExportRunOutcome, file_source::ExportPlanError> {
            self.calls.lock().expect("calls lock").push(plan.clone());
            Ok(self
                .outcomes
                .lock()
                .expect("outcomes lock")
                .pop_front()
                .expect("scripted makemkvcon outcome"))
        }
    }

    fn export_outcome(exit_code: i32, stdout: &str, stderr: &str) -> ExportRunOutcome {
        ExportRunOutcome {
            exit_code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            output_created: false,
        }
    }

    #[test]
    fn bdplus_minlength_zero_crash_retries_once_with_ten_seconds() {
        let root = crate::platform::test_support::temp_root("cli-bdplus-fallback");
        let disc = root.join("disc");
        fs::create_dir_all(disc.join("BDMV").join("STREAM")).expect("stream");
        fs::create_dir_all(disc.join("AACS")).expect("aacs");
        write(&disc.join("BDMV").join("MovieObject.bdmv"), b"x");
        write(&disc.join("BDMV").join("STREAM").join("00001.m2ts"), b"x");
        let tool = executable_stub(&root.join(if cfg!(windows) {
            "makemkvcon.exe"
        } else {
            "makemkvcon"
        }));
        let runner = MockExportRunner::new(vec![
            // MakeMKV 2.0.0 BD+ + --minlength=0 的崩溃签名。
            export_outcome(-1_073_741_819, "PRGC:3103,0,\"正在处理 BD+ 代码\"\n", ""),
            export_outcome(0, "MSAV: retry done\n", ""),
        ]);
        let ctx = context("blushift-cli", &root);
        let output = root.join("out");
        let source = format!("file:{}", disc.display());
        let args = vec![
            "rip".to_string(),
            "--source".to_string(),
            source,
            "--output".to_string(),
            output.display().to_string(),
            "--makemkv".to_string(),
            tool.display().to_string(),
            "--minlength".to_string(),
            "0".to_string(),
            "--json".to_string(),
        ];
        let outcome = run_with_stdin_and_runner(&args, &ctx, None, &runner);
        assert_eq!(
            outcome.exit_code, EXIT_OK,
            "fallback retry must succeed: {}",
            outcome.stderr
        );
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["bdplusFallback"], true);
        assert_eq!(value["exitCode"], 0);
        assert_eq!(
            value["plan"]["minlength_seconds"], 10,
            "executed plan must record the fallback minlength"
        );
        assert!(value["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|warning| {
                warning
                    .as_str()
                    .is_some_and(|text| text.contains("MAKEMKV_BDPLUS_FALLBACK"))
            })
        }));

        let calls = runner.calls();
        assert_eq!(calls.len(), 2, "must retry exactly once");
        assert!(calls[0].args.iter().any(|arg| arg == "--minlength=0"));
        assert!(calls[1].args.iter().any(|arg| arg == "--minlength=10"));
        assert_eq!(calls[1].minlength_seconds, 10);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_scan_emits_chapters_and_camel_case_json() {
        let root = crate::platform::test_support::temp_root("cli-chapter");
        let playlist_dir = root.join("disc").join("BDMV").join("PLAYLIST");
        fs::create_dir_all(&playlist_dir).expect("playlist");
        fs::write(
            playlist_dir.join("00001.mpls"),
            build_mpls(&[(0, 100)], &[(1, 0, 5), (1, 0, 30)]),
        )
        .expect("mpls");
        let ctx = context("blushift-cli", &root);
        let source = root.join("disc").display().to_string();

        let outcome = run_text(&ctx, &["chapter", "scan", "--source", &source, "--json"]);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "chapter scan");
        assert_eq!(value["playlistId"], "00001");
        assert_eq!(value["timestampSource"], "mpls");
        assert_eq!(value["chapters"].as_array().map(Vec::len), Some(2));
        assert_eq!(value["chapters"][0]["startNs"], 5_000_000_000u64);

        let human = run_text(&ctx, &["chapter", "scan", "--source", &source]);
        assert_eq!(human.exit_code, EXIT_OK);
        assert!(human.stdout.contains("章节"));

        let missing = run_text(
            &ctx,
            &["chapter", "scan", "--source", "/definitely/missing"],
        );
        assert_eq!(missing.exit_code, EXIT_SOURCE);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_scan_keeps_local_relative_paths_valid_with_and_without_prefixes() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = Path::new("target/test-tmp").join(format!(
            "cli-chapter-relative-{}-{stamp}",
            std::process::id()
        ));
        let disc = root.join("disc");
        let image = root.join("disc.iso");
        let mpls = build_mpls(&[(0, 100)], &[(1, 0, 5), (1, 0, 30)]);
        write(&disc.join("BDMV/PLAYLIST/00001.mpls"), &mpls);
        let iso = udf_iso::test_iso::build_bluray_iso(&[("00001", &mpls)]);
        write(&image, &iso);

        let ctx = context("blushift-cli", &root);
        for (source, iso) in [
            (disc.display().to_string(), false),
            (format!("file:{}", disc.display()), false),
            (image.display().to_string(), true),
            (format!("iso:{}", image.display()), true),
        ] {
            let outcome = run_text(&ctx, &["chapter", "scan", "--source", &source, "--json"]);
            assert_eq!(outcome.exit_code, EXIT_OK, "{source}: {}", outcome.stderr);
            let value: Value = serde_json::from_str(&outcome.stdout).expect("json envelope");
            assert_eq!(value["iso"], iso, "{source}");
            assert_eq!(value["playlistId"], "00001", "{source}");
            let chapters = value["chapters"].as_array().expect("chapters");
            assert_eq!(chapters.len(), 2, "{source}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_scan_empty_file_iso_prefix_is_a_usage_error_before_io() {
        let root = crate::platform::test_support::temp_root("cli-chapter-empty-prefix");
        let ctx = context("blushift-cli", &root);
        for source in ["iso:", "ISO:   ", "file:", "FILE:\t"] {
            let outcome = run_text(&ctx, &["chapter", "scan", "--source", source, "--json"]);
            assert_eq!(
                outcome.exit_code, EXIT_USAGE,
                "{source:?}: {}",
                outcome.stderr
            );
            let value: Value = serde_json::from_str(&outcome.stdout).expect("json envelope");
            assert_eq!(value["ok"], false, "{source:?}");
            assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT", "{source:?}");
            assert!(outcome.stderr.contains("前缀后必须提供路径"), "{source:?}");
        }

        let human = run_text(&ctx, &["chapter", "scan", "--source", "iso:"]);
        assert_eq!(human.exit_code, EXIT_USAGE);
        assert!(human.stdout.is_empty());
        assert!(human.stderr.contains(CHAPTER_SCAN_USAGE));
        for source in [r"G:", r"G:\", r"\\server\share\disc.iso", "/media/光盘"] {
            assert!(validate_chapter_scan_source(source).is_ok(), "{source}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_scan_help_documents_local_relative_and_webui_absolute_contracts() {
        let root = crate::platform::test_support::temp_root("cli-chapter-help");
        let ctx = context("blushift-cli", &root);
        let outcome = run_text(&ctx, &["chapter", "scan", "--help"]);
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        for expected in ["相对当前工作目录", "NAS 主机绝对路径", "file:/iso:"] {
            assert!(outcome.stdout.contains(expected), "{}", outcome.stdout);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_scan_reads_native_udf_iso_with_and_without_iso_prefix() {
        let root = crate::platform::test_support::temp_root("cli-chapter-iso-native");
        let mpls = build_mpls(&[(0, 100)], &[(1, 0, 5), (1, 0, 30)]);
        let iso = udf_iso::test_iso::build_bluray_iso(&[("00001", &mpls)]);
        let image = root.join("disc.iso");
        write(&image, &iso);
        let ctx = context("blushift-cli", &root);

        for (label, source) in [
            ("plain", image.display().to_string()),
            ("prefixed", format!("iso:{}", image.display())),
        ] {
            let outcome = run_text(&ctx, &["chapter", "scan", "--source", &source, "--json"]);
            assert_eq!(
                outcome.exit_code, EXIT_OK,
                "{label} ISO scan failed: {}",
                outcome.stderr
            );
            let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
            assert_eq!(value["ok"], true, "{label}");
            assert_eq!(value["iso"], true, "{label}");
            assert_eq!(value["playlistId"], "00001", "{label}");
            assert_eq!(
                value["chapters"].as_array().map(Vec::len),
                Some(2),
                "{label}"
            );
            assert_eq!(
                value["chapters"][1]["startNs"], 30_000_000_000u64,
                "{label}"
            );
            assert!(
                value["playlistPath"]
                    .as_str()
                    .is_some_and(|path| path.contains("BDMV/PLAYLIST/00001.mpls")),
                "{label}: {}",
                value["playlistPath"]
            );
        }

        // Explicit --mpls still works through the native provider.
        let explicit = run_text(
            &ctx,
            &[
                "chapter",
                "scan",
                "--source",
                &image.display().to_string(),
                "--mpls",
                "1",
                "--json",
            ],
        );
        assert_eq!(explicit.exit_code, EXIT_OK, "{}", explicit.stderr);
        let value: Value = serde_json::from_str(&explicit.stdout).expect("json");
        assert_eq!(value["playlistId"], "00001");
        assert_eq!(value["autoSelected"], false);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_scan_malformed_udf_iso_returns_clean_read_failed_error() {
        let root = crate::platform::test_support::temp_root("cli-chapter-iso-bad");
        let ctx = context("blushift-cli", &root);
        let image = root.join("broken.iso");
        write(&image, b"not-a-udf-image");

        for source in [
            image.display().to_string(),
            format!("iso:{}", image.display()),
        ] {
            let outcome = run_text(&ctx, &["chapter", "scan", "--source", &source, "--json"]);
            assert_eq!(outcome.exit_code, EXIT_SOURCE);
            let value: Value = serde_json::from_str(&outcome.stdout).expect("json envelope");
            assert_eq!(value["ok"], false);
            assert_eq!(value["error"]["code"], "MPLS_ISO_READ_FAILED");
            assert_eq!(value["error"]["exit_code"], EXIT_SOURCE);
        }

        // A structurally valid image cut off before its partition contents must fail the same
        // clean way (no panic, stable JSON envelope).
        let mpls = build_mpls(&[(0, 10)], &[(1, 0, 5)]);
        let iso = udf_iso::test_iso::build_bluray_iso(&[("00001", &mpls)]);
        let truncated = root.join("truncated.iso");
        write(&truncated, &iso[..(300 * 2048)]);
        let outcome = run_text(
            &ctx,
            &[
                "chapter",
                "scan",
                "--source",
                &truncated.display().to_string(),
                "--json",
            ],
        );
        assert_eq!(outcome.exit_code, EXIT_SOURCE);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "MPLS_ISO_READ_FAILED");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn split_dry_run_and_apply_validation() {
        let root = crate::platform::test_support::temp_root("cli-split");
        let source = root.join("source.mkv");
        write(&source, b"matroska-stub");
        let out = root.join("out");
        fs::create_dir_all(&out).expect("out");
        let plan_path = root.join("plan.json");
        let plan = json!({
            "sourceMkv": source.display().to_string(),
            "outputDir": out.display().to_string(),
            "segments": [
                {"fileName": "E01.mkv", "ranges": [{"startNs": 0, "endNs": 60_000_000_000u64}]},
                {"fileName": "E02.mkv", "ranges": [{"startNs": 60_000_000_000u64, "endNs": 120_000_000_000u64}]}
            ],
            "overwrite": false
        });
        fs::write(
            &plan_path,
            serde_json::to_string_pretty(&plan).expect("json"),
        )
        .expect("plan");
        let ctx = context("blushift-cli", &root);
        let outcome = run_text(
            &ctx,
            &[
                "split",
                "--plan",
                &plan_path.display().to_string(),
                "--dry-run",
                "--json",
            ],
        );
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["status"], "dry_run");
        assert_eq!(value["executed"], false);
        assert_eq!(
            value["partsSpec"],
            "parts:-00:01:00.000000000,00:01:00.000000000-00:02:00.000000000"
        );
        let argv = value["argv"].as_array().expect("argv array");
        assert!(argv.iter().any(|arg| arg == "-o"));
        assert!(argv.iter().any(|arg| arg == "--split"));
        assert!(argv
            .iter()
            .any(|arg| arg.as_str().is_some_and(|text| text.contains("parts:"))));
        assert!(argv.iter().any(|arg| arg
            .as_str()
            .is_some_and(|text| text.ends_with("source.mkv"))));
        assert_eq!(
            value["outputs"].as_array().map(Vec::len),
            Some(2),
            "expected output paths must be listed"
        );
        assert_eq!(
            value["outputs"][0]
                .as_str()
                .map(|path| path.ends_with("E01.mkv")),
            Some(true)
        );
        assert_eq!(
            fs::read_dir(&out).expect("out").count(),
            0,
            "split --dry-run must not create files or staging dirs"
        );

        // chapter apply: bad chapter times fail validation before any tool is invoked.
        let chapters_path = root.join("chapters.json");
        fs::write(
            &chapters_path,
            r#"[{"name":"A","startNs":5},{"name":"B","startNs":5}]"#,
        )
        .expect("chapters");
        let mkv_path = root.join("movie.mkv");
        write(&mkv_path, b"matroska-stub");
        let apply = run_text(
            &ctx,
            &[
                "chapter",
                "apply",
                "--mkv",
                &mkv_path.display().to_string(),
                "--chapters",
                &chapters_path.display().to_string(),
            ],
        );
        assert_eq!(apply.exit_code, EXIT_USAGE);
        assert!(apply.stderr.contains("[CHAPTER_TIME_INVALID]"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn json_usage_and_source_errors_use_a_structured_envelope() {
        let root = crate::platform::test_support::temp_root("cli-json-error");
        let ctx = context("blushift-cli", &root);

        let usage = run_text(&ctx, &["probe", "--json"]);
        assert_eq!(usage.exit_code, EXIT_USAGE);
        let value: Value = serde_json::from_str(&usage.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["command"], "probe");
        assert_eq!(value["error"]["code"], "CLI_ERROR");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);
        assert!(value["error"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("schema --json")));
        assert!(usage.stderr.contains("缺少"));

        let missing = run_text(
            &ctx,
            &[
                "chapter",
                "scan",
                "--source",
                "/definitely/missing",
                "--json",
            ],
        );
        assert_eq!(missing.exit_code, EXIT_SOURCE);
        let value: Value = serde_json::from_str(&missing.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "chapter scan");
        assert_eq!(value["error"]["code"], "MPLS_SOURCE_NOT_FOUND");
        assert_eq!(value["error"]["exit_code"], EXIT_SOURCE);
        assert!(missing.stderr.contains("[MPLS_SOURCE_NOT_FOUND]"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_scan_iso_error_hint_mentions_udf_and_mount_fallback() {
        let root = crate::platform::test_support::temp_root("cli-chapter-iso-hint");
        let ctx = context("blushift-cli", &root);
        let image = root.join("disc.iso");
        write(&image, b"not-a-real-udf-image");
        let source = format!("iso:{}", image.display());
        let outcome = run_text(&ctx, &["chapter", "scan", "--source", &source, "--json"]);
        assert_eq!(outcome.exit_code, EXIT_SOURCE);
        let envelope: Value = serde_json::from_str(&outcome.stdout).expect("json envelope");
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["error"]["code"], "MPLS_ISO_READ_FAILED");
        let hint = envelope["error"]["hint"]
            .as_str()
            .expect("MPLS_ISO_READ_FAILED must carry a hint");
        assert!(hint.contains("UDF"), "{hint}");
        assert!(hint.contains(".iso"), "{hint}");
        assert!(hint.contains("挂载"), "{hint}");
        assert!(hint.contains("BDMV"), "{hint}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn schema_command_is_a_machine_readable_contract() {
        let root = crate::platform::test_support::temp_root("cli-schema");
        let ctx = context("blushift-cli", &root);

        let plain = run_text(&ctx, &["schema"]);
        assert_eq!(plain.exit_code, EXIT_OK, "{}", plain.stderr);
        assert!(plain.stdout.starts_with('{'));
        assert!(plain.stdout.contains('\n'), "schema must be pretty JSON");

        let json_mode = run_text(&ctx, &["schema", "--json"]);
        assert_eq!(json_mode.exit_code, EXIT_OK);
        assert_eq!(
            plain.stdout, json_mode.stdout,
            "schema is always pretty JSON"
        );

        let value: Value = serde_json::from_str(&plain.stdout).expect("schema json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "schema");
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["program"], "blushift-cli");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        for code in ["0", "2", "3", "4", "5", "6", "7"] {
            assert!(
                value["exit_codes"][code]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "exit code {code} must be documented"
            );
        }

        let commands = value["commands"].as_array().expect("commands array");
        let names: Vec<&str> = commands
            .iter()
            .filter_map(|command| command["name"].as_str())
            .collect();
        for expected in [
            "probe",
            "rip",
            "export",
            "chapter scan",
            "chapter apply",
            "split",
            "config validate",
            "tools",
            "paths",
            "capabilities",
            "schema",
        ] {
            assert!(names.contains(&expected), "schema is missing {expected}");
        }
        for command in commands {
            assert!(command["mutating"].is_boolean());
            assert!(command["supports_dry_run"].is_boolean());
            assert!(command["supports_stdin"].is_boolean());
            assert!(command["flags"]
                .as_array()
                .is_some_and(|flags| !flags.is_empty()));
            assert!(command["examples"]
                .as_array()
                .is_some_and(|examples| !examples.is_empty()));
        }
        let find = |name: &str| {
            commands
                .iter()
                .find(|command| command["name"] == name)
                .unwrap_or_else(|| panic!("missing command {name}"))
        };
        let apply = find("chapter apply");
        assert_eq!(apply["mutating"], true);
        assert_eq!(apply["supports_dry_run"], true);
        assert_eq!(apply["supports_stdin"], true);
        // P1-2：schema 必须说明 chapter scan 内置 UDF reader 可直接读取 ISO。
        let scan = find("chapter scan");
        let scan_description = scan["description"].as_str().expect("scan description");
        assert!(scan_description.contains("BDMV"), "{scan_description}");
        assert!(scan_description.contains("UDF"), "{scan_description}");
        assert!(scan_description.contains(".iso"), "{scan_description}");
        assert!(
            scan_description.contains("metadata partition"),
            "{scan_description}"
        );
        for expected in ["相对当前工作目录", "NAS 主机绝对路径"] {
            assert!(scan_description.contains(expected), "{scan_description}");
        }
        assert!(scan["examples"].as_array().is_some_and(|examples| {
            examples
                .iter()
                .any(|example| example.as_str().is_some_and(|text| text.contains(".iso")))
        }));
        let apply_flags: Vec<&str> = apply["flags"]
            .as_array()
            .expect("flags")
            .iter()
            .filter_map(|flag| flag["name"].as_str())
            .collect();
        assert!(apply_flags.contains(&"--chapters"));
        assert!(apply_flags.contains(&"--dry-run"));
        let split = find("split");
        assert_eq!(split["supports_stdin"], true);
        let split_flags = split["flags"].as_array().expect("split flags");
        for name in [
            "--plan",
            "--mkv",
            "--output-dir",
            "--cut",
            "--truehd-preroll",
            "--no-truehd-preroll",
        ] {
            let flag = split_flags
                .iter()
                .find(|flag| flag["name"] == name)
                .expect(name);
            assert_eq!(flag["required"], false, "{name}");
            if name == "--cut" {
                assert_eq!(flag["repeatable"], true);
                assert_eq!(flag["value_type"], "string");
            }
        }
        assert!(split["examples"]
            .as_array()
            .expect("examples")
            .iter()
            .any(|example| {
                example
                    .as_str()
                    .is_some_and(|line| line.matches("--cut ").count() == 2)
            }));
        let config = find("config validate");
        assert_eq!(config["supports_stdin"], true);

        let schemas = &value["input_schemas"];
        assert_eq!(
            schemas["chapter_apply_chapters"]["items"]["required"],
            json!(["name", "startNs"])
        );
        assert_eq!(
            schemas["chapter_apply_chapters"]["example"][0],
            json!({"name": "Opening", "startNs": 0})
        );
        assert_eq!(
            schemas["split_plan"]["required"],
            json!(["sourceMkv", "outputDir", "segments"])
        );
        let preroll = &schemas["split_plan"]["properties"]["trueHdPreroll"];
        assert_eq!(preroll["type"], "boolean");
        assert_eq!(preroll["default"], true);
        assert_eq!(
            schemas["split_plan"]["properties"]["segments"]["items"]["properties"]["ranges"]
                ["items"]["properties"]["startNs"]["type"],
            "integer"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_apply_dry_run_reads_stdin_and_never_executes() {
        let root = crate::platform::test_support::temp_root("cli-apply-dry");
        let ctx = context("blushift-cli", &root);
        let mkv = root.join("movie.mkv");
        write(&mkv, b"matroska-stub");
        let tool = executable_stub(&root.join(if cfg!(windows) {
            "mkvpropedit.exe"
        } else {
            "mkvpropedit"
        }));
        let chapters =
            r#"[{"name":"Opening","startNs":0},{"name":"Part 2","startNs":60000000000}]"#;
        let outcome = run_stdin(
            &ctx,
            &[
                "chapter",
                "apply",
                "--mkv",
                &mkv.display().to_string(),
                "--chapters",
                "-",
                "--mkvpropedit",
                &tool.display().to_string(),
                "--dry-run",
                "--json",
            ],
            chapters,
        );
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "chapter apply");
        assert_eq!(value["status"], "dry_run");
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["executed"], false);
        assert_eq!(value["chapter_count"], 2);
        assert_eq!(value["chaptersWritten"], Value::Null);
        assert!(value["xml"]
            .as_str()
            .is_some_and(|xml| xml.contains("<ChapterString>Opening</ChapterString>")));
        assert!(value["commandline"]
            .as_str()
            .is_some_and(|line| line.contains("--chapters")));
        assert_eq!(value["argv"].as_array().map(Vec::len), Some(3));
        assert_eq!(value["toolSource"], "env_override");
        assert_eq!(
            fs::read(&mkv).expect("mkv unchanged"),
            b"matroska-stub",
            "dry-run must not modify the MKV"
        );
        assert!(
            !root.join("chapters-0.xml").exists(),
            "dry-run must not write a chapters XML file"
        );

        // An explicitly invalid tool fails cleanly (and never executes).
        let missing = root.join("missing-mkvpropedit");
        let failed = run_stdin(
            &ctx,
            &[
                "chapter",
                "apply",
                "--mkv",
                &mkv.display().to_string(),
                "--chapters",
                "-",
                "--mkvpropedit",
                &missing.display().to_string(),
                "--dry-run",
                "--json",
            ],
            chapters,
        );
        assert_eq!(failed.exit_code, EXIT_TOOL_MISSING);
        let value: Value = serde_json::from_str(&failed.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "MKVPROPEDIT_NOT_FOUND");
        assert_eq!(value["error"]["exit_code"], EXIT_TOOL_MISSING);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chapter_apply_checks_target_duration_in_dry_run_and_execution() {
        let root = crate::platform::test_support::temp_root("cli-apply-duration");
        let ctx = context("blushift-cli", &root);
        let mkv = root.join("short.mkv");
        // Matroska Segment Info with a 60-second Duration.
        let mut header = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\
                           \x18\x53\x80\x67\xff\x15\x49\xa9\x66\x87\x44\x89\x84"
            .to_vec();
        header.extend_from_slice(&60_000.0f32.to_be_bytes());
        write(&mkv, &header);
        let tool = executable_stub(&root.join("mkvpropedit-stub"));
        let mkv_arg = mkv.to_string_lossy();
        let tool_arg = tool.to_string_lossy();
        let run_apply = |last_ns: u64, dry_run| {
            let mut args = vec![
                "chapter",
                "apply",
                "--mkv",
                &mkv_arg,
                "--chapters",
                "-",
                "--mkvpropedit",
                &tool_arg,
                "--json",
            ];
            if dry_run {
                args.push("--dry-run");
            }
            let chapters = json!([
                {"name": "Opening", "startNs": 0},
                {"name": "End mark", "startNs": last_ns}
            ]);
            let outcome = run_stdin(&ctx, &args, &chapters.to_string());
            let value: Value = serde_json::from_str(&outcome.stdout).expect("json envelope");
            (outcome.exit_code, value)
        };

        let duration_ns = 60_000_000_000;
        let eof_limit = duration_ns + split::EOF_TOLERANCE_NS;
        for last_ns in [duration_ns, eof_limit] {
            let (exit_code, value) = run_apply(last_ns, true);
            assert_eq!(exit_code, EXIT_OK, "{value}");
            assert_eq!(value["lastStartNs"], last_ns);
        }
        for dry_run in [false, true] {
            let (exit_code, value) = run_apply(eof_limit + 1, dry_run);
            assert_eq!(exit_code, EXIT_USAGE, "{value}");
            assert_eq!(value["error"]["code"], "CHAPTER_TIME_INVALID");
        }
        assert_eq!(fs::read(&mkv).expect("mkv unchanged"), header);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn split_dry_run_reads_stdin_and_reports_exact_argv() {
        let root = crate::platform::test_support::temp_root("cli-split-stdin");
        let source = root.join("source.mkv");
        write(&source, b"matroska-stub");
        let out = root.join("out");
        fs::create_dir_all(&out).expect("out");
        let ctx = context("blushift-cli", &root);
        let plan = json!({
            "sourceMkv": source.display().to_string(),
            "outputDir": out.display().to_string(),
            "segments": [
                {"fileName": "E01.mkv", "ranges": [{"startNs": 0, "endNs": 60_000_000_000u64}]},
                {"fileName": "E02.mkv", "ranges": [{"startNs": 60_000_000_000u64, "endNs": 120_000_000_000u64}]}
            ],
            "overwrite": false
        });
        let outcome = run_stdin(
            &ctx,
            &["split", "--plan", "-", "--dry-run", "--json"],
            &serde_json::to_string_pretty(&plan).expect("plan json"),
        );
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "split");
        assert_eq!(value["status"], "dry_run");
        assert_eq!(value["executed"], false);
        assert_eq!(
            value["partsSpec"],
            "parts:-00:01:00.000000000,00:01:00.000000000-00:02:00.000000000"
        );
        let argv = value["argv"].as_array().expect("argv");
        #[cfg(windows)]
        {
            assert_eq!(argv[0], "--ui-language");
            assert_eq!(argv[1], "en");
            assert_eq!(argv[2], "-o");
            assert_eq!(argv[4], "--split");
        }
        #[cfg(not(windows))]
        {
            assert!(
                !argv.iter().any(|arg| arg == "--ui-language"),
                "non-Windows split dry-run must not pass --ui-language: {argv:?}"
            );
            assert_eq!(argv[0], "-o");
            assert_eq!(argv[2], "--split");
        }
        assert_eq!(
            value["outputs"].as_array().map(Vec::len),
            Some(2),
            "expected output paths"
        );
        assert_eq!(
            fs::read_dir(&out).expect("out").count(),
            0,
            "dry-run must not create outputs or staging directories"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn config_validate_reads_files_and_stdin_with_migration_warnings() {
        let root = crate::platform::test_support::temp_root("cli-config");
        let ctx = context("blushift-cli", &root);
        let output_dir = root.join("out");
        let path = root.join("headless.json");
        write(
            &path,
            serde_json::to_string_pretty(&json!({
                "enabled": true,
                "outputDir": output_dir.display().to_string(),
                "mode": "mkv",
                "webhookUrl": "https://user:fixture-pass@example.test/private-hook?token=fixture-secret",
            }))
            .expect("settings json")
            .as_bytes(),
        );
        let outcome = run_text(
            &ctx,
            &[
                "config",
                "validate",
                "--file",
                &path.display().to_string(),
                "--json",
            ],
        );
        assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
        let value: Value = serde_json::from_str(&outcome.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "config validate");
        assert_eq!(value["valid"], true);
        assert_eq!(value["warnings"], json!([]));
        assert_eq!(value["normalized"]["enabled"], true);
        assert_eq!(value["normalized"]["mode"], "mkv");
        assert_eq!(
            value["normalized"]["outputDir"],
            output_dir.display().to_string()
        );
        assert_eq!(value["normalized"]["webhookUrl"], "<redacted>");
        assert!(!outcome.stdout.contains("fixture-secret"));
        assert!(!outcome.stdout.contains("fixture-pass"));
        assert!(!outcome.stdout.contains("private-hook"));

        // Legacy dryRun is removed by forcing enabled=false, but the document is still valid.
        let migrated = run_stdin(
            &ctx,
            &["config", "validate", "--file", "-", "--json"],
            r#"{"enabled":true,"dryRun":true,"autoStartOnInsert":false}"#,
        );
        assert_eq!(migrated.exit_code, EXIT_OK, "{}", migrated.stderr);
        let value: Value = serde_json::from_str(&migrated.stdout).expect("json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["valid"], true);
        assert_eq!(value["normalized"]["enabled"], false);
        assert_eq!(value["normalized"]["videoEnabled"], false);
        assert!(value["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|warning| {
                warning
                    .as_str()
                    .is_some_and(|text| text.starts_with("[HEADLESS_DRYRUN_REMOVED]"))
            })
        }));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn config_validate_rejects_bad_webhook_relative_output_and_invalid_json() {
        let root = crate::platform::test_support::temp_root("cli-config-invalid");
        let ctx = context("blushift-cli", &root);

        let webhook = run_stdin(
            &ctx,
            &["config", "validate", "--file", "-", "--json"],
            r#"{"webhookUrl":"ftp://example.test/hook?token=fixture-secret"}"#,
        );
        assert_eq!(webhook.exit_code, EXIT_USAGE);
        let value: Value = serde_json::from_str(&webhook.stdout).expect("json");
        assert_eq!(value["ok"], false);
        assert_eq!(value["valid"], false);
        assert_eq!(value["error"]["code"], "HEADLESS_CONFIG_INVALID");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);
        assert!(value["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|warning| {
                warning
                    .as_str()
                    .is_some_and(|text| text.contains("webhookUrl"))
            })
        }));
        assert!(webhook.stderr.contains("[HEADLESS_CONFIG_INVALID]"));
        assert!(!webhook.stdout.contains("fixture-secret"));
        assert!(!webhook.stderr.contains("fixture-secret"));

        let relative = run_stdin(
            &ctx,
            &["config", "validate", "--file", "-", "--json"],
            r#"{"outputDir":"relative/out"}"#,
        );
        assert_eq!(relative.exit_code, EXIT_USAGE);
        let value: Value = serde_json::from_str(&relative.stdout).expect("json");
        assert_eq!(value["ok"], false);
        assert_eq!(value["valid"], false);
        assert!(value["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|warning| {
                warning
                    .as_str()
                    .is_some_and(|text| text.contains("不是绝对路径"))
            })
        }));

        let invalid = run_stdin(
            &ctx,
            &["config", "validate", "--file", "-", "--json"],
            "{not json",
        );
        assert_eq!(invalid.exit_code, EXIT_USAGE);
        let value: Value = serde_json::from_str(&invalid.stdout).expect("json envelope");
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "config validate");
        assert_eq!(value["error"]["code"], "HEADLESS_CONFIG_PARSE");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_command_is_a_usage_error() {
        let root = crate::platform::test_support::temp_root("cli-unknown");
        let ctx = context("blushift-cli", &root);
        let outcome = run_text(&ctx, &["frobnicate"]);
        assert_eq!(outcome.exit_code, EXIT_USAGE);
        assert!(outcome.stderr.contains("未知命令"));
        let _ = fs::remove_dir_all(&root);
    }
}
