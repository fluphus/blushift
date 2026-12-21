//! 只读取固定的 MKVToolNix 便携包。安装时不执行 7-Zip、AppImage 或包内程序。
use super::CancelToken;
use super::archive::{self, ArchiveError};
use super::downloader::{self, DownloadError};
use super::manifest::ComponentSpec;
use std::fs;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use std::io::Cursor;
use std::io::Read;
use std::path::Path;

#[cfg(all(test, target_arch = "x86_64", any(windows, target_os = "linux")))]
mod tests;

const MAX_FILE: u64 = 64 << 20;
const MAX_TOTAL: u64 = 384 << 20;
const MAX_ENTRIES: usize = 2048;

#[cfg(windows)]
const EXECUTABLES: &[&str] = &["mkvmerge.exe", "mkvpropedit.exe", "mkvextract.exe"];
#[cfg(not(windows))]
const EXECUTABLES: &[&str] = &[
    "mkvmerge",
    "mkvpropedit",
    "mkvextract",
    "usr/bin/mkvmerge",
    "usr/bin/mkvpropedit",
    "usr/bin/mkvextract",
];

/// 复用同一校验判断 staging、用户安装目录与便携副本。Linux 的启动脚本和库同样受保护。
/// 同一官方包也可能只装过两个工具，不能仅凭版本和整包摘要判定已安装。
pub(crate) fn verify(dir: &Path, spec: &ComponentSpec) -> Result<(), DownloadError> {
    let invalid = |path: &Path| DownloadError::Io {
        path: path.into(),
        message: "MKVToolNix 文件缺失、链接、权限异常或缺少固定摘要".into(),
    };
    if EXECUTABLES
        .iter()
        .any(|name| !spec.pinned_binaries.contains_key(*name))
        || !spec.pinned_binaries.contains_key("COPYING.txt")
    {
        return Err(invalid(dir));
    }
    for folder in dir.ancestors().take(2) {
        archive::check_directory(folder).map_err(|_| invalid(folder))?;
    }
    for (name, pin) in &spec.pinned_binaries {
        let relative = archive::safe_relative_path(name).map_err(|_| invalid(dir))?;
        let path = dir.join(&relative);
        let mut folder = dir.to_path_buf();
        for part in relative.parent().unwrap_or(Path::new("")).iter() {
            folder.push(part);
            archive::check_directory(&folder).map_err(|_| invalid(&folder))?;
        }
        let meta = path.symlink_metadata().map_err(|_| invalid(&path))?;
        if archive::is_link(&meta) || !meta.is_file() || !(1..=MAX_FILE).contains(&meta.len()) {
            return Err(invalid(&path));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if EXECUTABLES.contains(&name.as_str()) && meta.permissions().mode() & 0o111 == 0 {
                return Err(invalid(&path));
            }
        }
        downloader::verify_file(&path, None, Some(pin))?;
    }
    Ok(())
}

fn check_entry(name: &str, size: u64, total: &mut u64) -> Result<(), ArchiveError> {
    archive::safe_relative_path(name)?;
    if size > MAX_FILE {
        return Err(ArchiveError::EntryTooLarge {
            entry: name.into(),
            size,
            limit: MAX_FILE,
        });
    }
    *total = total.saturating_add(size);
    if *total > MAX_TOTAL {
        return Err(ArchiveError::ArchiveTooLarge {
            total: *total,
            limit: MAX_TOTAL,
        });
    }
    Ok(())
}

pub(super) fn extract(
    spec: &ComponentSpec,
    asset: &Path,
    staging: &Path,
    cancel: Option<&CancelToken>,
) -> Result<(), ArchiveError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(ArchiveError::Cancelled);
    }
    // 离线文件在通用校验后仍可能被替换。限定大小并只解析这份摘要匹配的不可变快照。
    let size = spec
        .size
        .filter(|&n| n > 0 && n <= 128 << 20)
        .ok_or_else(|| ArchiveError::InvalidArchive("MKVToolNix 安装包大小无效".into()))?;
    let mut data = Vec::with_capacity(size as usize);
    fs::File::open(asset)
        .and_then(|file| file.take(size + 1).read_to_end(&mut data))
        .map_err(|error| ArchiveError::io(asset, &error))?;
    if data.len() as u64 != size || spec.sha256.as_deref() != Some(&downloader::sha256_bytes(&data))
    {
        return Err(ArchiveError::InvalidArchive(
            "MKVToolNix 安装包在校验后发生变化".into(),
        ));
    }
    archive::check_directory(staging).map_err(|error| ArchiveError::io(staging, &error))?;
    let root = staging
        .canonicalize()
        .map_err(|error| ArchiveError::io(staging, &error))?;
    unpack(&data, &root, spec, cancel)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn unpack(
    data: &[u8],
    root: &Path,
    spec: &ComponentSpec,
    cancel: Option<&CancelToken>,
) -> Result<(), ArchiveError> {
    use sevenz_rust2::{ArchiveReader, EntryDecision, Password};
    let failed =
        |e: sevenz_rust2::Error| ArchiveError::InvalidArchive(format!("MKVToolNix 7z：{e}"));
    // 官方固实包使用 256 MiB LZMA2 字典和 BCJ2。限制解码内存并预检全部条目（含跳过项）。
    let mut reader =
        ArchiveReader::new_with_memory_limit(Cursor::new(data), Password::empty(), 320 * 1024)
            .map_err(failed)?;
    let archive = reader.archive();
    if archive.files.len() > MAX_ENTRIES {
        return Err(ArchiveError::TooManyEntries {
            count: archive.files.len(),
            limit: MAX_ENTRIES,
        });
    }
    let mut total = 0;
    let mut selected = std::collections::BTreeMap::new();
    let policy = archive::ExtractPolicy::from_files(&spec.files)?;
    for (index, file) in archive.files.iter().enumerate() {
        let name = file.name().replace('\\', "/");
        check_entry(&name, file.size(), &mut total)?;
        let attributes = file.windows_attributes();
        // 7z 可用重解析点属性，或高 16 位中的 Unix 文件模式表示链接/特殊文件。
        if attributes & 0x400 != 0
            || !matches!((attributes >> 16) & 0xf000, 0 | 0x4000 | 0x8000)
            || file.is_anti_item()
        {
            return Err(ArchiveError::SymlinkEntry { entry: name });
        }
        if archive.is_file_encrypted(index) {
            return Err(ArchiveError::EncryptedEntry { entry: name });
        }
        if !file.is_directory()
            && let Some(mapping) = policy
                .mappings()
                .iter()
                .find(|m| m.source.eq_ignore_ascii_case(&name))
            && selected
                .insert(file.name().to_owned(), &mapping.destination)
                .is_some()
        {
            return Err(ArchiveError::DuplicateEntry { entry: name });
        }
    }
    // 固实包必须按顺序解码；取齐白名单后无需再解码 GUI 和其它工具。
    let mut failure = None;
    reader
        .for_each_entries_with_decision(|file, stream| {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                failure = Some(ArchiveError::Cancelled);
            } else if let Some(target) = selected.remove(file.name()) {
                failure = archive::write_entry(root, target, stream, file.size(), cancel).err();
            }
            Ok(if failure.is_some() || selected.is_empty() {
                EntryDecision::Stop
            } else {
                EntryDecision::Continue
            })
        })
        .map_err(failed)?;
    failure.map_or(Ok(()), Err)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
// 上游二进制带构建机的绝对 RPATH。仅为本进程指定库路径，不修改用户环境或工作目录。
const LAUNCHER: &str = r#"#!/bin/sh
set -eu
root=${0%/*}
tool=${0##*/}
case "$tool" in mkvmerge|mkvpropedit|mkvextract) ;; *) exit 126 ;; esac
exec /lib64/ld-linux-x86-64.so.2 --inhibit-rpath '' --library-path '$ORIGIN/../lib' "$root/usr/bin/$tool" "$@"
"#;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn unpack(
    data: &[u8],
    root: &Path,
    spec: &ComponentSpec,
    cancel: Option<&CancelToken>,
) -> Result<(), ArchiveError> {
    use backhand::{FilesystemReader, InnerNode};
    use std::os::unix::fs::PermissionsExt;

    // Type 2 AppImage：SquashFS 紧跟 ELF64 节头表。不运行 AppImage，也无需 FUSE。
    let bad_header = || ArchiveError::InvalidArchive("不是 Linux x64 Type 2 AppImage".into());
    if data.len() < 64
        || !data.starts_with(b"\x7fELF\x02\x01")
        || &data[8..11] != b"AI\x02"
        || &data[18..20] != b"\x3e\0"
    {
        return Err(bad_header());
    }
    let section_offset = u64::from_le_bytes(data[40..48].try_into().unwrap());
    let entry_size = u16::from_le_bytes([data[58], data[59]]);
    let count = u16::from_le_bytes([data[60], data[61]]);
    let offset = section_offset
        .checked_add(u64::from(entry_size) * u64::from(count))
        .ok_or_else(bad_header)?;
    let image = data
        .get(offset as usize..)
        .filter(|s| s.starts_with(b"hsqs"))
        .ok_or_else(bad_header)?;
    let failed = |e: backhand::BackhandError| {
        ArchiveError::InvalidArchive(format!("MKVToolNix SquashFS：{e}"))
    };
    let filesystem = FilesystemReader::from_reader(Cursor::new(image)).map_err(failed)?;
    let mut total = 0;
    for (index, node) in filesystem.files().enumerate() {
        if index >= MAX_ENTRIES {
            return Err(ArchiveError::TooManyEntries {
                count: index + 1,
                limit: MAX_ENTRIES,
            });
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(ArchiveError::Cancelled);
        }
        let Some(name) = node.fullpath.strip_prefix("/").ok().and_then(Path::to_str) else {
            continue;
        };
        if !spec.files.iter().any(|allowed| name == allowed) {
            continue;
        }
        let InnerNode::File(file) = &node.inner else {
            return Err(ArchiveError::SymlinkEntry { entry: name.into() });
        };
        let size = file.file_len() as u64;
        check_entry(name, size, &mut total)?;
        let mut reader = filesystem.file(file).reader_checked().map_err(failed)?;
        archive::write_entry(root, name, &mut reader, size, cancel)?;
    }
    // AppImage 没有 COPYING。仓库内 GPL v2 全文与官方 Windows 包中的 COPYING 完全一致。
    const GPL: &[u8] = include_bytes!("../../../../tools/packaging/licenses/GPL-2.0.txt");
    for (name, mut bytes) in [
        ("COPYING.txt", GPL),
        ("mkvmerge", LAUNCHER.as_bytes()),
        ("mkvpropedit", LAUNCHER.as_bytes()),
        ("mkvextract", LAUNCHER.as_bytes()),
    ] {
        let size = bytes.len() as u64;
        archive::write_entry(root, name, &mut bytes, size, cancel)?;
    }
    for name in EXECUTABLES {
        let path = root.join(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .map_err(|error| ArchiveError::io(&path, &error))?;
    }
    Ok(())
}

#[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
fn unpack(
    _: &[u8],
    _: &Path,
    _: &ComponentSpec,
    _: Option<&CancelToken>,
) -> Result<(), ArchiveError> {
    Err(ArchiveError::InvalidArchive(
        "当前平台没有托管的 MKVToolNix 安装包".into(),
    ))
}
