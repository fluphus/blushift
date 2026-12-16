use std::collections::{HashSet, VecDeque};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, Extent, FileSystem, NodeId, NodeKind, Stream};
use atlas_fs_core::io::block::BlockSource;
use atlas_fs_core::io::file::FileSource;

use super::ps3::{self, MAX_SFO_BYTES, PS3_SECTOR_SIZE, Ps3Sfo};
use super::udf;

mod key_probe;
pub(super) use key_probe::KeyProbe;

const BLOCK: u64 = PS3_SECTOR_SIZE as u64;
const MAX_DIR_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_ENTRIES: usize = 200_000;

pub fn read_sfo(path: &Path) -> Result<Ps3Sfo, String> {
    GameImage::load(path, false).map(|image| image.sfo)
}

pub(super) fn validate_sfo(bytes: &[u8], disc_id: Option<&str>) -> Result<Ps3Sfo, String> {
    let sfo = ps3::parse_ps3_sfo(bytes).map_err(|error| format!("PARAM.SFO：{error}"))?;
    let title_id = sfo
        .title_id
        .as_deref()
        .ok_or("PARAM.SFO 缺少有效 TITLE_ID")?;
    if disc_id.is_some_and(|expected| expected != title_id) {
        return Err("PARAM.SFO 的 TITLE_ID 与盘头不符".into());
    }
    Ok(sfo)
}

pub(super) fn validate_boot(header: &[u8], size: u64) -> Result<(), String> {
    if header.len() >= 32
        && &header[..4] == b"SCE\0"
        && header[4..8] == 2u32.to_be_bytes()
        && header[10..12] == 1u16.to_be_bytes()
    {
        let header_size = u64::from_be_bytes(header[16..24].try_into().unwrap());
        let elf_size = u64::from_be_bytes(header[24..32].try_into().unwrap());
        let metadata_offset = u32::from_be_bytes(header[12..16].try_into().unwrap());
        if (112..size).contains(&header_size)
            && elf_size >= 64
            && u64::from(metadata_offset) + 32 <= header_size
        {
            return Ok(());
        }
    }
    if header.len() >= 64
        && header.starts_with(b"\x7fELF\x02\x02\x01")
        && matches!(u16::from_be_bytes([header[16], header[17]]), 2 | 3)
        && header[18..20] == 21u16.to_be_bytes()
        && header[20..24] == 1u32.to_be_bytes()
        && header[52..54] == 64u16.to_be_bytes()
        && header[54..56] == 56u16.to_be_bytes()
    {
        let offset = u64::from_be_bytes(header[32..40].try_into().unwrap());
        let count = u64::from(u16::from_be_bytes([header[56], header[57]]));
        if (64..size).contains(&offset) && count > 0 && count * 56 <= size - offset {
            return Ok(());
        }
    }
    Err("PS3_GAME/USRDIR/EBOOT.BIN 缺少有效的 SELF 或 PowerPC64 ELF 头".into())
}

enum Volume {
    Udf(Box<atlas_udf::Udf>),
    Iso(Iso),
}

enum Location {
    Udf(NodeId),
    Iso(Vec<Extent>),
}

pub(super) struct Entry {
    pub name: String,
    pub directory: bool,
    location: Location,
}

impl Entry {
    pub fn id(&self) -> u64 {
        match &self.location {
            Location::Udf(node) => node.0,
            Location::Iso(parts) => parts[0].offset,
        }
    }
}

pub(super) struct ImageFile {
    source: Arc<dyn BlockSource>,
    parts: VecDeque<Extent>,
    pub size: u64,
}

impl Read for ImageFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(part) = self.parts.front_mut() else {
            return Ok(0);
        };
        let count = part.len.min(buffer.len() as u64) as usize;
        if count == 0 {
            return Ok(0);
        }
        self.source
            .read_bulk(part.offset, &mut buffer[..count])
            .map_err(io::Error::other)?;
        part.offset += count as u64;
        part.len -= count as u64;
        if part.len == 0 {
            self.parts.pop_front();
        }
        Ok(count)
    }
}

pub(super) struct GameImage {
    volume: Volume,
    pub size: u64,
    pub root_id: u64,
    pub game: Entry,
    pub sfb: Option<Entry>,
    pub sfo: Ps3Sfo,
}

impl GameImage {
    pub fn verified(path: &Path) -> Result<Self, String> {
        Self::load(path, true)
    }

    fn load(path: &Path, check_boot: bool) -> Result<Self, String> {
        if !path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file())
        {
            return Err("PS3 镜像必须是普通文件".into());
        }
        let source: Arc<dyn BlockSource> = Arc::new(
            FileSource::open(path).map_err(|error| format!("打开 PS3 镜像失败：{error}"))?,
        );
        let size = source.len();
        if !size.is_multiple_of(BLOCK) {
            return Err("镜像不是完整的 2048 字节扇区布局".into());
        }
        let mut prefix = [0; ps3::ISO_PROBE_BYTES];
        source
            .read_at(0, &mut prefix)
            .map_err(|error| format!("读取盘头失败：{error}"))?;
        let header =
            ps3::parse_disc_header(&prefix).map_err(|error| format!("PS3 盘头：{error}"))?;
        let (volume, root) = Volume::mount(source)?;
        let mut entries = volume.children(&root, MAX_ENTRIES)?;
        let game = required(&mut entries, "PS3_GAME", true)?;
        let sfb = entries
            .into_iter()
            .find(|entry| entry.name.eq_ignore_ascii_case("PS3_DISC.SFB"));
        if game.id() == root.id() || sfb.as_ref().is_some_and(|entry| entry.directory) {
            return Err("PS3_GAME 循环引用或 PS3_DISC.SFB 类型无效".into());
        }
        let mut entries = volume.children(&game, MAX_ENTRIES)?;
        let param = required(&mut entries, "PARAM.SFO", false)?;
        let mut file = volume.open(&param)?;
        if !(20..=MAX_SFO_BYTES).contains(&file.size) {
            return Err("PARAM.SFO 文件大小无效".into());
        }
        let mut bytes = vec![0; file.size as usize];
        file.read_exact(&mut bytes)
            .map_err(|error| format!("读取 PARAM.SFO 失败：{error}"))?;
        let expected = if check_boot {
            header.title_id.as_deref()
        } else {
            None
        };
        let sfo = validate_sfo(&bytes, expected)?;
        if check_boot {
            let usrdir = required(&mut entries, "USRDIR", true)?;
            if [game.id(), root.id()].contains(&usrdir.id()) {
                return Err("USRDIR 循环引用".into());
            }
            let boot = required(
                &mut volume.children(&usrdir, MAX_ENTRIES)?,
                "EBOOT.BIN",
                false,
            )?;
            let mut file = volume.open(&boot)?;
            let mut bytes = vec![0; file.size.min(64) as usize];
            file.read_exact(&mut bytes)
                .map_err(|error| format!("读取 EBOOT.BIN 失败：{error}"))?;
            validate_boot(&bytes, file.size)?;
        }
        Ok(Self {
            volume,
            size,
            root_id: root.id(),
            game,
            sfb,
            sfo,
        })
    }

    pub fn is_udf(&self) -> bool {
        matches!(self.volume, Volume::Udf(_))
    }

    pub fn children(&self, dir: &Entry, remaining: usize) -> Result<Vec<Entry>, String> {
        self.volume.children(dir, remaining)
    }

    pub fn open(&self, entry: &Entry) -> Result<ImageFile, String> {
        self.volume.open(entry)
    }
}

fn required(entries: &mut Vec<Entry>, name: &str, directory: bool) -> Result<Entry, String> {
    let index = entries
        .iter()
        .position(|entry| entry.name.eq_ignore_ascii_case(name) && entry.directory == directory)
        .ok_or_else(|| format!("镜像中缺少 {name} 或其类型无效"))?;
    Ok(entries.swap_remove(index))
}

impl Volume {
    fn mount(source: Arc<dyn BlockSource>) -> Result<(Self, Entry), String> {
        let mounted = atlas_udf::mount(source.clone())
            .map_err(|error| error.to_string())
            .and_then(|fs| {
                udf::resolve(&fs, &["PS3_GAME"])?.ok_or("缺少 PS3_GAME")?;
                let root = Location::Udf(fs.root());
                Ok((Volume::Udf(Box::new(fs)), root))
            });
        let (volume, location) = mounted.or_else(|udf_error| {
            Iso::mount(source)
                .map_err(|error| format!("无法读取游戏卷（UDF：{udf_error}；ISO9660：{error}）"))
        })?;
        Ok((
            volume,
            Entry {
                name: String::new(),
                directory: true,
                location,
            },
        ))
    }

    fn open(&self, entry: &Entry) -> Result<ImageFile, String> {
        if entry.directory {
            return Err("不能把目录作为普通文件读取".into());
        }
        match (self, &entry.location) {
            (Self::Udf(fs), Location::Udf(node)) => {
                if !udf::is_file(fs, *node)? {
                    return Err("拒绝读取 UDF 特殊文件".into());
                }
                let size = udf::data_size(fs, *node)?;
                let source = fs
                    .open(*node, Stream::Data)
                    .map_err(|error| format!("UDF 打开失败：{error}"))?;
                if source.len() != size {
                    return Err("UDF 文件长度不一致".into());
                }
                Ok(ImageFile {
                    source,
                    size,
                    parts: VecDeque::from([Extent {
                        offset: 0,
                        len: size,
                    }]),
                })
            }
            (Self::Iso(iso), Location::Iso(parts)) => Ok(ImageFile {
                source: iso.source.clone(),
                size: parts.iter().map(|part| part.len).sum(),
                parts: parts.iter().copied().collect(),
            }),
            _ => Err("文件系统类型不匹配".into()),
        }
    }

    fn children(&self, dir: &Entry, remaining: usize) -> Result<Vec<Entry>, String> {
        let mut entries = Vec::new();
        let mut names = HashSet::new();
        let mut push = |entry: Entry| -> Result<(), String> {
            if entries.len() >= remaining || !names.insert(entry.name.to_ascii_uppercase()) {
                return Err("镜像目录项超限或文件名重复".into());
            }
            entries.push(entry);
            Ok(())
        };
        match (self, &dir.location) {
            (Self::Udf(fs), Location::Udf(node)) => {
                let mut stream = fs
                    .read_dir(*node)
                    .map_err(|error| format!("UDF 目录读取失败：{error}"))?;
                let mut batch = DirBatch::new();
                loop {
                    batch.clear();
                    let progress = stream
                        .next_batch(&mut batch, 256)
                        .map_err(|error| format!("UDF 目录项读取失败：{error}"))?;
                    for child in batch.iter() {
                        if !matches!(child.kind, NodeKind::File | NodeKind::Directory) {
                            return Err("不支持 UDF 符号链接或特殊文件".into());
                        }
                        push(Entry {
                            name: child.name.to_string(),
                            directory: child.kind == NodeKind::Directory,
                            location: Location::Udf(child.node),
                        })?;
                    }
                    if progress != DirProgress::More {
                        break;
                    }
                    if batch.iter().next().is_none() {
                        return Err("UDF 目录读取没有进展".into());
                    }
                }
            }
            (Self::Iso(iso), Location::Iso(parts)) => iso.list(parts[0], push)?,
            _ => return Err("目录文件系统类型不匹配".into()),
        }
        Ok(entries)
    }
}

struct Iso {
    source: Arc<dyn BlockSource>,
    end: u64,
    joliet: bool,
}

fn both32(bytes: &[u8]) -> Result<u64, String> {
    let value = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    if value.to_be_bytes() != bytes[4..8] {
        return Err("ISO9660 双字节序数值不一致".into());
    }
    Ok(u64::from(value))
}

fn iso_extent(record: &[u8], end: u64) -> Result<Extent, String> {
    if record.len() < 34
        || record.len() != usize::from(record[0])
        || !record.len().is_multiple_of(2)
        || record[32] == 0
        || 33 + usize::from(record[32]) > record.len()
    {
        return Err("ISO9660 目录记录长度无效".into());
    }
    if record[1] != 0
        || record[25] & 0x7c != 0
        || record[26..28] != [0, 0]
        || record[28..32] != [1, 0, 0, 1]
        || record[33 + usize::from(record[32])..]
            .iter()
            .any(|byte| *byte != 0)
    {
        return Err("不支持 ISO9660 特殊条目、扩展属性、跨卷或交错文件".into());
    }
    let offset = both32(&record[2..10])? * BLOCK;
    let len = both32(&record[10..18])?;
    if offset + len > end || (len > 0 && offset < 16 * BLOCK) {
        return Err("ISO9660 数据区段越界".into());
    }
    if record[25] & 2 != 0 && (record[25] & 128 != 0 || !(1..=MAX_DIR_BYTES).contains(&len)) {
        return Err("ISO9660 目录跨区段或大小无效".into());
    }
    Ok(Extent { offset, len })
}

impl Iso {
    fn mount(source: Arc<dyn BlockSource>) -> Result<(Volume, Location), String> {
        let mut primary = None;
        let mut joliet = None;
        for sector in 16..80 {
            let mut descriptor = [0; BLOCK as usize];
            source
                .read_at(sector * BLOCK, &mut descriptor)
                .map_err(|error| format!("卷描述符读取失败：{error}"))?;
            if &descriptor[1..7] != b"CD001\x01" {
                return Err("卷描述符标识或版本无效".into());
            }
            let target = match descriptor[0] {
                1 if primary.is_none() => &mut primary,
                2 if matches!(&descriptor[88..91], b"%/@" | b"%/C" | b"%/E") => &mut joliet,
                255 => {
                    let (end, root) = primary.ok_or("缺少 ISO9660 主卷描述符")?;
                    if end <= sector * BLOCK || joliet.is_some_and(|(limit, _)| limit != end) {
                        return Err("Joliet 与主卷长度不一致".into());
                    }
                    let iso = Self {
                        source,
                        end,
                        joliet: joliet.is_some(),
                    };
                    return Ok((
                        Volume::Iso(iso),
                        Location::Iso(vec![joliet.map_or(root, |(_, root)| root)]),
                    ));
                }
                0 | 2 | 3 => continue,
                _ => return Err("重复或未知的 ISO9660 卷描述符".into()),
            };
            let end = both32(&descriptor[80..88])? * BLOCK;
            if end > source.len()
                || end <= sector * BLOCK
                || descriptor[128..132] != [0, 8, 8, 0]
                || descriptor[120..128] != [1, 0, 0, 1, 1, 0, 0, 1]
            {
                return Err("ISO9660 卷长度、卷序号或逻辑块大小无效".into());
            }
            let record = &descriptor[156..190];
            let root = iso_extent(record, end)?;
            if record[25] & 2 == 0 || record[33] != 0 {
                return Err("ISO9660 根目录无效".into());
            }
            *target = Some((end, root));
        }
        Err("缺少 ISO9660 卷描述符终止符".into())
    }

    fn name(&self, raw: &[u8], directory: bool) -> Result<String, String> {
        let mut name = if self.joliet {
            if !raw.len().is_multiple_of(2) {
                return Err("Joliet 名称长度无效".into());
            }
            let units: Vec<_> = raw
                .chunks_exact(2)
                .map(|unit| u16::from_be_bytes([unit[0], unit[1]]))
                .collect();
            String::from_utf16(&units).map_err(|_| "Joliet 名称编码无效")?
        } else {
            std::str::from_utf8(raw)
                .map_err(|_| "ISO9660 名称编码无效")?
                .to_string()
        };
        if !directory && let Some((base, version)) = name.rsplit_once(';') {
            if version != "1" {
                return Err("不支持 ISO9660 多版本文件".into());
            }
            name.truncate(base.strip_suffix('.').unwrap_or(base).len());
        }
        super::ps3_export::sanitize_entry_name(&name)
    }

    fn list(
        &self,
        dir: Extent,
        mut push: impl FnMut(Entry) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut block = [0; BLOCK as usize];
        let mut parts: Vec<Extent> = Vec::new();
        let mut identifier = Vec::new();
        let mut flags = 0;
        for sector in 0..dir.len.div_ceil(BLOCK) {
            let start = sector * BLOCK;
            let len = (dir.len - start).min(BLOCK) as usize;
            self.source
                .read_at(dir.offset + start, &mut block[..len])
                .map_err(|error| format!("ISO9660 目录读取失败：{error}"))?;
            let mut records = &block[..len];
            while !records.is_empty() {
                let length = usize::from(records[0]);
                if length == 0 {
                    if records.iter().any(|byte| *byte != 0) {
                        return Err("ISO9660 目录填充异常".into());
                    }
                    break;
                }
                if length > records.len() {
                    return Err("ISO9660 目录记录跨扇区或被截断".into());
                }
                let (record, tail) = records.split_at(length);
                records = tail;
                let part = iso_extent(record, self.end)?;
                let raw = &record[33..33 + usize::from(record[32])];
                let directory = record[25] & 2 != 0;
                let more = record[25] & 128 != 0;
                if directory && matches!(raw, [0] | [1]) && parts.is_empty() {
                    continue;
                }
                if parts.is_empty() {
                    identifier.clear();
                    identifier.extend_from_slice(raw);
                    flags = record[25] & 0x7f;
                } else if identifier != raw
                    || flags != record[25] & 0x7f
                    || part.len == 0
                    || parts
                        .last()
                        .is_some_and(|last| last.offset + last.len > part.offset)
                {
                    return Err("ISO9660 多区段文件记录不连续、重叠或乱序".into());
                }
                if parts.len() >= 1024
                    || (more && (part.len == 0 || !part.len.is_multiple_of(BLOCK)))
                {
                    return Err("ISO9660 多区段文件超限或未对齐".into());
                }
                parts.push(part);
                if !more {
                    push(Entry {
                        name: self.name(raw, directory)?,
                        directory,
                        location: Location::Iso(std::mem::take(&mut parts)),
                    })?;
                }
            }
        }
        if !parts.is_empty() {
            return Err("ISO9660 多区段文件缺少末段".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::crypto::{cbc_encrypt_for_test, iv_for_sector, load_disc_key};
    use crate::platforms::ps3_decrypt::{decrypt_iso, part_path_for, validate_decrypted_iso};
    use crate::platforms::ps3_export::{MANIFEST_FILE_NAME, export_ps3, precheck_export_source};
    use crate::platforms::test_fixtures::build_synthetic_ps3_udf_iso;
    use crate::platforms::test_support::TempDir;
    use std::sync::atomic::AtomicBool;

    const SECTOR: usize = BLOCK as usize;

    fn put32(bytes: &mut [u8], number: u32) {
        bytes[..4].copy_from_slice(&number.to_le_bytes());
        bytes[4..8].copy_from_slice(&number.to_be_bytes());
    }

    fn record(bytes: &mut [u8], name: &[u8], sector: u32, length: usize, flags: u8) -> usize {
        let size = (33 + name.len()).next_multiple_of(2);
        bytes[..size].fill(0);
        bytes[0] = size as u8;
        put32(&mut bytes[2..], sector);
        put32(&mut bytes[10..], length as u32);
        bytes[25] = flags;
        bytes[28..32].copy_from_slice(&[1, 0, 0, 1]);
        bytes[32] = name.len() as u8;
        bytes[33..33 + name.len()].copy_from_slice(name);
        size
    }

    fn synthetic_iso(joliet: bool) -> Vec<u8> {
        let fixture = build_synthetic_ps3_udf_iso();
        let mut bytes = vec![0; 132 * SECTOR];
        bytes[SECTOR..2 * SECTOR].copy_from_slice(&fixture.plain[SECTOR..2 * SECTOR]);
        bytes[..4].copy_from_slice(&2u32.to_be_bytes());
        for (index, sector) in [0u32, 25, 27, 131].into_iter().enumerate() {
            let offset = 8 + index * 4;
            bytes[offset..offset + 4].copy_from_slice(&sector.to_be_bytes());
        }
        let last = if joliet { 18 } else { 17 };
        for sector in 16..=last {
            let descriptor = &mut bytes[sector * SECTOR..][..SECTOR];
            descriptor[1..7].copy_from_slice(b"CD001\x01");
            if sector == last {
                descriptor[0] = 255;
                break;
            }
            descriptor[0] = (sector - 15) as u8;
            if sector == 17 {
                descriptor[88..91].copy_from_slice(b"%/E");
            }
            put32(&mut descriptor[80..], 132);
            descriptor[120..132].copy_from_slice(&[1, 0, 0, 1, 1, 0, 0, 1, 0, 8, 8, 0]);
            record(&mut descriptor[156..], &[0], 20, SECTOR, 2);
        }
        let encode = |name: &str| -> Vec<u8> {
            if joliet {
                name.encode_utf16().flat_map(u16::to_be_bytes).collect()
            } else {
                name.as_bytes().to_vec()
            }
        };
        let root = &mut bytes[20 * SECTOR..];
        let mut offset = record(root, &[0], 20, SECTOR, 2);
        offset += record(&mut root[offset..], &[1], 20, SECTOR, 2);
        offset += record(&mut root[offset..], &encode("PS3_GAME"), 21, 2 * SECTOR, 2);
        offset += record(&mut root[offset..], &encode("PS3_DISC.SFB;1"), 25, 4, 0);
        record(&mut root[offset..], &encode("PS3_UPDATE"), 19, SECTOR, 2);
        record(
            &mut bytes[21 * SECTOR..],
            &encode("PARAM.SFO;1"),
            24,
            fixture.param_sfo.len(),
            0,
        );
        record(&mut bytes[22 * SECTOR..], &encode("USRDIR"), 23, SECTOR, 2);
        let usrdir = &mut bytes[23 * SECTOR..];
        let name = encode("EBOOT.BIN;1");
        let offset = record(usrdir, &name, 26, SECTOR, 128);
        record(
            &mut usrdir[offset..],
            &name,
            28,
            fixture.eboot.len() - SECTOR,
            0,
        );
        bytes[24 * SECTOR..][..fixture.param_sfo.len()].copy_from_slice(&fixture.param_sfo);
        bytes[25 * SECTOR..][..4].copy_from_slice(b".SFB");
        bytes[26 * SECTOR..27 * SECTOR].copy_from_slice(&fixture.eboot[..SECTOR]);
        bytes[28 * SECTOR..][..fixture.eboot.len() - SECTOR]
            .copy_from_slice(&fixture.eboot[SECTOR..]);
        bytes
    }

    #[test]
    fn iso9660_and_joliet_export_noncontiguous_file_sections() {
        for joliet in [false, true] {
            let temp = TempDir::new("ps3-iso-export");
            let source = temp.path().join("game.iso");
            let output = temp.path().join("out");
            let bytes = synthetic_iso(joliet);
            std::fs::write(&source, &bytes).unwrap();
            assert_eq!(
                read_sfo(&source).unwrap().title_id.as_deref(),
                Some("BCES-01584")
            );
            assert_eq!(precheck_export_source(&source), Ok("iso"));
            let report =
                export_ps3(&source, &output, &AtomicBool::new(false), &mut |_| {}).unwrap();
            assert_eq!(report.files, 3);
            assert_eq!(
                std::fs::read(output.join("PS3_GAME/USRDIR/EBOOT.BIN")).unwrap(),
                build_synthetic_ps3_udf_iso().eboot
            );
            assert_eq!(std::fs::read(output.join("PS3_DISC.SFB")).unwrap(), b".SFB");
            assert!(output.join(MANIFEST_FILE_NAME).is_file());
            assert!(!output.join("PS3_UPDATE").exists());
            assert_eq!(std::fs::read(source).unwrap(), bytes);
        }
    }

    #[test]
    fn decrypt_checks_boot_when_param_is_outside_encrypted_sector() {
        let temp = TempDir::new("ps3-iso-decrypt");
        let input = temp.path().join("raw.iso");
        let output = temp.path().join("plain.iso");
        let key_path = temp.path().join("test.dkey");
        let plain = synthetic_iso(false);
        let mut encrypted = plain.clone();
        let key = [0x51; 16];
        cbc_encrypt_for_test(
            &key,
            &iv_for_sector(26),
            &mut encrypted[26 * SECTOR..27 * SECTOR],
        );
        std::fs::write(&input, encrypted).unwrap();
        assert!(read_sfo(&input).is_ok());
        assert!(validate_decrypted_iso(&input).is_err());
        let probe = KeyProbe::open(&input).unwrap();
        for (material, valid) in [(key, true), ([0; 16], false)] {
            std::fs::write(&key_path, material).unwrap();
            assert_eq!(probe.matches(&load_disc_key(&key_path).unwrap()), valid);
        }
        let run = |material| {
            std::fs::write(&key_path, material).unwrap();
            decrypt_iso(
                &input,
                &output,
                &load_disc_key(&key_path).unwrap(),
                true,
                &AtomicBool::new(false),
                &mut |_| {},
            )
        };
        let error = run([0; 16]).unwrap_err();
        assert!(error.message().contains("EBOOT.BIN"));
        assert!(!part_path_for(&output).exists() && !output.exists());
        let report = run(key).unwrap();
        assert_eq!(report.encrypted_sectors, 1);
        assert!(!report.verification.udf_mounted);
        assert!(report.verification.sfo_magic_ok);
        assert_eq!(std::fs::read(output).unwrap(), plain);
    }

    #[test]
    fn rejects_invalid_sfo_and_conflicting_identity_but_scan_reports_metadata() {
        let temp = TempDir::new("ps3-iso-sfo");
        let input = temp.path().join("game.iso");
        let mut bytes = synthetic_iso(false);
        bytes[0x810..0x81a].copy_from_slice(b"BCES-99999");
        std::fs::write(&input, &bytes).unwrap();
        assert_eq!(
            read_sfo(&input).unwrap().title_id.as_deref(),
            Some("BCES-01584")
        );
        assert!(
            validate_decrypted_iso(&input)
                .unwrap_err()
                .contains("TITLE_ID")
        );
        bytes[24 * SECTOR + 4..25 * SECTOR].fill(0);
        std::fs::write(&input, bytes).unwrap();
        assert!(read_sfo(&input).is_err());
    }

    #[test]
    fn rejects_invalid_records_and_incomplete_or_overlapping_sections() {
        let temp = TempDir::new("ps3-iso-invalid");
        let input = temp.path().join("game.iso");
        let original = synthetic_iso(false);
        let first = 23 * SECTOR;
        let next = first + usize::from(original[first]);
        for (offset, value) in [
            (first, 20),
            (first + 26, 1),
            (first + 25, 4),
            (first + 2, 255),
            (next, 0),
            (next + 25, 128),
            (next + 33, b'X'),
            (22 * SECTOR + 33, b'/'),
        ] {
            let mut bytes = original.clone();
            bytes[offset] = value;
            std::fs::write(&input, bytes).unwrap();
            assert!(validate_decrypted_iso(&input).is_err(), "offset {offset}");
        }
        for invalid in [26, 132] {
            let mut bytes = original.clone();
            put32(&mut bytes[next + 2..], invalid);
            std::fs::write(&input, bytes).unwrap();
            assert!(validate_decrypted_iso(&input).is_err());
        }
        std::fs::write(&input, &original[..131 * SECTOR]).unwrap();
        let error = validate_decrypted_iso(&input).unwrap_err();
        assert!(error.contains("ISO9660") && !error.contains("密钥"));
    }

    #[test]
    fn export_stops_on_directory_cycle_without_manifest() {
        let temp = TempDir::new("ps3-iso-cycle");
        let input = temp.path().join("game.iso");
        let output = temp.path().join("out");
        let mut bytes = synthetic_iso(false);
        let offset = 22 * SECTOR + usize::from(bytes[22 * SECTOR]);
        record(&mut bytes[offset..], b"LOOP", 21, 2 * SECTOR, 2);
        std::fs::write(&input, bytes).unwrap();
        let error = export_ps3(&input, &output, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert!(error.message().contains("循环"));
        assert!(!output.join(MANIFEST_FILE_NAME).exists());
    }

    #[test]
    fn large_file_section_totals_are_not_truncated_to_u32() {
        use atlas_fs_core::io::block::MemSource;
        let mut records = vec![0; SECTOR];
        let first_size = 0xffff_f800;
        let offset = record(&mut records, b"DATA.BIN;1", 32, first_size, 128);
        record(
            &mut records[offset..],
            b"DATA.BIN;1",
            32 + (first_size / SECTOR) as u32,
            2 * SECTOR,
            0,
        );
        let volume = Volume::Iso(Iso {
            source: Arc::new(MemSource::new(records)),
            end: 1u64 << 33,
            joliet: false,
        });
        let dir = Entry {
            name: "USRDIR".into(),
            directory: true,
            location: Location::Iso(vec![Extent {
                offset: 0,
                len: BLOCK,
            }]),
        };
        let files = volume.children(&dir, 1).unwrap();
        assert_eq!(volume.open(&files[0]).unwrap().size, (1u64 << 32) + BLOCK);
    }

    #[test]
    fn boot_headers_require_more_than_magic() {
        assert!(validate_boot(b"SCE\0", 4).is_err());
        assert!(validate_boot(b"\x7fELF", 4).is_err());
        let mut elf = [0; 64];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x02\x01");
        elf[16..18].copy_from_slice(&2u16.to_be_bytes());
        elf[18..20].copy_from_slice(&21u16.to_be_bytes());
        elf[20..24].copy_from_slice(&1u32.to_be_bytes());
        elf[32..40].copy_from_slice(&64u64.to_be_bytes());
        elf[52..54].copy_from_slice(&64u16.to_be_bytes());
        elf[54..56].copy_from_slice(&56u16.to_be_bytes());
        elf[56..58].copy_from_slice(&1u16.to_be_bytes());
        assert!(validate_boot(&elf, 120).is_ok());
        assert!(validate_boot(&elf, 119).is_err());
        elf[5] = 1;
        assert!(validate_boot(&elf, 120).is_err());
    }
}
