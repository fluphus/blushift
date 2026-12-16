//! 只读已挂载光盘的启动配置和文件头。根目录只来自光驱卷查询，盘内路径不可信。

use super::{PlatformKind, image};
use crate::disc::PlayStation;
use crate::platforms::ps3_export::sanitize_entry_name;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) fn probe_mounted(root: &Path) -> Option<PlayStation> {
    if !root.is_absolute() {
        return None;
    }
    let root_meta = root.symlink_metadata().ok()?;
    if !root_meta.is_dir() || is_link(&root_meta) {
        return None;
    }
    let (mut config, size) = open_file(root, "SYSTEM.CNF")?;
    if !(1..=image::MAX_CNF).contains(&size) {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    config.read_exact(&mut bytes).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim_end_matches('\0');
    if !text.lines().all(|line| {
        line.bytes()
            .all(|byte| byte == b'\t' || (b' '..=b'~').contains(&byte))
    }) {
        return None;
    }
    let (platform, path) = image::boot(text, true).ok()?;
    let (mut executable, size) = open_file(root, &path)?;
    let mut header = [0; image::BOOT_HEADER_SIZE];
    executable.read_exact(&mut header).ok()?;
    image::boot_header(platform, &header, size)?;
    match platform {
        PlatformKind::Ps1 => Some(PlayStation::Ps1),
        PlatformKind::Ps2 => Some(PlayStation::Ps2),
        _ => None,
    }
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn entry(parent: &Path, name: &str) -> Option<(PathBuf, Metadata)> {
    // 逐级拒绝设备名、路径跳转和重解析点，不枚举目录，不跟随链接。
    sanitize_entry_name(name).ok()?;
    let path = parent.join(name);
    let (path, metadata) = match path.symlink_metadata() {
        Ok(metadata) => (path, metadata),
        // Linux ISO9660 默认将大写文件名映射为小写。
        #[cfg(target_os = "linux")]
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let lower = parent.join(name.to_ascii_lowercase());
            let metadata = lower.symlink_metadata().ok()?;
            (lower, metadata)
        }
        Err(_) => return None,
    };
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != parent.symlink_metadata().ok()?.dev() {
            return None;
        }
    }
    (!is_link(&metadata)).then_some((path, metadata))
}

fn open_file(root: &Path, relative: &str) -> Option<(File, u64)> {
    let mut parent = root.to_path_buf();
    let mut names = relative.split('/');
    let filename = names.next_back()?;
    for name in names {
        let (path, metadata) = entry(&parent, name)?;
        if !metadata.is_dir() {
            return None;
        }
        parent = path;
    }
    let (path, metadata) = entry(&parent, filename)?;
    if !metadata.is_file() {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && !is_link(&metadata)).then_some((file, metadata.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::test_support::TempDir;
    use std::fs;

    #[test]
    fn mounted_boot_requires_a_bounded_unambiguous_optical_path_and_matching_header() {
        let volume = TempDir::new("mounted-boot");
        let root = volume.path();
        let config = root.join("SYSTEM.CNF");
        let target = root.join("PSX.EXE");
        let valid = r"BOOT=cdrom:\PSX.EXE;1";
        fs::write(&config, valid).unwrap();
        assert_eq!(probe_mounted(root), None);
        let mut exe = [0; 4096];
        fs::write(&target, exe).unwrap();
        assert_eq!(probe_mounted(root), None);
        exe[..8].copy_from_slice(b"PS-X EXE");
        exe[28..32].copy_from_slice(&2048u32.to_le_bytes());
        fs::write(&target, &exe[..4095]).unwrap();
        assert_eq!(probe_mounted(root), None);
        fs::write(&target, exe).unwrap();
        fs::remove_file(&config).unwrap();
        assert_eq!(probe_mounted(root), None);
        for bad in [
            "VER = 1.00",
            "BOOT=PSX.EXE",
            "BOOT=host:PSX.EXE",
            r"BOOT=cdrom:\\PSX.EXE",
            r"BOOT=cdrom:\..\PSX.EXE",
            r"BOOT2=cdrom0:\PSX.EXE;1",
            "BOOT=cdrom:PSX.EXE\nBOOT=cdrom:PSX.EXE",
            "BOOT=cdrom:PSX.EXE\nBOOT2=cdrom0:PSX.EXE",
            "BOOT=cdrom:PSX.EXE\0\nVER=1.00",
        ] {
            fs::write(&config, bad).unwrap();
            assert_eq!(probe_mounted(root), None, "{bad:?}");
        }
        let mut padded = valid.as_bytes().to_vec();
        padded.resize(image::MAX_CNF as usize, 0);
        fs::write(&config, &padded).unwrap();
        assert_eq!(probe_mounted(root), Some(PlayStation::Ps1));
        padded.push(0);
        fs::write(&config, padded).unwrap();
        assert_eq!(probe_mounted(root), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mounted_boot_never_follows_a_directory_or_file_link() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new("mounted-links");
        let root = temp.path();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/file"), b"data").unwrap();
        symlink("real", root.join("alias")).unwrap();
        symlink("real/file", root.join("SYSTEM.CNF")).unwrap();
        assert!(open_file(root, "real/file").is_some());
        assert!(open_file(root, "alias/file").is_none());
        assert!(open_file(root, "SYSTEM.CNF").is_none());
    }
}
