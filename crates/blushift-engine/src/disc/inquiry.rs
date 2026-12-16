//! SCSI `INQUIRY (0x12)` 响应解析（**纯函数**；M1 SPTI 后端复用，本任务不做设备调用）。
//!
//! 用途（双保险）：
//! - 诊断页展示光驱厂商/型号/固件（如 PIONEER BD-RW BDR-211M fw 1.53）；
//! - MakeMKV `DRV` 行只有 drive 字符串（如 `BD-RE PIONEER BD-RW   BDR-211M 1.53 ...`）时，
//!   用 INQUIRY 的 vendor/product 做匹配，把「盘符 ↔ disc index」映射得可靠（实测：
//!   `DRV:0,0,999,0,"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001","","F:"`）。
//!   **盘符映射的主校验始终是 `DRV` 第 7 字段的盘符**；INQUIRY 匹配只是第二重校验
//!   （多驱时再用 [`InquiryData::revision_matches`] 消歧，序列号走 VPD 0x80，见 `scsi::pioneer`）。
//!
//! 标准 INQUIRY 响应（SPC-4，至少 36 字节）：
//! | 偏移 | 长度 | 含义 |
//! |---|---|---|
//! | 0 | 1 | 外设类型（0x05 = CD/DVD/BD 光驱） |
//! | 4 | 1 | Additional Length（相对偏移 4 的后续字节数） |
//! | 8 | 8 | Vendor Identification（空格右填充） |
//! | 16 | 16 | Product Identification（空格右填充） |
//! | 32 | 4 | Product Revision Level（固件版本） |
//! | 36 | 声明长度-36 | 厂商自定义区（SPC-4 vendor specific；**不是序列号**） |
//!
//! ## `Additional Length`（byte 4）语义（R19 审查 Blocking 修正）
//!
//! 按 SPC-4 §4.3.5.6/§6.4.2，`Additional Length` 表示设备**可提供的、byte 4 之后的剩余
//! 字节数**，不随调用方的 `Allocation Length` 缩小（真实 BDR-211M 在 36/96 字节分配长度下
//! 仍声明 254B：`bytes[4] = 249`）。因此本解析器：
//! - **不得**因 `5 + bytes[4] > bytes.len()` 判「传输被截断」（旧实现的 Bug）；
//! - 只要求实际响应 `bytes.len() >= 36` 且声明总长 `5 + bytes[4] >= 36`；
//! - 厂商区按 `min(5 + bytes[4], bytes.len())` 截取，Allocation Length 小于声明值时
//!   只丢弃未传回的扩展区，标准字段仍有效；
//! - 全 0 缓冲（`bytes[4] = 0` → 声明总长 5 < 36）视为无效响应拒绝。
//!
//! 解析实现**复用** [`crate::scsi::pioneer::parse_inquiry_response`]（单一实现，避免双份
//! 分叉）；本文件只补标准字段的可打印 ASCII 校验与 MakeMKV `DRV` 匹配逻辑。

/// 标准 INQUIRY 响应最小长度（不含 vendor-specific 扩展）。
pub const MIN_STANDARD_LENGTH: usize = crate::scsi::pioneer::MIN_INQUIRY_LENGTH;
/// INQUIRY 命令下发/返回的推荐缓冲（96B 足够标准字段与部分厂商区；BDR-211M 厂商区共 254B，
/// 缓冲小于声明长度**不影响**标准字段解析，见模块文档的 Additional Length 语义）。
pub const RECOMMENDED_BUFFER_LENGTH: usize = 96;
/// 光驱外设类型（Peripheral Device Type：0x05 = CD/DVD/BD）。
pub const PERIPHERAL_CDROM: u8 = 0x05;

/// 解析后的 INQUIRY 数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InquiryData {
    /// 外设类型（原始字节；0x05 表示光驱）。
    pub peripheral: u8,
    /// 厂商 ID（如 `"PIONEER"`）。
    pub vendor: String,
    /// 产品 ID（如 `"BD-RW   BDR-211M"`，保留制造商内嵌空格）。
    pub product: String,
    /// 固件版本（如 `"1.53"`）。
    pub revision: String,
    /// 厂商自定义区（`[36..min(5 + Additional Length, bytes.len())]`；SPC-4 vendor specific）。
    ///
    /// **不是序列号**！BDR-211M 返回 `" 20/08/03"`（trim 后 `20/08/03`），是固件日期。
    /// 标准序列号请用 VPD Page `0x80`（`scsi::pioneer::parse_vpd_serial_number`）。
    pub vendor_specific: Option<String>,
}

impl InquiryData {
    /// 折叠多余空白的型号（如 `"BD-RW BDR-211M"`；日志/UI 展示用）。
    pub fn model(&self) -> String {
        normalize_spaces(&self.product)
    }

    /// 展示名（`PIONEER BD-RW BDR-211M 1.53`；空字段不产生双空格）。
    pub fn display_name(&self) -> String {
        [
            normalize_spaces(&self.vendor),
            self.model(),
            normalize_spaces(&self.revision),
        ]
        .into_iter()
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
    }

    /// 是否光驱（外设类型 0x05；USB 桥接盒可能报告别的类型，M1 以实际实测为准）。
    pub fn is_optical(&self) -> bool {
        self.peripheral == PERIPHERAL_CDROM
    }

    /// 与 MakeMKV `DRV` 行 drive 字符串做**词边界**匹配。
    ///
    /// MakeMKV 的 drive 名形如 `BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001`：
    /// 没有稳定分隔符，因此按「空白/标点切词 + 忽略大小写」后，要求 vendor 与 product
    /// 都是 drive 词的**连续子序列**（不是裸子串包含）：
    /// - 修复前缀/型号歧义：`BDR-211` 不再命中 `BDR-211M`，`BLUE` 不再命中 `BLU`；
    /// - 多驱同型号时再用 [`Self::revision_matches`]（或 VPD 0x80 序列号）消歧；
    /// - 映射主校验仍是 `DRV` 第 7 字段盘符，本函数只做第二重校验。
    pub fn matches_makemkv_drive(&self, drive_name: &str) -> bool {
        let drive_tokens = tokenize(drive_name);
        let vendor_tokens = tokenize(&self.vendor);
        let product_tokens = tokenize(&self.model());
        !drive_tokens.is_empty()
            && !vendor_tokens.is_empty()
            && !product_tokens.is_empty()
            && contains_token_window(&drive_tokens, &vendor_tokens)
            && contains_token_window(&drive_tokens, &product_tokens)
    }

    /// 固件版本是否也匹配（多驱同型号消歧用）。
    ///
    /// `revision` 为空时返回 `true`（无信息，不能排除）；否则要求 revision 词序列出现在
    /// drive 名中（`1.53` 会按标点切词为 `1` + `53` 后连续匹配）。
    pub fn revision_matches(&self, drive_name: &str) -> bool {
        let revision_tokens = tokenize(&self.revision);
        if revision_tokens.is_empty() {
            return true;
        }
        contains_token_window(&tokenize(drive_name), &revision_tokens)
    }
}

/// INQUIRY 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InquiryError {
    /// 响应长度不足 36 字节（SPTI 传输被截断/失败）。
    TooShort { length: usize },
    /// `Additional Length` 声明总长不足 36 字节（全 0/驱动乱码的无效响应）。
    AdditionalLengthTooSmall { additional: u8 },
    /// 字段不是合法 ASCII（驱动返回乱码/非 SCSI 设备）。
    NonAscii { field: &'static str },
}

impl std::fmt::Display for InquiryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort { length } => write!(
                formatter,
                "INQUIRY 响应太短（{length} 字节 < 最小 {MIN_STANDARD_LENGTH}）"
            ),
            Self::AdditionalLengthTooSmall { additional } => write!(
                formatter,
                "INQUIRY Additional Length 非法（5 + {additional} < 最小 {MIN_STANDARD_LENGTH}，响应不可信）"
            ),
            Self::NonAscii { field } => write!(formatter, "INQUIRY 字段不是合法 ASCII: {field}"),
        }
    }
}

impl std::error::Error for InquiryError {}

/// 解析 SCSI INQUIRY 响应（纯函数）。
///
/// 语义见模块文档：`Additional Length` 是设备可提供的总剩余字节数，不随 Allocation Length
/// 缩小；实际响应 ≥ 36 且声明总长 ≥ 36 即有效，厂商区按两者较小值截取。
pub fn parse_inquiry_response(bytes: &[u8]) -> Result<InquiryData, InquiryError> {
    if bytes.len() < MIN_STANDARD_LENGTH {
        return Err(InquiryError::TooShort {
            length: bytes.len(),
        });
    }
    let additional = bytes[4];
    let declared_total = 5 + additional as usize;
    if declared_total < MIN_STANDARD_LENGTH {
        return Err(InquiryError::AdditionalLengthTooSmall { additional });
    }

    // 复用 SCSI 协议层的单一解析实现（标准字段 + 厂商区按 min 截取）。
    // 长度已在上面校验，理论上不会失败；保留映射以防底层规则变化。
    let parsed = crate::scsi::pioneer::parse_inquiry_response(bytes).map_err(|_| {
        InquiryError::TooShort {
            length: bytes.len(),
        }
    })?;

    // 标准字段必须是可打印 ASCII（底层解析用 lossy 文本，不能因此放过乱码设备）。
    validate_field_ascii(bytes, 8, 8, "vendor")?;
    validate_field_ascii(bytes, 16, 16, "product")?;
    validate_field_ascii(bytes, 32, 4, "revision")?;

    Ok(InquiryData {
        peripheral: parsed.peripheral,
        vendor: parsed.vendor,
        product: parsed.model,
        revision: parsed.revision,
        vendor_specific: parsed.vendor_specific,
    })
}

/// 校验固定偏移字段（截到首个 NUL 后）全部为可打印 ASCII；不构造字符串。
fn validate_field_ascii(
    bytes: &[u8],
    offset: usize,
    length: usize,
    field: &'static str,
) -> Result<(), InquiryError> {
    let slice = &bytes[offset..offset + length];
    let end = slice
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(slice.len());
    if !slice[..end].iter().all(|byte| (0x20..=0x7E).contains(byte)) {
        return Err(InquiryError::NonAscii { field });
    }
    Ok(())
}

/// 折叠连续空白、去掉首尾空白。
fn normalize_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// ASCII 词序列（按非字母数字切分 + 小写；用于 DRV 词边界匹配）。
fn tokenize(text: &str) -> Vec<String> {
    text.split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

/// `needle` 是否是 `haystack` 的连续子序列（词边界匹配，避免裸子串误命中）。
fn contains_token_window(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty()
        && needle.len() <= haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 实测的 PIONEER BD-RW BDR-211M fw 1.53 身份，按 SPC-4 字段布局构造的 36 字节响应
    /// （本测试是纯字节 fixture，不访问设备）。
    fn pioneer_response() -> Vec<u8> {
        let mut response = vec![0u8; 36];
        response[0] = 0x05; // CD/DVD/BD 光驱
        response[1] = 0x80; // RMB
        response[2] = 0x06; // SPC-4
        response[3] = 0x02;
        response[4] = (36 - 5) as u8; // Additional Length：后续 31 字节
        response[8..16].copy_from_slice(b"PIONEER ");
        response[16..32].copy_from_slice(b"BD-RW   BDR-211M");
        response[32..36].copy_from_slice(b"1.53");
        response
    }

    /// 真机 BDR-211M 254B 响应：`Additional Length = 249`（= 254 - 5），
    /// 厂商区 `[36..45] = " 20/08/03"`（固件日期，不是序列号）。
    fn pioneer_full_response() -> Vec<u8> {
        let mut response = vec![0u8; 254];
        response[..36].copy_from_slice(&pioneer_response());
        response[4] = (254 - 5) as u8; // 249
        response[36..45].copy_from_slice(b" 20/08/03");
        response
    }

    #[test]
    fn parses_real_pioneer_fixture() {
        let data = parse_inquiry_response(&pioneer_response()).unwrap();
        assert_eq!(data.peripheral, PERIPHERAL_CDROM);
        assert_eq!(data.vendor, "PIONEER");
        assert_eq!(data.product, "BD-RW   BDR-211M");
        assert_eq!(data.revision, "1.53");
        assert_eq!(data.model(), "BD-RW BDR-211M");
        assert_eq!(data.display_name(), "PIONEER BD-RW BDR-211M 1.53");
        assert!(data.is_optical());
        assert_eq!(data.vendor_specific, None);
    }

    #[test]
    fn accepts_254_declared_length_even_when_allocation_buffer_is_36_or_96() {
        // Blocking #1 回归：真实 BDR-211M 在 36/96 字节分配长度下仍声明 254B
        // （bytes[4] = 249），不得误报 Truncated。
        let full = pioneer_full_response();

        let parsed_36 = parse_inquiry_response(&full[..36]).expect("36B 响应必须接受");
        assert_eq!(parsed_36.vendor, "PIONEER");
        assert_eq!(parsed_36.revision, "1.53");
        assert_eq!(parsed_36.vendor_specific, None, "扩展区未传回时为空");

        let parsed_96 = parse_inquiry_response(&full[..96]).expect("96B 响应必须接受");
        assert_eq!(parsed_96.vendor, "PIONEER");
        assert_eq!(
            parsed_96.vendor_specific.as_deref(),
            Some("20/08/03"),
            "扩展区按 min(声明长度, 实际长度) 读取"
        );

        let parsed_full = parse_inquiry_response(&full).expect("254B 响应必须接受");
        assert_eq!(
            parsed_full.vendor_specific.as_deref(),
            Some("20/08/03"),
            "厂商区是固件日期，不是序列号"
        );
        // 与 scsi 协议层的单一解析实现一致（Minor #1：不再双份分叉）。
        let canonical = crate::scsi::pioneer::parse_inquiry_response(&full).unwrap();
        assert_eq!(parsed_full.vendor_specific, canonical.vendor_specific);
        assert_eq!(parsed_full.vendor, canonical.vendor);
        assert_eq!(parsed_full.product, canonical.model);
    }

    #[test]
    fn tolerance_for_longer_responses_and_nul_padding() {
        // 部分光驱返回 48 字节（含 vendor-specific 扩展）；Additional Length 按 48 字节填写。
        let mut response = pioneer_response();
        response.extend_from_slice(&[0u8; 12]);
        response[4] = 43; // 5 + 43 = 48
        assert!(parse_inquiry_response(&response).is_ok());

        // NUL 右填充也要能解析（部分桥接盒）。
        let mut nul_padded = vec![0u8; 36];
        nul_padded[0] = 0x05;
        nul_padded[4] = 31;
        nul_padded[8..16].copy_from_slice(b"HL-DT-ST");
        nul_padded[16..32].copy_from_slice(b"BD-RE  WH16NS60 ");
        nul_padded[32..36].copy_from_slice(b"1.02");
        let data = parse_inquiry_response(&nul_padded).unwrap();
        assert_eq!(data.vendor, "HL-DT-ST");
        assert_eq!(data.model(), "BD-RE WH16NS60");
    }

    #[test]
    fn rejects_short_zero_declared_and_non_ascii() {
        let response = pioneer_response();
        assert_eq!(
            parse_inquiry_response(&response[..20]).unwrap_err(),
            InquiryError::TooShort { length: 20 }
        );

        // 36B 全 0 缓冲：声明总长 5 < 36 → 无效响应（旧实现会放行）。
        let all_zero = vec![0u8; 36];
        assert_eq!(
            parse_inquiry_response(&all_zero).unwrap_err(),
            InquiryError::AdditionalLengthTooSmall { additional: 0 }
        );

        // 声明总长 25 < 36 同样拒绝。
        let mut too_small = response.clone();
        too_small[4] = 20;
        assert_eq!(
            parse_inquiry_response(&too_small).unwrap_err(),
            InquiryError::AdditionalLengthTooSmall { additional: 20 }
        );

        let mut bad_ascii = response;
        bad_ascii[8] = 0xFF;
        assert_eq!(
            parse_inquiry_response(&bad_ascii).unwrap_err(),
            InquiryError::NonAscii { field: "vendor" }
        );
    }

    #[test]
    fn display_name_skips_empty_segments() {
        let mut response = pioneer_response();
        response[16..32].copy_from_slice(b"                "); // product 全空格
        let data = parse_inquiry_response(&response).unwrap();
        assert_eq!(data.model(), "");
        assert_eq!(data.display_name(), "PIONEER 1.53");
        assert!(!data.display_name().contains("  "));
    }

    #[test]
    fn matches_makemkv_drv_drive_name_with_word_boundaries() {
        let data = parse_inquiry_response(&pioneer_response()).unwrap();
        let real_drv_name = "BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001";
        assert!(data.matches_makemkv_drive(real_drv_name));
        // 大小写/多余空格/标点不影响词边界匹配。
        assert!(data.matches_makemkv_drive("bd-re pioneer  bd-rw bdr-211m 1.53 serial"));
        assert!(!data.matches_makemkv_drive("HL-DT-ST BD-RE WH16NS60"));
        assert!(!data.matches_makemkv_drive(""));

        // 前缀型号不能命中（裸子串实现会误命中）。
        assert!(!data.matches_makemkv_drive("PIONEER BD-RW BDR-211 1.53"));
        // vendor/product 分别命中但 product 被拆断（不连续）也不算匹配。
        assert!(!data.matches_makemkv_drive("PIONEER BDR-211M BD-RW 1.53"));

        // 多驱消歧：revision 参与第二重校验。
        assert!(data.revision_matches(real_drv_name));
        assert!(!data.revision_matches("PIONEER BD-RW BDR-211M 1.02"));
        let mut no_revision = parse_inquiry_response(&pioneer_response()).unwrap();
        no_revision.revision.clear();
        assert!(no_revision.revision_matches("PIONEER BD-RW BDR-211M 固件未知"));
    }
}
