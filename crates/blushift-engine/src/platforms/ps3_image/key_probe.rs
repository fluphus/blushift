use super::super::crypto::{DiscKey, SECTOR_BYTES, SectorCipher};
use super::{
    BLOCK, BlockSource, Entry, FileSource, FileSystem, Location, MAX_ENTRIES, Stream, Volume, ps3,
    required, validate_boot,
};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

enum Evidence {
    Boot(u64),
    License,
    Param,
}

pub(crate) struct KeyProbe {
    sector: [u8; SECTOR_BYTES],
    index: u64,
    evidence: Evidence,
}

impl KeyProbe {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let source = Arc::new(FileSource::open(path).map_err(|error| error.to_string())?);
        if !source.len().is_multiple_of(BLOCK) {
            return Err("需要完整扇区镜像".into());
        }
        let mut header = [0; ps3::ISO_PROBE_BYTES];
        source
            .read_at(0, &mut header)
            .map_err(|error| error.to_string())?;
        ps3::parse_disc_header(&header).map_err(|error| error.message().to_string())?;
        let map = ps3::parse_encryption_map(&header[..SECTOR_BYTES], Some(source.len() / BLOCK))
            .map_err(|error| error.message().to_string())?;
        let (volume, root) = Volume::mount(source.clone())?;
        let game = required(&mut volume.children(&root, MAX_ENTRIES)?, "PS3_GAME", true)?;
        let mut entries = volume.children(&game, MAX_ENTRIES)?;
        let usrdir = required(&mut entries, "USRDIR", true)?;
        let boot = required(
            &mut volume.children(&usrdir, MAX_ENTRIES)?,
            "EBOOT.BIN",
            false,
        )?;
        let mut files = vec![(boot, Evidence::Boot(0))];
        if let Ok(license_dir) = required(&mut entries, "LICDIR", true)
            && let Ok(mut licenses) = volume.children(&license_dir, MAX_ENTRIES)
            && let Ok(license) = required(&mut licenses, "LIC.DAT", false)
        {
            files.push((license, Evidence::License));
        }
        files.push((required(&mut entries, "PARAM.SFO", false)?, Evidence::Param));
        for (entry, mut evidence) in files {
            let Some(offset) = first_offset(&volume, &entry)? else {
                continue;
            };
            let index = offset / BLOCK;
            if !offset.is_multiple_of(BLOCK)
                || !map
                    .regions
                    .iter()
                    .any(|region| region.encrypted && (region.start..region.end).contains(&index))
            {
                continue;
            }
            let mut file = volume.open(&entry)?;
            if let Evidence::Boot(size) = &mut evidence {
                *size = file.size;
            }
            let mut sector = [0; SECTOR_BYTES];
            source
                .read_at(offset, &mut sector)
                .map_err(|error| error.to_string())?;
            let mut check = [0; 64];
            if file.read_exact(&mut check).is_err() || check != sector[..64] {
                continue;
            }
            let probe = Self {
                sector,
                index,
                evidence,
            };
            if probe.valid(&probe.sector) {
                return Err("校验文件已是明文；请检查镜像或直接导出".into());
            }
            return Ok(probe);
        }
        Err("未定位到可验证的加密文件头，请手动指定 dkey".into())
    }

    pub(crate) fn matches(&self, key: &DiscKey) -> bool {
        let mut sector = self.sector;
        SectorCipher::new(key)
            .decrypt_sector(self.index, &mut sector)
            .is_ok()
            && self.valid(&sector)
    }

    fn valid(&self, sector: &[u8]) -> bool {
        match self.evidence {
            Evidence::Boot(size) => validate_boot(sector, size).is_ok(),
            Evidence::License => sector.starts_with(b"PS3LICDA"),
            Evidence::Param => sector.starts_with(b"\0PSF\x01\x01\0\0"),
        }
    }
}

fn first_offset(volume: &Volume, entry: &Entry) -> Result<Option<u64>, String> {
    let first = match (volume, &entry.location) {
        (Volume::Udf(fs), Location::Udf(node)) => fs
            .extents(*node, Stream::Data)
            .map_err(|error| error.to_string())?
            .first()
            .copied(),
        (Volume::Iso(_), Location::Iso(parts)) => parts.first().copied(),
        _ => None,
    };
    Ok(first
        .filter(|extent| extent.len >= 64)
        .map(|extent| extent.offset))
}
