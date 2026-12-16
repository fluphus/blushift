use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::ps3::{ISO_PROBE_BYTES, PS3_SECTOR_SIZE, normalize_title_id, parse_disc_header};
use super::ps3_decrypt::part_path_for;
use crate::drive_lease::{DriveLeaseManager, LeaseKind, LeasePolicy};

const CHUNK_BYTES: usize = 32 * PS3_SECTOR_SIZE as usize;

#[repr(align(4096))]
struct ReadBuffer([u8; CHUNK_BYTES]);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RawProbe {
    pub title_id: Option<String>,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RawReport {
    pub title_id: Option<String>,
    pub size_bytes: u64,
    pub sha256: String,
}

pub fn probe(drive: char) -> Result<RawProbe, String> {
    with_drive(drive, LeaseKind::Probe, |source, size_bytes| {
        read_header(source, size_bytes, &mut ReadBuffer([0; CHUNK_BYTES]))
    })
}

pub fn dump(
    drive: char,
    output: &Path,
    expected_title_id: Option<&str>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<RawReport, String> {
    check_cancel(cancel)?;
    check_output(output)?;
    with_drive(drive, LeaseKind::Backup, |source, size_bytes| {
        dump_stream(
            source,
            size_bytes,
            output,
            expected_title_id,
            cancel,
            progress,
        )
    })
}

fn with_drive<Output>(
    drive: char,
    kind: LeaseKind,
    operation: impl FnOnce(&mut File, u64) -> Result<Output, String>,
) -> Result<Output, String> {
    let lease = DriveLeaseManager::global()
        .acquire(drive, kind, LeasePolicy::Reject)
        .map_err(|error| format!("[PS3_{}] {error}", error.code()))?;
    let (mut source, size_bytes) = open_drive(lease.drive())?;
    operation(&mut source, size_bytes)
}

fn drive_error(action: &str, error: io::Error) -> String {
    #[cfg(windows)]
    let no_media = matches!(error.raw_os_error(), Some(21 | 1112));
    #[cfg(target_os = "linux")]
    let no_media = matches!(error.raw_os_error(), Some(123 | 6));
    #[cfg(not(any(windows, target_os = "linux")))]
    let no_media = false;
    let code = if no_media {
        "PS3_NO_MEDIA"
    } else if error.kind() == io::ErrorKind::PermissionDenied {
        "PS3_DRIVE_ACCESS_DENIED"
    } else {
        "PS3_RAW_READ_ERRORS"
    };
    format!("[{code}] {action}失败：{error}")
}

#[cfg(windows)]
fn open_drive(drive: char) -> Result<(File, u64), String> {
    use crate::disc::drives::{DRIVE_CDROM, real_drive_type};
    use crate::scsi::probe::drive_letter_to_device_path;

    let path = drive_letter_to_device_path(drive)
        .ok_or_else(|| "[PS3_DRIVE_INVALID] 非法光驱盘符".to_string())?;
    if real_drive_type(drive) != DRIVE_CDROM {
        return Err(format!("[PS3_DRIVE_INVALID] {drive}: 不是光驱"));
    }
    let source = File::open(path).map_err(|error| drive_error("只读打开光驱", error))?;
    let size_bytes =
        windows_capacity(&source).map_err(|error| drive_error("获取光盘容量", error))?;
    Ok((source, size_bytes))
}

#[cfg(windows)]
fn windows_capacity(source: &File) -> io::Result<u64> {
    use std::ffi::c_void;
    use std::mem::{size_of, size_of_val};
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            device: *mut c_void,
            code: u32,
            input: *mut c_void,
            input_size: u32,
            output: *mut c_void,
            output_size: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405c;
    const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00a0;
    let query = |code, index: usize| {
        let mut data = [0i64; 64];
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                source.as_raw_handle(),
                code,
                null_mut(),
                0,
                data.as_mut_ptr().cast(),
                size_of_val(&data) as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if (returned as usize) < (index + 1) * size_of::<i64>() || data[index] < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "容量返回值无效"));
        }
        Ok(data[index] as u64)
    };
    match query(IOCTL_DISK_GET_LENGTH_INFO, 0) {
        Err(error) if matches!(error.raw_os_error(), Some(1 | 50 | 87)) => {
            query(IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, 3)
        }
        result => result,
    }
}

#[cfg(target_os = "linux")]
fn open_drive(drive: char) -> Result<(File, u64), String> {
    use crate::linux_hw;
    use blushift_core::linux_sys::{CDS_DRIVE_NOT_READY, CDS_NO_DISC, CDS_TRAY_OPEN};
    use std::io::{Seek, SeekFrom};
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileTypeExt;

    let path = linux_hw::slot_device_path(drive)
        .ok_or_else(|| "[PS3_DRIVE_INVALID] 非法 Linux 光驱槽位".to_string())?;
    let device = Path::new(&path);
    let metadata =
        fs::symlink_metadata(device).map_err(|error| drive_error("检查光驱节点", error))?;
    if !metadata.file_type().is_block_device() {
        return Err(format!("[PS3_DRIVE_INVALID] {path} 不是光驱块设备"));
    }
    match linux_hw::query_drive_status(device) {
        Ok(CDS_NO_DISC | CDS_TRAY_OPEN) => return Err("[PS3_NO_MEDIA] 光驱内无盘".into()),
        Ok(CDS_DRIVE_NOT_READY) => return Err("[PS3_DRIVE_NOT_READY] 光驱未就绪".into()),
        Err(error) if !linux_hw::is_unsupported_ioctl(&error) => {
            return Err(drive_error("查询光驱状态", error));
        }
        _ => {}
    }
    let handle = linux_hw::open_sr_nonblock(device, false)
        .map_err(|error| drive_error("只读打开光驱", error))?;
    let mut source = unsafe { File::from_raw_fd(handle.into_raw_fd()) };
    let size_bytes = source
        .seek(SeekFrom::End(0))
        .map_err(|error| drive_error("获取光盘容量", error))?;
    source
        .rewind()
        .map_err(|error| drive_error("定位盘头", error))?;
    Ok((source, size_bytes))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn open_drive(_drive: char) -> Result<(File, u64), String> {
    Err("[PS3_PROBE_DRIVE_UNSUPPORTED] 当前平台不支持光驱原始读取".into())
}

fn read_block(source: &mut impl Read, offset: u64, bytes: &mut [u8]) -> Result<(), String> {
    let read = source
        .read(bytes)
        .map_err(|error| drive_error(&format!("从偏移 {offset} 读盘"), error))?;
    if read != bytes.len() {
        return Err(format!(
            "[PS3_RAW_SHORT_READ] 偏移 {offset} 需要 {} 字节，实际只读到 {read} 字节",
            bytes.len()
        ));
    }
    Ok(())
}

fn read_header(
    source: &mut impl Read,
    size_bytes: u64,
    buffer: &mut ReadBuffer,
) -> Result<RawProbe, String> {
    if size_bytes == 0 {
        return Err("[PS3_NO_MEDIA] 光盘容量为零".into());
    }
    if size_bytes < ISO_PROBE_BYTES as u64 || !size_bytes.is_multiple_of(u64::from(PS3_SECTOR_SIZE))
    {
        return Err(format!(
            "[PS3_RAW_INVALID_SIZE] 无效光盘容量：{size_bytes} 字节"
        ));
    }
    let prefix = &mut buffer.0[..ISO_PROBE_BYTES];
    read_block(source, 0, prefix)?;
    let header = parse_disc_header(prefix)
        .map_err(|error| format!("[PS3_PROBE_NOT_PS3] {}", error.message()))?;
    Ok(RawProbe {
        title_id: header.title_id,
        size_bytes,
    })
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("[PS3_RAW_CANCELLED] 已取消原始 ISO 抓取".into());
    }
    Ok(())
}

fn check_output(output: &Path) -> Result<(), String> {
    if output.file_name().is_none() {
        return Err("[PS3_RAW_INVALID_OUTPUT] 需要输出文件名".into());
    }
    match fs::symlink_metadata(output) {
        Ok(_) => Err("[PS3_RAW_OUTPUT_EXISTS] 输出已存在，拒绝覆盖".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("[PS3_RAW_OUTPUT_IO] 检查输出失败：{error}")),
    }
}

struct PartFile(PathBuf);

impl Drop for PartFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl PartFile {
    fn create(output: &Path) -> Result<(Self, File), String> {
        let path = part_path_for(output);
        let file = File::create_new(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                "[PS3_RAW_OUTPUT_EXISTS] 临时文件已存在，拒绝覆盖".to_string()
            } else {
                format!("[PS3_RAW_OUTPUT_IO] 创建临时文件失败：{error}")
            }
        })?;
        Ok((Self(path), file))
    }

    fn publish(self, output: &Path) -> Result<(), String> {
        fs::hard_link(&self.0, output).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                "[PS3_RAW_OUTPUT_EXISTS] 输出已存在，拒绝覆盖".to_string()
            } else {
                format!("[PS3_RAW_OUTPUT_IO] 无覆盖发布 ISO 失败：{error}")
            }
        })
    }
}

fn dump_stream(
    source: &mut impl Read,
    size_bytes: u64,
    output: &Path,
    expected_title_id: Option<&str>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<RawReport, String> {
    check_cancel(cancel)?;
    let mut buffer = ReadBuffer([0; CHUNK_BYTES]);
    let probe = read_header(source, size_bytes, &mut buffer)?;
    if let Some(expected) = expected_title_id {
        let expected = normalize_title_id(expected)
            .ok_or_else(|| "[PS3_RAW_INVALID_TITLE_ID] 预期 TITLE_ID 格式无效".to_string())?;
        if probe.title_id.as_ref() != Some(&expected) {
            return Err("[PS3_RAW_TITLE_MISMATCH] 当前盘头与预期 TITLE_ID 不符".into());
        }
    }
    check_cancel(cancel)?;
    let (part, mut destination) = PartFile::create(output)?;
    let mut hasher = Sha256::new();
    let mut copied = 0u64;
    progress(0, size_bytes);
    while copied < size_bytes {
        check_cancel(cancel)?;
        let length = if copied == 0 {
            ISO_PROBE_BYTES
        } else {
            let length = (size_bytes - copied).min(CHUNK_BYTES as u64) as usize;
            read_block(source, copied, &mut buffer.0[..length])?;
            check_cancel(cancel)?;
            length
        };
        let bytes = &buffer.0[..length];
        destination
            .write_all(bytes)
            .map_err(|error| format!("[PS3_RAW_OUTPUT_IO] 写入偏移 {copied} 失败：{error}"))?;
        hasher.update(bytes);
        copied += length as u64;
        progress(copied, size_bytes);
    }
    check_cancel(cancel)?;
    destination
        .sync_all()
        .map_err(|error| format!("[PS3_RAW_OUTPUT_IO] 同步 ISO 失败：{error}"))?;
    drop(destination);
    check_cancel(cancel)?;
    part.publish(output)?;
    let mut sha256 = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write;
        write!(&mut sha256, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(RawReport {
        title_id: probe.title_id,
        size_bytes: copied,
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::test_support::TempDir;

    fn disc() -> Vec<u8> {
        let mut image = vec![0; 35 * 2048];
        image[0x800..0x80c].copy_from_slice(b"PlayStation3");
        image[0x810..0x81a].copy_from_slice(b"BCES-01584");
        image[0] = 0xa1;
        image[4096] = 0xb1;
        image[69631] = 0xc1;
        image[71679] = 0xd1;
        image
    }

    #[test]
    fn copies_header_body_and_tail_once_and_hashes_every_byte() {
        let temp = TempDir::new("ps3-raw-copy");
        let output = temp.path().join("game.iso");
        let image = disc();
        let mut source = image.as_slice();
        let mut events = Vec::new();
        let report = dump_stream(
            &mut source,
            image.len() as u64,
            &output,
            Some("BCES01584"),
            &AtomicBool::new(false),
            &mut |copied, total| {
                assert!(!output.exists());
                assert_eq!(total, image.len() as u64);
                events.push(copied);
            },
        )
        .unwrap();
        assert!(source.is_empty());
        assert_eq!(events, [0, 4096, 69632, 71680]);
        assert_eq!(report.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(report.size_bytes, image.len() as u64);
        assert_eq!(
            report.sha256,
            "b3fff3b00efa3bfd2ab6e57cad7334d474c8b9edc26d9a6af95ec68b13e755dd"
        );
        assert_eq!(fs::read(&output).unwrap(), image);
        assert!(!part_path_for(&output).exists());
    }

    #[test]
    fn rejects_bad_magic_empty_unaligned_and_short_headers() {
        let mut buffer = ReadBuffer([0; CHUNK_BYTES]);
        let mut source = &[0u8; ISO_PROBE_BYTES][..];
        for (size, code) in [
            (0, "[PS3_NO_MEDIA]"),
            (2048, "[PS3_RAW_INVALID_SIZE]"),
            (4097, "[PS3_RAW_INVALID_SIZE]"),
            (4096, "[PS3_PROBE_NOT_PS3]"),
            (4096, "[PS3_RAW_SHORT_READ]"),
        ] {
            let error = read_header(&mut source, size, &mut buffer).unwrap_err();
            assert!(error.starts_with(code), "{error}");
        }
    }

    #[test]
    fn rejects_mismatched_or_missing_title_before_creating_output() {
        let temp = TempDir::new("ps3-raw-title");
        let output = temp.path().join("game.iso");
        let mut image = disc();
        for expected in ["BLUS-12345", "BCES-01584"] {
            let error = dump_stream(
                &mut image.as_slice(),
                image.len() as u64,
                &output,
                Some(expected),
                &AtomicBool::new(false),
                &mut |_, _| panic!("unexpected copy"),
            )
            .unwrap_err();
            assert!(error.starts_with("[PS3_RAW_TITLE_MISMATCH]"), "{error}");
            assert!(!part_path_for(&output).exists());
            assert!(!output.exists());
            image[0x810..0x81a].fill(0);
        }
    }

    #[test]
    fn refuses_partial_transfer_even_when_more_sectors_are_available() {
        struct PartialReader<'image>(&'image [u8]);

        impl Read for PartialReader<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                assert_eq!(bytes.len() % 2048, 0);
                assert_eq!(bytes.as_ptr() as usize % 2048, 0);
                let length = bytes.len().min(2048);
                self.0.read(&mut bytes[..length])
            }
        }

        let image = disc();
        let mut source = PartialReader(&image);
        let mut buffer = ReadBuffer([0; CHUNK_BYTES]);
        let error = read_header(&mut source, image.len() as u64, &mut buffer).unwrap_err();
        assert!(error.starts_with("[PS3_RAW_SHORT_READ]"), "{error}");
        assert_eq!(source.0.len(), image.len() - 2048);
    }

    #[test]
    fn never_pads_a_short_read_or_leaves_partial_output() {
        let temp = TempDir::new("ps3-raw-short");
        let output = temp.path().join("game.iso");
        let image = disc();
        for available in [4096, 6144, image.len() - 1] {
            let error = dump_stream(
                &mut &image[..available],
                image.len() as u64,
                &output,
                None,
                &AtomicBool::new(false),
                &mut |_, _| {},
            )
            .unwrap_err();
            assert!(error.starts_with("[PS3_RAW_SHORT_READ]"), "{error}");
            assert!(!part_path_for(&output).exists());
            assert!(!output.exists());
        }
    }

    #[test]
    fn cancellation_even_at_last_progress_prevents_publication() {
        let temp = TempDir::new("ps3-raw-cancel");
        let output = temp.path().join("game.iso");
        let image = disc();
        for stop in [0, 4096, image.len() as u64] {
            let cancel = AtomicBool::new(false);
            let error = dump_stream(
                &mut image.as_slice(),
                image.len() as u64,
                &output,
                None,
                &cancel,
                &mut |copied, _| cancel.store(copied >= stop, Ordering::Release),
            )
            .unwrap_err();
            assert!(error.starts_with("[PS3_RAW_CANCELLED]"), "{error}");
            assert!(!part_path_for(&output).exists());
            assert!(!output.exists());
        }
    }

    #[test]
    fn preserves_racing_output_and_foreign_part() {
        let temp = TempDir::new("ps3-raw-race");
        let output = temp.path().join("game.iso");
        let image = disc();
        let part = part_path_for(&output);
        let error = dump_stream(
            &mut image.as_slice(),
            image.len() as u64,
            &output,
            None,
            &AtomicBool::new(false),
            &mut |copied, total| {
                if copied == total {
                    fs::write(&output, b"other output").unwrap();
                }
            },
        )
        .unwrap_err();
        assert!(error.starts_with("[PS3_RAW_OUTPUT_EXISTS]"), "{error}");
        assert_eq!(fs::read(&output).unwrap(), b"other output");
        assert!(!part.exists());
        fs::write(&part, b"other part").unwrap();
        assert!(PartFile::create(&output).is_err());
        assert_eq!(fs::read(&part).unwrap(), b"other part");
    }
}
