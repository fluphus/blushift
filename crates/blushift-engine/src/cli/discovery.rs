use std::collections::BTreeSet;

use serde_json::{Value, json};

use blushift_core::cli::{self as core_cli, schema_command_entry, schema_flag};

use super::{
    CliContext, CliOutcome, EXIT_OK, REPORT_SCHEMA_VERSION, args_json_mode, cd_rip, ocr,
    pretty_json, requests_json,
};
use crate::headless_runner::{HeadlessEntryMode, MAX_CYCLES_LIMIT};

pub(super) fn run_schema(args: &[String], context: &CliContext) -> CliOutcome {
    let mut outcome = core_cli::run(args, context);
    if outcome.exit_code == EXIT_OK
        && let Ok(mut schema) = serde_json::from_str::<Value>(&outcome.stdout)
    {
        extend_schema(&context.program_name, &mut schema);
        outcome.stdout = pretty_json(&schema);
    }
    outcome
}

pub(super) fn run_capabilities(args: &[String], context: &CliContext) -> CliOutcome {
    // Keep option and help validation in the core parser. Its JSON also supplies the registry
    // fields used to describe capabilities shared with the other hosts.
    let json_output = requests_json(args);
    let mut outcome = if json_output {
        core_cli::run(args, context)
    } else {
        let mut json_args = args.to_vec();
        json_args.insert(1, "--json".to_string());
        core_cli::run(&json_args, context)
    };
    if outcome.exit_code != EXIT_OK {
        if !args_json_mode(args) {
            outcome.stdout.clear();
        }
        return outcome;
    }
    let Ok(mut capabilities) = serde_json::from_str::<Value>(&outcome.stdout) else {
        return outcome;
    };
    let mut schema = core_cli::schema_document(&context.program_name);
    extend_schema(&context.program_name, &mut schema);
    let cli_commands = schema["commands"].as_array().expect("core CLI commands");
    let commands = capabilities["commands"]
        .as_object_mut()
        .expect("core capability registry");
    for entry in cli_commands {
        let name = entry["name"].as_str().expect("CLI command name");
        let id = name.replace([' ', '-'], "_");
        let registry_id = match name {
            "drives" => "disc_list_drives",
            "history" => "capture_history_list",
            "history check" => "capture_history_check",
            "history forget" => "capture_history_forget",
            "history write-nfos" => "capture_history_write_nfos",
            "automation settings" => "headless_settings_get",
            "automation configure" => "headless_settings_set",
            "automation status" => "headless_status",
            "automation run" => "headless_run_now",
            "automation cancel" => "headless_cancel",
            "automation resolve" => "headless_resolve_review",
            "episodes search" => "tmdb_tv_search",
            "episodes seasons" => "tmdb_tv_details",
            "episodes list" => "tmdb_tv_season",
            "disc probe" => "disc_probe_drive",
            "disc titles" => "disc_list_titles",
            "disc rip" => "makemkv_rip_start",
            "disc backup" => "makemkv_backup_start",
            "cd probe" => "cd_probe_toc",
            "cd rip" => "cd_rip_start",
            "chapter ocr-status" => "chapter_ocr_engine_status",
            "split" => "chapter_mkv_split",
            "capabilities" => "host_capabilities",
            _ => id.as_str(),
        };
        let registered = commands.get(registry_id);
        let group = registered
            .and_then(|row| row["group"].as_str())
            .unwrap_or(match name {
                "serve" | "daemon" | "automation policy" => "headless",
                "chapter review" => "chapter",
                "episodes match" => "metadata",
                "ps probe" | "ps run" | "ps install-redumper" => "ps",
                "ps3 probe" | "ps3 run" => "ps3",
                _ => "app",
            });
        let row = json!({
            "id": id,
            "group": if name.starts_with("episodes ") {"metadata"}else{group},
            "available": true,
            "cliCommand": name,
            "mutating": entry["mutating"],
            "confirmRequired": name == "automation policy" || (matches!(group, "ps" | "ps3") && entry["mutating"] == true) || registered.is_some_and(|row| row["confirmRequired"] == true),
            "unavailableReason": null,
            "supportsDryRun": entry["supports_dry_run"],
            "supportsStdin": entry["supports_stdin"],
            "requiresLocalWebUi": entry["requires_local_webui"] == true,
        });
        if registry_id != id {
            let mut alias = row.clone();
            alias["id"] = json!(registry_id);
            alias["group"] = json!(group);
            commands.insert(registry_id.to_string(), alias);
        }
        if let Some(alias_id) = match name {
            "episodes search" => Some("bgm_search"),
            "episodes list" => Some("bgm_episodes"),
            _ => None,
        } {
            let mut alias = row.clone();
            alias["group"] = json!("bgm");
            alias["id"] = json!(alias_id);
            commands.insert(alias_id.to_string(), alias);
        }
        commands.insert(id, row);
    }
    capabilities["availabilityScope"] =
        json!("available 表示 CLI 入口可调用。工具、OCR 模型和硬件状态由相应命令在运行时检查。");
    outcome.stdout = if json_output {
        pretty_json(&capabilities)
    } else {
        capabilities_human(&capabilities)
    };
    outcome
}

fn capabilities_human(capabilities: &Value) -> String {
    let names: BTreeSet<&str> = capabilities["commands"]
        .as_object()
        .expect("capability registry")
        .values()
        .filter_map(|row| row["cliCommand"].as_str())
        .collect();
    let features = capabilities["features"]
        .as_object()
        .expect("feature flags")
        .iter()
        .map(|(name, enabled)| format!("{name}={enabled}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "宿主：{}\n可用命令（{}）：{}\n特性：{features}\n",
        capabilities["host"].as_str().expect("CLI host"),
        names.len(),
        names.into_iter().collect::<Vec<_>>().join(", ")
    )
}

fn extend_schema(program: &str, schema: &mut Value) {
    let commands = schema["commands"]
        .as_array_mut()
        .expect("core CLI commands");
    let config = commands
        .iter_mut()
        .find(|entry| entry["name"] == "config validate")
        .expect("core config validate command");
    let version = blushift_core::headless::HEADLESS_SCHEMA_VERSION;
    config["settings_schema_version"] = json!(version);
    config["description"] = json!(format!(
        "以 daemon/serve --config 的规则只读校验 headless-settings.json。\
         schemaVersion 可省略，显式版本须为整数 {version}，也接受字段名 version。\
         warnings 列出可修复和弃用字段，normalized 为遮蔽 webhookUrl 的规范化预览。"
    ));
    config["examples"] = json!([
        format!("{program} config validate --file headless-settings.json --json"),
        format!("{program} config validate --file - --json"),
    ]);

    let rip = commands
        .iter_mut()
        .find(|entry| entry["name"] == "rip")
        .expect("core rip command");
    rip["description"] = json!(
        "调用 MakeMKV 将 ISO 或目录来源导出为 MKV 并写入输出目录。\
         --dry-run 返回计划。iso:/file: 来源仅支持 mkv，建立 backup 计划时返回退出码 7。"
    );
    let rip_usage = rip["usage"].as_str().expect("rip usage");
    let export_usage = rip_usage.replacen("rip ", "export ", 1);
    let rip_flags = rip["flags"].clone();
    let export = commands
        .iter_mut()
        .find(|entry| entry["name"] == "export")
        .expect("core export command");
    export["usage"] = json!(export_usage);
    export["flags"] = rip_flags;
    let scan = commands
        .iter_mut()
        .find(|entry| entry["name"] == "chapter scan")
        .expect("core chapter scan command");
    let extra = " 也支持本机 MKV 内嵌章节和章名。读取 MKV 时省略 --mpls。";
    scan["description"] = json!(format!(
        "{}{extra}",
        scan["description"].as_str().unwrap_or("")
    ));
    if let Some(flags) = scan["flags"].as_array_mut() {
        for flag in flags.iter_mut().filter(|flag| flag["name"] == "--source") {
            flag["description"] = json!(format!(
                "{}{extra}",
                flag["description"].as_str().unwrap_or("")
            ));
        }
    }
    if let Some(examples) = scan["examples"].as_array_mut() {
        examples.push(json!(format!(
            "{program} chapter scan --source /media/show.mkv --for-split --json"
        )));
    }
    commands.extend(engine_commands(program));
    commands.extend(super::control::schema(program));
    let control_inputs: Vec<_> = commands
        .iter()
        .filter(|entry| {
            matches!(
                entry["name"].as_str(),
                Some(
                    "history check"
                        | "history write-nfos"
                        | "automation configure"
                        | "episodes match"
                )
            )
        })
        .map(|entry| {
            (
                entry["name"].as_str().unwrap().replace([' ', '-'], "_"),
                entry["input_schema"].clone(),
            )
        })
        .collect();
    let cd_request_schema = commands
        .iter()
        .find(|entry| entry["name"] == "cd rip")
        .and_then(|entry| entry.get("input_schema"))
        .expect("CD rip request schema")
        .clone();

    for (name, input) in control_inputs {
        schema["input_schemas"][name] = input;
    }
    schema["input_schemas"]["cd_rip_request"] = cd_request_schema;
    schema["input_schemas"]["ps_run_request"] = super::playstation::disc_input_schema();
    schema["input_schemas"]["ps3_run_request"] = super::playstation::input_schema();
    schema["json_contract"]["help"] = json!({
        "ok": true,
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": "<command>",
        "help": "<help text or command schema>",
    });
    schema["json_contract"]["version"] = json!({
        "ok": true,
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": "<command>",
        "program": "<program>",
        "version": "<version>",
        "text": "<human-readable version>",
    });
    schema["exit_codes"]["3"] = json!("来源、光驱、Headless 配置读取或服务启动错误");
    schema["exit_codes"]["4"] = json!("所需外部工具或 OCR 后端不可用");
}

fn engine_commands(program: &str) -> Vec<Value> {
    let mut commands = vec![
        headless_command(program, HeadlessEntryMode::Serve),
        headless_command(program, HeadlessEntryMode::Daemon),
        schema_command_entry(
            "drives",
            "drives [--json]",
            "只读枚举本机光驱、policyKey、可用的硬件身份和卷摘要。跳过直接 SCSI 查询和光盘内容探测。",
            false,
            false,
            false,
            vec![json_flag(), help_flag()],
            vec![format!("{program} drives --json")],
        ),
        schema_command_entry(
            "history",
            "history [--json]",
            "读取本机最近的抓取记录。无需插盘，不检查输出文件。",
            false,
            false,
            false,
            vec![json_flag(), help_flag()],
            vec![format!("{program} history --json")],
        ),
        schema_command_entry(
            "cd probe",
            "cd probe --drive <D|/dev/sr0> [--json]",
            "只读查询指定光驱的 Audio CD TOC、驱动器身份和读偏移建议。",
            false,
            false,
            false,
            vec![
                schema_flag(
                    "--drive",
                    true,
                    "string",
                    "显式指定 Windows 盘符或 Linux 光驱设备路径",
                ),
                json_flag(),
                help_flag(),
            ],
            vec![format!("{program} cd probe --drive /dev/sr0 --json")],
        ),
        schema_command_entry(
            "help",
            "(--help | -h | help) [--json]",
            "显示统一 CLI 帮助。",
            false,
            false,
            false,
            vec![help_flag(), json_flag()],
            vec![format!("{program} --help --json")],
        ),
        schema_command_entry(
            "version",
            "(--version | -V | version) [--json]",
            "报告 CLI 版本并退出。",
            false,
            false,
            false,
            vec![version_flag(), json_flag()],
            vec![format!("{program} --version --json")],
        ),
    ];
    commands.extend(super::disc::schema(program));
    commands.extend(super::playstation::schema(program));
    commands.extend(ocr::schema(program));
    commands.extend(super::chapter_ai::schema(program));
    commands.push(super::chapter_review::schema(program));
    commands.push(cd_rip::schema(program));
    commands
}

fn headless_command(program: &str, mode: HeadlessEntryMode) -> Value {
    let command = mode.as_str();
    let mut flags = vec![
        schema_flag(
            "--config",
            false,
            "path",
            "显式读取 Headless V2 配置文件，优先于 BLUSHIFT_HEADLESS_CONFIG",
        ),
        schema_flag(
            "--bind",
            false,
            "enum",
            "覆盖 WebUI 的 local|lan|public 绑定模式。初始默认 local",
        ),
        schema_flag(
            "--port",
            false,
            "integer",
            "WebUI 监听端口，范围 1024..=65535",
        ),
        schema_flag("--web-dir", false, "path", "使用外部 WebUI 资源目录"),
        schema_flag("--no-webui", false, "boolean", "禁用 WebUI"),
        schema_flag(
            "--once",
            false,
            "boolean",
            "扫描并决策一次后退出。真实模式可登记任务，且优先于 --max-cycles",
        ),
        schema_flag(
            "--max-cycles",
            false,
            "integer",
            &format!("运行指定轮询周期后退出，范围 1..={MAX_CYCLES_LIMIT}"),
        ),
        schema_flag(
            "--dry-run",
            false,
            "boolean",
            "禁用真实抓取和 WebUI 写请求。与 --once 组合时只读扫描光驱并规划，\
             与 --max-cycles 组合时执行无光驱和 WebUI 的有界轮询。显式 --log-file 仍写日志。",
        ),
        schema_flag("--log-file", false, "path", "追加写入额外日志文件"),
        schema_flag("--verbose", false, "boolean", "输出调试日志"),
        schema_flag(
            "--force-gui",
            false,
            "boolean",
            "接受桌面入口的兼容标记，仍使用无头入口",
        ),
        json_flag(),
        help_flag(),
        version_flag(),
    ];
    let no_daemon = if mode == HeadlessEntryMode::Serve {
        flags.push(schema_flag(
            "--no-daemon",
            false,
            "boolean",
            "只启动 WebUI；与 --once 互斥",
        ));
        " [--no-daemon]"
    } else {
        ""
    };
    schema_command_entry(
        command,
        &format!(
            "{command} [--config PATH] [--bind local|lan|public] [--port N] [--web-dir DIR] \
             [--no-webui]{no_daemon} [--once] [--max-cycles N] [--dry-run] [--log-file PATH] \
             [--verbose] [--force-gui] [--json] [--help|--version]"
        ),
        "运行 Headless V2，默认启用 WebUI。真实模式可依配置执行自动备份、导出、抓轨、弹仓和 Webhook。\
         --once 禁用 WebUI。与 --dry-run 组合可预览计划。",
        true,
        true,
        false,
        flags,
        vec![
            format!("{program} {command} --config headless.json --once --dry-run --json"),
            format!("{program} {command} --max-cycles 1 --dry-run --json"),
        ],
    )
}

fn json_flag() -> Value {
    schema_flag("--json", false, "boolean", "stdout 输出一个 JSON 文档")
}

fn help_flag() -> Value {
    schema_flag("--help", false, "boolean", "显示帮助。可与 --json 组合")
}

fn version_flag() -> Value {
    schema_flag(
        "--version",
        false,
        "boolean",
        "显示版本。别名 -V，可与 --json 组合",
    )
}
