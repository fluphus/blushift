pub(super) mod image;
#[cfg(any(windows, target_os = "linux", test))]
mod mounted;
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) use mounted::probe_mounted;
#[cfg(test)]
mod tests;
mod tools;

use super::{
    CapabilityState, PlatformAdapter, PlatformCapabilities, PlatformCapability, PlatformError,
    PlatformIssue, PlatformKind, PlatformScan, ScanInputKind, local_path_syntax,
};
use crate::deps::{CancelToken, manifest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Adapter(pub(super) PlatformKind);

impl PlatformAdapter for Adapter {
    fn kind(&self) -> PlatformKind {
        self.0
    }

    fn status(&self) -> &'static str {
        "experimental"
    }

    fn capabilities(&self) -> PlatformCapabilities {
        use CapabilityState::{Available, ExternalTool, Unsupported};
        let capture = if self.0 == PlatformKind::Ps1 {
            "redumper 备份 CD 为 2352 字节 BIN/CUE，保留音轨。"
        } else {
            "redumper 备份 CD 为 2352 字节 BIN/CUE，DVD 为 2048 字节逻辑 ISO。"
        };
        PlatformCapabilities {
            probe: PlatformCapability::new(
                Available,
                "只读检查 ISO、BIN 或 CUE 的引导文件和可执行头。",
            ),
            metadata: PlatformCapability::new(
                Available,
                "显示启动文件、轨数及可识别的盘号，不猜测游戏名。",
            ),
            raw_dump: PlatformCapability::new(ExternalTool, capture),
            decrypt: PlatformCapability::new(
                Unsupported,
                "普通游戏数据可直接读取，不提供专有保护解密。",
            ),
            export: PlatformCapability::new(Unsupported, "保留镜像，不另行解包。"),
        }
    }

    fn scan(&self, path: &Path) -> Result<PlatformScan, PlatformError> {
        match image::inspect(path) {
            Ok(found) if found.scan.platform == self.0 => Ok(found.scan),
            result => {
                let mut scan = PlatformScan::new(path, ScanInputKind::IsoFile);
                let reason = result
                    .err()
                    .unwrap_or_else(|| "镜像属于另一代 PlayStation".into());
                scan.error = Some(PlatformIssue::new("PS_SOURCE_INVALID", reason));
                Ok(scan)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Raw,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    action: Action,
    output_dir: PathBuf,
    drive: String,
    wait_for_disc_seconds: Option<u32>,
    expected_platform: Option<PlatformKind>,
    expected_title_id: Option<String>,
    redumper_path: Option<PathBuf>,
    approved_redumper_sha256: Option<String>,
    #[serde(default)]
    allow_downloads: bool,
    #[serde(default)]
    confirm_owned_disc: bool,
}

fn absolute(path: &Path) -> bool {
    path.is_absolute()
        && local_path_syntax(path)
        && !path.components().any(|part| part == Component::ParentDir)
}

fn invalid(reason: &str) -> String {
    format!("[PS_REQUEST_INVALID] {reason}")
}

fn output_error(error: std::io::Error) -> String {
    format!("[PS_OUTPUT_IO] 输出失败：{error}")
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("[PS_CANCELLED] 已取消，已完成的备份保留；请检查输出目录中的临时文件".into());
    }
    Ok(())
}

fn inspect(path: &Path) -> Result<image::Image, String> {
    if !absolute(path) {
        return Err(invalid("镜像必须是本机绝对路径，不含 .."));
    }
    image::inspect(path).map_err(|reason| format!("[PS_SOURCE_INVALID] {reason}"))
}

pub fn probe(path: &Path) -> Result<Value, String> {
    Ok(json!(inspect(path)?))
}

impl Request {
    fn validate(&self) -> Result<(), String> {
        if self
            .wait_for_disc_seconds
            .is_some_and(|seconds| !(1..=86400).contains(&seconds))
        {
            return Err(invalid("waitForDiscSeconds 必须在 1 至 86400 之间"));
        }
        if !matches!(
            self.expected_platform,
            None | Some(PlatformKind::Ps1 | PlatformKind::Ps2)
        ) {
            return Err(invalid("expectedPlatform 只能是 ps1 或 ps2"));
        }
        if self
            .approved_redumper_sha256
            .as_deref()
            .is_some_and(|digest| {
                digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            return Err(invalid("工具 SHA-256 必须是 64 位十六进制字符串"));
        }
        if let Some(serial) = &self.expected_title_id {
            let bytes = serial.as_bytes();
            if bytes.len() != 10
                || bytes[4] != b'-'
                || !bytes[..4].iter().all(u8::is_ascii_alphabetic)
                || !bytes[5..].iter().all(u8::is_ascii_digit)
            {
                return Err(invalid("expectedTitleId 格式应为 SLUS-12345"));
            }
        }
        if !absolute(&self.output_dir)
            || !self.output_dir.parent().is_some_and(Path::is_dir)
            || !fs::symlink_metadata(&self.output_dir)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(invalid(
                "outputDir 必须是尚不存在的本机绝对路径，且父目录已存在",
            ));
        }
        Ok(())
    }

    fn check_identity(&self, image: &image::Image) -> Result<(), String> {
        if self
            .expected_platform
            .is_some_and(|expected| image.scan.platform != expected)
            || self.expected_title_id.as_ref().is_some_and(|expected| {
                !image
                    .scan
                    .title_id
                    .as_ref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(expected))
            })
        {
            return Err(format!(
                "[PS_SOURCE_INVALID] 镜像与预期平台或盘号不符，实际为 {} / {}",
                image.scan.platform.label_zh(),
                image.scan.title_id.as_deref().unwrap_or("盘号未知")
            ));
        }
        Ok(())
    }
}

pub fn run(
    request: Request,
    dry_run: bool,
    token: &Arc<CancelToken>,
    progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<Value, String> {
    let cancel = token.flag();
    check_cancel(cancel)?;
    request.validate()?;
    if !dry_run && !request.confirm_owned_disc {
        return Err("[PS_CONFIRM_REQUIRED] 请先确认拥有光盘及处理授权".into());
    }
    let slot = tools::parse_drive(&request.drive)?;
    let mut redumper = tools::inspect(
        manifest::REDUMPER_ID,
        request.redumper_path.as_deref(),
        cancel,
    )?;
    if !dry_run {
        redumper.approve(request.approved_redumper_sha256.as_deref())?;
        check_cancel(cancel)?;
        let result = redumper.prepare(request.allow_downloads, token, progress);
        check_cancel(cancel)?;
        result?;
    }
    let mut report = json!({
        "action": request.action, "dryRun": dry_run, "drive": request.drive,
        "waitForDiscSeconds": request.wait_for_disc_seconds, "outputDir": request.output_dir,
        "expectedPlatform": request.expected_platform, "expectedTitleId": request.expected_title_id,
        "redumper": redumper, "image": null, "executesExternal": !dry_run,
        "backupFiles": [],
    });
    if dry_run {
        return Ok(report);
    }
    check_cancel(cancel)?;
    fs::create_dir(&request.output_dir).map_err(output_error)?;
    let path = tools::capture(slot, &request, &redumper, cancel, progress)?;
    progress("probe", 0, 0);
    let mut input = inspect(&path)?;
    request.check_identity(&input)?;
    let (published, files) = tools::publish_capture(&input, &request, cancel, progress)?;
    input.scan.path = published.display().to_string();
    report["backupFiles"] = json!(files);
    report["image"] = json!(input);
    Ok(report)
}
