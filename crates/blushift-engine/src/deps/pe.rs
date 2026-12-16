//! 只读 PE 头 / 资源 / 导出表解析（依赖探测与部署门禁用）。
//!
//! 背景（硬约束）：本项目只支持 Windows x64，mpv 是 64 位进程，`libbluray` 通过 JNI 在同进程
//! 加载 `jvm.dll`；32 位 DLL 会以 `ERROR_BAD_EXE_FORMAT` 失败。若本机同时装有 32 位 JRE8
//! （注册在 `WOW6432Node`），探测必须能**在报告 `Ok` 之前**确认 JRE 是 x64——否则运行期 BD-J 必败。
//!
//! R71（Phase 2-lite）起在本模块增加两类**不可哈希外部组件**的结构校验：
//! - [`version_info`]：只读解析 PE 资源里的 `VS_VERSIONINFO` / `VS_FIXEDFILEINFO`，用于
//!   MakeMKV 便携安装（无注册表 `DisplayVersion`）时确认版本；
//! - [`export_names`]：只读解析 PE Export Directory（Name Pointer Table / Ordinal Table /
//!   名字字符串），用于部署前断言 `libmmbd64.dll` 含 libaacs/libbdplus ABI 核心符号
//!   （防误拷无关 DLL）。
//!
//! 安全边界（重要）：这里**只做按偏移的只读文件解析**——不映射映像、不 `LoadLibrary`、
//! 不触发目标 DLL 的 `DllMain`、不执行目标文件、不写任何文件。所有表/长度/偏移都在读取前做
//! 上限与越界校验（`e_lfanew ≤ 16 MiB`、节数 ≤ 96、导出命名符号 ≤ 65536、名字区 ≤ 64 KiB、
//! 资源目录深度 ≤ 3、`VS_VERSIONINFO` ≤ 1 MiB），畸形输入一律返回错误/`None`，绝不 panic。
//!
//! 读取失败/非 PE（例如安装损坏、被截断、测试占位文件）→ [`machine`]/[`arch_of`]/[`version_info`]
//! 返回 `None`，[`export_names`] 返回 [`PeError`]；调用方按「无法确认」处理。

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// PE COFF `Machine` 字段：映像的目标架构。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeArch {
    /// `0x8664`：x86-64（本项目唯一支持的架构）。
    X64,
    /// `0x014C`：x86 / 32 位（不得作为 64 位 mpv 的 JRE）。
    X86,
    /// `0xAA64`：ARM64（Windows on ARM，不在支持范围）。
    Arm64,
    /// 其它机器码（保留原值便于诊断）。
    Other(u16),
}

/// PE `Machine` 机器码：x86-64。
pub const MACHINE_X64: u16 = 0x8664;
/// PE `Machine` 机器码：x86 / 32 位。
pub const MACHINE_X86: u16 = 0x014C;
/// PE `Machine` 机器码：ARM64。
pub const MACHINE_ARM64: u16 = 0xAA64;

impl PeArch {
    /// 从 COFF `Machine` 字段映射架构。
    pub fn from_machine(machine: u16) -> Self {
        match machine {
            MACHINE_X64 => Self::X64,
            MACHINE_X86 => Self::X86,
            MACHINE_ARM64 => Self::Arm64,
            other => Self::Other(other),
        }
    }

    /// 中文诊断标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::X86 => "32 位 x86",
            Self::Arm64 => "ARM64",
            Self::Other(_) => "其它架构",
        }
    }

    /// 是否为本项目可用的 x64 映像。
    pub fn is_x64(self) -> bool {
        self == Self::X64
    }
}

/// DOS header 的 `e_lfanew` 上限（防御畸形文件诱导的超大偏移读取）。
const MAX_PE_OFFSET: u64 = 16 * 1024 * 1024;
/// PE signature 长度 + COFF `Machine` 长度。
const PE_HEADER_LEN: usize = 6;
/// COFF 节数上限（PE/COFF 规范：Windows 加载器最多 96 个节）。
const MAX_SECTIONS: u16 = 96;
/// 可选头长度上限（正常 PE 远小于此值；防畸形头诱导的超大分配）。
const MAX_OPTIONAL_HEADER: u16 = 4 * 1024;
/// PE 数据目录最多解析前 16 项（导出 = 0、资源 = 2）。
const MAX_DATA_DIRECTORIES: usize = 16;

/// 导出表命名符号数上限（真实 LibMMBD 仅 49 个；防超大表）。
pub const MAX_EXPORT_NAMES: u32 = 65_536;
/// 导出表函数数上限（含仅序号导出的函数；防超大表）。
pub const MAX_EXPORT_FUNCTIONS: u32 = 1_048_576;
/// 导出名字区累计读取字节上限（64 KiB；防名字区炸弹）。
pub const MAX_EXPORT_NAME_REGION_BYTES: usize = 64 * 1024;
/// 单个导出名长度上限（字节；防无 NUL 的长串）。
pub const MAX_EXPORT_NAME_BYTES: usize = 512;
/// Export Directory 固定长度（40 字节）。
const EXPORT_DIRECTORY_LEN: usize = 40;

/// 资源目录最大目录层级（root=0 → type=1 → name=2；name 目录条目即 language + data entry）。
const MAX_RESOURCE_DEPTH: usize = 2;
/// 单个资源目录条目数上限（防超大目录）。
const MAX_RESOURCE_ENTRIES_PER_DIR: usize = 4096;
/// `VS_VERSIONINFO` 资源数据上限（1 MiB）。
const MAX_VERSION_RESOURCE_BYTES: usize = 1024 * 1024;
/// 版本资源块之间允许的最大子块数（防畸形 wLength 链导致的长循环）。
const MAX_VERSION_CHILDREN: usize = 256;

/// 资源目录全局节点访问预算（Major R73：防 3 层自指/高扇出目录触发指数级 `read_at`）。
const MAX_RESOURCE_NODES: usize = 4096;

/// PE 只读解析错误（包含一条可读中文说明；`export_names` 的失败类型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeError {
    /// 文件打开/读取失败（不存在、权限、IO 错误）。
    Io(String),
    /// 文件过短（连 DOS/PE 头都不完整）。
    TooSmall {
        /// 实际字节数。
        actual: u64,
        /// 解析所需的最小字节数。
        minimum: u64,
    },
    /// DOS/PE 签名不符（不是 PE 文件）。
    NotPe,
    /// PE 头、节表、数据目录、导出表或资源目录畸形/越界。
    Malformed(String),
    /// 表/名字区规模超出安全上限。
    ExportTableTooLarge {
        /// 超限字段（中文）。
        what: &'static str,
        /// 声明值。
        value: u64,
        /// 安全上限。
        limit: u64,
    },
}

impl fmt::Display for PeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "PE 文件读取失败: {message}"),
            Self::TooSmall { actual, minimum } => write!(
                formatter,
                "PE 文件过短（{actual} 字节 < 至少 {minimum} 字节）"
            ),
            Self::NotPe => write!(formatter, "不是有效 PE 文件（MZ/PE 签名校验失败）"),
            Self::Malformed(message) => write!(formatter, "PE 结构畸形: {message}"),
            Self::ExportTableTooLarge { what, value, limit } => write!(
                formatter,
                "PE 导出表超出安全上限（{what} = {value} > {limit}）"
            ),
        }
    }
}

impl std::error::Error for PeError {}

/// PE 版本资源解析结果（`VS_FIXEDFILEINFO` 数字版本 + `StringFileInfo` 文本版本）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeVersionInfo {
    /// 文件版本 major（`FileVersionMS` 高 16 位）。
    pub major: u16,
    /// 文件版本 minor（`FileVersionMS` 低 16 位）。
    pub minor: u16,
    /// 文件版本 build（`FileVersionLS` 高 16 位）。
    pub build: u16,
    /// 文件版本 revision（`FileVersionLS` 低 16 位）。
    pub revision: u16,
    /// `StringFileInfo` 的 `FileVersion` 原文（如 `"v2.0.0"`；缺失/非法 UTF-16 → `None`）。
    pub file_version_text: Option<String>,
    /// `StringFileInfo` 的 `ProductVersion` 原文（可能不存在）。
    pub product_version_text: Option<String>,
}

impl PeVersionInfo {
    /// `VS_FIXEDFILEINFO` 的规范四段文本（如 `"2.0.0.0"`）。
    pub fn fixed_text(&self) -> String {
        format!(
            "{}.{}.{}.{}",
            self.major, self.minor, self.build, self.revision
        )
    }
}

/// 一个已命中的命名导出符号（序号来自 Ordinal Table + `Base`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSymbol {
    /// 导出名（PE 导出名是 ASCII）。
    pub name: String,
    /// 导出序号（`ImageOrdinal = Base + OrdinalTableIndex`）。
    pub ordinal: u32,
}

/// 导出表查询结果（`export_names` 返回值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportLookup {
    /// 导出表是否存在（DataDirectory[0] 为空 → `false`）。
    pub export_table_present: bool,
    /// 导出表中命名符号总数。
    pub named_exports: usize,
    /// 请求且存在的符号（按 `wanted` 顺序）。
    pub found: Vec<ExportSymbol>,
    /// 请求但不存在的符号（按 `wanted` 顺序）。
    pub missing: Vec<String>,
    /// `found` 对应的导出序号（与 `found` 一一对应；便于诊断）。
    pub ordinals: Vec<u32>,
}

impl ExportLookup {
    /// 无导出表/无命名导出时的空结果（所有 `wanted` 都记入 `missing`）。
    fn absent(wanted: &[&str]) -> Self {
        Self {
            export_table_present: false,
            named_exports: 0,
            found: Vec::new(),
            missing: wanted.iter().map(|name| (*name).to_string()).collect(),
            ordinals: Vec::new(),
        }
    }

    /// 请求的符号是否全部命中。
    pub fn all_found(&self) -> bool {
        self.missing.is_empty()
    }

    /// 是否包含指定名字（大小写不敏感；与 `export_names` 匹配规则一致）。
    pub fn contains(&self, name: &str) -> bool {
        self.found
            .iter()
            .any(|symbol| symbol.name.eq_ignore_ascii_case(name))
    }
}

/// 只读文件读取器：所有读取都先做 `offset + len ≤ 文件长度` 校验。
struct PeReader {
    file: File,
    len: u64,
}

impl PeReader {
    fn open(path: &Path) -> Result<Self, PeError> {
        let file = File::open(path).map_err(|error| PeError::Io(error.to_string()))?;
        let len = file
            .metadata()
            .map_err(|error| PeError::Io(error.to_string()))?
            .len();
        Ok(Self { file, len })
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, PeError> {
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| PeError::Malformed("读取偏移溢出".to_string()))?;
        if end > self.len {
            return Err(PeError::Malformed(format!(
                "读取越界（offset={offset}, len={len}, file={}）",
                self.len
            )));
        }
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|error| PeError::Io(error.to_string()))?;
        let mut buffer = vec![0u8; len];
        self.file
            .read_exact(&mut buffer)
            .map_err(|error| PeError::Io(error.to_string()))?;
        Ok(buffer)
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// 一个 PE 节头（只保留 RVA → 文件偏移换算需要的字段）。
#[derive(Debug, Clone, Copy)]
struct PeSection {
    virtual_address: u32,
    virtual_size: u32,
    raw_size: u32,
    raw_pointer: u32,
}

/// 解析后的 PE 头（DOS/COFF/可选头/节表/数据目录；只读）。
struct PeHeader {
    size_of_headers: u32,
    file_len: u64,
    sections: Vec<PeSection>,
    data_directories: Vec<(u32, u32)>,
}

impl PeHeader {
    fn parse(reader: &mut PeReader) -> Result<Self, PeError> {
        let file_len = reader.len();
        if file_len < 0x40 {
            return Err(PeError::TooSmall {
                actual: file_len,
                minimum: 0x40,
            });
        }
        let dos_header = reader.read_at(0, 0x40)?;
        if &dos_header[0..2] != b"MZ" {
            return Err(PeError::NotPe);
        }
        let pe_offset = read_u32(&dos_header, 0x3C) as u64;
        if pe_offset < 0x40 || pe_offset > MAX_PE_OFFSET {
            return Err(PeError::Malformed(format!(
                "DOS e_lfanew={pe_offset:#X} 不在合法范围（0x40..={MAX_PE_OFFSET:#X}）"
            )));
        }
        let header_end = pe_offset
            .checked_add(4 + 20)
            .ok_or_else(|| PeError::Malformed("PE 头偏移溢出".to_string()))?;
        if header_end > file_len {
            return Err(PeError::Malformed(format!(
                "PE 头越界（需要 {header_end} 字节，文件 {file_len} 字节）"
            )));
        }
        let pe_header = reader.read_at(pe_offset, 4 + 20)?;
        if &pe_header[0..4] != b"PE\0\0" {
            return Err(PeError::NotPe);
        }
        let number_of_sections = read_u16(&pe_header, 6);
        if number_of_sections == 0 || number_of_sections > MAX_SECTIONS {
            return Err(PeError::Malformed(format!(
                "节数 {number_of_sections} 不在 1..={MAX_SECTIONS}"
            )));
        }
        let optional_size = read_u16(&pe_header, 20);
        if !(2..=MAX_OPTIONAL_HEADER).contains(&optional_size) {
            return Err(PeError::Malformed(format!(
                "可选头长度 {optional_size} 不在 2..={MAX_OPTIONAL_HEADER}"
            )));
        }
        let optional_offset = pe_offset + 24;
        let optional_end = optional_offset
            .checked_add(optional_size as u64)
            .ok_or_else(|| PeError::Malformed("可选头偏移溢出".to_string()))?;
        if optional_end > file_len {
            return Err(PeError::Malformed(format!(
                "可选头越界（需要 {optional_end} 字节，文件 {file_len} 字节）"
            )));
        }
        let optional = reader.read_at(optional_offset, optional_size as usize)?;
        let magic = read_u16(&optional, 0);
        let pe32_plus = match magic {
            0x20B => true,
            0x10B => false,
            other => {
                return Err(PeError::Malformed(format!(
                    "可选头 Magic={other:#X} 不是 PE32(0x10B)/PE32+(0x20B)"
                )));
            }
        };
        // NumberOfRvaAndSizes 与 DataDirectory 起点：PE32+ 比 PE32 各偏移 16 字节。
        let (number_rva_offset, data_directory_offset) = if pe32_plus {
            (108usize, 112usize)
        } else {
            (88usize, 92usize)
        };
        if optional.len() < data_directory_offset {
            return Err(PeError::Malformed(format!(
                "可选头过短（{} < {data_directory_offset}）",
                optional.len()
            )));
        }
        let size_of_headers = read_u32(&optional, 60);
        let declared_rva_count = read_u32(&optional, number_rva_offset) as usize;
        let available_dirs = (optional.len() - data_directory_offset) / 8;
        let data_directory_count = declared_rva_count
            .min(MAX_DATA_DIRECTORIES)
            .min(available_dirs);
        let mut data_directories = Vec::with_capacity(data_directory_count);
        for index in 0..data_directory_count {
            let base = data_directory_offset + index * 8;
            data_directories.push((read_u32(&optional, base), read_u32(&optional, base + 4)));
        }

        // 节表紧跟在可选头之后；每项 40 字节。
        let section_table_offset = optional_end;
        let section_table_len = number_of_sections as usize * 40;
        let section_table = reader.read_at(section_table_offset, section_table_len)?;
        let mut sections = Vec::with_capacity(number_of_sections as usize);
        for index in 0..number_of_sections as usize {
            let base = index * 40;
            sections.push(PeSection {
                virtual_size: read_u32(&section_table, base + 8),
                virtual_address: read_u32(&section_table, base + 12),
                raw_size: read_u32(&section_table, base + 16),
                raw_pointer: read_u32(&section_table, base + 20),
            });
        }

        Ok(Self {
            size_of_headers,
            file_len,
            sections,
            data_directories,
        })
    }

    fn data_directory(&self, index: usize) -> Option<(u32, u32)> {
        self.data_directories.get(index).copied()
    }

    /// RVA → 文件偏移（校验：落在头部映射区或某个节内，且 `[rva, rva+size)` 在文件内）。
    fn rva_to_offset(&self, rva: u32, size: u32) -> Result<u64, PeError> {
        let rva = u64::from(rva);
        let size = u64::from(size.max(1));
        let end = rva
            .checked_add(size)
            .ok_or_else(|| PeError::Malformed("RVA 范围溢出".to_string()))?;
        // 头部（SizeOfHeaders 以内）按 1:1 映射到文件偏移。
        // Major R73：必须校验**整个区间** `[rva, rva+size)` 都落在 SizeOfHeaders 内
        // （旧实现只查起点 `rva < size_of_headers.max(1)`，可绕过节界读到头部之后的原始字节）；
        // `size_of_headers == 0` 表示没有头部映射区，不能映射任何 RVA。
        if self.size_of_headers > 0
            && end <= u64::from(self.size_of_headers)
            && end <= self.file_len
        {
            return Ok(rva);
        }
        for section in &self.sections {
            let section_start = u64::from(section.virtual_address);
            let section_span = u64::from(section.virtual_size.max(section.raw_size).max(1));
            let section_end = section_start
                .checked_add(section_span)
                .ok_or_else(|| PeError::Malformed("节虚拟地址范围溢出".to_string()))?;
            if rva < section_start || rva >= section_end {
                continue;
            }
            let delta = rva - section_start;
            let raw_size = u64::from(section.raw_size);
            if delta + size > raw_size {
                return Err(PeError::Malformed(format!(
                    "RVA {rva:#X} 落在节 {section_start:#X} 的未初始化尾部（虚拟 {section_span} / 原始 {raw_size} 字节）"
                )));
            }
            let offset = u64::from(section.raw_pointer)
                .checked_add(delta)
                .ok_or_else(|| PeError::Malformed("文件偏移溢出".to_string()))?;
            let file_end = offset
                .checked_add(size)
                .ok_or_else(|| PeError::Malformed("文件偏移范围溢出".to_string()))?;
            if file_end > self.file_len {
                return Err(PeError::Malformed(format!(
                    "节数据超出文件末尾（需要 {file_end} 字节，文件 {} 字节）",
                    self.file_len
                )));
            }
            return Ok(offset);
        }
        Err(PeError::Malformed(format!(
            "RVA {rva:#X} 不在任何节/头部映射区"
        )))
    }
}

/// 读取 PE 文件的 COFF `Machine` 字段（只读文件头；失败 → `None`）。
pub fn machine(path: &Path) -> Option<u16> {
    let mut file = std::fs::File::open(path).ok()?;

    // DOS header：前 2 字节 `MZ`，偏移 0x3C 处是 PE 头偏移 `e_lfanew`。
    let mut dos_header = [0u8; 0x40];
    file.read_exact(&mut dos_header).ok()?;
    if &dos_header[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes([
        dos_header[0x3C],
        dos_header[0x3D],
        dos_header[0x3E],
        dos_header[0x3F],
    ]) as u64;
    if pe_offset == 0 || pe_offset > MAX_PE_OFFSET {
        return None;
    }

    // PE 头：`PE\0\0` 签名 + 2 字节 Machine。
    file.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut pe_header = [0u8; PE_HEADER_LEN];
    file.read_exact(&mut pe_header).ok()?;
    if &pe_header[0..4] != b"PE\0\0" {
        return None;
    }
    Some(u16::from_le_bytes([pe_header[4], pe_header[5]]))
}

/// 读取文件架构；文件不存在/非 PE/读取失败 → `None`（调用方按「无法确认」处理）。
pub fn arch_of(path: &Path) -> Option<PeArch> {
    machine(path).map(PeArch::from_machine)
}

/// 只读解析 PE 版本资源（`VS_VERSIONINFO` → `VS_FIXEDFILEINFO` + `StringFileInfo` 文本）。
///
/// 解析失败（非 PE、无版本资源、资源目录/块畸形、文本不是合法 UTF-16、版本超出 u16 等）
/// 一律返回 `None`；**不 panic**、不加载/执行目标文件。
pub fn version_info(path: &Path) -> Option<PeVersionInfo> {
    let mut reader = PeReader::open(path).ok()?;
    let header = PeHeader::parse(&mut reader).ok()?;
    parse_version_resource(&mut reader, &header)
}

/// 只读查询 PE 导出表：解析 Name Pointer Table / Ordinal Table / 名字字符串，
/// 返回 `wanted` 中命中/缺失的符号及序号；`wanted` 匹配为大小写不敏感。
///
/// 导出表不存在（非 DLL / 无导出）返回 `Ok(export_table_present=false)`，所有 `wanted`
/// 进 `missing`；表畸形/越界/超限返回 [`PeError`]（调用方据此给出明确「不是有效 LibMMBD」提示）。
pub fn export_names(path: &Path, wanted: &[&str]) -> Result<ExportLookup, PeError> {
    let mut reader = PeReader::open(path)?;
    let header = PeHeader::parse(&mut reader)?;
    parse_export_lookup(&mut reader, &header, wanted)
}

// ─── 版本资源解析 ──────────────────────────────────────────────────────────

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

/// 从资源目录里找到 `RT_VERSION`（type=16）的第一个语言叶子数据项。
fn parse_version_resource(reader: &mut PeReader, header: &PeHeader) -> Option<PeVersionInfo> {
    let (resource_rva, resource_size) = header.data_directory(2)?;
    if resource_rva == 0 || resource_size == 0 {
        return None;
    }
    let resource_base = header.rva_to_offset(resource_rva, 1).ok()?;
    // Major R73：资源目录所有子目录/数据项偏移都必须落在
    // `[resource_base, resource_base + resource_size)` 内，且遍历有全局节点预算。
    let region_end = resource_base.checked_add(u64::from(resource_size))?;
    let mut budget = MAX_RESOURCE_NODES;
    let (data_rva, data_size) = walk_resource_directory(
        reader,
        resource_base,
        region_end,
        resource_base,
        0,
        &mut budget,
    )?;
    if data_size < 8 || data_size as usize > MAX_VERSION_RESOURCE_BYTES {
        return None;
    }
    let data_offset = header
        .rva_to_offset(data_rva, data_size.min(MAX_VERSION_RESOURCE_BYTES as u32))
        .ok()?;
    let bytes = reader.read_at(data_offset, data_size as usize).ok()?;
    parse_version_blob(&bytes)
}

/// 递归遍历资源目录（root → type → name → language/data entry），返回第一个叶子数据项。
///
/// 资源目录的 `OffsetToData` 是**相对资源基址**的偏移（root 目录起点）；目录层级上限
/// [`MAX_RESOURCE_DEPTH`] = 2（root/type/name，`name` 目录的条目是 language ID + data entry），
/// 每层条目数 ≤ [`MAX_RESOURCE_ENTRIES_PER_DIR`]。
///
/// Major R73 加固：
/// - 全局节点预算 [`MAX_RESOURCE_NODES`]：即使畸形文件构造高扇出/自指目录也只做有界次数的
///   读取（不会 4096³ 次 `read_at` 挂死线程）；
/// - 所有子目录/数据项偏移必须落在资源目录区域 `[resource_base, region_end)` 内。
fn walk_resource_directory(
    reader: &mut PeReader,
    resource_base: u64,
    region_end: u64,
    directory_offset: u64,
    depth: usize,
    budget: &mut usize,
) -> Option<(u32, u32)> {
    if depth > MAX_RESOURCE_DEPTH || *budget == 0 {
        return None;
    }
    *budget -= 1;
    // 目录头必须完整落在资源目录区域内（防越界读取头部之外的原始字节）。
    if directory_offset < resource_base || directory_offset.checked_add(16)? > region_end {
        return None;
    }
    let header = reader.read_at(directory_offset, 16).ok()?;
    let count = (read_u16(&header, 12) as usize) + (read_u16(&header, 14) as usize);
    if count > MAX_RESOURCE_ENTRIES_PER_DIR {
        return None;
    }
    let entries_offset = directory_offset.checked_add(16)?;
    // 条目数组（count × 8 字节）也必须完整落在资源目录区域内。
    let entries_len = count.checked_mul(8)?;
    if entries_offset.checked_add(entries_len as u64)? > region_end {
        return None;
    }
    let entries = reader.read_at(entries_offset, entries_len).ok()?;
    for index in 0..count {
        if *budget == 0 {
            return None;
        }
        let base = index * 8;
        let name_or_id = read_u32(&entries, base);
        let offset_to_data = read_u32(&entries, base + 4);
        let is_subdirectory = offset_to_data & 0x8000_0000 != 0;
        let target_offset = resource_base.checked_add(u64::from(offset_to_data & 0x7fff_ffff))?;
        // 每个被访问的子目录/数据项都必须完整落在资源目录区域内。
        if target_offset < resource_base || target_offset.checked_add(16)? > region_end {
            continue;
        }
        if depth == 0 {
            // 根目录：只找数字 id == 16（RT_VERSION），且必须是子目录。
            let is_named = name_or_id & 0x8000_0000 != 0;
            if is_named || name_or_id != 16 || !is_subdirectory {
                continue;
            }
            if let Some(found) = walk_resource_directory(
                reader,
                resource_base,
                region_end,
                target_offset,
                depth + 1,
                budget,
            ) {
                return Some(found);
            }
        } else if depth < MAX_RESOURCE_DEPTH {
            // type 目录：条目是 name（子目录）。
            if !is_subdirectory {
                continue;
            }
            if let Some(found) = walk_resource_directory(
                reader,
                resource_base,
                region_end,
                target_offset,
                depth + 1,
                budget,
            ) {
                return Some(found);
            }
        } else {
            // name 目录：条目是 language ID + data entry（OffsetToData 指向 data entry）。
            if is_subdirectory {
                continue;
            }
            let entry = reader.read_at(target_offset, 16).ok()?;
            let data_rva = read_u32(&entry, 0);
            let data_size = read_u32(&entry, 4);
            if data_rva == 0 || data_size == 0 {
                return None;
            }
            return Some((data_rva, data_size));
        }
    }
    None
}

/// 解析 `VS_VERSIONINFO` 块（blob 从 `wLength` 开始）。
fn parse_version_blob(bytes: &[u8]) -> Option<PeVersionInfo> {
    if bytes.len() < 8 {
        return None;
    }
    let block_length = read_u16(bytes, 0) as usize;
    let value_length = read_u16(bytes, 2) as usize;
    let value_type = read_u16(bytes, 4);
    if block_length < 8 || block_length > bytes.len() {
        return None;
    }
    let blob = &bytes[..block_length];
    let (key, key_end) = read_utf16_key(blob, 6, 64)?;
    if !key.eq_ignore_ascii_case("VS_VERSION_INFO") {
        return None;
    }
    let value_start = align4(key_end);
    let mut fixed = None;
    let mut cursor = value_start;
    if value_length > 0 {
        let value_bytes = if value_type == 1 {
            value_length.checked_mul(2)?
        } else {
            value_length
        };
        if value_start.checked_add(value_bytes)? > blob.len() {
            return None;
        }
        if value_type == 0 && value_length >= 52 {
            fixed = parse_fixed_file_info(&blob[value_start..value_start + 52]);
        }
        cursor = align4(value_start + value_bytes);
    }
    if cursor > blob.len() {
        return None;
    }
    let mut strings = BTreeMap::new();
    if cursor < blob.len() {
        // Minor R73：`StringFileInfo` 只是可选增强文本；任一可选子块畸形或末尾 `wLength`
        // 未按 4 字节对齐，都不得把已解析的 `VS_FIXEDFILEINFO` 一起丢弃。
        // 解析失败时保留已收集到的字符串键值（尽力而为），版本号仍以 fixed 为准。
        let _ = collect_version_strings(blob, cursor, blob.len(), 1, &mut strings);
    }
    let file_version_text = strings
        .get("fileversion")
        .filter(|text| !text.is_empty())
        .cloned();
    let product_version_text = strings
        .get("productversion")
        .filter(|text| !text.is_empty())
        .cloned();
    let numbers = fixed.or_else(|| {
        file_version_text
            .as_deref()
            .or(product_version_text.as_deref())
            .and_then(parse_version_text_numbers)
    })?;
    Some(PeVersionInfo {
        major: numbers.0,
        minor: numbers.1,
        build: numbers.2,
        revision: numbers.3,
        file_version_text,
        product_version_text,
    })
}

/// 解析 52 字节 `VS_FIXEDFILEINFO`，返回 `(major, minor, build, revision)`。
fn parse_fixed_file_info(bytes: &[u8]) -> Option<(u16, u16, u16, u16)> {
    if bytes.len() < 52 || read_u32(bytes, 0) != 0xFEEF_04BD {
        return None;
    }
    let file_version_ms = read_u32(bytes, 8);
    let file_version_ls = read_u32(bytes, 12);
    Some((
        (file_version_ms >> 16) as u16,
        (file_version_ms & 0xFFFF) as u16,
        (file_version_ls >> 16) as u16,
        (file_version_ls & 0xFFFF) as u16,
    ))
}

/// 从文本（如 `"v2.0.0"` / `"2.0.0.0"`）提取四段数字版本（缺失段补 0）。
fn parse_version_text_numbers(text: &str) -> Option<(u16, u16, u16, u16)> {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let mut parts = [0u16; 4];
    let mut seen = 0usize;
    for segment in body.split('.') {
        if seen == 4 {
            break;
        }
        if segment.is_empty() || !segment.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let value: u32 = segment.parse().ok()?;
        if value > u32::from(u16::MAX) {
            return None;
        }
        parts[seen] = value as u16;
        seen += 1;
    }
    if seen == 0 {
        return None;
    }
    Some((parts[0], parts[1], parts[2], parts[3]))
}

/// 读取以 NUL 结尾的 UTF-16 字符串（最多 `max_units` 个码元），返回 `(文本, 结束偏移)`。
fn read_utf16_key(blob: &[u8], offset: usize, max_units: usize) -> Option<(String, usize)> {
    let mut units = Vec::new();
    let mut cursor = offset;
    while units.len() < max_units {
        if cursor + 2 > blob.len() {
            return None;
        }
        let unit = read_u16(blob, cursor);
        cursor += 2;
        if unit == 0 {
            return String::from_utf16(&units).ok().map(|text| (text, cursor));
        }
        units.push(unit);
    }
    None
}

/// 读取 UTF-16 文本值（`value_units` 个码元，遇 NUL 截断；非法 UTF-16 → `None`）。
fn read_utf16_value(blob: &[u8], offset: usize, value_units: usize) -> Option<String> {
    let byte_length = value_units.checked_mul(2)?;
    if offset.checked_add(byte_length)? > blob.len() {
        return None;
    }
    let mut units = Vec::with_capacity(value_units);
    for index in 0..value_units {
        units.push(read_u16(blob, offset + index * 2));
    }
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16(&units[..end])
        .ok()
        .map(|text| text.trim_end().to_string())
}

/// 递归收集 `StringFileInfo/<lang>/<key>` 文本（只保留第 3 层 String 块的键值）。
fn collect_version_strings(
    blob: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    strings: &mut BTreeMap<String, String>,
) -> Option<()> {
    if depth > 4 || start > end || end > blob.len() {
        return None;
    }
    let mut cursor = start;
    let mut seen = 0usize;
    while cursor + 6 <= end {
        seen += 1;
        if seen > MAX_VERSION_CHILDREN {
            return None;
        }
        let block_length = read_u16(blob, cursor) as usize;
        let value_length = read_u16(blob, cursor + 2) as usize;
        let value_type = read_u16(blob, cursor + 4);
        if block_length == 0 {
            // 末尾 4 字节对齐填充（真实 MakeMKV 的 VS_VERSIONINFO 也会出现）：视为块结束。
            return Some(());
        }
        if block_length < 6 || cursor + block_length > end {
            return None;
        }
        let (key, key_end) = read_utf16_key(blob, cursor + 6, (block_length - 6) / 2)?;
        let value_start = align4(key_end);
        if value_start > cursor + block_length {
            return None;
        }
        let value_bytes = if value_type == 1 {
            value_length.checked_mul(2)?
        } else {
            value_length
        };
        let value_end = value_start.checked_add(value_bytes)?;
        if value_end > cursor + block_length {
            return None;
        }
        if depth == 3 && value_type == 1 && value_length > 0 {
            if let Some(text) = read_utf16_value(blob, value_start, value_length)
                && !text.is_empty()
            {
                strings.entry(key.to_ascii_lowercase()).or_insert(text);
            }
        }
        let children_start = align4(value_end);
        if children_start < cursor + block_length
            && collect_version_strings(
                blob,
                children_start,
                cursor + block_length,
                depth + 1,
                strings,
            )
            .is_none()
        {
            return None;
        }
        // 下一个块按 4 字节对齐（真实 MakeMKV 的 wLength 有 46 这类未含尾部对齐的非规范值，
        // 例如 FileVersion 块 312+46=358，下一块实际从 align4(358)=360 开始）。
        let next_cursor = align4(cursor + block_length);
        if next_cursor <= cursor {
            return None;
        }
        cursor = next_cursor;
    }
    Some(())
}

// ─── 导出表解析 ────────────────────────────────────────────────────────────

fn parse_export_lookup(
    reader: &mut PeReader,
    header: &PeHeader,
    wanted: &[&str],
) -> Result<ExportLookup, PeError> {
    let Some((directory_rva, directory_size)) = header.data_directory(0) else {
        return Ok(ExportLookup::absent(wanted));
    };
    if directory_rva == 0 || directory_size == 0 {
        return Ok(ExportLookup::absent(wanted));
    }
    if directory_size < EXPORT_DIRECTORY_LEN as u32 {
        return Err(PeError::Malformed(format!(
            "导出目录 Size={directory_size} 小于 {EXPORT_DIRECTORY_LEN} 字节"
        )));
    }
    let directory_offset = header.rva_to_offset(directory_rva, EXPORT_DIRECTORY_LEN as u32)?;
    let directory = reader.read_at(directory_offset, EXPORT_DIRECTORY_LEN)?;
    let base_ordinal = read_u32(&directory, 16);
    let number_of_functions = read_u32(&directory, 20);
    let number_of_names = read_u32(&directory, 24);
    let address_of_functions = read_u32(&directory, 28);
    let address_of_names = read_u32(&directory, 32);
    let address_of_ordinals = read_u32(&directory, 36);

    if number_of_names > MAX_EXPORT_NAMES {
        return Err(PeError::ExportTableTooLarge {
            what: "NumberOfNames",
            value: u64::from(number_of_names),
            limit: u64::from(MAX_EXPORT_NAMES),
        });
    }
    if number_of_functions > MAX_EXPORT_FUNCTIONS {
        return Err(PeError::ExportTableTooLarge {
            what: "NumberOfFunctions",
            value: u64::from(number_of_functions),
            limit: u64::from(MAX_EXPORT_FUNCTIONS),
        });
    }
    if number_of_names == 0 {
        return Ok(ExportLookup {
            export_table_present: true,
            named_exports: 0,
            found: Vec::new(),
            missing: wanted.iter().map(|name| (*name).to_string()).collect(),
            ordinals: Vec::new(),
        });
    }
    if address_of_names == 0 {
        return Err(PeError::Malformed(
            "导出表声明了命名符号但 AddressOfNames 为 0".to_string(),
        ));
    }
    if address_of_ordinals == 0 {
        return Err(PeError::Malformed(
            "导出表声明了命名符号但 AddressOfNameOrdinals 为 0".to_string(),
        ));
    }
    if address_of_functions == 0 {
        return Err(PeError::Malformed(
            "导出表声明了命名符号但 AddressOfFunctions 为 0".to_string(),
        ));
    }

    let name_count = number_of_names as usize;
    let names_table_length = u32::try_from(name_count * 4)
        .map_err(|_| PeError::Malformed("导出名字指针表长度溢出".to_string()))?;
    let names_table_offset = header.rva_to_offset(address_of_names, names_table_length)?;
    let ordinals_table_length = u32::try_from(name_count * 2)
        .map_err(|_| PeError::Malformed("导出序号表长度溢出".to_string()))?;
    let ordinals_table_offset = header.rva_to_offset(address_of_ordinals, ordinals_table_length)?;

    let mut names = Vec::with_capacity(name_count);
    let mut name_region_bytes = 0usize;
    for index in 0..name_count {
        let entry_offset = names_table_offset + (index as u64) * 4;
        let entry = reader.read_at(entry_offset, 4)?;
        let name_rva = read_u32(&entry, 0);
        if name_rva == 0 {
            return Err(PeError::Malformed(format!(
                "导出名字指针表第 {index} 项为 0"
            )));
        }
        let name_offset = header.rva_to_offset(name_rva, 1)?;
        names.push(read_export_name(
            reader,
            name_offset,
            &mut name_region_bytes,
        )?);
    }

    let mut ordinals = Vec::with_capacity(name_count);
    for index in 0..name_count {
        let entry_offset = ordinals_table_offset + (index as u64) * 2;
        let entry = reader.read_at(entry_offset, 2)?;
        let ordinal_index = u32::from(read_u16(&entry, 0));
        if ordinal_index >= number_of_functions {
            return Err(PeError::Malformed(format!(
                "导出序号表第 {index} 项索引 {ordinal_index} 越过函数表（{number_of_functions}）"
            )));
        }
        ordinals.push(base_ordinal.wrapping_add(ordinal_index));
    }

    let mut found = Vec::new();
    let mut missing = Vec::new();
    let mut found_ordinals = Vec::new();
    for name in wanted {
        match names
            .iter()
            .position(|candidate| candidate.eq_ignore_ascii_case(name))
        {
            Some(index) => {
                found.push(ExportSymbol {
                    name: names[index].clone(),
                    ordinal: ordinals[index],
                });
                found_ordinals.push(ordinals[index]);
            }
            None => missing.push((*name).to_string()),
        }
    }
    Ok(ExportLookup {
        export_table_present: true,
        named_exports: name_count,
        found,
        missing,
        ordinals: found_ordinals,
    })
}

/// 读取一个以 NUL 结尾的导出名（同名区累计字节上限 64 KiB；单名 ≤512 字节）。
fn read_export_name(
    reader: &mut PeReader,
    offset: u64,
    name_region_bytes: &mut usize,
) -> Result<String, PeError> {
    let mut bytes = Vec::new();
    let mut cursor = offset;
    loop {
        let remaining = reader.len().saturating_sub(cursor);
        if remaining == 0 {
            return Err(PeError::Malformed(
                "导出名字符串越过文件末尾（缺少 NUL 终止）".to_string(),
            ));
        }
        let chunk_length = usize::try_from(remaining.min(64)).unwrap_or(64);
        let chunk = reader.read_at(cursor, chunk_length)?;
        for &byte in &chunk {
            if byte == 0 {
                *name_region_bytes = name_region_bytes.saturating_add(bytes.len() + 1);
                if *name_region_bytes > MAX_EXPORT_NAME_REGION_BYTES {
                    return Err(PeError::ExportTableTooLarge {
                        what: "导出名字区累计字节",
                        value: *name_region_bytes as u64,
                        limit: MAX_EXPORT_NAME_REGION_BYTES as u64,
                    });
                }
                return Ok(decode_export_name(&bytes));
            }
            bytes.push(byte);
            if bytes.len() > MAX_EXPORT_NAME_BYTES {
                return Err(PeError::Malformed(format!(
                    "单个导出名超过 {MAX_EXPORT_NAME_BYTES} 字节且无 NUL 终止"
                )));
            }
        }
        cursor = cursor.saturating_add(chunk.len() as u64);
    }
}

/// 导出名是 ASCII；非 ASCII 字节替换为 `�`（不影响对 ASCII ABI 名的匹配）。
fn decode_export_name(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&byte| {
            if byte.is_ascii() && !byte.is_ascii_control() {
                char::from(byte)
            } else {
                '\u{FFFD}'
            }
        })
        .collect()
}

// ─── 测试 ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::test_fixtures::{
        PeBuilder, export_dir_bytes, minimal_pe, pe_with_export_dir, pe_with_exports,
        pe_with_version,
    };
    use super::*;
    use crate::deps::test_support::TempDir;

    #[test]
    fn reads_machine_from_minimal_pe_headers() {
        let root = TempDir::new("pe-arch");
        let x64 = root.write("x64.dll", &fake_pe(MACHINE_X64));
        let x86 = root.write("x86.dll", &fake_pe(MACHINE_X86));

        assert_eq!(machine(&x64), Some(MACHINE_X64));
        assert_eq!(arch_of(&x64), Some(PeArch::X64));
        assert_eq!(arch_of(&x86), Some(PeArch::X86));
        assert!(arch_of(&x64).unwrap().is_x64());
        assert!(!arch_of(&x86).unwrap().is_x64());
    }

    #[test]
    fn machine_mapping_and_labels() {
        assert_eq!(PeArch::from_machine(MACHINE_X64), PeArch::X64);
        assert_eq!(PeArch::from_machine(MACHINE_X86), PeArch::X86);
        assert_eq!(PeArch::from_machine(MACHINE_ARM64), PeArch::Arm64);
        assert_eq!(PeArch::from_machine(0x1234), PeArch::Other(0x1234));
        assert_eq!(PeArch::X64.label(), "x64");
        assert_eq!(PeArch::X86.label(), "32 位 x86");
    }

    #[test]
    fn non_pe_and_broken_files_are_none() {
        let root = TempDir::new("pe-broken");
        let not_pe = root.write("stub.dll", b"stub");
        let truncated = root.write("truncated.dll", &[b'M', b'Z']);
        let elf = root.write("lib.so", b"\x7fELF\0\0\0\0");

        assert_eq!(machine(&not_pe), None);
        assert_eq!(machine(&truncated), None);
        assert_eq!(arch_of(&elf), None);
        assert_eq!(machine(&root.path().join("missing.dll")), None);

        // `MZ` + 合法 `e_lfanew`，但目标偏移处不是 `PE\0\0`。
        let mut bad_signature = fake_pe(MACHINE_X64);
        bad_signature[0x40] = b'X';
        let bad_signature = root.write("bad-signature.dll", &bad_signature);
        assert_eq!(machine(&bad_signature), None);

        // `e_lfanew` 指向文件尾（截断）→ None，不 panic。
        let mut bad_offset = fake_pe(MACHINE_X64);
        bad_offset[0x3C..0x40].copy_from_slice(&0xFFFF_FF00u32.to_le_bytes());
        let bad_offset = root.write("bad-offset.dll", &bad_offset);
        assert_eq!(machine(&bad_offset), None);
    }

    // ─── 版本资源 ────────────────────────────────────────────────────────

    #[test]
    fn reads_fixed_and_string_file_version() {
        let root = TempDir::new("pe-version");
        let bytes = pe_with_version(MACHINE_X64, (2, 0, 0, 0), Some("v2.0.0"), Some("2.0.0.0"));
        let path = root.write("makemkvcon64.exe", &bytes);
        let info = version_info(&path).expect("应解析出版本资源");
        assert_eq!(
            (info.major, info.minor, info.build, info.revision),
            (2, 0, 0, 0)
        );
        assert_eq!(info.file_version_text.as_deref(), Some("v2.0.0"));
        assert_eq!(info.product_version_text.as_deref(), Some("2.0.0.0"));
        assert_eq!(info.fixed_text(), "2.0.0.0");
    }

    #[test]
    fn version_info_falls_back_to_fixed_info_when_strings_absent() {
        let root = TempDir::new("pe-version-fixed-only");
        let path = root.write(
            "libmmbd64.dll",
            &pe_with_version(MACHINE_X64, (1, 8, 0, 0), None, None),
        );
        let info = version_info(&path).expect("VS_FIXEDFILEINFO 足以确认版本");
        assert_eq!((info.major, info.minor), (1, 8));
        assert!(info.file_version_text.is_none());
        assert!(info.product_version_text.is_none());
    }

    #[test]
    fn version_info_rejects_bad_utf16_without_panicking() {
        let root = TempDir::new("pe-version-bad-utf16");
        let bytes = test_fixtures::pe_with_invalid_version_text((2, 0, 0, 0));
        let path = root.write("bad-text.exe", &bytes);
        let info = version_info(&path).expect("固定信息仍可解析");
        assert_eq!(
            (info.major, info.minor, info.build, info.revision),
            (2, 0, 0, 0)
        );
        // 非法 UTF-16 文本被丢弃（不替换成乱码、不 panic）。
        assert!(info.file_version_text.is_none(), "{info:?}");
    }

    #[test]
    fn version_info_absent_or_malformed_is_none() {
        let root = TempDir::new("pe-version-none");
        // 无资源目录。
        assert!(version_info(&root.write("plain.exe", &minimal_pe(MACHINE_X64))).is_none());
        // 非 PE。
        assert!(version_info(&root.write("stub.exe", b"not-a-pe")).is_none());
        // 资源目录 RVA 越界。
        let mut bytes = minimal_pe(MACHINE_X64);
        test_fixtures::patch_data_directory(&mut bytes, MACHINE_X64, 2, 0x7FFF_FF00, 0x100);
        assert!(version_info(&root.write("bad-rsrc.exe", &bytes)).is_none());
        // 版本资源块 wLength 畸形（超出资源数据）。
        let mut blob = test_fixtures::version_blob((2, 0, 0, 0), Some("2.0.0"), None);
        blob[0..2].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(super::parse_version_blob(&blob).is_none());
        // 版本资源 RVA 指向未映射区域。
        let mut builder = PeBuilder::new(MACHINE_X64);
        let tree_rva = builder.place(&test_fixtures::version_resource_tree(0x7FFF_FF00, 0x100), 4);
        builder.set_dir(2, tree_rva, 88);
        let bytes = builder.finish();
        assert!(version_info(&root.write("bad-leaf.exe", &bytes)).is_none());
    }

    /// Major R73：`rva_to_offset` 的头部映射必须校验**整个区间**落在 `SizeOfHeaders` 内，
    /// 且 `SizeOfHeaders == 0` 时不允许映射任何 RVA（防止绕过节界读取头部之外字节）。
    #[test]
    fn rva_to_offset_requires_whole_range_inside_headers() {
        let root = TempDir::new("pe-rva-headers");
        let bytes = minimal_pe(MACHINE_X64);
        let path = root.write("headers.dll", &bytes);
        let mut reader = PeReader::open(&path).unwrap();
        let header = PeHeader::parse(&mut reader).unwrap();
        assert_eq!(
            header.size_of_headers,
            test_fixtures::SECTION_RAW_OFFSET as u32
        );
        assert!(header.rva_to_offset(0x10, 4).is_ok(), "头部内区间应可映射");
        // 跨 SizeOfHeaders 边界（0x1FC + 8 = 0x204 > 0x200）：旧实现只看起点会误放行。
        assert!(
            matches!(
                header.rva_to_offset(test_fixtures::SECTION_RAW_OFFSET as u32 - 4, 8),
                Err(PeError::Malformed(_))
            ),
            "跨头部边界的区间必须拒绝"
        );

        // SizeOfHeaders = 0：没有头部映射区。
        let mut zero_headers = minimal_pe(MACHINE_X64);
        let size_of_headers_offset = test_fixtures::PE_HEADER_OFFSET + 24 + 60;
        test_fixtures::put_u32(&mut zero_headers, size_of_headers_offset, 0);
        let zero_path = root.write("zero-headers.dll", &zero_headers);
        let mut zero_reader = PeReader::open(&zero_path).unwrap();
        let zero_header = PeHeader::parse(&mut zero_reader).unwrap();
        assert_eq!(zero_header.size_of_headers, 0);
        assert!(
            zero_header.rva_to_offset(0, 4).is_err(),
            "SizeOfHeaders=0 时不得按头部映射任何 RVA"
        );
    }

    /// Major R73：资源目录遍历必须有全局节点预算（自指目录不会无限/指数级重复读取），
    /// 且所有目录/数据项偏移都必须落在资源目录区域内。
    #[test]
    fn resource_directory_walk_is_budgeted_and_region_bounded() {
        let root = TempDir::new("pe-rsrc-budget");
        // 自指目录：root 的 RT_VERSION(type=16) 条目指向 root 自身（offset 0）。
        let mut tree = vec![0u8; 16 + 8];
        test_fixtures::put_u16(&mut tree, 14, 1);
        test_fixtures::put_u32(&mut tree, 16, 16);
        test_fixtures::put_u32(&mut tree, 20, 0x8000_0000);
        let tree_len = tree.len() as u32;
        let mut builder = PeBuilder::new(MACHINE_X64);
        let tree_rva = builder.place(&tree, 4);
        builder.set_dir(2, tree_rva, tree_len);
        let path = root.write("cyclic-rsrc.exe", &builder.finish());

        let mut reader = PeReader::open(&path).unwrap();
        let header = PeHeader::parse(&mut reader).unwrap();
        let base = header.rva_to_offset(tree_rva, 1).unwrap();
        let region_end = base + u64::from(tree_len);
        // 预算很小：自指循环只允许有界次数访问，且最终必须用尽预算返回 None。
        let mut budget = 3usize;
        let found = walk_resource_directory(&mut reader, base, region_end, base, 0, &mut budget);
        assert!(found.is_none());
        assert_eq!(budget, 0, "自指目录必须被全局节点预算截断");

        // 资源目录声明区域过小（仅 24 字节）→ 子目录偏移越界，不得读取区域外数据。
        let mut builder = PeBuilder::new(MACHINE_X64);
        let tree = test_fixtures::version_resource_tree(0x1000, 32);
        let tree_rva = builder.place(&tree, 4);
        builder.set_dir(2, tree_rva, 24);
        let narrow_path = root.write("narrow-rsrc.exe", &builder.finish());
        assert!(
            version_info(&narrow_path).is_none(),
            "子目录偏移超出资源区域时必须拒绝"
        );

        // 高扇出（80 × 80 节点）畸形树：完整解析必须有界返回 None（预算 4096 < 6481 次访问）。
        let fanout = 80usize;
        let dir_size = 16 + fanout * 8;
        let root_dir_offset = 0usize;
        let first_child_offset = dir_size;
        let mut tree = vec![0u8; dir_size + fanout * dir_size];
        test_fixtures::put_u16(&mut tree, 14, fanout as u16);
        for index in 0..fanout {
            let entry = root_dir_offset + 16 + index * 8;
            test_fixtures::put_u32(&mut tree, entry, 16);
            test_fixtures::put_u32(
                &mut tree,
                entry + 4,
                0x8000_0000 | (first_child_offset + index * dir_size) as u32,
            );
        }
        for index in 0..fanout {
            let child = first_child_offset + index * dir_size;
            test_fixtures::put_u16(&mut tree, child + 14, fanout as u16);
            for sub in 0..fanout {
                let entry = child + 16 + sub * 8;
                test_fixtures::put_u32(&mut tree, entry, sub as u32);
                // 指向 root（循环），深度上限保证不会无限递归，预算保证访问次数有界。
                test_fixtures::put_u32(&mut tree, entry + 4, 0x8000_0000 | root_dir_offset as u32);
            }
        }
        let tree_len = tree.len();
        let mut builder = PeBuilder::new(MACHINE_X64);
        let tree_rva = builder.place(&tree, 4);
        builder.set_dir(2, tree_rva, tree_len as u32);
        let fanout_path = root.write("fanout-rsrc.exe", &builder.finish());
        assert!(
            version_info(&fanout_path).is_none(),
            "高扇出畸形资源目录必须有界返回 None"
        );
    }

    /// Minor R73：`StringFileInfo` 子块畸形时不得丢弃已解析的 `VS_FIXEDFILEINFO`。
    #[test]
    fn version_blob_keeps_fixed_info_when_string_table_is_malformed() {
        let blob = test_fixtures::version_blob((2, 0, 1, 2), Some("2.0.1"), None);
        // 计算 StringFileInfo 子块的起点：6 字节块头 + UTF-16 key + NUL，对齐后是 52 字节值。
        let key_units = "VS_VERSION_INFO".encode_utf16().count();
        let value_start = align4(6 + key_units * 2 + 2);
        let children_start = align4(value_start + 52);
        assert!(children_start < blob.len());
        let mut malformed = blob;
        test_fixtures::put_u16(&mut malformed, children_start, 0xFFF0);
        let info = parse_version_blob(&malformed).expect("固定版本信息必须保留");
        assert_eq!(
            (info.major, info.minor, info.build, info.revision),
            (2, 0, 1, 2)
        );
        assert!(
            info.file_version_text.is_none(),
            "字符串表解析失败时文本可为 None，但 fixed 不得丢"
        );
    }

    // ─── 导出表 ──────────────────────────────────────────────────────────

    #[test]
    fn export_names_returns_found_missing_and_ordinals() {
        let root = TempDir::new("pe-exports");
        let path = root.write(
            "libmmbd64.dll",
            &pe_with_exports(
                MACHINE_X64,
                &["aacs_open", "aacs_decrypt_unit", "bdplus_init"],
            ),
        );
        let lookup = export_names(
            &path,
            &[
                "aacs_open",
                "aacs_decrypt_unit",
                "aacs_missing",
                "bdplus_init",
            ],
        )
        .expect("导出表应可解析");
        assert!(lookup.export_table_present);
        assert_eq!(lookup.named_exports, 3);
        assert_eq!(lookup.found.len(), 3);
        assert!(lookup.found.iter().any(|symbol| symbol.name == "aacs_open"));
        assert_eq!(lookup.missing, vec!["aacs_missing".to_string()]);
        assert_eq!(lookup.ordinals.len(), 3);
        // Base=1 + 表内序号（0/1/2）。
        assert_eq!(lookup.ordinals, vec![1, 2, 3]);
        assert!(lookup.contains("AACS_OPEN"), "匹配应大小写不敏感");
        assert!(!lookup.all_found());
    }

    #[test]
    fn export_names_without_export_table_is_empty_not_error() {
        let root = TempDir::new("pe-exports-absent");
        let path = root.write("plain.exe", &minimal_pe(MACHINE_X64));
        let lookup = export_names(&path, &["aacs_open"]).expect("无导出表应为空结果");
        assert!(!lookup.export_table_present);
        assert_eq!(lookup.named_exports, 0);
        assert!(lookup.found.is_empty());
        assert_eq!(lookup.missing, vec!["aacs_open".to_string()]);
    }

    #[test]
    fn export_names_handles_x86_export_table() {
        let root = TempDir::new("pe-exports-x86");
        let path = root.write(
            "libmmbd.dll",
            &pe_with_exports(MACHINE_X86, &["aacs_open", "aacs_decrypt_unit"]),
        );
        let lookup = export_names(&path, &["aacs_open", "aacs_decrypt_unit"]).unwrap();
        assert!(lookup.all_found());
        assert_eq!(arch_of(&path), Some(PeArch::X86));
    }

    #[test]
    fn export_names_rejects_oversized_name_table() {
        let root = TempDir::new("pe-exports-huge-names");
        let dir = export_dir_bytes(0, 1, 1, 100_000, 0x1000, 0x2000, 0x3000);
        let path = root.write("huge.dll", &pe_with_export_dir(MACHINE_X64, &dir));
        let error = export_names(&path, &["aacs_open"]).unwrap_err();
        assert!(
            matches!(
                error,
                PeError::ExportTableTooLarge {
                    what: "NumberOfNames",
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("安全上限"));
    }

    #[test]
    fn export_names_rejects_out_of_bounds_tables_and_ordinals() {
        let root = TempDir::new("pe-exports-oob");
        // Name Pointer Table RVA 越界。
        let dir = export_dir_bytes(0, 1, 1, 1, 0x1000, 0x7FFF_FF00, 0x2000);
        let path = root.write("oob-names.dll", &pe_with_export_dir(MACHINE_X64, &dir));
        assert!(matches!(
            export_names(&path, &["aacs_open"]),
            Err(PeError::Malformed(_))
        ));

        // 序号表索引越过函数表。
        let mut builder = PeBuilder::new(MACHINE_X64);
        let name_rva = builder.place(b"aacs_open\0", 1);
        let names_table = name_rva.to_le_bytes();
        let names_rva = builder.place(&names_table, 4);
        let ordinals_table = 9_999u16.to_le_bytes();
        let ordinals_rva = builder.place(&ordinals_table, 4);
        let functions_table = 0x1000u32.to_le_bytes();
        let functions_rva = builder.place(&functions_table, 4);
        let dir = export_dir_bytes(0, 1, 1, 1, functions_rva, names_rva, ordinals_rva);
        let dir_rva = builder.place(&dir, 4);
        builder.set_dir(0, dir_rva, 40);
        let path = root.write("oob-ordinal.dll", &builder.finish());
        let error = export_names(&path, &["aacs_open"]).unwrap_err();
        assert!(error.to_string().contains("序号"), "{error}");
    }

    #[test]
    fn export_names_enforces_name_region_budget() {
        let root = TempDir::new("pe-exports-name-region");
        // 600 个 ~160 字节的名字 → 名字区 > 64 KiB，应在累计阶段拒绝（防炸弹）。
        let names: Vec<String> = (0..600)
            .map(|index| format!("sym{index:04}{}", "a".repeat(150)))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let path = root.write("names-bomb.dll", &pe_with_exports(MACHINE_X64, &refs));
        let error = export_names(&path, &["aacs_open"]).unwrap_err();
        assert!(
            matches!(
                error,
                PeError::ExportTableTooLarge {
                    what: "导出名字区累计字节",
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn export_names_errors_on_truncated_or_non_pe_files() {
        let root = TempDir::new("pe-exports-broken");
        assert!(matches!(
            export_names(&root.write("stub.dll", b"stub"), &["aacs_open"]),
            Err(PeError::TooSmall { .. })
        ));
        assert!(matches!(
            export_names(&root.write("elf.so", b"\x7fELF\0\0\0\0"), &["aacs_open"]),
            Err(PeError::TooSmall { .. })
        ));
        let mut bytes = minimal_pe(MACHINE_X64);
        bytes[0x40..0x44].copy_from_slice(b"PX\0\0");
        assert!(matches!(
            export_names(&root.write("bad-signature.dll", &bytes), &["aacs_open"]),
            Err(PeError::NotPe)
        ));
        // 数据目录 RVA 越界。
        let mut bytes = minimal_pe(MACHINE_X64);
        test_fixtures::patch_data_directory(&mut bytes, MACHINE_X64, 0, 0x7FFF_FF00, 40);
        assert!(matches!(
            export_names(&root.write("bad-dir.dll", &bytes), &["aacs_open"]),
            Err(PeError::Malformed(_))
        ));
        // 节数据被截断（节原始大小超出文件）。
        let mut bytes = pe_with_exports(MACHINE_X64, &["aacs_open"]);
        bytes.truncate(bytes.len() / 2);
        let error = export_names(&root.write("truncated.dll", &bytes), &["aacs_open"]);
        assert!(error.is_err(), "截断文件必须报错: {error:?}");
    }

    #[test]
    fn malformed_headers_are_rejected_without_panic() {
        let root = TempDir::new("pe-malformed-headers");
        // e_lfanew 超出上限。
        let mut bytes = minimal_pe(MACHINE_X64);
        bytes[0x3C..0x40].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        assert!(matches!(
            export_names(&root.write("huge-offset.dll", &bytes), &["aacs_open"]),
            Err(PeError::Malformed(_))
        ));
        // 节数超上限。
        let mut bytes = minimal_pe(MACHINE_X64);
        test_fixtures::put_u16(&mut bytes, 0x46, 0xFFFF);
        assert!(matches!(
            export_names(&root.write("huge-sections.dll", &bytes), &["aacs_open"]),
            Err(PeError::Malformed(_))
        ));
        // 可选头 Magic 非法。
        let mut bytes = minimal_pe(MACHINE_X64);
        test_fixtures::put_u16(&mut bytes, 0x58, 0x1234);
        assert!(matches!(
            export_names(&root.write("bad-magic.dll", &bytes), &["aacs_open"]),
            Err(PeError::Malformed(_))
        ));
        // 可选头长度非法。
        let mut bytes = minimal_pe(MACHINE_X64);
        test_fixtures::put_u16(&mut bytes, 0x54, 0);
        assert!(matches!(
            export_names(&root.write("no-optional.dll", &bytes), &["aacs_open"]),
            Err(PeError::Malformed(_))
        ));
        // 截断到 DOS 头之后。
        let mut bytes = minimal_pe(MACHINE_X64);
        bytes.truncate(0x50);
        assert!(matches!(
            export_names(&root.write("truncated-headers.dll", &bytes), &["aacs_open"]),
            Err(PeError::TooSmall { .. }) | Err(PeError::Malformed(_))
        ));
    }

    fn fake_pe(machine: u16) -> Vec<u8> {
        crate::deps::test_support::fake_pe(machine)
    }

    #[test]
    fn version_info_tolerates_unaligned_vs_versioninfo_blocks() {
        // 真实 MakeMKV 2.0.0 的 VS_VERSIONINFO 存在 wLength 不含尾部 4 字节填充的非规范块
        // （如 FileVersion 块 wLength=46，下一块从 align4(312+46)=360 开始）；
        // 解析器必须按 4 字节对齐下一块，否则会提前终止并丢失字符串。
        let root = TempDir::new("pe-version-unaligned");
        let path = root.write(
            "unaligned.exe",
            &test_fixtures::pe_with_unaligned_version_text(),
        );
        let info = version_info(&path).expect("非规范对齐的版本资源也应可解析");
        assert_eq!((info.major, info.minor), (2, 1));
        assert_eq!(info.file_version_text.as_deref(), Some("v2.1.0"));
    }

    #[test]
    #[ignore = "只读真机核对（需要本机安装 MakeMKV；默认不跑，不依赖真实文件）"]
    fn real_makemkv_readonly_crosscheck() {
        // 人工只读核对用：只解析已安装 MakeMKV 的 PE 版本资源/导出表，不运行任何程序。
        // 默认测试集不会执行；未安装 MakeMKV 的机器直接跳过。
        let dir = std::path::PathBuf::from(r"C:\Program Files (x86)\MakeMKV");
        let exe = dir.join("makemkvcon64.exe");
        let dll = dir.join("libmmbd64.dll");
        if !exe.is_file() || !dll.is_file() {
            return;
        }
        let info = version_info(&exe).expect("makemkvcon version resource");
        assert_eq!(
            (info.major, info.minor, info.build, info.revision),
            (2, 0, 0, 0)
        );
        assert_eq!(info.file_version_text.as_deref(), Some("v2.0.0"));
        let dll_info = version_info(&dll).expect("libmmbd version resource");
        assert_eq!((dll_info.major, dll_info.minor), (1, 8));
        let wanted = [
            "aacs_open",
            "aacs_decrypt_unit",
            "aacs_open2",
            "bdplus_init",
            "bdplus_fixup",
            "mmbd_open",
        ];
        let lookup = export_names(&dll, &wanted).expect("libmmbd exports");
        println!(
            "makemkvcon={:?}; libmmbd={:?}; named_exports={} found={:?}",
            info.fixed_text(),
            dll_info.fixed_text(),
            lookup.named_exports,
            lookup
                .found
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(lookup.named_exports, 49);
        assert!(lookup.all_found());
        assert_eq!(arch_of(&dll), Some(PeArch::X64));
        assert_eq!(arch_of(&exe), Some(PeArch::X64));
    }
}

// ─── 程序化 PE 字节约（仅 `cfg(test)`；不会被加载/执行）───────────────────

/// 测试用 PE 字节构造器（最小可解析 PE；含 1 个 `.rdata` 节 + 16 个数据目录）。
#[cfg(test)]
pub(crate) mod test_fixtures {
    use super::{MACHINE_X64, MACHINE_X86};

    /// 节 RVA 基址。
    pub const SECTION_VA: u32 = 0x1000;
    /// 节原始数据在文件中的固定偏移。
    pub const SECTION_RAW_OFFSET: usize = 0x200;
    /// PE 签名偏移（`e_lfanew`）。
    pub const PE_HEADER_OFFSET: usize = 0x40;

    /// 真实 MakeMKV 2.0.0 `libmmbd64.dll` 导出的 49 个符号（只读 PE 导出表）：命名字符 49 个，序号 1..=49。
    pub const LIBMMBD_EXPORTS: &[&str] = &[
        "aacs_close",
        "aacs_decrypt_bus",
        "aacs_decrypt_unit",
        "aacs_free_rl",
        "aacs_get_basic_cci",
        "aacs_get_bdj_root_cert_hash",
        "aacs_get_bus_encryption",
        "aacs_get_content_cert_id",
        "aacs_get_device_binding_id",
        "aacs_get_device_nonce",
        "aacs_get_disc_id",
        "aacs_get_drl",
        "aacs_get_hrl",
        "aacs_get_mk",
        "aacs_get_mkb_version",
        "aacs_get_pmsn",
        "aacs_get_version",
        "aacs_get_vid",
        "aacs_init",
        "aacs_open",
        "aacs_open2",
        "aacs_open_device",
        "aacs_register_file",
        "aacs_select_title",
        "aacs_set_fopen",
        "bdplus_event",
        "bdplus_fixup",
        "bdplus_free",
        "bdplus_get_code_date",
        "bdplus_get_code_gen",
        "bdplus_init",
        "bdplus_m2ts",
        "bdplus_m2ts_close",
        "bdplus_mmap",
        "bdplus_psr",
        "bdplus_seek",
        "bdplus_set_fopen",
        "bdplus_set_mk",
        "bdplus_set_title",
        "bdplus_start",
        "mmbd_close",
        "mmbd_create_context",
        "mmbd_decrypt_unit",
        "mmbd_destroy_context",
        "mmbd_get_busenc",
        "mmbd_get_disc_id",
        "mmbd_get_mkb_version",
        "mmbd_get_version_string",
        "mmbd_open",
    ];

    /// 构造最小 PE 的构建器：payload 作为 `.rdata` 节内容；RVA 从 [`SECTION_VA`] 起线性映射。
    pub struct PeBuilder {
        machine: u16,
        payload: Vec<u8>,
        dirs: [(u32, u32); 16],
    }

    impl PeBuilder {
        /// 新建构建器。
        pub fn new(machine: u16) -> Self {
            Self {
                machine,
                payload: Vec::new(),
                dirs: [(0, 0); 16],
            }
        }

        /// 把一段数据放进 `.rdata` 节（按 `align` 对齐；返回其 RVA）。
        pub fn place(&mut self, bytes: &[u8], align: usize) -> u32 {
            let align = align.max(1);
            while self.payload.len() % align != 0 {
                self.payload.push(0);
            }
            let offset = self.payload.len();
            self.payload.extend_from_slice(bytes);
            SECTION_VA + offset as u32
        }

        /// 设置数据目录项（index/rva/size）。
        pub fn set_dir(&mut self, index: usize, rva: u32, size: u32) {
            self.dirs[index] = (rva, size);
        }

        /// 生成最终 PE 字节。
        pub fn finish(self) -> Vec<u8> {
            build_pe(self.machine, &self.payload, &self.dirs)
        }
    }

    fn align_up(value: usize, align: usize) -> usize {
        value.div_ceil(align) * align
    }

    /// 写 u16（测试夹具用）。
    pub fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    /// 写 u32（测试夹具用）。
    pub fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// x64 数据目录项的文件偏移（PE32 为 `0x58 + 92`，PE32+ 为 `0x58 + 112`）。
    pub fn data_directory_offset(machine: u16, index: usize) -> usize {
        let optional = PE_HEADER_OFFSET + 24;
        let base = if machine == MACHINE_X86 { 92 } else { 112 };
        optional + base + index * 8
    }

    /// 修改指定数据目录项（畸形头测试用）。
    pub fn patch_data_directory(bytes: &mut [u8], machine: u16, index: usize, rva: u32, size: u32) {
        let offset = data_directory_offset(machine, index);
        put_u32(bytes, offset, rva);
        put_u32(bytes, offset + 4, size);
    }

    /// 构造最小 PE（1 个空 `.rdata` 节；无数据目录）。
    pub fn minimal_pe(machine: u16) -> Vec<u8> {
        PeBuilder::new(machine).finish()
    }

    /// 构造 Export Directory 结构（40 字节）。
    pub fn export_dir_bytes(
        name_rva: u32,
        base_ordinal: u32,
        number_of_functions: u32,
        number_of_names: u32,
        address_of_functions: u32,
        address_of_names: u32,
        address_of_ordinals: u32,
    ) -> [u8; 40] {
        let mut dir = [0u8; 40];
        put_u32(&mut dir, 12, name_rva);
        put_u32(&mut dir, 16, base_ordinal);
        put_u32(&mut dir, 20, number_of_functions);
        put_u32(&mut dir, 24, number_of_names);
        put_u32(&mut dir, 28, address_of_functions);
        put_u32(&mut dir, 32, address_of_names);
        put_u32(&mut dir, 36, address_of_ordinals);
        dir
    }

    /// 构造带指定原始 Export Directory 的 PE（畸形表测试用）。
    pub fn pe_with_export_dir(machine: u16, dir: &[u8; 40]) -> Vec<u8> {
        let mut builder = PeBuilder::new(machine);
        let directory_rva = builder.place(dir, 4);
        builder.set_dir(0, directory_rva, 40);
        builder.finish()
    }

    fn place_export_table(builder: &mut PeBuilder, names: &[&str]) {
        let module_name_rva = builder.place(b"libmmbd64.dll\0", 1);
        let mut name_rvas = Vec::with_capacity(names.len());
        for name in names {
            let mut terminated = name.as_bytes().to_vec();
            terminated.push(0);
            name_rvas.push(builder.place(&terminated, 1));
        }
        let names_table: Vec<u8> = name_rvas.iter().flat_map(|rva| rva.to_le_bytes()).collect();
        let names_rva = builder.place(&names_table, 4);
        let ordinals_table: Vec<u8> = (0..names.len() as u16)
            .flat_map(|index| index.to_le_bytes())
            .collect();
        let ordinals_rva = builder.place(&ordinals_table, 4);
        let functions_table: Vec<u8> = (0..names.len())
            .flat_map(|_| 0x1000u32.to_le_bytes())
            .collect();
        let functions_rva = builder.place(&functions_table, 4);
        let directory = export_dir_bytes(
            module_name_rva,
            1,
            names.len() as u32,
            names.len() as u32,
            functions_rva,
            names_rva,
            ordinals_rva,
        );
        let directory_rva = builder.place(&directory, 4);
        builder.set_dir(0, directory_rva, 40);
    }

    /// 构造带导出表的 PE（名字/序号表齐全；`Base=1`）。
    pub fn pe_with_exports(machine: u16, names: &[&str]) -> Vec<u8> {
        let mut builder = PeBuilder::new(machine);
        place_export_table(&mut builder, names);
        builder.finish()
    }

    /// 构造带导出表的 PE（先塞 `padding` 个 0 字节，用于满足 >10 KiB 的大小门禁）。
    pub fn pe_with_padded_exports(machine: u16, names: &[&str], padding: usize) -> Vec<u8> {
        let mut builder = PeBuilder::new(machine);
        if padding > 0 {
            builder.place(&vec![0u8; padding], 4);
        }
        place_export_table(&mut builder, names);
        builder.finish()
    }

    /// 扩展一个 `VS_VERSIONINFO` 子块（key 以 NUL 结尾的 UTF-16，4 字节对齐）。
    fn version_block(
        key: &str,
        value_length: u16,
        value_type: u16,
        value: &[u8],
        children: &[u8],
    ) -> Vec<u8> {
        let mut out = vec![0u8; 6];
        for unit in key.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&[0, 0]);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(value);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(children);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        let length = out.len() as u16;
        put_u16(&mut out, 0, length);
        put_u16(&mut out, 2, value_length);
        put_u16(&mut out, 4, value_type);
        out
    }

    fn utf16_terminated(text: &str) -> (Vec<u8>, u16) {
        let mut bytes = Vec::new();
        let mut units = 0u16;
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
            units += 1;
        }
        bytes.extend_from_slice(&[0, 0]);
        (bytes, units + 1)
    }

    fn fixed_file_info(version: (u16, u16, u16, u16)) -> Vec<u8> {
        let (major, minor, build, revision) = version;
        let file_version_ms = (u32::from(major) << 16) | u32::from(minor);
        let file_version_ls = (u32::from(build) << 16) | u32::from(revision);
        let mut fixed = vec![0u8; 52];
        put_u32(&mut fixed, 0, 0xFEEF_04BD);
        put_u32(&mut fixed, 4, 0x0001_0000);
        put_u32(&mut fixed, 8, file_version_ms);
        put_u32(&mut fixed, 12, file_version_ls);
        put_u32(&mut fixed, 16, file_version_ms);
        put_u32(&mut fixed, 20, file_version_ls);
        put_u32(&mut fixed, 24, 0x3F);
        put_u32(&mut fixed, 32, 0x0004_0004);
        put_u32(&mut fixed, 36, 1);
        fixed
    }

    /// 构造 `VS_VERSIONINFO` 资源字节（可含 `StringFileInfo` 的 FileVersion/ProductVersion）。
    pub fn version_blob(
        version: (u16, u16, u16, u16),
        file_version_text: Option<&str>,
        product_version_text: Option<&str>,
    ) -> Vec<u8> {
        let mut strings = Vec::new();
        if let Some(text) = file_version_text {
            let (value, value_length) = utf16_terminated(text);
            strings.extend_from_slice(&version_block("FileVersion", value_length, 1, &value, &[]));
        }
        if let Some(text) = product_version_text {
            let (value, value_length) = utf16_terminated(text);
            strings.extend_from_slice(&version_block(
                "ProductVersion",
                value_length,
                1,
                &value,
                &[],
            ));
        }
        let string_table = version_block("040904b0", 0, 0, &[], &strings);
        let string_file_info = if file_version_text.is_some() || product_version_text.is_some() {
            version_block("StringFileInfo", 0, 0, &[], &string_table)
        } else {
            Vec::new()
        };
        version_block(
            "VS_VERSION_INFO",
            52,
            0,
            &fixed_file_info(version),
            &string_file_info,
        )
    }

    /// 构造 `FileVersion` 文本为非法 UTF-16（孤立代理项）的版本资源（非 UTF-16 防护测试用）。
    pub fn pe_with_invalid_version_text(version: (u16, u16, u16, u16)) -> Vec<u8> {
        let mut value = Vec::new();
        value.extend_from_slice(&0xD800u16.to_le_bytes());
        value.extend_from_slice(&[0, 0]);
        let string_block = {
            let mut block = vec![0u8; 6];
            for unit in "FileVersion".encode_utf16() {
                block.extend_from_slice(&unit.to_le_bytes());
            }
            block.extend_from_slice(&[0, 0]);
            while block.len() % 4 != 0 {
                block.push(0);
            }
            block.extend_from_slice(&value);
            while block.len() % 4 != 0 {
                block.push(0);
            }
            let length = block.len() as u16;
            put_u16(&mut block, 0, length);
            put_u16(&mut block, 2, 2);
            put_u16(&mut block, 4, 1);
            block
        };
        let string_table = version_block("040904b0", 0, 0, &[], &string_block);
        let string_file_info = version_block("StringFileInfo", 0, 0, &[], &string_table);
        let blob = version_block(
            "VS_VERSION_INFO",
            52,
            0,
            &fixed_file_info(version),
            &string_file_info,
        );
        let mut builder = PeBuilder::new(MACHINE_X64);
        let leaf_rva = builder.place(&blob, 4);
        let tree = version_resource_tree(leaf_rva, blob.len() as u32);
        let tree_rva = builder.place(&tree, 4);
        builder.set_dir(2, tree_rva, tree.len() as u32);
        builder.finish()
    }

    /// 构造资源目录树（RT_VERSION → name=1 → lang=0x409 → data entry；88 字节）。
    pub fn version_resource_tree(leaf_rva: u32, leaf_size: u32) -> Vec<u8> {
        let mut tree = vec![0u8; 88];
        // root：16 字节头 + 1 个 type 条目（id=16 → 子目录 offset 24）。
        put_u16(&mut tree, 14, 1);
        put_u32(&mut tree, 16, 16);
        put_u32(&mut tree, 20, 0x8000_0018);
        // type 目录（offset 24）：1 个 name 条目（id=1 → 子目录 offset 48）。
        put_u16(&mut tree, 24 + 14, 1);
        put_u32(&mut tree, 24 + 16, 1);
        put_u32(&mut tree, 24 + 20, 0x8000_0030);
        // name 目录（offset 48）：1 个 language 条目（0x409 → data entry offset 72）。
        put_u16(&mut tree, 48 + 14, 1);
        put_u32(&mut tree, 48 + 16, 0x409);
        put_u32(&mut tree, 48 + 20, 72);
        // data entry（offset 72）：data RVA / size / codepage / reserved。
        put_u32(&mut tree, 72, leaf_rva);
        put_u32(&mut tree, 76, leaf_size);
        tree
    }

    /// 构造带版本资源的 PE。
    pub fn pe_with_version(
        machine: u16,
        version: (u16, u16, u16, u16),
        file_version_text: Option<&str>,
        product_version_text: Option<&str>,
    ) -> Vec<u8> {
        let blob = version_blob(version, file_version_text, product_version_text);
        let mut builder = PeBuilder::new(machine);
        let leaf_rva = builder.place(&blob, 4);
        let tree = version_resource_tree(leaf_rva, blob.len() as u32);
        let tree_rva = builder.place(&tree, 4);
        builder.set_dir(2, tree_rva, tree.len() as u32);
        builder.finish()
    }

    /// 构造真实 MakeMKV 风格（块 `wLength` 不含尾部 4 字节对齐填充）的版本资源 PE。
    ///
    /// `VS_VERSIONINFO` 规范要求每个块的总长含对齐填充，但 MakeMKV 2.0.0 的 `makemkvcon64.exe`
    /// 存在 `FileVersion` 块 `wLength=46`（下一块从 `align4` 处开始）的非规范布局；解析器必须
    /// 按 4 字节对齐下一块才能拿到后续字符串（R71 真机回归）。
    pub fn pe_with_unaligned_version_text() -> Vec<u8> {
        fn unaligned_string_block(key: &str, text: &str) -> Vec<u8> {
            let mut out = vec![0u8; 6];
            for unit in key.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            out.extend_from_slice(&[0, 0]);
            while out.len() % 4 != 0 {
                out.push(0);
            }
            let (value, units) = utf16_terminated(text);
            out.extend_from_slice(&value);
            let value_end = out.len();
            // 下一块从 4 字节对齐处开始，但 wLength 只到 value_end（不含尾部填充）。
            while out.len() % 4 != 0 {
                out.push(0);
            }
            put_u16(&mut out, 0, value_end as u16);
            put_u16(&mut out, 2, units);
            put_u16(&mut out, 4, 1);
            out
        }
        let mut string_blocks = Vec::new();
        string_blocks.extend(unaligned_string_block("CompanyName", "GuinpinSoft inc"));
        string_blocks.extend(unaligned_string_block("FileVersion", "v2.1.0"));
        let string_table = version_block("040904b0", 0, 0, &[], &string_blocks);
        let string_file_info = version_block("StringFileInfo", 0, 0, &[], &string_table);
        let blob = version_block(
            "VS_VERSION_INFO",
            52,
            0,
            &fixed_file_info((2, 1, 0, 0)),
            &string_file_info,
        );
        let mut builder = PeBuilder::new(MACHINE_X64);
        let leaf_rva = builder.place(&blob, 4);
        let tree = version_resource_tree(leaf_rva, blob.len() as u32);
        let tree_rva = builder.place(&tree, 4);
        builder.set_dir(2, tree_rva, tree.len() as u32);
        builder.finish()
    }

    /// x64 MakeMKV CLI 夹具（PE 版本资源 2.0.0.0，`FileVersion` 原文 `v2.0.0`）。
    pub fn makemkvcon_exe() -> Vec<u8> {
        pe_with_version(MACHINE_X64, (2, 0, 0, 0), Some("v2.0.0"), None)
    }

    /// 合法 `libmmbd64.dll` 夹具：x64 PE、>10 KiB、含真实 MakeMKV 2.0.0 的 49 个导出。
    pub fn libmmbd_dll() -> Vec<u8> {
        pe_with_padded_exports(MACHINE_X64, LIBMMBD_EXPORTS, 11 * 1024)
    }

    /// 指定导出符号集合的「类 LibMMBD」DLL 夹具（x64、>10 KiB）。
    pub fn libmmbd_dll_with_exports(names: &[&str]) -> Vec<u8> {
        pe_with_padded_exports(MACHINE_X64, names, 11 * 1024)
    }

    fn build_pe(machine: u16, payload: &[u8], dirs: &[(u32, u32); 16]) -> Vec<u8> {
        let pe32_plus = machine != MACHINE_X86;
        let optional_size: usize = if pe32_plus { 240 } else { 224 };
        let section_table = PE_HEADER_OFFSET + 24 + optional_size;
        let aligned_payload = align_up(payload.len(), 0x200);
        let mut bytes = vec![0u8; SECTION_RAW_OFFSET + aligned_payload];

        // DOS header：`MZ` + `e_lfanew`。
        bytes[0] = b'M';
        bytes[1] = b'Z';
        put_u32(&mut bytes, 0x3C, PE_HEADER_OFFSET as u32);
        // PE 签名 + COFF 头。
        bytes[PE_HEADER_OFFSET..PE_HEADER_OFFSET + 4].copy_from_slice(b"PE\0\0");
        put_u16(&mut bytes, PE_HEADER_OFFSET + 4, machine);
        put_u16(&mut bytes, PE_HEADER_OFFSET + 6, 1);
        put_u16(&mut bytes, PE_HEADER_OFFSET + 20, optional_size as u16);
        // 可选头。
        let optional = PE_HEADER_OFFSET + 24;
        put_u16(&mut bytes, optional, if pe32_plus { 0x20B } else { 0x10B });
        let (section_alignment, file_alignment) = if pe32_plus { (32, 36) } else { (28, 32) };
        put_u32(&mut bytes, optional + section_alignment, 0x1000);
        put_u32(&mut bytes, optional + file_alignment, 0x200);
        let (size_of_image, size_of_headers) = if pe32_plus { (56, 60) } else { (52, 56) };
        put_u32(&mut bytes, optional + size_of_image, 0x2000);
        put_u32(
            &mut bytes,
            optional + size_of_headers,
            SECTION_RAW_OFFSET as u32,
        );
        let subsystem = if pe32_plus { 68 } else { 64 };
        put_u16(&mut bytes, optional + subsystem, 3);
        let number_rva = if pe32_plus { 108 } else { 88 };
        put_u32(&mut bytes, optional + number_rva, 16);
        let data_directory = if pe32_plus { 112 } else { 92 };
        for (index, (rva, size)) in dirs.iter().enumerate() {
            put_u32(&mut bytes, optional + data_directory + index * 8, *rva);
            put_u32(&mut bytes, optional + data_directory + index * 8 + 4, *size);
        }
        // 节表：`.rdata`（RVA 0x1000 / raw 0x200）。
        bytes[section_table..section_table + 8].copy_from_slice(b".rdata\0\0");
        put_u32(&mut bytes, section_table + 8, payload.len().max(1) as u32);
        put_u32(&mut bytes, section_table + 12, SECTION_VA);
        put_u32(
            &mut bytes,
            section_table + 16,
            align_up(payload.len(), 0x200) as u32,
        );
        put_u32(&mut bytes, section_table + 20, SECTION_RAW_OFFSET as u32);
        put_u32(&mut bytes, section_table + 36, 0x4000_0040);
        // 节数据。
        bytes[SECTION_RAW_OFFSET..SECTION_RAW_OFFSET + payload.len()].copy_from_slice(payload);
        bytes
    }
}
