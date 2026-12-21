//! History is local. Live automation always talks to the process that owns the queue.
use std::collections::BTreeMap;
use std::fmt::Write;

use blushift_core::cli::{schema_command_entry, schema_flag};
use serde_json::{Value, json};

use super::{
    CliOutcome, EXIT_USAGE, REPORT_SCHEMA_VERSION, args_json_mode, command_failure, pretty_json,
    usage_error,
};

mod automation;
mod episodes;
mod history;

#[derive(Clone, Copy, PartialEq)]
enum Command {
    Check,
    Forget,
    WriteNfos,
    Status,
    Policy,
    Resolve,
    Settings,
    Configure,
    RunNow,
    Cancel,
    Search,
    Seasons,
    List,
    Match,
}
use Command::*;

struct Field {
    name: &'static str,
    kind: &'static str,
    description: &'static str,
    required: bool,
}

const fn field(
    name: &'static str,
    kind: &'static str,
    description: &'static str,
    required: bool,
) -> Field {
    Field {
        name,
        kind,
        description,
        required,
    }
}

const JOB: Field = field("--job", "string", "history 返回的 jobId。", true);
const PROVIDER: Field = field("--provider", "enum", "bangumi 或 tmdb。", true);
const TV_ID: Field = field("--id", "integer", "来源返回的作品编号。", true);
const LANG: Field = field(
    "--language",
    "string",
    "TMDB 语言标签，默认沿用已有设置。",
    false,
);
const API_KEY_ENV: Field = field(
    "--api-key-env",
    "string",
    "仅传入 TMDB 密钥所在的环境变量名。省略时使用已有配置。",
    false,
);
const SEASON: Field = field("--season", "integer", "季号。TMDB 第 0 季为特别篇。", false);
const PORT: Field = field(
    "--port",
    "integer",
    "本机 WebUI 实际监听端口，默认从该用户的 webui-settings.json 读取。",
    false,
);
const DRIVE: Field = field("--drive", "string", "光驱盘符或 /dev/srN。", true);
const DRY: Field = field("--dry-run", "boolean", "只检查并预览，不写入。", false);
const JSON: Field = field("--json", "boolean", "输出单个 JSON 文档。", false);
const HELP: Field = field("--help", "boolean", "显示帮助（-h）。", false);

struct Spec {
    action: Command,
    name: &'static str,
    usage: &'static str,
    description: &'static str,
    fields: &'static [Field],
    example: &'static str,
}

const COMMANDS: &[Spec] = &[
    Spec {
        action: Search,
        name: "episodes search",
        usage: "episodes search --provider bangumi|tmdb --keyword TEXT [--type anime|movie] [--year YYYY] [--language TAG] [--api-key-env NAME] [--json]",
        description: "联网搜索剧集，返回候选作品编号。仅发送搜索条件。",
        fields: &[
            PROVIDER,
            field("--keyword", "string", "剧名。", true),
            field(
                "--type",
                "enum",
                "仅限 Bangumi。anime 动画，movie 三次元。",
                false,
            ),
            field("--year", "integer", "仅限 TMDB，按首播年份筛选。", false),
            LANG,
            API_KEY_ENV,
        ],
        example: "episodes search --provider bangumi --keyword Bebop --type anime --json",
    },
    Spec {
        action: Seasons,
        name: "episodes seasons",
        usage: "episodes seasons --id ID [--language TAG] [--api-key-env NAME] [--json]",
        description: "通过 TMDB 查询剧名、季号和各季集数。",
        fields: &[TV_ID, LANG, API_KEY_ENV],
        example: "episodes seasons --id 30991 --json",
    },
    Spec {
        action: List,
        name: "episodes list",
        usage: "episodes list --provider bangumi|tmdb --id ID [--season N | --specials] [--language TAG] [--api-key-env NAME] [--json]",
        description: "读取单季集表。TMDB 需指定 --season。Bangumi 默认为正片，可用 --specials 查询特别篇。",
        fields: &[
            PROVIDER,
            TV_ID,
            SEASON,
            field("--specials", "boolean", "仅限 Bangumi，只读特别篇。", false),
            LANG,
            API_KEY_ENV,
        ],
        example: "episodes list --provider tmdb --id 30991 --season 1 --json",
    },
    Spec {
        action: Match,
        name: "episodes match",
        usage: "episodes match --job ID --show NAME --season N [--catalog JSON_PATH|-] [--start N] [--assign INDEX=N|skip ...] [--json]",
        description: "本地核对分集资料。原盘使用已绑定的盘表集号。拆集结果需指定集表和起始集号。只生成草稿。",
        fields: &[
            JOB,
            field("--show", "string", "写入草稿的剧名。", true),
            Field {
                required: true,
                ..SEASON
            },
            field(
                "--catalog",
                "json_file_or_stdin",
                "episodes list --json 的结果或同格式集表。用 - 读取 stdin。",
                false,
            ),
            field(
                "--start",
                "integer",
                "拆集结果的首集编号，按拆分文件原始顺序匹配。",
                false,
            ),
            field(
                "--assign",
                "string",
                "用从 0 开始的文件序号指定集表中的集号或 skip。可重复，其他文件保留原集号。",
                false,
            ),
        ],
        example: "episodes match --job split-42 --show Series --season 1 --start 17 --catalog season.json --json",
    },
    Spec {
        action: Check,
        name: "history check",
        usage: "history check (--job ID | --query JSON_PATH|-) [--json]",
        description: "按任务编号核对文件，也可按盘片布局和标题或 CD 目录查找已有输出。未找到时返回 null。",
        fields: &[
            Field {
                required: false,
                ..JOB
            },
            field(
                "--query",
                "json_file_or_stdin",
                "查询对象，kind 为 job、mkv 或 cd。用 - 读取 stdin。",
                false,
            ),
        ],
        example: "history check --job bd-42 --json",
    },
    Spec {
        action: Forget,
        name: "history forget",
        usage: "history forget --job ID [--dry-run] [--json]",
        description: "只移除这一条抓取记录，保留媒体和 NFO。",
        fields: &[JOB, DRY],
        example: "history forget --job bd-42 --dry-run --json",
    },
    Spec {
        action: WriteNfos,
        name: "history write-nfos",
        usage: "history write-nfos --job ID --entries JSON_PATH|- [--dry-run] [--json]",
        description: "为已核对的抓取或拆分结果新建分集 NFO。只接受记录中的文件序号，不覆盖已有文件。",
        fields: &[
            JOB,
            field(
                "--entries",
                "json_file_or_stdin",
                "分集 JSON 数组，含 fileIndex（从 0 开始）、showTitle、season、episode、title。用 - 读取 stdin。",
                true,
            ),
            DRY,
        ],
        example: "history write-nfos --job bd-42 --entries episodes.json --dry-run --json",
    },
    Spec {
        action: Status,
        name: "automation status",
        usage: "automation status [--port N] [--json]",
        description: "查看正在运行的本机 WebUI 服务、逐驱策略、队列和待选标题。不会启动新服务。",
        fields: &[PORT],
        example: "automation status --json",
    },
    Spec {
        action: Settings,
        name: "automation settings",
        usage: "automation settings [--port N] [--json]",
        description: "读取运行中服务的设置和版本。Webhook 只显示是否已配置。",
        fields: &[PORT],
        example: "automation settings --json",
    },
    Spec {
        action: Configure,
        name: "automation configure",
        usage: "automation configure --patch JSON_PATH|- [--revision ID] [--port N] [--dry-run] [--json]",
        description: "更新正在运行服务的指定设置，其他字段保持原值。修改全局设置可能撤销等待任务。逐驱策略请用 automation policy。",
        fields: &[
            field(
                "--patch",
                "json_file_or_stdin",
                "部分设置对象，只填需修改的字段。用 - 读取 stdin。",
                true,
            ),
            field(
                "--revision",
                "string",
                "可指定先前读取的 settingsRevision。版本变化时拒绝保存。",
                false,
            ),
            PORT,
            DRY,
        ],
        example: "automation configure --patch changes.json --dry-run --json",
    },
    Spec {
        action: RunNow,
        name: "automation run",
        usage: "automation run --drive DRIVE [--port N] [--json]",
        description: "要求本机服务立即处理指定光驱。即使关闭自动抓取，也可手动启动。",
        fields: &[DRIVE, PORT],
        example: "automation run --drive /dev/sr0 --json",
    },
    Spec {
        action: Cancel,
        name: "automation cancel",
        usage: "automation cancel (--drive DRIVE | --all) [--port N] [--json]",
        description: "取消指定光驱的等待、选片、排队或活动任务。只有 --all 会取消全部。",
        fields: &[
            Field {
                required: false,
                ..DRIVE
            },
            field("--all", "boolean", "取消全部任务和启动扫描。", false),
            PORT,
        ],
        example: "automation cancel --drive /dev/sr0 --json",
    },
    Spec {
        action: Policy,
        name: "automation policy",
        usage: "automation policy --key KEY --mode inherit|observe|backup|smart|review [--revision ID] [--port N] [--dry-run] [--json]",
        description: "通过本机 WebUI 修改一台光驱的策略，保留全局开关和其他设置。变更可能撤销该光驱的等待任务。",
        fields: &[
            field(
                "--key",
                "string",
                "drives --json 返回的 policyKey，或 slot:F、slot:sr0 等槽位。",
                true,
            ),
            field(
                "--mode",
                "enum",
                "inherit 跟随全局，observe 仅观察，backup 整盘备份，smart 智能选片，review 等待选片。",
                true,
            ),
            field(
                "--revision",
                "string",
                "提供之前读取的 settingsRevision 可在设置变化时拒绝保存。",
                false,
            ),
            PORT,
            DRY,
        ],
        example: "automation policy --key slot:sr0 --mode review --dry-run --json",
    },
    Spec {
        action: Resolve,
        name: "automation resolve",
        usage: "automation resolve --review ID (--title ID ... | --skip) [--port N] [--json]",
        description: "通过本机 WebUI 提交一次性选片或跳过该盘。服务会在后台重新核对，提交成功不代表抓取已完成。",
        fields: &[
            field(
                "--review",
                "string",
                "automation status 中的 reviewId。",
                true,
            ),
            field("--title", "integer", "选中的标题编号，可重复提供。", false),
            field("--skip", "boolean", "明确跳过本次待选任务。", false),
            PORT,
        ],
        example: "automation resolve --review 00000000000000000000000000000000 --title 2 --title 4 --json",
    },
];

pub(super) fn usage(program: &str, group: &str) -> String {
    COMMANDS
        .iter()
        .filter(|s| s.name.starts_with(group))
        .map(|s| format!("{program} {}\n", s.usage))
        .collect()
}

impl Spec {
    fn schema(&self, program: &str) -> Value {
        let flags = self
            .fields
            .iter()
            .chain([&JSON, &HELP])
            .map(|f| {
                let mut flag = schema_flag(f.name, f.required, f.kind, f.description);
                if matches!(f.name, "--title" | "--assign") {
                    flag["repeatable"] = json!(true);
                }
                flag
            })
            .collect();
        let mut entry = schema_command_entry(
            self.name,
            self.usage,
            self.description,
            matches!(
                self.action,
                Forget | WriteNfos | Policy | Configure | RunNow | Cancel | Resolve
            ),
            matches!(self.action, Forget | WriteNfos | Policy | Configure),
            matches!(self.action, Check | WriteNfos | Configure | Match),
            flags,
            vec![format!("{program} {}", self.example)],
        );
        match self.action {
            Check | WriteNfos => entry["input_schema"] = history::input_schema(self.action),
            Match => entry["input_schema"] = episodes::catalog_schema(),
            Search | List | Seasons => entry["network"] = json!(true),
            Status | Settings | Configure | RunNow | Cancel | Policy | Resolve => {
                entry["requires_local_webui"] = json!(true);
                if self.action == Configure {
                    entry["input_schema"] = automation::patch_schema();
                }
            }
            _ => {}
        }
        entry
    }
    fn help(&self, program: &str) -> CliOutcome {
        let mut text = format!("{program} {}\n{}\n", self.usage, self.description);
        for f in self.fields {
            let _ = writeln!(text, "  {}  {}", f.name, f.description);
        }
        let _ = writeln!(text, "{program} {}", self.example);
        CliOutcome::ok(text)
    }
}

pub(super) fn schema(program: &str) -> Vec<Value> {
    COMMANDS.iter().map(|s| s.schema(program)).collect()
}

#[derive(Default)]
struct Options<'a> {
    values: BTreeMap<&'a str, &'a str>,
    titles: Vec<u32>,
    assignments: BTreeMap<usize, Option<u32>>,
}

impl<'a> Options<'a> {
    fn parse(spec: &Spec, args: &'a [String]) -> Result<Self, String> {
        let mut opts = Self::default();
        let mut args = args.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            let (key, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            let field = spec
                .fields
                .iter()
                .chain([&JSON])
                .find(|f| f.name == key)
                .ok_or("未知选项，请核对当前子命令的参数")?;
            let value = if field.kind == "boolean" {
                if inline.is_some() {
                    return Err(format!("{key} 不接受值"));
                }
                ""
            } else {
                inline
                    .or_else(|| args.next().filter(|s| !s.starts_with('-') || *s == "-"))
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| format!("{key} 需要非空值"))?
            };
            if key == "--title" {
                let id = value
                    .parse::<u32>()
                    .ok()
                    .filter(|_| value.bytes().all(|c| c.is_ascii_digit()))
                    .ok_or("--title 必须为非负整数")?;
                if opts.titles.len() >= 4096 || opts.titles.contains(&id) {
                    return Err("标题编号重复或过多".into());
                }
                opts.titles.push(id);
            } else if key == "--assign" {
                let (index, number) = episodes::assignment(value)?;
                if opts.assignments.len() >= 512 || opts.assignments.insert(index, number).is_some()
                {
                    return Err("文件序号重复或过多".into());
                }
            } else if opts.values.insert(key, value).is_some() {
                return Err(format!("不能重复指定 {key}"));
            }
        }
        for f in spec.fields {
            if f.required && !opts.values.contains_key(f.name) {
                return Err(format!("缺少 {}", f.name));
            }
        }
        Ok(opts)
    }
}

#[derive(Debug)]
struct Failure(i32, String);
type Response = Result<(Value, String), Failure>;

fn invalid(message: impl Into<String>) -> Failure {
    Failure(EXIT_USAGE, message.into())
}

pub(super) fn run(program: &str, group: &str, args: &[String], stdin: Option<&str>) -> CliOutcome {
    let json_mode = args_json_mode(args);
    let leading_json = args.first().is_some_and(|s| s == "--json");
    let args = if leading_json { &args[1..] } else { args };
    let Some((sub, tail)) = args.split_first() else {
        return CliOutcome::ok(usage(program, group));
    };
    if super::group_help_requested(args) {
        return CliOutcome::ok(usage(program, group));
    }
    let Some(spec) = COMMANDS
        .iter()
        .find(|spec| spec.name.split_once(' ') == Some((group, sub.as_str())))
    else {
        return usage_error(program, group, json_mode, "未知子命令");
    };
    if tail.iter().any(|s| matches!(s.as_str(), "--help" | "-h")) {
        return spec.help(program);
    }
    if leading_json && tail.iter().any(|s| s == "--json") {
        return usage_error(program, spec.name, true, "不能重复指定 --json");
    }
    let opts = match Options::parse(spec, tail) {
        Ok(opts) => opts,
        Err(msg) => return usage_error(program, spec.name, json_mode, &msg),
    };
    let result = match spec.action {
        Check | Forget | WriteNfos => history::execute(spec.action, &opts, stdin),
        Search | List | Seasons | Match => episodes::execute(spec.action, &opts, stdin),
        Status | Settings | Configure | RunNow | Cancel | Policy | Resolve => {
            automation::execute(spec.action, &opts, stdin)
        }
    };
    match result {
        Ok((mut data, _)) if json_mode => {
            data["ok"] = json!(true);
            data["command"] = json!(spec.name);
            data["schema_version"] = json!(REPORT_SCHEMA_VERSION);
            CliOutcome::ok(pretty_json(&data))
        }
        Ok((_, text)) => CliOutcome::ok(text),
        Err(Failure(EXIT_USAGE, msg)) => usage_error(program, spec.name, json_mode, &msg),
        Err(Failure(code, msg)) => command_failure(program, spec.name, json_mode, code, &msg),
    }
}
