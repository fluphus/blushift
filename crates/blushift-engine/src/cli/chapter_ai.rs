//! Explicit online commands. The local OCR and review commands never enter this module.
use std::io::{IsTerminal, Read};

use blushift_core::cli::{schema_command_entry, schema_flag};
use serde_json::{Value, json};

use super::{CliOutcome, args_json_mode, command_failure, ocr, pretty_json, usage_error};
use crate::chapter_menu::{
    cli_vision_preview,
    vision::{self, Protocol, Provider},
};

pub(super) const MODELS_USAGE: &str = "chapter ai-models --protocol chat|responses|anthropic --base-url URL [--api-key-stdin | --api-key-env NAME] [--json]";
pub(super) const VISION_USAGE: &str = "chapter ai-ocr --protocol chat|responses|anthropic --base-url URL --model ID --image PATH --count N [--api-key-stdin | --api-key-env NAME] [--json]";
const MODELS: &str = "chapter ai-models";
const VISION: &str = "chapter ai-ocr";
const KEY_HINT: &str = "请用 --api-key-stdin 从管道读取密钥，或用 --api-key-env 指定环境变量名。不要在命令行填写密钥。";
const KEY_INVALID: &str = "无法读取密钥，或密钥中含有无效字符。";
const PROTOCOL_HINT: &str =
    "--protocol 须为 chat（Chat Completions）、responses（Responses）或 anthropic（Messages）。";

fn entry(program: &str, listing: bool) -> Value {
    let mut flags = vec![
        schema_flag("--protocol", true, "enum", PROTOCOL_HINT),
        schema_flag(
            "--base-url",
            true,
            "string",
            "API 基地址或完整识别地址。仅 HTTPS 或本机回环 HTTP。",
        ),
        schema_flag(
            "--api-key-stdin",
            false,
            "boolean",
            "仅从管道读取一行密钥，与 --api-key-env 互斥",
        ),
        schema_flag(
            "--api-key-env",
            false,
            "string",
            "读取指定环境变量作为密钥，不自动读取其他凭据",
        ),
        schema_flag("--json", false, "boolean", "输出单个 JSON 文档"),
        schema_flag("--help", false, "boolean", "查看帮助"),
    ];
    let (command, usage, description, example) = if listing {
        (
            MODELS,
            MODELS_USAGE,
            "向指定服务查询模型列表，不读取或发送图片。",
            "",
        )
    } else {
        flags.extend([
            schema_flag("--model", true, "string", "支持图片输入的模型 ID"),
            schema_flag(
                "--image",
                true,
                "path",
                "要发送的单张 PNG/JPEG/WebP 菜单图，最大 16 MiB",
            ),
            schema_flag("--count", true, "integer", "播放列表章节总数，1–500"),
        ]);
        (
            VISION,
            VISION_USAGE,
            "向指定服务发送重编码的单页菜单和章数，可能计费。仅返回候选，不写文件。",
            " --model deepseek-flash --image menu.png --count 12",
        )
    };
    schema_command_entry(
        command,
        usage,
        description,
        false,
        false,
        true,
        flags,
        vec![format!(
            "{program} {command} --protocol chat --base-url https://api.deepseek.com{example} --api-key-env DEEPSEEK_API_KEY --json"
        )],
    )
}

pub(super) fn schema(program: &str) -> [Value; 2] {
    [entry(program, true), entry(program, false)]
}

#[derive(Default)]
struct Options {
    protocol: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    image: Option<String>,
    count: Option<String>,
    key_env: Option<String>,
    key_stdin: bool,
    help: bool,
    json: bool,
}

fn parse(args: &[String], listing: bool) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut i = 0;
    while i < args.len() {
        let flag = &args[i];
        let (name, inline) = flag
            .split_once('=')
            .map_or((flag.as_str(), None), |(a, b)| (a, Some(b)));
        // Neither positional arguments nor malformed switches are echoed: either
        // could contain a mistakenly pasted secret, including --api-key=....
        let slot = match name {
            "--json" if inline.is_none() && !opts.json => {
                opts.json = true;
                None
            }
            "--help" | "-h" if inline.is_none() && !opts.help => {
                opts.help = true;
                None
            }
            "--api-key-stdin" if inline.is_none() && !opts.key_stdin => {
                opts.key_stdin = true;
                None
            }
            "--api-key-env" => Some(&mut opts.key_env),
            "--protocol" => Some(&mut opts.protocol),
            "--base-url" => Some(&mut opts.base_url),
            "--model" if !listing => Some(&mut opts.model),
            "--image" if !listing => Some(&mut opts.image),
            "--count" if !listing => Some(&mut opts.count),
            _ => return Err(format!("参数无效或重复。{KEY_HINT}")),
        };
        if let Some(slot) = slot {
            let value = ocr::take_value(args, &mut i, inline, &name[2..])
                .map_err(|_| format!("{name} 缺少值"))?;
            ocr::set_once(slot, value, &name[2..])?;
        }
        i += 1;
    }
    if opts.key_env.is_some() && opts.key_stdin {
        return Err("--api-key-env 与 --api-key-stdin 不能同时使用。".into());
    }
    Ok(opts)
}

fn read_key(options: &Options, stdin: Option<&str>) -> Result<Option<String>, &'static str> {
    let raw = if let Some(name) = &options.key_env {
        if name.len() > 256 || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            return Err(KEY_HINT);
        }
        std::env::var(name).map_err(|_| KEY_INVALID)?
    } else if options.key_stdin {
        if let Some(value) = stdin {
            value.to_owned()
        } else {
            if std::io::stdin().is_terminal() {
                return Err(KEY_HINT);
            }
            let mut input = String::new();
            std::io::stdin()
                .lock()
                .take(4099)
                .read_to_string(&mut input)
                .map_err(|_| KEY_INVALID)?;
            input
        }
    } else {
        return Ok(None);
    };
    let key = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(&raw);
    if key.is_empty() || key.len() > 4096 || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(KEY_INVALID);
    }
    Ok(Some(key.to_owned()))
}

pub(super) fn run(program: &str, name: &str, args: &[String], stdin: Option<&str>) -> CliOutcome {
    let listing = name == "ai-models";
    let command = if listing { MODELS } else { VISION };
    let json_mode = args_json_mode(args);
    let invalid = |message: &str| usage_error(program, command, json_mode, message);
    let failed = |message: &str| {
        command_failure(
            program,
            command,
            json_mode,
            ocr::exit_code_for_error(message),
            message,
        )
    };
    let opts = match parse(args, listing) {
        Ok(opts) => opts,
        Err(e) => return invalid(&e),
    };
    if opts.help {
        let info = entry(program, listing);
        let usage = if listing { MODELS_USAGE } else { VISION_USAGE };
        let description = info["description"].as_str().unwrap_or_default();
        return ocr::help_outcome(
            json_mode,
            format!("{program} {usage}\n{description}\n{PROTOCOL_HINT}\n{KEY_HINT}\n"),
            command,
            info,
        );
    }
    let protocol = match opts.protocol.as_deref() {
        Some("chat") => Protocol::Chat,
        Some("anthropic") => Protocol::Anthropic,
        Some("responses") => Protocol::Responses,
        _ => return invalid(PROTOCOL_HINT),
    };
    let Some(base_url) = opts.base_url.as_ref() else {
        return invalid("请提供 --base-url。");
    };
    let image = if listing {
        None
    } else {
        let (Some(image), Some(model), Some(count)) = (
            opts.image.as_deref(),
            opts.model.as_ref(),
            opts.count
                .as_deref()
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| (1..=500).contains(n)),
        ) else {
            return invalid("请提供 --model、--image 和 --count（1–500）。");
        };
        let path = match ocr::resolve_image_path(image) {
            Ok(path) => path,
            Err(e) => return invalid(&e),
        };
        let preview = match cli_vision_preview(&path) {
            Ok(data) => data,
            Err(e) => return failed(&e),
        };
        Some((model, preview, count))
    };
    let api_key = match read_key(&opts, stdin) {
        Ok(key) => key,
        Err(e) => return invalid(e),
    };
    let provider = Provider {
        protocol,
        base_url: base_url.to_owned(),
        api_key,
    };
    let result = match image {
        Some((model, preview, count)) => {
            vision::recognize(provider, model.to_owned(), preview, count).map(|page| json!(page))
        }
        None => vision::list_models(provider).map(|models| json!({"models":models})),
    };
    let mut data = match result {
        Ok(value) => value,
        Err(e) => return failed(&e),
    };
    if json_mode {
        ocr::annotate_success(&mut data, command);
        CliOutcome::ok(pretty_json(&data))
    } else {
        CliOutcome::ok(human(&data))
    }
}

fn human(data: &Value) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    if let Some(models) = data["models"].as_array() {
        for model in models {
            let capability = match model["imageInput"].as_bool() {
                Some(true) => "支持图片",
                Some(false) => "不支持图片",
                None => "未标明",
            };
            let _ = writeln!(
                text,
                "{}\t{capability}",
                model["id"].as_str().unwrap_or_default()
            );
        }
    } else if let Some(entries) = data["entries"].as_array() {
        if data["kind"] == "episodes" {
            text.push_str("选集菜单，集号不作为章节编号。\n");
        }
        for entry in entries {
            let label = entry["number"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_else(|| "—".into());
            let _ = writeln!(text, "{label}\t{}", entry["title"].as_str().unwrap_or("—"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{EXIT_OK, EXIT_USAGE};

    fn call(name: &str, flags: &str, input: Option<&str>) -> CliOutcome {
        let args: Vec<_> = flags
            .split_whitespace()
            .chain(["--json"])
            .map(str::to_owned)
            .collect();
        run("blushift-cli", name, &args, input)
    }

    #[test]
    fn discoverable_read_only_commands_have_secret_free_help() {
        for name in ["ai-ocr", "ai-models"] {
            let reply = call(name, "--help --api-key-stdin", Some("mock-credential"));
            assert_eq!(reply.exit_code, EXIT_OK);
            assert!(!reply.stdout.contains("mock-credential"));
            let data: Value = serde_json::from_str(&reply.stdout).unwrap();
            assert_eq!(data["help"]["name"], format!("chapter {name}"));
            assert_eq!(data["help"]["mutating"], false);
            assert_eq!(data["help"]["supports_stdin"], true);
        }
    }

    #[test]
    fn reject_ambiguous_key_sources_bad_protocol_and_extra_arguments_without_echoing() {
        for flags in [
            "--api-key=mock-credential",
            "--api-key mock-credential",
            "mock-credential",
            "--base-url --api-key=mock-credential",
            "--api-key-env FAKE --api-key-stdin",
            "--api-key-stdin=mock-credential",
            "--protocol chat --protocol anthropic",
            "--image test",
            "--model more",
            "--count 1",
        ] {
            let reply = call("ai-models", flags, Some("mock-credential"));
            assert_eq!(reply.exit_code, EXIT_USAGE);
            assert!(
                !reply.stdout.contains("mock-credential")
                    && !reply.stderr.contains("mock-credential")
            );
        }
        let flags = "--protocol chat --base-url https://example.invalid --api-key-stdin";
        for input in ["", "mock-credential\nother", "bad key"] {
            let reply = call("ai-models", flags, Some(input));
            assert_eq!(reply.exit_code, EXIT_USAGE);
            assert!(!reply.stdout.contains("mock-credential"));
        }
        for flags in [
            "",
            "--protocol unknown",
            "--protocol responses --base-url http://localhost --image none.png --count 0 --model test",
        ] {
            assert_eq!(call("ai-ocr", flags, None).exit_code, EXIT_USAGE);
        }
    }

    #[test]
    fn single_line_only_no_ambient_key_lookup() {
        let mut options = Options::default();
        assert_eq!(read_key(&options, Some("unused")).unwrap(), None);
        options.key_stdin = true;
        assert_eq!(
            read_key(&options, Some("mock-credential\r\n"))
                .unwrap()
                .as_deref(),
            Some("mock-credential")
        );
        assert!(read_key(&options, Some(&"x".repeat(4097))).is_err());
        assert!(read_key(&options, Some("one\ntwo")).is_err());
    }
}
