use super::*;
use crate::deps::downloader::{MockFetcher, sha256_bytes};
use crate::deps::installer::{
    ComponentSource, InstallError, InstallEvent, Installer, NOTICE_FILE_NAME,
};
use crate::deps::manifest::{MKVTOOLNIX_ID, TrustMode, mkvtoolnix_spec};
use crate::deps::test_support::TempDir;

#[cfg(windows)]
const EXTRACT_FILES: &[&str] = &["mkvextract.exe"];
#[cfg(target_os = "linux")]
const EXTRACT_FILES: &[&str] = &["mkvextract", "usr/bin/mkvextract"];

// 生成真实容器，内容仅为目标文件名。单测不联网、不运行包内程序。
#[cfg(windows)]
fn package(spec: &ComponentSpec, unsafe_entry: bool) -> Vec<u8> {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod};
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    writer.set_encrypt_header(false);
    for file in &spec.files {
        let (source, target) = file.split_once("=>").unwrap();
        writer
            .push_archive_entry(ArchiveEntry::new_file(source), Some(target.as_bytes()))
            .unwrap();
    }
    let extra = if unsafe_entry {
        "../escape"
    } else {
        "mkvtoolnix/gui"
    };
    writer
        .push_archive_entry(ArchiveEntry::new_file(extra), Some(&b"ignored"[..]))
        .unwrap();
    writer.finish().unwrap().into_inner()
}

#[cfg(target_os = "linux")]
fn package(spec: &ComponentSpec, unsafe_entry: bool) -> Vec<u8> {
    use backhand::{FilesystemCompressor, FilesystemWriter, NodeHeader, compression::Compressor};
    let mut writer = FilesystemWriter::default();
    writer.set_compressor(FilesystemCompressor::new(Compressor::Gzip, None).unwrap());
    for path in ["usr/bin", "usr/lib"] {
        writer.push_dir_all(path, NodeHeader::default()).unwrap();
    }
    for name in &spec.files {
        if unsafe_entry && name == "usr/bin/mkvmerge" {
            writer
                .push_symlink("../../../escape", name, NodeHeader::default())
                .unwrap();
        } else {
            writer
                .push_file(name.as_bytes(), name, NodeHeader::default())
                .unwrap();
        }
    }
    writer
        .push_file(&b"ignored"[..], "usr/bin/gui", NodeHeader::default())
        .unwrap();
    let mut header = vec![0; 64];
    header[..6].copy_from_slice(b"\x7fELF\x02\x01");
    header[8..11].copy_from_slice(b"AI\x02");
    header[18] = 0x3e;
    header[40] = 64;
    let mut image = Cursor::new(header);
    writer.write_with_offset(&mut image, 64).unwrap();
    image.into_inner()
}

fn fixture(unsafe_entry: bool) -> (ComponentSpec, Vec<u8>) {
    let mut spec = mkvtoolnix_spec().unwrap();
    let bytes = package(&spec, unsafe_entry);
    spec.size = Some(bytes.len() as u64);
    spec.sha256 = Some(sha256_bytes(&bytes));
    for name in &spec.files {
        let target = name
            .split_once("=>")
            .map_or(name.as_str(), |(_, target)| target);
        *spec.pinned_binaries.get_mut(target).unwrap() = sha256_bytes(target.as_bytes());
    }
    (spec, bytes)
}

#[test]
fn online_installs_three_clis_once_and_offline_repairs_each_pinned_file() {
    let tmp = TempDir::new("mkvtoolnix");
    let (spec, bytes) = fixture(false);
    let offline = tmp.write("original.bin", &bytes);
    let fetcher = MockFetcher::new();
    fetcher.push_bytes(bytes.clone());
    let deps = tmp.mkdir("deps");
    let installer = Installer::new(&fetcher, &deps);
    assert!(
        !installer
            .pending_components()
            .iter()
            .any(|s| s.id == MKVTOOLNIX_ID)
    );
    let result = installer
        .install(&spec, ComponentSource::Online, &mut |_| {})
        .unwrap();
    assert_eq!(result.trust_mode, TrustMode::Pinned);
    assert_eq!(result.used_url.as_deref(), spec.primary_url());
    assert!(result.verified && !result.already_installed);
    let dir = result.target;
    assert_eq!(dir, spec.target_dir(&deps));
    assert!(!dir.join("gui").exists() && !dir.join("usr/bin/gui").exists());
    let notice = fs::read_to_string(dir.join(NOTICE_FILE_NAME)).unwrap();
    assert!(notice.contains("GPL-2.0-only") && notice.contains(".tar.xz"));
    assert!(dir.join("COPYING.txt").is_file());
    #[cfg(windows)]
    {
        let records = crate::deps::manifest::Manifest::load(&installer.manifest_path()).unwrap();
        assert!(
            records
                .status(MKVTOOLNIX_ID)
                .unwrap()
                .license_files
                .iter()
                .any(|name| name == "licenses/LGPL-2.1.txt")
        );
    }
    assert!(
        installer
            .install(&spec, ComponentSource::Online, &mut |_| {})
            .unwrap()
            .already_installed
    );
    for &name in EXTRACT_FILES {
        assert!(spec.required_files.iter().any(|file| file == name));
        let mut unpinned = spec.clone();
        assert!(unpinned.pinned_binaries.remove(name).is_some());
        assert!(verify(&dir, &unpinned).is_err());
    }
    for file in spec.pinned_binaries.keys() {
        fs::write(dir.join(file), b"corrupt").unwrap();
        assert!(verify(&dir, &spec).is_err());
        assert!(
            !installer
                .install_offline(&spec, &offline, &mut |_| {})
                .unwrap()
                .already_installed
        );
        verify(&dir, &spec).unwrap();
    }
    assert!(matches!(
        installer.install_offline_override(
            &spec,
            &offline,
            spec.sha256.as_deref().unwrap(),
            &mut |_| {}
        ),
        Err(InstallError::UnsupportedComponent { .. })
    ));
    assert_eq!(fetcher.request_count(), 1);
    assert_eq!(fs::read(&offline).unwrap(), bytes);
}

#[test]
fn same_package_upgrades_two_tool_install_offline_and_preserves_manual_tools() {
    let tmp = TempDir::new("mkvtoolnix-upgrade");
    let (spec, bytes) = fixture(false);
    let offline = tmp.write("original.bin", &bytes);
    let deps = tmp.mkdir("deps");
    let fetcher = MockFetcher::new();
    let installer = Installer::new(&fetcher, &deps);
    let install = || installer.install_offline(&spec, &offline, &mut |_| {});
    let manual = tmp.write(
        &format!("deps/{MKVTOOLNIX_ID}/{}", EXECUTABLES[0]),
        b"manual",
    );
    let original = install().unwrap();

    // 保留已安装记录、版本及整包摘要，仅还原旧版实际安装的文件布局。
    for &name in EXTRACT_FILES {
        fs::remove_file(original.target.join(name)).unwrap();
    }
    #[cfg(target_os = "linux")]
    for name in ["mkvmerge", "mkvpropedit"] {
        fs::write(
            original.target.join(name),
            LAUNCHER.replace("|mkvextract", ""),
        )
        .unwrap();
    }
    assert!(verify(&original.target, &spec).is_err());
    let upgraded = install().unwrap();
    assert!(upgraded.verified && !upgraded.already_installed);
    assert_eq!(upgraded.sha256, original.sha256);
    assert_eq!(upgraded.target, original.target);
    verify(&upgraded.target, &spec).unwrap();
    assert!(install().unwrap().already_installed);
    assert_eq!(fs::read(manual).unwrap(), b"manual");
    assert_eq!(fetcher.request_count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn links_cannot_redirect_cleanup_publication_or_verification() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = TempDir::new("mkvtoolnix-link");
    let (spec, bytes) = fixture(false);
    let offline = tmp.write("package", &bytes);
    let fetcher = MockFetcher::new();
    let deps = tmp.mkdir("deps");
    let outside = tmp.mkdir("outside");
    let sentinel = tmp.write("outside/keep", b"keep");
    let installer = Installer::new(&fetcher, &deps);
    let install = || installer.install_offline(&spec, &offline, &mut |_| {});
    let staging = installer.staging_root();
    symlink(&outside, &staging).unwrap();
    assert!(installer.cleanup_staging().is_err());
    assert!(install().is_err());
    assert_eq!(fs::read(sentinel).unwrap(), b"keep");
    fs::remove_file(staging).unwrap();
    let component = deps.join(MKVTOOLNIX_ID);
    symlink(&outside, &component).unwrap();
    assert!(install().is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    fs::remove_file(component).unwrap();
    let dir = install().unwrap().target;
    for name in EXECUTABLES {
        let tool = dir.join(name);
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(verify(&dir, &spec).is_err());
        assert!(!install().unwrap().already_installed);
    }
    fs::rename(dir.join("usr/lib"), outside.join("lib")).unwrap();
    symlink(outside.join("lib"), dir.join("usr/lib")).unwrap();
    assert!(verify(&dir, &spec).is_err());
}

#[test]
fn rejects_unsafe_archive_bad_pin_and_replaced_offline_file_before_publication() {
    let tmp = TempDir::new("mkvtoolnix-safety");
    let fetcher = MockFetcher::new();
    let deps = tmp.mkdir("deps");
    let installer = Installer::new(&fetcher, &deps);
    let (bad, bytes) = fixture(true);
    let path = tmp.write("offline", &bytes);
    assert!(matches!(
        installer.install_offline(&bad, &path, &mut |_| {}),
        Err(InstallError::Archive(
            ArchiveError::SymlinkEntry { .. } | ArchiveError::PathTraversal { .. }
        ))
    ));
    let (spec, bytes) = fixture(false);
    fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    assert!(matches!(
        installer.install_offline(&spec, &path, &mut |_| {}),
        Err(InstallError::Verify(DownloadError::SizeMismatch { .. }))
    ));
    fs::write(&path, &bytes).unwrap();
    for &name in EXECUTABLES {
        let mut wrong = spec.clone();
        wrong.pinned_binaries.insert(name.into(), "0".repeat(64));
        assert!(matches!(
            installer.install_offline(&wrong, &path, &mut |_| {}),
            Err(InstallError::Verify(DownloadError::Sha256Mismatch { .. }))
        ));
    }
    let mut swapped = bytes;
    swapped[0] ^= 1;
    let result = installer.install_offline(&spec, &path, &mut |event| {
        if matches!(event, InstallEvent::Extracting { .. }) {
            fs::write(&path, &swapped).unwrap();
        }
    });
    assert!(matches!(
        result,
        Err(InstallError::Archive(ArchiveError::InvalidArchive(_)))
    ));
    assert!(matches!(
        installer.install_offline(&spec, &path, &mut |_| {}),
        Err(InstallError::Verify(DownloadError::Sha256Mismatch { .. }))
    ));
    assert!(!spec.target_dir(&deps).exists());
    assert!(!installer.staging_root().join("escape").exists());
    assert_eq!(installer.staging_root().read_dir().unwrap().count(), 0);
    assert_eq!(fetcher.request_count(), 0);
}

#[test]
fn extraction_is_bounded_and_cancellable() {
    let mut total = MAX_TOTAL;
    assert!(matches!(
        check_entry("huge", MAX_FILE + 1, &mut total),
        Err(ArchiveError::EntryTooLarge { .. })
    ));
    assert!(matches!(
        check_entry("more", 1, &mut total),
        Err(ArchiveError::ArchiveTooLarge { .. })
    ));
    let tmp = TempDir::new("mkvtoolnix-cancel");
    let (spec, bytes) = fixture(false);
    let path = tmp.write("offline", &bytes);
    let token = std::sync::Arc::new(CancelToken::new());
    let fetcher = MockFetcher::new();
    let installer = Installer::new(&fetcher, tmp.mkdir("deps")).with_cancel(token.clone());
    let result = installer.install_offline(&spec, &path, &mut |event| {
        if matches!(event, InstallEvent::Extracting { .. }) {
            token.cancel();
        }
    });
    assert!(matches!(result, Err(InstallError::Cancelled)));
    assert_eq!(installer.staging_root().read_dir().unwrap().count(), 0);
}
