//! 应用侧（**无需提权 helper**）的只读盘片元数据：`AACS/MKB_RO.inf` 解析 + UDF 卷信息。
//!
//! # 为什么放在应用侧
//!
//! 这两类数据都通过 **挂载后的文件系统** 读取，不需要 SPTI/管理员权限：
//!
//! - `<盘>:\\AACS\\MKB_RO.inf` 前 16 字节（真机 F: 文件 5,242,880B）；MKB version 在
//!   `bytes[8..12]` 大端 u32（真机 = 77）。只读文件前 16 字节（1 次 read，不解析 5MB）。
//! - UDF 卷：Windows UDF 驱动把 UDF PVD 的 Volume Creation Timestamp 暴露为卷根目录
//!   `CreationTime`（真机 `2024-09-05 12:21:00.126 +08:00`，与 MakeMKV GUI 一致）；
//!   UDF 卷空间总字节用 `GetDiskFreeSpaceExW`（真机 84,951,105,536B）。
//!
//! **注意**：`GetDiskFreeSpaceExW` 的 84,951,105,536B 是 UDF 可见卷空间，**不是** GUI
//! 的 93.21 GB（= READ CAPACITY 原始容量 100,094,050,304B / 2^30 截断）；两者在 DTO
//! 里是不同字段、不同来源，绝不互相冒充。
//!
//! # UDF PVD 直读的结论（真机实验）
//!
//! 尝试过 SPTI `READ(10)` 读 LBA 256（UDF PVD 常见位置）：设备返回 status=0 但数据全 0
//! （win32=1117），AACS 盘在未做 AACS 认证时不可靠地暴露原始扇区。因此本模块**不**解析
//! UDF PVD，而是使用 Windows UDF 驱动已解析出的卷创建时间 + 卷空间大小，并在 DTO 的
//! `method` 字段注明方法与来源。
//!
//! # 安全
//!
//! 只读文件（`File::open` + 16 字节 read）与只读 Win32 查询；不写盘、不访问设备句柄。

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// MKB 版本在 `MKB_RO.inf` 里的偏移（Type-and-Version Record：type 2B + length 2B +
/// reserved 4B + MKB version 4B BE）。
pub const MKB_VERSION_OFFSET: usize = 8;
/// 读取的 MKB 头长度（够覆盖 version + 下一个记录类型；不读整个 5MB 文件）。
pub const MKB_HEADER_LENGTH: usize = 16;
/// `Content000.cer` 前 68 字节（MakeMKV 属性 0x05102203 同源）。
pub const CONTENT_CERT_HEADER_LENGTH: usize = 68;

/// `MKB_RO.inf` 解析结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MkbInfo {
    /// 来源标签（固定 `MKB`）。
    pub source: String,
    /// 文件绝对路径（UI 展示/复制）。
    pub path: String,
    /// 文件大小（字节）。
    pub file_size: u64,
    /// MKB 版本（`bytes[8..12]` BE u32；真机 77）。
    pub version: u32,
    /// `bytes[5]` 原始值（真机 0x14）。
    pub protection_version_byte: u8,
    /// AACS 保护版本（`bytes[5]==0x14` → `AACS2.0`；其它值未校准 → None）。
    pub aacs_protection_version: Option<String>,
    /// 前 16 字节 HEX（证据）。
    pub header_hex: String,
    /// `AACS/Content000.cer` 前 68 字节（存在时；不可得为 None）。
    pub content_cert: Option<ContentCertInfo>,
}

impl MkbInfo {
    /// MakeMKV GUI「保护措施」同款串（如 `AACS2.0/C v77`）。
    ///
    /// 由 MKB 头（AACS 版本 + MKB version）与 Content Certificate（category）组合；
    /// 缺任一部分返回 None（UI 显示 Unknown），不猜测。
    pub fn protection_string(&self) -> Option<String> {
        let version = self.aacs_protection_version.as_deref()?;
        let category = self
            .content_cert
            .as_ref()
            .and_then(|cert| cert.category_label.as_deref())?;
        Some(format!("{version}/{category} v{}", self.version))
    }
}

/// `AACS/Content000.cer` 前 68 字节（AACS Content Certificate；只读）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentCertInfo {
    /// 来源标签（固定 `AACS`）。
    pub source: String,
    /// 文件路径。
    pub path: String,
    /// 前 68 字节 HEX（属性 `0x05102203` 同源；真机 `10 80 00 05 fc 5f 03 …`）。
    pub header_hex: String,
    /// 光盘「总线加密标识符」= `Data[1]`（真机 0x80；GUI 在 `Data[1]&0x80` 时打印）。
    pub bus_encryption_flags: u8,
    /// `(Data[1]>>5)&3`：Category（真机 0）。
    pub category: u8,
    /// Category 标签（0 → `C`；其它未校准 → None）。
    pub category_label: Option<String>,
}

impl ContentCertInfo {
    /// 从 `Content000.cer` 前 68 字节解析（纯函数；不足 2 字节返回 None）。
    pub fn parse(bytes: &[u8], path: &Path) -> Option<Self> {
        if bytes.len() < 2 {
            return None;
        }
        let bus_encryption_flags = bytes[1];
        let category = (bytes[1] >> 5) & 0x03;
        Some(Self {
            source: "AACS".to_string(),
            path: path.display().to_string(),
            header_hex: hex_upper(bytes),
            bus_encryption_flags,
            category,
            category_label: (category == 0).then(|| "C".to_string()),
        })
    }
}

/// MKB 读取结果（文件缺失/不可读都如实返回，不当作成功）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MkbReadOutcome {
    /// 文件存在且解析成功。
    Present(MkbInfo),
    /// 常规路径与 `DUPLICATE` 备路径都不存在（非 AACS 盘/未插入盘）。
    Missing {
        /// 已尝试的路径。
        path: String,
        /// 可读原因。
        reason: String,
    },
    /// 文件存在但无法解析（短文件/读失败）。
    Unreadable {
        /// 文件路径。
        path: String,
        /// 可读原因。
        reason: String,
    },
}

/// `<盘>:\\AACS\\MKB_RO.inf` 路径。
pub fn mkb_ro_path(drive: char) -> Option<PathBuf> {
    let letter = drive.to_ascii_uppercase();
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    Some(PathBuf::from(format!("{letter}:\\AACS\\MKB_RO.inf")))
}

/// 读取指定盘符的 MKB 头并解析版本（**只读**；不需要管理员）。
pub fn read_mkb_info(drive: char) -> MkbReadOutcome {
    let Some(primary) = mkb_ro_path(drive) else {
        return MkbReadOutcome::Missing {
            path: String::new(),
            reason: "非法盘符".to_string(),
        };
    };
    let mut outcome = read_mkb_file(&primary);
    if matches!(outcome, MkbReadOutcome::Missing { .. }) {
        // libaacs 同款回退：AACS\DUPLICATE\MKB_RO.inf。
        let duplicate = primary
            .parent()
            .map(|parent| parent.join("DUPLICATE").join("MKB_RO.inf"));
        if let Some(duplicate) = duplicate {
            let fallback = read_mkb_file(&duplicate);
            if !matches!(fallback, MkbReadOutcome::Missing { .. }) {
                outcome = fallback;
            }
        }
    }
    outcome
}

fn read_mkb_file(path: &Path) -> MkbReadOutcome {
    let display = path.display().to_string();
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return if error.kind() == std::io::ErrorKind::NotFound {
                MkbReadOutcome::Missing {
                    path: display,
                    reason: "MKB_RO.inf 不存在（非 AACS 光盘/未插入光盘）".to_string(),
                }
            } else {
                MkbReadOutcome::Unreadable {
                    path: display,
                    reason: format!("读取 MKB_RO.inf 元数据失败：{error}"),
                }
            };
        }
    };
    let mut header = [0u8; MKB_HEADER_LENGTH];
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return MkbReadOutcome::Unreadable {
                path: display,
                reason: format!("打开 MKB_RO.inf 失败：{error}"),
            };
        }
    };
    if let Err(error) = file.read_exact(&mut header) {
        return MkbReadOutcome::Unreadable {
            path: display,
            reason: format!("MKB_RO.inf 短于 {MKB_HEADER_LENGTH} 字节：{error}"),
        };
    }
    match parse_mkb_header(&header) {
        Ok(version) => MkbReadOutcome::Present(MkbInfo {
            source: "MKB".to_string(),
            path: display.clone(),
            file_size: metadata.len(),
            version,
            protection_version_byte: header.get(5).copied().unwrap_or(0),
            aacs_protection_version: parse_aacs_protection_version(&header),
            header_hex: hex_upper(&header),
            content_cert: read_content_cert_for_mkb(path),
        }),
        Err(reason) => MkbReadOutcome::Unreadable {
            path: display,
            reason,
        },
    }
}

/// 读取同一 `AACS/` 目录下的 `Content000.cer`（回退 `Content001.cer`）前 68 字节。
///
/// 只读；文件不存在/读失败返回 None（UI 显示 category/总线加密标识符 Unknown）。
fn read_content_cert_for_mkb(mkb_path: &Path) -> Option<ContentCertInfo> {
    let aacs_dir = mkb_path.parent()?;
    for name in ["Content000.cer", "Content001.cer"] {
        let path = aacs_dir.join(name);
        let mut header = [0u8; CONTENT_CERT_HEADER_LENGTH];
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        if file.read_exact(&mut header).is_ok() {
            return ContentCertInfo::parse(&header, &path);
        }
    }
    None
}

/// 解析 `MKB_RO.inf` 前 16 字节（纯函数）：返回 `bytes[8..12]` BE u32 版本。
///
/// 真机 F: 前 16B = `10 00 00 0C 48 14 10 03 00 00 00 4D 21 00 02 6C` → 77。
/// 长度不足返回中文原因（不 panic）。
pub fn parse_mkb_header(header: &[u8]) -> Result<u32, String> {
    if header.len() < MKB_VERSION_OFFSET + 4 {
        return Err(format!(
            "MKB_RO.inf 头至少需要 {} 字节，实际 {} 字节",
            MKB_VERSION_OFFSET + 4,
            header.len()
        ));
    }
    Ok(u32::from_be_bytes([
        header[MKB_VERSION_OFFSET],
        header[MKB_VERSION_OFFSET + 1],
        header[MKB_VERSION_OFFSET + 2],
        header[MKB_VERSION_OFFSET + 3],
    ]))
}

/// 解析 AACS 保护版本：真机 `bytes[5]=0x14` → `AACS2.0`（逆向报告 §4.4）。
///
/// 其它值没有真机校准证据 → None（不猜 1.0/1.x）。
pub fn parse_aacs_protection_version(header: &[u8]) -> Option<String> {
    match header.get(5).copied()? {
        0x14 => Some("AACS2.0".to_string()),
        _ => None,
    }
}

/// UDF 卷信息（应用侧只读查询）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UdfVolumeInfo {
    /// 来源标签（固定 `UDF`）。
    pub source: String,
    /// 盘符（`F`）。
    pub drive: String,
    /// 卷标（不可得为 None）。
    pub label: Option<String>,
    /// 文件系统名（真机 `UDF`）。
    pub file_system: Option<String>,
    /// UDF 卷创建时间（ISO-8601 UTC；来源 = 卷根目录 CreationTime）。
    pub creation_time: Option<String>,
    /// UDF 可见卷空间总字节（`GetDiskFreeSpaceExW`；真机 84,951,105,536）。
    pub total_bytes: Option<u64>,
    /// 数据来源/方法的可读说明（UI 直接展示，避免被误认为 SCSI 原始容量）。
    pub method: String,
}

/// 查询盘符对应的 UDF 卷（根目录 + Windows UDF 驱动；**只读**）。
///
/// 失败时返回中文原因（如盘符不存在/未插入）；调用方以 `volumeError` 展示。
pub fn probe_udf_volume(drive: char) -> Result<UdfVolumeInfo, String> {
    let letter = drive.to_ascii_uppercase();
    if !letter.is_ascii_alphabetic() {
        return Err("非法盘符".to_string());
    }
    // 卷信息查询根路径必须以反斜杠结尾（"G:\\"）；设备路径 `\\.\G:` 只用于 CreateFileW/SPTI。
    let root =
        crate::disc::drives::volume_root(letter).ok_or_else(|| format!("非法盘符: {letter:?}"))?;
    let metadata = std::fs::metadata(&root)
        .map_err(|error| format!("读取卷 {root} 失败（未插入光盘/盘符不存在）：{error}"))?;
    let creation_time = metadata.created().ok().and_then(format_system_time_utc);
    let volumes = windows_volume_facts(&root);
    Ok(UdfVolumeInfo {
        source: "UDF".to_string(),
        drive: letter.to_string(),
        label: volumes.label,
        file_system: volumes.file_system,
        creation_time,
        total_bytes: volumes.total_bytes,
        method:
            "UDF 卷：根目录 CreationTime（Windows UDF 驱动）+ GetDiskFreeSpaceExW 卷空间；\
             容量字段另由 SCSI READ CAPACITY(10) 提供"
                .to_string(),
    })
}

/// Windows 卷事实（失败项为 None；不因 GetVolumeInformation 失败而整体失败）。
struct VolumeFacts {
    label: Option<String>,
    file_system: Option<String>,
    total_bytes: Option<u64>,
}

/// 跨平台桩：非 Windows 下直接返回空事实（本项目仅发布 Windows）。
#[cfg(not(windows))]
fn windows_volume_facts(_root: &str) -> VolumeFacts {
    VolumeFacts {
        label: None,
        file_system: None,
        total_bytes: None,
    }
}

/// Windows：`GetDiskFreeSpaceExW` + `GetVolumeInformationW`（只读）。
#[cfg(windows)]
fn windows_volume_facts(root: &str) -> VolumeFacts {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available: *mut u64,
            total_bytes: *mut u64,
            total_free_bytes: *mut u64,
        ) -> i32;
        fn GetVolumeInformationW(
            root_path_name: *const u16,
            volume_name_buffer: *mut u16,
            volume_name_size: u32,
            volume_serial_number: *mut u32,
            maximum_component_length: *mut u32,
            file_system_flags: *mut u32,
            file_system_name_buffer: *mut u16,
            file_system_name_size: u32,
        ) -> i32;
    }

    let wide: Vec<u16> = OsStr::new(root)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut total_bytes = 0u64;
    let mut free_available = 0u64;
    let mut free_total = 0u64;
    // SAFETY: 指针均指向本地有效缓冲；root 为以 NUL 结尾的 UTF-16 字符串。
    let free_ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total_bytes,
            &mut free_total,
        )
    } != 0;

    let mut label_buffer = [0u16; 256];
    let mut fs_buffer = [0u16; 64];
    let mut serial = 0u32;
    let mut max_component = 0u32;
    let mut flags = 0u32;
    // SAFETY: 同上；缓冲长度与传入 size 一致。
    let volume_ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            label_buffer.as_mut_ptr(),
            label_buffer.len() as u32,
            &mut serial,
            &mut max_component,
            &mut flags,
            fs_buffer.as_mut_ptr(),
            fs_buffer.len() as u32,
        )
    } != 0;

    let label = volume_ok
        .then(|| utf16_until_nul(&label_buffer))
        .filter(|value| !value.is_empty());
    let file_system = volume_ok
        .then(|| utf16_until_nul(&fs_buffer))
        .filter(|value| !value.is_empty());
    VolumeFacts {
        label,
        file_system,
        total_bytes: free_ok.then_some(total_bytes),
    }
}

/// UTF-16（NUL 结尾）→ String（非法代理用替换符）。
#[cfg(windows)]
fn utf16_until_nul(buffer: &[u16]) -> String {
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..length]).trim().to_string()
}

/// `SystemTime` → ISO-8601 UTC（毫秒精度）；早于 UNIX_EPOCH 或超出范围返回 None。
pub fn format_system_time_utc(time: SystemTime) -> Option<String> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    let millis = i64::try_from(duration.as_millis()).ok()?;
    Some(format_unix_millis_utc(millis))
}

/// Unix 毫秒 → `YYYY-MM-DDTHH:MM:SS.mmmZ`（纯函数，支持负值）。
pub fn format_unix_millis_utc(millis: i64) -> String {
    let total_seconds = millis.div_euclid(1000);
    let millis_part = millis.rem_euclid(1000);
    let days = total_seconds.div_euclid(86_400);
    let seconds_of_day = total_seconds.rem_euclid(86_400);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis_part:03}Z"
    )
}

/// 天数（1970-01-01 = 0）→ (year, month, day)。Howard Hinnant 的 civil_from_days 算法。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year =
        day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

/// 大写无分隔十六进制。
pub fn hex_upper(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // 写入 String 不会失败。
        let _ = write!(output, "{byte:02X}");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn fixture(name: &str) -> Vec<u8> {
        let text = match name {
            "mkb" => include_str!("testdata/r132_mkb_ro_header.hex"),
            _ => panic!("unknown fixture {name}"),
        };
        text.split_whitespace()
            .map(|token| u8::from_str_radix(token, 16).expect("fixture 十六进制"))
            .collect()
    }

    #[test]
    fn real_mkb_header_is_version_77_and_aacs2() {
        assert_eq!(parse_mkb_header(&fixture("mkb")), Ok(77));
        assert_eq!(
            parse_aacs_protection_version(&fixture("mkb")).as_deref(),
            Some("AACS2.0")
        );
        assert_eq!(
            parse_aacs_protection_version(&[0x10, 0, 0, 0x0C, 0x48, 0x10]),
            None
        );
    }

    #[test]
    fn content_cert_category_and_bus_encryption_parse() {
        // 真机 AACS/Content000.cer 前 68B 开头 `10 80 00 05 fc 5f 03 …`：
        // Data[1]=0x80 → category=(0x80>>5)&3=0 → /C；总线加密标识符=0x80。
        let mut header = [0u8; CONTENT_CERT_HEADER_LENGTH];
        header[0] = 0x10;
        header[1] = 0x80;
        header[2] = 0x00;
        header[3] = 0x05;
        header[4] = 0xFC;
        header[5] = 0x5F;
        header[6] = 0x03;
        let path = Path::new("F:\\AACS\\Content000.cer");
        let cert = ContentCertInfo::parse(&header, path).expect("Content cert");
        assert_eq!(cert.bus_encryption_flags, 0x80);
        assert_eq!(cert.category, 0);
        assert_eq!(cert.category_label.as_deref(), Some("C"));
        assert_eq!(cert.header_hex.len(), CONTENT_CERT_HEADER_LENGTH * 2);
        assert!(ContentCertInfo::parse(&[0x10], path).is_none());
    }

    #[test]
    fn mkb_protection_string_matches_gui_aacs2_c_v77() {
        let mkb = MkbInfo {
            source: "MKB".to_string(),
            path: "F:\\AACS\\MKB_RO.inf".to_string(),
            file_size: 5_242_880,
            version: 77,
            protection_version_byte: 0x14,
            aacs_protection_version: Some("AACS2.0".to_string()),
            header_hex: hex_upper(&fixture("mkb")),
            content_cert: Some(ContentCertInfo {
                source: "AACS".to_string(),
                path: "F:\\AACS\\Content000.cer".to_string(),
                header_hex: String::new(),
                bus_encryption_flags: 0x80,
                category: 0,
                category_label: Some("C".to_string()),
            }),
        };
        assert_eq!(mkb.protection_string().as_deref(), Some("AACS2.0/C v77"));
    }

    #[test]
    fn short_mkb_header_is_rejected_with_reason() {
        let error = parse_mkb_header(&fixture("mkb")[..8]).expect_err("短头必须拒绝");
        assert!(error.contains("至少需要 12 字节"), "{error}");
        assert!(parse_mkb_header(&[]).is_err());
    }

    #[test]
    fn unix_millis_format_matches_real_volume_creation_time() {
        // 真机 F: 根目录 CreationTime = 2024-09-05 12:21:00.126 +08:00
        // = 2024-09-05T04:21:00.126Z = 1725500460126 ms。
        assert_eq!(
            format_unix_millis_utc(1_725_510_060_126),
            "2024-09-05T04:21:00.126Z"
        );
        assert_eq!(format_unix_millis_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_unix_millis_utc(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(
            format_system_time_utc(UNIX_EPOCH + Duration::from_millis(1_725_510_060_126))
                .as_deref(),
            Some("2024-09-05T04:21:00.126Z")
        );
    }

    #[test]
    fn mkb_info_reads_temp_aacs_file_without_device_access() {
        let unique = format!(
            "blushift-r132-mkb-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(root.join("AACS")).expect("创建临时 AACS 目录");
        let path = root.join("AACS").join("MKB_RO.inf");
        let mut content = fixture("mkb");
        content.resize(1024, 0);
        std::fs::write(&path, &content).expect("写临时 MKB");
        // 复用路径解析逻辑：临时目录下没有盘符，直接验证 mkb_ro_path + read_mkb_file 的
        // 组合行为（真实调用由 `read_mkb_info` 在盘符上完成）。
        assert_eq!(
            mkb_ro_path('F').expect("路径"),
            PathBuf::from("F:\\AACS\\MKB_RO.inf")
        );
        let outcome = read_mkb_file(&path);
        let MkbReadOutcome::Present(info) = outcome else {
            panic!("应解析成功：{outcome:?}");
        };
        assert_eq!(info.version, 77);
        assert_eq!(info.source, "MKB");
        assert_eq!(info.file_size, 1024);
        assert_eq!(info.header_hex, hex_upper(&fixture("mkb")));
        assert_eq!(info.protection_version_byte, 0x14);
        assert_eq!(info.aacs_protection_version.as_deref(), Some("AACS2.0"));
        // 临时目录没有 Content000.cer → 不能伪造 category/保护串。
        assert!(info.content_cert.is_none());
        assert_eq!(info.protection_string(), None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn mkb_read_attaches_content_cert_when_present() {
        let unique = format!(
            "blushift-r132-aacs-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(root.join("AACS")).expect("创建 AACS 目录");
        let mut mkb = fixture("mkb");
        mkb.resize(1024, 0);
        std::fs::write(root.join("AACS").join("MKB_RO.inf"), &mkb).expect("写 MKB");
        let mut cert = [0u8; CONTENT_CERT_HEADER_LENGTH];
        cert[0] = 0x10;
        cert[1] = 0x80;
        std::fs::write(root.join("AACS").join("Content000.cer"), cert).expect("写 CC");
        let outcome = read_mkb_file(&root.join("AACS").join("MKB_RO.inf"));
        let MkbReadOutcome::Present(info) = outcome else {
            panic!("应解析成功");
        };
        let cert = info.content_cert.as_ref().expect("Content cert");
        assert_eq!(cert.bus_encryption_flags, 0x80);
        assert_eq!(info.protection_string().as_deref(), Some("AACS2.0/C v77"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_mkb_reports_missing_not_fake_version() {
        let outcome = read_mkb_file(Path::new("Z:\\definitely\\missing\\MKB_RO.inf"));
        assert!(matches!(outcome, MkbReadOutcome::Missing { .. }));
    }

    #[test]
    fn mkb_path_validation_rejects_non_letters() {
        assert!(mkb_ro_path('1').is_none());
        assert!(mkb_ro_path('F').is_some());
    }
}
