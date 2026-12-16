use super::{
    PlatformConfidence, PlatformKind, PlatformScan, crypto, ps3, ps3_decrypt, ps3_export, ps3_keys,
    ps3_raw,
};
use crate::deps::CancelToken;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Raw,
    Decrypt,
    Export,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub action: Action,
    pub output_dir: PathBuf,
    pub drive: Option<String>,
    pub source_path: Option<PathBuf>,
    pub wait_for_disc_seconds: Option<u32>,
    pub expected_title_id: Option<String>,
    #[serde(default)]
    pub confirm_owned_disc: bool,
    pub dkey_path: Option<PathBuf>,
    pub dkey_dir: Option<PathBuf>,
    #[serde(default)]
    pub use_redump: bool,
    #[serde(default)]
    pub decrypt_before_export: bool,
    #[serde(default)]
    pub allow_decrypt: bool,
}

fn title_id(value: &str) -> Result<String, String> {
    ps3::normalize_title_id(&value.to_ascii_uppercase())
        .ok_or_else(|| "[PS3_TITLE_ID_INVALID] 盘号必须为四个字母和五个数字".into())
}

fn invalid(reason: &str) -> String {
    format!("[PS3_REQUEST_INVALID] {reason}")
}

fn drive_slot(text: &str) -> Result<char, String> {
    let slot = crate::scsi::parse_drive_letter(text);
    #[cfg(target_os = "linux")]
    let slot = slot.and_then(crate::linux_hw::normalize_slot_char);
    slot.filter(|_| !text.chars().any(char::is_control))
        .ok_or_else(|| "[PS3_DRIVE_INVALID] 必须指定单个本机光驱".into())
}

fn scan(path: &Path) -> Result<PlatformScan, String> {
    let result = ps3::scan(path)
        .map_err(|error| format!("[PS3_SOURCE_INVALID] {}", error.to_user_message()))?;
    if result.platform != PlatformKind::Ps3 || result.confidence == PlatformConfidence::Weak {
        return Err("[PS3_PROBE_NOT_PS3] 没有找到 PS3 盘头或游戏目录".into());
    }
    Ok(result)
}

pub fn probe(drive: Option<&str>, source: Option<&Path>) -> Result<Value, String> {
    match (drive, source) {
        (Some(drive), None) => Ok(json!(ps3_raw::probe(drive_slot(drive)?)?)),
        (None, Some(path)) => {
            validate_source_path(path)?;
            let result = scan(path)?;
            let mut value = json!(result);
            value["appVersion"] = json!(result.metadata.and_then(|metadata| metadata.app_version));
            Ok(value)
        }
        _ => Err(invalid("drive 与 sourcePath 必须且只能指定一个")),
    }
}

fn validate_source_path(path: &Path) -> Result<(), String> {
    if !super::local_path_syntax(path) {
        return Err(invalid("sourcePath 需要本机 ISO 或游戏目录路径"));
    }
    Ok(())
}

fn absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && super::local_path_syntax(path)
        && path.to_str().is_some_and(|text| text == text.trim())
        && !path.components().any(|part| part == Component::ParentDir)
}

fn output_io(error: std::io::Error) -> String {
    format!("[PS3_OUTPUT_IO] 无法访问输出目录：{error}")
}

fn check_destination(request: &Request) -> Result<(), String> {
    let path = &request.output_dir;
    if !absolute_path(path) || path.file_name().is_none() {
        return Err(invalid("outputDir 必须是本机新目录的绝对路径"));
    }
    match fs::symlink_metadata(path) {
        Ok(_) => return Err(invalid("outputDir 已存在，不能覆盖")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(output_io(error)),
    }
    let mut ancestor = path.parent().ok_or_else(|| invalid("缺少父目录"))?;
    while !ancestor.try_exists().map_err(output_io)? {
        ancestor = ancestor.parent().ok_or_else(|| invalid("没有可用父目录"))?;
    }
    if !ancestor.is_dir() {
        return Err(invalid("输出目录父路径不是目录"));
    }
    let parent = fs::canonicalize(ancestor).map_err(output_io)?;
    if let Some(source) = &request.source_path
        && source.is_dir()
        && parent.starts_with(fs::canonicalize(source).map_err(output_io)?)
    {
        return Err(invalid("输出目录不能位于源游戏目录内"));
    }
    Ok(())
}

impl Request {
    pub(super) fn requires_decryption(&self) -> bool {
        self.action == Action::Decrypt
            || self.decrypt_before_export
            || self.dkey_path.is_some()
            || self.dkey_dir.is_some()
            || self.use_redump
    }

    fn looks_up_key(&self) -> bool {
        self.requires_decryption() && self.dkey_path.is_none()
    }

    fn validate(&self, dry_run: bool) -> Result<(), String> {
        if self.drive.is_some() == self.source_path.is_some()
            || (self.action == Action::Raw && self.drive.is_none())
        {
            return Err(invalid("drive 与 sourcePath 二选一，raw 仅接受 drive"));
        }
        if self
            .wait_for_disc_seconds
            .is_some_and(|seconds| seconds == 0 || self.drive.is_none())
        {
            return Err(invalid("仅指定光驱时可设置正整数 waitForDiscSeconds"));
        }
        if self.dkey_path.is_some() && (self.dkey_dir.is_some() || self.use_redump) {
            return Err(invalid("指定 dkeyPath 时不能同时请求自动匹配"));
        }
        let decrypts = self.requires_decryption();
        if self.decrypt_before_export && self.action != Action::Export {
            return Err(invalid("decryptBeforeExport 仅适用于 export"));
        }
        if decrypts && self.action == Action::Raw {
            return Err(invalid("raw 不接受密钥或解密选项"));
        }
        if !decrypts && self.allow_decrypt {
            return Err(invalid("仅在请求解密时可设置 allowDecrypt"));
        }
        if let Some(path) = &self.source_path {
            validate_source_path(path)?;
            if decrypts && path.is_dir() {
                return Err(invalid("目录源不能执行盘层解密，请提供 ISO"));
            }
        }
        for path in self.dkey_path.iter().chain(&self.dkey_dir) {
            if !absolute_path(path) {
                return Err(invalid("密钥文件和密钥目录必须指定本机绝对路径"));
            }
        }
        if !dry_run {
            if !self.confirm_owned_disc {
                return Err(super::LEGAL_CONFIRM_REQUIRED.into());
            }
            if decrypts && !self.allow_decrypt {
                return Err("[PS3_DECRYPT_DISABLED] 必须显式允许解密".into());
            }
        }
        check_destination(self)
    }

    fn stages(&self) -> Vec<&'static str> {
        let mut stages = Vec::new();
        if self.wait_for_disc_seconds.is_some() {
            stages.push("wait");
        }
        stages.push("probe");
        if self.drive.is_some() {
            stages.push("raw");
        }
        if self.looks_up_key() {
            stages.push("keyLookup");
        }
        if self.requires_decryption() {
            stages.push("decrypt");
        }
        if self.action == Action::Export {
            stages.push("export");
        }
        stages
    }
}

pub(super) fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("[PS3_WORKFLOW_CANCELLED] 已取消任务".into())
    } else {
        Ok(())
    }
}

fn wait_for_disc(
    wait: Option<u32>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str, u64, u64),
    mut read: impl FnMut() -> Result<ps3_raw::RawProbe, String>,
) -> Result<ps3_raw::RawProbe, String> {
    let started = Instant::now();
    let timeout = Duration::from_secs(u64::from(wait.unwrap_or_default()));
    loop {
        check_cancel(cancel)?;
        match read() {
            Err(error)
                if wait.is_some()
                    && (error.starts_with("[PS3_NO_MEDIA]")
                        || error.starts_with("[PS3_DRIVE_NOT_READY]")) =>
            {
                progress("wait", started.elapsed().as_secs(), timeout.as_secs());
                let backoff = started.elapsed() + Duration::from_millis(800);
                while started.elapsed() < backoff.min(timeout) {
                    check_cancel(cancel)?;
                    std::thread::sleep(Duration::from_millis(80));
                }
                check_cancel(cancel)?;
                if started.elapsed() >= timeout {
                    return Err(format!("[PS3_DRIVE_TIMEOUT] 等待光盘超时：{error}"));
                }
            }
            result => return result,
        }
    }
}

#[derive(Default)]
struct Identity {
    title: Option<String>,
    version: Option<String>,
}

impl Identity {
    fn verify(&mut self, title: Option<&str>) -> Result<(), String> {
        let actual = title.map(title_id).transpose()?;
        if self.title.is_some() && self.title != actual {
            return Err("[PS3_TITLE_MISMATCH] 盘号不符或来源缺少可核对的盘号".into());
        }
        self.title = actual;
        Ok(())
    }

    fn inspect(&mut self, path: &Path) -> Result<(), String> {
        let result = scan(path)?;
        self.verify(result.title_id.as_deref())?;
        if let Some(metadata) = result.metadata {
            if metadata.title_id.is_some() {
                self.verify(metadata.title_id.as_deref())?;
            }
            if self.version.is_some() && self.version != metadata.app_version {
                return Err("[PS3_TITLE_MISMATCH] 导出前后的 APP_VER 不一致".into());
            }
            self.version = metadata.app_version;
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
    request.validate(dry_run)?;
    let slot = request.drive.as_deref().map(drive_slot).transpose()?;
    let mut identity = Identity {
        title: request
            .expected_title_id
            .as_deref()
            .map(title_id)
            .transpose()?,
        version: None,
    };
    if !dry_run {
        progress("probe", 0, 1);
    }
    if let Some(path) = &request.source_path {
        identity.inspect(path)?;
    } else if let Some(drive) = slot.filter(|_| !dry_run) {
        let disc = wait_for_disc(request.wait_for_disc_seconds, cancel, progress, || {
            ps3_raw::probe(drive)
        })?;
        identity.verify(disc.title_id.as_deref())?;
    }
    let mut report = json!({
        "action": request.action, "dryRun": dry_run, "outputDir": request.output_dir,
        "titleId": identity.title, "appVersion": identity.version,
        "useRedump": request.use_redump, "stages": request.stages(),
    });
    if dry_run {
        return Ok(report);
    }
    check_cancel(cancel)?;
    let key = request
        .dkey_path
        .as_deref()
        .map(crypto::load_disc_key)
        .transpose()
        .map_err(|error| error.to_user_message())?;
    let root = &request.output_dir;
    fs::create_dir_all(root.parent().ok_or_else(|| invalid("缺少父目录"))?).map_err(output_io)?;
    check_destination(&request)?;
    fs::create_dir(root).map_err(output_io)?;
    let execute = || -> Result<Value, String> {
        let mut source = if let Some(drive) = slot {
            let raw = root.join("raw.iso");
            let result = ps3_raw::dump(
                drive,
                &raw,
                identity.title.as_deref(),
                cancel,
                &mut |done, total| progress("raw", done, total),
            )?;
            identity.verify(result.title_id.as_deref())?;
            report["raw"] = json!(result);
            report["raw"]["outputPath"] = json!(raw);
            raw
        } else {
            request
                .source_path
                .clone()
                .ok_or_else(|| invalid("缺少来源"))?
        };
        let key = if request.looks_up_key() {
            progress("keyLookup", 0, 1);
            let (matched, provider) = ps3_keys::resolve(
                &source,
                request.dkey_dir.as_deref(),
                request.use_redump,
                cancel,
            )?;
            report["keySource"] = json!(provider);
            progress("keyLookup", 1, 1);
            Some(matched)
        } else {
            key
        };
        if let Some(key) = key.as_ref() {
            check_cancel(cancel)?;
            if request.dkey_path.is_some() {
                report["keySource"] = json!("file");
            }
            let output = root.join("decrypted.iso");
            let result =
                ps3_decrypt::decrypt_iso(&source, &output, key, true, cancel, &mut |event| {
                    progress("decrypt", event.processed_bytes, event.total_bytes)
                })
                .map_err(|error| error.to_user_message())?;
            identity.inspect(&output)?;
            report["decrypted"] = json!(result);
            source = output;
        }
        drop(key);
        if request.action == Action::Export {
            check_cancel(cancel)?;
            let game = root.join("game");
            fs::create_dir(&game).map_err(output_io)?;
            let mut export = || -> Result<_, String> {
                let result = ps3_export::export_ps3(&source, &game, cancel, &mut |event| {
                    progress("export", event.processed_bytes, 0)
                })
                .map_err(|error| match error {
                    ps3_export::ExportError::Cancelled => {
                        "[PS3_EXPORT_CANCELLED] 已取消导出".to_string()
                    }
                    other => other.to_user_message(),
                })?;
                identity.verify(result.title_id.as_deref())?;
                identity.inspect(&game)?;
                Ok(result)
            };
            report["exported"] = json!(export().map_err(|error| {
                if game.symlink_metadata().is_ok_and(|meta| meta.is_dir())
                    && fs::canonicalize(root).is_ok_and(|absolute| {
                        fs::canonicalize(&game).is_ok_and(|path| path == absolute.join("game"))
                    })
                    && fs::remove_dir_all(&game).is_ok()
                {
                    error
                } else {
                    format!("{error}；未能清理未完成的导出：{}", game.display())
                }
            })?);
        }
        report["titleId"] = json!(identity.title);
        report["appVersion"] = json!(identity.version);
        Ok(report)
    };
    execute().map_err(|error| {
        if fs::remove_dir(root).is_err() {
            format!("{error}；已完成的备份和诊断保留在 {}", root.display())
        } else {
            error
        }
    })
}

#[cfg(test)]
mod tests;
