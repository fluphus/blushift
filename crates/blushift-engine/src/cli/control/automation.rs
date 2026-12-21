//! The running desktop or daemon owns the queue, its media bindings, and revision checks.
use super::{Command, Failure, Options, Response, history, invalid};
use crate::cli::{EXIT_OPERATION_FAILED, disc};
use crate::headless_daemon::config::{HeadlessSettings, parse_settings_strict};
use blushift_core::headless::config::{DrivePolicy, valid_drive_policy_key};
use serde_json::{Value, json};
use std::fmt::Write;
use std::path::Path;

mod client;
use client::{LocalClient, incompatible};

type IpcResult = Result<Value, Failure>;

pub(super) fn patch_schema() -> Value {
    let mut props = serde_json::Map::new();
    let defaults = json!(HeadlessSettings::default());
    for (name, example) in defaults.as_object().unwrap() {
        if name == "drivePolicies" {
            continue;
        }
        let schema = match example {
            Value::Bool(_) => json!({"type":"boolean"}),
            Value::Number(_) => json!({"type":"integer","minimum":0,"maximum":u32::MAX}),
            Value::String(_) => json!({"type":"string"}),
            Value::Array(_) => json!({"type":"array","items":{"type":"string"}}),
            _ => continue,
        };
        props.insert(name.to_owned(), schema);
    }
    json!({"type":"object","minProperties":1,"additionalProperties":false,"properties":props})
}

fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

fn parse_patch(path: &str, stdin: Option<&str>) -> IpcResult {
    let patch: Value = history::read(path, stdin)?;
    let schema = patch_schema();
    let fields = patch
        .as_object()
        .filter(|o| !o.is_empty())
        .ok_or_else(|| invalid("--patch 需要非空 JSON 对象"))?;
    if fields
        .iter()
        .any(|(k, v)| schema["properties"].get(k).is_none() || v.is_null())
    {
        return Err(invalid(
            "存在未知设置或空值。逐驱策略请使用 automation policy。",
        ));
    }
    serde_json::from_value::<HeadlessSettings>(patch.clone())
        .map_err(|_| invalid("设置字段类型无效"))?;
    Ok(patch)
}

// Resolve all combinations before opening a socket or reading any local credential.
fn arguments(action: Command, opts: &Options, stdin: Option<&str>) -> IpcResult {
    let v = &opts.values;
    if v.get("--revision").is_some_and(|id| !is_hex(id, 64)) {
        return Err(invalid(
            "--revision 需要 automation settings 返回的 settingsRevision",
        ));
    }
    match action {
        Command::RunNow | Command::Cancel => match (v.get("--drive"), v.contains_key("--all")) {
            (Some(raw), false) => {
                let drive = disc::normalize_drive(raw)
                    .ok_or_else(|| invalid("请提供有效盘符或 /dev/srN"))?;
                Ok(json!({"drive":crate::commands::format_drive_id(drive)}))
            }
            (None, true) if action == Command::Cancel => Ok(json!({})),
            _ => Err(invalid("请指定 --drive 或显式使用 --all")),
        },
        Command::Resolve => {
            let id = v["--review"];
            if !is_hex(id, 32) {
                return Err(invalid("--review 需要 automation status 返回的 reviewId"));
            }
            let skip = v.contains_key("--skip");
            if skip != opts.titles.is_empty() {
                return Err(invalid("请在 --title 和 --skip 之间选择一种"));
            }
            Ok(json!({"reviewId":id,"titleIds":(!skip).then_some(&opts.titles)}))
        }
        Command::Configure => parse_patch(v["--patch"], stdin),
        Command::Policy => {
            let key = v["--key"];
            let mode = v["--mode"].trim().to_ascii_lowercase();
            if !valid_drive_policy_key(key) || DrivePolicy::parse(&mode).is_none() {
                return Err(invalid(
                    "请核对 policyKey 和模式，详见 automation policy --help",
                ));
            }
            Ok(json!({"key":key,"mode":mode}))
        }
        _ => Ok(json!({})),
    }
}

pub(super) fn execute(action: Command, opts: &Options, stdin: Option<&str>) -> Response {
    let port = opts
        .values
        .get("--port")
        .map(|p| {
            p.parse::<u16>()
                .ok()
                .filter(|n| {
                    p.bytes().all(|b| b.is_ascii_digit()) && crate::webui::is_valid_port(*n)
                })
                .ok_or_else(|| invalid("--port 需要 1024 到 65535 的端口号"))
        })
        .transpose()?;
    let args = arguments(action, opts, stdin)?;
    let client = LocalClient::new(port)?;
    dispatch(action, opts, args, |cmd, args| client.request(cmd, args))
}

fn dispatch(
    action: Command,
    opts: &Options,
    args: Value,
    mut ipc: impl FnMut(&str, Value) -> IpcResult,
) -> Response {
    let dry = opts.values.contains_key("--dry-run");
    let (cmd, save) = match action {
        Command::Status => ("headless_status", false),
        Command::Settings => ("headless_settings_get", false),
        Command::Policy | Command::Configure => ("headless_settings_get", true),
        Command::Resolve => ("headless_resolve_review", false),
        Command::RunNow => ("headless_run_now", false),
        Command::Cancel => ("headless_cancel", false),
        _ => unreachable!(),
    };
    let mut state = ipc(cmd, if save { json!({}) } else { args.clone() })?;
    let mut changed = false;
    if save {
        let revision = state["settingsRevision"]
            .as_str()
            .filter(|s| is_hex(s, 64))
            .ok_or_else(incompatible)?;
        if opts
            .values
            .get("--revision")
            .is_some_and(|old| *old != revision)
        {
            return Err(Failure(
                EXIT_OPERATION_FAILED,
                "[HEADLESS_SETTINGS_CONFLICT] 设置已更改，请重新读取。".into(),
            ));
        }
        let mut proposed = state["settings"].clone();
        let settings = proposed.as_object_mut().ok_or_else(incompatible)?;
        let policies = settings
            .get_mut("drivePolicies")
            .and_then(Value::as_object_mut)
            .ok_or_else(incompatible)?;
        if action == Command::Policy {
            let key = args["key"].as_str().unwrap();
            if args["mode"] == "inherit" {
                policies.remove(key);
            } else {
                policies.insert(key.to_owned(), args["mode"].clone());
            }
        } else {
            for (key, value) in args.as_object().unwrap() {
                if !settings.contains_key(key) {
                    return Err(incompatible());
                }
                settings.insert(key.clone(), value.clone());
            }
            let parsed =
                parse_settings_strict(&serde_json::to_vec(&proposed).unwrap(), Path::new("patch"))
                    .map_err(|_| invalid("设置无效，请使用 config validate 检查合并后的配置"))?;
            let normalized = json!(parsed.settings);
            if args
                .as_object()
                .unwrap()
                .keys()
                .any(|k| normalized[k] != proposed[k])
            {
                return Err(invalid(
                    "字段值需要修正，请用 config validate 确认规范值后重试",
                ));
            }
        }
        changed = proposed != state["settings"];
        if dry {
            state["settings"] = proposed;
        } else if changed {
            state = ipc(
                "headless_settings_set",
                json!({"settings":proposed,"expectedRevision":revision}),
            )?;
        }
    }
    let settings = public_settings(&state["settings"])?;
    let mut data = json!({"settings":settings,"settingsRevision":state["settingsRevision"]});
    let mut text = String::new();
    if save {
        data["dryRun"] = json!(dry);
        data["changed"] = json!(changed);
        let _ = writeln!(
            text,
            "{}",
            if dry {
                "预览，未保存"
            } else if changed {
                "已保存设置"
            } else {
                "设置没有变化"
            }
        );
    }
    if action == Command::Settings || save {
        let _ = writeln!(
            text,
            "settingsRevision {}\n{}",
            data["settingsRevision"].as_str().unwrap_or("-"),
            serde_json::to_string_pretty(&settings).unwrap()
        );
    } else {
        for name in [
            "phase",
            "active",
            "triggerState",
            "pendingDelaySeconds",
            "drive",
            "mode",
            "jobId",
            "destination",
            "activeRuns",
            "queuedDrives",
            "pendingDrives",
            "reviews",
            "lastResult",
            "lastInsert",
        ] {
            if let Some(value) = state.get_mut(name) {
                data[name] = value.take();
            }
        }
        if !data["reviews"].is_array() || !data["phase"].is_string() {
            return Err(incompatible());
        }
        if action == Command::Resolve {
            data["reviewId"] = args["reviewId"].clone();
            data["skipped"] = json!(args["titleIds"].is_null());
            text.push_str(if args["titleIds"].is_null() {
                "已跳过。\n"
            } else {
                "已提交选片，服务会在开始前重新核对。\n"
            });
        }
        status_text(&data, &mut text);
    }
    Ok((data, text))
}

// Never forward the settings document wholesale, including future credentials.
fn public_settings(settings: &Value) -> IpcResult {
    let input = settings.as_object().ok_or_else(incompatible)?;
    let mut out = json!({});
    for key in [
        "enabled",
        "outputDir",
        "maxConcurrent",
        "startDelaySeconds",
        "processExistingOnLaunch",
        "drivePolicies",
        "videoEnabled",
        "allowedDiscKinds",
        "mode",
        "decrypt",
        "mkvScope",
        "minLengthSeconds",
        "cacheMb",
        "ejectOnComplete",
        "ejectOnFailure",
        "cdEnabled",
        "cdAudioMode",
        "cdWholeImage",
        "cdSplitTracks",
        "cdAutoMetadata",
        "cdEjectOnComplete",
        "minFreeSpaceGb",
        "closeToTray",
        "startOnLogin",
    ] {
        if let Some(value) = input.get(key) {
            out[key] = value.clone();
        }
    }
    out["webhookConfigured"] = json!(
        settings["webhookUrl"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    Ok(out)
}

fn status_text(data: &Value, text: &mut String) {
    let get = |s: &Value| s.as_str().unwrap_or("-").replace(['\r', '\n', '\x1b'], " ");
    let _ = writeln!(
        text,
        "{}  trigger={}  enabled={}  drivePolicies={}",
        get(&data["phase"]),
        get(&data["triggerState"]),
        data["settings"]["enabled"],
        data["settings"]["drivePolicies"]
    );
    for (key, tag) in [
        ("activeRuns", "运行"),
        ("queuedDrives", "排队"),
        ("pendingDrives", "倒计时"),
    ] {
        for row in data[key].as_array().into_iter().flatten() {
            let _ = write!(text, "{tag}  {}  {}", get(&row["drive"]), get(&row["mode"]));
            if let Some(p) = row["percent"].as_f64() {
                let _ = write!(text, "  {p:.1}%");
            }
            if let Some(n) = row["remainingSeconds"].as_u64() {
                let _ = write!(text, "  {n}s");
            }
            text.push('\n');
        }
    }
    for review in data["reviews"].as_array().into_iter().flatten() {
        let _ = writeln!(
            text,
            "待选  {}  {}  reviewId={}",
            get(&review["drive"]),
            get(&review["reason"]),
            get(&review["reviewId"])
        );
        if let Some(job) = review["duplicateJobId"].as_str() {
            let _ = writeln!(text, "已有记录 {job}");
        }
        let list = &review["titles"];
        if let Some(ids) = list["guide"]["recommendedIds"]
            .as_array()
            .filter(|v| !v.is_empty())
        {
            let _ = writeln!(text, "建议编号 {}", json!(ids));
        }
        for title in list["titles"].as_array().into_iter().flatten() {
            let _ = writeln!(
                text,
                "  {}  {}  {}{}",
                title["id"],
                get(&title["durationLabel"]),
                get(&title["name"]),
                if title["suspectedFake"] == true {
                    " [疑似假轨，不可选择]"
                } else {
                    ""
                }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::COMMANDS;
    use super::*;

    fn opts<'a>(action: Command, input: &'a [String]) -> Options<'a> {
        Options::parse(COMMANDS.iter().find(|s| s.action == action).unwrap(), input).unwrap()
    }

    fn state() -> Value {
        json!({
            "phase":"review","triggerState":"ready","active":false,"settingsRevision":"a".repeat(64),
            "settings":HeadlessSettings::default(),
            "reviews":[{"reviewId":"f".repeat(32),"drive":"F","reason":"duplicate","duplicateJobId":"bd-7",
                "titles":{"guide":{"recommendedIds":[0,7]},"titles":[{"id":7,"durationLabel":"0:52","suspectedFake":true}]}}]
        })
    }

    #[test]
    fn pending_reviews_show_identifiers_and_distinguish_skip_from_explicit_zero() {
        let mut service = state();
        service["settings"]["webhookUrl"] = json!("https://example.invalid/private-marker");
        service["settings"]["unknownCredential"] = json!("private-marker");
        let (data, text) = dispatch(Command::Status, &Options::default(), json!({}), |cmd, _| {
            assert_eq!(cmd, "headless_status");
            Ok(service.clone())
        })
        .unwrap();
        for id in [&"f".repeat(32), "bd-7", "0:52", "疑似假轨"] {
            assert!(text.contains(id));
        }
        assert!(!data.to_string().contains("private-marker"));
        assert!(!text.contains("private-marker"));
        let id = "f".repeat(32);
        for (tail, want) in [
            (vec!["--skip"], Value::Null),
            (vec!["--title", "0", "--title", "2"], json!([0, 2])),
        ] {
            let input = vec!["--review", id.as_str()]
                .into_iter()
                .chain(tail)
                .map(String::from)
                .collect::<Vec<_>>();
            let opts = opts(Command::Resolve, &input);
            let args = arguments(Command::Resolve, &opts, None).unwrap();
            let (result, _) = dispatch(Command::Resolve, &opts, args, |cmd, args| {
                assert_eq!(cmd, "headless_resolve_review");
                assert_eq!(args, json!({"reviewId":id,"titleIds":want}));
                Ok(service.clone())
            })
            .unwrap();
            assert_eq!(result["skipped"], want.is_null());
        }
    }

    #[test]
    fn policy_saves_use_the_original_revision_and_preserve_every_other_setting() {
        let mut service = state();
        service["settings"]["webhookUrl"] = json!("https://example.invalid/private-marker");
        service["settings"]["drivePolicies"] = json!({"slot:sr1":"observe"});
        for mode in ["review", "inherit"] {
            let input = ["--key", "slot:sr0", "--mode", mode].map(String::from);
            let options = opts(Command::Policy, &input);
            let args = arguments(Command::Policy, &options, None).unwrap();
            let mut count = 0;
            let (result, output) = dispatch(Command::Policy, &options, args, |cmd, args| {
                count += 1;
                if count == 1 {
                    assert_eq!(cmd, "headless_settings_get");
                } else {
                    assert_eq!(cmd, "headless_settings_set");
                    assert_eq!(args["expectedRevision"], service["settingsRevision"]);
                    if mode == "review" {
                        service["settings"]["drivePolicies"]["slot:sr0"] = json!(mode);
                    } else {
                        service["settings"]["drivePolicies"]
                            .as_object_mut()
                            .unwrap()
                            .remove("slot:sr0");
                    }
                    assert_eq!(args["settings"], service["settings"]);
                }
                Ok(service.clone())
            })
            .unwrap();
            assert_eq!(count, 2);
            assert!(result["settings"]["webhookConfigured"] == true);
            assert!(!result.to_string().contains("private-marker"));
            assert!(!output.contains("private-marker"));
        }
        service.as_object_mut().unwrap().remove("settingsRevision");
        let result = dispatch(
            Command::Policy,
            &Options::default(),
            json!({"key":"slot:F","mode":"smart"}),
            |cmd, _| {
                assert_eq!(cmd, "headless_settings_get");
                Ok(service.clone())
            },
        );
        assert!(result.is_err_and(|e| e.1.contains("WEBUI_INCOMPATIBLE")));
    }

    #[test]
    fn live_run_and_cancel_never_implicitly_target_every_drive() {
        let expected = if cfg!(target_os = "linux") {
            "sr10"
        } else {
            "F"
        };
        for action in [Command::RunNow, Command::Cancel] {
            let input = ["--drive", expected].map(String::from);
            let opt = opts(action, &input);
            let payload = arguments(action, &opt, None).unwrap();
            assert_eq!(payload, json!({"drive":expected}));
            dispatch(action, &opt, payload, |cmd, _| {
                assert_eq!(
                    cmd,
                    if action == Command::RunNow {
                        "headless_run_now"
                    } else {
                        "headless_cancel"
                    }
                );
                Ok(state())
            })
            .unwrap();
        }
        assert!(arguments(Command::Cancel, &Options::default(), None).is_err());
        let input = ["--all".to_string()];
        assert_eq!(
            arguments(Command::Cancel, &opts(Command::Cancel, &input), None).unwrap(),
            json!({})
        );
    }
}
