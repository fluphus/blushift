//! Pure-Rust, read-only UDF 1.02–2.60 ISO reader for Blu-ray `BDMV/PLAYLIST/*.mpls`.
//!
//! Blu-ray images use OSTA UDF 2.50/2.60 with a **Metadata Partition** (a virtual
//! partition backed by the extents of a metadata file). This module implements just enough
//! of ECMA-167 / OSTA UDF to locate and read playlist files:
//!
//! 1. Anchor Volume Descriptor Pointer (tag 2) at sector 256, with bounded fallbacks.
//! 2. Main (then Reserve) Volume Descriptor Sequence: Partition Descriptor (tag 5) and
//!    Logical Volume Descriptor (tag 6), including Type 1 physical and Type 2 metadata
//!    partition maps.
//! 3. File Set Descriptor (tag 256) → root directory ICB.
//! 4. File Entry (tag 261) / Extended File Entry (tag 266) with short, long, extended or
//!    embedded allocation descriptors; continuation extents are followed with a hard limit.
//! 5. File Identifier Descriptors (tag 257) with OSTA CS0 names.
//!
//! Safety boundaries:
//! - zero external crates, zero `unsafe`;
//! - every slice/offset is checked or saturating; malformed images return an error instead of
//!   panicking;
//! - MPLS files are capped at [`MAX_MPLS_BYTES`], directories at [`MAX_DIRECTORY_BYTES`] and
//!   playlist entries at [`MAX_AUTO_PLAYLISTS`].

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::mpls::{self, IsoPlaylistProvider, MAX_AUTO_PLAYLISTS, MAX_MPLS_BYTES};
use super::{coded, codes};

/// ISO sector size used for AVDP / volume descriptor locations (ECMA-167).
pub const ISO_BLOCK_SIZE: u64 = 2048;
/// Maximum directory file data read into memory (Blu-ray directories are tiny).
pub const MAX_DIRECTORY_BYTES: u64 = 8 * 1024 * 1024;

const MAX_VOLUME_DESCRIPTORS: u64 = 256;
const MAX_VOLUME_DESCRIPTOR_BYTES: usize = 64 * 1024;
const MAX_PARTITION_MAPS: usize = 64;
const MAX_FILE_ENTRY_BYTES: u64 = 64 * 1024;
const MAX_ALLOCATION_DESCRIPTORS: usize = 4096;
const MAX_EXTENT_CHAIN: usize = 64;
const MAX_DIRECTORY_ENTRIES: usize = 65_536;
const NO_BLOCK: u32 = u32::MAX;
const EXTENT_LENGTH_MASK: u32 = 0x3fff_ffff;

// ---------------------------------------------------------------------------
// Bounded byte helpers
// ---------------------------------------------------------------------------

fn little_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn little_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn little_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn tag_checksum_ok(bytes: &[u8]) -> bool {
    let Some(tag) = bytes.get(..16) else {
        return false;
    };
    let expected = tag[4];
    let sum = tag
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != 4)
        .fold(0u8, |sum, (_, byte)| sum.wrapping_add(*byte));
    sum == expected
}

fn checked_block_bytes(block: u32, block_size: u64) -> Option<u64> {
    u64::from(block).checked_mul(block_size)
}

/// Decode an OSTA CS0 compressed Unicode string (8-bit Latin-1 or 16-bit UTF-16BE).
fn decode_osta(bytes: &[u8]) -> Option<String> {
    let (&compression_id, payload) = bytes.split_first()?;
    let decoded = match compression_id {
        8 => payload
            .iter()
            .map(|byte| char::from(*byte))
            .collect::<String>(),
        16 => {
            if payload.len() % 2 != 0 {
                return None;
            }
            let units: Vec<u16> = payload
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16(&units).ok()?
        }
        _ => return None,
    };
    Some(decoded.trim_end_matches('\0').to_string())
}

// ---------------------------------------------------------------------------
// Low-level image reader
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct BlockReader {
    file: File,
    file_len: u64,
}

impl BlockReader {
    fn read_at(&self, offset: u64, length: usize) -> Result<Vec<u8>, String> {
        let length_u64 = u64::try_from(length).map_err(|_| "读取长度超出 u64".to_string())?;
        let end = offset
            .checked_add(length_u64)
            .ok_or_else(|| format!("镜像偏移溢出：offset={offset} length={length}"))?;
        if end > self.file_len {
            return Err(format!(
                "镜像截断：读取 offset={offset} 长度={length}，镜像仅 {} 字节",
                self.file_len
            ));
        }
        let mut buffer = vec![0u8; length];
        let mut handle = &self.file;
        handle
            .seek(SeekFrom::Start(offset))
            .map_err(|error| format!("定位镜像偏移 {offset} 失败：{error}"))?;
        handle
            .read_exact(&mut buffer)
            .map_err(|error| format!("读取镜像偏移 {offset}（{length} 字节）失败：{error}"))?;
        Ok(buffer)
    }

    fn read_up_to(&self, offset: u64, maximum: usize) -> Result<Vec<u8>, String> {
        if offset >= self.file_len {
            return Err(format!(
                "镜像截断：偏移 {offset} 已超过镜像大小 {}",
                self.file_len
            ));
        }
        let available = self.file_len - offset;
        let length = usize::try_from(available)
            .unwrap_or(usize::MAX)
            .min(maximum);
        self.read_at(offset, length)
    }
}

// ---------------------------------------------------------------------------
// UDF structures
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ExtentAd {
    length: u32,
    location: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LongAd {
    length: u32,
    block: u32,
    partition: u16,
}

impl LongAd {
    fn parse(bytes: &[u8], offset: usize) -> Option<Self> {
        Some(Self {
            length: little_u32(bytes, offset)?,
            block: little_u32(bytes, offset.checked_add(4)?)?,
            partition: little_u16(bytes, offset.checked_add(8)?)?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct PartitionInfo {
    start_block: u32,
    block_count: u32,
}

#[derive(Debug, Clone, Copy)]
struct AdExtent {
    byte_len: u64,
    block: u32,
    partition: u16,
    extent_type: u8,
}

#[derive(Debug, Clone, Copy)]
struct MetadataExtent {
    stream_offset: u64,
    byte_len: u64,
    disk_offset: Option<u64>,
}

#[derive(Debug)]
enum PartitionMap {
    Physical {
        info: PartitionInfo,
    },
    Metadata {
        extents: Vec<MetadataExtent>,
        alloc_unit_size: u32,
    },
    Unsupported,
}

#[derive(Debug)]
struct FileEntryInfo {
    info_len: u64,
    is_directory: bool,
    extents: Vec<AdExtent>,
    inline_data: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct DirEntry {
    name: String,
    icb: LongAd,
}

#[derive(Debug)]
enum RawPartitionMap {
    Physical {
        partition_number: u16,
    },
    Metadata {
        partition_number: u16,
        metadata_file_loc: u32,
        metadata_mirror_loc: u32,
        alloc_unit_size: u32,
    },
    Unsupported,
}

#[derive(Debug)]
struct LogicalVolume {
    logical_block_size: u32,
    fsd: LongAd,
    maps: Vec<RawPartitionMap>,
}

// ---------------------------------------------------------------------------
// Partition-map aware reader
// ---------------------------------------------------------------------------

struct MapReader<'a> {
    reader: &'a BlockReader,
    maps: &'a [PartitionMap],
    block_size: u64,
}

impl MapReader<'_> {
    fn read(&self, partition: u16, block: u32, length: usize) -> Result<Vec<u8>, String> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let map = self.maps.get(usize::from(partition)).ok_or_else(|| {
            format!(
                "分区引用越界：ref={partition}（共 {} 个分区映射）",
                self.maps.len()
            )
        })?;
        match map {
            PartitionMap::Physical { info } => {
                if info.block_count > 0 {
                    let block_len = u64::try_from(length)
                        .map_err(|_| "读取长度超出 u64".to_string())?
                        .div_ceil(self.block_size);
                    let end = u64::from(block)
                        .checked_add(block_len)
                        .ok_or_else(|| "分区块号溢出".to_string())?;
                    if end > u64::from(info.block_count) {
                        return Err(format!(
                            "分区读取越界：ref={partition} block={block} 长度={length}，\
                             分区仅 {} 块",
                            info.block_count
                        ));
                    }
                }
                let block_offset = checked_block_bytes(block, self.block_size)
                    .ok_or_else(|| "分区块偏移溢出".to_string())?;
                let partition_offset = checked_block_bytes(info.start_block, self.block_size)
                    .ok_or_else(|| "分区起始偏移溢出".to_string())?;
                let offset = partition_offset
                    .checked_add(block_offset)
                    .ok_or_else(|| "分区物理偏移溢出".to_string())?;
                self.reader
                    .read_at(offset, length)
                    .map_err(|error| format!("读取分区 {partition} 块 {block} 失败：{error}"))
            }
            PartitionMap::Metadata {
                extents,
                alloc_unit_size,
            } => {
                // AllocationUnitSize only describes metadata-file allocation granularity;
                // logical block N is still byte N * logical_block_size of the metadata file.
                let _allocation_unit_size = *alloc_unit_size;
                if extents.is_empty() {
                    return Err("元数据分区没有可用的 Metadata File extents".to_string());
                }
                let start = checked_block_bytes(block, self.block_size)
                    .ok_or_else(|| "元数据分区块偏移溢出".to_string())?;
                let end = start
                    .checked_add(u64::try_from(length).map_err(|_| "读取长度超出 u64".to_string())?)
                    .ok_or_else(|| "元数据分区读取范围溢出".to_string())?;
                let mut output = Vec::with_capacity(length);
                let mut position = start;
                while position < end {
                    let index = extents.partition_point(|extent| {
                        extent.stream_offset.saturating_add(extent.byte_len) <= position
                    });
                    let Some(extent) = extents.get(index) else {
                        return Err(format!(
                            "元数据分区读取越界：stream offset {position} 超出 Metadata File 末尾"
                        ));
                    };
                    if position < extent.stream_offset {
                        let gap = (extent.stream_offset - position).min(end - position);
                        let gap_len = usize::try_from(gap).unwrap_or(usize::MAX);
                        output.resize(output.len().saturating_add(gap_len), 0);
                        position = position.saturating_add(gap);
                        continue;
                    }
                    let extent_end = extent.stream_offset.saturating_add(extent.byte_len);
                    let take = (extent_end - position).min(end - position);
                    let take_len = usize::try_from(take).map_err(|_| "读取长度超出 usize")?;
                    match extent.disk_offset {
                        Some(disk_offset) => {
                            let at = disk_offset
                                .checked_add(position - extent.stream_offset)
                                .ok_or_else(|| "元数据 extent 物理偏移溢出".to_string())?;
                            let bytes = self
                                .reader
                                .read_at(at, take_len)
                                .map_err(|error| format!("读取元数据 extent 失败：{error}"))?;
                            output.extend_from_slice(&bytes);
                        }
                        None => output.resize(output.len().saturating_add(take_len), 0),
                    }
                    position = position.saturating_add(take);
                }
                Ok(output)
            }
            PartitionMap::Unsupported => Err(format!(
                "不支持的分区映射类型（分区引用 {partition}）：需要 UDF 物理/元数据分区"
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Descriptor parsing
// ---------------------------------------------------------------------------

fn parse_partition_descriptor(
    block: &[u8],
    partitions: &mut BTreeMap<u16, PartitionInfo>,
) -> Result<(), String> {
    if little_u16(block, 0) != Some(5) {
        return Err("分区描述符 tag 不是 5".to_string());
    }
    if !tag_checksum_ok(block) {
        return Err("分区描述符 tag 校验和损坏".to_string());
    }
    let partition_number =
        little_u16(block, 22).ok_or_else(|| "分区描述符缺少分区号".to_string())?;
    let start_block = little_u32(block, 188).ok_or_else(|| "分区描述符缺少起始块".to_string())?;
    let block_count = little_u32(block, 192).ok_or_else(|| "分区描述符缺少长度".to_string())?;
    partitions.insert(
        partition_number,
        PartitionInfo {
            start_block,
            block_count,
        },
    );
    Ok(())
}

fn parse_logical_volume(block: &[u8]) -> Result<LogicalVolume, String> {
    if little_u16(block, 0) != Some(6) {
        return Err("逻辑卷描述符 tag 不是 6".to_string());
    }
    if !tag_checksum_ok(block) {
        return Err("逻辑卷描述符 tag 校验和损坏".to_string());
    }
    let logical_block_size = little_u32(block, 212).unwrap_or(0);
    let fsd = LongAd::parse(block, 248)
        .ok_or_else(|| "逻辑卷描述符缺少 File Set Descriptor 位置".to_string())?;
    let table_length = usize::try_from(little_u32(block, 264).unwrap_or(0)).unwrap_or(usize::MAX);
    let map_count = usize::try_from(little_u32(block, 268).unwrap_or(0)).unwrap_or(usize::MAX);
    if map_count == 0 {
        return Err("逻辑卷描述符没有任何分区映射".to_string());
    }
    if map_count > MAX_PARTITION_MAPS {
        return Err(format!(
            "分区映射数量异常：{map_count}（上限 {MAX_PARTITION_MAPS}）"
        ));
    }
    if table_length == 0 {
        return Err("逻辑卷描述符分区映射表长度为 0".to_string());
    }
    let table_end = 440usize
        .checked_add(table_length)
        .ok_or_else(|| "分区映射表长度溢出".to_string())?;
    let table = block
        .get(440..table_end)
        .ok_or_else(|| "分区映射表超出逻辑卷描述符边界".to_string())?;

    let mut maps = Vec::with_capacity(map_count);
    let mut cursor = 0usize;
    for _ in 0..map_count {
        let header = table
            .get(cursor..cursor.saturating_add(2))
            .ok_or_else(|| "分区映射表截断".to_string())?;
        let map_type = header[0];
        let map_length = usize::from(header[1]);
        if map_length < 2 {
            return Err(format!("分区映射长度非法：{map_length}"));
        }
        let entry_end = cursor
            .checked_add(map_length)
            .ok_or_else(|| "分区映射长度溢出".to_string())?;
        let map = table
            .get(cursor..entry_end)
            .ok_or_else(|| "分区映射超出映射表边界".to_string())?;
        match map_type {
            1 => {
                if map_length < 6 {
                    return Err(format!("物理分区映射长度过短：{map_length}"));
                }
                maps.push(RawPartitionMap::Physical {
                    partition_number: little_u16(map, 4).unwrap_or(0),
                });
            }
            2 => {
                if map_length < 64 {
                    return Err(format!("元数据分区映射长度过短：{map_length}"));
                }
                let is_metadata = map.get(4..28).is_some_and(|entity| {
                    entity
                        .windows(23)
                        .any(|window| window == b"*UDF Metadata Partition")
                });
                if is_metadata {
                    maps.push(RawPartitionMap::Metadata {
                        partition_number: little_u16(map, 36).unwrap_or(0),
                        metadata_file_loc: little_u32(map, 40).unwrap_or(NO_BLOCK),
                        metadata_mirror_loc: little_u32(map, 44).unwrap_or(NO_BLOCK),
                        alloc_unit_size: little_u32(map, 52).unwrap_or(1),
                    });
                } else {
                    maps.push(RawPartitionMap::Unsupported);
                }
            }
            _ => maps.push(RawPartitionMap::Unsupported),
        }
        cursor = entry_end;
    }
    if maps.len() != map_count {
        return Err("分区映射数量与映射表不一致".to_string());
    }
    Ok(LogicalVolume {
        logical_block_size,
        fsd,
        maps,
    })
}

fn parse_descriptor_sequence(
    reader: &BlockReader,
    extent: ExtentAd,
    partitions: &mut BTreeMap<u16, PartitionInfo>,
) -> Result<Option<LogicalVolume>, String> {
    if extent.length == 0 || extent.location == 0 {
        return Ok(None);
    }
    let descriptor_slots =
        (u64::from(extent.length).div_ceil(ISO_BLOCK_SIZE)).min(MAX_VOLUME_DESCRIPTORS);
    let mut logical_volume: Option<LogicalVolume> = None;
    let mut index = 0u64;
    while index < descriptor_slots {
        let sector = u64::from(extent.location)
            .checked_add(index)
            .ok_or_else(|| "卷描述符序列扇区号溢出".to_string())?;
        let offset = sector
            .checked_mul(ISO_BLOCK_SIZE)
            .ok_or_else(|| "卷描述符序列偏移溢出".to_string())?;
        if offset >= reader.file_len {
            return Err(format!("卷描述符序列超出镜像末尾（sector {sector}）"));
        }
        let block = reader.read_at(offset, ISO_BLOCK_SIZE as usize)?;
        let tag = little_u16(&block, 0).unwrap_or(0);
        match tag {
            0 => break,
            8 => break,
            5 => parse_partition_descriptor(&block, partitions)?,
            6 => {
                let table_length =
                    usize::try_from(little_u32(&block, 264).unwrap_or(0)).unwrap_or(usize::MAX);
                let descriptor_bytes = 440usize
                    .checked_add(table_length)
                    .ok_or_else(|| "逻辑卷描述符长度溢出".to_string())?;
                if descriptor_bytes > MAX_VOLUME_DESCRIPTOR_BYTES {
                    return Err(format!(
                        "逻辑卷描述符过大：{descriptor_bytes} 字节\
                         （上限 {MAX_VOLUME_DESCRIPTOR_BYTES}）"
                    ));
                }
                let full = if descriptor_bytes > block.len() {
                    reader.read_at(offset, descriptor_bytes)?
                } else {
                    block
                };
                logical_volume = Some(parse_logical_volume(&full)?);
                let consumed = u64::try_from(descriptor_bytes.div_ceil(ISO_BLOCK_SIZE as usize))
                    .unwrap_or(1)
                    .max(1);
                index = index.saturating_add(consumed);
                continue;
            }
            _ => {}
        }
        index = index.saturating_add(1);
    }
    Ok(logical_volume)
}

fn find_anchor(reader: &BlockReader) -> Result<(ExtentAd, ExtentAd), String> {
    let total_sectors = reader.file_len / ISO_BLOCK_SIZE;
    let mut candidates: Vec<u64> = vec![
        256,
        total_sectors.saturating_sub(257),
        total_sectors.saturating_sub(1),
        512,
    ];
    candidates.sort_unstable();
    candidates.dedup();
    for sector in candidates {
        let offset = sector
            .checked_mul(ISO_BLOCK_SIZE)
            .ok_or_else(|| "AVDP 偏移溢出".to_string())?;
        let Ok(block) = reader.read_at(offset, 512) else {
            continue;
        };
        if little_u16(&block, 0) != Some(2) || !tag_checksum_ok(&block) {
            continue;
        }
        let main = ExtentAd {
            length: little_u32(&block, 16).unwrap_or(0),
            location: little_u32(&block, 20).unwrap_or(0),
        };
        let reserve = ExtentAd {
            length: little_u32(&block, 24).unwrap_or(0),
            location: little_u32(&block, 28).unwrap_or(0),
        };
        if main.length > 0 || reserve.length > 0 {
            return Ok((main, reserve));
        }
    }
    Err(format!(
        "未找到 Anchor Volume Descriptor Pointer（tag 2；已试 sector 256 / {} / {} / 512）",
        total_sectors.saturating_sub(257),
        total_sectors.saturating_sub(1)
    ))
}

// ---------------------------------------------------------------------------
// Allocation descriptors / file entries
// ---------------------------------------------------------------------------

struct RawFileEntry {
    info_len: u64,
    file_type: u8,
    ad_type: u8,
    ad_area: Vec<u8>,
}

fn parse_file_entry_bytes(bytes: &[u8]) -> Result<RawFileEntry, String> {
    let tag = little_u16(bytes, 0).ok_or_else(|| "文件条目截断".to_string())?;
    let (header_size, ea_offset) = match tag {
        261 => (176usize, 168usize),
        266 => (216usize, 208usize),
        other => {
            return Err(format!(
                "文件条目 tag 非法：{other}（期望 261 File Entry 或 266 Extended File Entry）"
            ))
        }
    };
    if bytes.len() < header_size {
        return Err(format!(
            "文件条目截断：需要 {header_size} 字节，实际 {}",
            bytes.len()
        ));
    }
    if !tag_checksum_ok(bytes) {
        return Err("文件条目 tag 校验和损坏".to_string());
    }
    let info_len = little_u64(bytes, 56).ok_or_else(|| "文件条目缺少信息长度".to_string())?;
    let file_type = bytes.get(27).copied().unwrap_or(0);
    let flags = little_u16(bytes, 34).unwrap_or(0);
    let ad_type = (flags & 0x0007) as u8;
    if ad_type > 3 {
        return Err(format!("不支持的文件条目分配描述符类型：{ad_type}"));
    }
    let l_ea = usize::try_from(little_u32(bytes, ea_offset).unwrap_or(0))
        .map_err(|_| "扩展属性长度超出 usize".to_string())?;
    let l_ad = usize::try_from(little_u32(bytes, ea_offset + 4).unwrap_or(0))
        .map_err(|_| "分配描述符长度超出 usize".to_string())?;
    let ad_start = header_size
        .checked_add(l_ea)
        .ok_or_else(|| "扩展属性长度溢出".to_string())?;
    let ad_end = ad_start
        .checked_add(l_ad)
        .ok_or_else(|| "分配描述符长度溢出".to_string())?;
    let ad_area = bytes
        .get(ad_start..ad_end)
        .ok_or_else(|| {
            format!(
                "文件条目分配描述符越界：需要 [{ad_start}..{ad_end}]，实际 {} 字节",
                bytes.len()
            )
        })?
        .to_vec();
    Ok(RawFileEntry {
        info_len,
        file_type,
        ad_type,
        ad_area,
    })
}

fn parse_allocation_descriptors(
    ad_type: u8,
    area: &[u8],
    short_partition: u16,
) -> Result<Vec<AdExtent>, String> {
    let step = match ad_type {
        0 => 8usize,
        1 => 16usize,
        2 => 20usize,
        other => return Err(format!("不支持的分配描述符类型：{other}")),
    };
    let mut extents = Vec::new();
    for chunk in area.chunks_exact(step) {
        let raw = little_u32(chunk, 0).unwrap_or(0);
        let extent_type = (raw >> 30) as u8;
        let byte_len = u64::from(raw & EXTENT_LENGTH_MASK);
        if byte_len == 0 && extent_type != 3 {
            continue;
        }
        let (block, partition) = match ad_type {
            0 => (little_u32(chunk, 4).unwrap_or(0), short_partition),
            1 => (
                little_u32(chunk, 4).unwrap_or(0),
                little_u16(chunk, 8).unwrap_or(0),
            ),
            _ => (
                little_u32(chunk, 12).unwrap_or(0),
                little_u16(chunk, 16).unwrap_or(0),
            ),
        };
        extents.push(AdExtent {
            byte_len,
            block,
            partition,
            extent_type,
        });
        if extents.len() > MAX_ALLOCATION_DESCRIPTORS {
            return Err(format!(
                "分配描述符数量异常（上限 {MAX_ALLOCATION_DESCRIPTORS}）"
            ));
        }
    }
    Ok(extents)
}

fn collect_extents(
    reader: &BlockReader,
    maps: &[PartitionMap],
    block_size: u64,
    ad_type: u8,
    area: &[u8],
    short_partition: u16,
) -> Result<Vec<AdExtent>, String> {
    let map_reader = MapReader {
        reader,
        maps,
        block_size,
    };
    let mut all = Vec::new();
    let mut current = area.to_vec();
    let mut chain = 0usize;
    loop {
        let descriptors = parse_allocation_descriptors(ad_type, &current, short_partition)?;
        let mut next: Option<AdExtent> = None;
        for descriptor in descriptors {
            if descriptor.extent_type == 3 {
                next = Some(descriptor);
                break;
            }
            all.push(descriptor);
            if all.len() > MAX_ALLOCATION_DESCRIPTORS {
                return Err(format!(
                    "分配描述符数量异常（上限 {MAX_ALLOCATION_DESCRIPTORS}）"
                ));
            }
        }
        let Some(continuation) = next else {
            return Ok(all);
        };
        chain += 1;
        if chain > MAX_EXTENT_CHAIN {
            return Err(format!("分配描述符续延链过深（上限 {MAX_EXTENT_CHAIN}）"));
        }
        let length = usize::try_from(continuation.byte_len)
            .map_err(|_| "续延分配描述符长度超出 usize".to_string())?;
        if length == 0 || u64::try_from(length).unwrap_or(u64::MAX) > MAX_FILE_ENTRY_BYTES {
            return Err(format!(
                "续延分配描述符长度非法：{length}（上限 {MAX_FILE_ENTRY_BYTES}）"
            ));
        }
        let bytes = map_reader.read(continuation.partition, continuation.block, length)?;
        current = if little_u16(&bytes, 0) == Some(258) {
            let l_ad = usize::try_from(little_u32(&bytes, 20).unwrap_or(0))
                .map_err(|_| "续延分配描述符长度超出 usize".to_string())?;
            let start = 24usize;
            let end = start
                .checked_add(l_ad)
                .ok_or_else(|| "续延分配描述符长度溢出".to_string())?;
            bytes
                .get(start..end)
                .ok_or_else(|| "续延分配描述符越界".to_string())?
                .to_vec()
        } else {
            bytes
        };
    }
}

fn build_metadata_extents(
    reader: &BlockReader,
    maps: &[PartitionMap],
    block_size: u64,
    extents: &[AdExtent],
) -> Result<Vec<MetadataExtent>, String> {
    let mut output = Vec::new();
    let mut stream_offset = 0u64;
    for extent in extents {
        if extent.byte_len == 0 {
            continue;
        }
        let disk_offset = if extent.extent_type == 0 {
            let map = maps.get(usize::from(extent.partition)).ok_or_else(|| {
                format!(
                    "元数据文件 extent 引用越界：分区映射 {}（共 {}）",
                    extent.partition,
                    maps.len()
                )
            })?;
            match map {
                PartitionMap::Physical { info } => {
                    let block_offset = checked_block_bytes(extent.block, block_size)
                        .ok_or_else(|| "元数据文件 extent 块偏移溢出".to_string())?;
                    let base = checked_block_bytes(info.start_block, block_size)
                        .ok_or_else(|| "元数据文件分区偏移溢出".to_string())?;
                    let offset = base
                        .checked_add(block_offset)
                        .ok_or_else(|| "元数据文件物理偏移溢出".to_string())?;
                    let end = offset
                        .checked_add(extent.byte_len)
                        .ok_or_else(|| "元数据文件 extent 长度溢出".to_string())?;
                    if end > reader.file_len {
                        return Err(format!(
                            "元数据文件 extent 超出镜像：offset={offset} len={}",
                            extent.byte_len
                        ));
                    }
                    Some(offset)
                }
                PartitionMap::Metadata { .. } => {
                    return Err("元数据文件 extent 不能再次引用元数据分区".to_string())
                }
                PartitionMap::Unsupported => {
                    return Err("元数据文件 extent 引用了不支持的分区映射".to_string())
                }
            }
        } else {
            None
        };
        output.push(MetadataExtent {
            stream_offset,
            byte_len: extent.byte_len,
            disk_offset,
        });
        stream_offset = stream_offset.saturating_add(extent.byte_len);
    }
    Ok(output)
}

fn matches_physical_partition(
    maps: &[PartitionMap],
    partition_number: u16,
    partition: PartitionInfo,
) -> Option<u16> {
    let _ = partition_number;
    maps.iter().enumerate().find_map(|(index, map)| match map {
        PartitionMap::Physical { info }
            if info.start_block == partition.start_block
                && info.block_count == partition.block_count =>
        {
            u16::try_from(index).ok()
        }
        _ => None,
    })
}

fn read_metadata_file_extents(
    reader: &BlockReader,
    maps: &[PartitionMap],
    block_size: u64,
    partition: PartitionInfo,
    partition_number: u16,
    metadata_file_loc: u32,
) -> Result<Vec<MetadataExtent>, String> {
    let block = partition
        .start_block
        .checked_add(metadata_file_loc)
        .ok_or_else(|| "Metadata File 位置溢出".to_string())?;
    let offset = checked_block_bytes(block, block_size)
        .ok_or_else(|| "Metadata File 物理偏移溢出".to_string())?;
    let bytes = reader
        .read_up_to(
            offset,
            usize::try_from(MAX_FILE_ENTRY_BYTES).unwrap_or(64 * 1024),
        )
        .map_err(|error| format!("读取 Metadata File ICB 失败：{error}"))?;
    let entry = parse_file_entry_bytes(&bytes)?;
    if entry.ad_type == 3 {
        return Err("Metadata File ICB 不能使用内联数据".to_string());
    }
    let short_partition =
        matches_physical_partition(maps, partition_number, partition).unwrap_or(0);
    let descriptors = collect_extents(
        reader,
        maps,
        block_size,
        entry.ad_type,
        &entry.ad_area,
        short_partition,
    )?;
    build_metadata_extents(reader, maps, block_size, &descriptors)
}

// ---------------------------------------------------------------------------
// Volume
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct UdfVolume {
    reader: BlockReader,
    block_size: u64,
    maps: Vec<PartitionMap>,
    root: LongAd,
}

impl UdfVolume {
    fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|error| format!("无法打开 ISO 镜像（{}）：{error}", path.display()))?;
        let file_len = file
            .metadata()
            .map_err(|error| format!("无法读取 ISO 镜像信息（{}）：{error}", path.display()))?
            .len();
        if file_len < ISO_BLOCK_SIZE {
            return Err(format!(
                "ISO 镜像过小：{file_len} 字节（至少一个 {ISO_BLOCK_SIZE} 字节扇区）"
            ));
        }
        let reader = BlockReader { file, file_len };
        let (main, reserve) = find_anchor(&reader)?;
        let mut partitions = BTreeMap::new();
        let main_result = parse_descriptor_sequence(&reader, main, &mut partitions);
        let logical_volume = match main_result {
            Ok(Some(volume)) => volume,
            _ => match parse_descriptor_sequence(&reader, reserve, &mut partitions) {
                Ok(Some(volume)) => volume,
                Ok(None) => {
                    return Err("主/备用卷描述符序列中未找到逻辑卷描述符（tag 6）".to_string())
                }
                Err(error) => return Err(error),
            },
        };
        if logical_volume.fsd.length == 0 {
            return Err("逻辑卷描述符的 File Set Descriptor 长度为 0".to_string());
        }
        let block_size = match logical_volume.logical_block_size {
            512..=65_536 if logical_volume.logical_block_size.is_power_of_two() => {
                u64::from(logical_volume.logical_block_size)
            }
            _ => ISO_BLOCK_SIZE,
        };
        let mut map_slots: Vec<Option<PartitionMap>> =
            Vec::with_capacity(logical_volume.maps.len());
        for raw in &logical_volume.maps {
            match raw {
                RawPartitionMap::Physical { partition_number } => {
                    let info = partitions.get(partition_number).copied().ok_or_else(|| {
                        format!(
                            "分区映射引用了不存在的分区号 {partition_number}（缺少分区描述符 tag 5）"
                        )
                    })?;
                    map_slots.push(Some(PartitionMap::Physical { info }));
                }
                RawPartitionMap::Metadata { .. } => map_slots.push(None),
                RawPartitionMap::Unsupported => map_slots.push(Some(PartitionMap::Unsupported)),
            }
        }
        for (index, raw) in logical_volume.maps.iter().enumerate() {
            if let RawPartitionMap::Metadata {
                partition_number,
                metadata_file_loc,
                metadata_mirror_loc,
                alloc_unit_size,
            } = raw
            {
                let info = partitions
                    .get(partition_number)
                    .copied()
                    .ok_or_else(|| format!("元数据分区引用了不存在的分区号 {partition_number}"))?;
                let physical_maps: Vec<PartitionMap> = map_slots
                    .iter()
                    .map(|slot| match slot {
                        Some(PartitionMap::Physical { info }) => {
                            PartitionMap::Physical { info: *info }
                        }
                        _ => PartitionMap::Unsupported,
                    })
                    .collect();
                let mut first_error: Option<String> = None;
                let mut extents: Option<Vec<MetadataExtent>> = None;
                for location in [*metadata_file_loc, *metadata_mirror_loc] {
                    if location == NO_BLOCK {
                        continue;
                    }
                    match read_metadata_file_extents(
                        &reader,
                        &physical_maps,
                        block_size,
                        info,
                        *partition_number,
                        location,
                    ) {
                        Ok(found) if !found.is_empty() => {
                            extents = Some(found);
                            break;
                        }
                        Ok(_) => first_error = Some("Metadata File 没有分配 extents".to_string()),
                        Err(error) => first_error = Some(error),
                    }
                }
                let extents = extents.ok_or_else(|| {
                    format!(
                        "无法读取元数据分区（Metadata File loc={metadata_file_loc}）：{}",
                        first_error.unwrap_or_else(|| "没有可用镜像位置".to_string())
                    )
                })?;
                map_slots[index] = Some(PartitionMap::Metadata {
                    extents,
                    alloc_unit_size: *alloc_unit_size,
                });
            }
        }
        let maps: Vec<PartitionMap> = map_slots
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| "分区映射表不完整".to_string())?;
        let volume = Self {
            reader,
            block_size,
            maps,
            root: LongAd {
                length: 0,
                block: 0,
                partition: 0,
            },
        };
        let root = volume.read_file_set_descriptor(logical_volume.fsd)?;
        Ok(Self { root, ..volume })
    }

    fn map_reader(&self) -> MapReader<'_> {
        MapReader {
            reader: &self.reader,
            maps: &self.maps,
            block_size: self.block_size,
        }
    }

    fn read_file_set_descriptor(&self, location: LongAd) -> Result<LongAd, String> {
        let bytes = self
            .map_reader()
            .read(location.partition, location.block, 512)?;
        if little_u16(&bytes, 0) != Some(256) {
            return Err(format!(
                "File Set Descriptor tag 非法：{}（期望 256）",
                little_u16(&bytes, 0).unwrap_or(0)
            ));
        }
        if !tag_checksum_ok(&bytes) {
            return Err("File Set Descriptor tag 校验和损坏".to_string());
        }
        let root = LongAd::parse(&bytes, 400)
            .ok_or_else(|| "File Set Descriptor 缺少根目录 ICB".to_string())?;
        if root.length == 0 {
            return Err("根目录 ICB 长度为 0".to_string());
        }
        Ok(root)
    }

    fn read_entry(&self, location: LongAd) -> Result<FileEntryInfo, String> {
        let requested = u64::from(location.length).clamp(216, MAX_FILE_ENTRY_BYTES);
        let read_len = usize::try_from(requested).unwrap_or(MAX_FILE_ENTRY_BYTES as usize);
        let mut bytes = self
            .map_reader()
            .read(location.partition, location.block, read_len)
            .map_err(|error| format!("读取文件条目失败：{error}"))?;
        let raw = match parse_file_entry_bytes(&bytes) {
            Ok(raw) => raw,
            Err(first_error) => {
                if requested >= MAX_FILE_ENTRY_BYTES {
                    return Err(first_error);
                }
                let retry_len = usize::try_from(MAX_FILE_ENTRY_BYTES).unwrap_or(64 * 1024);
                bytes = self
                    .map_reader()
                    .read(location.partition, location.block, retry_len)
                    .map_err(|error| format!("读取扩展文件条目失败：{error}"))?;
                parse_file_entry_bytes(&bytes).map_err(|_| first_error)?
            }
        };
        let (extents, inline_data) = if raw.ad_type == 3 {
            (Vec::new(), Some(raw.ad_area))
        } else {
            (
                collect_extents(
                    &self.reader,
                    &self.maps,
                    self.block_size,
                    raw.ad_type,
                    &raw.ad_area,
                    location.partition,
                )?,
                None,
            )
        };
        Ok(FileEntryInfo {
            info_len: raw.info_len,
            is_directory: raw.file_type == 4,
            extents,
            inline_data,
        })
    }

    fn read_entry_data(&self, entry: &FileEntryInfo, maximum: u64) -> Result<Vec<u8>, String> {
        if entry.info_len > maximum {
            return Err(format!(
                "文件过大：{} 字节（上限 {maximum}）",
                entry.info_len
            ));
        }
        let wanted = usize::try_from(entry.info_len).map_err(|_| "文件长度超出 usize")?;
        if let Some(inline) = entry.inline_data.as_ref() {
            if inline.len() < wanted {
                return Err(format!(
                    "内联文件数据不足：需要 {wanted} 字节，实际 {}",
                    inline.len()
                ));
            }
            return Ok(inline[..wanted].to_vec());
        }
        let mut output = Vec::with_capacity(wanted);
        for extent in &entry.extents {
            if output.len() >= wanted {
                break;
            }
            let remaining = wanted - output.len();
            let take = usize::try_from(extent.byte_len.min(remaining as u64))
                .map_err(|_| "extent 长度超出 usize")?;
            if take == 0 {
                continue;
            }
            if extent.extent_type == 0 {
                let bytes = self
                    .map_reader()
                    .read(extent.partition, extent.block, take)?;
                output.extend_from_slice(&bytes);
            } else {
                output.resize(output.len().saturating_add(take), 0);
            }
        }
        if output.len() < wanted {
            return Err(format!(
                "文件数据不完整：需要 {wanted} 字节，extent 仅提供 {}",
                output.len()
            ));
        }
        Ok(output)
    }

    fn read_directory(&self, entry: &FileEntryInfo) -> Result<Vec<DirEntry>, String> {
        if !entry.is_directory {
            return Err("不是目录".to_string());
        }
        let data = self.read_entry_data(entry, MAX_DIRECTORY_BYTES)?;
        parse_file_identifiers(&data)
    }

    fn find_child(
        &self,
        directory: &FileEntryInfo,
        wanted: &str,
    ) -> Result<Option<FileEntryInfo>, String> {
        for child in self.read_directory(directory)? {
            if child.name.eq_ignore_ascii_case(wanted) {
                return self.read_entry(child.icb).map(Some);
            }
        }
        Ok(None)
    }
}

fn parse_file_identifiers(data: &[u8]) -> Result<Vec<DirEntry>, String> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    while let Some(tag_end) = offset.checked_add(16) {
        if tag_end > data.len() {
            break;
        }
        if little_u16(data, offset) != Some(257) {
            break;
        }
        if !tag_checksum_ok(&data[offset..tag_end]) {
            return Err("目录项 File Identifier Descriptor tag 校验和损坏".to_string());
        }
        if offset.checked_add(38).is_none_or(|end| end > data.len()) {
            return Err("目录项截断".to_string());
        }
        let characteristics = data[offset + 18];
        let l_fi = usize::from(data[offset + 19]);
        let l_iu = usize::from(little_u16(data, offset + 36).unwrap_or(0));
        let name_start = offset
            .checked_add(38)
            .and_then(|start| start.checked_add(l_iu))
            .ok_or_else(|| "目录项名称偏移溢出".to_string())?;
        let name_end = name_start
            .checked_add(l_fi)
            .ok_or_else(|| "目录项名称长度溢出".to_string())?;
        let raw_len = 38usize
            .checked_add(l_iu)
            .and_then(|length| length.checked_add(l_fi))
            .ok_or_else(|| "目录项长度溢出".to_string())?;
        let entry_len = raw_len
            .checked_add(3)
            .ok_or_else(|| "目录项长度溢出".to_string())?
            & !3usize;
        if entry_len == 0 {
            return Err("目录项长度为 0".to_string());
        }
        let entry_end = offset
            .checked_add(entry_len)
            .ok_or_else(|| "目录项结束偏移溢出".to_string())?;
        if name_end > data.len() || entry_end > data.len() {
            return Err(format!(
                "目录项越界：offset={offset} name_end={name_end} entry_end={entry_end} \
                 data_len={}",
                data.len()
            ));
        }
        let icb = LongAd {
            length: little_u32(data, offset + 20).unwrap_or(0),
            block: little_u32(data, offset + 24).unwrap_or(0),
            partition: little_u16(data, offset + 28).unwrap_or(0),
        };
        let deleted = characteristics & 0x04 != 0;
        let parent = characteristics & 0x08 != 0;
        if !deleted && !parent {
            if let Some(name) = decode_osta(&data[name_start..name_end]) {
                if !name.is_empty() {
                    entries.push(DirEntry { name, icb });
                    if entries.len() > MAX_DIRECTORY_ENTRIES {
                        return Err(format!("目录项数量异常（上限 {MAX_DIRECTORY_ENTRIES}）"));
                    }
                }
            }
        }
        offset = entry_end;
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Public provider
// ---------------------------------------------------------------------------

/// Pure-Rust ISO provider for `chapter scan --source <image.iso>`.
#[derive(Debug)]
pub struct UdfIsoPlaylistProvider {
    volume: UdfVolume,
    playlists: BTreeMap<String, LongAd>,
}

impl UdfIsoPlaylistProvider {
    /// Open and validate a UDF image; playlists are indexed once (bounded).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let volume = UdfVolume::open(path.as_ref())?;
        let root = volume.read_entry(volume.root)?;
        if !root.is_directory {
            return Err("UDF 根目录 ICB 不是目录".to_string());
        }
        let Some(bdmv) = volume.find_child(&root, "BDMV")? else {
            return Err("ISO 中没有 BDMV 目录（不是蓝光 UDF 镜像）".to_string());
        };
        let Some(playlist_dir) = volume.find_child(&bdmv, "PLAYLIST")? else {
            return Err("ISO 中没有 BDMV/PLAYLIST 目录".to_string());
        };
        let mut candidates: Vec<(String, String, LongAd)> = Vec::new();
        for entry in volume.read_directory(&playlist_dir)? {
            let Some(id) = playlist_id_from_file_name(&entry.name) else {
                continue;
            };
            candidates.push((entry.name.clone(), id, entry.icb));
            if candidates.len() >= MAX_AUTO_PLAYLISTS {
                break;
            }
        }
        candidates.sort_by(|left, right| {
            left.0
                .to_ascii_lowercase()
                .cmp(&right.0.to_ascii_lowercase())
                .then_with(|| left.0.cmp(&right.0))
        });
        let mut playlists = BTreeMap::new();
        for (_, id, icb) in candidates {
            playlists.entry(id).or_insert(icb);
        }
        Ok(Self { volume, playlists })
    }
}

impl IsoPlaylistProvider for UdfIsoPlaylistProvider {
    fn list_playlists(&self) -> Result<Vec<String>, String> {
        Ok(self.playlists.keys().cloned().collect())
    }

    fn read_playlist(&self, playlist_id: &str) -> Result<Vec<u8>, String> {
        let id = mpls::normalize_mpls_id(playlist_id)
            .map_err(|error| format!("播放列表 ID 非法：{error}"))?;
        let Some(location) = self.playlists.get(&id).copied() else {
            return Err(format!("ISO 中没有 {id}.mpls 播放列表"));
        };
        let entry = self.volume.read_entry(location)?;
        if entry.is_directory {
            return Err(format!("{id}.mpls 不是普通文件"));
        }
        self.volume.read_entry_data(&entry, MAX_MPLS_BYTES)
    }
}

fn playlist_id_from_file_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let extension_start = trimmed.len().checked_sub(5)?;
    if !trimmed
        .get(extension_start..)
        .is_some_and(|extension| extension.eq_ignore_ascii_case(".mpls"))
    {
        return None;
    }
    let stem = trimmed.get(..extension_start)?;
    mpls::normalize_mpls_id(stem).ok()
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    text.get(prefix.len()..)
}

/// Extract the image path from `iso:<path>`, `file:<path>` or a plain `*.iso` source.
///
/// Returns `None` for directory / BDMV / direct `.mpls` sources.
pub fn iso_source_path(source: &str) -> Option<PathBuf> {
    let trimmed = source.trim();
    let without_file = strip_prefix_ignore_ascii_case(trimmed, "file:").unwrap_or(trimmed);
    if let Some(path) = strip_prefix_ignore_ascii_case(without_file, "iso:") {
        let path = path.trim();
        if path.is_empty() {
            return None;
        }
        return Some(PathBuf::from(path));
    }
    let path = Path::new(without_file);
    let is_iso = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("iso"));
    if is_iso {
        Some(path.to_path_buf())
    } else {
        None
    }
}

/// Open the built-in provider and wrap failures in the stable `MPLS_ISO_READ_FAILED` code.
pub fn open_iso_playlist_provider(path: &Path) -> Result<UdfIsoPlaylistProvider, String> {
    UdfIsoPlaylistProvider::open(path).map_err(|error| {
        coded(
            codes::MPLS_ISO_READ_FAILED,
            format!(
                "读取 ISO 内 UDF 文件系统失败（{}）：{error}",
                path.display()
            ),
        )
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::temp_root;

    /// Minimal structurally valid MPLS byte stream (chapters at 5 s / 30 s).
    fn build_mpls(playitems: &[(u32, u32)], marks: &[(u8, u16, u32)]) -> Vec<u8> {
        let ticks = |seconds: u32| seconds * 45_000;
        let mut playlist = Vec::new();
        let playlist_len = 6 + playitems.len() * 22;
        playlist.extend_from_slice(&(playlist_len as u32).to_be_bytes());
        playlist.extend_from_slice(&0u16.to_be_bytes());
        playlist.extend_from_slice(&(playitems.len() as u16).to_be_bytes());
        playlist.extend_from_slice(&0u16.to_be_bytes());
        for (index, (start, end)) in playitems.iter().enumerate() {
            playlist.extend_from_slice(&20u16.to_be_bytes());
            playlist.extend_from_slice(format!("{:05}", index + 1).as_bytes());
            playlist.extend_from_slice(b"M2TS");
            playlist.extend_from_slice(&0u16.to_be_bytes());
            playlist.push(0);
            playlist.extend_from_slice(&ticks(*start).to_be_bytes());
            playlist.extend_from_slice(&ticks(*end).to_be_bytes());
        }
        let mut mark_section = Vec::new();
        let mark_len = 2 + marks.len() * 14;
        mark_section.extend_from_slice(&(mark_len as u32).to_be_bytes());
        mark_section.extend_from_slice(&(marks.len() as u16).to_be_bytes());
        for (mark_type, reference, seconds) in marks {
            mark_section.push(0);
            mark_section.push(*mark_type);
            mark_section.extend_from_slice(&reference.to_be_bytes());
            mark_section.extend_from_slice(&ticks(*seconds).to_be_bytes());
            mark_section.extend_from_slice(&0u16.to_be_bytes());
            mark_section.extend_from_slice(&0u32.to_be_bytes());
        }
        let playlist_start = 40u32;
        let mark_start = playlist_start + playlist.len() as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MPLS");
        bytes.extend_from_slice(b"0300");
        bytes.extend_from_slice(&playlist_start.to_be_bytes());
        bytes.extend_from_slice(&mark_start.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 20]);
        bytes.extend_from_slice(&playlist);
        bytes.extend_from_slice(&mark_section);
        bytes
    }

    #[test]
    fn osta_cs0_names_decode_latin1_and_utf16be() {
        assert_eq!(
            decode_osta(&[8, b'B', b'D', b'M', b'V']).as_deref(),
            Some("BDMV")
        );
        assert_eq!(decode_osta(&[8, 0xE9]).as_deref(), Some("é"));
        assert_eq!(
            decode_osta(&[16, 0x00, b'A', 0x4E, 0x2D]).as_deref(),
            Some("A中")
        );
        assert_eq!(decode_osta(&[16, 0x00]), None);
        assert_eq!(decode_osta(&[7, b'X']), None);
        assert_eq!(decode_osta(&[]), None);
    }

    fn open_from_bytes(bytes: &[u8], name: &str) -> Result<UdfIsoPlaylistProvider, String> {
        let root = temp_root("udf-iso-open");
        let path = root.join(name);
        std::fs::write(&path, bytes).expect("write iso");
        let result = UdfIsoPlaylistProvider::open(&path);
        let _ = std::fs::remove_dir_all(&root);
        result
    }

    #[test]
    fn metadata_partition_iso_lists_and_reads_playlists_sorted() {
        let first = build_mpls(&[(0, 100)], &[(1, 0, 5), (1, 0, 30)]);
        let second = build_mpls(&[(0, 200)], &[(1, 0, 5)]);
        // Deliberately insert the larger id first: `list_playlists` must sort.
        let iso = test_iso::build_bluray_iso(&[("00002", &second), ("00001", &first)]);
        let provider = open_from_bytes(&iso, "disc.iso").expect("open synthetic UDF 2.50 ISO");
        assert_eq!(provider.list_playlists().expect("list"), ["00001", "00002"]);
        let bytes = provider.read_playlist("1").expect("read 00001");
        assert_eq!(bytes, first);
        let playlist = mpls::parse_mpls(&bytes).expect("parse");
        assert_eq!(playlist.chapters.len(), 2);
        assert_eq!(playlist.chapters[1].start_ns, 30_000_000_000);
    }

    #[test]
    fn extended_file_entries_and_extended_allocation_descriptors_work() {
        let mpls = build_mpls(&[(0, 60)], &[(1, 0, 5)]);
        let options = test_iso::Options {
            extended_entries: true,
            extended_ads: true,
            ..test_iso::Options::default()
        };
        let iso = test_iso::build_bluray_iso_with(&[("00001", &mpls)], &options);
        let provider = open_from_bytes(&iso, "extended.iso").expect("open EFE/AD ISO");
        assert_eq!(provider.read_playlist("00001").expect("read"), mpls);
    }

    #[test]
    fn embedded_file_entries_and_inline_playlist_data_work() {
        let mpls = build_mpls(&[(0, 30)], &[(1, 0, 5)]);
        let options = test_iso::Options {
            embed_playlist_data: true,
            lowercase_names: true,
            ..test_iso::Options::default()
        };
        let iso = test_iso::build_bluray_iso_with(&[("00001", &mpls)], &options);
        let provider = open_from_bytes(&iso, "inline.iso").expect("open inline ISO");
        // Directory names are lowercase in this image; traversal must be case-insensitive.
        assert_eq!(provider.list_playlists().expect("list"), ["00001"]);
        assert_eq!(provider.read_playlist("00001").expect("read"), mpls);
    }

    #[test]
    fn malformed_and_truncated_isos_return_errors_without_panicking() {
        assert!(open_from_bytes(&[], "empty.iso").is_err());
        assert!(open_from_bytes(&vec![0u8; 1024], "zeros.iso").is_err());
        assert!(open_from_bytes(
            &vec![0u8; (257 * ISO_BLOCK_SIZE) as usize],
            "empty-anchor.iso"
        )
        .is_err());

        let mpls = build_mpls(&[(0, 10)], &[(1, 0, 5)]);
        let iso = test_iso::build_bluray_iso(&[("00001", &mpls)]);
        // Find the AVDP and corrupt its tag checksum.
        let mut corrupt = iso.clone();
        let anchor = 256 * ISO_BLOCK_SIZE as usize;
        corrupt[anchor + 4] ^= 0xff;
        assert!(open_from_bytes(&corrupt, "corrupt-anchor.iso").is_err());

        // Truncate after the AVDP but before the partition contents.
        let truncated = &iso[..(300 * ISO_BLOCK_SIZE as usize)];
        assert!(open_from_bytes(truncated, "truncated.iso").is_err());

        // A valid prefix that ends inside the metadata region must also fail cleanly.
        let mid = &iso[..(340 * ISO_BLOCK_SIZE as usize)];
        assert!(open_from_bytes(mid, "truncated-data.iso").is_err());
    }

    #[test]
    fn allocation_descriptor_continuation_extent_is_followed() {
        let root = temp_root("udf-iso-continuation");
        let path = root.join("continuation.img");
        let mut image = vec![0u8; 3 * ISO_BLOCK_SIZE as usize];
        // Long AD #1: extent type 3 (continuation) pointing at block 1; the 40-byte AED
        // there carries the real extent (100 bytes at block 2).
        let mut aed = vec![0u8; 40];
        aed[0..2].copy_from_slice(&258u16.to_le_bytes());
        aed[20..24].copy_from_slice(&16u32.to_le_bytes());
        aed[24..28].copy_from_slice(&100u32.to_le_bytes());
        aed[28..32].copy_from_slice(&2u32.to_le_bytes());
        image[ISO_BLOCK_SIZE as usize..ISO_BLOCK_SIZE as usize + aed.len()].copy_from_slice(&aed);
        std::fs::write(&path, &image).expect("write continuation image");

        let file = std::fs::File::open(&path).expect("open");
        let reader = BlockReader {
            file,
            file_len: image.len() as u64,
        };
        let maps = vec![PartitionMap::Physical {
            info: PartitionInfo {
                start_block: 0,
                block_count: 3,
            },
        }];
        let mut area = vec![0u8; 16];
        area[0..4].copy_from_slice(&(40u32 | (3u32 << 30)).to_le_bytes());
        area[4..8].copy_from_slice(&1u32.to_le_bytes());
        let extents =
            collect_extents(&reader, &maps, ISO_BLOCK_SIZE, 1, &area, 0).expect("continuation");
        assert_eq!(extents.len(), 1);
        assert_eq!(extents[0].byte_len, 100);
        assert_eq!(extents[0].block, 2);
        assert_eq!(extents[0].partition, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn iso_source_path_accepts_plain_and_prefixed_images() {
        assert_eq!(iso_source_path("disc.iso"), Some(PathBuf::from("disc.iso")));
        assert_eq!(
            iso_source_path("ISO:/media/disc.ISO"),
            Some(PathBuf::from("/media/disc.ISO"))
        );
        assert_eq!(
            iso_source_path("file:/media/disc.iso"),
            Some(PathBuf::from("/media/disc.iso"))
        );
        assert_eq!(iso_source_path("iso:"), None);
        assert_eq!(iso_source_path("/media/BDMV"), None);
        assert_eq!(iso_source_path("G:\\"), None);
    }
}

/// Test-only synthetic UDF 2.50 image builder.
///
/// The image uses a physical partition (Type 1 map) for `.mpls` content and a metadata
/// partition (Type 2 map) for file entries and directories, which is the retail Blu-ray
/// layout. No external crates are used.
#[cfg(test)]
pub(crate) mod test_iso {
    const SECTOR: usize = 2048;
    const PARTITION_START: u32 = 320;
    const META_BLOCKS: u32 = 64;
    const META_STREAM_START: u32 = 1;
    const MAIN_VDS: u32 = 32;
    const RESERVE_VDS: u32 = 48;
    const NO_BLOCK: u32 = u32::MAX;

    #[derive(Clone, Copy, Default)]
    pub(crate) struct Options {
        pub(crate) extended_entries: bool,
        pub(crate) extended_ads: bool,
        pub(crate) embed_playlist_data: bool,
        pub(crate) lowercase_names: bool,
    }

    struct Image {
        bytes: Vec<u8>,
    }

    impl Image {
        fn put(&mut self, offset: usize, bytes: &[u8]) {
            if self.bytes.len() < offset + bytes.len() {
                self.bytes.resize(offset + bytes.len(), 0);
            }
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        }

        fn put_sector(&mut self, sector: u32, bytes: &[u8]) {
            self.put(sector as usize * SECTOR, bytes);
        }
    }

    fn put16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put64(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn seal(bytes: &mut [u8], tag: u16, location: u32) {
        put16(bytes, 0, tag);
        put16(bytes, 2, 2);
        put16(bytes, 6, 1);
        put16(
            bytes,
            10,
            u16::try_from(bytes.len() - 16).unwrap_or(u16::MAX),
        );
        put32(bytes, 12, location);
        bytes[4] = 0;
        let checksum = bytes[..16]
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != 4)
            .fold(0u8, |sum, (_, byte)| sum.wrapping_add(*byte));
        bytes[4] = checksum;
    }

    fn osta(name: &str) -> Vec<u8> {
        if name.chars().all(|character| u32::from(character) < 256) {
            let mut out = vec![8u8];
            out.extend(name.chars().map(|character| character as u8));
            out
        } else {
            let mut out = vec![16u8];
            for unit in name.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            out
        }
    }

    fn display_name(name: &str, options: &Options) -> String {
        if options.lowercase_names {
            name.to_ascii_lowercase()
        } else {
            name.to_string()
        }
    }

    fn fid(
        name: &str,
        directory: bool,
        parent: bool,
        icb_block: u32,
        icb_partition: u16,
    ) -> Vec<u8> {
        let identifier = if parent { Vec::new() } else { osta(name) };
        let total = (38 + identifier.len() + 3) & !3;
        let mut out = vec![0u8; total];
        out[18] = if parent {
            0x0A
        } else if directory {
            0x02
        } else {
            0
        };
        out[19] = u8::try_from(identifier.len()).unwrap_or(0);
        put32(&mut out, 20, SECTOR as u32);
        put32(&mut out, 24, icb_block);
        put16(&mut out, 28, icb_partition);
        out[38..38 + identifier.len()].copy_from_slice(&identifier);
        seal(&mut out, 257, 0);
        out
    }

    fn directory_data(parent_block: u32, children: &[(String, bool, u32)]) -> Vec<u8> {
        let mut data = fid("", true, true, parent_block, 1);
        for (child_name, is_directory, block) in children {
            data.extend_from_slice(&fid(child_name, *is_directory, false, *block, 1));
        }
        data
    }

    fn allocation_descriptor(
        options: &Options,
        length: u64,
        block: u32,
        partition: u16,
    ) -> Vec<u8> {
        let raw = u32::try_from(length).unwrap_or(0) & 0x3fff_ffff;
        if options.extended_ads {
            let mut out = vec![0u8; 20];
            put32(&mut out, 0, raw);
            put32(&mut out, 4, raw);
            put32(&mut out, 8, raw);
            put32(&mut out, 12, block);
            put16(&mut out, 16, partition);
            out
        } else {
            let mut out = vec![0u8; 16];
            put32(&mut out, 0, raw);
            put32(&mut out, 4, block);
            put16(&mut out, 8, partition);
            out
        }
    }

    fn file_entry(
        options: &Options,
        block: u32,
        file_type: u8,
        info_len: u64,
        ad_type: u8,
        area: &[u8],
    ) -> Vec<u8> {
        let header = if options.extended_entries { 216 } else { 176 };
        let mut body = vec![0u8; header + area.len()];
        body[27] = file_type;
        put16(&mut body, 34, u16::from(ad_type));
        put16(&mut body, 48, 1);
        put64(&mut body, 56, info_len);
        let ea = if options.extended_entries { 208 } else { 168 };
        put32(&mut body, ea, 0);
        put32(&mut body, ea + 4, u32::try_from(area.len()).unwrap_or(0));
        body[header..].copy_from_slice(area);
        seal(
            &mut body,
            if options.extended_entries { 266 } else { 261 },
            block,
        );
        body
    }

    fn descriptor(tag: u16, location: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 512];
        seal(&mut bytes, tag, location);
        bytes
    }

    fn metadata_file_entry(options: &Options) -> Vec<u8> {
        let mut area = vec![0u8; 8];
        let length = META_BLOCKS * SECTOR as u32;
        put32(&mut area, 0, length);
        put32(&mut area, 4, META_STREAM_START);
        file_entry(options, 0, 5, u64::from(length), 0, &area)
    }

    fn volume_descriptors(
        partitions: u32,
        fsd_block: u32,
        location: u32,
        options: &Options,
    ) -> Vec<Vec<u8>> {
        let mut pvd = descriptor(1, location);
        put32(&mut pvd, 16, 2);

        let mut pd = descriptor(5, location + 1);
        put32(&mut pd, 16, 2);
        put16(&mut pd, 22, 0);
        put32(&mut pd, 188, PARTITION_START);
        put32(&mut pd, 192, partitions);

        let mut lvd = vec![0u8; 512];
        put32(&mut lvd, 16, 2);
        put32(&mut lvd, 212, SECTOR as u32);
        put32(&mut lvd, 248, SECTOR as u32);
        put32(&mut lvd, 252, fsd_block);
        put16(&mut lvd, 256, 1);
        put32(&mut lvd, 264, 70);
        put32(&mut lvd, 268, 2);
        lvd[440] = 1;
        lvd[441] = 6;
        put16(&mut lvd, 442, 1);
        put16(&mut lvd, 444, 0);
        let metadata_map = 446;
        lvd[metadata_map] = 2;
        lvd[metadata_map + 1] = 64;
        put16(&mut lvd, metadata_map + 2, 1);
        let entity = b"*UDF Metadata Partition";
        lvd[metadata_map + 5..metadata_map + 5 + entity.len()].copy_from_slice(entity);
        put16(&mut lvd, metadata_map + 36, 0);
        put32(&mut lvd, metadata_map + 40, 0);
        put32(&mut lvd, metadata_map + 44, NO_BLOCK);
        put32(&mut lvd, metadata_map + 52, 1);
        seal(&mut lvd, 6, location + 2);

        let td = descriptor(8, location + 3);
        let _ = options;
        vec![pvd, pd, lvd, td]
    }

    pub(crate) fn build_bluray_iso(playlists: &[(&str, &[u8])]) -> Vec<u8> {
        build_bluray_iso_with(playlists, &Options::default())
    }

    pub(crate) fn build_bluray_iso_with(playlists: &[(&str, &[u8])], options: &Options) -> Vec<u8> {
        let mut image = Image {
            bytes: vec![0u8; PARTITION_START as usize * SECTOR],
        };
        for (index, identifier) in [b"BEA01", b"NSR02", b"TEA01"].iter().enumerate() {
            let mut vrs = vec![0u8; SECTOR];
            vrs[1..6].copy_from_slice(*identifier);
            vrs[6] = 1;
            image.put_sector(16 + index as u32, &vrs);
        }

        let root_block = 1u32;
        let bdmv_block = 2u32;
        let playlist_block = 3u32;
        let playlist_fe_start = 4u32;
        let mut metadata_next =
            playlist_fe_start + u32::try_from(playlists.len()).unwrap_or(u32::MAX);
        let mut physical_next = META_STREAM_START + META_BLOCKS;

        let root_children = vec![(display_name("BDMV", options), true, bdmv_block)];
        let root_data = directory_data(root_block, &root_children);
        let bdmv_children = vec![(display_name("PLAYLIST", options), true, playlist_block)];
        let bdmv_data = directory_data(root_block, &bdmv_children);
        let playlist_children: Vec<(String, bool, u32)> = playlists
            .iter()
            .enumerate()
            .map(|(index, (id, _))| {
                (
                    display_name(&format!("{id}.mpls"), options),
                    false,
                    playlist_fe_start + u32::try_from(index).unwrap_or(0),
                )
            })
            .collect();
        let playlist_refs: Vec<(String, bool, u32)> = playlist_children
            .iter()
            .map(|(name, is_dir, block)| (name.clone(), *is_dir, *block))
            .collect();
        let playlist_data = directory_data(bdmv_block, &playlist_refs);

        let root_data_block = metadata_next;
        metadata_next += u32::try_from(root_data.len().div_ceil(SECTOR)).unwrap_or(0);
        let bdmv_data_block = metadata_next;
        metadata_next += u32::try_from(bdmv_data.len().div_ceil(SECTOR)).unwrap_or(0);
        let playlist_data_block = metadata_next;
        metadata_next += u32::try_from(playlist_data.len().div_ceil(SECTOR)).unwrap_or(0);
        assert!(metadata_next <= META_BLOCKS, "test metadata area overflow");

        let root_area = allocation_descriptor(options, root_data.len() as u64, root_data_block, 1);
        let root_fe = file_entry(
            options,
            root_block,
            4,
            root_data.len() as u64,
            if options.extended_ads { 2 } else { 1 },
            &root_area,
        );
        let bdmv_area = allocation_descriptor(options, bdmv_data.len() as u64, bdmv_data_block, 1);
        let bdmv_fe = file_entry(
            options,
            bdmv_block,
            4,
            bdmv_data.len() as u64,
            if options.extended_ads { 2 } else { 1 },
            &bdmv_area,
        );
        let playlist_area =
            allocation_descriptor(options, playlist_data.len() as u64, playlist_data_block, 1);
        let playlist_fe = file_entry(
            options,
            playlist_block,
            4,
            playlist_data.len() as u64,
            if options.extended_ads { 2 } else { 1 },
            &playlist_area,
        );

        let mut playlist_fes = Vec::with_capacity(playlists.len());
        let mut physical_data = Vec::new();
        for (index, (_id, data)) in playlists.iter().enumerate() {
            let block = playlist_fe_start + u32::try_from(index).unwrap_or(0);
            if options.embed_playlist_data {
                playlist_fes.push(file_entry(options, block, 5, data.len() as u64, 3, data));
            } else {
                let data_block = physical_next;
                physical_next += u32::try_from(data.len().div_ceil(SECTOR)).unwrap_or(0);
                physical_data.push((data_block, data.to_vec()));
                let area = allocation_descriptor(options, data.len() as u64, data_block, 0);
                playlist_fes.push(file_entry(
                    options,
                    block,
                    5,
                    data.len() as u64,
                    if options.extended_ads { 2 } else { 1 },
                    &area,
                ));
            }
        }

        // File Set Descriptor in the metadata partition.
        let mut fsd = vec![0u8; 512];
        put32(&mut fsd, 400, SECTOR as u32);
        put32(&mut fsd, 404, root_block);
        put16(&mut fsd, 408, 1);
        seal(&mut fsd, 256, 0);
        image.put(
            (PARTITION_START as usize + META_STREAM_START as usize) * SECTOR,
            &fsd,
        );

        let metadata_base =
            |block: u32| (PARTITION_START as usize + (META_STREAM_START + block) as usize) * SECTOR;
        image.put(metadata_base(root_block), &root_fe);
        image.put(metadata_base(bdmv_block), &bdmv_fe);
        image.put(metadata_base(playlist_block), &playlist_fe);
        for (index, fe) in playlist_fes.iter().enumerate() {
            image.put(
                metadata_base(playlist_fe_start + u32::try_from(index).unwrap_or(0)),
                fe,
            );
        }
        image.put(metadata_base(root_data_block), &root_data);
        image.put(metadata_base(bdmv_data_block), &bdmv_data);
        image.put(metadata_base(playlist_data_block), &playlist_data);
        for (block, data) in &physical_data {
            image.put((PARTITION_START as usize + *block as usize) * SECTOR, data);
        }

        let metadata_fe = metadata_file_entry(options);
        image.put(PARTITION_START as usize * SECTOR, &metadata_fe);

        let partitions = physical_next.max(META_STREAM_START + META_BLOCKS);
        for (base, location) in [(MAIN_VDS, MAIN_VDS), (RESERVE_VDS, RESERVE_VDS)] {
            let descriptors = volume_descriptors(partitions, 0, location, options);
            for (index, descriptor) in descriptors.iter().enumerate() {
                image.put_sector(base + index as u32, descriptor);
            }
        }

        let mut avdp = vec![0u8; 512];
        put32(&mut avdp, 16, 4 * SECTOR as u32);
        put32(&mut avdp, 20, MAIN_VDS);
        put32(&mut avdp, 24, 4 * SECTOR as u32);
        put32(&mut avdp, 28, RESERVE_VDS);
        seal(&mut avdp, 2, 256);
        image.put_sector(256, &avdp);

        let partition_end = (PARTITION_START as usize + partitions as usize) * SECTOR;
        if image.bytes.len() < partition_end {
            image.bytes.resize(partition_end, 0);
        }
        image.bytes
    }
}
