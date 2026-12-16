use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Once, mpsc};
use std::time::{Duration, Instant};

use blushift_core::cli::{schema_command_entry, schema_flag};
use serde_json::{Value, json};

use super::{
    CliOutcome, EXIT_EXPORT_FAILED, EXIT_OPERATION_FAILED, EXIT_SOURCE, EXIT_TOOL_MISSING,
    EXIT_USAGE, REPORT_SCHEMA_VERSION, args_json_mode, command_failure, error_code_from_message,
    pretty_json, usage_error,
};
use crate::deps::{
    CancelToken, downloader, env::ProbeEnv, installer::ComponentSource, manifest, playstation,
};
use crate::platforms::{ps_disc, ps3_workflow};
use crate::{commands, headless_runner};

const MAX_REQUEST_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    DiscProbe,
    DiscRun,
    InstallRedumper,
    Probe,
    Run,
}

impl Command {
    const ALL: [Self; 5] = [
        Self::DiscProbe,
        Self::DiscRun,
        Self::InstallRedumper,
        Self::Probe,
        Self::Run,
    ];

    fn is_run(self) -> bool {
        matches!(self, Self::DiscRun | Self::Run)
    }

    fn mutating(self) -> bool {
        self.is_run() || self == Self::InstallRedumper
    }

    fn domain(self) -> &'static str {
        match self {
            Self::DiscProbe | Self::DiscRun | Self::InstallRedumper => "PS",
            Self::Probe | Self::Run => "PS3",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::DiscProbe => "ps probe",
            Self::DiscRun => "ps run",
            Self::InstallRedumper => "ps install-redumper",
            Self::Probe => "ps3 probe",
            Self::Run => "ps3 run",
        }
    }

    fn usage(self) -> &'static str {
        match self {
            Self::DiscProbe => "ps probe --source PATH [--json]",
            Self::DiscRun => "ps run --request FILE|- [--dry-run] [--progress] [--json]",
            Self::InstallRedumper => {
                "ps install-redumper [--offline PATH] [--dry-run] [--progress] [--json]"
            }
            Self::Probe => "ps3 probe (--drive G | --source PATH) [--json]",
            Self::Run => "ps3 run --request FILE|- [--dry-run] [--progress] [--json]",
        }
    }
}

pub(super) fn run(program: &str, group: &str, args: &[String], stdin: Option<&str>) -> CliOutcome {
    let json_on_error = args_json_mode(args.split(|arg| arg == "--").next().unwrap_or_default());
    let (leading_json, args) = match args {
        [flag, rest @ ..] if flag == "--json" => (true, rest),
        _ => (false, args),
    };
    let command = match args.first().map(String::as_str) {
        Some("probe") if group == "ps" => Command::DiscProbe,
        Some("run") if group == "ps" => Command::DiscRun,
        Some("install-redumper") if group == "ps" => Command::InstallRedumper,
        Some("probe") if group == "ps3" => Command::Probe,
        Some("run") if group == "ps3" => Command::Run,
        None => return help(program, group, None, leading_json),
        Some("help" | "--help" | "-h")
            if args.len() == 1 || (!leading_json && args.len() == 2 && args[1] == "--json") =>
        {
            return help(program, group, None, json_on_error);
        }
        _ => {
            return usage_error(
                program,
                group,
                json_on_error,
                if group == "ps" {
                    "未知子命令，请指定 probe、run 或 install-redumper"
                } else {
                    "未知子命令，请指定 probe 或 run"
                },
            );
        }
    };
    let invalid = |message: &str| usage_error(program, command.name(), json_on_error, message);
    let options = match Options::parse(command, &args[1..], leading_json) {
        Ok(options) => options,
        Err(message) => return invalid(&message),
    };
    if options.help {
        return help(program, group, Some(command), options.json);
    }
    let result = match command {
        Command::DiscProbe => {
            let Some(path) = options.source else {
                return invalid("缺少 --source PATH");
            };
            ps_disc::probe(Path::new(path))
        }
        Command::InstallRedumper => execute(command, &options, |cancel, progress| {
            install_redumper(&options, cancel, progress)
        }),
        Command::Probe => {
            if options.drive.is_some() == options.source.is_some() {
                return invalid("必须且只能指定 --drive 或 --source 之一");
            }
            ps3_workflow::probe(options.drive, options.source.map(Path::new))
        }
        Command::Run | Command::DiscRun => {
            let Some(path) = options.request else {
                return invalid("缺少 --request FILE|-");
            };
            if command == Command::DiscRun {
                read_request(command.domain(), path, stdin).and_then(|request| {
                    execute(command, &options, |cancel, progress| {
                        ps_disc::run(request, options.dry_run, cancel, progress)
                    })
                })
            } else {
                read_request(command.domain(), path, stdin).and_then(|request| {
                    execute(command, &options, |cancel, progress| {
                        ps3_workflow::run(request, options.dry_run, cancel, progress)
                    })
                })
            }
        }
    };
    match result {
        Ok(mut data) => {
            if !options.json {
                return CliOutcome::ok(format!("{}\n{}", command.name(), pretty_json(&data)));
            }
            if !data.is_object() {
                data = json!({ "result": data });
            }
            data["ok"] = json!(true);
            data["schema_version"] = json!(REPORT_SCHEMA_VERSION);
            data["command"] = json!(command.name());
            if command.mutating() {
                data["dry_run"] = json!(options.dry_run);
                data["dryRun"] = json!(options.dry_run);
            }
            CliOutcome::ok(pretty_json(&data))
        }
        Err(message) => command_failure(
            program,
            command.name(),
            options.json,
            exit_code(command, &message),
            &message,
        ),
    }
}

#[derive(Default)]
struct Options<'a> {
    offline: Option<&'a str>,
    drive: Option<&'a str>,
    source: Option<&'a str>,
    request: Option<&'a str>,
    dry_run: bool,
    progress: bool,
    json: bool,
    help: bool,
}

impl<'a> Options<'a> {
    fn parse(command: Command, args: &'a [String], json: bool) -> Result<Self, String> {
        let mut options = Self {
            json,
            ..Self::default()
        };
        let mut args = args.iter().map(String::as_str);
        while let Some(token) = args.next() {
            let (flag, inline) = token
                .split_once('=')
                .map_or((token, None), |(flag, value)| (flag, Some(value)));
            let slot = match (command, flag) {
                (Command::InstallRedumper, "--offline") => &mut options.offline,
                (Command::Probe, "--drive") => &mut options.drive,
                (Command::Probe | Command::DiscProbe, "--source") => &mut options.source,
                (Command::Run | Command::DiscRun, "--request") => &mut options.request,
                _ => {
                    let present = match (command, flag) {
                        (_, "--dry-run") if command.mutating() => &mut options.dry_run,
                        (_, "--progress") if command.mutating() => &mut options.progress,
                        (_, "--json") => &mut options.json,
                        (_, "--help" | "-h") => &mut options.help,
                        _ => return Err(format!("未知参数 {token:?}")),
                    };
                    if inline.is_some() {
                        return Err(format!("参数 {flag} 不接受值"));
                    }
                    if std::mem::replace(present, true) {
                        return Err(format!("参数 {flag} 重复"));
                    }
                    continue;
                }
            };
            if slot.is_some() {
                return Err(format!("参数 {flag} 重复"));
            }
            let value = inline
                .or_else(|| {
                    args.next().filter(|value| {
                        !value.starts_with('-') || (flag == "--request" && *value == "-")
                    })
                })
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| format!("参数 {flag} 缺少值"))?;
            *slot = Some(value);
        }
        Ok(options)
    }
}

fn read_request<Request: serde::de::DeserializeOwned>(
    domain: &str,
    path: &str,
    stdin: Option<&str>,
) -> Result<Request, String> {
    if path == "-" {
        return match stdin {
            Some(text) => decode_request(domain, text.as_bytes()),
            None => decode_request(domain, io::stdin().lock()),
        };
    }
    if !crate::platforms::local_path_syntax(Path::new(path)) {
        return Err(format!(
            "[{domain}_REQUEST_INVALID] --request 需要本机普通文件的路径或 -"
        ));
    }
    let io_error = |error| format!("[{domain}_REQUEST_IO] 无法读取请求文件 {path:?}：{error}");
    let metadata = fs::metadata(path).map_err(io_error)?;
    if !metadata.is_file() {
        return Err(format!(
            "[{domain}_REQUEST_IO] 请求路径 {path:?} 不是普通文件"
        ));
    }
    if metadata.len() > MAX_REQUEST_BYTES {
        return Err(request_too_large(domain));
    }
    decode_request(domain, File::open(path).map_err(io_error)?)
}

fn request_too_large(domain: &str) -> String {
    format!("[{domain}_REQUEST_TOO_LARGE] 请求超过 {MAX_REQUEST_BYTES} 字节上限")
}

fn decode_request<Request: serde::de::DeserializeOwned>(
    domain: &str,
    reader: impl Read,
) -> Result<Request, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("[{domain}_REQUEST_IO] 读取请求失败：{error}"))?;
    if bytes.len() as u64 > MAX_REQUEST_BYTES {
        return Err(request_too_large(domain));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("[{domain}_REQUEST_INVALID] 请求必须使用 UTF-8"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !text.trim_start().starts_with('{') {
        return Err(format!("[{domain}_REQUEST_INVALID] 请求必须是 JSON 对象"));
    }
    serde_json::from_str(text)
        .map_err(|error| format!("[{domain}_REQUEST_INVALID] 请求 JSON 无效：{error}"))
}

fn install_redumper(
    options: &Options<'_>,
    cancel: &Arc<CancelToken>,
    progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<Value, String> {
    let spec = playstation::spec(manifest::REDUMPER_ID)?;
    let binary = manifest::REDUMPER_EXE;
    let env = ProbeEnv::from_process();
    let root = env
        .deps_root()
        .filter(|path| path.is_absolute())
        .ok_or("[ENV_UNAVAILABLE] 无法确定依赖目录，请检查 LOCALAPPDATA 或 XDG_DATA_HOME")?;
    let offline = options
        .offline
        .map(commands::validate_offline_zip_path)
        .transpose()?;
    let target = spec.target_dir(&root).join(binary);
    let mut report = json!({
        "componentId": spec.id, "version": spec.version, "targetPath": target,
        "archiveBytes": spec.size, "archiveSha256": spec.sha256,
        "cliSha256": spec.pinned_binaries.get(binary), "offline": offline.is_some(),
        "archiveUrl": spec.primary_url(),
    });
    if options.dry_run {
        if let Some(path) = offline {
            downloader::verify_file(&path, spec.size, spec.sha256.as_deref())
                .map_err(|error| format!("[VERIFY_FAILED] {error}"))?;
        }
        let found = playstation::resolve(&env, &spec);
        report["ready"] = json!(found.is_some());
        if let Some((path, digest)) = found {
            report["path"] = json!(path);
            report["cliSha256"] = json!(digest);
        } else {
            report["path"] = Value::Null;
        }
    } else {
        let source = offline
            .as_deref()
            .map_or(ComponentSource::Online, ComponentSource::Offline);
        let installed = commands::run_component_install(
            &downloader::UreqFetcher::new(),
            &root,
            &spec,
            source,
            offline.is_some(),
            Some(Arc::clone(cancel)),
            &mut |event| {
                let phase = json!(event.phase);
                progress(
                    phase.as_str().unwrap_or("install"),
                    event.downloaded.unwrap_or(0),
                    event.total.unwrap_or(0),
                );
            },
        )
        .map_err(|failure| failure.message)?;
        report["ready"] = json!(true);
        report["path"] = json!(installed.target.join(binary));
        report["cliSha256"] = json!(
            playstation::verify(&installed.target, &spec)
                .map_err(|error| format!("[VERIFY_FAILED] {error}"))?
        );
        report["alreadyInstalled"] = json!(installed.already_installed);
    }
    Ok(report)
}

fn execute(
    command: Command,
    options: &Options<'_>,
    run: impl FnOnce(&Arc<CancelToken>, &mut dyn FnMut(&str, u64, u64)) -> Result<Value, String>,
) -> Result<Value, String> {
    let cancel = Arc::new(CancelToken::new());
    if options.dry_run {
        return run(&cancel, &mut |_, _, _| {});
    }
    static SIGNAL_HANDLERS: Once = Once::new();
    SIGNAL_HANDLERS.call_once(headless_runner::install_signal_handlers);
    if headless_runner::stop_requested() {
        cancel.cancel();
    }
    let mut last_progress: Option<(String, Instant)> = None;
    let mut progress = |phase: &str, done: u64, total: u64| {
        if !options.progress
            || (done != total
                && last_progress.as_ref().is_some_and(|(previous, at)| {
                    previous == phase && at.elapsed() < Duration::from_secs(1)
                }))
        {
            return;
        }
        last_progress = Some((phase.to_owned(), Instant::now()));
        let event = json!({
            "schema_version": REPORT_SCHEMA_VERSION, "command": command.name(),
            "event": "progress", "phase": phase, "done": done, "total": total,
        });
        let _ = writeln!(io::stderr().lock(), "{event}");
    };
    std::thread::scope(|scope| {
        let (finished, receiver) = mpsc::channel::<()>();
        let stop = &cancel;
        std::thread::Builder::new()
            .spawn_scoped(scope, move || {
                while !headless_runner::stop_requested() {
                    if !matches!(
                        receiver.recv_timeout(Duration::from_millis(100)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        return;
                    }
                }
                stop.cancel();
            })
            .map_err(|error| {
                format!(
                    "[{}_INTERNAL_ERROR] 无法监听取消信号：{error}",
                    command.domain()
                )
            })?;
        let result = run(&cancel, &mut progress);
        drop(finished);
        result
    })
}

fn exit_code(command: Command, message: &str) -> i32 {
    match error_code_from_message(message).as_str() {
        "OFFLINE_ZIP_INVALID" => EXIT_USAGE,
        "VERIFY_FAILED" => EXIT_SOURCE,
        "PS_REQUEST_INVALID" | "PS_REQUEST_TOO_LARGE" | "PS_CONFIRM_REQUIRED" => EXIT_USAGE,
        "PS_REQUEST_IO" | "PS_SOURCE_INVALID" | "PS_DRIVE_INVALID" | "PS_DRIVE_BUSY"
        | "PS_DRIVE_TIMEOUT" => EXIT_SOURCE,
        "PS_OUTPUT_IO" | "PS_BACKUP_INVALID" => EXIT_EXPORT_FAILED,
        "PS3_REQUEST_INVALID"
        | "PS3_REQUEST_TOO_LARGE"
        | "PS3_DRIVE_INVALID"
        | "PS3_RAW_INVALID_TITLE_ID"
        | "PS3_RAW_INVALID_OUTPUT"
        | "PS3_DECRYPT_INVALID_INPUT"
        | "PS3_EXPORT_INVALID_INPUT"
        | "PS3_TITLE_ID_INVALID"
        | "PS3_LEGAL_CONFIRM_REQUIRED"
        | "PS3_DECRYPT_DISABLED"
        | "PS3_DKEY_INVALID" => EXIT_USAGE,
        "PS_TOOL_MISSING" => EXIT_TOOL_MISSING,
        "PS3_REQUEST_IO"
        | "PS3_DKEY_UNREADABLE"
        | "PS3_KEY_PROBE"
        | "PS3_KEY_NOT_FOUND"
        | "PS3_KEY_DIRECTORY"
        | "PS3_KEY_LIMIT"
        | "PS3_NO_MEDIA"
        | "PS3_PROBE_NOT_PS3"
        | "PS3_RAW_INVALID_SIZE"
        | "PS3_RAW_TITLE_MISMATCH"
        | "PS3_RAW_SHORT_READ"
        | "PS3_RAW_READ_ERRORS"
        | "PS3_EXPORT_NOT_PS3_UDF"
        | "PS3_METADATA_INVALID"
        | "PS3_PROBE_DRIVE_UNSUPPORTED"
        | "PS3_TITLE_MISMATCH" => EXIT_SOURCE,
        "PLATFORM_IO" | "PLATFORM_BUSY" | "PS3_PROBE_NO_MEDIA" => EXIT_SOURCE,
        code if code.starts_with("PS3_DRIVE_") || code.starts_with("PS3_SOURCE_") => EXIT_SOURCE,
        "PS3_OUTPUT_IO" => EXIT_EXPORT_FAILED,
        code if code.ends_with("_CANCELLED") => EXIT_OPERATION_FAILED,
        code if code.starts_with("PS3_EXPORT_")
            || code.starts_with("PS3_DECRYPT_")
            || code.starts_with("PS3_RAW_OUTPUT_") =>
        {
            EXIT_EXPORT_FAILED
        }
        _ if !command.mutating() => EXIT_SOURCE,
        _ => EXIT_OPERATION_FAILED,
    }
}

pub(super) fn usage(program: &str) -> String {
    Command::ALL
        .iter()
        .map(|command| format!("{program} {}\n", command.usage()))
        .collect()
}

fn help(program: &str, group: &str, command: Option<Command>, json_mode: bool) -> CliOutcome {
    let group_help = || {
        let title = if group == "ps" {
            "PS1 / PS2 镜像识别与光盘备份"
        } else {
            "PS3 光盘备份、解密与导出"
        };
        let mut text = format!("{title}\n");
        for entry in Command::ALL
            .iter()
            .filter(|entry| entry.name().split(' ').next() == Some(group))
        {
            text.push_str(&format!("{program} {}\n", entry.usage()));
        }
        text
    };
    if json_mode {
        return CliOutcome::ok(pretty_json(&json!({
            "ok": true,
            "schema_version": REPORT_SCHEMA_VERSION,
            "command": command.map(Command::name).unwrap_or(group),
            "help": command.map_or_else(|| json!(group_help()), |command| schema_entry(program, command)),
        })));
    }
    let Some(command) = command else {
        return CliOutcome::ok(group_help());
    };
    let entry = schema_entry(program, command);
    let mut text = format!(
        "{program} {}\n\n{}\n",
        command.usage(),
        entry["description"].as_str().unwrap()
    );
    for flag in entry["flags"].as_array().unwrap() {
        text.push_str(&format!(
            "  {}  {}\n",
            flag["name"].as_str().unwrap(),
            flag["description"].as_str().unwrap()
        ));
    }
    if command.is_run() {
        let input = &entry["input_schema"];
        text.push_str(&format!(
            "\n{}\n\n预演请求示例：\n{}",
            input["description"].as_str().unwrap(),
            pretty_json(&input["examples"][0])
        ));
    }
    CliOutcome::ok(text)
}

pub(super) fn schema(program: &str) -> Vec<Value> {
    Command::ALL
        .into_iter()
        .map(|command| schema_entry(program, command))
        .collect()
}

fn schema_entry(program: &str, command: Command) -> Value {
    let (description, mut flags, example) = match command {
        Command::DiscProbe => (
            "离线识别 PS1 / PS2 镜像，核对启动文件及可执行头；不调用外部工具。",
            vec![schema_flag(
                "--source",
                true,
                "path",
                "本机 ISO、单轨 BIN 或 CUE 绝对路径。",
            )],
            if cfg!(windows) {
                r"ps probe --source C:\Rips\disc.cue --json"
            } else {
                "ps probe --source /srv/rips/disc.cue --json"
            },
        ),
        Command::InstallRedumper => (
            "安装或修复固定版 redumper，校验官方包和程序摘要，不读盘。Ctrl+C 请求取消。",
            vec![
                schema_flag(
                    "--offline",
                    false,
                    "path",
                    "使用官方离线包绝对路径，不联网。",
                ),
                schema_flag(
                    "--dry-run",
                    false,
                    "boolean",
                    "报告版本、摘要和可用状态；核验指定离线包，不联网、不写入。",
                ),
                schema_flag(
                    "--progress",
                    false,
                    "boolean",
                    "实际安装时向 stderr 输出 JSONL 进度。",
                ),
            ],
            "ps install-redumper --dry-run --json",
        ),
        Command::Probe => (
            "只读探测显式指定的 PS3 光驱、镜像或目录。--drive 和 --source 必须二选一。",
            vec![
                schema_flag(
                    "--drive",
                    false,
                    "string",
                    "Windows 盘符（如 G）或 Linux 光驱（如 /dev/sr0）。",
                ),
                schema_flag("--source", false, "path", "本地 ISO 文件或游戏目录。"),
            ],
            "ps3 probe --source game.iso --json",
        ),
        Command::Run | Command::DiscRun => (
            if command == Command::DiscRun {
                "用 redumper 从光驱备份一张 PS1 或 PS2 原盘。Ctrl+C 请求取消。"
            } else {
                "备份 PS3 原盘、解密镜像或导出游戏文件。Ctrl+C 请求取消。"
            },
            vec![
                schema_flag(
                    "--request",
                    true,
                    "json_file_or_stdin",
                    &format!("UTF-8 JSON 请求文件或 -（stdin），最多 {MAX_REQUEST_BYTES} 字节。"),
                ),
                schema_flag(
                    "--dry-run",
                    false,
                    "boolean",
                    "预演只读本地文件，不读光驱、不联网、不写输出。",
                ),
                schema_flag(
                    "--progress",
                    false,
                    "boolean",
                    "实际执行时向 stderr 输出 JSONL 进度。",
                ),
            ],
            if command == Command::DiscRun {
                "ps run --request - --dry-run --json"
            } else {
                "ps3 run --request - --dry-run --progress --json"
            },
        ),
    };
    flags.push(schema_flag(
        "--json",
        false,
        "boolean",
        "stdout 输出一个 JSON 文档。",
    ));
    flags.push(schema_flag("--help", false, "boolean", "显示帮助（-h）。"));
    let mutating = command.mutating();
    let mut entry = schema_command_entry(
        command.name(),
        command.usage(),
        description,
        mutating,
        mutating,
        command.is_run(),
        flags,
        vec![format!("{program} {example}")],
    );
    if command.is_run() {
        entry["input_schema"] = if command == Command::DiscRun {
            disc_input_schema()
        } else {
            input_schema()
        };
    }
    if mutating {
        entry["output"] = json!({
            "progress": {
                "stream": "stderr", "format": "jsonl", "event": "progress",
                "fields": ["schema_version", "command", "event", "phase", "done", "total"],
            },
        });
    }
    entry
}

pub(super) fn disc_input_schema() -> Value {
    let (drive, output) = if cfg!(windows) {
        ("G:", r"C:\Rips\ps-game")
    } else {
        ("/dev/sr0", "/srv/rips/ps-game")
    };
    json!({
        "type":"object", "max_bytes":MAX_REQUEST_BYTES, "additionalProperties":false,
        "description":"仅支持从光驱执行 raw 备份。outputDir 必须是尚不存在的绝对路径，父目录须已存在。省略 redumperPath 时使用托管版本，缺失时须显式设置 allowDownloads=true 才会安装。预演后请独立核对 redumper.sha256，实际执行须指定 approvedRedumperSha256 和 confirmOwnedDisc=true。备份完成后核对平台和盘号。",
        "required":["action", "drive", "outputDir"],
        "properties":{
            "action":{"type":"string", "enum":["raw"]}, "drive":{"type":"string"},
            "outputDir":{"type":"string"}, "waitForDiscSeconds":{"type":"integer", "minimum":1, "maximum":86400},
            "expectedPlatform":{"enum":["ps1", "ps2"]}, "expectedTitleId":{"type":"string", "pattern":"^[A-Za-z]{4}-[0-9]{5}$"},
            "redumperPath":{"type":"string","description":"可选，自备 redumper 绝对路径。省略时使用托管版本。"},
            "approvedRedumperSha256":{"type":"string", "pattern":"^[0-9a-fA-F]{64}$"},
            "allowDownloads":{"type":"boolean", "default":false}, "confirmOwnedDisc":{"type":"boolean", "default":false}
        },
        "examples":[{"action":"raw", "drive":drive, "outputDir":output}]
    })
}

pub(super) fn input_schema() -> Value {
    let (drive, output) = if cfg!(windows) {
        ("G", r"C:\Rips\ps3-game")
    } else {
        ("/dev/sr0", "/srv/rips/ps3-game")
    };
    let properties = json!({
        "action": { "type": "string", "enum": ["raw", "decrypt", "export"] },
        "outputDir": { "type": "string", "description": "输出新目录的绝对路径。" },
        "drive": { "type": "string", "examples": [drive] },
        "sourcePath": { "type": "string", "description": "ISO 文件或游戏目录。" },
        "waitForDiscSeconds": { "type": "integer", "minimum": 1, "maximum": 4294967295u64 },
        "expectedTitleId": { "type": "string" },
        "confirmOwnedDisc": { "type": "boolean", "default": false },
        "dkeyPath": { "type": "string", "description": "仅使用指定的本地密钥文件，跳过自动匹配。须为绝对路径，不接受内联密钥。" },
        "dkeyDir": { "type": "string", "description": "先查本地目录内的 .dkey、.key 和最新的 Sony Disc Keys ZIP，再查内置库。仅接受绝对路径。" },
        "useRedump": { "type": "boolean", "default": false, "description": "仅在本地目录及内置库均未命中时，允许通过明文 HTTP 获取 Redump 整库。仅在本机验证，不上传盘号，不保存下载内容。" },
        "decryptBeforeExport": { "type": "boolean", "default": false, "description": "导出前先解密光驱或 ISO，默认离线匹配。指定密钥来源的旧版 export 请求仍会先解密。" },
        "allowDecrypt": { "type": "boolean", "default": false },
    });
    json!({
        "type": "object",
        "max_bytes": MAX_REQUEST_BYTES,
        "additionalProperties": false,
        "required": ["action", "outputDir"],
        "oneOf": [{ "required": ["drive"] }, { "required": ["sourcePath"] }],
        "description": "action 为 raw（仅 drive）、decrypt（光驱或 ISO）或 export。outputDir 必须是尚不存在的绝对目录。drive 与 sourcePath 二选一，仅 drive 可设置 waitForDiscSeconds。\n实际执行须 confirmOwnedDisc=true。decrypt 默认使用内置密钥库离线匹配。export 指定 decryptBeforeExport=true 或密钥来源时先解密。解密实跑另须 allowDecrypt=true。目录源只支持明文导出。预演不访问光驱、密钥或网络，不写输出。",
        "properties": properties,
        "allOf": [
            { "if": { "properties": { "action": { "const": "raw" } } }, "then": { "required": ["drive"], "not": { "anyOf": [{"required": ["dkeyPath"]}, {"required": ["dkeyDir"]}] }, "properties": {"useRedump": {"const": false}, "allowDecrypt": {"const": false}} } },
            { "if": { "required": ["decryptBeforeExport"], "properties": {"decryptBeforeExport": {"const": true}} }, "then": { "properties": {"action": {"const": "export"}} } },
            { "if": { "required": ["allowDecrypt"], "properties": {"allowDecrypt": {"const": true}, "action": {"const": "export"}} }, "then": { "anyOf": [{"required": ["decryptBeforeExport"], "properties": {"decryptBeforeExport": {"const": true}}}, {"required": ["dkeyPath"]}, {"required": ["dkeyDir"]}, {"required": ["useRedump"], "properties": {"useRedump": {"const": true}}}] } },
            { "if": { "required": ["dkeyPath"] }, "then": { "not": { "required": ["dkeyDir"] }, "properties": {"useRedump": {"const": false}} } },
            { "if": { "required": ["waitForDiscSeconds"] }, "then": { "required": ["drive"] } },
        ],
        "examples": [
            {"action": "raw", "drive": drive, "outputDir": output},
            {"action": "decrypt", "drive": drive, "outputDir": output},
            {"action": "export", "drive": drive, "outputDir": output}
        ],
    })
}
