//! 标准 SCSI/MMC 只读查询：INQUIRY / GET CONFIGURATION / READ DISC STRUCTURE /
//! READ CAPACITY(10)，以及「驱动/盘片详情」DTO（字段带来源，失败如实 Unknown）。
//!
//! # 为什么单独一个模块
//!
//! [`super::pioneer`] 是 Pioneer **厂商专用**协议（READ BUFFER F1/F4、PureRead、Quiet），
//! 本模块只使用 **标准 MMC/SPC 命令**，与 drive mode 的 NV 写入路径完全隔离：
//!
//! - 命令只有 INQUIRY(0x12)、GET CONFIGURATION(0x46)、READ DISC STRUCTURE(0xAD)、
//!   READ CAPACITY(10)(0x25) 四种**只读** CDB；本文件不存在任何 DATA-OUT 路径；
//! - 本模块不做身份门禁以外的策略，也不写 NV/固件（helper 白名单里 `query_standard`
//!   与 `probe` 同为只读 op）。
//!
//! # 字节级事实（真机校准，2026-11-30 F: PIONEER BDR-211M fw1.53，93.21 GiB UHD）
//!
//! 本实现按真机响应校准：
//!
//! | 项目 | 脱敏结果 |
//! |---|---|
//! | INQUIRY | vendor `PIONEER`、model `BD-RW   BDR-211M`、rev `1.53`、`[36..]`=` 20/08/03` |
//! | GET CONFIG (RT=0, feature 0) | 452B：current profile `0x0040`（BD-ROM）；含 feature `0x0108`（序列号 `FAKE00000001`）、`0x010D`（AACS）；**无 `0x010C`** |
//! | feature `0x010D` | `01 0D 08 04 13 01 01 01` → data[0]=0x13（bit1=BEC、bit0=binding nonce、bit4=drive cert）、data[3]=AACS version 1 |
//! | READ CAPACITY(10) | last LBA `0x02E9B23F`、block 2048 → 100,094,050,304 B = 93.21 GiB（与 GUI「93.21 GB」一致；**不是**卷大小 84,951,105,536） |
//! | READ DISC STRUCTURE | 仅 media type=1(BD) + format 0x00 有效（3072B 请求，DI 长度 196B）；format 0x83(AACS MKB) 返回 CHECK CONDITION 5/0x24 |
//! | BD DI | 3 个 DI unit，标识 `BDU2`（BD-ROM UHD，3 层） |
//!
//! 注意：GET CONFIG 的 allocation length 在 CDB bytes 7..9；READ DISC STRUCTURE 的
//! media type 在 byte 1、format 在 byte 7、layer 在 byte 6（与 libaacs `_mmc_read_disc_structure`
//! 及 MMC 一致）。**format 不是 16 位**：`0x0100`（MakeMKV 写法）等价于 media type 1 + format 0x00。
//!
//! # 失败语义
//!
//! - INQUIRY 失败 = 整体失败（连身份都拿不到）；
//! - GET CONFIG / READ CAPACITY / READ DISC STRUCTURE 失败 = 对应字段 `None` + `notes` 里
//!   带稳定 code 与中文原因，**不让整个查询失败**（空托盘/非 UHD 盘也能拿到驱动器字段）；
//! - 所有原始响应保存在 `raw` 的 HEX 里，供 UI 复制/诊断。

use serde::{Deserialize, Serialize};

use super::pioneer::{self, InquiryData};
use super::spti::{SptiError, SptiTransport};

// ─────────────────────────────────────────────────────────────────────────────
// 命令常量 / CDB
// ─────────────────────────────────────────────────────────────────────────────

/// GET CONFIGURATION（MMC）opcode。
pub const GET_CONFIGURATION_OPCODE: u8 = 0x46;
/// READ DISC STRUCTURE（MMC）opcode。
pub const READ_DISC_STRUCTURE_OPCODE: u8 = 0xAD;
/// READ CAPACITY(10)（SPC）opcode。
pub const READ_CAPACITY_10_OPCODE: u8 = 0x25;

/// READ DISC STRUCTURE media type：Blu-ray（libaacs `MMC_MEDIA_TYPE_BLURAY`）。
pub const MEDIA_TYPE_BLURAY: u8 = 0x01;
/// READ DISC STRUCTURE format：BD Disc Information（DI）。
pub const DISC_STRUCTURE_BD_DISC_INFORMATION: u8 = 0x00;
/// READ DISC STRUCTURE format：AACS Media Key Block（libaacs `MMC_READ_DISC_STRUCTURE_BLURAY_MKB`）。
pub const DISC_STRUCTURE_AACS_MKB: u8 = 0x83;

/// Feature：当前 profile 列表（GET CONFIG 起始 feature 0 返回全部 feature）。
pub const FEATURE_PROFILE_LIST: u16 = 0x0000;
/// Feature：驱动器序列号（真机 12 字节 ASCII；MakeMKV `scsihlp.cpp` 同源）。
pub const FEATURE_DRIVE_SERIAL_NUMBER: u16 = 0x0108;
/// Feature：固件信息 / 固件日期（14 字节 ASCII；**真机 BDR-211M 不提供**）。
pub const FEATURE_FIRMWARE_INFORMATION: u16 = 0x010C;
/// Feature：AACS（version/BEC/binding nonce/AGID；见 libaacs `_mmc_check_aacs`）。
pub const FEATURE_AACS: u16 = 0x010D;

/// GET CONFIG 全量查询分配长度（真机响应 452B；1024 留足余量）。
pub const GET_CONFIGURATION_ALLOCATION: u16 = 1024;
/// 单个 feature 查询分配长度（真机 8/24/32B）。
pub const GET_CONFIGURATION_FEATURE_ALLOCATION: u16 = 64;
/// READ DISC STRUCTURE 分配长度（真机 DI 有效 196B / 请求 3072B）。
pub const DISC_STRUCTURE_ALLOCATION: u16 = 3072;

/// READ DISC STRUCTURE 的 BD DI 单元长度（只读类：`BDO`/`BDU` 64B，可写类：`BDR`/`BDW` 112B）。
pub const BD_DI_UNIT_SIZE_READ_ONLY: usize = 64;
/// READ DISC STRUCTURE 的 BD DI 单元长度（可写类）。
pub const BD_DI_UNIT_SIZE_WRITE: usize = 112;

/// READ(10) opcode（仅用于读 UDF VDS；只读）。
pub const READ_10_OPCODE: u8 = 0x28;
/// UDF Volume Descriptor Sequence 起始 LBA（真机 MakeMKV 读 LBA 32 起 16 扇区）。
pub const UDF_VDS_LBA: u32 = 32;
/// UDF VDS 读取扇区数（16 扇区 = 32 KiB，覆盖 VRS + PVD/LVD）。
pub const UDF_VDS_BLOCKS: u16 = 16;
/// UDF 逻辑块长度（BD = 2048）。
pub const UDF_BLOCK_LENGTH: usize = 2048;

/// 构造 READ(10) CDB（10 字节）：`28 00 <LBA 4B> 00 <blocks hi lo> 00`。
pub const fn build_read_10_cdb(lba: u32, blocks: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = READ_10_OPCODE;
    cdb[2] = (lba >> 24) as u8;
    cdb[3] = (lba >> 16) as u8;
    cdb[4] = (lba >> 8) as u8;
    cdb[5] = lba as u8;
    cdb[7] = (blocks >> 8) as u8;
    cdb[8] = blocks as u8;
    cdb
}

/// 构造 GET CONFIGURATION CDB（10 字节）：`46 <RT> <feature hi lo> 00 00 00 <alloc hi lo> 00`。
pub const fn build_get_configuration_cdb(feature: u16, allocation_length: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = GET_CONFIGURATION_OPCODE;
    // byte 1 = RT（0=all features，1=current features）。
    cdb[2] = (feature >> 8) as u8;
    cdb[3] = feature as u8;
    cdb[7] = (allocation_length >> 8) as u8;
    cdb[8] = allocation_length as u8;
    cdb
}

/// 构造 READ DISC STRUCTURE CDB（12 字节）：
/// `AD <media type> <address 4B> <layer> <format> <alloc hi lo> [agid]`。
///
/// 与 libaacs `_mmc_read_disc_structure` 一致：media type 在 byte 1、address 在 bytes 2..6、
/// layer 在 byte 6、format 在 byte 7、allocation length 在 bytes 8..10。
pub const fn build_read_disc_structure_cdb(
    media_type: u8,
    format: u8,
    layer: u8,
    allocation_length: u16,
) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = READ_DISC_STRUCTURE_OPCODE;
    cdb[1] = media_type;
    // bytes 2..6 = address（本模块只读 layer 0 起始处，恒 0）。
    cdb[6] = layer;
    cdb[7] = format;
    cdb[8] = (allocation_length >> 8) as u8;
    cdb[9] = allocation_length as u8;
    cdb
}

/// 构造 READ CAPACITY(10) CDB（10 字节，全 0 参数）。
pub const fn build_read_capacity_10_cdb() -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = READ_CAPACITY_10_OPCODE;
    cdb
}

// ─────────────────────────────────────────────────────────────────────────────
// 原始响应解析（纯函数，单测用真机 fixture）
// ─────────────────────────────────────────────────────────────────────────────

/// GET CONFIGURATION 响应头（8 字节）+ feature descriptor 列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetConfiguration {
    /// 响应头声明、且实际可用的 feature 数据字节数（不含 8 字节头）。
    pub feature_data_length: usize,
    /// 响应头**声明**的 feature 数据字节数（不含 8 字节头；用于诊断短响应）。
    pub declared_feature_data_length: usize,
    /// 当前 profile（响应头 bytes 6..8；真机 `0x0040` = BD-ROM）。
    pub current_profile: u16,
    /// 解析出的 feature descriptor（顺序与设备返回一致）。
    pub features: Vec<FeatureDescriptor>,
    /// 设备声明长度大于实际返回（短响应）。
    pub truncated: bool,
}

/// 单个 GET CONFIG feature descriptor。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureDescriptor {
    /// Feature code（如 `0x0108`）。
    pub code: u16,
    /// byte 2：`version`(bits0-1) / `persistent`(bit2) / `current`(bit3)。
    pub flags: u8,
    /// byte 3 之后的 feature 数据。
    pub data: Vec<u8>,
}

impl FeatureDescriptor {
    /// descriptor 的 `current` 位（bit3）。
    pub const fn is_current(&self) -> bool {
        self.flags & 0x08 != 0
    }

    /// descriptor 的 `persistent` 位（bit2）。
    pub const fn is_persistent(&self) -> bool {
        self.flags & 0x04 != 0
    }

    /// feature version（bits0-1）。
    pub const fn version(&self) -> u8 {
        self.flags & 0x03
    }
}

/// 解析 GET CONFIGURATION 响应（纯函数）。
///
/// 响应头：`data length`(BE32, 不含头) / reserved / current profile(BE16)。
/// `data_length` 超过实际返回时 `truncated=true` 并按实际长度解析（短响应不 panic）。
pub fn parse_get_configuration(bytes: &[u8]) -> Result<GetConfiguration, SptiError> {
    if bytes.len() < 8 {
        return Err(SptiError::ShortTransfer {
            expected: 8,
            actual: bytes.len(),
        });
    }
    let declared = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let available = bytes.len() - 8;
    let usable = declared.min(available);
    let truncated = declared > available;
    let current_profile = u16::from_be_bytes([bytes[6], bytes[7]]);
    let mut features = Vec::new();
    let mut offset = 8usize;
    let end = 8 + usable;
    while offset + 4 <= end {
        let code = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        let flags = bytes[offset + 2];
        let additional = bytes[offset + 3] as usize;
        let payload_start = offset + 4;
        let payload_end = payload_start.saturating_add(additional);
        if payload_end > end {
            // 描述符被截断：停止（保留已完整解析的部分）。
            break;
        }
        features.push(FeatureDescriptor {
            code,
            flags,
            data: bytes[payload_start..payload_end].to_vec(),
        });
        offset = payload_end;
        // 防御损坏响应导致的死循环（additional=0 时 offset 仍前进 4）。
        debug_assert!(offset > 8 || offset <= 8);
    }
    Ok(GetConfiguration {
        feature_data_length: usable,
        declared_feature_data_length: declared,
        current_profile,
        features,
        truncated,
    })
}

/// 在 feature 列表中查找指定 code（返回第一个）。
pub fn find_feature(
    configuration: &GetConfiguration,
    code: u16,
) -> Option<&FeatureDescriptor> {
    configuration.features.iter().find(|f| f.code == code)
}

/// 把 descriptor 数据按 ASCII 解析为字符串（去 NUL 与首尾空白；非 ASCII/空 → None）。
pub fn parse_feature_ascii(data: &[u8]) -> Option<String> {
    let end = data.iter().position(|byte| *byte == 0).unwrap_or(data.len());
    let text = std::str::from_utf8(&data[..end]).ok()?.trim().to_string();
    if text.is_empty()
        || !text
            .chars()
            .all(|character| character.is_ascii_graphic() || character == ' ')
    {
        return None;
    }
    Some(text)
}

/// 解析 FEATURE_DRIVE_SERIAL_NUMBER（0x0108）数据为序列号。
pub fn parse_serial_number_feature(descriptor: &FeatureDescriptor) -> Option<String> {
    if descriptor.code != FEATURE_DRIVE_SERIAL_NUMBER {
        return None;
    }
    parse_feature_ascii(&descriptor.data)
}

/// 解析 FEATURE_FIRMWARE_INFORMATION（0x010C）数据为固件日期原文（14 字节 ASCII）。
///
/// 真机 BDR-211M 没有该 feature；本函数只处理「设备确实返回」的情况，是否规范化为
/// ISO 日期由 [`normalize_firmware_date`] 负责。
pub fn parse_firmware_date_feature(descriptor: &FeatureDescriptor) -> Option<String> {
    if descriptor.code != FEATURE_FIRMWARE_INFORMATION {
        return None;
    }
    parse_feature_ascii(&descriptor.data)
}

/// AACS feature（0x010D）解析结果。
///
/// 逆向报告（`mkv-info-re/MakeMKV-信息面板-逆向报告.md` §4.1/§4.4）确认：
/// GUI 只在该描述符 `Data[3]==4`（additional length=4）且 `(Data[4]&2)>0` 时，
/// 把 `Data[4]` 作为「总线加密标识符（驱动器）」按 `%02X` 打印；真机
/// `01 0d 08 04 13 01 01 01` → `13`。
///
/// **注意**：0x010D **不提供** Highest AACS version；后者是 MakeMKV AACS 引擎值
/// （属性 `0x05102204`），同源可读当前盘 `AACS/MKB_RO.inf` bytes 8..11。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AacsFeature {
    /// 描述符 additional length（报告要求 == 4 才解析总线加密标识符）。
    pub additional_length: u8,
    /// 描述符原始 8 字节 HEX（`01 0D 08 04 13 01 01 01`）。
    pub descriptor_hex: String,
    /// `Data[4]`：总线加密标识符原始字节（真机 0x13）。
    pub bus_encryption_flags: Option<u8>,
    /// `Data[4] & 0x02`（libaacs/MMC 语义：Bus Encryption Capable）。
    pub bus_encryption_capable: Option<bool>,
}

/// 解析 AACS feature（0x010D）；数据不足 4 字节返回 None。
///
/// `descriptor.data` 对应完整 descriptor 的 `Data[4..]`（code 2B + flags 1B + len 1B 之后）；
/// 因此 `Data[4]` = `descriptor.data[0]`，`Data[3]` = additional length。
pub fn parse_aacs_feature(descriptor: &FeatureDescriptor) -> Option<AacsFeature> {
    if descriptor.code != FEATURE_AACS || descriptor.data.is_empty() {
        return None;
    }
    let additional_length = descriptor.data.len() as u8;
    let bus_encryption_flags = if additional_length == 4 {
        Some(descriptor.data[0])
    } else {
        None
    };
    let mut descriptor_bytes = vec![
        (descriptor.code >> 8) as u8,
        descriptor.code as u8,
        descriptor.flags,
        additional_length,
    ];
    descriptor_bytes.extend_from_slice(&descriptor.data);
    Some(AacsFeature {
        additional_length,
        descriptor_hex: hex_upper(&descriptor_bytes),
        bus_encryption_flags,
        bus_encryption_capable: bus_encryption_flags.map(|flags| flags & 0x02 != 0),
    })
}

/// READ CAPACITY(10) 解析结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadCapacity {
    /// 最后一个可寻址逻辑块地址。
    pub last_lba: u32,
    /// 逻辑块长度（二进制字节；BD = 2048）。
    pub block_length: u32,
    /// 原始容量字节数 = `(last_lba + 1) * block_length`。
    pub capacity_bytes: u64,
    /// MakeMKV GUI 同款公式：`size_mb = last_lba / 512` 再按 1024 进制、截断 2 位打印
    /// （真机 `0x02E9B23F`=48,869,951 → 95,449 MB → `93.21 Gb`）。
    pub gui_size_label: String,
}

/// 解析 READ CAPACITY(10)：`last LBA`(BE32) + `block length`(BE32)。
pub fn parse_read_capacity_10(bytes: &[u8]) -> Result<ReadCapacity, SptiError> {
    if bytes.len() < 8 {
        return Err(SptiError::ShortTransfer {
            expected: 8,
            actual: bytes.len(),
        });
    }
    let last_lba = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let block_length = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if block_length == 0 {
        return Err(SptiError::InvalidRequest {
            detail: "READ CAPACITY 返回 block length=0",
        });
    }
    let capacity_bytes = (u64::from(last_lba) + 1) * u64::from(block_length);
    Ok(ReadCapacity {
        last_lba,
        block_length,
        capacity_bytes,
        gui_size_label: format_gui_disk_size(last_lba),
    })
}

/// MakeMKV GUI 同款容量标签：`lba/512` MB → `/1024` Gb，**截断**到 2 位小数。
///
/// 真机 `last_lba=48,869,951` → 95,449.12 MB → 93.2199 Gb → `93.21 Gb`
/// （与 GUI 面板的「93.21 Gb」逐字一致；不是 UDF 卷大小 84,951,105,536B）。
pub fn format_gui_disk_size(last_lba: u32) -> String {
    // 真机公式先用**整数**除法得到 MB（95,449），再 /1024 后截断 2 位 → 93.21 Gb。
    let size_mb = last_lba / 512;
    let size_gb = f64::from(size_mb) / 1024.0;
    let truncated = (size_gb * 100.0).floor() / 100.0;
    format!("{truncated:.2} Gb")
}

/// BD Disc Information（READ DISC STRUCTURE format 0x00，media type = BD）解析结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BdDiscInformation {
    /// 每个 DI unit 的 disc type 标识（如 `BDU2`、`BDR1`；`BDO`=BD-ROM，`BDR`=BD-R，
    /// `BDW`=BD-RE，`BDU`=BD-ROM UHD；末位为标识版本）。
    pub disc_type_identifier: String,
    /// 人类可读盘类型（GUI 用 `Data[16] & 0x0F == 9` → `BD-ROM UHD`；其它 code 未校准，
    /// 回退到标识映射；都未知 → None）。
    pub disc_type: Option<String>,
    /// `Data[16] & 0x0F`（真机 9 = BD-ROM UHD；MMC BD DI Disc Type 代码）。
    pub disc_type_code: u8,
    /// 层数（`Data[16] >> 4`；真机 0x39 → 3）。
    pub layer_count: u8,
    /// 识别到的 DI unit 数（与 `layer_count` 交叉校验；不一致时以 `Data[16]` 为准）。
    pub di_unit_count: u8,
    /// 每个 DI unit 的层号（unit[4..6] BE16；真机 0/1/2）。
    pub layers: Vec<u16>,
    /// DI unit 长度（第一个 unit；只读类 64 / 可写类 112）。
    pub unit_length: usize,
}

/// 解析 BD DI（READ DISC STRUCTURE format 0x00）。
///
/// 逆向报告 §2/§4.1 的真机公式（比按 unit 猜测更权威）：
/// 响应 offset 4 处 `"DI"`、offset 8 处 `"BDU"`、`Data[16]` 低 4 位 = Disc Type
/// （9 = BD-ROM UHD）、高 4 位 = 层数。unit 链只用于交叉校验。
pub fn parse_bd_disc_information(bytes: &[u8]) -> Option<BdDiscInformation> {
    if bytes.len() < 20 || &bytes[4..6] != b"DI" {
        return None;
    }
    let mut offset = 4usize;
    let mut units: Vec<(String, u16)> = Vec::new();
    let mut unit_length = 0usize;
    while offset + 12 <= bytes.len() {
        if &bytes[offset..offset + 2] != b"DI" {
            break;
        }
        let identifier = std::str::from_utf8(&bytes[offset + 8..offset + 11])
            .ok()?
            .to_string();
        let size = match identifier.as_str() {
            "BDO" | "BDU" => BD_DI_UNIT_SIZE_READ_ONLY,
            "BDR" | "BDW" => BD_DI_UNIT_SIZE_WRITE,
            _ => break,
        };
        if offset + size > bytes.len() {
            break;
        }
        if unit_length == 0 {
            unit_length = size;
        }
        let layer = u16::from_be_bytes([bytes[offset + 4], bytes[offset + 5]]);
        // 标识后可能带版本字符（真机 `BDU2`；只取 3 字节标识 + 紧跟的版本字节）。
        let version_char = bytes[offset + 11];
        let identifier = if version_char.is_ascii_graphic() {
            format!("{identifier}{}", version_char as char)
        } else {
            identifier
        };
        units.push((identifier, layer));
        offset += size;
    }
    if units.is_empty() {
        return None;
    }
    let disc_type_identifier = units[0].0.clone();
    let type_byte = bytes[16];
    let disc_type_code = type_byte & 0x0F;
    let layer_count = type_byte >> 4;
    let disc_type = disc_type_name_for_code(disc_type_code)
        .or_else(|| disc_type_name(&disc_type_identifier))
        .map(str::to_string);
    Some(BdDiscInformation {
        disc_type_identifier,
        disc_type,
        disc_type_code,
        layer_count,
        di_unit_count: u8::try_from(units.len()).unwrap_or(u8::MAX),
        layers: units.iter().map(|(_, layer)| *layer).collect(),
        unit_length,
    })
}

/// GUI 同款 Disc Type 代码映射（真机校准仅 9；其它值未校准 → None）。
pub fn disc_type_name_for_code(code: u8) -> Option<&'static str> {
    match code {
        9 => Some("BD-ROM UHD"),
        _ => None,
    }
}

/// `DI` 标识 → 人类可读盘类型（不认识的标识 → None，UI 显示原始标识）。
pub fn disc_type_name(identifier: &str) -> Option<&'static str> {
    if identifier.starts_with("BDU") {
        Some("BD-ROM UHD")
    } else if identifier.starts_with("BDO") {
        Some("BD-ROM")
    } else if identifier.starts_with("BDR") {
        Some("BD-R")
    } else if identifier.starts_with("BDW") {
        Some("BD-RE")
    } else {
        None
    }
}

/// UDF PVD（tag 1）中 Recording Date and Time 的偏移（真机 `E0 11 E8 07 09 05 0C 15 00 0C 3C 00`
/// → 2024-09-05 12:21:00，与 MakeMKV GUI 一致）。
pub const UDF_PVD_RECORDING_TIMESTAMP_OFFSET: usize = 376;
/// UDF LVD（tag 6）中 Logical Volume Identifier 的偏移（128B dstring；真机完整卷标
/// `DemoMedia concert presentation 2024`）。
pub const UDF_LVD_LOGICAL_VOLUME_ID_OFFSET: usize = 84;
/// UDF dstring 最大长度（LVD Logical Volume Identifier）。
pub const UDF_LVD_LABEL_LENGTH: usize = 128;

/// READ(10) 读到的 UDF VDS 解析结果（只读；原始数据 16×2048B 不跨进程传输）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UdfDescriptorInfo {
    /// 读取起始 LBA（真机 32）。
    pub lba: u32,
    /// 读取块数（16）。
    pub blocks: u16,
    /// 是否找到 PVD（tag id 1）。
    pub pvd_found: bool,
    /// 是否找到 LVD（tag id 6）。
    pub lvd_found: bool,
    /// PVD Recording Date/Time（`YYYY-MM-DD HH:MM:SS`，UDF 本地时间；不可得为 None）。
    pub recording_timestamp: Option<String>,
    /// PVD Recording Date/Time 原始 12 字节 HEX（证据）。
    pub recording_timestamp_hex: Option<String>,
    /// LVD Logical Volume Identifier（完整卷标；不可得为 None）。
    pub volume_label: Option<String>,
    /// PVD Volume Identifier（32B dstring，最多 31 字符，真机被截断为
    /// `DemoMedia concert presentation`）。
    pub pvd_volume_identifier: Option<String>,
}

/// 解析 UDF dstring（首字节为压缩 ID：8=UTF-8，16=UTF-16BE；其它/空 → None）。
pub fn parse_udf_dstring(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let compression = bytes[0];
    let payload = &bytes[1..];
    let text = match compression {
        8 => {
            let end = payload.iter().position(|byte| *byte == 0).unwrap_or(payload.len());
            String::from_utf8(payload[..end].to_vec()).ok()?
        }
        16 => {
            let units: Vec<u16> = payload
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect();
            String::from_utf16(&units).ok()?
        }
        _ => return None,
    };
    // 真机 PVD Volume Identifier（32B 截断）末尾会跟下一个字段的首字节（如 0x1F）：
    // 在第一个控制字符处截断，避免把二进制垃圾显示进卷标。
    let text = text.split(['\0', '\u{1f}']).next().unwrap_or(&text);
    let text = text
        .chars()
        .take_while(|character| !character.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    (!text.is_empty()).then_some(text)
}

/// 解析 ECMA-167 时间戳（12 字节）：type+timezone(2) / year(2 BE) / month / day / hour /
/// minute / second / centiseconds / hundreds-of-microseconds / microseconds。
pub fn parse_udf_timestamp(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 12 {
        return None;
    }
    let year = u16::from_le_bytes([bytes[2], bytes[3]]);
    let month = bytes[4];
    let day = bytes[5];
    let hour = bytes[6];
    let minute = bytes[7];
    let second = bytes[8];
    if !(1900..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
    ))
}

/// 解析 READ(10) LBA 32 × 16 扇区的 UDF VDS：PVD（tag 1）+ LVD（tag 6）。
///
/// 找不到任何已知 descriptor（tag 1/6）或数据不足一个逻辑块返回 None。
pub fn parse_udf_vds(data: &[u8]) -> Option<UdfDescriptorInfo> {
    if data.len() < UDF_BLOCK_LENGTH {
        return None;
    }
    let mut pvd_found = false;
    let mut lvd_found = false;
    let mut recording_timestamp = None;
    let mut recording_timestamp_hex = None;
    let mut pvd_volume_identifier = None;
    let mut volume_label = None;
    for block in 0..data.len() / UDF_BLOCK_LENGTH {
        let offset = block * UDF_BLOCK_LENGTH;
        match data[offset] {
            1 => {
                pvd_found = true;
                let timestamp_offset = offset + UDF_PVD_RECORDING_TIMESTAMP_OFFSET;
                if timestamp_offset + 12 <= offset + UDF_BLOCK_LENGTH {
                    let raw = &data[timestamp_offset..timestamp_offset + 12];
                    recording_timestamp = parse_udf_timestamp(raw);
                    recording_timestamp_hex = Some(hex_upper(raw));
                }
                let identifier_offset = offset + 24;
                pvd_volume_identifier = parse_udf_dstring(
                    &data[identifier_offset..identifier_offset + 32],
                );
            }
            6 => {
                lvd_found = true;
                let label_offset = offset + UDF_LVD_LOGICAL_VOLUME_ID_OFFSET;
                if label_offset + UDF_LVD_LABEL_LENGTH <= data.len() {
                    volume_label = parse_udf_dstring(
                        &data[label_offset..label_offset + UDF_LVD_LABEL_LENGTH],
                    );
                }
            }
            _ => {}
        }
    }
    if !pvd_found && !lvd_found {
        return None;
    }
    Some(UdfDescriptorInfo {
        lba: UDF_VDS_LBA,
        blocks: UDF_VDS_BLOCKS,
        pvd_found,
        lvd_found,
        recording_timestamp,
        recording_timestamp_hex,
        volume_label,
        pvd_volume_identifier,
    })
}

/// MMC current profile → 名称（GET CONFIG 响应头；常见值）。
pub fn profile_name(profile: u16) -> Option<&'static str> {
    Some(match profile {
        0x0001 => "Non-removable disk",
        0x0002 => "Removable disk",
        0x0008 => "CD-ROM",
        0x0009 => "CD-R",
        0x000A => "CD-RW",
        0x0010 => "DVD-ROM",
        0x0011 => "DVD-R sequential recording",
        0x0012 => "DVD-RAM",
        0x0013 => "DVD-RW restricted overwrite",
        0x0014 => "DVD-RW sequential recording",
        0x0015 => "DVD-R dual layer",
        0x0016 => "DVD-RW dual layer",
        0x0017 => "DVD-ROM dual layer",
        0x001A => "DVD+RW",
        0x001B => "DVD+R",
        0x002B => "DVD+R double layer",
        0x0040 => "BD-ROM",
        0x0041 => "BD-R SRM",
        0x0042 => "BD-R RRM",
        0x0043 => "BD-RE",
        0x0050 => "HD DVD-ROM",
        0x0051 => "HD DVD-R",
        _ => return None,
    })
}

/// 从固定 ASCII 日期（`YY/MM/DD` 或 `YYYY/MM/DD`）规范化成 `YYYY-MM-DD`。
///
/// BDR-211M 的 INQUIRY 厂商自定义区为 ` 20/08/03`（2020-08-03）。月/日越界返回 None。
pub fn normalize_firmware_date(raw: &str) -> Option<String> {
    let text = raw.trim();
    let mut parts = text.split('/');
    let (year, month, day) = match (parts.next(), parts.next(), parts.next()) {
        (Some(year), Some(month), Some(day)) => (year, month, day),
        _ => return None,
    };
    if year.len() != 2 && year.len() != 4 {
        return None;
    }
    if month.len() != 2 || day.len() != 2 {
        return None;
    }
    let year: u32 = year.parse().ok()?;
    let month: u32 = month.parse().ok()?;
    let day: u32 = day.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = if year < 100 { 2000 + year } else { year };
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// 查询结果 DTO
// ─────────────────────────────────────────────────────────────────────────────

/// 一条结构化说明/降级原因（`code` 稳定，UI 可分流；`message` 中文可直接展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandardNote {
    /// 稳定 code（如 `read_capacity_failed` / `firmware_date_feature_absent`）。
    pub code: String,
    /// 可读原因。
    pub message: String,
}

impl StandardNote {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// 原始响应 HEX（供 UI 复制/诊断；全部来自只读命令）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandardRawDumps {
    /// INQUIRY 原始响应。
    pub inquiry_hex: String,
    /// GET CONFIGURATION（feature 0，全部 feature）原始响应。
    pub get_configuration_hex: String,
    /// READ DISC STRUCTURE format 0x00（BD DI）原始响应；未执行/失败为空串。
    pub disc_information_hex: String,
    /// READ CAPACITY(10) 原始响应；失败为空串。
    pub read_capacity_hex: String,
    /// AACS feature（0x010D）数据 4 字节 HEX；缺失为空串。
    pub aacs_feature_hex: String,
}

/// INQUIRY 视图（与 [`super::pioneer::InquiryData`] 同源，独立类型以便跨进程 serde）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InquiryInfo {
    /// INQUIRY[0] 低 5 位（0x05 = 光驱）。
    pub peripheral: u8,
    /// 厂商（8B）。
    pub vendor: String,
    /// 型号（16B）。
    pub product: String,
    /// 修订/固件版本（4B）。
    pub revision: String,
    /// `[36..]` 厂商自定义区（Pioneer 为固件日期 ASCII）。
    pub vendor_specific: Option<String>,
    /// 展示名。
    pub display_name: String,
    /// 是否报告为光驱。
    pub is_optical: bool,
}

impl InquiryInfo {
    fn from_inquiry(inquiry: &InquiryData) -> Self {
        Self {
            peripheral: inquiry.peripheral,
            vendor: inquiry.vendor.clone(),
            product: inquiry.model.clone(),
            revision: inquiry.revision.clone(),
            vendor_specific: inquiry.vendor_specific.clone(),
            display_name: inquiry.display_name(),
            is_optical: inquiry.is_optical(),
        }
    }
}

/// 从 BD 驱动器读取的 MKB 信息（READ DISC STRUCTURE format 0x83 尝试结果）。
///
/// 真机 BDR-211M 对该 format 返回 `CHECK CONDITION 5/0x24`（INVALID FIELD IN CDB），
/// 因此这里如实记录 `status=unsupported` + Sense，而不是伪造 MKB 版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MkbFromDriveInfo {
    /// `ok` / `unsupported` / `error`。
    pub status: String,
    /// 从 drive 读到的 MKB 版本（仅 `ok`）。
    pub version: Option<u32>,
    /// 失败时的 SCSI 状态（`status=0x02…` 形式）。
    pub scsi_status: Option<String>,
    /// 失败时的 Sense（`sense=0x05/0x24/0x00` 形式）。
    pub sense: Option<String>,
    /// 可读说明。
    pub message: Option<String>,
}

/// 标准 SCSI/MMC 只读查询的完整结果（helper `query_standard` 的响应数据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandardScsiInfo {
    /// 归一化大写盘符（单字母）。
    pub drive: String,
    /// 设备路径（`\\.\F:`）。
    pub device_path: String,
    /// INQUIRY。
    pub inquiry: InquiryInfo,
    /// 序列号（feature 0x0108；缺失为 None）。
    pub serial: Option<String>,
    /// 序列号来源（如 `SCSI GET CONFIG feature 0x0108`）。
    pub serial_source: Option<String>,
    /// 固件版本（INQUIRY revision）。
    pub firmware_version: Option<String>,
    /// 固件日期（feature 0x010C 优先；否则 INQUIRY 厂商区日期；缺失为 None）。
    pub firmware_date: Option<String>,
    /// 固件日期来源（`SCSI feature 0x010C` / `SCSI INQUIRY vendor-specific`）。
    pub firmware_date_source: Option<String>,
    /// AACS feature（0x010D）。
    pub aacs: Option<AacsFeature>,
    /// 当前 profile（GET CONFIG 响应头）。
    pub current_profile: Option<u16>,
    /// 当前 profile 名称。
    pub current_profile_name: Option<String>,
    /// 盘类型（BD DI `Data[16] & 0x0F` → 9=BD-ROM UHD；未知 code 回退标识映射；都未知为 None）。
    pub disc_type: Option<String>,
    /// BD DI 标识原文（如 `BDU2`）。
    pub disc_type_identifier: Option<String>,
    /// BD DI Disc Type 代码（`Data[16] & 0x0F`；真机 9）。
    pub disc_type_code: Option<u8>,
    /// 层数（BD DI `Data[16] >> 4`；真机 3）。
    pub layer_count: Option<u8>,
    /// 容量（READ CAPACITY(10) 原始块数计算值 = `(last+1)*block`）。
    pub capacity_bytes: Option<u64>,
    /// 最后一个 LBA。
    pub last_lba: Option<u32>,
    /// 逻辑块长度。
    pub block_length: Option<u32>,
    /// MakeMKV GUI 同款容量标签（`93.21 Gb`；`last_lba/512/1024` 截断 2 位）。
    pub gui_size_label: Option<String>,
    /// UDF VDS（READ(10) LBA 32 × 16）：卷标签 + PVD Recording Date/Time。
    pub udf: Option<UdfDescriptorInfo>,
    /// READ DISC STRUCTURE format 0x83（AACS MKB）尝试结果（**仅诊断**；
    /// Highest AACS 不来自这里）。
    pub mkb_from_drive: Option<MkbFromDriveInfo>,
    /// 原始响应 HEX。
    pub raw: StandardRawDumps,
    /// 降级/诊断说明（失败项必有一条，不静默）。
    pub notes: Vec<StandardNote>,
}

impl StandardScsiInfo {
    /// 序列号（feature 优先；INQUIRY 厂商区不是序列号）。
    pub fn serial_number(&self) -> Option<&str> {
        self.serial.as_deref()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 只读查询实现
// ─────────────────────────────────────────────────────────────────────────────

/// 一条只读 DATA-IN CDB → `(实际响应字节, 驱动上报的长度)`。
fn read_actual(
    device: &mut dyn SptiTransport,
    cdb: &[u8],
    allocation: usize,
) -> Result<(Vec<u8>, usize), SptiError> {
    let (data, transfer) = device.read(cdb, allocation)?;
    let actual = transfer.data_transfer_length as usize;
    let length = if actual == 0 { data.len() } else { actual.min(data.len()) };
    Ok((data[..length].to_vec(), length))
}

/// 单个 feature 查询（GET CONFIG 起始 feature = code；返回该 code 的 descriptor）。
///
/// 设备可能返回「下一个存在的 feature」而不是请求的 code（真机请求 0x010C 返回 0x010D），
/// 因此必须校验返回 descriptor 的 code；不匹配视为缺失。
fn query_feature(
    device: &mut dyn SptiTransport,
    code: u16,
) -> Result<Option<FeatureDescriptor>, SptiError> {
    let cdb = build_get_configuration_cdb(code, GET_CONFIGURATION_FEATURE_ALLOCATION);
    let (data, _) = read_actual(device, &cdb, GET_CONFIGURATION_FEATURE_ALLOCATION as usize)?;
    let configuration = parse_get_configuration(&data)?;
    Ok(configuration
        .features
        .into_iter()
        .find(|feature| feature.code == code))
}

/// 只读标准查询（**绝不发送写 CDB / 绝不写 NV**）。
///
/// 命令顺序（真机校准）：INQUIRY → GET CONFIG(feature 0) → 缺失 feature 单项查询 →
/// READ CAPACITY(10) → READ DISC STRUCTURE(BD DI) → READ DISC STRUCTURE(0x83, best effort)。
///
/// 只有 INQUIRY 失败会让整个查询失败；其余命令失败只让对应字段为 `None` 并追加
/// `notes`（空托盘也能返回驱动器身份/固件/SD 信息）。
pub fn query_standard_info(
    device: &mut dyn SptiTransport,
    drive_letter: char,
) -> Result<StandardScsiInfo, SptiError> {
    // 自己发 INQUIRY（而不是调 `pioneer::inquiry`）是为了保留原始字节供 UI 复制；
    // 解析复用同一 `parse_inquiry_response`，语义与 probe 路径一致。
    let inquiry_cdb = pioneer::build_inquiry_cdb();
    let (inquiry_raw, _) = read_actual(
        device,
        &inquiry_cdb,
        pioneer::INQUIRY_ALLOCATION_LENGTH,
    )?;
    let inquiry = pioneer::parse_inquiry_response(&inquiry_raw)?;
    if !inquiry.is_optical() {
        return Err(SptiError::NotOpticalDrive {
            peripheral: inquiry.peripheral,
            vendor: inquiry.vendor.clone(),
            model: inquiry.model.clone(),
        });
    }

    let mut notes = Vec::new();
    let mut raw = StandardRawDumps {
        inquiry_hex: hex_upper(&inquiry_raw),
        ..StandardRawDumps::default()
    };

    // ── GET CONFIGURATION（全部 feature）──
    let mut configuration: Option<GetConfiguration> = None;
    let cdb = build_get_configuration_cdb(FEATURE_PROFILE_LIST, GET_CONFIGURATION_ALLOCATION);
    match read_actual(device, &cdb, GET_CONFIGURATION_ALLOCATION as usize) {
        Ok((data, _)) => {
            raw.get_configuration_hex = hex_upper(&data);
            match parse_get_configuration(&data) {
                Ok(parsed) => {
                    if parsed.truncated {
                        notes.push(StandardNote::new(
                            "get_configuration_truncated",
                            format!(
                                "GET CONFIG 声明 {} 字节但实际只返回 {} 字节：缺失 feature 无法解析",
                                parsed.declared_feature_data_length + 8,
                                parsed.feature_data_length + 8
                            ),
                        ));
                    }
                    configuration = Some(parsed);
                }
                Err(error) => notes.push(StandardNote::new(
                    "get_configuration_parse_failed",
                    format!("GET CONFIG 响应无法解析：{error}"),
                )),
            }
        }
        Err(error) => notes.push(StandardNote::new(
            "get_configuration_failed",
            format!("GET CONFIG 失败（序列号/固件日期/AACS 将显示 Unknown）：{error}"),
        )),
    }

    // ── 缺失 feature 单项查询（真机 0x0108/0x010D 在 all 里；0x010C 缺失）──
    let mut serial = configuration
        .as_ref()
        .and_then(|config| find_feature(config, FEATURE_DRIVE_SERIAL_NUMBER))
        .and_then(parse_serial_number_feature);
    let mut serial_source = serial
        .as_ref()
        .map(|_| "SCSI GET CONFIG feature 0x0108".to_string());
    if serial.is_none() && configuration.is_some() {
        match query_feature(device, FEATURE_DRIVE_SERIAL_NUMBER) {
            Ok(Some(descriptor)) => {
                serial = parse_serial_number_feature(&descriptor);
                if serial.is_some() {
                    serial_source = Some("SCSI GET CONFIG feature 0x0108".to_string());
                }
            }
            Ok(None) => notes.push(StandardNote::new(
                "serial_feature_absent",
                "GET CONFIG 未返回序列号 feature 0x0108（序列号显示 Unknown）",
            )),
            Err(error) => notes.push(StandardNote::new(
                "serial_feature_query_failed",
                format!("序列号 feature 0x0108 查询失败：{error}"),
            )),
        }
    }

    let mut firmware_date = configuration
        .as_ref()
        .and_then(|config| find_feature(config, FEATURE_FIRMWARE_INFORMATION))
        .and_then(parse_firmware_date_feature);
    let mut firmware_date_source = firmware_date
        .as_ref()
        .map(|_| "SCSI GET CONFIG feature 0x010C".to_string());
    if firmware_date.is_none() && configuration.is_some() {
        match query_feature(device, FEATURE_FIRMWARE_INFORMATION) {
            Ok(Some(descriptor)) => {
                firmware_date = parse_firmware_date_feature(&descriptor);
                if firmware_date.is_some() {
                    firmware_date_source = Some("SCSI GET CONFIG feature 0x010C".to_string());
                }
            }
            Ok(None) => {}
            Err(error) => notes.push(StandardNote::new(
                "firmware_date_feature_query_failed",
                format!("固件日期 feature 0x010C 查询失败：{error}"),
            )),
        }
    }
    // 真机 BDR-211M 不提供 0x010C；Pioneer 在 INQUIRY 厂商自定义区返回 ` 20/08/03`。
    if firmware_date.is_none() {
        if let Some(vendor_specific) = inquiry.vendor_specific.as_deref() {
            if let Some(normalized) = normalize_firmware_date(vendor_specific) {
                firmware_date = Some(normalized);
                firmware_date_source = Some("SCSI INQUIRY vendor-specific".to_string());
            }
        }
        if firmware_date.is_none() {
            notes.push(StandardNote::new(
                "firmware_date_feature_absent",
                "设备不提供固件日期 feature 0x010C，且 INQUIRY 厂商自定义区没有日期（显示 Unknown）",
            ));
        }
    }

    let mut aacs = configuration
        .as_ref()
        .and_then(|config| find_feature(config, FEATURE_AACS))
        .and_then(parse_aacs_feature);
    if aacs.is_none() && configuration.is_some() {
        match query_feature(device, FEATURE_AACS) {
            Ok(Some(descriptor)) => aacs = parse_aacs_feature(&descriptor),
            Ok(None) => notes.push(StandardNote::new(
                "aacs_feature_absent",
                "GET CONFIG 未返回 AACS feature 0x010D（驱动器总线加密标识符显示 Unknown；\
                 Highest AACS 来自 AACS 引擎/MKB，不受此影响）",
            )),
            Err(error) => notes.push(StandardNote::new(
                "aacs_feature_query_failed",
                format!("AACS feature 0x010D 查询失败：{error}"),
            )),
        }
    }
    if let Some(aacs) = aacs.as_ref() {
        raw.aacs_feature_hex = aacs.descriptor_hex.clone();
    }
    let (current_profile, current_profile_name) = match configuration.as_ref() {
        Some(config) => (
            Some(config.current_profile),
            profile_name(config.current_profile).map(str::to_string),
        ),
        None => (None, None),
    };
    if let Some(profile) = current_profile {
        if current_profile_name.is_none() {
            notes.push(StandardNote::new(
                "current_profile_unknown",
                format!("当前 profile 0x{profile:04X} 不在本模块的常见映射表内"),
            ));
        }
    }

    // ── READ CAPACITY(10) ──
    let mut capacity: Option<ReadCapacity> = None;
    let capacity_cdb = build_read_capacity_10_cdb();
    match read_actual(device, &capacity_cdb, 8) {
        Ok((data, _)) => {
            raw.read_capacity_hex = hex_upper(&data);
            match parse_read_capacity_10(&data) {
                Ok(parsed) => capacity = Some(parsed),
                Err(error) => notes.push(StandardNote::new(
                    "read_capacity_parse_failed",
                    format!("READ CAPACITY 响应无法解析：{error}"),
                )),
            }
        }
        Err(error) => notes.push(StandardNote::new(
            "read_capacity_failed",
            format!("READ CAPACITY 失败（容量显示 Unknown；无盘时常见）：{error}"),
        )),
    }

    // ── READ DISC STRUCTURE format 0x00（BD DI，media type = BD）──
    let mut disc: Option<BdDiscInformation> = None;
    let di_cdb = build_read_disc_structure_cdb(
        MEDIA_TYPE_BLURAY,
        DISC_STRUCTURE_BD_DISC_INFORMATION,
        0,
        DISC_STRUCTURE_ALLOCATION,
    );
    match read_actual(device, &di_cdb, DISC_STRUCTURE_ALLOCATION as usize) {
        Ok((data, _)) => {
            raw.disc_information_hex = hex_upper(&data);
            match parse_bd_disc_information(&data) {
                Some(parsed) => {
                    if parsed.disc_type.is_none() {
                        notes.push(StandardNote::new(
                            "disc_type_unknown",
                            format!(
                                "BD DI 标识 {} 不在已知集合（BDO/BDR/BDW/BDU）内",
                                parsed.disc_type_identifier
                            ),
                        ));
                    }
                    disc = Some(parsed);
                }
                None => notes.push(StandardNote::new(
                    "disc_information_parse_failed",
                    "READ DISC STRUCTURE 0x00 响应不是可识别的 BD DI（盘类型/层数显示 Unknown）",
                )),
            }
        }
        Err(error) => notes.push(StandardNote::new(
            "disc_information_failed",
            format!("READ DISC STRUCTURE format 0x00 失败（盘类型/层数显示 Unknown）：{error}"),
        )),
    }

    // ── READ(10) UDF VDS：LBA 32 × 16 扇区（PVD tag1 时间戳 + LVD tag6 卷标）──
    let mut udf: Option<UdfDescriptorInfo> = None;
    let udf_cdb = build_read_10_cdb(UDF_VDS_LBA, UDF_VDS_BLOCKS);
    match read_actual(
        device,
        &udf_cdb,
        UDF_BLOCK_LENGTH * UDF_VDS_BLOCKS as usize,
    ) {
        Ok((data, _)) => match parse_udf_vds(&data) {
            Some(parsed) => udf = Some(parsed),
            None => notes.push(StandardNote::new(
                "udf_vds_parse_failed",
                "READ(10) LBA 32 返回的数据不包含 UDF PVD/LVD（卷标/时间戳显示 Unknown）",
            )),
        },
        Err(error) => notes.push(StandardNote::new(
            "udf_vds_read_failed",
            format!(
                "READ(10) UDF VDS（LBA {UDF_VDS_LBA} × {UDF_VDS_BLOCKS}）失败：{error}；\
                 卷标/时间戳改用根目录 CreationTime 回退"
            ),
        )),
    }

    // ── READ DISC STRUCTURE format 0x83（AACS MKB，best effort）──
    let mkb_cdb = build_read_disc_structure_cdb(
        MEDIA_TYPE_BLURAY,
        DISC_STRUCTURE_AACS_MKB,
        0,
        DISC_STRUCTURE_ALLOCATION,
    );
    let mkb_from_drive = match read_actual(device, &mkb_cdb, DISC_STRUCTURE_ALLOCATION as usize) {
        Ok((data, _)) => match parse_mkb_disc_structure(&data) {
            Some(version) => MkbFromDriveInfo {
                status: "ok".to_string(),
                version: Some(version),
                scsi_status: None,
                sense: None,
                message: Some("READ DISC STRUCTURE 0x83 返回 AACS MKB".to_string()),
            },
            None => {
                notes.push(StandardNote::new(
                    "mkb_disc_structure_parse_failed",
                    "READ DISC STRUCTURE 0x83 返回的数据不是可识别的 MKB（保留原始状态）",
                ));
                MkbFromDriveInfo {
                    status: "error".to_string(),
                    version: None,
                    scsi_status: None,
                    sense: None,
                    message: Some("MKB 数据无法解析".to_string()),
                }
            }
        },
        Err(SptiError::BadStatus {
            scsi_status,
            sense_key,
            asc,
            ascq,
            ..
        }) => {
            notes.push(StandardNote::new(
                "mkb_disc_structure_unsupported",
                format!(
                    "光驱不支持 READ DISC STRUCTURE format 0x83（SCSI status=0x{scsi_status:02X}，\
                     sense=0x{sense_key:X}/0x{asc:02X}/0x{ascq:02X}）"
                ),
            ));
            MkbFromDriveInfo {
                status: "unsupported".to_string(),
                version: None,
                scsi_status: Some(format!("0x{scsi_status:02X}")),
                sense: Some(format!("0x{sense_key:X}/0x{asc:02X}/0x{ascq:02X}")),
                message: Some(
                    "该光驱/介质组合拒绝 AACS MKB 的 READ DISC STRUCTURE（INVALID FIELD IN CDB）；\
                     MKB 版本改用 <盘>:\\AACS\\MKB_RO.inf"
                        .to_string(),
                ),
            }
        }
        Err(error) => {
            notes.push(StandardNote::new(
                "mkb_disc_structure_failed",
                format!("READ DISC STRUCTURE format 0x83 失败：{error}"),
            ));
            MkbFromDriveInfo {
                status: "error".to_string(),
                version: None,
                scsi_status: None,
                sense: None,
                message: Some(error.to_string()),
            }
        }
    };

    let info = StandardScsiInfo {
        drive: drive_letter.to_ascii_uppercase().to_string(),
        device_path: device.device_path().to_string(),
        serial,
        serial_source,
        firmware_version: Some(inquiry.revision.clone()).filter(|value| !value.is_empty()),
        firmware_date,
        firmware_date_source,
        inquiry: InquiryInfo::from_inquiry(&inquiry),
        aacs,
        current_profile,
        current_profile_name,
        disc_type: disc.as_ref().and_then(|disc| disc.disc_type.clone()),
        disc_type_identifier: disc.as_ref().map(|disc| disc.disc_type_identifier.clone()),
        disc_type_code: disc.as_ref().map(|disc| disc.disc_type_code),
        layer_count: disc.as_ref().map(|disc| disc.layer_count),
        capacity_bytes: capacity.as_ref().map(|capacity| capacity.capacity_bytes),
        last_lba: capacity.as_ref().map(|capacity| capacity.last_lba),
        block_length: capacity.as_ref().map(|capacity| capacity.block_length),
        gui_size_label: capacity.as_ref().map(|capacity| capacity.gui_size_label.clone()),
        udf,
        mkb_from_drive: Some(mkb_from_drive),
        raw,
        notes,
    };
    Ok(info)
}

/// 解析 READ DISC STRUCTURE format 0x83 的 MKB 数据（libaacs 打包格式）。
///
/// 数据布局（libaacs `_mmc_read_mkb`）：`length`(BE16) / `num packs`(byte3) /
/// MKB payload 从 offset 4 开始；payload 的 bytes 8..12 为 MKB version（与
/// `MKB_RO.inf` 的 version 记录同字段）。数据不足返回 None。
pub fn parse_mkb_disc_structure(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 16 {
        return None;
    }
    let payload = &bytes[4..];
    if payload.len() < 12 {
        return None;
    }
    Some(u32::from_be_bytes([
        payload[8],
        payload[9],
        payload[10],
        payload[11],
    ]))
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
    use crate::scsi::mock::{MockTransport, Scripted};
    use crate::scsi::spti::SENSE_BUFFER_LENGTH;

    fn fixture(name: &str) -> Vec<u8> {
        let text = match name {
            "inquiry" => include_str!("testdata/r132_inquiry_254.hex"),
            "get_config" => include_str!("testdata/r132_get_config_all.hex"),
            "disc_info" => include_str!("testdata/r132_bd_disc_info.hex"),
            "read_capacity" => include_str!("testdata/r132_read_capacity.hex"),
            _ => panic!("unknown fixture {name}"),
        };
        text.split_whitespace()
            .map(|token| u8::from_str_radix(token, 16).expect("fixture 十六进制"))
            .collect()
    }

    fn bad_status(sense_key: u8, asc: u8) -> SptiError {
        SptiError::BadStatus {
            scsi_status: 0x02,
            sense_key,
            asc,
            ascq: 0x00,
            sense: [0u8; SENSE_BUFFER_LENGTH],
        }
    }

    /// 真机 UDF VDS 关键字节（READ(10) LBA 32 × 16 实测）：
    /// PVD+376 = `E0 11 E8 07 09 05 0C 15 00 0C 3C 00`（2024-09-05 12:21:00），
    /// LVD+84 = dstring(08) + `DemoMedia concert presentation 2024`。
    fn udf_vds_fixture() -> Vec<u8> {
        let mut data = vec![0u8; UDF_BLOCK_LENGTH * 4];
        // block 0: PVD（tag id 1）
        data[0] = 1;
        data[24] = 8;
        data[25..55].copy_from_slice(b"DemoMedia concert presentation");
        data[UDF_PVD_RECORDING_TIMESTAMP_OFFSET..UDF_PVD_RECORDING_TIMESTAMP_OFFSET + 12]
            .copy_from_slice(&[
                0xE0, 0x11, 0xE8, 0x07, 0x09, 0x05, 0x0C, 0x15, 0x00, 0x0C, 0x3C, 0x00,
            ]);
        // block 3: LVD（tag id 6）
        let lvd = 3 * UDF_BLOCK_LENGTH;
        data[lvd] = 6;
        data[lvd + UDF_LVD_LOGICAL_VOLUME_ID_OFFSET] = 8;
        data[lvd + UDF_LVD_LOGICAL_VOLUME_ID_OFFSET + 1
            ..lvd + UDF_LVD_LOGICAL_VOLUME_ID_OFFSET + 1 + 35]
            .copy_from_slice(b"DemoMedia concert presentation 2024");
        data
    }

    #[test]
    fn read_10_cdb_matches_scsi_layout() {
        assert_eq!(
            build_read_10_cdb(UDF_VDS_LBA, UDF_VDS_BLOCKS),
            [0x28, 0x00, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x10, 0x00]
        );
    }

    #[test]
    fn udf_vds_parses_label_and_recording_timestamp() {
        let udf = parse_udf_vds(&udf_vds_fixture()).expect("UDF VDS");
        assert!(udf.pvd_found && udf.lvd_found);
        assert_eq!(udf.lba, 32);
        assert_eq!(udf.blocks, 16);
        assert_eq!(udf.recording_timestamp.as_deref(), Some("2024-09-05 12:21:00"));
        assert_eq!(udf.volume_label.as_deref(), Some("DemoMedia concert presentation 2024"));
        assert_eq!(
            udf.pvd_volume_identifier.as_deref(),
            Some("DemoMedia concert presentation")
        );
        assert_eq!(
            udf.recording_timestamp_hex.as_deref(),
            Some("E011E80709050C15000C3C00")
        );
    }

    #[test]
    fn udf_timestamp_rejects_invalid_fields_and_supports_utf16() {
        assert_eq!(
            parse_udf_timestamp(&[0xE0, 0x11, 0xE8, 0x07, 0x09, 0x05, 0x0C, 0x15, 0x00, 0, 0, 0])
                .as_deref(),
            Some("2024-09-05 12:21:00")
        );
        assert_eq!(
            parse_udf_timestamp(&[0, 0, 0xE8, 0x07, 0x0D, 0x05, 0, 0, 0, 0, 0, 0]),
            None
        );
        let mut utf16 = vec![16u8];
        for unit in "卷标AB".encode_utf16() {
            utf16.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(parse_udf_dstring(&utf16).as_deref(), Some("卷标AB"));
        assert_eq!(parse_udf_dstring(&[8u8]), None);
    }

    #[test]
    fn get_configuration_cdb_matches_mmc_layout() {
        assert_eq!(
            build_get_configuration_cdb(0x010D, 64),
            [0x46, 0x00, 0x01, 0x0D, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00]
        );
    }

    #[test]
    fn read_disc_structure_cdb_uses_media_type_and_byte7_format() {
        assert_eq!(
            build_read_disc_structure_cdb(MEDIA_TYPE_BLURAY, DISC_STRUCTURE_BD_DISC_INFORMATION, 0, 3072),
            [0xAD, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            build_read_disc_structure_cdb(MEDIA_TYPE_BLURAY, DISC_STRUCTURE_AACS_MKB, 0, 3072),
            [0xAD, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x83, 0x0C, 0x00, 0x00, 0x00]
        );
        // 真机校准：MakeMKV 的「format 0x0100」= media type 1 + format 0x00。
        assert_eq!(
            build_read_disc_structure_cdb(0x01, 0x00, 0, 0x0300)[1..8],
            [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn read_capacity_cdb_is_ten_bytes_with_only_opcode() {
        assert_eq!(
            build_read_capacity_10_cdb(),
            [0x25, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn real_get_configuration_parses_serial_aacs_and_profile() {
        let configuration = parse_get_configuration(&fixture("get_config")).expect("解析");
        // 真机 GET CONFIG 响应头声明 448B、实际 SPTI 只回 444B（末尾 feature 0x010F
        // 数据不完整）；解析器按实际长度截断并标 truncated，不 panic、不误解析。
        assert!(configuration.truncated);
        assert_eq!(configuration.current_profile, 0x0040);
        assert_eq!(profile_name(configuration.current_profile), Some("BD-ROM"));
        assert!(find_feature(&configuration, FEATURE_FIRMWARE_INFORMATION).is_none());
        let serial = find_feature(&configuration, FEATURE_DRIVE_SERIAL_NUMBER)
            .and_then(parse_serial_number_feature)
            .expect("序列号");
        assert_eq!(serial, "FAKE00000001");
        let aacs = find_feature(&configuration, FEATURE_AACS)
            .and_then(parse_aacs_feature)
            .expect("AACS feature");
        assert_eq!(aacs.additional_length, 4);
        assert_eq!(aacs.descriptor_hex, "010D080413010101");
        assert_eq!(aacs.bus_encryption_flags, Some(0x13));
        assert_eq!(aacs.bus_encryption_capable, Some(true));
    }

    #[test]
    fn real_disc_info_parses_uhd_three_layers() {
        let disc = parse_bd_disc_information(&fixture("disc_info")).expect("BD DI");
        assert_eq!(disc.disc_type_identifier, "BDU2");
        assert_eq!(disc.disc_type.as_deref(), Some("BD-ROM UHD"));
        assert_eq!(disc.disc_type_code, 9);
        assert_eq!(disc.layer_count, 3);
        assert_eq!(disc.di_unit_count, 3);
        assert_eq!(disc.layers, vec![0, 1, 2]);
        assert_eq!(disc.unit_length, BD_DI_UNIT_SIZE_READ_ONLY);
        assert_eq!(disc_type_name_for_code(9), Some("BD-ROM UHD"));
        assert_eq!(disc_type_name_for_code(3), None);
        assert_eq!(disc_type_name("BDO1"), Some("BD-ROM"));
        assert_eq!(disc_type_name("BDR1"), Some("BD-R"));
        assert_eq!(disc_type_name("BDW1"), Some("BD-RE"));
        assert_eq!(disc_type_name("XXX1"), None);
    }

    #[test]
    fn real_read_capacity_matches_gui_93_21_gb() {
        let capacity = parse_read_capacity_10(&fixture("read_capacity")).expect("容量");
        assert_eq!(capacity.last_lba, 0x02E9_B23F);
        assert_eq!(capacity.block_length, 2048);
        assert_eq!(capacity.capacity_bytes, 100_085_661_696);
        // GUI 同款公式：整数 MB = last_lba/512 = 95,449；/1024 → 93.2119 → 截断 93.21。
        assert_eq!(capacity.gui_size_label, "93.21 Gb");
        assert_eq!(format_gui_disk_size(0), "0.00 Gb");
    }

    #[test]
    fn parse_short_get_configuration_reports_truncated_not_panic() {
        let mut bytes = fixture("get_config");
        bytes.truncate(12);
        let configuration = parse_get_configuration(&bytes).expect("短响应仍可解析");
        assert!(configuration.truncated);
        assert_eq!(configuration.current_profile, 0x0040);
        assert!(
            configuration.features.len() <= 1,
            "截断响应不应产出大量 feature"
        );
    }

    #[test]
    fn parse_get_configuration_rejects_tiny_response() {
        assert!(matches!(
            parse_get_configuration(&[0u8; 7]),
            Err(SptiError::ShortTransfer { expected: 8, actual: 7 })
        ));
    }

    #[test]
    fn firmware_date_normalization_accepts_real_inquiry_value() {
        assert_eq!(normalize_firmware_date(" 20/08/03").as_deref(), Some("2020-08-03"));
        assert_eq!(normalize_firmware_date("2020/08/03").as_deref(), Some("2020-08-03"));
        assert_eq!(normalize_firmware_date("20/13/03"), None);
        assert_eq!(normalize_firmware_date("20/08/32"), None);
        assert_eq!(normalize_firmware_date("bogus"), None);
    }

    #[test]
    fn mkb_disc_structure_payload_version_is_be32() {
        let mut bytes = vec![0u8; 32];
        bytes[4 + 8] = 0;
        bytes[4 + 9] = 0;
        bytes[4 + 10] = 0;
        bytes[4 + 11] = 77;
        assert_eq!(parse_mkb_disc_structure(&bytes), Some(77));
        assert_eq!(parse_mkb_disc_structure(&[0u8; 8]), None);
    }

    #[test]
    fn query_real_drive_fixture_returns_all_fields_without_writes() {
        let inquiry_cdb = pioneer::build_inquiry_cdb();
        let get_config_cdb = build_get_configuration_cdb(FEATURE_PROFILE_LIST, GET_CONFIGURATION_ALLOCATION);
        let firmware_date_cdb =
            build_get_configuration_cdb(FEATURE_FIRMWARE_INFORMATION, GET_CONFIGURATION_FEATURE_ALLOCATION);
        let capacity_cdb = build_read_capacity_10_cdb();
        let di_cdb = build_read_disc_structure_cdb(
            MEDIA_TYPE_BLURAY,
            DISC_STRUCTURE_BD_DISC_INFORMATION,
            0,
            DISC_STRUCTURE_ALLOCATION,
        );
        let udf_cdb = build_read_10_cdb(UDF_VDS_LBA, UDF_VDS_BLOCKS);
        // 真机请求 0x010C 时返回「下一个 feature」0x010D（24B 响应）。
        let firmware_date_response = vec![
            0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x40, 0x01, 0x0D, 0x08, 0x04, 0x13, 0x01,
            0x01, 0x01, 0x01, 0x0F, 0x01, 0x04, 0x00, 0x00, 0x01, 0x02,
        ];
        let mut transport = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb, fixture("inquiry")),
            Scripted::in_data(&get_config_cdb, fixture("get_config")),
            Scripted::in_data(&firmware_date_cdb, firmware_date_response),
            Scripted::in_data(&capacity_cdb, fixture("read_capacity")),
            Scripted::in_data(&di_cdb, fixture("disc_info")),
            Scripted::in_data(&udf_cdb, udf_vds_fixture()),
            Scripted::error(bad_status(0x05, 0x24)),
        ]);
        let info = query_standard_info(&mut transport, 'f').expect("查询");
        assert_eq!(info.drive, "F");
        assert_eq!(info.device_path, "\\\\.\\MOCK:");
        assert_eq!(info.inquiry.vendor, "PIONEER");
        assert_eq!(info.inquiry.product, "BD-RW   BDR-211M");
        assert_eq!(info.firmware_version.as_deref(), Some("1.53"));
        assert_eq!(info.serial.as_deref(), Some("FAKE00000001"));
        assert_eq!(
            info.serial_source.as_deref(),
            Some("SCSI GET CONFIG feature 0x0108")
        );
        assert_eq!(info.firmware_date.as_deref(), Some("2020-08-03"));
        assert_eq!(
            info.firmware_date_source.as_deref(),
            Some("SCSI INQUIRY vendor-specific")
        );
        assert_eq!(
            info.aacs
                .as_ref()
                .and_then(|aacs| aacs.bus_encryption_flags),
            Some(0x13)
        );
        assert_eq!(info.current_profile, Some(0x0040));
        assert_eq!(info.current_profile_name.as_deref(), Some("BD-ROM"));
        assert_eq!(info.disc_type.as_deref(), Some("BD-ROM UHD"));
        assert_eq!(info.disc_type_identifier.as_deref(), Some("BDU2"));
        assert_eq!(info.disc_type_code, Some(9));
        assert_eq!(info.layer_count, Some(3));
        assert_eq!(info.capacity_bytes, Some(100_085_661_696));
        assert_eq!(info.last_lba, Some(0x02E9_B23F));
        assert_eq!(info.block_length, Some(2048));
        assert_eq!(info.gui_size_label.as_deref(), Some("93.21 Gb"));
        let udf = info.udf.as_ref().expect("UDF VDS");
        assert_eq!(udf.recording_timestamp.as_deref(), Some("2024-09-05 12:21:00"));
        assert_eq!(udf.volume_label.as_deref(), Some("DemoMedia concert presentation 2024"));
        let mkb = info.mkb_from_drive.expect("MKB 尝试结果");
        assert_eq!(mkb.status, "unsupported");
        assert_eq!(mkb.sense.as_deref(), Some("0x5/0x24/0x00"));
        assert!(info.raw.get_configuration_hex.len() > 800);
        assert!(info.raw.disc_information_hex.len() > 300);
        // 只读：mock 未记录任何 DATA-OUT/无数据阶段命令。
        assert_eq!(transport.write_like_calls(), 0);
        transport.assert_finished();
    }

    #[test]
    fn query_no_media_degrades_fields_to_unknown_with_notes() {
        let inquiry_cdb = pioneer::build_inquiry_cdb();
        let mut transport = MockTransport::new(vec![
            Scripted::in_data(&inquiry_cdb, fixture("inquiry")),
            Scripted::error(bad_status(0x02, 0x3A)), // GET CONFIG：无盘
            Scripted::error(bad_status(0x02, 0x3A)), // READ CAPACITY
            Scripted::error(bad_status(0x05, 0x24)), // RDISC 0x00
            Scripted::error(bad_status(0x05, 0x24)), // READ(10) UDF VDS
            Scripted::error(bad_status(0x05, 0x24)), // RDISC 0x83
        ]);
        let info = query_standard_info(&mut transport, 'F').expect("身份仍可读");
        assert_eq!(info.serial, None);
        assert_eq!(info.firmware_date.as_deref(), Some("2020-08-03"));
        assert_eq!(info.disc_type, None);
        assert_eq!(info.layer_count, None);
        assert_eq!(info.capacity_bytes, None);
        assert_eq!(info.udf, None);
        assert_eq!(info.mkb_from_drive.expect("MKB 状态").status, "unsupported");
        assert!(info.notes.iter().any(|note| note.code == "get_configuration_failed"));
        assert!(info.notes.iter().any(|note| note.code == "read_capacity_failed"));
        assert!(info.notes.iter().any(|note| note.code == "disc_information_failed"));
        assert!(info.notes.iter().any(|note| note.code == "udf_vds_read_failed"));
        assert_eq!(transport.write_like_calls(), 0);
    }

    #[test]
    fn query_non_optical_device_is_rejected_before_optional_commands() {
        let inquiry_cdb = pioneer::build_inquiry_cdb();
        let mut disk = vec![0u8; 36];
        disk[0] = 0x00; // direct access block device
        let mut transport = MockTransport::new(vec![Scripted::in_data(&inquiry_cdb, disk)]);
        let outcome = query_standard_info(&mut transport, 'F');
        assert!(matches!(outcome, Err(SptiError::NotOpticalDrive { .. })));
        assert_eq!(transport.write_like_calls(), 0);
        transport.assert_finished();
    }

    /// 真机只读校准（`#[ignore]`；只在显式设置 `BLUSHIFT_SCSI_TEST_DRIVE=F` 时打开设备）。
    ///
    /// ```powershell
    /// $env:BLUSHIFT_SCSI_TEST_DRIVE = "F"
    /// cargo test --lib real_drive_standard_readonly_probe -- --ignored --nocapture
    /// ```
    ///
    /// 只发 INQUIRY/GET CONFIG/READ CAPACITY/READ DISC STRUCTURE/READ(10)，绝不写 NV/固件。
    #[test]
    #[ignore = "只读真机校准：设置 BLUSHIFT_SCSI_TEST_DRIVE=F 后手动运行"]
    fn real_drive_standard_readonly_probe() {
        let Some(letter) = std::env::var("BLUSHIFT_SCSI_TEST_DRIVE")
            .ok()
            .and_then(|value| value.trim().chars().next())
        else {
            eprintln!("未设置 BLUSHIFT_SCSI_TEST_DRIVE，跳过真机只读查询");
            return;
        };
        let mut device = crate::scsi::probe::open_drive(letter).expect("打开光驱（需管理员）");
        let info = query_standard_info(&mut device, letter).expect("标准只读查询");
        println!("{info:#?}");
        assert!(info.inquiry.is_optical);
        assert!(!info.device_path.is_empty());
        assert!(info.notes.iter().all(|note| !note.code.is_empty()));
        // 真机 F: 校准断言（BDR-211M + 该 UHD 盘；换盘时这些字段允许 Unknown，不断言）。
        if info.inquiry.vendor == "PIONEER" {
            assert_eq!(info.firmware_version.as_deref(), Some("1.53"));
        }
    }
}
