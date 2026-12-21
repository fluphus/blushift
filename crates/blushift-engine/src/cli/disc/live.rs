use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::super::{
    EXIT_EXPORT_FAILED, EXIT_OPERATION_FAILED, EXIT_SOURCE, EXIT_TOOL_MISSING, command_failure,
    error_code_from_message, pretty_json,
};
use super::{CliOutcome, Command, Request, Selection, success};
use crate::commands::{
    self, BdRipLastJobDto, BdRipRequestDto, DiscListTitlesRequest, MakemkvBackupLastJobDto,
    MakemkvBackupRequestDto,
};
use crate::disc::drives::{DRIVE_CDROM, real_drive_type};
use crate::makemkv::titles::DiscTitlesDto;
use crate::{headless_runner, runtime::EngineRuntime};

const POLL: Duration = Duration::from_millis(100);
const CANCEL_GRACE: Duration = Duration::from_secs(15);

struct Report {
    json: Value,
    human: String,
}

#[derive(Debug)]
struct Failure {
    code: &'static str,
    exit_code: i32,
    message: &'static str,
    result: Option<Value>,
}

impl Failure {
    const fn new(code: &'static str, exit_code: i32, message: &'static str) -> Self {
        Self {
            code,
            exit_code,
            message,
            result: None,
        }
    }

    fn from_engine(code: &str, fallback_exit: i32) -> Self {
        // Keep an allowlist of machine codes. Raw tool output can contain settings and keys.
        match code {
            "DISC_LAYOUT_CHANGED" => Self::new(
                "DISC_LAYOUT_CHANGED",
                EXIT_SOURCE,
                "当前光盘布局与之前的片单不符，请重新执行 disc titles",
            ),
            "MAKEMKV_MISSING" => Self::new(
                "MAKEMKV_MISSING",
                EXIT_TOOL_MISSING,
                "未找到已安装的 MakeMKV 命令行工具",
            ),
            "DRIVE_BUSY" | "MAKEMKV_PROBE_BUSY" | "MAKEMKV_RIP_BUSY" | "MAKEMKV_BACKUP_BUSY" => {
                Self::new("DRIVE_BUSY", EXIT_SOURCE, "所选光驱正在使用中")
            }
            "MAKEMKV_NO_DISC" => Self::new("MAKEMKV_NO_DISC", EXIT_SOURCE, "所选光驱中没有介质"),
            "MAKEMKV_DRIVE_NOT_FOUND" | "INVALID_DRIVE" | "MAKEMKV_INVALID_DRIVE" => {
                Self::new("MAKEMKV_DRIVE_NOT_FOUND", EXIT_SOURCE, "未找到所选光驱")
            }
            "MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED" => Self::new(
                "MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED",
                EXIT_SOURCE,
                "已挂载的 BDMV 缺少 AACS/ 和 discatt.dat，已阻止 MakeMKV 打开以避免崩溃。可用 chapter scan 读取 MPLS 章节。",
            ),
            "MAKEMKV_OPEN_FAILED" => Self::new(
                "MAKEMKV_OPEN_FAILED",
                EXIT_SOURCE,
                "MakeMKV 无法打开所选光盘",
            ),
            "MAKEMKV_OUTPUT_DIR_INVALID"
            | "MAKEMKV_INVALID_OUTPUT_DIR"
            | "MAKEMKV_INVALID_DESTINATION" => {
                Self::new("DISC_OUTPUT_INVALID", EXIT_SOURCE, "无法使用指定的输出路径")
            }
            "MAKEMKV_CANCELLED" => Stop::Interrupt.failure(false),
            "MAKEMKV_TIMEOUT" => {
                Self::new("MAKEMKV_TIMEOUT", EXIT_OPERATION_FAILED, "MakeMKV 操作超时")
            }
            "MAKEMKV_KILL_UNCONFIRMED" | "CHILD_CLEANUP_UNCONFIRMED" => kill_unconfirmed(),
            "MAKEMKV_HK_UNAVAILABLE" | "MAKEMKV_HK_STALLED" => Self::new(
                "MAKEMKV_HK_UNAVAILABLE",
                fallback_exit,
                "MakeMKV 无法取得所需的光盘密钥",
            ),
            "MAKEMKV_STALLED" => {
                Self::new("MAKEMKV_STALLED", fallback_exit, "MakeMKV 长时间没有响应")
            }
            "MAKEMKV_SPAWN_FAILED" => Self::new(
                "MAKEMKV_SPAWN_FAILED",
                EXIT_OPERATION_FAILED,
                "无法启动 MakeMKV",
            ),
            "MAKEMKV_EXIT_FAILED" | "MAKEMKV_FAILED_MESSAGE" => {
                Self::new("MAKEMKV_EXIT_FAILED", fallback_exit, "MakeMKV 报告操作失败")
            }
            "MAKEMKV_PARTIAL" => {
                Self::new("MAKEMKV_PARTIAL", EXIT_EXPORT_FAILED, "只完成了部分标题")
            }
            "MAKEMKV_NO_OUTPUT" => Self::new(
                "MAKEMKV_NO_OUTPUT",
                EXIT_EXPORT_FAILED,
                "MakeMKV 未生成可确认的产物",
            ),
            _ => Self::new("DISC_OPERATION_FAILED", fallback_exit, "光盘操作失败"),
        }
    }
}

fn kill_unconfirmed() -> Failure {
    Failure::new(
        "MAKEMKV_KILL_UNCONFIRMED",
        EXIT_OPERATION_FAILED,
        "未确认 MakeMKV 进程已退出",
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Interrupt,
    Deadline,
}

impl Stop {
    fn requested(elapsed: Duration, interrupted: bool, timeout: Duration) -> Option<Self> {
        if interrupted {
            Some(Self::Interrupt)
        } else {
            (elapsed >= timeout).then_some(Self::Deadline)
        }
    }

    fn failure(self, unconfirmed: bool) -> Failure {
        let (code, message) = match (self, unconfirmed) {
            (Self::Interrupt, false) => ("DISC_CANCELLED", "光盘操作已取消"),
            (Self::Deadline, false) => ("DISC_TIMEOUT", "已达到操作时限"),
            (Self::Interrupt, true) => ("DISC_CANCEL_UNCONFIRMED", "收到中断后未确认操作终态"),
            (Self::Deadline, true) => ("DISC_TIMEOUT_UNCONFIRMED", "达到时限后未确认操作终态"),
        };
        Failure::new(code, EXIT_OPERATION_FAILED, message)
    }
}

enum Work {
    ReadComplete(Report),
    ExportStarted(String),
}

pub(super) fn run(
    program: &str,
    command: Command,
    request: Request,
    json_mode: bool,
) -> CliOutcome {
    match run_live(command, request) {
        Ok(report) => success(command, json_mode, report.json, report.human),
        Err(failure) => {
            let message = format!("[{}] {}", failure.code, failure.message);
            let mut outcome = command_failure(
                program,
                command.name(),
                json_mode,
                failure.exit_code,
                &message,
            );
            if let Some(result) = failure.result {
                if json_mode {
                    let mut envelope: Value = serde_json::from_str(&outcome.stdout)
                        .expect("command_failure JSON envelope");
                    envelope["result"] = result;
                    outcome.stdout = pretty_json(&envelope);
                } else if let Some(output) = result["output"].as_str() {
                    outcome.stderr.push_str(&format!("输出路径 {output}\n"));
                } else if let Some(job) = result["duplicateJobId"].as_str() {
                    outcome.stderr.push_str(&format!("抓取记录 {job}\n"));
                }
            }
            outcome
        }
    }
}

fn run_live(command: Command, request: Request) -> Result<Report, Failure> {
    static SIGNAL_HANDLERS: Once = Once::new();
    SIGNAL_HANDLERS.call_once(headless_runner::install_signal_handlers);

    let start = Instant::now();
    let timeout = request.timeout;
    let runtime = EngineRuntime::new();
    let worker_runtime = Arc::clone(&runtime);
    let (send, receive) = mpsc::channel();
    thread::Builder::new()
        .name("blushift-disc-cli".to_string())
        .spawn(move || {
            let _ = send.send(start_work(&worker_runtime, command, request, start));
        })
        .map_err(|_| {
            Failure::new(
                "DISC_WORKER_FAILED",
                EXIT_OPERATION_FAILED,
                "无法启动光盘工作线程",
            )
        })?;

    let mut job_id = None;
    supervise(
        timeout,
        || {
            if job_id.is_none() {
                match receive.try_recv() {
                    Ok(Ok(Work::ExportStarted(id))) => job_id = Some(id),
                    Ok(Ok(Work::ReadComplete(report))) => return Some(Ok(report)),
                    Ok(Err(error)) => return Some(Err(error)),
                    Err(mpsc::TryRecvError::Empty) => return None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Some(Err(Failure::new(
                            "DISC_WORKER_FAILED",
                            EXIT_OPERATION_FAILED,
                            "光盘工作线程提前退出",
                        )));
                    }
                }
            }
            poll_export(&runtime, command, job_id.as_deref().expect("export job id"))
        },
        || (start.elapsed(), headless_runner::stop_requested()),
        // This runtime belongs to one invocation. Shutting down the relevant engine
        // state cancels the active probe/export even during startup before it returns
        // an ID, and closes the gate to any subsequent title probe or export.
        || match command {
            Command::Probe => {}
            Command::Titles | Command::Rip => runtime.bd_rip.begin_shutdown(),
            Command::Backup => runtime.bd_backup.begin_shutdown(),
        },
        || thread::sleep(POLL),
    )
}

fn supervise<T>(
    timeout: Duration,
    mut poll: impl FnMut() -> Option<Result<T, Failure>>,
    mut clock: impl FnMut() -> (Duration, bool),
    mut cancel: impl FnMut(),
    mut wait: impl FnMut(),
) -> Result<T, Failure> {
    let mut stopping = None;
    loop {
        if let Some(result) = poll() {
            // A genuine failure or successful commit may race with the interrupt.
            return result.map_err(|failure| {
                if matches!(stopping, Some((Stop::Deadline, _))) && failure.code == "DISC_CANCELLED"
                {
                    Failure {
                        result: failure.result,
                        ..Stop::Deadline.failure(false)
                    }
                } else {
                    failure
                }
            });
        }
        let (elapsed, interrupted) = clock();
        if stopping.is_none() {
            stopping =
                Stop::requested(elapsed, interrupted, timeout).map(|reason| (reason, elapsed));
        }
        if let Some((reason, requested_at)) = stopping {
            if elapsed.saturating_sub(requested_at) >= CANCEL_GRACE {
                return Err(reason.failure(true));
            }
            // A command may have passed the engine's shutdown check just before the
            // gate closed. Repeat while pending to cover a late slot registration.
            cancel();
        }
        wait();
    }
}

fn start_work(
    runtime: &Arc<EngineRuntime>,
    command: Command,
    request: Request,
    start: Instant,
) -> Result<Work, Failure> {
    let stop = || {
        Stop::requested(
            start.elapsed(),
            headless_runner::stop_requested(),
            request.timeout,
        )
    };
    let check = || stop().map_or(Ok(()), |reason| Err(reason.failure(false)));
    let engine_error = |error: &str, fallback_exit| {
        let code = error_code_from_message(error);
        let failure = Failure::from_engine(&code, fallback_exit);
        let closed = code == "MAKEMKV_INTERNAL_ERROR"
            && match command {
                Command::Probe => false,
                Command::Titles | Command::Rip => runtime.bd_rip.is_shutting_down(),
                Command::Backup => runtime.bd_backup.is_shutting_down(),
            };
        if (closed || failure.code == "DISC_CANCELLED")
            && let Some(reason) = stop()
        {
            return reason.failure(false);
        }
        failure
    };

    check()?;
    if request
        .source
        .drive()
        .is_some_and(|slot| real_drive_type(slot) != DRIVE_CDROM)
    {
        return Err(Failure::from_engine("MAKEMKV_DRIVE_NOT_FOUND", EXIT_SOURCE));
    }
    check()?;
    if let Some(output) = request.output.as_deref() {
        validate_destination(Path::new(output), command)?;
        check()?;
    }
    let drive = request.source.drive().map(commands::format_drive_id);
    let (iso_path, file_path) = request.source.paths();
    match command {
        Command::Probe => {
            let drive = drive.expect("probe requires a drive");
            let info = commands::disc_probe_drive(runtime, drive.clone(), Some(false))
                .map_err(|error| engine_error(&error, EXIT_OPERATION_FAILED))?;
            let mut disc = json!({
                "kind": info.kind,
                "label": info.label,
                "size_bytes": info.size_bytes,
                "detection": info.detection,
            });
            let mut human = format!("{drive} {}\n{}\n", info.kind.label_zh(), info.detail);
            if let Some(platform) = info.play_station {
                disc["playStation"] = json!(platform);
                if let Some(name) = disc["playStation"].as_str() {
                    human.push_str(&format!("PlayStation · {}\n", name.to_ascii_uppercase()));
                }
            }
            Ok(Work::ReadComplete(Report {
                json: json!({"drive": drive, "disc": disc}),
                human,
            }))
        }
        Command::Titles | Command::Rip => {
            let titles = commands::disc_list_titles(
                runtime,
                Some(DiscListTitlesRequest {
                    drive: drive.clone(),
                    iso_path: iso_path.clone(),
                    file_path: file_path.clone(),
                    minlength: Some(0),
                    force_refresh: Some(true),
                    noscan: Some(true),
                    upnp: Some(false),
                    bind_ip: Some(String::new()),
                    bind_port: Some(0),
                    ..Default::default()
                }),
            )
            .map_err(|error| engine_error(&error, EXIT_OPERATION_FAILED))?;
            if titles.kill_unconfirmed {
                return Err(kill_unconfirmed());
            }
            if command == Command::Titles {
                return Ok(Work::ReadComplete(titles_report(&request.source, titles)));
            }
            check()?;
            check_layout(
                request.expected_layout_key.as_deref(),
                &titles.guide.layout_key,
            )?;
            let selection = request.selection.expect("rip selection was validated");
            let available_ids: Vec<_> = titles.titles.iter().map(|title| title.id).collect();
            let (title_ids, all_title_count) =
                validate_titles(selection, &available_ids, Some(&titles))?;
            let output = request.output.expect("rip output was validated");
            // Title discovery can take minutes. Recheck just before handing off the target.
            validate_destination(Path::new(&output), command)?;
            check()?;
            let started = commands::makemkv_rip_start(
                runtime,
                BdRipRequestDto {
                    expected_layout_key: Some(titles.guide.layout_key),
                    drive,
                    iso_path,
                    file_path,
                    all: Some(all_title_count.is_some()),
                    all_title_count,
                    title_ids,
                    output_dir: output,
                    minlength: Some(0),
                    clean_partial: Some(false),
                    noscan: Some(true),
                    upnp: Some(false),
                    bind_ip: Some(String::new()),
                    bind_port: Some(0),
                    ..Default::default()
                },
            )
            .map_err(|error| engine_error(&error, EXIT_EXPORT_FAILED))?;
            Ok(Work::ExportStarted(started.job_id))
        }
        Command::Backup => {
            let destination = request.output.expect("backup output was validated");
            let started = commands::makemkv_backup_start(
                runtime,
                MakemkvBackupRequestDto {
                    drive,
                    destination,
                    decrypt: Some(false),
                    noscan: Some(true),
                    upnp: Some(false),
                    bind_ip: Some(String::new()),
                    bind_port: Some(0),
                    ..Default::default()
                },
            )
            .map_err(|error| engine_error(&error, EXIT_EXPORT_FAILED))?;
            Ok(Work::ExportStarted(started.job_id))
        }
    }
}

fn check_layout(expected: Option<&str>, actual: &str) -> Result<(), Failure> {
    if expected.is_some_and(|key| key != actual) {
        return Err(Failure::from_engine("DISC_LAYOUT_CHANGED", EXIT_SOURCE));
    }
    Ok(())
}

fn validate_titles(
    selection: Selection,
    available_ids: &[u32],
    disc: Option<&DiscTitlesDto>,
) -> Result<(Option<Vec<u32>>, Option<u32>), Failure> {
    if available_ids.is_empty() {
        return Err(Failure::new(
            "DISC_NO_TITLES",
            EXIT_SOURCE,
            "所选光盘没有可导出的标题",
        ));
    }
    match selection {
        Selection::Smart => {
            let manual = || {
                Failure::new(
                    "DISC_SELECTION_REQUIRED",
                    EXIT_SOURCE,
                    "无法安全地自动选片。请用 disc titles 核对后指定 --title ID。",
                )
            };
            let disc = disc.ok_or_else(manual)?;
            let guide = &disc.guide;
            let ids = crate::headless_daemon::smart_ids(disc, 0)
                .filter(|ids| ids.len() <= super::MAX_TITLE_IDS)
                .ok_or_else(manual)?;
            if let Some(job) = crate::capture_history::saved_job_id(&guide.layout_key, "mkv", ids) {
                return Err(Failure {
                    result: Some(json!({ "duplicateJobId": job })),
                    ..Failure::new(
                        "DISC_ALREADY_SAVED",
                        EXIT_SOURCE,
                        "相同标题已有输出。请用 history 查看记录，或指定 --title ID 再次保存。",
                    )
                });
            }
            Ok((Some(ids.to_vec()), None))
        }
        Selection::All => {
            let count = u32::try_from(available_ids.len()).unwrap_or(u32::MAX);
            Ok((None, Some(count)))
        }
        Selection::Titles(ids) => {
            if ids.iter().any(|id| !available_ids.contains(id)) {
                return Err(Failure::new(
                    "DISC_TITLE_NOT_FOUND",
                    EXIT_SOURCE,
                    "所选光盘中缺少请求的标题 ID",
                ));
            }
            Ok((Some(ids), None))
        }
    }
}

fn validate_destination(path: &Path, command: Command) -> Result<(), Failure> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Ok(metadata) if command == Command::Rip && metadata.is_dir() => {
            match fs::read_dir(path).map(|mut entries| entries.next()) {
                Ok(None) => Ok(()),
                Ok(Some(Ok(_))) => Err(Failure::new(
                    "DISC_OUTPUT_EXISTS",
                    EXIT_SOURCE,
                    "MKV 导出要求空目录或尚不存在的目标路径",
                )),
                _ => Err(Failure::from_engine(
                    "MAKEMKV_OUTPUT_DIR_INVALID",
                    EXIT_SOURCE,
                )),
            }
        }
        Ok(_) => Err(Failure::new(
            "DISC_OUTPUT_EXISTS",
            EXIT_SOURCE,
            "指定的输出路径已存在",
        )),
        Err(_) => Err(Failure::from_engine(
            "MAKEMKV_OUTPUT_DIR_INVALID",
            EXIT_SOURCE,
        )),
    }
}

fn titles_report(source: &super::Source, disc: DiscTitlesDto) -> Report {
    use std::fmt::Write as _;

    let mut human = format!("{} {} 个标题\n", source.display(), disc.titles.len());
    let _ = writeln!(human, "布局 {}", disc.guide.layout_key);
    if let Some(label) = disc.guide.display_name() {
        let _ = writeln!(human, "{label}");
    }
    if disc.guide.needs_review || disc.salvaged {
        human.push_str("需手动核对标题\n");
    }
    if !disc.guide.recommended_ids.is_empty() {
        let _ = writeln!(human, "建议编号 {:?}", disc.guide.recommended_ids);
    }
    let titles: Vec<_> = disc
        .titles
        .iter()
        .map(|title| {
            let item = disc.guide.matches.iter().find(|m| m.title_id == title.id);
            let episode = item
                .and_then(|m| {
                    let mut number = format!("S{:02}E{:02}", m.season?, m.episode?);
                    if let Some(end) = m.end_episode {
                        let _ = write!(number, "-E{end:02}");
                    }
                    Some(format!("{number} "))
                })
                .unwrap_or_default();
            let name = item
                .map(|m| m.name.as_str())
                .filter(|s| !s.is_empty())
                .or(title.name.as_deref())
                .unwrap_or("");
            let _ = writeln!(
                human,
                "  {}  {}  {episode}{name}{}",
                title.id,
                title.duration_label,
                if title.suspected_fake {
                    " [疑似假轨]"
                } else {
                    ""
                }
            );
            json!({
                "id": title.id,
                "name": title.name,
                "duration_seconds": title.duration_seconds,
                "size_bytes": title.size_bytes,
                "chapters": title.chapters,
                "source_mpls": title.source_mpls,
                "segment_map": title.segment_map,
                "suspected_fake": title.suspected_fake,
            })
        })
        .collect();
    Report {
        json: json!({
            "drive": source.drive().map(commands::format_drive_id),
            "source": source.display(),
            "disc": { "name": disc.disc.name, "media_kind": disc.disc.media_kind },
            "titles": titles,
            "guide": disc.guide,
            "similarLongTitles": disc.similar_long_titles,
            "elapsed_ms": disc.elapsed_ms,
            "salvaged": disc.salvaged,
        }),
        human,
    }
}

fn poll_export(
    runtime: &Arc<EngineRuntime>,
    command: Command,
    job_id: &str,
) -> Option<Result<Report, Failure>> {
    let active = match command {
        Command::Rip => {
            let status = commands::makemkv_rip_status(runtime);
            if let Some(last) = status.last.into_iter().find(|last| last.job_id == job_id) {
                return Some(rip_report(last));
            }
            status.active.iter().any(|active| active.job_id == job_id)
        }
        Command::Backup => {
            let (active, last) = commands::backup_job_state(runtime, job_id);
            if let Some(last) = last {
                return Some(backup_report(last));
            }
            active.is_some()
        }
        _ => false,
    };
    (!active).then(|| {
        Err(Failure::new(
            "DISC_JOB_STATE_MISSING",
            EXIT_OPERATION_FAILED,
            "未找到该任务的活动状态或终态",
        ))
    })
}

fn rip_report(last: BdRipLastJobDto) -> Result<Report, Failure> {
    let (result, unconfirmed) = match last.result {
        Some(result) => (
            json!({
                "job_id": last.job_id,
                "drive": last.drive,
                "output": last.output_dir,
                "status": result.status,
                "outputs": result.outputs,
                "partial_outputs": result.partial_outputs,
                "titles_completed": result.titles_completed,
                "titles_total": result.titles_total,
                "pending_titles": result.pending_titles,
                "manifest_path": result.manifest_path,
                "kill_unconfirmed": result.kill_unconfirmed,
            }),
            result.kill_unconfirmed,
        ),
        None => (
            json!({
                "job_id": last.job_id, "drive": last.drive, "output": last.output_dir, "status": "failed",
            }),
            false,
        ),
    };
    let code = last.error.as_ref().map_or("", |error| error.code.as_str());
    export_report(last.ok, code, unconfirmed, result)
}

fn backup_report(last: MakemkvBackupLastJobDto) -> Result<Report, Failure> {
    let (result, unconfirmed) = match last.result {
        Some(result) => (
            json!({
                "job_id": last.job_id,
                "drive": last.drive,
                "output": last.destination,
                "decrypt": last.decrypt,
                "status": result.status,
                "outputs": result.created_entries,
                "partial_outputs": result.retained_partials,
                "kill_unconfirmed": result.kill_unconfirmed,
            }),
            result.kill_unconfirmed,
        ),
        None => (
            json!({
                "job_id": last.job_id, "drive": last.drive, "output": last.destination, "status": "failed",
            }),
            false,
        ),
    };
    let code = last.error.as_ref().map_or("", |error| error.code.as_str());
    export_report(last.ok, code, unconfirmed, result)
}

fn export_report(
    ok: bool,
    code: &str,
    unconfirmed: bool,
    result: Value,
) -> Result<Report, Failure> {
    if ok && !unconfirmed && result["status"] == "success" {
        let output = result["output"]
            .as_str()
            .expect("export result has an output path");
        return Ok(Report {
            human: format!("光盘导出完成\n输出路径 {output}\n"),
            json: json!({ "result": result }),
        });
    }
    let failure = if unconfirmed {
        kill_unconfirmed()
    } else {
        Failure::from_engine(code, EXIT_EXPORT_FAILED)
    };
    Err(Failure {
        result: Some(result),
        ..failure
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn reported_layout_is_checked_before_any_output_is_started() {
        assert!(check_layout(None, "v1:new").is_ok());
        assert!(check_layout(Some("weak:abc"), "weak:abc").is_ok());
        let err = check_layout(Some("v1:old"), "v1:new").unwrap_err();
        assert_eq!(err.code, "DISC_LAYOUT_CHANGED");
        assert_eq!(err.exit_code, EXIT_SOURCE);
    }

    #[test]
    fn rip_selection_must_match_the_fresh_title_list() {
        assert_eq!(
            validate_titles(Selection::Titles(vec![9, 0]), &[0, 4, 9], None).unwrap(),
            (Some(vec![9, 0]), None),
        );
        assert_eq!(
            validate_titles(Selection::All, &[0, 4, 9], None).unwrap(),
            (None, Some(3)),
        );
        assert_eq!(
            validate_titles(Selection::Titles(vec![1]), &[0, 4, 9], None)
                .unwrap_err()
                .code,
            "DISC_TITLE_NOT_FOUND",
        );
        assert_eq!(
            validate_titles(Selection::All, &[], None).unwrap_err().code,
            "DISC_NO_TITLES",
        );
    }

    #[test]
    fn late_interrupt_preserves_the_terminal_result() {
        let step = Cell::new(0);
        let requests = Cell::new(0);
        let result = supervise(
            Duration::from_secs(60),
            || (step.get() == 1).then_some(Ok(42)),
            || (Duration::ZERO, true),
            || requests.set(requests.get() + 1),
            || step.set(step.get() + 1),
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(requests.get(), 1);
    }

    #[test]
    fn timeout_preserves_partial_outputs_on_confirmed_cancellation() {
        let step = Cell::new(0);
        let result: Result<(), Failure> = supervise(
            Duration::from_secs(1),
            || {
                (step.get() == 1).then(|| {
                    Err(Failure {
                        result: Some(json!({ "partial_outputs": ["part.mkv"] })),
                        ..Stop::Interrupt.failure(false)
                    })
                })
            },
            || (Duration::from_secs(1), false),
            || {},
            || step.set(step.get() + 1),
        );
        let failure = result.unwrap_err();
        assert_eq!(failure.code, "DISC_TIMEOUT");
        assert_eq!(failure.result.unwrap()["partial_outputs"][0], "part.mkv");
    }

    #[test]
    fn cancellation_grace_is_bounded_and_shutdown_covers_late_registration() {
        let elapsed = Cell::new(Duration::ZERO);
        let requests = Cell::new(0);
        let failure = supervise::<()>(
            Duration::from_secs(60),
            || None,
            || (elapsed.get(), true),
            || requests.set(requests.get() + 1),
            || elapsed.set(elapsed.get() + Duration::from_secs(1)),
        )
        .unwrap_err();
        assert_eq!(elapsed.get(), CANCEL_GRACE);
        assert_eq!(requests.get(), CANCEL_GRACE.as_secs());
        assert_eq!(failure.code, "DISC_CANCEL_UNCONFIRMED");
    }

    #[test]
    fn engine_failures_use_only_allowlisted_codes_and_messages() {
        let error = "[MAKEMKV_EXIT_FAILED] LICENSE_KEY=example-secret";
        let failure = Failure::from_engine(&error_code_from_message(error), EXIT_EXPORT_FAILED);
        assert_eq!(failure.code, "MAKEMKV_EXIT_FAILED");
        assert_eq!(failure.exit_code, EXIT_EXPORT_FAILED);
        assert!(!failure.message.contains("example-secret"));
        let guarded =
            Failure::from_engine("MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED", EXIT_EXPORT_FAILED);
        assert_eq!(guarded.code, "MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED");
        assert_eq!(guarded.exit_code, EXIT_SOURCE);
        assert!(guarded.message.contains("chapter scan"));
        let failure = Failure::from_engine("EXAMPLE_SECRET", EXIT_EXPORT_FAILED);
        assert_eq!(failure.code, "DISC_OPERATION_FAILED");
    }

    #[test]
    fn partial_export_and_unconfirmed_cleanup_are_errors_with_result_data() {
        let result = json!({ "output": "film", "status": "partial", "outputs": ["one.mkv"] });
        let Err(partial) = export_report(false, "MAKEMKV_PARTIAL", false, result.clone()) else {
            panic!("partial export returned success");
        };
        assert_eq!(partial.code, "MAKEMKV_PARTIAL");
        assert_eq!(partial.result, Some(result));
        let result = json!({ "output": "film", "status": "success", "kill_unconfirmed": true });
        let Err(unconfirmed) = export_report(true, "", true, result.clone()) else {
            panic!("unconfirmed cleanup returned success");
        };
        assert_eq!(unconfirmed.code, "MAKEMKV_KILL_UNCONFIRMED");
        assert_eq!(unconfirmed.result, Some(result));
    }
}
