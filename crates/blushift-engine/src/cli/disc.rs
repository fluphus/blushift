//! Non-interactive commands for one explicitly selected physical optical drive.

use std::path::{Component, Path};
use std::time::Duration;

use blushift_core::cli::{schema_command_entry, schema_flag};
use serde_json::{Value, json};

use super::{CliOutcome, REPORT_SCHEMA_VERSION, args_json_mode, pretty_json, usage_error};

mod live;

const MAX_TIMEOUT_SECONDS: u64 = 24 * 60 * 60;
const MAX_TITLE_IDS: usize = 512;
const DRIVE_FORMS: &str = "Windows 盘符（如 F:）或 Linux 光驱设备名（如 /dev/sr0）";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Command {
    Probe,
    Titles,
    Rip,
    Backup,
}

impl Command {
    const ALL: [Self; 4] = [Self::Probe, Self::Titles, Self::Rip, Self::Backup];

    fn name(self) -> &'static str {
        match self {
            Self::Probe => "disc probe",
            Self::Titles => "disc titles",
            Self::Rip => "disc rip",
            Self::Backup => "disc backup",
        }
    }

    fn usage(self) -> &'static str {
        match self {
            Self::Probe => "disc probe --drive DRIVE [--timeout-seconds N] [--json]",
            Self::Titles => "disc titles --drive DRIVE [--timeout-seconds N] [--json]",
            Self::Rip => {
                "disc rip --drive DRIVE (--title ID ... | --title smart | --title all | --all) --output DIR [--dry-run] [--timeout-seconds N] [--json]"
            }
            Self::Backup => {
                "disc backup --drive DRIVE --output PATH [--all] [--dry-run] [--timeout-seconds N] [--json]"
            }
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Probe => "免提权识别指定光驱中的介质。",
            Self::Titles => "使用已安装的 MakeMKV 只读列出指定光驱中的标题。",
            Self::Rip => "使用 MakeMKV 将指定标题导出为 MKV，并等待任务结束。",
            Self::Backup => "使用 MakeMKV 整盘备份并等待任务结束。备份关闭解密开关。",
        }
    }

    fn writes_output(self) -> bool {
        matches!(self, Self::Rip | Self::Backup)
    }

    fn timeout_seconds(self) -> u64 {
        match self {
            Self::Probe => 60,
            Self::Titles => 240,
            Self::Rip | Self::Backup => 12 * 60 * 60,
        }
    }
}

pub(super) fn run(program_name: &str, args: &[String]) -> CliOutcome {
    let json_on_error = args_json_mode(args);
    let (leading_json, args) = match args {
        [flag, rest @ ..] if flag == "--json" => (true, rest),
        _ => (false, args),
    };
    let command = match args.first().map(String::as_str) {
        Some("probe") => Command::Probe,
        Some("titles") => Command::Titles,
        Some("rip") => Command::Rip,
        Some("backup") => Command::Backup,
        None => return help(program_name, None, leading_json),
        Some("--help" | "-h" | "help") if args.len() == 1 => {
            return help(program_name, None, leading_json);
        }
        Some("--help" | "-h" | "help")
            if !leading_json && args.len() == 2 && args[1] == "--json" =>
        {
            return help(program_name, None, true);
        }
        _ => {
            return usage_error(
                program_name,
                "disc",
                json_on_error,
                "请指定子命令 probe、titles、rip 或 backup",
            );
        }
    };
    let options = match Options::parse(command, &args[1..], leading_json) {
        Ok(options) => options,
        Err(message) => return usage_error(program_name, command.name(), json_on_error, &message),
    };
    if options.help {
        return help(program_name, Some(command), options.json);
    }
    let request = match options.request(command) {
        Ok(request) => request,
        Err(message) => return usage_error(program_name, command.name(), options.json, message),
    };
    if options.dry_run {
        return dry_run(command, &request, options.json);
    }
    live::run(program_name, command, request, options.json)
}

#[derive(Default)]
struct Options<'a> {
    drive: Option<&'a str>,
    output: Option<&'a str>,
    title_ids: Vec<u32>,
    all: bool,
    smart: bool,
    timeout_seconds: Option<u64>,
    dry_run: bool,
    json: bool,
    help: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Selection {
    All,
    Smart,
    Titles(Vec<u32>),
}

struct Request {
    drive: char,
    output: Option<String>,
    selection: Option<Selection>,
    timeout: Duration,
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
            let mut value = || {
                inline
                    .or_else(|| args.next().filter(|value| !value.starts_with('-')))
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| format!("参数 {flag} 需要非空值"))
            };
            match flag {
                "--drive" => set_once(&mut options.drive, value()?, flag)?,
                "--output" if command.writes_output() => {
                    set_once(&mut options.output, value()?, flag)?;
                }
                "--title" if command == Command::Rip => match value()? {
                    "all" => set_all(&mut options.all)?,
                    "smart" => {
                        if std::mem::replace(&mut options.smart, true) {
                            return Err("--title smart 只能指定一次".into());
                        }
                    }
                    raw_id => {
                        let id = parse_decimal(raw_id)
                            .ok_or("--title 需要 0..=4294967295 的整数、smart 或 all")?;
                        if options.title_ids.contains(&id) {
                            return Err("--title 的标题 ID 重复".to_string());
                        }
                        if options.title_ids.len() == MAX_TITLE_IDS {
                            return Err(format!("一次最多可指定 {MAX_TITLE_IDS} 个标题 ID"));
                        }
                        options.title_ids.push(id);
                    }
                },
                "--timeout-seconds" => {
                    let seconds = parse_decimal(value()?)
                        .filter(|seconds| (1..=MAX_TIMEOUT_SECONDS).contains(seconds))
                        .ok_or_else(|| {
                            format!("--timeout-seconds 需要 1..={MAX_TIMEOUT_SECONDS} 的整数")
                        })?;
                    set_once(&mut options.timeout_seconds, seconds, flag)?;
                }
                _ => {
                    let present = match flag {
                        "--all" if command.writes_output() => &mut options.all,
                        "--dry-run" if command.writes_output() => &mut options.dry_run,
                        "--json" => &mut options.json,
                        "--help" | "-h" => &mut options.help,
                        // Don't echo arbitrary tokens. A mistaken CLI invocation may
                        // include secrets intended for another tool.
                        _ => return Err("未知参数或多余的位置参数".to_string()),
                    };
                    if inline.is_some() {
                        return Err(format!("参数 {flag} 不接受值"));
                    }
                    if std::mem::replace(present, true) {
                        return Err(format!("参数 {flag} 重复"));
                    }
                }
            }
        }
        Ok(options)
    }

    fn request(&self, command: Command) -> Result<Request, &'static str> {
        let drive = self.drive.ok_or("必须用 --drive 指定一个光驱")?;
        let drive = normalize_drive(drive)
            .ok_or("--drive 需要 Windows 光驱盘符（如 F:）或 Linux 光驱设备名（如 /dev/sr0）")?;
        let (output, selection) = match command {
            Command::Probe | Command::Titles => (None, None),
            Command::Rip | Command::Backup => {
                let output = self.output.ok_or("必须用 --output 指定目标路径")?;
                if !valid_output_path(output) {
                    return Err("--output 需要本机绝对路径和非根目录的目标名称");
                }
                let selection = if command == Command::Backup {
                    Selection::All
                } else {
                    match (self.all, self.smart, self.title_ids.is_empty()) {
                        (true, false, true) => Selection::All,
                        (false, true, true) => Selection::Smart,
                        (false, false, false) => Selection::Titles(self.title_ids.clone()),
                        _ => return Err("请在 --title ID、--title smart 和 --all 中选择一种"),
                    }
                };
                (Some(output.to_string()), Some(selection))
            }
        };
        Ok(Request {
            drive,
            output,
            selection,
            timeout: Duration::from_secs(self.timeout_seconds.unwrap_or(command.timeout_seconds())),
        })
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("参数 {flag} 重复"));
    }
    *slot = Some(value);
    Ok(())
}

fn set_all(all: &mut bool) -> Result<(), String> {
    if std::mem::replace(all, true) {
        return Err("全部标题只能指定一次".to_string());
    }
    Ok(())
}

fn parse_decimal<T: std::str::FromStr>(value: &str) -> Option<T> {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| value.parse().ok())
        .flatten()
}

fn normalize_drive(raw: &str) -> Option<char> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let drive = crate::scsi::parse_drive_letter(raw)?;
    #[cfg(target_os = "linux")]
    {
        // The shared parser also understands Windows identities for some IPC callers.
        crate::linux_hw::normalize_slot_char(drive)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some(drive)
    }
}

fn valid_output_path(raw: &str) -> bool {
    let path = Path::new(raw);
    if !path.is_absolute()
        || raw != raw.trim()
        || raw.chars().any(char::is_control)
        || raw.starts_with("//")
        || path.components().any(|part| part == Component::ParentDir)
        || path.file_name().is_none()
    {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;

        let mut parts = path.components();
        if !matches!(parts.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
            || parts.any(|part| matches!(part, Component::Normal(name) if name.to_string_lossy().contains(':')))
        {
            return false;
        }
    }
    true
}

fn dry_run(command: Command, request: &Request, json_mode: bool) -> CliOutcome {
    let drive = crate::commands::format_drive_id(request.drive);
    let (selection, title_ids) = match request.selection.as_ref() {
        Some(Selection::Titles(ids)) => ("titles", ids.as_slice()),
        Some(Selection::Smart) => ("smart", &[][..]),
        _ => ("all", &[][..]),
    };
    let output = request
        .output
        .as_deref()
        .expect("export output was validated");
    let mut plan = json!({
        "drive": drive,
        "output": output,
        "selection": selection,
        "title_ids": title_ids,
        "timeout_seconds": request.timeout.as_secs(),
    });
    if command == Command::Backup {
        plan["decrypt"] = json!(false);
    }
    success(
        command,
        json_mode,
        json!({ "dry_run": true, "dryRun": true, "plan": plan }),
        format!(
            "{} 计划（dry-run）\n光驱 {drive}\n目标 {output}\n范围 {}\n",
            command.name(),
            if selection == "smart" {
                "智能选片（执行时读盘，需人工选择时停止）".to_string()
            } else if title_ids.is_empty() {
                "全部".to_string()
            } else {
                title_ids
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
    )
}

fn success(command: Command, json_mode: bool, mut data: Value, human: String) -> CliOutcome {
    if !json_mode {
        return CliOutcome::ok(human);
    }
    data["ok"] = json!(true);
    data["schema_version"] = json!(REPORT_SCHEMA_VERSION);
    data["command"] = json!(command.name());
    CliOutcome::ok(pretty_json(&data))
}

pub(super) fn usage(program_name: &str) -> String {
    Command::ALL
        .iter()
        .map(|command| format!("{program_name} {}\n", command.usage()))
        .collect()
}

fn help(program_name: &str, command: Option<Command>, json_mode: bool) -> CliOutcome {
    let group_help = || {
        format!(
            "物理视频光盘命令\nDRIVE 接受{DRIVE_FORMS}。\n{}",
            usage(program_name)
        )
    };
    if json_mode {
        return CliOutcome::ok(pretty_json(&json!({
            "ok": true,
            "schema_version": REPORT_SCHEMA_VERSION,
            "command": command.map_or("disc", Command::name),
            "help": match command {
                Some(command) => schema_entry(program_name, command),
                None => json!(group_help()),
            },
        })));
    }
    let Some(command) = command else {
        return CliOutcome::ok(group_help());
    };
    let mut text = format!(
        "{program_name} {}\n\n{}\n",
        command.usage(),
        command.description()
    );
    let entry = schema_entry(program_name, command);
    for flag in entry["flags"].as_array().expect("command flags") {
        let name = flag["name"].as_str().expect("flag name");
        let description = flag["description"].as_str().expect("flag description");
        text.push_str(&format!("  {name}  {description}\n"));
    }
    CliOutcome::ok(text)
}

pub(super) fn schema(program_name: &str) -> Vec<serde_json::Value> {
    Command::ALL
        .into_iter()
        .map(|command| schema_entry(program_name, command))
        .collect()
}

fn schema_entry(program_name: &str, command: Command) -> Value {
    let mut flags = vec![
        schema_flag("--drive", true, "string", DRIVE_FORMS),
        schema_flag(
            "--timeout-seconds",
            false,
            "integer",
            &format!(
                "操作总时限 1..={MAX_TIMEOUT_SECONDS} 秒，默认 {} 秒。",
                command.timeout_seconds()
            ),
        ),
        schema_flag("--json", false, "boolean", "向 stdout 输出一个 JSON 文档。"),
        schema_flag("--help", false, "boolean", "显示帮助（-h）。"),
    ];
    if command.writes_output() {
        let output_help = if command == Command::Rip {
            "MKV 输出目录的绝对路径，必须是空目录或尚不存在。"
        } else {
            "尚不存在的绝对目标路径，Blu-ray 写入目录，DVD 写入 ISO 文件。"
        };
        flags.push(schema_flag("--output", true, "path", output_help));
        flags.push(schema_flag(
            "--dry-run",
            false,
            "boolean",
            "仅验证参数并显示计划。执行时检查介质和目标路径。",
        ));
        flags.push(schema_flag(
            "--all",
            false,
            "boolean",
            if command == Command::Rip {
                "抓取全部标题，不能与指定编号或智能选片同时使用。"
            } else {
                "显式声明整盘范围，默认即为整盘。"
            },
        ));
    }
    if command == Command::Rip {
        flags.push(schema_flag(
            "--title",
            false,
            "string",
            "指定标题 ID（可多次使用）、smart 智能选片或 all 全部。smart 遇到歧义或已有相同输出时停止。",
        ));
    }
    let example = match command {
        Command::Probe => "disc probe --drive /dev/sr0 --json",
        Command::Titles => "disc titles --drive F: --json",
        Command::Rip => {
            "disc rip --drive /dev/sr0 --title 0 --output /srv/rips/film --dry-run --json"
        }
        Command::Backup => "disc backup --drive F: --output C:\\Rips\\film.iso --dry-run --json",
    };
    schema_command_entry(
        command.name(),
        command.usage(),
        command.description(),
        command.writes_output(),
        command.writes_output(),
        false,
        flags,
        vec![format!("{program_name} {example}")],
    )
}

#[cfg(test)]
mod tests;
