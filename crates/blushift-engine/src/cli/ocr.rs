//! `chapter ocr` / `chapter ocr-status`：菜单截图 OCR 的 CLI 适配层。
//!
//! 本模块是**薄适配**：参数解析、相对路径转绝对路径、人类/JSON 输出和退出码映射都在
//! 这里完成；真正的识别与引擎状态只复用 [`crate::chapter_menu`] 的生产 API。
//!
//! 安全边界：
//! - 只读截图并返回章节名候选；**不写 MKV**、不调用 `chapter_apply`；
//! - 不安装/下载 Paddle 模型（只查询已安装状态）；
//! - 不访问光驱、设备或网络；
//! - `--json` 时 stdout 始终是单个 JSON 文档，人类提示只写 stderr。

use std::path::PathBuf;

use blushift_core::cli::{schema_command_entry as command_entry, schema_flag};
use serde_json::{Value, json};

use super::{
    CliOutcome, EXIT_OPERATION_FAILED, EXIT_SOURCE, EXIT_TOOL_MISSING, EXIT_USAGE,
    REPORT_SCHEMA_VERSION, args_json_mode, command_failure, error_code_from_message, pretty_json,
    usage_error,
};
use crate::chapter_menu;
use crate::chapter_menu::codes;
use crate::chapter_menu::paddle_ocr::PaddleOcrStatusDto;

const OCR_COMMAND: &str = "chapter ocr";
const OCR_STATUS_COMMAND: &str = "chapter ocr-status";
const OCR_USAGE: &str = super::CHAPTER_OCR_USAGE;
pub(super) const ORDER_HELP: &str = "无编号菜单：逐行从左到右 row-ltr（默认）或从右到左 row-rtl；逐列从上到下，左列优先 column-ltr 或右列优先 column-rtl。有效章节编号始终优先。";

/// 与 `blushift_core::cli::schema_command_entry` 同形的命令对象。
pub(super) fn schema(program_name: &str) -> Vec<Value> {
    vec![
        ocr_command_entry(program_name),
        ocr_status_command_entry(program_name),
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// chapter ocr
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct OcrArgs {
    image: Option<String>,
    count: Option<String>,
    order: Option<String>,
    language: Option<String>,
    engine: Option<String>,
    json: bool,
    help: bool,
}

pub(super) fn run_ocr(program_name: &str, args: &[String]) -> CliOutcome {
    let json_mode = args_json_mode(args);
    let parsed = match parse_ocr_args(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage_error(program_name, OCR_COMMAND, json_mode, &message),
    };
    if parsed.help {
        return help_outcome(
            parsed.json,
            ocr_help_text(program_name),
            OCR_COMMAND,
            ocr_command_entry(program_name),
        );
    }

    let Some(image_raw) = parsed.image else {
        return usage_error(
            program_name,
            OCR_COMMAND,
            parsed.json,
            "缺少 `--image`：请指定菜单截图路径（绝对路径或相对当前目录）",
        );
    };
    let Some(count_raw) = parsed.count else {
        return usage_error(
            program_name,
            OCR_COMMAND,
            parsed.json,
            "缺少 `--count`：请指定章节候选数量（1–500）",
        );
    };
    let Ok(count) = count_raw.trim().parse::<u32>() else {
        return usage_error(
            program_name,
            OCR_COMMAND,
            parsed.json,
            &format!("`--count` 需要 1–500 的整数（收到 `{count_raw}`）"),
        );
    };

    let image_path = match resolve_image_path(&image_raw) {
        Ok(path) => path,
        Err(message) => {
            return command_failure(
                program_name,
                OCR_COMMAND,
                parsed.json,
                EXIT_USAGE,
                &format!("[{}] {message}", codes::OCR_INPUT_INVALID),
            );
        }
    };

    match chapter_menu::chapter_ocr(
        image_path.to_string_lossy().into_owned(),
        count,
        parsed.language,
        parsed.engine,
    ) {
        Ok(mut dto) => {
            if let Some(order) = &parsed.order {
                dto.select_order(order);
            }
            if parsed.json {
                CliOutcome::ok(pretty_json(&ocr_json_value(&dto)))
            } else {
                CliOutcome::ok(format_ocr_human(&dto))
            }
        }
        Err(message) => command_failure(
            program_name,
            OCR_COMMAND,
            parsed.json,
            exit_code_for_error(&message),
            &message,
        ),
    }
}

fn parse_ocr_args(args: &[String]) -> Result<OcrArgs, String> {
    let mut parsed = OcrArgs::default();
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        if token == "-h" {
            mark_help(&mut parsed.help)?;
            index += 1;
            continue;
        }
        let Some(rest) = token.strip_prefix("--") else {
            return Err(if token.starts_with('-') {
                format!(
                    "未知参数 `{token}`（支持 --image / --count / --language / --engine / --order / --json / --help）"
                )
            } else {
                format!("多余参数 `{token}`（本命令不接受位置参数；查看帮助请用 --help）")
            });
        };
        let (name, inline) = match rest.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (rest, None),
        };
        match name {
            "help" => {
                reject_inline(inline, "help")?;
                mark_help(&mut parsed.help)?;
            }
            "json" => {
                reject_inline(inline, "json")?;
                if parsed.json {
                    return Err("`--json` 重复：只允许出现一次".to_string());
                }
                parsed.json = true;
            }
            "image" => {
                let value = take_value(args, &mut index, inline, "image")?;
                set_once(&mut parsed.image, value, "image")?;
            }
            "count" => {
                let value = take_value(args, &mut index, inline, "count")?;
                set_once(&mut parsed.count, value, "count")?;
            }
            "order" => {
                let value = take_value(args, &mut index, inline, "order")?;
                set_once(&mut parsed.order, value, "order")?;
            }
            "language" => {
                let value = take_value(args, &mut index, inline, "language")?;
                set_once(&mut parsed.language, value, "language")?;
            }
            "engine" => {
                let value = take_value(args, &mut index, inline, "engine")?;
                set_once(&mut parsed.engine, value, "engine")?;
            }
            other => {
                return Err(format!(
                    "未知参数 `--{other}`（支持 --image / --count / --language / --engine / --order / --json / --help）"
                ));
            }
        }
        index += 1;
    }
    validate_order(parsed.order.as_deref())?;
    Ok(parsed)
}

pub(super) fn validate_order(order: Option<&str>) -> Result<(), String> {
    if order.is_some_and(|value| !chapter_menu::MENU_ORDERS.contains(&value)) {
        return Err(format!(
            "--order 只支持 {}",
            chapter_menu::MENU_ORDERS.join(" / ")
        ));
    }
    Ok(())
}

pub(super) fn take_value(
    args: &[String],
    index: &mut usize,
    inline: Option<&str>,
    name: &str,
) -> Result<String, String> {
    let value = match inline {
        Some(value) => value.to_string(),
        None => {
            *index += 1;
            let Some(value) = args.get(*index) else {
                return Err(format!(
                    "`--{name}` 缺少值（例如 `--{name} <VALUE>` 或 `--{name}=<VALUE>`）"
                ));
            };
            if value.starts_with("--") || value == "-h" {
                return Err(format!("`--{name}` 缺少值（收到了另一个参数 `{value}`）"));
            }
            value.clone()
        }
    };
    if value.trim().is_empty() {
        return Err(format!("`--{name}` 的值不能为空"));
    }
    Ok(value)
}

fn reject_inline(inline: Option<&str>, name: &str) -> Result<(), String> {
    if inline.is_some() {
        return Err(format!("`--{name}` 不接受值"));
    }
    Ok(())
}

fn mark_help(help: &mut bool) -> Result<(), String> {
    if *help {
        return Err("`--help` 重复：只允许出现一次".to_string());
    }
    *help = true;
    Ok(())
}

pub(super) fn set_once(
    target: &mut Option<String>,
    value: String,
    name: &str,
) -> Result<(), String> {
    if target.is_some() {
        return Err(format!("`--{name}` 重复：只允许出现一次"));
    }
    *target = Some(value);
    Ok(())
}

/// 把 CLI 路径统一转为绝对路径；生产 OCR API 只接受绝对路径。
pub(super) fn resolve_image_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("图片路径为空：请用 `--image` 指定菜单截图".to_string());
    }
    std::path::absolute(trimmed)
        .map_err(|error| format!("无法把图片路径解析为绝对路径（{trimmed}）：{error}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// chapter ocr-status
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct StatusArgs {
    json: bool,
    help: bool,
}

pub(super) fn run_status(program_name: &str, args: &[String]) -> CliOutcome {
    let json_mode = args_json_mode(args);
    let parsed = match parse_status_args(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage_error(program_name, OCR_STATUS_COMMAND, json_mode, &message),
    };
    if parsed.help {
        return help_outcome(
            parsed.json,
            status_help_text(program_name),
            OCR_STATUS_COMMAND,
            ocr_status_command_entry(program_name),
        );
    }
    status_outcome(
        program_name,
        parsed.json,
        chapter_menu::chapter_ocr_engine_status(),
    )
}

fn parse_status_args(args: &[String]) -> Result<StatusArgs, String> {
    let mut parsed = StatusArgs::default();
    for token in args {
        match token.as_str() {
            "-h" => mark_help(&mut parsed.help)?,
            "--help" => mark_help(&mut parsed.help)?,
            "--json" => {
                if parsed.json {
                    return Err("`--json` 重复：只允许出现一次".to_string());
                }
                parsed.json = true;
            }
            "--" => {
                return Err("不支持 `--` 或位置参数（本命令只接受 --json / --help）".to_string());
            }
            other if other.starts_with("--") => {
                if let Some((name, _)) = other
                    .strip_prefix("--")
                    .and_then(|rest| rest.split_once('='))
                {
                    return Err(format!("`--{name}` 不接受值"));
                }
                return Err(format!("未知参数 `{other}`（只支持 --json / --help）"));
            }
            other => {
                return Err(format!(
                    "多余参数 `{other}`（本命令不接受位置参数；查看帮助请用 --help）"
                ));
            }
        }
    }
    Ok(parsed)
}

fn status_outcome(
    program_name: &str,
    json_mode: bool,
    status: Result<PaddleOcrStatusDto, String>,
) -> CliOutcome {
    match status {
        Ok(dto) => {
            if json_mode {
                CliOutcome::ok(pretty_json(&status_json_value(&dto)))
            } else {
                CliOutcome::ok(format_status_human(&dto))
            }
        }
        Err(message) => command_failure(
            program_name,
            OCR_STATUS_COMMAND,
            json_mode,
            exit_code_for_error(&message),
            &message,
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// JSON 输出 / 人类可读输出
// ─────────────────────────────────────────────────────────────────────────────

fn ocr_json_value(dto: &chapter_menu::ChapterOcrDto) -> Value {
    let mut value = serde_json::to_value(dto).unwrap_or_else(|_| json!({}));
    annotate_success(&mut value, OCR_COMMAND);
    value
}

fn status_json_value(dto: &PaddleOcrStatusDto) -> Value {
    let mut value = serde_json::to_value(dto).unwrap_or_else(|_| json!({}));
    annotate_success(&mut value, OCR_STATUS_COMMAND);
    value
}

pub(super) fn annotate_success(value: &mut Value, command: &str) {
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_string(), Value::Bool(true));
        object.insert(
            "schema_version".to_string(),
            Value::from(REPORT_SCHEMA_VERSION),
        );
        object.insert("command".to_string(), Value::String(command.to_string()));
    }
}

fn format_ocr_human(dto: &chapter_menu::ChapterOcrDto) -> String {
    let mut text = format!(
        "菜单 OCR 完成：引擎 {}（{}）\n图片：{}（{}×{}，识别行 {}，语言 {}）\n",
        dto.engine,
        dto.engine_detail,
        dto.image_path,
        dto.width,
        dto.height,
        dto.line_count,
        dto.language
    );
    text.push_str(&format!("填入顺序：{}\n", dto.reading_order));
    if dto.candidates.is_empty() {
        text.push_str("章节候选：未识别到名称\n");
    } else {
        text.push_str(&format!("章节候选（{} 个）：\n", dto.candidates.len()));
        for candidate in &dto.candidates {
            text.push_str(&format!("  {}. {}", candidate.index + 1, candidate.name));
            if candidate.padded {
                text.push_str("（兜底名）");
            }
            text.push('\n');
        }
    }
    if !dto.warnings.is_empty() {
        text.push_str("警告：\n");
        for warning in &dto.warnings {
            text.push_str(&format!("  - {warning}\n"));
        }
    }
    text.push_str("仅返回章节名候选；本命令不写 MKV，不安装/下载模型。\n");
    text
}

fn format_status_human(dto: &PaddleOcrStatusDto) -> String {
    let state = if !dto.compiled_in {
        "当前构建未启用"
    } else if dto.available {
        "可用"
    } else {
        "模型未就绪"
    };
    let mut text = format!(
        "OCR 引擎状态（只读；不联网、不下载、不安装）：\n  PaddleOCR：{state}\n  版本：{}\n",
        dto.version
    );
    if let Some(model_dir) = dto.model_dir.as_deref() {
        text.push_str(&format!("  模型目录：{model_dir}\n"));
    }
    text.push_str(&format!(
        "  安装目录：{}\n  来源：{}\n  已安装：{}；模型总大小：{}\n",
        dto.install_dir,
        dto.source,
        format_bytes(dto.installed_bytes),
        format_bytes(dto.expected_download_bytes)
    ));
    if !dto.missing_files.is_empty() {
        text.push_str(&format!("  缺失文件：{}\n", dto.missing_files.join(" / ")));
    }
    if !dto.invalid_files.is_empty() {
        text.push_str(&format!("  损坏文件：{}\n", dto.invalid_files.join(" / ")));
    }
    if !dto.detail.trim().is_empty() {
        text.push_str(&format!("  说明：{}\n", dto.detail.trim()));
    }
    text
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 帮助 / schema
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn help_outcome(
    json_mode: bool,
    human: String,
    command: &str,
    entry: Value,
) -> CliOutcome {
    if json_mode {
        CliOutcome::ok(pretty_json(&json!({
            "ok": true,
            "schema_version": REPORT_SCHEMA_VERSION,
            "command": command,
            "help": entry,
        })))
    } else {
        CliOutcome::ok(human)
    }
}

fn ocr_help_text(program_name: &str) -> String {
    let max_count = chapter_menu::ocr::MAX_OCR_COUNT;
    format!(
        "{program_name} chapter ocr — 菜单截图 OCR（只读章节名称，不写 MKV）\n\
         \n\
         用法：\n\
         \x20 {program_name} {OCR_USAGE}\n\
         \x20 {program_name} chapter ocr --help [--json]\n\
         \n\
         参数：\n\
         \x20 --image <PATH>   必填：菜单截图（绝对路径，或相对当前目录的路径；PNG/JPEG/BMP/TIFF/GIF）\n\
         \x20 --count <N>      必填：章节候选数量（1–{max_count}）\n\
         \x20 --language <TAG> 可选：OCR 语言（默认 en-US；en-US / ja / zh-Hans-CN / zh-Hant-HK）\n\
         \x20 --engine <MODE>  可选：auto（默认，优先 Paddle）/ windows（仅 Windows）/ paddle\n\
         \x20 --order <ORDER> {ORDER_HELP}\n\
         \x20 --json           输出单个 JSON 文档\n\
         \x20 --help           显示本帮助；与 --json 同用时输出 JSON\n\
         \n\
         说明：\n\
         \x20 只返回章节名候选和识别诊断，不修改 MKV，不安装/下载 Paddle 模型，不访问光驱或网络。\n\
         \x20 自动模式仅在 Windows 上可回退内置 OCR。用 `{program_name} chapter ocr-status` 检查 PaddleOCR 与模型。\n\
         \x20 退出码 4 表示引擎或所需组件不可用，退出码 2 表示参数有误。\n"
    )
}

fn status_help_text(program_name: &str) -> String {
    format!(
        "{program_name} chapter ocr-status — 只读查看 OCR 引擎状态\n\
         \n\
         用法：\n\
         \x20 {program_name} chapter ocr-status [--json]\n\
         \x20 {program_name} chapter ocr-status --help [--json]\n\
         \n\
         说明：\n\
         \x20 查看当前构建是否包含 PaddleOCR 和模型状态。可用 BLUSHIFT_PADDLEOCR_MODELS 指定模型目录。\n"
    )
}

fn ocr_command_entry(program_name: &str) -> Value {
    let max_count = chapter_menu::ocr::MAX_OCR_COUNT;
    command_entry(
        OCR_COMMAND,
        OCR_USAGE,
        &format!(
            "对菜单截图执行本地 OCR，返回章节名候选（1–{max_count} 个；不写 MKV、不安装/下载模型、不访问网络/光驱）。\
             `--engine auto` 优先使用已就绪的 PaddleOCR，仅在 Windows 可回退内置 OCR。"
        ),
        false,
        false,
        false,
        vec![
            schema_flag(
                "--image",
                true,
                "path",
                "菜单截图路径；支持绝对路径或相对当前目录的路径（PNG/JPEG/BMP/TIFF/GIF）",
            ),
            schema_flag(
                "--count",
                true,
                "integer",
                &format!("章节候选数量（1–{max_count}）"),
            ),
            schema_flag("--order", false, "string", ORDER_HELP),
            schema_flag(
                "--language",
                false,
                "string",
                "OCR 语言标签（默认 en-US；可选 en-US / ja / zh-Hans-CN / zh-Hant-HK）",
            ),
            schema_flag(
                "--engine",
                false,
                "enum",
                "auto（默认）/ windows（仅 Windows）/ paddle（需要启用 ocr 特性且模型就绪）",
            ),
            schema_flag(
                "--json",
                false,
                "boolean",
                "stdout 输出单个 JSON 文档；成功含 ok=true，失败为结构化错误 envelope",
            ),
            schema_flag(
                "--help",
                false,
                "boolean",
                "打印该子命令帮助；与 --json 同用时输出 JSON 帮助",
            ),
        ],
        vec![
            format!("{program_name} chapter ocr --image ./menu.png --count 8 --json"),
            format!(
                "{program_name} chapter ocr --image /media/menu.png --count 8 --language zh-Hans-CN --engine auto --json"
            ),
        ],
    )
}

fn ocr_status_command_entry(program_name: &str) -> Value {
    command_entry(
        OCR_STATUS_COMMAND,
        super::CHAPTER_OCR_STATUS_USAGE,
        "只读查看构建是否包含 PaddleOCR、模型是否就绪、缺失或损坏文件及目录与大小。",
        false,
        false,
        false,
        vec![
            schema_flag(
                "--json",
                false,
                "boolean",
                "stdout 输出单个 JSON 文档；成功含 ok=true，失败为结构化错误 envelope",
            ),
            schema_flag(
                "--help",
                false,
                "boolean",
                "打印该子命令帮助；与 --json 同用时输出 JSON 帮助",
            ),
        ],
        vec![format!("{program_name} chapter ocr-status --json")],
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 退出码
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn exit_code_for_error(message: &str) -> i32 {
    exit_code_for_code(&error_code_from_message(message))
}

fn exit_code_for_code(code: &str) -> i32 {
    match code {
        "OCR_AI_CONFIG"
        | codes::OCR_INPUT_INVALID
        | codes::OCR_ENGINE_UNSUPPORTED
        | codes::OCR_LANGUAGE_UNSUPPORTED => EXIT_USAGE,
        "OCR_AI_IMAGE"
        | codes::OCR_IMAGE_NOT_FOUND
        | codes::OCR_IMAGE_INVALID
        | codes::OCR_IMAGE_UNSUPPORTED
        | codes::OCR_IMAGE_TOO_LARGE => EXIT_SOURCE,
        codes::OCR_ENGINE_UNAVAILABLE
        | codes::OCR_POWERSHELL_NOT_FOUND
        | codes::OCR_SCRIPT_NOT_FOUND
        | codes::OCR_WINRT_UNAVAILABLE
        | codes::OCR_LANGUAGE_UNAVAILABLE
        | codes::OCR_PADDLE_MODELS_MISSING
        | codes::OCR_PADDLE_MODELS_INVALID
        | codes::OCR_PADDLE_MODELS_OVERRIDE_INVALID => EXIT_TOOL_MISSING,
        _ => EXIT_OPERATION_FAILED,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（离线：不执行 OCR、不读真实用户模型目录、不访问网络/设备）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapter_menu::{ChapterCandidateDto, ChapterOcrDto};
    use crate::cli::EXIT_OK;

    fn invoke(values: &[&str]) -> CliOutcome {
        let args = values
            .iter()
            .map(|value| (*value).to_string())
            .collect::<Vec<_>>();
        match args[0].as_str() {
            "ocr" => run_ocr("blushift", &args[1..]),
            "ocr-status" => run_status("blushift", &args[1..]),
            other => panic!("unexpected OCR test command {other}"),
        }
    }

    fn parse_json(outcome: &CliOutcome) -> Value {
        serde_json::from_str(&outcome.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout 必须是单个 JSON 文档：{error}\nstdout={}\nstderr={}",
                outcome.stdout, outcome.stderr
            )
        })
    }

    fn fake_status(available: bool) -> PaddleOcrStatusDto {
        PaddleOcrStatusDto {
            engine: "paddle".to_string(),
            compiled_in: true,
            windows_ocr_supported: cfg!(windows),
            available,
            version: "PP-OCRv6_small".to_string(),
            model_dir: Some("C:\\models\\paddle".to_string()),
            install_dir: "C:\\install\\paddle".to_string(),
            source: "test".to_string(),
            missing_files: if available {
                Vec::new()
            } else {
                vec!["inference.onnx".to_string()]
            },
            invalid_files: Vec::new(),
            expected_download_bytes: 31 * 1024 * 1024,
            installed_bytes: if available { 31 * 1024 * 1024 } else { 0 },
            files: Vec::new(),
            detail: "离线测试状态".to_string(),
        }
    }

    fn fake_ocr_dto() -> ChapterOcrDto {
        ChapterOcrDto {
            image_path: "C:\\media\\menu.png".to_string(),
            language: "en-US".to_string(),
            engine: "windows".to_string(),
            engine_detail: "Windows.Media.Ocr".to_string(),
            fallback: None,
            width: 1920,
            height: 1080,
            line_count: 1,
            count: 2,
            reading_order: "numbered",
            layout: None,
            lines: Vec::new(),
            candidates: vec![
                ChapterCandidateDto {
                    index: 0,
                    name: "Opening".to_string(),
                    source: "number_label".to_string(),
                    label: Some(1),
                    line_text: Some("1 Opening".to_string()),
                    x: 100.0,
                    y: 120.0,
                    width: 240.0,
                    height: 32.0,
                    padded: false,
                },
                ChapterCandidateDto {
                    index: 1,
                    name: "Chapter 2".to_string(),
                    source: "fallback".to_string(),
                    label: None,
                    line_text: None,
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                    padded: true,
                },
            ],
            warnings: vec!["示例警告".to_string()],
        }
    }

    #[test]
    fn relative_and_absolute_image_paths_are_resolved_to_absolute() {
        let relative = resolve_image_path("blushift-ocr-test-menu.png").expect("相对路径");
        assert!(relative.is_absolute(), "{}", relative.display());
        assert!(
            relative.ends_with("blushift-ocr-test-menu.png"),
            "{}",
            relative.display()
        );

        let absolute = std::env::temp_dir().join("blushift-ocr-test-menu.png");
        let resolved = resolve_image_path(&absolute.to_string_lossy()).expect("绝对路径");
        assert!(resolved.is_absolute(), "{}", resolved.display());
    }

    #[test]
    fn missing_relative_image_returns_business_code_and_source_exit() {
        let outcome = invoke(&[
            "ocr",
            "--image",
            "blushift-ocr-does-not-exist.png",
            "--count",
            "3",
            "--json",
        ]);
        assert_eq!(outcome.exit_code, EXIT_SOURCE, "{}", outcome.stderr);
        let value = parse_json(&outcome);
        assert_eq!(value["ok"], false);
        assert_eq!(value["schema_version"], REPORT_SCHEMA_VERSION);
        assert_eq!(value["command"], OCR_COMMAND);
        assert_eq!(value["error"]["code"], codes::OCR_IMAGE_NOT_FOUND);
        assert_eq!(value["error"]["exit_code"], EXIT_SOURCE);
    }

    #[test]
    fn inline_flag_values_are_supported() {
        let outcome = invoke(&[
            "ocr",
            "--image=blushift-ocr-does-not-exist.png",
            "--count=3",
            "--json",
        ]);
        assert_eq!(outcome.exit_code, EXIT_SOURCE, "{}", outcome.stderr);
        let value = parse_json(&outcome);
        assert_eq!(value["error"]["code"], codes::OCR_IMAGE_NOT_FOUND);
    }

    #[test]
    fn invalid_business_values_are_rejected_before_ocr() {
        for values in [
            &["ocr", "--image", "missing.png", "--count", "0", "--json"][..],
            &["ocr", "--image", "missing.png", "--count", "501", "--json"][..],
            &[
                "ocr",
                "--image",
                "missing.png",
                "--count",
                "3",
                "--language",
                "fr-FR",
                "--json",
            ][..],
            &[
                "ocr",
                "--image",
                "missing.png",
                "--count",
                "3",
                "--engine",
                "tesseract",
                "--json",
            ][..],
        ] {
            let outcome = invoke(values);
            assert_eq!(
                outcome.exit_code, EXIT_USAGE,
                "{values:?} → {}",
                outcome.stderr
            );
            let value = parse_json(&outcome);
            assert_eq!(value["command"], OCR_COMMAND);
            assert_eq!(value["error"]["exit_code"], EXIT_USAGE);
            let code = value["error"]["code"].as_str().unwrap_or_default();
            assert!(
                code == codes::OCR_INPUT_INVALID
                    || code == codes::OCR_LANGUAGE_UNSUPPORTED
                    || code == codes::OCR_ENGINE_UNSUPPORTED,
                "{values:?} → {code}"
            );
        }
    }

    #[cfg(any(not(windows), not(feature = "ocr")))]
    #[test]
    fn recognized_but_unavailable_engines_return_tool_missing() {
        let root = crate::deps::test_support::TempDir::new("cli-ocr-no-engine");
        let image = root.write("menu.png", b"stub");
        let engines = [
            #[cfg(not(feature = "ocr"))]
            "paddle",
            #[cfg(not(windows))]
            "windows",
            #[cfg(all(not(windows), not(feature = "ocr")))]
            "auto",
        ];
        for engine in engines {
            let outcome = invoke(&[
                "ocr",
                "--image",
                image.to_str().unwrap(),
                "--count",
                "1",
                "--engine",
                engine,
                "--json",
            ]);
            assert_eq!(outcome.exit_code, EXIT_TOOL_MISSING, "{}", outcome.stderr);
            let value = parse_json(&outcome);
            assert_eq!(value["error"]["code"], codes::OCR_ENGINE_UNAVAILABLE);
            assert_eq!(value["error"]["exit_code"], EXIT_TOOL_MISSING);
            assert!(outcome.stderr.contains("PaddleOCR"), "{}", outcome.stderr);
        }
    }

    #[test]
    fn malformed_flags_are_usage_errors() {
        for values in [
            &["ocr", "--count", "3"][..],
            &["ocr", "--image", "missing.png"][..],
            &["ocr", "--image"][..],
            &[
                "ocr", "--image", "a.png", "--image", "b.png", "--count", "3",
            ][..],
            &["ocr", "--image", "a.png", "--count", "3", "--count", "4"][..],
            &["ocr", "--image", "a.png", "--count", "3", "--bogus"][..],
            &["ocr", "--image", "a.png", "--count", "3", "extra"][..],
            &["ocr", "--image", "a.png", "--count", "abc"][..],
            &["ocr", "--image=", "--count", "3"][..],
            &["ocr", "--image=a.png", "--count=2", "--order=rtl"][..],
            &[
                "ocr",
                "--image=a.png",
                "--count=2",
                "--order=row-ltr",
                "--order=row-rtl",
            ][..],
            &["ocr", "--help=1"][..],
        ] {
            let outcome = invoke(values);
            assert_eq!(
                outcome.exit_code, EXIT_USAGE,
                "{values:?} → {}",
                outcome.stderr
            );
            assert!(outcome.stdout.is_empty(), "{values:?}");
            assert!(
                outcome.stderr.contains("[CLI_INVALID_ARGUMENT]"),
                "{values:?} → {}",
                outcome.stderr
            );
        }

        let json = invoke(&[
            "ocr", "--image", "a.png", "--count", "3", "--bogus", "--json",
        ]);
        assert_eq!(json.exit_code, EXIT_USAGE);
        let value = parse_json(&json);
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], OCR_COMMAND);
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);

        let duplicate_json = invoke(&[
            "ocr", "--image", "a.png", "--count", "3", "--json", "--json",
        ]);
        assert_eq!(duplicate_json.exit_code, EXIT_USAGE);
        let value = parse_json(&duplicate_json);
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
    }

    #[test]
    fn help_and_json_help_are_successful() {
        for values in [&["ocr", "--help"][..], &["ocr", "-h"][..]] {
            let outcome = invoke(values);
            assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
            assert!(outcome.stderr.is_empty(), "{values:?}");
            assert!(outcome.stdout.contains("chapter ocr"), "{}", outcome.stdout);
            assert!(outcome.stdout.contains("--image"), "{}", outcome.stdout);
        }
        for values in [
            &["ocr", "--help", "--json"][..],
            &["ocr", "--json", "--help"][..],
        ] {
            let outcome = invoke(values);
            assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
            let value = parse_json(&outcome);
            assert_eq!(value["ok"], true);
            assert_eq!(value["command"], OCR_COMMAND);
            assert_eq!(value["help"]["name"], OCR_COMMAND);
            assert!(
                value["help"]["flags"]
                    .as_array()
                    .is_some_and(|flags| !flags.is_empty()),
                "{values:?} → {value}"
            );
        }

        let status_help = invoke(&["ocr-status", "--help", "--json"]);
        assert_eq!(status_help.exit_code, EXIT_OK, "{}", status_help.stderr);
        let value = parse_json(&status_help);
        assert_eq!(value["command"], OCR_STATUS_COMMAND);
        assert_eq!(value["help"]["name"], OCR_STATUS_COMMAND);
    }

    #[test]
    fn status_rejects_unknown_and_duplicate_flags() {
        for values in [
            &["ocr-status", "--bogus"][..],
            &["ocr-status", "--help=1"][..],
            &["ocr-status", "extra"][..],
        ] {
            let outcome = invoke(values);
            assert_eq!(
                outcome.exit_code, EXIT_USAGE,
                "{values:?} → {}",
                outcome.stderr
            );
            assert!(outcome.stdout.is_empty(), "{values:?}");
            assert!(
                outcome.stderr.contains("[CLI_INVALID_ARGUMENT]"),
                "{values:?} → {}",
                outcome.stderr
            );
        }

        let duplicate_json = invoke(&["ocr-status", "--json", "--json"]);
        assert_eq!(duplicate_json.exit_code, EXIT_USAGE);
        let value = parse_json(&duplicate_json);
        assert_eq!(value["command"], OCR_STATUS_COMMAND);
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");

        let json = invoke(&["ocr-status", "--bogus", "--json"]);
        assert_eq!(json.exit_code, EXIT_USAGE);
        let value = parse_json(&json);
        assert_eq!(value["command"], OCR_STATUS_COMMAND);
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE);
    }

    #[test]
    fn status_json_and_human_output_are_stable() {
        let available = fake_status(true);
        let json_outcome = status_outcome("blushift", true, Ok(available.clone()));
        assert_eq!(json_outcome.exit_code, EXIT_OK);
        let value = parse_json(&json_outcome);
        assert_eq!(value["ok"], true);
        assert_eq!(value["schema_version"], REPORT_SCHEMA_VERSION);
        assert_eq!(value["command"], OCR_STATUS_COMMAND);
        assert_eq!(value["compiledIn"], true);
        assert_eq!(value["windowsOcrSupported"], cfg!(windows));
        assert_eq!(value["available"], true);
        assert_eq!(value["version"], "PP-OCRv6_small");

        let human = format_status_human(&available);
        assert!(human.contains("PaddleOCR：可用"), "{human}");
        assert!(human.contains("模型目录"), "{human}");
        assert!(human.contains("不联网"), "{human}");

        let missing = format_status_human(&fake_status(false));
        assert!(missing.contains("未就绪"), "{missing}");
        assert!(missing.contains("inference.onnx"), "{missing}");

        let disabled = PaddleOcrStatusDto {
            compiled_in: false,
            available: false,
            ..available
        };
        let disabled_json = status_outcome("blushift", true, Ok(disabled.clone()));
        assert_eq!(disabled_json.exit_code, EXIT_OK);
        let value = parse_json(&disabled_json);
        assert_eq!(value["compiledIn"], false);
        assert_eq!(value["available"], false);
        assert!(format_status_human(&disabled).contains("当前构建未启用"));
    }

    #[test]
    fn ocr_json_and_human_output_expose_candidates_without_writing() {
        let dto = fake_ocr_dto();
        let value = ocr_json_value(&dto);
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], OCR_COMMAND);
        assert_eq!(value["engine"], "windows");
        assert_eq!(value["candidates"][0]["name"], "Opening");
        assert_eq!(value["candidates"][1]["padded"], true);

        let human = format_ocr_human(&dto);
        assert!(human.contains("Opening"), "{human}");
        assert!(human.contains("Chapter 2（兜底名）"), "{human}");
        assert!(human.contains("不写 MKV"), "{human}");
    }

    #[test]
    fn schema_entries_match_the_core_command_contract() {
        let entries = schema("blushift");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], OCR_COMMAND);
        assert_eq!(entries[1]["name"], OCR_STATUS_COMMAND);
        for entry in &entries {
            let object = entry.as_object().expect("命令对象");
            for key in [
                "name",
                "usage",
                "description",
                "mutating",
                "supports_dry_run",
                "supports_stdin",
                "flags",
                "examples",
            ] {
                assert!(object.contains_key(key), "缺少 {key}：{entry}");
            }
            assert_eq!(entry["mutating"], false);
            assert_eq!(entry["supports_dry_run"], false);
            assert_eq!(entry["supports_stdin"], false);
            assert!(
                entry["examples"]
                    .as_array()
                    .is_some_and(|examples| !examples.is_empty())
            );
        }
        let image_flag = entries[0]["flags"]
            .as_array()
            .expect("flags")
            .iter()
            .find(|flag| flag["name"] == "--image")
            .expect("--image flag");
        assert_eq!(image_flag["required"], true);
        assert_eq!(image_flag["value_type"], "path");
        let status_flags = entries[1]["flags"].as_array().expect("flags");
        assert!(status_flags.iter().all(|flag| flag["name"] != "--image"));
    }

    #[test]
    fn exit_codes_follow_the_shared_cli_conventions() {
        assert_eq!(exit_code_for_code(codes::OCR_INPUT_INVALID), EXIT_USAGE);
        assert_eq!(
            exit_code_for_code(codes::OCR_ENGINE_UNSUPPORTED),
            EXIT_USAGE
        );
        assert_eq!(
            exit_code_for_code(codes::OCR_ENGINE_UNAVAILABLE),
            EXIT_TOOL_MISSING
        );
        assert_eq!(exit_code_for_code(codes::OCR_IMAGE_NOT_FOUND), EXIT_SOURCE);
        assert_eq!(
            exit_code_for_code(codes::OCR_POWERSHELL_NOT_FOUND),
            EXIT_TOOL_MISSING
        );
        assert_eq!(
            exit_code_for_code(codes::OCR_PROCESS_FAILED),
            EXIT_OPERATION_FAILED
        );
        assert_eq!(exit_code_for_code("CLI_ERROR"), EXIT_OPERATION_FAILED);
    }
}
