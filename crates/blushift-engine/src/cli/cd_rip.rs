//! Synchronous, single-drive CD ripping for the unified CLI.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path};
use std::sync::Once;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    CliOutcome, EXIT_EXPORT_FAILED, EXIT_OPERATION_FAILED, EXIT_SOURCE, EXIT_TOOL_MISSING,
    EXIT_USAGE, REPORT_SCHEMA_VERSION, args_json_mode, command_failure, error_code_from_message,
    pretty_json, usage_error,
};
use crate::cd::{encoder, pipeline};
use crate::commands::{self, CdActiveJobDto, CdJobStatusDto, CdLastJobDto, CdRipRequestDto};
use crate::{headless_runner, runtime::EngineRuntime};

const COMMAND: &str = "cd rip";
pub(super) const USAGE: &str =
    "cd rip --request <JSON_PATH|-> [--dry-run] [--timeout-seconds N] [--progress] [--json]";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const CANCEL_GRACE: Duration = Duration::from_secs(15);

pub(super) fn run(program_name: &str, args: &[String], stdin: Option<&str>) -> CliOutcome {
    // The enclosing `cd` router passes a slice starting at `rip`.
    let args = args.get(1..).unwrap_or_default();
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(message) => return usage_error(program_name, COMMAND, args_json_mode(args), &message),
    };
    if options.help {
        return if options.json {
            CliOutcome::ok(pretty_json(&json!({
                "ok": true,
                "schema_version": REPORT_SCHEMA_VERSION,
                "command": COMMAND,
                "help": schema(program_name),
            })))
        } else {
            CliOutcome::ok(help_text(program_name))
        };
    }
    let Some(path) = options.request else {
        return usage_error(
            program_name,
            COMMAND,
            options.json,
            "缺少 --request <JSON_PATH|->",
        );
    };
    let prepared = read_request(path, stdin).and_then(|dto| {
        let plan = validate_request(&dto)?;
        Ok((dto, plan))
    });
    let (dto, plan) = match prepared {
        Ok(prepared) => prepared,
        Err(message) => {
            let exit_code = if message.starts_with("[CD_REQUEST_IO]") {
                EXIT_SOURCE
            } else {
                EXIT_USAGE
            };
            return command_failure(program_name, COMMAND, options.json, exit_code, &message);
        }
    };
    if options.dry_run {
        return dry_run_outcome(&plan, options.json);
    }
    live_outcome(
        program_name,
        options.json,
        run_live(dto, &plan, options.timeout, options.progress),
    )
}

fn live_outcome(
    program_name: &str,
    json_mode: bool,
    result: Result<CdLastJobDto, String>,
) -> CliOutcome {
    match result.and_then(|last| job_outcome(last, json_mode)) {
        Ok(outcome) => outcome,
        Err(message) => {
            let exit_code = match error_code_from_message(&message).as_str() {
                "CD_TOOL_MISSING" | "CD_ENCODER_MISSING" => EXIT_TOOL_MISSING,
                "CD_INVALID_DRIVE"
                | "CD_OUTPUT_DIR_INVALID"
                | "CD_NO_DISC"
                | "CD_DEVICE_NOT_READY"
                | "CD_ACCESS_DENIED"
                | "CD_NOT_AUDIO"
                | "CD_DATA_DISC"
                | "CD_VIDEO_DISC"
                | "CD_NO_AUDIO_TRACKS"
                | "CD_DEVICE_BUSY"
                | "DRIVE_BUSY"
                | "CD_RIP_BUSY" => EXIT_SOURCE,
                "CD_CANCELLED"
                | "CD_CANCEL_UNCONFIRMED"
                | "CD_RIP_TIMEOUT"
                | "CD_RIP_TIMEOUT_UNCONFIRMED"
                | "CD_INTERNAL_ERROR"
                | "CHILD_CLEANUP_UNCONFIRMED"
                | "DRIVE_SLOT_UNCONFIRMED" => EXIT_OPERATION_FAILED,
                _ => EXIT_EXPORT_FAILED,
            };
            command_failure(program_name, COMMAND, json_mode, exit_code, &message)
        }
    }
}

#[derive(Default)]
struct Options<'a> {
    request: Option<&'a str>,
    dry_run: bool,
    timeout: Option<Duration>,
    progress: bool,
    json: bool,
    help: bool,
}

impl<'a> Options<'a> {
    fn parse(args: &'a [String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.iter().map(String::as_str);
        while let Some(token) = args.next() {
            let (flag, inline) = token
                .split_once('=')
                .map_or((token, None), |(flag, value)| (flag, Some(value)));
            let present = match flag {
                "--request" => {
                    if options.request.is_some() {
                        return Err(format!("参数 {flag} 重复"));
                    }
                    let path = inline
                        .or_else(|| {
                            args.next()
                                .filter(|path| *path == "-" || !path.starts_with('-'))
                        })
                        .filter(|path| !path.trim().is_empty())
                        .ok_or_else(|| format!("参数 {flag} 缺少 JSON 文件路径或 -"))?;
                    options.request = Some(path);
                    continue;
                }
                "--timeout-seconds" => {
                    if options.timeout.is_some() {
                        return Err(format!("参数 {flag} 重复"));
                    }
                    let seconds = inline
                        .or_else(|| args.next())
                        .filter(|value| {
                            !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
                        })
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|&seconds| seconds > 0)
                        .ok_or_else(|| format!("参数 {flag} 需要正整数秒数"))?;
                    options.timeout = Some(Duration::from_secs(seconds));
                    continue;
                }
                "--dry-run" => &mut options.dry_run,
                "--progress" => &mut options.progress,
                "--json" => &mut options.json,
                "--help" | "-h" => &mut options.help,
                _ => return Err(format!("未知参数 {token:?}")),
            };
            if inline.is_some() {
                return Err(format!("参数 {flag} 不接受值"));
            }
            if std::mem::replace(present, true) {
                return Err(format!("参数 {flag} 重复"));
            }
        }
        Ok(options)
    }
}

fn read_request(path: &str, stdin: Option<&str>) -> Result<CdRipRequestDto, String> {
    let text = if path == "-" {
        match stdin {
            Some(text) => read_bounded(text.as_bytes())?,
            None => read_bounded(io::stdin().lock())?,
        }
    } else {
        // Reject network/device namespaces and special files before opening the request.
        if path.starts_with(r"\\") || path.starts_with("//") || path.chars().any(char::is_control) {
            return Err("[CD_REQUEST_INVALID] --request 需要本机普通文件的路径或 -".to_string());
        }
        let metadata = fs::metadata(path)
            .map_err(|error| format!("[CD_REQUEST_IO] 无法访问请求文件 {path:?}：{error}"))?;
        if !metadata.is_file() {
            return Err(format!("[CD_REQUEST_IO] 请求路径 {path:?} 不是普通文件"));
        }
        if metadata.len() > MAX_REQUEST_BYTES as u64 {
            return Err(request_too_large());
        }
        let file = File::open(path)
            .map_err(|error| format!("[CD_REQUEST_IO] 无法打开请求文件 {path:?}：{error}"))?;
        read_bounded(file)?
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let invalid_json = |error| format!("[CD_REQUEST_INVALID] CdRipRequestDto JSON 无效：{error}");
    // Decode from the original JSON so serde also rejects duplicate DTO fields.
    let dto = serde_json::from_str(text).map_err(invalid_json)?;
    let value = serde_json::from_str(text).map_err(invalid_json)?;
    validate_object_keys(&value, &input_schema(), "request")
        .map_err(|message| format!("[CD_REQUEST_INVALID] {message}"))?;
    Ok(dto)
}

fn read_bounded(reader: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("[CD_REQUEST_IO] 读取请求失败：{error}"))?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(request_too_large());
    }
    String::from_utf8(bytes).map_err(|_| "[CD_REQUEST_INVALID] 请求必须使用 UTF-8".to_string())
}

fn request_too_large() -> String {
    format!("[CD_REQUEST_TOO_LARGE] 请求超过 {MAX_REQUEST_BYTES} 字节上限")
}

// DTO deserialization checks types and required fields. The CLI also rejects typos in optional
// field names, including CTDB consent, using the same field definitions it publishes in help.
fn validate_object_keys(value: &Value, schema: &Value, field: &str) -> Result<(), String> {
    if value.is_null() {
        return Ok(());
    }
    if let Some(properties) = schema["properties"].as_object() {
        let object = value
            .as_object()
            .ok_or_else(|| format!("{field} 必须是 JSON 对象"))?;
        for (key, value) in object {
            let field = format!("{field}.{key}");
            let property = properties
                .get(key)
                .ok_or_else(|| format!("未知字段 {field}"))?;
            validate_object_keys(value, property, &field)?;
        }
    } else if let (Some(values), Some(items)) = (value.as_array(), schema.get("items")) {
        for (index, value) in values.iter().enumerate() {
            validate_object_keys(value, items, &format!("{field}[{index}]"))?;
        }
    }
    Ok(())
}

fn validate_request(dto: &CdRipRequestDto) -> Result<pipeline::RipRequest, String> {
    let invalid_drive = || {
        format!(
            "[CD_INVALID_DRIVE] drive 必须指定一台本机光驱，例如 {}",
            example_drive()
        )
    };
    let drive = crate::scsi::parse_drive_letter(&dto.drive).ok_or_else(invalid_drive)?;
    #[cfg(target_os = "linux")]
    if blushift_core::linux_sys::sr_index_from_slot(drive).is_none() {
        return Err(invalid_drive());
    }
    let output_dir = local_absolute_path(&dto.output_dir)
        .ok_or_else(|| "[CD_OUTPUT_DIR_INVALID] outputDir 必须是本机绝对目录路径".to_string())?;
    let cover_path = dto
        .cover_path
        .as_deref()
        .map(|raw| {
            local_absolute_path(raw)
                .map(Path::to_path_buf)
                .ok_or_else(|| "[CD_INVALID_OPTIONS] coverPath 必须是本机绝对文件路径".to_string())
        })
        .transpose()?;
    if let Some(lyrics) = &dto.lyrics {
        for track in &lyrics.tracks {
            if track
                .import_path
                .as_deref()
                .is_some_and(|raw| local_absolute_path(raw).is_none())
            {
                return Err("[CD_INVALID_OPTIONS] importPath 必须是本机绝对文件路径".to_string());
            }
        }
    }

    // Use the pipeline's pure validator. The DTO still goes through the normal command mapping
    // at execution time, including metadata/lyrics normalization and saved local settings.
    let tracks = dto
        .metadata
        .iter()
        .flat_map(|metadata| &metadata.tracks)
        .map(|track| pipeline::TrackMetadata {
            number: track.number,
            ..Default::default()
        })
        .collect();
    let request = pipeline::RipRequest {
        drive_letter: drive,
        output_dir: output_dir.to_path_buf(),
        whole_image: dto.whole_image,
        split_tracks: dto.split_tracks,
        keep_htoa: dto.keep_htoa,
        flac_level: dto.flac_level,
        parallel_jobs: dto
            .parallel_jobs
            .unwrap_or(encoder::DEFAULT_PARALLEL_JOBS)
            .clamp(1, 8),
        offset_override: dto.offset_override,
        accurate_rip: dto.accurate_rip,
        paranoia_level: dto
            .paranoia_level
            .unwrap_or(pipeline::CD_DEFAULT_PARANOIA_LEVEL),
        max_retries: dto.max_retries.unwrap_or(pipeline::CD_DEFAULT_MAX_RETRIES),
        repeat_rips: dto.repeat_rips.unwrap_or(pipeline::CD_DEFAULT_REPEAT_RIPS),
        max_retry_rounds: dto
            .max_retry_rounds
            .unwrap_or(pipeline::CD_DEFAULT_MAX_RETRY_ROUNDS),
        ctdb: dto.ctdb,
        ctdb_repair: dto
            .ctdb_repair
            .as_ref()
            .map(|repair| pipeline::CtdbRepairRequest {
                enabled: repair.enabled,
                confirmed: repair.confirmed,
                allow_low_confidence: repair.allow_low_confidence,
            }),
        cover_path,
        metadata: pipeline::RipMetadata {
            tracks,
            ..Default::default()
        },
        lyrics: pipeline::RipLyricsOptions::default(),
        generate_sha256_manifest: dto.generate_sha256_manifest.unwrap_or(true),
    };
    request
        .validate()
        .map_err(|error| error.to_command_error())?;
    Ok(request)
}

fn local_absolute_path(raw: &str) -> Option<&Path> {
    let raw = raw.trim();
    let path = Path::new(raw);
    if !path.is_absolute()
        || raw.starts_with("//")
        || raw.chars().any(char::is_control)
        || path.components().any(|part| part == Component::ParentDir)
    {
        return None;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;

        let mut parts = path.components();
        if !matches!(parts.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
            || parts.any(|part| matches!(part, Component::Normal(name) if name.to_string_lossy().contains(':')))
        {
            return None;
        }
    }
    Some(path)
}

fn dry_run_outcome(request: &pipeline::RipRequest, json_mode: bool) -> CliOutcome {
    let drive = commands::format_drive_id(request.drive_letter);
    if !json_mode {
        return CliOutcome::ok(format!(
            "请求校验通过（dry-run）\n  光驱 {drive}\n  输出目录 {}\n",
            request.output_dir.display(),
        ));
    }
    CliOutcome::ok(pretty_json(&json!({
        "ok": true,
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": COMMAND,
        "dry_run": true,
        "dryRun": true,
        "plan": {
            "drive": drive,
            "outputDir": request.output_dir,
            "wholeImage": request.whole_image,
            "splitTracks": request.split_tracks,
            "keepHtoa": request.keep_htoa,
            "flacLevel": request.flac_level,
            "parallelJobs": request.parallel_jobs.clamp(encoder::MIN_PARALLEL_JOBS, encoder::MAX_PARALLEL_JOBS),
            "offsetOverride": request.offset_override,
            "accurateRip": request.accurate_rip,
            "ctdb": request.ctdb,
            "ctdbRepair": request.ctdb_repair.as_ref().map(|repair| json!({
                "enabled": repair.enabled,
                "confirmed": repair.confirmed,
                "allowLowConfidence": repair.allow_low_confidence,
            })),
            "paranoiaLevel": request.paranoia_level,
            "maxRetries": request.max_retries,
            "repeatRips": request.repeat_rips,
            "maxRetryRounds": request.max_retry_rounds,
            "generateSha256Manifest": request.generate_sha256_manifest,
        }
    })))
}

#[derive(Clone, Copy)]
enum CancelReason {
    Interrupt,
    Timeout,
}

impl CancelReason {
    fn requested(elapsed: Duration, interrupted: bool, timeout: Option<Duration>) -> Option<Self> {
        if interrupted {
            Some(Self::Interrupt)
        } else if timeout.is_some_and(|timeout| elapsed >= timeout) {
            Some(Self::Timeout)
        } else {
            None
        }
    }
}

struct PendingCancellation {
    reason: CancelReason,
    requested_at: Duration,
    request_error: Option<String>,
}

fn run_live(
    dto: CdRipRequestDto,
    request: &pipeline::RipRequest,
    timeout: Option<Duration>,
    progress: bool,
) -> Result<CdLastJobDto, String> {
    let start = Instant::now();
    static SIGNAL_HANDLERS: Once = Once::new();
    SIGNAL_HANDLERS.call_once(headless_runner::install_signal_handlers);
    let check_before_start = || match CancelReason::requested(
        start.elapsed(),
        headless_runner::stop_requested(),
        timeout,
    ) {
        Some(CancelReason::Interrupt) => Err("[CD_CANCELLED] 启动抓轨前收到中断".to_string()),
        Some(CancelReason::Timeout) => Err("[CD_RIP_TIMEOUT] 启动抓轨前已到达超时期限".to_string()),
        None => Ok(()),
    };
    check_before_start()?;
    check_output_directory(&request.output_dir)?;
    #[cfg(windows)]
    {
        check_before_start()?;
        if crate::disc::drives::real_drive_type(request.drive_letter)
            != crate::disc::drives::DRIVE_CDROM
        {
            return Err(format!(
                "[CD_INVALID_DRIVE] {} 不是本机光驱",
                commands::format_drive_display(request.drive_letter),
            ));
        }
    }
    check_before_start()?;
    let runtime = EngineRuntime::new();
    let started = commands::cd_rip_start_blocking(&runtime, dto)?;
    wait_for_job(
        &started.job_id,
        timeout,
        || {
            (
                start.elapsed(),
                headless_runner::stop_requested(),
                commands::cd_job_status(&runtime),
            )
        },
        || commands::cd_rip_cancel(&runtime, Some(started.job_id.clone()), None),
        |active, cancellation| {
            if progress {
                write_progress(io::stderr().lock(), active, cancellation);
            }
        },
        std::thread::sleep,
    )
}

fn wait_for_job(
    job_id: &str,
    timeout: Option<Duration>,
    mut observe: impl FnMut() -> (Duration, bool, CdJobStatusDto),
    mut cancel: impl FnMut() -> Result<(), String>,
    mut report_progress: impl FnMut(&CdActiveJobDto, Option<&PendingCancellation>),
    mut wait: impl FnMut(Duration),
) -> Result<CdLastJobDto, String> {
    let mut cancellation: Option<PendingCancellation> = None;
    let mut last_progress_at = None;
    loop {
        let (elapsed, interrupted, status) = observe();
        // A cancellation can race with commit or with publication of the terminal status.
        if let Some(last) = status.last.into_iter().find(|last| last.job_id == job_id) {
            if !last.ok
                && last.result.is_none()
                && last
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == "CD_CANCELLED")
                && matches!(
                    cancellation,
                    Some(PendingCancellation {
                        reason: CancelReason::Timeout,
                        request_error: None,
                        ..
                    })
                )
            {
                return Err(format!(
                    "[CD_RIP_TIMEOUT] 抓轨超时，引擎已报告任务 {job_id} 取消"
                ));
            }
            return Ok(last);
        }
        let Some(active) = status.active.iter().find(|active| active.job_id == job_id) else {
            return Err(format!(
                "[CD_INTERNAL_ERROR] 抓轨任务 {job_id} 缺少终态，提交与清理状态未知"
            ));
        };
        if let Some(pending) = &cancellation {
            if elapsed.saturating_sub(pending.requested_at) >= CANCEL_GRACE {
                let (code, trigger) = match pending.reason {
                    CancelReason::Timeout => ("CD_RIP_TIMEOUT_UNCONFIRMED", "超时"),
                    CancelReason::Interrupt => ("CD_CANCEL_UNCONFIRMED", "中断"),
                };
                let detail = pending
                    .request_error
                    .as_deref()
                    .map_or(String::new(), |error| format!("（取消接口返回 {error}）"));
                return Err(format!(
                    "[{code}] {trigger}后等待 {} 秒仍未确认抓轨任务 {job_id} 的终态{detail}，提交与清理状态未知",
                    CANCEL_GRACE.as_secs(),
                ));
            }
        } else if let Some(reason) = CancelReason::requested(elapsed, interrupted, timeout) {
            cancellation = Some(PendingCancellation {
                reason,
                requested_at: elapsed,
                request_error: cancel().err(),
            });
        }
        if last_progress_at.is_none_or(|last| elapsed.saturating_sub(last) >= PROGRESS_INTERVAL) {
            report_progress(active, cancellation.as_ref());
            last_progress_at = Some(elapsed);
        }
        wait(POLL_INTERVAL);
    }
}

fn write_progress(
    mut stderr: impl Write,
    active: &CdActiveJobDto,
    cancellation: Option<&PendingCancellation>,
) {
    let event = json!({
        "schema_version": REPORT_SCHEMA_VERSION,
        "command": COMMAND,
        "event": "progress",
        "jobId": active.job_id,
        "drive": active.drive,
        "phase": active.phase,
        "percent": active.percent,
        "track": active.track,
        "framesRead": active.frames_read,
        "framesTotal": active.frames_total,
        "message": active.message,
        "cancelReason": cancellation.map(|pending| match pending.reason {
            CancelReason::Timeout => "timeout",
            CancelReason::Interrupt => "interrupt",
        }),
        "cancelRequested": cancellation.is_some_and(|pending| pending.request_error.is_none()),
    });
    let _ = writeln!(stderr, "{event}");
}

fn check_output_directory(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use crate::disc::drives::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE, real_drive_type};
        use std::path::Prefix;

        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return Err("[CD_OUTPUT_DIR_INVALID] outputDir 缺少本机盘符".to_string());
        };
        if !matches!(prefix.kind(), Prefix::Disk(letter)
            if matches!(real_drive_type(char::from(letter)), DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK))
        {
            return Err("[CD_OUTPUT_DIR_INVALID] outputDir 必须在本机可写磁盘上".to_string());
        }
    }
    #[cfg(target_os = "linux")]
    let mounts = fs::read_to_string("/proc/self/mounts").map_err(|error| {
        format!("[CD_OUTPUT_DIR_INVALID] 无法确认 outputDir 的本机挂载信息：{error}")
    })?;
    // Inspect parents from the root outwards, before following a junction or symlink or creating
    // anything. The worker is responsible for creating any missing directories and its staging.
    let ancestors: Vec<&Path> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        // A local submount can still require traversing a remote or automounted parent.
        #[cfg(target_os = "linux")]
        if let Some(fs_type) = remote_mount_type(&mounts, ancestor) {
            return Err(format!(
                "[CD_OUTPUT_DIR_INVALID] outputDir 的路径经过远程或自动挂载文件系统 {fs_type}（{}）",
                ancestor.display(),
            ));
        }
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if is_unredirected_directory(&metadata) => {}
            Ok(_) => {
                return Err(format!(
                    "[CD_OUTPUT_DIR_INVALID] outputDir 的路径组成必须是本机普通目录：{}",
                    ancestor.display(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(format!(
                    "[CD_OUTPUT_DIR_INVALID] 无法访问输出目录 {}：{error}",
                    ancestor.display(),
                ));
            }
        }
    }
    Ok(())
}

fn is_unredirected_directory(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_dir()
}

#[cfg(target_os = "linux")]
fn remote_mount_type<'a>(mounts: &'a str, path: &Path) -> Option<&'a str> {
    use blushift_core::linux_sys::unescape_proc_mount_field;

    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let source = fields.next()?;
            let mount_point = unescape_proc_mount_field(fields.next()?);
            let fs_type = fields.next()?;
            let mount_point = Path::new(&mount_point);
            if !path.starts_with(mount_point) {
                return None;
            }
            let source = unescape_proc_mount_field(source);
            let network_source = source.starts_with("//")
                || source.starts_with(r"\\")
                || (!source.starts_with('/') && source.contains(':'));
            let local_fuse_disk = matches!(fs_type, "fuseblk" | "fuse.ntfs" | "fuse.ntfs-3g")
                && source.strip_prefix("/dev/").is_some_and(|device| {
                    !device.is_empty()
                        && Path::new(device)
                            .components()
                            .all(|part| matches!(part, Component::Normal(_)))
                });
            let remote_type = matches!(
                fs_type,
                "nfs"
                    | "nfs4"
                    | "cifs"
                    | "smb3"
                    | "9p"
                    | "ceph"
                    | "afs"
                    | "autofs"
                    | "virtiofs"
                    | "fuse"
                    | "fuseblk"
                    | "davfs"
                    | "smbfs"
                    | "ncpfs"
                    | "glusterfs"
            ) || fs_type.starts_with("fuse.");
            let remote = network_source || (remote_type && !local_fuse_disk);
            Some((mount_point.components().count(), remote, fs_type))
        })
        // Prefer the most specific mount, and fail closed on ambiguous stacked mounts.
        .max_by_key(|&(depth, remote, _)| (depth, remote))
        .and_then(|(_, remote, fs_type)| remote.then_some(fs_type))
}

fn job_outcome(last: CdLastJobDto, json_mode: bool) -> Result<CliOutcome, String> {
    match (last.ok, last.result, last.error) {
        (true, Some(result), None) => {
            if result.outputs.is_empty() {
                return Err(format!(
                    "[CD_INTERNAL_ERROR] 抓轨任务 {} 的终态产物清单为空",
                    last.job_id
                ));
            }
            if json_mode {
                return Ok(CliOutcome::ok(pretty_json(&json!({
                    "ok": true,
                    "schema_version": REPORT_SCHEMA_VERSION,
                    "command": COMMAND,
                    "dry_run": false,
                    "dryRun": false,
                    "result": result,
                }))));
            }
            let mut text = format!(
                "CD 抓轨完成（任务 {}）\n  光驱 {}\n  {} 个文件，输出目录 {}\n",
                result.job_id,
                result.drive,
                result.outputs.len(),
                result.output_dir,
            );
            if let Some(accurate_rip) = result.accurate_rip {
                text.push_str(&format!("  AccurateRip {}\n", accurate_rip.summary));
            }
            if let Some(ctdb) = result.ctdb {
                text.push_str(&format!("  CTDB {}\n", ctdb.summary));
            }
            if let Some(repair) = result.ctdb_repair {
                text.push_str(&format!(
                    "  CTDB 修复 {}，{}\n  编码来源 {}\n",
                    repair.status, repair.message, result.encoding_source,
                ));
            }
            Ok(CliOutcome::ok(text))
        }
        (false, None, Some(error)) if error.code == "CD_CANCELLED" => {
            // The worker's cancellation status does not verify removal of temporary files.
            Err(format!(
                "[CD_CANCELLED] 引擎已报告任务 {} 取消",
                last.job_id
            ))
        }
        (false, None, Some(error)) => Err(format!("[{}] {}", error.code, error.message)),
        _ => Err(format!(
            "[CD_INTERNAL_ERROR] 抓轨任务 {} 的终态缺少有效结果",
            last.job_id
        )),
    }
}

fn example_drive() -> &'static str {
    if cfg!(target_os = "linux") {
        "/dev/sr0"
    } else {
        "F"
    }
}

fn help_text(program_name: &str) -> String {
    let request = input_schema();
    format!(
        "{program_name} {COMMAND} — 抓取指定光驱中的一张 Audio CD，等待任务结束\n\n\
         {program_name} {USAGE}\n\n\
         --request  CdRipRequestDto JSON，UTF-8，最多 {MAX_REQUEST_BYTES} 字节。使用 - 从 stdin 读取。\n\
         --dry-run  仅访问请求输入，校验路径文本与选项并显示计划。\n\
         --timeout-seconds N  实抓预检开始后计时，N 为正整数。同步启动检查返回后才能处理超时。\n\
         --progress  实抓时在 stderr 每秒最多输出一条 JSONL 状态。诊断也可能写到 stderr。\n\
         --json     stdout 输出一份 JSON。成功后在 result 中返回文件、校验及修复结果。\n\
         --help --json  显示完整字段契约与 CTDB 修复示例。\n\n\
         超时或 Ctrl+C 会请求取消活动任务，最多等待 {} 秒确认终态。以引擎确认的终态为准。\n\
         等待期满时返回状态未知，提交与清理仍需确认。\n\n\
         AccurateRip 与 CTDB 查询需在请求中显式选择，查询会发送盘片标识或 TOC。\n\
         CTDB 修复须同时设置 ctdb=true、ctdbRepair.enabled=true 和 ctdbRepair.confirmed=true。\n\
         修复是否实际采用请查看 result.repairApplied 和 result.encodingSource。\n\n\
         离线请求示例\n{}",
        CANCEL_GRACE.as_secs(),
        pretty_json(&request["examples"][0]),
    )
}

pub(super) fn schema(program_name: &str) -> Value {
    let flag = |name, required, value_type, description| {
        json!({
            "name": name,
            "required": required,
            "value_type": value_type,
            "description": description,
        })
    };
    json!({
        "name": COMMAND,
        "usage": USAGE,
        "description": "抓取本机指定光驱中的一张 Audio CD。使用已安装的 cyanrip/flac，等待终态。校验与 CTDB 修复须显式选择。",
        "mutating": true,
        "supports_dry_run": true,
        "supports_stdin": true,
        "flags": [
            flag("--request", true, "json_file_or_stdin", "UTF-8 CdRipRequestDto 文件，或使用 - 从 stdin 读取。最大 1048576 字节"),
            flag("--dry-run", false, "boolean", "仅访问请求输入，校验路径文本与选项并输出计划"),
            flag("--timeout-seconds", false, "integer", "正整数。实抓预检开始后计时，超时请求取消活动任务。同步启动检查返回后才能处理超时。省略时无 CLI 超时"),
            flag("--progress", false, "boolean", "实抓时向 stderr 写 JSONL 状态，诊断也可能写到 stderr"),
            flag("--json", false, "boolean", "stdout 输出单一 JSON 文档"),
            flag("--help", false, "boolean", "显示帮助。与 --json 一起使用时返回机器契约"),
        ],
        "examples": [
            format!("{program_name} {COMMAND} --request request.json --dry-run --json"),
            format!("{program_name} {COMMAND} --request=- --timeout-seconds 3600 --progress --json"),
        ],
        "input_schema": input_schema(),
        "output": {
            "plan": "dry_run 与 dryRun 均为 true 时返回纯数据计划。只校验请求输入。",
            "result": "实际成功时为最终 CdRipResultDto。检查 ctdb、ctdbRepair、repairApplied 和 encodingSource 判断验盘和修复效果。未应用修复时可保留原始 PCM 的产物。",
            "progress": {
                "stream": "stderr",
                "format": "jsonl",
                "event": "progress",
                "interval_seconds": PROGRESS_INTERVAL.as_secs(),
                "fields": ["schema_version", "command", "event", "jobId", "drive", "phase", "percent", "track", "framesRead", "framesTotal", "message", "cancelReason", "cancelRequested"],
                "description": "活动任务快照。cancelReason 为 null、timeout 或 interrupt。cancelRequested 表示取消请求已被接收。",
            },
            "error": format!(
                "失败退出非零并返回 error.code、error.message、error.exit_code。\
                 启动前超时或超时触发且引擎确认取消时返回 CD_RIP_TIMEOUT。\
                 超时或中断后等待 {} 秒仍无终态时分别返回 CD_RIP_TIMEOUT_UNCONFIRMED 或 CD_CANCEL_UNCONFIRMED，提交与清理状态未知。",
                CANCEL_GRACE.as_secs(),
            ),
        },
    })
}

fn input_schema() -> Value {
    let offline = json!({
        "drive": example_drive(),
        "outputDir": if cfg!(windows) { r"C:\Rips\Audio" } else { "/mnt/audio/rips" },
        "wholeImage": true,
        "splitTracks": true,
        "keepHtoa": false,
        "flacLevel": encoder::DEFAULT_COMPRESSION_LEVEL,
        "accurateRip": false,
        "ctdb": false,
    });
    let mut repair = offline.clone();
    repair["ctdb"] = json!(true);
    repair["ctdbRepair"] =
        json!({ "enabled": true, "confirmed": true, "allowLowConfidence": false });
    let text = json!({ "type": ["string", "null"] });
    let metadata = json!({
        "type": ["object", "null"],
        "additionalProperties": false,
        "properties": {
            "album": text, "albumArtist": text, "date": text, "catalog": text, "musicbrainzAlbumId": text,
            "metadataSource": {
                "type": ["object", "null"], "additionalProperties": false,
                "properties": {
                    "source": { "type": "string", "enum": ["musicBrainz", "discogs", "itunes", "appleMusic", "spotify", "netease"] },
                    "id": { "type": "string" }, "label": { "type": "string" }, "url": text,
                },
            },
            "tracks": { "type": "array", "items": {
                "type": "object", "additionalProperties": false, "required": ["number"],
                "properties": {
                    "number": { "type": "integer", "minimum": 1, "maximum": 99 },
                    "title": text, "artist": text, "isrc": text,
                },
            } },
        },
    });
    let lyrics = json!({
        "type": ["object", "null"],
        "description": "显式传入歌词。写入取决于本机已保存的歌词设置。",
        "additionalProperties": false,
        "properties": {
            "tracks": { "type": "array", "items": {
                "type": "object", "additionalProperties": false,
                "properties": {
                    "number": { "type": "integer", "minimum": 1, "maximum": 99 },
                    "source": { "type": "string", "enum": ["lrclib", "manual"] },
                    "lrclibId": { "type": ["integer", "null"], "minimum": 0 },
                    "plainLyrics": text,
                    "syncedLyrics": text,
                    "importPath": { "type": ["string", "null"], "description": "本机绝对 .lrc 或 .txt 文件路径。" },
                },
            } },
        },
    });
    json!({
        "description": "cd rip --request 的 CdRipRequestDto，camelCase。Audio CD 必须已放入指定光驱。",
        "type": "object",
        "max_bytes": MAX_REQUEST_BYTES,
        "additionalProperties": false,
        "required": ["drive", "outputDir", "wholeImage", "splitTracks", "keepHtoa", "flacLevel", "accurateRip", "ctdb"],
        "anyOf": [
            { "properties": { "wholeImage": { "const": true } } },
            { "properties": { "splitTracks": { "const": true } } },
        ],
        "if": { "required": ["ctdbRepair"], "properties": {
            "ctdbRepair": { "type": "object", "required": ["enabled"], "properties": { "enabled": { "const": true } } },
        } },
        "then": { "properties": {
            "ctdb": { "const": true },
            "ctdbRepair": { "required": ["confirmed"], "properties": { "confirmed": { "const": true } } },
        } },
        "properties": {
            "drive": { "type": "string", "description": "单台光驱。Windows 盘符 F 或 F:，Linux /dev/sr0 至 /dev/sr35。" },
            "outputDir": { "type": "string", "description": "本机绝对目录。实际执行会检查网络挂载与路径重定向，必要时创建目录，并写到独占的专辑子目录。" },
            "wholeImage": { "type": "boolean", "description": "输出整盘 FLAC 与 CUE。" },
            "splitTracks": { "type": "boolean", "description": "输出分轨 FLAC。" },
            "keepHtoa": { "type": "boolean", "description": "存在真实 HTOA 时单独导出。" },
            "flacLevel": { "type": "integer", "minimum": 0, "maximum": encoder::MAX_COMPRESSION_LEVEL },
            "parallelJobs": { "type": ["integer", "null"], "minimum": 0, "default": encoder::DEFAULT_PARALLEL_JOBS, "description": "分轨编码并发，实际限制在 2–4。" },
            "offsetOverride": { "type": ["integer", "null"], "minimum": i32::MIN, "maximum": i32::MAX, "description": "手动读偏移，单位 sample-pair。省略或 null 时使用现有自动匹配。" },
            "accurateRip": { "type": "boolean", "description": "true 时按盘片标识查询 AccurateRip。离线抓轨传 false。" },
            "ctdb": { "type": "boolean", "description": "true 时查询 CTDB 并校验盘片。离线抓轨传 false。" },
            "ctdbRepair": {
                "type": ["object", "null"],
                "description": "实验性修复。启用且确认后，CTDB 不匹配且引擎判定适用时下载 parity，复核通过后以修复后 PCM 编码。",
                "additionalProperties": false,
                "properties": {
                    "enabled": { "type": "boolean", "default": false },
                    "confirmed": { "type": "boolean", "default": false },
                    "allowLowConfidence": { "type": "boolean", "default": false },
                },
            },
            "paranoiaLevel": { "type": ["integer", "null"], "minimum": pipeline::CD_PARANOIA_LEVEL_MIN, "maximum": pipeline::CD_PARANOIA_LEVEL_MAX, "default": pipeline::CD_DEFAULT_PARANOIA_LEVEL },
            "maxRetries": { "type": ["integer", "null"], "minimum": pipeline::CD_MAX_RETRIES_MIN, "maximum": pipeline::CD_MAX_RETRIES_MAX, "default": pipeline::CD_DEFAULT_MAX_RETRIES },
            "repeatRips": { "enum": [0, 2, 3, 4, 5, null], "default": pipeline::CD_DEFAULT_REPEAT_RIPS },
            "maxRetryRounds": { "type": ["integer", "null"], "minimum": 0, "maximum": pipeline::CD_MAX_RETRY_ROUNDS, "default": pipeline::CD_DEFAULT_MAX_RETRY_ROUNDS },
            "coverPath": { "type": ["string", "null"], "description": "显式指定本机绝对封面文件路径。" },
            "metadata": metadata,
            "lyrics": lyrics,
            "generateSha256Manifest": { "type": ["boolean", "null"], "default": true, "description": "请求生成 SHA256SUMS.txt，须通过引擎的清单生成条件。" },
        },
        "examples": [offline, repair],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CdHtoaDto, CdJobErrorDto, CdOutputFileDto, CdRipResultDto, CdTocDto};
    use crate::deps::test_support::TempDir;

    const JOB_ID: &str = "simulated-rip";

    fn invoke(args: &[&str], stdin: Option<&str>) -> CliOutcome {
        let argv: Vec<String> = std::iter::once("rip")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect();
        run("blushift-cli", &argv, stdin)
    }

    fn json_output(outcome: &CliOutcome) -> Value {
        let value: Value = serde_json::from_str(&outcome.stdout).expect("one JSON document");
        assert_eq!(value["command"], COMMAND);
        assert_eq!(value["schema_version"], REPORT_SCHEMA_VERSION);
        value
    }

    fn assert_error(outcome: &CliOutcome, exit_code: i32, code: &str) {
        let value = json_output(outcome);
        assert_eq!(outcome.exit_code, exit_code);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], code);
        assert_eq!(value["error"]["exit_code"], exit_code);
    }

    fn offline_example() -> Value {
        input_schema()["examples"][0].clone()
    }

    fn dry_run(value: &Value) -> CliOutcome {
        invoke(
            &["--request=-", "--dry-run", "--json"],
            Some(&value.to_string()),
        )
    }

    #[test]
    fn help_and_schema_include_usable_offline_and_repair_examples() {
        let human = invoke(&["--help", "--request", "missing.json"], None);
        assert_eq!(human.exit_code, 0);
        assert!(human.stdout.contains(USAGE));
        let machine = invoke(&["--help", "--json"], None);
        let value = json_output(&machine);
        let entry = &value["help"];
        assert_eq!(entry["name"], COMMAND);
        assert_eq!(entry["supports_stdin"], true);
        assert_eq!(entry["supports_dry_run"], true);
        assert_eq!(entry["flags"][0]["required"], true);
        let flags = entry["flags"].as_array().unwrap();
        for (name, value_type) in [("--timeout-seconds", "integer"), ("--progress", "boolean")] {
            let flag = flags.iter().find(|flag| flag["name"] == name).unwrap();
            assert_eq!(flag["value_type"], value_type);
            assert_eq!(flag["required"], false);
            assert!(human.stdout.contains(name));
        }
        assert_eq!(entry["output"]["progress"]["stream"], "stderr");
        assert_eq!(entry["output"]["progress"]["format"], "jsonl");
        for example in entry["input_schema"]["examples"].as_array().unwrap() {
            let outcome = dry_run(example);
            assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
        }
    }

    #[test]
    fn dry_run_reads_file_or_stdin_without_creating_output_directory() {
        let root = TempDir::new("cd-rip-cli");
        let destination = root.path().join("no-side-effects");
        let mut request = offline_example();
        request["outputDir"] = json!(destination);
        let text = format!("\u{feff}{request}");
        let path = root.write("cd request.json", text.as_bytes());
        let from_file = invoke(
            &["--request", path.to_str().unwrap(), "--dry-run", "--json"],
            None,
        );
        let from_stdin = invoke(&["--request=-", "--dry-run", "--json"], Some(&text));
        assert_eq!(from_file, from_stdin);
        assert_eq!(from_file.exit_code, 0, "{}", from_file.stderr);
        let value = json_output(&from_file);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["plan"]["outputDir"], request["outputDir"]);
        assert_eq!(value["plan"]["accurateRip"], false);
        assert_eq!(value["plan"]["ctdb"], false);
        assert_eq!(value["plan"]["ctdbRepair"], Value::Null);
        assert!(!destination.exists());
    }

    #[test]
    fn dry_run_does_not_inspect_output_or_start_timeout_and_progress() {
        let root = TempDir::new("cd-rip-dry-run-only");
        let mut request = offline_example();
        request["outputDir"] = json!(root.write("ordinary-file", b"fixture"));
        request["coverPath"] = json!(root.path().join("missing.png"));
        request["accurateRip"] = json!(true);
        request["ctdb"] = json!(true);
        let outcome = invoke(
            &[
                "--request=-",
                "--dry-run",
                "--timeout-seconds=1",
                "--progress",
                "--json",
            ],
            Some(&request.to_string()),
        );
        assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
        assert!(outcome.stderr.is_empty());
        let value = json_output(&outcome);
        assert_eq!(value["dryRun"], true);
        assert_eq!(value["plan"]["outputDir"], request["outputDir"]);
    }

    #[test]
    fn rejects_missing_duplicate_and_unknown_flags_without_consuming_stdin() {
        let cases: &[&[&str]] = &[
            &["--json"],
            &["--request", "--json"],
            &["--request", "-h", "--json"],
            &["--request=", "--json"],
            &["--request=-", "--request=-", "--json"],
            &["--request=-", "--dry-run", "--dry-run", "--json"],
            &["--request=-", "--json", "--json"],
            &["--request=-", "--json=true"],
            &["--request=-", "--dry-run=true", "--json"],
            &["--request=-", "--timeout-seconds", "--json"],
            &["--request=-", "--timeout-seconds=", "--json"],
            &["--request=-", "--timeout-seconds=0", "--json"],
            &["--request=-", "--timeout-seconds=-1", "--json"],
            &["--request=-", "--timeout-seconds=+1", "--json"],
            &["--request=-", "--timeout-seconds=1.5", "--json"],
            &[
                "--request=-",
                "--timeout-seconds=18446744073709551616",
                "--json",
            ],
            &[
                "--request=-",
                "--timeout-seconds=1",
                "--timeout-seconds=2",
                "--json",
            ],
            &["--request=-", "--progress=true", "--json"],
            &["--request=-", "--progress", "--progress", "--json"],
            &["--help", "-h", "--json"],
            &["--help", "--eject", "--json"],
        ];
        for args in cases {
            assert_error(&invoke(args, None), EXIT_USAGE, "CLI_INVALID_ARGUMENT");
        }
    }

    #[test]
    fn timeout_accepts_positive_seconds_in_both_flag_forms() {
        for (args, seconds) in [
            ("--timeout-seconds 1", 1),
            ("--timeout-seconds=18446744073709551615", u64::MAX),
        ] {
            let args: Vec<String> = args.split_whitespace().map(str::to_string).collect();
            assert_eq!(
                Options::parse(&args).unwrap().timeout,
                Some(Duration::from_secs(seconds))
            );
        }
    }

    #[test]
    fn request_size_limits_cover_file_and_injected_stdin() {
        let root = TempDir::new("cd-rip-request-limit");
        let text = " ".repeat(MAX_REQUEST_BYTES + 1);
        let path = root.write("large.json", text.as_bytes());
        let file_args = ["--dry-run", "--json", "--request", path.to_str().unwrap()];
        let stdin_args = ["--dry-run", "--json", "--request=-"];
        assert_error(
            &invoke(&file_args, None),
            EXIT_USAGE,
            "CD_REQUEST_TOO_LARGE",
        );
        assert_error(
            &invoke(&stdin_args, Some(&text)),
            EXIT_USAGE,
            "CD_REQUEST_TOO_LARGE",
        );
        let missing = root.path().join("missing.json");
        let outcome = invoke(
            &[
                "--json",
                "--dry-run",
                "--request",
                missing.to_str().unwrap(),
            ],
            None,
        );
        assert_error(&outcome, EXIT_SOURCE, "CD_REQUEST_IO");
        let request = offline_example().to_string();
        let padding = " ".repeat(MAX_REQUEST_BYTES - request.len());
        assert_eq!(
            invoke(&stdin_args, Some(&format!("{request}{padding}"))).exit_code,
            0
        );
    }

    #[test]
    fn dry_run_reuses_validation_for_drive_paths_read_settings_and_metadata() {
        let base = offline_example();
        let cases = [
            ("drive", json!("auto"), "CD_INVALID_DRIVE"),
            ("drive", json!(["F", "G"]), "CD_REQUEST_INVALID"),
            ("outputDir", json!(""), "CD_OUTPUT_DIR_INVALID"),
            ("outputDir", json!("   "), "CD_OUTPUT_DIR_INVALID"),
            ("outputDir", json!("relative"), "CD_OUTPUT_DIR_INVALID"),
            (
                "outputDir",
                json!(r"\\nas\share\cd"),
                "CD_OUTPUT_DIR_INVALID",
            ),
            (
                "outputDir",
                json!("//nas/share/cd"),
                "CD_OUTPUT_DIR_INVALID",
            ),
            (
                "outputDir",
                json!("smb://nas/share/cd"),
                "CD_OUTPUT_DIR_INVALID",
            ),
            ("repeatRips", json!(1), "CD_INVALID_OPTIONS"),
            ("flacLevel", json!(9), "CD_INVALID_OPTIONS"),
            (
                "metadata",
                json!({ "tracks": [{ "number": 1 }, { "number": 1 }] }),
                "CD_INVALID_METADATA",
            ),
            ("eject", json!(true), "CD_REQUEST_INVALID"),
        ];
        for (field, value, code) in cases {
            let mut request = base.clone();
            request[field] = value;
            assert_error(&dry_run(&request), EXIT_USAGE, code);
        }
        let mut request = base;
        request["wholeImage"] = json!(false);
        request["splitTracks"] = json!(false);
        assert_error(&dry_run(&request), EXIT_USAGE, "CD_INVALID_OPTIONS");
    }

    #[test]
    fn request_requires_explicit_ctdb_repair_confirmation() {
        let mut request = offline_example();
        request["ctdbRepair"] = json!({ "enabled": true, "confirmed": true });
        assert_error(&dry_run(&request), EXIT_USAGE, "CD_INVALID_OPTIONS");
        request["ctdb"] = json!(true);
        request["ctdbRepair"]["confirmed"] = json!(false);
        assert_error(&dry_run(&request), EXIT_USAGE, "CD_CTDB_REPAIR_DISABLED");
        request["ctdbRepair"]["confirmed"] = json!(true);
        request["ctdbRepair"]["allowLowerConfidence"] = json!(true);
        assert_error(&dry_run(&request), EXIT_USAGE, "CD_REQUEST_INVALID");
        request["ctdbRepair"]
            .as_object_mut()
            .unwrap()
            .remove("allowLowerConfidence");
        let value = json_output(&dry_run(&request));
        assert_eq!(value["plan"]["ctdbRepair"]["allowLowConfidence"], false);
        let duplicate = request.to_string().replacen('{', "{\"ctdb\":false,", 1);
        let outcome = invoke(&["--dry-run", "--json", "--request=-"], Some(&duplicate));
        assert_error(&outcome, EXIT_USAGE, "CD_REQUEST_INVALID");
    }

    fn active_snapshot() -> CdJobStatusDto {
        CdJobStatusDto {
            active: vec![CdActiveJobDto {
                job_id: JOB_ID.to_string(),
                drive: example_drive().to_string(),
                phase: "reading".to_string(),
                percent: 12.5,
                track: Some(1),
                frames_read: Some(100),
                frames_total: Some(800),
                message: "sampled progress\nsecond line".to_string(),
                attempt: Some(1),
                max_attempts: Some(2),
                round: Some(0),
                error_kind: None,
                retryable: false,
                stall_seconds: None,
                fallback: None,
                started_at: String::new(),
            }],
            last: Vec::new(),
        }
    }

    fn terminal_failure(code: &str, message: &str) -> CdLastJobDto {
        CdLastJobDto {
            job_id: JOB_ID.to_string(),
            drive: example_drive().to_string(),
            started_at: String::new(),
            finished_at: String::new(),
            ok: false,
            error: Some(CdJobErrorDto {
                code: code.to_string(),
                message: message.to_string(),
                retryable: false,
                attempts: None,
                error_kind: None,
                stall: None,
            }),
            result: None,
        }
    }

    fn committed_terminal() -> CdLastJobDto {
        CdLastJobDto {
            job_id: JOB_ID.to_string(),
            drive: example_drive().to_string(),
            started_at: String::new(),
            finished_at: String::new(),
            ok: true,
            error: None,
            result: Some(CdRipResultDto {
                job_id: JOB_ID.to_string(),
                drive: example_drive().to_string(),
                drive_model: None,
                toc: CdTocDto {
                    leadout_lba: 800,
                    audio_track_count: 1,
                    data_track_count: 0,
                    total_frames: 800,
                    tracks: Vec::new(),
                },
                album_title: None,
                album_artist: None,
                metadata_source: None,
                read_offset: 0,
                offset_source: "default".to_string(),
                offset_submissions: None,
                offset_matched_name: None,
                offset_verified: false,
                offset_table_source: None,
                offset_table_records: None,
                offset_table_date: None,
                offset_calibration: None,
                htoa: CdHtoaDto {
                    status: "notCandidate".to_string(),
                    frames: None,
                    exported: false,
                },
                output_dir: "/synthetic/album".to_string(),
                outputs: vec![CdOutputFileDto {
                    kind: "image".to_string(),
                    path: "/synthetic/album/disc.flac".to_string(),
                    file_name: "disc.flac".to_string(),
                    track_number: None,
                    size_bytes: 1,
                    sha256: None,
                }],
                tracks: Vec::new(),
                read_attempts: Vec::new(),
                read_stall: None,
                accurate_rip: None,
                ctdb: None,
                ctdb_repair: None,
                repair_applied: false,
                encoding_source: "originalReadPcm".to_string(),
                log_text_path: None,
                log_json_path: None,
                log_summary: Vec::new(),
                warnings: Vec::new(),
                manifest_path: None,
                manifest_files: 0,
                manifest_bytes: 0,
                manifest_skipped_reason: None,
                manifest_error: None,
                elapsed_ms: 2000,
            }),
        }
    }

    fn terminal_snapshot(last: CdLastJobDto) -> CdJobStatusDto {
        CdJobStatusDto {
            active: Vec::new(),
            last: vec![last],
        }
    }

    fn simulate_wait(
        timeout: Option<Duration>,
        steps: impl IntoIterator<Item = (Duration, bool, CdJobStatusDto)>,
        cancel: impl FnMut() -> Result<(), String>,
        progress: impl FnMut(&CdActiveJobDto, Option<&PendingCancellation>),
    ) -> CliOutcome {
        let mut steps = steps.into_iter();
        let result = wait_for_job(
            JOB_ID,
            timeout,
            || steps.next().expect("wait ended within simulated steps"),
            cancel,
            progress,
            |interval| assert_eq!(interval, POLL_INTERVAL),
        );
        live_outcome("blushift-cli", true, result)
    }

    #[test]
    fn timeout_requests_cancel_once_and_progress_is_rate_limited_jsonl() {
        let active = [0, 100, 999, 1000, 1100, 2000, 2090]
            .map(|ms| (Duration::from_millis(ms), false, active_snapshot()));
        let cancelled = terminal_failure("CD_CANCELLED", "claimed cleanup");
        let steps = active.into_iter().chain([(
            Duration::from_millis(2100),
            false,
            terminal_snapshot(cancelled),
        )]);
        let mut requests = 0;
        let mut stderr = Vec::new();
        let outcome = simulate_wait(
            Some(Duration::from_secs(2)),
            steps,
            || {
                requests += 1;
                Ok(())
            },
            |active, pending| write_progress(&mut stderr, active, pending),
        );
        assert_eq!(requests, 1);
        assert_error(&outcome, EXIT_OPERATION_FAILED, "CD_RIP_TIMEOUT");
        assert!(!outcome.stderr.contains("claimed cleanup"));

        let lines: Vec<Value> = String::from_utf8(stderr)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).expect("one progress object per line"))
            .collect();
        assert_eq!(lines.len(), 3);
        for line in &lines {
            assert_eq!(line["event"], "progress");
            assert_eq!(line["jobId"], JOB_ID);
            assert_eq!(line["phase"], "reading");
            assert_eq!(line["percent"], 12.5);
            assert_eq!(line["message"], "sampled progress\nsecond line");
        }
        assert_eq!(lines[0]["cancelReason"], Value::Null);
        assert_eq!(lines[1]["cancelRequested"], false);
        assert_eq!(lines[2]["cancelReason"], "timeout");
        assert_eq!(lines[2]["cancelRequested"], true);
    }

    #[test]
    fn confirmed_commit_wins_over_timeout_and_cancel_races() {
        let deadline = Duration::from_secs(1);
        let already_done = simulate_wait(
            Some(deadline),
            [(deadline, false, terminal_snapshot(committed_terminal()))],
            || panic!("finished task was never cancelled"),
            |_, _| {},
        );
        assert_eq!(already_done.exit_code, 0);
        assert_eq!(json_output(&already_done)["dryRun"], false);

        for cancel_reply in [
            Ok(()),
            Err("[CD_NO_ACTIVE_JOB] already finished".to_string()),
        ] {
            let outcome = simulate_wait(
                Some(deadline),
                [
                    (deadline, false, active_snapshot()),
                    (
                        deadline + CANCEL_GRACE,
                        false,
                        terminal_snapshot(committed_terminal()),
                    ),
                ],
                || cancel_reply.clone(),
                |_, _| {},
            );
            assert_eq!(outcome.exit_code, 0);
            let value = json_output(&outcome);
            assert_eq!(value["dry_run"], false);
            assert_eq!(value["dryRun"], false);
            assert_eq!(value["result"]["outputs"][0]["fileName"], "disc.flac");
        }
    }

    #[test]
    fn worker_failure_and_confirmed_interrupt_keep_their_error_codes() {
        let deadline = Duration::from_secs(1);
        for (interrupted, worker_code, exit_code) in [
            (false, "CD_READ_ERRORS", EXIT_EXPORT_FAILED),
            (true, "CD_CANCELLED", EXIT_OPERATION_FAILED),
        ] {
            let terminal = terminal_failure(worker_code, "synthetic terminal failure");
            let outcome = simulate_wait(
                Some(deadline),
                [
                    (deadline, interrupted, active_snapshot()),
                    (
                        deadline + POLL_INTERVAL,
                        interrupted,
                        terminal_snapshot(terminal),
                    ),
                ],
                || Ok(()),
                |_, _| {},
            );
            assert_error(&outcome, exit_code, worker_code);
            assert_eq!(
                outcome.stderr.contains("synthetic terminal failure"),
                worker_code == "CD_READ_ERRORS",
            );
        }
    }

    #[test]
    fn timeout_and_interrupt_stop_waiting_when_terminal_state_is_unknown() {
        let limit = Duration::from_secs(1);
        for (timeout, interrupted, code) in [
            (Some(limit), false, "CD_RIP_TIMEOUT_UNCONFIRMED"),
            (None, true, "CD_CANCEL_UNCONFIRMED"),
        ] {
            let steps = [
                limit,
                limit + CANCEL_GRACE - POLL_INTERVAL,
                limit + CANCEL_GRACE,
            ]
            .map(|elapsed| (elapsed, interrupted, active_snapshot()));
            let mut requests = 0;
            let outcome = simulate_wait(
                timeout,
                steps,
                || {
                    requests += 1;
                    if interrupted {
                        Err("synthetic cancel request failure".to_string())
                    } else {
                        Ok(())
                    }
                },
                |_, _| {},
            );
            assert_eq!(requests, 1);
            assert_error(&outcome, EXIT_OPERATION_FAILED, code);
            assert!(outcome.stderr.contains("提交与清理状态未知"));
            assert_eq!(
                outcome.stderr.contains("synthetic cancel request failure"),
                interrupted
            );
        }
    }

    #[test]
    fn rejects_success_status_without_any_reported_outputs() {
        let mut terminal = committed_terminal();
        terminal.result.as_mut().unwrap().outputs.clear();
        let outcome = live_outcome("blushift-cli", true, Ok(terminal));
        assert_error(&outcome, EXIT_OPERATION_FAILED, "CD_INTERNAL_ERROR");
        assert!(outcome.stderr.contains("产物清单为空"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_network_and_automount_parents_without_accessing_them() {
        let mounts = "/dev/sda1 / ext4 rw 0 0\n//nas/rips /mnt/net\\040rips cifs rw 0 0\nmap /mnt/auto autofs rw 0 0\n";
        assert_eq!(
            remote_mount_type(mounts, Path::new("/mnt/net rips/album")),
            Some("cifs")
        );
        assert_eq!(
            remote_mount_type(mounts, Path::new("/mnt/auto/album")),
            Some("autofs")
        );
        assert_eq!(remote_mount_type(mounts, Path::new("/mnt/net rips2")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn classifies_most_specific_mount_without_hiding_network_ancestors() {
        let mounts = concat!(
            "/dev/sda1 / ext4 rw 0 0\n",
            "server:/rips /mnt/rips nfs4 rw 0 0\n",
            "/dev/sdb1 /mnt/rips/local fuseblk rw 0 0\n",
            "//nas/share /mnt/rips/local/share cifs rw 0 0\n",
            "/dev/sdc1 /mnt/local fuse.ntfs-3g rw 0 0\n",
            "/dev/sdc2 /mnt/native ntfs3 rw 0 0\n",
            "user@nas:/home /mnt/ssh fuse.sshfs rw 0 0\n",
            "//nas/share /mnt/remote\u{a0}share cifs rw 0 0\n",
            "\\134\\134nas\\134share /mnt/remote-block fuseblk rw 0 0\n",
            "/tmp/rip.img /mnt/unknown-block fuseblk rw 0 0\n",
            "//nas/share /mnt/stacked cifs rw 0 0\n",
            "/dev/sdd1 /mnt/stacked ntfs3 rw 0 0\n",
        );
        let path = Path::new("/mnt/rips/local/album");
        assert_eq!(remote_mount_type(mounts, path), None);
        assert_eq!(
            path.ancestors()
                .find_map(|parent| remote_mount_type(mounts, parent)),
            Some("nfs4")
        );
        for (path, expected) in [
            ("/mnt/rips/local/share/album", Some("cifs")),
            ("/mnt/local/album", None),
            ("/mnt/native/album", None),
            ("/mnt/ssh/album", Some("fuse.sshfs")),
            ("/mnt/remote\u{a0}share/album", Some("cifs")),
            ("/mnt/remote-block/album", Some("fuseblk")),
            ("/mnt/unknown-block/album", Some("fuseblk")),
            ("/mnt/stacked/album", Some("cifs")),
        ] {
            assert_eq!(
                remote_mount_type(mounts, Path::new(path)),
                expected,
                "{path}"
            );
        }
    }
}
