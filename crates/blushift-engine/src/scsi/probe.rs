//! 光驱能力探测（**只读组合**）：INQUIRY → VPD 0x80 →（仅 Pioneer）F1 身份页 + F4 设置页。
//!
//! 用途：在用户插入光盘前（托盘空也可）识别光驱身份、型号、固件与当前 PureRead/Quiet 状态，
//! 供提权 helper / UI 诊断页调用。**本模块只发读命令，绝不写 NV/固件**；写入口在
//! [`super::pioneer::nv_write_pure_read_mode`] / [`super::pioneer::set_quiet_profile`]
//! （已收窄为身份门禁 + readback-first + 写后强校验，见 pioneer 模块文档）。
//!
//! # 身份校验（review Blocking 1）
//!
//! - 先 INQUIRY，`is_optical()` 为假 → [`SptiError::NotOpticalDrive`]（**不发任何厂商命令**）；
//! - 仅当 `is_pioneer()` 时才读 F1/F4（Pioneer 厂商 READ BUFFER 页），
//!   因此 [`DriveScsiInfo::capability`] / [`DriveScsiInfo::settings`] 是 `Option`：
//!   非 Pioneer 光驱 → `None`，不再对 LG/ASUS 等光驱发 `0xF1/0xF4` 导致探测整体失败；
//! - VPD Page `0x80`（标准序列号）是 read-only 标准命令，所有光驱都可用 best-effort 读取。
//!
//! # INQUIRY 序列号语义
//!
//! INQUIRY `[36..]` 是**厂商自定义区**（[`InquiryData::vendor_specific`]），BDR-211M 返回
//! `" 20/08/03"` 是固件日期，**不是序列号**。序列号来源优先级：
//! [`DriveScsiInfo::serial`] = VPD 0x80 → F1 `CapabilityPage::serial`。
//!
//! # 真实设备调用约束
//!
//! - 主程序 asInvoker 直接调用 [`probe_drive`] 通常得到 [`SptiError::AccessDenied`]
//!   （SPTI 需要管理员），因此生产路径必须走提权 `blushift-drive-helper.exe`；
//! - 单元测试**不打开真实设备**（只测纯函数与脚本化 mock）；
//! - `#[ignore]` 的 [`tests::real_drive_readonly_probe`] 仅在环境变量
//!   `BLUSHIFT_SCSI_TEST_DRIVE` 存在时才打开设备，且只读，供手动验证：
//!
//! ```powershell
//! $env:BLUSHIFT_SCSI_TEST_DRIVE = "F"
//! cd app/src-tauri
//! cargo test --lib real_drive_readonly_probe -- --ignored --nocapture
//! ```

use super::PureReadMode;
use super::pioneer::{self, CapabilityPage, InquiryData, PureReadSettings};
use super::spti::{SptiDevice, SptiError, SptiTransport};

/// 盘符/槽位 → SCSI 直通设备路径。
///
/// - Windows：`F` / `f` → `\\.\F:`（只接受 ASCII 字母，避免把非法字符拼进
///   `CreateFileW`；其它字符返回 `None`）；
/// - Linux：`'0'..='9'` / `'a'..='z'` → `/dev/srN`；大写 `'A'..='Z'` 是 Windows
///   盘符，返回 `\\.\X:`（**绝不**折叠成小写槽位：`'F'` ≠ `sr15`）。
pub fn drive_letter_to_device_path(letter: char) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Some(path) = crate::linux_hw::slot_device_path(letter) {
            return Some(path);
        }
        if letter.is_ascii_uppercase() {
            return Some(format!("\\\\.\\{letter}:"));
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let upper = letter.to_ascii_uppercase();
        if !upper.is_ascii_alphabetic() {
            return None;
        }
        // 设备路径：`\\.\F:`（反斜杠反斜杠点反斜杠盘符冒号）。
        Some(format!("\\\\.\\{upper}:"))
    }
}

/// 解析环境变量/用户输入中的盘符/槽位（严格形式）。
///
/// - Windows：`F`、`f`、`F:`、`\\.\F:`；`\\.\` 前缀形式**必须带冒号**
///   （`\\.\F` 是非法设备路径，不能静默接受）；其它任何多余字符
///   （`F::`、`Z:\`、`1:` 等）都返回 `None`；
/// - Linux：`/dev/sr0`、`sr0`、`SR0`、`dev:/dev/sr0`，或单个槽位字符
///   `'0'..='9'` / `'a'..='z'`；单个大写字母 `'A'..='Z'` 视为 Windows 盘符
///   （**不**折叠成小写槽位）。路径穿越/越界槽位（如 `../sr0`、`sr36`）返回 `None`。
pub fn parse_drive_letter(spec: &str) -> Option<char> {
    #[cfg(target_os = "linux")]
    {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        // `dev:/dev/sr0` / `dev:sr0`（与 MakeMKV `dev:` source 同形）。
        let body = trimmed.strip_prefix("dev:").unwrap_or(trimmed);
        let mut characters = body.chars();
        let first = characters.next()?;
        if characters.next().is_none() {
            if let Some(slot) = crate::linux_hw::normalize_slot_char(first) {
                return Some(slot);
            }
            // 大写字母是 Windows 盘符，保持大写，绝不折叠为小写 Linux 槽位。
            return first.is_ascii_uppercase().then_some(first);
        }
        // Linux 命令行常用大写 `SR0`；`sr_index_from_name` 本身大小写敏感。
        let index = blushift_core::linux_sys::sr_index_from_name(body)
            .or_else(|| blushift_core::linux_sys::sr_index_from_name(&body.to_ascii_lowercase()))?;
        blushift_core::linux_sys::slot_char_for_sr(index)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let trimmed = spec.trim();
        let body = if let Some(rest) = trimmed.strip_prefix("\\\\.\\") {
            // 设备路径形式：`\\.\F:`——盘符后必须紧跟冒号。
            rest.strip_suffix(':')?
        } else if let Some(rest) = trimmed.strip_suffix(':') {
            rest
        } else {
            trimmed
        };
        let mut characters = body.chars();
        let letter = characters.next()?;
        if characters.next().is_some() {
            return None;
        }
        let upper = letter.to_ascii_uppercase();
        upper.is_ascii_alphabetic().then_some(upper)
    }
}

/// 打开盘符对应的 SCSI 直通设备（**真实设备调用**；需要管理员权限）。
pub fn open_drive(letter: char) -> Result<SptiDevice, SptiError> {
    let path = drive_letter_to_device_path(letter).ok_or(SptiError::InvalidDriveLetter(letter))?;
    SptiDevice::open_path(&path)
}

/// 只读探测结果（INQUIRY + 可选 VPD 0x80 + 可选 Pioneer F1/F4；均保留原始字节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveScsiInfo {
    /// 规整后的盘符（Windows 大写；Linux 槽位 `'0'..='9'` / `'a'..='z'`）。
    pub drive_letter: char,
    /// 设备路径（Windows `\\.\F:`；Linux `/dev/sr0`）。
    pub device_path: String,
    /// INQUIRY：厂商/型号/固件/厂商自定义区。
    pub inquiry: InquiryData,
    /// F1 身份页（原始 48B + 平台/固件字段）；**仅 Pioneer 光驱**读取，否则 `None`。
    pub capability: Option<CapabilityPage>,
    /// F4 设置页（原始 256B + PureRead/Quiet 字段）；**仅 Pioneer 光驱**读取，否则 `None`。
    pub settings: Option<PureReadSettings>,
    /// 标准 SCSI 序列号（VPD Page 0x80，best effort；不支持/读取失败 → `None`）。
    pub serial_number: Option<String>,
}

impl DriveScsiInfo {
    /// 是否 Pioneer 光驱（INQUIRY vendor = `PIONEER`）。
    pub fn is_pioneer(&self) -> bool {
        self.inquiry.is_pioneer()
    }

    /// 从 F4 反推当前 PureRead 模式；非 Pioneer / 未初始化 / 未知值返回 `None`。
    pub fn pure_read_mode(&self) -> Option<PureReadMode> {
        self.settings.as_ref().and_then(PureReadMode::from_settings)
    }

    /// 序列号：优先标准 VPD Page 0x80，回退到 Pioneer F1 身份页。
    ///
    /// 注意：INQUIRY 厂商自定义区（[`InquiryData::vendor_specific`]）**不是**序列号。
    pub fn serial(&self) -> Option<&str> {
        self.serial_number
            .as_deref()
            .filter(|serial| !serial.is_empty())
            .or_else(|| {
                self.capability
                    .as_ref()
                    .map(|capability| capability.serial.as_str())
                    .filter(|serial| !serial.is_empty())
            })
    }

    /// 展示名（`PIONEER BD-RW   BDR-211M 1.53`）。
    pub fn display_name(&self) -> String {
        self.inquiry.display_name()
    }

    /// 一行摘要（日志用）。非 Pioneer 时明确标注未读取厂商页（而不是伪造空值）。
    pub fn summary(&self) -> String {
        let capability = match &self.capability {
            Some(capability) => capability.summary(),
            None => "n/a（非 Pioneer，未发送厂商 READ BUFFER）".to_string(),
        };
        let settings = match &self.settings {
            Some(settings) => settings.summary(),
            None => "n/a（非 Pioneer，未发送厂商 READ BUFFER）".to_string(),
        };
        format!(
            "drive={} {} | serial={:?} | F1 {} | F4 {}",
            blushift_core::linux_sys::display_drive_slot(self.drive_letter),
            self.inquiry.display_name(),
            self.serial(),
            capability,
            settings,
        )
    }
}

/// 只读能力探测（INQUIRY → VPD 0x80 → 仅 Pioneer 读 F1/F4；**不写任何页/固件**）。
///
/// 空托盘也可调用（这些命令不依赖介质）。需要管理员权限；失败时返回强类型
/// [`SptiError`]（[`SptiError::AccessDenied`] 表示必须由提权 helper 执行）。
pub fn probe_drive(drive_letter: char) -> Result<DriveScsiInfo, SptiError> {
    let mut device = open_drive(drive_letter)?;
    probe_transport(drive_letter, &mut device)
}

/// 探测结果里的盘符归一化：Windows 大写 A-Z；Linux 槽位 `'0'..='9'` / `'a'..='z'`。
fn normalize_probe_drive_letter(letter: char) -> char {
    #[cfg(target_os = "linux")]
    {
        crate::linux_hw::normalize_slot_char(letter).unwrap_or(letter)
    }
    #[cfg(not(target_os = "linux"))]
    {
        letter.to_ascii_uppercase()
    }
}

/// [`probe_drive`] 的传输无关实现（单测用 [`super::mock::MockTransport`] 覆盖各身份分支）。
fn probe_transport(
    drive_letter: char,
    transport: &mut dyn SptiTransport,
) -> Result<DriveScsiInfo, SptiError> {
    let device_path = transport.device_path().to_string();
    let inquiry = pioneer::inquiry(transport)?;

    // Blocking 1：非光驱必须在发送任何厂商专用命令之前拒绝。
    if !inquiry.is_optical() {
        return Err(SptiError::NotOpticalDrive {
            peripheral: inquiry.peripheral,
            vendor: inquiry.vendor,
            model: inquiry.model,
        });
    }

    // VPD 0x80 是标准只读命令；best effort 读取（不支持该页的桥接芯片不应让探测失败）。
    let serial_number = pioneer::read_serial_number(transport).ok().flatten();

    // 只有 Pioneer 才发厂商 READ BUFFER 0xF1/0xF4（非 Pioneer 光驱会 BadStatus）。
    let (capability, settings) = if inquiry.is_pioneer() {
        (
            Some(pioneer::read_capability_f1(transport)?),
            Some(pioneer::read_settings_f4(transport)?),
        )
    } else {
        (None, None)
    };

    Ok(DriveScsiInfo {
        drive_letter: normalize_probe_drive_letter(drive_letter),
        device_path,
        inquiry,
        capability,
        settings,
        serial_number,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::pioneer::RawMode;
    use crate::scsi::{SpeedProfile, mock::MockTransport, mock::Scripted};

    // ------------------------------------------------------------------
    // 夹具（与 pioneer 单测一致的离线字节，不打开设备）
    // ------------------------------------------------------------------

    fn inquiry_211m_standard() -> Vec<u8> {
        let mut response = vec![0u8; pioneer::MIN_INQUIRY_LENGTH];
        response[0] = 0x05;
        response[1] = 0x80;
        response[2] = 0x06;
        response[3] = 0x02;
        response[4] = (pioneer::MIN_INQUIRY_LENGTH - 5) as u8;
        response[8..16].copy_from_slice(b"PIONEER ");
        response[16..32].copy_from_slice(b"BD-RW   BDR-211M");
        response[32..36].copy_from_slice(b"1.53");
        response
    }

    /// 254B 真机 INQUIRY（厂商区 = 固件日期 `" 20/08/03"`）。
    fn inquiry_211m_full() -> Vec<u8> {
        let mut response = vec![0u8; pioneer::INQUIRY_ALLOCATION_LENGTH];
        response[..pioneer::MIN_INQUIRY_LENGTH].copy_from_slice(&inquiry_211m_standard());
        response[4] = (pioneer::INQUIRY_ALLOCATION_LENGTH - 5) as u8;
        response[36..45].copy_from_slice(b" 20/08/03");
        response
    }

    fn inquiry_other_vendor() -> Vec<u8> {
        let mut response = inquiry_211m_full();
        response[8..16].copy_from_slice(b"HL-DT-ST");
        response
    }

    fn f4_211m_page() -> [u8; pioneer::SETTINGS_PAGE_LENGTH] {
        const HEAD_HEX: &str = "\
            FFFF 0101 01FE 0100 0101 00FF FFFF FF00 \
            0100 0000 FFFF FFFF FFFF FFFF 0000 00FF \
            FFFF FFFF FFFF FF00 FFFF FF00 0001 0100 \
            0003 0000 0000 0000 0000 0000 0000 0000";
        let cleaned: String = HEAD_HEX
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        let mut head = Vec::with_capacity(cleaned.len() / 2);
        for index in (0..cleaned.len()).step_by(2) {
            head.push(
                u8::from_str_radix(&cleaned[index..index + 2], 16).expect("fixture hex 必须合法"),
            );
        }
        assert_eq!(head.len(), 0x40);
        let mut page = [0u8; pioneer::SETTINGS_PAGE_LENGTH];
        page[..head.len()].copy_from_slice(&head);
        page
    }

    const F1_211M: &[u8; pioneer::CAPABILITY_PAGE_LENGTH] =
        b"FAKE00000001    SAT 8801ID60    ID60    0000    ";

    fn vpd_serial_page(serial: &[u8]) -> Vec<u8> {
        let mut page = vec![0u8; 4 + serial.len()];
        page[0] = 0x05;
        page[1] = pioneer::VPD_SERIAL_NUMBER_PAGE;
        page[2..4].copy_from_slice(&(serial.len() as u16).to_be_bytes());
        page[4..].copy_from_slice(serial);
        page
    }

    fn inquiry_cdb() -> Vec<u8> {
        pioneer::build_inquiry_cdb().to_vec()
    }

    fn vpd_cdb() -> Vec<u8> {
        pioneer::build_vpd_serial_cdb().to_vec()
    }

    fn f1_cdb() -> Vec<u8> {
        pioneer::build_read_buffer_cdb(
            pioneer::CAPABILITY_PAGE_ID,
            pioneer::CAPABILITY_PAGE_MODE,
            pioneer::CAPABILITY_PAGE_LENGTH,
        )
        .expect("F1 CDB")
        .to_vec()
    }

    fn f4_cdb() -> Vec<u8> {
        pioneer::build_read_buffer_cdb(
            pioneer::SETTINGS_PAGE_ID,
            pioneer::SETTINGS_PAGE_MODE,
            pioneer::SETTINGS_PAGE_LENGTH,
        )
        .expect("F4 CDB")
        .to_vec()
    }

    fn f1_step() -> Scripted {
        Scripted::in_data(&f1_cdb(), F1_211M.to_vec())
    }

    fn f4_step() -> Scripted {
        Scripted::in_data(&f4_cdb(), f4_211m_page().to_vec())
    }

    fn vpd_step(serial: &[u8]) -> Scripted {
        Scripted::in_data(&vpd_cdb(), vpd_serial_page(serial))
    }

    fn crafted_settings(enabled_raw: u8, mode: RawMode) -> PureReadSettings {
        let mut page = f4_211m_page();
        page[4] = enabled_raw;
        page[5..7].copy_from_slice(&mode.to_le_bytes());
        PureReadSettings::from_f4_page(page)
    }

    fn crafted_capability() -> CapabilityPage {
        pioneer::parse_capability_f1(F1_211M)
    }

    fn crafted_inquiry(vendor: &str) -> InquiryData {
        let mut response = inquiry_211m_standard();
        let mut vendor_field = [b' '; 8];
        for (slot, byte) in vendor_field.iter_mut().zip(vendor.bytes()) {
            *slot = byte;
        }
        response[8..16].copy_from_slice(&vendor_field);
        pioneer::parse_inquiry_response(&response).expect("crafted inquiry")
    }

    fn crafted_info(settings: Option<PureReadSettings>) -> DriveScsiInfo {
        DriveScsiInfo {
            drive_letter: 'F',
            device_path: "\\\\.\\F:".to_string(),
            inquiry: crafted_inquiry("PIONEER"),
            capability: settings.as_ref().map(|_| crafted_capability()),
            settings,
            serial_number: None,
        }
    }

    // ------------------------------------------------------------------
    // 盘符解析
    // ------------------------------------------------------------------

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn drive_letter_to_device_path_matches_windows_spti_format() {
        assert_eq!(
            drive_letter_to_device_path('F').as_deref(),
            Some("\\\\.\\F:")
        );
        assert_eq!(
            drive_letter_to_device_path('f').as_deref(),
            Some("\\\\.\\F:")
        );
        assert_eq!(
            drive_letter_to_device_path('D').as_deref(),
            Some("\\\\.\\D:")
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn drive_letter_to_device_path_rejects_non_letters() {
        for letter in ['1', ':', '\\', '/', '中', '\0', ' '] {
            assert_eq!(drive_letter_to_device_path(letter), None, "{letter:?}");
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn parse_drive_letter_accepts_user_and_env_forms() {
        assert_eq!(parse_drive_letter("F"), Some('F'));
        assert_eq!(parse_drive_letter("f"), Some('F'));
        assert_eq!(parse_drive_letter("F:"), Some('F'));
        assert_eq!(parse_drive_letter(" F: "), Some('F'));
        assert_eq!(parse_drive_letter("\\\\.\\F:"), Some('F'));
        assert_eq!(parse_drive_letter("\\\\.\\f:"), Some('F'));
        for invalid in ["", " ", "FF", "F::", "1", "1:", ":F", "\\\\.\\", "Z:\\"] {
            assert_eq!(parse_drive_letter(invalid), None, "{invalid:?}");
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn parse_drive_letter_requires_colon_after_device_prefix() {
        // Nit：`\\.\F` 不是合法设备路径，不能被静默接受。
        assert_eq!(parse_drive_letter("\\\\.\\F"), None);
        assert_eq!(parse_drive_letter("\\\\.\\FF:"), None);
        assert_eq!(parse_drive_letter("\\\\.\\F::"), None);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn open_drive_invalid_letter_never_opens_device() {
        // 非法盘符在 CreateFileW 之前就被拒绝，测试不会触碰任何真实设备。
        let error = open_drive('1').unwrap_err();
        assert_eq!(error, SptiError::InvalidDriveLetter('1'));
        assert!(matches!(
            open_drive('中').unwrap_err(),
            SptiError::InvalidDriveLetter('中')
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_slot_device_path_and_parser_are_strict() {
        for index in 0u8..=35 {
            let slot = blushift_core::linux_sys::slot_char_for_sr(index).expect("slot");
            let expected = format!("/dev/sr{index}");
            assert_eq!(
                drive_letter_to_device_path(slot).as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(
                parse_drive_letter(&format!("/dev/sr{index}")),
                Some(slot),
                "sr{index}"
            );
            assert_eq!(
                parse_drive_letter(&format!("sr{index}")),
                Some(slot),
                "sr{index}"
            );
            assert_eq!(
                parse_drive_letter(&format!("SR{index}")),
                Some(slot),
                "SR{index}"
            );
        }
        // 单槽位字符：小写/数字是 Linux 槽位；大写是 Windows 盘符（不能折叠为 srN）。
        assert_eq!(parse_drive_letter("0"), Some('0'));
        assert_eq!(parse_drive_letter("a"), Some('a'));
        assert_eq!(parse_drive_letter("A"), Some('A'));
        assert_eq!(parse_drive_letter("F"), Some('F'));
        assert_eq!(parse_drive_letter("f"), Some('f'), "'f' 是 sr15 槽位");
        assert_eq!(drive_letter_to_device_path('f').as_deref(), Some("/dev/sr15"));
        assert_eq!(
            drive_letter_to_device_path('F').as_deref(),
            Some("\\\\.\\F:"),
            "大写 Windows 盘符不能变成 /dev/sr15"
        );
        assert_eq!(parse_drive_letter("dev:/dev/sr0"), Some('0'));
        assert_eq!(parse_drive_letter("dev:sr10"), Some('a'));
        // 无效形式：空、路径穿越、越界槽位、Windows 设备名都不接受。
        for invalid in [
            "",
            " ",
            "ZZ",
            "sr36",
            "../sr0",
            "/dev/../sr0",
            "/dev/sr0/",
            "dev:dev:/dev/sr0",
            "\\\\.\\F:",
            "F:",
        ] {
            assert_eq!(parse_drive_letter(invalid), None, "{invalid:?}");
        }
        // 非法槽位在打开设备前就被拒绝：测试不会触碰真实光驱。
        assert_eq!(
            open_drive('?').unwrap_err(),
            SptiError::InvalidDriveLetter('?')
        );
    }

    // ------------------------------------------------------------------
    // probe 身份分流（mock，无真实设备）
    // ------------------------------------------------------------------

    #[test]
    fn probe_pioneer_reads_inquiry_vpd_f1_f4() {
        let mut mock = MockTransport::with_path(
            "\\\\.\\MOCKF:",
            vec![
                Scripted::in_data(&inquiry_cdb(), inquiry_211m_full()),
                vpd_step(b"FAKE00000001"),
                f1_step(),
                f4_step(),
            ],
        );
        let info = probe_transport('f', &mut mock).unwrap();
        // Windows 小写盘符归一为大写；Linux 的 'f' 是 sr15 槽位，必须保持小写。
        assert_eq!(
            info.drive_letter,
            if cfg!(target_os = "linux") { 'f' } else { 'F' }
        );
        assert_eq!(info.device_path, "\\\\.\\MOCKF:");
        assert!(info.is_pioneer());
        assert_eq!(info.inquiry.vendor, "PIONEER");
        assert_eq!(info.inquiry.vendor_specific.as_deref(), Some("20/08/03"));
        assert!(info.capability.is_some());
        assert!(info.settings.is_some());
        assert_eq!(info.pure_read_mode(), Some(PureReadMode::Perfect));
        // serial 优先 VPD 0x80。
        assert_eq!(info.serial(), Some("FAKE00000001"));
        assert_eq!(mock.calls.len(), 4);
        mock.assert_finished();
    }

    #[test]
    fn probe_rejects_non_optical_before_vendor_commands() {
        let mut response = inquiry_211m_full();
        response[0] = 0x00; // direct-access block device（SSD/HDD）
        let mut mock = MockTransport::new(vec![Scripted::in_data(&inquiry_cdb(), response)]);
        let error = probe_transport('C', &mut mock).unwrap_err();
        match &error {
            SptiError::NotOpticalDrive {
                peripheral,
                vendor,
                model,
            } => {
                assert_eq!(*peripheral, 0x00);
                assert_eq!(vendor, "PIONEER");
                assert_eq!(model, "BD-RW   BDR-211M");
            }
            other => panic!("期望 NotOpticalDrive，得到 {other:?}"),
        }
        // 只发了 INQUIRY：VPD/F1/F4 一律不发。
        assert_eq!(mock.calls.len(), 1);
        mock.assert_finished();
    }

    #[test]
    fn probe_non_pioneer_skips_vendor_pages_but_keeps_vpd_serial() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), inquiry_other_vendor()),
            vpd_step(b"SN-LG12345"),
        ]);
        let info = probe_transport('D', &mut mock).unwrap();
        assert!(!info.is_pioneer());
        assert_eq!(info.inquiry.vendor, "HL-DT-ST");
        // 非 Pioneer：不发 F1/F4 → Option 为 None（不再因 BadStatus 让探测整体失败）。
        assert_eq!(info.capability, None);
        assert_eq!(info.settings, None);
        assert_eq!(info.pure_read_mode(), None);
        assert_eq!(info.serial(), Some("SN-LG12345"));
        assert_eq!(mock.calls.len(), 2);
        mock.assert_finished();
    }

    #[test]
    fn probe_vpd_serial_prefers_over_f1_serial() {
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), inquiry_211m_full()),
            vpd_step(b"VPD-SERIAL-0001"),
            f1_step(),
            f4_step(),
        ]);
        let info = probe_transport('F', &mut mock).unwrap();
        assert_eq!(info.serial(), Some("VPD-SERIAL-0001"));
        assert_eq!(info.capability.as_ref().expect("F1").serial, "FAKE00000001");
    }

    #[test]
    fn probe_vpd_failure_falls_back_to_f1_serial() {
        // VPD 0x80 不支持（BadStatus）→ best effort 忽略，回退 F1 序列号。
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), inquiry_211m_full()),
            Scripted::error(SptiError::BadStatus {
                scsi_status: 0x02,
                sense_key: 0x05,
                asc: 0x24,
                ascq: 0x00,
                sense: [0u8; super::super::spti::SENSE_BUFFER_LENGTH],
            }),
            f1_step(),
            f4_step(),
        ]);
        let info = probe_transport('F', &mut mock).unwrap();
        assert_eq!(info.serial_number, None);
        assert_eq!(info.serial(), Some("FAKE00000001"));
        mock.assert_finished();
    }

    #[test]
    fn probe_vpd_empty_page_falls_back_to_f1_serial() {
        let mut empty = vpd_serial_page(b"");
        empty[2..4].copy_from_slice(&0u16.to_be_bytes());
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), inquiry_211m_full()),
            Scripted::in_data(&vpd_cdb(), empty),
            f1_step(),
            f4_step(),
        ]);
        let info = probe_transport('F', &mut mock).unwrap();
        assert_eq!(info.serial_number, None);
        assert_eq!(info.serial(), Some("FAKE00000001"));
    }

    #[test]
    fn probe_pioneer_f1_failure_propagates() {
        // Pioneer 机型的 F1/F4 读取失败必须如实报错（不能假装 capability=None）。
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb(), inquiry_211m_full()),
            vpd_step(b"FAKE00000001"),
            Scripted::error(SptiError::AccessDenied),
        ]);
        let error = probe_transport('F', &mut mock).unwrap_err();
        assert_eq!(error, SptiError::AccessDenied);
        assert_eq!(mock.calls.len(), 3);
    }

    // ------------------------------------------------------------------
    // DriveScsiInfo 辅助方法（伪造结构）
    // ------------------------------------------------------------------

    #[test]
    fn drive_info_helpers_map_current_pure_read_mode() {
        let perfect = crafted_info(Some(crafted_settings(0x01, RawMode::PERFECT)));
        assert_eq!(perfect.pure_read_mode(), Some(PureReadMode::Perfect));
        assert!(perfect.is_pioneer());
        assert_eq!(perfect.inquiry.peripheral, 0x05);
        assert!(perfect.display_name().contains("BDR-211M"));
        assert!(perfect.summary().contains("drive=F:"));
        assert!(perfect.summary().contains("FAKE00000001"));
        assert_eq!(perfect.serial(), Some("FAKE00000001"));

        let master = crafted_info(Some(crafted_settings(0x01, RawMode::MASTER)));
        assert_eq!(master.pure_read_mode(), Some(PureReadMode::Master));

        let off = crafted_info(Some(crafted_settings(0x00, RawMode::OFF)));
        assert_eq!(off.pure_read_mode(), Some(PureReadMode::Off));
        assert_eq!(off.settings.as_ref().unwrap().quiet_profile, 1);
        assert_eq!(
            off.settings.as_ref().unwrap().quiet_profile_name(),
            "Performance"
        );
    }

    #[test]
    fn drive_info_helpers_reject_unknown_or_inconsistent_modes() {
        // UD04 未初始化：enabled_raw=0xFF、mode=0xFFFF。
        let unknown = crafted_info(Some(crafted_settings(0xFF, RawMode(0xFFFF))));
        let settings = unknown.settings.as_ref().unwrap();
        assert!(!settings.is_initialized());
        assert!(!settings.enabled);
        assert_eq!(unknown.pure_read_mode(), None);

        // enabled=1 但 mode=Off 的不一致组合。
        let inconsistent = crafted_info(Some(crafted_settings(0x01, RawMode::OFF)));
        assert_eq!(inconsistent.pure_read_mode(), None);
        assert!(inconsistent.settings.as_ref().unwrap().enabled);
    }

    #[test]
    fn drive_info_is_not_pioneer_for_other_vendors() {
        let mut info = crafted_info(Some(crafted_settings(0x01, RawMode::PERFECT)));
        info.inquiry = crafted_inquiry("HL-DT-ST");
        info.capability = None;
        info.settings = None;
        assert!(!info.is_pioneer());
        assert_eq!(info.pure_read_mode(), None);
        let summary = info.summary();
        assert!(summary.contains("n/a"), "{summary}");
    }

    #[test]
    fn drive_info_serial_prefers_vpd_then_f1() {
        let mut info = crafted_info(Some(crafted_settings(0x01, RawMode::PERFECT)));
        // 只有 F1 序列号。
        assert_eq!(info.serial(), Some("FAKE00000001"));
        // VPD 0x80 优先。
        info.serial_number = Some("VPD-0x80-SERIAL".to_string());
        assert_eq!(info.serial(), Some("VPD-0x80-SERIAL"));
        // 非 Pioneer、无 VPD → None（不会回退到 INQUIRY 厂商区）。
        info.serial_number = None;
        info.capability = None;
        assert_eq!(info.serial(), None);
    }

    #[test]
    fn crafted_pure_read_settings_summary_mentions_profile() {
        let settings = crafted_settings(0x01, RawMode::PERFECT);
        assert_eq!(settings.quiet_profile, 0x01);
        assert_eq!(settings.quiet_profile_name(), "Performance");
        // 与 pioneer 模块共用的 SpeedProfile 映射一致。
        assert_eq!(
            SpeedProfile::Performance.raw_value(),
            settings.quiet_profile
        );
    }

    /// **只读**真实光驱探测：仅当 `BLUSHIFT_SCSI_TEST_DRIVE` 存在时打开设备。
    ///
    /// 这是整个 `scsi` 模块唯一会在测试中触碰真实设备的入口，且只发
    /// INQUIRY / VPD 0x80 /（Pioneer）READ BUFFER `0xF1`/`0xF4`，**绝不写 NV/固件**。
    /// 默认 `cargo test --lib` 不会运行（`#[ignore]`）。
    #[test]
    #[ignore = "真实光驱只读探测：设置 BLUSHIFT_SCSI_TEST_DRIVE=F 后手动 cargo test -- --ignored"]
    fn real_drive_readonly_probe() {
        let specification = match std::env::var("BLUSHIFT_SCSI_TEST_DRIVE") {
            Ok(value) if !value.trim().is_empty() => value,
            _ => {
                eprintln!("SKIP: 环境变量 BLUSHIFT_SCSI_TEST_DRIVE 未设置 → 不打开任何真实设备");
                return;
            }
        };
        let letter = parse_drive_letter(&specification).unwrap_or_else(|| {
            panic!(
                "BLUSHIFT_SCSI_TEST_DRIVE={specification:?} 不是合法盘符（示例：F / F: / \\\\.\\F:）"
            )
        });
        eprintln!(
            "只读探测 {}（INQUIRY + VPD 0x80 + READ BUFFER 0xF1/0xF4；不写任何页）…",
            drive_letter_to_device_path(letter).unwrap_or_default()
        );
        let info = probe_drive(letter).expect("只读探测失败（无权限时请用管理员权限运行）");

        println!("drive: {}", info.device_path);
        println!(
            "INQUIRY: vendor={:?} model={:?} rev={:?} vendor_specific={:?} peripheral=0x{:02X} optical={} pioneer={}",
            info.inquiry.vendor,
            info.inquiry.model,
            info.inquiry.revision,
            info.inquiry.vendor_specific,
            info.inquiry.peripheral,
            info.inquiry.is_optical(),
            info.is_pioneer(),
        );
        println!("serial (VPD 0x80 → F1): {:?}", info.serial());
        match &info.capability {
            Some(capability) => println!("F1 capability: {}", capability.summary()),
            None => println!("F1 capability: n/a（非 Pioneer，未发送厂商 READ BUFFER）"),
        }
        match &info.settings {
            Some(settings) => println!("F4 settings: {}", settings.summary()),
            None => println!("F4 settings: n/a（非 Pioneer，未发送厂商 READ BUFFER）"),
        }
        println!("current PureRead mode: {:?}", info.pure_read_mode());

        assert!(info.inquiry.is_optical(), "INQUIRY 必须报告光驱");
        assert!(!info.inquiry.vendor.is_empty(), "INQUIRY vendor 为空");
        assert!(!info.inquiry.model.is_empty(), "INQUIRY model 为空");
        assert!(!info.inquiry.revision.is_empty(), "INQUIRY revision 为空");
        if info.is_pioneer() {
            let settings = info
                .settings
                .as_ref()
                .expect("Pioneer 机型必须能读取 F4 设置页");
            // 只读断言：enabled 严格等于 F4[4]==0x01（UD04 未初始化 0xFF 不算 ON）。
            assert_eq!(
                settings.enabled_raw == 0x01,
                settings.enabled,
                "enabled 必须严格等于 F4[4]==0x01"
            );
            assert!(
                info.capability.is_some(),
                "Pioneer 机型必须能读取 F1 身份页"
            );
        } else {
            assert_eq!(info.capability, None, "非 Pioneer 不应读 F1");
            assert_eq!(info.settings, None, "非 Pioneer 不应读 F4");
        }
    }
}
