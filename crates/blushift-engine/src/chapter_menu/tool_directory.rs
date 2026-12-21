//! Desktop-only MKVToolNix preference. Discovery and validation live in the shared core.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use blushift_core::platform::paths::{PlatformPaths, ensure_dir};
use blushift_core::platform::tools::{mkvtoolnix_settings_path, validate_mkvtoolnix_directory};

use super::{coded, codes};
use crate::deps::manifest::{mkvtoolnix_spec, unique_suffix};

/// 只校验托管的固定版本。系统安装和用户自备工具允许使用其他版本。
pub(crate) fn verify_managed(
    path: &Path,
    roots: &[(PathBuf, super::apply::MkvpropeditSource)],
) -> Result<(), String> {
    let Some(directory) = path.parent() else {
        return Ok(());
    };
    let Some(spec) = mkvtoolnix_spec() else {
        return Ok(());
    };
    if roots
        .iter()
        .any(|(root, _)| spec.target_dir(root) == directory)
    {
        crate::deps::mkvtoolnix::verify(directory, &spec).map_err(|_| {
            coded(
                codes::MKVTOOLNIX_DAMAGED,
                "托管的 MKVToolNix 不完整或校验失败，请修复或选择其他目录。",
            )
        })?;
    }
    Ok(())
}

pub(super) fn set(paths: &PlatformPaths, directory: Option<&str>) -> Result<(), String> {
    let path = mkvtoolnix_settings_path(paths)
        .ok_or_else(|| coded(codes::CHAPTER_IO_FAILED, "无法定位应用配置目录"))?;
    let result = match directory {
        Some(raw) => {
            validate_mkvtoolnix_directory(Path::new(raw), paths.os)
                .map_err(|error| coded(codes::MKVTOOLNIX_DIRECTORY_INVALID, error))?;
            save(&path, raw)
        }
        None => match fs::remove_file(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        },
    };
    result.map_err(|error| {
        coded(
            codes::CHAPTER_IO_FAILED,
            format!(
                "无法更新 MKVToolNix 目录设置（{}）：{error}",
                path.display()
            ),
        )
    })
}

fn save(path: &Path, directory: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", unique_suffix()));
    let mut file = fs::File::create_new(&tmp)?;
    let result = file
        .write_all(directory.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
