use super::super::tool;
use super::{Request, check_cancel, image, invalid, output_error};
use crate::deps::{env::ProbeEnv, playstation::Tool};
use crate::disc::watcher::{MediaPresence, win32_media_presence};
use crate::drive_lease::{DriveLeaseManager, LeaseKind, LeasePolicy};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const STEP_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

fn publish(staging: &Path, destination: &Path) -> Result<(), String> {
    if !fs::symlink_metadata(staging)
        .map_err(output_error)?
        .is_dir()
        || !fs::symlink_metadata(destination)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("[PS_OUTPUT_IO] 暂存目录异常或目的目录已存在".into());
    }
    fs::rename(staging, destination).map_err(output_error)
}

fn digest(path: &Path, cancel: &AtomicBool) -> Result<(u64, String), String> {
    check_cancel(cancel)?;
    let length = image::regular(path)?;
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let value = tool::digest_file(&mut file, length, cancel).map_err(|error| error.to_string());
    check_cancel(cancel)?;
    Ok((length, value?))
}

pub(super) fn inspect(
    name: &'static str,
    path: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<Tool, String> {
    let Some(path) = path else {
        return Tool::managed(&ProbeEnv::from_process(), name);
    };
    if !super::absolute(path)
        || (cfg!(windows)
            && !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
    {
        return Err(invalid(
            "外部工具必须是本机可执行文件的绝对路径，Windows 仅接受 .exe",
        ));
    }
    let (_, sha256) = digest(path, cancel).map_err(|error| {
        check_cancel(cancel)
            .err()
            .unwrap_or_else(|| format!("[PS_TOOL_MISSING] {name}：{error}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !path
            .metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
        {
            return Err(format!("[PS_TOOL_MISSING] {name} 缺少可执行权限"));
        }
    }
    Ok(Tool::custom(name, path, sha256))
}

fn run(
    executable: &Tool,
    args: &[&str],
    dir: &Path,
    log: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let checked = inspect(executable.name, Some(&executable.path), cancel)?;
    checked.approve(executable.sha256.as_deref())?;
    let mut command = Command::new(&executable.path);
    command.current_dir(dir).args(args);
    let result = tool::run(&mut command, log, cancel, STEP_TIMEOUT);
    check_cancel(cancel)?;
    result.map_err(|error| {
        format!(
            "[PS_TOOL_FAILED] {}：{error}，日志 {}",
            executable.name,
            log.display()
        )
    })
}

pub(super) fn parse_drive(drive: &str) -> Result<char, String> {
    let slot = crate::scsi::parse_drive_letter(drive);
    #[cfg(target_os = "linux")]
    let slot = slot.filter(|slot| {
        crate::linux_hw::slot_device_path(*slot).is_some_and(|path| {
            drive == path
                || path
                    .strip_prefix("/dev/")
                    .is_some_and(|name| name.eq_ignore_ascii_case(drive))
        })
    });
    slot.filter(|_| drive == drive.trim() && !drive.chars().any(char::is_control))
        .ok_or_else(|| invalid("请选择单台光驱（Windows G: 或 Linux /dev/sr0）"))
}

#[cfg(windows)]
fn device(slot: char) -> Result<String, String> {
    use crate::disc::drives::{DRIVE_CDROM, real_drive_type};
    if real_drive_type(slot) != DRIVE_CDROM {
        return Err(format!("[PS_DRIVE_INVALID] {slot}: 不是光驱"));
    }
    Ok(format!("{slot}:"))
}

#[cfg(target_os = "linux")]
fn device(slot: char) -> Result<String, String> {
    use std::os::unix::fs::FileTypeExt;
    let path = crate::linux_hw::slot_device_path(slot).ok_or("[PS_DRIVE_INVALID] 非法光驱")?;
    let block = Path::new(&path);
    if crate::linux_hw::find_mount_info(block).is_some() {
        return Err(format!(
            "[PS_DRIVE_INVALID] 请先卸载 {path} 的文件系统，不要弹盘"
        ));
    }
    let root = Path::new("/sys/class/block")
        .join(block.file_name().unwrap())
        .join("device/scsi_generic");
    let mut devices = Vec::new();
    for entry in fs::read_dir(root)
        .map_err(|error| format!("[PS_DRIVE_INVALID] {path} 缺少 sg 映射：{error}"))?
    {
        let entry = entry.map_err(|error| format!("[PS_DRIVE_INVALID] {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.strip_prefix("sg").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            let target = format!("/dev/{name}");
            if fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_char_device()) {
                devices.push(target);
            }
        }
    }
    if devices.len() != 1 {
        return Err(format!(
            "[PS_DRIVE_INVALID] 无法将 {path} 唯一映射到 /dev/sgN"
        ));
    }
    Ok(devices.remove(0))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn device(_: char) -> Result<String, String> {
    Err("[PS_DRIVE_INVALID] 当前平台未接入光驱".into())
}

pub(super) fn capture(
    slot: char,
    request: &Request,
    redumper: &Tool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<PathBuf, String> {
    let _lease = DriveLeaseManager::global()
        .acquire(slot, LeaseKind::Backup, LeasePolicy::Reject)
        .map_err(|error| format!("[PS_DRIVE_BUSY] {error}"))?;
    let drive = device(slot)?;
    if let Some(seconds) = request.wait_for_disc_seconds {
        let started = Instant::now();
        while win32_media_presence(slot) != MediaPresence::Present {
            check_cancel(cancel)?;
            let elapsed = started.elapsed().as_secs();
            if elapsed >= u64::from(seconds) {
                return Err("[PS_DRIVE_TIMEOUT] 等待光盘超时".into());
            }
            progress("wait", elapsed, u64::from(seconds));
            std::thread::sleep(Duration::from_millis(500));
        }
        if device(slot)? != drive {
            return Err("[PS_DRIVE_INVALID] 等待期间设备发生变化".into());
        }
    }
    capture_with_device(&drive, request, redumper, cancel, progress)
}

pub(super) fn capture_with_device(
    drive: &str,
    request: &Request,
    redumper: &Tool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<PathBuf, String> {
    let staging = request.output_dir.join("capture.partial");
    fs::create_dir(&staging).map_err(output_error)?;
    progress("raw", 0, 0);
    run(
        redumper,
        &["dump", &format!("--drive={drive}"), "--image-name=disc"],
        &staging,
        &request.output_dir.join("dump.log"),
        cancel,
    )?;
    progress("split", 0, 0);
    run(
        redumper,
        &["split", "--image-name=disc"],
        &staging,
        &request.output_dir.join("split.log"),
        cancel,
    )?;
    let cue = staging.join("disc.cue");
    let iso = staging.join("disc.iso");
    match (
        cue.try_exists().map_err(output_error)?,
        iso.try_exists().map_err(output_error)?,
    ) {
        (true, false) => Ok(cue),
        (false, true) => Ok(iso),
        _ => Err("[PS_BACKUP_INVALID] redumper 未产生唯一的 disc.cue 或 disc.iso".into()),
    }
}

pub(super) fn publish_capture(
    image: &image::Image,
    request: &Request,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<(PathBuf, Vec<Value>), String> {
    let source = &image.files[0];
    let cd = image.files.len() > 1;
    if (cd && image.scan.sector_size != 2352)
        || (!cd
            && (image.scan.platform != super::PlatformKind::Ps2 || image.scan.sector_size != 2048))
    {
        return Err(
            "[PS_BACKUP_INVALID] CD 必须保留 2352 字节 BIN/CUE，PS2 DVD 应为 2048 字节 ISO".into(),
        );
    }
    let destination = request.output_dir.join("capture");
    let mut files = Vec::new();
    for path in &image.files {
        progress("verify", files.len() as u64, image.files.len() as u64);
        let (bytes, sha256) = digest(path, cancel).map_err(|error| {
            check_cancel(cancel)
                .err()
                .unwrap_or_else(|| format!("[PS_BACKUP_INVALID] {error}"))
        })?;
        files.push(json!({"path": destination.join(path.file_name().unwrap()), "bytes": bytes, "sha256": sha256}));
    }
    check_cancel(cancel)?;
    publish(source.parent().unwrap(), &destination)?;
    progress("verify", files.len() as u64, files.len() as u64);
    Ok((destination.join(source.file_name().unwrap()), files))
}
