use std::io::{self, Read};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{Command, Failure, Options, Response, invalid};
use crate::capture_history::{self as history, CaptureQuery};
use crate::cli::{EXIT_OPERATION_FAILED, EXIT_SOURCE};
use crate::video_meta::episodes::RecordedEpisode;

const MAX_BYTES: u64 = 4 * 1024 * 1024;

pub(super) fn read<T: DeserializeOwned>(path: &str, stdin: Option<&str>) -> Result<T, Failure> {
    let input: Box<dyn Read + '_> = match (path, stdin) {
        ("-", Some(text)) => Box::new(text.as_bytes()),
        ("-", None) => Box::new(io::stdin().lock()),
        (path, _) => {
            if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
                return Err(invalid("请提供普通 JSON 文件或 -"));
            }
            let file = std::fs::File::open(path)
                .map_err(|_| Failure(EXIT_SOURCE, "[CLI_INPUT_READ] 无法打开 JSON 文件".into()))?;
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                return Err(invalid("请提供普通 JSON 文件或 -"));
            }
            Box::new(file)
        }
    };
    let mut bytes = Vec::new();
    input
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure(EXIT_SOURCE, "[CLI_INPUT_READ] 无法读取 JSON".into()))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("JSON 不得超过 4 MiB"));
    }
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).map_err(|e| {
        invalid(format!(
            "JSON 格式或字段错误（第 {} 行，第 {} 列），请查看 schema。",
            e.line(),
            e.column()
        ))
    })
}

pub(super) fn input_schema(command: Command) -> Value {
    if command == Command::Check {
        return json!({"oneOf":[
            {"type":"object","required":["kind","jobId"],"additionalProperties":false,
                "properties":{"kind":{"const":"job"},"jobId":{"type":"string","pattern":"^[a-zA-Z0-9-]{1,128}$"}}},
            {"type":"object","required":["kind","layoutKey","titleIds"],"additionalProperties":false,
                "properties":{"kind":{"const":"mkv"},"layoutKey":{"type":"string","pattern":"^v1:[0-9a-f]{64}$"},
                "titleIds":{"type":"array","minItems":1,"maxItems":4096,"uniqueItems":true,"items":{"type":"integer","minimum":0,"maximum":u32::MAX}}}},
            {"type":"object","required":["kind","toc"],"additionalProperties":false,
                "properties":{"kind":{"const":"cd"},"toc":{"type":"object","description":"cd probe 返回的 toc。","required":["leadoutLba","audioTrackCount","dataTrackCount","totalFrames","tracks"],
                   "properties":{"tracks":{"type":"array","minItems":1,"maxItems":99,"items":{"type":"object",
                     "required":["number","kind","startLba","pregapFrames","lengthFrames"],
                     "properties":{"kind":{"enum":["audio","data"]}}}}}}}}
        ]});
    }
    json!({"type":"array","minItems":1,"maxItems":512,"items":{
        "type":"object","additionalProperties":false,
        "required":["fileIndex","showTitle","season","episode","title"],
        "properties":{"fileIndex":{"type":"integer","minimum":0},"showTitle":{"type":"string"},
            "season":{"type":"integer","minimum":0,"maximum":9999},"episode":{"type":"integer","minimum":1,"maximum":99999},
            "title":{"type":"string"},"plot":{"type":"string"},"aired":{"type":"string"},
            "runtimeMinutes":{"type":"integer","minimum":0,"maximum":u32::MAX}}
    }})
}

fn validate(query: &CaptureQuery) -> Result<(), Failure> {
    let valid = match query {
        CaptureQuery::Job { job_id } => history::valid_job_id(job_id),
        CaptureQuery::Mkv {
            layout_key,
            title_ids,
        } => {
            crate::cli::disc::valid_layout_key(layout_key)
                && (1..=4096).contains(&title_ids.len())
                && title_ids
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == title_ids.len()
        }
        CaptureQuery::Cd { toc } => (1..=99).contains(&toc.tracks.len()),
    };
    if valid {
        Ok(())
    } else {
        Err(invalid("记录编号、布局、标题或 CD 目录无效"))
    }
}

pub(super) fn execute(action: Command, opts: &Options, stdin: Option<&str>) -> Response {
    let values = &opts.values;
    let dry = values.contains_key("--dry-run");
    if action == Command::Check {
        let query = match (values.get("--job"), values.get("--query")) {
            (Some(id), None) => CaptureQuery::Job {
                job_id: id.to_string(),
            },
            (None, Some(path)) => read(path, stdin)?,
            _ => return Err(invalid("请在 --job 和 --query 之间选择一种")),
        };
        validate(&query)?;
        let result = history::check(query).map_err(|e| Failure(EXIT_SOURCE, e))?;
        let mut text = String::new();
        if let Some(checked) = &result {
            use std::fmt::Write;
            let _ = writeln!(
                text,
                "{}  {}  {}",
                checked.record.job_id, checked.record.outcome, checked.record.name
            );
            for (i, (file, ok)) in checked
                .record
                .files
                .iter()
                .zip(&checked.available)
                .enumerate()
            {
                let _ = writeln!(
                    text,
                    "  {i}  {}  {}",
                    if *ok { "可用" } else { "缺失或已变更" },
                    file.path
                );
            }
        } else {
            text.push_str("没有匹配的抓取记录。\n");
        }
        return Ok((json!({"result":result}), text));
    }
    let job = values["--job"];
    if !history::valid_job_id(job) {
        return Err(invalid("--job 需要 history 返回的有效编号"));
    }
    let failed = |e| Failure(EXIT_OPERATION_FAILED, e);
    if action == Command::Forget {
        if dry {
            history::check(CaptureQuery::Job { job_id: job.into() })
                .map_err(|e| Failure(EXIT_SOURCE, e))?
                .ok_or_else(|| {
                    Failure(
                        EXIT_SOURCE,
                        "[CAPTURE_HISTORY_NOT_FOUND] 找不到此记录".into(),
                    )
                })?;
        } else {
            history::forget(job).map_err(failed)?;
        }
        let verb = if dry { "将移除" } else { "已移除" };
        return Ok((
            json!({"jobId":job,"dryRun":dry,"forgotten":!dry}),
            format!("{verb}记录 {job}，保留所有文件。\n"),
        ));
    }
    let entries: Vec<RecordedEpisode> = read(values["--entries"], stdin)?;
    if !(1..=512).contains(&entries.len()) {
        return Err(invalid("每批需要 1 到 512 条分集资料"));
    }
    let paths = if dry {
        history::preview_nfos(job, entries)
    } else {
        history::write_nfos(job, entries)
    }
    .map_err(failed)?;
    let verb = if dry { "将新建" } else { "已写入" };
    let text = format!("{verb} {} 个 NFO 文件\n{}\n", paths.len(), paths.join("\n"));
    Ok((json!({"jobId":job,"dryRun":dry,"paths":paths}), text))
}
